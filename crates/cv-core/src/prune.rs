//! `cv prune` — a *custom, lossless compaction* of a Claude Code session into a **new, resumable**
//! session. Instead of handing a full context window to the summarizer (which rewrites your history
//! into a lossy paragraph), prune snips the **bulky old tool payloads** — large file reads, command
//! logs, base64 screenshots — out of the conversation and into a sidecar, leaving a small `[PRUNED
//! id=…]` marker in their place. Your prompts and the chronological flow are preserved; the most
//! recent turns are left untouched so the model stays sharp on what it's doing right now.
//!
//! The approach is adapted from the validated `flatten-mcp` flattener: we operate on the **raw
//! JSONL lines**, never on our IR — so every Claude-specific field survives a round-trip and the
//! result resumes cleanly with `claude --resume <new-id>`. An untouched line is byte-identical to
//! its source except for the session id ([`crate::restamp_line`]'s byte surgery); a line with a
//! snipped payload goes through serde_json, which may normalize key order and whitespace, with the
//! JSON **values** — and the payloads stashed in the sidecar — preserved verbatim. What we add on
//! top of the flattener: a fresh session id stamped across every line (so it's a genuinely new
//! session, not an in-place rewrite), a copy of the session's sidecar resources (`subagents/`,
//! `workflows/`) under the new id, and a **keep-last** window so only *old* payloads are snipped.
//!
//! Two payload sites are handled, exactly as Claude Code records them:
//!  1. `tool_result` blocks inside a user message's `message.content` — the bytes the model re-reads
//!     every turn (this is what actually costs context tokens).
//!  2. the top-level `toolUseResult` mirror Claude keeps per result line — disk-only (the model never
//!     sees it), but snipping it shrinks the file and our parse.
//!
//! Lines with `isSidechain: true` are sub-agent turns whose token usage belongs to a *different*
//! context window: they ride along as content (kept, dropped, or snipped by position) but are never
//! counted as conversational turns, never contribute usage to `--window` sizing or `--revive`
//! arithmetic, and are never chosen as the re-root of a windowed tail.
//!
//! Claude Code's synthetic assistant notices (`model: "<synthetic>"` — "Prompt is too long" and
//! friends) are not turns either: they ride along as records but never count toward `--keep-last`,
//! `--range` indices or `--window` sizing. Model-visible `attachment` records (those with
//! `rendered[]`) DO count toward byte estimates — that text is in the prompt.

use crate::harness::claude::record::Facts;
use crate::harness::claude::skills::{self, SkillsPolicy, SkillsReport};
use crate::harness::store::{
    bytes::{ByteSource, ByteStage},
    jsonl::ranges::{self, Range},
};
use crate::json::{ReadInput, Validation};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Marker prefix stamped where a payload used to be; carries enough to retrieve the original. The
/// sidecar's public contract: `cv cat` keys retrieval on the id after it.
pub const MARKER_PREFIX: &str = "[PRUNED id=";
/// Suffix distinguishing a flattened `toolUseResult` mirror entry from its `content` sibling.
const TUR_SUFFIX: &str = "#tur";
/// Prune estimates over raw records (it never parses to the IR), so it walks `message.content`
/// itself, pricing each field with the shared [`crate::ir::TokenKind`] rates, [`IMAGE_TOKENS`] per
/// image and [`BLOCK_TOKENS`] per block — the numbers the IR-side estimator produces.
use crate::ir::{TokenKind, BLOCK_TOKENS, IMAGE_TOKENS};

/// Knobs for [`prune_session`].
#[derive(Debug, Clone)]
pub struct PruneOptions {
    /// Snip a tool payload only if it is larger than this many bytes.
    pub min_size: usize,
    /// Keep the last N conversational turns' payloads verbatim (recent context stays sharp).
    /// `None` is the mode's own default: [`KEEP_LAST`] turns for a whole-session prune, and every
    /// kept turn under `window` / `keep_range`: a slide drops the turns before the tail and leaves
    /// the tail as it was. `Some(n)` snips payloads older than `n` turns in either mode.
    pub keep_last: Option<usize>,
    /// Hard-drop payloads (no sidecar, irreversible) instead of stashing them for retrieval.
    pub drop: bool,
    /// Also omit old assistant **thinking** blocks (extended reasoning): on resume you rarely need
    /// the verbatim old reasoning — the conclusions are in the assistant's text. Omits every old
    /// block regardless of `min_size` (a signature-only block is ~700 bytes on disk but hundreds of
    /// tokens on the wire), leaving no marker; a record left empty is removed and its children
    /// relinked. Lossless (stashed in the sidecar like any other payload). Off by default — it
    /// changes more than tool output.
    pub thinking: bool,
    /// Explicit new session id; otherwise a fresh UUIDv7.
    pub new_id: Option<String>,
    /// Also copy the session's `subagents/`/`workflows/` resource dir under the new id. Off by
    /// default — `claude --resume` in a new process doesn't need it, and for big sessions it can be
    /// hundreds of MB / thousands of files. Turn on if you want cv's forest features to work on the
    /// pruned session. A session resumed in place by the process that owns live sub-agents does
    /// need their files under the new id: [`crate::harness::claude::carry::carry_agents`] copies
    /// those.
    pub copy_resources: bool,
    /// After pruning, rewrite trailing `message.usage` records using an estimated post-prune
    /// prompt size. Claude Code's resume gate reads recorded usage before sending a new request
    /// (including `iterations` when present). Recorded-usage deltas and byte estimates inform the
    /// replacement; it is not provider-measured new usage and does not verify resume acceptance.
    /// Off by default at the core level. Only the new transcript's metadata is changed.
    pub revive: bool,
    /// Size revived `message.usage` records outright from visible transcript content plus default
    /// fixed overhead instead of anchoring on recorded prompt usage (for transcripts folded or
    /// spliced externally without a `compact_boundary`). Implies `revive`.
    pub revive_estimate: bool,
    /// Sliding window: keep only the NEWEST conversational turns whose estimated post-prune content
    /// sums to **≤ this many tokens**, dropping older turns entirely (lossy — but the source session
    /// is never touched, so it stays the full backup). Recorded prompt-usage deltas are the baseline;
    /// planned mutations adjust them by the same conservative credit revive uses. The kept tail is
    /// re-rooted into a standalone resumable session. If even the single newest turn exceeds the
    /// budget, that one turn is kept anyway and a warning is reported (see
    /// [`PruneResult::warnings`]) — resume may still hit the context wall. Snapping the tail back to
    /// its opening user prompt can also add back a fraction of one turn.
    pub window: Option<u64>,
    /// Explicit message subrange `[start, end)` (turn indices) to keep, dropping everything outside
    /// it. `end = None` ⇒ through the last turn. Like `window` but selected by index, not budget.
    pub keep_range: Option<(usize, Option<usize>)>,
    /// `--declassify`: snip conversational message TEXT whose security-token density is high, so a
    /// resumed session does not carry classifier-tripping PROSE into a fresh (e.g. Fable) seat's context.
    /// Lossless (stashed in the sidecar like any other payload). Complements tool-payload/`--thinking`
    /// snipping — the trigger content lives largely in the conversational prose those passes leave
    /// verbatim. Off by default. Unlike the tool/thinking passes, this does NOT respect `keep_last`: a
    /// trigger span anywhere in the loaded context downgrades the seat, so recent security prose is
    /// snipped too (still retrievable). Benign turns (< `declassify_min_hits` terms) are untouched.
    pub declassify: bool,
    /// Terms (lowercase) counted for `--declassify` density — ALWAYS caller-supplied (no built-in
    /// list; empty ⇒ `--declassify` is a no-op). Matched case-insensitively as substrings.
    pub declassify_tokens: Vec<String>,
    /// Snip a message iff it holds at least this many DISTINCT `declassify_tokens` (default 2).
    pub declassify_min_hits: usize,
    /// Which skills the new session restores at its next compaction or resume (see
    /// [`crate::harness::claude::skills`]). `Keep` (the default) copies the records as they are.
    pub skills_policy: SkillsPolicy,
    /// `--plan`: the caller's judgment of each tool result and each record, and which
    /// attachment kinds to drop ([`Plan`]). Replaces the `min_size`/`keep_last` payload snipping:
    /// only what the plan names changes. `--drop-thinking`, `--declassify`, windows and revive
    /// compose as without it.
    pub plan: Option<Plan>,
    /// Compute and report without writing anything.
    pub dry_run: bool,
    /// Replace an existing `<new-id>.jsonl` (and its sidecar) by atomic rename. Without it, an
    /// existing name is refused with [`crate::publish::Exists`].
    pub force: bool,
}

/// Turns whose payloads a whole-session prune leaves verbatim when the caller names no count.
pub const KEEP_LAST: usize = 25;

impl PruneOptions {
    /// Whether this prune keeps a tail of the session (`window` or `keep_range`) and drops the rest.
    fn slides(&self) -> bool {
        self.window.is_some() || self.keep_range.is_some()
    }

    /// How many of the newest turns keep their tool payloads and tool inputs verbatim. A slide with
    /// no explicit count keeps them all.
    pub fn payload_keep_last(&self) -> usize {
        self.keep_last
            .unwrap_or(if self.slides() { usize::MAX } else { KEEP_LAST })
    }

    /// How many of the newest turns keep their reasoning under `thinking`. That flag asks for old
    /// reasoning to go, so a slide with no explicit count still spares only [`KEEP_LAST`] turns.
    fn thinking_keep_last(&self) -> usize {
        self.keep_last.unwrap_or(KEEP_LAST)
    }
}

impl Default for PruneOptions {
    fn default() -> Self {
        PruneOptions {
            min_size: 2048,
            keep_last: None,
            drop: false,
            thinking: false,
            new_id: None,
            copy_resources: false,
            revive: false,
            revive_estimate: false,
            window: None,
            keep_range: None,
            declassify: false,
            declassify_tokens: Vec::new(), // token-agnostic: caller supplies the terms (no baked-in list)
            declassify_min_hits: 2,
            skills_policy: SkillsPolicy::Keep,
            plan: None,
            dry_run: false,
            force: false,
        }
    }
}

/// What a prune did (or, in `dry_run`, would do). Serializes as the `cv prune --json` report (the
/// renamed keys are that report's spelling); the three `--revive` details are folded by the CLI
/// into its `revived` object.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PruneResult {
    pub source_id: String,
    /// Native parent identity when the selected source is a child transcript.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    pub new_id: String,
    pub new_path: PathBuf,
    pub sidecar_path: Option<PathBuf>,
    pub copied_resources: Option<PathBuf>,
    #[serde(rename = "snipped_payloads")]
    pub pruned_count: usize,
    pub image_blocks: usize,
    #[serde(rename = "before_bytes")]
    pub original_size: u64,
    #[serde(rename = "after_bytes")]
    pub new_size: u64,
    #[serde(rename = "tokens_freed")]
    pub est_context_tokens_saved: u64,
    /// `--revive`: how many `message.usage` records were rewritten with estimates.
    #[serde(skip)]
    pub usage_rewritten: usize,
    /// `--window`/`--range`: conversational turns dropped from the head/tail by the selection (0 if
    /// neither was used). The kept turns form the new session; the source keeps everything.
    pub dropped_turns: usize,
    /// `--window`: kept-tail size inferred from recorded prompt-usage deltas. The legacy field
    /// name does not imply measured usage after pruning or predict a provider's resumed request.
    /// `None` for `--range`, or when byte estimates substitute for absent usage records.
    pub window_real_tokens: Option<u64>,
    /// `--revive`: estimated prompt size written to usage metadata; not a new provider measurement.
    /// `None` when revival is disabled or no rewrite is needed.
    #[serde(skip)]
    pub revive_tokens: Option<u64>,
    /// `--revive`: the stale figure it replaced — the largest pre-revive usage total in the loaded window.
    #[serde(skip)]
    pub revive_old_tokens: Option<u64>,
    /// What Claude Code sizes the session by before it sends anything on resume: the last
    /// main-thread request's recorded `usage` (input + cache read + cache creation, the last
    /// request iteration when the record has iterations), as the source recorded it. `None`
    /// when no kept record carries usage.
    #[serde(rename = "resume_reads_tokens_before", skip_serializing_if = "Option::is_none")]
    pub last_request_tokens: Option<u64>,
    /// The same record in the new session: the estimate when revive rewrote it, else unchanged.
    #[serde(rename = "resume_reads_tokens_after", skip_serializing_if = "Option::is_none")]
    pub last_request_tokens_after: Option<u64>,
    /// Data-safety warnings (e.g. a `--window` tail that exceeds its budget because a single turn is
    /// bigger than the whole budget). Also echoed to stderr.
    pub warnings: Vec<String>,
    /// What `skills_policy` dropped from the new session's restored skills.
    #[serde(skip_serializing_if = "SkillsReport::is_keep")]
    pub skills: SkillsReport,
    /// `--plan`: what the plan changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanReport>,
    pub dry_run: bool,
    pub cache_break_even: CacheBreakEven,
    /// Recorded prompt tokens from the first mutated record onward: the cached suffix a prune
    /// invalidates (the prefix before it stays cached). `None` without recorded usage.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalidated_suffix_tokens: Option<u64>,
    /// [`cache_break_even_turns`]: turns until the prune pays for rebuilding that suffix.
    pub cache_break_even_turns: Option<u64>,
    /// Recorded prompt tokens the prune frees from the active prompt.
    pub headroom_gained_tokens: u64,
    /// The source's last main-thread record is older than the longest prompt-cache TTL
    /// ([`CACHE_TTL_MAX`]): nothing is cached to lose, so the prune pays back at once.
    pub cache_cold: bool,
    /// Set when a low-bloat prune (under 15% of the active prompt saved) needs more than 30
    /// turns to break even on the cache it invalidates. Advice, not a data-safety warning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_warning: Option<String>,
    /// Implied fixed-overhead tokens when default revive left a window without a compaction
    /// boundary unrewritten despite recorded prompt usage far above visible content (`#40`).
    #[serde(rename = "inherited_overhead_tokens", skip_serializing_if = "Option::is_none")]
    pub inherited_usage_warning: Option<u64>,
}

/// Prompt-cache write price, as a multiple of the input price.
pub const CACHE_WRITE: f64 = 1.25;
/// Prompt-cache read price, as a multiple of the input price.
pub const CACHE_READ: f64 = 0.10;
/// The share of a warm session's prompt a turn reads from cache.
pub const CACHE_HIT_RATE: f64 = 0.90;
/// Default Anthropic prompt-cache TTL (5 minutes) when no 1-hour ephemeral cache tokens were seen.
pub const CACHE_TTL_DEFAULT: std::time::Duration = std::time::Duration::from_secs(300);
/// The longest prompt-cache TTL (the 1-hour tier; the default is 5 minutes). A session idle
/// longer has no cache left to invalidate.
pub const CACHE_TTL_MAX: std::time::Duration = std::time::Duration::from_secs(3600);

/// The prompt-cache break-even turn count for rewriting `before` tokens down to `kept_after`.
/// A warm turn costs `p = h·r + (1 − h)·w` per prompt token (`w` [`CACHE_WRITE`], `r`
/// [`CACHE_READ`], `h` [`CACHE_HIT_RATE`]; `p = 0.215`). The prune's first turn writes
/// `kept_after` fresh, a penalty of `kept_after·w − before·p` over not pruning; each turn after
/// saves `(before − kept_after)·p`. So `n* = 1 + ceil(max(penalty, 0) / saving)`, and `1` when the
/// cache is `cold`. Pass the invalidated suffix as `before`: the cached prefix costs the same either
/// way. `None` when nothing is saved.
pub fn cache_break_even_turns(before: u64, kept_after: u64, cold: bool) -> Option<u64> {
    if kept_after >= before {
        return None;
    }
    if cold {
        return Some(1);
    }
    let p = CACHE_HIT_RATE * CACHE_READ + (1.0 - CACHE_HIT_RATE) * CACHE_WRITE;
    let penalty = kept_after as f64 * CACHE_WRITE - before as f64 * p;
    let saving = (before - kept_after) as f64 * p;
    let turns = (penalty.max(0.0) / saving).ceil();
    // `as` saturates a float past u64::MAX.
    Some((turns as u64).saturating_add(1))
}

/// Whether `last` (an RFC 3339 record timestamp) is older than `ttl` at `now`. An absent or
/// unreadable timestamp is not evidence of a cold cache.
pub fn cache_is_cold_with_ttl(
    last: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
    ttl: std::time::Duration,
) -> bool {
    last.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| {
            (now - t.with_timezone(&chrono::Utc))
                .to_std()
                .is_ok_and(|age| age > ttl)
        })
}

/// Whether `last` (an RFC 3339 record timestamp) is older than [`CACHE_TTL_MAX`] at `now`. An
/// absent or unreadable timestamp is not evidence of a cold cache.
pub fn cache_is_cold(last: Option<&str>, now: chrono::DateTime<chrono::Utc>) -> bool {
    cache_is_cold_with_ttl(last, now, CACHE_TTL_MAX)
}

/// Below this share of the active prompt saved, a prune is low-bloat.
const LOW_BLOAT_PERCENT: u64 = 15;
/// A low-bloat prune that needs more turns than this to break even is warned about.
const BREAK_EVEN_WARN_TURNS: u64 = 30;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheBreakEven {
    pub n_star: Value,
    pub assumptions: &'static str,
}

impl CacheBreakEven {
    fn estimate(prompt: Option<u64>, saving: i128) -> Self {
        let n_star = match prompt {
            None => Value::from("unknown"),
            Some(_) if saving <= 0 => Value::from("no_payback"),
            Some(prompt) => {
                let saved = (saving as u128).min(u128::from(prompt));
                if saved == 0 {
                    Value::from("no_payback")
                } else {
                    // Tenths of an uncached token price. First miss pays 10 instead of 1.
                    let penalty = 9 * (u128::from(prompt) - saved);
                    Value::from(u64::try_from(penalty.div_ceil(saved) + 1).unwrap_or(u64::MAX))
                }
            }
        };
        Self { n_star, assumptions: "Warm prompt at 0.1x input price, one cold read of the retained prefix at 1x, then all cache hits. Fixed prompt size, estimated active-window token savings." }
    }
}

impl PruneResult {
    pub fn bytes_saved(&self) -> u64 {
        self.original_size.saturating_sub(self.new_size)
    }
}

/// What [`prune_ir`] selected: the new session, old tool outputs replaced by `[PRUNED …]` markers
/// naming the new id, and the originals for its `<new_id>.flat.jsonl` sidecar.
#[derive(Debug)]
pub struct IrPruned {
    pub session: crate::ir::Session,
    pub stashed: Vec<crate::distill::Elided>,
    pub pruned_count: usize,
    pub bytes_saved: u64,
    pub tokens_saved: u64,
}

/// The IR-level prune for harnesses whose native records cv does not derive (`--harness` targets
/// with a verified emitter): a tool output larger than `min_size` before the last `keep_last`
/// messages becomes a marker; the caller emits the session under `new_id` and writes the
/// sidecar beside it. `drop` stashes nothing and says so in the marker. A selector: the emitter
/// owns call/result pairing and identity.
pub fn prune_ir(mut session: crate::ir::Session, opts: &PruneOptions, new_id: &str) -> Result<IrPruned> {
    use crate::ir::{tool_index, Block};
    let resolver = session.resolver();
    let names: HashMap<String, (String, Value)> = tool_index(&session.messages)
        .into_iter()
        .map(|(id, call)| {
            Ok((
                id.to_owned(),
                (call.name.to_owned(), call.input.resolve()?.into_owned()),
            ))
        })
        .collect::<Result<_>>()?;
    let keep_from = session.messages.len().saturating_sub(opts.payload_keep_last());
    let (mut stashed, mut pruned_count, mut bytes_saved, mut tokens_saved) = (Vec::new(), 0, 0u64, 0u64);
    for message in &mut session.messages[..keep_from] {
        for block in &mut message.content {
            let Block::ToolResult {
                tool_use_id,
                content,
                tool_name,
                ..
            } = block
            else {
                continue;
            };
            let text = content.try_resolve(&resolver)?.into_owned();
            if text.len() <= opts.min_size || text.starts_with(MARKER_PREFIX) {
                continue;
            }
            let (name, input) = names
                .get(tool_use_id.as_str())
                .cloned()
                .unwrap_or_else(|| (tool_name.clone().unwrap_or_default(), Value::Null));
            let marker = build_marker(
                tool_use_id,
                &name,
                &input,
                "text",
                text.len(),
                text.lines().count(),
                new_id,
                opts.drop,
            );
            let before = crate::ir::est_tokens(&Block::ToolResult {
                tool_use_id: tool_use_id.clone(),
                content: text.as_str().into(),
                is_error: false,
                tool_name: None,
                status: None,
                details: None,
                extensions: Default::default(),
            })?;
            bytes_saved += (text.len() - marker.len().min(text.len())) as u64;
            tokens_saved += before.saturating_sub(str_tokens(&marker));
            *content = marker.into();
            pruned_count += 1;
            if !opts.drop {
                stashed.push(crate::distill::Elided {
                    tool_use_id: tool_use_id.clone(),
                    tool_name: name,
                    input,
                    content: text,
                });
            }
        }
    }
    let source_id = crate::lineage::bare_session_id(&session.id).to_owned();
    session.lineage.forked_from = Some(source_id.clone());
    crate::lineage::stamp_derived(&mut session, &source_id, "prune");
    Ok(IrPruned {
        session,
        stashed,
        pruned_count,
        bytes_saved,
        tokens_saved,
    })
}

/// One stashed payload, written as a line of `<new-id>.flat.jsonl` and read back by [`retrieve`].
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SidecarEntry<S = String, I = Value, C = Value> {
    id: S,
    slot: S, // "content" | "input" | "toolUseResult" | "record"
    name: S,
    input: I,
    content: C, // the ORIGINAL value, verbatim — lossless
    size: usize,
    line_count: usize,
    kind: S, // "text" | "image" | "mixed"
}
pub(crate) type BorrowedSidecarEntry<'a> = SidecarEntry<&'a str, &'a Value, &'a str>;
impl<'a> BorrowedSidecarEntry<'a> {
    pub(crate) fn text(id: &'a str, name: &'a str, input: &'a Value, content: &'a str) -> Self {
        Self {
            id,
            slot: "content",
            name,
            input,
            content,
            size: content.len(),
            line_count: content.lines().count(),
            kind: "text",
        }
    }
}

/// One sidecar line in the `<stem>.flat.jsonl` format [`retrieve`] (and `cv cat`) reads: the stash
/// format is shared with `cv distill`, which elides whole tool outputs the same way prune snips them.
pub fn sidecar_line(id: &str, name: &str, input: &Value, content: &str) -> String {
    serde_json::to_string(&BorrowedSidecarEntry::text(id, name, input, content)).unwrap_or_default()
}

/// What prune decides one record on: the codec's typed [`Facts`] plus prune's own pricing.
#[derive(Debug, Clone, Default)]
struct Decision {
    facts: Facts,
    /// The record's estimated prompt contribution before prune planning. Recorded-usage deltas
    /// are credited with changes from this baseline to `est`.
    unpruned: Est,
    /// The record's estimated prompt contribution after prune planning.
    est: Est,
    /// A tool payload (`toolUseResult` or a `tool_result` body) larger than `--min-size`.
    payload: bool,
    thinking: bool,
    /// `message.content` is already `[]`, which `replay::drop_records` removes under `--drop-thinking`.
    empty_content_array: bool,
    /// `--plan`: a tool result here gets a planned pointer, précis or excerpt.
    planned: bool,
    /// `--plan`: tool results here the plan keeps verbatim.
    plan_keep: usize,
    /// `--plan`: this record is dropped: an attachment by its kind (the kind), any record by
    /// its uuid (its type).
    drop_record: Option<(String, Dropped)>,
    /// `--plan`: this record's own text/image content gets a planned pointer, précis or excerpt.
    planned_text: bool,
}

/// Which part of a plan dropped a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dropped {
    AttachmentKind,
    Record,
}

impl Decision {
    /// Sub-agent (Task tool) lines carry `isSidechain: true`; their usage belongs to the
    /// sub-agent's own context window, not the main thread's.
    fn sidechain(&self) -> bool {
        self.facts.sidechain
    }
    /// A main-thread conversational turn: `Some(is_user)`; `None` for bookkeeping, sidechain
    /// lines and Claude Code's synthetic notices, which never shift turn indices or eat
    /// `--keep-last` budget.
    fn turn_kind(&self) -> Option<bool> {
        self.facts.turn_kind()
    }
    fn is_main_turn(&self) -> bool {
        self.turn_kind().is_some()
    }
    /// The prompt size the record carries: `_cv_orig_ctx` (the real count a prior revive
    /// stashed) over the live usage, which revive may have overwritten with a pinned figure.
    fn recorded(&self) -> u64 {
        self.facts.orig_ctx.or(self.facts.usage_in).unwrap_or(0)
    }
}

/// Session-level records written once (or rarely) that a windowed tail must not lose — the label
/// and identity facts Claude Code's picker and loader read: the legacy `summary`, both titles, the
/// tag, agent name, a fork's relocation, the running cost, the ATIS latch and a continuation
/// pointer. The LAST occurrence of each survives wherever it sits; per-prompt records (`mode`,
/// `last-prompt`, …) recur constantly and need no help.
const SINGLETON_RECORDS: &[&str] = &[
    "summary",
    "ai-title",
    "custom-title",
    "tag",
    "agent-name",
    "relocated",
    "cost-state",
    "atis-latch",
    "continued-in",
];

/// A signed change to recorded prompt usage from one record's before/after estimates. Removals use
/// the calibrated partial credit; additions carry the same margin as the anchored revive estimate.
fn estimated_usage_delta(before: Est, after: Est, scale: f64, signature_credit: f64) -> f64 {
    let mut delta = 0.0;
    let images = (after.images as f64 - before.images as f64) * IMAGE_TOKENS as f64;
    let signature = after.signature as f64 - before.signature as f64;
    for (change, credit) in [
        (after.tokens as f64 - before.tokens as f64, 1.0),
        (signature, signature_credit),
        (images, 0.5),
    ] {
        delta += if change < 0.0 {
            change * credit * REVIVE_REMOVAL_CREDIT / scale
        } else {
            change * (1.0 + REVIVE_ADDED_MARGIN)
        };
    }
    delta
}

#[derive(Debug)]
struct UsageWindow {
    start: usize,
    recorded: u64,
    estimated: u64,
    overshoot: bool,
    recorded_from: Vec<u64>,
    estimated_from: Vec<u64>,
}

/// Size a `--window` tail using recorded Claude prompt-usage deltas, adjusted by the actual prune
/// plans. Returns the cutoff, its recorded pre-prune size, its estimated post-prune size and whether
/// the budget was overshot. `None` if usage is absent (then the caller uses byte estimates).
///
/// Within one compaction segment, subtract the preceding prompt count from the end count to
/// estimate the tail contribution. This assumes comparable, growing prompts with a shared prefix;
/// it does not measure the standalone request after rewriting or guarantee its size on resume.
/// Older compaction segments cannot be treated as a clean shared prefix. Sidechain usage belongs
/// to a different prompt and is excluded from this main-thread calculation.
fn usage_window_cutoff(parsed: &[Option<Decision>], budget: u64) -> Option<UsageWindow> {
    // Per main-thread turn that carries a usage record: (turn index, cumulative usage, starts a new
    // compaction segment). Cumulative usage is monotonic WITHIN a segment but resets across a
    // compaction boundary, so we can't subtract across the whole session — we work in per-turn deltas.
    let mut ti = 0usize;
    let mut recs: Vec<(usize, u64, bool)> = Vec::new();
    let mut boundary_pending = false;
    for v in parsed.iter().flatten() {
        if v.sidechain() {
            continue;
        }
        if v.is_main_turn() {
            let tot = v.recorded();
            if tot > 0 {
                recs.push((ti, tot, boundary_pending));
                boundary_pending = false;
            }
            ti += 1;
        } else if v.facts.is_compact_boundary() {
            boundary_pending = true;
        }
    }
    if recs.is_empty() {
        return None;
    }
    let total_turns = ti;
    // Real token cost contributed by each recorded turn: within a segment it's the usage delta from
    // the previous record; at a segment start it's the whole post-compaction context (summary + that
    // turn) — real content that a resumed tail must re-send.
    let mut raw_by_turn = vec![0u64; total_turns];
    let mut prev = 0u64;
    for (t, u, seg_start) in &recs {
        raw_by_turn[*t] = if *seg_start { *u } else { u.saturating_sub(prev) };
        prev = *u;
    }

    let model = parsed
        .iter()
        .rev()
        .flatten()
        .filter(|v| !v.sidechain())
        .find_map(|v| v.facts.model.as_deref().filter(|m| *m != "<synthetic>"))
        .unwrap_or("");
    let scale = crate::ir::tokenizer_scale(model);
    let signature_credit = if SIGNATURES_COUNTED.contains(&model) {
        SIGNATURE_CREDIT
    } else {
        0.0
    };
    let last_usage = parsed.iter().rposition(|v| {
        v.as_ref()
            .is_some_and(|v| !v.sidechain() && v.is_main_turn() && v.recorded() > 0)
    });
    // The last recorded prompt predates its own assistant response. Keep the old behavior for that
    // trailing response and anything after it: no removal credit where no recorded delta covered the
    // original content in the first place.
    let trailing_start = last_usage.map(|last| {
        parsed[last]
            .as_ref()
            .and_then(|v| v.facts.message_id.as_deref())
            .and_then(|id| {
                parsed.iter().position(|v| {
                    v.as_ref().is_some_and(|v| {
                        !v.sidechain() && v.facts.ty == "assistant" && v.facts.message_id.as_deref() == Some(id)
                    })
                })
            })
            .unwrap_or(last)
    });
    let mut changes = vec![0.0; total_turns];
    let mut remaining = vec![0u64; total_turns];
    let mut turn = 0usize;
    for (idx, v) in parsed.iter().enumerate() {
        let Some(v) = v.as_ref().filter(|v| !v.sidechain()) else {
            continue;
        };
        let at = turn.min(total_turns.saturating_sub(1));
        if total_turns > 0 {
            remaining[at] = remaining[at].saturating_add(v.est.total());
            if trailing_start.is_none_or(|start| idx < start) {
                changes[at] += estimated_usage_delta(v.unpruned, v.est, scale, signature_credit);
            }
        }
        if v.is_main_turn() {
            turn += 1;
        }
    }
    // Price complete suffixes, not independent turns: a response's pruning changes the NEXT
    // recorded prompt delta. Summing the whole tail makes that offset cancel, while the remaining
    // content floor keeps a changed tail from reading below its calibrated visible size.
    let is_user: Vec<bool> = parsed.iter().flatten().filter_map(Decision::turn_kind).collect();
    let has_user = is_user.iter().any(|v| *v);
    let mut recorded_from = vec![0u64; total_turns + 1];
    let mut estimated_from = vec![0u64; total_turns + 1];
    let mut changes_from = vec![0.0; total_turns + 1];
    let mut remaining_from = vec![0u64; total_turns + 1];
    for t in (0..total_turns).rev() {
        recorded_from[t] = recorded_from[t + 1].saturating_add(raw_by_turn[t]);
        changes_from[t] += changes_from[t + 1] + changes[t];
        remaining_from[t] = remaining_from[t + 1].saturating_add(remaining[t]);
        let adjusted = recorded_from[t] as f64 + changes_from[t];
        estimated_from[t] = (if changes_from[t] < 0.0 {
            adjusted.max(remaining_from[t] as f64)
        } else {
            adjusted
        })
        .max(0.0)
        .ceil() as u64;
    }

    // Only user openings are coherent when the session has users. Evaluate every such suffix rather
    // than stopping at an assistant-only intermediate: its raw delta can name a just-pruned payload
    // in the user turn that snapping will include. With no users, retain the old per-record behavior.
    let mut newest = None;
    let mut best = None;
    for t in (0..total_turns).rev() {
        if has_user && !is_user.get(t).copied().unwrap_or(false) {
            continue;
        }
        newest.get_or_insert(t);
        if estimated_from[t] <= budget {
            best = Some(t);
        }
    }
    let (start, overshoot) = match best {
        Some(start) => (start, false),
        None => (newest.unwrap_or(0), true),
    };
    Some(UsageWindow {
        start,
        recorded: recorded_from[start],
        estimated: estimated_from[start],
        overshoot,
        recorded_from,
        estimated_from,
    })
}

/// Resolve which conversational turns (`[start, end)`) a `--window`/`--range` prune keeps. The two
/// token figures are the recorded pre-prune tail and the estimated post-prune tail. `--range` is
/// explicit; `--window` uses recorded usage adjusted by the prune plans (falling back to byte
/// estimates only when usage is absent), snapped back to a user turn so the tail opens on a prompt.
/// Neither set ⇒ the whole session.
fn select_kept_turns(
    parsed: &[Option<Decision>],
    opts: &PruneOptions,
    total_turns: usize,
) -> (usize, usize, Option<u64>, bool, Option<u64>) {
    if let Some((s, e)) = opts.keep_range {
        let end = e.unwrap_or(total_turns).min(total_turns);
        return (s.min(end), end, None, false, None);
    }
    let Some(budget) = opts.window else {
        return (0, total_turns, None, false, None);
    };

    let is_user: Vec<bool> = parsed.iter().flatten().filter_map(Decision::turn_kind).collect();
    let snap = |mut start: usize| {
        // Snap back to a user turn so the tail opens on a prompt, not a bare assistant reply.
        while start > 0 && !is_user.get(start).copied().unwrap_or(true) {
            start -= 1;
        }
        start
    };

    // Recorded prompt deltas remain the baseline; only the content this prune actually changes is
    // credited. Snapping to a coherent opening can enlarge the selection, so recompute both totals.
    if let Some(mut selected) = usage_window_cutoff(parsed, budget) {
        selected.start = snap(selected.start);
        selected.recorded = selected.recorded_from[selected.start];
        selected.estimated = selected.estimated_from[selected.start];
        selected.overshoot |= selected.estimated > budget;
        return (
            selected.start,
            total_turns,
            Some(selected.recorded),
            selected.overshoot,
            Some(selected.estimated),
        );
    }

    // Fallback (no usage records): byte estimate of message.content, newest-backward, keeping the
    // largest tail whose estimate is ≤ budget (same contract as the usage path).
    // Model-visible attachments (system reminders) ride with the turn they precede.
    let mut per_turn: Vec<u64> = Vec::new();
    let mut pending = 0u64;
    for v in parsed.iter().flatten().filter(|v| !v.sidechain()) {
        if v.is_main_turn() {
            per_turn.push(v.est.total() + pending);
            pending = 0;
        } else {
            pending += v.est.total();
        }
    }
    // Trailing rendered reminders still belong to the retained tail even without a following
    // provider turn. Account for them before choosing a window.
    if let Some(last) = per_turn.last_mut() {
        *last = last.saturating_add(pending);
    }
    let mut acc = 0u64;
    let mut start = per_turn.len();
    let mut overshoot = false;
    for i in (0..per_turn.len()).rev() {
        if acc.saturating_add(per_turn[i]) > budget {
            if acc == 0 {
                // Even the single newest turn exceeds the budget: keep it, but flag the overshoot.
                start = i;
                overshoot = true;
            }
            break;
        }
        acc += per_turn[i];
        start = i;
    }
    if start == per_turn.len() {
        start = 0; // no turns at all — degenerate, keep everything
    }
    let start = snap(start);
    // Reopening on the preceding user prompt can enlarge a byte-sized selection; report that
    // unavoidable coherent-tail overshoot rather than silently promising the original budget.
    let retained = per_turn[start..].iter().copied().fold(0u64, u64::saturating_add);
    (start, total_turns, None, overshoot || retained > budget, Some(retained))
}

/// Prune `src_path`, a `harness` transcript whose adapter declares derived copies
/// ([`crate::harness::Adapter::identity`]: Claude's `<id>.jsonl`), into a new session. Returns
/// what happened.
pub fn prune_session(harness: crate::ir::Harness, src_path: &Path, opts: &PruneOptions) -> Result<PruneResult> {
    prune_session_after_stage(harness, src_path, opts, || Ok(()))
}

fn prune_session_after_stage(
    harness: crate::ir::Harness,
    src_path: &Path,
    opts: &PruneOptions,
    after_stage: impl FnOnce() -> Result<()>,
) -> Result<PruneResult> {
    let opts_owned;
    let opts = if opts.revive_estimate && !opts.revive {
        opts_owned = PruneOptions {
            revive: true,
            ..opts.clone()
        };
        &opts_owned
    } else {
        opts
    };
    if let Some(id) = &opts.new_id {
        crate::publish::validate_output_id(id)?;
    }
    let reference = crate::ir::SessionRef::from_path(src_path, harness);
    let subagent = crate::rewind::is_subagent(&reference);
    let identity = crate::derive::identity(reference.harness)?;
    crate::harness::claude::chain::refuse_packed(src_path)?;
    let source = crate::json::JsonSource::capture(src_path)?;
    let file = std::fs::File::open(src_path)?;
    source.check_metadata(file.metadata()?)?;
    // The captured length, not the file's: a live transcript appended to since is pruned as it
    // stood at capture, and its growth is reported below.
    let original_size = source.len();
    let mut lines = Vec::new();
    let mut parsed = Vec::new();
    let mut tool_names = HashMap::new();
    let mut plan_check = PlanCheck::default();
    // Retain only decision facts; payload trees live for one record. Preserve the old global
    // trim_end contract (including whitespace-only trailing records) without copying the file.
    let mut line_no = 0usize;
    for record in ranges::records(
        &file,
        Range {
            offset: 0,
            len: original_size,
        },
    )? {
        let (range, _) = record?;
        line_no += 1;
        // An empty line is blank like any JSON-whitespace row (a JSON range cannot be empty).
        let read = (range.len != 0).then(|| {
            source.read(ReadInput::Range(range.offset, range.len), Validation::Value, |view| {
                decide(view, range, opts, &mut tool_names, &mut plan_check)
            })
        });
        let facts = match read.transpose() {
            Ok(facts) => facts,
            Err(e) if e.is::<crate::json::InvalidJson>() => {
                // Value-compatible validation rejected this row. Invalid UTF-8 is fatal first,
                // under its own name; then only a blank row (JSON whitespace) passes, copied
                // verbatim. Anything else is a line the new session could not read back, so it
                // is refused before anything is staged, whether or not a window would drop it.
                if !ranges::valid_utf8(&mut ranges::reader(&file, range)?)? {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "stream did not contain valid UTF-8",
                    )
                    .into());
                }
                if ranges::trim(&file, range)?.len != 0 {
                    return Err(e.context(format!(
                        "{}: line {line_no} is not a complete JSON record; repair it, or cut before it \
                         with `cv rewind --at <MSG_IDX>`",
                        src_path.display()
                    )));
                }
                None
            }
            Err(e) => return Err(e),
        };
        let facts = facts.map(|mut decision| {
            // A sub-agent transcript pruned on its own is its own main thread.
            decision.facts.sidechain &= !subagent;
            decision
        });
        parsed.push(facts);
        lines.push(range);
    }
    while let Some(range) = lines.last_mut() {
        let trimmed = ranges::trim(&file, *range)?;
        if trimmed.len == 0 {
            lines.pop();
            parsed.pop();
        } else {
            // trim() locates both boundaries; only the final boundary belongs to trim_end().
            range.len = trimmed.offset + trimmed.len - range.offset;
            break;
        }
    }
    // An empty or blank-only source has nothing to keep: it once published a one-newline session
    // (an empty file) or failed on an empty JSON range (blank lines).
    if lines.is_empty() {
        bail!("{} holds no records; nothing to prune", src_path.display());
    }
    source.check()?;
    // A plan that does not fit the session is refused before anything is staged.
    let checked = match &opts.plan {
        Some(plan) => plan_check.finish(plan)?,
        None => plan::Checked::default(),
    };
    let plan_warnings = checked.warnings;
    let drop_tools = checked.drop_tools;

    let source_id = parsed
        .iter()
        .flatten()
        .find_map(|v| v.facts.session_id.clone())
        .unwrap_or_default();
    let parent_session_id = subagent.then(|| source_id.clone()).filter(|id| !id.is_empty());
    let source_id = if subagent { reference.id.clone() } else { source_id };
    let new_id = opts.new_id.clone().unwrap_or_else(new_uuid);
    if new_id == source_id {
        bail!("new id must differ from the source id");
    }
    if parent_session_id.as_ref().is_some_and(|parent| parent == &new_id) {
        bail!("new id must differ from the parent session id");
    }

    let project_dir = crate::rewind::project_dir(src_path);
    let dir = if subagent {
        project_dir.as_path()
    } else {
        src_path.parent().unwrap_or(Path::new("."))
    };
    let resource_dir = src_path.parent().unwrap_or(Path::new("."));
    let src_stem = src_path.file_stem().and_then(|s| s.to_str()).unwrap_or(&source_id);
    let new_path = dir.join(format!("{new_id}.jsonl"));
    let sidecar_path = dir.join(format!("{new_id}.flat.jsonl"));
    let source_location = std::fs::canonicalize(src_path)?;
    if std::fs::canonicalize(&new_path).is_ok_and(|p| p == source_location) {
        bail!("new session path must differ from the source path");
    }
    if !opts.dry_run && !opts.force {
        // Another session (or `<id>.flat`, a session's sidecar) already holds the name.
        let hint = " (pick another --to, or pass --force to replace it)";
        crate::publish::refuse_existing(&new_path, hint)?;
        crate::publish::refuse_existing(&sidecar_path, hint)?;
        if opts.copy_resources && resource_dir.join(src_stem).is_dir() {
            crate::publish::refuse_existing(&dir.join(&new_id), hint)?;
        }
    }

    // Map tool_use_id -> (name, input) from assistant tool_use blocks (which use `id`, not
    // `tool_use_id`); tool_result blocks only carry the id, not the name.

    // Conversational-turn index per line, so keep-last can spare the most recent turns. A line is
    // "old" (eligible to snip) iff its turn index is before the keep-last window. Sidechain lines
    // are positioned by the surrounding main-thread turn but never counted.
    let total_turns = parsed.iter().flatten().filter(|v| v.is_main_turn()).count();
    let keep_from = total_turns.saturating_sub(opts.payload_keep_last());
    let think_from = total_turns.saturating_sub(opts.thinking_keep_last());

    // Plan every eligible mutation before choosing the window. The plans hold source ranges and
    // replacements, not the original large payloads, so the selection can account for what will
    // actually remain and the publication pass can consume exactly the plans it priced.
    let mut prune_plans = Vec::with_capacity(parsed.len());
    let mut planning_turn = 0usize;
    for (idx, decision) in parsed.iter_mut().enumerate() {
        let Some(facts) = decision else {
            prune_plans.push(None);
            continue;
        };
        let (user, assistant) = (facts.facts.ty == "user", facts.facts.ty == "assistant");
        let is_turn_line = user || assistant;
        let is_turn = facts.is_main_turn();
        let this_turn = planning_turn;
        if is_turn {
            planning_turn += 1;
        }
        let is_old = is_turn_line && this_turn < keep_from;
        let old_thinking = is_turn_line && this_turn < think_from && assistant && opts.thinking;
        let record_dropped = facts.drop_record.is_some();
        if record_dropped {
            facts.est = Est::default();
            prune_plans.push(None);
            continue;
        }
        let drops_here = !drop_tools.is_empty()
            && facts
                .facts
                .blocks
                .iter()
                .any(|b| b.id.iter().chain(&b.tool_use_id).any(|id| drop_tools.contains(id)));
        let results = match &opts.plan {
            Some(_) => user && facts.planned,
            None => is_old && user && facts.payload,
        };
        let planned_text = facts.planned_text;
        let may_prune = is_turn_line
            && (opts.declassify
                || results
                || (is_old
                    && assistant
                    && opts.plan.is_none()
                    && facts
                        .facts
                        .blocks
                        .iter()
                        .any(|b| matches!(b.name.as_deref(), Some("Edit" | "Write"))))
                || drops_here
                || planned_text
                || (old_thinking && facts.thinking));
        let plan = if may_prune {
            source_turn_prune(
                &source,
                lines[idx],
                opts,
                &new_id,
                idx,
                &tool_names,
                if opts.plan.is_some() { results } else { is_old && user },
                is_old && assistant && opts.plan.is_none(),
                old_thinking,
                &drop_tools,
            )?
        } else if planned_text && facts.facts.ty == "attachment" {
            source_attachment_prune(&source, lines[idx], opts, &new_id)?
        } else {
            None
        };
        if let Some(plan) = &plan {
            facts.est = plan.estimate;
        }
        prune_plans.push(plan);
    }

    // `--window`/`--range`: select which conversational turns survive; the rest are dropped and the
    // first survivor is re-rooted after the loop. Defaults to the whole session (no-op).
    let (keep_start, keep_end, window_real, overshoot, window_estimated) =
        select_kept_turns(&parsed, opts, total_turns);
    let windowing = keep_start > 0 || keep_end < total_turns;
    // Session-level singleton records the kept tail must not lose (see [`SINGLETON_RECORDS`]): the
    // line index of the LAST occurrence of each type, kept wherever the window falls.
    let mut keep_singletons: HashSet<usize> = HashSet::new();
    if windowing {
        let mut last: HashMap<&str, usize> = HashMap::new();
        for (i, v) in parsed.iter().enumerate() {
            if let Some(t) = v.as_ref().map(|v| v.facts.ty.as_str()) {
                if SINGLETON_RECORDS.contains(&t) {
                    last.insert(t, i);
                }
            }
        }
        keep_singletons.extend(last.into_values());
    }
    let mut dropped_turns = 0usize;
    let mut warnings: Vec<String> = plan_warnings;
    if overshoot {
        warnings.push(format!(
            "--window {}: the newest coherent tail EXCEEDS the requested budget — kept its required \
             prompt, turn and reminders; resume may still hit the context wall",
            opts.window.unwrap_or(0),
        ));
    }

    // Revive weighs each record's estimate before and after pruning against recorded usage. Records
    // map one-to-one onto output records unless turns are dropped.
    let before: Option<Vec<Option<Est>>> =
        (opts.revive && !windowing).then(|| parsed.iter().map(|f| f.as_ref().map(|f| f.unpruned)).collect());
    let mut output = std::io::BufWriter::with_capacity(64 * 1024, ByteStage::new());
    let mut output_facts = Vec::new();
    let mut output_pruned = Vec::new();
    let mut sidecar_stage = std::io::BufWriter::with_capacity(64 * 1024, ByteStage::new());
    let mut sidecar_count = 0usize;
    let mut rooted = false;
    let mut pruned_count = 0usize;
    let mut image_blocks = 0usize;
    let mut est_tokens_saved = 0u64;
    let mut turn = 0usize;
    let mut plan_report = opts.plan.as_ref().map(|plan| {
        let mut t = 0usize;
        let kept_facts = parsed.iter().enumerate().filter_map(|(i, row)| {
            let v = row.as_ref()?;
            let is_turn = v.is_main_turn();
            let this_turn = t;
            if is_turn {
                t += 1;
            }
            if windowing {
                let drop_line = if is_turn {
                    this_turn < keep_start || this_turn >= keep_end
                } else if keep_singletons.contains(&i) {
                    false
                } else {
                    this_turn < keep_start || (keep_end < total_turns && this_turn >= keep_end)
                };
                if drop_line {
                    return None;
                }
            }
            Some(&v.facts)
        });
        PlanReport {
            rests_on_nothing: plan::rests_on_nothing(plan, &drop_tools, kept_facts),
            ..PlanReport::default()
        }
    });
    // `--plan` drops: removed after staging with their children relinked.
    let mut dropped_records: HashSet<String> = HashSet::new();
    // A record a dropped call or result left with no content and no uuid to remove it by.
    let mut emptied = false;
    // The last kept main-thread request's recorded context: what a resume sizes the session by.
    let mut active_saving = 0i128;
    let mut active_prompt = None;
    // The recorded prompt at the first mutated record in the active compaction segment: the cached
    // prefix that survives. On an assistant record `k`, `k`'s own `orig_ctx.or(usage_in)` measures
    // the prompt sent *into* `k` (strictly before `k`'s mutated output), so it stays cached.
    let mut first_mutation_prefix: Option<u64> = None;
    let mut attachment_prefix_by_uuid: HashMap<String, u64> = HashMap::new();
    let mut first_attachment_prefix: Option<u64> = None;
    let mut last_request_tokens = None;
    let mut last_request_rewritable = false;
    // The newest main-thread API-turn timestamp: how long the provider's cache has been idle.
    let mut last_timestamp: Option<String> = None;
    let mut saw_ephemeral_1h = false;

    for (idx, (facts, range)) in parsed.into_iter().zip(lines.iter()).enumerate() {
        let Some(facts) = facts else {
            // Blank records (the parse loop refused every other unreadable row) use the same
            // writer with no accepted rewrite nodes.
            let mut scan = MarkerWriter::new(&mut output);
            let selected = crate::derive::Select {
                range: *range,
                newline: true,
                record: None,
                blank: true,
                ids: Vec::new(),
                replacements: Vec::new(),
                root: false,
            };
            crate::derive::derive(
                &source,
                &file,
                std::iter::once(Ok(selected)),
                &crate::derive::Rewrite {
                    session_id: &new_id,
                    standalone: subagent,
                    identity,
                },
                &mut scan,
            )?;
            if opts.revive {
                output_facts.push(None);
                output_pruned.push(scan.found);
            }
            continue;
        };
        let mut facts = facts;
        let assistant = facts.facts.ty == "assistant";
        let is_turn = facts.is_main_turn();
        let this_turn = turn;
        if is_turn {
            turn += 1;
        }
        if facts.facts.is_compact_boundary() && !facts.sidechain() {
            active_saving = 0;
            active_prompt = None;
            first_mutation_prefix = None;
            attachment_prefix_by_uuid.clear();
            first_attachment_prefix = None;
        }
        if !facts.sidechain() {
            active_prompt = facts.facts.orig_ctx.or(facts.facts.usage_in).or(active_prompt);
            saw_ephemeral_1h |= facts.facts.ephemeral_1h;
            if (facts.facts.usage_in.is_some() || assistant) && facts.facts.timestamp.is_some() {
                last_timestamp.clone_from(&facts.facts.timestamp);
            }
            if opts.skills_policy != SkillsPolicy::Keep && facts.facts.ty == "attachment" {
                let prefix_here = active_prompt.unwrap_or(0);
                first_attachment_prefix.get_or_insert(prefix_here);
                if let Some(uuid) = &facts.facts.uuid {
                    attachment_prefix_by_uuid.insert(uuid.clone(), prefix_here);
                }
            }
        }
        let saving_before = active_saving;
        let pruned_before = pruned_count;
        let dropped_before = dropped_records.len();

        // `--window`/`--range`: drop turns outside the kept range. Non-turn records (system lines,
        // attachments, file-history snapshots, sidechain lines, synthetic notices) travel with the
        // turn they precede — EXCEPT:
        //  * the last occurrence of each session-level singleton (titles, tag, agent name, cost,
        //    … — [`SINGLETON_RECORDS`]) is always kept so the new session keeps its label and
        //    identity (a `summary`'s `leafUuid` may dangle after a head drop; Claude Code tolerates
        //    that);
        //  * records trailing the FINAL kept turn are kept when the range runs to the end of the
        //    session (they belong to the kept tail, not to any dropped turn).
        if windowing {
            let drop_line = if is_turn {
                this_turn < keep_start || this_turn >= keep_end
            } else if keep_singletons.contains(&idx) {
                false
            } else {
                this_turn < keep_start || (keep_end < total_turns && this_turn >= keep_end)
            };
            if drop_line {
                if !facts.sidechain() {
                    active_saving += i128::from(facts.unpruned.total());
                    if first_mutation_prefix.is_none() {
                        first_mutation_prefix = Some(active_prompt.unwrap_or(0));
                    }
                }
                if is_turn {
                    dropped_turns += 1;
                }
                continue;
            }
        }

        let needs_root = (subagent || (windowing && keep_start > 0)) && !rooted && facts.is_main_turn();
        rooted |= needs_root;
        if let (Some(report), Some((name, by))) = (plan_report.as_mut(), facts.drop_record.take()) {
            // Stashed whole by uuid and staged as is; the removal pass takes it out and relinks.
            let uuid = facts.facts.uuid.clone().unwrap_or_default();
            if !opts.drop {
                let record = SourcePayload {
                    original: source.validated_range(range.offset, range.len)?,
                    entry: SidecarEntry {
                        id: uuid.clone(),
                        slot: "record".into(),
                        name,
                        input: Value::Null,
                        content: Value::Null,
                        size: usize::try_from(range.len)?,
                        line_count: 1,
                        kind: "text".into(),
                    },
                };
                write_source_payload(&record, &mut sidecar_stage)?;
                sidecar_count += 1;
            }
            dropped_records.insert(uuid);
            match by {
                Dropped::AttachmentKind => report.attachments_dropped += 1,
                Dropped::Record => report.records_dropped += 1,
            }
            report.bytes_saved += range.len + 1;
            if !facts.sidechain() {
                active_saving += i128::from(facts.unpruned.total());
            }
            facts.est = Est::default();
        }
        if let Some(report) = plan_report.as_mut() {
            report.keep += facts.plan_keep;
        }
        let plan = prune_plans[idx].take();
        let mut selection = crate::derive::Select {
            range: *range,
            newline: true,
            record: Some(source.validated_range(range.offset, range.len)?),
            blank: false,
            ids: std::mem::take(&mut facts.facts.ids),
            replacements: Vec::new(),
            root: needs_root,
        };
        let mut stashed_input = false;
        let mut emptied_by_thinking = false;
        let mut emptied_by_plan = false;
        if let Some(plan) = plan {
            stashed_input = plan.payloads.iter().any(|payload| payload.entry.slot == "input");
            selection.record = Some(plan.record);
            selection.replacements = plan.replacements;
            pruned_count += plan.payloads.len();
            est_tokens_saved += plan.saved;
            if !facts.sidechain() {
                active_saving += i128::from(facts.unpruned.total()) - i128::from(plan.estimate.total());
            }
            image_blocks += plan.images;
            emptied_by_thinking = plan.emptied_by_thinking;
            emptied_by_plan = plan.emptied_by_plan;
            if let Some(report) = plan_report.as_mut() {
                report.pointer += plan.planned.pointer;
                report.precis += plan.planned.precis;
                report.excerpt += plan.planned.excerpt;
                report.results_dropped += plan.planned.results_dropped;
                report.bytes_saved += plan.planned.bytes_saved;
                if plan.emptied_by_plan {
                    // Nothing of the record is left: it goes, its children relinked.
                    report.records_dropped += 1;
                    match &facts.facts.uuid {
                        Some(uuid) => {
                            dropped_records.insert(uuid.clone());
                        }
                        None => emptied = true,
                    }
                }
            }
            if !opts.drop {
                for payload in &plan.payloads {
                    write_source_payload(payload, &mut sidecar_stage)?;
                    sidecar_count += 1;
                }
            }
        }
        let mut scan = MarkerWriter::new(&mut output);
        crate::derive::derive(
            &source,
            &file,
            std::iter::once(Ok(selection)),
            &crate::derive::Rewrite {
                session_id: &new_id,
                standalone: subagent,
                identity,
            },
            &mut scan,
        )?;
        let sidechain_record = facts.sidechain();
        let mutated_this_record = !sidechain_record
            && (active_saving != saving_before
                || pruned_count != pruned_before
                || dropped_records.len() != dropped_before
                || stashed_input
                || scan.found
                || emptied_by_thinking
                || emptied_by_plan
                || (opts.thinking && facts.empty_content_array));
        if first_mutation_prefix.is_none() && mutated_this_record {
            first_mutation_prefix = Some(active_prompt.unwrap_or(0));
        }
        let gone = facts.facts.uuid.as_ref().is_some_and(|u| dropped_records.contains(u))
            || emptied_by_plan
            || emptied_by_thinking
            || (opts.thinking && facts.empty_content_array);
        if !gone && facts.facts.is_compact_boundary() {
            last_request_rewritable = false;
        }
        if !gone && !facts.sidechain() && facts.facts.usage_in.is_some_and(|n| n > 0) {
            last_request_tokens = facts.facts.usage_in;
            last_request_rewritable = true;
        }
        if opts.revive {
            // A dropped attachment carries no marker, but its recorded span no longer holds it.
            let found =
                stashed_input || scan.found || facts.facts.uuid.as_ref().is_some_and(|u| dropped_records.contains(u));
            output_facts.push(Some(facts));
            output_pruned.push(found);
        }
    }

    source.check_metadata(file.metadata()?)?;
    source.check()?;
    let output = output.into_inner().map_err(|e| e.into_error())?.finish()?;
    let ReviveOutcome {
        output,
        rewritten: usage_rewritten,
        honest_tokens: revive_tokens,
        stale_max: revive_old_tokens,
        inherited_warning: inherited_usage_warning,
    } = if opts.revive {
        revive_staged(
            &source,
            output,
            &output_facts,
            &output_pruned,
            before.as_deref(),
            windowing,
            window_estimated,
            opts.revive_estimate,
        )?
    } else {
        ReviveOutcome {
            output,
            rewritten: 0,
            honest_tokens: None,
            stale_max: None,
            inherited_warning: None,
        }
    };
    // `--drop-thinking` empties thinking-only records and `--plan` drops records; they go,
    // their children relinked.
    let output = if opts.thinking || emptied || !dropped_records.is_empty() {
        crate::harness::claude::replay::drop_records(output, opts.thinking || emptied, &dropped_records)?
            .0
            .finish()?
    } else {
        output
    };
    let (output, skills) = skills::apply(output, opts.skills_policy, skills::config_dir_of(src_path).as_deref())?;
    if skills.records > 0 {
        let mut active_skill_prefix: Option<u64> = None;
        let mut active_skill_bytes = 0usize;
        for (uuid, bytes) in &skills.rewritten_records {
            match uuid.as_deref() {
                Some(u) => {
                    if let Some(&p) = attachment_prefix_by_uuid.get(u) {
                        active_skill_prefix = Some(active_skill_prefix.map_or(p, |cur| cur.min(p)));
                        active_skill_bytes += *bytes;
                    }
                }
                None => {
                    if let Some(p) = first_attachment_prefix {
                        active_skill_prefix = Some(active_skill_prefix.map_or(p, |cur| cur.min(p)));
                        active_skill_bytes += *bytes;
                    }
                }
            }
        }
        let skill_prefix = active_skill_prefix.or(first_attachment_prefix).unwrap_or(0);
        first_mutation_prefix = Some(first_mutation_prefix.map_or(skill_prefix, |cur| cur.min(skill_prefix)));
        if active_skill_bytes > 0 {
            let skill_tok = crate::ir::est_tokens_bytes(active_skill_bytes, TokenKind::Text);
            est_tokens_saved += skill_tok;
            active_saving += i128::from(skill_tok);
        }
    }
    let new_size = output.byte_len()?;
    let sidecar = sidecar_stage.into_inner().map_err(|e| e.into_error())?.finish()?;

    let sidecar_out = (!opts.drop && sidecar_count > 0).then(|| sidecar_path.clone());
    let copied = (opts.copy_resources && resource_dir.join(src_stem).is_dir()).then(|| dir.join(&new_id));
    if sidecar_out
        .as_ref()
        .is_some_and(|p| std::fs::canonicalize(p).is_ok_and(|p| p == source_location))
    {
        bail!("sidecar path must differ from the source path");
    }

    if !opts.dry_run {
        use crate::publish::Claim;
        let claim = if opts.force { Claim::Replace } else { Claim::New };
        let mode = crate::publish::mode_of(&file);
        let transcript = stage(&new_path, &output, mode)?;
        let sidecar_file = sidecar_out.as_ref().map(|p| stage(p, &sidecar, mode)).transpose()?;
        let resources = copied
            .as_ref()
            .map(|dst| stage_resources(&resource_dir.join(src_stem), dst))
            .transpose()?;
        after_stage()?;
        source.check_metadata(file.metadata()?)?;
        source.check()?;
        // A sub-agent's copy is a standalone session.
        let agent = crate::derive::agent_of(src_path);
        crate::derive::verify(harness, &source, &file, agent, transcript.path(), &new_path, None)?;
        // Serialization and writes complete before publication. Sidecar and transcript publish
        // as one set, the sidecar first, so a transcript never names markers its sidecar cannot
        // answer.
        let mut set = crate::publish::Set::new();
        if let Some((p, staged)) = sidecar_out.as_ref().zip(sidecar_file) {
            set.add(staged, p, claim);
        }
        set.add(transcript, &new_path, claim);
        set.publish()?;
        if opts.force && sidecar_out.is_none() {
            // The replaced session's own sidecar would answer `cv cat <new-id>` with its payloads.
            match std::fs::remove_file(&sidecar_path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).with_context(|| format!("removing the replaced {}", sidecar_path.display()))
                }
                _ => {}
            }
        }
        if let Some((dst, staged)) = copied.as_ref().zip(resources) {
            // Published whole: an existing directory is replaced (with --force), never merged into.
            staged.publish(dst, claim)?;
        }
        crate::lanes::record_lineage_edge_best_effort(
            &source_id,
            &new_id,
            "pruned_from",
            Some(harness.as_str()),
            None,
            serde_json::json!({
                "pruned_count": pruned_count,
                "dropped_turns": dropped_turns,
                "parent_session_id": parent_session_id,
            }),
        );
    }

    let invalidated_suffix_tokens = active_prompt
        .zip(first_mutation_prefix)
        .map(|(prompt, prefix)| prompt.saturating_sub(prefix));
    let saved_now = u64::try_from(active_saving.max(0)).unwrap_or(u64::MAX);
    let cache_ttl = if saw_ephemeral_1h {
        CACHE_TTL_MAX
    } else {
        CACHE_TTL_DEFAULT
    };
    let cache_cold = cache_is_cold_with_ttl(last_timestamp.as_deref(), chrono::Utc::now(), cache_ttl);
    let cache_break_even_turns = invalidated_suffix_tokens
        .map(|suffix| suffix.max(saved_now))
        .and_then(|before| cache_break_even_turns(before, before - saved_now, cache_cold));
    let mut cache_warning = None;
    if let (Some(n), Some(prompt)) = (cache_break_even_turns, active_prompt.filter(|p| *p > 0)) {
        let percent = saved_now.saturating_mul(100) / prompt;
        if percent < LOW_BLOAT_PERCENT && n > BREAK_EVEN_WARN_TURNS {
            cache_warning = Some(format!(
                "low-bloat prune: saves ~{percent}% of the active prompt but invalidates ~{}k cached tokens; \
                 it pays back only after {n} more turns (cache write {CACHE_WRITE}×, read {CACHE_READ}×, \
                 {:.0}% hit rate)",
                invalidated_suffix_tokens.unwrap_or(0) / 1000,
                CACHE_HIT_RATE * 100.0
            ));
        }
    }
    let now = file.metadata()?.len();
    if now > original_size {
        warnings.push(format!(
            "read as of byte offset {original_size}; the source has grown since ({now} bytes now)"
        ));
    }
    Ok(PruneResult {
        cache_break_even: CacheBreakEven::estimate(active_prompt, active_saving),
        invalidated_suffix_tokens,
        cache_break_even_turns,
        headroom_gained_tokens: saved_now,
        cache_cold,
        cache_warning,
        inherited_usage_warning,
        source_id,
        parent_session_id,
        new_id,
        new_path,
        sidecar_path: sidecar_out,
        copied_resources: copied,
        pruned_count,
        image_blocks,
        original_size,
        new_size,
        est_context_tokens_saved: est_tokens_saved,
        usage_rewritten,
        dropped_turns,
        window_real_tokens: window_real,
        revive_tokens,
        revive_old_tokens,
        last_request_tokens,
        // Revive rewrites every record after the last compaction boundary above its estimate,
        // the last one included.
        last_request_tokens_after: last_request_tokens.map(|last| match revive_tokens {
            Some(estimate) if last_request_rewritable && last > estimate => estimate,
            _ => last,
        }),
        warnings,
        skills,
        plan: plan_report,
        dry_run: opts.dry_run,
    })
}

/// Stage `bytes` beside `destination` for [`crate::publish`]; a failed write leaves nothing behind.
fn stage(destination: &Path, bytes: &ByteSource, mode: u32) -> Result<crate::publish::Staged> {
    let mut staged = crate::publish::Staged::beside(destination, "prune", mode)?;
    std::io::copy(
        &mut std::io::BufReader::with_capacity(64 * 1024, bytes.reader()?),
        &mut staged,
    )
    .with_context(|| format!("writing {}", destination.display()))?;
    Ok(staged)
}

/// One record's [`Decision`]: the codec's facts, the payload/thinking flags against `opts`, the
/// estimate when `--window`/`--revive` will weigh it, and each assistant `tool_use` block's
/// name and position into `tools` (results carry only the id). Under `--plan`, the record's
/// results and attachment kind are checked against the plan in `check`.
fn decide(
    view: crate::json::JsonView<'_>,
    range: Range,
    opts: &PruneOptions,
    tools: &mut HashMap<String, (String, Range, usize)>,
    check: &mut PlanCheck,
) -> Result<Decision> {
    use crate::harness::store::document::Fields;
    let (facts, body) = Facts::parse(view)?;
    let large = |v: crate::json::JsonView<'_>| value_byte_size_source(v).map(|n| n > opts.min_size);
    let mut payload = body.tool_use_result.map(large).transpose()?.unwrap_or(false);
    for result in &body.results {
        payload |= large(*result)?;
    }
    let thinking = facts.blocks.iter().any(|b| b.ty.as_deref() == Some("thinking"));
    let empty_content_array =
        facts.blocks.is_empty() && body.content.map(|c| c.is_array()).transpose()?.unwrap_or(false);
    let (mut planned, mut plan_keep, mut drop_record, mut planned_text) = (false, 0, None, false);
    if let Some(plan) = &opts.plan {
        if plan.message(facts.uuid.as_deref()).is_some() {
            let text = record_text(&facts.ty, body.content, body.rendered)?;
            let (dropped, replaced) = check.message(plan, &facts, &text)?;
            if dropped {
                drop_record = Some((facts.ty.clone(), Dropped::Record));
            }
            planned_text = replaced;
        }
        if facts.ty == "user" {
            for block in body
                .content
                .map(|c| c.array())
                .transpose()?
                .flatten()
                .into_iter()
                .flatten()
            {
                let Some(block) = Fields::parse(block?, &["type", "tool_use_id", "content"])? else {
                    continue;
                };
                if block.string("type")?.as_deref() != Some("tool_result") {
                    continue;
                }
                if let Some(id) = block.string("tool_use_id")? {
                    let (replace, keep) = check.result(plan, &id, block.get("content"))?;
                    planned |= replace;
                    plan_keep += usize::from(keep);
                }
            }
        } else if facts.ty == "attachment" && !plan.attachments.drop_kinds.is_empty() {
            let kind = match view.get("attachment")? {
                Some(attachment) => Fields::parse(attachment, &["type"])?
                    .map(|a| a.string("type"))
                    .transpose()?
                    .flatten(),
                None => None,
            };
            if let Some(kind) = kind.filter(|k| plan.attachments.drop_kinds.contains(k)) {
                if facts.uuid.is_some() {
                    drop_record.get_or_insert((kind, Dropped::AttachmentKind));
                } else {
                    check
                        .warnings
                        .push(format!("a {kind} attachment has no uuid to stash it by; kept"));
                }
            }
        }
    }
    if facts.ty == "assistant" {
        for (index, block) in facts.blocks.iter().enumerate() {
            if let (Some("tool_use"), Some(id)) = (block.ty.as_deref(), &block.id) {
                tools.insert(id.clone(), (block.name.clone().unwrap_or_default(), range, index));
            }
        }
    }
    let mut est = Est::default();
    match facts.ty.as_str() {
        "user" | "assistant" => {
            if let Some(content) = body.content {
                est = est_content_source(content, &[])?;
            }
        }
        "attachment" => {
            if let Some(items) = body.rendered.map(|v| v.array()).transpose()?.flatten() {
                for item in items {
                    if let Some(item) = Fields::parse(item?, &["content"])? {
                        if let Some(text) = item.get("content") {
                            if text.is_string()? {
                                est.tokens += BLOCK_TOKENS + source_string_tokens(text)?;
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(Decision {
        facts,
        unpruned: est,
        est,
        payload,
        thinking,
        empty_content_array,
        planned,
        plan_keep,
        drop_record,
        planned_text,
    })
}

/// The text payloads a plan can replace in a record named by `uuid`, in order: a turn's string
/// `message.content` or each of its text blocks, an attachment's `rendered[].content`.
fn record_text<'a>(
    ty: &str,
    content: Option<crate::json::JsonView<'a>>,
    rendered: Option<crate::json::JsonView<'a>>,
) -> Result<Vec<crate::json::JsonView<'a>>> {
    use crate::harness::store::document::Fields;
    let mut text = Vec::new();
    let (items, key, typed) = match ty {
        "user" | "assistant" => {
            let Some(content) = content else { return Ok(text) };
            if content.is_string()? {
                return Ok(vec![content]);
            }
            (content, "text", true)
        }
        "attachment" => match rendered {
            Some(rendered) => (rendered, "content", false),
            None => return Ok(text),
        },
        _ => return Ok(text),
    };
    for item in items.array()?.into_iter().flatten() {
        let Some(item) = Fields::parse(item?, &["type", key])? else {
            continue;
        };
        if typed && item.string("type")?.as_deref() != Some("text") {
            continue;
        }
        if let Some(value) = item.get(key) {
            if value.is_string()? {
                text.push(value);
            }
        }
    }
    Ok(text)
}

/// A string view priced at `kind`, read in chunks (prune markers at their own rate).
fn source_str_tokens(view: crate::json::JsonView<'_>, kind: TokenKind) -> Result<u64> {
    let mut tokens = crate::ir::StrTokens::new(kind);
    view.for_each_str_chunk(|part| {
        tokens.push(part.as_bytes());
        Ok(())
    })?;
    Ok(tokens.tokens())
}
fn source_string_tokens(view: crate::json::JsonView<'_>) -> Result<u64> {
    source_str_tokens(view, TokenKind::Text)
}
fn value_byte_size_source(view: crate::json::JsonView<'_>) -> Result<usize> {
    if view.is_null()? {
        return Ok(0);
    }
    if view.is_string()? {
        let mut bytes = 0;
        view.for_each_str_chunk(|part| {
            bytes += part.len();
            Ok(())
        })?;
        Ok(bytes)
    } else {
        Ok(usize::try_from(view.canonical_len()?)?)
    }
}
/// [`est_content`] over a source view, field for field the same arithmetic, with any node in
/// `replacements` priced as its replacement.
fn est_content_source(view: crate::json::JsonView<'_>, replacements: &[(crate::json::Json, Value)]) -> Result<Est> {
    if let Some(value) = view.replacement(replacements)? {
        return Ok(est_content(value));
    }
    if view.is_string()? {
        return Ok(Est {
            tokens: BLOCK_TOKENS + source_string_tokens(view)?,
            ..Est::default()
        });
    }
    let Some(blocks) = view.array()? else {
        return Ok(Est {
            tokens: source_canonical_tokens(view, replacements, TokenKind::ToolResult)?,
            ..Est::default()
        });
    };
    let mut total = Est::default();
    for block in blocks {
        total.add(est_block_source(block?, replacements)?);
    }
    Ok(total)
}
fn source_canonical_tokens(
    view: crate::json::JsonView<'_>,
    replacements: &[(crate::json::Json, Value)],
    kind: TokenKind,
) -> Result<u64> {
    let mut tokens = crate::ir::StrTokens::new(kind);
    view.write_canonical_replacing(replacements, &mut tokens)?;
    Ok(tokens.tokens())
}
/// [`est_block`] over a source view.
fn est_block_source(block: crate::json::JsonView<'_>, replacements: &[(crate::json::Json, Value)]) -> Result<Est> {
    if let Some(value) = block.replacement(replacements)? {
        return Ok(est_block(value));
    }
    let fields = crate::harness::store::document::Fields::parse(
        block,
        &["type", "text", "thinking", "signature", "data", "input", "content"],
    )?;
    let Some(fields) = fields else {
        return Ok(Est {
            tokens: BLOCK_TOKENS + source_canonical_tokens(block, replacements, TokenKind::ToolResult)?,
            ..Est::default()
        });
    };
    let string = |key: &str, kind: TokenKind| -> Result<u64> {
        match fields.get(key) {
            Some(value) if value.is_string()? => source_str_tokens(value, kind),
            _ => Ok(0),
        }
    };
    let mut est = Est {
        tokens: BLOCK_TOKENS,
        ..Est::default()
    };
    match fields.string("type")?.as_deref() {
        Some("image") => est.images += 1,
        Some("text") => est.tokens += string("text", TokenKind::Text)?,
        Some("thinking") => {
            est.tokens += string("thinking", TokenKind::Text)?;
            est.signature += string("signature", TokenKind::Signature)?;
        }
        Some("redacted_thinking") => est.signature += string("data", TokenKind::Signature)?,
        Some("tool_use") => {
            if let Some(input) = fields.get("input") {
                let len = match input.replacement(replacements)? {
                    Some(value) => serde_json::to_vec(value)?.len(),
                    None => usize::try_from(input.canonical_len()?)?,
                };
                est.tokens += crate::ir::est_tokens_bytes(len, TokenKind::ToolInput);
            }
        }
        Some("tool_result") => {
            let Some(content) = fields.get("content") else {
                return Ok(est);
            };
            if let Some(value) = content.replacement(replacements)? {
                est.add(est_block(&serde_json::json!({"type": "tool_result", "content": value})));
                est.tokens -= BLOCK_TOKENS;
            } else if content.is_string()? {
                est.tokens += source_str_tokens(content, TokenKind::ToolResult)?;
            } else if let Some(items) = content.array()? {
                for item in items {
                    let item = item?;
                    let item_fields = crate::harness::store::document::Fields::parse(item, &["type", "text"])?;
                    match item_fields
                        .as_ref()
                        .map(|f| f.string("type"))
                        .transpose()?
                        .flatten()
                        .as_deref()
                    {
                        Some("image") => est.images += 1,
                        Some("text") => {
                            if let Some(text) = item_fields.as_ref().and_then(|f| f.get("text")) {
                                if text.is_string()? {
                                    est.tokens += source_str_tokens(text, TokenKind::ToolResult)?;
                                }
                            }
                        }
                        _ => est.tokens += source_canonical_tokens(item, replacements, TokenKind::ToolResult)?,
                    }
                }
            } else if !content.is_null()? {
                est.tokens += source_canonical_tokens(content, replacements, TokenKind::ToolResult)?;
            }
        }
        _ => est.tokens += source_canonical_tokens(block, replacements, TokenKind::ToolResult)?,
    }
    Ok(est)
}

/// Sidecar metadata retains a source descriptor rather than its original payload bytes.
struct SourcePayload {
    entry: SidecarEntry,
    original: crate::json::Json,
}
struct SourcePrune {
    record: crate::json::Json,
    replacements: Vec<(crate::json::Json, Value)>,
    payloads: Vec<SourcePayload>,
    saved: u64,
    estimate: Est,
    images: usize,
    /// `--plan`: the pointers, précis, excerpts and drops among `payloads`, and the payload
    /// bytes they removed.
    planned: PlanReport,
    /// `--plan`: every content block of the record was dropped, with at least one dropped by the plan.
    emptied_by_plan: bool,
    /// `--drop-thinking`: every content block of the record was thinking and was removed.
    emptied_by_thinking: bool,
}

/// Compatibility test entry for the source user pass; turn composition uses the same planner.
#[cfg(test)]
fn source_user_prune(
    source: &crate::json::JsonSource,
    range: Range,
    opts: &PruneOptions,
    new_id: &str,
    idx: usize,
    tools: &HashMap<String, (String, Range, usize)>,
) -> Result<Option<SourcePrune>> {
    source_turn_prune(
        source,
        range,
        opts,
        new_id,
        idx,
        tools,
        true,
        false,
        false,
        &HashSet::new(),
    )
}

#[allow(clippy::too_many_arguments)]
fn source_turn_prune(
    source: &crate::json::JsonSource,
    range: Range,
    opts: &PruneOptions,
    new_id: &str,
    idx: usize,
    tools: &HashMap<String, (String, Range, usize)>,
    eligible_result: bool,
    eligible_input: bool,
    thinking_old: bool,
    drop_tools: &HashSet<String>,
) -> Result<Option<SourcePrune>> {
    use crate::harness::store::document::Fields;
    let record = source.validated_range(range.offset, range.len)?;
    let planned = record.with_view(|view| {
        let Some(top) = Fields::parse(view, &["message", "uuid", "toolUseResult", "sessionId", "session_id"])? else {
            return Ok(None);
        };
        let message = top
            .get("message")
            .map(|value| Fields::parse(value, &["content"]))
            .transpose()?
            .flatten();
        let content = message.as_ref().and_then(|message| message.get("content"));
        let blocks = content.map(|value| value.array()).transpose()?.flatten();
        // Claude's record-level execution details have no ID. Attribute them only
        // when the record contains a single result.
        let mut result_mirror = top.get("toolUseResult");
        if result_mirror.is_some() {
            let mut count = 0;
            for block in content.map(|v| v.array()).transpose()?.flatten().into_iter().flatten() {
                if block?
                    .get("type")?
                    .map(|v| v.string())
                    .transpose()?
                    .flatten()
                    .as_deref()
                    == Some("tool_result")
                {
                    count += 1;
                    if count > 1 {
                        result_mirror = None;
                        break;
                    }
                }
            }
        }
        let key = top.string("uuid")?.unwrap_or_else(|| format!("L{idx}"));
        let mut replacements = Vec::new();
        let mut payloads = Vec::new();
        let mut declassified = Vec::new();
        let mut saved = 0;
        let mut block_sources = Vec::new();
        let mut projected_blocks = HashMap::new();
        let mut projected_content = None;
        let mut images = 0;
        let mut first_mirror: Option<(String, Option<String>)> = None;
        let mut replaced_mirror: Option<(String, Option<String>)> = None;
        let mut dropped_mirror: Option<(String, Option<String>)> = None;
        let mut omitted = HashSet::new();
        let mut omitted_by_plan = 0usize;
        let mut kept_blocks = Vec::new();
        let mut planned_report = PlanReport::default();
        let mut replaced_result = false;
        let mut dropped_result = false;
        // `--plan`: what the plan says of this record's own text/images (`messages`, by uuid).
        let own = opts
            .plan
            .as_ref()
            .and_then(|plan| plan.message(top.string("uuid").ok().flatten().as_deref()))
            .filter(|planned| planned.replaces());
        let mut own_first = true;
        let mut total_blocks = 0usize;
        for (index, original_block) in blocks.into_iter().flatten().enumerate() {
            let original_block = original_block?;
            total_blocks += 1;
            block_sources.push(original_block.to_json()?);
            let Some(block) = Fields::parse(
                original_block,
                &[
                    "type",
                    "id",
                    "tool_use_id",
                    "content",
                    "thinking",
                    "text",
                    "is_error",
                    "name",
                    "input",
                ],
            )?
            else {
                continue;
            };
            let ty = block.string("type")?;
            let mut projected: Option<Value> = None;
            // `--plan` drop: a call goes with its result, each stashed (the call under
            // `<id>#call`, the result under its id), wherever the plan named the pair.
            let dropped = match ty.as_deref() {
                Some("tool_use") => block.string("id")?.filter(|id| drop_tools.contains(id)),
                Some("tool_result") => block.string("tool_use_id")?.filter(|id| drop_tools.contains(id)),
                _ => None,
            };
            if let Some(id) = dropped {
                let size = value_byte_size_source(original_block)?;
                saved += est_block_source(original_block, &[])?.total();
                planned_report.bytes_saved += size as u64;
                if ty.as_deref() == Some("tool_use") {
                    payloads.push(source_payload(
                        original_block.to_json()?,
                        format!("{id}#call"),
                        "content",
                        "tool_use",
                        size,
                        1,
                    ));
                } else {
                    planned_report.results_dropped += 1;
                    dropped_mirror.get_or_insert_with(|| (id.clone(), Some(id.clone())));
                    dropped_result = true;
                    let (name, input) = source_tool_metadata(source, Some(&id), tools)?;
                    let (original, kind, lines) = match block.get("content") {
                        Some(content) if !content.is_null()? => {
                            let (kind, lines, _, _) = classify_source(content)?;
                            (content.to_json()?, kind, lines)
                        }
                        _ => (original_block.to_json()?, "text".into(), 1),
                    };
                    payloads.push(SourcePayload {
                        original,
                        entry: SidecarEntry {
                            id,
                            slot: "content".into(),
                            name,
                            input,
                            content: Value::Null,
                            size,
                            line_count: lines,
                            kind,
                        },
                    });
                }
                omitted.insert(index);
                omitted_by_plan += 1;
                continue;
            }
            if thinking_old && ty.as_deref() == Some("thinking") {
                // Omitted, as on the owned path; the array is rewritten once the loop is done.
                let size = value_byte_size_source(original_block)?;
                let lines = block
                    .get("thinking")
                    .map(source_text_stats)
                    .transpose()?
                    .map(|stats| stats.lines())
                    .unwrap_or(1);
                saved += est_block_source(original_block, &[])?.total();
                payloads.push(source_payload(
                    original_block.to_json()?,
                    format!("{key}#think{index}"),
                    "thinking",
                    "thinking",
                    size,
                    lines,
                ));
                omitted.insert(index);
                continue;
            }
            kept_blocks.push(original_block.to_json()?);
            if let (Some(planned), Some("text" | "image")) = (own, ty.as_deref()) {
                let image = ty.as_deref() == Some("image");
                let text = block.get("text").filter(|_| !image);
                let live = match text {
                    Some(text) => text.is_string()? && !plan::is_marker(text)?,
                    // An image goes behind a pointer; an excerpt keeps text, so it stays.
                    None => image && !matches!(planned, plan::Planned::Excerpt { .. }),
                };
                if live {
                    let id = format!("{key}#b{index}");
                    let (size, lines, original) = match text {
                        Some(text) => {
                            let stats = source_text_stats(text)?;
                            (stats.bytes, stats.lines(), text.to_json()?)
                        }
                        None => (value_byte_size_source(original_block)?, 1, original_block.to_json()?),
                    };
                    let kind = if image { "image" } else { "text" };
                    let marker = build_marker(&id, "message", &Value::Null, kind, size, lines, new_id, opts.drop);
                    // The précis is said once, on the first payload replaced.
                    let replaced = match (planned, own_first) {
                        (plan::Planned::Precis { .. }, false) => marker,
                        (plan::Planned::Excerpt { .. }, _) => {
                            let whole = text.map(plan::string).transpose()?;
                            plan::replacement(&marker, planned, whole.as_deref())
                        }
                        _ => plan::replacement(&marker, planned, None),
                    };
                    if own_first {
                        match planned {
                            plan::Planned::Precis { .. } => planned_report.precis += 1,
                            plan::Planned::Excerpt { .. } => planned_report.excerpt += 1,
                            _ => planned_report.pointer += 1,
                        }
                    }
                    own_first = false;
                    planned_report.bytes_saved += (size as u64).saturating_sub(replaced.len() as u64);
                    let before = if image {
                        IMAGE_TOKENS
                    } else {
                        crate::ir::est_tokens_bytes(size, TokenKind::Text)
                    };
                    saved += before.saturating_sub(str_tokens(&replaced));
                    images += usize::from(image);
                    payloads.push(SourcePayload {
                        original,
                        entry: SidecarEntry {
                            id,
                            slot: "content".into(),
                            name: "message".into(),
                            input: Value::Null,
                            content: Value::Null,
                            size,
                            line_count: lines,
                            kind: kind.into(),
                        },
                    });
                    projected = Some(serde_json::json!({"type": "text", "text": replaced}));
                }
            }
            if projected.is_none() && opts.declassify && ty.as_deref() == Some("text") {
                let text = block.get("text");
                let (stats, hits) = source_declassify_stats(text, opts)?;
                if hits >= opts.declassify_min_hits {
                    let id = format!("{key}#declass{index}");
                    let marker = build_marker(
                        &id,
                        "declassified",
                        &Value::Null,
                        "text",
                        stats.bytes,
                        stats.lines(),
                        new_id,
                        opts.drop,
                    );
                    saved +=
                        crate::ir::est_tokens_bytes(stats.bytes, TokenKind::Text).saturating_sub(str_tokens(&marker));
                    declassified.push(source_payload(
                        original_block.to_json()?,
                        id,
                        "content",
                        "declassified",
                        stats.bytes,
                        stats.lines(),
                    ));
                    projected = Some(serde_json::json!({"type":"text", "text":marker}));
                }
            }
            if eligible_input
                && ty.as_deref() == Some("tool_use")
                && matches!(block.string("name")?.as_deref(), Some("Edit" | "Write"))
            {
                if let (Some(id), Some(input)) = (block.string("id")?, block.get("input")) {
                    let (_, len) = input.source_range()?.context("expected source-backed call arguments")?;
                    if len > opts.min_size as u64 && input.get("_cv_pruned_input")?.is_none() {
                        let path = input.get("file_path")?.map(|v| v.string()).transpose()?.flatten();
                        let mut stub = serde_json::json!({ "_cv_pruned_input": if opts.drop {
                            "dropped".to_owned()
                        } else {
                            retrieval_command(new_id, &id, true)
                        } });
                        if let Some(path) = path {
                            stub["file_path"] = Value::from(path);
                        }
                        let size = usize::try_from(len)?;
                        saved += crate::ir::est_tokens_bytes(size, TokenKind::ToolInput).saturating_sub(
                            crate::ir::est_tokens_bytes(serde_json::to_vec(&stub)?.len(), TokenKind::ToolInput),
                        );
                        payloads.push(source_payload(
                            input.to_json()?,
                            format!("{id}#call"),
                            "input",
                            "tool_use",
                            size,
                            1,
                        ));
                        replacements.push((input.to_json()?, stub));
                    }
                }
            }
            if let Some(projected) = projected {
                projected_blocks.insert(index, projected.clone());
                replacements.push((original_block.to_json()?, projected));
                continue;
            }
            if !eligible_result || ty.as_deref() != Some("tool_result") {
                continue;
            }
            let tuid = block.string("tool_use_id")?;
            let id = tuid.clone().unwrap_or_else(|| format!("{key}#tr{index}"));
            first_mirror.get_or_insert_with(|| (id.clone(), tuid.clone()));
            // Under `--plan` only a planned pointer, précis or excerpt is replaced, whatever its size.
            let planned = match &opts.plan {
                Some(plan) => match plan.get(tuid.as_deref()) {
                    Some(p)
                        if p.replaces()
                            && matches!(plan::effect(&id, block.get("content"))?, plan::Effect::Replace) =>
                    {
                        Some(p)
                    }
                    _ => continue,
                },
                None => None,
            };
            let Some(content) = block.get("content") else { continue };
            if content.is_null()? {
                continue;
            }
            let stats = if content.is_string()? {
                Some(source_text_stats(content)?)
            } else {
                None
            };
            let size = match &stats {
                Some(stats) => stats.bytes,
                None => value_byte_size_source(content)?,
            };
            if planned.is_none()
                && (size <= opts.min_size
                    || stats
                        .as_ref()
                        .is_some_and(|stats| stats.prefix.starts_with(MARKER_PREFIX)))
            {
                continue;
            }
            let (kind, line_count, img, original_tokens) = match &stats {
                Some(stats) => (
                    "text".into(),
                    stats.lines(),
                    0,
                    crate::ir::est_tokens_bytes(stats.bytes, TokenKind::ToolResult),
                ),
                None => classify_source(content)?,
            };
            if kind == "none" {
                continue;
            }
            replaced_mirror.get_or_insert_with(|| (id.clone(), tuid.clone()));
            replaced_result = true;
            let (name, input) = source_tool_metadata(source, tuid.as_deref(), tools)?;
            let status = result_status(
                block.value("is_error")? == Some(Value::Bool(true)),
                result_mirror,
                stats.as_ref(),
            )?;
            let label = format!("{kind}{status}");
            let marker = build_marker(&id, &name, &input, &label, size, line_count, new_id, opts.drop);
            let marker = match planned {
                Some(planned) => {
                    let text = match planned {
                        plan::Planned::Excerpt { .. } => match plan::payload_text(content)? {
                            Ok(text) => Some(text),
                            Err(kind) => bail!("{id}: an excerpt needs a text payload; this one is {kind}"),
                        },
                        _ => None,
                    };
                    let replaced = plan::replacement(&marker, planned, text.as_deref());
                    match planned {
                        plan::Planned::Excerpt { .. } => planned_report.excerpt += 1,
                        plan::Planned::Precis { .. } => planned_report.precis += 1,
                        _ => planned_report.pointer += 1,
                    }
                    planned_report.bytes_saved += (size as u64).saturating_sub(replaced.len() as u64);
                    replaced
                }
                None => marker,
            };
            saved += original_tokens.saturating_sub(str_tokens(&marker));
            images += img;
            let original = content.to_json()?;
            replacements.push((original.clone(), Value::String(marker)));
            payloads.push(SourcePayload {
                original,
                entry: SidecarEntry {
                    id,
                    slot: "content".into(),
                    name,
                    input,
                    content: Value::Null,
                    size,
                    line_count,
                    kind,
                },
            });
        }
        let mut own_string = false;
        if let (Some(planned), Some(text)) = (own, content) {
            if text.is_string()? && !plan::is_marker(text)? {
                let stats = source_text_stats(text)?;
                let marker = build_marker(
                    &key,
                    "message",
                    &Value::Null,
                    "text",
                    stats.bytes,
                    stats.lines(),
                    new_id,
                    opts.drop,
                );
                let whole = match planned {
                    plan::Planned::Excerpt { .. } => Some(plan::string(text)?),
                    _ => None,
                };
                let replaced = plan::replacement(&marker, planned, whole.as_deref());
                match planned {
                    plan::Planned::Precis { .. } => planned_report.precis += 1,
                    plan::Planned::Excerpt { .. } => planned_report.excerpt += 1,
                    _ => planned_report.pointer += 1,
                }
                planned_report.bytes_saved += (stats.bytes as u64).saturating_sub(replaced.len() as u64);
                saved +=
                    crate::ir::est_tokens_bytes(stats.bytes, TokenKind::Text).saturating_sub(str_tokens(&replaced));
                let original = text.to_json()?;
                payloads.push(source_payload(
                    original.clone(),
                    key.clone(),
                    "content",
                    "message",
                    stats.bytes,
                    stats.lines(),
                ));
                {
                    projected_content = Some(Value::String(replaced.clone()));
                }
                replacements.push((original, Value::String(replaced)));
                own_string = true;
            }
        }
        if !own_string && opts.declassify && content.map(|value| value.is_string()).transpose()?.unwrap_or(false) {
            let (stats, hits) = source_declassify_stats(content, opts)?;
            if hits >= opts.declassify_min_hits {
                let id = format!("{key}#declass");
                let marker = build_marker(
                    &id,
                    "declassified",
                    &Value::Null,
                    "text",
                    stats.bytes,
                    stats.lines(),
                    new_id,
                    opts.drop,
                );
                saved += crate::ir::est_tokens_bytes(stats.bytes, TokenKind::Text).saturating_sub(str_tokens(&marker));
                let original = content.unwrap().to_json()?;
                declassified.push(source_payload(
                    original.clone(),
                    id,
                    "content",
                    "declassified",
                    stats.bytes,
                    stats.lines(),
                ));
                projected_content = Some(Value::String(marker.clone()));
                replacements.push((original, Value::String(marker)));
            }
        }
        let emptied = total_blocks > 0 && omitted.len() == total_blocks;
        if let Some(mirror) = top.get("toolUseResult").filter(|_| eligible_result || dropped_result) {
            if !mirror.is_null()? {
                let stats = if mirror.is_string()? {
                    Some(source_text_stats(mirror)?)
                } else {
                    None
                };
                let size = match &stats {
                    Some(stats) => stats.bytes,
                    None => value_byte_size_source(mirror)?,
                };
                // Under `--plan`, only replace `toolUseResult` when a surviving `tool_result` was
                // marker-replaced (never overwrite a kept sibling's `toolUseResult` with a dropped
                // result's marker!), or stash it when all blocks on the record were dropped.
                let eligible = match &opts.plan {
                    Some(_) => replaced_result || (dropped_result && emptied),
                    None => size > opts.min_size,
                };
                if eligible
                    && !stats
                        .as_ref()
                        .is_some_and(|stats| stats.prefix.starts_with(MARKER_PREFIX))
                {
                    let chosen = match &opts.plan {
                        Some(_) if replaced_result => replaced_mirror,
                        Some(_) => dropped_mirror,
                        None => first_mirror,
                    };
                    let (mirror_base, mirror_tuid) = match chosen {
                        Some((base, tuid)) => (Some(base), tuid),
                        None => (None, None),
                    };
                    let id = format!("{}{TUR_SUFFIX}", mirror_base.unwrap_or_else(|| key.clone()));
                    let kind = if tur_is_image_source(mirror)? { "image" } else { "text" };
                    let line_count = stats.as_ref().map(SourceTextStats::lines).unwrap_or(1);
                    let (name, input) = source_tool_metadata(source, mirror_tuid.as_deref(), tools)?;
                    let status = result_status(false, Some(mirror), stats.as_ref())?;
                    let marker = build_marker(
                        &id,
                        &name,
                        &input,
                        &format!("{kind}{status}"),
                        size,
                        line_count,
                        new_id,
                        opts.drop,
                    );
                    let original = mirror.to_json()?;
                    if opts.plan.is_some() {
                        planned_report.bytes_saved += (size as u64).saturating_sub(marker.len() as u64);
                    }
                    if replaced_result || opts.plan.is_none() {
                        replacements.push((original.clone(), Value::String(marker)));
                    }
                    payloads.push(SourcePayload {
                        original,
                        entry: SidecarEntry {
                            id,
                            slot: "toolUseResult".into(),
                            name,
                            input,
                            content: Value::Null,
                            size,
                            line_count,
                            kind: kind.into(),
                        },
                    });
                }
            }
        }
        payloads.extend(declassified);
        if payloads.is_empty() {
            return Ok(None);
        }
        if !omitted.is_empty() {
            // Claude Code writes one block per record, so this is usually `[]` (the record is then
            // removed after staging). A rarer mixed record materializes its kept blocks once.
            let mut array = Vec::with_capacity(kept_blocks.len());
            for block in &kept_blocks {
                let mut bytes = Vec::new();
                block.with_view(|view| view.write_canonical_replacing(&replacements, &mut bytes))?;
                array.push(serde_json::from_slice(&bytes)?);
            }
            if let Some(content) = content {
                replacements.push((content.to_json()?, Value::Array(array)));
            }
        }
        let mut estimate = if !content.map(|value| value.is_array()).transpose()?.unwrap_or(false) {
            match projected_content.as_ref() {
                Some(value) => est_content(value),
                None => content
                    .map(|c| est_content_source(c, &[]))
                    .transpose()?
                    .unwrap_or_default(),
            }
        } else {
            Est::default()
        };
        for (index, block) in block_sources.into_iter().enumerate() {
            if omitted.contains(&index) {
                continue;
            }
            if let Some(projected) = projected_blocks.get(&index) {
                estimate.add(est_block(projected));
                continue;
            }
            block.with_view(|view| {
                estimate.add(est_block_source(view, &replacements)?);
                Ok(())
            })?;
        }
        Ok(Some(SourcePrune {
            record: record.clone(),
            replacements,
            payloads,
            saved,
            estimate,
            images,
            planned: planned_report,
            emptied_by_plan: emptied && omitted_by_plan > 0,
            emptied_by_thinking: emptied && omitted_by_plan == 0,
        }))
    })?;
    Ok(planned)
}

/// `--plan` on an attachment named by `uuid`: each `rendered[].content` (what the model is
/// sent on resume) and each `renderedInHumanTurn[].content` goes behind a marker, the précis
/// said once. The `attachment` payload itself stays: the harness reads the record's kind from
/// it and no prompt text.
fn source_attachment_prune(
    source: &crate::json::JsonSource,
    range: Range,
    opts: &PruneOptions,
    new_id: &str,
) -> Result<Option<SourcePrune>> {
    use crate::harness::store::document::Fields;
    let record = source.validated_range(range.offset, range.len)?;
    record.with_view(|view| {
        let Some(top) = Fields::parse(view, &["uuid", "rendered", "renderedInHumanTurn"])? else {
            return Ok(None);
        };
        let Some(uuid) = top.string("uuid")? else {
            return Ok(None);
        };
        let Some(planned) = opts
            .plan
            .as_ref()
            .and_then(|plan| plan.message(Some(&uuid)))
            .filter(|planned| planned.replaces())
        else {
            return Ok(None);
        };
        let mut out = SourcePrune {
            record: record.clone(),
            replacements: Vec::new(),
            payloads: Vec::new(),
            saved: 0,
            estimate: Est::default(),
            images: 0,
            planned: PlanReport::default(),
            emptied_by_plan: false,
            emptied_by_thinking: false,
        };
        let mut first = true;
        for (field, tag) in [("rendered", 'r'), ("renderedInHumanTurn", 'h')] {
            let Some(items) = top.get(field).map(|v| v.array()).transpose()?.flatten() else {
                continue;
            };
            for (index, item) in items.enumerate() {
                let Some(item) = Fields::parse(item?, &["content"])? else {
                    continue;
                };
                let Some(text) = item.get("content") else { continue };
                if !text.is_string()? {
                    continue;
                }
                if plan::is_marker(text)? {
                    if tag == 'r' {
                        out.estimate.tokens += BLOCK_TOKENS + source_string_tokens(text)?;
                    }
                    continue;
                }
                let stats = source_text_stats(text)?;
                let id = format!("{uuid}#{tag}{index}");
                let marker = build_marker(
                    &id,
                    "attachment",
                    &Value::Null,
                    "text",
                    stats.bytes,
                    stats.lines(),
                    new_id,
                    opts.drop,
                );
                let replaced = match (planned, first) {
                    (plan::Planned::Precis { .. }, true) => plan::replacement(&marker, planned, None),
                    _ => marker,
                };
                if first {
                    match planned {
                        plan::Planned::Precis { .. } => out.planned.precis += 1,
                        _ => out.planned.pointer += 1,
                    }
                }
                first = false;
                out.planned.bytes_saved += (stats.bytes as u64).saturating_sub(replaced.len() as u64);
                if tag == 'r' {
                    // Only `rendered` is priced: it is what a resumed request carries.
                    out.saved +=
                        crate::ir::est_tokens_bytes(stats.bytes, TokenKind::Text).saturating_sub(str_tokens(&replaced));
                    out.estimate.tokens += BLOCK_TOKENS + str_tokens(&replaced);
                }
                let original = text.to_json()?;
                out.payloads.push(source_payload(
                    original.clone(),
                    id,
                    "content",
                    "attachment",
                    stats.bytes,
                    stats.lines(),
                ));
                out.replacements.push((original, Value::String(replaced)));
            }
        }
        Ok((!out.payloads.is_empty()).then_some(out))
    })
}
fn source_payload(
    original: crate::Json,
    id: String,
    slot: &str,
    name: &str,
    size: usize,
    line_count: usize,
) -> SourcePayload {
    SourcePayload {
        original,
        entry: SidecarEntry {
            id,
            slot: slot.into(),
            name: name.into(),
            input: Value::Null,
            content: Value::Null,
            size,
            line_count,
            kind: "text".into(),
        },
    }
}

#[derive(Default)]
struct SourceTextStats {
    bytes: usize,
    newlines: usize,
    last: Option<u8>,
    prefix: String,
}
impl SourceTextStats {
    fn append(&mut self, text: &str) {
        if self.prefix.len() < 80 {
            self.prefix.extend(text.chars().take(80 - self.prefix.len()));
        }
        self.bytes += text.len();
        self.newlines += memchr::memchr_iter(b'\n', text.as_bytes()).count();
        if let Some(byte) = text.as_bytes().last() {
            self.last = Some(*byte);
        }
    }
    fn lines(&self) -> usize {
        (self.newlines + usize::from(self.last.is_some_and(|byte| byte != b'\n'))).max(1)
    }
}
fn source_text_stats(value: crate::json::JsonView<'_>) -> Result<SourceTextStats> {
    let mut stats = SourceTextStats::default();
    value.for_each_str_chunk(|chunk| {
        stats.append(chunk);
        Ok(())
    })?;
    Ok(stats)
}
fn classify_source(value: crate::json::JsonView<'_>) -> Result<(String, usize, usize, u64)> {
    use crate::harness::store::document::Fields;
    if value.is_string()? {
        let stats = source_text_stats(value)?;
        return Ok((
            "text".into(),
            stats.lines(),
            0,
            crate::ir::est_tokens_bytes(stats.bytes, TokenKind::ToolResult),
        ));
    }
    let Some(blocks) = value.array()? else {
        return Ok(("none".into(), 1, 0, 0));
    };
    let mut text = SourceTextStats::default();
    let mut images = 0;
    let mut tokens = 0;
    let mut any = false;
    for block in blocks {
        any = true;
        let original = block?;
        let Some(block) = Fields::parse(original, &["type", "text"])? else {
            tokens += crate::ir::est_tokens_bytes(usize::try_from(original.canonical_len()?)?, TokenKind::ToolResult);
            continue;
        };
        match block.string("type")?.as_deref() {
            Some("text") => {
                if let Some(value) = block.get("text") {
                    if value.is_string()? {
                        if text.bytes != 0 {
                            text.append("\n");
                        }
                        let before = text.bytes;
                        value.for_each_str_chunk(|chunk| {
                            text.append(chunk);
                            Ok(())
                        })?;
                        tokens += crate::ir::est_tokens_bytes(text.bytes - before, TokenKind::ToolResult);
                    }
                }
            }
            Some("image") => {
                images += 1;
                tokens += IMAGE_TOKENS;
            }
            _ => {
                tokens +=
                    crate::ir::est_tokens_bytes(usize::try_from(original.canonical_len()?)?, TokenKind::ToolResult);
            }
        }
    }
    let kind = match (images > 0, text.bytes > 0, any) {
        (true, true, _) => "mixed",
        (true, false, _) => "image",
        (false, true, _) | (false, false, true) => "text",
        _ => "none",
    };
    Ok((kind.into(), text.lines(), images, tokens))
}
fn source_tool_metadata(
    source: &crate::json::JsonSource,
    id: Option<&str>,
    tools: &HashMap<String, (String, Range, usize)>,
) -> Result<(String, Value)> {
    let Some((name, range, index)) = id.and_then(|id| tools.get(id)) else {
        return Ok(("unknown".into(), Value::Null));
    };
    let input = source.validated_range(range.offset, range.len)?.with_view(|tool| {
        let Some(message) = tool.get("message")? else {
            return Ok(Value::Null);
        };
        let Some(content) = message.get("content")? else {
            return Ok(Value::Null);
        };
        let Some(mut blocks) = content.array()? else {
            return Ok(Value::Null);
        };
        let Some(block) = blocks.nth(*index).transpose()? else {
            return Ok(Value::Null);
        };
        Ok(block
            .get("input")?
            .map(|input| input.resolve().map(|value| value.into_owned()))
            .transpose()?
            .unwrap_or(Value::Null))
    })?;
    Ok((name.clone(), input))
}
fn tur_is_image_source(value: crate::json::JsonView<'_>) -> Result<bool> {
    use crate::harness::store::document::Fields;
    let Some(fields) = Fields::parse(value, &["type", "file"])? else {
        return Ok(false);
    };
    if fields.string("type")?.as_deref() == Some("image") {
        return Ok(true);
    }
    let Some(file) = fields
        .get("file")
        .map(|file| Fields::parse(file, &["base64", "type"]))
        .transpose()?
        .flatten()
    else {
        return Ok(false);
    };
    Ok(file.get("base64").is_some() || file.string("type")?.is_some_and(|ty| ty.starts_with("image/")))
}

/// One sidecar line, written field by field in [`SidecarEntry`]'s order, the original payload
/// through the shared canonical source writer.
fn write_source_payload(payload: &SourcePayload, writer: &mut impl Write) -> Result<()> {
    let e = &payload.entry;
    let mut o = crate::harness::wire::write::ObjectWriter::new(writer)?;
    o.field("id", &e.id)?;
    o.field("slot", &e.slot)?;
    o.field("name", &e.name)?;
    o.field("input", &e.input)?;
    o.field_with("content", |mut w| {
        if e.slot == "input" {
            // Prune selects this range directly in the original native JSONL. Keep the
            // spelling of its arguments, including whitespace, escapes and key order.
            let crate::Json::Source(raw) = &payload.original else {
                bail!("expected original transcript range for tool input");
            };
            let file = std::fs::File::open(raw.path())?;
            let source = raw.captured_source();
            source.check_metadata(file.metadata()?)?;
            let bytes = ranges::reader(
                &file,
                Range {
                    offset: raw.offset(),
                    len: raw.len(),
                },
            )?;
            crate::projection::write_json_string(&mut w, bytes)?;
            source.check()
        } else {
            payload.original.write_canonical(&mut w)
        }
    })?;
    o.field("size", e.size)?;
    o.field("line_count", e.line_count)?;
    o.field("kind", &e.kind)?;
    o.finish()?;
    writer.write_all(b"\n")?;
    Ok(())
}

/// Marker evidence follows emitted bytes, including source chunks split by id surgery.
struct MarkerWriter<'a, W> {
    output: &'a mut W,
    tail: Vec<u8>,
    found: bool,
}
impl<'a, W: Write> MarkerWriter<'a, W> {
    fn new(output: &'a mut W) -> Self {
        Self {
            output,
            tail: Vec::new(),
            found: false,
        }
    }
}
impl<W: Write> Write for MarkerWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let n = self.output.write(bytes)?;
        let bytes = &bytes[..n];
        if !self.found {
            let marker = MARKER_PREFIX.as_bytes();
            let mut boundary = self.tail.clone();
            boundary.extend_from_slice(&bytes[..bytes.len().min(marker.len() - 1)]);
            self.found =
                boundary.windows(marker.len()).any(|p| p == marker) || bytes.windows(marker.len()).any(|p| p == marker);
            // Keep only a marker's worth of stream bytes: the head of a chunk never joins the
            // tail wholesale, so the copy stays bounded by `keep`, not by the stream.
            let keep = marker.len() - 1;
            if self.tail.len() + bytes.len() <= keep {
                self.tail.extend_from_slice(bytes);
            } else if bytes.len() >= keep {
                self.tail.clear();
                self.tail.extend_from_slice(&bytes[bytes.len() - keep..]);
            } else {
                self.tail.drain(..self.tail.len() + bytes.len() - keep);
                self.tail.extend_from_slice(bytes);
            }
        }
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.output.flush()
    }
}

struct ReviveOutcome {
    output: ByteSource,
    rewritten: usize,
    honest_tokens: Option<u64>,
    stale_max: Option<u64>,
    inherited_warning: Option<u64>,
}

/// Rewrite trailing recorded usage using an estimated post-prune prompt size (`--revive`).
/// Claude Code checks saved usage before making another provider request. The estimate combines
/// recorded-usage deltas across transcript spans with byte estimates for the content after the last
/// compaction boundary, preferring available recorded evidence. Trailing records that exceed this
/// estimate are rewritten (including nested iteration usage). This changes saved gate metadata;
/// it neither measures the new request nor verifies provider acceptance or behavior on resume.
#[allow(clippy::too_many_arguments)]
fn revive_staged(
    source: &crate::json::JsonSource,
    output: ByteSource,
    parsed: &[Option<Decision>],
    pruned: &[bool],
    before: Option<&[Option<Est>]>,
    windowed: bool,
    estimated_override: Option<u64>,
    revive_estimate: bool,
) -> Result<ReviveOutcome> {
    let window = if windowed {
        0
    } else {
        parsed
            .iter()
            .rposition(|p| p.as_ref().is_some_and(|v| v.facts.is_compact_boundary()))
            .map_or(0, |i| i + 1)
    };
    let (honest, min_implied_overhead) = if revive_estimate {
        (
            outright_window_tokens(parsed, window)
                .unwrap_or_else(|| honest_window_tokens(parsed, pruned, window, false)),
            None,
        )
    } else if let Some(estimated) = estimated_override.filter(|_| windowed) {
        // Window selection already combined recorded deltas with every planned mutation. Do not
        // re-estimate the same output by a second path and then floor one guess with the other.
        (estimated, None)
    } else {
        match before
            .filter(|before| before.len() == parsed.len())
            .and_then(|before| anchored_window_tokens(parsed, before, window))
        {
            Some((est, overhead)) => (est.max(estimated_override.unwrap_or(0)), overhead),
            None => (
                honest_window_tokens(parsed, pruned, window, window == 0 && !windowed)
                    .max(estimated_override.unwrap_or(0)),
                None,
            ),
        }
    };
    let mut rewritten = 0;
    let mut stale_max = 0;
    let mut stage = std::io::BufWriter::with_capacity(64 * 1024, ByteStage::new());
    use std::io::BufRead;
    let output = std::sync::Arc::new(output);
    let mut reader = std::io::BufReader::with_capacity(64 * 1024, output.reader()?);
    let mut position = 0u64;
    for (i, facts) in parsed.iter().enumerate() {
        let total = facts
            .as_ref()
            .filter(|v| !v.sidechain())
            .and_then(|v| v.facts.usage_in)
            .unwrap_or(0);
        let rewrite = i >= window && total > honest;
        let mut start = None;
        let mut end = position;
        // Frame one private staged row without constructing its bytes. Rewritten rows need a
        // trimmed complete-value range; untouched rows still copy their exact framing directly.
        loop {
            let bytes = reader.fill_buf()?;
            anyhow::ensure!(!bytes.is_empty(), "staged transcript ended before its decision roster");
            let newline = memchr::memchr(b'\n', bytes);
            let n = newline.map_or(bytes.len(), |i| i + 1);
            if rewrite {
                let non_whitespace = |byte: &u8| !crate::harness::store::json::is_whitespace(byte);
                if start.is_none() {
                    start = bytes[..n]
                        .iter()
                        .position(non_whitespace)
                        .map(|offset| position + offset as u64);
                }
                if let Some(offset) = bytes[..n].iter().rposition(non_whitespace) {
                    end = position + offset as u64 + 1;
                }
            } else {
                stage.write_all(&bytes[..n])?;
            }
            reader.consume(n);
            position += n as u64;
            if newline.is_some() {
                break;
            }
        }
        if rewrite {
            let start = start.context("usage row has no JSON value")?;
            source.read(
                ReadInput::Backing(output.clone(), start, end - start),
                Validation::Value,
                |view| write_source_usage(view, total, honest, &mut stage),
            )?;
            stage.write_all(b"\n")?;
            rewritten += 1;
            stale_max = stale_max.max(total);
        }
    }
    let inherited_warning = (window == 0 && !windowed && !revive_estimate && rewritten == 0)
        .then_some(min_implied_overhead)
        .flatten()
        .filter(|&o| o > MAX_FIXED_OVERHEAD_TOKENS);
    Ok(ReviveOutcome {
        output: stage.into_inner().map_err(|e| e.into_error())?.finish()?,
        rewritten,
        honest_tokens: (rewritten > 0).then_some(honest),
        stale_max: (rewritten > 0).then_some(stale_max),
        inherited_warning,
    })
}

/// Keep source bodies untouched while applying the established owned usage correction. Only
/// demanded usage metadata is materialized; rich/oversized usage itself retains that fallback.
fn write_source_usage(view: crate::json::JsonView<'_>, total: u64, honest: u64, writer: &mut impl Write) -> Result<()> {
    let usage = view
        .get("message")?
        .map(|message| message.get("usage"))
        .transpose()?
        .flatten();
    let mut replacements = Vec::new();
    if let Some(usage) = usage {
        let mut owned = usage.resolve()?.into_owned();
        if let Some(object) = owned.as_object_mut() {
            pin_usage(object, honest);
            replacements.push((usage.to_json()?, owned));
        }
    }
    // Value's insertion order and final duplicate acceptance remain unchanged. An absent
    // _cv_orig_ctx appends after existing keys, just as Value indexing does. Source children
    // use the shared canonical writer, including the projected usage replacement.
    anyhow::ensure!(view.is_object()?, "usage row is not an object");
    let insert = view.get("_cv_orig_ctx")?.is_none();
    let mut first = true;
    writer.write_all(b"{")?;
    view.for_each_entry(|key, child| {
        if !first {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut *writer, key)?;
        writer.write_all(b":")?;
        child.write_canonical_replacing(&replacements, writer)?;
        first = false;
        Ok(())
    })?;
    if insert {
        if !first {
            writer.write_all(b",")?;
        }
        writer.write_all(b"\"_cv_orig_ctx\":")?;
        serde_json::to_writer(&mut *writer, &total)?;
    }
    writer.write_all(b"}")?;
    Ok(())
}

/// Share of an estimated removal revive credits (measured removals ran up to 1.35× over on the
/// claude-opus-4-6 tokenizer before [`crate::ir::tokenizer_scale`], 1.1× after).
const REVIVE_REMOVAL_CREDIT: f64 = 0.8;
/// Added content (markers, the turns after the last recorded prompt) is charged this much extra.
const REVIVE_ADDED_MARGIN: f64 = 0.1;
/// Final margin on the estimate: a pruned session near the window is held back rather than
/// refused (calibration in the commit that set it).
const REVIVE_SAFETY_MARGIN: f64 = 0.05;
/// Models whose resumed requests were measured counting old thinking signatures (claude-opus-4-6,
/// -4-7, -4-8, -opus-5, -fable-5, all resumed by Claude Code 2.1.299). Removing them frees context
/// only there; for others (claude-fable-5-1, -opus-5-5, -sonnet-5 measured, and any unknown model)
/// revive credits nothing, though their recorded usage once counted them.
const SIGNATURES_COUNTED: [&str; 5] = [
    "claude-opus-4-6",
    "claude-opus-4-7",
    "claude-opus-4-8",
    "claude-opus-5",
    "claude-fable-5",
];
/// Even there the transcript holds more signatures than Claude Code sends (it leaves some out),
/// so a removed signature is credited at this share on top of [`REVIVE_REMOVAL_CREDIT`].
const SIGNATURE_CREDIT: f64 = 0.6;

/// The fixed prompt (system prompt, tool definitions) when no trustworthy recorded prompt implies
/// it: Claude Code 2.1.299 sent 19–36k tokens of it with no MCP servers configured.
const UNKNOWN_OVERHEAD_TOKENS: u64 = 20_000;
/// Largest plausible fixed prompt overhead (system prompt + tool schemas + CLAUDE.md). Recorded
/// prompt sizes exceeding visible content by more than this come from pre-compaction / pre-fold
/// history held outside the window (`#40`).
const MAX_FIXED_OVERHEAD_TOKENS: u64 = 150_000;

/// Outright post-prune window estimate (`--revive-estimate`): [`UNKNOWN_OVERHEAD_TOKENS`] plus
/// visible content on the resumed branch, ignoring inherited recorded prompt usage.
fn outright_window_tokens(parsed: &[Option<Decision>], window: usize) -> Option<u64> {
    let chain = resumed_branch(parsed, window);
    let main = |i: usize| {
        parsed[i]
            .as_ref()
            .filter(|v| !v.sidechain() && chain.as_ref().is_none_or(|c| c.contains(&i)))
    };
    let mut any = false;
    let mut whole = Est::default();
    for i in window..parsed.len() {
        if let Some(v) = main(i) {
            any = true;
            whole.add(v.est);
        }
    }
    if !any {
        return None;
    }
    let model = (window..parsed.len())
        .rev()
        .filter_map(main)
        .find_map(|v| v.facts.model.as_deref().filter(|m| *m != "<synthetic>"))
        .unwrap_or("");
    let scale = crate::ir::tokenizer_scale(model);
    let estimate = (UNKNOWN_OVERHEAD_TOKENS + whole.total()) as f64 / scale;
    Some((estimate * (1.0 + REVIVE_SAFETY_MARGIN)).ceil() as u64)
}

/// The post-prune prompt size, anchored on recorded usage: the last recorded prompt, adjusted by
/// what pruning changed before it, plus everything after it; floored by an outright estimate of
/// the resumed branch plus the fixed overhead the recorded prompts imply.
///
/// Leading recorded prompts after a compaction boundary that still carry pre-compaction sizes
/// (the first unconditionally, plus any subsequent leading responses implying more than
/// [`MAX_FIXED_OVERHEAD_TOKENS`]) are dropped. With no remaining response, only the outright
/// estimate stands.
///
/// Removed thinking signatures are credited only for [`SIGNATURES_COUNTED`] models; everywhere
/// else they are still counted as present (the estimate errs high). `None` when the window holds
/// no turns; otherwise `(estimated_window_tokens, min_implied_overhead)`.
fn anchored_window_tokens(
    parsed: &[Option<Decision>],
    before: &[Option<Est>],
    window: usize,
) -> Option<(u64, Option<u64>)> {
    // Claude Code resumes the branch ending at the newest turn; records on abandoned branches
    // (edits, rewinds) are not sent, so their pruning frees nothing.
    let chain = resumed_branch(parsed, window);
    let main = |i: usize| {
        parsed[i]
            .as_ref()
            .filter(|v| !v.sidechain() && chain.as_ref().is_none_or(|c| c.contains(&i)))
    };
    let lines = |lo: usize, hi: usize| (lo..hi).filter(move |i| main(*i).is_some());
    let pre = |i: usize| before[i].unwrap_or_default();
    let post = |i: usize| main(i).map(|v| v.est).unwrap_or_default();
    lines(window, parsed.len()).next()?;
    // One entry per provider response: the first record carrying its prompt size.
    let mut responses: Vec<(usize, u64)> = Vec::new();
    for i in lines(window, parsed.len()) {
        let total = main(i)?.recorded();
        if total > 0 && responses.last().is_none_or(|(_, t)| *t != total) {
            responses.push((i, total));
        }
    }
    if window > 0 && !responses.is_empty() {
        responses.remove(0);
        let mut lead_prefix = Est::default();
        let mut lead_next = window;
        let mut drop_count = 0;
        for &(at, total) in &responses {
            for i in lines(lead_next, at) {
                lead_prefix.add(pre(i));
            }
            lead_next = at;
            if total.saturating_sub(Est::total(lead_prefix)) > MAX_FIXED_OVERHEAD_TOKENS {
                drop_count += 1;
            } else {
                break;
            }
        }
        if drop_count > 0 {
            responses.drain(..drop_count);
        }
    }
    let model = (window..parsed.len())
        .rev()
        .filter_map(main)
        .find_map(|v| v.facts.model.as_deref().filter(|m| *m != "<synthetic>"))
        .unwrap_or("");
    let size = Est::total;
    let scale = if !model.to_ascii_lowercase().contains("claude-") && responses.len() >= 2 {
        let (mut est_delta, mut rec_delta) = (0u64, 0u64);
        for pair in responses.windows(2) {
            let ((a, ta), (b, tb)) = (pair[0], pair[1]);
            if tb > ta {
                let span_est: u64 = lines(a, b).map(|i| size(pre(i))).sum();
                if span_est > 0 {
                    est_delta = est_delta.saturating_add(span_est);
                    rec_delta = rec_delta.saturating_add(tb - ta);
                }
            }
        }
        if est_delta >= 128 && rec_delta > 0 {
            (est_delta as f64 / rec_delta as f64).clamp(0.5, 2.5)
        } else {
            crate::ir::tokenizer_scale(model)
        }
    } else {
        crate::ir::tokenizer_scale(model)
    };
    let signature_credit = if SIGNATURES_COUNTED.contains(&model) {
        SIGNATURE_CREDIT
    } else {
        0.0
    };

    // Floor: the whole resumed branch, estimated outright, plus the fixed overhead the recorded
    // prompts imply — the smallest excess of any over the content before it, since a transcript
    // that began from history held elsewhere implies far more.
    let mut overhead = None::<u64>;
    let mut prefix = Est::default();
    let mut next = window;
    for &(at, total) in &responses {
        for i in lines(next, at) {
            prefix.add(pre(i));
        }
        next = at;
        let implied = total.saturating_sub(size(prefix));
        overhead = Some(overhead.map_or(implied, |o| o.min(implied)));
    }
    let mut whole = Est::default();
    for i in lines(window, parsed.len()) {
        whole.add(post(i));
    }
    let min_implied_overhead = overhead;
    let overhead = overhead.unwrap_or(UNKNOWN_OVERHEAD_TOKENS);
    let mut estimate = (overhead + size(whole)) as f64 / scale;

    if let Some(&(anchor, recorded)) = responses.last() {
        let mut anchored = recorded as f64;
        for i in lines(window, anchor) {
            let (a, b) = (pre(i), post(i));
            anchored += estimated_usage_delta(a, b, scale, signature_credit);
        }
        for i in lines(anchor, parsed.len()) {
            anchored += size(post(i)) as f64 * (1.0 + REVIVE_ADDED_MARGIN);
        }
        estimate = estimate.max(anchored);
    }
    Some((
        (estimate * (1.0 + REVIVE_SAFETY_MARGIN)).ceil() as u64,
        min_implied_overhead,
    ))
}

/// Record indices on the branch ending at the window's newest turn, walking `parentUuid` (or
/// `logicalParentUuid`) back. `None` when the newest turn records no `parentUuid` (no tree to walk).
fn resumed_branch(parsed: &[Option<Decision>], window: usize) -> Option<HashSet<usize>> {
    let facts = |i: usize| parsed[i].as_ref().map(|v| &v.facts);
    let idx = crate::ir::ParentIndex::from_iter(
        (window..parsed.len()).map(|i| (i, facts(i).and_then(|f| f.uuid.as_deref()))),
    );
    let leaf = (window..parsed.len()).rev().find(|&i| {
        parsed[i].as_ref().is_some_and(|v| {
            !v.sidechain() && matches!(v.facts.ty.as_str(), "user" | "assistant") && v.facts.uuid.is_some()
        })
    })?;
    facts(leaf)?.link()?;
    Some(idx.spine_from(leaf, |i| facts(i).and_then(|f| f.link().flatten())))
}

/// Honest post-prune token size of `parsed[window..]`, combining recorded-usage deltas with byte
/// estimates, **span by span** (a span = the lines covered by one usage record, i.e. everything
/// since the previous record).
///
///  * A span whose content was NOT touched by pruning: the recorded delta is real evidence of its
///    cost, usually HIGHER than the byte estimate — take `max(delta, estimate)` so we never
///    write a figure lower than what the recorded evidence supports.
///  * A span holding a `[PRUNED …]` marker: the recorded delta measured the now-snipped payload, so
///    only the byte estimate of what's actually left is meaningful.
///  * A segment-start record (right after a compaction boundary, or the scan start when
///    `!first_trusted`): its absolute total is not a delta — and after a boundary it's exactly the
///    stale figure revive exists to correct — so its span is byte-estimated too.
///  * Lines after the last record (or when there are no records at all): byte estimate.
///
/// Sidechain lines contribute neither usage nor bytes — they aren't re-sent on the main thread.
fn honest_window_tokens(parsed: &[Option<Decision>], pruned: &[bool], window: usize, first_trusted: bool) -> u64 {
    let span_est = |lo: usize, hi: usize| -> u64 {
        parsed[lo..hi]
            .iter()
            .flatten()
            .filter(|v| !v.sidechain())
            .map(|v| v.est.total())
            .sum()
    };
    let mut sum = 0u64;
    let mut prev = 0u64;
    let mut seg_start = !first_trusted;
    let mut span_start = window;
    for i in window..parsed.len() {
        let Some(v) = &parsed[i] else { continue };
        if v.facts.is_compact_boundary() {
            seg_start = true;
            continue;
        }
        if v.sidechain() {
            continue;
        }
        let total = v.recorded();
        if total == 0 {
            continue;
        }
        let est = span_est(span_start, i + 1);
        let span_pruned = pruned[span_start..=i].iter().any(|p| *p);
        sum += if seg_start || span_pruned {
            est
        } else {
            est.max(total.saturating_sub(prev))
        };
        prev = total;
        seg_start = false;
        span_start = i + 1;
    }
    sum + span_est(span_start, parsed.len())
}

/// `advisor_message` / `compaction` iterations are side requests Claude Code skips when reading
/// context size.
fn is_aux_iteration(it: &Value) -> bool {
    matches!(
        it.get("type").and_then(Value::as_str),
        Some("advisor_message" | "compaction")
    )
}

/// Pin a `usage` record to `honest` context tokens everywhere Claude Code might read it: the
/// top-level counters AND every non-auxiliary entry of `iterations`. Pinning only the top level
/// used to be enough; since Claude Code 2.1.277 prefers the last request iteration, a stale
/// iteration silently defeats the pin — the gate reads the old wall figure and refuses the session
/// client-side (a synthesized "Prompt is too long", no API call). Cache counters are zeroed (a fresh
/// resume has no live cache anyway); output counts are real and left alone.
fn pin_usage(u: &mut serde_json::Map<String, Value>, honest: u64) {
    fn pin(m: &mut serde_json::Map<String, Value>, honest: u64) {
        m.insert("input_tokens".into(), Value::from(honest));
        m.insert("cache_read_input_tokens".into(), Value::from(0u64));
        m.insert("cache_creation_input_tokens".into(), Value::from(0u64));
        if let Some(cc) = m.get_mut("cache_creation").and_then(Value::as_object_mut) {
            cc.insert("ephemeral_1h_input_tokens".into(), Value::from(0u64));
            cc.insert("ephemeral_5m_input_tokens".into(), Value::from(0u64));
        }
    }
    pin(u, honest);
    if let Some(iters) = u.get_mut("iterations").and_then(Value::as_array_mut) {
        for it in iters.iter_mut().filter(|it| !is_aux_iteration(it)) {
            if let Some(m) = it.as_object_mut() {
                pin(m, honest);
            }
        }
    }
}

mod declassify;
use declassify::source_declassify_stats;
mod plan;
use plan::PlanCheck;
pub use plan::{Lines, Plan, PlanAttachments, PlanRefused, PlanReport, Planned, Unsupported};
/// Snip the eligible payloads on one (old) user line, in place. `line_key` (the line's uuid or a
/// file-position fallback) keys sidecar ids for blocks that carry no `tool_use_id` of their own.
mod retrieve;
pub use retrieve::retrieve;
#[cfg(test)]
use retrieve::retrieve_captured;

// ── helpers ───────────────────────────────────────────────────────────────

/// A new session id: v7 (time-ordered), as cv mints every other id.
pub(crate) fn new_uuid() -> String {
    uuid::Uuid::now_v7().to_string()
}

fn str_tokens(s: &str) -> u64 {
    crate::ir::est_str_tokens(s, TokenKind::Text)
}

/// One record's estimated prompt contribution, in the parts revive weighs differently: whether
/// signatures count is decided per session from recorded usage, and removed images are credited
/// cautiously (one image measured anywhere from 1.4k to 4.2k tokens).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Est {
    /// Everything but signatures and images.
    tokens: u64,
    signature: u64,
    images: u64,
}
impl Est {
    fn add(&mut self, other: Est) {
        self.tokens += other.tokens;
        self.signature += other.signature;
        self.images += other.images;
    }
    fn total(self) -> u64 {
        self.tokens + self.signature + self.images * IMAGE_TOKENS
    }
}

/// The same estimator handles owned replacement nodes through an owned view.
fn est_content(content: &Value) -> Est {
    est_content_source(content.into(), &[]).expect("owned JSON has no fallible backing")
}
fn est_block(block: &Value) -> Est {
    est_block_source(block.into(), &[]).expect("owned JSON has no fallible backing")
}

/// A compact key=value summary of the tool's most telling arguments, for the marker.
fn summarize_args(input: &Value) -> String {
    let Some(obj) = input.as_object() else {
        return String::new();
    };
    let key_args = [
        "file_path",
        "command",
        "pattern",
        "query",
        "url",
        "path",
        "description",
        "prompt",
    ];
    let mut picked: Vec<String> = key_args
        .iter()
        .filter_map(|k| obj.get(*k).map(|v| (*k, v)))
        .take(2)
        .map(|(k, v)| fmt_arg(k, v))
        .collect();
    if picked.is_empty() {
        if let Some((k, v)) = obj.iter().next() {
            picked.push(fmt_arg(k, v));
        }
    }
    picked.join(", ")
}

fn result_status(
    is_error: bool,
    mirror: Option<crate::json::JsonView<'_>>,
    stats: Option<&SourceTextStats>,
) -> Result<String> {
    if let Some(mirror) = mirror {
        for field in ["exitCode", "exit_code"] {
            if let Some(value) = mirror.get(field)? {
                if let Some(code) = value.resolve()?.as_i64() {
                    return Ok(format!(" exit {code}"));
                }
            }
        }
    }
    if let Some(code) = stats.and_then(|s| {
        s.prefix
            .lines()
            .next()?
            .strip_prefix("Exit code ")?
            .trim()
            .parse::<i32>()
            .ok()
    }) {
        return Ok(format!(" exit {code}"));
    }
    Ok(if is_error { " error" } else { "" }.into())
}

fn fmt_arg(k: &str, v: &Value) -> String {
    let s = v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
    // Truncate on a char boundary (values can contain multibyte UTF-8).
    let s = if s.chars().count() > 80 {
        format!("{}...", s.chars().take(77).collect::<String>())
    } else {
        s
    };
    format!("{k}={s}").replace(char::is_control, " ")
}

fn retrieval_command(session: &str, id: &str, input: bool) -> String {
    let quote = |arg: &str| {
        if arg.chars().any(char::is_control) {
            let mut word = String::from("$'");
            for byte in arg.bytes() {
                use std::fmt::Write;
                write!(word, "\\x{byte:02x}").expect("writing to a string");
            }
            word.push('\'');
            word
        } else if !arg.starts_with('#')
            && arg.contains('#')
            && arg
                .split('#')
                .filter(|s| !s.is_empty())
                .all(|s| crate::harness::shell_quote(s) == s)
        {
            // A hash inside a word is literal. Preserve established sidecar IDs such as m1#tr0.
            arg.to_owned()
        } else {
            crate::harness::shell_quote(arg)
        }
    };
    if session.starts_with('-') || id.starts_with('-') {
        format!(
            "cv cat{} -- {} {}",
            if input { " --input" } else { "" },
            quote(session),
            quote(id)
        )
    } else {
        format!(
            "cv cat {} {}{}",
            quote(session),
            quote(id),
            if input { " --input" } else { "" }
        )
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_marker(
    id: &str,
    name: &str,
    input: &Value,
    kind: &str,
    size: usize,
    lines: usize,
    session: &str,
    dropped: bool,
) -> String {
    let args = summarize_args(input);
    let args = if args.is_empty() {
        String::new()
    } else {
        format!(" {args}")
    };
    let label = kind.replace("mixed", "text+image");
    // Under --drop the payload is destroyed — never advertise a retrieval that can't work.
    let tail = if dropped {
        "dropped (no sidecar)".to_string()
    } else {
        format!("retrieve: {}", retrieval_command(session, id, false))
    };
    let id = id.escape_debug();
    let name = name.escape_debug();
    let session = session.escape_debug();
    format!("{MARKER_PREFIX}{id} tool={name}{args} | {label} {size}B/{lines}L | session={session} | {tail}]")
}

/// Recursively copy a directory tree (used to carry `subagents/`/`workflows/` into the new session).
/// Copy the session's resource directory into a private staged directory beside `dst`.
fn stage_resources(src: &Path, dst: &Path) -> Result<crate::publish::StagedDir> {
    // Replacing `dst` deletes the tree it held; that must never hold the source.
    if let (Ok(src), Ok(dst)) = (std::fs::canonicalize(src), std::fs::canonicalize(dst)) {
        anyhow::ensure!(
            !src.starts_with(dst),
            "resource destination contains the source resources"
        );
    }
    let staged = crate::publish::StagedDir::beside(dst, "prune-resources")?;
    copy_dir(src, staged.path()).with_context(|| format!("copying session resources to {}", dst.display()))?;
    Ok(staged)
}

/// Copy `src` into `dst`, a directory this operation just created: every entry is new.
fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            std::fs::create_dir(&to)?;
            copy_dir(&from, &to)?;
        } else {
            let mut source = std::fs::File::open(&from)?;
            let mut target = std::fs::OpenOptions::new().write(true).create_new(true).open(&to)?;
            std::io::copy(&mut source, &mut target)?;
            target.set_permissions(source.metadata()?.permissions())?;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
#[path = "prune/sidecar_tests.rs"]
mod sidecar_tests;

#[cfg(test)]
#[path = "prune/plan_tests.rs"]
mod plan_tests;

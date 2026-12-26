//! `cv` — the clustervision CLI.
//!
//! This file holds only the clap surface (`Cli`/`Cmd`), the command groups, and the dispatch into
//! the per-command modules under `cmd/`; shared helpers live in `util.rs`.
//!
//! Interface v2 (0.11.0, `docs/INTERFACE-V2.md`): one verb per act, the same flag means the same
//! thing everywhere, snake_case JSON, no hidden commands. A name removed in the current release is
//! a hidden stub that errors with a pointer and exits 2 — never an alias that works — and the
//! stub itself goes at the next release (the 0.11 tombstones left at 0.15).

#[cfg(all(test, feature = "probe-heap"))]
#[global_allocator]
static ALLOCATOR: cv_testkit::heap::Allocator = cv_testkit::heap::Allocator;

mod cmd;
mod http;
mod util;

/// A hermetic world whose environment this thread's library calls read (see `cv_core::env`).
#[cfg(test)]
fn test_world(tag: &str) -> cv_testkit::InProcess<cv_core::env::Isolated> {
    cv_testkit::World::in_process(tag, cv_core::env::Env::enter_isolated)
}

use anyhow::{Context, Result};
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use cmd::hooks::{HookName, HooksCmd};
use cmd::task::TaskCmd;
use cmd::{
    archive, blame, browse, bus, cat, config, doctor, events, formats, hooks, pack, port, recipes, reshape, schema,
    search, serve, session_reports, share, task, tools, view, workflow,
};
use std::path::PathBuf;
use util::{usage, UsageError, WindowArgs};

/// Version with the embedded build commit (set by build.rs; "unknown" outside git), so the
/// binary in your PATH is checkable against source.
const BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("CV_BUILD_SHA"), ")");

/// The clap tree is well-formed (debug asserts: conflicting ids, bad defaults, …).
/// Building the clap tree is deep: `Cli::command()` for every command with its args is a
/// large stack frame in a debug build, and the default 2 MB test-thread stack overflows on
/// it (the binary's main thread has 8 MB and is fine). Run the tree-building tests on a
/// thread sized like main.
#[cfg(test)]
pub(crate) fn on_main_sized_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn")
        .join()
        .expect("test thread panicked");
}

/// The command groups `cv --help` prints and `cv schema --commands` reports. clap renders
/// subcommands as one flat list (its `next_help_heading` tags *arguments*), so the grouping lives
/// here; `groups_cover_every_visible_command` keeps this table and the `Cmd` enum in lockstep.
pub(crate) const GROUPS: &[(&str, &[&str])] = &[
    (
        "Read",
        &[
            "ls", "show", "cat", "search", "events", "touched", "tools", "workflow", "lanes", "stats", "blame",
            "doctor",
        ],
    ),
    (
        "Reshape",
        &[
            "prune", "rewind", "distill", "adopt", "retire", "splice", "port", "resume",
        ],
    ),
    ("Export", &["export", "dataset", "pack"]),
    ("Fleet & live", &["task", "bus", "watch", "archive", "serve", "share"]),
    (
        "System",
        &["index", "config", "schema", "formats", "recipes", "hooks", "hook"],
    ),
];

/// The group a visible command belongs to (`None` for hidden stubs and unknown names).
pub(crate) fn group_of(name: &str) -> Option<&'static str> {
    GROUPS.iter().find(|(_, cmds)| cmds.contains(&name)).map(|(g, _)| *g)
}

const RECIPES_FOOTER: &str = "run `cv recipes` for the agent quickstart";

/// The grouped command listing that replaces clap's flat `Commands:` block — every visible
/// subcommand under its group, each with clap's own `about` line, then the recipes pointer.
fn grouped_help(cmd: &clap::Command) -> String {
    let width = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .map(|s| s.get_name().len())
        .max()
        .unwrap_or(8);
    let mut out = String::from("Commands:\n");
    for (group, names) in GROUPS {
        out.push_str(&format!("  {group}\n"));
        for name in names.iter() {
            let Some(sub) = cmd.get_subcommands().find(|s| s.get_name() == *name) else {
                continue;
            };
            let about = sub.get_about().map(|a| a.to_string()).unwrap_or_default();
            out.push_str(&format!("    {name:<width$}  {about}\n"));
        }
    }
    out.push('\n');
    out.push_str(RECIPES_FOOTER);
    out
}

#[derive(Parser)]
#[command(
    name = "cv",
    version = BUILD_VERSION,
    about = "clustervision — search, read, and port AI agent sessions across harnesses",
    help_template = "{before-help}{about-with-newline}\n{usage-heading} {usage}\n\nOptions:\n{options}\n{after-help}"
)]
struct Cli {
    /// Leave cv's stores untouched (also CV_FROZEN=1 or CV_FROZEN=true). Normally full reads
    /// record counts and affordances, and events refreshes stale sessions for later reads. Frozen
    /// reads record nothing: events streams stale sessions, ls keeps unknown counts as a dash,
    /// hooks enforce guards without writing telemetry, and scan/usage caches are not saved.
    /// Commands that write stores or sessions exit 2.
    #[arg(long, global = true)]
    frozen: bool,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Args, Default, Clone, Copy)]
pub(crate) struct RecoveryArgs {
    /// Recover original turns through a compaction, plus matching late deliveries.
    #[arg(long)]
    uncompact: bool,
    /// Select the Nth compaction (one-based). Recovery defaults to the latest.
    #[arg(long, value_name = "N")]
    pre_compaction: Option<usize>,
}

/// Shared semiauthoritative fleet query selectors (`--place`, `--as-of`, `--max-staleness`).
#[derive(clap::Args, Default, Clone, Debug)]
pub(crate) struct AuthorityArgs {
    /// Restrict to places (producers) matching this glob pattern (`local`, `laptop-*`, `sbx-*`).
    #[arg(long, value_name = "GLOB")]
    pub place: Option<String>,
    /// Pin read to hub generation N (`hub_generations.generation`) for repeatable snapshot queries.
    #[arg(long = "as-of", value_name = "GEN")]
    pub as_of: Option<u64>,
    /// Fail closed (exit 2) when any selected unsealed place exceeds this staleness bound (`30s`, `5m`, `1h`).
    #[arg(long = "max-staleness", value_name = "DUR")]
    pub max_staleness: Option<String>,
}

impl AuthorityArgs {
    pub fn is_active(&self) -> bool {
        self.place.is_some() || self.as_of.is_some() || self.max_staleness.is_some()
    }
}

#[derive(Subcommand)]
enum Cmd {
    /// List discovered sessions across all harnesses.
    Ls {
        /// Only this harness (claude, codex, grok, opencode, gemini, cursor, kimi, kimi-code,
        /// qwen, cline, roo, continue, lmstudio, hermes, goose, zed, openclaw, …).
        #[arg(long)]
        harness: Option<String>,
        /// Only sessions whose cwd contains this substring.
        #[arg(long)]
        cwd: Option<String>,
        /// Query calculus to filter rows, e.g. `model:fable`, `harness:codex msgs>=50`,
        /// `after:2026-06-01 widget` (implicit AND; see `cv schema`). A `model:` term forces a
        /// parse of each candidate (the catalog doesn't store the model), so pair it with cheap
        /// terms like `harness:`/`cwd:` to keep it fast.
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Max rows to show.
        #[arg(long, default_value_t = 40)]
        limit: usize,
        /// Sort key: updated (default), created, or messages.
        #[arg(long = "sort-by", default_value = "updated", value_parser = ["updated", "created", "messages"])]
        sort_by: String,
        /// Print the shown rows oldest-first (ascending): the same newest `--limit` rows, read as
        /// a feed. `cv ls --sort-by updated --asc` is what `cv timeline` used to print.
        #[arg(long)]
        asc: bool,
        /// Force a full fleet re-discovery instead of trusting the catalog's staleness probe.
        #[arg(long)]
        fresh: bool,
        /// Emit the rows as one JSON array of session rows (`id, harness, path, cwd, title,
        /// created_at, updated_at, message_count, size_bytes`) instead of the table — the same rows
        /// the table would show (all filters, sort, and --limit respected). Nothing else goes to
        /// stdout, so the output pipes cleanly.
        #[arg(long)]
        json: bool,
        /// (--json only) Enrich each row with transcript-derived `git` (branch/commit/remote, as
        /// `cv show --json` emits it) and `display_title` (the title with a first-real-user-text
        /// fallback). Costs one lazy transcript parse per emitted row — O(--limit), not the whole
        /// fleet — so plain `ls --json` stays catalog-cheap; opt in when you need these fields. A
        /// row whose transcript cannot be read carries `enrich_error` instead.
        #[arg(long)]
        enrich: bool,
        /// Only sessions under way now, each with what its harness's live stores say of it: the
        /// turn it is in, its goal, the messages queued for it, and when each store last said so
        /// (`--json`: the session row plus `now`, rows as `show --kind now` prints them). A
        /// harness cv reads no such store of is listed while its transcript changes.
        #[arg(long, conflicts_with_all = ["enrich", "place", "as_of", "sort_by", "asc"])]
        now: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Print a single session (by `harness:id` or a unique id prefix).
    Show {
        /// Session ID/prefix or individual transcript path; use harness:path to select the reader.
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Emit the raw unified IR as JSON instead of a rendered transcript.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        window: WindowArgs,
        /// Instead of the transcript, list the sub-agent forest this session spawned — each
        /// direct/`Workflow` sub-agent with its type, journaled outcome (workflow agents), and
        /// final return value. The second dimension of a Claude session.
        #[arg(long)]
        subagents: bool,
        /// Render one specific sub-agent's transcript by its `agent-…` id (or id-prefix), resolved
        /// relative to this parent session. Sub-agents aren't in the main pool, so they're read
        /// through their parent.
        #[arg(long)]
        agent: Option<String>,
        /// Read the pre-compaction span: the messages before a compaction boundary (the context a
        /// continued agent lost). Defaults to the FIRST boundary; pass `--pre-compaction <N>` for
        /// the Nth (1-based). It sets the window for you, so it excludes the window flags.
        #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "1",
              conflicts_with_all = ["first", "last", "range", "around"])]
        pre_compaction: Option<usize>,
        /// Instead of the transcript, the message threading — a DAG when messages carry
        /// `parent_id`, else a numbered list — then the sub-agent forest, over the whole session.
        /// With `--json`, the IR itself: every message carries the same `parent_id`.
        #[arg(long, conflicts_with_all = ["kind", "subagents", "agent", "pre_compaction"])]
        tree: bool,
        /// `overview`: initial/recent requests, workers, referenced files and commands, with bounded excerpts.
        /// Other message kinds, comma-separated, select a compact view. `prompt,answer`: what
        /// the person said — every typed prompt and question-tool answer with its index and
        /// timestamp, printed whole (`--json`: `index, timestamp, kind, text` rows; window flags
        /// and `--max-bytes` slice the projected rows). `compaction_boundary,compaction_summary`: every compaction seam — trigger,
        /// pre-compaction size, the summary that seeded the next window (`--json`: one row per
        /// boundary with its `pre_compaction_span`). An affordance — `plan`, `goal`, `schedule`,
        /// `background_job`, `subagent_spawn`, `subagent_return`, `skill`, `hook`, `question`,
        /// `approval`, `checkpoint`, `branch`, `fork`, `model_change`, or `affordances` for all —
        /// lists those rows across harnesses, side stores included (`--json`: `kind, action,
        /// index, timestamp, tool, tool_use_id, summary, items, source` rows).
        /// `now`: what the session is doing by its harness's live stores — `activity`, `goal`,
        /// `queued` — with the state in the harness's word (`status`) and when the store last
        /// wrote it (`as_of`); the conversation is not read. `memory`: what was kept of it.
        /// `context`: saved per-call usage, context limits and compaction boundaries; window
        /// flags select context rows, retaining original message indices for --around.
        /// `files`: every file read, write and edit with its result and how far it is verified
        /// (a later git commit, the checkout, or reconstruction from the transcript).
        #[arg(long, value_name = "KIND,…", conflicts_with = "subagents")]
        kind: Option<String>,
        /// With the compaction kinds: print each summary in full, not just its head.
        #[arg(long, requires = "kind")]
        summaries: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Print one tool call's full output, wherever it lives: inline in the transcript, in a
    /// `prune` sidecar, or in a persisted-output file. `--input` prints the call's arguments instead.
    Cat {
        /// The session (`harness:id` or a unique id prefix).
        session: String,
        /// The tool call's id (`toolu_…`, `call_…`, …) — as `cv show`/`cv tools --timeline` print it.
        tool_use_id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Print the tool call's input (its arguments, as JSON) instead of its output.
        #[arg(long)]
        input: bool,
    },
    /// Full-text search across all session content.
    Search {
        #[arg(required_unless_present = "batch", conflicts_with = "batch")]
        query: Option<String>,
        /// Read JSON query strings or `{"query", "refresh"}` / `{"refresh": true}` request objects
        /// from stdin, one per line, over one pinned index snapshot. Emits one JSON answer,
        /// refresh ack, or error per line; no discovery, live reads or current-source freshness
        /// checks. Filters and stored previews describe indexed revisions.
        #[arg(long, conflicts_with_all = ["scan", "exact", "filter_query", "live_bytes", "all"])]
        batch: bool,
        /// List every match on its own: each sub-agent, which otherwise shares one hit with the
        /// session that started it, and derived fold, splice, distill, and rewind copies, which
        /// otherwise collapse to their fullest session.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        harness: Option<String>,
        /// Only sessions whose cwd contains this substring.
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,
        /// Query calculus to filter candidate sessions before ranking (same as `cv ls -q`; see `cv schema`).
        #[arg(long = "query", short = 'q', value_name = "QUERY")]
        filter_query: Option<String>,
        /// Hits to show. Every match is still counted: the footer says `N of M matches`.
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Stream every top-level transcript live (case-insensitive substring match across each
        /// session's whole searchable exchange) instead of reading the full-text index: slow, skips
        /// folded-in sub-agent lanes, and is never taken unasked. Without it `cv search` answers
        /// from the index, which refreshes itself in the background, and says how far it covers.
        #[arg(long)]
        scan: bool,
        /// Match a literal substring with the trigram index and revision-verified source text.
        #[arg(long, conflicts_with = "scan")]
        exact: bool,
        /// Which text to match: `exchange` (default: what the person asked, what the model
        /// replied and ran, what came back), `context` (what surrounds it: injected instruction
        /// files, system prompts, skill bodies, hook output, notices, compaction summaries), or
        /// `all`. Context repeats across sessions, so it is matched only when asked for.
        #[arg(long, value_name = "exchange|context|all", conflicts_with = "scan")]
        kind: Option<String>,
        /// Also find the sessions that changed since the index read them (slow: it looks at every
        /// session) and read them live from where the index stopped, newest first, at most BYTES
        /// of source; the footer names what the budget left out. 0 only counts them. Without this,
        /// `$CV_LIVE_BYTES` (bytes, or `all`) and then the config's `[search] live_bytes` decide,
        /// and with neither the index alone answers.
        #[arg(long, value_name = "BYTES", conflicts_with = "scan")]
        live_bytes: Option<u64>,
        /// Seconds the live read may take (0: no bound). A session not started then is not read,
        /// one under way is dropped, and the footer counts them; the index answers for them as it
        /// last saw them. Unset: `$CV_SEARCH_WALL_SECS`, else the config's `[search] wall_secs`,
        /// else 20.
        #[arg(long, value_name = "SECS", conflicts_with = "scan")]
        wall_secs: Option<u64>,
        /// Emit `{"hits": [...], "total": M}` instead of the table — the same hits in the same
        /// order (--harness/--cwd/-q/--limit respected), each a session row (`id, harness,
        /// path, cwd, title, created_at, updated_at, message_count, size_bytes`) plus `score`, `snippet`,
        /// the sub-agent provenance `agent_id`/`parent_id`/`workflow`, and `more_agents`, how many
        /// more of the session's sub-agents matched; `total` counts every session that matched,
        /// a sub-agent's as its session's (with --all, each). Nothing else goes to stdout.
        #[arg(long)]
        json: bool,
        /// Report per-query logical read accounting (`basis = "logical_app_reads"`, index docs
        /// examined, stored previews used, discovery sessions, source sessions/bytes read, and
        /// setup/evaluation microseconds): under `"work"` in `--json`, or on stderr otherwise.
        #[arg(long)]
        stats: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// List what a session DID: its extracted events (file edits/reads, commands, errors).
    ///
    /// Events are ingested during `cv index`; a session that isn't cataloged yet (or whose file
    /// changed since) is ingested on the spot — one streamed pass, large content stays on disk.
    /// This read command writes derived events and counts to cv's catalog; it never changes
    /// harness transcripts. Use global --frozen (or CV_FROZEN=1) to stream stale events without
    /// publishing them or updating other cv stores; see --frozen in the global options.
    Events {
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Only this kind: file_edit, file_read, command, tool, or error.
        #[arg(long)]
        kind: Option<String>,
        /// Also extract events from every sub-agent this session spawned (the forest), attributed
        /// to each agent — so a session's *full* activity (incl. what its Task/Workflow agents did)
        /// is visible, not just the orchestrator's own tool calls.
        #[arg(long)]
        subagents: bool,
        /// Emit the events as one JSON array (snake_case keys) instead of the table. Every
        /// target and detail is whole: the full command, the full error text.
        #[arg(long)]
        json: bool,
        /// Print each table cell whole (newlines as spaces). Without it the target column is
        /// shortened to 90 characters and the detail line to 100, a cut marked with `…`.
        #[arg(long, conflicts_with = "json")]
        wide: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Sessions that touched a file — every session with a file_edit/file_read event on its path.
    ///
    /// The path is matched absolutely and by suffix, so `cv touched src/ir.rs` finds sessions
    /// that edited `/any/repo/src/ir.rs`. Run `cv index` first to (re)ingest events.
    Touched {
        path: String,
        /// Only sessions that EDITED the file (drop read-only appearances).
        #[arg(long)]
        edits_only: bool,
        /// Emit the rows as one JSON array (snake_case keys) instead of the table.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Cross-agent tool analytics: per-agent histograms, which-agent-used-what, aggregate usage,
    /// and a tool-call timeline — across the orchestrator and its whole sub-agent forest.
    Tools {
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// One agent's histogram ("which tools did agent X use"): its full id, or a unique prefix
        /// (several matches exit 2). `<orchestrator>` for the parent. With `--timeline` it narrows
        /// the timeline instead.
        #[arg(long)]
        agent: Option<String>,
        /// Which agents used this tool, across the forest (ranked by count). Not with `--agent`
        /// unless `--timeline` narrows by both.
        #[arg(long)]
        tool: Option<String>,
        /// Restrict the analytics to one workflow run's agents.
        #[arg(long)]
        workflow: Option<String>,
        /// Per-agent breakdown (one row per agent) instead of the aggregate histogram.
        #[arg(long, conflicts_with_all = ["agent", "tool", "timeline"])]
        across: bool,
        /// The time-ordered tool-call timeline (optionally narrowed with `--agent`).
        #[arg(long)]
        timeline: bool,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// A `Workflow`-tool run, first-class: its phase tree, the agents under each phase with their
    /// outcomes, run totals, and the driving script. Without `<run_id>`, lists the session's runs.
    Workflow {
        /// The session that launched the workflow — or a workflow NAME, resolved fleet-wide.
        id: String,
        /// The workflow run id (`wf_…`, or a unique prefix) or the workflow's name. Omit to list
        /// all runs.
        run_id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// Emit the structured workflow (phases → agents → outcomes) as JSON.
        #[arg(long)]
        json: bool,
        /// Also print the driving workflow script (the JS that fanned out the agents).
        #[arg(long)]
        script: bool,
        /// Print each agent's FULL journaled return value (the state file keeps only a ~400-char
        /// preview; the complete results live in the run's journal).
        #[arg(long)]
        results: bool,
        /// Follow a LIVE run: stream agent state transitions as they land in the state file, then
        /// render the full run when it reaches a terminal status.
        #[arg(long, short = 'f')]
        follow: bool,
        /// Follow for this long (30s, 5m, 2h), then render the run as it stands; implies --follow.
        #[arg(id = "for", long = "for", value_name = "DURATION")]
        for_: Option<String>,
        /// Salvage a dead or interrupted run: emit a ready-to-paste standalone `Agent` prompt per
        /// lane — the FULL original task plus the work that lane already landed (files written,
        /// commands run, its own last note) — so lanes come back resumed rather than restarted.
        /// Prints prompts, so it excludes `--json`, `--script`, `--results` and `--follow`/`--for`.
        #[arg(long, conflicts_with_all = ["json", "script", "results", "follow", "for"])]
        revive: bool,
        /// With `--revive`, include lanes that completed successfully too (default: only the ones
        /// that did not finish).
        #[arg(long, requires = "revive")]
        revive_all: bool,
    },
    /// The sub-agent forest as a status table: one row per lane with its model, start, duration,
    /// tokens, tool calls, status and last line — and the strand class (`--stranded`): lanes that
    /// stopped while still holding an open obligation (an unreturned sub-agent, an open tool call,
    /// a claimed task, an unanswered decision) or whose process died mid-turn. `--recent N`
    /// reads the forests of a project's N most recent sessions instead of one session's;
    /// with `--unfinished` that is the rescue list for `cv adopt`.
    Lanes {
        /// The session (`harness:id` or a unique prefix). Omit it with `--recent`.
        #[arg(required_unless_present = "recent", conflicts_with = "recent")]
        id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// Instead of one session: the N most recently active sessions (of a harness whose hooks
        /// record lanes: Claude Code, Codex) whose cwd is `--cwd` (default: the current
        /// directory), each row tagged with its session.
        #[arg(long, value_name = "N")]
        recent: Option<usize>,
        /// With --recent: the project directory the sessions ran in.
        #[arg(long, value_name = "DIR", requires = "recent")]
        cwd: Option<PathBuf>,
        /// Only lanes still running (no stop recorded).
        #[arg(long, group = "lane_filter")]
        running: bool,
        /// Only lanes that completed (harness `completed`, or a journaled `done`).
        #[arg(long, group = "lane_filter")]
        done: bool,
        /// Only stranded lanes: stopped (not failed or killed) with a recorded open obligation
        /// (unreturned sub-agent, open tool call, claimed task, unanswered decision) or a process
        /// that exited mid-turn. Decided from recorded structure, never from what the lane's last
        /// text says. Each row carries the resume hint.
        #[arg(long, group = "lane_filter")]
        stranded: bool,
        /// Only lanes not finished for real: running, stopped, killed, failed or stranded.
        #[arg(long, group = "lane_filter")]
        unfinished: bool,
        /// Only lanes active in this window: started or last turned within `2h`, `30m`, `1d`, …
        #[arg(long, value_name = "DUR")]
        since: Option<String>,
        /// Join each lane to the task store: the tasks its endpoint (`CV_ENDPOINT=lane:…` from its
        /// own tool calls, else its description's leading token) holds, with the last note.
        #[arg(long)]
        tasks: bool,
        /// Follow one session's workers, printing their initial state and subsequent changes.
        #[arg(long, short = 'f', conflicts_with = "recent")]
        follow: bool,
        /// Follow for this long (30s, 5m, 2h); implies --follow.
        #[arg(id = "for", long, value_name = "DURATION", conflicts_with = "recent")]
        for_: Option<String>,
        /// Emit one JSON array, or changed lane rows as NDJSON with parent_id when following.
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Fleet analytics over all discovered sessions.
    Stats {
        /// Restrict the analytics to sessions matching this query (see `cv schema`).
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Emit the analytics as one JSON object (snake_case keys) instead of the report.
        #[arg(long)]
        json: bool,
        /// Also total token usage per harness and model. Parses every matched transcript and its
        /// sub-agents (slower than the catalog-only default); `--json` adds a `tokens` object.
        #[arg(long)]
        tokens: bool,
    },
    /// Code provenance: which agent session wrote this code, and what was it thinking?
    ///
    /// Correlates the file's git history with the event catalog's file_edit events — an agent
    /// edit shortly before a commit is strong evidence that session authored it. A session whose
    /// own tool output shows the commit being made ranks above all of those as `exact: commit
    /// created here`, with a `cv rewind <id> --at <sha>` hint to resume that agent as of the commit.
    /// Each matched commit gets its best sessions plus a `cv show --range` hint into the
    /// conversation around the edit. Run `cv index` first to ingest events.
    Blame {
        file: String,
        /// Only these lines: `<line>` or `<line>,<endline>` (via `git blame -L`).
        #[arg(short = 'L', value_name = "LINE[,ENDLINE]")]
        lines: Option<String>,
        /// Also print the conversation window around the single best match (the commit itself
        /// for an exact match, else the matched edit).
        #[arg(long)]
        show: bool,
        /// Emit structured provenance attribution as JSON (`file`, `lines`, `commits`, `event_only_sessions`).
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },
    /// Diagnose why a session's context window keeps filling and compacting: attribute context
    /// pressure by source (tool results split MCP/builtin, thinking, messages), size the fixed
    /// system+tools overhead from token usage, and pair it with compaction frequency. With no
    /// <id>, analyzes the most recent session(s) for the current directory.
    Doctor {
        /// Session id (prefix ok) or harness:/transcript/path. Omit for recent sessions here.
        id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// With no <id>: how many recent sessions (for this cwd) to aggregate.
        #[arg(long, default_value_t = 1)]
        recent: usize,
        /// Diagnose local cv stores (state.db, catalog.db, packs, search segments, disk/device health) without requiring a session.
        #[arg(long, conflicts_with_all = ["id", "harness"])]
        store: bool,
        #[arg(long)]
        json: bool,
    },

    /// Custom, lossless compaction of a Claude session into a NEW resumable session: snip bulky old
    /// tool payloads (large reads/logs/screenshots) into a sidecar, leaving a small `[PRUNED]` marker
    /// — your prompts and flow stay verbatim, the recent turns stay sharp. Resume with
    /// `claude --resume <new-id>`; fetch a stashed original back with `cv cat <new-id> <tool_use_id>`.
    Prune {
        /// Source session id, sub-agent's agent-<id>, or Claude transcript path.
        #[arg(required_unless_present = "agent")]
        id: Option<String>,
        #[arg(long)]
        harness: Option<String>,
        /// Select a child of the source session by agent ID.
        #[arg(long)]
        agent: Option<String>,
        /// Snip a tool payload only if it's larger than this many bytes.
        #[arg(long, default_value_t = 2048)]
        min_size: usize,
        /// Keep the last N conversational turns' payloads verbatim (recent context stays sharp).
        /// Default 25; with --window or --keep the default is every kept turn: those slide the
        /// session and leave the tail as it was, unless this flag asks for snipping too.
        #[arg(long, value_name = "N")]
        keep_last: Option<usize>,
        /// New session id (default: a fresh UUID). An id whose transcript or sidecar already
        /// exists is refused (exit 2) unless --force.
        #[arg(long)]
        to: Option<String>,
        /// Replace an existing --to session (transcript and sidecar) by atomic rename.
        #[arg(long, requires = "to")]
        force: bool,
        /// Sessions of other harnesses (pruned by selection and verified emission): write under
        /// this directory instead of the harness's own store.
        #[arg(long, value_name = "DIR")]
        out: Option<PathBuf>,
        /// Hard-drop payloads (no sidecar, irreversible) instead of stashing them for retrieval.
        #[arg(long)]
        drop: bool,
        /// Also omit the OLDEST assistant reasoning (thinking blocks) — recent thinking (within
        /// --keep-last) stays verbatim. Omitted blocks leave no marker; `cv cat <new-id>
        /// <record-uuid>#think<i>` returns each from the sidecar. Lossless.
        ///
        /// Renamed from `--thinking` in 0.11.0: that spelling now names the emit-side
        /// `--thinking <native|text|drop>`, and one word may not mean two things.
        #[arg(long = "drop-thinking")]
        drop_thinking: bool,
        /// Also copy the session's subagents/workflows dir under the new id (off by default; can be
        /// hundreds of MB for big sessions), verbatim. A resume in a new process doesn't need it —
        /// cv's forest features do; for a session resumed in place, see --carry-agents.
        #[arg(long)]
        copy_resources: bool,
        /// Take the session's sub-agents along under the new session id: each agent's spawn record
        /// (it keeps its model and type) and its transcript, restamped (its brief and cache too).
        /// `--carry-agents=meta` is for a caller who wants the spawn records only; a value needs
        /// `=`, so the bare flag never takes the session id. Claude Code re-enters a background
        /// agent from the CURRENT session's folder, so after an in-place `/resume` of the new
        /// session an agent that was not carried runs on the parent's model with no brief. A
        /// transcript the new session already holds is joined, never replaced; `cv adopt --join`
        /// repeats the carry after the move.
        #[arg(long, value_name = "meta|full", num_args = 0..=1, require_equals = true, default_missing_value = "full", value_parser = ["meta", "full"], conflicts_with = "copy_resources")]
        carry_agents: Option<String>,
        /// Preserve the original `usage` records byte-for-byte (opt out of revive). By default,
        /// prune corrects the recorded context size so a maxed-out session will resume: Claude
        /// Code's resume gate reads the last turn's stored `usage` (input+cache) as the current
        /// size *before* it re-sends anything, so a session at the wall refuses to resume even
        /// after pruning shrinks it. Revive rewrites that stale number to the honest post-prune
        /// figure — a no-op when the recorded size is already honest. (Source untouched.)
        #[arg(long)]
        no_revive: bool,
        /// Size revived `usage` records outright from visible transcript content plus default
        /// system overhead instead of anchoring on recorded prompt usage (for transcripts folded
        /// or spliced externally without a `compact_boundary`).
        #[arg(long, conflicts_with = "no_revive")]
        revive_estimate: bool,
        /// Sliding window: keep only the NEWEST turns whose ESTIMATED POST-PRUNE content totals ≤
        /// this many tokens, dropping older turns (lossy — the source keeps the full history).
        /// Recorded prompt-usage deltas are the baseline; planned payload removals receive the same
        /// conservative credit as revive. Byte estimates cover changed content and sessions without
        /// usage. Re-roots the kept tail into a standalone resumable session.
        #[arg(long, value_name = "TOKENS")]
        window: Option<u64>,
        /// Keep only this turn-index window, `A..B` (0-based, end-exclusive; `A..` through the
        /// last; or `steps:A..B` for native Antigravity SQLite step indices), dropping everything
        /// outside it. Like --window but by index.
        #[arg(long, value_name = "A..B")]
        keep: Option<String>,
        /// Replace (or seed) the leading native Antigravity compaction checkpoint summary from this
        /// UTF-8 file while stripping accumulated checkpoint sludge sections.
        #[arg(long, value_name = "PATH")]
        replace_summary: Option<PathBuf>,
        /// Custom title for a pruned native Antigravity successor (`annotations/<id>.pbtxt` and
        /// `conversation_summaries.db`).
        #[arg(long, value_name = "TITLE")]
        title: Option<String>,
        /// Snip message TEXT (user prompts + assistant replies) whose density of caller-supplied
        /// TERMS is high, into the sidecar with a `[PRUNED …]` marker. Motivation: a safeguard
        /// classifier scores the WHOLE loaded context, so term-dense PROSE in the history can silently
        /// downgrade a resumed seat's model tier — and tool/`--thinking` snipping leaves prose verbatim.
        /// Lossless (retrievable). A message is snipped iff it holds ≥2 distinct terms. cv ships NO
        /// built-in term list (that would trip the very classifier this dodges, and can't adapt);
        /// supply the terms with --declassify-tokens / --declassify-tokens-file, else this is a no-op.
        #[arg(long)]
        declassify: bool,
        /// Comma-separated terms for --declassify (lowercase; case-insensitive substring match).
        #[arg(long, value_name = "T1,T2,…")]
        declassify_tokens: Option<String>,
        /// File of --declassify terms, one per line (`#` comments + blank lines ignored). The external,
        /// version-controllable home for your term list — e.g. tuned from a classifier-trip corpus.
        #[arg(long, value_name = "PATH")]
        declassify_tokens_file: Option<PathBuf>,
        /// Restored Claude skills: keep all, drop all, or drop entries whose files changed or disappeared.
        #[arg(long = "skills", value_parser = ["keep", "drop", "drop-stale"], default_value = "keep")]
        skills: String,
        /// Carry the caller's own selection instead of --min-size/--keep-last: `{"results":
        /// {"<tool_use_id>": {"action": …}}, "messages": {"<record uuid>": {"action": …}},
        /// "attachments": {"drop_kinds": ["hook_success", …]}}`. An action is `keep`, `pointer`
        /// (the marker alone), `precis` (`"precis": "…"`), `excerpt` (`"keep": ["literal passage",
        /// …]` and/or `"lines": ["3-10", "40-"]`, 1-based, the rest behind the marker) or `drop`.
        /// Only what the plan names changes, and `cv cat` returns every original: a dropped
        /// record by its uuid, a dropped result by its id (its call goes with it, as
        /// `<id>#call`). `messages` names a prompt, a reply or an attachment; a block pasted
        /// inside a person's message is not marked in the transcript, so keep their own lines
        /// with an excerpt. A plan naming unknown ids, or passages or lines not in their payload,
        /// is refused (exit 2) before anything is written. The summary names each kept reply
        /// whose turn's tool results were all dropped or pointered.
        #[arg(long, value_name = "PATH", conflicts_with = "min_size")]
        plan: Option<PathBuf>,
        /// Report what would be pruned without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Also emit the prune report as ONE JSON object on stdout (snake_case keys, FULL ids).
        /// The human report stays on stderr, so stdout carries only the JSON. Dry-run honest:
        /// nothing was written, so `new_path`/`sidecar_path` are null and `new_id` is null unless
        /// `--to` pinned it (see `note`).
        #[arg(long)]
        json: bool,
    },
    /// Derive a Claude or native Antigravity session at a message, commit, or compaction.
    /// An ordinary rewind begins at the last compaction before the cut. Claude writes
    /// a resumable transcript and a provenance sidecar. Antigravity writes its native
    /// SQLite trajectory, artifacts, and discovery row under an offline --out root.
    Rewind {
        #[command(flatten)]
        recovery: RecoveryArgs,
        /// Source session: an id (prefix, `harness:id`), a sub-agent's `agent-<id>`, or a transcript path.
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// The cut, inclusive: a message index (as `cv show --range` counts) or a commit sha (7+ hex
        /// digits) — resolved to the `git commit`/`git push` tool result whose output names it, or an
        /// error if none does. An all-digit value is an index. Omit for the last message.
        #[arg(long, value_name = "MSG_IDX|SHA")]
        at: Option<String>,
        /// Rewind this sub-agent of <id> instead (its `agent-…` id, bare agentId, or a prefix), as
        /// `cv show --agent` resolves it.
        #[arg(long)]
        agent: Option<String>,
        /// For Antigravity, publish into this private offline app-data root. For Claude,
        /// write under this directory instead of the source's project dir (where `claude --resume`
        /// looks; a sub-agent's is its parent's).
        #[arg(long)]
        out: Option<PathBuf>,
        /// New session id (default: a fresh UUID).
        #[arg(long)]
        to: Option<String>,
        /// Start at the source's first record instead of the last compaction boundary before the
        /// cut (the default: what a resume loads).
        #[arg(long)]
        full: bool,
        /// Native preserves recorded reasoning and identifiers. On Claude, portable converts
        /// plaintext reasoning to text, removes signature-only reasoning, and repairs tool IDs;
        /// `text` and `drop` are refused here. Claude defaults to portable when the selected
        /// window includes a foreign model.
        #[arg(long, value_parser = ["native", "portable"])]
        thinking: Option<String>,
        /// Restored Claude skills: keep all, drop all, or drop entries whose files changed or disappeared.
        #[arg(long = "skills", value_parser = ["keep", "drop", "drop-stale"], default_value = "keep")]
        skills: String,
        /// Take the session's sub-agents along under the new session id: each agent's spawn record
        /// (it keeps its model and type) and its transcript, restamped (its brief and cache too).
        /// `--carry-agents=meta` is for a caller who wants the spawn records only; a value needs
        /// `=`, so the bare flag never takes the session id. Claude Code re-enters a background
        /// agent from the CURRENT session's folder, so after an in-place `/resume` of the new
        /// session an agent that was not carried runs on the parent's model with no brief. A
        /// transcript the new session already holds is joined, never replaced; `cv adopt --join`
        /// repeats the carry after the move. Every agent of
        /// the source goes, those spawned after the cut included.
        #[arg(long, value_name = "meta|full", num_args = 0..=1, require_equals = true, default_missing_value = "full", value_parser = ["meta", "full"])]
        carry_agents: Option<String>,
        /// Report the window that would be written without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Also emit the result as ONE JSON object on stdout (snake_case, FULL ids, the `resume`
        /// lines); the human report stays on stderr. Dry-run honest like `prune --json`.
        #[arg(long)]
        json: bool,
    },
    /// Distill a long session (typically a sub-agent lane) into a compact context: a hand-off (its
    /// last message, the heads, tips and PID files it last saw), a grounding (its last state file,
    /// the open items and decisions it wrote down, verbatim), the brief and every message to the
    /// agent verbatim, its own words (text, messages sent, notes written; commit messages cut to
    /// 700 bytes) verbatim, earlier generations' briefs, commits and state when it was distilled
    /// before, an index of commits/branches/hosts/paths/verdicts/errors, a one-line-per-call
    /// ledger naming each elided output's id and size, and its last N tool calls as real turns.
    /// Deterministic (no model calls). Elided outputs go to a sidecar `cv cat` reads. Prints the markdown pack by default; `--session`
    /// emits a resumable session (`claude -p --resume <id>`); `--agent-of <root>` emits a new
    /// sub-agent of that root, which the root resumes with SendMessage to the printed agent id.
    Distill {
        #[command(flatten)]
        recovery: RecoveryArgs,
        /// Session id, agent id (`agent-…`), `harness:id`, or a path to a transcript file.
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Keep the last N tool calls (and the turns around them) verbatim. Default 12; 0 with
        /// `--handoff escalate`, 6 with `--handoff downshift`.
        #[arg(long)]
        keep_last: Option<usize>,
        /// Who the pack is for. `peer`: the default pack plus the continuation-state badge.
        /// `escalate` (a stronger model after failures): the agent's own narrative is left out,
        /// prompts and messages form one user specification, every fact is kept, and its notes
        /// are quarantined as unverified. `downshift` (a cheaper model): the specification, a
        /// verified-progress checklist and a short tail, no ledger.
        #[arg(long, value_name = "MODE", value_parser = ["peer", "escalate", "downshift"])]
        handoff: Option<String>,
        /// Open the pack with the continuation-state badge (`post_failure_edit`,
        /// `failing_validation`, `verified_clean`, `in_progress`). Every `--handoff` includes it.
        #[arg(long)]
        state_header: bool,
        /// Render the turns before the tail as extractive power-of-two prefix bricks, placed so
        /// the pack's leading bytes stay identical as the session grows (prompt-cache friendly).
        #[arg(long)]
        bricks: bool,
        /// Byte cap for one tool result inside the verbatim tail (head+tail kept, rest elided).
        #[arg(long, default_value_t = 6000)]
        tail_result_max: usize,
        /// Byte cap for one note the agent wrote, a sub-agent return, or a spawned prompt.
        #[arg(long, default_value_t = 6000)]
        note_max: usize,
        /// Keep the agent's thinking blocks inside the verbatim tail (dropped by default).
        #[arg(long)]
        keep_tail_thinking: bool,
        /// Refuse output above this byte count, --with findings included: the Markdown pack, or with
        /// --session/--agent-of the content of the session to be emitted (preamble, pack, tail turns).
        #[arg(long)]
        max_bytes: Option<usize>,
        /// Refuse the same quantity above cv's byte-based token estimate (not a tokenizer's count; the
        /// harness's own system prompt and tools come on top).
        #[arg(long)]
        max_estimated_tokens: Option<u64>,
        /// Allow resumable output when calls lack terminal evidence or the source grew during reading.
        #[arg(long)]
        allow_unsettled: bool,
        /// Omit the one-line-per-tool-call ledger.
        #[arg(long)]
        no_ledger: bool,
        /// Distill the session as it stood at message N (exclusive): a distilled fork.
        #[arg(long, value_name = "N")]
        upto: Option<usize>,
        /// Inject another session's findings (its own words and facts) into this pack. Repeatable.
        #[arg(long = "with", value_name = "SESSION")]
        with: Vec<String>,
        /// Write the markdown pack to this file (instead of stdout).
        #[arg(long, value_name = "FILE")]
        pack: Option<PathBuf>,
        /// Replace an existing --pack file by atomic rename, or retry an uncertain/refused live delivery.
        #[arg(long)]
        force: bool,
        /// Emit a resumable main-thread session (new id) under the target store or `--out`: `claude` by
        /// default, or `--session=<harness>` for any harness cv has a verified emitter for (`codex`,
        /// `gemini`, `devin`, …). The elided outputs go beside it as `<id>.flat.jsonl`.
        #[arg(long, value_name = "HARNESS", num_args = 0..=1, require_equals = true, default_missing_value = "claude", conflicts_with = "agent_of")]
        session: Option<String>,
        /// With `--session=antigravity`: `cold` writes an offline root; `live` posts to the local language server.
        #[arg(long, value_name = "cold|live", value_parser = ["cold", "live"], requires = "session")]
        delivery: Option<String>,
        /// Emit a new sub-agent transcript owned by this ROOT session (id or transcript path).
        #[arg(long, visible_alias = "into", value_name = "ROOT")]
        agent_of: Option<String>,
        /// With --agent-of: the model the new sub-agent runs on, written to its meta (`opus`,
        /// `sonnet`, a full model id, or `inherit`: the root's current model, which is also what
        /// a meta without `model` means). Default: the source's meta value.
        #[arg(long, value_name = "ID", requires = "agent_of")]
        model: Option<String>,
        /// With --agent-of: leave a sub-agent source unretired. By default the source is recorded
        /// as retired with the new agent as its successor, which `cv hook retired` enforces
        /// (`cv retire --undo <source>` reverses it). A distilled fork (`--upto`) never retires.
        #[arg(long, requires = "agent_of")]
        keep_source: bool,
        /// With --session: rehome the new session to this working directory.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// With --session: write under this directory instead of the target harness's store.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Report as JSON on stdout (stats + what was written).
        #[arg(long)]
        json: bool,
    },
    /// Rescue sub-agents stranded by a dead Claude Code session into a live one, so the live
    /// session can `SendMessage` them and they resume with their whole transcript: copies
    /// `subagents/agent-<id>.jsonl` (with `sessionId` restamped on every line, nothing else
    /// changed) and its `.meta.json` into the live session's `subagents/`. Find the agents with
    /// `cv lanes <session>` (one session) or `cv lanes --recent N --unfinished` (the project's
    /// recent sessions). An agent already in the live session is retargeted in place with
    /// `--model` (a lane that hit one model's usage limit resumes on another).
    Adopt {
        /// Agent ids (`a5d8…` or `agent-a5d8…`, unique prefix ok).
        #[arg(required_unless_present = "join")]
        agents: Vec<String>,
        /// The live session that adopts them (default: the newest session in the agent's
        /// project other than the one holding it, printed before acting).
        #[arg(long, value_name = "SESSION")]
        into: Option<String>,
        /// The dead session that holds them (default: search every session's `subagents/`;
        /// when several hold a copy, the newest copy is taken).
        #[arg(long, value_name = "SESSION")]
        from: Option<String>,
        /// Print what would be copied; write nothing.
        #[arg(long)]
        dry_run: bool,
        /// Replace an agent file already present in the live session.
        #[arg(long)]
        force: bool,
        /// Join `--from`'s agents (all of them, or the ids named; unique prefix ok) into `--into`,
        /// a session that may already hold them in part: an agent mid-turn when its parent moved
        /// there by an in-place `/resume` keeps writing into the new session's folder, a file that
        /// begins mid-conversation, with no meta. The old records go first, then the records only
        /// the new file holds; a missing meta is copied; nothing is replaced, and a repeat changes
        /// nothing. What `--carry-agents` does at a prune, rewind or splice, after the fact.
        #[arg(long, requires_all = ["from", "into"], conflicts_with_all = ["force", "model"])]
        join: bool,
        /// The model the adopted sub-agent runs on when resumed, written to its `agent-<id>.meta.json`
        /// (`opus`, `sonnet`, a full model id, or `inherit`: the root's current model, which is
        /// also what a meta without `model` means). Default: the copied meta's own value. The
        /// meta's `pickedEffortModel` is dropped. For an agent already in `--into` and nowhere
        /// else, nothing is copied: its meta is rewritten in place (`--into S --model ID`).
        #[arg(long, value_name = "ID")]
        model: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// The retired-agent ledger: `cv distill --agent-of` records the sub-agent it replaced, with
    /// its successor. With `--list` (or no agent), lists who is retired; `<agent> [--successor <id>]`
    /// retires one or updates an existing `PENDING` successor in place; `--undo <agent>` reverses.
    /// `cv hooks install --retired` installs the PreToolUse guard that refuses a retired agent's
    /// tool calls and messages to it.
    Retire {
        /// The agent id (`a5d8…` or `agent-a5d8…`). Omit it (or pass `--list`) to list.
        agent: Option<String>,
        /// List retired agents (same as omitting `<AGENT>`).
        #[arg(long, conflicts_with_all = ["agent", "successor", "undo"])]
        list: bool,
        /// The agent that continues its work (named in the guard's refusal); updates an existing
        /// retirement in place.
        #[arg(long, value_name = "ID", requires = "agent", conflicts_with = "undo")]
        successor: Option<String>,
        /// Reverse a retirement.
        #[arg(long, requires = "agent")]
        undo: bool,
        #[arg(long)]
        json: bool,
    },
    /// Compose a new session from spans of existing ones (`<id>:A..B`): a verbatim prefix
    /// (`<id>:..N`) forks a lane at message N; two spans graft one session's continuation onto
    /// another's head. `--session` emits a resumable Claude session, `--agent-of <root>` a new
    /// sub-agent of that root (as `distill` does); `--harness`/`--out` emit to any harness; with
    /// neither, a summary prints (`--export md|json` prints the composed session).
    Splice {
        #[command(flatten)]
        recovery: RecoveryArgs,
        /// One or more specs: `<id>:A..B`, `<id>:A..` (through the last), `<id>:..B`, or `<id>`
        /// (the whole session). Indices are 0-based, end-exclusive; `<id>` may be `harness:id` or a
        /// transcript path.
        #[arg(required = true)]
        specs: Vec<String>,
        /// Emit a resumable main-thread Claude session (new id) under the Claude store or --out.
        #[arg(long, conflicts_with_all = ["agent_of", "harness", "export"])]
        session: bool,
        /// Take the session's sub-agents along under the new session id: each agent's spawn record
        /// (it keeps its model and type) and its transcript, restamped (its brief and cache too).
        /// `--carry-agents=meta` is for a caller who wants the spawn records only; a value needs
        /// `=`, so the bare flag never takes the session id. Claude Code re-enters a background
        /// agent from the CURRENT session's folder, so after an in-place `/resume` of the new
        /// session an agent that was not carried runs on the parent's model with no brief. A
        /// transcript the new session already holds is joined, never replaced; `cv adopt --join`
        /// repeats the carry after the move. With --session:
        /// the agents of every Claude session a span came from.
        #[arg(long, value_name = "meta|full", num_args = 0..=1, require_equals = true, default_missing_value = "full", value_parser = ["meta", "full"], requires = "session")]
        carry_agents: Option<String>,
        /// Emit a new sub-agent transcript owned by this ROOT session (id or transcript path).
        #[arg(
            long,
            visible_alias = "into",
            value_name = "ROOT",
            conflicts_with_all = ["harness", "export", "out", "cwd"]
        )]
        agent_of: Option<String>,
        /// Target harness for the composed session (defaults to the first spec's harness).
        #[arg(long)]
        harness: Option<String>,
        /// Write under this directory instead of the target's real storage root.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Print a JSON report for --session, --agent-of, or an --uncompact selection preview.
        #[arg(long)]
        json: bool,
        /// What to do with the model's reasoning on the way out: `native` keeps it where the target
        /// format holds it and drops it elsewhere, `text` keeps the turn by demoting thinking to
        /// text (a placeholder for provider-signed blobs, which have no text), `drop` omits it.
        /// `portable` demotes plaintext Claude reasoning, removes signature-only reasoning and repairs tool IDs;
        /// other targets use the text policy.
        #[arg(long, default_value = "native", value_parser = ["native", "text", "drop", "portable"])]
        thinking: String,
        /// Print the composed session instead of emitting it: md or json.
        #[arg(long)]
        export: Option<String>,
        /// Rehome the composed session to this working directory.
        #[arg(long)]
        cwd: Option<PathBuf>,
    },
    /// Produce a copy of a session that runs elsewhere: in another harness (`--harness`), from
    /// another working directory (`--cwd`, carrying CLAUDE.md/AGENTS.md/… along), or both. The
    /// source is never touched; the source harness rides on the id (`codex:019e…`).
    Port {
        id: String,
        /// Target harness (claude, codex, grok, …). Defaults to the source harness (a pure rehome).
        #[arg(long)]
        harness: Option<String>,
        /// New working directory for the ported session.
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Write under this directory instead of the target's real storage root (safe dry run).
        #[arg(long)]
        out: Option<PathBuf>,
        /// Don't copy project context files (CLAUDE.md, MEMORY.md, AGENTS.md, …) to the new cwd.
        #[arg(long = "no-context")]
        no_context: bool,
        /// Fail if the fidelity check finds a loss the target format could have carried. Losses the
        /// format inherently cannot hold are still only reported under `⚠ lossy:`.
        #[arg(long)]
        strict: bool,
        /// Native keeps reasoning where the target holds it; portable demotes plaintext thinking to
        /// text, removes signature-only reasoning and repairs tool IDs (other targets: the text
        /// policy); text keeps unsupported reasoning as text/placeholders; drop omits reasoning.
        /// Default: native when every recorded model is `claude-*`, else portable.
        #[arg(long, value_parser = ["native", "text", "drop", "portable"])]
        thinking: Option<String>,
        /// Restored Claude skills: keep all, drop all, or drop entries whose files changed or disappeared.
        #[arg(long = "skills", value_parser = ["keep", "drop", "drop-stale"], default_value = "keep")]
        skills: String,
        /// Emit the result as JSON on stdout (`path`, `id`, `harness`, `resume_hint`, `warnings`).
        #[arg(long)]
        json: bool,
    },
    /// Print (or with --launch, run) the resume incantation for a session in its native harness.
    Resume {
        /// Session id, harness:id, or harness:/transcript/path (native Claude/Codex layouts).
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Actually spawn the harness (cd to the session's cwd) instead of just printing.
        #[arg(long)]
        launch: bool,
        /// Print executable, arguments, cwd, environment, source path and manual hint/warning as JSON.
        #[arg(long, conflicts_with = "launch")]
        json: bool,
    },

    /// Export a session to markdown or OpenSession JSON (stdout); `cv share` is the HTML artifact.
    Export {
        id: String,
        /// Output format: `md` (default), `json`, or `bundle` (a `.cvbundle` file at `--file`: the
        /// session, its prune sidecar, the local files it references under size caps, its git
        /// head and branch, and a list of what was not captured; `cv show`/`cv cat` read it
        /// after the source is gone).
        #[arg(long, default_value = "md")]
        format: String,
        /// With `--format bundle`: the file to write (`<name>.cvbundle`).
        #[arg(long, short = 'o', value_name = "FILE")]
        file: Option<PathBuf>,
        /// With `--format bundle`: replace an existing file at `--file` by atomic rename.
        #[arg(long, requires = "file")]
        force: bool,
        #[arg(long)]
        harness: Option<String>,
        #[command(flatten)]
        window: WindowArgs,
        /// Scrub secrets/PII first — API keys, private keys, JWTs, emails, `KEY=value` assignments,
        /// high-entropy blobs — with the same pass `cv share` runs; per-class counts go to stderr.
        #[arg(long)]
        redact: bool,
    },
    /// Export the corpus as a fine-tuning dataset (JSONL, one session or human-turn cycle per line).
    /// `chatml`/`sharegpt`/`openai-tools` import directly into Unsloth Studio / TRL / HF — no adapter.
    Dataset {
        /// `chatml` (default) → {"messages":[…]}, `sharegpt` → {"conversations":[…]},
        /// `openai-tools` → structured OpenAI `tool_calls` + `tool_call_id`, or
        /// `cycle` → one flat row per subsequent human turn (`report`, `prompt`, `plan`, tool spans,
        /// `commit_after`, `push_after`, `queued`, `proof`; incompatible with `--clean-outcome`).
        #[arg(long, default_value = "chatml")]
        format: String,
        /// Only this harness (claude, codex, hermes, …); omit for all.
        #[arg(long)]
        harness: Option<String>,
        /// Query calculus selecting which sessions to include, e.g. `model:fable`,
        /// `harness:claude msgs>=20`, `after:2026-01-01 cwd:/pug` (implicit AND; see `cv schema`).
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Also emit each session's sub-agent forest (the transcripts its adapter keeps beside it:
        /// Claude's direct and `Workflow` agents, Codex children, Kimi and Hermes delegates). These
        /// are first-class training data — and a parent on one model often spawns sub-agents on
        /// another, so `model:` queries need this to catch them.
        #[arg(long)]
        subagents: bool,
        /// Stop after N emitted records.
        #[arg(long)]
        limit: Option<usize>,
        /// Skip sessions with fewer than this many messages (drops trivial/empty ones).
        #[arg(long, default_value_t = 2)]
        min_messages: usize,
        /// Scrub secrets/PII from turns and tool payloads before emitting (`--format cycle` keeps the session `cwd` field as recorded).
        #[arg(long)]
        redact: bool,
        /// Scrub only these secret classes (comma list: `private_key`, `api_key`, `jwt`, `email`,
        /// `blob`, `assignment`), leaving everything else intact — e.g. `--redact-only private_key`
        /// to strip PEM blocks but keep identities. Implies redaction; overrides `--redact`.
        #[arg(long, value_name = "CLASSES")]
        redact_only: Option<String>,
        /// Export only the active conversation branch (omitting rewound turns and sidechains).
        #[arg(long = "active-branch")]
        active_branch: bool,
        /// Export only clean-outcome trajectories (omitting sessions ending in errors or unanswered tool calls).
        #[arg(long = "clean-outcome")]
        clean_outcome: bool,
        /// Write to this file instead of stdout.
        #[arg(long)]
        file: Option<PathBuf>,
        /// Replace an existing output file by atomic rename (otherwise a taken name exits 2).
        #[arg(long)]
        force: bool,
    },
    /// Compile a context bundle from selected sessions or sessions recalled for a task.
    Pack {
        /// Produce a blind review from the task and tracked checkout changes.
        #[arg(long)]
        review: bool,
        /// Include retired support and quarantined test-runner changes.
        #[arg(long)]
        all: bool,
        /// What you're about to work on — recall finds relevant spans, or focuses the selected sessions.
        #[arg(required_unless_present = "sessions")]
        task: Option<String>,
        /// Read only these sessions (harness:id, unique prefix, or transcript path). Repeat to select more.
        #[arg(long = "session", value_name = "SESSION")]
        sessions: Vec<String>,
        /// Output shape: `md` (CLAUDE.md-style digest, default), `prompt` (system prompt),
        /// or `session` (a synthetic resumable session — see `--harness`).
        #[arg(long, default_value = "md", value_parser = ["md", "prompt", "session"])]
        format: String,
        /// Target harness when `--format session`.
        #[arg(long)]
        harness: Option<String>,
        /// Max sessions to recall for a task. Explicit --session selections are all included.
        #[arg(long, default_value_t = 8)]
        limit: usize,
        /// Write the md/prompt bundle to this file, or `--format session` under this directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an existing output file by atomic rename (otherwise a taken name exits 2).
        #[arg(long)]
        force: bool,
        /// What to do with the model's reasoning on the way out: `native` keeps it where the target
        /// format holds it and drops it elsewhere, `text` keeps the turn by demoting thinking to
        /// text (a placeholder for provider-signed blobs, which have no text), `drop` omits it.
        /// `portable` demotes plaintext Claude reasoning, removes signature-only reasoning and repairs tool IDs;
        /// other targets use the text policy.
        #[arg(long, default_value = "native", value_parser = ["native", "text", "drop", "portable"])]
        thinking: String,
        /// Return the bundle or written artifact as a JSON result.
        #[arg(long)]
        json: bool,
        /// Bytes of one message an excerpt shows; a longer one is cut there, an open code fence
        /// closed, and marked `…`. The bundle's header states this and every other bound, and
        /// what each cut.
        #[arg(long, value_name = "N", default_value_t = pack::EXCERPT_BYTES)]
        excerpt_bytes: usize,
        /// Seconds the pack may spend reading sources (0: no bound). A read still going then stops,
        /// and the pack answers from what was read, with a header line saying how much. Unset:
        /// `$CV_PACK_WALL_SECS`, else the config's `[pack] wall_secs`, else 20.
        #[arg(long, value_name = "SECS")]
        wall_secs: Option<u64>,
        /// Skip the default credential-redaction pass (keep raw tokens/passwords in the pack).
        #[arg(long)]
        no_redact: bool,
        #[command(flatten)]
        authority: AuthorityArgs,
    },

    /// Fleet task substrate: dispatch, review, and git-observed landing.
    Task {
        #[command(subcommand)]
        action: TaskCmd,
    },
    /// Coordinate with agents on this and other machines: join, talk, lock, wait, see who does what.
    Bus {
        #[command(subcommand)]
        action: bus::BusCmd,
    },
    /// Follow live activity and archive every session as it changes, forever (archives what
    /// already exists on the first poll).
    Watch {
        /// Poll interval in seconds (0.25 minimum; negative is a usage error).
        #[arg(long, default_value_t = 3.0)]
        interval: f64,
        /// Only this harness (e.g. claude, codex, gemini).
        #[arg(long)]
        harness: Option<String>,
        /// Only sessions whose cwd contains this substring.
        #[arg(long)]
        cwd: Option<String>,
        /// Archive home (default: $CLUSTERVISION_HOME or ~/.clustervision).
        #[arg(long, value_name = "DIR")]
        home: Option<PathBuf>,
        /// Replicate sealed custody packs and events to this hub URL or `[replication.<target>]` profile.
        #[arg(long, value_name = "TARGET")]
        to: Option<String>,
        /// Bearer credential for `--to` hub replication (overrides $CV_HUB_PRODUCER_TOKEN and profile token).
        #[arg(long, value_name = "TOKEN", requires = "to")]
        token: Option<String>,
    },
    /// The durable archive: every session snapshotted as IR under one home, for search and
    /// safekeeping across machines (`sync` once, `ls`, `path`; `cv watch` keeps it current).
    Archive {
        /// Archive home (default: $CLUSTERVISION_HOME or ~/.clustervision).
        #[arg(long, global = true, value_name = "DIR")]
        home: Option<PathBuf>,
        #[command(subcommand)]
        action: ArchiveCmd,
    },
    /// One local HTTP server: the read API at /api/* (what the dashboard and app read), the task
    /// inbox at /inbox (decisions as buttons; writes record the same events the CLI does, as
    /// `web:<who>`), and with `--web DIR` the dashboard at /. Loopback only unless `--host` is
    /// non-loopback AND a token (or `--insecure-expose`) is given.
    Serve {
        /// Port to listen on (0 picks a free one; the banner prints the real port).
        #[arg(long, default_value_t = 7777)]
        port: u16,
        /// Host/interface to bind.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Also host the browser dashboard from this directory (the repo's `web/`).
        #[arg(long, value_name = "DIR")]
        web: Option<PathBuf>,
        /// Reader bearer credential (or $CV_SERVE_READ_TOKEN / $CV_SERVE_TOKEN).
        #[arg(long, value_name = "TOKEN")]
        token: Option<String>,
        /// Allow a non-loopback --host without a token. The transcript corpus can contain
        /// secrets; anyone who can reach the port can read all of it and act in the inbox.
        #[arg(long)]
        insecure_expose: bool,
        /// Whose inbox /inbox opens on, and who a write is by when it names nobody. Default: $CV_ENDPOINT.
        #[arg(long)]
        who: Option<String>,
        /// Open the inbox in the default browser once the server is up.
        #[arg(long)]
        open: bool,
        /// Enable fleet replication hub receiver & pinned snapshot routes (/api/hub/*).
        #[arg(long)]
        hub: bool,
        /// Mint a bound capability credential (`cvp1.<id>.<secret>`) for a hub producer and exit.
        #[arg(long = "mint-producer", value_name = "PRODUCER", requires = "hub")]
        mint_producer: Option<String>,
    },
    /// Redact a session and emit a single self-contained HTML artifact anyone can open.
    Share {
        id: String,
        #[arg(long)]
        harness: Option<String>,
        /// Write here instead of `./<id>.html`.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Replace an existing output file by atomic rename (otherwise a taken name exits 2).
        #[arg(long)]
        force: bool,
        /// Skip the redaction pass (default is to scrub secrets/PII before sharing).
        #[arg(long)]
        no_redact: bool,
    },

    /// Build/refresh the tantivy full-text index that makes `cv search` instant.
    ///
    /// Incremental by default: only changed/new sessions are re-indexed and vanished ones reaped,
    /// so routine refreshes are fast and light. Use `--rebuild` to reread every session while
    /// retaining previously indexed history until its replacement is ready.
    /// Tool-call events (file edits/reads, commands, errors) ride along on the same pass into the
    /// catalog, powering `cv events` and `cv touched`.
    Index {
        /// Reread every session, retaining previously indexed history until replacement succeeds.
        #[arg(long)]
        rebuild: bool,
        /// Also build the trigram accelerator for `cv search --exact` (an additional source pass).
        #[arg(long)]
        exact: bool,
        /// Skip the pass when a stat-only probe shows nothing changed since the last index —
        /// for timers and other scheduled callers that fire whether or not the corpus moved.
        /// An explicit bare `cv index` still means "run now".
        #[arg(long, conflicts_with = "rebuild")]
        if_changed: bool,
        /// Fail (exit 1) when any session cannot be read. By default such sessions are warnings:
        /// the index commits the rest and a later pass retries them.
        #[arg(long)]
        strict: bool,
        /// Worker threads for discovery, parsing and indexing (default: min(cores, 8); overrides
        /// $CV_THREADS). Must be at least 1.
        #[arg(long, value_name = "N")]
        threads: Option<usize>,
        /// Print the result as JSON: `{indexed, changed, removed, errors, path, unreadable:
        /// [{id, harness, reason}]}`.
        #[arg(long)]
        json: bool,
        /// What a search or a hook starts by itself when the index is due: one at a time, on two
        /// threads, silent; `cv search` reports how far it has come.
        #[arg(long, hide = true, conflicts_with_all = ["rebuild", "exact", "if_changed", "strict", "threads", "json"])]
        background: bool,
    },
    /// View the user config (`~/.config/clustervision/config.toml`) and manage the export-source index.
    /// With no flag, prints the config path + registered export sources. Account data exports
    /// (ChatGPT/Claude.ai `conversations.json`) have no fixed home, so register the dirs/files you want
    /// the `chatgpt-export`/`claude-export` harnesses to discover.
    Config {
        /// Register an export source (a dir to scan, or a `conversations.json` file).
        #[arg(long, value_name = "PATH")]
        add_export: Option<PathBuf>,
        /// Unregister a previously-added export source.
        #[arg(long, value_name = "PATH")]
        rm_export: Option<PathBuf>,
    },
    /// The reference: the `-q` query calculus (every field, operator, example) and, with `--json`,
    /// the machine-readable schema of every shape cv emits (session row, message, block, query).
    /// `--commands --json` dumps the whole command tree for tool generation.
    Schema {
        /// Emit the machine-readable schema as JSON instead of the human reference.
        #[arg(long)]
        json: bool,
        /// The command tree instead of the data schema: every visible command and subcommand with
        /// its group, about text, and args (name, kind, value_type, possible_values, default, help,
        /// required). Human list without `--json`, one JSON array with it.
        #[arg(long)]
        commands: bool,
        /// Print the compact one-line past-session verb map (`cv hook hint`) and exit.
        #[arg(long, conflicts_with_all = ["json", "commands"])]
        hint: bool,
    },
    /// The format census: what the most recent sessions actually contain, per harness — message
    /// kinds, block types and the record vocabulary the adapter did not interpret. Types the
    /// manifest does not name are marked `NEW`, the drift signal.
    Formats {
        /// Only this harness.
        #[arg(long)]
        harness: Option<String>,
        /// How many recent sessions per harness to parse.
        #[arg(long, default_value_t = 20, value_name = "N")]
        recent: usize,
        #[arg(long)]
        json: bool,
    },
    /// The agent quickstart: the things agents do with cv, each as one command line with the JSON
    /// keys it returns.
    Recipes,
    /// Wire cv into Claude Code or Codex: install / remove / show the six standard hooks (`cv hook …`,
    /// including `hint` unless `--no-hint`), `--retired` (retired-agent PreToolUse guard), `--receipts`
    /// (hash-chained tool receipt log), `--nudge` (PreToolUse transcript-grep nudge),
    /// and the `cv` skill in settings. Idempotent and reversible; agents set this up for themselves.
    Hooks {
        #[command(subcommand)]
        action: HooksCmd,
    },
    /// One hook's body, run by the harness: reads the hook JSON on stdin, prints a line or two of
    /// hook JSON (or nothing). `cv hooks install <harness>` writes the entries that call these.
    Hook {
        #[arg(value_enum)]
        name: HookName,
        /// The harness whose payload is on stdin (`claude` or `codex`; default `claude`).
        #[arg(long)]
        harness: Option<String>,
    },
}

#[derive(Subcommand)]
enum ArchiveCmd {
    /// Discover and archive every session once, then exit (idempotent: unchanged ones are skipped).
    Sync {
        /// Replicate sealed custody packs and events to this hub URL or `[replication.<target>]` profile.
        #[arg(long, value_name = "TARGET", conflicts_with_all = ["spool", "ingest_spool", "pull", "export_delta"])]
        to: Option<String>,
        /// Bearer credential for `--to` hub replication (overrides $CV_HUB_PRODUCER_TOKEN and profile token).
        #[arg(long, value_name = "TOKEN", requires = "to")]
        token: Option<String>,
        /// Write scrubbed custody packs and delta envelopes into a credential-free sandbox spool directory.
        #[arg(long, value_name = "DIR", conflicts_with_all = ["to", "ingest_spool", "pull", "export_delta"])]
        spool: Option<PathBuf>,
        /// Mark the producer epoch sealed on sandbox/container exit (`--spool` only).
        #[arg(long, requires = "spool")]
        seal: bool,
        /// Idempotently ingest a sandbox spool directory into this hub.
        #[arg(long = "ingest-spool", value_name = "DIR", conflicts_with_all = ["to", "spool", "pull", "export_delta"])]
        ingest_spool: Option<PathBuf>,
        /// Pull scrubbed delta custody from a remote host via `ssh <host> cv --frozen archive sync --export-delta`.
        #[arg(long, value_name = "SSH_TARGET", conflicts_with_all = ["to", "spool", "ingest_spool", "export_delta"])]
        pull: Option<String>,
        /// Stream scrubbed delta custody after WATERMARK to stdout (read-only; runs under `--frozen`).
        #[arg(long = "export-delta", value_name = "WATERMARK", conflicts_with_all = ["to", "spool", "ingest_spool", "pull"])]
        export_delta: Option<String>,
    },
    /// List what's in the archive, newest activity first.
    Ls,
    /// Print the archive location.
    Path,
}

/// The clap tree with the grouped listing attached (`after_help` is computed from the tree itself,
/// so it can't drift from the commands).
fn build_cli() -> clap::Command {
    let cmd = Cli::command();
    let listing = grouped_help(&cmd);
    cmd.after_help(listing)
}

fn main() {
    // Die quietly on a closed pipe (`cv task list | head`) instead of panicking:
    // Rust ignores SIGPIPE by default, which turns EPIPE into a write panic.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    if let Err(e) = run() {
        // Caller mistakes (unknown/ambiguous id, removed command/flag, bad window, a taken output
        // name) exit 2 with the bare message; everything else is a real failure: the anyhow
        // chain, exit 1.
        if e.downcast_ref::<UsageError>().is_some()
            || cv_core::ResolveError::of(&e).is_some()
            || e.downcast_ref::<cv_core::publish::Exists>().is_some()
        {
            eprintln!("{e:#}");
            std::process::exit(2);
        }
        eprintln!("Error: {e:?}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("hook")) {
        if let Some(name) = args
            .next()
            .as_deref()
            .and_then(|s| s.to_str())
            .and_then(HookName::parse)
        {
            match (args.next(), args.next(), args.next()) {
                (None, None, None) => return hooks::cmd_hook(name, None),
                (Some(flag), Some(harness), None) if flag == "--harness" && harness.to_str().is_some() => {
                    return hooks::cmd_hook(name, harness.into_string().ok())
                }
                _ => {}
            }
        }
    }
    let mut tree = build_cli();
    let matches = tree.get_matches_mut();
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    drop((matches, tree));
    // Install before any library read, and enter it so subprocesses inherit the flag
    // as CV_FROZEN without mutating the process environment.
    let env = cv_core::env::Env::from_process();
    let export = matches!(
        &cli.cmd,
        Cmd::Archive {
            action: ArchiveCmd::Sync {
                export_delta: Some(_),
                ..
            },
            ..
        }
    );
    let env = if cli.frozen || export { env.with_frozen() } else { env };
    cv_core::env::Env::install(env.clone());
    let _env = env.enter();
    if cv_core::env::frozen() {
        let write_hint: Option<&str> = match &cli.cmd {
            Cmd::Hook { .. } => None,
            Cmd::Index { .. } => {
                Some("use `cv search --scan` or `cv ls --fresh` for live reads, or run with CV_FROZEN=0")
            }
            Cmd::Port { .. } | Cmd::Share { .. } | Cmd::Watch { .. } => {
                Some("run with CV_FROZEN=0 when writing sessions or stores is intended")
            }
            Cmd::Task { action } => match action {
                task::TaskCmd::List { .. }
                | task::TaskCmd::Show { .. }
                | task::TaskCmd::Inbox { .. }
                | task::TaskCmd::Events { .. }
                | task::TaskCmd::Sweep { .. } => None,
                _ => Some("`cv task list|show|inbox|events|sweep` are read-only; run with CV_FROZEN=0 to mutate tasks"),
            },
            Cmd::Prune { dry_run, .. } | Cmd::Rewind { dry_run, .. } | Cmd::Adopt { dry_run, .. } => {
                (!*dry_run).then_some("pass --dry-run to preview without writing, or run with CV_FROZEN=0")
            }
            Cmd::Distill {
                session,
                delivery,
                agent_of,
                pack,
                out,
                ..
            } => (session.is_some() || delivery.is_some() || agent_of.is_some() || pack.is_some() || out.is_some())
                .then_some("omit --session/--delivery/--agent-of/--pack/--out to print to stdout, or run with CV_FROZEN=0"),
            Cmd::Splice {
                session,
                agent_of,
                harness,
                out,
                ..
            } => (*session || agent_of.is_some() || harness.is_some() || out.is_some()).then_some(
                "omit --session/--agent-of/--harness/--out (e.g. --export md) to print to stdout, or run with CV_FROZEN=0",
            ),
            Cmd::Hooks { action } => (!matches!(action, HooksCmd::Show { .. }))
                .then_some("use `cv hooks show` to inspect hook state, or run with CV_FROZEN=0"),
            Cmd::Archive { action, .. } => match action {
                ArchiveCmd::Sync {
                    export_delta: Some(_),
                    ..
                } => None,
                ArchiveCmd::Sync { .. } => {
                    Some("use `cv archive ls` or `cv archive path` to inspect, or run with CV_FROZEN=0")
                }
                ArchiveCmd::Ls | ArchiveCmd::Path => None,
            },
            Cmd::Config { add_export, rm_export } => (add_export.is_some() || rm_export.is_some())
                .then_some("run `cv config` without flags to inspect, or run with CV_FROZEN=0"),
            Cmd::Pack { format, out, .. } => (format == "session" || out.is_some())
                .then_some("use `--format md` without --out to print to stdout, or run with CV_FROZEN=0"),
            Cmd::Dataset { file, .. } => file
                .is_some()
                .then_some("omit --file to stream JSONL to stdout, or run with CV_FROZEN=0"),
            Cmd::Resume { launch, .. } => (*launch)
                .then_some("omit --launch to print the resume command, or run with CV_FROZEN=0"),
            Cmd::Retire { agent, .. } => agent
                .is_some()
                .then_some("use `cv retire --list` to inspect retired agents, or run with CV_FROZEN=0"),
            _ => None,
        };
        if let Some(hint) = write_hint {
            return usage(format!(
                "--frozen (CV_FROZEN=1) forbids this command: it writes stores or sessions ({hint})"
            ));
        }
    }
    // Long-running services scope reuse per request/poll, so cold private snapshots do not
    // survive idle server time. Ordinary commands share one cache across their session reads.
    let _reads = (!matches!(
        &cli.cmd,
        Cmd::Serve { .. }
            | Cmd::Watch { .. }
            | Cmd::Workflow { follow: true, .. }
            | Cmd::Workflow { for_: Some(_), .. }
            | Cmd::Lanes { follow: true, .. }
            | Cmd::Lanes { for_: Some(_), .. }
    ))
    .then(cv_core::source::read_scope);
    let _report_scope = match &cli.cmd {
        Cmd::Show {
            authority, kind, json, ..
        } if authority.is_active() => {
            if kind.as_deref() != Some("files") {
                return util::usage("place selection on show requires --kind files");
            }
            Some(cmd::place::enter(authority, None, None, !json)?)
        }
        Cmd::Lanes {
            authority, cwd, json, ..
        } if authority.is_active() => Some(cmd::place::enter(
            authority,
            cwd.as_ref().and_then(|p| p.to_str()),
            None,
            !json,
        )?),
        Cmd::Pack {
            authority, json, task, ..
        } if authority.is_active() => Some(cmd::place::enter(authority, None, task.as_deref(), !json)?),
        Cmd::Tools { authority, json, .. } | Cmd::Blame { authority, json, .. } if authority.is_active() => {
            Some(cmd::place::enter(authority, None, None, !json)?)
        }
        _ => None,
    };
    match cli.cmd {
        Cmd::Ls {
            harness,
            cwd,
            query,
            limit,
            sort_by,
            asc,
            fresh,
            json,
            enrich,
            now,
            authority,
        } => browse::cmd_ls(browse::LsArgs {
            harness,
            cwd,
            query,
            limit,
            sort_by: &sort_by,
            asc,
            fresh,
            json,
            enrich,
            now,
            authority,
        }),
        Cmd::Search {
            query,
            batch,
            all,
            harness,
            cwd,
            filter_query,
            limit,
            scan,
            exact,
            kind,
            live_bytes,
            wall_secs,
            json,
            stats,
            authority,
        } => search::cmd_search(search::SearchArgs {
            query: query.as_deref().unwrap_or_default(),
            batch,
            all,
            harness,
            cwd,
            filter_query,
            limit,
            scan,
            exact,
            kind,
            live_bytes,
            wall_secs,
            json,
            stats,
            authority,
        }),
        Cmd::Show {
            id,
            harness,
            json,
            window,
            subagents,
            agent,
            pre_compaction,
            tree,
            kind,
            summaries,
            ..
        } => view::cmd_show(
            &id,
            harness,
            json,
            &window,
            view::ShowView {
                subagents,
                agent,
                pre_compaction,
                tree,
                kind,
                summaries,
            },
        ),
        Cmd::Cat {
            session,
            tool_use_id,
            harness,
            input,
        } => cat::cmd_cat(&session, &tool_use_id, harness, input),
        Cmd::Export {
            id,
            format,
            file,
            force,
            harness,
            window,
            redact,
        } => match (format.as_str(), file) {
            ("bundle", Some(file)) => view::cmd_export_bundle(&id, harness, &window, redact, &file, force),
            ("bundle", None) => util::usage("--format bundle writes a file: pass -o/--file <name>.cvbundle"),
            (_, Some(_)) => util::usage("--file writes --format bundle; md and json print to stdout"),
            (format, None) => view::cmd_export(&id, format, harness, &window, redact),
        },
        Cmd::Dataset {
            format,
            harness,
            query,
            subagents,
            limit,
            min_messages,
            redact,
            redact_only,
            active_branch,
            clean_outcome,
            file,
            force,
        } => reshape::cmd_dataset(reshape::DatasetArgs {
            format: &format,
            harness,
            query,
            subagents,
            limit,
            min_messages,
            redact,
            redact_only,
            active_branch,
            clean_outcome,
            file,
            force,
        }),
        Cmd::Port {
            id,
            harness,
            cwd,
            out,
            no_context,
            strict,
            thinking,
            skills,
            json,
        } => port::cmd_port(
            &id,
            harness,
            cwd,
            out,
            no_context,
            strict,
            thinking.as_deref().map(util::parse_thinking).transpose()?,
            skills.parse()?,
            json,
        ),
        Cmd::Index { background: true, .. } => cv_search::refresh::run(),
        Cmd::Index {
            rebuild,
            exact,
            if_changed,
            strict,
            threads,
            json,
            background: false,
        } => search::cmd_index(rebuild, if_changed, strict, threads, json, exact),
        Cmd::Events {
            id,
            harness,
            kind,
            subagents,
            json,
            wide,
            authority,
        } => events::cmd_events(&id, harness, kind, subagents, json, wide, authority),
        Cmd::Touched {
            path,
            edits_only,
            json,
            authority,
        } => events::cmd_touched(&path, edits_only, json, authority),
        Cmd::Blame {
            file,
            lines,
            show,
            json,
            ..
        } => blame::cmd_blame(&file, lines.as_deref(), show, json),
        Cmd::Share {
            id,
            harness,
            out,
            force,
            no_redact,
        } => share::cmd_share(&id, harness, out, force, no_redact),
        Cmd::Pack {
            review,
            all,
            task,
            sessions,
            format,
            harness,
            limit,
            out,
            force,
            thinking,
            json,
            excerpt_bytes,
            wall_secs,
            no_redact,
            ..
        } => pack::cmd_pack(pack::PackArgs {
            review,
            all,
            task: task.as_deref(),
            sessions: &sessions,
            format: &format,
            harness,
            limit,
            out,
            force,
            thinking: util::parse_thinking(&thinking)?,
            json,
            excerpt_bytes,
            no_redact,
            wall_secs,
        }),
        Cmd::Stats { query, json, tokens } => browse::cmd_stats(query, json, tokens),
        Cmd::Prune {
            id,
            agent,
            harness,
            min_size,
            keep_last,
            to,
            force,
            out,
            drop,
            drop_thinking,
            copy_resources,
            carry_agents,
            no_revive,
            revive_estimate,
            window,
            keep,
            replace_summary,
            title,
            declassify,
            declassify_tokens,
            declassify_tokens_file,
            skills,
            plan,
            dry_run,
            json,
        } => reshape::cmd_prune(reshape::PruneArgs {
            agent,
            id: id.as_deref(),
            harness,
            min_size,
            keep_last,
            to,
            force,
            out,
            drop,
            thinking: drop_thinking,
            copy_resources,
            carry_agents: carry_agents.as_deref().map(str::parse).transpose()?,
            revive: !no_revive,
            revive_estimate,
            window,
            keep,
            replace_summary,
            title,
            declassify,
            declassify_tokens,
            declassify_tokens_file,
            skills_policy: skills.parse()?,
            plan,
            dry_run,
            json,
        }),
        Cmd::Rewind {
            recovery,
            id,
            harness,
            at,
            agent,
            out,
            to,
            thinking,
            skills,
            full,
            carry_agents,
            dry_run,
            json,
        } => reshape::cmd_rewind(reshape::RewindArgs {
            recovery,
            id: &id,
            harness,
            agent,
            at: at.as_deref(),
            out,
            to,
            full,
            thinking: thinking.as_deref().map(util::parse_thinking).transpose()?,
            skills_policy: skills.parse()?,
            carry_agents: carry_agents.as_deref().map(str::parse).transpose()?,
            dry_run,
            json,
            generator: BUILD_VERSION,
        }),
        Cmd::Config { add_export, rm_export } => config::cmd_config(add_export, rm_export),
        Cmd::Schema { json, commands, hint } => schema::cmd_schema(&build_cli(), json, commands, hint),
        Cmd::Formats { harness, recent, json } => formats::cmd_formats(harness, recent, json),
        Cmd::Recipes => recipes::cmd_recipes(),
        Cmd::Hooks { action } => hooks::cmd_hooks(action),
        Cmd::Hook { name, harness } => hooks::cmd_hook(name, harness),
        Cmd::Retire {
            agent,
            list: _,
            successor,
            undo,
            json,
        } => cmd::retire::cmd_retire(agent, successor, undo, json),
        Cmd::Resume {
            id,
            harness,
            launch,
            json,
        } => port::cmd_resume(&id, harness, launch, json),
        Cmd::Workflow {
            id,
            run_id,
            harness,
            json,
            script,
            results,
            follow,
            for_,
            revive,
            revive_all,
        } => workflow::cmd_workflow(workflow::WorkflowArgs {
            id: &id,
            run_id,
            harness,
            json,
            script,
            results,
            follow,
            for_,
            revive,
            revive_all,
        }),
        Cmd::Tools {
            id,
            harness,
            agent,
            tool,
            workflow: wf,
            across,
            timeline,
            json,
            ..
        } => tools::cmd_tools(tools::ToolsArgs {
            id: &id,
            harness,
            agent,
            tool,
            workflow: wf,
            across,
            timeline,
            json,
        }),
        Cmd::Lanes {
            id,
            harness,
            recent,
            cwd,
            running,
            done,
            stranded,
            unfinished,
            since,
            tasks,
            follow,
            for_,
            json,
            ..
        } => {
            let filter = if running {
                session_reports::LaneFilter::Running
            } else if done {
                session_reports::LaneFilter::Done
            } else if stranded {
                session_reports::LaneFilter::Stranded
            } else if unfinished {
                session_reports::LaneFilter::Unfinished
            } else {
                session_reports::LaneFilter::All
            };
            let scope = match (id, recent) {
                (Some(id), _) => session_reports::LaneScope::Session { id, harness },
                (None, Some(n)) => session_reports::LaneScope::Recent {
                    n,
                    dir: match cwd {
                        Some(d) => d,
                        None => std::env::current_dir().context("reading the current directory")?,
                    },
                },
                (None, None) => unreachable!("clap requires <ID> unless --recent is present"),
            };
            if follow || for_.is_some() {
                session_reports::follow_lanes(scope, filter, since, tasks, json, for_.as_deref())
            } else {
                session_reports::cmd_lanes(scope, filter, since, tasks, json)
            }
        }
        Cmd::Doctor {
            id,
            harness,
            recent,
            store,
            json,
        } => {
            if store {
                doctor::cmd_doctor_store(json)
            } else {
                doctor::cmd_doctor(id, harness, recent, json)
            }
        }
        Cmd::Task { action } => task::cmd_task(action),
        Cmd::Bus { action } => bus::cmd_bus(action),
        Cmd::Watch {
            interval,
            harness,
            cwd,
            home,
            to,
            token,
        } => archive::cmd_watch(&archive::Archive::resolve(home)?, interval, harness, cwd, to, token),
        Cmd::Archive { home, action } => {
            let a = archive::Archive::resolve(home)?;
            match action {
                ArchiveCmd::Sync {
                    to,
                    token,
                    spool,
                    seal,
                    ingest_spool,
                    pull,
                    export_delta,
                } => archive::cmd_sync(
                    &a,
                    archive::SyncArgs {
                        to,
                        token,
                        spool,
                        seal,
                        ingest_spool,
                        pull,
                        export_delta,
                    },
                ),
                ArchiveCmd::Ls => archive::cmd_ls(&a),
                ArchiveCmd::Path => archive::cmd_path(&a),
            }
        }
        Cmd::Serve {
            port,
            host,
            web,
            token,
            insecure_expose,
            who,
            open,
            hub,
            mint_producer,
        } => {
            let opts = serve::ServeOpts {
                host,
                port,
                web,
                token,
                insecure_expose,
                who: who.or_else(cv_core::task::default_endpoint),
                open,
                mint_producer,
            };
            if hub {
                serve::cmd_serve_with_hub(opts, true)
            } else {
                serve::cmd_serve(opts)
            }
        }
        Cmd::Distill {
            recovery,
            id,
            harness,
            keep_last,
            handoff,
            state_header,
            bricks,
            tail_result_max,
            note_max,
            keep_tail_thinking,
            no_ledger,
            max_bytes,
            max_estimated_tokens,
            allow_unsettled,
            upto,
            with,
            pack,
            force,
            session,
            delivery,
            agent_of,
            model,
            keep_source,
            cwd,
            out,
            json,
        } => {
            let handoff = handoff.as_deref().and_then(cv_core::distill::HandoffMode::parse);
            let opts = cv_core::distill::DistillOptions {
                keep_last: keep_last.unwrap_or_else(|| handoff.map_or(12, |m| m.default_keep_last())),
                tail_result_max,
                note_max,
                keep_tail_thinking,
                ledger: !no_ledger,
                retrieve_ref: None,
                handoff,
                state_header,
                dyadic_bricks: bricks,
            };
            let target = cmd::distill::target_for(session, delivery, agent_of, model, cwd, out)?;
            let retire = !keep_source && upto.is_none() && !recovery.uncompact && recovery.pre_compaction.is_none();
            cmd::distill::cmd_distill(
                &id,
                harness,
                opts,
                recovery,
                upto,
                &with,
                pack,
                force,
                target,
                retire,
                json,
                max_bytes,
                max_estimated_tokens,
                allow_unsettled,
            )
        }
        Cmd::Adopt {
            agents,
            into,
            from,
            dry_run,
            force,
            join,
            model,
            json,
        } => cmd::adopt::cmd_adopt(cmd::adopt::AdoptArgs {
            agents,
            into,
            from,
            dry_run,
            force,
            join,
            model,
            json,
        }),
        Cmd::Splice {
            recovery,
            specs,
            session,
            carry_agents,
            agent_of,
            harness,
            out,
            json,
            export,
            cwd,
            thinking,
        } => {
            // `--session` / `--agent-of` take the distill destinations (`--out`/`--cwd` ride along
            // with `--session`); without them `--out`/`--cwd` keep their harness-emit meaning.
            let resumable = if session || agent_of.is_some() {
                Some(cmd::distill::target(session, agent_of, None, cwd.clone(), out.clone())?)
            } else {
                None
            };
            reshape::cmd_splice(reshape::SpliceArgs {
                recovery,
                specs: &specs,
                harness,
                out,
                export,
                cwd,
                thinking: util::parse_thinking(&thinking)?,
                resumable,
                carry_agents: carry_agents.as_deref().map(str::parse).transpose()?,
                json,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::reshape::resolve_declassify_tokens;

    #[test]
    fn declassify_tokens_resolve_from_csv_and_file() {
        // CSV alone: trimmed, lowercased, de-duplicated, order-preserving.
        let got = resolve_declassify_tokens(Some("Exploit, credential ,exploit,".into()), None).unwrap();
        assert_eq!(got, vec!["exploit", "credential"]);

        // File alone: one term per line, `#` comments (inline too) and blanks ignored.
        let dir = std::env::temp_dir().join(format!("cv-declass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("terms.txt");
        std::fs::write(&path, "# a comment\nExfil\n\nauth bypass  # trailing note\n exfil \n").unwrap();
        let got = resolve_declassify_tokens(None, Some(path.clone())).unwrap();
        assert_eq!(got, vec!["exfil", "auth bypass"]);

        // CSV + file compose; duplicates across sources collapse; neither source is required.
        let got = resolve_declassify_tokens(Some("exfil,Attacker".into()), Some(path)).unwrap();
        assert_eq!(got, vec!["exfil", "attacker", "auth bypass"]);
        assert!(resolve_declassify_tokens(None, None).unwrap().is_empty());

        // A missing file is a real error naming the path, not a silent empty list.
        let err = resolve_declassify_tokens(None, Some(dir.join("nope.txt"))).unwrap_err();
        assert!(err.to_string().contains("declassify-tokens-file"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn carry_of(args: &[&str]) -> Option<String> {
        match Cli::try_parse_from(args.iter().copied()).unwrap().cmd {
            Cmd::Prune { carry_agents, .. } | Cmd::Rewind { carry_agents, .. } | Cmd::Splice { carry_agents, .. } => {
                carry_agents
            }
            _ => panic!("not a prune, rewind or splice"),
        }
    }

    /// Off without the flag; the bare flag is `full` and never takes the id after it; a value
    /// needs `=`.
    #[test]
    fn carry_agents_is_off_by_default_bare_is_full_and_a_value_needs_equals() {
        crate::on_main_sized_stack(|| {
            for verb in [&["prune"][..], &["rewind"], &["splice", "--session"]] {
                let args = |rest: &[&'static str]| [&["cv"][..], verb, rest].concat();
                assert_eq!(carry_of(&args(&["abc"])), None);
                assert_eq!(carry_of(&args(&["--carry-agents", "abc"])).as_deref(), Some("full"));
                assert_eq!(carry_of(&args(&["abc", "--carry-agents"])).as_deref(), Some("full"));
                assert_eq!(
                    carry_of(&args(&["abc", "--carry-agents=meta"])).as_deref(),
                    Some("meta")
                );
                assert!(Cli::try_parse_from(args(&["abc", "--carry-agents=all"])).is_err());
            }
            assert!(Cli::try_parse_from(["cv", "prune", "abc", "--carry-agents", "--copy-resources"]).is_err());
            assert!(Cli::try_parse_from(["cv", "splice", "abc", "--carry-agents"]).is_err());
        });
    }

    #[test]
    fn clap_tree_is_valid() {
        crate::on_main_sized_stack(|| build_cli().debug_assert());
    }

    /// Every visible command sits in exactly one group, and every grouped name is a real
    /// command — the table and the enum cannot drift apart.
    #[test]
    fn groups_cover_every_visible_command() {
        crate::on_main_sized_stack(groups_cover_every_visible_command_body);
    }

    fn groups_cover_every_visible_command_body() {
        let cmd = Cli::command();
        let visible: Vec<&str> = cmd
            .get_subcommands()
            .filter(|s| !s.is_hide_set())
            .map(|s| s.get_name())
            .collect();
        for name in &visible {
            let n = GROUPS.iter().filter(|(_, cmds)| cmds.contains(name)).count();
            assert_eq!(
                n, 1,
                "visible command {name:?} must be in exactly one group (found {n})"
            );
        }
        for (group, names) in GROUPS {
            for name in names.iter() {
                assert!(
                    visible.contains(name),
                    "group {group:?} lists {name:?}, which is not a visible command"
                );
            }
        }
        // Removed commands are gone outright (no hidden stubs).
        for old in [
            "timeline",
            "redact",
            "diff",
            "board",
            "fork",
            "loom",
            "tree",
            "compaction",
            "prompts",
            "mcp",
            "scry",
            "deferrals",
        ] {
            assert!(
                !cmd.get_subcommands().any(|s| s.get_name() == old),
                "{old} must not exist"
            );
        }
    }

    /// `cv --help` lists the groups and ends with the recipes pointer.
    #[test]
    fn help_is_grouped_and_ends_with_recipes() {
        crate::on_main_sized_stack(help_is_grouped_and_ends_with_recipes_body);
    }

    fn help_is_grouped_and_ends_with_recipes_body() {
        let help = build_cli().render_long_help().to_string();
        for (group, _) in GROUPS {
            assert!(
                help.contains(&format!("  {group}\n")),
                "group {group:?} missing:\n{help}"
            );
        }
        assert!(help.trim_end().ends_with(RECIPES_FOOTER), "footer:\n{help}");
        assert!(
            !help.contains("    timeline ") && !help.contains("    redact "),
            "stubs leak:\n{help}"
        );
        // The flat clap list is gone — commands appear under their group only.
        assert_eq!(help.matches("\n    ls ").count(), 1, "{help}");
    }
}

//! Full-text search via tantivy.
//!
//! A session is one **meta** doc plus its **body** docs (`kind`), all sharing its `id`. The meta doc
//! owns what describes the session as a whole — the freshness signature, the label, the dates, the
//! preview — and is rewritten on every pass; the body docs hold the searchable text in chunks, each
//! stamped with the index of its first message (`first_msg`), so a pass that resumes at message
//! `n` of a grown transcript replaces only the body docs from `n` on (see [`sweep`]).
//!
//! Schema fields:
//! - `id`         STRING | STORED  — exact session id (the delete key on reindex)
//! - `kind`       STRING | STORED  — `meta` or `body`
//! - `harness`    STRING | STORED  — fielded filter, e.g. `harness:claude`
//! - `cwd`        TEXT   | STORED  — tokenized so path fragments are searchable
//! - `title`      TEXT   | STORED  — on the meta doc the current label; on a body doc the label
//!   when it was written (so a title term still matches a conjunctive query on that chunk)
//! - `body`       TEXT             — the session's own exchange (prompts, replies, tool calls and
//!   results, sub-agent hand-offs, errors), body docs only; **indexed but not stored**
//! - `context`    TEXT             — what surrounds the exchange (injected instruction files,
//!   system prompts, hook output, notices, compaction summaries), in body docs of its own so
//!   each field stays one contiguous run; matched only when a query asks ([`crate::Scope`])
//! - `first_msg`  i64 INDEXED | STORED — body docs: the index of the first message they hold
//! - `marks`      TEXT STORED (only) — body docs: at which token each message begins ([`Marks`]), so
//!   a match's position names the message it is in
//! - `path`       STRING | STORED  — source file, so a hit can be snippeted by re-reading just
//!   that one session live (no full stored body — keeps the index lean)
//! - `preview`    STORED (only)    — meta doc: ~240-char whitespace-collapsed head of the body
//!   (~240 bytes/session), the snippet fallback when the source file has moved/changed
//! - `created_at`/`updated_at` i64 INDEXED | STORED — returned on hits + future sort/filter;
//!   `updated_at` only on the meta doc (it moves with every append, and a resumed pass keeps the
//!   body docs it does not replace)
//! - `mtime`      i64 STORED       — meta doc: file mtime, still used for non-append transcript stores
//! - `discovery_metadata` STORED — discovery inputs and provenance guarding skip/resume;
//!   changed body facets require a whole rewrite because body text is not stored.
//! - `size`       i64 STORED       — meta doc: file size, the primary incremental-index key for
//!   append-only session logs. Skip also requires the captured primary identity and auxiliary
//!   source guards; a changed tuple or identity requires a pass.
//!
//! Indexing is **incremental** by default: only sessions whose file signature changed (plus new ones)
//! are (re)written, and sessions whose files vanished are deleted. A full rebuild is `rebuild=true`.
//! Complete validated revisions replace old ones in atomic batches. Failed reads keep the last
//! good searchable body and remain stale; rebuild forces rereads without clearing good revisions.
//! Snippets are generated **live** from the top hits (re-reading the session, capped) rather than
//! from a stored copy of every body — which is what keeps the on-disk index small.

#[cfg(test)]
mod observe;
#[cfg(test)]
use observe::{body_hash, SweepWork};
mod directory;
mod live;
mod prepared;
mod staging;
mod sweep;
mod unread;
pub use live::{BadLiveBytes, Budget, LiveRead, Suffix, LIVE_BYTES_VAR};
pub use prepared::{IndexedAnswer, PreparedIndex, QueryWork};
use staging::DocumentBatch;
use sweep::*;
use unread::{Fault, Unread};

#[cfg(test)]
use crate::ingest::text::PREVIEW_CHARS;
use crate::ingest::text::{self as index_text, Preview};
#[cfg(test)]
use crate::ingest::AdmittedDocument;
use crate::ingest::{Admission, Writer};
use crate::refresh::Coverage;
use crate::Hit;
use anyhow::{Context, Result};
use cv_core::contained::{contained, Panicked};
use cv_core::scan::{ceil_char, floor_char};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use tantivy::collector::TopDocs;
use tantivy::directory::{MmapDirectory, INDEX_WRITER_LOCK};
use tantivy::query::QueryParser;
use tantivy::schema::{
    Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, Value, INDEXED, STORED, STRING,
};
use tantivy::{Directory, Index, TantivyDocument, Term};

#[derive(Clone)]
struct Fields {
    /// Composite identity for grouping, metadata lookup and deletion.
    id: Field,
    native_id: Field,
    kind: Field,
    first_msg: Field,
    harness: Field,
    cwd: Field,
    title: Field,
    body: Field,
    /// Structural keys of an exchange doc ([`facets_of`]): indexed beside `body`, never stored,
    /// so a query can match a turn by what it did while snippets stay the verbatim text.
    facets: Field,
    context: Field,
    marks: Field,
    path: Field,
    preview: Field,
    created_at: Field,
    updated_at: Field,
    mtime: Field,
    size: Field,
    discovery_metadata: Field,
    /// The meta doc's [`cv_core::source::Record`] of what its docs were read from. It commits with
    /// them, so an index is as fresh as it says whatever becomes of the catalog beside it.
    record: Field,
    /// Sub-agent provenance, written only on folded-in sub-agent docs :
    /// `parent_id` is fielded (`parent_id:<top-level id>` filters to one parent's whole forest),
    /// `agent_id`/`workflow` are stored-only attribution carried onto the hit. NULL/absent on
    /// top-level docs, which keeps those docs byte-for-byte as before.
    parent_id: Field,
    agent_id: Field,
    workflow: Field,
}

/// The tokenizer of every searched text field: tantivy's default (alphanumeric runs, lowercased),
/// which drops tokens of 40 bytes and more, except that a token of up to 128 bytes is kept. A full
/// git SHA is 40 hex digits and a SHA-512 digest 128; longer runs are encoded data.
const TOKENIZER: &str = "cv";
const LONGEST_TOKEN: usize = 128;

fn with_tokenizer(index: Index) -> Index {
    use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
    let analyzer = TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(LONGEST_TOKEN + 1))
        .filter(LowerCaser)
        .build();
    index.tokenizers().register(TOKENIZER, analyzer);
    index
}

fn build_schema() -> Schema {
    let text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let mut b = Schema::builder();
    b.add_text_field("session_key", STRING | STORED);
    b.add_text_field("kind", STRING | STORED);
    b.add_text_field("id", STRING | STORED);
    b.add_i64_field("first_msg", INDEXED | STORED);
    b.add_text_field("harness", STRING | STORED);
    b.add_text_field("cwd", text.clone() | STORED);
    b.add_text_field("title", text.clone() | STORED);
    b.add_text_field("body", text.clone());
    b.add_text_field("facets", text.clone()); // indexed, never stored: see `Fields::facets`
    b.add_text_field("context", text); // what surrounds the exchange: searched only when asked
    b.add_text_field("path", STRING | STORED);
    b.add_text_field("preview", STORED); // stored-only: never searched, just the snippet fallback
    b.add_i64_field("created_at", INDEXED | STORED);
    b.add_i64_field("updated_at", INDEXED | STORED);
    b.add_i64_field("mtime", STORED);
    b.add_text_field("discovery_metadata", STORED); // append reuse guard, not searched
    b.add_i64_field("size", STORED); // primary incremental key for append-only logs
    b.add_text_field("parent_id", STRING | STORED); // fielded: `parent_id:<id>` scopes to a forest
    b.add_text_field("agent_id", STRING | STORED); // stored attribution
    b.add_text_field("workflow", STRING | STORED); // stored attribution
    b.add_text_field("marks", STORED);
    b.add_text_field("record", STORED); // meta doc: the certificate of what it was read from
    b.build()
}

fn fields_of(schema: &Schema) -> Result<Fields> {
    let get = |name: &str| schema.get_field(name);
    Ok(Fields {
        id: get("session_key")?,
        native_id: get("id")?,
        kind: get("kind")?,
        first_msg: get("first_msg")?,
        harness: get("harness")?,
        cwd: get("cwd")?,
        title: get("title")?,
        body: get("body")?,
        facets: get("facets")?,
        context: get("context")?,
        marks: get("marks")?,
        path: get("path")?,
        preview: get("preview")?,
        created_at: get("created_at")?,
        updated_at: get("updated_at")?,
        mtime: get("mtime")?,
        size: get("size")?,
        discovery_metadata: get("discovery_metadata")?,
        record: get("record")?,
        parent_id: get("parent_id")?,
        agent_id: get("agent_id")?,
        workflow: get("workflow")?,
    })
}

/// Open the index at `dir`, creating it when there is none.
fn open_or_create(dir: &Path) -> Result<(Index, Fields)> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating tantivy dir {}", dir.display()))?;
    if dir.join("meta.json").try_exists()? {
        return open_layout(dir, false);
    }
    let index = directory::create(dir, build_schema())
        .with_context(|| format!("creating tantivy index in {}", dir.display()))?;
    let fields = fields_of(&index.schema())?;
    Ok((index, fields))
}

/// Open the index at `dir` for **querying**: never creates and never deletes — a transient open
/// failure during a search must not wipe an index that took an hour to build.
fn open_existing(dir: &Path) -> Result<(Index, Fields)> {
    open_layout(dir, true)
}

/// An index of another layout is refused, never read or converted. The default location is named
/// for its layout ([`cv_core::env::fulltext_dir`]), so only an explicit `dir` can hold one.
fn open_layout(dir: &Path, read_only: bool) -> Result<(Index, Fields)> {
    let index =
        directory::open(dir, read_only).with_context(|| format!("opening tantivy index at {}", dir.display()))?;
    anyhow::ensure!(
        index.schema() == build_schema(),
        "the full-text index at {} has another cv's layout; `cv index --rebuild` replaces it",
        dir.display()
    );
    let fields = fields_of(&index.schema())?;
    Ok((index, fields))
}

/// Remove an index no reader can use (another layout, or damaged) before a rebuild writes a new
/// one in its place. A usable one stays, and the rebuild replaces it session by session.
fn clear_unusable(dir: &Path) -> Result<()> {
    if !dir.join("meta.json").try_exists()? {
        return Ok(());
    }
    let usable = || -> Result<()> {
        let (index, fields) = open_existing(dir)?;
        read_indexed_metadata(&index, &fields, true).map(|_| ())
    };
    let Err(why) = usable() else { return Ok(()) };
    let lock = MmapDirectory::open(dir)?
        .acquire_lock(&INDEX_WRITER_LOCK)
        .context("replacing an unusable index another writer holds")?;
    eprintln!("cv: replacing the unusable index at {}: {why:#}", dir.display());
    // The metadata goes first: without it the rest is no index, whenever this stops.
    std::fs::remove_file(dir.join("meta.json"))?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name();
        // Locks keep their inodes: another process may be waiting on one.
        if name.to_string_lossy().ends_with(".lock") || !entry.file_type()?.is_file() {
            continue;
        }
        std::fs::remove_file(entry.path())?;
    }
    drop(lock);
    Ok(())
}

const COMMIT_EVERY: usize = 256;

/// How many sessions a sweep reads between two reports of its progress ([`Coverage`]).
const BATCH: usize = 512;

/// A segment at most this many bytes on disk sits in the bottom merge tier; each tier above holds
/// segments [`TIER_FANOUT`] times larger than the one below.
const TIER_FLOOR: u64 = 8 << 20;

/// How many segments a tier holds before [`compact`] merges them into one.
const TIER_FANOUT: usize = 8;

/// A segment whose deleted-doc share exceeds this is rewritten alone, dropping the dead docs (an
/// actively-written session is re-indexed on every run, so its old docs pile up as tombstones).
const DEAD_RATIO: f32 = 0.5;

/// A writer that never merges on its own. tantivy's default `LogMergePolicy` tiers segments by doc
/// count with a 10,000-doc floor, and this index has ~31k docs in all (a doc is a 4 MB chunk), so
/// every segment but the largest shares one tier: every commit started a background merge of
/// ~1.2 GB that ran ~11 s at ~1 GB resident — and `cv index` exited first, abandoning it, so the
/// next run started it again. Merging is [`compact`]'s job, sized by bytes, run to completion.
fn open_writer(index: &Index, heap: usize) -> Result<Writer> {
    let writer = Writer::new(index, heap)?;
    // A handle opened before a schema migration must never write its old schema into the
    // replacement generation. The writer lock now protects this check until writer drop.
    let current = Index::open(index.directory().clone())?;
    anyhow::ensure!(
        current.schema() == index.schema(),
        "index schema changed while opening writer; retry indexing"
    );
    writer.set_merge_policy(Box::new(tantivy::indexer::NoMergePolicy));
    Ok(writer)
}

/// The next full byte-size tier or mostly-deleted segment. Both planning and execution use
/// this selection, so an unchanged refresh can skip its writer only when no compaction is pending.
fn compaction_candidates(dir: &Path, index: &Index) -> Result<Option<Vec<tantivy::index::SegmentId>>> {
    compaction_candidates_at_floor(dir, index, TIER_FLOOR)
}

fn compaction_candidates_at_floor(
    dir: &Path,
    index: &Index,
    floor: u64,
) -> Result<Option<Vec<tantivy::index::SegmentId>>> {
    let bytes = |m: &tantivy::index::SegmentMeta| -> u64 {
        m.list_files()
            .iter()
            .filter_map(|f| {
                std::fs::metadata(dir.join(f))
                    .inspect_err(|error| {
                        if error.kind() != std::io::ErrorKind::NotFound {
                            cv_core::env::warn_once(
                                "search metadata",
                                format_args!("{}: {error}", dir.join(f).display()),
                            );
                        }
                    })
                    .ok()
            })
            .map(|md| md.len())
            .sum()
    };
    let tier = |b: u64| -> u32 {
        let mut t = 0;
        let mut cap = floor;
        while b > cap {
            t += 1;
            cap = cap.saturating_mul(TIER_FANOUT as u64);
        }
        t
    };
    let metas = index.searchable_segment_metas().context("listing segments")?;
    let mut tiers: std::collections::BTreeMap<u32, Vec<tantivy::index::SegmentId>> = Default::default();
    let mut pick: Option<Vec<tantivy::index::SegmentId>> = None;
    for m in &metas {
        if m.max_doc() > 0 && m.num_deleted_docs() as f32 / m.max_doc() as f32 > DEAD_RATIO {
            pick = Some(vec![m.id()]);
            break;
        }
        tiers.entry(tier(bytes(m))).or_default().push(m.id());
    }
    Ok(pick.or_else(|| tiers.into_values().find(|ids| ids.len() >= TIER_FANOUT)))
}

/// Merge the committed segments by size tier, synchronously: any tier holding [`TIER_FANOUT`]
/// segments becomes one segment, and a segment past [`DEAD_RATIO`] is rewritten alone, until no
/// rule fires. An unchanged source set can still finish compaction left pending by an earlier run.
/// Bottom-tier outputs can remain in that tier and merge again; deletion cleanup uses document
/// share, not physical deleted-byte share.
/// Byte tiers constrain grouping, but do not guarantee one rewrite per byte per tier.
/// Returns the merges run.
fn compact(dir: &Path, index: &Index, writer: &mut Writer) -> Result<usize> {
    compact_with_candidates(dir, index, writer, compaction_candidates)
}

fn compact_with_candidates(
    dir: &Path,
    index: &Index,
    writer: &mut Writer,
    mut candidates: impl FnMut(&Path, &Index) -> Result<Option<Vec<tantivy::index::SegmentId>>>,
) -> Result<usize> {
    let mut merges = 0;
    loop {
        let pick = candidates(dir, index)?;
        let Some(ids) = pick else { break };
        writer.merge(&ids).wait().context("merging segments")?;
        merges += 1;
        // A merge tantivy declined leaves its inputs in place; stop rather than pick them forever.
        let after: HashSet<_> = index
            .searchable_segment_ids()
            .context("listing segments")?
            .into_iter()
            .collect();
        if ids.iter().all(|id| after.contains(id)) {
            break;
        }
    }
    if merges > 0 {
        writer
            .garbage_collect_files()
            .wait()
            .context("collecting merged-away segment files")?;
    }
    Ok(merges)
}

/// Searchable bytes per tantivy document. A session's body is flushed into **multiple** docs (all
/// sharing the session id) at the first message end past this size, or mid-message at twice it,
/// so the index never holds a whole large session's body at once — search dedups hits back to one
/// row per id. 4 MB keeps per-doc memory bounded while staying well above almost every individual
/// message. 2 KB under test, so the small fixtures span several docs.
const CHUNK_BYTES: usize = if cfg!(all(test, not(feature = "probe-heap"))) {
    2048
} else {
    4 * 1024 * 1024
};

/// Discover + parse every session and bring the index at `dir` up to date.
///
/// Incremental by default: a session whose freshness signature already matches the index is
/// **skipped** (no re-parse cost beyond the metadata scan, no rewrite); changed sessions are
/// replaced; new ones added; and sessions whose source files no longer exist are deleted. Pass
/// `rebuild = true` to force complete rereads while retaining each prior revision until replaced. Returns the number of sessions discovered
/// (not just the changed ones).
///
/// **Chunked ingestion:** each session streams message-by-message into a bounded body buffer that
/// flushes a tantivy document every [`CHUNK_BYTES`], so a large session is indexed as several small
/// docs (same id) and the indexer never holds its whole body. Commits periodically so segments flush
/// rather than accumulating in the writer's heap.
///
/// **Event ride-along:** the same single adapter pass also feeds the event catalog
/// ([`cv_core::events`] — file edits/reads, commands, errors → `cv events` / `cv touched`) via a
/// [`cv_core::TeeSink`]. Events keep their own published baselines, so an FTS-only
/// `--rebuild` doesn't force an event re-ingest and a tantivy-fresh session whose events are
/// missing gets an events-only catch-up pass; when both are stale the session is read exactly once.
/// Failed parses or event publications keep successful independent work, clear unsafe resume
/// marks, and report an incomplete index after the sweep finishes.
///
/// **Sub-agents:** every session's sub-agent forest ([`forest`]) is indexed with it, each agent a
/// session of its own tagged with its parent, agent id and workflow run, so that a hit says which
/// agent of which workflow of which parent it came from.
///
/// **Decode once:** discovery runs beside the sweep and hands over each rollout it decodes in
/// full; [`sweep_decoded`] reads it at once from those bytes, so a cold index decodes every
/// compressed rollout once. Returns the discovered refs too.
pub fn index_all(dir: &Path, rebuild: bool, strict: bool) -> Result<(Indexed, Vec<cv_core::SessionRef>)> {
    index_pass(dir, rebuild, strict, false)
}

/// [`index_all`] as a refresh nobody asked for ([`crate::refresh`]): it stops rather than fill the
/// disk, and removes only what is gone from disk. It inherits the environment of whatever search
/// or hook started it, which may name other harness homes than the index was built from; a session
/// that is only outside this environment's roots is not a removed one.
pub(crate) fn refresh(dir: &Path) -> Result<Indexed> {
    index_pass(dir, false, false, true).map(|(indexed, _)| indexed)
}

fn index_pass(
    dir: &Path,
    rebuild: bool,
    strict: bool,
    background: bool,
) -> Result<(Indexed, Vec<cv_core::SessionRef>)> {
    let default_index = dir == crate::default_tantivy_dir();
    let _hub_guard = default_index.then(|| lock_hub_index(dir)).transpose()?;
    if default_index {
        cv_core::catalog::record_index_pass();
    }
    let threads = cv_core::resolve_worker_threads(None)?;
    cv_core::with_worker_threads(threads, || {
        if rebuild {
            clear_unusable(dir)?;
        }
        Coverage::begin(dir);
        let swept = sweep_all(dir, rebuild, background);
        Coverage::end(dir, &swept);
        let (swept, refs) = swept?;
        let left_alone = swept.left_alone;
        let indexed = report(swept, rebuild, strict)?;
        // Every error left here is a session that could not be read ([`report`]).
        if default_index && indexed.errors == left_alone {
            index_changed_heads_locked(&cv_core::state::hub::HubStore::default_hub()?, dir)?;
        }
        Ok((indexed, refs))
    })
}

// Serializes the cross-store publication with full discovery (including schema swaps).
fn lock_hub_index(dir: &Path) -> Result<std::fs::File> {
    let parent = dir.parent().context("missing search directory parent")?;
    std::fs::create_dir_all(parent)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(".hub-index.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Catch up the default text and event indexes using only changed or deleted hub selectors.
pub fn index_changed_heads(hub: &cv_core::state::hub::HubStore) -> Result<u64> {
    anyhow::ensure!(!cv_core::env::frozen(), "cannot index hub heads under --frozen");
    let dir = crate::default_tantivy_dir();
    let _guard = lock_hub_index(&dir)?;
    index_changed_heads_locked(hub, &dir)
}

fn index_changed_heads_locked(hub: &cv_core::state::hub::HubStore, dir: &Path) -> Result<u64> {
    let Some((latest, _)) = hub.latest_generation_fast()? else {
        return Ok(0);
    };
    let initialized = if dir.join("meta.json").is_file() {
        None
    } else {
        Some(open_or_create(dir)?)
    };
    let consumer = source_consumer(dir)?;
    let after = cv_core::events::hub_index_cursor(&consumer)?;
    if after == latest {
        hub.record_indexed_generation(after)?;
        return Ok(after);
    }
    let (generation, changes) = hub.index_changes_since(if after > latest { 0 } else { after })?;
    let mut removed = Vec::new();
    let mut jobs = Vec::new();
    let mut probe = cv_core::source::Probe::default();
    for (selector, entry) in changes {
        let backing = entry
            .map(|e| cv_core::custody::backing_from_hub_head(hub.packs_dir(), e))
            .transpose()?
            .flatten();
        if let Some(b) = backing {
            let r = b.reference.clone();
            let (source, (mtime, size)) = index_text::snapshot(&mut probe, &r, 0);
            jobs.push(Job {
                backing: Some(Box::new(b)),
                r,
                mtime,
                size,
                fts: true,
                events: true,
                existing: true,
                grew: false,
                source,
                dependencies_fresh: false,
                prov: Default::default(),
                mark: None,
                mark_loaded: true,
                decoded: None,
                appended: None,
            });
        } else {
            removed.push(selector);
        }
    }
    if !jobs.is_empty() || !removed.is_empty() {
        let (index, f) = match initialized {
            Some(pair) => pair,
            None => open_or_create(dir)?,
        };
        let mut writer = open_writer(&index, 60_000_000)?;
        for selector in &removed {
            writer.delete_term(Term::from_field_text(f.id, selector));
        }
        if !jobs.is_empty() {
            let ran = run_jobs(&mut writer, &f, jobs)?;
            anyhow::ensure!(
                ran.errors == 0 && ran.unreadable.is_empty(),
                "hub index incomplete: {}",
                ran.first_error.as_deref().unwrap_or("unreadable session")
            );
        } else {
            writer.commit()?;
        }
        compact(dir, &index, &mut writer)?;
    }
    cv_core::events::finish_hub_index(&consumer, generation, &removed)?;
    hub.record_indexed_generation(generation)?;
    Ok(generation)
}

/// Discovery beside [`sweep_decoded`], then the full sweep over what discovery found.
fn sweep_all(dir: &Path, rebuild: bool, background: bool) -> Result<(Swept, Vec<cv_core::SessionRef>)> {
    if background {
        crate::refresh::check_room(dir, 0)?;
    }
    let sources = cv_core::source::read_scope();
    let (handoff, decoded) = cv_core::codex_handoff::channel(DECODED_WINDOW, decoded_slots());
    let (early, inventory) = std::thread::scope(|scope| {
        let sources = &sources;
        let discovery = scope.spawn(cv_core::env::carry(move || {
            sources.run(|| cv_core::discover_all_handing_off_inventory(handoff))
        }));
        let early = sweep_decoded(dir, rebuild, decoded);
        let refs = discovery
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (early, refs)
    });
    let early = early?;
    let cv_core::DiscoveryInventory { refs, errors } = inventory;
    // A rebuild forces every selected session once, including those discovery did not decode.
    // Already completed early copies still undergo the full freshness/authority check.
    let empty = HashSet::new();
    let rebuilt = early.as_ref().map_or(&empty, |ran| &ran.completed);
    let mut swept = sweep_refs_after(dir, &refs, rebuild, rebuilt, errors == 0, background)?;
    if errors != 0 {
        swept.errors += errors;
        swept.first_error.get_or_insert_with(|| {
            format!("discovery incomplete ({errors} source errors); preserved sessions absent from this inventory")
        });
    }
    if let Some(early) = early {
        // Early sessions are fresh to the full plan; count them where they were read. Their
        // failures stayed stale, and the full plan read them again.
        swept.changed += early.changed;
        swept.unchanged = swept.unchanged.saturating_sub(early.changed);
        #[cfg(test)]
        {
            swept.observed.early = early.changed;
        }
    }
    Ok((swept, refs))
}

/// Sweep the sessions discovery hands over decoded while it goes on: each planned on arrival
/// against the index as it stood and read from the bytes discovery decoded, then committed, so
/// the full plan finds them fresh. A second copy of an id is left to the full plan, which picks
/// the preferred copy (rewriting the early one's docs and events if it was not). `None` when
/// discovery decoded nothing, which opens no writer.
/// This early plan is provisional: the full sweep always follows and rechecks index metadata.
/// Unlike its terminal cheap-skip path, this phase needs no separate meta.json recheck.
fn sweep_decoded(dir: &Path, rebuild: bool, decoded: cv_core::codex_handoff::Receiver) -> Result<Option<Ran>> {
    let Some(first) = decoded.recv() else {
        return Ok(None);
    };
    let (index, f) = open_or_create(dir)?;
    let mut writer = open_writer(&index, 60_000_000)?;
    let state = PlanState::load(dir, &index, &f)?;
    let ran = run_fed(&mut writer, &f, available_workers(), move |feed| {
        let top = cv_core::events::Provenance::default();
        let (mut probe, mut left_alone) = (cv_core::source::Probe::default(), Vec::new());
        let mut ids = HashSet::new();
        // A session known under another path may be the same file spelled another way, which the
        // full plan finds out.
        let known: HashSet<String> = state.metadata.values().map(|m| m.session.id.clone()).collect();
        let mut next = Some(first);
        while let Some(handed) = next {
            // Plan what discovery handed over meanwhile as one batch.
            let mut jobs = Vec::new();
            let mut item = Some(handed);
            while let Some((r, bytes)) = item {
                let spelled_otherwise = known.contains(&r.id)
                    && state
                        .metadata
                        .get(&r.session_selector())
                        .is_none_or(|m| m.session.path != r.path);
                if !spelled_otherwise && ids.insert(r.session_selector()) {
                    if let (_, Some(mut job)) = state.job(&mut probe, &mut left_alone, &r, &top, rebuild) {
                        job.decoded = Some(bytes);
                        jobs.push(job);
                    }
                }
                item = decoded.try_recv();
            }
            if !jobs.is_empty() {
                feed.push(jobs)?;
            }
            next = decoded.recv();
        }
        Ok(())
    })?;
    writer.commit().context("committing index")?;
    cv_core::resume::update(&ran.marks);
    Ok(Some(ran))
}

pub fn index_sessions(dir: &Path, refs: impl AsRef<[cv_core::SessionRef]>, rebuild: bool) -> Result<usize> {
    let _sources = cv_core::source::read_scope();
    if rebuild {
        clear_unusable(dir)?;
    }
    Ok(report(sweep_refs(dir, refs.as_ref(), rebuild)?, rebuild, false)?.total)
}

/// A session a sweep could not read, and why.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Unreadable {
    pub id: String,
    pub harness: String,
    pub reason: String,
}

/// What `cv index` committed.
#[derive(Debug)]
pub struct Indexed {
    /// Top-level sessions seen.
    pub total: usize,
    /// Sessions whose documents this pass (re)wrote.
    pub changed: usize,
    /// Sessions reaped because their files are gone.
    pub removed: usize,
    /// Parses and publications that failed.
    pub errors: usize,
    /// Sessions left out of the index this pass (a later pass retries each).
    pub unreadable: Vec<Unreadable>,
}

/// Say what a sweep did. A session that cannot be read is a warning when the index committed
/// the rest; an unwritable catalog, a pass that read nothing, or any failure under `strict` fail.
fn report(swept: Swept, rebuild: bool, strict: bool) -> Result<Indexed> {
    if !rebuild {
        eprintln!(
            "  ↳ index: {} changed/new ({} read from where the last pass stopped), {} removed, {} unchanged, {} errors",
            swept.changed, swept.resumed, swept.removed, swept.unchanged, swept.errors
        );
        if swept.copies != 0 {
            eprintln!(
                "  ↳ {} discovered copies resolved to their preferred logical session",
                swept.copies
            );
        }
    }
    for kept in &swept.absent {
        eprintln!(
            "cv: warning: kept {} indexed session(s) of {} whose store is absent (nothing below {}); they answer searches as last indexed until the store returns",
            kept.sessions,
            kept.harness,
            kept.nearest.display()
        );
    }
    let unread = swept.unreadable.len();
    anyhow::ensure!(
        swept.errors == unread,
        "index incomplete: {} publication(s) failed: {}; retry cv index",
        swept.errors - unread,
        swept.first_error.as_deref().unwrap_or("unknown error")
    );
    if let Some(first) = swept.unreadable.first() {
        let summary = format!(
            "{unread} session(s) could not be indexed this pass; each is tried again by the next, or, where cv itself failed on it, when it changes (first: {} ({}): {})",
            first.id, first.harness, first.reason
        );
        anyhow::ensure!(!strict, "index incomplete: {summary}");
        anyhow::ensure!(swept.changed + swept.unchanged != 0, "index incomplete: {summary}");
        eprintln!("cv: warning: {summary}");
    }
    Ok(Indexed {
        total: swept.total,
        changed: swept.changed,
        removed: swept.removed,
        errors: swept.errors,
        unreadable: swept.unreadable,
    })
}

/// What one [`sweep`] did.
#[derive(Default)]
pub(crate) struct Swept {
    /// Top-level sessions seen.
    pub total: usize,
    /// Discovered duplicate copies omitted from the global-ID index.
    pub copies: usize,
    /// Sessions (top-level or folded sub-agents) whose FTS docs were (re)written.
    pub changed: usize,
    /// Requested logical sessions whose FTS documents were already fresh.
    pub unchanged: usize,
    /// Parses and event or search baseline publications that failed (successful independent
    /// work is kept).
    pub errors: usize,
    /// The first publication failure.
    first_error: Option<String>,
    /// Sessions that could not be read, of [`Self::errors`].
    pub unreadable: Vec<Unreadable>,
    /// Of those, the ones not tried because an earlier pass failed on the same source ([`Unread`]).
    left_alone: usize,
    /// Sessions reaped because their files are gone.
    pub removed: usize,
    /// Indexed sessions kept because their store is gone, not they from it.
    absent: Vec<AbsentStore>,
    /// Sessions read only from their mark on.
    pub resumed: usize,
    #[cfg(test)]
    observed: observe::Sweep,
}

/// Inputs copied into retained body documents: the discovered ref, as discovery spelled it, and
/// the forest provenance. Updated time and file signature live only on the replaceable meta
/// document; body, preview and first-message boundaries come from the verified transcript prefix.
/// The count is not an input (a pass fills it), so it is never held.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct DiscoveryMetadata {
    session: cv_core::SessionRef,
    parent_id: Option<String>,
    agent_id: Option<String>,
    workflow: Option<String>,
}

impl DiscoveryMetadata {
    /// The [`cv_core::SessionRef::FIELDS`] only the meta doc carries: an append may move them
    /// while every body document is retained.
    const META_ONLY: [&'static str; 2] = ["updated_at", "message_count"];

    fn new(r: &cv_core::SessionRef, prov: &cv_core::events::Provenance) -> Self {
        Self {
            session: cv_core::SessionRef {
                message_count: None,
                ..r.clone()
            },
            parent_id: prov.parent_id.clone(),
            agent_id: prov.agent_id.clone(),
            workflow: prov.workflow.clone(),
        }
    }

    fn same_body(&self, other: &Self) -> bool {
        (&self.parent_id, &self.agent_id, &self.workflow) == (&other.parent_id, &other.agent_id, &other.workflow)
            && self
                .session
                .changed_fields(&other.session)
                .all(|field| Self::META_ONLY.contains(&field))
    }
}

/// One session a sweep must read, and what for.
struct Job {
    /// A collected interval is immutable even if a concurrent receipt publishes its successor.
    backing: Option<Box<cv_core::custody::Backing>>,
    r: cv_core::SessionRef,
    mtime: i64,
    size: i64,
    /// Rewrite its FTS docs (else the pass only feeds the catalog: events and counts).
    fts: bool,
    /// Its events are stale in the SQLite event catalog: tee the pass into an
    /// [`cv_core::events::EventSink`].
    events: bool,
    /// The index holds docs for its id, to delete before the new ones land.
    existing: bool,
    /// Only growth relative to the indexed source can be an append. Equal-size timestamp changes
    /// and truncations require a whole pass, even if a sampled mark still matches.
    grew: bool,
    source: cv_core::source::Baseline,
    dependencies_fresh: bool,
    prov: cv_core::events::Provenance,
    /// Where the last pass over this file left off, if it left a mark.
    mark: Option<cv_core::resume::MarkHead>,
    /// `Feed::push` already queried `resume_marks` on its single catalog connection.
    mark_loaded: bool,
    /// The bytes discovery already decoded for it, read instead of decoding again.
    decoded: Option<cv_core::codex_handoff::Decoded>,
    /// Set by the pass when it left a mark: the primary's prefix as [`Self::source`] captured
    /// it. Its baselines then publish though the session was written under the pass.
    appended: Option<cv_core::source::Prefix>,
}

/// What a sweep worker hands the writer thread, in order per session.
// The test-only staged-reader fault counter crosses Clippy's variant-difference threshold.
#[cfg_attr(test, allow(clippy::large_enum_variant))]
enum Out {
    /// A session's read finished: its events (from the message index given on), counts and new
    /// mark are the writer's to record.
    Done {
        documents: Option<(Delete, DocumentBatch)>,
        job: Box<Job>,
        events: Option<(usize, cv_core::events::EventSpool)>,
        counted: Option<cv_core::stream::Counted>,
        mark: Option<(cv_core::resume::MarkHead, cv_core::stream::Checkpoint)>,
        /// The pass resumed at the job's mark.
        resumed: bool,
        #[cfg(test)]
        callbacks: usize,
    },
    /// A session's staging failed: its previous committed body remains available and stale.
    Failed {
        job: Job,
        err: anyhow::Error,
        transient: bool,
    },
}

/// Which of a session's docs a rewrite replaces.
#[derive(Clone, Copy)]
enum Delete {
    /// None: the index holds none.
    Nothing,
    All,
    /// A pass resumed at this message: its meta doc and the body docs from here on.
    From(usize),
}

/// The catalog keys how far this index has followed the hub by an identity stored in the index
/// directory, so a home moved or copied whole (catalog and index together) keeps its place, and a
/// catalog paired with some other index starts over.
fn source_consumer(dir: &Path) -> Result<String> {
    use std::io::Write;
    let file = dir.join("cv-index-id");
    let read = |file: &Path| indexed_consumer(file);
    if let Some(consumer) = read(&file)? {
        return Ok(consumer);
    }
    // Serialize missing/empty identity repair; never unlink this lock inode.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".cv-index-id.lock"))?;
    lock.lock().context("locking search index identity repair")?;
    if let Some(consumer) = read(&file)? {
        return Ok(consumer);
    }
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("removing empty search index identity"),
    }
    // Write the whole identity aside, then link it into place: a concurrent first open either
    // wins the link or reads the winner's complete identity, never a partial one.
    let id = uuid::Uuid::new_v4().to_string();
    let staged = dir.join(format!(".cv-index-id-{id}"));
    {
        let mut out = std::fs::File::create_new(&staged).with_context(|| format!("staging {}", staged.display()))?;
        out.write_all(id.as_bytes())?;
        out.sync_all()?;
    }
    let linked = std::fs::hard_link(&staged, &file);
    let _ = std::fs::remove_file(&staged);
    match linked {
        Ok(()) => Ok(format!("fts:{id}")),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read(&file)?.with_context(|| format!("reading {}", file.display()))
        }
        Err(e) => Err(e).with_context(|| format!("recording {}", file.display())),
    }
}

/// The consumer an index's identity file names, read only: `None` when it has none yet.
fn indexed_consumer(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(id) if !id.trim().is_empty() => Ok(Some(format!("fts:{}", id.trim()))),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

fn preferred_index_candidates<'a>(
    refs: Vec<(&'a cv_core::SessionRef, &'a cv_core::events::Provenance)>,
) -> Vec<(&'a cv_core::SessionRef, &'a cv_core::events::Provenance)> {
    let mut slots: HashMap<String, usize> = HashMap::new();
    let mut selected: Vec<(&cv_core::SessionRef, &cv_core::events::Provenance)> = Vec::new();
    for (r, prov) in refs {
        if let Some(&slot) = slots.get(&r.session_selector()) {
            let (old, old_prov) = selected[slot];
            // Keep source errors meaningful if no live copy exists.
            if (!r.path.exists())
                .cmp(&(!old.path.exists()))
                .then_with(|| r.preferred_copy_cmp(old))
                .then_with(|| prov.parent_id.cmp(&old_prov.parent_id))
                .is_lt()
            {
                selected[slot] = (r, prov);
            }
        } else {
            slots.insert(r.session_selector(), selected.len());
            selected.push((r, prov));
        }
    }
    selected
}

#[cfg(test)]
fn preferred_index_copies(refs: Vec<cv_core::SessionRef>) -> Vec<cv_core::SessionRef> {
    let prov = cv_core::events::Provenance::default();
    preferred_index_candidates(refs.iter().map(|r| (r, &prov)).collect())
        .into_iter()
        .map(|(r, _)| r.clone())
        .collect()
}

/// Bring the index at `dir` up to date with `refs` (the top-level sessions on disk), on every core.
///
/// The main thread plans (the freshness checks), then `available_parallelism` workers each take
/// whole sessions — largest first, so the giant ones never straggle at the end — and parse them
/// once for FTS docs, events and affordance counts. Everything that writes stays on this thread,
/// fed by a bounded channel: the tantivy writer (so a session's delete precedes its docs, in
/// opstamp order) and every catalog write (sqlite has one writer anyway). Peak memory is bounded
/// at both queues: completed passes use bounded spools; replayed documents keep byte reservations
/// through Tantivy's internal 10,000-document pipeline until indexing consumes each document. The shared
/// [`crate::ingest::DOCUMENT_BYTES`] guard is independent of Tantivy's 50 MB arena budget.
/// Each worker stages a complete validated session in a bounded, privately owned spill. Parser
/// working sets and merge allocations remain separate. Source pressure additionally stays under
/// [`IN_FLIGHT_BYTES`] of estimated transcript (a larger session runs alone). The writer replays
/// complete sessions and commits batches of [`COMMIT_EVERY`] documents or sessions. Metadata is
/// published only after the FTS commit; failed replay rolls back the entire uncommitted batch,
/// preserving the last good revision. A session is never divided across commits.
///
/// **Resumption:** a claude or plain-`.jsonl` codex transcript that has grown since the last pass
/// is read only from that pass's last [`cv_core::stream::Checkpoint`] (its mark, one per file in
/// the catalog, taken every [`CHECKPOINT_EVERY`] bytes) when the mark's sampled guards match
/// ([`cv_core::resume::MarkHead::admit`]) and covers everything this pass feeds: the docs from the
/// mark's message on are replaced, the events from there on, and the counts continue from the
/// mark's. This relies on the adapter's immutable-prefix append contract, not a proof of the
/// whole prefix's contents. Otherwise the session is read whole. New marks are stored only after the commit that
/// holds their docs, so a crash between the two can never leave a mark ahead of the index.
#[cfg(test)]
pub(crate) fn sweep(dir: &Path, refs: Vec<cv_core::SessionRef>, rebuild: bool) -> Result<Swept> {
    sweep_refs(dir, &refs, rebuild)
}

fn sweep_refs(dir: &Path, refs: &[cv_core::SessionRef], rebuild: bool) -> Result<Swept> {
    sweep_refs_after(dir, refs, rebuild, &HashSet::new(), true, false)
}

fn sweep_refs_after(
    dir: &Path,
    refs: &[cv_core::SessionRef],
    rebuild: bool,
    rebuilt: &HashSet<String>,
    prune_missing: bool,
    background: bool,
) -> Result<Swept> {
    let (index, f) = open_or_create(dir)?;
    let total = refs.len();
    let copies = total - refs.iter().map(|r| r.session_selector()).collect::<HashSet<_>>().len();
    let planner = SweepPlanner {
        index: &index,
        f: &f,
        dir,
        refs,
        rebuild,
        rebuilt,
        prune_missing,
        background,
    };
    // Readers can decide an unchanged sweep without starting Tantivy worker threads. If a
    // different writer publishes while we plan, retry against one stable committed snapshot.
    let mut retries = 0;
    let (plan, planned_meta) = loop {
        let before = std::fs::read(dir.join("meta.json"))?;
        let plan = planner.plan()?;
        let compact = compaction_candidates(dir, &index)?.is_some();
        if std::fs::read(dir.join("meta.json"))? != before {
            retries += 1;
            if retries < 3 {
                continue;
            }
            // A busy index falls back to planning under the writer lock below.
            break (plan, before);
        }
        if !rebuild && plan.jobs.is_empty() && plan.missing.is_empty() && !compact {
            cv_core::catalog::finish_pass();
            Coverage::progress(dir, plan.unchanged, 0);
            return Ok(Swept {
                total,
                copies,
                unchanged: plan.unchanged,
                absent: plan.absent,
                errors: plan.unreadable.len(),
                left_alone: plan.left_alone,
                unreadable: plan.unreadable,
                ..Default::default()
            });
        }
        break (plan, before);
    };
    let mut writer = open_writer(&index, 60_000_000)?;
    // The mutation plan must describe the metadata protected by the writer lock, rather than
    // a previously observed index. Ordinary single-writer refreshes need no second plan.
    let plan = planner.under_writer(plan, &planned_meta, &writer)?;
    let SweepPlan {
        unchanged,
        mut jobs,
        missing,
        absent,
        mut unreadable,
        left_alone,
    } = plan;
    let mut unread = Unread::load(dir);
    // Newest first, in batches that each leave a whole index: what a cut pass has read is what a
    // search most likely means, and the next pass goes on from there.
    jobs.sort_by_key(|j| std::cmp::Reverse(j.r.updated_at.and_then(|t| t.timestamp_nanos_opt()).unwrap_or(j.mtime)));
    let mut ran = Ran::default();
    // Sub-agents count: they are most of what a first pass reads.
    let found = unchanged + jobs.iter().filter(|job| job.fts).count();
    while !jobs.is_empty() {
        Coverage::progress(dir, found, jobs.len());
        if background {
            crate::refresh::check_room(dir, jobs.iter().map(source_bytes).sum())?;
        }
        let rest = jobs.split_off(jobs.len().min(BATCH));
        ran.absorb(run_jobs(&mut writer, &f, std::mem::replace(&mut jobs, rest))?);
        unread.update(dir, &ran.completed, std::mem::take(&mut ran.faults));
        if !jobs.is_empty() {
            compact(dir, &index, &mut writer)?;
        }
    }
    Coverage::progress(dir, found, 0);

    // Reap only identities absent from completed discovery. A failed read is still present,
    // so rebuilding retains its last good body too.
    for id in &missing {
        writer.delete_term(Term::from_field_text(f.id, id));
    }
    let removed = missing.len();
    writer.commit().context("committing index")?;
    cv_core::resume::update(&ran.marks);
    cv_core::catalog::finish_pass();
    compact(dir, &index, &mut writer)?;
    unreadable.extend(ran.unreadable);
    Ok(Swept {
        total,
        copies,
        changed: ran.changed,
        unchanged,
        removed,
        absent,
        resumed: ran.resumed,
        errors: ran.errors + unreadable.len(),
        first_error: ran.first_error,
        unreadable,
        left_alone,
        #[cfg(test)]
        observed: ran.observed.finished(&writer.admission),
    })
}

/// Indexed sessions of one harness kept because their store is not there.
#[derive(Debug)]
pub(crate) struct AbsentStore {
    harness: cv_core::Harness,
    sessions: usize,
    /// The nearest directory that still exists above one of them.
    nearest: PathBuf,
}

struct SweepPlan {
    unchanged: usize,
    jobs: Vec<Job>,
    missing: Vec<String>,
    absent: Vec<AbsentStore>,
    unreadable: Vec<Unreadable>,
    left_alone: usize,
}

struct SweepPlanner<'a> {
    index: &'a Index,
    f: &'a Fields,
    dir: &'a Path,
    refs: &'a [cv_core::SessionRef],
    rebuild: bool,
    rebuilt: &'a HashSet<String>,
    prune_missing: bool,
    /// [`refresh`]: a session whose source is there is not missing.
    background: bool,
}

impl SweepPlanner<'_> {
    // The borrow keeps the writer lock alive while we validate or replace the plan.
    fn under_writer(&self, plan: SweepPlan, planned_meta: &[u8], _writer: &Writer) -> Result<SweepPlan> {
        if std::fs::read(self.dir.join("meta.json"))? != planned_meta {
            self.plan()
        } else {
            Ok(plan)
        }
    }

    fn plan(&self) -> Result<SweepPlan> {
        let Self {
            index,
            f,
            dir,
            refs,
            rebuild,
            rebuilt,
            prune_missing,
            background,
            ..
        } = *self;
        // Both only read, so the sub-agents are listed while the tables are loaded. The load stays
        // on this thread: a pass that plans again then reuses the memory of its last plan.
        let sources = cv_core::source::read_scope();
        let (state, listed) = std::thread::scope(|scope| {
            let sources = &sources;
            let list = scope.spawn(cv_core::env::carry(move || sources.run(|| forest(refs))));
            let state = PlanState::load(dir, index, f);
            let listed = list.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (state, listed)
        });
        let state = state?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut jobs: Vec<Job> = Vec::new();
        let mut unchanged = 0;
        // Seal owned folded entries before taking pointers into them. Top-level metadata
        // and provenance stay borrowed until a real Job needs ownership.
        let (folded_candidates, unlisted) = listed;
        let mut unreadable: Vec<Unreadable> = Vec::new();
        let mut unreadable_seen: HashSet<(cv_core::Harness, PathBuf)> = HashSet::new();
        // A session whose agents could not be listed names itself: none of them is known to be gone.
        let whole: HashSet<&Path> = refs.iter().map(|r| r.path.as_path()).collect();
        let mut unlisted_forests: HashSet<String> = HashSet::new();
        for err in unlisted {
            if whole.contains(err.path.as_path()) {
                unlisted_forests.insert(err.id.clone());
            }
            // Retain any last-good indexed revision of an unreadable sub-agent rather
            // than mistaking it for a vanished file.
            seen.insert(cv_core::SessionRef::new(&err.id, err.harness, &err.path).session_selector());
            if unreadable_seen.insert((err.harness, err.path)) {
                unreadable.push(Unreadable {
                    id: err.id,
                    harness: err.harness.to_string(),
                    reason: cv_core::ir::truncate(&err.reason, 512),
                });
            }
        }
        let top_prov = cv_core::events::Provenance::default();
        let candidates = refs
            .iter()
            .map(|r| (r, &top_prov))
            .chain(folded_candidates.iter().map(|(r, prov)| (r, prov)))
            .collect();
        // Discovery spells a path from the environment; the index keeps the one it read.
        let aliases = Default::default();
        let candidates: Vec<_> = preferred_index_candidates(candidates)
            .into_iter()
            .map(|(r, prov)| (live::as_indexed(r, &state.metadata, &aliases), prov))
            .collect();
        let judged = state.judge(&candidates, |r| rebuild && !rebuilt.contains(&r.session_selector()));
        let mut left_alone = 0;
        for ((r, _), (fts_fresh, job, left)) in candidates.iter().zip(judged) {
            seen.insert(r.session_selector());
            unchanged += usize::from(fts_fresh);
            jobs.extend(job);
            left_alone += usize::from(left.is_some());
            unreadable.extend(left);
        }
        let mut missing = if prune_missing {
            state
                .existing
                .keys()
                .filter(|id| !seen.contains(*id))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        // An inventory that lacks a session because its whole store is gone (an unmounted
        // volume) does not authorize reaping it: only a store that is there can say so.
        let mut presence = cv_core::source::Presence::default();
        let mut absent: Vec<AbsentStore> = Vec::new();
        // A store of many sessions that was listed says itself which of them are gone.
        let listed: HashSet<&Path> = refs.iter().map(|r| r.path.as_path()).collect();
        missing.retain(|id| {
            let parent = state.metadata.get(id).and_then(|m| m.parent_id.as_ref());
            if parent.is_some_and(|parent| unlisted_forests.contains(parent)) {
                return false;
            }
            let Some(indexed) = state.metadata.get(id).map(|m| &m.session) else {
                return true;
            };
            if background && !listed.contains(indexed.path.as_path()) && indexed.path.exists() {
                return false;
            }
            let recorded_dev = state
                .dependencies
                .get(indexed)
                .and_then(|record| record.baseline.primary)
                .map(|file| file.dev);
            let Some(nearest) = presence.absent_store_with_dev(indexed, recorded_dev) else {
                return true;
            };
            seen.insert(id.clone());
            match absent.iter_mut().find(|kept| kept.harness == indexed.harness) {
                Some(kept) => kept.sessions += 1,
                None => absent.push(AbsentStore {
                    harness: indexed.harness,
                    sessions: 1,
                    nearest,
                }),
            }
            false
        });
        Ok(SweepPlan {
            unchanged,
            jobs,
            missing,
            absent,
            unreadable,
            left_alone,
        })
    }
}

/// The `(mtime_ns, size)` a doc is stamped with for `primary`; `(0, 0)`, never fresh, when absent.
fn sig(primary: Option<cv_core::source::FileId>) -> (i64, i64) {
    index_text::signature(primary).unwrap_or_default()
}

/// The search index's source record payload: the record sits on the meta doc of the documents it
/// certifies ([`Fields::record`]), so it carries nothing else. Documents read under another
/// `source::VERSION` keep answering, and are stale: neither skipped nor resumed.
#[derive(serde::Serialize, serde::Deserialize)]
struct InIndex;

impl cv_core::source::Payload for InIndex {
    const TAG: &'static str = "fts";
    const BY_ROWS: bool = true;
}

/// What planning compares each candidate with: the index's docs and the catalog's tables, read
/// once per plan.
struct PlanState {
    /// id → (mtime, size) for every live doc — the incremental skip-set.
    existing: HashMap<String, (i64, i64)>,
    metadata: HashMap<String, DiscoveryMetadata>,
    event_sync: cv_core::events::SyncTable,
    affordances: cv_core::catalog::AffordanceTable,
    dependencies: cv_core::source::Table<InIndex>,
    unread: Unread,
}

/// [`PlanState::job`] of one candidate, and why it is left alone if it is.
type Verdict = (bool, Option<Job>, Option<Unreadable>);

impl PlanState {
    fn load(dir: &Path, index: &Index, f: &Fields) -> Result<Self> {
        // The longest read, the event skip-table's, goes beside the other two: the index's
        // documents, then the affordance counts `has:<kind>` reads. Each query has a connection
        // of its own and each record is checked against its source by itself, so they need no
        // common snapshot.
        std::thread::scope(|scope| {
            let event_sync = scope.spawn(cv_core::env::carry(cv_core::events::SyncTable::load));
            let IndexedMetadata {
                sigs: existing,
                metadata,
                records: dependencies,
                ..
            } = read_indexed_metadata(index, f, true)
                .context("reading prior index metadata (use cv index --rebuild to replace corrupt metadata)")?;
            Ok(Self {
                existing,
                metadata,
                affordances: cv_core::catalog::AffordanceTable::load(),
                event_sync: event_sync
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                dependencies,
                unread: Unread::load(dir),
            })
        })
    }

    /// Every candidate's verdict, in their order, from as many workers as a sweep reads with.
    fn judge(
        &self,
        candidates: &[(Cow<'_, cv_core::SessionRef>, &cv_core::events::Provenance)],
        force: impl Fn(&cv_core::SessionRef) -> bool + Sync,
    ) -> Vec<Verdict> {
        let shares = worker_shares(candidates, available_workers());
        let judged = cv_core::of_every(shares, |share| {
            let (mut probe, mut left_alone) = (cv_core::source::Probe::default(), Vec::new());
            share
                .into_iter()
                .map(|at| {
                    let (r, prov) = &candidates[at];
                    let (fresh, job) = self.job(&mut probe, &mut left_alone, r, prov, force(r));
                    (at, (fresh, job, left_alone.pop()))
                })
                .collect::<Vec<_>>()
        });
        let mut judged: Vec<_> = judged.into_iter().flatten().collect();
        judged.sort_unstable_by_key(|(at, _)| *at);
        judged.into_iter().map(|(_, verdict)| verdict).collect()
    }

    /// Whether `r`'s docs are fresh, and the job reading it, unless it is unchanged on every
    /// axis or no adapter reads its harness. A session `unread` keeps from being planned is
    /// named in `left_alone`.
    fn job(
        &self,
        probe: &mut cv_core::source::Probe,
        left_alone: &mut Vec<Unreadable>,
        r: &cv_core::SessionRef,
        prov: &cv_core::events::Provenance,
        force: bool,
    ) -> (bool, Option<Job>) {
        let Self {
            existing,
            metadata,
            event_sync,
            affordances,
            dependencies,
            unread,
        } = self;
        let source = probe.snapshot_with_rows(r);
        let Freshness {
            mtime,
            size,
            fresh: fts_fresh,
            dependencies_fresh,
        } = Freshness::of(existing, metadata, dependencies, probe, r, prov, &source);
        let is_pack = cv_core::custody::is_pack_ref(r);
        let fts_fresh = fts_fresh && !force;
        let events = event_sync.needs_ingest(r, &source, prov, probe);
        // Unchanged on every axis → skip entirely (no re-parse beyond the metadata scan).
        // Folded subagents have no independent catalog affordance row; their FTS/event
        // freshness suffices, while top-level sessions also need certified counts.
        if fts_fresh
            && !events
            && (prov.parent_id.is_some() || is_pack || affordances.counts_with_probe(r, &source, probe).is_some())
        {
            return (fts_fresh, None);
        }
        if let Some(why) = unread.of(&r.session_selector(), (mtime, size)).filter(|_| !force) {
            left_alone.push(why.clone());
            return (fts_fresh, None);
        }
        let job = Job {
            backing: None,
            r: r.clone(),
            mtime,
            size,
            fts: !fts_fresh,
            events,
            existing: existing.contains_key(&r.session_selector()),
            grew: !force
                && existing
                    .get(&r.session_selector())
                    .is_some_and(|&(_, old_size)| old_size > 0 && size > old_size)
                && (!events || event_sync.can_resume(r, prov)),
            prov: prov.clone(),
            mark: None,
            mark_loaded: false,
            source,
            dependencies_fresh,
            decoded: None,
            appended: None,
        };
        eprintln!("DBG job {} agent={} size={} old={:?} grew={} deps={} events={} canres={} fts_fresh={}", r.id, prov.parent_id.is_some(), size, existing.get(&r.session_selector()), job.grew, dependencies_fresh, events, event_sync.can_resume(r, prov), fts_fresh);
        if let (false, Some(old)) = (dependencies_fresh, dependencies.get(r)) { eprintln!("DBG deps {} {}", r.id, old.baseline.why(&job.source, probe)); } else if !dependencies_fresh { eprintln!("DBG norecord {}", r.id); }
        if let Some(m) = metadata.get(&r.session_selector()) { let now = DiscoveryMetadata::new(r, prov); eprintln!("DBG meta {} {:?} prov={}", r.id, m.session.changed_fields(&now.session).collect::<Vec<_>>(), (&m.parent_id,&m.agent_id,&m.workflow)==(&now.parent_id,&now.agent_id,&now.workflow)); }
        (
            fts_fresh,
            (is_pack || cv_core::harness::for_harness(r.harness).is_some()).then_some(job),
        )
    }
}

/// Which of `workers` judges each candidate, in candidate order. The sessions of one shared store,
/// else a session and its sub-agents, go to one worker: its probe then looks at what they share
/// once and certifies a store once. Each group goes to the worker with the fewest so far.
fn worker_shares(
    candidates: &[(Cow<'_, cv_core::SessionRef>, &cv_core::events::Provenance)],
    workers: usize,
) -> Vec<Vec<usize>> {
    let mut probe = cv_core::source::Probe::default();
    let mut group_of: HashMap<(cv_core::Harness, Cow<'_, Path>), usize> = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (at, (r, prov)) in candidates.iter().enumerate() {
        let shared = probe.rows_store(r).map_or_else(
            || Cow::Borrowed(Path::new(prov.parent_id.as_ref().unwrap_or(&r.id))),
            Cow::Owned,
        );
        let group = *group_of.entry((r.harness, shared)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(at);
    }
    let mut shares = vec![Vec::new(); workers.clamp(1, groups.len().max(1))];
    for group in groups {
        if let Some(share) = shares.iter_mut().min_by_key(|share| share.len()) {
            share.extend(group);
        }
    }
    for share in &mut shares {
        share.sort_unstable();
    }
    shares
}

/// Whether a session's FTS docs are current, as both the sweep and a search's live read judge it.
struct Freshness {
    mtime: i64,
    size: i64,
    /// The docs' stamp is the current tuple, the captured source authority holds and discovery
    /// describes the session as the docs do.
    fresh: bool,
    /// The auxiliary inputs still match the tuple the docs were indexed at, so a grown primary
    /// may resume from its mark.
    dependencies_fresh: bool,
}

impl Freshness {
    fn of(
        existing: &HashMap<String, (i64, i64)>,
        metadata: &HashMap<String, DiscoveryMetadata>,
        dependencies: &cv_core::source::Table<InIndex>,
        probe: &mut cv_core::source::Probe,
        r: &cv_core::SessionRef,
        prov: &cv_core::events::Provenance,
        source: &cv_core::source::Baseline,
    ) -> Self {
        let (mtime, size) = sig(source.primary);
        // Auxiliary inputs are judged across primary growth, against the tuple the docs were
        // indexed at; the adapter's checkpoint then decides whether the growth resumes.
        let baseline = dependencies.get(r).map(|record| &record.baseline);
        let indexed = existing.get(&r.session_selector()).copied().unwrap_or((mtime, size));
        let dependencies_fresh =
            baseline.is_some_and(|old| sig(old.primary) == indexed && old.dependencies_fresh(source, probe));
        // A session of a shared SQLite store keeps its docs while its rows certify unchanged,
        // though the store (the docs' stamp) moved with a write to another session.
        let by_rows = dependencies.get(r).is_some_and(|record| record.baseline.rows.is_some());
        let fresh = mtime != 0
            && existing
                .get(&r.session_selector())
                .is_some_and(|&stamp| stamp == (mtime, size) || by_rows)
            && dependencies.admit(r, source, probe).is_some()
            && metadata.get(&r.session_selector()) == Some(&DiscoveryMetadata::new(r, prov));
        Freshness {
            mtime,
            size,
            fresh,
            dependencies_fresh,
        }
    }
}

/// The docs replaced by a resumed pass: its meta doc and body docs from message `n` on.
fn resumed_docs(f: &Fields, id: &str, n: usize) -> tantivy::query::BooleanQuery {
    use std::ops::Bound;
    use tantivy::query::{BooleanQuery, Occur, Query, RangeQuery, TermQuery};
    use tantivy::schema::IndexRecordOption;
    let id_q: Box<dyn Query> = Box::new(TermQuery::new(
        Term::from_field_text(f.id, id),
        IndexRecordOption::Basic,
    ));
    let later: Box<dyn Query> = Box::new(RangeQuery::new(
        Bound::Included(Term::from_field_i64(f.first_msg, n as i64)),
        Bound::Unbounded,
    ));
    let which: Box<dyn Query> = Box::new(BooleanQuery::new(vec![
        (Occur::Should, Box::new(kind_query(f, KIND_META)) as Box<dyn Query>),
        (Occur::Should, later),
    ]));
    BooleanQuery::new(vec![(Occur::Must, id_q), (Occur::Must, which)])
}

/// Read one job and send what it found; `false` when the writer hung up.
fn run_job(
    mut job: Job,
    f: &Fields,
    tx: &std::sync::mpsc::SyncSender<Out>,
    marks: &std::cell::OnceCell<cv_core::resume::Reader>,
) -> bool {
    let backing = match job.backing.take() {
        Some(b) => Ok(Some(b as Box<dyn cv_core::Adapter>)),
        None => cv_core::custody::backing_for(&job.r),
    };
    let adapter = match backing {
        Ok(Some(backing)) => backing,
        Ok(None) => match cv_core::harness::for_harness(job.r.harness) {
            Some(a) => a,
            None => return true,
        },
        Err(err) => {
            let failure_source = job.source.clone();
            let transient = !job.r.path.exists() || !cv_core::source::unchanged(&job.r, &failure_source);
            return tx.send(Out::Failed { job, err, transient }).is_ok();
        }
    };
    // Bytes discovery decoded stay alive for this pass only.
    let out = match job.decoded.take() {
        Some(decoded) => decoded.run(|| job_out(job, f, marks, adapter.as_ref())),
        None => job_out(job, f, marks, adapter.as_ref()),
    };
    tx.send(out).is_ok()
}

/// Stage one validated source revision before the writer replaces its previous documents.
fn job_out(
    mut job: Job,
    f: &Fields,
    marks: &std::cell::OnceCell<cv_core::resume::Reader>,
    adapter: &dyn cv_core::Adapter,
) -> Out {
    let version = cv_core::resume::version(adapter, RESUME_TAG);
    // `Feed::push` resolves `job.mark` on the feeder's single connection; workers only open a
    // catalog reader if a grown session actually demands its stored checkpoint state.
    if !job.mark_loaded {
        job.mark = marks.get_or_init(cv_core::resume::Reader::default).head(&job.r);
        job.mark_loaded = true;
    }
    let from = if job.grew && job.dependencies_fresh && job.mark.is_some() {
        resumable_from(&job, &version, marks.get_or_init(cv_core::resume::Reader::default))
    } else {
        None
    };
    eprintln!("DBG from {} mark={} resumes={}", job.r.id, job.mark.is_some(), from.is_some());
    // A resume the adapter declines touched nothing: read the session whole instead.
    let resumed = match &from {
        Some(cp) => contained(|| job_pass(&job, f, adapter, Some(cp))).transpose(),
        None => None,
    };
    let whole = |job: &Job| {
        contained(|| job_pass(job, f, adapter, None)).and_then(|p| p.context("a whole pass never declines"))
    };
    let mut failure_source = job.source.clone();
    let mut result = resumed.unwrap_or_else(|| whole(&job));
    // A source that changed under the pass (a writer, a rewrite) is retried once, whole; the
    // failed staging is discarded before retrying. A failure on unchanged sources is
    // the session's own and is reported.
    if result.is_err() && !cv_core::source::unchanged(&job.r, &job.source) {
        job.existing |= job.fts;
        failure_source = cv_core::source::Probe::default().snapshot(&job.r);
        result = whole(&job);
    }
    match result {
        Ok(p) => {
            #[cfg(test)]
            let mut p = p;
            #[cfg(test)]
            if let Some((path, after)) = REPLAY_FAILURE.lock().unwrap().as_ref() {
                if *path == job.r.path {
                    if let Some((_, batch)) = &mut p.documents {
                        batch.fail_replay_after = Some(*after);
                    }
                }
            }
            #[cfg(test)]
            for (source, hook) in AFTER_PASS.lock().unwrap().iter_mut() {
                if *source == adapter.resume_source(&job.r) {
                    hook(source);
                }
            }
            let mark = p.last.and_then(|cp| {
                Some((
                    cv_core::resume::MarkHead::of_file(p.source.as_ref()?, &cp, &version)?,
                    cp,
                ))
            });
            job.appended = mark.as_ref().and(p.appended);
            Out::Done {
                documents: p.documents,
                job: Box::new(job),
                events: p.events,
                counted: p.counted,
                mark,
                resumed: p.resumed,
                #[cfg(test)]
                callbacks: p.callbacks,
            }
        }
        Err(err) => {
            let transient = !job.r.path.exists() || !cv_core::source::unchanged(&job.r, &failure_source);
            Out::Failed { job, err, transient }
        }
    }
}

/// Minimum checkpoint spacing: 4 MiB in production (2 KiB in tests). Checkpoints also require
/// a chunk flush or the nominal maximum gap below. The shared amortized scheduler raises this
/// minimum for states larger than a chunk, preserving exact replay history while reducing
/// repeated snapshots; those large states can require a larger append reread suffix.
const CHECKPOINT_EVERY: u64 = CHUNK_BYTES as u64;

/// Nominal maximum checkpoint gap: 32 MiB in production (16 KiB in tests). Adapter boundaries
/// and the shared snapshot-size spacing can delay this request further.
const CHECKPOINT_AT_MOST: u64 = 8 * CHUNK_BYTES as u64;

/// The consumer a mark's `fts` layer belongs to. Its version is the mark's
/// ([`cv_core::resume::version`], [`cv_core::source::VERSION`]): a change to [`FtsState`], the doc
/// layout or [`CHECKPOINT_EVERY`] bumps that.
const RESUME_TAG: &str = "fts";

/// The checkpoint `job` can resume from: the source grew, its sampled mark still matches, and
/// its state covers every consumer this pass feeds. Growth is interpreted under the adapter's
/// immutable-prefix append contract; the mark's samples do not prove the whole prefix unchanged.
fn resumable_from(job: &Job, version: &str, marks: &cv_core::resume::Reader) -> Option<cv_core::stream::Checkpoint> {
    if !job.grew || !job.dependencies_fresh {
        return None;
    }
    let head = job.mark.as_ref()?;
    eprintln!("DBG res {} offset={} of {} state={} version={}", job.r.id, head.offset(), job.size, marks.state(&job.r, head).is_some(), head.version == version);
    let cp = marks.state(&job.r, head)?;
    eprintln!("DBG res2 {} admit={} msgs={:?} body={:?} ev={}", job.r.id, head.admit(&cv_core::source::primary_path(&job.r), version, &cp).is_some(), cp.messages(), cp.get::<FtsState>(FTS_LAYER).map(|s| s.discovery_metadata.same_body(&DiscoveryMetadata::new(&job.r, &job.prov))), cv_core::events::EventSink::resume(&cp).is_some());
    head.admit(&cv_core::source::primary_path(&job.r), version, &cp)?;
    cp.messages()?;
    if job.fts {
        let state: FtsState = cp.get(FTS_LAYER)?;
        if !job.existing
            || !state
                .discovery_metadata
                .same_body(&DiscoveryMetadata::new(&job.r, &job.prov))
        {
            return None;
        }
    }
    if job.events && cv_core::events::EventSink::resume(&cp).is_none() {
        return None;
    }
    Some(cp)
}

/// What one pass over a job's session found.
struct JobPass {
    documents: Option<(Delete, DocumentBatch)>,
    #[cfg(test)]
    callbacks: usize,
    resumed: bool,
    counted: Option<cv_core::stream::Counted>,
    events: Option<(usize, cv_core::events::EventSpool)>,
    last: Option<cv_core::stream::Checkpoint>,
    /// The resume source, opened before the pass: its mark describes this file, not whatever the
    /// path names once the pass is over.
    source: Option<std::fs::File>,
    /// That file's prefix at the length the job's baseline captured, sampled before the pass.
    appended: Option<cv_core::source::Prefix>,
}

/// Tests: runs between a pass over this resume source and the mark taken for it (keyed by the
/// source, so a parallel test's sweep never runs it).
#[cfg(test)]
type AfterPass = Box<dyn FnMut(&std::path::Path) + Send>;
#[cfg(test)]
static AFTER_PASS: std::sync::Mutex<Vec<(PathBuf, AfterPass)>> = std::sync::Mutex::new(Vec::new());

/// Fail a staged reader after a prefix was admitted, before publication can commit.
#[cfg(test)]
static REPLAY_FAILURE: std::sync::Mutex<Option<(PathBuf, usize)>> = std::sync::Mutex::new(None);

/// Tests: runs before each pass over this resume source; an error it returns is that pass's.
#[cfg(test)]
type BeforePass = Box<dyn FnMut(&std::path::Path) -> Result<()> + Send>;
/// The transcript whose reads panic, and how often one did.
#[cfg(test)]
static PANICS_ON: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
#[cfg(test)]
static PANICS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static BEFORE_PASS: std::sync::Mutex<Option<(PathBuf, BeforePass)>> = std::sync::Mutex::new(None);

/// Count actual adapter callbacks, not the cumulative counts restored from a checkpoint.
#[cfg(test)]
struct CallbackCounter<'a> {
    inner: &'a mut dyn cv_core::MessageSink,
    callbacks: usize,
}
#[cfg(test)]
impl cv_core::MessageSink for CallbackCounter<'_> {
    fn tier(&self) -> cv_core::Tier {
        self.inner.tier()
    }
    fn message(&mut self, message: cv_core::Message) -> cv_core::Flow {
        self.callbacks += 1;
        self.inner.message(message)
    }
    fn take_error(&mut self) -> Option<anyhow::Error> {
        self.inner.take_error()
    }
    fn meta(&mut self, session: &cv_core::Session) {
        self.inner.meta(session);
    }
    fn dependency(&mut self, path: &Path) {
        self.inner.dependency(path);
    }
    fn append_only_dependency(&mut self, path: &Path) {
        self.inner.append_only_dependency(path);
    }
    fn wants_checkpoint(&mut self, offset: u64) -> bool {
        self.inner.wants_checkpoint(offset)
    }
    fn wants_final_checkpoint(&mut self, offset: u64) -> bool {
        self.inner.wants_final_checkpoint(offset)
    }
    fn checkpoint(&mut self, checkpoint: &mut cv_core::stream::Checkpoint) {
        self.inner.checkpoint(checkpoint);
    }
}

/// One pass over `job`'s session — from `from` when given — feeding what the job needs: FTS docs
/// into bounded staging, events, counts. `Ok(None)`: the adapter declined to resume.
fn job_pass(
    job: &Job,
    f: &Fields,
    adapter: &dyn cv_core::Adapter,
    from: Option<&cv_core::stream::Checkpoint>,
) -> Result<Option<JobPass>> {
    let first = from.and_then(|cp| cp.messages()).unwrap_or(0);
    #[cfg(test)]
    if PANICS_ON.lock().unwrap().as_ref() == Some(&job.r.path) {
        PANICS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        panic!("zqfault\nin the reader");
    }
    #[cfg(test)]
    if let Some((source, hook)) = BEFORE_PASS.lock().unwrap().as_mut() {
        if *source == adapter.resume_source(&job.r) {
            hook(source)?;
        }
    }
    let source = std::fs::File::open(adapter.resume_source(&job.r))
        .inspect_err(|error| {
            if error.kind() != std::io::ErrorKind::NotFound {
                cv_core::env::warn_once("index source handle", format_args!("{}: {error}", job.r.path.display()));
            }
        })
        .ok();
    let appended = source
        .as_ref()
        .zip(job.source.primary)
        .and_then(|(file, captured)| cv_core::source::Prefix::of(file, captured.len));
    let mut events = match from {
        None => cv_core::events::SpoolingSink::new(job.r.cwd.clone()),
        Some(cp) => cv_core::events::SpoolingSink::resume(cp).context("checkpoint without events")?,
    }
    .with_source(job.r.path.clone());
    if !job.events {
        events = events.without_events();
    }
    #[cfg(test)]
    let mut measured = CallbackCounter {
        inner: &mut events,
        callbacks: 0,
    };
    #[cfg(test)]
    let event_sink: &mut dyn cv_core::MessageSink = &mut measured;
    #[cfg(not(test))]
    let event_sink: &mut dyn cv_core::MessageSink = &mut events;
    let mut documents = None;
    let done = if job.fts {
        let delete = match (from, job.existing) {
            (Some(cp), _) => Delete::From(resumes_docs_at(cp).unwrap_or(first)),
            (None, true) => Delete::All,
            (None, false) => Delete::Nothing,
        };
        let certify = |reads: &cv_core::source::ReadSet, marked: bool| {
            let baseline = index_text::completed(&job.source, &job.r, reads, appended.filter(|_| marked));
            certificate(&job.r, &baseline)
        };
        let mut batch = DocumentBatch::default();
        let mut send = |doc: TantivyDocument| batch.push(doc);
        let result = index_session(
            &mut send,
            f,
            adapter,
            &job.r,
            job.mtime,
            job.size,
            Some(event_sink),
            job.prov.clone(),
            from,
            Some(&certify),
        )?
        .map(|(_, done)| done);
        if result.is_some() {
            documents = Some((delete, batch));
        }
        result
    } else {
        let opts = cv_core::Demand::LEAN.with_spans();
        resumed(cv_core::stream::stream_counted(
            adapter,
            &job.r,
            &opts,
            event_sink,
            amortized(from),
        ))?
    };
    let Some(done) = done else { return Ok(None) };
    #[cfg(test)]
    let callbacks = measured.callbacks;
    let events = if job.events {
        Some((first, events.into_spool()?))
    } else {
        None
    };
    Ok(Some(JobPass {
        documents,
        #[cfg(test)]
        callbacks,
        resumed: from.is_some(),
        counted: done.counted,
        events,
        last: done.last,
        source,
        appended,
    }))
}

/// The meta doc's record ([`Fields::record`]) of a pass that read `r` at `baseline`.
fn certificate(r: &cv_core::SessionRef, baseline: &cv_core::source::Baseline) -> Option<String> {
    let record = cv_core::source::certify(r, baseline, &InIndex, &mut cv_core::source::Probe::default())?;
    String::from_utf8(record).ok()
}

/// What certifies a finished pass, given the auxiliary paths it read and whether it left a mark.
type Certify<'a> = dyn Fn(&cv_core::source::ReadSet, bool) -> Option<String> + 'a;

/// An amortized resumable pass from `from` (see [`cv_core::stream::Pass`]).
fn amortized(from: Option<&cv_core::stream::Checkpoint>) -> cv_core::stream::Pass<'_> {
    cv_core::stream::Pass {
        from,
        every: Some(CHECKPOINT_EVERY),
        amortized: true,
        ..Default::default()
    }
}

/// `Ok(None)` when the adapter declined to resume (it touched nothing).
fn resumed(read: Result<cv_core::stream::Streamed>) -> Result<Option<cv_core::stream::Streamed>> {
    match read {
        Ok(done) => Ok(Some(done)),
        Err(error) if error.is::<cv_core::stream::Declined>() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Where a session's chunk docs go: the sweep's writer thread, or (tests) straight into a writer.
type DocOut<'a> = dyn FnMut(TantivyDocument) -> Result<()> + 'a;

/// Stream one session into bounded tantivy docs through [`ChunkSink`] — teeing the same pass into
/// `events` when given, so the transcript is read once for both consumers — from `from` when
/// given (`events` restored from it too). `lazy()` keeps large content as spans: the chunk sink
/// chunk-resolves them and the event sink never reads them at all. Returns the docs written and
/// what the pass found; `Ok(None)` when the adapter declined to resume (no doc was written).
/// Without `certify` the docs carry no record: a private index is read once and dropped.
#[allow(clippy::too_many_arguments)]
fn index_session(
    out: &mut DocOut<'_>,
    f: &Fields,
    adapter: &dyn cv_core::Adapter,
    r: &cv_core::SessionRef,
    mtime: i64,
    size: i64,
    events: Option<&mut dyn cv_core::MessageSink>,
    prov: cv_core::events::Provenance,
    from: Option<&cv_core::stream::Checkpoint>,
    certify: Option<&Certify<'_>>,
) -> Result<Option<(usize, cv_core::stream::Streamed)>> {
    let opts = cv_core::Demand::LEAN.with_spans();
    let mut sink = match from {
        Some(cp) => ChunkSink::resume(out, f, r, mtime, size, prov, cp).context("checkpoint without fts state")?,
        None => ChunkSink::new(out, f, r, mtime, size, prov),
    };
    sink.copied_before = adapter.copied_before(r, &mut sink);
    let done = match events {
        Some(es) => {
            let mut tee = cv_core::TeeSink::new(&mut sink, es);
            resumed(cv_core::stream::stream_counted(
                adapter,
                r,
                &opts,
                &mut tee,
                amortized(from),
            ))?
        }
        None => resumed(cv_core::stream::stream_counted(
            adapter,
            r,
            &opts,
            &mut sink,
            amortized(from),
        ))?,
    };
    let Some(done) = done else { return Ok(None) };
    // The pass's session carries the git facts the records named, metadata callback or not.
    sink.note_git(done.session.git.as_ref());
    let record = certify.and_then(|certify| certify(&sink.dependencies, done.last.is_some()));
    sink.finish(record)?;
    Ok(Some((sink.docs, done)))
}

/// Test helper using the same completed-pass staging contract as the sweep. A parse failure
/// leaves previous documents untouched; a writer failure rolls back uncommitted operations.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn index_session_clean(
    writer: &mut Writer,
    f: &Fields,
    adapter: &dyn cv_core::Adapter,
    r: &cv_core::SessionRef,
    mtime: i64,
    size: i64,
    events: Option<&mut dyn cv_core::MessageSink>,
    prov: cv_core::events::Provenance,
) -> Result<usize> {
    let source = cv_core::source::Probe::default().snapshot(r);
    let mut documents = DocumentBatch::default();
    let result = {
        let mut add = |doc: TantivyDocument| -> Result<()> { documents.push(doc) };
        let certify = |reads: &cv_core::source::ReadSet, _| certificate(r, &source.with_reads(reads));
        index_session(&mut add, f, adapter, r, mtime, size, events, prov, None, Some(&certify))
            .and_then(|done| done.context("a whole pass never declines"))
    };
    match result {
        Ok((docs, done)) => {
            if let Err(error) = documents.replay(|doc| writer.add_document(doc).map(|_| ())) {
                writer.rollback()?;
                return Err(error);
            }
            if let Some(c) = done.counted {
                c.record_with_source(r, &source);
            }
            Ok(docs)
        }
        Err(e) => Err(e),
    }
}

/// The sub-agents of `refs`, each with what made it, and those whose place is known but not their
/// content. An agent's identity and workflow are all this asks: the `Sessions` demand answers from
/// the stat-keyed scan cache instead of parsing every transcript.
pub(crate) fn forest(
    refs: &[cv_core::SessionRef],
) -> (
    Vec<(cv_core::SessionRef, cv_core::events::Provenance)>,
    Vec<cv_core::UnreadableAgent>,
) {
    let (mut agents, mut unreadable) = (Vec::new(), Vec::new());
    for r in refs {
        let listed = contained(|| Ok(cv_core::subagent_tree_lossy_of(r, cv_core::SubagentDemand::Sessions)));
        let (found, errors) = listed.unwrap_or_else(|error| {
            let unlisted = cv_core::UnreadableAgent {
                id: r.id.clone(),
                harness: r.harness,
                path: r.path.clone(),
                reason: format!("{error:#}"),
            };
            (Vec::new(), vec![unlisted])
        });
        agents.extend(found.into_iter().map(|agent| {
            let prov = cv_core::events::Provenance {
                parent_id: Some(r.id.clone()),
                agent_id: Some(agent.agent_id().to_string()),
                workflow: agent.workflow.clone(),
            };
            (agent.session, prov)
        }));
        unreadable.extend(errors);
    }
    (agents, unreadable)
}

/// The two kinds of doc a session is indexed as (the `kind` field).
const KIND_META: &str = "meta";
const KIND_BODY: &str = "body";

/// Where each message of one body doc begins, in the tokens its text is indexed as: the messages'
/// `(first token, index)` in order. The text itself is not stored, but the index keeps the position
/// of every token, and a match's position between two of these names its message.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct Marks {
    at: Vec<(u32, u32)>,
    /// Tokens so far, and whether the text ends inside one.
    tokens: u32,
    inside: bool,
}

impl Marks {
    /// `text` of message `msg` was appended. Tokens are alphanumeric runs, as `SimpleTokenizer`
    /// splits them; one dropped for its length keeps its position.
    fn push(&mut self, msg: usize, text: &str) {
        let msg = u32::try_from(msg).unwrap_or(u32::MAX);
        if self.at.last().is_none_or(|&(_, last)| last != msg) {
            self.at.push((self.tokens, msg));
        }
        for c in text.chars() {
            let inside = c.is_alphanumeric();
            self.tokens += u32::from(inside && !self.inside);
            self.inside = inside;
        }
    }

    /// Stored as the steps from each to the next.
    fn encode(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let (mut token, mut msg) = (0, 0);
        for &(t, m) in &self.at {
            let _ = write!(out, "{},{};", t - token, m - msg);
            (token, msg) = (t, m);
        }
        out
    }
}

/// Streams one session's messages into bounded-size body docs (all sharing the session id), so a
/// large session never materializes its whole body in the index, then writes the session's meta
/// doc.
struct ChunkSink<'w> {
    out: &'w mut DocOut<'w>,
    f: &'w Fields,
    id: String,
    harness: String,
    cwd: Option<String>,
    path: String,
    primary_path: PathBuf,
    created_at: Option<i64>,
    updated_at: Option<i64>,
    mtime: i64,
    size: i64,
    disc_title: Option<String>,
    meta_title: Option<String>,
    meta_received: bool,
    /// The first [`cv_core::Message::prompt_title`]: the title when the session has none of its own.
    first_prompt: Option<String>,
    /// Sub-agent attribution stamped on every doc of a folded-in forest transcript; empty
    /// (all-`None`) for a top-level session, leaving its docs unchanged.
    prov: cv_core::events::Provenance,
    resolver: cv_core::Resolver,
    dependencies: cv_core::source::ReadSet,
    discovery_metadata: DiscoveryMetadata,
    buf: String,
    /// Messages seen so far: the index of the message being appended.
    msgs: usize,
    /// The index of the message that put the first byte into `buf`.
    buf_first: usize,
    /// `buf` holds context (the `context` field) rather than the exchange (`body`); the other
    /// bucket waits in `other`/`other_first`, so each stays one contiguous run of its own text.
    in_context: bool,
    other: String,
    other_first: usize,
    /// [`facets_of`] the exchange messages in `buf` (or, swapped, `other`): written with it.
    facets: String,
    other_facets: String,
    /// Where the messages in `buf` (or, swapped, `other`) begin.
    marks: Marks,
    other_marks: Marks,
    /// The session's own git facets ([`git_facets_of`]): its branch and short commit, on the meta doc.
    git_facets: String,
    /// Ids of `git commit` calls whose results have not arrived ([`ChunkSink::git_facets_in`]).
    commit_calls: Vec<String>,
    /// Turns stamped before this were copied from another session ([`cv_core::Adapter::copied_before`]),
    /// which indexes them: they count as messages and add no text.
    copied_before: Option<chrono::DateTime<chrono::Utc>>,
    /// A chunk was flushed since the last checkpoint: take the next one offered.
    boundary_due: bool,
    /// The checkpoint about to be taken is the read's end mark: keep the docs open in it.
    keep_open: bool,
    /// Where the last checkpoint was taken (the file offset).
    last_checkpoint: u64,
    /// Whitespace-collapsed head of the body, capped at [`PREVIEW_CHARS`]; stored on the meta doc.
    preview: String,
    docs: usize,
    err: Option<anyhow::Error>,
    failed: bool,
}

/// The [`cv_core::stream::Checkpoint`] layer a [`ChunkSink`] keeps its state under.
const FTS_LAYER: &str = "fts";

/// What a [`ChunkSink`] holds at a checkpoint. At a chunk boundary its buffers are empty (the
/// docs so far are in the index); at the end of a read they hold the open docs ([`Open`]).
#[derive(serde::Serialize, serde::Deserialize)]
struct FtsState {
    discovery_metadata: DiscoveryMetadata,
    dependencies: cv_core::source::ReadSet,
    msgs: usize,
    cwd: Option<String>,
    meta_title: Option<String>,
    meta_received: bool,
    first_prompt: Option<String>,
    preview: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    git_facets: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    commit_calls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open: Option<Open>,
}

/// The docs still open at a read's end mark ([`cv_core::MessageSink::wants_final_checkpoint`]):
/// the text of the exchange and context buffers since the last chunk boundary. A pass resumed
/// there continues them, and replaces the partial docs the marked pass flushed at its end, so
/// the docs are those a whole pass makes. Bounded by two chunks per buffer.
#[derive(serde::Serialize, serde::Deserialize)]
struct Open {
    /// The last chunk-boundary checkpoint's offset, the schedule a whole pass keeps.
    last_checkpoint: u64,
    /// A chunk was flushed since then: the next spaced checkpoint flushes the rest.
    boundary_due: bool,
    buf: String,
    buf_first: usize,
    in_context: bool,
    other: String,
    other_first: usize,
    #[serde(default)]
    facets: String,
    #[serde(default)]
    other_facets: String,
    #[serde(default)]
    marks: Marks,
    #[serde(default)]
    other_marks: Marks,
}

/// The first message whose docs a pass resumed at `cp` replaces: the checkpoint's own, or the
/// first of the docs it left open.
fn resumes_docs_at(cp: &cv_core::stream::Checkpoint) -> Option<usize> {
    let at = cp.messages()?;
    let open = cp.get::<FtsState>(FTS_LAYER).and_then(|state| state.open);
    Some(open.map_or(at, |open| {
        [(&open.buf, open.buf_first), (&open.other, open.other_first)]
            .into_iter()
            .filter(|(text, _)| !text.is_empty())
            .map(|(_, first)| first)
            .fold(at, usize::min)
    }))
}

impl<'w> ChunkSink<'w> {
    fn new(
        out: &'w mut DocOut<'w>,
        f: &'w Fields,
        r: &cv_core::SessionRef,
        mtime: i64,
        size: i64,
        prov: cv_core::events::Provenance,
    ) -> Self {
        ChunkSink {
            out,
            f,
            discovery_metadata: DiscoveryMetadata::new(r, &prov),
            id: r.session_selector(),
            harness: r.harness.as_str().to_string(),
            cwd: r.cwd.as_ref().map(|p| p.display().to_string()),
            path: r.path.display().to_string(),
            primary_path: cv_core::source::primary_path(r),
            created_at: r.created_at.map(|t| t.timestamp()),
            updated_at: r.updated_at.map(|t| t.timestamp()),
            mtime,
            size,
            disc_title: r.title.clone(),
            meta_title: None,
            meta_received: false,
            first_prompt: None,
            prov,
            resolver: cv_core::Resolver::new(Some(r.path.clone())),
            dependencies: Default::default(),
            buf: String::new(),
            msgs: 0,
            buf_first: 0,
            in_context: false,
            other: String::new(),
            other_first: 0,
            facets: String::new(),
            other_facets: String::new(),
            marks: Marks::default(),
            other_marks: Marks::default(),
            git_facets: String::new(),
            commit_calls: Vec::new(),
            copied_before: None,
            boundary_due: false,
            keep_open: false,
            last_checkpoint: 0,
            preview: String::new(),
            docs: 0,
            err: None,
            failed: false,
        }
    }

    /// The sink a checkpoint kept, for a pass resumed there (the signature, dates and title from
    /// discovery are this pass's, as a whole pass would have them). `None` when the checkpoint was
    /// taken without one.
    fn resume(
        out: &'w mut DocOut<'w>,
        f: &'w Fields,
        r: &cv_core::SessionRef,
        mtime: i64,
        size: i64,
        prov: cv_core::events::Provenance,
        cp: &cv_core::stream::Checkpoint,
    ) -> Option<Self> {
        let st: FtsState = cp.get(FTS_LAYER)?;
        if !st.discovery_metadata.same_body(&DiscoveryMetadata::new(r, &prov)) {
            return None;
        }
        let mut sink = ChunkSink::new(out, f, r, mtime, size, prov);
        sink.dependencies = st.dependencies;
        sink.msgs = st.msgs;
        sink.cwd = st.cwd;
        sink.meta_title = st.meta_title;
        sink.meta_received = st.meta_received;
        sink.first_prompt = st.first_prompt;
        sink.preview = st.preview;
        sink.git_facets = st.git_facets;
        sink.commit_calls = st.commit_calls;
        sink.last_checkpoint = cp.offset;
        if let Some(open) = st.open {
            sink.last_checkpoint = open.last_checkpoint;
            sink.boundary_due = open.boundary_due;
            sink.buf = open.buf;
            sink.buf_first = open.buf_first;
            sink.in_context = open.in_context;
            sink.other = open.other;
            sink.other_first = open.other_first;
            sink.facets = open.facets;
            sink.other_facets = open.other_facets;
            sink.marks = open.marks;
            sink.other_marks = open.other_marks;
        }
        Some(sink)
    }

    /// Session label for display: the parsed title when the adapter delivered metadata (authoritative,
    /// e.g. codex's None → first-prompt fallback), else the discovery-time title (claude's ai-title).
    fn title(&self) -> String {
        let primary = if self.meta_received {
            self.meta_title.as_deref()
        } else {
            self.disc_title.as_deref()
        };
        cv_core::label_from(primary, self.first_prompt.as_deref())
    }

    /// The fields every doc of the session carries.
    fn doc(&self, kind: &str) -> TantivyDocument {
        let mut doc = TantivyDocument::default();
        doc.add_text(self.f.id, &self.id);
        doc.add_text(self.f.kind, kind);
        doc.add_text(self.f.native_id, crate::native_id(&self.id));
        doc.add_text(self.f.harness, &self.harness);
        if let Some(cwd) = &self.cwd {
            doc.add_text(self.f.cwd, cwd);
        }
        doc.add_text(self.f.title, self.title());
        doc.add_text(self.f.path, &self.path);
        if let Some(t) = self.created_at {
            doc.add_i64(self.f.created_at, t);
        }
        if kind == KIND_META {
            // This type contains only infallibly serializable scalars.
            doc.add_text(
                self.f.discovery_metadata,
                serde_json::to_string(&self.discovery_metadata).unwrap(),
            );
        }
        // `updated_at` moves with every append; only the meta doc, rewritten by every pass, has it.
        if let (Some(t), KIND_META) = (self.updated_at, kind) {
            doc.add_i64(self.f.updated_at, t);
        }
        // Provenance rides every doc of a folded-in sub-agent; top-level docs add nothing here.
        if let Some(p) = &self.prov.parent_id {
            doc.add_text(self.f.parent_id, p);
        }
        if let Some(a) = &self.prov.agent_id {
            doc.add_text(self.f.agent_id, a);
        }
        if let Some(w) = &self.prov.workflow {
            doc.add_text(self.f.workflow, w);
        }
        doc
    }

    fn emit(&mut self, doc: TantivyDocument) {
        if let Err(e) = (self.out)(doc) {
            self.err = Some(e);
        }
        self.docs += 1;
    }

    /// Flush the current buffer as one body doc (nothing when it is empty).
    fn flush(&mut self) {
        if self.failed || self.err.is_some() || self.buf.is_empty() {
            return;
        }
        let mut doc = self.doc(KIND_BODY);
        doc.add_text(if self.in_context { self.f.context } else { self.f.body }, &self.buf);
        if !self.in_context && !self.facets.is_empty() {
            doc.add_text(self.f.facets, &self.facets);
        }
        doc.add_i64(self.f.first_msg, self.buf_first as i64);
        doc.add_text(self.f.marks, std::mem::take(&mut self.marks).encode());
        self.emit(doc);
        self.buf.clear();
        self.facets.clear();
    }

    /// Make `buf` the exchange's or the context's buffer.
    fn switch_to(&mut self, context: bool) {
        if self.in_context != context {
            std::mem::swap(&mut self.buf, &mut self.other);
            std::mem::swap(&mut self.buf_first, &mut self.other_first);
            std::mem::swap(&mut self.facets, &mut self.other_facets);
            std::mem::swap(&mut self.marks, &mut self.other_marks);
            self.in_context = context;
        }
    }

    /// Flush both buffers: every doc then lies before the point this is called at.
    fn flush_both(&mut self) {
        self.flush();
        let context = self.in_context;
        self.switch_to(!context);
        self.flush();
        self.switch_to(context);
    }

    /// Flush the trailing buffer, then write the meta doc — the session's freshness signature,
    /// current label and preview, one per session — propagating any deferred error.
    fn finish(&mut self, record: Option<String>) -> Result<()> {
        self.flush_both();
        if !self.failed && self.err.is_none() {
            let mut doc = self.doc(KIND_META);
            if !self.preview.is_empty() {
                doc.add_text(self.f.preview, &self.preview);
            }
            if !self.git_facets.is_empty() {
                doc.add_text(self.f.facets, &self.git_facets);
            }
            doc.add_i64(self.f.mtime, self.mtime);
            // `size` is the primary incremental freshness key for append-only transcript logs.
            doc.add_i64(self.f.size, self.size);
            if let Some(record) = record {
                doc.add_text(self.f.record, record);
            }
            self.emit(doc);
        }
        if let Some(e) = self.err.take() {
            self.failed = true;
            return Err(e);
        }
        anyhow::ensure!(!self.failed, "search sink has already failed");
        Ok(())
    }
}

impl<'w> ChunkSink<'w> {
    /// Append at UTF-8 boundaries, flushing before an inline field can exceed two chunks.
    fn push_chunk(&mut self, s: &str) {
        if !self.in_context {
            self.extend_preview(s);
        }
        self.push_body(s);
    }

    fn push_body(&mut self, mut s: &str) {
        let cap = 2 * CHUNK_BYTES;
        while !s.is_empty() && !self.failed && self.err.is_none() {
            if self.buf.is_empty() {
                self.buf_first = self.msgs;
            }
            let take = floor_char(s, (cap - self.buf.len()).min(s.len()));
            if take == 0 {
                self.flush_chunk();
                continue;
            }
            // String's geometric growth must not create an allocation beyond the document cap.
            if self.buf.capacity().saturating_mul(2) > cap {
                self.buf.reserve_exact(take);
            }
            self.buf.push_str(&s[..take]);
            self.marks.push(self.msgs, &s[..take]);
            s = &s[take..];
            if self.buf.len() == cap || !s.is_empty() {
                self.flush_chunk();
            }
        }
    }

    /// A chunk's worth is in: flush it, and take the next checkpoint offered (which flushes what
    /// came after it in the same record), so checkpoints add no doc boundaries of their own beyond
    /// that remainder.
    fn flush_chunk(&mut self) {
        self.flush();
        self.boundary_due = true;
    }

    /// Grow the stored preview from the head of the body: words joined by single spaces (newlines
    /// and runs of whitespace collapse away), truncated at [`index_text::PREVIEW_CHARS`]. No-op once full, so
    /// the cost is bounded no matter how large the session is.
    fn extend_preview(&mut self, s: &str) {
        Preview::new(&self.preview).push(&mut self.preview, s);
    }

    fn append_blocks(&mut self, resolver: &cv_core::Resolver, blocks: &[cv_core::Block]) {
        if let Err(error) = index_text::blocks(self, blocks, resolver) {
            if !self.failed && self.err.is_none() {
                self.err = Some(error);
            }
        }
    }

    #[cfg(test)]
    fn append_block(&mut self, resolver: &cv_core::Resolver, block: &cv_core::Block) {
        self.append_blocks(resolver, std::slice::from_ref(block));
    }
}

impl index_text::IndexText for ChunkSink<'_> {
    const CHUNK_BYTES: usize = CHUNK_BYTES;
    fn sources(&mut self) -> (&Path, &mut cv_core::source::ReadSet) {
        (&self.primary_path, &mut self.dependencies)
    }
    fn failed(&self) -> bool {
        self.failed || self.err.is_some()
    }
    fn push(&mut self, s: &str) {
        self.push_chunk(s);
    }
    fn push_json(&mut self, input: &cv_core::Json) -> Result<()> {
        let mut preview = Preview::new(&self.preview);
        index_text::json_pieces(input, |part| {
            if !self.in_context {
                preview.push(&mut self.preview, part);
            }
            self.push_body(part);
            if self.failed() {
                Err(std::io::Error::other("search document output failed"))
            } else {
                Ok(())
            }
        })
    }
}

/// Weight of a facet match relative to the same term in `body`.
const FACET_BOOST: f32 = 1.5;
/// Facet text one doc carries at most: a few hundred keys.
const FACET_BYTES: usize = 4096;

/// Unwrap `<shell> -lc <script>` or `<shell> -c <script>` ONLY when the outer binary basename is
/// `sh | bash | zsh | dash | ksh` (never on `git -c k=v` or `python3 -c`).
fn unwrap_shell_command(command: &str) -> &str {
    let mut rest = command.trim_start();
    while let Some((tok, after)) = rest.split_once(char::is_whitespace) {
        if tok.contains('=') && !tok.starts_with('-') {
            rest = after.trim_start();
            continue;
        }
        let base = tok.rsplit('/').next().unwrap_or(tok);
        if matches!(base, "sh" | "bash" | "zsh" | "dash" | "ksh") {
            let after = after.trim_start();
            for flag in ["-lc", "-c"] {
                if let Some(tail) = after.strip_prefix(flag) {
                    if tail.starts_with(char::is_whitespace) {
                        return tail.trim_start();
                    }
                }
            }
        }
        break;
    }
    command
}

/// Skip top-level `git` options (`-C <dir>`, `-c <k=v>`, `--git-dir`, `--work-tree`, `--no-pager`, …)
/// before matching the git subcommand.
fn skip_git_global_opts<'b, 'a>(mut args: &'b [&'a str]) -> &'b [&'a str] {
    while let Some((&first, rest)) = args.split_first() {
        if matches!(
            first,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
        ) {
            args = rest.get(1..).unwrap_or(&[]);
        } else if (first.starts_with("-C") && first.len() > 2)
            || (first.starts_with("-c") && first.len() > 2)
            || first.starts_with("--git-dir=")
            || first.starts_with("--work-tree=")
            || first.starts_with("--namespace=")
            || first.starts_with("--config-env=")
            || matches!(
                first,
                "--no-pager"
                    | "-p"
                    | "--paginate"
                    | "--bare"
                    | "--no-replace-objects"
                    | "--literal-pathspecs"
                    | "--glob-pathspecs"
                    | "--noglob-pathspecs"
                    | "--icase-pathspecs"
                    | "--no-optional-locks"
            )
        {
            args = rest;
        } else {
            break;
        }
    }
    args
}

/// Append the structural keys of `blocks` to `out`, bounded by [`FACET_BYTES`]: each tool's name;
/// each touched path, its file name and stem; each command's program and subcommand; and for a
/// failed result `error failed` with any exit status. Keys come from small named input fields
/// and result flags, never from bodies, so a doc's stored text and snippets are unchanged.
fn facets_of(r: &cv_core::Resolver, blocks: &[cv_core::Block], out: &mut String) {
    fn push(out: &mut String, key: &str) {
        let key = key.trim();
        if !key.is_empty() && out.len() + key.len() < FACET_BYTES {
            out.push_str(key);
            out.push(' ');
        }
    }
    for block in blocks {
        match block {
            cv_core::Block::ToolUse { name, input, .. } => {
                push(out, name);
                for key in ["file_path", "path", "notebook_path", "filePath"] {
                    let Some(path) = input_text(r, input, key) else {
                        continue;
                    };
                    let p = Path::new(&path);
                    push(out, &path);
                    if let Some(file) = p.file_name().and_then(|n| n.to_str()) {
                        push(out, file);
                    }
                    if let Some(stem) = p.file_stem().and_then(|n| n.to_str()) {
                        push(out, stem);
                    }
                }
                for key in ["command", "cmd"] {
                    let Some(command) = input_text(r, input, key) else {
                        continue;
                    };
                    let script = unwrap_shell_command(&command);
                    let raw_tokens: Vec<&str> = script
                        .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ';' | '&' | '|'))
                        .filter(|w| !w.is_empty())
                        .collect();
                    let mut idx = 0usize;
                    while idx < raw_tokens.len() && raw_tokens[idx].contains('=') && !raw_tokens[idx].starts_with('-') {
                        idx += 1;
                    }
                    if let Some(&program) = raw_tokens.get(idx) {
                        let base = program.rsplit('/').next().unwrap_or(program);
                        push(out, base);
                        let sub = if base == "git" {
                            skip_git_global_opts(&raw_tokens[idx + 1..])
                                .first()
                                .copied()
                                .filter(|w| !w.starts_with('-') && !w.contains('='))
                        } else {
                            raw_tokens
                                .get(idx + 1)
                                .copied()
                                .filter(|w| !w.starts_with('-') && !w.contains('='))
                        };
                        if let Some(sub) = sub {
                            push(out, sub);
                        }
                    }
                }
            }
            cv_core::Block::ToolResult {
                is_error,
                status,
                details,
                ..
            } => {
                let code = details.as_ref().and_then(|d| {
                    ["exit_code", "exitCode", "returncode", "exit"]
                        .iter()
                        .find_map(|k| d.get(*k).and_then(serde_json::Value::as_i64))
                });
                if *is_error || code.is_some_and(|c| c != 0) {
                    push(out, "error failed");
                }
                if let Some(code) = code {
                    push(out, &format!("exit {code} exit_{code}"));
                }
                if let Some(status) = status.as_deref().filter(|s| !s.eq_ignore_ascii_case("completed")) {
                    push(out, status);
                }
            }
            _ => {}
        }
    }
}

/// Push a branch name and a commit's short SHA as facet keys: the branch whole (its words are
/// tokens of their own too), the commit's first 7 hex digits and the commit as written.
fn git_facets_of(branch: Option<&str>, commit: Option<&str>, out: &mut String) {
    let mut push = |key: &str| {
        let key = key.trim();
        if !key.is_empty() && out.len() + key.len() < FACET_BYTES {
            out.push_str(key);
            out.push(' ');
        }
    };
    if let Some(branch) = branch.filter(|b| !b.is_empty() && *b != "HEAD") {
        push(branch);
    }
    if let Some(commit) = commit.filter(|c| c.len() >= 7 && c.bytes().all(|b| b.is_ascii_hexdigit())) {
        push(&commit[..7]);
        if commit.len() > 7 {
            push(commit);
        }
    }
}

/// The branch and commit of `git commit`'s summary line (`[main 1a2b3c4] subject`, also
/// `[main (root-commit) 1a2b3c4]` and `[detached HEAD 1a2b3c4]`) in the head of its output.
fn commit_summary(output: &str) -> Option<(Option<&str>, &str)> {
    cv_core::tools::git::first_commit_summary(output, 8).map(|s| (s.branch, s.sha))
}

/// The branch names a git command creates or switches to (`checkout -b X`, `switch -c X`,
/// `branch X`), across every `git` invocation in `words` (including `git -C <dir> -c <k=v> …`).
fn branches_named<'a>(words: &[&'a str]) -> Vec<&'a str> {
    let is_git = |w: &str| w.rsplit('/').next() == Some("git");
    let is_sep = |w: &str| matches!(w, "&&" | "||" | ";" | "|");
    let mut out = Vec::new();
    for (i, &w) in words.iter().enumerate() {
        if !is_git(w) {
            continue;
        }
        let end = words[i + 1..]
            .iter()
            .position(|next| is_git(next) || is_sep(next))
            .map_or(words.len(), |off| i + 1 + off);
        let args = skip_git_global_opts(&words[i + 1..end]);
        let named = |flags: &[&str]| {
            args.get(1..)
                .unwrap_or(&[])
                .windows(2)
                .find(|pair| flags.contains(&pair[0]))
                .map(|pair| pair[1])
                .filter(|b| !b.starts_with('-'))
        };
        let found = match args.first().copied() {
            Some("checkout") => named(&["-b", "-B"]),
            Some("switch") => named(&["-c", "-C", "--create"]),
            Some("branch") => args.get(1).filter(|b| !b.starts_with('-')).copied(),
            _ => None,
        };
        if let Some(branch) = found {
            if !out.contains(&branch) {
                out.push(branch);
            }
        }
    }
    out
}

fn has_git_subcommand(words: &[&str], target_sub: &str) -> bool {
    let is_git = |w: &str| w.rsplit('/').next() == Some("git");
    let is_sep = |w: &str| matches!(w, "&&" | "||" | ";" | "|");
    for (i, &w) in words.iter().enumerate() {
        if !is_git(w) {
            continue;
        }
        let end = words[i + 1..]
            .iter()
            .position(|next| is_git(next) || is_sep(next))
            .map_or(words.len(), |off| i + 1 + off);
        if skip_git_global_opts(&words[i + 1..end]).first().copied() == Some(target_sub) {
            return true;
        }
    }
    false
}

impl ChunkSink<'_> {
    /// The session's branch and commit, the meta doc's facets ([`git_facets_of`]).
    fn note_git(&mut self, git: Option<&cv_core::ir::GitInfo>) {
        if let Some(git) = git {
            self.git_facets.clear();
            git_facets_of(git.branch.as_deref(), git.commit.as_deref(), &mut self.git_facets);
        }
    }

    /// Git facets of one exchange message: branches a command names, and the branch and short SHA
    /// a `git commit` call's result reports, read from a bounded head of that result only.
    fn git_facets_in(&mut self, r: &cv_core::Resolver, blocks: &[cv_core::Block]) {
        const PENDING: usize = 64;
        for block in blocks {
            match block {
                cv_core::Block::ToolUse { id, input, .. } => {
                    let Some(command) = ["command", "cmd"].iter().find_map(|k| input_text(r, input, k)) else {
                        continue;
                    };
                    let script = unwrap_shell_command(&command);
                    let mut commits = false;
                    for clause in script.split([';', '&', '|', '\n']) {
                        let words: Vec<&str> = clause
                            .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                            .filter(|w| !w.is_empty())
                            .collect();
                        for branch in branches_named(&words) {
                            git_facets_of(Some(branch), None, &mut self.facets);
                        }
                        commits |= has_git_subcommand(&words, "commit");
                    }
                    if commits && self.commit_calls.len() < PENDING {
                        self.commit_calls.push(id.clone());
                    }
                }
                cv_core::Block::ToolResult {
                    tool_use_id, content, ..
                } => {
                    let Some(at) = self.commit_calls.iter().position(|c| c == tool_use_id) else {
                        continue;
                    };
                    self.commit_calls.swap_remove(at);
                    let Ok(head) = content.try_resolve_prefix(r, 1024) else {
                        continue;
                    };
                    if let Some((branch, sha)) = commit_summary(&head) {
                        git_facets_of(branch, Some(sha), &mut self.facets);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Maximum bytes resolved from a single tool input field for structural facets.
const INPUT_TEXT_PREFIX: u64 = 4096;

/// A bounded prefix of a tool input's string (or string-array, joined) field, read without
/// materializing multi-megabyte `Json::Source` heredocs onto the heap.
fn input_text(r: &cv_core::Resolver, input: &cv_core::Json, key: &str) -> Option<String> {
    input
        .with_view(|view| {
            let Some(field) = view.get(key)? else {
                return Ok(None);
            };
            if let Some(text) = field.source_text()? {
                return Ok(Some(text.try_resolve_prefix(r, INPUT_TEXT_PREFIX)?.into_owned()));
            }
            if let Some(arr) = field.array()? {
                let mut out = String::new();
                for item in arr {
                    let item = item?;
                    let Some(text) = item.source_text()? else {
                        continue;
                    };
                    let remaining = (INPUT_TEXT_PREFIX as usize).saturating_sub(out.len());
                    if remaining == 0 {
                        break;
                    }
                    let part = text.try_resolve_prefix(r, remaining as u64)?;
                    if !part.is_empty() {
                        if !out.is_empty() {
                            out.push(' ');
                        }
                        out.push_str(&part);
                    }
                }
                return Ok((!out.is_empty()).then_some(out));
            }
            Ok(None)
        })
        .ok()
        .flatten()
}

impl cv_core::MessageSink for ChunkSink<'_> {
    fn tier(&self) -> cv_core::Tier {
        cv_core::Tier::Facts
    }
    fn take_error(&mut self) -> Option<anyhow::Error> {
        self.failed |= self.err.is_some();
        self.err
            .take()
            .or_else(|| self.failed.then(|| anyhow::anyhow!("search sink has already failed")))
    }
    fn dependency(&mut self, path: &Path) {
        self.dependencies.record(path);
    }
    fn append_only_dependency(&mut self, path: &Path) {
        self.dependencies.record_append_only(path);
    }
    fn meta(&mut self, s: &cv_core::Session) {
        self.meta_title = s.title.clone();
        self.meta_received = true;
        self.note_git(s.git.as_ref());
        // Keep discovery cwd (the indexed filter identity) when present; parsed title above
        // is authoritative for display, with title() supplying its first-prompt fallback.
        if self.cwd.is_none() {
            self.cwd = s.cwd.as_ref().map(|p| p.display().to_string());
        }
    }

    /// Once a chunk was flushed since the last one, so checkpoints sit at (or just after) the
    /// doc boundaries the chunking makes anyway (the more boundaries, the fewer conjunctive
    /// queries match within one doc); or after [`CHECKPOINT_AT_MOST`] of transcript without one,
    /// which only a stretch with little text reaches (giant tool outputs, telemetry), so a resumed
    /// pass normally re-reads little. The shared scheduler can delay requests for large states.
    fn wants_checkpoint(&mut self, offset: u64) -> bool {
        self.keep_open = false;
        !self.failed
            && self.err.is_none()
            && (self.boundary_due || offset >= self.last_checkpoint.saturating_add(CHECKPOINT_AT_MOST))
    }

    /// The read's end, between chunk boundaries: a mark that keeps the open docs' text, so the
    /// next pass reads only what was appended and still writes the docs a whole pass would.
    /// Not while a chunk boundary is due: a doc flushed since the last boundary is in neither
    /// the mark's open text nor before every doc the resumed pass replaces
    /// ([`resumes_docs_at`] starts at the older open buffer), so a pass resumed here would
    /// delete it and never write it again. The read then keeps its last boundary mark. A read
    /// that ends on a record the codec still holds reaches this with the boundary due, since
    /// no boundary checkpoint is offered between that record and the end.
    fn wants_final_checkpoint(&mut self, _offset: u64) -> bool {
        const MAX_OPEN_MARK_BYTES: usize = 4096;
        let open_bytes = self
            .buf
            .len()
            .saturating_add(self.other.len())
            .saturating_add(self.facets.len())
            .saturating_add(self.other_facets.len());
        self.keep_open = !self.failed && self.err.is_none() && !self.boundary_due && open_bytes <= MAX_OPEN_MARK_BYTES;
        self.keep_open
    }

    /// A checkpoint is a body-doc boundary: every doc lies wholly before it or after it, so a
    /// pass resumed there replaces exactly the docs from its message on. The read's end mark
    /// instead carries the open docs ([`Open`]), which the pass flushes at its end as usual.
    fn checkpoint(&mut self, cp: &mut cv_core::stream::Checkpoint) {
        let open = std::mem::take(&mut self.keep_open).then(|| Open {
            last_checkpoint: self.last_checkpoint,
            boundary_due: self.boundary_due,
            buf: self.buf.clone(),
            buf_first: self.buf_first,
            in_context: self.in_context,
            other: self.other.clone(),
            other_first: self.other_first,
            facets: self.facets.clone(),
            other_facets: self.other_facets.clone(),
            marks: self.marks.clone(),
            other_marks: self.other_marks.clone(),
        });
        if open.is_none() {
            self.flush_both();
            self.boundary_due = false;
            self.last_checkpoint = cp.offset;
        }
        cp.put(
            FTS_LAYER,
            &FtsState {
                discovery_metadata: self.discovery_metadata.clone(),
                dependencies: self.dependencies.clone(),
                msgs: self.msgs,
                cwd: self.cwd.clone(),
                meta_title: self.meta_title.clone(),
                meta_received: self.meta_received,
                first_prompt: self.first_prompt.clone(),
                preview: self.preview.clone(),
                git_facets: self.git_facets.clone(),
                commit_calls: self.commit_calls.clone(),
                open,
            },
        );
    }
    fn message(&mut self, m: cv_core::Message) -> cv_core::Flow {
        if self.failed || self.err.is_some() {
            return cv_core::Flow::Stop;
        }
        // Move the resolver out so the chunk callbacks (which mutate `self`) don't conflict with it.
        let r = std::mem::replace(&mut self.resolver, cv_core::Resolver::new(None));
        // The first prompt → the title fallback (the core title rule reads a bounded head).
        if self.first_prompt.is_none() {
            match index_text::first_prompt(&m, &r, &self.primary_path, &mut self.dependencies) {
                Ok(title) => self.first_prompt = title,
                Err(error) => self.err = Some(error.context("reading search label")),
            }
        }
        // A turn copied from another session is that session's hit, not this one's.
        let copied = matches!((m.timestamp, self.copied_before), (Some(at), Some(before)) if at < before);
        if !copied {
            self.switch_to(!m.kind.is_exchange());
            if !self.in_context {
                facets_of(&r, &m.content, &mut self.facets);
                self.git_facets_in(&r, &m.content);
            }
            self.append_blocks(&r, &m.content);
        }
        self.resolver = r;
        self.msgs += 1;
        if self.buf.len() >= CHUNK_BYTES {
            self.flush_chunk();
        }
        if self.failed || self.err.is_some() {
            cv_core::Flow::Stop
        } else {
            cv_core::Flow::Continue
        }
    }
}

/// `id → (mtime, size)` for every live doc (the incremental skip-set), plus the set of ids that
/// are folded-in sub-agent docs (those tagged with a `parent_id`), which a plain refresh's reap
/// must leave alone.
type IndexedSigs = (HashMap<String, (i64, i64)>, HashSet<String>);

/// Read the [`IndexedSigs`] off every live meta doc in the index (one per session; stored fields
/// are tiny, so this is cheap).
fn read_indexed_sigs(index: &Index, f: &Fields) -> Result<IndexedSigs> {
    let IndexedMetadata { sigs, folded, .. } = read_indexed_metadata(index, f, false)?;
    Ok((sigs, folded))
}

/// What the meta docs say: [`IndexedSigs`] and, when asked for, what each session was discovered
/// as and the certificate of what it was read from.
#[derive(Default)]
struct IndexedMetadata {
    sigs: HashMap<String, (i64, i64)>,
    folded: HashSet<String>,
    metadata: HashMap<String, DiscoveryMetadata>,
    records: cv_core::source::Table<InIndex>,
}

fn read_indexed_metadata(index: &Index, f: &Fields, read_metadata: bool) -> Result<IndexedMetadata> {
    let reader = index.reader().context("opening index reader")?;
    read_indexed_metadata_from(&reader.searcher(), f, read_metadata)
}

fn read_indexed_metadata_from(
    searcher: &tantivy::Searcher,
    f: &Fields,
    read_metadata: bool,
) -> Result<IndexedMetadata> {
    use tantivy::collector::DocSetCollector;
    let mut out = HashMap::new();
    let mut folded = HashSet::new();
    let mut metadata: HashMap<String, DiscoveryMetadata> = HashMap::new();
    let mut records = cv_core::source::Table::<InIndex>::default();
    let metas = searcher
        .search(&kind_query(f, KIND_META), &DocSetCollector)
        .context("listing meta docs")?;
    for addr in metas {
        let doc: TantivyDocument = searcher.doc(addr).context("reading indexed metadata document")?;
        let id = doc
            .get_first(f.id)
            .and_then(|v| v.as_str())
            .context("indexed metadata is missing a string session id; use cv index --rebuild")?
            .to_owned();
        let mt = doc.get_first(f.mtime).and_then(|v| v.as_i64());
        let sz = doc.get_first(f.size).and_then(|v| v.as_i64());
        // Keep identity even when the incremental stamp is malformed: the session must be
        // deleted/replaced, rather than admitted as new alongside its existing stale meta row.
        let (mt, sz) = mt.zip(sz).unwrap_or((i64::MIN, i64::MIN));
        if doc.get_first(f.parent_id).is_some() {
            folded.insert(id.clone());
        }
        if read_metadata {
            if let Some(stamp) = doc
                .get_first(f.discovery_metadata)
                .and_then(|v| v.as_str())
                .and_then(|s| {
                    serde_json::from_str(s)
                        .inspect_err(|error| {
                            cv_core::env::warn_once("search metadata", format_args!("{id}: {error}"));
                        })
                        .ok()
                })
            {
                metadata.insert(id.clone(), stamp);
            }
            if let Some(record) = doc.get_first(f.record).and_then(|v| v.as_str()) {
                if let Some(metadata) = metadata.get(&id) {
                    records.keep(&metadata.session, record.as_bytes());
                }
            }
        }
        out.insert(id, (mt, sz));
    }
    Ok(IndexedMetadata {
        sigs: out,
        folded,
        metadata,
        records,
    })
}

/// Matches the docs of one `kind`.
fn kind_query(f: &Fields, kind: &str) -> tantivy::query::TermQuery {
    tantivy::query::TermQuery::new(
        Term::from_field_text(f.kind, kind),
        tantivy::schema::IndexRecordOption::Basic,
    )
}

/// Session `id`'s metadata document, if the index holds one.
fn meta_doc(searcher: &tantivy::Searcher, f: &Fields, id: &str) -> Result<Option<TantivyDocument>> {
    meta_addr(searcher, f, id)?
        .map(|address| searcher.doc(address))
        .transpose()
        .context("reading search metadata")
}

fn meta_addr(searcher: &tantivy::Searcher, f: &Fields, id: &str) -> Result<Option<tantivy::DocAddress>> {
    use tantivy::query::{BooleanQuery, Occur, Query, TermQuery};
    use tantivy::schema::IndexRecordOption;
    let id_q: Box<dyn Query> = Box::new(TermQuery::new(
        Term::from_field_text(f.id, id),
        IndexRecordOption::Basic,
    ));
    let q = BooleanQuery::new(vec![
        (Occur::Must, id_q),
        (Occur::Must, Box::new(kind_query(f, KIND_META))),
    ]);
    let top = searcher.search(&q, &TopDocs::with_limit(1).order_by_score())?;
    Ok(top.into_iter().next().map(|(_, addr)| addr))
}

/// Every committed session of a current index has its metadata document: the writer commits
/// only between whole sessions. A body without one is an unusable index, not a session to guess.
fn missing_meta(id: &str) -> tantivy::TantivyError {
    tantivy::TantivyError::InternalError(format!(
        "search index holds session {id} without its metadata; rebuild it with `cv index --rebuild`"
    ))
}

#[derive(Clone, Copy)]
struct MetadataDecision {
    address: tantivy::DocAddress,
    accepted: bool,
}

/// Query-local predicate decisions and addresses. Retain no metadata strings/documents: only
/// matching IDs demand this map, and only final winners reread their metadata for display.
struct MetadataDecisions {
    searcher: tantivy::Searcher,
    fields: Fields,
    harness: Option<String>,
    cwd: Option<String>,
    allowed_ids: Option<std::sync::Arc<HashSet<String>>>,
    cache: std::sync::Mutex<HashMap<String, MetadataDecision>>,
    stored_reads: std::sync::atomic::AtomicU64,
    metadata_queries: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    observed: observe::Query,
}
impl MetadataDecisions {
    fn new(searcher: &tantivy::Searcher, fields: &Fields, filter: crate::SearchFilter<'_>) -> Self {
        Self::new_allowed(searcher, fields, filter, None)
    }
    fn new_allowed(
        searcher: &tantivy::Searcher,
        fields: &Fields,
        filter: crate::SearchFilter<'_>,
        allowed_ids: Option<std::sync::Arc<HashSet<String>>>,
    ) -> Self {
        Self {
            searcher: searcher.clone(),
            fields: fields.clone(),
            harness: filter.harness.map(str::to_owned),
            cwd: filter.cwd.map(str::to_owned),
            allowed_ids,
            cache: Default::default(),
            stored_reads: Default::default(),
            metadata_queries: Default::default(),
            #[cfg(test)]
            observed: Default::default(),
        }
    }
    fn resolve(&self, id: &str) -> tantivy::Result<MetadataDecision> {
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .copied();
        if let Some(decision) = cached {
            return Ok(decision);
        }
        // A failed lookup is the query's error and is not cached.
        #[cfg(test)]
        self.observed.queries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.metadata_queries.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let address = meta_addr(&self.searcher, &self.fields, id)
            .map_err(|error| tantivy::TantivyError::InternalError(format!("{error:#}")))?
            .ok_or_else(|| missing_meta(id))?;
        #[cfg(test)]
        self.observed
            .stored_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.stored_reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let doc = self.searcher.doc::<TantivyDocument>(address)?;
        let decision = MetadataDecision {
            address,
            accepted: metadata_matches(
                &doc,
                &self.fields,
                id,
                self.harness.as_deref(),
                self.cwd.as_deref(),
                self.allowed_ids.as_deref(),
            ),
        };
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(id.to_owned(), decision);
        Ok(decision)
    }
    fn cached(&self, id: &str) -> Option<MetadataDecision> {
        self.cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .copied()
    }
}
fn metadata_matches(
    doc: &TantivyDocument,
    fields: &Fields,
    id: &str,
    harness: Option<&str>,
    cwd: Option<&str>,
    allowed_ids: Option<&HashSet<String>>,
) -> bool {
    harness.is_none_or(|wanted| doc.get_first(fields.harness).and_then(|value| value.as_str()) == Some(wanted))
        && cwd.is_none_or(|needle| {
            doc.get_first(fields.cwd)
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.contains(needle))
        })
        && allowed_ids.is_none_or(|ids| {
            ids.contains(id)
                || cv_core::SessionKey::split_selector(id).is_some_and(|(native, _)| ids.contains(native))
                || doc
                    .get_first(fields.parent_id)
                    .and_then(|value| value.as_str())
                    .is_some_and(|parent| {
                        ids.contains(parent)
                            || cv_core::SessionKey::split_selector(id)
                                .is_some_and(|(_, scope)| ids.contains(&format!("{parent}@{scope}")))
                    })
        })
}

/// Optional index metadata is an accelerator: absence is normal, failed reads are named and retried.
fn probe_indexed_sigs(dir: &Path) -> Option<IndexedSigs> {
    let read = || -> Result<Option<IndexedSigs>> {
        if !dir.join("meta.json").try_exists()? {
            return Ok(None);
        }
        let (index, fields) = open_existing(dir)?;
        read_indexed_sigs(&index, &fields).map(Some)
    };
    read()
        .inspect_err(|error| {
            cv_core::env::warn_once("search metadata", format_args!("{}: {error:#}", dir.display()));
        })
        .ok()
        .flatten()
}

/// The newest file mtime (ns) stamped on any indexed doc — how far the index has caught up. `None`
/// when the index can't be opened or is empty. One stored-field scan, the same cost incremental
/// indexing pays for its skip-set.
pub fn newest_indexed_mtime(dir: &Path) -> Option<i64> {
    let (sigs, _) = probe_indexed_sigs(dir)?;
    sigs.values().filter(|(_, size)| *size >= 0).map(|&(mt, _)| mt).max()
}

/// `7s` / `14m` / `9h` / `3d` — the compact age the staleness note carries.
pub(crate) fn fmt_age_ns(ns: i64) -> String {
    let secs = (ns / 1_000_000_000).max(0);
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Top-level session count recorded in `dir`'s metadata docs (excluding folded sub-agent docs).
pub fn indexed_top_level_count(dir: &Path) -> Option<usize> {
    probe_indexed_sigs(dir).map(|(sigs, folded)| sigs.len().saturating_sub(folded.len()))
}

/// Whether an incremental [`index_sessions`] pass at `dir` would find any work — the gate behind
/// `cv index --if-changed`, meant for timers that fire whether or not the corpus moved.
/// `Some(false)` only on a measured quiet window: every session's and sub-agent's source authority
/// still holds against its indexed metadata AND every indexed id still names a live one (a removal
/// is reap work). `None` when the index can't be opened or read: callers should run the pass.
///
/// A session counts as drift only when its primary source is **landable** — readable and nonempty
/// — because a pass can only stamp what it can read. A permanently unreadable file or an empty
/// transcript would fail the same way every pass, so counting it would pin the gate open forever.
pub fn pass_needed(dir: &Path) -> Option<bool> {
    let check_catalog = dir == crate::default_tantivy_dir();
    if check_catalog {
        cv_core::catalog::record_index_pass();
    }
    pass_needed_with_catalog(dir, &cv_core::sessions(), check_catalog)
}

fn landable(sig: (i64, i64)) -> bool {
    sig.0 != 0 && sig.1 > 0
}

#[cfg(test)]
fn pass_needed_over(dir: &Path, refs: &[cv_core::SessionRef]) -> Option<bool> {
    pass_needed_with_catalog(dir, refs, false)
}

fn pass_needed_with_catalog(dir: &Path, refs: &[cv_core::SessionRef], check_catalog: bool) -> Option<bool> {
    let _sources = cv_core::source::read_scope();
    if !dir.join("meta.json").try_exists().ok()? {
        return None;
    }
    let (index, f) = open_existing(dir).ok()?;
    if compaction_candidates(dir, &index).ok()?.is_some() {
        return Some(true);
    }
    let IndexedMetadata {
        sigs: existing,
        metadata,
        records: dependencies,
        ..
    } = read_indexed_metadata(&index, &f, true).ok()?;
    let check_derived = check_catalog && !cv_core::env::frozen();
    let event_sync = check_derived.then(cv_core::events::SyncTable::load);
    let affordances = check_derived.then(cv_core::catalog::AffordanceTable::load);
    let unread = Unread::load(dir);
    let mut probe = cv_core::source::Probe::default();
    let top = cv_core::events::Provenance::default();
    let (agents, unlisted) = forest(refs);
    let candidates = refs
        .iter()
        .map(|r| (r, &top))
        .chain(agents.iter().map(|(r, prov)| (r, prov)))
        .collect();
    let mut live_ids: HashSet<String> = unlisted
        .iter()
        .map(|err| cv_core::SessionRef::new(&err.id, err.harness, &err.path).session_selector())
        .collect();
    let aliases = Default::default();
    for (r, prov) in preferred_index_candidates(candidates) {
        let is_pack = cv_core::custody::is_pack_ref(r);
        if !is_pack && cv_core::harness::for_harness(r.harness).is_none() {
            continue;
        }
        let r = &*live::as_indexed(r, &metadata, &aliases);
        live_ids.insert(r.session_selector());
        let source = probe.snapshot(r);
        if !landable(sig(source.primary)) {
            continue;
        }
        if unread.of(&r.session_selector(), sig(source.primary)).is_some() {
            continue;
        }
        let stale = !Freshness::of(&existing, &metadata, &dependencies, &mut probe, r, prov, &source).fresh
            || event_sync
                .as_ref()
                .is_some_and(|es| es.needs_ingest(r, &source, prov, &mut probe))
            || !is_pack
                && prov.parent_id.is_none()
                && affordances
                    .as_ref()
                    .is_some_and(|af| af.counts_with_probe(r, &source, &mut probe).is_none());
        if stale {
            return Some(true);
        }
    }
    Some(existing.keys().any(|id| !live_ids.contains(id)))
}

/// Index an explicit set of sessions through the real production [`index_session`] path — the same
/// indexer [`sweep`] drives, minus only the global `discover_all()` scan and the worker pool. Full
/// rebuild: clears prior contents first. Used by tests so date-field (and chunk) indexing is
/// exercised against the code that actually ships rather than a parallel per-doc path. `catalog =
/// true` additionally tees each pass into the event catalog, like the sweep does (only set it under
/// an isolated `CLUSTERVISION_HOME` — it writes the shared catalog db).
#[cfg(test)]
pub(crate) fn index_refs(dir: &Path, refs: &[cv_core::SessionRef], catalog: bool) -> Result<usize> {
    let (index, f) = open_or_create(dir)?;
    let mut writer = open_writer(&index, 60_000_000)?;
    writer.delete_all_documents().context("clearing index")?;
    let mut probe = cv_core::source::Probe::default();
    for r in refs {
        let Some(adapter) = cv_core::harness::for_harness(r.harness) else {
            continue;
        };
        let (source, (mtime, size)) = index_text::snapshot(&mut probe, r, 0);
        let mut es = catalog.then(|| cv_core::events::SpoolingSink::new(r.cwd.clone()).with_source(r.path.clone()));
        index_session_clean(
            &mut writer,
            &f,
            adapter.as_ref(),
            r,
            mtime,
            size,
            es.as_mut().map(|s| s as &mut dyn cv_core::MessageSink),
            cv_core::events::Provenance::default(),
        )
        .with_context(|| format!("indexing {}", r.id))?;
        if let Some(es) = es {
            let source = source.with_reads(es.inner().dependencies());
            cv_core::events::record_spooled_with_source(r, 0, es.into_spool()?, &source, &Default::default())?;
        }
    }
    writer.commit().context("committing index")?;
    Ok(refs.len())
}

/// The production incremental [`sweep`] over an explicit set of sessions, minus only the global `discover_all()` scan (which can't be pointed at
/// a temp dir). Unlike [`index_refs`] it does **not** clear first, so a second call with unchanged
/// files exercises the skip. Returns the number of sessions actually (re)indexed — the count the
/// regression test asserts goes to 0 on a pure mtime bump and to 1 on a real append.
#[cfg(test)]
pub(crate) fn index_refs_incremental(dir: &Path, refs: &[cv_core::SessionRef]) -> Result<usize> {
    Ok(sweep(dir, refs.to_vec(), false)?.changed)
}

/// Index `refs` (top-level, cleared first through [`index_refs`]) **and** their sub-agent forests
/// through the production [`sweep`] — minus only the global `discover_all()` scan.
/// `catalog = true` tees the top-level pass into the event catalog (set it only under an isolated
/// `CLUSTERVISION_HOME`). Returns the number of sub-agent transcripts folded in.
#[cfg(test)]
pub(crate) fn index_refs_with_subagents(dir: &Path, refs: &[cv_core::SessionRef], catalog: bool) -> Result<usize> {
    index_refs(dir, refs, catalog)?;
    Ok(sweep(dir, refs.to_vec(), false)?.changed)
}

const QUERYABLE_TEXT_FIELDS: &[&str] = &[
    "id",
    "kind",
    "harness",
    "cwd",
    "title",
    "body",
    "context",
    "path",
    "parent_id",
];
const QUERYABLE_I64_FIELDS: &[&str] = &["first_msg", "created_at", "updated_at"];

fn is_schema_field_spec(body: &str) -> bool {
    let Some((field, rest)) = body.split_once(':') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with(':') {
        return false;
    }
    if QUERYABLE_TEXT_FIELDS.contains(&field) {
        return true;
    }
    QUERYABLE_I64_FIELDS.contains(&field)
        && rest.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '-' | '[' | '{'))
}

fn escape_phrase_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '"') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn is_valid_fuzzy_token(body: &str) -> bool {
    let Some((stem, slop)) = body.split_once('~') else {
        return false;
    };
    !stem.is_empty()
        && stem.chars().all(|c| c.is_alphanumeric() || c == '_')
        && slop.chars().all(|c| c.is_ascii_digit())
}

/// Characters of prose and code that the query grammar takes for its own.
const GRAMMAR: [char; 12] = [':', '/', '~', '\'', '`', '[', ']', '{', '}', '<', '>', '^'];

/// `foo^2`, or the `^2` after a phrase.
fn is_boost(tok: &str) -> bool {
    tok.split_once('^').is_some_and(|(stem, by)| {
        stem.chars().all(|c| c.is_alphanumeric() || c == '_') && !by.is_empty() && by.parse::<f32>().is_ok()
    })
}

/// Rewrite words the grammar would trip over (`can't`, `error: foo:bar`, `~/dev/x:123`,
/// `std::io::Error`, `argv[0]`) into quoted phrases and drop lone marks (`-`, `->`), while
/// preserving valid Tantivy schema field filters (`harness:claude`) with their ranges, boosts,
/// boolean operators, parentheses, and existing quotes.
fn sanitize_natural_query(query: &str) -> Option<String> {
    let mut out = String::with_capacity(query.len() + 8);
    let mut chars = query.char_indices().peekable();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut changed = false;
    let mut in_range = false;

    while let Some((idx, ch)) = chars.next() {
        if in_quotes {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch == '"' {
            in_quotes = true;
            out.push(ch);
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '(' | ')') {
            out.push(ch);
            continue;
        }
        let mut end = idx + ch.len_utf8();
        while let Some(&(next_idx, next_ch)) = chars.peek() {
            if next_ch.is_whitespace() || matches!(next_ch, '(' | ')' | '"') {
                break;
            }
            end = next_idx + next_ch.len_utf8();
            chars.next();
        }
        let tok = &query[idx..end];
        if in_range {
            in_range = !tok.ends_with([']', '}']);
            out.push_str(tok);
            continue;
        }
        let lone = !tok.contains(|c: char| c.is_alphanumeric() || c == '*') && !matches!(tok, "&&" | "||");
        if is_boost(tok) || !(lone || tok.contains(GRAMMAR) || tok.starts_with("--")) {
            out.push_str(tok);
            continue;
        }
        let (prefix, body) = match tok.strip_prefix(['+', '-']) {
            Some(rest) if !rest.is_empty() && !rest.starts_with('-') => (&tok[..1], rest),
            _ => ("", tok),
        };
        if !body.contains([':', '/']) && is_valid_fuzzy_token(body) {
            out.push_str(tok);
            continue;
        }
        let followed_by_delim = chars.peek().is_some_and(|&(_, next_ch)| matches!(next_ch, '"' | '('));
        if let Some((field, "")) = body.split_once(':') {
            if followed_by_delim && QUERYABLE_TEXT_FIELDS.contains(&field) {
                out.push_str(tok);
                continue;
            }
        }
        if is_schema_field_spec(body) {
            let (field, rest) = body.split_once(':').expect("checked above");
            let range = rest.starts_with(['[', '{']);
            if range || !(rest.contains(GRAMMAR) || rest.contains('*')) {
                in_range = range && !rest.ends_with([']', '}']);
                out.push_str(tok);
            } else {
                changed = true;
                out.push_str(prefix);
                out.push_str(field);
                out.push_str(":\"");
                out.push_str(&escape_phrase_text(rest));
                out.push('"');
                if followed_by_delim {
                    out.push(' ');
                }
            }
            continue;
        }
        changed = true;
        if body.chars().any(char::is_alphanumeric) {
            out.push_str(prefix);
            out.push('"');
            out.push_str(&escape_phrase_text(body));
            out.push('"');
            if followed_by_delim {
                out.push(' ');
            }
        } else {
            out.push(' ');
        }
    }

    if !changed {
        return None;
    }
    if out.trim().is_empty() {
        return Some("\":\"".to_string());
    }
    Some(out)
}

/// The lengths git shortens a commit id to.
const SHORT_SHA: std::ops::RangeInclusive<usize> = 7..=12;

/// A commit id is written whole in one place and short in another. In `query`, a word that can only
/// be one also matches the longer ids it begins and, given whole, the short forms of itself.
/// Phrases are left as they are.
fn widen_hashes(query: Box<dyn tantivy::query::Query>) -> Box<dyn tantivy::query::Query> {
    use tantivy::query::{BooleanQuery, Occur, Query, RegexQuery, TermQuery};
    if let Some(all) = query.downcast_ref::<BooleanQuery>() {
        let clauses = all
            .clauses()
            .iter()
            .map(|(occur, clause)| (*occur, widen_hashes(clause.box_clone())))
            .collect();
        return Box::new(BooleanQuery::new(clauses));
    }
    let Some(term) = query.downcast_ref::<TermQuery>().map(TermQuery::term) else {
        return query;
    };
    let value = term.value();
    let Some(id) = value.as_str().filter(|id| {
        id.len() >= *SHORT_SHA.start()
            && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            && id.bytes().any(|b| b.is_ascii_digit())
            && id.bytes().any(|b| b.is_ascii_alphabetic())
    }) else {
        return query;
    };
    let mut forms: Vec<Box<dyn Query>> = Vec::new();
    if id.len() < 40 {
        forms.extend(
            RegexQuery::from_pattern(&format!("{id}[0-9a-f]+"), term.field()).map(|q| Box::new(q) as Box<dyn Query>),
        );
    } else {
        forms.extend(SHORT_SHA.map(|len| {
            Box::new(TermQuery::new(
                Term::from_field_text(term.field(), &id[..len]),
                IndexRecordOption::WithFreqs,
            )) as Box<dyn Query>
        }));
    }
    let own = (Occur::Should, query.box_clone());
    Box::new(BooleanQuery::new(
        std::iter::once(own)
            .chain(forms.into_iter().map(|form| (Occur::Should, form)))
            .collect(),
    ))
}

fn parse_text_query(
    index: &Index,
    f: &Fields,
    query: &str,
    scope: crate::Scope,
) -> Result<Box<dyn tantivy::query::Query>> {
    let fields = match scope {
        crate::Scope::Exchange => vec![f.title, f.body, f.cwd, f.facets],
        crate::Scope::Context => vec![f.context],
        crate::Scope::All => vec![f.title, f.body, f.cwd, f.context, f.facets],
    };
    let mut parser = QueryParser::for_index(index, fields);
    parser.set_conjunction_by_default();
    parser.set_field_boost(f.facets, FACET_BOOST);
    match parser.parse_query(query) {
        Ok(parsed) => Ok(widen_hashes(parsed)),
        Err(first_err) => {
            if let Some(sanitized) = sanitize_natural_query(query) {
                if let Ok(parsed) = parser.parse_query(&sanitized) {
                    return Ok(widen_hashes(parsed));
                }
            }
            Err(first_err).with_context(|| format!("parsing query {query:?}"))
        }
    }
}

/// Exact code/substring search over a trigram index directory plus live unindexed `refs`.
pub fn search_exact(
    trigram_dir: &Path,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    case_sensitive: bool,
    live: LiveRead,
    refs: &[cv_core::SessionRef],
) -> Result<crate::trigram::TrigramFound> {
    crate::trigram::search(
        trigram_dir,
        query,
        crate::trigram::TrigramOptions {
            filter,
            case_sensitive,
            live,
            limit,
        },
        refs,
        None,
    )
}

/// The complete set of session IDs matching a full-text query in [`crate::Scope::Exchange`]. This
/// reads only the index: no ranking cap, snippet generation, discovery or transcript access. Chunk
/// documents deduplicate into their session ID, with the same query syntax and conjunction default
/// as ranked search.
pub fn text_search_ids(dir: &Path, query: &str) -> Result<HashSet<String>> {
    text_search_ids_scoped(dir, query, crate::Scope::Exchange)
}

/// [`text_search_ids`] evaluated in an explicit [`crate::Scope`].
pub fn text_search_ids_scoped(dir: &Path, query: &str, scope: crate::Scope) -> Result<HashSet<String>> {
    let (index, f) = open_existing(dir)?;
    let reader = index.reader().context("opening index reader")?;
    matching_ids(&index, &f, &reader.searcher(), query, scope)
}

/// Resolve several needles against one reader snapshot in [`crate::Scope::Exchange`]. Setup
/// failures fail the operation; malformed individual queries retain their own errors without
/// discarding other needles.
pub fn text_search_ids_batch(dir: &Path, queries: &[&str]) -> Result<Vec<Result<HashSet<String>>>> {
    text_search_ids_batch_scoped(dir, queries, crate::Scope::Exchange)
}

/// [`text_search_ids_batch`] evaluated in an explicit [`crate::Scope`].
pub fn text_search_ids_batch_scoped(
    dir: &Path,
    queries: &[&str],
    scope: crate::Scope,
) -> Result<Vec<Result<HashSet<String>>>> {
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let prepared = PreparedIndex::open(dir)?;
    Ok(queries
        .iter()
        .map(|query| prepared.matching_ids(query, scope))
        .collect())
}

/// [`text_search_ids_batch`] over the index plus the live suffix of `refs` it has not seen,
/// as `live` allows (all of it by default). Membership is exact for every session
/// the index describes as it is now or the suffix read; the returned [`Suffix`] names the rest.
/// No index at `dir` is an empty index.
pub fn text_search_ids_suffixed(
    dir: &Path,
    queries: &[&str],
    live: LiveRead,
    refs: &[cv_core::SessionRef],
) -> Result<(Vec<Result<HashSet<String>>>, Suffix)> {
    text_search_ids_suffixed_scoped(dir, queries, crate::Scope::Exchange, live, refs)
}

/// [`text_search_ids_suffixed`] evaluated in an explicit [`crate::Scope`].
pub fn text_search_ids_suffixed_scoped(
    dir: &Path,
    queries: &[&str],
    scope: crate::Scope,
    live: LiveRead,
    refs: &[cv_core::SessionRef],
) -> Result<(Vec<Result<HashSet<String>>>, Suffix)> {
    let (sets, suffix) = text_search_keys_suffixed(dir, queries, scope, live, refs)?;
    Ok((
        sets.into_iter()
            .map(|set| set.map(|ids| ids.into_iter().map(|id| crate::native_id(&id).to_owned()).collect()))
            .collect(),
        suffix,
    ))
}

pub fn text_search_keys_suffixed(
    dir: &Path,
    queries: &[&str],
    scope: crate::Scope,
    live: LiveRead,
    refs: &[cv_core::SessionRef],
) -> Result<(Vec<Result<HashSet<String>>>, Suffix)> {
    let indexed = if dir.join("meta.json").exists() {
        Some(query_index(dir)?)
    } else {
        None
    };
    let (live, suffix) = live::read(
        indexed.as_ref().map(|(_, f, searcher)| live::Indexed { searcher, f }),
        refs,
        live,
    )?;
    let empty = HashMap::new();
    let shadows = live.as_ref().map_or(&empty, |l| &l.shadows);
    let matches = queries
        .iter()
        .map(|query| -> Result<HashSet<String>> {
            let mut ids = HashSet::new();
            if let Some((index, f, searcher)) = &indexed {
                let parsed = parse_text_query(index, f, query, scope)?;
                let parsed = live::without_shadowed(f, parsed, shadows);
                ids.extend(
                    searcher
                        .search(&*parsed, &crate::session_collector::SessionIds::new(f.id))
                        .context("matching session IDs")?
                        .into_keys(),
                );
            }
            if let Some(l) = &live {
                let parsed = parse_text_query(l.searcher.index(), &l.f, query, scope)?;
                ids.extend(
                    l.searcher
                        .search(&*parsed, &crate::session_collector::SessionIds::new(l.f.id))
                        .context("matching live session IDs")?
                        .into_keys(),
                );
            }
            Ok(ids)
        })
        .collect();
    Ok((matches, suffix))
}

fn matching_ids(
    index: &Index,
    f: &Fields,
    searcher: &tantivy::Searcher,
    query: &str,
    scope: crate::Scope,
) -> Result<HashSet<String>> {
    let parsed = parse_text_query(index, f, query, scope)?;
    let ids = searcher
        .search(&parsed, &crate::session_collector::SessionIds::new(f.id))
        .context("matching session IDs")?;
    Ok(ids.into_keys().map(|id| crate::native_id(&id).to_owned()).collect())
}

/// Add live snippets to selected ranked hits. Only these source transcripts are read; unavailable
/// sources keep their stored preview, with the same moved-file annotation as [`text_search`]. A
/// source that is there but cannot be read is counted into the returned note (`None`: none was).
pub fn enrich_text_snippets(dir: &Path, query: &str, scope: crate::Scope, hits: &mut [Hit]) -> Result<Option<String>> {
    if hits.is_empty() {
        return Ok(None);
    }
    let (index, f) = open_existing(dir)?;
    let reader = index.reader().context("opening index reader")?;
    let searcher = reader.searcher();
    enrich_snippets(&searcher, &f, query, scope, hits)
}

fn enrich_snippets(
    searcher: &tantivy::Searcher,
    f: &Fields,
    query: &str,
    scope: crate::Scope,
    hits: &mut [Hit],
) -> Result<Option<String>> {
    enrich_snippets_from(|id| source_path(searcher, f, id), query, scope, hits)
}

/// The source path session `id`'s meta doc in `searcher` names.
fn source_path(searcher: &tantivy::Searcher, f: &Fields, id: &str) -> Result<String> {
    let doc = meta_doc(searcher, f, id)?.ok_or_else(|| missing_meta(id))?;
    doc.get_first(f.path)
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .with_context(|| format!("search metadata for {id} names no source path"))
}

#[derive(Default)]
struct SnippetWork {
    sessions_read: usize,
    bytes_read: u64,
    stored_previews_used: usize,
}

/// [`enrich_snippets`] with each hit's source path from `path_of`.
fn enrich_snippets_from(
    path_of: impl Fn(&str) -> Result<String>,
    query: &str,
    scope: crate::Scope,
    hits: &mut [Hit],
) -> Result<Option<String>> {
    Ok(enrich_snippets_counted(path_of, query, scope, hits, None)?.0)
}

/// How long a search that answers from the index waits for its hits' excerpts. Reading a hit's
/// transcript as far as the match takes milliseconds or, in a transcript of gigabytes, a minute.
const SNIPPET_TIME: std::time::Duration = std::time::Duration::from_millis(600);

/// The hits' transcripts are read side by side; after `time`, when given, those not yet done keep
/// their stored preview (and the reads end with the process, or on their own in a server).
fn enrich_snippets_counted(
    path_of: impl Fn(&str) -> Result<String>,
    query: &str,
    scope: crate::Scope,
    hits: &mut [Hit],
    time: Option<std::time::Duration>,
) -> Result<(Option<String>, SnippetWork)> {
    use std::sync::{atomic, mpsc, Arc};
    let until = time.map(|time| std::time::Instant::now() + time);
    let mut wanted = Vec::with_capacity(hits.len());
    for hit in &*hits {
        let id = hit.session_key.as_ref().unwrap_or(&hit.id);
        wanted.push((path_of(id)?, id.clone(), hit.harness.clone()));
    }
    let (wanted, next) = (Arc::new(wanted), Arc::new(atomic::AtomicUsize::new(0)));
    let (tx, rx) = mpsc::channel();
    for _ in 0..available_workers().min(hits.len()) {
        let (wanted, next, tx, query) = (wanted.clone(), next.clone(), tx.clone(), query.to_owned());
        std::thread::spawn(cv_core::env::carry(move || {
            while let Some((i, (path, id, harness))) = Some(next.fetch_add(1, atomic::Ordering::Relaxed))
                .and_then(|i| Some((i, wanted.get(i)?)))
                .filter(|_| until.is_none_or(|until| std::time::Instant::now() < until))
            {
                if tx
                    .send((i, live_snippet_counted(path, id, harness, &query, scope)))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
    drop(tx);
    let (mut unreadable, mut first) = (0usize, None);
    let mut work = SnippetWork {
        stored_previews_used: hits.len(),
        ..Default::default()
    };
    while let Ok((i, read)) = match until {
        Some(until) => rx
            .recv_timeout(until.saturating_duration_since(std::time::Instant::now()))
            .ok(),
        None => rx.recv().ok(),
    }
    .ok_or(())
    {
        let (hit, path) = (&mut hits[i], Path::new(&wanted[i].0));
        // The stored preview stands in when the live read cannot: marked when the source is
        // gone, returned as the search's note when it is there but cannot be read.
        match read {
            Ok((snippet, bytes)) => {
                work.sessions_read += 1;
                work.bytes_read = work.bytes_read.saturating_add(bytes);
                if !snippet.is_empty() {
                    hit.snippet = snippet;
                    work.stored_previews_used -= 1;
                }
            }
            Err(_) if !path.exists() => {
                hit.snippet = if hit.snippet.is_empty() {
                    "(source file moved)".to_string()
                } else {
                    format!("{} (source file moved)", hit.snippet)
                };
            }
            Err(error) => {
                unreadable += 1;
                first.get_or_insert_with(|| format!("{} ({}): {error:#}", hit.id, hit.harness));
            }
        }
    }
    Ok((first.map(|first| format!("{unreadable} hit(s), first {first}")), work))
}

/// Run a full-text query, returning up to `limit` hits ranked by BM25, each with a live snippet and
/// its `created_at`/`updated_at` (so callers needn't re-discover the corpus just to date the rows).
/// If the hit's source file can't be re-read (moved/changed since indexing), the snippet falls back
/// to the head-of-body preview stored at index time, suffixed with `(source file moved)` when the
/// file is gone entirely.
///
/// The query supports tantivy's syntax: bare terms search title+body+cwd, and fielded terms like
/// `harness:claude`, phrases `"foo bar"`, and booleans `a AND b` work too.
///
/// A hit whose present source cannot be read keeps its preview here; [`crate::Searcher::search`]
/// is the door that reports it (`Note::SnippetsUnavailable`).
pub fn text_search(dir: &Path, query: &str, limit: usize) -> Result<Vec<Hit>> {
    Ok(search_with_snippets(dir, query, limit, crate::SearchFilter::default())?.0)
}

/// Rank indexed sessions using their stored previews, without reading source transcripts.
/// Call [`enrich_text_snippets`] after filtering and truncating the displayed hits.
pub fn text_search_indexed(dir: &Path, query: &str, limit: usize) -> Result<Vec<Hit>> {
    text_search_indexed_filtered(dir, query, limit, crate::SearchFilter::default())
}

/// Apply session metadata filters before selecting the best ranked sessions.
pub fn text_search_indexed_filtered(
    dir: &Path,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
) -> Result<Vec<Hit>> {
    let (index, f, searcher) = query_index(dir)?;
    let decisions = std::sync::Arc::new(MetadataDecisions::new(&searcher, &f, filter));
    ranked_search(&index, &f, &searcher, query, limit, filter, decisions)
}

fn query_index(dir: &Path) -> Result<(Index, Fields, tantivy::Searcher)> {
    if !dir.join("meta.json").exists() {
        anyhow::bail!("no full-text index at {}; build it with `cv index`", dir.display());
    }
    // Read-only open: a transient failure here must surface as an error, never as a wiped index.
    // Retry once after a brief backoff if a concurrent writer swapped `meta.json` and GC'd an old
    // segment file mid-open before `index.reader()` registered its snapshot.
    let unusable = || {
        format!(
            "the full-text index at {} is unusable; rebuild it with `cv index`",
            dir.display()
        )
    };
    let try_open = || -> Result<(Index, Fields, tantivy::IndexReader)> {
        let (index, f) = open_existing(dir)?;
        let reader = index.reader()?;
        Ok((index, f, reader))
    };
    let (index, f, reader) = match try_open() {
        Ok(opened) => opened,
        Err(err) if is_transient_open_race(&err) => {
            std::thread::sleep(std::time::Duration::from_millis(10));
            try_open().with_context(unusable)?
        }
        Err(err) => return Err(err).with_context(unusable),
    };
    let searcher = reader.searcher();

    Ok((index, f, searcher))
}

fn is_transient_open_race(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|ioe| ioe.kind() == std::io::ErrorKind::NotFound)
            || {
                let msg = cause.to_string();
                msg.contains("FileDoesNotExist") || msg.contains("No such file or directory")
            }
    })
}

pub(crate) fn search_with_snippets(
    dir: &Path,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
) -> Result<(Vec<Hit>, Option<String>)> {
    let (index, f, searcher) = query_index(dir)?;
    let decisions = std::sync::Arc::new(MetadataDecisions::new(&searcher, &f, filter));
    let mut hits = ranked_search(&index, &f, &searcher, query, limit, filter, decisions)?;
    let note = enrich_snippets(&searcher, &f, query, filter.scope, &mut hits)?;
    Ok((hits, note))
}

/// Search the index plus the live suffix of `refs` it has not seen ([`live`]), as `live` allows
/// ([`LiveRead::Frozen`]: the index alone, the suffix only counted). No index at `dir` is an
/// empty index: every session is unindexed. An index that is there but unusable is an error.
#[cfg(test)]
pub(crate) fn search_suffixed(
    dir: &Path,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    live: LiveRead,
    refs: &[cv_core::SessionRef],
) -> Result<Searched> {
    let refs = refs.to_vec();
    search_suffixed_allowed(dir, query, limit, filter, None, live, move || Ok(refs))
}

pub(crate) fn search_suffixed_allowed<R: AsRef<[cv_core::SessionRef]>>(
    dir: &Path,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    allowed_ids: Option<std::sync::Arc<HashSet<String>>>,
    live: LiveRead,
    discover: impl FnOnce() -> Result<R> + Send + 'static,
) -> Result<Searched> {
    let setup_started = std::time::Instant::now();
    let live_mode = live;
    let indexed = if dir.join("meta.json").exists()
        || (live_mode == LiveRead::Frozen && cv_core::custody::inventory()?.is_empty())
    {
        Some(query_index(dir)?)
    } else {
        None
    };
    // Validate/open first: an unusable index must not trigger expensive discovery.
    let beside = if live_mode == LiveRead::Quick {
        let coverage = Coverage::read(dir);
        let own = indexed.as_ref().map(|(_, f, searcher)| (searcher.clone(), f.clone()));
        live::quick(own, coverage.as_ref(), discover)?.unwrap_or_else(|| {
            let suffix = Suffix {
                no_index: indexed.is_none(),
                coverage,
                ..Default::default()
            };
            (None, suffix, 0)
        })
    } else {
        let refs = discover()?;
        let (live, suffix) = live::read(
            indexed.as_ref().map(|(_, f, searcher)| live::Indexed { searcher, f }),
            refs.as_ref(),
            live_mode,
        )?;
        (live, suffix, refs.as_ref().len())
    };
    let (live, suffix, discovery_sessions) = beside;
    let setup_micros = setup_started.elapsed().as_micros().min(u64::MAX as u128) as u64;

    let eval_started = std::time::Instant::now();
    let examined = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let empty = HashMap::new();
    let shadows = live.as_ref().map_or(&empty, |l| &l.shadows);
    let stats = live::Union(
        indexed.as_ref().map(|(_, _, searcher)| searcher),
        live.as_ref().map(|l| &l.searcher),
    );
    let needs_filter = filtered(filter) || allowed_ids.is_some();
    let live_decisions = live.as_ref().map(|l| {
        std::sync::Arc::new(MetadataDecisions::new_allowed(
            &l.searcher,
            &l.f,
            filter,
            allowed_ids.clone(),
        ))
    });
    // One answer per session: the live meta doc describes a session the suffix read.
    let accept = |decisions: &std::sync::Arc<MetadataDecisions>| {
        needs_filter.then(|| {
            let (own, live, shadows) = (decisions.clone(), live_decisions.clone(), shadows.clone());
            std::sync::Arc::new(move |id: &str| match &live {
                Some(live) if shadows.contains_key(id) => live.resolve(id).map(|d| d.accepted),
                _ => own.resolve(id).map(|d| d.accepted),
            }) as crate::session_collector::SessionFilter
        })
    };
    // Each entry's best candidate and whether it is from the live side.
    let mut ranked: HashMap<String, (crate::session_collector::Candidate, bool)> = HashMap::new();
    let mut keep = |candidate: crate::session_collector::Candidate, is_live: bool| match ranked.get(candidate.entry()) {
        Some((best, _)) if best.score >= candidate.score => {}
        _ => {
            ranked.insert(candidate.entry().to_owned(), (candidate, is_live));
        }
    };
    let indexed_decisions = indexed.as_ref().map(|(_, f, searcher)| {
        std::sync::Arc::new(MetadataDecisions::new_allowed(searcher, f, filter, allowed_ids.clone()))
    });
    let mut matched = Matched::default();
    if let (Some((index, f, searcher)), Some(decisions)) = (&indexed, &indexed_decisions) {
        let parsed = live::without_shadowed(f, parse_text_query(index, f, query, filter.scope)?, shadows);
        let candidates = rank(
            f,
            searcher,
            &*parsed,
            limit,
            filter,
            accept(decisions),
            &stats,
            Some(examined.clone()),
        )?;
        matched.add(f, searcher, &*parsed, filter, accept(decisions), &examined)?;
        for candidate in candidates {
            keep(candidate, false);
        }
    }
    if let (Some(l), Some(decisions)) = (&live, &live_decisions) {
        let parsed = parse_text_query(l.searcher.index(), &l.f, query, filter.scope)?;
        let candidates = rank(
            &l.f,
            &l.searcher,
            &*parsed,
            limit,
            filter,
            accept(decisions),
            &stats,
            Some(examined.clone()),
        )?;
        matched.add(&l.f, &l.searcher, &*parsed, filter, accept(decisions), &examined)?;
        for candidate in candidates {
            keep(candidate, true);
        }
    }
    let agents = matched.agents();
    let total = agents.len();
    let mut ranked: Vec<_> = ranked.into_values().collect();
    ranked.sort_by(|a, b| a.0.cmp(&b.0));
    ranked.truncate(limit);
    let mut hits = Vec::with_capacity(ranked.len());
    for (candidate, is_live) in ranked {
        let described_live = shadows.contains_key(&candidate.id);
        let more_agents = more_agents(&agents, &candidate);
        let mut hit = match (&indexed, &indexed_decisions, &live, &live_decisions) {
            (_, _, Some(l), Some(d)) if is_live => indexed_hit(&l.searcher, &l.f, candidate, d)?,
            (_, _, Some(l), Some(d)) if described_live => {
                meta_hit(&l.searcher, &l.f, candidate.id, candidate.score, d)?
            }
            (Some((_, f, searcher)), Some(d), _, _) => indexed_hit(searcher, f, candidate, d)?,
            _ => unreachable!("a candidate comes from a side that exists"),
        };
        hit.more_agents = Some(more_agents);
        hits.push(hit);
    }
    // Under `--frozen`, never stream live source transcripts to enrich snippets: the index's
    // stored preview answers alone, keeping live transcript parsing strictly zero.
    let (note, snippet_work) = if live_mode == LiveRead::Frozen {
        (
            None,
            SnippetWork {
                sessions_read: 0,
                bytes_read: 0,
                stored_previews_used: hits.len(),
            },
        )
    } else {
        enrich_snippets_counted(
            |id| match (&live, &indexed) {
                (Some(l), _) if shadows.contains_key(id) => source_path(&l.searcher, &l.f, id),
                (_, Some((_, f, searcher))) => source_path(searcher, f, id),
                _ => Err(missing_meta(id).into()),
            },
            query,
            filter.scope,
            &mut hits,
            (live_mode == LiveRead::Quick).then_some(SNIPPET_TIME),
        )?
    };
    let meta_queries = indexed_decisions
        .as_ref()
        .map_or(0, |d| d.metadata_queries.load(std::sync::atomic::Ordering::Relaxed))
        .saturating_add(
            live_decisions
                .as_ref()
                .map_or(0, |d| d.metadata_queries.load(std::sync::atomic::Ordering::Relaxed)),
        );
    let eval_micros = eval_started.elapsed().as_micros().min(u64::MAX as u128) as u64;
    let work = crate::SearchWork {
        basis: crate::SEARCH_WORK_BASIS.to_owned(),
        index_docs_examined: examined
            .load(std::sync::atomic::Ordering::Relaxed)
            .saturating_add(meta_queries as usize),
        stored_previews_used: snippet_work.stored_previews_used,
        discovery_sessions,
        source_sessions_read: suffix.read.saturating_add(snippet_work.sessions_read),
        source_bytes_read: suffix.bytes.saturating_add(snippet_work.bytes_read),
        setup_micros,
        eval_micros,
    };
    Ok(Searched {
        hits,
        total,
        note,
        suffix,
        work,
    })
}

/// What [`search_suffixed`] found: the top hits, how many sessions matched in all, the snippet
/// note, the live suffix's account, and the query's logical read work.
pub(crate) struct Searched {
    pub hits: Vec<Hit>,
    pub total: usize,
    pub note: Option<String>,
    pub suffix: Suffix,
    pub work: crate::SearchWork,
}

fn ranked_search(
    index: &Index,
    f: &Fields,
    searcher: &tantivy::Searcher,
    query: &str,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    decisions: std::sync::Arc<MetadataDecisions>,
) -> Result<Vec<Hit>> {
    let parsed = parse_text_query(index, f, query, filter.scope)?;
    let accept = filtered(filter).then(|| {
        let shared = decisions.clone();
        std::sync::Arc::new(move |id: &str| shared.resolve(id).map(|decision| decision.accepted))
            as crate::session_collector::SessionFilter
    });
    let examined = Default::default();
    Ok(answer(f, searcher, &*parsed, limit, filter, accept, &decisions, &examined)?.0)
}

/// The top `limit` hits of `query` in one index, and how many entries matched in all.
#[allow(clippy::too_many_arguments)]
fn answer(
    f: &Fields,
    searcher: &tantivy::Searcher,
    query: &dyn tantivy::query::Query,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    accept: Option<crate::session_collector::SessionFilter>,
    decisions: &MetadataDecisions,
    examined: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
) -> Result<(Vec<Hit>, usize)> {
    let candidates = rank(
        f,
        searcher,
        query,
        limit,
        filter,
        accept.clone(),
        searcher,
        Some(examined.clone()),
    )?;
    let mut matched = Matched::default();
    matched.add(f, searcher, query, filter, accept, examined)?;
    let agents = matched.agents();
    let hits = candidates
        .into_iter()
        .map(|candidate| {
            let more_agents = more_agents(&agents, &candidate);
            let mut hit = indexed_hit(searcher, f, candidate, decisions)?;
            hit.more_agents = Some(more_agents);
            Ok(hit)
        })
        .collect::<Result<_>>()?;
    Ok((hits, agents.len()))
}

/// Every session and sub-agent a query matches, each sub-agent with the session it is ranked under.
#[derive(Default)]
struct Matched(HashMap<String, Option<String>>);

impl Matched {
    /// Add those `query` matches in `searcher`, by an unscored pass, that `accept` admits.
    fn add(
        &mut self,
        f: &Fields,
        searcher: &tantivy::Searcher,
        query: &dyn tantivy::query::Query,
        filter: crate::SearchFilter<'_>,
        accept: Option<crate::session_collector::SessionFilter>,
        examined: &std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> Result<()> {
        let parent = (!filter.each_agent).then_some(f.parent_id);
        let ids = searcher
            .search(
                query,
                &crate::session_collector::SessionIds::counted(f.id, parent, examined.clone()),
            )
            .context("counting matching sessions")?;
        for (id, root) in ids {
            if !self.0.contains_key(&id) && accept.as_ref().map_or(Ok(true), |accept| accept(&id))? {
                self.0.insert(id, root);
            }
        }
        Ok(())
    }

    /// The entries they make, each with how many sub-agents matched in it.
    fn agents(&self) -> HashMap<&str, usize> {
        let mut entries = HashMap::new();
        for (id, root) in &self.0 {
            *entries.entry(root.as_deref().unwrap_or(id)).or_default() += usize::from(root.is_some());
        }
        entries
    }
}

/// How many sub-agents matched in `candidate`'s entry beside itself.
fn more_agents(agents: &HashMap<&str, usize>, candidate: &crate::session_collector::Candidate) -> usize {
    let all = agents.get(candidate.entry()).copied().unwrap_or(0);
    all.saturating_sub(usize::from(candidate.root.is_some()))
}

/// Whether a filter needs each session's metadata before ranking.
fn filtered(filter: crate::SearchFilter<'_>) -> bool {
    filter.harness.is_some() || filter.cwd.is_some()
}

/// The top `limit` entries `query` matches in `searcher`: a session with its sub-agents, or each on
/// its own ([`crate::SearchFilter::each_agent`]). An entry ranks as its best chunk under BM25 with the corpus statistics `stats` supplies (the searcher's own, or the index and the live
/// suffix together), admitted by `accept` when given.
#[allow(clippy::too_many_arguments)]
fn rank(
    f: &Fields,
    searcher: &tantivy::Searcher,
    query: &dyn tantivy::query::Query,
    limit: usize,
    filter: crate::SearchFilter<'_>,
    accept: Option<crate::session_collector::SessionFilter>,
    stats: &dyn tantivy::query::Bm25StatisticsProvider,
    examined: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
) -> Result<Vec<crate::session_collector::Candidate>> {
    // Collect sessions rather than chunks. Each segment's top `limit` sessions contains every
    // possible global winner, even when one session has arbitrarily many matching chunks.
    let mut collector = crate::session_collector::TopSessions::new(f.id, limit);
    // Resumed chunks can retain older labels/cwd: filter the same current meta doc that
    // describes the returned hit.
    collector.filter = accept;
    collector.parent = (!filter.each_agent).then_some(f.parent_id);
    collector.examined = examined;
    searcher
        .search_with_statistics_provider(query, &collector, stats)
        .context("running search")
}

/// A ranked candidate as a hit, described by its session's meta doc in `searcher`.
fn indexed_hit(
    searcher: &tantivy::Searcher,
    f: &Fields,
    candidate: crate::session_collector::Candidate,
    decisions: &MetadataDecisions,
) -> Result<Hit> {
    let (score, id) = (candidate.score, candidate.id);
    decisions
        .stored_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let head: crate::session_collector::StoredHead<2> =
        searcher.doc(candidate.addr).context("loading stored doc header")?;
    let load_candidate = || -> Result<TantivyDocument> {
        #[cfg(test)]
        decisions
            .observed
            .winner_body_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        searcher.doc(candidate.addr).context("loading stored doc")
    };
    // A meta winner is its own metadata; a body winner reads its session's meta document.
    let is_meta = head
        .value(f.kind)
        .with_context(|| {
            format!("search index document of {id} carries no kind; rebuild it with `cv index --rebuild`")
        })?
        .as_str()
        == Some(KIND_META);
    decisions
        .stored_reads
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let doc = if is_meta {
        load_candidate()?
    } else {
        let address = match decisions.cached(&id) {
            Some(decision) => {
                #[cfg(test)]
                decisions
                    .observed
                    .winner_metadata_reads
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                decision.address
            }
            None => {
                decisions
                    .metadata_queries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                meta_addr(searcher, f, &id)?.ok_or_else(|| missing_meta(&id))?
            }
        };
        searcher.doc(address).context("reading search metadata")?
    };
    Ok(hit_of(&doc, f, id, score))
}

/// Session `id`'s hit at `score`, described by its meta doc in `searcher` (the live suffix's
/// current description of a session whose older chunks ranked it).
fn meta_hit(
    searcher: &tantivy::Searcher,
    f: &Fields,
    id: String,
    score: f32,
    decisions: &MetadataDecisions,
) -> Result<Hit> {
    let address = match decisions.cached(&id) {
        Some(decision) => decision.address,
        None => meta_addr(searcher, f, &id)?.ok_or_else(|| missing_meta(&id))?,
    };
    let doc: TantivyDocument = searcher.doc(address).context("reading search metadata")?;
    Ok(hit_of(&doc, f, id, score))
}

fn hit_of(doc: &TantivyDocument, f: &Fields, id: String, score: f32) -> Hit {
    let get_str =
        |field: Field| -> Option<String> { doc.get_first(field).and_then(|v| v.as_str()).map(|s| s.to_string()) };
    let key = cv_core::SessionKey::split_selector(&id);
    Hit {
        session_key: key.map(|_| id.clone()),
        id: key.map_or(id.as_str(), |(native, _)| native).to_owned(),
        harness: get_str(f.harness).unwrap_or_default(),
        cwd: get_str(f.cwd),
        title: get_str(f.title),
        created_at: doc.get_first(f.created_at).and_then(|v| v.as_i64()),
        updated_at: doc.get_first(f.updated_at).and_then(|v| v.as_i64()),
        score,
        snippet: get_str(f.preview).unwrap_or_default(),
        parent_id: get_str(f.parent_id),
        agent_id: get_str(f.agent_id),
        workflow: get_str(f.workflow),
        more_agents: None,
        session: None,
    }
}

/// Positive boolean structure over `query_terms` indices used by [`snippet_ready`]:
/// conjunctive clauses (`All`) require every required branch to have a complete excerpt before
/// stopping early when `0` is still pending, while disjunctive clauses (`Any`) are satisfied as
/// soon as any branch has a complete excerpt.
#[derive(Clone, Debug)]
enum ClauseExpr {
    Empty,
    Term(usize),
    All(Vec<ClauseExpr>),
    Any(Vec<ClauseExpr>),
}

impl ClauseExpr {
    fn is_ready(&self, complete: &impl Fn(usize) -> bool) -> bool {
        match self {
            Self::Empty => false,
            Self::Term(idx) => complete(*idx),
            Self::All(items) => !items.is_empty() && items.iter().all(|c| c.is_ready(complete)),
            Self::Any(items) => items.iter().any(|c| c.is_ready(complete)),
        }
    }
}

/// Whether [`live_snippet`] has already materialized a complete snippet window and can stop
/// streaming: immediately once the primary anchor (`0`) has its full trail, or once every
/// conjunctive clause in `clauses` has at least one complete positive branch (so absent `OR`
/// branches never force an EOF scan while nested `(a OR b)` inside `rare_primary (a OR b)` still
/// waits for `rare_primary`), or `matcher.done()` when no positive terms exist.
fn snippet_ready(matcher: &cv_core::scan::Matcher, terms_len: usize, clauses: &ClauseExpr) -> bool {
    const EXCERPT_TRAIL: usize = 120;
    if matcher.done() {
        return true;
    }
    if terms_len == 0 {
        return false;
    }
    let complete = |i: usize| {
        matcher
            .excerpt_of(i)
            .is_some_and(|e| e.text.len() >= e.at + e.len + EXCERPT_TRAIL)
    };
    complete(0) || clauses.is_ready(&complete)
}

/// Generate a snippet for a hit by re-reading **just that one session** (streamed), finding the
/// first query term, and windowing around it — instead of keeping a stored copy of every body.
///
/// Streams under [`Demand::with_spans`] into a [`cv_core::scan::Matcher`], which matches the whole
/// projection in pieces and keeps only a window, so a session fronted by a giant record (a 700 MB
/// tool dump) costs its read, not its size in memory; the read stops once a complete snippet
/// excerpt is ready (including when satisfied branches of an `OR` query match).
/// The snippet is the first term (in query order) that occurs anywhere, else the head.
#[cfg(test)]
fn live_snippet(path: &str, id: &str, harness: &str, query: &str, scope: crate::Scope) -> Result<String> {
    Ok(live_snippet_counted(path, id, harness, query, scope)?.0)
}

fn live_snippet_counted(
    path: &str,
    id: &str,
    harness: &str,
    query: &str,
    scope: crate::Scope,
) -> Result<(String, u64)> {
    use cv_core::projection::Searchable;
    use cv_core::scan::Matcher;
    use cv_core::{Block, Demand, Flow, Message, MessageSink, SessionRef};
    let h = cv_core::Harness::parse(harness).with_context(|| format!("unknown harness {harness:?}"))?;
    let sref = SessionRef {
        cwd: None,
        title: None,
        created_at: None,
        updated_at: None,
        message_count: None,
        ..SessionRef::new(
            cv_core::SessionKey::split_selector(id).map_or(id, |(native, _)| native),
            h,
            PathBuf::from(path),
        )
    };

    let (sref, adapter) = if path.ends_with(".pack.zst") || !Path::new(path).exists() {
        let backing = cv_core::custody::inventory()?
            .into_iter()
            .find(|b| b.reference.id == id)
            .context("session source unavailable")?;
        (
            backing.reference.clone(),
            Box::new(backing) as Box<dyn cv_core::Adapter>,
        )
    } else {
        (
            sref,
            cv_core::harness::for_harness(h).with_context(|| format!("no adapter for {harness}"))?,
        )
    };

    struct Acc {
        matcher: Matcher,
        terms_len: usize,
        clauses: ClauseExpr,
        resolver: cv_core::Resolver,
        bytes_read: u64,
        error: Option<anyhow::Error>,
        failed: bool,
        scope: crate::Scope,
        copied_before: Option<chrono::DateTime<chrono::Utc>>,
    }
    impl Acc {
        fn ready(&self) -> bool {
            snippet_ready(&self.matcher, self.terms_len, &self.clauses)
        }
        fn push_str(&mut self, s: &str) {
            self.bytes_read = self.bytes_read.saturating_add(s.len() as u64);
            self.matcher.push(s);
        }
        fn feed_text(&mut self, text: &cv_core::Text) -> Result<()> {
            let matcher = &mut self.matcher;
            let bytes_read = &mut self.bytes_read;
            let terms_len = self.terms_len;
            let clauses = &self.clauses;
            cv_core::stream::stopped(text.try_for_each_chunk(&self.resolver, 4096, |part| {
                *bytes_read = bytes_read.saturating_add(part.len() as u64);
                matcher.push(part);
                if snippet_ready(matcher, terms_len, clauses) {
                    Err(cv_core::stream::Stop.into())
                } else {
                    Ok(())
                }
            }))
            .map(|_| ())
        }
        fn block(&mut self, b: &Block) -> Result<()> {
            let none = &mut || Ok(());
            match b {
                Block::Text { text, .. } | Block::Thinking { text, .. } => {
                    self.feed_text(text)?;
                    self.push_str("\n");
                }
                Block::ToolUse { name, input, .. } => {
                    self.push_str(name);
                    self.push_str(" ");
                    let before = self.matcher.held();
                    self.matcher.json(input, none)?;
                    self.bytes_read = self
                        .bytes_read
                        .saturating_add(self.matcher.held().saturating_sub(before).max(2) as u64);
                    self.push_str("\n");
                }
                Block::ToolResult { content, .. } => {
                    self.feed_text(content)?;
                    self.push_str("\n");
                    if !self.ready() {
                        if let Some(p) = b.persisted_output_path() {
                            let matcher = &mut self.matcher;
                            let bytes_read = &mut self.bytes_read;
                            let terms_len = self.terms_len;
                            let clauses = &self.clauses;
                            let read = cv_core::stream::stopped(cv_core::lazy::read_pieces_checked(
                                std::path::Path::new(p),
                                64 * 1024,
                                |piece| {
                                    *bytes_read = bytes_read.saturating_add(piece.len() as u64);
                                    matcher.push(piece);
                                    if snippet_ready(matcher, terms_len, clauses) {
                                        Err(cv_core::stream::Stop.into())
                                    } else {
                                        Ok(())
                                    }
                                },
                            ))?;
                            match read {
                                Some(cv_core::lazy::PersistedHead::Text(_)) => self.push_str("\n"),
                                Some(head) => {
                                    if let Some(note) = head.indexed_text(p) {
                                        self.push_str(&note);
                                        self.push_str("\n");
                                    }
                                }
                                None => {}
                            }
                        }
                    }
                }
                Block::File { path, source, .. } => {
                    if let Some(p) = path.as_deref().or(source.as_deref()) {
                        self.push_str(p);
                        self.push_str("\n");
                    }
                }
                Block::Image { .. } | Block::Opaque { .. } => {}
            }
            Ok(())
        }
    }
    impl MessageSink for Acc {
        fn tier(&self) -> cv_core::Tier {
            cv_core::Tier::Facts
        }
        fn take_error(&mut self) -> Option<anyhow::Error> {
            self.failed |= self.error.is_some();
            self.error.take().or_else(|| {
                self.failed
                    .then(|| anyhow::anyhow!("snippet projection previously failed"))
            })
        }
        fn message(&mut self, m: Message) -> Flow {
            if self.failed || self.error.is_some() {
                return Flow::Stop;
            }
            // The snippet comes from the text the hit matched in: this scope, this session's own turns.
            let copied = matches!((m.timestamp, self.copied_before), (Some(at), Some(before)) if at < before);
            if copied || !self.scope.holds(m.kind) {
                return Flow::Continue;
            }
            for b in &m.content {
                if self.ready() {
                    break;
                }
                if let Err(error) = self.block(b) {
                    self.error = Some(error);
                    return Flow::Stop;
                }
            }
            if self.ready() {
                Flow::Stop
            } else {
                Flow::Continue
            }
        }
    }
    let (terms, clauses) = parse_query_clauses(query);
    let terms_len = terms.len();
    let mut acc = Acc {
        matcher: Matcher::new(terms, terms_len),
        terms_len,
        clauses,
        resolver: cv_core::Resolver::new(Some(PathBuf::from(path))),
        bytes_read: 0,
        error: None,
        failed: false,
        scope,
        copied_before: adapter.copied_before(&sref, &mut cv_core::stream::Discard),
    };
    cv_core::stream::stream_counted(
        &*adapter,
        &sref,
        &Demand::LEAN.with_spans(),
        &mut acc,
        cv_core::stream::Pass::RECORD,
    )?;
    let bytes_read = acc.bytes_read;
    let head = acc.matcher.finish();
    let snippet = match (0..terms_len).find_map(|i| acc.matcher.excerpt_of(i)) {
        Some(e) => window(&e.text, e.at, e.len),
        None => self::head(&head.text, 200),
    };
    Ok((snippet, bytes_read))
}

/// Window the body around the first matching query term; fall back to a head if nothing matches:
/// what [`live_snippet`] computes from its stream, over a whole body.
#[cfg(test)]
fn make_snippet(body: &str, query: &str) -> String {
    let lc = body.to_lowercase();
    for term in query_terms(query) {
        if let Some(pos) = lc.find(&term) {
            let source = cv_core::scan::lowercase_source_range(body, pos..pos + term.len());
            return window(body, source.start, source.len());
        }
    }
    head(body, 200)
}

const SNIPPET_TEXT_FIELDS: &[&str] = &["title", "body", "context"];

fn take_quoted(query: &str, open_quote: usize) -> (String, usize) {
    let mut out = String::new();
    let mut escaped = false;
    for (off, ch) in query[open_quote + 1..].char_indices() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return (out, open_quote + 1 + off + 1);
        } else {
            out.push(ch);
        }
    }
    (out, query.len())
}

fn take_group(query: &str, open_paren: usize) -> (&str, usize) {
    let mut depth = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    for (off, ch) in query[open_paren..].char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return (&query[open_paren + 1..open_paren + off], open_paren + off + 1);
                }
            }
            _ => {}
        }
    }
    (&query[open_paren + 1..], query.len())
}

fn skip_clause_value(query: &str, start: usize) -> usize {
    let bytes = query.as_bytes();
    if start >= bytes.len() {
        return query.len();
    }
    if bytes[start] == b'"' {
        return take_quoted(query, start).1;
    }
    if bytes[start] == b'(' {
        return take_group(query, start).1;
    }
    let mut i = start;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b'"') {
        i += 1;
    }
    if query[start..i].ends_with(':') && i < bytes.len() && matches!(bytes[i], b'"' | b'(') {
        return skip_clause_value(query, i);
    }
    i
}

fn push_normalized_words_expr(raw: &str, out: &mut Vec<String>) -> Option<ClauseExpr> {
    let mut terms = Vec::new();
    for part in raw.split_whitespace() {
        let norm = part.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if !norm.is_empty() {
            let idx = out.len();
            out.push(norm);
            terms.push(ClauseExpr::Term(idx));
        }
    }
    match terms.len() {
        0 => None,
        1 => terms.pop(),
        _ => Some(ClauseExpr::All(terms)),
    }
}

/// The positive, matchable content terms of a tantivy query:
/// - Drops negated clauses (`-term`, `-"phrase"`, `-(...)`, `NOT <term>`, `NOT (...)`) completely so
///   negated terms are never targeted or highlighted as matches.
/// - Extracts positive term values from content text fields (`title:foo` → `foo`, `body:bar` → `bar`,
///   `context:qux` → `qux`, including quoted/parenthesized field values).
/// - Drops non-content metadata filter fields (`harness:...`, `cwd:...`, `id:...`, `path:...`, etc.)
///   and boolean operators (`AND`, `OR`, `NOT`).
pub fn query_terms(query: &str) -> Vec<String> {
    parse_query_clauses(query).0
}

fn parse_query_clauses(query: &str) -> (Vec<String>, ClauseExpr) {
    let mut out = Vec::new();
    let expr = parse_clause_group(query, &mut out).unwrap_or(ClauseExpr::Empty);
    (out, expr)
}

fn parse_clause_group(query: &str, out: &mut Vec<String>) -> Option<ClauseExpr> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Op {
        And,
        Or,
    }
    let mut conjuncts: Vec<ClauseExpr> = Vec::new();
    let mut pending_op = Op::And;
    let mut push_item = |expr: Option<ClauseExpr>, pending_op: &mut Op| {
        if let Some(expr) = expr {
            if *pending_op == Op::Or && !conjuncts.is_empty() {
                let prev = conjuncts.pop().expect("non-empty conjuncts");
                let merged = match prev {
                    ClauseExpr::Any(mut items) => {
                        items.push(expr);
                        ClauseExpr::Any(items)
                    }
                    other => ClauseExpr::Any(vec![other, expr]),
                };
                conjuncts.push(merged);
            } else {
                conjuncts.push(expr);
            }
            *pending_op = Op::And;
        }
    };

    let bytes = query.as_bytes();
    let mut i = 0;
    let mut negate_next = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b')' {
            i += 1;
            continue;
        }
        if bytes[i] == b'"' {
            let (phrase, next) = take_quoted(query, i);
            i = next;
            if !negate_next {
                push_item(push_normalized_words_expr(&phrase, out), &mut pending_op);
            } else {
                pending_op = Op::And;
            }
            negate_next = false;
            continue;
        }
        if bytes[i] == b'(' {
            let (inner, next) = take_group(query, i);
            i = next;
            if !negate_next {
                push_item(parse_clause_group(inner, out), &mut pending_op);
            } else {
                pending_op = Op::And;
            }
            negate_next = false;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
            i = skip_clause_value(query, i + 1);
            negate_next = false;
            pending_op = Op::And;
            continue;
        }
        if bytes[i] == b'+' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'"' | b'(') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'(' | b')' | b'"') {
            i += 1;
        }
        let tok = &query[start..i];
        if tok == "NOT" {
            negate_next = true;
            continue;
        }
        if tok == "OR" {
            if !negate_next {
                pending_op = Op::Or;
            }
            negate_next = false;
            continue;
        }
        if tok == "AND" {
            pending_op = Op::And;
            negate_next = false;
            continue;
        }
        let body = tok.strip_prefix('+').unwrap_or(tok);
        if let Some((field, "")) = body.split_once(':') {
            if i < bytes.len() && matches!(bytes[i], b'"' | b'(') {
                let is_schema = QUERYABLE_TEXT_FIELDS.contains(&field) || QUERYABLE_I64_FIELDS.contains(&field);
                let is_content = SNIPPET_TEXT_FIELDS.contains(&field);
                if bytes[i] == b'"' {
                    let (phrase, next) = take_quoted(query, i);
                    i = next;
                    if !negate_next && (!is_schema || is_content) {
                        push_item(push_normalized_words_expr(&phrase, out), &mut pending_op);
                    } else if negate_next {
                        pending_op = Op::And;
                    }
                } else {
                    let (inner, next) = take_group(query, i);
                    i = next;
                    if !negate_next && (!is_schema || is_content) {
                        push_item(parse_clause_group(inner, out), &mut pending_op);
                    } else if negate_next {
                        pending_op = Op::And;
                    }
                }
                negate_next = false;
                continue;
            }
        }
        if negate_next {
            negate_next = false;
            pending_op = Op::And;
            continue;
        }
        if is_schema_field_spec(body) {
            let (field, rest) = body.split_once(':').expect("schema field spec has ':'");
            if SNIPPET_TEXT_FIELDS.contains(&field) {
                // Strip optional boost (`^2.0`) or fuzzy (`~1`) suffix on fielded term values.
                let clean = rest.split(['^', '~']).next().unwrap_or(rest);
                push_item(push_normalized_words_expr(clean, out), &mut pending_op);
            }
            continue;
        }
        push_item(push_normalized_words_expr(body, out), &mut pending_op);
    }

    match conjuncts.len() {
        0 => None,
        1 => conjuncts.pop(),
        _ => Some(ClauseExpr::All(conjuncts)),
    }
}

fn window(body: &str, pos: usize, len: usize) -> String {
    let start = floor_char(body, pos.saturating_sub(40));
    let end = ceil_char(body, (pos + len + 80).min(body.len()));
    let s = &body[start..end];
    let s = s.replace('\n', " ");
    if s.chars().count() > 200 {
        let t: String = s.chars().take(199).collect();
        format!("{t}…")
    } else {
        s
    }
}

fn head(s: &str, max_chars: usize) -> String {
    let t: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        format!("{t}…")
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    /// The git keys a commit's summary line and a branch-creating command give.
    #[test]
    fn git_facets_parse_commit_summaries_and_created_branches() {
        assert_eq!(commit_summary("[main 1a2b3c4] fix"), Some((Some("main"), "1a2b3c4")));
        assert_eq!(
            commit_summary("noise\n[feat/x (root-commit) 0123456789ab] init"),
            Some((Some("feat/x"), "0123456789ab"))
        );
        assert_eq!(commit_summary("[detached HEAD 1a2b3c4] wip"), Some((None, "1a2b3c4")));
        assert_eq!(commit_summary("[warn] not a commit"), None);
        assert_eq!(commit_summary("[abcdef1]"), None, "a SHA alone names no commit line");
        let words = |c: &'static str| c.split_whitespace().collect::<Vec<_>>();
        assert_eq!(branches_named(&words("git checkout -b topic")), ["topic"]);
        assert_eq!(branches_named(&words("git switch -c topic")), ["topic"]);
        assert_eq!(branches_named(&words("git branch topic")), ["topic"]);
        assert!(branches_named(&words("git branch -d topic")).is_empty());
        assert!(branches_named(&words("git checkout main")).is_empty());
        assert_eq!(
            branches_named(&words(
                "git status && git -C /tmp/wt -c commit.gpgsign=false checkout -b feat/otter"
            )),
            ["feat/otter"]
        );
        assert_eq!(
            branches_named(&words("echo hi ; /usr/bin/git -C dir --no-pager switch -c feat/heron")),
            ["feat/heron"]
        );
        assert!(branches_named(&words("git branch && echo not_a_branch")).is_empty());
        let mut out = String::new();
        git_facets_of(Some("HEAD"), Some("0123456789abcdef0123456789abcdef01234567"), &mut out);
        assert_eq!(out, "0123456 0123456789abcdef0123456789abcdef01234567 ");

        // #tooth `facets_of` unwraps `-lc`/`-c` only on real shells (`sh|bash|zsh|dash|ksh`), never
        // on `git -c k=v` or `python3 -c`, and `input_text` caps `Json::Source` fields at 4 KiB.
        let r = cv_core::Resolver::new(None);
        let check_facets = |cmd: &str| {
            let mut f = String::new();
            let block = cv_core::Block::ToolUse {
                id: "t1".into(),
                name: "Bash".into(),
                input: serde_json::json!({"command": cmd}).into(),
                namespace: None,
                extensions: Default::default(),
            };
            facets_of(&r, &[block], &mut f);
            f
        };
        let git_f = check_facets("git -c commit.gpgsign=false -C /repo commit -m 'msg'");
        assert!(git_f.contains(" git ") && git_f.contains(" commit "), "{git_f}");
        let py_f = check_facets("python3 -c 'import sys; print(1)'");
        assert!(py_f.contains(" python3 ") && !py_f.contains(" import "), "{py_f}");
        let sh_f = check_facets("/bin/zsh -lc 'cargo clippy --workspace'");
        assert!(sh_f.contains(" cargo ") && sh_f.contains(" clippy "), "{sh_f}");

        let tmp = tmpdir();
        let src_file = tmp.join("heredoc.json");
        let giant_cmd = format!("cargo test <<'EOF'\n{}\nEOF", "x".repeat(128 * 1024));
        let raw_json = serde_json::to_vec(&serde_json::json!({"command": giant_cmd})).unwrap();
        std::fs::write(&src_file, &raw_json).unwrap();
        let lazy_input = cv_core::Json::source(&src_file, 0, raw_json.len() as u64).unwrap();
        let prefix = input_text(&r, &lazy_input, "command").unwrap();
        assert_eq!(prefix.len(), INPUT_TEXT_PREFIX as usize);
        assert!(prefix.starts_with("cargo test"));
    }

    use super::*;

    fn ingest_job(r: cv_core::SessionRef) -> Job {
        let source = cv_core::source::Probe::default().snapshot(&r);
        let (mtime, size) = sig(source.primary);
        Job {
            backing: None,
            r,
            mtime,
            size,
            fts: true,
            events: true,
            existing: false,
            grew: false,
            source,
            dependencies_fresh: true,
            prov: Default::default(),
            mark: None,
            mark_loaded: false,
            decoded: None,
            appended: None,
        }
    }

    #[test]
    fn optional_metadata_failure_is_named_and_retried_after_repair() {
        let world = cv_testkit::World::in_process("metadata-failure", cv_core::env::Env::enter_isolated);
        let dir = world.base.join("index");
        assert!(probe_indexed_sigs(&dir).is_none());
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), "{broken").unwrap();
        assert!(probe_indexed_sigs(&dir).is_none());
        assert!(!cv_core::env::warn_once("search metadata", "already reported"));
        std::fs::remove_file(dir.join("meta.json")).unwrap();
        let (index, _) = open_or_create(&dir).unwrap();
        drop(index);
        assert!(probe_indexed_sigs(&dir).is_some());
    }

    /// The baseline `r`'s documents carry, when their pass was certified.
    fn record_of(dir: &Path, r: &cv_core::SessionRef) -> Option<cv_core::source::Baseline> {
        let (index, f) = open_existing(dir).unwrap();
        let indexed = read_indexed_metadata(&index, &f, true).unwrap();
        indexed.records.get(r).map(|record| record.baseline.clone())
    }

    /// Rewrite the record on session `id`'s meta doc.
    fn edit_record(dir: &Path, id: &str, edit: impl FnOnce(&mut serde_json::Value)) {
        let (index, f) = open_or_create(dir).unwrap();
        let searcher = index.reader().unwrap().searcher();
        let addr = read_meta_addr(&searcher, &f, id);
        let old: TantivyDocument = searcher.doc(addr).unwrap();
        let mut record = serde_json::from_str(old.get_first(f.record).unwrap().as_str().unwrap()).unwrap();
        edit(&mut record);
        let mut new = TantivyDocument::default();
        for (field, value) in old.field_values() {
            match (value.as_str(), value.as_i64()) {
                _ if field == f.record => new.add_text(field, record.to_string()),
                (Some(text), _) => new.add_text(field, text),
                (_, Some(number)) => new.add_i64(field, number),
                _ => unreachable!("a stored field is text or a number"),
            }
        }
        let key = old.get_first(f.id).unwrap().as_str().unwrap().to_owned();
        let writer = &mut open_writer(&index, 15_000_000).unwrap();
        let meta = tantivy::query::BooleanQuery::intersection(vec![
            Box::new(kind_query(&f, KIND_META)),
            Box::new(tantivy::query::TermQuery::new(
                Term::from_field_text(f.id, &key),
                Default::default(),
            )),
        ]);
        writer.delete_query(Box::new(meta)).unwrap();
        writer.add_document(new).unwrap();
        writer.commit().unwrap();
    }

    fn read_meta_addr(searcher: &tantivy::Searcher, f: &Fields, id: &str) -> tantivy::DocAddress {
        let metas = searcher
            .search(&kind_query(f, KIND_META), &tantivy::collector::DocSetCollector)
            .unwrap();
        let named = |addr: &tantivy::DocAddress| {
            let doc: TantivyDocument = searcher.doc(*addr).unwrap();
            doc.get_first(f.native_id).unwrap().as_str() == Some(id)
        };
        metas.into_iter().find(named).unwrap()
    }

    #[test]
    fn searcher_explicit_index_filters_aliases_before_ranking() {
        let world = cv_testkit::World::in_process("searcher-index", cv_core::env::Env::enter_isolated);
        let dir = world.base.join("chosen-index");
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        for (id, harness) in [("a", "codex"), ("b", "claude"), ("c", "claude")] {
            writer
                .add_document(tantivy::doc!(f.id => id, f.kind => KIND_BODY, f.harness => harness, f.body => "needle"))
                .unwrap();
            writer
                .add_document(tantivy::doc!(f.id => id, f.kind => KIND_META, f.harness => harness, f.path => format!("/gone/{id}")))
                .unwrap();
        }
        writer.commit().unwrap();
        let found = crate::Searcher
            .search_in(
                &dir,
                "needle",
                crate::SearchFilter {
                    harness: Some("CC"),
                    ..Default::default()
                },
                2,
                crate::Source::Index,
                None,
            )
            .unwrap();
        assert_eq!(found.hits.iter().map(|h| h.id.as_str()).collect::<Vec<_>>(), ["b", "c"]);
    }

    #[test]
    fn empty_index_identity_is_repaired_once_across_concurrent_readers() {
        let world = cv_testkit::World::in_process("empty-index-identity", cv_core::env::Env::enter_isolated);
        let dir = world.base.join("index");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("cv-index-id"), "  ").unwrap();
        let identities = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..4).map(|_| scope.spawn(|| source_consumer(&dir).unwrap())).collect();
            readers.into_iter().map(|r| r.join().unwrap()).collect::<Vec<_>>()
        });
        assert!(identities.iter().all(|id| id == &identities[0]));
        assert!(uuid::Uuid::parse_str(identities[0].strip_prefix("fts:").unwrap()).is_ok());
        assert_eq!(source_consumer(&dir).unwrap(), identities[0]);
    }

    /// The live suffix a search reads beside the index holds a private index in a temporary
    /// directory: its heap is the writer's arena, not what the unindexed sessions hold. The sweep
    /// fixture, unindexed, searched with the default read, which takes all four giant sessions.
    #[cfg(feature = "probe-heap")]
    #[test]
    #[ignore = "explicit synthetic CV_SWEEP_INPUT_PROBE and CV_SWEEP_INPUT_BYTES, one isolated process"]
    fn production_live_suffix_heap_probe() {
        let _home = IsolatedHome::new();
        let fixture = std::fs::canonicalize(std::env::var_os("CV_SWEEP_INPUT_PROBE").unwrap()).unwrap();
        let len = std::fs::metadata(&fixture).unwrap().len();
        let refs: Vec<_> = (0..4)
            .map(|n| cv_core::SessionRef::new(format!("large{n}"), cv_core::Harness::Claude, &fixture))
            .collect();
        let dir = tmpdir();
        let baseline = cv_testkit::heap::begin();
        let started = std::time::Instant::now();
        let Searched { hits, suffix, .. } = search_suffixed(
            &dir.join("absent"),
            "Inspect",
            10,
            crate::SearchFilter::default(),
            LiveRead::All,
            &refs,
        )
        .unwrap();
        let wall = started.elapsed().as_secs_f64();
        let heap = cv_testkit::heap::end(baseline);
        assert_eq!((hits.len(), suffix.read, suffix.cut), (4, 4, 0));
        assert_eq!((suffix.bytes, suffix.cut_bytes), (4 * len, 0));
        // Four 100 MB sessions: the writer's arena and the admitted documents, flushed to disk.
        assert!(
            heap.peak_above_baseline_bytes < 384 * 1024 * 1024,
            "{}",
            heap.peak_above_baseline_bytes
        );
        eprintln!(
            "{}",
            serde_json::json!({"session_bytes":len,"read":suffix.read,"cut":suffix.cut,"wall_s":wall,
                "peak_heap":heap.peak_above_baseline_bytes})
        );
    }

    #[cfg(feature = "probe-heap")]
    #[test]
    #[ignore = "explicit synthetic CV_SWEEP_INPUT_PROBE and CV_SWEEP_INPUT_BYTES, one isolated process"]
    fn production_sweep_heap_probe() {
        assert_eq!(CHUNK_BYTES, 4 * 1024 * 1024);
        let home = IsolatedHome::new();
        let fixture = std::fs::canonicalize(std::env::var_os("CV_SWEEP_INPUT_PROBE").unwrap()).unwrap();
        let input_bytes: usize = std::env::var("CV_SWEEP_INPUT_BYTES").unwrap().parse().unwrap();
        let copies: usize = std::env::var("CV_SWEEP_COPIES")
            .unwrap_or_else(|_| "4".into())
            .parse()
            .unwrap();
        let small: usize = std::env::var("CV_SWEEP_SMALL")
            .unwrap_or_else(|_| "32".into())
            .parse()
            .unwrap();
        assert!((1..=16).contains(&copies));
        assert!(small <= 1000);
        let mut refs = Vec::new();
        for n in 0..copies {
            refs.push(cv_core::SessionRef::new(
                format!("large{n}"),
                cv_core::Harness::Claude,
                &fixture,
            ));
        }
        for n in 0..small {
            let id = format!("small{n}");
            let path = home.home.join(format!("{id}.jsonl"));
            let line = serde_json::json!({"type":"user", "sessionId":id, "uuid":"u",
                "message":{"role":"user", "content":format!("zqsmall{n} small session")}});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            refs.push(cv_core::SessionRef::new(id, cv_core::Harness::Claude, path));
        }
        let dir = tmpdir();
        let baseline = cv_testkit::heap::begin();
        let started = std::time::Instant::now();
        let result = sweep(&dir, refs.clone(), false).unwrap();
        let wall = started.elapsed().as_secs_f64();
        let heap = cv_testkit::heap::end(baseline);
        assert_eq!((result.changed, result.errors), (refs.len(), 0));
        assert_eq!(result.observed.admission.charged_bytes, 0);
        let bounded = std::env::var_os("CV_SWEEP_COMPARE_UNBOUNDED").is_none();
        if bounded {
            assert!(
                result.observed.admission.peak_charged_bytes
                    <= crate::ingest::DOCUMENT_BYTES.max(result.observed.admission.largest_document_bytes)
            );
        }
        // This is a scoped composed-path ceiling, not a universal RSS promise. Four concurrent
        // synthetic giant Source inputs include raw queues, working buffers, tokenizers and arenas.
        if copies == 4 && bounded {
            assert!(heap.peak_above_baseline_bytes < 384 * 1024 * 1024);
        }
        let hits = text_search(&dir, "Inspect", copies + 10).unwrap();
        assert_eq!(hits.len(), copies);
        for (n, r) in refs.iter().enumerate() {
            assert!(!cv_core::events::needs_ingest(r));
            assert!(cv_core::catalog::AffordanceTable::load().counts(r).is_some());
            if n < copies {
                let events = cv_core::events::events_for("claude", &r.id, None).unwrap();
                assert_eq!(events.len(), 1);
                assert_eq!(events[0].target.as_deref(), Some("/perf/a.rs"));
            } else {
                let hits = text_search(&dir, &format!("zqsmall{}", n - copies), 10).unwrap();
                assert_eq!(hits.len(), 1);
                assert_eq!(hits[0].id, r.id);
            }
        }
        if std::env::var_os("CV_SWEEP_HASH_BODY").is_some() {
            let prefix = b"Inspect the file\nEdit {\"file_path\":\"/perf/a.rs\",\"content\":\"";
            let suffix = b"\",\"metadata\":{\"n\":3,\"flag\":true}}\n";
            let mut expected = body_hash(0xcbf29ce484222325, prefix);
            let x = [b'x'; 4096];
            for _ in 0..input_bytes / x.len() {
                expected = body_hash(expected, &x);
            }
            expected = body_hash(expected, &x[..input_bytes % x.len()]);
            expected = body_hash(expected, suffix);
            // Documents are keyed by the composite session selector.
            for large in refs.iter().take(copies) {
                let body = &result.observed.bodies[&large.session_selector()];
                assert_eq!(body.bytes, prefix.len() + input_bytes + suffix.len());
                assert_eq!(body.hash, expected);
            }
        }
        let repeat_started = std::time::Instant::now();
        let unchanged = sweep(&dir, refs, false).unwrap();
        assert_eq!(
            (
                unchanged.changed,
                unchanged.errors,
                unchanged.observed.admission.peak_charged_bytes
            ),
            (0, 0, 0)
        );
        eprintln!(
            "{}",
            serde_json::json!({"input_bytes":input_bytes,"physical_bytes":std::fs::metadata(&fixture).unwrap().len(),
            "large_sessions":copies,"small_sessions":small,"chunk_bytes":CHUNK_BYTES,
            "document_limit_bytes":if bounded { Some(crate::ingest::DOCUMENT_BYTES) } else { None },"queue_peak_charged_bytes":result.observed.admission.peak_charged_bytes,
            "largest_document_charged_bytes":result.observed.admission.largest_document_bytes,"queue_waits":result.observed.admission.queue_waits,
            "body_hashing":std::env::var_os("CV_SWEEP_HASH_BODY").is_some(),"bodies":result.observed.bodies,
            "heap":heap,"wall_seconds":wall,"unchanged_wall_seconds":repeat_started.elapsed().as_secs_f64(),
            "tantivy_tokenization":true,"commits_and_compaction":true})
        );
    }

    #[test]
    fn source_admission_selects_fitting_work_without_losing_largest_first_order() {
        let job = |id: &str, size: u64| {
            let mut job = ingest_job(cv_core::SessionRef::new(id, cv_core::Harness::Claude, "/missing"));
            job.size = size as i64;
            job
        };
        let mut queue = Queue::new();
        queue.closed = true;
        queue.push(vec![job("small", IN_FLIGHT_BYTES / 8)]);
        queue.push(vec![job("large", 3 * IN_FLIGHT_BYTES / 4)]);
        queue.push(vec![job("medium", IN_FLIGHT_BYTES / 2)]);
        let id = |(_, group): (u64, Vec<Job>)| group[0].r.id.clone();
        assert_eq!(queue.take_fitting().map(id).as_deref(), Some("large"));
        assert_eq!(
            queue.take_fitting().map(id).as_deref(),
            Some("small"),
            "do not leave a worker idle behind the medium group"
        );
        assert_eq!(queue.next_fitting(), None);
        queue.in_flight = 0;
        assert_eq!(
            queue.next_fitting(),
            Some((IN_FLIGHT_BYTES / 2, 2)),
            "the waiting medium group now runs"
        );
        queue.stopped = true;
        assert_eq!(queue.next_fitting(), None);

        // Equal charges: the latest arrival first, as the stable sort this replaced popped them.
        let mut queue = Queue::new();
        for n in 0..4 {
            queue.push(vec![job(&format!("tie{n}"), 1)]);
        }
        let order: Vec<_> = std::iter::from_fn(|| queue.take_fitting().map(id)).collect();
        assert_eq!(order, ["tie3", "tie2", "tie1", "tie0"]);

        let mut group = vec![job("small", IN_FLIGHT_BYTES / 8), job("large", 3 * IN_FLIGHT_BYTES / 4)];
        assert_eq!(job_cost(&group), 7 * IN_FLIGHT_BYTES / 8);
        group[0].r.path = "/missing.jsonl.zst".into();
        assert_eq!(
            job_cost(&group),
            IN_FLIGHT_BYTES,
            "compressed size cannot undercharge a group"
        );
        // A frame that declares its decoded size is charged that size, not the whole guard.
        let dir = tmpdir();
        let declared = dir.join("rollout.jsonl.zst");
        let mut frame = vec![0x28, 0xB5, 0x2F, 0xFD, 0xA0];
        frame.extend_from_slice(&(IN_FLIGHT_BYTES as u32 / 16).to_le_bytes());
        std::fs::write(&declared, frame).unwrap();
        group[0].r.path = declared;
        assert_eq!(job_cost(&group), IN_FLIGHT_BYTES / 16 + 3 * IN_FLIGHT_BYTES / 4);
        group[0].r.path = "/missing".into();
        for job in &mut group {
            job.size = i64::MAX;
        }
        group.push(job("medium", IN_FLIGHT_BYTES / 2));
        assert_eq!(job_cost(&group), IN_FLIGHT_BYTES, "aggregate source sizes saturate");
    }

    #[test]
    fn mixed_sweep_keeps_large_and_small_sessions_exact_under_document_admission() {
        let home = IsolatedHome::new();
        let mut refs = Vec::new();
        for n in 0..18 {
            let id = format!("mixed{n}");
            let marker = format!("zqmixed{n}");
            let path = home.home.join(format!("{id}.jsonl"));
            let size = if n % 6 == 0 { 50 * CHUNK_BYTES } else { 40 };
            let line = serde_json::json!({"type":"assistant", "uuid":"a", "sessionId":id,
                "message":{"role":"assistant", "content":[
                    {"type":"text", "text":format!("{marker} {}", "x".repeat(size))},
                    {"type":"tool_use", "id":"call", "name":"Edit", "input":{"file_path":format!("/scratch/{id}.rs"), "new_string":"y".repeat(size)}}]}});
            std::fs::write(&path, format!("{line}\n")).unwrap();
            refs.push(cv_core::SessionRef::new(&id, cv_core::Harness::Claude, &path));
        }
        let dir = tmpdir();
        let result = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((result.changed, result.errors), (refs.len(), 0));
        let admission = result.observed.admission;
        let (live, peak, largest) = (
            admission.charged_bytes,
            admission.peak_charged_bytes,
            admission.largest_document_bytes,
        );
        assert_eq!(live, 0, "commit consumed every accepted document");
        assert!(peak <= crate::ingest::DOCUMENT_BYTES.max(largest));
        assert!(peak > 0);
        for (n, r) in refs.iter().enumerate() {
            let hits = text_search(&dir, &format!("zqmixed{n}"), 30).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, r.id);
            assert!(!cv_core::events::needs_ingest(r));
            assert!(cv_core::catalog::AffordanceTable::load().counts(r).is_some());
        }
        assert_eq!(sweep(&dir, refs, false).unwrap().changed, 0);
    }

    /// Every stored document of the index at `dir`, canonically ordered, without its record: that
    /// says which pass read the source, and a resumed pass reads less of it.
    fn all_docs(dir: &Path) -> Vec<String> {
        let (index, f) = open_or_create(dir).unwrap();
        let searcher = index.reader().unwrap().searcher();
        let found = searcher
            .search(&tantivy::query::AllQuery, &tantivy::collector::DocSetCollector)
            .unwrap();
        let mut docs: Vec<String> = found
            .into_iter()
            .map(|at| {
                use tantivy::Document as _;
                let mut doc = searcher
                    .doc::<TantivyDocument>(at)
                    .unwrap()
                    .to_named_doc(&index.schema());
                doc.0.remove(index.schema().get_field_name(f.record));
                serde_json::to_string(&doc).unwrap()
            })
            .collect();
        docs.sort();
        docs
    }

    /// A Codex rollout's lines: its meta at `ts`, then a user and an assistant message.
    fn rollout(id: &str, ts: &str, words: &str) -> String {
        [
            serde_json::json!({"timestamp":ts,"type":"session_meta","payload":{"id":id,"timestamp":ts,"cwd":"/proj"}}),
            serde_json::json!({"timestamp":ts,"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":format!("{words} question")}]}}),
            serde_json::json!({"timestamp":ts,"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":format!("{words} answer, see /proj/{id}.rs")}]}}),
        ]
        .map(|line| format!("{line}\n"))
        .concat()
    }

    /// `cv index` reads each rollout discovery decoded from those bytes while discovery goes on,
    /// leaving the rest (and a second copy of an id) to the full plan: the index, events and
    /// copy choice equal a sweep after discovery, cold and as a rebuild.
    #[test]
    fn decoded_rollouts_are_swept_beside_discovery_exactly_as_after_it() {
        let w = cv_testkit::World::in_process("sweep-decoded", cv_core::env::Env::enter_isolated);
        let day = w.home.join(".codex/sessions/2026/08/01");
        let archive = w.home.join(".codex/archived_sessions");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        let zst =
            |path: &Path, text: String| std::fs::write(path, zstd::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
        let b = day.join("rollout-2026-08-01T10-00-00-zqb.jsonl.zst");
        let a = day.join("rollout-2026-08-01T10-00-00-zqa.jsonl.zst");
        zst(&a, rollout("zqa", "2026-08-01T10:00:00Z", "zqorig"));
        zst(&b, rollout("zqb", "2026-08-01T10:00:00Z", "zqbee"));
        // The later, plain copy of zqa is preferred: the compressed one read early loses.
        let preferred = archive.join("rollout-2026-08-01T10-00-00-zqa.jsonl");
        std::fs::write(&preferred, rollout("zqa", "2026-08-01T12:00:00Z", "zqcopy")).unwrap();
        std::fs::write(
            day.join("rollout-2026-08-01T10-00-00-zqc.jsonl"),
            rollout("zqc", "2026-08-01T10:00:00Z", "zqsea"),
        )
        .unwrap();
        write_claude(&w.proj, "zqclaude", "zqclaude body");

        let check = |dir: &Path, rebuild: bool, early: usize| {
            let (swept, refs) = sweep_all(dir, rebuild, false).unwrap();
            assert_eq!((swept.errors, swept.observed.early, swept.copies), (0, early, 1));
            let reference = tmpdir();
            sweep(&reference, refs, false).unwrap();
            assert_eq!(all_docs(dir), all_docs(&reference));
            assert_eq!(text_search(dir, "zqcopy", 5).unwrap()[0].id, "zqa");
            assert!(text_search(dir, "zqorig", 5).unwrap().is_empty());
            let catalog = rusqlite::Connection::open(w.cv_home.join("catalog.db")).unwrap();
            let source: String = catalog
                .query_row(
                    "SELECT path FROM source_dependencies WHERE consumer='events' AND id='zqa'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(Path::new(&source), preferred);
            let again = sweep_all(dir, false, false).unwrap().0;
            assert_eq!(
                (again.changed, again.observed.work.callbacks),
                (0, 0),
                "then nothing is stale and nothing is read"
            );
        };
        let dir = tmpdir();
        check(&dir, false, 2);
        // A cached discovery can publish without a writer observation after an earlier failed
        // publication. Unknown coverage must not force decoding this unchanged losing copy.
        let catalog = rusqlite::Connection::open(w.cv_home.join("catalog.db")).unwrap();
        assert_eq!(
            catalog
                .execute(
                    "UPDATE sessions SET writer_version=NULL WHERE harness='codex' AND id='zqa' AND path=?1",
                    [a.to_string_lossy()],
                )
                .unwrap(),
            1
        );
        drop(catalog);
        // A changed rollout is decoded again (a scan-cache miss) and read early after the clear.
        zst(&b, rollout("zqb", "2026-08-01T10:00:00Z", "zqbuzz"));
        std::fs::write(&preferred, rollout("zqa", "2026-08-01T12:00:00Z", "zqcopy again")).unwrap();
        check(&dir, true, 1);
        assert!(text_search(&dir, "zqbee", 5).unwrap().is_empty());
    }

    #[test]
    fn writer_failure_cancels_sweep_admission_without_publishing_the_partial_session() {
        let home = IsolatedHome::new();
        let path = home.home.join("large.jsonl");
        let line = serde_json::json!({"type":"assistant", "uuid":"a", "sessionId":"large",
            "message":{"role":"assistant", "content":[{"type":"text", "text":"zqpartial ".repeat(300 * CHUNK_BYTES)}]}});
        std::fs::write(&path, format!("{line}\n")).unwrap();
        let r = cv_core::SessionRef::new("large", cv_core::Harness::Claude, &path);
        let dir = tmpdir();
        let (index, fields) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer.document_limit(1); // every document runs alone; later producers park on its byte lease
        writer.fail_after(2);
        let admission = std::sync::Arc::clone(&writer.admission);
        // The active source fills the conservative source guard, parking both other groups.
        // A fatal writer failure must wake those workers before thread::scope tries to join them.
        let mut jobs = vec![
            ingest_job(cv_core::SessionRef::new("later1", cv_core::Harness::Claude, &path)),
            ingest_job(cv_core::SessionRef::new("later2", cv_core::Harness::Claude, &path)),
            ingest_job(r.clone()),
        ];
        for job in &mut jobs {
            job.size = IN_FLIGHT_BYTES as i64;
        }
        let error = run_jobs(&mut writer, &fields, jobs).err().unwrap();
        assert!(
            format!("{error:#}").contains("injected index consumer failure"),
            "{error:#}"
        );
        drop(writer);
        assert_eq!(
            admission.stats().charged_bytes,
            0,
            "all accepted/discarded documents return their bytes"
        );
        assert_eq!(index.reader().unwrap().searcher().num_docs(), 0);
        assert!(cv_core::events::SyncTable::load().needs_ingest(
            &r,
            &cv_core::source::Probe::default().snapshot(&r),
            &Default::default(),
            &mut cv_core::source::Probe::default()
        ));
        assert!(cv_core::resume::MarkTable::load().get(&r).is_none());
        assert!(cv_core::catalog::AffordanceTable::load().counts(&r).is_none());
    }

    #[test]
    fn staged_reader_failure_rolls_back_a_prefix_and_keeps_last_good_revision() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let path = write_claude(&home.home, "replay", "zqretained");
        let r = cv_core::SessionRef::new("replay", cv_core::Harness::Claude, path);
        index_refs(&dir, std::slice::from_ref(&r), true).unwrap();
        write_claude(&home.home, "replay", &"zqdiscarded ".repeat(100 * CHUNK_BYTES));
        *REPLAY_FAILURE.lock().unwrap() = Some((r.path.clone(), 2));
        let result = sweep(&dir, vec![r.clone()], false);
        *REPLAY_FAILURE.lock().unwrap() = None;
        let error = result.err().unwrap();
        assert!(format!("{error:#}").contains("injected staged document read failure"));
        assert_eq!(text_search_indexed(&dir, "zqretained", 10).unwrap().len(), 1);
        assert!(text_search_indexed(&dir, "zqdiscarded", 10).unwrap().is_empty());
        assert!(cv_core::events::needs_ingest(&r));
        assert_eq!(sweep(&dir, vec![r], false).unwrap().changed, 1);
        assert!(text_search_indexed(&dir, "zqretained", 10).unwrap().is_empty());
    }

    #[test]
    fn incomplete_discovery_updates_healthy_sessions_without_pruning_unseen_revisions() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let refs: Vec<_> = ["unseen", "healthy"]
            .into_iter()
            .map(|id| {
                let path = write_claude(&home.home, id, &format!("zq{id}"));
                cv_core::SessionRef::new(id, cv_core::Harness::Claude, path)
            })
            .collect();
        sweep(&dir, refs.clone(), false).unwrap();
        write_claude(&home.home, "healthy", "zqreplacement");
        let result = sweep_refs_after(&dir, &refs[1..], true, &HashSet::new(), false, false).unwrap();
        assert_eq!((result.changed, result.removed, result.errors), (1, 0, 0));
        assert_eq!(text_search_indexed(&dir, "zqunseen", 10).unwrap().len(), 1);
        assert_eq!(text_search_indexed(&dir, "zqreplacement", 10).unwrap().len(), 1);
        assert!(!cv_core::events::needs_ingest(&refs[0]));
    }

    #[test]
    fn compatible_rebuild_preserves_failed_revisions_and_forces_unchanged_sessions() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let refs: Vec<_> = ["failed", "steady"]
            .into_iter()
            .map(|id| {
                let path = write_claude(&home.home, id, &format!("zq{id}"));
                cv_core::SessionRef::new(id, cv_core::Harness::Claude, path)
            })
            .collect();
        let initial = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(initial.changed, 2);
        *BEFORE_PASS.lock().unwrap() = Some((
            refs[0].path.clone(),
            Box::new(|_| anyhow::bail!("rebuild read failure")),
        ));
        let result = sweep(&dir, refs.clone(), true);
        *BEFORE_PASS.lock().unwrap() = None;
        let rebuilt = result.unwrap();
        assert_eq!(
            (rebuilt.changed, rebuilt.errors),
            (1, 1),
            "unchanged steady source was forced"
        );
        assert_eq!(text_search_indexed(&dir, "zqfailed", 10).unwrap().len(), 1);
        assert_eq!(text_search_indexed(&dir, "zqsteady", 10).unwrap().len(), 1);
        assert!(
            !cv_core::events::needs_ingest(&refs[0]),
            "rebuild never clears previous event revisions"
        );
        // Its source has not changed, so what the index kept of it is still the whole truth.
        let retried = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((retried.changed, retried.unchanged, retried.errors), (0, 2, 0));
        let reaped = sweep(&dir, vec![refs[1].clone()], true).unwrap();
        assert_eq!((reaped.changed, reaped.removed), (1, 1));
        assert!(text_search_indexed(&dir, "zqfailed", 10).unwrap().is_empty());
    }

    #[test]
    fn closed_writer_admission_rolls_back_replacement_without_advancing_metadata() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let path = write_claude(&home.home, "closed", "zqretained");
        let r = cv_core::SessionRef::new("closed", cv_core::Harness::Claude, path);
        index_refs(&dir, std::slice::from_ref(&r), true).unwrap();
        write_claude(&home.home, "closed", "zqnewbody");
        let (index, fields) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer.admission.close();
        let job = Job {
            existing: true,
            ..ingest_job(r.clone())
        };
        let error = run_jobs(&mut writer, &fields, vec![job]).err().unwrap();
        assert!(format!("{error:#}").contains("index document admission closed"));
        drop(writer);
        assert_eq!(text_search_indexed(&dir, "zqretained", 10).unwrap().len(), 1);
        assert!(text_search_indexed(&dir, "zqnewbody", 10).unwrap().is_empty());
        assert!(cv_core::events::needs_ingest(&r));
        assert_eq!(sweep(&dir, vec![r], false).unwrap().changed, 1, "still stale");
    }

    #[test]
    fn completed_sessions_commit_in_batches_and_failed_batch_preserves_previous_revisions() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        // Small sessions each produce one body and one metadata document. The initial pass
        // must batch them, then a failure just after its first checkpoint must keep that
        // checkpoint while rolling back every replacement in the next batch.
        let refs: Vec<_> = (0..130)
            .map(|n| {
                let id = format!("batch{n:03}");
                let path = write_claude(&home.home, &id, "zqprevious");
                cv_core::SessionRef::new(id, cv_core::Harness::Claude, path)
            })
            .collect();
        let (index, fields) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        let ran = run_fed(&mut writer, &fields, 1, |feed| {
            feed.push(refs.iter().cloned().map(ingest_job).collect())
        })
        .unwrap();
        assert_eq!(ran.changed, 130);
        assert_eq!(ran.observed.work.documents, 260);
        assert_eq!(ran.observed.work.commits, 2, "never one commit per session");
        drop(writer);
        for r in &refs {
            write_claude(&home.home, &r.id, "zqreplaced");
        }
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer.fail_after(COMMIT_EVERY + 1);
        let result = run_fed(&mut writer, &fields, 1, |feed| {
            feed.push(
                refs.iter()
                    .cloned()
                    .map(|r| Job {
                        existing: true,
                        ..ingest_job(r)
                    })
                    .collect(),
            )
        });
        assert!(format!("{:#}", result.err().unwrap()).contains("injected index consumer failure"));
        drop(writer);
        assert_eq!(text_search_indexed(&dir, "zqreplaced", 200).unwrap().len(), 128);
        assert_eq!(text_search_indexed(&dir, "zqprevious", 200).unwrap().len(), 2);
        for r in &refs[..2] {
            assert!(
                cv_core::events::needs_ingest(r),
                "events cannot advance past a failed FTS batch"
            );
        }
        let retried = sweep(&dir, refs, false).unwrap();
        assert_eq!((retried.changed, retried.errors), (2, 0));
        assert!(text_search_indexed(&dir, "zqprevious", 200).unwrap().is_empty());
        assert_eq!(text_search_indexed(&dir, "zqreplaced", 200).unwrap().len(), 130);
    }

    #[test]
    fn oversized_open_checkpoint_keeps_all_text_for_publication() {
        use cv_core::MessageSink as _;
        let f = fields_of(&build_schema()).unwrap();
        let reference = cv_core::SessionRef::new("checkpoint", cv_core::Harness::Claude, "input.jsonl");
        let text = "界".repeat(1365);
        let mut bodies = Vec::new();
        let mut out = |doc: TantivyDocument| -> Result<()> {
            if let Some(body) = doc.get_first(f.body).and_then(|v| v.as_str()) {
                bodies.push(body.to_owned());
            }
            Ok(())
        };
        let mut sink = ChunkSink::new(&mut out, &f, &reference, 1, 1, Default::default());
        sink.last_checkpoint = 8192;
        sink.buf.clone_from(&text);
        sink.facets.push('x');
        assert!(sink.wants_final_checkpoint(16384));
        sink.buf.push('é');
        // #tooth Reject the end mark as a unit. The existing replay boundary stays valid.
        assert!(!sink.wants_final_checkpoint(16384));
        assert_eq!(sink.last_checkpoint, 8192);
        sink.finish(None).unwrap();
        drop(sink);
        assert_eq!(bodies, [format!("{text}é")]);
    }

    #[test]
    fn tool_input_json_streaming_preserves_unicode_and_canonical_body() {
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("input", cv_core::Harness::Claude, "/absent.jsonl");
        let input = serde_json::json!({
            "first": "é🙂中\\\"\n".repeat(CHUNK_BYTES),
            "nested": [null, true, 4.25, {"key":"尾巴"}],
            "last": "done"
        });
        let expected = format!("Edit {input}\n");
        let expected_preview: String = expected.chars().take(PREVIEW_CHARS).collect();
        let mut bodies = Vec::new();
        let mut out = |doc: TantivyDocument| -> Result<()> {
            if let Some(body) = doc.get_first(f.body).and_then(|value| value.as_str()) {
                assert!(body.len() <= 2 * CHUNK_BYTES);
                bodies.push(body.to_owned());
            }
            Ok(())
        };
        let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
        sink.append_block(
            &cv_core::Resolver::new(None),
            &cv_core::Block::ToolUse {
                id: "call".into(),
                name: "Edit".into(),
                input: input.into(),
                namespace: None,
                extensions: Default::default(),
            },
        );
        assert!(sink.buf.capacity() <= 2 * CHUNK_BYTES);
        assert_eq!(sink.preview, expected_preview);
        sink.finish(None).unwrap();
        drop(sink);
        assert!(bodies.len() > 1);
        assert_eq!(bodies.concat(), expected);
    }

    #[test]
    fn source_carriers_stream_exact_chunks_and_keep_auxiliary_guards() {
        let dir = tmpdir();
        let path = dir.join("source.json");
        let conditional = dir.join("database-wal");
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("source", cv_core::Harness::Claude, &path);
        for source_text in [true, false] {
            let decoded = "source label é🙂\\\"\n".repeat(20_000);
            let value = if source_text {
                serde_json::json!(decoded)
            } else {
                serde_json::json!({"arg": decoded})
            };
            let raw = serde_json::to_vec(&value).unwrap();
            std::fs::write(&path, &raw).unwrap();
            let mut guard = cv_core::source::ReadSet::default();
            guard.record(&conditional);
            let input = cv_core::json::Json::source_with_reads(&path, 0, raw.len() as u64, &guard).unwrap();
            let block = if source_text {
                cv_core::Block::from_text(input.with_view(|view| Ok(view.source_text()?.unwrap())).unwrap())
            } else {
                cv_core::Block::ToolUse {
                    id: "call".into(),
                    name: "tool".into(),
                    input,
                    namespace: None,
                    extensions: Default::default(),
                }
            };
            let expected = if source_text {
                format!("{decoded}\n")
            } else {
                format!("tool {value}\n")
            };
            let mut bodies = Vec::new();
            let mut out = |doc: TantivyDocument| -> Result<()> {
                if let Some(body) = doc.get_first(f.body).and_then(|v| v.as_str()) {
                    assert!(body.len() <= 2 * CHUNK_BYTES);
                    bodies.push(body.to_owned());
                }
                Ok(())
            };
            let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
            sink.append_block(&cv_core::Resolver::new(None), &block);
            assert!(sink.buf.capacity() <= 2 * CHUNK_BYTES);
            sink.finish(None).unwrap();
            let stored: cv_core::source::ReadSet =
                serde_json::from_slice(&serde_json::to_vec(&sink.dependencies).unwrap()).unwrap();
            drop(sink);
            assert_eq!(bodies.concat(), expected);
            assert!(stored.fresh(&mut cv_core::source::Probe::default()));
            // Primary append identity is separately tracked; native source ranges must not
            // turn the auxiliary guard into a whole-primary append-reuse veto.
            std::fs::write(&path, "primary changed").unwrap();
            assert!(stored.fresh(&mut cv_core::source::Probe::default()));
            std::fs::write(&conditional, "conditional appeared or changed").unwrap();
            assert!(!stored.fresh(&mut cv_core::source::Probe::default()));
        }
    }

    #[test]
    fn source_text_mutation_during_successful_or_failed_flush_stays_failed() {
        use cv_core::MessageSink;
        let dir = tmpdir();
        let path = dir.join("source.json");
        let conditional = dir.join("conditional");
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("source", cv_core::Harness::Claude, dir.join("primary"));
        for fail_output in [false, true] {
            for changed in [&path, &conditional] {
                let raw = serde_json::to_vec(&"zqsourcecarrier ".repeat(2 * CHUNK_BYTES)).unwrap();
                std::fs::write(&path, &raw).unwrap();
                let mut guard = cv_core::source::ReadSet::default();
                guard.record(&conditional);
                let input = cv_core::json::Json::source_with_reads(&path, 0, raw.len() as u64, &guard).unwrap();
                let text = input.with_view(|view| Ok(view.source_text()?.unwrap())).unwrap();
                let mut emitted = 0;
                let mut out = |_doc: TantivyDocument| -> Result<()> {
                    emitted += 1;
                    std::fs::write(changed, format!("mutation {fail_output} {emitted}"))?;
                    anyhow::ensure!(!fail_output, "deliberate output failure");
                    Ok(())
                };
                let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
                sink.append_block(&cv_core::Resolver::new(None), &cv_core::Block::from_text(text));
                assert!(sink.take_error().is_some());
                assert_eq!(
                    sink.message(cv_core::Message::new(cv_core::Role::User)),
                    cv_core::Flow::Stop
                );
                assert!(sink.finish(None).is_err());
                drop(sink);
                assert!(emitted > 0);
            }
        }
    }

    #[test]
    fn demanded_text_source_mutation_latches_failure_after_bounded_flush() {
        use cv_core::MessageSink;
        let dir = tmpdir();
        let path = dir.join("text");
        let text = "zqtextmutation ".repeat(2 * CHUNK_BYTES);
        // A span covers a JSON string's body.
        let mut source = " ".repeat(8191);
        source.push('"');
        source.push_str(&text);
        source.push('"');
        std::fs::write(&path, &source).unwrap();
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("text", cv_core::Harness::Claude, dir.join("primary.jsonl"));
        let mut emitted = 0;
        let mut out = |doc: TantivyDocument| -> Result<()> {
            emitted += 1;
            assert!(doc
                .get_first(f.body)
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.len() <= 2 * CHUNK_BYTES));
            std::fs::write(&path, "changed during flush")?;
            Ok(())
        };
        let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
        sink.push_chunk("prefix\n");
        sink.append_block(
            &cv_core::Resolver::new(None),
            &cv_core::Block::from_text(cv_core::Text::Span(cv_core::Span {
                source: Some(path.clone()),
                offset: 8192,
                len: text.len() as u64,
                escaped: false,
            })),
        );
        assert!(sink.take_error().is_some());
        let mut later = cv_core::Message::new(cv_core::Role::User);
        later.content.push(cv_core::Block::from_text("later".into()));
        assert!(matches!(sink.message(later), cv_core::Flow::Stop));
        assert!(sink.finish(None).is_err());
        drop(sink);
        assert!(emitted > 0);
    }

    #[test]
    fn tool_input_source_json_matches_canonical_body_and_reports_staleness() {
        let dir = tmpdir();
        let path = dir.join("input.json");
        let raw = format!("{{\"arg\":\"{}\",\"tail\":true}}", "\\u00e9\\n\\\"".repeat(CHUNK_BYTES));
        std::fs::write(&path, &raw).unwrap();
        let input = cv_core::json::Json::source(&path, 0, raw.len() as u64).unwrap();
        let expected = format!("tool {}\n", serde_json::from_str::<serde_json::Value>(&raw).unwrap());
        let block = cv_core::Block::ToolUse {
            id: "call".into(),
            name: "tool".into(),
            input,
            namespace: None,
            extensions: Default::default(),
        };
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("input", cv_core::Harness::Claude, &path);
        let mut bodies = Vec::new();
        let mut out = |doc: TantivyDocument| -> Result<()> {
            if let Some(body) = doc.get_first(f.body).and_then(|value| value.as_str()) {
                bodies.push(body.to_owned());
            }
            Ok(())
        };
        let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
        sink.append_block(&cv_core::Resolver::new(None), &block);
        sink.finish(None).unwrap();
        drop(sink);
        assert_eq!(bodies.concat(), expected);
        std::fs::write(&path, "null").unwrap();
        let mut ignore = |_doc: TantivyDocument| -> Result<()> { Ok(()) };
        let mut sink = ChunkSink::new(&mut ignore, &f, &r, 1, 1, Default::default());
        sink.append_block(&cv_core::Resolver::new(None), &block);
        assert!(format!("{:#}", sink.finish(None).unwrap_err()).contains("JSON source changed"));
    }

    #[test]
    fn tool_input_json_streaming_retains_document_output_error() {
        let f = fields_of(&build_schema()).unwrap();
        let r = cv_core::SessionRef::new("input", cv_core::Harness::Claude, "/absent.jsonl");
        let mut emitted = 0;
        let mut out = |_doc: TantivyDocument| -> Result<()> {
            emitted += 1;
            anyhow::bail!("test document output closed")
        };
        let mut sink = ChunkSink::new(&mut out, &f, &r, 1, 1, Default::default());
        sink.append_block(
            &cv_core::Resolver::new(None),
            &cv_core::Block::ToolUse {
                id: "call".into(),
                name: "Edit".into(),
                input: serde_json::json!({"content":"x".repeat(8 * CHUNK_BYTES)}).into(),
                namespace: None,
                extensions: Default::default(),
            },
        );
        assert!(sink
            .finish(None)
            .unwrap_err()
            .to_string()
            .contains("test document output closed"));
        drop(sink);
        assert_eq!(emitted, 1);
    }

    /// Run alone under /usr/bin/time -l with frozen scratch fixtures; emits and drops real FTS
    /// documents before Tantivy tokenization so source/tee/chunk demand is measured separately.
    #[test]
    #[ignore = "explicit scratch CV_FTS_INPUT_PROBE and CV_FTS_INPUT_BYTES required"]
    fn tool_input_fts_demand_probe() {
        let path = std::fs::canonicalize(std::env::var_os("CV_FTS_INPUT_PROBE").unwrap()).unwrap();
        let input_bytes: usize = std::env::var("CV_FTS_INPUT_BYTES").unwrap().parse().unwrap();
        let _home = IsolatedHome::new();
        let mut r = cv_core::SessionRef::new("perf", cv_core::Harness::Claude, &path);
        r.cwd = Some("/perf".into());
        let source = cv_core::source::Probe::default().snapshot(&r);
        let adapter = cv_core::harness::claude::Claude::with_config_dir(path.parent().unwrap());
        let fields = fields_of(&build_schema()).unwrap();
        let initial = 14_695_981_039_346_656_037;
        let mut digest = initial;
        let mut body_bytes = 0;
        let mut largest_body = 0;
        let mut body_docs = 0;
        let mut emit = |doc: TantivyDocument| -> Result<()> {
            if let Some(body) = doc.get_first(fields.body).and_then(|value| value.as_str()) {
                digest = body_hash(digest, body.as_bytes());
                body_bytes += body.len();
                largest_body = largest_body.max(body.len());
                body_docs += 1;
            }
            Ok(())
        };
        let start = std::time::Instant::now();
        let mut events = cv_core::events::SpoolingSink::new(r.cwd.clone());
        let (_, done) = index_session(
            &mut emit,
            &fields,
            &adapter,
            &r,
            sig(source.primary).0,
            sig(source.primary).1,
            Some(&mut events),
            Default::default(),
            None,
            None,
        )
        .unwrap()
        .unwrap();
        let event_source = source.with_reads(events.inner().dependencies());
        let spool = events.into_spool().unwrap();
        assert_eq!(spool.len(), 1);
        let counted = done.counted.unwrap();
        assert_eq!(counted.turns, 2);
        let mut writer = cv_core::catalog::Writer::open().unwrap();
        writer
            .record_events(&r, 0, spool, &event_source, &Default::default())
            .unwrap();
        writer.record_counted(&r, &source, counted);
        drop(writer);
        let wall = start.elapsed().as_secs_f64();
        let rows = cv_core::events::events_for("claude", "perf", None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "file_edit");
        assert_eq!(rows[0].target.as_deref(), Some("/perf/a.rs"));
        let prefix = b"Inspect the file\nEdit {\"file_path\":\"/perf/a.rs\",\"content\":\"";
        let suffix = b"\",\"metadata\":{\"n\":3,\"flag\":true}}\n";
        let mut expected = body_hash(initial, prefix);
        let x = [b'x'; 4096];
        for _ in 0..input_bytes / x.len() {
            expected = body_hash(expected, &x);
        }
        expected = body_hash(expected, &x[..input_bytes % x.len()]);
        expected = body_hash(expected, suffix);
        assert_eq!(digest, expected, "canonical searchable JSON must be exact");
        assert_eq!(body_bytes, prefix.len() + input_bytes + suffix.len());
        eprintln!(
            "{}",
            serde_json::json!({"input_bytes":input_bytes,"body_bytes":body_bytes,"body_docs":body_docs,"largest_body_bytes":largest_body,"wall_seconds":wall,"body_hash":format!("{digest:016x}"),"events":rows.len(),"chunk_bytes":CHUNK_BYTES,"tantivy_tokenization":false})
        );
    }

    /// A temp directory that removes itself on drop: the hand-rolled `remove_dir_all` teardown
    /// this replaces only ran on success, so any failing assert leaked the directory.
    struct TmpDir(std::path::PathBuf);
    impl std::ops::Deref for TmpDir {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }
    fn tmpdir() -> TmpDir {
        let d = std::env::temp_dir().join(format!("cv-search-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        TmpDir(d)
    }

    /// Indexing tees events into the catalog, whose path comes from `CLUSTERVISION_HOME`. Tests
    /// that index point it at a private temp home on their own thread for the guard's lifetime
    /// (and remove the home on drop), never at the shared real catalog.
    struct IsolatedHome {
        _scope: cv_core::env::Scope,
        home: TmpDir,
    }
    impl IsolatedHome {
        fn new() -> Self {
            let home = tmpdir();
            let scope = (*cv_core::env::Env::current()).clone().enter();
            scope.set("CLUSTERVISION_HOME", &*home);
            scope.remove("CLUSTERVISION_CACHE");
            IsolatedHome { _scope: scope, home }
        }
    }

    /// Antigravity keeps every conversation's title and state in one database that it writes all the
    /// time, so a pass always finds it changed. A session is certified by its own rows there: a
    /// write to another conversation under the pass costs nothing, one to its own a reread.
    #[test]
    fn a_shared_store_written_under_the_pass_leaves_only_its_own_session_stale() {
        let home = IsolatedHome::new();
        let (dir, real) = (tmpdir(), tmpdir());
        home._scope.set("HOME", &*real);
        let app = real.join(".gemini/antigravity-cli");
        let ids = [
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
        ];
        let refs: Vec<_> = ids
            .iter()
            .map(|id| {
                let log = app
                    .join("brain")
                    .join(id)
                    .join(".system_generated/logs/transcript_full.jsonl");
                std::fs::create_dir_all(log.parent().unwrap()).unwrap();
                let step = serde_json::json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT",
                    "status": "DONE", "created_at": "2026-11-11T12:00:00Z", "content": "zqbusy question"});
                std::fs::write(&log, format!("{step}\n")).unwrap();
                cv_core::SessionRef::new(*id, cv_core::Harness::Antigravity, log)
            })
            .collect();
        let store = app.join("conversation_summaries.db");
        let writer = rusqlite::Connection::open(&store).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE conversation_summaries(conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT);",
            )
            .unwrap();
        let title = |id: &str, title: &str| {
            rusqlite::Connection::open(&store)
                .unwrap()
                .execute(
                    "INSERT OR REPLACE INTO conversation_summaries VALUES (?1, ?2, '')",
                    [id, title],
                )
                .unwrap();
        };
        title(ids[0], "one");
        title(ids[1], "two");
        // Between the plan's look at the store and the reads, another conversation's row changes,
        // then the first one's own.
        for (written, reread) in [("elsewhere", 0), (ids[0], 1)] {
            let (index, f) = open_or_create(&dir).unwrap();
            let plan = SweepPlanner {
                index: &index,
                f: &f,
                dir: &dir,
                refs: &refs,
                rebuild: true,
                rebuilt: &HashSet::new(),
                prune_missing: true,
                background: false,
            }
            .plan()
            .unwrap();
            title(written, "renamed");
            let mut writer = open_writer(&index, 60_000_000).unwrap();
            assert_eq!(run_jobs(&mut writer, &f, plan.jobs).unwrap().changed, 2);
            drop(writer);
            assert_eq!(
                sweep(&dir, refs.clone(), false).unwrap().changed,
                reread,
                "a write to {written}"
            );
            let counts = cv_core::catalog::AffordanceTable::load();
            assert!(refs
                .iter()
                .all(|r| !counts.stale(r) && !cv_core::events::needs_ingest(r)));
        }
    }

    /// A refresh started by some caller inherits its environment: what lies outside those harness
    /// homes is kept, what is gone from disk is not.
    #[test]
    fn a_background_pass_removes_only_what_is_gone_from_disk() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let refs: Vec<_> = ["kept", "elsewhere", "gone"]
            .map(|id| sref(id, id, write_claude(&sdir, id, "zqreap")))
            .into();
        sweep(&dir, refs.clone(), false).unwrap();
        std::fs::remove_file(&refs[2].path).unwrap();
        let pass = |background| {
            sweep_refs_after(&dir, &refs[..1], false, &HashSet::new(), true, background)
                .unwrap()
                .removed
        };
        assert_eq!(pass(true), 1);
        assert_eq!(
            pass(false),
            1,
            "asked for, the pass indexes this environment's sessions"
        );
        let coverage = Coverage::read(&dir).unwrap();
        assert_eq!((coverage.sessions, coverage.unread), (1, Some(0)));
    }

    /// A git SHA and a longer digest are words like any other; encoded data is not kept.
    #[test]
    fn a_long_token_is_found_whole() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let (sha, digest, blob) = ("a1".repeat(20), "b2".repeat(64), "c3".repeat(65));
        let r = sref(
            "long",
            "long",
            write_claude(&sdir, "long", &format!("commit {sha} blake {digest} data {blob}")),
        );
        sweep(&dir, vec![r], false).unwrap();
        let found = |q: &str| text_search(&dir, q, 5).unwrap().len();
        assert_eq!((found(&sha), found(&digest.to_uppercase()), found(&blob)), (1, 1, 0));
        // Its short form finds it, and the whole id finds a session that has only the short one.
        assert_eq!((found(&sha[..7]), found(&sha[..6])), (1, 0));
        let short = sref(
            "short",
            "short",
            write_claude(&sdir, "short", &format!("see {}", &sha[..9])),
        );
        index_refs(&dir, std::slice::from_ref(&short), false).unwrap();
        assert_eq!((found(&sha), found(&format!("see {sha}"))), (1, 1));
    }

    #[test]
    fn unusable_search_index_refuses_before_discovery() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        for live in [LiveRead::Frozen, LiveRead::All] {
            if live == LiveRead::All {
                std::fs::write(dir.join("meta.json"), "invalid index metadata").unwrap();
            }
            let result = search_suffixed_allowed(
                &dir,
                "needle",
                1,
                crate::SearchFilter::default(),
                None,
                live,
                || -> Result<Vec<cv_core::SessionRef>> { panic!("discovery must not run before index validation") },
            );
            assert!(result.is_err());
        }
        let old_dir = tmpdir();
        let mut old = serde_json::to_value(build_schema()).unwrap();
        old.as_array_mut().unwrap().retain(|field| field["name"] != "record");
        let old_schema: Schema = serde_json::from_value(old).unwrap();
        Index::create_in_dir(&*old_dir, old_schema).unwrap();
        let result = search_suffixed_allowed(
            &old_dir,
            "needle",
            1,
            crate::SearchFilter::default(),
            None,
            LiveRead::Frozen,
            || -> Result<Vec<cv_core::SessionRef>> { panic!("old schema must fail before discovery") },
        );
        assert!(format!("{:#}", result.err().unwrap()).contains("another cv's layout"));
    }

    #[test]
    fn freshness_uses_the_query_snapshot_when_discovery_overlaps_a_commit() {
        let _home = IsolatedHome::new();
        let (index, sources) = (tmpdir(), tmpdir());
        let refs = vec![sref(
            "changing",
            "selected",
            write_claude(&sources, "changing", "oldneedle"),
        )];
        index_refs(&index, &refs, false).unwrap();
        let (at, from, found) = (index.to_path_buf(), sources.to_path_buf(), refs.clone());
        let answer = search_suffixed_allowed(
            &index,
            "oldneedle",
            1,
            crate::SearchFilter::default(),
            None,
            LiveRead::Frozen,
            move || {
                write_claude(&from, "changing", "newneedle with a longer replacement");
                index_refs(&at, &found, false).unwrap();
                Ok(found)
            },
        )
        .unwrap();
        assert_eq!(answer.total, 1, "ranking retains the reader opened before discovery");
        assert_eq!(
            answer.suffix.stale, 1,
            "freshness must assess that same reader's older revision"
        );
        assert_eq!(answer.suffix.read, 0);
    }

    #[test]
    fn freshness_does_not_certify_old_snapshot_with_new_identity_restored_baseline() {
        for (live, query, expected_reads) in [(LiveRead::Frozen, "oldneedle", 0), (LiveRead::All, "newneedle", 1)] {
            let _home = IsolatedHome::new();
            let (index, sources) = (tmpdir(), tmpdir());
            let refs = vec![sref(
                "changing",
                "selected",
                write_claude(&sources, "changing", "oldneedle"),
            )];
            index_refs(&index, &refs, false).unwrap();
            let prepared = PreparedIndex::open(&index).unwrap();
            let unchanged = search_suffixed(
                &index,
                "oldneedle",
                1,
                crate::SearchFilter::default(),
                LiveRead::Frozen,
                &refs,
            )
            .unwrap();
            assert_eq!(unchanged.suffix.stale, 0);
            let modified = std::fs::metadata(&refs[0].path).unwrap().modified().unwrap();
            let (at, from, found) = (index.to_path_buf(), sources.to_path_buf(), refs.clone());
            let answer = search_suffixed_allowed(
                &index,
                query,
                1,
                crate::SearchFilter::default(),
                None,
                live,
                move || {
                    write_claude(&from, "changing", "newneedle");
                    std::fs::File::options()
                        .write(true)
                        .open(&found[0].path)
                        .unwrap()
                        .set_times(std::fs::FileTimes::new().set_modified(modified))
                        .unwrap();
                    index_refs(&at, &found, false).unwrap();
                    Ok(found)
                },
            )
            .unwrap();
            assert_eq!(answer.total, 1, "the selected frozen/live revision must match");
            assert_eq!(
                answer.suffix.stale, 1,
                "freshness must assess that same reader's older revision"
            );
            assert_eq!(answer.suffix.read, expected_reads);
            let pinned = prepared
                .search("oldneedle", 1, crate::SearchFilter::default(), None)
                .unwrap();
            assert_eq!(pinned.total, 1);
            assert!(!pinned.source_freshness_assessed);
        }
    }

    #[test]
    fn prepared_queries_pin_snapshot_bound_selected_reads_and_refresh() {
        let _home = IsolatedHome::new();
        let (index, sources) = (tmpdir(), tmpdir());
        let mut refs = vec![sref("needle", "selected", write_claude(&sources, "needle", "zqneedle"))];
        index_refs(&index, &refs, false).unwrap();
        let mut prepared = PreparedIndex::open(&index).unwrap();
        let filter = crate::SearchFilter::default();
        let first = prepared.search("zqneedle", 1, filter, None).unwrap();
        assert_eq!(first.total, 1);
        assert_eq!(first.work.source_bytes, 0);
        assert_eq!(first.work.index_bytes, None);
        assert_eq!(first.work.stored_document_reads, 2);
        assert_eq!(first.work.predicate_sessions, 0);
        assert_eq!(first.work.metadata_lookup_queries, 1);
        let snapshot = first.snapshot_id;
        for i in 0..64 {
            let id = format!("unrelated-{i}");
            refs.push(sref(&id, "other", write_claude(&sources, &id, "unrelated")));
        }
        index_refs(&index, &refs, false).unwrap();
        assert_eq!(prepared.search("unrelated", 10, filter, None).unwrap().total, 0);
        assert!(prepared.search("(broken", 10, filter, None).is_err());
        assert_eq!(
            prepared.search("zqneedle", 1, filter, None).unwrap().snapshot_id,
            snapshot
        );
        prepared.refresh().unwrap();
        let fresh = prepared.search("zqneedle", 1, filter, None).unwrap();
        assert_ne!(fresh.snapshot_id, snapshot);
        assert_eq!(prepared.indexed_documents(), fresh.indexed_documents);
        assert_eq!(fresh.work.stored_document_reads, first.work.stored_document_reads);
        assert_eq!(fresh.work.discovery_sessions, 0);
        for scope in [crate::Scope::Exchange, crate::Scope::Context, crate::Scope::All] {
            for (harness, cwd) in [
                (None, None),
                (Some("claude"), Some("/home/u")),
                (Some("codex"), None),
                (None, Some("absent")),
            ] {
                let filter = crate::SearchFilter {
                    harness,
                    cwd,
                    scope,
                    ..Default::default()
                };
                let actual = prepared.search("zqneedle", 10, filter, None).unwrap();
                let expected = text_search_indexed_filtered(&index, "zqneedle", 10, filter).unwrap();
                assert_eq!(
                    serde_json::to_value(actual.hits).unwrap(),
                    serde_json::to_value(expected).unwrap()
                );
            }
        }
        let broad = prepared.search("unrelated", 2, filter, None).unwrap();
        assert_eq!((broad.hits.len(), broad.total), (2, 64));
        let empty = prepared.search("missing", 2, filter, None).unwrap();
        assert_eq!(empty.work.stored_document_reads, 0);
        let allowed = std::sync::Arc::new(HashSet::from(["unrelated-3".to_owned()]));
        let filtered = prepared.search("unrelated", 2, filter, Some(allowed)).unwrap();
        assert_eq!(filtered.total, 1);
        assert_eq!(filtered.work.predicate_sessions, 64);
        assert_eq!(filtered.work.metadata_lookup_queries, 64);
        assert_eq!(filtered.work.stored_document_reads, 66);
        assert_eq!(filtered.hits[0].id, "unrelated-3");
        assert_eq!(prepared.search("unrelated", 0, filter, None).unwrap().total, 64);
        let batch = text_search_ids_batch(&index, &["zqneedle", "(broken", "missing"]).unwrap();
        assert_eq!(
            batch[0].as_ref().unwrap(),
            &prepared.matching_ids("zqneedle", crate::Scope::Exchange).unwrap()
        );
        assert!(batch[1].is_err());
        assert!(batch[2].as_ref().unwrap().is_empty());
        for r in &refs {
            std::fs::remove_file(&r.path).unwrap();
        }
        assert_eq!(prepared.search("zqneedle", 1, filter, None).unwrap().total, 1);
        assert!(PreparedIndex::open(&sources).is_err());
        let snapshot = prepared.snapshot_id().to_owned();
        std::fs::rename(&*index, sources.join("moved-index")).unwrap();
        assert!(prepared.refresh().is_err());
        assert_eq!(prepared.snapshot_id(), snapshot);
        assert_eq!(prepared.search("zqneedle", 1, filter, None).unwrap().total, 1);
    }

    /// Write a minimal native user message whose body is the supplied text.
    fn write_claude(dir: &Path, id: &str, body: &str) -> String {
        let p = dir.join(format!("{id}.jsonl"));
        let line = serde_json::json!({
            "type": "user",
            "uuid": id,
            "sessionId": id,
            "message": { "role": "user", "content": body }
        });
        std::fs::write(&p, format!("{line}\n")).unwrap();
        p.display().to_string()
    }

    /// A [`cv_core::SessionRef`] pointing at a written Claude transcript, with the dates the index is
    /// expected to surface (`created_at`→1s, `updated_at`→2s, as the hit assertions check). The
    /// production `ChunkSink` reads these straight off the ref — Claude's adapter never emits a
    /// metadata title, so `title` here is the authoritative label.
    fn sref(id: &str, title: &str, path: String) -> cv_core::SessionRef {
        cv_core::SessionRef {
            id: id.into(),
            harness: cv_core::Harness::Claude,
            path: path.into(),
            cwd: Some("/home/u/proj".into()),
            title: Some(title.into()),
            created_at: chrono::DateTime::from_timestamp(1, 0),
            updated_at: chrono::DateTime::from_timestamp(2, 0),
            message_count: Some(1),
        }
    }

    /// Like [`sref`] but with no discovery-time title — so the indexed label falls back to the first
    /// user message's text (the path Claude sessions without an `ai-title` line take).
    fn sref_untitled(id: &str, path: String) -> cv_core::SessionRef {
        cv_core::SessionRef {
            title: None,
            ..sref(id, "", path)
        }
    }

    /// Write a multi-message Claude transcript (one JSONL record per `(role, content)`), returning its
    /// path. `role` is `"user"` or `"assistant"`; content is a bare string.
    fn write_claude_msgs(dir: &Path, id: &str, msgs: &[(&str, &str)]) -> String {
        let p = dir.join(format!("{id}.jsonl"));
        let mut out = String::new();
        for (i, (role, content)) in msgs.iter().enumerate() {
            let line = serde_json::json!({
                "type": role,
                "uuid": format!("{id}-{i}"),
                "sessionId": id,
                "message": { "role": role, "content": content }
            });
            out.push_str(&line.to_string());
            out.push('\n');
        }
        std::fs::write(&p, out).unwrap();
        p.display().to_string()
    }

    #[test]
    fn metadata_query_failure_is_not_a_missing_document() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let source = tmpdir();
        let path = write_claude(&source, "metadata-error", "fixture text");
        let reference = sref("metadata-error", "fixture", path);
        let key = reference.session_selector();
        index_refs(&dir, &[reference], false).unwrap();
        let (index, fields) = open_existing(&dir).unwrap();
        let searcher = index.reader().unwrap().searcher();
        assert!(meta_doc(&searcher, &fields, &key).unwrap().is_some());
        assert!(meta_doc(&searcher, &fields, "absent").unwrap().is_none());
        let mut broken = fields.clone();
        broken.id = fields.preview; // Stored-only field: a term lookup must fail.
        assert!(meta_doc(&searcher, &broken, "metadata-error").is_err());
    }

    #[test]
    fn indexed_matching_reads_no_sources_and_keeps_all_chunk_matches() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let path = write_claude(&sdir, "chunked", "alpha beta originalbody");
        let refs = vec![sref("chunked", "old title", path.clone())];
        index_refs(&dir, &refs, false).unwrap();
        let before = text_search_indexed(&dir, "alpha", 10).unwrap();
        std::fs::remove_file(&path).unwrap();
        let after = text_search_indexed(&dir, "alpha", 10).unwrap();
        assert_eq!(
            serde_json::to_value(&before).unwrap(),
            serde_json::to_value(&after).unwrap()
        );
        assert_eq!(
            text_search_ids(&dir, "\"alpha beta\" harness:claude").unwrap(),
            HashSet::from(["chunked".to_string()])
        );
        assert!(text_search_ids(&dir, "alpha nonexistent").unwrap().is_empty());
        assert!(text_search_ids(&dir, "harness:codex alpha").unwrap().is_empty());
        assert!(text_search_ids(&dir, "\"").is_err());
        let needles = [
            "alpha",
            "\"",
            "alpha nonexistent",
            "\"alpha beta\" harness:claude",
            "harness:codex alpha",
        ];
        let batch = text_search_ids_batch(&dir, &needles).unwrap();
        for (query, result) in needles.iter().zip(batch) {
            match (text_search_ids(&dir, query), result) {
                (Ok(single), Ok(batched)) => assert_eq!(single, batched),
                (Err(single), Err(batched)) => assert_eq!(single.to_string(), batched.to_string()),
                _ => panic!("batch/single query mismatch: {query}"),
            }
        }
        // Zero needles need no index; any real query must open one, even if it finds no hits.
        let absent = dir.join("no-index");
        assert!(text_search_ids_batch(&absent, &[]).unwrap().is_empty());
        assert!(text_search_ids_batch(&absent, &["alpha"]).is_err());

        // Many matching chunks and unique sessions: membership enumerates the entire match set.
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        for _ in 0..300 {
            let mut doc = TantivyDocument::default();
            doc.add_text(f.id, "chunked");
            doc.add_text(f.body, "allmatches");
            writer.add_document(doc).unwrap();
        }
        let mut expected = HashSet::from(["chunked".to_string()]);
        for i in 0..130 {
            let id = format!("other-{i}");
            let mut doc = TantivyDocument::default();
            doc.add_text(f.id, &id);
            doc.add_text(f.body, "allmatches");
            writer.add_document(doc).unwrap();
            expected.insert(id);
        }
        writer.commit().unwrap();
        assert_eq!(text_search_ids(&dir, "allmatches").unwrap(), expected);
        drop(writer);
    }

    /// Run in an isolated process. Prepare once, then compare full/head modes under `/usr/bin/time`.
    #[test]
    #[ignore = "manual probe: set CV_SEARCH_ID_PROBE_DIR to an isolated fixture dir"]
    fn session_identity_lookup_probe() {
        let dir = PathBuf::from(std::env::var_os("CV_SEARCH_ID_PROBE_DIR").expect("isolated probe dir"));
        let mode = std::env::var("CV_SEARCH_ID_PROBE_MODE").unwrap_or_else(|_| "head".into());
        if !dir.join("meta.json").exists() {
            assert_eq!(mode, "prepare", "prepare an isolated fixture before benchmarking");
            let (index, f) = open_or_create(&dir).unwrap();
            let mut writer = open_writer(&index, 15_000_000).unwrap();
            for i in 0..32_000 {
                writer.add_document(tantivy::doc!(
                    f.id => format!("session-{:04}", i / 64), f.kind => KIND_BODY,
                    f.harness => "claude", f.cwd => "/Users/example/dev/project/subdirectory/".repeat(3),
                    f.title => "Representative session label describing a coding task and its context",
                    f.path => format!("/Users/example/.claude/projects/example-project/session-{:04}.jsonl", i / 64),
                    f.created_at => 123i64, f.first_msg => i as i64,
                    f.body => "needle identical query body"
                )).unwrap();
                if i % 8_000 == 7_999 {
                    writer.commit().unwrap();
                }
            }
            // Giant searchable text cannot enter the docstore: only its tiny metadata is stored.
            writer.add_document(tantivy::doc!(f.id => "giant", f.kind => KIND_BODY, f.body => format!("giantproof {}", "z".repeat(8 << 20)))).unwrap();
            writer.commit().unwrap();
        }
        let (index, f) = open_existing(&dir).unwrap();
        let searcher = index.reader().unwrap().searcher();
        if mode == "prepare" {
            let mut logical_bytes = 0;
            let mut store_bytes = 0;
            for segment in searcher.segment_readers() {
                let store = segment.get_store_reader(1).unwrap();
                store_bytes += store.space_usage().total().get_bytes();
                for doc in 0..segment.max_doc() {
                    logical_bytes += store.get_document_bytes(doc).unwrap().len();
                }
            }
            let giant = parse_text_query(&index, &f, "giantproof", crate::Scope::Exchange).unwrap();
            let addr = searcher
                .search(&giant, &TopDocs::with_limit(1).order_by_score())
                .unwrap()[0]
                .1;
            let doc: TantivyDocument = searcher.doc(addr).unwrap();
            assert!(doc.get_first(f.body).is_none());
            let store = searcher.segment_reader(addr.segment_ord).get_store_reader(1).unwrap();
            let giant_stored_bytes = store.get_document_bytes(addr.doc_id).unwrap().len();
            println!("probe docs={} logical_stored_bytes={logical_bytes} compressed_store_bytes={store_bytes} giant_body_bytes={} giant_stored_bytes={giant_stored_bytes} fast_fields={:?}", searcher.num_docs(), 8 << 20,
                index.schema().fields().filter(|(_, field)| field.is_fast()).map(|(_, field)| field.name().to_owned()).collect::<Vec<_>>());
            return;
        }
        let query_text = std::env::var("CV_SEARCH_ID_PROBE_QUERY").unwrap_or_else(|_| "needle".into());
        let query = parse_text_query(&index, &f, &query_text, crate::Scope::Exchange).unwrap();
        let matched = searcher.search(&query, &tantivy::collector::Count).unwrap();
        let mut full = crate::session_collector::TopSessions::new(f.id, 20);
        full.full_documents = true;
        let head = crate::session_collector::TopSessions::new(f.id, 20);
        let expected = searcher.search(&query, &full).unwrap();
        assert_eq!(searcher.search(&query, &head).unwrap(), expected);
        let collector = if mode == "full" { &full } else { &head };
        let iterations: usize = std::env::var("CV_SEARCH_ID_PROBE_REPEATS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(20);
        let start = std::time::Instant::now();
        for _ in 0..iterations {
            assert_eq!(searcher.search(&query, collector).unwrap(), expected);
        }
        println!(
            "probe mode={mode} query={query_text:?} queries={iterations} matching_documents={matched} returned_sessions={} limit=20 elapsed_ms={}",
            expected.len(),
            start.elapsed().as_millis()
        );
    }

    #[test]
    fn ranked_sessions_survive_dominant_chunks_and_cutoff_ties() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        // A hundred best-scoring chunks from one session used to fill the whole fetch window.
        for _ in 0..100 {
            writer
                .add_document(tantivy::doc!(f.id => "dominant", f.kind => KIND_BODY, f.body => "needle needle needle"))
                .unwrap();
        }
        writer
            .add_document(tantivy::doc!(f.id => "dominant", f.kind => KIND_META, f.preview => "dominant preview"))
            .unwrap();
        // Reverse id order exercises equal-score cutoff selection beyond the former 64 docs.
        for i in (0..100).rev() {
            writer.add_document(tantivy::doc!(f.id => format!("other-{i:03}"), f.kind => KIND_BODY, f.body => "needle padding padding padding")).unwrap();
            writer
                .add_document(
                    tantivy::doc!(f.id => format!("other-{i:03}"), f.kind => KIND_META, f.preview => "other preview"),
                )
                .unwrap();
        }
        writer.commit().unwrap();
        // The same sessions span another segment, including a better chunk of other-099.
        writer
            .add_document(
                tantivy::doc!(f.id => "other-099", f.kind => KIND_BODY, f.body => "needle needle needle needle"),
            )
            .unwrap();
        writer
            .add_document(
                tantivy::doc!(f.id => "dominant", f.kind => KIND_BODY, f.body => "needle padding padding padding"),
            )
            .unwrap();
        writer.commit().unwrap();
        writer.delete_term(Term::from_field_text(f.id, "other-050"));
        writer.commit().unwrap();
        drop(writer);

        // Exhaustive chunk oracle establishes both scores and best-document selection without
        // sharing the bounded collector implementation.
        let searcher = index.reader().unwrap().searcher();
        let query = parse_text_query(&index, &f, "needle", crate::Scope::Exchange).unwrap();
        let mut all: Vec<_> = searcher
            .search(
                &query,
                &TopDocs::with_limit(searcher.num_docs() as usize).order_by_score(),
            )
            .unwrap()
            .into_iter()
            .map(|(score, addr)| {
                let doc: TantivyDocument = searcher.doc(addr).unwrap();
                (score, doc.get_first(f.id).unwrap().as_str().unwrap().to_owned())
            })
            .collect();
        all.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut seen = HashSet::new();
        all.retain(|(_, id)| seen.insert(id.clone()));
        for limit in [0, 1, 2, 3, 10, 65, 100, 500] {
            let hits = text_search_indexed(&dir, "needle", limit).unwrap();
            let actual: Vec<_> = hits.into_iter().map(|h| (h.score, h.id)).collect();
            assert_eq!(
                actual,
                all.iter().take(limit).cloned().collect::<Vec<_>>(),
                "limit={limit}"
            );
        }
        assert_eq!(
            text_search_indexed(&dir, "needle", 3).unwrap()[1].snippet,
            "dominant preview"
        );
    }

    #[test]
    fn invalid_query_errors_remain_distinct_from_missing_index_and_empty_results() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        open_or_create(&dir).unwrap();
        let ranked = text_search_indexed(&dir, "(", 1).unwrap_err();
        assert!(crate::is_invalid_text_query(&ranked));
        let batch = text_search_ids_batch(&dir, &["needle", "("]).unwrap();
        assert!(batch[0].as_ref().unwrap().is_empty());
        assert!(crate::is_invalid_text_query(batch[1].as_ref().unwrap_err()));
        let setup = text_search_ids(&dir.join("missing"), "needle").unwrap_err();
        assert!(!crate::is_invalid_text_query(&setup));
    }

    #[test]
    fn bare_colons_and_paths_parse_without_crashing_while_field_queries_still_work() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        let add = |writer: &mut Writer, id: &str, harness: &str, cwd: &str, body: &str| {
            let mut meta = TantivyDocument::new();
            meta.add_text(f.id, id);
            meta.add_text(f.kind, KIND_META);
            meta.add_text(f.harness, harness);
            meta.add_text(f.cwd, cwd);
            meta.add_text(f.title, format!("title {id}"));
            meta.add_text(f.path, format!("/tmp/{id}.jsonl"));
            meta.add_text(f.preview, body);
            writer.add_document(meta).unwrap();
            let mut chunk = TantivyDocument::new();
            chunk.add_text(f.id, id);
            chunk.add_text(f.kind, KIND_BODY);
            chunk.add_i64(f.first_msg, 0);
            chunk.add_i64(f.created_at, 5);
            chunk.add_text(f.harness, harness);
            chunk.add_text(f.cwd, cwd);
            chunk.add_text(f.title, format!("title {id}"));
            chunk.add_text(f.body, body);
            writer.add_document(chunk).unwrap();
        };
        add(
            &mut writer,
            "s-colon",
            "claude",
            "/Users/ember/dev/allgame",
            "error: foo:bar failed at ~/dev/x:123 with std::io::Error and path::PathBuf",
        );
        add(
            &mut writer,
            "s-prose",
            "claude",
            "/w",
            "the agent's build: `make --release` can't start it, argv[0] -> Vec<u8>",
        );
        add(
            &mut writer,
            "s-allgame",
            "codex",
            "/Users/ember/dev/allgame",
            "steward the claude_resident bot in ~/dev/allgame: its harness, context/continuity work, open threads, and the Yue kimi resident",
        );
        writer.commit().unwrap();

        for q in [
            "foo:bar",
            "error: foo:bar",
            "~/dev/x:123",
            "std::io::Error",
            "path::PathBuf",
            "harness:claude std::io::Error",
            "title:\"title s-colon\" foo:bar",
            "(foo:bar OR nonexistent:thing)",
        ] {
            let hits = text_search_indexed(&dir, q, 10).unwrap_or_else(|e| panic!("query {q:?} failed: {e:#}"));
            assert_eq!(hits.len(), 1, "query {q:?} hits={hits:?}");
            assert_eq!(hits[0].id, "s-colon", "query {q:?}");
        }

        for q in [
            "it can't start",
            "agent's build",
            "argv[0]",
            "Vec<u8> start",
            "`make`",
            "make --release",
            "argv -> make",
            "start - build",
            "build^2 can't",
            "(can't start) AND make",
            "created_at:[0 TO 10] can't",
        ] {
            let hits = text_search_indexed(&dir, q, 10).unwrap_or_else(|e| panic!("query {q:?} failed: {e:#}"));
            let ids: Vec<_> = hits.iter().map(|h| h.id.as_str()).collect();
            assert_eq!(ids, ["s-prose"], "query {q:?}");
        }
        for q in ["(can't", "\"can't", "can't AND"] {
            assert!(text_search_indexed(&dir, q, 10).is_err(), "query {q:?} is unfinished");
        }

        // Field filter still narrows: s-colon is claude, not codex.
        assert!(text_search_indexed(&dir, "harness:codex std::io::Error", 10)
            .unwrap()
            .is_empty());

        // Real-world `cv pack` prompt with ~/dev/allgame: and slashes never crashes.
        let pack_hits = text_search_indexed(
            &dir,
            "steward the claude_resident bot in ~/dev/allgame: its harness, context/continuity work, open threads, and the Yue kimi resident",
            10,
        )
        .unwrap();
        assert_eq!(pack_hits.len(), 1);
        assert_eq!(pack_hits[0].id, "s-allgame");

        // Degenerate bare colon does not crash and does not match everything.
        assert!(text_search_indexed(&dir, ":", 10).unwrap().is_empty());

        // Broken parentheses alongside a colon still surface as invalid query syntax.
        let broken = text_search_indexed(&dir, "foo:bar (", 10).unwrap_err();
        assert!(crate::is_invalid_text_query(&broken));
    }

    /// A body winner displays its session's meta document, a meta winner itself; a document the
    /// writer did not shape (no kind, no metadata, reordered fields) fails the query and names
    /// `cv index --rebuild` instead of being read through a fallback.
    #[test]
    fn winner_projection_reads_current_metadata_and_refuses_other_layouts() {
        use std::sync::Arc;
        let _home = IsolatedHome::new();
        let search = |docs: Vec<TantivyDocument>, filter: crate::SearchFilter<'_>| {
            let dir = tmpdir();
            let (index, f) = open_or_create(&dir).unwrap();
            let mut writer = open_writer(&index, 15_000_000).unwrap();
            for doc in docs {
                writer.add_document(doc).unwrap();
            }
            writer.commit().unwrap();
            drop(writer);
            let searcher = index.reader().unwrap().searcher();
            let decisions = Arc::new(MetadataDecisions::new(&searcher, &f, filter));
            ranked_search(&index, &f, &searcher, "needle", 10, filter, decisions)
        };
        let f = open_or_create(&tmpdir()).unwrap().1;
        let current = || {
            vec![
                tantivy::doc!(f.id => "current", f.kind => KIND_BODY, f.body => "needle", f.preview => "discarded".repeat(131072)),
                tantivy::doc!(f.id => "current", f.kind => KIND_META, f.harness => "codex", f.preview => "current preview", f.title => "current title"),
                tantivy::doc!(f.id => "titled", f.kind => KIND_META, f.harness => "codex", f.title => "needle", f.preview => "titled preview"),
            ]
        };
        for filter in [
            crate::SearchFilter::default(),
            crate::SearchFilter {
                harness: Some("codex"),
                ..Default::default()
            },
        ] {
            let actual = search(current(), filter).unwrap();
            let recorded = [
                r#"{"id":"titled","harness":"codex","cwd":null,"title":"needle","score":0.9808292,"snippet":"titled preview","created_at":null,"updated_at":null,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
                r#"{"id":"current","harness":"codex","cwd":null,"title":"current title","score":0.53945607,"snippet":"current preview","created_at":null,"updated_at":null,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
            ];
            assert_eq!(
                serde_json::to_string(&actual).unwrap(),
                format!("[{}]", recorded.join(","))
            );
        }
        for (broken, filter) in [
            (
                tantivy::doc!(f.id => "body-only", f.kind => KIND_BODY, f.body => "needle"),
                crate::SearchFilter::default(),
            ),
            (
                tantivy::doc!(f.id => "body-only", f.kind => KIND_BODY, f.harness => "codex", f.body => "needle"),
                crate::SearchFilter {
                    harness: Some("codex"),
                    ..Default::default()
                },
            ),
            (
                tantivy::doc!(f.id => "missing-kind", f.body => "needle"),
                crate::SearchFilter::default(),
            ),
            (
                tantivy::doc!(f.title => "reordered", f.id => "reordered", f.kind => KIND_BODY, f.body => "needle"),
                crate::SearchFilter::default(),
            ),
        ] {
            let mut docs = current();
            docs.push(broken);
            let error = format!("{:#}", search(docs, filter).unwrap_err());
            assert!(error.contains("cv index --rebuild"), "{error}");
        }
    }

    #[test]
    fn ranked_metadata_work_is_shared_across_many_segments() {
        use std::sync::{atomic::Ordering, Arc};
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        for i in 0..128 {
            let accepted = i < 4;
            writer
                .add_document(tantivy::doc!(f.id => format!("session-{i:03}"), f.kind => KIND_META,
                f.harness => if accepted { "codex" } else { "claude" },
                f.cwd => if accepted { "/current/project" } else { "/outside" },
                f.title => format!("current title {i}"), f.preview => format!("current preview {i}"),
                f.created_at => 11i64, f.updated_at => 22i64))
                .unwrap();
        }
        writer.commit().unwrap();
        for _ in 0..16 {
            for i in 0..128 {
                writer
                    .add_document(tantivy::doc!(f.id => format!("session-{i:03}"), f.kind => KIND_BODY,
                    f.body => if i < 4 { "needle padding padding" } else { "needle needle needle" },
                    f.harness => "old-harness", f.cwd => "/stale", f.preview => "stale preview"))
                    .unwrap();
            }
            writer.commit().unwrap();
        }
        drop(writer);
        let reader = index.reader().unwrap();
        let searcher = reader.searcher();
        assert_eq!(searcher.segment_readers().len(), 17);
        let filter = crate::SearchFilter {
            harness: Some("codex"),
            cwd: Some("current/proj"),
            ..Default::default()
        };
        let decisions = Arc::new(MetadataDecisions::new(&searcher, &f, filter));
        let actual = ranked_search(&index, &f, &searcher, "needle", 10, filter, decisions.clone()).unwrap();
        // Recorded: the current metadata, not the stale body fields, admits and labels each hit.
        let recorded = [
            r#"{"id":"session-000","harness":"codex","cwd":"/current/project","title":"current title 0","score":0.059323233,"snippet":"current preview 0","created_at":11,"updated_at":22,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
            r#"{"id":"session-001","harness":"codex","cwd":"/current/project","title":"current title 1","score":0.059323233,"snippet":"current preview 1","created_at":11,"updated_at":22,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
            r#"{"id":"session-002","harness":"codex","cwd":"/current/project","title":"current title 2","score":0.059323233,"snippet":"current preview 2","created_at":11,"updated_at":22,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
            r#"{"id":"session-003","harness":"codex","cwd":"/current/project","title":"current title 3","score":0.059323233,"snippet":"current preview 3","created_at":11,"updated_at":22,"parent_id":null,"agent_id":null,"workflow":null,"more_agents":0}"#,
        ];
        assert_eq!(
            serde_json::to_string(&actual).unwrap(),
            format!("[{}]", recorded.join(","))
        );
        assert_eq!(actual.len(), 4);
        let queries = decisions.observed.queries.load(Ordering::Relaxed);
        let reads = decisions.observed.stored_reads.load(Ordering::Relaxed);
        // The shared pass is paid once per index state, not per hit (a per-segment lookup would
        // spend 16 * 128 + 4): exact counts are the implementation's business, the ceiling is the point.
        assert!(queries <= 129, "shared lookup queries {queries}");
        assert!(reads <= 128, "stored reads {reads}");
        assert_eq!(decisions.observed.winner_body_reads.load(Ordering::Relaxed), 0);
        assert_eq!(decisions.observed.winner_metadata_reads.load(Ordering::Relaxed), 4);
        assert!(decisions.cache.lock().unwrap().len() <= 129);
        // A top-three cutoff still compares exact scores/ties and current stored previews.
        let top = text_search_indexed_filtered(&dir, "needle", 3, filter).unwrap();
        assert_eq!(
            serde_json::to_string(&top).unwrap(),
            format!("[{}]", recorded[..3].join(","))
        );
        assert!(text_search_indexed_filtered(
            &dir,
            "needle",
            3,
            crate::SearchFilter {
                harness: Some("codex"),
                cwd: Some("CURRENT"),
                ..Default::default()
            }
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn ranked_sessions_filter_before_cutoff_using_current_metadata() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        for i in 0..100 {
            writer.add_document(tantivy::doc!(f.id => format!("unwanted-{i}"), f.kind => KIND_BODY, f.body => "needle needle needle", f.harness => "claude", f.cwd => "/outside/project")).unwrap();
            writer.add_document(tantivy::doc!(f.id => format!("unwanted-{i}"), f.kind => KIND_META, f.harness => "claude", f.cwd => "/outside/project")).unwrap();
        }
        // A resumed body keeps the cwd it was indexed under; the meta doc is current.
        writer.add_document(tantivy::doc!(f.id => "wanted", f.kind => KIND_BODY, f.body => "needle padding padding", f.harness => "codex", f.cwd => "/stale/path")).unwrap();
        writer.add_document(tantivy::doc!(f.id => "wanted", f.kind => KIND_META, f.title => "metaneedle", f.harness => "codex", f.cwd => "/repo/mixed.Path/project", f.preview => "current preview")).unwrap();
        writer.commit().unwrap();
        drop(writer);
        for filter in [
            crate::SearchFilter {
                harness: Some("codex"),
                cwd: None,
                ..Default::default()
            },
            crate::SearchFilter {
                harness: None,
                cwd: Some("mixed.Path/proj"),
                ..Default::default()
            },
            crate::SearchFilter {
                harness: Some("codex"),
                cwd: Some("mixed.Path/proj"),
                ..Default::default()
            },
        ] {
            let hits = text_search_indexed_filtered(&dir, "needle", 1, filter).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].id, "wanted");
            assert_eq!(hits[0].snippet, "current preview");
            let hits = text_search_indexed_filtered(&dir, "metaneedle", 1, filter).unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].harness, "codex");
            assert_eq!(hits[0].cwd.as_deref(), Some("/repo/mixed.Path/project"));
            assert_eq!(hits[0].snippet, "current preview");
        }
        for cwd in ["MIXED", "/stale/path"] {
            assert!(text_search_indexed_filtered(
                &dir,
                "needle",
                1,
                crate::SearchFilter {
                    harness: None,
                    cwd: Some(cwd),
                    ..Default::default()
                }
            )
            .unwrap()
            .is_empty());
        }
    }

    #[test]
    fn live_snippets_are_enriched_only_for_selected_hits() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let refs: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|id| sref(id, "common title", write_claude(&sdir, id, "common originalbody")))
            .collect();
        index_refs(&dir, &refs, false).unwrap();
        let mut hits = text_search_indexed(&dir, "common", 10).unwrap();
        assert_eq!(hits.len(), 2);
        let untouched = hits[1].snippet.clone();
        for r in &refs {
            write_claude(&sdir, &r.id, "common replacementbody");
        }
        enrich_text_snippets(&dir, "common", crate::Scope::Exchange, &mut hits[..1]).unwrap();
        assert!(hits[0].snippet.contains("replacementbody"));
        assert_eq!(hits[1].snippet, untouched);
        assert!(hits[1].snippet.contains("originalbody"));
    }

    #[test]
    fn index_and_search_with_live_snippets() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let b1 = "We built a full text search engine with tantivy and BM25 scoring.";
        let b2 = "Loading dataframes and grouping by columns in pandas.";
        let p1 = write_claude(&sdir, "a1", b1);
        let p2 = write_claude(&sdir, "b2", b2);
        let refs = vec![sref("a1", "Rust tantivy index", p1), sref("b2", "Python pandas", p2)];
        let n = index_refs(&dir, &refs, false).unwrap();
        assert_eq!(n, 2);

        // Term unique to the first doc; snippet is generated live from the session file.
        let hits = text_search(&dir, "tantivy", 10).unwrap();
        assert_eq!(hits.len(), 1, "expected exactly one match for 'tantivy'");
        assert_eq!(hits[0].id, "a1");
        assert!(
            hits[0].snippet.contains("tantivy"),
            "live snippet should mention the term: {:?}",
            hits[0].snippet
        );
        // Dates come straight off the index now (no corpus re-discovery).
        assert_eq!(hits[0].created_at, Some(1));
        assert_eq!(hits[0].updated_at, Some(2));

        let hits = text_search(&dir, "pandas", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "b2");

        // Fielded query restricts by harness.
        let hits = text_search(&dir, "harness:claude pandas", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].harness, "claude");

        // Conjunction-by-default: a term present in neither yields nothing.
        assert!(text_search(&dir, "kubernetes", 10).unwrap().is_empty());
    }

    #[test]
    fn persisted_tool_output_files_are_indexed_and_snippeted() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        // Claude Code parks a too-large tool output in `<session>/tool-results/<id>.txt` and leaves
        // only a stub (pointer + preview) in the transcript. The marker word exists ONLY in the file.
        let tr = sdir.join("p1").join("tool-results");
        std::fs::create_dir_all(&tr).unwrap();
        let file = tr.join("abc123.txt");
        // Past a MiB of output (the index once kept only that much of it), and across a piece.
        std::fs::write(
            &file,
            format!(
                "line one\n{}\nthe zanzibar constant appears only on disk\nline three\n",
                "filler ".repeat(3 << 20 >> 3)
            ),
        )
        .unwrap();
        let stub = format!(
            "<persisted-output>\nOutput too large (66KB). Full output saved to: {}\n\nPreview (first 2KB):\nline one\n</persisted-output>",
            file.display()
        );
        let p = sdir.join("p1.jsonl");
        let lines = [
            serde_json::json!({"type":"user","uuid":"u0","sessionId":"p1","timestamp":"2026-09-19T00:00:00Z",
                "message":{"role":"user","content":"run the harvester"}}),
            serde_json::json!({"type":"assistant","uuid":"a0","parentUuid":"u0","sessionId":"p1","timestamp":"2026-09-19T00:00:01Z",
                "message":{"role":"assistant","model":"m","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"harvest"}}]}}),
            serde_json::json!({"type":"user","uuid":"u1","parentUuid":"a0","sessionId":"p1","timestamp":"2026-09-19T00:00:02Z",
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":stub}]}}),
        ];
        std::fs::write(&p, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
        index_refs(&dir, &[sref("p1", "harvest run", p.display().to_string())], false).unwrap();

        let hits = text_search(&dir, "zanzibar", 10).unwrap();
        assert_eq!(
            hits.len(),
            1,
            "a word that lives only in the persisted file is findable"
        );
        assert_eq!(hits[0].id, "p1");
        assert!(
            hits[0].snippet.contains("zanzibar"),
            "the live snippet scans the file too: {:?}",
            hits[0].snippet
        );
    }

    /// A tool result can print anything, including a stub that names a private file. Only a file
    /// Claude Code would have spilled for a session of this store is read into the index; a
    /// forged claim is neither indexed nor a reason to fail the session.
    #[test]
    fn a_stub_naming_a_file_outside_the_store_is_not_read_into_the_index() {
        let _home = IsolatedHome::new();
        let (dir, sdir, private) = (tmpdir(), tmpdir(), tmpdir());
        let secret = private.join("credentials");
        std::fs::write(&secret, "zqprivatetoken").unwrap();
        let spilled = sdir.join("forged").join("tool-results").join("real.txt");
        std::fs::create_dir_all(spilled.parent().unwrap()).unwrap();
        std::fs::write(&spilled, "zqspilledword").unwrap();
        let stub = |path: &str| {
            format!("<persisted-output>\nOutput too large (1KB). Full output saved to: {path}\n\nPreview (first 2KB):\nzqpreview\n</persisted-output>")
        };
        let result = |uuid: &str, content: String| {
            serde_json::json!({"type":"user","uuid":uuid,"sessionId":"forged",
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":uuid,"content":content}]}})
        };
        let long_tail = format!("{}/{}", sdir.display(), "t".repeat(9000));
        let lines = [
            result("u1", stub(&secret.to_string_lossy())),
            result(
                "u2",
                stub(&format!(
                    "{}/forged/tool-results/../../../{}",
                    sdir.display(),
                    secret.display()
                )),
            ),
            result("u3", stub(&long_tail)),
            result("u4", stub(&spilled.to_string_lossy())),
        ];
        let path = sdir.join("forged.jsonl");
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let swept = sweep(
            &dir,
            vec![sref("forged", "forged", path.to_string_lossy().into_owned())],
            false,
        )
        .unwrap();
        assert_eq!((swept.changed, swept.errors), (1, 0));
        assert_eq!(text_search(&dir, "zqspilledword", 10).unwrap().len(), 1);
        assert_eq!(text_search(&dir, "zqpreview", 10).unwrap().len(), 1);
        assert!(text_search(&dir, "zqprivatetoken", 10).unwrap().is_empty());
    }

    #[test]
    fn adopted_output_read_sets_invalidate_search_and_survive_resume() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        // Adoption retains an absolute pointer into a different parent's directory.
        let file = sdir.join("first-parent").join("tool-results").join("output.txt");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let stub = format!(
            "<persisted-output>\nFull output saved to: {}\n\nPreview (first 2KB):\npreview\n</persisted-output>",
            file.display()
        );
        let p = sdir.join("adopted.jsonl");
        let mut lines = vec![serde_json::json!({"type":"user","uuid":"tool","sessionId":"adopted",
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":stub}]}})];
        for i in 0..60 {
            lines.push(
                serde_json::json!({"type":"user","uuid":format!("u{i}"),"sessionId":"adopted",
                "message":{"role":"user","content":"body ".repeat(100)}}),
            );
        }
        std::fs::write(&p, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
        let r = sref("adopted", "adopted", p.display().to_string());
        let grams = tmpdir();
        let refresh = || {
            let fts = sweep(&dir, vec![r.clone()], false).unwrap();
            let exact = crate::trigram::sync_sessions(&grams, std::slice::from_ref(&r), false).unwrap();
            assert!(exact.unreadable.is_empty());
            assert_eq!(
                fts.changed, exact.indexed,
                "both indexes must observe the same source revision"
            );
            fts
        };
        let matches = |word| {
            let fts_hits = text_search(&dir, word, 10).unwrap();
            let opts = crate::trigram::TrigramOptions {
                live: crate::LiveRead::Frozen,
                ..Default::default()
            };
            let exact = crate::trigram::search(&grams, word, opts, std::slice::from_ref(&r), None).unwrap();
            assert_eq!(fts_hits.len(), exact.hits.len(), "search results for {word}");
            fts_hits.len()
        };
        std::fs::write(&file, "zanzibar").unwrap();
        assert_eq!(refresh().changed, 1);
        assert_eq!(matches("zanzibar"), 1);
        assert_eq!(refresh().changed, 0);
        use std::io::Write;
        let appended = serde_json::json!({"type":"user","uuid":"last","sessionId":"adopted",
            "message":{"role":"user","content":"appendmarker"}});
        writeln!(std::fs::OpenOptions::new().append(true).open(&p).unwrap(), "{appended}").unwrap();
        let appended = refresh();
        assert_eq!((appended.changed, appended.resumed), (1, 1));
        std::fs::write(&file, "kilimanj").unwrap(); // Same length, prefix output was reused above.
        let base = cv_core::source::Probe::default().snapshot(&r);
        assert!(cv_core::catalog::AffordanceTable::load()
            .counts_with_source(&r, &base)
            .is_some());
        assert!(!cv_core::events::SyncTable::load().needs_ingest(
            &r,
            &base,
            &Default::default(),
            &mut cv_core::source::Probe::default()
        ));
        let changed = refresh();
        assert_eq!((changed.changed, changed.resumed), (1, 0));
        assert_eq!(matches("zanzibar"), 0);
        assert_eq!(matches("kilimanj"), 1);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(refresh().changed, 1);
        assert_eq!(matches("kilimanj"), 0);
        assert_eq!(refresh().changed, 0);
        std::fs::write(&file, "zanzibar").unwrap(); // The resumed read set retains absence too.
        assert_eq!(refresh().changed, 1);
        assert_eq!(matches("zanzibar"), 1);
        assert_eq!(refresh().changed, 0);
    }

    #[test]
    fn directory_wire_sweep_resumes_and_keeps_events_counts_and_search_exact() {
        use std::io::Write as _;
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let wire = sdir.join("agents/main/wire.jsonl");
        std::fs::create_dir_all(wire.parent().unwrap()).unwrap();
        let controls = sdir.join("state.json");
        std::fs::write(&controls, "{\"cwd\":\"/before\"}").unwrap();
        let line = format!(
            "{}\n",
            serde_json::json!({"type":"context.append_message",
            "message":{"role":"user","content":"zanzibar"}})
        );
        std::fs::write(&wire, line.repeat(8192)).unwrap();
        let r = cv_core::SessionRef::new("directory", cv_core::Harness::KimiCode, &*sdir);
        let refresh = |rebuild| sweep(&dir, vec![r.clone()], rebuild).unwrap();
        assert_eq!(refresh(false).changed, 1);
        assert_eq!(refresh(false).changed, 0);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&wire)
            .unwrap()
            .write_all(format!("{}{}\n{}\n{}\n", line.repeat(4),
                serde_json::json!({"type":"context.append_loop_event","event":{"type":"step.begin","uuid":"s"}}),
                serde_json::json!({"type":"context.append_loop_event","event":{"type":"tool.call","uuid":"t","stepUuid":"s","toolCallId":"t","name":"Read","args":{"path":"/before/a.rs"}}}),
                serde_json::json!({"type":"context.append_loop_event","event":{"type":"step.end","uuid":"s"}})).as_bytes())
            .unwrap();
        let appended = refresh(false);
        assert_eq!((appended.changed, appended.resumed), (1, 1));
        let source = cv_core::source::Probe::default().snapshot(&r);
        assert!(!cv_core::events::needs_ingest(&r));
        let counts = cv_core::catalog::AffordanceTable::load()
            .counts_with_source(&r, &source)
            .unwrap();
        let before = observe(&dir, std::slice::from_ref(&r), &["zanzibar".into()]);
        let rows = cv_core::events::events_for("kimi-code", &r.id, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "file_read");
        let events = format!("{rows:?}");
        assert_eq!(refresh(true).resumed, 0);
        assert_eq!(counts, cv_core::catalog::AffordanceTable::load().counts(&r).unwrap());
        assert_eq!(before, observe(&dir, std::slice::from_ref(&r), &["zanzibar".into()]));
        assert_eq!(
            events,
            format!("{:?}", cv_core::events::events_for("kimi-code", &r.id, None).unwrap())
        );
        std::fs::write(&controls, "{\"cwd\":\"/changed\"}").unwrap();
        let changed = refresh(false);
        assert_eq!((changed.changed, changed.resumed), (1, 0));
        assert_eq!(refresh(false).changed, 0);
    }

    /// Grok appends to `updates.jsonl` on every turn: that growth resumes the mark (with the
    /// enrichment of the tools the turn added), keeps a whole sweep's docs, events and counts,
    /// and declines when it revises a tool the prefix emitted; growth alone rereads.
    #[test]
    fn grok_turns_resume_across_update_growth_and_decline_on_a_revised_tool() {
        use std::io::Write as _;
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let session = sdir.join("group/grok-session");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(
            session.join("summary.json"),
            serde_json::json!({"info":{"id":"grok-session","cwd":"/work"},"created_at":"2026-10-01T00:00:00Z"})
                .to_string(),
        )
        .unwrap();
        let (history, updates) = (session.join("chat_history.jsonl"), session.join("updates.jsonl"));
        let append = |path: &Path, lines: &[serde_json::Value]| {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .unwrap();
            for line in lines {
                writeln!(file, "{line}").unwrap();
            }
        };
        let user = |text: &str| serde_json::json!({"type":"user","content":[{"type":"text","text":text}]});
        let call = |id: &str| {
            serde_json::json!({"type":"assistant","content":"","tool_calls":[{"id":id,"name":"read_file",
                "arguments":"{\"target_file\":\"a.rs\"}"}]})
        };
        let result = |id: &str| serde_json::json!({"type":"tool_result","tool_call_id":id,"content":"zanzibar body"});
        let update = |id: &str, title: &str, status: Option<&str>| {
            let mut u = serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":id,"title":title});
            if let Some(status) = status {
                u["status"] = status.into();
            }
            serde_json::json!({"method":"session/update","params":{"update":u}})
        };
        let chunk =
            serde_json::json!({"method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk"}}});
        let hook = serde_json::json!({"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"hook_execution",
            "event_name":"stop","runs":[{"name":"check","status":{"status":"success"}}]}}});
        append(&history, &[user("zanzibar first"), call("c1"), result("c1")]);
        append(
            &updates,
            &[
                chunk.clone(),
                update("c1", "Read a", None),
                update("c1", "Read a", Some("completed")),
            ],
        );
        let r = cv_core::SessionRef::new("grok-session", cv_core::Harness::Grok, &*session);
        let refresh = |rebuild| sweep(&dir, vec![r.clone()], rebuild).unwrap();
        let exact = || {
            let counts = cv_core::catalog::AffordanceTable::load().counts(&r).unwrap();
            let before = observe(&dir, std::slice::from_ref(&r), &["zanzibar".into()]);
            let events = format!("{:?}", cv_core::events::events_for("grok", &r.id, None).unwrap());
            assert_eq!(refresh(true).resumed, 0);
            assert_eq!(counts, cv_core::catalog::AffordanceTable::load().counts(&r).unwrap());
            assert_eq!(before, observe(&dir, std::slice::from_ref(&r), &["zanzibar".into()]));
            assert_eq!(
                events,
                format!("{:?}", cv_core::events::events_for("grok", &r.id, None).unwrap())
            );
        };
        assert_eq!(refresh(false).changed, 1);
        assert_eq!(refresh(false).changed, 0);
        // A turn with a new tool, streamed chunks and a hook run: resumed.
        append(&updates, &[chunk.clone(), update("c2", "Read b", None), hook.clone()]);
        append(&history, &[user("zanzibar second"), call("c2")]);
        let turn = refresh(false);
        assert_eq!((turn.changed, turn.resumed), (1, 1));
        exact();
        // The open call completes (its result follows): only the result renders the status.
        append(&updates, &[update("c2", "Read b", Some("failed"))]);
        append(&history, &[result("c2")]);
        let completed = refresh(false);
        assert_eq!((completed.changed, completed.resumed), (1, 1));
        exact();
        // Growth of the updates alone admits nothing: the hook run is counted.
        append(&updates, &[hook]);
        let grown = refresh(false);
        assert_eq!((grown.changed, grown.resumed), (1, 0));
        assert_eq!(refresh(false).changed, 0);
        // An update that renames a tool the prefix rendered declines the mark.
        append(&updates, &[update("c1", "Read a again", Some("completed"))]);
        append(&history, &[user("zanzibar third")]);
        let revised = refresh(false);
        assert_eq!((revised.changed, revised.resumed), (1, 0));
        exact();
    }

    #[test]
    fn conditional_fork_read_sets_track_new_and_rewritten_siblings() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let p = sdir.join("fork.jsonl");
        let copied = serde_json::json!({"type":"user","uuid":"shared","sessionId":"fork",
            "timestamp":"2026-09-19T00:00:00Z","message":{"role":"user","content":"forkbody"}});
        let queued = serde_json::json!({"type":"queue-operation","timestamp":"2026-09-19T01:00:00Z"});
        std::fs::write(&p, format!("{queued}\n{copied}\n")).unwrap();
        let r = sref("fork", "fork", p.display().to_string());
        let refresh = || sweep(&dir, vec![r.clone()], false).unwrap();
        let counts = || cv_core::catalog::AffordanceTable::load().counts(&r).unwrap();
        assert_eq!(refresh().changed, 1);
        assert_eq!(counts().get(&cv_core::affordance::Kind::Fork).copied().unwrap_or(0), 0);
        assert_eq!(refresh().changed, 0);
        let sibling = sdir.join("source.jsonl");
        std::fs::write(&sibling, format!("{copied}\n")).unwrap();
        assert_eq!(refresh().changed, 1);
        assert_eq!(counts().get(&cv_core::affordance::Kind::Fork), Some(&1));
        assert_eq!(refresh().changed, 0);
        let directory_mtime = std::fs::metadata(&*sdir).unwrap().modified().unwrap();
        std::fs::write(&sibling, format!("{copied}\n").replace("shared", "other!")).unwrap();
        assert_eq!(std::fs::metadata(&*sdir).unwrap().modified().unwrap(), directory_mtime);
        assert_eq!(refresh().changed, 1);
        assert_eq!(counts().get(&cv_core::affordance::Kind::Fork).copied().unwrap_or(0), 0);
        assert_eq!(refresh().changed, 0);
    }

    /// One project directory of 48 sessions, two of them forks (inferred from their siblings'
    /// heads) of a third: an append to any one session rereads that session alone (its siblings
    /// are append-only dependencies of the forks), while a new session in the directory still
    /// rereads the forks, whose source it could be.
    #[test]
    fn an_append_to_one_of_48_siblings_rereads_one() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let copied = serde_json::json!({"type":"user","uuid":"shared","sessionId":"source",
            "timestamp":"2026-09-19T00:00:00Z","message":{"role":"user","content":"sourcebody"}});
        let queued = serde_json::json!({"type":"queue-operation","timestamp":"2026-09-19T01:00:00Z"});
        let mut refs = Vec::new();
        let source = sdir.join("source.jsonl");
        std::fs::write(&source, format!("{copied}\n")).unwrap();
        refs.push(sref("source", "source", source.display().to_string()));
        for fork in ["fork-a", "fork-b"] {
            let p = sdir.join(format!("{fork}.jsonl"));
            std::fs::write(&p, format!("{queued}\n{copied}\n")).unwrap();
            refs.push(sref(fork, fork, p.display().to_string()));
        }
        for i in 0..45 {
            let id = format!("plain-{i}");
            refs.push(sref(&id, &id, write_claude(&sdir, &id, &format!("plain body {i}"))));
        }
        assert_eq!(refs.len(), 48);
        let refresh = |refs: &[cv_core::SessionRef]| sweep(&dir, refs.to_vec(), false).unwrap();
        assert_eq!(refresh(&refs).changed, 48);
        let fork = refs[1].clone();
        let forks = || cv_core::catalog::AffordanceTable::load().counts(&fork).unwrap();
        assert_eq!(forks().get(&cv_core::affordance::Kind::Fork), Some(&1));
        assert_eq!(refresh(&refs).changed, 0);
        let append = |p: &Path, id: &str| {
            let line = serde_json::json!({"type":"user","uuid":format!("{id}-more"),"sessionId":id,
                "message":{"role":"user","content":"appended"}});
            let mut file = std::fs::OpenOptions::new().append(true).open(p).unwrap();
            std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes()).unwrap();
        };
        // A fork resumed after a sibling grew publishes a record that admits that growth too.
        for r in [&refs[10], &refs[0], &refs[2], &refs[20], &refs[1], &refs[0], &refs[30]] {
            append(&r.path, &r.id);
            assert_eq!(refresh(&refs).changed, 1, "an append to {}", r.id);
        }
        assert_eq!(forks().get(&cv_core::affordance::Kind::Fork), Some(&1));
        let late = sref("late", "late", write_claude(&sdir, "late", "late body"));
        refs.push(late);
        assert_eq!(refresh(&refs).changed, 3, "the new session and the two forks");
    }

    #[test]
    fn guarded_empty_kimi_sweep_skips_without_parse_or_writer_work() {
        let _home = IsolatedHome::new();
        let (dir, base) = (tmpdir(), tmpdir());
        let session = base.join("empty-kimi");
        std::fs::create_dir(&session).unwrap();
        let path = session.join("context.jsonl");
        std::fs::write(&path, []).unwrap();
        let r = cv_core::SessionRef::new("empty-kimi", cv_core::Harness::Kimi, &session);
        let cold = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((cold.changed, cold.errors), (1, 0));
        let before = observe(&dir, std::slice::from_ref(&r), &[]);
        let warm = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!(
            (warm.changed, warm.errors, warm.observed.work),
            (0, 0, SweepWork::default())
        );
        assert_eq!(before, observe(&dir, std::slice::from_ref(&r), &[]));
        std::fs::write(&path, "\n").unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 1);
        std::fs::write(&path, []).unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 1);
        #[cfg(unix)]
        {
            let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
            let replacement = session.join("replacement");
            std::fs::write(&replacement, []).unwrap();
            std::fs::File::open(&replacement)
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(mtime))
                .unwrap();
            std::fs::rename(&replacement, &path).unwrap();
            assert_eq!(
                sweep(&dir, vec![r.clone()], false).unwrap().changed,
                1,
                "same-tuple replacement misses identity guard"
            );
        }
        let warm = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((warm.changed, warm.observed.work), (0, SweepWork::default()));
        assert_eq!(
            observe(&dir, std::slice::from_ref(&r), &[]),
            whole_sweep(std::slice::from_ref(&r), &[])
        );
    }

    #[test]
    fn incremental_skips_unchanged_and_reaps_missing() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "x", "alpha beta gamma");
        // Seed the index with one session.
        index_refs(&dir, &[sref("x", "first", p.clone())], false).unwrap();
        assert_eq!(text_search(&dir, "alpha", 10).unwrap().len(), 1);

        // A direct full-rebuild replaces contents (old doc gone).
        let p2 = write_claude(&sdir, "y", "delta epsilon");
        index_refs(&dir, &[sref("y", "second", p2)], false).unwrap();
        assert!(text_search(&dir, "alpha", 10).unwrap().is_empty());
        assert_eq!(text_search(&dir, "delta", 10).unwrap().len(), 1);
    }

    /// Rewrite a file with its own byte-identical content — bumping mtime (the OS stamps "now" on
    /// write) while leaving size unchanged. Set a distinct time explicitly so this works on
    /// filesystems whose write timestamps have coarse resolution.
    fn bump_mtime(path: &str) {
        let content = std::fs::read(path).unwrap();
        let before = std::fs::metadata(path).unwrap().len();
        let next_mtime = std::fs::metadata(path).unwrap().modified().unwrap() + std::time::Duration::from_secs(1);
        std::fs::write(path, &content).unwrap();
        std::fs::File::open(path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(next_mtime))
            .unwrap();
        assert_eq!(
            std::fs::metadata(path).unwrap().len(),
            before,
            "bump_mtime must not change size"
        );
    }

    /// Append a line to a session transcript (size grows) — a real content change.
    fn append(path: &str, extra: &str) {
        use std::io::Write as _;
        let line = serde_json::json!({
            "type": "user",
            "uuid": "append",
            "message": { "role": "user", "content": extra }
        });
        let before = std::fs::metadata(path).unwrap().len();
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(f, "{line}").unwrap();
        assert!(
            std::fs::metadata(path).unwrap().len() > before,
            "append must grow the file"
        );
    }

    /// Equal length does not establish equal content. Same-size edits update search results;
    /// timestamp changes conservatively re-index, while unchanged sources skip.
    #[test]
    fn incremental_detects_same_size_rewrites_and_mtime_changes() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let p1 = write_claude(&sdir, "s1", "alpha session one body");
        let p2 = write_claude(&sdir, "s2", "beta session two body");
        let refs = || vec![sref("s1", "one", p1.clone()), sref("s2", "two", p2.clone())];

        // Initial index: both sessions are new → both indexed.
        assert_eq!(
            index_refs_incremental(&dir, &refs()).unwrap(),
            2,
            "first pass indexes both new sessions"
        );

        assert_eq!(
            index_refs_incremental(&dir, &refs()).unwrap(),
            0,
            "unchanged sources skip"
        );

        let original = std::fs::read_to_string(&p1).unwrap();
        let edited = original.replace("alpha", "omega");
        assert_eq!(edited.len(), original.len());
        std::fs::write(&p1, edited).unwrap();
        bump_mtime(&p1);
        assert_eq!(
            index_refs_incremental(&dir, &refs()).unwrap(),
            1,
            "same-size rewrite re-indexes"
        );
        assert!(text_search(&dir, "alpha", 10).unwrap().is_empty());
        assert_eq!(text_search(&dir, "omega", 10).unwrap().len(), 1);

        // Byte-identical rewrites still require a pass: file metadata cannot establish equality.
        bump_mtime(&p1);
        bump_mtime(&p2);
        let reindexed = index_refs_incremental(&dir, &refs()).unwrap();
        assert_eq!(reindexed, 2, "mtime changes conservatively re-index both sources");

        // Append to exactly one session (size grows) → that one re-indexes, the other still skips.
        append(&p2, "gamma appended tail");
        let reindexed = index_refs_incremental(&dir, &refs()).unwrap();
        assert_eq!(
            reindexed, 1,
            "a real append (size grew) must re-index exactly the appended session — got {reindexed}"
        );
        // And the appended content is now searchable.
        let hits = text_search(&dir, "gamma", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "s2");
    }

    #[test]
    fn copied_session_sweep_matches_resolver_authority_and_clean_oracle() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let oracle = tmpdir();
        let older_path = write_claude_msgs(&home.home, "old-copy", &[("user", "sapphire old body")]);
        let newer_path = write_claude_msgs(&home.home, "new-copy", &[("user", "amber newest body")]);
        let mut older = sref("shared", "old title", older_path);
        let mut newer = sref("shared", "new title", newer_path);
        older.updated_at = chrono::DateTime::from_timestamp(1, 0);
        newer.updated_at = chrono::DateTime::from_timestamp(2, 0);
        let first = sweep(&dir, vec![older.clone(), newer.clone()], true).unwrap();
        assert_eq!((first.total, first.copies, first.changed), (2, 1, 1));
        index_refs(&oracle, std::slice::from_ref(&newer), false).unwrap();
        assert_eq!(all_docs(&dir), all_docs(&oracle));
        assert_eq!(
            text_search_ids(&dir, "amber").unwrap(),
            HashSet::from(["shared".to_owned()])
        );
        assert!(text_search_ids(&dir, "sapphire").unwrap().is_empty());
        let before = all_docs(&dir);
        let unchanged = sweep(&dir, vec![newer.clone(), older.clone()], false).unwrap();
        assert_eq!((unchanged.changed, unchanged.copies), (0, 1));
        assert_eq!(all_docs(&dir), before);
        // Timestamp ties use the same deterministic path order independent of input order.
        older.updated_at = newer.updated_at;
        let preferred = if older.preferred_copy_cmp(&newer).is_lt() {
            older.clone()
        } else {
            newer.clone()
        };
        for refs in [vec![older.clone(), newer.clone()], vec![newer.clone(), older.clone()]] {
            assert_eq!(preferred_index_copies(refs)[0].path, preferred.path);
        }
        // A stale supplied ref cannot hide a still-live copy; no live copy must still error.
        std::fs::remove_file(&newer.path).unwrap();
        let fallback = sweep(&dir, vec![newer.clone(), older.clone()], false).unwrap();
        assert_eq!(fallback.changed, 1);
        assert_eq!(
            text_search_ids(&dir, "sapphire").unwrap(),
            HashSet::from(["shared".to_owned()])
        );
        std::fs::remove_file(&older.path).unwrap();
        assert_eq!(sweep(&dir, vec![older, newer], false).unwrap().errors, 1);
    }

    #[test]
    fn fts_source_version_replaces_old_rows_even_with_a_valid_append_mark() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let oracle = tmpdir();
        let body = "sapphire ".repeat(8192);
        let turns: Vec<_> = (0..70).map(|_| ("user", body.as_str())).collect();
        let path = write_claude_msgs(&home.home, "repair-append", &turns);
        let r = sref("repair-append", "same metadata", path);
        sweep(&dir, vec![r.clone()], true).unwrap();
        assert!(
            cv_core::resume::MarkTable::load().get(&r).is_some(),
            "fixture must establish a production checkpoint"
        );
        // Model an older index: repeated rows, a previous Record version, and a still-valid
        // checkpoint. The version alone must force a complete replacement on upgrade.
        index_refs(&dir, &[r.clone(), r.clone()], true).unwrap();
        edit_record(&dir, &r.id, |record| {
            record["version"] = (cv_core::source::VERSION - 1).into()
        });
        // A previous version's documents still answer; they are only stale.
        assert_eq!(text_search_ids(&dir, "sapphire").unwrap().len(), 1);
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&r.path).unwrap(),
            "{}",
            serde_json::json!({"type":"user","uuid":"tail","sessionId":"repair-append",
                "message":{"role":"user","content":"amber appended tail"}})
        )
        .unwrap();
        let marks = cv_core::resume::MarkTable::load();
        let head = marks.get(&r).unwrap();
        assert!(head.prefix.holds(&r.path));
        assert!(cv_core::resume::state(&r, head)
            .unwrap()
            .get::<FtsState>(FTS_LAYER)
            .is_some());
        let (index, fields) = open_existing(&dir).unwrap();
        let plan = SweepPlanner {
            index: &index,
            f: &fields,
            dir: &dir,
            refs: std::slice::from_ref(&r),
            rebuild: false,
            rebuilt: &HashSet::new(),
            prune_missing: true,
            background: false,
        }
        .plan()
        .unwrap();
        assert!(plan.jobs[0].existing && plan.jobs[0].grew);
        assert!(
            !plan.jobs[0].dependencies_fresh,
            "older records cannot certify an append"
        );
        let repaired = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((repaired.changed, repaired.resumed, repaired.errors), (1, 0, 0));
        index_refs(&oracle, std::slice::from_ref(&r), false).unwrap();
        assert_eq!(all_docs(&dir), all_docs(&oracle));
        assert_eq!(
            text_search_ids(&dir, "amber").unwrap(),
            text_search_ids(&oracle, "amber").unwrap()
        );
    }

    #[test]
    fn incompatible_event_copy_authority_forces_full_append_replay() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let oracle = tmpdir();
        let path = home.home.join("canonical.jsonl");
        let edit = |id: &str, target: &str| {
            serde_json::json!({"type":"assistant","uuid":id,
            "sessionId":"copy-events","message":{"role":"assistant","content":[{"type":"tool_use",
                "id":id,"name":"Edit","input":{"file_path":target,"old_string":"a","new_string":"b"}}]}})
            .to_string()
        };
        let mut bytes = edit("prefix", "/copy-authority/prefix.rs") + "\n";
        for n in 0..8 {
            bytes.push_str(
                &serde_json::json!({"type":"user","uuid":format!("u{n}"),"sessionId":"copy-events",
                "message":{"role":"user","content":"sapphire ".repeat(1024)}})
                .to_string(),
            );
            bytes.push('\n');
        }
        std::fs::write(&path, bytes).unwrap();
        let r = sref("copy-events", "same title", path.to_string_lossy().into_owned());
        sweep(&dir, vec![r.clone()], true).unwrap();
        let other_path = home.home.join("foreign.jsonl");
        std::fs::write(&other_path, edit("foreign", "/copy-authority/foreign.rs") + "\n").unwrap();
        let other = cv_core::SessionRef {
            path: other_path,
            ..r.clone()
        };
        cv_core::events::ingest_ref(&other).unwrap();
        assert!(!cv_core::events::SyncTable::load().can_resume(&r, &Default::default()));
        use std::io::Write;
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&r.path).unwrap(),
            "{}",
            edit("tail", "/copy-authority/tail.rs")
        )
        .unwrap();
        let marks = cv_core::resume::MarkTable::load();
        let head = marks.get(&r).unwrap();
        assert!(head.prefix.holds(&r.path));
        let replay = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((replay.changed, replay.resumed, replay.errors), (1, 0, 0));
        let events = || {
            cv_core::events::events_for("claude", "copy-events", None)
                .unwrap()
                .into_iter()
                .map(|e| {
                    (
                        e.msg_idx,
                        e.kind,
                        e.tool,
                        e.target,
                        e.detail,
                        e.parent_id,
                        e.agent_id,
                        e.workflow,
                    )
                })
                .collect::<Vec<_>>()
        };
        let actual = events();
        assert_eq!(actual.len(), 2);
        assert!(actual
            .iter()
            .all(|e| e.3.as_deref() != Some("/copy-authority/foreign.rs")));
        index_refs(&oracle, std::slice::from_ref(&r), true).unwrap();
        assert_eq!(
            actual,
            events(),
            "whole replay must replace foreign events and restore canonical prefix"
        );
        assert_eq!(
            text_search_ids(&dir, "sapphire").unwrap(),
            text_search_ids(&oracle, "sapphire").unwrap()
        );
    }

    #[test]
    fn auxiliary_directory_changes_refresh_search_events_and_counts() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        std::fs::write(
            sdir.join("summary.json"),
            r#"{"info":{"id":"grok-child","cwd":"/repo"}}"#,
        )
        .unwrap();
        let transcript = sdir.join("chat_history.jsonl");
        std::fs::write(&transcript, "{\"type\":\"user\",\"content\":\"zqbeforechild\"}\n").unwrap();
        let r = cv_core::SessionRef {
            harness: cv_core::Harness::Grok,
            path: std::path::PathBuf::from(&*sdir),
            ..sref("grok-child", "child", "unused".into())
        };
        sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 0);
        let primary = cv_core::source::FileId::at(&sdir);
        let line = serde_json::json!({"type":"assistant","content":"zqafterchild",
            "tool_calls":[{"id":"call","name":"read_file","arguments":"{\"path\":\"/repo/new.rs\"}"}]});
        use std::io::Write as _;
        writeln!(
            std::fs::OpenOptions::new().append(true).open(&transcript).unwrap(),
            "{line}"
        )
        .unwrap();
        assert_eq!(
            cv_core::source::FileId::at(&sdir),
            primary,
            "child append leaves directory signature unchanged"
        );
        assert!(cv_core::events::needs_ingest(&r));
        assert!(cv_core::catalog::AffordanceTable::load().stale(&r));
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 1);
        assert_eq!(text_search(&dir, "zqafterchild", 10).unwrap().len(), 1);
        assert_eq!(
            cv_core::events::events_for("grok", &r.id, Some("file_read"))
                .unwrap()
                .len(),
            1
        );
        assert!(!cv_core::events::needs_ingest(&r));
        assert!(!cv_core::catalog::AffordanceTable::load().stale(&r));
    }

    #[test]
    fn auxiliary_claude_agent_metadata_invalidates_each_consumer() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let parent = write_claude(&sdir, "parent-meta", "orchestrator");
        let agent = write_subagent(&parent, "meta", "zqmetabody");
        let r = sref("agent-meta", "agent", agent.to_string_lossy().into_owned());
        sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 0);
        let primary = cv_core::source::FileId::at(&agent);
        std::fs::write(
            agent.with_extension("meta.json"),
            r#"{"agentType":"reviewer","description":"new role","toolUseId":"spawn"}"#,
        )
        .unwrap();
        assert_eq!(cv_core::source::FileId::at(&agent), primary);
        assert!(cv_core::events::needs_ingest(&r));
        assert!(cv_core::catalog::AffordanceTable::load().stale(&r));
        cv_core::events::ingest_ref(&r).unwrap();
        assert!(!cv_core::events::needs_ingest(&r));
        assert!(
            cv_core::catalog::AffordanceTable::load().stale(&r),
            "events refresh cannot refresh counts"
        );
        assert_eq!(
            sweep(&dir, vec![r.clone()], false).unwrap().changed,
            1,
            "events refresh cannot refresh FTS"
        );
        assert!(!cv_core::catalog::AffordanceTable::load().stale(&r));
        assert_eq!(sweep(&dir, vec![r], false).unwrap().changed, 0);
    }

    #[test]
    fn auxiliary_wal_only_updates_refresh_search_events_and_counts() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let db = sdir.join("sessions.db");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE sessions(id TEXT PRIMARY KEY,source TEXT NOT NULL,model TEXT,started_at REAL NOT NULL,ended_at REAL,message_count INTEGER DEFAULT 0,title TEXT);
            CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,role TEXT NOT NULL,content TEXT,tool_call_id TEXT,tool_calls TEXT,tool_name TEXT,timestamp REAL NOT NULL);
            INSERT INTO sessions(id,source,started_at) VALUES('wal-session','cli',1000);
            INSERT INTO messages(session_id,role,content,timestamp) VALUES('wal-session','user','zqbeforewal',1001);").unwrap();
        let r = cv_core::SessionRef {
            harness: cv_core::Harness::Hermes,
            path: db.clone(),
            ..sref("wal-session", "wal", "unused".into())
        };
        sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 0);
        let primary = cv_core::source::FileId::at(&db);
        writer.execute_batch("INSERT INTO messages(session_id,role,content,timestamp) VALUES('wal-session','user','zqafterwal',1002);
            INSERT INTO messages(session_id,role,tool_calls,timestamp) VALUES('wal-session','assistant','[{\"id\":\"c\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\\\"/repo/new.rs\\\"}\"}}]',1003);").unwrap();
        assert_eq!(cv_core::source::FileId::at(&db), primary, "write stayed in WAL");
        assert!(cv_core::events::needs_ingest(&r));
        assert!(cv_core::catalog::AffordanceTable::load().stale(&r));
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 1);
        assert_eq!(text_search(&dir, "zqafterwal", 10).unwrap().len(), 1);
        assert_eq!(
            cv_core::events::events_for("hermes", &r.id, Some("file_read"))
                .unwrap()
                .len(),
            1
        );
        assert!(!cv_core::events::needs_ingest(&r));
        assert!(!cv_core::catalog::AffordanceTable::load().stale(&r));
    }

    /// A write to a shared store moves its files for every session in it. The sessions whose rows
    /// certify unchanged stay fresh for search, events and counts; the written one is read again,
    /// and so is one whose rows went backwards.
    #[test]
    fn a_store_write_rereads_only_the_sessions_whose_rows_moved() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let db = sdir.join("state.db");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE sessions(id TEXT PRIMARY KEY,source TEXT NOT NULL,model TEXT,started_at REAL NOT NULL,ended_at REAL,message_count INTEGER DEFAULT 0,title TEXT);
            CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,role TEXT NOT NULL,content TEXT,tool_call_id TEXT,tool_calls TEXT,tool_name TEXT,timestamp REAL NOT NULL);
            CREATE INDEX idx_messages_session_id ON messages(session_id, id);
            INSERT INTO sessions(id,source,started_at) VALUES('a','cli',1000),('b','cli',1000);
            INSERT INTO messages(session_id,role,content,timestamp) VALUES('a','user','zqalpha',1001),('b','user','zqbravo',1001),('b','user','zqbravotwo',1002);").unwrap();
        let refs: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|id| cv_core::SessionRef {
                harness: cv_core::Harness::Hermes,
                path: db.clone(),
                ..sref(id, id, "unused".into())
            })
            .collect();
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, 2);
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, 0);
        writer
            .execute(
                "INSERT INTO messages(session_id,role,content,timestamp) VALUES('a','user','zqalphalate',1003)",
                [],
            )
            .unwrap();
        let stale = |r: &cv_core::SessionRef| {
            (
                cv_core::events::needs_ingest(r),
                cv_core::catalog::AffordanceTable::load().stale(r),
            )
        };
        assert_eq!((stale(&refs[0]), stale(&refs[1])), ((true, true), (false, false)));
        let Searched { hits, suffix, .. } = search_suffixed(
            &dir,
            "zqalphalate",
            10,
            crate::SearchFilter::default(),
            LiveRead::All,
            &refs,
        )
        .unwrap();
        assert_eq!((hits.len(), suffix.stale, suffix.read), (1, 1, 1), "{suffix:?}");
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, 1);
        let hits = text_search(&dir, "zqalphalate", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("zqalphalate"),
            "a store session's live snippet: {hits:?}"
        );
        // Rows that went backwards (a deletion, a rewrite) reread the session whole.
        writer
            .execute("DELETE FROM messages WHERE content='zqbravotwo'", [])
            .unwrap();
        assert_eq!(stale(&refs[1]), (true, true));
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, 1);
        assert!(text_search(&dir, "zqbravotwo", 10).unwrap().is_empty());
        assert_eq!(sweep(&dir, refs, false).unwrap().changed, 0);
    }

    /// A gemini-cli `logs.json` holds a whole project's sessions: an entry appended to one
    /// rereads that session alone, for search, events and counts alike.
    #[test]
    fn a_logs_json_append_rereads_only_its_session() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let file = sdir.join(".gemini/tmp/proj/logs.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let entry = |sid: &str, id: i64, text: &str| {
            serde_json::json!({"sessionId":sid,"messageId":id,"type":"user","message":text,
                "timestamp":"2026-01-01T00:00:00Z"})
        };
        let mut entries: Vec<serde_json::Value> = (0..6)
            .map(|i| entry(&format!("s{i}"), 0, &format!("zqlogs{i}")))
            .collect();
        std::fs::write(&file, serde_json::to_string(&entries).unwrap()).unwrap();
        let refs: Vec<_> = (0..6)
            .map(|i| cv_core::SessionRef::new(format!("s{i}"), cv_core::Harness::Gemini, &file))
            .collect();
        let refresh = || sweep(&dir, refs.clone(), false).unwrap().changed;
        assert_eq!(refresh(), 6);
        assert_eq!(refresh(), 0);
        entries.push(entry("s3", 1, "zqlogslate"));
        std::fs::write(&file, serde_json::to_string(&entries).unwrap()).unwrap();
        assert!(cv_core::events::needs_ingest(&refs[3]));
        assert!(!cv_core::events::needs_ingest(&refs[2]));
        assert!(!cv_core::catalog::AffordanceTable::load().stale(&refs[2]));
        assert_eq!(refresh(), 1);
        assert_eq!(text_search(&dir, "zqlogslate", 10).unwrap().len(), 1);
        assert_eq!(refresh(), 0);
    }

    /// A Kimi Code session's main agent rewrites `state.json` every turn: a sub-agent is
    /// certified by its own slice of it, so the main agent's turn rereads the main agent alone,
    /// and a change to one sub-agent's entry rereads that sub-agent (and the main agent, which
    /// lists every sub-agent).
    #[test]
    fn a_kimi_code_state_rewrite_rereads_only_the_agents_whose_slice_moved() {
        use std::io::Write as _;
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let session = sdir.join("session_0000");
        let line = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type":"context.append_message","message":{"role":"user","content":text}})
            )
        };
        for agent in ["main", "agent-1", "agent-2"] {
            let wire = session.join("agents").join(agent).join("wire.jsonl");
            std::fs::create_dir_all(wire.parent().unwrap()).unwrap();
            std::fs::write(&wire, line(&format!("zqkimi {agent}"))).unwrap();
        }
        let state = |prompt: &str, labels: &str| {
            serde_json::json!({"id":"session_0000","cwd":"/work","lastPrompt":prompt,"agents":{
                "main":{"type":"main"},
                "agent-1":{"type":"explore","parentAgentId":"main","labels":["one"]},
                "agent-2":{"type":"explore","parentAgentId":"main","labels":[labels]}}})
            .to_string()
        };
        std::fs::write(session.join("state.json"), state("first", "two")).unwrap();
        let main = cv_core::SessionRef::new("0000", cv_core::Harness::KimiCode, &*session);
        // The sub-agents are found from the session.
        let refs = [main.clone()];
        let stale = |agent: &str| {
            let (agents, _) = forest(&refs);
            let (r, prov) = agents
                .iter()
                .find(|(_, prov)| prov.agent_id.as_deref() == Some(agent))
                .unwrap();
            let mut probe = cv_core::source::Probe::default();
            let source = probe.snapshot(r);
            cv_core::events::SyncTable::load().needs_ingest(r, &source, prov, &mut probe)
        };
        let refresh = || sweep(&dir, refs.to_vec(), false).unwrap().changed;
        assert_eq!(refresh(), 3);
        assert_eq!(refresh(), 0);
        // A main-agent turn: its wire grows and the state is rewritten.
        std::fs::OpenOptions::new()
            .append(true)
            .open(session.join("agents/main/wire.jsonl"))
            .unwrap()
            .write_all(line("zqkimi again").as_bytes())
            .unwrap();
        std::fs::write(session.join("state.json"), state("second", "two")).unwrap();
        assert_eq!(refresh(), 1);
        assert!(!stale("agent-1"));
        std::fs::write(session.join("state.json"), state("second", "relabelled")).unwrap();
        assert!(stale("agent-2"));
        assert!(!stale("agent-1"));
        assert_eq!(refresh(), 2);
        assert_eq!(refresh(), 0);
    }

    /// Every Cline SDK lead session reads its own rows of the store's side databases, which
    /// every session writes: a schedule fire, a cron run or a team event rereads its session
    /// alone, and a write no session reads rereads none.
    #[test]
    fn a_cline_side_database_write_rereads_only_its_lead() {
        let _home = IsolatedHome::new();
        let (dir, data) = (tmpdir(), tmpdir());
        let db = data.join("db");
        std::fs::create_dir_all(&db).unwrap();
        let refs: Vec<_> = ["100_aaaaa", "200_bbbbb", "300_ccccc"]
            .iter()
            .map(|sid| {
                let session = data.join("sessions").join(sid);
                std::fs::create_dir_all(&session).unwrap();
                std::fs::write(session.join(format!("{sid}.json")), r#"{"cwd":"/work"}"#).unwrap();
                let path = session.join(format!("{sid}.messages.json"));
                std::fs::write(
                    &path,
                    serde_json::json!({"messages":[{"role":"user","content":format!("zqcline {sid}")}]}).to_string(),
                )
                .unwrap();
                cv_core::SessionRef::new(*sid, cv_core::Harness::Cline, path)
            })
            .collect();
        let exec = |file: &str, sql: &str| {
            rusqlite::Connection::open(db.join(file))
                .unwrap()
                .execute_batch(sql)
                .unwrap()
        };
        exec(
            "sessions.db",
            "CREATE TABLE schedules (schedule_id TEXT PRIMARY KEY, name TEXT NOT NULL, cron_pattern TEXT NOT NULL, prompt TEXT NOT NULL);
             CREATE TABLE schedule_executions (execution_id TEXT PRIMARY KEY, schedule_id TEXT NOT NULL, session_id TEXT,
               triggered_at TEXT NOT NULL, status TEXT NOT NULL);
             CREATE TABLE sessions (session_id TEXT PRIMARY KEY, status TEXT);
             INSERT INTO schedules VALUES ('s1', 'nightly', '0 3 * * *', 'tidy up');",
        );
        exec(
            "teams.db",
            "CREATE TABLE team_events (id INTEGER PRIMARY KEY AUTOINCREMENT, team_name TEXT NOT NULL, ts TEXT NOT NULL,
               event_type TEXT NOT NULL, payload_json TEXT NOT NULL);",
        );
        let refresh = || sweep(&dir, refs.clone(), false).unwrap().changed;
        assert_eq!(refresh(), 3);
        assert_eq!(refresh(), 0);
        // A session row (every session writes its own): no lead reads it.
        exec("sessions.db", "INSERT INTO sessions VALUES ('400_ddddd', 'running');");
        assert_eq!(refresh(), 0);
        exec(
            "sessions.db",
            "INSERT INTO schedule_executions VALUES ('e1', 's1', '200_bbbbb', '2026-10-11T03:00:00Z', 'completed');",
        );
        assert!(cv_core::catalog::AffordanceTable::load().stale(&refs[1]));
        assert!(!cv_core::catalog::AffordanceTable::load().stale(&refs[0]));
        assert_eq!(refresh(), 1);
        exec(
            "teams.db",
            r#"INSERT INTO team_events (team_name, ts, event_type, payload_json) VALUES
               ('300_ccccc', '2026-10-11T05:00:00Z', 'teammate_spawned', '{"agentId":"helper"}');"#,
        );
        assert_eq!(refresh(), 1);
        assert_eq!(refresh(), 0);
    }

    /// Continue rewrites `sessions.json` on every save of any session; a session's listing facts
    /// come from its own entry there, which certifies it: an entry that changed rereads its
    /// session, a rewrite that changed no session's entry rereads none.
    #[test]
    fn a_continue_index_rewrite_rereads_only_the_session_whose_entry_moved() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let ids = ["c-one", "c-two", "c-three"];
        let refs: Vec<_> = ids
            .iter()
            .map(|id| {
                let path = sdir.join(format!("{id}.json"));
                std::fs::write(
                    &path,
                    serde_json::json!({"sessionId":id,"title":"t","workspaceDirectory":"/w",
                        "history":[{"message":{"role":"user","content":format!("zqcontinue {id}")}}]})
                    .to_string(),
                )
                .unwrap();
                cv_core::SessionRef::new(*id, cv_core::Harness::Continue, path)
            })
            .collect();
        let index = |titles: [&str; 3], count: u64| {
            let entries: Vec<_> = ids
                .iter()
                .zip(titles)
                .map(|(id, title)| {
                    serde_json::json!({"sessionId":id,"title":title,"dateCreated":"1791750876345",
                        "workspaceDirectory":"/w","messageCount":count})
                })
                .collect();
            std::fs::write(sdir.join("sessions.json"), serde_json::to_string(&entries).unwrap()).unwrap();
        };
        index(["a", "b", "c"], 1);
        let refresh = || sweep(&dir, refs.clone(), false).unwrap().changed;
        assert_eq!(refresh(), 3);
        assert_eq!(refresh(), 0);
        // A save elsewhere rewrites the index: no listing fact moved.
        index(["a", "b", "c"], 2);
        assert_eq!(refresh(), 0);
        index(["a", "renamed", "c"], 2);
        assert_eq!(refresh(), 1);
        assert_eq!(refresh(), 0);
    }

    /// OpenClaw's JSONL registries (`sessions.json`, `cron/jobs.json`, `subagents/runs.json`)
    /// are rewritten by every session of the agent: each session is certified by its own entries,
    /// so a rewrite that moves none rereads none, and a job made for one session rereads it alone.
    #[test]
    fn an_openclaw_registry_write_rereads_only_the_session_it_names() {
        use cv_core::harness::Adapter as _;
        let _home = IsolatedHome::new();
        let (dir, state) = (tmpdir(), tmpdir());
        let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cv-core/tests/corpus/openclaw/2026.1.29");
        fn copy(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    copy(&entry.path(), &to.join(entry.file_name()));
                } else {
                    std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
                }
            }
        }
        copy(&corpus, &state);
        let refs = cv_core::harness::openclaw::OpenClaw::with_state_dir(&state)
            .discover()
            .unwrap()
            .refs;
        assert!(refs.len() > 2, "{refs:?}");
        let refresh = || sweep(&dir, refs.clone(), false).unwrap().changed;
        assert_eq!(refresh(), refs.len());
        assert_eq!(refresh(), 0);
        let index = state.join("agents/main/sessions/sessions.json");
        let mut sessions: serde_json::Value = serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
        // Another session's activity: a new entry, and a field no read takes.
        sessions["agent:main:subagent:other"] = serde_json::json!({"sessionId":"not-on-disk","updatedAt":1});
        sessions["agent:main:main"]["updatedAt"] = 1.into();
        std::fs::write(&index, sessions.to_string()).unwrap();
        assert_eq!(refresh(), 0);
        let jobs_path = state.join("cron/jobs.json");
        let mut jobs: serde_json::Value = serde_json::from_slice(&std::fs::read(&jobs_path).unwrap()).unwrap();
        jobs["jobs"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"id":"made-by-main","agentId":"main",
            "owner":{"sessionKey":"agent:main:main"},"sessionTarget":"isolated"}));
        std::fs::write(&jobs_path, jobs.to_string()).unwrap();
        assert_eq!(refresh(), 1);
        assert_eq!(refresh(), 0);
    }

    /// The core invariant of `ChunkSink`: a body larger than [`CHUNK_BYTES`] is flushed into several
    /// tantivy docs that all share the session id. Search must (a) still find a term living only in a
    /// late chunk, and (b) dedup a term present in *every* chunk back to a single row per id.
    #[test]
    fn oversized_body_is_chunked_yet_dedups_to_one_hit() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        // ~5.6 MB of a repeated common token (lands in every chunk) with a unique marker at the very
        // end (lands only in the final chunk) — forcing ≥2 docs for the one session.
        let mut body = "padding ".repeat(700_000);
        assert!(body.len() > CHUNK_BYTES, "fixture must exceed one chunk");
        body.push_str("zqxmarker");
        let p = write_claude(&sdir, "big", &body);
        index_refs(&dir, &[sref("big", "huge session", p)], false).unwrap();

        // Term in every chunk → multiple matching docs, but deduped to exactly one row for the id.
        let hits = text_search(&dir, "padding", 10).unwrap();
        assert_eq!(hits.len(), 1, "chunks of one session must dedup to a single hit");
        assert_eq!(hits[0].id, "big");

        // Term only in the trailing chunk → still indexed and findable (proves later chunks are added).
        let hits = text_search(&dir, "zqxmarker", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "big");
    }

    /// A session with no discovery title labels itself from the first user message, and the body
    /// accumulates across roles — so an assistant-only term is searchable too.
    #[test]
    fn title_falls_back_to_first_user_and_body_spans_roles() {
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude_msgs(
            &sdir,
            "m",
            &[
                ("user", "alpha question about tantivy"),
                ("assistant", "beta answer mentioning bm25"),
            ],
        );
        index_refs(&dir, &[sref_untitled("m", p)], false).unwrap();

        // Assistant-turn term is in the body (roles accumulate into one searchable blob).
        let hits = text_search(&dir, "bm25", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "m");
        // No ai-title → label is the first user message's text.
        assert_eq!(hits[0].title.as_deref(), Some("alpha question about tantivy"));
    }

    /// `live_snippet` finds a term anywhere, even past a giant field, in a bounded window: the
    /// snippet is what a whole-body search would give.
    #[test]
    fn live_snippet_finds_a_term_past_a_giant_field() {
        let sdir = tmpdir();
        let mut body = String::from("zqearly marker then padding ");
        body.push_str(&"pad ".repeat(512 * 1024));
        body.push_str(" zqlate");
        let p = write_claude(&sdir, "giant", &body);
        for term in ["zqearly", "zqlate", "absentterm"] {
            let snip = live_snippet(&p, "", "claude", term, crate::Scope::Exchange).expect("snippet");
            assert_eq!(snip, make_snippet(&format!("{body}\n"), term), "{term}");
        }
        let snip = live_snippet(&p, "", "claude", "zqlate", crate::Scope::Exchange).unwrap();
        assert!(snip.contains("zqlate"), "{snip:?}");
    }

    #[test]
    fn indexed_snippet_maps_casefold_offsets_to_original_unicode() {
        let body = format!("{}target {}", "İ".repeat(200), "tail ".repeat(100));
        let pos = body.find("target").unwrap();
        assert_eq!(make_snippet(&body, "target"), window(&body, pos, 6));
        assert!(make_snippet(&body, "target").contains("target"));
        for (body, query, original) in [
            ("İstanbul", "i", "İ"),
            ("ΟΣ next", "ος", "ΟΣ"),
            ("ΟΣΑ next", "οσα", "ΟΣΑ"),
        ] {
            assert_eq!(make_snippet(body, query), window(body, 0, original.len()));
        }
    }

    #[test]
    fn unreadable_index_metadata_does_not_become_an_empty_refresh_plan() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(f.id => "known", f.kind => KIND_META, f.mtime => 1i64, f.size => 2i64))
            .unwrap();
        writer.commit().unwrap();
        drop(writer);
        let store = std::fs::read_dir(&*dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "store"))
            .unwrap();
        let before = std::fs::read(dir.join("meta.json")).unwrap();
        std::fs::write(store, b"invalid stored field data").unwrap();
        assert!(read_indexed_metadata(&index, &f, true).is_err());
        assert!(sweep(&dir, Vec::new(), false).is_err());
        assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), before);
    }

    #[test]
    fn malformed_index_stamps_preserve_identity_for_replacement() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(f.id => "repair", f.kind => KIND_META,
            f.title => "stale needle", f.preview => "stale preview"))
            .unwrap();
        writer.commit().unwrap();
        drop(writer);
        let IndexedMetadata { sigs, metadata, .. } = read_indexed_metadata(&index, &f, true).unwrap();
        assert_eq!(sigs.get("repair"), Some(&(i64::MIN, i64::MIN)));
        assert!(!metadata.contains_key("repair"));
        assert_eq!(newest_indexed_mtime(&dir), None);
        let input = dir.join("repair.jsonl");
        std::fs::write(&input, "{\"type\":\"user\",\"uuid\":\"u\",\"sessionId\":\"repair\",\"message\":{\"role\":\"user\",\"content\":\"current needle\"}}\n").unwrap();
        let reference = cv_core::SessionRef::new("repair", cv_core::Harness::Claude, &input);
        let result = sweep(&dir, vec![reference], false).unwrap();
        assert_eq!((result.changed, result.errors), (1, 0));
        let (index, f) = open_or_create(&dir).unwrap();
        assert_eq!(
            index
                .reader()
                .unwrap()
                .searcher()
                .search(&kind_query(&f, KIND_META), &tantivy::collector::Count)
                .unwrap(),
            1
        );
        let hit = text_search_indexed(&dir, "needle", 1).unwrap().remove(0);
        assert_eq!(hit.title.as_deref(), Some("current needle"));
        // Anonymous metadata cannot be repaired by deleting a session-id term.
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        writer
            .add_document(tantivy::doc!(f.kind => KIND_META, f.mtime => 1i64, f.size => 2i64))
            .unwrap();
        writer.commit().unwrap();
        drop(writer);
        assert!(read_indexed_metadata(&index, &f, true).is_err());
        let before = std::fs::read(dir.join("meta.json")).unwrap();
        assert!(sweep(&dir, Vec::new(), false).is_err());
        assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), before);
    }

    #[test]
    fn make_snippet_windows_match_then_falls_back_to_head() {
        let body = "the quick brown fox jumps over the lazy dog";
        let snip = make_snippet(body, "brown");
        assert!(snip.contains("brown"), "snippet should window the match: {snip:?}");
        // No term matches → fall back to the head of the body.
        assert_eq!(make_snippet("hello world", "kubernetes"), "hello world");
    }

    #[test]
    fn query_terms_drops_negated_clauses_and_extracts_content_fields() {
        let terms = query_terms("harness:claude title:score Tantivy AND bm25:score NOT pandas -negated");
        assert_eq!(terms, vec!["score", "tantivy", "bm25:score"]);

        // Negated groups, phrases, and fielded negations are dropped; positive content fields are extracted.
        let complex = query_terms(
            "body:needle -body:forbidden NOT (alpha OR beta) -\"secret phrase\" title:\"hello world\" context:agents",
        );
        assert_eq!(complex, vec!["needle", "hello", "world", "agents"]);

        // Snippet matching never highlights negated terms even when the negated term appears earlier in the text.
        let body = "forbidden preamble before the real needle in the transcript";
        let snip = make_snippet(body, "body:needle -forbidden NOT preamble");
        assert!(snip.contains("needle"), "{snip:?}");
    }

    #[test]
    fn live_snippet_stops_early_on_or_queries_without_scanning_to_eof() {
        use std::io::Write;
        let sdir = tmpdir();
        let path = sdir.join("or-early.jsonl");
        {
            let mut f = std::fs::File::create(&path).unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "user",
                    "uuid": "u0",
                    "sessionId": "or-early",
                    "message": {"role": "user", "content": format!("found zqbranch here {}", "padding ".repeat(800))}
                })
            )
            .unwrap();
            for idx in 1..40 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "type": "assistant",
                        "uuid": format!("a{idx}"),
                        "sessionId": "or-early",
                        "message": {"role": "assistant", "content": "filler ".repeat(2048)}
                    })
                )
                .unwrap();
            }
            // Corrupt trailing JSON line: if live_snippet scanned to EOF waiting for the absent OR
            // branch, stream_counted would fail on this line. Early stop never reaches it.
            writeln!(f, "{{corrupt_eof_record_never_reached").unwrap();
        }
        let p = path.display().to_string();
        for q in [
            "absent_first OR zqbranch",
            "zqbranch OR absent_second",
            "(absent_first OR body:zqbranch) -forbidden",
        ] {
            let snip = live_snippet(&p, "or-early", "claude", q, crate::Scope::Exchange)
                .unwrap_or_else(|e| panic!("query {q:?} scanned to corrupt EOF instead of stopping early: {e:#}"));
            assert!(snip.contains("zqbranch"), "query {q:?} snippet={snip:?}");
        }
    }

    #[test]
    fn live_snippet_nested_or_in_conjunction_matches_make_snippet_and_stops_early() {
        use std::io::Write;
        let sdir = tmpdir();

        // 1. `"rare_primary (common_a OR common_b)"` where `common_a` appears in message 0 (>2 KiB
        //    before `rare_primary` in message 5): `live_snippet` must NOT stop on `common_a` and
        //    must agree with `make_snippet` by windowing around `rare_primary`.
        let p_nested = sdir.join("nested-and-or.jsonl");
        let mut full_body = String::new();
        {
            let mut f = std::fs::File::create(&p_nested).unwrap();
            let m0 = format!("opening common_a context {}", "padding ".repeat(64));
            full_body.push_str(&m0);
            full_body.push('\n');
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "user",
                    "uuid": "u0",
                    "sessionId": "nested-and-or",
                    "message": {"role": "user", "content": m0}
                })
            )
            .unwrap();
            for idx in 1..5 {
                let mid = format!("turn {idx} {}", "filler ".repeat(80));
                full_body.push_str(&mid);
                full_body.push('\n');
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "type": "assistant",
                        "uuid": format!("a{idx}"),
                        "sessionId": "nested-and-or",
                        "message": {"role": "assistant", "content": mid}
                    })
                )
                .unwrap();
            }
            let m5 = format!("deep target rare_primary landed {}", "trailing ".repeat(40));
            full_body.push_str(&m5);
            full_body.push('\n');
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "assistant",
                    "uuid": "a5",
                    "sessionId": "nested-and-or",
                    "message": {"role": "assistant", "content": m5}
                })
            )
            .unwrap();
        }
        let q_primary = "rare_primary (common_a OR common_b)";
        let live_primary = live_snippet(
            &p_nested.display().to_string(),
            "nested-and-or",
            "claude",
            q_primary,
            crate::Scope::Exchange,
        )
        .unwrap();
        assert_eq!(live_primary, make_snippet(&full_body, q_primary));
        assert!(live_primary.contains("rare_primary"), "{live_primary:?}");

        // 2. `"(present_a OR absent_b) rare_primary"` and `"(absent_b OR present_a) rare_primary"`
        //    must both stop once their conjunctive clauses have trailing context instead of
        //    streaming a giant tail (sentinel corrupt EOF line) looking for `absent_b`.
        let p_early = sdir.join("conj-or-early.jsonl");
        let mut clean_prefix = String::new();
        {
            let mut f = std::fs::File::create(&p_early).unwrap();
            let m0 = format!("first branch present_a {}", "pad ".repeat(80));
            let m1 = format!("required anchor rare_primary {}", "trail ".repeat(80));
            clean_prefix.push_str(&m0);
            clean_prefix.push('\n');
            clean_prefix.push_str(&m1);
            clean_prefix.push('\n');
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "user",
                    "uuid": "u0",
                    "sessionId": "conj-or-early",
                    "message": {"role": "user", "content": m0}
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                serde_json::json!({
                    "type": "assistant",
                    "uuid": "a1",
                    "sessionId": "conj-or-early",
                    "message": {"role": "assistant", "content": m1}
                })
            )
            .unwrap();
            for idx in 2..40 {
                writeln!(
                    f,
                    "{}",
                    serde_json::json!({
                        "type": "assistant",
                        "uuid": format!("a{idx}"),
                        "sessionId": "conj-or-early",
                        "message": {"role": "assistant", "content": "filler ".repeat(2048)}
                    })
                )
                .unwrap();
            }
            writeln!(f, "{{corrupt_eof_record_never_reached").unwrap();
        }
        let pe = p_early.display().to_string();
        for q in [
            "(present_a OR absent_b) rare_primary",
            "(absent_b OR present_a) rare_primary",
            "rare_primary (absent_b OR present_a)",
        ] {
            let snip = live_snippet(&pe, "conj-or-early", "claude", q, crate::Scope::Exchange)
                .unwrap_or_else(|e| panic!("query {q:?} scanned to corrupt EOF: {e:#}"));
            assert_eq!(snip, make_snippet(&clean_prefix, q), "query {q:?}");
        }
    }

    #[test]
    fn text_search_ids_plumbs_scope_across_indexed_and_live_suffix() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();

        let write_scoped = |id: &str, ctx_word: &str, ex_word: &str| -> PathBuf {
            let p = sdir.join(format!("{id}.jsonl"));
            let lines = [
                serde_json::json!({
                    "type": "user",
                    "isMeta": true,
                    "uuid": "m0",
                    "sessionId": id,
                    "message": {"role": "user", "content": format!("injected instruction {ctx_word}")}
                }),
                serde_json::json!({
                    "type": "user",
                    "uuid": "m1",
                    "sessionId": id,
                    "message": {"role": "user", "content": format!("human question {ex_word}")}
                }),
            ];
            std::fs::write(&p, format!("{}\n{}\n", lines[0], lines[1])).unwrap();
            p
        };

        let p1 = write_scoped("s-indexed", "ctxalpha", "exbeta");
        let r1 = sref("s-indexed", "one", p1.display().to_string());
        index_refs(&dir, std::slice::from_ref(&r1), false).unwrap();

        assert!(text_search_ids_scoped(&dir, "ctxalpha", crate::Scope::Exchange)
            .unwrap()
            .is_empty());
        assert_eq!(
            text_search_ids_scoped(&dir, "ctxalpha", crate::Scope::Context).unwrap(),
            HashSet::from(["s-indexed".to_string()])
        );
        assert_eq!(
            text_search_ids_scoped(&dir, "exbeta", crate::Scope::Context).unwrap(),
            HashSet::new()
        );
        assert_eq!(
            text_search_ids_batch_scoped(&dir, &["ctxalpha", "exbeta"], crate::Scope::All)
                .unwrap()
                .into_iter()
                .map(Result::unwrap)
                .collect::<Vec<_>>(),
            vec![
                HashSet::from(["s-indexed".to_string()]),
                HashSet::from(["s-indexed".to_string()]),
            ]
        );

        // Live unindexed session respects `Scope` too via `text_search_ids_suffixed_scoped`.
        let p2 = write_scoped("s-live", "ctxalpha", "exgamma");
        let r2 = sref("s-live", "two", p2.display().to_string());
        let refs = vec![r1, r2];
        let (ex_sets, _) =
            text_search_ids_suffixed_scoped(&dir, &["ctxalpha"], crate::Scope::Exchange, LiveRead::All, &refs).unwrap();
        assert!(ex_sets[0].as_ref().unwrap().is_empty());

        let (ctx_sets, _) =
            text_search_ids_suffixed_scoped(&dir, &["ctxalpha"], crate::Scope::Context, LiveRead::All, &refs).unwrap();
        assert_eq!(
            *ctx_sets[0].as_ref().unwrap(),
            HashSet::from(["s-indexed".to_string(), "s-live".to_string()])
        );
    }

    /// A query made *entirely* of fielded/boolean tokens has no bare terms to window on — the
    /// snippet must silently fall back to the head of the body, not panic or come back empty.
    #[test]
    fn all_fielded_query_snippets_fall_back_to_head() {
        let _home = IsolatedHome::new();
        assert!(query_terms("harness:claude AND cwd:proj").is_empty());
        assert_eq!(make_snippet("hello world", "harness:claude"), "hello world");
        assert_eq!(
            make_snippet("hello world", "harness:claude AND cwd:proj NOT id:x"),
            "hello world"
        );
        // End-to-end: a purely-fielded query still produces a non-empty (head) snippet on a hit.
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "ff", "fielded only query body text");
        index_refs(&dir, &[sref("ff", "fielded", p)], false).unwrap();
        let hits = text_search(&dir, "harness:claude", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].snippet.contains("fielded only query body"),
            "head fallback snippet expected: {:?}",
            hits[0].snippet
        );
    }

    /// Fix for the blank-snippet hole: when a hit's source file has been deleted since indexing,
    /// the snippet falls back to the head-of-body preview stored on the first chunk doc, with a
    /// marker explaining why there's no live context.
    #[test]
    fn missing_source_falls_back_to_stored_preview_with_marker() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let body = "We built a full text\nsearch engine   with tantivy and BM25 scoring.";
        let p = write_claude(&sdir, "gone", body);
        index_refs(&dir, &[sref("gone", "doomed session", p.clone())], false).unwrap();

        // While the file is present, the snippet is live (no marker).
        let hits = text_search(&dir, "tantivy", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].snippet.contains("(source file moved)"));

        std::fs::remove_file(&p).unwrap();

        let hits = text_search(&dir, "tantivy", 10).unwrap();
        assert_eq!(hits.len(), 1, "hit should survive the file vanishing");
        // Preview is whitespace-collapsed: the newline and space-run become single spaces.
        assert!(
            hits[0]
                .snippet
                .contains("We built a full text search engine with tantivy"),
            "stored preview expected: {:?}",
            hits[0].snippet
        );
        assert!(
            hits[0].snippet.ends_with("(source file moved)"),
            "marker expected: {:?}",
            hits[0].snippet
        );
    }

    /// The event ride-along, end to end through the production `index_session` tee: one indexing
    /// pass writes BOTH searchable tantivy docs and queryable event rows in the catalog db
    /// (isolated via `CLUSTERVISION_HOME`).
    #[test]
    fn indexing_tees_events_into_the_catalog() {
        let h = IsolatedHome::new();
        let dir = tmpdir();

        // A claude transcript whose assistant turn edits a file and runs a command.
        let p = h.home.join("tee-evt.jsonl");
        let lines = [
            serde_json::json!({
                "type": "user", "uuid": "u0", "sessionId": "tee-evt",
                "message": {"role": "user", "content": "rework the indexer"}
            }),
            serde_json::json!({
                "type": "assistant", "uuid": "a1", "sessionId": "tee-evt",
                "message": {"role": "assistant", "content": [
                    {"type": "text", "text": "on it — touching the indexer now"},
                    {"type": "tool_use", "id": "t1", "name": "Edit",
                     "input": {"file_path": "crates/cv-search/src/fts.rs",
                               "old_string": "a", "new_string": "b"}},
                    {"type": "tool_use", "id": "t2", "name": "Bash",
                     "input": {"command": "cargo test -p cv-search"}}
                ]}
            }),
        ];
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&p, body).unwrap();
        let mut r = sref("tee-evt", "indexer rework", p.display().to_string());
        r.cwd = Some("/repo".into());

        index_refs(&dir, &[r], true).unwrap();

        // The text landed in tantivy…
        let hits = text_search(&dir, "indexer", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "tee-evt");

        // …and the SAME pass landed events in the catalog.
        let rows = cv_core::events::events_for("claude", "tee-evt", None).unwrap();
        let edit = rows.iter().find(|e| e.kind == "file_edit").expect("edit event");
        assert_eq!(edit.target.as_deref(), Some("/repo/crates/cv-search/src/fts.rs"));
        let cmd = rows.iter().find(|e| e.kind == "command").expect("command event");
        assert_eq!(cmd.target.as_deref(), Some("cargo test -p cv-search"));

        // The touched query resolves it by path suffix.
        let touched = cv_core::events::sessions_touching("crates/cv-search/src/fts.rs", true).unwrap();
        assert_eq!(touched.len(), 1);
        assert_eq!(touched[0].session_id, "tee-evt");
        assert_eq!(touched[0].edits, 1);

        // `h` drops here: removes CLUSTERVISION_HOME, deletes the temp home, releases the lock.
    }

    /// Write a sub-agent transcript in the on-disk layout `subagent_tree_of` expects:
    /// `<parent_dir>/<parent_stem>/subagents/agent-<agent_id>.jsonl`. `body` is one user message.
    /// Returns the agent transcript path (so a test can prove it exists / mtime it).
    fn write_subagent(parent_path: &str, agent_id: &str, body: &str) -> std::path::PathBuf {
        let pp = Path::new(parent_path);
        let stem = pp.file_stem().unwrap().to_str().unwrap();
        let dir = pp.parent().unwrap().join(stem).join("subagents");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("agent-{agent_id}.jsonl"));
        let line = serde_json::json!({
            "type": "user",
            "uuid": format!("agent-{agent_id}"),
            "sessionId": format!("agent-{agent_id}"),
            "message": { "role": "user", "content": body }
        });
        std::fs::write(&p, format!("{line}\n")).unwrap();
        p
    }

    #[test]
    fn refresh_unchanged_counts_requested_fresh_sessions_and_folded_lanes() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let pp = write_claude(&sdir, "count-parent", "parent body");
        write_subagent(&pp, "count-child", "child body");
        let parent = sref("count-parent", "parent session", pp.clone());
        let first = sweep(&dir, vec![parent.clone()], false).unwrap();
        assert_eq!((first.changed, first.unchanged), (2, 0));
        let fresh = sweep(&dir, vec![parent.clone()], false).unwrap();
        assert_eq!((fresh.changed, fresh.unchanged), (0, 2));
        write_subagent(&pp, "count-child", "a substantially longer changed child body");
        let changed = sweep(&dir, vec![parent], false).unwrap();
        assert_eq!((changed.changed, changed.unchanged), (1, 1));
    }

    /// A string living only inside a sub-agent transcript is found once the sub-agents are
    /// indexed, tagged with its parent and agent ids, and before that by the live read.
    #[test]
    fn a_sub_agent_is_searchable_and_tagged_with_its_parent() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        // Parent transcript + a sub-agent whose body alone holds the unique marker.
        let pp = write_claude(&sdir, "parent1", "orchestrator planning the work");
        write_subagent(&pp, "child9", "deep in the weeds: zqsubmarker lives only here");
        let parent = sref("parent1", "parent session", pp);

        // The index lacks the sub-agent: a live read finds it.
        let refs = std::slice::from_ref(&parent);
        index_refs(&dir, refs, false).unwrap();
        assert!(text_search(&dir, "zqsubmarker", 10).unwrap().is_empty());
        let live = search_suffixed(&dir, "zqsubmarker", 10, Default::default(), LiveRead::All, refs).unwrap();
        assert_eq!(live.hits[0].parent_id.as_deref(), Some("parent1"));
        // The parent itself is still indexed.
        assert_eq!(text_search(&dir, "orchestrator", 10).unwrap().len(), 1);
        // (b) Fold the forest: the marker becomes findable, tagged back to its parent + agent.
        let folded = index_refs_with_subagents(&dir, std::slice::from_ref(&parent), false).unwrap();
        assert_eq!(folded, 1, "exactly one sub-agent transcript folded in");
        let hits = text_search(&dir, "zqsubmarker", 10).unwrap();
        assert_eq!(hits.len(), 1, "sub-agent term findable once folded");
        let h = &hits[0];
        assert_eq!(h.id, "agent-child9");
        assert_eq!(h.parent_id.as_deref(), Some("parent1"), "tagged with parent id");
        assert_eq!(h.agent_id.as_deref(), Some("child9"), "tagged with agent id");
        assert_eq!(h.workflow, None, "directly-spawned agent has no workflow");
        // A fielded query can scope to one parent's whole forest.
        let scoped = text_search(&dir, "parent_id:parent1 zqsubmarker", 10).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].id, "agent-child9");
    }

    /// A session and its sub-agents are one hit, named for the best of them, so that many agents
    /// of one session leave room for another. Counts agree between the index, a live read beside
    /// it, and a pinned snapshot; `each_agent` lists all.
    #[test]
    fn a_session_and_its_sub_agents_are_one_hit() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let busy = write_claude(&sdir, "busy", "zqgroup once in a long opening about many other things");
        for n in 0..3 {
            write_subagent(&busy, &format!("child{n}"), "zqgroup zqgroup");
        }
        let calm = write_claude(&sdir, "calm", "zqgroup is mentioned here among quite a few other words");
        let refs = [sref("busy", "busy", busy.clone()), sref("calm", "calm", calm)];
        index_refs(&dir, &refs, false).unwrap();
        index_refs_with_subagents(&dir, &refs, false).unwrap();
        // The live read alone knows this one.
        write_subagent(&busy, "late", "zqgroup zqgroup zqgroup");

        let search = |each_agent, live| {
            let filter = crate::SearchFilter {
                each_agent,
                ..Default::default()
            };
            search_suffixed(&dir, "zqgroup", 2, filter, live, &refs).unwrap()
        };
        let shown = |hits: &[Hit]| -> Vec<_> {
            let of = |h: &Hit| (h.id.clone(), h.parent_id.clone(), h.more_agents);
            hits.iter().map(of).collect()
        };
        let calm = ("calm".to_owned(), None, Some(0));
        let agent = |id: &str, more| (id.to_owned(), Some("busy".to_owned()), Some(more));

        let live = search(false, LiveRead::All);
        assert_eq!(shown(&live.hits), [agent("agent-late", 3), calm.clone()]);
        assert_eq!(live.total, 2);
        assert_eq!(search(true, LiveRead::All).total, 6);

        let indexed = search(false, LiveRead::Frozen);
        assert_eq!(shown(&indexed.hits), [agent("agent-child0", 2), calm]);
        assert_eq!(indexed.total, 2);
        let each = search(true, LiveRead::Frozen);
        assert_eq!(shown(&each.hits), [agent("agent-child0", 0), agent("agent-child1", 0)]);
        assert_eq!(each.total, 5);

        let prepared = PreparedIndex::open(&dir).unwrap();
        let pinned = prepared.search("zqgroup", 2, Default::default(), None).unwrap();
        assert_eq!((shown(&pinned.hits), pinned.total), (shown(&indexed.hits), 2));
        // The session's own match is the hit when its sub-agents match nothing.
        let own = prepared.search("zqgroup opening", 2, Default::default(), None).unwrap();
        assert_eq!(shown(&own.hits), [("busy".to_owned(), None, Some(0))]);
    }

    /// Regression for the truncated-fresh hole: a parse error *after* chunk docs were already
    /// flushed into the writer must not leave those docs behind — they carry the full current
    /// `(mtime, size)` stamp, so a later `sig_is_fresh_with_source` would skip the session forever and freeze
    /// the truncated head into the index. [`index_session_clean`] (the path both `index_all` and
    /// the sub-agent fold drive) deletes the partial docs on error, dropping the id from the
    /// skip-set so the session is retried next run.
    #[test]
    fn demanded_text_missing_or_truncated_source_discards_partial_publication() {
        let home = IsolatedHome::new();
        struct SpanFailure {
            span: cv_core::Span,
        }
        impl cv_core::Adapter for SpanFailure {
            fn harness(&self) -> cv_core::Harness {
                cv_core::Harness::Claude
            }
            fn roots(&self) -> Vec<PathBuf> {
                vec![]
            }
            fn discover(&self) -> Result<cv_core::Discovered> {
                Ok(Default::default())
            }
            fn stream(
                &self,
                r: &cv_core::SessionRef,
                _: &cv_core::Demand,
                sink: &mut dyn cv_core::MessageSink,
            ) -> Result<cv_core::Session> {
                let mut first = cv_core::Message::new(cv_core::Role::User);
                first
                    .content
                    .push(cv_core::Block::from_text("zqspanpartial ".repeat(CHUNK_BYTES).into()));
                first.content.push(cv_core::Block::ToolUse {
                    id: "call".into(),
                    name: "Edit".into(),
                    input: serde_json::json!({"file_path":"/span.rs","content":"staged"}).into(),
                    namespace: None,
                    extensions: Default::default(),
                });
                let _ = sink.message(first);
                let mut broken = cv_core::Message::new(cv_core::Role::Assistant);
                broken
                    .content
                    .push(cv_core::Block::from_text(cv_core::Text::Span(self.span.clone())));
                let _ = sink.message(broken);
                let mut late = cv_core::Message::new(cv_core::Role::User);
                late.content.push(cv_core::Block::from_text("late".into()));
                let _ = sink.message(late);
                Ok(cv_core::Session::new(&r.id, r.harness))
            }
        }
        for truncated in [false, true] {
            let dir = tmpdir();
            let primary = home.home.join(format!("text-{truncated}.jsonl"));
            std::fs::write(&primary, "scratch primary").unwrap();
            let external = dir.join("span");
            if truncated {
                std::fs::write(&external, "short").unwrap();
            }
            let r = cv_core::SessionRef::new(format!("text-{truncated}"), cv_core::Harness::Claude, primary);
            let adapter = SpanFailure {
                span: cv_core::Span {
                    source: Some(external),
                    offset: 0,
                    len: 8192,
                    escaped: false,
                },
            };
            let (index, f) = open_or_create(&dir).unwrap();
            let mut writer = open_writer(&index, 50_000_000).unwrap();
            let mut events = cv_core::events::EventSink::new(None);
            assert!(index_session_clean(
                &mut writer,
                &f,
                &adapter,
                &r,
                1,
                1,
                Some(&mut events),
                Default::default()
            )
            .is_err());
            assert!(
                !events.into_events().unwrap().is_empty(),
                "fixture stages events before failed demand"
            );
            writer.commit().unwrap();
            assert!(text_search(&dir, "zqspanpartial", 10).unwrap().is_empty());
            assert!(!read_indexed_sigs(&index, &f).unwrap().0.contains_key(&r.id));
            assert!(cv_core::catalog::AffordanceTable::load().counts(&r).is_none());
            assert!(cv_core::events::events_for(r.harness.as_str(), &r.id, None)
                .unwrap()
                .is_empty());
            assert!(cv_core::events::needs_ingest(&r));
            assert!(cv_core::resume::MarkTable::load().get(&r).is_none());
        }
    }

    #[test]
    fn consumer_error_discards_flushed_docs_and_never_publishes_counts_events_or_mark() {
        use cv_core::{Flow, MessageSink};
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let path = home.home.join("consumer.jsonl");
        std::fs::write(&path, "scratch primary").unwrap();
        let r = sref("consumer", "failure", path.to_string_lossy().into_owned());
        struct ProducesChunks;
        impl cv_core::Adapter for ProducesChunks {
            fn harness(&self) -> cv_core::Harness {
                cv_core::Harness::Claude
            }
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn discover(&self) -> Result<cv_core::Discovered> {
                Ok(Default::default())
            }
            fn stream(
                &self,
                r: &cv_core::SessionRef,
                _: &cv_core::Demand,
                sink: &mut dyn MessageSink,
            ) -> Result<cv_core::Session> {
                for n in 0..6 {
                    let mut m = cv_core::Message::new(cv_core::Role::Assistant);
                    m.content.push(cv_core::Block::ToolUse {
                        id: format!("call{n}"),
                        name: "Edit".into(),
                        namespace: None,
                        input: serde_json::json!({"file_path":"/scratch/file.rs","new_string":"updated"}).into(),
                        extensions: Default::default(),
                    });
                    m.content
                        .push(cv_core::Block::from_text("zqconsumer ".repeat(2 * CHUNK_BYTES).into()));
                    sink.message(m); // Ignore Stop deliberately: guard must suppress late output.
                    if sink.wants_checkpoint(n + 1) {
                        sink.checkpoint(&mut cv_core::stream::Checkpoint::new(n + 1));
                    }
                }
                sink.meta(&cv_core::Session::new(&r.id, r.harness));
                Ok(cv_core::Session::new(&r.id, r.harness))
            }
        }
        struct FailsAfterPrefix {
            inner: cv_core::events::EventSink,
            seen: usize,
            error: Option<anyhow::Error>,
        }
        impl MessageSink for FailsAfterPrefix {
            fn message(&mut self, m: cv_core::Message) -> Flow {
                self.inner.message(m);
                self.seen += 1;
                if self.seen == 3 {
                    self.error = Some(anyhow::anyhow!("consulted Json source changed"));
                }
                Flow::Continue
            }
            fn take_error(&mut self) -> Option<anyhow::Error> {
                self.error.take().or_else(|| self.inner.take_error())
            }
            fn wants_checkpoint(&mut self, _: u64) -> bool {
                true
            }
            fn checkpoint(&mut self, cp: &mut cv_core::stream::Checkpoint) {
                self.inner.checkpoint(cp);
            }
        }
        let mut events = FailsAfterPrefix {
            inner: cv_core::events::EventSink::new(None),
            seen: 0,
            error: None,
        };
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 50_000_000).unwrap();
        let error = index_session_clean(
            &mut writer,
            &f,
            &ProducesChunks,
            &r,
            111,
            4096,
            Some(&mut events),
            Default::default(),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "consulted Json source changed");
        assert_eq!(events.seen, 3);
        assert!(
            !events.inner.into_events().unwrap().is_empty(),
            "fixture must stage event rows before failure"
        );
        writer.commit().unwrap();
        assert!(text_search(&dir, "zqconsumer", 10).unwrap().is_empty());
        assert!(!read_indexed_sigs(&index, &f).unwrap().0.contains_key(&r.id));
        assert!(cv_core::catalog::AffordanceTable::load().counts(&r).is_none());
        assert!(cv_core::events::events_for(r.harness.as_str(), &r.id, None)
            .unwrap()
            .is_empty());
        assert!(cv_core::events::needs_ingest(&r));
        assert!(cv_core::resume::MarkTable::load().get(&r).is_none());
    }

    #[test]
    fn failed_parse_leaves_no_partial_docs_behind() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();

        /// Streams more than one chunk's worth of body into the sink (forcing ≥1 mid-stream doc
        /// flush), then fails — the shape of a transcript whose tail is malformed after a healthy
        /// multi-chunk head.
        struct FailsAfterAChunk;
        impl cv_core::Adapter for FailsAfterAChunk {
            fn harness(&self) -> cv_core::Harness {
                cv_core::Harness::Claude
            }
            fn roots(&self) -> Vec<std::path::PathBuf> {
                Vec::new()
            }
            fn discover(&self) -> Result<cv_core::Discovered> {
                Ok(Default::default())
            }
            fn stream(
                &self,
                _r: &cv_core::SessionRef,
                _opts: &cv_core::Demand,
                sink: &mut dyn cv_core::MessageSink,
            ) -> Result<cv_core::Session> {
                let mut m = cv_core::Message::new(cv_core::Role::User);
                let body = "zqpartial ".repeat(CHUNK_BYTES / 8); // > CHUNK_BYTES → flushed as the message ends
                m.content.push(cv_core::Block::from_text(body.into()));
                let _ = sink.message(m);
                anyhow::bail!("malformed line mid-transcript")
            }
        }

        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 50_000_000).unwrap();
        let r = sref("victim", "doomed", "/nonexistent/victim.jsonl".into());
        let res = index_session_clean(
            &mut writer,
            &f,
            &FailsAfterAChunk,
            &r,
            111,
            4096,
            None,
            cv_core::events::Provenance::default(),
        );
        assert!(res.is_err(), "the fixture adapter must fail");
        // index_all commits after the error (it continues the sweep); mirror that.
        writer.commit().unwrap();

        // No ghost docs: the flushed chunk must be gone…
        assert!(
            text_search(&dir, "zqpartial", 10).unwrap().is_empty(),
            "partial chunk docs from a failed parse must not be committed (B1)"
        );
        // …and the id is absent from the skip-set, so the next incremental pass retries it
        // instead of skipping a truncation stamped fresh.
        let (sigs, _) = read_indexed_sigs(&index, &f).unwrap();
        assert!(
            !sigs.contains_key(&r.session_selector()),
            "a failed session must not enter the freshness skip-set (B1)"
        );
    }

    /// The sweep reads on every core and writes on one: over many sessions, two of them files under
    /// one id, it leaves exactly the documents the one-at-a-time path does.
    #[test]
    fn the_parallel_sweep_indexes_what_the_sequential_path_does() {
        let _home = IsolatedHome::new();
        let (seq, par, sdir, dup) = (tmpdir(), tmpdir(), tmpdir(), tmpdir());
        let mut refs: Vec<_> = (0..40)
            .map(|i| {
                let id = format!("s{i}");
                sref(&id, "t", write_claude(&sdir, &id, &format!("zqword{i} common")))
            })
            .collect();
        let mut newer = sref("s0", "t", write_claude(&dup, "s0", "zqdupword common"));
        newer.updated_at = chrono::DateTime::from_timestamp(3, 0);
        refs.push(newer.clone());
        index_refs(&seq, &refs, false).unwrap();
        sweep(&par, refs.clone(), true).unwrap();
        let docs = |d: &Path| {
            let (index, f) = open_existing(d).unwrap();
            let n = index.reader().unwrap().searcher().num_docs();
            let mut ids: Vec<String> = read_indexed_sigs(&index, &f).unwrap().0.into_keys().collect();
            ids.sort();
            (n, ids)
        };
        assert_eq!(docs(&seq), docs(&par));
        assert_eq!(
            docs(&par).0,
            2 * 41,
            "each distinct profile has its own body and metadata"
        );
        for q in (0..40)
            .map(|i| format!("zqword{i}"))
            .chain(["zqdupword".into(), "common".into()])
        {
            let ids = |d: &Path| {
                let mut v: Vec<String> = text_search(d, &q, 100).unwrap().into_iter().map(|h| h.id).collect();
                v.sort();
                v
            };
            assert_eq!(ids(&seq), ids(&par), "{q}");
        }
    }

    /// Equal scores rank by session id, whatever order the index was written in.
    #[test]
    fn ties_rank_by_session_id_not_by_write_order() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let refs: Vec<_> = ["zz", "aa", "mm"]
            .iter()
            .map(|id| sref(id, "t", write_claude(&sdir, id, "zqtied identical body")))
            .collect();
        index_refs(&dir, &refs, false).unwrap();
        let ids: Vec<String> = text_search(&dir, "zqtied", 10)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect();
        assert_eq!(ids, ["aa", "mm", "zz"]);
    }

    /// Regression: an FTS-fresh sub-agent whose *catalog* is stale (e.g. first run after an
    /// event-schema upgrade) takes the catalog-only pass — which must never
    /// delete its tantivy docs. The pre-fix path issued the delete-by-id BEFORE the fresh check,
    /// so the agent's docs were dropped and never re-added: a window of silently missing results.
    #[test]
    fn fts_fresh_events_stale_subagent_keeps_its_docs() {
        let h = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let pp = write_claude(&sdir, "parent2", "orchestrator planning the work");
        write_subagent(&pp, "kid2", "zqkeepme lives only in the sub-agent");
        let parent = sref("parent2", "parent session", pp);

        // Fold the forest: sub-agent indexed AND its events stamped in the catalog.
        let folded = index_refs_with_subagents(&dir, std::slice::from_ref(&parent), false).unwrap();
        assert_eq!(folded, 1);
        assert_eq!(text_search(&dir, "zqkeepme", 10).unwrap().len(), 1);

        // Invalidate only the event catalog. Keep the independent FTS dependency baselines:
        // losing those would correctly require a whole-source FTS reread too.
        let conn = rusqlite::Connection::open(h.home.join("catalog.db")).unwrap();
        conn.execute_batch("DELETE FROM events; DELETE FROM source_dependencies WHERE consumer='events';")
            .unwrap();
        assert!(cv_core::events::needs_ingest(&parent));
        let child = cv_core::subagent_tree_of(&parent).unwrap().remove(0).session;
        assert!(cv_core::events::needs_ingest(&child));

        // The production sweep: parent and agent are both FTS-fresh, events-stale.
        assert_eq!(
            cv_core::subagent_tree_of(&parent).unwrap().len(),
            1,
            "fixture must discover exactly one sub-agent"
        );
        let changed = sweep(&dir, vec![parent.clone()], false).unwrap().changed;
        assert_eq!(changed, 0, "catalog-only pass must not rewrite tantivy docs");
        assert!(!cv_core::events::needs_ingest(&parent));
        let child_source = cv_core::source::Probe::default().snapshot(&child);
        let child_provenance = cv_core::events::Provenance {
            parent_id: Some(parent.id.clone()),
            agent_id: Some("kid2".into()),
            workflow: None,
        };
        assert!(!cv_core::events::SyncTable::load().needs_ingest(
            &child,
            &child_source,
            &child_provenance,
            &mut cv_core::source::Probe::default()
        ));

        assert_eq!(
            text_search(&dir, "zqkeepme", 10).unwrap().len(),
            1,
            "an FTS-fresh, events-stale sub-agent must keep its docs (B2)"
        );
    }

    /// The index is as fresh as it says whatever becomes of the catalog: a new cv drops the
    /// catalog's tables when their schema changes, and that must not disown a good index.
    #[test]
    fn a_wiped_catalog_leaves_the_index_fresh() {
        let h = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let pp = write_claude(&sdir, "wiped-parent", "orchestrator planning the work");
        write_subagent(&pp, "wiped-kid", "zqbaselinechild lives only in the sub-agent");
        let parent = sref("wiped-parent", "parent session", pp);
        let refs = std::slice::from_ref(&parent);
        assert_eq!(index_refs_with_subagents(&dir, refs, false).unwrap(), 1);
        for file in ["catalog.db", "catalog.db-wal", "catalog.db-shm"] {
            std::fs::remove_file(h.home.join(file)).ok();
        }
        let searched = search_suffixed(&dir, "planning", 10, Default::default(), LiveRead::All, refs).unwrap();
        assert_eq!((searched.total, searched.suffix.stale), (1, 0));
        let refilled = sweep(&dir, refs.to_vec(), false).unwrap();
        assert_eq!(
            (refilled.changed, refilled.unchanged),
            (0, 2),
            "the catalog refills; no document is rewritten"
        );
        assert_eq!(sweep(&dir, refs.to_vec(), false).unwrap().observed.work.callbacks, 0);
    }

    /// macOS gives a volume another device number each time it is mounted.
    #[test]
    fn a_reboot_leaves_the_index_fresh() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let r = sref("rebooted", "rebooted", write_claude(&sdir, "rebooted", "zqreboot"));
        let refs = std::slice::from_ref(&r);
        index_refs(&dir, refs, false).unwrap();
        fn renumber(value: &mut serde_json::Value) {
            match value {
                serde_json::Value::Object(fields) => fields.iter_mut().for_each(|(key, value)| match key.as_str() {
                    "dev" => *value = 7.into(),
                    _ => renumber(value),
                }),
                serde_json::Value::Array(values) => values.iter_mut().for_each(renumber),
                _ => {}
            }
        }
        edit_record(&dir, &r.id, renumber);
        assert_eq!(record_of(&dir, &r).unwrap().primary.unwrap().dev, 7);
        let searched = search_suffixed(&dir, "zqreboot", 1, Default::default(), LiveRead::All, refs).unwrap();
        assert_eq!((searched.total, searched.suffix.stale), (1, 0));
    }

    #[test]
    fn adopted_agent_copies_have_one_stable_authority_and_parent() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let a = sref(
            "parent-a",
            "parent a",
            write_claude_msgs(&home.home, "parent-a", &[("user", "parent a")]),
        );
        let b = sref(
            "parent-b",
            "parent b",
            write_claude_msgs(&home.home, "parent-b", &[("user", "parent b")]),
        );
        let path = write_subagent(a.path.to_str().unwrap(), "shared", "sapphire agent a");
        let key = cv_core::SessionRef::new("agent-shared", cv_core::Harness::Claude, path).session_selector();
        write_subagent(b.path.to_str().unwrap(), "shared", "amber agent b");
        let first = sweep(&dir, vec![b.clone(), a.clone()], true).unwrap();
        assert_eq!(first.changed, 3);
        let (index, fields) = open_existing(&dir).unwrap();
        let meta = meta_doc(&index.reader().unwrap().searcher(), &fields, &key)
            .unwrap()
            .unwrap();
        assert_eq!(
            meta.get_first(fields.parent_id).and_then(|v| v.as_str()),
            Some("parent-a")
        );
        assert!(text_search_ids(&dir, "amber").unwrap().is_empty());
        assert_eq!(sweep(&dir, vec![a.clone(), b.clone()], false).unwrap().changed, 0);
        let mut top = sref(
            "agent-shared",
            "direct copy",
            write_claude_msgs(&home.home, "direct-copy", &[("user", "topaz direct agent")]),
        );
        top.updated_at = chrono::DateTime::from_timestamp(10, 0);
        assert_eq!(
            sweep(&dir, vec![a.clone(), b.clone(), top.clone()], false)
                .unwrap()
                .changed,
            1
        );
        let (index, fields) = open_existing(&dir).unwrap();
        let meta = meta_doc(&index.reader().unwrap().searcher(), &fields, &key)
            .unwrap()
            .unwrap();
        assert!(meta.get_first(fields.parent_id).is_none());
        assert_eq!(
            text_search_ids(&dir, "topaz").unwrap(),
            HashSet::from(["agent-shared".to_owned()])
        );
        assert_eq!(
            sweep(&dir, vec![top.clone(), b.clone(), a.clone()], false)
                .unwrap()
                .changed,
            0
        );
        std::fs::remove_file(top.path).unwrap();
        assert_eq!(sweep(&dir, vec![b, a], false).unwrap().changed, 1);
        assert!(text_search_ids(&dir, "topaz").unwrap().is_empty());
    }

    #[test]
    fn same_path_folded_and_direct_authority_refresh_event_parent_both_ways() {
        let home = IsolatedHome::new();
        let dir = tmpdir();
        let parent = sref(
            "parent",
            "parent",
            write_claude_msgs(&home.home, "parent", &[("user", "parent prompt")]),
        );
        let child = write_subagent(parent.path.to_str().unwrap(), "shared", "placeholder");
        std::fs::write(
            &child,
            format!(
                "{}\n",
                serde_json::json!({
                    "type":"assistant","uuid":"edit","sessionId":"agent-shared",
                    "timestamp":"2026-01-01T00:00:00Z","cwd":"/copy-authority",
                    "message":{"role":"assistant","model":"test","content":[{"type":"tool_use",
                        "id":"edit","name":"Edit","input":{"file_path":"/copy-authority/touched.rs",
                            "old_string":"before","new_string":"after"}}]}
                })
            ),
        )
        .unwrap();
        let direct = cv_core::subagent_tree_of(&parent).unwrap().pop().unwrap().session;
        let attribution = || -> Option<String> {
            rusqlite::Connection::open(home.home.join("catalog.db"))
                .unwrap()
                .query_row(
                    "SELECT parent_id FROM event_sessions WHERE harness='claude' AND session_id='agent-shared'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        sweep(&dir, vec![parent.clone()], true).unwrap();
        assert_eq!(attribution().as_deref(), Some("parent"));
        assert_eq!(
            cv_core::events::events_for("claude", "agent-shared", None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            sweep(&dir, vec![parent.clone(), direct.clone()], false)
                .unwrap()
                .changed,
            1
        );
        assert_eq!(
            attribution(),
            None,
            "direct authority must remove folded attribution on the same source"
        );
        assert_eq!(
            sweep(&dir, vec![direct.clone(), parent.clone()], false)
                .unwrap()
                .changed,
            0
        );
        assert_eq!(sweep(&dir, vec![parent.clone()], false).unwrap().changed, 1);
        assert_eq!(
            attribution().as_deref(),
            Some("parent"),
            "folded authority must restore its parent"
        );
        assert_eq!(sweep(&dir, vec![parent.clone()], false).unwrap().changed, 0);
        assert_eq!(
            cv_core::events::events_for("claude", "agent-shared", None)
                .unwrap()
                .len(),
            1
        );
        // Another actual producer can publish direct attribution without touching FTS.
        cv_core::events::ingest_ref(&direct).unwrap();
        assert_eq!(attribution(), None);
        let restored = sweep(&dir, vec![parent.clone()], false).unwrap();
        assert_eq!(restored.changed, 0, "event-only authority repair preserves FTS");
        assert!(restored.observed.work.callbacks > 0);
        assert_eq!(attribution().as_deref(), Some("parent"));
        assert_eq!(
            sweep(&dir, vec![parent], false).unwrap().observed.work,
            SweepWork::default()
        );
    }

    /// The forest fold also tees sub-agent events into the catalog WITH provenance: a file the
    /// sub-agent edited surfaces in `cv touched`, attributed to the agent + its parent.
    #[test]
    fn subagent_events_ride_along_with_provenance() {
        let h = IsolatedHome::new();
        let dir = tmpdir();

        let pp = write_claude_msgs(&h.home, "evt-parent", &[("user", "spawn an agent to touch a file")]);
        // A sub-agent whose assistant turn edits a file.
        let stem = Path::new(&pp).file_stem().unwrap().to_str().unwrap().to_string();
        let sub_dir = Path::new(&pp).parent().unwrap().join(&stem).join("subagents");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let sub_path = sub_dir.join("agent-ed1.jsonl");
        // Absolute target so the catalog query is unambiguous (the agent transcript carries no cwd
        // of its own, so a relative path wouldn't absolutize the same way the query side does).
        let line = serde_json::json!({
            "type": "assistant", "uuid": "agent-ed1", "sessionId": "agent-ed1",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Edit",
                 "input": {"file_path": "/repo/src/only_subagent.rs", "old_string": "a", "new_string": "b"}}
            ]}
        });
        std::fs::write(&sub_path, format!("{line}\n")).unwrap();

        let mut parent = sref("evt-parent", "parent", pp);
        parent.cwd = Some("/repo".into());

        index_refs_with_subagents(&dir, std::slice::from_ref(&parent), true).unwrap();

        // The sub-agent's edit is in the catalog, attributed to it + its parent.
        let touched = cv_core::events::sessions_touching("/repo/src/only_subagent.rs", true).unwrap();
        assert_eq!(touched.len(), 1, "sub-agent edit must be catalogued");
        let t = &touched[0];
        assert_eq!(t.session_id, "agent-ed1");
        assert_eq!(t.parent_id.as_deref(), Some("evt-parent"));
        assert_eq!(t.agent_id.as_deref(), Some("ed1"));

        // And the per-session events carry it too.
        let rows = cv_core::events::events_for("claude", "agent-ed1", None).unwrap();
        let edit = rows.iter().find(|e| e.kind == "file_edit").expect("edit event");
        assert_eq!(edit.parent_id.as_deref(), Some("evt-parent"));
        assert_eq!(edit.agent_id.as_deref(), Some("ed1"));
    }

    /// The preview rides only the session's *first* chunk doc, but a hit can score on a *later*
    /// chunk — the fallback must still find the preview via the by-id lookup. Also caps length.
    #[test]
    fn preview_fallback_found_even_when_hit_is_a_late_chunk() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        // Marker only in the trailing chunk, so the sole matching doc has no preview field.
        let mut body = "padding ".repeat(700_000);
        assert!(body.len() > CHUNK_BYTES, "fixture must exceed one chunk");
        body.push_str("zqxmarker");
        let p = write_claude(&sdir, "bigone", &body);
        index_refs(&dir, &[sref("bigone", "huge doomed session", p.clone())], false).unwrap();

        std::fs::remove_file(&p).unwrap();

        let hits = text_search(&dir, "zqxmarker", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "bigone");
        assert!(
            hits[0].snippet.starts_with("padding padding"),
            "the preview the meta doc stores expected: {:?}",
            hits[0].snippet
        );
        assert!(hits[0].snippet.ends_with("(source file moved)"));
        // The stored preview itself is capped (marker text rides on top of it).
        let stored = hits[0].snippet.trim_end_matches(" (source file moved)").chars().count();
        assert!(stored <= PREVIEW_CHARS, "preview over cap: {stored} chars");
    }

    /// A hit shows the session's current label, from its meta doc, even when the body doc that
    /// scored was written before the label was known (here a chunk flushed before the first user
    /// message, the label's source, arrived).
    #[test]
    fn a_hit_is_labelled_by_the_meta_doc_not_by_the_chunk_that_scored() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        // The marker opens the first 4 MB chunk, flushed before the user message arrives.
        let early = format!("zqearly {}", "padding ".repeat(700_000));
        let p = write_claude_msgs(&sdir, "late", &[("assistant", &early), ("user", "zqlabel hello")]);
        index_refs(&dir, &[sref_untitled("late", p)], false).unwrap();
        let hits = text_search(&dir, "zqearly", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.as_deref(), Some("zqlabel hello"));
    }

    /// The claude transcripts and plain codex rollouts of the cv-core corpus: the adapters whose
    /// passes resume.
    fn resumable_corpus() -> Vec<(cv_core::Harness, std::path::PathBuf)> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../cv-core/tests/corpus");
        fn files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    files(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        for (dir, h) in [("claude", cv_core::Harness::Claude), ("codex", cv_core::Harness::Codex)] {
            let mut paths = Vec::new();
            files(&root.join(dir), &mut paths);
            for p in paths {
                let name = p.file_name().unwrap().to_string_lossy().into_owned();
                let top = match h {
                    cv_core::Harness::Claude => p
                        .parent()
                        .and_then(|d| d.parent())
                        .is_some_and(|d| d.ends_with("projects")),
                    _ => name.starts_with("rollout-"),
                };
                if top && name.ends_with(".jsonl") {
                    out.push((h, p));
                }
            }
        }
        out
    }

    /// A copy of each of `n` corpus transcripts (the larger ones, alternating claude and codex)
    /// under `dir`, with the refs a discovery would hand the sweep.
    fn resumable_fleet(dir: &Path, n: usize) -> Vec<(cv_core::SessionRef, Vec<u8>)> {
        let mut all = resumable_corpus();
        all.sort_by_key(|(_, p)| std::cmp::Reverse(std::fs::metadata(p).unwrap().len()));
        let (claude, codex): (Vec<_>, Vec<_>) = all.into_iter().partition(|(h, _)| *h == cv_core::Harness::Claude);
        // The zip below pairs the kinds; an empty side would silently shrink the fleet to zero.
        assert!(!claude.is_empty() && !codex.is_empty());
        claude
            .into_iter()
            .zip(codex)
            .flat_map(|(a, b)| [a, b])
            .take(n)
            .map(|(h, src)| {
                // Independent source projects: appending one session must not also change a
                // sibling consulted by another session's conditional fork inference.
                let project = dir.join(src.file_stem().unwrap());
                std::fs::create_dir_all(&project).unwrap();
                let p = project.join(src.file_name().unwrap());
                let bytes = std::fs::read(&src).unwrap();
                let r = cv_core::SessionRef {
                    id: p.file_stem().unwrap().to_string_lossy().into_owned(),
                    harness: h,
                    path: p,
                    cwd: Some("/home/u/proj".into()),
                    title: None,
                    created_at: chrono::DateTime::from_timestamp(1, 0),
                    updated_at: chrono::DateTime::from_timestamp(2, 0),
                    message_count: Some(1),
                };
                (r, bytes)
            })
            .collect()
    }

    /// Words of the sessions' text, every few: terms a resumed and a whole index must agree on.
    fn some_words(refs: &[cv_core::SessionRef]) -> Vec<String> {
        let mut words = std::collections::BTreeSet::new();
        for r in refs {
            let s = cv_core::harness::for_harness(r.harness).unwrap().parse(r).unwrap();
            let text: String = s.messages.iter().filter_map(|m| m.text()).collect::<Vec<_>>().join(" ");
            for w in text
                .split(|c: char| !c.is_alphanumeric())
                .filter(|w| w.len() >= 5)
                .step_by(23)
            {
                words.insert(w.to_lowercase());
            }
        }
        words.into_iter().collect()
    }

    /// Everything a sweep leaves for `refs`, comparably: every live doc's stored fields (sorted),
    /// the hits for each word, and each session's events and affordance counts.
    fn observe(dir: &Path, refs: &[cv_core::SessionRef], words: &[String]) -> Vec<String> {
        let mut out = all_docs(dir);
        for w in words {
            let mut hits: Vec<String> = text_search(dir, w, 100)
                .unwrap()
                .into_iter()
                .map(|h| format!("{} {:?} {:?} {:?}", h.id, h.title, h.updated_at, h.snippet))
                .collect();
            hits.sort();
            out.push(format!("{w}: {hits:?}"));
        }
        let counts = cv_core::catalog::AffordanceTable::load();
        for r in refs {
            out.push(format!(
                "{:?}",
                cv_core::events::events_for(r.harness.as_str(), &r.id, None).unwrap()
            ));
            out.push(format!("{:?}", counts.counts(r)));
        }
        out
    }

    /// A whole sweep of the files as they are now, into a fresh index and catalog.
    fn whole_sweep(refs: &[cv_core::SessionRef], words: &[String]) -> Vec<String> {
        whole_sweep_with_work(refs, words).0
    }

    fn whole_sweep_with_work(refs: &[cv_core::SessionRef], words: &[String]) -> (Vec<String>, SweepWork) {
        let (dir, home) = (tmpdir(), tmpdir());
        let scope = (*cv_core::env::Env::current()).clone().enter();
        scope.set("CLUSTERVISION_HOME", &*home);
        scope.remove("CLUSTERVISION_CACHE");
        let swept = sweep(&dir, refs.to_vec(), false).unwrap();
        assert_eq!((swept.resumed, swept.errors), (0, 0));
        let seen = observe(&dir, refs, words);
        drop(scope);

        (seen, swept.observed.work)
    }

    /// Write the first `num/den` of each transcript, cut inside a line as a live writer leaves it.
    fn write_heads(fleet: &[(cv_core::SessionRef, Vec<u8>)], num: usize, den: usize) {
        for (r, bytes) in fleet {
            std::fs::write(&r.path, &bytes[..bytes.len() * num / den]).unwrap();
        }
    }

    /// The append case end to end: a sweep over the heads of claude and codex transcripts, the
    /// rest appended, a second sweep that resumes each from its mark — and the index, events and
    /// counts it leaves are exactly a whole sweep's of the grown files. A third append resumes
    /// from the second sweep's marks the same way.
    #[test]
    fn a_resumed_sweep_leaves_what_a_whole_sweep_does() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet = resumable_fleet(&sdir, 6);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        write_heads(&fleet, 1, 3);
        let fresh = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((fresh.resumed, fresh.errors), (0, 0));
        assert!(
            fresh.observed.work.callbacks > 0
                && fresh.observed.work.body_bytes > 0
                && fresh.observed.work.documents > 0
        );
        assert!(fresh.observed.work.writer_opened);
        let warm = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(warm.errors, 0);
        assert_eq!(
            warm.observed.work,
            SweepWork::default(),
            "unchanged refresh performs no parse or writer work"
        );
        let marks = cv_core::resume::MarkTable::load();
        assert!(refs.iter().all(|r| marks.get(r).is_some()), "every head left a mark");
        for (num, den) in [(2, 3), (1, 1)] {
            write_heads(&fleet, num, den);
            let swept = sweep(&dir, refs.clone(), false).unwrap();
            assert_eq!(swept.errors, 0);
            assert_eq!(
                (swept.changed, swept.resumed),
                (refs.len(), refs.len()),
                "at {num}/{den}"
            );
            let words = some_words(&refs);
            assert!(words.len() > 50, "{} words", words.len());
            let resumed = observe(&dir, &refs, &words);
            let (whole, work) = whole_sweep_with_work(&refs, &words);
            assert_eq!(resumed, whole, "at {num}/{den}");
            assert!(
                swept.observed.work.callbacks < work.callbacks,
                "suffix callbacks {:?} versus whole {:?}",
                swept.observed.work,
                work
            );
            assert!(
                swept.observed.work.body_bytes < work.body_bytes,
                "suffix searchable bytes {:?} versus whole {:?}",
                swept.observed.work,
                work
            );
            assert!(
                swept.observed.work.documents <= work.documents,
                "suffix document submissions {:?} versus whole {:?}",
                swept.observed.work,
                work
            );
        }
    }

    /// Every read leaves a mark where it ended: a claude transcript indexed at a line boundary
    /// and then appended to resumes at exactly the indexed length (the next pass reads only the
    /// appended bytes), and leaves what a whole sweep of the grown file does. A small transcript
    /// has no chunk boundary to resume from, so before end marks it was reread whole.
    #[test]
    fn an_append_rereads_only_the_appended_bytes() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet: Vec<_> = resumable_fleet(&sdir, 12)
            .into_iter()
            .filter(|(r, _)| r.harness == cv_core::Harness::Claude)
            .collect();
        assert!(fleet.len() > 2);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        let heads: Vec<usize> = fleet
            .iter()
            .map(|(r, bytes)| {
                let cut = bytes[..bytes.len() * 2 / 3].iter().rposition(|&b| b == b'\n').unwrap() + 1;
                std::fs::write(&r.path, &bytes[..cut]).unwrap();
                cut
            })
            .collect();
        let fresh = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((fresh.resumed, fresh.errors), (0, 0));
        // The mark is where the read ended, unless a spaced checkpoint lies closer to the end
        // than its own encoded state (a mark never costs more to write than the reread it saves).
        let marks = cv_core::resume::MarkTable::load();
        let mut ended = 0;
        for (r, &head) in refs.iter().zip(&heads) {
            let mark = marks.get(r).unwrap_or_else(|| panic!("{} left no mark", r.id));
            let state = cv_core::resume::Reader::default().state(r, mark).unwrap();
            let gap = head as u64 - mark.offset();
            assert!(
                gap <= serde_json::to_vec(&state).unwrap().len() as u64,
                "{}: {gap}",
                r.id
            );
            ended += usize::from(gap == 0);
        }
        assert!(ended > 0, "no mark at the end");
        write_heads(&fleet, 1, 1);
        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(
            (swept.changed, swept.resumed, swept.errors),
            (refs.len(), refs.len(), 0)
        );
        let words = some_words(&refs);
        let (whole, work) = whole_sweep_with_work(&refs, &words);
        assert_eq!(observe(&dir, &refs, &words), whole);
        assert!(
            swept.observed.work.callbacks < work.callbacks,
            "{:?} {work:?}",
            swept.observed.work
        );
    }

    /// One native Qwen chat record: the envelope the native parser keys on, plus `body`'s fields.
    fn qwen_rec(id: &str, body: serde_json::Value) -> String {
        let mut v = serde_json::json!({"uuid":id,"sessionId":"native","cwd":"/scratch",
        "timestamp":"2026-10-11T00:00:01Z","version":"0.25.1"});
        v.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
        v.to_string()
    }

    /// The native transcript up to the unterminated record: 100 user turns, a tool call, then a
    /// pending assistant reply — valid EOF records emit, but may wait for the physical newline.
    fn qwen_native_text() -> String {
        let mut text = String::new();
        for n in 0..100 {
            text.push_str(&qwen_rec(&format!("u{n}"), serde_json::json!({"type":"user",
            "provenance":"real_user","message":{"role":"user","parts":[{"text":format!("prefix sapphire message {n}")}]}})));
            text.push('\n');
        }
        text.push_str(&qwen_rec(
            "a1",
            serde_json::json!({"type":"assistant","model":"first-model",
        "message":{"role":"model","parts":[{"functionCall":{"id":"call","name":"tool_call",
            "args":{"name":"agent","arguments":{"prompt":"explore"}}}}]}}),
        ));
        text.push('\n');
        text.push_str(&qwen_rec(
            "pending",
            serde_json::json!({"type":"assistant","model":"next-model",
        "message":{"role":"model","parts":[{"text":"pending amber reply"}]}}),
        ));
        text
    }

    fn qwen_words() -> Vec<String> {
        ["sapphire", "amber", "returned", "compressed"]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// Native Qwen has stable ChatRecord boundaries: appends resume from the mark and leave what a
    /// whole sweep leaves, across counts, events and stored search docs.
    #[test]
    fn qwen_native_append_resumes_at_record_boundaries() {
        use cv_core::{Harness, SessionRef};
        let _home = IsolatedHome::new();
        let (dir, root) = (tmpdir(), tmpdir());
        let chats = root.join("projects/group/chats");
        std::fs::create_dir_all(&chats).unwrap();
        let r = SessionRef::new("native", Harness::Qwen, chats.join("native.jsonl"));
        let mut text = qwen_native_text();
        std::fs::write(&r.path, &text).unwrap();
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().resumed, 0);
        assert!(
            cv_core::resume::MarkTable::load().get(&r).is_some(),
            "native head must leave a safe chunk boundary"
        );
        let words = qwen_words();
        for suffix in [
            qwen_rec(
                "result",
                serde_json::json!({"type":"tool_result","message":{"role":"user","parts":[
            {"functionResponse":{"id":"call","name":"tool_call","response":{"output":"returned emerald"}}}]},
            "toolCallResult":{"callId":"call","status":"success"}}),
            ),
            qwen_rec(
                "compact",
                serde_json::json!({"type":"system","subtype":"chat_compression","systemPayload":{
            "info":{"originalTokenCount":99,"newTokenCount":9},"compressedHistory":[{"role":"user","parts":[{"text":"compressed ruby"}]}]}}),
            ),
        ] {
            text.push('\n');
            text.push_str(&suffix);
            text.push('\n');
            std::fs::write(&r.path, &text).unwrap();
            let swept = sweep(&dir, vec![r.clone()], false).unwrap();
            assert_eq!((swept.changed, swept.resumed), (1, 1));
            assert_eq!(
                observe(&dir, std::slice::from_ref(&r), &words),
                whole_sweep(std::slice::from_ref(&r), &words)
            );
        }
    }

    /// A sidecar edit must not reuse checkpointed lineage, even alongside transcript growth.
    #[test]
    fn qwen_sidecar_metadata_edit_does_not_resume() {
        use cv_core::{Harness, SessionRef};
        let _home = IsolatedHome::new();
        let (dir, root) = (tmpdir(), tmpdir());
        let chats = root.join("projects/group/chats");
        std::fs::create_dir_all(&chats).unwrap();
        let r = SessionRef::new("native", Harness::Qwen, chats.join("native.jsonl"));
        let result = qwen_rec(
            "result",
            serde_json::json!({"type":"tool_result","message":{"role":"user","parts":[
        {"functionResponse":{"id":"call","name":"tool_call","response":{"output":"returned emerald"}}}]},
        "toolCallResult":{"callId":"call","status":"success"}}),
        );
        let compact = qwen_rec(
            "compact",
            serde_json::json!({"type":"system","subtype":"chat_compression","systemPayload":{
        "info":{"originalTokenCount":99,"newTokenCount":9},"compressedHistory":[{"role":"user","parts":[{"text":"compressed ruby"}]}]}}),
        );
        let text = format!("{}\n{}\n\n{}\n", qwen_native_text(), result, compact);
        std::fs::write(&r.path, &text).unwrap();

        let sub = root.join("projects/group/subagents/native");
        std::fs::create_dir_all(&sub).unwrap();
        let child = SessionRef::new("agent-worker", Harness::Qwen, sub.join("agent-worker.jsonl"));
        let meta = sub.join("agent-worker.meta.json");
        std::fs::write(&meta, r#"{"toolUseId":"old","subagentName":"worker"}"#).unwrap();
        std::fs::write(&child.path, &text).unwrap();
        sweep(&dir, vec![r.clone(), child.clone()], false).unwrap();
        std::fs::write(&meta, r#"{"toolUseId":"new","subagentName":"worker"}"#).unwrap();
        std::fs::write(
            &child.path,
            format!(
                "{text}\n{}\n",
                qwen_rec(
                    "last",
                    serde_json::json!({"type":"user",
        "message":{"role":"user","parts":[{"text":"child append"}]}})
                )
            ),
        )
        .unwrap();
        let swept = sweep(&dir, vec![r.clone(), child.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (1, 0));
        assert_eq!(
            observe(&dir, &[r.clone(), child.clone()], &qwen_words()),
            whole_sweep(&[r, child], &qwen_words())
        );
    }

    /// Legacy Qwen replay replaces old record IDs: the grown file re-reads whole instead of
    /// resuming, and the replaced records leave nothing searchable behind.
    #[test]
    fn qwen_legacy_replay_replaces_old_ids_with_a_full_reread() {
        use cv_core::{Harness, SessionRef};
        let _home = IsolatedHome::new();
        let (dir, root) = (tmpdir(), tmpdir());
        let legacy_dir = root.join("tmp/hash/chats");
        std::fs::create_dir_all(&legacy_dir).unwrap();
        let legacy = SessionRef::new("legacy", Harness::Qwen, legacy_dir.join("session-legacy.jsonl"));
        let mut old = String::from(
            r#"{"sessionId":"legacy","startTime":"2026-10-11T00:00:00Z","lastUpdated":"2026-10-11T00:00:01Z","kind":"main"}"#,
        );
        for n in 0..60 {
            old.push_str(&format!(
                "\n{{\"id\":\"u{n}\",\"type\":\"user\",\"content\":\"legacy prompt\"}}"
            ));
        }
        old.push_str("\n{\"id\":\"answer\",\"type\":\"gemini\",\"content\":\"obsolete sapphire\"}\n");
        std::fs::write(&legacy.path, &old).unwrap();
        sweep(&dir, vec![legacy.clone()], false).unwrap();
        old.push_str("{\"id\":\"answer\",\"type\":\"gemini\",\"content\":\"replacement amber\"}\n");
        std::fs::write(&legacy.path, &old).unwrap();
        let swept = sweep(&dir, vec![legacy.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (1, 0));
        let words = qwen_words();
        assert_eq!(
            observe(&dir, std::slice::from_ref(&legacy), &words),
            whole_sweep(std::slice::from_ref(&legacy), &words)
        );
        assert!(text_search(&dir, "sapphire", 100).unwrap().is_empty());
        assert!(!text_search(&dir, "amber", 100).unwrap().is_empty());
    }

    #[test]
    fn a_copied_index_keeps_its_baselines() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet = resumable_fleet(&sdir, 2);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        write_heads(&fleet, 1, 3);
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, refs.len());
        // The catalog and index travel together; the copy's path differs, its identity does not.
        let copy = tmpdir();
        std::fs::remove_dir_all(&*copy).unwrap();
        assert!(std::process::Command::new("cp")
            .arg("-R")
            .arg(&*dir)
            .arg(&*copy)
            .status()
            .unwrap()
            .success());
        assert_eq!(sweep(&copy, refs.clone(), false).unwrap().changed, 0);
    }

    #[test]
    fn fts_only_reread_keeps_event_checkpoints_for_later_append() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet = resumable_fleet(&sdir, 2);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        write_heads(&fleet, 1, 3);
        sweep(&dir, refs.clone(), false).unwrap();
        for r in &refs {
            edit_record(&dir, &r.id, |record| record["version"] = 0.into());
            assert!(!cv_core::events::needs_ingest(r));
        }
        let reread = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((reread.changed, reread.resumed), (refs.len(), 0));
        write_heads(&fleet, 1, 1);
        let appended = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(
            appended.resumed,
            refs.len(),
            "FTS-only rereads must keep event checkpoint coverage"
        );
        let words = some_words(&refs);
        assert_eq!(observe(&dir, &refs, &words), whole_sweep(&refs, &words));
    }

    #[test]
    fn failed_event_publication_cannot_advance_a_resume_mark_on_retry() {
        let home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet = resumable_fleet(&sdir, 2);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        write_heads(&fleet, 1, 3);
        sweep(&dir, refs.clone(), false).unwrap();
        assert!(refs.iter().all(|r| cv_core::resume::MarkTable::load().get(r).is_some()));
        let before: Vec<_> = refs
            .iter()
            .map(|r| {
                format!(
                    "{:?}",
                    cv_core::events::events_for(r.harness.as_str(), &r.id, None).unwrap()
                )
            })
            .collect();
        let conn = rusqlite::Connection::open(home.home.join("catalog.db")).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_event BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'test'); END;",
        )
        .unwrap();
        write_heads(&fleet, 1, 1);
        let grown = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(grown.resumed, refs.len());
        assert_eq!(grown.errors, refs.len(), "publication failures must be reported");
        assert!(grown
            .first_error
            .as_deref()
            .unwrap()
            .contains("event publication failed"));
        assert!(
            grown.first_error.as_deref().unwrap().contains("test"),
            "retain the SQLite error reason"
        );
        // FTS commits successfully, but the event suffix transaction rolls back and its mark
        // must be removed. An events-only retry over an unchanged source must read whole.
        for (r, expected) in refs.iter().zip(&before) {
            assert_eq!(
                format!(
                    "{:?}",
                    cv_core::events::events_for(r.harness.as_str(), &r.id, None).unwrap()
                ),
                *expected
            );
            assert!(cv_core::events::needs_ingest(r));
            assert!(cv_core::resume::MarkTable::load().get(r).is_none());
            let source = cv_core::source::Probe::default().snapshot(r);
            assert!(
                cv_core::catalog::AffordanceTable::load()
                    .counts_with_source(r, &source)
                    .is_some(),
                "event rollback must not prevent independent counts publication on the reused connection"
            );
        }
        conn.execute_batch("DROP TRIGGER reject_event;").unwrap();
        let retry = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((retry.resumed, retry.errors), (0, 0));
        for r in &refs {
            assert!(!cv_core::events::needs_ingest(r));
        }
        let words = some_words(&refs);
        assert_eq!(observe(&dir, &refs, &words), whole_sweep(&refs, &words));
    }

    /// An index of another layout is refused by a query and by a refresh, and replaced only when
    /// asked to be: it may be another cv's.
    #[test]
    fn another_layout_is_refused_and_a_rebuild_replaces_it() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let r = sref("current", "current", write_claude(&sdir, "current", "zqcurrent"));
        let refs = std::slice::from_ref(&r);
        let mut old = serde_json::to_value(build_schema()).unwrap();
        old.as_array_mut().unwrap().retain(|field| field["name"] != "record");
        let old: Schema = serde_json::from_value(old).unwrap();
        let index = with_tokenizer(Index::create_in_dir(&*dir, old.clone()).unwrap());
        let mut writer = index.writer(15_000_000).unwrap();
        let mut doc = TantivyDocument::default();
        doc.add_text(old.get_field("title").unwrap(), "obsolete");
        writer.add_document(doc).unwrap();
        writer.commit().unwrap();
        // A raw tantivy writer: join its post-commit GC as `ingest::Writer` does on drop.
        writer.wait_merging_threads().unwrap();
        drop(index);
        assert!(open_existing(&dir)
            .err()
            .unwrap()
            .to_string()
            .contains("cv index --rebuild"));
        assert!(index_sessions(&dir, refs, false).is_err());
        let existing = Index::open_in_dir(&*dir).unwrap();
        assert_eq!(existing.reader().unwrap().searcher().num_docs(), 1);
        drop(existing);
        index_sessions(&dir, refs, true).unwrap();
        assert_eq!(text_search_ids(&dir, "zqcurrent").unwrap().len(), 1);
        assert!(text_search_ids(&dir, "obsolete").unwrap().is_empty());
    }

    /// A title-changing append cannot keep prefix title postings: Boolean clauses are
    /// evaluated within each body document, not joined through the latest meta document.
    #[test]
    fn discovery_metadata_title_append_matches_whole_index() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = write_claude(&sdir, "titles", &format!("prefixneedle {}", "ordinary ".repeat(1000)));
        let mut r = sref("titles", "obsolete", path.clone());
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 1);
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type":"user", "uuid":"tail", "message":{"role":"user","content":"tailneedle"}
                })
            ),
        );
        r.title = Some("current".into());
        r.updated_at = chrono::DateTime::from_timestamp(3, 0);
        let swept = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed, swept.errors), (1, 0, 0));
        assert!(text_search(&dir, "title:obsolete", 10).unwrap().is_empty());
        assert!(text_search(&dir, "title:obsolete AND body:prefixneedle", 10)
            .unwrap()
            .is_empty());
        let hits = text_search(&dir, "title:current AND body:prefixneedle", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title.as_deref(), Some("current"));
        let words = [
            "title:obsolete",
            "title:current",
            "title:current AND body:prefixneedle",
            "tailneedle",
        ]
        .map(str::to_string);
        assert_eq!(
            observe(&dir, std::slice::from_ref(&r), &words),
            whole_sweep(std::slice::from_ref(&r), &words)
        );

        // The next append changes only replaceable updated_at and retains prefix docs.
        append(
            &path,
            &format!(
                "{}\n",
                serde_json::json!({
                    "type":"user", "uuid":"tail2", "message":{"role":"user","content":"nextneedle"}
                })
            ),
        );
        r.updated_at = chrono::DateTime::from_timestamp(4, 0);
        let swept = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed, swept.errors), (1, 1, 0));
        assert_eq!(observe(&dir, &[r.clone()], &words), whole_sweep(&[r], &words));
    }

    /// Discovery inputs can change without changing the transcript tuple (sidecar metadata,
    /// a new parent attribution, or caller-provided metadata). Skip must account for them too.
    #[test]
    fn discovery_metadata_guard_covers_static_fields_and_metadata_only_changes() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = write_claude(&sdir, "metadata", "bodyneedle");
        let mut r = sref("metadata", "obsolete", path);
        sweep(&dir, vec![r.clone()], false).unwrap();
        r.title = Some("current".into());
        r.cwd = Some("/changed/project".into());
        r.created_at = chrono::DateTime::from_timestamp(8, 0);
        r.updated_at = chrono::DateTime::from_timestamp(9, 0);
        let swept = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed, swept.errors), (1, 0, 0));
        let words = [
            "title:obsolete",
            "title:current AND body:bodyneedle",
            "cwd:changed AND body:bodyneedle",
        ]
        .map(str::to_string);
        assert_eq!(
            observe(&dir, std::slice::from_ref(&r), &words),
            whole_sweep(std::slice::from_ref(&r), &words)
        );
        assert_eq!(sweep(&dir, vec![r.clone()], false).unwrap().changed, 0);
        r.updated_at = chrono::DateTime::from_timestamp(10, 0);
        let updated = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((updated.changed, updated.resumed, updated.errors), (1, 0, 0));
        assert_eq!(
            observe(&dir, std::slice::from_ref(&r), &words),
            whole_sweep(std::slice::from_ref(&r), &words)
        );
        let base = DiscoveryMetadata::new(&r, &Default::default());
        let mut alternatives = Vec::new();
        for field in 0..9 {
            let mut changed = base.clone();
            match field {
                0 => changed.session.id.push('x'),
                1 => changed.session.harness = cv_core::Harness::Codex,
                2 => changed.session.path.push("x"),
                3 => changed.session.cwd = None,
                4 => changed.session.title = None,
                5 => changed.session.created_at = None,
                6 => changed.parent_id = Some("parent".into()),
                7 => changed.agent_id = Some("agent".into()),
                _ => changed.workflow = Some("workflow".into()),
            }
            alternatives.push(changed);
        }
        assert!(alternatives.iter().all(|changed| !base.same_body(changed)));
        let mut empty = base.clone();
        empty.session.title = Some(String::new());
        let mut absent = empty.clone();
        absent.session.title = None;
        assert!(!empty.same_body(&absent));
        let mut updated = base.clone();
        updated.session.updated_at = None;
        assert_ne!(base, updated);
        assert!(base.same_body(&updated));
        let counted = cv_core::SessionRef {
            message_count: Some(7),
            ..r.clone()
        };
        assert_eq!(
            DiscoveryMetadata::new(&counted, &Default::default()),
            base,
            "a count filled after the pass leaves the docs fresh"
        );
    }

    #[cfg(unix)]
    #[test]
    fn primary_identity_restored_rewrite_refreshes_index_events_and_counts() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = sdir.join("identity.jsonl");
        let body: String = (0..20).map(|i| {
            let content = if i == 10 {
                serde_json::json!([
                    {"type":"text", "text":"oldneedle"},
                    {"type":"tool_use", "id":"edit", "name":"Read", "input":{"file_path":"/old.rs","old_string":"old","new_string":"new"}},
                    {"type":"tool_use", "id":"todo", "name":"TodoWrite", "input":{"todos":[{"content":"task","status":"pending"}]}}
                ])
            } else { serde_json::json!("ordinary ".repeat(500)) };
            format!("{}\n", serde_json::json!({"type":if i==10 {"assistant"} else {"user"},
                "uuid":format!("u{i}"), "message":{"role":if i==10 {"assistant"} else {"user"}, "content":content}}))
        }).collect();
        std::fs::write(&path, &body).unwrap();
        let r = sref("identity", "stabletitle", path.to_string_lossy().into_owned());
        sweep(&dir, vec![r.clone()], false).unwrap();
        let old_counts = cv_core::catalog::AffordanceTable::load().counts(&r).unwrap();
        let old_events = cv_core::events::events_for(r.harness.as_str(), &r.id, None).unwrap();
        let head = cv_core::resume::MarkTable::load().get(&r).unwrap().clone();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let rewritten = body
            .replace("oldneedle", "newneedle")
            .replace("\"Read\"", "\"Edit\"")
            .replace("TodoWrite", "OtherTool")
            .replace("/old.rs", "/new.rs");
        assert_eq!(body.len(), rewritten.len());
        std::fs::write(&path, rewritten).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert!(head.prefix.holds(&path));
        let swept = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((swept.changed, swept.resumed, swept.errors), (1, 0, 0));
        assert!(text_search(&dir, "oldneedle", 10).unwrap().is_empty());
        assert_eq!(text_search(&dir, "newneedle", 10).unwrap().len(), 1);
        assert_ne!(
            old_counts,
            cv_core::catalog::AffordanceTable::load().counts(&r).unwrap()
        );
        assert_ne!(
            format!("{old_events:?}"),
            format!(
                "{:?}",
                cv_core::events::events_for(r.harness.as_str(), &r.id, None).unwrap()
            )
        );
        let words = ["oldneedle", "newneedle"].map(str::to_string);
        assert_eq!(
            observe(&dir, std::slice::from_ref(&r), &words),
            whole_sweep(std::slice::from_ref(&r), &words)
        );
        let unchanged = sweep(&dir, vec![r], false).unwrap();
        assert_eq!((unchanged.changed, unchanged.observed.work.callbacks), (0, 0));
    }

    #[test]
    fn source_disappearing_before_read_keeps_committed_index_until_rediscovery() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = write_claude(&sdir, "vanishing", "zqcommitted");
        let r = sref("vanishing", "vanishing", path.clone());
        index_refs(&dir, std::slice::from_ref(&r), false).unwrap();
        std::fs::write(&path, "{}\n").unwrap();
        *BEFORE_PASS.lock().unwrap() = Some((
            PathBuf::from(&path),
            Box::new(|source| match std::fs::remove_file(source) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            }),
        ));
        let result = sweep(&dir, vec![r.clone()], false);
        *BEFORE_PASS.lock().unwrap() = None;
        let swept = result.unwrap();
        assert_eq!(swept.errors, 1);
        assert_eq!(text_search_indexed(&dir, "zqcommitted", 10).unwrap().len(), 1);
        let searched = search_suffixed(
            &dir,
            "zqcommitted",
            10,
            crate::SearchFilter::default(),
            LiveRead::All,
            &[r],
        )
        .unwrap();
        assert_eq!(searched.hits.len(), 1, "live failure retains the last good indexed hit");
        assert_eq!(searched.suffix.failed, 1);
        assert!(searched.suffix.unread_line().unwrap().contains("unreadable"));
        let swept = sweep(&dir, Vec::new(), false).unwrap();
        assert_eq!(swept.removed, 1);
        assert!(text_search_indexed(&dir, "zqcommitted", 10).unwrap().is_empty());
    }

    /// A pass that fails while its source changes is read again, whole, once; one that fails on
    /// unchanged sources is reported, the rest of the index committed, and a later pass retries.
    #[cfg(unix)]
    #[test]
    fn a_pass_failing_on_a_changed_source_is_retried_and_one_on_an_unchanged_source_reported() {
        use std::io::Write;
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let line = |i: usize, word: &str| {
            format!(
                "{}\n",
                serde_json::json!({"type": "user", "uuid": format!("u{i}"), "sessionId": "s",
                    "message": {"role": "user", "content": format!("message {i} {word}")}})
            )
        };
        let flaky = sdir.join("flaky.jsonl");
        let steady = sdir.join("steady.jsonl");
        std::fs::write(&flaky, line(0, "zqfirst")).unwrap();
        std::fs::write(&steady, line(0, "zqsteady")).unwrap();
        let refs = vec![
            sref("flaky", "flaky", flaky.to_string_lossy().into_owned()),
            sref("steady", "steady", steady.to_string_lossy().into_owned()),
        ];
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = |grow: bool| -> BeforePass {
            let calls = calls.clone();
            Box::new(move |source| {
                if calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    if grow {
                        let mut file = std::fs::OpenOptions::new().append(true).open(source)?;
                        file.write_all(line(1, "zqappended").as_bytes())?;
                    }
                    anyhow::bail!("injected read failure");
                }
                Ok(())
            })
        };
        *BEFORE_PASS.lock().unwrap() = Some((flaky.clone(), hook(true)));
        let swept = sweep(&dir, refs.clone(), false);
        *BEFORE_PASS.lock().unwrap() = None;
        let swept = swept.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2, "one retry");
        assert_eq!((swept.changed, swept.errors), (2, 0));
        assert_eq!(text_search(&dir, "zqappended", 10).unwrap().len(), 1);

        // Unchanged sources: no retry; the failure is a warning, not the pass's.
        std::fs::write(&flaky, line(0, "zqrewritten")).unwrap();
        std::fs::write(&steady, format!("{}{}", line(0, "zqsteady"), line(1, "zqmore"))).unwrap();
        calls.store(0, std::sync::atomic::Ordering::SeqCst);
        *BEFORE_PASS.lock().unwrap() = Some((flaky.clone(), hook(false)));
        let swept = sweep(&dir, refs.clone(), false);
        *BEFORE_PASS.lock().unwrap() = None;
        let swept = swept.unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "no retry");
        assert_eq!(swept.unreadable.len(), 1);
        assert_eq!(swept.unreadable[0].id, "flaky");
        assert!(swept.unreadable[0].reason.contains("injected read failure"));
        assert_eq!(text_search(&dir, "zqmore", 10).unwrap().len(), 1, "the rest committed");
        assert_eq!(
            text_search_indexed(&dir, "zqfirst", 10).unwrap().len(),
            1,
            "retain the last good body while reporting the failed revision"
        );
        let indexed = report(swept, false, false).unwrap();
        assert_eq!(indexed.unreadable.len(), 1);
        let swept = sweep(&dir, refs, false).unwrap();
        assert_eq!((swept.changed, swept.errors), (1, 0), "a later pass retries it");
        assert_eq!(text_search(&dir, "zqrewritten", 10).unwrap().len(), 1);
    }

    /// A panic in one session's read is that session's error, in one line: the pass indexes the others,
    /// newer and older, and later passes leave it alone until its source changes.
    #[test]
    fn a_session_whose_read_panics_fails_alone_and_is_left_alone_until_it_changes() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let paths = ["one", "bad", "two"].map(|id| write_claude(&sdir, id, &format!("zqheld in {id}")));
        let refs: Vec<_> = ["one", "bad", "two"]
            .iter()
            .zip(&paths)
            .map(|(id, path)| sref(id, id, path.clone()))
            .collect();
        let bad = PathBuf::from(&paths[1]);
        let reads = || PANICS.swap(0, std::sync::atomic::Ordering::Relaxed);
        *PANICS_ON.lock().unwrap() = Some(bad.clone());
        let held = || text_search_indexed(&dir, "zqheld", 10).unwrap().len();

        let first = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((first.changed, first.errors, first.left_alone), (2, 1, 0));
        let reason = &first.unreadable[0].reason;
        assert!(
            reason.contains("fts.rs") && reason.contains("zqfault in the reader"),
            "{reason}"
        );
        assert_eq!((held(), reads()), (2, 1));

        let second = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(
            (second.changed, second.unchanged, second.errors, second.left_alone),
            (0, 2, 1, 1)
        );
        assert_eq!((&second.unreadable[0].reason, reads()), (reason, 0));
        assert_eq!(pass_needed_over(&dir, &refs), Some(false));
        sweep(&dir, refs.clone(), true).unwrap();
        assert_eq!(reads(), 1, "a rebuild tries it");

        write_claude(&sdir, "bad", "zqheld in bad, which has grown");
        assert_eq!(pass_needed_over(&dir, &refs), Some(true));
        assert_eq!((sweep(&dir, refs.clone(), false).unwrap().errors, reads()), (1, 1));
        // Live reads beside the index fail on it alone too.
        let live = search_suffixed(&dir, "zqheld", 10, Default::default(), LiveRead::All, &refs).unwrap();
        assert_eq!((live.hits.len(), live.suffix.unread()), (2, 1));

        *PANICS_ON.lock().unwrap() = None;
        write_claude(&sdir, "bad", "zqheld in bad, which has grown and reads well");
        let mended = sweep(&dir, refs, false).unwrap();
        assert_eq!((mended.changed, mended.errors, held()), (1, 0, 3));
        assert!(Unread::load(&dir).of("bad", (0, 0)).is_none());
    }

    #[test]
    fn report_fails_only_for_a_failed_publication_a_pass_that_read_nothing_or_strict() {
        let unreadable = || Unreadable {
            id: "s".into(),
            harness: "claude".into(),
            reason: "Permission denied".into(),
        };
        let swept = |changed: usize, unchanged: usize, publication: usize| Swept {
            total: 2,
            changed,
            unchanged,
            errors: 1 + publication,
            first_error: (publication != 0).then(|| "event publication failed".into()),
            unreadable: vec![unreadable()],
            ..Default::default()
        };
        assert_eq!(report(swept(1, 0, 0), true, false).unwrap().unreadable.len(), 1);
        assert_eq!(report(swept(0, 1, 0), true, false).unwrap().total, 2);
        for (error, expected) in [
            (
                report(swept(1, 0, 0), true, true).unwrap_err(),
                "could not be indexed this pass",
            ),
            (
                report(swept(0, 0, 0), true, false).unwrap_err(),
                "could not be indexed this pass",
            ),
            (
                report(swept(1, 0, 1), true, false).unwrap_err(),
                "event publication failed",
            ),
        ] {
            assert!(error.to_string().contains(expected), "{error:#}");
        }
        assert_eq!(report(Swept::default(), true, true).unwrap().total, 0);
    }

    /// Unreadable persisted output fails publication, just like a source-change error.
    #[test]
    fn an_unreadable_persisted_output_fails_publication_and_retries_after_repair() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let output = sdir.join("s").join("tool-results").join("big.txt");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::create_dir(&output).unwrap();
        let stub = format!(
            "<persisted-output>\nOutput too large (66KB). Full output saved to: {}\n\nPreview (first 2KB):\nzqpreview\n</persisted-output>",
            output.display()
        );
        let path = sdir.join("s.jsonl");
        let lines = [
            serde_json::json!({"type": "assistant", "uuid": "a", "sessionId": "s", "message": {"role": "assistant",
                "content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": "big"}}]}}),
            serde_json::json!({"type": "user", "uuid": "u", "sessionId": "s", "message": {"role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "t", "content": stub}]}}),
        ];
        std::fs::write(&path, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();
        let swept = sweep(&dir, vec![sref("s", "s", path.to_string_lossy().into_owned())], false).unwrap();
        assert_eq!((swept.changed, swept.errors), (0, 1));
        assert!(text_search(&dir, "zqpreview", 10).unwrap().is_empty());
        std::fs::remove_dir(&output).unwrap();
        std::fs::write(&output, "zqhiddenoutput").unwrap();
        let repaired = sweep(&dir, vec![sref("s", "s", path.to_string_lossy().into_owned())], false).unwrap();
        assert_eq!((repaired.changed, repaired.errors), (1, 0));
        assert_eq!(text_search(&dir, "zqhiddenoutput", 10).unwrap().len(), 1);
    }

    /// A same-shaped file renamed over the transcript after a pass read it must not take that
    /// pass's mark: once it grows, resuming would keep the old file's docs for its prefix.
    #[cfg(unix)]
    #[test]
    fn a_file_renamed_over_after_the_pass_does_not_inherit_its_mark() {
        use std::io::Write;
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = sdir.join("renamed.jsonl");
        let line = |i: usize, marker: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user", "uuid": format!("u{i}"), "sessionId": "renamed",
                    "message": {"role": "user", "content": format!("{} {marker}", "stable payload ".repeat(200))}
                })
            )
        };
        let body = |marker: &str| -> String {
            (0..20)
                .map(|i| line(i, if i == 10 { marker } else { "ordinary" }))
                .collect()
        };
        std::fs::write(&path, body("zqoldword")).unwrap();
        let replacement = sdir.join("replacement.jsonl");
        std::fs::write(&replacement, body("zqnewword")).unwrap();
        let r = sref("renamed", "renamed", path.to_string_lossy().into_owned());
        let pending = replacement.clone();
        AFTER_PASS.lock().unwrap().push((
            path.clone(),
            Box::new(move |source| {
                let _ = std::fs::rename(&pending, source);
            }),
        ));
        let first = sweep(&dir, vec![r.clone()], false);
        AFTER_PASS.lock().unwrap().retain(|(source, _)| *source != path);
        first.unwrap();
        assert!(!replacement.exists(), "the hook replaced the transcript");
        let head = cv_core::resume::MarkTable::load().get(&r).unwrap().clone();
        let at = body("zqoldword").find("zqoldword").unwrap() as u64;
        assert!(
            at > 4096 && at + 4096 < head.offset(),
            "the edit is outside both samples"
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(line(20, "ordinary").as_bytes())
            .unwrap();
        let swept = sweep(&dir, vec![r], false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (1, 0));
        assert!(text_search(&dir, "zqoldword", 10).unwrap().is_empty());
        assert_eq!(text_search(&dir, "zqnewword", 10).unwrap().len(), 1);
    }

    /// A live session is written while the pass reads it. Its documents, events and mark describe
    /// what the pass read, and its baselines must publish at the length captured before the
    /// pass: the next pass then reads only what was appended. Unpublished, every pass and every
    /// search read such a session whole for as long as it stayed live.
    #[cfg(unix)]
    #[test]
    fn a_session_appended_under_its_pass_resumes_on_the_next() {
        use std::io::Write;
        let home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = sdir.join("live.jsonl");
        let line = |i: usize, marker: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "user", "uuid": format!("u{i}"), "sessionId": "live",
                    "message": {"role": "user", "content": format!("{} {marker}", "stable payload ".repeat(200))}
                })
            )
        };
        let body: String = (0..20).map(|i| line(i, "ordinary")).collect();
        std::fs::write(&path, &body).unwrap();
        let r = sref("live", "live", path.to_string_lossy().into_owned());
        let append = |text: String| {
            std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(text.as_bytes())
                .unwrap()
        };
        let late = line(20, "zqlateword");
        AFTER_PASS.lock().unwrap().push((
            path.clone(),
            Box::new(move |source| {
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(source)
                    .unwrap()
                    .write_all(late.as_bytes())
                    .unwrap();
            }),
        ));
        let first = sweep(&dir, vec![r.clone()], false);
        AFTER_PASS.lock().unwrap().retain(|(source, _)| *source != path);
        let first = first.unwrap();
        assert_eq!((first.changed, first.errors), (1, 0));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len() as usize,
            body.len() + line(20, "zqlateword").len()
        );
        let published = record_of(&dir, &r).expect("the pass committed its record");
        assert_eq!(published.primary.unwrap().len as usize, body.len());
        assert!(cv_core::events::SyncTable::load().can_resume(&r, &Default::default()));
        // Stale, as it must be: the appended line is not indexed yet.
        assert_eq!(pass_needed_over(&dir, std::slice::from_ref(&r)), Some(true));
        assert!(text_search(&dir, "zqlateword", 10).unwrap().is_empty());

        append(line(21, "zqlaterword"));
        let second = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((second.changed, second.resumed, second.errors), (1, 1, 0));
        assert_eq!(text_search(&dir, "zqlateword", 10).unwrap().len(), 1);
        assert_eq!(text_search(&dir, "zqlaterword", 10).unwrap().len(), 1);
        assert_eq!(pass_needed_over(&dir, std::slice::from_ref(&r)), Some(false));
        let resumed_docs = all_docs(&dir);
        let events = cv_core::events::events_for("claude", "live", None).unwrap().len();
        drop(home);

        // The same file indexed whole in a fresh home holds the same documents.
        let _clean_home = IsolatedHome::new();
        let clean = tmpdir();
        sweep(&clean, vec![r], false).unwrap();
        assert_eq!(resumed_docs, all_docs(&clean));
        assert_eq!(
            events,
            cv_core::events::events_for("claude", "live", None).unwrap().len()
        );
    }

    /// A Codex rollout ends on an assistant message its reader holds for the usage record that
    /// may follow. Such a read left no mark, so the rollout was read whole after every append;
    /// its mark now sits at the record that created the held message.
    #[test]
    fn a_rollout_ending_on_a_held_reply_resumes_after_an_append() {
        use std::io::Write;
        let home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = sdir.join("rollout-2026-01-01T00-00-00-held.jsonl");
        std::fs::write(&path, rollout("held", "2026-01-01T00:00:00Z", "zqfirstturn")).unwrap();
        let r = cv_core::SessionRef {
            harness: cv_core::Harness::Codex,
            ..sref("held", "held", path.to_string_lossy().into_owned())
        };
        let first = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((first.changed, first.errors), (1, 0));
        let head = cv_core::resume::MarkTable::load().get(&r).cloned();
        let head = head.expect("a read that ends on a held reply leaves a mark");
        assert!(head.offset() < std::fs::metadata(&path).unwrap().len());
        assert_eq!(text_search(&dir, "zqfirstturn", 10).unwrap().len(), 1);

        let more = rollout("held", "2026-01-01T00:01:00Z", "zqsecondturn");
        let turn: String = more.lines().skip(1).map(|line| format!("{line}\n")).collect();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(turn.as_bytes())
            .unwrap();
        let second = sweep(&dir, vec![r.clone()], false).unwrap();
        assert_eq!((second.changed, second.resumed, second.errors), (1, 1, 0));
        assert_eq!(text_search(&dir, "zqfirstturn", 10).unwrap().len(), 1);
        assert_eq!(text_search(&dir, "zqsecondturn", 10).unwrap().len(), 1);
        let resumed_docs = all_docs(&dir);
        drop(home);

        let _clean_home = IsolatedHome::new();
        let clean = tmpdir();
        sweep(&clean, vec![r], false).unwrap();
        assert_eq!(resumed_docs, all_docs(&clean));
    }

    /// Equal-size edits require a whole pass even when the old checkpoint's samples match.
    #[test]
    fn same_size_rewrite_does_not_resume_from_a_matching_sampled_mark() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let path = sdir.join("edited.jsonl");
        let body: String = (0..20)
            .map(|i| {
                let marker = if i == 10 { "zqoldone" } else { "ordinary" };
                format!(
                    "{}\n",
                    serde_json::json!({
                        "type": "user", "uuid": format!("u{i}"), "sessionId": "edited",
                        "message": {"role": "user", "content": format!("{} {marker}", "stable payload ".repeat(200))}
                    })
                )
            })
            .collect();
        std::fs::write(&path, &body).unwrap();
        let r = sref("edited", "edited", path.to_string_lossy().into_owned());
        sweep(&dir, vec![r.clone()], false).unwrap();
        let head = cv_core::resume::MarkTable::load().get(&r).unwrap().clone();
        let at = body.find("zqoldone").unwrap() as u64;
        assert!(
            at > 4096 && at + 4096 < head.offset(),
            "edit is outside both sampled ranges"
        );
        let edited = body.replace("zqoldone", "zqnewone");
        assert_eq!(body.len(), edited.len());
        std::fs::write(&path, edited).unwrap();
        bump_mtime(path.to_str().unwrap());
        assert!(head.prefix.holds(&path), "sampled mark cannot detect this edit");

        let swept = sweep(&dir, vec![r], false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (1, 0));
        assert!(text_search(&dir, "zqoldone", 10).unwrap().is_empty());
        assert_eq!(text_search(&dir, "zqnewone", 10).unwrap().len(), 1);
    }

    /// A mark whose sampled bytes no longer match is never resumed from: an edit near the mark,
    /// the file cut short of it, or a mark another parser version wrote. Each such session is
    /// read whole and leaves what a whole sweep does.
    #[test]
    fn a_stale_mark_falls_back_to_a_whole_pass() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let fleet = resumable_fleet(&sdir, 3);
        let refs: Vec<_> = fleet.iter().map(|(r, _)| r.clone()).collect();
        write_heads(&fleet, 1, 2);
        sweep(&dir, refs.clone(), false).unwrap();
        let marks = cv_core::resume::MarkTable::load();
        let head = |i: usize| marks.get(&refs[i]).unwrap().clone();

        // 0: a byte before its mark changes (a letter inside the line before it), then it grows.
        let (r0, b0) = &fleet[0];
        let mut bytes = b0.clone();
        let at = (0..head(0).offset() as usize - 1)
            .rev()
            .find(|&i| bytes[i].is_ascii_lowercase())
            .unwrap();
        bytes[at] = if bytes[at] == b'q' { b'z' } else { b'q' };
        std::fs::write(&r0.path, &bytes).unwrap();
        // 1: cut short of its mark.
        let (r1, b1) = &fleet[1];
        std::fs::write(&r1.path, &b1[..head(1).offset() as usize - 1]).unwrap();
        // 2: grown, but its mark was written by another version.
        let (r2, b2) = &fleet[2];
        std::fs::write(&r2.path, b2).unwrap();
        let cp = cv_core::resume::state(r2, &head(2)).unwrap();
        let other = cv_core::resume::MarkHead {
            version: format!("{}-older", head(2).version),
            ..head(2)
        };
        cv_core::resume::update(&[cv_core::resume::MarkUpdate {
            session: r2.clone(),
            mark: Some((other, cp)),
        }]);

        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (3, 0));
        let words = some_words(&refs);
        assert_eq!(observe(&dir, &refs, &words), whole_sweep(&refs, &words));
    }

    #[test]
    fn unchanged_sweep_does_not_require_writer_lock() {
        let home = IsolatedHome::new();
        let dir = home.home.join("index");
        let refs = vec![cv_core::SessionRef::new(
            "warm",
            cv_core::Harness::Claude,
            write_claude(&home.home, "warm", "zqwarm"),
        )];
        sweep(&dir, refs.clone(), false).unwrap();
        let before = observe(&dir, &refs, &["zqwarm".into()]);
        let (index, _) = open_or_create(&dir).unwrap();
        let _writer_lock = open_writer(&index, 15_000_000).unwrap();
        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(
            (
                swept.changed,
                swept.removed,
                swept.errors,
                swept.observed.admission.peak_charged_bytes
            ),
            (0, 0, 0, 0)
        );
        assert_eq!(swept.observed.work, SweepWork::default());
        assert_eq!(observe(&dir, &refs, &["zqwarm".into()]), before);
    }

    #[cfg(unix)]
    #[test]
    fn resume_heads_wait_for_writer_and_only_selected_append_is_read() {
        let home = IsolatedHome::new();
        let dir = home.home.join("index");
        let refs: Vec<_> = ["grow", "still", "also-still"]
            .into_iter()
            .map(|id| sref(id, id, write_claude(&home.home, id, "zqseed initial text")))
            .collect();
        sweep(&dir, refs.clone(), false).unwrap();
        append_claude(refs[0].path.to_str().unwrap(), "grow", 3, "zqappended");
        let (index, _) = open_or_create(&dir).unwrap();
        let writer_lock = open_writer(&index, 15_000_000).unwrap();
        let err = sweep(&dir, refs.clone(), false).err().expect("writer is held");
        assert!(format!("{err:?}").contains("LockBusy"), "{err:?}");
        drop(writer_lock);

        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((swept.changed, swept.resumed, swept.errors), (1, 1, 0));
        let words = vec!["zqseed".into(), "zqappended".into()];
        assert_eq!(observe(&dir, &refs, &words), whole_sweep(&refs, &words));
    }

    #[test]
    fn sweep_plan_rechecks_publication_under_writer_lock() {
        let home = IsolatedHome::new();
        let dir = home.home.join("index");
        let refs = vec![cv_core::SessionRef::new(
            "warm",
            cv_core::Harness::Claude,
            write_claude(&home.home, "warm", "zqwarm"),
        )];
        sweep(&dir, refs.clone(), false).unwrap();
        write_claude(&home.home, "warm", "zqchanged warm source");
        let (index, f) = open_or_create(&dir).unwrap();
        let planner = SweepPlanner {
            index: &index,
            f: &f,
            dir: &dir,
            refs: &refs,
            rebuild: false,
            rebuilt: &HashSet::new(),
            prune_missing: true,
            background: false,
        };
        let metadata = std::fs::read(dir.join("meta.json")).unwrap();
        let plan = planner.plan().unwrap();
        assert_eq!(plan.jobs.len(), 1);
        assert!(plan.missing.is_empty());
        // Another writer publishes a session after our optimistic plan but before acquisition.
        {
            let mut concurrent = open_writer(&index, 15_000_000).unwrap();
            let mut doc = TantivyDocument::default();
            doc.add_text(f.id, "vanished");
            doc.add_text(f.kind, KIND_META);
            doc.add_i64(f.mtime, 1);
            doc.add_i64(f.size, 1);
            concurrent.add_document(doc).unwrap();
            concurrent.commit().unwrap();
        }
        let writer = open_writer(&index, 15_000_000).unwrap();
        let replacement = planner.under_writer(plan, &metadata, &writer).unwrap();
        assert_eq!(replacement.jobs.len(), 1);
        assert_eq!(replacement.missing, ["vanished"]);
        drop(writer);
        let swept = sweep(&dir, refs, false).unwrap();
        assert_eq!((swept.changed, swept.removed), (1, 1));
    }

    /// The plan is one plan however many workers judge it: the same jobs in the same order, and
    /// the same of everything else.
    #[test]
    fn a_plan_is_the_same_from_one_worker_and_from_four() {
        let home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let db = sdir.join("state.db");
        let store = rusqlite::Connection::open(&db).unwrap();
        store.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
            CREATE TABLE sessions(id TEXT PRIMARY KEY,source TEXT NOT NULL,model TEXT,started_at REAL NOT NULL,ended_at REAL,message_count INTEGER DEFAULT 0,title TEXT);
            CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT,session_id TEXT NOT NULL,role TEXT NOT NULL,content TEXT,tool_call_id TEXT,tool_calls TEXT,tool_name TEXT,timestamp REAL NOT NULL);
            CREATE INDEX idx_messages_session_id ON messages(session_id, id);
            INSERT INTO sessions(id,source,started_at) VALUES('a','cli',1000),('b','cli',1000),('c','cli',1000);
            INSERT INTO messages(session_id,role,content,timestamp) VALUES('a','user','zqalpha',1001),('b','user','zqbravo',1001),('c','user','zqcharlie',1001);").unwrap();
        let claude = |id: &str| sref(id, id, write_claude(&sdir, id, &format!("zqplan {id}")));
        let mut refs: Vec<_> = ["fresh", "grown", "gone", "parent", "other"].map(claude).into();
        let parent = refs[3].path.to_string_lossy().into_owned();
        let other = refs[4].path.to_string_lossy().into_owned();
        for n in 0..3 {
            write_subagent(&parent, &format!("child{n}"), "zqchild");
        }
        write_subagent(&other, "cousin", "zqcousin");
        refs.extend(["a", "b", "c"].map(|id| cv_core::SessionRef {
            harness: cv_core::Harness::Hermes,
            path: db.clone(),
            ..sref(id, id, "unused".into())
        }));
        sweep(&dir, refs.clone(), false).unwrap();

        refs.remove(2);
        append(&refs[1].path.to_string_lossy(), "zqmore");
        write_subagent(&parent, "child1", "zqchild which has grown");
        write_subagent(&parent, "child9", "zqchild new");
        store
            .execute(
                "INSERT INTO messages(session_id,role,content,timestamp) VALUES('b','user','zqlate',1002)",
                [],
            )
            .unwrap();
        refs.extend(["new", "bad", "worse"].map(claude));
        let faults = refs[refs.len() - 2..]
            .iter()
            .map(|r| {
                let at = sig(cv_core::source::FileId::at(&r.path));
                let why = Unreadable {
                    id: r.id.clone(),
                    harness: "claude".into(),
                    reason: format!("zqfault of {}", r.id),
                };
                (r.session_selector(), Fault { at, why })
            })
            .collect();
        Unread::load(&dir).update(&dir, &HashSet::new(), faults);

        let (index, f) = open_or_create(&dir).unwrap();
        let planned = |workers: &str| {
            home._scope.set(cv_core::THREADS_VAR, workers);
            let plan = SweepPlanner {
                index: &index,
                f: &f,
                dir: &dir,
                refs: &refs,
                rebuild: false,
                rebuilt: &HashSet::new(),
                prune_missing: true,
                background: false,
            }
            .plan()
            .unwrap();
            let jobs: Vec<String> = plan
                .jobs
                .iter()
                .map(|j| {
                    let read = (j.mtime, j.size, j.fts, j.events, j.existing, j.grew);
                    format!("{:?}", (&j.r, read, &j.source, j.dependencies_fresh, &j.prov))
                })
                .collect();
            let mut missing = plan.missing;
            missing.sort();
            let unreadable = format!("{:?}", plan.unreadable.iter().map(|u| &u.reason).collect::<Vec<_>>());
            let absent = format!("{:?}", plan.absent);
            (jobs, plan.unchanged, missing, absent, unreadable, plan.left_alone)
        };
        let one = planned("1");
        assert!(one.0.len() >= 5 && one.1 >= 5, "{one:#?}");
        assert_eq!((one.2.len(), one.5), (1, 2), "{one:#?}");
        assert_eq!(planned("4"), one);
    }

    #[test]
    fn unchanged_sweep_finishes_pending_compaction() {
        let home = IsolatedHome::new();
        let dir = home.home.join("index");
        let refs = vec![cv_core::SessionRef::new(
            "warm",
            cv_core::Harness::Claude,
            write_claude(&home.home, "warm", "zqwarm"),
        )];
        sweep(&dir, refs.clone(), false).unwrap();
        let (index, f) = open_or_create(&dir).unwrap();
        {
            let mut writer = open_writer(&index, 15_000_000).unwrap();
            for _ in 1..TIER_FANOUT {
                let mut doc = TantivyDocument::default();
                doc.add_text(f.id, refs[0].session_selector());
                doc.add_text(f.kind, KIND_BODY);
                doc.add_text(f.body, "zqpending");
                writer.add_document(doc).unwrap();
                writer.commit().unwrap();
            }
        }
        assert!(index.searchable_segment_ids().unwrap().len() >= TIER_FANOUT);
        let before = observe(&dir, &refs, &["zqwarm".into(), "zqpending".into()]);
        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((swept.changed, swept.removed, swept.errors), (0, 0, 0));
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);
        assert_eq!(observe(&dir, &refs, &["zqwarm".into(), "zqpending".into()]), before);
    }

    #[test]
    #[ignore = "manual probe: scratch warm-sweep measurement; CV_FTS_WARM_SESSIONS and CV_FTS_WARM_CPU tune it"]
    fn warm_sweep_transaction_probe() {
        let home = IsolatedHome::new();
        let dir = home.home.join("index");
        let mut refs = Vec::new();
        let sessions: usize = std::env::var("CV_FTS_WARM_SESSIONS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(256);
        let cpu = std::env::var_os("CV_FTS_WARM_CPU").is_some();
        let runs = if cpu { 100 } else { 20 };
        for n in 0..sessions {
            let id = format!("warm{n}");
            let path = write_claude(&home.home, &id, "zqwarm common body");
            refs.push(cv_core::SessionRef::new(id, cv_core::Harness::Claude, path));
        }
        assert_eq!(sweep(&dir, refs.clone(), false).unwrap().changed, refs.len());
        let expected = (!cpu).then(|| observe(&dir, &refs, &["zqwarm".into()]));
        let meta_before = std::fs::read(dir.join("meta.json")).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..runs {
            let result = sweep(&dir, refs.clone(), false).unwrap();
            assert_eq!(
                (
                    result.changed,
                    result.removed,
                    result.errors,
                    result.observed.admission.peak_charged_bytes
                ),
                (0, 0, 0, 0)
            );
        }
        let millis = started.elapsed().as_secs_f64() * 1000.0;
        if let Some(expected) = expected {
            assert_eq!(observe(&dir, &refs, &["zqwarm".into()]), expected);
        }
        println!(
            "warm sweep: {sessions} sessions x{runs}: {millis:.3}ms, meta_changed={}",
            std::fs::read(dir.join("meta.json")).unwrap() != meta_before
        );
        if cpu {
            return;
        }
        let (index, _) = open_or_create(&dir).unwrap();
        let started = std::time::Instant::now();
        for _ in 0..20 {
            let mut writer = open_writer(&index, 50_000_000).unwrap();
            writer.commit().unwrap();
            assert_eq!(compact(&dir, &index, &mut writer).unwrap(), 0);
        }
        println!(
            "writer lifecycle alone x20: {:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        let started = std::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(
                read_indexed_sigs(&index, &fields_of(&index.schema()).unwrap())
                    .unwrap()
                    .0
                    .len(),
                refs.len()
            );
        }
        println!(
            "indexed signature query alone x20: {:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
        let started = std::time::Instant::now();
        for _ in 0..20 {
            assert_eq!(
                text_search_indexed(&dir, "zqwarm", 100).unwrap().len(),
                sessions.min(100)
            );
        }
        println!(
            "ranked query alone x20: {:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    /// One commit per run leaves one small segment per run: the writer itself never merges them
    /// (a background merge outlived by the process is the 11 s / 1 GB `cv index` used to abandon),
    /// so `compact` merges a full tier to one segment, keeps every doc findable, and then has
    /// nothing left to do on an unchanged index.
    #[test]
    fn compact_merges_a_full_tier_once_and_then_rests() {
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        for i in 0..TIER_FANOUT {
            writer
                .add_document(
                    tantivy::doc!(f.id => format!("s{i}"), f.kind => KIND_BODY, f.body => format!("zqtier{i} common")),
                )
                .unwrap();
            writer
                .add_document(
                    tantivy::doc!(f.id => format!("s{i}"), f.kind => KIND_META, f.path => format!("/gone/s{i}")),
                )
                .unwrap();
            writer.commit().unwrap();
        }
        assert_eq!(index.searchable_segment_ids().unwrap().len(), TIER_FANOUT);
        assert_eq!(compact(&dir, &index, &mut writer).unwrap(), 1);
        assert_eq!(index.searchable_segment_ids().unwrap().len(), 1);
        assert_eq!(
            compact(&dir, &index, &mut writer).unwrap(),
            0,
            "an unchanged index merges nothing"
        );
        let hits = text_search(&dir, "common", 50).unwrap();
        assert_eq!(hits.len(), TIER_FANOUT);
    }
    #[derive(Default, Debug)]
    struct MergeBytes {
        inputs: u64,
        outputs: u64,
        merges: usize,
        cold_rewrites: usize,
        final_segments: usize,
    }
    fn segment_bytes(dir: &Path, meta: &tantivy::index::SegmentMeta) -> u64 {
        meta.list_files()
            .iter()
            .filter_map(|path| std::fs::metadata(dir.join(path)).ok())
            .map(|meta| meta.len())
            .sum()
    }
    fn measured_compact(
        dir: &Path,
        index: &Index,
        writer: &mut Writer,
        floor: u64,
        cold: &mut HashSet<tantivy::index::SegmentId>,
    ) -> MergeBytes {
        let mut work = MergeBytes::default();
        let mut pending: Option<(HashSet<tantivy::index::SegmentId>, bool)> = None;
        compact_with_candidates(dir, index, writer, |dir, index| {
            let metas = index.searchable_segment_metas()?;
            if let Some((before, rewrote_cold)) = pending.take() {
                for meta in metas.iter().filter(|meta| !before.contains(&meta.id())) {
                    work.outputs += segment_bytes(dir, meta);
                    if rewrote_cold {
                        cold.insert(meta.id());
                    }
                }
            }
            let pick = compaction_candidates_at_floor(dir, index, floor)?;
            if let Some(ids) = &pick {
                work.merges += 1;
                let rewrote_cold = ids.iter().any(|id| cold.contains(id));
                work.cold_rewrites += usize::from(rewrote_cold);
                work.inputs += metas
                    .iter()
                    .filter(|meta| ids.contains(&meta.id()))
                    .map(|meta| segment_bytes(dir, meta))
                    .sum::<u64>();
                pending = Some((metas.iter().map(|meta| meta.id()).collect(), rewrote_cold));
            }
            Ok(pick)
        })
        .unwrap();
        work
    }
    fn session_ids_and_reads(dir: &Path, term: &str) -> (Vec<String>, usize) {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let (index, f) = open_existing(dir).unwrap();
        let searcher = index.reader().unwrap().searcher();
        let query = QueryParser::for_index(&index, vec![f.body]).parse_query(term).unwrap();
        let reads = Arc::new(AtomicUsize::new(0));
        let mut collector = crate::session_collector::TopSessions::new(f.id, 16);
        collector.stored_reads = Some(reads.clone());
        let mut ids: Vec<_> = searcher
            .search(&query, &collector)
            .unwrap()
            .into_iter()
            .map(|candidate| candidate.id)
            .collect();
        ids.sort();
        (ids, reads.load(Ordering::Relaxed))
    }
    fn append_merge_control() -> (MergeBytes, Vec<String>, usize) {
        use tantivy::{
            query::{BooleanQuery, TermQuery},
            schema::IndexRecordOption,
        };
        let dir = tmpdir();
        let (index, f) = open_or_create(&dir).unwrap();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        let mut cold_doc = TantivyDocument::default();
        cold_doc.add_text(f.id, "cold");
        cold_doc.add_text(f.kind, KIND_BODY);
        let words: String = (0..4096).map(|n| format!("coldword{n:08x} ")).collect();
        cold_doc.add_text(f.body, format!("common {words}"));
        writer.add_document(cold_doc).unwrap();
        writer.commit().unwrap();
        let cold_meta = index.searchable_segment_metas().unwrap().pop().unwrap();
        let cold_bytes = segment_bytes(&dir, &cold_meta);
        let floor = cold_bytes / 2;
        eprintln!("append tier scale: cold={cold_bytes} bytes, floor={floor} bytes");
        let mut cold = HashSet::from([cold_meta.id()]);
        let mut total = MergeBytes::default();
        for n in 0..24 {
            // An immutable body chunk and replaceable meta doc per append. Dead meta docs
            // are exactly half of their segment, preserving DEAD_RATIO's strict boundary.
            writer
                .delete_query(Box::new(BooleanQuery::intersection(vec![
                    Box::new(TermQuery::new(
                        Term::from_field_text(f.id, "hot"),
                        IndexRecordOption::Basic,
                    )),
                    Box::new(TermQuery::new(
                        Term::from_field_text(f.kind, KIND_META),
                        IndexRecordOption::Basic,
                    )),
                ])))
                .unwrap();
            let mut body = TantivyDocument::default();
            body.add_text(f.id, "hot");
            body.add_text(f.kind, KIND_BODY);
            body.add_text(f.body, format!("common appendword{n:08x}"));
            writer.add_document(body).unwrap();
            let mut meta = TantivyDocument::default();
            meta.add_text(f.id, "hot");
            meta.add_text(f.kind, KIND_META);
            writer.add_document(meta).unwrap();
            writer.commit().unwrap();
            let small = index
                .searchable_segment_metas()
                .unwrap()
                .into_iter()
                .find(|meta| !cold.contains(&meta.id()) && meta.num_deleted_docs() == 0)
                .unwrap();
            assert!(segment_bytes(&dir, &small) < floor);
            let term = format!("appendword{n:08x}");
            let before = session_ids_and_reads(&dir, "common");
            let cold_hit = session_ids_and_reads(&dir, "coldword00000000");
            let append_hit = session_ids_and_reads(&dir, &term);
            assert_eq!(cold_hit, (vec!["cold".into()], 1));
            assert_eq!(append_hit, (vec!["hot".into()], 1));
            let work = measured_compact(&dir, &index, &mut writer, floor, &mut cold);
            total.inputs += work.inputs;
            total.outputs += work.outputs;
            total.merges += work.merges;
            total.cold_rewrites += work.cold_rewrites;
            assert_eq!(session_ids_and_reads(&dir, "common"), before);
            assert_eq!(session_ids_and_reads(&dir, "coldword00000000"), cold_hit);
            assert_eq!(session_ids_and_reads(&dir, &term), append_hit);
            assert_eq!(before.0, ["cold", "hot"]);
            // One request per live body is the floor; the stored-document count (the cold
            // body plus a body and meta per append) is the ceiling it must stay beneath.
            assert!(
                before.1 >= n + 2 && before.1 < 2 * (n + 1) + 1,
                "identity requests {} at append {n} must track live bodies ({}), not stored documents ({})",
                before.1,
                n + 2,
                2 * (n + 1) + 1
            );
        }
        total.final_segments = index.searchable_segment_ids().unwrap().len();
        let (ids, reads) = session_ids_and_reads(&dir, "common");
        assert_eq!(measured_compact(&dir, &index, &mut writer, floor, &mut cold).merges, 0);
        (total, ids, reads)
    }
    /// Twenty-four appends compact the small segments among themselves (the merges happen) and
    /// never rewrite the cold segment above the bottom tier; every search answers the same.
    #[test]
    fn append_compaction_keeps_the_cold_segment_above_the_bottom_tier() {
        let (work, ids, reads) = append_merge_control();
        assert_eq!(ids, ["cold", "hot"]);
        assert_eq!(
            reads, 25,
            "one identity request per live body: the cold one and 24 appends"
        );
        assert!(work.merges > 0, "{work:?}");
        assert_eq!(work.cold_rewrites, 0, "{work:?}");
        assert!(work.final_segments < 24, "{work:?}");
        eprintln!("append merge bytes: {work:?}");
    }

    /// Opt-in operation control on a disposable copy of an existing index. The byte-tier
    /// policy is schema-independent: old indexes are useful geometry controls, but this does
    /// not exercise their schema migration or claim parity for a newly rebuilt fleet index.
    #[test]
    #[ignore = "manual probe: set CV_COMPACTION_CONTROL_INDEX to a copy made by tools/profiling/compaction-existing.py"]
    fn existing_index_compaction_work_control() {
        let dir = PathBuf::from(std::env::var_os("CV_COMPACTION_CONTROL_INDEX").unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join("cv-compaction-control-copy")).unwrap(),
            "disposable clone\n"
        );
        let index = Index::open_in_dir(&dir).unwrap();
        let schema = index.schema();
        let id = schema.get_field("id").unwrap();
        let body = schema.get_field("body").unwrap();
        let queries = ["error", "test", "cache"];
        let query_ids = |term: &str| {
            let searcher = index.reader().unwrap().searcher();
            let query = QueryParser::for_index(&index, vec![body]).parse_query(term).unwrap();
            let addresses = searcher.search(&query, &tantivy::collector::DocSetCollector).unwrap();
            let mut ids: Vec<String> = addresses
                .into_iter()
                .map(|address| {
                    searcher
                        .doc::<TantivyDocument>(address)
                        .unwrap()
                        .get_first(id)
                        .and_then(|value| value.as_str())
                        .unwrap()
                        .to_owned()
                })
                .collect();
            ids.sort();
            ids
        };
        let before_queries: Vec<_> = queries.iter().map(|term| query_ids(term)).collect();
        let before = index.searchable_segment_metas().unwrap();
        let original_large: HashSet<_> = before
            .iter()
            .filter(|meta| segment_bytes(&dir, meta) > TIER_FLOOR)
            .map(|meta| meta.id())
            .collect();
        let initial_segments: Vec<_> = before
            .iter()
            .map(|meta| {
                serde_json::json!({
                    "bytes": segment_bytes(&dir, meta),
                    "documents": meta.max_doc(), "deleted_documents": meta.num_deleted_docs()
                })
            })
            .collect();
        let mut writer = open_writer(&index, 15_000_000).unwrap();
        let mut cold = original_large.clone();
        let mut steps = Vec::new();
        for n in 0..16 {
            let mut doc = TantivyDocument::default();
            doc.add_text(id, format!("cv-compaction-control-{n}"));
            doc.add_text(body, format!("zqcvcompactioncontrol{n:08}"));
            writer.add_document(doc).unwrap();
            writer.commit().unwrap();
            let work = measured_compact(&dir, &index, &mut writer, TIER_FLOOR, &mut cold);
            if work.merges > 0 {
                for (term, expected) in queries.iter().zip(&before_queries) {
                    assert_eq!(query_ids(term), *expected, "query multiset changed for {term}");
                }
            }
            for k in 0..=n {
                assert_eq!(
                    query_ids(&format!("zqcvcompactioncontrol{k:08}")),
                    [format!("cv-compaction-control-{k}")]
                );
            }
            steps.push(serde_json::json!({
                "append": n + 1, "merge_input_bytes": work.inputs,
                "merge_output_bytes": work.outputs, "merges": work.merges,
                "original_large_lineage_rewrites": work.cold_rewrites,
                "segments": index.searchable_segment_ids().unwrap().len()
            }));
        }
        assert!(compaction_candidates(&dir, &index).unwrap().is_none());
        let final_ids: HashSet<_> = index.searchable_segment_ids().unwrap().into_iter().collect();
        let report = serde_json::json!({
            "schema_current": schema == build_schema(), "production_tier_floor": TIER_FLOOR,
            "initial_segments": initial_segments, "steps": steps,
            "query_matching_document_counts": queries.into_iter().zip(before_queries.iter().map(Vec::len)).collect::<std::collections::BTreeMap<_, _>>(),
            "query_multisets_unchanged_after_each_merge": true,
            "all_synthetic_append_terms_retained": true,
            "original_large_segments_retained": original_large.is_subset(&final_ids),
            "final_segments": final_ids.len(), "unchanged_pending_compaction": false
        });
        let report_path = std::env::var_os("CV_COMPACTION_CONTROL_REPORT").unwrap();
        std::fs::write(report_path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
    }

    /// The committed Claude corpus indexed through the production path: every session of
    /// `.claude/projects/-home-corpus-project`, the CLAUDE.md copy injected into each, and the
    /// `fork_session` pair (`b3a058ca` copies `e3418e9d`'s turns, then asks its own).
    fn corpus_index() -> (IsolatedHome, PathBuf) {
        let home = IsolatedHome::new();
        let project = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../cv-core/tests/corpus/claude/2.1.296/.claude/projects/-home-corpus-project");
        let refs: Vec<_> = std::fs::read_dir(&project)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
            .map(|p| cv_core::SessionRef::new(p.file_stem().unwrap().to_str().unwrap(), cv_core::Harness::Claude, &p))
            .collect();
        assert_eq!(refs.len(), 18);
        let dir = crate::default_tantivy_dir();
        index_refs(&dir, &refs, false).unwrap();
        (home, dir)
    }

    fn corpus_hits(dir: &Path, query: &str, scope: crate::Scope) -> Vec<String> {
        let filter = crate::SearchFilter {
            scope,
            ..Default::default()
        };
        let mut ids: Vec<_> = text_search_indexed_filtered(dir, query, 100, filter)
            .unwrap()
            .into_iter()
            .map(|h| h.id[..8].to_string())
            .collect();
        ids.sort();
        ids
    }

    /// An instruction file the harness injects into every session is context, not an exchange:
    /// by default it hits only where the exchange itself says it (`dfa91e7c`'s reply quotes it),
    /// and asked for, it is one hit per session that carried it, never per copy.
    #[test]
    fn corpus_injected_instructions_are_context_not_hits() {
        let (_home, dir) = corpus_index();
        let phrase = "\"corpus test repository\"";
        assert_eq!(corpus_hits(&dir, phrase, crate::Scope::Exchange), ["dfa91e7c"]);
        // 18 transcripts hold it; the fork's copy is its source's, so 17 sessions carried it.
        let carried = corpus_hits(&dir, phrase, crate::Scope::Context);
        assert_eq!(carried.len(), 17);
        assert!(!carried.contains(&"b3a058ca".to_string()));
        assert_eq!(corpus_hits(&dir, phrase, crate::Scope::All), carried);
        // A snippet comes from the text its scope matched: the injected environment for a
        // context hit, the reply for an exchange hit.
        let snippet = |scope| {
            let filter = crate::SearchFilter {
                scope,
                ..Default::default()
            };
            let mut hits = text_search_indexed_filtered(&dir, "dfa91e7c OR repository", 100, filter).unwrap();
            hits.retain(|h| h.id.starts_with("dfa91e7c"));
            enrich_text_snippets(&dir, "repository", scope, &mut hits).unwrap();
            hits.remove(0).snippet
        };
        assert!(snippet(crate::Scope::Context).contains("git repository"));
        let reply = snippet(crate::Scope::Exchange);
        assert!(
            reply.contains("corpus test repository") && !reply.contains("git repository"),
            "{reply}"
        );
    }

    /// A `--fork-session` copy carries its source's turns; each is the source's hit alone, and
    /// the fork's own turns are the fork's.
    #[test]
    fn corpus_fork_inherited_turns_hit_their_source_once() {
        let (_home, dir) = corpus_index();
        assert_eq!(
            corpus_hits(&dir, "\"Bonjour, mon ami\"", crate::Scope::Exchange),
            ["e3418e9d"]
        );
        assert_eq!(
            corpus_hits(&dir, "\"Which language did you use first\"", crate::Scope::All),
            ["e3418e9d"]
        );
        assert_eq!(
            corpus_hits(&dir, "\"Say goodbye in three words\"", crate::Scope::Exchange),
            ["b3a058ca"]
        );
    }

    /// A session's grown suffix, searched without `cv index`: read live from its mark (the
    /// unread suffix only), ranked like the index ranks, and the footer says so.
    fn suffix_search(
        dir: &Path,
        query: &str,
        live: LiveRead,
        refs: &[cv_core::SessionRef],
    ) -> (Vec<(String, f32)>, Suffix) {
        let Searched { hits, suffix, .. } =
            search_suffixed(dir, query, 10, crate::SearchFilter::default(), live, refs).unwrap();
        (hits.into_iter().map(|h| (h.id, h.score)).collect(), suffix)
    }

    fn append_claude(path: &str, id: &str, n: usize, text: &str) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        for i in 0..n {
            let line = serde_json::json!({"type":"user","uuid":format!("{id}-late-{i}"),"sessionId":id,
                "message":{"role":"user","content":format!("{text} {i} {}", "filler words ".repeat(12))}});
            writeln!(f, "{line}").unwrap();
        }
    }

    #[test]
    fn grown_session_is_found_live_from_its_mark_without_cv_index() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let msgs: Vec<_> = (0..40)
            .map(|i| ("user", format!("seed alpha {i} {}", "padding text ".repeat(12))))
            .collect();
        let msgs: Vec<_> = msgs.iter().map(|(r, t)| (*r, t.as_str())).collect();
        let p = write_claude_msgs(&sdir, "grow", &msgs);
        let other = write_claude(&sdir, "other", "alpha only here");
        let refs = vec![sref("grow", "one", p.clone()), sref("other", "two", other)];
        sweep(&dir, refs.clone(), false).unwrap();
        let mark = cv_core::resume::MarkTable::load()
            .get(&refs[0])
            .cloned()
            .expect("a mark");

        // Fresh: nothing is read live and the footer is quiet.
        let (_, suffix) = suffix_search(&dir, "alpha", LiveRead::All, &refs);
        assert_eq!((suffix.stale, suffix.read), (0, 0));
        assert_eq!((suffix.read_line(), suffix.unread_line()), (None, None));

        append_claude(&p, "grow", 3, "zanzibar");
        let len = std::fs::metadata(&p).unwrap().len();
        let (hits, suffix) = suffix_search(&dir, "zanzibar", LiveRead::All, &refs);
        assert_eq!(hits.iter().map(|h| h.0.as_str()).collect::<Vec<_>>(), ["grow"]);
        assert_eq!((suffix.stale, suffix.read, suffix.resumed, suffix.cut), (1, 1, 1, 0));
        assert_eq!(
            suffix.bytes,
            len - mark.offset(),
            "a stale session costs its unread suffix"
        );
        let line = suffix.read_line().unwrap();
        assert!(line.contains("1 session(s)") && !line.contains("budget"), "{line}");
        assert_eq!(suffix.unread_line(), None);
        // A --live-bytes read names its budget.
        let (_, suffix) = suffix_search(&dir, "zanzibar", LiveRead::Within(1 << 20, Budget::Flag), &refs);
        let line = suffix.read_line().unwrap();
        assert!(line.contains("of the 1.0 MiB --live-bytes budget"), "{line}");
        // The prefix the index holds still answers for the same session: one hit, not two.
        let (hits, _) = suffix_search(&dir, "alpha", LiveRead::All, &refs);
        assert_eq!(hits.iter().filter(|h| h.0 == "grow").count(), 1, "{hits:?}");

        // --frozen: the index alone, and the footer says how far behind.
        let (hits, suffix) = suffix_search(&dir, "zanzibar", LiveRead::Frozen, &refs);
        assert!(hits.is_empty(), "{hits:?}");
        assert_eq!((suffix.stale, suffix.read), (1, 0));
        let note = suffix.unread_line().unwrap();
        assert!(
            note.contains("--frozen") && note.contains("behind for 1 session"),
            "{note}"
        );
        // Nothing was written: the sweep still finds the session stale and resumes it.
        let swept = sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!((swept.changed, swept.resumed), (1, 1));
        let (_, suffix) = suffix_search(&dir, "zanzibar", LiveRead::All, &refs);
        assert_eq!(suffix.stale, 0);
    }

    #[test]
    fn the_budget_cuts_a_delta_too_large_and_the_footer_names_it() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let small = write_claude(&sdir, "small", "seed");
        let big = write_claude(&sdir, "big", "seed");
        let refs = vec![sref("small", "one", small.clone()), sref("big", "two", big.clone())];
        index_refs(&dir, &refs, false).unwrap();
        append_claude(&small, "small", 1, "quokka");
        append_claude(&big, "big", 60, "quokka");
        let (small_len, big_len) = (
            std::fs::metadata(&small).unwrap().len(),
            std::fs::metadata(&big).unwrap().len(),
        );
        // No marks (index_refs takes none): both are read whole. The budget fits only the small.
        let (hits, suffix) = suffix_search(&dir, "quokka", LiveRead::Within(small_len + 1, Budget::Flag), &refs);
        assert_eq!(hits.iter().map(|h| h.0.as_str()).collect::<Vec<_>>(), ["small"]);
        assert_eq!((suffix.stale, suffix.read, suffix.cut), (2, 1, 1));
        assert_eq!((suffix.bytes, suffix.cut_bytes), (small_len, big_len));
        let note = suffix.unread_line().unwrap();
        assert!(
            note.contains("1 over the --live-bytes budget") && note.contains("cv index"),
            "{note}"
        );
        // The cut session keeps what the index last saw of it.
        let (hits, _) = suffix_search(&dir, "seed", LiveRead::Within(small_len + 1, Budget::Flag), &refs);
        assert_eq!(hits.len(), 2, "{hits:?}");
        // A zero budget reads nothing live but still says what it left out.
        let (hits, suffix) = suffix_search(&dir, "quokka", LiveRead::Within(0, Budget::Flag), &refs);
        assert!(hits.is_empty());
        assert_eq!((suffix.read, suffix.cut), (0, 2));
    }

    /// The budget a search reads within: the caller's, else `$CV_LIVE_BYTES` (`all` for none),
    /// else the config's `[search] live_bytes`, else none; `--frozen` reads nothing whatever is set.
    #[test]
    fn the_live_budget_is_the_flag_then_the_env_then_the_config() {
        let home = IsolatedHome::new();
        let config_home = tmpdir();
        home._scope.set("XDG_CONFIG_HOME", &*config_home);
        home._scope.remove(LIVE_BYTES_VAR);
        home._scope.remove("CV_FROZEN");
        assert_eq!(LiveRead::of(None).unwrap(), LiveRead::Quick);
        assert_eq!(LiveRead::complete(None).unwrap(), LiveRead::All);
        assert_eq!(LiveRead::of(Some(0)).unwrap(), LiveRead::Within(0, Budget::Flag));
        let path = cv_core::config::config_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[search]\nlive_bytes = 52428800\n").unwrap();
        assert_eq!(
            LiveRead::of(None).unwrap(),
            LiveRead::Within(52_428_800, Budget::Config)
        );
        home._scope.set(LIVE_BYTES_VAR, "1024");
        assert_eq!(LiveRead::of(None).unwrap(), LiveRead::Within(1024, Budget::Env));
        assert_eq!(LiveRead::of(Some(7)).unwrap(), LiveRead::Within(7, Budget::Flag));
        // `all` lifts a configured bound; empty is unset.
        home._scope.set(LIVE_BYTES_VAR, "all");
        assert_eq!(LiveRead::of(None).unwrap(), LiveRead::All);
        home._scope.set(LIVE_BYTES_VAR, "");
        assert_eq!(
            LiveRead::of(None).unwrap(),
            LiveRead::Within(52_428_800, Budget::Config)
        );
        home._scope.set(LIVE_BYTES_VAR, "50MB");
        let bad = LiveRead::of(None).unwrap_err();
        assert!(
            bad.is::<BadLiveBytes>() && format!("{bad}").contains("CV_LIVE_BYTES=\"50MB\""),
            "{bad}"
        );
        // The flag still wins over a malformed variable.
        assert_eq!(LiveRead::of(Some(7)).unwrap(), LiveRead::Within(7, Budget::Flag));
        home._scope.set("CV_FROZEN", "1");
        assert_eq!(LiveRead::of(Some(7)).unwrap(), LiveRead::Frozen);
        // The footer names where a budget was set.
        let suffix = Suffix {
            live: LiveRead::Within(1 << 20, Budget::Config),
            stale: 2,
            read: 1,
            bytes: 10,
            cut: 1,
            cut_bytes: 1 << 21,
            ..Default::default()
        };
        assert!(suffix
            .read_line()
            .unwrap()
            .contains("of the 1.0 MiB config search.live_bytes budget"));
        assert!(suffix
            .unread_line()
            .unwrap()
            .contains("1 over the config search.live_bytes budget (2.0 MiB)"));
    }

    /// One scorer: a session read live ranks exactly as it would had `cv index` read it.
    #[test]
    fn live_hits_score_as_the_index_scores_them() {
        let _home = IsolatedHome::new();
        let (full, part, sdir) = (tmpdir(), tmpdir(), tmpdir());
        let refs: Vec<_> = [
            ("a", "lynx lynx otter"),
            ("b", "lynx heron"),
            ("c", "otter otter heron"),
        ]
        .into_iter()
        .map(|(id, body)| sref(id, id, write_claude(&sdir, id, body)))
        .collect();
        index_refs(&full, &refs, false).unwrap();
        index_refs(&part, &refs[..1], false).unwrap();
        for query in ["lynx", "otter", "heron", "lynx OR heron"] {
            let (indexed, _) = suffix_search(&full, query, LiveRead::Frozen, &refs);
            let (merged, suffix) = suffix_search(&part, query, LiveRead::All, &refs);
            assert_eq!(suffix.read, 2);
            assert_eq!(merged, indexed, "{query}");
        }
        // No index at all: every session is unindexed and read live, newest first.
        let none = tmpdir();
        let (hits, suffix) = suffix_search(&none.join("absent"), "heron", LiveRead::All, &refs);
        assert_eq!(hits.len(), 2);
        assert!(suffix.no_index && suffix.read == 3, "{suffix:?}");
        assert!(suffix.read_line().unwrap().starts_with("no index yet"), "{suffix:?}");
    }

    /// Discovery can report the same session twice (overlapping roots, a copy under another
    /// layout). The pass indexes one preferred candidate per id, so the staleness count must judge
    /// that same one — a losing copy's differing file is not drift, and a winning copy's is.
    #[test]
    fn staleness_judges_the_preferred_copy_only() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "s1", "alpha corpus seed");
        let r1 = sref("s1", "one", p); // updated_at = 2s
        index_refs(&dir, std::slice::from_ref(&r1), false).unwrap();
        let stale = |refs: &[cv_core::SessionRef]| Some(suffix_search(&dir, "alpha", LiveRead::Frozen, refs).1.stale);

        // An older duplicate at a different path loses preference → not drift.
        let mut old = sref("s1", "one", write_claude(&sdir, "s1dup", "different, older copy"));
        old.updated_at = chrono::DateTime::from_timestamp(0, 0);
        assert_eq!(stale(&[r1.clone(), old]), Some(0));

        // A newer duplicate wins preference → its file is the session now → drift.
        let mut new = sref("s1", "one", write_claude(&sdir, "s1new", "newer copy content"));
        new.updated_at = chrono::DateTime::from_timestamp(3, 0);
        assert_eq!(stale(&[r1, new]), Some(1));
    }

    /// A search discovers a session under the spelling of its own environment: an agent's
    /// `$CLAUDE_CONFIG_DIR/projects` symlinked to `~/.claude/projects`, or a `$CODEX_HOME` of hard
    /// links. Another spelling of the file the index read is that session: unchanged, it costs no
    /// live read; grown, only its suffix. A copy under another path is another file, read whole.
    #[cfg(unix)]
    #[test]
    fn another_spelling_of_an_indexed_file_reads_only_its_suffix() {
        let _home = IsolatedHome::new();
        let (dir, sdir, links) = (tmpdir(), tmpdir(), tmpdir());
        let msgs: Vec<_> = (0..40)
            .map(|i| ("user", format!("seed alpha {i} {}", "padding text ".repeat(12))))
            .collect();
        let msgs: Vec<_> = msgs.iter().map(|(r, t)| (*r, t.as_str())).collect();
        let p = write_claude_msgs(&sdir, "grow", &msgs);
        // Linked before indexing: a new hard link moves the inode's ctime, which the index's
        // source record holds.
        let symlinked = links.join("config");
        std::os::unix::fs::symlink(&*sdir, &symlinked).unwrap();
        let hard = links.join("hard.jsonl");
        std::fs::hard_link(&p, &hard).unwrap();
        let indexed = sref("grow", "one", p.clone());
        sweep(&dir, vec![indexed.clone()], false).unwrap();
        let mark = cv_core::resume::MarkTable::load()
            .get(&indexed)
            .cloned()
            .expect("a mark");
        let spellings = [
            sref("grow", "one", symlinked.join("grow.jsonl").display().to_string()),
            sref("grow", "one", hard.display().to_string()),
        ];

        for spelled in &spellings {
            let (_, suffix) = suffix_search(&dir, "alpha", LiveRead::All, std::slice::from_ref(spelled));
            assert_eq!(
                (suffix.stale, suffix.read, suffix.bytes),
                (0, 0, 0),
                "an unchanged session is read live under no spelling: {spelled:?}"
            );
        }

        append_claude(&p, "grow", 3, "zanzibar");
        let len = std::fs::metadata(&p).unwrap().len();
        for spelled in &spellings {
            let (hits, suffix) = suffix_search(&dir, "zanzibar", LiveRead::All, std::slice::from_ref(spelled));
            assert_eq!(hits.iter().map(|h| h.0.as_str()).collect::<Vec<_>>(), ["grow"]);
            assert_eq!((suffix.stale, suffix.read, suffix.resumed), (1, 1, 1), "{spelled:?}");
            assert_eq!(
                suffix.bytes,
                len - mark.offset(),
                "a grown session costs its suffix under any spelling: {spelled:?}"
            );
        }

        let copy = links.join("copy.jsonl");
        std::fs::copy(&p, &copy).unwrap();
        let copied = sref("grow", "one", copy.display().to_string());
        let (_, suffix) = suffix_search(&dir, "zanzibar", LiveRead::All, std::slice::from_ref(&copied));
        assert_eq!(
            (suffix.stale, suffix.read, suffix.resumed, suffix.bytes),
            (1, 1, 0, len),
            "a copy is another file and is read whole"
        );
    }

    #[test]
    fn pass_needed_quiet_then_each_kind_of_drift() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "s1", "alpha corpus seed");
        let p2 = write_claude(&sdir, "s2", "beta second session");
        let r1 = sref("s1", "one", p.clone());
        let r2 = sref("s2", "two", p2);

        // No index at all → unmeasurable → the caller runs.
        assert_eq!(pass_needed_over(&dir, std::slice::from_ref(&r1)), None);

        index_refs(&dir, &[r1.clone(), r2.clone()], false).unwrap();
        assert_eq!(
            pass_needed_over(&dir, &[r1.clone(), r2.clone()]),
            Some(false),
            "a measured-quiet window must skip the pass"
        );

        // Removal: an indexed id the corpus no longer reports is reap work.
        assert_eq!(pass_needed_over(&dir, std::slice::from_ref(&r1)), Some(true));

        // Arrival: a live session no pass has stamped is work.
        index_refs(&dir, std::slice::from_ref(&r1), false).unwrap();
        assert_eq!(pass_needed_over(&dir, &[r1.clone(), r2.clone()]), Some(true));

        // Growth: an appended transcript's signature no longer matches its stamp.
        index_refs(&dir, &[r1.clone(), r2.clone()], false).unwrap();
        append_claude(&p, "s1", 1, "gamma appended");
        assert_eq!(pass_needed_over(&dir, &[r1.clone(), r2.clone()]), Some(true));

        // Caught up again → quiet.
        index_refs_incremental(&dir, &[r1.clone(), r2.clone()]).unwrap();
        assert_eq!(pass_needed_over(&dir, &[r1, r2]), Some(false));
    }

    #[test]
    fn pass_needed_sees_a_sub_agent_grow_and_another_appear() {
        let _home = IsolatedHome::new();
        let (dir, sdir) = (tmpdir(), tmpdir());
        let parent = write_claude(&sdir, "parent1", "alpha parent");
        let agent = write_subagent(&parent, "agent1", "alpha child");
        let refs = vec![sref("parent1", "one", parent.clone())];
        index_refs_with_subagents(&dir, &refs, false).unwrap();
        assert_eq!(pass_needed_over(&dir, &refs), Some(false));
        append_claude(agent.to_str().unwrap(), "agent-agent1", 1, "beta child growth");
        assert_eq!(pass_needed_over(&dir, &refs), Some(true));
        sweep(&dir, refs.clone(), false).unwrap();
        assert_eq!(pass_needed_over(&dir, &refs), Some(false));
        write_subagent(&parent, "agent2", "gamma child");
        assert_eq!(pass_needed_over(&dir, &refs), Some(true));
        sweep(&dir, refs, false).unwrap();
        assert_eq!(Coverage::read(&dir).unwrap().sessions, 3, "a sub-agent counts");
    }

    #[test]
    fn pass_needed_checks_the_preferred_copy_only() {
        let _home = IsolatedHome::new();
        let dir = tmpdir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "s1", "alpha corpus seed");
        let r1 = sref("s1", "one", p);
        index_refs(&dir, std::slice::from_ref(&r1), false).unwrap();

        // An older duplicate at a different path loses preference → not drift.
        let p_old = write_claude(&sdir, "s1dup", "different, older copy");
        let mut dup = sref("s1", "one", p_old);
        dup.updated_at = chrono::DateTime::from_timestamp(0, 0);
        assert_eq!(pass_needed_over(&dir, &[r1.clone(), dup]), Some(false));

        // A newer duplicate wins preference → its file is the session now → drift.
        let p_new = write_claude(&sdir, "s1new", "newer copy content");
        let mut dup = sref("s1", "one", p_new);
        dup.updated_at = chrono::DateTime::from_timestamp(3, 0);
        assert_eq!(pass_needed_over(&dir, &[r1, dup]), Some(true));
    }

    #[test]
    fn pass_needed_detects_missing_derived_events_and_compaction() {
        let home = IsolatedHome::new();
        let dir = crate::default_tantivy_dir();
        let sdir = tmpdir();
        let p = write_claude(&sdir, "s1", "alpha derived gate");
        let r1 = sref("s1", "one", p);

        sweep(&dir, vec![r1.clone()], false).unwrap();
        assert_eq!(
            pass_needed_with_catalog(&dir, std::slice::from_ref(&r1), true),
            Some(false)
        );

        // Wiping SQLite `events` baselines while FTS docs stay fresh must re-open `pass_needed`.
        let conn = rusqlite::Connection::open(home.home.join("catalog.db")).unwrap();
        conn.execute("DELETE FROM source_dependencies WHERE consumer='events'", [])
            .unwrap();
        drop(conn);
        assert_eq!(
            pass_needed_with_catalog(&dir, std::slice::from_ref(&r1), true),
            Some(true),
            "wiped SQLite event baselines must trigger pass_needed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sweep_keeps_sessions_under_unmounted_empty_mountpoint_and_reaps_same_dev_rm() {
        let w = cv_testkit::World::in_process("sweep-unmounted-mountpoint", cv_core::env::Env::enter_isolated);
        let dir = crate::default_tantivy_dir();
        let projects = w.home.join(".claude/projects");
        let mnt_same = projects.join("-mnt-same");
        let mnt_vol = projects.join("-mnt-vol");
        std::fs::create_dir_all(&mnt_same).unwrap();
        std::fs::create_dir_all(&mnt_vol).unwrap();
        let p_same = PathBuf::from(write_claude(&mnt_same, "s-same", "samevoltoken"));
        let p_vol = PathBuf::from(write_claude(&mnt_vol, "s-vol", "unmountedvoltoken"));

        let (initial, refs) = sweep_all(&dir, false, false).unwrap();
        assert_eq!(initial.total, 2);
        let r_vol = refs.iter().find(|r| r.id == "s-vol").unwrap().clone();

        // Simulate `s-vol` having been indexed while `-mnt-vol` had another filesystem mounted.
        let real_dev = record_of(&dir, &r_vol).unwrap().primary.expect("primary FileId").dev;
        assert_ne!(real_dev, 0);
        let other_dev = if real_dev == 1 { 2 } else { 1 };
        edit_record(&dir, "s-vol", |record| {
            record["baseline"]["primary"]["dev"] = other_dev.into()
        });

        // Both directories are now empty inside `~/.claude/projects`: `-mnt-same` is a same-dev
        // deletion (reap), whereas `-mnt-vol` has a different st_dev than recorded (keep + warn).
        std::fs::remove_file(&p_same).unwrap();
        std::fs::remove_file(&p_vol).unwrap();

        let (swept, after_refs) = sweep_all(&dir, false, false).unwrap();
        assert!(after_refs.is_empty());
        assert_eq!(swept.removed, 1, "same-device removal must reap");
        assert_eq!(swept.absent.len(), 1, "unmounted mount-point must be retained");
        assert_eq!(swept.absent[0].harness, cv_core::Harness::Claude);
        assert_eq!(swept.absent[0].sessions, 1);
        assert_eq!(swept.absent[0].nearest, mnt_vol.canonicalize().unwrap());

        let reader = PreparedIndex::open(&dir).unwrap();
        let filter = crate::SearchFilter::default();
        assert_eq!(reader.search("samevoltoken", 10, filter, None).unwrap().total, 0);
        assert_eq!(reader.search("unmountedvoltoken", 10, filter, None).unwrap().total, 1);
    }

    /// #tooth Live custody suffix filters packs against caller `refs`, honors `LiveRead::Within`
    /// budget, isolates corrupt pack records into `suffix.failed`, never double-counts `stale`
    /// when a session is both live and archived, and never creates a tempdir index under `Frozen`.
    #[test]
    fn tooth_live_custody_filters_refs_honors_budget_isolates_errors_and_respects_frozen() {
        let w = cv_testkit::World::in_process("live-custody-contracts", cv_core::env::Env::enter_isolated);
        let packs_dir = w.cv_home.join("packs");
        let store = cv_core::state::StateStore::at_dir(&w.cv_home);
        let prod = store.default_producer().to_string();
        let dir = crate::default_tantivy_dir();

        // Pack 3 sessions: `c-wanted` (Claude, deleted live), `x-other` (Codex, deleted live),
        // and `c-both` (Claude, ALSO present live on disk so native+archived overlap).
        let pack_id = "pack-live-custody-1";
        let mut builder = cv_core::packs::PackBuilder::create(&packs_dir, pack_id).unwrap();
        let ir = |harness: cv_core::Harness, id: &str, text: &str| {
            let mut s = cv_core::Session::new(id, harness);
            let mut m = cv_core::Message::new(cv_core::Role::User);
            m.content.push(cv_core::Block::from_text(text.to_owned().into()));
            s.messages.push(m);
            serde_json::to_vec(&s).unwrap()
        };
        let p_wanted = ir(
            cv_core::Harness::Claude,
            "c-wanted",
            &format!("zqwanted {}", "pad ".repeat(200)),
        );
        let p_other = ir(cv_core::Harness::Codex, "x-other", "zqothercodex");
        let p_both = ir(cv_core::Harness::Claude, "c-both", "zqbothliveandpacked");

        let claude_live_dir = w.base.join("claude-live");
        std::fs::create_dir_all(&claude_live_dir).unwrap();
        let live_both_path = PathBuf::from(write_claude(&claude_live_dir, "c-both", "zqbothliveandpacked updated"));
        let live_both_ref = cv_core::SessionRef::new("c-both", cv_core::Harness::Claude, &live_both_path);
        let both_profile = cv_core::SessionKey::local(&live_both_ref).profile;

        let key_wanted = cv_core::SessionKey {
            producer: prod.clone(),
            profile: PathBuf::new(),
            harness: cv_core::Harness::Claude,
            native_id: "c-wanted".into(),
        };
        let key_other = cv_core::SessionKey {
            producer: prod.clone(),
            profile: PathBuf::new(),
            harness: cv_core::Harness::Codex,
            native_id: "x-other".into(),
        };
        let key_both = cv_core::SessionKey {
            producer: prod.clone(),
            profile: both_profile.clone(),
            harness: cv_core::Harness::Claude,
            native_id: "c-both".into(),
        };
        let a_wanted = builder
            .append_record(cv_core::custody::archive_anchor(&key_wanted), &p_wanted)
            .unwrap();
        let a_other = builder
            .append_record(cv_core::custody::archive_anchor(&key_other), &p_other)
            .unwrap();
        let a_both = builder
            .append_record(cv_core::custody::archive_anchor(&key_both), &p_both)
            .unwrap();
        let pfm = builder.seal(cv_core::publish::Claim::New).unwrap();
        let zst_path = cv_core::packs::pack_zst_path(&packs_dir, pack_id).unwrap();
        let zst_bytes = std::fs::read(&zst_path).unwrap();
        let now = chrono::Utc::now();

        let mut entries = Vec::new();
        let mut pos_min = i64::MAX;
        let mut pos_max = 0i64;
        for (k, addr, payload) in [
            (&key_wanted, a_wanted, &p_wanted),
            (&key_other, a_other, &p_other),
            (&key_both, a_both, &p_both),
        ] {
            let rec = store
                .append(
                    &format!("archive:{pack_id}:{}", k.selector()),
                    &cv_core::blake3_hex(payload),
                    &serde_json::json!({"kind": "session_archive", "session_id": k.native_id}),
                )
                .unwrap();
            pos_min = pos_min.min(rec.local_commit_pos);
            pos_max = pos_max.max(rec.local_commit_pos);
            entries.push(cv_core::custody::ArchivedSessionEntry {
                producer_id: prod.clone(),
                profile: k.profile.clone(),
                harness: k.harness.as_str().into(),
                id: k.native_id.clone(),
                title: None,
                cwd: None,
                created_at: None,
                updated_at: Some(now),
                message_count: 1,
                archived_at: now,
                content_blake3: addr.digest_hex(),
                source_len: None,
                source_mtime_ns: None,
                baseline: None,
                addr,
                custody: cv_core::custody::CustodyKind::PortableProjection,
            });
        }
        store
            .publish_pack_range(&cv_core::state::PackManifest {
                pack_id: pack_id.into(),
                min_commit_pos: pos_min,
                max_commit_pos: pos_max,
                record_count: 3,
                byte_len: zst_bytes.len() as u64,
                digest: format!("blake3:{}", cv_core::blake3_hex(&zst_bytes)),
                pack_path: format!("packs/{pack_id}.pack.zst"),
                index_meta: serde_json::json!({
                    "physical_pack_id": pack_id,
                    "pack_version": pfm.version,
                    "frame_count": pfm.frame_count,
                    "total_decoded_len": pfm.total_decoded_len,
                    "sessions": entries,
                }),
                published_at: now.timestamp_millis(),
            })
            .unwrap();

        let ref_wanted = cv_core::SessionRef::new(key_wanted.selector(), cv_core::Harness::Claude, &zst_path);

        // 1. Caller passes only `[ref_wanted]`: `x-other` and `c-both` MUST NOT be indexed!
        let (sets, sfx_filtered) = text_search_keys_suffixed(
            &dir,
            &["zqwanted", "zqothercodex"],
            crate::Scope::Exchange,
            LiveRead::All,
            std::slice::from_ref(&ref_wanted),
        )
        .unwrap();
        assert_eq!(sfx_filtered.read, 1, "{sfx_filtered:?}");
        assert!(sets[0].as_ref().unwrap().contains(&key_wanted.selector()));
        assert!(
            sets[1].as_ref().unwrap().is_empty(),
            "unrelated custody pack outside `refs` must not be read or matched"
        );

        // 2. `LiveRead::Within(10)` cuts `ref_wanted` (`p_wanted.len() > 10`) instead of reading it!
        let (cut_sets, sfx_cut) = text_search_keys_suffixed(
            &dir,
            &["zqwanted"],
            crate::Scope::Exchange,
            LiveRead::Within(10, Budget::Flag),
            std::slice::from_ref(&ref_wanted),
        )
        .unwrap();
        assert_eq!((sfx_cut.stale, sfx_cut.read, sfx_cut.cut), (1, 0, 1));
        assert!(cut_sets[0].as_ref().unwrap().is_empty());

        // 3. `LiveRead::Frozen` with `indexed.is_none()` NEVER creates `Index::create_from_tempdir`
        //    (verified under an unwritable `0o500` `TMPDIR`), and with `indexed.is_some()` never
        //    double-counts `live_both_ref` (which is both live and archived) in `suffix.stale`!
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let conn = rusqlite::Connection::open(w.cv_home.join("state.db")).unwrap();
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
            drop(conn);
            let _ = std::fs::remove_file(w.cv_home.join("state.db-wal"));
            let _ = std::fs::remove_file(w.cv_home.join("state.db-shm"));
            let locked_tmp = w.base.join("locked-frozen-tmp");
            std::fs::create_dir_all(&locked_tmp).unwrap();
            std::fs::set_permissions(&locked_tmp, std::fs::Permissions::from_mode(0o500)).unwrap();
            let prev_tmp = cv_core::env::var_os("TMPDIR");
            w.scope.set("TMPDIR", &locked_tmp);
            let res = text_search_keys_suffixed(
                &dir,
                &["zqwanted"],
                crate::Scope::Exchange,
                LiveRead::Frozen,
                &[ref_wanted.clone(), live_both_ref.clone()],
            );
            w.scope.set("TMPDIR", prev_tmp.as_deref().unwrap_or_default());
            std::fs::set_permissions(&locked_tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
            let (frozen_sets, sfx_frozen) = res.unwrap();
            assert!(
                frozen_sets[0].as_ref().unwrap().contains(&key_wanted.selector()),
                "cold frozen read over custody uses in-RAM index without touching TMPDIR"
            );
            assert_eq!(
                (sfx_frozen.stale, sfx_frozen.read, sfx_frozen.unread()),
                (2, 1, 1),
                "c-wanted (pack, read in RAM) + c-both (live+pack, unread once) = 2 stale, never 3: {sfx_frozen:?}"
            );
        }

        // Build an index on `dir` with an unrelated live session, then check `Frozen` stale count:
        let indexed_path = PathBuf::from(write_claude(&claude_live_dir, "c-indexed", "zqindexed"));
        let indexed_ref = cv_core::SessionRef::new("c-indexed", cv_core::Harness::Claude, &indexed_path);
        index_refs(&dir, std::slice::from_ref(&indexed_ref), false).unwrap();
        let ans_frozen = search_suffixed(
            &dir,
            "zqbothliveandpacked",
            10,
            crate::SearchFilter::default(),
            LiveRead::Frozen,
            std::slice::from_ref(&live_both_ref),
        )
        .unwrap();
        assert_eq!(
            ans_frozen.suffix.stale, 1,
            "native+archived session must count as 1 stale under Frozen, not 2: {:?}",
            ans_frozen.suffix
        );

        // 4. Corrupting `zst_path` isolates the custody failure into `suffix.failed` while live
        //    `live_both_ref` still answers!
        std::fs::write(&zst_path, b"corrupt-pack-bytes").unwrap();
        let ans_degraded = search_suffixed(
            &dir,
            "zqbothliveandpacked",
            10,
            crate::SearchFilter::default(),
            LiveRead::All,
            &[ref_wanted, live_both_ref],
        )
        .unwrap();
        assert_eq!(ans_degraded.suffix.failed, 1, "{:?}", ans_degraded.suffix);
        assert_eq!(ans_degraded.suffix.read, 1, "{:?}", ans_degraded.suffix);
        assert_eq!(ans_degraded.total, 1);
    }

    #[test]
    fn worker_and_tantivy_threads_honor_default_cap_and_cv_threads_override() {
        let home = IsolatedHome::new();
        home._scope.remove(cv_core::THREADS_VAR);
        let default_n = cv_core::default_worker_threads();
        assert!((1..=8).contains(&default_n), "default worker cap <= 8: {default_n}");
        assert_eq!(available_workers(), default_n);

        let index = Index::create_in_ram(build_schema());
        let w_default = open_writer(&index, 60_000_000).unwrap();
        assert_eq!(w_default.num_threads(), default_n.clamp(1, 4));
        drop(w_default);

        // `--threads 1` / `CV_THREADS=1` bounds sweep workers AND Tantivy writer threads to 1.
        cv_core::with_worker_threads(1, || {
            assert_eq!(available_workers(), 1);
            let w1 = open_writer(&index, 60_000_000).unwrap();
            assert_eq!(w1.num_threads(), 1);
        });

        // `CV_THREADS=2` bounds sweep workers AND Tantivy writer threads to 2.
        home._scope.set(cv_core::THREADS_VAR, "2");
        assert_eq!(cv_core::resolve_worker_threads(None).unwrap(), 2);
        assert_eq!(available_workers(), 2);
        let w2 = open_writer(&index, 60_000_000).unwrap();
        assert_eq!(w2.num_threads(), 2);
        drop(w2);

        // Explicit `--threads` overrides even a malformed `$CV_THREADS`, while bare resolution rejects 0/bad.
        home._scope.set(cv_core::THREADS_VAR, "not-a-number");
        assert!(cv_core::resolve_worker_threads(None)
            .unwrap_err()
            .is::<cv_core::BadThreads>());
        assert_eq!(cv_core::resolve_worker_threads(Some(3)).unwrap(), 3);
        assert!(cv_core::resolve_worker_threads(Some(0))
            .unwrap_err()
            .is::<cv_core::BadThreads>());
    }

    #[test]
    fn index_changed_heads_compacts_incremental_hub_segments_and_deletes_cleanly() {
        use cv_core::packs::{pack_idx_path, pack_zst_path, PackBuilder};
        use cv_core::publish::Claim;
        use cv_core::state::hub::{HubStore, IngestBatchRequest, IngestEventRecord};
        use cv_core::state::EventId;

        let w = cv_testkit::World::new("hub-incremental-fts-compact");
        let hub = HubStore::at_home(&w.cv_home);
        hub.enroll_producer("remote-a", "box-a", &serde_json::json!({}))
            .unwrap();
        let stage = w.base.join("stage");
        std::fs::create_dir_all(&stage).unwrap();

        // #tooth `open_writer` uses `NoMergePolicy`; without `compact` in `index_changed_heads`,
        // `TIER_FANOUT + 1` incremental hub batches would leave `>= TIER_FANOUT` unmerged 1-doc
        // segments in tier 0.
        let batches = TIER_FANOUT + 1;
        for seq in 1..=batches {
            let sid = format!("sess-{seq}");
            let pack_id = format!("pack-{seq}");
            let raw = serde_json::json!({
                "type": "user",
                "sessionId": sid,
                "cwd": "/repo",
                "message": {
                    "role": "user",
                    "content": format!("incrementalneedle token_{seq}"),
                }
            })
            .to_string()
                + "\n";
            let mut pb = PackBuilder::create(&stage, &pack_id).unwrap();
            let addr = pb
                .append_record(format!("remote-a:claude:{sid}"), raw.as_bytes())
                .unwrap();
            pb.seal(Claim::New).unwrap();
            let idx = std::fs::read(pack_idx_path(&stage, &pack_id).unwrap()).unwrap();
            let zst = std::fs::read(pack_zst_path(&stage, &pack_id).unwrap()).unwrap();
            hub.upload_pack_bytes(&pack_id, Some("remote-a"), None, &idx, &zst)
                .unwrap();

            let env = serde_json::json!({
                "kind": "session_upsert",
                "session_id": sid,
                "harness": "claude",
                "revision": format!("rev-{seq}"),
                "cwd": "/repo",
                "message_count": 1,
                "custody": cv_core::custody::CustodyKind::NativeExtents {
                    extents: vec![addr],
                    total_bytes: raw.len() as u64,
                    prefix_blake3: cv_core::blake3_hex(raw.as_bytes()),
                    file_name: format!("{sid}.jsonl"),
                    layout: Vec::new(),
                }
            });
            let ev = IngestEventRecord::new(
                EventId::new("remote-a", "ep-1", seq as u64),
                format!("op-{seq}"),
                env,
                None,
            )
            .unwrap();
            hub.ingest_batch(&IngestBatchRequest { events: vec![ev] }).unwrap();
            let indexed_gen = index_changed_heads(&hub).unwrap();
            assert_eq!(indexed_gen, seq as u64);
        }

        let dir = crate::default_tantivy_dir();
        let (index, _) = open_or_create(&dir).unwrap();
        let seg_count = index.searchable_segment_ids().unwrap().len();
        assert!(
            seg_count < TIER_FANOUT,
            "incremental hub indexing must compact tier-0 segments (< {TIER_FANOUT}), got {seg_count}"
        );

        // Delete `sess-1` + upsert `sess-2` in a single generation delta, then advance a
        // control-only generation and verify watermark carry-forward.
        let del_seq = (batches + 1) as u64;
        let del_ev = IngestEventRecord::new(
            EventId::new("remote-a", "ep-1", del_seq),
            "op-del-1",
            serde_json::json!({
                "kind": "session_delete",
                "session_id": "sess-1",
                "harness": "claude",
            }),
            None,
        )
        .unwrap();
        hub.ingest_batch(&IngestBatchRequest { events: vec![del_ev] }).unwrap();
        assert_eq!(index_changed_heads(&hub).unwrap(), del_seq);

        let prepared = PreparedIndex::open(&dir).unwrap();
        let removed_hits = prepared
            .search("token_1", 10, crate::SearchFilter::default(), None)
            .unwrap();
        assert_eq!(removed_hits.total, 0, "deleted hub selector must leave FTS");
        let kept_hits = prepared
            .search("incrementalneedle", 20, crate::SearchFilter::default(), None)
            .unwrap();
        assert_eq!(kept_hits.total, batches - 1);

        // Control-only generation (no head changes) preserves `indexed_generation == del_seq`
        // until `index_changed_heads` advances it cleanly without opening a Tantivy writer.
        let ctrl_seq = del_seq + 1;
        let ctrl_ev = IngestEventRecord::new(
            EventId::new("remote-a", "ep-1", ctrl_seq),
            "op-ctrl",
            serde_json::json!({ "kind": "heartbeat" }),
            None,
        )
        .unwrap();
        hub.ingest_batch(&IngestBatchRequest { events: vec![ctrl_ev] }).unwrap();
        assert_eq!(
            hub.resolve_generation(None).unwrap().unwrap().indexed_generation,
            del_seq
        );
        assert_eq!(index_changed_heads(&hub).unwrap(), ctrl_seq);
        assert_eq!(
            hub.resolve_generation(None).unwrap().unwrap().indexed_generation,
            ctrl_seq
        );
    }
}

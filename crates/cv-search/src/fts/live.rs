//! The unindexed suffix: what a full-text search reads live beside the index.
//!
//! The index is a cache and the transcripts are the truth. A search therefore answers from the
//! index plus a live read of the sessions the index has not seen, as far as [`LiveRead`] lets it: the
//! same freshness judgment `cv index` plans with ([`Freshness`]) names them, and each is read
//! through the same chunking the index writes ([`index_session`]) into a private in-memory
//! index on disk, from the session's resume mark when it grew (its unread suffix) and whole otherwise:
//! `cv index` takes marks at chunk boundaries (every 4 MiB of indexed text, or 32 MiB of source)
//! and where each read ended, so only what was appended since is read. A session is judged under
//! the path the index read it by when the search's discovery spells the same file another way
//! ([`as_indexed`]): which spelling a process discovers depends on its environment, not the file.
//! The private index lives in a temporary directory removed with it, so its heap is the writer's
//! arena whatever the read covers. Nothing else is written: no index, catalog, mark or count;
//! `--frozen` reads nothing live.
//!
//! **Ranking.** One scorer: both indexes are ranked by tantivy's BM25 with corpus statistics
//! summed over the two ([`Union`]), so a live chunk and an indexed chunk with the same text and
//! the same statistics score alike. The indexed docs a live read replaces (every doc of a session
//! read whole; the meta doc and the chunks from the resume point of a session read from its mark)
//! are excluded from the indexed query but, like tantivy's own deleted docs until a merge, still
//! counted in its statistics. A session's score is its best chunk on either side, so merging the
//! two top-`limit` lists is exact.
//!
//! **Budget.** By default a search looks for [`QUICK_TIME`] and else answers from the index alone
//! ([`LiveRead::Quick`]); the refresh ([`crate::refresh`]) is what keeps a large store fresh. A budget
//! reads without a time limit ([`LiveRead::Within`]): `--live-bytes` (`live_bytes=`), else
//! `$CV_LIVE_BYTES` (`all` for
//! none), else `[search] live_bytes` in the config, and the footer names which. It is charged in
//! source bytes: a file-backed session costs what lies
//! past its mark (its length when read whole), known before reading, and is skipped when it does
//! not fit what remains. A session in a shared store (a SQLite database holding many sessions)
//! has no per-session byte length, so it is charged the text it indexes as it goes and is
//! abandoned at the budget. Sessions are taken newest first. A session not read keeps whatever
//! the index last saw of it, and the footer says how many and how large.
use super::*;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// How much of what the index has not seen a search reads live.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum LiveRead {
    /// What can be found and read in [`QUICK_TIME`], the default. A small store is always answered
    /// whole. In a large one only looking for what changed takes longer than that: then the index
    /// answers as it stands and the footer says how far it covers ([`Coverage`]).
    #[default]
    Quick,
    /// Every stale session: the complete answer.
    All,
    /// At most this many bytes of source, newest sessions first; the footer names the budget,
    /// where it was set, and what it left out.
    Within(u64, Budget),
    /// Nothing (`--frozen`): the index alone answers.
    Frozen,
}

/// How long a search looks beside the index before the index alone answers, and the most it reads.
pub(super) const QUICK_TIME: std::time::Duration = std::time::Duration::from_millis(800);
const QUICK_BYTES: u64 = 32 << 20;

/// Above this many sessions no search tries: it would only take the time and the processor.
const QUICK_SESSIONS: usize = 4000;

/// Where a live-read budget was set, as the footer names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Budget {
    /// `--live-bytes` (CLI) or `live_bytes=` (HTTP).
    Flag,
    /// `$CV_LIVE_BYTES`.
    Env,
    /// `[search] live_bytes` in the config file.
    Config,
    /// Nobody: [`LiveRead::Quick`].
    Quick,
}

impl Budget {
    fn name(self) -> &'static str {
        match self {
            Self::Flag => "--live-bytes",
            Self::Env => "CV_LIVE_BYTES",
            Self::Config => "config search.live_bytes",
            Self::Quick => "quick-read",
        }
    }
}

/// The variable that sets the live-read budget when the caller names none: bytes, or `all`.
pub const LIVE_BYTES_VAR: &str = "CV_LIVE_BYTES";

/// `$CV_LIVE_BYTES` is set to neither a byte count nor `all`: the caller's mistake, not the index's.
#[derive(Debug)]
pub struct BadLiveBytes(String);

impl std::fmt::Display for BadLiveBytes {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "{LIVE_BYTES_VAR}={:?}: expected a byte count or `all`", self.0)
    }
}

impl std::error::Error for BadLiveBytes {}

impl LiveRead {
    /// The read a search makes: none under `--frozen`; else within `live_bytes` when given; else
    /// as `$CV_LIVE_BYTES` says (bytes, or `all`); else within `[search] live_bytes` from the
    /// config; else [`Self::Quick`]. A `$CV_LIVE_BYTES` that is neither is a [`BadLiveBytes`] error.
    pub fn of(live_bytes: Option<u64>) -> Result<Self> {
        if cv_core::env::frozen() {
            return Ok(Self::Frozen);
        }
        if let Some(n) = live_bytes {
            return Ok(Self::Within(n, Budget::Flag));
        }
        let var = cv_core::env::var_os(LIVE_BYTES_VAR).filter(|v| !v.is_empty());
        if let Some(raw) = var {
            let raw = raw.to_string_lossy();
            return match raw.trim() {
                "all" => Ok(Self::All),
                n => n
                    .parse()
                    .map(|n| Self::Within(n, Budget::Env))
                    .map_err(|_| BadLiveBytes(raw.to_string()).into()),
            };
        }
        Ok(cv_core::config::load()
            .search
            .live_bytes
            .map_or(Self::Quick, |n| Self::Within(n, Budget::Config)))
    }

    /// The same for an answer that must not leave a session out (`NOT text:x` is every session an
    /// incomplete one missed): all of it unless a budget was set.
    pub fn complete(live_bytes: Option<u64>) -> Result<Self> {
        Ok(match Self::of(live_bytes)? {
            Self::Quick => Self::All,
            set => set,
        })
    }

    /// Whether the search reads any source beside the index.
    pub fn reads(self) -> bool {
        !matches!(self, Self::Quick | Self::Frozen | Self::Within(0, _))
    }
}

/// What a `--frozen` search checks of how far the index covers the sessions on disk.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum FrozenCoverage {
    /// Every session the catalog recorded is judged against its source, and the footer counts the
    /// ones the index trails: a stat or more per session and the catalog's rows, whatever the
    /// query. The default.
    #[default]
    Sessions,
    /// The index alone: no session is listed or judged, and the footer states how old the index
    /// is (its last commit). For a host whose frozen readers (a hook's `cv pack`, an agent's
    /// `cv search`) run often and `cv index` runs on a timer.
    Index,
}

/// The variable that sets [`FrozenCoverage`]: `sessions` or `index`.
pub const FROZEN_COVERAGE_VAR: &str = "CV_FROZEN_COVERAGE";

impl FrozenCoverage {
    /// `$CV_FROZEN_COVERAGE`, else `[search] frozen_coverage` in the config, else
    /// [`Self::Sessions`]. A value that is neither `sessions` nor `index` is an error naming
    /// where it was set.
    pub fn resolve() -> Result<Self> {
        let (raw, from) = match cv_core::env::var_os(FROZEN_COVERAGE_VAR).filter(|v| !v.is_empty()) {
            Some(raw) => (raw.to_string_lossy().into_owned(), FROZEN_COVERAGE_VAR),
            None => match cv_core::config::load().search.frozen_coverage {
                Some(raw) => (raw, "config search.frozen_coverage"),
                None => return Ok(Self::Sessions),
            },
        };
        match raw.trim() {
            "sessions" => Ok(Self::Sessions),
            "index" => Ok(Self::Index),
            _ => anyhow::bail!("{from}={raw:?}: expected `sessions` or `index`"),
        }
    }
}

/// The footer of a frozen search under [`FrozenCoverage::Index`]: nothing read or judged, and what
/// the last pass recorded of the index's coverage.
pub(super) fn unjudged(dir: &Path, live: LiveRead) -> Suffix {
    Suffix {
        live,
        coverage: Coverage::read(dir),
        unjudged: true,
        ..Default::default()
    }
}

/// What the live read beside the index covered: the facts the search footer states.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Suffix {
    /// What the search was allowed to read live.
    pub live: LiveRead,
    /// No index exists yet: every session was unindexed.
    pub no_index: bool,
    /// Sessions whose indexed docs are not current (changed since `cv index`, or never indexed).
    pub stale: usize,
    /// Of those, read live (from the mark when it held), and the source bytes that cost.
    pub read: usize,
    pub bytes: u64,
    /// Of those, read from their resume mark rather than whole.
    pub resumed: usize,
    /// Not read for the budget, and the bytes they would have cost (metered stores: what they
    /// had indexed when abandoned).
    pub cut: usize,
    pub cut_bytes: u64,
    /// Could not be read (unreadable, changed under the read).
    pub failed: usize,
    /// The gap between the index's newest stamp and the newest session file, ns.
    pub behind_ns: i64,
    /// How far the index covers its sources, when it alone answers ([`LiveRead::Quick`], and
    /// [`LiveRead::Frozen`] under [`FrozenCoverage::Index`], where no session was judged, so
    /// `stale` is 0 and says nothing).
    pub coverage: Option<Coverage>,
    /// Under [`FrozenCoverage::Index`]: no session was listed or judged.
    pub unjudged: bool,
}

impl Suffix {
    /// Stale sessions this search did not read live: the index answered for them as it last saw
    /// them (or, unindexed, not at all).
    pub fn unread(&self) -> usize {
        self.stale - self.read
    }

    /// The footer line for what was read live; `None` when nothing was.
    pub fn read_line(&self) -> Option<String> {
        (self.read > 0).then(|| {
            let what = if self.no_index { "no index yet; read" } else { "read" };
            let resumed = if self.resumed > 0 {
                format!(", {} from where the index stopped", self.resumed)
            } else {
                String::new()
            };
            let of = match self.live {
                LiveRead::Within(_, Budget::Quick) => String::new(),
                LiveRead::Within(budget, from) => format!(" of the {} {} budget", bytes(budget), from.name()),
                LiveRead::All | LiveRead::Quick | LiveRead::Frozen => String::new(),
            };
            format!(
                "{what} {} session(s) the index has not seen live ({}{of}{resumed})",
                self.read,
                bytes(self.bytes),
            )
        })
    }

    /// The footer line for what was left unread; `None` when every stale session was read.
    pub fn unread_line(&self) -> Option<String> {
        if self.unjudged {
            let covers = self
                .coverage
                .as_ref()
                .map_or_else(|| "no pass has recorded how far it covers".to_owned(), Coverage::line);
            return Some(format!(
                "--frozen: the index alone answered and no session was checked against its source \
                 (`search.frozen_coverage` index): {covers}"
            ));
        }
        if self.live == LiveRead::Quick {
            // The index alone answered.
            return Some(match &self.coverage {
                Some(coverage) if !self.no_index => coverage.line(),
                Some(Coverage { stopped: Some(why), .. }) => {
                    format!("there is no index yet, so nothing was searched; building one stopped: {why}")
                }
                _ => "there is no index yet, so nothing was searched; one is built in the background, \
                      or `--scan` reads every transcript now"
                    .to_owned(),
            });
        }
        let unread = self.unread();
        if unread == 0 {
            return None;
        }
        if self.live == LiveRead::Frozen {
            return Some(format!(
                "--frozen: the index alone answered; it is ~{} behind for {unread} session(s) — run `cv index`",
                fmt_age_ns(self.behind_ns)
            ));
        }
        let mut why = Vec::new();
        if self.cut > 0 {
            let from = match self.live {
                LiveRead::Within(_, from) => from.name(),
                LiveRead::All | LiveRead::Quick | LiveRead::Frozen => "live-read",
            };
            why.push(format!(
                "{} over the {from} budget ({})",
                self.cut,
                bytes(self.cut_bytes)
            ));
        }
        if self.failed > 0 {
            why.push(format!("{} unreadable", self.failed));
        }
        Some(if self.no_index {
            format!(
                "{unread} session(s) are not indexed and were not searched: {} — run `cv index`",
                why.join(", ")
            )
        } else {
            format!(
                "the index is ~{} behind for {unread} session(s) not read live: {} — run `cv index`",
                fmt_age_ns(self.behind_ns),
                why.join(", ")
            )
        })
    }
}

/// `12.3 MiB` / `4.0 KiB` / `512 B`: the sizes the footer names.
fn bytes(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KiB", n as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MiB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GiB", n as f64 / 1_073_741_824.0),
    }
}

/// How a session's live read is charged.
#[derive(Clone, Copy)]
enum Cost {
    /// Source bytes known before reading: the primary past the mark, or whole.
    Known(u64),
    /// A shared store: charged the text indexed, as it is indexed.
    Metered,
}

/// One stale session to read live.
struct Pending {
    job: Job,
    from: Option<cv_core::stream::Checkpoint>,
    cost: Cost,
}

/// What reading one pending session came to.
enum Outcome {
    Read { bytes: u64, resumed: Option<usize> },
    Cut { bytes: u64 },
    Failed,
}

/// The budget ran out under a metered read.
#[derive(Debug)]
struct OverBudget;
impl std::fmt::Display for OverBudget {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str("over the live-read budget")
    }
}
impl std::error::Error for OverBudget {}

/// What the index does not describe as it is now, read into a private in-memory index.
pub(super) struct Live {
    /// Owns the temporary directory the searcher reads; dropped with it.
    _index: Index,
    pub(super) f: Fields,
    pub(super) searcher: tantivy::Searcher,
    /// Sessions the live index describes (its meta doc is current), with the first message it
    /// holds: the indexed docs it replaces are that session's meta doc and chunks from there on.
    pub(super) shadows: HashMap<String, usize>,
}

/// The indexed side a live read is planned against.
pub(super) struct Indexed<'a> {
    pub(super) searcher: &'a tantivy::Searcher,
    pub(super) f: &'a Fields,
}

/// [`LiveRead::Quick`]: [`read`] on a thread of its own, which is left behind when it takes too
/// long (it writes nothing outside the process but the catalog, by transactions). `None`: the index
/// alone answers.
pub(super) fn quick<R: AsRef<[cv_core::SessionRef]>>(
    indexed: Option<(tantivy::Searcher, Fields)>,
    coverage: Option<&Coverage>,
    discover: impl FnOnce() -> Result<R> + Send + 'static,
) -> Result<Option<(Option<Live>, Suffix, usize)>> {
    if coverage.is_some_and(|c| c.sessions > QUICK_SESSIONS) {
        return Ok(None);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(cv_core::env::carry(move || {
        let _sources = cv_core::source::read_scope();
        let found = discover().and_then(|refs| {
            let indexed = indexed.as_ref().map(|(searcher, f)| Indexed { searcher, f });
            let (live, suffix) = read(indexed, refs.as_ref(), LiveRead::Within(QUICK_BYTES, Budget::Quick))?;
            Ok((live, suffix, refs.as_ref().len()))
        });
        let _ = tx.send(found);
    }));
    match rx.recv_timeout(QUICK_TIME) {
        Ok(found) => found.map(Some),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("reading beside the index panicked"),
    }
}

/// Plan the stale sessions of `refs` against the index (absent: every session is unindexed),
/// and, unless frozen, read them live. `refs` are top-level sessions; their
/// sub-agents are found from them ([`forest`]).
pub(super) fn read(
    indexed: Option<Indexed<'_>>,
    refs: &[cv_core::SessionRef],
    live: LiveRead,
) -> Result<(Option<Live>, Suffix)> {
    let mut suffix = Suffix {
        live,
        no_index: indexed.is_none(),
        ..Default::default()
    };
    let wanted_keys: HashSet<_> = refs.iter().map(|r| r.session_selector()).collect();
    let native: Vec<_> = refs
        .iter()
        .filter(|r| !cv_core::custody::is_pack_ref(r))
        .cloned()
        .collect();
    let native_keys: HashSet<_> = native
        .iter()
        .filter(|r| r.path.exists())
        .map(|r| r.session_selector())
        .collect();
    let mut archived = Vec::new();
    if wanted_keys.iter().any(|k| !native_keys.contains(k)) {
        for backing in cv_core::custody::inventory()? {
            let key = &backing.reference.id;
            if !wanted_keys.contains(key) || native_keys.contains(key) {
                continue;
            }
            let in_index = indexed
                .as_ref()
                .map(|i| meta_addr(i.searcher, i.f, key))
                .transpose()?
                .flatten()
                .is_some();
            if in_index {
                continue;
            }
            suffix.stale += 1;
            if live == LiveRead::Frozen && indexed.is_some() {
                suffix.cut += 1;
                continue;
            }
            archived.push(backing);
        }
    }
    let has_index = indexed.is_some();
    let mut pending = plan(indexed, &native, &mut suffix)?;
    let mut cut_paths: HashSet<PathBuf> = HashSet::new();
    let mut add_cut_cost = |suffix: &mut Suffix, p: &Pending| {
        suffix.cut += 1;
        if let Cost::Known(cost) = p.cost {
            if cut_paths.insert(p.job.r.path.clone()) {
                suffix.cut_bytes += cost;
            }
        }
    };
    if live == LiveRead::Frozen && has_index {
        for p in &pending {
            add_cut_cost(&mut suffix, p);
        }
        return Ok((None, suffix));
    }
    let budget = match live {
        LiveRead::Quick | LiveRead::Frozen => 0,
        LiveRead::All => u64::MAX,
        LiveRead::Within(budget, _) => budget,
    };
    // Newest first across both live files and unindexed custody packs: what changed last is what
    // a search most likely means.
    enum Candidate {
        Native(Pending),
        Custody(cv_core::custody::Backing, u64),
    }
    impl Candidate {
        fn recency(&self) -> (i64, Option<chrono::DateTime<chrono::Utc>>) {
            match self {
                Self::Native(p) => (p.job.mtime, p.job.r.updated_at),
                Self::Custody(b, _) => (
                    b.reference
                        .updated_at
                        .and_then(|t| t.timestamp_nanos_opt())
                        .unwrap_or(0),
                    b.reference.updated_at,
                ),
            }
        }
    }
    pending.sort_by_key(|p| std::cmp::Reverse((p.job.mtime, p.job.r.updated_at)));
    let mut candidates: Vec<Candidate> = pending.into_iter().map(Candidate::Native).collect();
    for backing in archived {
        let cost = backing.byte_len();
        candidates.push(Candidate::Custody(backing, cost));
    }
    candidates.sort_by_key(|c| std::cmp::Reverse(c.recency()));

    let mut remaining = budget;
    let mut admitted = Vec::new();
    let mut admitted_archived = Vec::new();
    for cand in candidates {
        match cand {
            Candidate::Native(p) if live == LiveRead::Frozen => {
                add_cut_cost(&mut suffix, &p);
            }
            Candidate::Native(p) => match p.cost {
                Cost::Known(cost) if cost > remaining => {
                    add_cut_cost(&mut suffix, &p);
                }
                Cost::Known(cost) => {
                    remaining -= cost;
                    admitted.push(p);
                }
                Cost::Metered => admitted.push(p),
            },
            Candidate::Custody(backing, cost) => {
                if live != LiveRead::Frozen && cost > remaining {
                    suffix.cut += 1;
                    suffix.cut_bytes += cost;
                } else {
                    if live != LiveRead::Frozen {
                        remaining -= cost;
                    }
                    admitted_archived.push((backing, cost));
                }
            }
        }
    }
    if admitted.is_empty() && admitted_archived.is_empty() {
        return Ok((None, suffix));
    }
    // A quick read may be left behind, and must leave no temporary directory.
    let ram = if matches!(live, LiveRead::Frozen | LiveRead::Within(_, Budget::Quick)) {
        Index::create_in_ram(build_schema())
    } else {
        Index::create_from_tempdir(build_schema()).context("creating the live suffix's index")?
    };
    let ram = with_tokenizer(ram);
    let f = fields_of(&ram.schema())?;
    let mut writer = open_writer(&ram, 50_000_000)?;
    // Metered reads draw on what the known costs left; known costs were reserved above.
    let remaining = AtomicU64::new(remaining);
    let next = AtomicUsize::new(0);
    let workers = available_workers().min(admitted.len());
    let outcomes: Vec<(usize, Outcome)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let (admitted, next, writer, f, remaining) = (&admitted, &next, &writer, &f, &remaining);
                scope.spawn(cv_core::env::carry(move || {
                    let mut done = Vec::new();
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(p) = admitted.get(i) else { break };
                        done.push((i, read_one(p, writer, f, remaining)));
                    }
                    done
                }))
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    });
    let mut shadows = HashMap::new();
    for (backing, cost) in admitted_archived {
        let r = &backing.reference;
        let mut out = |doc| writer.add_admitted(writer.admission.document(doc)?).map(|_| ());
        match index_session(&mut out, &f, &backing, r, 0, 0, None, Default::default(), None, None) {
            Ok(_) => {
                suffix.read += 1;
                suffix.bytes += cost;
                shadows.insert(r.id.clone(), 0);
            }
            Err(_) => {
                writer.delete_term(Term::from_field_text(f.id, &r.id));
                suffix.failed += 1;
            }
        }
    }
    writer.commit().context("committing the live suffix")?;
    drop(writer);
    for (i, outcome) in outcomes {
        match outcome {
            Outcome::Read { bytes, resumed } => {
                suffix.read += 1;
                suffix.bytes += bytes;
                suffix.resumed += usize::from(resumed.is_some());
                shadows.insert(admitted[i].job.r.session_selector(), resumed.unwrap_or(0));
            }
            Outcome::Cut { bytes } => {
                suffix.cut += 1;
                suffix.cut_bytes += bytes;
            }
            Outcome::Failed => suffix.failed += 1,
        }
    }
    if shadows.is_empty() {
        return Ok((None, suffix));
    }
    let searcher = ram.reader().context("opening the live suffix")?.searcher();
    Ok((
        Some(Live {
            _index: ram,
            f,
            searcher,
            shadows,
        }),
        suffix,
    ))
}

/// The stale sessions of `refs`, each with where its read starts and what it costs; counts them
/// and how far the index trails into `suffix`.
fn plan(indexed: Option<Indexed<'_>>, refs: &[cv_core::SessionRef], suffix: &mut Suffix) -> Result<Vec<Pending>> {
    let IndexedMetadata {
        sigs: existing,
        metadata,
        records: dependencies,
        ..
    } = match &indexed {
        Some(i) => read_indexed_metadata_from(i.searcher, i.f, true).context("reading index metadata")?,
        None => Default::default(),
    };
    let reader = (suffix.live != LiveRead::Frozen).then(cv_core::resume::Reader::default);
    let mut probe = cv_core::source::Probe::default();
    let newest_indexed = existing
        .values()
        .filter(|(_, size)| *size >= 0)
        .map(|&(mtime, _)| mtime)
        .max()
        .unwrap_or(0);
    let mut newest_on_disk = 0i64;
    let top = cv_core::events::Provenance::default();
    let (agents, _) = forest(refs);
    let candidates = refs
        .iter()
        .map(|r| (r, &top))
        .chain(agents.iter().map(|(r, prov)| (r, prov)))
        .collect();
    let mut pending = Vec::new();
    let aliases = Default::default();
    for (r, prov) in preferred_index_candidates(candidates) {
        let Some(adapter) = cv_core::harness::for_harness(r.harness) else {
            continue;
        };
        let r = &*as_indexed(r, &metadata, &aliases);
        let source = probe.snapshot(r);
        let fresh = Freshness::of(&existing, &metadata, &dependencies, &mut probe, r, prov, &source);
        if fresh.fresh {
            continue;
        }
        newest_on_disk = newest_on_disk.max(fresh.mtime);
        suffix.stale += 1;
        // Frozen needs freshness coverage, but will never consume a resume checkpoint.
        // Do not read/decode large saved parser state or sample its source prefix.
        let Some(reader) = &reader else {
            continue;
        };
        let job = Job {
            backing: None,
            r: r.clone(),
            mtime: fresh.mtime,
            size: fresh.size,
            fts: true,
            events: false,
            existing: existing.contains_key(&r.session_selector()),
            grew: existing
                .get(&r.session_selector())
                .is_some_and(|&(_, old)| old > 0 && fresh.size > old),
            source,
            dependencies_fresh: fresh.dependencies_fresh,
            prov: prov.clone(),
            mark: reader.head(r),
            mark_loaded: true,
            decoded: None,
            appended: None,
        };
        let from = resumable_from(&job, &cv_core::resume::version(adapter.as_ref(), RESUME_TAG), reader);
        let cost = if adapter.sqlite_source(r) == Some(true) || !adapter.path_selects_session(r) {
            Cost::Metered
        } else {
            let size = u64::try_from(fresh.size).unwrap_or(0);
            Cost::Known(size.saturating_sub(from.as_ref().map_or(0, |cp| cp.offset)))
        };
        pending.push(Pending { job, from, cost });
    }
    suffix.behind_ns = newest_on_disk.saturating_sub(newest_indexed);
    Ok(pending)
}

/// `r` under the path the index read it by, when that path is another spelling of the same file.
///
/// Discovery spells a session's path from the caller's environment: `$CLAUDE_CONFIG_DIR/projects`
/// can symlink `~/.claude/projects`, and `$CODEX_HOME` can hard-link `~/.codex/sessions`. A search
/// run under one spelling beside an index written under another would judge every such session
/// stale, since its docs, source record and mark are keyed by the indexed path, and reread each
/// one whole on every query. The same file (device and inode) is the same session: it is judged,
/// and when grown resumed, as the index keys it. A different file under another path (a copy, a
/// move) is not, and is read as it is.
type Aliases<'a> = std::cell::OnceCell<HashMap<&'a str, Vec<&'a cv_core::SessionRef>>>;

pub(super) fn as_indexed<'r, 'i>(
    r: &'r cv_core::SessionRef,
    metadata: &'i HashMap<String, DiscoveryMetadata>,
    aliases: &Aliases<'i>,
) -> std::borrow::Cow<'r, cv_core::SessionRef> {
    use std::borrow::Cow;
    let candidate = metadata.get(&r.session_selector()).map(|m| &m.session).or_else(|| {
        let by_id = aliases.get_or_init(|| {
            let mut grouped = HashMap::<_, Vec<_>>::new();
            for m in metadata.values() {
                grouped.entry(m.session.id.as_str()).or_default().push(&m.session);
            }
            grouped
        });
        by_id
            .get(r.id.as_str())?
            .iter()
            .copied()
            .find(|other| other.harness == r.harness && same_file(&r.path, &other.path))
    });
    let Some(indexed) = candidate else {
        return Cow::Borrowed(r);
    };
    if indexed.path == r.path || indexed.harness != r.harness || !same_file(&indexed.path, &r.path) {
        return Cow::Borrowed(r);
    }
    Cow::Owned(cv_core::SessionRef {
        path: indexed.path.clone(),
        ..r.clone()
    })
}

/// Whether two paths name one file: its device and inode (on Unix; elsewhere, one canonical path).
fn same_file(a: &Path, b: &Path) -> bool {
    if cfg!(unix) {
        let id = |p| cv_core::source::FileId::at(p).map(|id| (id.dev, id.ino));
        id(a).is_some_and(|a| Some(a) == id(b))
    } else {
        std::fs::canonicalize(a).is_ok_and(|a| std::fs::canonicalize(b).is_ok_and(|b| a == b))
    }
}

/// Read one pending session into the live index: from its mark when the adapter takes it, else
/// whole (charging the difference, or cut when it does not fit). A failed or cut read leaves
/// none of its docs behind.
fn read_one(p: &Pending, writer: &Writer, f: &Fields, remaining: &AtomicU64) -> Outcome {
    let Some(adapter) = cv_core::harness::for_harness(p.job.r.harness) else {
        return Outcome::Failed;
    };
    let job = &p.job;
    let charged = std::cell::Cell::new(0u64);
    let metered = matches!(p.cost, Cost::Metered);
    let mut out = |doc: TantivyDocument| -> Result<()> {
        if metered {
            let text: u64 = [f.body, f.context]
                .into_iter()
                .filter_map(|field| doc.get_first(field).and_then(|v| v.as_str()))
                .map(|s| s.len() as u64)
                .sum();
            if !take(remaining, text) {
                return Err(OverBudget.into());
            }
            charged.set(charged.get() + text);
        }
        writer.add_admitted(writer.admission.document(doc)?)?;
        Ok(())
    };
    let pass = |out: &mut DocOut<'_>, from| {
        contained(|| {
            #[cfg(test)]
            assert!(PANICS_ON.lock().unwrap().as_ref() != Some(&job.r.path));
            index_session(
                out,
                f,
                adapter.as_ref(),
                &job.r,
                job.mtime,
                job.size,
                None,
                job.prov.clone(),
                from,
                None,
            )
        })
    };
    let mut resumed = None;
    let mut result = match &p.from {
        Some(cp) => pass(&mut out, Some(cp)).map(|done| {
            resumed = done.is_some().then(|| resumes_docs_at(cp).unwrap_or(0));
            done.is_some()
        }),
        None => Ok(false),
    };
    let mut known = match p.cost {
        Cost::Known(cost) => cost,
        Cost::Metered => 0,
    };
    if matches!(result, Ok(false)) {
        // Declined (or no mark): a whole read, charged the rest of the file on a known cost.
        if let (Cost::Known(cost), Some(_)) = (p.cost, &p.from) {
            let whole = u64::try_from(job.size).unwrap_or(0);
            if !take(remaining, whole.saturating_sub(cost)) {
                return Outcome::Cut { bytes: whole };
            }
            known = whole;
        }
        result = pass(&mut out, None).and_then(|done| done.map(|_| true).context("a whole pass never declines"));
    }
    match result {
        Ok(_) => Outcome::Read {
            bytes: if metered { charged.get() } else { known },
            resumed,
        },
        Err(error) => {
            writer.delete_term(Term::from_field_text(f.id, &job.r.session_selector()));
            if error.chain().any(|cause| cause.is::<OverBudget>()) {
                Outcome::Cut { bytes: charged.get() }
            } else {
                Outcome::Failed
            }
        }
    }
}

/// Take `n` bytes from `remaining` when that many are left.
fn take(remaining: &AtomicU64, n: u64) -> bool {
    remaining
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(n))
        .is_ok()
}

/// BM25 statistics over the index and the live suffix together: one scorer for both sides.
pub(super) struct Union<'a>(
    pub(super) Option<&'a tantivy::Searcher>,
    pub(super) Option<&'a tantivy::Searcher>,
);

impl Union<'_> {
    fn sum(&self, each: impl Fn(&tantivy::Searcher) -> tantivy::Result<u64>) -> tantivy::Result<u64> {
        let mut total = 0;
        for searcher in [self.0, self.1].into_iter().flatten() {
            total += each(searcher)?;
        }
        Ok(total)
    }
}

impl tantivy::query::Bm25StatisticsProvider for Union<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.sum(|s| s.total_num_tokens(field))
    }
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.sum(|s| s.total_num_docs())
    }
    fn doc_freq(&self, term: &Term) -> tantivy::Result<u64> {
        self.sum(|s| s.doc_freq(term))
    }
}

/// Exclude from `query` the indexed docs the live suffix replaces.
pub(super) fn without_shadowed(
    f: &Fields,
    query: Box<dyn tantivy::query::Query>,
    shadows: &HashMap<String, usize>,
) -> Box<dyn tantivy::query::Query> {
    use tantivy::query::{BooleanQuery, Occur, Query};
    if shadows.is_empty() {
        return query;
    }
    let shadowed: Vec<(Occur, Box<dyn Query>)> = shadows
        .iter()
        .map(|(id, &from)| (Occur::Should, Box::new(resumed_docs(f, id, from)) as Box<dyn Query>))
        .collect();
    Box::new(BooleanQuery::new(vec![
        (Occur::Must, query),
        (Occur::MustNot, Box::new(BooleanQuery::new(shadowed))),
    ]))
}

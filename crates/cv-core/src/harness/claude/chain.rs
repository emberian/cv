//! A sub-agent transcript split across sessions by an in-place `/resume`.
//!
//! A running sub-agent writes `<project>/<session>/subagents/[workflows/<run>/]agent-<id>.jsonl`,
//! and `agent-<id>.meta.json` once, at its spawn. When the process that owns it resumes another
//! session in place, the agent keeps running, and its next record goes to the same place under the
//! *resumed* session, stamped with that session's id. The new file starts mid-conversation: its
//! first `uuid` record's `parentUuid` is the last record of the file it continues, and no meta is
//! written beside it. A second `/resume` back to the first session appends to the first file again,
//! starting a second contiguous run inside it whose first `uuid` record points back to the middle
//! session's leaf.
//!
//! Per-project agent placement is indexed once per directory state ([`ProjectAgents`]), so an agent
//! that exists under only one session (99.99% of agents) short-circuits in one `HashMap` lookup
//! with zero `stat`s or file opens. Only multi-session places scan candidate sibling files into
//! contiguous byte-range [`Run`]s and join them by exact parsed `uuid` membership.
//!
//! A transcript is also split inside its own session when a compressor replaced it while its
//! writer was only idle: the writer opens the name again and appends to a new plain file beside
//! the compressed one ([`packed_half`]). The compressed half is then the first slice of that file.

use crate::harness::store::document::Fields;
use crate::harness::store::jsonl;
use crate::ir::{Harness, SessionRef};
use crate::json::{JsonSource, ReadInput, Validation};
use crate::source::{FileId, Probe};
use crate::stream::Flow;
use anyhow::{bail, Context};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_PROJECTS: usize = 64;
const MAX_SEGMENTS: usize = 1024;
const MAX_JOINED: usize = 8192;

/// One contiguous byte slice `[start, end)` of an agent segment file in chain order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RunSlice {
    pub path: PathBuf,
    pub start: u64,
    pub end: u64,
}

fn is_agent_jsonl(name: &str) -> bool {
    name.starts_with("agent-") && super::sidecar::is_transcript_name(name) && name.len() > "agent-.jsonl".len()
}

/// A segment's place below its session dir, spelled as its plain `.jsonl`: a segment compressed
/// in place (`.jsonl.zst`) still continues, and is continued by, the same agent elsewhere.
fn plain_below(below: &Path) -> PathBuf {
    match below.extension() {
        Some(e) if e == "zst" => below.with_extension(""),
        _ => below.to_path_buf(),
    }
}

/// The segment at `<session>/<below>`, or its compressed copy when only that is on disk.
fn segment_at(session: &Path, below: &Path) -> PathBuf {
    let plain = session.join(below);
    if plain.exists() {
        return plain;
    }
    let packed = plain.with_extension("jsonl.zst");
    if packed.exists() {
        packed
    } else {
        plain
    }
}

fn dir_name(p: &Path) -> Option<&str> {
    p.file_name()?.to_str()
}

/// `(session_dir, below)` for `<project>/<session>/subagents/[workflows/<run>/]agent-<id>.jsonl`.
pub(super) fn place(path: &Path) -> Option<(&Path, &Path)> {
    let name = path.file_name()?.to_str()?;
    if !is_agent_jsonl(name) {
        return None;
    }
    let dir = path.parent()?;
    let subagents = match dir.parent().and_then(dir_name) {
        Some("workflows") => dir.parent()?.parent()?,
        _ => dir,
    };
    if dir_name(subagents) != Some("subagents") {
        return None;
    }
    let session = subagents.parent()?;
    session.file_name()?.to_str()?;
    session.parent()?;
    Some((session, path.strip_prefix(session).ok()?))
}

/// The session id a segment is filed under: its `<session>` directory's name.
pub(super) fn session_of(path: &Path) -> Option<String> {
    Some(place(path)?.0.file_name()?.to_str()?.to_owned())
}

/// The owning parent session's `SessionRef` (`<project>/<session>.jsonl`) for a sub-agent path.
pub(super) fn owner(path: &Path) -> Option<SessionRef> {
    let (session_dir, _) = place(path)?;
    let sid = session_dir.file_name()?.to_str()?;
    let project = session_dir.parent()?;
    Some(SessionRef::new(
        sid,
        Harness::Claude,
        super::sidecar::transcript_in(project, sid),
    ))
}

fn real_dir_id(path: &Path) -> Option<FileId> {
    let md = fs::symlink_metadata(path).ok()?;
    md.file_type().is_dir().then(|| FileId::of(&md)).flatten()
}

/// Per-project agent placement index: maps relative `subagents/[workflows/<run>/]agent-<id>.jsonl`
/// to the sorted list of `<project>/<session>` directories holding a regular file there.
pub(super) struct ProjectAgents {
    dirs: Vec<(PathBuf, Option<FileId>)>,
    places: HashMap<PathBuf, Vec<PathBuf>>,
}

impl ProjectAgents {
    fn fresh(&self, probe: &mut Option<&mut Probe>) -> bool {
        match probe.as_deref_mut() {
            Some(p) => self
                .dirs
                .iter()
                .all(|(dir, expected)| p.file_id(dir) == Some(*expected)),
            None => self.dirs.iter().all(|(dir, expected)| real_dir_id(dir) == *expected),
        }
    }

    fn scan(project: &Path) -> Option<Self> {
        let project_id = real_dir_id(project)?;
        let mut dirs = vec![(project.to_path_buf(), Some(project_id))];
        let mut places: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();

        let mut session_dirs: Vec<PathBuf> = fs::read_dir(project)
            .ok()?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
            .map(|e| e.path())
            .collect();
        session_dirs.sort();

        for session_dir in session_dirs {
            let subagents = session_dir.join("subagents");
            let sub_id = real_dir_id(&subagents);
            dirs.push((subagents.clone(), sub_id));
            if sub_id.is_none() {
                continue;
            }
            if let Ok(entries) = fs::read_dir(&subagents) {
                for entry in entries.flatten() {
                    if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                        continue;
                    }
                    let fname = entry.file_name();
                    if let Some(name) = fname.to_str().filter(|n| is_agent_jsonl(n)) {
                        places
                            .entry(plain_below(&Path::new("subagents").join(name)))
                            .or_default()
                            .push(session_dir.clone());
                    }
                }
            }
            let workflows = subagents.join("workflows");
            let wf_id = real_dir_id(&workflows);
            dirs.push((workflows.clone(), wf_id));
            if wf_id.is_none() {
                continue;
            }
            let mut run_dirs: Vec<(std::ffi::OsString, PathBuf)> = fs::read_dir(&workflows)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
                .map(|e| (e.file_name(), e.path()))
                .collect();
            run_dirs.sort_by(|a, b| a.0.cmp(&b.0));
            for (run_name, run_dir) in run_dirs {
                let run_id = real_dir_id(&run_dir);
                dirs.push((run_dir.clone(), run_id));
                if run_id.is_none() {
                    continue;
                }
                if let Ok(entries) = fs::read_dir(&run_dir) {
                    for entry in entries.flatten() {
                        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                            continue;
                        }
                        let fname = entry.file_name();
                        if let Some(name) = fname.to_str().filter(|n| is_agent_jsonl(n)) {
                            let below = Path::new("subagents").join("workflows").join(&run_name).join(name);
                            places.entry(plain_below(&below)).or_default().push(session_dir.clone());
                        }
                    }
                }
            }
        }
        for holders in places.values_mut() {
            holders.sort();
            holders.dedup();
        }
        Some(Self { dirs, places })
    }

    fn holders(&self, below: &Path) -> &[PathBuf] {
        self.places.get(&plain_below(below)).map_or(&[], Vec::as_slice)
    }
}

fn project_agents(project: &Path, probe: Option<&mut Probe>) -> Option<Arc<ProjectAgents>> {
    crate::source::listed(project, || current_agents(project, probe))
}

fn current_agents(project: &Path, mut probe: Option<&mut Probe>) -> Option<Arc<ProjectAgents>> {
    type ProjectMemo = HashMap<PathBuf, Arc<ProjectAgents>>;
    static MEMO: OnceLock<Mutex<ProjectMemo>> = OnceLock::new();
    let memo = MEMO.get_or_init(Default::default);

    let cached = memo
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(project)
        .cloned();
    if let Some(hit) = cached.filter(|c| c.fresh(&mut probe)) {
        return Some(hit);
    }

    let scanned = Arc::new(ProjectAgents::scan(project)?);
    let mut check_probe = None;
    if scanned.fresh(&mut check_probe) {
        let mut guard = memo.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MAX_PROJECTS && !guard.contains_key(project) {
            guard.clear();
        }
        guard.insert(project.to_path_buf(), Arc::clone(&scanned));
    }
    Some(scanned)
}

/// Contiguous record run `[start, end)` within a single segment file.
#[derive(Debug, Clone)]
struct Run {
    start: u64,
    end: u64,
    first_uuid: Option<String>,
    external_parent: Option<String>,
    last_uuid: Option<String>,
    last_turn_uuid: Option<String>,
    uuids: HashSet<String>,
    children: HashMap<String, Vec<String>>,
}

impl Run {
    fn starting_at(start: u64) -> Self {
        Self {
            start,
            end: start,
            first_uuid: None,
            external_parent: None,
            last_uuid: None,
            last_turn_uuid: None,
            uuids: HashSet::new(),
            children: HashMap::new(),
        }
    }

    fn absorb(&mut self, next: Run) {
        self.end = next.end;
        if self.first_uuid.is_none() {
            self.first_uuid = next.first_uuid;
            self.external_parent = next.external_parent;
        }
        if next.last_uuid.is_some() {
            self.last_uuid = next.last_uuid;
        }
        if next.last_turn_uuid.is_some() {
            self.last_turn_uuid = next.last_turn_uuid;
        }
        self.uuids.extend(next.uuids);
        for (parent, kids) in next.children {
            self.children.entry(parent).or_default().extend(kids);
        }
    }
}

#[derive(Debug)]
struct Segment {
    modified: Option<SystemTime>,
    stopped: bool,
    raw_runs: Vec<Run>,
    uuids: HashSet<String>,
}

impl Segment {
    /// Merge internal splits whose `external_parent` is not held by any sibling session, leaving
    /// only genuine cross-session runs (`A -> B -> A`).
    fn effective_runs(&self, sibling_holds: impl Fn(&str) -> bool) -> Vec<Run> {
        let mut out: Vec<Run> = Vec::with_capacity(self.raw_runs.len());
        for run in &self.raw_runs {
            let split = !out.is_empty() && run.external_parent.as_deref().is_some_and(&sibling_holds);
            if split {
                out.push(run.clone());
            } else if let Some(prev) = out.last_mut() {
                prev.absorb(run.clone());
            } else {
                out.push(run.clone());
            }
        }
        out
    }
}

#[cfg(test)]
thread_local! {
    static SEGMENT_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

type SegmentMemo = HashMap<PathBuf, (FileId, Arc<Segment>)>;
static SEGMENTS: LazyLock<Mutex<SegmentMemo>> = LazyLock::new(Default::default);

fn scan_segment(path: &Path) -> Option<Arc<Segment>> {
    let memo = &SEGMENTS;

    let md = fs::symlink_metadata(path).ok()?;
    if !md.file_type().is_file() {
        return None;
    }
    let before = FileId::of(&md)?;
    if let Some((_, hit)) = memo
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        .filter(|(seen, _)| *seen == before)
    {
        return Some(Arc::clone(hit));
    }

    #[cfg(test)]
    SEGMENT_SCANS.with(|n| n.set(n.get() + 1));

    let read = jsonl::Read::open(path).ok()?;
    let len = read.len();
    let modified = md
        .modified()
        .ok()
        .or_else(|| UNIX_EPOCH.checked_add(Duration::from_nanos(before.mtime_ns)));
    let mut prev_end = 0u64;
    let mut file_uuids: HashSet<String> = HashSet::new();
    let mut raw_runs: Vec<Run> = Vec::new();
    let mut cur = Run::starting_at(0);
    let mut last_turn_at: Option<DateTime<Utc>> = None;
    let mut stopped_at: Option<DateTime<Utc>> = None;

    read.lines(0, |line| {
        if let Some(view) = line.view {
            if let Ok(Some(fields)) = Fields::parse(view, &["type", "uuid", "parentUuid", "timestamp", "attachment"]) {
                let ty = fields.string("type")?.unwrap_or_default();
                let ts = fields.string("timestamp")?.as_deref().and_then(super::parse_ts);
                if matches!(ty.as_str(), "user" | "assistant") {
                    if let Some(ts) = ts {
                        last_turn_at = Some(last_turn_at.map_or(ts, |old| old.max(ts)));
                    }
                } else if ty == "attachment" {
                    let hook = fields
                        .get("attachment")
                        .map(|v| v.get("hookEvent"))
                        .transpose()?
                        .flatten();
                    if hook
                        .map(|v| crate::projection::string_prefix(v, 13))
                        .transpose()?
                        .flatten()
                        .as_deref()
                        == Some("SubagentStop")
                    {
                        if let Some(ts) = ts {
                            stopped_at = Some(stopped_at.map_or(ts, |old| old.max(ts)));
                        }
                    }
                }
                if let Some(u) = fields.string("uuid")? {
                    let parent = fields.string("parentUuid")?;
                    if cur.first_uuid.is_some() && parent.as_ref().is_some_and(|p| !file_uuids.contains(p)) {
                        cur.end = prev_end;
                        raw_runs.push(std::mem::replace(&mut cur, Run::starting_at(prev_end)));
                    }
                    if let Some(p) = &parent {
                        cur.children.entry(p.clone()).or_default().push(u.clone());
                    }
                    if cur.first_uuid.is_none() {
                        cur.first_uuid = Some(u.clone());
                        cur.external_parent = parent.clone().filter(|p| !file_uuids.contains(p));
                    }
                    if matches!(ty.as_str(), "user" | "assistant") {
                        cur.last_turn_uuid = Some(u.clone());
                    }
                    cur.last_uuid = Some(u.clone());
                    cur.uuids.insert(u.clone());
                    file_uuids.insert(u);
                }
            }
        }
        prev_end = line.end;
        Ok(Flow::Continue)
    })
    .ok()?;

    let stopped = stopped_at.is_some_and(|stop| last_turn_at.is_none_or(|turn| stop >= turn));
    cur.end = len;
    raw_runs.push(cur);
    let seg = Arc::new(Segment {
        modified,
        stopped,
        raw_runs,
        uuids: file_uuids,
    });
    if fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.file_type().is_file())
        .and_then(|m| FileId::of(&m))
        == Some(before)
    {
        let mut guard = memo.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.len() >= MAX_SEGMENTS && !guard.contains_key(path) {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (before, Arc::clone(&seg)));
    }
    Some(seg)
}

struct CandidateSet {
    files: Vec<(PathBuf, Arc<Segment>, Vec<Run>)>,
}

impl CandidateSet {
    fn load(project: &ProjectAgents, below: &Path) -> Self {
        let holders = project.holders(below);
        let loaded: Vec<(PathBuf, Arc<Segment>)> = holders
            .iter()
            .filter_map(|dir| {
                let p = segment_at(dir, &plain_below(below));
                Some((p.clone(), scan_segment(&p)?))
            })
            .collect();
        let files = loaded
            .iter()
            .map(|(path, seg)| {
                let runs = seg.effective_runs(|parent| {
                    loaded
                        .iter()
                        .any(|(other, other_seg)| other != path && other_seg.uuids.contains(parent))
                });
                (path.clone(), Arc::clone(seg), runs)
            })
            .collect();
        Self { files }
    }

    fn get(&self, path: &Path) -> Option<(&Arc<Segment>, &[Run])> {
        self.files
            .iter()
            .find(|(p, _, _)| p == path)
            .map(|(_, s, r)| (s, r.as_slice()))
    }
}

/// The compressed `<stem>.jsonl.zst` beside the plain transcript `path` that `path` does not hold
/// itself, and the offset `path`'s own records start at ([`own_start`]). One that cannot be decoded
/// at all is named when `path` starts in the middle of a conversation, so reading it says what is
/// wrong; beside any other `path` it is a damaged one ([`rest`]).
pub(super) fn packed_half(path: &Path) -> Option<(PathBuf, u64)> {
    if path.extension()? != "jsonl" {
        return None;
    }
    let packed = path.with_extension("jsonl.zst");
    if !packed.is_file() {
        return None;
    }
    rest(path, &packed, continues).map(|start| (packed, start))
}

/// Whether the plain file at `path` is only a beginning of its compressed copy `packed`.
pub(super) fn is_beginning(path: &Path, packed: &Path) -> bool {
    let len = std::fs::metadata(path).map_or(0, |m| m.len());
    rest(path, packed, |_| false) == Some(len)
}

/// [`own_start`] of `path` beside its compressed copy, compared once while neither file changes. A
/// damaged copy that `path` holds as far as it decodes gets a warning: whether `path` is whole, or a
/// copy back that stopped past the damage, is not to be known. One that does not decode at all is
/// read before `path` when `lacks` says that `path` needs it.
///
/// The comparison reads both whole, and a pass over the store asks for every such pair, so its
/// answer is kept in the catalog too, under both files' identities. A failed one is not: the next
/// process says again what is wrong.
fn rest(path: &Path, packed: &Path, lacks: fn(&Path) -> bool) -> Option<u64> {
    let ids = (FileId::at(path)?, FileId::at(packed)?);
    let remember = |start| {
        let mut memo = HALVES.lock().unwrap_or_else(PoisonError::into_inner);
        if memo.len() >= MAX_SEGMENTS && !memo.contains_key(path) {
            memo.clear();
        }
        memo.insert(path.to_path_buf(), (ids.0, ids.1, start));
        start
    };
    let hit = HALVES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        .filter(|(own, first, _)| (*own, *first) == ids)
        .map(|(_, _, start)| *start);
    if let Some(start) = hit {
        return start;
    }
    if let Some(kept) = recall::<Compared>(path).filter(|kept| (kept.own, kept.packed) == ids) {
        return remember(kept.start);
    }
    #[cfg(test)]
    HALVES_COMPARED.with(|n| n.set(n.get() + 1));
    let own = io::BufReader::with_capacity(64 << 10, File::open(path).ok()?);
    let start = match crate::harness::store::zst::whole_decoder(File::open(packed).ok()?) {
        Ok(first) => own_start(own, io::BufReader::with_capacity(64 << 10, first)).inspect(|&start| {
            // Only what was read from the files as they still are.
            if (FileId::at(path), FileId::at(packed)) == (Some(ids.0), Some(ids.1)) {
                let (own, packed) = ids;
                keep(path, &Compared { own, packed, start });
            }
        }),
        Err(_) if lacks(path) => Ok(Some(0)),
        Err(error) => Err(error),
    }
    .unwrap_or_else(|error| {
        let (packed, path) = (packed.display(), path.display());
        if ids.1.len == 0 {
            eprintln!("cv: {packed} is empty: {path} is read alone");
        } else {
            eprintln!("cv: {packed} is damaged ({error}): what it held past there and {path} lacks is missing");
        }
        None
    });
    remember(start)
}

/// What [`rest`] found of a plain file beside its compressed copy. The tag names what
/// [`own_start`] decides: a change to that changes it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Compared {
    own: FileId,
    packed: FileId,
    start: Option<u64>,
}

impl crate::source::Payload for Compared {
    const TAG: &'static str = "packed-half";
}

type HalvesMemo = HashMap<PathBuf, (FileId, FileId, Option<u64>)>;
static HALVES: LazyLock<Mutex<HalvesMemo>> = LazyLock::new(Default::default);

#[cfg(test)]
thread_local! {
    static HALVES_COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Where the records of `own` that `first` lacks start, when `own` does not hold all of `first`:
/// after the bytes both begin with, at the start of a line. A copy back that stopped starts at its
/// end; one written on after that, where the two part. An error is `first`'s, all of which that can
/// be read `own` holds.
pub(crate) fn own_start(mut own: impl io::BufRead, mut first: impl io::BufRead) -> io::Result<Option<u64>> {
    let (mut at, mut line) = (0u64, 0u64);
    loop {
        let theirs = first.fill_buf()?;
        if theirs.is_empty() {
            return Ok(None);
        }
        let ours = own.fill_buf().unwrap_or_default();
        if ours.is_empty() {
            return Ok(Some(at));
        }
        let n = ours.len().min(theirs.len());
        let same = ours.iter().zip(theirs).take_while(|(a, b)| a == b).count();
        if let Some(end) = memchr::memrchr(b'\n', &ours[..same]) {
            line = at + end as u64 + 1;
        }
        if same < n {
            return Ok(Some(line));
        }
        at += n as u64;
        own.consume(n);
        first.consume(n);
    }
}

/// Whether `path`'s first `uuid` record answers one it does not hold.
fn continues(path: &Path) -> bool {
    let mut parent = None;
    let read = jsonl::Read::open(path).and_then(|read| {
        read.lines(0, |line| {
            let Some(fields) = line
                .view
                .map(|v| Fields::parse(v, &["uuid", "parentUuid", "logicalParentUuid"]))
                .transpose()?
                .flatten()
            else {
                return Ok(Flow::Continue);
            };
            if fields.string("uuid")?.is_none() {
                return Ok(Flow::Continue);
            }
            parent = fields.string("parentUuid")?.or(fields.string("logicalParentUuid")?);
            Ok(Flow::Stop)
        })
    });
    read.is_ok() && parent.is_some()
}

/// Whether `before`, the slices read ahead of a transcript, include a compressed one: a mark in the
/// plain file cannot say whether it was taken with that one read.
pub(super) fn reads_packed(before: &[RunSlice]) -> bool {
    before.iter().any(|slice| jsonl::is_compressed(&slice.path))
}

/// Refuse to copy `path`'s records by their place in the file when some are compressed: a compressed file has no such
/// places, and the plain rest beside one is not the session.
pub(crate) fn refuse_packed(path: &Path) -> anyhow::Result<()> {
    if jsonl::is_compressed(path) {
        bail!("{} is compressed: decompress it first", path.display());
    }
    if let Some((packed, _)) = packed_half(path) {
        bail!(
            "{} is compressed and holds records {} lacks: put both into one plain file first, the compressed ones before",
            packed.display(),
            path.display()
        );
    }
    Ok(())
}

/// The files `path`'s own records are in, first to last: its compressed half, if any, and itself.
pub(super) fn halves(path: &Path) -> Vec<PathBuf> {
    let packed = packed_half(path).map(|(packed, _)| packed);
    packed.into_iter().chain([path.to_path_buf()]).collect()
}

/// [`linked_runs`], each file's [`packed_half`] read before its own first records.
fn runs_in_project(path: &Path, project: Option<&ProjectAgents>) -> Vec<RunSlice> {
    linked_runs(path, project).into_iter().flat_map(with_packed).collect()
}

fn with_packed(mut slice: RunSlice) -> impl Iterator<Item = RunSlice> {
    let packed = (slice.start == 0).then(|| packed_half(&slice.path)).flatten();
    let first = packed.map(|(path, start)| {
        slice.start = start.min(slice.end);
        RunSlice {
            path,
            start: 0,
            end: u64::MAX,
        }
    });
    first.into_iter().chain([slice])
}

/// [`jsonl::for_each_record`] over `path`'s own records, those in its [`packed_half`] first.
pub(crate) fn for_each_record(
    path: &Path,
    mut visit: impl FnMut(crate::json::JsonView<'_>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let whole = RunSlice {
        path: path.to_path_buf(),
        start: 0,
        end: u64::MAX,
    };
    for slice in with_packed(whole) {
        jsonl::Read::open(&slice.path)?.snapshot(slice.start, slice.end, |line| {
            if let Some(view) = line.view {
                visit(view)?;
            }
            Ok(Flow::Continue)
        })?;
    }
    Ok(())
}

/// What the segments of one agent name in one project say of each other: which slices each file
/// continues, and which file continues it last. Deciding it reads every segment whole; an agent
/// adopted or resumed into several sessions has many, of megabytes each, and a pass over the
/// store asks for all of them. So the answer is kept, in this process and in the catalog's
/// `source_dependencies`, under the identities of exactly the files it was decided from: a
/// segment added, gone or changed is another key, and the segments are read again.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Joined {
    /// `<session>` directory and file identity of every segment, in [`ProjectAgents`] order.
    segments: Vec<(String, FileId)>,
    /// For each segment its [`slices`]: `(segment, start, end)`.
    slices: Vec<Vec<(usize, u64, u64)>>,
    /// For each segment its [`tip`].
    tips: Vec<usize>,
}

static JOINED: LazyLock<Mutex<HashMap<PathBuf, Arc<Joined>>>> = LazyLock::new(Default::default);

/// The tag names what [`slices`] and [`tip`] decide: a change to either changes it.
impl crate::source::Payload for Joined {
    const TAG: &'static str = "agent-segments";
}

impl Joined {
    /// The answers for `below`, when `project` lists it under more than one session and every
    /// segment is a readable file that did not move while it was read.
    fn of(project: &ProjectAgents, below: &Path) -> Option<Arc<Joined>> {
        let memo = || JOINED.lock().unwrap_or_else(PoisonError::into_inner);
        let holders = project.holders(below);
        let identified = || -> Option<Vec<(String, FileId)>> {
            holders
                .iter()
                .map(|dir| {
                    let md = fs::symlink_metadata(dir.join(below)).ok()?;
                    let id = md.file_type().is_file().then(|| FileId::of(&md)).flatten()?;
                    Some((dir_name(dir)?.to_owned(), id))
                })
                .collect()
        };
        let segments = identified()?;
        let key = holders.first()?.parent()?.join(below);
        let known = memo().get(&key).filter(|known| known.segments == segments).cloned();
        if known.is_some() {
            return known;
        }
        let stored = recall::<Joined>(&key).filter(|stored| stored.segments == segments);
        let recalled = stored.is_some();
        let joined = Arc::new(match stored {
            Some(stored) => stored,
            None => Self::decide(&CandidateSet::load(project, below), segments)?,
        });
        if !recalled {
            if identified()? != joined.segments {
                return None;
            }
            keep(&key, joined.as_ref());
        }
        let mut memo = memo();
        if memo.len() >= MAX_JOINED && !memo.contains_key(&key) {
            memo.clear();
        }
        memo.insert(key, Arc::clone(&joined));
        Some(joined)
    }

    fn decide(set: &CandidateSet, segments: Vec<(String, FileId)>) -> Option<Joined> {
        // A segment that could not be read is not in the set: nothing to remember.
        if set.files.len() != segments.len() {
            return None;
        }
        let at = |path: &Path| set.files.iter().position(|(p, _, _)| p == path);
        Some(Joined {
            slices: set
                .files
                .iter()
                .map(|(path, _, _)| {
                    slices(set, path)
                        .into_iter()
                        .map(|slice| Some((at(&slice.path)?, slice.start, slice.end)))
                        .collect()
                })
                .collect::<Option<_>>()?,
            tips: set
                .files
                .iter()
                .map(|(path, _, _)| at(&tip(set, path)))
                .collect::<Option<_>>()?,
            segments,
        })
    }

    fn slices_of(&self, project: &Path, session: &str, below: &Path) -> Option<Vec<RunSlice>> {
        let at = self.segments.iter().position(|(name, _)| name == session)?;
        self.slices
            .get(at)?
            .iter()
            .map(|&(segment, start, end)| {
                Some(RunSlice {
                    path: project.join(&self.segments.get(segment)?.0).join(below),
                    start,
                    end,
                })
            })
            .collect()
    }

    fn tip_of(&self, project: &Path, session: &str, below: &Path) -> Option<PathBuf> {
        let at = self.segments.iter().position(|(name, _)| name == session)?;
        Some(project.join(&self.segments.get(*self.tips.get(at)?)?.0).join(below))
    }
}

/// The answer of type `T` kept in the catalog for `key`, under its tag.
#[cfg(feature = "sqlite")]
pub(super) fn recall<T: crate::source::Payload>(key: &Path) -> Option<T> {
    let conn = crate::catalog::open_db()?;
    Some(crate::source::record_in::<T>(&conn, T::TAG, &answer_row(key)?)?.payload)
}

/// Put `answer` in the catalog for `key`. One statement, so a kill leaves the old answer or the
/// new. A busy catalog is not waited for: the next process decides again.
#[cfg(feature = "sqlite")]
pub(super) fn keep<T: crate::source::Payload + Clone>(key: &Path, answer: &T) {
    use crate::source::{Baseline, Record};
    if crate::env::frozen() {
        return;
    }
    let Some((conn, row)) = crate::catalog::open_db().zip(answer_row(key)) else {
        return;
    };
    let none = Baseline {
        primary: None,
        stamp: None,
        rows: None,
    };
    let _ = conn.busy_timeout(Duration::from_millis(100));
    crate::source::replace_in(&conn, T::TAG, &row, &Record::new(none, answer.clone()));
}

#[cfg(feature = "sqlite")]
fn answer_row(key: &Path) -> Option<SessionRef> {
    key.to_str()?;
    Some(SessionRef::new(key.file_stem()?.to_str()?, Harness::Claude, key))
}

#[cfg(not(feature = "sqlite"))]
pub(super) fn recall<T: crate::source::Payload>(_key: &Path) -> Option<T> {
    None
}
#[cfg(not(feature = "sqlite"))]
pub(super) fn keep<T: crate::source::Payload + Clone>(_key: &Path, _answer: &T) {}

/// `path` alone, whole: no other session holds a segment of it.
fn unsplit(path: &Path) -> Vec<RunSlice> {
    vec![RunSlice {
        path: path.to_path_buf(),
        start: 0,
        end: u64::MAX,
    }]
}

fn linked_runs(path: &Path, project: Option<&ProjectAgents>) -> Vec<RunSlice> {
    let Some(((session, below), project)) = place(path).zip(project) else {
        return unsplit(path);
    };
    if project.holders(below).iter().all(|dir| dir == session) {
        return unsplit(path);
    }
    Joined::of(project, below)
        .and_then(|joined| joined.slices_of(session.parent()?, dir_name(session)?, below))
        .unwrap_or_else(|| slices(&CandidateSet::load(project, below), path))
}

/// The slices `path` is read as, root to tip, among the segments of `set`.
fn slices(set: &CandidateSet, path: &Path) -> Vec<RunSlice> {
    let temp_seg;
    let temp_runs;
    let (_, start_runs) = match set.get(path) {
        Some(found) => found,
        None => {
            let Some(seg) = scan_segment(path) else {
                return unsplit(path);
            };
            temp_runs = seg.effective_runs(|parent| set.files.iter().any(|(_, s, _)| s.uuids.contains(parent)));
            temp_seg = seg;
            let _ = &temp_seg;
            (&temp_seg, temp_runs.as_slice())
        }
    };
    let Some(last_run) = start_runs.last() else {
        return unsplit(path);
    };

    let mut visited: HashSet<(PathBuf, u64)> = HashSet::new();
    let mut cur_path = path.to_path_buf();
    let mut cur_run = last_run.clone();
    visited.insert((cur_path.clone(), cur_run.start));

    let mut slices = vec![RunSlice {
        path: cur_path.clone(),
        start: cur_run.start,
        end: cur_run.end,
    }];

    while let Some(parent) = cur_run.external_parent.clone() {
        let best = set
            .files
            .iter()
            .filter(|(cand_path, _, _)| *cand_path != cur_path)
            .flat_map(|(cand_path, cand_seg, cand_runs)| {
                cand_runs.iter().map(move |r| (cand_path, cand_seg.modified, r))
            })
            .filter(|(cand_path, _, r)| {
                !visited.contains(&((*cand_path).clone(), r.start)) && r.uuids.contains(&parent)
            })
            .min_by_key(|(cand_path, mtime, r)| {
                let not_run_leaf = r.last_uuid.as_deref() != Some(parent.as_str())
                    && r.last_turn_uuid.as_deref() != Some(parent.as_str());
                (not_run_leaf, mtime.is_none(), *mtime, *cand_path, r.start)
            });

        let Some((prev_path, _, prev_run)) = best else {
            break;
        };
        cur_path = prev_path.clone();
        cur_run = prev_run.clone();
        visited.insert((cur_path.clone(), cur_run.start));
        slices.push(RunSlice {
            path: cur_path.clone(),
            start: cur_run.start,
            end: cur_run.end,
        });
    }

    slices.reverse();
    let mut coalesced: Vec<RunSlice> = Vec::with_capacity(slices.len());
    for slice in slices {
        if let Some(prev) = coalesced
            .last_mut()
            .filter(|prev| prev.path == slice.path && prev.end == slice.start)
        {
            prev.end = slice.end;
        } else {
            coalesced.push(slice);
        }
    }
    coalesced
}

/// Ordered byte-range slices `(path, start..end)` for reading `path` root-to-tip.
/// Unsplit agents return one full-file slice `(path, 0..u64::MAX)` in 1 `HashMap` lookup and one
/// `stat` of the compressed name.
pub(super) fn runs(path: &Path) -> Vec<RunSlice> {
    runs_in_project(path, project_of(path, None).as_deref())
}

fn project_of(path: &Path, probe: Option<&mut Probe>) -> Option<Arc<ProjectAgents>> {
    project_agents(place(path)?.0.parent()?, probe)
}

/// `(prefix_runs, tail_start)` for `path`: `prefix_runs` are the slices strictly before `path`'s
/// final run (oldest first), and `tail_start` is the byte offset where `path`'s final run begins
/// (`0` unless `path` re-entered after another session).
pub(super) fn prefix_and_tail(path: &Path) -> (Vec<RunSlice>, u64) {
    let mut all = runs(path);
    let tail = all.pop().expect("runs always includes at least the target slice");
    debug_assert_eq!(tail.path, path);
    (all, tail.start)
}

/// Distinct predecessor segment files consulted before `path` (`p != path`), oldest first.
pub(super) fn predecessors_with_probe(path: &Path, probe: Option<&mut Probe>) -> Vec<PathBuf> {
    let all = runs_in_project(path, project_of(path, probe).as_deref());
    if all.len() <= 1 {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for slice in &all[..all.len() - 1] {
        if slice.path != path && seen.insert(slice.path.clone()) {
            out.push(slice.path.clone());
        }
    }
    out
}

/// The meta written at the spawn: `path`'s own when present, else the oldest segment's.
pub(super) fn meta(path: &Path) -> PathBuf {
    let own = super::sidecar::meta_path(path);
    if own.is_file() {
        return own;
    }
    let all = runs(path);
    if all.len() > 1 {
        if let Some(root) = all.first() {
            return super::sidecar::meta_path(&root.path);
        }
    }
    own
}

/// How to materialize an agent's `.meta.json` when carrying or adopting a segment.
#[derive(Debug, Clone)]
pub(super) enum MetaSpec {
    /// Copy a single `.meta.json` verbatim (`own` or the split chain's root).
    Verbatim(PathBuf),
    /// Merge the split chain root's `.meta.json` with a later `own` override (`cv adopt --model`
    /// or a later spawn update), preserving `root`'s `agentType` when `own` defaulted to
    /// `"general-purpose"` without `"description"` or `"toolUseId"`.
    Merged {
        map: serde_json::Map<String, serde_json::Value>,
        mode_from: PathBuf,
    },
}

fn read_meta_object(path: &Path) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let md = fs::symlink_metadata(path).with_context(|| format!("inspecting {}", path.display()))?;
    anyhow::ensure!(
        md.file_type().is_file(),
        "{} is not a regular file (refusing symlink or special file)",
        path.display()
    );
    let source = JsonSource::capture(path).with_context(|| format!("reading {}", path.display()))?;
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    source.check_metadata(file.metadata()?)?;
    source
        .read(ReadInput::Document, Validation::Value, |_| Ok(()))
        .with_context(|| format!("validating {}", path.display()))?;
    let value: serde_json::Value =
        serde_json::from_reader(&file).with_context(|| format!("parsing {}", path.display()))?;
    source.check_metadata(file.metadata()?)?;
    source.check()?;
    match value {
        serde_json::Value::Object(map) => Ok(map),
        _ => bail!("{} is not a JSON object", path.display()),
    }
}

/// Resolve the `.meta.json` to carry or adopt alongside `jsonl_path`: its own when unsplit, the
/// split chain root's when `jsonl_path` is a `/resume` tail without a local sidecar, or a merged
/// object when both `root` and `own` exist. Symlinked or non-regular local `.meta.json` files are
/// refused.
pub(super) fn meta_spec(jsonl_path: &Path) -> anyhow::Result<Option<MetaSpec>> {
    let own = super::sidecar::meta_path(jsonl_path);
    let own_present = match fs::symlink_metadata(&own) {
        Ok(md) => {
            anyhow::ensure!(
                md.file_type().is_file(),
                "{} is not a regular file (refusing symlink or special file)",
                own.display()
            );
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("checking {}", own.display())),
    };

    let all = runs(jsonl_path);
    let root_meta = if all.len() > 1 {
        let candidate = super::sidecar::meta_path(&all[0].path);
        if candidate != own && fs::symlink_metadata(&candidate).is_ok_and(|md| md.file_type().is_file()) {
            Some(candidate)
        } else {
            None
        }
    } else {
        None
    };

    match (own_present, root_meta) {
        (false, None) => Ok(None),
        (true, None) => Ok(Some(MetaSpec::Verbatim(own))),
        (false, Some(root)) => Ok(Some(MetaSpec::Verbatim(root))),
        (true, Some(root)) => {
            let own_map = read_meta_object(&own)?;
            let Ok(root_map) = read_meta_object(&root) else {
                return Ok(Some(MetaSpec::Verbatim(own)));
            };
            let preserve_root_type = own_map.get("agentType").and_then(|v| v.as_str()) == Some("general-purpose")
                && !own_map.contains_key("description")
                && !own_map.contains_key("toolUseId")
                && root_map.contains_key("agentType");
            let mut merged = root_map;
            for (k, v) in &own_map {
                if k == "agentType" && preserve_root_type {
                    continue;
                }
                merged.insert(k.clone(), v.clone());
            }
            if merged == own_map {
                Ok(Some(MetaSpec::Verbatim(own)))
            } else {
                Ok(Some(MetaSpec::Merged {
                    map: merged,
                    mode_from: own,
                }))
            }
        }
    }
}

/// Per-project lookup handle for resolving each forest member to its newest continuation.
pub(crate) struct Beside {
    project: Option<Arc<ProjectAgents>>,
}

impl Beside {
    /// Load the project's agent placement index for `transcript` (`<project>/<sid>.jsonl`).
    pub(crate) fn of(transcript: &Path) -> Beside {
        let project = transcript.parent().and_then(|p| project_agents(p, None));
        Beside { project }
    }

    /// `path`, or the segment continuing it under another session, followed to the newest tip.
    pub(crate) fn tip(&self, path: &Path) -> PathBuf {
        let Some((session, below)) = place(path) else {
            return path.to_path_buf();
        };
        let Some(project) = self.project.as_deref() else {
            return path.to_path_buf();
        };
        let holders = project.holders(below);
        if holders.iter().all(|dir| dir == session) {
            return path.to_path_buf();
        }

        Joined::of(project, below)
            .and_then(|joined| joined.tip_of(session.parent()?, dir_name(session)?, below))
            .unwrap_or_else(|| tip(&CandidateSet::load(project, below), path))
    }
}

/// `path`, or the segment of `set` that continues it, followed to the newest.
fn tip(set: &CandidateSet, path: &Path) -> PathBuf {
    let Some((start_seg, start_runs)) = set.get(path) else {
        return path.to_path_buf();
    };
    let Some(last_run) = start_runs.last() else {
        return path.to_path_buf();
    };

    let mut cur_path = path.to_path_buf();
    let mut cur_seg = Arc::clone(start_seg);
    let mut cur_run = last_run.clone();
    let mut visited: HashSet<(PathBuf, u64)> = HashSet::new();
    visited.insert((cur_path.clone(), cur_run.start));

    while let Some((next_path, next_seg, next_run)) = next_run(set, &cur_path, &cur_seg, &cur_run, &visited) {
        visited.insert((next_path.clone(), next_run.start));
        cur_path = next_path;
        cur_seg = next_seg;
        cur_run = next_run;
    }
    cur_path
}

fn next_run(
    set: &CandidateSet,
    cur_path: &Path,
    cur_seg: &Segment,
    cur_run: &Run,
    visited: &HashSet<(PathBuf, u64)>,
) -> Option<(PathBuf, Arc<Segment>, Run)> {
    // Rule 2(i): unjoined `/resume` split whose external_parent names a record in `cur_run`.
    if let Some((cand_path, cand_seg, _, r)) = set
        .files
        .iter()
        .filter(|(cand_path, _, _)| cand_path != cur_path)
        .flat_map(|(cand_path, cand_seg, cand_runs)| {
            cand_runs
                .iter()
                .map(move |r| (cand_path, cand_seg, cand_seg.modified, r))
        })
        .filter(|(cand_path, _, _, r)| {
            !visited.contains(&((*cand_path).clone(), r.start))
                && r.external_parent
                    .as_deref()
                    .is_some_and(|parent| cur_run.uuids.contains(parent))
        })
        .max_by_key(|(cand_path, _, mtime, r)| (mtime.is_some(), *mtime, *cand_path, r.start))
    {
        return Some((cand_path.clone(), Arc::clone(cand_seg), r.clone()));
    }

    // Rule 2(ii): `--carry-agents` / `adopt --join` prepended `cur_run` into a resumed segment
    // that also holds newer child records chaining from `cur_run`'s leaf. Only an unstopped
    // head advances; uncontinued `cv adopt` copies (`r.uuids == cur_run.uuids`) stay distinct.
    if cur_seg.stopped {
        return None;
    }
    let (Some(first_uuid), Some(last_uuid)) = (cur_run.first_uuid.as_deref(), cur_run.last_uuid.as_deref()) else {
        return None;
    };
    set.files
        .iter()
        .filter(|(cand_path, _, _)| cand_path != cur_path)
        .flat_map(|(cand_path, cand_seg, cand_runs)| {
            cand_runs
                .iter()
                .map(move |r| (cand_path, cand_seg, cand_seg.modified, r))
        })
        .filter(|(cand_path, _, _, r)| {
            !visited.contains(&((*cand_path).clone(), r.start))
                && r.uuids.contains(first_uuid)
                && r.uuids.contains(last_uuid)
                && [Some(last_uuid), cur_run.last_turn_uuid.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|leaf| {
                        r.children
                            .get(leaf)
                            .is_some_and(|kids| kids.iter().any(|u| !cur_run.uuids.contains(u)))
                    })
        })
        .max_by_key(|(cand_path, _, mtime, r)| (mtime.is_some(), *mtime, *cand_path, r.start))
        .map(|(cand_path, cand_seg, _, r)| (cand_path.clone(), Arc::clone(cand_seg), r.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn write(path: &Path, lines: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        fs::write(path, text.join("\n") + "\n").unwrap();
    }

    fn rec(uuid: &str, parent: Option<&str>, text: &str) -> Value {
        json!({"type": "user", "uuid": uuid, "parentUuid": parent, "isSidechain": true,
               "message": {"role": "user", "content": text}})
    }

    fn before_paths(path: &Path) -> Vec<PathBuf> {
        prefix_and_tail(path).0.into_iter().map(|s| s.path).collect()
    }

    #[test]
    fn a_segment_names_the_one_it_continues_and_a_forest_its_newest() {
        let w = crate::test_world("claude-agent-chain");
        let project = w.base.join("projects").join("-p");
        let agent = |session: &str| project.join(session).join("subagents").join("agent-a1.jsonl");
        // s1 spawned it; a resume moved it to s2, then to s3. s0 holds a `cv adopt` copy of s1
        // that starts its own chain.
        write(&agent("s1"), &[rec("x1", None, "x1"), rec("x2", Some("x1"), "x2")]);
        fs::write(agent("s1").with_extension("meta.json"), r#"{"agentType":"t"}"#).unwrap();
        write(
            &agent("s2"),
            &[rec("y1", Some("x2"), "y1"), rec("y2", Some("y1"), "y2")],
        );
        write(&agent("s3"), &[rec("z1", Some("y2"), "z1")]);
        write(&agent("s0"), &[rec("x1", None, "x1"), rec("x2", Some("x1"), "x2")]);
        for s in ["s0", "s1", "s2", "s3"] {
            fs::write(project.join(format!("{s}.jsonl")), "").unwrap();
        }

        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::File::options()
            .write(true)
            .open(agent("s1"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert_eq!(
            before_paths(&agent("s3")),
            vec![agent("s1"), agent("s2")],
            "the first written of two holders"
        );
        assert!(prefix_and_tail(&agent("s1")).0.is_empty(), "a head continues nothing");
        assert!(
            prefix_and_tail(&agent("s0")).0.is_empty(),
            "a copy starts its own chain"
        );
        assert_eq!(meta(&agent("s3")), agent("s1").with_extension("meta.json"));
        assert_eq!(session_of(&agent("s2")).as_deref(), Some("s2"));

        for s in ["s1", "s2", "s3"] {
            let beside = Beside::of(&project.join(format!("{s}.jsonl")));
            assert_eq!(beside.tip(&agent(s)), agent("s3"), "from {s}");
        }
    }

    #[test]
    fn reentry_across_three_runs_orders_byte_slices_and_resolves_both_tips_to_latest() {
        let w = crate::test_world("claude-agent-reentry");
        let project = w.base.join("projects").join("-p");
        for below in ["subagents/agent-a1.jsonl", "subagents/workflows/wf_1/agent-w1.jsonl"] {
            let agent = |s: &str| project.join(s).join(below);
            let run0 = jsonl_bytes(&[rec("x1", None, "one"), rec("x2", Some("x1"), "two")]);
            let run1 = jsonl_bytes(&[rec("y1", Some("x2"), "three"), rec("y2", Some("y1"), "four")]);
            let run2 = jsonl_bytes(&[rec("z1", Some("y2"), "five"), rec("z2", Some("z1"), "six")]);

            fs::create_dir_all(agent("sA").parent().unwrap()).unwrap();
            fs::create_dir_all(agent("sB").parent().unwrap()).unwrap();
            let mut a_bytes = run0.clone();
            a_bytes.extend_from_slice(&run2);
            fs::write(agent("sA"), &a_bytes).unwrap();
            fs::write(agent("sB"), &run1).unwrap();
            fs::write(project.join("sA.jsonl"), "").unwrap();
            fs::write(project.join("sB.jsonl"), "").unwrap();

            assert_eq!(
                runs(&agent("sA")),
                vec![
                    RunSlice {
                        path: agent("sA"),
                        start: 0,
                        end: run0.len() as u64,
                    },
                    RunSlice {
                        path: agent("sB"),
                        start: 0,
                        end: run1.len() as u64,
                    },
                    RunSlice {
                        path: agent("sA"),
                        start: run0.len() as u64,
                        end: a_bytes.len() as u64,
                    },
                ],
                "reading A interleaves B between A's two runs ({below})"
            );
            assert_eq!(
                runs(&agent("sB")),
                vec![
                    RunSlice {
                        path: agent("sA"),
                        start: 0,
                        end: run0.len() as u64,
                    },
                    RunSlice {
                        path: agent("sB"),
                        start: 0,
                        end: run1.len() as u64,
                    },
                ],
                "reading B includes only A's earlier run, never A's future z1..z2 ({below})"
            );
            for s in ["sA", "sB"] {
                let beside = Beside::of(&project.join(format!("{s}.jsonl")));
                assert_eq!(beside.tip(&agent(s)), agent("sA"), "tip from {s} ({below})");
            }
        }
    }

    #[test]
    fn holds_uuid_ignores_quoted_text_and_duplicate_parent_uuid_tails() {
        let w = crate::test_world("claude-agent-holds-uuid-exact");
        let project = w.base.join("projects").join("-p");
        let agent = |s: &str| project.join(s).join("subagents").join("agent-a1.jsonl");
        // s1 (original root) was deleted; s_quote quotes `"x2"` in body text and api-request-blob;
        // s2 and s3 both start with `parentUuid: "x2"`. Neither s_quote nor s2 holds record uuid `x2`.
        write(
            &agent("s_quote"),
            &[
                rec("q1", None, "quoted uuid \"x2\" inside content"),
                json!({"type": "api-request-blob", "body": "\"uuid\":\"x2\""}),
            ],
        );
        write(
            &agent("s2"),
            &[rec("y1", Some("x2"), "tail one"), rec("y2", Some("y1"), "tail two")],
        );
        write(
            &agent("s3"),
            &[rec("y1", Some("x2"), "tail one"), rec("y2", Some("y1"), "tail two")],
        );
        for s in ["s_quote", "s2", "s3"] {
            fs::write(project.join(format!("{s}.jsonl")), "").unwrap();
        }
        assert!(prefix_and_tail(&agent("s2")).0.is_empty());
        assert!(prefix_and_tail(&agent("s3")).0.is_empty());
    }

    #[test]
    fn unsplit_agents_short_circuit_with_zero_segment_file_opens() {
        let w = crate::test_world("claude-agent-unsplit-zero-opens");
        let project = w.base.join("projects").join("-p");
        fs::create_dir_all(&project).unwrap();
        for i in 0..8 {
            let sid = format!("s{i}");
            fs::write(project.join(format!("{sid}.jsonl")), "").unwrap();
            let a = project
                .join(&sid)
                .join("subagents")
                .join(format!("agent-unique{i}.jsonl"));
            write(&a, &[rec(&format!("u{i}"), None, "solo")]);
        }
        jsonl::OPENED.with(|o| o.borrow_mut().clear());
        SEGMENT_SCANS.with(|n| n.set(0));
        let mut probe = Probe::default();
        for i in 0..8 {
            let sid = format!("s{i}");
            let a = project
                .join(&sid)
                .join("subagents")
                .join(format!("agent-unique{i}.jsonl"));
            let beside = Beside::of(&project.join(format!("{sid}.jsonl")));
            assert_eq!(beside.tip(&a), a);
            assert!(prefix_and_tail(&a).0.is_empty());
            assert!(predecessors_with_probe(&a, Some(&mut probe)).is_empty());
        }
        assert_eq!(SEGMENT_SCANS.with(std::cell::Cell::get), 0);
        assert!(jsonl::OPENED.with(|o| o.borrow().is_empty()));
    }

    /// Forget what this process knows of `project`'s segments, as a new process starts.
    #[cfg(feature = "sqlite")]
    fn forget(project: &Path) {
        JOINED.lock().unwrap().retain(|key, _| !key.starts_with(project));
        SEGMENTS.lock().unwrap().retain(|path, _| !path.starts_with(project));
        SEGMENT_SCANS.with(|n| n.set(0));
    }

    #[cfg(feature = "sqlite")]
    type SegmentAnswers = Vec<(Vec<RunSlice>, PathBuf)>;

    /// Every segment's slices and tip, as asked for and as decided from the files themselves.
    #[cfg(feature = "sqlite")]
    fn answers(project: &Path, below: &Path) -> (SegmentAnswers, SegmentAnswers, usize) {
        forget(project);
        let agents = project_agents(project, None).unwrap();
        let files: Vec<PathBuf> = agents.holders(below).iter().map(|dir| dir.join(below)).collect();
        let beside = Beside::of(&project.join("any.jsonl"));
        let asked = files.iter().map(|f| (runs(f), beside.tip(f))).collect();
        let scans = SEGMENT_SCANS.with(std::cell::Cell::get);
        let set = CandidateSet::load(&agents, below);
        let decided = files.iter().map(|f| (slices(&set, f), tip(&set, f))).collect();
        (asked, decided, scans)
    }

    #[test]
    #[cfg(feature = "sqlite")]
    fn what_segments_say_of_each_other_is_kept_until_one_of_them_changes() {
        let w = cv_testkit::World::in_process("claude-agent-kept", crate::env::Env::enter_isolated);
        let project = w.base.join("projects").join("-p");
        let below = Path::new("subagents/workflows/wf_1/agent-a1.jsonl");
        let agent = |s: &str| project.join(s).join(below);
        // s1 begins, s2 continues it, s1 is entered again; s3 is an adopted copy of s1's beginning.
        let begun = [rec("x1", None, "one"), rec("x2", Some("x1"), "two")];
        let again = [&begun[..], &[rec("z1", Some("y2"), "five")]].concat();
        write(&agent("s1"), &again);
        write(
            &agent("s2"),
            &[rec("y1", Some("x2"), "three"), rec("y2", Some("y1"), "four")],
        );
        write(&agent("s3"), &begun);
        let check = |what: &str, segments: usize, read: bool| {
            let (asked, decided, scans) = answers(&project, below);
            assert_eq!(asked, decided, "{what}");
            assert_eq!(asked.len(), segments, "{what}");
            assert_eq!(scans > 0, read, "{what}: {scans} segments read");
            let (kept, _, scans) = answers(&project, below);
            assert_eq!((kept, scans), (asked, 0), "{what}, from the catalog");
        };
        check("first", 3, true);
        assert_eq!(runs(&agent("s1")).len(), 3);
        check("nothing changed", 3, false);

        let mut more = fs::OpenOptions::new().append(true).open(agent("s2")).unwrap();
        io::Write::write_all(&mut more, &jsonl_bytes(&[rec("y3", Some("y2"), "more")])).unwrap();
        drop(more);
        check("a segment grew", 3, true);

        // The same length and modification time: only the change time tells.
        let at = fs::metadata(agent("s1")).unwrap().modified().unwrap();
        let text = fs::read_to_string(agent("s1")).unwrap().replace("\"y2\"", "\"q2\"");
        fs::write(agent("s1"), text).unwrap();
        let file = File::options().write(true).open(agent("s1")).unwrap();
        file.set_modified(at).unwrap();
        drop(file);
        check("a segment was rewritten in place", 3, true);

        write(&agent("s4"), &[rec("w1", Some("y3"), "six")]);
        check("a segment came", 4, true);
        assert_eq!(Beside::of(&project.join("s2.jsonl")).tip(&agent("s2")), agent("s4"));
        fs::remove_file(agent("s4")).unwrap();
        check("a segment went", 3, true);

        let conn = crate::catalog::open_db().unwrap();
        conn.execute(
            "UPDATE source_dependencies SET record=X'7B7D' WHERE consumer='agent-segments'",
            [],
        )
        .unwrap();
        check("the kept answer is damaged", 3, true);
    }

    #[test]
    #[cfg(all(feature = "sqlite", feature = "zstd", not(target_family = "wasm")))]
    fn a_plain_file_and_its_compressed_copy_are_compared_once_across_processes() {
        let w = cv_testkit::World::in_process("claude-packed-half-kept", crate::env::Env::enter_isolated);
        let (plain, packed) = (w.base.join("s.jsonl"), w.base.join("s.jsonl.zst"));
        let (one, two) = (rec("x1", None, "one"), rec("x2", Some("x1"), "two"));
        let pack = |records: &[Value]| zstd::encode_all(&jsonl_bytes(records)[..], 1).unwrap();
        // Each call starts as a new process does.
        let ask = || {
            HALVES.lock().unwrap().remove(&plain);
            HALVES_COMPARED.with(|n| n.set(0));
            let start = packed_half(&plain).map(|(_, start)| start);
            (start, HALVES_COMPARED.with(std::cell::Cell::get))
        };
        fs::write(&plain, jsonl_bytes(&[one.clone(), two.clone()])).unwrap();
        fs::write(&packed, pack(std::slice::from_ref(&one))).unwrap();
        assert_eq!(ask(), (None, 1));
        assert_eq!(ask(), (None, 0), "kept");
        fs::write(&packed, pack(&[one.clone(), rec("y1", Some("x1"), "other")])).unwrap();
        let begun = jsonl_bytes(std::slice::from_ref(&one)).len() as u64;
        assert_eq!(ask(), (Some(begun), 1), "the copy changed");
        assert_eq!(ask(), (Some(begun), 0), "kept");
        // A damaged copy is said to be so by every process.
        let whole = pack(&[one.clone(), two.clone()]);
        fs::write(&packed, &whole[..whole.len() - 3]).unwrap();
        assert_eq!(ask().1, 1);
        assert_eq!(ask().1, 1, "a failed comparison is not kept");
    }

    /// Checking a project's directories costs a `stat` of each: one operation does it once, not
    /// once per agent, and the next operation sees what came since.
    #[test]
    fn an_operation_lists_a_project_once_and_the_next_one_lists_it_again() {
        let w = crate::test_world("claude-agent-listed-once");
        let project = w.base.join("projects").join("-p");
        let agent = |s: &str| project.join(s).join("subagents").join("agent-a1.jsonl");
        write(&agent("s1"), &[rec("x1", None, "one")]);
        let first = project_agents(&project, None).unwrap();
        let operation = crate::source::read_scope();
        let listed = project_agents(&project, None).unwrap();
        assert!(Arc::ptr_eq(&first, &listed), "unchanged since the last operation");
        write(&agent("s2"), &[rec("y1", Some("x1"), "two")]);
        assert!(Arc::ptr_eq(&listed, &project_agents(&project, None).unwrap()));
        assert_eq!(
            before_paths(&agent("s2")),
            vec![agent("s1")],
            "a segment it did not list is read itself"
        );
        drop(operation);
        assert_eq!(Beside::of(&project.join("s1.jsonl")).tip(&agent("s1")), agent("s2"));
    }

    #[test]
    fn joined_carry_advances_unstopped_head_while_leaving_stopped_and_uncontinued_copies_distinct() {
        let w = crate::test_world("claude-agent-joined-next");
        let project = w.base.join("projects").join("-p");

        // Case 1: unstopped s1 (`[x1, x2]`) joined into s2 (`[x1, x2, y1, y2]`), plus an
        // uncontinued `cv adopt` copy in s_copy (`[x1, x2]`).
        let a1 = |s: &str| project.join(s).join("subagents").join("agent-a1.jsonl");
        write(&a1("s1"), &[rec("x1", None, "one"), rec("x2", Some("x1"), "two")]);
        write(&a1("s_copy"), &[rec("x1", None, "one"), rec("x2", Some("x1"), "two")]);
        write(
            &a1("s2"),
            &[
                rec("x1", None, "one"),
                rec("x2", Some("x1"), "two"),
                rec("y1", Some("x2"), "three"),
                rec("y2", Some("y1"), "four"),
            ],
        );

        // Case 2: stopped s_dead (`SubagentStop` >= last turn) adopted and continued in s_live
        // stays distinct on s_dead because s_dead finished on its own.
        let a2 = |s: &str| project.join(s).join("subagents").join("agent-a2.jsonl");
        write(
            &a2("s_dead"),
            &[
                json!({"type": "user", "uuid": "d1", "parentUuid": null, "isSidechain": true,
                       "timestamp": "2026-10-01T10:00:00Z", "message": {"role": "user", "content": "brief"}}),
                json!({"type": "assistant", "uuid": "d2", "parentUuid": "d1", "isSidechain": true,
                       "timestamp": "2026-10-01T10:00:05Z", "message": {"role": "assistant", "content": "done"}}),
                json!({"type": "attachment", "timestamp": "2026-10-01T10:00:06Z",
                       "attachment": {"hookEvent": "SubagentStop"}}),
            ],
        );
        write(
            &a2("s_live"),
            &[
                json!({"type": "user", "uuid": "d1", "parentUuid": null, "isSidechain": true,
                       "timestamp": "2026-10-01T10:00:00Z", "message": {"role": "user", "content": "brief"}}),
                json!({"type": "assistant", "uuid": "d2", "parentUuid": "d1", "isSidechain": true,
                       "timestamp": "2026-10-01T10:00:05Z", "message": {"role": "assistant", "content": "done"}}),
                json!({"type": "user", "uuid": "d3", "parentUuid": "d2", "isSidechain": true,
                       "timestamp": "2026-10-01T10:05:00Z", "message": {"role": "user", "content": "more"}}),
            ],
        );

        for s in ["s1", "s_copy", "s2", "s_dead", "s_live"] {
            fs::write(project.join(format!("{s}.jsonl")), "").unwrap();
        }

        let beside = Beside::of(&project.join("s1.jsonl"));
        assert_eq!(beside.tip(&a1("s1")), a1("s2"), "unstopped head advances to joined tip");
        assert_eq!(
            beside.tip(&a2("s_dead")),
            a2("s_dead"),
            "stopped agent stays its own tip"
        );

        // An uncontinued `cv adopt` copy alone never advances s_solo -> s_adopted.
        let a3 = |s: &str| project.join(s).join("subagents").join("agent-a3.jsonl");
        write(&a3("s_solo"), &[rec("p1", None, "one"), rec("p2", Some("p1"), "two")]);
        write(
            &a3("s_adopted"),
            &[rec("p1", None, "one"), rec("p2", Some("p1"), "two")],
        );
        fs::write(project.join("s_solo.jsonl"), "").unwrap();
        fs::write(project.join("s_adopted.jsonl"), "").unwrap();
        let beside3 = Beside::of(&project.join("s_solo.jsonl"));
        assert_eq!(beside3.tip(&a3("s_solo")), a3("s_solo"));
    }

    fn jsonl_bytes(lines: &[Value]) -> Vec<u8> {
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        (text.join("\n") + "\n").into_bytes()
    }
}

//! Conversation metadata beside the steps, read through the same staged wire ranges:
//! `gen_metadata.data` (field `2` = step indices, packed or repeated; field `1.19` = model
//! slug), `trajectory_metadata_blob.data` (`1.1` workspace URI, `1.2` git root, `1.4`
//! git branch, `2` created timestamp, `5` parent, `6` root, `7` workspace, `8.1`/`8.2`
//! agent type and role), with `parent_references` and `trajectory_meta` fallbacks, plus
//! `CascadeTrajectorySummary` (`conversation_summaries.raw_summary`). A `gen_metadata` row
//! also holds its whole model request (12 MiB seen); only the named scalars leave the staging file.
use super::super::{file_uri_to_path, looks_like_uuid, Annotations, SummaryRow};
use super::{sqlite, wire, File, Proto, Result, Stage};
use crate::source::{Baseline, Payload, Probe, Record};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Scalar metadata text: a slug, an id, a URI. Longer values are not metadata.
const TEXT: usize = 64 * 1024;
/// Maximum `conversation_summaries.raw_summary` protobuf blob decoded into [`RawSummary`].
pub(in super::super) const MAX_RAW_SUMMARY_BYTES: usize = 1024 * 1024;

#[derive(Default)]
pub(in super::super) struct Meta {
    pub step_models: BTreeMap<u64, String>,
    pub dominant_model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub git_branch: Option<String>,
    pub parent_id: Option<String>,
    pub root_id: Option<String>,
    pub agent_type: Option<String>,
    pub agent_role: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub trajectory_type: Option<i64>,
    pub trajectory_source: Option<i64>,
}

/// Decoded `CascadeTrajectorySummary` (`conversation_summaries.raw_summary` in 1.5.13+).
#[derive(Debug, Default, Clone)]
pub(in super::super) struct RawSummary {
    pub summary: Option<String>,
    pub created_at: Option<DateTime<Utc>>,
    pub cwd: Option<PathBuf>,
    pub git_root: Option<PathBuf>,
    pub git_branch: Option<String>,
    pub annotations: Annotations,
    pub parent_id: Option<String>,
    pub root_id: Option<String>,
    pub agent_type: Option<String>,
    pub agent_role: Option<String>,
    pub project_id: Option<String>,
    pub killed: Option<bool>,
    pub fork_parent_id: Option<String>,
}

#[allow(dead_code)]
pub(in super::super) fn parse_raw_summary(bytes: &[u8]) -> Option<RawSummary> {
    let mut stage = None;
    parse_raw_summary_with_stage(&mut stage, bytes)
}

pub(in super::super) fn parse_raw_summary_with_stage(stage: &mut Option<Stage>, bytes: &[u8]) -> Option<RawSummary> {
    if bytes.is_empty() || bytes.len() > MAX_RAW_SUMMARY_BYTES {
        return None;
    }
    if stage.as_ref().is_none_or(|s| s.used.get() >= Stage::RENEW) {
        *stage = Some(Stage::new().ok()?);
    }
    let st = stage.as_ref()?;
    let (at, len) = st
        .append(|out| {
            std::io::Write::write_all(out, bytes)?;
            Ok(())
        })
        .ok()?;
    let message = Proto::read(&st.file, at, len).ok()?;
    let mut out = RawSummary::default();
    raw_summary(&st.file, &message, &mut out);
    Some(out)
}

impl SummaryRow {
    pub(in super::super) const MAX_RAW_SUMMARY_BYTES: usize = MAX_RAW_SUMMARY_BYTES;

    pub(in super::super) fn merge_raw_summary(&mut self, stage: &mut Option<Stage>, bytes: &[u8]) {
        let Some(raw) = parse_raw_summary_with_stage(stage, bytes) else {
            return;
        };
        self.annotations.merge_fallback(&raw.annotations);
        if self.title.is_none() {
            self.title = self.annotations.title.clone();
        }
        if self.preview.is_none() {
            self.preview = raw.summary;
        }
        if self.cwd.is_none() {
            self.cwd = raw.cwd;
        }
        if self.git_root.is_none() {
            self.git_root = raw.git_root;
        }
        if self.git_branch.is_none() {
            self.git_branch = raw.git_branch;
        }
        if self.parent_id.is_none() {
            self.parent_id = raw.parent_id;
        }
        if self.root_id.is_none() {
            self.root_id = raw.root_id;
        }
        if self.agent_type.is_none() {
            self.agent_type = raw.agent_type;
        }
        if self.agent_role.is_none() {
            self.agent_role = raw.agent_role;
        }
        if self.project_id.is_none() {
            self.project_id = raw.project_id;
        }
        if self.created_at.is_none() {
            self.created_at = raw.created_at;
        }
        if !self.killed {
            self.killed = raw.killed.unwrap_or(false);
        }
        if self.fork_parent_id.is_none() {
            self.fork_parent_id = raw.fork_parent_id;
        }
    }
}

/// `models` selects the per-step model rows: a header needs them, discovery does not.
pub(in super::super) fn read(db_path: &Path, models: bool) -> Result<Meta> {
    // Identified before it is opened: a database swapped in between is read whole next time.
    let file = models.then(|| identity(db_path)).flatten();
    let mut keep = None;
    let out = sqlite::open_ro(db_path)?.read_snapshot(|conn, _| {
        let mut out = Meta::default();
        let mut stage = Stage::new()?;
        // A row that does not decode is skipped; a row that cannot be read is an error.
        let mut cell = |conn: &rusqlite::Connection, table: &str, rowid: i64| -> Result<Option<(File, Proto)>> {
            if stage.used.get() >= Stage::RENEW {
                stage = Stage::new()?;
            }
            let (at, len) = stage.cell(conn, table, "data", rowid)?;
            let file = stage.file.try_clone()?;
            Ok(Proto::read(&file, at, len).ok().map(|message| (file, message)))
        };
        if models && sqlite::table_exists(conn, "gen_metadata") {
            keep = model_rows(conn, db_path, file, &mut out, |conn, rowid| {
                let Some((file, message)) = cell(conn, "gen_metadata", rowid)? else {
                    return Ok(None);
                };
                Ok(said(&file, &message))
            })?;
        }
        let mut has_trajectory_blob = false;
        if sqlite::table_exists(conn, "trajectory_metadata_blob") {
            use rusqlite::OptionalExtension as _;
            let rowid: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM trajectory_metadata_blob WHERE id = 'main' AND data IS NOT NULL LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(rowid) = rowid {
                has_trajectory_blob = true;
                if let Some((file, message)) = cell(conn, "trajectory_metadata_blob", rowid)? {
                    trajectory(&file, &message, &mut out);
                }
            }
        }
        if !has_trajectory_blob || out.parent_id.is_none() {
            let pr_cols = sqlite::Select::of(conn, "parent_references");
            if pr_cols.has("data") {
                use rusqlite::OptionalExtension as _;
                let sql = if pr_cols.has("idx") {
                    "SELECT rowid FROM parent_references WHERE data IS NOT NULL ORDER BY idx LIMIT 1"
                } else {
                    "SELECT rowid FROM parent_references WHERE data IS NOT NULL LIMIT 1"
                };
                let rowid: Option<i64> = conn.query_row(sql, [], |row| row.get(0)).optional()?;
                if let Some(rowid) = rowid {
                    if let Some((file, message)) = cell(conn, "parent_references", rowid)? {
                        // `CortexTrajectoryReference`: `cascade_id` (3) names the on-disk session UUID
                        // when present; `trajectory_id` (1) is the fallback when UUID-shaped.
                        let cascade = message
                            .last(3)
                            .and_then(|f| trimmed(&file, f))
                            .filter(|s| looks_like_uuid(s));
                        let traj = message
                            .last(1)
                            .and_then(|f| trimmed(&file, f))
                            .filter(|s| looks_like_uuid(s));
                        if let Some(parent) = cascade.or(traj) {
                            out.parent_id = Some(parent);
                        }
                    }
                }
            }
        }
        if !has_trajectory_blob {
            let tm_cols = sqlite::Select::of(conn, "trajectory_meta");
            if tm_cols.has("trajectory_type") || tm_cols.has("source") {
                use rusqlite::types::ValueRef;
                use rusqlite::OptionalExtension as _;
                let tt_col = if tm_cols.has("trajectory_type") {
                    "trajectory_type"
                } else {
                    "NULL"
                };
                let src_col = if tm_cols.has("source") { "source" } else { "NULL" };
                let sql = format!("SELECT {tt_col}, {src_col} FROM trajectory_meta LIMIT 1");
                let as_i64 = |v: ValueRef<'_>| match v {
                    ValueRef::Integer(i) => Some(i),
                    ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
                    _ => None,
                };
                if let Some((tt, ts)) = conn
                    .query_row(&sql, [], |row| Ok((as_i64(row.get_ref(0)?), as_i64(row.get_ref(1)?))))
                    .optional()?
                {
                    out.trajectory_type = tt;
                    out.trajectory_source = ts;
                }
            }
        }
        Ok(out)
    })?;
    if let Some(kept) = keep {
        keep_models(db_path, file, kept);
    }
    Ok(out)
}

/// The newest rows by rowid are read again each time: one of them may still be written.
const NEWEST: usize = 32;
/// Under this many rows nothing is kept: the whole read is cheap.
const KEEP_FROM: usize = 256;

/// What a row says of models: its slug and the steps it names. `None` when it has no slug or does
/// not decode.
type Said = Option<(String, Vec<u64>)>;

fn said(file: &File, message: &Proto) -> Said {
    let model = message
        .repeated(1)
        .filter_map(|chat| chat.message(file).ok())
        .filter_map(|chat| trimmed(file, chat.last(19)?))
        .last()?;
    let steps = message
        .repeated(2)
        .flat_map(|field| match field.value {
            wire::Value::Varint(step) => vec![step],
            wire::Value::Bytes { .. } => field.varints(file, TEXT).unwrap_or_default(),
            _ => Vec::new(),
        })
        .collect();
    Some((model, steps))
}

/// The models of `rows`, given in `idx` order: a later row's model stands for a step.
fn fold<'a>(rows: impl Iterator<Item = &'a Said>, out: &mut Meta) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut first_model = None;
    for (model, steps) in rows.flatten() {
        first_model.get_or_insert(model);
        *counts.entry(model).or_default() += steps.len().max(1);
        for &step in steps {
            out.step_models.insert(step, model.clone());
        }
    }
    out.dominant_model = counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(model, _)| model.to_owned())
        .or_else(|| first_model.cloned());
}

struct Row {
    rowid: i64,
    idx: i64,
    len: i64,
    said: Said,
}

/// Fill `out`'s models from `gen_metadata`, whose rows hold whole model requests. A row kept from
/// an earlier read of this file, with the same rowid, `idx` and length, is not read again
/// (`length` reads no more of a blob than its header). Returns what to keep, when that changed.
fn model_rows(
    conn: &rusqlite::Connection,
    db: &Path,
    file: Option<(u64, u64)>,
    out: &mut Meta,
    mut read: impl FnMut(&rusqlite::Connection, i64) -> Result<Said>,
) -> Result<Option<KeptModels>> {
    let mut query =
        conn.prepare("SELECT rowid, idx, length(data) FROM gen_metadata WHERE data IS NOT NULL ORDER BY idx, rowid")?;
    let listed = query
        .query_map([], |row| {
            let idx = match row.get_ref(1)? {
                rusqlite::types::ValueRef::Integer(idx) => Some(idx),
                _ => None,
            };
            Ok((row.get::<_, i64>(0)?, idx, row.get::<_, i64>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A row without an integer `idx` cannot be matched: nothing is used or kept then.
    let file = file.filter(|_| listed.len() >= KEEP_FROM && listed.iter().all(|row| row.1.is_some()));
    let schema = match file {
        Some(_) => conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0))?,
        None => 0,
    };
    let kept = file.and_then(|_| kept_models(db));
    let mut known = kept
        .as_ref()
        .filter(|kept| Some((kept.dev, kept.ino)) == file && kept.schema == schema)
        .and_then(KeptModels::unpack)
        .unwrap_or_default();
    let newest = {
        let mut rowids: Vec<i64> = listed.iter().map(|row| row.0).collect();
        rowids.sort_unstable();
        rowids.get(rowids.len().saturating_sub(NEWEST)).copied()
    };
    let mut rows = Vec::with_capacity(listed.len());
    for (rowid, idx, len) in listed {
        let said = match known.remove(&rowid) {
            Some(row) if Some(row.idx) == idx && row.len == len && Some(rowid) < newest => row.said,
            _ => read(conn, rowid)?,
        };
        rows.push(Row {
            rowid,
            idx: idx.unwrap_or_default(),
            len,
            said,
        });
    }
    fold(rows.iter().map(|row| &row.said), out);
    Ok(file.and_then(|(dev, ino)| {
        rows.sort_unstable_by_key(|row| row.rowid);
        let new = KeptModels::pack(dev, ino, schema, &rows);
        (kept.as_ref() != Some(&new)).then_some(new)
    }))
}

/// What the rows of one database's `gen_metadata` said, kept in the catalog's
/// `source_dependencies`. The tag names what [`said`] decides: a change to that changes it.
#[derive(PartialEq, serde::Serialize, serde::Deserialize)]
struct KeptModels {
    dev: u64,
    ino: u64,
    schema: i64,
    slugs: Vec<String>,
    /// One per row, by rowid: rowid and `idx` as differences from the row before, the length,
    /// the slug's place in `slugs` (`-1` for none), then each run of consecutive steps as its
    /// start, taken from the end of the run before, and its length.
    rows: Vec<Vec<i64>>,
}

impl Payload for KeptModels {
    const TAG: &'static str = "antigravity-model-rows";
}

impl KeptModels {
    /// Steps one record may name, against a damaged run length.
    const MAX_STEPS: i64 = 4 << 20;

    fn pack(dev: u64, ino: u64, schema: i64, rows: &[Row]) -> Self {
        let mut slugs: Vec<String> = Vec::new();
        let (mut rowid, mut idx, mut end) = (0i64, 0i64, 0i64);
        let rows = rows
            .iter()
            .map(|row| {
                let mut packed = vec![row.rowid.wrapping_sub(rowid), row.idx.wrapping_sub(idx), row.len, -1];
                (rowid, idx) = (row.rowid, row.idx);
                if let Some((model, steps)) = &row.said {
                    let slug = slugs.iter().position(|slug| slug == model).unwrap_or_else(|| {
                        slugs.push(model.clone());
                        slugs.len() - 1
                    });
                    packed[3] = slug as i64;
                    let mut steps = steps.iter().map(|&step| step as i64).peekable();
                    while let Some(start) = steps.next() {
                        let mut len = 1;
                        while steps.next_if_eq(&start.wrapping_add(len)).is_some() {
                            len += 1;
                        }
                        packed.extend([start.wrapping_sub(end), len]);
                        end = start.wrapping_add(len);
                    }
                }
                packed
            })
            .collect();
        Self {
            dev,
            ino,
            schema,
            slugs,
            rows,
        }
    }

    /// The rows by rowid, or `None` when the record does not hold together.
    fn unpack(&self) -> Option<HashMap<i64, Row>> {
        let (mut rowid, mut idx, mut end, mut total) = (0i64, 0i64, 0i64, 0i64);
        self.rows
            .iter()
            .map(|packed| {
                let [by_rowid, by_idx, len, slug, runs @ ..] = packed.as_slice() else {
                    return None;
                };
                rowid = rowid.wrapping_add(*by_rowid);
                idx = idx.wrapping_add(*by_idx);
                let mut steps = Vec::new();
                for run in runs.chunks(2) {
                    let &[from_end, count] = run else {
                        return None;
                    };
                    total = total
                        .checked_add(count)
                        .filter(|&n| count > 0 && n <= Self::MAX_STEPS)?;
                    let start = end.wrapping_add(from_end);
                    steps.extend((0..count).map(|n| start.wrapping_add(n) as u64));
                    end = start.wrapping_add(count);
                }
                let said = match *slug {
                    -1 => None,
                    slug => Some((self.slugs.get(usize::try_from(slug).ok()?)?.clone(), steps)),
                };
                let row = Row {
                    rowid,
                    idx,
                    len: *len,
                    said,
                };
                Some((rowid, row))
            })
            .collect()
    }
}

/// The file `db` is, as device and inode: a growing database stays the same one.
fn identity(db: &Path) -> Option<(u64, u64)> {
    let file = Probe::default().file_id(db)??;
    Some((file.dev, file.ino))
}

fn kept_row(db: &Path) -> crate::SessionRef {
    crate::SessionRef::new(String::new(), crate::Harness::Antigravity, db)
}

fn kept_models(db: &Path) -> Option<KeptModels> {
    let conn = crate::catalog::open_db()?;
    Some(crate::source::record_in::<KeptModels>(&conn, KeptModels::TAG, &kept_row(db))?.payload)
}

/// Keep `kept`, unless another file took the database's place. A busy catalog is not waited for.
fn keep_models(db: &Path, file: Option<(u64, u64)>, kept: KeptModels) {
    if crate::env::frozen() || identity(db) != file {
        return;
    }
    let Some(conn) = crate::catalog::open_db() else {
        return;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    // The payload says which file and rows it was read from, so the record needs no baseline.
    let none = Baseline {
        primary: None,
        stamp: None,
        rows: None,
    };
    crate::source::replace_in(&conn, KeptModels::TAG, &kept_row(db), &Record::new(none, kept));
}

fn text(file: &File, field: wire::Field) -> Option<String> {
    field.string(file, TEXT).ok().filter(|text| !text.is_empty())
}
fn trimmed(file: &File, field: wire::Field) -> Option<String> {
    let text = text(file, field)?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}
fn location(text: &str) -> PathBuf {
    file_uri_to_path(text).unwrap_or_else(|| PathBuf::from(text))
}
fn parse_timestamp(file: &File, field: wire::Field) -> Option<DateTime<Utc>> {
    let timestamp = field.message(file).ok()?;
    let seconds = timestamp
        .last(1)
        .and_then(|f| f.u64())
        .and_then(|s| i64::try_from(s).ok())
        .filter(|s| *s > 0)?;
    let nanos = timestamp
        .last(2)
        .and_then(|f| f.u64())
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n < 1_000_000_000)
        .unwrap_or(0);
    DateTime::from_timestamp(seconds, nanos)
}
fn parse_workspace(
    file: &File,
    field: wire::Field,
    cwd: &mut Option<PathBuf>,
    git_root: &mut Option<PathBuf>,
    git_branch: &mut Option<String>,
) {
    let Ok(workspace) = field.message(file) else {
        return;
    };
    for part in workspace.fields() {
        let Some(value) = trimmed(file, *part) else {
            continue;
        };
        match part.number {
            1 if cwd.is_none() => *cwd = Some(location(&value)),
            2 if git_root.is_none() => *git_root = Some(location(&value)),
            4 if git_branch.is_none() => *git_branch = Some(value),
            _ => {}
        }
    }
}

/// Fields are applied in wire order: the first workspace, git root and branch stand.
fn trajectory(file: &File, message: &Proto, out: &mut Meta) {
    for field in message.fields() {
        match field.number {
            1 => parse_workspace(file, *field, &mut out.cwd, &mut out.git_root, &mut out.git_branch),
            2 => {
                if let Some(ts) = parse_timestamp(file, *field) {
                    out.created_at = Some(ts);
                }
            }
            5 => out.parent_id = text(file, *field).or(out.parent_id.take()),
            6 => out.root_id = text(file, *field).or(out.root_id.take()),
            7 if out.cwd.is_none() => out.cwd = text(file, *field).and_then(|uri| file_uri_to_path(&uri)),
            8 => {
                let Ok(spec) = field.message(file) else {
                    continue;
                };
                for part in spec.fields() {
                    match (part.number, text(file, *part)) {
                        (1, Some(value)) => out.agent_type = Some(value),
                        (2, Some(value)) => out.agent_role = Some(value),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
}

fn raw_summary(file: &File, message: &Proto, out: &mut RawSummary) {
    for field in message.fields() {
        match field.number {
            1 => out.summary = trimmed(file, *field).or(out.summary.take()),
            7 => {
                if let Some(ts) = parse_timestamp(file, *field) {
                    out.created_at = Some(ts);
                }
            }
            9 => parse_workspace(file, *field, &mut out.cwd, &mut out.git_root, &mut out.git_branch),
            15 => {
                let Ok(ann) = field.message(file) else {
                    continue;
                };
                for part in ann.fields() {
                    match part.number {
                        1 => {
                            if let Some(val) = text(file, *part).filter(|s| !s.trim().is_empty()) {
                                out.annotations.title = Some(val);
                            }
                        }
                        3 => {
                            if let Some(tag) = trimmed(file, *part) {
                                out.annotations.tags.push(tag);
                            }
                        }
                        4 => {
                            if let Some(v) = part.u64() {
                                out.annotations.archived = Some(v != 0);
                            }
                        }
                        6 => {
                            if let Some(v) = part.u64() {
                                out.annotations.starred = Some(v != 0);
                            }
                        }
                        12 => {
                            if let Some(v) = part.u64() {
                                out.annotations.pinned = Some(v != 0);
                            }
                        }
                        14 => {
                            out.annotations.active_profile =
                                trimmed(file, *part).or(out.annotations.active_profile.take())
                        }
                        15 => out.annotations.group_id = trimmed(file, *part).or(out.annotations.group_id.take()),
                        _ => {}
                    }
                }
            }
            17 => {
                let Ok(traj) = field.message(file) else {
                    continue;
                };
                for part in traj.fields() {
                    match part.number {
                        1 => parse_workspace(file, *part, &mut out.cwd, &mut out.git_root, &mut out.git_branch),
                        2 if out.created_at.is_none() => out.created_at = parse_timestamp(file, *part),
                        5 => out.parent_id = trimmed(file, *part).or(out.parent_id.take()),
                        6 => out.root_id = trimmed(file, *part).or(out.root_id.take()),
                        7 if out.cwd.is_none() => {
                            out.cwd = text(file, *part).and_then(|uri| file_uri_to_path(&uri));
                        }
                        8 => {
                            let Ok(spec) = part.message(file) else {
                                continue;
                            };
                            for sp in spec.fields() {
                                match (sp.number, trimmed(file, *sp)) {
                                    (1, Some(val)) => out.agent_type = Some(val),
                                    (2, Some(val)) => out.agent_role = Some(val),
                                    _ => {}
                                }
                            }
                        }
                        18 => out.project_id = trimmed(file, *part).or(out.project_id.take()),
                        _ => {}
                    }
                }
            }
            23 => {
                if let Some(v) = field.u64() {
                    out.killed = Some(v != 0);
                }
            }
            24 => out.fork_parent_id = trimmed(file, *field).or(out.fork_parent_id.take()),
            _ => {}
        }
    }
}

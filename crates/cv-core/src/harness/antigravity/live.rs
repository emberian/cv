//! Antigravity's live stores: the run status of a conversation (`conversation_summaries.db`), the
//! steps it has not finished (`conversations/<id>.db`), and the messages written for it and not yet
//! delivered (`messages/undelivered`).
//!
//! The run status is what its `ConversationService` reports as `runState` (idle, running,
//! cancelling: `builtin/skills/conversations`). `not_fully_idle` is kept under its own name: what
//! makes a conversation so is not documented.

use super::BrainLoc;
use crate::affordance::{Affordance, Item, Kind};
use crate::harness::store::sqlite;
use crate::harness::{side_entries, ts_from_value};
use crate::ir::SessionRef;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension as _};
use std::path::{Path, PathBuf};

const SUMMARIES: &str = "conversation_summaries.db";
/// The unfinished steps shown, newest first.
const STEPS: usize = 8;

fn with_summaries<T: Default>(app: &Path, read: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
    let db = app.join(SUMMARIES);
    if !db.exists() {
        return Ok(T::default());
    }
    sqlite::open_ro(&db)?
        .read_snapshot(|conn, _| {
            if !sqlite::holds_table(conn, "conversation_summaries")? {
                return Ok(T::default());
            }
            let columns = sqlite::columns(conn, "conversation_summaries");
            // Written since 1.5; before that a conversation's status was not kept.
            if !["status", "not_fully_idle", "killed", "last_modified_time"]
                .iter()
                .all(|name| columns.contains(*name))
            {
                return Ok(T::default());
            }
            Ok(read(conn)?)
        })
        .with_context(|| format!("reading {}", db.display()))
}

pub(super) fn affordances(r: &SessionRef) -> Result<Vec<Affordance>> {
    let Some(loc) = BrainLoc::from_transcript(&r.path) else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    rows.extend(run_status(&loc)?);
    rows.extend(undelivered(&loc.brain_dir.join(".system_generated/messages"))?);
    Ok(rows)
}

/// The conversations whose store says they run.
pub(super) fn sessions(roots: &[PathBuf]) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for app in roots {
        ids.extend(with_summaries(app, |conn| {
            let mut stmt = conn.prepare(
                "SELECT conversation_id FROM conversation_summaries \
                 WHERE NOT killed AND (not_fully_idle OR status NOT IN ('', 'CASCADE_RUN_STATUS_IDLE'))",
            )?;
            let ids = stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>();
            ids
        })?);
    }
    Ok(ids)
}

fn run_status(loc: &BrainLoc) -> Result<Option<Affordance>> {
    let found = with_summaries(&loc.app_data_dir, |conn| {
        conn.query_row(
            "SELECT status, not_fully_idle, killed, last_modified_time FROM conversation_summaries WHERE conversation_id = ?1",
            [&loc.id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?, row.get::<_, bool>(2)?, row.get::<_, String>(3)?)),
        )
        .optional()
    })?;
    let Some((status, not_fully_idle, killed, modified)) = found else {
        return Ok(None);
    };
    let word = status.strip_prefix("CASCADE_RUN_STATUS_").unwrap_or(&status);
    if word.is_empty() && !killed {
        return Ok(None);
    }
    let mut word = if killed {
        "killed".to_owned()
    } else {
        word.to_ascii_lowercase()
    };
    let idle = killed || (word == "idle" && !not_fully_idle);
    let steps = if idle { Vec::new() } else { unfinished(loc)? };
    // A running conversation whose steps wait is waiting, by its own steps.
    if steps.iter().any(|step| step.status.as_deref() == Some("waiting")) {
        word = "waiting".into();
    }
    let summary = if not_fully_idle { "not_fully_idle is set" } else { "" };
    Ok(Some(Affordance {
        status: Some(word),
        as_of: super::parse_sqlite_ts(&modified),
        ..Affordance::store(
            Kind::Activity,
            "conversation_summaries.db#conversation_summaries",
            summary,
            steps,
        )
    }))
}

fn unfinished(loc: &BrainLoc) -> Result<Vec<Item>> {
    let db = loc.app_data_dir.join("conversations").join(format!("{}.db", loc.id));
    if !db.exists() {
        return Ok(Vec::new());
    }
    let steps = super::native::unfinished_steps(&db, STEPS).with_context(|| format!("reading {}", db.display()))?;
    Ok(steps
        .into_iter()
        .map(|(index, kind, status)| Item {
            content: format!("step {index}: {}", kind.to_ascii_lowercase()),
            status: Some(status.to_ascii_lowercase()),
        })
        .collect())
}

/// `undelivered/<id>` marks the message `<id>.json` as not yet given to the agent.
fn undelivered(messages: &Path) -> Result<Option<Affordance>> {
    let mut waiting = Vec::new();
    for entry in side_entries(&messages.join("undelivered"))? {
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let Some(message) = crate::affordance::side_json(&messages.join(format!("{id}.json")))? else {
            continue;
        };
        let text = message["content"].as_str().unwrap_or("(no text)").to_owned();
        waiting.push((ts_from_value(&message["timestamp"]), text));
    }
    if waiting.is_empty() {
        return Ok(None);
    }
    waiting.sort();
    Ok(Some(Affordance {
        timestamp: waiting[0].0,
        as_of: waiting.last().and_then(|w| w.0),
        ..Affordance::store(
            Kind::Queued,
            "messages/undelivered",
            format!("{} waiting, oldest first", waiting.len()),
            waiting
                .into_iter()
                .map(|(_, content)| Item { content, status: None })
                .collect(),
        )
    }))
}

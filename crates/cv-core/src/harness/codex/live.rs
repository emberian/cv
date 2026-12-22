//! Codex's live stores: the goal a thread pursues (`goals_1.sqlite`), the messages queued for it
//! (`queue_1.sqlite`), the desktop app's automations that wake it (`sqlite/codex.db`), what the memory pipeline kept of it (`memories_1.sqlite`), and whether its
//! last turn is still running, which the end of its rollout says.
//!
//! Field meanings from codex-rs `state/src/runtime/{goals,queued_items,memories}.rs` and
//! `ext/goal/src/runtime.rs` (2026-08-13), against the tables 0.179.0 writes.

use crate::affordance::{Affordance, Item, Kind};
use crate::harness::store::sqlite;
use crate::harness::{ts_from_epoch, ts_from_value};
use crate::ir::SessionRef;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension as _};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

const GOALS: &str = "goals_1.sqlite";
const QUEUE: &str = "queue_1.sqlite";
const MEMORIES: &str = "memories_1.sqlite";
const APP: &str = "sqlite/codex.db";

/// The Codex home a rollout lies in.
fn home(rollout: &Path) -> Option<&Path> {
    rollout
        .ancestors()
        .find(|a| {
            a.file_name()
                .is_some_and(|n| n == "sessions" || n == "archived_sessions")
        })?
        .parent()
}

/// `read` over `home/file` when the file is there and holds `table`.
fn with_table<T: Default>(
    home: &Path,
    file: &str,
    table: &str,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> Result<T> {
    let db = home.join(file);
    if !db.exists() {
        return Ok(T::default());
    }
    sqlite::open_ro(&db)?
        .read_snapshot(|conn, _| {
            if !sqlite::holds_table(conn, table)? {
                return Ok(T::default());
            }
            Ok(read(conn)?)
        })
        .with_context(|| format!("reading {}", db.display()))
}

pub(super) fn affordances(r: &SessionRef) -> Result<Vec<Affordance>> {
    let mut rows = Vec::new();
    rows.extend(turn(&r.path)?);
    let Some(home) = home(&r.path) else { return Ok(rows) };
    rows.extend(with_table(home, GOALS, "thread_goals", |conn| goal(conn, &r.id))?);
    rows.extend(with_table(home, QUEUE, "queued_items", |conn| queued(conn, &r.id))?);
    rows.extend(with_table(home, APP, "automations", |conn| automations(conn, &r.id))?);
    rows.extend(with_table(home, MEMORIES, "stage1_outputs", |conn| {
        memory(conn, &r.id)
    })?);
    Ok(rows)
}

/// The threads with an active goal or a queued message, over the homes of `roots`.
pub(super) fn sessions(roots: &[PathBuf]) -> Result<Vec<String>> {
    let homes: std::collections::BTreeSet<&Path> = roots.iter().filter_map(|root| root.parent()).collect();
    let mut ids = Vec::new();
    for home in homes {
        ids.extend(with_table(home, GOALS, "thread_goals", |conn| {
            list(conn, "SELECT thread_id FROM thread_goals WHERE status = 'active'")
        })?);
        ids.extend(with_table(home, QUEUE, "queued_items", |conn| {
            list(conn, "SELECT DISTINCT thread_id FROM queued_items")
        })?);
        ids.extend(with_table(home, APP, "automations", |conn| {
            if !sqlite::columns(conn, "automations").contains("target_thread_id") {
                return Ok(Vec::new());
            }
            list(
                conn,
                "SELECT target_thread_id FROM automations WHERE status = 'ACTIVE' AND target_thread_id IS NOT NULL",
            )
        })?);
    }
    Ok(ids)
}

fn list(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<String>> {
    conn.prepare(sql)?.query_map([], |row| row.get(0))?.collect()
}

fn goal(conn: &Connection, thread: &str) -> rusqlite::Result<Option<Affordance>> {
    // A deferred goal does not continue on its own: Codex waits for the next turn someone starts.
    let deferred = if sqlite::holds_table(conn, "thread_goal_continuation_deferrals")? {
        "EXISTS(SELECT 1 FROM thread_goal_continuation_deferrals d WHERE d.thread_id = g.thread_id)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT objective, status, token_budget, tokens_used, time_used_seconds, created_at_ms, updated_at_ms, {deferred} \
         FROM thread_goals g WHERE thread_id = ?1"
    );
    conn.query_row(&sql, [thread], |row| {
        let objective: String = row.get(0)?;
        let status: String = row.get(1)?;
        let budget: Option<i64> = row.get(2)?;
        let (tokens, seconds): (i64, i64) = (row.get(3)?, row.get(4)?);
        let mut summary = match budget {
            Some(budget) => format!("{tokens} of {budget} tokens used"),
            None => format!("{tokens} tokens used, no budget"),
        };
        summary.push_str(&format!(" · {}m of turns", seconds / 60));
        if row.get(7)? {
            summary.push_str(" · continues only after the next turn someone starts");
        }
        let items = vec![Item {
            content: objective,
            status: Some(status.clone()),
        }];
        Ok(Affordance {
            status: Some(status),
            timestamp: ts_from_epoch(row.get::<_, i64>(5)?),
            as_of: ts_from_epoch(row.get::<_, i64>(6)?),
            ..Affordance::store(Kind::Goal, "goals_1.sqlite#thread_goals", summary, items)
        })
    })
    .optional()
}

fn queued(conn: &Connection, thread: &str) -> rusqlite::Result<Option<Affordance>> {
    let mut stmt = conn.prepare(
        "SELECT payload_json, created_at_ms, updated_at_ms FROM queued_items WHERE thread_id = ?1 ORDER BY queue_order",
    )?;
    let found = stmt
        .query_map([thread], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if found.is_empty() {
        return Ok(None);
    }
    let items = found
        .iter()
        .map(|(payload, _, _)| Item {
            content: input_text(payload),
            status: None,
        })
        .collect();
    Ok(Some(Affordance {
        timestamp: found.iter().map(|f| f.1).min().and_then(ts_from_epoch),
        as_of: found.iter().map(|f| f.2).max().and_then(ts_from_epoch),
        ..Affordance::store(
            Kind::Queued,
            "queue_1.sqlite#queued_items",
            format!("{} waiting, next first", found.len()),
            items,
        )
    }))
}

/// The automations that wake this thread: when they fire next, and the prompt they send.
fn automations(conn: &Connection, thread: &str) -> rusqlite::Result<Vec<Affordance>> {
    // Written since automations could target a thread instead of starting one.
    if !sqlite::columns(conn, "automations").contains("target_thread_id") {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT name, prompt, status, rrule, next_run_at, created_at, updated_at FROM automations \
         WHERE target_thread_id = ?1 ORDER BY id",
    )?;
    let rows = stmt.query_map([thread], |row| {
        let (name, rule): (String, String) = (row.get(0)?, row.get(3)?);
        let next = row.get::<_, Option<i64>>(4)?.and_then(ts_from_epoch);
        let next = next.map(|t| format!(" · next {}", t.format("%Y-%m-%d %H:%M UTC")));
        let items = vec![Item {
            content: row.get(1)?,
            status: None,
        }];
        Ok(Affordance {
            status: Some(row.get::<_, String>(2)?.to_ascii_lowercase()),
            timestamp: ts_from_epoch(row.get::<_, i64>(5)?),
            as_of: ts_from_epoch(row.get::<_, i64>(6)?),
            ..Affordance::store(
                Kind::Schedule,
                "sqlite/codex.db#automations",
                format!("{name} · {rule}{}", next.unwrap_or_default()),
                items,
            )
        })
    })?;
    rows.collect()
}

/// The words of a queued `TurnInput::UserInput`, with what is not words named by its type.
fn input_text(payload: &str) -> String {
    let input: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
    let Some(content) = input.pointer("/UserInput/content").and_then(|c| c.as_array()) else {
        return "(a queued payload cv does not know the shape of)".to_owned();
    };
    let parts: Vec<_> = content
        .iter()
        .map(|part| match (part["type"].as_str(), part["text"].as_str()) {
            (Some("text"), Some(text)) => text.to_owned(),
            (kind, _) => format!("[{}]", kind.unwrap_or("untyped input")),
        })
        .collect();
    parts.join("\n")
}

fn memory(conn: &Connection, thread: &str) -> rusqlite::Result<Option<Affordance>> {
    conn.query_row(
        "SELECT rollout_summary, raw_memory, source_updated_at, generated_at FROM stage1_outputs WHERE thread_id = ?1",
        [thread],
        |row| {
            let item = |of: &str, text: String| Item {
                content: text,
                status: Some(of.to_owned()),
            };
            let items = vec![item("summary", row.get(0)?), item("memory", row.get(1)?)];
            Ok(Affordance {
                timestamp: ts_from_epoch(row.get::<_, i64>(2)?),
                as_of: ts_from_epoch(row.get::<_, i64>(3)?),
                ..Affordance::store(
                    Kind::Memory,
                    "memories_1.sqlite#stage1_outputs",
                    "what a model kept of this thread for later ones",
                    items,
                )
            })
        },
    )
    .optional()
}

/// How far back from the end of a rollout its last turn boundary is looked for. A finished turn's
/// lay within 206 KB of the end in 300 recent rollouts; a running turn's can be as far back as the
/// turn is long.
const TAILS: [u64; 3] = [256 << 10, 4 << 20, 32 << 20];

/// The last turn, from the last `task_started`, `task_complete` or `turn_aborted` of a plain
/// rollout. Codex writes no more after its process dies, so `running` comes with the time the
/// rollout was last written.
fn turn(rollout: &Path) -> Result<Option<Affordance>> {
    if !super::is_plain_rollout(rollout) {
        return Ok(None);
    }
    let mut file = match std::fs::File::open(rollout) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", rollout.display())),
    };
    let meta = file.metadata()?;
    let written = meta.modified().ok().map(DateTime::<Utc>::from);
    let row = |status: &str, since, summary: &str| {
        Some(Affordance {
            status: Some(status.to_owned()),
            timestamp: since,
            as_of: written,
            ..Affordance::store(Kind::Activity, "rollout", summary, Vec::new())
        })
    };
    for tail in TAILS {
        let from = meta.len().saturating_sub(tail);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        (&mut file).take(meta.len() - from).read_to_end(&mut bytes)?;
        let mut lines = bytes.split(|b| *b == b'\n');
        if from > 0 {
            lines.next();
        }
        if let Some((status, at)) = lines.rev().find_map(boundary) {
            let summary = match status {
                "running" => "in a turn",
                "aborted" => "its last turn was interrupted",
                _ => "its last turn is over",
            };
            return Ok(row(status, at, summary));
        }
        if from == 0 {
            return Ok(None);
        }
    }
    Ok(row(
        "running",
        None,
        "in a turn longer than cv looks back for its start",
    ))
}

/// The turn boundary a rollout line records, if it is one.
fn boundary(line: &[u8]) -> Option<(&'static str, Option<DateTime<Utc>>)> {
    // The type comes first in the payload: a quoted copy inside a message lies further in.
    let head = &line[..line.len().min(400)];
    let status = [
        ("task_started", "running"),
        ("task_complete", "complete"),
        ("turn_aborted", "aborted"),
    ]
    .into_iter()
    .find(|(kind, _)| memchr::memmem::find(head, format!("\"{kind}\"").as_bytes()).is_some())?;
    let record: serde_json::Value = serde_json::from_slice(line).ok()?;
    (record["type"] == "event_msg" && record["payload"]["type"] == status.0)
        .then(|| (status.1, ts_from_value(&record["timestamp"])))
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: &str = r#"{"timestamp":"2026-12-01T10:00:00Z","type":"event_msg","payload":{"type":"task_started"}}"#;
    const END: &str = r#"{"timestamp":"2026-12-01T10:09:00Z","type":"event_msg","payload":{"type":"task_complete"}}"#;

    /// A turn that wrote more than one tail is found where it began, and a boundary quoted in a
    /// message or cut by the window is not one.
    #[test]
    fn the_last_turn_is_found_behind_a_long_turn() {
        let world = crate::test_world("codex-live-turn");
        let path = world.base.join("rollout-x.jsonl");
        let quoted = serde_json::json!({"timestamp": "2026-12-01T10:05:00Z", "type": "response_item",
            "payload": {"type": "message", "text": END}});
        let state = |body: &str| {
            std::fs::write(&path, body).unwrap();
            turn(&path).unwrap().map(|row| (row.status.unwrap(), row.timestamp))
        };
        let began = crate::harness::parse_ts("2026-12-01T10:00:00Z");
        let long = format!("{END}\n{START}\n{}", format!("{quoted}\n").repeat(3_000));
        assert!(long.len() as u64 > TAILS[0]);
        assert_eq!(state(&long), Some(("running".into(), began)));
        let over = format!("{long}{END}\n");
        assert_eq!(
            state(&over),
            Some(("complete".into(), crate::harness::parse_ts("2026-12-01T10:09:00Z")))
        );
        assert_eq!(
            state(&format!("{quoted}\n")),
            None,
            "a rollout with no turn says nothing"
        );
        // The writer is in the middle of its next line.
        assert_eq!(
            state(&format!("{START}\n{}", &END[..60])),
            Some(("running".into(), began))
        );
    }

    #[test]
    fn a_home_without_these_databases_says_nothing() {
        let world = crate::test_world("codex-live-none");
        let path = world.base.join("sessions/2026/rollout-y.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        let r = SessionRef::new("y", crate::Harness::Codex, &path);
        assert!(affordances(&r).unwrap().is_empty());
        std::fs::write(world.base.join(QUEUE), "not a database at all, yet it is there").unwrap();
        assert!(
            affordances(&r).is_err(),
            "a store that cannot be read is not an empty one"
        );
    }
}

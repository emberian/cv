//! Synthetic live stores of three harnesses, in the shapes Codex 0.179.0, Claude Code 2.1.354 and
//! Antigravity 1.6.1 write.

use cv_testkit::{jsonl, World};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

/// In every text only a live store holds.
pub const CANARY: &str = "quokka-7f3e-live";

pub const WORKING: &str = "01a30000-0000-7000-8000-000000000001";
pub const RESTING: &str = "01a30000-0000-7000-8000-000000000002";
pub const PAUSED: &str = "01a30000-0000-7000-8000-000000000003";
pub const CLAUDE: &str = "c0000000-0000-4000-8000-000000000001";
pub const AGY_WAITS: &str = "a0000000-0000-4000-8000-000000000001";
pub const AGY_WORKS: &str = "a0000000-0000-4000-8000-000000000002";
pub const AGY_IDLE: &str = "a0000000-0000-4000-8000-000000000003";

pub fn plant(w: &World) {
    codex(&w.home.join(".codex"));
    claude(w);
    antigravity(&w.home.join(".gemini/antigravity-cli"));
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// 2026-12-01T10:00:00Z plus `minutes`, in milliseconds.
fn ms(minutes: i64) -> i64 {
    1_796_119_200_000 + minutes * 60_000
}

fn rollout(home: &Path, id: &str, end: &[&str]) {
    let at = "2026-12-01T10:00:01.000Z";
    let event = |kind: &str| json!({"timestamp": at, "type": "event_msg", "payload": {"type": kind, "turn_id": "t1"}});
    let mut lines = vec![
        json!({"timestamp": at, "type": "session_meta", "payload": {"id": id, "cwd": "/work/proj", "cli_version": "0.179.0"}}),
        event("task_started"),
        // A quoted boundary inside a message is not one.
        json!({"timestamp": at, "type": "response_item", "payload": {"type": "message", "role": "user",
            "content": [{"type": "input_text", "text": "what does {\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}} mean?"}]}}),
    ];
    lines.extend(end.iter().map(|kind| event(kind)));
    write(
        &home.join(format!("sessions/2026/12/01/rollout-2026-12-01T10-00-00-{id}.jsonl")),
        &jsonl(&lines),
    );
}

fn codex(home: &Path) {
    rollout(home, WORKING, &[]);
    rollout(home, RESTING, &["task_complete"]);
    rollout(home, PAUSED, &["turn_aborted"]);
    let goals = Connection::open(home.join("goals_1.sqlite")).unwrap();
    goals
        .execute_batch(
            "CREATE TABLE thread_goals (thread_id TEXT PRIMARY KEY NOT NULL, goal_id TEXT NOT NULL, objective TEXT NOT NULL,
               status TEXT NOT NULL, token_budget INTEGER, tokens_used INTEGER NOT NULL DEFAULT 0,
               time_used_seconds INTEGER NOT NULL DEFAULT 0, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
             CREATE TABLE thread_goal_continuation_deferrals (thread_id TEXT PRIMARY KEY NOT NULL);",
        )
        .unwrap();
    for (id, objective, status) in [
        (WORKING, "port the parser", "active"),
        (PAUSED, "an older aim", "paused"),
    ] {
        goals
            .execute(
                "INSERT INTO thread_goals VALUES (?1, 'g', ?2, ?3, 5000, 1200, 180, ?4, ?5)",
                rusqlite::params![id, format!("{objective} {CANARY}"), status, ms(0), ms(5)],
            )
            .unwrap();
    }
    goals
        .execute("INSERT INTO thread_goal_continuation_deferrals VALUES (?1)", [WORKING])
        .unwrap();

    let queue = Connection::open(home.join("queue_1.sqlite")).unwrap();
    queue
        .execute_batch(
            "CREATE TABLE queued_items (id TEXT PRIMARY KEY NOT NULL, thread_id TEXT NOT NULL, payload_json TEXT NOT NULL,
               queue_order INTEGER NOT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);",
        )
        .unwrap();
    let words = json!({"UserInput": {"content": [{"type": "text", "text": format!("then the printer {CANARY}"), "text_elements": []},
        {"type": "local_image", "path": "/tmp/x.png"}], "client_id": null}});
    for (id, thread, payload, order) in [
        ("q2", WORKING, json!({"Unheard": 1}), 1),
        ("q1", WORKING, words.clone(), 0),
        ("q3", RESTING, words, 0),
    ] {
        queue
            .execute(
                "INSERT INTO queued_items VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                rusqlite::params![id, thread, payload.to_string(), order, ms(3)],
            )
            .unwrap();
    }

    fs::create_dir_all(home.join("sqlite")).unwrap();
    let app = Connection::open(home.join("sqlite/codex.db")).unwrap();
    app.execute_batch(
        "CREATE TABLE automations (id TEXT PRIMARY KEY, name TEXT NOT NULL, prompt TEXT NOT NULL, status TEXT NOT NULL,
           next_run_at INTEGER, rrule TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, target_thread_id TEXT);",
    )
    .unwrap();
    for (id, status, thread) in [("a", "PAUSED", Some(PAUSED)), ("b", "ACTIVE", None)] {
        app.execute(
            "INSERT INTO automations VALUES (?1, 'nightly', ?2, ?3, ?4, 'FREQ=DAILY', ?4, ?4, ?5)",
            rusqlite::params![id, format!("look again {CANARY}"), status, ms(0), thread],
        )
        .unwrap();
    }

    let memories = Connection::open(home.join("memories_1.sqlite")).unwrap();
    memories
        .execute_batch(
            "CREATE TABLE stage1_outputs (thread_id TEXT PRIMARY KEY, source_updated_at INTEGER NOT NULL, raw_memory TEXT NOT NULL,
               rollout_summary TEXT NOT NULL, rollout_slug TEXT, generated_at INTEGER NOT NULL);",
        )
        .unwrap();
    memories
        .execute(
            "INSERT INTO stage1_outputs VALUES (?1, ?2, ?3, ?4, NULL, ?2)",
            rusqlite::params![
                WORKING,
                ms(9) / 1000,
                format!("raw {CANARY}"),
                format!("summary {CANARY}")
            ],
        )
        .unwrap();
}

fn claude(w: &World) {
    let ts = cv_testkit::now_rfc3339();
    w.write_session(
        CLAUDE,
        &[
            json!({"type": "user", "uuid": "u1", "sessionId": CLAUDE, "timestamp": ts, "cwd": "/work/proj",
            "message": {"role": "user", "content": "carry on"}}),
        ],
    );
    let config = w.home.join(".claude");
    // No process has this pid, so the file outlived its process.
    let process = json!({"pid": 999_999_999, "sessionId": CLAUDE, "procStart": "Tue Dec  1 10:00:00 2026",
        "status": "busy", "statusUpdatedAt": ms(1), "updatedAt": ms(2)});
    write(&config.join("sessions/999999999.json"), &process.to_string());
    write(&config.join("sessions/999999999.abc.key"), "KEY-SECRET");
    write(&config.join("jobs/pins.json"), "[]");
    let job = json!({"state": "blocked", "detail": "waiting", "needs": format!("an answer {CANARY}"),
        "intent": format!("tidy up {CANARY}"), "sessionId": CLAUDE, "providerEnv": {"TOKEN": "PROVIDER-SECRET"},
        "createdAt": "2026-12-01T10:00:00.000Z", "updatedAt": "2026-12-01T10:01:00.000Z"});
    write(&config.join("jobs/ab12/state.json"), &job.to_string());
    write(&w.proj.join("memory/MEMORY.md"), &format!("- {CANARY}"));
}

fn antigravity(app: &Path) {
    fs::create_dir_all(app.join("conversations")).unwrap();
    let summaries = Connection::open(app.join("conversation_summaries.db")).unwrap();
    summaries
        .execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id text, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '',
               last_modified_time datetime NOT NULL, workspace_uris text NOT NULL DEFAULT '[]', status text NOT NULL DEFAULT '',
               not_fully_idle numeric NOT NULL DEFAULT false, killed numeric NOT NULL DEFAULT false, PRIMARY KEY (conversation_id));",
        )
        .unwrap();
    for (id, status, busy, last) in [
        (AGY_WAITS, "CASCADE_RUN_STATUS_RUNNING", true, 9),
        (AGY_WORKS, "CASCADE_RUN_STATUS_RUNNING", true, 2),
        (AGY_IDLE, "CASCADE_RUN_STATUS_IDLE", false, 3),
    ] {
        let at = "2026-12-01 10:00:00+00:00";
        summaries
            .execute(
                "INSERT INTO conversation_summaries(conversation_id, last_modified_time, status, not_fully_idle) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, at, status, busy],
            )
            .unwrap();
        let steps = Connection::open(app.join(format!("conversations/{id}.db"))).unwrap();
        steps
            .execute_batch("CREATE TABLE steps (idx integer PRIMARY KEY, step_type integer NOT NULL DEFAULT 0, status integer NOT NULL DEFAULT 0);")
            .unwrap();
        // CortexStepType RUN_COMMAND; status 3 is DONE.
        for (idx, status) in [(0, 3), (1, last)] {
            steps
                .execute("INSERT INTO steps VALUES (?1, 21, ?2)", [idx, status])
                .unwrap();
        }
        let ts = cv_testkit::now_rfc3339();
        let brain = app.join(format!("brain/{id}/.system_generated"));
        let log = [
            json!({"step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE", "created_at": ts,
                "content": "<USER_REQUEST>\nlook around\n</USER_REQUEST>"}),
            json!({"step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": ts, "content": "looking"}),
        ];
        write(&brain.join("logs/transcript_full.jsonl"), &jsonl(&log));
        if id == AGY_IDLE {
            let note: Value =
                json!({"id": "m1", "content": format!("a note {CANARY}"), "timestamp": "2026-12-01T10:02:00Z"});
            write(&brain.join("messages/m1.json"), &note.to_string());
            write(&brain.join("messages/undelivered/m1"), "");
            write(
                &brain.join("messages/m0.json"),
                r#"{"id":"m0","content":"already delivered"}"#,
            );
        }
    }
}

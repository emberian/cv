//! What sessions are doing now (`cv ls --now`, `show --kind now`), read from synthetic live stores
//! of Codex, Claude Code and Antigravity, and the promise that goes with it: those rows are read
//! when someone looks, and reach nothing that leaves the machine or that cv keeps.

#[path = "common/live.rs"]
mod live;

use cv_core::packs::{PayloadAddr, SealedPack};
use cv_core::state::StateStore;
use cv_testkit::World;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use live::CANARY;

fn now_rows(w: &World, args: &[&str]) -> Vec<Value> {
    let (out, _) = w.cv_ok(args);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}\n{out}"))
}

/// Every file under `root`, by path and bytes.
fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.is_file() {
                found.insert(path.clone(), fs::read(path).unwrap());
            }
        }
    }
    found
}

#[test]
fn codex_threads_say_what_they_do_and_what_is_queued() {
    let w = World::new("live-codex");
    live::plant(&w);
    let rows = now_rows(&w, &["ls", "--now", "--harness", "codex", "--json"]);
    let ids: Vec<_> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(
        ids.len(),
        2,
        "the finished thread with a paused goal is not under way: {ids:?}"
    );

    let working = rows.iter().find(|r| r["id"] == live::WORKING).unwrap();
    let of = |kind: &str| {
        working["now"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["kind"] == kind)
            .unwrap()
    };
    assert_eq!(of("activity")["status"], "running");
    assert_eq!(of("activity")["timestamp"], "2026-12-01T10:00:01Z");
    assert!(
        of("activity")["as_of"].is_string(),
        "a running turn comes with when the rollout was last written"
    );
    assert_eq!(of("goal")["status"], "active");
    assert_eq!(of("goal")["items"][0]["content"], format!("port the parser {CANARY}"));
    assert_eq!(of("goal")["as_of"], "2026-12-01T10:05:00Z");
    assert!(of("goal")["summary"]
        .as_str()
        .unwrap()
        .contains("next turn someone starts"));
    let queued: Vec<_> = of("queued")["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["content"].clone())
        .collect();
    assert_eq!(
        queued,
        [
            json!(format!("then the printer {CANARY}\n[local_image]")),
            json!("(a queued payload cv does not know the shape of)")
        ],
        "in queue order, whatever order the rows were written in"
    );

    // A thread at rest is under way when a message waits for it, and says it is at rest.
    let resting = rows.iter().find(|r| r["id"] == live::RESTING).unwrap();
    let states: Vec<_> = resting["now"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (&r["kind"], &r["status"]))
        .collect();
    assert_eq!(
        states,
        [
            (&json!("activity"), &json!("complete")),
            (&json!("queued"), &Value::Null)
        ]
    );

    // `show` of the paused one tells what it last said, and that nothing is open.
    let rows = now_rows(&w, &["show", live::PAUSED, "--kind", "now", "--json"]);
    let states: Vec<_> = rows.iter().map(|r| r["status"].as_str().unwrap()).collect();
    assert_eq!(states, ["aborted", "paused", "paused"]);
    assert_eq!(rows[2]["summary"], "nightly · FREQ=DAILY · next 2026-12-01 10:00 UTC");
    let (text, _) = w.cv_ok(&["show", live::PAUSED]);
    assert!(!text.contains("── now ──"), "{text}");
    let (text, _) = w.cv_ok(&["show", live::WORKING]);
    let (transcript, now) = text
        .split_once("── now ──")
        .expect("what is open follows the transcript");
    assert!(!transcript.contains(CANARY), "{transcript}");
    assert!(now.contains("goal [active]") && now.contains("queued"), "{now}");

    let memory = now_rows(&w, &["show", live::WORKING, "--kind", "memory", "--json"]);
    assert_eq!(memory[0]["items"][1]["content"], format!("raw {CANARY}"));
}

#[test]
fn claude_processes_and_jobs_are_read_and_their_secrets_are_not() {
    let w = World::new("live-claude");
    live::plant(&w);
    let rows = now_rows(&w, &["show", live::CLAUDE, "--kind", "now", "--json"]);
    let states: Vec<_> = rows
        .iter()
        .map(|r| (r["tool"].as_str().unwrap(), r["status"].as_str().unwrap()))
        .collect();
    assert_eq!(
        states,
        [
            ("sessions/999999999.json", "ended"),
            ("jobs/ab12/state.json", "blocked")
        ],
        "a process that is gone is not busy, whatever its file says"
    );
    assert_eq!(rows[1]["summary"], format!("needs: an answer {CANARY} · waiting"));
    let (doctor, _) = w.cv_ok(&["doctor", live::CLAUDE, "--json"]);
    let doctor: Value = serde_json::from_str(&doctor).unwrap();
    assert_eq!(doctor["now"], json!([rows[1]]), "doctor shows what is open");
    fs::write(w.home.join(".claude/wishes_1.sqlite"), "").unwrap();
    let (stores, _) = w.cv_ok(&["doctor", "--store", "--json"]);
    let stores: Value = serde_json::from_str(&stores).unwrap();
    assert_eq!(
        stores["new_harness_stores"],
        json!(["claude: ~/.claude/wishes_1.sqlite"])
    );
    let all = serde_json::to_string(&rows).unwrap();
    assert!(!all.contains("PROVIDER-SECRET") && !all.contains("KEY-SECRET"), "{all}");
}

#[test]
fn antigravity_says_whether_a_conversation_works_or_waits() {
    let w = World::new("live-antigravity");
    live::plant(&w);
    let rows = now_rows(&w, &["ls", "--now", "--harness", "antigravity", "--json"]);
    let state = |id: &str| {
        let row = rows
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("{id} in {rows:#?}"));
        row["now"].clone()
    };
    let waits = state(live::AGY_WAITS);
    assert_eq!(waits[0]["status"], "waiting");
    assert_eq!(
        waits[0]["items"],
        json!([{"content": "step 1: run_command", "status": "waiting"}])
    );
    assert_eq!(state(live::AGY_WORKS)[0]["status"], "running");
    let idle = state(live::AGY_IDLE);
    assert_eq!(idle[0]["status"], "idle");
    assert_eq!(idle[1]["items"], json!([{"content": format!("a note {CANARY}")}]));
}

/// The rows of the live stores are in nothing cv writes: not a share, an export of any format, a
/// dataset, a pack, the archive, the index or the catalog. The one place they show is the reader's
/// own terminal, which the first assertion holds, or the rest would prove nothing.
#[test]
fn live_rows_leave_the_machine_by_no_path_and_are_kept_nowhere() {
    let w = World::new("live-private");
    live::plant(&w);
    let stores = contents(&w.home);
    let (seen, _) = w.cv_ok(&["ls", "--now", "--json"]);
    assert!(seen.matches(CANARY).count() >= 4, "every store was read: {seen}");
    for id in [live::WORKING, live::CLAUDE, live::AGY_WAITS] {
        w.cv_ok(&["show", id, "--kind", "affordances"]);
        w.cv_ok(&["show", id]);
    }

    let out = w.base.join("out");
    fs::create_dir_all(&out).unwrap();
    for id in [live::WORKING, live::CLAUDE, live::AGY_WAITS] {
        for format in ["md", "json"] {
            for raw in [&["--redact"][..], &[]] {
                let args = [&["export", id, "--format", format], raw].concat();
                let (text, _) = w.cv_ok(&args);
                assert!(!text.is_empty());
                assert!(!text.contains(CANARY), "{args:?} carries a live row");
            }
        }
        let page = out.join(format!("{id}.html"));
        w.cv_ok(&["share", id, "--no-redact", "--out", page.to_str().unwrap()]);
        let bundle = out.join(format!("{id}.cvbundle"));
        w.cv_ok(&["export", id, "--format", "bundle", "--file", bundle.to_str().unwrap()]);
        for args in [
            &["pack", id][..],
            &["show", id, "--json"],
            &["dataset", "--min-messages", "1"],
        ] {
            let (text, _) = w.cv_ok(args);
            assert!(!text.contains(CANARY), "{args:?} carries a live row");
        }
    }
    w.cv_ok(&["index"]);
    w.cv_ok(&["archive", "sync"]);
    let hits = |words: &str| w.cv(&["search", words, "--json"]).2.contains("\"id\"");
    assert!(hits("carry on"), "the index holds the conversations");
    assert!(!hits("quokka"), "and no live row");

    let store = StateStore::at_dir(&w.cv_home);
    let mut archived = 0;
    for manifest in store.list_pack_manifests().unwrap() {
        let pack = SealedPack::open(&w.cv_home.join("packs"), &manifest.pack_id).unwrap();
        for entry in manifest.index_meta["sessions"].as_array().unwrap() {
            let addr: PayloadAddr = serde_json::from_value(entry["addr"].clone()).unwrap();
            let payload = pack.read_payload(&addr).unwrap();
            assert!(!String::from_utf8_lossy(&payload).contains(CANARY), "{entry}");
            assert!(!entry.to_string().contains(CANARY), "{entry}");
            archived += 1;
        }
    }
    assert!(archived >= 3, "the sessions themselves were archived");
    for (path, bytes) in contents(&w.cv_home).into_iter().chain(contents(&out)) {
        let found = bytes.windows(CANARY.len()).any(|b| b == CANARY.as_bytes());
        assert!(!found, "{} holds a live row", path.display());
    }
    assert!(contents(&w.home) == stores, "no harness store was written");
}

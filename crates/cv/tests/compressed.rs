//! A Claude transcript compressed in place once it went cold (`<sid>.jsonl` -> `<sid>.jsonl.zst`,
//! sub-agents too) reads exactly as its plain twin: listed, indexed, searched and shown with the
//! same output, the plain file winning when both sit side by side.

use cv_testkit::{corpus, World};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

const AGENT: &str = "a0zst1";

/// The standard corpus plus one sub-agent of `alphasess` that alphasess spawned.
fn plant(w: &World) {
    corpus::standard(w);
    w.write_agent(
        "alphasess",
        AGENT,
        &json!({"agentType": "general-purpose", "description": "survey the zebrafish tanks"}),
        &[
            json!({"type": "user", "uuid": "s1", "parentUuid": null, "isSidechain": true, "agentId": AGENT,
                "sessionId": "alphasess", "timestamp": "2026-01-01T10:01:00Z", "cwd": "/work/proj",
                "message": {"role": "user", "content": "count the zebrafish tanks"}}),
            json!({"type": "assistant", "uuid": "s2", "parentUuid": "s1", "isSidechain": true, "agentId": AGENT,
                "sessionId": "alphasess", "timestamp": "2026-01-01T10:02:00Z", "cwd": "/work/proj",
                "message": {"role": "assistant", "model": "claude-test-1",
                    "content": [{"type": "text", "text": "eleven axolotl tanks"}]}}),
        ],
    );
}

/// Every `.jsonl` under `dir` replaced by its `.jsonl.zst`, mtime kept, as a cold-file
/// compressor leaves it.
fn compress_tree(dir: &Path) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            compress_tree(&path);
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            let bytes = fs::read(&path).unwrap();
            let mtime = fs::metadata(&path).unwrap().modified().unwrap();
            let zst = path.with_extension("jsonl.zst");
            fs::write(&zst, ruzstd::encoding::compress_to_vec(bytes.as_slice(), ruzstd::encoding::CompressionLevel::Fastest)).unwrap();
            fs::File::options().write(true).open(&zst).unwrap().set_modified(mtime).unwrap();
            fs::remove_file(&path).unwrap();
        }
    }
}

/// [`spelled`], without the pretty-printed lines that name the bytes on disk (`size_bytes`, `session_key`):
/// a compressed file is smaller, by design.
fn same(w: &World, out: &str) -> String {
    spelled(w, out)
        .lines()
        .filter(|l| !l.contains("\"size_bytes\": ") && !l.contains("\"session_key\": "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `out` with the world's base dir and the compressed suffix spelled the same in both twins.
fn spelled(w: &World, out: &str) -> String {
    out.replace(&w.base.display().to_string(), "<BASE>").replace(".jsonl.zst", ".jsonl")
}

/// `ls --json` rows without `size_bytes` (a compressed file is smaller, by design) or the
/// `session_key` that names the bytes on disk.
fn rows(w: &World, args: &[&str]) -> Vec<Value> {
    let (out, _) = w.cv_ok(args);
    let mut rows: Vec<Value> = serde_json::from_str(&spelled(w, out.trim())).expect("ls --json is JSON");
    for row in &mut rows {
        row.as_object_mut().unwrap().remove("size_bytes");
        row.as_object_mut().unwrap().remove("session_key");
    }
    rows
}

#[test]
fn a_compressed_claude_session_reads_as_its_plain_twin() {
    let plain = World::new("zst-plain");
    plant(&plain);
    let packed = World::new("zst-packed");
    plant(&packed);
    compress_tree(&packed.proj);
    assert!(packed.proj.join("alphasess.jsonl.zst").is_file());
    assert!(packed.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl.zst")).is_file());
    assert!(!packed.transcript("alphasess").exists());

    let listed = rows(&packed, &["ls", "--json"]);
    assert_eq!(listed.len(), 2, "both compressed sessions are listed: {listed:?}");
    assert_eq!(listed[0]["id"], "alphasess");
    assert_eq!(listed[0]["title"], "alpha adventures");
    assert_eq!(listed, rows(&plain, &["ls", "--json"]));

    for args in [
        &["show", "alphasess"][..],
        &["show", "alphasess", "--json"],
        &["show", "betasess", "--json"],
        &["cat", "alphasess", "t1"],
        &["events", "alphasess", "--json"],
        &["events", "alphasess", "--subagents", "--json"],
        &["show", "alphasess", "--subagents"],
        &["show", "alphasess", "--agent", AGENT, "--json"],
        &["search", "zebrafish", "--json"],
        &["index"],
        &["search", "zebrafish", "--json"],
        &["search", "axolotl", "--json"],
        &["--frozen", "search", "quokkas", "--json"],
    ] {
        let (want, _) = plain.cv_ok(args);
        let (got, _) = packed.cv_ok(args);
        assert_eq!(same(&packed, &got), same(&plain, &want), "cv {args:?}");
    }
    let (indexed, _) = packed.cv_ok(&["index"]);
    let (subs, _) = packed.cv_ok(&["show", "alphasess", "--subagents"]);
    assert!(subs.contains("survey the zebrafish tanks"), "{subs}");
    let (hits, _) = packed.cv_ok(&["--frozen", "search", "zebrafish"]);
    assert!(hits.contains("alphases"), "{hits}\n{indexed}");
}

/// A sub-agent is found by its own id, with no parent named, from the catalog's list of each
/// session's sub-agents: a compressed one, spawned directly or by a workflow run, as its plain twin.
#[test]
fn a_compressed_sub_agent_is_found_by_its_own_id() {
    const RUN_AGENT: &str = "a0zst2";
    let plant = |w: &World| {
        plant(w);
        let subs = w.proj.join("alphasess/subagents");
        let run = subs.join("workflows/wf_zst");
        fs::create_dir_all(&run).unwrap();
        let line = fs::read_to_string(subs.join(format!("agent-{AGENT}.jsonl"))).unwrap();
        fs::write(run.join(format!("agent-{RUN_AGENT}.jsonl")), line.replace(AGENT, RUN_AGENT)).unwrap();
    };
    let plain = World::new("zst-agent-plain");
    plant(&plain);
    let packed = World::new("zst-agent-packed");
    plant(&packed);
    compress_tree(&packed.proj);
    for agent in [AGENT, RUN_AGENT] {
        let id = format!("agent-{agent}");
        for args in [&["show", id.as_str()][..], &["show", agent, "--json"], &["--frozen", "show", agent]] {
            let (want, _) = plain.cv_ok(args);
            assert!(want.contains("eleven axolotl tanks"), "{want}");
            let (got, _) = packed.cv_ok(args);
            assert_eq!(same(&packed, &got), same(&plain, &want), "cv {args:?}");
        }
    }
}

#[test]
fn a_plain_transcript_beside_its_compressed_copy_is_the_one_listed() {
    let w = World::new("zst-both");
    plant(&w);
    let plain = fs::read(w.transcript("betasess")).unwrap();
    compress_tree(&w.proj);
    // A compressor that has written the .zst but not yet removed the original.
    fs::write(w.transcript("betasess"), plain).unwrap();
    let listed = rows(&w, &["ls", "--json"]);
    assert_eq!(listed.len(), 2, "one row per session: {listed:?}");
    let (out, _) = w.cv_ok(&["ls", "--json"]);
    let raw: Vec<Value> = serde_json::from_str(out.trim()).unwrap();
    let beta = raw.iter().find(|r| r["id"] == "betasess").expect("betasess listed");
    assert!(beta["path"].as_str().unwrap().ends_with("betasess.jsonl"), "{out}");
    let alpha = raw.iter().find(|r| r["id"] == "alphasess").expect("alphasess listed");
    assert!(alpha["path"].as_str().unwrap().ends_with("alphasess.jsonl.zst"), "{out}");
}

/// A matched session that cannot be read back is named, with why, in the error itself, not only
/// in a skip line before it (a hook that keeps the last line of stderr showed the bare refusal).
#[test]
fn a_pack_that_reads_back_nothing_names_each_session_and_why() {
    let w = World::new("zst-pack-gone");
    plant(&w);
    w.cv_ok(&["index"]);
    fs::remove_file(w.transcript("alphasess")).unwrap();
    let (_, err) = w.cv_fails(&["--frozen", "pack", "zebrafish migration"]);
    let refusal = err
        .lines()
        .find(|l| l.contains("none could be read back"))
        .unwrap_or_else(|| panic!("{err}"));
    assert!(
        refusal.contains("alphases (claude)") && refusal.contains("no longer on disk"),
        "{refusal}"
    );
}

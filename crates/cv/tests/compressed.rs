//! A Claude transcript compressed in place once it went cold (`<sid>.jsonl` -> `<sid>.jsonl.zst`,
//! sub-agents too) reads exactly as its plain twin: listed, indexed, searched and shown with the
//! same output, the plain file winning when both sit side by side.

use cv_testkit::{corpus, World};
use serde_json::{json, Value};
use std::collections::BTreeSet;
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

/// `<name>.jsonl` cut into a compressed first half and a plain rest of the last `rest` lines: what a
/// compressor leaves when the session was only idle, and its writer opens the name again and
/// appends to a new file.
fn split(plain: &Path, rest: usize) {
    let text = fs::read_to_string(plain).unwrap();
    let mtime = fs::metadata(plain).unwrap().modified().unwrap();
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let (packed, appended) = lines.split_at(lines.len() - rest);
    compressed(&plain.with_extension("jsonl.zst"), &packed.concat());
    fs::write(plain, appended.concat()).unwrap();
    fs::File::options().write(true).open(plain).unwrap().set_modified(mtime).unwrap();
}

fn compressed(zst: &Path, text: &str) {
    let level = ruzstd::encoding::CompressionLevel::Fastest;
    fs::write(zst, ruzstd::encoding::compress_to_vec(text.as_bytes(), level)).unwrap();
}

/// [`same`] without the hit scores: an index that still holds the replaced documents weighs words differently.
fn unscored(w: &World, out: &str) -> String {
    let out = same(w, out);
    out.lines().filter(|l| !l.contains("\"score\": ")).collect::<Vec<_>>().join("\n")
}

/// Every reading of a session and its sub-agent that a split could cut short.
const READINGS: &[&[&str]] = &[
    &["show", "alphasess"],
    &["show", "alphasess", "--json"],
    &["cat", "alphasess", "t1"],
    &["events", "alphasess", "--json"],
    &["events", "alphasess", "--subagents", "--json"],
    &["show", "alphasess", "--subagents"],
    &["show", "alphasess", "--agent", AGENT, "--json"],
    &["show", AGENT, "--json"],
    &["search", "zebrafish", "--json"],
    &["index"],
    &["search", "zebrafish", "--json"],
    &["search", "axolotl", "--json"],
    &["--frozen", "search", "quokkas", "--json"],
];

#[test]
fn a_transcript_split_into_a_compressed_half_and_a_plain_rest_is_one_session() {
    let whole = World::new("zst-split-whole");
    plant(&whole);
    let cut = World::new("zst-split-cut");
    plant(&cut);
    let agent = |w: &World| w.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl"));
    // Read and indexed whole before the split: nothing kept from then may stand for the rest.
    cut.cv_ok(&["index"]);
    let files = [cut.transcript("alphasess"), agent(&cut)];
    for plain in &files {
        split(plain, 1);
    }
    // Read by a build that saw the plain rest only: what it kept is short, and is not used again.
    let packed = |plain: &Path| plain.with_extension("jsonl.zst");
    let away = |plain: &Path| plain.with_extension("away");
    for plain in &files {
        fs::rename(packed(plain), away(plain)).unwrap();
    }
    cut.cv_ok(&["ls", "--json"]);
    cut.cv_ok(&["index"]);
    for plain in &files {
        fs::rename(away(plain), packed(plain)).unwrap();
    }

    assert_eq!(rows(&cut, &["ls", "--json"]), rows(&whole, &["ls", "--json"]));
    for args in READINGS {
        let (want, _) = whole.cv_ok(args);
        let (got, _) = cut.cv_ok(args);
        assert_eq!(unscored(&cut, &got), unscored(&whole, &want), "cv {args:?}");
    }

    // The writer goes on in the plain rest: what it adds is read after both halves.
    for w in [&whole, &cut] {
        let mut line = json!({"type": "assistant", "uuid": "late1", "parentUuid": "s2", "isSidechain": true,
            "agentId": AGENT, "sessionId": "alphasess", "timestamp": "2026-01-01T10:03:00Z", "cwd": "/work/proj",
            "message": {"role": "assistant", "model": "claude-test-1",
                "content": [{"type": "text", "text": "and one narwhal pool"}]}})
        .to_string();
        line.push('\n');
        for plain in [agent(w), w.transcript("alphasess")] {
            use std::io::Write;
            fs::File::options().append(true).open(plain).unwrap().write_all(line.as_bytes()).unwrap();
        }
    }
    for args in [
        &["index"][..],
        &["search", "narwhal", "--json"],
        &["search", "axolotl", "--json"],
        &["show", AGENT, "--json"],
        &["show", "alphasess", "--json"],
    ] {
        let (want, _) = whole.cv_ok(args);
        let (got, _) = cut.cv_ok(args);
        assert_eq!(unscored(&cut, &got), unscored(&whole, &want), "cv {args:?} after an append");
    }
}

/// A command that copies a transcript's records by their place in the file has none for a compressed one: it refuses, naming
/// the file, and writes nothing. It never makes a session of the plain rest alone.
#[test]
fn a_copy_of_a_session_with_compressed_records_is_refused_by_name() {
    for whole in [false, true] {
        let w = World::new("zst-copy");
        plant(&w);
        let files = [w.transcript("alphasess"), w.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl"))];
        if whole {
            compress_tree(&w.proj);
        } else {
            files.iter().for_each(|plain| split(plain, 1));
        }
        let listed = || fs::read_dir(&w.proj).unwrap().flatten().map(|e| e.file_name()).collect::<BTreeSet<_>>();
        let before = listed();
        let agent = format!("agent-{AGENT}");
        for (of, args) in [
            (&files[0], &["rewind", "alphasess", "--full"][..]),
            (&files[0], &["rewind", "alphasess", "--at", "0", "--dry-run"]),
            (&files[0], &["prune", "alphasess", "--keep-last", "1"]),
            (&files[1], &["rewind", agent.as_str()]),
            (&files[1], &["prune", agent.as_str()]),
            (&files[1], &["adopt", AGENT, "--into", "betasess"]),
        ] {
            let (_, err) = w.cv_fails(args);
            let zst = of.with_extension("jsonl.zst");
            assert!(err.contains(&format!("{} is compressed", zst.display())), "cv {args:?}: {err}");
            assert_eq!(listed(), before, "cv {args:?} wrote something");
        }
    }
}

/// A carry goes on past a sub-agent it cannot copy, and names it: a compressed one was left out without a word.
#[test]
fn a_carry_names_the_compressed_sub_agent_it_leaves() {
    for whole in [false, true] {
        let w = World::new("zst-carry");
        plant(&w);
        let subs = w.proj.join("alphasess/subagents");
        let plain = subs.join(format!("agent-{AGENT}.jsonl"));
        let line = fs::read_to_string(&plain).unwrap();
        fs::write(subs.join("agent-a0zst2.jsonl"), line.replace(AGENT, "a0zst2")).unwrap();
        split(&plain, 1);
        if whole {
            compressed(&plain.with_extension("jsonl.zst"), &line);
            fs::remove_file(&plain).unwrap();
        }
        let (out, err) = w.cv_ok(&["prune", "alphasess", "--to", "carried", "--carry-agents"]);
        let zst = plain.with_extension("jsonl.zst");
        let said = format!("{out}{err}");
        assert!(said.contains(&format!("{} is compressed", zst.display())), "{said}");
        let to = w.proj.join("carried/subagents");
        assert!(to.join("agent-a0zst2.jsonl").is_file(), "the others are carried: {said}");
        assert!(!to.join(format!("agent-{AGENT}.jsonl")).exists(), "{said}");
    }
}

/// A plain file that is only the beginning of its compressed copy holds nothing of its own (a copy
/// back that stopped midway): the compressed one is the session, and nothing is read twice.
#[test]
fn a_plain_beginning_beside_its_whole_compressed_copy_hides_nothing() {
    let whole = World::new("zst-begun-whole");
    plant(&whole);
    let begun = World::new("zst-begun-cut");
    plant(&begun);
    let path = begun.transcript("alphasess");
    let text = fs::read_to_string(&path).unwrap();
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    compressed(&path.with_extension("jsonl.zst"), &text);
    fs::write(&path, &text[..text.len() / 2]).unwrap();
    fs::File::options().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
    assert_eq!(rows(&begun, &["ls", "--json"]), rows(&whole, &["ls", "--json"]));
    for args in READINGS {
        let (want, _) = whole.cv_ok(args);
        let (got, _) = begun.cv_ok(args);
        assert_eq!(same(&begun, &got), same(&whole, &want), "cv {args:?}");
    }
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

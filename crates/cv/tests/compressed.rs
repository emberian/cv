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
            fs::write(
                &zst,
                ruzstd::encoding::compress_to_vec(bytes.as_slice(), ruzstd::encoding::CompressionLevel::Fastest),
            )
            .unwrap();
            fs::File::options()
                .write(true)
                .open(&zst)
                .unwrap()
                .set_modified(mtime)
                .unwrap();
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
    out.replace(&w.base.display().to_string(), "<BASE>")
        .replace(".jsonl.zst", ".jsonl")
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
    assert!(packed
        .proj
        .join(format!("alphasess/subagents/agent-{AGENT}.jsonl.zst"))
        .is_file());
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
        fs::write(
            run.join(format!("agent-{RUN_AGENT}.jsonl")),
            line.replace(AGENT, RUN_AGENT),
        )
        .unwrap();
    };
    let plain = World::new("zst-agent-plain");
    plant(&plain);
    let packed = World::new("zst-agent-packed");
    plant(&packed);
    compress_tree(&packed.proj);
    for agent in [AGENT, RUN_AGENT] {
        let id = format!("agent-{agent}");
        for args in [
            &["show", id.as_str()][..],
            &["show", agent, "--json"],
            &["--frozen", "show", agent],
        ] {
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
    assert!(
        alpha["path"].as_str().unwrap().ends_with("alphasess.jsonl.zst"),
        "{out}"
    );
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
    fs::File::options()
        .write(true)
        .open(plain)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
}

fn compressed(zst: &Path, text: &str) {
    let level = ruzstd::encoding::CompressionLevel::Fastest;
    fs::write(zst, ruzstd::encoding::compress_to_vec(text.as_bytes(), level)).unwrap();
}

/// [`same`] without the hit scores: an index that still holds the replaced documents weighs words differently.
fn unscored(w: &World, out: &str) -> String {
    let out = same(w, out);
    out.lines()
        .filter(|l| !l.contains("\"score\": "))
        .collect::<Vec<_>>()
        .join("\n")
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
            fs::File::options()
                .append(true)
                .open(plain)
                .unwrap()
                .write_all(line.as_bytes())
                .unwrap();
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
        assert_eq!(
            unscored(&cut, &got),
            unscored(&whole, &want),
            "cv {args:?} after an append"
        );
    }
}

/// A command that copies a transcript's records by their place in the file has none for a compressed one: it refuses, naming
/// the file, and writes nothing. It never makes a session of the plain rest alone.
#[test]
fn a_copy_of_a_session_with_compressed_records_is_refused_by_name() {
    for whole in [false, true] {
        let w = World::new("zst-copy");
        plant(&w);
        let files = [
            w.transcript("alphasess"),
            w.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl")),
        ];
        if whole {
            compress_tree(&w.proj);
        } else {
            files.iter().for_each(|plain| split(plain, 1));
        }
        let listed = || {
            fs::read_dir(&w.proj)
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect::<BTreeSet<_>>()
        };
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
            assert!(
                err.contains(&format!("{} is compressed", zst.display())),
                "cv {args:?}: {err}"
            );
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
        assert!(
            to.join("agent-a0zst2.jsonl").is_file(),
            "the others are carried: {said}"
        );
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
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    assert_eq!(rows(&begun, &["ls", "--json"]), rows(&whole, &["ls", "--json"]));
    for args in READINGS {
        let (want, _) = whole.cv_ok(args);
        let (got, _) = begun.cv_ok(args);
        assert_eq!(same(&begun, &got), same(&whole, &want), "cv {args:?}");
    }
}

/// A session whose first half launched a workflow and spilled a tool output, with two lanes of that run, one unfinished.
fn plant_run(w: &World) {
    let sid = "runsess";
    let spill = w.proj.join("runsess/tool-results/big.txt");
    fs::create_dir_all(spill.parent().unwrap()).unwrap();
    fs::write(&spill, "a long made-up output about newts\n").unwrap();
    let receipt = format!(
        "<persisted-output>\nOutput too large (66KB). Full output saved to: {}\n\nPreview (first 2KB):\nhead\n</persisted-output>",
        spill.display()
    );
    let at = |minute: u32| format!("2026-02-01T10:{minute:02}:00Z");
    let user = |uuid: &str, parent: Value, minute: u32, content: Value| {
        json!({"type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": sid, "timestamp": at(minute),
            "cwd": "/work/proj", "message": {"role": "user", "content": content}})
    };
    let said = |uuid: &str, parent: &str, minute: u32, content: Value| {
        json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "sessionId": sid, "timestamp": at(minute),
            "cwd": "/work/proj", "message": {"role": "assistant", "model": "claude-test-1", "content": content}})
    };
    w.write_session(
        sid,
        &[
            user("r1", Value::Null, 0, json!("survey the newts with a workflow")),
            said(
                "r2",
                "r1",
                1,
                json!([
                {"type": "tool_use", "id": "w1", "name": "Workflow",
                    "input": {"script": "export const meta = { name: 'newt-census' }"}},
                {"type": "tool_use", "id": "w2", "name": "Bash", "input": {"command": "count newts"}}]),
            ),
            user(
                "r3",
                json!("r2"),
                2,
                json!([{"type": "tool_result", "tool_use_id": "w2", "content": receipt}]),
            ),
            said(
                "r4",
                "r3",
                3,
                json!([{"type": "text", "text": "the newts are counted"}]),
            ),
        ],
    );
    let state = w.proj.join("runsess/workflows");
    fs::create_dir_all(&state).unwrap();
    let state_file = json!({"runId": "wf_pond-0001", "workflowName": "pond", "status": "failed", "phases": [{"title": "Pond"}],
        "workflowProgress": [{"type": "workflow_phase", "index": 1, "title": "Pond"},
            {"type": "workflow_agent", "index": 1, "label": "counter", "phaseIndex": 1, "agentId": "aPOND",
             "state": "error", "promptPreview": "short preview"}]});
    fs::write(state.join("wf_pond-0001.json"), state_file.to_string()).unwrap();
    let lane = w.proj.join("runsess/subagents/workflows/wf_pond-0001");
    fs::create_dir_all(&lane).unwrap();
    fs::write(
        lane.join("agent-aPOND.meta.json"),
        r#"{"agentType":"workflow-subagent"}"#,
    )
    .unwrap();
    let lines = [
        user(
            "p1",
            Value::Null,
            4,
            json!("count every newt in the north pond, and name each one"),
        ),
        said(
            "p2",
            "p1",
            5,
            json!([{"type": "tool_use", "id": "q1", "name": "Bash", "input": {"command": "wade north"}}]),
        ),
        said("p3", "p2", 6, json!([{"type": "text", "text": "done wading"}])),
    ];
    fs::write(lane.join("agent-aPOND.jsonl"), cv_testkit::jsonl(&lines)).unwrap();
}

/// A session split by a compressor, and one compressed whole, answer every other reading command as the plain
/// one: a command that opened the plain rest itself left out what the first half holds, or found no file, and said nothing.
#[test]
fn every_other_reading_of_a_split_session_is_the_whole_one() {
    let plant = |name: &str| {
        let w = World::new(name);
        plant(&w);
        plant_run(&w);
        w
    };
    let whole = plant("zst-verbs-whole");
    let cut = plant("zst-verbs-cut");
    for plain in [
        cut.transcript("alphasess"),
        cut.transcript("runsess"),
        cut.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl")),
        cut.proj
            .join("runsess/subagents/workflows/wf_pond-0001/agent-aPOND.jsonl"),
    ] {
        split(&plain, 1);
    }
    let packed = plant("zst-verbs-packed");
    compress_tree(&packed.proj);
    let mut wrong = Vec::new();
    for args in [
        &["workflow", "runsess"][..],
        &["workflow", "runsess", "--json"],
        &["workflow", "runsess", "wf_pond-0001", "--revive"],
        &["touched", "/work/proj/src/widget.rs", "--json"],
        &["tools", "alphasess", "--json"],
        &["tools", "runsess", "--timeline", "--json"],
        &["lanes", "runsess", "--json"],
        &["stats", "--tokens", "--json"],
        &["export", "alphasess", "--format", "json"],
        &["export", "runsess"],
        &["cat", "runsess", "w2"],
        &["dataset", "--subagents"],
        &["splice", "alphasess:0..2", "betasess:1..", "--export", "json"],
        &["pack", "--session", "alphasess"],
    ] {
        let (want, _) = whole.cv_ok(args);
        for w in [&cut, &packed] {
            let (_, code, got, err) = w.cv(args);
            // A composed session has an id of its own.
            let read = |w: &World, out: &str| {
                unscored(w, out)
                    .lines()
                    .filter(|l| args[0] != "splice" || !l.contains("\"id\": \"01"))
                    .collect::<String>()
            };
            if (code, read(w, &got)) != (0, read(&whole, &want)) {
                wrong.push(format!(
                    "cv {args:?} in {}: exit {code} {err}\n{got}\n-- want --\n{want}",
                    w.base.display()
                ));
            }
        }
    }
    // What a copy to another harness, a bundle and the archive hold.
    let copied = |w: &World| {
        let out = w.base.join("out");
        let bundle = w.base.join("run.cvbundle");
        w.cv_ok(&[
            "port",
            "runsess",
            "--harness",
            "codex",
            "--no-context",
            "--out",
            out.to_str().unwrap(),
        ]);
        w.cv_ok(&[
            "export",
            "runsess",
            "--format",
            "bundle",
            "--file",
            bundle.to_str().unwrap(),
        ]);
        let (bundled, _) = w.cv_ok(&["show", bundle.to_str().unwrap()]);
        let texts: Vec<String> = walk(&out).iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        w.cv_ok(&["archive", "sync"]);
        fs::rename(&w.proj, w.base.join("gone")).unwrap();
        let (archived, _) = w.cv_ok(&["show", "runsess"]);
        [
            ("port", texts.iter().any(|t| t.contains("survey the newts"))),
            (
                "port's spilled output",
                texts.iter().any(|t| t.contains("a long made-up output about newts")),
            ),
            (
                "bundle",
                bundled.contains("survey the newts") && bundled.contains("the newts are counted"),
            ),
            (
                "archive",
                archived.contains("survey the newts") && archived.contains("the newts are counted"),
            ),
        ]
    };
    for w in [&whole, &cut, &packed] {
        for (what, held) in copied(w) {
            if !held {
                wrong.push(format!("{what} in {} lacks a half", w.base.display()));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// A tool output spilled to its own file and compressed there is read as the plain one, and one that cannot be
/// decoded is named: it was passed over, and the 2 KB preview stood for the output.
#[test]
fn a_compressed_tool_output_is_read_as_its_plain_twin() {
    let text = format!(
        "{}the last newt is a narwhal\n",
        "a newt, counted twice; \u{e9}\n".repeat(9000)
    );
    let plant = |name: &str| {
        let w = World::new(name);
        plant_run(&w);
        let spill = w.proj.join("runsess/tool-results/big.txt");
        fs::write(&spill, &text).unwrap();
        (w, spill)
    };
    let (whole, _) = plant("zst-output-whole");
    let (packed, spill) = plant("zst-output-packed");
    let zst = spill.with_extension("txt.zst");
    compressed(&zst, &text);
    fs::remove_file(&spill).unwrap();
    let mut wrong = Vec::new();
    for w in [&whole, &packed] {
        let out = w.base.join("out");
        let bundle = w.base.join("run.cvbundle");
        let (out, bundle) = (out.to_str().unwrap(), bundle.to_str().unwrap());
        w.cv_ok(&["port", "runsess", "--harness", "codex", "--no-context", "--out", out]);
        w.cv_ok(&["export", "runsess", "--format", "bundle", "--file", bundle]);
        let ported = walk(Path::new(out));
        let ported = ported.iter().any(|p| fs::read_to_string(p).is_ok_and(|t| t == text));
        let hits = |args: &[&str]| w.cv_ok(args).0.contains("runsess");
        w.cv_ok(&["index"]);
        for (what, held) in [
            ("cat", w.cv_ok(&["cat", "runsess", "w2"]).0 == text),
            ("cat of the bundle", w.cv_ok(&["cat", bundle, "w2"]).0 == text),
            ("port", ported),
            ("index", hits(&["search", "narwhal", "--json"])),
            ("exact", hits(&["search", "a narwhal", "--exact", "--json"])),
        ] {
            if !held {
                wrong.push(format!("{what} in {}", w.base.display()));
            }
        }
    }
    let bytes = fs::read(&zst).unwrap();
    fs::write(&zst, &bytes[..bytes.len() / 2]).unwrap();
    let (ok, _, out, err) = packed.cv(&["cat", "runsess", "w2"]);
    if ok || !err.contains("big.txt.zst") {
        wrong.push(format!(
            "a damaged one is not named: ok={ok} {} bytes, {err}",
            out.len()
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The compressed output beside a copy back that stopped, or in two frames, is read whole; one with a damaged end is
/// named and costs its session nothing else.
#[test]
fn a_compressed_tool_output_in_any_form_is_whole_or_named() {
    let text = format!("{}the last newt is a narwhal\n", "a newt, counted twice\n".repeat(9000));
    let framed =
        |text: &str| ruzstd::encoding::compress_to_vec(text.as_bytes(), ruzstd::encoding::CompressionLevel::Fastest);
    let whole = framed(&text);
    let mut two = framed(&text[..text.len() / 2]);
    two.extend(framed(&text[text.len() / 2..]));
    let mut tail = whole.clone();
    tail.extend(b"garbage after the frame");
    let mut wrong = Vec::new();
    for (name, plain, zst, reads) in [
        ("an empty plain one beside it", Some(0), &whole[..], true),
        ("half a plain one beside it", Some(text.len() / 2), &whole[..], true),
        ("two frames", None, &two[..], true),
        ("half a frame", None, &whole[..whole.len() / 2], false),
        ("bytes after the frame", None, &tail[..], false),
    ] {
        let w = World::new("zst-output-forms");
        plant_run(&w);
        let spill = w.proj.join("runsess/tool-results/big.txt");
        fs::remove_file(&spill).unwrap();
        fs::write(spill.with_extension("txt.zst"), zst).unwrap();
        if let Some(end) = plain {
            fs::write(&spill, &text[..end]).unwrap();
        }
        let named = |err: &str| err.contains("big.txt.zst");
        let (ok, _, out, err) = w.cv(&["cat", "runsess", "w2"]);
        if (ok && out == text) != reads || !(ok || named(&err)) {
            wrong.push(format!("{name}: cat ok={ok}, {} bytes: {err}", out.len()));
        }
        let bundle = w.base.join("run.cvbundle");
        let bundle = bundle.to_str().unwrap();
        let (ok, _, listed, err) = w.cv(&["export", "runsess", "--format", "bundle", "--file", bundle]);
        let missing = listed.contains("not captured (persisted_output)") && named(&listed);
        // What a bundle lacks is read from its source, where the damage ends it in an error.
        let (read, _, bundled, _) = w.cv(&["cat", bundle, "w2"]);
        if !ok || (read && bundled == text) != reads || missing == reads {
            wrong.push(format!(
                "{name}: bundle ok={ok}, {} bytes: {listed}{err}",
                bundled.len()
            ));
        }
        let (ok, _, _, err) = w.cv(&["index"]);
        let found = |word: &str| w.cv(&["search", word, "--json"]).2.contains("runsess");
        let held = (found("workflow"), found("narwhal") || !reads);
        if !ok || held != (true, true) || named(&err) == reads {
            wrong.push(format!("{name}: index ok={ok}, finds {held:?}: {err}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A transcript in two frames is read whole, and one with other bytes after its last frame is named.
#[test]
fn a_transcript_in_two_frames_is_whole_and_bytes_after_the_last_are_named() {
    let w = World::new("zst-frames");
    plant(&w);
    let path = w.transcript("alphasess");
    let text = fs::read_to_string(&path).unwrap();
    let (want, _) = w.cv_ok(&["export", "alphasess", "--format", "json"]);
    let zst = path.with_extension("jsonl.zst");
    fs::remove_file(&path).unwrap();
    let cut = text.find('\n').unwrap() + 1;
    compressed(&zst, &text[..cut]);
    let mut bytes = fs::read(&zst).unwrap();
    compressed(&zst, &text[cut..]);
    bytes.extend(fs::read(&zst).unwrap());
    fs::write(&zst, &bytes).unwrap();
    let (got, _) = w.cv_ok(&["export", "alphasess", "--format", "json"]);
    assert_eq!(same(&w, &got), same(&w, &want));
    bytes.extend(b"garbage after the frame");
    fs::write(&zst, &bytes).unwrap();
    let (ok, _, out, err) = w.cv(&["export", "alphasess", "--format", "json"]);
    assert!(!ok && err.contains("alphasess.jsonl.zst"), "ok={ok} {out}{err}");
}

fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for path in fs::read_dir(dir).unwrap().flatten().map(|e| e.path()) {
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Alphasess with 1200 more turns, past any first look at its bytes.
fn plant_long(w: &World) {
    plant(w);
    let path = w.transcript("alphasess");
    let mut text = fs::read_to_string(&path).unwrap();
    for n in 0..1200 {
        let parent = if n == 0 { "u2".to_owned() } else { format!("n{}", n - 1) };
        text += &json!({"type": "user", "uuid": format!("n{n}"), "parentUuid": parent, "sessionId": "alphasess",
            "timestamp": "2026-06-01T11:00:00Z", "cwd": "/work/proj",
            "message": {"role": "user", "content": format!("newt number {n} is well")}})
        .to_string();
        text.push('\n');
    }
    fs::write(&path, text).unwrap();
}

/// A copy back of a long transcript that stopped anywhere, also within a record, and one its writer went on in:
/// nothing the compressed one holds is lost, nothing is read twice.
#[test]
fn a_copy_back_that_stopped_anywhere_loses_and_repeats_nothing() {
    let late = json!({"type": "user", "uuid": "late", "parentUuid": "n1199", "sessionId": "alphasess",
        "timestamp": "2026-06-02T10:00:00Z", "cwd": "/work/proj",
        "message": {"role": "user", "content": "and one narwhal"}})
    .to_string()
        + "\n";
    let turns = |w: &World| {
        let (out, _) = w.cv_ok(&["export", "alphasess", "--format", "json"]);
        (
            out.matches("newt number ").count(),
            out.matches("and one narwhal").count(),
        )
    };
    let mut wrong = Vec::new();
    for (name, keep, more) in [
        ("short", 3000, false),
        ("long", 150_000, false),
        ("on-short", 3000, true),
        ("on-long", 150_000, true),
    ] {
        let w = World::new(&format!("zst-back-{name}"));
        plant_long(&w);
        let path = w.transcript("alphasess");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() > 200_000);
        compressed(&path.with_extension("jsonl.zst"), &text);
        // A writer that goes on starts at a line of its own.
        let end = if more {
            text[..keep].rfind('\n').unwrap() + 1
        } else {
            keep
        };
        fs::write(&path, text[..end].to_owned() + if more { &late } else { "" }).unwrap();
        let got = turns(&w);
        if got != (1200, usize::from(more)) {
            wrong.push(format!("{name}: {got:?}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// A compressed half that cannot be read is named, never passed over; a copy still being written beside its
/// whole original changes nothing.
#[test]
fn a_damaged_compressed_half_is_named() {
    let mut wrong = Vec::new();
    for (name, damage) in [
        (
            "cut short",
            (|b: &[u8]| b[..b.len() / 2].to_vec()) as fn(&[u8]) -> Vec<u8>,
        ),
        ("only a header", |b| b[..6].to_vec()),
        ("empty", |_| Vec::new()),
        ("other bytes", |b| vec![7; b.len()]),
    ] {
        let w = World::new("zst-damaged");
        plant(&w);
        let plain = w.proj.join(format!("alphasess/subagents/agent-{AGENT}.jsonl"));
        let text = fs::read(&plain).unwrap();
        let (whole, _) = w.cv_ok(&["show", AGENT, "--json"]);
        split(&plain, 1);
        let zst = plain.with_extension("jsonl.zst");
        let broken = damage(&fs::read(&zst).unwrap());
        fs::write(&zst, broken).unwrap();
        for args in [
            &["show", AGENT, "--json"][..],
            &["show", "alphasess", "--agent", AGENT],
            &["prune", AGENT],
        ] {
            let (ok, _, out, err) = w.cv(args);
            if ok || !err.contains("jsonl.zst") {
                wrong.push(format!("{name}: cv {args:?} ok={ok}: {out}{err}"));
            }
        }
        fs::write(&plain, text).unwrap();
        let (_, _, out, err) = w.cv(&["show", AGENT, "--json"]);
        if unscored(&w, &out) != unscored(&w, &whole) {
            wrong.push(format!("{name}, beside the whole original: {out}{err}"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// A copy back that stopped past the damage in its compressed original agrees with all of that which decodes: what
/// followed is in neither, and nothing said so.
#[test]
fn a_copy_back_that_stopped_past_the_damage_says_so() {
    let mut wrong = Vec::new();
    for (name, damage) in [
        (
            "damaged further on",
            (|b: &[u8]| b[..b.len() * 9 / 10].to_vec()) as fn(&[u8]) -> Vec<u8>,
        ),
        ("damaged from the start", |b| vec![7; b.len()]),
    ] {
        let w = World::new("zst-back-damaged");
        plant_long(&w);
        let path = w.transcript("alphasess");
        let text = fs::read_to_string(&path).unwrap();
        let zst = path.with_extension("jsonl.zst");
        compressed(&zst, &text);
        let broken = damage(&fs::read(&zst).unwrap());
        fs::write(&zst, broken).unwrap();
        // Past the first 128 KiB block, the last one that decodes.
        let end = text[..150_000].rfind('\n').unwrap() + 1;
        fs::write(&path, &text[..end]).unwrap();
        for args in [
            &["show", "alphasess"][..],
            &["export", "alphasess", "--format", "json"],
            &["index"],
            &["prune", "alphasess"],
        ] {
            let (_, _, out, err) = w.cv(args);
            let said = err.matches("alphasess.jsonl.zst is damaged").count();
            if said != 1 {
                wrong.push(format!(
                    "{name}: cv {args:?} said so {said} times: {} bytes, {err}",
                    out.len()
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Claude Code opens the plain file alone: resuming a session with compressed records there would go on without them.
#[test]
fn a_resume_of_a_session_with_compressed_records_names_them() {
    for whole in [false, true] {
        let w = World::new("zst-resume");
        plant(&w);
        if whole {
            compress_tree(&w.proj);
        } else {
            split(&w.transcript("alphasess"), 1);
        }
        let (_, _, out, err) = w.cv(&["resume", "alphasess"]);
        assert!(
            format!("{out}{err}").contains("alphasess.jsonl.zst is compressed"),
            "{out}{err}"
        );
    }
}

/// An index that saw a session plain, split, whole again and compressed holds it once, as it is now.
#[test]
fn an_index_follows_a_session_through_every_form() {
    let w = World::new("zst-forms");
    plant(&w);
    let path = w.transcript("alphasess");
    let zst = path.with_extension("jsonl.zst");
    let text = fs::read_to_string(&path).unwrap();
    let mut wrong = Vec::new();
    for form in ["plain", "split", "joined", "compressed", "split again", "other half"] {
        match form {
            "split" | "split again" => {
                fs::write(&path, &text).unwrap();
                split(&path, 1);
            }
            "joined" => {
                fs::write(&path, &text).unwrap();
                fs::remove_file(&zst).unwrap();
            }
            "compressed" => {
                compressed(&zst, &text);
                fs::remove_file(&path).unwrap();
            }
            // The compressed half alone is replaced: the plain rest has not changed.
            "other half" => {
                let half = text
                    .lines()
                    .take(text.lines().count() - 1)
                    .map(|l| l.replace("zebrafish", "zebrafinch") + "\n");
                compressed(&zst, &half.collect::<String>());
            }
            _ => {}
        }
        w.cv_ok(&["index"]);
        let (listed, _) = w.cv_ok(&["ls", "--json"]);
        let row = listed.matches("\"id\": \"alphasess\"").count();
        let changed = form == "other half";
        let (hits, _) = w.cv_ok(&["search", "migration", "--json"]);
        let held = (
            hits.matches("zebrafish migration").count() > 0,
            hits.matches("zebrafinch migration").count() > 0,
        );
        if row != 1 || held != (!changed, changed) {
            wrong.push(format!("{form}: {row} rows, {held:?}\n{hits}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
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

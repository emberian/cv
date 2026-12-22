//! Index publication contracts driven through the real binary: what `cv index` may prune,
//! what a second writer does, and what a search answers while the stores move underneath it.
//!
//! Hermetic through `cv_testkit::World` (own `$HOME` + `$CLUSTERVISION_HOME`).

use cv_testkit::{claude, World};
use std::fs;

const TS: &str = "2026-06-07T12:00:00Z";

fn index_json(w: &World, args: &[&str]) -> serde_json::Value {
    let mut all = vec!["index", "--json"];
    all.extend_from_slice(args);
    let (out, err) = w.cv_ok(&all);
    serde_json::from_str(&out).unwrap_or_else(|e| panic!("index --json: {e}\n{out}\n{err}"))
}

fn frozen_total(w: &World, query: &str) -> u64 {
    let (out, err) = w.cv_ok(&["--frozen", "search", query, "--json"]);
    let found: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}\n{err}"));
    found["total"].as_u64().unwrap()
}

/// A store root that is not there (an unmounted volume, a home restored without it) is not
/// an inventory of zero sessions: the sessions indexed from it stay searchable and return to
/// fresh when the root does. A file removed from a root that is there is still reaped.
#[test]
fn an_absent_harness_root_does_not_prune_its_indexed_sessions() {
    let w = World::new("index-absent-root");
    w.write_session(
        "kept",
        &[claude::user("kept", "u1", TS, "zqkeptword in a mounted store")],
    );
    w.write_session(
        "gone",
        &[claude::user("gone", "u1", TS, "zqgoneword removed on purpose")],
    );
    let first = index_json(&w, &["--exact"]);
    assert_eq!(
        (first["indexed"].as_u64(), first["removed"].as_u64()),
        (Some(2), Some(0))
    );
    assert_eq!(frozen_total(&w, "zqkeptword"), 1);

    let claude_home = w.home.join(".claude");
    let aside = w.base.join("unmounted-claude");
    fs::rename(&claude_home, &aside).unwrap();
    let (ok, _, out, err) = w.cv(&["index", "--json", "--exact"]);
    let pass: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}\n{err}"));
    assert_eq!(pass["removed"].as_u64(), Some(0), "an absent root pruned: {out}\n{err}");
    assert!(ok, "{err}");
    assert!(
        err.contains("absent") && err.contains("2 indexed session"),
        "the pass names what it kept and why: {err}"
    );
    assert_eq!(frozen_total(&w, "zqkeptword"), 1);
    assert_eq!(frozen_total(&w, "zqgoneword"), 1);

    fs::rename(&aside, &claude_home).unwrap();
    let (out, err) = w.cv_ok(&["index", "--json", "--exact"]);
    assert!(
        err.contains("trigram: 0 indexed, 2 unchanged"),
        "the exact index kept both: {err}"
    );
    let back: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (
            back["indexed"].as_u64(),
            back["changed"].as_u64(),
            back["removed"].as_u64()
        ),
        (Some(2), Some(0), Some(0)),
        "a returned root is the same sessions, unread: {back}"
    );

    fs::remove_file(w.transcript("gone")).unwrap();
    let reaped = index_json(&w, &[]);
    assert_eq!(reaped["removed"].as_u64(), Some(1), "{reaped}");
    assert_eq!(frozen_total(&w, "zqgoneword"), 0);
    assert_eq!(frozen_total(&w, "zqkeptword"), 1);
}

fn hit_ids(w: &World, query: &str) -> Vec<String> {
    let (out, err) = w.cv_ok(&["--frozen", "search", query, "--json", "--limit", "100"]);
    let found: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}\n{err}"));
    let mut ids: Vec<String> = found["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

/// `cv index` processes started together over one home: none corrupts the index, a process
/// that loses the writer says so, every session ends up indexed once, and the pass after
/// them finds nothing to do.
#[test]
fn concurrent_index_processes_leave_one_complete_index() {
    let w = World::new("index-concurrent");
    let ids: Vec<String> = (0..24).map(|i| format!("conc{i:02}")).collect();
    for id in &ids {
        let body = format!("zqshared zq{id} {}", "filler words ".repeat(400));
        w.write_session(id, &[claude::user(id, "u1", TS, &body)]);
    }
    let spawned: Vec<_> = (0..4)
        .map(|_| {
            w.cv_command()
                .args(["index", "--json"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    let mut succeeded = 0;
    for child in spawned {
        let out = child.wait_with_output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("panicked"), "{err}");
        assert!(out.status.code().is_some(), "killed by a signal: {err}");
        if out.status.success() {
            succeeded += 1;
        } else {
            assert!(
                err.contains("lock") || err.contains("another") || err.contains("retry"),
                "an index that failed beside another names the contention: {err}"
            );
        }
    }
    assert!(succeeded >= 1, "no concurrent index succeeded");
    let after = index_json(&w, &[]);
    assert_eq!(
        (
            after["indexed"].as_u64(),
            after["changed"].as_u64(),
            after["errors"].as_u64()
        ),
        (Some(24), Some(0), Some(0)),
        "{after}"
    );
    assert_eq!(hit_ids(&w, "zqshared"), ids);
    for id in &ids {
        assert_eq!(hit_ids(&w, &format!("zq{id}")), vec![id.clone()], "{id}");
    }
}

/// A transcript that shrinks, is rewritten, or is deleted and written again under the same
/// id is the session it is now: nothing of what it held before stays searchable.
#[test]
fn a_shrunk_rewritten_or_recreated_session_is_indexed_as_it_is_now() {
    let w = World::new("index-rewrites");
    let long = |word: &str| -> Vec<serde_json::Value> {
        (0..6)
            .map(|i| {
                claude::user(
                    "s",
                    &format!("u{i}"),
                    TS,
                    &format!("{word}{i} {}", "padding ".repeat(300)),
                )
            })
            .collect()
    };
    w.write_session("s", &long("zqoriginal"));
    index_json(&w, &[]);
    assert_eq!(frozen_total(&w, "zqoriginal5"), 1);

    // Shrink: the last three records are gone.
    w.write_session("s", &long("zqoriginal")[..3]);
    let shrunk = index_json(&w, &[]);
    assert_eq!(
        (shrunk["changed"].as_u64(), shrunk["removed"].as_u64()),
        (Some(1), Some(0))
    );
    assert_eq!(frozen_total(&w, "zqoriginal5"), 0, "a truncated tail stayed indexed");
    assert_eq!(frozen_total(&w, "zqoriginal2"), 1);

    // Rewritten longer with other words: growth of another body is not an append.
    w.write_session("s", &long("zqrewritten"));
    index_json(&w, &[]);
    assert_eq!(frozen_total(&w, "zqoriginal2"), 0, "a rewritten prefix stayed indexed");
    assert_eq!(frozen_total(&w, "zqrewritten5"), 1);

    // Deleted, indexed as gone, then recreated under the same id.
    fs::remove_file(w.transcript("s")).unwrap();
    let gone = index_json(&w, &[]);
    assert_eq!(gone["removed"].as_u64(), Some(1), "{gone}");
    assert_eq!(frozen_total(&w, "zqrewritten5"), 0);
    w.write_session("s", &long("zqreborn"));
    let reborn = index_json(&w, &[]);
    assert_eq!(
        (reborn["indexed"].as_u64(), reborn["changed"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(frozen_total(&w, "zqreborn0"), 1);
    assert_eq!(frozen_total(&w, "zqrewritten5"), 0);

    // Deleted and recreated between two passes: the pass sees only the new file.
    fs::remove_file(w.transcript("s")).unwrap();
    w.write_session("s", &long("zqsecondlife"));
    index_json(&w, &[]);
    assert_eq!(
        frozen_total(&w, "zqreborn0"),
        0,
        "the previous file's words stayed indexed"
    );
    assert_eq!(frozen_total(&w, "zqsecondlife4"), 1);
}

/// A session whose replacement cannot be read keeps the revision the index last read, the
/// pass names the session, `--strict` fails, and the next readable pass replaces it.
#[cfg(unix)]
#[test]
fn an_unreadable_replacement_keeps_the_last_indexed_revision() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new("index-last-good");
    w.write_session("ok", &[claude::user("ok", "u1", TS, "zqhealthy session")]);
    let path = w.write_session("bad", &[claude::user("bad", "u1", TS, "zqlastgood revision")]);
    index_json(&w, &[]);

    fs::write(
        &path,
        cv_testkit::jsonl(&[
            claude::user("bad", "u1", TS, "zqlastgood revision"),
            claude::user("bad", "u2", TS, "zqreplacement text"),
        ]),
    )
    .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let (ok, _, out, err) = w.cv(&["index", "--json"]);
    let (strict_ok, _, _, strict_err) = w.cv(&["index", "--strict"]);
    let kept = frozen_total(&w, "zqlastgood");
    let healthy = frozen_total(&w, "zqhealthy");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(kept, 1, "the last good revision is gone: {out}\n{err}");
    assert_eq!(healthy, 1);
    assert!(
        !ok || out.contains("\"bad\"") || err.contains("bad"),
        "a pass that could not read a session names it: {out}\n{err}"
    );
    assert!(!strict_ok, "--strict passed over an unreadable session: {strict_err}");

    let healed = index_json(&w, &[]);
    assert_eq!(
        (healed["errors"].as_u64(), healed["removed"].as_u64()),
        (Some(0), Some(0)),
        "{healed}"
    );
    assert_eq!(frozen_total(&w, "zqreplacement"), 1);
    assert_eq!(frozen_total(&w, "zqlastgood"), 1);
}

/// A project directory that cannot be listed makes the inventory incomplete: its sessions
/// are not reaped, and the pass does not report a clean result.
#[cfg(unix)]
#[test]
fn an_unlistable_project_directory_does_not_prune_its_sessions() {
    use std::os::unix::fs::PermissionsExt;
    let w = World::new("index-unlistable");
    w.write_session("here", &[claude::user("here", "u1", TS, "zqlisted session")]);
    let other = w.home.join(".claude/projects/-work-other");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("hidden.jsonl"),
        cv_testkit::jsonl(&[claude::user("hidden", "u1", TS, "zqunlisted session")]),
    )
    .unwrap();
    let first = index_json(&w, &[]);
    assert_eq!(first["indexed"].as_u64(), Some(2));

    fs::set_permissions(&other, fs::Permissions::from_mode(0o000)).unwrap();
    let (ok, _, out, err) = w.cv(&["index", "--json"]);
    fs::set_permissions(&other, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(
        frozen_total(&w, "zqunlisted"),
        1,
        "an unlistable directory pruned: {out}\n{err}"
    );
    assert!(
        !ok || err.contains("incomplete") || err.contains("could not"),
        "an incomplete inventory passed silently: {out}\n{err}"
    );
    let back = index_json(&w, &[]);
    assert_eq!(
        (back["indexed"].as_u64(), back["removed"].as_u64()),
        (Some(2), Some(0)),
        "{back}"
    );
}

/// #tooth A query naming a turn by what it did (`file stem + command + failure`) finds that turn
/// through its indexed facets (its raw text lacks `failed`), ranks it above a turn that mentions
/// each word once, and the hit's snippet is still the transcript's own text. A turn repeating
/// every word still outranks it: facets add recall and weight, not a guarantee of first place.
#[test]
fn facet_keys_match_a_failed_command_turn_while_snippets_stay_raw() {
    let w = World::new("facet-keys");
    let lines = [
        serde_json::json!({"type": "user", "uuid": "f1", "timestamp": TS, "sessionId": "facetsess",
            "message": {"role": "user", "content": "tidy the module"}}),
        serde_json::json!({"type": "assistant", "uuid": "f2", "timestamp": TS, "sessionId": "facetsess",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "t1", "name": "Edit",
                 "input": {"file_path": "crates/cv-core/src/custody.rs", "old_string": "a", "new_string": "b"}},
                {"type": "tool_use", "id": "t2", "name": "Bash",
                 "input": {"command": "cargo clippy --workspace -- -D warnings"}}]}}),
        serde_json::json!({"type": "user", "uuid": "f3", "timestamp": TS, "sessionId": "facetsess",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "t2", "is_error": true,
                 "content": "warning: unused variable `x`"}]}}),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(w.transcript("facetsess"), body).unwrap();
    // A decoy whose words alone cover the query once each: it talks about a failure, did nothing.
    let decoy = serde_json::json!({"type": "user", "uuid": "d1", "timestamp": TS, "sessionId": "decoysess",
        "message": {"role": "user", "content": "yesterday custody rs went fine but cargo clippy failed on another branch"}});
    fs::write(w.transcript("decoysess"), format!("{decoy}\n")).unwrap();
    w.cv_ok(&["index"]);
    let (out, err) = w.cv_ok(&["search", "custody.rs cargo clippy failed", "--json"]);
    let found: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}\n{err}"));
    let hits = found["hits"].as_array().unwrap();
    let ids: Vec<_> = hits.iter().map(|h| h["id"].as_str().unwrap()).collect();
    assert!(
        ids.contains(&"facetsess"),
        "the failed turn matches by its facets: {found}"
    );
    assert_eq!(
        ids,
        ["facetsess", "decoysess"],
        "the turn that did it outranks talk about it"
    );
    let hit = hits.iter().find(|h| h["id"] == "facetsess").unwrap();
    let snippet = hit["snippet"].as_str().unwrap();
    assert!(
        !snippet.contains("exit_") && !snippet.contains("error failed"),
        "{snippet}"
    );
    // The facet field never leaks into what a reader sees of the session.
    let (show, _) = w.cv_ok(&["show", "facetsess", "--json"]);
    assert!(!show.contains("error failed"));
}

/// #tooth A transcript rewritten in place and then grown past its old size reads like an append
/// by length alone. The index must still retract the replaced text: no ghost hit survives,
/// whether the rewrite shrank it first or replaced bytes at the same length.
#[test]
fn rewritten_then_grown_transcript_retracts_replaced_text_from_search() {
    let w = World::new("rewrite-grow");
    let line = |uuid: &str, text: &str| {
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "uuid": uuid, "timestamp": TS, "sessionId": "rwsess",
                "message": {"role": "user", "content": text}})
        )
    };
    let path = w.transcript("rwsess");
    let filler = "padding words to make the line long enough ".repeat(40);
    fs::write(
        &path,
        line("r1", &format!("quetzal {filler}")) + &line("r2", "second turn tapir"),
    )
    .unwrap();
    w.cv_ok(&["index"]);
    let total = |q: &str| {
        let (out, _) = w.cv_ok(&["search", q, "--json"]);
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["total"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(total("quetzal"), 1);
    // Same length prefix, different first word, then more turns appended.
    let rewritten = line("r1", &format!("iguanas {filler}")) + &line("r2", "second turn tapir");
    fs::write(&path, rewritten.clone() + &line("r3", "third turn okapi")).unwrap();
    let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(bumped))
        .unwrap();
    w.cv_ok(&["index"]);
    assert_eq!(total("quetzal"), 0, "the replaced word is retracted");
    assert_eq!(total("iguanas"), 1);
    assert_eq!(total("okapi"), 1);
    assert_eq!(total("tapir"), 1);
    // Shrink below the old prefix, then grow past it again.
    fs::write(&path, line("r1", "short")).unwrap();
    w.cv_ok(&["index"]);
    fs::write(
        &path,
        line("r1", "short") + &line("r9", &format!("anteater {filler} {filler}")),
    )
    .unwrap();
    let bumped = std::time::SystemTime::now() + std::time::Duration::from_secs(10);
    fs::File::options()
        .write(true)
        .open(&path)
        .and_then(|f| f.set_modified(bumped))
        .unwrap();
    w.cv_ok(&["index"]);
    for gone in ["iguanas", "okapi", "tapir"] {
        assert_eq!(total(gone), 0, "{gone} lingers as a ghost hit");
    }
    assert_eq!(total("anteater"), 1);
}

/// #tooth A session is found by its git branch (session metadata, on its meta doc) and a turn
/// by the short SHA its `git commit` reported, neither of which is in any message's text.
#[test]
fn git_branch_and_commit_sha_facets_find_the_session_and_the_committing_turn() {
    let w = World::new("git-facets");
    let lines = [
        serde_json::json!({"type": "user", "uuid": "g1", "timestamp": TS, "sessionId": "gitsess",
            "gitBranch": "feat/heron-otter", "message": {"role": "user", "content": "save the work"}}),
        serde_json::json!({"type": "assistant", "uuid": "g2", "timestamp": TS, "sessionId": "gitsess",
            "gitBranch": "feat/heron-otter", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "c1", "name": "Bash",
                 "input": {"command": "git checkout -b topic-kestrel && git commit -am 'tidy'"}}]}}),
        serde_json::json!({"type": "user", "uuid": "g3", "timestamp": TS, "sessionId": "gitsess",
            "gitBranch": "feat/heron-otter", "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "c1",
                 "content": "Switched to a new branch\n[topic-kestrel 9e1d0c7] tidy\n 1 file changed"}]}}),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(w.transcript("gitsess"), body).unwrap();
    fs::write(
        w.transcript("othersess"),
        format!(
            "{}\n",
            serde_json::json!({"type": "user", "uuid": "o1", "timestamp": TS, "sessionId": "othersess",
                "message": {"role": "user", "content": "nothing about version control"}})
        ),
    )
    .unwrap();
    w.cv_ok(&["index"]);
    let ids = |query: &str| -> Vec<String> {
        let (out, _) = w.cv_ok(&["search", query, "--json"]);
        let found: serde_json::Value = serde_json::from_str(&out).unwrap();
        found["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids("heron otter"), ["gitsess"], "the session branch");
    assert_eq!(ids("9e1d0c7"), ["gitsess"], "the short SHA the commit reported");
    assert_eq!(ids("kestrel"), ["gitsess"], "the branch the command created");
}

/// #tooth `git -c k=v` and `python3 -c` keep their real outer program facets instead of being
/// misread as shell `-c` wrappers, and chained `git -C <dir> -c <k=v> switch -c <branch>` +
/// `git -C <dir> commit` index both the created branch and commit SHA.
#[test]
fn git_and_python_dash_c_and_chained_git_dir_facets_index_accurately() {
    let w = World::new("git-dash-c-facets");
    let lines = [
        serde_json::json!({"type": "user", "uuid": "m1", "timestamp": TS, "sessionId": "dashcsess",
            "message": {"role": "user", "content": "ship the patch"}}),
        serde_json::json!({"type": "assistant", "uuid": "m2", "timestamp": TS, "sessionId": "dashcsess",
            "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": "p1", "name": "Bash",
                 "input": {"command": "python3 -c 'import math; print(42)'"}},
                {"type": "tool_use", "id": "g1", "name": "Bash",
                 "input": {"command": "git status && git -C /work/sub -c commit.gpgsign=false switch -c feat/kingfisher && git -C /work/sub -c commit.gpgsign=false commit -m 'done'"}}]}}),
        serde_json::json!({"type": "user", "uuid": "m3", "timestamp": TS, "sessionId": "dashcsess",
            "message": {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "p1", "content": "42"},
                {"type": "tool_result", "tool_use_id": "g1",
                 "content": "Switched to a new branch\n[feat/kingfisher 7a3f91e] done\n 1 file changed"}]}}),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(w.transcript("dashcsess"), body).unwrap();
    w.cv_ok(&["index"]);
    let ids = |query: &str| -> Vec<String> {
        let (out, _) = w.cv_ok(&["search", query, "--json"]);
        let found: serde_json::Value = serde_json::from_str(&out).unwrap();
        found["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["id"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids("python3"), ["dashcsess"], "python3 -c keeps python3 facet");
    assert_eq!(ids("kingfisher"), ["dashcsess"], "chained git -C -c switch -c branch");
    assert_eq!(ids("7a3f91e"), ["dashcsess"], "git -C -c commit summary SHA");
}

/// #tooth Issue #41: a dangling symlink in `subagents/agent-adead.jsonl` (paired with a valid
/// `agent-adead.meta.json`) does not abort `cv index --subagents`: the parent and healthy sibling
/// `agent-good.jsonl` are indexed across FTS, trigram (`--exact`), and events, stderr names the
/// unreadable sub-agent path, and `cv index --subagents --strict` exits 1 naming `agent-adead.jsonl`.
#[cfg(unix)]
#[test]
fn subagent_dangling_symlink_warns_with_path_and_indexes_siblings_unless_strict() {
    let w = World::new("index-dangling-subagent");
    w.write_session(
        "parent41",
        &[claude::user("parent41", "u1", TS, "zqparentorchestrator41 top-level")],
    );
    w.write_agent(
        "parent41",
        "good",
        &serde_json::json!({"agentType": "general-purpose", "description": "healthy sibling"}),
        &[
            claude::user("parent41", "g1", TS, "zqgoodsubagent41 healthy lane"),
            serde_json::json!({
                "type": "assistant",
                "uuid": "g2",
                "timestamp": TS,
                "sessionId": "parent41",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "tg1",
                        "name": "Edit",
                        "input": {"file_path": "src/good_lane.rs", "old_string": "a", "new_string": "b"}
                    }]
                }
            }),
        ],
    );
    let subagents_dir = w.proj.join("parent41").join("subagents");
    let dead_jsonl = subagents_dir.join("agent-adead.jsonl");
    std::os::unix::fs::symlink("/nonexistent/agent-adead.jsonl", &dead_jsonl).unwrap();
    fs::write(
        subagents_dir.join("agent-adead.meta.json"),
        r#"{"agentType":"general-purpose","description":"dangling lane"}"#,
    )
    .unwrap();

    // `cv lanes` continues to fail on a broken symlink, and now names `agent-adead.jsonl`.
    let (lanes_ok, _, _, lanes_err) = w.cv(&["lanes", "parent41"]);
    assert!(!lanes_ok, "lanes must still fail on broken symlink");
    assert!(
        lanes_err.contains("agent-adead.jsonl"),
        "lanes error must name the broken symlink path: {lanes_err}"
    );

    // Non-strict `cv index --subagents --exact --json` exits 0, indexes parent + agent-good,
    // and warns naming `agent-adead` and `agent-adead.jsonl`.
    let (ok, code, out, err) = w.cv(&["index", "--subagents", "--exact", "--json"]);
    assert!(ok && code == 0, "expected exit 0, got code={code}:\n{out}\n{err}");
    assert!(
        err.contains("agent-adead.jsonl"),
        "stderr warning must name the unreadable subagent path:\n{err}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}\n{out}"));
    assert_eq!(parsed["indexed"].as_u64(), Some(1));
    assert_eq!(
        parsed["changed"].as_u64(),
        Some(2),
        "parent + agent-good indexed: {parsed}"
    );
    assert_eq!(parsed["errors"].as_u64(), Some(1));
    let unread = parsed["unreadable"].as_array().unwrap();
    assert_eq!(unread.len(), 1);
    assert_eq!(unread[0]["id"].as_str(), Some("agent-adead"));
    assert!(
        unread[0]["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("agent-adead.jsonl"),
        "JSON unreadable reason must name path: {unread:?}"
    );

    // Both parent and healthy sibling subagent are searchable in FTS and exact trigram, and
    // `agent-good`'s file_edit event was ingested into the catalog (`cv touched`).
    assert_eq!(frozen_total(&w, "zqparentorchestrator41"), 1);
    assert_eq!(frozen_total(&w, "zqgoodsubagent41"), 1);
    let (exact_out, _) = w.cv_ok(&["--frozen", "search", "--exact", "zqgoodsubagent41", "--json"]);
    let exact_found: serde_json::Value = serde_json::from_str(&exact_out).unwrap();
    assert_eq!(exact_found["total"].as_u64(), Some(1));
    let (touched_out, _) = w.cv_ok(&["touched", "good_lane.rs", "--json"]);
    let touched_rows: serde_json::Value = serde_json::from_str(&touched_out).unwrap();
    assert!(
        touched_rows
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["session_id"].as_str() == Some("agent-good") && r["parent_id"].as_str() == Some("parent41")),
        "healthy sibling sub-agent file_edit event must be ingested during index --subagents: {touched_out}"
    );

    // `cv index --subagents --strict` exits 1 and names `agent-adead.jsonl` in stderr (even when
    // healthy sessions are already fresh on the second pass!).
    let (strict_ok, strict_code, _, strict_err) = w.cv(&["index", "--subagents", "--strict"]);
    assert!(
        !strict_ok && strict_code == 1,
        "expected exit 1, got {strict_code}:\n{strict_err}"
    );
    assert!(
        strict_err.contains("agent-adead.jsonl"),
        "strict stderr must name agent-adead.jsonl:\n{strict_err}"
    );
}

/// #tooth Issue #42: `cv index` bounds worker pools (`--threads 1`, `CV_THREADS=2`), `--threads`
/// overrides `CV_THREADS`, and `--threads 0` or invalid `CV_THREADS` exit 2 clearly.
#[test]
fn index_threads_flag_and_cv_threads_bound_workers_and_reject_zero_or_invalid() {
    let w = World::new("index-threads");
    for i in 0..6 {
        let id = format!("th{i}");
        w.write_session(
            &id,
            &[claude::user(&id, "u1", TS, &format!("zqthreadpool42 session {i}"))],
        );
    }

    // `--threads 0` exits 2 as a usage error.
    let (ok0, code0, _, err0) = w.cv(&["index", "--threads", "0"]);
    assert!(
        !ok0 && code0 == 2,
        "expected exit 2 for --threads 0, got {code0}: {err0}"
    );
    assert!(err0.contains("--threads"), "{err0}");

    // Invalid `CV_THREADS` exits 2 clearly.
    for bad in ["0", "bogus"] {
        let (ok_bad, code_bad, _, err_bad) = w.cv_env(&["index"], &[("CV_THREADS", bad)]);
        assert!(
            !ok_bad && code_bad == 2,
            "CV_THREADS={bad} expected exit 2, got {code_bad}: {err_bad}"
        );
        assert!(err_bad.contains("CV_THREADS"), "{err_bad}");
    }

    // `--threads 1` succeeds and indexes all sessions, even if `CV_THREADS` is invalid (`--threads` overrides).
    let (ok1, code1, out1, err1) = w.cv_env(
        &["index", "--threads", "1", "--exact", "--json"],
        &[("CV_THREADS", "bogus")],
    );
    assert!(ok1 && code1 == 0, "expected exit 0, got {code1}: {out1}\n{err1}");
    let parsed1: serde_json::Value = serde_json::from_str(&out1).unwrap();
    assert_eq!(parsed1["indexed"].as_u64(), Some(6));
    assert_eq!(frozen_total(&w, "zqthreadpool42"), 6);

    // `CV_THREADS=2` succeeds on incremental + rebuild passes.
    let (ok2, code2, out2, err2) = w.cv_env(&["index", "--rebuild", "--exact", "--json"], &[("CV_THREADS", "2")]);
    assert!(ok2 && code2 == 0, "expected exit 0, got {code2}: {out2}\n{err2}");
    let parsed2: serde_json::Value = serde_json::from_str(&out2).unwrap();
    assert_eq!(parsed2["indexed"].as_u64(), Some(6));
    assert_eq!(parsed2["changed"].as_u64(), Some(6));
}

/// The first search on a home without an index, and an agent's hook afterwards, each start one
/// refresh that nobody waits for; it runs on its own and what it indexed answers.
#[test]
fn a_search_or_a_hook_starts_the_refresh_and_does_not_wait_for_it() {
    let w = World::new("index-by-itself");
    w.write_session("first", &[claude::user("first", "u1", TS, "zqfirstword")]);
    let on = [("CV_NO_REFRESH", "")];
    let coverage = || -> Option<serde_json::Value> {
        serde_json::from_slice(&fs::read(w.cv_home.join("tantivy-2/coverage.json")).ok()?).ok()
    };
    // The end of a refresh is the wait it leaves in the turn file it held.
    let settled = |began_after: i64| {
        for _ in 0..600 {
            if let Some(as_of) = coverage()
                .and_then(|c| c["as_of"].as_i64())
                .filter(|at| *at >= began_after)
            {
                let turn = fs::File::open(w.cv_home.join(".refresh.lock")).unwrap();
                if turn.try_lock().is_ok() {
                    return as_of;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("no refresh finished: {:?}", coverage());
    };
    let (ok, _, _, err) = w.cv_env(&["search", "zqfirstword"], &on);
    assert!(ok, "{err}");
    let first = settled(0);
    assert_eq!(frozen_total(&w, "zqfirstword"), 1);

    // It rests: neither the next search nor a hook starts another.
    w.write_session("second", &[claude::user("second", "u1", TS, "zqsecondword")]);
    let event = r#"{"hook_event_name":"PreToolUse","session_id":"s","cwd":"/","tool_name":"Bash","tool_input":{}}"#;
    let hook = || w.cv_full(&["hook", "retired", "--harness", "claude"], &on, Some(event));
    assert!(w.cv_env(&["search", "zqsecondword"], &on).0 && hook().0);
    assert_eq!(coverage().unwrap()["began"].as_i64(), Some(first));
    // Rested, the hook alone is enough.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    fs::write(w.cv_home.join(".refresh.lock"), "0").unwrap();
    assert!(hook().0);
    settled(first + 1);
    assert_eq!(frozen_total(&w, "zqsecondword"), 1);
}

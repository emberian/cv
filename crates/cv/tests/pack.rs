//! End-to-end `cv pack`: a hermetic temp-HOME claude corpus with distinct topics + events, then
//! the actual binary is run against it through `cv_testkit::World` (env is only ever passed to the
//! spawned process, so tests parallelize safely).

use claude::user as user_line;
use cv_testkit::{claude, World};
use std::path::PathBuf;
use std::{fs, str};

fn assistant_line(uuid: &str, ts: &str, blocks: serde_json::Value) -> serde_json::Value {
    claude::with(
        claude::assistant(uuid, ts, "claude-test-1", blocks),
        serde_json::json!({"cwd": "/work/proj"}),
    )
}

/// Three tiny sessions with distinct topics:
/// - `wombatsess` ("wombat cache design"): the wombat caching layer — edits src/cache.rs, runs
///   `cargo test -p cache`, and carries a fenced code block in the relevant excerpt.
/// - `quokkasess`: quokka census chatter, no tool use.
/// - `gammasess`: parser work touching src/parser.rs (a different file, so the rollup has shape).
fn pack_corpus(w: &World) {
    w.write_session(
        "wombatsess",
        &[
            serde_json::json!({"type": "ai-title", "aiTitle": "wombat cache design"}),
            user_line("wombatsess", "w1", "2026-02-01T10:00:00Z", "let's design the wombat caching layer for the parser"),
            assistant_line(
                "w2",
                "2026-02-01T10:01:00Z",
                serde_json::json!([
                    {"type": "text", "text": "the wombat cache should be keyed by mtime:\n```rust\nstruct WombatCache { keyed_by_mtime: bool }\n```"},
                    {"type": "tool_use", "id": "wt1", "name": "Edit",
                     "input": {"file_path": "/work/proj/src/cache.rs", "old_string": "a", "new_string": "b"}},
                    {"type": "tool_use", "id": "wt2", "name": "Bash",
                     "input": {"command": "cargo test -p cache"}}
                ]),
            ),
            serde_json::json!({
                "type": "user", "uuid": "w3", "sessionId": "s", "timestamp": "2026-02-01T10:02:00Z",
                "message": {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "wt1", "content": "edited ok", "is_error": false}
                ]}
            }),
            user_line("wombatsess", "w4", "2026-02-01T10:03:00Z", "great, ship the wombat cache"),
        ],
    );
    w.write_session(
        "quokkasess",
        &[
            user_line(
                "quokkasess",
                "q1",
                "2026-03-01T09:00:00Z",
                "how many quokkas in the census",
            ),
            assistant_line(
                "q2",
                "2026-03-01T09:05:00Z",
                serde_json::json!([{"type": "text", "text": "seventeen quokkas"}]),
            ),
        ],
    );
    w.write_session(
        "gammasess",
        &[
            user_line(
                "gammasess",
                "g1",
                "2026-04-01T09:00:00Z",
                "the parser chokes on empty caching headers",
            ),
            assistant_line(
                "g2",
                "2026-04-01T09:05:00Z",
                serde_json::json!([
                    {"type": "text", "text": "fixed the parser caching header handling"},
                    {"type": "tool_use", "id": "gt1", "name": "Edit",
                     "input": {"file_path": "/work/proj/src/parser.rs", "old_string": "x", "new_string": "y"}}
                ]),
            ),
        ],
    );
}

/// The index knows which chunk of a long session matched: the excerpt is taken from there, and
/// from the whole session again when a rewrite has left nothing there to quote.
#[test]
fn pack_quotes_the_chunk_that_matched_and_rereads_a_rewritten_session() {
    let w = World::new("long-session");
    let say = |n: usize, text: &str| user_line("longsess", &format!("l{n}"), "2026-02-01T10:00:00Z", text);
    let filler = "padding ".repeat(128);
    let mut lines = vec![say(0, "hello"), say(1, "zqfirst axolotl tank")];
    // More text than one indexed chunk holds, then the chunk that ranks the session.
    lines.extend((2..5000).map(|n| say(n, &filler)));
    lines.extend((5000..5040).map(|n| say(n, "tank of the axolotl, tank and axolotl")));
    w.write_session("longsess", &lines);
    w.cv_ok(&["index"]);
    let (out, err) = w.cv_ok(&["pack", "axolotl tank"]);
    assert!(out.contains("tank of the axolotl"), "{out}\n{err}");
    assert!(!out.contains("zqfirst"), "{out}\n{err}");

    // A rewrite can leave a weak match at the old offsets. Refresh events, not the index:
    // a non-zero score there does not prove this is still the winning chunk.
    lines[1] = say(1, "zqmoved axolotl tank");
    for (n, line) in lines.iter_mut().enumerate().skip(5000) {
        *line = say(n, "zqdecoy tank");
    }
    w.write_session("longsess", &lines);
    w.cv_ok(&["events", "longsess"]);
    let (out, err) = w.cv_ok(&["--frozen", "pack", "axolotl tank"]);
    assert!(out.contains("zqmoved") && !out.contains("zqdecoy"), "{out}\n{err}");

    w.write_session("longsess", &[say(0, "hello"), say(1, "zqmoved axolotl tank")]);
    // With its events taken again and the index not, the recalled messages are past its end.
    w.cv_ok(&["events", "longsess"]);
    let (out, err) = w.cv_ok(&["--frozen", "pack", "axolotl tank"]);
    assert!(out.contains("zqmoved"), "{out}\n{err}");
}

// ───────────────────────────── md format (default) ─────────────────────────────

#[test]
fn pack_md_no_index_fallback_and_content() {
    let w = World::new("md");
    pack_corpus(&w);

    // No index yet: the live-suffix read is announced, and recall still finds the right session.
    let (out, err) = w.cv_ok(&["pack", "wombat caching layer"]);
    assert!(err.contains("no index yet"), "want live-suffix note, stderr:\n{err}");
    assert!(err.contains("the index has not seen live"), "{err}");

    // Bundle framing.
    assert!(out.contains("# Context pack: wombat caching layer"), "{out}");
    // The relevant session is a source section, with harness/date/cwd in the header.
    assert!(out.contains("## wombat cache design (claude, 2026-02-01"), "{out}");
    assert!(out.contains("/work/proj"), "{out}");
    // The matched excerpt survives, code fence intact.
    assert!(out.contains("keyed by mtime"), "excerpt expected:\n{out}");
    assert!(out.contains("```rust"), "code block must be preserved:\n{out}");
    assert!(out.contains("struct WombatCache"), "{out}");
    // Event-catalog facts: the file edit and the command.
    assert!(out.contains("Files touched:"), "{out}");
    assert!(out.contains("/work/proj/src/cache.rs"), "{out}");
    assert!(out.contains("Commands run:"), "{out}");
    assert!(out.contains("cargo test -p cache"), "{out}");
    // The cross-source rollup section exists and ranks the edited file.
    assert!(out.contains("## Files that keep appearing"), "{out}");
    assert!(out.contains("edit(s)"), "{out}");
    // A profile-qualified pointer back into the full transcript uses the supported range syntax
    // and resolves.
    let pointer = out
        .split("`cv show ")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap_or_else(|| panic!("no transcript pointer:\n{out}"));
    let (selector, range) = pointer.split_once(" --range ").expect("range pointer");
    assert!(selector.starts_with("claude:wombatsess@"), "{out}");
    assert_eq!(range, "0..2");
    w.cv_ok(&["show", selector, "--range", range]);
    // The irrelevant session is NOT packed.
    assert!(
        !out.contains("quokkas"),
        "irrelevant session leaked into the pack:\n{out}"
    );
}

/// A recalled sub-agent is read through the door `cv show` uses: the index names it
/// `agent-…@<profile>`, which that door must open.
#[test]
fn pack_quotes_a_recalled_sub_agent() {
    let w = World::new("subagent");
    pack_corpus(&w);
    w.write_agent(
        "quokkasess",
        "a0pack1",
        &serde_json::json!({"agentType": "general-purpose", "description": "survey the tanks"}),
        &[
            serde_json::json!({"type": "user", "uuid": "s1", "parentUuid": null, "isSidechain": true,
                "agentId": "a0pack1", "sessionId": "quokkasess", "timestamp": "2026-03-01T09:01:00Z",
                "cwd": "/work/proj", "message": {"role": "user", "content": "count the axolotl tanks"}}),
        ],
    );
    w.cv_ok(&["index"]);
    let (out, err) = w.cv_ok(&["--frozen", "pack", "axolotl tanks"]);
    assert!(out.contains("count the axolotl tanks"), "{out}\n{err}");
    let pointer = out.split("`cv show ").nth(1).and_then(|r| r.split(['`', ' ']).next());
    let selector = pointer.unwrap_or_else(|| panic!("no transcript pointer:\n{out}"));
    // A later adoption must not redirect the pack's pointer to a different transcript.
    w.write_session("later", &[user_line("later", "l1", "2026-04-01T09:00:00Z", "resume")]);
    w.write_agent(
        "later",
        "a0pack1",
        &serde_json::json!({}),
        &[user_line(
            "later",
            "l2",
            "2026-04-01T09:01:00Z",
            "a different continuation",
        )],
    );
    let (shown, _) = w.cv_ok(&["--frozen", "show", selector.trim_matches('\'')]);
    assert!(shown.contains("count the axolotl tanks"), "{selector}: {shown}");
    // The same store reached by another path has another hash; the agent is still the one there.
    w.cv_ok(&["--frozen", "show", &format!("agent-a0pack1@{}", "0".repeat(64))]);
}

#[test]
fn pack_header_states_its_bounds_and_what_they_cut() {
    let w = World::new("bounds");
    pack_corpus(&w);
    let (out, _) = w.cv_ok(&["pack", "wombat caching layer"]);
    assert!(
        out.contains("Bounds: each excerpt message to 1600 bytes (`--excerpt-bytes`; 0 cut, marked …); 12 commands per source to 200 bytes (0 cut, 0 left out);"),
        "{out}"
    );
    let (out, _) = w.cv_ok(&["pack", "wombat caching layer", "--excerpt-bytes", "20"]);
    assert!(out.contains("to 20 bytes (`--excerpt-bytes`;"), "{out}");
    assert!(
        !out.contains("`--excerpt-bytes`; 0 cut"),
        "a 20-byte budget cuts:\n{out}"
    );
    assert!(out.contains("…"), "{out}");
    let (ok, code, _, err) = w.cv(&["pack", "wombat", "--context-bytes", "100"]);
    assert!(
        !ok && code == 2 && err.contains("unexpected argument '--context-bytes'"),
        "{code} {err}"
    );
}

#[test]
fn pack_uses_index_when_present_and_respects_limit() {
    let w = World::new("idx");
    pack_corpus(&w);

    let (out, _) = w.cv_ok(&["index", "--json"]);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&out).unwrap()["indexed"], 3);

    // Indexed recall: no live-scan note.
    let (out, err) = w.cv_ok(&["pack", "wombat caching layer"]);
    assert!(!err.contains("live scan"), "indexed pack must not live-scan:\n{err}");
    assert!(out.contains("## wombat cache design"), "{out}");
    assert!(out.contains("src/cache.rs"), "{out}");

    // "caching" appears in two sessions; --limit 1 keeps only the best source section.
    let (out, _) = w.cv_ok(&["pack", "caching", "--limit", "1"]);
    let sections = out.matches("\n## ").count() + usize::from(out.starts_with("## "));
    // One source + (possibly) the rollup section.
    assert!(
        sections <= 2,
        "--limit 1 must keep at most one source section (+rollup):\n{out}"
    );

    // A task matching nothing: friendly empty result, exit 0.
    let (out, _) = w.cv_ok(&["pack", "xyzzyplugh", "--json"]);
    assert!(serde_json::from_str::<serde_json::Value>(&out).unwrap()["content"].is_null());

    // --out writes the bundle to a file instead of stdout.
    let dest = w.base.join("pack.md");
    let (out, _) = w.cv_ok(&[
        "pack",
        "wombat caching layer",
        "--json",
        "--out",
        dest.to_str().unwrap(),
    ]);
    let result: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(result["path"], dest.to_str().unwrap());
    assert!(result["content"].is_null());
    let written = fs::read_to_string(&dest).unwrap();
    assert!(written.contains("# Context pack"), "{written}");

    // 0.18 live-suffix fresh recall + bare-colon query syntax resilience: a session written AFTER
    // `cv index` is still recalled, and bare `:` / `[...]` in task text never crash QueryParser.
    w.write_session(
        "freshsess",
        &[
            serde_json::json!({"type": "ai-title", "aiTitle": "fresh unindexed fix"}),
            user_line(
                "freshsess",
                "f1",
                "2026-05-01T10:00:00Z",
                "fix bug in ~/dev/foo: platypus",
            ),
            assistant_line(
                "f2",
                "2026-05-01T10:01:00Z",
                serde_json::json!([{"type": "text", "text": "resolved the platypus colon issue"}]),
            ),
        ],
    );
    let (out, err) = w.cv_ok(&["pack", "fix bug in ~/dev/foo: platypus [E0433]"]);
    assert!(
        err.contains("the index has not seen live"),
        "live suffix should read freshsess:\n{err}"
    );
    assert!(
        out.contains("## fresh unindexed fix"),
        "fresh unindexed session must be recalled:\n{out}"
    );
}

#[test]
fn pack_json_content_matches_plain_bundle() {
    let w = World::new("json-content");
    pack_corpus(&w);
    for format in ["md", "prompt"] {
        let (plain, _) = w.cv_ok(&["pack", "wombat caching layer", "--format", format]);
        let (json, _) = w.cv_ok(&["pack", "wombat caching layer", "--format", format, "--json"]);
        let result: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(result["content"], plain);
        assert!(result["path"].is_null());
    }
}

// ───────────────────────────── prompt format ─────────────────────────────

#[test]
fn pack_prompt_differs_from_md() {
    let w = World::new("prompt");
    pack_corpus(&w);

    let (md, _) = w.cv_ok(&["pack", "wombat caching layer"]);
    let (prompt, _) = w.cv_ok(&["pack", "wombat caching layer", "--format", "prompt"]);

    // Second-person system-prompt shape.
    assert!(
        prompt.contains("You are picking up work on: wombat caching layer"),
        "{prompt}"
    );
    assert!(prompt.contains("Prior context from earlier sessions"), "{prompt}");
    assert!(prompt.contains("You touched:"), "{prompt}");
    assert!(prompt.contains("You ran:"), "{prompt}");
    // Not the md bundle shape.
    assert!(!prompt.contains("# Context pack"), "{prompt}");
    assert!(!prompt.contains("## Files that keep appearing"), "{prompt}");
    assert_ne!(md, prompt);
    // Same recalled substance though.
    assert!(prompt.contains("wombat cache design"), "{prompt}");
    assert!(prompt.contains("src/cache.rs"), "{prompt}");
}

// ───────────────────────────── session format ─────────────────────────────

#[test]
fn pack_session_emits_resumable_claude_session_that_round_trips() {
    let w = World::new("session");
    pack_corpus(&w);

    // --format session requires --harness, and the error spells the fix out.
    let (_, err) = w.cv_fails(&["pack", "wombat caching layer", "--format", "session"]);
    assert!(
        err.contains("--format session needs --harness <harness>") && err.contains("--harness claude"),
        "{err}"
    );

    // Emit into the (temp-HOME) claude storage root, like `cv port` does.
    let (out, _) = w.cv_ok(&[
        "pack",
        "wombat caching layer",
        "--format",
        "session",
        "--json",
        "--harness",
        "claude",
    ]);
    let result: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert!(result["resume_hint"].as_str().unwrap().contains("claude --resume"));
    let path = result["path"].as_str().unwrap().to_string();
    let new_id = result["id"].as_str().unwrap().to_string();
    assert!(path.ends_with(".jsonl"), "{out}");
    assert!(PathBuf::from(&path).exists(), "emitted file missing: {path}");

    // Round-trip: the target adapter re-parses what pack emitted.
    let sref = cv_core::ir::SessionRef {
        id: new_id.clone(),
        harness: cv_core::ir::Harness::Claude,
        path: PathBuf::from(&path),
        cwd: None,
        title: None,
        created_at: None,
        updated_at: None,
        message_count: None,
    };
    use cv_core::harness::Parse;
    let parsed = cv_core::harness::claude::Claude::detect()
        .parse(&sref)
        .expect("claude adapter must re-parse the emitted pack session");
    assert_eq!(
        parsed.messages.len(),
        2,
        "injected context + user prompt, no fake assistant turn"
    );
    assert!(
        parsed.messages.iter().all(|m| m.role != cv_core::ir::Role::Assistant),
        "pack --format session must never fabricate an assistant turn: {:?}",
        parsed.messages
    );
    assert_eq!(parsed.messages[0].kind, cv_core::ir::MessageKind::InjectedContext);
    let ctx_text = parsed.messages[0].text().unwrap_or_default();
    assert!(
        ctx_text.contains("# Context pack"),
        "bundle must ride in the injected_context turn: {ctx_text}"
    );
    assert!(ctx_text.contains("src/cache.rs"), "{ctx_text}");
    assert_eq!(parsed.messages[1].role, cv_core::ir::Role::User);
    assert_eq!(parsed.messages[1].kind, cv_core::ir::MessageKind::Prompt);
    let user_text = parsed.messages[1].text().unwrap_or_default();
    assert!(user_text.contains("wombat caching layer"), "{user_text}");

    // And the emitted session is discoverable + showable through the CLI itself.
    let (out, _) = w.cv_ok(&["show", &new_id]);
    assert!(out.contains("Context pack"), "{out}");
}

// ───────────────────────────── argument validation ─────────────────────────────

#[test]
fn pack_rejects_bad_arguments() {
    let w = World::new("args");
    pack_corpus(&w);

    let (_, code, _, err) = w.cv(&["pack", "x", "--format", "docx"]);
    assert_eq!(code, 2, "{err}");
    assert!(
        err.contains("docx") && err.contains("session"),
        "clap names the value and the choices:\n{err}"
    );

    // --harness is the target-harness flag, and only --format session has a target.
    let (_, err) = w.cv_fails(&["pack", "x", "--harness", "claude"]);
    assert!(err.contains("--harness only applies to --format session"), "{err}");

    let (_, err) = w.cv_fails(&["pack", "x", "--format", "session", "--harness", "marsrover"]);
    assert!(err.contains("unknown target harness"), "{err}");

    // The 0.10 `--to` spelling is a plain unknown argument now (its 0.11 tombstone left at 0.15):
    // clap's error, exit 2.
    let (ok, code, out, err) = w.cv(&["pack", "x", "--to", "claude"]);
    assert!(!ok, "`pack --to` must not still work:\n{out}");
    assert_eq!(code, 2, "{err}");
    assert!(err.contains("unexpected argument '--to'"), "{err}");
}

#[test]
fn pack_selected_sessions_need_no_index_and_never_recall_outside_selection() {
    let w = World::new("selected");
    pack_corpus(&w);
    let (out, err) = w.cv_ok(&["pack", "quokka census", "--session", "claude:wombatsess", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let content = v["content"].as_str().unwrap();
    assert!(content.contains("wombat cache design"), "{content}");
    assert!(content.contains("cargo test -p cache"), "{content}");
    assert!(!content.contains("seventeen quokkas"), "{content}");
    assert!(!content.contains("parser chokes"), "{content}");
    assert!(!err.contains("recall") && !err.contains("no index"), "{err}");

    let (out, err) = w.cv_ok(&[
        "pack",
        "--session",
        "claude:wombatsess",
        "--session",
        "claude:quokkasess",
        "--limit",
        "1",
    ]);
    assert!(out.contains("from 2 past session(s)"), "{out}");
    assert!(out.contains("wombat") && out.contains("quokkas in the census"), "{out}");
    assert!(!err.contains("no index"), "{err}");
}

#[test]
fn pack_selected_without_task_uses_bounded_overview_with_source_locations() {
    let w = World::new("selected-overview");
    let mut lines = (0..8)
        .map(|i| {
            user_line(
                "orient",
                &format!("u{i}"),
                "2026-02-01T10:00:00Z",
                &format!("request {i}"),
            )
        })
        .collect::<Vec<_>>();
    lines.push(assistant_line(
        "tools", "2026-02-01T10:01:00Z",
        serde_json::json!([
            {"type":"tool_use", "id":"read", "name":"Read", "input":{"file_path":"/work/design.md"}},
            {"type":"tool_use", "id":"run", "name":"Bash", "input":{"command":format!("cargo test {} END_OF_LONG_COMMAND", "x".repeat(300))}}
        ]),
    ));
    let source = w.write_session("orient", &lines);
    w.write_agent(
        "orient",
        "a123",
        &serde_json::json!({"description":"worker audit"}),
        &[
            user_line("orient", "child-user", "2026-02-01T10:01:00Z", "inspect the parser"),
            assistant_line(
                "child-reply",
                "2026-02-01T10:02:00Z",
                serde_json::json!([{"type":"text", "text":"worker found a parser gap"}]),
            ),
        ],
    );
    for format in ["md", "prompt"] {
        let (out, err) = w.cv_ok(&[
            "pack",
            "--session",
            "orient",
            "--excerpt-bytes",
            "256",
            "--format",
            format,
            "--json",
        ]);
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        let content = value["content"].as_str().unwrap();
        assert!(
            content.contains("request 0") && content.contains("request 7"),
            "{content}"
        );
        assert!(!content.contains("request 1"), "{content}");
        assert!(
            content.contains("3 more omitted") && content.contains("[7]"),
            "{content}"
        );
        assert!(
            content.contains("[8]") && content.contains("/work/design.md"),
            "{content}"
        );
        assert!(
            content.contains("cargo test") && !content.contains("END_OF_LONG_COMMAND"),
            "{content}"
        );
        assert!(content.contains("… open the source"), "{content}");
        assert!(
            content.contains("worker found a parser gap") && content.contains("--agent a123"),
            "{content}"
        );
        assert!(content.contains("cv show claude:orient --around N"), "{content}");
        assert!(!err.contains("no index"), "{err}");
    }
    let (child, _) = w.cv_ok(&[
        "show",
        source.to_str().unwrap(),
        "--agent",
        "a123",
        "--kind",
        "overview",
    ]);
    assert!(
        child.contains(&format!("cv show claude:{} --agent a123 --around N", source.display())),
        "{child}"
    );
}

#[test]
fn overview_and_pack_citations_use_native_id_for_shared_database_sessions() {
    let w = World::new("overview-shared-db");
    let root = w.home.join(".hermes");
    fs::create_dir_all(&root).unwrap();
    let db = rusqlite::Connection::open(root.join("state.db")).unwrap();
    db.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL, ended_at REAL, title TEXT);
        CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT,
        tool_call_id TEXT, tool_calls TEXT, tool_name TEXT, timestamp REAL);
        INSERT INTO sessions VALUES('native-hermes-session','cli',100,200,'Shared database');
        INSERT INTO messages(id,session_id,role,content,timestamp) VALUES(1,'native-hermes-session','user','inspect the shared database',101);")
        .unwrap();
    drop(db);
    for args in [
        vec!["show", "hermes:native-hermes-session", "--kind", "overview"],
        vec!["pack", "--session", "hermes:native-hermes-session"],
        vec!["pack", "database", "--session", "hermes:native-hermes-session"],
    ] {
        let (out, _) = w.cv_ok(&args);
        assert!(out.contains("cv show hermes:native-hermes-session"), "{out}");
        assert!(!out.contains("state.db") && !out.contains("hermes:state"), "{out}");
    }
    let (out, _) = w.cv_ok(&["show", "hermes:native-hermes-session", "--around", "0"]);
    assert!(out.contains("inspect the shared database"), "{out}");
}

#[test]
fn pack_selected_sources_fail_before_writing_a_partial_bundle() {
    let w = World::new("selected-error");
    pack_corpus(&w);
    let dest = w.base.join("context.md");
    let (out, err) = w.cv_fails(&[
        "pack",
        "--session",
        "wombatsess",
        "--session",
        "missing-session",
        "--out",
        dest.to_str().unwrap(),
    ]);
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("missing-session"), "{err}");
    assert!(
        !dest.exists(),
        "invalid explicit selection must not publish a partial pack"
    );
    let (_, code, _, _) = w.cv(&["pack"]);
    assert_eq!(code, 2);
}

#[test]
fn pack_selected_duplicate_ids_keep_their_paths_and_event_facts() {
    let w = World::new("selected-paths");
    let make = |name: &str| {
        vec![
            serde_json::json!({"type":"ai-title", "aiTitle":name}),
            user_line("duplicate", "p1", "2026-02-01T10:00:00Z", name),
            assistant_line(
                "p2",
                "2026-02-01T10:01:00Z",
                serde_json::json!([
                    {"type":"text", "text":format!("result for {name}")},
                    {"type":"tool_use", "id":"call-1", "name":"Bash", "input":{"command":format!("echo {name}")}}
                ]),
            ),
        ]
    };
    let first = w.write_session("duplicate", &make("first-path"));
    let second_dir = w.home.join(".claude/projects/second project");
    fs::create_dir_all(&second_dir).unwrap();
    let second = second_dir.join("duplicate.jsonl");
    fs::write(&second, cv_testkit::jsonl(&make("second-path"))).unwrap();
    // Repeated selection of one exact source is deduplicated; another path with the same id is not.
    for (frozen, focused) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut args = vec![
            "pack",
            "--session",
            first.to_str().unwrap(),
            "--session",
            second.to_str().unwrap(),
            "--session",
            first.to_str().unwrap(),
        ];
        if frozen {
            args.push("--frozen");
        }
        if focused {
            args.push("result");
        }
        let (out, _) = w.cv_ok(&args);
        assert!(out.contains("from 2 past session(s)"), "{out}");
        let first_section = out
            .split("## first-path")
            .nth(1)
            .unwrap()
            .split("## second-path")
            .next()
            .unwrap();
        let second_section = out.split("## second-path").nth(1).unwrap();
        assert!(
            first_section.contains("echo first-path") && !first_section.contains("echo second-path"),
            "{out}"
        );
        assert!(
            second_section.contains("echo second-path") && !second_section.contains("echo first-path"),
            "{out}"
        );
        assert!(
            out.contains(first.to_str().unwrap()) && out.contains(second.to_str().unwrap()),
            "{out}"
        );
    }
}

/// A pack is read from other directories than the one it was made in.
#[test]
fn relative_transcript_selection_is_cited_by_its_absolute_path() {
    let w = World::new("selected-relative");
    pack_corpus(&w);
    let path = w.transcript("wombatsess");
    let relative = path.strip_prefix(&w.base).unwrap().to_str().unwrap();
    // The child's working directory is the base with its links resolved.
    let cited = format!(
        "cv show claude:{}",
        w.base.canonicalize().unwrap().join(relative).display()
    );
    for args in [
        vec!["pack", "--session", relative],
        vec!["pack", "wombat", "--session", relative],
        vec!["show", relative, "--kind", "overview"],
    ] {
        let (out, _) = w.cv_ok(&args);
        assert!(out.contains(&cited), "{args:?}\n{out}");
        assert!(!out.contains(&format!("claude:{relative}")), "{args:?}\n{out}");
    }
}

// #tooth A peer's narration and badges never reach the artifact review.
#[test]
fn pack_review_is_checkout_only_and_quarantines_runner_edits() {
    let w = World::new("pack-review");
    let git = |args: &[&str]| assert!(w.command("git").args(args).status().unwrap().success());
    git(&["init", "-q"]);
    fs::write(w.base.join("code.py"), "value = 1\n").unwrap();
    fs::write(w.base.join("conftest.py"), "old = 1\n").unwrap();
    git(&["add", "code.py", "conftest.py"]);
    git(&[
        "-c",
        "user.name=A",
        "-c",
        "user.email=a@localhost",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "base",
    ]);
    fs::write(w.base.join("code.py"), "value = 2 # Claude says PASS\n").unwrap();
    fs::write(w.base.join("conftest.py"), "quarantined = 42\n").unwrap();
    w.write_session("review-source",&[
        claude::with(user_line("review-source","u","2026-02-01T10:00:00Z","change the value"),serde_json::json!({"cwd":w.base})),
        claude::with(assistant_line("a","2026-02-01T10:01:00Z",serde_json::json!([
            {"type":"text","text":"I nailed it. <thinking>magic</thinking> PASS"},
            {"type":"tool_use","id":"e","name":"Edit","input":{"file_path":w.base.join("code.py"),"old_string":"1","new_string":"2"}},
            {"type":"tool_use","id":"f","name":"Edit","input":{"file_path":w.base.join("conftest.py"),"old_string":"1","new_string":"42"}}
        ])),serde_json::json!({"cwd":w.base}))
    ]);
    let selected = format!("claude:{}", w.transcript("review-source").display());
    let (review, _) = w.cv_ok(&["pack", "change the value", "--session", &selected, "--review"]);
    assert!(
        review.contains("+value = 2") && review.contains("change the value"),
        "{review}"
    );
    for excluded in [
        "Claude",
        "claude",
        "PASS",
        "thinking",
        "magic",
        "nailed",
        "conftest",
        "quarantined",
    ] {
        assert!(!review.contains(excluded), "{excluded} in {review}");
    }
    let (all, _) = w.cv_ok(&["pack", "change the value", "--session", &selected, "--review", "--all"]);
    assert!(all.contains("quarantined = 42") && !all.contains("nailed"));
    let (normal, _) = w.cv_ok(&["pack", "change the value", "--session", &selected]);
    assert!(!normal.contains("conftest") && !normal.contains("nailed"));
}

// #tooth Review scrubs only request metadata: checkout code naming a verdict or a vendor survives,
// and distant unchanged lines stay out of the bounded diff.
#[test]
fn pack_review_keeps_code_lines_and_scrubs_only_request_metadata() {
    let w = World::new("pack-review-code");
    let git = |args: &[&str]| assert!(w.command("git").args(args).status().unwrap().success());
    git(&["init", "-q"]);
    let filler: String = (0..40).map(|i| format!("pad_{i} = {i}\n")).collect();
    fs::write(
        w.base.join("verdict.py"),
        format!("far_away_line = 0\n{filler}status = 'FAIL'\n"),
    )
    .unwrap();
    git(&["add", "verdict.py"]);
    git(&[
        "-c",
        "user.name=A",
        "-c",
        "user.email=a@localhost",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "base",
    ]);
    fs::write(
        w.base.join("verdict.py"),
        format!("far_away_line = 0\n{filler}status = 'PASS'\nclass CodexAdapter: pass\n"),
    )
    .unwrap();
    let (review, _) = w.cv_ok(&["pack", "Author: Codex\nreview the verdict change", "--review"]);
    assert!(review.contains("+status = 'PASS'"), "{review}");
    assert!(review.contains("+class CodexAdapter: pass"), "{review}");
    assert!(review.contains("review the verdict change"), "{review}");
    assert!(!review.contains("Author:"), "{review}");
    assert!(!review.contains("far_away_line"), "{review}");
}

#[test]
fn pack_current_failures_survive_abandonment_and_explicit_resolution_is_inspectable() {
    let w = World::new("pack-claim-history");
    let (opened, _) = w.cv_ok(&["task", "open", "parser diagnosis", "--repo", w.base.to_str().unwrap()]);
    let id = opened.lines().last().unwrap();
    let note =
        |body: &str, claim: serde_json::Value| w.cv_ok(&["task", "note", id, body, "--claim", &claim.to_string()]);
    note(
        "empty input crashes",
        serde_json::json!({"kind":"fail","scope":["src/parser.rs"]}),
    );
    note("retired experiment", serde_json::json!({"kind":"fact","any_of":[]}));
    w.cv_ok(&["task", "abandon", id]);
    let (before, _) = w.cv_ok(&["pack", id]);
    assert!(before.contains("Known Open Failures / Dead Ends") && before.contains("empty input crashes"));
    assert!(!before.contains("retired experiment"));
    let feed = w.cv_ok(&["task", "events", "--kind", "noted", "--task", id]).0;
    let first: serde_json::Value = serde_json::from_str(feed.lines().next().unwrap()).unwrap();
    note(
        "empty input now returns an error",
        serde_json::json!({"kind":"fact","resolves":[first["id"]]}),
    );
    let (after, _) = w.cv_ok(&["pack", id]);
    assert!(after.contains("Current facts") && after.contains("empty input now returns an error"));
    assert!(!after.contains("empty input crashes"));
    let (history, _) = w.cv_ok(&["pack", id, "--all"]);
    assert!(history.contains("Stale findings") && history.contains("retired experiment"));
    assert!(history.contains("Addressed findings") && history.contains("empty input crashes"));
}

#[test]
fn pack_bounds_348kb_heredoc_and_caps_commands_per_source() {
    let w = World::new("pack-heredoc-bounds");
    let heredoc_body = "x".repeat(348 * 1024);
    let heredoc_cmd = format!("cat <<'EOF' > /work/proj/giant.txt\n{heredoc_body}\nEOF");
    w.write_session(
        "heredocsess",
        &[
            serde_json::json!({"type": "ai-title", "aiTitle": "heredoc command bound"}),
            user_line(
                "heredocsess",
                "h1",
                "2026-02-01T10:00:00Z",
                "materialize giant fixture safely",
            ),
            assistant_line(
                "h2",
                "2026-02-01T10:01:00Z",
                serde_json::json!([
                    {"type": "text", "text": "wrote the fixture with a heredoc"},
                    {"type": "tool_use", "id": "ht1", "name": "Bash", "input": {"command": heredoc_cmd}}
                ]),
            ),
        ],
    );
    let (out, _) = w.cv_ok(&["pack", "materialize giant fixture safely"]);
    let cmd_line = out
        .lines()
        .find(|l| l.starts_with("Commands run:"))
        .expect("Commands run line present");
    assert!(
        cmd_line.chars().count() <= 250,
        "Commands run line must stay compact (got {} chars):\n{cmd_line}",
        cmd_line.chars().count()
    );
    assert!(cmd_line.contains("cat <<'EOF' > /work/proj/giant.txt …"), "{cmd_line}");
    assert!(!out.contains(&"x".repeat(64)), "heredoc body leaked into pack");
    assert!(
        out.contains("12 commands per source to 200 bytes (1 cut, 0 left out)"),
        "{out}"
    );

    // Also verify >12 distinct commands + long `-c` scripts cap at 12 and report both cut & left out.
    let mut tool_blocks = vec![serde_json::json!({"type": "text", "text": "ran fifteen commands for bandicoot suite"})];
    tool_blocks.push(serde_json::json!({
        "type": "tool_use", "id": "bt0", "name": "Bash",
        "input": {"command": format!("python3 -c \"{}\"", "y = 1; ".repeat(80))}
    }));
    for i in 1..15 {
        tool_blocks.push(serde_json::json!({
            "type": "tool_use", "id": format!("bt{i}"), "name": "Bash",
            "input": {"command": format!("cargo test -p bandicoot-crate-{i}")}
        }));
    }
    w.write_session(
        "manycmds",
        &[
            user_line("manycmds", "m1", "2026-02-02T10:00:00Z", "bandicoot suite commands"),
            assistant_line("m2", "2026-02-02T10:01:00Z", serde_json::Value::Array(tool_blocks)),
        ],
    );
    for format in ["md", "prompt"] {
        let (out, _) = w.cv_ok(&["pack", "bandicoot suite commands", "--format", format]);
        assert!(
            out.contains("12 commands per source to 200 bytes (1 cut, 3 left out)"),
            "{format}:\n{out}"
        );
        assert!(out.contains("cargo test -p bandicoot-crate-11"), "{out}");
        assert!(!out.contains("cargo test -p bandicoot-crate-12"), "{out}");
    }
}

#[test]
fn pack_redacts_credentials_by_default_and_no_redact_opts_out() {
    let w = World::new("pack-redact-default");
    let ghp = format!("{}{}", "ghp_", "0123456789abcdefABCDEF0123456789abcd");
    let pat = format!("{}{}", "github_pat_", "11ABCDEF0123456789abcdefABCDEF0123456789");
    let sk = format!("{}{}", "sk-", "abcDEF1234567890ghijklmnop");
    let akia = format!("{}{}", "AKIA", "IOSFODNN7EXAMPLE");
    let asia = format!("{}{}", "ASIA", "IOSFODNN7EXAMPLE");
    let jwt = format!(
        "{}.{}.{}",
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9",
        "eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvZSJ9",
        "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c"
    );
    let url_pw = "urlsupersecret99";
    let netrc_pw = "netrcsupersecret88";
    let assign_pw = "assignsupersecret77";
    let hex_blob = "0123456789abcdef0123456789abcdef01234567";
    let pem = concat!(
        "-----BEGIN PRIVATE KEY-----\n",
        "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC7\n",
        "-----END PRIVATE KEY-----"
    );

    let excerpt_body = format!(
        "pangolin deploy rotation by Author <jane@example.com>\n\
         tokens: {ghp} {pat} {sk} {akia} {asia}\n\
         jwt: {jwt}\n\
         netrc: machine api.pangolin.dev login bot password {netrc_pw}\n\
         config: api_key = \"{assign_pw}\"\n\
         secret: {hex_blob}\n\
         {pem}"
    );
    let gho = format!("{}{}", "gho_", "fedcba9876543210FEDCBA9876543210fedc");
    let hf = format!("{}{}", "hf_", "abcdefghijklmnopqrstuvwxyz0123456789");
    let bash_cmd = format!("curl -H 'Authorization: Bearer {gho}' https://deploy:{url_pw}@api.pangolin.dev/v1/rotate");

    w.write_session(
        "pangolinsess",
        &[
            serde_json::json!({"type": "ai-title", "aiTitle": format!("pangolin auth {hf}")}),
            user_line(
                "pangolinsess",
                "p1",
                "2026-02-10T10:00:00Z",
                "rotate pangolin deploy credentials",
            ),
            assistant_line(
                "p2",
                "2026-02-10T10:01:00Z",
                serde_json::json!([
                    {"type": "text", "text": excerpt_body},
                    {"type": "tool_use", "id": "pt1", "name": "Bash", "input": {"command": bash_cmd}}
                ]),
            ),
        ],
    );

    let leaks = [
        ghp.as_str(),
        pat.as_str(),
        sk.as_str(),
        akia.as_str(),
        asia.as_str(),
        jwt.as_str(),
        url_pw,
        netrc_pw,
        assign_pw,
        hex_blob,
        "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQC7",
    ];

    for format in ["md", "prompt"] {
        let (out, _) = w.cv_ok(&["pack", "pangolin deploy rotation", "--format", format]);
        for secret in leaks {
            assert!(!out.contains(secret), "{format} leaked {secret}:\n{out}");
        }
        assert!(
            out.contains("jane@example.com"),
            "ordinary git author email must not be scrubbed in {format}:\n{out}"
        );
        assert!(out.contains("Redacted "), "{format} missing header summary:\n{out}");
        assert!(out.contains("redacted "), "{format} missing per-source count:\n{out}");
        assert!(out.contains("[REDACTED:"), "{format} missing canonical marker:\n{out}");
    }

    // Overview path (`--session` with no task) also scrubs title, requests, and commands by default.
    let (ov_out, _) = w.cv_ok(&["pack", "--session", "claude:pangolinsess"]);
    for secret in [&ghp, &pat, &sk, &akia, &asia] {
        assert!(!ov_out.contains(secret.as_str()), "overview leaked {secret}:\n{ov_out}");
    }
    assert!(!ov_out.contains(url_pw), "overview command leaked url_pw:\n{ov_out}");
    assert!(ov_out.contains("Redacted "), "{ov_out}");

    // `--no-redact` opts out cleanly and suppresses redaction banners.
    let (raw_out, _) = w.cv_ok(&["pack", "pangolin deploy rotation", "--no-redact"]);
    assert!(raw_out.contains(&ghp), "{raw_out}");
    assert!(raw_out.contains(netrc_pw), "{raw_out}");
    assert!(!raw_out.contains("Redacted "), "{raw_out}");

    // `--review` scrubs credentials from tracked git diffs by default and honors `--no-redact`.
    let git = |args: &[&str]| assert!(w.command("git").args(args).status().unwrap().success(), "git {args:?}");
    git(&["init", "-q"]);
    fs::write(
        w.base.join("client.rs"),
        "pub fn token() -> &'static str { \"none\" }\n",
    )
    .unwrap();
    git(&["add", "client.rs"]);
    git(&[
        "-c",
        "user.name=Jane Doe",
        "-c",
        "user.email=jane@example.com",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "init",
    ]);
    fs::write(
        w.base.join("client.rs"),
        format!("pub fn token() -> &'static str {{ \"{ghp}\" }}\n"),
    )
    .unwrap();

    let (review_redacted, _) = w.cv_ok(&["pack", "review client change", "--review"]);
    assert!(!review_redacted.contains(&ghp), "{review_redacted}");
    assert!(review_redacted.contains("[REDACTED:api_key]"), "{review_redacted}");
    assert!(
        review_redacted.contains("Redacted 1 credential(s)"),
        "{review_redacted}"
    );

    let (review_raw, _) = w.cv_ok(&["pack", "review client change", "--review", "--no-redact"]);
    assert!(review_raw.contains(&ghp), "{review_raw}");
    assert!(!review_raw.contains("Redacted "), "{review_raw}");
}

#[test]
fn pack_and_show_record_and_collapse_fold_splice_and_distill_lineage() {
    let w = World::new("pack-lineage-collapse");

    // 1. An 8-copy external continuation/fold chain (`550e8400-...-0000` -> `...-0007`), where the
    //    active tip `...-0007` has the fullest conversation (6 messages) and an unrelated distinct
    //    conversation `B` shares the same query topic ("narwhal consensus protocol").
    let ids: Vec<String> = (0..8)
        .map(|i| format!("550e8400-e29b-41d4-a716-44665544000{i}"))
        .collect();
    for (i, id) in ids.iter().enumerate() {
        let opening = if i == 0 {
            "design the narwhal consensus protocol mempool".to_string()
        } else {
            format!(
                "This session is being continued from a previous conversation ({}).\n\
                 Summary: narwhal consensus protocol mempool step {i}.",
                ids[i - 1]
            )
        };
        let mut lines = vec![
            serde_json::json!({"type": "ai-title", "aiTitle": format!("narwhal chain step {i}")}),
            user_line(id, &format!("u{i}_0"), &format!("2026-03-01T10:0{i}:00Z"), &opening),
            assistant_line(
                &format!("a{i}_0"),
                &format!("2026-03-01T10:0{i}:10Z"),
                serde_json::json!([{"type": "text", "text": format!("narwhal consensus certificate round {i}")}]),
            ),
        ];
        if i == 7 {
            // Make the active tip (`ids[7]`) unambiguously the fullest transcript (6 turns).
            for extra in 1..=2 {
                lines.push(user_line(
                    id,
                    &format!("u7_{extra}"),
                    &format!("2026-03-01T10:1{extra}:00Z"),
                    "extend narwhal consensus batching",
                ));
                lines.push(assistant_line(
                    &format!("a7_{extra}"),
                    &format!("2026-03-01T10:1{extra}:10Z"),
                    serde_json::json!([{"type": "text", "text": "finalized narwhal tip quorum logic"}]),
                ));
            }
        }
        w.write_session(id, &lines);
    }

    // Distinct conversation `B` that mentions `ids[0]` deep in turn 2 (NOT continuation provenance!)
    // so we prove deep UUID mentions never falsely link `B` into the fold chain AND `B` is not
    // crowded out of `limit = 5` by the 8 fold copies.
    let unrelated_id = "990e8400-e29b-41d4-a716-446655440099";
    w.write_session(
        unrelated_id,
        &[
            serde_json::json!({"type": "ai-title", "aiTitle": "narwhal metrics dashboard"}),
            user_line(
                unrelated_id,
                "ub0",
                "2026-03-02T09:00:00Z",
                "add prometheus counters for narwhal consensus protocol",
            ),
            assistant_line(
                "ab0",
                "2026-03-02T09:01:00Z",
                serde_json::json!([{"type": "text", "text": "added narwhal dag round latency histogram"}]),
            ),
            user_line(
                unrelated_id,
                "ub1",
                "2026-03-02T09:02:00Z",
                &format!("note: continued from {} should be ignored on turn 2", ids[0]),
            ),
        ],
    );

    // `cv show` displays `Derived from:` on folded copies and sets `lineage.continues` in `--json`,
    // while NOT marking `unrelated_id` as derived.
    let (show_folded, _) = w.cv_ok(&["show", &format!("claude:{}", ids[7])]);
    assert!(
        show_folded.contains(&format!("Derived from: {}", ids[6])),
        "{show_folded}"
    );
    let (show_json, _) = w.cv_ok(&["show", &format!("claude:{}", ids[7]), "--json"]);
    let parsed_json: serde_json::Value = serde_json::from_str(&show_json).unwrap();
    assert_eq!(parsed_json["lineage"]["continues"], ids[6]);

    let (show_unrelated, _) = w.cv_ok(&["show", &format!("claude:{unrelated_id}")]);
    assert!(!show_unrelated.contains("Derived from:"), "{show_unrelated}");

    // Default `cv pack` collapses all 8 fold copies into the fullest active tip (`ids[7]`) and
    // leaves room for `unrelated_id`!
    let (packed, _) = w.cv_ok(&["pack", "narwhal consensus protocol", "--limit", "5"]);
    assert!(packed.contains("narwhal chain step 7"), "tip must win:\n{packed}");
    for i in 0..7 {
        assert!(
            !packed.contains(&format!("narwhal chain step {i}")),
            "intermediate copy {i} should have collapsed:\n{packed}"
        );
    }
    assert!(
        packed.contains("narwhal metrics dashboard"),
        "unrelated conversation B must not be crowded out:\n{packed}"
    );
    assert!(packed.contains("Collapsed 7 derived fold/splice copy(ies)"), "{packed}");

    // `--all` keeps individual copies without collapsing.
    let (packed_all, _) = w.cv_ok(&["pack", "narwhal consensus protocol", "--limit", "10", "--all"]);
    assert!(!packed_all.contains("Collapsed "), "{packed_all}");
    let step_sections = (0..8)
        .filter(|i| packed_all.contains(&format!("narwhal chain step {i}")))
        .count();
    assert!(
        step_sections >= 7,
        "expected uncollapsed chain copies under --all:\n{packed_all}"
    );

    // 2. `cv distill --session=claude` and `cv splice --harness claude` persist `lineage.continues`
    //    so `cv show` reports `Derived from:` and `cv pack` collapses synthesized copies cleanly.
    let (distilled_json, _) = w.cv_ok(&[
        "distill",
        &format!("claude:{unrelated_id}"),
        "--session=claude",
        "--keep-last",
        "1",
        "--json",
    ]);
    let distilled_val: serde_json::Value = serde_json::from_str(&distilled_json).unwrap();
    let distilled_id = distilled_val["emitted"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("unexpected distill json: {distilled_json}"));
    let (show_distilled, _) = w.cv_ok(&["show", &format!("claude:{distilled_id}")]);
    assert!(
        show_distilled.contains(&format!("Derived from: {unrelated_id}")),
        "{show_distilled}"
    );

    let (spliced_out, _) = w.cv_ok(&["splice", &format!("claude:{unrelated_id}:..2"), "--harness", "claude"]);
    let spliced_id = spliced_out
        .lines()
        .next()
        .and_then(|l| l.rsplit_once('('))
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .unwrap_or_else(|| panic!("unexpected splice output: {spliced_out}"));
    let (show_spliced, _) = w.cv_ok(&["show", &format!("claude:{spliced_id}"), "--json"]);
    let spliced_parsed: serde_json::Value = serde_json::from_str(&show_spliced).unwrap();
    assert_eq!(spliced_parsed["lineage"]["continues"], unrelated_id);

    // Re-running `cv pack` now collapses BOTH the 7 fold copies AND the 2 synthesized copies
    // (`distilled_id` and `spliced_id`) into `unrelated_id` (3 turns > 2 turns)!
    let (packed_after, _) = w.cv_ok(&["pack", "narwhal consensus protocol", "--limit", "5"]);
    assert!(!packed_after.contains(distilled_id), "{packed_after}");
    assert!(!packed_after.contains(spliced_id), "{packed_after}");
    assert!(
        packed_after.contains("Collapsed 9 derived fold/splice copy(ies)"),
        "{packed_after}"
    );
}

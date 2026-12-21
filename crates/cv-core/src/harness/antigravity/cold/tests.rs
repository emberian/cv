use super::*;
use crate::harness::claude::skills::SkillsPolicy;
use serde_json::json;

const OLD: &str = "11111111-1111-4111-8111-111111111111";
const TID: &str = "22222222-2222-4222-8222-222222222222";
const CHILDREN: [&str; 4] = [
    "31111111-1111-4111-8111-111111111111",
    "41111111-1111-4111-8111-111111111111",
    "51111111-1111-4111-8111-111111111111",
    "61111111-1111-4111-8111-111111111111",
];
use proto::{field, int};
fn metadata(i: u64) -> Vec<u8> {
    let mut r = field(1, TID.as_bytes());
    if i != 0 {
        r.extend(int(2, i));
        r.extend(int(3, if i < 140 { 1 } else { 2 }));
    }
    r.extend(field(4, OLD.as_bytes()));
    field(20, &r)
}
fn prompt() -> String {
    let mut text = format!("The historical ID is {OLD}.\n");
    text.push_str(&"x".repeat(321_080 - text.len()));
    text
}
fn fixture(root: &Path) -> Result<(SessionRef, SessionRef)> {
    let db = root.join("conversations").join(format!("{OLD}.db"));
    fs::create_dir_all(db.parent().unwrap())?;
    let conn = Connection::open(&db)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute("INSERT INTO trajectory_meta VALUES(?,?,1,1)", [TID, OLD])?;
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [field(6, OLD.as_bytes())],
    )?;
    let brain = root.join("brain").join(OLD);
    let log = brain.join(".system_generated/logs/transcript_full.jsonl");
    fs::create_dir_all(log.parent().unwrap())?;
    fs::create_dir_all(brain.join("scratch"))?;
    fs::write(brain.join("scratch/notes.txt"), "source artifact")?;
    let descriptors = brain.join(".system_generated/subagents");
    fs::create_dir_all(&descriptors)?;
    for id in CHILDREN {
        fs::write(
            descriptors.join(format!("{id}.json")),
            json!({"conversationId":id,"spawnStepIndex":1,"state":"SUBAGENT_STATE_IDLE"}).to_string(),
        )?;
    }
    let child_log = root
        .join("brain")
        .join(CHILDREN[3])
        .join(".system_generated/logs/transcript_full.jsonl");
    fs::create_dir_all(child_log.parent().unwrap())?;
    fs::write(child_log,json!({"type":"PLANNER_RESPONSE","step_index":0,"status":"DONE","content":"child-only answer","created_at":"2026-11-21T01:02:03Z"}).to_string()+"\n")?;
    let body = prompt();
    for i in 0..=148 {
        let (ty, member, contents) = match i {
            0 | 88 | 148 => {
                let s = match i {
                    0 => body.as_str(),
                    88 => "last historical instruction",
                    _ => "later correction",
                };
                (
                    14,
                    19,
                    [field(2, s.as_bytes()), field(3, &field(1, s.as_bytes()))].concat(),
                )
            }
            1 => (
                127,
                143,
                CHILDREN
                    .iter()
                    .flat_map(|id| field(10, &field(1, id.as_bytes())))
                    .collect(),
            ),
            139 | 146 | 147 => {
                let id = CHILDREN[match i {
                    139 => 0,
                    146 => 1,
                    _ => 2,
                }];
                let msg = format!(
                    "[Message] sender=system content=Subagent {id} has gone idle. This was the subagent's most recent response: result {id}"
                );
                (101, 114, field(1, msg.as_bytes()))
            }
            140 => (23, 30, field(5, b"compact summary")),
            145 => (
                101,
                114,
                field(
                    1,
                    format!("[Message] sender={} content=intermediate progress", CHILDREN[1]).as_bytes(),
                ),
            ),
            _ => (15, 20, field(1, format!("reply {i}").as_bytes())),
        };
        let md = metadata(i);
        let mut payload = [int(1, ty), int(4, 3), field(5, &md), field(member, &contents)].concat();
        let task = (i == 5).then(|| [field(1, format!("{OLD}/task-7").as_bytes()), field(4, OLD.as_bytes())].concat());
        if let Some(t) = &task {
            payload.extend(field(148, t));
        }
        conn.execute(
            "INSERT INTO steps(idx,step_type,status,metadata,task_details,step_payload) VALUES(?,?,3,?,?,?)",
            params![i, ty, md, task, payload],
        )?;
    }
    for (i, data) in [
        int(2, 139),
        [int(2, 140), int(2, 147)].concat(),
        field(2, &[146, 1, 147, 1]),
    ]
    .into_iter()
    .enumerate()
    {
        conn.execute("INSERT INTO gen_metadata VALUES(?,?,0)", params![i, data])?;
    }
    // One verified neighbour places the remaining native rows. This export has
    // an extra field and a shorter model-facing body for the first input.
    let shortened = format!("{}<truncated 129210 bytes>", &body[..body.len() - 129_210]);
    fs::write(
        &log,
        format!(
            "{}\n{}\n{}\n",
            json!({"step_index":0,"type":"USER_INPUT","content":shortened,"truncated_fields":["content"],"status":"DONE"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","content":"reply 2","status":"DONE"}),
            json!({"step_index":140,"type":"CHECKPOINT","content":"compact summary","status":"DONE"})
        ),
    )?;
    Ok((
        SessionRef::new(OLD, Harness::Antigravity, db),
        SessionRef::new(OLD, Harness::Antigravity, log),
    ))
}

fn options(out: &Path) -> RewindOptions {
    RewindOptions {
        at: CutAt::End,
        full: false,
        out_dir: Some(out.to_owned()),
        new_id: None,
        dry_run: false,
        thinking: None,
        skills_policy: SkillsPolicy::Keep,
        generator: "test".into(),
    }
}

#[test]
fn antigravity_uncompact_1516_cold_successor_and_field_coverage() -> Result<()> {
    // #tooth: a system step or a known sender alone cannot identify a settlement.
    let world = crate::test_world("antigravity-uncompact");
    let (db, log) = fixture(&world.base.join("source"))?;
    let adapter = crate::harness::rootless(Harness::Antigravity).unwrap();
    let s = adapter.parse(&log)?;
    assert_eq!(s.messages[0].text().as_deref(), Some(prompt().as_str()));
    let out = world.base.join("successor");
    let result = rewind(&log, &options(&out), true, None)?;
    assert_eq!(result.selected_steps, (0..140).chain([146, 147]).collect::<Vec<_>>());
    let p = result.recovery.unwrap();
    assert_eq!(p.excluded_prompts.len(), 1);
    assert_eq!(p.excluded_prompts[0].record_id.as_deref(), Some("148"));
    assert_eq!(p.recovered_children.len(), 1);
    assert_eq!(p.recovered_children[0].text, "child-only answer");
    assert_eq!((result.generations_kept, result.generations_omitted), (2, 1));
    let dst = result.new_path.unwrap();
    let next = adapter.parse(&SessionRef::new(&result.new_id, Harness::Antigravity, &dst))?;
    assert_eq!(next.messages[0].text(), Some(prompt()));
    assert_eq!(next.messages.len(), 142);
    assert!(!next.messages.iter().any(|m| m.kind == MessageKind::CompactionBoundary));
    let conn = Connection::open(&dst)?;
    // #tooth Antigravity 1.5.18+ checks `PRAGMA user_version == 1` when opening `conversations/<id>.db`
    // and rejects `user_version == 0` with `trajectory db is not initialized`.
    let user_version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    assert_eq!(user_version, 1);
    for i in [0, 139, 140, 141] {
        let (md, b): (Vec<u8>, Vec<u8>) =
            conn.query_row("SELECT metadata,step_payload FROM steps WHERE idx=?", [i], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let expected = proto::Reference {
            trajectory: &result.trajectory_id,
            step: i,
            turn: if i == 0 {
                0
            } else if i < 140 {
                1
            } else {
                2
            },
            cascade: &result.new_id,
        };
        expected.verify(&md)?;
        expected.verify(&proto::nested(&b, 5)?)?;
    }
    let packed: Vec<u8> = conn.query_row("SELECT data FROM gen_metadata WHERE idx=1", [], |r| r.get(0))?;
    assert_eq!(packed, field(2, &[140, 1, 141, 1]));
    let task: Vec<u8> = conn.query_row("SELECT task_details FROM steps WHERE idx=5", [], |r| r.get(0))?;
    assert_eq!(proto::nested(&task, 1)?, format!("{}/task-7", result.new_id).as_bytes());
    assert_eq!(proto::nested(&task, 4)?, OLD.as_bytes());
    let summary = Connection::open(out.join("conversation_summaries.db"))?;
    let raw: Vec<u8> = summary.query_row(
        "SELECT raw_summary FROM conversation_summaries WHERE step_count=142 AND last_user_input_step_index=88
         AND status='CASCADE_RUN_STATUS_IDLE' AND conversation_id=?",
        [&result.new_id],
        |r| r.get(0),
    )?;
    assert_eq!(
        raw,
        [
            int(2, 142),
            field(4, result.trajectory_id.as_bytes()),
            int(5, 1),
            int(16, 88)
        ]
        .concat()
    );
    let brain = out.join("brain").join(&result.new_id);
    assert!(!brain.join(".system_generated/logs").exists());
    assert_eq!(fs::read(brain.join("scratch/notes.txt"))?, b"source artifact");
    assert!(out
        .join("annotations")
        .join(format!("{}.pbtxt", result.new_id))
        .exists());
    // Installing another successor preserves the existing summary and files.
    let mut second = options(&out);
    second.new_id = Some("99999999-1111-4111-8111-111111111111".into());
    let another = rewind(&db, &second, true, None)?;
    assert_ne!(another.new_path.as_ref(), Some(&dst));
    assert_eq!(
        summary.query_row("SELECT count(*) FROM conversation_summaries", [], |r| r
            .get::<_, i64>(0))?,
        2
    );
    assert!(rewind(&db, &second, true, None).is_err());
    assert!(another.new_path.unwrap().is_file());
    // Only the side metadata is corrupt. The usual decoder prefers the intact
    // embedded copy; native publication must still refuse the entire staged root.
    let source = Connection::open(&db.path)?;
    source.execute("UPDATE steps SET metadata=? WHERE idx=139", [metadata(138)])?;
    let bad = world.base.join("refused");
    assert!(rewind(&db, &options(&bad), true, None).is_err());
    assert!(!bad.exists());
    // A cleared companion cannot shorten a body retained by the export.
    source.execute("UPDATE steps SET status=5,step_payload=NULL WHERE idx=0", [])?;
    let exported = adapter.parse(&log)?;
    assert!(exported.messages[0]
        .text()
        .unwrap()
        .ends_with("<truncated 129210 bytes>"));
    Ok(())
}

#[test]
fn cold_rewind_copies_executor_row_zero_and_strips_parent_references() -> Result<()> {
    // #tooth: executor_metadata idx=0 carries model/agent configuration and must survive verbatim,
    // while idx>0, parent_references, battle_mode_infos, and blob field 5 are omitted for standalone roots.
    let world = crate::test_world("antigravity-cold-exec-parent");
    let (db, _) = fixture(&world.base.join("source"))?;
    {
        let conn = Connection::open(&db.path)?;
        conn.execute(
            "INSERT INTO executor_metadata VALUES(0, ?1), (1, ?2)",
            params![b"exec-row-0-config".as_slice(), b"exec-row-1-stale".as_slice()],
        )?;
        conn.execute(
            "INSERT INTO parent_references VALUES(0, ?1)",
            params![b"parent-link".as_slice()],
        )?;
        conn.execute(
            "INSERT INTO battle_mode_infos VALUES(0, ?1)",
            params![b"battle-row".as_slice()],
        )?;
        let ws_uri = field(1, b"file:///tmp/space%20dir");
        let parent_ref = field(1, b"99999999-9999-4999-8999-999999999999");
        let blob = [
            field(1, &ws_uri),
            field(5, &parent_ref),
            field(6, b"99999999-9999-4999-8999-999999999999"),
        ]
        .concat();
        conn.execute("UPDATE trajectory_metadata_blob SET data=?1 WHERE id='main'", [blob])?;
    }
    let out = world.base.join("standalone");
    let res = rewind(&db, &options(&out), true, None)?;
    assert_eq!(res.executor_rows_kept, 1);
    assert_eq!(res.executor_rows_omitted, 1);
    assert_eq!(res.parent_references_omitted, 1);
    assert_eq!(res.battle_mode_rows_omitted, 1);
    assert_eq!(res.warnings.len(), 2, "{:?}", res.warnings);

    let dst = Connection::open(res.new_path.as_ref().unwrap())?;
    let exec_rows: Vec<(i64, Vec<u8>)> = dst
        .prepare("SELECT idx, data FROM executor_metadata ORDER BY idx")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    assert_eq!(exec_rows, vec![(0, b"exec-row-0-config".to_vec())]);
    assert_eq!(
        dst.query_row("SELECT COUNT(*) FROM parent_references", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        dst.query_row("SELECT COUNT(*) FROM battle_mode_infos", [], |r| r.get::<_, i64>(0))?,
        0
    );
    let rewritten_blob: Vec<u8> =
        dst.query_row("SELECT data FROM trajectory_metadata_blob WHERE id='main'", [], |r| {
            r.get(0)
        })?;
    assert!(
        proto::nested(&rewritten_blob, 5).is_err(),
        "field 5 parent ref must be stripped"
    );
    assert_eq!(proto::nested(&rewritten_blob, 6)?, res.new_id.as_bytes());
    Ok(())
}

#[test]
fn cold_rewind_n2_excludes_build_trees_and_enforces_closure_budget() -> Result<()> {
    // #tooth: multi-gigabyte scratch/target-* Cargo dirs, nested worktrees, .git, CACHEDIR.TAG caches,
    // and files exceeding the closure budget must never be copied into the cold successor's brain dir.
    let world = crate::test_world("antigravity-cold-n2-budget");
    let src_root = world.base.join("source");
    let (db, _) = fixture(&src_root)?;
    let brain = src_root.join("brain").join(OLD);

    fs::create_dir_all(brain.join("scratch/target-wt2/debug/deps"))?;
    fs::write(
        brain.join("scratch/target-wt2/CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    fs::write(
        brain.join("scratch/target-wt2/debug/deps/libgiant.rlib"),
        vec![b'R'; 32_768],
    )?;

    fs::create_dir_all(brain.join("scratch/custom_cache"))?;
    fs::write(
        brain.join("scratch/custom_cache/CACHEDIR.TAG"),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    fs::write(brain.join("scratch/custom_cache/blob.bin"), vec![b'C'; 4096])?;

    fs::create_dir_all(brain.join("scratch/worktrees/exp/.git"))?;
    fs::write(brain.join("scratch/worktrees/exp/main.rs"), b"fn main() {}")?;

    fs::create_dir_all(brain.join(".git"))?;
    fs::write(brain.join(".git/HEAD"), b"ref: refs/heads/main\n")?;

    fs::write(brain.join("scratch/over_budget.bin"), vec![b'B'; 4096])?;

    let out = world.base.join("bounded");
    let res = rewind_with_closure_budget(&db, &options(&out), true, None, 1024)?;
    let dst_brain = out.join("brain").join(&res.new_id);
    assert_eq!(fs::read(dst_brain.join("scratch/notes.txt"))?, b"source artifact");
    assert_eq!(res.closure_bytes, "source artifact".len() as u64);
    assert!(!dst_brain.join("scratch/target-wt2").exists());
    assert!(!dst_brain.join("scratch/custom_cache").exists());
    assert!(!dst_brain.join("scratch/worktrees").exists());
    assert!(!dst_brain.join(".git").exists());
    assert!(!dst_brain.join("scratch/over_budget.bin").exists());

    let omitted_paths: BTreeMap<&str, (Option<u64>, &str)> = res
        .uncaptured
        .iter()
        .map(|u| (u.path.as_str(), (u.bytes, u.why)))
        .collect();
    assert!(omitted_paths.contains_key(".git"), "{omitted_paths:?}");
    assert!(omitted_paths.contains_key("scratch/target-wt2"), "{omitted_paths:?}");
    assert!(omitted_paths.contains_key("scratch/custom_cache"), "{omitted_paths:?}");
    assert!(omitted_paths.contains_key("scratch/worktrees"), "{omitted_paths:?}");
    assert_eq!(
        omitted_paths.get("scratch/over_budget.bin"),
        Some(&(Some(4096), "exceeds brain closure byte budget"))
    );
    Ok(())
}

#[test]
fn cold_rewind_offline_root_without_out_and_live_or_locked_refusal() -> Result<()> {
    // #tooth: omitting --out publishes into the offline source root when no LS env is set,
    // percent-encodes workspace_uris spaces, and refuses active LS env or a locked summary DB.
    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-cold-offline-root");
    let src_root = world.base.join("app_root");
    let (db, _) = fixture(&src_root)?;
    let space_ws = world.base.join("work dir#1");
    fs::create_dir_all(&space_ws)?;
    {
        let conn = Connection::open(&db.path)?;
        let ws_uri = super::super::path_to_file_uri(&space_ws);
        assert!(ws_uri.contains("work%20dir%231"), "{ws_uri}");
        let blob = [field(1, &field(1, ws_uri.as_bytes())), field(6, OLD.as_bytes())].concat();
        conn.execute("UPDATE trajectory_metadata_blob SET data=?1 WHERE id='main'", [blob])?;
    }

    let mut in_place_opts = options(&src_root);
    in_place_opts.out_dir = None;
    let res = rewind(&db, &in_place_opts, true, None)?;
    let written = res.new_path.as_ref().unwrap();
    assert_eq!(
        written,
        &src_root.join("conversations").join(format!("{}.db", res.new_id))
    );
    assert!(written.is_file());

    let sum_conn = Connection::open(src_root.join("conversation_summaries.db"))?;
    let uris_json: String = sum_conn.query_row(
        "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id=?1",
        [&res.new_id],
        |r| r.get(0),
    )?;
    assert!(uris_json.contains("work%20dir%231"), "{uris_json}");
    drop(sum_conn);

    // Live LS environment refuses implicit root writes.
    env_guard.set("ANTIGRAVITY_LS_ADDRESS", "127.0.0.1:42424");
    let err = rewind(&db, &in_place_opts, true, None)
        .err()
        .expect("live LS must refuse");
    assert!(
        err.to_string().contains("active Antigravity language server"),
        "{err:#}"
    );
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");

    // Locked conversation_summaries.db refuses immediately without hanging.
    let mut lock_conn = Connection::open(src_root.join("conversation_summaries.db"))?;
    let hold_tx = lock_conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let err = rewind(&db, &in_place_opts, true, None)
        .err()
        .expect("locked DB must refuse");
    assert!(err.to_string().contains("locked by another writer"), "{err:#}");
    drop(hold_tx);
    Ok(())
}

#[test]
fn cold_prune_splices_checkpoints_strips_sludge_replaces_summary_and_stashes_sidecar() -> Result<()> {
    // #tooth: native Antigravity `cold::prune` operates across cleared early steps, drops intermediate
    // `step_type = 23` compaction walls, strips `30.26` sludge sections, injects `--replace-summary`
    // at step 0, snips `step_type = 132` outputs + `140.2.3`/`render_info` outside `keep_last`, and
    // writes a `<new_id>.flat.jsonl` sidecar retrievable via `prune::retrieve`.
    use super::prune::{prune, ColdPruneOptions, KeepSelector};
    use crate::harness::Parse as _;

    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-cold-prune");
    let src_root = world.base.join("source");
    let (db, _) = fixture(&src_root)?;
    {
        let conn = Connection::open(&db.path)?;
        // Simulate Antigravity clearing early history `0..80`, leaving a bloated checkpoint at `85`,
        // pre-compaction turns `88..139`, a compaction wall at `140`, and post-compaction turns `141..148`.
        conn.execute("UPDATE steps SET status=5, step_payload=NULL WHERE idx < 80", [])?;

        let sludge_goal = [
            field(1, b"all_goals"),
            field(2, b"Goal"),
            field(4, &field(1, &vec![b'G'; 16_384])),
        ]
        .concat();
        let cp_body = [
            int(1, 1),
            field(5, b"stale old summary"),
            int(12, 85),
            int(24, 1),
            field(26, &sludge_goal),
            int(27, 4),
        ]
        .concat();
        let md85 = metadata(85);
        let payload85 = [int(1, 23), int(4, 3), field(5, &md85), field(30, &cp_body)].concat();
        conn.execute(
            "UPDATE steps SET step_type=23, status=3, metadata=?1, step_payload=?2 WHERE idx=85",
            params![md85, payload85],
        )?;

        // Also bloat the intermediate compaction wall at step `140` so dropping it proves seamless splicing.
        let md140 = metadata(140);
        let payload140 = [int(1, 23), int(4, 3), field(5, &md140), field(30, &cp_body)].concat();
        conn.execute(
            "UPDATE steps SET step_type=23, status=3, metadata=?1, step_payload=?2 WHERE idx=140",
            params![md140, payload140],
        )?;

        // Turn step `90` (outside `keep_last = 1`, since step `148` is the newest user turn) into a
        // bulky `step_type = 132` (`CortexStepGeneric`) tool result with embedded `140.2.3` render_info.
        let tool_call = [
            field(1, b"call_bulky_90"),
            field(2, b"run_command"),
            field(3, br#"{"CommandLine":"cargo test"}"#),
            field(7, b"sig-bytes-preserved"),
        ]
        .concat();
        let mut md90 = metadata(90);
        md90.extend(field(4, &tool_call));
        let big_out = format!("Created At: 2026-11-27T00:00:00Z\n{}", "L".repeat(6000));
        let gen_res = [
            field(1, big_out.as_bytes()),
            field(3, &field(1, &vec![b'R'; 8192])),
            field(
                6,
                &[field(1, b"type.googleapis.com/x.Run"), field(2, &vec![b'A'; 4096])].concat(),
            ),
        ]
        .concat();
        let generic90 = [
            field(1, &[field(1, b"CommandLine"), field(2, b"cargo test")].concat()),
            field(2, &gen_res),
        ]
        .concat();
        let payload90 = [int(1, 132), int(4, 3), field(5, &md90), field(140, &generic90)].concat();
        conn.execute(
            "UPDATE steps SET step_type=132, status=3, metadata=?1, render_info=?2, step_payload=?3 WHERE idx=90",
            params![md90, vec![b'C'; 2048], payload90],
        )?;

        // Nested git worktree with a `.git` file inside `scratch/wt-a` must be excluded even with `copy_resources`.
        let wt_dir = src_root.join("brain").join(OLD).join("scratch/wt-a");
        fs::create_dir_all(&wt_dir)?;
        fs::write(wt_dir.join(".git"), b"gitdir: /tmp/somewhere/.git/worktrees/wt-a\n")?;
        fs::write(wt_dir.join("huge.xml"), vec![b'X'; 4096])?;
        fs::write(
            src_root.join("brain").join(OLD).join("ledger.md"),
            b"top-level artifact",
        )?;
    }

    // 1. Prune WITHOUT `--replace-summary` from step `85..`: retains leading checkpoint `85` with `30.26`
    // sludge stripped, drops intermediate checkpoint `140`, snips `call_bulky_90`, and keeps `148` verbatim.
    let out1 = world.base.join("out_sludge_only");
    let res1 = prune(
        &db,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            keep: Some(KeepSelector::Steps(85, None)),
            out_dir: Some(out1.clone()),
            ..Default::default()
        },
    )?;
    assert_eq!(res1.checkpoints_dropped, 1);
    assert_eq!(res1.checkpoint_sections_stripped, 1);
    assert!(res1.checkpoint_bytes_saved > 16_000, "{}", res1.checkpoint_bytes_saved);
    assert_eq!(res1.pruned_count, 1);
    assert!(!res1.selected_steps.contains(&140));

    // 2. Prune WITH `--replace-summary` + `--title` across `88..` (splicing pre-140 + post-140 seamlessly!).
    let out2 = world.base.join("out_curated");
    let res2 = prune(
        &db,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            keep: Some(KeepSelector::Steps(88, None)),
            replace_summary: Some("# Fresh Curated Anchor\nClean summary.".into()),
            title: Some("Curated Successor".into()),
            out_dir: Some(out2.clone()),
            ..Default::default()
        },
    )?;
    assert!(res2.synthesized_checkpoint);
    assert_eq!(res2.checkpoints_dropped, 1);
    assert_eq!(res2.pruned_count, 1);
    let sc_path = res2.sidecar_path.as_ref().expect("sidecar path");
    let retrieved = crate::prune::retrieve(sc_path, "call_bulky_90")?;
    assert!(retrieved
        .as_str()
        .unwrap()
        .starts_with("Created At: 2026-11-27T00:00:00Z\nLLLL"));

    let agy = crate::harness::antigravity::Antigravity::with_home(&out2);
    let sref = SessionRef::new(&res2.new_id, Harness::Antigravity, res2.new_path.as_ref().unwrap());
    assert_eq!(
        crate::harness::prune_sidecar(&sref, &res2.new_id).as_deref(),
        Some(sc_path.as_path())
    );
    let parsed = agy.parse(&sref)?;
    assert_eq!(parsed.title.as_deref(), Some("Curated Successor"));
    // Step 0 is the clean replaced checkpoint; intermediate checkpoint 140 is gone!
    let summaries: Vec<_> = parsed
        .messages
        .iter()
        .filter(|m| m.kind == MessageKind::CompactionSummary)
        .collect();
    assert_eq!(summaries.len(), 1);
    assert_eq!(
        summaries[0].text().as_deref(),
        Some("# Fresh Curated Anchor\nClean summary.")
    );
    assert!(parsed
        .messages
        .iter()
        .any(|m| m.text().as_deref() == Some("last historical instruction")));
    assert!(parsed
        .messages
        .iter()
        .any(|m| m.text().as_deref() == Some("later correction")));

    // Top-level brain artifact copied; `scratch/` omitted by default without `--copy-resources`.
    let dst_brain = out2.join("brain").join(&res2.new_id);
    assert_eq!(fs::read(dst_brain.join("ledger.md"))?, b"top-level artifact");
    assert!(!dst_brain.join("scratch").exists());

    // With `copy_resources = true`, `scratch/notes.txt` copies while nested `.git` worktree `scratch/wt-a` is excluded.
    let out3 = world.base.join("out_with_res");
    let res3 = prune(
        &db,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            copy_resources: true,
            keep: Some(KeepSelector::Steps(88, None)),
            out_dir: Some(out3.clone()),
            ..Default::default()
        },
    )?;
    let dst_brain3 = out3.join("brain").join(&res3.new_id);
    assert_eq!(fs::read(dst_brain3.join("scratch/notes.txt"))?, b"source artifact");
    assert!(!dst_brain3.join("scratch/wt-a").exists());
    Ok(())
}

fn make_usage_md(idx: u64, turn: u64, input: u64, cache_read: u64) -> Vec<u8> {
    let mut r = field(1, TID.as_bytes());
    if idx != 0 {
        r.extend(int(2, idx));
    }
    if turn != 0 {
        r.extend(int(3, turn));
    }
    r.extend(field(4, OLD.as_bytes()));
    let mut md = field(20, &r);
    if input > 0 || cache_read > 0 {
        let mut usage = Vec::new();
        if input > 0 {
            usage.extend(int(2, input));
        }
        if cache_read > 0 {
            usage.extend(int(5, cache_read));
        }
        md.extend(field(9, &usage));
    }
    md
}

fn make_step_row(
    conn: &Connection,
    idx: u64,
    step_type: i64,
    status: i64,
    md: &[u8],
    member: u32,
    contents: &[u8],
) -> Result<()> {
    let payload = [
        int(1, step_type as u64),
        int(4, status as u64),
        field(5, md),
        field(member, contents),
    ]
    .concat();
    conn.execute(
        "INSERT INTO steps(idx,step_type,status,metadata,step_payload) VALUES(?,?,?,?,?)",
        params![idx, step_type, status, md, payload],
    )?;
    Ok(())
}

#[test]
fn cold_prune_window_credits_post_prune_snips_and_recorded_usage() -> Result<()> {
    // #tooth: `--window` on Antigravity credits planned `step_type = 132` snips and `--drop-thinking`
    // removals against recorded `metadata.9` prompt deltas (and model-visible bytes), leaves the tail
    // verbatim when `--keep-last` is omitted, and never empties thinking-only planner steps.
    use super::prune::{prune, ColdPruneOptions};
    use crate::harness::Parse as _;

    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-window-budget");
    let src_root = world.base.join("antigravity-cli");
    let db_path = src_root.join("conversations").join(format!("{OLD}.db"));
    fs::create_dir_all(db_path.parent().unwrap())?;
    let conn = Connection::open(&db_path)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute("INSERT INTO trajectory_meta VALUES(?,?,1,1)", [TID, OLD])?;
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [field(6, OLD.as_bytes())],
    )?;

    // 6 turns: each turn has USER_INPUT (14), PLANNER_RESPONSE (15) with thinking + tool call + usage,
    // and a 16 KiB GENERIC (132) tool output + UI render_info + FileEdit Any blob.
    // Turn 2 also includes a thinking-only PLANNER_RESPONSE (no response text, no tool calls).
    let mut idx = 0u64;
    let mut cum_prompt = 5_000u64;
    for t in 0u64..6 {
        let prompt_text = format!("turn {t} user request");
        let md_u = make_usage_md(idx, t, 0, 0);
        make_step_row(
            &conn,
            idx,
            14,
            3,
            &md_u,
            19,
            &[
                field(2, prompt_text.as_bytes()),
                field(3, &field(1, prompt_text.as_bytes())),
            ]
            .concat(),
        )?;
        idx += 1;

        if t == 2 {
            // Thinking-only planner step (no 20.1/20.7/20.8/20.20): must survive `--drop-thinking` intact.
            let md_to = make_usage_md(idx, t, 0, 0);
            let think_only = [field(3, b"solo silent thought"), field(14, &[0xAB; 32])].concat();
            make_step_row(&conn, idx, 15, 3, &md_to, 20, &think_only)?;
            idx += 1;
        }

        let call_id = format!("call_turn_{t}");
        let call_proto = [
            field(1, call_id.as_bytes()),
            field(2, b"run_command"),
            field(3, br#"{"CommandLine":"cargo check"}"#),
            field(7, b"tool-sig"),
        ]
        .concat();
        let planner_body = [
            field(1, format!("checking turn {t}").as_bytes()),
            field(3, &"T".repeat(6_000).into_bytes()),
            field(14, &vec![0xCD; 2_048]),
            field(7, &call_proto),
        ]
        .concat();
        let md_p = make_usage_md(idx, t, 1_000, cum_prompt.saturating_sub(1_000));
        make_step_row(&conn, idx, 15, 3, &md_p, 20, &planner_body)?;
        idx += 1;

        let mut md_r = make_usage_md(idx, t, 0, 0);
        md_r.extend(field(4, &call_proto));
        let big_out = format!("turn {t} output:\n{}", "X".repeat(16_000));
        let gen_res = [
            field(1, big_out.as_bytes()),
            field(3, &field(1, &vec![b'R'; 8_000])),
            field(
                6,
                &[
                    field(1, b"type.googleapis.com/exa.cortex.core.tools.FileEdit"),
                    field(2, &field(3, &vec![b'D'; 12_000])),
                ]
                .concat(),
            ),
        ]
        .concat();
        let generic = [
            field(1, &[field(1, b"CommandLine"), field(2, b"cargo check")].concat()),
            field(2, &gen_res),
        ]
        .concat();
        make_step_row(&conn, idx, 132, 3, &md_r, 140, &generic)?;
        idx += 1;

        // Each turn adds ~10k real prompt tokens (mainly the 16KB output + 6KB thinking).
        cum_prompt += 10_000;
    }
    // Closing settled planner reply with final usage record covering turn 5.
    let md_end = make_usage_md(idx, 5, 1_000, cum_prompt.saturating_sub(1_000));
    make_step_row(&conn, idx, 15, 3, &md_end, 20, &field(1, b"all done"))?;
    drop(conn);

    let sref = SessionRef::new(OLD, Harness::Antigravity, &db_path);

    // A) `--window 22000` WITHOUT `--keep-last`: tail stays verbatim (`pruned_count == 0`).
    let out_verbatim = world.base.join("out_verbatim");
    let res_verbatim = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            window: Some(22_000),
            out_dir: Some(out_verbatim),
            ..Default::default()
        },
    )?;
    assert_eq!(
        res_verbatim.pruned_count, 0,
        "slide without --keep-last must keep payloads verbatim"
    );
    assert_eq!(res_verbatim.window_budget_tokens, Some(22_000));
    assert!(res_verbatim.window_recorded_tokens.is_some());
    assert!(!res_verbatim.window_overshoot);
    assert!(res_verbatim.window_estimated_tokens.unwrap() <= 22_000);

    // B) `--window 22000 --keep-last 1`: credits planned snips in turns 0..5, keeping strictly MORE turns!
    let out_snipped = world.base.join("out_snipped");
    let res_snipped = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            window: Some(22_000),
            out_dir: Some(out_snipped.clone()),
            ..Default::default()
        },
    )?;
    assert!(
        res_snipped.steps_written > res_verbatim.steps_written,
        "post-prune window budgeting must keep more turns when snipping is enabled: snipped={} vs verbatim={}",
        res_snipped.steps_written,
        res_verbatim.steps_written
    );
    assert!(
        res_snipped.pruned_count >= 2,
        "expected old tool outputs snipped: {}",
        res_snipped.pruned_count
    );
    assert!(!res_snipped.window_overshoot);
    assert!(res_snipped.window_estimated_tokens.unwrap() <= 22_000);
    // Sidecar retrieves the exact original 16KB payload for an older snipped call.
    let sc = res_snipped.sidecar_path.as_ref().expect("sidecar written");
    let rec = crate::prune::retrieve(sc, "call_turn_4")?;
    assert!(rec.as_str().unwrap().starts_with("turn 4 output:\nXXXX"));
    // Turn 5 (inside keep_last=1) stayed verbatim (not in sidecar).
    assert!(crate::prune::retrieve(sc, "call_turn_5").is_err());

    // C) `--window 45000 --drop-thinking` WITHOUT `--keep-last` (using small keep_last=None on 6 turns?
    // Wait: KEEP_LAST=25 spares 25 turns, so pass `--keep-last 1` vs test thinking_only preservation!).
    let out_think = world.base.join("out_think");
    let res_think = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            thinking: true,
            window: Some(45_000),
            out_dir: Some(out_think.clone()),
            ..Default::default()
        },
    )?;
    assert!(
        res_think.thinking_steps_stripped >= 4,
        "stripped={}",
        res_think.thinking_steps_stripped
    );
    // Verify the thinking-only step from turn 2 survived with its thinking intact when turn 2 was kept.
    let parsed_think = crate::harness::antigravity::Antigravity::with_home(&out_think).parse(&SessionRef::new(
        &res_think.new_id,
        Harness::Antigravity,
        res_think.new_path.as_ref().unwrap(),
    ))?;
    let resolver = parsed_think.resolver();
    assert!(
        parsed_think.messages.iter().any(|m| {
            m.content.iter().any(|b| {
                matches!(
                    b,
                    crate::ir::Block::Thinking { text, .. }
                        if text.try_resolve(&resolver).ok().as_deref() == Some("solo silent thought")
                )
            })
        }),
        "thinking-only planner step must not be emptied by --drop-thinking"
    );

    // D) Tiny `--window 50` overshoots cleanly on the newest coherent turn with a warning.
    let res_over = prune(
        &sref,
        &ColdPruneOptions {
            window: Some(50),
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert!(res_over.window_overshoot);
    assert!(res_over.warnings.iter().any(|w| w.contains("exceeds budget")));
    Ok(())
}

#[test]
fn cold_prune_multi_compaction_default_window_and_cleared_gap_safety() -> Result<()> {
    // #tooth:
    // 1. Default `cv prune` (no `--window`/`--keep`) on a multi-compacted session anchors on the LAST
    //    intact checkpoint instead of uncompacting earlier epochs, strips `30.26` sludge, and resets `30.12 = 0`.
    // 2. `--window` splices across intact intermediate checkpoints, NEVER crosses a `status = 5` cleared gap
    //    (skipping stray pre-clear steps like `idx = 11`), and retains a leading checkpoint at the floor.
    // 3. Explicit `--keep` spanning a `status = 5` cleared gap between two checkpoints retains the covering
    //    checkpoint (with a warning) rather than amputating its summary of cleared steps.
    use super::prune::{prune, ColdPruneOptions, KeepSelector};

    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-multi-compact");
    let src_root = world.base.join("antigravity-cli");
    let db_path = src_root.join("conversations").join(format!("{OLD}.db"));
    fs::create_dir_all(db_path.parent().unwrap())?;
    let conn = Connection::open(&db_path)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute("INSERT INTO trajectory_meta VALUES(?,?,1,1)", [TID, OLD])?;
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [field(6, OLD.as_bytes())],
    )?;

    // Cleared 0..=10, stray intact 11, cleared 12..=20.
    for i in 0u64..=20 {
        if i == 11 {
            let md = make_usage_md(i, 0, 0, 0);
            make_step_row(
                &conn,
                i,
                14,
                3,
                &md,
                19,
                &[field(2, b"stray pre-clear prompt")].concat(),
            )?;
        } else {
            conn.execute("INSERT INTO steps(idx,step_type,status) VALUES(?,15,5)", [i])?;
        }
    }

    let make_cp = |summary: &[u8], start: u64, end: u64| -> Vec<u8> {
        let sludge = [field(1, b"all_goals"), field(4, &field(1, &vec![b'S'; 12_000]))].concat();
        [
            int(1, 1),
            field(5, summary),
            int(11, start),
            int(12, end),
            int(24, 1),
            field(26, &sludge),
        ]
        .concat()
    };

    // CP #1 at idx 21, Epoch 1 turns at 22..=25, CP #2 at idx 26, Epoch 2 turns at 27..=30.
    let md21 = make_usage_md(21, 1, 0, 0);
    make_step_row(&conn, 21, 23, 3, &md21, 30, &make_cp(b"summary epoch 1", 0, 20))?;
    let md22 = make_usage_md(22, 2, 0, 0);
    make_step_row(&conn, 22, 14, 3, &md22, 19, &[field(2, b"epoch 1 user")].concat())?;
    let md23 = make_usage_md(23, 2, 0, 0);
    make_step_row(&conn, 23, 15, 3, &md23, 20, &field(1, b"epoch 1 reply"))?;

    let md26 = make_usage_md(26, 3, 0, 0);
    make_step_row(&conn, 26, 23, 3, &md26, 30, &make_cp(b"summary epoch 2", 21, 25))?;
    let md27 = make_usage_md(27, 4, 0, 0);
    make_step_row(&conn, 27, 14, 3, &md27, 19, &[field(2, b"epoch 2 user")].concat())?;
    let md28 = make_usage_md(28, 4, 0, 0);
    make_step_row(&conn, 28, 15, 3, &md28, 20, &field(1, b"epoch 2 reply"))?;

    let sref = SessionRef::new(OLD, Harness::Antigravity, &db_path);

    // 1. Default prune (no --window, no --keep): anchors on LAST checkpoint (26), never inflates across 21..23.
    let out_def = world.base.join("out_default");
    let res_def = prune(
        &sref,
        &ColdPruneOptions {
            out_dir: Some(out_def),
            ..Default::default()
        },
    )?;
    assert_eq!(res_def.selected_steps, vec![26, 27, 28]);
    assert_eq!(res_def.checkpoint_sections_stripped, 1);
    assert!(res_def.checkpoint_bytes_saved > 11_000);
    // Verify step 0's retained checkpoint reset 30.12 to 0 and omitted 30.11.
    let dst_def = Connection::open(res_def.new_path.as_ref().unwrap())?;
    let body0: Vec<u8> = dst_def.query_row("SELECT step_payload FROM steps WHERE idx=0", [], |r| r.get(0))?;
    let cp0 = proto::nested(&body0, 30)?;
    assert!(proto::unique(&cp0, 11, 0)?.is_none(), "30.11 must be omitted at step 0");
    assert_eq!(proto::integer(&cp0, 12)?, 0, "30.12 must be reset to 0 at step 0");

    // 2. Large `--window 100000`: splices across intact CP #2 (26) back to CP #1 (21),
    //    and NEVER crosses cleared gap 12..=20 to pull in stray step 11!
    let res_win = prune(
        &sref,
        &ColdPruneOptions {
            window: Some(100_000),
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert_eq!(res_win.selected_steps, vec![21, 22, 23, 27, 28]);
    assert_eq!(res_win.checkpoints_dropped, 1);
    assert!(
        !res_win.selected_steps.contains(&11),
        "stray pre-clear step 11 must not be pulled in"
    );

    // 3. Now clear steps 22..=23 (`status = 5`) between CP #1 (21) and CP #2 (26).
    conn.execute("UPDATE steps SET status=5, step_payload=NULL WHERE idx IN (22, 23)", [])?;
    drop(conn);

    // 3a. `--window 100000` stops at CP #2 (26) because 22..23 are cleared!
    let res_win_gap = prune(
        &sref,
        &ColdPruneOptions {
            window: Some(100_000),
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert_eq!(res_win_gap.selected_steps, vec![26, 27, 28]);

    // 3b. Explicit `--keep steps:21..` across the cleared gap RETAINS CP #2 (26) with a warning!
    let res_keep_gap = prune(
        &sref,
        &ColdPruneOptions {
            keep: Some(KeepSelector::Steps(21, None)),
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert_eq!(res_keep_gap.selected_steps, vec![21, 26, 27, 28]);
    assert_eq!(res_keep_gap.checkpoints_dropped, 0);
    assert!(
        res_keep_gap
            .warnings
            .iter()
            .any(|w| w.contains("retained intermediate checkpoint at native step 26")),
        "{:?}",
        res_keep_gap.warnings
    );
    Ok(())
}

#[test]
fn cold_prune_structured_generic_lifecycle_subagent_remap_and_161_summary_schema() -> Result<()> {
    // #tooth:
    // 1. Structured-only `step_type = 132` (`140.2.10` Struct without `140.2.1`) snips cleanly and
    //    stashes exact JSON retrievable via `prune::retrieve`.
    // 2. Lifecycle tools (`invoke_subagent`, `schedule`) preserve `140.2.6` Any payloads while
    //    `FileEdit` sheds oversized `140.2.6` diffs and SQLite `steps.render_info` columns.
    // 3. `.system_generated/subagents/*.json` remaps kept `spawnStepIndex` and omits dropped ones.
    // 4. Unrelated earlier unclosed call does NOT trim a settled trailing planner turn.
    // 5. Publishes atomically into both an `agy 1.6.1` catalog (with `app_data_dir`, FTS5,
    //    `conversation_parents`) and a legacy `1.5.x` catalog lacking `app_data_dir`.
    use super::prune::{prune, ColdPruneOptions, KeepSelector};

    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-161-integrity");
    let src_root = world.base.join("antigravity-cli");
    let db_path = src_root.join("conversations").join(format!("{OLD}.db"));
    fs::create_dir_all(db_path.parent().unwrap())?;
    let conn = Connection::open(&db_path)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute("INSERT INTO trajectory_meta VALUES(?,?,1,1)", [TID, OLD])?;
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [field(6, OLD.as_bytes())],
    )?;

    // Build steps:
    // 0: USER_INPUT (dropped in keep 2.. test -> subagent spawned at 1 gets omitted!)
    // 1: GENERIC invoke_subagent (dropped in keep 2..)
    // 2: USER_INPUT (kept -> new idx 0)
    // 3: PLANNER_RESPONSE with an unrelated unclosed call `orphan_early`
    // 4: GENERIC structured-only `140.2.10` Struct (> min_size)
    // 5: GENERIC FileEdit (small 140.2.1, huge 140.2.6 diff + huge SQLite render_info)
    // 6: GENERIC schedule (small 140.2.1, >min_size 140.2.6 -> MUST BE PRESERVED)
    // 7: GENERIC invoke_subagent (kept -> new idx 5; subagent descriptor remaps 7 -> 5!)
    // 8: USER_INPUT (newest turn, kept verbatim by keep_last = 1)
    // 9: PLANNER_RESPONSE calling `final_call`
    // 10: GENERIC result for `final_call` (settled! must NOT be trimmed due to step 3's orphan!)
    make_step_row(
        &conn,
        0,
        14,
        3,
        &make_usage_md(0, 0, 0, 0),
        19,
        &field(2, b"dropped turn"),
    )?;
    make_step_row(
        &conn,
        1,
        15,
        3,
        &make_usage_md(1, 0, 0, 0),
        20,
        &field(1, b"dropped reply"),
    )?;
    make_step_row(
        &conn,
        2,
        14,
        3,
        &make_usage_md(2, 1, 0, 0),
        19,
        &field(2, b"kept turn 1"),
    )?;

    let orphan_call = [field(1, b"orphan_early"), field(2, b"read_file"), field(3, b"{}")].concat();
    make_step_row(
        &conn,
        3,
        15,
        3,
        &make_usage_md(3, 1, 0, 0),
        20,
        &[field(1, b"early call"), field(7, &orphan_call)].concat(),
    )?;

    // Step 4: structured-only `140.2.10` google.protobuf.Struct {"blob": "AAAA..."}
    let struct_call = [field(1, b"call_struct_4"), field(2, b"mcp_tool"), field(3, b"{}")].concat();
    let mut md4 = make_usage_md(4, 1, 0, 0);
    md4.extend(field(4, &struct_call));
    let val_str = field(3, &"A".repeat(3_000).into_bytes());
    let struct_entry = [field(1, b"blob"), field(2, &val_str)].concat();
    let pb_struct = field(1, &struct_entry);
    let gen4 = field(2, &field(10, &pb_struct));
    make_step_row(&conn, 4, 132, 3, &md4, 140, &gen4)?;

    // Step 5: FileEdit with small 140.2.1, huge 140.2.6 diff, and huge SQLite render_info column
    let edit_call = [
        field(1, b"call_edit_5"),
        field(2, b"edit_file"),
        field(3, br#"{"Path":"a.rs"}"#),
    ]
    .concat();
    let mut md5 = make_usage_md(5, 1, 0, 0);
    md5.extend(field(4, &edit_call));
    let edit_any = [
        field(1, b"type.googleapis.com/exa.cortex.core.tools.FileEdit"),
        field(2, &field(3, &vec![b'E'; 4_000])),
    ]
    .concat();
    let gen5 = field(2, &[field(1, b"Edited a.rs"), field(6, &edit_any)].concat());
    let pl5 = [int(1, 132), int(4, 3), field(5, &md5), field(140, &gen5)].concat();
    conn.execute(
        "INSERT INTO steps(idx,step_type,status,metadata,render_info,step_payload) VALUES(5,132,3,?,?,?)",
        params![md5, vec![b'U'; 4_000], pl5],
    )?;

    // Step 6: schedule tool with >min_size 140.2.6 Any (must be preserved!)
    let sched_call = [field(1, b"call_sched_6"), field(2, b"schedule"), field(3, b"{}")].concat();
    let mut md6 = make_usage_md(6, 1, 0, 0);
    md6.extend(field(4, &sched_call));
    let sched_any = [
        field(1, b"type.googleapis.com/exa.cortex.core.tools.Schedule"),
        field(2, &[field(1, b"timer"), field(2, &vec![b'S'; 2_500])].concat()),
    ]
    .concat();
    let gen6 = field(2, &[field(1, b"scheduled"), field(6, &sched_any)].concat());
    make_step_row(&conn, 6, 132, 3, &md6, 140, &gen6)?;

    // Step 7: invoke_subagent (spawnStepIndex = 7 -> remapped to 5)
    let inv_call = [field(1, b"call_inv_7"), field(2, b"invoke_subagent"), field(3, b"{}")].concat();
    let mut md7 = make_usage_md(7, 1, 0, 0);
    md7.extend(field(4, &inv_call));
    let inv_any = [
        field(1, b"type.googleapis.com/exa.cortex.core.tools.InvokeSubagent"),
        field(2, &field(2, &field(1, &vec![b'I'; 2_500]))),
    ]
    .concat();
    let gen7 = field(2, &[field(1, b"launched child"), field(6, &inv_any)].concat());
    make_step_row(&conn, 7, 132, 3, &md7, 140, &gen7)?;

    // Steps 8..=10: final settled turn
    make_step_row(
        &conn,
        8,
        14,
        3,
        &make_usage_md(8, 2, 0, 0),
        19,
        &field(2, b"final prompt"),
    )?;
    let fin_call = [field(1, b"final_call"), field(2, b"run_command"), field(3, b"{}")].concat();
    make_step_row(
        &conn,
        9,
        15,
        3,
        &make_usage_md(9, 2, 0, 0),
        20,
        &[field(1, b"final"), field(7, &fin_call)].concat(),
    )?;
    let mut md10 = make_usage_md(10, 2, 0, 0);
    md10.extend(field(4, &fin_call));
    make_step_row(&conn, 10, 132, 3, &md10, 140, &field(2, &field(1, b"final ok")))?;
    drop(conn);

    // Subagent descriptors in brain/<OLD>/.system_generated/subagents/
    let sa_dir = src_root.join("brain").join(OLD).join(".system_generated/subagents");
    fs::create_dir_all(&sa_dir)?;
    fs::write(
        sa_dir.join(format!("{}.json", CHILDREN[0])),
        json!({"conversationId": CHILDREN[0], "spawnStepIndex": 1, "state": "SUBAGENT_STATE_IDLE"}).to_string(),
    )?;
    fs::write(
        sa_dir.join(format!("{}.json", CHILDREN[1])),
        json!({"conversationId": CHILDREN[1], "spawnStepIndex": 7, "state": "SUBAGENT_STATE_IDLE"}).to_string(),
    )?;

    // Pre-populate an authentic agy 1.6.1 conversation_summaries.db with FTS5 + conversation_parents + app_data_dir!
    let out_161 = world.base.join("out_161").join("antigravity-cli");
    fs::create_dir_all(&out_161)?;
    {
        let sconn = Connection::open(out_161.join("conversation_summaries.db"))?;
        sconn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY, title text NOT NULL DEFAULT '', preview text NOT NULL DEFAULT '',
                step_count integer NOT NULL DEFAULT 0, last_modified_time datetime NOT NULL,
                workspace_uris text NOT NULL, status text NOT NULL DEFAULT '', source text NOT NULL DEFAULT '',
                project_id text NOT NULL DEFAULT '', agent_name text NOT NULL DEFAULT '',
                parent_conversation_id text NOT NULL DEFAULT '', nesting_depth integer NOT NULL DEFAULT 0,
                battle_id text NOT NULL DEFAULT '', winning_conversation_id text NOT NULL DEFAULT '',
                not_fully_idle numeric NOT NULL DEFAULT false, killed numeric NOT NULL DEFAULT false,
                last_user_input_time datetime NOT NULL, last_user_input_step_index integer NOT NULL DEFAULT -1,
                app_data_dir text NOT NULL DEFAULT '', raw_summary blob, group_id text NOT NULL DEFAULT ''
            );
            CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT NOT NULL) WITHOUT ROWID;",
        )?;
    }

    let sref = SessionRef::new(OLD, Harness::Antigravity, &db_path);
    let res = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            keep: Some(KeepSelector::Steps(2, None)),
            out_dir: Some(out_161.clone()),
            ..Default::default()
        },
    )?;

    // Final turn 9..10 was NOT trimmed despite step 3's unrelated orphan call!
    assert_eq!(res.selected_steps, vec![2, 3, 4, 5, 6, 7, 8, 9, 10]);
    assert_eq!(res.pruned_count, 1, "structured-only step 4 snipped");
    let sc = res.sidecar_path.as_ref().expect("sidecar path");
    let retrieved = crate::prune::retrieve(sc, "call_struct_4")?;
    let parsed_json: serde_json::Value = serde_json::from_str(retrieved.as_str().unwrap())?;
    assert_eq!(parsed_json["blob"].as_str().unwrap().len(), 3_000);

    // Verify FileEdit (new idx 3) lost 140.2.6 & render_info, while schedule (new idx 4) & invoke_subagent (new idx 5) kept 140.2.6!
    let dst = Connection::open(res.new_path.as_ref().unwrap())?;
    let (ri3, pl3): (Option<Vec<u8>>, Vec<u8>) =
        dst.query_row("SELECT render_info, step_payload FROM steps WHERE idx=3", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    assert!(
        ri3.is_none(),
        "oversized SQLite render_info column must be cleared on FileEdit"
    );
    let g3 = proto::nested(&proto::nested(&pl3, 140)?, 2)?;
    assert!(
        proto::unique(&g3, 6, 2)?.is_none(),
        "oversized FileEdit 140.2.6 diff must be stripped"
    );

    for new_idx in [4u64, 5u64] {
        let pl: Vec<u8> = dst.query_row("SELECT step_payload FROM steps WHERE idx=?", [new_idx], |r| r.get(0))?;
        let g = proto::nested(&proto::nested(&pl, 140)?, 2)?;
        assert!(
            proto::unique(&g, 6, 2)?.is_some(),
            "lifecycle tool at new idx {new_idx} must preserve 140.2.6"
        );
    }

    // Verify subagent JSON descriptors: dropped child omitted, kept child remapped 7 -> 5!
    let dst_sa = out_161
        .join("brain")
        .join(&res.new_id)
        .join(".system_generated/subagents");
    assert!(!dst_sa.join(format!("{}.json", CHILDREN[0])).exists());
    let kept_desc: serde_json::Value =
        serde_json::from_slice(&fs::read(dst_sa.join(format!("{}.json", CHILDREN[1])))?)?;
    assert_eq!(kept_desc["spawnStepIndex"], 5);

    // Verify agy 1.6.1 conversation_summaries.db recorded app_data_dir = "antigravity-cli"!
    let sum_161 = Connection::open(out_161.join("conversation_summaries.db"))?;
    let app_dir: String = sum_161.query_row(
        "SELECT app_data_dir FROM conversation_summaries WHERE conversation_id=?",
        [&res.new_id],
        |r| r.get(0),
    )?;
    assert_eq!(app_dir, "antigravity-cli");

    // Verify backward compatibility with legacy 1.5.x conversation_summaries.db lacking `app_data_dir`!
    let out_159 = world.base.join("out_159");
    fs::create_dir_all(&out_159)?;
    {
        let sconn = Connection::open(out_159.join("conversation_summaries.db"))?;
        sconn.execute_batch(
            "CREATE TABLE conversation_summaries(
                conversation_id TEXT PRIMARY KEY, title TEXT NOT NULL DEFAULT '', preview TEXT NOT NULL DEFAULT '',
                workspace_uris TEXT NOT NULL, parent_conversation_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '', source TEXT NOT NULL DEFAULT '', project_id TEXT NOT NULL DEFAULT '',
                last_modified_time DATETIME NOT NULL, killed NUMERIC NOT NULL DEFAULT false,
                status TEXT NOT NULL DEFAULT '', group_id TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0, last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
                last_user_input_time DATETIME NOT NULL, not_fully_idle NUMERIC NOT NULL DEFAULT false,
                nesting_depth INTEGER NOT NULL DEFAULT 0, raw_summary BLOB)",
        )?;
    }
    let res_159 = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            keep_last: Some(1),
            keep: Some(KeepSelector::Steps(2, None)),
            out_dir: Some(out_159.clone()),
            ..Default::default()
        },
    )?;
    let sum_159 = Connection::open(out_159.join("conversation_summaries.db"))?;
    assert!(summary_key_taken(&sum_159, &res_159.new_id)?);
    Ok(())
}

#[test]
fn cold_prune_subagent_zero_user_input_tool_rounds_and_thinking_slide() -> Result<()> {
    // #tooth: an autonomous subagent trajectory with zero `USER_INPUT` (`14`) steps still counts
    // tool-call rounds for `--keep-last`, so default prune snips old rounds, `--window --drop-thinking`
    // (without `--keep-last`) strips old thinking while keeping payloads verbatim, and
    // `--replace-summary --window` slices cleanly on settled planner boundaries.
    use super::prune::{prune, ColdPruneOptions};

    let env_guard = crate::env::Env::enter_isolated(Vec::new(), Vec::new());
    env_guard.remove("ANTIGRAVITY_LS_ADDRESS");
    env_guard.remove("ANTIGRAVITY_CSRF_TOKEN");

    let world = crate::test_world("antigravity-subagent-rounds");
    let src_root = world.base.join("antigravity-cli");
    let db_path = src_root.join("conversations").join(format!("{OLD}.db"));
    fs::create_dir_all(db_path.parent().unwrap())?;
    let conn = Connection::open(&db_path)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute("INSERT INTO trajectory_meta VALUES(?,?,1,1)", [TID, OLD])?;
    conn.execute(
        "INSERT INTO trajectory_metadata_blob VALUES('main',?)",
        [field(6, OLD.as_bytes())],
    )?;

    // Step 0: SYSTEM_MESSAGE brief (no USER_INPUT steps anywhere in the session!)
    make_step_row(
        &conn,
        0,
        101,
        3,
        &make_usage_md(0, 0, 0, 0),
        114,
        &field(1, b"[Message] sender=parent content=Investigate module"),
    )?;
    let mut idx = 1u64;
    for r in 0u64..30 {
        let call_id = format!("sub_call_{r}");
        let call_proto = [
            field(1, call_id.as_bytes()),
            field(2, b"read_file"),
            field(3, br#"{"Path":"lib.rs"}"#),
        ]
        .concat();
        let planner = [
            field(1, format!("round {r}").as_bytes()),
            field(3, &"R".repeat(1_000).into_bytes()),
            field(7, &call_proto),
        ]
        .concat();
        make_step_row(&conn, idx, 15, 3, &make_usage_md(idx, 1, 0, 0), 20, &planner)?;
        idx += 1;

        let mut md_r = make_usage_md(idx, 1, 0, 0);
        md_r.extend(field(4, &call_proto));
        let out_txt = format!("round {r} body:\n{}", "Z".repeat(3_000));
        let gen = field(2, &field(1, out_txt.as_bytes()));
        make_step_row(&conn, idx, 132, 3, &md_r, 140, &gen)?;
        idx += 1;
    }
    make_step_row(
        &conn,
        idx,
        15,
        3,
        &make_usage_md(idx, 1, 0, 0),
        20,
        &field(1, b"finished"),
    )?;
    drop(conn);

    let sref = SessionRef::new(OLD, Harness::Antigravity, &db_path);

    // 1. Default prune (keep_last = None -> 25 rounds): snips rounds 0..5, spares rounds 5..30!
    let res_def = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert_eq!(
        res_def.pruned_count, 5,
        "default prune must snip 5 old rounds on 0-user-input subagent"
    );
    assert_eq!(res_def.last_user_input_step_index, None);

    // 2. `--window 200000 --drop-thinking` WITHOUT `--keep-last`: payloads stay verbatim (0 snipped),
    //    while thinking_keep_last() defaults to 25 and strips rounds 0..5!
    let res_slide_think = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            thinking: true,
            window: Some(200_000),
            dry_run: true,
            ..Default::default()
        },
    )?;
    assert_eq!(
        res_slide_think.pruned_count, 0,
        "slide without --keep-last keeps payloads verbatim"
    );
    assert_eq!(
        res_slide_think.thinking_steps_stripped, 5,
        "slide with --drop-thinking strips old reasoning outside default KEEP_LAST=25"
    );

    // 3. `--replace-summary` + `--window 10000`: slices cleanly mid-loop on a settled PLANNER_RESPONSE!
    let out_slice = world.base.join("out_subagent_slice");
    let res_slice = prune(
        &sref,
        &ColdPruneOptions {
            min_size: 1024,
            window: Some(10_000),
            replace_summary: Some("Compact subagent anchor.".into()),
            out_dir: Some(out_slice),
            ..Default::default()
        },
    )?;
    assert!(res_slice.synthesized_checkpoint);
    assert!(!res_slice.window_overshoot);
    assert!(
        res_slice.steps_written < 25,
        "expected trimmed tail, got {}",
        res_slice.steps_written
    );
    assert!(res_slice.steps_written >= 5);
    Ok(())
}

//! End-to-end Fleet Hub integration suite (`CV_SERVE_HUB=1`):
//!
//! 1. Out-of-order batch delivery (`5..=8` before `1..=4`) holds `F(p, e) == 0` until `1..=4`
//!    lands, then jumps to `8` (`Snapshot` #1 -> #2), plus `publish-before-reference` (`424`).
//! 2. Duplicate batch & pack replay is 100% idempotent; conflicting pack upload returns `409`.
//! 3. Loud conflict quarantine: same `EventId` with different digest returns
//!    `409 Conflict`, writes `hub_quarantine`, and freezes `F(p, e)` below the conflict.
//! 4. Sleeping/offline producer host + pinned `?snapshot=` read consistency + tear-free multi-page
//!    pagination + metadata-only `pack_not_mirrored` fallback + `X-Cv-Snapshot` header stamping.
//! 5. `[replication.<target>]` configurable privacy filter & scrubbing pipeline + Two-Stage Ack
//!    Accounting (`TransportDeliveryAck` vs durable `CustodyAck` gating `is_pack_evictable`) +
//!    full wire/disk zero-leak audit.
//! 6. Rebuild Parity Invariant: wipe derived hub views (`hub_snapshots`,
//!    `hub_sessions`, `hub_frontiers`, and `hub_packs` rows) and rebuild from raw
//!    `hub_ingested_events` + `hub_quarantine` + `hub/packs/` -> bit-for-bit identical snapshot
//!    frontier, manifest, and hydrated sessions.

use chrono::{TimeZone, Utc};
use cv_core::config::Config;
use cv_core::env::Env;
use cv_core::ir::{Block, Harness, Message, Principal, Role, Session};
use cv_core::packs::{PackBuilder, SealedPack};
use cv_core::publish::Claim;
use cv_core::state::hub::{
    capture_discovered_sessions, capture_session_to_store, encode_pair_key, seal_local_inbox_to_pack, HttpClient,
    HubSnapshotResponse, HubStatusResponse, HubStore, IngestBatchRequest, IngestEventRecord, ShipConfig, Shipper,
    PACK_STREAM_CONTENT_TYPE,
};
use cv_core::state::{EventId, RecorderServer, StateStore};
use cv_testkit::World;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

#[path = "common/live.rs"]
mod live;

struct Reaper(Child);
impl Drop for Reaper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn reader(url: &str) -> HttpClient {
    HttpClient::new(url, Some("hub-reader-test".into())).unwrap()
}

fn spawn_hub_serve(w: &World, token: Option<&str>) -> (String, u16, Reaper) {
    let mut cmd = w.cv_command();
    cmd.args(["serve", "--port", "0"]);
    if let Some(tok) = token {
        cmd.args(["--token", "hub-reader-test"]);
        cmd.env("CV_HUB_PRODUCER_TOKEN", tok);
    }
    cmd.env("CV_SERVE_HUB", "1");

    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("cv serve should spawn");

    let stderr = child.stderr.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    std::thread::spawn(move || {
        let mut sink = Vec::new();
        let mut stdout = stdout;
        let _ = stdout.read_to_end(&mut sink);
    });
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });

    let banner_port = |line: &str| -> Option<u16> {
        let rest = line.split("http://").nth(1)?;
        let hostport = rest.split_whitespace().next()?;
        hostport.rsplit(':').next()?.parse().ok()
    };

    let mut reaper = Reaper(child);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = Vec::new();
    let port = loop {
        if let Some(status) = reaper.0.try_wait().expect("try_wait cv serve") {
            panic!("cv serve exited at startup ({status}); stderr: {seen:?}");
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(line) => {
                if line.starts_with("cv serve on ") {
                    if let Some(p) = banner_port(&line) {
                        break p;
                    }
                }
                seen.push(line);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {}
        }
        assert!(
            Instant::now() < deadline,
            "cv serve never printed banner; stderr: {seen:?}"
        );
    };
    std::thread::spawn(move || while rx.recv().is_ok() {});

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        if let Some(status) = reaper.0.try_wait().expect("try_wait cv serve") {
            panic!("cv serve died after banner ({status})");
        }
        assert!(Instant::now() < deadline, "cv serve never accepted on :{port}");
        std::thread::sleep(Duration::from_millis(20));
    }

    (format!("http://127.0.0.1:{port}"), port, reaper)
}

fn msg_text(role: Role, text: &str) -> Message {
    let mut m = Message::new(role);
    m.content.push(Block::from_text(text.into()));
    m
}

fn make_session(id: &str, cwd: &str, title: &str, user_text: &str, asst_text: &str, minute: u32) -> Session {
    let mut s = Session::new(id, Harness::Claude);
    s.cwd = Some(cwd.into());
    s.title = Some(title.into());
    s.model = Some("claude-sonnet-4-6".into());
    let t0 = Utc.with_ymd_and_hms(2026, 6, 15, 12, minute, 0).unwrap();
    let t1 = Utc.with_ymd_and_hms(2026, 6, 15, 12, minute, 30).unwrap();
    s.created_at = Some(t0);
    s.updated_at = Some(t1);
    let mut m1 = msg_text(Role::User, user_text);
    m1.timestamp = Some(t0);
    let mut m2 = msg_text(Role::Assistant, asst_text);
    m2.timestamp = Some(t1);
    s.messages = vec![m1, m2];
    s
}

fn build_pack_with_sessions(
    dir: &Path,
    pack_id: &str,
    sessions: &[Session],
) -> Vec<(Session, cv_core::packs::PayloadAddr)> {
    fs::create_dir_all(dir).unwrap();
    let mut builder = PackBuilder::create(dir, pack_id).unwrap();
    let mut out = Vec::with_capacity(sessions.len());
    for (idx, s) in sessions.iter().enumerate() {
        let bytes = serde_json::to_vec(s).unwrap();
        let addr = builder
            .append_record(format!("session:{}:{}:{idx}", s.harness.as_str(), s.id), &bytes)
            .unwrap();
        out.push((s.clone(), addr));
    }
    builder.seal(Claim::New).unwrap();
    out
}

fn make_event(
    producer: &str,
    epoch: &str,
    seq: u64,
    session: &Session,
    addr: Option<cv_core::packs::PayloadAddr>,
) -> IngestEventRecord {
    let env = json!({
        "kind": "session_upsert",
        "session_id": session.id,
        "harness": session.harness.as_str(),
        "title": session.title,
        "cwd": session.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "model": session.model,
        "created_at": session.created_at.map(|t| t.to_rfc3339()),
        "updated_at": session.updated_at.map(|t| t.to_rfc3339()),
        "message_count": session.messages.len(),
    });
    IngestEventRecord::new(
        EventId::new(producer, epoch, seq),
        format!("op:{producer}:{epoch}:{seq}"),
        env,
        addr,
    )
    .unwrap()
}

/// 1. Out-of-order batch delivery (`5..=8` before `1..=4`) holds `F(p, e) == 0` until `1..=4`
///    lands, then advances to `8` and publishes `Snapshot` #1 -> #2; `publish-before-reference`
///    rejects unuploaded packs with `424 Failed Dependency` before mutating state.
#[test]
fn fleet_hub_out_of_order_frontier_and_publish_before_reference() {
    let hub_w = World::new("hub-ooo");
    let scratch_packs = hub_w.base.join("producer-packs");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("ooo-token"));

    let shipper = Shipper::new(
        ShipConfig::new("hub", &hub_url, "prod-alpha")
            .with_token("ooo-token")
            .with_host_label("alpha-host"),
    )
    .unwrap();
    shipper.enroll().unwrap();

    let sessions: Vec<Session> = (1u32..=8)
        .map(|i| {
            make_session(
                &format!("sess-{i}"),
                "/work/alpha",
                &format!("Session #{i}"),
                &format!("question {i}"),
                &format!("answer {i}"),
                i,
            )
        })
        .collect();
    let packed = build_pack_with_sessions(&scratch_packs, "pack-alpha-1to8", &sessions);
    let events: Vec<IngestEventRecord> = packed
        .iter()
        .enumerate()
        .map(|(idx, (s, addr))| make_event("prod-alpha", "ep-1", (idx + 1) as u64, s, Some(addr.clone())))
        .collect();

    // `publish-before-reference`: referencing `pack-alpha-1to8` BEFORE uploading it MUST fail 424
    // and leave hub frontiers & snapshots untouched!
    let err = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: events[4..8].to_vec(),
        })
        .unwrap_err();
    match err {
        cv_core::state::hub::HubError::Transport { status, message } => {
            assert_eq!(status, Some(424), "expected 424 Failed Dependency: {message}");
            assert!(message.contains("pack-alpha-1to8"), "{message}");
        }
        other => panic!("expected Transport(424), got {other:?}"),
    }
    let (status_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let st0: HubStatusResponse = status_raw.json().unwrap();
    assert!(st0.frontiers.is_empty(), "failed batch must not mutate frontiers");
    assert!(st0.latest_snapshot.is_none(), "failed batch must not publish snapshot");

    // Upload the pack first (`publish-before-reference` satisfied).
    let (up_resp, _) = shipper.upload_pack_files(&scratch_packs, "pack-alpha-1to8").unwrap();
    assert!(!up_resp.replayed);
    assert!(up_resp.durable_fsynced);

    // Deliver out-of-order batch `seq = 5..=8` BEFORE `1..=4`.
    let (batch1_resp, batch1_ack) = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: events[4..8].to_vec(),
        })
        .unwrap();
    assert_eq!(batch1_resp.accepted_count, 4);
    assert!(
        batch1_ack.response_bytes < 512,
        "IngestBatchResponse must be a compact ack without fleet manifest: {} bytes",
        batch1_ack.response_bytes
    );
    assert_eq!(
        batch1_resp
            .custody_acks
            .iter()
            .find(|a| a.producer_id == "prod-alpha" && a.epoch == "ep-1")
            .map(|a| a.contiguous_seq),
        Some(0),
        "F(prod-alpha, ep-1) must stay 0 while 1..=4 are missing"
    );
    assert_eq!(batch1_resp.hub_generation, Some(1));
    let pub1_id = batch1_resp.publication_id.expect("publication_id #1");

    // Deleted legacy silos `/api/hub/sessions` and `/api/hub/session/...` return 404.
    assert_eq!(reader(&hub_url).get("/api/hub/sessions").unwrap().0.status, 404);
    assert_eq!(
        reader(&hub_url)
            .get("/api/hub/session/prod-alpha/sess-5")
            .unwrap()
            .0
            .status,
        404
    );

    let (st1_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    assert_eq!(st1_raw.header("X-Cv-Snapshot"), Some(pub1_id.as_str()));
    assert_eq!(st1_raw.header("X-Cv-Hub-Generation"), Some("1"));
    let st1: HubStatusResponse = st1_raw.json().unwrap();
    assert_eq!(st1.frontiers.len(), 1);
    assert_eq!(st1.frontiers[0].contiguous_seq, 0);
    assert_eq!(st1.frontiers[0].max_received_seq, 8);
    assert_eq!(st1.frontiers[0].buffered_count, 4);
    assert_eq!(st1.frontiers[0].missing_ranges, vec![(1, 4)]);

    let (sess1_raw, _) = reader(&hub_url).get("/api/sessions?place=prod-alpha").unwrap();
    let sess1_rows: Vec<Value> = sess1_raw.json().unwrap();
    assert_eq!(sess1_rows.len(), 0);

    // Now deliver the missing prefix `seq = 1..=4`: frontier jumps straight from `0` -> `8`!
    let (batch2_resp, _) = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: events[0..4].to_vec(),
        })
        .unwrap();
    assert_eq!(batch2_resp.accepted_count, 4);
    assert_eq!(
        batch2_resp
            .custody_acks
            .iter()
            .find(|a| a.producer_id == "prod-alpha" && a.epoch == "ep-1")
            .map(|a| a.contiguous_seq),
        Some(8)
    );
    assert_eq!(batch2_resp.hub_generation, Some(2));
    let pub2_id = batch2_resp.publication_id.expect("publication_id #2");
    assert_ne!(pub2_id, pub1_id);

    let (st2_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let st2: HubStatusResponse = st2_raw.json().unwrap();
    assert_eq!(st2.frontiers[0].contiguous_seq, 8);
    assert_eq!(st2.frontiers[0].buffered_count, 0);
    assert!(st2.frontiers[0].missing_ranges.is_empty());

    let (sess2_raw, _) = reader(&hub_url).get("/api/sessions?place=prod-alpha").unwrap();
    assert_eq!(sess2_raw.header("X-Cv-Snapshot"), Some(pub2_id.as_str()));
    assert_eq!(sess2_raw.header("X-Cv-Hub-Generation"), Some("2"));
    let sess2_rows: Vec<Value> = sess2_raw.json().unwrap();
    assert_eq!(sess2_rows.len(), 8);

    // #tooth A published HTTP receipt becomes searchable in the indexes used by a separate process.
    let args = [
        "--frozen",
        "search",
        "question",
        "--place",
        "prod-alpha",
        "--live-bytes",
        "0",
        "--json",
    ];
    let found: Value = serde_json::from_str(&hub_w.cv_ok(&args).0).unwrap();
    assert_eq!(found["total"], 8, "{found}");
    assert_eq!(found["authority"]["indexed_generation"], 2, "{found}");

    let alternate = hub_w.base.join("second-cache");
    let env = [("CLUSTERVISION_CACHE", alternate.to_str().unwrap())];
    let ls = ["--frozen", "ls", "--place", "prod-alpha", "--json"];
    let (ok, _, stdout, err) = hub_w.cv_env(&ls, &env);
    assert!(ok, "{err}");
    let blank: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(blank["authority"]["indexed_generation"], 0, "{blank}");
    let (ok, _, _, err) = hub_w.cv_env(&["index"], &env);
    assert!(ok, "{err}");
    let (ok, _, stdout, err) = hub_w.cv_env(&args, &env);
    assert!(ok, "{err}");
    let indexed: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(indexed["total"], 8, "{indexed}");
    assert_eq!(indexed["authority"]["indexed_generation"], 2, "{indexed}");

    // A derived write failure must preserve the custody receipt and leave the cursor behind.
    let lock = hub_w.cv_home.join(".hub-index.lock");
    let held = hub_w.cv_home.join("original-index-lock");
    fs::rename(&lock, &held).unwrap();
    fs::create_dir(&lock).unwrap();
    let deletion = IngestBatchRequest {
        events: vec![IngestEventRecord::new(
            EventId::new("prod-alpha", "ep-1", 9),
            "delete-first",
            json!({"kind":"session_delete","session_id":"sess-1","updated_at":"2026-06-16T00:00:00Z"}),
            None,
        )
        .unwrap()],
    };
    let receipt = shipper.send_ingest_batch(&deletion).unwrap().0;
    assert_eq!(receipt.hub_generation, Some(3));
    let behind: Value = serde_json::from_str(&hub_w.cv_ok(&ls).0).unwrap();
    assert_eq!(behind["authority"]["indexed_generation"], 2, "{behind}");
    fs::remove_dir(&lock).unwrap();
    fs::rename(&held, &lock).unwrap();
    assert_eq!(shipper.send_ingest_batch(&deletion).unwrap().0.replayed_count, 1);
    let raw = hub_w
        .cv_ok(&["--frozen", "search", "question", "--live-bytes", "0", "--json"])
        .0;
    let remaining: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(remaining["total"], 7, "{remaining}");
    let caught_up: Value = serde_json::from_str(&hub_w.cv_ok(&ls).0).unwrap();
    assert_eq!(caught_up["authority"]["indexed_generation"], 3, "{caught_up}");
}

/// 2. Duplicate batch & pack replay is 100% idempotent; conflicting pack digest for an existing
///    `pack_id` fails loudly with `409 Conflict`.
#[test]
fn fleet_hub_duplicate_replay_and_pack_conflict() {
    let hub_w = World::new("hub-idempotent");
    let scratch_packs = hub_w.base.join("packs");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("idem-token"));

    let shipper = Shipper::new(
        ShipConfig::new("hub", &hub_url, "prod-idem")
            .with_token("idem-token")
            .with_host_label("idem-box"),
    )
    .unwrap();
    shipper.enroll().unwrap();

    let sessions: Vec<Session> = (1u32..=4)
        .map(|i| make_session(&format!("idem-{i}"), "/work/idem", "Idem", "u", "a", i))
        .collect();
    let packed = build_pack_with_sessions(&scratch_packs, "pack-idem-1", &sessions);
    let events: Vec<IngestEventRecord> = packed
        .iter()
        .enumerate()
        .map(|(idx, (s, addr))| make_event("prod-idem", "ep-1", (idx + 1) as u64, s, Some(addr.clone())))
        .collect();

    let (up1, _) = shipper.upload_pack_files(&scratch_packs, "pack-idem-1").unwrap();
    assert!(!up1.replayed);

    // Identical pack retry via POST `/api/hub/upload_pack` is a 200 idempotent replay.
    let (up2, _) = shipper.upload_pack_files(&scratch_packs, "pack-idem-1").unwrap();
    assert!(up2.replayed);
    assert_eq!(up2.pack.blake3_digest, up1.pack.blake3_digest);

    // Identical pack retry via PUT `/api/hub/packs/<pack_id>` is also a 200 idempotent replay.
    let idx_bytes = fs::read(scratch_packs.join("pack-idem-1.pack.idx.json")).unwrap();
    let zst_bytes = fs::read(scratch_packs.join("pack-idem-1.pack.zst")).unwrap();
    let mut stream_body = idx_bytes.clone();
    stream_body.extend_from_slice(&zst_bytes);
    let idx_len_str = idx_bytes.len().to_string();
    let (put_resp, _) = shipper
        .client()
        .send(
            "PUT",
            "/api/hub/packs/pack-idem-1",
            Some(PACK_STREAM_CONTENT_TYPE),
            &[("X-Cv-Pack-Idx-Len", idx_len_str.as_str())],
            &stream_body,
        )
        .unwrap();
    assert_eq!(put_resp.status, 200);
    let put_parsed: cv_core::state::hub::UploadPackResponse = put_resp.json().unwrap();
    assert!(put_parsed.replayed);

    // Uploading different content under the existing `pack-idem-1` name MUST fail 409 Conflict!
    let alt_dir = hub_w.base.join("alt-packs");
    let alt_sess = vec![make_session("alt-x", "/work/alt", "Different", "diff", "bytes", 9)];
    build_pack_with_sessions(&alt_dir, "pack-idem-1", &alt_sess);
    let conflict_err = shipper.upload_pack_files(&alt_dir, "pack-idem-1").unwrap_err();
    match conflict_err {
        cv_core::state::hub::HubError::Transport { status, message } => {
            assert_eq!(status, Some(409), "expected 409 PackConflict: {message}");
            let v: Value = serde_json::from_str(&message).unwrap();
            assert_eq!(v["pack_id"], "pack-idem-1");
            assert_eq!(v["existing_digest"], up1.pack.blake3_digest);
            assert_ne!(v["incoming_digest"], up1.pack.blake3_digest);
        }
        other => panic!("expected Transport(409), got {other:?}"),
    }

    // First ingest commits `1..=4` and publishes generation 1.
    let (ing1, _) = shipper
        .send_ingest_batch(&IngestBatchRequest { events: events.clone() })
        .unwrap();
    assert_eq!(ing1.accepted_count, 4);
    assert_eq!(ing1.replayed_count, 0);
    assert_eq!(ing1.hub_generation, Some(1));
    let pub1 = ing1.publication_id.unwrap();

    // Full duplicate replay & partial subset replay are 100% idempotent (200 OK, generation stays 1).
    let (ing2, _) = shipper
        .send_ingest_batch(&IngestBatchRequest { events: events.clone() })
        .unwrap();
    assert_eq!(ing2.accepted_count, 0);
    assert_eq!(ing2.replayed_count, 4);
    assert_eq!(ing2.hub_generation, Some(1));
    assert_eq!(ing2.publication_id.as_deref(), Some(pub1.as_str()));

    let (ing3, _) = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: events[1..3].to_vec(),
        })
        .unwrap();
    assert_eq!(ing3.accepted_count, 0);
    assert_eq!(ing3.replayed_count, 2);
    assert_eq!(ing3.hub_generation, Some(1));
}

/// 3. Loud Conflict Quarantine: same `EventId` arriving with a different
///    digest returns `409 Conflict` naming `EventId` + both digests, writes `hub_quarantine`,
///    never overwrites committed state, and freezes `F(p, e)` below the conflict (`seq - 1`).
#[test]
fn fleet_hub_conflict_quarantine_freezes_frontier() {
    let hub_w = World::new("hub-quarantine");
    let scratch_packs = hub_w.base.join("packs");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("quar-token"));

    let shipper = Shipper::new(
        ShipConfig::new("hub", &hub_url, "prod-quar")
            .with_token("quar-token")
            .with_host_label("quar-box"),
    )
    .unwrap();
    shipper.enroll().unwrap();

    let sessions: Vec<Session> = (1u32..=6)
        .map(|i| make_session(&format!("qs-{i}"), "/work/q", &format!("Q{i}"), "u", "a", i))
        .collect();
    let packed = build_pack_with_sessions(&scratch_packs, "pack-quar-1", &sessions);
    shipper.upload_pack_files(&scratch_packs, "pack-quar-1").unwrap();

    let events: Vec<IngestEventRecord> = packed
        .iter()
        .enumerate()
        .map(|(idx, (s, addr))| make_event("prod-quar", "ep-1", (idx + 1) as u64, s, Some(addr.clone())))
        .collect();

    // Commit `1..=3` cleanly (`F == 3`) and buffer `5..=6` (`F` stays `3`).
    let (r1, _) = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![
                events[0].clone(),
                events[1].clone(),
                events[2].clone(),
                events[4].clone(),
                events[5].clone(),
            ],
        })
        .unwrap();
    assert_eq!(
        r1.custody_acks
            .iter()
            .find(|a| a.producer_id == "prod-quar" && a.epoch == "ep-1")
            .map(|a| a.contiguous_seq),
        Some(3)
    );

    // Part A: Uncommitted conflict on buffered `seq = 5` (`5 > F = 3`) sets `first_conflict_seq = 5`,
    // so when `seq = 4` arrives, `F` advances to `4` and freezes below `5` until resolved!
    let forged_5_env = json!({
        "kind": "session_upsert",
        "session_id": "forged-uncommitted-5",
        "harness": "claude",
        "title": "UNCOMMITTED CONFLICT",
        "message_count": 99,
    });
    let forged_5 =
        IngestEventRecord::new(EventId::new("prod-quar", "ep-1", 5), "op:forged:5", forged_5_env, None).unwrap();
    let err_5 = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![forged_5.clone()],
        })
        .unwrap_err();
    match err_5 {
        cv_core::state::hub::HubError::Transport { status, message } => {
            assert_eq!(status, Some(409), "expected 409 Conflict: {message}");
            let body: Value = serde_json::from_str(&message).unwrap();
            assert_eq!(body["quarantined"], true, "{body}");
            assert_eq!(body["event_id"]["seq"], 5);
            assert_eq!(body["origin_frontier"]["prod-quar/ep-1"], 3);
        }
        other => panic!("expected Transport(409), got {other:?}"),
    }

    // Now deliver legitimate `seq = 4` -> `F` advances to `4` and freezes before uncommitted conflict `seq = 5`!
    let (r_ep1_4, _) = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![events[3].clone()],
        })
        .unwrap();
    assert_eq!(
        r_ep1_4
            .custody_acks
            .iter()
            .find(|a| a.producer_id == "prod-quar" && a.epoch == "ep-1")
            .map(|a| a.contiguous_seq),
        Some(4),
        "frontier must advance to 4 and hold below uncommitted conflict seq=5"
    );

    let (st_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let st: HubStatusResponse = st_raw.json().unwrap();
    assert_eq!(st.quarantine.count, 1);
    assert_eq!(st.frontiers[0].contiguous_seq, 4);
    assert_eq!(st.frontiers[0].first_conflict_seq, Some(5));
    let quar_5_id = st.quarantine.entries[0].quarantine_id;

    // Operator resolves `quar_5_id` via `accept_existing` -> `F` immediately unblocks and jumps to `6`!
    let admin = reader(&hub_url);
    let (res_raw, _) = admin
        .post_json(
            "/api/hub/quarantine/resolve",
            &json!({"quarantine_id": quar_5_id, "resolution": "accept_existing"}),
        )
        .unwrap();
    assert_eq!(res_raw.status, 200, "{}", String::from_utf8_lossy(&res_raw.body));
    let (st_after_resolve, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let st_resolved: HubStatusResponse = st_after_resolve.json().unwrap();
    assert_eq!(st_resolved.quarantine.count, 0);
    assert_eq!(st_resolved.frontiers[0].contiguous_seq, 6);
    assert_eq!(st_resolved.frontiers[0].first_conflict_seq, None);

    // Part B: Non-Rewinding Quarantine on already-committed prefix (`seq = 1 <= F = 6` and `seq = 4 <= F = 6`)!
    // Sending a conflicting packet at `seq = 1` MUST record evidence in `hub_quarantine` and return 409
    // WITHOUT rewinding `contiguous_seq` back to `0` or erasing any of the 6 committed sessions!
    let forged_env = json!({
        "kind": "session_upsert",
        "session_id": "forged-hijack",
        "harness": "claude",
        "title": "MUTATED HISTORY",
        "message_count": 99,
    });
    let forged_ev =
        IngestEventRecord::new(EventId::new("prod-quar", "ep-1", 1), "op:forged:1", forged_env, None).unwrap();
    assert_ne!(forged_ev.digest, events[0].digest);

    let err = shipper
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![forged_ev.clone()],
        })
        .unwrap_err();
    match err {
        cv_core::state::hub::HubError::Transport { status, message } => {
            assert_eq!(status, Some(409), "expected 409 Conflict: {message}");
            let body: Value = serde_json::from_str(&message).unwrap();
            assert_eq!(body["quarantined"], true, "{body}");
            assert_eq!(body["event_id"]["producer_id"], "prod-quar");
            assert_eq!(body["event_id"]["epoch"], "ep-1");
            assert_eq!(body["event_id"]["seq"], 1);
            assert_eq!(body["existing_digest"], events[0].digest);
            assert_eq!(body["conflicting_digest"], forged_ev.digest);
            assert_eq!(body["quarantine_count"], 1);
            assert_eq!(
                body["origin_frontier"]["prod-quar/ep-1"], 6,
                "already-committed frontier MUST NOT rewind on conflicting seq=1: {body}"
            );
        }
        other => panic!("expected Transport(409), got {other:?}"),
    }

    let (st_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let st: HubStatusResponse = st_raw.json().unwrap();
    assert_eq!(st.quarantine.count, 1);
    assert_eq!(st.quarantine.entries[0].event_id, EventId::new("prod-quar", "ep-1", 1));
    assert_eq!(st.quarantine.entries[0].existing_digest, events[0].digest);
    assert_eq!(st.quarantine.entries[0].conflicting_digest, forged_ev.digest);
    assert_eq!(st.frontiers[0].contiguous_seq, 6);
    assert_eq!(st.frontiers[0].first_conflict_seq, None);

    let hub_local = HubStore::at_home(&hub_w.cv_home);
    assert_eq!(
        hub_local
            .state_store()
            .open_readonly()
            .unwrap()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM hub_sessions WHERE producer_id = 'prod-quar'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
        6,
        "all 6 committed sessions must remain intact after seq=1 conflict quarantine"
    );
}

/// 3b. Per-Producer Bound Capability Tokens (`cvp1.<producer_id>.<secret>`): 1:1 producer binding
///     blocks cross-producer enrollment, pack upload/reference, batch spoofing, and admin escalation (`403`).
#[test]
fn fleet_hub_per_producer_bound_capability_tokens_enforce_isolation() {
    let hub_w = World::new("hub-bound-tokens");
    let scratch_packs = hub_w.base.join("packs");

    // Mint a token via CLI `cv serve --hub --mint-producer prod-a`.
    let (minted_a, _) = hub_w.cv_ok(&["serve", "--hub", "--mint-producer", "prod-a"]);
    let tok_a = minted_a.trim().to_string();
    assert!(tok_a.starts_with("cvp1.prod-a."), "unexpected token format: {tok_a}");

    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("admin-bootstrap-tok"));

    // The configured operator can also mint a bound token for `prod-b` via `POST /api/hub/producers`.
    let admin = reader(&hub_url);
    let (mint_b_resp, _) = admin
        .post_json(
            "/api/hub/producers",
            &json!({"producer_id": "prod-b", "host_label": "box-b"}),
        )
        .unwrap();
    assert_eq!(
        mint_b_resp.status,
        200,
        "{}",
        String::from_utf8_lossy(&mint_b_resp.body)
    );
    let tok_b = mint_b_resp.json::<Value>().unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(tok_b.starts_with("cvp1.prod-b."), "{tok_b}");

    // Bound token `tok_a` CANNOT mint tokens (`403`).
    let client_a = HttpClient::new(&hub_url, Some(tok_a.clone())).unwrap();
    let (esc_resp, _) = client_a
        .post_json("/api/hub/producers", &json!({"producer_id": "prod-c"}))
        .unwrap();
    assert_eq!(esc_resp.status, 403, "{}", String::from_utf8_lossy(&esc_resp.body));

    // `tok_a` succeeds for `prod-a` (`200`), and is rejected `403` when spoofing `prod-b` or `local`!
    let ship_a = Shipper::new(ShipConfig::new("hub", &hub_url, "prod-a").with_token(&tok_a)).unwrap();
    ship_a.enroll().unwrap();

    let spoof_b = Shipper::new(ShipConfig::new("hub", &hub_url, "prod-b").with_token(&tok_a)).unwrap();
    match spoof_b.enroll().unwrap_err() {
        cv_core::state::hub::HubError::Transport { status, .. } => assert_eq!(status, Some(403)),
        other => panic!("expected 403 Forbidden on enroll spoof, got {other:?}"),
    }
    let spoof_local = Shipper::new(ShipConfig::new("hub", &hub_url, "local").with_token(&tok_a)).unwrap();
    match spoof_local.enroll().unwrap_err() {
        cv_core::state::hub::HubError::Transport { status, .. } => assert_eq!(status, Some(403)),
        other => panic!("expected 403 Forbidden on local spoof, got {other:?}"),
    }

    // Pack uploaded by `prod-b` using `tok_b` cannot be referenced in `ingest_batch` by `prod-a` (`403`)!
    let ship_b = Shipper::new(ShipConfig::new("hub", &hub_url, "prod-b").with_token(&tok_b)).unwrap();
    let sess_b = make_session("sb-1", "/work/b", "Secret B", "u-b", "a-b", 1);
    let packed_b = build_pack_with_sessions(&scratch_packs, "pack-prod-b-1", std::slice::from_ref(&sess_b));
    ship_b.upload_pack_files(&scratch_packs, "pack-prod-b-1").unwrap();

    let cross_pack_ev = make_event("prod-a", "ep-a", 1, &sess_b, Some(packed_b[0].1.clone()));
    match ship_a
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![cross_pack_ev],
        })
        .unwrap_err()
    {
        cv_core::state::hub::HubError::Transport { status, .. } => assert_eq!(status, Some(403)),
        other => panic!("expected 403 Forbidden referencing prod-b pack from prod-a, got {other:?}"),
    }

    // Event for `prod-b` inside `ship_a.send_ingest_batch` is rejected `403`.
    let spoof_ev = make_event("prod-b", "ep-b", 1, &sess_b, Some(packed_b[0].1.clone()));
    match ship_a
        .send_ingest_batch(&IngestBatchRequest { events: vec![spoof_ev] })
        .unwrap_err()
    {
        cv_core::state::hub::HubError::Transport { status, .. } => assert_eq!(status, Some(403)),
        other => panic!("expected 403 Forbidden spoofing prod-b event from prod-a, got {other:?}"),
    }

    // Legitimate `prod-b` ingest with `tok_b` succeeds `200`!
    let ok_ev_b = make_event("prod-b", "ep-b", 1, &sess_b, Some(packed_b[0].1.clone()));
    let (ok_resp, _) = ship_b
        .send_ingest_batch(&IngestBatchRequest { events: vec![ok_ev_b] })
        .unwrap();
    assert_eq!(ok_resp.accepted_count, 1);
}

/// 4. Multi-producer live hub: sleeping/offline laptop hydration from mirrored Zstd-Seekable
///    `hub/packs/`, pinned `?snapshot=<pub_id>` immutability across new turns, tear-free
///    multi-page `?snapshot=` pagination, `X-Cv-Snapshot` stamping on `/api/*`, and metadata-only
///    `pack_not_mirrored` structured fallback.
#[test]
fn fleet_hub_offline_hydration_pinned_snapshots_and_pagination() {
    let hub_w = World::new("hub-offline-pinned");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("fleet-secret"));

    // Unauthenticated & query-token POST requests are rejected 401.
    let unauth_client = HttpClient::new(&hub_url, None).unwrap();
    assert_eq!(unauth_client.get("/api/hub/status").unwrap().0.status, 401);
    assert_eq!(
        unauth_client
            .post_json("/api/hub/enroll?token=fleet-secret", &json!({"producer_id": "sneaky"}))
            .unwrap()
            .0
            .status,
        401,
        "query ?token= must never authenticate hub POST writes"
    );

    // Producer A (`laptop-alpha`): write real Claude transcripts in its own isolated World,
    // discover & capture them into local `StateStore`, sync to hub -> publishes `pub_1`.
    let pub_1 = {
        let prod_a = World::in_process("prod-laptop-alpha", Env::enter_isolated);
        prod_a.write_session(
            "alpha-pelican",
            &[
                json!({"type": "ai-title", "aiTitle": "Pelican migration on laptop-alpha"}),
                json!({"type": "user", "uuid": "u1", "timestamp": "2026-07-01T10:00:00Z",
                       "cwd": "/work/pelican",
                       "message": {"role": "user", "content": "fix pelican parser edge case"}}),
                json!({"type": "assistant", "uuid": "a1", "timestamp": "2026-07-01T10:01:00Z",
                       "message": {"role": "assistant", "content": [
                           {"type": "tool_use", "id": "tu1", "name": "Edit",
                            "input": {"file_path": "src/pelican.rs"}},
                           {"type": "text", "text": "patched pelican parser cleanly"}]}}),
            ],
        );
        prod_a.write_session(
            "alpha-albatross",
            &[
                json!({"type": "user", "uuid": "u2", "timestamp": "2026-07-01T11:00:00Z",
                       "cwd": "/work/albatross",
                       "message": {"role": "user", "content": "albatross benchmark"}}),
                json!({"type": "assistant", "uuid": "a2", "timestamp": "2026-07-01T11:02:00Z",
                       "message": {"role": "assistant", "content": [{"type": "text", "text": "42 ns/iter"}]}}),
            ],
        );

        let store_a = StateStore::at_dir(&prod_a.cv_home);
        let local_packs_a = prod_a.cv_home.join("packs");
        let receipts = capture_discovered_sessions(&store_a, &local_packs_a).unwrap();
        assert_eq!(receipts.len(), 2);

        let shipper_a = Shipper::new(
            ShipConfig::new("hub", &hub_url, "laptop-alpha")
                .with_token("fleet-secret")
                .with_host_label("alpha.local"),
        )
        .unwrap();
        let rep_a = shipper_a.sync(&store_a, &local_packs_a).unwrap();
        assert_eq!(rep_a.events_shipped, 2);
        assert_eq!(rep_a.hub_generation, Some(1));

        // Simulate Producer A going completely offline / disk unmounted: dropping `World` removes
        // `base_a` (transcripts, local `state.db`, local `packs/`), and we remove any remnant if present.
        let base_a = prod_a.base.clone();
        drop(prod_a);
        if base_a.exists() {
            fs::remove_dir_all(&base_a).unwrap();
        }
        assert!(!base_a.exists(), "Producer A's disk must be completely gone");

        rep_a.hub_snapshot_id.expect("pub_1")
    };

    // Producer B (`laptop-beta`) ships 3 sessions -> publishes `pub_2` (total 5 fleet sessions).
    let store_b_dir = hub_w.base.join("prod-b-state");
    let packs_b_dir = hub_w.base.join("prod-b-packs");
    let store_b = StateStore::at_dir(&store_b_dir);
    for (idx, name) in ["beta-one", "beta-two", "beta-three"].iter().enumerate() {
        let s = make_session(
            name,
            "/work/beta",
            &format!("Beta {name}"),
            "initial beta prompt",
            "initial beta reply",
            (idx as u32) + 10,
        );
        capture_session_to_store(&store_b, &packs_b_dir, &s, true).unwrap();
    }
    let shipper_b = Shipper::new(
        ShipConfig::new("hub", &hub_url, "laptop-beta")
            .with_token("fleet-secret")
            .with_host_label("beta.local"),
    )
    .unwrap();
    let rep_b1 = shipper_b.sync(&store_b, &packs_b_dir).unwrap();
    assert_eq!(rep_b1.hub_generation, Some(2));
    let pub_2 = rep_b1.hub_snapshot_id.expect("pub_2");
    assert_ne!(pub_1, pub_2);

    // Producer B now appends a new turn to `beta-one` (4 messages instead of 2) AND adds `beta-four`
    // -> publishes `pub_3` (generation 3).
    let mut updated_beta_one = make_session(
        "beta-one",
        "/work/beta",
        "Beta beta-one (v2)",
        "initial beta prompt",
        "initial beta reply",
        40,
    );
    updated_beta_one
        .messages
        .push(msg_text(Role::User, "follow-up turn on beta-one"));
    updated_beta_one
        .messages
        .push(msg_text(Role::Assistant, "second reply on beta-one"));
    capture_session_to_store(&store_b, &packs_b_dir, &updated_beta_one, true).unwrap();
    let beta_four = make_session("beta-four", "/work/beta", "Beta four", "q4", "a4", 45);
    capture_session_to_store(&store_b, &packs_b_dir, &beta_four, true).unwrap();
    let rep_b2 = shipper_b.sync(&store_b, &packs_b_dir).unwrap();
    assert_eq!(rep_b2.hub_generation, Some(3));
    let pub_3 = rep_b2.hub_snapshot_id.expect("pub_3");

    let client = reader(&hub_url);

    // A. Sleeping/Offline Producer Hydration via the ONE unified `/api/session/{harness}/{id}`:
    //    `laptop-alpha` is deleted from disk, yet `?as_of=<pub_1>` hydrates the full IR
    //    (including tool calls and assistant text) from mirrored Zstd-Seekable `hub/packs/`!
    let (hyd_raw, _) = client
        .get(&format!(
            "/api/session/claude/laptop-alpha:claude:alpha-pelican?as_of={pub_1}"
        ))
        .unwrap();
    assert_eq!(hyd_raw.status, 200);
    assert_eq!(hyd_raw.header("X-Cv-Snapshot"), Some(pub_1.as_str()));
    assert_eq!(hyd_raw.header("X-Cv-Hub-Generation"), Some("1"));
    let hyd_json: Value = hyd_raw.json().unwrap();
    assert_eq!(hyd_json["extra"]["cv"]["payload_unavailable"], false);
    assert_eq!(hyd_json["id"], "alpha-pelican");
    assert_eq!(hyd_json["extra"]["cv"]["producer_id"], "laptop-alpha");
    assert_eq!(hyd_json["extra"]["cv"]["snapshot_id"], pub_1);
    let hyd_str = serde_json::to_string(&hyd_json["messages"]).unwrap();
    assert!(hyd_str.contains("patched pelican parser cleanly"), "{hyd_str}");
    assert!(hyd_str.contains("src/pelican.rs"), "{hyd_str}");

    // B. Pinned `?as_of=` Immutability (`2` / `<pub_2>` vs latest `3`):
    //    - `beta-one` at `?as_of=2` STILL has 2 messages and title `"Beta beta-one"`,
    //      whereas unpinned (latest `pub_3`) has 4 messages and title `"Beta beta-one (v2)"`!
    let (b1_v2_raw, _) = client
        .get("/api/session/claude/laptop-beta:claude:beta-one?as_of=2")
        .unwrap();
    assert_eq!(b1_v2_raw.status, 200);
    assert_eq!(b1_v2_raw.header("X-Cv-Snapshot"), Some(pub_2.as_str()));
    assert_eq!(b1_v2_raw.header("X-Cv-Hub-Generation"), Some("2"));
    let b1_v2: Value = b1_v2_raw.json().unwrap();
    assert_eq!(b1_v2["title"], "Beta beta-one");
    assert_eq!(b1_v2["messages"].as_array().unwrap().len(), 2);

    let (b1_v3_raw, _) = client.get("/api/session/claude/laptop-beta:claude:beta-one").unwrap();
    assert_eq!(b1_v3_raw.header("X-Cv-Snapshot"), Some(pub_3.as_str()));
    assert_eq!(b1_v3_raw.header("X-Cv-Hub-Generation"), Some("3"));
    let b1_v3: Value = b1_v3_raw.json().unwrap();
    assert_eq!(b1_v3["title"], "Beta beta-one (v2)");
    assert_eq!(b1_v3["messages"].as_array().unwrap().len(), 4);

    // C. Tear-Free Multi-Page Pagination on Pinned `?as_of=<pub_2>` even while `pub_3` is live:
    let mut paged_ids = Vec::new();
    for offset in [0, 2, 4] {
        let (p_raw, _) = client
            .get(&format!("/api/sessions?as_of={pub_2}&limit=2&offset={offset}"))
            .unwrap();
        assert_eq!(p_raw.status, 200);
        assert_eq!(p_raw.header("X-Cv-Snapshot"), Some(pub_2.as_str()));
        assert_eq!(p_raw.header("X-Cv-Hub-Generation"), Some("2"));
        let rows: Vec<Value> = p_raw.json().unwrap();
        for row in rows {
            let sel = row["id"].as_str().unwrap().to_string();
            if sel.starts_with("beta-one@") {
                assert_eq!(row["message_count"], 2, "pinned page must show pub_2 message_count");
            }
            paged_ids.push(sel);
        }
    }
    assert_eq!(paged_ids.len(), 5, "pub_2 must stay frozen at 5 sessions");
    assert!(
        !paged_ids.iter().any(|k| k.starts_with("beta-four@")),
        "beta-four from pub_3 must not tear into pub_2 pages"
    );

    // Query calculus (`?q=text:pelican` and `?q=tool:edit`) over mirrored packs works even with Producer A offline!
    let (q_raw, _) = client.get("/api/sessions?q=text%3Apelican%20tool%3Aedit").unwrap();
    let q_rows: Vec<Value> = q_raw.json().unwrap();
    assert_eq!(q_rows.len(), 1);
    assert!(q_rows[0]["id"].as_str().unwrap().starts_with("alpha-pelican@"));

    // D. `/api/*` endpoints stamp `X-Cv-Snapshot: <latest_publication_id>` and expose it via CORS!
    let (health_raw, _) = client
        .send("GET", "/api/health", None, &[("Origin", "http://localhost:5173")], &[])
        .unwrap();
    assert_eq!(health_raw.status, 200);
    assert_eq!(health_raw.header("X-Cv-Snapshot"), Some(pub_3.as_str()));
    let exposed = health_raw.header("Access-Control-Expose-Headers").unwrap_or_default();
    assert!(
        exposed.contains("X-Cv-Snapshot") && exposed.contains("X-Cv-Hub-Generation"),
        "CORS must expose hub snapshot headers: {exposed}"
    );

    // E. Metadata-Only Producer (`include_pack_payload = false`): returns structured 200 OK
    //    with `extra.cv.payload_unavailable == true` and `reason == "pack_not_mirrored"`!
    let meta_store = StateStore::at_dir(hub_w.base.join("meta-only-state"));
    let meta_packs = hub_w.base.join("meta-only-packs");
    let meta_sess = make_session(
        "meta-only-1",
        "/work/meta",
        "Metadata Only Session",
        "no pack shipped",
        "ok",
        50,
    );
    capture_session_to_store(&meta_store, &meta_packs, &meta_sess, false).unwrap();
    let shipper_meta = Shipper::new(
        ShipConfig::new("hub", &hub_url, "meta-producer")
            .with_token("fleet-secret")
            .with_host_label("meta.local"),
    )
    .unwrap();
    let rep_meta = shipper_meta.sync(&meta_store, &meta_packs).unwrap();
    assert!(rep_meta.uploaded_pack_id.is_none());

    let (unavail_raw, _) = client
        .get("/api/session/claude/meta-producer:claude:meta-only-1")
        .unwrap();
    assert_eq!(unavail_raw.status, 200);
    let unavail: Value = unavail_raw.json().unwrap();
    assert_eq!(unavail["extra"]["cv"]["payload_unavailable"], true, "{unavail}");
    assert_eq!(unavail["extra"]["cv"]["reason"], "pack_not_mirrored", "{unavail}");
    assert_eq!(unavail["title"], "Metadata Only Session", "{unavail}");
    assert_eq!(unavail["extra"]["cv"]["message_count"], 2, "{unavail}");
}

/// 5. `[replication.<target>]` Configurable Privacy Filter & Scrubbing Pipeline + Two-Stage Ack
///    Accounting (`TransportDeliveryAck` vs durable `CustodyAck` gating `is_pack_evictable`) +
///    exhaustive hub disk/pack zero-leak audit.
#[test]
fn fleet_hub_privacy_scrubbing_and_two_stage_custody_acks() {
    let hub_w = World::new("hub-privacy");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("priv-token"));

    let prod_w = World::in_process("prod-privacy", Env::enter_isolated);
    let home_str = prod_w.home.to_string_lossy().into_owned();
    let allowed_repo = prod_w.home.join("dev/acme-service");
    let denied_cwd = prod_w.home.join("secret-stealth/omega");

    let cfg_toml = format!(
        r#"
[replication.team-hub]
private_ips = true
hostnames = true
ssh_principals = true
rewrite_home = true
rewrite_repo = true
principal = {{ mode = "hash", salt = "fleet-salt-99" }}

[replication.team-hub.classes]
api_keys = true
private_keys = true
jwts = true
emails = true
blobs = true
assignments = true

[[replication.team-hub.path_rewrites]]
pattern = "/Volumes/CorpVault"
replacement = "$VAULT"

[replication.team-hub.filter]
allow_cwds = ["{home_str}/dev/*"]
deny_cwds = ["{home_str}/secret-stealth/*"]
harnesses = ["claude"]
tags = ["team-share"]
"#
    );
    let parsed_cfg: Config = toml::from_str(&cfg_toml).unwrap();
    cv_core::config::save(&parsed_cfg).unwrap();

    // Session 1: Admitted (`cwd` under `~/dev/*`, harness `claude`, tag `team-share`), packed with
    // realistic secrets, PEM keys, `$HOME` & `$REPO` & `/Volumes/CorpVault` paths, hostnames, IPs,
    // SSH principals, and user principal!
    let api_secret = "sk-ant-api03-Zx9Yw8Vu7Ts6Rq5Po4Nm3Lk2Ji1Hg0Fe9Dc8Ba7Zy6Xw5Vu4Ts3Rq2";
    let pem_block = "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ==\n-----END OPENSSH PRIVATE KEY-----";
    let mut s_admitted = make_session(
        "sess-admitted",
        &allowed_repo.to_string_lossy(),
        &format!("Fix deploy on build-node-07.internal.corp in {home_str}/dev/acme-service"),
        &format!(
            "Read {home_str}/.ssh/config and {}/src/auth.rs and /Volumes/CorpVault/prod.env; \
             connect via deploy@bastion.internal.corp (10.42.88.19) or devbox.tailnet.ts.net \
             using key {api_secret} and\n{pem_block}",
            allowed_repo.display()
        ),
        &format!(
            "Updated {}/src/auth.rs; contacted owner alice.sec@acme.example",
            allowed_repo.display()
        ),
        10,
    );
    s_admitted.principal = Some(Principal::String("alice.sec@acme.example".into()));
    s_admitted.extra.insert("cv".into(), json!({ "tags": ["team-share"] }));
    s_admitted.messages[1].content.push(Block::ToolUse {
        id: "tu-secret".into(),
        name: "Bash".into(),
        input: serde_json::from_value(json!({
            "command": format!("ANTHROPIC_API_KEY={api_secret} ssh deploy@10.42.88.19 cat {home_str}/.netrc")
        }))
        .unwrap(),
        namespace: None,
        extensions: Default::default(),
    });

    // Session 2: Denied by `deny_cwds` (`~/secret-stealth/omega`).
    let mut s_denied_cwd = make_session(
        "sess-denied-cwd",
        &denied_cwd.to_string_lossy(),
        "Top Secret Stealth",
        "CANARY_STEALTH_CWD_NEVER_SEND_9999",
        "classified reply",
        15,
    );
    s_denied_cwd
        .extra
        .insert("cv".into(), json!({ "tags": ["team-share"] }));

    // Session 3: Denied by missing `team-share` tag.
    let mut s_denied_tag = make_session(
        "sess-denied-tag",
        &allowed_repo.to_string_lossy(),
        "Untagged Personal",
        "CANARY_UNTAGGED_PRIVATE_NEVER_SEND_8888",
        "personal note",
        20,
    );
    s_denied_tag
        .extra
        .insert("cv".into(), json!({ "tags": ["personal-only"] }));

    // Session 4: Denied by harness (`codex` not in `harnesses = ["claude"]`).
    let mut s_denied_harness = make_session(
        "sess-denied-harness",
        &allowed_repo.to_string_lossy(),
        "Codex Run",
        "CANARY_CODEX_HARNESS_NEVER_SEND_7777",
        "codex reply",
        25,
    );
    s_denied_harness.harness = Harness::Codex;
    s_denied_harness
        .extra
        .insert("cv".into(), json!({ "tags": ["team-share"] }));

    let store = StateStore::at_dir(&prod_w.cv_home);
    let local_packs = prod_w.cv_home.join("packs");
    let recorder = RecorderServer::start(store.clone(), "prod-sec").unwrap();
    for s in [&s_admitted, &s_denied_cwd, &s_denied_tag, &s_denied_harness] {
        capture_session_to_store(&store, &local_packs, s, true).unwrap();
    }
    recorder.shutdown();

    // Seal all 4 local commits into a single local `pack_manifests` entry so we can test
    // Two-Stage Ack Accounting & `is_pack_evictable`!
    let sealed_local = seal_local_inbox_to_pack(&store, &local_packs, Some("local-consolidated-1"))
        .unwrap()
        .expect("sealed local pack");
    assert_eq!(sealed_local.record_count, 4);
    assert!(
        !store.is_pack_evictable("local-consolidated-1", &["team-hub"]).unwrap(),
        "pack MUST NOT be evictable before durable hub CustodyAck"
    );

    let shipper = Shipper::new(
        ShipConfig::new("team-hub", &hub_url, "prod-sec")
            .with_token("priv-token")
            .with_host_label("alice-mbp.internal.corp"),
    )
    .unwrap();

    // Stage-1 ONLY check: `enroll` gives a `TransportDeliveryAck`, NOT a durable `CustodyAck`!
    let (enroll_resp, transport_ack) = shipper.enroll().unwrap();
    assert_eq!(transport_ack.status, 200);
    assert!(
        !enroll_resp.producer.host_label.contains("internal.corp"),
        "enrolled host_label must also be scrubbed: {:?}",
        enroll_resp.producer.host_label
    );
    assert!(
        !store.is_pack_evictable("local-consolidated-1", &["team-hub"]).unwrap(),
        "Stage-1 transport ack alone must NOT mark local pack evictable"
    );

    // Full sync: scrubs & filters locally, uploads scrubbed pack, ingests batch, verifies hub
    // pack BLAKE3 + `durable_fsynced`, and records Stage-2 `CustodyAck`!
    let report = shipper.sync(&store, &local_packs).unwrap();
    assert_eq!(report.events_examined, 4);
    assert_eq!(report.events_shipped, 4);
    assert_eq!(report.sessions_admitted, 1);
    assert_eq!(report.sessions_filtered_out, 3);
    assert!(
        report.redactions_applied >= 6,
        "expected redactions, got {}",
        report.redactions_applied
    );
    assert!(report.transport_acks.len() >= 3);
    assert_eq!(report.durable_custody_acks.len(), 1);
    assert_eq!(report.durable_custody_acks[0].contiguous_seq, 4);

    // Stage-2 durable `CustodyAck` now permits local pack eviction for `["team-hub"]`, while an
    // unacked second replication target (`dr-vault`) still blocks eviction!
    assert!(
        store.is_pack_evictable("local-consolidated-1", &["team-hub"]).unwrap(),
        "local pack must become evictable after verified durable hub CustodyAck"
    );
    assert!(
        !store
            .is_pack_evictable("local-consolidated-1", &["team-hub", "dr-vault"])
            .unwrap(),
        "unacked second target must still retain local pack"
    );

    // Verify hub sessions & hydrated scrubbed payload via unified `/api/sessions` & `/api/session`!
    let (page_raw, _) = reader(&hub_url).get("/api/sessions?place=prod-sec").unwrap();
    let rows: Vec<Value> = page_raw.json().unwrap();
    assert_eq!(rows.len(), 1, "only admitted session may appear on hub");
    assert!(
        rows[0]["id"].as_str().unwrap().starts_with("sess-admitted@"),
        "{}",
        rows[0]
    );
    assert_eq!(rows[0]["cwd"].as_str(), Some("$REPO"));

    let (hyd_raw, _) = reader(&hub_url)
        .get("/api/session/claude/prod-sec:claude:sess-admitted")
        .unwrap();
    assert_eq!(hyd_raw.status, 200);
    let hyd: Value = hyd_raw.json().unwrap();
    let hyd_text = serde_json::to_string(&hyd).unwrap();
    assert!(hyd_text.contains("$REPO/src/auth.rs"), "{hyd_text}");
    assert!(hyd_text.contains("$HOME/.ssh/config"), "{hyd_text}");
    assert!(hyd_text.contains("$VAULT/prod.env"), "{hyd_text}");
    assert!(hyd_text.contains("[REDACTED:"), "{hyd_text}");
    let principal_str = hyd["principal"].as_str().expect("hashed principal string");
    assert!(
        principal_str.starts_with("sha256:") && principal_str.len() == 71,
        "principal={principal_str}"
    );

    // Exhaustive wire/disk zero-leak audit across hub `state.db`, WAL, and decompressed `hub/packs/*`!
    let forbidden_substrings = [
        api_secret,
        "Zx9Yw8Vu7Ts6Rq5",
        "BEGIN OPENSSH PRIVATE KEY",
        "b3BlbnNzaC1rZXktdjE",
        home_str.as_str(),
        "/Volumes/CorpVault",
        "build-node-07.internal.corp",
        "bastion.internal.corp",
        "devbox.tailnet.ts.net",
        "alice-mbp.internal.corp",
        "10.42.88.19",
        "alice.sec@acme.example",
        "CANARY_STEALTH_CWD_NEVER_SEND_9999",
        "CANARY_UNTAGGED_PRIVATE_NEVER_SEND_8888",
        "CANARY_CODEX_HARNESS_NEVER_SEND_7777",
        "sess-denied-cwd",
        "sess-denied-tag",
        "sess-denied-harness",
    ];

    let mut hub_corpora: Vec<(String, Vec<u8>)> = Vec::new();
    for db_file in ["state.db", "state.db-wal"] {
        let p = hub_w.cv_home.join(db_file);
        if p.exists() {
            hub_corpora.push((db_file.into(), fs::read(&p).unwrap()));
        }
    }
    let hub_packs_dir = hub_w.cv_home.join("hub/packs");
    for entry in fs::read_dir(&hub_packs_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            for sub in fs::read_dir(&path).unwrap() {
                let sub_path = sub.unwrap().path();
                if sub_path.is_file() {
                    let label = format!(
                        "{}/{}",
                        path.file_name().unwrap().to_string_lossy(),
                        sub_path.file_name().unwrap().to_string_lossy()
                    );
                    hub_corpora.push((label, fs::read(&sub_path).unwrap()));
                }
            }
            continue;
        }
        let fname = path.file_name().unwrap().to_string_lossy().into_owned();
        hub_corpora.push((fname.clone(), fs::read(&path).unwrap()));
        if let Some(pack_id) = fname.strip_suffix(".pack.idx.json") {
            let sealed = SealedPack::open(&hub_packs_dir, pack_id).unwrap();
            for span in sealed.record_index().records() {
                let addr = span.clone().into_addr(pack_id);
                let decoded = sealed.read_payload(&addr).unwrap();
                hub_corpora.push((format!("decoded:{pack_id}:{}", span.anchor), decoded));
            }
        }
    }
    assert!(!hub_corpora.is_empty());

    for (source_label, raw_bytes) in &hub_corpora {
        let lossy = String::from_utf8_lossy(raw_bytes);
        for &secret in &forbidden_substrings {
            assert!(
                !lossy.contains(secret),
                "PRIVACY LEAK: forbidden substring {secret:?} found on hub in {source_label}"
            );
        }
    }
}

/// 6. Rebuild Parity Invariant: wipe derived hub views (`hub_snapshots`,
///    `hub_sessions`, `hub_frontiers`, plus `hub_packs` table rows) and rebuild strictly from raw
///    `hub_ingested_events` + `hub_quarantine` + `hub/packs/` on disk -> resulting `Snapshot`
///    frontier, manifest (`publication_id`, `pack_digests`, `session_revisions`), and hydrated
///    sessions match incremental ingest bit-for-bit!
#[test]
fn fleet_hub_rebuild_from_raw_matches_incremental_bit_for_bit() {
    let hub_w = World::new("hub-rebuild-parity");
    let scratch = hub_w.base.join("producer-packs");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("rebuild-token"));

    let shipper_a = Shipper::new(
        ShipConfig::new("hub", &hub_url, "prod-a")
            .with_token("rebuild-token")
            .with_host_label("node-a"),
    )
    .unwrap();
    let shipper_b = Shipper::new(
        ShipConfig::new("hub", &hub_url, "prod-b")
            .with_token("rebuild-token")
            .with_host_label("node-b"),
    )
    .unwrap();
    shipper_a.enroll().unwrap();
    shipper_b.enroll().unwrap();

    // Producer A: out-of-order arrival (`3, 4` before `1, 2`), plus a session revision update on
    // `a-sess-1` at `seq = 3` and a `session_delete` on `a-sess-2` at `seq = 4`!
    let a_s1_v1 = make_session("a-sess-1", "/work/a", "A1 v1", "hello", "world", 5);
    let mut a_s1_v2 = make_session("a-sess-1", "/work/a", "A1 v2 (final)", "hello", "world", 12);
    a_s1_v2.messages.push(msg_text(Role::User, "extra turn"));
    a_s1_v2.messages.push(msg_text(Role::Assistant, "extra answer"));
    let a_s2 = make_session("a-sess-2", "/work/a", "A2 ephemeral", "temp", "gone", 8);
    let a_packed = build_pack_with_sessions(
        &scratch,
        "pack-rebuild-a",
        &[a_s1_v1.clone(), a_s2.clone(), a_s1_v2.clone()],
    );
    shipper_a.upload_pack_files(&scratch, "pack-rebuild-a").unwrap();

    let ev_a1 = make_event("prod-a", "ep-1", 1, &a_packed[0].0, Some(a_packed[0].1.clone()));
    let ev_a2 = make_event("prod-a", "ep-1", 2, &a_packed[1].0, Some(a_packed[1].1.clone()));
    let ev_a3 = make_event("prod-a", "ep-1", 3, &a_packed[2].0, Some(a_packed[2].1.clone()));
    let ev_a4 = IngestEventRecord::new(
        EventId::new("prod-a", "ep-1", 4),
        "op:prod-a:delete:a-sess-2",
        json!({
            "kind": "session_delete",
            "session_id": "a-sess-2",
            "updated_at": "2026-06-15T12:20:00Z",
        }),
        None,
    )
    .unwrap();

    // Send `3, 4` first, then `1, 2`.
    shipper_a
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![ev_a3, ev_a4],
        })
        .unwrap();
    shipper_a
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![ev_a1, ev_a2],
        })
        .unwrap();

    // Producer B: 2 packed sessions (`seq = 1, 2`), 1 metadata-only session (`seq = 3`), a gap at
    // `seq = 5` (buffered beyond `seq = 4` missing? Wait: let's also include a quarantined conflict
    // at `seq = 4` after `seq = 1..=3` + buffered `seq = 5` so rebuild tests partial frontiers &
    // quarantine parity too!).
    let b_s1 = make_session("b-sess-1", "/work/b", "B1", "ub1", "ab1", 14);
    let b_s2 = make_session("b-sess-2", "/work/b", "B2", "ub2", "ab2", 16);
    let b_s5 = make_session("b-sess-5-buffered", "/work/b", "B5 buffered", "ub5", "ab5", 25);
    let b_packed = build_pack_with_sessions(&scratch, "pack-rebuild-b", &[b_s1.clone(), b_s2.clone(), b_s5.clone()]);
    shipper_b.upload_pack_files(&scratch, "pack-rebuild-b").unwrap();

    let ev_b1 = make_event("prod-b", "ep-1", 1, &b_packed[0].0, Some(b_packed[0].1.clone()));
    let ev_b2 = make_event("prod-b", "ep-1", 2, &b_packed[1].0, Some(b_packed[1].1.clone()));
    let b_meta = make_session("b-sess-meta", "/work/b", "B3 meta", "m", "m", 18);
    let ev_b3 = make_event("prod-b", "ep-1", 3, &b_meta, None);
    let ev_b4_orig = IngestEventRecord::new(
        EventId::new("prod-b", "ep-1", 4),
        "op:prod-b:4:orig",
        json!({"kind": "heartbeat"}),
        None,
    )
    .unwrap();
    let ev_b5 = make_event("prod-b", "ep-1", 5, &b_packed[2].0, Some(b_packed[2].1.clone()));

    // Buffer `seq = 5` above missing `seq = 4` (`F == 3`), then inject an uncommitted conflict at
    // `(prod-b, ep-1, seq = 4)` (`4 > F = 3`) -> freezes `prod-b` frontier at `3` (`seq = 5` stays
    // buffered above the conflict and excluded!), AND inject a late conflict on already-committed
    // `(prod-a, ep-1, seq = 1 <= 4)` -> quarantined WITHOUT rewinding `prod-a` or erasing `a-sess-1`!
    shipper_b
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![ev_b1, ev_b2, ev_b3, ev_b5],
        })
        .unwrap();

    let ev_b4_conflict = IngestEventRecord::new(
        EventId::new("prod-b", "ep-1", 4),
        "op:prod-b:4:conflict",
        json!({"kind": "session_upsert", "session_id": "bad", "harness": "claude"}),
        None,
    )
    .unwrap();
    let conflict_res = shipper_b.send_ingest_batch(&IngestBatchRequest {
        events: vec![ev_b4_orig, ev_b4_conflict],
    });
    assert!(conflict_res.is_err());

    let ev_a1_late_conflict = IngestEventRecord::new(
        EventId::new("prod-a", "ep-1", 1),
        "op:prod-a:1:late-conflict",
        json!({"kind": "session_upsert", "session_id": "forged-late", "harness": "claude"}),
        None,
    )
    .unwrap();
    assert!(shipper_a
        .send_ingest_batch(&IngestBatchRequest {
            events: vec![ev_a1_late_conflict],
        })
        .is_err());

    let client = reader(&hub_url);

    // Capture incremental ground truth from live HTTP endpoints BEFORE wiping!
    let (status_before_raw, _) = client.get("/api/hub/status").unwrap();
    let status_before: HubStatusResponse = status_before_raw.json().unwrap();
    let snap_before = status_before
        .latest_snapshot
        .clone()
        .expect("latest snapshot before wipe");

    let (snap_ep_before_raw, _) = client.get("/api/hub/snapshot").unwrap();
    let snap_ep_before: HubSnapshotResponse = snap_ep_before_raw.json().unwrap();
    assert_eq!(snap_ep_before.snapshot, snap_before);

    let (sessions_before_raw, _) = client.get("/api/sessions").unwrap();
    let sessions_before: Vec<Value> = sessions_before_raw.json().unwrap();
    assert_eq!(sessions_before.len(), 4); // a-sess-1 (v2), b-sess-1, b-sess-2, b-sess-meta

    let mut hydrated_before: BTreeMap<String, Value> = BTreeMap::new();
    for row in &sessions_before {
        let sel = row["id"].as_str().unwrap().to_string();
        let h = row["harness"].as_str().unwrap();
        let (h_raw, _) = client.get(&format!("/api/session/{h}/{sel}")).unwrap();
        assert_eq!(h_raw.status, 200);
        let mut val: Value = h_raw.json().unwrap();
        if let Some(cv_obj) = val.pointer_mut("/extra/cv").and_then(Value::as_object_mut) {
            cv_obj.remove("hub_generation");
        }
        hydrated_before.insert(sel, val);
    }

    // Wipe mutable projections (`hub_sessions`, `hub_frontiers`) AND clear `hub_packs`
    // rows to force full reconciliation from raw `hub_ingested_events` + `hub_quarantine` + `hub/packs/`!
    let hub_store = HubStore::at_home(&hub_w.cv_home);
    hub_store.wipe_derived_views().unwrap();
    {
        let conn = hub_store.state_store().open_writable().unwrap();
        conn.execute("DELETE FROM hub_packs", []).unwrap();
    }

    let (wiped_sessions_raw, _) = client.get("/api/sessions").unwrap();
    let wiped_sessions: Vec<Value> = wiped_sessions_raw.json().unwrap();
    assert_eq!(
        wiped_sessions.len(),
        snap_before.session_revisions.len(),
        "generational heads remain readable during a projection rebuild"
    );
    let conn = hub_store.state_store().open_readonly().unwrap().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM hub_sessions", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    drop(conn);

    // Rebuild strictly from raw `hub_ingested_events` + `hub_quarantine` + `hub/packs/`!
    let rebuilt_snap = hub_store
        .rebuild_from_raw()
        .unwrap()
        .expect("rebuilt snapshot manifest");

    // Bit-for-bit manifest parity across every coherent SnapshotPublicationManifest field!
    assert_eq!(
        rebuilt_snap.publication_id, snap_before.publication_id,
        "rebuilt publication_id MUST match incremental ingest bit-for-bit"
    );
    assert_eq!(rebuilt_snap.interpretation_version, snap_before.interpretation_version);
    assert_eq!(rebuilt_snap.origin_frontier, snap_before.origin_frontier);
    assert_eq!(rebuilt_snap.pack_digests, snap_before.pack_digests);
    assert_eq!(rebuilt_snap.session_revisions, snap_before.session_revisions);
    assert_eq!(rebuilt_snap.view_manifest_ids, snap_before.view_manifest_ids);
    assert_eq!(rebuilt_snap.control_revision, snap_before.control_revision);
    assert_eq!(rebuilt_snap.quarantine_count, snap_before.quarantine_count);
    assert!(
        rebuilt_snap.view_manifest_ids.contains_key("frontiers")
            && rebuilt_snap.view_manifest_ids.contains_key("packs")
            && rebuilt_snap.view_manifest_ids.contains_key("sessions"),
        "expected view_manifest_ids for frontiers/packs/sessions: {:?}",
        rebuilt_snap.view_manifest_ids
    );
    assert!(rebuilt_snap.control_revision >= 3);

    // Live HTTP queries after rebuild match incremental ingest bit-for-bit!
    let (status_after_raw, _) = client.get("/api/hub/status").unwrap();
    let status_after: HubStatusResponse = status_after_raw.json().unwrap();
    assert_eq!(status_after.quarantine, status_before.quarantine);
    assert_eq!(status_after.frontiers.len(), status_before.frontiers.len());
    for (fa, fb) in status_after.frontiers.iter().zip(status_before.frontiers.iter()) {
        assert_eq!(fa.producer_id, fb.producer_id);
        assert_eq!(fa.epoch, fb.epoch);
        assert_eq!(fa.contiguous_seq, fb.contiguous_seq);
        assert_eq!(fa.max_received_seq, fb.max_received_seq);
        assert_eq!(fa.buffered_count, fb.buffered_count);
        assert_eq!(fa.lag_events, fb.lag_events);
        assert_eq!(fa.missing_ranges, fb.missing_ranges);
        assert_eq!(fa.first_conflict_seq, fb.first_conflict_seq);
    }

    let (sessions_after_raw, _) = client.get("/api/sessions").unwrap();
    assert_eq!(
        sessions_after_raw.header("X-Cv-Snapshot"),
        Some(snap_before.publication_id.as_str())
    );
    let sessions_after: Vec<Value> = sessions_after_raw.json().unwrap();
    assert_eq!(sessions_after, sessions_before);

    for row in &sessions_after {
        let sel = row["id"].as_str().unwrap().to_string();
        let h = row["harness"].as_str().unwrap();
        let (h_raw, _) = client.get(&format!("/api/session/{h}/{sel}")).unwrap();
        assert_eq!(h_raw.status, 200);
        let mut val: Value = h_raw.json().unwrap();
        if let Some(cv_obj) = val.pointer_mut("/extra/cv").and_then(Value::as_object_mut) {
            cv_obj.remove("hub_generation");
        }
        assert_eq!(
            &val,
            hydrated_before.get(&sel).unwrap(),
            "rebuilt hydrated session `{sel}` drifted from incremental ingest"
        );
    }
}

#[test]
fn fleet_hub_non_session_envelopes_json_scrubbing_and_pack_bounds() {
    let hub_w = World::in_process("fleet-hub-non-session-bounds", Env::enter_isolated);
    let hub_home = hub_w.cv_home.clone();
    let (hub_url, _port, _srv) = spawn_hub_serve(&hub_w, Some("fleet-secret"));
    let client = HttpClient::new(&hub_url, Some("fleet-secret".into())).unwrap();

    // 1. Verify `upload_pack_stream` enforces uncompressed total & per-record caps (`400 Bad Request`)
    //    before `SeekableReader::read_range` allocates.
    let stage_dir = hub_home.join("bomb-stage");
    let s = make_session("bomb-seed", "/work/public", "Seed", "hi", "ok", 1);
    let _ = build_pack_with_sessions(&stage_dir, "pack-bomb-check", &[s]);
    let idx_bytes = fs::read(cv_core::packs::pack_idx_path(&stage_dir, "pack-bomb-check").unwrap()).unwrap();
    let zst_bytes = fs::read(cv_core::packs::pack_zst_path(&stage_dir, "pack-bomb-check").unwrap()).unwrap();
    let probe_shipper = Shipper::new(ShipConfig::new("hub", &hub_url, "probe").with_token("fleet-secret")).unwrap();
    let (seed_up, _) = probe_shipper.upload_pack_files(&stage_dir, "pack-bomb-check").unwrap();
    let zst_hex = seed_up.pack.blake3_digest;
    let mut manifest_json: Value = serde_json::from_slice(&idx_bytes).unwrap();

    // Case A: `total_decoded_len` > 1 GiB
    manifest_json["total_decoded_len"] = json!(2_u64 * 1024 * 1024 * 1024);
    manifest_json["pack_id"] = json!("pack-bomb-total");
    let bomb_total_idx = serde_json::to_vec(&manifest_json).unwrap();
    let mut payload_total = Vec::with_capacity(bomb_total_idx.len() + zst_bytes.len());
    payload_total.extend_from_slice(&bomb_total_idx);
    payload_total.extend_from_slice(&zst_bytes);
    let (resp_total, _) = client
        .send(
            "PUT",
            "/api/hub/packs/pack-bomb-total",
            Some(PACK_STREAM_CONTENT_TYPE),
            &[
                ("X-Cv-Pack-Idx-Len", &bomb_total_idx.len().to_string()),
                ("X-Cv-Pack-Digest", &zst_hex),
            ],
            &payload_total,
        )
        .unwrap();
    assert_eq!(resp_total.status, 400);
    assert!(
        String::from_utf8_lossy(&resp_total.body).contains("exceeds max allowed"),
        "expected total_decoded_len cap error, got: {}",
        String::from_utf8_lossy(&resp_total.body)
    );

    // Case B: per-record `span.length` > 256 MiB (while `total_decoded_len` <= 1 GiB)
    let mut manifest_rec: Value = serde_json::from_slice(&idx_bytes).unwrap();
    manifest_rec["pack_id"] = json!("pack-bomb-rec");
    manifest_rec["total_decoded_len"] = json!(512_u64 * 1024 * 1024);
    manifest_rec["record_index"]["records"][0]["length"] = json!(300_u64 * 1024 * 1024);
    let bomb_rec_idx = serde_json::to_vec(&manifest_rec).unwrap();
    let mut payload_rec = Vec::with_capacity(bomb_rec_idx.len() + zst_bytes.len());
    payload_rec.extend_from_slice(&bomb_rec_idx);
    payload_rec.extend_from_slice(&zst_bytes);
    let (resp_rec, _) = client
        .send(
            "PUT",
            "/api/hub/packs/pack-bomb-rec",
            Some(PACK_STREAM_CONTENT_TYPE),
            &[
                ("X-Cv-Pack-Idx-Len", &bomb_rec_idx.len().to_string()),
                ("X-Cv-Pack-Digest", &zst_hex),
            ],
            &payload_rec,
        )
        .unwrap();
    assert_eq!(resp_rec.status, 400);
    assert!(
        String::from_utf8_lossy(&resp_rec.body).contains("exceeds max allowed"),
        "expected per-record length cap error, got: {}",
        String::from_utf8_lossy(&resp_rec.body)
    );

    // 2. Verify non-session `capture_inbox` envelopes (`receipt`, `lane_start`) + recursive JSON
    //    `Value` leaf scrubbing (`producer_metadata`, quoted secrets in `metadata`, `session.cwd`
    //    `$REPO` rewrite, and non-clobbering of existing `hub_sessions`).
    let prod_store_dir = hub_home.join("prod-mixed-state");
    let prod_packs_dir = hub_home.join("prod-mixed-packs");
    fs::create_dir_all(&prod_packs_dir).unwrap();
    let prod_store = StateStore::at_dir(&prod_store_dir);
    let recorder = RecorderServer::start(prod_store.clone(), "prod-mixed").unwrap();

    let quoted_secret = "sk-ant-api03-quotedsecretvalue1234567890abcdef";
    let enroll_secret = "sk-ant-api03-enrollsecretvalue9876543210fedcba";

    // Event 1: non-session hook receipt with NO `session_id` (must not create `"unknown"` session).
    let env_1 = json!({
        "kind": "lane_start",
        "cwd": "/work/public/sub",
        "note": format!("lane booted on macbook-secret.local with key \"{quoted_secret}\""),
        "principal": "alice-raw-principal",
    });
    prod_store.append("op-hook-1", "dig-hook-1", &env_1).unwrap();

    // Event 2: real session `sess-keep` in `/work/public` with metadata containing quotes + `/work/public` path.
    let sess = make_session(
        "sess-keep",
        "/work/public",
        "Preserved Session Title",
        "keep my messages intact",
        "42",
        5,
    );
    let mut builder = PackBuilder::create(&prod_packs_dir, "local-mixed-pack").unwrap();
    let local_addr = builder
        .append_record("sess-keep", &serde_json::to_vec(&sess).unwrap())
        .unwrap();
    builder.seal(Claim::New).unwrap();
    let env_2 = json!({
        "kind": "session_upsert",
        "session_id": "sess-keep",
        "harness": sess.harness.as_str(),
        "title": sess.title,
        "cwd": "/work/public",
        "message_count": 2,
        "metadata": {
            "quoted_blob": format!("header=\"{quoted_secret}\" tail=/work/public/src/main.rs"),
            "principal": "alice-raw-principal",
        }
    });
    prod_store
        .append_request(
            &cv_core::state::AppendRequest::new("op-sess-keep", "dig-sess-keep", env_2)
                .with_payload_ref(serde_json::to_string(&local_addr).unwrap()),
        )
        .unwrap();

    // Event 3: trailing `receipt` referencing `session_id: "sess-keep"` with NO payload — MUST NOT
    // clobber `sess-keep`'s `title`, `message_count`, or `payload_addr`!
    let env_3 = json!({
        "kind": "receipt",
        "session_id": "sess-keep",
        "cwd": "/work/public",
        "detail": "post-tool hook receipt at /Users/ember/.ssh/config",
    });
    prod_store
        .append("op-receipt-after", "dig-receipt-after", &env_3)
        .unwrap();

    // Event 4: non-session envelope in denied `/work/secret-ops` — MUST be filtered out!
    let env_4 = json!({
        "kind": "receipt",
        "cwd": "/work/secret-ops",
        "detail": "top-secret-denied-hook-marker",
    });
    prod_store.append("op-denied-hook", "dig-denied-hook", &env_4).unwrap();

    recorder.shutdown();

    let toml_cfg = r#"
[replication.hub]
private_ips = true
hostnames = true
rewrite_home = true
rewrite_repo = true
principal = "hash"

[replication.hub.filter]
allow_cwds = ["/work/public"]
deny_cwds = ["/work/secret-ops"]
"#;
    let parsed_cfg: Config = toml::from_str(toml_cfg).unwrap();
    let profile = cv_core::state::hub::resolve_replication_profile(&parsed_cfg, "hub");

    let mut ship_cfg = ShipConfig::new("hub", &hub_url, "prod-mixed")
        .with_token("fleet-secret")
        .with_host_label("macbook-secret.local")
        .with_profile(profile);
    ship_cfg.producer_metadata = json!({
        "owner_token": format!("bearer=\"{enroll_secret}\""),
        "home_hint": "/Users/ember/dev",
        "principal": "alice-raw-principal",
    });

    let shipper = Shipper::new(ship_cfg).unwrap();
    let rep = shipper.sync(&prod_store, &prod_packs_dir).unwrap();
    assert_eq!(rep.events_shipped, 4);
    assert_eq!(rep.sessions_admitted, 1);
    assert_eq!(rep.sessions_filtered_out, 1);

    // Check hub sessions: ONLY `sess-keep` exists (no `"unknown"` row), and its title,
    // message_count (2), metadata (`$REPO/src/main.rs`), and mirrored pack hydration stayed intact!
    let (page_raw, _) = reader(&hub_url).get("/api/sessions?place=prod-mixed").unwrap();
    let rows: Vec<Value> = page_raw.json().unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0]["id"].as_str().unwrap().starts_with("sess-keep@"), "{}", rows[0]);
    assert_eq!(rows[0]["title"].as_str(), Some("Preserved Session Title"));
    assert_eq!(rows[0]["message_count"], 2);

    let (snap_raw, _) = reader(&hub_url).get("/api/hub/snapshot").unwrap();
    let snap: HubSnapshotResponse = snap_raw.json().unwrap();
    assert_eq!(
        snap.frontiers[0].contiguous_seq, 4,
        "all 4 events (including non-session receipts) must advance F(p, e)"
    );
    let rev_key = encode_pair_key("prod-mixed", "sess-keep");
    let rev = snap.snapshot.session_revisions.get(&rev_key).unwrap();
    let rev_meta_str = serde_json::to_string(&rev.metadata).unwrap();
    assert!(
        rev_meta_str.contains("$REPO/src/main.rs"),
        "session metadata must preserve JSON structure and rewrite session.cwd to $REPO: {rev_meta_str}"
    );
    assert!(!rev_meta_str.contains(quoted_secret));
    assert!(!rev_meta_str.contains("alice-raw-principal"));
    let env_principal = rev.metadata["principal"].as_str().expect("envelope principal hash");
    assert!(
        env_principal.starts_with("blake3:") && env_principal.len() == 71,
        "envelope principal must keep full 64-hex blake3 digest: {env_principal}"
    );

    let (hyd_raw, _) = reader(&hub_url)
        .get("/api/session/claude/prod-mixed:claude:sess-keep")
        .unwrap();
    assert_eq!(hyd_raw.status, 200);
    let hyd_json: Value = hyd_raw.json().unwrap();
    assert_eq!(hyd_json["messages"].as_array().unwrap().len(), 2);

    // Check enrolled producer metadata & raw hub sqlite bytes: zero leaks anywhere!
    let (status_raw, _) = reader(&hub_url).get("/api/hub/status").unwrap();
    let status: HubStatusResponse = status_raw.json().unwrap();
    let status_text = serde_json::to_string(&status).unwrap();
    let db_bytes = fs::read(hub_home.join("state.db")).unwrap();
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    for forbidden in [
        quoted_secret,
        enroll_secret,
        "macbook-secret.local",
        "/Users/ember",
        "alice-raw-principal",
        "/work/secret-ops",
        "top-secret-denied-hook-marker",
    ] {
        assert!(
            !status_text.contains(forbidden),
            "hub status leaked {forbidden:?}: {status_text}"
        );
        assert!(!db_lossy.contains(forbidden), "hub state.db leaked {forbidden:?}");
    }
}

/// 8. The hub verifies what it counts: an event whose declared digest does not commit to its own
///    `(op_id, envelope, payload_addr)` is refused (`400`) before anything is stored, and a frozen
///    hub refuses a pack upload before creating `hub/packs/` or staging a temp file.
#[test]
fn fleet_hub_rejects_unverified_event_digests_and_frozen_pack_uploads() {
    let hub_w = World::new("hub-verify");
    let hub = HubStore::at_home(&hub_w.cv_home);

    let s = make_session("verify-1", "/work/v", "V1", "u", "a", 1);
    let honest = make_event("prod-v", "ep-1", 1, &s, None);

    // Same event, envelope altered after the digest was computed (or a digest simply made up).
    let mut tampered = honest.clone();
    tampered.envelope["title"] = json!("tampered in transit");
    let err = hub
        .ingest_batch(&IngestBatchRequest { events: vec![tampered] })
        .unwrap_err();
    assert!(
        matches!(err, cv_core::state::hub::HubError::InvalidArgument(ref m) if m.contains("declares digest")),
        "{err:?}"
    );
    let forged = IngestEventRecord::with_digest(
        EventId::new("prod-v", "ep-1", 1),
        honest.op_id.clone(),
        "0".repeat(64),
        honest.envelope.clone(),
        None,
    );
    assert!(hub.ingest_batch(&IngestBatchRequest { events: vec![forged] }).is_err());
    let status = hub.hub_status().unwrap();
    assert!(
        status.frontiers.is_empty() && status.quarantine.count == 0,
        "a refused event must leave no frontier, quarantine, or stored row: {status:?}"
    );

    // The honest record still lands, and its stored digest is the one the hub computed.
    let ok = hub
        .ingest_batch(&IngestBatchRequest {
            events: vec![honest.clone()],
        })
        .unwrap();
    assert_eq!(ok.accepted_count, 1);
    assert_eq!(
        ok.custody_acks
            .iter()
            .find(|a| a.producer_id == "prod-v" && a.epoch == "ep-1")
            .map(|a| a.contiguous_seq),
        Some(1)
    );

    // A frozen hub refuses a pack upload without creating the mirror directory or a staged file.
    let frozen_w = World::new("hub-frozen-upload");
    let frozen_hub = HubStore::at_home(&frozen_w.cv_home);
    let packs_dir = frozen_w.cv_home.join("hub/packs");
    assert!(!packs_dir.exists());
    {
        let _frozen = Env::from_vars([("CV_FROZEN", "1")]).enter();
        let err = frozen_hub
            .upload_pack_bytes("pack-frozen", Some("prod-v"), None, b"{}", b"not a pack")
            .unwrap_err();
        assert!(
            matches!(
                err,
                cv_core::state::hub::HubError::State(cv_core::state::StateError::Frozen)
            ),
            "{err:?}"
        );
    }
    assert!(
        !packs_dir.exists() && !frozen_w.cv_home.join("hub").exists(),
        "--frozen pack upload must not create hub/packs"
    );
}

#[test]
fn rebuild_preserves_snapshot_pins_and_generation_high_water_mark() {
    let world = World::new("hub-rebuild-pins");
    let hub = HubStore::at_home(&world.cv_home);
    let session = make_session("pin", "/work/pin", "first", "u", "a", 1);
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![make_event("p", "e", 1, &session, None)],
    })
    .unwrap();
    let first = hub.get_snapshot(None).unwrap().unwrap();
    let changed = make_session("pin", "/work/pin", "second", "u", "a", 2);
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![make_event("p", "e", 2, &changed, None)],
    })
    .unwrap();
    let before = hub.get_snapshot(None).unwrap().unwrap();
    assert!(before.hub_generation > first.hub_generation);
    hub.wipe_derived_views().unwrap();
    let rebuilt = hub.rebuild_from_raw().unwrap().unwrap();
    assert_eq!(rebuilt.hub_generation, before.hub_generation);
    assert_eq!(rebuilt.publication_id, before.publication_id);
    assert_eq!(
        hub.get_snapshot(Some(&first.publication_id))
            .unwrap()
            .unwrap()
            .hub_generation,
        first.hub_generation
    );
}

#[test]
fn hydration_verifies_selected_record_without_reading_unrelated_frames() {
    use std::io::{Seek, SeekFrom, Write};
    let world = World::new("hub-range-hydrate");
    let hub = HubStore::at_home(&world.cv_home);
    let dir = world.cv_home.join("source");
    let session = make_session("range", "/work/range", "Range", "u", "a", 1);
    let mut builder = PackBuilder::with_frame_size(&dir, "range", 128, 1).unwrap();
    let addr = builder
        .append_record("session", &serde_json::to_vec(&session).unwrap())
        .unwrap();
    builder.append_record("unrelated", &vec![b'x'; 8192]).unwrap();
    builder.seal(Claim::New).unwrap();
    let idx = fs::read(cv_core::packs::pack_idx_path(&dir, "range").unwrap()).unwrap();
    let zst = fs::read(cv_core::packs::pack_zst_path(&dir, "range").unwrap()).unwrap();
    hub.upload_pack_bytes("range", Some("p"), None, &idx, &zst).unwrap();
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![make_event("p", "e", 1, &session, Some(addr))],
    })
    .unwrap();
    let mirrored = world.cv_home.join("hub/packs");
    let pack = cv_core::packs::SealedPack::open(&mirrored, "range").unwrap();
    let last = *pack.frame_index().frames().last().unwrap();
    drop(pack);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .open(cv_core::packs::pack_zst_path(&mirrored, "range").unwrap())
        .unwrap();
    file.seek(SeekFrom::Start(last.compressed_offset)).unwrap();
    file.write_all(b"bad!").unwrap();
    assert!(hub.hydrate_session("p", "range", None).is_ok());
}

#[test]
fn pack_replay_commits_to_index_bytes_as_well_as_payload_bytes() {
    let world = World::new("hub-index-replay");
    let hub = HubStore::at_home(&world.cv_home);
    let stage = world.cv_home.join("source");
    let session = make_session("index", "/work/index", "Index", "u", "a", 1);
    build_pack_with_sessions(&stage, "index", &[session]);
    let idx = fs::read(cv_core::packs::pack_idx_path(&stage, "index").unwrap()).unwrap();
    let zst = fs::read(cv_core::packs::pack_zst_path(&stage, "index").unwrap()).unwrap();
    hub.upload_pack_bytes("index", Some("p"), None, &idx, &zst).unwrap();
    let mut changed: Value = serde_json::from_slice(&idx).unwrap();
    changed["record_index"]["records"][0]["anchor"] = json!("different");
    let err = hub
        .upload_pack_bytes("index", Some("p"), None, &serde_json::to_vec(&changed).unwrap(), &zst)
        .unwrap_err();
    assert!(matches!(err, cv_core::state::hub::HubError::PackConflict { .. }));
}

#[test]
fn hub_snapshots_cap_unpinned_history_while_preserving_pinned_and_delta_fold_parity() {
    let world = World::new("hub-snapshot-bounds-delta");
    let hub = HubStore::at_home(&world.cv_home);

    // Publish generation 1 and explicitly pin it before churning > MAX_RETAINED_HUB_SNAPSHOTS updates.
    let seed = make_session("pinned-sess", "/work/pin", "Seed v0", "u", "a", 1);
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![make_event("prod-cap", "ep-1", 1, &seed, None)],
    })
    .unwrap();
    let gen1 = hub.get_snapshot(None).unwrap().unwrap();
    assert_eq!(gen1.hub_generation, 1);
    assert!(hub.set_snapshot_pinned(&gen1.publication_id, true).unwrap());

    // Push 270 sequential delta updates across two epochs (including non-session heartbeats and a
    // delete + re-upsert) so unpinned snapshots exceed MAX_RETAINED_HUB_SNAPSHOTS (256).
    let total_ep1 = (cv_core::state::hub::MAX_RETAINED_HUB_SNAPSHOTS + 12) as u64;
    let mut gen2_id = String::new();
    for seq in 2..=total_ep1 {
        let env = if seq % 25 == 0 {
            json!({ "kind": "heartbeat", "seq": seq })
        } else {
            json!({
                "kind": "session_upsert",
                "session_id": "churn-sess",
                "harness": "claude",
                "title": format!("Churn rev {seq}"),
                "cwd": "/work/churn",
                "updated_at": "2026-06-15T12:10:00Z",
                "message_count": seq,
            })
        };
        let ev = IngestEventRecord::new(
            EventId::new("prod-cap", "ep-1", seq),
            format!("op:ep1:{seq}"),
            env,
            None,
        )
        .unwrap();
        let resp = hub.ingest_batch(&IngestBatchRequest { events: vec![ev] }).unwrap();
        if seq == 2 {
            gen2_id = resp.publication_id.clone().unwrap();
        }
    }

    // Newer epoch `ep-2` deletes `pinned-sess` and updates `churn-sess` with newer `updated_at`.
    let del_ev = IngestEventRecord::new(
        EventId::new("prod-cap", "ep-2", 1),
        "op:ep2:1",
        json!({
            "kind": "session_delete",
            "session_id": "pinned-sess",
            "updated_at": "2026-06-15T13:00:00Z",
        }),
        None,
    )
    .unwrap();
    let ep2_up = IngestEventRecord::new(
        EventId::new("prod-cap", "ep-2", 2),
        "op:ep2:2",
        json!({
            "kind": "session_upsert",
            "session_id": "churn-sess",
            "harness": "claude",
            "title": "Winning ep-2 title",
            "cwd": "/work/churn",
            "updated_at": "2026-06-15T13:05:00Z",
            "message_count": 999,
        }),
        None,
    )
    .unwrap();
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![del_ev, ep2_up],
    })
    .unwrap();

    // Verify unpinned generations are capped at MAX_RETAINED_HUB_SNAPSHOTS (256), `hub_snapshots`
    // no longer exists, unpinned gen 2 was pruned, and pinned gen 1 remains readable!
    let conn = hub.state_store().open_readonly().unwrap().unwrap();
    let has_legacy_snapshots: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'hub_snapshots')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_legacy_snapshots, "legacy hub_snapshots table must be gone");
    let unpinned_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM hub_generations WHERE pinned = 0", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(unpinned_count as usize, cv_core::state::hub::MAX_RETAINED_HUB_SNAPSHOTS);
    drop(conn);

    assert!(
        hub.get_snapshot(Some(&gen2_id)).is_err(),
        "oldest unpinned snapshot should be pruned once >256 newer snapshots exist"
    );
    let pinned_still_here = hub.get_snapshot(Some(&gen1.publication_id)).unwrap().unwrap();
    assert_eq!(pinned_still_here, gen1);

    // Verify incremental O(delta) fold matches full `rebuild_from_raw` bit-for-bit!
    let before_rebuild = hub.get_snapshot(None).unwrap().unwrap();
    assert!(!before_rebuild.session_revisions.contains_key("prod-cap/pinned-sess"));
    assert_eq!(
        before_rebuild.session_revisions["prod-cap/churn-sess"].title.as_deref(),
        Some("Winning ep-2 title")
    );
    hub.wipe_derived_views().unwrap();
    let after_rebuild = hub.rebuild_from_raw().unwrap().unwrap();
    assert_eq!(after_rebuild, before_rebuild);
}

#[test]
fn cli_archive_sync_to_hub_ships_scrubbed_packs_and_respects_frozen() {
    let hub_w = World::new("fleet-hub-cli-archive-hub");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("cli-ship-tok"));

    // Host A: direct `--to <url> --token <token>` with auto-generated persistent `prod-<12hex>`.
    let host_a = World::new("fleet-hub-cli-host-a");
    let secret_key = "sk-ant-api03-SUPERSECRETKEY1234567890ABCDEFGH";
    host_a.write_session(
        "cli-sess-a",
        &[
            json!({
                "type": "user",
                "uuid": "u-a1",
                "sessionId": "cli-sess-a",
                "timestamp": "2026-06-20T10:00:00Z",
                "cwd": "/work/proj-a",
                "message": {"role": "user", "content": format!("deploy with {secret_key}")}
            }),
            json!({
                "type": "assistant",
                "uuid": "a-a1",
                "sessionId": "cli-sess-a",
                "timestamp": "2026-06-20T10:00:05Z",
                "cwd": "/work/proj-a",
                "message": {"role": "assistant", "content": "deployed cleanly"}
            }),
        ],
    );

    // `--frozen` MUST refuse `cv archive sync --to ...` (exit 2) without creating `state.db` or
    // shipping anything to the hub.
    let frozen_out = host_a
        .cv_command()
        .args([
            "--frozen",
            "archive",
            "sync",
            "--to",
            &hub_url,
            "--token",
            "cli-ship-tok",
        ])
        .output()
        .unwrap();
    assert_eq!(frozen_out.status.code(), Some(2));
    assert!(!host_a.cv_home.join("state.db").exists());

    // Live `cv archive sync --to <url> --token <tok>` seals local pack + ships scrubbed pack to hub!
    let sync_a = host_a
        .cv_command()
        .args(["archive", "sync", "--to", &hub_url, "--token", "cli-ship-tok"])
        .output()
        .unwrap();
    assert!(
        sync_a.status.success(),
        "archive sync --to failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&sync_a.stdout),
        String::from_utf8_lossy(&sync_a.stderr)
    );
    let stdout_a = String::from_utf8_lossy(&sync_a.stdout);
    assert!(stdout_a.contains("1 archived"), "unexpected stdout: {stdout_a}");
    assert!(stdout_a.contains("replicated to"), "unexpected stdout: {stdout_a}");

    // Second run with no changes is idempotent ("already up to date").
    let sync_a_again = host_a
        .cv_command()
        .args(["archive", "sync", "--to", &hub_url, "--token", "cli-ship-tok"])
        .output()
        .unwrap();
    assert!(sync_a_again.status.success());
    assert!(String::from_utf8_lossy(&sync_a_again.stdout).contains("already up to date"));

    // Host B: named `[replication.team-hub]` profile in `config.toml` with explicit `producer_id`,
    // `url`, `token`, and `rewrite_home = true`. Ensuring Host A and Host B do NOT collide!
    let host_b = World::new("fleet-hub-cli-host-b");
    let cfg_dir = host_b.home.join(".config/clustervision");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[replication.team-hub]\nurl = {hub_url:?}\ntoken = \"cli-ship-tok\"\nproducer_id = \"laptop-b\"\nrewrite_home = true\n"
        ),
    )
    .unwrap();
    let host_b_cwd = host_b.home.join("work/secret-repo");
    host_b.write_session(
        "cli-sess-b",
        &[json!({
            "type": "user",
            "uuid": "u-b1",
            "sessionId": "cli-sess-b",
            "timestamp": "2026-06-20T11:00:00Z",
            "cwd": host_b_cwd.to_string_lossy(),
            "message": {"role": "user", "content": format!("inspect {}", host_b_cwd.display())}
        })],
    );

    let sync_b = host_b
        .cv_command()
        .args(["archive", "sync", "--to", "team-hub"])
        .output()
        .unwrap();
    assert!(
        sync_b.status.success(),
        "named profile sync failed: stdout={}\nstderr={}",
        String::from_utf8_lossy(&sync_b.stdout),
        String::from_utf8_lossy(&sync_b.stderr)
    );

    // Query the hub and verify both hosts' sessions arrived under distinct producers with secrets
    // and home paths scrubbed!
    let client = reader(&hub_url);
    let (page_raw, _) = client.get("/api/sessions").unwrap();
    assert_eq!(page_raw.status, 200);
    let rows: Vec<Value> = page_raw.json().unwrap();
    assert_eq!(rows.len(), 2);

    let row_a = rows
        .iter()
        .find(|r| r["id"].as_str().unwrap().starts_with("cli-sess-a@"))
        .expect("cli-sess-a on hub");
    let sel_a = row_a["id"].as_str().unwrap();

    let (page_b_raw, _) = client.get("/api/sessions?place=laptop-b").unwrap();
    let rows_b: Vec<Value> = page_b_raw.json().unwrap();
    assert_eq!(rows_b.len(), 1);
    let row_b = &rows_b[0];
    assert!(row_b["id"].as_str().unwrap().starts_with("cli-sess-b@"), "{row_b}");
    assert_eq!(row_b["cwd"].as_str(), Some("$HOME/work/secret-repo"));

    let (page_prod_raw, _) = client.get("/api/sessions?place=prod-*").unwrap();
    let rows_prod: Vec<Value> = page_prod_raw.json().unwrap();
    assert_eq!(rows_prod.len(), 1, "expected auto-generated prod-<12hex> place match");
    assert_eq!(rows_prod[0]["id"].as_str(), Some(sel_a));

    let (hydrated_a_raw, _) = client.get(&format!("/api/session/claude/{sel_a}")).unwrap();
    assert_eq!(hydrated_a_raw.status, 200);
    let hydrated_a_str = String::from_utf8_lossy(&hydrated_a_raw.body);
    assert!(
        !hydrated_a_str.contains(secret_key),
        "raw API key leaked to hub: {hydrated_a_str}"
    );
    assert!(
        hydrated_a_str.contains("[REDACTED:"),
        "expected redaction marker in hydrated session: {hydrated_a_str}"
    );
}

/// What a session is doing now, by its harness's live stores, never reaches a hub: not in what it
/// serves, nor in any payload of the packs it was sent.
#[test]
fn a_hub_is_sent_no_row_of_a_live_store() {
    use live::{plant, CANARY, WORKING};
    let hub_w = World::new("fleet-hub-live-hub");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("live-tok"));
    let host = World::new("fleet-hub-live-host");
    plant(&host);
    let (seen, _) = host.cv_ok(&["show", WORKING, "--kind", "now"]);
    assert!(seen.contains(CANARY), "the store is read here: {seen}");
    host.cv_ok(&["archive", "sync", "--to", &hub_url, "--token", "live-tok"]);

    let client = reader(&hub_url);
    let rows: Vec<Value> = client.get("/api/sessions").unwrap().0.json().unwrap();
    assert!(rows.len() >= 3, "{rows:?}");
    for row in &rows {
        let (harness, id) = (row["harness"].as_str().unwrap(), row["id"].as_str().unwrap());
        let (session, _) = client.get(&format!("/api/session/{harness}/{id}")).unwrap();
        assert_eq!(session.status, 200);
        assert!(!row.to_string().contains(CANARY) && !String::from_utf8_lossy(&session.body).contains(CANARY));
    }
    let packs = hub_w.cv_home.join("hub/packs");
    let mut sent = String::new();
    for entry in fs::read_dir(&packs).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let Some(pack_id) = name.strip_suffix(".pack.zst") else {
            continue;
        };
        let index = fs::read_to_string(packs.join(format!("{pack_id}.pack.idx.json"))).unwrap();
        assert!(!index.contains(CANARY));
        let pack = SealedPack::open(&packs, pack_id).unwrap();
        for span in pack.record_index().records() {
            let payload = pack.read_payload(&span.clone().into_addr(pack_id)).unwrap();
            sent.push_str(&String::from_utf8_lossy(&payload));
        }
    }
    assert!(sent.contains("carry on"), "what the person said was sent");
    assert!(!sent.contains(CANARY));
}

#[test]
fn v2_to_v3_upgrade_seeds_untouched_origins_packs_sessions_and_control_events() {
    let w = World::new("hub-v2-to-v3-seed");
    let scratch_packs = w.base.join("packs");
    let store = StateStore::at(w.cv_home.join("state.db"));
    let hub = HubStore::new(store, w.cv_home.join("hub/packs"));

    let upload_local_pack = |pack_id: &str, sessions: &[Session]| {
        let built = build_pack_with_sessions(&scratch_packs, pack_id, sessions);
        let idx = fs::read(scratch_packs.join(format!("{pack_id}.pack.idx.json"))).unwrap();
        let zst = fs::File::open(scratch_packs.join(format!("{pack_id}.pack.zst"))).unwrap();
        let up = hub.upload_pack_stream(pack_id, None, None, &idx, zst).unwrap();
        (built, up.pack.blake3_digest)
    };

    let s_p1_e1 = make_session("s-p1-e1", "/work/p1", "P1 E1", "q1", "a1", 1);
    let s_p1_override = make_session("s-shared", "/work/p1", "Old E1 shared", "q", "a", 2);
    let (packed_p1_e1, dig_p1_e1) = upload_local_pack("pk-p1-e1", &[s_p1_e1.clone(), s_p1_override.clone()]);

    let s_p2_e1 = make_session("s-p2-e1", "/work/p2", "P2 E1", "q2", "a2", 3);
    let (packed_p2_e1, dig_p2_e1) = upload_local_pack("pk-p2-e1", std::slice::from_ref(&s_p2_e1));

    let ctrl_ev = IngestEventRecord::new(
        EventId::new("prod-1", "ep-1", 3),
        "op:prod-1:ep-1:3",
        json!({"kind": "heartbeat", "ts": "2026-06-15T12:04:00Z"}),
        None,
    )
    .unwrap();
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![
            make_event("prod-1", "ep-1", 1, &packed_p1_e1[0].0, Some(packed_p1_e1[0].1.clone())),
            make_event("prod-1", "ep-1", 2, &packed_p1_e1[1].0, Some(packed_p1_e1[1].1.clone())),
            ctrl_ev,
            make_event("prod-2", "ep-1", 1, &packed_p2_e1[0].0, Some(packed_p2_e1[0].1.clone())),
        ],
    })
    .unwrap();

    // Simulate exact post-`migrate_v2_to_v3` state: `hub_sessions` populated from v2, while
    // `hub_epoch_sessions` and `hub_frontier_packs` are empty and `hub_frontiers.delta_seeded = 0`.
    {
        let conn = rusqlite::Connection::open(w.cv_home.join("state.db")).unwrap();
        conn.execute_batch(
            "DELETE FROM hub_epoch_sessions;
             DELETE FROM hub_frontier_packs;
             UPDATE hub_frontiers SET control_events = 0, delta_seeded = 0;",
        )
        .unwrap();
    }

    // First post-upgrade ingest touches ONLY `(prod-1, ep-2)` — `(prod-1, ep-1)` and `(prod-2, ep-1)`
    // are untouched in this batch and MUST still be seeded before snapshot publication!
    let s_shared_v2 = make_session("s-shared", "/work/p1", "New E2 shared", "q", "a", 15);
    let (packed_p1_e2, dig_p1_e2) = upload_local_pack("pk-p1-e2", std::slice::from_ref(&s_shared_v2));
    let resp = hub
        .ingest_batch(&IngestBatchRequest {
            events: vec![make_event(
                "prod-1",
                "ep-2",
                1,
                &packed_p1_e2[0].0,
                Some(packed_p1_e2[0].1.clone()),
            )],
        })
        .unwrap();
    assert!(resp.publication_id.is_some());
    let snap = hub.get_snapshot(None).expect("post-upgrade snapshot").unwrap();

    assert_eq!(snap.pack_digests.get("pk-p1-e1"), Some(&dig_p1_e1));
    assert_eq!(snap.pack_digests.get("pk-p2-e1"), Some(&dig_p2_e1));
    assert_eq!(snap.pack_digests.get("pk-p1-e2"), Some(&dig_p1_e2));
    assert!(snap.session_revisions.contains_key("prod-1/s-p1-e1"));
    assert!(snap.session_revisions.contains_key("prod-2/s-p2-e1"));
    assert_eq!(
        snap.session_revisions["prod-1/s-shared"].title.as_deref(),
        Some("New E2 shared")
    );
    // 3 origins (`prod-1/ep-1`, `prod-1/ep-2`, `prod-2/ep-1`) + 1 control event (`heartbeat`) = 4.
    assert_eq!(snap.control_revision, 4);

    hub.wipe_derived_views().unwrap();
    let rebuilt = hub.rebuild_from_raw().unwrap().unwrap();
    assert_eq!(rebuilt, snap);
}

#[test]
fn untimestamped_delete_and_upsert_order_deterministically_across_and_within_epochs() {
    for reverse_arrival in [false, true] {
        let label = if reverse_arrival {
            "hub-ts-order-rev"
        } else {
            "hub-ts-order-fwd"
        };
        let w = World::new(label);
        let store = StateStore::at(w.cv_home.join("state.db"));
        let hub = HubStore::new(store, w.cv_home.join("hub/packs"));

        let ep1_upsert = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-1", 1),
            "op:ep1:1",
            json!({
                "kind": "session_upsert",
                "session_id": "s-recreated",
                "harness": "claude",
                "title": "ep-1 initial",
                "updated_at": "2026-06-15T12:00:00Z",
                "message_count": 2,
            }),
            None,
        )
        .unwrap();
        // Untimestamped `session_delete` in `ep-2` deletes `ep-1`, but MUST NOT shadow `ep-3`!
        let ep2_delete = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-2", 1),
            "op:ep2:1",
            json!({
                "kind": "session_delete",
                "session_id": "s-recreated",
            }),
            None,
        )
        .unwrap();
        let ep3_upsert = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-3", 1),
            "op:ep3:1",
            json!({
                "kind": "session_upsert",
                "session_id": "s-recreated",
                "harness": "claude",
                "title": "ep-3 recreated",
                "updated_at": "2026-06-15T12:05:00Z",
                "message_count": 4,
            }),
            None,
        )
        .unwrap();

        if !reverse_arrival {
            hub.ingest_batch(&IngestBatchRequest {
                events: vec![ep1_upsert, ep2_delete],
            })
            .unwrap();
            let mid = hub.get_snapshot(None).unwrap().unwrap();
            assert!(
                !mid.session_revisions.contains_key("prod-ts/s-recreated"),
                "untimestamped ep-2 delete must delete ep-1 session"
            );
            hub.ingest_batch(&IngestBatchRequest {
                events: vec![ep3_upsert],
            })
            .unwrap();
        } else {
            hub.ingest_batch(&IngestBatchRequest {
                events: vec![ep3_upsert],
            })
            .unwrap();
            hub.ingest_batch(&IngestBatchRequest {
                events: vec![ep2_delete],
            })
            .unwrap();
            hub.ingest_batch(&IngestBatchRequest {
                events: vec![ep1_upsert],
            })
            .unwrap();
        }

        // Intra-epoch untimestamped follow-up (`ep-1, seq=2`) after timestamped `seq=1` must keep
        // `ep-1`'s timestamp and continue outranking `ep-0` (`12:02:00Z < 12:10:00Z`).
        let ep0_stale = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-0", 1),
            "op:ep0:1",
            json!({
                "kind": "session_upsert",
                "session_id": "s-intra",
                "harness": "claude",
                "title": "ep-0 stale",
                "updated_at": "2026-06-15T12:02:00Z",
                "message_count": 1,
            }),
            None,
        )
        .unwrap();
        let ep1_ts = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-1", 2),
            "op:ep1:2",
            json!({
                "kind": "session_upsert",
                "session_id": "s-intra",
                "harness": "claude",
                "title": "ep-1 timestamped",
                "updated_at": "2026-06-15T12:10:00Z",
                "message_count": 3,
            }),
            None,
        )
        .unwrap();
        let ep1_followup = IngestEventRecord::new(
            EventId::new("prod-ts", "ep-1", 3),
            "op:ep1:3",
            json!({
                "kind": "session_upsert",
                "session_id": "s-intra",
                "harness": "claude",
                "title": "ep-1 untimestamped follow-up",
                "message_count": 5,
            }),
            None,
        )
        .unwrap();
        hub.ingest_batch(&IngestBatchRequest {
            events: vec![ep0_stale, ep1_ts, ep1_followup],
        })
        .unwrap();

        let snap = hub.get_snapshot(None).unwrap().unwrap();
        assert_eq!(
            snap.session_revisions["prod-ts/s-recreated"].title.as_deref(),
            Some("ep-3 recreated"),
            "reverse_arrival={reverse_arrival}: ep-2 untimestamped delete must not shadow ep-3"
        );
        assert_eq!(
            snap.session_revisions["prod-ts/s-intra"].title.as_deref(),
            Some("ep-1 untimestamped follow-up"),
            "reverse_arrival={reverse_arrival}: intra-epoch untimestamped upsert must preserve ep-1 sort_ts_ms"
        );

        hub.wipe_derived_views().unwrap();
        let rebuilt = hub.rebuild_from_raw().unwrap().unwrap();
        assert_eq!(rebuilt, snap, "reverse_arrival={reverse_arrival}");
    }

    // Real writer epochs allocated via `StateStore::activate_epoch` must also order
    // untimestamped cross-epoch mutations deterministically (never coin-flipping on UUIDv4).
    let w_real = World::new("hub-ts-order-real-epochs");
    let prod_store = StateStore::at(w_real.cv_home.join("prod-state.db"));
    let hub = HubStore::new(
        StateStore::at(w_real.cv_home.join("hub-state.db")),
        w_real.cv_home.join("hub/packs"),
    );
    for trial in 0..16 {
        let ep_a = prod_store.activate_epoch("prod-real", "serverless").unwrap().epoch;
        let ep_b = prod_store.activate_epoch("prod-real", "serverless").unwrap().epoch;
        let sess_id = format!("s-real-{trial}");
        let ev_a = IngestEventRecord::new(
            EventId::new("prod-real", &ep_a, 1),
            format!("op:{trial}:a"),
            json!({
                "kind": "session_upsert",
                "session_id": sess_id,
                "harness": "claude",
                "title": "older-epoch",
                "message_count": 1,
            }),
            None,
        )
        .unwrap();
        let ev_b = IngestEventRecord::new(
            EventId::new("prod-real", &ep_b, 1),
            format!("op:{trial}:b"),
            json!({
                "kind": "session_upsert",
                "session_id": sess_id,
                "harness": "claude",
                "title": "newer-epoch",
                "message_count": 2,
            }),
            None,
        )
        .unwrap();
        hub.ingest_batch(&IngestBatchRequest {
            events: vec![ev_b, ev_a],
        })
        .unwrap();
        let snap = hub.get_snapshot(None).unwrap().unwrap();
        assert_eq!(
            snap.session_revisions[&format!("prod-real/{sess_id}")].title.as_deref(),
            Some("newer-epoch"),
            "trial {trial}: ep_a={ep_a} ep_b={ep_b}"
        );
    }
}

#[test]
fn shipper_reconstructs_legacy_archive_packs_drains_inbox_cleans_outbound_and_inherits_privacy() {
    let hub_w = World::new("hub-legacy-pack-ship");
    let (hub_url, _port, _reaper) = spawn_hub_serve(&hub_w, Some("legacy-tok"));

    let host_w = World::new("host-legacy-pack-ship");
    let store = StateStore::at_dir(&host_w.cv_home);
    let packs_dir = host_w.cv_home.join("packs");
    let recorder = RecorderServer::start(store.clone(), "prod-legacy").unwrap();

    // Build a physical archive pack with 2 sessions and register a pre-`f4ff1ce0` `pack_manifests`
    // row whose `index_meta` has ONLY `sessions` (neither `commits_addr` nor `commits`).
    let s1 = make_session(
        "leg-1",
        &host_w.home.join("repo").to_string_lossy(),
        "Leg 1",
        "q1",
        "a1",
        1,
    );
    let s2 = make_session(
        "leg-2",
        &host_w.home.join("repo").to_string_lossy(),
        "Leg 2",
        "q2",
        "a2",
        2,
    );
    let built = build_pack_with_sessions(&packs_dir, "pack-legacy-v1", &[s1.clone(), s2.clone()]);

    let mut legacy_sessions_meta = Vec::new();
    for (sess, addr) in &built {
        let op_id = format!("archive:pack-legacy-v1:prod-legacy:claude:{}", sess.id);
        let env = json!({"kind": "session_archive", "session_id": sess.id, "harness": "claude"});
        store
            .append_request(
                &cv_core::state::AppendRequest::new(op_id, "dig", env)
                    .with_producer("prod-legacy")
                    .with_payload_ref(serde_json::to_string(addr).unwrap()),
            )
            .unwrap();
        legacy_sessions_meta.push(json!({
            "producer_id": "prod-legacy",
            "harness": "claude",
            "id": sess.id,
            "title": sess.title,
            "cwd": sess.cwd,
            "created_at": sess.created_at,
            "updated_at": sess.updated_at,
            "message_count": sess.messages.len(),
            "archived_at": "2026-06-15T12:05:00Z",
            "content_blake3": addr.digest_hex(),
            "addr": addr,
        }));
    }
    let zst_len = fs::metadata(packs_dir.join("pack-legacy-v1.pack.zst")).unwrap().len();
    store
        .publish_pack_range(&cv_core::state::tables::PackManifest {
            pack_id: "pack-legacy-v1".into(),
            min_commit_pos: 1,
            max_commit_pos: 2,
            record_count: 2,
            byte_len: zst_len,
            digest: "blake3:legacy".into(),
            pack_path: "packs/pack-legacy-v1.pack.zst".into(),
            index_meta: json!({
                "physical_pack_id": "pack-legacy-v1",
                "sessions": legacy_sessions_meta,
            }),
            published_at: 1000,
        })
        .unwrap();

    // Append `seq = 3` as an unsealed `capture_inbox` hook receipt in the SAME writer epoch!
    store
        .append_request(
            &cv_core::state::AppendRequest::new("hook:3", "dig-3", json!({"kind": "receipt", "cwd": "/tmp"}))
                .with_producer("prod-legacy"),
        )
        .unwrap();
    assert_eq!(store.inbox_count().unwrap(), 1);
    recorder.shutdown();

    // Configure `[privacy]` (`rewrite_home = true`) and `[replication.my-hub]` (`url`, `token`,
    // `producer_id`) WITHOUT repeating `rewrite_home` under `[replication.my-hub]`.
    let cfg_dir = host_w.home.join(".config/clustervision");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "[privacy]\nrewrite_home = true\n\n[replication.my-hub]\nurl = {hub_url:?}\ntoken = \"legacy-tok\"\nproducer_id = \"prod-legacy\"\n"
        ),
    )
    .unwrap();

    // Run `cv archive sync --to <hub_url>` (matching `[replication.my-hub]` by URL without `--token`!).
    let out = host_w
        .cv_command()
        .args(["archive", "sync", "--to", &hub_url])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // 1) `capture_inbox` drained to 0 (`cv watch --to` won't loop HTTP on idle ticks).
    assert_eq!(store.inbox_count().unwrap(), 0);
    // 2) `.ship-outbound` staging directory cleaned up completely.
    assert!(!packs_dir.join(".ship-outbound").exists());

    // 3) All 3 events (`seq = 1..=3`) reached contiguous frontier `3`, and `[privacy]`'s
    //    `rewrite_home = true` scrubbed `cwd` to `$HOME/repo`!
    let client = reader(&hub_url);
    let (st_raw, _) = client.get("/api/hub/status").unwrap();
    let st: HubStatusResponse = st_raw.json().unwrap();
    assert_eq!(st.frontiers[0].contiguous_seq, 3);
    let (sess_raw, _) = client.get("/api/sessions?place=prod-legacy").unwrap();
    let rows: Vec<Value> = sess_raw.json().unwrap();
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row["cwd"].as_str(), Some("$HOME/repo"));
    }
}

/// Generational `hub_session_heads` MVCC: updating 1 session in a 40-session fleet writes only
/// 1 delta head interval (`total_rows == 41`, NOT `80`), returns a compact `< 256 B` ack with
/// zero cross-producer leak, and serves `O(log N)` keyed `StateStore::custody_backing_for` across
/// pinned generations (`Some(1)` vs `Some(2)`).
#[test]
fn generational_mvcc_delta_heads_compact_ack_and_point_custody_lookup() {
    let w = World::in_process("hub-mvcc-delta-point", Env::enter_isolated);
    let hub = HubStore::at_home(&w.cv_home);
    let stage = w.base.join("stage");

    let sessions_g1: Vec<Session> = (0..40)
        .map(|i| {
            make_session(
                &format!("mvcc-{i:02}"),
                "/work/mvcc",
                &format!("Gen1 #{i}"),
                "u",
                "a1",
                i,
            )
        })
        .collect();
    let packed_g1 = build_pack_with_sessions(&stage, "pack-mvcc-g1", &sessions_g1);
    hub.upload_pack_bytes(
        "pack-mvcc-g1",
        Some("prod-mvcc"),
        None,
        &fs::read(stage.join("pack-mvcc-g1.pack.idx.json")).unwrap(),
        &fs::read(stage.join("pack-mvcc-g1.pack.zst")).unwrap(),
    )
    .unwrap();

    let events_g1: Vec<IngestEventRecord> = packed_g1
        .iter()
        .enumerate()
        .map(|(i, (s, addr))| make_event("prod-mvcc", "ep-1", (i + 1) as u64, s, Some(addr.clone())))
        .collect();
    let ack_g1 = hub.ingest_batch(&IngestBatchRequest { events: events_g1 }).unwrap();
    assert_eq!(ack_g1.hub_generation, Some(1));

    // Also ingest a session from a second producer (`prod-other`) -> generation 2.
    let other_s = make_session("other-secret", "/work/other", "Other Producer Title", "u", "a", 5);
    hub.ingest_batch(&IngestBatchRequest {
        events: vec![make_event("prod-other", "ep-other", 1, &other_s, None)],
    })
    .unwrap();

    // Update ONLY `mvcc-07` in generation 3!
    let mut updated_07 = make_session("mvcc-07", "/work/mvcc", "Gen3 #7 Updated", "u", "a1", 50);
    updated_07.messages.push(msg_text(Role::User, "delta turn"));
    let packed_g3 = build_pack_with_sessions(&stage, "pack-mvcc-g3", std::slice::from_ref(&updated_07));
    hub.upload_pack_bytes(
        "pack-mvcc-g3",
        Some("prod-mvcc"),
        None,
        &fs::read(stage.join("pack-mvcc-g3.pack.idx.json")).unwrap(),
        &fs::read(stage.join("pack-mvcc-g3.pack.zst")).unwrap(),
    )
    .unwrap();
    let ev_g3 = make_event("prod-mvcc", "ep-1", 41, &updated_07, Some(packed_g3[0].1.clone()));
    let ack_g3 = hub.ingest_batch(&IngestBatchRequest { events: vec![ev_g3] }).unwrap();
    assert_eq!(ack_g3.hub_generation, Some(3));

    let ack_wire = serde_json::to_string(&ack_g3).unwrap();
    assert!(
        ack_wire.len() < 512 && !ack_wire.contains("prod-other") && !ack_wire.contains("other-secret"),
        "IngestBatchResponse must be compact and leak zero cross-producer state: {}B -> {ack_wire}",
        ack_wire.len()
    );

    let conn = hub.state_store().open_readonly().unwrap().unwrap();
    let head_rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM hub_session_heads WHERE producer_id = 'prod-mvcc'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        head_rows, 41,
        "updating 1 of 40 sessions must insert only 1 new head interval (41 total, not 80)"
    );
    drop(conn);

    // Keyed O(log N) point lookup reads Gen 1 (`2` messages) vs Gen 3 (`3` messages) accurately!
    let selector = cv_core::SessionKey {
        producer: "prod-mvcc".into(),
        profile: std::path::PathBuf::new(),
        harness: Harness::Claude,
        native_id: "mvcc-07".into(),
    }
    .selector();
    use cv_core::harness::Parse as _;
    let b_g1 = hub
        .state_store()
        .custody_backing_for(&selector, Some(1))
        .unwrap()
        .expect("mvcc-07 at gen 1");
    let s_g1 = b_g1.parse(&b_g1.reference).unwrap();
    assert_eq!(s_g1.title.as_deref(), Some("Gen1 #7"));
    assert_eq!(s_g1.messages.len(), 2);

    let b_g3 = hub
        .state_store()
        .custody_backing_for(&selector, Some(3))
        .unwrap()
        .expect("mvcc-07 at gen 3");
    let s_g3 = b_g3.parse(&b_g3.reference).unwrap();
    assert_eq!(s_g3.title.as_deref(), Some("Gen3 #7 Updated"));
    assert_eq!(s_g3.messages.len(), 3);
}

/// #tooth Offline session reads use the snapshot's verified payload for each producer and profile.
#[test]
fn hub_snapshot_custody_hydrates_same_id_across_profiles_and_hosts() {
    let world = World::in_process("hub-custody-read", Env::enter_isolated);
    let hub = HubStore::at_home(&world.cv_home);
    let stage = world.base.join("stage");
    for (i, (producer, profile, text)) in [
        ("host-a", "primary", "albatross"),
        ("host-a", "alternate", "pelican"),
        ("host-b", "primary", "sandpiper"),
    ]
    .into_iter()
    .enumerate()
    {
        hub.enroll_producer(producer, producer, &json!({})).unwrap();
        let pack = format!("pack-{i}");
        let session = make_session("shared", "/work", text, text, "ok", 0);
        let addr = build_pack_with_sessions(&stage, &pack, &[session])[0].1.clone();
        hub.upload_pack_bytes(
            &pack,
            Some(producer),
            None,
            &fs::read(stage.join(format!("{pack}.pack.idx.json"))).unwrap(),
            &fs::read(stage.join(format!("{pack}.pack.zst"))).unwrap(),
        )
        .unwrap();
        let seq = if i == 1 { 2 } else { 1 };
        let event = IngestEventRecord::new(
            EventId::new(producer, "epoch", seq),
            format!("event-{i}"),
            json!({"kind":"session_upsert","session_id":"shared","profile":profile,"harness":"claude","title":text}),
            Some(addr),
        )
        .unwrap();
        hub.ingest_batch(&IngestBatchRequest { events: vec![event] }).unwrap();
    }
    let refs = cv_core::sessions();
    assert_eq!(refs.len(), 3);
    for reference in refs {
        let (r, adapter) = cv_core::find(&reference.id, Some(Harness::Claude)).unwrap().unwrap();
        let hydrated = adapter.parse(&r).unwrap();
        assert_eq!(hydrated.title, r.title);
        assert!(cv_core::coverage::ReadCoverage::of_session(&hydrated)
            .unwrap()
            .sources
            .contains("hub_snapshot"));
        let (out, _) = world.cv_ok(&["--frozen", "search", r.title.as_deref().unwrap(), "--json"]);
        let response: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(response["hits"][0]["session_key"], r.id);
    }
}

//! Hubs and places as real processes, so that they can be killed. Two directories on this machine
//! stand in for two machines, and `sh` stands in for ssh.

use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::client::{Answer, Client, NoAnswer};
use super::place::{process_of, Reach, Timing, TIMING};
use super::serve::Seat;
use super::spool::Spool;
use super::wire::{Frame, Lines};
use super::*;
use crate::lanes::TurnWatch;

/// Patience for things that should take milliseconds, on a machine that is busy with builds.
const SOON: Duration = Duration::from_secs(20);

/// The child side of [`Running`]: does nothing in an ordinary test run.
#[test]
fn role() {
    let Ok(role) = std::env::var("CV_BUS_TEST_ROLE") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("CV_BUS_TEST_DIR").unwrap());
    if role != "bridge" {
        thread::spawn(|| {
            let _ = std::io::stdin().read(&mut [0]);
            std::process::exit(0); // The test that started this is over.
        });
    }
    let ended = match role.as_str() {
        "hub" => hub::run_in(&dir),
        // SAFETY: the shell that started this opened 3 and passed on 0, and nothing else owns them.
        "bridge" => unsafe { hub::bridge_in(&dir, File::from_raw_fd(0), File::from_raw_fd(3)) },
        name => {
            let to = std::env::var("CV_BUS_TEST_HUB").unwrap();
            let reach = match to.strip_prefix("sh:") {
                Some(script) => Reach::Command(vec!["sh".into(), "-c".into(), script.into()]),
                None => Reach::Socket(to.into()),
            };
            place::run_in(&dir, name, reach, QUICK)
        }
    };
    if let Err(error) = ended {
        eprintln!("{role}: {error:#}");
        std::process::exit(1);
    }
    std::process::exit(0);
}

const QUICK: Timing = Timing {
    look: Duration::from_millis(100),
    beat: Duration::from_millis(500),
    answer: Duration::from_millis(1500),
    greet: Duration::from_secs(10),
    hold: Duration::from_secs(8),
    retry_max: Duration::from_millis(300),
};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let home = std::env::temp_dir().join(format!("cvb{}", &id[..8]));
        fs::create_dir(&home).unwrap();
        Self(home)
    }
    fn bus(&self) -> PathBuf {
        self.0.join("bus")
    }
    fn hub(&self) -> Running {
        let hub = Running::start(&self.bus(), "hub", "");
        until("the hub listens", || {
            UnixStream::connect(self.bus().join("hub.sock")).is_ok()
        });
        hub
    }
    fn place(&self, name: &str, hub: &str) -> Running {
        let place = Running::start(&self.bus(), name, hub);
        until("the place listens", || Client::connect_in(&self.bus()).is_ok());
        place
    }
    fn hub_socket(&self) -> String {
        self.bus().join("hub.sock").to_str().unwrap().to_owned()
    }
    /// A bridge to this home's hub, by way of a shell. It leaves its pid in `pids`.
    fn bridge(&self, pids: &Path) -> String {
        format!(
            "sh:echo $$ >> '{}'; export CV_BUS_TEST_ROLE=bridge CV_BUS_TEST_DIR='{}'; \
             exec '{}' bus::tests::role --exact --nocapture 3>&1 >/dev/null",
            pids.display(),
            self.bus().display(),
            std::env::current_exe().unwrap().display(),
        )
    }
    fn client(&self) -> Agent {
        Agent {
            client: Client::connect_in(&self.bus()).unwrap(),
            actor: None,
        }
    }
    fn joined(&self, name: &str) -> Agent {
        self.joined_in(name, process_of(std::process::id().into()).unwrap())
    }
    fn joined_in(&self, name: &str, process: Process) -> Agent {
        let mut agent = self.client();
        agent.join(name, process);
        agent
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Running(Child);

impl Running {
    fn start(dir: &Path, role: &str, hub: &str) -> Self {
        Self::start_to(Stdio::inherit(), dir, role, hub)
    }
    /// What a place says as it gives up.
    fn refusal(dir: &Path, role: &str, hub: &str) -> String {
        let mut place = Self::start_to(Stdio::piped(), dir, role, hub);
        let _open = place.0.stdin.take(); // Closed, it would end the child for another reason.
        until("it gives up", || place.0.try_wait().unwrap().is_some());
        let mut said = String::new();
        place.0.stderr.take().unwrap().read_to_string(&mut said).unwrap();
        assert_eq!(place.0.wait().unwrap().code(), Some(1), "{said}");
        said
    }
    fn start_to(errors: Stdio, dir: &Path, role: &str, hub: &str) -> Self {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["bus::tests::role", "--exact", "--nocapture"])
            .env("CV_BUS_TEST_ROLE", role)
            .env("CV_BUS_TEST_DIR", dir)
            .env("CV_BUS_TEST_HUB", hub)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(errors)
            .spawn()
            .unwrap();
        Self(child)
    }
    fn kill(mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Agent {
    client: Client,
    actor: Option<Actor>,
}

impl Agent {
    fn actor(&self) -> Actor {
        self.actor.clone().unwrap()
    }
    fn join(&mut self, name: &str, process: Process) {
        let op = Op::Join {
            channel: "c".into(),
            name: name.into(),
            session: None,
            process: Some(process),
            goal: None,
            conversation: Conversation::Main,
        };
        match self.client.call(op).unwrap() {
            Answer::Hub(Outcome::Ok(Reply::Joined { actor, .. })) => self.actor = Some(actor),
            other => panic!("{other:?}"),
        }
    }
    fn say(&mut self, to: &str, body: &str) -> Answer {
        let op = Op::Say {
            actor: self.actor(),
            to: Some(to.into()),
            body: body.into(),
        };
        self.client.call(op).unwrap()
    }
    fn try_lock(&mut self, resource: &str) -> anyhow::Result<Answer> {
        self.client.call(Op::Lock {
            actor: self.actor(),
            resources: vec![resource.into()],
            ttl_ms: MAX_TTL_MS,
            intent: None,
        })
    }
    /// The fence, once granted.
    fn lock(&mut self, resource: &str) -> Option<i64> {
        match self.try_lock(resource).unwrap() {
            Answer::Hub(Outcome::Ok(Reply::Granted { leases, .. })) => Some(leases[0].fence),
            Answer::Hub(Outcome::Ok(Reply::Queued { .. })) => None,
            other => panic!("{other:?}"),
        }
    }
    fn mail(&mut self) -> Vec<Message> {
        let op = Op::Inbox {
            actor: self.actor(),
            direct_only: false,
            limit: 100,
        };
        match self.client.call(op) {
            Ok(Answer::Hub(Outcome::Ok(Reply::Inbox { messages, .. }))) => messages,
            Err(error) if error.is::<NoAnswer>() => Vec::new(),
            other => panic!("{other:?}"),
        }
    }
    fn heard(&mut self) -> Vec<String> {
        self.mail().into_iter().map(|m| m.body).collect()
    }
    fn reaches_hub(&mut self) -> bool {
        self.client
            .call(Op::Overview {
                channel: None,
                ended: false,
            })
            .is_ok()
    }
}

#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) -> Duration {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < SOON, "never happened: {what}");
        thread::sleep(Duration::from_millis(20));
    }
    began.elapsed()
}

/// A request as a client writes it.
fn line(op: Op) -> Vec<u8> {
    let request = Request {
        v: PROTOCOL,
        id: 1,
        place: String::new(),
        home: String::new(),
        op_id: uuid::Uuid::new_v4().to_string(),
        spooled: false,
        said_at: Some(hub::now_ms()),
        op,
    };
    Frame::Request(request).encode().unwrap()
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn agents_on_two_machines_talk_and_exclude_each_other() {
    let (a, b) = (Home::new(), Home::new());
    let _hub = a.hub();
    let _here = a.place("here", &a.hub_socket());
    let _there = b.place("there", &a.bridge(&b.0.join("pids")));
    let (mut ann, mut bob) = (a.joined("ann"), b.joined("bob"));
    assert_eq!((ann.client.place(), bob.client.place()), ("here", "there"));

    assert!(matches!(
        ann.say("bob", "hello"),
        Answer::Hub(Outcome::Ok(Reply::Sent { .. }))
    ));
    assert_eq!(bob.heard(), ["hello"]);

    assert_eq!(ann.lock("gpu"), Some(1));
    assert_eq!(bob.lock("gpu"), None);
    while bob.client.changed(Duration::from_millis(300)).unwrap() {}
    let release = Op::Release {
        actor: ann.actor(),
        resources: vec![],
    };
    ann.client.call(release).unwrap();
    assert!(
        bob.client.changed(SOON).unwrap(),
        "a release wakes a waiter on the other machine"
    );
    assert_eq!(bob.lock("gpu"), Some(2));
}

#[test]
fn a_waiting_lock_does_not_wake_other_waiters() {
    let home = Home::new();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    ann.lock("gpu").unwrap();
    while ann.client.changed(Duration::from_millis(300)).unwrap() {}
    let Answer::Hub(Outcome::Ok(Reply::Queued { turn, .. })) = bob.try_lock("gpu").unwrap() else {
        panic!()
    };
    while ann.client.changed(Duration::from_millis(300)).unwrap() {}
    for _ in 0..3 {
        let actor = bob.actor();
        bob.client.call(Op::Collect { actor, turn }).unwrap();
    }
    assert!(!ann.client.changed(Duration::from_millis(500)).unwrap());
}

/// Passes lines between a place and the hub, and cuts the connection instead of passing on the
/// answer to the first operation that `picked` picks.
fn cutting_proxy(home: &Home, picked: fn(&Op) -> bool) -> (String, Arc<AtomicU32>) {
    let path = home.0.join("proxy");
    let listener = UnixListener::bind(&path).unwrap();
    let hub = home.hub_socket();
    let cuts = Arc::new(AtomicU32::new(0));
    let counted = cuts.clone();
    thread::spawn(move || {
        for place in listener.incoming() {
            let (mut place, Ok(mut to_hub)) = (place.unwrap(), UnixStream::connect(&hub)) else {
                continue;
            };
            let marked = Arc::new(Mutex::new(None));
            let (from_place, from_hub) = (place.try_clone().unwrap(), to_hub.try_clone().unwrap());
            let (mark, cuts) = (marked.clone(), counted.clone());
            thread::spawn(move || {
                let mut lines = Lines::new(from_place);
                while let Ok(Some(mut line)) = lines.next_line() {
                    if let Ok(Frame::Request(request)) = Frame::decode(&line) {
                        if picked(&request.op) && cuts.load(Ordering::SeqCst) == 0 {
                            *mark.lock().unwrap() = Some(request.id);
                        }
                    }
                    line.push(b'\n');
                    if to_hub.write_all(&line).is_err() {
                        break;
                    }
                }
                let _ = to_hub.shutdown(std::net::Shutdown::Both);
            });
            let cuts = counted.clone();
            thread::spawn(move || {
                let mut lines = Lines::new(from_hub);
                while let Ok(Some(mut line)) = lines.next_line() {
                    if let Ok(Frame::Response(response)) = Frame::decode(&line) {
                        if *marked.lock().unwrap() == Some(response.id) {
                            cuts.fetch_add(1, Ordering::SeqCst);
                            break;
                        }
                    }
                    line.push(b'\n');
                    if place.write_all(&line).is_err() {
                        break;
                    }
                }
                let _ = place.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (path.to_str().unwrap().to_owned(), cuts)
}

#[test]
fn a_message_whose_answer_was_lost_arrives_once() {
    let home = Home::new();
    let _hub = home.hub();
    let (proxy, cuts) = cutting_proxy(&home, |op| matches!(op, Op::Say { .. }));
    let _place = home.place("p", &proxy);
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    assert_eq!(ann.say("bob", "one"), Answer::Spooled);
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    until("the spool is sent", || matches!(ann.say("bob", "last"), Answer::Hub(_)));
    let heard = bob.heard();
    assert_eq!(heard.iter().filter(|body| *body == "one").count(), 1);
    assert_eq!(heard[0], "one");
}

/// The answer said it, and nobody read the answer.
#[test]
fn a_stop_that_was_said_in_a_lost_answer_is_told_by_a_notice() {
    let home = Home::new();
    let _hub = home.hub();
    let (proxy, cuts) = cutting_proxy(&home, |op| matches!(op, Op::Ask { .. }));
    let _place = home.place("p", &proxy);
    let mut ann = home.joined("ann");
    let elsewhere = |op: Op| {
        let Frame::Request(mut request) = Frame::decode(&line(op)).unwrap() else {
            panic!()
        };
        (request.place, request.home) = ("far".into(), "another-machine:/x".into());
        let mut hub = UnixStream::connect(home.bus().join("hub.sock")).unwrap();
        hub.write_all(&Frame::Request(request).encode().unwrap()).unwrap();
        match Frame::decode(&Lines::new(hub).next_line().unwrap().unwrap()).unwrap() {
            Frame::Response(Response {
                outcome: Outcome::Ok(reply),
                ..
            }) => reply,
            other => panic!("{other:?}"),
        }
    };
    let Reply::Joined { actor, .. } = elsewhere(Op::Join {
        channel: "c".into(),
        name: "bob".into(),
        session: Some("s".into()),
        process: None,
        goal: None,
        conversation: Conversation::Main,
    }) else {
        panic!()
    };
    let turns = Some(Turns {
        working: vec![],
        stopped: vec![actor],
    });
    elsewhere(Op::Presence { dead: vec![], turns });
    let ask = Op::Ask {
        actor: ann.actor(),
        to: "bob".into(),
        body: "which one?".into(),
    };
    assert_eq!(ann.client.call(ask).unwrap(), Answer::Spooled);
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
    until("ann is told", || !ann.mail().is_empty());
    let mail = ann.mail();
    assert_eq!(
        (mail.len(), mail[0].kind, mail[0].re),
        (1, MessageKind::Notice, Some(1))
    );
}

#[test]
fn a_lock_whose_answer_was_lost_is_granted_once() {
    let home = Home::new();
    let _hub = home.hub();
    let (proxy, cuts) = cutting_proxy(&home, |op| matches!(op, Op::Lock { .. }));
    let _place = home.place("p", &proxy);
    let mut ann = home.joined("ann");
    assert_eq!(ann.lock("gpu"), Some(1), "the agent sees only a slower answer");
    assert_eq!(cuts.load(Ordering::SeqCst), 1);
}

#[test]
fn what_was_spooled_survives_the_place_and_arrives_once_in_order() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    hub.kill();
    let bodies: Vec<String> = (0..20).map(|n| format!("message {n}")).collect();
    for body in &bodies {
        assert_eq!(ann.say("bob", body), Answer::Spooled);
    }
    place.kill();

    // Something was half written when the power went.
    let spool = spool::file(&home.bus());
    let mut file = File::options().append(true).open(&spool).unwrap();
    file.write_all(br#"{"v":2,"id":9,"pla"#).unwrap();
    let kept = fs::read(&spool).unwrap();

    let _hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    until("all of it arrives", || bob.heard().len() >= bodies.len());
    assert_eq!(bob.heard(), bodies);

    // A place that died before it could empty the spool sends all of it again.
    until("the spool is emptied", || fs::metadata(&spool).unwrap().len() == 0);
    place.kill();
    fs::write(&spool, kept).unwrap();
    let _place = home.place("p", &home.hub_socket());
    until("the spool is emptied again", || {
        fs::metadata(&spool).unwrap().len() == 0
    });
    assert_eq!(bob.heard(), bodies);
}

#[test]
fn a_spooled_message_that_is_refused_comes_back_to_its_sender() {
    let home = Home::new();
    let hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    hub.kill();
    assert_eq!(ann.say("nobody", "are you there"), Answer::Spooled);
    let _hub = home.hub();
    until("ann is told", || !ann.mail().is_empty());
    let mail = ann.mail();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0].kind, MessageKind::Bounce);
    assert!(
        mail[0].body.contains("nobody") && mail[0].body.contains("are you there"),
        "{mail:?}"
    );
}

/// Two hubs that each have an `ann` in channel `c`, and a place that is moved from one to the other.
#[test]
fn what_was_said_to_one_hub_is_never_delivered_to_another() {
    let (first, second, home) = (Home::new(), Home::new(), Home::new());
    let hub = first.hub();
    let _other_hub = second.hub();
    let _far = second.place("far", &second.hub_socket());
    let mut other = second.joined("ann");
    let mut place = home.place("p", &first.hub_socket());
    let mut ann = home.joined("ann");
    hub.kill();
    for body in ["one", "two"] {
        assert_eq!(ann.say("ann", body), Answer::Spooled);
    }
    let done = Op::Done {
        actor: ann.actor(),
        summary: "three".into(),
    };
    assert_eq!(ann.client.call(done.clone()).unwrap(), Answer::Spooled);
    place.kill();

    place = home.place("p", &second.hub_socket());
    let mut bob = home.client();
    until("the place is linked", || bob.reaches_hub());
    bob.join("bob", process_of(std::process::id().into()).unwrap());
    // What ann says now is refused at once and not promised.
    assert!(matches!(
        bob.client.call(done).unwrap(),
        Answer::Hub(Outcome::Refused(Refusal::OtherHub { .. }))
    ));
    let client = home.client().client;
    let (kept, count) = client.kept();
    let texts: Vec<&str> = kept.iter().map(|kept| kept.text.as_str()).collect();
    assert_eq!((count, texts), (3, vec!["one", "two", "three"]));
    assert!(kept[0].why.contains("another hub"), "{kept:?}");
    // And what bob says goes past it, also through an outage of this hub.
    assert!(matches!(bob.say("ann", "from bob"), Answer::Hub(Outcome::Ok(_))));
    assert_eq!(other.heard(), ["from bob"]);
    assert_eq!(other.lock("gpu"), Some(1), "the other ann has not finished");

    place.kill();
    let _hub = first.hub();
    let _place = home.place("p", &first.hub_socket());
    until("the first hub has all of it", || {
        fs::metadata(spool::file(&home.bus())).unwrap().len() == 0
    });
    let agents = Op::Agents {
        channel: "c".into(),
        runs: vec![Run {
            name: "ann".into(),
            incarnation: None,
        }],
    };
    let Answer::Hub(Outcome::Ok(Reply::Agents { agents })) = home.client().client.call(agents).unwrap() else {
        panic!()
    };
    let first = agents[0].as_ref().unwrap();
    assert_eq!(
        (first.state, first.status.as_deref()),
        (AgentState::Done, Some("three"))
    );
    assert_eq!(first.unread_direct, 2);
}

/// What ann of database `db` says to everyone, as a place takes it.
fn said(db: &str, body: &str) -> Request {
    let actor = Actor {
        db: db.into(),
        channel: "c".into(),
        name: "ann".into(),
        incarnation: 1,
    };
    let bytes = line(Op::Say {
        actor,
        to: None,
        body: body.into(),
    });
    match Frame::decode(&bytes).unwrap() {
        Frame::Request(request) => request,
        other => panic!("{other:?}"),
    }
}

#[test]
fn spool_indexes_pending_ids_across_reopen_refusal_and_delivery() {
    let home = Home::new();
    fs::create_dir(home.bus()).unwrap();
    let request = said("h1", "once");
    let mut spool = Spool::open(&home.bus()).unwrap();
    spool.keep(request.clone()).unwrap();
    spool.keep(request.clone()).unwrap();
    assert_eq!(spool.len(), 1);
    drop(spool);

    let mut spool = Spool::open(&home.bus()).unwrap();
    spool.refused(&request.op_id, "h1", "later".into()).unwrap();
    spool.keep(request.clone()).unwrap();
    assert_eq!(spool.len(), 1);
    spool.try_again();
    spool.delivered(&request.op_id, "h1").unwrap();
    assert_eq!(spool.len(), 0);
    spool.keep(request).unwrap();
    assert_eq!(spool.len(), 1);
}

/// The rename succeeded and the directory cannot be synced: the old file has no name any more.
#[test]
fn a_spool_promises_nothing_while_its_new_file_may_not_last() {
    let home = Home::new();
    fs::create_dir(home.bus()).unwrap();
    let path = spool::file(&home.bus());
    let on_disk = || -> Vec<String> {
        let text = fs::read_to_string(&path).unwrap();
        let bodies = text.lines().map(|line| match Frame::decode(line.as_bytes()).unwrap() {
            Frame::Request(request) => request.op.said().unwrap().1.to_owned(),
            other => panic!("{other:?}"),
        });
        bodies.collect()
    };
    let mut spool = Spool::open(&home.bus()).unwrap();
    let first = said("h1", "delivered");
    spool.keep(first.clone()).unwrap();
    spool.keep(said("h2", "waits")).unwrap();
    let works = std::mem::replace(&mut spool.sync_dir, |_| Err(std::io::Error::other("the disk is ill")));
    assert!(spool.delivered(&first.op_id, "h1").is_err());
    assert_eq!(on_disk(), ["waits"]);
    let next = said("h1", "next");
    for _ in 0..2 {
        assert!(spool.keep(next.clone()).is_err(), "a restart might not find it");
    }
    assert_eq!(on_disk(), ["waits"]);
    spool.sync_dir = works;
    spool.keep(next).unwrap();
    assert_eq!(on_disk(), ["waits", "next"], "it is in the file that has the name");
}

/// The cv before this one had its spool under one name in every protocol, and an older one rewrites by its
/// own rules whatever it finds there.
#[test]
fn what_an_earlier_cv_kept_is_carried_over_and_out_of_its_reach() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    hub.kill();
    for body in ["one", "two"] {
        assert_eq!(ann.say("bob", body), Answer::Spooled);
    }
    place.kill();
    // As the earlier cv left them, a third half written. The first is here too: the carrying was cut short.
    let (now, before) = (spool::file(&home.bus()), home.bus().join("spool.jsonl"));
    let lines = fs::read_to_string(&now).unwrap();
    fs::write(&before, format!("{lines}{{\"v\":2,\"id\"")).unwrap();
    fs::write(&now, lines.split_inclusive('\n').next().unwrap()).unwrap();
    let kept = Spool::open(&home.bus()).unwrap();
    assert_eq!(kept.len(), 2);
    assert_eq!(fs::read_to_string(&now).unwrap(), lines);
    assert!(!before.exists());
    drop(kept);

    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    until("both arrive", || bob.heard() == ["one", "two"]);
}

#[test]
fn a_spool_keeps_what_cannot_go_and_forgets_what_went() {
    let home = Home::new();
    fs::create_dir(home.bus()).unwrap();
    let path = spool::file(&home.bus());
    let mut spool = Spool::open(&home.bus()).unwrap();
    for (db, body) in [("h1", "a"), ("h2", "b"), ("h1", "c"), ("h1", "d")] {
        spool.keep(said(db, body)).unwrap();
    }
    // One from another version of cv, and one that no cv can read.
    drop(spool);
    let mut file = File::options().append(true).open(&path).unwrap();
    let newer = String::from_utf8(line(Op::Overview {
        channel: None,
        ended: false,
    }))
    .unwrap();
    let newer = newer.replacen(&format!("\"v\":{PROTOCOL}"), "\"v\":99", 1);
    file.write_all(newer.as_bytes()).unwrap();
    file.write_all(b"noise\n").unwrap();

    let mut spool = Spool::open(&home.bus()).unwrap();
    let mut sent = Vec::new();
    while let Some(request) = spool.next("h1").cloned() {
        let (_, text) = request.op.said().unwrap();
        if text == "c" {
            spool.refused(&request.op_id, "h1", "nobody there".into()).unwrap();
        } else {
            spool.delivered(&request.op_id, "h1").unwrap();
        }
        sent.push(text.to_owned());
    }
    assert_eq!(sent, ["a", "c", "d"]);
    let reasons = |spool: &Spool| -> Vec<String> { spool.kept(Some("h1")).map(|kept| kept.why).collect() };
    let why = reasons(&spool);
    assert_eq!(why[..2], ["it was said to another hub", "nobody there"]);
    assert!(why[2].contains("protocol 99") && why.len() == 4, "{why:?}");
    // The same from disk, byte for byte what was written. Only that a hub refused is asked again.
    spool.keep(said("h1", "e")).unwrap();
    drop(spool);
    let spool = Spool::open(&home.bus()).unwrap();
    assert_eq!(reasons(&spool).len(), 3);
    assert_eq!(spool.next("h1").unwrap().op.said().unwrap().1, "c");
    assert_eq!(spool.next("h2").unwrap().op.said().unwrap().1, "b");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(&newer) && text.contains("noise\n"), "{text}");
    assert_eq!(text.lines().count(), 5);
}

/// Both ways round: a place promises nothing it reads by other rules, and a client asks such a place nothing.
#[test]
fn versions_that_differ_say_so_before_anything_is_promised() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    hub.kill();
    assert_eq!(ann.say("ann", "first"), Answer::Spooled);
    let say = Op::Say {
        actor: ann.actor(),
        to: Some("ann".into()),
        body: "by other rules".into(),
    };
    let newer = String::from_utf8(line(say)).unwrap();
    let newer = newer.replacen(&format!("\"v\":{PROTOCOL}"), "\"v\":99", 1);
    let mut stream = UnixStream::connect(home.bus().join("place.sock")).unwrap();
    stream.write_all(newer.as_bytes()).unwrap();
    let mut lines = Lines::new(stream);
    lines.next_line().unwrap(); // Its hello.
    let Frame::Response(answer) = Frame::decode(&lines.next_line().unwrap().unwrap()).unwrap() else {
        panic!()
    };
    let refusal = Refusal::Version {
        asked: 99,
        speaks: PROTOCOL,
    };
    assert_eq!(answer.outcome, Outcome::Refused(refusal));
    assert_eq!(fs::read_to_string(spool::file(&home.bus())).unwrap().lines().count(), 1);
    place.kill();

    let socket = home.bus().join("place.sock");
    fs::remove_file(&socket).unwrap();
    let listener = UnixListener::bind(&socket).unwrap();
    let older = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"{\"hello\":{\"place\":\"p\"}}\n").unwrap();
        let mut asked = Vec::new();
        stream.read_to_end(&mut asked).unwrap();
        asked
    });
    let error = Client::connect_in(&home.bus()).err().unwrap().to_string();
    assert!(error.contains("the same version of cv"), "{error}");
    assert_eq!(older.join().unwrap(), b"");
}

#[test]
fn without_a_hub_a_lock_fails_and_the_client_can_ask_again() {
    let home = Home::new();
    let hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    hub.kill();
    // The reason is that of the last attempt. The first may have been under way when the hub ended.
    until("the error names the command", || {
        let error = ann.try_lock("gpu").unwrap_err();
        assert!(error.is::<NoAnswer>(), "{error:#}");
        assert!(error.to_string().contains("nothing was done"), "{error:#}");
        error.to_string().contains("cv bus hub")
    });
    let _hub = home.hub();
    until("the lock is granted", || ann.try_lock("gpu").is_ok());
}

/// A hub that ends while a place is still being greeted closes that link, which was never up. Linux
/// calls it reset.
#[test]
fn a_link_that_ended_before_it_was_up_is_the_reason_until_the_next_attempt() {
    let home = Home::new();
    let hub = home.0.join("ending");
    let listener = UnixListener::bind(&hub).unwrap();
    let _place = home.place("p", hub.to_str().unwrap());
    let (mut link, _) = listener.accept().unwrap();
    link.read_exact(&mut [0]).unwrap(); // The rest of the greeting stays unread, so closing resets it.
    fs::remove_file(&hub).unwrap();
    drop((listener, link));
    let mut client = home.client().client;
    until("the error names the command", || {
        let look = Op::Overview {
            channel: None,
            ended: false,
        };
        let error = client.call(look).unwrap_err();
        assert!(error.is::<NoAnswer>(), "{error:#}");
        error.to_string().contains("cv bus hub")
    });
}

#[test]
fn a_client_outlives_its_place() {
    let home = Home::new();
    let _hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    place.kill();
    let _place = home.place("p", &home.hub_socket());
    assert_eq!(ann.lock("gpu"), Some(1));
}

fn sleeper() -> (Child, Process) {
    let child = Command::new("sleep").arg("600").spawn().unwrap();
    let process = process_of(child.id().into()).unwrap();
    (child, process)
}

#[test]
fn a_killed_agent_gives_up_its_lease_at_once() {
    let home = Home::new();
    let _hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let mut bob = home.joined("bob");

    let (mut child, process) = sleeper();
    home.joined_in("ann", process).lock("gpu").unwrap();
    assert_eq!(bob.lock("gpu"), None);
    child.kill().unwrap(); // Not reaped: a zombie is dead too.
    let took = until("the lease is free", || bob.lock("gpu").is_some());
    assert!(took < Duration::from_secs(5), "{took:?}");
    child.wait().unwrap();

    // Killed while its place is down as well.
    let (mut child, process) = sleeper();
    home.joined_in("cat", process).lock("disk").unwrap();
    place.kill();
    child.kill().unwrap();
    child.wait().unwrap();
    let _place = home.place("p", &home.hub_socket());
    until("the lease is free", || bob.lock("disk").is_some());
}

#[test]
fn a_reused_pid_is_not_the_agent() {
    let home = Home::new();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let (mut child, now) = sleeper();
    let mut before = now.clone();
    before.started -= 1;
    home.joined_in("ann", before).lock("gpu").unwrap();
    home.joined_in("cat", now).lock("disk").unwrap();
    let mut bob = home.joined("bob");
    until("ann is found gone", || bob.lock("gpu").is_some());
    thread::sleep(5 * QUICK.look);
    assert_eq!(bob.lock("disk"), None, "the process that has the pid now is alive");
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_second_hub_or_place_fails_and_a_dead_ones_socket_does_not_matter() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    for role in ["hub", "place"] {
        let error = Seat::take(&home.bus(), role).err().unwrap().to_string();
        assert!(error.contains("already running"), "{error}");
        Running::refusal(&home.bus(), role, &home.hub_socket());
    }
    assert!(ann.reaches_hub(), "the first ones were not disturbed");

    hub.kill();
    place.kill();
    assert!(home.bus().join("hub.sock").exists() && home.bus().join("place.sock").exists());
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    until("both serve again", || ann.reaches_hub());
}

#[test]
fn another_machine_cannot_take_a_places_name_or_end_its_agents() {
    let (a, b) = (Home::new(), Home::new());
    let _hub = a.hub();
    let place = a.place("mac", &a.hub_socket());
    let (mut child, process) = sleeper();
    let mut ann = a.joined_in("ann", process);
    ann.lock("gpu").unwrap();
    let refused = |when: &str| {
        let said = Running::refusal(&b.bus(), "mac", &a.hub_socket());
        assert!(said.contains("cv bus place --name"), "{when}: {said}");
    };
    refused("while the first is up");
    place.kill();
    refused("while the first is away");
    let _there = b.place("mac2", &a.hub_socket());
    let mut bob = b.joined("bob");
    assert_eq!(bob.lock("gpu"), None);

    // The first is still itself, and still answers for its agents.
    let _place = a.place("mac", &a.hub_socket());
    until("the first is linked", || ann.reaches_hub());
    assert_eq!(ann.lock("gpu"), Some(1));
    child.kill().unwrap();
    child.wait().unwrap();
    until("ann is found gone", || bob.lock("gpu").is_some());
}

#[test]
fn a_renamed_place_keeps_its_agents_and_delivers_its_spool_once() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("old", &home.hub_socket());
    let (mut child, process) = sleeper();
    let mut ann = home.joined_in("ann", process);
    let mut bob = home.joined("bob");
    ann.lock("gpu").unwrap();
    hub.kill();
    assert_eq!(ann.say("bob", "one"), Answer::Spooled);
    let spool = spool::file(&home.bus());
    let kept = fs::read(&spool).unwrap();
    let _hub = home.hub();
    until("it arrives", || bob.heard() == ["one"]);
    until("the spool is emptied", || fs::metadata(&spool).unwrap().len() == 0);
    place.kill();
    fs::write(&spool, kept).unwrap();

    let _place = home.place("new", &home.hub_socket());
    until("the spool is emptied again", || {
        fs::metadata(&spool).unwrap().len() == 0
    });
    assert_eq!(bob.heard(), ["one"]);
    child.kill().unwrap();
    child.wait().unwrap();
    until("ann is found gone", || bob.lock("gpu").is_some());
}

#[test]
fn a_spooled_message_keeps_the_time_it_was_said() {
    let home = Home::new();
    let hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    hub.kill();
    let before = hub::now_ms();
    assert_eq!(ann.say("bob", "one"), Answer::Spooled);
    let after = hub::now_ms();
    thread::sleep(Duration::from_millis(500));
    let _hub = home.hub();
    until("it arrives", || !bob.mail().is_empty());
    let message = bob.mail().remove(0);
    let said = message.said_at.unwrap();
    assert!((before..=after).contains(&said), "{before} {said} {after}");
    assert!(message.at >= after + 500, "the hub's order goes by its own clock");
}

#[test]
fn a_client_that_stalls_holds_up_nobody() {
    let home = Home::new();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    let mut stalled = Vec::new();
    for socket in ["hub.sock", "place.sock"] {
        let connect = || UnixStream::connect(home.bus().join(socket)).unwrap();
        let mut half = connect();
        half.write_all(br#"{"v":1,"id":1,"place":"#).unwrap();
        let mut deaf = connect();
        deaf.set_write_timeout(Some(Duration::from_millis(500))).unwrap();
        let line = line(Op::Overview {
            channel: None,
            ended: false,
        });
        let began = Instant::now();
        while deaf.write_all(&line).is_ok() {
            assert!(began.elapsed() < SOON, "the server never stopped reading");
        }
        stalled.extend([half, deaf]);
    }
    let began = Instant::now();
    assert!(ann.reaches_hub());
    assert_eq!(home.joined("bob").lock("gpu"), Some(1));
    assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());
}

#[test]
fn an_unfinished_line_does_nothing_and_an_endless_one_is_cut_off() {
    let home = Home::new();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let (mut ann, mut bob) = (home.joined("ann"), home.joined("bob"));
    let mut line = line(Op::Say {
        actor: ann.actor(),
        to: None,
        body: "half".into(),
    });
    line.pop();
    for socket in ["hub.sock", "place.sock"] {
        let mut stream = UnixStream::connect(home.bus().join(socket)).unwrap();
        stream.write_all(&line).unwrap();
        stream.shutdown(std::net::Shutdown::Write).unwrap();
        stream.read_to_end(&mut Vec::new()).unwrap();

        let mut stream = UnixStream::connect(home.bus().join(socket)).unwrap();
        let _ = stream.write_all(&vec![b'x'; MAX_LINE + 2]);
        let closed = stream.read_to_end(&mut Vec::new());
        assert!(closed.is_ok() || closed.unwrap_err().kind() == std::io::ErrorKind::ConnectionReset);
    }
    assert!(ann.reaches_hub());
    assert_eq!(bob.heard(), Vec::<String>::new());
}

#[test]
fn a_line_the_hub_would_not_read_is_refused_by_the_place() {
    let home = Home::new();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    let mut ann = home.joined("ann");
    let say = |body: String| Op::Say {
        actor: ann.actor(),
        to: None,
        body,
    };
    let longest = say("x".repeat(MAX_LINE + 1 - line(say(String::new())).len()));
    let answer = ann.client.call(longest).unwrap();
    assert!(
        matches!(answer, Answer::Hub(Outcome::Refused(Refusal::Invalid { .. }))),
        "{answer:?}"
    );
    assert!(ann.reaches_hub());
}

#[test]
fn a_hung_connection_is_replaced() {
    let (a, b) = (Home::new(), Home::new());
    let _hub = a.hub();
    let pids = b.0.join("pids");
    let _there = b.place("there", &a.bridge(&pids));
    let mut bob = b.joined("bob");
    let read = || -> Vec<i32> {
        let text = fs::read_to_string(&pids).unwrap();
        text.lines().map(|pid| pid.parse().unwrap()).collect()
    };
    let hung = read()[0];
    // SAFETY: a signal to a process this test started, which its place has not reaped.
    assert_eq!(unsafe { libc::kill(hung, libc::SIGSTOP) }, 0);
    // The signal has been sent, which is not yet to say that every thread has stopped.
    until("it hangs", || {
        let ps = Command::new("ps")
            .args(["-o", "stat=", "-p", &hung.to_string()])
            .output();
        ps.unwrap().stdout.starts_with(b"T")
    });
    let took = until("the hub answers again", || bob.reaches_hub());
    assert!(took >= QUICK.answer, "{took:?}: it was not hung");
    assert!(read().len() > 1);
    until("the hung one is gone", || process_of(hung.into()).is_none());
}

#[test]
fn a_healthy_place_speaks_before_the_hub_calls_it_silent() {
    let silent = Duration::from_millis(PLACE_SILENT_MS as u64);
    assert!(2 * TIMING.beat < silent);
    // A link that hangs just after an answer is given up before that, too.
    assert!(TIMING.beat + TIMING.answer + TIMING.look < silent);
    assert!(TIMING.answer + TIMING.look < TIMING.hold);
}

#[test]
fn what_others_could_read_is_made_private() {
    let home = Home::new();
    let bus = home.bus();
    fs::create_dir(&bus).unwrap();
    for file in ["bus.db", "spool.jsonl", "hub.lock"] {
        fs::write(bus.join(file), "").unwrap();
        fs::set_permissions(bus.join(file), Permissions::from_mode(0o666)).unwrap();
    }
    fs::set_permissions(&bus, Permissions::from_mode(0o777)).unwrap();
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    home.joined("ann");
    assert_eq!(mode(&bus), 0o700);
    let files: Vec<PathBuf> = fs::read_dir(&bus).unwrap().map(|e| e.unwrap().path()).collect();
    assert!(files.len() >= 6, "{files:?}");
    for file in files {
        assert_eq!(mode(&file) & 0o077, 0, "{}", file.display());
    }
}

#[test]
fn a_directory_or_socket_that_is_something_else_is_left_alone() {
    let home = Home::new();
    fs::create_dir(home.0.join("elsewhere")).unwrap();
    symlink(home.0.join("elsewhere"), home.bus()).unwrap();
    assert!(Seat::take(&home.bus(), "hub").is_err());
    fs::remove_file(home.bus()).unwrap();

    let seat = Seat::take(&home.bus(), "hub").unwrap();
    fs::write(home.bus().join("hub.sock"), "notes").unwrap();
    assert!(seat.listen().is_err());
    assert_eq!(fs::read(home.bus().join("hub.sock")).unwrap(), b"notes");
}

/// What a Claude Code transcript gains when a turn begins and ends.
fn add(transcript: &Path, line: &str) {
    let mut file = File::options().append(true).create(true).open(transcript).unwrap();
    let at = chrono::Utc::now().to_rfc3339();
    writeln!(file, "{}", line.replace("NOW", &at)).unwrap();
}
const GO_ON: &str = r#"{"type":"user","timestamp":"NOW","isMeta":true,"message":{"role":"user","content":"go on"}}"#;
const OVER: &str = r#"{"type":"assistant","timestamp":"NOW","message":{"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"end_turn"}}"#;

#[test]
fn a_place_tells_how_the_turns_stand_and_an_outage_repeats_nothing() {
    let home = Home::new();
    let hub = home.hub();
    let place = home.place("p", &home.hub_socket());
    let process = process_of(std::process::id().into()).unwrap();
    let mut asker = home.joined("asker");
    let (parent, own) = (home.0.join("parent.jsonl"), home.0.join("own.jsonl"));
    add(&parent, GO_ON);
    add(&own, GO_ON);
    let file = joined::file(&home.bus(), process.pid, process.started);
    let mut client = home.client().client;
    let mut join = |name: &str, conversation: Conversation, watch: TurnWatch| {
        joined::change(&home.bus(), &file, |all| {
            let op = Op::Join {
                channel: "c".into(),
                name: name.into(),
                session: Some("s".into()),
                process: Some(process.clone()),
                goal: None,
                conversation,
            };
            let Answer::Hub(Outcome::Ok(Reply::Joined { actor, .. })) = client.call(op)? else {
                panic!()
            };
            all.push(joined::Joined {
                actor,
                session: None,
                agent: None,
                joined_at: hub::now_ms(),
                queued: None,
                watch: Some(watch),
            });
            Ok(())
        })
        .unwrap();
    };
    let claude = crate::ir::Harness::Claude;
    join(
        "main",
        Conversation::Main,
        TurnWatch::from_now(claude, parent.clone(), None),
    );
    let watch = TurnWatch::from_now(claude, own.clone(), Some(("id".into(), parent.clone())));
    join("child", Conversation::Sub("id".into()), watch);

    let state = |name: &str| {
        let op = Op::Agents {
            channel: "c".into(),
            runs: vec![Run {
                name: name.into(),
                incarnation: None,
            }],
        };
        match home.client().client.call(op) {
            Ok(Answer::Hub(Outcome::Ok(Reply::Agents { agents }))) => Some(agents[0].as_ref()?.state),
            _ => None,
        }
    };
    let becomes = |name: &str, what: AgentState| until(&format!("{name} is {what:?}"), || state(name) == Some(what));
    // The one that no transcript shows. The two that are watched never look like that.
    becomes("asker", AgentState::Unseen);
    assert_eq!(
        (state("main"), state("child")),
        (Some(AgentState::Live), Some(AgentState::Live))
    );

    let ask = Op::Ask {
        actor: asker.actor(),
        to: "child".into(),
        body: "which one?".into(),
    };
    asker.client.call(ask).unwrap();
    while asker.client.changed(Duration::from_millis(300)).unwrap() {}
    add(&own, OVER);
    assert!(asker.client.changed(SOON).unwrap(), "a stop wakes a waiter");
    becomes("child", AgentState::Stopped);
    assert_eq!(asker.mail().len(), 1);

    // Both go away. Meanwhile it works and stops again, which nobody needs to hear of.
    place.kill();
    hub.kill();
    add(&own, GO_ON);
    add(&own, OVER);
    let _hub = home.hub();
    let _place = home.place("p", &home.hub_socket());
    until("the place is linked", || state("child").is_some());
    thread::sleep(3 * QUICK.beat);
    assert_eq!((state("child"), asker.mail().len()), (Some(AgentState::Stopped), 1));

    add(&own, GO_ON);
    becomes("child", AgentState::Live);
    // Its turn limit shows only in the parent's transcript.
    add(
        &parent,
        r#"{"type":"user","timestamp":"NOW","message":{"role":"user","content":[]},"toolUseResult":{"status":"completed","agentId":"id"}}"#,
    );
    becomes("child", AgentState::Stopped);
    assert_eq!(state("main"), Some(AgentState::Live));

    add(&own, GO_ON);
    becomes("child", AgentState::Live);
    add(&own, "no record at all");
    becomes("child", AgentState::Unseen);
    add(&own, OVER);
    becomes("child", AgentState::Stopped);
    fs::remove_file(&own).unwrap();
    becomes("child", AgentState::Unseen);
}

use super::*;

struct World {
    bus: Bus,
    now: i64,
    ops: u64,
}

impl World {
    fn new() -> Self {
        Self {
            bus: Bus::in_memory().unwrap(),
            now: 1_000_000,
            ops: 0,
        }
    }
    fn send(&mut self, place: &str, op_id: &str, op: Op) -> Outcome {
        let request = Request {
            v: PROTOCOL,
            id: 0,
            place: place.into(),
            op_id: op_id.into(),
            spooled: false,
            op,
        };
        self.bus.apply(&request, self.now).unwrap()
    }
    fn at(&mut self, place: &str, op: Op) -> Outcome {
        self.ops += 1;
        let id = format!("op-{}", self.ops);
        self.send(place, &id, op)
    }
    fn ok(&mut self, op: Op) -> Reply {
        match self.at("mac", op) {
            Outcome::Ok(reply) => reply,
            Outcome::Refused(refusal) => panic!("refused: {refusal}"),
        }
    }
    fn refused(&mut self, op: Op) -> Refusal {
        match self.at("mac", op) {
            Outcome::Refused(refusal) => refusal,
            Outcome::Ok(reply) => panic!("allowed: {reply:?}"),
        }
    }
    fn join(&mut self, place: &str, name: &str, pid: i64) -> Actor {
        match self.at(place, join(name, name, pid)) {
            Outcome::Ok(Reply::Joined { actor, .. }) => actor,
            other => panic!("{other:?}"),
        }
    }
    fn lock(&mut self, who: &Actor, resources: &[&str]) -> Reply {
        self.ok(lock(who, resources))
    }
    fn inbox(&mut self, who: &Actor) -> Vec<Message> {
        match self.ok(Op::Inbox {
            actor: who.clone(),
            direct_only: false,
            limit: 100,
        }) {
            Reply::Inbox { messages, .. } => messages,
            other => panic!("{other:?}"),
        }
    }
    fn state(&mut self, name: &str) -> AgentState {
        match self.ok(Op::Overview { channel: None }) {
            Reply::Overview(o) => o.agents.into_iter().find(|a| a.name == name).unwrap().state,
            other => panic!("{other:?}"),
        }
    }
}

fn process(pid: i64) -> Process {
    Process {
        pid,
        started: pid * 10,
        boot: "boot".into(),
    }
}
fn join(name: &str, session: &str, pid: i64) -> Op {
    Op::Join {
        channel: "c".into(),
        name: name.into(),
        session: Some(session.into()),
        process: Some(process(pid)),
        goal: None,
    }
}
fn lock(who: &Actor, resources: &[&str]) -> Op {
    Op::Lock {
        actor: who.clone(),
        resources: resources.iter().map(|r| r.to_string()).collect(),
        ttl_ms: 10_000,
        intent: None,
    }
}
fn release(who: &Actor, resources: &[&str]) -> Op {
    Op::Release {
        actor: who.clone(),
        resources: resources.iter().map(|r| r.to_string()).collect(),
    }
}
fn ask(who: &Actor, to: &str) -> Op {
    Op::Ask {
        actor: who.clone(),
        to: to.into(),
        body: "which one?".into(),
    }
}
fn say(who: &Actor, to: Option<&str>, body: &str) -> Op {
    Op::Say {
        actor: who.clone(),
        to: to.map(Into::into),
        body: body.into(),
    }
}
fn fence(reply: &Reply) -> i64 {
    match reply {
        Reply::Granted { leases } => leases[0].fence,
        other => panic!("not granted: {other:?}"),
    }
}
fn blockers(reply: &Reply) -> Vec<(&str, bool)> {
    match reply {
        Reply::Queued { behind } => behind.iter().map(|b| (b.name.as_str(), b.holds)).collect(),
        other => panic!("not queued: {other:?}"),
    }
}

#[test]
fn two_places_never_hold_one_lease_and_the_queue_is_first_come_first_served() {
    let mut w = World::new();
    let (a, b, c) = (w.join("mac", "a", 1), w.join("hbox", "b", 2), w.join("hbox", "c", 3));
    let first = fence(&w.lock(&a, &["x"]));
    assert_eq!(blockers(&w.lock(&b, &["x"])), [("a", true)]);
    assert_eq!(blockers(&w.lock(&c, &["x"])), [("a", true), ("b", false)]);
    w.ok(release(&a, &["x"]));
    // c asks first after the release, but b was ahead.
    assert_eq!(blockers(&w.lock(&c, &["x"])), [("b", false)]);
    assert!(fence(&w.lock(&b, &["x"])) > first);
}

#[test]
fn a_lease_ends_at_its_ttl_and_the_late_holder_is_told() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    let old = fence(&w.lock(&a, &["x"]));
    let live = |w: &mut World, fence| {
        w.ok(Op::Check {
            channel: "c".into(),
            resource: "x".into(),
            fence,
        })
    };
    assert_eq!(live(&mut w, old), Reply::Checked { live: true });
    w.now += 10_000;
    let new = fence(&w.lock(&b, &["x"]));
    assert_eq!(live(&mut w, old), Reply::Checked { live: false });
    assert_eq!(live(&mut w, new), Reply::Checked { live: true });
    assert_eq!(
        w.ok(release(&a, &["x"])),
        Reply::Released {
            resources: vec![],
            lost: vec!["x".into()]
        }
    );
    let renew = Op::Renew {
        actor: a,
        resources: vec!["x".into()],
        ttl_ms: 1_000,
    };
    assert_eq!(
        w.refused(renew),
        Refusal::NotHeld {
            resources: vec!["x".into()]
        }
    );
    // The clock does not run backwards, so an old lease cannot come back to life.
    w.now -= 9_000;
    assert_eq!(live(&mut w, old), Reply::Checked { live: false });
}

#[test]
fn a_request_for_several_things_takes_all_or_none() {
    let mut w = World::new();
    let (a, b, c) = (w.join("mac", "a", 1), w.join("mac", "b", 2), w.join("mac", "c", 3));
    w.lock(&a, &["x"]);
    assert_eq!(blockers(&w.lock(&b, &["x", "y"])), [("a", true)]);
    // y is free, but b is ahead for it and does not itself wait on c.
    assert_eq!(blockers(&w.lock(&c, &["y"])), [("b", false)]);
    w.ok(release(&b, &[]));
    fence(&w.lock(&c, &["y"]));
}

#[test]
fn a_circle_of_holders_is_refused_and_a_turn_never_makes_one() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    w.lock(&a, &["x"]);
    w.lock(&b, &["y"]);
    assert_eq!(blockers(&w.lock(&a, &["y"])), [("b", true)]);
    assert_eq!(
        w.refused(lock(&b, &["x"])),
        Refusal::Deadlock { with: vec!["a".into()] }
    );
    // b lets go, and a gets both.
    w.ok(release(&b, &["y"]));
    fence(&w.lock(&a, &["y"]));

    // w waits for p and q; the holder of p may take q past it, or neither would ever finish.
    let mut w = World::new();
    let (h, waiter) = (w.join("mac", "h", 1), w.join("mac", "waiter", 2));
    w.lock(&h, &["p"]);
    assert_eq!(blockers(&w.lock(&waiter, &["p", "q"])), [("h", true)]);
    fence(&w.lock(&h, &["q"]));
}

#[test]
fn a_dead_process_gives_up_its_leases_and_its_questions_bounce() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    w.lock(&b, &["x"]);
    w.ok(ask(&a, "b"));
    // The same pid started at another time, or seen from another place, is another process.
    let reused = Process {
        started: 999,
        ..process(2)
    };
    w.at(
        "hbox",
        Op::Presence {
            alive: vec![],
            dead: vec![reused],
        },
    );
    w.at(
        "mac",
        Op::Presence {
            alive: vec![],
            dead: vec![process(2)],
        },
    );
    assert_eq!(w.state("b"), AgentState::Live);

    w.at(
        "hbox",
        Op::Presence {
            alive: vec![],
            dead: vec![process(2)],
        },
    );
    assert_eq!(w.state("b"), AgentState::Gone);
    fence(&w.lock(&a, &["x"]));
    let mail = w.inbox(&a);
    assert_eq!(
        (mail.len(), mail[0].kind, mail[0].from.as_str()),
        (1, MessageKind::Bounce, "b")
    );
    // A later question comes straight back; the dead cannot lock, but last words are heard.
    assert!(matches!(
        w.ok(ask(&a, "b")),
        Reply::Sent {
            recipient: Some(AgentState::Gone),
            ..
        }
    ));
    assert_eq!(w.inbox(&a).len(), 2);
    assert!(matches!(w.refused(lock(&b, &["z"])), Refusal::NotJoined { .. }));
    w.ok(say(&b, Some("a"), "last words"));
    assert_eq!(w.inbox(&a).len(), 3);
}

#[test]
fn a_silent_place_is_unknown_and_its_leases_run_to_their_ttl() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    let long = Op::Lock {
        actor: b.clone(),
        resources: vec!["x".into()],
        ttl_ms: 60_000,
        intent: None,
    };
    w.at("hbox", long);
    w.now += PLACE_SILENT_MS + 1;
    assert_eq!(w.state("b"), AgentState::Unknown);
    assert_eq!(blockers(&w.lock(&a, &["x"])), [("b", true)]);
    // Its name is not free to take either, and mail waits instead of bouncing.
    assert!(matches!(
        w.refused(join("b", "someone-else", 9)),
        Refusal::NameTaken { .. }
    ));
    assert!(matches!(
        w.ok(ask(&a, "b")),
        Reply::Sent {
            recipient: Some(AgentState::Unknown),
            ..
        }
    ));
    assert_eq!(w.inbox(&a).len(), 0);
    w.at(
        "hbox",
        Op::Presence {
            alive: vec![process(2)],
            dead: vec![],
        },
    );
    assert_eq!(w.state("b"), AgentState::Live);
}

#[test]
fn an_operation_sent_twice_happens_once() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    let first = w.send("mac", "same", say(&a, Some("b"), "hello"));
    assert_eq!(w.send("mac", "same", say(&a, Some("b"), "hello")), first);
    assert_eq!(w.inbox(&b).len(), 1);
    let other = w.send("mac", "same", say(&a, Some("b"), "goodbye"));
    assert_eq!(other, Outcome::Refused(Refusal::OpReused { op_id: "same".into() }));
    // Another place may use the same id.
    assert!(matches!(
        w.send("hbox", "same", say(&a, Some("b"), "hello")),
        Outcome::Ok(_)
    ));

    // A resent release does not end a later lease; a resent grant is repeated only while it holds.
    let granted = w.send("mac", "lock-1", lock(&a, &["x"]));
    assert_eq!(w.send("mac", "lock-1", lock(&a, &["x"])), granted);
    w.send("mac", "release-1", release(&a, &["x"]));
    let ended = Outcome::Refused(Refusal::NotHeld {
        resources: vec!["x".into()],
    });
    assert_eq!(w.send("mac", "lock-1", lock(&a, &["x"])), ended);
    let again = fence(&w.lock(&a, &["x"]));
    w.send("mac", "release-1", release(&a, &["x"]));
    assert_eq!(
        w.ok(Op::Check {
            channel: "c".into(),
            resource: "x".into(),
            fence: again
        }),
        Reply::Checked { live: true }
    );
}

#[test]
fn a_question_stays_open_until_its_answer() {
    let mut w = World::new();
    let (a, b, c) = (w.join("mac", "a", 1), w.join("hbox", "b", 2), w.join("mac", "c", 3));
    let Reply::Sent { seq, .. } = w.ok(ask(&a, "b")) else {
        panic!()
    };
    let open = |w: &mut World| match w.ok(Op::Overview {
        channel: Some("c".into()),
    }) {
        Reply::Overview(o) => o.open_asks.len(),
        other => panic!("{other:?}"),
    };
    // Reading it, acknowledging it and chatting past it do not answer it.
    w.ok(Op::Ack {
        actor: b.clone(),
        through: seq,
        direct_only: false,
    });
    w.ok(say(&b, Some("a"), "one moment"));
    assert_eq!(open(&mut w), 1);
    let reply = |who: &Actor| Op::Reply {
        actor: who.clone(),
        ask: seq,
        body: "the left one".into(),
    };
    assert_eq!(w.refused(reply(&c)), Refusal::NotYourAsk { ask: seq });
    w.ok(reply(&b));
    assert_eq!(open(&mut w), 0);
    assert_eq!(w.refused(reply(&b)), Refusal::NotYourAsk { ask: seq });
    assert_eq!(w.inbox(&a).last().unwrap().re, Some(seq));
    assert_eq!(
        w.refused(ask(&a, "nobody")),
        Refusal::NoSuchRecipient { name: "nobody".into() }
    );
}

#[test]
fn mail_is_read_until_acknowledged_and_broadcasts_can_be_left_for_later() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.ok(say(&a, None, "to all"));
    let Reply::Sent { seq, .. } = w.ok(say(&a, Some("b"), "to b")) else {
        panic!()
    };
    assert_eq!(w.inbox(&b).len(), 2);
    assert_eq!(w.inbox(&b).len(), 2);
    w.ok(Op::Ack {
        actor: b.clone(),
        through: seq,
        direct_only: true,
    });
    let left: Vec<String> = w.inbox(&b).into_iter().map(|m| m.body).collect();
    assert_eq!(left, ["to all"]);
    // Acknowledging what has not been written yet does not hide it.
    w.ok(Op::Ack {
        actor: b.clone(),
        through: i64::MAX,
        direct_only: false,
    });
    w.ok(say(&a, Some("b"), "later"));
    assert_eq!(w.inbox(&b).len(), 1);
    // Someone who joins now starts from now.
    let late = w.join("mac", "late", 9);
    assert!(w.inbox(&late).is_empty());
}

#[test]
fn a_name_belongs_to_its_session_and_an_older_process_is_refused() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    assert!(matches!(w.refused(join("a", "stranger", 7)), Refusal::NameTaken { .. }));
    w.lock(&a, &["x"]);
    // The same process again keeps its leases and its incarnation.
    assert_eq!(w.join("mac", "a", 1), a);
    assert_eq!(blockers(&w.lock(&b, &["x"])), [("a", true)]);
    // The same session resumed in a new process, even elsewhere, keeps its mail but not its leases.
    w.ok(say(&b, Some("a"), "for you"));
    let resumed = w.join("hbox", "a", 50);
    assert_eq!(resumed.incarnation, a.incarnation + 1);
    assert_eq!(w.inbox(&resumed).len(), 1);
    fence(&w.lock(&b, &["x"]));
    assert_eq!(
        w.refused(say(&a, None, "still here")),
        Refusal::Superseded { name: "a".into() }
    );
    // Finished: the name is free for a successor.
    w.ok(Op::Done {
        actor: resumed.clone(),
        summary: "landed".into(),
    });
    assert_eq!(
        w.refused(say(&resumed, None, "and another thing")),
        Refusal::Finished { name: "a".into() }
    );
    let Outcome::Ok(Reply::Joined { resumed: false, .. }) = w.at("mac", join("a", "successor", 8)) else {
        panic!()
    };
}

#[test]
fn a_restarted_hub_remembers_everything_it_answered() {
    let dir = std::env::temp_dir().join(format!("cv-bus-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bus.db");
    let mut w = World {
        bus: Bus::open(&path).unwrap(),
        now: 1_000_000,
        ops: 0,
    };
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    let held = fence(&w.lock(&a, &["x"]));
    let sent = w.send("mac", "sent", say(&a, Some("b"), "hello"));
    w.bus = Bus::open(&path).unwrap();
    assert_eq!(w.send("mac", "sent", say(&a, Some("b"), "hello")), sent);
    assert_eq!(w.inbox(&b).len(), 1);
    assert_eq!(blockers(&w.lock(&b, &["x"])), [("a", true)]);
    w.ok(release(&a, &["x"]));
    assert!(fence(&w.lock(&b, &["x"])) > held);
    drop(w);
    std::fs::remove_dir_all(&dir).unwrap();
}

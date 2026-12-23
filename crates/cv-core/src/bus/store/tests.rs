use super::*;

struct World {
    bus: Bus,
    now: i64,
    ops: u64,
    /// Where each agent joined from, which is where it speaks from.
    places: BTreeMap<(String, String), String>,
}

impl World {
    fn new() -> Self {
        Self {
            bus: Bus::in_memory().unwrap(),
            now: 1_000_000,
            ops: 0,
            places: BTreeMap::new(),
        }
    }
    fn request(&self, place: &str, op_id: &str, op: Op) -> Request {
        Request {
            v: PROTOCOL,
            id: 0,
            place: place.into(),
            home: format!("the home of {place}"),
            op_id: op_id.into(),
            spooled: false,
            said_at: None,
            op,
        }
    }
    fn send(&mut self, place: &str, op_id: &str, op: Op) -> Outcome {
        let request = self.request(place, op_id, op);
        self.bus.apply(&request, self.now).unwrap().outcome
    }
    fn at(&mut self, place: &str, op: Op) -> Outcome {
        self.ops += 1;
        let id = format!("op-{}", self.ops);
        let outcome = self.send(place, &id, op);
        if let Outcome::Ok(Reply::Joined { actor, .. }) = &outcome {
            let who = (actor.channel.clone(), actor.name.clone());
            self.places.insert(who, place.to_owned());
        }
        outcome
    }
    fn speak(&mut self, op: Op) -> Outcome {
        let who = op.actor().map(|actor| (actor.channel.clone(), actor.name.clone()));
        let place = who
            .and_then(|who| self.places.get(&who))
            .map_or("mac", String::as_str)
            .to_owned();
        self.at(&place, op)
    }
    fn ok(&mut self, op: Op) -> Reply {
        match self.speak(op) {
            Outcome::Ok(reply) => reply,
            Outcome::Refused(refusal) => panic!("refused: {refusal}"),
        }
    }
    fn refused(&mut self, op: Op) -> Refusal {
        match self.speak(op) {
            Outcome::Refused(refusal) => refusal,
            Outcome::Ok(reply) => panic!("allowed: {reply:?}"),
        }
    }
    fn join(&mut self, place: &str, name: &str, pid: i64) -> Actor {
        self.join_in("c", place, name, pid)
    }
    fn join_in(&mut self, channel: &str, place: &str, name: &str, pid: i64) -> Actor {
        match self.at(place, join_in(channel, name, pid)) {
            Outcome::Ok(Reply::Joined { actor, .. }) => actor,
            other => panic!("{other:?}"),
        }
    }
    fn lock(&mut self, who: &Actor, resources: &[&str]) -> Reply {
        self.ok(lock(who, resources))
    }
    fn lock_at(&mut self, place: &str, who: &Actor, resources: &[&str]) -> Reply {
        match self.at(place, lock(who, resources)) {
            Outcome::Ok(reply) => reply,
            Outcome::Refused(refusal) => panic!("refused: {refusal}"),
        }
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
        match self.ok(Op::Overview {
            channel: None,
            ended: false,
        }) {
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
        conversation: Conversation::Main,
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
        Reply::Granted { leases, .. } => leases[0].fence,
        other => panic!("not granted: {other:?}"),
    }
}
fn turn_of(outcome: &Outcome) -> i64 {
    match outcome {
        Outcome::Ok(Reply::Granted { turn, .. } | Reply::Queued { turn, .. }) => *turn,
        other => panic!("{other:?}"),
    }
}
fn collect(who: &Actor, turn: i64) -> Op {
    Op::Collect {
        actor: who.clone(),
        turn,
    }
}
/// The same name in the same channel, at a hub with another database.
#[test]
fn an_agent_of_another_database_is_somebody_else() {
    let (mut here, mut there) = (World::new(), World::new());
    let (mine, theirs) = (here.join("mac", "a", 1), there.join("mac", "a", 1));
    assert_ne!(mine, theirs);
    there.lock(&theirs, &["x"]);
    let done = Op::Done {
        actor: mine.clone(),
        summary: "landed".into(),
    };
    assert_eq!(there.refused(done.clone()), Refusal::OtherHub { name: "a".into() });
    let mut late = there.request("mac", "late", done);
    late.spooled = true;
    let Outcome::Ok(Reply::Bounced { seq: None, .. }) = there.bus.apply(&late, there.now).unwrap().outcome else {
        panic!("a stranger's words are nobody's mail here")
    };
    assert!(there.inbox(&theirs).is_empty());
    assert_eq!(
        blockers(&{
            let b = there.join("mac", "b", 2);
            there.lock(&b, &["x"])
        }),
        [("a", true)]
    );
    // A look at the one says nothing of the other.
    let turns = Some(Turns {
        working: vec![],
        stopped: vec![mine],
    });
    there.at("mac", Op::Presence { dead: vec![], turns });
    assert_eq!(there.state("a"), AgentState::Unseen);
}

#[test]
fn only_the_home_an_agent_joined_from_speaks_for_it() {
    let mut w = World::new();
    let a = w.join("mac", "a", 1);
    w.lock(&a, &["x"]);
    let not_yours = Outcome::Refused(Refusal::NotYours { name: "a".into() });
    for op in [
        say(&a, None, "hello"),
        release(&a, &[]),
        Op::Done {
            actor: a.clone(),
            summary: "landed".into(),
        },
        Op::Inbox {
            actor: a.clone(),
            direct_only: false,
            limit: 1,
        },
    ] {
        assert_eq!(w.at("hbox", op), not_yours);
    }
    w.ok(say(&a, None, "hello"));
}

fn who(channel: &str, name: &str) -> Who {
    Who {
        channel: channel.into(),
        name: name.into(),
    }
}
fn join_in(channel: &str, name: &str, pid: i64) -> Op {
    let mut op = join(name, name, pid);
    if let Op::Join { channel: of, .. } = &mut op {
        *of = channel.into();
    }
    op
}
fn blockers(reply: &Reply) -> Vec<(&str, bool)> {
    match reply {
        Reply::Queued { behind, .. } => behind.iter().map(|b| (b.who.name.as_str(), b.holds)).collect(),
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

/// Two projects on one machine want one GPU, and each has an agent of the same name.
#[test]
fn a_thing_has_one_holder_across_every_channel() {
    let mut w = World::new();
    let ann = w.join_in("cv", "mac", "ann", 1);
    let (other, bob) = (w.join_in("lean", "hbox", "ann", 2), w.join_in("lean", "hbox", "bob", 3));
    w.at("mac", lock(&ann, &["gpu:hbox"]));
    let queued = w.lock_at("hbox", &other, &["gpu:hbox"]);
    let Reply::Queued { behind, .. } = &queued else {
        panic!("{queued:?}")
    };
    assert_eq!((&behind[0].who, behind[0].holds), (&who("cv", "ann"), true));
    assert_eq!(
        blockers(&w.lock_at("hbox", &bob, &["gpu:hbox"])),
        [("ann", true), ("ann", false)]
    );
    // Whoever looks at one channel sees what its agents wait for, and who has it.
    let Reply::Overview(o) = w.ok(Op::Overview {
        channel: Some("lean".into()),
        ended: false,
    }) else {
        panic!()
    };
    assert_eq!(o.leases[0].holder, who("cv", "ann"));
    assert_eq!(o.leases[0].waiting, [who("lean", "ann"), who("lean", "bob")]);

    // The fence counts for the thing, whichever channel takes it.
    w.at("mac", release(&ann, &[]));
    assert_eq!(fence(&w.lock_at("hbox", &other, &["gpu:hbox"])), 2);
    // A circle through two channels is a circle.
    w.at("mac", lock(&ann, &["disk:hbox"]));
    w.at("hbox", lock(&other, &["disk:hbox"]));
    assert_eq!(
        w.at("mac", lock(&ann, &["gpu:hbox"])),
        Outcome::Refused(Refusal::Deadlock {
            with: vec![who("lean", "ann")]
        })
    );
}

/// One file keeps one name through a rename of its place and for another home on that machine. On
/// another machine the same path is another file.
#[test]
fn a_file_is_named_by_its_machine_and_a_concept_by_its_channel() {
    let mut w = World::new();
    let mut from = |home: &str, place: &str, op: Op| {
        w.ops += 1;
        let mut request = w.request(place, &format!("n-{}", w.ops), op);
        request.home = home.into();
        w.bus.apply(&request, w.now).unwrap().outcome
    };
    let joined = |outcome| match outcome {
        Outcome::Ok(Reply::Joined { actor, .. }) => actor,
        other => panic!("{other:?}"),
    };
    let (main, scratch, far) = ("m1:/a", "m1:/b", "m2:/a");
    let ann = joined(from(main, "old", join_in("cv", "ann", 1)));
    let bob = joined(from(scratch, "scratch", join_in("lean", "bob", 2)));
    let cat = joined(from(far, "far", join_in("cv", "cat", 3)));
    let first = |outcome: Outcome| match outcome {
        Outcome::Ok(Reply::Granted { leases, .. }) => leases[0].resource.clone(),
        Outcome::Ok(Reply::Queued { behind, .. }) => format!("behind {}", behind[0].resource),
        other => panic!("{other:?}"),
    };
    assert_eq!(first(from(main, "old", lock(&ann, &["file:/x"]))), "file:old:/x");
    assert_eq!(first(from(far, "far", lock(&cat, &["file:/x"]))), "file:far:/x");
    // The place has another name now, which is what everyone reads. The file is the same one.
    let again = joined(from(main, "new", join_in("cv", "ann", 1)));
    assert_eq!(again, ann);
    for name in ["file:/x", "file:new:/x", "file:scratch:/x"] {
        assert_eq!(
            first(from(scratch, "scratch", lock(&bob, &[name]))),
            "behind file:new:/x"
        );
        from(scratch, "scratch", release(&bob, &[]));
    }
    let refused = from(scratch, "scratch", lock(&bob, &["file:old:/x"]));
    assert!(
        matches!(refused, Outcome::Refused(Refusal::Invalid { .. })),
        "{refused:?}"
    );

    for path in ["/./x", "/a/../x", "//x", "/x/", "/x/.", ":/x"] {
        for name in [format!("file:{path}"), format!("file:far:{path}")] {
            let refused = from(scratch, "scratch", lock(&bob, &[&name]));
            assert!(
                matches!(refused, Outcome::Refused(Refusal::Invalid { .. })),
                "{name}: {refused:?}"
            );
        }
    }
    let present = from(
        scratch,
        "scratch",
        Op::Presence {
            dead: vec![],
            turns: None,
        },
    );
    assert!(
        matches!(&present, Outcome::Ok(Reply::Present { places, .. }) if *places == ["new", "scratch"]),
        "{present:?}"
    );

    assert_eq!(first(from(main, "new", lock(&ann, &["concept:p"]))), "concept:cv:p");
    assert_eq!(
        first(from(scratch, "scratch", lock(&bob, &["concept:p"]))),
        "concept:lean:p"
    );
    assert_eq!(
        first(from(far, "far", lock(&cat, &["concept:cv:p"]))),
        "behind concept:cv:p",
        "the name that was printed is the same thing"
    );
    let check = Op::Check {
        channel: None,
        resource: "concept:p".into(),
        fence: 1,
    };
    assert!(matches!(
        from(main, "new", check),
        Outcome::Refused(Refusal::Invalid { .. })
    ));
}

/// A wait left running in the background goes on asking for the turn it knew.
#[test]
fn a_turn_that_was_given_up_is_over_for_everyone_who_waits_for_it() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.lock(&b, &["x"]);
    let turn = turn_of(&w.at("mac", lock(&a, &["x"])));
    assert_eq!(
        turn_of(&w.at("mac", lock(&a, &["x"]))),
        turn,
        "the same wish is the same turn"
    );
    let Reply::Released { gave_up, lost, .. } = w.ok(release(&a, &["x"])) else {
        panic!()
    };
    assert_eq!((gave_up, lost), (vec!["x".to_owned()], vec![]));
    w.ok(release(&b, &["x"]));
    assert_eq!(w.refused(collect(&a, turn)), Refusal::TurnOver { turn });
    fence(&w.lock(&b, &["x"]));

    // Two waits for two things: the later turn stands, and the earlier one does not come back.
    let c = w.join("mac", "c", 3);
    w.lock(&c, &["y"]);
    let (first, second) = (
        turn_of(&w.at("mac", lock(&a, &["x"]))),
        turn_of(&w.at("mac", lock(&a, &["y"]))),
    );
    assert_eq!(w.refused(collect(&a, first)), Refusal::TurnOver { turn: first });
    assert_eq!(blockers(&w.ok(collect(&a, second))), [("c", true)]);
    // What it brought is there for each of its waiters, until some of it is given back.
    w.ok(release(&c, &[]));
    let granted = w.ok(collect(&a, second));
    assert_eq!(w.ok(collect(&a, second)), granted);
    w.ok(release(&a, &[]));
    let resources = vec!["y".to_owned()];
    assert_eq!(w.refused(collect(&a, second)), Refusal::NotHeld { resources });
}

/// Two waits of one agent for one turn. The second must not take a part of it for the whole.
#[test]
fn a_turn_is_collected_whole_or_the_collector_is_told_what_has_ended() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    let not_held = |names: &[&str]| Refusal::NotHeld {
        resources: names.iter().map(|n| n.to_string()).collect(),
    };
    w.lock(&b, &["x"]);
    let turn = turn_of(&w.send("mac", "once", lock(&a, &["x", "y"])));
    w.ok(release(&b, &[]));
    let granted = w.ok(collect(&a, turn));
    assert_eq!(w.ok(collect(&a, turn)), granted);
    w.ok(release(&a, &["y"]));
    fence(&w.lock(&b, &["y"]));
    assert_eq!(w.refused(collect(&a, turn)), not_held(&["y"]));
    let again = w.send("mac", "once", lock(&a, &["x", "y"]));
    assert_eq!(
        again,
        Outcome::Refused(not_held(&["y"])),
        "a lock sent again asks the same"
    );
    // Held again it is another grant: somebody may have written in between.
    w.ok(release(&b, &[]));
    w.lock(&a, &["y"]);
    assert_eq!(w.refused(collect(&a, turn)), not_held(&["y"]));

    // x is held for an hour, and y runs out.
    let mut w = World::new();
    let a = w.join("mac", "a", 1);
    let long = Op::Lock {
        actor: a.clone(),
        resources: vec!["x".into()],
        ttl_ms: MAX_TTL_MS,
        intent: None,
    };
    let first = turn_of(&w.at("mac", long));
    let turn = turn_of(&w.at("mac", lock(&a, &["x", "y"])));
    w.now += 10_000;
    assert_eq!(w.refused(collect(&a, turn)), not_held(&["y"]));
    // The turn that brought x alone brought all it promised, whatever took it up since.
    assert_eq!(turn_of(&w.at("mac", collect(&a, first))), first);
    // Nobody else's turn can be asked for, not even by a successor.
    let next = w.join("mac", "a", 9);
    assert_eq!(w.refused(collect(&next, first)), Refusal::TurnOver { turn: first });
}

/// The answer to a lock was lost, its turn was given up, and then the lock is sent again.
#[test]
fn a_lock_sent_again_does_not_begin_another_turn() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.lock(&b, &["x"]);
    let turn = turn_of(&w.send("mac", "once", lock(&a, &["x"])));
    assert_eq!(turn_of(&w.send("mac", "once", lock(&a, &["x"]))), turn);
    w.ok(release(&a, &[]));
    w.ok(release(&b, &[]));
    assert_eq!(
        w.send("mac", "once", lock(&a, &["x"])),
        Outcome::Refused(Refusal::TurnOver { turn })
    );
}

#[test]
fn a_release_tells_a_lease_that_ended_from_a_turn_and_from_nothing() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.lock(&a, &["x"]);
    w.now += 5_000;
    w.lock(&b, &["y"]);
    w.lock(&a, &["x", "y"]);
    w.now += 5_000;
    let released = |resources: &[&str], gave_up: &[&str], lost: &[&str], unheld: &[&str]| {
        let own = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        Reply::Released {
            resources: own(resources),
            gave_up: own(gave_up),
            lost: own(lost),
            unheld: own(unheld),
        }
    };
    // It waits for x again, and still the x it held has ended.
    assert_eq!(w.ok(release(&a, &["x"])), released(&[], &["x", "y"], &["x"], &[]));
    // It has heard of that now. And z it never had.
    assert_eq!(w.ok(release(&a, &["x", "z"])), released(&[], &[], &[], &["x", "z"]));
    w.lock(&a, &["z"]);
    w.now += 10_000;
    assert_eq!(w.ok(release(&a, &[])), released(&[], &[], &["z"], &[]));
}

#[test]
fn a_lease_ends_at_its_ttl_and_the_late_holder_is_told() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    let old = fence(&w.lock(&a, &["x"]));
    let live = |w: &mut World, fence| {
        w.ok(Op::Check {
            channel: None,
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
            gave_up: vec![],
            lost: vec!["x".into()],
            unheld: vec![]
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
        Refusal::Deadlock {
            with: vec![who("c", "a")]
        }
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
            dead: vec![reused],
            turns: None,
        },
    );
    w.at(
        "mac",
        Op::Presence {
            dead: vec![process(2)],
            turns: None,
        },
    );
    assert_eq!(w.state("b"), AgentState::Live);

    w.at(
        "hbox",
        Op::Presence {
            dead: vec![process(2)],
            turns: None,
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
            dead: vec![],
            turns: None,
        },
    );
    // How its turn stood before is not known to be so still.
    assert_eq!(w.state("b"), AgentState::Unseen);
}

#[test]
fn an_operation_sent_twice_happens_once() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    let first = w.send("mac", "same", say(&a, Some("b"), "hello"));
    assert_eq!(w.send("mac", "same", say(&a, Some("b"), "hello")), first);
    assert_eq!(w.inbox(&b).len(), 1);

    // A resent release does not end a later lease; a resent grant is repeated only while it holds.
    let granted = w.send("mac", "lock-1", lock(&a, &["x"]));
    assert_eq!(w.send("mac", "lock-1", lock(&a, &["x"])), granted);
    w.send("mac", "release-1", release(&a, &["x"]));
    let over = Outcome::Refused(Refusal::NotHeld {
        resources: vec!["x".into()],
    });
    assert_eq!(w.send("mac", "lock-1", lock(&a, &["x"])), over);
    let again = fence(&w.lock(&a, &["x"]));
    w.send("mac", "release-1", release(&a, &["x"]));
    assert_eq!(
        w.ok(Op::Check {
            channel: None,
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
        ended: false,
    }) {
        Reply::Overview(o) => o.open_asks.len(),
        other => panic!("{other:?}"),
    };
    // Reading it, acknowledging it and chatting past it do not answer it.
    w.ok(Op::Ack {
        actor: b.clone(),
        through: seq,
        direct_only: false,
        heard: None,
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
        heard: None,
    });
    let left: Vec<String> = w.inbox(&b).into_iter().map(|m| m.body).collect();
    assert_eq!(left, ["to all"]);
    // Acknowledging what has not been written yet does not hide it.
    w.ok(Op::Ack {
        actor: b.clone(),
        through: i64::MAX,
        direct_only: false,
        heard: None,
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
        places: BTreeMap::new(),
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

#[test]
fn only_an_agent_that_holds_something_goes_ahead_of_an_earlier_one() {
    let mut w = World::new();
    let first = w.join("mac", "first", 1);
    let mut holder = w.join("mac", "holder-0", 2);
    w.lock(&holder, &["p"]);
    let mut free = "q";
    w.lock(&first, &["p", "q"]);
    // Each round a newcomer that holds nothing asks for the half of it that is free, and for something
    // the holder is about to ask for. It must not get that half: with a newcomer each round `first`
    // would never be served, though everyone lets go of everything.
    for round in 0..4 {
        let extra = format!("extra-{round}");
        let other = w.join("mac", &format!("other-{round}"), 100 + round);
        let newcomer = w.join("mac", &format!("holder-{}", round + 1), 200 + round);
        w.lock(&other, &[&extra]);
        assert_eq!(blockers(&w.lock(&newcomer, &[free, &extra])).len(), 2);
        w.lock(&holder, &[&extra]);
        w.ok(release(&other, &[]));
        if let Reply::Granted { .. } = w.lock(&newcomer, &[free, &extra]) {
            w.ok(release(&newcomer, &[&extra]));
        }
        // The holder goes ahead of both, since `first` waits for it.
        fence(&w.lock(&holder, &[&extra]));
        w.ok(release(&holder, &[]));
        if let Reply::Granted { .. } = w.lock(&first, &["p", "q"]) {
            return;
        }
        holder = newcomer;
        free = if free == "q" { "p" } else { "q" };
    }
    panic!("never served");
}

#[test]
fn a_clock_set_far_ahead_and_back_leaves_no_lease_that_never_ends() {
    const YEAR: i64 = 365 * 86_400_000;
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("hbox", "b", 2));
    let sent = w.send("mac", "sent", say(&a, Some("b"), "hello"));
    w.now += YEAR;
    // The answer was lost and the operation is sent again: the jump has not made it a new one.
    assert_eq!(w.send("mac", "sent", say(&a, Some("b"), "hello")), sent);
    let ahead = fence(&w.lock(&a, &["x"]));
    w.now += 4_000;
    w.ok(Op::Overview {
        channel: None,
        ended: false,
    });
    w.now -= YEAR;
    // It has the 6 s it had left, no more and no less.
    assert_eq!(blockers(&w.lock(&b, &["x"])), [("a", true)]);
    w.now += 5_999;
    assert_eq!(blockers(&w.lock(&b, &["x"])), [("a", true)]);
    w.now += 1;
    assert!(fence(&w.lock(&b, &["x"])) > ahead);
    // Silence is noticed again too.
    w.now += PLACE_SILENT_MS + 1;
    assert_eq!(w.state("b"), AgentState::Unknown);
    assert_eq!(w.send("mac", "sent", say(&a, Some("b"), "hello")), sent);
    assert_eq!(w.inbox(&b).len(), 1);
}

#[test]
fn a_message_to_oneself_is_delivered() {
    let mut w = World::new();
    let a = w.join("mac", "a", 1);
    w.ok(say(&a, Some("a"), "after the compaction, look at x"));
    w.ok(say(&a, None, "to everyone else"));
    let bodies: Vec<String> = w.inbox(&a).into_iter().map(|m| m.body).collect();
    assert_eq!(bodies, ["after the compaction, look at x"]);
}

fn run(name: &str, incarnation: Option<i64>) -> Run {
    Run {
        name: name.into(),
        incarnation,
    }
}

/// Three agents under one name: one finished, one was replaced where it stood, and one is at work.
#[test]
fn how_a_run_ended_is_on_record_after_the_name_has_passed_on() {
    let mut w = World::new();
    let done = |actor: &Actor, summary: &str| Op::Done {
        actor: actor.clone(),
        summary: summary.into(),
    };
    let first = w.join("mac", "a", 1);
    w.ok(done(&first, "the first is in"));
    let second = w.join("mac", "a", 2);
    let third = w.join("mac", "a", 3); // Its session went on in another process.
    let rows = |w: &mut World| match w.ok(Op::Agents {
        channel: "c".into(),
        runs: vec![run("a", Some(1)), run("a", Some(2)), run("a", None), run("a", Some(4))],
    }) {
        Reply::Agents { agents } => agents
            .into_iter()
            .map(|a| a.map(|a| (a.incarnation, a.superseded, a.state, a.status)))
            .collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let landed = Some((1, true, AgentState::Done, Some("the first is in".to_owned())));
    let working = Some((3, false, AgentState::Live, None));
    assert_eq!(
        rows(&mut w),
        [
            landed.clone(),
            Some((2, true, AgentState::Gone, None)),
            working.clone(),
            None
        ]
    );
    // The second's last word was on its way, and is its own and not its successor's.
    w.ok(done(&second, "the second too"));
    let late = Some((2, true, AgentState::Done, Some("the second too".to_owned())));
    assert_eq!(rows(&mut w), [landed, late, working, None]);
    assert!(matches!(
        w.refused(done(&second, "once more")),
        Refusal::Superseded { .. }
    ));
    assert!(matches!(
        w.refused(done(&first, "once more")),
        Refusal::Superseded { .. }
    ));
    assert_eq!(
        w.state("a"),
        AgentState::Done,
        "the overview lists all three, the first one first"
    );
    w.ok(say(&third, None, "still here"));
}

#[test]
fn a_successor_does_not_speak_for_its_predecessor() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.ok(Op::Done {
        actor: a,
        summary: "landed".into(),
    });
    let unnamed = |session: Option<&str>, pid| Op::Join {
        channel: "c".into(),
        name: "a".into(),
        session: session.map(Into::into),
        process: Some(process(pid)),
        goal: None,
        conversation: Conversation::Main,
    };
    let Reply::Joined { actor, resumed, .. } = w.ok(unnamed(None, 8)) else {
        panic!()
    };
    assert!(!resumed);
    w.ok(say(&actor, Some("b"), "hello"));
    assert_eq!(w.inbox(&b)[0].session, None);
    let Reply::Overview(o) = w.ok(Op::Overview {
        channel: None,
        ended: false,
    }) else {
        panic!()
    };
    assert_eq!((&o.agents[1].session, &o.agents[1].status), (&None, &None));
    // Nor can the predecessor's session take the name back from under it.
    assert!(matches!(w.refused(unnamed(Some("a"), 9)), Refusal::NameTaken { .. }));
}

#[test]
fn a_full_inbox_is_read_in_pages_that_fit_a_line() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    // Six bytes of JSON for each of these.
    let worst = "\u{1}".repeat(MAX_BODY_BYTES);
    for _ in 0..5 {
        w.ok(say(&a, Some("b"), &worst));
    }
    let mut read = 0;
    loop {
        let reply = w.ok(Op::Inbox {
            actor: b.clone(),
            direct_only: false,
            limit: 500,
        });
        assert!(serde_json::to_string(&reply).unwrap().len() < 1 << 20);
        let Reply::Inbox { messages, more } = reply else {
            panic!()
        };
        read += messages.len();
        w.ok(Op::Ack {
            actor: b.clone(),
            through: messages.last().unwrap().seq,
            direct_only: false,
            heard: None,
        });
        if !more {
            break;
        }
    }
    assert_eq!(read, 5);
}

#[test]
fn a_refused_request_leaves_the_turn_it_would_have_replaced() {
    let mut w = World::new();
    let (a, b, c) = (w.join("mac", "a", 1), w.join("mac", "b", 2), w.join("mac", "c", 3));
    w.lock(&a, &["x"]);
    w.lock(&b, &["y"]);
    w.lock(&c, &["z"]);
    assert_eq!(blockers(&w.lock(&a, &["y"])), [("b", true)]);
    assert_eq!(blockers(&w.lock(&b, &["z"])), [("c", true)]);
    assert_eq!(
        w.refused(lock(&b, &["x"])),
        Refusal::Deadlock {
            with: vec![who("c", "a")]
        }
    );
    let d = w.join("mac", "d", 4);
    assert_eq!(blockers(&w.lock(&d, &["z"])), [("c", true), ("b", false)]);
}

#[test]
fn an_overview_of_long_texts_is_cut_to_fit_a_line() {
    let mut w = World::new();
    let text = "é".repeat(MAX_BODY_BYTES / 2);
    let shown = |w: &mut World, agents: std::ops::Range<i64>| {
        for pid in agents {
            let actor = w.join("mac", &format!("a{pid}"), pid);
            w.ok(Op::Status {
                actor,
                text: text.clone(),
            });
        }
        let Reply::Overview(o) = w.ok(Op::Overview {
            channel: None,
            ended: false,
        }) else {
            panic!()
        };
        assert!(serde_json::to_string(&o).unwrap().len() < 1 << 20);
        o.agents[0].status.clone().unwrap()
    };
    assert_eq!(shown(&mut w, 1..3).len(), MAX_BODY_BYTES);
    assert_eq!(shown(&mut w, 3..20), format!("{}…", "é".repeat(500)));
}

fn as_long_as_a_line(outcome: &Outcome) -> bool {
    serde_json::to_vec(outcome).unwrap().len() < MAX_LINE - 100
}

#[test]
fn a_request_whose_answer_would_not_fit_is_refused_whole() {
    let mut w = World::new();
    let a = w.join("mac", "a", 1);
    let lock = |resources: Vec<String>| Op::Lock {
        actor: a.clone(),
        resources,
        ttl_ms: 10_000,
        intent: Some("w".repeat(4096)),
    };
    let names = |of: std::ops::Range<usize>| -> Vec<String> { of.map(|n| format!("r:{n}")).collect() };
    assert!(matches!(w.refused(lock(names(0..300))), Refusal::Invalid { .. }));
    let held = |w: &mut World| match w.ok(Op::Overview {
        channel: None,
        ended: false,
    }) {
        Reply::Overview(o) => o.leases.len(),
        other => panic!("{other:?}"),
    };
    assert_eq!(held(&mut w), 0);
    let granted = w.speak(lock(names(0..256)));
    assert!(matches!(granted, Outcome::Ok(Reply::Granted { .. })) && as_long_as_a_line(&granted));
    // The limit is on what it holds, however it was asked for.
    assert!(matches!(w.refused(lock(names(256..257))), Refusal::Invalid { .. }));
    assert_eq!(held(&mut w), 256);

    // Where nothing else bounds the answer: more processes than a line can list, and the one that ended
    // with them is not half reported.
    let boot = "b".repeat(1_000);
    let long = |pid| Process {
        pid,
        started: 1,
        boot: boot.clone(),
    };
    for pid in 1..=1_100 {
        let mut op = join(&format!("p{pid}"), "s", pid);
        if let Op::Join { process, .. } = &mut op {
            *process = Some(long(pid));
        }
        assert!(matches!(w.at("hbox", op), Outcome::Ok(_)));
    }
    let dead = Op::Presence {
        dead: vec![long(1)],
        turns: None,
    };
    assert!(matches!(w.at("hbox", dead), Outcome::Refused(Refusal::Invalid { .. })));
    assert_eq!(w.state("p1"), AgentState::Live);
}

/// The longest names there can be, each byte of which takes two on the wire, and everything about them.
#[test]
fn every_answer_about_the_most_an_agent_can_hold_fits_a_line() {
    let mut w = World::new();
    let place = "\"".repeat(128);
    let mut joined = Vec::new();
    for n in 0..16 {
        let mut request = w.request(
            &place,
            &format!("j{n}"),
            join(&format!("{n}{}", "\"".repeat(120)), "s", n),
        );
        request.home = "m:/a".into();
        match w.bus.apply(&request, w.now).unwrap().outcome {
            Outcome::Ok(Reply::Joined { actor, .. }) => joined.push(actor),
            other => panic!("{other:?}"),
        }
    }
    let ask = |w: &mut World, op: Op| {
        w.ops += 1;
        let mut request = w.request(&place, &format!("o{}", w.ops), op);
        request.home = "m:/a".into();
        let outcome = w.bus.apply(&request, w.now).unwrap().outcome;
        assert!(as_long_as_a_line(&outcome));
        match outcome {
            Outcome::Ok(reply) => reply,
            other => panic!("{other:?}"),
        }
    };
    let things = |round: usize| -> Vec<String> {
        let long = "\"".repeat(230);
        (0..256).map(|n| format!("file:/{round}/{n}/{long}")).collect()
    };
    let lock = |actor: &Actor, resources| Op::Lock {
        actor: actor.clone(),
        resources,
        ttl_ms: 1_000,
        intent: Some("\u{1}".to_string().repeat(MAX_BODY_BYTES)),
    };
    for round in 0..3 {
        assert!(matches!(
            ask(&mut w, lock(&joined[0], things(round))),
            Reply::Granted { .. }
        ));
        w.now += 1_000; // All of it lapses, and nobody hears of it yet.
    }
    ask(&mut w, lock(&joined[0], things(3)));
    for actor in &joined[1..] {
        let Reply::Queued { behind, more, .. } = ask(&mut w, lock(actor, things(3))) else {
            panic!()
        };
        assert_eq!(
            behind.len() + more,
            256 * (1 + joined.iter().position(|a| a == actor).unwrap() - 1)
        );
    }
    ask(
        &mut w,
        Op::Renew {
            actor: joined[0].clone(),
            resources: vec![],
            ttl_ms: 1_000,
        },
    );
    let Reply::Overview(o) = ask(
        &mut w,
        Op::Overview {
            channel: None,
            ended: true,
        },
    ) else {
        panic!()
    };
    assert!(o.left_out > 0);
    // What lapsed is told in parts, none of it lost.
    let mut lost = 0;
    for _ in 0..3 {
        let Reply::Released { lost: some, .. } = ask(&mut w, release(&joined[0], &[])) else {
            panic!()
        };
        lost += some.len();
    }
    assert_eq!(lost, 3 * 256);
}

#[test]
fn agents_with_long_words_are_read_in_parts() {
    let mut w = World::new();
    let runs: Vec<Run> = (0..17).map(|n| run(&format!("a{n}"), None)).collect();
    for (n, run) in runs.iter().enumerate() {
        let actor = w.join("mac", &run.name, n as i64);
        let text = "\u{1}".repeat(MAX_BODY_BYTES);
        w.ok(Op::Status { actor, text });
    }
    let mut read = Vec::new();
    while read.len() < runs.len() {
        let outcome = w.at(
            "mac",
            Op::Agents {
                channel: "c".into(),
                runs: runs[read.len()..].to_vec(),
            },
        );
        assert!(as_long_as_a_line(&outcome));
        let Outcome::Ok(Reply::Agents { agents }) = outcome else {
            panic!()
        };
        assert!(!agents.is_empty());
        read.extend(agents.into_iter().map(|a| a.unwrap().name));
    }
    assert_eq!(read[16], "a16");
}

/// A main conversation and its sub-agents, all in process 1 on `mac`, and what the place says of them.
fn conversation(w: &mut World, name: &str, conversation: Conversation) -> Actor {
    let op = Op::Join {
        channel: "c".into(),
        name: name.into(),
        session: Some("s".into()),
        process: Some(process(1)),
        goal: None,
        conversation,
    };
    match w.at("mac", op) {
        Outcome::Ok(Reply::Joined { actor, .. }) => actor,
        other => panic!("{other:?}"),
    }
}
fn sub(w: &mut World, name: &str) -> Actor {
    conversation(w, name, Conversation::Sub(format!("id-of-{name}")))
}
fn turns(w: &mut World, working: &[&Actor], stopped: &[&Actor]) -> bool {
    let list = |of: &[&Actor]| of.iter().map(|a| (*a).clone()).collect();
    let turns = Some(Turns {
        working: list(working),
        stopped: list(stopped),
    });
    match w.at("mac", Op::Presence { dead: vec![], turns }) {
        Outcome::Ok(Reply::Present { changed, .. }) => changed,
        other => panic!("{other:?}"),
    }
}
fn notices(w: &mut World, who: &Actor) -> Vec<String> {
    let mail = w.inbox(who).into_iter();
    mail.filter(|m| m.kind == MessageKind::Notice).map(|m| m.body).collect()
}

#[test]
fn a_stop_is_told_once_to_the_asker_and_once_to_whoever_can_resume_it() {
    let mut w = World::new();
    let asker = w.join("hbox", "asker", 9);
    let main = conversation(&mut w, "main", Conversation::Main);
    let child = sub(&mut w, "child");
    w.ok(ask(&asker, "child"));
    w.lock(&child, &["x"]);
    assert!(turns(&mut w, &[&main], &[&child]));
    assert_eq!(w.state("child"), AgentState::Stopped);
    for (who, says) in [(&asker, "main can resume it"), (&main, "SendMessage to id-of-child")] {
        let told = notices(&mut w, who);
        assert!(told.len() == 1 && told[0].contains(says), "{told:?}");
    }
    // Nothing it held or was asked is lost, and its own calls do not make it work.
    assert_eq!(blockers(&w.lock(&asker, &["x"])), [("child", true)]);
    assert_eq!(w.inbox(&child).len(), 1);
    assert_eq!(w.state("child"), AgentState::Stopped);
    // The same again, and more mail, tell nobody twice.
    assert!(!turns(&mut w, &[&main], &[&child]));
    assert!(matches!(
        w.ok(say(&asker, Some("child"), "well?")),
        Reply::Sent {
            recipient: Some(AgentState::Stopped),
            waker: Some(Waker {
                state: AgentState::Live,
                ..
            }),
            ..
        }
    ));
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (1, 1));

    // It works, and stops again: the asker knows already, but it must be woken again.
    turns(&mut w, &[&main, &child], &[]);
    turns(&mut w, &[&main], &[&child]);
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (1, 2));
    // Its parent's own words are no news to the parent.
    turns(&mut w, &[&main, &child], &[]);
    w.ok(Op::Ack {
        actor: child.clone(),
        through: i64::MAX,
        direct_only: false,
        heard: None,
    });
    w.ok(Op::Reply {
        actor: child.clone(),
        ask: 1,
        body: "the left one".into(),
    });
    turns(&mut w, &[&main], &[&child]);
    assert_eq!(notices(&mut w, &main).len(), 2, "nothing waits for it");
    let sent = w.ok(say(&main, Some("child"), "go on"));
    w.ok(arrived(&main, &sent));
    w.now += ON_ITS_WAY_MS;
    assert_eq!(notices(&mut w, &main).len(), 2);
    // Until it has worked, and stopped again without reading them.
    turns(&mut w, &[&main, &child], &[]);
    turns(&mut w, &[&main], &[&child]);
    assert_eq!(notices(&mut w, &main).len(), 3);
}

/// What `cv bus` says once it has printed an answer that somebody has stopped.
fn arrived(who: &Actor, sent: &Reply) -> Op {
    let Reply::Sent {
        seq,
        recipient: Some(AgentState::Stopped),
        ..
    } = sent
    else {
        panic!("{sent:?}")
    };
    Op::Ack {
        actor: who.clone(),
        through: 0,
        direct_only: true,
        heard: Some(*seq),
    }
}

/// The link broke before the answer arrived, or whoever asked was killed before it could print it.
#[test]
fn an_answer_that_was_lost_has_told_nobody() {
    for resent in [true, false] {
        let mut w = World::new();
        let main = conversation(&mut w, "main", Conversation::Main);
        let (child, other) = (sub(&mut w, "child"), sub(&mut w, "other"));
        turns(&mut w, &[&main], &[&child, &other]);
        w.send("mac", "asked", ask(&main, "child"));
        w.send("mac", "said", say(&main, Some("other"), "go on"));
        assert_eq!(notices(&mut w, &main).len(), 0, "the answers may be on their way");
        if resent {
            for (id, op) in [
                ("asked", ask(&main, "child")),
                ("said", say(&main, Some("other"), "go on")),
            ] {
                let mut late = w.request("mac", id, op);
                late.spooled = true;
                w.bus.apply(&late, w.now).unwrap();
            }
        }
        w.now += ON_ITS_WAY_MS;
        if resent {
            // It is answered from memory, and the hub looks at what it owes all the same.
            let asked = w.request("mac", "asked", ask(&main, "child"));
            assert!(w.bus.apply(&asked, w.now).unwrap().told);
        }
        assert!(!turns(&mut w, &[&main], &[&child, &other]));
        let told = notices(&mut w, &main);
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0].contains("SendMessage to id-of-child") && told[1].contains("SendMessage to id-of-other"));
        w.now += ON_ITS_WAY_MS;
        assert_eq!(notices(&mut w, &main).len(), 2);
    }
}

/// The first was told how to resume its children, and finished without doing so.
#[test]
fn a_successor_does_not_know_what_its_predecessor_was_told() {
    let mut w = World::new();
    let main = conversation(&mut w, "main", Conversation::Main);
    let (child, other) = (sub(&mut w, "child"), sub(&mut w, "other"));
    let mut asker = w.join("mac", "asker", 9);
    turns(&mut w, &[&main, &asker], &[&child, &other]);
    let sent = w.ok(say(&main, Some("child"), "go on"));
    w.ok(arrived(&main, &sent));
    let sent = w.ok(ask(&asker, "other"));
    w.ok(arrived(&asker, &sent));
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (0, 1));
    w.ok(Op::Ack {
        actor: main.clone(),
        through: i64::MAX,
        direct_only: false,
        heard: None,
    });
    w.ok(Op::Done {
        actor: main.clone(),
        summary: "landed".into(),
    });
    let next = conversation(&mut w, "main", Conversation::Main);
    assert_eq!(next.incarnation, 2);
    let told = notices(&mut w, &next);
    assert!(
        told.len() == 2 && told[0].contains("id-of-child") && told[1].contains("id-of-other"),
        "{told:?}"
    );
    // The asker goes on in another process: its question is still open, and it was not there either.
    asker = w.join("mac", "asker", 10);
    assert_eq!(notices(&mut w, &asker).len(), 1);
}

/// It stopped before the silence and was asked during it, so no change of state shows the stop.
#[test]
fn a_question_asked_during_a_silence_is_told_of_when_the_place_is_back() {
    let mut w = World::new();
    let main = conversation(&mut w, "main", Conversation::Main);
    let child = sub(&mut w, "child");
    turns(&mut w, &[&main], &[&child]);
    w.now += PLACE_SILENT_MS + 1;
    let asker = w.join("hbox", "asker", 9);
    w.at("hbox", ask(&asker, "child"));
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (0, 0));
    for _ in 0..2 {
        turns(&mut w, &[&main], &[&child]);
        assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (1, 1));
    }
    // Out of sight it is resumed, reads that, and stops again. What comes then is news to its parent.
    w.now += PLACE_SILENT_MS + 1;
    w.ok(Op::Reply {
        actor: child.clone(),
        ask: 1,
        body: "the left one".into(),
    });
    w.ok(Op::Ack {
        actor: child.clone(),
        through: i64::MAX,
        direct_only: false,
        heard: None,
    });
    w.at("hbox", ask(&asker, "child"));
    turns(&mut w, &[&main], &[&child]);
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (2, 2));
}

/// The answer to a question says that its recipient has stopped, once it has arrived. One that was
/// spooled has no reader.
#[test]
fn a_question_to_a_stopped_agent_is_told_of_in_its_answer_or_by_a_notice() {
    let mut w = World::new();
    let (main, asker) = (
        conversation(&mut w, "main", Conversation::Main),
        w.join("mac", "asker", 9),
    );
    let child = sub(&mut w, "child");
    turns(&mut w, &[&main, &asker], &[&child]);
    let sent = w.ok(ask(&asker, "child"));
    w.ok(arrived(&asker, &sent));
    w.now += ON_ITS_WAY_MS;
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (0, 1));
    let mut late = w.request("mac", "late", ask(&asker, "child"));
    late.spooled = true;
    let applied = w.bus.apply(&late, w.now).unwrap();
    assert!(applied.told, "whoever waits must look again");
    assert_eq!((notices(&mut w, &asker).len(), notices(&mut w, &main).len()), (1, 1));
}

/// A parent that joins after its child has stopped was not there to be told.
#[test]
fn whoever_can_resume_an_agent_is_told_on_arrival() {
    let mut w = World::new();
    let (child, asker) = (sub(&mut w, "child"), w.join("mac", "asker", 9));
    turns(&mut w, &[&asker], &[&child]);
    w.ok(ask(&asker, "child"));
    let main = conversation(&mut w, "main", Conversation::Main);
    assert_eq!(notices(&mut w, &main).len(), 1);
}

#[test]
fn what_a_place_cannot_read_does_not_look_live() {
    let mut w = World::new();
    let (main, child) = (conversation(&mut w, "main", Conversation::Main), sub(&mut w, "child"));
    w.at(
        "mac",
        Op::Presence {
            dead: vec![],
            turns: None,
        },
    );
    assert_eq!(
        w.state("child"),
        AgentState::Live,
        "a place that has not looked says nothing"
    );
    turns(&mut w, &[&main], &[]);
    assert_eq!(w.state("child"), AgentState::Unseen);
    // An old look at an earlier incarnation is no look at this one.
    let old = Actor {
        incarnation: child.incarnation - 1,
        ..child.clone()
    };
    turns(&mut w, &[&main, &old], &[]);
    assert_eq!(w.state("child"), AgentState::Unseen);
    // Dead is dead, however its turn stood.
    turns(&mut w, &[&main], &[&child]);
    w.at(
        "mac",
        Op::Presence {
            dead: vec![process(1)],
            turns: None,
        },
    );
    assert_eq!(w.state("child"), AgentState::Gone);
}

#[test]
fn a_sub_agent_cannot_resume_as_its_sibling_or_its_parent() {
    let mut w = World::new();
    let main = conversation(&mut w, "main", Conversation::Main);
    sub(&mut w, "child");
    for (name, conversation) in [
        ("child", Conversation::Sub("id-of-other".into())),
        ("main", Conversation::Sub("id-of-child".into())),
        ("child", Conversation::Main),
        ("child", Conversation::Unknown),
    ] {
        // From the same process, and from a new one that resumed the session.
        for pid in [1, 2] {
            let op = Op::Join {
                channel: "c".into(),
                name: name.into(),
                session: Some("s".into()),
                process: Some(process(pid)),
                goal: None,
                conversation: conversation.clone(),
            };
            assert!(matches!(w.refused(op), Refusal::NameTaken { .. }), "{name}");
        }
    }
    assert_eq!(conversation(&mut w, "main", Conversation::Main), main);
}

/// It goes on under another session id, or joined before anything told which conversation it was.
#[test]
fn a_conversation_keeps_its_run_when_its_session_changes_or_becomes_known() {
    let mut w = World::new();
    let main = conversation(&mut w, "main", Conversation::Unknown);
    let child = sub(&mut w, "child");
    w.lock(&main, &["x"]);
    turns(&mut w, &[&main], &[&child]);
    w.ok(ask(&main, "child"));
    let go_on = |session: &str, conversation| Op::Join {
        channel: "c".into(),
        name: "main".into(),
        session: Some(session.into()),
        process: Some(process(1)),
        goal: None,
        conversation,
    };
    for session in ["s", "s, pruned"] {
        let Reply::Joined { actor, resumed, .. } = w.ok(go_on(session, Conversation::Main)) else {
            panic!()
        };
        assert_eq!((actor, resumed), (main.clone(), true));
    }
    assert_eq!(blockers(&w.lock(&child, &["x"])), [("main", true)]);
    // It is known now as the one that can resume its child.
    w.now += ON_ITS_WAY_MS;
    assert!(notices(&mut w, &main)[0].contains("SendMessage to id-of-child"));
    assert!(matches!(
        w.refused(go_on("s, pruned", Conversation::Unknown)),
        Refusal::NameTaken { .. }
    ));
}

#[test]
fn a_main_conversation_that_stops_has_nobody_to_wake_it() {
    let mut w = World::new();
    let (main, other) = (
        conversation(&mut w, "main", Conversation::Main),
        w.join("mac", "other", 2),
    );
    w.ok(ask(&other, "main"));
    turns(&mut w, &[&other], &[&main]);
    assert!(notices(&mut w, &other)[0].contains("nobody on the bus can resume it"));
    assert_eq!(notices(&mut w, &main).len(), 0);
    assert!(matches!(
        w.ok(say(&other, Some("main"), "hello")),
        Reply::Sent { waker: None, .. }
    ));
}

#[test]
fn who_ended_over_a_day_ago_is_counted_and_not_listed() {
    let mut w = World::new();
    let (a, b) = (w.join("mac", "a", 1), w.join("mac", "b", 2));
    w.ok(Op::Done {
        actor: a,
        summary: "landed".into(),
    });
    let seen = |w: &mut World, ended| match w.ok(Op::Overview { channel: None, ended }) {
        Reply::Overview(o) => (o.agents.len(), o.hidden),
        other => panic!("{other:?}"),
    };
    w.now += ENDED_SHOWN_MS - 1;
    assert_eq!(seen(&mut w, false), (2, 0));
    w.now += 1;
    assert_eq!(seen(&mut w, false), (1, 1));
    assert_eq!(seen(&mut w, true), (2, 0));
    // Someone who waits for it still learns that it ended.
    let op = Op::Agents {
        channel: "c".into(),
        runs: vec![run("a", None), run("nobody", None)],
    };
    let Reply::Agents { agents } = w.ok(op) else { panic!() };
    assert_eq!(agents[0].as_ref().unwrap().state, AgentState::Done);
    assert_eq!(agents[1], None);
    // An agent that is still here is listed however long it has been silent.
    assert_eq!(w.state(&b.name), AgentState::Unseen);
}

#[test]
fn an_overview_of_thousands_leaves_out_the_first_that_ended() {
    let mut w = World::new();
    for pid in 1..=4_000 {
        let actor = w.join("mac", &format!("agent-with-a-name-of-usual-length-{pid}"), pid);
        w.now += 1;
        if pid % 10 != 0 {
            w.ok(Op::Done {
                actor,
                summary: "landed ".repeat(20),
            });
        }
    }
    let Reply::Overview(o) = w.ok(Op::Overview {
        channel: None,
        ended: true,
    }) else {
        panic!()
    };
    assert!(serde_json::to_string(&o).unwrap().len() < 1 << 20);
    assert_eq!(o.agents.iter().filter(|a| a.ended_at.is_none()).count(), 400);
    assert!(o.hidden > 0 && o.agents.len() as i64 + o.hidden == 4_000);
}

#[test]
fn an_answer_that_will_never_come_wakes_a_stopped_asker_through_its_own_parent() {
    let mut w = World::new();
    // The process went on to another session: its first main conversation is still the parent.
    let main = conversation(&mut w, "z-main", Conversation::Main);
    let later = w.join("mac", "a-later", 1);
    let child = sub(&mut w, "child");
    let other = w.join("mac", "other", 2);
    w.ok(ask(&child, "other"));
    turns(&mut w, &[&main, &later, &other], &[&child]);
    assert_eq!(notices(&mut w, &main).len(), 0);
    w.at(
        "mac",
        Op::Presence {
            dead: vec![process(2)],
            turns: None,
        },
    );
    assert_eq!((notices(&mut w, &main).len(), notices(&mut w, &later).len()), (1, 0));

    // Last words that arrive after the end do not move it.
    let ended_at = |w: &mut World| match w.ok(Op::Overview {
        channel: None,
        ended: true,
    }) {
        Reply::Overview(o) => o.agents.into_iter().find(|a| a.name == "other").unwrap().ended_at,
        other => panic!("{other:?}"),
    };
    let ended = ended_at(&mut w);
    w.now += 5_000;
    w.ok(Op::Done {
        actor: other,
        summary: "landed".into(),
    });
    assert_eq!(ended_at(&mut w), ended);
}

/// Every request settles the whole hub, so what a stopped agent costs must not grow with its mail or with
/// its siblings. The bound is far above what it takes, and far below what reading all of that would.
#[test]
fn many_stopped_agents_with_long_histories_do_not_slow_a_request() {
    let mut w = World::new();
    let (main, other) = (
        conversation(&mut w, "main", Conversation::Main),
        w.join("hbox", "other", 9),
    );
    let children: Vec<Actor> = (0..200).map(|n| sub(&mut w, &format!("child-{n}"))).collect();
    let tx = w.bus.conn.unchecked_transaction().unwrap();
    for n in 0..200_000 {
        tx.prepare_cached(
            "INSERT INTO messages (at, channel, kind, sender, recipient, body) VALUES (1, 'c', 'say', 'other', ?1, 'x')",
        )
        .unwrap()
        .execute([&children[n % children.len()].name])
        .unwrap();
    }
    tx.execute("UPDATE agents SET direct_cursor = (SELECT max(seq) FROM messages)", [])
        .unwrap();
    tx.commit().unwrap();
    turns(&mut w, &[&main, &other], &children.iter().collect::<Vec<_>>());
    let quickest = |w: &mut World| {
        let status = Op::Status {
            actor: other.clone(),
            text: "at work".into(),
        };
        let took = (0..10).map(|_| {
            let began = std::time::Instant::now();
            w.ok(status.clone());
            began.elapsed()
        });
        took.min().unwrap()
    };
    let limit = std::time::Duration::from_millis(20);
    let idle = quickest(&mut w);
    for child in &children {
        w.ok(say(&other, Some(&child.name), "go on"));
    }
    let waited_for = quickest(&mut w);
    assert!(idle < limit && waited_for < limit, "{idle:?} {waited_for:?}");
}

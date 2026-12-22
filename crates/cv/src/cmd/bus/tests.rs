use super::*;

/// The real hub in memory, on a clock the test moves.
struct Hub {
    bus: Bus,
    place: String,
    now: i64,
    ops: u64,
    /// Run at each pause of a wait: what other agents do meanwhile.
    meanwhile: Vec<Op>,
    reachable: bool,
}

impl Hub {
    fn new() -> Self {
        Self {
            bus: Bus::in_memory().unwrap(),
            place: "mac".into(),
            now: 1_800_000_000_000,
            ops: 0,
            meanwhile: Vec::new(),
            reachable: true,
        }
    }
    fn ask(&mut self, op: Op) -> Reply {
        ask_hub(self, op).unwrap().unwrap()
    }
    fn join(&mut self, name: &str, pid: i64) -> Actor {
        let op = Op::Join {
            channel: "cv".into(),
            name: name.into(),
            session: Some("claude:one-session".into()),
            process: Some(process(pid)),
            goal: Some(format!("the goal of {name}")),
            conversation: Conversation::Main,
        };
        match self.ask(op) {
            Reply::Joined { actor, .. } => actor,
            other => panic!("{other:?}"),
        }
    }
    fn wait(&mut self, actor: &Actor, queued: Option<&Queued>) -> Result<Woken> {
        let deadline = Instant::now() + Duration::from_millis(50);
        wait_for(self, actor, queued, false, deadline)
    }
    fn wait_for_end(&mut self, actor: &Actor, agents: &[&str]) -> Ended {
        let runs = agents.iter().map(|agent| run_named(agent).unwrap()).collect();
        wait_for_end(self, actor, runs, Instant::now() + Duration::from_millis(50)).unwrap()
    }
}

impl Link for Hub {
    fn call(&mut self, op: Op) -> Result<Answer> {
        if !self.reachable {
            return Err(NoAnswer {
                reason: "no link".into(),
            }
            .into());
        }
        self.ops += 1;
        let mut request: Request = serde_json::from_value(json!({
            "v": PROTOCOL, "id": self.ops, "place": self.place, "home": self.place, "op_id": self.ops.to_string(),
            "op": Op::Overview { channel: None, ended: false },
        }))?;
        request.op = op;
        Ok(Answer::Hub(self.bus.apply(&request, self.now)?.outcome))
    }
    fn changed(&mut self, _within: Duration) -> Result<bool> {
        if self.meanwhile.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
            return Ok(false);
        }
        let op = self.meanwhile.remove(0);
        ask_hub(self, op)?;
        Ok(true)
    }
}

fn process(pid: i64) -> Process {
    Process {
        pid,
        started: 1,
        boot: "b".into(),
    }
}
fn say(actor: &Actor, to: Option<&str>, body: &str) -> Op {
    Op::Say {
        actor: actor.clone(),
        to: to.map(Into::into),
        body: body.into(),
    }
}
fn lock(actor: &Actor, names: &[&str]) -> Op {
    Op::Lock {
        actor: actor.clone(),
        resources: names.iter().map(|n| n.to_string()).collect(),
        ttl_ms: 180_000,
        intent: Some("why".into()),
    }
}
/// The turn that `actor` gets for things somebody else has.
fn queued(hub: &mut Hub, actor: &Actor, names: &[&str]) -> Queued {
    match hub.ask(lock(actor, names)) {
        Reply::Queued { turn, .. } => Queued {
            turn,
            resources: names.iter().map(|n| n.to_string()).collect(),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_wait_returns_with_what_happened() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));

    let nothing = hub.wait(&a, None).unwrap();
    assert!(!nothing.happened());
    let text = timeout_text(&nothing, "cv", Duration::from_secs(5), " --as a");
    assert!(text.contains("Time ran out"), "{text}");

    hub.meanwhile = vec![say(&b, Some("a"), "first line\nsecond line")];
    let mail = hub.wait(&a, None).unwrap();
    assert!(
        mail.text("cv", "")
            .contains("b to you: \n    first line\n    second line\n"),
        "{}",
        mail.text("cv", "")
    );

    // Not acknowledged, so a wait whose process died printing gives it again.
    assert_eq!(hub.wait(&a, None).unwrap().mail.messages, mail.mail.messages);
    let through = mail.mail.messages[0].seq;
    hub.ask(Op::Ack {
        actor: a.clone(),
        through,
        direct_only: false,
        heard: None,
    });
    assert!(!hub.wait(&a, None).unwrap().happened());
}

/// `cv bus wait builder && publish`: what ends it, and what must not.
#[test]
fn a_wait_for_an_agent_ends_with_its_work_and_with_nothing_else() {
    let mut hub = Hub::new();
    let (a, b, c) = (hub.join("a", 1), hub.join("b", 2), hub.join("c", 3));
    let done = |actor: &Actor, summary: &str| Op::Done {
        actor: actor.clone(),
        summary: summary.into(),
    };
    hub.meanwhile = vec![say(&c, Some("a"), "unrelated"), say(&b, Some("a"), "halfway")];
    let still = hub.wait_for_end(&a, &["b", "d"]);
    assert_eq!(still.code, NOT_YET);
    let text = still.text(Duration::from_secs(5), "");
    assert!(
        text.starts_with("b@1 has not finished.\nd has not joined yet.\nTime ran out after"),
        "{text}"
    );

    // It finishes, and before anyone looks a successor has its name. The wait began with the first.
    hub.meanwhile = vec![say(&c, None, "a pause"), done(&b, "it is in")];
    let first = hub.wait_for_end(&a, &["b"]);
    assert_eq!(first.code, 0);
    assert!(first.text(WHILE, "").contains("b@1 finished at ") && first.text(WHILE, "").contains(": it is in\n"));
    let second = hub.join("b", 4);
    let runs = vec![Run {
        name: "b".into(),
        incarnation: Some(1),
    }];
    let looked = wait_for_end(&mut hub, &a, runs, Instant::now()).unwrap();
    assert_eq!((looked.code, looked.runs[0].1.as_ref().unwrap().superseded), (0, true));
    assert_eq!(hub.wait_for_end(&a, &["b"]).code, NOT_YET);
    let shown = render_overview(&overview(&mut hub, None, false).unwrap(), false, false);
    assert!(shown.contains("finished: b@1\n"), "{shown}");
    let all = render_overview(&overview(&mut hub, None, true).unwrap(), true, false);
    assert!(all.contains("b@1  mac  finished  it is in"), "{all}");

    // All of them, not one; and an end without a word is no success.
    hub.meanwhile = vec![done(&second, "again")];
    assert_eq!(hub.wait_for_end(&a, &["b", "c"]).code, NOT_YET);
    // Now b is over, and the wait begins after that. Whoever means that run says so.
    let over = hub.wait_for_end(&a, &["b", "c"]);
    assert_eq!((over.code, &over.json()["over_before"]), (NO, &json!(["b@2"])));
    let text = over.text(WHILE, " --as a");
    for line in [
        "Not waited for: b@2 was over before",
        "mean that run.\n  If you do: cv bus wait b@2 c@1 --as a\n",
        "cv bus wait b@3 c@1 --as a\n",
    ] {
        assert!(text.contains(line), "{line:?} is missing:\n{text}");
    }
    assert_eq!(hub.wait_for_end(&a, &["b@2"]).code, 0);
    // One that joins and finishes between two looks was not over before.
    let quick = hub.join("quick", 7);
    hub.ask(done(&quick, "in a moment"));
    hub.meanwhile = vec![
        Op::Join {
            channel: "cv".into(),
            name: "late".into(),
            session: None,
            process: Some(process(8)),
            goal: None,
            conversation: Conversation::Main,
        },
        say(&c, None, "a pause"),
    ];
    let late = hub.wait_for_end(&a, &["quick@1", "late"]);
    assert_eq!((late.code, late.over_before.len()), (NOT_YET, 0));
    hub.meanwhile = vec![Op::Presence {
        dead: vec![process(3)],
        turns: None,
    }];
    let gone = hub.wait_for_end(&a, &["b@2", "c"]);
    assert_eq!(gone.code, NO);
    assert!(gone.text(WHILE, "").contains("c@1 is gone: it ended without `done`."));
    // A run that has not begun is waited for.
    assert_eq!(hub.wait_for_end(&a, &["b@3"]).code, NOT_YET);
    assert!(run_named("b@x").is_err());
}
const WHILE: Duration = Duration::from_secs(5);

/// What each of them came to is more than one answer holds.
#[test]
fn a_wait_for_many_reads_all_of_their_long_results() {
    let mut hub = Hub::new();
    let a = hub.join("a", 1);
    let names: Vec<String> = (0..17).map(|n| format!("b{n}")).collect();
    for (n, name) in names.iter().enumerate() {
        let actor = hub.join(name, 10 + n as i64);
        let summary = format!("{n} {}", "x".repeat(MAX_BODY_BYTES - 10));
        hub.ask(Op::Done { actor, summary });
    }
    let names: Vec<String> = names.iter().map(|name| format!("{name}@1")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let ended = hub.wait_for_end(&a, &names);
    assert_eq!((ended.code, ended.runs.len()), (0, 17));
    let last = ended.runs[16].1.as_ref().unwrap().status.as_ref().unwrap();
    assert!(last.starts_with("16 x") && last.len() > MAX_BODY_BYTES - 10);
}

/// Otherwise each would wait for the other until the time runs out.
#[test]
fn a_question_from_the_agent_waited_for_is_brought_at_once() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    hub.meanwhile = vec![Op::Ask {
        actor: b,
        to: "a".into(),
        body: "which one?".into(),
    }];
    let asked = hub.wait_for_end(&a, &["b"]);
    assert_eq!(asked.code, NOT_YET);
    assert!(!asked.text(WHILE, "").contains("Time ran out"));
    assert_eq!(asked.json()["messages"][0]["body"], "which one?");
}

#[test]
fn a_wait_keeps_the_turn_and_brings_the_lock() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    hub.ask(lock(&b, &["build:x"]));
    let x = queued(&mut hub, &a, &["build:x"]);

    let still = hub.wait(&a, Some(&x)).unwrap();
    assert!(!still.happened());
    let text = timeout_text(&still, "cv", Duration::from_secs(5), "");
    assert!(text.contains("Queued, not locked. b holds build:x (why)."), "{text}");

    hub.meanwhile = vec![Op::Release {
        actor: b,
        resources: Vec::new(),
    }];
    let woken = hub.wait(&a, Some(&x)).unwrap();
    assert_eq!(woken.granted[0].resource, "build:x");
    assert!(
        woken.text("cv", " --as a").contains("cv bus release build:x --as a"),
        "{}",
        woken.text("cv", " --as a")
    );
}

/// A wait left running in the background, and its agent gives the turn up from another call.
#[test]
fn a_wait_ends_with_the_turn_it_waits_for() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    hub.ask(lock(&b, &["build:x"]));
    let x = queued(&mut hub, &a, &["build:x"]);
    let release = |actor: &Actor| Op::Release {
        actor: actor.clone(),
        resources: Vec::new(),
    };
    hub.meanwhile = vec![release(&a)];
    let woken = hub.wait(&a, Some(&x)).unwrap();
    assert!(woken.only_not_locked() && woken.granted.is_empty());
    assert!(woken.text("cv", "").contains("Not locked: build:x. That turn is over"));
    // The thing is free now, and the old wait still gets nothing.
    hub.ask(release(&b));
    let again = hub.wait(&a, Some(&x)).unwrap();
    assert!(again.only_not_locked());
    assert!(overview(&mut hub, None, false).unwrap().leases.is_empty());
}

/// Two waits for one turn, and before the second looks a part of what the first took has gone.
#[test]
fn a_wait_does_not_bring_a_part_of_a_turn_for_the_whole() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    let release = |actor: &Actor, names: &[&str]| Op::Release {
        actor: actor.clone(),
        resources: names.iter().map(|n| n.to_string()).collect(),
    };
    hub.ask(lock(&b, &["build:x"]));
    let both = queued(&mut hub, &a, &["build:x", "build:y"]);
    hub.ask(release(&b, &[]));
    assert_eq!(hub.wait(&a, Some(&both)).unwrap().granted.len(), 2);
    hub.ask(release(&a, &["build:y"]));
    hub.ask(lock(&b, &["build:y"]));
    let late = hub.wait(&a, Some(&both)).unwrap();
    assert!(late.only_not_locked() && late.granted.is_empty());
    let text = late.text("cv", "");
    assert!(
        text.starts_with("Not locked: build:x, build:y. ") && text.contains("no longer yours: build:y."),
        "{text}"
    );
    assert_eq!(late.json()["ended"], json!(["build:y"]));
}

#[test]
fn a_deadlock_is_refused_by_name_and_channel() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    hub.ask(lock(&a, &["build:x"]));
    hub.ask(lock(&b, &["build:y"]));
    queued(&mut hub, &a, &["build:x", "build:y"]);
    let refused = ask_hub(&mut hub, lock(&b, &["build:x"])).unwrap_err();
    let text = refused.downcast_ref::<Refused>().unwrap().to_string();
    assert!(text.contains("a in cv waits for something you hold"), "{text}");
}

/// What an agent and a person see when another project has the thing.
#[test]
fn a_holder_in_another_channel_is_shown_with_its_channel() {
    let mut hub = Hub::new();
    let theirs = match hub.ask(Op::Join {
        channel: "lean".into(),
        name: "a".into(),
        session: None,
        process: Some(process(1)),
        goal: None,
        conversation: Conversation::Main,
    }) {
        Reply::Joined { actor, .. } => actor,
        other => panic!("{other:?}"),
    };
    let ours = hub.join("a", 2);
    hub.ask(lock(&theirs, &["gpu:hbox"]));
    let Reply::Queued { behind, .. } = hub.ask(lock(&ours, &["gpu:hbox"])) else {
        panic!()
    };
    let text = queued_text(&behind, 0, "cv");
    assert!(text.contains("a in channel lean holds gpu:hbox (why)."), "{text}");
    assert!(text.contains("cv bus join"), "{text}");
    let shown = render_overview(&overview(&mut hub, Some("cv".into()), false).unwrap(), false, false);
    assert!(
        shown.contains("gpu:hbox by a in channel lean (why), 3m left; waiting: a\n"),
        "{shown}"
    );
}

#[test]
fn a_release_says_what_had_ended_and_what_never_was() {
    let own = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
    let text = released_text(&own(&["a:1"]), &own(&["b:1", "b:2"]), &own(&["c:1"]), &own(&["d:1"]));
    for line in [
        "Released a:1.\n",
        "Gave up the turn for b:1, b:2.\n",
        "Your lock on c:1 had already ended.",
        "You neither held d:1",
    ] {
        assert!(text.contains(line), "{line:?} is missing:\n{text}");
    }
    assert_eq!(released_text(&[], &[], &[], &[]), "You held nothing.\n");
}

#[test]
fn a_hub_out_of_reach_is_said_when_the_time_runs_out() {
    let mut hub = Hub::new();
    let a = hub.join("a", 1);
    hub.reachable = false;
    let woken = hub.wait(&a, None).unwrap();
    let text = timeout_text(&woken, "cv", Duration::from_secs(5), "");
    assert!(text.contains("something may have, unseen: no link"), "{text}");
    let ended = hub.wait_for_end(&a, &["b"]);
    assert_eq!(ended.code, NOT_YET);
    let text = ended.text(WHILE, "");
    assert!(text.contains("is not known: no link"), "{text}");
}

/// What does not fit one harness's output is left unread, not cut.
#[test]
fn long_mail_is_given_in_parts() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    let long = "x".repeat(MAIL_BYTES + 1);
    for body in [long.as_str(), "short", long.as_str()] {
        hub.ask(say(&b, None, body));
    }
    let first = unread(&mut hub, &a, false).unwrap();
    assert_eq!((first.messages.len(), first.more), (1, true));
    hub.ask(Op::Ack {
        actor: a.clone(),
        through: first.messages[0].seq,
        direct_only: false,
        heard: None,
    });
    let second = unread(&mut hub, &a, false).unwrap();
    assert_eq!(
        (second.messages[0].body.as_str(), second.messages.len(), second.more),
        ("short", 1, true)
    );
}

#[test]
fn the_overview_shows_silence() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 1));
    let gone = hub.join("lost", 9);
    hub.ask(Op::Status {
        actor: a.clone(),
        text: "reading store.rs".into(),
    });
    hub.ask(lock(&a, &["build:x"]));
    hub.ask(lock(&b, &["build:x"]));
    hub.ask(Op::Ask {
        actor: a.clone(),
        to: "b".into(),
        body: "is it\ndone?".into(),
    });
    hub.ask(say(&gone, None, "hello"));
    hub.ask(Op::Presence {
        dead: vec![process(9)],
        turns: None,
    });
    let fresh = render_overview(&overview(&mut hub, None, false).unwrap(), false, false);
    for line in [
        "mac  heard from 0s ago",
        "a  mac  working   reading store.rs (0s ago)",
        "b  mac  working   has set no status; came to: the goal of b [1 unread]",
        "gone, their processes ended without a word: lost",
        "build:x by a (why), 3m left; waiting: b",
        "a asked b, 0s ago: is it done?",
    ] {
        assert!(fresh.contains(line), "{line:?} is missing:\n{fresh}");
    }

    // Twenty minutes on, seen from another machine: nothing was heard from this one.
    hub.now += 20 * 60_000;
    hub.place = "hbox".into();
    let late = render_overview(&overview(&mut hub, None, false).unwrap(), false, false);
    for line in [
        "mac  SILENT for 20m",
        "a  mac  UNKNOWN   reading store.rs (SILENT since, 20m ago)",
        "OPEN FOR 20m",
        "Held\n    nothing",
    ] {
        assert!(late.contains(line), "{line:?} is missing:\n{late}");
    }
}

#[test]
fn a_resource_has_one_name() {
    let world = crate::test_world("bus-names");
    let _ = &world;
    let here = std::env::current_dir().unwrap().canonicalize().unwrap();
    let main = format!("file:{}", here.join("src/main.rs").display());
    let qualify = |name: &str| super::qualify(name, &|place| place == "mac");
    let on_mac = format!("file:mac:{}/src/../src/./main.rs", here.display());
    let root = here.ancestors().find(|d| d.join(".git").exists()).unwrap();
    for name in [
        "file:src/main.rs",
        "file:./src/../src/main.rs",
        "file:crates/cv/src/main.rs",
        &main,
        &on_mac,
    ] {
        assert_eq!(qualify(name).unwrap(), main, "{name}");
    }
    let new = qualify("file:crates/cv/src/not-yet.rs").unwrap();
    assert_eq!(new, format!("file:{}", root.join("crates/cv/src/not-yet.rs").display()));
    assert_eq!(qualify("build:hbox").unwrap(), "build:hbox");
    assert_eq!(qualify("file:hbox:/x/y").unwrap(), "file:hbox:/x/y");
    assert!(qualify("src/main.rs")
        .unwrap_err()
        .to_string()
        .contains("file:src/main.rs"));
    assert!(qualify("file:nowhere/x.rs")
        .unwrap_err()
        .to_string()
        .contains("whole path"));

    // By way of a link, also to a file or a directory that is not there yet.
    let dir = std::env::temp_dir().join(format!("cv-bus-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("real")).unwrap();
    std::os::unix::fs::symlink("real", dir.join("link")).unwrap();
    std::os::unix::fs::symlink("link/new.rs", dir.join("ahead")).unwrap();
    std::os::unix::fs::symlink("round", dir.join("round")).unwrap();
    let real = dir.canonicalize().unwrap().join("real");
    for (name, is) in [
        ("link/new.rs", "new.rs"),
        ("ahead", "new.rs"),
        ("link/../real/./new.rs", "new.rs"),
        ("link/no/such.rs", "no/such.rs"),
    ] {
        let is = format!("file:{}", real.join(is).display());
        for place in ["", "mac:"] {
            let name = format!("file:{place}{}/{name}", dir.display());
            assert_eq!(qualify(&name).unwrap(), is, "{name}");
        }
    }
    for name in ["round", "no/../x.rs/.."] {
        assert!(qualify(&format!("file:{}/{name}", dir.display())).is_err(), "{name}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What a person reads after the place was pointed at another hub.
#[test]
fn what_cannot_be_delivered_is_shown_with_its_reason() {
    let kept = Kept {
        who: Some(Who {
            channel: "cv".into(),
            name: "parser".into(),
        }),
        said_at: Some(1_800_000_000_000),
        text: "landed\nall of it".into(),
        why: "it was said to another hub".into(),
    };
    assert_eq!(kept_text(&[], 0, Path::new("/x")), "");
    let text = kept_text(&[kept], 3, Path::new("/x/spool.jsonl"));
    for part in [
        "NOT DELIVERED: 3\n",
        "parser in cv, ",
        "landed all of it\n    it was said to another hub\n",
        "and 2 more",
        "/x/spool.jsonl",
    ] {
        assert!(text.contains(part), "{part:?} is missing:\n{text}");
    }
}

#[test]
fn json_times_are_rfc_3339() {
    let v = rfc3339(json!({ "at": 0, "seq": 5, "messages": [{ "expires_at": 1000, "body": "at" }] }));
    assert_eq!(v["at"], "1970-01-01T00:00:00+00:00");
    assert_eq!(v["seq"], 5);
    assert_eq!(v["messages"][0]["expires_at"], "1970-01-01T00:00:01+00:00");
}

/// The three that run processes are a person's: `place --hub` starts ssh.
#[test]
fn agent_verbs_are_every_verb_but_the_processes() {
    let tree = BusCmd::augment_subcommands(clap::Command::new("bus"));
    let verbs: Vec<&str> = tree.get_subcommands().map(|c| c.get_name()).collect();
    let agents: Vec<&str> = verbs
        .iter()
        .copied()
        .filter(|v| !["hub", "place", "bridge"].contains(v))
        .collect();
    assert_eq!(agents, AGENT_VERBS);
}

#[test]
fn a_message_that_came_late_shows_when_it_was_said() {
    let at = 1_800_000_000_000;
    let mail = |said_at| Message {
        seq: 7,
        at,
        kind: MessageKind::Say,
        from: "b".into(),
        to: None,
        re: None,
        body: "hello".into(),
        session: None,
        said_at,
    };
    let hour_ago = at - 3_600_000;
    let late = message(&mail(Some(hour_ago)), "");
    let expected = format!("#7 {}, said {} by its sender's clock", clock(at), clock(hour_ago));
    assert!(late.starts_with(&expected), "{late}");
    for unremarkable in [Some(at - 900), Some(at + 900), None] {
        assert!(!message(&mail(unremarkable), "").contains("said"));
    }
    assert!(rfc3339(json!(mail(Some(hour_ago))))["said_at"].is_string());
}

/// `bob` asks `child`, which stops; `main` started it. What each of them reads.
#[test]
fn a_stop_is_shown_from_every_side() {
    let mut hub = Hub::new();
    let mut join = |name: &str, pid, conversation| {
        let op = Op::Join {
            channel: "cv".into(),
            name: name.into(),
            session: Some(format!("claude:{pid}")),
            process: Some(process(pid)),
            goal: None,
            conversation,
        };
        match hub.ask(op) {
            Reply::Joined { actor, .. } => actor,
            other => panic!("{other:?}"),
        }
    };
    let main = join("main", 1, Conversation::Main);
    let child = join("child", 1, Conversation::Sub("a17".into()));
    let bob = join("bob", 2, Conversation::Main);
    let turns = |working: &[&Actor], stopped: &[&Actor]| Op::Presence {
        dead: vec![],
        turns: Some(Turns {
            working: working.iter().map(|a| (*a).clone()).collect(),
            stopped: stopped.iter().map(|a| (*a).clone()).collect(),
        }),
    };
    hub.meanwhile = vec![turns(&[&main, &bob], &[&child])];
    let woken = hub.wait_for_end(&bob, &["child"]);
    assert_eq!(woken.code, STOPPED);
    let text = woken.text(WHILE, "");
    assert!(
        text.contains("child@1 has stopped without `done`") && text.contains("SendMessage to a17"),
        "{text}"
    );
    assert_eq!(woken.json()["agents"][0]["state"], "stopped");

    let ask = |actor: &Actor| Op::Ask {
        actor: actor.clone(),
        to: "child".into(),
        body: "which?".into(),
    };
    let said = |hub: &mut Hub, actor: &Actor| match hub.ask(ask(actor)) {
        Reply::Sent { recipient, waker, .. } => caution(&actor.name, "child", recipient, waker.as_ref()).unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        said(&mut hub, &bob),
        "child has stopped. main can resume it and has been told."
    );
    assert!(said(&mut hub, &main).contains("Resume it: SendMessage to a17"));
    let told = hub.wait(&main, None).unwrap().text("cv", "");
    assert!(
        told.contains("the bus tells you: child has stopped, and #1 waits for it"),
        "{told}"
    );

    hub.ask(turns(&[], &[&main, &child]));
    let shown = render_overview(&overview(&mut hub, None, false).unwrap(), false, false);
    for line in [
        "STOPPED   has not said what it is doing [its parent can resume it] [2 unread]",
        "STOPPED   has not said what it is doing [its turn is over: waits for a person, or for a task it left running]",
        "unseen    has not",
        "unseen: the process runs, but nothing shows",
    ] {
        assert!(shown.contains(line), "{line:?} is missing:\n{shown}");
    }
    assert!(said(&mut hub, &bob).contains("its own turn is over too"));

    hub.ask(Op::Presence {
        dead: vec![process(1)],
        turns: None,
    });
    hub.now += ENDED_SHOWN_MS;
    let later = render_overview(&overview(&mut hub, None, false).unwrap(), false, false);
    assert!(
        later.contains("2 more ended over a day ago: cv bus overview --all"),
        "{later}"
    );
    assert!(!later.contains("child"), "{later}");
    assert_eq!(hub.wait_for_end(&bob, &["child@1"]).code, NO);
}

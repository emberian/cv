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
        };
        match self.ask(op) {
            Reply::Joined { actor, .. } => actor,
            other => panic!("{other:?}"),
        }
    }
    fn wait(&mut self, actor: &Actor, queued: Option<&Queued>, agents: &[&str]) -> Result<Woken> {
        let agents: Vec<String> = agents.iter().map(|a| a.to_string()).collect();
        let deadline = Instant::now() + Duration::from_millis(50);
        wait_for(self, actor, queued, &agents, false, deadline)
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
            "op": Op::Overview { channel: None },
        }))?;
        request.op = op;
        Ok(Answer::Hub(self.bus.apply(&request, self.now)?))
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
fn queued(names: &[&str]) -> Queued {
    Queued {
        resources: names.iter().map(|n| n.to_string()).collect(),
        ttl_ms: 180_000,
        intent: Some("why".into()),
    }
}

#[test]
fn a_wait_returns_with_what_happened() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));

    let nothing = hub.wait(&a, None, &["b", "c"]).unwrap();
    assert!(!nothing.happened());
    let text = timeout_text(&nothing, &["b".into(), "c".into()], Duration::from_secs(5), " --as a");
    assert!(
        text.contains("Time ran out") && text.contains("Not joined yet: c"),
        "{text}"
    );

    hub.meanwhile = vec![say(&b, Some("a"), "first line\nsecond line")];
    let mail = hub.wait(&a, None, &[]).unwrap();
    assert!(
        mail.text("").contains("b to you: \n    first line\n    second line\n"),
        "{}",
        mail.text("")
    );

    // Not acknowledged, so a wait whose process died printing gives it again.
    assert_eq!(hub.wait(&a, None, &[]).unwrap().mail.messages, mail.mail.messages);
    let through = mail.mail.messages[0].seq;
    hub.ask(Op::Ack {
        actor: a.clone(),
        through,
        direct_only: false,
    });

    hub.meanwhile = vec![Op::Done {
        actor: b,
        summary: "it is in".into(),
    }];
    let ended = hub.wait(&a, None, &["b"]).unwrap();
    assert_eq!(ended.text(""), "b has finished: it is in\n");
}

#[test]
fn a_wait_keeps_the_turn_and_brings_the_lock() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    let x = queued(&["build:x"]);
    hub.ask(lock_op(&b, &x));

    let still = hub.wait(&a, Some(&x), &[]).unwrap();
    assert!(!still.happened());
    let text = timeout_text(&still, &[], Duration::from_secs(5), "");
    assert!(text.contains("Queued, not locked. b holds build:x (why)."), "{text}");

    hub.meanwhile = vec![Op::Release {
        actor: b,
        resources: Vec::new(),
    }];
    let woken = hub.wait(&a, Some(&x), &[]).unwrap();
    assert_eq!(woken.granted[0].holder, "a");
    assert!(
        woken.text(" --as a").contains("cv bus release build:x --as a"),
        "{}",
        woken.text(" --as a")
    );
}

/// The turn is given up with it, and what the agent holds stays held.
#[test]
fn a_deadlock_ends_the_wait_and_leaves_no_turn_behind() {
    let mut hub = Hub::new();
    let (a, b) = (hub.join("a", 1), hub.join("b", 2));
    hub.ask(lock_op(&a, &queued(&["build:x"])));
    hub.ask(lock_op(&b, &queued(&["build:y"])));
    let both = queued(&["build:x", "build:y"]);
    assert!(!hub.wait(&a, Some(&both), &[]).unwrap().happened());

    // The hub refuses whoever closes the circle: here b, whose turn then is not kept.
    let refused = hub.wait(&b, Some(&both), &[]).err().expect("a deadlock");
    let text = refused.downcast_ref::<Refused>().unwrap().to_string();
    assert!(text.contains("a waits for something you hold"), "{text}");
    let o = overview(&mut hub, None).unwrap();
    let held: Vec<_> = o
        .leases
        .iter()
        .map(|l| (l.lease.resource.as_str(), l.lease.holder.as_str()))
        .collect();
    assert_eq!(held, [("build:x", "a"), ("build:y", "b")]);
    assert!(o.leases[0].waiting.is_empty(), "{:?}", o.leases[0]);
}

#[test]
fn a_hub_out_of_reach_is_said_when_the_time_runs_out() {
    let mut hub = Hub::new();
    let a = hub.join("a", 1);
    hub.reachable = false;
    let woken = hub.wait(&a, None, &["b"]).unwrap();
    let text = timeout_text(&woken, &["b".into()], Duration::from_secs(5), "");
    assert!(text.contains("something may have, unseen: no link"), "{text}");
    assert!(!text.contains("Not ended"), "it is not known: {text}");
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
    hub.ask(lock_op(&a, &queued(&["build:x"])));
    hub.ask(lock_op(&b, &queued(&["build:x"])));
    hub.ask(Op::Ask {
        actor: a.clone(),
        to: "b".into(),
        body: "is it\ndone?".into(),
    });
    hub.ask(say(&gone, None, "hello"));
    hub.ask(Op::Presence { dead: vec![process(9)] });
    let fresh = render_overview(&overview(&mut hub, None).unwrap(), false, false);
    for line in [
        "mac  heard from 0s ago",
        "a  mac  alive     reading store.rs (0s ago)",
        "b  mac  alive     has set no status; came to: the goal of b [1 unread]",
        "gone, their processes ended without a word: lost",
        "a, b share claude:one-session: if one ends",
        "build:x by a (why), 3m left; waiting: b",
        "a asked b, 0s ago: is it done?",
    ] {
        assert!(fresh.contains(line), "{line:?} is missing:\n{fresh}");
    }

    // Twenty minutes on, seen from another machine: nothing was heard from this one.
    hub.now += 20 * 60_000;
    hub.place = "hbox".into();
    let late = render_overview(&overview(&mut hub, None).unwrap(), false, false);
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
    let main = format!("file:mac:{}", here.join("src/main.rs").display());
    let root = here.ancestors().find(|d| d.join(".git").exists()).unwrap();
    for name in [
        "file:src/main.rs",
        "file:./src/../src/main.rs",
        "file:crates/cv/src/main.rs",
        &main,
    ] {
        assert_eq!(qualify("mac", name).unwrap(), main, "{name}");
    }
    let new = qualify("mac", "file:crates/cv/src/not-yet.rs").unwrap();
    assert_eq!(
        new,
        format!("file:mac:{}", root.join("crates/cv/src/not-yet.rs").display())
    );
    assert_eq!(qualify("mac", "build:hbox").unwrap(), "build:hbox");
    assert_eq!(qualify("mac", "file:hbox:/x/y").unwrap(), "file:hbox:/x/y");
    assert!(qualify("mac", "src/main.rs")
        .unwrap_err()
        .to_string()
        .contains("file:src/main.rs"));
    assert!(qualify("mac", "file:nowhere/x.rs")
        .unwrap_err()
        .to_string()
        .contains("whole path"));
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

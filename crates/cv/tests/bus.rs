//! `cv bus` as scripts use it: real processes, their exit codes and what they print. The rules are
//! tested in `cv_core::bus`.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cv_core::bus::*;

/// A cv home of its own, short enough for a socket's path, and the processes that serve it.
struct Machine {
    home: PathBuf,
    /// The process its agents live in. Not this one: under an agent, a harness stands above it.
    harness: u32,
    running: Vec<Child>,
}

impl Machine {
    fn new() -> Self {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let home = PathBuf::from("/tmp").join(format!("cvb-{}", &id[..8]));
        std::fs::create_dir(&home).unwrap();
        let harness = Command::new("sleep").arg("600").spawn().unwrap();
        let mut machine = Self {
            home,
            harness: harness.id(),
            running: vec![harness],
        };
        machine.serve(&["bus", "hub"]);
        machine.serve(&["bus", "place", "--name", "here"]);
        machine
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cv"));
        command
            .args(args)
            .env("CLUSTERVISION_HOME", &self.home)
            .env("HOME", &self.home);
        command
    }

    fn serve(&mut self, args: &[&str]) {
        let child = self.command(args).stdin(Stdio::null()).stderr(Stdio::null()).spawn();
        self.running.push(child.unwrap());
        let socket = self.home.join("bus").join(format!("{}.sock", args[1]));
        until(|| UnixStream::connect(&socket).is_ok());
    }

    /// One verb as agent `who`.
    fn verb(&self, who: &str, args: &[&str]) -> Command {
        let mut command = self.command(&["bus"]);
        command.args(args).args(["--pid", &self.harness.to_string()]);
        if args[0] != "join" {
            command.args(["--as", who]);
        }
        command
    }

    /// Its exit code, and what it wrote.
    fn cv(&self, who: &str, args: &[&str]) -> (i32, String) {
        let out = self.verb(who, args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
        (out.status.code().unwrap(), text)
    }

    #[track_caller]
    fn ok(&self, who: &str, args: &[&str]) -> String {
        let (code, text) = self.cv(who, args);
        assert_eq!(code, 0, "{args:?}: {text}");
        text
    }

    /// Speak to the hub as a place on some other machine would.
    fn elsewhere(&self, op: Op) -> Reply {
        let request = Request {
            v: PROTOCOL,
            id: 1,
            place: "far".into(),
            home: "another-machine:/x".into(),
            op_id: uuid::Uuid::new_v4().to_string(),
            spooled: false,
            said_at: None,
            op,
        };
        let mut stream = UnixStream::connect(self.home.join("bus/hub.sock")).unwrap();
        writeln!(stream, "{}", serde_json::to_string(&request).unwrap()).unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        match serde_json::from_str::<Response>(&line).unwrap().outcome {
            Outcome::Ok(reply) => reply,
            Outcome::Refused(refusal) => panic!("{refusal}"),
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        for child in &mut self.running {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

#[track_caller]
fn until(mut done: impl FnMut() -> bool) {
    let began = Instant::now();
    while !done() {
        assert!(began.elapsed() < Duration::from_secs(30), "it never happened");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_script_learns_from_the_exit_code_how_things_went() {
    let m = &Machine::new();
    m.ok("lead", &["join", "lead", "ship it", "--channel", "cv"]);
    m.ok("builder", &["join", "builder", "build it", "--channel", "cv"]);

    // Other mail does not end a wait for the builder, and a successor does not hide its end.
    m.ok("builder", &["say", "lead", "halfway"]);
    let (code, text) = m.cv("lead", &["wait", "builder", "--for", "1s"]);
    assert!(code == 3 && text.contains("builder@1 has not finished"), "{text}");
    let mut waiting = m.verb("lead", &["wait", "builder@1", "--for", "60s"]);
    let waiting = waiting.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    m.ok("builder", &["done", "it is built"]);
    m.ok("builder", &["join", "builder", "the next one", "--channel", "cv"]);
    let out = waiting.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(
        text.contains("builder@1 finished") && text.contains("it is built"),
        "{text}"
    );

    // The day after: that one is over, and the next has not joined yet.
    m.ok("builder", &["done", "the next one too"]);
    let (code, text) = m.cv("lead", &["wait", "builder"]);
    assert!(
        code == 4 && text.contains("cv bus wait builder@2 --as lead\n"),
        "{text}"
    );
    m.ok("lead", &["wait", "builder@2"]);
    m.ok("builder", &["join", "builder", "a third", "--channel", "cv"]);

    m.ok("builder", &["lock", "gpu:one"]);
    let (code, text) = m.cv("lead", &["lock", "gpu:one"]);
    assert!(code == 3 && text.contains("builder holds gpu:one"), "{text}");
    // One file, by its path and by the name of this machine's place.
    let file = m.home.join("a.rs").display().to_string();
    m.ok("builder", &["lock", &format!("file:{file}")]);
    let other = format!("file:here:{}/bus/../a.rs", m.home.display());
    let (code, text) = m.cv("lead", &["lock", &other]);
    assert!(code == 3 && text.contains("builder holds file:here:"), "{text}");
    let (code, text) = m.cv("lead", &["lock", "file:far:/x/../y"]);
    assert!(code == 4 && text.contains("plain path"), "{text}");
    m.cv("lead", &["lock", "gpu:one"]);
    let gave_up = m.ok("lead", &["release", "gpu:one"]);
    assert!(gave_up.contains("Gave up the turn for gpu:one"), "{gave_up}");
    let (code, text) = m.cv("lead", &["release", "gpu:one"]);
    assert!(code == 4 && text.contains("neither held"), "{text}");
}

/// Two waits for one turn. The second is held up until a part of what the first took is another's.
#[test]
fn a_late_wait_for_a_turn_fails_when_a_part_of_it_has_gone() {
    let m = &Machine::new();
    m.ok("lead", &["join", "lead", "ship it", "--channel", "cv"]);
    m.ok("builder", &["join", "builder", "build it", "--channel", "cv"]);
    m.ok("lead", &["lock", "gpu:one"]);
    let both = ["lock", "gpu:one", "gpu:two", "--for", "60s"];
    let late = m
        .verb("builder", &both)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut late = late.unwrap();
    let mut says = BufReader::new(late.stderr.take().unwrap()).lines();
    assert!(says.next().unwrap().unwrap().contains("waiting for"));
    let signal = |name: &str| {
        let sent = Command::new("kill").args([name, &late.id().to_string()]).status();
        assert!(sent.unwrap().success());
    };
    signal("-STOP");
    m.ok("lead", &["release", "gpu:one"]);
    m.ok("builder", &both);
    m.ok("builder", &["release", "gpu:two"]);
    m.ok("lead", &["lock", "gpu:two"]);
    signal("-CONT");
    let out = late.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(4), "{text}");
    assert!(text.contains("no longer yours: gpu:two"), "{text}");
}

/// It says so at once, and does not wait for the time to run out.
#[test]
fn asking_an_agent_that_has_stopped_already_ends_as_a_stop() {
    let m = &Machine::new();
    m.ok("lead", &["join", "lead", "ship it", "--channel", "cv"]);
    let Reply::Joined { actor, .. } = m.elsewhere(Op::Join {
        channel: "cv".into(),
        name: "sleeper".into(),
        session: Some("claude:s".into()),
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
    m.elsewhere(Op::Presence { dead: vec![], turns });
    let began = Instant::now();
    let (code, text) = m.cv("lead", &["ask", "sleeper", "are you there?", "--for", "25s"]);
    assert!(code == 5 && text.contains("sleeper has stopped"), "{text}");
    assert!(began.elapsed() < Duration::from_secs(20));
    // Nor is it told again, by a notice, once an answer that was not read would count as lost.
    std::thread::sleep(Duration::from_secs(11));
    assert!(m.ok("lead", &["inbox"]).contains("Nothing unread"));
}

/// The hub's database is replaced under a place that has something to deliver.
#[test]
fn a_person_sees_what_another_hub_never_got() {
    let mut machine = Machine::new();
    machine.ok("lead", &["join", "lead", "ship it", "--channel", "cv"]);
    let mut hub = machine.running.remove(1);
    hub.kill().unwrap();
    hub.wait().unwrap();
    let kept = machine.ok("lead", &["done", "all of it landed"]);
    assert!(kept.contains("Spooled"), "{kept}");
    for file in ["bus.db", "bus.db-wal", "bus.db-shm"] {
        let _ = std::fs::remove_file(machine.home.join("bus").join(file));
    }
    machine.serve(&["bus", "hub"]);
    let mut shown = String::new();
    until(|| {
        let out = machine.command(&["bus", "overview"]).output().unwrap();
        shown = String::from_utf8_lossy(&out.stdout).into_owned();
        shown.contains("NOT DELIVERED: 1")
    });
    assert!(
        shown.contains("all of it landed") && shown.contains("said to another hub"),
        "{shown}"
    );
}

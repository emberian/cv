//! A place: this machine's one connection to the hub, what it keeps while the hub is away, and its
//! watch over its agents: whether their processes run, and whether their turns are over.

use std::collections::{BTreeMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::serve::{bus_dir, log, refused, serve, survive_broken_pipes, Hello, Seat, Ticks};
use super::spool::Spool;
use super::wire::{Frame, Kept, Lines, Signal};
use super::{joined, Actor, Op, Outcome, Process, Refusal, Reply, Request, Response, Turns, PROTOCOL};
use crate::lanes::current_boot_id;
use crate::state::tables::proc_start_time_of;

/// How patient a place is. A healthy one is heard by the hub every `beat`, well inside
/// [`super::PLACE_SILENT_MS`]; a hung link is noticed within `beat + answer`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Timing {
    /// Between looks at the agents' processes and transcripts.
    pub(super) look: Duration,
    pub(super) beat: Duration,
    /// An operation unanswered for this long means the link is dead.
    pub(super) answer: Duration,
    /// The same for a new link's first answer, which waits for ssh to log in.
    pub(super) greet: Duration,
    /// How long an operation that cannot be spooled waits for a link.
    pub(super) hold: Duration,
    pub(super) retry_max: Duration,
}

pub(super) const TIMING: Timing = Timing {
    look: Duration::from_secs(1),
    beat: Duration::from_secs(10),
    answer: Duration::from_secs(15),
    greet: Duration::from_secs(30),
    hold: Duration::from_secs(20),
    retry_max: Duration::from_secs(15),
};

const NAME_MAX: usize = 128;
/// How much of what it keeps a place names to each client.
const KEPT_SHOWN: usize = 10;

/// How to reach the hub.
#[derive(Debug, Clone)]
pub(super) enum Reach {
    Socket(PathBuf),
    /// A program whose stdin and stdout are the hub.
    Command(Vec<OsString>),
}

impl Reach {
    fn ssh(host: &str) -> Self {
        // A connection of its own: a shared master that hangs would hang every retry with it.
        let options = "-T -a -x -o BatchMode=yes -o ConnectTimeout=10 -o ControlPath=none \
                       -o ClearAllForwardings=yes -o ServerAliveInterval=10 -o ServerAliveCountMax=2 --";
        let mut command = vec!["ssh".into()];
        command.extend(options.split_whitespace().map(OsString::from));
        command.extend([host.into(), "cv bus bridge".into()]);
        Self::Command(command)
    }
}

/// Be this home's place until stopped: `name`, else this machine's, linked to the hub on the ssh
/// host `hub`, else in this home. A second one fails at once, and so does one whose name the hub
/// knows as another home's.
pub fn run(name: Option<String>, hub: Option<String>) -> Result<()> {
    let dir = bus_dir()?;
    let reach = match hub {
        Some(host) => Reach::ssh(&host),
        None => Reach::Socket(dir.join("hub.sock")),
    };
    run_in(&dir, &name.unwrap_or_else(machine_name), reach, TIMING)
}

/// This machine's short host name.
pub fn machine_name() -> String {
    let mut buffer = [0u8; 256];
    // SAFETY: the pointer and length describe `buffer`; its last byte stays zero.
    unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    let name = String::from_utf8_lossy(&buffer);
    let name = name.split(['\0', '.']).next().unwrap_or_default();
    if name.is_empty() { "unnamed" } else { name }.to_owned()
}

/// What makes this home this one and no other: the machine's hardware id and the directory. A home
/// copied elsewhere is another home; one that is wiped, or whose machine moves, is still itself.
fn home_of(dir: &Path) -> Result<String> {
    let machine = machine_id().context("this machine has no id to tell it from others by")?;
    Ok(format!("{machine}:{}", dir.canonicalize()?.display()))
}

#[cfg(target_os = "macos")]
fn machine_id() -> Option<String> {
    let mut id = [0u8; 16];
    let patience = libc::timespec { tv_sec: 5, tv_nsec: 0 };
    // SAFETY: `id` has the 16 bytes a uuid takes, and both pointers outlive the call.
    let found = unsafe { libc::gethostuuid(id.as_mut_ptr(), &patience) } == 0;
    found.then(|| uuid::Uuid::from_bytes(id).to_string())
}

#[cfg(not(target_os = "macos"))]
fn machine_id() -> Option<String> {
    let id = std::fs::read_to_string("/etc/machine-id").ok()?;
    let id = id.trim();
    (id.len() >= 32).then(|| id.to_owned())
}

/// The identity of a running process, as a place recognises it. `None` if there is no such process.
pub fn process_of(pid: i64) -> Option<Process> {
    Some(Process {
        pid,
        started: proc_start_time_of(pid)?,
        boot: current_boot_id()?,
    })
}

/// Whether `process` is certainly over. In doubt it is not: calling a live agent dead gives away
/// what it holds.
fn has_ended(process: &Process) -> bool {
    if current_boot_id().is_some_and(|boot| boot != process.boot) {
        return true;
    }
    let Ok(pid) = libc::pid_t::try_from(process.pid) else {
        return true;
    };
    if pid <= 0 {
        return true;
    }
    if let Some(started) = proc_start_time_of(process.pid) {
        return started != process.started || is_zombie(pid);
    }
    // SAFETY: signal 0 only asks whether the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        // macOS shows an unreaped process to kill and to nothing else. On Linux this is a failure
        // to read /proc.
        return cfg!(target_os = "macos");
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(target_os = "linux")]
fn is_zombie(pid: libc::pid_t) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| Some(stat.rsplit_once(") ")?.1.starts_with(['Z', 'X'])))
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn is_zombie(_pid: libc::pid_t) -> bool {
    false
}

pub(super) fn run_in(dir: &Path, name: &str, reach: Reach, timing: Timing) -> Result<()> {
    if name.is_empty() || name.len() > NAME_MAX || name.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!("a place's name is 1 to {NAME_MAX} bytes without spaces: {name:?}");
    }
    survive_broken_pipes();
    let seat = Seat::take(dir, "place")?;
    let home = home_of(dir)?;
    let spool = Spool::open(dir)?;
    let kept = spool.len();
    let (stop, stopped) = channel::<String>();
    let place = Arc::new(Place {
        name: name.to_owned(),
        home,
        timing,
        stop: stop.clone(),
        ticks: Arc::new(Ticks::new(String::new())),
        state: Mutex::new(State {
            spool,
            open: None,
            fault: None,
            waiting: BTreeMap::new(),
            last_id: 0,
            db: None,
            places: vec![name.to_owned()],
            processes: HashSet::new(),
        }),
    });
    let listener = seat.listen()?;
    log(format_args!("place: {name} ready in {}, {kept} spooled", dir.display()));

    let mut parts: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
    let (at, ticks, greeter) = (place.clone(), place.ticks.clone(), place.clone());
    let hello: Hello = Arc::new(move || greeter.hello());
    parts.push(Box::new(move || {
        serve(listener, Some(hello), ticks, move |request| at.submit(request))
    }));
    let at = place.clone();
    parts.push(Box::new(move || at.stay_linked(&reach)));
    let bus = dir.to_owned();
    parts.push(Box::new(move || place.keep_watch(&bus)));
    // A place with one of these gone would look alive and do nothing, so it ends with the first.
    for part in parts {
        let stop = stop.clone();
        thread::Builder::new().spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(part));
            let _ = stop.send("a part of the place stopped".into());
        })?;
    }
    bail!(stopped.recv()?)
}

struct Place {
    name: String,
    home: String,
    timing: Timing,
    /// Ends the place, with the reason.
    stop: Sender<String>,
    ticks: Arc<Ticks>,
    /// Never held while reading from or writing to a connection.
    state: Mutex<State>,
}

struct State {
    spool: Spool,
    open: Option<Open>,
    /// Why there is no link, once an attempt has failed. `None` while the first attempt is under way.
    fault: Option<String>,
    /// Operations on their way, in the order they were taken.
    waiting: BTreeMap<u64, Waiting>,
    last_id: u64,
    /// The hub database this place is linked to, or was last.
    db: Option<String>,
    /// What this machine goes by, as the hub last told it.
    places: Vec<String>,
    /// Where the live agents of this place run, as the hub last told it.
    processes: HashSet<Process>,
}

/// A connection. It is greeted when the hub has answered it once, and up when the spool is empty.
struct Open {
    out: Sender<Vec<u8>>,
    stop: Stop,
    greeted: bool,
    up: bool,
    watching: bool,
    beat_at: Instant,
    /// How the agents' turns stood when the hub was last told on this link.
    told: Option<Turns>,
    /// Why this place itself gave the link up.
    dropped: Option<String>,
}

struct Waiting {
    request: Request,
    asker: Asker,
    /// When it was sent on the present link.
    sent: Option<Instant>,
    /// Sent on some link: it may have happened.
    in_doubt: bool,
}

enum Asker {
    Agent(SyncSender<Said>),
    Beat,
    Spool,
}

enum Said {
    Hub(Outcome),
    Spooled,
    Failed(String),
}

impl Place {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn hello(&self) -> Signal {
        let state = self.state();
        let db = state.db.clone();
        let kept: Vec<Kept> = state.spool.kept(db.as_deref()).collect();
        Signal::Hello {
            v: PROTOCOL,
            place: self.name.clone(),
            places: state.places.clone(),
            db,
            kept_count: kept.len(),
            kept: kept.into_iter().take(KEPT_SHOWN).collect(),
        }
    }

    /// Take one operation from an agent and wait for its answer.
    fn submit(&self, mut request: Request) -> Frame {
        let id = request.id;
        // Before anything is promised: what this place cannot read as it was meant, it cannot keep.
        if request.v != PROTOCOL {
            return Frame::Response(Response {
                id,
                outcome: Outcome::Refused(Refusal::Version {
                    asked: request.v,
                    speaks: PROTOCOL,
                }),
            });
        }
        // Checked at its longest, since a line the hub will not read would block the spool. It may be
        // sent under a longer name than this one.
        request.id = u64::MAX;
        request.spooled = true;
        request.place = "\\".repeat(NAME_MAX);
        request.home.clone_from(&self.home);
        if let Err(long) = Frame::Request(request.clone()).encode() {
            return refused(id, long.to_string());
        }
        request.spooled = false;
        request.place.clone_from(&self.name);
        let said = match self.take(request) {
            Ok(said) => said,
            Err((number, answer)) => self.await_answer(number, &answer),
        };
        match said {
            Said::Hub(outcome) => Frame::Response(Response { id, outcome }),
            Said::Spooled => Frame::Signal(Signal::Spooled { id }),
            Said::Failed(reason) => Frame::Signal(Signal::Failed { id, reason }),
        }
    }

    /// What can be said at once, or the number under which the operation waits.
    fn take(&self, request: Request) -> Result<Said, (u64, Receiver<Said>)> {
        let mut state = self.state();
        let up = state.open.as_ref().is_some_and(|open| open.up);
        if !up {
            if request.op.said().is_some() {
                return Ok(state.keep(request));
            }
            if let Some(fault) = &state.fault {
                return Ok(Said::Failed(format!(
                    "the hub cannot be reached, so nothing was done: {fault}"
                )));
            }
        }
        let (said, answer) = sync_channel(1);
        let number = state.enqueue(request, Asker::Agent(said));
        if up {
            state.send(number);
        }
        Err((number, answer))
    }

    fn await_answer(&self, number: u64, answer: &Receiver<Said>) -> Said {
        if let Ok(said) = answer.recv_timeout(self.timing.hold) {
            return said;
        }
        match self.state().waiting.remove(&number) {
            Some(waiting) => Said::Failed(waiting.without_answer("the hub has not answered")),
            // It was answered in this very moment.
            None => answer.recv().unwrap_or(Said::Failed("the place dropped it".into())),
        }
    }

    // The link.

    fn stay_linked(&self, reach: &Reach) {
        let first = Duration::from_millis(500).min(self.timing.retry_max);
        let mut pause = first;
        loop {
            let (was_up, why) = match Wire::open(reach) {
                Ok(wire) => self.follow(wire),
                Err(error) => (false, format!("{error:#}")),
            };
            self.state().unlinked(was_up, &why);
            if was_up {
                pause = first;
                continue;
            }
            thread::sleep(pause);
            pause = (pause * 2).min(self.timing.retry_max);
        }
    }

    /// Use one connection until it ends. Says whether it was ever up, and why it ended.
    fn follow(&self, wire: Wire) -> (bool, String) {
        let Wire {
            from,
            mut to,
            stop,
            complaint,
        } = wire;
        let (out, lines) = channel::<Vec<u8>>();
        let stopping = stop.clone();
        let writer = thread::Builder::new().spawn(move || {
            for line in lines {
                if to.write_all(&line).is_err() {
                    stopping.stop();
                    break;
                }
            }
        });
        if let Err(error) = writer {
            stop.stop();
            return (false, format!("starting a thread: {error}"));
        }
        self.state().linked(out, stop.clone(), self);
        let mut from = Lines::new(from);
        let ended = loop {
            let heard = match from.next_line() {
                Ok(Some(line)) => self.hear(&line),
                Ok(None) => Err("the connection closed".into()),
                Err(error) => Err(error.to_string()),
            };
            if let Err(why) = heard {
                break why;
            }
        };
        stop.stop();
        let open = self.state().open.take();
        let (was_up, dropped) = open.map_or((false, None), |open| (open.up, open.dropped));
        let mut why = dropped.unwrap_or(ended);
        // The command is stopped, so its last words are there or never will be.
        if let Some(last) = complaint.and_then(|c| c.recv_timeout(Duration::from_secs(1)).ok()) {
            if !last.is_empty() {
                why = format!("{why}: {last}");
            }
        }
        (was_up, why)
    }

    /// One line from the hub. An error ends the link.
    fn hear(&self, line: &[u8]) -> Result<(), String> {
        let frame = Frame::decode(line).map_err(|unread| unread.reason)?;
        let mut state = self.state();
        let (id, outcome) = match frame {
            Frame::Response(Response { id, outcome }) => (id, Ok(outcome)),
            Frame::Signal(Signal::Failed { id, reason }) => (id, Err(reason)),
            Frame::Signal(Signal::Tick { at, hub, .. }) => {
                self.ticks.set(hub, at);
                if let Some(open) = &mut state.open {
                    open.watching = false;
                }
                state.go_on(self);
                return Ok(());
            }
            other => return Err(format!("the hub said {other:?}")),
        };
        // An answer nobody waits for any more is dropped.
        let Some(Waiting { request, asker, .. }) = state.waiting.remove(&id) else {
            return Ok(());
        };
        match asker {
            Asker::Agent(agent) => {
                if let (Op::Join { process: Some(p), .. }, Ok(Outcome::Ok(_))) = (&request.op, &outcome) {
                    state.processes.insert(p.clone());
                }
                let _ = agent.send(match outcome {
                    Ok(outcome) => Said::Hub(outcome),
                    Err(reason) => Said::Failed(reason),
                });
            }
            Asker::Beat => {
                match outcome? {
                    Outcome::Ok(Reply::Present {
                        db, processes, places, ..
                    }) => {
                        state.processes = processes.into_iter().collect();
                        state.places = places;
                        state.db = Some(db);
                    }
                    Outcome::Refused(refusal) => {
                        if matches!(refusal, Refusal::PlaceTaken { .. }) {
                            let _ = self.stop.send(refusal.to_string());
                        }
                        return Err(refusal.to_string());
                    }
                    other => return Err(format!("the hub answered presence with {other:?}")),
                }
                if let Some(open) = &mut state.open {
                    open.greeted = true;
                }
            }
            Asker::Spool => {
                let db = state.db.clone().unwrap_or_default();
                match outcome? {
                    Outcome::Ok(Reply::Bounced { refusal, seq: None }) | Outcome::Refused(refusal) => {
                        state.spool.refused(&request.op_id, &db, refusal.to_string())
                    }
                    Outcome::Ok(_) => state.spool.delivered(&request.op_id, &db),
                }
                .map_err(|error| format!("the spool: {error}"))?;
            }
        }
        state.go_on(self);
        Ok(())
    }

    // Presence.

    fn keep_watch(&self, bus: &Path) {
        let mut look = joined::Look::default();
        loop {
            thread::sleep(self.timing.look);
            let known: Vec<Process> = self.state().processes.iter().cloned().collect();
            let dead: Vec<Process> = known.into_iter().filter(has_ended).collect();
            let (joining, mut turns) = look.look(bus).unzip();
            let mut state = self.state();
            if let Some(turns) = &mut turns {
                // Agents that joined at another hub are none of this one's.
                let ours = |actor: &Actor| Some(&actor.db) == state.db.as_ref();
                turns.working.retain(ours);
                turns.stopped.retain(ours);
            }
            if let Some(why) = state.overdue(&self.timing) {
                state.drop_link(why);
                continue;
            }
            let beating = state.waiting.values().any(|w| matches!(w.asker, Asker::Beat));
            let Some(open) = &state.open else { continue };
            let due = open.beat_at.elapsed() >= self.timing.beat;
            let news = !dead.is_empty() || (turns.is_some() && turns != open.told);
            if beating || !(due || (open.up && news)) {
                continue;
            }
            // While the spool is on its way both are left out: what the agents said before goes first.
            let (dead, turns) = if open.up { (dead, turns) } else { (Vec::new(), None) };
            state.beat(self, dead, turns);
            drop(joining);
        }
    }
}

impl State {
    fn enqueue(&mut self, mut request: Request, asker: Asker) -> u64 {
        self.last_id += 1;
        request.id = self.last_id;
        self.waiting.insert(
            self.last_id,
            Waiting {
                request,
                asker,
                sent: None,
                in_doubt: false,
            },
        );
        self.last_id
    }

    fn send(&mut self, number: u64) {
        let (Some(open), Some(waiting)) = (&self.open, self.waiting.get_mut(&number)) else {
            return;
        };
        let line = Frame::Request(waiting.request.clone())
            .encode()
            .expect("its length was checked when it was taken");
        waiting.sent = Some(Instant::now());
        waiting.in_doubt = true;
        // A writer that is gone has stopped the link, and what was sent on it is dealt with there.
        let _ = open.out.send(line);
    }

    fn keep(&mut self, request: Request) -> Said {
        match self.spool.keep(request) {
            Ok(()) => Said::Spooled,
            Err(error) => Said::Failed(format!(
                "the hub cannot be reached and the place could not keep this: {error}"
            )),
        }
    }

    /// Say that this place is here. The answer names the processes to look for. This is made as it is
    /// sent and never sent again, since how the turns stand is true only now.
    fn beat(&mut self, place: &Place, dead: Vec<Process>, turns: Option<Turns>) {
        if let (Some(open), Some(_)) = (&mut self.open, &turns) {
            open.told.clone_from(&turns);
        }
        let number = self.enqueue(
            Request {
                v: PROTOCOL,
                id: 0,
                place: place.name.clone(),
                home: place.home.clone(),
                op_id: uuid::Uuid::new_v4().to_string(),
                spooled: false,
                said_at: None,
                op: Op::Presence { dead, turns },
            },
            Asker::Beat,
        );
        self.send(number);
        if let Some(open) = &mut self.open {
            open.beat_at = Instant::now();
        }
    }

    fn linked(&mut self, out: Sender<Vec<u8>>, stop: Stop, place: &Place) {
        self.open = Some(Open {
            out,
            stop,
            greeted: false,
            up: false,
            watching: false,
            beat_at: Instant::now(),
            told: None,
            dropped: None,
        });
        self.spool.try_again();
        self.beat(place, Vec::new(), None);
    }

    /// Send what may be sent now: the spool first, one at a time, and then everything else.
    fn go_on(&mut self, place: &Place) {
        let Some(open) = &mut self.open else { return };
        if !open.greeted {
            return;
        }
        let db = self.db.clone().unwrap_or_default();
        if let Some(first) = self.spool.next(&db) {
            if !self.waiting.values().any(|w| matches!(w.asker, Asker::Spool)) {
                let mut first = first.clone();
                // Taken, perhaps, before the place was given another name.
                first.place.clone_from(&place.name);
                first.home.clone_from(&place.home);
                let number = self.enqueue(first, Asker::Spool);
                self.send(number);
            }
            return;
        }
        if !open.up {
            open.up = true;
            self.fault = None;
            log(format_args!("place: linked to the hub, database {db}"));
            for kept in self.spool.kept(Some(&db)) {
                log(format_args!("place: kept, and not delivered: {kept:?}"));
            }
        }
        if !open.watching {
            open.watching = true;
            let (hub, after) = place.ticks.read();
            let watch = Frame::Signal(Signal::Watch { id: 0, after, hub });
            let _ = open.out.send(watch.encode().expect("a watch is short"));
        }
        let unsent: Vec<u64> = self
            .waiting
            .iter()
            .filter(|(_, w)| w.sent.is_none())
            .map(|(number, _)| *number)
            .collect();
        for number in unsent {
            self.send(number);
        }
    }

    fn overdue(&self, timing: &Timing) -> Option<String> {
        let open = self.open.as_ref().filter(|open| open.dropped.is_none())?;
        let limit = if open.greeted { timing.answer } else { timing.greet };
        self.waiting
            .values()
            .filter_map(|w| w.sent)
            .any(|sent| sent.elapsed() >= limit)
            .then(|| format!("no answer for {limit:?}"))
    }

    fn drop_link(&mut self, why: String) {
        if let Some(open) = &mut self.open {
            open.dropped = Some(why);
            open.stop.stop();
        }
    }

    /// There is no link. What was under way is spooled, kept for the next link, or given back: after
    /// a link that worked the next one is likely to, and after a failed attempt nobody knows.
    fn unlinked(&mut self, was_up: bool, why: &str) {
        self.open = None;
        if self.fault.as_deref() != Some(why) {
            log(format_args!("place: no link to the hub: {why}"));
        }
        self.fault = (!was_up).then(|| why.to_owned());
        for (number, mut waiting) in std::mem::take(&mut self.waiting) {
            let Asker::Agent(agent) = &waiting.asker else {
                continue;
            };
            if waiting.request.op.said().is_some() {
                let said = self.keep(waiting.request);
                let _ = agent.send(said);
            } else if was_up {
                waiting.sent = None;
                self.waiting.insert(number, waiting);
            } else {
                let _ = agent.send(Said::Failed(waiting.without_answer(why)));
            }
        }
    }
}

impl Waiting {
    fn without_answer(&self, why: &str) -> String {
        if self.in_doubt {
            format!("the hub cannot be reached, and this may have been done or not: {why}")
        } else {
            format!("the hub cannot be reached, so nothing was done: {why}")
        }
    }
}

/// An open connection to the hub.
struct Wire {
    from: Box<dyn Read + Send>,
    to: Box<dyn Write + Send>,
    stop: Stop,
    /// The last line a command wrote to stderr, once it has ended.
    complaint: Option<Receiver<String>>,
}

impl Wire {
    fn open(reach: &Reach) -> Result<Self> {
        match reach {
            Reach::Socket(path) => {
                let stream = UnixStream::connect(path)
                    .with_context(|| format!("no hub is running at {}; start one with `cv bus hub`", path.display()))?;
                Ok(Self {
                    from: Box::new(stream.try_clone()?),
                    to: Box::new(stream.try_clone()?),
                    stop: Stop::Socket(Arc::new(stream)),
                    complaint: None,
                })
            }
            Reach::Command(command) => {
                let (program, arguments) = command.split_first().context("an empty command")?;
                // Its own group, so that stopping it takes whatever it started (a ProxyCommand).
                let mut child = crate::env::command(program)
                    .args(arguments)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .with_context(|| format!("starting {}", program.to_string_lossy()))?;
                let (to, from) = (child.stdin.take(), child.stdout.take());
                let (say, complaint) = sync_channel(1);
                if let Some(stderr) = child.stderr.take() {
                    thread::Builder::new().spawn(move || {
                        let mut lines = Lines::new(stderr);
                        let mut last = String::new();
                        while let Ok(Some(line)) = lines.next_line() {
                            let line = String::from_utf8_lossy(&line).trim().to_owned();
                            if !line.is_empty() {
                                last = line;
                            }
                        }
                        let _ = say.send(last);
                    })?;
                }
                Ok(Self {
                    from: Box::new(from.context("no stdout")?),
                    to: Box::new(to.context("no stdin")?),
                    stop: Stop::Group(Arc::new(Mutex::new(Some(child)))),
                    complaint: Some(complaint),
                })
            }
        }
    }
}

/// Ends a connection from any thread, without waiting, as often as it is asked to.
#[derive(Clone)]
enum Stop {
    Socket(Arc<UnixStream>),
    Group(Arc<Mutex<Option<std::process::Child>>>),
}

impl Stop {
    fn stop(&self) {
        match self {
            Stop::Socket(stream) => {
                let _ = stream.shutdown(Shutdown::Both);
            }
            Stop::Group(child) => {
                let Some(mut child) = child.lock().unwrap().take() else {
                    return;
                };
                // SAFETY: the group's leader is not reaped yet, so its number is still its own.
                unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
                let _ = thread::Builder::new().spawn(move || child.wait());
            }
        }
    }
}

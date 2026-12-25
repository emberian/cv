//! Which agent is calling. Every `cv bus` call is a new process, so the caller is found from what
//! outlives it: the harness process above it, that harness's own session variable, and the names
//! joined from that process before. Where those leave a doubt the call is refused.
//!
//! The environment alone misleads: a Claude Code started by an Antigravity agent still carries the
//! outer `ANTIGRAVITY_CONVERSATION_ID`. So the process tree names the harness, and only that
//! harness's variables are read. Claude Code's sub-agents share all of that with their parent; the
//! `cv hook bus` hook tells them apart ([`super::calls`]).

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use cv_core::bus::joined::{self, Joined, Queued};
use cv_core::bus::{Actor, Conversation, Process};
use cv_core::ir::{Harness, SessionRef};
use cv_core::lanes::TurnWatch;

use super::calls::{self, Shell};
use crate::util::usage;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Sub-agents share the process and the session id of their parent.
    Claude,
    /// Each thread, sub-agent threads included, has its own `CODEX_THREAD_ID`.
    Codex,
    /// Each conversation has its own `ANTIGRAVITY_CONVERSATION_ID`.
    Antigravity,
    /// Its commands carry no session that cv knows of.
    Other,
}

/// Harness programs by file name. One that is missing here is refused with its pid, not mistaken
/// for the harness it was started from, unless that one is listed.
const HARNESSES: &[(&str, Kind)] = &[
    ("claude", Kind::Claude),
    ("codex", Kind::Codex),
    ("agy", Kind::Antigravity),
    ("devin", Kind::Other),
    ("grok", Kind::Other),
    ("opencode", Kind::Other),
    ("goose", Kind::Other),
    ("kimi", Kind::Other),
    ("qwen", Kind::Other),
];

/// Codex's default sandbox on macOS shows the harness process, and denies the boot id and sockets.
pub(super) const SANDBOXED: &str = "a sandbox keeps this command from the bus. For Codex, a person \
                                    runs this once: cv hooks install codex --bus. It lets the bus verbs, and nothing \
                                    else, run outside the sandbox when `cv bus` is the whole command";

/// Programs that only carry a command, and end with it.
const CARRIERS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "env", "timeout", "gtimeout", "nohup", "nice", "setsid",
    "time", "sudo",
];

/// One process above the caller, nearest first.
#[derive(Debug, Clone)]
struct Hop {
    pid: i64,
    parent: i64,
    program: PathBuf,
}

impl Hop {
    fn name(&self) -> String {
        self.program
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    fn harness(&self) -> Option<Kind> {
        // Older Claude Code installs run `…/claude/versions/2.1.300`.
        if self.program.parent().is_some_and(|p| p.ends_with("claude/versions")) {
            return Some(Kind::Claude);
        }
        let name = self.name();
        HARNESSES.iter().find(|(h, _)| *h == name).map(|(_, kind)| *kind)
    }
    fn is_carrier(&self) -> bool {
        CARRIERS.contains(&self.name().trim_start_matches('-'))
    }
}

/// The process a caller lives in, and what its harness says of the session.
#[derive(Debug, Clone)]
struct Found {
    pid: i64,
    kind: Kind,
    session: Option<String>,
}

type Vars<'a> = &'a dyn Fn(&str) -> Option<String>;

fn session_of(kind: Kind, pid: i64, in_chain: bool, var: Vars) -> Option<String> {
    let set = |name: &str| var(name).filter(|v| !v.is_empty());
    match kind {
        Kind::Claude => {
            // Another Claude's variables, inherited, are not this one's.
            let ours = match set("CLAUDE_PID") {
                Some(p) => p == pid.to_string(),
                None => in_chain,
            };
            set("CLAUDE_CODE_SESSION_ID")
                .filter(|_| ours)
                .map(|id| format!("claude:{id}"))
        }
        Kind::Codex => set("CODEX_THREAD_ID")
            .filter(|_| in_chain)
            .map(|id| format!("codex:{id}")),
        Kind::Antigravity => set("ANTIGRAVITY_CONVERSATION_ID")
            .filter(|_| in_chain)
            .map(|id| format!("antigravity:{id}")),
        Kind::Other => None,
    }
}

/// The caller's long-lived process. `recorded` says whether names were joined from a pid that is
/// not a known harness (`--pid`, a person's shell).
fn find(chain: &[Hop], pid: Option<i64>, recorded: &dyn Fn(i64) -> bool, var: Vars) -> Result<Found> {
    let claude_pid = var("CLAUDE_PID").and_then(|p| p.parse::<i64>().ok());
    let kind_of = |hop: &Hop| {
        hop.harness()
            .or_else(|| (Some(hop.pid) == claude_pid).then_some(Kind::Claude))
    };
    let nearest = chain.iter().position(|hop| kind_of(hop).is_some());
    if let Some(pid) = pid {
        let at = chain.iter().position(|hop| hop.pid == pid);
        if let (Some(at), Some(harness)) = (at, nearest) {
            if at < harness {
                return usage(format!(
                    "--pid {pid} is {}, which ends with this command; the harness is {} (pid {}), so leave --pid out",
                    chain[at].name(),
                    chain[harness].name(),
                    chain[harness].pid
                ));
            }
        }
        let hop = match at {
            Some(at) => chain[at].clone(),
            None => hop_of(pid).with_context(|| format!("--pid {pid} is not a running process"))?,
        };
        let kind = kind_of(&hop).unwrap_or(Kind::Other);
        let session = session_of(kind, pid, at.is_some() && at == nearest, var);
        return Ok(Found { pid, kind, session });
    }
    if let Some(at) = nearest {
        let hop = &chain[at];
        let kind = kind_of(hop).unwrap_or(Kind::Other);
        return Ok(Found {
            pid: hop.pid,
            kind,
            session: session_of(kind, hop.pid, true, var),
        });
    }
    let mut shell: Option<&Hop> = None;
    for hop in chain {
        if recorded(hop.pid) {
            return Ok(Found {
                pid: hop.pid,
                kind: Kind::Other,
                session: None,
            });
        }
        if !hop.is_carrier() {
            let typing = shell.map_or(String::new(), |shell| {
                format!(
                    "; if you are typing at {} (pid {1}), add --pid {1}",
                    shell.name(),
                    shell.pid
                )
            });
            return usage(format!(
                "cannot tell which agent is calling: this command runs under {} (pid {}), a program cv does not know. \
                 If that is your harness, add --pid {}{typing}",
                hop.name(),
                hop.pid,
                hop.pid
            ));
        }
        shell = Some(hop);
    }
    match (shell, claude_pid) {
        (Some(shell), _) if shell.parent > 1 => usage(format!(
            "cannot tell which agent is calling: no harness above this command, only {} (pid {1}). \
             At a terminal, add --pid {1} to be known by that shell",
            shell.name(),
            shell.pid
        )),
        (_, Some(pid)) if hop_of(pid).is_some() => usage(format!(
            "cannot tell which agent is calling: this command is detached from the program that started it. \
             If that was Claude Code (pid {pid}), add --pid {pid} --as <name>"
        )),
        _ => usage(
            "cannot tell which agent is calling: this command is detached from the program that started it. \
             Add --pid <the harness's process id>",
        ),
    }
}

/// The processes above this one, nearest first, as far as they can be read.
fn ancestors() -> Vec<Hop> {
    let mut chain: Vec<Hop> = Vec::new();
    let mut pid = std::os::unix::process::parent_id() as i64;
    while pid > 1 && chain.len() < 64 && !chain.iter().any(|h| h.pid == pid) {
        let Some(hop) = hop_of(pid) else { break };
        pid = hop.parent;
        chain.push(hop);
    }
    chain
}

#[cfg(target_os = "macos")]
fn hop_of(pid: i64) -> Option<Hop> {
    let pid32 = libc::c_int::try_from(pid).ok().filter(|p| *p > 0)?;
    // SAFETY: a zeroed `proc_bsdinfo` is a valid value, and the size passed is its own.
    let info = unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let read = libc::proc_pidinfo(
            pid32,
            libc::PROC_PIDTBSDINFO,
            0,
            (&raw mut info).cast::<libc::c_void>(),
            size,
        );
        (read == size).then_some(info)?
    };
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `path` is as long as the length passed.
    let len = unsafe { libc::proc_pidpath(pid32, path.as_mut_ptr().cast(), path.len() as u32) };
    let program = if len > 0 {
        PathBuf::from(String::from_utf8_lossy(&path[..len as usize]).into_owned())
    } else {
        // An updated harness may have deleted the file it runs from.
        let name: Vec<u8> = info.pbi_name.iter().map(|c| *c as u8).take_while(|c| *c != 0).collect();
        PathBuf::from(String::from_utf8_lossy(&name).into_owned())
    };
    Some(Hop {
        pid,
        parent: info.pbi_ppid as i64,
        program,
    })
}

#[cfg(target_os = "linux")]
fn hop_of(pid: i64) -> Option<Hop> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (head, rest) = stat.rsplit_once(") ")?;
    let parent = rest.split_whitespace().nth(1)?.parse().ok()?;
    let program = match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(path) => PathBuf::from(path.to_string_lossy().trim_end_matches(" (deleted)")),
        Err(_) => PathBuf::from(head.split_once('(')?.1),
    };
    Some(Hop { pid, parent, program })
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn hop_of(_pid: i64) -> Option<Hop> {
    None
}

/// One conversation, where it is certain which one is calling.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Known {
    session: Option<String>,
    /// A sub-agent's own id; `None` is the main conversation.
    agent: Option<String>,
}

impl Known {
    /// A sub-agent's id is its own. A main conversation is its session: `/clear` begins another in
    /// the same process.
    fn is(&self, joined: &Joined) -> bool {
        self.agent == joined.agent && (self.agent.is_some() || self.session == joined.session)
    }

    /// Why this caller may not use `name`, and what it can do.
    fn is_not(&self, name: &str, joined: &Joined) -> String {
        let other = joined
            .agent
            .as_deref()
            .or(joined.session.as_deref())
            .unwrap_or("unnamed");
        if self.agent.is_some() || joined.agent.is_some() {
            return format!("{name} is another agent ({other}), not you. Take a name of your own: {JOIN}");
        }
        format!(
            "{name} joined from this process as another conversation ({other}), and nothing shows that yours goes on \
             from it. If you are that agent, and your conversation only has a new id, take your name back: \
             cv bus join {name} --channel {} --resume. If not, take another name: {JOIN}",
            joined.actor.channel
        )
    }
}

/// The harness process that is calling, and the conversation in it.
pub(super) struct Caller {
    pub process: Process,
    pub session: Option<String>,
    kind: Kind,
    known: Option<Known>,
    /// The session's transcript, where it is known.
    transcript: Option<PathBuf>,
    /// When the caller is an Antigravity sub-agent, its parent conversation's transcript.
    parent_transcript: Option<PathBuf>,
    bus: PathBuf,
}

/// The part of a caller's flags that says who it is.
#[derive(clap::Args, Clone, Default)]
pub(crate) struct WhoArgs {
    /// Your name on the bus. Needed on every call when several agents share one harness process,
    /// as a Claude Code session and its sub-agents do.
    #[arg(long = "as", value_name = "NAME")]
    pub as_: Option<String>,
    /// The channel, when you joined more than one. While no hub has been reached, one that you joined at
    /// two hubs is written with the start of the hub database's id, as the refusal shows it: `1f3c9a2b:cv`.
    #[arg(long)]
    pub channel: Option<String>,
    /// The harness process, when cv cannot find it: a process that runs for as long as you do,
    /// never the shell a command runs in.
    #[arg(long)]
    pub pid: Option<i64>,
}

fn runs(pid: i64, started: i64) -> bool {
    cv_core::state::tables::proc_start_time_of(pid) == Some(started)
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Caller {
    pub fn find(pid: Option<i64>) -> Result<Self> {
        let bus = bus_dir()?;
        let started = |pid| cv_core::state::tables::proc_start_time_of(pid);
        let recorded = |pid: i64| started(pid).is_some_and(|s| joined::file(&bus, pid, s).exists());
        let var = |name: &str| cv_core::env::var(name).ok();
        let chain = ancestors();
        let found = find(&chain, pid, &recorded, &var)?;
        let Some(process) = cv_core::bus::place::process_of(found.pid) else {
            if started(found.pid).is_some() {
                bail!("{SANDBOXED}");
            }
            bail!("process {} has ended", found.pid);
        };
        let mut caller = Self {
            process,
            session: found.session,
            kind: found.kind,
            known: None,
            transcript: None,
            parent_transcript: None,
            bus,
        };
        caller.known = match caller.kind {
            Kind::Codex => caller.session.clone().map(|session| Known {
                session: Some(session),
                agent: None,
            }),
            Kind::Antigravity => caller.known_antigravity(),
            Kind::Claude => caller.known_claude(&chain)?,
            // A person's shell is that person. A harness that says nothing of its sessions is not
            // known to hold one agent.
            Kind::Other => hop_of(found.pid).is_some_and(|hop| hop.is_carrier()).then_some(Known {
                session: None,
                agent: None,
            }),
        };
        Ok(caller)
    }

    fn known_antigravity(&mut self) -> Option<Known> {
        let session = self.session.clone()?;
        let id = session.strip_prefix("antigravity:")?.to_owned();
        let app_override = cv_core::env::var_os("ANTIGRAVITY_APP_DATA_DIR")
            .or_else(|| cv_core::env::var_os("JETSKI_APP_DATA_DIR"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        if let Some((own, parent)) =
            cv_core::harness::antigravity::locate_live_transcript(&id, app_override.as_deref())
        {
            self.transcript = Some(own);
            if let Some((_, parent_transcript)) = parent {
                self.parent_transcript = Some(parent_transcript);
                return Some(Known {
                    session: Some(session),
                    agent: Some(id),
                });
            }
        }
        Some(Known {
            session: Some(session),
            agent: None,
        })
    }

    fn known_claude(&mut self, chain: &[Hop]) -> Result<Option<Known>> {
        let at = (self.process.pid, self.process.started);
        let below = chain.iter().position(|hop| hop.pid == self.process.pid);
        if let Some(shell) = below.filter(|at| *at > 0).and_then(|at| shell_of(chain[at - 1].pid)) {
            if let Some(call) = calls::take(&self.bus, at, &shell, now_ms(), &runs)? {
                self.transcript = Some(call.transcript);
                return Ok(Some(Known {
                    session: self.session.clone(),
                    agent: call.agent,
                }));
            }
        }
        // A sub-agent's transcript is created before its first command runs. A session resumed or
        // cleared in this process may have left sub-agents of the earlier one running.
        let one_session = self.read()?.iter().all(|other| other.session == self.session);
        let id = self.session.as_deref().and_then(|s| s.strip_prefix("claude:"));
        self.transcript = id.filter(|_| one_session).and_then(lone_claude);
        Ok(self.transcript.is_some().then(|| Known {
            session: self.session.clone(),
            agent: None,
        }))
    }

    /// The agent this call is from, at the hub whose database is `db`. A place that has not reached a hub
    /// yet names none, and then it must be the only one that the call can mean.
    pub fn who(&self, who: &WhoArgs, db: Option<&str>) -> Result<Joined> {
        let all = self.read()?;
        let at_hand = |me: &&Joined| db.is_none_or(|db| me.actor.db == db);
        let here: Vec<Joined> = all.iter().filter(at_hand).cloned().collect();
        if here.is_empty() && !all.is_empty() {
            return usage(format!("{ELSEWHERE}. First: {JOIN}"));
        }
        self.pick(here, who)
    }

    /// A record under an id that this conversation had before counts as its own. The transcripts are read
    /// only when the ids alone would refuse the call.
    fn pick(&self, mut here: Vec<Joined>, who: &WhoArgs) -> Result<Joined> {
        let refused = match pick(&here, who, self.known.as_ref()) {
            Ok(me) => return Ok(me),
            Err(refused) => refused,
        };
        let mut found = Vec::new();
        for (at, joined) in here.iter_mut().enumerate() {
            if self.goes_on_from(joined) {
                found.push((at, std::mem::replace(&mut joined.session, self.session.clone())));
            }
        }
        if found.is_empty() {
            return Err(refused);
        }
        let mut me = pick(&here, who, self.known.as_ref())?;
        // As it is on record: `Caller::adopt` changes that once the hub knows.
        if let Some((_, session)) = found.into_iter().find(|(at, _)| here[*at].actor == me.actor) {
            me.session = session;
        }
        Ok(me)
    }

    /// Whether `joined` was this main conversation under an earlier id.
    fn goes_on_from(&self, joined: &Joined) -> bool {
        let main = self.kind == Kind::Claude && self.known.as_ref().is_some_and(|known| known.agent.is_none());
        let before = joined.session.as_deref().and_then(|s| s.strip_prefix("claude:"));
        match (&self.transcript, before) {
            (Some(now), Some(before)) if main && joined.agent.is_none() && joined.session != self.session => {
                cv_core::lineage::claude_goes_on_from(now, before)
            }
            _ => false,
        }
    }

    /// Whether the record of `me` lags behind what this call shows: another session id, or no transcript to
    /// watch. A record without one, of an agent that was not known when it joined, may be a sub-agent's for
    /// whom its parent speaks, so a call that names it does not settle that.
    pub fn is_news_of(&self, me: &Joined, named: bool) -> bool {
        let speaks_for_itself = self.known.as_ref().is_some_and(|known| known.agent == me.agent);
        let certain = me.agent.is_some() || me.watch.is_some() || !named;
        speaks_for_itself && certain && (me.session != self.session || me.watch.is_none()) && self.watch().is_some()
    }

    /// Record `me` as this call shows it, once `ask` has put it to the hub, which must know the same run.
    pub fn adopt(&self, me: &mut Joined, ask: impl FnOnce() -> Result<Actor>) -> Result<()> {
        let now = joined::change(&self.bus, &self.file(), |all| {
            let Some(mine) = all.iter_mut().find(|other| other.actor == me.actor) else {
                return Ok(None);
            };
            let watch = self.watch();
            if ask()? == mine.actor {
                (mine.session, mine.watch) = (self.session.clone(), watch);
                mine.joined_at = now_ms(); // The place begins a new look at it.
            }
            Ok(Some(mine.clone()))
        })?;
        *me = now.unwrap_or_else(|| me.clone());
        Ok(())
    }

    fn file(&self) -> PathBuf {
        joined::file(&self.bus, self.process.pid, self.process.started)
    }

    fn read(&self) -> Result<Vec<Joined>> {
        joined::read(&self.file())
    }

    /// Record a join under a lock, so that two sub-agents cannot take one name at the same time.
    /// `ask` puts it to the hub. `resume` is the agent's word that it joined under this name before.
    pub fn join(
        &self,
        db: Option<&str>,
        channel: &str,
        name: &str,
        resume: bool,
        ask: impl FnOnce() -> Result<Actor>,
    ) -> Result<()> {
        joined::change(&self.bus, &self.file(), |all| {
            // A name at another hub is another agent, and that record is still good there.
            let same = |other: &Joined| {
                other.actor.channel == channel && other.actor.name == name && db.is_none_or(|db| db == other.actor.db)
            };
            if let Some(old) = all.iter().find(|other| same(other)) {
                let Some(known) = &self.known else {
                    return usage(format!(
                        "{name} was already joined from this {} at {}. If that was you, you are still joined: \
                         go on with --as {name}. If it was another agent, take another name",
                        self.whose(),
                        super::clock(old.joined_at)
                    ));
                };
                let by_its_word = resume && known.agent.is_none() && old.agent.is_none();
                if !(known.is(old) || by_its_word || self.goes_on_from(old)) {
                    return usage(known.is_not(name, old));
                }
            }
            let watch = self.watch();
            let actor = ask()?;
            // The same run still has the turn it queued for.
            let queued = all
                .iter()
                .find(|other| other.actor == actor)
                .and_then(|old| old.queued.clone());
            all.retain(|other| !(same(other) && other.actor.db == actor.db));
            all.push(Joined {
                actor,
                session: self.session.clone(),
                agent: self.agent().map(str::to_owned),
                joined_at: now_ms(),
                queued,
                watch,
            });
            Ok(())
        })?;
        for (file, pid, started) in joined::files(&self.bus) {
            if !runs(pid, started) {
                let _ = std::fs::remove_file(file);
            }
        }
        calls::drop_ended(&self.bus, &runs);
        Ok(())
    }

    /// The harness's id of the sub-agent that is calling.
    pub fn agent(&self) -> Option<&str> {
        self.known.as_ref()?.agent.as_deref()
    }

    /// The same as the hub is told it.
    pub fn conversation(&self) -> Conversation {
        match &self.known {
            Some(Known { agent: Some(id), .. }) => Conversation::Sub(id.clone()),
            Some(_) => Conversation::Main,
            None => Conversation::Unknown,
        }
    }

    /// What will show that this conversation has stopped. Not for one that is not known: a watch on
    /// another's transcript would tell of the other.
    fn watch(&self) -> Option<TurnWatch> {
        let known = self.known.as_ref()?;
        let transcript = self.transcript.clone()?;
        if self.kind == Kind::Antigravity {
            let parent = known
                .agent
                .as_ref()
                .zip(self.parent_transcript.clone())
                .map(|(agent, parent_path)| (agent.clone(), parent_path));
            return Some(TurnWatch::from_tail(Harness::Antigravity, transcript, parent));
        }
        let (harness, id) = self.session.as_deref()?.split_once(':')?;
        let harness = Harness::parse(harness)?;
        let Some(agent) = &known.agent else {
            return Some(TurnWatch::from_now(harness, transcript, None));
        };
        let adapter = cv_core::harness::rootless(harness)?;
        let parent = SessionRef::new(id, harness, transcript.clone());
        let own = adapter.agent_transcript(&parent, &adapter.agent_session_id(agent)?, None)?;
        Some(TurnWatch::from_now(harness, own, Some((agent.clone(), transcript))))
    }

    /// Whether every call must say `--as`.
    pub fn needs_name(&self) -> bool {
        self.known.is_none()
    }

    /// Known only because the session has started no sub-agent yet.
    pub fn is_lone_claude(&self) -> bool {
        self.kind == Kind::Claude && self.known.is_some() && !self.has_notes()
    }

    fn has_notes(&self) -> bool {
        calls::has_any(&self.bus, (self.process.pid, self.process.started))
    }

    pub fn is_claude(&self) -> bool {
        self.kind == Kind::Claude
    }

    fn whose(&self) -> &'static str {
        match self.kind {
            Kind::Claude => "Claude Code process",
            Kind::Codex => "Codex process",
            Kind::Antigravity => "Antigravity process",
            Kind::Other => "process",
        }
    }

    pub fn set_turn(&self, me: &Joined, queued: Queued) -> Result<()> {
        self.change(me, |all, at| all[at].queued = Some(queued))
    }

    /// Another call of the same agent may have begun a newer one, which stays.
    pub fn end_turn(&self, me: &Joined, turn: i64) -> Result<()> {
        self.change(me, |all, at| {
            all[at].queued.take_if(|queued| queued.turn == turn);
        })
    }

    /// The hub no longer knows this incarnation: the name must be joined again.
    pub fn forget(&self, me: &Joined) -> Result<()> {
        self.change(me, |all, at| {
            all.remove(at);
        })
    }

    fn change(&self, me: &Joined, edit: impl FnOnce(&mut Vec<Joined>, usize)) -> Result<()> {
        joined::change(&self.bus, &self.file(), |all| {
            if let Some(at) = all.iter().position(|other| other.actor == me.actor) {
                edit(all, at);
            }
            Ok(())
        })
    }
}

/// `cv hook bus`, before every shell command of Claude Code: note which agent runs it. Only a local
/// file is written, and nothing at all where no place has run.
pub(crate) fn hook(payload: &serde_json::Value) -> Result<()> {
    let bus = bus_dir()?;
    if !bus.join("place.sock").exists() || cv_core::env::frozen() {
        return Ok(());
    }
    let Some(claude) = ancestors().into_iter().find(|hop| hop.harness() == Some(Kind::Claude)) else {
        return Ok(());
    };
    let Some(started) = cv_core::state::tables::proc_start_time_of(claude.pid) else {
        return Ok(());
    };
    calls::note(&bus, (claude.pid, started), payload, now_ms())
}

/// Active `Joined` records for an Antigravity `conversation_id`, backfilling a missing `TurnWatch`
/// in place so sessions that joined before `TurnWatch` support gain live turn tracking immediately.
pub(crate) fn antigravity_joined_for_hook(
    conv_id: &str,
    transcript_hint: Option<&std::path::Path>,
) -> Result<Vec<Joined>> {
    if conv_id.is_empty() || cv_core::env::frozen() {
        return Ok(Vec::new());
    }
    let bus = bus_dir()?;
    if !bus.join("place.sock").exists() {
        return Ok(Vec::new());
    }
    let target_session = format!("antigravity:{conv_id}");
    let mut candidate_files: Vec<PathBuf> = Vec::new();
    if let Some(agy) = ancestors().into_iter().find(|hop| hop.harness() == Some(Kind::Antigravity)) {
        if let Some(started) = cv_core::state::tables::proc_start_time_of(agy.pid) {
            let f = joined::file(&bus, agy.pid, started);
            if f.exists() {
                candidate_files.push(f);
            }
        }
    }
    if candidate_files.is_empty() {
        for (file, pid, started) in joined::files(&bus) {
            if runs(pid, started) {
                candidate_files.push(file);
            }
        }
    }

    let mut out = Vec::new();
    let mut resolved_watch: Option<Option<(TurnWatch, Option<String>)>> = None;
    for file in candidate_files {
        let entries = joined::read(&file)?;
        let matching: Vec<&Joined> = entries
            .iter()
            .filter(|e| e.session.as_deref() == Some(target_session.as_str()))
            .collect();
        if matching.is_empty() {
            continue;
        }
        let needs_backfill = matching.iter().any(|e| e.watch.is_none());
        if needs_backfill {
            let watch_info = resolved_watch.get_or_insert_with(|| {
                let app_override = cv_core::env::var_os("ANTIGRAVITY_APP_DATA_DIR")
                    .or_else(|| cv_core::env::var_os("JETSKI_APP_DATA_DIR"))
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from);
                let located =
                    cv_core::harness::antigravity::locate_live_transcript(conv_id, app_override.as_deref())
                        .or_else(|| transcript_hint.filter(|p| p.is_file()).map(|p| (p.to_path_buf(), None)));
                let (own, parent) = located?;
                let sub_agent = parent.as_ref().map(|_| conv_id.to_owned());
                let parent_pair = parent.map(|(_, p_path)| (conv_id.to_owned(), p_path));
                Some((TurnWatch::from_tail(Harness::Antigravity, own, parent_pair), sub_agent))
            });
            if let Some((watch, sub_agent)) = watch_info.clone() {
                let updated = joined::change(&bus, &file, |all| {
                    let mut matched = Vec::new();
                    for entry in all.iter_mut() {
                        if entry.session.as_deref() == Some(target_session.as_str()) {
                            if entry.watch.is_none() {
                                entry.watch = Some(watch.clone());
                            }
                            if entry.agent.is_none() && sub_agent.is_some() {
                                entry.agent = sub_agent.clone();
                            }
                            matched.push(entry.clone());
                        }
                    }
                    Ok(matched)
                })?;
                out.extend(updated);
                continue;
            }
        }
        out.extend(matching.into_iter().cloned());
    }
    Ok(out)
}

pub(super) fn bus_dir() -> Result<PathBuf> {
    let home = cv_core::env::Env::current()
        .cv_home()
        .context("no home directory: set CLUSTERVISION_HOME")?;
    Ok(home.join("bus"))
}

const JOIN: &str = "cv bus join <name> \"<your goal>\" --channel <project>";

/// Why a record of an earlier join does not count.
pub(super) const ELSEWHERE: &str = "you joined the bus at another hub, and this machine's place is linked to a hub \
                                    with another database, where nobody knows you";

/// How much of a database's id tells it from another.
const DB_SHOWN: usize = 8;

/// Whether `me` joined `channel`, which is a name, or `<start of a database's id>:<name>`: no channel's name
/// has a colon.
fn is_in(me: &Joined, channel: &str) -> bool {
    match channel.split_once(':') {
        None => me.actor.channel == channel,
        Some((db, name)) => !db.is_empty() && me.actor.db.starts_with(db) && me.actor.channel == name,
    }
}

fn pick(joined: &[Joined], who: &WhoArgs, known: Option<&Known>) -> Result<Joined> {
    let in_channel = |me: &&Joined| who.channel.as_ref().is_none_or(|channel| is_in(me, channel));
    // A main conversation may speak for a sub-agent of its own process, to finish it when it has ended. No
    // one else may use another's name.
    let may = |me: &&Joined| known.is_none_or(|k| k.is(me) || (k.agent.is_none() && me.agent.is_some()));
    let names = |of: &[&Joined]| {
        let names: Vec<String> = of
            .iter()
            .map(|me| format!("{} (in {})", me.actor.name, me.actor.channel))
            .collect();
        names.join(", ")
    };
    let all: Vec<&Joined> = joined.iter().collect();
    if joined.is_empty() {
        return usage(format!("you have not joined the bus. First: {JOIN}"));
    }
    let candidates: Vec<&Joined> = match (&who.as_, known) {
        (Some(name), _) => {
            let (own, others): (Vec<&Joined>, Vec<&Joined>) = joined
                .iter()
                .filter(in_channel)
                .filter(|me| me.actor.name == *name)
                .partition(may);
            if let ([], [other, ..], Some(known)) = (own.as_slice(), others.as_slice(), known) {
                return usage(known.is_not(name, other));
            }
            own
        }
        (None, Some(known)) => joined.iter().filter(in_channel).filter(|me| known.is(me)).collect(),
        (None, None) => {
            return usage(format!(
                "cannot tell which agent is calling: several may share this process. \
                 Add --as <name>. Joined from here: {}. Not one of them? First: {JOIN}",
                names(&all)
            ))
        }
    };
    match (candidates.as_slice(), &who.as_) {
        ([me], _) => Ok((*me).clone()),
        ([], Some(name)) => usage(format!(
            "{name} has not joined from this process. Joined from here: {}. First: {JOIN}",
            names(&all)
        )),
        ([], None) => usage(format!(
            "you have not joined the bus, or not that channel. First: {JOIN}"
        )),
        ([first, rest @ ..], _) if rest.iter().any(|me| me.actor.db != first.actor.db) => {
            let each: Vec<String> = candidates
                .iter()
                .map(|me| {
                    let db: String = me.actor.db.chars().take(DB_SHOWN).collect();
                    let (name, channel) = (&me.actor.name, &me.actor.channel);
                    format!(
                        "{name}, joined {}: --channel {db}:{channel}",
                        super::clock(me.joined_at)
                    )
                })
                .collect();
            usage(format!(
                "you joined the bus at more than one hub, and this machine's place has not reached any since it \
                 started, so which one you mean is not known. Nothing was said. Add the one you mean, or try again \
                 when the hub is back:\n  {}",
                each.join("\n  ")
            ))
        }
        (some, Some(name)) => usage(format!(
            "{name} joined several channels: {}. Add --channel",
            names(some)
        )),
        (some, None) => usage(format!("you joined as {}. Add --as <name> or --channel", names(some))),
    }
}

/// The transcript of a Claude Code session that has started no sub-agent. `None` when it has, or when
/// its transcript is not found.
fn lone_claude(id: &str) -> Option<PathBuf> {
    use cv_core::Adapter;
    let mut found = None;
    for root in cv_core::harness::claude::Claude::detect().roots() {
        for project in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let project = project.path();
            if project.join(id).join("subagents").exists() {
                return None;
            }
            let transcript = project.join(format!("{id}.jsonl"));
            if found.is_none() && transcript.exists() {
                found = Some(transcript);
            }
        }
    }
    found
}

/// The shell a harness started, with its command line.
fn shell_of(pid: i64) -> Option<Shell> {
    let started = cv_core::state::tables::proc_start_time_of(pid)?;
    Some(Shell {
        pid,
        started,
        started_at: started_at_ms(started)?,
        command_line: command_line(pid)?,
    })
}

#[cfg(target_os = "macos")]
fn started_at_ms(started: i64) -> Option<i64> {
    // Rounded up, so that a hook that ended in the same millisecond is still before it.
    Some(started / 1000 + 1)
}

#[cfg(target_os = "macos")]
fn command_line(pid: i64) -> Option<String> {
    let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, libc::c_int::try_from(pid).ok()?];
    let mut bytes = vec![0u8; 1 << 20];
    let mut len = bytes.len();
    // SAFETY: `name` has three entries, and `bytes`/`len` describe a live buffer.
    let failed = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if failed != 0 || len < 4 {
        return None;
    }
    // The argument count, the program's path, zeros, then the arguments, each ended by a zero.
    let count = u32::from_ne_bytes(bytes[..4].try_into().ok()?) as usize;
    let rest = &bytes[4..len];
    let path_end = rest.iter().position(|b| *b == 0)?;
    let start = path_end + rest[path_end..].iter().position(|b| *b != 0)?;
    let args: Vec<_> = rest[start..]
        .split(|b| *b == 0)
        .take(count)
        .map(String::from_utf8_lossy)
        .collect();
    Some(args.join(" "))
}

#[cfg(target_os = "linux")]
fn started_at_ms(started: i64) -> Option<i64> {
    // `started` counts clock ticks since boot, and `/proc/uptime` hundredths of a second.
    let uptime: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    // SAFETY: only reads a system constant.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let ago = uptime - started as f64 / ticks;
    Some(now_ms() - (ago * 1000.0) as i64 + 20)
}

#[cfg(target_os = "linux")]
fn command_line(pid: i64) -> Option<String> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    Some(String::from_utf8_lossy(&bytes).replace('\0', " "))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn started_at_ms(_started: i64) -> Option<i64> {
    None
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn command_line(_pid: i64) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop(pid: i64, parent: i64, program: &str) -> Hop {
        Hop {
            pid,
            parent,
            program: program.into(),
        }
    }
    fn vars(set: &'static [(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        move |name| set.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }
    fn me(name: &str, channel: &str, session: Option<&str>) -> Joined {
        Joined {
            actor: Actor {
                db: "db".into(),
                channel: channel.into(),
                name: name.into(),
                incarnation: 1,
            },
            session: session.map(Into::into),
            agent: None,
            joined_at: 0,
            queued: None,
            watch: None,
        }
    }
    fn who(as_: Option<&str>, channel: Option<&str>) -> WhoArgs {
        WhoArgs {
            as_: as_.map(Into::into),
            channel: channel.map(Into::into),
            pid: None,
        }
    }

    /// Seen on ember's Mac: Claude Code started by an Antigravity agent, whose variables it inherits.
    #[test]
    fn the_nearest_harness_wins_and_only_its_variables_count() {
        let chain = [
            hop(9, 8, "/bin/bash"),
            hop(8, 7, "/bin/zsh"),
            hop(7, 3, "/x/claude.app/Contents/MacOS/claude"),
            hop(3, 2, "/x/bin/agy"),
        ];
        let env = vars(&[
            ("ANTIGRAVITY_CONVERSATION_ID", "outer"),
            ("CLAUDE_PID", "7"),
            ("CLAUDE_CODE_SESSION_ID", "inner"),
        ]);
        let found = find(&chain, None, &|_| false, &env).unwrap();
        assert_eq!((found.pid, found.session.as_deref()), (7, Some("claude:inner")));

        // The other way round: Codex under Claude Code.
        let chain = [
            hop(9, 8, "/bin/zsh"),
            hop(8, 7, "/x/codex"),
            hop(7, 1, "/x/claude/versions/2.1.300"),
        ];
        let env = vars(&[
            ("CLAUDE_PID", "7"),
            ("CLAUDE_CODE_SESSION_ID", "outer"),
            ("CODEX_THREAD_ID", "t"),
        ]);
        let found = find(&chain, None, &|_| false, &env).unwrap();
        assert_eq!((found.pid, found.session.as_deref()), (8, Some("codex:t")));

        // A Claude Code that set none of its own: the outer one's session is not this one's.
        let chain = [hop(9, 8, "/bin/zsh"), hop(8, 7, "/x/claude"), hop(7, 1, "/x/claude")];
        let found = find(&chain, None, &|_| false, &env).unwrap();
        assert_eq!((found.pid, found.session), (8, None));
    }

    #[test]
    fn a_shell_or_an_unknown_program_is_refused_with_the_flag_that_fixes_it() {
        let env = vars(&[]);
        let refused = |chain: &[Hop], pid| find(chain, pid, &|_| false, &env).unwrap_err().to_string();

        let unknown = [hop(9, 8, "/bin/zsh"), hop(8, 7, "/x/newharness"), hop(7, 1, "/bin/zsh")];
        assert!(refused(&unknown, None).contains("--pid 8"));
        assert_eq!(find(&unknown, Some(8), &|_| false, &env).unwrap().pid, 8);

        // macOS does not let `login`, which is root's, be read: the chain ends at the shell.
        let terminal = [hop(9, 8, "/bin/zsh")];
        assert!(
            refused(&terminal, None).contains("--pid 9"),
            "{}",
            refused(&terminal, None)
        );
        assert_eq!(find(&terminal, None, &|p| p == 9, &env).unwrap().pid, 9);

        let detached = [hop(9, 1, "/bin/zsh")];
        assert!(refused(&detached, None).contains("detached"));

        // The shell of one command is never taken for the harness, even when asked to.
        let harness = [hop(9, 8, "/bin/zsh"), hop(8, 1, "/x/claude")];
        assert!(refused(&harness, Some(9)).contains("leave --pid out"));

        // A harness started from a recorded shell is not that person.
        let nested = [hop(9, 8, "/bin/zsh"), hop(8, 7, "/x/newharness"), hop(7, 6, "/bin/zsh")];
        assert!(find(&nested, None, &|p| p == 7, &env).is_err());
    }

    fn known(session: &str, agent: Option<&str>) -> Known {
        Known {
            session: Some(session.into()),
            agent: agent.map(Into::into),
        }
    }

    #[test]
    fn agents_sharing_a_process_are_told_apart_or_must_say_who_they_are() {
        let s = Some("claude:s");
        let sub = |name: &str, id: &str| Joined {
            agent: Some(id.into()),
            ..me(name, "cv", s)
        };
        let joined = [me("root", "cv", s), sub("verbs", "a1"), sub("rules", "a2")];
        let name = |joined: &[Joined], w: &WhoArgs, known: Option<&Known>| match pick(joined, w, known) {
            Ok(me) => me.actor.name,
            Err(e) => format!("no: {e}"),
        };
        let nobody = who(None, None);

        // Without the hook: one name joined, but the caller may be a sub-agent that never did.
        assert!(name(&joined[..1], &nobody, None).contains("Add --as"));
        assert_eq!(name(&joined, &who(Some("verbs"), None), None), "verbs");
        assert!(name(&joined, &who(Some("nobody"), None), None).contains("has not joined"));

        // With it, each is itself without saying so.
        let (root, a1, a3) = (
            known("claude:s", None),
            known("claude:s", Some("a1")),
            known("claude:s", Some("a3")),
        );
        assert_eq!(name(&joined, &nobody, Some(&root)), "root");
        assert_eq!(name(&joined, &nobody, Some(&a1)), "verbs");
        assert!(name(&joined, &nobody, Some(&a3)).contains("you have not joined"));
        // No sub-agent speaks for another. The main conversation may, to finish one that has ended.
        assert!(name(&joined, &who(Some("rules"), None), Some(&a1)).contains("another agent (a2)"));
        assert!(name(&joined, &who(Some("root"), None), Some(&a1)).contains("not you"));
        assert_eq!(name(&joined, &who(Some("rules"), None), Some(&root)), "rules");
        // `/clear` began another conversation in the same process.
        assert!(name(&joined, &nobody, Some(&known("claude:t", None))).contains("you have not joined"));

        // Two Codex threads in one app-server process.
        let threads = [me("a", "cv", Some("codex:1")), me("b", "cv", Some("codex:2"))];
        let second = known("codex:2", None);
        assert_eq!(name(&threads, &nobody, Some(&second)), "b");
        assert!(name(&threads, &who(Some("a"), None), Some(&second)).contains("codex:1"));
        // The same word from both sides, and it names the way back.
        let again = second.is_not("a", &threads[0]);
        assert!(again.contains("cv bus join a --channel cv --resume"), "{again}");
        assert!(name(&threads, &who(Some("a"), None), Some(&second)).contains(&again));

        let twice = [me("root", "cv", s), me("root", "sig", s)];
        assert!(name(&twice, &nobody, Some(&root)).contains("--channel"));
        assert_eq!(
            pick(&twice, &who(None, Some("sig")), Some(&root))
                .unwrap()
                .actor
                .channel,
            "sig"
        );
    }

    /// ember prunes a long conversation in place: the process stays, and the session has a new id.
    #[test]
    fn a_pruned_conversation_is_still_the_agent_it_was() {
        let dir = std::env::temp_dir().join(format!("cv-bus-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let message = |n: u32| format!("{{\"type\":\"user\",\"uuid\":\"{n:036}\"}}\n");
        let from =
            |id: &str| format!("{{\"type\":\"derived-from\",\"sessions\":[{{\"id\":\"{id}\",\"via\":\"resume\"}}]}}\n");
        for (id, text) in [
            ("s", message(1) + &message(2)),
            ("pruned", message(2) + &from("s")),
            ("cleared", message(3)),
        ] {
            std::fs::write(dir.join(format!("{id}.jsonl")), text).unwrap();
        }
        let caller = |session: &str, agent: Option<&str>| Caller {
            process: cv_core::bus::place::process_of(std::process::id().into()).unwrap(),
            session: Some(format!("claude:{session}")),
            kind: Kind::Claude,
            known: Some(known(&format!("claude:{session}"), agent)),
            transcript: Some(dir.join(format!("{session}.jsonl"))),
            parent_transcript: None,
            bus: dir.clone(),
        };
        let sub = Joined {
            agent: Some("a1".into()),
            ..me("sub", "cv", Some("claude:s"))
        };
        let first = me("root", "cv", Some("claude:s"));
        joined::change(&dir, &caller("s", None).file(), |all| {
            *all = vec![first.clone(), sub];
            Ok(())
        })
        .unwrap();
        let as_root = who(Some("root"), None);
        let join = |caller: &Caller, resume| {
            caller
                .join(Some("db"), "cv", "root", resume, || Ok(first.actor.clone()))
                .map_err(|e| e.to_string())
        };
        for (other, agent, way_back) in [("cleared", None, true), ("pruned", Some("a1"), false)] {
            let other = caller(other, agent);
            let refused = other.who(&as_root, Some("db")).unwrap_err().to_string();
            assert_eq!(refused.contains("--resume"), way_back, "{refused}");
            assert_eq!(join(&other, false).unwrap_err(), refused, "both say the same");
        }
        assert!(
            join(&caller("pruned", Some("a1")), true).is_err(),
            "a sub-agent's word does not do"
        );

        let pruned = caller("pruned", None);
        assert_eq!(pruned.who(&who(None, None), Some("db")).unwrap().actor, first.actor);
        let mut found = pruned.who(&as_root, Some("db")).unwrap();
        assert_eq!(found, first);
        // Nothing told what it was when it joined, so a call that names it may be its parent's.
        assert!(!pruned.is_news_of(&found, true) && pruned.is_news_of(&found, false));
        pruned.adopt(&mut found, || bail!("no hub")).unwrap_err();
        assert_eq!(pruned.read().unwrap()[0], first, "it is asked again the next time");
        pruned.adopt(&mut found, || Ok(first.actor.clone())).unwrap();
        assert_eq!((&found.session, &found.actor), (&pruned.session, &first.actor));
        assert_eq!(found.watch.as_ref().unwrap().transcript, dir.join("pruned.jsonl"));
        assert_eq!(pruned.read().unwrap()[0], found);
        assert!(!pruned.is_news_of(&found, false));
        // By its word alone, where nothing shows it.
        join(&caller("cleared", None), true).unwrap();
        assert_eq!(pruned.read().unwrap()[1].session.as_deref(), Some("claude:cleared"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Nothing says at which hub the caller is while the place has not reached one.
    #[test]
    fn a_caller_without_a_hub_is_known_or_refused_but_never_guessed() {
        let at = |db: &str, name: &str, channel: &str, session: &str, joined_at| {
            let mut joined = me(name, channel, Some(session));
            joined.actor.db = db.into();
            Joined { joined_at, ..joined }
        };
        let bus = std::env::temp_dir().join(format!("cv-bus-{}", uuid::Uuid::new_v4()));
        let s = "claude:s";
        let caller = Caller {
            process: Process {
                pid: 1,
                started: 1,
                boot: "b".into(),
            },
            session: Some(s.into()),
            kind: Kind::Claude,
            known: Some(known(s, None)),
            transcript: None,
            parent_transcript: None,
            bus: bus.clone(),
        };
        let all = vec![
            at("first-database", "ann", "cv", s, 1),
            at("other-database", "ann", "cv", s, 3),
            at("first-database", "ann", "lean", s, 1),
            // The latest of all, and another conversation of the same process.
            at("third-database", "ann", "sig", "claude:t", 9),
        ];
        joined::change(&bus, &caller.file(), |joined| {
            *joined = all;
            Ok(())
        })
        .unwrap();
        let db = |channel, db| match caller.who(&who(Some("ann"), channel), db) {
            Ok(me) => me.actor.db,
            Err(e) => format!("no: {e}"),
        };
        assert_eq!(db(Some("cv"), Some("first-database")), "first-database");
        assert_eq!(db(Some("lean"), None), "first-database");
        let refused = db(Some("cv"), None);
        for named in ["--channel first-da:cv", "--channel other-da:cv"] {
            assert!(refused.contains(named), "{refused}");
        }
        assert!(!refused.contains("third"), "{refused}");
        assert_eq!(db(Some("first-da:cv"), None), "first-database");
        assert_eq!(db(Some("other-da:cv"), Some("other-database")), "other-database");
        assert!(db(Some("sig"), None).contains("--resume"));
        std::fs::remove_dir_all(&bus).unwrap();
    }

    #[test]
    fn a_running_command_line_can_be_read() {
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 5 # it's \"cv bus wait\""])
            .spawn()
            .unwrap();
        // Linux shows a process that is just starting its program with an empty command line.
        let began = std::time::Instant::now();
        let mut read = shell_of(child.id() as i64);
        while read.as_ref().is_none_or(|shell| shell.command_line.is_empty()) && began.elapsed().as_secs() < 5 {
            read = shell_of(child.id() as i64);
        }
        let _ = child.kill();
        let _ = child.wait();
        let shell = read.expect("a child of this process can be read");
        assert!(shell.command_line.contains("it's \"cv bus wait\""), "{shell:?}");
        assert!((now_ms() - shell.started_at).abs() < 5_000, "{shell:?}");
    }

    #[test]
    fn this_process_is_found_by_walking_up() {
        let own = hop_of(std::process::id() as i64).expect("this process can be read");
        assert_eq!(own.parent, std::os::unix::process::parent_id() as i64);
        assert!(own.program.is_absolute());
        assert_eq!(ancestors().first().map(|h| h.pid), Some(own.parent));
    }
}

//! Which agent is calling. Every `cv bus` call is a new process, so the caller is found from what
//! outlives it: the harness process above it, that harness's own session variable, and the names
//! joined from that process before. Where those leave a doubt the call is refused.
//!
//! The environment alone misleads: a Claude Code started by an Antigravity agent still carries the
//! outer `ANTIGRAVITY_CONVERSATION_ID`. So the process tree names the harness, and only that
//! harness's variables are read.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use cv_core::bus::{Actor, Process};
use serde::{Deserialize, Serialize};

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
pub(super) const SANDBOXED: &str = "a sandbox keeps this command from the bus. Run cv bus outside it: \
                                    in Codex, ask for the command to run without the sandbox";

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

/// A lock this agent is queued for. `wait` asks for it again, which keeps its turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Queued {
    pub resources: Vec<String>,
    pub ttl_ms: i64,
    pub intent: Option<String>,
}

/// A name joined from a process on this machine, so later calls need not repeat it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Me {
    pub actor: Actor,
    pub session: Option<String>,
    pub joined_at: i64,
    pub queued: Option<Queued>,
}

/// The harness process that is calling, and the names joined from it.
pub(super) struct Caller {
    pub process: Process,
    pub session: Option<String>,
    kind: Kind,
    dir: PathBuf,
}

/// The part of a caller's flags that says who it is.
#[derive(clap::Args, Clone, Default)]
pub(crate) struct WhoArgs {
    /// Your name on the bus. Needed on every call when several agents share one harness process,
    /// as a Claude Code session and its sub-agents do.
    #[arg(long = "as", value_name = "NAME")]
    pub as_: Option<String>,
    /// The channel, when you joined more than one.
    #[arg(long)]
    pub channel: Option<String>,
    /// The harness process, when cv cannot find it: a process that runs for as long as you do,
    /// never the shell a command runs in.
    #[arg(long)]
    pub pid: Option<i64>,
}

impl Caller {
    pub fn find(pid: Option<i64>) -> Result<Self> {
        let dir = bus_dir()?.join("agents");
        let started = |pid| cv_core::state::tables::proc_start_time_of(pid);
        let file = |pid: i64, started: i64| dir.join(format!("{pid}-{started}.json"));
        let recorded = |pid: i64| started(pid).is_some_and(|s| file(pid, s).exists());
        let var = |name: &str| cv_core::env::var(name).ok();
        let found = find(&ancestors(), pid, &recorded, &var)?;
        let Some(process) = cv_core::bus::place::process_of(found.pid) else {
            if started(found.pid).is_some() {
                bail!("{SANDBOXED}");
            }
            bail!("process {} has ended", found.pid);
        };
        Ok(Self {
            process,
            session: found.session,
            kind: found.kind,
            dir,
        })
    }

    /// Whether everything called from this process with this session is one agent. `false` also when
    /// that cannot be shown.
    fn is_sole(&self, joined: &[Me]) -> bool {
        match (self.kind, &self.session) {
            (Kind::Codex | Kind::Antigravity, Some(_)) => true,
            // A sub-agent's transcript is created before its first command runs. A session resumed
            // or cleared in this process may have left sub-agents of the earlier one running.
            (Kind::Claude, Some(session)) => {
                joined.iter().all(|me| me.session.as_ref() == Some(session))
                    && session.strip_prefix("claude:").is_some_and(claude_has_one_agent)
            }
            // A person's shell, or a harness that says nothing of its sessions.
            _ => self.kind == Kind::Other && joined.len() == 1 && self.is_shell(),
        }
    }

    fn is_shell(&self) -> bool {
        hop_of(self.process.pid).is_some_and(|hop| hop.is_carrier())
    }

    /// The agent this call is from.
    pub fn who(&self, who: &WhoArgs) -> Result<Me> {
        let joined = self.read()?;
        pick(&joined, who, self.session.as_deref(), self.is_sole(&joined))
    }

    fn file(&self) -> PathBuf {
        self.dir
            .join(format!("{}-{}.json", self.process.pid, self.process.started))
    }

    fn read(&self) -> Result<Vec<Me>> {
        read_joined(&self.file())
    }

    /// Record a join under a lock, so that two sub-agents cannot take one name at the same time.
    /// `ask` puts it to the hub.
    pub fn join(&self, channel: &str, name: &str, ask: impl FnOnce() -> Result<(Actor, i64)>) -> Result<Me> {
        let _lock = self.lock()?;
        let mut joined = self.read()?;
        let same = |me: &Me| me.actor.channel == channel && me.actor.name == name;
        if let Some(old) = joined.iter().find(|me| same(me)) {
            if !(self.is_sole(&joined) && old.session == self.session) {
                return usage(format!(
                    "{name} was already joined from this {} at {}. If that was you, you are still joined: \
                     go on with --as {name}. If it was another agent, take another name",
                    self.whose(),
                    super::clock(old.joined_at)
                ));
            }
        }
        let (actor, joined_at) = ask()?;
        joined.retain(|me| !same(me));
        let me = Me {
            actor,
            session: self.session.clone(),
            joined_at,
            queued: None,
        };
        joined.push(me.clone());
        self.write(&joined)?;
        self.drop_ended();
        Ok(me)
    }

    /// Whether calls after this one need `--as`.
    pub fn needs_name(&self) -> Result<bool> {
        Ok(!self.is_sole(&self.read()?))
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

    pub fn set_queued(&self, me: &Me, queued: Option<Queued>) -> Result<()> {
        self.change(me, |joined, at| joined[at].queued = queued)
    }

    /// The hub no longer knows this incarnation: the name must be joined again.
    pub fn forget(&self, me: &Me) -> Result<()> {
        self.change(me, |joined, at| {
            joined.remove(at);
        })
    }

    fn change(&self, me: &Me, edit: impl FnOnce(&mut Vec<Me>, usize)) -> Result<()> {
        let _lock = self.lock()?;
        let mut joined = self.read()?;
        let Some(at) = joined.iter().position(|m| m.actor == me.actor) else {
            return Ok(());
        };
        edit(&mut joined, at);
        self.write(&joined)
    }

    fn lock(&self) -> Result<File> {
        std::fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        let file = File::create(self.dir.join("lock"))?;
        file.lock()?;
        Ok(file)
    }

    fn write(&self, joined: &[Me]) -> Result<()> {
        let bytes = serde_json::to_vec(joined)?;
        cv_core::publish::publish_reader(&self.file(), "bus", &bytes[..], cv_core::publish::Claim::Replace)
    }

    /// Remove the files of processes that have ended.
    fn drop_ended(&self) {
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|n| n.split_once('-'))
                .and_then(|(pid, started)| Some((pid.parse::<i64>().ok()?, started.parse::<i64>().ok()?)));
            if let Some((pid, started)) = id {
                if cv_core::state::tables::proc_start_time_of(pid) != Some(started) {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

pub(super) fn bus_dir() -> Result<PathBuf> {
    let home = cv_core::env::Env::current()
        .cv_home()
        .context("no home directory: set CLUSTERVISION_HOME")?;
    Ok(home.join("bus"))
}

fn read_joined(file: &Path) -> Result<Vec<Me>> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

fn pick(joined: &[Me], who: &WhoArgs, session: Option<&str>, sole: bool) -> Result<Me> {
    let in_channel = |me: &&Me| who.channel.as_ref().is_none_or(|c| *c == me.actor.channel);
    let names = || {
        let names: Vec<String> = joined
            .iter()
            .map(|me| format!("{} (in {})", me.actor.name, me.actor.channel))
            .collect();
        names.join(", ")
    };
    const JOIN: &str = "cv bus join <name> \"<your goal>\" --channel <project>";
    if joined.is_empty() {
        return usage(format!("you have not joined the bus. First: {JOIN}"));
    }
    let candidates: Vec<&Me> = match &who.as_ {
        Some(name) => joined
            .iter()
            .filter(in_channel)
            .filter(|me| me.actor.name == *name)
            .collect(),
        None if sole => joined
            .iter()
            .filter(in_channel)
            .filter(|me| me.session.as_deref() == session)
            .collect(),
        None => {
            return usage(format!(
                "cannot tell which agent is calling: several may share this process. \
                 Add --as <name>. Joined from here: {}. Not one of them? First: {JOIN}",
                names()
            ))
        }
    };
    match (candidates.as_slice(), &who.as_) {
        // Where every agent has a session of its own, a name belongs to the one that joined it.
        ([me], Some(name)) if sole && me.session.as_deref() != session => usage(format!(
            "{name} is {}, not this session. Take a name of your own: {JOIN}",
            me.session.as_deref().unwrap_or("another agent")
        )),
        ([me], _) => Ok((*me).clone()),
        ([], Some(name)) => usage(format!(
            "{name} has not joined from this process. Joined from here: {}. First: {JOIN}",
            names()
        )),
        ([], None) => usage(format!("you have not joined that channel. First: {JOIN}")),
        (_, Some(name)) => usage(format!("{name} joined several channels: {}. Add --channel", names())),
        (_, None) => usage(format!("you joined as {}. Add --as <name> or --channel", names())),
    }
}

/// Whether a Claude Code session has started no sub-agent. `false` when its transcript is not found.
fn claude_has_one_agent(id: &str) -> bool {
    use cv_core::Adapter;
    let mut found = false;
    for root in cv_core::harness::claude::Claude::detect().roots() {
        for project in std::fs::read_dir(root).into_iter().flatten().flatten() {
            let project = project.path();
            if project.join(id).join("subagents").exists() {
                return false;
            }
            found |= project.join(format!("{id}.jsonl")).exists();
        }
    }
    found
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
    fn me(name: &str, channel: &str, session: Option<&str>) -> Me {
        Me {
            actor: Actor {
                channel: channel.into(),
                name: name.into(),
                incarnation: 1,
            },
            session: session.map(Into::into),
            joined_at: 0,
            queued: None,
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

    #[test]
    fn agents_sharing_a_process_must_say_who_they_are() {
        let s = Some("claude:s");
        let joined = [me("root", "cv", s), me("verbs", "cv", s)];
        let refused =
            |joined: &[Me], w: &WhoArgs, session, sole| pick(joined, w, session, sole).unwrap_err().to_string();

        // One name joined, but the caller may be a sub-agent that never did.
        assert!(refused(&joined[..1], &who(None, None), s, false).contains("--as"));
        assert_eq!(
            pick(&joined, &who(Some("verbs"), None), s, false).unwrap().actor.name,
            "verbs"
        );
        assert_eq!(
            pick(&joined[..1], &who(None, None), s, true).unwrap().actor.name,
            "root"
        );
        assert!(refused(&joined, &who(Some("nobody"), None), s, false).contains("has not joined"));

        // Two Codex threads in one app-server process.
        let threads = [me("a", "cv", Some("codex:1")), me("b", "cv", Some("codex:2"))];
        assert_eq!(
            pick(&threads, &who(None, None), Some("codex:2"), true)
                .unwrap()
                .actor
                .name,
            "b"
        );
        assert!(refused(&threads, &who(Some("a"), None), Some("codex:2"), true).contains("codex:1"));

        let twice = [me("root", "cv", s), me("root", "sig", s)];
        assert!(refused(&twice, &who(None, None), s, true).contains("--channel"));
        assert_eq!(
            pick(&twice, &who(None, Some("sig")), s, true).unwrap().actor.channel,
            "sig"
        );
    }

    #[test]
    fn this_process_is_found_by_walking_up() {
        let own = hop_of(std::process::id() as i64).expect("this process can be read");
        assert_eq!(own.parent, std::os::unix::process::parent_id() as i64);
        assert!(own.program.is_absolute());
        assert_eq!(ancestors().first().map(|h| h.pid), Some(own.parent));
    }
}

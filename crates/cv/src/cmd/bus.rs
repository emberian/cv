//! `cv bus` — agents on several machines: who is here, what they say, what they hold. The rules are
//! the hub's (`cv_core::bus`); this file says who is calling ([`caller`]), asks, and prints.
//!
//! Exit codes: 0 done, 1 it broke, 2 the call was wrong, 3 not yet (queued, or the time ran out),
//! 4 the answer is no, 5 an agent waited for has stopped: it has not finished, and can be resumed.

mod caller;
mod calls;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use cv_core::bus::client::{Answer, Client, Kept, NoAnswer};
use cv_core::bus::*;
use cv_core::ir::truncate;
use cv_core::sanitize::{sanitize_line, strip_ansi_into};
use serde_json::{json, Value};

use caller::Caller;
pub(crate) use caller::{hook, WhoArgs};
use cv_core::bus::joined::{Joined, Queued};

use crate::util::{fmt_duration, parse_for, usage, UsageError};

/// Claude Code gives a command two minutes unless told otherwise, and a place that has lost the hub
/// takes up to 20 seconds to say so.
const WAIT: &str = "90s";
/// An expiring lease applies no change on the hub, so a waiter also asks again this often.
const ASK_AGAIN: Duration = Duration::from_secs(5);
/// Harnesses cut long output. Mail past this is left unread for the next call, never cut.
const MAIL_BYTES: usize = 24_000;
/// A status or a question older than this is pointed out.
const STALE_MS: i64 = 15 * 60_000;

/// Between two machines' clocks this much is nothing. More, and the message was spooled, or a clock is
/// wrong: the reader is told when it was said.
const SAID_APART_MS: i64 = 10_000;

const NOT_YET: i32 = 3;
const NO: i32 = 4;
const STOPPED: i32 = 5;

#[derive(Subcommand)]
pub(crate) enum BusCmd {
    /// Who is alive where, what each is doing, who holds what, which questions are open.
    Overview {
        /// Only this channel.
        #[arg(long)]
        channel: Option<String>,
        /// List finished and ended agents in full too, also those that ended over a day ago.
        #[arg(long)]
        all: bool,
        /// Print every text whole.
        #[arg(long)]
        wide: bool,
        #[arg(long)]
        json: bool,
    },
    /// Take a name in a channel: `cv bus join parser "make the parser stream" --channel cv`.
    Join {
        /// Your name, unique in the channel.
        name: String,
        /// What you are here to do.
        goal: Option<String>,
        /// One channel for each project. Agents see only the channel they joined.
        #[arg(long)]
        channel: String,
        /// The harness process, when cv cannot find it: a process that runs for as long as you do,
        /// never the shell a command runs in.
        #[arg(long)]
        pid: Option<i64>,
        /// Take your own name back, with its mail and locks: you joined under it from this process, and
        /// your conversation has a new id since. cv sees that by itself after a prune, a compaction or a
        /// fork, and asks for your word only where nothing shows it.
        #[arg(long)]
        resume: bool,
        #[arg(long)]
        json: bool,
    },
    /// Tell one agent, or `all`: `cv bus say rules "store.rs is yours"`.
    Say {
        /// An agent's name, or `all`.
        to: String,
        /// The text; `-` reads it from stdin.
        text: String,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Ask one agent. The question stays open until it is answered, and comes back if that agent
    /// finishes or its process ends.
    Ask {
        /// An agent's name.
        to: String,
        /// The question; `-` reads it from stdin.
        text: String,
        /// Wait this long for the answer (`30s`, `5m`). Exits 0 only with the answer.
        #[arg(long = "for", value_name = "DURATION")]
        for_: Option<String>,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Answer a question by its number: `cv bus reply 12 "yes"`.
    Reply {
        /// The question's number, as `inbox` prints it.
        #[arg(value_parser = question)]
        question: i64,
        /// The answer; `-` reads it from stdin.
        text: String,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Print unread messages whole, then mark them read.
    Inbox {
        /// Leave messages to everyone unread.
        #[arg(long)]
        direct: bool,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Without names: return when something happens for you, which is mail, an answer, or the lock you are
    /// queued for, and print it. With names: return when the work of those agents is over, and for
    /// nothing else, so that `cv bus wait builder && publish` publishes only what builder finished.
    ///
    /// With names it exits 0 when every one of them has said `done`; 4 when one has ended without saying
    /// so; 5 when one has stopped, which is not finished, and can be resumed; 3 when the time runs out,
    /// or one of them asks you something, which is printed. It waits for the agent that has the name when
    /// it first looks, or the first to take it, and a successor under that name does not count.
    ///
    /// A name alone never means work that was over before the wait began: that may be yesterday's, with
    /// today's builder yet to join. It exits 4 at once and says which run that was. To mean one run and no
    /// other, finished or not yet begun, add its number: `builder@2`.
    Wait {
        /// Agents whose work to wait for.
        agents: Vec<String>,
        /// How long (`30s`, `5m`). Keep it under your harness's limit for one command.
        #[arg(long = "for", value_name = "DURATION", default_value = WAIT)]
        for_: String,
        /// Do not return for messages to everyone.
        #[arg(long, conflicts_with = "agents")]
        direct: bool,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Hold things, all or none, in the order asked: `cv bus lock file:src/a.rs --why "new parser"`.
    /// Exits 0 only when you hold them.
    Lock {
        /// `file:<path>` for a file on this machine; `concept:<name>` for something your project must not
        /// build twice; `<kind>:<name>` for anything else (`build:hbox`, `gpu:hbox`). One agent holds a
        /// thing at a time, whichever channel it is in.
        #[arg(required = true)]
        resources: Vec<String>,
        /// What you will do with it, for whoever has to wait.
        #[arg(long)]
        why: Option<String>,
        /// The lock ends after this long unless renewed (at most `1h`).
        #[arg(long, value_name = "DURATION", default_value = "3m")]
        ttl: String,
        /// Wait this long for your turn (`30s`, `5m`).
        #[arg(long = "for", value_name = "DURATION")]
        for_: Option<String>,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Keep locks longer, counted from now. Without names, all you hold.
    Renew {
        resources: Vec<String>,
        #[arg(long, value_name = "DURATION", default_value = "3m")]
        ttl: String,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Give locks back, or give up a queued turn, for every wait that still asks for it. Exits 4 when a
    /// lock had already ended, or was never yours.
    Release {
        #[arg(required_unless_present = "all")]
        resources: Vec<String>,
        /// Everything you hold and wait for.
        #[arg(long, conflicts_with = "resources")]
        all: bool,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Whether a lock was still yours when the hub answered: `cv bus check file:src/a.rs 7`.
    ///
    /// This finds a lock that is already lost, so that you do not go on. It does not make the next write
    /// safe: any time can pass between the answer and the write (a laptop sleeps, a disk hangs), and in
    /// that time the lock can end and another agent can write.
    Check {
        resource: String,
        /// The fence `lock` printed.
        fence: i64,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Say in your own words where your work stands. Replaces the last status.
    Status {
        /// `-` reads it from stdin.
        text: String,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Finish: gives back every lock and returns open questions to their askers.
    Done {
        /// What came of it; `-` reads it from stdin.
        summary: String,
        #[command(flatten)]
        who: WhoArgs,
        #[arg(long)]
        json: bool,
    },
    /// Run the hub: one for all machines, until stopped.
    Hub,
    /// Run this machine's place: agents here talk to it, and it to the hub. Until stopped.
    Place {
        /// The ssh host the hub runs on. Without it, the hub is on this machine.
        #[arg(long, value_name = "HOST")]
        hub: Option<String>,
        /// This machine's name on the bus (default: its host name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Join stdin and stdout to the hub on this machine. A place runs this over ssh.
    Bridge,
}

/// What an agent types. These talk to this machine's place, and read and write nothing else but
/// `bus/` and stdin, so `cv hooks install codex --bus` lets them out of its sandbox.
pub(crate) const AGENT_VERBS: &[&str] = &[
    "overview", "join", "say", "ask", "reply", "inbox", "wait", "lock", "renew", "release", "check", "status", "done",
];

fn question(s: &str) -> Result<i64, String> {
    s.trim_start_matches('#')
        .parse()
        .map_err(|_| format!("a question's number, such as 12, not {s:?}"))
}

/// What the verbs need from the place.
trait Link {
    fn call(&mut self, op: Op) -> Result<Answer>;
    fn changed(&mut self, within: Duration) -> Result<bool>;
}

impl Link for Client {
    fn call(&mut self, op: Op) -> Result<Answer> {
        Client::call(self, op)
    }
    fn changed(&mut self, within: Duration) -> Result<bool> {
        Client::changed(self, within)
    }
}

fn connect() -> Result<Client> {
    Client::connect().map_err(|e| {
        let denied = e
            .chain()
            .filter_map(|c| c.downcast_ref::<std::io::Error>())
            .any(|io| io.kind() == std::io::ErrorKind::PermissionDenied);
        if denied {
            e.context(caller::SANDBOXED)
        } else {
            e
        }
    })
}

/// The hub said no.
#[derive(Debug)]
struct Refused(Refusal);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", said_no(&self.0))
    }
}
impl std::error::Error for Refused {}

/// A refusal, and what to do next.
fn said_no(refusal: &Refusal) -> String {
    match refusal {
        Refusal::NameTaken { name, session, place } => format!(
            "{name} is in use on {place} by {}. Take another name. It is free again when that agent finishes or its \
             process ends",
            session.as_deref().unwrap_or("another process")
        ),
        Refusal::NotJoined { name } => {
            format!("the hub has no living agent {name}, and nothing is held under that name. Run cv bus join again")
        }
        Refusal::Superseded { name } => format!(
            "another process has joined as {name} since you did. What you held is no longer yours. Join under another name"
        ),
        Refusal::OtherHub { .. } => format!("{}. Run cv bus join again", caller::ELSEWHERE),
        Refusal::NotYours { name } => {
            format!("{name} joined from another machine or cv home, and only that one speaks for it")
        }
        Refusal::Version { asked, speaks } => format!(
            "this cv speaks protocol {asked} of the bus, and the one it reached speaks {speaks}. Nothing was done. Run \
             the hub, every place and every agent's cv from the same version"
        ),
        Refusal::Finished { name } => format!("{name} has finished. Run cv bus join again to go on"),
        Refusal::NoSuchRecipient { name } => {
            format!("no agent {name} has joined this channel. cv bus overview lists who has")
        }
        Refusal::NotYourAsk { ask } => {
            format!("#{ask} is not an open question to you. It may be answered already; cv bus overview lists the open ones")
        }
        Refusal::Deadlock { with } => format!(
            "{} waits for something you hold, so waiting here would stop you both. Release what you hold, \
             then lock everything you need in one call",
            with.iter().map(|w| format!("{} in {}", clean(&w.name), clean(&w.channel))).collect::<Vec<_>>().join(", ")
        ),
        Refusal::TurnOver { .. } => TURN_OVER.into(),
        Refusal::NotHeld { resources } => no_longer_yours(resources),
        other => other.to_string(),
    }
}

fn no_longer_yours(resources: &[String]) -> String {
    format!(
        "no longer yours: {}. Someone else may have written there since. Lock again and read it again before writing",
        clean(&resources.join(", "))
    )
}

/// The hub's reply; `None` when the place has kept the operation to send later.
fn ask_hub(link: &mut dyn Link, op: Op) -> Result<Option<Reply>> {
    match link.call(op)? {
        Answer::Hub(Outcome::Ok(reply)) => Ok(Some(reply)),
        Answer::Hub(Outcome::Refused(refusal)) => Err(Refused(refusal).into()),
        Answer::Spooled => Ok(None),
    }
}

fn unexpected<T>(reply: &Option<Reply>) -> Result<T> {
    bail!("the hub answered something else: {reply:?}")
}

pub(crate) fn cmd_bus(action: BusCmd) -> Result<()> {
    if cv_core::env::frozen() && !matches!(action, BusCmd::Overview { .. } | BusCmd::Check { .. }) {
        return usage(
            "--frozen (CV_FROZEN=1) allows only `cv bus overview` and `cv bus check`: the rest write to the bus",
        );
    }
    let json = action.json();
    let code = match run(action) {
        Ok(code) => code,
        Err(e) => match e.downcast_ref::<Refused>() {
            Some(Refused(refusal)) => {
                if json {
                    println!("{}", json!({ "refused": refusal, "text": said_no(refusal) }));
                } else {
                    eprintln!("Refused: {}.", said_no(refusal));
                }
                NO
            }
            None => return Err(e),
        },
    };
    std::io::stdout().flush()?;
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

impl BusCmd {
    fn json(&self) -> bool {
        match self {
            BusCmd::Overview { json, .. }
            | BusCmd::Join { json, .. }
            | BusCmd::Say { json, .. }
            | BusCmd::Ask { json, .. }
            | BusCmd::Reply { json, .. }
            | BusCmd::Inbox { json, .. }
            | BusCmd::Wait { json, .. }
            | BusCmd::Lock { json, .. }
            | BusCmd::Renew { json, .. }
            | BusCmd::Release { json, .. }
            | BusCmd::Check { json, .. }
            | BusCmd::Status { json, .. }
            | BusCmd::Done { json, .. } => *json,
            BusCmd::Hub | BusCmd::Place { .. } | BusCmd::Bridge => false,
        }
    }
}

fn run(action: BusCmd) -> Result<i32> {
    match action {
        BusCmd::Hub => hub::run()?,
        BusCmd::Bridge => hub::bridge()?,
        BusCmd::Place { hub, name } => place::run(name, hub)?,
        BusCmd::Overview {
            channel,
            all,
            wide,
            json,
        } => {
            let mut link = connect()?;
            let overview = overview(&mut link, channel, all)?;
            let (kept, count) = link.kept();
            if json {
                let mut shown = json!(overview);
                shown["kept_here"] = json!({ "count": count, "first": kept, "file": link.spool() });
                print_json(&shown)?;
            } else {
                print!("{}", render_overview(&overview, all, wide));
                print!("{}", kept_text(kept, count, &link.spool()));
            }
        }
        BusCmd::Join {
            name,
            goal,
            channel,
            pid,
            resume,
            json,
        } => return join(name, goal, channel, pid, resume, json),
        BusCmd::Say { to, text, who, json } => {
            let mut s = Session::open(&who, json)?;
            let to = (to != "all").then_some(to);
            let body = text_arg(text)?;
            let op = Op::Say {
                actor: s.actor(),
                to: to.clone(),
                body,
            };
            let reply = s.call(op)?;
            s.sent(&reply, to.as_deref().unwrap_or("everyone"), false)?;
            s.hint_unread();
        }
        BusCmd::Ask {
            to,
            text,
            for_,
            who,
            json,
        } => {
            let within = for_.as_deref().map(parse_for).transpose()?;
            let mut s = Session::open(&who, json)?;
            let body = text_arg(text)?;
            let op = Op::Ask {
                actor: s.actor(),
                to: to.clone(),
                body,
            };
            let reply = s.call(op)?;
            let Some(within) = within else {
                s.sent(&reply, &to, true)?;
                s.hint_unread();
                return Ok(0);
            };
            return match reply {
                Some(Reply::Sent {
                    seq,
                    recipient,
                    ref waker,
                }) => {
                    if let Some(caution) = caution(&s.me.actor.name, &to, recipient, waker.as_ref()) {
                        eprintln!("cv bus: {caution}");
                    }
                    if recipient == Some(AgentState::Stopped) {
                        if json {
                            print_json(&reply)?;
                        }
                        s.heard(seq);
                        return Ok(STOPPED);
                    }
                    s.wait(Goal::Answer(seq), within, true)
                }
                None => {
                    s.sent(&reply, &to, true)?;
                    Ok(NOT_YET)
                }
                other => unexpected(&other),
            };
        }
        BusCmd::Reply {
            question,
            text,
            who,
            json,
        } => {
            let mut s = Session::open(&who, json)?;
            let body = text_arg(text)?;
            let op = Op::Reply {
                actor: s.actor(),
                ask: question,
                body,
            };
            let reply = s.call(op)?;
            s.sent(&reply, &format!("the asker of #{question}"), false)?;
            s.hint_unread();
        }
        BusCmd::Inbox { direct, who, json } => {
            let mut s = Session::open(&who, json)?;
            let mail = unread(&mut s.link, &s.me.actor, direct)?;
            s.show(&Woken {
                mail,
                ..Woken::default()
            })?;
        }
        BusCmd::Wait {
            agents,
            for_,
            direct,
            who,
            json,
        } => {
            let within = parse_for(&for_)?;
            let runs: Vec<Run> = agents.iter().map(|agent| run_named(agent)).collect::<Result<_>>()?;
            let mut s = Session::open(&who, json)?;
            if runs.is_empty() {
                return s.wait(Goal::Anything, within, direct);
            }
            if runs.iter().any(|run| run.name == s.me.actor.name) {
                return usage(format!(
                    "{} is you. Name other agents to wait for, or none",
                    s.me.actor.name
                ));
            }
            return s.wait_for_end(runs, within);
        }
        BusCmd::Lock {
            resources,
            why,
            ttl,
            for_,
            who,
            json,
        } => {
            let within = for_.as_deref().map(parse_for).transpose()?;
            let ttl_ms = ttl_ms(&ttl)?;
            let mut s = Session::open(&who, json)?;
            return s.lock(s.qualified(&resources)?, ttl_ms, why, within);
        }
        BusCmd::Renew {
            resources,
            ttl,
            who,
            json,
        } => {
            let ttl_ms = ttl_ms(&ttl)?;
            let mut s = Session::open(&who, json)?;
            let op = Op::Renew {
                actor: s.actor(),
                resources: s.qualified(&resources)?,
                ttl_ms,
            };
            let reply = s.call(op)?;
            let Some(Reply::Renewed { leases }) = &reply else {
                return unexpected(&reply);
            };
            if json {
                print_json(&reply)?;
            } else if leases.is_empty() {
                println!("You hold nothing.");
            } else {
                for lease in leases {
                    println!(
                        "{}, fence {}: yours for {ttl} more.",
                        clean(&lease.resource),
                        lease.fence
                    );
                }
            }
            s.hint_unread();
        }
        BusCmd::Release {
            resources, who, json, ..
        } => {
            let mut s = Session::open(&who, json)?;
            let op = Op::Release {
                actor: s.actor(),
                resources: s.qualified(&resources)?,
            };
            let reply = s.call(op)?;
            let Some(Reply::Released {
                resources: given,
                gave_up,
                lost,
                unheld,
            }) = &reply
            else {
                return unexpected(&reply);
            };
            if let Some(queued) = s.me.queued.clone().filter(|_| !gave_up.is_empty()) {
                s.end_turn(queued.turn)?;
            }
            if json {
                print_json(&reply)?;
            } else {
                print!("{}", released_text(given, gave_up, lost, unheld));
            }
            let code = if lost.is_empty() && unheld.is_empty() { 0 } else { NO };
            s.hint_unread();
            return Ok(code);
        }
        BusCmd::Check {
            resource,
            fence,
            who,
            json,
        } => {
            let mut link = connect()?;
            // Only a concept is one channel's own. A script may be told the channel instead of running
            // under an agent, and needs neither for anything else.
            let channel = match (&who.channel, &who.as_) {
                (None, None) if !resource.starts_with("concept:") => None,
                (Some(channel), None) => Some(channel.clone()),
                _ => Some(Caller::find(who.pid)?.who(&who, link.db())?.actor.channel),
            };
            let resource = qualify(&resource, &|place| link.is_here(place))?;
            let op = Op::Check {
                channel,
                resource: resource.clone(),
                fence,
            };
            let reply = ask_hub(&mut link, op)?;
            let Some(Reply::Checked { live }) = reply else {
                return unexpected(&reply);
            };
            if json {
                print_json(&reply)?;
            } else if live {
                println!(
                    "Fence {fence} was live on {} when the hub answered. Nothing holds it for you after that but the time it has left.",
                    clean(&resource)
                );
            } else {
                println!(
                    "Fence {fence} is not live on {}: do not write. Lock it again and read it again before you do.",
                    clean(&resource)
                );
            }
            return Ok(if live { 0 } else { NO });
        }
        BusCmd::Status { text, who, json } => {
            let mut s = Session::open(&who, json)?;
            let op = Op::Status {
                actor: s.actor(),
                text: text_arg(text)?,
            };
            let reply = s.call(op)?;
            s.plain(&reply, "Status set.")?;
            s.hint_unread();
        }
        BusCmd::Done { summary, who, json } => return done(&who, text_arg(summary)?, json),
    }
    Ok(0)
}

/// One verb by one agent.
struct Session {
    link: Client,
    caller: Caller,
    me: Joined,
    /// ` --as <name>` when this agent needs it, for the commands printed as advice.
    suffix: String,
    json: bool,
    /// The hub was out of reach just now.
    spooling: bool,
}

impl Session {
    fn open(who: &WhoArgs, json: bool) -> Result<Self> {
        let caller = Caller::find(who.pid)?;
        let mut link = connect()?;
        let mut me = caller.who(who, link.db())?;
        if caller.is_news_of(&me, who.as_.is_some()) {
            let (channel, name) = (me.actor.channel.clone(), me.actor.name.clone());
            // Without the hub's word the record stays as it is, and the next call tries again.
            let _ = caller.adopt(&mut me, || {
                match ask_hub(&mut link, join_op(&caller, channel, name, None))? {
                    Some(Reply::Joined { actor, .. }) => Ok(actor),
                    other => unexpected(&other),
                }
            });
        }
        let mut suffix = String::new();
        if let Some(name) = &who.as_ {
            suffix = format!(" --as {name}");
        }
        Ok(Self {
            link,
            caller,
            me,
            suffix,
            json,
            spooling: false,
        })
    }

    fn actor(&self) -> Actor {
        self.me.actor.clone()
    }

    fn qualified(&self, resources: &[String]) -> Result<Vec<String>> {
        let is_here = |place: &str| self.link.is_here(place);
        resources.iter().map(|resource| qualify(resource, &is_here)).collect()
    }

    fn call(&mut self, op: Op) -> Result<Option<Reply>> {
        let answer = ask_hub(&mut self.link, op);
        self.spooling = matches!(answer, Ok(None));
        self.noting_loss(answer)
    }

    /// A refusal that ends this incarnation frees the name to be joined again from here.
    fn noting_loss<T>(&self, answer: Result<T>) -> Result<T> {
        if let Err(e) = &answer {
            if let Some(Refused(Refusal::NotJoined { .. } | Refusal::Superseded { .. } | Refusal::Finished { .. })) =
                e.downcast_ref()
            {
                self.caller.forget(&self.me)?;
            }
        }
        answer
    }

    fn plain(&self, reply: &Option<Reply>, text: &str) -> Result<()> {
        match reply {
            _ if self.json => print_json(&spooled_or(reply)),
            None => {
                println!("{SPOOLED}");
                Ok(())
            }
            Some(_) => {
                println!("{text}");
                Ok(())
            }
        }
    }

    fn sent(&mut self, reply: &Option<Reply>, to: &str, is_question: bool) -> Result<()> {
        let Some(Reply::Sent { seq, recipient, waker }) = reply else {
            return if reply.is_none() {
                self.plain(reply, "")
            } else {
                unexpected(reply)
            };
        };
        let kind = if is_question { "Question " } else { "" };
        let mut after = String::new();
        if let Some(caution) = caution(&self.me.actor.name, to, *recipient, waker.as_ref()) {
            after = format!(" {caution}");
        }
        if is_question && !matches!(recipient, Some(AgentState::Done | AgentState::Gone)) {
            after += &format!(" The answer comes to your inbox: cv bus wait{}", self.suffix);
        }
        self.plain(reply, &format!("{kind}#{seq} sent to {to}.{after}"))?;
        if *recipient == Some(AgentState::Stopped) {
            self.heard(*seq);
        }
        Ok(())
    }

    /// The answer about message `seq` said that its recipient has stopped, and it is printed. If this does
    /// not reach the hub, the hub says it again by a notice.
    fn heard(&mut self, seq: i64) {
        let _ = self.call(Op::Ack {
            actor: self.actor(),
            through: 0,
            direct_only: true,
            heard: Some(seq),
        });
    }

    /// One line on stderr when mail waits: agents that never look at their inbox still see it.
    fn hint_unread(&mut self) {
        if self.spooling {
            return;
        }
        let op = Op::Inbox {
            actor: self.actor(),
            direct_only: true,
            limit: 20,
        };
        if let Ok(Some(Reply::Inbox { messages, more })) = ask_hub(&mut self.link, op) {
            if !messages.is_empty() {
                eprintln!(
                    "{}{} unread for you: cv bus inbox{}",
                    messages.len(),
                    if more { "+" } else { "" },
                    self.suffix
                );
            }
        }
    }

    fn lock(
        &mut self,
        resources: Vec<String>,
        ttl_ms: i64,
        intent: Option<String>,
        within: Option<Duration>,
    ) -> Result<i32> {
        let op = Op::Lock {
            actor: self.actor(),
            resources: resources.clone(),
            ttl_ms,
            intent,
        };
        let reply = self.call(op)?;
        match &reply {
            Some(Reply::Granted { leases, .. }) => {
                // An agent has one turn, and this lock had it.
                if let Some(before) = self.me.queued.clone() {
                    self.end_turn(before.turn)?;
                }
                self.show(&Woken {
                    granted: leases.clone(),
                    ..Woken::default()
                })?;
                self.hint_unread();
                Ok(0)
            }
            Some(Reply::Queued { turn, behind, more }) => {
                let queued = Queued { turn: *turn, resources };
                self.caller.set_turn(&self.me, queued.clone())?;
                self.me.queued = Some(queued);
                match within {
                    Some(within) => self.wait(Goal::Lock, within, true),
                    None => {
                        if self.json {
                            print_json(&reply)?;
                        } else {
                            println!(
                                "{} Your turn is kept for 60s after each time you ask. To wait for it: cv bus wait{}",
                                queued_text(behind, *more, &self.me.actor.channel),
                                self.suffix
                            );
                        }
                        self.hint_unread();
                        Ok(NOT_YET)
                    }
                }
            }
            _ => unexpected(&reply),
        }
    }

    /// A turn is over: later waits must not ask for it. A newer one stays.
    fn end_turn(&mut self, turn: i64) -> Result<()> {
        self.me.queued.take_if(|queued| queued.turn == turn);
        self.caller.end_turn(&self.me, turn)
    }

    fn wait(&mut self, goal: Goal, within: Duration, direct: bool) -> Result<i32> {
        let mut what: Vec<String> = vec![match goal {
            Goal::Answer(seq) => format!("the answer to #{seq}"),
            _ => "mail".into(),
        }];
        if let Some(q) = &self.me.queued {
            what.push(format!("the lock on {}", clean(&q.resources.join(", "))));
        }
        eprintln!(
            "cv bus: waiting for {}, for {}",
            what.join(", or "),
            fmt_duration(within.as_millis() as u64)
        );
        let deadline = Instant::now() + within;
        let queued = self.me.queued.clone();
        let woken = wait_for(&mut self.link, &self.me.actor, queued.as_ref(), direct, deadline);
        let woken = self.noting_loss(woken)?;
        if !woken.happened() && !self.json {
            println!("{}", timeout_text(&woken, &self.me.actor.channel, within, &self.suffix));
        } else {
            self.show(&woken)?;
        }
        if let Some(queued) = queued.filter(|_| !woken.granted.is_empty() || woken.not_locked.is_some()) {
            self.end_turn(queued.turn)?;
        }
        Ok(match goal {
            Goal::Anything if woken.only_not_locked() => NO,
            Goal::Anything if woken.happened() => 0,
            Goal::Lock if !woken.granted.is_empty() => 0,
            Goal::Lock if woken.not_locked.is_some() => NO,
            Goal::Answer(seq) => {
                let about = |kind| woken.mail.messages.iter().any(|m| m.re == Some(seq) && m.kind == kind);
                if about(MessageKind::Reply) {
                    0
                } else if about(MessageKind::Bounce) {
                    NO
                } else if about(MessageKind::Notice) {
                    STOPPED
                } else {
                    NOT_YET
                }
            }
            _ => NOT_YET,
        })
    }

    /// Until the work of all of `runs` is over.
    fn wait_for_end(&mut self, runs: Vec<Run>, within: Duration) -> Result<i32> {
        let names: Vec<String> = runs.iter().map(run_name).collect();
        eprintln!(
            "cv bus: waiting for {} to finish, for {}",
            names.join(" and "),
            fmt_duration(within.as_millis() as u64)
        );
        if let Some(queued) = &self.me.queued {
            eprintln!(
                "cv bus: this does not keep your turn for {}; cv bus wait{} without names does",
                clean(&queued.resources.join(", ")),
                self.suffix
            );
        }
        let ended = wait_for_end(&mut self.link, &self.me.actor, runs, Instant::now() + within);
        let ended = self.noting_loss(ended)?;
        if self.json {
            print_json(&ended.json())?;
        } else {
            print!("{}", ended.text(within, &self.suffix));
        }
        if let Some(mail) = ended.asked {
            if self.json {
                // It is in the object above.
                self.read(&mail)?;
            } else {
                self.show(&Woken {
                    mail,
                    ..Woken::default()
                })?;
            }
        } else {
            self.hint_unread();
        }
        Ok(ended.code)
    }

    /// Print what happened, and only then mark its mail read: a call that dies first shows it again.
    fn show(&mut self, woken: &Woken) -> Result<()> {
        let mut out = std::io::stdout().lock();
        if self.json {
            writeln!(out, "{}", serde_json::to_string_pretty(&woken.json())?)?;
        } else {
            out.write_all(woken.text(&self.me.actor.channel, &self.suffix).as_bytes())?;
        }
        out.flush()?;
        drop(out);
        self.read(&woken.mail)
    }

    fn read(&mut self, mail: &Mail) -> Result<()> {
        if let Some(last) = mail.messages.last() {
            let ack = Op::Ack {
                actor: self.actor(),
                through: last.seq,
                direct_only: mail.direct,
                heard: None,
            };
            if let Err(e) = self.call(ack) {
                eprintln!("These could not be marked read and will be shown again: {e:#}");
            }
        }
        Ok(())
    }
}

const TURN_OVER: &str = "That turn is over: it was given up, another lock took its place (an agent has one turn), or \
                         nobody asked for it in 60s. To wait again, lock again";

const SPOOLED: &str =
    "Spooled: the hub cannot be reached now. This machine's place keeps this and sends it when the hub is back.";

fn spooled_or(reply: &Option<Reply>) -> Value {
    match reply {
        Some(reply) => json!(reply),
        None => json!({ "reply": "spooled" }),
    }
}

fn join_op(caller: &Caller, channel: String, name: String, goal: Option<String>) -> Op {
    Op::Join {
        channel,
        name,
        session: caller.session.clone(),
        process: Some(caller.process.clone()),
        goal,
        conversation: caller.conversation(),
    }
}

fn join(
    name: String,
    goal: Option<String>,
    channel: String,
    pid: Option<i64>,
    resume: bool,
    json: bool,
) -> Result<i32> {
    if name == "all" {
        return usage("`all` means everyone in `cv bus say all`. Take another name");
    }
    let caller = Caller::find(pid)?;
    let mut link = connect()?;
    let mut reply = None;
    let db = link.db().map(str::to_owned);
    let joined = caller.join(db.as_deref(), &channel, &name, resume, || {
        reply = ask_hub(&mut link, join_op(&caller, channel.clone(), name.clone(), goal))?;
        match &reply {
            Some(Reply::Joined { actor, .. }) => Ok(actor.clone()),
            None => bail!("the hub cannot be reached, so the name cannot be promised. Try again when it is back"),
            other => unexpected(other),
        }
    });
    joined?;
    if json {
        print_json(&reply)?;
        return Ok(0);
    }
    let Some(Reply::Joined { resumed, unread, .. }) = reply else {
        return unexpected(&reply);
    };
    let needs_name = caller.needs_name();
    let suffix = if needs_name {
        format!(" --as {name}")
    } else {
        String::new()
    };
    let again = if resumed { " again" } else { "" };
    println!("Joined {channel}{again} as {name}, on {}.", link.place());
    if needs_name {
        println!("Other agents may share your harness process, so add --as {name} to every cv bus call.");
        println!(
            "The bus sees that process end, not you: when you are finished, run cv bus done \"<what came of it>\"{suffix}"
        );
        if caller.is_claude() {
            println!("(cv hooks install claude --bus, run once by a person, makes both unneeded.)");
        }
    } else if caller.is_lone_claude() {
        println!("Once you start sub-agents, add --as {name} to every cv bus call: they share your process.");
    }
    match unread {
        0 => println!("No unread messages. To be woken: cv bus wait{suffix}"),
        n => println!("{n} unread: cv bus inbox{suffix}"),
    }
    Ok(0)
}

fn done(who: &WhoArgs, summary: String, json: bool) -> Result<i32> {
    let mut s = Session::open(who, json)?;
    // Told now, since a finished agent has no inbox.
    let unanswered: Vec<OpenAsk> = overview(&mut s.link, Some(s.me.actor.channel.clone()), false)
        .map(|o| o.open_asks)
        .unwrap_or_default()
        .into_iter()
        .filter(|ask| ask.to == s.me.actor.name)
        .collect();
    let op = Op::Done {
        actor: s.actor(),
        summary,
    };
    let reply = s.call(op)?;
    s.caller.forget(&s.me)?;
    s.plain(&reply, "Finished. Every lock is given back.")?;
    if !json {
        for ask in unanswered {
            println!(
                "#{} from {} went back unanswered: {}",
                ask.seq,
                clean(&ask.from),
                truncate(&clean(&ask.body), 200)
            );
        }
    }
    Ok(0)
}

// Waiting.

enum Goal {
    /// Whatever comes first.
    Anything,
    Lock,
    Answer(i64),
}

#[derive(Default)]
struct Mail {
    messages: Vec<Message>,
    more: bool,
    /// Messages to everyone were left out, and stay unread.
    direct: bool,
}

/// What a wait came back with.
#[derive(Default)]
struct Woken {
    granted: Vec<Lease>,
    mail: Mail,
    behind: Vec<Blocker>,
    more_behind: usize,
    not_locked: Option<NotLocked>,
    /// Why the last question to the hub failed, when it did.
    unreachable: Option<String>,
}

/// The turn that this waited for will not come.
struct NotLocked {
    /// What it was for, as the agent named it.
    resources: Vec<String>,
    /// It came, and these have ended since. Otherwise it was given up, replaced or lapsed.
    ended: Vec<String>,
}

impl Woken {
    fn happened(&self) -> bool {
        self.not_locked.is_some() || !self.granted.is_empty() || !self.mail.messages.is_empty()
    }

    fn only_not_locked(&self) -> bool {
        self.not_locked.is_some() && self.mail.messages.is_empty()
    }

    fn json(&self) -> Value {
        rfc3339(json!({
            "happened": self.happened(),
            "granted": self.granted,
            "messages": self.mail.messages,
            "more": self.mail.more,
            "queued_behind": self.behind,
            "turn_over": self.not_locked.as_ref().map(|not| &not.resources),
            "ended": self.not_locked.as_ref().map(|not| &not.ended),
            "unreachable": self.unreachable,
        }))
    }

    fn text(&self, channel: &str, suffix: &str) -> String {
        let mut out = String::new();
        if let Some(NotLocked { resources, ended }) = &self.not_locked {
            let why = if ended.is_empty() {
                TURN_OVER.into()
            } else {
                format!(
                    "Another call of yours took that turn, and this is {}. Whatever else it brought is yours until it \
                     runs out or you release it",
                    no_longer_yours(ended)
                )
            };
            out += &format!("Not locked: {}. {why}.\n", clean(&resources.join(", ")));
        }
        for lease in &self.granted {
            out += &format!(
                "Locked {}, fence {}, until {} unless renewed.\n",
                clean(&lease.resource),
                lease.fence,
                clock(lease.expires_at)
            );
        }
        if !self.granted.is_empty() {
            let names: Vec<String> = self
                .granted
                .iter()
                .map(|l| crate::util::shell_quote(&l.resource).to_string())
                .collect();
            if self.granted.iter().any(|l| l.resource.starts_with("file:")) {
                out += "Read it again before you edit: it may have changed since you last did. ";
            }
            out += &format!("Afterwards: cv bus release {}{suffix}\n", names.join(" "));
        }
        for m in &self.mail.messages {
            out += &message(m, suffix);
        }
        if self.mail.more {
            out += &format!("More is unread: cv bus inbox{suffix}\n");
        }
        if !self.happened() {
            out += "Nothing unread.\n";
        } else if self.granted.is_empty() && !self.behind.is_empty() {
            out += &format!("{}\n", queued_text(&self.behind, self.more_behind, channel));
        }
        out
    }
}

fn message(m: &Message, suffix: &str) -> String {
    let from = clean(&m.from);
    let head = match (m.kind, m.re) {
        (MessageKind::Ask, _) => format!("{from} asks you"),
        (MessageKind::Reply, Some(re)) => format!("{from} answers your #{re}"),
        (MessageKind::Bounce, Some(re)) => format!("your question #{re} came back"),
        (MessageKind::Notice, _) => "the bus tells you".into(),
        (MessageKind::Bounce, None) => "something you said was refused".into(),
        _ if m.to.is_none() => format!("{from} to everyone"),
        _ => format!("{from} to you"),
    };
    let said = m.said_at.filter(|said| (m.at - said).abs() > SAID_APART_MS);
    let said = said.map(|said| format!(", said {} by its sender's clock", clock(said)));
    let mut out = format!(
        "#{} {}{} {head}: {}\n",
        m.seq,
        clock(m.at),
        said.unwrap_or_default(),
        body(&m.body)
    );
    if m.kind == MessageKind::Ask {
        out += &format!("    to answer: cv bus reply {} \"...\"{suffix}\n", m.seq);
    }
    out
}

/// How a wait for agents came out.
struct Ended {
    code: i32,
    /// Each run as it stood last, and its row once it has joined.
    runs: Vec<(Run, Option<AgentRow>)>,
    /// Named without a number, and over before the wait began. Whether these were meant is not known.
    over_before: Vec<Run>,
    /// One of them asked the waiter something, and may be waiting for the answer.
    asked: Option<Mail>,
    unreachable: Option<String>,
}

impl Ended {
    fn json(&self) -> Value {
        let runs: Vec<&Option<AgentRow>> = self.runs.iter().map(|(_, row)| row).collect();
        rfc3339(json!({
            "finished": self.code == 0,
            "agents": runs,
            "over_before": self.over_before.iter().map(run_name).collect::<Vec<_>>(),
            "messages": self.asked.as_ref().map_or(&[][..], |mail| &mail.messages),
            "unreachable": self.unreachable,
        }))
    }

    fn text(&self, within: Duration, suffix: &str) -> String {
        let mut out = String::new();
        for (run, row) in &self.runs {
            out += &format!("{}\n", standing(run, row.as_ref()));
        }
        if !self.over_before.is_empty() {
            let over: Vec<String> = self.over_before.iter().map(run_name).collect();
            let next = |run: &Run| Run {
                incarnation: run.incarnation.map(|number| number + 1),
                ..run.clone()
            };
            let again = |as_meant: &dyn Fn(&Run) -> Run| {
                let names = self.runs.iter().map(|(run, _)| match self.over_before.contains(run) {
                    true => run_name(&as_meant(run)),
                    false => run_name(run),
                });
                names.collect::<Vec<_>>().join(" ")
            };
            out += &format!(
                "Not waited for: {} was over before this wait began, and a name alone does not say that you mean \
                 that run.\n  If you do: cv bus wait {}{suffix}\n  If you mean the next to take the name: cv bus wait {}{suffix}\n",
                over.join(" and "),
                again(&Run::clone),
                again(&next)
            );
        }
        if self.code == NOT_YET && self.asked.is_none() {
            out += &format!("Time ran out after {}.", fmt_duration(within.as_millis() as u64));
            if let Some(why) = &self.unreachable {
                out += &format!(" How they stand now is not known: {why}");
            }
            out.push('\n');
        }
        out
    }
}

fn standing(run: &Run, row: Option<&AgentRow>) -> String {
    let name = run_name(run);
    let Some(row) = row else {
        return format!("{name} has not joined yet.");
    };
    let status = row.status.as_ref().map(|status| body(status));
    let last = |status: Option<String>| status.map_or(String::new(), |s| format!(" Its last status: {s}"));
    match row.state {
        AgentState::Done => format!(
            "{name} finished at {}{}",
            row.ended_at.map_or("?".into(), clock),
            status.map_or(".".into(), |s| format!(": {s}"))
        ),
        AgentState::Gone => format!("{name} is gone: it ended without `done`.{}", last(status)),
        AgentState::Stopped => format!(
            "{name} has stopped without `done`: {}{}",
            how_to_resume(&row.conversation),
            last(status)
        ),
        AgentState::Live | AgentState::Unseen => format!("{name} has not finished.{}", last(status)),
        AgentState::Unknown => format!("{name} has not finished, as far as is known: its machine is silent."),
    }
}

/// `builder`, or one run of it, `builder@2`.
fn run_named(text: &str) -> Result<Run> {
    let Some((name, number)) = text.split_once('@') else {
        return Ok(Run {
            name: text.into(),
            incarnation: None,
        });
    };
    match number.parse() {
        Ok(number) if number > 0 => Ok(Run {
            name: name.into(),
            incarnation: Some(number),
        }),
        _ => usage(format!(
            "{text:?} is no agent: write a name, or one of its runs, such as {name}@2"
        )),
    }
}

fn run_name(run: &Run) -> String {
    match run.incarnation {
        Some(number) => format!("{}@{number}", clean(&run.name)),
        None => clean(&run.name),
    }
}

/// Wait until every run is over, or one of them will not come to its end by waiting. Nothing else ends
/// it: not other mail, and not what a successor under the same name does. A name whose run was over at the
/// first look ends it at once, and not as a success.
fn wait_for_end(link: &mut dyn Link, actor: &Actor, mut runs: Vec<Run>, deadline: Instant) -> Result<Ended> {
    let mut rows = vec![None; runs.len()];
    // Those named without a number, until the first look.
    let mut bare: Vec<bool> = runs.iter().map(|run| run.incarnation.is_none()).collect();
    loop {
        let looked = look_at(link, actor, &mut runs, &mut rows);
        let mut over_before = Vec::new();
        if looked.is_ok() {
            let is_over = |row: &Option<AgentRow>| row.as_ref().is_some_and(|row| row.ended_at.is_some());
            for ((run, row), bare) in runs.iter().zip(&rows).zip(&mut bare) {
                if std::mem::take(bare) && is_over(row) {
                    over_before.push(run.clone());
                }
            }
        }
        let unreachable = match &looked {
            Err(e) if e.is::<NoAnswer>() => Some(format!("{e:#}")),
            _ => None,
        };
        let asked = match looked {
            Err(e) if unreachable.is_none() => return Err(e),
            looked => looked.unwrap_or_default(),
        };
        let is = |row: &Option<AgentRow>, state| row.as_ref().is_some_and(|row| row.state == state);
        let left = deadline.saturating_duration_since(Instant::now());
        let code = if !over_before.is_empty() || rows.iter().any(|row| is(row, AgentState::Gone)) {
            Some(NO)
        } else if rows.iter().any(|row| is(row, AgentState::Stopped)) {
            Some(STOPPED)
        } else if rows.iter().all(|row| is(row, AgentState::Done)) {
            Some(0)
        } else {
            (asked.is_some() || left.is_zero()).then_some(NOT_YET)
        };
        if let Some(code) = code {
            return Ok(Ended {
                code,
                runs: runs.into_iter().zip(rows).collect(),
                over_before,
                asked: asked.filter(|_| code == NOT_YET),
                unreachable,
            });
        }
        link.changed(left.min(ASK_AGAIN))?;
    }
}

/// How the runs stand, each held to the first agent seen under its name; and the mail, if one of them
/// has asked something.
fn look_at(
    link: &mut dyn Link,
    actor: &Actor,
    runs: &mut [Run],
    rows: &mut [Option<AgentRow>],
) -> Result<Option<Mail>> {
    let mut agents = Vec::new();
    while agents.len() < runs.len() {
        let op = Op::Agents {
            channel: actor.channel.clone(),
            runs: runs[agents.len()..].to_vec(),
        };
        match ask_hub(link, op)? {
            Some(Reply::Agents { agents: some }) if !some.is_empty() => agents.extend(some),
            other => return unexpected(&other),
        }
    }
    for ((run, row), found) in runs.iter_mut().zip(rows).zip(agents) {
        run.incarnation = run.incarnation.or(found.as_ref().map(|found| found.incarnation));
        *row = found;
    }
    let mail = unread(link, actor, true)?;
    let asks = |m: &Message| m.kind == MessageKind::Ask && runs.iter().any(|run| run.name == m.from);
    Ok(mail.messages.iter().any(asks).then_some(mail))
}

fn unread(link: &mut dyn Link, actor: &Actor, direct: bool) -> Result<Mail> {
    let reply = ask_hub(
        link,
        Op::Inbox {
            actor: actor.clone(),
            direct_only: direct,
            limit: 200,
        },
    )?;
    let Some(Reply::Inbox { mut messages, mut more }) = reply else {
        return unexpected(&reply);
    };
    let mut bytes = 0;
    let fits = messages
        .iter()
        .take_while(|m| {
            let first = bytes == 0;
            bytes += m.body.len() + 80;
            first || bytes <= MAIL_BYTES
        })
        .count();
    more |= fits < messages.len();
    messages.truncate(fits);
    Ok(Mail { messages, more, direct })
}

fn overview(link: &mut dyn Link, channel: Option<String>, ended: bool) -> Result<Overview> {
    match ask_hub(link, Op::Overview { channel, ended })? {
        Some(Reply::Overview(overview)) => Ok(overview),
        other => unexpected(&other),
    }
}

/// Ask until something has happened or `deadline` passes. A hub out of reach is waited out: it is
/// reported only if it is still so at the end.
fn wait_for(
    link: &mut dyn Link,
    actor: &Actor,
    queued: Option<&Queued>,
    direct: bool,
    deadline: Instant,
) -> Result<Woken> {
    loop {
        let mut woken = Woken::default();
        if let Err(e) = look(link, actor, queued, direct, &mut woken) {
            if !e.is::<NoAnswer>() {
                return Err(e);
            }
            woken.unreachable = Some(format!("{e:#}"));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if woken.happened() || left.is_zero() {
            return Ok(woken);
        }
        link.changed(left.min(ASK_AGAIN))?;
    }
}

fn look(link: &mut dyn Link, actor: &Actor, queued: Option<&Queued>, direct: bool, woken: &mut Woken) -> Result<()> {
    if let Some(queued) = queued {
        let op = Op::Collect {
            actor: actor.clone(),
            turn: queued.turn,
        };
        match link.call(op)? {
            Answer::Hub(Outcome::Ok(Reply::Granted { leases, .. })) => woken.granted = leases,
            Answer::Hub(Outcome::Ok(Reply::Queued { behind, more, .. })) => {
                (woken.behind, woken.more_behind) = (behind, more);
            }
            Answer::Hub(Outcome::Refused(refusal @ (Refusal::TurnOver { .. } | Refusal::NotHeld { .. }))) => {
                woken.not_locked = Some(NotLocked {
                    resources: queued.resources.clone(),
                    ended: match refusal {
                        Refusal::NotHeld { resources } => resources,
                        _ => Vec::new(),
                    },
                });
            }
            Answer::Hub(Outcome::Refused(refusal)) => return Err(Refused(refusal).into()),
            other => bail!("the hub answered something else: {other:?}"),
        }
    }
    woken.mail = unread(link, actor, direct)?;
    Ok(())
}

fn released_text(given: &[String], gave_up: &[String], lost: &[String], unheld: &[String]) -> String {
    let mut out = String::new();
    for resource in given {
        out += &format!("Released {}.\n", clean(resource));
    }
    if !gave_up.is_empty() {
        out += &format!("Gave up the turn for {}.\n", clean(&gave_up.join(", ")));
    }
    for resource in lost {
        out += &format!(
            "Your lock on {} had already ended. Someone else may have written there since: check that your change stands.\n",
            clean(resource)
        );
    }
    for resource in unheld {
        out += &format!("You neither held {} nor waited for it.\n", clean(resource));
    }
    if out.is_empty() {
        out += "You held nothing.\n";
    }
    out
}

fn timeout_text(woken: &Woken, channel: &str, within: Duration, suffix: &str) -> String {
    let mut out = format!(
        "Time ran out: nothing happened for you in {}.",
        fmt_duration(within.as_millis() as u64)
    );
    if let Some(why) = &woken.unreachable {
        out += &format!(" But something may have, unseen: {why}");
    }
    if !woken.behind.is_empty() {
        out += &format!(
            "\n{} Your turn is kept for 60s: ask again with cv bus wait{suffix}, or give it up with cv bus release.",
            queued_text(&woken.behind, woken.more_behind, channel)
        );
    }
    out
}

/// An agent as another in `channel` reads of it: a name alone is one of its own channel.
fn named(who: &Who, channel: &str) -> String {
    if who.channel == channel {
        clean(&who.name)
    } else {
        format!("{} in channel {}", clean(&who.name), clean(&who.channel))
    }
}

fn queued_text(behind: &[Blocker], more: usize, channel: &str) -> String {
    let mut out = String::from("Queued, not locked.");
    for b in behind {
        out += &format!(
            " {} {} {}{}.",
            named(&b.who, channel),
            if b.holds { "holds" } else { "is ahead of you for" },
            clean(&b.resource),
            b.intent
                .as_ref()
                .map(|why| format!(" ({})", truncate(&clean(why), 100)))
                .unwrap_or_default()
        );
    }
    if more > 0 {
        out += &format!(" And {more} more are in the way.");
    }
    if behind.iter().any(|b| b.who.channel != channel) {
        out += " Another channel is another project: to speak to its agents, cv bus join it.";
    }
    out
}

// Resources.

/// A `file:` of this machine by its real path, also when a place of this machine is named with it. The hub
/// adds which machine that is, and to a `concept:` its channel. What is on another machine cannot be looked
/// at from here: it goes as written, and the hub refuses a path that is not plain.
fn qualify(raw: &str, is_here: &dyn Fn(&str) -> bool) -> Result<String> {
    let Some((kind, rest)) = raw
        .split_once(':')
        .filter(|(kind, rest)| !kind.is_empty() && !kind.contains('/') && !rest.is_empty())
    else {
        return usage(format!(
            "{raw:?} needs a kind, so that everyone names it alike: file:{raw} for a file, or such as build:{raw}, concept:{raw}"
        ));
    };
    let place = rest.split_once(":/").map(|(place, _)| place);
    let rest = match place.filter(|place| !place.contains('/')) {
        _ if kind != "file" => return Ok(raw.to_owned()),
        None => rest,
        Some(place) if is_here(place) => &rest[place.len() + 1..],
        Some(_) => return Ok(raw.to_owned()),
    };
    let cwd = cv_core::env::current_dir().context("reading the current directory")?;
    let path = match rest.strip_prefix("~/") {
        Some(rest) => crate::util::dirs_home().context("no home directory")?.join(rest),
        None => PathBuf::from(rest),
    };
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists());
    // Beside you, or from the top of the repository as agents usually write it.
    let places: Vec<PathBuf> = std::iter::once(cwd.join(&path))
        .chain(root.map(|root| root.join(&path)))
        .collect();
    let in_a_directory = |p: &&PathBuf| p.parent().is_some_and(Path::is_dir);
    let Some(found) = places
        .iter()
        .find(|p| p.exists())
        .or_else(|| places.iter().find(in_a_directory))
        .or(path.is_absolute().then_some(&path))
    else {
        return Err(UsageError(format!(
            "file:{rest}: there is no such directory under {}. Give the whole path, or others will not collide with you",
            cwd.display()
        ))
        .into());
    };
    let real = real_path(found).with_context(|| format!("file:{rest}"))?;
    Ok(format!("file:{}", real.display()))
}

/// Without `.`, `..` and symlinks. What does not exist yet has the name it will have once it does.
fn real_path(path: &Path) -> std::io::Result<PathBuf> {
    let missing = match path.canonicalize() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => e,
        found => return found,
    };
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(missing);
    };
    match std::fs::read_link(path) {
        Ok(to) => real_path(&parent.join(to)),
        Err(_) => Ok(real_path(parent)?.join(name)),
    }
}

fn ttl_ms(s: &str) -> Result<i64> {
    match cv_core::task::project::parse_duration(s).map(|d| d.num_milliseconds()) {
        Some(ms) if (1..=MAX_TTL_MS).contains(&ms) => Ok(ms),
        _ => usage(format!(
            "--ttl wants a duration up to 1h, such as 90s or 10m, not {s:?}"
        )),
    }
}

fn text_arg(text: String) -> Result<String> {
    if text != "-" {
        return Ok(text);
    }
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        eprintln!("cv bus: reading the text from the terminal; end it with Ctrl-D");
    }
    let mut buf = String::new();
    std::io::stdin()
        .read_to_string(&mut buf)
        .context("reading the text from stdin")?;
    Ok(buf)
}

// Text.

fn clean(s: &str) -> String {
    sanitize_line(s).into_owned()
}

/// A text of any length: on the line when it is one line, else indented below it.
fn body(s: &str) -> String {
    let mut text = String::with_capacity(s.len());
    strip_ansi_into(s.trim_end(), &mut text);
    if text.contains('\n') {
        format!("\n    {}", text.replace('\n', "\n    "))
    } else {
        text
    }
}

fn clock(ms: i64) -> String {
    match chrono::DateTime::from_timestamp_millis(ms) {
        Some(at) => crate::util::fmt_local(at, "%m-%d %H:%M:%S"),
        None => "?".into(),
    }
}

fn span(ms: i64) -> String {
    let minutes = ms.max(0) / 60_000;
    match minutes {
        0 => format!("{}s", ms.max(0) / 1000),
        1..60 => format!("{minutes}m"),
        60..2880 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d", minutes / 1440),
    }
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(&rfc3339(json!(value)))?);
    Ok(())
}

/// The wire counts milliseconds; cv's JSON writes times as RFC 3339.
fn rfc3339(mut value: Value) -> Value {
    fn walk(value: &mut Value) {
        match value {
            Value::Object(map) => {
                for (key, value) in map {
                    let is_time = key == "at" || key == "now" || key.ends_with("_at");
                    match value.as_i64().filter(|_| is_time) {
                        Some(ms) => {
                            *value = json!(chrono::DateTime::from_timestamp_millis(ms).map(|t| t.to_rfc3339()));
                        }
                        None => walk(value),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(walk),
            _ => {}
        }
    }
    walk(&mut value);
    value
}

fn render_overview(o: &Overview, all: bool, wide: bool) -> String {
    let cut = |s: &str, at: usize| {
        let line = clean(s);
        if wide {
            line
        } else {
            truncate(&line, at)
        }
    };
    let mut out = format!("The bus at {}\n\nMachines\n", clock(o.now));
    for p in &o.places {
        let ago = span(o.now - p.seen_at);
        out += &if p.silent {
            format!(
                "  {}  SILENT for {ago}: what its agents do now is not known\n",
                clean(&p.place)
            )
        } else {
            format!("  {}  heard from {ago} ago\n", clean(&p.place))
        };
    }
    if o.places.is_empty() {
        out += "  none has connected\n";
    }
    let mut channels: Vec<&str> = o.agents.iter().map(|a| a.channel.as_str()).collect();
    channels.dedup();
    if channels.is_empty() {
        out += "\nNobody has joined.\n";
    }
    for channel in channels {
        out += &format!("\nChannel {}\n", clean(channel));
        let agents: Vec<&AgentRow> = o.agents.iter().filter(|a| a.channel == channel).collect();
        let is_here = |a: &AgentRow| a.ended_at.is_none();
        let (shown, ended): (Vec<&AgentRow>, Vec<&AgentRow>) = agents.iter().partition(|a| all || is_here(a));
        let name_of = |a: &AgentRow| {
            if a.superseded {
                format!("{}@{}", clean(&a.name), a.incarnation)
            } else {
                clean(&a.name)
            }
        };
        let name_width = shown.iter().map(|a| name_of(a).chars().count()).max().unwrap_or(0);
        let place_width = shown.iter().map(|a| a.place.chars().count()).max().unwrap_or(0);
        for a in &shown {
            let state = match a.state {
                AgentState::Live => "working",
                AgentState::Stopped => "STOPPED",
                AgentState::Unseen => "unseen",
                AgentState::Unknown => "UNKNOWN",
                AgentState::Gone => "GONE",
                AgentState::Done => "finished",
            };
            let mut doing = match (&a.status, a.status_at, &a.goal) {
                (Some(status), Some(at), _) => {
                    let ago = o.now - at;
                    let stale = if ago > STALE_MS
                        && matches!(a.state, AgentState::Live | AgentState::Unseen | AgentState::Unknown)
                    {
                        "SILENT since, "
                    } else {
                        ""
                    };
                    format!("{} ({stale}{} ago)", cut(status, 110), span(ago))
                }
                (_, _, Some(goal)) => format!("has set no status; came to: {}", cut(goal, 90)),
                _ => "has not said what it is doing".into(),
            };
            if a.state == AgentState::Stopped {
                doing += match a.conversation {
                    Conversation::Sub(_) => " [its parent can resume it]",
                    _ => " [its turn is over: waits for a person, or for a task it left running]",
                };
            }
            if a.unread_direct > 0 && is_here(a) {
                doing += &format!(" [{} unread]", a.unread_direct);
            }
            out += &format!(
                "  {:<name_width$}  {:<place_width$}  {state:<8}  {doing}\n",
                name_of(a),
                clean(&a.place)
            );
        }
        for (state, what) in [
            (AgentState::Done, "finished"),
            (AgentState::Gone, "gone, their processes ended without a word"),
        ] {
            let names: Vec<String> = ended.iter().filter(|a| a.state == state).map(|a| name_of(a)).collect();
            if !names.is_empty() {
                let more = names.len().saturating_sub(8);
                let tail = if more > 0 {
                    format!(" and {more} more (--all)")
                } else {
                    String::new()
                };
                out += &format!("  {what}: {}{tail}\n", names[..names.len().min(8)].join(", "));
            }
        }
        if shown.iter().any(|a| a.state == AgentState::Unseen) {
            out += "  unseen: the process runs, but nothing shows the bus whether the agent works or has stopped\n";
        }

        out += "  Held\n";
        // What its agents hold, and what they wait for that another channel's agent holds.
        let held: Vec<&LeaseRow> = o
            .leases
            .iter()
            .filter(|l| l.holder.channel == channel || l.waiting.iter().any(|w| w.channel == channel))
            .collect();
        for l in &held {
            let why = l
                .intent
                .as_ref()
                .map(|why| format!(" ({})", cut(why, 80)))
                .unwrap_or_default();
            let waiting = if l.waiting.is_empty() {
                String::new()
            } else {
                let waiting: Vec<String> = l.waiting.iter().map(|w| named(w, channel)).collect();
                format!("; waiting: {}", waiting.join(", "))
            };
            out += &format!(
                "    {} by {}{why}, {} left{waiting}\n",
                clean(&l.lease.resource),
                named(&l.holder, channel),
                span(l.lease.expires_at - o.now)
            );
        }
        if held.is_empty() {
            out += "    nothing\n";
        }
        out += "  Unanswered questions\n";
        let asks: Vec<&OpenAsk> = o.open_asks.iter().filter(|a| a.channel == channel).collect();
        for ask in &asks {
            let ago = o.now - ask.at;
            let age = if ago > STALE_MS {
                format!("OPEN FOR {}", span(ago))
            } else {
                format!("{} ago", span(ago))
            };
            out += &format!(
                "    #{} {} asked {}, {age}: {}\n",
                ask.seq,
                clean(&ask.from),
                clean(&ask.to),
                cut(&ask.body, 110)
            );
        }
        if asks.is_empty() {
            out += "    none\n";
        }
    }
    if o.left_out > 0 {
        out += &format!(
            "\n{} more agents, locks and questions do not fit here: cv bus overview --channel <one>\n",
            o.left_out
        );
    }
    if o.hidden > 0 {
        out += &format!("\n{} more ended over a day ago: cv bus overview --all\n", o.hidden);
    }
    out
}

/// What this machine promised to deliver and cannot.
fn kept_text(kept: &[Kept], count: usize, file: &Path) -> String {
    if count == 0 {
        return String::new();
    }
    let mut out = format!("\nKept on this machine, NOT DELIVERED: {count}\n");
    for k in kept {
        let who = match &k.who {
            Some(who) => format!("{} in {}", clean(&who.name), clean(&who.channel)),
            None => "?".into(),
        };
        let when = k.said_at.map(|at| format!(", {}", clock(at))).unwrap_or_default();
        out += &format!(
            "  {who}{when}: {}\n    {}\n",
            truncate(&clean(&k.text), 110),
            clean(&k.why)
        );
    }
    if kept.len() < count {
        out += &format!("  and {} more\n", count - kept.len());
    }
    out + &format!(
        "  What was said to another hub goes when this machine's place is linked to that one again. All of it is in {}, one \
         line each: to drop some, stop the place and delete those lines.\n",
        file.display()
    )
}

fn how_to_resume(conversation: &Conversation) -> String {
    match conversation {
        Conversation::Sub(id) => {
            format!("its parent can resume it, by SendMessage to {}.", clean(id))
        }
        _ => "its turn is over, and it goes on when a person, or a task it left running, wakes it.".into(),
    }
}

/// What a sender should know of a recipient that may not read this soon.
fn caution(me: &str, to: &str, recipient: Option<AgentState>, waker: Option<&Waker>) -> Option<String> {
    Some(match recipient? {
        AgentState::Live => return None,
        AgentState::Stopped => match waker {
            Some(w) if w.name == me => format!(
                "{to} has stopped. Resume it: SendMessage to {}, and tell it to run cv bus inbox.",
                clean(&w.agent)
            ),
            Some(w) => format!(
                "{to} has stopped. {} can resume it and has been told{}.",
                clean(&w.name),
                match w.state {
                    AgentState::Live => "",
                    AgentState::Stopped =>
                        ", but its own turn is over too, so that waits for a person or a task of its own",
                    AgentState::Unseen => "; whether that one is working cannot be seen",
                    AgentState::Unknown => ", but its machine has not been heard from",
                    AgentState::Gone | AgentState::Done => ", but it has ended",
                }
            ),
            None => format!(
                "{to} has stopped, and nobody on the bus can wake it. It reads this when a person, or a task it left \
                 running such as cv bus wait, does."
            ),
        },
        AgentState::Unseen => {
            format!("It is in the inbox of {to}. Whether that agent works or has stopped is not known here.")
        }
        AgentState::Unknown => "Its machine has not been heard from; it can read this when it is back.".into(),
        AgentState::Done => "But that agent has finished, so nobody reads this unless the name is joined again.".into(),
        AgentState::Gone => {
            "But that agent is gone: its process ended, so nobody reads this unless the name is joined again.".into()
        }
    })
}

#[cfg(test)]
mod tests;

/// `cv hook bus --harness antigravity` (`PreInvocation`, `SessionStart`, `Stop`):
/// drains unread `cv bus` mail for an Antigravity conversation that joined the bus and emits
/// Antigravity's protojson hook result (`injectSteps` on `PreInvocation`/`SessionStart`,
/// `{"decision":"continue","reason":...}` on `Stop` when direct mail or an open ask arrived),
/// marking messages read only after stdout flushes. Prints `{}` when nothing needs injection.
pub(crate) fn hook_antigravity(payload: &Value) -> Result<()> {
    let emit_empty = || -> Result<()> {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{{}}")?;
        out.flush()?;
        Ok(())
    };

    let conv_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if conv_id.is_empty() {
        return emit_empty();
    }
    let event_name = payload
        .get("hookEventName")
        .and_then(Value::as_str)
        .unwrap_or("PreInvocation");
    if !matches!(event_name, "PreInvocation" | "SessionStart" | "Stop") {
        return emit_empty();
    }
    if event_name == "Stop" {
        if let Some(reason) = payload.get("terminationReason").and_then(Value::as_str) {
            if !reason.is_empty() && reason != "NO_TOOL_CALL" {
                return emit_empty();
            }
        }
        if payload.get("executionNum").and_then(Value::as_i64).unwrap_or(0) >= 4 {
            return emit_empty();
        }
    }

    let transcript_hint = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(Path::new);
    let entries = match caller::antigravity_joined_for_hook(conv_id, transcript_hint) {
        Ok(entries) if !entries.is_empty() => entries,
        _ => return emit_empty(),
    };

    let Ok(mut link) = connect() else {
        return emit_empty();
    };
    let db = link.db().map(str::to_owned);
    let active_entries: Vec<Joined> = entries
        .into_iter()
        .filter(|e| db.as_deref().is_none_or(|d| e.actor.db == d))
        .collect();
    if active_entries.is_empty() {
        return emit_empty();
    }

    let direct_only = event_name == "Stop";
    let multi_channel = active_entries.len() > 1;
    let mut sections: Vec<String> = Vec::new();
    let mut pending_acks: Vec<(Actor, i64, bool)> = Vec::new();

    for entry in &active_entries {
        let Ok(mail) = unread(&mut link, &entry.actor, direct_only) else {
            continue;
        };
        let Some(last) = mail.messages.last() else {
            continue;
        };
        let suffix = if multi_channel {
            format!(" --channel {}", entry.actor.channel)
        } else {
            String::new()
        };
        let mut section = format!(
            "[cv bus — channel `{}` → `{}`]\n",
            clean(&entry.actor.channel),
            clean(&entry.actor.name)
        );
        for m in &mail.messages {
            section += &message(m, &suffix);
        }
        if mail.more {
            section += &format!("More is unread: cv bus inbox{suffix}\n");
        }
        sections.push(section.trim_end().to_owned());
        pending_acks.push((entry.actor.clone(), last.seq, mail.direct));
    }

    if sections.is_empty() {
        return emit_empty();
    }

    let text = sections.join("\n\n");
    let response = if event_name == "Stop" {
        json!({
            "decision": "continue",
            "reason": text,
        })
    } else {
        json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": text,
                    }
                }
            ]
        })
    };

    {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{response}")?;
        out.flush()?;
    }

    for (actor, through, direct) in pending_acks {
        let _ = ask_hub(
            &mut link,
            Op::Ack {
                actor,
                through,
                direct_only: direct,
                heard: None,
            },
        );
    }
    Ok(())
}

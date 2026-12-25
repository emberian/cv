//! Wire types. A [`Request`] is one JSON line to the hub; a [`Response`] is one line back.

use serde::{Deserialize, Serialize};

/// Rises with every change that an older or newer cv would read otherwise. Nobody accepts an operation
/// of another protocol, so whoever raises this also says what becomes of the old lines in a spool.
pub const PROTOCOL: u32 = 2;
pub const MAX_TTL_MS: i64 = 3_600_000;
/// A queued lock request keeps its turn for this long after it last asked.
pub const QUEUE_KEEP_MS: i64 = 60_000;
/// A place unheard for this long is `Silent`: its agents are unknown, not dead.
pub const PLACE_SILENT_MS: i64 = 30_000;
/// An agent that ended leaves the default overview after this long.
pub const ENDED_SHOWN_MS: i64 = 86_400_000;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// The longest line on the wire, its newline not counted.
pub const MAX_LINE: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    /// Correlates the response on a shared connection.
    pub id: u64,
    /// The name its place goes by, and the home that has the name: this machine and its cv home.
    pub place: String,
    pub home: String,
    /// Names this operation for good: resent after a lost answer, it returns the first answer.
    pub op_id: String,
    /// The place took this in while the hub was away and told the agent so. A refusal then goes to
    /// the agent's inbox, since nobody waits for the answer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spooled: bool,
    /// When the agent spoke, on its own machine's clock. It decides nothing.
    pub said_at: Option<i64>,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok(Reply),
    Refused(Refusal),
}

/// One agent in one channel. `incarnation` rises when the name is taken up by a new process, so an
/// operation from the previous one is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Actor {
    /// The hub database it joined. The same name in another database is somebody else.
    pub db: String,
    pub channel: String,
    pub name: String,
    pub incarnation: i64,
}

/// An agent as the whole hub knows it: a name is unique only within its channel.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Who {
    pub channel: String,
    pub name: String,
}

impl From<&Actor> for Who {
    fn from(actor: &Actor) -> Self {
        Self {
            channel: actor.channel.clone(),
            name: actor.name.clone(),
        }
    }
}

/// One agent's work under a name, from its join to its end. Without `incarnation`, whoever has the name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub name: String,
    pub incarnation: Option<i64>,
}

/// The operating-system process an agent runs in, exact across pid reuse and reboots.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Process {
    pub pid: i64,
    pub started: i64,
    pub boot: String,
}

/// Which conversation of its harness session an agent is. A sub-agent shares process and session with
/// its parent, so a name is resumed only by the same conversation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conversation {
    Main,
    /// A sub-agent, by the harness's own id: what its parent resumes it with.
    Sub(String),
    /// Nothing told the caller which one it was.
    #[default]
    Unknown,
}

/// What a place read in its agents' transcripts. An agent of that place in neither list is
/// [`AgentState::Unseen`]: what cannot be read must not pass for work.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turns {
    pub working: Vec<Actor>,
    pub stopped: Vec<Actor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Join {
        channel: String,
        name: String,
        /// The harness session, `claude:<id>`: what ties this agent to its transcript.
        session: Option<String>,
        process: Option<Process>,
        goal: Option<String>,
        #[serde(default)]
        conversation: Conversation,
    },
    /// Say where the work stands. Replaces the last status.
    Status {
        actor: Actor,
        text: String,
    },
    /// Finish: releases every lease and answers no more mail.
    Done {
        actor: Actor,
        summary: String,
    },
    /// `to: None` is everyone in the channel.
    Say {
        actor: Actor,
        to: Option<String>,
        body: String,
    },
    /// Stays open until the named agent replies, or bounces when that agent is gone.
    Ask {
        actor: Actor,
        to: String,
        body: String,
    },
    Reply {
        actor: Actor,
        ask: i64,
        body: String,
    },
    /// Unread messages. Reading moves nothing; [`Op::Ack`] does, so mail lost on the way is read again.
    Inbox {
        actor: Actor,
        direct_only: bool,
        limit: u32,
    },
    /// What has reached the agent: its mail up to `through`, of which `direct_only` leaves broadcasts
    /// unread, and the answer about message `heard`, which said that its recipient had stopped. Without
    /// this an agent counts as not told, and gets a notice.
    Ack {
        actor: Actor,
        through: i64,
        direct_only: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        heard: Option<i64>,
    },
    /// All of `resources` or none, first come first served; but an agent holding what an earlier one
    /// waits for goes before it. An agent has one turn: asking for other things gives up the first.
    ///
    /// A thing has one name and one holder on the whole hub. `file:/path` is on the machine that asks,
    /// `file:<place>:/path` on that place's, `concept:` is the channel's own, and any other name is
    /// taken as written. A path is refused unless it is plain: whole, and without `.`, `..` or an empty part.
    /// Whoever asks resolves symlinks, which the hub cannot see.
    Lock {
        actor: Actor,
        resources: Vec<String>,
        ttl_ms: i64,
        intent: Option<String>,
    },
    /// Ask for a queued turn again, which keeps it, and take what it asked for when its time has come.
    /// It never begins a turn: one that was given up stays so, whoever still asks for it. One that was
    /// granted is [`Reply::Granted`] again while all of it is held under the fences it was given, and
    /// after that [`Refusal::NotHeld`], with what has ended.
    Collect {
        actor: Actor,
        turn: i64,
    },
    /// Extend leases still held.
    Renew {
        actor: Actor,
        resources: Vec<String>,
        ttl_ms: i64,
    },
    /// Release leases, or give up a queued turn that asks for any of them. Empty means all. To give up
    /// a turn and keep what is held, name only what is not held.
    Release {
        actor: Actor,
        resources: Vec<String>,
    },
    /// Whether `fence` is the live lease on `resource` as the hub answers. It says nothing of any later
    /// moment. `channel` is needed only for a `concept:`.
    Check {
        channel: Option<String>,
        resource: String,
        fence: i64,
    },
    /// From the place itself: it is here, these processes of its agents have ended, and this is how
    /// the turns of the others stand. `turns: None` says it has not looked, and changes nothing.
    Presence {
        dead: Vec<Process>,
        turns: Option<Turns>,
    },
    /// `ended`: also the agents that ended over [`ENDED_SHOWN_MS`] ago.
    Overview {
        channel: Option<String>,
        ended: bool,
    },
    /// How these runs stand, whenever they ended and whoever has the name now.
    Agents {
        channel: String,
        runs: Vec<Run>,
    },
}

impl Op {
    /// Operations that change nothing are answered afresh when resent.
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Op::Inbox { .. } | Op::Check { .. } | Op::Overview { .. } | Op::Agents { .. }
        )
    }
    /// Who says what. Only these may wait in a place's spool while the hub is unreachable. A lock may
    /// not: nobody can promise it.
    pub fn said(&self) -> Option<(&Actor, &str)> {
        match self {
            Op::Status { actor, text } => Some((actor, text)),
            Op::Done { actor, summary } => Some((actor, summary)),
            Op::Say { actor, body, .. } | Op::Ask { actor, body, .. } | Op::Reply { actor, body, .. } => {
                Some((actor, body))
            }
            _ => None,
        }
    }
    /// Who asks. A join has nobody yet, and a check may come from any script.
    pub fn actor(&self) -> Option<&Actor> {
        match self {
            Op::Status { actor, .. }
            | Op::Done { actor, .. }
            | Op::Say { actor, .. }
            | Op::Ask { actor, .. }
            | Op::Reply { actor, .. }
            | Op::Inbox { actor, .. }
            | Op::Ack { actor, .. }
            | Op::Lock { actor, .. }
            | Op::Collect { actor, .. }
            | Op::Renew { actor, .. }
            | Op::Release { actor, .. } => Some(actor),
            Op::Join { .. } | Op::Check { .. } | Op::Presence { .. } | Op::Overview { .. } | Op::Agents { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Reply {
    Joined {
        actor: Actor,
        resumed: bool,
        unread: i64,
    },
    Done,
    Sent {
        seq: i64,
        recipient: Option<AgentState>,
        /// Who can resume a recipient that has stopped.
        waker: Option<Waker>,
    },
    Inbox {
        messages: Vec<Message>,
        more: bool,
    },
    Acked {
        through: i64,
    },
    Granted {
        turn: i64,
        leases: Vec<Lease>,
    },
    Queued {
        /// What [`Op::Collect`] asks for.
        turn: i64,
        /// The first of what is in the way, holders before others who wait, and how much more there is.
        behind: Vec<Blocker>,
        more: usize,
    },
    Renewed {
        leases: Vec<Lease>,
    },
    Released {
        resources: Vec<String>,
        /// All that the turn asked for which this ended.
        gave_up: Vec<String>,
        /// Held once, and ended before this arrived: someone else may have written since.
        lost: Vec<String>,
        /// Named here, and neither held nor waited for.
        unheld: Vec<String>,
    },
    Checked {
        live: bool,
    },
    /// Where the live agents of the place that asked are running, so it knows whom to look for.
    Present {
        /// The database this hub has. It is made once and outlives every run of the hub.
        db: String,
        processes: Vec<Process>,
        /// Whether this told the hub anything an agent could notice.
        changed: bool,
        /// Every name that the places on this machine go by: each is this machine in a `file:`.
        #[serde(default)]
        places: Vec<String>,
    },
    /// A spooled operation was refused. `seq` is the message that tells its agent, if there is one.
    Bounced {
        refusal: Refusal,
        seq: Option<i64>,
    },
    Overview(Overview),
    /// One for each run asked for, in that order; `None` where there has been none. Fewer than were
    /// asked for when no more fit one answer: ask again for the rest.
    Agents {
        agents: Vec<Option<AgentRow>>,
    },
}

/// The main conversation that started a stopped sub-agent. It has a [`MessageKind::Notice`], or gets one
/// if it is the one that sent the message and does not say that this answer has reached it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waker {
    pub name: String,
    pub state: AgentState,
    /// The harness's id of the agent to resume.
    pub agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "refusal", rename_all = "snake_case")]
pub enum Refusal {
    #[error("{name} is in use by {session:?} on {place}")]
    NameTaken {
        name: String,
        session: Option<String>,
        place: String,
    },
    #[error("no agent {name} in this channel; join first")]
    NotJoined { name: String },
    #[error("a newer process has taken up {name}")]
    Superseded { name: String },
    #[error("{name} joined at another hub, whose database is not the one of this hub")]
    OtherHub { name: String },
    #[error("{name} did not join from this machine and cv home")]
    NotYours { name: String },
    #[error("this was asked in protocol {asked}, and the cv it reached speaks {speaks}; nothing was done")]
    Version { asked: u32, speaks: u32 },
    #[error("{name} has finished; join again to continue")]
    Finished { name: String },
    #[error("no agent {name} has ever joined this channel")]
    NoSuchRecipient { name: String },
    #[error("#{ask} is not an open question to you")]
    NotYourAsk { ask: i64 },
    #[error("waiting here would deadlock with {with:?}; release what you hold first")]
    Deadlock { with: Vec<Who> },
    #[error("turn {turn} is over: it was given up, replaced by another, or not asked for in 60 s")]
    TurnOver { turn: i64 },
    #[error("not held any more: {resources:?}")]
    NotHeld { resources: Vec<String> },
    #[error(
        "the place name {place} belongs to another machine or cv home; \
         start this one under a name of its own: cv bus place --name <name>"
    )]
    PlaceTaken { place: String },
    #[error("{reason}")]
    Invalid { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// In the middle of a turn, or it has just joined.
    Live,
    /// Its process runs, its turn is over, and it can be resumed: a sub-agent by its parent, a main
    /// conversation by a person or by a task it left running.
    Stopped,
    /// Its process runs. Nothing shows whether it works or has stopped.
    Unseen,
    /// Its place has not been heard from. Leases run to their TTL; mail waits.
    Unknown,
    /// Its process ended without saying so.
    Gone,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Say,
    Ask,
    Reply,
    /// An ask came back: its recipient is gone or done. `re` names the ask.
    Bounce,
    /// From the hub: an agent has stopped, and the reader has asked it something or can resume it.
    /// `re` names the question or the message it is about.
    Notice,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub seq: i64,
    pub at: i64,
    pub kind: MessageKind,
    pub from: String,
    pub to: Option<String>,
    pub re: Option<i64>,
    pub body: String,
    /// The sender's session, so a reader can open the transcript at `said_at`.
    pub session: Option<String>,
    /// When it was said, on the sending machine's clock. Long before `at` if it was spooled. `None`
    /// for what the hub itself says.
    pub said_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub resource: String,
    /// Rises with every grant of this resource and never repeats.
    pub fence: i64,
    /// On the hub's clock: compare it with [`Overview::now`].
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocker {
    pub resource: String,
    #[serde(flatten)]
    pub who: Who,
    /// Holding it, or only ahead in the queue.
    pub holds: bool,
    pub intent: Option<String>,
}

/// Long texts are cut when the whole would not fit one line of the wire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Overview {
    pub now: i64,
    pub places: Vec<PlaceRow>,
    pub agents: Vec<AgentRow>,
    pub leases: Vec<LeaseRow>,
    pub open_asks: Vec<OpenAsk>,
    /// Agents left out because they ended long ago.
    pub hidden: i64,
    /// Agents, leases and questions left out because all of them would not fit one answer.
    pub left_out: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceRow {
    pub place: String,
    pub seen_at: i64,
    pub silent: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRow {
    pub channel: String,
    pub name: String,
    pub incarnation: i64,
    /// Another agent has taken up the name since. How this one ended stays on record.
    pub superseded: bool,
    pub place: String,
    pub state: AgentState,
    pub session: Option<String>,
    pub conversation: Conversation,
    pub ended_at: Option<i64>,
    pub goal: Option<String>,
    pub status: Option<String>,
    pub status_at: Option<i64>,
    pub unread_direct: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRow {
    #[serde(flatten)]
    pub lease: Lease,
    pub holder: Who,
    pub intent: Option<String>,
    pub waiting: Vec<Who>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAsk {
    pub channel: String,
    pub seq: i64,
    pub from: String,
    pub to: String,
    pub at: i64,
    pub body: String,
}

/// One message as stored on the hub, with its channel and question state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BusMessageRow {
    pub channel: String,
    #[serde(flatten)]
    pub message: Message,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask_state: Option<String>,
}

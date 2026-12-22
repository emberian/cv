//! The hub's state and its rules. [`Bus::apply`] is the only way in: one request, one transaction.
//! The caller supplies the wall clock, so tests decide what time it is.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};

use super::model::*;

const SCHEMA_VERSION: i64 = 1;
/// How long an answered operation can still be resent and recognised.
const OPS_KEEP_MS: i64 = 14 * DAY_MS;
const DAY_MS: i64 = 86_400_000;
/// An inbox answer stops growing here, as JSON, so that it fits one line of the wire.
const PAGE_BYTES: usize = 512 * 1024;
/// An overview over this many bytes of JSON has its long texts cut, for the same reason.
const OVERVIEW_BYTES: usize = 900 * 1024;

const SCHEMA: &str = r#"
CREATE TABLE clock (one INTEGER PRIMARY KEY CHECK (one = 1), now INTEGER NOT NULL);
INSERT INTO clock VALUES (1, 0);
CREATE TABLE places (home TEXT PRIMARY KEY, place TEXT NOT NULL UNIQUE, seen_at INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE ops (op_id TEXT PRIMARY KEY, reply TEXT NOT NULL, at INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX ops_at ON ops(at);
CREATE TABLE agents (
    channel TEXT NOT NULL, name TEXT NOT NULL, incarnation INTEGER NOT NULL, home TEXT NOT NULL,
    session TEXT, pid INTEGER, started INTEGER, boot TEXT,
    conversation TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('live', 'stopped', 'unseen', 'gone', 'done')),
    -- Null for as long as its process runs.
    ended_at INTEGER CHECK ((ended_at IS NULL) = (state NOT IN ('gone', 'done'))),
    -- Who was told that something waits for it, `<name> <incarnation>`, and which message that was.
    -- It holds until this agent is seen working, and only while that message still waits.
    waker_told TEXT, waker_told_of INTEGER,
    goal TEXT, status TEXT, status_at INTEGER,
    direct_cursor INTEGER NOT NULL, broadcast_cursor INTEGER NOT NULL,
    PRIMARY KEY (channel, name)
) WITHOUT ROWID;
CREATE INDEX agents_process ON agents(home, pid) WHERE ended_at IS NULL;
CREATE INDEX agents_stopped ON agents(channel, name) WHERE state = 'stopped';
CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, channel TEXT NOT NULL, kind TEXT NOT NULL,
    sender TEXT NOT NULL, recipient TEXT, re INTEGER REFERENCES messages(seq), body TEXT NOT NULL, session TEXT,
    said_at INTEGER, ask_state TEXT CHECK (ask_state IN ('open', 'answered', 'bounced', 'moot')),
    -- Its sender was told that the recipient had stopped: once, however often it stops.
    stop_told INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX messages_to ON messages(channel, recipient, seq);
CREATE INDEX messages_open ON messages(channel, recipient) WHERE ask_state = 'open';
CREATE TABLE leases (
    channel TEXT NOT NULL, resource TEXT NOT NULL, holder TEXT NOT NULL, fence INTEGER NOT NULL,
    expires_at INTEGER NOT NULL, intent TEXT,
    PRIMARY KEY (channel, resource)
) WITHOUT ROWID;
CREATE TABLE fences (
    channel TEXT NOT NULL, resource TEXT NOT NULL, last INTEGER NOT NULL, PRIMARY KEY (channel, resource)
) WITHOUT ROWID;
CREATE TABLE turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT, channel TEXT NOT NULL, name TEXT NOT NULL, resources TEXT NOT NULL,
    intent TEXT, keep_until INTEGER NOT NULL, UNIQUE (channel, name)
);
"#;

#[derive(Debug, thiserror::Error)]
pub enum BusError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("bus.db is version {found}; this cv reads version {SCHEMA_VERSION}")]
    Version { found: i64 },
}

/// Why an operation stopped: a refusal is an answer, a fault is not.
enum Stop {
    Refused(Refusal),
    Fault(BusError),
}
impl From<Refusal> for Stop {
    fn from(r: Refusal) -> Self {
        Stop::Refused(r)
    }
}
impl From<rusqlite::Error> for Stop {
    fn from(e: rusqlite::Error) -> Self {
        Stop::Fault(e.into())
    }
}
impl From<serde_json::Error> for Stop {
    fn from(e: serde_json::Error) -> Self {
        Stop::Fault(e.into())
    }
}
type Step<T> = Result<T, Stop>;

pub struct Bus {
    conn: Connection,
}

/// What became of a request.
#[derive(Debug)]
pub struct Applied {
    pub outcome: Outcome,
    /// The hub wrote to someone's inbox of its own accord.
    pub told: bool,
}

impl From<Outcome> for Applied {
    fn from(outcome: Outcome) -> Self {
        Self { outcome, told: false }
    }
}

impl Bus {
    pub fn open(path: &Path) -> Result<Self, BusError> {
        Self::init(Connection::open(path)?)
    }

    pub fn in_memory() -> Result<Self, BusError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self, BusError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            found => return Err(BusError::Version { found }),
        }
        tx.commit()?;
        Ok(Self { conn })
    }

    /// Apply one request. An error means it was not applied. A refusal undoes all that was asked, and
    /// keeps only what any request brings: the time, what has lapsed by then, and that the place was
    /// heard. A turn the agent already had stays. A place that may not speak brings nothing. Once
    /// answered, whatever changed something survives a power cut.
    pub fn apply(&mut self, request: &Request, wall_ms: i64) -> Result<Applied, BusError> {
        if request.v != PROTOCOL {
            return Ok(Outcome::Refused(invalid(format!(
                "this hub speaks protocol {PROTOCOL}, not {}",
                request.v
            )))
            .into());
        }
        if request.home.is_empty() {
            return Ok(Outcome::Refused(invalid("the request does not say which home it is from")).into());
        }
        // Asking changes only the time and that the place was heard, which a power cut may take back.
        let durable = if request.op.is_read() { "NORMAL" } else { "FULL" };
        self.conn.pragma_update(None, "synchronous", durable)?;
        let mut tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !may_use_name(&tx, request)? {
            return Ok(Outcome::Refused(Refusal::PlaceTaken {
                place: request.place.clone(),
            })
            .into());
        }
        let now = wall_ms;
        set_clock(&tx, now)?;
        tx.execute("DELETE FROM leases WHERE expires_at <= ?1", [now])?;
        tx.execute("DELETE FROM turns WHERE keep_until <= ?1", [now])?;
        // How the turns of a silent place's agents stood is old news: it must look again.
        tx.execute(
            "UPDATE agents SET state = 'unseen' WHERE home = ?1 AND ended_at IS NULL
               AND EXISTS (SELECT 1 FROM places WHERE home = ?1 AND seen_at < ?2)",
            params![request.home, now - PLACE_SILENT_MS],
        )?;
        tx.execute(
            "INSERT INTO places VALUES (?1, ?2, ?3)
             ON CONFLICT DO UPDATE SET place = excluded.place, seen_at = excluded.seen_at",
            params![request.home, request.place, now],
        )?;
        // Presence is not remembered: it may be repeated, and it comes every few seconds.
        let remembered = !request.op.is_read() && !matches!(request.op, Op::Presence { .. });
        if remembered {
            if let Some(earlier) = earlier_answer(&tx, request)? {
                tx.commit()?;
                return Ok(earlier.into());
            }
        }
        let savepoint = tx.savepoint()?;
        let outcome = match (At {
            tx: &savepoint,
            now,
            request,
        })
        .run(&request.op)
        {
            Ok(reply) => {
                // A queued lock is not remembered: asking again is how it keeps its turn.
                if remembered && !matches!(reply, Reply::Queued { .. }) {
                    remember(&savepoint, request, &reply, now)?;
                }
                savepoint.commit()?;
                Outcome::Ok(reply)
            }
            Err(Stop::Refused(refusal)) => {
                drop(savepoint);
                match request.op.said().filter(|_| request.spooled) {
                    Some((actor, text)) => {
                        let seq = return_to_sender(&tx, request, actor, text, &refusal, now)?;
                        let reply = Reply::Bounced { refusal, seq };
                        remember(&tx, request, &reply, now)?;
                        Outcome::Ok(reply)
                    }
                    None => Outcome::Refused(refusal),
                }
            }
            Err(Stop::Fault(error)) => return Err(error),
        };
        let told = At { tx: &tx, now, request }.settle()?;
        tx.commit()?;
        Ok(Applied { outcome, told })
    }
}

/// Bring stored times to the wall clock. A clock set back takes every deadline back with it, so a
/// lease keeps the time it had left, and what has ended stays ended. A clock set forward cannot be
/// told from a hub that was down: leases and turns end.
fn set_clock(tx: &Connection, now: i64) -> rusqlite::Result<()> {
    let before: i64 = tx.query_row("SELECT now FROM clock", [], |r| r.get(0))?;
    let step = now - before;
    if step == 0 {
        return Ok(());
    }
    tx.execute("UPDATE clock SET now = ?1", [now])?;
    if step < 0 {
        tx.execute("UPDATE leases SET expires_at = expires_at + ?1", [step])?;
        tx.execute("UPDATE turns SET keep_until = keep_until + ?1", [step])?;
        tx.execute("UPDATE places SET seen_at = seen_at + ?1", [step])?;
        tx.execute("UPDATE agents SET status_at = ?1 WHERE status_at > ?1", [now])?;
        tx.execute("UPDATE agents SET ended_at = ?1 WHERE ended_at > ?1", [now])?;
        tx.execute("UPDATE ops SET at = ?1 WHERE at > ?1", [now])?;
    } else if step > DAY_MS {
        // Nobody could resend anything meanwhile, so that time does not age an answer.
        tx.execute("UPDATE ops SET at = at + ?1", [step])?;
    }
    Ok(())
}

/// A name belongs to the first home that used it, however long that home is silent: under it, another
/// machine would declare agents dead whose processes it cannot see. A home that takes a new name
/// keeps its agents and gives the old name up.
fn may_use_name(tx: &Connection, request: &Request) -> rusqlite::Result<bool> {
    tx.query_row(
        "SELECT NOT EXISTS (SELECT 1 FROM places WHERE place = ?1 AND home <> ?2)",
        params![request.place, request.home],
        |r| r.get(0),
    )
}

fn remember(tx: &Connection, request: &Request, reply: &Reply, now: i64) -> Result<(), BusError> {
    tx.execute(
        "INSERT INTO ops VALUES (?1, ?2, ?3)",
        params![request.op_id, serde_json::to_string(reply)?, now],
    )?;
    tx.execute("DELETE FROM ops WHERE at < ?1", [now - OPS_KEEP_MS])?;
    Ok(())
}

/// Put a refused spooled operation in its sender's inbox, whichever process has the name now.
fn return_to_sender(
    tx: &Connection,
    request: &Request,
    actor: &Actor,
    text: &str,
    refusal: &Refusal,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    let mut body = format!("the hub refused what was spooled here: {refusal}. It was: {text}");
    body.truncate(body.floor_char_boundary(MAX_BODY_BYTES));
    let told = tx.execute(
        "INSERT INTO messages (at, channel, kind, sender, recipient, body)
         SELECT ?1, channel, 'bounce', ?2, name, ?3 FROM agents WHERE channel = ?4 AND name = ?5",
        params![now, format!("place:{}", request.place), body, actor.channel, actor.name],
    )?;
    Ok((told == 1).then(|| tx.last_insert_rowid()))
}

fn earlier_answer(tx: &Transaction<'_>, request: &Request) -> Result<Option<Outcome>, BusError> {
    let reply: Option<String> = tx
        .query_row("SELECT reply FROM ops WHERE op_id = ?1", [&request.op_id], |r| r.get(0))
        .optional()?;
    let Some(reply) = reply else { return Ok(None) };
    let reply: Reply = serde_json::from_str(&reply)?;
    // A grant is repeated only while it is still true.
    if let (Op::Lock { actor, .. } | Op::Renew { actor, .. }, Reply::Granted { leases } | Reply::Renewed { leases }) =
        (&request.op, &reply)
    {
        let mut ended = Vec::new();
        for lease in leases {
            if live_fence(tx, &actor.channel, &lease.resource)? != Some(lease.fence) {
                ended.push(lease.resource.clone());
            }
        }
        if !ended.is_empty() {
            return Ok(Some(Outcome::Refused(Refusal::NotHeld { resources: ended })));
        }
    }
    Ok(Some(Outcome::Ok(reply)))
}

fn live_fence(tx: &Connection, channel: &str, resource: &str) -> rusqlite::Result<Option<i64>> {
    tx.query_row(
        "SELECT fence FROM leases WHERE channel = ?1 AND resource = ?2",
        params![channel, resource],
        |r| r.get(0),
    )
    .optional()
}

fn invalid(reason: impl Into<String>) -> Refusal {
    Refusal::Invalid { reason: reason.into() }
}

fn check_name(what: &str, name: &str) -> Result<(), Refusal> {
    let ok = !name.is_empty() && name.len() <= 128 && !name.chars().any(|c| c.is_whitespace() || c.is_control());
    if ok {
        Ok(())
    } else {
        Err(invalid(format!("a {what} is 1 to 128 bytes without spaces: {name:?}")))
    }
}

fn check_body(body: &str) -> Result<(), Refusal> {
    if body.trim().is_empty() {
        return Err(invalid("the text is empty"));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(invalid(format!(
            "{} bytes is over the {MAX_BODY_BYTES} limit; write a file and name it",
            body.len()
        )));
    }
    Ok(())
}

struct Agent {
    conversation: Conversation,
    incarnation: i64,
    home: String,
    place: String,
    session: Option<String>,
    process: Option<Process>,
    state: AgentState,
    direct_cursor: i64,
    broadcast_cursor: i64,
}

struct Turn {
    id: i64,
    resources: Vec<String>,
}

/// One operation in progress.
struct At<'a> {
    tx: &'a Connection,
    now: i64,
    request: &'a Request,
}

impl At<'_> {
    fn run(&self, op: &Op) -> Step<Reply> {
        match op {
            Op::Join {
                channel,
                name,
                session,
                process,
                goal,
                conversation,
            } => self.join(
                channel,
                name,
                session.as_deref(),
                process.as_ref(),
                goal.as_deref(),
                conversation,
            ),
            Op::Status { actor, text } => {
                check_body(text)?;
                self.speaker(actor)?;
                self.tx.execute(
                    "UPDATE agents SET status = ?3, status_at = ?4 WHERE channel = ?1 AND name = ?2",
                    params![actor.channel, actor.name, text, self.now],
                )?;
                Ok(Reply::Done)
            }
            Op::Done { actor, summary } => {
                check_body(summary)?;
                self.speaker(actor)?;
                self.tx.execute(
                    "UPDATE agents SET status = ?3, status_at = ?4 WHERE channel = ?1 AND name = ?2",
                    params![actor.channel, actor.name, summary, self.now],
                )?;
                self.tx.execute(
                    "UPDATE messages SET ask_state = 'moot' WHERE channel = ?1 AND sender = ?2 AND ask_state = 'open'",
                    params![actor.channel, actor.name],
                )?;
                self.depart(&actor.channel, &actor.name, AgentState::Done)?;
                Ok(Reply::Done)
            }
            Op::Say { actor, to, body } => {
                check_body(body)?;
                let sender = self.speaker(actor)?;
                let recipient = match to {
                    Some(to) => Some(self.recipient(&actor.channel, to)?),
                    None => None,
                };
                let seq = self.post(actor, &sender, MessageKind::Say, to.as_deref(), None, body, recipient)?;
                self.sent(actor, to.as_deref(), seq, recipient)
            }
            Op::Ask { actor, to, body } => {
                check_body(body)?;
                let sender = self.speaker(actor)?;
                if *to == actor.name {
                    return Err(invalid("that is a question to yourself").into());
                }
                let state = self.recipient(&actor.channel, to)?;
                let state = Some(state);
                let seq = self.post(actor, &sender, MessageKind::Ask, Some(to), None, body, state)?;
                self.sent(actor, Some(to), seq, state)
            }
            Op::Reply { actor, ask, body } => self.reply(actor, *ask, body),
            Op::Inbox {
                actor,
                direct_only,
                limit,
            } => self.inbox(actor, *direct_only, *limit),
            Op::Ack {
                actor,
                through,
                direct_only,
            } => {
                self.speaker(actor)?;
                let last: i64 = self
                    .tx
                    .query_row("SELECT ifnull(max(seq), 0) FROM messages", [], |r| r.get(0))?;
                let through = (*through).clamp(0, last);
                self.tx.execute(
                    "UPDATE agents SET direct_cursor = max(direct_cursor, ?3),
                        broadcast_cursor = CASE WHEN ?4 THEN broadcast_cursor ELSE max(broadcast_cursor, ?3) END
                     WHERE channel = ?1 AND name = ?2",
                    params![actor.channel, actor.name, through, direct_only],
                )?;
                Ok(Reply::Acked { through })
            }
            Op::Lock {
                actor,
                resources,
                ttl_ms,
                intent,
            } => self.lock(actor, resources, *ttl_ms, intent.as_deref()),
            Op::Renew {
                actor,
                resources,
                ttl_ms,
            } => {
                self.worker(actor)?;
                let expires = self.now + check_ttl(*ttl_ms)?;
                let held = self.held(&actor.channel, &actor.name)?;
                let wanted = if resources.is_empty() {
                    held.iter().cloned().collect()
                } else {
                    distinct(resources)?
                };
                let ended: Vec<String> = wanted.iter().filter(|r| !held.contains(*r)).cloned().collect();
                if !ended.is_empty() {
                    return Err(Refusal::NotHeld { resources: ended }.into());
                }
                self.extend(&actor.channel, &wanted, expires)?;
                Ok(Reply::Renewed {
                    leases: self.leases(&actor.channel, &wanted)?,
                })
            }
            Op::Release { actor, resources } => self.release(actor, resources),
            Op::Check {
                channel,
                resource,
                fence,
            } => Ok(Reply::Checked {
                live: live_fence(self.tx, channel, resource)? == Some(*fence),
            }),
            Op::Presence { dead, turns } => {
                let mut changed = false;
                for process in dead {
                    let mut find = self.tx.prepare_cached(
                        "SELECT channel, name FROM agents
                         WHERE home = ?1 AND pid = ?2 AND started = ?3 AND boot = ?4 AND ended_at IS NULL",
                    )?;
                    let ended: Vec<(String, String)> = find
                        .query_map(
                            params![self.request.home, process.pid, process.started, process.boot],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )?
                        .collect::<Result<_, _>>()?;
                    for (channel, name) in ended {
                        changed = true;
                        self.depart(&channel, &name, AgentState::Gone)?;
                    }
                }
                if let Some(turns) = turns {
                    changed |= self.turns(turns)?;
                }
                let processes = self
                    .tx
                    .prepare_cached(
                        "SELECT DISTINCT pid, started, boot FROM agents
                         WHERE home = ?1 AND ended_at IS NULL AND pid IS NOT NULL",
                    )?
                    .query_map([&self.request.home], |r| {
                        Ok(Process {
                            pid: r.get(0)?,
                            started: r.get(1)?,
                            boot: r.get(2)?,
                        })
                    })?
                    .collect::<Result<_, _>>()?;
                Ok(Reply::Present { processes, changed })
            }
            Op::Overview { channel, ended } => Ok(Reply::Overview(self.overview(channel.as_deref(), *ended)?)),
            Op::Agents { channel, names } => {
                let mut agents = Vec::new();
                for name in names {
                    agents.extend(self.rows(Some(channel), Some(name), None)?);
                }
                Ok(Reply::Agents { agents })
            }
        }
    }

    // Agents.

    fn agent(&self, channel: &str, name: &str) -> rusqlite::Result<Option<Agent>> {
        self.tx
            .prepare_cached(
                "SELECT a.incarnation, a.home, p.place, a.session, a.pid, a.started, a.boot, a.state, p.seen_at,
                        a.direct_cursor, a.broadcast_cursor, a.conversation
                 FROM agents a JOIN places p USING (home) WHERE a.channel = ?1 AND a.name = ?2",
            )?
            .query_row(params![channel, name], |r| {
                Ok(Agent {
                    incarnation: r.get(0)?,
                    home: r.get(1)?,
                    place: r.get(2)?,
                    session: r.get(3)?,
                    process: process_of(r, 4)?,
                    state: self.state_of(&r.get::<_, String>(7)?, r.get(8)?),
                    direct_cursor: r.get(9)?,
                    broadcast_cursor: r.get(10)?,
                    conversation: conversation_from(r.get(11)?),
                })
            })
            .optional()
    }

    fn state_of(&self, stored: &str, place_seen_at: i64) -> AgentState {
        match stored {
            "gone" => AgentState::Gone,
            "done" => AgentState::Done,
            _ if self.now - place_seen_at > PLACE_SILENT_MS => AgentState::Unknown,
            "stopped" => AgentState::Stopped,
            "unseen" => AgentState::Unseen,
            _ => AgentState::Live,
        }
    }

    fn join(
        &self,
        channel: &str,
        name: &str,
        session: Option<&str>,
        process: Option<&Process>,
        goal: Option<&str>,
        conversation: &Conversation,
    ) -> Step<Reply> {
        check_name("channel", channel)?;
        check_name("name", name)?;
        if session.is_none() && process.is_none() {
            return Err(invalid("join with a session or a process, so the name has an owner").into());
        }
        let before = self.agent(channel, name)?;
        let mut session = session;
        let last: i64 = self
            .tx
            .query_row("SELECT ifnull(max(seq), 0) FROM messages", [], |r| r.get(0))?;
        let (incarnation, resumed, direct, broadcast) = match &before {
            None => (1, false, last, last),
            Some(old) => {
                // Sub-agents share both with their parent, and are others all the same.
                let same_one = old.conversation == *conversation;
                let same_session = same_one && session.is_some() && old.session.as_deref() == session;
                let same_process =
                    same_one && process.is_some() && old.process.as_ref() == process && old.home == self.request.home;
                if same_process {
                    session = session.or(old.session.as_deref());
                }
                let present = !matches!(old.state, AgentState::Gone | AgentState::Done);
                if present && !same_process && !same_session {
                    return Err(Refusal::NameTaken {
                        name: name.into(),
                        session: old.session.clone(),
                        place: old.place.clone(),
                    }
                    .into());
                }
                // Coming back as the same running process (after a compaction, say) keeps its leases.
                let same = present && (same_process || (same_session && process.is_none() && old.process.is_none()));
                if !same {
                    self.drop_claims(channel, name)?;
                }
                let incarnation = if same { old.incarnation } else { old.incarnation + 1 };
                (
                    incarnation,
                    same_session || same_process,
                    old.direct_cursor,
                    old.broadcast_cursor,
                )
            }
        };
        self.tx.execute(
            "INSERT INTO agents (channel, name, incarnation, home, session, pid, started, boot, state, goal,
                                 direct_cursor, broadcast_cursor, conversation)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'live', ?9, ?10, ?11, ?13)
             ON CONFLICT DO UPDATE SET incarnation = excluded.incarnation, home = excluded.home,
                session = excluded.session, pid = excluded.pid, started = excluded.started,
                boot = excluded.boot, state = 'live', conversation = excluded.conversation,
                ended_at = NULL, waker_told = NULL,
                -- A successor takes over the name and its mail, not what its predecessor was doing.
                goal = CASE WHEN ?12 THEN ifnull(excluded.goal, goal) ELSE excluded.goal END,
                status = CASE WHEN ?12 THEN status END, status_at = CASE WHEN ?12 THEN status_at END",
            params![
                channel,
                name,
                incarnation,
                self.request.home,
                session,
                process.map(|p| p.pid),
                process.map(|p| p.started),
                process.map(|p| p.boot.as_str()),
                goal,
                direct,
                broadcast,
                resumed,
                conversation_name(conversation)
            ],
        )?;
        let unread = self.tx.query_row(
            "SELECT (SELECT count(*) FROM messages WHERE channel = ?1 AND recipient = ?2 AND seq > ?3)
                  + (SELECT count(*) FROM messages
                     WHERE channel = ?1 AND recipient IS NULL AND seq > ?4 AND sender <> ?2)",
            params![channel, name, direct, broadcast],
            |r| r.get(0),
        )?;
        let actor = Actor {
            channel: channel.into(),
            name: name.into(),
            incarnation,
        };
        Ok(Reply::Joined { actor, resumed, unread })
    }

    /// Who is speaking. An agent whose process has ended may still be heard: its last words can
    /// arrive after its death, from a place that was cut off.
    fn speaker(&self, actor: &Actor) -> Step<Agent> {
        let Some(agent) = self.agent(&actor.channel, &actor.name)? else {
            return Err(Refusal::NotJoined {
                name: actor.name.clone(),
            }
            .into());
        };
        if agent.incarnation != actor.incarnation {
            return Err(Refusal::Superseded {
                name: actor.name.clone(),
            }
            .into());
        }
        if agent.state == AgentState::Done {
            return Err(Refusal::Finished {
                name: actor.name.clone(),
            }
            .into());
        }
        Ok(agent)
    }

    /// A speaker that can hold leases: not one whose process has ended.
    fn worker(&self, actor: &Actor) -> Step<Agent> {
        let agent = self.speaker(actor)?;
        if agent.state == AgentState::Gone {
            return Err(Refusal::NotJoined {
                name: actor.name.clone(),
            }
            .into());
        }
        Ok(agent)
    }

    fn recipient(&self, channel: &str, name: &str) -> Step<AgentState> {
        match self.agent(channel, name)? {
            Some(agent) => Ok(agent.state),
            None => Err(Refusal::NoSuchRecipient { name: name.into() }.into()),
        }
    }

    fn depart(&self, channel: &str, name: &str, state: AgentState) -> Step<()> {
        let stored = if state == AgentState::Done { "done" } else { "gone" };
        self.tx.execute(
            "UPDATE agents SET state = ?3, ended_at = ifnull(ended_at, ?4) WHERE channel = ?1 AND name = ?2",
            params![channel, name, stored, self.now],
        )?;
        self.drop_claims(channel, name)
    }

    fn drop_claims(&self, channel: &str, name: &str) -> Step<()> {
        self.tx.execute(
            "DELETE FROM leases WHERE channel = ?1 AND holder = ?2",
            params![channel, name],
        )?;
        self.tx.execute(
            "DELETE FROM turns WHERE channel = ?1 AND name = ?2",
            params![channel, name],
        )?;
        Ok(())
    }

    /// How the turns of this place's agents stand now. Nothing an agent does itself says so: a stopped
    /// one may have left a `cv bus wait` running, which goes on asking.
    fn turns(&self, turns: &Turns) -> Step<bool> {
        let key = |actor: &'_ Actor| (actor.channel.clone(), actor.name.clone(), actor.incarnation);
        let working: BTreeSet<_> = turns.working.iter().map(key).collect();
        let stopped: BTreeSet<_> = turns.stopped.iter().map(key).collect();
        let present: Vec<((String, String, i64), String)> = self
            .tx
            .prepare_cached(
                "SELECT channel, name, incarnation, state FROM agents WHERE home = ?1 AND ended_at IS NULL
                 ORDER BY channel, name",
            )?
            .query_map([&self.request.home], |r| {
                Ok(((r.get(0)?, r.get(1)?, r.get(2)?), r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut changed = false;
        for (who, before) in present {
            let state = if working.contains(&who) {
                "live"
            } else if stopped.contains(&who) {
                "stopped"
            } else {
                "unseen"
            };
            if state == before {
                continue;
            }
            changed = true;
            self.tx.execute(
                "UPDATE agents SET state = ?3, waker_told = CASE WHEN ?3 <> 'live' THEN waker_told END
                 WHERE channel = ?1 AND name = ?2",
                params![who.0, who.1, state],
            )?;
        }
        Ok(changed)
    }

    // What the hub owes.

    /// Tell everyone what the state calls for and they have not been told. It is found by looking at how
    /// things stand and not at what this request changed, so nothing that happened out of sight (a
    /// silence, a restart, an arrival) can leave someone untold. Questions to agents that ended go back
    /// first, then askers hear of stops, both in the order asked; then those who can resume a stopped
    /// agent, by its name. Each of these is mail, which may be owed to somebody in turn.
    fn settle(&self) -> Result<bool, BusError> {
        let mut told = false;
        loop {
            let owed = self.return_questions()? + self.tell_askers()? + self.tell_wakers()?;
            if owed == 0 {
                return Ok(told);
            }
            told = true;
        }
    }

    /// Whoever asked an agent that has ended gets the question back.
    fn return_questions(&self) -> rusqlite::Result<usize> {
        let questions: Vec<(i64, String, String, String, String)> = self
            .tx
            .prepare_cached(
                "SELECT m.seq, m.channel, m.sender, a.name, a.state
                 FROM messages m JOIN agents a ON a.channel = m.channel AND a.name = m.recipient
                 WHERE m.ask_state = 'open' AND a.ended_at IS NOT NULL ORDER BY +m.seq",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?
            .collect::<Result<_, _>>()?;
        for (seq, channel, asker, name, state) in &questions {
            self.tx
                .execute("UPDATE messages SET ask_state = 'bounced' WHERE seq = ?1", [seq])?;
            let why = if state == "done" {
                "has finished"
            } else {
                "is gone: its process ended"
            };
            let body = format!("{name} {why}, so this was not answered");
            self.write(MessageKind::Bounce, channel, name, asker, *seq, &body)?;
        }
        Ok(questions.len())
    }

    /// Whoever asked an agent that has stopped hears of it, once for each question.
    fn tell_askers(&self) -> rusqlite::Result<usize> {
        let questions: Vec<(i64, String, String, String)> = self
            .tx
            .prepare_cached(
                "SELECT m.seq, m.channel, m.sender, a.name
                 FROM messages m JOIN agents a ON a.channel = m.channel AND a.name = m.recipient
                                 JOIN places p USING (home)
                 WHERE m.ask_state = 'open' AND NOT m.stop_told AND a.state = 'stopped' AND p.seen_at >= ?1
                 ORDER BY +m.seq",
            )?
            .query_map([self.now - PLACE_SILENT_MS], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        for (seq, channel, asker, name) in &questions {
            self.tx
                .execute("UPDATE messages SET stop_told = 1 WHERE seq = ?1", [seq])?;
            let next = match self.waker(channel, name)? {
                Some(waker) if waker.name == *asker => {
                    self.note_waker_told(channel, name, &waker.name, *seq)?;
                    resume_with(&waker.agent)
                }
                Some(waker) => format!("{} can resume it and has been told", waker.name),
                None => "nobody on the bus can resume it".into(),
            };
            let body = format!("{name} has stopped without answering #{seq}, which stays open; {next}");
            self.write(MessageKind::Notice, channel, name, asker, *seq, &body)?;
        }
        Ok(questions.len())
    }

    /// Whoever can resume a stopped agent hears that something waits for it: once until it works again,
    /// and not of what they said themselves to an agent they were told had stopped.
    fn tell_wakers(&self) -> rusqlite::Result<usize> {
        let stopped: Vec<(String, String, Option<String>, Option<i64>)> = self
            .tx
            .prepare_cached(
                "SELECT channel, name, waker_told, waker_told_of FROM agents a JOIN places p USING (home)
                 WHERE a.state = 'stopped' AND a.conversation LIKE 'sub:%' AND p.seen_at >= ?1 ORDER BY channel, name",
            )?
            .query_map([self.now - PLACE_SILENT_MS], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        let mut told = 0;
        for (channel, name, before, told_of) in stopped {
            let Some(waker) = self.waker(&channel, &name)? else {
                continue;
            };
            // The first message that waits, and whether the one told of is among them.
            let (waiting, still): (Option<i64>, bool) = self
                .tx
                .prepare_cached(
                    "SELECT min(seq) FILTER (WHERE NOT (sender = ?3 AND stop_told)), ifnull(max(seq = ?4), 0)
                     FROM messages WHERE channel = ?1 AND recipient = ?2
                       AND (ask_state = 'open'
                            OR seq > (SELECT direct_cursor FROM agents WHERE channel = ?1 AND name = ?2))",
                )?
                .query_row(params![channel, name, waker.name, told_of], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            if still && before == self.as_told(&channel, &waker.name)? {
                continue;
            }
            let Some(seq) = waiting else { continue };
            self.note_waker_told(&channel, &name, &waker.name, seq)?;
            let next = resume_with(&waker.agent);
            let body = format!("{name} has stopped, and #{seq} waits for it; {next}");
            self.write(MessageKind::Notice, &channel, &name, &waker.name, seq, &body)?;
            told += 1;
        }
        Ok(told)
    }

    fn note_waker_told(&self, channel: &str, name: &str, waker: &str, of: i64) -> rusqlite::Result<()> {
        self.tx.execute(
            "UPDATE agents SET waker_told = ?3, waker_told_of = ?4 WHERE channel = ?1 AND name = ?2",
            params![channel, name, self.as_told(channel, waker)?, of],
        )?;
        Ok(())
    }

    /// Who has `waker`'s name now: a successor was not told what its predecessor was.
    fn as_told(&self, channel: &str, waker: &str) -> rusqlite::Result<Option<String>> {
        self.tx
            .prepare_cached("SELECT name || ' ' || incarnation FROM agents WHERE channel = ?1 AND name = ?2")?
            .query_row([channel, waker], |r| r.get(0))
            .optional()
    }

    /// From the hub to one agent, about another.
    fn write(
        &self,
        kind: MessageKind,
        channel: &str,
        about: &str,
        to: &str,
        re: i64,
        body: &str,
    ) -> rusqlite::Result<()> {
        self.tx.execute(
            "INSERT INTO messages (at, channel, kind, sender, recipient, re, body) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![self.now, channel, kind_name(kind), about, to, re, body],
        )?;
        Ok(())
    }

    /// The main conversation that can resume `name`, if `name` is a sub-agent that has stopped.
    fn waker(&self, channel: &str, name: &str) -> rusqlite::Result<Option<Waker>> {
        let Some(stopped) = self.agent(channel, name)?.filter(|a| a.state == AgentState::Stopped) else {
            return Ok(None);
        };
        let (Conversation::Sub(agent), Some(process)) = (stopped.conversation, stopped.process) else {
            return Ok(None);
        };
        // A process that went on to another session has two main conversations: its own comes first.
        let main: Option<String> = self
            .tx
            .prepare_cached(
                "SELECT name FROM agents WHERE home = ?1 AND pid = ?2 AND started = ?3 AND boot = ?4
                   AND ended_at IS NULL AND channel = ?5 AND conversation = 'main'
                 ORDER BY session IS NOT ?6, name LIMIT 1",
            )?
            .query_row(
                params![
                    stopped.home,
                    process.pid,
                    process.started,
                    process.boot,
                    channel,
                    stopped.session
                ],
                |r| r.get(0),
            )
            .optional()?;
        let Some(name) = main else { return Ok(None) };
        let state = self.agent(channel, &name)?.map_or(AgentState::Gone, |main| main.state);
        Ok(Some(Waker { name, state, agent }))
    }

    /// The answer to a sender, once `seq` is in place.
    fn sent(&self, actor: &Actor, to: Option<&str>, seq: i64, recipient: Option<AgentState>) -> Step<Reply> {
        let waker = match to {
            Some(to) => self.waker(&actor.channel, to)?,
            None => None,
        };
        Ok(Reply::Sent { seq, recipient, waker })
    }

    // Messages.

    #[allow(clippy::too_many_arguments)]
    fn post(
        &self,
        actor: &Actor,
        sender: &Agent,
        kind: MessageKind,
        to: Option<&str>,
        re: Option<i64>,
        body: &str,
        recipient: Option<AgentState>,
    ) -> Step<i64> {
        // The answer tells the sender how the recipient stands. Nobody waits for that of a spooled one.
        let told = recipient == Some(AgentState::Stopped) && !self.request.spooled;
        self.tx.execute(
            "INSERT INTO messages (at, channel, kind, sender, recipient, re, body, session, said_at, ask_state, stop_told)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                self.now,
                actor.channel,
                kind_name(kind),
                actor.name,
                to,
                re,
                body,
                sender.session,
                self.request.said_at,
                (kind == MessageKind::Ask).then_some("open"),
                told
            ],
        )?;
        Ok(self.tx.last_insert_rowid())
    }

    fn reply(&self, actor: &Actor, ask: i64, body: &str) -> Step<Reply> {
        check_body(body)?;
        let sender = self.speaker(actor)?;
        // A bounced question may still be answered by an agent that came back.
        let asker: Option<String> = self
            .tx
            .query_row(
                "UPDATE messages SET ask_state = 'answered'
                 WHERE seq = ?1 AND channel = ?2 AND recipient = ?3 AND ask_state IN ('open', 'bounced')
                 RETURNING sender",
                params![ask, actor.channel, actor.name],
                |r| r.get(0),
            )
            .optional()?;
        let Some(asker) = asker else {
            return Err(Refusal::NotYourAsk { ask }.into());
        };
        let recipient = Some(self.recipient(&actor.channel, &asker)?);
        let seq = self.post(
            actor,
            &sender,
            MessageKind::Reply,
            Some(&asker),
            Some(ask),
            body,
            recipient,
        )?;
        self.sent(actor, Some(&asker), seq, recipient)
    }

    fn inbox(&self, actor: &Actor, direct_only: bool, limit: u32) -> Step<Reply> {
        let me = self.speaker(actor)?;
        let limit = limit.clamp(1, 500) as usize;
        // A broadcast is not news to its sender; a direct message to oneself is mail.
        let mut find = self.tx.prepare_cached(
            "SELECT * FROM (
                SELECT seq, at, kind, sender, recipient, re, body, session, said_at FROM messages
                WHERE channel = ?1 AND recipient = ?2 AND seq > ?3 ORDER BY seq LIMIT ?6)
             UNION ALL
             SELECT * FROM (
                SELECT seq, at, kind, sender, recipient, re, body, session, said_at FROM messages
                WHERE channel = ?1 AND recipient IS NULL AND seq > ?4 AND sender <> ?2 AND NOT ?5
                ORDER BY seq LIMIT ?6)
             ORDER BY seq",
        )?;
        let mut rows = find.query(params![
            actor.channel,
            actor.name,
            me.direct_cursor,
            me.broadcast_cursor,
            direct_only,
            limit as i64 + 1
        ])?;
        let (mut messages, mut bytes, mut more) = (Vec::new(), 0, false);
        while let Some(r) = rows.next()? {
            let message = Message {
                seq: r.get(0)?,
                at: r.get(1)?,
                kind: kind_from(&r.get::<_, String>(2)?),
                from: r.get(3)?,
                to: r.get(4)?,
                re: r.get(5)?,
                body: r.get(6)?,
                session: r.get(7)?,
                said_at: r.get(8)?,
            };
            bytes += serde_json::to_string(&message)?.len();
            if messages.len() == limit || (bytes > PAGE_BYTES && !messages.is_empty()) {
                more = true;
                break;
            }
            messages.push(message);
        }
        Ok(Reply::Inbox { messages, more })
    }

    // Leases.

    fn lock(&self, actor: &Actor, resources: &[String], ttl_ms: i64, intent: Option<&str>) -> Step<Reply> {
        self.worker(actor)?;
        let (channel, me) = (actor.channel.as_str(), actor.name.as_str());
        let wanted = distinct(resources)?;
        if wanted.is_empty() {
            return Err(invalid("name at least one resource").into());
        }
        let expires = self.now + check_ttl(ttl_ms)?;

        let mut queue = Queue::load(self.tx, channel)?;
        // One turn per agent. Asking for the same things keeps it; asking for others starts again.
        if queue.turns.get(me).is_none_or(|turn| turn.resources != wanted) {
            self.tx.execute(
                "DELETE FROM turns WHERE channel = ?1 AND name = ?2",
                params![channel, me],
            )?;
            self.tx.execute(
                "INSERT INTO turns (channel, name, resources, intent, keep_until) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    channel,
                    me,
                    serde_json::to_string(&wanted)?,
                    intent,
                    self.now + QUEUE_KEEP_MS
                ],
            )?;
            queue.turns.insert(
                me.into(),
                Turn {
                    id: self.tx.last_insert_rowid(),
                    resources: wanted.clone(),
                },
            );
        } else {
            self.tx.execute(
                "UPDATE turns SET keep_until = ?3, intent = ?4 WHERE channel = ?1 AND name = ?2",
                params![channel, me, self.now + QUEUE_KEEP_MS, intent],
            )?;
        }

        let deadlocked = queue.held_in_a_circle(me);
        if !deadlocked.is_empty() {
            return Err(Refusal::Deadlock { with: deadlocked }.into());
        }
        let behind = queue.blockers(me);
        if !behind.is_empty() {
            let behind = behind
                .into_iter()
                .map(|(resource, name, holds)| {
                    let sql = if holds {
                        "SELECT intent FROM leases WHERE channel = ?1 AND holder = ?2 AND resource = ?3"
                    } else {
                        "SELECT intent FROM turns WHERE channel = ?1 AND name = ?2 AND ?3 = ?3"
                    };
                    let intent = self.tx.query_row(sql, params![channel, name, resource], |r| r.get(0))?;
                    Ok(Blocker {
                        resource,
                        name,
                        holds,
                        intent,
                    })
                })
                .collect::<rusqlite::Result<_>>()?;
            return Ok(Reply::Queued { behind });
        }

        self.tx.execute(
            "DELETE FROM turns WHERE channel = ?1 AND name = ?2",
            params![channel, me],
        )?;
        for resource in &wanted {
            if queue.holder.contains_key(resource) {
                continue; // Already mine: same fence, extended below.
            }
            let fence: i64 = self.tx.query_row(
                "INSERT INTO fences VALUES (?1, ?2, 1) ON CONFLICT DO UPDATE SET last = last + 1 RETURNING last",
                params![channel, resource],
                |r| r.get(0),
            )?;
            self.tx.execute(
                "INSERT INTO leases VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![channel, resource, me, fence, expires, intent],
            )?;
        }
        self.extend(channel, &wanted, expires)?;
        Ok(Reply::Granted {
            leases: self.leases(channel, &wanted)?,
        })
    }

    fn release(&self, actor: &Actor, resources: &[String]) -> Step<Reply> {
        self.speaker(actor)?;
        let (channel, me) = (&actor.channel, &actor.name);
        let held = self.held(channel, me)?;
        let asked = distinct(resources)?;
        let queued: Option<String> = self
            .tx
            .query_row(
                "SELECT resources FROM turns WHERE channel = ?1 AND name = ?2",
                params![channel, me],
                |r| r.get(0),
            )
            .optional()?;
        let queued: Vec<String> = queued
            .map(|q| serde_json::from_str(&q))
            .transpose()?
            .unwrap_or_default();
        if asked.is_empty() || asked.iter().any(|r| queued.contains(r)) {
            self.tx.execute(
                "DELETE FROM turns WHERE channel = ?1 AND name = ?2",
                params![channel, me],
            )?;
        }
        let ending: Vec<String> = held
            .iter()
            .filter(|r| asked.is_empty() || asked.contains(r))
            .cloned()
            .collect();
        for resource in &ending {
            self.tx.execute(
                "DELETE FROM leases WHERE channel = ?1 AND resource = ?2 AND holder = ?3",
                params![channel, resource, me],
            )?;
        }
        let lost = asked
            .into_iter()
            .filter(|r| !held.contains(r) && !queued.contains(r))
            .collect();
        Ok(Reply::Released {
            resources: ending,
            lost,
        })
    }

    fn held(&self, channel: &str, name: &str) -> rusqlite::Result<BTreeSet<String>> {
        self.tx
            .prepare_cached("SELECT resource FROM leases WHERE channel = ?1 AND holder = ?2")?
            .query_map(params![channel, name], |r| r.get(0))?
            .collect()
    }

    fn extend(&self, channel: &str, resources: &[String], expires: i64) -> rusqlite::Result<()> {
        for resource in resources {
            self.tx.execute(
                "UPDATE leases SET expires_at = max(expires_at, ?3) WHERE channel = ?1 AND resource = ?2",
                params![channel, resource, expires],
            )?;
        }
        Ok(())
    }

    fn leases(&self, channel: &str, resources: &[String]) -> rusqlite::Result<Vec<Lease>> {
        let mut find = self.tx.prepare_cached(
            "SELECT resource, holder, fence, expires_at, intent FROM leases WHERE channel = ?1 AND resource = ?2",
        )?;
        resources
            .iter()
            .map(|resource| find.query_row(params![channel, resource], lease_from))
            .collect()
    }

    // The whole picture.

    fn rows(&self, channel: Option<&str>, name: Option<&str>, ended_after: Option<i64>) -> Step<Vec<AgentRow>> {
        let rows = self
            .tx
            .prepare_cached(
                "SELECT a.channel, a.name, p.place, a.state, p.seen_at, a.session, a.goal, a.status, a.status_at,
                    (SELECT count(*) FROM messages m
                     WHERE m.channel = a.channel AND m.recipient = a.name AND m.seq > a.direct_cursor),
                    a.conversation, a.ended_at
                 FROM agents a JOIN places p USING (home)
                 WHERE (?1 IS NULL OR a.channel = ?1) AND (?2 IS NULL OR a.name = ?2)
                   AND (?3 IS NULL OR a.ended_at IS NULL OR a.ended_at > ?3) ORDER BY a.channel, a.name",
            )?
            .query_map(params![channel, name, ended_after], |r| {
                Ok(AgentRow {
                    channel: r.get(0)?,
                    name: r.get(1)?,
                    place: r.get(2)?,
                    state: self.state_of(&r.get::<_, String>(3)?, r.get(4)?),
                    session: r.get(5)?,
                    goal: r.get(6)?,
                    status: r.get(7)?,
                    status_at: r.get(8)?,
                    unread_direct: r.get(9)?,
                    conversation: conversation_from(r.get(10)?),
                    ended_at: r.get(11)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    fn overview(&self, channel: Option<&str>, ended: bool) -> Step<Overview> {
        let places = self
            .tx
            .prepare("SELECT place, seen_at FROM places ORDER BY place")?
            .query_map([], |r| {
                let seen_at: i64 = r.get(1)?;
                Ok(PlaceRow {
                    place: r.get(0)?,
                    seen_at,
                    silent: self.now - seen_at > PLACE_SILENT_MS,
                })
            })?
            .collect::<Result<_, _>>()?;
        let agents = self.rows(channel, None, (!ended).then_some(self.now - ENDED_SHOWN_MS))?;
        let all: i64 = self.tx.query_row(
            "SELECT count(*) FROM agents WHERE ?1 IS NULL OR channel = ?1",
            [channel],
            |r| r.get(0),
        )?;
        let hidden = all - agents.len() as i64;
        let held: Vec<(String, Lease)> = self
            .tx
            .prepare(
                "SELECT resource, holder, fence, expires_at, intent, channel FROM leases
                 WHERE ?1 IS NULL OR channel = ?1 ORDER BY channel, resource",
            )?
            .query_map([channel], |r| Ok((r.get(5)?, lease_from(r)?)))?
            .collect::<Result<_, _>>()?;
        let mut queues: BTreeMap<String, Queue> = BTreeMap::new();
        let mut leases = Vec::with_capacity(held.len());
        for (channel, lease) in held {
            if !queues.contains_key(&channel) {
                queues.insert(channel.clone(), Queue::load(self.tx, &channel)?);
            }
            let waiting = queues[&channel].waiting_for(&lease.resource);
            leases.push(LeaseRow {
                channel,
                lease,
                waiting,
            });
        }
        // `+seq` keeps SQLite to the index of open questions; in `seq` order it would read every message.
        let open_asks = self
            .tx
            .prepare(
                "SELECT channel, seq, sender, recipient, at, body FROM messages
                 WHERE ask_state = 'open' AND (?1 IS NULL OR channel = ?1) ORDER BY +seq",
            )?
            .query_map([channel], |r| {
                Ok(OpenAsk {
                    channel: r.get(0)?,
                    seq: r.get(1)?,
                    from: r.get(2)?,
                    to: r.get(3)?,
                    at: r.get(4)?,
                    body: r.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        let mut overview = Overview {
            now: self.now,
            places,
            agents,
            leases,
            open_asks,
            hidden,
        };
        for longest in [1_000, 200, 60] {
            if serde_json::to_vec(&overview)?.len() <= OVERVIEW_BYTES {
                break;
            }
            shorten(&mut overview, longest);
        }
        // Then the ones that ended first are left out, and counted.
        while serde_json::to_vec(&overview)?.len() > OVERVIEW_BYTES {
            let mut ended: Vec<i64> = overview.agents.iter().filter_map(|a| a.ended_at).collect();
            if ended.is_empty() {
                break;
            }
            ended.sort_unstable();
            let until = ended[ended.len() / 2];
            let before = overview.agents.len();
            overview.agents.retain(|a| a.ended_at.is_none_or(|at| at > until));
            overview.hidden += (before - overview.agents.len()) as i64;
        }
        Ok(overview)
    }
}

/// Who holds and who waits in one channel.
struct Queue {
    holder: BTreeMap<String, String>,
    turns: BTreeMap<String, Turn>,
}

impl Queue {
    fn load(tx: &Connection, channel: &str) -> Step<Self> {
        let holder = tx
            .prepare_cached("SELECT resource, holder FROM leases WHERE channel = ?1")?
            .query_map([channel], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        let rows: Vec<(String, i64, String)> = tx
            .prepare_cached("SELECT name, id, resources FROM turns WHERE channel = ?1")?
            .query_map([channel], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut turns = BTreeMap::new();
        for (name, id, resources) in rows {
            turns.insert(
                name,
                Turn {
                    id,
                    resources: serde_json::from_str(&resources)?,
                },
            );
        }
        Ok(Self { holder, turns })
    }

    /// What `name` waits for and does not already hold.
    fn needs<'q>(&'q self, name: &'q str) -> impl Iterator<Item = &'q String> + 'q {
        self.turns
            .get(name)
            .into_iter()
            .flat_map(|turn| &turn.resources)
            .filter(move |r| self.holder.get(*r).map(String::as_str) != Some(name))
    }

    /// The agents holding something `name` waits for.
    fn holders(&self, name: &str) -> BTreeSet<&str> {
        self.needs(name)
            .filter_map(|r| self.holder.get(r))
            .map(String::as_str)
            .collect()
    }

    /// Everyone waiting, in the order they are served: the order they asked, except that an agent
    /// holding what an earlier one waits for comes just before it. So everyone waits only for agents
    /// earlier in this one order, or for a holder that waits for nobody, and never in a circle.
    fn serving_order(&self) -> Vec<&str> {
        fn place<'q>(queue: &'q Queue, name: &'q str, placed: &mut BTreeSet<&'q str>, order: &mut Vec<&'q str>) {
            if !queue.turns.contains_key(name) || !placed.insert(name) {
                return;
            }
            let mut first: Vec<&str> = queue.holders(name).into_iter().collect();
            first.sort_by_key(|holder| queue.turns.get(*holder).map(|turn| turn.id));
            for holder in first {
                place(queue, holder, placed, order);
            }
            order.push(name);
        }
        let mut asked: Vec<(i64, &str)> = self.turns.iter().map(|(name, turn)| (turn.id, name.as_str())).collect();
        asked.sort_unstable();
        let (mut placed, mut order) = (BTreeSet::new(), Vec::with_capacity(asked.len()));
        for (_, name) in asked {
            place(self, name, &mut placed, &mut order);
        }
        order
    }

    /// `(resource, agent, holds)` for each thing between `name` and its grant.
    fn blockers(&self, name: &str) -> Vec<(String, String, bool)> {
        let needs: BTreeSet<&String> = self.needs(name).collect();
        let mut found: Vec<_> = needs
            .iter()
            .filter_map(|r| self.holder.get(*r).map(|holder| ((*r).clone(), holder.clone(), true)))
            .collect();
        let held = found.len();
        for other in self.serving_order().into_iter().take_while(|other| *other != name) {
            let shared = self.needs(other).filter(|r| needs.contains(r));
            found.extend(shared.map(|r| (r.clone(), other.to_owned(), false)));
        }
        found[held..].sort_unstable();
        found
    }

    /// The other agents in a circle of holders through `name`, each waiting for what the next holds.
    /// Only the one asking can close such a circle, since whoever is granted something waits for
    /// nothing; and [`Self::serving_order`] rules out every other kind.
    fn held_in_a_circle(&self, name: &str) -> Vec<String> {
        fn walk<'q>(
            queue: &'q Queue,
            at: &'q str,
            home: &str,
            seen: &mut BTreeSet<&'q str>,
            path: &mut Vec<String>,
        ) -> bool {
            for next in queue.holders(at) {
                if next == home {
                    return true;
                }
                if seen.insert(next) {
                    path.push(next.to_owned());
                    if walk(queue, next, home, seen, path) {
                        return true;
                    }
                    path.pop();
                }
            }
            false
        }
        let mut path = Vec::new();
        if walk(self, name, name, &mut BTreeSet::new(), &mut path) {
            path
        } else {
            Vec::new()
        }
    }

    fn waiting_for(&self, resource: &str) -> Vec<String> {
        let mut waiting: Vec<(i64, &String)> = self
            .turns
            .iter()
            .filter(|(name, turn)| {
                turn.resources.iter().any(|r| r == resource) && self.holder.get(resource) != Some(name)
            })
            .map(|(name, turn)| (turn.id, name))
            .collect();
        waiting.sort_unstable();
        waiting.into_iter().map(|(_, name)| name.clone()).collect()
    }
}

fn distinct(resources: &[String]) -> Result<Vec<String>, Refusal> {
    for resource in resources {
        if resource.is_empty() || resource.len() > 1024 || resource.chars().any(char::is_control) {
            return Err(invalid(format!("not a resource name: {resource:?}")));
        }
    }
    Ok(resources.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect())
}

/// Cut every free text to `longest` bytes, marked with an ellipsis.
fn shorten(overview: &mut Overview, longest: usize) {
    let agents = overview.agents.iter_mut().flat_map(|a| [&mut a.goal, &mut a.status]);
    let leases = overview.leases.iter_mut().map(|l| &mut l.lease.intent);
    let asks = overview.open_asks.iter_mut().map(|q| &mut q.body);
    for text in agents.chain(leases).flatten().chain(asks) {
        if text.len() > longest {
            text.truncate(text.floor_char_boundary(longest));
            text.push('…');
        }
    }
}

fn check_ttl(ttl_ms: i64) -> Result<i64, Refusal> {
    if (1..=MAX_TTL_MS).contains(&ttl_ms) {
        Ok(ttl_ms)
    } else {
        Err(invalid(format!(
            "a lease lasts 1 to {MAX_TTL_MS} ms, not {ttl_ms}; renew a longer one"
        )))
    }
}

fn process_of(r: &Row<'_>, at: usize) -> rusqlite::Result<Option<Process>> {
    let (pid, started, boot): (Option<i64>, Option<i64>, Option<String>) = (r.get(at)?, r.get(at + 1)?, r.get(at + 2)?);
    Ok(pid
        .zip(started)
        .zip(boot)
        .map(|((pid, started), boot)| Process { pid, started, boot }))
}

fn lease_from(r: &Row<'_>) -> rusqlite::Result<Lease> {
    Ok(Lease {
        resource: r.get(0)?,
        holder: r.get(1)?,
        fence: r.get(2)?,
        expires_at: r.get(3)?,
        intent: r.get(4)?,
    })
}

/// As it is stored: `main`, `sub:<id>`, or nothing.
fn conversation_name(conversation: &Conversation) -> String {
    match conversation {
        Conversation::Main => "main".into(),
        Conversation::Sub(id) => format!("sub:{id}"),
        Conversation::Unknown => String::new(),
    }
}

fn conversation_from(stored: String) -> Conversation {
    match stored.strip_prefix("sub:") {
        Some(id) => Conversation::Sub(id.into()),
        None if stored == "main" => Conversation::Main,
        None => Conversation::Unknown,
    }
}

fn resume_with(agent: &str) -> String {
    format!("to resume it, SendMessage to {agent} and tell it to run cv bus inbox")
}

fn kind_name(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Say => "say",
        MessageKind::Ask => "ask",
        MessageKind::Reply => "reply",
        MessageKind::Bounce => "bounce",
        MessageKind::Notice => "notice",
    }
}

fn kind_from(name: &str) -> MessageKind {
    match name {
        "ask" => MessageKind::Ask,
        "reply" => MessageKind::Reply,
        "bounce" => MessageKind::Bounce,
        "notice" => MessageKind::Notice,
        _ => MessageKind::Say,
    }
}

#[cfg(test)]
mod against_model;
#[cfg(test)]
mod tests;

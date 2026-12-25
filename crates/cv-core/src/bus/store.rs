//! The hub's state and its rules. [`Bus::apply`] is the only way in: one request, one transaction.
//! The caller supplies the wall clock, so tests decide what time it is.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};

use super::model::*;

const SCHEMA_VERSION: i64 = 2;
/// How long an answered operation can still be resent and recognised.
const OPS_KEEP_MS: i64 = 14 * DAY_MS;
const DAY_MS: i64 = 86_400_000;
/// An answer that says that somebody has stopped counts for this long as on its way. Unless its reader has
/// said by then that it arrived, they are owed a notice.
const ON_ITS_WAY_MS: i64 = 10_000;
/// An inbox answer stops growing here, as JSON, so that it fits one line of the wire.
const PAGE_BYTES: usize = 512 * 1024;
/// No answer is longer: a line of the wire, less what goes around the answer.
const ANSWER_BYTES: usize = MAX_LINE - 1024;
/// The longest name of a resource, a session or a harness's id.
const MAX_NAME_BYTES: usize = 1024;
/// What one agent may hold or ask for at once, and the length of all their names. Every answer about
/// them fits a line.
const MAX_THINGS: usize = 256;
const MAX_THINGS_BYTES: usize = 64 * 1024;
/// How much of what is in the way of a turn is named, and how long the reasons given for it are.
const BLOCKERS_SHOWN: usize = 50;
const REASON_BYTES: usize = 200;
/// An overview over this many bytes of JSON has its long texts cut, for the same reason.
const OVERVIEW_BYTES: usize = 900 * 1024;

/// What makes answers fast and changes none. An older cv on the same database keeps them up unawares, so
/// they are added wherever they are missing and need no new version.
const INDEXES: &str = "
CREATE INDEX IF NOT EXISTS agents_main ON agents(home, pid) WHERE ended_at IS NULL AND conversation = 'main';
";

const SCHEMA: &str = r#"
CREATE TABLE clock (one INTEGER PRIMARY KEY CHECK (one = 1), now INTEGER NOT NULL);
INSERT INTO clock VALUES (1, 0);
CREATE TABLE identity (one INTEGER PRIMARY KEY CHECK (one = 1), db TEXT NOT NULL);
CREATE TABLE places (
    id INTEGER PRIMARY KEY, home TEXT NOT NULL UNIQUE, machine TEXT NOT NULL, place TEXT NOT NULL UNIQUE,
    seen_at INTEGER NOT NULL
);
-- What was answered to each operation, and under `At::grant_of` what each turn was granted.
CREATE TABLE ops (op_id TEXT PRIMARY KEY, reply TEXT NOT NULL, at INTEGER NOT NULL) WITHOUT ROWID;
CREATE INDEX ops_at ON ops(at);
CREATE TABLE agents (
    channel TEXT NOT NULL, name TEXT NOT NULL, incarnation INTEGER NOT NULL, home TEXT NOT NULL,
    session TEXT, pid INTEGER, started INTEGER, boot TEXT,
    conversation TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('live', 'stopped', 'unseen', 'gone', 'done')),
    -- Null for as long as its process runs.
    ended_at INTEGER CHECK ((ended_at IS NULL) = (state NOT IN ('gone', 'done'))),
    -- Which run knows that something waits for it, `<name> <incarnation>`, and which message that was.
    -- It holds until this agent is seen working, and only while that message still waits. The number is
    -- negative while it was said in an answer that may not have arrived.
    waker_told TEXT, waker_told_of INTEGER,
    goal TEXT, status TEXT, status_at INTEGER,
    direct_cursor INTEGER NOT NULL, broadcast_cursor INTEGER NOT NULL,
    PRIMARY KEY (channel, name)
) WITHOUT ROWID;
-- How the runs ended whose name somebody else has taken up.
CREATE TABLE earlier (
    channel TEXT NOT NULL, name TEXT NOT NULL, incarnation INTEGER NOT NULL, home TEXT NOT NULL,
    session TEXT, conversation TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('gone', 'done')), ended_at INTEGER NOT NULL,
    goal TEXT, status TEXT, status_at INTEGER,
    PRIMARY KEY (channel, name, incarnation)
) WITHOUT ROWID;
CREATE VIEW runs AS
    SELECT channel, name, incarnation, 0 AS superseded, home, session, conversation, state, ended_at,
           goal, status, status_at, direct_cursor FROM agents
    UNION ALL
    SELECT channel, name, incarnation, 1, home, session, conversation, state, ended_at,
           goal, status, status_at, NULL FROM earlier;
CREATE INDEX agents_process ON agents(home, pid) WHERE ended_at IS NULL;
CREATE INDEX agents_stopped ON agents(channel, name) WHERE state = 'stopped';
CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, channel TEXT NOT NULL, kind TEXT NOT NULL,
    sender TEXT NOT NULL, recipient TEXT, re INTEGER REFERENCES messages(seq), body TEXT NOT NULL, session TEXT,
    said_at INTEGER, ask_state TEXT CHECK (ask_state IN ('open', 'answered', 'bounced', 'moot')),
    -- Which run of its sender knows that the recipient had stopped: once, however often it stops.
    -- Negative while it was said in an answer that may not have arrived.
    stop_told INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX messages_to ON messages(channel, recipient, seq);
CREATE INDEX messages_open ON messages(channel, recipient) WHERE ask_state = 'open';
-- One namespace for the whole hub, as `At::stored` names things. `turn` is the last turn that asked for
-- it, which only an older cv on this database reads.
CREATE TABLE leases (
    resource TEXT PRIMARY KEY, turn INTEGER NOT NULL, channel TEXT NOT NULL, holder TEXT NOT NULL,
    fence INTEGER NOT NULL, expires_at INTEGER NOT NULL, intent TEXT
) WITHOUT ROWID;
CREATE INDEX leases_holder ON leases(channel, holder);
CREATE TABLE fences (resource TEXT PRIMARY KEY, last INTEGER NOT NULL) WITHOUT ROWID;
-- Leases that ran out, until their holder has heard of it.
CREATE TABLE lapsed (
    channel TEXT NOT NULL, name TEXT NOT NULL, resource TEXT NOT NULL, PRIMARY KEY (channel, name, resource)
) WITHOUT ROWID;
-- A turn is never begun twice: its number is new, and once the row is gone it is over for all who ask.
CREATE TABLE turns (
    id INTEGER PRIMARY KEY AUTOINCREMENT, channel TEXT NOT NULL, name TEXT NOT NULL, resources TEXT NOT NULL,
    ttl_ms INTEGER NOT NULL, intent TEXT, keep_until INTEGER NOT NULL, UNIQUE (channel, name)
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
impl From<BusError> for Stop {
    fn from(e: BusError) -> Self {
        Stop::Fault(e)
    }
}
type Step<T> = Result<T, Stop>;

pub struct Bus {
    conn: Connection,
    db: String,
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

    /// Read the newest messages from a local `bus.db` without opening a write transaction or
    /// creating the file. `limit` is clamped to `1..=500`.
    pub fn recent_messages(
        path: &Path,
        channel: Option<&str>,
        since_seq: Option<i64>,
        limit: usize,
    ) -> Result<Vec<BusMessageRow>, BusError> {
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = match Connection::open_with_flags(path, flags) {
            Ok(c) => c,
            Err(rusqlite::Error::SqliteFailure(err, _)) if err.code == rusqlite::ErrorCode::CannotOpen => {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e.into()),
        };
        conn.busy_timeout(std::time::Duration::from_secs(2))?;
        match conn.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? {
            0 => return Ok(Vec::new()),
            SCHEMA_VERSION => {}
            found => return Err(BusError::Version { found }),
        }
        let capped = limit.clamp(1, 500) as i64;
        let mut stmt = conn.prepare(
            "SELECT seq, at, channel, kind, sender, recipient, re, body, session, said_at, ask_state
               FROM messages
              WHERE (?1 IS NULL OR channel = ?1)
                AND (?2 IS NULL OR seq > ?2)
              ORDER BY seq DESC
              LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(params![channel, since_seq, capped], |r| {
                let kind_str: String = r.get(3)?;
                Ok(BusMessageRow {
                    channel: r.get(2)?,
                    message: Message {
                        seq: r.get(0)?,
                        at: r.get(1)?,
                        kind: kind_from(&kind_str),
                        from: r.get(4)?,
                        to: r.get(5)?,
                        re: r.get(6)?,
                        body: r.get(7)?,
                        session: r.get(8)?,
                        said_at: r.get(9)?,
                    },
                    ask_state: r.get(10)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    fn init(mut conn: Connection) -> Result<Self, BusError> {
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match tx.pragma_query_value(None, "user_version", |r| r.get(0))? {
            0 => {
                tx.execute_batch(SCHEMA)?;
                tx.execute(
                    "INSERT INTO identity VALUES (1, ?1)",
                    [uuid::Uuid::new_v4().to_string()],
                )?;
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            SCHEMA_VERSION => {}
            found => return Err(BusError::Version { found }),
        }
        tx.execute_batch(INDEXES)?;
        let db = tx.query_row("SELECT db FROM identity", [], |r| r.get(0))?;
        tx.commit()?;
        Ok(Self { conn, db })
    }

    /// Apply one request. An error means it was not applied. A refusal undoes all that was asked, and
    /// keeps only what any request brings: the time, what has lapsed by then, and that the place was
    /// heard. A turn the agent already had stays. A place that may not speak brings nothing. Once
    /// answered, whatever changed something survives a power cut.
    pub fn apply(&mut self, request: &Request, wall_ms: i64) -> Result<Applied, BusError> {
        if request.v != PROTOCOL {
            return Ok(Outcome::Refused(Refusal::Version {
                asked: request.v,
                speaks: PROTOCOL,
            })
            .into());
        }
        if request.home.is_empty() {
            return Ok(Outcome::Refused(invalid("the request does not say which home it is from")).into());
        }
        if request.home.len() > 4 * MAX_NAME_BYTES || request.place.len() > 128 {
            return Ok(Outcome::Refused(invalid("the name of its place or home is too long")).into());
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
        tx.execute(
            "INSERT OR IGNORE INTO lapsed SELECT channel, holder, resource FROM leases WHERE expires_at <= ?1",
            [now],
        )?;
        tx.execute("DELETE FROM leases WHERE expires_at <= ?1", [now])?;
        tx.execute("DELETE FROM turns WHERE keep_until <= ?1", [now])?;
        // How the turns of a silent place's agents stood is old news: it must look again.
        tx.execute(
            "UPDATE agents SET state = 'unseen' WHERE home = ?1 AND ended_at IS NULL
               AND EXISTS (SELECT 1 FROM places WHERE home = ?1 AND seen_at < ?2)",
            params![request.home, now - PLACE_SILENT_MS],
        )?;
        tx.execute(
            "INSERT INTO places (home, machine, place, seen_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (home) DO UPDATE SET place = excluded.place, seen_at = excluded.seen_at",
            params![request.home, machine_of(&request.home), request.place, now],
        )?;
        // These may be repeated: they say how things are to be, and not what to do once.
        let repeatable = matches!(request.op, Op::Presence { .. } | Op::Collect { .. } | Op::Renew { .. });
        let mut remembered = !request.op.is_read() && !repeatable;
        let mut op = Cow::Borrowed(&request.op);
        if remembered {
            match (&request.op, earlier_answer(&tx, &request.op_id)?) {
                (_, None) => {}
                // It has its turn, and asks how that stands now.
                (Op::Lock { actor, .. }, Some(Reply::Granted { turn, .. } | Reply::Queued { turn, .. })) => {
                    let actor = actor.clone();
                    op = Cow::Owned(Op::Collect { actor, turn });
                    remembered = false;
                }
                (_, Some(reply)) => {
                    let at = At {
                        tx: &tx,
                        now,
                        request,
                        db: &self.db,
                    };
                    let told = at.settle()?;
                    tx.commit()?;
                    let outcome = Outcome::Ok(reply);
                    return Ok(Applied { outcome, told });
                }
            }
        }
        let savepoint = tx.savepoint()?;
        let outcome = match (At {
            tx: &savepoint,
            now,
            request,
            db: &self.db,
        })
        .run(&op)
        .and_then(fits_a_line)
        {
            Ok(reply) => {
                if remembered {
                    remember(&savepoint, &request.op_id, &reply, now)?;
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
                        remember(&tx, &request.op_id, &reply, now)?;
                        Outcome::Ok(reply)
                    }
                    None => Outcome::Refused(refusal),
                }
            }
            Err(Stop::Fault(error)) => return Err(error),
        };
        let told = At {
            tx: &tx,
            now,
            request,
            db: &self.db,
        }
        .settle()?;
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
        tx.execute("UPDATE earlier SET ended_at = ?1 WHERE ended_at > ?1", [now])?;
        tx.execute("UPDATE ops SET at = ?1 WHERE at > ?1", [now])?;
        // How long an answer has been on its way can no longer be told.
        tx.execute(
            "UPDATE messages SET stop_told = 0 WHERE ask_state = 'open' AND stop_told < 0",
            [],
        )?;
        tx.execute("UPDATE agents SET waker_told = NULL WHERE waker_told LIKE '% -%'", [])?;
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

/// Asked before anything is committed: a refusal says that nothing was done.
fn fits_a_line(reply: Reply) -> Step<Reply> {
    let bytes = serde_json::to_vec(&reply)?.len();
    if bytes > ANSWER_BYTES {
        let reason =
            format!("the answer would be {bytes} bytes, over the {ANSWER_BYTES} that fit; ask for less at once");
        return Err(invalid(reason).into());
    }
    Ok(reply)
}

fn remember(tx: &Connection, op_id: &str, reply: &Reply, now: i64) -> Result<(), BusError> {
    tx.execute(
        "INSERT INTO ops VALUES (?1, ?2, ?3)",
        params![op_id, serde_json::to_string(reply)?, now],
    )?;
    tx.execute("DELETE FROM ops WHERE at < ?1", [now - OPS_KEEP_MS])?;
    Ok(())
}

/// Put a refused spooled operation in its sender's inbox, whichever process has the name now. Not
/// where the name is not its sender's at all: that place keeps it.
fn return_to_sender(
    tx: &Connection,
    request: &Request,
    actor: &Actor,
    text: &str,
    refusal: &Refusal,
    now: i64,
) -> rusqlite::Result<Option<i64>> {
    if matches!(refusal, Refusal::OtherHub { .. } | Refusal::NotYours { .. }) {
        return Ok(None);
    }
    let mut body = format!("the hub refused what was spooled here: {refusal}. It was: {text}");
    body.truncate(body.floor_char_boundary(MAX_BODY_BYTES));
    let told = tx.execute(
        "INSERT INTO messages (at, channel, kind, sender, recipient, body)
         SELECT ?1, channel, 'bounce', ?2, name, ?3 FROM agents WHERE channel = ?4 AND name = ?5",
        params![now, format!("place:{}", request.place), body, actor.channel, actor.name],
    )?;
    Ok((told == 1).then(|| tx.last_insert_rowid()))
}

fn earlier_answer(tx: &Connection, op_id: &str) -> Result<Option<Reply>, BusError> {
    let reply: Option<String> = tx
        .query_row("SELECT reply FROM ops WHERE op_id = ?1", [op_id], |r| r.get(0))
        .optional()?;
    Ok(reply.map(|reply| serde_json::from_str(&reply)).transpose()?)
}

fn invalid(reason: impl Into<String>) -> Refusal {
    Refusal::Invalid { reason: reason.into() }
}

/// A home is `<machine>:<directory>`: two homes on one machine have the same files.
fn machine_of(home: &str) -> &str {
    home.split_once(':').map_or(home, |(machine, _)| machine)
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
    check_length(body)
}

fn check_length(body: &str) -> Result<(), Refusal> {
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

/// Who was told that something waits for an agent `a`, and when that was said, while it still waits.
type Told = Option<(String, i64)>;
const TOLD: &str = "a.waker_told, (SELECT m.at FROM messages m WHERE m.seq = a.waker_told_of
    AND m.channel = a.channel AND m.recipient = a.name AND (m.ask_state = 'open' OR m.seq > a.direct_cursor))";

fn told_from(r: &Row<'_>, at: usize) -> rusqlite::Result<Told> {
    let (who, when): (Option<String>, Option<i64>) = (r.get(at)?, r.get(at + 1)?);
    Ok(who.zip(when))
}

/// What the conversations of one process and session share: home, pid, start, boot and session. Without a
/// process it is nobody's family.
type Family = (String, Option<i64>, Option<i64>, Option<String>, Option<String>);
/// Which conversation an agent `a` is, and its family.
type Stopped = (Conversation, Family);
const STOPPED: &str = "a.conversation, a.home, a.pid, a.started, a.boot, a.session";

fn stopped_from(r: &Row<'_>, at: usize) -> rusqlite::Result<Stopped> {
    let family = (
        r.get(at + 1)?,
        r.get(at + 2)?,
        r.get(at + 3)?,
        r.get(at + 4)?,
        r.get(at + 5)?,
    );
    Ok((conversation_from(r.get(at)?), family))
}

struct Turn {
    id: i64,
    resources: BTreeSet<String>,
    ttl_ms: i64,
    intent: Option<String>,
}

struct Held {
    who: Who,
    intent: Option<String>,
}

/// One operation in progress.
struct At<'a> {
    tx: &'a Connection,
    now: i64,
    request: &'a Request,
    db: &'a str,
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
                // The last word of one that was cut off may come after a successor took its name.
                let earlier = self.tx.execute(
                    "UPDATE earlier SET state = 'done', status = ?4, status_at = ?5
                     WHERE channel = ?1 AND name = ?2 AND incarnation = ?3 AND state = 'gone' AND home = ?6 AND ?7",
                    params![
                        actor.channel,
                        actor.name,
                        actor.incarnation,
                        summary,
                        self.now,
                        self.request.home,
                        actor.db == self.db
                    ],
                )?;
                if earlier == 1 {
                    return Ok(Reply::Done);
                }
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
                heard,
            } => {
                self.speaker(actor)?;
                if let Some(seq) = heard {
                    self.answer_arrived(actor, *seq)?;
                }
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
            Op::Collect { actor, turn } => self.collect(actor, *turn),
            Op::Renew {
                actor,
                resources,
                ttl_ms,
            } => {
                self.worker(actor)?;
                let expires = self.now + check_ttl(*ttl_ms)?;
                let held = self.held(&actor.into())?;
                let wanted = if resources.is_empty() {
                    held.clone()
                } else {
                    self.stored(Some(&actor.channel), resources)?
                };
                let ended = self.shown(wanted.difference(&held))?;
                if !ended.is_empty() {
                    return Err(Refusal::NotHeld { resources: ended }.into());
                }
                self.extend(&wanted, expires)?;
                Ok(Reply::Renewed {
                    leases: self.leases(&wanted)?,
                })
            }
            Op::Release { actor, resources } => self.release(actor, resources),
            Op::Check {
                channel,
                resource,
                fence,
            } => {
                let resource = self.stored(channel.as_deref(), std::slice::from_ref(resource))?;
                let live = match resource.first() {
                    Some(resource) => self.is_live(resource, *fence)?,
                    None => false,
                };
                Ok(Reply::Checked { live })
            }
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
                let places = self
                    .tx
                    .prepare_cached("SELECT place FROM places WHERE machine = ?1 ORDER BY id")?
                    .query_map([machine_of(&self.request.home)], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok(Reply::Present {
                    db: self.db.to_owned(),
                    processes,
                    changed,
                    places,
                })
            }
            Op::Overview { channel, ended } => Ok(Reply::Overview(self.overview(channel.as_deref(), *ended)?)),
            Op::Agents { channel, runs } => {
                let (mut agents, mut bytes) = (Vec::new(), 0);
                for run in runs {
                    let mut found = self.rows(Some(channel), Some(&run.name), None)?;
                    // The last is whoever has the name now.
                    found.retain(|row| run.incarnation.is_none_or(|wanted| wanted == row.incarnation));
                    let found = found.pop();
                    bytes += serde_json::to_vec(&found)?.len() + 1;
                    if bytes > PAGE_BYTES && !agents.is_empty() {
                        break;
                    }
                    agents.push(found);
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
        if channel.contains(':') {
            return Err(invalid(format!("a channel's name has no colon: {channel:?}")).into());
        }
        check_name("name", name)?;
        if name.contains('@') {
            return Err(invalid(format!(
                "an agent's name has no @, which tells its runs apart: {name:?}"
            ))
            .into());
        }
        if session.is_none() && process.is_none() {
            return Err(invalid("join with a session or a process, so the name has an owner").into());
        }
        check_length(goal.unwrap_or_default())?;
        let sub = match conversation {
            Conversation::Sub(id) => id,
            _ => "",
        };
        let boot = process.map_or("", |process| &process.boot);
        for id in [session.unwrap_or_default(), sub, boot] {
            if id.len() > MAX_NAME_BYTES || id.chars().any(char::is_control) {
                return Err(invalid(format!("not the id of a session, an agent or a boot: {id:?}")).into());
            }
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
                // One that joined before anything told what it was may say later that it is the main one.
                let turns_out = old.conversation == Conversation::Unknown && *conversation == Conversation::Main;
                let same_process = (same_one || turns_out)
                    && process.is_some()
                    && old.process.as_ref() == process
                    && old.home == self.request.home;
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
                    self.tx.execute(
                        "INSERT INTO earlier
                         SELECT channel, name, incarnation, home, session, conversation,
                                iif(ended_at IS NULL, 'gone', state), ifnull(ended_at, ?3), goal, status, status_at
                         FROM agents WHERE channel = ?1 AND name = ?2",
                        params![channel, name, self.now],
                    )?;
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
                -- A successor takes over the name and its mail, not what its predecessor was doing. Nor does
                -- one that goes on after `done` come with the result of what it finished.
                goal = CASE WHEN ?12 THEN ifnull(excluded.goal, goal) ELSE excluded.goal END,
                status = CASE WHEN ?12 AND state <> 'done' THEN status END,
                status_at = CASE WHEN ?12 AND state <> 'done' THEN status_at END",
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
            db: self.db.to_owned(),
            channel: channel.into(),
            name: name.into(),
            incarnation,
        };
        Ok(Reply::Joined { actor, resumed, unread })
    }

    /// Who is speaking: from the database it joined, and from the home it joined from. An agent whose process has ended may still be heard: its last words can
    /// arrive after its death, from a place that was cut off.
    fn speaker(&self, actor: &Actor) -> Step<Agent> {
        if actor.db != self.db {
            return Err(Refusal::OtherHub {
                name: actor.name.clone(),
            }
            .into());
        }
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
        if agent.home != self.request.home {
            return Err(Refusal::NotYours {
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
        self.tx.execute(
            "DELETE FROM lapsed WHERE channel = ?1 AND name = ?2",
            params![channel, name],
        )?;
        Ok(())
    }

    /// How the turns of this place's agents stand now. Nothing an agent does itself says so: a stopped
    /// one may have left a `cv bus wait` running, which goes on asking.
    fn turns(&self, turns: &Turns) -> Step<bool> {
        let key = |actor: &'_ Actor| (actor.channel.clone(), actor.name.clone(), actor.incarnation);
        let ours = |actor: &&Actor| actor.db == self.db;
        let working: BTreeSet<_> = turns.working.iter().filter(ours).map(key).collect();
        let stopped: BTreeSet<_> = turns.stopped.iter().filter(ours).map(key).collect();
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

    /// Whoever asked an agent that has stopped hears of it: each run once for each question.
    fn tell_askers(&self) -> rusqlite::Result<usize> {
        let questions: Vec<(i64, String, String, String)> = self
            .tx
            .prepare_cached(
                "SELECT m.seq, m.channel, m.sender, a.name
                 FROM messages m JOIN agents a ON a.channel = m.channel AND a.name = m.recipient
                                 JOIN places p USING (home)
                                 JOIN agents s ON s.channel = m.channel AND s.name = m.sender
                 WHERE m.ask_state = 'open' AND a.state = 'stopped' AND p.seen_at >= ?1
                   AND m.stop_told <> s.incarnation AND NOT (m.stop_told = -s.incarnation AND m.at > ?2)
                 ORDER BY +m.seq",
            )?
            .query_map([self.now - PLACE_SILENT_MS, self.now - ON_ITS_WAY_MS], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<Result<_, _>>()?;
        for (seq, channel, asker, name) in &questions {
            self.tx.execute(
                "UPDATE messages SET stop_told = (SELECT incarnation FROM agents WHERE channel = ?2 AND name = ?3)
                 WHERE seq = ?1",
                params![seq, channel, asker],
            )?;
            let next = match self.waker(channel, name)? {
                Some((waker, run)) if waker.name == *asker => {
                    self.note_waker_told(channel, name, &as_told(&waker, run), *seq)?;
                    resume_with(&waker.agent)
                }
                Some((waker, _)) => format!("{} can resume it and has been told", waker.name),
                None => "nobody on the bus can resume it".into(),
            };
            let body = format!("{name} has stopped without answering #{seq}, which stays open; {next}");
            self.write(MessageKind::Notice, channel, name, asker, *seq, &body)?;
        }
        Ok(questions.len())
    }

    /// Whoever can resume a stopped agent hears that something waits for it: once until it works again.
    fn tell_wakers(&self) -> rusqlite::Result<usize> {
        let stopped: Vec<(String, String, Told, Stopped)> = self
            .tx
            .prepare_cached(&format!(
                // Two questions, each with its index. With `OR` in one, SQLite would read all the mail that
                // each of them ever had.
                "SELECT channel, name, {TOLD}, {STOPPED} FROM agents a JOIN places p USING (home)
                 WHERE a.state = 'stopped' AND a.conversation LIKE 'sub:%' AND p.seen_at >= ?1
                   AND (EXISTS (SELECT 1 FROM messages m WHERE m.channel = a.channel AND m.recipient = a.name
                                AND m.seq > a.direct_cursor)
                        OR EXISTS (SELECT 1 FROM messages m INDEXED BY messages_open
                                   WHERE m.channel = a.channel AND m.recipient = a.name AND m.ask_state = 'open'))
                 ORDER BY channel, name"
            ))?
            .query_map([self.now - PLACE_SILENT_MS], |r| {
                Ok((r.get(0)?, r.get(1)?, told_from(r, 2)?, stopped_from(r, 4)?))
            })?
            .collect::<Result<_, _>>()?;
        // Hundreds of them may have one parent, which is looked up once.
        let mut mains = BTreeMap::new();
        let mut told = 0;
        for (channel, name, before, (conversation, family)) in stopped {
            let key = (channel, family);
            if !mains.contains_key(&key) {
                let main = self.main_of(&key.0, &key.1)?;
                mains.insert(key.clone(), main);
            }
            let (Some((main, state, run)), Conversation::Sub(agent)) = (&mains[&key], conversation) else {
                continue;
            };
            let channel = key.0;
            let (waker, run) = (
                Waker {
                    name: main.clone(),
                    state: *state,
                    agent,
                },
                *run,
            );
            if self.knows(&waker, run, &before) {
                continue;
            }
            let waiting: Option<i64> = self
                .tx
                .prepare_cached(
                    "SELECT min(seq) FROM (
                        SELECT min(seq) AS seq FROM messages INDEXED BY messages_open
                        WHERE channel = ?1 AND recipient = ?2 AND ask_state = 'open'
                        UNION ALL
                        SELECT min(seq) FROM messages WHERE channel = ?1 AND recipient = ?2
                           AND seq > (SELECT direct_cursor FROM agents WHERE channel = ?1 AND name = ?2))",
                )?
                .query_row([&channel, &name], |r| r.get(0))?;
            let Some(seq) = waiting else { continue };
            self.note_waker_told(&channel, &name, &as_told(&waker, run), seq)?;
            let next = resume_with(&waker.agent);
            let body = format!("{name} has stopped, and #{seq} waits for it; {next}");
            self.write(MessageKind::Notice, &channel, &name, &waker.name, seq, &body)?;
            told += 1;
        }
        Ok(told)
    }

    fn note_waker_told(&self, channel: &str, name: &str, told: &str, of: i64) -> rusqlite::Result<()> {
        self.tx.execute(
            "UPDATE agents SET waker_told = ?3, waker_told_of = ?4 WHERE channel = ?1 AND name = ?2",
            params![channel, name, told, of],
        )?;
        Ok(())
    }

    /// Whether `run` of `waker` knows that something waits for a stopped agent, or an answer that says so is
    /// on its way to it. `before` is what is noted of that agent.
    fn knows(&self, waker: &Waker, run: i64, before: &Told) -> bool {
        let Some((who, at)) = before else { return false };
        *who == as_told(waker, run) || (*who == as_told(waker, -run) && *at > self.now - ON_ITS_WAY_MS)
    }

    /// The answer about message `seq` said that its recipient had stopped, and `actor` has read it.
    fn answer_arrived(&self, actor: &Actor, seq: i64) -> rusqlite::Result<()> {
        self.tx.execute(
            "UPDATE messages SET stop_told = ?4 WHERE seq = ?1 AND channel = ?2 AND sender = ?3 AND stop_told = -?4",
            params![seq, actor.channel, actor.name, actor.incarnation],
        )?;
        // Any answer since the first will do: they all say who has stopped and how to resume it.
        self.tx.execute(
            "UPDATE agents SET waker_told = ?3 || ' ' || ?4
             WHERE channel = ?2 AND waker_told = ?3 || ' ' || -?4 AND waker_told_of <= ?1
               AND name = (SELECT recipient FROM messages WHERE seq = ?1 AND channel = ?2 AND sender = ?3)",
            params![seq, actor.channel, actor.name, actor.incarnation],
        )?;
        Ok(())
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

    /// The main conversation that can resume `name`, if `name` is a sub-agent that has stopped, and which
    /// run that is.
    fn waker(&self, channel: &str, name: &str) -> rusqlite::Result<Option<(Waker, i64)>> {
        let stopped: Option<Stopped> = self
            .tx
            .prepare_cached(&format!(
                "SELECT {STOPPED} FROM agents a JOIN places p USING (home)
                 WHERE a.channel = ?1 AND a.name = ?2 AND a.state = 'stopped' AND p.seen_at >= ?3"
            ))?
            .query_row(params![channel, name, self.now - PLACE_SILENT_MS], |r| {
                stopped_from(r, 0)
            })
            .optional()?;
        let Some((Conversation::Sub(agent), family)) = stopped else {
            return Ok(None);
        };
        let main = self.main_of(channel, &family)?;
        Ok(main.map(|(name, state, run)| (Waker { name, state, agent }, run)))
    }

    /// The main conversation of a process: its name, state and run.
    fn main_of(&self, channel: &str, family: &Family) -> rusqlite::Result<Option<(String, AgentState, i64)>> {
        let (home, pid, started, boot, session) = family;
        // A process that went on to another session has two main conversations: its own comes first.
        self.tx
            .prepare_cached(
                "SELECT a.name, a.state, p.seen_at, a.incarnation FROM agents a JOIN places p USING (home)
                 WHERE a.home = ?1 AND a.pid = ?2 AND a.started = ?3 AND a.boot = ?4
                   AND a.ended_at IS NULL AND a.channel = ?5 AND a.conversation = 'main'
                 ORDER BY a.session IS NOT ?6, a.name LIMIT 1",
            )?
            .query_row(params![home, pid, started, boot, channel, session], |r| {
                let state = self.state_of(&r.get::<_, String>(1)?, r.get(2)?);
                Ok((r.get(0)?, state, r.get(3)?))
            })
            .optional()
    }

    /// The answer to a sender, once `seq` is in place.
    fn sent(&self, actor: &Actor, to: Option<&str>, seq: i64, recipient: Option<AgentState>) -> Step<Reply> {
        let Some((to, (waker, run))) = to
            .map(|to| Ok::<_, rusqlite::Error>(Some(to).zip(self.waker(&actor.channel, to)?)))
            .transpose()?
            .flatten()
        else {
            return Ok(Reply::Sent {
                seq,
                recipient,
                waker: None,
            });
        };
        // To the one that can resume the recipient the answer says that too, if anybody reads it.
        if waker.name == actor.name && !self.request.spooled {
            let before = self.tx.query_row(
                &format!("SELECT {TOLD} FROM agents a WHERE channel = ?1 AND name = ?2"),
                [&actor.channel, to],
                |r| told_from(r, 0),
            )?;
            if !self.knows(&waker, run, &before) {
                self.note_waker_told(&actor.channel, to, &as_told(&waker, -run), seq)?;
            }
        }
        Ok(Reply::Sent {
            seq,
            recipient,
            waker: Some(waker),
        })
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
        // The answer tells an asker how the recipient stands. Nobody waits for that of a spooled one.
        let is_told = kind == MessageKind::Ask && recipient == Some(AgentState::Stopped) && !self.request.spooled;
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
                if is_told { -actor.incarnation } else { 0 }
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

    // What a thing is called.

    /// The names things have for the hub, whoever asks and from wherever: a file by its machine, which
    /// outlasts any name a place goes by, and a concept by its channel.
    fn stored(&self, channel: Option<&str>, resources: &[String]) -> Step<BTreeSet<String>> {
        check_things(resources)?;
        let mut stored = BTreeSet::new();
        for name in resources {
            if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
                return Err(invalid(format!("not a resource name: {name:?}")).into());
            }
            stored.insert(match name.split_once(':') {
                Some(("file", path)) => self.stored_file(name, path)?,
                Some(("concept", what)) => match channel {
                    Some(channel) if what.strip_prefix(channel).is_some_and(|rest| rest.starts_with(':')) => {
                        name.clone()
                    }
                    Some(channel) => format!("concept:{channel}:{what}"),
                    None => return Err(invalid(format!("{name} belongs to a channel; say which")).into()),
                },
                _ => name.clone(),
            });
        }
        Ok(stored)
    }

    fn stored_file(&self, name: &str, path: &str) -> Step<String> {
        let place = match path.split_once(":/") {
            _ if path.starts_with('/') => None,
            Some((place, _)) => Some(place),
            None => return Err(invalid(format!("{name}: name a file by its whole path")).into()),
        };
        // Two spellings would be two things. The hub cannot look at the file, so it takes one alone.
        let path = place.map_or(path, |place| &path[place.len() + 1..]);
        let is_plain = path == "/" || path[1..].split('/').all(|part| !matches!(part, "" | "." | ".."));
        if !is_plain {
            let reason = format!("{name}: name a file by its plain path, without `.`, `..`, `//` or a last `/`");
            return Err(invalid(reason).into());
        }
        let Some(place) = place else {
            return Ok(format!("file:{}:{path}", machine_of(&self.request.home)));
        };
        let machine: Option<String> = self
            .tx
            .prepare_cached("SELECT machine FROM places WHERE place = ?1")?
            .query_row([place], |r| r.get(0))
            .optional()?;
        let Some(machine) = machine else {
            return Err(invalid(format!("{name}: no place goes by the name {place}")).into());
        };
        Ok(format!("file:{machine}:{path}"))
    }

    /// The same names as people read them, in order: a machine goes by the name of its first place.
    fn shown<'r>(&self, stored: impl IntoIterator<Item = &'r String>) -> rusqlite::Result<Vec<String>> {
        let mut shown: Vec<String> = stored
            .into_iter()
            .map(|name| self.shown_as(name))
            .collect::<Result<_, _>>()?;
        shown.sort_unstable();
        Ok(shown)
    }

    fn shown_as(&self, stored: &str) -> rusqlite::Result<String> {
        let Some((machine, path)) = stored.strip_prefix("file:").and_then(|rest| rest.split_once(':')) else {
            return Ok(stored.to_owned());
        };
        let place: String = self
            .tx
            .prepare_cached("SELECT place FROM places WHERE machine = ?1 ORDER BY id LIMIT 1")?
            .query_row([machine], |r| r.get(0))?;
        Ok(format!("file:{place}:{path}"))
    }

    // Leases.

    fn lock(&self, actor: &Actor, resources: &[String], ttl_ms: i64, intent: Option<&str>) -> Step<Reply> {
        self.worker(actor)?;
        let me = Who::from(actor);
        let wanted = self.stored(Some(&me.channel), resources)?;
        if wanted.is_empty() {
            return Err(invalid("name at least one resource").into());
        }
        check_ttl(ttl_ms)?;
        check_length(intent.unwrap_or_default())?;
        check_things(&(&self.held(&me)? | &wanted))?;
        // One turn per agent. Asking for the same things keeps it; asking for others begins another.
        let same = Queue::load(self.tx)?
            .turns
            .get(&me)
            .filter(|turn| turn.resources == wanted)
            .map(|turn| turn.id);
        if let Some(turn) = same {
            self.tx.execute(
                "UPDATE turns SET ttl_ms = ?2, intent = ?3 WHERE id = ?1",
                params![turn, ttl_ms, intent],
            )?;
        } else {
            self.tx.execute(
                "DELETE FROM turns WHERE channel = ?1 AND name = ?2",
                [&me.channel, &me.name],
            )?;
            self.tx.execute(
                "INSERT INTO turns (channel, name, resources, ttl_ms, intent, keep_until)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    me.channel,
                    me.name,
                    serde_json::to_string(&wanted)?,
                    ttl_ms,
                    intent,
                    self.now + QUEUE_KEEP_MS
                ],
            )?;
        }
        let queue = Queue::load(self.tx)?;
        let deadlocked = queue.held_in_a_circle(&me);
        if !deadlocked.is_empty() {
            return Err(Refusal::Deadlock { with: deadlocked }.into());
        }
        self.serve(actor, &queue)
    }

    fn collect(&self, actor: &Actor, turn: i64) -> Step<Reply> {
        self.worker(actor)?;
        let me = Who::from(actor);
        let queue = Queue::load(self.tx)?;
        if queue.turns.get(&me).is_some_and(|mine| mine.id == turn) {
            return self.serve(actor, &queue);
        }
        // Someone else who waits for the same turn may have collected it. It was a promise of all it asked
        // for, so it stands only while every one of those fences does.
        let Some(Reply::Granted { leases: given, .. }) = earlier_answer(self.tx, &Self::grant_of(actor, turn))? else {
            return Err(Refusal::TurnOver { turn }.into());
        };
        let (mut held, mut ended) = (Vec::new(), Vec::new());
        for lease in given {
            let live = self.is_live(&lease.resource, lease.fence)?;
            if live { &mut held } else { &mut ended }.push(lease.resource);
        }
        if !ended.is_empty() {
            let resources = self.shown(&ended)?;
            return Err(Refusal::NotHeld { resources }.into());
        }
        Ok(Reply::Granted {
            turn,
            leases: self.leases(&held)?,
        })
    }

    /// What a turn was granted is remembered as an answer to whoever asks for the turn again, for as long
    /// as any answer is. No name has a space in it.
    fn grant_of(actor: &Actor, turn: i64) -> String {
        format!("turn {turn} {} {} {}", actor.channel, actor.name, actor.incarnation)
    }

    fn is_live(&self, resource: &str, fence: i64) -> rusqlite::Result<bool> {
        self.tx
            .prepare_cached("SELECT 1 FROM leases WHERE resource = ?1 AND fence = ?2")?
            .exists(params![resource, fence])
    }

    /// Grant the turn `actor` has, or keep it in the queue for another while.
    fn serve(&self, actor: &Actor, queue: &Queue) -> Step<Reply> {
        let me = &Who::from(actor);
        let turn = &queue.turns[me];
        let mut behind = queue.blockers(me);
        if !behind.is_empty() {
            self.tx.execute(
                "UPDATE turns SET keep_until = ?2 WHERE id = ?1",
                params![turn.id, self.now + QUEUE_KEEP_MS],
            )?;
            for blocker in &mut behind {
                blocker.resource = self.shown_as(&blocker.resource)?;
            }
            behind.sort_by(|a, b| (!a.holds, &a.resource, &a.who).cmp(&(!b.holds, &b.resource, &b.who)));
            let more = behind.len().saturating_sub(BLOCKERS_SHOWN);
            behind.truncate(BLOCKERS_SHOWN);
            for reason in behind.iter_mut().filter_map(|blocker| blocker.intent.as_mut()) {
                cut(reason, REASON_BYTES);
            }
            return Ok(Reply::Queued {
                turn: turn.id,
                behind,
                more,
            });
        }
        self.tx.execute("DELETE FROM turns WHERE id = ?1", [turn.id])?;
        let expires = self.now + turn.ttl_ms;
        for resource in &turn.resources {
            if queue.held.contains_key(resource) {
                // Already mine: the same fence, extended below.
                self.tx.execute(
                    "UPDATE leases SET turn = ?2 WHERE resource = ?1",
                    params![resource, turn.id],
                )?;
                continue;
            }
            let fence: i64 = self.tx.query_row(
                "INSERT INTO fences VALUES (?1, 1) ON CONFLICT DO UPDATE SET last = last + 1 RETURNING last",
                [resource],
                |r| r.get(0),
            )?;
            self.tx.execute(
                "INSERT INTO leases VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![resource, turn.id, me.channel, me.name, fence, expires, turn.intent],
            )?;
            self.heard_of_loss(me, resource)?;
        }
        self.extend(&turn.resources, expires)?;
        // By the names they are stored under, since a place can be renamed.
        let leases = self.stored_leases(&turn.resources)?;
        let grant = Reply::Granted { turn: turn.id, leases };
        remember(self.tx, &Self::grant_of(actor, turn.id), &grant, self.now)?;
        Ok(Reply::Granted {
            turn: turn.id,
            leases: self.leases(&turn.resources)?,
        })
    }

    fn release(&self, actor: &Actor, resources: &[String]) -> Step<Reply> {
        self.speaker(actor)?;
        let me = Who::from(actor);
        let held = self.held(&me)?;
        let lapsed: BTreeSet<String> = self
            .tx
            .prepare_cached("SELECT resource FROM lapsed WHERE channel = ?1 AND name = ?2")?
            .query_map([&me.channel, &me.name], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let queue = Queue::load(self.tx)?;
        let turn = queue.turns.get(&me);
        let queued = turn.map(|turn| turn.resources.clone()).unwrap_or_default();
        let named = if resources.is_empty() {
            // Of what has lapsed, as much as fits: the rest is told of the next time.
            let lapsed: BTreeSet<String> = lapsed.iter().take(MAX_THINGS).cloned().collect();
            &(&held | &lapsed) | &queued
        } else {
            self.stored(Some(&me.channel), resources)?
        };
        let gives_up = turn.filter(|_| !named.is_disjoint(&queued));
        if let Some(turn) = gives_up {
            self.tx.execute("DELETE FROM turns WHERE id = ?1", [turn.id])?;
        }
        for resource in named.intersection(&held) {
            self.tx.execute("DELETE FROM leases WHERE resource = ?1", [resource])?;
        }
        for resource in named.intersection(&lapsed) {
            self.heard_of_loss(&me, resource)?;
        }
        Ok(Reply::Released {
            resources: self.shown(named.intersection(&held))?,
            gave_up: self.shown(gives_up.iter().flat_map(|turn| &turn.resources))?,
            lost: self.shown(named.intersection(&lapsed))?,
            unheld: self.shown(
                named
                    .iter()
                    .filter(|r| !held.contains(*r) && !lapsed.contains(*r) && !queued.contains(*r)),
            )?,
        })
    }

    fn heard_of_loss(&self, who: &Who, resource: &str) -> rusqlite::Result<()> {
        self.tx.execute(
            "DELETE FROM lapsed WHERE channel = ?1 AND name = ?2 AND resource = ?3",
            [&who.channel, &who.name, resource],
        )?;
        Ok(())
    }

    fn held(&self, who: &Who) -> rusqlite::Result<BTreeSet<String>> {
        self.tx
            .prepare_cached("SELECT resource FROM leases WHERE channel = ?1 AND holder = ?2")?
            .query_map([&who.channel, &who.name], |r| r.get(0))?
            .collect()
    }

    fn extend(&self, resources: &BTreeSet<String>, expires: i64) -> rusqlite::Result<()> {
        for resource in resources {
            self.tx.execute(
                "UPDATE leases SET expires_at = max(expires_at, ?2) WHERE resource = ?1",
                params![resource, expires],
            )?;
        }
        Ok(())
    }

    fn stored_leases<'r>(&self, resources: impl IntoIterator<Item = &'r String>) -> rusqlite::Result<Vec<Lease>> {
        let mut find = self
            .tx
            .prepare_cached("SELECT resource, fence, expires_at FROM leases WHERE resource = ?1")?;
        resources
            .into_iter()
            .map(|resource| find.query_row([resource], lease_from))
            .collect()
    }

    fn leases<'r>(&self, resources: impl IntoIterator<Item = &'r String>) -> rusqlite::Result<Vec<Lease>> {
        let mut leases = self.stored_leases(resources)?;
        for lease in &mut leases {
            lease.resource = self.shown_as(&lease.resource)?;
        }
        leases.sort_by(|a, b| a.resource.cmp(&b.resource));
        Ok(leases)
    }

    // The whole picture.

    fn rows(&self, channel: Option<&str>, name: Option<&str>, ended_after: Option<i64>) -> Step<Vec<AgentRow>> {
        let rows = self
            .tx
            .prepare_cached(
                "SELECT a.channel, a.name, p.place, a.state, p.seen_at, a.session, a.goal, a.status, a.status_at,
                    (SELECT count(*) FROM messages m
                     WHERE m.channel = a.channel AND m.recipient = a.name AND m.seq > a.direct_cursor),
                    a.conversation, a.ended_at, a.incarnation, a.superseded
                 FROM runs a JOIN places p USING (home)
                 WHERE (?1 IS NULL OR a.channel = ?1) AND (?2 IS NULL OR a.name = ?2)
                   AND (?3 IS NULL OR a.ended_at IS NULL OR a.ended_at > ?3) ORDER BY a.channel, a.name, a.incarnation",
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
                    incarnation: r.get(12)?,
                    superseded: r.get(13)?,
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
            "SELECT count(*) FROM runs WHERE ?1 IS NULL OR channel = ?1",
            [channel],
            |r| r.get(0),
        )?;
        let hidden = all - agents.len() as i64;
        let queue = Queue::load(self.tx)?;
        let mut leases = Vec::new();
        for (resource, held) in &queue.held {
            let waiting = queue.waiting_for(resource);
            // Another channel's agent may hold what someone here waits for, and the other way round.
            if channel.is_some_and(|c| held.who.channel != c && !waiting.iter().any(|who| who.channel == c)) {
                continue;
            }
            leases.push(LeaseRow {
                lease: self.leases([resource])?.remove(0),
                holder: held.who.clone(),
                intent: held.intent.clone(),
                waiting,
            });
        }
        leases.sort_by(|a, b| (&a.holder.channel, &a.lease.resource).cmp(&(&b.holder.channel, &b.lease.resource)));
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
            left_out: 0,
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
        while serde_json::to_vec(&overview)?.len() > OVERVIEW_BYTES {
            let Overview {
                agents,
                leases,
                open_asks,
                ..
            } = &mut overview;
            let (a, l, q) = (agents.len(), leases.len(), open_asks.len());
            let longest = a.max(l).max(q);
            if longest == 0 {
                break;
            }
            if a == longest {
                agents.truncate(longest / 2);
            } else if l == longest {
                leases.truncate(longest / 2);
            } else {
                open_asks.truncate(longest / 2);
            }
            overview.left_out += longest - longest / 2;
        }
        Ok(overview)
    }
}

/// Who holds and who waits, on the whole hub.
struct Queue {
    held: BTreeMap<String, Held>,
    turns: BTreeMap<Who, Turn>,
}

impl Queue {
    fn load(tx: &Connection) -> Step<Self> {
        let who = |r: &Row<'_>| -> rusqlite::Result<Who> {
            Ok(Who {
                channel: r.get(0)?,
                name: r.get(1)?,
            })
        };
        let held = tx
            .prepare_cached("SELECT channel, holder, resource, intent FROM leases")?
            .query_map([], |r| {
                let (who, intent) = (who(r)?, r.get(3)?);
                Ok((r.get(2)?, Held { who, intent }))
            })?
            .collect::<Result<_, _>>()?;
        let mut find = tx.prepare_cached("SELECT channel, name, id, resources, ttl_ms, intent FROM turns")?;
        let mut rows = find.query([])?;
        let mut turns = BTreeMap::new();
        while let Some(r) = rows.next()? {
            let turn = Turn {
                id: r.get(2)?,
                resources: serde_json::from_str(&r.get::<_, String>(3)?)?,
                ttl_ms: r.get(4)?,
                intent: r.get(5)?,
            };
            turns.insert(who(r)?, turn);
        }
        Ok(Self { held, turns })
    }

    /// What `who` waits for and does not already hold.
    fn needs<'q>(&'q self, who: &'q Who) -> impl Iterator<Item = &'q String> + 'q {
        self.turns
            .get(who)
            .into_iter()
            .flat_map(|turn| &turn.resources)
            .filter(move |r| self.holder(r) != Some(who))
    }

    fn holder(&self, resource: &str) -> Option<&Who> {
        self.held.get(resource).map(|held| &held.who)
    }

    /// The agents holding something `who` waits for.
    fn holders<'q>(&'q self, who: &'q Who) -> BTreeSet<&'q Who> {
        self.needs(who).filter_map(|r| self.holder(r)).collect()
    }

    /// Everyone waiting, in the order they are served: the order they asked, except that an agent
    /// holding what an earlier one waits for comes just before it. So everyone waits only for agents
    /// earlier in this one order, or for a holder that waits for nobody, and never in a circle.
    fn serving_order(&self) -> Vec<&Who> {
        fn place<'q>(queue: &'q Queue, who: &'q Who, placed: &mut BTreeSet<&'q Who>, order: &mut Vec<&'q Who>) {
            if !queue.turns.contains_key(who) || !placed.insert(who) {
                return;
            }
            let mut first: Vec<&Who> = queue.holders(who).into_iter().collect();
            first.sort_by_key(|holder| queue.turns.get(*holder).map(|turn| turn.id));
            for holder in first {
                place(queue, holder, placed, order);
            }
            order.push(who);
        }
        let mut asked: Vec<(i64, &Who)> = self.turns.iter().map(|(who, turn)| (turn.id, who)).collect();
        asked.sort_unstable();
        let (mut placed, mut order) = (BTreeSet::new(), Vec::with_capacity(asked.len()));
        for (_, who) in asked {
            place(self, who, &mut placed, &mut order);
        }
        order
    }

    /// Everything between `who` and its grant.
    fn blockers(&self, who: &Who) -> Vec<Blocker> {
        let blocker = |resource: &str, who: &Who, holds, intent: &Option<String>| Blocker {
            resource: resource.to_owned(),
            who: who.clone(),
            holds,
            intent: intent.clone(),
        };
        let needs: BTreeSet<&String> = self.needs(who).collect();
        let mut found: Vec<Blocker> = needs
            .iter()
            .filter_map(|r| self.held.get(*r).map(|held| blocker(r, &held.who, true, &held.intent)))
            .collect();
        for other in self.serving_order().into_iter().take_while(|other| *other != who) {
            let shared = self.needs(other).filter(|r| needs.contains(r));
            found.extend(shared.map(|r| blocker(r, other, false, &self.turns[other].intent)));
        }
        found
    }

    /// The other agents in a circle of holders through `name`, each waiting for what the next holds.
    /// Only the one asking can close such a circle, since whoever is granted something waits for
    /// nothing; and [`Self::serving_order`] rules out every other kind.
    fn held_in_a_circle(&self, who: &Who) -> Vec<Who> {
        fn walk<'q>(
            queue: &'q Queue,
            at: &'q Who,
            home: &Who,
            seen: &mut BTreeSet<&'q Who>,
            path: &mut Vec<Who>,
        ) -> bool {
            for next in queue.holders(at) {
                if next == home {
                    return true;
                }
                if seen.insert(next) {
                    path.push(next.clone());
                    if walk(queue, next, home, seen, path) {
                        return true;
                    }
                    path.pop();
                }
            }
            false
        }
        let mut path = Vec::new();
        if walk(self, who, who, &mut BTreeSet::new(), &mut path) {
            path
        } else {
            Vec::new()
        }
    }

    fn waiting_for(&self, resource: &str) -> Vec<Who> {
        let mut waiting: Vec<(i64, &Who)> = self
            .turns
            .iter()
            .filter(|(who, turn)| turn.resources.contains(resource) && self.holder(resource) != Some(who))
            .map(|(who, turn)| (turn.id, who))
            .collect();
        waiting.sort_unstable();
        waiting.into_iter().map(|(_, who)| who.clone()).collect()
    }
}

/// Cut every free text to `longest` bytes, marked with an ellipsis.
fn shorten(overview: &mut Overview, longest: usize) {
    let agents = overview.agents.iter_mut().flat_map(|a| [&mut a.goal, &mut a.status]);
    let leases = overview.leases.iter_mut().map(|l| &mut l.intent);
    let asks = overview.open_asks.iter_mut().map(|q| &mut q.body);
    for text in agents.chain(leases).flatten().chain(asks) {
        cut(text, longest);
    }
}

fn cut(text: &mut String, longest: usize) {
    if text.len() > longest {
        text.truncate(text.floor_char_boundary(longest));
        text.push('…');
    }
}

fn check_things<'r>(names: impl IntoIterator<Item = &'r String>) -> Result<(), Refusal> {
    let (count, bytes) = names
        .into_iter()
        .fold((0, 0), |(n, bytes), name| (n + 1, bytes + name.len()));
    if count > MAX_THINGS || bytes > MAX_THINGS_BYTES {
        return Err(invalid(format!(
            "{count} things with names of {bytes} bytes; one agent holds or names at most {MAX_THINGS} at once, \
             of {MAX_THINGS_BYTES} bytes"
        )));
    }
    Ok(())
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
        fence: r.get(1)?,
        expires_at: r.get(2)?,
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

/// As `agents.waker_told` has it.
fn as_told(waker: &Waker, run: i64) -> String {
    format!("{} {run}", waker.name)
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

//! What a `cv bus` verb calls: one connection to this machine's place.

use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use super::hub::now_ms;
use super::serve::bus_dir;
pub use super::wire::Kept;
use super::wire::{Frame, Lines, Signal};
use super::{Op, Outcome, Request, PROTOCOL};

/// Longer than a place takes to give up on the hub.
const ANSWER_MAX: Duration = Duration::from_secs(40);
/// How long a place that went away may take to come back in the middle of an operation.
const RETURN_MAX: Duration = Duration::from_secs(5);

/// The hub's answer, or word that the place has kept the operation for when the hub is back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Hub(Outcome),
    Spooled,
}

/// The place is there and the hub's answer is not. The same [`Client`] can ask again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct NoAnswer {
    pub reason: String,
}

pub struct Client {
    dir: PathBuf,
    link: Link,
    last_id: u64,
    /// The hub run and count this client has been told of.
    seen: (String, u64),
}

struct Link {
    lines: Lines<UnixStream>,
    place: String,
    places: Vec<String>,
    db: Option<String>,
    kept: (Vec<Kept>, usize),
}

impl Link {
    fn open(dir: &Path) -> Result<Self> {
        let stream = UnixStream::connect(dir.join("place.sock")).with_context(|| {
            format!(
                "no place is running on this machine ({}); start one with `cv bus place`",
                dir.display()
            )
        })?;
        stream.set_write_timeout(Some(ANSWER_MAX))?;
        let mut link = Self {
            lines: Lines::new(stream),
            place: String::new(),
            places: Vec::new(),
            db: None,
            kept: (Vec::new(), 0),
        };
        match link.read(Instant::now() + RETURN_MAX)? {
            Some(Frame::Signal(Signal::Hello { v, .. })) if v != PROTOCOL => bail!(
                "this cv speaks protocol {PROTOCOL} of the bus, and the place on this machine speaks {v}: \
                 run both, and the hub, from the same version of cv"
            ),
            Some(Frame::Signal(Signal::Hello {
                place,
                places,
                db,
                kept,
                kept_count,
                ..
            })) => {
                (link.place, link.places) = (place, places);
                (link.db, link.kept) = (db, (kept, kept_count));
            }
            Some(other) => bail!("the place began with {other:?}"),
            None => bail!("the place did not say hello within {RETURN_MAX:?}"),
        }
        Ok(link)
    }

    fn write(&mut self, line: &[u8]) -> io::Result<()> {
        let mut stream = self.lines.get_ref();
        stream.write_all(line)
    }

    /// The next frame, or `None` at `until`.
    fn read(&mut self, until: Instant) -> Result<Option<Frame>> {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        self.lines.get_ref().set_read_timeout(Some(left))?;
        match self.lines.next_line() {
            Ok(Some(line)) => Ok(Some(Frame::decode(&line)?)),
            Ok(None) => bail!("the place closed the connection"),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Ok(None),
            Err(error) => Err(error).context("reading from the place"),
        }
    }
}

impl Client {
    /// Connect to the place's socket. The error names the command that starts a place.
    pub fn connect() -> Result<Self> {
        Self::connect_in(&bus_dir()?)
    }

    pub(super) fn connect_in(dir: &Path) -> Result<Self> {
        Ok(Self {
            dir: dir.to_owned(),
            link: Link::open(dir)?,
            last_id: 0,
            seen: (String::new(), 0),
        })
    }

    /// The name of this machine's place.
    pub fn place(&self) -> &str {
        &self.link.place
    }

    /// Whether `place` is a name of this machine, by which a `file:` is one of its own.
    pub fn is_here(&self, place: &str) -> bool {
        place == self.link.place || self.link.places.iter().any(|name| name == place)
    }

    /// The hub database the place is linked to, or was last. `None` if it has not reached one yet.
    pub fn db(&self) -> Option<&str> {
        self.link.db.as_deref()
    }

    /// What the place keeps and cannot deliver to that hub: the first of it, and how much there is.
    pub fn kept(&self) -> (&[Kept], usize) {
        (&self.link.kept.0, self.link.kept.1)
    }

    /// The file it is in, one line for each.
    pub fn spool(&self) -> PathBuf {
        super::spool::file(&self.dir)
    }

    /// Send one operation under an `op_id` of its own. If the connection is lost on the way it is
    /// sent again under the same one, so it happens at most once. When the hub cannot be reached
    /// and the operation cannot be spooled, the error is a [`NoAnswer`].
    pub fn call(&mut self, op: Op) -> Result<Answer> {
        self.last_id += 1;
        let id = self.last_id;
        let line = Frame::Request(Request {
            v: PROTOCOL,
            id,
            place: String::new(),
            home: String::new(),
            op_id: uuid::Uuid::new_v4().to_string(),
            spooled: false,
            said_at: Some(now_ms()),
            op,
        })
        .encode()?;
        let until = Instant::now() + ANSWER_MAX;
        loop {
            match self.exchange(id, &line, until) {
                Ok(Some(answer)) => return Ok(answer?),
                Ok(None) => bail!("the place did not answer within {ANSWER_MAX:?}; it may still do what was asked"),
                Err(lost) if Instant::now() < until => self.reopen(lost)?,
                Err(lost) => return Err(lost),
            }
        }
    }

    /// `None` when `until` passed; an error when the connection is lost.
    fn exchange(&mut self, id: u64, line: &[u8], until: Instant) -> Result<Option<Result<Answer, NoAnswer>>> {
        self.link.write(line)?;
        while let Some(frame) = self.link.read(until)? {
            match frame {
                Frame::Response(response) if response.id == id => return Ok(Some(Ok(Answer::Hub(response.outcome)))),
                Frame::Signal(Signal::Spooled { id: kept }) if kept == id => return Ok(Some(Ok(Answer::Spooled))),
                Frame::Signal(Signal::Failed { id: failed, reason }) if failed == id => {
                    return Ok(Some(Err(NoAnswer { reason })))
                }
                // A tick for a watch that was given up.
                _ => {}
            }
        }
        Ok(None)
    }

    fn reopen(&mut self, lost: anyhow::Error) -> Result<()> {
        let until = Instant::now() + RETURN_MAX;
        loop {
            thread::sleep(Duration::from_millis(100));
            match Link::open(&self.dir) {
                Ok(link) => {
                    self.link = link;
                    return Ok(());
                }
                Err(error) if Instant::now() >= until => {
                    return Err(anyhow!(
                        "the place went away ({lost:#}) and has not come back ({error:#})"
                    ))
                }
                Err(_) => {}
            }
        }
    }

    /// Block until something on the hub changed, or `within` has passed. `false` means it passed.
    ///
    /// The first call has nothing to compare with and may return `true` at once. So ask, then call
    /// this, then ask again: what changed after a call returned is noticed by the next one.
    pub fn changed(&mut self, within: Duration) -> Result<bool> {
        let until = Instant::now() + within;
        loop {
            match self.watch(until) {
                Ok(changed) => return Ok(changed),
                Err(lost) => self.reopen(lost)?,
            }
        }
    }

    fn watch(&mut self, until: Instant) -> Result<bool> {
        self.last_id += 1;
        let id = self.last_id;
        let (hub, after) = self.seen.clone();
        self.link
            .write(&Frame::Signal(Signal::Watch { id, after, hub }).encode()?)?;
        while let Some(frame) = self.link.read(until)? {
            match frame {
                Frame::Signal(Signal::Tick { id: ticked, at, hub }) if ticked == id => {
                    self.seen = (hub, at);
                    return Ok(true);
                }
                _ => {}
            }
        }
        Ok(false)
    }
}

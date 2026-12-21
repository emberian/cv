//! What the hub and a place have in common: a private directory, one owner of each socket, and
//! connections that cannot hold each other up.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, Permissions};
use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};

use super::wire::{Frame, Lines, Signal};
use super::{Outcome, Refusal, Request, Response};
use crate::lockfile::FileLock;

/// A watch is answered after this long though nothing changed.
pub(super) const WATCH_MAX: Duration = Duration::from_secs(25);
/// A connection that says nothing for this long is closed. A place speaks every 10 s.
const IDLE_MAX: Duration = Duration::from_secs(60);
/// A peer that does not take its answer for this long is closed.
const WRITE_MAX: Duration = Duration::from_secs(10);

pub(super) fn bus_dir() -> Result<PathBuf> {
    Ok(crate::env::Env::current()
        .cv_home()
        .context("neither CLUSTERVISION_HOME nor HOME is set")?
        .join("bus"))
}

/// Sole ownership of one role (`hub` or `place`) in one directory, for as long as it lives.
pub(super) struct Seat {
    socket: PathBuf,
    _lock: FileLock,
}

impl Seat {
    /// Make `dir` and the files in it private to this user, and take the role or fail.
    pub(super) fn take(dir: &Path, role: &str) -> Result<Self> {
        make_private(dir)?;
        let lock = FileLock::try_acquire(&dir.join(format!("{role}.lock")))?
            .with_context(|| format!("a {role} is already running in {}", dir.display()))?;
        tighten_files(dir)?;
        Ok(Self {
            socket: dir.join(format!("{role}.sock")),
            _lock: lock,
        })
    }

    /// Bind the role's socket. One already there was left by a crash: its owner would hold the lock.
    pub(super) fn listen(&self) -> Result<UnixListener> {
        match fs::symlink_metadata(&self.socket) {
            Ok(found) if found.file_type().is_socket() => fs::remove_file(&self.socket)?,
            Ok(_) => bail!("{} is not a socket; move it away", self.socket.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| self.socket.display().to_string()),
        }
        let listener =
            UnixListener::bind(&self.socket).with_context(|| format!("listening on {}", self.socket.display()))?;
        fs::set_permissions(&self.socket, Permissions::from_mode(0o600))?;
        Ok(listener)
    }
}

fn make_private(dir: &Path) -> Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent).with_context(|| parent.display().to_string())?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            return Err(error).with_context(|| dir.display().to_string());
        }
        _ => {}
    }
    let found = fs::symlink_metadata(dir)?;
    // SAFETY: geteuid has no preconditions.
    if !found.is_dir() || found.uid() != unsafe { libc::geteuid() } {
        bail!("{} is not a directory of this user", dir.display());
    }
    if found.mode() & 0o077 != 0 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn tighten_files(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let found = match entry.metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            found => found?,
        };
        if found.is_file() && found.mode() & 0o077 != 0 {
            fs::set_permissions(entry.path(), Permissions::from_mode(found.mode() & 0o700))?;
        }
    }
    Ok(())
}

/// The cv binary dies on a broken pipe, as a filter should. A server must get the error instead.
pub(super) fn survive_broken_pipes() {
    // SAFETY: SIG_IGN installs no handler.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
}

/// To stderr. Unlike `eprintln!` it does not end the process when nobody reads that any more.
pub(super) fn log(line: std::fmt::Arguments<'_>) {
    // One write, since several processes may share the log.
    let _ = io::stderr().write_all(format!("cv bus {line}\n").as_bytes());
}

/// How many changes a hub run has applied, and the connections waiting for more.
pub(super) struct Ticks {
    now: Mutex<Now>,
    moved: Condvar,
}

struct Now {
    hub: String,
    at: u64,
    /// One watch per connection: a newer one replaces it.
    watches: HashMap<u64, Option<(Watched, Instant)>>,
}

struct Watched {
    id: u64,
    after: u64,
    hub: String,
}

impl Ticks {
    pub(super) fn new(hub: String) -> Self {
        Self {
            now: Mutex::new(Now {
                hub,
                at: 0,
                watches: HashMap::new(),
            }),
            moved: Condvar::new(),
        }
    }

    pub(super) fn advance(&self) {
        self.now.lock().unwrap().at += 1;
        self.moved.notify_all();
    }

    pub(super) fn set(&self, hub: String, at: u64) {
        let mut now = self.now.lock().unwrap();
        (now.hub, now.at) = (hub, at);
        self.moved.notify_all();
    }

    pub(super) fn read(&self) -> (String, u64) {
        let now = self.now.lock().unwrap();
        (now.hub.clone(), now.at)
    }

    fn watch(&self, connection: u64, watched: Watched) {
        let until = Instant::now() + WATCH_MAX;
        let mut now = self.now.lock().unwrap();
        now.watches.insert(connection, Some((watched, until)));
        self.moved.notify_all();
    }

    fn close(&self, connection: u64) {
        self.now.lock().unwrap().watches.remove(&connection);
        self.moved.notify_all();
    }

    /// The next tick owed to `connection`; `None` once it is closed.
    fn next(&self, connection: u64) -> Option<Signal> {
        let mut now = self.now.lock().unwrap();
        loop {
            let Now { hub, at, watches } = &mut *now;
            let slot = watches.get_mut(&connection)?;
            let left = slot
                .as_ref()
                .map(|(_, until)| until.saturating_duration_since(Instant::now()));
            if let Some((watched, _)) =
                slot.take_if(|(w, _)| w.hub != *hub || *at > w.after || left == Some(Duration::ZERO))
            {
                return Some(Signal::Tick {
                    id: watched.id,
                    at: *at,
                    hub: hub.clone(),
                });
            }
            now = match left {
                Some(left) => self.moved.wait_timeout(now, left).unwrap().0,
                None => self.moved.wait(now).unwrap(),
            };
        }
    }
}

/// The writing half of one connection. A failed write ends the connection.
struct Outbox(Mutex<UnixStream>);

impl Outbox {
    fn send(&self, frame: Frame) -> io::Result<()> {
        let line = match (frame.encode(), &frame) {
            (Ok(line), _) => line,
            (Err(long), Frame::Response(response)) => refused(response.id, format!("the answer is lost: {long}"))
                .encode()
                .map_err(io::Error::other)?,
            (Err(long), _) => return Err(io::Error::other(long)),
        };
        let mut stream = self.0.lock().unwrap();
        let sent = stream.write_all(&line);
        if sent.is_err() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        sent
    }
}

pub(super) fn refused(id: u64, reason: String) -> Frame {
    Frame::Response(Response {
        id,
        outcome: Outcome::Refused(Refusal::Invalid { reason }),
    })
}

/// Accept connections for ever, each on threads of its own. `answer` may block.
pub(super) fn serve(
    listener: UnixListener,
    hello: Option<Signal>,
    ticks: Arc<Ticks>,
    answer: impl Fn(Request) -> Frame + Send + Sync + 'static,
) -> ! {
    static CONNECTIONS: AtomicU64 = AtomicU64::new(0);
    let answer = Arc::new(answer);
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) => {
                // Out of descriptors, most likely: connections that end will free some.
                log(format_args!("accepting a connection: {error}"));
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        let (hello, ticks, answer) = (hello.clone(), ticks.clone(), answer.clone());
        let started = thread::Builder::new().spawn(move || {
            let number = CONNECTIONS.fetch_add(1, Ordering::Relaxed);
            let _ = converse(stream, number, hello, ticks, &*answer);
        });
        if let Err(error) = started {
            log(format_args!("a connection was dropped: {error}"));
        }
    }
}

/// Ends the connection however its thread ends, so its ticking thread ends too.
struct Closing {
    ticks: Arc<Ticks>,
    connection: u64,
    stream: UnixStream,
}

impl Drop for Closing {
    fn drop(&mut self) {
        self.ticks.close(self.connection);
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn converse(
    stream: UnixStream,
    connection: u64,
    hello: Option<Signal>,
    ticks: Arc<Ticks>,
    answer: &dyn Fn(Request) -> Frame,
) -> io::Result<()> {
    stream.set_read_timeout(Some(IDLE_MAX))?;
    stream.set_write_timeout(Some(WRITE_MAX))?;
    let out = Arc::new(Outbox(Mutex::new(stream.try_clone()?)));
    let _closing = Closing {
        ticks: ticks.clone(),
        connection,
        stream: stream.try_clone()?,
    };
    if let Some(hello) = hello {
        out.send(Frame::Signal(hello))?;
    }
    let mut lines = Lines::new(stream);
    let mut ticking = false;
    while let Some(line) = lines.next_line()? {
        match Frame::decode(&line) {
            Ok(Frame::Request(request)) => out.send(answer(request))?,
            Ok(Frame::Signal(Signal::Watch { id, after, hub })) => {
                ticks.watch(connection, Watched { id, after, hub });
                if !ticking {
                    ticking = true;
                    let (ticks, out) = (ticks.clone(), out.clone());
                    thread::Builder::new().spawn(move || {
                        while let Some(tick) = ticks.next(connection) {
                            if out.send(Frame::Signal(tick)).is_err() {
                                break;
                            }
                        }
                    })?;
                }
            }
            Ok(_) => break,
            // From a newer cv. It changed nothing, so it is refused like any other bad operation.
            Err(unread) => match unread.id {
                Some(id) => out.send(refused(id, unread.reason))?,
                None => break,
            },
        }
    }
    Ok(())
}

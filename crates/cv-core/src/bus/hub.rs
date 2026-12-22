//! The hub: one process that owns `bus.db`, answers on `hub.sock`, and counts what changed.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

use super::serve::{bus_dir, log, serve, survive_broken_pipes, Seat, Ticks};
use super::wire::{Frame, Signal};
use super::{Applied, Bus, Op, Outcome, Reply, Request, Response};

/// Be this home's hub until stopped. A second one fails at once.
pub fn run() -> Result<()> {
    run_in(&bus_dir()?)
}

pub(super) fn run_in(dir: &Path) -> Result<()> {
    survive_broken_pipes();
    let seat = Seat::take(dir, "hub")?;
    let db = dir.join("bus.db");
    // SQLite gives its side files the mode of the database.
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&db)
        .with_context(|| db.display().to_string())?;
    let bus = Mutex::new(Bus::open(&db).with_context(|| db.display().to_string())?);
    let ticks = Arc::new(Ticks::new(uuid::Uuid::new_v4().to_string()));
    let listener = seat.listen()?;
    log(format_args!("hub: ready in {}", dir.display()));
    let counted = ticks.clone();
    serve(listener, None, ticks, move |request| {
        // A panic inside `apply` rolled its transaction back, so the next request may go on.
        let applied = bus
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .apply(&request, now_ms());
        match applied {
            Ok(Applied { outcome, told }) => {
                if told || others_can_see(&request, &outcome) {
                    counted.advance();
                }
                Frame::Response(Response {
                    id: request.id,
                    outcome,
                })
            }
            Err(error) => {
                log(format_args!("hub: {error}"));
                Frame::Signal(Signal::Failed {
                    id: request.id,
                    reason: format!("the hub could not apply it: {error}"),
                })
            }
        }
    })
}

pub(super) fn now_ms() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

/// Whether a waiter should look again. Asking for a turn that has not come must not count: the waiters
/// it woke would ask for their own and wake it in turn, for ever.
fn others_can_see(request: &Request, outcome: &Outcome) -> bool {
    match (&request.op, outcome) {
        (_, Outcome::Refused(_)) | (Op::Collect { .. }, Outcome::Ok(Reply::Queued { .. })) => false,
        (_, Outcome::Ok(Reply::Present { changed, .. })) => *changed,
        (Op::Ack { .. } | Op::Renew { .. }, _) => false,
        (op, _) => !op.is_read(),
    }
}

/// Join stdin and stdout to the hub's socket: what `ssh <host> cv bus bridge` runs. Ends when
/// either side does.
pub fn bridge() -> Result<()> {
    // Unbuffered: a line held back here is an answer that never comes.
    let input = File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned()?);
    bridge_in(&bus_dir()?, input, output)
}

pub(super) fn bridge_in(dir: &Path, mut input: File, mut output: File) -> Result<()> {
    survive_broken_pipes();
    let mut from_hub = UnixStream::connect(dir.join("hub.sock"))
        .with_context(|| format!("no hub is running in {}; start one with `cv bus hub`", dir.display()))?;
    let mut to_hub = from_hub.try_clone()?;
    thread::spawn(move || {
        let _ = pass_on(&mut input, &mut to_hub);
        let _ = to_hub.shutdown(std::net::Shutdown::Write);
    });
    pass_on(&mut from_hub, &mut output)?;
    Ok(())
}

/// Each read is written before the next. Not `io::copy`: on Linux that splices, and a splice waiting
/// for more keeps the pipe locked, so whoever reads it cannot take what is already there.
fn pass_on(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0; 16 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => to.write_all(&buffer[..read])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

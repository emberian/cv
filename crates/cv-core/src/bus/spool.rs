//! The operations a place has promised to deliver, on disk in the order it took them.

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::wire::Frame;
use super::{Request, PROTOCOL};

const MAX_BYTES: u64 = 64 << 20;

/// The file is only ever appended to, and emptied when everything in it is delivered. After a crash
/// the delivered part is sent again, and the hub knows each operation by its `op_id`.
pub(super) struct Spool {
    file: File,
    len: u64,
    waiting: VecDeque<Request>,
}

impl Spool {
    pub(super) fn open(path: &Path) -> Result<Self> {
        Self::read(path).with_context(|| format!("the spool {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        if let Some(dir) = path.parent() {
            File::open(dir)?.sync_all()?;
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        // A line without its end was being written when the place died, and was promised to nobody.
        let whole = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        let mut waiting = VecDeque::new();
        for (number, line) in bytes[..whole].split_inclusive(|b| *b == b'\n').enumerate() {
            match Frame::decode(line) {
                Ok(Frame::Request(mut request)) => {
                    // It was read as this protocol's type, whichever cv wrote it.
                    request.v = PROTOCOL;
                    waiting.push_back(request);
                }
                Ok(_) => bail!("line {} is not an operation", number + 1),
                Err(unread) => bail!("line {}: {unread}", number + 1),
            }
        }
        Ok(Self {
            file,
            len: whole as u64,
            waiting,
        })
    }

    /// Keep `request` for good before returning. One already kept is not kept twice.
    pub(super) fn keep(&mut self, mut request: Request) -> io::Result<()> {
        if self.waiting.iter().any(|kept| kept.op_id == request.op_id) {
            return Ok(());
        }
        request.spooled = true;
        let line = Frame::Request(request.clone()).encode().map_err(io::Error::other)?;
        let end = self.len + line.len() as u64;
        if end > MAX_BYTES {
            return Err(io::Error::other(format!("{MAX_BYTES} bytes are waiting already")));
        }
        let written = self
            .file
            .set_len(self.len)
            .and_then(|()| self.file.write_all_at(&line, self.len))
            .and_then(|()| self.file.sync_data());
        if let Err(error) = written {
            // The agent is told it failed, so a restart must not find it.
            self.file.set_len(self.len)?;
            return Err(error);
        }
        self.len = end;
        self.waiting.push_back(request);
        Ok(())
    }

    pub(super) fn first(&self) -> Option<&Request> {
        self.waiting.front()
    }

    pub(super) fn len(&self) -> usize {
        self.waiting.len()
    }

    /// The first operation has the hub's answer.
    pub(super) fn delivered(&mut self) -> io::Result<()> {
        self.waiting.pop_front();
        if self.waiting.is_empty() {
            self.file.set_len(0)?;
            self.len = 0;
        }
        Ok(())
    }
}

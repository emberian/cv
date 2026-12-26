//! The operations a place has promised to deliver, on disk in the order it took them.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use super::wire::{Frame, Kept};
use super::{Request, PROTOCOL};

const MAX_BYTES: u64 = 64 << 20;

/// The file in `bus`. Its name has the protocol in it: a cv that speaks another one would read the lines by
/// other rules, and cannot be trusted to leave alone what it opens.
pub(super) fn file(bus: &Path) -> PathBuf {
    named(bus, PROTOCOL)
}

fn named(bus: &Path, protocol: u32) -> PathBuf {
    bus.join(format!("spool-{protocol}.jsonl"))
}

/// What an earlier cv may have left. Up to 2 every protocol had the first name.
fn earlier_files(bus: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    std::iter::once(bus.join("spool.jsonl")).chain((2..PROTOCOL).map(|protocol| named(bus, protocol)))
}

/// The file is appended to, and written anew without what was delivered once nothing more can go to
/// the hub at hand. After a crash the delivered part is sent again, and the hub knows each operation by
/// its `op_id`.
///
/// Each operation is for the one database its agent joined. One that cannot be delivered there now, for
/// whatever reason, stays: somebody was told that it is kept.
pub(super) struct Spool {
    path: PathBuf,
    file: File,
    len: u64,
    waiting: VecDeque<Entry>,
    /// Decodable operations still waiting, including refused and foreign-hub requests.
    op_ids: HashSet<String>,
    /// Something in the file is not in `waiting`.
    stale: bool,
    /// `file` has the name `path` by a rename that a power cut may still undo.
    unsettled: bool,
    /// Makes the names in a file's directory last. A test has it fail.
    pub(super) sync_dir: fn(&Path) -> io::Result<()>,
}

struct Entry {
    /// As it was written, whichever cv wrote it.
    line: Vec<u8>,
    /// Or why this cv cannot send it.
    request: Result<Request, String>,
    /// The hub at hand would not have it, and there was no inbox to return it to.
    refused: Option<String>,
    /// Legacy spools may already contain this operation again, later in the file.
    repeated: bool,
}

impl Entry {
    fn read(line: &[u8]) -> Self {
        let v = serde_json::from_slice::<Value>(line)
            .ok()
            .and_then(|value| value.get("v")?.as_u64());
        let request = match (v, Frame::decode(line)) {
            (Some(v), _) if v != u64::from(PROTOCOL) => {
                Err(format!("it is of protocol {v}, and this cv speaks {PROTOCOL}"))
            }
            (_, Ok(Frame::Request(request))) => Ok(request),
            (_, Ok(_)) => Err("it is not an operation".into()),
            (_, Err(unread)) => Err(unread.reason),
        };
        Self {
            line: line.to_vec(),
            request,
            refused: None,
            repeated: false,
        }
    }

    /// Why it cannot go to `db`; `None` if it can.
    fn obstacle(&self, db: Option<&str>) -> Option<String> {
        let request = match &self.request {
            Ok(request) => request,
            Err(why) => return Some(why.clone()),
        };
        let its = request.op.actor().map(|actor| actor.db.as_str());
        match db {
            Some(db) if its != Some(db) => Some("it was said to another hub".into()),
            _ => self.refused.clone(),
        }
    }
}

impl Spool {
    /// The spool in `bus`, with what an earlier cv kept there.
    pub(super) fn open(bus: &Path) -> Result<Self> {
        let path = file(bus);
        for earlier in earlier_files(bus) {
            carry_over(&earlier, &path).with_context(|| format!("the spool {}", earlier.display()))?;
        }
        Self::read(&path).with_context(|| format!("the spool {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        sync_dir(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let whole = whole_lines(&bytes);
        let mut waiting: VecDeque<_> = whole.split_inclusive(|b| *b == b'\n').map(Entry::read).collect();
        let mut op_ids = HashSet::new();
        for entry in waiting.iter_mut().rev() {
            if let Ok(request) = &entry.request {
                entry.repeated = !op_ids.insert(request.op_id.clone());
            }
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            len: whole.len() as u64,
            waiting,
            op_ids,
            stale: false,
            unsettled: false,
            sync_dir,
        })
    }

    /// Keep `request` for good before returning. One already kept is not kept twice.
    pub(super) fn keep(&mut self, mut request: Request) -> io::Result<()> {
        self.settle()?;
        if self.op_ids.contains(&request.op_id) {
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
        self.op_ids.insert(request.op_id.clone());
        self.waiting.push_back(Entry {
            line,
            request: Ok(request),
            refused: None,
            repeated: false,
        });
        Ok(())
    }

    fn find(&self, op_id: &str) -> Option<usize> {
        let is = |entry: &Entry| entry.request.as_ref().is_ok_and(|request| request.op_id == op_id);
        self.waiting.iter().position(is)
    }

    /// The first operation that can go to `db`.
    pub(super) fn next(&self, db: &str) -> Option<&Request> {
        let entry = self.waiting.iter().find(|entry| entry.obstacle(Some(db)).is_none())?;
        entry.request.as_ref().ok()
    }

    pub(super) fn len(&self) -> usize {
        self.waiting.len()
    }

    /// What cannot go to `db`.
    pub(super) fn kept(&self, db: Option<&str>) -> impl Iterator<Item = Kept> + '_ {
        let db = db.map(str::to_owned);
        self.waiting.iter().filter_map(move |entry| {
            let why = entry.obstacle(db.as_deref())?;
            let request = entry.request.as_ref().ok();
            let said = request.and_then(|request| request.op.said());
            Some(Kept {
                who: said.map(|(actor, _)| actor.into()),
                said_at: request.and_then(|request| request.said_at),
                text: match said {
                    Some((_, text)) => text.chars().take(200).collect(),
                    None => String::from_utf8_lossy(&entry.line).chars().take(200).collect(),
                },
                why,
            })
        })
    }

    /// A new link: what the hub refused before may be welcome now.
    pub(super) fn try_again(&mut self) {
        self.waiting.iter_mut().for_each(|entry| entry.refused = None);
    }

    /// `op_id` has the answer of the hub that has `db`.
    pub(super) fn delivered(&mut self, op_id: &str, db: &str) -> io::Result<()> {
        if let Some(at) = self.find(op_id) {
            if !self.waiting.remove(at).expect("found entry").repeated {
                self.op_ids.remove(op_id);
            }
            self.stale = true;
        }
        self.tidy(db)
    }

    /// The hub that has `db` refused `op_id`, and nobody there can be told.
    pub(super) fn refused(&mut self, op_id: &str, db: &str, why: String) -> io::Result<()> {
        if let Some(at) = self.find(op_id) {
            self.waiting[at].refused = Some(why);
        }
        self.tidy(db)
    }

    /// Take what was delivered out of the file, once, when nothing more can go to `db`.
    fn tidy(&mut self, db: &str) -> io::Result<()> {
        if !self.stale || self.next(db).is_some() {
            return Ok(());
        }
        if self.waiting.is_empty() {
            self.file.set_len(0)?;
            self.len = 0;
        } else {
            let lines: Vec<u8> = self.waiting.iter().flat_map(|entry| &entry.line).copied().collect();
            // From the rename on this is the file, whatever fails after it.
            self.file = replace(&self.path, &lines)?;
            self.len = lines.len() as u64;
            self.unsettled = true;
        }
        self.stale = false;
        self.settle()
    }

    /// Until this succeeds a restart may find the file from before the rename, so nothing is promised.
    fn settle(&mut self) -> io::Result<()> {
        if self.unsettled {
            (self.sync_dir)(&self.path)?;
            self.unsettled = false;
        }
        Ok(())
    }
}

/// A line without its end was being written when the place died, and was promised to nobody.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1)]
}

/// Put the lines of `earlier` behind those of `path`, and take that file away. Cut short, the next start
/// does it again, and a line that is there already is not taken twice.
fn carry_over(earlier: &Path, path: &Path) -> io::Result<()> {
    let read = |path: &Path| match std::fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    };
    let Some(theirs) = read(earlier)? else { return Ok(()) };
    let ours = read(path)?.unwrap_or_default();
    let ours = whole_lines(&ours);
    let there: HashSet<&[u8]> = ours.split_inclusive(|b| *b == b'\n').collect();
    let mut lines = ours.to_vec();
    for line in whole_lines(&theirs).split_inclusive(|b| *b == b'\n') {
        if !there.contains(line) {
            lines.extend(line);
        }
    }
    replace(path, &lines)?;
    sync_dir(path)?;
    std::fs::remove_file(earlier)?;
    sync_dir(path)
}

/// Give `path` this content, whole or not at all. The name lasts once its directory is synced.
fn replace(path: &Path, lines: &[u8]) -> io::Result<File> {
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)?;
    file.write_all(lines)?;
    file.sync_all()?;
    std::fs::rename(&new, path)?;
    Ok(file)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(dir) => File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

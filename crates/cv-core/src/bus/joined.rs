//! What this machine knows of the agents that joined from it: `bus/agents/<pid>-<start>.json`, one
//! file for each harness process, so that an agent need not repeat its name.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::serve::log;
use super::{Actor, Turns};
use crate::lanes::{Parents, TurnWatch};

/// The turn an agent has in the queue. `cv bus wait` asks for it again, which keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    pub turn: i64,
    /// As the agent named them, to tell it what the turn is for.
    pub resources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Joined {
    pub actor: Actor,
    pub session: Option<String>,
    /// The harness's own id of a sub-agent. `None` is the session's main conversation.
    pub agent: Option<String>,
    pub joined_at: i64,
    pub queued: Option<Queued>,
    /// What shows whether this conversation has stopped, from its join on. `None` where nothing does.
    pub watch: Option<TurnWatch>,
}

pub fn dir(bus: &Path) -> PathBuf {
    bus.join("agents")
}

pub fn file(bus: &Path, pid: i64, started: i64) -> PathBuf {
    dir(bus).join(format!("{pid}-{started}.json"))
}

pub fn read(file: &Path) -> Result<Vec<Joined>> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Change one file while no other verb does. An error from `edit` leaves it as it was.
pub fn change<T>(bus: &Path, file: &Path, edit: impl FnOnce(&mut Vec<Joined>) -> Result<T>) -> Result<T> {
    let dir = dir(bus);
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    let mut joined = read(file)?;
    let before = joined.clone();
    let done = edit(&mut joined)?;
    if joined != before {
        let bytes = serde_json::to_vec(&joined)?;
        crate::publish::publish_reader(file, "bus", &bytes[..], crate::publish::Claim::Replace)?;
    }
    Ok(done)
}

/// Every file here, with the process it is for.
pub fn files(bus: &Path) -> Vec<(PathBuf, i64, i64)> {
    std::fs::read_dir(dir(bus))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let (pid, started) = path.file_name()?.to_str()?.strip_suffix(".json")?.split_once('-')?;
            let (pid, started) = (pid.parse().ok()?, started.parse().ok()?);
            Some((path, pid, started))
        })
        .collect()
}

/// The place's view of how its agents' turns stand. It reads each transcript byte once.
#[derive(Default)]
pub(super) struct Look {
    /// By name and join, since who joins again starts afresh.
    watches: HashMap<(Actor, i64), Seen>,
    parents: Parents,
    /// What was said of each file that could not be read, so that it is said once.
    complaints: HashMap<PathBuf, String>,
}

struct Seen {
    watch: TurnWatch,
    /// The length at which reading failed: it is tried again when there is more.
    failed_at: Option<(u64, String)>,
}

impl Look {
    /// How they stand now. No agent of this machine can join before the lock is dropped, so a place
    /// that holds it until this is on its way cannot take a new join for the turn before. `None`
    /// when one is joining at this moment.
    pub(super) fn look(&mut self, bus: &Path) -> Option<(File, Turns)> {
        let dir = dir(bus);
        std::fs::create_dir_all(&dir).ok()?;
        let lock = File::create(dir.join("lock")).ok()?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock | TryLockError::Error(_)) => return None,
        }
        let mut complaints = HashMap::new();
        let mut kept = HashMap::new();
        for (file, _, _) in files(bus) {
            match read(&file) {
                Ok(joined) => {
                    for joined in joined {
                        let Some(watch) = joined.watch else { continue };
                        let key = (joined.actor, joined.joined_at);
                        let seen = self.watches.remove(&key).unwrap_or(Seen { watch, failed_at: None });
                        kept.insert(key, seen);
                    }
                }
                Err(error) => {
                    complaints.insert(file, format!("{error:#}"));
                }
            }
        }
        let watches: Vec<&TurnWatch> = kept.values().map(|seen| &seen.watch).collect();
        if let Err(unread) = self.parents.read(&watches) {
            complaints.extend(unread.into_iter().map(|(path, error)| (path, format!("{error:#}"))));
        }
        let mut turns = Turns::default();
        for ((actor, _), seen) in &mut kept {
            if seen
                .watch
                .parent
                .as_ref()
                .is_some_and(|(_, path)| complaints.contains_key(path))
            {
                continue; // It may have returned, for all one can tell.
            }
            match seen.has_stopped(&self.parents) {
                Ok(true) => turns.stopped.push(actor.clone()),
                Ok(false) => turns.working.push(actor.clone()),
                Err(why) => {
                    complaints.insert(seen.watch.transcript.clone(), why);
                }
            }
        }
        self.watches = kept;
        for (path, why) in &complaints {
            if self.complaints.get(path) != Some(why) {
                log(format_args!(
                    "place: {} cannot be read, so whether its agent has stopped is not known: {why}",
                    path.display()
                ));
            }
        }
        self.complaints = complaints;
        for list in [&mut turns.working, &mut turns.stopped] {
            list.sort_by(|a, b| (&a.channel, &a.name).cmp(&(&b.channel, &b.name)));
        }
        Some((lock, turns))
    }
}

impl Seen {
    fn has_stopped(&mut self, parents: &Parents) -> Result<bool, String> {
        let len = std::fs::metadata(&self.watch.transcript).map_or(0, |m| m.len());
        if let Some((at, why)) = &self.failed_at {
            if *at == len {
                return Err(why.clone());
            }
        }
        let found = self.watch.has_stopped(parents).map_err(|error| format!("{error:#}"));
        self.failed_at = found.as_ref().err().map(|why| (len, why.clone()));
        found
    }
}

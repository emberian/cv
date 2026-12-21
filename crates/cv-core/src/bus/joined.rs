//! What this machine knows of the agents that joined from it: `bus/agents/<pid>-<start>.json`, one
//! file for each harness process, so that an agent need not repeat its name.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::Actor;
use crate::lanes::TurnWatch;

/// A lock an agent is queued for. `cv bus wait` asks for it again, which keeps its turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    pub resources: Vec<String>,
    pub ttl_ms: i64,
    pub intent: Option<String>,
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

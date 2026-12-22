//! Transcripts that cannot be read: a fault in one is that session's own, never the pass's.
//!
//! A panic while reading a session is contained ([`cv_core::contained`]) and fails that session alone. On the
//! same source it would come again, so the session is remembered beside the index ([`Unread`]) and
//! left alone until its source changes, another cv reads it, or a rebuild asks. Any other failure (a
//! file that cannot be opened, say) can pass by itself and is tried again by the next pass.
use super::Unreadable;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// A session whose read panicked.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Fault {
    /// The `(mtime, size)` of its source then.
    pub(super) at: (i64, i64),
    pub(super) why: Unreadable,
}

/// The sessions left alone, by selector.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(super) struct Unread {
    /// The cv that failed on them: another may do better.
    by: Option<(i64, u64)>,
    sessions: BTreeMap<String, Fault>,
}

/// This cv: its executable's modification time and size.
fn this_cv() -> Option<(i64, u64)> {
    let exe = std::env::current_exe().and_then(std::fs::metadata).ok()?;
    let modified = exe.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((i64::try_from(modified.as_nanos()).ok()?, exe.len()))
}

impl Unread {
    fn path(dir: &Path) -> PathBuf {
        dir.join("unread.json")
    }

    /// What this cv found unreadable in the index at `dir`.
    pub(super) fn load(dir: &Path) -> Self {
        let by = this_cv();
        std::fs::read(Self::path(dir))
            .ok()
            .and_then(|stored| serde_json::from_slice::<Self>(&stored).ok())
            .filter(|unread| unread.by == by)
            .unwrap_or(Self {
                by,
                sessions: BTreeMap::new(),
            })
    }

    /// Why `selector` is left alone, while its source is still the one of `(mtime, size)`.
    pub(super) fn of(&self, selector: &str, at: (i64, i64)) -> Option<&Unreadable> {
        let fault = self.sessions.get(selector).filter(|fault| fault.at == at)?;
        Some(&fault.why)
    }

    /// Forget the sessions `read` names and remember `faults`. Best effort: without it a session is
    /// only read again.
    pub(super) fn update(&mut self, dir: &Path, read: &HashSet<String>, faults: Vec<(String, Fault)>) {
        let before = self.sessions.len();
        self.sessions.retain(|selector, _| !read.contains(selector));
        if faults.is_empty() && self.sessions.len() == before {
            return;
        }
        self.sessions.extend(faults);
        let staged = dir.join(format!(".unread-{}", std::process::id()));
        let written = std::fs::write(&staged, serde_json::to_vec(self).unwrap_or_default())
            .and_then(|()| std::fs::rename(&staged, Self::path(dir)));
        if written.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
    }
}

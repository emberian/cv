//! Cross-process advisory file lock for the append-only task log.
//!
//! RAII guard for an OS `flock`-style **exclusive lock** on a dedicated `.lock` file. Closing the
//! file (drop) releases the lock, and the kernel releases it on process death too — so a crashed
//! holder can never wedge the store, and there is no stale-lock steal path (a `remove_file` +
//! re-create dance could crown two winners and cascade-steal a *live* holder's lock). The lockfile
//! itself is never removed: unlinking it would let the next locker open a fresh inode and lock
//! *that*, silently breaking mutual exclusion.
//!
//! Use this lock for read-modify-write transactions. The [`crate::lanes`] event ledger instead
//! appends independent rows without a lock and skips torn lines when reading; it remains stored
//! state, not a transactional task log.

use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};
#[cfg(not(target_family = "wasm"))]
use fs4::fs_std::FileExt;

pub(crate) struct FileLock {
    _file: File,
}

impl FileLock {
    /// Acquire the lock, blocking until the current holder (if any) releases it.
    pub(crate) fn acquire(path: &Path) -> Result<FileLock> {
        let file = Self::open(path)?;
        // wasm32 has no file locking (and no cross-process concurrency): the open alone suffices.
        #[cfg(not(target_family = "wasm"))]
        file.lock_exclusive()
            .with_context(|| format!("locking lockfile {}", path.display()))?;
        Ok(FileLock { _file: file })
    }

    /// Acquire the lock, or `None` at once when someone holds it.
    #[cfg(all(unix, feature = "sqlite"))]
    pub(crate) fn try_acquire(path: &Path) -> Result<Option<FileLock>> {
        let file = Self::open(path)?;
        let free = file
            .try_lock_exclusive()
            .with_context(|| format!("locking lockfile {}", path.display()))?;
        Ok(free.then_some(FileLock { _file: file }))
    }

    fn open(path: &Path) -> Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("creating lockfile {}", path.display()))
    }
}

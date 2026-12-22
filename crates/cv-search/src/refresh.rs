//! Keeping the full-text index fresh without anybody remembering to.
//!
//! A search answers from the index as it stands and never refreshes it: work done inside a search
//! dies with the caller's timeout, and the next search would begin it again. Instead whatever runs
//! often anyway (a search, an agent's hook) asks [`due`], which costs one lock and one `stat`, and
//! when a refresh is due starts one detached `cv index --background`.
//!
//! **Once.** The turn file's lock is held by the refresh for as long as it runs and by [`due`]
//! while it decides, so many callers start one refresh. The kernel drops the lock with the process,
//! so a killed refresh is due again after [`WAIT`].
//!
//! **Cheap.** A refresh leaves in the turn file how long to wait before the next: [`WAIT`], or
//! [`REST`] times what this one took when that is longer, so it runs a small share of the time
//! however large the corpus or busy the machine.
//!
//! **Progress.** Sessions are read newest first and committed in batches, each with the record of
//! what it was read from, so a refresh cut short anywhere leaves less for the next. [`Coverage`]
//! says beside the index how far it has come, which is what a search reports.
use anyhow::{Context, Result};
use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The shortest wait between the end of one refresh and the start of the next.
const WAIT: Duration = Duration::from_secs(120);

/// A refresh rests this many times as long as it ran.
const REST: u32 = 10;

/// The longest rest: a first build that took hours must not leave the day after it unindexed.
const LONGEST_REST: Duration = Duration::from_secs(1800);

/// A background refresh leaves this much of the index's disk free, or a twentieth of a small disk.
const FREE_BYTES: u64 = 20 << 30;

/// Set, nothing starts a refresh by itself: test harnesses, whose temporary homes it would outlive.
const OFF_VAR: &str = "CV_NO_REFRESH";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn turn_file() -> Option<std::fs::File> {
    let cache = cv_core::env::cv_cache()?;
    std::fs::create_dir_all(&cache).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(cache.join(".refresh.lock"))
        .ok()
}

/// Write how long to wait before the next refresh; the file's modification time is when from.
fn rest(turn: &mut std::fs::File, wait: Duration) -> std::io::Result<()> {
    turn.rewind()?;
    turn.set_len(0)?;
    write!(turn, "{}", wait.as_secs())
}

/// Whether the caller should start a refresh now. `true` takes the turn: until [`WAIT`] has passed
/// nobody else is told so.
pub fn due() -> bool {
    if cv_core::env::frozen() || cv_core::env::var_os(OFF_VAR).is_some_and(|v| !v.is_empty()) {
        return false;
    }
    let Some(mut turn) = turn_file() else { return false };
    if turn.try_lock().is_err() {
        return false;
    }
    let mut wait = String::new();
    let _ = turn.read_to_string(&mut wait);
    // An empty file is a first run. A clock set back makes no file wait for it to catch up.
    let resting = wait.trim().parse().is_ok_and(|wait| {
        turn.metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < Duration::from_secs(wait)))
    });
    !resting && rest(&mut turn, WAIT).is_ok()
}

/// The running refresh's hold on the turn; `None` when another refresh has it.
pub struct Turn(std::fs::File, SystemTime);

impl Turn {
    pub fn take() -> Option<Self> {
        let turn = turn_file()?;
        turn.try_lock().ok()?;
        Some(Self(turn, SystemTime::now()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let ran = self.1.elapsed().unwrap_or_default();
        let _ = rest(&mut self.0, (ran * REST).clamp(WAIT, LONGEST_REST));
    }
}

/// How far the index at a directory covers its sources, as the last pass over it left word.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Coverage {
    /// When the last pass that left nothing unread began (unix seconds). What changed later is
    /// not in the index.
    pub as_of: Option<i64>,
    /// When the latest pass began.
    pub began: i64,
    /// The sessions the latest pass found, and those of them it has not read yet. `None` until it
    /// has compared them with the index.
    pub sessions: usize,
    pub unread: Option<usize>,
    /// Why the latest pass ended early.
    pub stopped: Option<String>,
}

impl Coverage {
    fn path(dir: &Path) -> PathBuf {
        dir.join("coverage.json")
    }

    /// `None` when no pass has left word at `dir`.
    pub fn read(dir: &Path) -> Option<Self> {
        serde_json::from_slice(&std::fs::read(Self::path(dir)).ok()?).ok()
    }

    /// Best effort: the coverage describes the index and never decides what a pass reads.
    fn write(&self, dir: &Path) {
        let staged = dir.join(format!(".coverage-{}", std::process::id()));
        let written = std::fs::create_dir_all(dir)
            .and_then(|()| std::fs::write(&staged, serde_json::to_vec(self).unwrap_or_default()))
            .and_then(|()| std::fs::rename(&staged, Self::path(dir)));
        if written.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
    }

    pub(crate) fn begin(dir: &Path) {
        let last = Self::read(dir).unwrap_or_default();
        Self {
            as_of: last.as_of,
            began: now(),
            ..Default::default()
        }
        .write(dir);
    }

    /// `unread` of the `sessions` this pass found are still to read.
    pub(crate) fn progress(dir: &Path, sessions: usize, unread: usize) {
        let last = Self::read(dir).unwrap_or_default();
        Self {
            sessions,
            unread: Some(unread),
            ..last
        }
        .write(dir);
    }

    pub(crate) fn end<T>(dir: &Path, result: &Result<T>) {
        let mut coverage = Self::read(dir).unwrap_or_default();
        match result {
            Ok(_) => coverage.as_of = Some(coverage.began),
            Err(why) => coverage.stopped = Some(cv_core::ir::truncate(&format!("{why:#}"), 200)),
        }
        coverage.write(dir);
    }

    /// What a search that read the index alone did not cover.
    pub fn line(&self) -> String {
        let ago = |at: i64| crate::fts::fmt_age_ns(now().saturating_sub(at).saturating_mul(1_000_000_000));
        let stopped = self
            .stopped
            .as_ref()
            .map_or(String::new(), |why| format!("; the last refresh stopped: {why}"));
        match (self.as_of, self.unread) {
            (Some(at), None | Some(0)) => {
                format!("the index is as of {} ago; anything newer was not searched{stopped}", ago(at))
            }
            (Some(at), Some(unread)) => format!(
                "the index is as of {} ago; {unread} session(s) that changed since are still being read into it{stopped}",
                ago(at)
            ),
            (None, Some(unread)) => format!(
                "the index is being built and holds {} of {} sessions so far, newest first; the rest were not searched{stopped}",
                self.sessions.saturating_sub(unread),
                self.sessions
            ),
            (None, None) => format!(
                "the index is being built (begun {} ago) and holds few sessions yet{stopped}",
                ago(self.began)
            ),
        }
    }
}

/// `cv index --background`: bring the default index up to date, unless another refresh is at it.
/// Two threads: enough that one giant session does not hold up the rest.
pub fn run(subagents: bool) -> Result<()> {
    let Some(_turn) = Turn::take() else { return Ok(()) };
    cv_core::with_worker_threads(2, || {
        crate::fts::refresh(&crate::default_tantivy_dir(), subagents).map(|_| ())
    })
}

/// Refuse to fill a disk that has no room for what is left to read: a refresh nobody asked for must
/// not be what fills it. An index and its catalog take up to half of the source they cover. A disk
/// that cannot be asked is not known to be full.
pub(crate) fn check_room(dir: &Path, source_bytes: u64) -> Result<()> {
    let Some((free, total)) = cv_core::doctor::disk_space(dir) else {
        return Ok(());
    };
    let needs = FREE_BYTES.min(total / 20) + source_bytes / 2;
    anyhow::ensure!(
        free >= needs,
        "{} GiB are free on its disk and a refresh by itself wants {}; `cv index` refreshes it anyway",
        free >> 30,
        needs >> 30
    );
    Ok(())
}

/// Start `cv index --background` on its own, when one is due. It gets its own process group, so
/// that whatever stops the caller (an agent's timeout stops the group) leaves it running, the
/// lowest priority but one the scheduler still serves, and no share in the caller's output.
pub fn start_if_due(exe: impl FnOnce() -> std::io::Result<PathBuf>) {
    if !due() {
        return;
    }
    let start = || -> Result<()> {
        let exe = exe().context("locating cv")?;
        #[cfg(unix)]
        let mut command = {
            use std::os::unix::process::CommandExt;
            let mut nice = cv_core::env::command("nice");
            nice.args(["-n", "10"]).arg(exe).process_group(0);
            nice
        };
        #[cfg(not(unix))]
        let mut command = cv_core::env::command(exe);
        if let Some(cache) = cv_core::env::cv_cache() {
            command.current_dir(cache);
        }
        let mut child = command
            .args(["index", "--background"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        // A long-lived caller (`cv serve`) collects it when it ends.
        std::thread::spawn(move || child.wait());
        Ok(())
    };
    if let Err(why) = start() {
        cv_core::env::warn_once("automatic index refresh", format_args!("{why:#}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cv-refresh-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn one_caller_is_told_a_refresh_is_due_and_nobody_while_one_runs_or_rests() {
        let home = scratch();
        let _env = cv_core::env::Env::from_vars([("CLUSTERVISION_HOME", home.to_str().unwrap())]).enter();
        let told = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..8).map(|_| scope.spawn(cv_core::env::carry(due))).collect();
            callers
                .into_iter()
                .map(|c| usize::from(c.join().unwrap()))
                .sum::<usize>()
        });
        assert_eq!(told, 1);
        let turn = Turn::take().expect("nothing runs");
        assert!(Turn::take().is_none() && !due());
        drop(turn);
        assert!(!due(), "it rests after it ran");
        let back = |secs| {
            let file = std::fs::File::options()
                .write(true)
                .open(home.join(".refresh.lock"))
                .unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(secs))
                .unwrap();
        };
        back(WAIT.as_secs() + 1);
        assert!(due() && !due());
        // Killed at once, it is due again when the wait is over, whatever it had planned.
        back(WAIT.as_secs() + 1);
        assert!(due());
        let _frozen = cv_core::env::Env::current().as_ref().clone().with_frozen().enter();
        back(WAIT.as_secs() + 1);
        assert!(!due(), "--frozen starts nothing");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn coverage_says_what_a_pass_left_out_and_a_cut_pass_keeps_the_last_whole_one() {
        let home = scratch();
        let dir = home.join("index");
        assert_eq!(Coverage::read(&dir), None);
        Coverage::begin(&dir);
        Coverage::progress(&dir, 50, 20);
        let line = Coverage::read(&dir).unwrap().line();
        assert!(line.contains("holds 30 of 50 sessions"), "{line}");
        Coverage::progress(&dir, 50, 0);
        Coverage::end(&dir, &Ok(()));
        let whole = Coverage::read(&dir).unwrap();
        assert!(whole.as_of.is_some() && whole.line().contains("as of"), "{whole:?}");
        Coverage::begin(&dir);
        Coverage::progress(&dir, 60, 7);
        Coverage::end::<()>(&dir, &Err(anyhow::anyhow!("disk full")));
        let cut = Coverage::read(&dir).unwrap();
        assert_eq!(cut.as_of, whole.as_of);
        assert!(
            cut.line().contains("7 session(s)") && cut.line().contains("disk full"),
            "{}",
            cut.line()
        );
        std::fs::remove_dir_all(&home).unwrap();
    }
}

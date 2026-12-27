//! A wall-clock bound on the source reads of one command.
//!
//! A read-only command that answers from transcripts (`cv pack`) can meet a source it reads
//! slowly: a huge live session, a cold disk, or a slow path no one has found yet. On a host that
//! allows one cv read at a time, that read holds every other cv command (and the index pass) for
//! its whole runtime. A [`Wall`] bounds it: the command installs one with [`within`], each
//! bounded read wraps its sink in [`Guard`], and a read still going when the wall passes stops
//! there. The command then answers from what was read and says so ([`Cut`], [`note`]).
//!
//! Only reads that keep nothing wrap their sinks: a read cut short must never be recorded as the
//! whole source. The bound is checked as each message arrives, so one message slower than the wall
//! still finishes.
//!
//! The setting follows cv's convention: a flag, else an environment variable, else the config
//! file, else the named default; `0` means no bound.
use crate::ir::{Message, Session};
use crate::stream::{Checkpoint, Flow, MessageSink, Tier};
use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

/// The bound a `cv pack` reads under when no flag, variable or config names one, in seconds.
pub const PACK_WALL_SECS: u64 = 20;
/// The variable that sets `cv pack`'s bound when no flag does: seconds, `0` for none.
pub const PACK_WALL_VAR: &str = "CV_PACK_WALL_SECS";

/// Where a wall was set, as the note names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setter {
    Flag,
    Env,
    Config,
    Default,
}

/// A deadline for a command's source reads, counted from when it was made.
#[derive(Debug, Clone)]
pub struct Wall {
    started: Instant,
    limit: Duration,
    /// How the setting reads in the note, e.g. `--wall-secs` or `CV_PACK_WALL_SECS`.
    named: String,
}

impl Wall {
    /// A wall `limit` from now; `named` is the setting the note names.
    pub fn new(limit: Duration, named: impl Into<String>) -> Self {
        Self {
            started: Instant::now(),
            limit,
            named: named.into(),
        }
    }

    /// The wall a setting names: `flag`, else `$var`, else the config's value, else `default`,
    /// all in seconds; `None` when the one that applies is `0`. A `$var` that is not a
    /// count of seconds is an error, the caller's mistake.
    pub fn resolve(
        flag: Option<u64>,
        (flag_name, var, key): (&str, &str, &str),
        config: Option<u64>,
        default: u64,
    ) -> anyhow::Result<Option<Self>> {
        let env = crate::env::var_os(var).filter(|v| !v.is_empty());
        let (secs, named) = match (flag, env, config) {
            (Some(secs), _, _) => (secs, flag_name.to_owned()),
            (None, Some(raw), _) => {
                let raw = raw.to_string_lossy();
                let secs = raw
                    .trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("{var}={raw:?}: expected a count of seconds (0 for no bound)"))?;
                (secs, var.to_owned())
            }
            (None, None, Some(secs)) => (secs, format!("config {key}")),
            (None, None, None) => (default, format!("{flag_name}, default")),
        };
        Ok((secs > 0).then(|| Self::new(Duration::from_secs(secs), named)))
    }
}

/// A read the wall stopped: which source, and how much of it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// The session read, as the note names it.
    pub session: String,
    /// Messages delivered before the stop.
    pub messages: usize,
    /// Bytes of the source read before the stop, when its reader reports positions.
    pub read: Option<u64>,
    /// The source's length when the read began, when it is one file.
    pub total: Option<u64>,
}

struct Bound {
    wall: Wall,
    /// Where the [`share`] being run ends, inside the wall.
    share: Option<Instant>,
    cuts: Vec<Cut>,
    /// The wall passed while looking for the sources ([`search`]), before any was read.
    lost_in_search: bool,
}

impl Bound {
    /// When reads stop: the share's end while one is running, else the wall's.
    fn end(&self) -> Instant {
        let wall = self.wall.started + self.wall.limit;
        self.share.map_or(wall, |share| share.min(wall))
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Bound>> = const { RefCell::new(None) };
}

/// Run `f` with every bounded read on this thread under `wall` (none when `None`), and return
/// what it gave back with the reads the wall stopped, in order.
pub fn within<T>(wall: Option<Wall>, f: impl FnOnce() -> T) -> (T, Vec<Cut>) {
    let outer = CURRENT.with(|c| {
        c.replace(wall.map(|wall| Bound {
            wall,
            share: None,
            cuts: Vec::new(),
            lost_in_search: false,
        }))
    });
    struct Restore(Option<Option<Bound>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(outer) = self.0.take() {
                CURRENT.with(|c| c.replace(outer));
            }
        }
    }
    let mut restore = Restore(Some(outer));
    let value = f();
    let mine = CURRENT.with(|c| c.replace(restore.0.take().unwrap_or_default()));
    (value, mine.map(|b| b.cuts).unwrap_or_default())
}

/// Whether a wall is in force on this thread.
pub fn bounded() -> bool {
    CURRENT.with(|c| c.borrow().is_some())
}

fn passed() -> bool {
    CURRENT.with(|c| c.borrow().as_ref().is_some_and(|b| Instant::now() >= b.end()))
}

/// Run `f` with its bounded reads on this thread held to one of `among` equal parts of the time
/// left, so that one slow source does not take the time of those after it. Time a read leaves
/// unused is there for the next. With no wall in force `f` runs unchanged.
pub fn share<T>(among: usize, f: impl FnOnce() -> T) -> T {
    let outer = CURRENT.with(|c| {
        c.borrow_mut().as_mut().map(|b| {
            let now = Instant::now();
            let part = b.end().saturating_duration_since(now) / u32::try_from(among.max(1)).unwrap_or(u32::MAX);
            b.share.replace(now + part)
        })
    });
    let value = f();
    if let Some(outer) = outer {
        CURRENT.with(|c| {
            if let Some(b) = c.borrow_mut().as_mut() {
                b.share = outer;
            }
        });
    }
    value
}

/// Run `f`, a search for the sources about to be read. When the wall passes during it, the note
/// says the search left no time to read, not that the reads were slow.
pub fn search<T>(f: impl FnOnce() -> T) -> T {
    let before = passed();
    let value = f();
    if !before && passed() {
        CURRENT.with(|c| {
            if let Some(b) = c.borrow_mut().as_mut() {
                b.lost_in_search = true;
            }
        });
    }
    value
}

/// How many reads the wall in force has stopped so far.
pub fn cuts() -> usize {
    CURRENT.with(|c| c.borrow().as_ref().map_or(0, |b| b.cuts.len()))
}

/// The note a command prints when the wall in force stopped reads: the bound, where it was set,
/// and how much of each source was read. `None` when nothing was cut (or no wall is in force).
pub fn note() -> Option<String> {
    CURRENT.with(|c| {
        let bound = c.borrow();
        let bound = bound.as_ref().filter(|b| !b.cuts.is_empty())?;
        let reads: Vec<String> = bound
            .cuts
            .iter()
            .map(|cut| {
                let of = match (cut.read, cut.total) {
                    (Some(read), Some(total)) => format!(", {} of {}", mib(read), mib(total)),
                    (None, Some(total)) => format!(" of a {} source", mib(total)),
                    _ => String::new(),
                };
                if bound.lost_in_search && cut.messages == 0 {
                    return format!("{}: the search left no time to read messages", cut.session);
                }
                format!("{} read to message {}{of}", cut.session, cut.messages)
            })
            .collect();
        Some(format!(
            "Bounded after {} s (`{}`; 0 for no bound): {}. What follows covers only what was read.",
            bound.wall.limit.as_secs_f64().round(),
            bound.wall.named,
            reads.join("; ")
        ))
    })
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// A sink wrapper that stops its read at the wall in force, if any, and records the stop. With
/// no wall it forwards everything unchanged.
pub struct Guard<'a> {
    inner: &'a mut dyn MessageSink,
    session: String,
    total: Option<u64>,
    messages: usize,
    read: Option<u64>,
    cut: bool,
}

impl<'a> Guard<'a> {
    /// Guard a read of `session` (named in the note) from `path` into `inner`.
    pub fn new(session: &str, path: &Path, inner: &'a mut dyn MessageSink) -> Self {
        Self {
            inner,
            session: session.chars().take(8).collect(),
            total: std::fs::metadata(path).ok().filter(|m| m.is_file()).map(|m| m.len()),
            messages: 0,
            read: None,
            cut: false,
        }
    }

    /// Whether the wall stopped this read.
    pub fn cut(&self) -> bool {
        self.cut
    }
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if !self.cut {
            return;
        }
        let cut = Cut {
            session: std::mem::take(&mut self.session),
            messages: self.messages,
            read: self.read,
            total: self.total,
        };
        CURRENT.with(|c| {
            if let Some(bound) = c.borrow_mut().as_mut() {
                bound.cuts.push(cut);
            }
        });
    }
}

impl MessageSink for Guard<'_> {
    fn tier(&self) -> Tier {
        self.inner.tier()
    }
    fn wants_content(&self) -> bool {
        self.inner.wants_content()
    }
    fn message(&mut self, m: Message) -> Flow {
        if self.cut || passed() {
            self.cut = true;
            return Flow::Stop;
        }
        self.messages += 1;
        self.inner.message(m)
    }
    fn take_error(&mut self) -> Option<anyhow::Error> {
        self.inner.take_error()
    }
    fn meta(&mut self, session: &Session) {
        self.inner.meta(session)
    }
    fn dependency(&mut self, path: &Path) {
        self.inner.dependency(path)
    }
    fn append_only_dependency(&mut self, path: &Path) {
        self.inner.append_only_dependency(path)
    }
    fn wants_checkpoint(&mut self, offset: u64) -> bool {
        self.read = Some(offset);
        !self.cut && self.inner.wants_checkpoint(offset)
    }
    fn wants_final_checkpoint(&mut self, offset: u64) -> bool {
        !self.cut && self.inner.wants_final_checkpoint(offset)
    }
    fn checkpoint(&mut self, cp: &mut Checkpoint) {
        self.inner.checkpoint(cp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Role;

    /// Delivers `n` messages into `sink`, `pause` apart, as a slow reader would.
    fn slow_read(n: usize, pause: Duration, sink: &mut dyn MessageSink) -> usize {
        let mut delivered = 0;
        for _ in 0..n {
            std::thread::sleep(pause);
            if sink.message(Message::new(Role::User)) == Flow::Stop {
                break;
            }
            delivered += 1;
        }
        delivered
    }

    #[test]
    fn a_search_that_takes_the_wall_is_not_told_as_a_slow_read() {
        let wall = Some(Wall::new(Duration::from_millis(5), "--wall-secs"));
        let (note, _) = within(wall, || {
            search(|| std::thread::sleep(Duration::from_millis(10)));
            let mut all = crate::stream::CollectSink::default();
            slow_read(
                1,
                Duration::ZERO,
                &mut Guard::new("abcdefgh", Path::new("/nonexistent"), &mut all),
            );
            note()
        });
        let note = note.unwrap();
        assert!(
            note.contains("abcdefgh: the search left no time to read messages"),
            "{note}"
        );
        assert!(!note.contains("not found"), "{note}");
        assert!(!note.contains("read to message"), "{note}");
    }

    #[test]
    fn a_read_past_the_wall_stops_there_and_says_how_far_it_got() {
        let mut all = crate::stream::CollectSink::default();
        let started = Instant::now();
        let ((delivered, note), cuts) = within(Some(Wall::new(Duration::from_millis(300), "--wall-secs")), || {
            let delivered = slow_read(
                200,
                Duration::from_millis(10),
                &mut Guard::new("00c0ffee-aaaa", Path::new("/nonexistent"), &mut all),
            );
            (delivered, note())
        });
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "took {:?}",
            started.elapsed()
        );
        assert!(delivered < 200 && delivered > 0, "delivered {delivered}");
        assert_eq!(
            cuts,
            vec![Cut {
                session: "00c0ffee".into(),
                messages: delivered,
                read: None,
                total: None
            }]
        );
        assert_eq!(
            note.as_deref(),
            Some(&*format!(
                "Bounded after 0 s (`--wall-secs`; 0 for no bound): 00c0ffee read to message {delivered}. What follows covers only what was read."
            ))
        );
        assert!(!bounded(), "the wall outlived its scope");
    }

    #[test]
    fn a_slow_source_takes_its_share_and_leaves_time_for_the_next() {
        let mut all = crate::stream::CollectSink::default();
        let (delivered, cuts) = within(Some(Wall::new(Duration::from_millis(600), "--wall-secs")), || {
            [200, 3].map(|n| {
                share(if n == 200 { 2 } else { 1 }, || {
                    slow_read(
                        n,
                        Duration::from_millis(10),
                        &mut Guard::new("s", Path::new("/nonexistent"), &mut all),
                    )
                })
            })
        });
        assert!(delivered[0] > 0 && delivered[0] < 200, "{delivered:?}");
        assert_eq!(delivered[1], 3, "the source after a slow one got no time");
        assert_eq!(cuts.len(), 1);
    }

    #[test]
    fn a_read_under_the_wall_or_with_none_is_whole_and_unmarked() {
        for wall in [Some(Wall::new(Duration::from_secs(60), "--wall-secs")), None] {
            let mut all = crate::stream::CollectSink::default();
            let ((delivered, note), cuts) = within(wall, || {
                let delivered = slow_read(
                    20,
                    Duration::ZERO,
                    &mut Guard::new("s", Path::new("/nonexistent"), &mut all),
                );
                (delivered, note())
            });
            assert_eq!(delivered, 20);
            assert!(cuts.is_empty());
            assert_eq!(note, None);
        }
    }

    #[test]
    fn the_setting_is_flag_then_variable_then_config_then_default_and_zero_is_none() {
        let names = ("--wall-secs", "CV_TEST_WALL_SECS_UNSET", "pack.wall_secs");
        let named = |w: Option<Wall>| w.map(|w| (w.limit.as_secs(), w.named));
        assert_eq!(
            named(Wall::resolve(Some(5), names, Some(9), 20).unwrap()),
            Some((5, "--wall-secs".into()))
        );
        assert_eq!(
            named(Wall::resolve(None, names, Some(9), 20).unwrap()),
            Some((9, "config pack.wall_secs".into()))
        );
        assert_eq!(
            named(Wall::resolve(None, names, None, 20).unwrap()),
            Some((20, "--wall-secs, default".into()))
        );
        assert!(Wall::resolve(Some(0), names, Some(9), 20).unwrap().is_none());
        assert!(Wall::resolve(None, names, Some(0), 20).unwrap().is_none());
    }
}

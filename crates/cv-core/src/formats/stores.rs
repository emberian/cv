//! The census of a harness's **homes**: every file, directory and database table it keeps, each
//! one read, known and deliberately not read, or new.
//!
//! The record census finds unknown vocabulary inside the conversations cv already opens. A harness
//! that starts keeping goals in a database beside them was invisible to it. `[[home]]` in
//! `formats/<harness>.toml` accounts for the rest:
//!
//! ```toml
//! [[home]]
//! path = "~/.codex"
//! env = "CODEX_HOME"
//! [home.read]                      # pattern = where cv shows it
//! "goals_1.sqlite#thread_goals" = "show --kind goal"
//! [home.unread]                    # reason = the patterns it covers
//! "credentials: never opened" = ["auth.json"]
//! ```
//!
//! A pattern is a path below the home, `*` matching within one name; a name after `#` is a table
//! of that SQLite file. Of the patterns a name matches, those spelling it most literally apply. A
//! pattern covers everything below it, unless another pattern goes deeper: then each entry there
//! is accounted for by name too. What no pattern matches is new.
//!
//! Only names, sizes, times and SQLite table names are read, never a file's contents or a row, and
//! a file is opened at all only when the manifest names its tables.

use super::Manifest;
use crate::io_admission::{BulkFileType, DirEntryAttr};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// One directory a harness keeps things in.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Home {
    /// `~/…`.
    pub path: String,
    /// The variable that moves this home, when it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    /// Other programs keep things here too: a top-level entry no pattern names is not this
    /// harness's, and no news.
    #[serde(default)]
    pub shared: bool,
    /// An Electron app's profile: Chromium's own files in it ([`CHROMIUM`]) are not the harness's.
    #[serde(default)]
    pub electron: bool,
    /// Pattern → where cv shows it.
    #[serde(default)]
    pub read: BTreeMap<String, String>,
    /// Reason → the patterns it covers.
    #[serde(default)]
    pub unread: BTreeMap<String, Vec<String>>,
}

/// What Chromium and Electron keep in every app's profile: caches, cookies, window state.
const CHROMIUM: &[&str] = &[
    ".updaterId",
    "*Cache",
    "Backups",
    "Cached*",
    "Cookies",
    "Crashpad",
    "DIPS",
    "IndexedDB",
    "InterestGroups",
    "Local State",
    "Local Storage",
    "Network Persistent State",
    "Partitions",
    "Preferences",
    "Service Worker",
    "Session Storage",
    "Shared Dictionary",
    "SharedStorage",
    "TransportSecurity",
    "Trust Tokens",
    "VideoDecodeStats",
    "WebStorage",
    "Workspaces",
    "blob_storage",
    "declarative_performance_observer.db",
    "languagepacks.json",
    "logs",
    "machineid",
    "sentry",
    "shared_proto_db",
];

impl Home {
    fn dir(&self) -> Option<PathBuf> {
        let moved = self.env.as_deref().and_then(crate::env::var_os);
        if let Some(dir) = moved.filter(|v| !v.is_empty()) {
            return Some(dir.into());
        }
        let home = PathBuf::from(crate::env::var_os("HOME")?);
        Some(match self.path.strip_prefix("~/") {
            Some(below) => home.join(below),
            None => PathBuf::from(&self.path),
        })
    }

    fn patterns(&self) -> Vec<Pattern<'_>> {
        let read = self.read.iter().map(|(p, shows)| Pattern::new(p, Account::Read, shows));
        let unread = self
            .unread
            .iter()
            .flat_map(|(why, ps)| ps.iter().map(move |p| Pattern::new(p, Account::Unread, why)));
        let chromium = if self.electron { CHROMIUM } else { &[] };
        let chromium = chromium.iter().map(|p| {
            Pattern::new(
                p,
                Account::Unread,
                "the browser profile of the app: cookies, caches, window state",
            )
        });
        read.chain(unread).chain(chromium).collect()
    }
}

/// How the manifest accounts for a store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Account {
    Read,
    Unread,
}

struct Pattern<'m> {
    text: &'m str,
    /// Path names, then `#table` when it names one.
    names: Vec<&'m str>,
    account: Account,
    note: &'m str,
}

impl<'m> Pattern<'m> {
    fn new(text: &'m str, account: Account, note: &'m str) -> Self {
        let (path, table) = match text.find('#') {
            Some(at) => (&text[..at], Some(&text[at..])),
            None => (text, None),
        };
        Pattern {
            text,
            names: path.split('/').chain(table).collect(),
            account,
            note,
        }
    }
}

/// What one pattern covers on this machine.
#[derive(Debug, Clone, Serialize)]
pub struct Store {
    pub pattern: String,
    pub account: Account,
    /// Where cv shows it, or why it is not read.
    pub note: String,
    pub entries: u64,
    /// Bytes of the files covered.
    pub bytes: u64,
    /// `bytes` counts part of them: a large tree, or a sample of sibling directories.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub at_least: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<DateTime<Utc>>,
}

/// Something in a home the manifest does not name.
#[derive(Debug, Clone, Serialize)]
pub struct NewStore {
    /// Below the home; in the unknown name, ids and numbers are `*`, so one store of many files is
    /// one row.
    pub path: String,
    /// `file`, `dir`, `table` or `other`.
    pub is: &'static str,
    pub entries: u64,
    pub bytes: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub at_least: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HomeCensus {
    pub path: PathBuf,
    pub stores: Vec<Store>,
    pub new: Vec<NewStore>,
    /// Directories and databases that could not be listed, `path: error`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unreadable: Vec<String>,
    /// Directories beside this one named after it (`~/.codex-work` beside `~/.codex`): other homes of
    /// the same harness, or copies. cv reads one only when the home's variable points at it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub beside: Vec<String>,
    /// Sibling directories (one per project, per session) not looked inside, being older than the
    /// ones that were.
    pub not_sampled: u64,
}

impl HomeCensus {
    pub fn count(&self, account: Account) -> usize {
        self.stores.iter().filter(|s| s.account == account).count()
    }
}

/// Entries walked to size one store before its size is given as "at least".
const SIZE_WALK: u64 = 4_000;

/// Every home of `m`'s harness that exists here. Of the directories one wildcard matches, the
/// `sample` most recently changed are looked inside: a store a harness adds turns up in those.
pub fn homes(m: &Manifest, sample: usize) -> Vec<HomeCensus> {
    m.home.iter().filter_map(|home| census(home, sample)).collect()
}

fn census(home: &Home, sample: usize) -> Option<HomeCensus> {
    let root = home.dir()?;
    if !root.is_dir() {
        return None;
    }
    let patterns = home.patterns();
    let mut walk = Walk {
        shared: home.shared,
        sample,
        stores: BTreeMap::new(),
        new: BTreeMap::new(),
        unreadable: Vec::new(),
        not_sampled: 0,
    };
    let all: Vec<&Pattern<'_>> = patterns.iter().collect();
    walk.directory(&root, "", &all, 0);
    let stores = walk
        .stores
        .into_iter()
        .map(|(text, (account, note, sum))| Store {
            pattern: text.to_owned(),
            account,
            note: note.to_owned(),
            entries: sum.entries,
            bytes: sum.bytes,
            at_least: sum.at_least,
            modified: at(sum.mtime_ns),
        })
        .collect();
    let new = walk
        .new
        .into_iter()
        .map(|((path, is), sum)| NewStore {
            path,
            is,
            entries: sum.entries,
            bytes: sum.bytes,
            at_least: sum.at_least,
            modified: at(sum.mtime_ns),
        })
        .collect();
    Some(HomeCensus {
        beside: home.env.as_ref().map(|_| beside(&root)).unwrap_or_default(),
        path: root,
        stores,
        new,
        unreadable: walk.unreadable,
        not_sampled: walk.not_sampled,
    })
}

/// The directories beside `root` whose name is its own, a dash and more.
fn beside(root: &Path) -> Vec<String> {
    let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let own = format!("{name}-");
    let mut found: Vec<String> = crate::io_admission::read_dir_bulk(parent)
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.file_type == BulkFileType::Dir)
        .filter_map(|entry| entry.name.into_string().ok())
        .filter(|entry| entry.starts_with(&own))
        .collect();
    found.sort();
    found
}

fn at(mtime_ns: u64) -> Option<DateTime<Utc>> {
    (mtime_ns > 0).then(|| DateTime::from_timestamp_nanos(mtime_ns as i64))
}

#[derive(Default)]
struct Sum {
    entries: u64,
    bytes: u64,
    at_least: bool,
    mtime_ns: u64,
}

impl Sum {
    fn add(&mut self, (bytes, at_least): (u64, bool), mtime_ns: u64) {
        self.entries += 1;
        self.bytes += bytes;
        self.at_least |= at_least;
        self.mtime_ns = self.mtime_ns.max(mtime_ns);
    }
}

struct Walk<'m> {
    shared: bool,
    sample: usize,
    stores: BTreeMap<&'m str, (Account, &'m str, Sum)>,
    new: BTreeMap<(String, &'static str), Sum>,
    unreadable: Vec<String>,
    not_sampled: u64,
}

impl<'m> Walk<'m> {
    /// Account for each entry of `dir`, whose own name `active` matched up to `depth`.
    fn directory(&mut self, dir: &Path, below: &str, active: &[&'m Pattern<'m>], depth: usize) {
        let entries = match crate::io_admission::read_dir_bulk(dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    self.unreadable.push(format!("{}: {error}", dir.display()));
                }
                return;
            }
        };
        let mut deeper: BTreeMap<&'m str, Vec<(DirEntryAttr, Vec<&'m Pattern<'m>>)>> = BTreeMap::new();
        for entry in entries {
            let Some(name) = entry.name.to_str() else { continue };
            // SQLite's sidecars are the database, and Finder's file is nobody's.
            let base = ["-wal", "-shm", "-journal"].iter().find_map(|s| name.strip_suffix(s));
            if name == ".DS_Store" || base.is_some_and(|b| dir.join(b).exists()) {
                continue;
            }
            let matched = most_literal(active, depth, name);
            let is_dir = entry.file_type == BulkFileType::Dir;
            let goes_on = |p: &&&Pattern<'_>| {
                p.names
                    .get(depth + 1)
                    .is_some_and(|next| next.starts_with('#') != is_dir)
            };
            let below_it: Vec<_> = matched.iter().filter(goes_on).copied().collect();
            let ends = matched.iter().find(|p| p.names.len() == depth + 1);
            if let Some(pattern) = ends {
                // What cv reads it can size itself; what it does not is the news.
                let size = match pattern.account {
                    Account::Unread if below_it.is_empty() => size(dir, &entry),
                    _ => (if is_dir { 0 } else { entry.size }, false),
                };
                let store = self.stores.entry(pattern.text);
                let store = store.or_insert_with(|| (pattern.account, pattern.note, Sum::default()));
                store.2.add(size, entry.mtime_ns);
            }
            if !below_it.is_empty() {
                let key = below_it[0].names[depth];
                deeper.entry(key).or_default().push((entry, below_it));
            } else if ends.is_none() && !(self.shared && depth == 0) {
                let is = match entry.file_type {
                    BulkFileType::Dir => "dir",
                    BulkFileType::File => "file",
                    _ => "other",
                };
                let size = size(dir, &entry);
                let path = format!("{below}{}", without_ids(name));
                self.new.entry((path, is)).or_default().add(size, entry.mtime_ns);
            }
        }
        for (wild, mut found) in deeper {
            if wild.contains('*') && found.len() > self.sample {
                found.sort_by_key(|(entry, _)| std::cmp::Reverse(entry.mtime_ns));
                self.not_sampled += (found.len() - self.sample) as u64;
                found.truncate(self.sample);
            }
            for (entry, patterns) in found {
                let path = dir.join(&entry.name);
                if entry.file_type == BulkFileType::Dir {
                    self.directory(&path, &format!("{below}{wild}/"), &patterns, depth + 1);
                } else {
                    self.tables(&path, &format!("{below}{wild}"), &patterns, depth + 1);
                }
            }
        }
    }

    #[cfg(feature = "sqlite")]
    fn tables(&mut self, db: &Path, below: &str, active: &[&'m Pattern<'m>], depth: usize) {
        let names = match table_names(db) {
            Ok(names) => names,
            Err(error) => return self.unreadable.push(format!("{}: {error:#}", db.display())),
        };
        for name in names {
            let name = format!("#{name}");
            match most_literal(active, depth, &name).first() {
                Some(pattern) => {
                    let store = self.stores.entry(pattern.text);
                    let store = store.or_insert_with(|| (pattern.account, pattern.note, Sum::default()));
                    store.2.entries += 1;
                }
                None => self.new.entry((format!("{below}{name}"), "table")).or_default().entries += 1,
            }
        }
    }

    #[cfg(not(feature = "sqlite"))]
    fn tables(&mut self, _: &Path, _: &str, _: &[&'m Pattern<'m>], _: usize) {}
}

/// The names of a database's tables, from the same private or pinned view every reader of a
/// harness's database gets. A virtual table's shadow tables are the virtual table.
#[cfg(feature = "sqlite")]
fn table_names(db: &Path) -> anyhow::Result<Vec<String>> {
    crate::harness::store::sqlite::open_ro(db)?.read_snapshot(|conn, _| {
        let mut stmt = conn.prepare(
            "SELECT t.name FROM pragma_table_list t WHERE t.schema = 'main' AND t.type IN ('table','virtual') \
             AND t.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY t.name",
        )?;
        let names = stmt.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
        Ok(names)
    })
}

/// Those of `active` whose name at `depth` matches `name` with the most characters spelled out.
fn most_literal<'m>(active: &[&'m Pattern<'m>], depth: usize, name: &str) -> Vec<&'m Pattern<'m>> {
    let literal = |p: &Pattern<'_>| {
        let own = p.names[depth];
        own.len() - own.matches('*').count() + usize::from(!own.contains('*'))
    };
    let mut best = Vec::new();
    let mut most = 0;
    for pattern in active.iter().copied() {
        let own = pattern.names.get(depth);
        if !own.is_some_and(|own| crate::query::glob_match(own, name)) {
            continue;
        }
        let spelled = literal(pattern);
        if best.is_empty() || spelled > most {
            most = spelled;
            best.clear();
        }
        if spelled == most {
            best.push(pattern);
        }
    }
    best
}

/// `entry`'s bytes, whether that is a lower bound, by names and sizes alone.
fn size(dir: &Path, entry: &DirEntryAttr) -> (u64, bool) {
    if entry.file_type != BulkFileType::Dir {
        return (entry.size, false);
    }
    let (mut bytes, mut walked) = (0, 0);
    let mut stack = vec![dir.join(&entry.name)];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = crate::io_admission::read_dir_bulk(&dir) else {
            return (bytes, true);
        };
        for entry in entries {
            walked += 1;
            if walked > SIZE_WALK {
                return (bytes, true);
            }
            match entry.file_type {
                BulkFileType::Dir => stack.push(dir.join(&entry.name)),
                BulkFileType::File => bytes += entry.size,
                _ => {}
            }
        }
    }
    (bytes, false)
}

/// `name` with its ids and numbers as `*`: runs of hex digits and dashes at least eight long that
/// hold a digit, and runs of four decimal digits or more.
fn without_ids(name: &str) -> String {
    static IDS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let ids = IDS.get_or_init(|| regex::Regex::new(r"[0-9A-Fa-f-]{8,}|[0-9]{4,}").expect("static regex"));
    ids.replace_all(name, |found: &regex::Captures<'_>| {
        let text = &found[0];
        if !text.bytes().any(|b| b.is_ascii_digit()) {
            return text.to_owned();
        }
        // The run may have taken the word's own dashes at either end.
        let start = &text[..text.len() - text.trim_start_matches('-').len()];
        let end = &text[text.trim_end_matches('-').len()..];
        format!("{start}*{end}")
    })
    .into_owned()
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    use super::*;

    fn manifest(home: &str) -> Manifest {
        toml::from_str(&format!(
            "harness = \"test\"\n[[home]]\npath = \"~/.h\"\nenv = \"H_HOME\"\n{home}"
        ))
        .unwrap()
    }

    /// Every file, directory and table is read, not read with its reason, or new, and nothing in
    /// the census came from inside a file.
    #[test]
    fn a_home_is_accounted_for_by_name() {
        let world = cv_testkit::World::new("home-census");
        let home = world.base.join(".h");
        let put = |path: &str, body: &str| {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        std::fs::create_dir_all(world.base.join(".h-work")).unwrap();
        put("auth.json", "CANARY-SECRET");
        put("sessions/a/one.jsonl", "{}");
        put("sessions/a/one.jsonl.sketch", "CANARY-SECRET");
        put("sessions/0b0c8a5e-1111-4222-8333-944455556666/two.jsonl", "{}");
        for n in 0..3 {
            put(
                &format!("inbox/0b0c8a5e-1111-4222-8333-94445555666{n}.json"),
                "CANARY-SECRET",
            );
        }
        let db = home.join("goals_1.sqlite");
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch(
                "CREATE TABLE goals (x); CREATE TABLE plans (x); INSERT INTO plans VALUES ('CANARY-SECRET');",
            )
            .unwrap();
        put("goals_2.sqlite", "not a database, and nothing opens it to find out");
        let before = std::fs::read(&db).unwrap();

        let m = manifest(
            "[home.read]\n\"sessions/*/*.jsonl\" = \"sessions\"\n\"goals_1.sqlite#goals\" = \"goals\"\n\
             [home.unread]\n\"credentials\" = [\"auth.json\"]\n",
        );
        let env = crate::env::Env::from_vars([("HOME", world.base.to_str().unwrap())]);
        let _env = env.enter();
        let census = homes(&m, 20);
        let [census] = census.as_slice() else {
            panic!("one home")
        };
        let stores: Vec<_> = census
            .stores
            .iter()
            .map(|s| (s.pattern.as_str(), s.note.as_str(), s.entries))
            .collect();
        assert_eq!(
            stores,
            [
                ("auth.json", "credentials", 1),
                ("goals_1.sqlite#goals", "goals", 1),
                ("sessions/*/*.jsonl", "sessions", 2)
            ]
        );
        let new: Vec<_> = census.new.iter().map(|s| (s.path.as_str(), s.is, s.entries)).collect();
        assert_eq!(
            new,
            [
                ("goals_1.sqlite#plans", "table", 1),
                ("goals_2.sqlite", "file", 1),
                ("inbox", "dir", 1),
                ("sessions/*/one.jsonl.sketch", "file", 1)
            ]
        );
        assert_eq!(census.beside, [".h-work"]);
        assert!(!serde_json::to_string(&census).unwrap().contains("CANARY"));
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert!(!home.join("goals_1.sqlite-shm").exists());
    }

    #[test]
    fn the_most_literal_name_decides_and_ids_are_not_shown() {
        let m = manifest("[home.unread]\n\"known\" = [\"tmp/*/chats\", \"tmp/bin\"]\n");
        let patterns = m.home[0].patterns();
        let all: Vec<_> = patterns.iter().collect();
        let of = |name| most_literal(&all, 1, name).iter().map(|p| p.text).collect::<Vec<_>>();
        assert_eq!(of("bin"), ["tmp/bin"]);
        assert_eq!(of("4f1c"), ["tmp/*/chats"]);
        for (name, shown) in [
            ("0b0c8a5e-1111-4222-8333-944455556666.lock", "*.lock"),
            ("rollout-2026-10-01-x.jsonl", "rollout-*-x.jsonl"),
            ("goals_1.sqlite", "goals_1.sqlite"),
            ("feedback-surveys", "feedback-surveys"),
        ] {
            assert_eq!(without_ids(name), shown);
        }
    }

    /// A store reached through a project's directory is looked for in the newest ones, and the
    /// census says how many it did not look inside.
    #[test]
    fn sibling_directories_are_sampled_newest_first() {
        let world = cv_testkit::World::new("home-sample");
        for n in 0..4u64 {
            let dir = world.base.join(format!(".h/projects/p{n}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("new{n}")), "").unwrap();
            let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + n);
            std::fs::File::open(&dir).unwrap().set_modified(when).unwrap();
        }
        let env = crate::env::Env::from_vars([("HOME", world.base.to_str().unwrap())]);
        let _env = env.enter();
        let census = homes(&manifest("[home.read]\n\"projects/*/a.jsonl\" = \"sessions\"\n"), 2);
        let new: Vec<_> = census[0].new.iter().map(|s| s.path.as_str()).collect();
        assert_eq!(new, ["projects/*/new2", "projects/*/new3"]);
        assert_eq!(census[0].not_sampled, 2);
    }
}

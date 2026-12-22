//! `cv formats` — the format census (docs/INTERFACE-V2.md §7): parse the most recent sessions per
//! harness in format-complete mode and report what record vocabulary showed up, marking anything
//! the manifest does not name as `NEW` — that is drift arriving on disk. Then the same for each
//! harness's home: every store there is read, not read for a stated reason, or `NEW`.
//!
//! The other direction — does each adapter's source still do what `formats/<h>.toml` promises —
//! needs a checkout, so it is a test, not a command: `cargo test -p clustervision-core --test
//! formats_manifest`.

use anyhow::Result;
use cv_core::formats::{self, Account, HomeCensus, Status};
use cv_core::ir::{human_bytes, Harness};
use cv_core::sanitize::sanitize_line;
use std::collections::BTreeMap;

use crate::util::parse_harness;

pub(crate) fn cmd_formats(harness: Option<String>, recent: usize, json: bool) -> Result<()> {
    census(parse_harness(&harness)?, recent, json)
}

fn census(harness: Option<Harness>, recent: usize, json_out: bool) -> Result<()> {
    let c = formats::census(harness, recent);
    if json_out {
        println!("{}", serde_json::to_string_pretty(&c)?);
        return Ok(());
    }
    if c.harnesses.is_empty() {
        println!(
            "no sessions and no harness home found (try `cv index`{})",
            harness
                .map(|h| format!(" — or another --harness than {}", h.as_str()))
                .unwrap_or_default()
        );
        return Ok(());
    }
    for (name, h) in &c.harnesses {
        println!("\n{name}");
        if recent > 0 {
            print_records(name, h, recent);
        }
        h.homes.iter().for_each(print_home);
    }
    let new = c.new_types();
    if recent == 0 {
        println!("\nno sessions sampled (--recent 0)");
    } else if new.is_empty() {
        println!("\nno unknown vocabulary in {} harness(es)", c.harnesses.len());
    } else {
        println!("\n{} type(s) no manifest names:", new.len());
        for (h, t, n) in new {
            println!("  {h:<15} {t:<44} {n}");
        }
    }
    let new: Vec<_> = c.new_stores().collect();
    if !new.is_empty() {
        println!("\n{} store(s) no manifest names:", new.len());
        for (h, home, s) in new {
            println!(
                "  {h:<15} {}",
                sanitize_line(&crate::util::home_rel(&home.join(&s.path)))
            );
        }
    }
    Ok(())
}

/// What the sampled sessions hold.
fn print_records(name: &str, h: &formats::HarnessCensus, recent: usize) {
    let m = Harness::ALL
        .iter()
        .find(|x| x.as_str() == name)
        .and_then(|h| formats::manifest(*h).ok());
    let cover = m
        .as_ref()
        .map(|m| {
            format!(
                "manifest {} generic / {} carried / {} ignored (handled: the adapter's match arms)",
                m.count(Status::Generic),
                m.count(Status::Carried),
                m.count(Status::Ignored)
            )
        })
        .unwrap_or_else(|| "no manifest".into());
    println!(
        "  {} session(s) of the {recent} most recent, {} parse error(s)",
        h.sessions, h.parse_errors
    );
    println!("  {cover}");
    if let Some(error) = &h.first_error {
        println!("  first parse error: {error}");
    }
    if !h.kinds.is_empty() {
        println!("  kinds:  {}", tally(&h.kinds));
    }
    if !h.block_types.is_empty() {
        println!("  blocks: {}", tally(&h.block_types));
    }
    if h.records.is_empty() {
        println!("  uninterpreted records: none");
    } else {
        println!("  uninterpreted records:");
        for (ty, s) in &h.records {
            let mark = match (s.new, s.status) {
                (true, _) => "NEW ".to_string(),
                (false, Some(st)) => format!("{:<4}", st.as_str().chars().take(3).collect::<String>()),
                (false, None) => "    ".to_string(),
            };
            println!("    {mark} {:<44} {:>6}  {}", ty, s.count, s.first_seen.display());
        }
    }
    if !h.unseen_manifest_types.is_empty() {
        println!(
            "  carried types not seen in this sample: {}",
            h.unseen_manifest_types.join(" ")
        );
    }
}

/// One home: what is new first, then what is not read and why, then what is read and where it shows.
fn print_home(home: &HomeCensus) {
    println!(
        "  home {}: {} read · {} not read · {} NEW",
        crate::util::home_rel(&home.path),
        home.count(Account::Read),
        home.count(Account::Unread),
        home.new.len()
    );
    for s in &home.new {
        println!(
            "    NEW  {:<5} {:<52} {}",
            s.is,
            sanitize_line(&s.path),
            weight(s.entries, s.bytes, s.at_least, s.modified)
        );
    }
    let mut unread: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for s in home.stores.iter().filter(|s| s.account == Account::Unread) {
        let size = if s.bytes > 0 {
            format!(" ({}{})", if s.at_least { "≥ " } else { "" }, human_bytes(s.bytes))
        } else {
            String::new()
        };
        unread.entry(&s.note).or_default().push(format!("{}{size}", s.pattern));
    }
    for (why, stores) in unread {
        println!("    not read — {why}\n         {}", stores.join("  "));
    }
    for s in home.stores.iter().filter(|s| s.account == Account::Read) {
        println!("    read {:<58} {}", s.pattern, s.note);
    }
    for why in &home.unreadable {
        println!("    could not list {}", sanitize_line(why));
    }
    if !home.beside.is_empty() {
        println!(
            "    beside it, and not read unless the harness's own variable points there: {}",
            sanitize_line(&home.beside.join("  "))
        );
    }
    if home.not_sampled > 0 {
        println!(
            "    ({} older project or session directories were not looked inside; --recent N looks inside N of each)",
            home.not_sampled
        );
    }
}

fn weight(entries: u64, bytes: u64, at_least: bool, modified: Option<chrono::DateTime<chrono::Utc>>) -> String {
    let more = if at_least { "≥ " } else { "" };
    let when = modified.map(|t| format!(", changed {}", crate::util::fmt_local(t, "%Y-%m-%d %H:%M")));
    format!("{entries} × {more}{}{}", human_bytes(bytes), when.unwrap_or_default())
}

fn tally(m: &std::collections::BTreeMap<String, u64>) -> String {
    m.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
}

//! What sessions are doing now, by their harnesses' live stores ([`cv_core::affordance::live`]):
//! `cv ls --now`, `cv show --kind now`, and the same rows where a session is already on screen
//! (the end of `cv show`, `cv lanes`, `cv doctor`).

use anyhow::Result;
use cv_core::affordance::{live, Affordance, Kind};
use cv_core::ir::{truncate, SessionRef};
use cv_core::sanitize::sanitize_line;
use cv_core::Adapter;

/// The entries of a goal or queue shown under a row; `--kind now` lists them all.
const ITEMS: usize = 3;

/// `[running] in a turn · since 14:02 · rollout, written 4s ago`: a live row's state, then where it
/// was read and how old that is.
pub(crate) fn origin(a: &Affordance) -> String {
    let now = chrono::Utc::now();
    let written = a
        .as_of
        .map(|t| format!(", written {} ago", cv_core::task::age_short(t, now)))
        .unwrap_or_default();
    format!("{}{written}", sanitize_line(a.tool.as_deref().unwrap_or("store")))
}

/// Print `rows` under a session, each entry cut to one line.
pub(crate) fn print_rows(rows: &[Affordance], indent: &str) {
    for line in lines(rows, indent) {
        println!("{line}");
    }
}

pub(crate) fn lines(rows: &[Affordance], indent: &str) -> Vec<String> {
    let mut out = Vec::new();
    for a in rows {
        let status = a.status.as_deref().map(|s| format!(" [{}]", sanitize_line(s)));
        let since = a
            .timestamp
            .map(|t| format!("since {}", crate::util::fmt_local(t, "%m-%d %H:%M")));
        let said = (!a.summary.is_empty()).then(|| sanitize_line(&a.summary).into_owned());
        let parts: Vec<String> = [said, since, Some(origin(a))].into_iter().flatten().collect();
        out.push(format!(
            "{indent}{}{}  {}",
            a.kind.as_str(),
            status.unwrap_or_default(),
            parts.join(" · ")
        ));
        for item in a.items.iter().take(ITEMS) {
            let own = item.status.as_deref().filter(|s| a.status.as_deref() != Some(s));
            let own = own.map(|s| format!("[{}] ", sanitize_line(s))).unwrap_or_default();
            out.push(format!(
                "{indent}    {own}{}",
                truncate(&sanitize_line(&item.content), 160)
            ));
        }
        if a.items.len() > ITEMS {
            out.push(format!("{indent}    … {} more (--kind now)", a.items.len() - ITEMS));
        }
    }
    out
}

/// The open rows of a session on this machine; a live store that cannot be read is a warning, since
/// what the caller came for is something else.
pub(crate) fn open_rows(adapter: &dyn Adapter, r: &SessionRef) -> Vec<Affordance> {
    match live::now(adapter, r) {
        Ok(mut rows) => {
            rows.retain(live::is_open);
            rows
        }
        Err(error) => {
            eprintln!("⚠ what {} is doing now: {error:#}", crate::util::short_id(&r.id));
            Vec::new()
        }
    }
}

/// `cv ls --now` over the sessions the other filters selected.
pub(crate) fn list(refs: Vec<SessionRef>, limit: usize, json: bool) -> Result<()> {
    let (live, problems) = live::sessions(refs, chrono::Utc::now());
    for problem in &problems {
        eprintln!("⚠ {}", sanitize_line(problem));
    }
    let total = live.len();
    if json {
        let mut probe = cv_core::source::Probe::default();
        let rows = live
            .iter()
            .take(limit)
            .map(|l| {
                let (size, store) = cv_core::rows::ref_sizes(&mut probe, &l.session);
                let mut row = match store {
                    Some(_) => cv_core::rows::session_row_with_store(&l.session, size, store),
                    None => crate::util::session_row(&l.session, size),
                };
                row["now"] = serde_json::to_value(&l.now)?;
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    println!("{total} session(s) under way\n");
    for l in live.iter().take(limit) {
        let r = &l.session;
        println!(
            "{:8}  {}  {}  {}",
            r.harness.as_str(),
            crate::util::short_id(&r.id),
            sanitize_line(&crate::util::dim_cwd(r.cwd.as_deref())),
            truncate(&sanitize_line(r.title.as_deref().unwrap_or("")), 60)
        );
        if l.now.iter().all(|row| row.kind != Kind::Activity) {
            let age = r.updated_at.map(|t| cv_core::task::age_short(t, chrono::Utc::now()));
            println!(
                "    transcript changed {} ago; no live store of {} that cv reads names this session",
                age.unwrap_or_else(|| "?".into()),
                r.harness
            );
        }
        print_rows(&l.now, "    ");
    }
    if total > limit {
        println!("\n… {} more (use --limit)", total - limit);
    }
    Ok(())
}

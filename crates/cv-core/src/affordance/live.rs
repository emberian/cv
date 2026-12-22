//! What agents are doing **now**, by their harnesses' live stores
//! ([`Adapter::live_affordances`](crate::harness::Adapter::live_affordances)): the turn a session
//! is in, its goal, the messages waiting for it.
//!
//! These stores change without the transcript, so their rows are read when someone looks and never
//! counted, indexed, exported or archived. A row carries its store, the state in the harness's own
//! word, and when the store last wrote it; a store that stopped being written keeps its last word
//! forever, so a reader is shown that time rather than told the word is true now.

use super::{Affordance, Kind};
use crate::harness::Adapter;
use crate::ir::SessionRef;
use anyhow::Result;
use chrono::{DateTime, TimeDelta, Utc};

/// A session that has not changed for this long, and that no live store names, is not asked.
const RECENT: TimeDelta = TimeDelta::hours(24);

/// The rows `--kind now` shows of `r`, without reading its conversation.
pub fn now(adapter: &dyn Adapter, r: &SessionRef) -> Result<Vec<Affordance>> {
    let mut rows = adapter.live_affordances(r)?;
    rows.retain(|row| Kind::NOW.contains(&row.kind));
    Ok(rows)
}

/// Whether a live row says something is under way or owed. A state cv has not met counts as open:
/// better shown than hidden.
pub fn is_open(row: &Affordance) -> bool {
    let status = row.status.as_deref();
    match row.kind {
        Kind::Activity => !matches!(
            status,
            Some("idle" | "complete" | "aborted" | "done" | "failed" | "stopped" | "killed" | "ended")
        ),
        Kind::Goal | Kind::Schedule => status == Some("active"),
        Kind::Queued => true,
        _ => false,
    }
}

/// One session under way, with everything its harness's live stores say of it. `now` is empty when
/// cv reads no live store of that harness: its transcript changed in the last few minutes, and that
/// is all there is to say.
#[derive(Debug)]
pub struct Live {
    pub session: SessionRef,
    pub now: Vec<Affordance>,
}

/// Those of `refs` that are under way at `at`, most recently changed first, and what could not be
/// read. Asks the live stores of sessions changed in the last day or named by the store itself.
pub fn sessions(refs: Vec<SessionRef>, at: DateTime<Utc>) -> (Vec<Live>, Vec<String>) {
    let mut problems = Vec::new();
    let mut named = std::collections::HashSet::new();
    let harnesses: std::collections::HashSet<_> = refs.iter().map(|r| r.harness).collect();
    let adapters: std::collections::HashMap<_, _> = harnesses
        .into_iter()
        .filter_map(|h| Some((h, crate::harness::for_harness(h)?)))
        .collect();
    for (harness, adapter) in &adapters {
        match adapter.live_sessions() {
            Ok(ids) => named.extend(ids.into_iter().map(|id| (*harness, id))),
            Err(error) => problems.push(format!("{harness}: {error:#}")),
        }
    }
    let changed = |r: &SessionRef, within: TimeDelta| r.updated_at.is_some_and(|t| at - t < within);
    let mut live = Vec::new();
    for r in refs {
        if !changed(&r, RECENT) && !named.contains(&(r.harness, r.id.clone())) {
            continue;
        }
        let Some(adapter) = adapters.get(&r.harness) else {
            continue;
        };
        match now(adapter.as_ref(), &r) {
            Ok(rows) => {
                let says_nothing = !rows.iter().any(|row| row.kind == Kind::Activity);
                let moving = changed(&r, TimeDelta::seconds(crate::lanes::STALE_AFTER_SECS));
                if rows.iter().any(is_open) || (says_nothing && moving) {
                    live.push(Live { session: r, now: rows });
                }
            }
            Err(error) => problems.push(format!("{}:{}: {error:#}", r.harness, r.id)),
        }
    }
    live.sort_by_key(|l| std::cmp::Reverse(l.session.updated_at));
    (live, problems)
}

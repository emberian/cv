//! The bus routes on `cv serve`: reads shaped for the inline `/bus` page (`serve_bus_page.html`)
//! and writes (`say`, `ask`, `reply`) that speak through this machine's `cv bus place` socket as
//! `web:<who>`, recording the same hub operations the CLI does. The HTTP security fence (Host
//! check, CORS allow-list, bearer token, non-loopback refusal) lives in `cv serve`.
//!
//! Routes:
//! - `GET /api/bus?channel=&all=&limit=&since=`       live overview + recent hub messages
//! - `GET /api/bus/messages?channel=&limit=&since=`   recent messages from local `bus.db`
//! - `POST /api/bus/say`                              `{channel, to?, body, who?}` (`to` defaults to `"all"`)
//! - `POST /api/bus/ask`                              `{channel, to, body, who?}`
//! - `POST /api/bus/reply`                            `{channel, ask, body, who?}`

use std::collections::BTreeMap;

use cv_core::api::Query;
use serde_json::{json, Value};

/// The bus cockpit page: one inline HTML file, no external JS/CSS, no build step.
pub(crate) const PAGE: &str = include_str!("serve_bus_page.html");

pub(crate) fn route(
    post: bool,
    parts: &[&str],
    q: &Query,
    body: &Value,
    default_who: Option<&str>,
) -> Option<(u16, Value)> {
    match (post, parts) {
        (false, ["api", "bus"]) => Some(api_bus(q)),
        (false, ["api", "bus", "messages"]) => Some(api_bus_messages(q)),
        (true, ["api", "bus", verb @ ("say" | "ask" | "reply")]) => {
            if cv_core::env::frozen() {
                return Some((403, json!({"error": "--frozen (CV_FROZEN=1) allows only read routes"})));
            }
            let who = body
                .get("who")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| q.get("who").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
                .or_else(|| default_who.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .unwrap_or_else(|| "ember".to_string());
            Some(api_act(verb, &who, body))
        }
        _ => None,
    }
}

fn web_actor_name(raw_who: &str) -> Option<String> {
    let clean: String = raw_who
        .trim()
        .trim_start_matches("web:")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(*c, '-' | '_' | '.' | '@'))
        .take(48)
        .collect();
    if clean.is_empty() {
        None
    } else {
        Some(format!("web:{clean}"))
    }
}

#[cfg(unix)]
fn read_local_messages(
    channel: Option<&str>,
    since: Option<i64>,
    limit: usize,
) -> (bool, Vec<cv_core::bus::BusMessageRow>, Option<String>) {
    let Ok(dir) = cv_core::bus::bus_dir() else {
        return (false, Vec::new(), None);
    };
    let db_path = dir.join("bus.db");
    if !db_path.is_file() {
        return (false, Vec::new(), None);
    }
    match cv_core::bus::Bus::recent_messages(&db_path, channel, since, limit) {
        Ok(rows) => (true, rows, None),
        Err(e) => (true, Vec::new(), Some(e.to_string())),
    }
}

#[cfg(not(unix))]
fn read_local_messages(
    _channel: Option<&str>,
    _since: Option<i64>,
    _limit: usize,
) -> (bool, Vec<cv_core::bus::BusMessageRow>, Option<String>) {
    (false, Vec::new(), Some("cv bus is unix-only in this build".into()))
}

fn api_bus_messages(q: &Query) -> (u16, Value) {
    let channel = q.get("channel").filter(|s| !s.trim().is_empty());
    let since = q.get("since").and_then(|s| s.parse::<i64>().ok());
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(150)
        .clamp(1, 500);
    let (local_hub, messages, warning) = read_local_messages(channel.as_deref(), since, limit);
    (
        200,
        json!({
            "local_hub": local_hub,
            "messages": messages,
            "warning": warning,
        }),
    )
}

#[cfg(unix)]
fn api_bus(q: &Query) -> (u16, Value) {
    use cv_core::bus::client::{Answer, Client};
    use cv_core::bus::{AgentState, Op, Outcome, Overview, Reply};

    let channel = q.get("channel").filter(|s| !s.trim().is_empty());
    let include_all = q.flag("all");
    let since = q.get("since").and_then(|s| s.parse::<i64>().ok());
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(150)
        .clamp(1, 500);

    // Always inspect all channels for the channel-pill bar so switching channels never hides siblings.
    let (place_up, place_name, db_id, kept_count, overview, place_err) = match Client::connect() {
        Ok(mut client) => {
            let place_name = client.place().to_string();
            let db_id = client.db().map(str::to_string);
            let (_, kept_count) = client.kept();
            match client.call(Op::Overview {
                channel: None,
                ended: include_all,
            }) {
                Ok(Answer::Hub(Outcome::Ok(Reply::Overview(ov)))) => {
                    (true, Some(place_name), db_id, kept_count, ov, None)
                }
                Ok(Answer::Hub(Outcome::Refused(r))) => (
                    true,
                    Some(place_name),
                    db_id,
                    kept_count,
                    Overview::default(),
                    Some(r.to_string()),
                ),
                Ok(other) => (
                    true,
                    Some(place_name),
                    db_id,
                    kept_count,
                    Overview::default(),
                    Some(format!("unexpected bus reply: {other:?}")),
                ),
                Err(e) => (
                    false,
                    Some(place_name),
                    db_id,
                    kept_count,
                    Overview::default(),
                    Some(format!("{e:#}")),
                ),
            }
        }
        Err(e) => (false, None, None, 0, Overview::default(), Some(format!("{e:#}"))),
    };

    let (local_hub, all_messages, msg_warn) = read_local_messages(None, since, limit);

    // Build per-channel active/total summary across all discovered channels.
    let mut channels: BTreeMap<String, (usize, usize, usize, usize)> = BTreeMap::new();
    for a in &overview.agents {
        let entry = channels.entry(a.channel.clone()).or_default();
        if !a.superseded {
            entry.1 += 1;
            if matches!(
                a.state,
                AgentState::Live | AgentState::Unseen | AgentState::Stopped | AgentState::Unknown
            ) {
                entry.0 += 1;
            }
        }
    }
    for l in &overview.leases {
        channels.entry(l.holder.channel.clone()).or_default().2 += 1;
    }
    for ask in &overview.open_asks {
        channels.entry(ask.channel.clone()).or_default().3 += 1;
    }
    for m in &all_messages {
        channels.entry(m.channel.clone()).or_default();
    }

    let channel_list: Vec<Value> = channels
        .into_iter()
        .map(|(name, (active, total, leases, asks))| {
            json!({
                "channel": name,
                "active": active,
                "total": total,
                "leases": leases,
                "open_asks": asks,
            })
        })
        .collect();

    // Apply optional channel filter to returned arrays while preserving full `channels` summary.
    let (agents, leases, open_asks, messages) = if let Some(ref ch) = channel {
        let agents: Vec<_> = overview.agents.into_iter().filter(|a| &a.channel == ch).collect();
        let leases: Vec<_> = overview
            .leases
            .into_iter()
            .filter(|l| &l.holder.channel == ch || l.waiting.iter().any(|w| &w.channel == ch))
            .collect();
        let asks: Vec<_> = overview.open_asks.into_iter().filter(|a| &a.channel == ch).collect();
        let msgs: Vec<_> = all_messages.into_iter().filter(|m| &m.channel == ch).collect();
        (agents, leases, asks, msgs)
    } else {
        (overview.agents, overview.leases, overview.open_asks, all_messages)
    };

    let active_count = agents
        .iter()
        .filter(|a| {
            !a.superseded
                && matches!(
                    a.state,
                    AgentState::Live | AgentState::Unseen | AgentState::Stopped | AgentState::Unknown
                )
        })
        .count();
    let stopped_count = agents
        .iter()
        .filter(|a| !a.superseded && a.state == AgentState::Stopped)
        .count();

    let now_ms = if overview.now > 0 {
        overview.now
    } else {
        chrono::Utc::now().timestamp_millis()
    };

    (
        200,
        json!({
            "place_up": place_up,
            "place": place_name,
            "db": db_id,
            "local_hub": local_hub,
            "kept_count": kept_count,
            "now": now_ms,
            "channels": channel_list,
            "counts": {
                "active_agents": active_count,
                "stopped_agents": stopped_count,
                "total_agents": agents.len(),
                "leases": leases.len(),
                "open_asks": open_asks.len(),
                "messages": messages.len(),
                "hidden": overview.hidden,
                "left_out": overview.left_out,
            },
            "places": overview.places,
            "agents": agents,
            "leases": leases,
            "open_asks": open_asks,
            "messages": messages,
            "error": place_err,
            "message_warning": msg_warn,
        }),
    )
}

#[cfg(not(unix))]
fn api_bus(_q: &Query) -> (u16, Value) {
    (
        200,
        json!({
            "place_up": false,
            "local_hub": false,
            "now": chrono::Utc::now().timestamp_millis(),
            "channels": [],
            "counts": {"active_agents": 0, "stopped_agents": 0, "total_agents": 0, "leases": 0, "open_asks": 0, "messages": 0, "hidden": 0, "left_out": 0},
            "places": [],
            "agents": [],
            "leases": [],
            "open_asks": [],
            "messages": [],
            "error": "cv bus is unix-only in this build",
        }),
    )
}

#[cfg(unix)]
fn api_act(verb: &str, raw_who: &str, body: &Value) -> (u16, Value) {
    use cv_core::bus::client::{Answer, Client};
    use cv_core::bus::{Conversation, Op, Outcome, Reply};

    let Some(actor_name) = web_actor_name(raw_who) else {
        return (400, json!({"error": "who must contain at least one letter or digit"}));
    };
    let channel = body
        .get("channel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(channel) = channel else {
        return (400, json!({"error": "missing `channel`"}));
    };
    let text = body
        .get("body")
        .or_else(|| body.get("text"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(text) = text else {
        return (400, json!({"error": "message `body` must not be empty"}));
    };

    let mut client = match Client::connect() {
        Ok(c) => c,
        Err(e) => return (503, json!({"error": format!("{e:#}")})),
    };

    let join_op = Op::Join {
        channel: channel.to_string(),
        name: actor_name.clone(),
        session: None,
        process: cv_core::bus::place::process_of(std::process::id() as i64),
        goal: Some("cv serve /bus web console".to_string()),
        conversation: Conversation::Main,
    };
    let actor = match client.call(join_op) {
        Ok(Answer::Hub(Outcome::Ok(Reply::Joined { actor, .. }))) => actor,
        Ok(Answer::Hub(Outcome::Refused(r))) => {
            return (409, json!({"error": format!("join refused: {r}")}));
        }
        Ok(Answer::Spooled) => {
            return (
                503,
                json!({"error": "hub is unreachable; cannot join web sender while offline"}),
            );
        }
        Ok(other) => return (500, json!({"error": format!("unexpected join reply: {other:?}")})),
        Err(e) => return (503, json!({"error": format!("{e:#}")})),
    };

    let op = match verb {
        "say" => {
            let to = body
                .get("to")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all")
                .map(str::to_string);
            Op::Say {
                actor,
                to,
                body: text.to_string(),
            }
        }
        "ask" => {
            let to = body
                .get("to")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != "all");
            let Some(to) = to else {
                return (
                    400,
                    json!({"error": "`ask` requires a specific recipient `to` (not `all`)"}),
                );
            };
            Op::Ask {
                actor,
                to: to.to_string(),
                body: text.to_string(),
            }
        }
        "reply" => {
            let ask = body
                .get("ask")
                .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim_start_matches('#').parse().ok()));
            let Some(ask) = ask else {
                return (
                    400,
                    json!({"error": "`reply` requires integer `ask` question sequence number"}),
                );
            };
            Op::Reply {
                actor,
                ask,
                body: text.to_string(),
            }
        }
        _ => return (404, json!({"error": "no such bus verb"})),
    };

    match client.call(op) {
        Ok(Answer::Hub(Outcome::Ok(Reply::Sent { seq, recipient, .. }))) => (
            200,
            json!({
                "ok": true,
                "who": actor_name,
                "seq": seq,
                "recipient_state": recipient,
            }),
        ),
        Ok(Answer::Spooled) => (202, json!({"ok": true, "spooled": true, "who": actor_name})),
        Ok(Answer::Hub(Outcome::Refused(r))) => (409, json!({"error": r.to_string()})),
        Ok(other) => (500, json!({"error": format!("unexpected reply: {other:?}")})),
        Err(e) => (503, json!({"error": format!("{e:#}")})),
    }
}

#[cfg(not(unix))]
fn api_act(_verb: &str, _raw_who: &str, _body: &Value) -> (u16, Value) {
    (501, json!({"error": "cv bus is unix-only in this build"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_actor_name_normalizes_and_strips_prefix() {
        assert_eq!(web_actor_name("ember").as_deref(), Some("web:ember"));
        assert_eq!(web_actor_name("web:ember").as_deref(), Some("web:ember"));
        assert!(web_actor_name("  ").is_none());
    }

    #[test]
    fn recent_messages_reads_local_bus_db_without_mutating() {
        let world = crate::test_world("serve-bus");
        let db_path = world.base.join("bus.db");
        let mut bus = cv_core::bus::Bus::open(&db_path).unwrap();
        let join = cv_core::bus::Request {
            v: cv_core::bus::PROTOCOL,
            id: 1,
            place: "mac".into(),
            home: "mac-home".into(),
            op_id: "op-1".into(),
            spooled: false,
            said_at: Some(1_000),
            op: cv_core::bus::Op::Join {
                channel: "dww".into(),
                name: "alpha".into(),
                session: Some("antigravity:test-1".into()),
                process: None,
                goal: Some("test goal".into()),
                conversation: cv_core::bus::Conversation::Main,
            },
        };
        let cv_core::bus::Outcome::Ok(cv_core::bus::Reply::Joined { actor, .. }) =
            bus.apply(&join, 1_000).unwrap().outcome
        else {
            panic!("expected joined");
        };
        let say = cv_core::bus::Request {
            v: cv_core::bus::PROTOCOL,
            id: 2,
            place: "mac".into(),
            home: "mac-home".into(),
            op_id: "op-2".into(),
            spooled: false,
            said_at: Some(2_000),
            op: cv_core::bus::Op::Say {
                actor,
                to: None,
                body: "hello from alpha".into(),
            },
        };
        bus.apply(&say, 2_000).unwrap();

        let rows = cv_core::bus::Bus::recent_messages(&db_path, Some("dww"), None, 50).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].channel, "dww");
        assert_eq!(rows[0].message.from, "alpha");
        assert_eq!(rows[0].message.body, "hello from alpha");
        assert_eq!(
            cv_core::bus::Bus::recent_messages(&db_path, Some("svm"), None, 50)
                .unwrap()
                .len(),
            0
        );
    }
}

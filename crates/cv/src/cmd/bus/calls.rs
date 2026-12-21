//! Which sub-agent a command came from. Claude Code gives a sub-agent's shell nothing that names it,
//! but its `PreToolUse` hook is told the agent and the command. So the hook (`cv hook bus`) notes
//! both, and a verb finds its own note by the command line of the shell it runs under.
//!
//! Notes live in `bus/calls/<claude pid>-<start>/<tool use id>.json`. A shell takes one note and
//! keeps it, so the same command from two agents in turn is told apart; both at once is not, and
//! then the verb does not guess.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A note that no shell took: its command was refused, or never reached `cv bus`.
const NOTE_KEEP_MS: i64 = 10 * 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Call {
    /// `None` is the main conversation.
    pub agent: Option<String>,
    /// The session's transcript.
    pub transcript: PathBuf,
    command: String,
    at: i64,
    /// The shell that runs it, once known: pid and start.
    shell: Option<(i64, i64)>,
}

/// The shell between a harness and a verb.
#[derive(Debug, Clone)]
pub(super) struct Shell {
    pub pid: i64,
    /// As the system counts it, exact.
    pub started: i64,
    /// Wall clock, ms.
    pub started_at: i64,
    pub command_line: String,
}

/// Only what survives being quoted into another command line.
fn bare(command: &str) -> String {
    command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\') && !c.is_whitespace())
        .collect()
}

fn dir(bus: &Path, pid: i64, started: i64) -> PathBuf {
    bus.join("calls").join(format!("{pid}-{started}"))
}

/// The hook's part: a file write, or nothing.
pub(super) fn note(bus: &Path, harness: (i64, i64), payload: &Value, now: i64) -> Result<()> {
    let text = |v: &Value, key: &str| v.get(key).and_then(Value::as_str).map(str::to_owned);
    let command = payload.get("tool_input").and_then(|input| text(input, "command"));
    let (Some(command), Some(id), Some(transcript)) =
        (command, text(payload, "tool_use_id"), text(payload, "transcript_path"))
    else {
        return Ok(());
    };
    let plain = |id: &str| !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !plain(&id) || !bare(&command).contains("cvbus") {
        return Ok(());
    }
    let call = Call {
        agent: text(payload, "agent_id"),
        transcript: transcript.into(),
        command: bare(&command),
        at: now,
        shell: None,
    };
    let dir = dir(bus, harness.0, harness.1);
    std::fs::create_dir_all(&dir)?;
    write(&dir.join(format!("{id}.json")), &call)
}

fn write(path: &Path, call: &Call) -> Result<()> {
    let bytes = serde_json::to_vec(call)?;
    cv_core::publish::publish_reader(path, "bus", &bytes[..], cv_core::publish::Claim::Replace)
}

/// The verb's part: the note for this shell. `None` when there is none, or it could be another's.
pub(super) fn take(
    bus: &Path,
    harness: (i64, i64),
    shell: &Shell,
    now: i64,
    runs: &dyn Fn(i64, i64) -> bool,
) -> Result<Option<Call>> {
    let dir = dir(bus, harness.0, harness.1);
    if !dir.exists() {
        return Ok(None);
    }
    let lock = File::create(dir.join("lock"))?;
    lock.lock()?;
    let line = bare(&shell.command_line);
    let mine = (shell.pid, shell.started);
    let mut open: Vec<(PathBuf, Call)> = Vec::new();
    for entry in std::fs::read_dir(&dir)?.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Some(call) = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Call>(&bytes).ok())
        else {
            continue;
        };
        match call.shell {
            Some(taken) if taken == mine => return Ok(Some(call)),
            Some((pid, started)) => {
                if !runs(pid, started) {
                    let _ = std::fs::remove_file(&path);
                }
            }
            None if now - call.at > NOTE_KEEP_MS => {
                let _ = std::fs::remove_file(&path);
            }
            // The hook had ended before the shell began.
            None if call.at <= shell.started_at && line.contains(&call.command) => open.push((path, call)),
            None => {}
        }
    }
    // `cv bus wait` is also part of `cv bus wait --for 5m`: the longest is the one this shell runs.
    let longest = open.iter().map(|(_, call)| call.command.len()).max();
    open.retain(|(_, call)| Some(call.command.len()) == longest);
    let Some((path, call)) = open.first().cloned() else {
        return Ok(None);
    };
    if open.iter().any(|(_, other)| other.agent != call.agent) {
        return Ok(None);
    }
    let call = Call {
        shell: Some(mine),
        ..call
    };
    write(&path, &call)?;
    Ok(Some(call))
}

/// Whether the hook has told of anything this harness process ran.
pub(super) fn has_any(bus: &Path, harness: (i64, i64)) -> bool {
    dir(bus, harness.0, harness.1).exists()
}

/// Remove the notes of harness processes that have ended.
pub(super) fn drop_ended(bus: &Path, runs: &dyn Fn(i64, i64) -> bool) {
    for entry in std::fs::read_dir(bus.join("calls")).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let id = name
            .to_str()
            .and_then(|n| n.split_once('-'))
            .and_then(|(pid, started)| Some((pid.parse().ok()?, started.parse().ok()?)));
        if id.is_some_and(|(pid, started)| !runs(pid, started)) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CLAUDE: (i64, i64) = (7, 1);

    /// How Claude Code 2.1.354 starts a command: quoted once more, inside `eval`.
    fn shell(pid: i64, started_at: i64, command: &str) -> Shell {
        let quoted = command.replace('\'', "'\"'\"'");
        Shell {
            pid,
            started: started_at,
            started_at,
            command_line: format!("/bin/zsh -c source /x.sh && eval '{quoted}' < /dev/null && pwd -P >| /tmp/c"),
        }
    }

    #[test]
    fn a_shell_finds_the_agent_it_runs_for() {
        let bus = cv_testkit::temp_dir("bus-calls");
        let hook = |id: &str, agent: Option<&str>, command: &str, at: i64| {
            let mut payload =
                json!({"tool_use_id": id, "transcript_path": "/t.jsonl", "tool_input": {"command": command}});
            if let Some(agent) = agent {
                payload["agent_id"] = json!(agent);
            }
            note(&bus, CLAUDE, &payload, at).unwrap();
        };
        let find = |shell: &Shell, now: i64| {
            take(&bus, CLAUDE, shell, now, &|_, _| true)
                .unwrap()
                .map(|call| call.agent)
        };
        let agent = |name: &str| Some(Some(name.to_string()));

        assert_eq!(find(&shell(20, 5, "cv bus wait"), 5), None, "no hook, no answer");

        hook("t1", Some("a"), "cv bus say all \"it's\"", 10);
        hook("t2", None, "cv bus inbox", 11);
        assert_eq!(find(&shell(21, 12, "cv bus say all \"it's\""), 13), agent("a"));
        assert_eq!(
            find(&shell(22, 12, "cv bus inbox"), 13),
            Some(None),
            "the main conversation"
        );

        // The same words from two agents, one after the other: the first shell has its note already.
        hook("t3", Some("a"), "cv bus wait", 20);
        let first = shell(23, 21, "cv bus wait");
        assert_eq!(find(&first, 22), agent("a"));
        hook("t4", Some("b"), "cv bus wait", 30);
        assert_eq!(find(&shell(24, 31, "cv bus wait"), 32), agent("b"));
        assert_eq!(find(&first, 40), agent("a"), "and keeps it for as long as it runs");

        // At once: nothing tells the two shells apart.
        hook("t5", Some("a"), "cv bus wait", 50);
        hook("t6", Some("b"), "cv bus wait", 50);
        assert_eq!(find(&shell(25, 51, "cv bus wait"), 52), None);
        // A longer command holds the shorter one's words, and is not it.
        hook("t7", Some("c"), "cv bus wait --for 5m", 53);
        assert_eq!(find(&shell(26, 54, "cv bus wait --for 5m"), 55), agent("c"));
        // A shell that began before the hook ran is not the hook's.
        hook("t8", Some("d"), "cv bus overview", 60);
        assert_eq!(find(&shell(27, 59, "cv bus overview"), 61), None);
        // A note nobody took does not confuse for ever.
        hook("t9", Some("b"), "cv bus wait", 61 + NOTE_KEEP_MS);
        assert_eq!(
            find(&shell(28, 62 + NOTE_KEEP_MS, "cv bus wait"), 63 + NOTE_KEEP_MS),
            agent("b")
        );

        hook("t10", Some("a"), "ls -la", 70);
        assert!(
            !dir(&bus, 7, 1).join("t10.json").exists(),
            "only commands for the bus are noted"
        );
        drop_ended(&bus, &|_, _| false);
        assert!(!dir(&bus, 7, 1).exists());
        std::fs::remove_dir_all(bus).unwrap();
    }
}

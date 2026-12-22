//! Claude Code's live stores: the registry of running processes (`sessions/<pid>.json`), the
//! background jobs its daemon runs (`jobs/<id>/state.json`), and the project's memory files.
//!
//! `sessions/<pid>.<…>.key` beside the registry is a credential and is never opened. A job's state
//! also holds the environment of its provider; [`Job`] names the fields that are read, and the
//! others are skipped as they are parsed.

use crate::affordance::{Affordance, Item, Kind};
use crate::harness::{side_entries, ts_from_epoch, ts_from_value};
use crate::ir::SessionRef;
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The configuration directory `transcript` lies in, and its project's directory. `None` for a
/// sub-agent's transcript: these stores name sessions only.
fn homes(transcript: &Path) -> Option<(&Path, &Path)> {
    let project = transcript.parent()?;
    let projects = project.parent()?;
    (projects.file_name()? == "projects").then_some((projects.parent()?, project))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Process {
    pid: i64,
    session_id: String,
    #[serde(default)]
    proc_start: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    status_updated_at: Option<i64>,
    #[serde(default)]
    updated_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    detail: Option<String>,
    /// What a blocked job waits for.
    #[serde(default)]
    needs: Option<serde_json::Value>,
    #[serde(default)]
    intent: Option<String>,
    #[serde(default)]
    created_at: Option<serde_json::Value>,
    #[serde(default)]
    updated_at: Option<serde_json::Value>,
}

/// `path` as a `T`; `None` when it went away, as a process's file does when the process ends.
fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("decoding {}", path.display()))
}

fn processes(config: &Path) -> Result<Vec<Process>> {
    let mut found = Vec::new();
    for entry in side_entries(&config.join("sessions"))? {
        let path = entry.path();
        if path.extension().is_some_and(|x| x == "json") {
            found.extend(read(&path)?);
        }
    }
    Ok(found)
}

/// Whether the process is still the one that wrote the file: its pid runs and began when the file
/// says. A pid alone may have been given to another program since.
fn runs(p: &Process) -> bool {
    let Some(began) = crate::state::tables::proc_start_time_of(p.pid) else {
        return false;
    };
    let said = p.proc_start.as_deref().and_then(|s| {
        let at = chrono::NaiveDateTime::parse_from_str(s, "%a %b %e %H:%M:%S %Y").ok()?;
        Some(at.and_utc().timestamp())
    });
    // Only macOS gives the start as microseconds of the day it happened.
    !cfg!(target_os = "macos") || said.is_none_or(|said| (began / 1_000_000 - said).abs() <= 1)
}

pub(super) fn affordances(r: &SessionRef) -> Result<Vec<Affordance>> {
    let Some((config, project)) = homes(&r.path) else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for p in processes(config)?.into_iter().filter(|p| p.session_id == r.id) {
        let alive = runs(&p);
        let summary = match (&p.status, alive) {
            (_, true) => format!("process {}", p.pid),
            (Some(word), false) => format!("process {} has ended; it last said {word}", p.pid),
            (None, false) => format!("process {} has ended", p.pid),
        };
        rows.push(Affordance {
            status: if alive { p.status } else { Some("ended".into()) },
            timestamp: p.status_updated_at.and_then(ts_from_epoch),
            as_of: p.updated_at.and_then(ts_from_epoch),
            ..Affordance::store(Kind::Activity, format!("sessions/{}.json", p.pid), summary, Vec::new())
        });
    }
    rows.extend(jobs(config, &r.id)?);
    rows.extend(memory(project)?);
    Ok(rows)
}

/// The sessions whose process runs now.
pub(super) fn sessions(roots: &[PathBuf]) -> Result<Vec<String>> {
    let configs: std::collections::BTreeSet<&Path> = roots.iter().filter_map(|root| root.parent()).collect();
    let mut ids = Vec::new();
    for config in configs {
        ids.extend(processes(config)?.into_iter().filter(runs).map(|p| p.session_id));
    }
    Ok(ids)
}

/// The background jobs that ran `session`. The daemon stops writing a job's state when either ends,
/// so an unfinished word is as old as the row's `as_of`.
fn jobs(config: &Path, session: &str) -> Result<Vec<Affordance>> {
    let mut rows = Vec::new();
    for entry in side_entries(&config.join("jobs"))? {
        let Some(job) = read_job(&entry.path().join("state.json"))? else {
            continue;
        };
        if job.session_id.as_deref() != Some(session) {
            continue;
        }
        let needs = match job.needs {
            Some(serde_json::Value::String(needs)) => Some(format!("needs: {needs}")),
            Some(serde_json::Value::Null) | None => None,
            Some(other) => Some(format!("needs: {other}")),
        };
        let summary = [needs, job.detail]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let items = job.intent.map(|content| Item { content, status: None });
        rows.push(Affordance {
            status: job.state,
            timestamp: job.created_at.as_ref().and_then(ts_from_value),
            as_of: job.updated_at.as_ref().and_then(ts_from_value),
            ..Affordance::store(
                Kind::Activity,
                format!("jobs/{}/state.json", entry.file_name().to_string_lossy()),
                summary,
                items.into_iter().collect(),
            )
        });
    }
    Ok(rows)
}

fn read_job(path: &Path) -> Result<Option<Job>> {
    // `jobs/pins.json` is a file, not a job.
    match path.parent().is_some_and(Path::is_dir) {
        true => read(path),
        false => Ok(None),
    }
}

/// The memory files kept for the session's project, by name: Claude Code gives them to every session
/// there, so they are neither this session's nor a record of it.
fn memory(project: &Path) -> Result<Option<Affordance>> {
    let mut files: Vec<_> = side_entries(&project.join("memory"))?
        .into_iter()
        .filter(|entry| entry.path().extension().is_some_and(|x| x == "md"))
        .collect();
    if files.is_empty() {
        return Ok(None);
    }
    files.sort_by_key(|entry| entry.file_name());
    let changed = files
        .iter()
        .filter_map(|entry| crate::harness::file_mtime(&entry.path()))
        .max();
    let items = files
        .iter()
        .map(|entry| Item {
            content: entry.file_name().to_string_lossy().into_owned(),
            status: None,
        })
        .collect::<Vec<_>>();
    Ok(Some(Affordance {
        as_of: changed,
        ..Affordance::store(
            Kind::Memory,
            "memory/",
            format!("{} file(s) kept for this project's sessions", items.len()),
            items,
        )
    }))
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    /// A pid is the process that wrote the file only when it began when the file says.
    #[test]
    fn a_reused_pid_is_another_process() {
        let pid = i64::from(std::process::id());
        let began = crate::state::tables::proc_start_time_of(pid).unwrap() / 1_000_000;
        let process = |at: i64| Process {
            pid,
            session_id: "s".into(),
            proc_start: Some(
                chrono::DateTime::from_timestamp(at, 0)
                    .unwrap()
                    .format("%a %b %e %H:%M:%S %Y")
                    .to_string(),
            ),
            status: Some("busy".into()),
            status_updated_at: None,
            updated_at: None,
        };
        assert!(runs(&process(began)));
        assert!(!runs(&process(began - 3600)));
        assert!(!runs(&Process {
            pid: 999_999_999,
            ..process(began)
        }));
    }
}

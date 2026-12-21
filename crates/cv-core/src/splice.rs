//! 🧵 Splice — compose a NEW session from spans of existing ones.
//!
//! Because every harness parses into one IR, a transcript is just an ordered list of messages you can
//! cut and recombine. A [`Composition`] concatenates message windows from several sessions into a
//! fresh [`Session`] with provenance; a verbatim prefix (`a:..N`) forks a lane at message N, and two spans
//! (`base:..N other:M..`) graft one continuation onto another's head. The result is a normal session
//! you `emit` into any harness.
//!
//! Splice is a **selector**: it chooses messages and nothing more. Threading, open tool calls and
//! sidechain identity are the Claude emitter's rules (`harness::claude::emit::emit`): a span's source
//! parents that still resolve are kept, the cut points are re-linked, a span lifted from a sub-agent
//! joins the main thread. `cv splice` calls this.
//!
//! A selected message keeps the record it was read from (`emit::prepare_replayable`,
//! [`Demand::records`](crate::stream::Demand)) when emitted, so a span emitted into its own
//! harness is written back as it was: a person's mid-turn message and an attached file are
//! `attachment` records in a Claude transcript, and they arrive as those records. A record is
//! only its own harness's: [`Composition::finish_for_emit`] drops the ones the target could not
//! replay while preserving each span's source harness provenance (`loom`).

use crate::ir::{Block, GitInfo, Harness, Message, MessageKind, Origin, Principal, Role, Session};
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// Material a composition takes from disk instead of from a session (`cv splice` specs
/// `file:<path>[#A-B]` and `note:<path>`), so a successor can be composed with the files it
/// needs already read and a brief written for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Loaded {
    /// A file as a `Read` call and its result. `lines` is 1-based and inclusive; an open end reads
    /// through the last line.
    File {
        path: PathBuf,
        lines: Option<(usize, Option<usize>)>,
    },
    /// A file's text as one message in the user's seat, marked [`Origin::Import`]: nobody typed it.
    Note { path: PathBuf },
}

impl Loaded {
    /// Parse `file:<path>`, `file:<path>#A-B`, `file:<path>#A-` or `note:<path>`; `None` for any
    /// other spec. A leading `~/` is the home directory (a shell does not expand it after `file:`).
    pub fn parse(spec: &str) -> Result<Option<Loaded>> {
        let home = |raw: &str| match raw.strip_prefix("~/") {
            Some(rest) => crate::env::home_dir().map_or_else(|| PathBuf::from(raw), |h| h.join(rest)),
            None => PathBuf::from(raw),
        };
        if let Some(raw) = spec.strip_prefix("note:") {
            return Ok(Some(Loaded::Note { path: home(raw) }));
        }
        let Some(raw) = spec.strip_prefix("file:") else {
            return Ok(None);
        };
        let Some((path, range)) = raw.rsplit_once('#') else {
            return Ok(Some(Loaded::File {
                path: home(raw),
                lines: None,
            }));
        };
        let bad = || format!("bad spec {spec:?}: lines are `#A-B` or `#A-`, 1-based and inclusive");
        let (a, b) = range.split_once('-').with_context(bad)?;
        let start: usize = a.parse().ok().filter(|n| *n >= 1).with_context(bad)?;
        let end = match b {
            "" => None,
            b => Some(b.parse::<usize>().ok().filter(|n| *n >= start).with_context(bad)?),
        };
        Ok(Some(Loaded::File {
            path: home(path),
            lines: Some((start, end)),
        }))
    }

    pub fn path(&self) -> &Path {
        match self {
            Loaded::File { path, .. } | Loaded::Note { path } => path,
        }
    }

    /// The session this material is, ready for [`Composition::push`]: its id names the spec, its
    /// working directory is `cwd`, and each message says in cv's own extras what it was loaded
    /// from. `serial` (the spec's position) keeps the call ids of two loads of one file apart.
    pub fn session(&self, cwd: Option<PathBuf>, serial: usize) -> Result<Session> {
        let path = self.path();
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let absolute = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let mark = |message: &mut Message, lines: Option<(usize, usize)>| {
            message.cv_extra_mut().insert(
                "loaded".into(),
                serde_json::json!({ "path": absolute, "lines": lines, "bytes": text.len() }),
            );
        };
        let (id, messages) = match self {
            Loaded::Note { .. } => {
                let mut note = Message::of_kind(Role::User, MessageKind::Prompt, Origin::Import);
                note.content.push(Block::from_text(text.clone().into()));
                mark(&mut note, None);
                (format!("note:{}", absolute.display()), vec![note])
            }
            Loaded::File { lines, .. } => {
                let total = text.lines().count();
                let (first, last) = match *lines {
                    Some((start, end)) => (start, end.unwrap_or(total).min(total)),
                    None => (1, total),
                };
                if first > last {
                    bail!("{}: no lines {first}-{last} (the file has {total})", path.display());
                }
                // What the harness's own Read tool returns: each line behind its number and a tab.
                let body = text
                    .lines()
                    .enumerate()
                    .skip(first - 1)
                    .take(last + 1 - first)
                    .map(|(i, line)| format!("{}\t{line}", i + 1))
                    .collect::<Vec<_>>()
                    .join("\n");
                let mut input = serde_json::json!({ "file_path": absolute });
                if lines.is_some() {
                    input["offset"] = first.into();
                    input["limit"] = (last + 1 - first).into();
                }
                // FNV-1a over the spec: a stable call id in the alphabet providers accept.
                let digest = format!("{}#{first}-{last}", absolute.display())
                    .bytes()
                    .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
                        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
                    });
                let call_id = format!("toolu_cvload{digest:016x}{serial:04x}");
                let mut call = Message::new(Role::Assistant);
                call.content.push(Block::ToolUse {
                    id: call_id.clone(),
                    name: "Read".into(),
                    input: input.into(),
                    namespace: None,
                    extensions: Default::default(),
                });
                let mut result = Message::new(Role::Tool);
                result.content.push(Block::ToolResult {
                    tool_use_id: call_id,
                    content: body.into(),
                    is_error: false,
                    tool_name: Some("Read".into()),
                    status: None,
                    details: None,
                    extensions: Default::default(),
                });
                mark(&mut call, Some((first, last)));
                mark(&mut result, Some((first, last)));
                (
                    format!("file:{}#{first}-{last}", absolute.display()),
                    vec![call, result],
                )
            }
        };
        Ok(Session {
            cwd,
            messages,
            ..Session::new(id, crate::harness::derived_host())
        })
    }
}

/// The first window's source facts: its harness (which may differ from its discovery reference —
/// OpenSession documents preserve their named underlying harness) and the session metadata that
/// carries to the composition.
struct Owner {
    harness: Harness,
    principal: Option<Principal>,
    cwd: Option<PathBuf>,
    title: Option<String>,
    model: Option<String>,
    git: Option<GitInfo>,
    system_prompt: Option<String>,
}

/// Incremental composition of prepared windows. Each source owner is consumed immediately;
/// selected messages move into the composition without cloning their bodies.
#[derive(Default)]
pub struct Composition {
    coverage: Option<crate::coverage::ReadCoverage>,
    owner: Option<Owner>,
    messages: Vec<Message>,
    provenance: Vec<serde_json::Value>,
    /// Each pushed window's harness and how many messages it contributed, in push order.
    windows: Vec<(Harness, usize)>,
}
impl Composition {
    pub fn push(&mut self, mut source: Session, total: usize, start: usize, end: Option<usize>) {
        let start = start.min(total);
        let end = end.unwrap_or(total).min(total).max(start);
        self.provenance.push(serde_json::json!({
            "source_id": source.id, "harness": source.harness.as_str(), "start": start, "end": end,
        }));
        if let Some(source_coverage) = crate::coverage::ReadCoverage::of_session(&source) {
            let coverage = self.coverage.get_or_insert_with(Default::default);
            coverage.sources.extend(source_coverage.sources);
            coverage.limitations.extend(source_coverage.limitations);
        }
        self.windows.push((source.harness, source.messages.len()));
        self.messages.append(&mut source.messages);
        match &mut self.owner {
            Some(owner) => {
                if owner.principal != source.principal {
                    owner.principal = None;
                }
            }
            None => {
                self.owner = Some(Owner {
                    harness: source.harness,
                    principal: source.principal.take(),
                    cwd: source.cwd.take(),
                    title: source.title.take(),
                    model: source.model.take(),
                    git: source.git.take(),
                    system_prompt: source.system_prompt.take(),
                });
            }
        }
    }
    /// The first prepared session's harness, which may differ from its discovery reference
    /// (OpenSession documents preserve their named underlying harness).
    pub fn first_harness(&self) -> Option<Harness> {
        self.owner.as_ref().map(|owner| owner.harness)
    }
    pub fn finish(self, new_id: Option<String>, harness: Harness) -> Session {
        self.build(new_id, harness, None)
    }
    /// Finish a composition that is about to be emitted to `target`: strips native records from
    /// spans whose source harness differs from `target` while keeping the composed session's own
    /// source harness provenance (and any foreign `system_prompt`), so `target`'s emitter and
    /// fidelity check see where each span came from.
    pub fn finish_for_emit(self, new_id: Option<String>, target: Harness) -> Session {
        let source_harness = self.first_harness().unwrap_or(target);
        self.build(new_id, source_harness, Some(target))
    }
    fn build(self, new_id: Option<String>, harness: Harness, emit_target: Option<Harness>) -> Session {
        let mut messages = self.messages;
        // A record replays only into the harness that wrote it; non-emit compositions (`--export`)
        // drop every non-carrier `_record` so user-facing JSON stays pure IR.
        let mut at = 0;
        for (source, len) in self.windows {
            if emit_target != Some(source) {
                for message in &mut messages[at..at + len] {
                    if message.kind != crate::ir::MessageKind::Carrier {
                        message.extra.remove(crate::ir::CARRIER_KEY);
                    }
                }
            }
            at += len;
        }
        // Provenance is cv's own fact about a session cv synthesized, not something read out of a
        // harness store, so it lives in the `cv` namespace — `Session::extra` has no flat keys
        // (docs/INTERFACE-V2.md §4).
        let session_id = new_id.unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
        let continues = self
            .provenance
            .first()
            .and_then(|p| p.get("source_id"))
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty() && *id != session_id)
            .map(str::to_owned);
        let mut cv_bag = serde_json::Map::new();
        cv_bag.insert("loom".into(), serde_json::Value::Array(self.provenance));
        if let Some(parent) = &continues {
            cv_bag.insert("continues".into(), serde_json::Value::String(parent.clone()));
            cv_bag.insert("derived_from".into(), serde_json::Value::String(parent.clone()));
            cv_bag.insert("derived_kind".into(), serde_json::Value::String("splice".into()));
        }
        let mut extra = serde_json::Map::new();
        extra.insert(crate::ir::CV_NAMESPACE.into(), serde_json::Value::Object(cv_bag));
        let (principal, cwd, title, model, git, system_prompt) = match self.owner {
            Some(mut owner) => {
                let carry_prompt = emit_target.is_some_and(|target| owner.harness != target);
                (
                    owner.principal.take(),
                    owner.cwd.take(),
                    owner.title.take(),
                    owner.model.take(),
                    owner.git.take(),
                    carry_prompt.then(|| owner.system_prompt.take()).flatten(),
                )
            }
            None => (None, None, None, None, None, None),
        };
        let mut result = Session {
            // created_at = min, updated_at = max of the included messages' timestamps.
            created_at: messages.iter().filter_map(|m| m.timestamp).min(),
            updated_at: messages.iter().filter_map(|m| m.timestamp).max(),
            messages,
            extra,
            cwd,
            title,
            model,
            git,
            principal,
            system_prompt,
            lineage: crate::ir::Lineage {
                continues,
                ..Default::default()
            },
            ..Session::new(session_id, harness)
        };
        if let Some(coverage) = self.coverage {
            coverage.attach(&mut result);
        }
        result
    }
}

/// Per-message source harness when `session` was assembled by [`Composition`] (`extra["cv"]["loom"]`),
/// `None` when every message came from `session.harness`.
pub(crate) fn message_harnesses(session: &Session) -> Option<Vec<Harness>> {
    let spans = session.cv_extra()?.get("loom")?.as_array()?;
    let mut out = Vec::with_capacity(session.messages.len());
    for span in spans {
        let h = span
            .get("harness")
            .and_then(serde_json::Value::as_str)
            .and_then(Harness::parse)?;
        let start = span.get("start").and_then(serde_json::Value::as_u64)?;
        let end = span.get("end").and_then(serde_json::Value::as_u64)?;
        let n = usize::try_from(end.saturating_sub(start)).ok()?;
        out.extend(std::iter::repeat_n(h, n));
    }
    (out.len() == session.messages.len()).then_some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ir::{Block, Message, Principal, Role};
    use chrono::{TimeZone, Utc};

    /// Compose owned windows `(source, start, end)` the way `cv splice` composes prepared ones.
    pub(crate) fn compose(spans: &[(&Session, usize, Option<usize>)], id: Option<String>, harness: Harness) -> Session {
        let mut composition = Composition::default();
        for &(source, start, end) in spans {
            let total = source.messages.len();
            let from = start.min(total);
            let mut selected = source.clone();
            selected.messages = source.messages[from..end.unwrap_or(total).min(total).max(from)].to_vec();
            composition.push(selected, total, start, end);
        }
        composition.finish(id, harness)
    }

    #[test]
    fn loaded_specs_parse_and_refuse_bad_line_ranges() {
        assert_eq!(Loaded::parse("da9174f4:0..20").unwrap(), None);
        assert_eq!(
            Loaded::parse("file:src/a.rs#10-").unwrap(),
            Some(Loaded::File {
                path: "src/a.rs".into(),
                lines: Some((10, None))
            })
        );
        assert_eq!(
            Loaded::parse("note:brief.md").unwrap(),
            Some(Loaded::Note {
                path: "brief.md".into()
            })
        );
        for bad in ["file:a#0-3", "file:a#5-2", "file:a#x-", "file:a#7"] {
            assert!(Loaded::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_loaded_file_is_a_read_call_and_its_numbered_lines() {
        let world = crate::test_world("splice-loaded");
        let path = world.base.join("f.txt");
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();
        let whole = Loaded::File {
            path: path.clone(),
            lines: None,
        };
        let part = Loaded::File {
            path: path.clone(),
            lines: Some((2, Some(3))),
        };
        let session = part.session(None, 4).unwrap();
        let [call, result] = &session.messages[..] else {
            panic!("a call and its result");
        };
        let Block::ToolUse { id, name, input, .. } = &call.content[0] else {
            panic!("a call");
        };
        let input = input.resolve().unwrap();
        assert_eq!(
            (name.as_str(), &input["offset"], &input["limit"]),
            ("Read", &2.into(), &2.into())
        );
        let Block::ToolResult {
            tool_use_id, content, ..
        } = &result.content[0]
        else {
            panic!("a result");
        };
        assert_eq!(tool_use_id, id);
        assert_eq!(content.inline_str(), Some("2\ttwo\n3\tthree"));
        // Two loads of one file in one composition have different call ids.
        let Block::ToolUse { id: other, .. } = &whole.session(None, 5).unwrap().messages[0].content[0] else {
            panic!("a call");
        };
        assert_ne!(other, id);
        assert!(Loaded::File {
            path,
            lines: Some((9, None))
        }
        .session(None, 0)
        .is_err());
    }

    #[test]
    fn a_note_sits_in_the_users_seat_and_is_nobodys_typed_prompt() {
        let world = crate::test_world("splice-note");
        let path = world.base.join("note.md");
        std::fs::write(&path, "what the successor needs to know\n").unwrap();
        let session = Loaded::Note { path }.session(Some("/work".into()), 0).unwrap();
        let [note] = &session.messages[..] else {
            panic!("one message");
        };
        assert_eq!((note.role, note.origin), (Role::User, Origin::Import));
        assert_eq!(note.text().as_deref(), Some("what the successor needs to know\n"));
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/work")));
    }

    /// Build a session with `n` messages, each tagged with a deterministic id, parent chain, text,
    /// and an increasing timestamp so we can assert created/updated bounds.
    fn session(id: &str, harness: Harness, n: usize) -> Session {
        let mut messages = Vec::new();
        let mut prev: Option<String> = None;
        for i in 0..n {
            let mid = format!("{id}-m{i}");
            let mut m = Message::new(if i % 2 == 0 { Role::User } else { Role::Assistant });
            m.id = Some(mid.clone());
            m.parent_id = prev.take();
            m.timestamp = Some(Utc.timestamp_opt(1_000 + i as i64, 0).unwrap());
            m.content = vec![Block::from_text(format!("{id}#{i}").into())];
            prev = Some(mid);
            messages.push(m);
        }
        Session {
            cwd: Some("/tmp/a".into()),
            title: Some(format!("{id} title")),
            model: Some("m-1".into()),
            messages,
            source_path: Some("/tmp/orig.jsonl".into()),
            ..Session::new(id, harness)
        }
    }

    fn texts(s: &Session) -> Vec<String> {
        s.messages.iter().filter_map(|m| m.text()).collect()
    }

    #[test]
    fn composition_moves_selected_bodies_without_copying() {
        let a = session("A", Harness::Claude, 6);
        let mut builder = Composition::default();
        let mut selected = a.clone();
        selected.messages.drain(..1);
        let pointers: Vec<_> = selected
            .messages
            .iter()
            .map(|message| match &message.content[0] {
                Block::Text {
                    text: crate::Text::Inline(text),
                    ..
                } => text.as_ptr(),
                _ => unreachable!(),
            })
            .collect();
        builder.push(selected, 6, 1, None);
        let actual = builder.finish(Some("fixed".into()), Harness::Gemini);
        for (message, pointer) in actual.messages.iter().zip(pointers) {
            let Block::Text {
                text: crate::Text::Inline(text),
                ..
            } = &message.content[0]
            else {
                unreachable!()
            };
            assert_eq!(
                text.as_ptr(),
                pointer,
                "composition must move selected body allocations"
            );
        }
    }

    #[test]
    fn splice_count_order_and_defaults() {
        let a = session("A", Harness::Claude, 4);
        let b = session("B", Harness::Codex, 3);

        // Take A[1..3] then B[0..2].
        let spliced = compose(&[(&a, 1, Some(3)), (&b, 0, Some(2))], None, Harness::Gemini);

        // (a) count + order.
        assert_eq!(spliced.messages.len(), 4);
        assert_eq!(texts(&spliced), vec!["A#1", "A#2", "B#0", "B#1"]);

        // (b) a selector copies messages as they are: source ids and parents ride along, and the
        // emitter re-links the cut points (`harness::claude::emit::emit`).
        assert_eq!(spliced.messages[0].id.as_deref(), Some("A-m1"));
        assert_eq!(spliced.messages[0].parent_id.as_deref(), Some("A-m0"));
        assert_eq!(spliced.messages[2].parent_id, None);

        // Fresh id generated, harness honored, defaults from first span's source.
        assert!(!spliced.id.is_empty());
        assert_ne!(spliced.id, "A");
        assert_eq!(spliced.harness, Harness::Gemini);
        assert_eq!(spliced.cwd, Some("/tmp/a".into()));
        assert_eq!(spliced.title, Some("A title".into()));
        assert_eq!(spliced.model, Some("m-1".into()));
        assert_eq!(spliced.source_path, None);

        // created/updated bounds from included timestamps:
        // A#1=1001, A#2=1002, B#0=1000, B#1=1001 → min 1000, max 1002.
        assert_eq!(spliced.created_at, Some(Utc.timestamp_opt(1_000, 0).unwrap()));
        assert_eq!(spliced.updated_at, Some(Utc.timestamp_opt(1_002, 0).unwrap()));
    }

    #[test]
    fn provenance_recorded_in_extra() {
        let a = session("A", Harness::Claude, 4);
        let b = session("B", Harness::Codex, 3);
        let spliced = compose(
            &[(&a, 1, Some(3)), (&b, 0, None)],
            Some("fixed-id".into()),
            Harness::Claude,
        );

        assert_eq!(spliced.id, "fixed-id");
        // A synthesized session obeys the same `extra` rule as a parsed one: no flat keys, every
        // top-level key a namespace object. `loom` used to sit flat here, which quietly made the
        // contract's "a session's extra has no flat keys at all" false for our own output.
        crate::harness::assert_no_flat_keys(&spliced);
        let loom = spliced
            .cv_extra()
            .expect("cv namespace present")
            .get("loom")
            .expect("loom provenance");
        let arr = loom.as_array().expect("loom is an array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["source_id"], "A");
        assert_eq!(arr[0]["harness"], "claude");
        assert_eq!(arr[0]["start"], 1);
        assert_eq!(arr[0]["end"], 3);
        assert_eq!(arr[1]["source_id"], "B");
        assert_eq!(arr[1]["harness"], "codex");
        assert_eq!(arr[1]["start"], 0);
        assert_eq!(arr[1]["end"], 3); // None → clamped to len.
    }

    #[test]
    fn out_of_range_spans_clamp_without_panic() {
        let a = session("A", Harness::Claude, 3);
        let empty = session("E", Harness::Claude, 0);
        // Start past the end, end before start, end past the end, an empty source.
        let spliced = compose(
            &[
                (&a, 99, Some(200)),
                (&a, 2, Some(1)),
                (&a, 1, Some(999)),
                (&empty, 0, None),
            ],
            None,
            Harness::Claude,
        );
        assert_eq!(texts(&spliced), vec!["A#1", "A#2"]);
        let provenance = &spliced.cv_extra().unwrap()["loom"];
        assert_eq!(provenance[0]["start"], 3);
        assert_eq!(provenance[0]["end"], 3);
        assert_eq!(provenance[1]["start"], 2);
        assert_eq!(provenance[1]["end"], 2);

        // Empty result is fine, too.
        let none = compose(&[], None, Harness::Claude);
        assert!(none.messages.is_empty());
        assert_eq!(none.created_at, None);
        assert_eq!(none.updated_at, None);
        assert!(!none.id.is_empty());
    }

    #[test]
    fn composition_requires_unanimous_explicit_principals() {
        let mut first = Session::new("first", Harness::OpenSession);
        first.principal = Some(Principal::String("opaque-owner".into()));
        let mut other = first.clone();
        other.id = "other".into();
        for principal in [
            first.principal.clone(),
            None,
            Some(Principal::String("different-owner".into())),
        ] {
            other.principal = principal;
            let expected = (first.principal == other.principal)
                .then(|| first.principal.clone())
                .flatten();
            // Empty spans still name contributing sources; absence never acquires an owner.
            let mut moved = Composition::default();
            moved.push(first.clone(), 0, 0, None);
            moved.push(other.clone(), 0, 0, None);
            assert_eq!(moved.finish(None, Harness::OpenSession).principal, expected);
        }
        assert_eq!(
            compose(&[(&first, 0, None)], None, Harness::OpenSession).principal,
            first.principal
        );
    }

    #[test]
    fn finish_strips_carrier_keys_for_exports_and_finish_for_emit_keeps_matching_target_only() {
        let mut codex = session("C", Harness::Codex, 1);
        codex.system_prompt = Some("codex instructions".into());
        codex.messages[0]
            .extra
            .insert(crate::ir::CARRIER_KEY.into(), serde_json::json!({"raw": 1}));
        let mut claude = session("K", Harness::Claude, 1);
        claude.messages[0]
            .extra
            .insert(crate::ir::CARRIER_KEY.into(), serde_json::json!({"type": "attachment"}));

        let mut exported = Composition::default();
        exported.push(codex.clone(), 1, 0, Some(1));
        exported.push(claude.clone(), 1, 0, Some(1));
        let exported = exported.finish(Some("exp".into()), Harness::Claude);
        crate::harness::assert_no_flat_keys(&exported);

        let mut emitted = Composition::default();
        emitted.push(codex, 1, 0, Some(1));
        emitted.push(claude, 1, 0, Some(1));
        let emitted = emitted.finish_for_emit(Some("emit".into()), Harness::Claude);
        assert_eq!(emitted.harness, Harness::Codex);
        assert_eq!(emitted.system_prompt.as_deref(), Some("codex instructions"));
        assert!(!emitted.messages[0].extra.contains_key(crate::ir::CARRIER_KEY));
        assert!(emitted.messages[1].extra.contains_key(crate::ir::CARRIER_KEY));
        assert_eq!(message_harnesses(&emitted), Some(vec![Harness::Codex, Harness::Claude]));
    }
}

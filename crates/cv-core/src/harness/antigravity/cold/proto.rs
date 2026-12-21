//! Rewrite only named wire fields. Unknown fields retain their original encoding.
use super::super::native::read_varint;
use crate::ir::{est_tokens_bytes, TokenKind, IMAGE_TOKENS};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
pub(super) struct Field<'a> {
    pub number: u32,
    pub wire: u8,
    pub value: &'a [u8],
    pub raw: &'a [u8],
}

pub(super) fn walk<'a>(data: &'a [u8], mut f: impl FnMut(Field<'a>) -> Result<()>) -> Result<()> {
    let mut at = 0;
    while at < data.len() {
        let start = at;
        let tag = read_varint(data, &mut at)?;
        ensure!((1..=0x1fff_ffff).contains(&(tag >> 3)), "invalid protobuf tag");
        let wire = (tag & 7) as u8;
        let mut offset = at;
        match wire {
            0 => {
                read_varint(data, &mut at)?;
            }
            2 => {
                let len = usize::try_from(read_varint(data, &mut at)?)?;
                offset = at;
                at = at.checked_add(len).context("protobuf length overflow")?;
            }
            1 | 5 => {
                at = at
                    .checked_add(if wire == 1 { 8 } else { 4 })
                    .context("protobuf offset overflow")?
            }
            _ => anyhow::bail!("unsupported protobuf wire type {wire}"),
        }
        f(Field {
            number: (tag >> 3) as u32,
            wire,
            value: data.get(offset..at).context("short protobuf field")?,
            raw: &data[start..at],
        })?;
    }
    Ok(())
}

fn varint(buf: &mut Vec<u8>, mut n: u64) {
    while n >= 128 {
        buf.push(n as u8 | 128);
        n >>= 7;
    }
    buf.push(n as u8);
}
pub(in super::super) fn scalar(buf: &mut Vec<u8>, n: u32, v: u64) {
    varint(buf, u64::from(n) << 3);
    varint(buf, v);
}
pub(in super::super) fn bytes(buf: &mut Vec<u8>, n: u32, v: &[u8]) {
    varint(buf, (u64::from(n) << 3) | 2);
    varint(buf, v.len() as u64);
    buf.extend(v);
}
/// One varint field, encoded on its own.
pub(in super::super) fn int(n: u32, v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    scalar(&mut out, n, v);
    out
}
/// One length-delimited field, encoded on its own.
pub(in super::super) fn field(n: u32, v: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    bytes(&mut out, n, v);
    out
}

pub(super) fn unique(data: &[u8], number: u32, wire: u8) -> Result<Option<Vec<u8>>> {
    let mut value = None;
    walk(data, |f| {
        if f.number == number {
            ensure!(
                f.wire == wire && value.is_none(),
                "invalid or repeated protobuf field {number}"
            );
            value = Some(f.value.to_vec());
        }
        Ok(())
    })?;
    Ok(value)
}
pub(super) fn nested(data: &[u8], number: u32) -> Result<Vec<u8>> {
    unique(data, number, 2)?.with_context(|| format!("missing protobuf field {number}"))
}
pub(super) fn integer(data: &[u8], number: u32) -> Result<u64> {
    unique(data, number, 0)?.map_or(Ok(0), |v| read_varint(&v, &mut 0))
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reference<'a> {
    pub trajectory: &'a str,
    pub step: u64,
    pub turn: u64,
    pub cascade: &'a str,
}
impl Reference<'_> {
    pub fn verify(&self, md: &[u8]) -> Result<()> {
        let r = nested(md, 20)?;
        ensure!(
            nested(&r, 1)? == self.trajectory.as_bytes()
                && nested(&r, 4)? == self.cascade.as_bytes()
                && integer(&r, 2)? == self.step
                && integer(&r, 3)? == self.turn,
            "inconsistent native step reference at {}",
            self.step
        );
        Ok(())
    }
    pub fn encode(&self, old: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        walk(old, |f| {
            if !(1..=4).contains(&f.number) {
                out.extend(f.raw)
            }
            Ok(())
        })?;
        bytes(&mut out, 1, self.trajectory.as_bytes());
        if self.step != 0 {
            scalar(&mut out, 2, self.step)
        }
        if self.turn != 0 {
            scalar(&mut out, 3, self.turn)
        }
        bytes(&mut out, 4, self.cascade.as_bytes());
        Ok(out)
    }
}
pub(super) fn turn(md: &[u8]) -> Result<u64> {
    integer(&nested(md, 20)?, 3)
}

pub(super) fn transform(data: &[u8], mut edit: impl FnMut(Field<'_>) -> Result<Option<Vec<u8>>>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    walk(data, |f| {
        if let Some(v) = edit(f)? {
            ensure!(f.wire == 2, "expected length-delimited field {}", f.number);
            bytes(&mut out, f.number, &v)
        } else {
            out.extend(f.raw)
        }
        Ok(())
    })?;
    Ok(out)
}
pub(super) fn metadata(data: &[u8], new: &Reference<'_>) -> Result<Vec<u8>> {
    transform(data, |f| {
        if f.number == 20 {
            new.encode(f.value).map(Some)
        } else {
            Ok(None)
        }
    })
}
pub(super) fn task(data: &[u8], old: &str, new: &str) -> Result<Vec<u8>> {
    transform(data, |f| {
        if f.number == 1 {
            if let Some(tail) = f
                .value
                .strip_prefix(old.as_bytes())
                .filter(|v| v.is_empty() || v.starts_with(b"/task-"))
            {
                return Ok(Some([new.as_bytes(), tail].concat()));
            }
        }
        Ok(None)
    })
}
pub(super) fn payload(data: &[u8], new: &Reference<'_>, old: &str) -> Result<Vec<u8>> {
    transform(data, |f| match f.number {
        5 => metadata(f.value, new).map(Some),
        148 => task(f.value, old, new.cascade).map(Some),
        _ => Ok(None),
    })
}
pub(super) fn trajectory_standalone(data: &[u8], old: &str, new: &str) -> Result<(Vec<u8>, bool)> {
    let mut stripped_parent = false;
    let mut out = Vec::new();
    walk(data, |f| {
        if f.number == 5 {
            stripped_parent = true;
            return Ok(());
        }
        if f.number == 6 {
            ensure!(f.wire == 2, "expected length-delimited field 6");
            if f.value != old.as_bytes() {
                stripped_parent = true;
            }
            bytes(&mut out, 6, new.as_bytes());
            return Ok(());
        }
        out.extend(f.raw);
        Ok(())
    })?;
    Ok((out, stripped_parent))
}

/// Compare all payload fields outside the two metadata carriers to the source,
/// including signatures, repeated user bodies and literal UUIDs.
pub(super) fn body_digest(data: &[u8]) -> Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    walk(data, |f| {
        if !matches!(f.number, 5 | 148) {
            hash.update(f.raw);
        }
        Ok(())
    })?;
    Ok(hash.finalize())
}

pub(super) fn generation(data: &[u8], indices: &BTreeMap<u64, u64>) -> Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut complete = true;
    let mut seen = false;
    walk(data, |f| {
        if f.number != 2 {
            out.extend(f.raw);
            return Ok(());
        }
        ensure!(matches!(f.wire, 0 | 2), "invalid generation step indices");
        let mut at = 0;
        let mut packed = Vec::new();
        while at < f.value.len() {
            seen = true;
            let old = read_varint(f.value, &mut at)?;
            if let Some(&new) = indices.get(&old) {
                if f.wire == 0 {
                    scalar(&mut out, 2, new)
                } else {
                    varint(&mut packed, new)
                }
            } else {
                complete = false
            }
        }
        if f.wire == 2 {
            bytes(&mut out, 2, &packed)
        }
        Ok(())
    })?;
    Ok((complete && seen).then_some(out))
}

#[derive(Debug)]
pub(super) struct SnippedGeneric {
    pub call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub original: String,
    pub bytes_saved: u64,
}

fn last_string(data: &[u8], number: u32) -> Result<Option<String>> {
    let mut found = None;
    walk(data, |f| {
        if f.number == number && f.wire == 2 {
            found = Some(String::from_utf8_lossy(f.value).into_owned());
        }
        Ok(())
    })?;
    Ok(found)
}

/// Extract non-empty tool-call IDs emitted by a `PLANNER_RESPONSE` (`step_payload.20.7.*.1`).
pub(super) fn planner_tool_ids(body: &[u8]) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    let Some(planner) = unique(body, 20, 2)? else {
        return Ok(ids);
    };
    walk(&planner, |f| {
        if f.number == 7 && f.wire == 2 {
            if let Some(id) = last_string(f.value, 1)?.filter(|s| !s.is_empty()) {
                ids.push(id);
            }
        }
        Ok(())
    })?;
    Ok(ids)
}

/// Extract the tool-call ID (`metadata.4.1`) carried by a tool-result step.
pub(super) fn step_tool_id(md: &[u8], body: &[u8]) -> Result<Option<String>> {
    let Some(call) = tool_call(md, body)? else {
        return Ok(None);
    };
    Ok(last_string(&call, 1)?.filter(|s| !s.is_empty()))
}

/// The tool call (`metadata.4`) of a step, read from the metadata its body carries (`5`) when
/// it carries one.
fn tool_call(md: &[u8], body: &[u8]) -> Result<Option<Vec<u8>>> {
    let carrier = unique(body, 5, 2)?;
    unique(carrier.as_deref().unwrap_or(md), 4, 2)
}

fn tool_call_meta(md: &[u8], body: &[u8], generic: &[u8]) -> Result<(Option<String>, String, Value)> {
    if let Some(call) = tool_call(md, body)? {
        let id = last_string(&call, 1)?.filter(|s| !s.is_empty());
        let name = last_string(&call, 2)?.unwrap_or_default();
        let args = last_string(&call, 3)?
            .or(last_string(&call, 4)?)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        return Ok((id, name, args.map_or_else(|| generic_map_json(generic), Ok)?));
    }
    Ok((None, String::new(), generic_map_json(generic)?))
}

fn generic_map_json(generic: &[u8]) -> Result<Value> {
    let mut map = serde_json::Map::new();
    walk(generic, |f| {
        if f.number == 1 && f.wire == 2 {
            if let Some(k) = last_string(f.value, 1)? {
                let v = last_string(f.value, 2)?.unwrap_or_default();
                map.insert(k, Value::String(v));
            }
        }
        Ok(())
    })?;
    Ok(if map.is_empty() {
        Value::Null
    } else {
        Value::Object(map)
    })
}

/// Total provider-recorded prompt tokens (`input + cache_creation + cache_read`) from `metadata.9`
/// (`ModelUsage`), when recorded and non-zero.
pub(super) fn metadata_prompt_tokens(md: &[u8]) -> Result<Option<u64>> {
    let Some(usage) = unique(md, 9, 2)? else {
        return Ok(None);
    };
    let mut input = 0u64;
    let mut cache_create = 0u64;
    let mut cache_read = 0u64;
    walk(&usage, |f| {
        if f.wire == 0 {
            let v = read_varint(f.value, &mut 0)?;
            match f.number {
                2 => input = v,
                4 => cache_create = v,
                5 => cache_read = v,
                _ => {}
            }
        }
        Ok(())
    })?;
    let total = input.saturating_add(cache_create).saturating_add(cache_read);
    Ok((total > 0).then_some(total))
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct StepTokenInfo {
    /// Model-visible non-thinking tokens before pruning (prose, tool calls, tool output, media).
    pub body_tokens: u64,
    /// Thinking text + signature tokens (`step_type == 15`).
    pub thinking_tokens: u64,
    /// True iff `drop_planner_thinking` can strip thinking without emptying the step.
    pub thinking_strippable: bool,
    /// Post-snip `body_tokens` if `snip_generic_step` would snip this step in the prunable prefix.
    pub snippable_post_tokens: Option<u64>,
}

fn is_lifecycle_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "invoke_subagent" | "swarm" | "manage_subagents" | "manage_task" | "schedule"
    )
}

fn decode_struct_json(data: &[u8], depth: usize) -> Result<Option<Value>> {
    ensure!(depth < 64, "protobuf Struct nesting limit exceeded");
    let mut map = serde_json::Map::new();
    let mut supported = true;
    walk(data, |f| {
        if f.number == 1 && f.wire == 2 {
            let mut key = String::new();
            let mut val: Option<Value> = None;
            walk(f.value, |ef| {
                if ef.number == 1 && ef.wire == 2 {
                    key = String::from_utf8_lossy(ef.value).into_owned();
                } else if ef.number == 2 && ef.wire == 2 {
                    match decode_value_json(ef.value, depth + 1)? {
                        Some(v) => val = Some(v),
                        None => supported = false,
                    }
                }
                Ok(())
            })?;
            if supported {
                map.insert(key, val.unwrap_or(Value::Null));
            }
        }
        Ok(())
    })?;
    Ok(supported.then_some(Value::Object(map)))
}

fn decode_value_json(data: &[u8], depth: usize) -> Result<Option<Value>> {
    ensure!(depth < 64, "protobuf Value nesting limit exceeded");
    let mut last: Option<(u32, u8, &[u8])> = None;
    walk(data, |f| {
        last = Some((f.number, f.wire, f.value));
        Ok(())
    })?;
    let Some((num, wire, val)) = last else {
        return Ok(Some(Value::Null));
    };
    match (num, wire) {
        (1, 0) => Ok(Some(Value::Null)),
        (2, 1) => {
            if val.len() != 8 {
                return Ok(None);
            }
            let n = f64::from_le_bytes(val.try_into().unwrap());
            Ok(serde_json::Number::from_f64(n).map(Value::Number))
        }
        (3, 2) => Ok(Some(Value::String(String::from_utf8_lossy(val).into_owned()))),
        (4, 0) => Ok(Some(Value::Bool(read_varint(val, &mut 0)? != 0))),
        (5, 2) => decode_struct_json(val, depth + 1),
        (6, 2) => {
            let mut arr = Vec::new();
            let mut supported = true;
            walk(val, |lf| {
                if lf.number == 1 && lf.wire == 2 {
                    match decode_value_json(lf.value, depth + 1)? {
                        Some(v) => arr.push(v),
                        None => supported = false,
                    }
                }
                Ok(())
            })?;
            Ok(supported.then_some(Value::Array(arr)))
        }
        _ => Ok(None),
    }
}

/// Inspect model-visible pre-prune and post-snip token estimates for a native step.
pub(super) fn inspect_step_tokens(
    md: &[u8],
    body: &[u8],
    step_type: i64,
    step_idx: u64,
    min_size: usize,
    new_id: &str,
    drop: bool,
) -> Result<StepTokenInfo> {
    let mut info = StepTokenInfo::default();
    match step_type {
        14 => {
            if let Some(input) = unique(body, 19, 2)? {
                let mut q1 = 0usize;
                let mut q2 = 0usize;
                let mut items = 0usize;
                let mut media = 0u64;
                walk(&input, |f| {
                    match (f.number, f.wire) {
                        (1, 2) => q1 = q1.max(f.value.len()),
                        (2, 2) => q2 = q2.max(f.value.len()),
                        (3, 2) => items = items.saturating_add(f.value.len()),
                        (6 | 9, 2) => media += 1,
                        _ => {}
                    }
                    Ok(())
                })?;
                let bytes = q1.max(q2).max(items);
                info.body_tokens = est_tokens_bytes(bytes, TokenKind::Text) + media * IMAGE_TOKENS;
            }
        }
        15 => {
            if let Some(planner) = unique(body, 20, 2)? {
                let mut resp = 0usize;
                let mut mod_resp = 0usize;
                let mut tool_bytes = 0usize;
                let mut think_text = 0usize;
                let mut think_sig = 0usize;
                let mut has_thinking = false;
                let mut has_non_thinking = false;
                let mut media = 0u64;
                walk(&planner, |f| {
                    match (f.number, f.wire) {
                        (1, 2) => {
                            resp = resp.max(f.value.len());
                            if !f.value.is_empty() {
                                has_non_thinking = true;
                            }
                        }
                        (8, 2) => {
                            mod_resp = mod_resp.max(f.value.len());
                            if !f.value.is_empty() {
                                has_non_thinking = true;
                            }
                        }
                        (7, 2) => {
                            has_non_thinking = true;
                            walk(f.value, |cf| {
                                if matches!(cf.number, 2..=4) && cf.wire == 2 {
                                    tool_bytes = tool_bytes.saturating_add(cf.value.len());
                                }
                                Ok(())
                            })?;
                        }
                        (3, 2) => {
                            has_thinking = true;
                            think_text = think_text.saturating_add(f.value.len());
                        }
                        (4 | 14, 2) => {
                            has_thinking = true;
                            think_sig = think_sig.saturating_add(f.value.len());
                        }
                        (5, 0) => {
                            has_thinking = true;
                        }
                        (20, 2) => {
                            has_non_thinking = true;
                            media += 1;
                        }
                        _ => {}
                    }
                    Ok(())
                })?;
                info.body_tokens = est_tokens_bytes(resp.max(mod_resp), TokenKind::Text)
                    + est_tokens_bytes(tool_bytes, TokenKind::ToolInput)
                    + media * IMAGE_TOKENS;
                info.thinking_tokens =
                    est_tokens_bytes(think_text, TokenKind::Text) + est_tokens_bytes(think_sig, TokenKind::Signature);
                info.thinking_strippable = has_thinking && has_non_thinking;
            }
        }
        132 => {
            if let Some(generic) = unique(body, 140, 2)? {
                if let Some(result) = unique(&generic, 2, 2)? {
                    let mut out_slice: Option<&[u8]> = None;
                    let mut struct_slice: Option<&[u8]> = None;
                    let mut value_slice: Option<&[u8]> = None;
                    let mut render_len = 0usize;
                    let mut media = 0u64;
                    walk(&result, |rf| {
                        match (rf.number, rf.wire) {
                            (1, 2) => out_slice = Some(rf.value),
                            (3, 2) => render_len = render_len.saturating_add(rf.value.len()),
                            (4, 2) => media += 1,
                            (10, 2) => struct_slice = Some(rf.value),
                            (11, 2) => value_slice = Some(rf.value),
                            _ => {}
                        }
                        Ok(())
                    })?;
                    let media_toks = media * IMAGE_TOKENS;
                    if let Some(out) = out_slice.filter(|s| !s.is_empty()) {
                        let kind = if out.starts_with(crate::prune::MARKER_PREFIX.as_bytes()) {
                            TokenKind::Marker
                        } else {
                            TokenKind::ToolResult
                        };
                        info.body_tokens = est_tokens_bytes(out.len(), kind) + media_toks;
                        if out.len() > min_size && !out.starts_with(crate::prune::MARKER_PREFIX.as_bytes()) {
                            let (opt_id, tool_name, input) = tool_call_meta(md, body, &generic)?;
                            let call_id = opt_id.unwrap_or_else(|| format!("step_{step_idx}"));
                            let lines = out.iter().filter(|&&b| b == b'\n').count() + usize::from(!out.is_empty());
                            let marker = crate::prune::build_marker(
                                &call_id,
                                &tool_name,
                                &input,
                                "text",
                                out.len(),
                                lines,
                                new_id,
                                drop,
                            );
                            info.snippable_post_tokens =
                                Some(est_tokens_bytes(marker.len(), TokenKind::Marker) + media_toks);
                        }
                    } else if let Some((raw, is_struct)) = struct_slice
                        .map(|s| (s, true))
                        .or_else(|| value_slice.map(|s| (s, false)))
                    {
                        info.body_tokens = est_tokens_bytes(raw.len(), TokenKind::ToolResult) + media_toks;
                        if raw.len() > min_size {
                            let decoded = if is_struct {
                                decode_struct_json(raw, 0)?
                            } else {
                                decode_value_json(raw, 0)?
                            };
                            if let Some(json_val) = decoded {
                                let serialized = serde_json::to_string(&json_val)?;
                                info.body_tokens =
                                    est_tokens_bytes(serialized.len(), TokenKind::ToolResult) + media_toks;
                                if serialized.len() > min_size {
                                    let (opt_id, tool_name, input) = tool_call_meta(md, body, &generic)?;
                                    let call_id = opt_id.unwrap_or_else(|| format!("step_{step_idx}"));
                                    let marker = crate::prune::build_marker(
                                        &call_id,
                                        &tool_name,
                                        &input,
                                        "json",
                                        serialized.len(),
                                        serialized.lines().count(),
                                        new_id,
                                        drop,
                                    );
                                    info.snippable_post_tokens =
                                        Some(est_tokens_bytes(marker.len(), TokenKind::Marker) + media_toks);
                                }
                            }
                        }
                    } else {
                        info.body_tokens = est_tokens_bytes(render_len, TokenKind::ToolResult) + media_toks;
                    }
                }
            }
        }
        101 => {
            if let Some(sys) = unique(body, 114, 2)? {
                let mut len = 0usize;
                let mut media = 0u64;
                walk(&sys, |f| {
                    match (f.number, f.wire) {
                        (1, 2) => len = len.max(f.value.len()),
                        (6, 2) => media += 1,
                        _ => {}
                    }
                    Ok(())
                })?;
                info.body_tokens = est_tokens_bytes(len, TokenKind::Text) + media * IMAGE_TOKENS;
            }
        }
        23 => {
            // Model-visible checkpoint content: summary (`30.5`) plus captured prompts (`30.30`/`30.31`),
            // excluding `30.26` UI sludge which is stripped on retained checkpoints.
            if let Some(cp) = unique(body, 30, 2)? {
                let mut bytes = 0usize;
                walk(&cp, |f| {
                    if matches!(f.number, 5 | 30 | 31) && f.wire == 2 {
                        bytes = bytes.saturating_add(f.value.len());
                    }
                    Ok(())
                })?;
                info.body_tokens = est_tokens_bytes(bytes, TokenKind::Text);
            }
        }
        17 => {
            if let Some(err) = unique(body, 24, 2)? {
                info.body_tokens = est_tokens_bytes(err.len(), TokenKind::Text);
            }
        }
        _ => {
            info.body_tokens = est_tokens_bytes(body.len(), TokenKind::ToolResult);
        }
    }
    Ok(info)
}

/// Strip bloated `30.26` `CortexCheckpointSection`s (and optionally replace `30.5` summary and
/// reset stale snapshot lists when curating a fresh anchor). When `new_step_idx` is `Some(k)`,
/// step-index bounds `30.11`/`30.12` on a retained checkpoint are kept consistent with the new
/// trajectory (`k == 0` omits `30.11` and sets `30.12 = 0`; `k > 0` clamps bounds to `<= k`).
pub(super) fn checkpoint_prune(
    checkpoint: &[u8],
    replace_summary: Option<&str>,
    sludge_min_bytes: usize,
    new_step_idx: Option<u64>,
) -> Result<(Vec<u8>, u64, usize)> {
    let mut out = Vec::new();
    let mut sections_stripped = 0usize;
    if let Some(summary) = replace_summary {
        walk(checkpoint, |f| {
            match f.number {
                // Reset bounds & subagent count below; replace summary cleanly once.
                1 | 5 | 11 | 12 | 24 | 27 => {}
                // Strip accumulated sludge sections, dead subagent/task/artifact snapshots, and stale requests.
                14 | 20 | 21 | 26 | 30 | 31 => {
                    if f.number == 26 {
                        sections_stripped += 1;
                    }
                }
                _ => out.extend(f.raw),
            }
            Ok(())
        })?;
        let mut framed = checkpoint_frame(summary);
        framed.extend(out);
        let saved = checkpoint.len().saturating_sub(framed.len()) as u64;
        return Ok((framed, saved, sections_stripped));
    }

    let mut wrote_end = false;
    walk(checkpoint, |f| {
        if f.number == 26 && f.raw.len() > sludge_min_bytes {
            sections_stripped += 1;
        } else if let Some(limit) = new_step_idx {
            if f.number == 11 && f.wire == 0 {
                if limit > 0 {
                    let v = read_varint(f.value, &mut 0)?.min(limit);
                    scalar(&mut out, 11, v);
                }
            } else if f.number == 12 && f.wire == 0 {
                let v = if limit == 0 {
                    0
                } else {
                    read_varint(f.value, &mut 0)?.min(limit)
                };
                scalar(&mut out, 12, v);
                wrote_end = true;
            } else {
                out.extend(f.raw);
            }
        } else {
            out.extend(f.raw);
        }
        Ok(())
    })?;
    if new_step_idx == Some(0) && !wrote_end {
        scalar(&mut out, 12, 0);
    }
    let saved = checkpoint.len().saturating_sub(out.len()) as u64;
    Ok((out, saved, sections_stripped))
}

/// The fields a fresh checkpoint opens with: its summary (`5`) among reset bounds and counts.
fn checkpoint_frame(summary: &str) -> Vec<u8> {
    let mut cp = int(1, 1);
    bytes(&mut cp, 5, summary.as_bytes());
    scalar(&mut cp, 12, 0);
    scalar(&mut cp, 24, 1);
    scalar(&mut cp, 27, 0);
    cp
}

/// The fields a `CHECKPOINT` step body opens with: type 23, its metadata (`5`) and checkpoint (`30`).
fn checkpoint_head(md: &[u8], checkpoint: &[u8]) -> Vec<u8> {
    let mut body = int(1, 23);
    scalar(&mut body, 4, 3);
    bytes(&mut body, 5, md);
    bytes(&mut body, 30, checkpoint);
    body
}

/// Materialize step `0` as a clean `step_type = 23` (`CHECKPOINT`) carrying `summary`, seeded from
/// `template` `(md, body)` when available or synthesized standalone.
pub(super) fn checkpoint_step(
    template: Option<(&[u8], &[u8])>,
    summary: &str,
    after: &Reference<'_>,
    old_cascade: &str,
) -> Result<(Vec<u8>, Vec<u8>, u64, usize)> {
    if let Some((tpl_md, tpl_body)) = template {
        if let Some(cp_raw) = unique(tpl_body, 30, 2)? {
            let md = metadata(tpl_md, after)?;
            let rewritten = payload(tpl_body, after, old_cascade)?;
            let (clean_cp, saved, stripped) = checkpoint_prune(&cp_raw, Some(summary), 0, Some(after.step))?;
            let mut body = checkpoint_head(&md, &clean_cp);
            walk(&rewritten, |f| {
                if !matches!(f.number, 1 | 4 | 5 | 30 | 148) {
                    body.extend(f.raw);
                }
                Ok(())
            })?;
            return Ok((md, body, saved, stripped));
        }
    }
    let mut md = int(3, 5);
    bytes(&mut md, 20, &after.encode(&[])?);
    let body = checkpoint_head(&md, &checkpoint_frame(summary));
    Ok((md, body, 0, 0))
}

/// Rewrite an existing `step_type = 23` (`CHECKPOINT`) step body's `30.26` sludge sections and
/// re-anchor `30.11`/`30.12` step bounds to `new_step_idx`.
pub(super) fn prune_existing_checkpoint_body(
    body: &[u8],
    replace_summary: Option<&str>,
    sludge_min_bytes: usize,
    new_step_idx: Option<u64>,
) -> Result<(Vec<u8>, u64, usize)> {
    let mut saved = 0u64;
    let mut stripped = 0usize;
    let rewritten = transform(body, |f| {
        if f.number == 30 {
            let (cp, s, n) = checkpoint_prune(f.value, replace_summary, sludge_min_bytes, new_step_idx)?;
            saved += s;
            stripped += n;
            Ok(Some(cp))
        } else {
            Ok(None)
        }
    })?;
    Ok((rewritten, saved, stripped))
}

/// Omit `20.{3,4,5,14}` thinking & thought-signature fields on `PLANNER_RESPONSE` (`step_type = 15`).
/// Thinking-only planner steps (with no text `20.1`/`20.8`, tool calls `20.7`, or media `20.20`)
/// are left intact so the pruned trajectory never holds an empty assistant turn.
pub(super) fn drop_planner_thinking(body: &[u8]) -> Result<(Vec<u8>, u64)> {
    let before = body.len();
    let rewritten = transform(body, |f| {
        if f.number != 20 {
            return Ok(None);
        }
        let mut has_non_thinking = false;
        let mut inner = Vec::new();
        walk(f.value, |pf| {
            match (pf.number, pf.wire) {
                (1 | 8, 2) if !pf.value.is_empty() => has_non_thinking = true,
                (7 | 20, 2) => has_non_thinking = true,
                _ => {}
            }
            if !matches!(pf.number, 3 | 4 | 5 | 14) {
                inner.extend(pf.raw);
            }
            Ok(())
        })?;
        if !has_non_thinking {
            return Ok(None);
        }
        Ok(Some(inner))
    })?;
    let saved = before.saturating_sub(rewritten.len()) as u64;
    Ok((rewritten, saved))
}

pub(super) struct SnipOutcome {
    pub body: Vec<u8>,
    pub snipped: Option<SnippedGeneric>,
    pub extra_saved: u64,
    pub clear_render: bool,
    pub has_nonempty_output: bool,
}

/// Snip oversized `140.2.1` text tool outputs or structured-only `140.2.10`/`140.2.11` tool
/// outputs (plus `140.2.3` embedded `render_info` and `140.2.6` binary `Any` payloads) on
/// `CortexStepGeneric` (`step_type = 132`). Leaves `metadata.4` `argumentsJson` and tool-call
/// signatures completely untouched for Gemini API replay, and preserves lifecycle/subagent
/// `140.2.6`/`140.2.3` metadata.
pub(super) fn snip_generic_step(
    md: &[u8],
    body: &[u8],
    step_idx: u64,
    min_size: usize,
    new_id: &str,
    drop: bool,
) -> Result<SnipOutcome> {
    let unchanged = |has_nonempty_output: bool| SnipOutcome {
        body: body.to_vec(),
        snipped: None,
        extra_saved: 0,
        clear_render: false,
        has_nonempty_output,
    };
    let Some(generic) = unique(body, 140, 2)? else {
        return Ok(unchanged(false));
    };
    let Some(result) = unique(&generic, 2, 2)? else {
        return Ok(unchanged(false));
    };
    let (opt_id, tool_name, input) = tool_call_meta(md, body, &generic)?;
    let call_id = opt_id.unwrap_or_else(|| format!("step_{step_idx}"));

    let mut output_bytes: Option<&[u8]> = None;
    let mut struct_bytes: Option<&[u8]> = None;
    let mut value_bytes: Option<&[u8]> = None;
    let mut render_raw_len = 0usize;
    let mut any_raw_len = 0usize;
    walk(&result, |rf| {
        match (rf.number, rf.wire) {
            (1, 2) => output_bytes = Some(rf.value),
            (3, 2) => render_raw_len += rf.raw.len(),
            (6, 2) => any_raw_len += rf.raw.len(),
            (10, 2) => struct_bytes = Some(rf.value),
            (11, 2) => value_bytes = Some(rf.value),
            _ => {}
        }
        Ok(())
    })?;

    let keep_lifecycle_meta = is_lifecycle_tool(&tool_name);
    // The step body with its result (`140.2`) replaced, and how many bytes that saved.
    let with_result = |result: Vec<u8>| -> Result<(Vec<u8>, u64)> {
        let generic = transform(&generic, |f| Ok((f.number == 2).then(|| result.clone())))?;
        let new_body = transform(body, |f| Ok((f.number == 140).then(|| generic.clone())))?;
        let saved = body.len().saturating_sub(new_body.len()) as u64;
        Ok((new_body, saved))
    };
    let has_nonempty_output = output_bytes.is_some_and(|s| !s.is_empty());
    if let Some(out_slice) = output_bytes.filter(|s| !s.is_empty()) {
        if out_slice.len() > min_size && !out_slice.starts_with(crate::prune::MARKER_PREFIX.as_bytes()) {
            let original = String::from_utf8_lossy(out_slice).into_owned();
            let marker = crate::prune::build_marker(
                &call_id,
                &tool_name,
                &input,
                "text",
                original.len(),
                original.lines().count(),
                new_id,
                drop,
            );
            let mut new_res = Vec::new();
            let mut wrote_out = false;
            walk(&result, |rf| {
                match rf.number {
                    1 => {
                        if !wrote_out {
                            bytes(&mut new_res, 1, marker.as_bytes());
                            wrote_out = true;
                        }
                    }
                    // Clear embedded render_info and duplicate structured mirrors so UI/projection
                    // reads the concise marker rather than re-inflating the snipped body.
                    10 | 11 => {}
                    3 if !keep_lifecycle_meta => {}
                    6 if !keep_lifecycle_meta => {}
                    _ => new_res.extend(rf.raw),
                }
                Ok(())
            })?;
            let (new_body, saved) = with_result(new_res)?;
            return Ok(SnipOutcome {
                body: new_body,
                snipped: Some(SnippedGeneric {
                    call_id,
                    tool_name,
                    input,
                    original,
                    bytes_saved: saved,
                }),
                extra_saved: 0,
                clear_render: !keep_lifecycle_meta,
                has_nonempty_output: true,
            });
        }

        // Even when `140.2.1` text fits within `min_size`, strip oversized duplicate UI `render_info`
        // (`140.2.3`) or `Any` (`140.2.6`) blobs when `140.2.1` is non-empty.
        let strip_render = !keep_lifecycle_meta && render_raw_len > min_size;
        let strip_any = !keep_lifecycle_meta && any_raw_len > min_size;
        if strip_render || strip_any {
            let mut new_res = Vec::new();
            walk(&result, |rf| {
                if (rf.number == 3 && strip_render) || (rf.number == 6 && strip_any) {
                    return Ok(());
                }
                new_res.extend(rf.raw);
                Ok(())
            })?;
            let (new_body, saved) = with_result(new_res)?;
            return Ok(SnipOutcome {
                body: new_body,
                snipped: None,
                extra_saved: saved,
                clear_render: strip_render,
                has_nonempty_output: true,
            });
        }
    } else if let Some((raw, is_struct)) = struct_bytes
        .map(|s| (s, true))
        .or_else(|| value_bytes.map(|s| (s, false)))
    {
        if raw.len() > min_size {
            let decoded = if is_struct {
                decode_struct_json(raw, 0)?
            } else {
                decode_value_json(raw, 0)?
            };
            if let Some(json_val) = decoded {
                let original = serde_json::to_string(&json_val)?;
                if original.len() > min_size {
                    let marker = crate::prune::build_marker(
                        &call_id,
                        &tool_name,
                        &input,
                        "json",
                        original.len(),
                        original.lines().count(),
                        new_id,
                        drop,
                    );
                    let mut new_res = Vec::new();
                    bytes(&mut new_res, 1, marker.as_bytes());
                    walk(&result, |rf| {
                        match rf.number {
                            1 | 10 | 11 => {}
                            3 if !keep_lifecycle_meta => {}
                            6 if !keep_lifecycle_meta => {}
                            _ => new_res.extend(rf.raw),
                        }
                        Ok(())
                    })?;
                    let (new_body, saved) = with_result(new_res)?;
                    return Ok(SnipOutcome {
                        body: new_body,
                        snipped: Some(SnippedGeneric {
                            call_id,
                            tool_name,
                            input,
                            original,
                            bytes_saved: saved,
                        }),
                        extra_saved: 0,
                        clear_render: !keep_lifecycle_meta,
                        has_nonempty_output: true,
                    });
                }
            }
        }
    }

    Ok(unchanged(has_nonempty_output))
}

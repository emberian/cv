# Antigravity support

Owner: Codex. Development spike, 2026-11-14.

The target is faithful discovery, reading, search, live following, tool/event and
affordance extraction, subagent forests, export and resume across Antigravity CLI,
desktop and IDE stores. Static transcript success does not establish native feature
completeness. The adapter uses the shared IR and checked readers; no parallel API or
Antigravity-only command family is needed.

## Implemented in this spike

- Replay the latest record at each step index, in step order. Export append order
  is not conversation order: parallel tools complete out of order and existing
  indices can be revised. Disable incremental message checkpoints for this adapter.
- Keep pending tool identities across interleaved system deliveries.
- Recover full history from contiguous numbered byte chunks when the monolithic
  full export is missing; prefer it over a compact export. Chunks can split JSON
  strings and UTF-8. Reject gaps rather than silently publish incomplete history.
- Read owned SQLite metadata under a pinned snapshot. Updating a title or WAL no
  longer invalidates every lazy text span from an unchanged transcript. Metadata
  dependencies still participate in cache invalidation.
- Recover parent/root lineage and subagent specification from native trajectory
  metadata, independently of the summary catalog. Supplement exported usage with
  native cache-write and reasoning counters when the step timestamp matches.
- Merge native swarm membership with older subagent descriptors. Preserve killed
  or unavailable children as metadata-only lanes instead of erasing their existence.
  `ALIVE` is not a claim that the worker is currently running.
- Recognize action-sensitive swarm spawning/model changes, approval requests and
  board messages. Background task deliveries are job completions, not timers.
- Preserve selected known and future JSONL records under COMPLETE demand.
- Retry changed index sources once. Keep the last committed body when a transient
  failure happens before replacement output begins. Report transient failures in
  the aggregate instead of printing one misleading parse error per deleted worker.

The new `installed-1.5.9-lifecycle-2026-11-14` corpus contains selected harness-written ranges
with free text and argument strings redacted (protocol actions retained).
The label identifies the installed CLI at capture, not an inferred writer version
for historical rows. It preserves duplicate revisions and
parallel completion order. Synthetic tests cover chunk boundary splits, missing
chunks, metadata changes during reads, missing children, swarm-only registries,
native metadata fallback and index disappearance/reconciliation. The original
1.5.6 store remains unchanged.

## Native storage contract

The inspected CLI is 1.5.9 and embeds protobuf descriptors. `conversations/<uuid>.db` contains
plaintext `gemini_coder.Step` payloads, not the encrypted `.pb` format. Its tables
include `steps`, `gen_metadata`, `executor_metadata`, `parent_references`,
`trajectory_metadata_blob` and `battle_mode_infos`.

The full JSONL export retains historical text that SQLite may clear at compaction
(`CLEARED` step status). Switching wholesale to SQLite loses history. A native
reader must reconcile historical logs with native identities and retained payloads.
Export timestamps have only second precision; native metadata has finer precision.
Index plus timestamp alone is insufficient evidence for arbitrary payload merging.

Native fields absent from the exported projection include tool call IDs, original
arguments, thinking signatures, requested/completed interactions, permissions,
media bytes, task details, render information and typed step payloads. Known metadata
counter enrichment is deliberately narrower than claiming native payload fidelity.

The native swarm registry lives at `.system_generated/swarm/members.json`. Member
phase, killed state, desired state and wake mode are distinct. The old
`.system_generated/subagents/<id>.json` registry can coexist with it. Removing a
worker can delete its transcript while leaving both parent membership and a summary
catalog row. Summary catalog presence is not evidence of readable conversation text.

The exported log is a projection the writer does not keep current. It never
receives a cancelled tool step or an upstream ERROR_MESSAGE step, it is re-created
from the resume point when a conversation is resumed after its `brain/<id>` directory
was removed, and a step is not rewritten after export: a backgrounded command stays
`RUNNING` there while the store revises it to `DONE` or `CANCELED`. Reading both
layouts therefore replays every step the export lacks from the store, in step order,
and takes a terminal status from the store for a result whose call ID a verified
planner step issued. The exported body is kept.

A planner step is exported verbatim and compared exactly. Every other step is the
same revision when its native body is one line-aligned block of the exported text
(inside the `<USER_REQUEST>` envelope, under a result's `Created At:` header, inside a
system-message wrapper or checkpoint prose, or as a failure's `error`), at the same
index, type and second. A native-only step is read when the nearest comparable
exported step on each side verifies (one side may have none); otherwise, or when the
store cannot be read, the read reports `unreconciled_history`. A step exported while
it ran, and a request the export decorated, are not comparable: they neither verify
nor reject. Measured on 499 real sessions (2026-11-14): `inferred_tool_identity` on
50 (cleared planner rows keep no call ids), none unreconciled.

A row cleared down to `Step.type` keeps its kind and tool identity
(`missing_payloads`). `GenericStepResult.payload` (`Any`) scalars for ReadFile,
RunCommand, FileEdit, ManageTask, SendMessage, Schedule, ManageSubagents,
InvokeSubagent and SearchWeb reach `ToolResult.details.payload`. A verified exported
step whose linked upload is gone is read from its native row when the store kept the
bytes. `unsupported_native_fields` is per-type accounting (`native/account.rs`): it
fires for a field that is neither read nor listed there as bookkeeping or a second
rendering. `gen_metadata` rows hold whole model requests (12 MiB seen); only the slug
and step indices are read, never during discovery.

Permission interactions live on the tool step (`requested_interaction` 133,
`completed_interaction` 147 with the allow flag) and nowhere in the export. Print
mode cannot ask and cancels the gated step with no interaction recorded.

A child's reply is delivered by the system sender as an idle notice naming the
child. A swarm board wake names a member as sender that is not reliably the poster,
and a worker's log opens with one before its assignment. `members.json` lists the
coordinator itself, and `added_by` is the only record that a worker added a helper:
the helper's native parent is the coordinator.

`agy --conversation <id>` is the installed CLI's resume contract, matching the
existing `cv resume` implementation. A resumed conversation keeps its ID and root in
the store (verified from a native-only resume). No native import/export command was found.
The CLI resumes from its own app data dir (`$JETSKI_APP_DATA_DIR`, else
`~/.gemini/antigravity-cli`): when that root holds no `conversations/<id>.db` or
`.pb`, `cv resume` says so before the command (from the store layout; not verified by
launching the CLI).
The adapter remains read-only; native emission is explicitly unsupported. IR export
is available and is not advertised as an executable native conversation.

## Outstanding work

These are engineering tasks owned by Codex, not permission requests or completed
capabilities. The spike does **not** establish support for every native feature.

| Area | Required work and acceptance condition |
|---|---|
| Native step reader | Stream selected protobuf fields through bounded SQLite cell readers; handle SQLite-only sessions. Reconcile cleared payloads with full logs without losing history or pairing unrelated revisions. |
| Exact tool identity | Preserve native call IDs, original names/arguments and explicit result associations; cover parallel same-name calls and reused indices. Retries and interrupted calls are covered by `1.5.9-interruption`. FIFO inference remains a JSONL fallback. |
| Native payload fidelity | Permission state, stop reasons, task identity and prompt media are read. Checkpoint sections, snapshots and captured requests are read (`checkpoint_details`). Still open: a system message's `source_steps` (step metadata 40, `{conversation_id, step_index}`: the step that caused it), other interaction kinds, the upstream error's status text (only its user-facing message is normalized). Of 91,598 steps in 300 recent conversations (2026-12-21), `source_steps` was the only field reported as `unsupported_native_fields`, in 76 of them; hook results (`pre_tool_hook_results`, metadata 34), raw thinking and a result's data map were in none, so there is nothing real to read them against yet. COMPLETE must preserve unsupported native fields with provenance. |
| Live replacement atomicity | Stage a session replacement until all source guards pass. A rewrite after documents begin currently removes partial output and may remove the old indexed body; it must retain the prior committed revision. |
| Root and format transitions | A log removed after discovery falls back to the surviving store; mirrored roots yield one session; a re-created log is titled from the store's first prompt. Open: a mirror is chosen by export rank alone, never recency; summary-only catalog rows are not listed; empty native databases are listed as empty sessions. |
| Metadata freshness | Use per-session summary revision certificates rather than invalidating every session on the shared summary WAL. Verify title/lineage updates with no transcript write. |
| Swarm semantics | Spawn call IDs, board delivery versus child returns and registry member state are read (`1.5.9-swarm`, `1.5.9-subagents`). Waiting versus working is read live, from the run status and the unfinished steps of the conversation (`antigravity/live.rs`; the registry's `phase` does not say). Still open: a lane status for parked or idle children, renamed members (the CLI has no rename). |
| Native feature corpus | Captured: permissions, cancellation and retry, background tasks, swarm, children, prompt media, manual compaction and native-only resume. Still to capture: skills, modes, questions, writer-cleared rows, audio/video. Add portable/no-SQLite expectations explicitly. |
| Resume and emission | Test root-aware resume for mirrored CLI/desktop/IDE stores. Do not enable native writing until a supported import contract and round-trip tests exist. |

Measurements belong in commit messages, not committed result files. Private
transcripts and extracted application schemas remain outside the repository.

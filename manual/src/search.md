# Search (full-text & exact)

Two ways to find a session from any harness: **full-text** (BM25 over terms, phrases and booleans)
and **exact** (trigram-accelerated literal code substrings).

- **Full-text** is a [tantivy] inverted index: BM25 ranking, fielded filters, phrases, booleans,
  highlighted snippets.
- **Exact** (`--exact`) narrows candidates with a positional 3-gram index (`cv index --exact`) and
  verifies every literal substring match against revision-checked source text.

Both run through `cv index` and `cv search` ([the CLI](cli.md)); the `cv-search` crate is the
library behind them.

## Building the index

The index is a cache; transcripts are the truth. It refreshes itself: a `cv search`, or any cv
hook an agent's harness runs, starts one `cv index` in the background when the last is over two
minutes old, at low priority, on two threads, and never waits for it. A refresh rests ten times
as long as it ran (at most half an hour) before the next. The first builds the index, newest
sessions first; cut short, the next goes on from there. It stops rather than leave less than
20 GiB of the disk free (a twentieth of a small one). `cv index` does the same at once and at full speed:

```sh
cv index              # build/refresh the full-text index
cv index --exact      # also build the trigram accelerator for `cv search --exact`
```

```text
✦ building full-text index…
indexed 412 session(s) → /Users/you/Library/Caches/clustervision/tantivy-2
```

`cv index` is incremental: it reads only new or changed sessions and reaps vanished ones.
`--rebuild` rereads every session. A failed replacement keeps that session's previously indexed
history available for retry. Incomplete discovery never prunes unseen history. What the index
covers is recorded inside it, so losing the catalog costs no reread. A cv that lays the index out
differently builds its own directory and leaves the other; delete the one you no longer use.
`--if-changed` skips the pass when a stat-only probe shows no session drift.
Every session's sub-agents and workflow agents are indexed with it ([how they show](#sub-agents)).

A session that cannot be read (changed twice during the pass, or a failed read) keeps its last
committed searchable revision, if any; `cv index` warns with the count and exits 0. The next pass
tries it again, unless cv itself failed on it: then once it changes, or with a newer cv or `--rebuild`. `--json` lists each with its reason;
`--strict` exits 1. A persisted tool output it cannot open is dropped with a note; the session is
still indexed.

### What gets indexed

All of a session's text: title, message text and thinking, tool names and JSON inputs, tool
results and file paths, ranked as one session; plus `id`, `harness`, `cwd` (tokenized, so path
fragments match), `title` and timestamps. A word of up to 128 characters is kept whole, so a commit id or a digest is found;
the short form of a commit id (7 to 12 digits) finds the whole one and the other way round.

The text has two parts. The **exchange** is what the person asked, what the model replied and
ran, what came back, and what sub-agents were handed and returned. The **context** is the
injected instruction files (`CLAUDE.md`, `AGENTS.md`), system prompts, skill bodies, hook output,
notices and compaction summaries. Queries match the exchange by default; `--kind context` or
`--kind all` match the rest. A turn a fork copied (a Claude `--fork-session` copy) matches only in
its source.

### Where the index lives

Under `$CLUSTERVISION_CACHE` when set, else `$CLUSTERVISION_HOME` when explicitly set, else the
platform cache directory (`~/Library/Caches/clustervision/` on macOS, `$XDG_CACHE_HOME/clustervision/`
or `~/.cache/clustervision/` on Linux) alongside `catalog.db`:

| Index            | Subdirectory                          |
| ---------------- | ------------------------------------- |
| Full-text        | `<cache-dir>/tantivy-2/`              |
| Trigram exact    | `<cache-dir>/trigram/`                |

## Full-text search

```sh
cv search "tantivy bm25"
cv search "kubernetes" --harness claude --limit 50
```

```text
claude    a1f3c2d9  2026-05-21  Rust tantivy index
          … We built a full text search engine with <b>tantivy</b> and BM25 scoring.
```

Bare terms search the title, the exchange and cwd, and all must match. tantivy syntax works:

- **Fielded filters**: `harness:claude foo`.
- **Phrases**: `"formal verification"`.
- **Booleans**: `lean AND proof`, `rust OR zig`.

A query that is not valid syntax is read as words where its punctuation is prose or code
(`can't`, `argv[0]`, `std::io::Error`, `--flag`). An unclosed quote or parenthesis, or an operator with
nothing beside it, is an error.

`--limit` caps rows (default **20**); `--harness` filters before ranking, in both modes.

### Sub-agents

A session and its sub-agents are one hit, ranked by the best match among them. The row names the
transcript that match is in and counts the other sub-agents that match:

```text
claude    7c1e04b2  2026-05-21  Port the tokenizer   ⤷ sub-agent of a1f3c2d9, 4 more match
```

`--all` gives every sub-agent a row of its own. `N of M matches` counts sessions; with `--all`,
sessions and sub-agents. In `--json`, `more_agents` is the count and `agent_id` and `parent_id`
name the sub-agent and its session. `--exact` groups the same way; `--scan` reads no sub-agents.

### How `cv search` resolves

`cv search` answers from the index and never refreshes it itself. For up to 0.8 s it also looks for
sessions grown, rewritten or new since the index read them and reads those live (at most 32 MiB),
ranked by the same BM25 with shared corpus statistics; a small store is so always answered
whole. In a large one looking takes longer than that: the index alone answers, and a line says how
far it covers:

```text
(note: the index is as of 4m ago; anything newer was not searched)
```

`--live-bytes N` looks at every session however long it takes and reads the changed ones, newest
first, up to N bytes of source; a session past that keeps what the index last saw. A grown session
is read from the index's resume mark; others are read whole. `$CV_LIVE_BYTES` (bytes, or `all`)
and then `[search] live_bytes` in [`config.toml`](cli.md#cv-config) set the same for every search.
The footer reports what was read, the budget and where it was set:

```text
(live: read 3 session(s) the index has not seen live (2.1 MiB, 2 from where the index stopped))
```

With `--live-bytes 268435456`:

```text
(live: read 3 session(s) the index has not seen live (2.1 MiB of the 256.0 MiB --live-bytes budget, 2 from where the index stopped))
(note: the index is ~2h behind for 1 session(s) not read live: 1 over the --live-bytes budget (412.0 MiB) — run `cv index`)
```

`--frozen` or `--live-bytes 0` answers from the index alone; with no index, `--frozen` exits
naming `cv index`. An unusable index is always an error. The live read builds its private index
in a temporary directory and removes it, so a read-only home is still searchable. Frozen disables
live suffix ingestion and cache writes; discovery, freshness probes and selected-hit snippet
enrichment can still read source files. Use `--batch` for an indexed snapshot without those reads.
To count which sessions the index trails, a frozen search judges every recorded session against
its source (a stat or more each, and the catalog's rows). `$CV_FROZEN_COVERAGE=index` (or
`[search] frozen_coverage = "index"` in the config) skips that: no session is listed or judged,
and the footer says what the last pass over the index covered, `--frozen: the index alone answered …
the index is as of 23m ago`. `sessions`, the default, keeps the count. `cv pack`'s recall follows the same setting.
A `-q text:`
predicate resolves the same way (all of it); it exits 2 only when a session without an index
could not be read.

`--scan` matches case-insensitive substrings over each session's whole exchange, streamed,
in discovery order, without operators or ranking, and says so on stderr. Invalid query syntax is
an error, never a fallback to scanning. `--kind` cannot be combined with `--scan`.

## Repeated queries over an indexed snapshot

```sh
printf '%s\n' '"retry backoff"' '{"refresh":true,"query":"harness:claude timeout"}' | cv search --batch --limit 10
```

`--batch` opens one full-text reader and accepts one JSON request per line on stdin: a query
string (`"..."`), `{"query": "...", "refresh": true|false}` (`refresh` defaults to `false`), or
`{"refresh": true}` alone to reopen the index in place. Query lines emit
`{"answer": {...}, "setup_micros": N}`, standalone refresh lines emit
`{"refreshed": true, "snapshot_id": "...", "indexed_documents": D, "setup_micros": N}`, and
rejected lines emit `{"error": "...", "snapshot_id": "..."}`. Invalid JSON, empty or unknown-key
objects, invalid query syntax, failed refreshes and input lines larger than 1 MiB return an error
for that request while keeping the prior snapshot active for subsequent requests. Output is never
silently shortened. `--limit` limits returned hits; `total` counts all matching sessions, sub-agents within their session's hit, including
with `--limit 0`. Startup errors (such as a missing index) fail the command.

Batch `hits` use the library `Hit` schema: timestamps are Unix seconds, and there are no
`path`, `message_count` or `size_bytes` fields. Ordinary `--json` emits enriched session rows;
its row schema is not interchangeable with batch hits.

All queries share the command's `--harness`, `--cwd`, `--kind` and `--limit` settings.
Filters use the metadata stored in that snapshot. `-q`, `--scan`, `--exact` and `--live-bytes`
are explicitly unsupported in batch mode. Full-text query syntax remains the same.

This mode does no session discovery, source reads or live snippet enrichment. Hits contain
stored previews and describe the revisions that were indexed; subsequently changed or removed
sources remain represented, and never-indexed sessions are absent. `source_freshness_assessed`
is therefore `false`. Normal `--frozen` still discovers sessions to report stale coverage;
batch deliberately answers a different question: what matches this pinned index snapshot?
Compare matching IDs, totals and scores using identical scope and filters on unchanged sources;
live snippets and freshness disclosures need not match.

Every answer includes a stable, opaque `snapshot_id` for the reader lifetime and
`indexed_documents` (metadata and text chunks, **not** session count). This ID is not a source
revision or commit hash. Commits made while the batch runs remain invisible until a request passes
`"refresh": true`, which atomically reopens the index and starts a new `snapshot_id` (leaving the
previous snapshot usable if reopening fails). Library callers can reuse
`cv_search::PreparedIndex::{open, search, matching_ids, indexed_documents}` and explicitly
`refresh`. Caller-provided ID allowlists are
applied anew on every `search`; a folded child matches its own or its parent's allowed ID.

`work` reports per-query logical work: top-level ranking/count passes, metadata lookup queries,
distinct sessions evaluated for predicates, stored-document reader calls and returned hits.
Source bytes, discovery sessions and live snippet reads are zero for this path. `index_bytes`
is `null` because physical/mapped index I/O is not instrumented; logical reads are not bytes or
page faults. `evaluation_micros` is query wall time. `setup_micros` is the one-time reader-open
cost repeated for reference, not an additional cost paid for each answer.

## Exact substring search (`--exact`)

```sh
cv index --exact
cv search "leep 4" --exact
```

`--exact` intersects positional 3-gram postings (`cv index --exact`) and verifies every candidate
against revision-checked source text, so literal substrings inside identifiers, flags, hashes and
code lines (`sleep 40`, `getattrlistbulk`, `state.db-wal`) match without tokenizer boundaries.
Sessions changed since `cv index --exact` are verified live under the same `--live-bytes` budget
(none under `--frozen`).

### From a session row to the material you wanted

[`cv pack`](pack.md) (formerly `cv recall`) runs BM25 full-text ranking over the index plus the
unindexed live suffix and excerpts each hit into a bundle for a fresh agent:

```sh
cv pack "how did we handle retry backoff"        # a CLAUDE.md-style context bundle
cv pack "auth token refresh" --limit 3
```

Without an index it reads the live suffix (noted on stderr).

## Quick reference

| Command                          | What it does                                        | Limit flag (default) |
| -------------------------------- | --------------------------------------------------- | -------------------- |
| `cv index`                       | Build/refresh the full-text index                   | —                    |
| `cv index --exact`               | Also build the trigram exact-substring accelerator  | —                    |
| `cv index --if-changed`          | Skip the pass when a stat probe shows no drift      | —                    |
| `cv search <query>`              | Full-text search (BM25) of the index            | `--limit` (20), `--live-bytes` |
| `cv search <query> --exact`      | Exact literal substring search (trigram + source verify) | `--limit` (20), `--live-bytes` (all) |
| `cv pack <task>`                 | BM25 recall → relevant spans, as a context bundle   | `--limit` (8)        |

[tantivy]: https://github.com/quickwit-oss/tantivy

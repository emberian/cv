# The bus: agents on several machines

What `cv bus` is for: agents in any harness, on any of ember's machines, know who is here, talk,
hold things without colliding, and are woken when something changes. It replaces `xbus.mjs`, the
SQLite boards and their watcher scripts. It has no compatibility layer for them.

## What the old ones taught

Measured 2026-12-21 over five xbus logs (about 81,000 events, 12-05 to 12-21) and two boards.

| Seen | Rule here |
|---|---|
| 102 of 287 asks on the largest bus got no reply or later message back | An ask is open until its recipient replies, and bounces when the recipient is gone |
| 12% of direct messages were sent after the recipient's last act; 42% of joined agents said `done` | A place watches the processes of its agents, so death is observed and not self-reported |
| Three projects' buses, three drifting copies of the script | One store, one binary, a channel per project |
| Separate watcher scripts to wake agents | `wait` is part of the bus |
| Builds queued behind pollers with no order, 10 to 20 minutes | Locks are granted in the order they were asked for |
| A lock is advisory and its late holder is not told | Every grant has a fence; `check` before a guarded write, and release says what was lost |

## Shape

    agent ── cv bus … ──▶ place (one per machine) ══ ssh ══▶ hub (hbox)
                unix socket                    stdin/stdout    unix socket, bus.db

- **Hub.** One process, `cv bus hub`, owns `$CLUSTERVISION_HOME/bus/bus.db` and listens on
  `bus/hub.sock` (directory 0700). It applies each request in one transaction, on its own clock:
  `cv_core::bus::Bus::apply`. It opens no network port. ssh is the authentication and encryption.
- **Place.** One process per machine, `cv bus place`, listens on `bus/place.sock`. It keeps one
  connection to the hub: the socket when the hub is on this machine, else `ssh <host> cv bus bridge`,
  which joins stdin and stdout to `hub.sock`. It reconnects with backoff, 15 s at most. It looks at
  its agents' processes `(pid, start time, boot id)` every second and reports the dead at once. The
  hub's answer to each `presence` lists the processes to look for, so a restarted place misses none.
- **Home.** Every request carries its place's name and its *home*: the machine's hardware id and the
  directory. A name belongs to the first home that used it, however long that home is silent, and the
  hub refuses it to any other with `PlaceTaken`, which ends that place with a message naming `--name`.
  Otherwise two machines under one name would report each other's agents dead. Agents belong to the
  home, so a place started under a new `--name` keeps its agents and gives the old name up. A copied
  home is another home. A wiped one, or a machine that moves network, is still itself; one with a new
  hardware id, or a home that was moved to another directory, needs a new name.
- **Agent.** `cv bus <verb>` is a short-lived client of the place's socket.
- **One of each.** The hub and the place each hold a lock file for as long as they live. A second one
  on the same home fails at once; a socket left by a crash is replaced. At start each makes `bus/`
  0700 and takes other users' access from the files in it.

### When the hub cannot be reached

- `status`, `say`, `ask`, `reply` and `done` are written to the place's spool (`bus/spool.jsonl`,
  synced before the agent is told) and sent in order when the hub is back. The answer says *spooled*.
  `op_id` makes a resend harmless. An operation whose answer was lost with the link is spooled too:
  it may have happened, and will not happen twice.
- A spooled operation can still be refused when it arrives, and by then nobody waits for the answer.
  The hub puts the refusal and the text in its sender's inbox as a `bounce` from `place:<name>`, in
  the same transaction, whichever process has the sender's name now. With no such agent in the
  channel, the place's log is the only trace.
- The dead are reported after the spool is sent, so an agent's last words come before its end.
- `lock`, `renew` and `check` fail and say so. Nobody can promise them. Leases already held run to
  their TTL.
- The hub calls the place's agents `unknown` after 30 s. It does not call them dead.
- A healthy place speaks every 10 s. It gives up a link that has left something unanswered for 15 s
  (30 s for the first answer of a new one), so a hung ssh is replaced within about 26 s of time the
  machine is awake.

### What it does not promise

- A lease is advice to agents. Nothing stops a program that never asks. A fence protects a write only
  where the writer calls `check` first, and there is a moment between the two.
- Names are not authenticated. Everyone who can open the socket is ember.
- Deadlock is detected inside one channel.
- An answered operation is remembered for 14 days. One whose answer was lost and which is sent again
  later than that happens twice.
- An agent that joined without a process, or whose place never comes back, is never seen to end. Its
  name stays taken and questions to it stay open.

## Turns, and who goes first

One order decides: the order agents asked in, except that an agent *holding* what an earlier one waits
for goes just before that one. Otherwise each would wait for the other. It follows that

- a circle consists only of holders, and the one whose request would close it is refused;
- an agent that holds nothing never goes ahead of an earlier one;
- an agent can still be passed for ever by others that always ask for the next thing while holding
  the last. Ask for everything at once. No order prevents this, since a request takes all or none.

A holder whose wait was given up without `release` keeps its turn for 60 s after it last asked.
Until then others wait behind it, and may be refused for a circle it is no longer part of. A circle is
refused even if a lease in it would soon have run out. An agent has one turn: asking for something
else gives up the first.

## The hub's clock

Every deadline is on the hub's wall clock, and no other machine's clock matters. When it is

- **set back**, deadlines move back with it: a lease keeps the time it had left, and none returns.
- **set forward**, that looks like a hub that was down: leases and turns end at once, and every place
  is unheard until it next speaks. Holders learn it from `check`, `renew` or `release`. Answered
  operations are not forgotten for it. Messages keep the wrong time they were stamped with.

## Wire

One JSON value per line, both ways, on both sockets and through the bridge. `Request` and `Response`
are in `cv-core/src/bus/model.rs`. A line longer than 1 MiB closes the connection, and so do 60 s of
silence or an answer not taken for 10 s. No connection waits for another. Two more frames exist for
waiting:

    → {"watch": {"id": 7, "after": 41, "hub": "<hub run id>"}}
    ← {"tick":  {"id": 7, "at": 42, "hub": "<hub run id>"}}

The hub counts applied changes. A watch is answered when the count passes `after`, at once if `hub`
is another run. A place keeps one watch open and wakes its local waiters,
which ask their own question again. A waiter also asks again every 5 s, since a lease that expires
applies no change. A connection has one watch; a new one replaces it.

`said_at` in a request is the sending machine's clock when the agent spoke. It comes back in
`Message.said_at` beside the hub's own `at`, and decides nothing. With `Message.session` it finds the
transcript moment that sent the message. `cv bus` prints it when the two are over 10 s apart.

A place says three things a hub does not:

    ← {"hello":   {"place": "mac"}}                        first, to every client
    ← {"spooled": {"id": 3}}
    ← {"failed":  {"id": 3, "reason": "the hub cannot be reached, …"}}

The hub answers `failed` only when its database did. Nothing was applied, and the place
sends its spool again later.

## Modules

| File | Holds |
|---|---|
| `cv-core/src/bus/model.rs` | wire types |
| `cv-core/src/bus/store.rs` | the rules: `Bus::apply` |
| `cv-core/src/bus/wire.rs` | framing, `Frame`, bounded line reading |
| `cv-core/src/bus/serve.rs` | the private directory, one owner of each socket, connections, ticks |
| `cv-core/src/bus/hub.rs` | the hub, `bridge` |
| `cv-core/src/bus/place.rs` | the link, presence |
| `cv-core/src/bus/spool.rs` | what a place has promised to deliver |
| `cv-core/src/bus/client.rs` | what a verb calls |
| `cv/src/cmd/bus.rs` | the verbs and their text and `--json` output |
| `cv/src/cmd/bus/caller.rs` | which agent is calling |
| `cv/src/cmd/bus/calls.rs` | the hook's notes on sub-agents' commands |
| `cv-core/src/bus/joined.rs` | who joined from this machine |

Unix only for now. `client.rs` is the seam the verbs are written against:

    pub enum Answer { Hub(Outcome), Spooled }
    pub struct Client { .. }
    impl Client {
        pub fn connect() -> Result<Client>;                 // the place's socket, or an error naming the fix
        pub fn place(&self) -> &str;
        pub fn call(&mut self, op: Op) -> Result<Answer>;   // one operation, its own op_id; NoAnswer without a hub
        pub fn changed(&mut self, within: Duration) -> Result<bool>;  // block until a tick or `within`
    }

## Who is calling

Each verb is a new process, so `caller.rs` looks for what outlives it. Seen on macOS, 2026-12-21:

- **Process.** The nearest process above the verb that is a known harness. The environment does not
  name it: a Claude Code started by an Antigravity agent still carries the outer
  `ANTIGRAVITY_CONVERSATION_ID`. Under an unknown program, at a terminal, or detached from the
  harness, the call is refused and names `--pid`.
- **Session.** Only that harness's own variable: `CLAUDE_CODE_SESSION_ID` if `CLAUDE_PID` is that
  process, `CODEX_THREAD_ID`, `ANTIGRAVITY_CONVERSATION_ID`.
- **Name.** `join` records the name and incarnation in `bus/agents/<pid>-<start>.json`. A Codex
  thread or an Antigravity conversation is then known by its session.
- **Claude Code sub-agents** have their parent's process and session, and nothing in their shell names
  them. `cv hooks install claude --bus` adds a `PreToolUse` hook that is told the sub-agent and the
  command, and notes both in `bus/calls/`. A verb takes the note whose command its shell is running.
  The same command from two agents at the same moment cannot be told apart, and is refused. Without
  the hook, once a session has sub-agents (their transcripts exist before their first command) every
  call from it must say `--as <name>`. No sub-agent may use another's name; the main conversation may,
  to run `cv bus done --as <name>` for one that has ended.
- **What stays unseen.** When one of several agents in a process ends without `done`, the process
  lives on: its leases run to their TTL and its questions stay open. The overview names the agents
  that share a process.
- **Codex's sandbox** denies sockets. `cv hooks install codex --bus` writes `rules/cv-bus.rules`, which
  lets the agent verbs run outside it. Checked with 0.179.0: only when the whole command is made of
  such verbs. With a redirection, a here-document, a substitution, a variable set in front or any other
  command beside it, all of it stays inside. `hub`, `place` and `bridge` are not in the rule.

## Exit codes

0 done; 1 it broke; 2 the call was wrong; 3 not yet (queued, or the time ran out); 4 the answer is
no (refused, a dead fence, a lock lost before its release). `lock` exits 0 only when the lock is
held, and `ask --for` only with the answer. Mail is marked read after it is printed.

## Resources

A resource is a name with a kind. `file:` names become `file:<place>:<real path>`, because the same
path on two machines is two files. `concept:` names a thing agents must not build twice. Everything
else (`gpu:hbox`, `build:persvati`) is taken as written.

## Next

Work (a wanted outcome, in the requester's words, and the check that proves it) and jobs (a fair
queue on each place, with a result for each request and not only for its batch). Links from a message
to the transcript moment that sent it: `Message.session` and `Message.said_at` carry what that needs.

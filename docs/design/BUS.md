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
  which joins stdin and stdout to `hub.sock`. It reconnects with backoff. It checks its agents'
  processes `(pid, start time, boot id)` and reports the dead.
- **Agent.** `cv bus <verb>` is a short-lived client of the place's socket.

### When the hub cannot be reached

- `status`, `say`, `ask`, `reply` and `done` are written to the place's spool (`bus/spool.jsonl`,
  synced before the agent is told) and sent in order when the hub is back. The answer says *spooled*.
  `op_id` makes a resend harmless.
- `lock`, `renew` and `check` fail and say so. Nobody can promise them. Leases already held run to
  their TTL.
- The hub calls the place's agents `unknown` after 30 s. It does not call them dead.

### What it does not promise

- A lease is advice to agents. Nothing stops a program that never asks. A fence protects a write only
  where the writer calls `check` first, and there is a moment between the two.
- Names are not authenticated. Everyone who can open the socket is ember.
- Deadlock is detected inside one channel.

## Wire

One JSON value per line, both ways, on both sockets and through the bridge. `Request` and `Response`
are in `cv-core/src/bus/model.rs`. A line longer than 1 MiB closes the connection. Two more frames
exist for waiting:

    → {"watch": {"id": 7, "after": 41, "hub": "<hub run id>"}}
    ← {"tick":  {"id": 7, "at": 42, "hub": "<hub run id>"}}

The hub counts applied changes. A watch is answered when the count passes `after`, at once if `hub`
is another run, and after 25 s regardless. A place keeps one watch open and wakes its local waiters,
which ask their own question again. A waiter also asks again every 5 s, since a lease that expires
applies no change.

## Modules

| File | Holds |
|---|---|
| `cv-core/src/bus/model.rs` | wire types |
| `cv-core/src/bus/store.rs` | the rules: `Bus::apply` |
| `cv-core/src/bus/wire.rs` | framing, `Frame`, bounded line reading |
| `cv-core/src/bus/hub.rs` | the hub's socket loop, ticks, `bridge` |
| `cv-core/src/bus/place.rs` | the link, spool, presence, local socket |
| `cv-core/src/bus/client.rs` | what a verb calls |
| `cv/src/cmd/bus.rs` | the verbs and their text and `--json` output |

Unix only for now. `client.rs` is the seam the verbs are written against:

    pub enum Answer { Hub(Outcome), Spooled }
    pub struct Client { .. }
    impl Client {
        pub fn connect() -> Result<Client>;                 // the place's socket, or an error naming the fix
        pub fn call(&mut self, op: Op) -> Result<Answer>;   // one operation, its own op_id
        pub fn changed(&mut self, within: Duration) -> Result<bool>;  // block until a tick or `within`
    }

## Resources

A resource is a name. `file:` names are qualified by the client with the place and the repository
root, because the same path on two machines is two files. `concept:` names a thing agents must not
build twice. Everything else (`gpu:hbox`, `build:persvati`) is taken as written.

## Next

Work (a wanted outcome, in the requester's words, and the check that proves it) and jobs (a fair
queue on each place, with a result for each request and not only for its batch). Links from a message
to the transcript moment that sent it: `Message.session` and `Message.at` carry what that needs.

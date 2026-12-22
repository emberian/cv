//! Random histories, run through [`Bus::apply`] and through a slow model written from BUS.md and the
//! wire types, not from `store.rs`. Every answer and every overview must agree, and afterwards everyone
//! still waiting must be served. A failure prints its seed and the shortest history that still fails.
//!
//! `CV_BUS_HISTORIES=200000 CV_BUS_SEED=7 cargo test -p clustervision-core --lib against_model` runs longer.

use super::*;
use std::fmt::Write as _;

const NAMES: [&str; 6] = ["a", "b", "c", "d", "e", "f"];
const RESOURCES: [&str; 5] = ["p", "q", "r", "s", "t"];
const PLACES: [&str; 3] = ["mac", "hbox", "bb2"];
const DAY: i64 = 86_400_000;

/// SplitMix64.
struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn one_in(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
}

/// One step of a history. It names agents and things by number, so any step can be left out and the
/// rest still mean something.
#[derive(Debug, Clone)]
enum Step {
    Join {
        who: usize,
        place: usize,
        session: Option<usize>,
        pid: Option<usize>,
        conversation: usize,
    },
    /// What a place read of its agents' turns: two sets of names. Its other agents are unseen.
    Turns {
        place: usize,
        working: usize,
        stopped: usize,
    },
    Lock {
        who: usize,
        set: usize,
        ttl: i64,
    },
    /// Ask again for whatever this agent is queued for.
    Poll {
        who: usize,
    },
    Release {
        who: usize,
        set: usize,
    },
    Renew {
        who: usize,
        set: usize,
        ttl: i64,
    },
    Check {
        what: usize,
        back: i64,
    },
    Say {
        who: usize,
        to: Option<usize>,
    },
    Ask {
        who: usize,
        to: usize,
    },
    Reply {
        who: usize,
        back: usize,
    },
    Inbox {
        who: usize,
        direct_only: bool,
        limit: u32,
    },
    Ack {
        who: usize,
        back: i64,
        direct_only: bool,
    },
    Done {
        who: usize,
    },
    Dead {
        place: usize,
        pid: usize,
    },
    /// Speak with the handle from before the last join. Spooled words come back when refused.
    Stale {
        who: usize,
        lock: bool,
        spooled: bool,
    },
    /// Send an earlier request again, `op_id` and all.
    Resend {
        back: usize,
    },
    /// A home speaks under a name, perhaps another home's, and declares a process dead.
    Rename {
        home: usize,
        to: usize,
        pid: usize,
    },
    Wait(i64),
    /// Every place is silent, and then one agent is heard, asking another something.
    Outage {
        who: usize,
        to: usize,
    },
    /// The hub's wall clock is set, while no time passes.
    SetClock(i64),
}

fn steps(rng: &mut Rng) -> Vec<Step> {
    // Few names and things make collisions; some histories are only about locks.
    let (agents, things) = (2 + rng.below(5), 2 + rng.below(4));
    let only_locks = rng.one_in(2);
    let mostly_turns = rng.one_in(3);
    let clock_moves = rng.one_in(3);
    // Sub-agents share the process of a main conversation: here the first of each three.
    let family = rng.one_in(2);
    let process_of = |who: usize| if family { who / 3 } else { who };
    let place_of = |who: usize| process_of(who) % PLACES.len();
    let mut out: Vec<Step> = (0..agents)
        .map(|who| Step::Join {
            who,
            place: place_of(who),
            session: Some(process_of(who)),
            pid: Some(process_of(who)),
            conversation: who % 3,
        })
        .collect();
    for _ in 0..10 + rng.below(60) {
        let who = rng.below(agents);
        let set = |rng: &mut Rng| 1 + rng.below((1 << things) - 1);
        let ttl = [5_000, 100_000, MAX_TTL_MS][rng.below(3)];
        let kind = if only_locks {
            rng.below(12)
        } else if mostly_turns && rng.one_in(2) {
            30 + rng.below(6)
        } else {
            rng.below(36)
        };
        out.push(match kind {
            0..=4 => Step::Lock {
                who,
                set: if rng.one_in(2) {
                    1 << rng.below(things)
                } else {
                    set(rng)
                },
                ttl,
            },
            5..=7 => Step::Poll { who },
            8 | 9 => Step::Release {
                who,
                set: if rng.one_in(3) { 0 } else { set(rng) },
            },
            10 => Step::Wait([1, 900, 6_000, 31_000, 61_000, DAY][rng.below(if only_locks { 5 } else { 6 })]),
            11 if clock_moves => Step::SetClock([-3_600_000, -5_000, -1, 7_000, 365 * DAY, -365 * DAY][rng.below(6)]),
            11 => Step::Poll { who },
            12 => Step::Renew {
                who,
                set: if rng.one_in(3) { 0 } else { set(rng) },
                ttl,
            },
            13 | 14 => Step::Join {
                who,
                place: if rng.one_in(3) {
                    rng.below(PLACES.len())
                } else {
                    place_of(who)
                },
                session: (!rng.one_in(4)).then(|| {
                    if rng.one_in(3) {
                        rng.below(agents)
                    } else {
                        process_of(who)
                    }
                }),
                pid: (!rng.one_in(4)).then(|| {
                    if rng.one_in(2) {
                        rng.below(agents * 2)
                    } else {
                        process_of(who)
                    }
                }),
                conversation: if rng.one_in(4) { rng.below(4) } else { who % 3 },
            },
            15 => Step::Say {
                who,
                to: (!rng.one_in(3)).then(|| rng.below(agents)),
            },
            16 | 17 => Step::Ask {
                who,
                to: rng.below(agents),
            },
            18 | 19 => Step::Reply {
                who,
                back: rng.below(3),
            },
            20 => Step::Inbox {
                who,
                direct_only: rng.one_in(2),
                limit: rng.below(4) as u32,
            },
            21 => Step::Ack {
                who,
                back: rng.below(6) as i64 - 1,
                direct_only: rng.one_in(2),
            },
            22 => Step::Done { who },
            23 => Step::Dead {
                place: rng.below(PLACES.len()),
                pid: rng.below(agents * 2),
            },
            24 => Step::Stale {
                who,
                lock: rng.one_in(3),
                spooled: rng.one_in(2),
            },
            25 | 26 => Step::Resend { back: rng.below(12) },
            // Silence, with something asked meanwhile, and then the place is heard again.
            28 => Step::Outage {
                who,
                to: rng.below(agents),
            },
            27 => Step::Rename {
                home: rng.below(PLACES.len()),
                to: rng.below(PLACES.len() + 1),
                pid: rng.below(agents),
            },
            30..=35 => {
                let working = rng.below(1 << agents);
                Step::Turns {
                    place: place_of(who),
                    working,
                    stopped: rng.below(1 << agents) & !working,
                }
            }
            _ => Step::Check {
                what: rng.below(things),
                back: rng.below(2) as i64,
            },
        });
    }
    out
}

// The model. Everything is a list searched from the front, and a deadline is the time that is left.

#[derive(Clone)]
struct MAgent {
    name: String,
    incarnation: i64,
    home: String,
    session: Option<String>,
    process: Option<Process>,
    conversation: Conversation,
    /// `None` while present.
    ended: Option<AgentState>,
    ended_at: Option<i64>,
    /// While present: `Live`, `Stopped` or `Unseen`.
    turn: AgentState,
    direct: i64,
    broadcast: i64,
}
#[derive(Clone)]
struct MLease {
    resource: String,
    holder: String,
    fence: i64,
    left: i64,
}
#[derive(Clone)]
struct MTurn {
    name: String,
    wants: Vec<String>,
    left: i64,
}
#[derive(Clone)]
struct MMessage {
    at: i64,
    kind: MessageKind,
    from: String,
    to: Option<String>,
    re: Option<i64>,
    body: String,
    session: Option<String>,
    said_at: Option<i64>,
    ask: Option<&'static str>,
}
/// Something the hub has made known to somebody.
#[derive(Clone, PartialEq)]
enum Known {
    /// Whoever sent this message knows that its recipient had stopped.
    Stop { seq: i64 },
    /// This waker, by name and incarnation, knows that message `seq` waits for the stopped `agent`.
    Waits {
        agent: String,
        waker: (String, i64),
        seq: i64,
    },
}
#[derive(Clone)]
struct MHome {
    home: String,
    place: String,
    unheard: i64,
}
#[derive(Clone, Default)]
struct Model {
    wall: i64,
    agents: Vec<MAgent>,
    leases: Vec<MLease>,
    fences: Vec<(String, i64)>,
    /// In the order they were asked.
    turns: Vec<MTurn>,
    /// `seq` is the position, from 1.
    messages: Vec<MMessage>,
    answered: Vec<(String, Reply)>,
    homes: Vec<MHome>,
    known: Vec<Known>,
    /// What the request at hand says about its time, and whether somebody waits for its answer.
    said_at: Option<i64>,
    heard: bool,
}

impl Model {
    fn apply(&mut self, request: &Request, wall: i64) -> Outcome {
        let outcome = self.answer(request, wall);
        while self.tell_someone() {}
        outcome
    }

    fn answer(&mut self, request: &Request, wall: i64) -> Outcome {
        self.said_at = request.said_at;
        self.heard = !request.spooled;
        let elapsed = (wall - self.wall).max(0);
        self.wall = wall;
        self.leases.iter_mut().for_each(|l| l.left -= elapsed);
        self.turns.iter_mut().for_each(|t| t.left -= elapsed);
        self.homes.iter_mut().for_each(|h| h.unheard += elapsed);
        self.leases.retain(|l| l.left > 0);
        self.turns.retain(|t| t.left > 0);
        // BUS.md: a name another home has is refused, and changes nothing.
        if self
            .homes
            .iter()
            .any(|h| h.place == request.place && h.home != request.home)
        {
            return Outcome::Refused(Refusal::PlaceTaken {
                place: request.place.clone(),
            });
        }
        // BUS.md: what a place said before a silence is no longer known to be so.
        if self
            .homes
            .iter()
            .any(|h| h.home == request.home && h.unheard > PLACE_SILENT_MS)
        {
            for agent in self.agents.iter_mut().filter(|a| a.home == request.home) {
                agent.turn = AgentState::Unseen;
            }
        }
        self.homes.retain(|h| h.home != request.home);
        for agent in &mut self.agents {
            agent.ended_at = agent.ended_at.map(|at| at.min(wall));
        }
        self.homes.push(MHome {
            home: request.home.clone(),
            place: request.place.clone(),
            unheard: 0,
        });

        let kept = !matches!(
            request.op,
            Op::Inbox { .. } | Op::Check { .. } | Op::Overview { .. } | Op::Presence { .. }
        );
        let earlier = self.answered.iter().find(|(id, _)| *id == request.op_id);
        if let (true, Some((_, reply))) = (kept, earlier) {
            if let Reply::Granted { leases } | Reply::Renewed { leases } = reply {
                let live = |l: &Lease| {
                    self.leases
                        .iter()
                        .any(|m| m.resource == l.resource && m.fence == l.fence)
                };
                let resources: Vec<_> = leases.iter().filter(|l| !live(l)).map(|l| l.resource.clone()).collect();
                if !resources.is_empty() {
                    return Outcome::Refused(Refusal::NotHeld { resources });
                }
            }
            return Outcome::Ok(reply.clone());
        }
        let before = self.clone();
        match self.run(&request.home, &request.op) {
            Ok(reply) => {
                if kept && !matches!(reply, Reply::Queued { .. }) {
                    self.answered.push((request.op_id.clone(), reply.clone()));
                }
                Outcome::Ok(reply)
            }
            Err(refusal) => {
                *self = before;
                let (true, Op::Say { actor, .. }) = (request.spooled, &request.op) else {
                    return Outcome::Refused(refusal);
                };
                let seq = self.find(&actor.name).map(|_| {
                    self.messages.push(MMessage {
                        at: self.wall,
                        kind: MessageKind::Bounce,
                        from: format!("place:{}", request.place),
                        to: Some(actor.name.clone()),
                        re: None,
                        body: String::new(),
                        session: None,
                        said_at: None,
                        ask: None,
                    });
                    self.messages.len() as i64
                });
                let reply = Reply::Bounced { refusal, seq };
                self.answered.push((request.op_id.clone(), reply.clone()));
                Outcome::Ok(reply)
            }
        }
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.agents.iter().position(|a| a.name == name)
    }
    fn home(&self, agent: &MAgent) -> &MHome {
        self.homes.iter().find(|h| h.home == agent.home).unwrap()
    }
    fn state(&self, agent: &MAgent) -> AgentState {
        let unheard = self.home(agent).unheard;
        agent.ended.unwrap_or(if unheard > PLACE_SILENT_MS {
            AgentState::Unknown
        } else {
            agent.turn
        })
    }
    /// Who can resume `name`: the main conversation of its process, if it is a sub-agent that stopped.
    fn waker(&self, name: &str) -> Option<Waker> {
        let me = &self.agents[self.find(name)?];
        let Conversation::Sub(id) = &me.conversation else {
            return None;
        };
        if self.state(me) != AgentState::Stopped {
            return None;
        }
        let mut mains: Vec<&MAgent> = self
            .agents
            .iter()
            .filter(|a| a.conversation == Conversation::Main && a.ended.is_none() && a.home == me.home)
            .filter(|a| a.process.is_some() && a.process == me.process)
            .collect();
        mains.sort_by_key(|a| (a.session != me.session, a.name.clone()));
        let main = mains.first()?;
        Some(Waker {
            name: main.name.clone(),
            state: self.state(main),
            agent: id.clone(),
        })
    }
    /// It works, so what was said of its last stop is over.
    fn works(&mut self, name: &str) {
        self.known
            .retain(|k| !matches!(k, Known::Waits { agent, .. } if agent == name));
    }
    fn hub_writes(&mut self, kind: MessageKind, about: &str, to: &str, re: i64) {
        self.messages.push(MMessage {
            at: self.wall,
            kind,
            from: about.into(),
            to: Some(to.into()),
            re: Some(re),
            body: String::new(),
            session: None,
            said_at: None,
            ask: None,
        });
    }
    /// Direct messages to `name` that it has not dealt with: unread, or a question without its answer.
    fn waiting(&self, name: &str) -> Vec<i64> {
        let read = self.agents[self.find(name).unwrap()].direct;
        (1..=self.messages.len() as i64)
            .filter(|seq| {
                let m = &self.messages[*seq as usize - 1];
                m.to.as_deref() == Some(name) && (m.ask == Some("open") || *seq > read)
            })
            .collect()
    }
    /// BUS.md, *Who is told*: the first thing that is so and that somebody should know and does not.
    fn tell_someone(&mut self) -> bool {
        let open: Vec<(i64, String, String, AgentState)> = (1..=self.messages.len() as i64)
            .filter_map(|seq| {
                let m = &self.messages[seq as usize - 1];
                let to = m.to.clone().filter(|_| m.ask == Some("open"))?;
                let state = self.recipient(&to).unwrap();
                Some((seq, m.from.clone(), to, state))
            })
            .collect();
        for (seq, asker, to, state) in &open {
            if matches!(state, AgentState::Gone | AgentState::Done) {
                self.messages[*seq as usize - 1].ask = Some("bounced");
                self.hub_writes(MessageKind::Bounce, to, asker, *seq);
                return true;
            }
        }
        for (seq, asker, to, state) in &open {
            let stop = Known::Stop { seq: *seq };
            if *state == AgentState::Stopped && !self.known.contains(&stop) {
                self.known.push(stop);
                if let Some(waker) = self.waker(to).filter(|w| w.name == *asker) {
                    self.waker_knows(to, &waker.name, *seq); // The one notice says both.
                }
                self.hub_writes(MessageKind::Notice, to, asker, *seq);
                return true;
            }
        }
        let mut names: Vec<String> = self.agents.iter().map(|a| a.name.clone()).collect();
        names.sort();
        for name in names {
            let Some(waker) = self.waker(&name) else { continue };
            let waiting = self.waiting(&name);
            let who = (
                waker.name.clone(),
                self.agents[self.find(&waker.name).unwrap()].incarnation,
            );
            let knows = |k: &Known| {
                matches!(k, Known::Waits { agent, waker, seq }
                    if *agent == name && *waker == who && waiting.contains(seq))
            };
            if self.known.iter().any(knows) {
                continue;
            }
            let news = waiting.iter().find(|seq| {
                let own = self.messages[**seq as usize - 1].from == waker.name;
                !(own && self.known.contains(&Known::Stop { seq: **seq }))
            });
            if let Some(seq) = news.copied() {
                self.waker_knows(&name, &waker.name, seq);
                self.hub_writes(MessageKind::Notice, &name, &waker.name, seq);
                return true;
            }
        }
        false
    }
    fn waker_knows(&mut self, agent: &str, waker: &str, seq: i64) {
        self.works(agent);
        let incarnation = self.agents[self.find(waker).unwrap()].incarnation;
        self.known.push(Known::Waits {
            agent: agent.into(),
            waker: (waker.into(), incarnation),
            seq,
        });
    }
    /// Not by the rules above but by what they are for: nobody waits for a stopped agent unawares, or
    /// is told of it twice.
    fn nobody_is_left_untold(&self) -> Result<(), String> {
        for (i, m) in self.messages.iter().enumerate().filter(|(_, m)| m.ask.is_some()) {
            let seq = i as i64 + 1;
            let to = m.to.as_deref().unwrap();
            let state = self.recipient(to).unwrap();
            let told = |kind| {
                let by = |t: &&MMessage| t.kind == kind && t.re == Some(seq) && t.to.as_ref() == Some(&m.from);
                self.messages.iter().filter(by).count()
            };
            // A parent hears again of what waits for its child each time the child has worked and stopped.
            let of = |name: &str| &self.agents[self.find(name).unwrap()];
            let parent = of(&m.from).conversation == Conversation::Main && of(&m.from).home == of(to).home;
            let answered = self.known.contains(&Known::Stop { seq });
            if m.ask == Some("open") && matches!(state, AgentState::Gone | AgentState::Done) {
                return Err(format!("#{seq} is open and {to} has ended"));
            }
            if m.ask == Some("open") && state == AgentState::Stopped && told(MessageKind::Notice) == 0 && !answered {
                return Err(format!(
                    "{} was not told that {to} stopped without answering #{seq}",
                    m.from
                ));
            }
            if told(MessageKind::Bounce) > 1 || (told(MessageKind::Notice) > 1 && !parent) {
                return Err(format!("{} was told twice of #{seq}", m.from));
            }
        }
        Ok(())
    }
    fn sent(&mut self, to: Option<&str>, seq: i64, recipient: Option<AgentState>) -> Reply {
        if recipient == Some(AgentState::Stopped) && self.heard {
            self.known.push(Known::Stop { seq });
        }
        let waker = to.and_then(|to| self.waker(to));
        Reply::Sent { seq, recipient, waker }
    }
    fn speaker(&self, actor: &Actor) -> Result<usize, Refusal> {
        let name = actor.name.clone();
        let Some(i) = self.find(&name) else {
            return Err(Refusal::NotJoined { name });
        };
        if self.agents[i].incarnation != actor.incarnation {
            Err(Refusal::Superseded { name })
        } else if self.agents[i].ended == Some(AgentState::Done) {
            Err(Refusal::Finished { name })
        } else {
            Ok(i)
        }
    }
    fn worker(&self, actor: &Actor) -> Result<(), Refusal> {
        let i = self.speaker(actor)?;
        if self.agents[i].ended.is_some() {
            return Err(Refusal::NotJoined {
                name: actor.name.clone(),
            });
        }
        Ok(())
    }
    fn recipient(&self, name: &str) -> Result<AgentState, Refusal> {
        match self.find(name) {
            Some(i) => Ok(self.state(&self.agents[i])),
            None => Err(Refusal::NoSuchRecipient { name: name.into() }),
        }
    }
    fn post(&mut self, i: usize, kind: MessageKind, to: Option<&str>, re: Option<i64>, body: &str) -> i64 {
        self.messages.push(MMessage {
            at: self.wall,
            kind,
            from: self.agents[i].name.clone(),
            to: to.map(Into::into),
            re,
            body: body.into(),
            session: self.agents[i].session.clone(),
            said_at: self.said_at,
            ask: (kind == MessageKind::Ask).then_some("open"),
        });
        self.messages.len() as i64
    }
    fn forget_claims(&mut self, name: &str) {
        self.leases.retain(|l| l.holder != name);
        self.turns.retain(|t| t.name != name);
    }
    fn depart(&mut self, i: usize, state: AgentState) {
        self.agents[i].ended = Some(state);
        self.agents[i].ended_at = self.agents[i].ended_at.or(Some(self.wall));
        let name = self.agents[i].name.clone();
        self.forget_claims(&name);
    }
    /// Unread by `agent`. One's own broadcasts are not news, but a note to oneself is mail.
    fn unread(&self, agent: &MAgent, direct_only: bool) -> Vec<i64> {
        (1..=self.messages.len() as i64)
            .filter(|seq| {
                let m = &self.messages[*seq as usize - 1];
                match &m.to {
                    Some(to) => *to == agent.name && *seq > agent.direct,
                    None => !direct_only && m.from != agent.name && *seq > agent.broadcast,
                }
            })
            .collect()
    }
    fn lease(&self, resource: &str) -> Option<&MLease> {
        self.leases.iter().find(|l| l.resource == resource)
    }
    fn shown(&self, resources: &[String]) -> Vec<Lease> {
        resources
            .iter()
            .map(|r| {
                let l = self.lease(r).unwrap();
                Lease {
                    resource: l.resource.clone(),
                    holder: l.holder.clone(),
                    fence: l.fence,
                    expires_at: self.wall + l.left,
                    intent: None,
                }
            })
            .collect()
    }
    fn needs(&self, turn: &MTurn) -> Vec<String> {
        let mine = |r: &String| self.lease(r).is_some_and(|l| l.holder == turn.name);
        turn.wants.iter().filter(|r| !mine(r)).cloned().collect()
    }
    fn waits_for_holder(&self, turn: &MTurn, holder: &str) -> bool {
        self.needs(turn)
            .iter()
            .any(|r| self.lease(r).is_some_and(|l| l.holder == holder))
    }
    /// BUS.md: served in the order asked, except that an agent holding what an earlier one waits
    /// for is served as though it had asked just before it. Done here by moving them, one at a time.
    fn serving_order(&self) -> Vec<&MTurn> {
        let mut order: Vec<&MTurn> = self.turns.iter().collect();
        'again: loop {
            for i in 0..order.len() {
                for j in i + 1..order.len() {
                    if self.waits_for_holder(order[i], &order[j].name) {
                        let holder = order.remove(j);
                        order.insert(i, holder);
                        continue 'again;
                    }
                }
            }
            return order;
        }
    }
    /// Everyone `name` waits for through holders alone.
    fn reached(&self, name: &str) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        let mut from = vec![name.to_owned()];
        while let Some(at) = from.pop() {
            for turn in self.turns.iter().filter(|t| t.name == at) {
                for r in self.needs(turn) {
                    if let Some(l) = self.lease(&r) {
                        if found.insert(l.holder.clone()) {
                            from.push(l.holder.clone());
                        }
                    }
                }
            }
        }
        found
    }

    fn lock(&mut self, me: &str, resources: &[String], ttl: i64) -> Result<Reply, Refusal> {
        let wants: Vec<String> = resources.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect();
        match self.turns.iter_mut().find(|t| t.name == me && t.wants == wants) {
            Some(turn) => turn.left = QUEUE_KEEP_MS,
            None => {
                self.turns.retain(|t| t.name != me);
                self.turns.push(MTurn {
                    name: me.into(),
                    wants: wants.clone(),
                    left: QUEUE_KEEP_MS,
                });
            }
        }
        if self.reached(me).contains(me) {
            // The names are checked by the caller: any circle will do.
            return Err(Refusal::Deadlock { with: vec![] });
        }
        let mine = self.turns.iter().find(|t| t.name == me).unwrap();
        let needs = self.needs(mine);
        let mut behind: Vec<Blocker> = Vec::new();
        for r in &needs {
            if let Some(l) = self.lease(r) {
                behind.push(blocker(r, &l.holder, true));
            }
        }
        for other in self.serving_order() {
            if other.name == me {
                break;
            }
            for r in self.needs(other) {
                if needs.contains(&r) {
                    behind.push(blocker(&r, &other.name, false));
                }
            }
        }
        if !behind.is_empty() {
            behind.sort_by(|a, b| (!a.holds, &a.resource, &a.name).cmp(&(!b.holds, &b.resource, &b.name)));
            return Ok(Reply::Queued { behind });
        }
        self.turns.retain(|t| t.name != me);
        for r in &wants {
            if let Some(l) = self.leases.iter_mut().find(|l| l.resource == *r) {
                l.left = l.left.max(ttl);
                continue;
            }
            if !self.fences.iter().any(|f| f.0 == *r) {
                self.fences.push((r.clone(), 0));
            }
            let fence = self.fences.iter_mut().find(|f| f.0 == *r).unwrap();
            fence.1 += 1;
            let fence = fence.1;
            self.leases.push(MLease {
                resource: r.clone(),
                holder: me.into(),
                fence,
                left: ttl,
            });
        }
        Ok(Reply::Granted {
            leases: self.shown(&wants),
        })
    }

    fn run(&mut self, home: &str, op: &Op) -> Result<Reply, Refusal> {
        match op {
            Op::Join {
                name,
                session,
                process,
                conversation,
                ..
            } => {
                if session.is_none() && process.is_none() {
                    return Err(invalid("join with a session or a process, so the name has an owner"));
                }
                let now = self.messages.len() as i64;
                let Some(i) = self.find(name) else {
                    self.agents.push(MAgent {
                        name: name.clone(),
                        incarnation: 1,
                        home: home.into(),
                        session: session.clone(),
                        process: process.clone(),
                        ended: None,
                        ended_at: None,
                        conversation: conversation.clone(),
                        turn: AgentState::Live,
                        direct: now,
                        broadcast: now,
                    });
                    return Ok(joined(name, 1, false, 0));
                };
                let old = self.agents[i].clone();
                let same_one = old.conversation == *conversation;
                let same_process = same_one && process.is_some() && old.process == *process && old.home == home;
                let same_session = same_one && session.is_some() && old.session == *session;
                if old.ended.is_none() && !same_process && !same_session {
                    return Err(Refusal::NameTaken {
                        name: name.clone(),
                        session: old.session.clone(),
                        place: self.home(&old).place.clone(),
                    });
                }
                let still_running = old.ended.is_none()
                    && (same_process || (same_session && process.is_none() && old.process.is_none()));
                if !still_running {
                    self.forget_claims(name);
                }
                let agent = &mut self.agents[i];
                agent.incarnation += i64::from(!still_running);
                agent.home = home.into();
                agent.process = process.clone();
                agent.ended = None;
                agent.ended_at = None;
                agent.conversation = conversation.clone();
                agent.turn = AgentState::Live;
                // A successor does not speak in its predecessor's session.
                agent.session = session.clone().or(old.session.filter(|_| same_process));
                let agent = self.agents[i].clone();
                self.works(name);
                let unread = self.unread(&agent, false).len() as i64;
                Ok(joined(name, agent.incarnation, same_process || same_session, unread))
            }
            Op::Say { actor, to, body } => {
                let i = self.speaker(actor)?;
                let recipient = to.as_ref().map(|to| self.recipient(to)).transpose()?;
                let seq = self.post(i, MessageKind::Say, to.as_deref(), None, body);
                Ok(self.sent(to.as_deref(), seq, recipient))
            }
            Op::Ask { actor, to, body } => {
                let i = self.speaker(actor)?;
                if *to == actor.name {
                    return Err(invalid("that is a question to yourself"));
                }
                let state = self.recipient(to)?;
                let seq = self.post(i, MessageKind::Ask, Some(to), None, body);
                Ok(self.sent(Some(to), seq, Some(state)))
            }
            Op::Reply { actor, ask, body } => {
                let i = self.speaker(actor)?;
                let refusal = Refusal::NotYourAsk { ask: *ask };
                let Some(question) = usize::try_from(*ask - 1).ok().and_then(|n| self.messages.get_mut(n)) else {
                    return Err(refusal);
                };
                if question.to.as_ref() != Some(&actor.name) || !matches!(question.ask, Some("open" | "bounced")) {
                    return Err(refusal);
                }
                question.ask = Some("answered");
                let asker = question.from.clone();
                let recipient = Some(self.recipient(&asker)?);
                let seq = self.post(i, MessageKind::Reply, Some(&asker), Some(*ask), body);
                Ok(self.sent(Some(&asker), seq, recipient))
            }
            Op::Inbox {
                actor,
                direct_only,
                limit,
            } => {
                let i = self.speaker(actor)?;
                let unread = self.unread(&self.agents[i], *direct_only);
                let limit = (*limit).max(1) as usize;
                let messages = unread.iter().take(limit).map(|seq| self.message(*seq)).collect();
                Ok(Reply::Inbox {
                    messages,
                    more: unread.len() > limit,
                })
            }
            Op::Ack {
                actor,
                through,
                direct_only,
            } => {
                let i = self.speaker(actor)?;
                let through = (*through).clamp(0, self.messages.len() as i64);
                let agent = &mut self.agents[i];
                agent.direct = agent.direct.max(through);
                if !direct_only {
                    agent.broadcast = agent.broadcast.max(through);
                }
                Ok(Reply::Acked { through })
            }
            Op::Lock {
                actor,
                resources,
                ttl_ms,
                ..
            } => {
                self.worker(actor)?;
                self.lock(&actor.name, resources, *ttl_ms)
            }
            Op::Renew {
                actor,
                resources,
                ttl_ms,
            } => {
                self.worker(actor)?;
                let mut held: Vec<String> = self
                    .leases
                    .iter()
                    .filter(|l| l.holder == actor.name)
                    .map(|l| l.resource.clone())
                    .collect();
                held.sort();
                let wanted = if resources.is_empty() {
                    held.clone()
                } else {
                    resources.clone()
                };
                let ended: Vec<String> = wanted.iter().filter(|r| !held.contains(r)).cloned().collect();
                if !ended.is_empty() {
                    return Err(Refusal::NotHeld { resources: ended });
                }
                for l in self.leases.iter_mut().filter(|l| wanted.contains(&l.resource)) {
                    l.left = l.left.max(*ttl_ms);
                }
                Ok(Reply::Renewed {
                    leases: self.shown(&wanted),
                })
            }
            Op::Release { actor, resources } => {
                self.speaker(actor)?;
                let me = &actor.name;
                let named = |r: &String| resources.is_empty() || resources.contains(r);
                let queued: Vec<String> = self
                    .turns
                    .iter()
                    .filter(|t| t.name == *me)
                    .flat_map(|t| t.wants.clone())
                    .collect();
                let mut ending: Vec<String> = self
                    .leases
                    .iter()
                    .filter(|l| l.holder == *me && named(&l.resource))
                    .map(|l| l.resource.clone())
                    .collect();
                ending.sort();
                self.leases.retain(|l| !(l.holder == *me && named(&l.resource)));
                self.turns.retain(|t| !(t.name == *me && t.wants.iter().any(named)));
                let lost = resources
                    .iter()
                    .filter(|r| !ending.contains(r) && !queued.contains(r))
                    .cloned()
                    .collect();
                Ok(Reply::Released {
                    resources: ending,
                    lost,
                })
            }
            Op::Check { resource, fence, .. } => Ok(Reply::Checked {
                live: self.lease(resource).is_some_and(|l| l.fence == *fence),
            }),
            Op::Presence { dead, turns } => {
                let mut changed = false;
                let mut ending: Vec<usize> = (0..self.agents.len())
                    .filter(|i| {
                        let a = &self.agents[*i];
                        a.ended.is_none() && a.home == home && a.process.as_ref().is_some_and(|p| dead.contains(p))
                    })
                    .collect();
                ending.sort_by_key(|i| self.agents[*i].name.clone());
                for i in ending {
                    changed = true;
                    self.depart(i, AgentState::Gone);
                }
                if let Some(turns) = turns {
                    let mut working = Vec::new();
                    for a in self.agents.iter_mut().filter(|a| a.ended.is_none() && a.home == home) {
                        let is = |x: &Actor| x.name == a.name && x.incarnation == a.incarnation;
                        let turn = if turns.working.iter().any(is) {
                            AgentState::Live
                        } else if turns.stopped.iter().any(is) {
                            AgentState::Stopped
                        } else {
                            AgentState::Unseen
                        };
                        if turn == a.turn {
                            continue;
                        }
                        changed = true;
                        a.turn = turn;
                        if turn == AgentState::Live {
                            working.push(a.name.clone());
                        }
                    }
                    for name in working {
                        self.works(&name);
                    }
                }
                let mut processes: Vec<Process> = Vec::new();
                for a in self.agents.iter().filter(|a| a.ended.is_none() && a.home == home) {
                    processes.extend(a.process.clone().filter(|p| !processes.contains(p)));
                }
                processes.sort_by_key(|p| p.pid);
                Ok(Reply::Present { processes, changed })
            }
            Op::Done { actor, .. } => {
                let i = self.speaker(actor)?;
                for m in self.messages.iter_mut().filter(|m| m.from == actor.name) {
                    m.ask = m.ask.map(|state| if state == "open" { "moot" } else { state });
                }
                self.depart(i, AgentState::Done);
                Ok(Reply::Done)
            }
            Op::Status { .. } | Op::Overview { .. } | Op::Agents { .. } => unreachable!("not part of a history"),
        }
    }

    fn message(&self, seq: i64) -> Message {
        let m = &self.messages[seq as usize - 1];
        Message {
            seq,
            at: m.at,
            kind: m.kind,
            from: m.from.clone(),
            to: m.to.clone(),
            re: m.re,
            body: m.body.clone(),
            session: m.session.clone(),
            said_at: m.said_at,
        }
    }

    /// The parts of an overview a history can change, as text.
    fn overview(&self) -> String {
        let mut agents: Vec<&MAgent> = self.agents.iter().collect();
        agents.sort_by(|a, b| a.name.cmp(&b.name));
        let mut out = String::new();
        let all = agents.len();
        agents.retain(|a| a.ended_at.is_none_or(|at| self.wall - at < DAY));
        let _ = writeln!(out, "hidden {}", all - agents.len());
        for a in agents {
            let unread = self.unread(a, true).len();
            let _ = writeln!(
                out,
                "{} {} {:?} {:?} unread {unread}",
                a.name,
                self.home(a).place,
                self.state(a),
                a.session
            );
        }
        let mut leases: Vec<&MLease> = self.leases.iter().collect();
        leases.sort_by(|a, b| a.resource.cmp(&b.resource));
        for l in leases {
            let waiting: Vec<&str> = self
                .turns
                .iter()
                .filter(|t| t.name != l.holder && t.wants.contains(&l.resource))
                .map(|t| t.name.as_str())
                .collect();
            let _ = writeln!(
                out,
                "{} held by {} #{} until {} waiting {waiting:?}",
                l.resource,
                l.holder,
                l.fence,
                self.wall + l.left
            );
        }
        for (i, m) in self.messages.iter().enumerate().filter(|(_, m)| m.ask == Some("open")) {
            let _ = writeln!(out, "open #{} {} {:?}", i + 1, m.from, m.to);
        }
        out
    }
}

fn blocker(resource: &str, name: &str, holds: bool) -> Blocker {
    Blocker {
        resource: resource.into(),
        name: name.into(),
        holds,
        intent: None,
    }
}
fn joined(name: &str, incarnation: i64, resumed: bool, unread: i64) -> Reply {
    Reply::Joined {
        actor: Actor {
            channel: "c".into(),
            name: name.into(),
            incarnation,
        },
        resumed,
        unread,
    }
}
fn overview_text(o: &Overview) -> String {
    let mut out = format!("hidden {}\n", o.hidden);
    for a in &o.agents {
        let _ = writeln!(
            out,
            "{} {} {:?} {:?} unread {}",
            a.name, a.place, a.state, a.session, a.unread_direct
        );
    }
    for LeaseRow { lease: l, waiting, .. } in &o.leases {
        let _ = writeln!(
            out,
            "{} held by {} #{} until {} waiting {waiting:?}",
            l.resource, l.holder, l.fence, l.expires_at
        );
    }
    for q in &o.open_asks {
        let _ = writeln!(out, "open #{} {} {:?}", q.seq, q.from, Some(&q.to));
    }
    out
}

/// Both sides of one history.
struct Run {
    bus: Bus,
    model: Model,
    wall: i64,
    ops: u64,
    /// The name each home goes by.
    names: Vec<(String, String)>,
    /// Every handle each name was ever given, and the home it is from.
    handles: Vec<Vec<(Actor, String)>>,
    sent: Vec<Request>,
    /// Mark the next request as spooled.
    spooled: bool,
    trace: String,
}

impl Run {
    fn new() -> Self {
        Self {
            bus: Bus::in_memory().unwrap(),
            model: Model::default(),
            wall: 1_700_000_000_000,
            ops: 0,
            names: PLACES.iter().map(|p| (format!("home of {p}"), p.to_string())).collect(),
            handles: vec![Vec::new(); NAMES.len()],
            sent: Vec::new(),
            spooled: false,
            trace: String::new(),
        }
    }

    fn send(&mut self, request: Request) -> Result<Outcome, String> {
        let mut got = self
            .bus
            .apply(&request, self.wall)
            .map_err(|e| format!("fault: {e}"))?
            .outcome;
        let _ = writeln!(
            self.trace,
            "  {} {} {} {:?}\n      -> {got:?}",
            self.wall, request.place, request.op_id, request.op
        );
        let turns_before = self.model.turns.clone();
        let mut expected = self.model.apply(&request, self.wall);
        // The wording of a bounce is the hub's own, and so is the choice of a circle.
        if let Outcome::Ok(Reply::Inbox { messages, .. }) = &mut got {
            for m in messages
                .iter_mut()
                .filter(|m| matches!(m.kind, MessageKind::Bounce | MessageKind::Notice))
            {
                m.body.clear();
            }
        }
        if let Outcome::Ok(Reply::Present { processes, .. }) = &mut got {
            processes.sort_by_key(|p| p.pid);
        }
        if let (
            Outcome::Refused(Refusal::Deadlock { with }),
            Outcome::Refused(Refusal::Deadlock { with: expected }),
            Op::Lock { actor, resources, .. },
        ) = (&got, &mut expected, &request.op)
        {
            self.check_circle(&turns_before, actor, resources, with)?;
            *expected = with.clone();
        }
        if got != expected {
            return Err(format!("the model says {expected:?}"));
        }
        let look = Request {
            v: PROTOCOL,
            id: 0,
            place: "a looker-on".into(),
            home: "elsewhere".into(),
            op_id: "look".into(),
            spooled: false,
            said_at: None,
            op: Op::Overview {
                channel: Some("c".into()),
                ended: false,
            },
        };
        let Outcome::Ok(Reply::Overview(seen)) = self.bus.apply(&look, self.wall).map_err(|e| e.to_string())?.outcome
        else {
            return Err("no overview".into());
        };
        let (seen, expected) = (overview_text(&seen), self.model.overview());
        if seen != expected {
            return Err(format!("the overview is\n{seen}and the model says\n{expected}"));
        }
        self.model.nobody_is_left_untold()?;
        self.sent.push(request);
        Ok(got)
    }

    /// `with` must be a real circle: each waits for something the next one holds.
    fn check_circle(
        &self,
        turns: &[MTurn],
        actor: &Actor,
        resources: &[String],
        with: &[String],
    ) -> Result<(), String> {
        let mut model = self.model.clone();
        model.turns = turns.iter().filter(|t| t.name != actor.name).cloned().collect();
        model.turns.push(MTurn {
            name: actor.name.clone(),
            wants: resources.to_vec(),
            left: 1,
        });
        let mut at = &actor.name;
        for next in with.iter().chain([&actor.name]) {
            let turn = model.turns.iter().find(|t| t.name == *at);
            if !turn.is_some_and(|t| model.waits_for_holder(t, next)) {
                return Err(format!("{at} does not wait for {next}"));
            }
            at = next;
        }
        Ok(())
    }

    fn op(&mut self, home: &str, op: Op) -> Result<Outcome, String> {
        self.ops += 1;
        let spooled = std::mem::take(&mut self.spooled);
        self.send(Request {
            v: PROTOCOL,
            id: 0,
            place: self.called(home),
            home: home.into(),
            op_id: format!("op-{}", self.ops),
            spooled,
            said_at: Some(self.ops as i64),
            op,
        })
    }
    fn called(&self, home: &str) -> String {
        self.names.iter().find(|n| n.0 == home).unwrap().1.clone()
    }
    fn by(&mut self, who: usize, op: impl FnOnce(Actor) -> Op) -> Result<Option<Outcome>, String> {
        let Some((actor, home)) = self.handles[who].last().cloned() else {
            return Ok(None);
        };
        self.op(&home, op(actor)).map(Some)
    }

    fn step(&mut self, step: &Step) -> Result<(), String> {
        let named = |set: usize| -> Vec<String> {
            (0..RESOURCES.len())
                .filter(|i| set & (1 << i) != 0)
                .map(|i| RESOURCES[i].to_owned())
                .collect()
        };
        match *step {
            Step::Join {
                who,
                place,
                session,
                pid,
                conversation,
            } => {
                let op = Op::Join {
                    channel: "c".into(),
                    name: NAMES[who].into(),
                    session: session.map(|s| format!("session-{s}")),
                    process: pid.map(process),
                    goal: None,
                    conversation: match conversation {
                        0 => Conversation::Main,
                        3 => Conversation::Unknown,
                        _ => Conversation::Sub(format!("agent-{who}")),
                    },
                };
                let home = self.names[place].0.clone();
                if let Outcome::Ok(Reply::Joined { actor, .. }) = self.op(&home, op)? {
                    self.handles[who].push((actor, home));
                }
            }
            Step::Turns {
                place,
                working,
                stopped,
            } => {
                let actors = |set: usize| -> Vec<Actor> {
                    let all = self.handles.iter().enumerate();
                    all.filter(|(who, _)| set & (1 << who) != 0)
                        .filter_map(|(_, given)| Some(given.last()?.0.clone()))
                        .collect()
                };
                let turns = Some(Turns {
                    working: actors(working),
                    stopped: actors(stopped),
                });
                let home = self.names[place].0.clone();
                self.op(&home, Op::Presence { dead: vec![], turns })?;
            }
            Step::Lock { who, set, ttl } => {
                self.by(who, |actor| Op::Lock {
                    actor,
                    resources: named(set),
                    ttl_ms: ttl,
                    intent: None,
                })?;
            }
            Step::Poll { who } => {
                self.poll(who)?;
            }
            Step::Release { who, set } => {
                self.by(who, |actor| Op::Release {
                    actor,
                    resources: named(set),
                })?;
            }
            Step::Renew { who, set, ttl } => {
                self.by(who, |actor| Op::Renew {
                    actor,
                    resources: named(set),
                    ttl_ms: ttl,
                })?;
            }
            Step::Check { what, back } => {
                let last = self
                    .model
                    .fences
                    .iter()
                    .find(|f| f.0 == RESOURCES[what])
                    .map_or(0, |f| f.1);
                let home = self.names[0].0.clone();
                self.op(
                    &home,
                    Op::Check {
                        channel: "c".into(),
                        resource: RESOURCES[what].into(),
                        fence: last - back,
                    },
                )?;
            }
            Step::Say { who, to } => {
                let body = format!("say {}", self.ops);
                self.by(who, |actor| Op::Say {
                    actor,
                    to: to.map(|to| NAMES[to].into()),
                    body,
                })?;
            }
            Step::Ask { who, to } => {
                let body = format!("ask {}", self.ops);
                self.by(who, |actor| Op::Ask {
                    actor,
                    to: NAMES[to].into(),
                    body,
                })?;
            }
            Step::Reply { who, back } => {
                // One of the last questions put to this name, whatever became of it.
                let to_me = |m: &MMessage| m.ask.is_some() && m.to.as_deref() == Some(NAMES[who]);
                let asks: Vec<usize> = (0..self.model.messages.len())
                    .filter(|i| to_me(&self.model.messages[*i]))
                    .collect();
                if let Some(ask) = asks.iter().rev().nth(back) {
                    let ask = *ask as i64 + 1;
                    let body = format!("reply {}", self.ops);
                    self.by(who, |actor| Op::Reply { actor, ask, body })?;
                }
            }
            Step::Inbox {
                who,
                direct_only,
                limit,
            } => {
                self.by(who, |actor| Op::Inbox {
                    actor,
                    direct_only,
                    limit,
                })?;
            }
            Step::Ack { who, back, direct_only } => {
                let through = self.model.messages.len() as i64 - back;
                self.by(who, |actor| Op::Ack {
                    actor,
                    through,
                    direct_only,
                })?;
            }
            Step::Done { who } => {
                self.by(who, |actor| Op::Done {
                    actor,
                    summary: "done".into(),
                })?;
            }
            Step::Dead { place, pid } => {
                let home = self.names[place].0.clone();
                self.op(
                    &home,
                    Op::Presence {
                        dead: vec![process(pid)],
                        turns: None,
                    },
                )?;
            }
            Step::Stale { who, lock, spooled } => {
                if let Some((actor, home)) = self.handles[who].iter().rev().nth(1).cloned() {
                    let op = if lock {
                        Op::Lock {
                            actor,
                            resources: vec!["p".into()],
                            ttl_ms: 1_000,
                            intent: None,
                        }
                    } else {
                        Op::Say {
                            actor,
                            to: None,
                            body: "stale".into(),
                        }
                    };
                    self.spooled = spooled;
                    self.op(&home, op)?;
                }
            }
            Step::Resend { back } => {
                if let Some(mut request) = self.sent.iter().rev().nth(back).cloned() {
                    // A place resends under the name it has now.
                    request.place = self.called(&request.home);
                    self.send(request)?;
                }
            }
            Step::Rename { home, to, pid } => {
                let new = PLACES.get(to).copied().unwrap_or("renamed").to_owned();
                let old = std::mem::replace(&mut self.names[home].1, new);
                let id = self.names[home].0.clone();
                let dead = vec![process(pid)];
                if let Outcome::Refused(_) = self.op(&id, Op::Presence { dead, turns: None })? {
                    self.names[home].1 = old;
                }
            }
            Step::Wait(ms) => self.wall += ms,
            Step::Outage { who, to } => {
                self.wall += PLACE_SILENT_MS + 1;
                self.step(&Step::Ask { who, to })?;
            }
            Step::SetClock(by) => self.wall += by,
        }
        Ok(())
    }

    fn poll(&mut self, who: usize) -> Result<Option<Outcome>, String> {
        let Some(turn) = self.model.turns.iter().find(|t| t.name == NAMES[who]).cloned() else {
            return Ok(None);
        };
        self.by(who, |actor| Op::Lock {
            actor,
            resources: turn.wants,
            ttl_ms: MAX_TTL_MS,
            intent: None,
        })
    }

    /// Whoever is not waiting lets go, whoever is waiting keeps asking, and no time passes to
    /// rescue anyone: every round must serve somebody.
    fn drain(&mut self) -> Result<(), String> {
        let _ = writeln!(self.trace, "  -- everyone lets go and keeps asking");
        while !self.model.turns.is_empty() {
            let waiting = self.model.turns.len();
            for (who, name) in NAMES.iter().enumerate() {
                if !self.model.turns.iter().any(|t| t.name == *name) {
                    self.by(who, |actor| Op::Release {
                        actor,
                        resources: vec![],
                    })?;
                }
            }
            for who in (0..NAMES.len()).rev() {
                if let Some(Outcome::Refused(refusal)) = self.poll(who)? {
                    return Err(format!("refused a turn it was given: {refusal}"));
                }
            }
            if self.model.turns.len() == waiting {
                return Err(format!("{waiting} wait for ever"));
            }
        }
        Ok(())
    }
}

impl Run {
    /// Each inbox, whole: what a history never happened to read must agree as well.
    fn read_everything(&mut self) -> Result<(), String> {
        for who in 0..NAMES.len() {
            self.by(who, |actor| Op::Inbox {
                actor,
                direct_only: false,
                limit: 500,
            })?;
        }
        Ok(())
    }
}

fn process(pid: usize) -> Process {
    Process {
        pid: pid as i64,
        started: 7,
        boot: "boot".into(),
    }
}

fn run(steps: &[Step]) -> Result<(), String> {
    let mut run = Run::new();
    let result = steps
        .iter()
        .try_for_each(|step| run.step(step))
        .and_then(|()| run.drain())
        .and_then(|()| run.read_everything());
    result.map_err(|why| format!("{}\n{why}", run.trace))
}

fn shrink(mut steps: Vec<Step>) -> Vec<Step> {
    let mut chunk = steps.len() / 2;
    while chunk > 0 {
        let mut at = 0;
        let mut shorter = false;
        while at < steps.len() {
            let mut fewer = steps.clone();
            fewer.drain(at..(at + chunk).min(steps.len()));
            if run(&fewer).is_err() {
                steps = fewer;
                shorter = true;
            } else {
                at += chunk;
            }
        }
        if !shorter {
            chunk /= 2;
        }
    }
    steps
}

#[test]
fn random_histories_agree_with_the_model_and_everyone_is_served() {
    let number = |name: &str, default: u64| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let first = number("CV_BUS_SEED", 1);
    for seed in first..first + number("CV_BUS_HISTORIES", 200) {
        let steps = steps(&mut Rng(seed));
        if run(&steps).is_err() {
            let short = shrink(steps);
            panic!("seed {seed}, {} steps:\n{}", short.len(), run(&short).unwrap_err());
        }
    }
}

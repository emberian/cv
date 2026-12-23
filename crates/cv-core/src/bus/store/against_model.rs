//! Random histories, run through [`Bus::apply`] and through a slow model written from BUS.md and the
//! wire types, not from `store.rs`. Every answer and every overview must agree, and afterwards everyone
//! still waiting must be served. A failure prints its seed and the shortest history that still fails.
//!
//! `CV_BUS_HISTORIES=200000 CV_BUS_SEED=7 cargo test -p clustervision-core --lib against_model` runs longer.

use super::*;
use std::fmt::Write as _;

/// Two projects that use the same names.
const AGENTS: [(&str, &str); 6] = [("c", "a"), ("d", "a"), ("c", "b"), ("c", "e"), ("d", "b"), ("d", "e")];
/// `file:/x` and `file:mac:/x` are one file for some of the agents.
const RESOURCES: [&str; 5] = ["p", "file:/x", "concept:k", "q", "file:mac:/x"];
/// The names the homes go by at first. The first and the last are on one machine.
const PLACES: [&str; 3] = ["mac", "hbox", "bb2"];
const HOMES: [&str; 3] = ["m1:/one", "m2:/one", "m1:/two"];
const DAY: i64 = 86_400_000;
/// BUS.md: an answer that has not said by then that it arrived counts as lost.
const ON_ITS_WAY: i64 = 10_000;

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
    /// Ask again for a turn this agent was once given: the last, or an earlier one that some wait of
    /// its own never heard the end of.
    Poll {
        who: usize,
        back: usize,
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
        what: usize,
        spooled: bool,
    },
    /// Somebody else speaks as this agent: from another home, or meaning another hub's agent.
    Stranger {
        who: usize,
        place: Option<usize>,
        spooled: bool,
    },
    /// What becomes of the answer to the next thing that is said.
    Next(Fate),
    /// Something is said to one that has stopped, by one whose place hears no answer, and time passes.
    Unheard {
        who: usize,
        to: usize,
        asks: bool,
    },
    /// Each place sends again what it kept, and whoever was slow to say that an answer arrived says so.
    CatchUp,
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

#[derive(Debug, Clone, Copy, Default)]
enum Fate {
    /// It is read, and its reader says so.
    #[default]
    Heard,
    /// It is read, and that is said later or never.
    Slow,
    /// The link broke first. The place has kept what was said.
    Lost,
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
            30 + rng.below(9)
        } else {
            rng.below(39)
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
            5..=7 => Step::Poll {
                who,
                back: if rng.one_in(3) { 1 + rng.below(3) } else { 0 },
            },
            8 | 9 => Step::Release {
                who,
                set: if rng.one_in(3) { 0 } else { set(rng) },
            },
            10 => Step::Wait([1, 900, 6_000, 11_000, 31_000, 61_000, DAY][rng.below(if only_locks { 6 } else { 7 })]),
            11 if clock_moves => Step::SetClock([-3_600_000, -5_000, -1, 7_000, 365 * DAY, -365 * DAY][rng.below(6)]),
            11 => Step::Poll { who, back: 0 },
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
                what: rng.below(3),
                spooled: rng.one_in(2),
            },
            25 | 26 => Step::Resend { back: rng.below(12) },
            29 => Step::Stranger {
                who,
                place: (!rng.one_in(3)).then(|| rng.below(PLACES.len())),
                spooled: rng.one_in(2),
            },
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
            36 => Step::Next(if rng.one_in(2) { Fate::Lost } else { Fate::Slow }),
            37 => Step::CatchUp,
            38 => Step::Unheard {
                who,
                to: rng.below(agents),
                asks: rng.one_in(2),
            },
            _ => Step::Check {
                what: rng.below(things),
                back: rng.below(2) as i64,
            },
        });
    }
    out
}

// The model. Everything is a list searched from the front, and a deadline is the time that is left.

// An agent is known by one string, `<channel>/<name>`, and a thing by what it is: a file on a machine,
// a concept of a channel.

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
    /// What this run found unread begins after this message.
    began: i64,
    /// How many messages there were when it was last seen to work.
    worked: i64,
}
#[derive(Clone)]
struct MLease {
    resource: String,
    holder: String,
    fence: i64,
    left: i64,
}
/// What a turn brought to one run of an agent: things, each under a fence.
#[derive(Clone)]
struct MGrant {
    turn: i64,
    to: (String, i64),
    brought: Vec<(String, i64)>,
}
#[derive(Clone)]
struct MTurn {
    id: i64,
    name: String,
    wants: Vec<String>,
    ttl: i64,
    left: i64,
}
#[derive(Clone)]
struct MMessage {
    channel: String,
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
/// One run of an agent.
type MRun = (String, i64);
/// Something that one run of an agent has been told.
#[derive(Clone)]
struct Known {
    run: MRun,
    fact: Fact,
    /// It was said in an answer, and this much time is left for word that the answer arrived.
    arriving: Option<i64>,
}
#[derive(Clone, PartialEq)]
enum Fact {
    /// The recipient of its question `seq` had stopped.
    Stop { seq: i64 },
    /// The first message it learned of that waits for the stopped `agent`, whom it can resume.
    Waits { agent: String, seq: i64 },
}
impl Known {
    fn stands(&self) -> bool {
        self.arriving.is_none_or(|left| left > 0)
    }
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
    /// The runs whose name somebody else has now, as they ended.
    earlier: Vec<MAgent>,
    leases: Vec<MLease>,
    fences: Vec<(String, i64)>,
    /// In the order they were asked.
    turns: Vec<MTurn>,
    grants: Vec<MGrant>,
    /// How many turns were ever begun.
    begun: i64,
    /// Who once held what, and has not been told that it ran out.
    lapsed: Vec<(String, String)>,
    /// `seq` is the position, from 1.
    messages: Vec<MMessage>,
    answered: Vec<(String, Reply)>,
    /// In the order they were first heard.
    homes: Vec<MHome>,
    known: Vec<Known>,
    /// The question of each notice that went to its asker as such, and which run that was. One to a parent
    /// is another matter: it hears again each time its child has worked and stopped.
    askers_told: Vec<(i64, MRun)>,
    /// This hub's database, and the home the request at hand is from.
    db: String,
    asking: String,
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
        self.asking.clone_from(&request.home);
        self.said_at = request.said_at;
        self.heard = !request.spooled;
        let elapsed = (wall - self.wall).max(0);
        if wall < self.wall {
            self.known.retain(|k| k.arriving.is_none());
        }
        for k in &mut self.known {
            k.arriving = k.arriving.map(|left| left - elapsed);
        }
        self.wall = wall;
        self.leases.iter_mut().for_each(|l| l.left -= elapsed);
        self.turns.iter_mut().for_each(|t| t.left -= elapsed);
        self.homes.iter_mut().for_each(|h| h.unheard += elapsed);
        for l in self.leases.iter().filter(|l| l.left <= 0) {
            self.lapsed.push((l.holder.clone(), l.resource.clone()));
        }
        self.leases.retain(|l| l.left > 0);
        self.turns.retain(|t| t.left > 0);
        // Also when this request is refused: the look that follows each of them tells the hub the time.
        for agent in self.agents.iter_mut().chain(&mut self.earlier) {
            agent.ended_at = agent.ended_at.map(|at| at.min(wall));
        }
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
        let heard = MHome {
            home: request.home.clone(),
            place: request.place.clone(),
            unheard: 0,
        };
        match self.homes.iter_mut().find(|h| h.home == request.home) {
            Some(home) => *home = heard,
            None => self.homes.push(heard),
        }

        let kept = !matches!(
            request.op,
            Op::Inbox { .. }
                | Op::Check { .. }
                | Op::Overview { .. }
                | Op::Presence { .. }
                | Op::Collect { .. }
                | Op::Renew { .. }
        );
        let earlier = self.answered.iter().find(|(id, _)| *id == request.op_id);
        if let (true, Some((_, reply))) = (kept, earlier) {
            // A lock sent again is still the one turn it was given.
            if let (Op::Lock { actor, .. }, Reply::Granted { turn, .. } | Reply::Queued { turn, .. }) =
                (&request.op, reply)
            {
                let turn = *turn;
                return match self.collect(actor, turn) {
                    Ok(reply) => Outcome::Ok(reply),
                    Err(refusal) => Outcome::Refused(refusal),
                };
            }
            return Outcome::Ok(reply.clone());
        }
        let before = self.clone();
        match self.run(&request.home, &request.op) {
            Ok(reply) => {
                if kept {
                    self.answered.push((request.op_id.clone(), reply.clone()));
                }
                Outcome::Ok(reply)
            }
            Err(refusal) => {
                *self = before;
                let Some((actor, _)) = request.op.said().filter(|_| request.spooled) else {
                    return Outcome::Refused(refusal);
                };
                let name = key(actor);
                let stranger = matches!(refusal, Refusal::OtherHub { .. } | Refusal::NotYours { .. });
                let seq = self.find(&name).filter(|_| !stranger).map(|_| {
                    self.messages.push(MMessage {
                        channel: actor.channel.clone(),
                        at: self.wall,
                        kind: MessageKind::Bounce,
                        from: format!("place:{}", request.place),
                        to: Some(name.clone()),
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
            .filter(|a| a.process.is_some() && a.process == me.process && channel(&a.name) == channel(name))
            .collect();
        mains.sort_by_key(|a| (a.session != me.session, a.name.clone()));
        let main = mains.first()?;
        Some(Waker {
            name: short(&main.name),
            state: self.state(main),
            agent: id.clone(),
        })
    }
    /// It works, so what was said of its last stop is over.
    fn works(&mut self, name: &str) {
        self.forget_stop(name);
        let i = self.find(name).unwrap();
        self.agents[i].worked = self.messages.len() as i64;
    }
    fn forget_stop(&mut self, name: &str) {
        self.known
            .retain(|k| !matches!(&k.fact, Fact::Waits { agent, .. } if agent == name));
    }
    fn run_of(&self, name: &str) -> MRun {
        (name.into(), self.agents[self.find(name).unwrap()].incarnation)
    }
    fn hub_writes(&mut self, kind: MessageKind, about: &str, to: &str, re: i64) {
        self.messages.push(MMessage {
            channel: channel(about),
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
            let (run, fact) = (self.run_of(asker), Fact::Stop { seq: *seq });
            let knows = |k: &Known| k.run == run && k.fact == fact && k.stands();
            if *state == AgentState::Stopped && !self.known.iter().any(knows) {
                self.known.push(Known {
                    run: run.clone(),
                    fact,
                    arriving: None,
                });
                if self.waker(to).is_some_and(|w| in_channel_of(to, &w.name) == *asker) {
                    self.learns(to, run.clone(), *seq, None);
                    // The one notice says both.
                }
                self.askers_told.push((*seq, run));
                self.hub_writes(MessageKind::Notice, to, asker, *seq);
                return true;
            }
        }
        let mut names: Vec<String> = self.agents.iter().map(|a| a.name.clone()).collect();
        names.sort();
        for name in names {
            let Some(waker) = self.waker(&name).map(|w| in_channel_of(&name, &w.name)) else {
                continue;
            };
            let run = self.run_of(&waker);
            if self.knows_who_waits(&run, &name) {
                continue;
            }
            if let Some(seq) = self.waiting(&name).first().copied() {
                self.learns(&name, run, seq, None);
                self.hub_writes(MessageKind::Notice, &name, &waker, seq);
                return true;
            }
        }
        false
    }
    fn knows_who_waits(&self, run: &MRun, name: &str) -> bool {
        let waiting = self.waiting(name);
        let is = |fact: &Fact| matches!(fact, Fact::Waits { agent, seq } if agent == name && waiting.contains(seq));
        self.known.iter().any(|k| k.run == *run && is(&k.fact) && k.stands())
    }
    fn learns(&mut self, name: &str, run: MRun, seq: i64, arriving: Option<i64>) {
        self.forget_stop(name);
        let agent = name.into();
        self.known.push(Known {
            run,
            fact: Fact::Waits { agent, seq },
            arriving,
        });
    }
    /// The answer about message `about` has reached the run that sent it.
    fn arrived(&mut self, run: &MRun, about: i64) {
        let of = usize::try_from(about - 1).ok().and_then(|n| self.messages.get(n));
        let Some(to) = of.filter(|m| m.from == run.0).map(|m| m.to.clone()) else {
            return;
        };
        for k in self.known.iter_mut().filter(|k| k.run == *run) {
            let says_so = match &k.fact {
                Fact::Stop { seq } => *seq == about,
                // Whichever answer it was since the first that said so.
                Fact::Waits { agent, seq } => Some(agent) == to.as_ref() && *seq <= about,
            };
            k.arriving = k.arriving.filter(|_| !says_so);
        }
    }
    /// The answer says how the recipient stands. Whether it arrives is another matter.
    fn sent(&mut self, to: Option<&str>, seq: i64, recipient: Option<AgentState>) -> Reply {
        let waker = to.and_then(|to| self.waker(to));
        if let (true, Some(to), Some(AgentState::Stopped)) = (self.heard, to, recipient) {
            let message = &self.messages[seq as usize - 1];
            let (run, asks) = (self.run_of(&message.from), message.ask.is_some());
            if asks {
                self.known.push(Known {
                    run: run.clone(),
                    fact: Fact::Stop { seq },
                    arriving: Some(ON_ITS_WAY),
                });
            }
            let can_resume = waker.as_ref().is_some_and(|w| in_channel_of(to, &w.name) == run.0);
            if can_resume && !self.knows_who_waits(&run, to) {
                self.learns(to, run, seq, Some(ON_ITS_WAY));
            }
        }
        Reply::Sent { seq, recipient, waker }
    }
    fn speaker(&self, actor: &Actor) -> Result<usize, Refusal> {
        let name = actor.name.clone();
        if actor.db != self.db {
            return Err(Refusal::OtherHub { name });
        }
        let Some(i) = self.find(&key(actor)) else {
            return Err(Refusal::NotJoined { name });
        };
        if self.agents[i].incarnation != actor.incarnation {
            Err(Refusal::Superseded { name })
        } else if self.agents[i].home != self.asking {
            Err(Refusal::NotYours { name })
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
            None => Err(Refusal::NoSuchRecipient { name: short(name) }),
        }
    }
    fn post(&mut self, i: usize, kind: MessageKind, to: Option<&str>, re: Option<i64>, body: &str) -> i64 {
        self.messages.push(MMessage {
            channel: channel(&self.agents[i].name),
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
        self.lapsed.retain(|(who, _)| who != name);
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
                    None => {
                        !direct_only
                            && m.channel == channel(&agent.name)
                            && m.from != agent.name
                            && *seq > agent.broadcast
                    }
                }
            })
            .collect()
    }
    fn lease(&self, resource: &str) -> Option<&MLease> {
        self.leases.iter().find(|l| l.resource == resource)
    }
    /// What a name means, said by `home` in `channel`: a thing there is only one of.
    fn thing(&self, home: &str, channel: &str, name: &str) -> Result<String, Refusal> {
        let machine = |home: &str| home.split(':').next().unwrap().to_owned();
        if let Some(path) = name.strip_prefix("file:") {
            let (place, path) = path.split_at(path.find('/').unwrap());
            let on = match place.strip_suffix(':') {
                None => machine(home),
                Some(place) => match self.homes.iter().find(|h| h.place == place) {
                    Some(h) => machine(&h.home),
                    None => return Err(invalid("")),
                },
            };
            return Ok(format!("{on} has {path}"));
        }
        Ok(match name.strip_prefix("concept:") {
            Some(what) => format!("concept:{channel}:{what}"),
            None => name.to_owned(),
        })
    }
    fn things(&self, home: &str, channel: &str, names: &[String]) -> Result<Vec<String>, Refusal> {
        let things: Result<BTreeSet<String>, Refusal> = names.iter().map(|n| self.thing(home, channel, n)).collect();
        Ok(things?.into_iter().collect())
    }
    /// How people read it: a machine goes by its first home's name.
    fn read(&self, thing: &str) -> String {
        match thing.split_once(" has ") {
            None => thing.to_owned(),
            Some((machine, path)) => {
                let of = |h: &&MHome| h.home.starts_with(&format!("{machine}:"));
                format!("file:{}:{path}", self.homes.iter().find(of).unwrap().place)
            }
        }
    }
    fn all_read(&self, things: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut names: Vec<String> = things.into_iter().map(|t| self.read(&t)).collect();
        names.sort();
        names
    }
    fn shown(&self, resources: &[String]) -> Vec<Lease> {
        let mut leases: Vec<Lease> = resources
            .iter()
            .map(|r| {
                let l = self.lease(r).unwrap();
                Lease {
                    resource: self.read(&l.resource),
                    fence: l.fence,
                    expires_at: self.wall + l.left,
                }
            })
            .collect();
        leases.sort_by(|a, b| a.resource.cmp(&b.resource));
        leases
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

    fn lock(&mut self, me: &str, wants: Vec<String>, ttl: i64) -> Result<Reply, Refusal> {
        match self.turns.iter_mut().find(|t| t.name == me && t.wants == wants) {
            Some(turn) => turn.ttl = ttl,
            None => {
                self.turns.retain(|t| t.name != me);
                self.begun += 1;
                self.turns.push(MTurn {
                    id: self.begun,
                    name: me.into(),
                    wants,
                    ttl,
                    left: QUEUE_KEEP_MS,
                });
            }
        }
        if self.reached(me).contains(me) {
            // The names are checked by the caller: any circle will do.
            return Err(Refusal::Deadlock { with: vec![] });
        }
        Ok(self.serve(me))
    }

    /// BUS.md, *Turns*: only a turn that is still there can be asked for, or all that it brought.
    fn collect(&mut self, actor: &Actor, turn: i64) -> Result<Reply, Refusal> {
        self.worker(actor)?;
        let me = key(actor);
        if self.turns.iter().any(|t| t.id == turn && t.name == me) {
            return Ok(self.serve(&me));
        }
        let run = (me, actor.incarnation);
        let Some(grant) = self.grants.iter().find(|g| g.turn == turn && g.to == run) else {
            return Err(Refusal::TurnOver { turn });
        };
        let stands = |(thing, fence): &&(String, i64)| self.lease(thing).is_some_and(|l| l.fence == *fence);
        let ended: Vec<String> = grant
            .brought
            .iter()
            .filter(|b| !stands(b))
            .map(|b| b.0.clone())
            .collect();
        if !ended.is_empty() {
            let resources = self.all_read(ended);
            return Err(Refusal::NotHeld { resources });
        }
        let all: Vec<String> = grant.brought.iter().map(|b| b.0.clone()).collect();
        Ok(Reply::Granted {
            turn,
            leases: self.shown(&all),
        })
    }

    fn serve(&mut self, me: &str) -> Reply {
        let mine = self.turns.iter().find(|t| t.name == me).unwrap().clone();
        let needs = self.needs(&mine);
        let mut behind: Vec<Blocker> = Vec::new();
        for r in &needs {
            if let Some(l) = self.lease(r) {
                behind.push(blocker(&self.read(r), &l.holder, true));
            }
        }
        for other in self.serving_order() {
            if other.name == me {
                break;
            }
            for r in self.needs(other) {
                if needs.contains(&r) {
                    behind.push(blocker(&self.read(&r), &other.name, false));
                }
            }
        }
        if !behind.is_empty() {
            behind.sort_by(|a, b| (!a.holds, &a.resource, &a.who).cmp(&(!b.holds, &b.resource, &b.who)));
            self.turns.iter_mut().find(|t| t.name == me).unwrap().left = QUEUE_KEEP_MS;
            return Reply::Queued {
                turn: mine.id,
                behind,
                more: 0,
            };
        }
        self.turns.retain(|t| t.name != me);
        self.lapsed.retain(|(who, r)| who != me || !mine.wants.contains(r));
        for r in &mine.wants {
            if let Some(l) = self.leases.iter_mut().find(|l| l.resource == *r) {
                l.left = l.left.max(mine.ttl);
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
                left: mine.ttl,
            });
        }
        self.grants.push(MGrant {
            turn: mine.id,
            to: (me.into(), self.agents[self.find(me).unwrap()].incarnation),
            brought: mine
                .wants
                .iter()
                .map(|r| (r.clone(), self.lease(r).unwrap().fence))
                .collect(),
        });
        Reply::Granted {
            turn: mine.id,
            leases: self.shown(&mine.wants),
        }
    }

    fn run(&mut self, home: &str, op: &Op) -> Result<Reply, Refusal> {
        match op {
            Op::Join {
                channel,
                name,
                session,
                process,
                conversation,
                ..
            } => {
                let short = name;
                let name = &format!("{channel}/{name}");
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
                        began: now,
                        worked: now,
                    });
                    return Ok(joined(&self.db, channel, short, 1, false, 0));
                };
                let old = self.agents[i].clone();
                let same_one = old.conversation == *conversation;
                let turns_out = old.conversation == Conversation::Unknown && *conversation == Conversation::Main;
                let same_place = process.is_some() && old.process == *process && old.home == home;
                let same_process = (same_one || turns_out) && same_place;
                let same_session = same_one && session.is_some() && old.session == *session;
                if old.ended.is_none() && !same_process && !same_session {
                    return Err(Refusal::NameTaken {
                        name: short.clone(),
                        session: old.session.clone(),
                        place: self.home(&old).place.clone(),
                    });
                }
                let still_running = old.ended.is_none()
                    && (same_process || (same_session && process.is_none() && old.process.is_none()));
                if !still_running {
                    self.forget_claims(name);
                    self.earlier.push(MAgent {
                        ended: old.ended.or(Some(AgentState::Gone)),
                        ended_at: old.ended_at.or(Some(self.wall)),
                        ..old.clone()
                    });
                }
                let agent = &mut self.agents[i];
                if !still_running {
                    agent.incarnation += 1;
                    agent.began = agent.direct;
                }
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
                Ok(joined(
                    &self.db,
                    channel,
                    short,
                    agent.incarnation,
                    same_process || same_session,
                    unread,
                ))
            }
            Op::Say { actor, to, body } => {
                let i = self.speaker(actor)?;
                let to = to.as_ref().map(|to| format!("{}/{to}", actor.channel));
                let recipient = to.as_ref().map(|to| self.recipient(to)).transpose()?;
                let seq = self.post(i, MessageKind::Say, to.as_deref(), None, body);
                Ok(self.sent(to.as_deref(), seq, recipient))
            }
            Op::Ask { actor, to, body } => {
                let i = self.speaker(actor)?;
                if *to == actor.name {
                    return Err(invalid("that is a question to yourself"));
                }
                let to = &format!("{}/{to}", actor.channel);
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
                if question.to != Some(key(actor)) || !matches!(question.ask, Some("open" | "bounced")) {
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
                heard,
            } => {
                let i = self.speaker(actor)?;
                if let Some(about) = heard {
                    self.arrived(&(key(actor), actor.incarnation), *about);
                }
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
                let wants = self.things(home, &actor.channel, resources)?;
                self.lock(&key(actor), wants, *ttl_ms)
            }
            Op::Collect { actor, turn } => self.collect(actor, *turn),
            Op::Renew {
                actor,
                resources,
                ttl_ms,
            } => {
                self.worker(actor)?;
                let me = key(actor);
                let held = |r: &String| self.lease(r).is_some_and(|l| l.holder == me);
                let wanted: Vec<String> = if resources.is_empty() {
                    let mine = self.leases.iter().map(|l| l.resource.clone());
                    mine.filter(held).collect()
                } else {
                    self.things(home, &actor.channel, resources)?
                };
                let ended: Vec<String> = wanted.iter().filter(|r| !held(r)).cloned().collect();
                if !ended.is_empty() {
                    let resources = self.all_read(ended);
                    return Err(Refusal::NotHeld { resources });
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
                let me = key(actor);
                let things = self.things(home, &actor.channel, resources)?;
                let named = |r: &String| things.is_empty() || things.contains(r);
                let held: Vec<String> = self
                    .leases
                    .iter()
                    .filter(|l| l.holder == me && named(&l.resource))
                    .map(|l| l.resource.clone())
                    .collect();
                let lost: Vec<String> = self
                    .lapsed
                    .iter()
                    .filter(|(who, r)| *who == me && named(r))
                    .map(|(_, r)| r.clone())
                    .collect();
                let wants = |t: &MTurn| t.name == me && t.wants.iter().any(named);
                let turn = self.turns.iter().find(|t| wants(t)).cloned();
                let gave_up = turn.map(|t| t.wants).unwrap_or_default();
                let unheld = things
                    .iter()
                    .filter(|r| !held.contains(r) && !lost.contains(r) && !gave_up.contains(r))
                    .cloned()
                    .collect::<Vec<_>>();
                self.leases.retain(|l| !(l.holder == me && named(&l.resource)));
                self.lapsed.retain(|(who, r)| !(*who == me && named(r)));
                self.turns.retain(|t| !wants(t));
                Ok(Reply::Released {
                    resources: self.all_read(held),
                    gave_up: self.all_read(gave_up),
                    lost: self.all_read(lost),
                    unheld: self.all_read(unheld),
                })
            }
            Op::Check {
                channel,
                resource,
                fence,
            } => {
                let thing = self.thing(home, channel.as_ref().unwrap(), resource)?;
                Ok(Reply::Checked {
                    live: self.lease(&thing).is_some_and(|l| l.fence == *fence),
                })
            }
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
                        let is = |x: &Actor| key(x) == a.name && x.incarnation == a.incarnation;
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
                let machine = |home: &str| home.split(':').next().unwrap().to_owned();
                let here = self.homes.iter().filter(|h| machine(&h.home) == machine(home));
                Ok(Reply::Present {
                    db: self.db.clone(),
                    processes,
                    changed,
                    places: here.map(|h| h.place.clone()).collect(),
                })
            }
            Op::Done { actor, .. } => {
                let is = |a: &&mut MAgent| a.name == key(actor) && a.incarnation == actor.incarnation;
                let cut_off = |a: &&mut MAgent| a.ended == Some(AgentState::Gone) && a.home == home;
                if let Some(run) = self.earlier.iter_mut().filter(is).find(cut_off) {
                    run.ended = Some(AgentState::Done);
                    return Ok(Reply::Done);
                }
                let i = self.speaker(actor)?;
                for m in self.messages.iter_mut().filter(|m| m.from == key(actor)) {
                    m.ask = m.ask.map(|state| if state == "open" { "moot" } else { state });
                }
                self.depart(i, AgentState::Done);
                Ok(Reply::Done)
            }
            Op::Status { .. } | Op::Overview { .. } | Op::Agents { .. } => {
                unreachable!("not part of a history")
            }
        }
    }

    fn message(&self, seq: i64) -> Message {
        let m = &self.messages[seq as usize - 1];
        Message {
            seq,
            at: m.at,
            kind: m.kind,
            from: short(&m.from),
            to: m.to.as_deref().map(short),
            re: m.re,
            body: m.body.clone(),
            session: m.session.clone(),
            said_at: m.said_at,
        }
    }

    /// The parts of an overview a history can change, as text.
    fn overview(&self) -> String {
        let mut agents: Vec<&MAgent> = self.agents.iter().chain(&self.earlier).collect();
        agents.sort_by_key(|a| (a.name.clone(), a.incarnation));
        let mut out = String::new();
        let all = agents.len();
        agents.retain(|a| a.ended_at.is_none_or(|at| self.wall - at < DAY));
        let _ = writeln!(out, "hidden {}", all - agents.len());
        for a in agents {
            let has_name = self
                .agents
                .iter()
                .any(|b| (&b.name, b.incarnation) == (&a.name, a.incarnation));
            let unread = if has_name { self.unread(a, true).len() } else { 0 };
            let _ = writeln!(
                out,
                "{}@{} {} {:?} {:?} unread {unread}",
                a.name,
                a.incarnation,
                self.home(a).place,
                self.state(a),
                a.session
            );
        }
        let mut leases: Vec<&MLease> = self.leases.iter().collect();
        leases.sort_by_key(|l| (channel(&l.holder), self.read(&l.resource)));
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
                self.read(&l.resource),
                l.holder,
                l.fence,
                self.wall + l.left
            );
        }
        for (i, m) in self.messages.iter().enumerate().filter(|(_, m)| m.ask == Some("open")) {
            let _ = writeln!(out, "open #{} {} {:?}", i + 1, m.from, m.to.as_ref());
        }
        out
    }
}

fn key(actor: &Actor) -> String {
    format!("{}/{}", actor.channel, actor.name)
}
fn full(who: &Who) -> String {
    format!("{}/{}", who.channel, who.name)
}
fn channel(key: &str) -> String {
    key.split('/').next().unwrap().to_owned()
}
/// The name alone. What is no agent (`place:mac`) has no channel.
fn short(key: &str) -> String {
    key.split('/').next_back().unwrap().to_owned()
}
fn in_channel_of(key: &str, name: &str) -> String {
    format!("{}/{name}", channel(key))
}
fn blocker(resource: &str, key: &str, holds: bool) -> Blocker {
    Blocker {
        resource: resource.into(),
        who: Who {
            channel: channel(key),
            name: short(key),
        },
        holds,
        intent: None,
    }
}
fn joined(db: &str, channel: &str, name: &str, incarnation: i64, resumed: bool, unread: i64) -> Reply {
    Reply::Joined {
        actor: Actor {
            db: db.into(),
            channel: channel.into(),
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
            "{}/{}@{} {} {:?} {:?} unread {}",
            a.channel, a.name, a.incarnation, a.place, a.state, a.session, a.unread_direct
        );
    }
    for LeaseRow {
        lease: l,
        holder,
        waiting,
        ..
    } in &o.leases
    {
        let waiting: Vec<String> = waiting.iter().map(full).collect();
        let _ = writeln!(
            out,
            "{} held by {} #{} until {} waiting {waiting:?}",
            l.resource,
            full(holder),
            l.fence,
            l.expires_at
        );
    }
    for q in &o.open_asks {
        let (from, to) = (format!("{}/{}", q.channel, q.from), format!("{}/{}", q.channel, q.to));
        let _ = writeln!(out, "open #{} {from} {:?}", q.seq, Some(to));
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
    /// Every turn each agent was ever told it has.
    turns: Vec<Vec<i64>>,
    /// What each turn was asked for, and the first answer that granted it.
    asked: BTreeMap<i64, Vec<String>>,
    granted: BTreeMap<i64, Vec<(String, i64)>>,
    /// Mark the next request as spooled.
    spooled: bool,
    /// What becomes of the next answer to something said.
    fate: Fate,
    /// What the places keep to send again, and the answers nobody has yet said they read.
    kept: Vec<Request>,
    slow: Vec<(Actor, String, i64)>,
    /// The answers that somebody was stopped: to which run, about which message, and when. And of these,
    /// what was read.
    answers: Vec<(MRun, i64, i64)>,
    read: Vec<(MRun, i64)>,
    trace: String,
}

impl Run {
    fn new() -> Self {
        let bus = Bus::in_memory().unwrap();
        let model = Model {
            db: bus.db.clone(),
            ..Model::default()
        };
        Self {
            bus,
            model,
            wall: 1_700_000_000_000,
            ops: 0,
            names: std::iter::zip(HOMES, PLACES)
                .map(|(home, place)| (home.into(), place.into()))
                .collect(),
            handles: vec![Vec::new(); AGENTS.len()],
            turns: vec![Vec::new(); AGENTS.len()],
            asked: BTreeMap::new(),
            granted: BTreeMap::new(),
            sent: Vec::new(),
            spooled: false,
            fate: Fate::Heard,
            kept: Vec::new(),
            slow: Vec::new(),
            answers: Vec::new(),
            read: Vec::new(),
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
        if let (
            Op::Lock { actor, .. } | Op::Collect { actor, .. },
            Outcome::Ok(Reply::Granted { turn, .. } | Reply::Queued { turn, .. }),
        ) = (&request.op, &got)
        {
            let who = AGENTS.iter().position(|a| *a == (&actor.channel, &actor.name)).unwrap();
            if !self.turns[who].contains(turn) {
                self.turns[who].push(*turn);
            }
        }
        if let (Some(actor), false, Outcome::Ok(Reply::Sent { seq, recipient, .. })) =
            (request.op.actor(), request.spooled, &got)
        {
            let first = !self.answers.iter().any(|(_, about, _)| about == seq);
            if first && *recipient == Some(AgentState::Stopped) {
                self.answers.push(((key(actor), actor.incarnation), *seq, self.wall));
            }
        }
        let turns_before = self.model.turns.clone();
        let mut expected = self.model.apply(&request, self.wall);
        if let (
            Outcome::Refused(Refusal::Invalid { reason }),
            Outcome::Refused(Refusal::Invalid { reason: expected }),
        ) = (&got, &mut expected)
        {
            expected.clone_from(reason);
        }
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
            self.check_circle(&turns_before, &request.home, actor, resources, with)?;
            *expected = with.clone();
        }
        if got != expected {
            return Err(format!("the model says {expected:?}"));
        }
        self.a_grant_is_whole(&request, &got)?;
        let look = Request {
            v: PROTOCOL,
            id: 0,
            place: "a looker-on".into(),
            home: "elsewhere".into(),
            op_id: "look".into(),
            spooled: false,
            said_at: None,
            op: Op::Overview {
                channel: None,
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
        self.nobody_is_left_untold()?;
        self.sent.push(request);
        Ok(got)
    }

    /// Not by the model's rules but by what they are for, and only by words that arrived: a run knows what
    /// is in the mail it found or got, and the answers it read. Nobody waits for a stopped agent unawares
    /// for longer than an answer may be on its way, and nobody is told of it twice.
    fn nobody_is_left_untold(&self) -> Result<(), String> {
        let model = &self.model;
        let answered = |run: &MRun, seq: i64| {
            let on_its_way =
                |(to, about, at): &(MRun, i64, i64)| to == run && *about == seq && self.wall - at < ON_ITS_WAY;
            self.read.contains(&(run.clone(), seq)) || self.answers.iter().any(on_its_way)
        };
        // Who wrote each notice to `name` since message `after`, and what it is about.
        let notices = |name: &str, after: i64| -> Vec<(String, i64)> {
            let all = model.messages.iter().enumerate();
            all.filter(|(i, m)| *i as i64 >= after && m.kind == MessageKind::Notice && m.to.as_deref() == Some(name))
                .map(|(_, m)| (m.from.clone(), m.re.unwrap()))
                .collect()
        };
        for (i, m) in model.messages.iter().enumerate().filter(|(_, m)| m.ask.is_some()) {
            let seq = i as i64 + 1;
            let to = m.to.as_deref().unwrap();
            let state = model.recipient(to).unwrap();
            if m.ask == Some("open") && matches!(state, AgentState::Gone | AgentState::Done) {
                return Err(format!("#{seq} is open and {to} has ended"));
            }
            let (asker, began) = (model.run_of(&m.from), model.agents[model.find(&m.from).unwrap()].began);
            let noticed = notices(&m.from, began).iter().any(|(_, re)| *re == seq);
            if m.ask == Some("open") && state == AgentState::Stopped && !noticed && !answered(&asker, seq) {
                return Err(format!(
                    "{asker:?} does not know that {to} stopped without answering #{seq}"
                ));
            }
            let bounces = |b: &&MMessage| b.kind == MessageKind::Bounce && b.re == Some(seq);
            let mut told: Vec<&(i64, MRun)> = model.askers_told.iter().filter(|(of, _)| *of == seq).collect();
            let times = told.len();
            told.sort();
            told.dedup();
            if model.messages.iter().filter(bounces).count() > 1 || told.len() < times {
                return Err(format!("{asker:?} was told twice of #{seq}"));
            }
        }
        for agent in &model.agents {
            let Some(waker) = model
                .waker(&agent.name)
                .filter(|_| !model.waiting(&agent.name).is_empty())
            else {
                continue;
            };
            let run = model.run_of(&in_channel_of(&agent.name, &waker.name));
            let began = model.agents[model.find(&run.0).unwrap()].began;
            let noticed = notices(&run.0, began.max(agent.worked));
            let own = |seq: &i64| {
                let m = &model.messages[*seq as usize - 1];
                m.from == run.0 && m.to.as_ref() == Some(&agent.name) && answered(&run, *seq)
            };
            let since = agent.worked + 1..=model.messages.len() as i64;
            if !noticed.iter().any(|(from, _)| *from == agent.name) && !since.into_iter().any(|seq| own(&seq)) {
                return Err(format!("{run:?} does not know that something waits for {}", agent.name));
            }
        }
        Ok(())
    }

    /// Not by the model's rules but by what a grant is for: whoever is told that a turn has come may act
    /// on all it asked for, and nobody else has had any of it since the turn came.
    fn a_grant_is_whole(&mut self, request: &Request, got: &Outcome) -> Result<(), String> {
        if let (
            Op::Lock { actor, resources, .. },
            Outcome::Ok(Reply::Granted { turn, .. } | Reply::Queued { turn, .. }),
        ) = (&request.op, got)
        {
            // Sent again, it may name a place that goes by another name now.
            if !self.asked.contains_key(turn) {
                let things = self.model.things(&request.home, &actor.channel, resources).unwrap();
                self.asked.insert(*turn, things);
            }
        }
        let Outcome::Ok(Reply::Granted { turn, leases }) = got else {
            return Ok(());
        };
        if leases.len() != self.asked[turn].len() {
            return Err(format!("turn {turn} was for {:?}", self.asked[turn]));
        }
        let mut fences: Vec<(String, i64)> = Vec::new();
        for thing in &self.asked[turn] {
            let name = self.model.read(thing);
            let Some(lease) = leases.iter().find(|l| l.resource == name) else {
                return Err(format!("turn {turn} was for {name} too"));
            };
            fences.push((thing.clone(), lease.fence));
        }
        let first = self.granted.entry(*turn).or_insert_with(|| fences.clone());
        if *first != fences {
            return Err(format!("turn {turn} brought {first:?} at first"));
        }
        Ok(())
    }

    /// `with` must be a real circle: each waits for something the next one holds.
    fn check_circle(
        &self,
        turns: &[MTurn],
        home: &str,
        actor: &Actor,
        resources: &[String],
        with: &[Who],
    ) -> Result<(), String> {
        let mut model = self.model.clone();
        let me = key(actor);
        model.turns = turns.iter().filter(|t| t.name != me).cloned().collect();
        model.turns.push(MTurn {
            id: 0,
            name: me.clone(),
            wants: model.things(home, &actor.channel, resources).unwrap(),
            ttl: 1,
            left: 1,
        });
        let mut at = me.clone();
        for next in with.iter().map(full).chain([me]) {
            let turn = model.turns.iter().find(|t| t.name == at);
            if !turn.is_some_and(|t| model.waits_for_holder(t, &next)) {
                return Err(format!("{at} does not wait for {next}"));
            }
            at = next;
        }
        Ok(())
    }

    fn op(&mut self, home: &str, op: Op) -> Result<Outcome, String> {
        self.ops += 1;
        let spooled = std::mem::take(&mut self.spooled);
        let request = Request {
            v: PROTOCOL,
            id: 0,
            place: self.called(home),
            home: home.into(),
            op_id: format!("op-{}", self.ops),
            spooled,
            said_at: Some(self.ops as i64),
            op,
        };
        let outcome = self.send(request.clone())?;
        if spooled || request.op.said().is_none() {
            return Ok(outcome);
        }
        let actor = request.op.actor().unwrap().clone();
        let fate = std::mem::take(&mut self.fate);
        if let Outcome::Ok(Reply::Sent {
            seq,
            recipient: Some(AgentState::Stopped),
            ..
        }) = outcome
        {
            match fate {
                Fate::Heard => self.says_it_arrived(actor, home, seq)?,
                Fate::Slow => self.slow.push((actor, home.into(), seq)),
                Fate::Lost => {}
            }
        }
        if let Fate::Lost = fate {
            self.kept.push(Request {
                spooled: true,
                ..request
            });
        }
        Ok(outcome)
    }
    fn says_it_arrived(&mut self, actor: Actor, home: &str, seq: i64) -> Result<(), String> {
        self.read.push(((key(&actor), actor.incarnation), seq));
        let ack = Op::Ack {
            actor,
            through: 0,
            direct_only: true,
            heard: Some(seq),
        };
        self.op(home, ack).map(|_| ())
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
                    channel: AGENTS[who].0.into(),
                    name: AGENTS[who].1.into(),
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
            Step::Poll { who, back } => {
                self.poll(who, back)?;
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
                let home = self.names[0].0.clone();
                let thing = self.model.thing(&home, "c", RESOURCES[what]).unwrap_or_default();
                let last = self.model.fences.iter().find(|f| f.0 == thing).map_or(0, |f| f.1);
                self.op(
                    &home,
                    Op::Check {
                        channel: Some("c".into()),
                        resource: RESOURCES[what].into(),
                        fence: last - back,
                    },
                )?;
            }
            Step::Say { who, to } => {
                let body = format!("say {}", self.ops);
                self.by(who, |actor| Op::Say {
                    actor,
                    to: to.map(|to| AGENTS[to].1.into()),
                    body,
                })?;
            }
            Step::Ask { who, to } => {
                let body = format!("ask {}", self.ops);
                self.by(who, |actor| Op::Ask {
                    actor,
                    to: AGENTS[to].1.into(),
                    body,
                })?;
            }
            Step::Reply { who, back } => {
                // One of the last questions put to this name, whatever became of it.
                let to_me = |m: &MMessage| m.ask.is_some() && m.to.as_ref() == Some(&name_of(who));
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
                    heard: None,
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
            Step::Stale { who, what, spooled } => {
                if let Some((actor, home)) = self.handles[who].iter().rev().nth(1).cloned() {
                    let op = if what == 0 {
                        Op::Done {
                            actor,
                            summary: "late".into(),
                        }
                    } else if what == 1 {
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
            Step::Stranger { who, place, spooled } => {
                if let Some((mut actor, mut home)) = self.handles[who].last().cloned() {
                    match place {
                        Some(place) => home.clone_from(&self.names[place].0),
                        None => actor.db = "another".into(),
                    }
                    self.spooled = spooled;
                    let op = Op::Say {
                        actor,
                        to: None,
                        body: "strange".into(),
                    };
                    self.op(&home, op)?;
                }
            }
            Step::Next(fate) => self.fate = fate,
            Step::Unheard { who, to, asks } => {
                // As its own place sees it now, along with the others there.
                if let Some((stopped, home)) = self.handles[to].last().cloned() {
                    let turns = Some(Turns {
                        working: vec![],
                        stopped: vec![stopped],
                    });
                    self.op(&home, Op::Presence { dead: vec![], turns })?;
                }
                self.fate = Fate::Lost;
                self.step(&if asks {
                    Step::Ask { who, to }
                } else {
                    Step::Say { who, to: Some(to) }
                })?;
                self.wall += ON_ITS_WAY;
                self.step(&Step::Check { what: 0, back: 0 })?;
            }
            Step::CatchUp => {
                for mut request in std::mem::take(&mut self.kept) {
                    request.place = self.called(&request.home);
                    self.send(request)?;
                }
                for (actor, home, seq) in std::mem::take(&mut self.slow) {
                    self.says_it_arrived(actor, &home, seq)?;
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

    /// As a real wait does: by the number it was given, whatever became of that turn since.
    fn poll(&mut self, who: usize, back: usize) -> Result<Option<Outcome>, String> {
        let Some(turn) = self.turns[who].iter().rev().nth(back).copied() else {
            return Ok(None);
        };
        self.by(who, |actor| Op::Collect { actor, turn })
    }

    /// Whoever is not waiting lets go, whoever is waiting keeps asking, and no time passes to
    /// rescue anyone: every round must serve somebody.
    fn drain(&mut self) -> Result<(), String> {
        let _ = writeln!(self.trace, "  -- everyone lets go and keeps asking");
        self.step(&Step::Check { what: 0, back: 0 })?; // Both see what time it is.
        while !self.model.turns.is_empty() {
            let waiting = self.model.turns.len();
            let waits = |run: &Self, who| run.model.turns.iter().any(|t| t.name == name_of(who));
            for who in 0..AGENTS.len() {
                if !waits(self, who) {
                    self.by(who, |actor| Op::Release {
                        actor,
                        resources: vec![],
                    })?;
                }
            }
            for who in (0..AGENTS.len()).rev() {
                if !waits(self, who) {
                    continue;
                }
                if let Some(Outcome::Refused(refusal)) = self.poll(who, 0)? {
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
        for who in 0..AGENTS.len() {
            self.by(who, |actor| Op::Inbox {
                actor,
                direct_only: false,
                limit: 500,
            })?;
        }
        Ok(())
    }
}

fn name_of(who: usize) -> String {
    format!("{}/{}", AGENTS[who].0, AGENTS[who].1)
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

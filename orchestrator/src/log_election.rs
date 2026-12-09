//! #225 10d-1b (Δ2 / Δ3, auditor ruling 2026-12-04): who leads the replicated log — Raft-style host terms.
//!
//! LIVENESS ONLY. Nothing of value is gated on these terms: the enclave fences a stale leader by term
//! (D11.2: `begin` refuses a term below the last it saw, -148) and every batch needs the members' quorum
//! (D11.3). What this machine buys is that, normally, exactly one node produces at a time, and that a
//! failed leader is replaced quickly without two nodes fighting.
//!
//! The rules (Raft thesis §3, §4.2.3, §9.6, §3.10):
//! - persisted (term, voted_for), written durably BEFORE any message that depends on it; one vote per term;
//! - a leader needs a majority of the members (itself included): 2 of 3;
//! - the up-to-date rule is over the ENCLAVE head (term, seq): a member votes only for a candidate whose
//!   head is at least its own;
//! - PreVote: a node first asks whether it could win, without raising any term, so a node that was cut
//!   off cannot disrupt a working leader when it comes back;
//! - CheckQuorum: a leader that has not heard from a majority within an election timeout steps down;
//! - a member that has heard from a leader within the minimum election timeout ignores vote requests
//!   (the leader "lease"), unless the request is a leadership transfer;
//! - the election timeout is staggered by the node's configured priority (the tie-break), plus a small
//!   per-node jitter;
//! - transfer (§3.10): the leader sends TimeoutNow to a member; that member starts an election at once,
//!   flagged as a transfer;
//! - any higher term, in any message or from the enclave (STALE_TERM), makes the node a follower in it.
//!
//! Messages travel on the log topic, whose transport accepts only member peers as author AND relay; the
//! author is the signed gossip source, so a message always speaks for the peer that signed it.

use anyhow::{Context, Result};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The enclave head the up-to-date rule compares: (term of the last batch, seq). Lexicographic.
pub type HeadPos = (u64, u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// A (pre)vote request. `term` is the term the candidate would hold (for a prevote, its term + 1).
    Vote {
        term: u64,
        prevote: bool,
        transfer: bool,
        head: HeadPos,
    },
    /// The answer to `to`'s (pre)vote request for `term`.
    Reply {
        term: u64,
        prevote: bool,
        granted: bool,
        to: PeerId,
    },
    /// The leader of `term` is alive.
    Beat { term: u64 },
    /// `to`'s beat was heard; `term` is the sender's term (higher tells a stale leader to step down).
    Ack { term: u64, to: PeerId },
    /// Leadership transfer: `to` should start an election now.
    TimeoutNow { term: u64, to: PeerId },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Follower,
    PreCandidate,
    Candidate,
    Leader,
}

#[derive(Debug, Clone)]
pub struct ElectionCfg {
    pub me: PeerId,
    /// Every member, this node included.
    pub members: Vec<PeerId>,
    /// This node's configured seat (0 = first); never a value from a message.
    pub priority: u32,
    pub beat_every: Duration,
    /// The minimum election timeout (also the lease and the CheckQuorum window).
    pub timeout: Duration,
    /// Extra wait per priority step.
    pub stagger: Duration,
    /// Upper bound of the per-node jitter added to each timeout.
    pub jitter: Duration,
}

impl ElectionCfg {
    pub fn new(me: PeerId, members: Vec<PeerId>, priority: u32) -> Self {
        Self {
            me,
            members,
            priority,
            beat_every: Duration::from_secs(1),
            timeout: Duration::from_secs(5),
            stagger: Duration::from_secs(2),
            jitter: Duration::from_millis(500),
        }
    }

    fn majority(&self) -> usize {
        self.members.len() / 2 + 1
    }
}

/// (term, voted_for), durable. The file is replaced whole: temp sibling, fsync, rename, fsync the dir.
pub trait TermStore: Send {
    fn load(&self) -> Result<(u64, Option<PeerId>)>;
    fn save(&mut self, term: u64, voted_for: Option<PeerId>) -> Result<()>;
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TermFile {
    term: u64,
    voted_for: Option<String>,
}

pub struct FileTermStore {
    path: PathBuf,
}

impl FileTermStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl TermStore for FileTermStore {
    fn load(&self) -> Result<(u64, Option<PeerId>)> {
        let b = match fs::read(&self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, None)),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        anyhow::ensure!(b.len() <= 1024, "{} is too large", self.path.display());
        let f: TermFile = serde_json::from_slice(&b)
            .with_context(|| format!("{} is not a term file", self.path.display()))?;
        let v = match f.voted_for {
            None => None,
            Some(s) => Some(s.parse::<PeerId>().context("voted_for is not a peer id")?),
        };
        Ok((f.term, v))
    }

    fn save(&mut self, term: u64, voted_for: Option<PeerId>) -> Result<()> {
        let bytes = serde_json::to_vec(&TermFile {
            term,
            voted_for: voted_for.map(|p| p.to_string()),
        })?;
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            f.write_all(&bytes)?;
            f.sync_all()
                .with_context(|| format!("syncing {}", tmp.display()))?;
        }
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("renaming into {}", self.path.display()))?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        File::open(dir)
            .and_then(|d| d.sync_all())
            .with_context(|| format!("syncing {}", dir.display()))?;
        Ok(())
    }
}

/// What the node shows of the election.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub role: Role,
    pub term: u64,
    pub leader: Option<String>,
    /// The term store could not be written: this node no longer votes or leads.
    pub store_failed: bool,
}

pub struct Election {
    cfg: ElectionCfg,
    store: Box<dyn TermStore>,
    role: Role,
    term: u64,
    voted_for: Option<PeerId>,
    leader: Option<PeerId>,
    deadline: Instant,
    last_leader_contact: Option<Instant>,
    votes: HashSet<PeerId>,
    /// Leader: when each member last acknowledged a beat of this term.
    acks: HashMap<PeerId, Instant>,
    leader_since: Option<Instant>,
    next_beat: Instant,
    /// The next election is a transfer (TimeoutNow received): skip PreVote, override the lease.
    transfer_pending: bool,
    /// Leader: a transfer is in progress until this instant; it does not produce meanwhile.
    transferring_until: Option<Instant>,
    jitter_state: u64,
    broken: bool,
}

impl Election {
    /// Start as a follower in max(persisted term, the enclave's term). A higher enclave term clears the
    /// vote (it belongs to an older term).
    pub fn new(
        cfg: ElectionCfg,
        mut store: Box<dyn TermStore>,
        enclave_term: u64,
        now: Instant,
    ) -> Result<Self> {
        let (mut term, mut voted_for) = store.load()?;
        if enclave_term > term {
            term = enclave_term;
            voted_for = None;
            store.save(term, voted_for)?;
        }
        let mut seed = 0xcbf2_9ce4_8422_2325u64;
        for b in cfg.me.to_bytes() {
            seed = (seed ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        let mut e = Self {
            cfg,
            store,
            role: Role::Follower,
            term,
            voted_for,
            leader: None,
            deadline: now,
            last_leader_contact: None,
            votes: HashSet::new(),
            acks: HashMap::new(),
            leader_since: None,
            next_beat: now,
            transfer_pending: false,
            transferring_until: None,
            jitter_state: seed | 1,
            broken: false,
        };
        e.reset_deadline(now);
        Ok(e)
    }

    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn term(&self) -> u64 {
        self.term
    }

    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn role(&self) -> Role {
        self.role
    }

    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn leader(&self) -> Option<PeerId> {
        self.leader
    }

    /// True while this node may produce batches in `term()`: it leads, its store works, and it is not
    /// handing leadership over.
    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn producing(&self, now: Instant) -> bool {
        self.role == Role::Leader
            && !self.broken
            && self.transferring_until.is_none_or(|t| now >= t)
    }

    pub fn status(&self) -> Status {
        Status {
            role: self.role,
            term: self.term,
            leader: self.leader.map(|p| p.to_string()),
            store_failed: self.broken,
        }
    }

    fn next_jitter(&mut self) -> Duration {
        // xorshift64: deterministic per node, different across nodes
        let mut x = self.jitter_state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.jitter_state = x;
        let ms = u64::try_from(self.cfg.jitter.as_millis()).unwrap_or(u64::MAX);
        if ms == 0 {
            Duration::ZERO
        } else {
            Duration::from_millis(x % ms)
        }
    }

    fn reset_deadline(&mut self, now: Instant) {
        let stagger = self.cfg.stagger.saturating_mul(self.cfg.priority);
        let j = self.next_jitter();
        self.deadline = now + self.cfg.timeout.saturating_add(stagger).saturating_add(j);
    }

    /// Persist, or stop taking part (no vote, no lead) — a vote that is not durable could be cast twice.
    fn persist(&mut self) -> bool {
        if self.broken {
            return false;
        }
        match self.store.save(self.term, self.voted_for) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!("log election: the term store failed ({e:#}); this node stops voting and leading");
                self.broken = true;
                self.role = Role::Follower;
                false
            }
        }
    }

    fn become_follower(&mut self, term: u64, now: Instant) -> bool {
        if term > self.term {
            self.term = term;
            self.voted_for = None;
            if !self.persist() {
                return false;
            }
        }
        if self.role != Role::Follower {
            tracing::info!(term = self.term, "log election: follower");
        }
        self.role = Role::Follower;
        self.votes.clear();
        self.acks.clear();
        self.leader_since = None;
        self.transferring_until = None;
        if term >= self.term && self.leader.is_some_and(|l| l == self.cfg.me) {
            self.leader = None;
        }
        self.reset_deadline(now);
        true
    }

    fn lease_active(&self, now: Instant) -> bool {
        self.last_leader_contact
            .is_some_and(|t| now.saturating_duration_since(t) < self.cfg.timeout)
    }

    fn is_member(&self, p: &PeerId) -> bool {
        self.cfg.members.contains(p)
    }

    /// A term seen anywhere else (a peer's APPLIED header, the enclave head): a higher one makes this
    /// node a follower in it.
    pub fn observe_term(&mut self, t: u64, now: Instant) {
        if t > self.term {
            self.leader = None;
            self.become_follower(t, now);
        }
    }

    /// Δ3: the enclave refused `begin` with STALE_TERM — it has seen `enclave_term` ≥ ours. Step down into
    /// at least that term; never retry in the old one.
    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn on_stale_term(&mut self, enclave_term: u64, now: Instant) {
        let t = enclave_term.max(self.term);
        self.leader = None;
        self.become_follower(t, now);
    }

    /// Leader: hand leadership to `to` (§3.10). It stops producing at once and resumes only if the
    /// transfer has not happened within one election timeout.
    #[allow(dead_code)] // the producer (10d-1c) drives this
    pub fn transfer(&mut self, to: PeerId, now: Instant) -> Vec<Msg> {
        if self.role != Role::Leader || to == self.cfg.me || !self.is_member(&to) || self.broken {
            return vec![];
        }
        self.transferring_until = Some(now + self.cfg.timeout);
        vec![Msg::TimeoutNow {
            term: self.term,
            to,
        }]
    }

    fn start_prevote(&mut self, head: HeadPos, now: Instant) -> Vec<Msg> {
        self.role = Role::PreCandidate;
        self.leader = None;
        self.votes.clear();
        self.votes.insert(self.cfg.me);
        self.reset_deadline(now);
        tracing::info!(term = self.term + 1, "log election: pre-vote");
        vec![Msg::Vote {
            term: self.term.saturating_add(1),
            prevote: true,
            transfer: false,
            head,
        }]
    }

    fn start_election(&mut self, head: HeadPos, transfer: bool, now: Instant) -> Vec<Msg> {
        self.term = self.term.saturating_add(1);
        self.voted_for = Some(self.cfg.me);
        if !self.persist() {
            return vec![];
        }
        self.role = Role::Candidate;
        self.leader = None;
        self.votes.clear();
        self.votes.insert(self.cfg.me);
        self.reset_deadline(now);
        tracing::info!(term = self.term, transfer, "log election: candidate");
        let mut out = vec![Msg::Vote {
            term: self.term,
            prevote: false,
            transfer,
            head,
        }];
        out.extend(self.maybe_win(now));
        out
    }

    fn maybe_win(&mut self, now: Instant) -> Vec<Msg> {
        match self.role {
            Role::PreCandidate if self.votes.len() >= self.cfg.majority() => {
                // the head is not known here; the caller re-sends with it on the next tick
                vec![]
            }
            Role::Candidate if self.votes.len() >= self.cfg.majority() => {
                self.role = Role::Leader;
                self.leader = Some(self.cfg.me);
                self.leader_since = Some(now);
                self.acks.clear();
                self.transferring_until = None;
                self.next_beat = now + self.cfg.beat_every;
                tracing::info!(term = self.term, "log election: LEADER");
                vec![Msg::Beat { term: self.term }]
            }
            _ => vec![],
        }
    }

    /// Time passes. `head` is the local enclave head; `eligible` is false while this node may not lead
    /// (amnesic, halted, out of XRPL sync): it still votes, it never stands.
    pub fn tick(&mut self, now: Instant, head: HeadPos, eligible: bool) -> Vec<Msg> {
        if self.broken {
            return vec![];
        }
        match self.role {
            Role::Leader => {
                // The loop's `eligible` includes the follower's leadership step-down
                // (Follower::yields_leadership): a leader whose own head batch is uncertified, promised
                // and short of NACKs round after round steps down HERE, so that a member without that
                // batch can lead and build the seq afresh. It still votes; it stands again once its head
                // moves (reinstalled, retired or certified).
                if !eligible {
                    tracing::warn!(
                        term = self.term,
                        "log election: no longer eligible; stepping down"
                    );
                    self.leader = None;
                    self.become_follower(self.term, now);
                    return vec![];
                }
                // CheckQuorum: a majority (this node included) heard within the window.
                if let Some(since) = self.leader_since {
                    if now.saturating_duration_since(since) >= self.cfg.timeout {
                        let fresh = self
                            .acks
                            .values()
                            .filter(|t| now.saturating_duration_since(**t) < self.cfg.timeout)
                            .count();
                        if fresh + 1 < self.cfg.majority() {
                            tracing::warn!(
                                term = self.term,
                                "log election: lost the quorum; stepping down"
                            );
                            self.leader = None;
                            self.become_follower(self.term, now);
                            return vec![];
                        }
                    }
                }
                if self.transferring_until.is_some_and(|t| now >= t) {
                    self.transferring_until = None;
                }
                if now >= self.next_beat {
                    self.next_beat = now + self.cfg.beat_every;
                    return vec![Msg::Beat { term: self.term }];
                }
                vec![]
            }
            Role::PreCandidate if self.votes.len() >= self.cfg.majority() => {
                self.start_election(head, false, now)
            }
            _ => {
                if now < self.deadline {
                    return vec![];
                }
                if !eligible {
                    self.reset_deadline(now);
                    return vec![];
                }
                if std::mem::take(&mut self.transfer_pending) {
                    self.start_election(head, true, now)
                } else {
                    self.start_prevote(head, now)
                }
            }
        }
    }

    /// A message from member `from` (the transport has authenticated it). `head` is the local enclave head.
    pub fn on_msg(
        &mut self,
        from: PeerId,
        m: Msg,
        head: HeadPos,
        eligible: bool,
        now: Instant,
    ) -> Vec<Msg> {
        if self.broken || from == self.cfg.me || !self.is_member(&from) {
            return vec![];
        }
        match m {
            Msg::Vote {
                term,
                prevote,
                transfer,
                head: theirs,
            } => {
                let up_to_date = theirs >= head;
                if prevote {
                    // No state changes. Grant if they could win: a later term, a head at least ours,
                    // and no live leader heard from (unless we lead ourselves — then we refuse).
                    let granted = term > self.term
                        && up_to_date
                        && !self.lease_active(now)
                        && self.role != Role::Leader;
                    return vec![Msg::Reply {
                        term: if granted { term } else { self.term },
                        prevote: true,
                        granted,
                        to: from,
                    }];
                }
                if term > self.term {
                    // §4.2.3: a member in a live leader's lease ignores the request (no term bump),
                    // unless it is a transfer the leader asked for.
                    if !transfer && (self.lease_active(now) || self.role == Role::Leader) {
                        return vec![];
                    }
                    if !self.become_follower(term, now) {
                        return vec![];
                    }
                    self.leader = None;
                }
                let granted =
                    term == self.term && up_to_date && self.voted_for.is_none_or(|v| v == from);
                if granted && self.voted_for.is_none() {
                    self.voted_for = Some(from);
                    if !self.persist() {
                        return vec![];
                    }
                }
                if granted {
                    self.reset_deadline(now);
                }
                vec![Msg::Reply {
                    term: self.term,
                    prevote: false,
                    granted,
                    to: from,
                }]
            }
            Msg::Reply {
                term,
                prevote,
                granted,
                to,
            } => {
                if to != self.cfg.me {
                    return vec![];
                }
                if !prevote && term > self.term {
                    self.leader = None;
                    self.become_follower(term, now);
                    return vec![];
                }
                if !granted {
                    return vec![];
                }
                match (self.role, prevote) {
                    (Role::PreCandidate, true) if term == self.term.saturating_add(1) => {
                        self.votes.insert(from);
                        if self.votes.len() >= self.cfg.majority() && eligible {
                            return self.start_election(head, false, now);
                        }
                        vec![]
                    }
                    (Role::Candidate, false) if term == self.term => {
                        self.votes.insert(from);
                        self.maybe_win(now)
                    }
                    _ => vec![],
                }
            }
            Msg::Beat { term } => {
                if term < self.term {
                    // tell the stale leader
                    return vec![Msg::Ack {
                        term: self.term,
                        to: from,
                    }];
                }
                if self.role == Role::Leader && term == self.term {
                    // one vote per term makes this impossible among honest members
                    tracing::error!(term, other = %from, "log election: another leader in MY term");
                    return vec![];
                }
                if !self.become_follower(term, now) {
                    return vec![];
                }
                self.leader = Some(from);
                self.last_leader_contact = Some(now);
                vec![Msg::Ack {
                    term: self.term,
                    to: from,
                }]
            }
            Msg::Ack { term, to } => {
                if to != self.cfg.me {
                    return vec![];
                }
                if term > self.term {
                    self.leader = None;
                    self.become_follower(term, now);
                    return vec![];
                }
                if self.role == Role::Leader && term == self.term {
                    self.acks.insert(from, now);
                }
                vec![]
            }
            Msg::TimeoutNow { term, to } => {
                if to != self.cfg.me || term != self.term || self.leader != Some(from) || !eligible
                {
                    return vec![];
                }
                tracing::info!(term, "log election: leadership transfer to this node");
                self.transfer_pending = false;
                self.start_election(head, true, now)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// (term, voted_for, saves, fail)
    type MemState = (u64, Option<PeerId>, u32, bool);
    #[derive(Clone, Default)]
    struct Mem(Arc<Mutex<MemState>>);
    impl TermStore for Mem {
        fn load(&self) -> Result<(u64, Option<PeerId>)> {
            let g = self.0.lock().unwrap();
            Ok((g.0, g.1))
        }
        fn save(&mut self, t: u64, v: Option<PeerId>) -> Result<()> {
            let mut g = self.0.lock().unwrap();
            if g.3 {
                anyhow::bail!("disk full");
            }
            g.0 = t;
            g.1 = v;
            g.2 += 1;
            Ok(())
        }
    }

    struct Net {
        ids: Vec<PeerId>,
        nodes: Vec<Election>,
        stores: Vec<Mem>,
        up: Vec<bool>,
        heads: Vec<HeadPos>,
        eligible: Vec<bool>,
        now: Instant,
        /// (from, msg) delivered to every other up node
        q: Vec<(usize, Msg)>,
        /// Drop each delivery with probability drop_pct/100 (xorshift; 0 = lossless).
        drop_pct: u64,
        rng: u64,
        /// Every (term, leader) ever seen: Election Safety says one leader per term.
        seen: HashMap<u64, usize>,
    }

    impl Net {
        fn new(n: usize) -> Self {
            let ids: Vec<PeerId> = (0..n).map(|_| PeerId::random()).collect();
            let now = Instant::now();
            let stores: Vec<Mem> = (0..n).map(|_| Mem::default()).collect();
            let nodes = (0..n)
                .map(|i| {
                    let mut c = ElectionCfg::new(ids[i], ids.clone(), i as u32);
                    c.jitter = Duration::ZERO;
                    Election::new(c, Box::new(stores[i].clone()), 0, now).unwrap()
                })
                .collect();
            Self {
                ids,
                nodes,
                stores,
                up: vec![true; n],
                heads: vec![(0, 0); n],
                eligible: vec![true; n],
                now,
                q: vec![],
                drop_pct: 0,
                rng: 0x9e37_79b9_7f4a_7c15,
                seen: HashMap::new(),
            }
        }
        fn rand(&mut self) -> u64 {
            let mut x = self.rng;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.rng = x;
            x
        }
        fn check_safety(&mut self) {
            for i in 0..self.nodes.len() {
                if self.nodes[i].role() == Role::Leader {
                    let t = self.nodes[i].term();
                    let prev = *self.seen.entry(t).or_insert(i);
                    assert_eq!(prev, i, "two leaders in term {t}");
                }
            }
        }
        fn deliver(&mut self) {
            let mut guard = 0;
            while !self.q.is_empty() {
                guard += 1;
                assert!(guard < 10_000, "message storm");
                let q = std::mem::take(&mut self.q);
                for (from, m) in q {
                    for j in 0..self.nodes.len() {
                        if j == from || !self.up[j] || !self.up[from] {
                            continue;
                        }
                        if self.drop_pct > 0 && self.rand() % 100 < self.drop_pct {
                            continue;
                        }
                        let out = self.nodes[j].on_msg(
                            self.ids[from],
                            m.clone(),
                            self.heads[j],
                            self.eligible[j],
                            self.now,
                        );
                        self.q.extend(out.into_iter().map(|o| (j, o)));
                        self.check_safety();
                    }
                }
            }
        }
        fn step(&mut self, d: Duration) {
            self.now += d;
            for i in 0..self.nodes.len() {
                if !self.up[i] {
                    continue;
                }
                let out = self.nodes[i].tick(self.now, self.heads[i], self.eligible[i]);
                self.q.extend(out.into_iter().map(|o| (i, o)));
            }
            self.deliver();
        }
        fn run(&mut self, secs: u64) {
            for _ in 0..secs * 10 {
                self.step(Duration::from_millis(100));
            }
        }
        fn leaders(&self) -> Vec<usize> {
            (0..self.nodes.len())
                .filter(|&i| self.up[i] && self.nodes[i].role() == Role::Leader)
                .collect()
        }
    }

    /// Random crashes, restarts (state reloaded from the store), lagging heads and 30% message loss:
    /// never two leaders in one term, and the cluster still elects a leader once it heals.
    #[test]
    fn election_safety_under_random_faults() {
        for seed in 1..40u64 {
            let mut n = Net::new(3);
            n.rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            n.drop_pct = 30;
            for _round in 0..60 {
                let r = n.rand();
                let i = (r % 3) as usize;
                match (r >> 8) % 6 {
                    0 => n.up[i] = false,
                    1 => {
                        if !n.up[i] {
                            // restart: a fresh machine from the durable store
                            let mut c = ElectionCfg::new(n.ids[i], n.ids.clone(), i as u32);
                            c.jitter = Duration::from_millis(300);
                            n.nodes[i] = Election::new(
                                c,
                                Box::new(n.stores[i].clone()),
                                n.heads[i].0,
                                n.now,
                            )
                            .unwrap();
                            n.up[i] = true;
                        }
                    }
                    2 => n.heads[i].1 += 1,
                    _ => {}
                }
                let ms = 100 + (n.rand() % 3000);
                for _ in 0..ms / 100 {
                    n.step(Duration::from_millis(100));
                }
            }
            // heal: everyone up, no loss
            n.up = vec![true; 3];
            n.drop_pct = 0;
            n.run(30);
            assert_eq!(
                n.leaders().len(),
                1,
                "seed {seed}: no single leader after healing"
            );
        }
    }

    #[test]
    fn the_first_seat_wins_and_the_others_follow_it() {
        let mut n = Net::new(3);
        n.run(10);
        assert_eq!(n.leaders(), vec![0], "priority 0 times out first");
        let t = n.nodes[0].term();
        assert_eq!(t, 1, "one election, no PreVote term inflation");
        for i in 1..3 {
            assert_eq!(n.nodes[i].leader(), Some(n.ids[0]));
            assert_eq!(n.nodes[i].term(), t);
        }
        // the vote was durable before the reply: the store holds (term 1, voted for node 0)
        assert_eq!(n.stores[1].load().unwrap(), (1, Some(n.ids[0])));
        assert_eq!(n.stores[0].load().unwrap(), (1, Some(n.ids[0])));
        // a long quiet run changes nothing
        n.run(60);
        assert_eq!((n.leaders(), n.nodes[0].term()), (vec![0], 1));
    }

    #[test]
    fn a_dead_leader_is_replaced_once_and_a_returning_one_follows() {
        let mut n = Net::new(3);
        n.run(10);
        n.up[0] = false;
        n.run(20);
        assert_eq!(n.leaders(), vec![1], "the next seat takes over");
        let t = n.nodes[1].term();
        assert_eq!(t, 2);
        // the old leader comes back still believing it leads term 1: its beats are answered with the
        // higher term and it steps down; it does not disrupt the term-2 leader
        n.up[0] = true;
        n.run(10);
        assert_eq!(n.leaders(), vec![1]);
        assert_eq!(n.nodes[0].term(), 2);
        assert_eq!(n.nodes[0].leader(), Some(n.ids[1]));
    }

    #[test]
    fn a_cut_off_member_cannot_disrupt_the_leader_when_it_returns() {
        let mut n = Net::new(3);
        n.run(10);
        n.up[2] = false;
        n.run(60); // node 2 alone: it pre-votes repeatedly, never wins, never raises its term
        assert_eq!(
            n.nodes[2].term(),
            1,
            "PreVote keeps an isolated node's term"
        );
        n.up[2] = true;
        n.run(5);
        assert_eq!((n.leaders(), n.nodes[0].term()), (vec![0], 1));
    }

    #[test]
    fn a_leader_that_loses_the_quorum_steps_down() {
        let mut n = Net::new(3);
        n.run(10);
        // node 0 can still send but hears nothing back: model it as both others down
        n.up[1] = false;
        n.up[2] = false;
        n.run(10);
        assert_ne!(n.nodes[0].role(), Role::Leader, "CheckQuorum");
        assert!(!n.nodes[0].producing(n.now));
    }

    #[test]
    fn a_stale_head_cannot_win_the_up_to_date_rule_is_over_the_enclave_head() {
        let mut n = Net::new(3);
        // node 0 (first seat) is behind: its enclave head is (1, 5) while the others are at (1, 9)
        n.heads = vec![(1, 5), (1, 9), (1, 9)];
        n.run(20);
        assert_eq!(
            n.leaders(),
            vec![1],
            "the seat-0 node behind the others never wins"
        );
        // and a higher enclave term beats a longer log of a lower term
        let mut n = Net::new(3);
        n.heads = vec![(1, 50), (2, 3), (2, 3)];
        n.run(20);
        assert_eq!(n.leaders(), vec![1]);
    }

    #[test]
    fn an_ineligible_node_votes_but_never_stands() {
        let mut n = Net::new(3);
        n.eligible[0] = false; // amnesic / halted / out of sync
        n.run(20);
        assert_eq!(n.leaders(), vec![1]);
        assert_eq!(n.nodes[0].leader(), Some(n.ids[1]));
        // a leader that becomes ineligible steps down and another takes over
        n.eligible[1] = false;
        n.run(20);
        assert_eq!(n.leaders(), vec![2]);
    }

    #[test]
    fn one_vote_per_term_even_across_a_restart() {
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let now = Instant::now();
        let s = Mem::default();
        let mk = |s: &Mem| {
            Election::new(
                ElectionCfg::new(ids[2], ids.clone(), 2),
                Box::new(s.clone()),
                0,
                now,
            )
            .unwrap()
        };
        let mut e = mk(&s);
        let vote = |t| Msg::Vote {
            term: t,
            prevote: false,
            transfer: false,
            head: (0, 0),
        };
        let r = e.on_msg(ids[0], vote(3), (0, 0), true, now);
        assert!(matches!(
            r[..],
            [Msg::Reply {
                granted: true,
                term: 3,
                ..
            }]
        ));
        // restart: the vote for term 3 is remembered
        let mut e = mk(&s);
        let r = e.on_msg(ids[1], vote(3), (0, 0), true, now);
        assert!(
            matches!(r[..], [Msg::Reply { granted: false, .. }]),
            "a second candidate in the same term after a restart: {r:?}"
        );
        let r = e.on_msg(ids[0], vote(3), (0, 0), true, now);
        assert!(
            matches!(r[..], [Msg::Reply { granted: true, .. }]),
            "the same candidate again"
        );
    }

    #[test]
    fn a_failed_term_store_stops_voting_and_leading() {
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let now = Instant::now();
        let s = Mem::default();
        let mut e = Election::new(
            ElectionCfg::new(ids[0], ids.clone(), 0),
            Box::new(s.clone()),
            0,
            now,
        )
        .unwrap();
        s.0.lock().unwrap().3 = true;
        let r = e.on_msg(
            ids[1],
            Msg::Vote {
                term: 4,
                prevote: false,
                transfer: false,
                head: (0, 0),
            },
            (0, 0),
            true,
            now,
        );
        assert!(r.is_empty(), "no reply when the vote is not durable: {r:?}");
        assert!(e.status().store_failed);
        assert!(e
            .tick(now + Duration::from_secs(60), (0, 0), true)
            .is_empty());
        assert!(!e.producing(now));
    }

    #[test]
    fn the_enclave_term_is_the_floor_and_stale_term_steps_down() {
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let now = Instant::now();
        let s = Mem::default();
        s.0.lock().unwrap().0 = 2;
        s.0.lock().unwrap().1 = Some(ids[1]);
        let e = Election::new(
            ElectionCfg::new(ids[0], ids.clone(), 0),
            Box::new(s.clone()),
            7,
            now,
        )
        .unwrap();
        assert_eq!(e.term(), 7);
        assert_eq!(
            s.load().unwrap(),
            (7, None),
            "the old vote belongs to an older term"
        );

        let mut n = Net::new(3);
        n.run(10);
        assert_eq!(n.leaders(), vec![0]);
        n.nodes[0].on_stale_term(9, n.now);
        assert_eq!(n.nodes[0].role(), Role::Follower);
        assert_eq!(
            n.nodes[0].term(),
            9,
            "into the enclave's term, never the old one"
        );
        assert!(!n.nodes[0].producing(n.now));
        n.run(20);
        assert_eq!(n.leaders().len(), 1);
        assert!(n.nodes[n.leaders()[0]].term() > 9);
    }

    #[test]
    fn transfer_hands_over_without_waiting_for_a_timeout() {
        let mut n = Net::new(3);
        n.run(10);
        let out = n.nodes[0].transfer(n.ids[2], n.now);
        assert!(
            !n.nodes[0].producing(n.now),
            "the leader stops producing at once"
        );
        n.q.extend(out.into_iter().map(|m| (0, m)));
        n.deliver();
        assert_eq!(
            n.leaders(),
            vec![2],
            "the target wins at once, inside the others' lease"
        );
        assert_eq!(n.nodes[2].term(), 2);
        n.run(5);
        assert_eq!(n.leaders(), vec![2]);
        assert_eq!(n.nodes[0].leader(), Some(n.ids[2]));
    }

    #[test]
    fn timeout_now_counts_only_from_the_current_leader() {
        let mut n = Net::new(3);
        n.run(10);
        // node 1 (a follower, not the leader) tells node 2 to take over: ignored
        let r = n.nodes[2].on_msg(
            n.ids[1],
            Msg::TimeoutNow {
                term: 1,
                to: n.ids[2],
            },
            n.heads[2],
            true,
            n.now,
        );
        assert!(r.is_empty());
        assert_eq!((n.nodes[2].role(), n.nodes[2].term()), (Role::Follower, 1));
    }

    #[test]
    fn check_quorum_counts_only_acks_of_this_term() {
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let mut now = Instant::now();
        let mut c = ElectionCfg::new(ids[0], ids.clone(), 0);
        c.jitter = Duration::ZERO;
        let mut e = Election::new(c, Box::new(Mem::default()), 3, now).unwrap();
        // win term 4 with node 1's vote
        now += Duration::from_secs(6);
        e.tick(now, (3, 0), true);
        e.on_msg(
            ids[1],
            Msg::Reply {
                term: 4,
                prevote: true,
                granted: true,
                to: ids[0],
            },
            (3, 0),
            true,
            now,
        );
        e.on_msg(
            ids[1],
            Msg::Reply {
                term: 4,
                prevote: false,
                granted: true,
                to: ids[0],
            },
            (3, 0),
            true,
            now,
        );
        assert_eq!((e.role(), e.term()), (Role::Leader, 4));
        // only acks from an older term arrive: they are not a quorum for term 4
        for _ in 0..80 {
            now += Duration::from_millis(100);
            e.tick(now, (3, 0), true);
            e.on_msg(
                ids[1],
                Msg::Ack {
                    term: 3,
                    to: ids[0],
                },
                (3, 0),
                true,
                now,
            );
        }
        assert_eq!(
            e.role(),
            Role::Follower,
            "stale-term acks kept a leader alive"
        );
    }

    #[test]
    fn a_vote_request_inside_a_live_leaders_lease_is_ignored() {
        let mut n = Net::new(3);
        n.run(10);
        let before = n.nodes[1].term();
        let r = n.nodes[1].on_msg(
            n.ids[2],
            Msg::Vote {
                term: before + 5,
                prevote: false,
                transfer: false,
                head: (9, 9),
            },
            n.heads[1],
            true,
            n.now,
        );
        assert!(r.is_empty());
        assert_eq!(n.nodes[1].term(), before, "no term bump inside the lease");
    }

    #[test]
    fn non_members_and_misaddressed_answers_change_nothing() {
        let mut n = Net::new(3);
        let stranger = PeerId::random();
        let t0 = n.nodes[0].term();
        let r = n.nodes[0].on_msg(stranger, Msg::Beat { term: 50 }, (0, 0), true, n.now);
        assert!(r.is_empty());
        assert_eq!(n.nodes[0].term(), t0);
        // node 1 as candidate; a granted reply addressed to node 2 does not count for node 1
        n.run(10);
        assert_eq!(n.nodes[1].leader(), Some(n.ids[0]));
        let r = n.nodes[1].on_msg(
            n.ids[0],
            Msg::Ack {
                term: 99,
                to: n.ids[2],
            },
            (0, 0),
            true,
            n.now,
        );
        assert!(r.is_empty());
        assert_eq!(
            n.nodes[1].term(),
            1,
            "a message for someone else is ignored"
        );
    }

    #[test]
    fn the_file_store_round_trips_and_refuses_garbage() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("log.term");
        let mut s = FileTermStore::new(p.clone());
        assert_eq!(s.load().unwrap(), (0, None));
        let id = PeerId::random();
        s.save(4, Some(id)).unwrap();
        assert_eq!(s.load().unwrap(), (4, Some(id)));
        s.save(5, None).unwrap();
        assert_eq!(s.load().unwrap(), (5, None));
        std::fs::write(&p, b"{\"term\":1,\"voted_for\":null,\"x\":1}").unwrap();
        assert!(s.load().is_err(), "unknown fields");
        std::fs::write(&p, b"{\"term\":1,\"voted_for\":\"nope\"}").unwrap();
        assert!(s.load().is_err(), "not a peer id");
    }
}

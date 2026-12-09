//! #225 10d-1 S0/S1 (auditor ruling 2026-12-04): what a node does with the log when it starts, and its
//! rejoin after every start.
//!
//! S0, at start: the enclave's head decides.
//! - fenced → this node takes no part (no lead, no apply, no cosign) and raises an alarm; repair is an
//!   operator action. It never retries an apply into a fence.
//! - not in log mode → pre-genesis: nothing log-related happens. Genesis is never automatic (it is the
//!   operator's `log-genesis` command).
//! - in log mode → rejoin (S1).
//!
//! S1: an enclave that (re)started is AMNESIC (an in-enclave flag): it may not lead, sign or certify
//! until it learns, from enclave-signed head reports of the other members over its own fresh challenge,
//! the highest head they hold, and catches up to it. The enclave decides all of it — the quorum of
//! reports (from its sealed roster), the target, and when amnesia ends. This host only carries bytes:
//! challenge → each other member's report → the enclave. A round that fails is retried with backoff;
//! a fork proof halts. Every outcome here is liveness: a forged or missing report can keep this node
//! amnesic, never make it certify.
//!
//! Probe: `rejoin` with no reports answers OK at once when the enclave is not amnesic (it checks that
//! before anything else), so a node that is not amnesic costs one local call and no peer traffic.

use crate::log_client::{rc, Head, LogError, LogOutcome};
use async_trait::async_trait;
use libp2p::PeerId;
use std::time::{Duration, Instant};

/// S0: the decision at start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    Fenced,
    PreGenesis,
    Rejoin,
}

pub fn start_decision(h: &Head) -> Start {
    if h.fenced {
        Start::Fenced
    } else if !h.on {
        Start::PreGenesis
    } else {
        Start::Rejoin
    }
}

#[async_trait]
pub trait RejoinEnclave: Send + Sync {
    async fn rejoin_challenge(&self) -> Result<[u8; 32], LogError>;
    async fn rejoin(&self, reports: &[u8]) -> Result<(), LogError>;
}

#[async_trait]
pub trait RejoinNet: Send + Sync {
    /// The peer's head report over `challenge`, `None` when it gave none.
    async fn head_report(
        &self,
        peer: PeerId,
        challenge: [u8; 32],
    ) -> anyhow::Result<Option<Vec<u8>>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Round {
    /// The enclave is not amnesic: nothing to do.
    NotAmnesic,
    /// The enclave took the reports and set its target; it leaves amnesia once caught up.
    Accepted { reports: usize },
    /// Not in log mode (before genesis).
    Off,
    /// Too few reports reached the enclave, or it refused them: retry later.
    Retry(String),
    /// The reports prove a fork, or the enclave is fenced: halt.
    Halt(i64),
}

fn halt_code(e: &LogError) -> Option<i64> {
    match e {
        LogError::Enclave(LogOutcome::Halted(c)) => Some(*c),
        _ => None,
    }
}

/// One rejoin round over `peers` (the other members).
pub async fn round(enc: &dyn RejoinEnclave, net: &dyn RejoinNet, peers: &[PeerId]) -> Round {
    match enc.rejoin(&[]).await {
        Ok(()) => return Round::NotAmnesic,
        Err(LogError::Enclave(LogOutcome::Off)) => return Round::Off,
        Err(e) => {
            if let Some(c) = halt_code(&e) {
                return Round::Halt(c);
            }
            // amnesic (no challenge yet, or too few reports for the last one): run the round
        }
    }
    let ch = match enc.rejoin_challenge().await {
        Ok(c) => c,
        Err(LogError::Enclave(LogOutcome::Off)) => return Round::Off,
        Err(e) => {
            return match halt_code(&e) {
                Some(c) => Round::Halt(c),
                None => Round::Retry(format!("challenge: {e}")),
            }
        }
    };
    let mut taken: Vec<(PeerId, Vec<u8>)> = Vec::new();
    let mut misses = Vec::new();
    // every member at once: one slow or absent peer costs one timeout, not one per peer
    let answers =
        libp2p::futures::future::join_all(peers.iter().map(|p| net.head_report(*p, ch))).await;
    for (p, a) in peers.iter().zip(answers) {
        match a {
            Ok(Some(r)) if crate::log_transport::head_report_len_ok(r.len()) => taken.push((*p, r)),
            Ok(Some(r)) => misses.push(format!("{p}: report of {} bytes", r.len())),
            Ok(None) => misses.push(format!("{p}: no report")),
            Err(e) => misses.push(format!("{p}: {e:#}")),
        }
    }
    // The enclave takes reports of one length (a multiple of its own). Mixed lengths exist only while
    // the members' enclaves are being swapped; hand it the larger group, the newer length on a tie.
    let lens: Vec<usize> = taken.iter().map(|(_, r)| r.len()).collect();
    let mut reports = Vec::new();
    let mut got = 0usize;
    if let Some(n) = report_len_to_send(&lens) {
        for (p, r) in taken {
            if r.len() == n {
                reports.extend_from_slice(&r);
                got += 1;
            } else {
                misses.push(format!(
                    "{p}: a {}-byte report (another enclave version), {n}-byte ones are sent",
                    r.len()
                ));
            }
        }
    }
    match enc.rejoin(&reports).await {
        Ok(()) => Round::Accepted { reports: got },
        Err(e) => match halt_code(&e) {
            Some(c) => Round::Halt(c),
            None => match e {
                LogError::Enclave(LogOutcome::Off) => Round::Off,
                LogError::Enclave(LogOutcome::Refused(rc::REJOIN_SHORT)) => Round::Retry(format!(
                    "{got} report(s) reached the enclave, short of its quorum; {}",
                    misses.join("; ")
                )),
                other => Round::Retry(format!("rejoin: {other}; {}", misses.join("; "))),
            },
        },
    }
}

/// Paces rounds: at once at start, then with backoff while they fail; after one is accepted (or the
/// enclave is not amnesic) it re-probes every `recheck` (an enclave restarted under a running host is
/// amnesic again).
#[derive(Debug)]
pub struct Rejoiner {
    next: Instant,
    backoff: Duration,
    failed: u32,
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    pub recheck: Duration,
    /// Before genesis: how soon to look again (a node seeded under a running host rejoins promptly).
    pub off_recheck: Duration,
    /// Consecutive failed rounds before the stuck alarm.
    pub alarm_after: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    None,
    Settled,
    Stuck { rounds: u32 },
    Halt(i64),
}

impl Rejoiner {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now,
            backoff: Duration::from_secs(1),
            failed: 0,
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            recheck: Duration::from_secs(60),
            off_recheck: Duration::from_secs(5),
            alarm_after: 10,
        }
    }

    pub fn due(&self, now: Instant) -> bool {
        now >= self.next
    }

    /// Run the next round now, unless rounds are failing (their backoff stands): the follower found
    /// its enclave amnesic with no rejoin accepted and holds its applies until one is.
    pub fn hurry(&mut self, now: Instant) {
        if self.failed == 0 && self.next > now {
            self.next = now;
        }
    }

    /// Account for a round's result; returns what the caller acts on.
    pub fn on_round(&mut self, r: &Round, now: Instant) -> Event {
        match r {
            Round::NotAmnesic | Round::Accepted { .. } | Round::Off => {
                self.failed = 0;
                self.backoff = self.min_backoff;
                if matches!(r, Round::Off) {
                    self.next = now + self.off_recheck;
                    Event::None
                } else {
                    // accepted: amnesia ends once caught up — look again soon to see it end.
                    // LIVENESS-LOAD-BEARING: while the enclave stays amnesic, every round here is a NEW
                    // rejoin (fresh challenge, fresh head reports from every member), `off_recheck` apart.
                    // The enclave reads the members' reports of its LATEST complete rejoin (a head
                    // reported MAY_SIGN 1 at the first rejoin, while still live, is reported MAY_SIGN 0
                    // once it went stale and was promised away). If these re-rejoins stopped, a batch
                    // that was live at the first rejoin would be judged on that report forever, and the
                    // seq it holds could stall for good. Pinned by
                    // `an_amnesic_member_keeps_rejoining_at_the_accepted_pace` (here) and
                    // `the_loop_re_rejoins_an_amnesic_member_periodically` (log_node).
                    self.next = now
                        + if matches!(r, Round::Accepted { .. }) {
                            self.off_recheck
                        } else {
                            self.recheck
                        };
                    Event::Settled
                }
            }
            Round::Retry(why) => {
                self.failed = self.failed.saturating_add(1);
                tracing::warn!(rounds = self.failed, "log rejoin round failed: {why}");
                self.next = now + self.backoff;
                self.backoff = (self.backoff * 2).min(self.max_backoff);
                if self.failed == self.alarm_after {
                    Event::Stuck {
                        rounds: self.failed,
                    }
                } else {
                    Event::None
                }
            }
            Round::Halt(c) => Event::Halt(*c),
        }
    }
}

/// The one report length to hand the enclave: the most common one, the newest on a tie; `None` with no
/// report.
pub fn report_len_to_send(lens: &[usize]) -> Option<usize> {
    use crate::log_transport::{
        HEAD_REPORT_LEN_V2, HEAD_REPORT_LEN_V3, HEAD_REPORT_LEN_V4, HEAD_REPORT_LEN_V5,
    };
    // oldest first: a later length wins a tie because `max_by_key` keeps the last maximum
    [
        HEAD_REPORT_LEN_V2,
        HEAD_REPORT_LEN_V3,
        HEAD_REPORT_LEN_V4,
        HEAD_REPORT_LEN_V5,
    ]
    .into_iter()
    .map(|v| (v, lens.iter().filter(|n| **n == v).count()))
    .filter(|(_, c)| *c > 0)
    .max_by_key(|(_, c)| *c)
    .map(|(v, _)| v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn head(on: bool, fenced: bool) -> Head {
        Head {
            seq: 3,
            t_batch: 0,
            chain_hash: [0; 32],
            term: 1,
            fenced,
            on,
        }
    }

    #[test]
    fn s0_fenced_first_then_mode() {
        assert_eq!(start_decision(&head(true, true)), Start::Fenced);
        assert_eq!(start_decision(&head(false, true)), Start::Fenced);
        assert_eq!(start_decision(&head(false, false)), Start::PreGenesis);
        assert_eq!(start_decision(&head(true, false)), Start::Rejoin);
    }

    /// An enclave double: `amnesic` until a rejoin carries at least `q` reports; codes as the enclave's.
    struct Enc {
        amnesic: Mutex<bool>,
        off: bool,
        fenced: bool,
        challenged: Mutex<bool>,
        q: usize,
        fork: bool,
        calls: Mutex<Vec<usize>>,
    }
    fn enc(amnesic: bool) -> Enc {
        Enc {
            amnesic: Mutex::new(amnesic),
            off: false,
            fenced: false,
            challenged: Mutex::new(false),
            q: 2,
            fork: false,
            calls: Mutex::new(vec![]),
        }
    }
    fn refused(c: i64) -> LogError {
        LogError::Enclave(LogOutcome::from_rc(c))
    }
    #[async_trait]
    impl RejoinEnclave for Enc {
        async fn rejoin_challenge(&self) -> Result<[u8; 32], LogError> {
            if self.off {
                return Err(refused(rc::OFF));
            }
            *self.challenged.lock().unwrap() = true;
            Ok([5; 32])
        }
        async fn rejoin(&self, reports: &[u8]) -> Result<(), LogError> {
            self.calls.lock().unwrap().push(reports.len());
            if self.off {
                return Err(refused(rc::OFF));
            }
            if self.fenced {
                return Err(refused(rc::FENCED));
            }
            if !*self.amnesic.lock().unwrap() {
                return Ok(());
            }
            if !*self.challenged.lock().unwrap() {
                return Err(refused(rc::BAD_INPUT));
            }
            if self.fork && !reports.is_empty() {
                return Err(refused(rc::REJOIN_FORK));
            }
            if reports.len() / crate::log_transport::HEAD_REPORT_LEN_V3 < self.q {
                return Err(refused(rc::REJOIN_SHORT));
            }
            *self.challenged.lock().unwrap() = false;
            Ok(())
        }
    }
    struct Net {
        answer: Vec<Option<anyhow::Result<Option<Vec<u8>>>>>,
        asked: Mutex<Vec<(PeerId, [u8; 32])>>,
    }
    #[async_trait]
    impl RejoinNet for Net {
        async fn head_report(
            &self,
            peer: PeerId,
            challenge: [u8; 32],
        ) -> anyhow::Result<Option<Vec<u8>>> {
            let i = {
                let mut a = self.asked.lock().unwrap();
                a.push((peer, challenge));
                a.len() - 1
            };
            match &self.answer[i] {
                Some(Ok(r)) => Ok(r.clone()),
                Some(Err(e)) => Err(anyhow::anyhow!("{e}")),
                None => Ok(None),
            }
        }
    }
    fn rep() -> Option<anyhow::Result<Option<Vec<u8>>>> {
        Some(Ok(Some(vec![
            1u8;
            crate::log_transport::HEAD_REPORT_LEN_V3
        ])))
    }
    fn peers() -> Vec<PeerId> {
        vec![PeerId::random(), PeerId::random()]
    }

    #[tokio::test]
    async fn not_amnesic_costs_one_local_call_and_no_peer_traffic() {
        let e = enc(false);
        let n = Net {
            answer: vec![],
            asked: Mutex::new(vec![]),
        };
        assert_eq!(round(&e, &n, &peers()).await, Round::NotAmnesic);
        assert_eq!(*e.calls.lock().unwrap(), vec![0]);
        assert!(n.asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn amnesic_asks_every_other_member_over_the_enclaves_own_challenge() {
        let e = enc(true);
        let n = Net {
            answer: vec![rep(), rep()],
            asked: Mutex::new(vec![]),
        };
        let ps = peers();
        assert_eq!(round(&e, &n, &ps).await, Round::Accepted { reports: 2 });
        let asked = n.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 2);
        assert!(
            asked.iter().all(|(_, c)| *c == [5; 32]),
            "the enclave's challenge, verbatim"
        );
        assert_eq!(asked[0].0, ps[0]);
        assert_eq!(asked[1].0, ps[1]);
        assert_eq!(
            *e.calls.lock().unwrap(),
            vec![0, 2 * crate::log_transport::HEAD_REPORT_LEN_V3],
            "the probe, then both reports concatenated"
        );
    }

    #[tokio::test]
    async fn one_peer_down_is_a_retry_never_a_halt() {
        let e = enc(true);
        let n = Net {
            answer: vec![rep(), Some(Err(anyhow::anyhow!("timeout")))],
            asked: Mutex::new(vec![]),
        };
        match round(&e, &n, &peers()).await {
            Round::Retry(why) => assert!(
                why.contains("1 report(s)") && why.contains("timeout"),
                "{why}"
            ),
            other => panic!("{other:?}"),
        }
        // a wrong-length answer is not passed on
        let e = enc(true);
        let n = Net {
            answer: vec![rep(), Some(Ok(Some(vec![1u8; 10])))],
            asked: Mutex::new(vec![]),
        };
        assert!(matches!(round(&e, &n, &peers()).await, Round::Retry(_)));
        assert_eq!(
            e.calls.lock().unwrap()[1],
            crate::log_transport::HEAD_REPORT_LEN_V3
        );
    }

    #[test]
    fn one_report_length_is_sent_the_larger_group_and_the_newer_on_a_tie() {
        use crate::log_transport::{HEAD_REPORT_LEN_V2 as V2, HEAD_REPORT_LEN_V3 as V3};
        assert_eq!(report_len_to_send(&[]), None);
        assert_eq!(report_len_to_send(&[V2]), Some(V2));
        assert_eq!(report_len_to_send(&[V3]), Some(V3));
        assert_eq!(report_len_to_send(&[V2, V2]), Some(V2));
        assert_eq!(report_len_to_send(&[V2, V3]), Some(V3));
        assert_eq!(report_len_to_send(&[V2, V3, V2]), Some(V2));
        assert_eq!(report_len_to_send(&[V3, V2, V3]), Some(V3));
        use crate::log_transport::HEAD_REPORT_LEN_V4 as V4;
        assert_eq!(report_len_to_send(&[V4]), Some(V4));
        assert_eq!(report_len_to_send(&[V3, V4]), Some(V4));
        assert_eq!(report_len_to_send(&[V2, V4]), Some(V4));
        assert_eq!(report_len_to_send(&[V3, V4, V3]), Some(V3));
        assert_eq!(report_len_to_send(&[V4, V2, V4]), Some(V4));
        assert_eq!(report_len_to_send(&[V2, V3, V4]), Some(V4));
        use crate::log_transport::HEAD_REPORT_LEN_V5 as V5;
        assert_eq!(report_len_to_send(&[V5]), Some(V5));
        assert_eq!(report_len_to_send(&[V4, V5]), Some(V5));
        assert_eq!(report_len_to_send(&[V5, V4, V5]), Some(V5));
        assert_eq!(report_len_to_send(&[V4, V5, V4]), Some(V4));
        assert_eq!(report_len_to_send(&[V3, V4, V5]), Some(V5));
    }

    /// Reports from enclaves before the swap (194 bytes) still rejoin, and a mixed set hands the
    /// enclave one length only, never a concatenation it would split wrongly.
    #[tokio::test]
    async fn earlier_reports_rejoin_and_a_mixed_set_sends_one_length() {
        use crate::log_transport::{HEAD_REPORT_LEN_V2 as V2, HEAD_REPORT_LEN_V3 as V3};
        let e = enc(true);
        let n = Net {
            answer: vec![Some(Ok(Some(vec![1u8; V2]))), Some(Ok(Some(vec![1u8; V2])))],
            asked: Mutex::new(vec![]),
        };
        let _ = round(&e, &n, &peers()).await;
        assert_eq!(e.calls.lock().unwrap()[1], 2 * V2, "both 194-byte reports");

        let e = enc(true);
        let n = Net {
            answer: vec![Some(Ok(Some(vec![1u8; V2]))), rep()],
            asked: Mutex::new(vec![]),
        };
        match round(&e, &n, &peers()).await {
            Round::Retry(why) => assert!(why.contains("another enclave version"), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(e.calls.lock().unwrap()[1], V3, "only the newer length");
    }

    #[tokio::test]
    async fn a_fork_proof_or_a_fence_halts_and_off_is_quiet() {
        let mut e = enc(true);
        e.fork = true;
        let n = Net {
            answer: vec![rep(), rep()],
            asked: Mutex::new(vec![]),
        };
        assert_eq!(round(&e, &n, &peers()).await, Round::Halt(rc::REJOIN_FORK));
        let mut e = enc(true);
        e.fenced = true;
        let n = Net {
            answer: vec![],
            asked: Mutex::new(vec![]),
        };
        assert_eq!(round(&e, &n, &peers()).await, Round::Halt(rc::FENCED));
        assert!(
            n.asked.lock().unwrap().is_empty(),
            "a fenced node asks nobody"
        );
        let mut e = enc(true);
        e.off = true;
        assert_eq!(round(&e, &n, &peers()).await, Round::Off);
    }

    /// LIVENESS: an enclave that stays amnesic after an accepted rejoin is rejoined again and again,
    /// never more than `off_recheck` (5 s) apart, for as long as it stays amnesic (never the 60 s
    /// recheck of a node known not amnesic, never once only).
    #[test]
    fn an_amnesic_member_keeps_rejoining_at_the_accepted_pace() {
        let t0 = Instant::now();
        let mut r = Rejoiner::new(t0);
        let bound = r.off_recheck;
        assert_eq!(bound, Duration::from_secs(5));
        let step = Duration::from_millis(100);
        let span = Duration::from_secs(600);
        let mut now = t0;
        let mut rounds: Vec<Instant> = Vec::new();
        while now <= t0 + span {
            if r.due(now) {
                rounds.push(now);
                assert_eq!(
                    r.on_round(&Round::Accepted { reports: 2 }, now),
                    Event::Settled
                );
            }
            now += step;
        }
        let max_gap = rounds
            .windows(2)
            .map(|w| w[1].saturating_duration_since(w[0]))
            .max()
            .unwrap_or(span);
        assert!(
            max_gap <= bound + step,
            "an amnesic member is rejoined at least every {bound:?}: max gap {max_gap:?} over {} rounds",
            rounds.len()
        );
        assert!(
            rounds.len() as u128 >= span.as_millis() / (bound + step).as_millis(),
            "re-rejoined for as long as it stays amnesic: {} rounds in {span:?}",
            rounds.len()
        );
    }

    #[test]
    fn pacing_backs_off_alarms_once_and_rechecks_after_success() {
        let t0 = Instant::now();
        let mut r = Rejoiner::new(t0);
        r.alarm_after = 3;
        assert!(r.due(t0));
        let fail = Round::Retry("x".into());
        assert_eq!(r.on_round(&fail, t0), Event::None);
        assert!(!r.due(t0) && r.due(t0 + Duration::from_secs(1)));
        assert_eq!(r.on_round(&fail, t0), Event::None);
        assert!(!r.due(t0 + Duration::from_secs(1)) && r.due(t0 + Duration::from_secs(2)));
        assert_eq!(r.on_round(&fail, t0), Event::Stuck { rounds: 3 });
        assert_eq!(
            r.on_round(&fail, t0),
            Event::None,
            "the stuck alarm is raised once"
        );
        for _ in 0..10 {
            r.on_round(&fail, t0);
        }
        assert!(r.due(t0 + Duration::from_secs(30)), "the backoff is capped");
        assert_eq!(
            r.on_round(&Round::Accepted { reports: 2 }, t0),
            Event::Settled
        );
        assert!(
            !r.due(t0 + Duration::from_secs(4)) && r.due(t0 + Duration::from_secs(5)),
            "accepted: look again soon"
        );
        assert_eq!(r.on_round(&Round::NotAmnesic, t0), Event::Settled);
        assert!(!r.due(t0 + Duration::from_secs(59)) && r.due(t0 + Duration::from_secs(60)));
        assert_eq!(r.on_round(&Round::Halt(-158), t0), Event::Halt(-158));
        assert_eq!(r.on_round(&Round::Off, t0), Event::None);
        assert!(
            !r.due(t0 + Duration::from_secs(4)) && r.due(t0 + Duration::from_secs(5)),
            "before genesis: look again soon"
        );
    }
}

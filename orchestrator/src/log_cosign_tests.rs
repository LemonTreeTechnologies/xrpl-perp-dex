//! #282 the witnessed leader share, over the term-tie cluster: three real followers, three real
//! elections, three model enclaves with the cosign and signing-horizon rules (see the parent module's
//! comment), a LIVE clock.
//!
//! The enclave's commit no longer signs the author's APPLIED share. The author's share is a cosign,
//! which its enclave signs only against another member's verified share over the same batch, and only
//! while the batch is live on its clock. Without the host calling cosign, a batch certifies only once
//! BOTH other members have applied it live; with it, the author and one other member certify it.

use super::abandon::{hold_own, settled, try_abandon_at};
use super::second_batch::{build, deliver_to, shares_only, step, take_bus};

type Bus = Vec<(usize, LogGossip)>;
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;

/// The ceiling on each bounded wait for a state the cluster reaches by itself. The rounds run on a live
/// clock: a stall of the test's thread past the election timeout (an instrumented build on a loaded
/// runner) costs an election (CheckQuorum) and wall time, so a tight ceiling fails a run that is only
/// slow. Each wait returns in the round its condition holds; the ceiling only bounds a real failure.
const SETTLE: Duration = Duration::from_secs(10);

fn calls(c: &Cluster, i: usize) -> u64 {
    c.nodes[i].enc.cosign_calls.load(Ordering::SeqCst)
}

fn cosign_ok(c: &Cluster, i: usize) -> u64 {
    c.nodes[i].enc.cosign_ok.load(Ordering::SeqCst)
}

/// The members (1-based) whose APPLIED signature the oracle holds for (seq, chain).
fn signers(c: &Cluster, seq: u64, chain: &[u8; 32]) -> HashSet<u8> {
    c.world
        .signed
        .lock()
        .unwrap()
        .get(&seq)
        .and_then(|m| m.get(chain))
        .cloned()
        .unwrap_or_default()
}

/// The node (0-based) that built the batch stored at `seq` on node `i`: the member whose signature over
/// the batch the record carries (verified), which is also a producer that built `seq`.
fn author(c: &Cluster, i: usize, seq: u64) -> usize {
    let r = c.nodes[i].f.store().get(seq).unwrap().unwrap();
    let b = &r.sig_bundle;
    let len = usize::from(b[33]);
    let k = verify_entry(&b[..33], &b[34..34 + len], &r.chain_hash)
        .expect("the record carries its author's signature");
    let a = MEMBERS.iter().position(|&m| m == k).unwrap();
    assert!(
        c.nodes[a].built.iter().any(|(s, _)| *s == seq),
        "node {a} signed seq {seq} and built it: {}",
        c.diag()
    );
    a
}

/// Every member at one certified head with every node up, then `down` is taken down: the leader and
/// the one other member that is up. Returns (leader, follower, the head seq).
async fn one_member_down(c: &mut Cluster) -> (usize, usize, u64) {
    assert!(
        c.run_until(SETTLE, |c| {
            let h = c.head(0);
            c.leader().is_some()
                && h.seq >= 2
                && (0..3).all(|i| {
                    c.head(i).seq == h.seq
                        && c.head(i).chain == h.chain
                        && c.cert_at(i, h.seq).is_some()
                })
        })
        .await,
        "settled: {}",
        c.diag()
    );
    let l = c.leader().unwrap();
    let f = (0..3).find(|&i| i != l).unwrap();
    let down = (0..3).find(|&i| i != l && i != f).unwrap();
    c.set_up(down, false);
    (l, f, c.head(l).seq)
}

/// RED: the old flow against the new enclave. The commit signs no share and the host never cosigns
/// (the model answers as an enclave without the route). With one member down, the leader's next batch
/// does not certify, although the leader and the member that is up both hold it live. Only when the
/// third member comes back while the batch is still live, and applies it, is it certified, by the two
/// followers alone.
///
/// N's author is read from N's record, not assumed to be `l`: a pause of the test's scheduler longer
/// than the election timeout makes `l` step down (CheckQuorum: no fresh ack), and `f` may then lead and
/// build N, with `l` applying it. Either way the author signs nothing and the members that apply N live
/// sign it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn red_without_cosign_a_batch_certifies_only_with_both_followers() {
    let mut c = Cluster::new();
    for i in 0..3 {
        c.nodes[i].enc.cosign_off.store(true, Ordering::SeqCst);
    }
    let (l, f, h) = one_member_down(&mut c).await;
    let down = 3 - l - f;
    let n = h + 1;
    assert!(
        c.run_until(SETTLE, |c| c.head(l).seq == n && c.head(f).seq == n)
            .await,
        "the leader builds N and the member that is up applies it: {}",
        c.diag()
    );
    let x = c.head(l).chain;
    assert_eq!(
        c.head(f).chain,
        x,
        "both up members hold the same N: {}",
        c.diag()
    );
    // the author of N is one of the two up members; the other one applied N
    let a = author(&c, l, n);
    assert!(a == l || a == f, "an up member built N: {}", c.diag());
    let w = l + f - a;
    c.run_until(Duration::from_millis(200), |_| false).await;
    assert!(
        c.cert_at(l, n).is_none() && c.cert_at(f, n).is_none(),
        "with one member down, N does not certify: {}",
        c.diag()
    );
    assert!(c.world.quorate(n).is_empty(), "N has one signer");
    assert_eq!(
        signers(&c, n, &x),
        HashSet::from([MEMBERS[w]]),
        "only the member that applied N signed it, its author (node {a}) signed nothing: {}",
        c.diag()
    );
    assert_eq!(c.cosigned(), 0);
    assert_eq!(c.nodes[a].f.cosign_status().state, "retrying");
    // the third member comes back while N is still live and applies it: both followers certify it
    c.set_up(down, true);
    assert!(
        c.run_until(SETTLE, |c| c.cert_at(a, n).is_some()).await,
        "N certifies once both followers shared: {}",
        c.diag()
    );
    assert_eq!(
        signers(&c, n, &x),
        HashSet::from([MEMBERS[w], MEMBERS[down]]),
        "certified by the two followers, the author (node {a}) signed nothing: {}",
        c.diag()
    );
    c.world.check();
}

/// GREEN: the leader cosigns on the first follower share. With one member down the leader and the
/// member that is up certify every batch, and the log moves on. Each batch's author is read from its
/// record (leadership may move between the two up members, as in the RED test above).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_cosign_the_leader_and_one_follower_certify_with_a_member_down() {
    let mut c = Cluster::new();
    let (l, f, h) = one_member_down(&mut c).await;
    assert!(
        c.run_until(SETTLE, |c| {
            c.head(l).seq >= h + 3
                && (h + 1..=h + 3).all(|q| c.cert_at(l, q).is_some() && c.cert_at(f, q).is_some())
        })
        .await,
        "three more batches certify with one member down: {}",
        c.diag()
    );
    // how many of the three batches each up member built
    let mut built = [0u64; 3];
    for q in h + 1..=h + 3 {
        let x = c.chain_at(l, q).unwrap();
        let a = author(&c, l, q);
        assert!(
            a == l || a == f,
            "seq {q}: an up member built it: {}",
            c.diag()
        );
        built[a] += 1;
        assert_eq!(
            signers(&c, q, &x),
            HashSet::from([MEMBERS[l], MEMBERS[f]]),
            "seq {q}: the follower's live share and the leader's cosign"
        );
    }
    for a in [l, f] {
        assert!(
            cosign_ok(&c, a) >= built[a],
            "node {a} cosigned each batch it built"
        );
        let st = c.nodes[a].f.cosign_status();
        assert!(st.cosigned >= built[a] && st.stale == 0, "node {a}: {st:?}");
    }
    c.world.check();
}

/// The late-share shape: node 0 (A) builds X at N, node 1 (B) applies it live and signs, and B's share
/// reaches A only after X left the live window on A's clock AND after A answered a member's head report
/// with MAY_SIGN 0 for X (gen15 G6: that report sealed A's promise never to cosign X; without it A
/// cosigns the late share). A's cosign is refused (-262) once, never asked again, and A relays B's
/// share to the members at once. Returns N, X, A's announcement gossip
/// and what A published after the refusal (the relay).
async fn late_share(c: &mut Cluster) -> (u64, LogRecord, Bus, Bus) {
    let n = c.head(0).seq + 1;
    let t = c.head(0).term;
    let (c0, ok0) = (calls(c, 0), cosign_ok(c, 0));
    let (x, xm) = build(c, 0, t).await;
    deliver_to(c, &xm, 1).await;
    assert_eq!(step(c, 1).await, Step::Applied { seq: n });
    let bm = take_bus(c);
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    assert_eq!(
        c.nodes[0].enc.head_report_may_sign(),
        Ok(0),
        "A reports MAY_SIGN 0 for its stale, unsigned X (and promises)"
    );
    deliver_to(c, &shares_only(&bm), 0).await;
    assert_eq!((calls(c, 0) - c0, cosign_ok(c, 0) - ok0), (1, 0));
    let st = c.nodes[0].f.cosign_status();
    assert_eq!(
        (
            st.state,
            st.stale,
            st.last_stale_seq,
            st.last_refusal,
            st.relayed
        ),
        ("stale", 1, Some(n), Some(rc::COSIGN_STALE), 1),
        "{st:?}"
    );
    let relay = shares_only(&take_bus(c));
    assert_eq!(relay.len(), 1, "A relays B's share at once");
    assert!(
        matches!(&relay[0], (0, LogGossip::Applied { seq, share, .. }) if *seq == n && share.starts_with(&hex::encode(pk(MEMBERS[1])))),
        "the relay is B's share: {relay:?}"
    );
    // never asked again: not on the next steps, not on a re-sent share
    for _ in 0..3 {
        step(c, 0).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        deliver_to(c, &shares_only(&bm), 0).await;
    }
    assert_eq!(calls(c, 0) - c0, 1, "asked once");
    assert!(
        !c.nodes[0]
            .f
            .take_alarms()
            .iter()
            .any(|a| matches!(a, Alarm::CosignRefused { .. })),
        "a stale batch is not an error"
    );
    take_bus(c);
    (n, x, xm, relay)
}

/// RED: the late share without the witnessed apply (the relay lost; C gets only the record). C cannot
/// apply X live and finds no certificate; B signed X and holds it, so A's NACK round stays one short:
/// the seq does not move.
#[tokio::test]
async fn red_a_late_share_without_a_witness_stalls_the_seq() {
    let (mut c, _) = settled().await;
    let (n, x, xm, _relay) = late_share(&mut c).await;
    deliver_to(&mut c, &xm, 2).await;
    assert_eq!(
        step(&mut c, 2).await,
        Step::Wait("stale: no quorum certificate yet")
    );
    assert_eq!(c.head(2).seq, n - 1);
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(1)).await);
    let a = c.nodes[0].f.abandon_status();
    assert_eq!(
        (a.state, a.nacks_collected, a.last_refusal),
        ("short", 1, Some(rc::NACK_HEAD)),
        "B signed X and refuses a NACK: {a:?}"
    );
    assert!(c.world.quorate(n).is_empty() && c.cert_at(0, n).is_none());
    assert_eq!(signers(&c, n, &x.chain_hash), HashSet::from([MEMBERS[1]]));
    c.world.check();
}

/// GREEN: the same shape with the relay. C applies X on B's share (the witnessed apply), signs, and X is
/// certified everywhere: B's live share and C's witnessed one.
#[tokio::test]
async fn a_late_share_certifies_through_the_witness() {
    let (mut c, _) = settled().await;
    let (n, x, xm, relay) = late_share(&mut c).await;
    deliver_to(&mut c, &relay, 2).await;
    assert!(
        c.sh.books[2].holds(n, &x.chain_hash),
        "C holds a witness for X"
    );
    deliver_to(&mut c, &xm, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    assert_eq!(c.nodes[2].f.cosign_status().witnessed, 1);
    let cm = shares_only(&take_bus(&c));
    for j in [0, 1] {
        deliver_to(&mut c, &cm, j).await;
    }
    for j in 0..3 {
        assert!(
            c.cert_at(j, n).is_some(),
            "node {j} stores X's certificate: {}",
            c.diag()
        );
    }
    assert_eq!(
        signers(&c, n, &x.chain_hash),
        HashSet::from([MEMBERS[1], MEMBERS[2]])
    );
    assert!(
        !c.sh.books[2].holds(n, &x.chain_hash),
        "applied: no longer a witness"
    );
    c.world.check();
}

/// The residual ordering is avoided: C holds the relayed share but its disk is slow and it has not
/// stepped yet when A's NACK round starts (2 x LAG). C's NACK server declines (it would otherwise sign a
/// NACK and then refuse its own witnessed apply, -242), so C applies X on the share when it steps.
#[tokio::test]
async fn a_held_witness_is_not_pre_empted_by_a_nack() {
    let (mut c, _) = settled().await;
    let (n, x, xm, relay) = late_share(&mut c).await;
    deliver_to(&mut c, &relay, 2).await;
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(1)).await);
    let a = c.nodes[0].f.abandon_status();
    assert_eq!((a.state, a.nacks_collected), ("short", 0), "{a:?}");
    assert!(
        !c.world
            .nacked
            .lock()
            .unwrap()
            .contains_key(&(n, x.chain_hash)),
        "nobody NACKed X"
    );
    assert_eq!(c.nodes[2].f.cosign_status().nacks_declined, 1);
    deliver_to(&mut c, &xm, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    let cm = shares_only(&take_bus(&c));
    deliver_to(&mut c, &cm, 0).await;
    assert!(c.cert_at(0, n).is_some() && c.cert_at(2, n).is_some());
    c.world.check();
}

/// The residual itself, when the share comes too late: C NACKed X before the relayed share reached it.
/// Its witnessed apply is refused (-242): an alarm, the witness is dropped, and no tight loop (later
/// steps do not hand the enclave the share again).
#[tokio::test]
async fn a_nack_signed_before_the_share_is_an_alarm_and_not_retried() {
    let (mut c, _) = settled().await;
    let (n, x, xm, relay) = late_share(&mut c).await;
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(1)).await);
    assert!(
        c.world
            .nacked
            .lock()
            .unwrap()
            .contains_key(&(n, x.chain_hash)),
        "C NACKed X"
    );
    deliver_to(&mut c, &relay, 2).await;
    deliver_to(&mut c, &xm, 2).await;
    assert!(matches!(step(&mut c, 2).await, Step::Wait(_)));
    assert!(c.nodes[2].f.take_alarms().contains(&Alarm::WitnessRefused {
        seq: n,
        code: rc::LOG_REFUSED
    }));
    assert!(
        !c.sh.books[2].holds(n, &x.chain_hash),
        "the witness is dropped"
    );
    let refusals = c.nodes[2].f.cosign_status().witness_refusals;
    for _ in 0..3 {
        step(&mut c, 2).await;
    }
    assert_eq!(
        c.nodes[2].f.cosign_status().witness_refusals,
        refusals,
        "not retried"
    );
    assert_eq!(c.head(2).seq, n - 1);
    c.world.check();
}

/// The model enclave keeps every cosign guard (each probed on its own): only the author, only over
/// its head, only against another member's verified share over that batch, only inside the horizon,
/// only while live. A guard that held nothing would let one of these sign.
#[tokio::test]
async fn the_model_enclave_refuses_each_cosign_guard() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let v = view_of(&x.chain_hash);
    let d = applied_digest(n, t, &x.chain_hash, &v);
    let b_share = sig_entry(MEMBERS[1], &d);
    let a = &c.nodes[0].enc;
    let prev = record(MEMBERS[0], batch(h, 0, &[0; 32], t));
    for (what, batch_, auth, share, want) in [
        (
            "not its head",
            &prev.batch,
            &prev.sig_bundle,
            &b_share,
            rc::COSIGN_NOT_HEAD,
        ),
        (
            "its own share as the witness",
            &x.batch,
            &x.sig_bundle,
            &sig_entry(MEMBERS[0], &d),
            rc::COSIGN_SELF,
        ),
        (
            "a share over another view",
            &x.batch,
            &x.sig_bundle,
            &sig_entry(MEMBERS[1], &applied_digest(n, t, &x.chain_hash, &[1; 32])),
            rc::BAD_SIG,
        ),
        (
            "an authorship signature that is not one",
            &x.batch,
            &b_share,
            &b_share,
            rc::BAD_SIG,
        ),
    ] {
        assert_eq!(Sim::cosign(a, batch_, auth, share), Err(want), "{what}");
    }
    // B holds X as its head; asked to cosign it, B is not its author
    assert_eq!(
        Sim::cosign(&c.nodes[1].enc, &x.batch, &x.sig_bundle, &b_share),
        Err(rc::COSIGN_NOT_OWN)
    );
    // inside a horizon that closes N (or pins another batch there)
    for pin in [Pin::Closed, Pin::One([7; 32])] {
        a.restart_with_horizon(Horizon { hi: n, pin });
        assert_eq!(
            Sim::cosign(a, &x.batch, &x.sig_bundle, &b_share),
            Err(rc::HORIZON),
            "{pin:?}"
        );
    }
    for pin in [Pin::Free, Pin::One(x.chain_hash)] {
        a.st.lock().unwrap().horizon = Some(Horizon { hi: n, pin });
        assert!(Horizon { hi: n, pin }.allows(n, &x.chain_hash), "{pin:?}");
    }
    assert!(
        !Horizon {
            hi: n,
            pin: Pin::Free
        }
        .allows(h, &x.chain_hash),
        "below hi: never"
    );
    a.st.lock().unwrap().horizon = None;
    assert!(c.world.quorate(n).is_empty(), "nothing signed by a refusal");
    // the genuine cosign signs, and records SIGNED (the holder then never retires it)
    assert!(Sim::cosign(a, &x.batch, &x.sig_bundle, &b_share).is_ok());
    assert_eq!(c.world.quorate(n), vec![x.chain_hash]);
    assert!(a.st().signed.contains(&(n, x.chain_hash)));
    // stale: a fresh batch on a head past its window
    let (mut c, _) = settled().await;
    let t = c.head(0).term;
    let (y, ym) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &ym, 1).await;
    let ny = y.seq;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: ny });
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    let vy = view_of(&y.chain_hash);
    let share = sig_entry(MEMBERS[1], &applied_digest(ny, t, &y.chain_hash, &vy));
    // gen15 G6: a promise (a MAY_SIGN 0 head report) refuses the cosign, not the clock
    assert_eq!(c.nodes[0].enc.head_report_may_sign(), Ok(0));
    assert_eq!(
        Sim::cosign(&c.nodes[0].enc, &y.batch, &y.sig_bundle, &share),
        Err(rc::COSIGN_STALE)
    );
    // stale but never promised: cosigned on the late share (the late-share liveness case)
    let (mut c, _) = settled().await;
    let t = c.head(0).term;
    let (z, zm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &zm, 1).await;
    let nz = z.seq;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: nz });
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    let vz = view_of(&z.chain_hash);
    let share = sig_entry(MEMBERS[1], &applied_digest(nz, t, &z.chain_hash, &vz));
    assert!(Sim::cosign(&c.nodes[0].enc, &z.batch, &z.sig_bundle, &share).is_ok());
    // a head it signed is never promised: MAY_SIGN 1
    assert_eq!(c.nodes[0].enc.head_report_may_sign(), Ok(1));
}

/// An enclave view of node 0 whose cosign answers the scripted codes first (then the model's).
struct Forced {
    sim: Arc<Sim>,
    codes: Mutex<VecDeque<LogError>>,
    calls: Mutex<u64>,
    /// what a WITNESSED apply answers first (then the model's), and how many were made
    witness_codes: Mutex<VecDeque<LogError>>,
    witnessed: Mutex<u64>,
}

#[async_trait]
impl Enclave for Forced {
    async fn head(&self) -> Result<Head, LogError> {
        <Sim as Enclave>::head(&self.sim).await
    }
    async fn view(&self) -> Result<crate::log_client::View, LogError> {
        <Sim as Enclave>::view(&self.sim).await
    }
    async fn apply(&self, i: &ApplyInput<'_>) -> Result<Applied, LogError> {
        if i.witness.is_some() {
            *self.witnessed.lock().unwrap() += 1;
            if let Some(e) = self.witness_codes.lock().unwrap().pop_front() {
                return Err(e);
            }
        }
        <Sim as Enclave>::apply(&self.sim, i).await
    }
    async fn check_applied(
        &self,
        seq: u64,
        term: u64,
        chain: &[u8; 32],
        view: &[u8; 32],
        bundle: &[u8],
        quorum: bool,
    ) -> Result<(), LogError> {
        <Sim as Enclave>::check_applied(&self.sim, seq, term, chain, view, bundle, quorum).await
    }
    async fn cosign(&self, batch: &[u8], auth: &[u8], share: &[u8]) -> Result<Vec<u8>, LogError> {
        *self.calls.lock().unwrap() += 1;
        if let Some(e) = self.codes.lock().unwrap().pop_front() {
            return Err(e);
        }
        <Sim as Enclave>::cosign(&self.sim, batch, auth, share).await
    }
}

/// Node 0 builds X at N and node 1 applies it live; node 1's share is handed to node 0's follower over
/// an enclave view whose cosign answers `first` first. Returns the cluster, N, the view and node 1's
/// share gossip.
async fn witness_with(first: LogError) -> (Cluster, u64, Forced, Vec<(usize, LogGossip)>) {
    let (mut c, h) = settled().await;
    let t = c.head(0).term;
    let (_, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: h + 1 });
    let bm = shares_only(&take_bus(&c));
    let fe = Forced {
        sim: c.nodes[0].enc.clone(),
        codes: Mutex::new(VecDeque::from([first])),
        calls: Mutex::new(0),
        witness_codes: Mutex::new(VecDeque::new()),
        witnessed: Mutex::new(0),
    };
    hand_shares(&mut c, &fe, &bm, Instant::now()).await;
    (c, h + 1, fe, bm)
}

/// Node 0's follower takes `msgs` over `fe` and runs its cosign step at `now`.
async fn hand_shares(c: &mut Cluster, fe: &Forced, msgs: &[(usize, LogGossip)], now: Instant) {
    for (from, g) in msgs {
        let parsed = parse_gossip(&serde_json::to_vec(g).unwrap()).unwrap();
        let author = c.sh.ids[*from];
        let n = &mut c.nodes[0];
        n.f.on_inbound(
            fe,
            LogInbound {
                author,
                msg: parsed,
            },
        )
        .await;
    }
    let n = &mut c.nodes[0];
    n.f.cosign_pending(fe, &n.net, now).await;
}

/// -257 / -258: an error. An alarm, the batch is never asked about again (not on a re-sent share,
/// not after the retry period), and nothing is published.
#[tokio::test]
async fn not_its_head_or_not_its_own_is_an_alarm_and_never_retried() {
    for code in [rc::COSIGN_NOT_HEAD, rc::COSIGN_NOT_OWN] {
        let (mut c, n, fe, bm) = witness_with(err(code)).await;
        assert_eq!(*fe.calls.lock().unwrap(), 1);
        assert!(
            c.nodes[0]
                .f
                .take_alarms()
                .contains(&Alarm::CosignRefused { seq: n, code }),
            "{code}"
        );
        let st = c.nodes[0].f.cosign_status();
        assert_eq!((st.state, st.last_refusal), ("refused", Some(code)));
        tokio::time::sleep(Duration::from_millis(120)).await;
        hand_shares(&mut c, &fe, &bm, Instant::now() + Duration::from_secs(1)).await;
        assert_eq!(*fe.calls.lock().unwrap(), 1, "{code}: never asked again");
        assert!(take_bus(&c).is_empty(), "{code}: nothing published");
        assert!(c.cert_at(0, n).is_none());
    }
}

/// -259 (the host handed its own share) is an alarm; that witness is dropped and the next share of
/// another member is used. A share that does not verify (BAD_SIG) is dropped the same way, without an
/// alarm.
#[tokio::test]
async fn a_refused_witness_is_dropped_and_the_next_share_is_used() {
    for code in [rc::COSIGN_SELF, rc::BAD_SIG] {
        let (mut c, n, fe, bm) = witness_with(err(code)).await;
        let alarmed = c.nodes[0]
            .f
            .take_alarms()
            .contains(&Alarm::CosignRefused { seq: n, code });
        assert_eq!(alarmed, code == rc::COSIGN_SELF, "{code}");
        assert_eq!(c.nodes[0].f.cosign_status().state, "waiting");
        // the same call again without a new share: nothing to cosign against
        let now = Instant::now() + Duration::from_secs(1);
        let nn = &mut c.nodes[0];
        nn.f.cosign_pending(&fe, &nn.net, now).await;
        assert_eq!(*fe.calls.lock().unwrap(), 1, "{code}: no witness, no call");
        // the member's share again (a re-send): cosigned, published, certified
        hand_shares(&mut c, &fe, &bm, Instant::now()).await;
        assert_eq!(*fe.calls.lock().unwrap(), 2, "{code}");
        assert_eq!(c.nodes[0].f.cosign_status().state, "cosigned");
        assert!(c.cert_at(0, n).is_some(), "{code}: certified");
        assert!(
            take_bus(&c)
                .iter()
                .any(|(f, g)| *f == 0 && matches!(g, LogGossip::Applied { seq, .. } if *seq == n)),
            "{code}: the leader's share is published"
        );
        c.world.check();
    }
}

/// A call that did not run, the enclave amnesic, or inside its horizon (-260): retried, but only after
/// the retry period (never in a tight loop), and cosigned once the enclave answers.
#[tokio::test]
async fn a_call_that_did_not_run_is_retried_after_the_period() {
    for first in [
        LogError::Enclave(LogOutcome::NotRun),
        LogError::Transport("down".into()),
        err(rc::AMNESIC),
        err(rc::HORIZON),
    ] {
        let what = format!("{first:?}");
        let (mut c, n, fe, _) = witness_with(first).await;
        assert_eq!(c.nodes[0].f.cosign_status().state, "retrying", "{what}");
        let t0 = Instant::now();
        let nn = &mut c.nodes[0];
        nn.f.cosign_pending(&fe, &nn.net, t0).await;
        assert_eq!(
            *fe.calls.lock().unwrap(),
            1,
            "{what}: not before the period"
        );
        nn.f.cosign_pending(&fe, &nn.net, t0 + Duration::from_millis(150))
            .await;
        assert_eq!(*fe.calls.lock().unwrap(), 2, "{what}: after it");
        assert_eq!(c.nodes[0].f.cosign_status().state, "cosigned", "{what}");
        assert!(c.cert_at(0, n).is_some(), "{what}");
    }
}

/// -260 on the follow path: a member restarted with a horizon that closes N refuses to apply N live.
/// Its follower fetches the certificate (the leader and the third member certified N: the third's
/// live share and the leader's cosign) and catches up with it; it signs nothing at N.
#[tokio::test]
async fn inside_its_horizon_a_member_catches_up_with_a_certificate() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    c.nodes[1].enc.restart_with_horizon(Horizon {
        hi: n,
        pin: Pin::Closed,
    });
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    // before any certificate exists: refused live, nothing to catch up with yet
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(
        step(&mut c, 1).await,
        Step::Wait("inside the signing horizon: no quorum certificate yet")
    );
    assert_eq!(c.head(1).seq, h);
    // C applies live and shares; A cosigns; A's share reaches C
    deliver_to(&mut c, &xm, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    let cm = take_bus(&c);
    deliver_to(&mut c, &shares_only(&cm), 0).await;
    let am = take_bus(&c);
    deliver_to(&mut c, &shares_only(&am), 2).await;
    assert!(c.cert_at(0, n).is_some() && c.cert_at(2, n).is_some());
    // B: -260 again, then the fetched certificate catches it up
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    assert_eq!(c.head(1).chain, x.chain_hash);
    assert!(c.cert_at(1, n).is_some(), "stored with the record");
    assert_eq!(
        signers(&c, n, &x.chain_hash),
        HashSet::from([MEMBERS[0], MEMBERS[2]]),
        "B signed nothing inside its horizon"
    );
    c.world.check();
}

/// -261: a holder whose enclave signed its head batch never retires it. The first refusal is reported
/// and no further NACK round runs for that batch (the members are not asked again).
#[tokio::test]
async fn a_signed_head_is_never_retired_and_not_asked_about_again() {
    let (mut c, _) = settled().await;
    let x = hold_own(&mut c, 0).await;
    // the enclave's SIGNED record for its head
    c.nodes[0]
        .enc
        .st
        .lock()
        .unwrap()
        .signed
        .insert((x.seq, x.chain_hash));
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(1)).await);
    let a = c.nodes[0].f.abandon_status();
    assert_eq!(
        (a.state, a.last_refusal),
        ("signed", Some(rc::ABANDON_SIGNED)),
        "{a:?}"
    );
    assert_eq!(*c.nodes[0].enc.abandon_calls.lock().unwrap(), 1);
    let asked = *c.sh.nack_asks.lock().unwrap();
    for k in 2..5u32 {
        assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(250) * k).await);
    }
    assert_eq!(
        *c.sh.nack_asks.lock().unwrap(),
        asked,
        "no member asked again"
    );
    assert_eq!(*c.nodes[0].enc.abandon_calls.lock().unwrap(), 1);
    assert_eq!(c.nodes[0].f.abandon_status().state, "signed");
    assert!(!c.head(0).fenced);
}

/// The leader's process restarts after committing X and before the follower's share reaches it (the
/// enclave did not restart). The new follower process knows its member key from the configuration and
/// cosigns its stored head batch on the share; without the key it could not tell the batch is its own.
#[tokio::test]
async fn after_a_process_restart_the_leader_cosigns_its_stored_head() {
    for with_key in [true, false] {
        let (mut c, h) = settled().await;
        let n = h + 1;
        let t = c.head(0).term;
        let (_, xm) = build(&mut c, 0, t).await;
        deliver_to(&mut c, &xm, 1).await;
        assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
        let bm = shares_only(&take_bus(&c));
        let c0 = calls(&c, 0);
        let cfg = FollowerCfg {
            cert_sweep: Duration::from_millis(100),
            ..FollowerCfg::default()
        };
        let peers: Vec<PeerId> = vec![c.sh.ids[1], c.sh.ids[2]];
        let mut f = Follower::new(cfg, peers, LogStore::open(&c.sh.dirs[0]).unwrap());
        if with_key {
            f.set_own_key(pk(MEMBERS[0]));
        }
        f.set_witness_book(c.sh.books[0].clone());
        c.nodes[0].f = f;
        deliver_to(&mut c, &bm, 0).await;
        assert_eq!(
            calls(&c, 0) - c0,
            u64::from(with_key),
            "with key {with_key}"
        );
        assert_eq!(c.cert_at(0, n).is_some(), with_key, "with key {with_key}");
        c.world.check();
    }
}

/// The model enclave keeps every witnessed-apply guard (each on its own): never its own share, never a
/// share that does not verify over the batch and view, never with a certificate, never outside the
/// horizon; without a witness a stale batch stays STALE.
#[tokio::test]
async fn the_model_enclave_refuses_each_witness_guard() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    let v = view_of(&x.chain_hash);
    let d = applied_digest(n, t, &x.chain_hash, &v);
    let b = sig_entry(MEMBERS[1], &d);
    let apply = |w: Option<Vec<u8>>, cert: Vec<u8>, view: [u8; 32]| {
        let enc = c.nodes[2].enc.clone();
        let x = x.clone();
        async move {
            let input = ApplyInput {
                batch: &x.batch,
                quote_blob: &x.quote_blob,
                market_id: x.market_id,
                side_blobs: &[],
                sig_bundle: &x.sig_bundle,
                cert_bundle: &cert,
                cert_view: Some(&view),
                witness: w.as_deref(),
            };
            <Sim as Enclave>::apply(&enc, &input).await.map(|_| ())
        }
    };
    let code = |r: Result<(), LogError>| match r {
        Err(LogError::Enclave(o)) => Some(o),
        _ => None,
    };
    assert_eq!(
        code(apply(None, vec![], v).await),
        Some(LogOutcome::Transient(rc::STALE)),
        "no witness"
    );
    assert_eq!(
        code(apply(Some(sig_entry(MEMBERS[2], &d)), vec![], v).await),
        Some(LogOutcome::Refused(rc::WITNESS_SELF)),
        "its own share"
    );
    let other_view = sig_entry(MEMBERS[1], &applied_digest(n, t, &x.chain_hash, &[1; 32]));
    assert_eq!(
        code(apply(Some(other_view), vec![], v).await),
        Some(LogOutcome::Transient(rc::BAD_SIG)),
        "a share over another view"
    );
    assert_eq!(
        code(apply(Some(b.clone()), vec![4, 5], v).await),
        Some(LogOutcome::Refused(rc::BAD_INPUT)),
        "with a certificate"
    );
    c.nodes[2].enc.restart_with_horizon(Horizon {
        hi: n,
        pin: Pin::Closed,
    });
    assert_eq!(
        code(apply(Some(b.clone()), vec![], v).await),
        Some(LogOutcome::Transient(rc::HORIZON)),
        "outside the horizon"
    );
    c.nodes[2].enc.st.lock().unwrap().horizon = None;
    assert!(c.world.quorate(n).is_empty(), "nothing signed by a refusal");
    assert!(
        apply(Some(b), vec![], v).await.is_ok(),
        "the genuine witness"
    );
    assert_eq!(
        signers(&c, n, &x.chain_hash),
        HashSet::from([MEMBERS[1], MEMBERS[2]]),
        "C signed on B's share: certified"
    );
    c.world.check();
}

/// The host's reaction to a refused witnessed apply, each on its own: -264 (its own share) and a share
/// that does not verify are alarms and drop that witness (never handed in again); the horizon (-260)
/// keeps it for the next step (no alarm), which then applies.
#[tokio::test]
async fn a_refused_witness_is_an_alarm_or_waits() {
    for (first, alarm, kept) in [
        (err(rc::WITNESS_SELF), true, false),
        (err(rc::BAD_SIG), true, false),
        (err(rc::HORIZON), false, true),
    ] {
        let what = format!("{first:?}");
        let code = match &first {
            LogError::Enclave(LogOutcome::Refused(c) | LogOutcome::Transient(c)) => *c,
            _ => unreachable!(),
        };
        let (mut c, _) = settled().await;
        let (n, x, xm, relay) = late_share(&mut c).await;
        let fe = Forced {
            sim: c.nodes[2].enc.clone(),
            codes: Mutex::new(VecDeque::new()),
            calls: Mutex::new(0),
            witness_codes: Mutex::new(VecDeque::from([first])),
            witnessed: Mutex::new(0),
        };
        for (from, g) in relay.iter().chain(xm.iter()) {
            let parsed = parse_gossip(&serde_json::to_vec(g).unwrap()).unwrap();
            let author = c.sh.ids[*from];
            let nn = &mut c.nodes[2];
            nn.f.on_inbound(
                &fe,
                LogInbound {
                    author,
                    msg: parsed,
                },
            )
            .await;
        }
        let nn = &mut c.nodes[2];
        assert!(
            matches!(nn.f.step(&fe, &nn.net, Instant::now()).await, Step::Wait(_)),
            "{what}"
        );
        assert_eq!(
            c.nodes[2]
                .f
                .take_alarms()
                .contains(&Alarm::WitnessRefused { seq: n, code }),
            alarm,
            "{what}"
        );
        assert_eq!(c.sh.books[2].holds(n, &x.chain_hash), kept, "{what}");
        let nn = &mut c.nodes[2];
        let again = nn.f.step(&fe, &nn.net, Instant::now()).await;
        if kept {
            assert_eq!(again, Step::Applied { seq: n }, "{what}");
            assert_eq!(*fe.witnessed.lock().unwrap(), 2, "{what}");
        } else {
            assert!(matches!(again, Step::Wait(_)), "{what}");
            assert_eq!(
                *fe.witnessed.lock().unwrap(),
                1,
                "{what}: never handed in again"
            );
        }
        c.world.check();
    }
}

/// Never its own share: C receives its own share over X (relayed back by a member) before it applied X.
/// It is not a witness there: C's NACK server still asks its enclave, and C's step never hands it in
/// (the enclave would refuse it, -264).
#[tokio::test]
async fn its_own_share_is_never_its_witness() {
    let (mut c, _) = settled().await;
    let (n, x, xm, relay) = late_share(&mut c).await;
    let LogGossip::Applied { term, view, .. } = &relay[0].1 else {
        unreachable!()
    };
    let v: [u8; 32] = hex::decode(view).unwrap().try_into().unwrap();
    let own = hex::encode(sig_entry(
        MEMBERS[2],
        &applied_digest(n, *term, &x.chain_hash, &v),
    ));
    let mut forged = relay.clone();
    if let (_, LogGossip::Applied { share, .. }) = &mut forged[0] {
        *share = own;
    }
    deliver_to(&mut c, &forged, 2).await;
    assert!(
        !c.sh.books[2].holds(n, &x.chain_hash),
        "its own share is no witness"
    );
    deliver_to(&mut c, &xm, 2).await;
    assert_eq!(
        step(&mut c, 2).await,
        Step::Wait("stale: no quorum certificate yet")
    );
    assert_eq!(
        c.nodes[2].f.cosign_status().witness_refusals,
        0,
        "never handed in"
    );
    // the genuine relayed share still serves
    deliver_to(&mut c, &relay, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    c.world.check();
}

/// The producer path: C becomes the producer for a higher term while X (stale on its clock, no
/// certificate) is the members' batch at the next seq and C holds B's relayed share. The build gate
/// adopts X on that share (signed, so X certifies) instead of building a competing batch at N.
#[tokio::test]
async fn a_new_producer_adopts_the_stale_batch_on_its_witness() {
    let (mut c, _) = settled().await;
    let (n, x, _xm, relay) = late_share(&mut c).await;
    let t = c.head(0).term;
    let nn = &mut c.nodes[2];
    assert!(
        matches!(
            nn.f.prepare_build(&*nn.enc, &nn.net, t + 1, Instant::now())
                .await,
            BuildGate::Hold(_)
        ),
        "no witness yet: X is stale here and nothing is adopted"
    );
    deliver_to(&mut c, &relay, 2).await;
    let nn = &mut c.nodes[2];
    assert_eq!(
        nn.f.prepare_build(&*nn.enc, &nn.net, t + 1, Instant::now() + LAG)
            .await,
        BuildGate::Adopted { seq: n }
    );
    assert_eq!(c.nodes[2].f.cosign_status().witnessed, 1);
    let cm = shares_only(&take_bus(&c));
    deliver_to(&mut c, &cm, 0).await;
    assert!(
        c.cert_at(0, n).is_some() && c.cert_at(2, n).is_some(),
        "{}",
        c.diag()
    );
    assert_eq!(
        signers(&c, n, &x.chain_hash),
        HashSet::from([MEMBERS[1], MEMBERS[2]])
    );
    c.world.check();
}

#[async_trait]
impl crate::log_node::HeadReportEnclave for Sim {
    /// A v5-sized report: the head (seq, term, chain) at the enclave's offsets and MAY_SIGN at 136 (the
    /// rest, signature included, is not read by the host).
    async fn head_report(&self, _challenge: &[u8; 32]) -> Result<Vec<u8>, LogError> {
        let m = self.head_report_may_sign().map_err(err)?;
        let st = self.st();
        let mut r = vec![0u8; crate::log_transport::HEAD_REPORT_LEN_V5];
        r[..8].copy_from_slice(&st.seq.to_be_bytes());
        r[8..16].copy_from_slice(&st.term.to_be_bytes());
        r[16..48].copy_from_slice(&st.chain);
        r[136] = m;
        Ok(r)
    }
    async fn cosign(&self, batch: &[u8], auth: &[u8], share: &[u8]) -> Result<Vec<u8>, LogError> {
        <Sim as Enclave>::cosign(self, batch, auth, share).await
    }
}

/// R1's shape: node 0 (A) builds X at N, node 1 (B) applies it live, and B's share reaches A's
/// follower (held as the witness for A's cosign) but A's cosign round has not run yet; then X leaves
/// the live window on A's clock. Returns the cluster, N and X's chain hash.
async fn share_held_then_stale() -> (Cluster, u64, [u8; 32]) {
    let (mut c, _) = settled().await;
    let n = c.head(0).seq + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let bm = shares_only(&take_bus(&c));
    for (from, g) in &bm {
        let parsed = parse_gossip(&serde_json::to_vec(g).unwrap()).unwrap();
        let author = c.sh.ids[*from];
        let nd = &mut c.nodes[0];
        nd.f.on_inbound(
            &*nd.enc,
            LogInbound {
                author,
                msg: parsed,
            },
        )
        .await;
    }
    let pend = c.nodes[0].f.cosign_book().pending();
    assert_eq!(
        pend.iter().map(|p| p.seq).collect::<Vec<_>>(),
        vec![n],
        "B's share is held for A's cosign"
    );
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    (c, n, x.chain_hash)
}

/// R1: a member's head-report request reaches A while B's share is held: A's head-report server
/// cosigns X FIRST (the enclave records SIGNED), so the report says MAY_SIGN 1 and nothing is
/// promised; A's cosign round then publishes its share and X certifies. Fails if the report (and with
/// it the promise) comes before the cosign.
#[tokio::test]
async fn r1_a_held_share_is_cosigned_before_a_head_report_can_promise() {
    let (mut c, n, x) = share_held_then_stale().await;
    let book = c.nodes[0].f.cosign_book();
    let r = crate::log_node::head_report_after_cosigns(&*c.nodes[0].enc, &book, &[7; 32]).await;
    assert_eq!(
        r.as_ref().and_then(|r| r.get(136).copied()),
        Some(1),
        "MAY_SIGN 1: X was cosigned before the report"
    );
    assert_eq!(book.promised(), None, "no promise noted");
    let st = c.nodes[0].enc.st();
    assert!(
        st.promised.is_empty(),
        "no promise sealed: {:?}",
        st.promised
    );
    assert!(st.signed.contains(&(n, x)), "SIGNED before the report");
    let nd = &mut c.nodes[0];
    nd.f.cosign_pending(&*nd.enc, &nd.net, Instant::now()).await;
    assert_eq!(c.nodes[0].f.cosign_status().state, "cosigned");
    assert!(
        c.cert_at(0, n).is_some(),
        "X certifies on A's share and B's"
    );
    assert!(c.nodes[0].f.cosign_book().pending().is_empty());
    c.world.check();
}

/// RED for R1: the same shape with the report answered BEFORE the cosign (no R1): A promises (MAY_SIGN
/// 0 for its stale X), its cosign of B's share is then refused (-262), and X does not certify here.
#[tokio::test]
async fn red_without_r1_the_report_promises_first_and_the_cosign_is_refused() {
    let (mut c, n, x) = share_held_then_stale().await;
    assert_eq!(c.nodes[0].enc.head_report_may_sign(), Ok(0));
    assert!(c.nodes[0].enc.st().promised.contains(&(n, x)));
    let nd = &mut c.nodes[0];
    nd.f.cosign_pending(&*nd.enc, &nd.net, Instant::now()).await;
    let st = c.nodes[0].f.cosign_status();
    assert_eq!(
        (st.state, st.last_refusal),
        ("stale", Some(rc::COSIGN_STALE))
    );
    assert!(c.cert_at(0, n).is_none());
}

/// R1 with nothing held: the report alone (no cosign call).
#[tokio::test]
async fn r1_with_no_held_share_the_report_alone() {
    let (c, _) = settled().await;
    let before = calls(&c, 0);
    let book = c.nodes[0].f.cosign_book();
    assert!(book.pending().is_empty());
    let r = crate::log_node::head_report_after_cosigns(&*c.nodes[0].enc, &book, &[7; 32]).await;
    assert!(r.is_some());
    assert_eq!(calls(&c, 0), before, "no cosign asked");
}

/// gen15 G6 (O2), the tie: node 0 (A) holds its own X at N, node 2 (C) builds the competing Y at N in a
/// higher term, and node 1 (B) applies Y live. B's share over Y reaches A: A keeps it as a witness
/// although it is at A's own head seq (a competing batch), so A's NACK server declines a NACK over Y
/// (a NACK signed first would bar A from ever applying Y on that share).
#[tokio::test]
async fn o2_a_share_over_a_competing_batch_at_its_head_seq_is_kept_as_a_witness() {
    let (mut c, h) = settled().await;
    let t = c.head(0).term;
    let x = hold_own(&mut c, 0).await;
    assert_eq!(x.seq, h + 1);
    let (y, ym) = build(&mut c, 2, t + 1).await;
    assert_eq!(y.seq, h + 1);
    assert_ne!(y.chain_hash, x.chain_hash);
    deliver_to(&mut c, &ym, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: h + 1 });
    let bm = shares_only(&take_bus(&c));
    assert!(!bm.is_empty(), "B shares Y");
    deliver_to(&mut c, &bm, 0).await;
    let book = c.nodes[0].f.witness_book();
    assert!(
        book.holds_for(&y.batch),
        "A holds B's share over the competing Y at its head seq"
    );
    assert!(book.declines_nack(&y.batch), "A's NACK server declines Y");
    assert!(!book.holds_for(&x.batch), "never a witness over its own X");
}

/// gen15 G6 (O3): a member holding its head batch with its OWN share out (it applied it live and
/// signed) is never put through a NACK round: its enclave never retires that head (-261), so no member
/// is asked and the enclave's abandon is not called.
#[tokio::test]
async fn o3_a_head_this_node_shared_gets_no_abandon_round() {
    let (mut c, h) = settled().await;
    let t = c.head(0).term;
    let (_x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: h + 1 });
    take_bus(&c); // B's share reaches nobody: X stays uncertified
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 1, t0).await);
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    let later = t0 + 2 * LAG + Duration::from_millis(100);
    assert!(!try_abandon_at(&mut c, 1, later).await);
    assert!(!try_abandon_at(&mut c, 1, later + Duration::from_millis(400)).await);
    assert_eq!(
        c.nodes[1].f.abandon_status().state,
        "signed",
        "B holds its own share over its head"
    );
    assert_eq!(
        *c.sh.nack_asks.lock().unwrap(),
        0,
        "O3: no member asked for a NACK"
    );
    assert_eq!(
        *c.nodes[1].enc.abandon_calls.lock().unwrap(),
        0,
        "O3: the enclave's abandon not called"
    );
}

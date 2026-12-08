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
use super::*;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;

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

/// Every member at one certified head with every node up, then `down` is taken down: the leader and
/// the one other member that is up. Returns (leader, follower, the head seq).
async fn one_member_down(c: &mut Cluster) -> (usize, usize, u64) {
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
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
        c.run_until(Duration::from_millis(400), |c| c.head(l).seq == n
            && c.head(f).seq == n)
            .await,
        "the leader builds N and the member that is up applies it: {}",
        c.diag()
    );
    let x = c.head(l).chain;
    c.run_until(Duration::from_millis(200), |_| false).await;
    assert!(
        c.cert_at(l, n).is_none() && c.cert_at(f, n).is_none(),
        "with one member down, N does not certify: {}",
        c.diag()
    );
    assert!(c.world.quorate(n).is_empty(), "N has one signer");
    assert_eq!(signers(&c, n, &x), HashSet::from([MEMBERS[f]]));
    assert_eq!(c.cosigned(), 0);
    assert_eq!(c.nodes[l].f.cosign_status().state, "retrying");
    // the third member comes back while N is still live and applies it: both followers certify it
    c.set_up(down, true);
    assert!(
        c.run_until(Duration::from_millis(800), |c| c.cert_at(l, n).is_some())
            .await,
        "N certifies once both followers shared: {}",
        c.diag()
    );
    assert_eq!(
        signers(&c, n, &x),
        HashSet::from([MEMBERS[f], MEMBERS[down]]),
        "certified by the two followers, the leader signed nothing"
    );
    c.world.check();
}

/// GREEN: the leader cosigns on the first follower share. With one member down the leader and the
/// member that is up certify every batch, and the log moves on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_cosign_the_leader_and_one_follower_certify_with_a_member_down() {
    let mut c = Cluster::new();
    let (l, f, h) = one_member_down(&mut c).await;
    assert!(
        c.run_until(Duration::from_millis(1000), |c| {
            c.head(l).seq >= h + 3
                && (h + 1..=h + 3).all(|q| c.cert_at(l, q).is_some() && c.cert_at(f, q).is_some())
        })
        .await,
        "three more batches certify with one member down: {}",
        c.diag()
    );
    for q in h + 1..=h + 3 {
        let x = c.chain_at(l, q).unwrap();
        assert_eq!(
            signers(&c, q, &x),
            HashSet::from([MEMBERS[l], MEMBERS[f]]),
            "seq {q}: the follower's live share and the leader's cosign"
        );
    }
    assert!(cosign_ok(&c, l) >= 3);
    let st = c.nodes[l].f.cosign_status();
    assert!(st.cosigned >= 3 && st.stale == 0, "{st:?}");
    c.world.check();
}

/// -262: the only follower share reaches the leader after the batch left the live window on the
/// leader's clock. The enclave refuses once; the host never asks again for that batch, reports it, and
/// raises no alarm (it is not an error). What follows for the leader's head: it signed nothing, so its
/// enclave would retire it, but the member that applied it live holds it and signed it, so that member
/// neither NACKs it (-244) nor ever retires it (-261): the NACK round stays short.
#[tokio::test]
async fn a_stale_batch_is_cosigned_never_and_asked_once() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (c0, ok0) = (calls(&c, 0), cosign_ok(&c, 0));
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let bm = take_bus(&c);
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    deliver_to(&mut c, &shares_only(&bm), 0).await;
    assert_eq!((calls(&c, 0) - c0, cosign_ok(&c, 0) - ok0), (1, 0));
    let st = c.nodes[0].f.cosign_status();
    assert_eq!(
        (st.state, st.stale, st.last_stale_seq, st.last_refusal),
        ("stale", 1, Some(n), Some(rc::COSIGN_STALE)),
        "{st:?}"
    );
    // never asked again: not on the next steps, not on a re-sent share
    for _ in 0..3 {
        step(&mut c, 0).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        deliver_to(&mut c, &shares_only(&bm), 0).await;
    }
    assert_eq!(calls(&c, 0) - c0, 1, "asked once");
    assert!(
        !c.nodes[0]
            .f
            .take_alarms()
            .iter()
            .any(|a| matches!(a, Alarm::CosignRefused { .. })),
        "a stale batch is not an error"
    );
    assert!(c.world.quorate(n).is_empty() && c.cert_at(0, n).is_none());
    // the leader's own head: unsigned, uncertified; the NACK round
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    assert!(!try_abandon_at(&mut c, 0, t0 + 2 * LAG + Duration::from_millis(1)).await);
    let a = c.nodes[0].f.abandon_status();
    assert_eq!(
        (a.state, a.nacks_collected, a.nacks_needed, a.last_refusal),
        ("short", 1, 2, Some(rc::NACK_HEAD)),
        "the member that signed it refuses a NACK: {a:?}"
    );
    assert_eq!(*c.nodes[0].enc.abandon_calls.lock().unwrap(), 0);
    assert_eq!(signers(&c, n, &x.chain_hash), HashSet::from([MEMBERS[1]]));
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
    assert_eq!(
        Sim::cosign(&c.nodes[0].enc, &y.batch, &y.sig_bundle, &share),
        Err(rc::COSIGN_STALE)
    );
}

/// An enclave view of node 0 whose cosign answers the scripted codes first (then the model's).
struct Forced {
    sim: Arc<Sim>,
    codes: Mutex<VecDeque<LogError>>,
    calls: Mutex<u64>,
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

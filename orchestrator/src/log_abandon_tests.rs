//! Retiring an uncertified batch (NACK / ABANDON) over the term-tie cluster: three real followers,
//! three real elections, three model enclaves with the NACK / ABANDON / install rules (see the parent
//! module's comment), a LIVE clock.
//!
//! The live shape: two members hold different uncertified batches at seq N (a leader change while a
//! batch was in flight), and the third reached N - 1 only after both left the live window. No live
//! apply can certify either batch, so before NACK / ABANDON the cluster stood still for good. With it,
//! a holder's head batch that stays uncertified past twice the live window is retired with the other
//! members' NACKs, the holder takes the certified N - 1 by the state transfer, a fresh N is certified,
//! and the other holder is orphaned (or retires its own batch the same way) and reinstalled.

use super::*;
use crate::log_client::NACK_LEN;

/// Phase 1 of the shape (the parent's `the_live_shape`), then: B leads the next term; C catches up to
/// N - 1 and its disk stalls again right there; B builds its own N (the higher term), which nobody
/// applies while it is live; both batches leave the live window; then C's disk and A's link come back.
/// Returns N.
///
/// Deterministic: C may not lead until B has built N. Once C holds N - 1 its head equals B's, so with
/// C eligible a stall of the test task longer than the election timeout (B steps down on CheckQuorum,
/// C's deadline has passed) lets C win the next term and build N itself; B then applies C's N live and
/// C cosigns it: a legitimate certified N, but not the tie this shape is about. A stall with C pinned
/// only re-elects B.
async fn the_permanent_tie(c: &mut Cluster) -> u64 {
    let n = the_live_shape(c, Cut::Partition).await;
    c.nodes[2].eligible = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(1))
            .await,
        "B leads"
    );
    c.nodes[2].frozen = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(2).seq >= n - 1)
            .await,
        "C reaches N - 1"
    );
    c.nodes[2].frozen = true;
    assert_eq!(c.head(2).seq, n - 1, "C stalls at N - 1");
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(1).seq == n)
            .await,
        "B builds its own N"
    );
    c.nodes[2].eligible = true;
    assert_ne!(c.head(1).chain, c.head(0).chain, "two batches at N");
    assert!(c.head(1).term > c.head(0).term, "B's is the higher term");
    // the two batches at N are A's and B's own, read from their records (not assumed from the leader)
    for (i, who) in [(0, "A"), (1, "B")] {
        let r = c.nodes[i]
            .f
            .store()
            .get(n)
            .unwrap()
            .expect("the holder stores its N");
        assert_eq!(r.chain_hash, c.head(i).chain, "{who} stores its head N");
        assert_eq!(
            batch_signer(&r.sig_bundle, &r.chain_hash),
            Some(MEMBERS[i]),
            "{who} built the N it holds: {}",
            c.diag()
        );
    }
    c.run_until(LAG + Duration::from_millis(300), |_| false)
        .await;
    c.nodes[2].frozen = false;
    c.set_up(0, true);
    n
}

fn converged(c: &Cluster) -> bool {
    let h: Vec<St> = (0..3).map(|i| c.head(i)).collect();
    h.iter()
        .all(|x| x.seq == h[0].seq && x.chain == h[0].chain && !x.fenced)
        && (0..3).all(|i| c.nodes[i].f.halted().is_none())
}

/// RED baseline: the loop before NACK / ABANDON. Nothing breaks the tie: N is never certified, C stays
/// at N - 1 and both holders keep their uncertified batches. Neither tied batch gains a quorum of
/// signers, no member signs two batches at N, and no fresh N is built (each holder's own head batch is
/// uncertified, so neither may build past it, and C, behind both, cannot win an election).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_retiring_the_tie_is_permanent() {
    let mut c = Cluster::new();
    c.no_abandon = true;
    let n = the_permanent_tie(&mut c).await;
    let tied = [c.head(0).chain, c.head(1).chain];
    c.run_until(3 * LAG, |_| false).await;
    assert!(
        (0..3).all(|i| c.cert_at(i, n).is_none()),
        "no certificate at N: {}",
        c.diag()
    );
    assert!(
        c.world.quorate(n).is_empty(),
        "no batch at N has a quorum of signers"
    );
    assert!(
        c.world
            .certified
            .lock()
            .unwrap()
            .get(&n)
            .is_none_or(|x| x.is_empty()),
        "no certificate at N was accepted"
    );
    if let Some(m) = c.world.signed.lock().unwrap().get(&n) {
        assert!(
            m.keys().all(|ch| tied.contains(ch)),
            "only the tied batches are signed at N"
        );
        for k in MEMBERS {
            assert!(
                m.values().filter(|s| s.contains(&k)).count() <= 1,
                "member {k} signed two batches at N"
            );
        }
    }
    let built: Vec<usize> = (0..3)
        .flat_map(|i| c.nodes[i].built.iter().filter(|b| b.0 == n).map(move |_| i))
        .collect();
    assert_eq!(
        built,
        vec![0, 1],
        "N was built once by A and once by B, never afresh"
    );
    assert_eq!(c.head(2).seq, n - 1, "C is stuck at N - 1");
    assert_eq!(c.head(0).chain, tied[0], "A keeps its batch");
    assert_eq!(c.head(1).chain, tied[1], "B keeps its batch");
    c.world.check();
}

/// The live shape, recovered with no operator step: a holder retires its batch with the other two
/// members' NACKs, takes the certified N - 1, a fresh N is certified, the other holder is reinstalled,
/// and all three converge. Never two certificates at one seq; a retired batch is never certified; no
/// member signs a batch it NACKed (the oracle, every round).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permanent_tie_is_retired_and_the_cluster_converges() {
    let mut c = Cluster::new();
    let n = the_permanent_tie(&mut c).await;
    let chain_a = c.head(0).chain;
    let chain_b = c.head(1).chain;

    // a holder retires its batch (B's timer started when it built N, so B is first)
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.nodes[1]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::Abandoned { .. })))
            .await,
        "B retires its N: {:?}",
        c.nodes[1].alarms
    );
    assert!(
        c.nodes[1]
            .alarms
            .contains(&Alarm::Abandoned { seq: n, nacks: 2 }),
        "{:?}",
        c.nodes[1].alarms
    );
    assert!(
        c.world.abandoned.lock().unwrap().contains(&(n, chain_b)),
        "B's enclave retired exactly its N"
    );
    let st = c.nodes[1].f.abandon_status();
    assert_eq!(st.last_abandoned_seq, Some(n));
    assert_eq!(st.last_abandoned_chain, Some(hex::encode(chain_b)));
    assert_eq!((st.nacks_collected, st.nacks_needed), (2, 2));

    // a fresh N is certified, and every node goes on from it (a node reinstalled at a later certified
    // head stores from there)
    assert!(
        c.run_until(Duration::from_secs(20), |c| {
            !c.world.quorate(n).is_empty()
                && (0..3).all(|i| c.head(i).seq > n && c.nodes[i].f.halted().is_none())
        })
        .await,
        "a fresh N is certified and every node is past it: {}",
        c.diag()
    );
    let q = c.world.quorate(n);
    assert_eq!(q.len(), 1);
    assert!(
        q[0] != chain_a && q[0] != chain_b,
        "N is a fresh batch, neither tied one"
    );
    // a node that stores N gets its certificate (the sweep fetches one the gossip missed)
    assert!(
        c.run_until(Duration::from_secs(10), |c| (0..3)
            .all(|i| c.chain_at(i, n).is_none() || c.cert_at(i, n).is_some()))
            .await,
        "every node storing N stores its certificate"
    );
    for i in 0..3 {
        if let Some(ch) = c.chain_at(i, n) {
            assert_eq!(ch, q[0], "node {i} stores the fresh N");
            assert!(c.cert_at(i, n).is_some(), "node {i} certified N");
        }
    }
    assert!(
        (0..3).filter(|&i| c.chain_at(i, n).is_some()).count() >= 2,
        "a quorum stores the fresh N"
    );
    // A, the other holder, was orphaned or retired its own, and was reinstalled
    assert!(
        c.nodes[0]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::Reinstalled { .. })),
        "{:?}",
        c.nodes[0].alarms
    );
    assert!(
        c.nodes[0].alarms.iter().any(|a| matches!(
            a,
            Alarm::Orphaned { seq, .. } | Alarm::Abandoned { seq, .. } if *seq == n
        )),
        "{:?}",
        c.nodes[0].alarms
    );
    // B's retired record is kept aside, never deleted
    let parent = c.sh.dirs[1].parent().unwrap().to_path_buf();
    let base = c.sh.dirs[1]
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let kept = std::fs::read_dir(&parent)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|f| f.starts_with(&format!("{base}.retired-at-{n}-")))
        })
        .any(|e| {
            std::fs::read(e.path().join(format!("{n:020}.rec")))
                .ok()
                .and_then(|b| crate::log_store::decode_record(&b).ok())
                .is_some_and(|r| r.chain_hash == chain_b)
        });
    assert!(kept, "B's retired batch is kept aside");
    // C skipped the batches it NACKed without an alarm for them
    assert!(
        !c.nodes[2]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::BadRecord { .. } | Alarm::NonMemberSig { .. })),
        "{:?}",
        c.nodes[2].alarms
    );

    // the cluster goes on past N and converges
    assert!(
        c.run_until(Duration::from_secs(10), |c| (0..3)
            .all(|i| c.head(i).seq > n))
            .await,
        "the log moves past N"
    );
    c.quiet = true;
    assert!(
        c.run_until(Duration::from_secs(10), converged).await,
        "converged: {:?}",
        (0..3).map(|i| c.head(i)).collect::<Vec<_>>()
    );
    assert!(
        c.cosigned() > 0,
        "the fresh N's leader share came by cosign"
    );
    c.world.check();
}

// ── the guards, each on its own ─────────────────────────────────────────

/// Every member at one certified head, then nobody builds or follows: the tests drive one node.
pub(super) async fn settled() -> (Cluster, u64) {
    let mut c = Cluster::new();
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
            let h = c.head(0);
            h.seq >= 2
                && (0..3).all(|i| {
                    c.head(i).seq == h.seq
                        && c.head(i).chain == h.chain
                        && c.cert_at(i, h.seq).is_some()
                })
        })
        .await,
        "settled"
    );
    c.quiet = true;
    c.sh.bus.lock().unwrap().clear();
    let h = c.head(0).seq;
    (c, h)
}

/// Node `i` builds its next batch (nobody else applies it); the record.
pub(super) async fn hold_own(c: &mut Cluster, i: usize) -> LogRecord {
    let term = c.head(i).term;
    let (r, a) = c.nodes[i].enc.commit(term).unwrap();
    let n = &mut c.nodes[i];
    let _ = n.f.finish_own(&*n.enc, &n.net, r.clone(), a).await;
    c.sh.bus.lock().unwrap().clear();
    r
}

async fn try_abandon(c: &mut Cluster, i: usize) -> bool {
    try_abandon_at(c, i, Instant::now()).await
}

/// The loop's retire step with the host's clock reading `now` (a test that asserts what the host does
/// BEFORE one of its timers passes hands it that instant, so a slow scheduler cannot move it past).
pub(super) async fn try_abandon_at(c: &mut Cluster, i: usize, now: Instant) -> bool {
    let n = &mut c.nodes[i];
    n.f.try_abandon(&*n.enc, &n.net, now).await
}

fn asks(c: &Cluster) -> u64 {
    *c.sh.nack_asks.lock().unwrap()
}

/// Between the live window and twice it (the batch is no longer live, so every member WOULD sign a
/// NACK), nobody is asked: the host waits twice the window. After it, the batch is retired.
#[tokio::test]
async fn nothing_is_asked_before_twice_the_window() {
    let (mut c, h) = settled().await;
    let r = hold_own(&mut c, 1).await;
    // the host's timer starts at the first look
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 1, t0).await);
    // past the live window on every member's clock (the sleep is at least this long), but the host
    // reads LAG + 300 ms since its first look: below 2 × LAG however long the sleep really took
    tokio::time::sleep(LAG + Duration::from_millis(300)).await;
    assert!(!try_abandon_at(&mut c, 1, t0 + LAG + Duration::from_millis(300)).await);
    assert_eq!(asks(&c), 0, "nobody asked before 2 × LAG");
    assert_eq!(c.nodes[1].f.abandon_status().state, "waiting");
    assert_eq!(c.nodes[1].f.abandon_status().uncertified_seq, Some(h + 1));
    tokio::time::sleep(LAG).await;
    assert!(try_abandon(&mut c, 1).await, "retired past 2 × LAG");
    assert!(c.head(1).fenced);
    assert_eq!(c.nodes[1].f.halted(), Some(rc::FENCED));
    assert!(c.nodes[1].f.halt_is_repairable());
    assert_eq!(
        c.nodes[1].f.store().last_seq(),
        Some(h),
        "the store ends at N - 1"
    );
    assert!(
        crate::log_transport::served(&c.sh.dirs[1], FetchKind::Record, h + 1).is_none(),
        "the retired batch is no longer served"
    );
    // the state transfer takes it to the certified parent, never back to its batch
    let peer = c.sh.ids[0];
    let cert = c.cert_at(0, h).unwrap();
    let parent = c.head(0);
    assert_eq!(
        c.nodes[1].enc.install(
            h + 1,
            crate::log_store::batch_term(&r.batch).unwrap(),
            r.chain_hash,
            view_of(&r.chain_hash),
            &[]
        ),
        Err(rc::INSTALL_PARENT)
    );
    c.nodes[1]
        .enc
        .install(h, parent.term, parent.chain, cert.view, &cert.bundle)
        .unwrap();
    let peers = vec![c.sh.ids[0], c.sh.ids[2]];
    let inst = crate::log_xfer::Installed {
        peer,
        seq: h,
        term: parent.term,
        chain_hash: parent.chain,
        cert,
    };
    let n = &mut c.nodes[1];
    store_installed(&mut n.f, &n.net, &peers, &inst)
        .await
        .unwrap();
    assert_eq!(n.f.halted(), None);
    assert_eq!(n.f.store().last_seq(), Some(h));
    assert_eq!(n.f.abandon_status().last_abandoned_seq, Some(h + 1));
    c.world.check();
}

/// A certified head is never retired: nobody is even asked.
#[tokio::test]
async fn a_certified_head_is_never_retired() {
    let (mut c, _) = settled().await;
    for i in 0..3 {
        assert!(!try_abandon(&mut c, i).await);
    }
    tokio::time::sleep(2 * LAG + Duration::from_millis(200)).await;
    for i in 0..3 {
        assert!(!try_abandon(&mut c, i).await);
        assert_eq!(c.nodes[i].f.abandon_status().state, "idle");
    }
    assert_eq!(asks(&c), 0);
}

/// One NACK (a member's NACK server is off) is not enough: the enclave is never handed a short proof,
/// and the node stays as it is. Once the member answers, the batch is retired.
#[tokio::test]
async fn one_nack_is_not_enough() {
    let (mut c, _) = settled().await;
    hold_own(&mut c, 1).await;
    assert!(!try_abandon(&mut c, 1).await);
    c.sh.no_nack.lock().unwrap()[0] = true;
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    let t_short = Instant::now();
    assert!(!try_abandon_at(&mut c, 1, t_short).await);
    let st = c.nodes[1].f.abandon_status();
    assert_eq!(st.state, "short");
    assert_eq!((st.nacks_collected, st.nacks_needed), (1, 2));
    assert_eq!(*c.nodes[1].enc.abandon_calls.lock().unwrap(), 0);
    assert!(!c.head(1).fenced);
    assert_eq!(c.nodes[1].f.halted(), None);
    // the next round waits `abandon_retry` (200 ms) from the short round's start
    c.sh.no_nack.lock().unwrap()[0] = false;
    let asked = asks(&c);
    assert!(
        !try_abandon_at(&mut c, 1, t_short + Duration::from_millis(150)).await,
        "not before the retry"
    );
    assert_eq!(asks(&c), asked, "nobody asked before the retry");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert!(try_abandon(&mut c, 1).await);
    c.world.check();
}

/// A member whose enclave refuses (it is past the seq) counts nothing; its code is in the status.
#[tokio::test]
async fn a_refusal_counts_nothing_and_is_reported() {
    let (mut c, h) = settled().await;
    // A holds a later certified head than B's own batch: B builds h + 1 alone, A moves on past it
    hold_own(&mut c, 1).await;
    {
        let mut st = c.nodes[0].enc.st.lock().unwrap();
        st.seq = h + 2;
    }
    assert!(!try_abandon(&mut c, 1).await);
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    assert!(!try_abandon(&mut c, 1).await);
    let st = c.nodes[1].f.abandon_status();
    assert_eq!(st.state, "short");
    assert_eq!(st.nacks_collected, 1);
    assert_eq!(st.last_refusal, Some(rc::NACK_HEAD));
    assert_eq!(*c.nodes[1].enc.abandon_calls.lock().unwrap(), 0);
}

/// A NACK over another batch (a member's genuine NACK, replayed for this one) is not carried: the
/// enclave is never handed it, and one genuine NACK stays short.
#[tokio::test]
async fn a_nack_over_another_batch_is_not_carried() {
    struct Replay {
        inner: SimNet,
        from: PeerId,
        nack: Vec<u8>,
    }
    #[async_trait]
    impl Net for Replay {
        async fn fetch(&self, k: FetchKind, seq: u64, p: PeerId) -> Result<Option<Vec<u8>>> {
            self.inner.fetch(k, seq, p).await
        }
        async fn publish(&self, out: Outgoing) {
            self.inner.publish(out).await
        }
        async fn nack(&self, p: PeerId, req: NackRequest) -> Result<NackResponse> {
            if p == self.from {
                return Ok(NackResponse::Nack(self.nack.clone()));
            }
            self.inner.nack(p, req).await
        }
    }
    let (mut c, h) = settled().await;
    let r = hold_own(&mut c, 1).await;
    assert!(!try_abandon(&mut c, 1).await);
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    // A's genuine NACK over another batch at the same seq (C's, built over the same parent, no longer
    // live)
    let other = record(
        MEMBERS[2],
        batch(h + 1, 0, &c.head(2).chain, c.head(2).term),
    );
    let nack = c.nodes[0]
        .enc
        .nack(&other.batch, &other.sig_bundle)
        .unwrap();
    assert_eq!(nack.len(), NACK_LEN);
    assert_ne!(other.chain_hash, r.chain_hash);
    let net = Replay {
        inner: SimNet {
            me: 1,
            sh: c.sh.clone(),
        },
        from: c.sh.ids[0],
        nack,
    };
    let n = &mut c.nodes[1];
    // A's real enclave would NACK B's batch too; the replay stands in for it
    assert!(!n.f.try_abandon(&*n.enc, &net, Instant::now()).await);
    let st = n.f.abandon_status();
    assert_eq!((st.state, st.nacks_collected), ("short", 1));
    assert_eq!(*n.enc.abandon_calls.lock().unwrap(), 0);
}

/// A follower that NACKed a batch skips that copy (the enclave refuses it, never a fence) and raises no
/// alarm for it; it waits for the cluster's next batch at that seq.
#[tokio::test]
async fn a_nacked_copy_is_skipped_without_an_alarm() {
    let (mut c, h) = settled().await;
    let r = hold_own(&mut c, 1).await;
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    c.nodes[2].enc.nack(&r.batch, &r.sig_bundle).unwrap();
    let n = &mut c.nodes[2];
    assert_eq!(
        n.f.step(&*n.enc, &n.net, Instant::now()).await,
        Step::Wait("only a retired batch at the next seq")
    );
    assert_eq!(n.f.take_alarms(), vec![]);
    assert_eq!(n.enc.st().seq, h);
    assert!(!n.enc.st().fenced);
    assert_eq!(n.f.halted(), None);
}

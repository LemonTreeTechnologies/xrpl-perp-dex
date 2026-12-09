//! Leadership step-down over a stale, promised own head (liveness; gen16 SIM rehearsal, G11b).
//!
//! The shape: the leader commits its batch X at N while neither other member applies it live, so X goes
//! stale applied by nobody. One member (A) is at N − 1 and NACKs X; the other (C) restarted after X left
//! the live window, so its enclave is amnesic and refuses the NACK (-159). C's rejoin asks the leader for
//! a head report, which says MAY_SIGN 0 for X: the leader's enclave promised never to sign it. X can then
//! neither certify (the leader never signs it, A NACKed it) nor be retired (one NACK of the two needed),
//! and the leader's producer holds the next batch until X is certified. Before the step-down the cluster
//! stood still until the leader happened to lose its leadership.
//!
//! With it, the leader stops standing once `yield_after_short` consecutive NACK rounds over its promised
//! head came back short ([`Follower::yields_leadership`]); A leads, builds a fresh N (C applies it live:
//! its horizon is free at N, as the promise made it), and the old leader is reinstalled past N.
//!
//! The model enclaves and cluster are the parent module's; C's restart is `Sim::restart_amnesic` and its
//! re-rejoin is `Cluster::rejoin_amnesic` (the orchestrator re-rejoins an amnesic member periodically).

use super::*;

/// The leader (node 1, B) at one certified head with every member; A (node 0) and C (node 2) then stop
/// following, B commits X at N, and X leaves the live window everywhere. C restarts amnesic (rejoin
/// target N, horizon free at N) and its re-rejoin runs; A and C follow again. Returns (N, X's chain).
async fn stale_unapplied_head_with_a_restarted_member(c: &mut Cluster) -> (u64, [u8; 32]) {
    // deterministic: only B may lead until the shape is staged
    c.nodes[0].eligible = false;
    c.nodes[2].eligible = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
            let h = c.head(1);
            c.leader() == Some(1)
                && h.seq >= 2
                && (0..3).all(|i| {
                    c.head(i).seq == h.seq
                        && c.head(i).chain == h.chain
                        && c.cert_at(i, h.seq).is_some()
                })
        })
        .await,
        "B leads and every member is at one certified head: {}",
        c.diag()
    );
    c.nodes[0].frozen = true;
    c.nodes[2].frozen = true;
    let n = c.head(1).seq + 1;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(1).seq == n)
            .await,
        "B commits X at N: {}",
        c.diag()
    );
    let x = c.head(1).chain;
    // X leaves the live window on every clock, applied by nobody
    c.run_until(LAG + Duration::from_millis(300), |_| false)
        .await;
    assert_eq!(c.head(0).seq, n - 1, "A is at N - 1");
    assert_eq!(c.head(2).seq, n - 1, "C is at N - 1");
    assert!(c.cert_at(1, n).is_none(), "X is uncertified");
    // C's enclave restarts: amnesic, its rejoin target B's N (the highest head reported), the horizon
    // free at N (B reports MAY_SIGN 0 for X)
    c.nodes[2].enc.restart_amnesic(
        n,
        Horizon {
            hi: n,
            pin: Pin::Free,
        },
    );
    c.nodes[0].frozen = false;
    c.nodes[2].frozen = false;
    c.nodes[0].eligible = true;
    c.nodes[2].eligible = true;
    (n, x)
}

/// G11b converges through the step-down: B's rounds over X stay short (A NACKs, C's amnesic enclave
/// refuses -159), B's enclave promised X away to C's rejoin, so after `yield_after_short` rounds B stops
/// standing and steps down; A leads and builds a fresh N that C applies live and signs; X is never
/// certified; B is reinstalled past N; all three converge. Never two certificates at one seq.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn g11b_the_leader_steps_down_and_a_member_without_its_batch_builds_the_seq() {
    let mut c = Cluster::new();
    let k = FollowerCfg::default().yield_after_short;
    let (n, x) = stale_unapplied_head_with_a_restarted_member(&mut c).await;

    assert!(
        c.run_until(Duration::from_secs(20), |c| c.yielded[1]).await,
        "B yields leadership over its stale, promised, short head: {}",
        c.diag()
    );
    let st = c.nodes[1].f.abandon_status();
    assert_eq!(st.state, "short", "{st:?}");
    assert!(st.short_rounds >= k, "{st:?}");
    assert!(st.yielding, "the status shows it: {st:?}");
    assert_eq!(
        st.last_refusal,
        Some(rc::AMNESIC),
        "C's enclave refuses: {st:?}"
    );
    assert_eq!(
        c.nodes[1].f.cosign_book().promised(),
        Some((n, x)),
        "B's enclave promised X to C's rejoin"
    );
    assert!(c.rejoins[2] >= 1, "C rejoined");

    // B steps down; A leads (C, amnesic, does not stand; B's head is above A's so B does not vote
    // for A, C does)
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(0))
            .await,
        "A leads after B stepped down: {}",
        c.diag()
    );
    // a fresh N, certified, and every member past it
    assert!(
        c.run_until(Duration::from_secs(20), |c| {
            !c.world.quorate(n).is_empty()
                && (0..3).all(|i| c.head(i).seq >= n && c.nodes[i].f.halted().is_none())
                && (0..3).all(|i| c.chain_at(i, n) != Some(x))
        })
        .await,
        "a fresh N is certified and every member holds it: {}",
        c.diag()
    );
    let q = c.world.quorate(n);
    assert_eq!(q.len(), 1);
    assert_ne!(q[0], x, "N is a fresh batch, not X");
    assert!(
        !c.nodes[2].enc.is_amnesic(),
        "C left amnesia by the apply that reached its target"
    );
    assert!(
        c.nodes[1]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::Reinstalled { .. })),
        "B is reinstalled: {:?}",
        c.nodes[1].alarms
    );
    assert!(
        !c.nodes[1].f.yields_leadership(),
        "B stands again once its head moved"
    );
    assert!(
        !c.world
            .certified
            .lock()
            .unwrap()
            .get(&n)
            .is_some_and(|s| s.contains(&x)),
        "X is never certified"
    );
    assert!(!c.yielded[0] && !c.yielded[2], "nobody else yielded");
    // the cluster goes on past N
    assert!(
        c.run_until(Duration::from_secs(10), |c| (0..3)
            .all(|i| c.head(i).seq > n))
            .await,
        "the log moves past N: {}",
        c.diag()
    );
    c.world.check();
}

/// Negative: a stale, promised own head that resolves on its own does NOT step down. The same shape,
/// but C's enclave can NACK again after a few short rounds (fewer than `yield_after_short`): B's next
/// round collects both NACKs and retires X while B still stands; B never yielded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_promised_head_that_resolves_does_not_step_down() {
    let mut c = Cluster::new();
    let k = FollowerCfg::default().yield_after_short;
    let (n, x) = stale_unapplied_head_with_a_restarted_member(&mut c).await;
    let resolve_after = 4;
    assert!(resolve_after + 2 < k, "the shape stays well inside K");
    assert!(
        c.run_until(Duration::from_secs(20), |c| c.nodes[1]
            .f
            .abandon_status()
            .short_rounds
            >= resolve_after)
            .await,
        "B's rounds over X are short: {}",
        c.diag()
    );
    assert_eq!(
        c.nodes[1].f.cosign_book().promised(),
        Some((n, x)),
        "the head is promised (the step-down's other condition holds)"
    );
    assert_eq!(c.leader(), Some(1), "B still leads");
    // C's NACK is no longer refused (it left amnesia): the tie resolves by NACK / ABANDON
    *c.nodes[2].enc.amnesic.lock().unwrap() = None;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.nodes[1]
            .alarms
            .contains(&Alarm::Abandoned { seq: n, nacks: 2 }))
            .await,
        "B retires X with two NACKs: {}",
        c.diag()
    );
    assert!(
        c.max_short[1] >= resolve_after && c.max_short[1] < k,
        "short for {} rounds, under K = {k}",
        c.max_short[1]
    );
    assert!(
        c.run_until(Duration::from_secs(20), |c| {
            !c.world.quorate(n).is_empty()
                && (0..3).all(|i| c.head(i).seq >= n && c.nodes[i].f.halted().is_none())
        })
        .await,
        "a fresh N is certified and every member is at it: {}",
        c.diag()
    );
    assert!(
        !c.yielded.iter().any(|y| *y),
        "no node ever yielded leadership: {:?}",
        c.yielded
    );
    c.world.check();
}

/// The step-down's conditions, one at a time, on B's own stale head X (A NACKs, C's enclave refuses):
/// short rounds below K do not yield; the K-th does, but only with B's enclave's promise over exactly X;
/// a promise over another head, or none, never yields; a round that collects enough NACKs clears it.
#[tokio::test]
async fn the_step_down_needs_k_short_rounds_and_the_promise_over_this_head() {
    let (mut c, h) = abandon::settled().await;
    let k = FollowerCfg::default().yield_after_short;
    let x = abandon::hold_own(&mut c, 1).await;
    c.nodes[2].enc.restart_amnesic(
        h + 1,
        Horizon {
            hi: h + 1,
            pin: Pin::Free,
        },
    );
    let t0 = Instant::now();
    assert!(!abandon::try_abandon_at(&mut c, 1, t0).await);
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    let retry = Duration::from_millis(250);
    let mut t = t0 + 2 * LAG + Duration::from_millis(100);
    let book = c.nodes[1].f.cosign_book();
    // no promise yet: K short rounds and more do not yield
    for _ in 0..k + 2 {
        assert!(!abandon::try_abandon_at(&mut c, 1, t).await);
        t += retry;
        assert!(!c.nodes[1].f.yields_leadership(), "no promise: never");
    }
    assert_eq!(c.nodes[1].f.abandon_status().short_rounds, k + 2);
    // a promise over another head: still not
    book.note_promise((x.seq, [0x5a; 32]));
    assert!(
        !c.nodes[1].f.yields_leadership(),
        "a promise over another batch"
    );
    book.note_promise((x.seq - 1, x.chain_hash));
    assert!(
        !c.nodes[1].f.yields_leadership(),
        "a promise at another seq"
    );
    // B's enclave reports MAY_SIGN 0 for X (C's rejoin asks it): the promise over exactly X
    let r = crate::log_node::head_report_after_cosigns(&*c.nodes[1].enc, &book, &[3; 32]).await;
    assert_eq!(r.as_ref().and_then(|r| r.get(136).copied()), Some(0));
    assert_eq!(book.promised(), Some((x.seq, x.chain_hash)));
    assert!(
        c.nodes[1].f.yields_leadership(),
        "promised and short for K rounds"
    );
    assert!(!c.nodes[1].f.may_stand());
    assert!(c.nodes[1].f.abandon_status().yielding);

    // a fresh count from a new head: K - 1 short rounds do not yield, the K-th does
    let (mut c, h) = abandon::settled().await;
    let x = abandon::hold_own(&mut c, 1).await;
    c.nodes[2].enc.restart_amnesic(
        h + 1,
        Horizon {
            hi: h + 1,
            pin: Pin::Free,
        },
    );
    let book = c.nodes[1].f.cosign_book();
    let t0 = Instant::now();
    assert!(!abandon::try_abandon_at(&mut c, 1, t0).await);
    tokio::time::sleep(2 * LAG + Duration::from_millis(100)).await;
    let _ = crate::log_node::head_report_after_cosigns(&*c.nodes[1].enc, &book, &[3; 32]).await;
    assert_eq!(book.promised(), Some((x.seq, x.chain_hash)));
    let mut t = t0 + 2 * LAG + Duration::from_millis(100);
    for i in 1..k {
        assert!(!abandon::try_abandon_at(&mut c, 1, t).await);
        t += retry;
        assert_eq!(c.nodes[1].f.abandon_status().short_rounds, i);
        assert!(
            !c.nodes[1].f.yields_leadership(),
            "{i} short rounds (K = {k}): still stands"
        );
        assert!(c.nodes[1].f.may_stand());
    }
    assert!(!abandon::try_abandon_at(&mut c, 1, t).await);
    t += retry;
    assert!(
        c.nodes[1].f.yields_leadership(),
        "the K-th short round yields"
    );
    // C's enclave NACKs again: the round collects both, X is retired, nothing yields any more
    *c.nodes[2].enc.amnesic.lock().unwrap() = None;
    assert!(abandon::try_abandon_at(&mut c, 1, t).await, "retired");
    assert_eq!(c.nodes[1].f.abandon_status().short_rounds, 0);
    assert!(!c.nodes[1].f.yields_leadership());
    c.world.check();
}

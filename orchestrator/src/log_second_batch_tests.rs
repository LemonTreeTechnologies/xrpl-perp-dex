//! Never two certificates at one seq, under an adversary that DOES offer a member a second batch at a
//! seq: a hostile host or network hands the model enclaves batches directly (any bytes a member's
//! enclave signed, re-sent or rewritten), and the follower is fed the gossip of both batches. The
//! cluster's own loop never offers that (a follower only asks for the seq after its head), which is
//! why the live shapes alone could not show the rules below doing any work.
//!
//! What must hold, and the rule each scenario leans on:
//! - a member at N handed another member-signed batch at N (a higher-term leader's) never applies it:
//!   one apply per seq (the oracle: never two batches with a quorum of APPLIED signers);
//! - a batch that left the live window, handed without a certificate, is never signed: the T-ACK rule
//!   (no batch gains a quorum after it left the live window);
//! - a forged term or a non-member signature is refused before anything else;
//! - a node reinstalled after retiring its batch, and the members that NACKed it, never apply that
//!   batch again: the refusal record;
//! - a node holding one batch at N never stores a certificate assembled from another batch's shares,
//!   and a share for another batch seen first never keeps the node's own batch from its certificate:
//!   the collector (own share decides the seq; chains never mixed).

use super::abandon::{hold_own, settled, try_abandon_at};
use super::*;

type Bus = Vec<(usize, LogGossip)>;

pub(super) fn take_bus(c: &Cluster) -> Bus {
    std::mem::take(&mut *c.sh.bus.lock().unwrap())
}

/// Only the APPLIED shares of `msgs` (an announcement would make the receiver fetch the batch).
pub(super) fn shares_only(msgs: &Bus) -> Bus {
    msgs.iter()
        .filter(|(_, g)| matches!(g, LogGossip::Applied { .. }))
        .cloned()
        .collect()
}

/// Hand `msgs` to node `j`'s follower, as its p2p task would (each share is checked by its enclave).
pub(super) async fn deliver_to(c: &mut Cluster, msgs: &Bus, j: usize) {
    for (from, g) in msgs {
        if *from == j {
            continue;
        }
        let Ok(parsed) = parse_gossip(&serde_json::to_vec(g).unwrap()) else {
            continue;
        };
        let author = c.sh.ids[*from];
        let n = &mut c.nodes[j];
        n.f.on_inbound(
            &*n.enc,
            LogInbound {
                author,
                msg: parsed,
            },
        )
        .await;
        // as the loop does after a checked share: the author cosigns on its witness
        n.f.cosign_pending(&*n.enc, &n.net, Instant::now()).await;
    }
}

/// Node `i` commits its next batch in `term` and stores it (`finish_own`); the record and what it
/// published (taken off the bus, delivered by the test).
pub(super) async fn build(c: &mut Cluster, i: usize, term: u64) -> (LogRecord, Bus) {
    let (r, a) = c.nodes[i].enc.commit(term).unwrap();
    let n = &mut c.nodes[i];
    let _ = n.f.finish_own(&*n.enc, &n.net, r.clone(), a).await;
    (r, take_bus(c))
}

pub(super) async fn step(c: &mut Cluster, j: usize) -> Step {
    let n = &mut c.nodes[j];
    n.f.step(&*n.enc, &n.net, Instant::now()).await
}

/// A hostile host hands node `j`'s enclave `r` directly (with `cert`, if any): the enclave's answer.
async fn hand(c: &Cluster, j: usize, r: &LogRecord, cert: Option<&Cert>) -> Result<(), LogOutcome> {
    let input = ApplyInput {
        batch: &r.batch,
        quote_blob: &r.quote_blob,
        market_id: r.market_id,
        side_blobs: &[],
        sig_bundle: &r.sig_bundle,
        cert_bundle: cert.map_or(&[][..], |k| &k.bundle[..]),
        cert_view: cert.map(|k| &k.view),
        witness: None,
    };
    match <Sim as Enclave>::apply(&c.nodes[j].enc, &input).await {
        Ok(_) => Ok(()),
        Err(LogError::Enclave(o)) => Err(o),
        Err(e) => panic!("{e:?}"),
    }
}

/// O-c, as the loop runs it after an ABANDON: node `i` installs A's (or B's) certified head `h` and
/// restarts its store there.
async fn reinstall(c: &mut Cluster, i: usize, h: u64) {
    let from = if i == 0 { 1 } else { 0 };
    let parent = c.head(from);
    assert_eq!(parent.seq, h);
    let cert = c.cert_at(from, h).unwrap();
    c.nodes[i]
        .enc
        .install(h, parent.term, parent.chain, cert.view, &cert.bundle)
        .unwrap();
    let inst = crate::log_xfer::Installed {
        peer: c.sh.ids[from],
        seq: h,
        term: parent.term,
        chain_hash: parent.chain,
        cert,
    };
    let peers: Vec<PeerId> = (0..3).filter(|&q| q != i).map(|q| c.sh.ids[q]).collect();
    let n = &mut c.nodes[i];
    store_installed(&mut n.f, &n.net, &peers, &inst)
        .await
        .unwrap();
    assert_eq!(c.head(i).seq, h);
    assert!(!c.head(i).fenced);
}

/// Node `i` retires its own head batch with the other two members' NACKs (the batch must be past the
/// live window on their clocks: the caller waited), then is reinstalled at `h`.
async fn retire_and_reinstall(c: &mut Cluster, i: usize, h: u64, t0: Instant) {
    assert!(
        try_abandon_at(c, i, t0 + 2 * LAG + Duration::from_millis(1)).await,
        "node {i} retires its batch: {:?}",
        c.nodes[i].f.abandon_status()
    );
    reinstall(c, i, h).await;
}

fn refused(code: i64) -> Result<(), LogOutcome> {
    Err(LogOutcome::from_rc(code))
}

/// A and B hold batch X at N, certified. A higher-term leader (C, still at N - 1) builds Y at N. Y is
/// handed to A's and B's enclaves directly, and its gossip reaches their followers; a forged-term copy
/// of Y and a non-member's batch at N are handed to every member. Nobody applies a second batch at N.
#[tokio::test]
async fn a_member_at_n_never_applies_a_higher_term_leaders_second_batch_at_n() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let parent = c.head(0).chain;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let bm = take_bus(&c);
    deliver_to(&mut c, &bm, 0).await;
    // A cosigned X on B's share; its share reaches B
    let am = take_bus(&c);
    deliver_to(&mut c, &shares_only(&am), 1).await;
    assert!(
        c.cert_at(0, n).is_some() && c.cert_at(1, n).is_some(),
        "X is certified by A and B: {}",
        c.diag()
    );
    assert_eq!(c.world.quorate(n), vec![x.chain_hash]);

    let (y, ym) = build(&mut c, 2, t + 1).await;
    assert_ne!(y.chain_hash, x.chain_hash);
    assert!(
        crate::log_store::batch_term(&y.batch) > crate::log_store::batch_term(&x.batch),
        "Y is the higher term's"
    );
    // straight into the enclaves of the members at N
    for j in [0, 1] {
        let got = hand(&c, j, &y, None).await;
        c.world.check();
        assert_eq!(
            c.world.quorate(n),
            vec![x.chain_hash],
            "node {j} handed Y: still only X has a quorum"
        );
        assert_eq!(got, refused(rc::ALREADY_APPLIED), "node {j}");
        assert_eq!(c.head(j).chain, x.chain_hash);
        assert!(!c.head(j).fenced);
    }
    // and through the followers: Y's announcement and C's share reach A and B
    for j in [0, 1] {
        deliver_to(&mut c, &ym, j).await;
        let _ = step(&mut c, j).await;
        assert_eq!(c.chain_at(j, n), Some(x.chain_hash), "node {j} keeps X");
        assert_eq!(c.nodes[j].f.halted(), None);
    }
    // a forged term (Y's header rewritten under C's signature) and a non-member's batch at N
    let mut forged = y.clone();
    forged.batch[100..108].copy_from_slice(&(t + 7).to_be_bytes());
    forged.chain_hash = sha(&[&forged.batch]);
    let stranger = record(
        NON_MEMBER,
        batch(n, c.nodes[0].enc.now_ms(), &parent, t + 1),
    );
    for r in [&forged, &stranger] {
        for j in 0..3 {
            let got = hand(&c, j, r, None).await;
            c.world.check();
            assert_eq!(got, refused(rc::BAD_SIG), "node {j}");
        }
    }
    c.world.check();
    assert_eq!(c.world.quorate(n), vec![x.chain_hash]);
    c.certs_are_the_quorate_batch(n, "a higher-term leader's second batch");
}

/// A (term T) and B (term T + 1, the higher) each hold their own batch at N; both leave the live
/// window. C, at N - 1, is handed each with no certificate, directly and through its follower. Neither
/// is applied or signed: no batch at N gains a quorum after it left the live window (a lower-term
/// batch cannot win that way, and a batch members may NACK as "not live" is never certified).
#[tokio::test]
async fn a_batch_past_the_live_window_gains_no_signature_without_a_certificate() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    let (y, ym) = build(&mut c, 1, t + 1).await;
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    for r in [&x, &y] {
        let got = hand(&c, 2, r, None).await;
        c.world.check();
        assert!(
            c.world.quorate(n).is_empty(),
            "a batch past the live window gained a quorum of signers without a certificate"
        );
        assert_eq!(got, refused(rc::STALE));
    }
    deliver_to(&mut c, &xm, 2).await;
    deliver_to(&mut c, &ym, 2).await;
    let _ = step(&mut c, 2).await;
    c.world.check();
    assert!(c.world.quorate(n).is_empty(), "{}", c.diag());
    assert_eq!(c.head(2).seq, h, "C stays at N - 1");
    for i in 0..3 {
        assert!(c.cert_at(i, n).is_none(), "node {i}");
    }
}

/// B retires its own batch Y at N with A's and C's NACKs and is reinstalled at the certified N - 1.
/// Y is handed again to B and to both members that NACKed it, before and after a fresh N is
/// certified: nobody applies it, it never gains a quorum, and only the fresh N is certified.
#[tokio::test]
async fn a_retired_batch_fed_again_is_never_applied() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let y = hold_own(&mut c, 1).await;
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 1, t0).await);
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    retire_and_reinstall(&mut c, 1, h, t0).await;
    assert!(c
        .world
        .abandoned
        .lock()
        .unwrap()
        .contains(&(n, y.chain_hash)));

    // Y again, to the node that retired it and to the members that NACKed it
    for j in 0..3 {
        let got = hand(&c, j, &y, None).await;
        c.world.check();
        assert_eq!(got, refused(rc::LOG_REFUSED), "node {j}");
        assert_eq!(c.head(j).seq, h, "node {j} stays at N - 1");
    }
    // a fresh N (B, the same term) is certified with C
    let t = c.head(1).term;
    let (z, zm) = build(&mut c, 1, t).await;
    assert_ne!(z.chain_hash, y.chain_hash);
    deliver_to(&mut c, &zm, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    let cm = take_bus(&c);
    deliver_to(&mut c, &cm, 1).await;
    assert_eq!(c.world.quorate(n), vec![z.chain_hash]);
    // Y once more: past N on B and C, refused on A
    for j in 0..3 {
        let got = hand(&c, j, &y, None).await;
        c.world.check();
        let want = if j == 0 {
            rc::LOG_REFUSED
        } else {
            rc::ALREADY_APPLIED
        };
        assert_eq!(got, refused(want), "node {j}");
    }
    c.world.check();
    assert_eq!(c.world.quorate(n), vec![z.chain_hash]);
    c.certs_are_the_quorate_batch(n, "a retired batch fed again");
}

/// A holds its own X at N (no share of its own: #282, its cosign waits for a witness that never comes);
/// B and C hold Y at N (higher term) and certify it (B's live share, C's cosign). Both shares for Y then
/// reach A's follower: A never stores a certificate beside X (a certificate is stored only beside the
/// batch it certifies, and a peer's share does not take the seq from X).
#[tokio::test]
async fn a_holder_of_one_batch_never_stores_a_certificate_from_anothers_shares() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, _) = build(&mut c, 0, t).await; // its gossip is lost
    let (y, ym) = build(&mut c, 2, t + 1).await;
    deliver_to(&mut c, &ym, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let bm = take_bus(&c);
    deliver_to(&mut c, &bm, 2).await;
    // C cosigned Y on B's share; its share reaches B
    let cm = take_bus(&c);
    deliver_to(&mut c, &shares_only(&cm), 1).await;
    assert!(
        c.cert_at(1, n).is_some() && c.cert_at(2, n).is_some(),
        "B and C certify Y: {}",
        c.diag()
    );
    assert_eq!(c.world.quorate(n), vec![y.chain_hash]);

    deliver_to(&mut c, &shares_only(&ym), 0).await;
    deliver_to(&mut c, &shares_only(&bm), 0).await;
    deliver_to(&mut c, &shares_only(&cm), 0).await;
    c.world.check();
    c.certs_are_the_quorate_batch(n, "the holder of another batch");
    assert_eq!(c.chain_at(0, n), Some(x.chain_hash));
    assert!(
        c.cert_at(0, n).is_none(),
        "A stores no certificate beside X"
    );
    assert!(
        c.nodes[0]
            .f
            .take_alarms()
            .contains(&Alarm::CertConflict { seq: n }),
        "two batches at N are reported"
    );
}

/// C, at N - 1, first receives A's share for A's batch X at N (a tied batch's holder re-sends it), then
/// B's batch Y at N (with B's share, which then conflicts), and applies Y. Its own share for Y takes
/// the seq: B's re-sent share completes Y's certificate at C, and X's share is never mixed in.
#[tokio::test]
async fn a_share_for_another_batch_seen_first_does_not_block_the_applied_batchs_certificate() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &shares_only(&xm), 2).await;
    let (y, ym) = build(&mut c, 1, t + 1).await;
    deliver_to(&mut c, &ym, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    let cm = take_bus(&c);
    deliver_to(&mut c, &cm, 1).await;
    assert!(c.cert_at(1, n).is_some(), "B certifies Y: {}", c.diag());
    // B re-sends its share, as it does on a share request
    let again = c.nodes[1]
        .f
        .share_to_resend(n, Instant::now())
        .expect("B's share for Y");
    deliver_to(&mut c, &vec![(1, again.gossip().clone())], 2).await;
    c.world.check();
    assert_eq!(c.chain_at(2, n), Some(y.chain_hash));
    assert!(
        c.cert_at(2, n).is_some(),
        "C certifies the batch it applied: {}",
        c.diag()
    );
    assert_eq!(c.world.quorate(n), vec![y.chain_hash]);
    assert!(!c.world.quorate(n).contains(&x.chain_hash));
    c.certs_are_the_quorate_batch(n, "a foreign share seen first");
}

/// A holds its own X at N. Before B's genuine share for X arrives, A's follower is fed two shares that
/// are not B's APPLIED signature: B's share with its term rewritten (a forged term) and a non-member's
/// share over X's exact digest. Neither reaches the collector (each is checked by the enclave first and
/// reported), so neither takes B's place or ends the seq: B's genuine share then certifies X at A.
#[tokio::test]
async fn a_forged_term_or_non_member_share_never_takes_a_members_place() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &xm, 1).await;
    assert_eq!(step(&mut c, 1).await, Step::Applied { seq: n });
    let bm = take_bus(&c);
    let genuine = bm
        .iter()
        .find_map(
            |(_, g)| match parse_gossip(&serde_json::to_vec(g).unwrap()) {
                Ok(Parsed::Applied(s)) => Some(s),
                _ => None,
            },
        )
        .expect("B's share for X");
    assert_eq!(genuine.chain_hash, x.chain_hash);
    let view = genuine.view;
    let mut forged_term = genuine.clone();
    forged_term.term = t + 9;
    let stranger = crate::log_wire::Share {
        pubkey: pk(NON_MEMBER),
        der: mac(NON_MEMBER, &applied_digest(n, t, &x.chain_hash, &view)),
        ..genuine.clone()
    };
    for (what, s) in [("forged term", forged_term), ("non-member", stranger)] {
        let author = c.sh.ids[1];
        let na = &mut c.nodes[0];
        na.f.on_inbound(
            &*na.enc,
            LogInbound {
                author,
                msg: Parsed::Applied(s),
            },
        )
        .await;
        c.world.check();
        assert!(c.cert_at(0, n).is_none(), "{what}: no certificate from it");
    }
    deliver_to(&mut c, &shares_only(&bm), 0).await;
    c.world.check();
    assert!(
        c.cert_at(0, n).is_some(),
        "B's genuine share certifies X at A: {}",
        c.diag()
    );
    assert_eq!(c.world.quorate(n), vec![x.chain_hash]);
    c.certs_are_the_quorate_batch(n, "forged shares");
    assert!(
        c.nodes[0]
            .f
            .take_alarms()
            .iter()
            .any(|a| matches!(a, Alarm::BadShare { seq, .. } if *seq == n)),
        "the bad shares are reported"
    );
}

/// Own and peer shares mixed at one seq. C first receives A's share for A's batch X at N; X is then
/// retired (A with B's and C's NACKs) and A is reinstalled at N - 1. B builds Y at N; C applies it (its
/// own share takes the seq from X) and A applies it too. A's share for Y must count at C: the share A
/// gave for the retired X is gone with that batch, not held against A as "already signed this seq".
#[tokio::test]
async fn a_member_that_signed_a_retired_batch_signs_the_next_one_and_is_counted() {
    let (mut c, h) = settled().await;
    let n = h + 1;
    let t = c.head(0).term;
    let (x, xm) = build(&mut c, 0, t).await;
    deliver_to(&mut c, &shares_only(&xm), 2).await;
    let t0 = Instant::now();
    assert!(!try_abandon_at(&mut c, 0, t0).await);
    tokio::time::sleep(LAG + Duration::from_millis(100)).await;
    retire_and_reinstall(&mut c, 0, h, t0).await;
    assert!(c
        .world
        .abandoned
        .lock()
        .unwrap()
        .contains(&(n, x.chain_hash)));

    let (y, ym) = build(&mut c, 1, t).await;
    let announce: Bus = ym
        .iter()
        .filter(|(_, g)| !matches!(g, LogGossip::Applied { .. }))
        .cloned()
        .collect();
    // C applies Y (B's own share is kept from it, so A's is the one C needs)
    deliver_to(&mut c, &announce, 2).await;
    assert_eq!(step(&mut c, 2).await, Step::Applied { seq: n });
    let _ = take_bus(&c);
    // A applies Y; its share reaches C
    deliver_to(&mut c, &announce, 0).await;
    assert_eq!(step(&mut c, 0).await, Step::Applied { seq: n });
    let am = take_bus(&c);
    deliver_to(&mut c, &shares_only(&am), 2).await;
    c.world.check();
    assert_eq!(c.chain_at(2, n), Some(y.chain_hash));
    assert!(
        c.cert_at(2, n).is_some(),
        "C certifies Y with A's share: {}",
        c.diag()
    );
    assert_eq!(c.world.quorate(n), vec![y.chain_hash]);
    c.certs_are_the_quorate_batch(n, "own and peer shares mixed");
}

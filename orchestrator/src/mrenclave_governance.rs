//! β4 Thread B — driving the membership-governed MRENCLAVE allowlist.
//!
//! The allowlist is what turns an MRENCLAVE bump from a rip-and-replace into a
//! governed transition: it is the standing "this measurement is trusted" record
//! that `ecall_la_export_state` now requires (in ADDITION to the per-ceremony
//! delegation quorum) before it will migrate state to a new enclave.
//!
//! Note what this module deliberately does NOT do: it never computes a signing
//! hash. Operators sign through typed enclave routes that take the STRUCTURED
//! operation and re-derive the domain-separated message in-enclave, so there is
//! no canonical encoding duplicated on this side and therefore nothing that can
//! drift from the enclave's — unlike β1, where the orchestrator does encode and
//! frozen cross-language vectors are needed to pin it.
//!
//! Pure orchestration over injected traits, so the decision logic is unit-tested
//! without an enclave or a cluster.

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;

use crate::membership_coordinator::NodeSealResult;

/// Operations, mirroring `TrustedMrenclaves.h`. Kept as plain constants rather
/// than an enum because the value crosses the FFI/JSON boundary verbatim.
pub const OP_ADD: u8 = 1;
pub const OP_REMOVE: u8 = 2;

/// Reproducible-build floor, mirroring `TRUSTED_MRENCLAVES_REPRO_MIN`. The
/// ENCLAVE is the authority — this copy only lets the driver fail early with a
/// clear operator message instead of after a round-trip.
pub const REPRO_MIN: usize = 2;

/// Governance-descriptor domain — MUST be byte-identical to the enclave's
/// `kTrustedMrenclaveGovDescriptorDomain` (32 bytes, no NUL).
const MRENCLAVE_GOV_DESCRIPTOR_DOMAIN: &[u8; 32] = b"PERP_MRENCLAVE_GOV_DESCRIPTOR_v2";

/// The generation a descriptor is valid in. The enclave derives both values itself; the
/// signer only displays and binds them, so a descriptor authorizes in exactly one generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GovContext {
    /// MRENCLAVE of the enclave that will verify the descriptor (its `/version`).
    pub governing_mrenclave: [u8; 32],
    /// That enclave's current signer-list epoch digest (`/v1/admin/signerlist/epoch-digest`).
    pub membership_epoch_digest: [u8; 32],
}

/// The allowlist governance descriptor digest, exactly as the enclave re-derives it in
/// `ecall_govern_trusted_mrenclaves` (trusted_mrenclaves_canonical.cpp):
///   SHA-256(domain || op || mrenclave || escrow[20] || le64(epoch) || prev_allowlist_hash ||
///           governing_mrenclave || membership_epoch_digest).
/// Pinned cross-language by the same golden vector the enclave's host test asserts.
pub fn compute_trusted_mrenclave_descriptor_digest(
    op: u8,
    mrenclave: &[u8; 32],
    escrow: &[u8; 20],
    proposed_epoch: u64,
    prev_allowlist_hash: &[u8; 32],
    gen: &GovContext,
) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(MRENCLAVE_GOV_DESCRIPTOR_DOMAIN);
    h.update([op]);
    h.update(mrenclave);
    h.update(escrow);
    h.update(proposed_epoch.to_le_bytes());
    h.update(prev_allowlist_hash);
    h.update(gen.governing_mrenclave);
    h.update(gen.membership_epoch_digest);
    h.finalize().into()
}

/// One allowlist operation, exactly as the enclave will re-derive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GovernanceOp {
    pub op: u8,
    pub mrenclave: [u8; 32],
    pub escrow: [u8; 20],
    pub proposed_epoch: u64,
    pub prev_allowlist_hash: [u8; 32],
}

/// Reads the local enclave's current allowlist head — the epoch and digest the
/// next operation must chain onto.
#[async_trait]
pub trait AllowlistStatusSource: Send + Sync {
    async fn current(&self) -> Result<(u64, [u8; 32])>;
}

/// Collects the two operator-signed bundles. Both ride the same quorum-bundle
/// wire format the β1 seal and the Path-A delegation already use.
#[async_trait]
pub trait GovernanceBundleCollector: Send + Sync {
    /// Signatures over {op, mrenclave, epoch, prev_allowlist_hash} — the
    /// cluster's authorisation of THIS operation.
    async fn collect_governance(&self, op: &GovernanceOp) -> Result<Vec<u8>>;
    /// Signatures over the measurement alone — each signer attesting it rebuilt
    /// that binary bit-identically. Returns the bundle and the number of
    /// DISTINCT signers it contains.
    async fn collect_repro(&self, mrenclave: &[u8; 32]) -> Result<(Vec<u8>, usize)>;
}

/// Applies the operation on every node (each against its OWN loopback enclave).
#[async_trait]
pub trait ClusterGovernApplier: Send + Sync {
    async fn apply_govern(
        &self,
        op: &GovernanceOp,
        quorum_bundle: &[u8],
        repro_bundle: &[u8],
        descriptor_sigs: &[u8],
    ) -> Result<Vec<NodeSealResult>>;
}

#[derive(Debug, Clone)]
pub struct GovernanceOutcome {
    pub op: u8,
    pub mrenclave: [u8; 32],
    pub allowlist_epoch: u64,
    pub repro_signers: usize,
    pub node_results: Vec<NodeSealResult>,
}

impl GovernanceOutcome {
    pub fn all_applied(&self) -> bool {
        !self.node_results.is_empty() && self.node_results.iter().all(|r| r.ok)
    }
}

/// An allowlist operation with its two bundles, ready to apply (legacy: on every node's enclave;
/// log mode: as one E9 entry).
#[derive(Debug, Clone)]
pub struct PreparedGovernance {
    pub op: GovernanceOp,
    pub quorum_bundle: Vec<u8>,
    pub repro_bundle: Vec<u8>,
    pub repro_signers: usize,
}

/// The shape check the enclave would otherwise answer only after the quorum round: a non-empty
/// multiple of 64 bytes (raw ed25519 signatures, concatenated).
pub fn check_descriptor_sigs(descriptor_sigs: &[u8]) -> Result<()> {
    if descriptor_sigs.is_empty() || descriptor_sigs.len() % 64 != 0 {
        bail!(
            "governance descriptor signature missing or malformed ({} bytes; need a non-empty \
             multiple of 64) — sign it with `sign-mrenclave-govern-descriptor` against the \
             allowlist head this op chains onto (the enclave refuses without it)",
            descriptor_sigs.len()
        );
    }
    Ok(())
}

/// Read the allowlist head, chain the operation onto it, and collect both bundles.
///
/// Ordering matters: the allowlist head is read FIRST so the operation is
/// chained onto the current state, and for an admit the reproducible-build proof
/// is gathered BEFORE the cluster is touched — an admit that cannot meet the
/// floor must fail without consuming an allowlist epoch anywhere.
///
/// `expect_head`: the (epoch, digest) the caller's descriptor was signed against. When given and the
/// head has moved, this refuses before any signature is collected (the descriptor binds the head, so
/// the enclave would refuse it anyway, after a wasted round).
pub async fn prepare_governance(
    op: u8,
    mrenclave: [u8; 32],
    escrow: [u8; 20],
    descriptor_sigs: &[u8],
    expect_head: Option<(u64, [u8; 32])>,
    status: &dyn AllowlistStatusSource,
    collector: &dyn GovernanceBundleCollector,
) -> Result<PreparedGovernance> {
    if op != OP_ADD && op != OP_REMOVE {
        bail!("unknown allowlist op {op} (expected {OP_ADD}=add or {OP_REMOVE}=remove)");
    }
    check_descriptor_sigs(descriptor_sigs)?;

    let (current_epoch, prev_allowlist_hash) = status
        .current()
        .await
        .context("read the local enclave's allowlist head")?;
    if let Some((epoch, prev)) = expect_head {
        if current_epoch.checked_add(1) != Some(epoch) || prev != prev_allowlist_hash {
            bail!(
                "the allowlist head moved: the descriptor was signed for epoch {epoch} over {}, the \
                 head is now epoch {current_epoch} digest {} — build and sign again",
                hex::encode(prev),
                hex::encode(prev_allowlist_hash)
            );
        }
    }

    let gov_op = GovernanceOp {
        op,
        mrenclave,
        escrow,
        proposed_epoch: current_epoch
            .checked_add(1)
            .context("the allowlist epoch is at its maximum")?,
        prev_allowlist_hash,
    };

    // L3 first, and only for an admit. A veto deliberately needs no proof:
    // moving toward LESS trust must never be harder than moving toward more.
    let (repro_bundle, repro_signers) = if op == OP_ADD {
        let (bundle, distinct) = collector
            .collect_repro(&mrenclave)
            .await
            .context("collect the reproducible-build proof")?;
        if distinct < REPRO_MIN {
            // The enclave enforces this too; failing here just gives the
            // operator the actionable message instead of a rejection code.
            return Err(anyhow!(
                "reproducible-build proof has {distinct} distinct signer(s), need at least \
                 {REPRO_MIN} — a measurement no independent operator reproduced must not be \
                 admitted (invariant 7)"
            ));
        }
        (bundle, distinct)
    } else {
        (Vec::new(), 0)
    };

    let quorum_bundle = collector
        .collect_governance(&gov_op)
        .await
        .context("collect the cluster's authorisation of this allowlist operation")?;

    Ok(PreparedGovernance {
        op: gov_op,
        quorum_bundle,
        repro_bundle,
        repro_signers,
    })
}

/// Admit or veto a measurement across the cluster (legacy mode: each node's enclave applies it; in
/// log mode the node-local route is refused and the operation travels as an E9, crate::log_allowlist).
pub async fn run_mrenclave_governance(
    op: u8,
    mrenclave: [u8; 32],
    escrow: [u8; 20],
    // The governance-key descriptor signature(s) over THIS op (concatenated 64-byte raw
    // ed25519), produced offline by `sign-mrenclave-govern-descriptor`. The enclave is the gate;
    // this side only refuses an obviously malformed value so the operator gets a message instead
    // of a rejection code after the quorum round.
    descriptor_sigs: Vec<u8>,
    status: &dyn AllowlistStatusSource,
    collector: &dyn GovernanceBundleCollector,
    applier: &dyn ClusterGovernApplier,
) -> Result<GovernanceOutcome> {
    let p = prepare_governance(
        op,
        mrenclave,
        escrow,
        &descriptor_sigs,
        None,
        status,
        collector,
    )
    .await?;

    let node_results = applier
        .apply_govern(&p.op, &p.quorum_bundle, &p.repro_bundle, &descriptor_sigs)
        .await
        .context("apply the allowlist operation across the cluster")?;

    Ok(GovernanceOutcome {
        op,
        mrenclave,
        allowlist_epoch: p.op.proposed_epoch,
        repro_signers: p.repro_signers,
        node_results,
    })
}

/// libp2p implementation of `GovernanceBundleCollector`: broadcasts one
/// `MrenclaveGovernanceRelay` per bundle and gathers signed responses until the
/// timeout, deduping by public key. Same shape and rationale as
/// `LibP2PMembershipCollector` / `LibP2PDelegationCollector`.
pub struct LibP2PGovernanceBundleCollector {
    relay_tx: tokio::sync::mpsc::Sender<crate::p2p::MrenclaveGovernanceRelay>,
    timeout: std::time::Duration,
}

impl LibP2PGovernanceBundleCollector {
    pub fn new(relay_tx: tokio::sync::mpsc::Sender<crate::p2p::MrenclaveGovernanceRelay>) -> Self {
        Self {
            relay_tx,
            timeout: std::time::Duration::from_secs(30),
        }
    }

    /// Test-only, and `cfg(test)` rather than `allow(dead_code)` so that stays true.
    /// The delegation collector's twin IS operator-settable
    /// (`delegation_timeout_secs`), because that ceremony waits on enclave work;
    /// this one waits on automatic p2p signatures, where 30s needs no knob. If a
    /// production caller ever appears, the cfg must come off deliberately.
    #[cfg(test)]
    pub fn with_timeout(mut self, t: std::time::Duration) -> Self {
        self.timeout = t;
        self
    }

    /// Broadcast one relay of the given kind and collect the quorum bundle plus
    /// the number of DISTINCT signers. The wire bundle format is the SAME one
    /// `seal_verify_quorum_bundle` consumes, so the enclave verifies it directly.
    async fn collect(
        &self,
        kind: crate::p2p::MrenclaveSignKind,
        mrenclave: &[u8; 32],
        op: u8,
        proposed_epoch: u64,
        prev_allowlist_hash: &[u8; 32],
    ) -> Result<(Vec<u8>, usize)> {
        use uuid::Uuid;
        let request_id = format!("mrenclave-gov-{}", Uuid::new_v4());
        let (responses_tx, mut responses_rx) = tokio::sync::mpsc::channel(32);

        self.relay_tx
            .send(crate::p2p::MrenclaveGovernanceRelay {
                request_id,
                kind,
                mrenclave: *mrenclave,
                op,
                proposed_epoch,
                prev_allowlist_hash: *prev_allowlist_hash,
                responses_tx,
            })
            .await
            .context("send MrenclaveGovernanceRelay to p2p run-loop")?;

        // (compressed_pubkey, DER signature) per distinct responder.
        let mut entries: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let resp = match tokio::time::timeout(remaining, responses_rx.recv()).await {
                Ok(Some(m)) => m,
                _ => break,
            };
            if let crate::p2p::SigningMessage::Response {
                der_signature: Some(der_hex),
                compressed_pubkey: Some(pk_hex),
                error: None,
                ..
            } = resp
            {
                let pk = hex::decode(&pk_hex).unwrap_or_default();
                let der = hex::decode(&der_hex).unwrap_or_default();
                if pk.len() == 33 && !der.is_empty() && !entries.iter().any(|(p, _)| *p == pk) {
                    entries.push((pk, der));
                }
            }
        }

        if entries.is_empty() {
            bail!(
                "collected zero allowlist-governance responses within {:?}; \
                 check the operator quorum is online + the gossipsub mesh is healthy",
                self.timeout
            );
        }

        let distinct = entries.len();
        Ok((build_quorum_bundle(&entries), distinct))
    }
}

/// Encode the collected (pubkey, signature) pairs into the quorum-bundle wire
/// format the enclave's `seal_verify_quorum_bundle` consumes:
///   u32 version=1 || u32 count || { pk[33] || u8 sig_len || sig[sig_len] }…
/// (little-endian, matching `membership_coordinator::build_quorum_bundle`).
/// Thin alias — the bytes live in `crate::quorum_bundle`.
fn build_quorum_bundle(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
    crate::quorum_bundle::build(entries)
}

#[async_trait]
impl GovernanceBundleCollector for LibP2PGovernanceBundleCollector {
    async fn collect_governance(&self, op: &GovernanceOp) -> Result<Vec<u8>> {
        let (bundle, _) = self
            .collect(
                crate::p2p::MrenclaveSignKind::Governance,
                &op.mrenclave,
                op.op,
                op.proposed_epoch,
                &op.prev_allowlist_hash,
            )
            .await?;
        Ok(bundle)
    }

    async fn collect_repro(&self, mrenclave: &[u8; 32]) -> Result<(Vec<u8>, usize)> {
        // op/epoch/prev are irrelevant to a repro signature (bound to the
        // measurement only) — pass zeros; the receiver ignores them for Repro.
        self.collect(
            crate::p2p::MrenclaveSignKind::Repro,
            mrenclave,
            0,
            0,
            &[0u8; 32],
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Status(u64, [u8; 32]);
    #[async_trait]
    impl AllowlistStatusSource for Status {
        async fn current(&self) -> Result<(u64, [u8; 32])> {
            Ok((self.0, self.1))
        }
    }

    struct Collector {
        repro_distinct: usize,
        seen_gov: Mutex<Option<GovernanceOp>>,
        repro_called: Mutex<bool>,
    }
    impl Collector {
        fn new(repro_distinct: usize) -> Self {
            Self {
                repro_distinct,
                seen_gov: Mutex::new(None),
                repro_called: Mutex::new(false),
            }
        }
    }
    #[async_trait]
    impl GovernanceBundleCollector for Collector {
        async fn collect_governance(&self, op: &GovernanceOp) -> Result<Vec<u8>> {
            *self.seen_gov.lock().unwrap() = Some(op.clone());
            Ok(vec![0xAA, 0xBB])
        }
        async fn collect_repro(&self, _: &[u8; 32]) -> Result<(Vec<u8>, usize)> {
            *self.repro_called.lock().unwrap() = true;
            Ok((vec![0xCC], self.repro_distinct))
        }
    }

    /// What the applier was broadcast: (operation, governance bundle, repro bundle).
    type SeenApply = Option<(GovernanceOp, Vec<u8>, Vec<u8>, Vec<u8>)>;

    /// A well-formed (64-byte) governance descriptor signature for the plumbing tests. Its
    /// cryptographic validity is the ENCLAVE's check; here we prove it is carried unchanged.
    const DESC: [u8; 64] = [0x5A; 64];

    struct Applier {
        nodes: Vec<String>,
        seen: Mutex<SeenApply>,
    }
    impl Applier {
        fn new(n: usize) -> Self {
            Self {
                nodes: (1..=n).map(|i| format!("n{i}")).collect(),
                seen: Mutex::new(None),
            }
        }
    }
    #[async_trait]
    impl ClusterGovernApplier for Applier {
        async fn apply_govern(
            &self,
            op: &GovernanceOp,
            quorum_bundle: &[u8],
            repro_bundle: &[u8],
            descriptor_sigs: &[u8],
        ) -> Result<Vec<NodeSealResult>> {
            *self.seen.lock().unwrap() = Some((
                op.clone(),
                quorum_bundle.to_vec(),
                repro_bundle.to_vec(),
                descriptor_sigs.to_vec(),
            ));
            Ok(self
                .nodes
                .iter()
                .map(|n| NodeSealResult {
                    node: n.clone(),
                    ok: true,
                    error: None,
                })
                .collect())
        }
    }

    /// An admit chains onto the current head and carries both bundles.
    #[tokio::test]
    async fn admit_chains_onto_head_and_carries_both_bundles() {
        let status = Status(4, [0xBB; 32]);
        let collector = Collector::new(3);
        let applier = Applier::new(3);

        let out = run_mrenclave_governance(
            OP_ADD,
            [0x11; 32],
            [0xAA; 20],
            DESC.to_vec(),
            &status,
            &collector,
            &applier,
        )
        .await
        .unwrap();

        assert_eq!(out.allowlist_epoch, 5, "epoch must be head + 1");
        assert_eq!(out.repro_signers, 3);
        assert!(out.all_applied());

        let (op, gov, repro, desc) = applier.seen.lock().unwrap().clone().unwrap();
        assert_eq!(
            desc,
            DESC.to_vec(),
            "the descriptor must reach every node unchanged"
        );
        assert_eq!(op.proposed_epoch, 5);
        assert_eq!(
            op.prev_allowlist_hash, [0xBB; 32],
            "must chain onto the head"
        );
        assert_eq!(op.op, OP_ADD);
        assert_eq!(gov, vec![0xAA, 0xBB]);
        assert_eq!(repro, vec![0xCC], "an admit must carry the repro proof");
    }

    /// The L3 floor is enforced BEFORE the cluster is touched: an admit that
    /// cannot prove independent reproduction must not consume an epoch anywhere.
    #[tokio::test]
    async fn admit_below_repro_floor_fails_before_touching_the_cluster() {
        let status = Status(0, [0u8; 32]);
        let collector = Collector::new(1); // only the builder attested
        let applier = Applier::new(3);

        let err = run_mrenclave_governance(
            OP_ADD,
            [0x11; 32],
            [0xAA; 20],
            DESC.to_vec(),
            &status,
            &collector,
            &applier,
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("distinct signer"), "got: {err}");
        assert!(
            applier.seen.lock().unwrap().is_none(),
            "no node may be contacted when the reproduction floor is unmet"
        );
        assert!(
            collector.seen_gov.lock().unwrap().is_none(),
            "the governance bundle must not even be collected"
        );
    }

    /// A veto needs no reproducible-build proof — vetoing moves toward LESS
    /// trust and must never be harder than admitting.
    #[tokio::test]
    async fn veto_requires_no_repro_proof() {
        let status = Status(7, [0xCD; 32]);
        let collector = Collector::new(0);
        let applier = Applier::new(2);

        let out = run_mrenclave_governance(
            OP_REMOVE,
            [0x22; 32],
            [0xAA; 20],
            DESC.to_vec(),
            &status,
            &collector,
            &applier,
        )
        .await
        .unwrap();

        assert_eq!(out.allowlist_epoch, 8);
        assert_eq!(out.repro_signers, 0);
        assert!(
            !*collector.repro_called.lock().unwrap(),
            "a veto must not even ask for a reproduction proof"
        );
        let (_, _, repro, desc) = applier.seen.lock().unwrap().clone().unwrap();
        assert_eq!(desc, DESC.to_vec(), "a veto carries the descriptor too");
        assert!(repro.is_empty(), "a veto carries no repro bundle");
    }

    /// The real libp2p collector's timeout and dedup paths.
    ///
    /// Its structurally identical siblings (`membership_apply`, `path_a_delegation`) have
    /// tests like this; this one did not, and the unused `with_timeout` builder was the
    /// only visible trace of that. A blanket `allow(dead_code)` on the module hid it — which
    /// is how a missing test on a governance path stays invisible.
    #[tokio::test]
    async fn the_real_collector_dedups_by_signer_and_closes_on_timeout() {
        use crate::p2p::{MrenclaveGovernanceRelay, MrenclaveSignKind, SigningMessage};
        use std::time::Duration;
        use tokio::sync::mpsc;

        fn resp(pk: &str, der: &str) -> SigningMessage {
            SigningMessage::Response {
                request_id: "mrenclave-gov-x".into(),
                signer_xrpl_address: "rTest".into(),
                der_signature: Some(der.into()),
                compressed_pubkey: Some(pk.into()),
                error: None,
            }
        }

        let (tx, mut rx) = mpsc::channel::<MrenclaveGovernanceRelay>(4);
        let responder = tokio::spawn(async move {
            let relay = rx.recv().await.unwrap();
            let a = "02".to_string() + &"aa".repeat(32);
            let b = "02".to_string() + &"bb".repeat(32);
            // The SAME signer twice, then a second distinct one. A quorum counts distinct
            // signers, so a duplicate must not inflate the count toward the repro floor.
            let _ = relay.responses_tx.send(resp(&a, "3044dead")).await;
            let _ = relay.responses_tx.send(resp(&a, "3044beef")).await;
            let _ = relay.responses_tx.send(resp(&b, "3044f00d")).await;
            // A third signer never answers; the window must close on its own.
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let collector =
            LibP2PGovernanceBundleCollector::new(tx).with_timeout(Duration::from_millis(300));
        let (bundle, distinct) = collector
            .collect(
                MrenclaveSignKind::Governance,
                &[0x11; 32],
                OP_ADD,
                7,
                &[0x22; 32],
            )
            .await
            .expect("a partial collection still returns what it got");

        assert_eq!(distinct, 2, "the duplicate signer must be counted once");
        assert!(!bundle.is_empty());
        responder.abort();
    }

    #[tokio::test]
    async fn unknown_op_is_refused() {
        let status = Status(1, [0u8; 32]);
        let collector = Collector::new(9);
        let applier = Applier::new(1);
        let err = run_mrenclave_governance(
            9,
            [0x11; 32],
            [0xAA; 20],
            DESC.to_vec(),
            &status,
            &collector,
            &applier,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown allowlist op"),
            "got: {err}"
        );
    }

    /// A missing or malformed descriptor is refused BEFORE the cluster is touched (no
    /// quorum round, no apply) — the operator gets the actionable message, not a -18 later.
    #[tokio::test]
    async fn a_missing_or_malformed_descriptor_is_refused_before_the_cluster_is_touched() {
        for bad in [Vec::new(), vec![0x5A; 63], vec![0x5A; 65]] {
            let status = Status(4, [0xBB; 32]);
            let collector = Collector::new(3);
            let applier = Applier::new(3);
            let err = run_mrenclave_governance(
                OP_ADD,
                [0x11; 32],
                [0xAA; 20],
                bad.clone(),
                &status,
                &collector,
                &applier,
            )
            .await
            .expect_err("a malformed descriptor must be refused");
            assert!(
                format!("{err:#}").contains("governance descriptor"),
                "{err:#}"
            );
            assert!(
                applier.seen.lock().unwrap().is_none(),
                "len {}: nothing applied",
                bad.len()
            );
        }
    }

    /// Cross-language pin: the SAME golden vectors the enclave's host test asserts
    /// (test_xrpl_signerlist.cpp test_d1_gov_descriptor_frozen_vector), computed independently
    /// with Python hashlib. A drift on either side fail-closes every governance op.
    #[test]
    fn descriptor_digest_matches_the_enclave_golden_vectors() {
        // Same inputs and values as the enclave's test_d1_gov_descriptor_frozen_vector,
        // computed independently with Python hashlib.
        let gen = GovContext {
            governing_mrenclave: [0x44; 32],
            membership_epoch_digest: [0x55; 32],
        };
        let d_add = compute_trusted_mrenclave_descriptor_digest(
            OP_ADD,
            &[0x11; 32],
            &[0x33; 20],
            7,
            &[0x22; 32],
            &gen,
        );
        assert_eq!(
            hex::encode(d_add),
            "36914cc89ea15a3e6aeca5240e362aa0f06d174806f2b80eee6a1b8783d173f4"
        );
        let d_rm = compute_trusted_mrenclave_descriptor_digest(
            OP_REMOVE,
            &[0x11; 32],
            &[0x33; 20],
            7,
            &[0x22; 32],
            &gen,
        );
        assert_eq!(
            hex::encode(d_rm),
            "ee32d6eb9a10c0d2f610235a87b24bfae94714baa66887c6abe5ba8bc0f8e37d"
        );
    }
}

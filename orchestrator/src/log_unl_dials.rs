//! #225 E2: an owner-signed change of the replicated log's UNL trust dials (quorum_num/quorum_den).
//!
//! The automatic E2 producer is anchor-only: it never changes the dials and carries no owner signature.
//! A dial change needs, in the same UNL_POLICY entry, the members' quorum over the step AND at least the
//! governance threshold of distinct ROLES over the log-domain owner descriptor
//! (`unl_e2::log_gov_digest`, `PERP_UNL_LOG_POLICY_GOV_DESCRIPTOR_v1`). The roles sign OFFLINE with
//! `sign-log-unl-policy-descriptor`, one run per role; `gov-combine-sigs` assembles the bundle.
//!
//! Two steps on the log admin listener (the operator-only surface of `--log-propose-listen`), on the
//! LEADER (the step is held on the node that receives it, and only the producing leader frames it):
//! 1. `POST /v1/admin/log/unl-dials/build {pinned_ledger_seq, quorum_num, quorum_den}`: reads the log
//!    trust section and the generation from this node's enclave and answers the exact fields the
//!    descriptor binds and its digest. Nothing is signed or held.
//! 2. `POST /v1/admin/log/unl-dials/propose {proposed_epoch, prev_hash, pinned_ledger_seq, quorum_num,
//!    quorum_den, descriptor_sigs_hex}`: fail closed — refuses unless the step changes the dials, extends
//!    the section as it stands now, and the bundle carries the threshold of distinct roles over the
//!    descriptor in THIS enclave's generation (`GovAuthority::verify`, as `gov-combine-sigs` runs). Then it
//!    is held for the producer, which collects the members' quorum, proves S and frames the entry
//!    (`unl_e2::owner_signed_entry`, verifying again). The anchor must land within `unl_e2::ANCHOR_W`
//!    ledgers below the proven S, so sign with a recent validated ledger and propose promptly.
//!
//! The enclave is the only judge (perp_log_trust_apply_policy): these checks keep a step it must refuse
//! from costing a ceremony.

use std::sync::Arc;

use anyhow::{ensure, Context, Result};
use serde::Deserialize;

use crate::log_allowlist::{hex32, GovContextSource};
use crate::log_entry::UnlPolicy;
use crate::log_node::LogTrustSource;
use crate::unl_e2::{extends_section, log_gov_digest, owner_required, OwnerDial, OwnerDialSlot};

/// What the routes run against.
pub struct DialAdmin {
    pub escrow: [u8; 20],
    pub escrow_r: String,
    pub trust: Arc<dyn LogTrustSource>,
    pub context: Arc<dyn GovContextSource>,
    pub authority: crate::gov_authority::GovAuthority,
    pub slot: OwnerDialSlot,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildReq {
    pub pinned_ledger_seq: u64,
    pub quorum_num: u32,
    pub quorum_den: u32,
}

/// The step the section takes next with these dials and this anchor; refused unless it is a dial change
/// that extends the section.
async fn next_step(a: &DialAdmin, anchor: u64, num: u32, den: u32) -> Result<UnlPolicy> {
    let sec = a.trust.section().await?;
    ensure!(
        owner_required((sec.quorum_num, sec.quorum_den), (num, den)),
        "the dials are already {num}/{den}: an anchor-only step needs no owner signature \
         (the producer re-anchors by itself)"
    );
    let p = UnlPolicy {
        epoch: sec
            .unl_epoch
            .checked_add(1)
            .context("the section's epoch cannot advance")?,
        prev_hash: sec.digest,
        pinned_ledger_seq: anchor,
        quorum_num: num,
        quorum_den: den,
    };
    extends_section(&sec, &p)?;
    Ok(p)
}

/// Step 1: the fields the descriptor binds, and its digest.
pub async fn build(a: &DialAdmin, r: BuildReq) -> Result<serde_json::Value> {
    let p = next_step(a, r.pinned_ledger_seq, r.quorum_num, r.quorum_den).await?;
    let gen = a.context.context().await?;
    let digest = log_gov_digest(&a.escrow, &p, &gen);
    Ok(serde_json::json!({
        "status": "ok",
        "escrow": a.escrow_r,
        "proposed_epoch": p.epoch,
        "prev_hash": hex::encode(p.prev_hash),
        "pinned_ledger_seq": p.pinned_ledger_seq,
        "quorum_num": p.quorum_num,
        "quorum_den": p.quorum_den,
        "governing_mrenclave": hex::encode(gen.governing_mrenclave),
        "membership_epoch_digest": hex::encode(gen.membership_epoch_digest),
        "descriptor_digest": hex::encode(digest),
        "threshold": a.authority.threshold(),
        "next": "each role signs these fields offline with sign-log-unl-policy-descriptor; \
                 gov-combine-sigs assembles the bundle; then POST unl-dials/propose on the leader",
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposeReq {
    pub proposed_epoch: u64,
    pub prev_hash: String,
    pub pinned_ledger_seq: u64,
    pub quorum_num: u32,
    pub quorum_den: u32,
    /// the combined governance bundle (`gov-combine-sigs`: concatenated 64-byte signatures, hex)
    pub descriptor_sigs_hex: String,
}

/// Step 2: verify the governance bundle against the section as it stands, then hold the step for the
/// producer.
pub async fn propose(a: &DialAdmin, r: ProposeReq) -> Result<serde_json::Value> {
    let prev = hex32("prev_hash", &r.prev_hash)?;
    let sigs = hex::decode(r.descriptor_sigs_hex.trim().trim_start_matches("0x"))
        .context("descriptor_sigs_hex is not hex")?;
    let p = next_step(a, r.pinned_ledger_seq, r.quorum_num, r.quorum_den).await?;
    ensure!(
        p.epoch == r.proposed_epoch && p.prev_hash == prev,
        "the log trust section moved since the descriptor was built (now epoch {} prev {}): \
         build and sign again",
        p.epoch,
        hex::encode(p.prev_hash)
    );
    let gen = a.context.context().await?;
    let digest = log_gov_digest(&a.escrow, &p, &gen);
    a.authority.verify(&digest, &sigs).context(
        "the governance bundle does not authorize this step in this enclave's generation",
    )?;
    let roles = a.authority.approving_roles(&digest, &sigs)?;
    let held = OwnerDial {
        policy: p.clone(),
        owner_sigs: sigs,
    };
    let replaced = {
        let mut g = a
            .slot
            .lock()
            .map_err(|_| anyhow::anyhow!("the dial-change slot is poisoned"))?;
        g.replace(held).is_some()
    };
    Ok(serde_json::json!({
        "status": "held",
        "descriptor_digest": hex::encode(digest),
        "roles": roles.iter().map(|i| i + 1).collect::<Vec<_>>(),
        "proposed_epoch": p.epoch,
        "replaced_a_held_step": replaced,
        "next": "the producer frames it at its next E2 check if this node leads; it is dropped if its \
                 anchor falls more than 256 ledgers below the newest provable ledger",
    }))
}

pub fn router(a: Arc<DialAdmin>) -> axum::Router {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    fn answer(r: Result<serde_json::Value>) -> axum::response::Response {
        match r {
            Ok(v) => axum::Json(v).into_response(),
            Err(e) => (
                StatusCode::BAD_REQUEST,
                axum::Json(serde_json::json!({"status": "error", "message": format!("{e:#}")})),
            )
                .into_response(),
        }
    }
    let a1 = a.clone();
    axum::Router::new()
        .route(
            "/v1/admin/log/unl-dials/build",
            axum::routing::post(move |body: axum::body::Bytes| {
                let a = a1.clone();
                async move {
                    answer(match serde_json::from_slice::<BuildReq>(&body) {
                        Ok(r) => build(&a, r).await,
                        Err(e) => Err(anyhow::anyhow!("bad request: {e}")),
                    })
                }
            }),
        )
        .route(
            "/v1/admin/log/unl-dials/propose",
            axum::routing::post(move |body: axum::body::Bytes| {
                let a = a.clone();
                async move {
                    answer(match serde_json::from_slice::<ProposeReq>(&body) {
                        Ok(r) => propose(&a, r).await,
                        Err(e) => Err(anyhow::anyhow!("bad request: {e}")),
                    })
                }
            }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use ed25519_dalek::{Signer, SigningKey};

    struct Fake;
    #[async_trait]
    impl LogTrustSource for Fake {
        async fn section(&self) -> Result<crate::unl_e2::Section> {
            Ok(crate::unl_e2::Section {
                unl_epoch: 3,
                digest: [0xDD; 32],
                pinned_ledger_seq: 1_000,
                quorum_num: 5,
                quorum_den: 6,
                proven_ledger: 1_050,
            })
        }
    }
    const GEN: crate::mrenclave_governance::GovContext = crate::mrenclave_governance::GovContext {
        governing_mrenclave: [0x44; 32],
        membership_epoch_digest: [0x55; 32],
    };
    #[async_trait]
    impl GovContextSource for Fake {
        async fn context(&self) -> Result<crate::mrenclave_governance::GovContext> {
            Ok(GEN)
        }
    }
    /// throwaway test roles, k = 2 of 3 (as `gov_authority`'s tests)
    fn role(i: u8) -> SigningKey {
        SigningKey::from_bytes(&[i; 32])
    }
    fn admin() -> DialAdmin {
        DialAdmin {
            escrow: [0x33; 20],
            escrow_r: "rTest".into(),
            trust: Arc::new(Fake),
            context: Arc::new(Fake),
            authority: crate::gov_authority::GovAuthority::new(
                (1..=3)
                    .map(|i| role(i).verifying_key().to_bytes())
                    .collect(),
                2,
            )
            .unwrap(),
            slot: Default::default(),
        }
    }
    fn step() -> UnlPolicy {
        UnlPolicy {
            epoch: 4,
            prev_hash: [0xDD; 32],
            pinned_ledger_seq: 1_092,
            quorum_num: 4,
            quorum_den: 5,
        }
    }
    fn req(sigs: &[u8]) -> ProposeReq {
        let p = step();
        ProposeReq {
            proposed_epoch: p.epoch,
            prev_hash: hex::encode(p.prev_hash),
            pinned_ledger_seq: p.pinned_ledger_seq,
            quorum_num: p.quorum_num,
            quorum_den: p.quorum_den,
            descriptor_sigs_hex: hex::encode(sigs),
        }
    }
    fn signed(keys: &[u8]) -> Vec<u8> {
        let d = log_gov_digest(&[0x33; 20], &step(), &GEN);
        keys.iter()
            .flat_map(|i| role(*i).sign(&d).to_bytes())
            .collect()
    }

    #[tokio::test]
    async fn build_answers_the_descriptor_the_roles_sign() {
        let a = admin();
        let v = build(
            &a,
            BuildReq {
                pinned_ledger_seq: 1_092,
                quorum_num: 4,
                quorum_den: 5,
            },
        )
        .await
        .unwrap();
        assert_eq!(v["proposed_epoch"], 4);
        assert_eq!(v["prev_hash"], hex::encode([0xDD; 32]));
        assert_eq!(
            v["descriptor_digest"],
            hex::encode(log_gov_digest(&[0x33; 20], &step(), &GEN))
        );
        // anchor-only (the section's dials) needs no owner: refused; so is a step that cannot apply
        for (anchor, n, d) in [(1_092, 5, 6), (999, 4, 5), (1_092, 3, 5)] {
            assert!(build(
                &a,
                BuildReq {
                    pinned_ledger_seq: anchor,
                    quorum_num: n,
                    quorum_den: d,
                },
            )
            .await
            .is_err());
        }
    }

    #[tokio::test]
    async fn propose_holds_the_step_only_with_k_distinct_roles() {
        let a = admin();
        for (label, sigs) in [
            ("1 role", signed(&[1])),
            ("the same role twice", signed(&[2, 2])),
            ("1 role + a foreign key", signed(&[3, 9])),
            ("nothing", vec![]),
        ] {
            assert!(propose(&a, req(&sigs)).await.is_err(), "{label}");
            assert!(a.slot.lock().unwrap().is_none(), "{label}: nothing held");
        }
        // a stale epoch / prev (the section moved since build)
        let mut stale = req(&signed(&[1, 3]));
        stale.proposed_epoch = 3;
        assert!(propose(&a, stale).await.is_err());
        // 2 distinct roles: held, exactly as signed
        let good = signed(&[1, 3]);
        let v = propose(&a, req(&good)).await.unwrap();
        assert_eq!(v["status"], "held");
        assert_eq!(v["roles"], serde_json::json!([1, 3]));
        assert_eq!(
            *a.slot.lock().unwrap(),
            Some(OwnerDial {
                policy: step(),
                owner_sigs: good,
            })
        );
    }
}

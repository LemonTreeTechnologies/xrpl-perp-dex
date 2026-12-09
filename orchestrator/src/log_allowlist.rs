//! Log-mode upgrade tooling: an MRENCLAVE allowlist proposal (E9) for a new enclave measurement.
//!
//! Under the replicated log the allowlist is log state: the node-local governance route is refused
//! (-125) and an operation changes the allowlist only as an E9 entry that every member's enclave applies
//! with the same step (trusted_mrenclaves_next) against the log's replicated signer set. A Path-A export
//! admits its target against this allowlist, so the new measurement must be added by an E9 before the
//! upgrade.
//!
//! An E9 carries three proofs, and this module gathers them without ever holding a key:
//! - the members' quorum over {op, mrenclave, epoch, prev_allowlist_hash}: collected over the p2p relay
//!   (each member's enclave signs through its typed route);
//! - for an add, the reproducible-build proof of at least two distinct operators: collected the same way;
//! - the governance key's descriptor: signed OFFLINE by its holder with `sign-mrenclave-govern-descriptor`.
//!
//! So the flow is two steps on the log admin listener (the operator-only surface of
//! `--log-propose-listen`):
//! 1. `POST /v1/admin/log/allowlist/build {op, mrenclave}`: reads the allowlist head and the generation
//!    context from this node's enclave and answers the exact fields the descriptor binds and its digest.
//!    Nothing is signed or proposed. The key holder signs those fields offline.
//! 2. `POST /v1/admin/log/allowlist/propose {op, mrenclave, proposed_epoch, prev_allowlist_hash,
//!    descriptor_sigs_hex}`: refuses if the head moved since step 1, collects both bundles, encodes the E9
//!    and hands it to the log loop like any proposal (held, gossiped, carried by the leader).
//!
//! The enclave is the only judge: a wrong quorum, a missing reproduction or a descriptor that does not
//! verify is refused at the leader's add and the proposal is dropped. The read-back
//! (`log-allowlist-check`) compares the replicated allowlist head across the members.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;

use crate::mrenclave_governance::{
    compute_trusted_mrenclave_descriptor_digest, prepare_governance, AllowlistStatusSource,
    GovContext, GovernanceBundleCollector, OP_ADD, OP_REMOVE,
};

/// The generation a descriptor is verified in: this enclave's own measurement and its signer-set epoch
/// digest (in log mode, the replicated set's).
#[async_trait]
pub trait GovContextSource: Send + Sync {
    async fn context(&self) -> Result<GovContext>;
}

#[async_trait]
impl GovContextSource for crate::log_client::LogClient {
    async fn context(&self) -> Result<GovContext> {
        let governing_mrenclave = self.mrenclave().await.context("reading /version")?;
        let membership_epoch_digest = self
            .membership_epoch_digest()
            .await
            .context("reading the signer-set epoch digest")?
            .context("the signer set is not bootstrapped")?;
        Ok(GovContext {
            governing_mrenclave,
            membership_epoch_digest,
        })
    }
}

#[async_trait]
impl AllowlistStatusSource for crate::log_client::LogClient {
    async fn current(&self) -> Result<(u64, [u8; 32])> {
        Ok(self.allowlist_head().await?)
    }
}

/// What the routes run against.
pub struct AllowlistAdmin {
    pub escrow: [u8; 20],
    pub escrow_r: String,
    pub status: Arc<dyn AllowlistStatusSource>,
    pub context: Arc<dyn GovContextSource>,
    /// None without `--signers-config` (no p2p relay): `build` still answers, `propose` is refused.
    pub collector: Option<Arc<dyn GovernanceBundleCollector>>,
    pub propose: tokio::sync::mpsc::Sender<crate::log_propose::Local>,
}

pub fn parse_op(op: &str) -> Result<u8> {
    match op {
        "add" => Ok(OP_ADD),
        "remove" => Ok(OP_REMOVE),
        other => bail!("op must be \"add\" or \"remove\", got {other:?}"),
    }
}

pub fn hex32(name: &str, h: &str) -> Result<[u8; 32]> {
    let b = hex::decode(h.trim().trim_start_matches("0x"))
        .with_context(|| format!("{name} is not hex"))?;
    b.try_into()
        .map_err(|b: Vec<u8>| anyhow::anyhow!("{name} must be 32 bytes, got {}", b.len()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuildReq {
    pub op: String,
    pub mrenclave: String,
}

/// Step 1: the fields the descriptor binds, and its digest.
pub async fn build(a: &AllowlistAdmin, r: BuildReq) -> Result<serde_json::Value> {
    let op = parse_op(&r.op)?;
    let mrenclave = hex32("mrenclave", &r.mrenclave)?;
    let (epoch, prev) = a
        .status
        .current()
        .await
        .context("reading the allowlist head")?;
    let proposed_epoch = epoch
        .checked_add(1)
        .context("the allowlist epoch is at its maximum")?;
    let gen = a.context.context().await?;
    let digest = compute_trusted_mrenclave_descriptor_digest(
        op,
        &mrenclave,
        &a.escrow,
        proposed_epoch,
        &prev,
        &gen,
    );
    Ok(serde_json::json!({
        "op": r.op,
        "mrenclave": hex::encode(mrenclave),
        "escrow": a.escrow_r,
        "proposed_epoch": proposed_epoch,
        "prev_allowlist_hash": hex::encode(prev),
        "governing_mrenclave": hex::encode(gen.governing_mrenclave),
        "membership_epoch_digest": hex::encode(gen.membership_epoch_digest),
        "descriptor_digest": hex::encode(digest),
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposeReq {
    pub op: String,
    pub mrenclave: String,
    /// from step 1: the head the descriptor was signed against
    pub proposed_epoch: u64,
    pub prev_allowlist_hash: String,
    /// the offline signer's output (concatenated 64-byte ed25519 signatures, hex)
    pub descriptor_sigs_hex: String,
}

/// Step 2: collect the bundles, encode the E9, hand it to the log loop.
pub async fn propose(a: &AllowlistAdmin, r: ProposeReq) -> Result<serde_json::Value> {
    let op = parse_op(&r.op)?;
    let mrenclave = hex32("mrenclave", &r.mrenclave)?;
    let prev = hex32("prev_allowlist_hash", &r.prev_allowlist_hash)?;
    let sigs = hex::decode(r.descriptor_sigs_hex.trim().trim_start_matches("0x"))
        .context("descriptor_sigs_hex is not hex")?;
    let Some(collector) = a.collector.as_ref() else {
        bail!(
            "this node has no signing relay (--signers-config): it cannot collect the members' \
             quorum; propose from a member that has one"
        );
    };
    let p = prepare_governance(
        op,
        mrenclave,
        a.escrow,
        &sigs,
        Some((r.proposed_epoch, prev)),
        &*a.status,
        &**collector,
    )
    .await?;
    let blob = crate::log_propose::encode_allowlist(
        &crate::log_propose::AllowlistOp {
            op: p.op.op,
            mrenclave: p.op.mrenclave,
            escrow: p.op.escrow,
            proposed_epoch: p.op.proposed_epoch,
            prev_allowlist_hash: p.op.prev_allowlist_hash,
        },
        &p.quorum_bundle,
        &p.repro_bundle,
        &sigs,
    )?;
    let hash = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&blob))
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    a.propose
        .send(crate::log_propose::Local {
            kind: crate::log_propose::TYPE_ALLOWLIST,
            blob,
            reply: tx,
        })
        .await
        .map_err(|_| anyhow::anyhow!("the log loop is not running"))?;
    match rx.await {
        Ok(crate::log_propose::Added::New) | Ok(crate::log_propose::Added::Known) => {}
        Ok(crate::log_propose::Added::Full) => bail!("the proposal book is full"),
        Err(_) => bail!("the log loop did not answer"),
    }
    Ok(serde_json::json!({
        "status": "held",
        "blob_sha256": hash,
        "proposed_epoch": p.op.proposed_epoch,
        "repro_signers": p.repro_signers,
        "next": "the leader carries it into its next batch; check the allowlist head on every \
                 member with log-allowlist-check",
    }))
}

pub fn router(a: Arc<AllowlistAdmin>) -> axum::Router {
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
            "/v1/admin/log/allowlist/build",
            axum::routing::post(move |body: axum::body::Bytes| {
                let a = a1.clone();
                async move {
                    answer(match serde_json::from_slice::<BuildReq>(&body) {
                        Ok(r) => build(&a, r).await,
                        Err(e) => Err(anyhow::anyhow!("body: {e}")),
                    })
                }
            }),
        )
        .route(
            "/v1/admin/log/allowlist/propose",
            axum::routing::post(move |body: axum::body::Bytes| {
                let a = a.clone();
                async move {
                    answer(match serde_json::from_slice::<ProposeReq>(&body) {
                        Ok(r) => {
                            tracing::info!(op = %r.op, mrenclave = %r.mrenclave, "log admin: E9 allowlist proposal requested");
                            propose(&a, r).await
                        }
                        Err(e) => Err(anyhow::anyhow!("body: {e}")),
                    })
                }
            }),
        )
}

/// The signature file the offline signer leaves: either the bare hex, or its printed output, from which
/// the `descriptor_sigs_hex:` line is taken.
pub fn read_sigs_text(text: &str) -> Result<String> {
    let line = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("descriptor_sigs_hex:"))
        .unwrap_or(text);
    let h = line.trim().trim_start_matches("0x");
    let b = hex::decode(h).context("the signature file holds no hex signature")?;
    crate::mrenclave_governance::check_descriptor_sigs(&b)?;
    Ok(h.to_string())
}

/// `log-allowlist-build`: print the fields to sign and the offline signer's command line.
pub async fn cli_build(admin: &str, op: &str, mrenclave: &str) -> Result<()> {
    parse_op(op)?;
    hex32("--mrenclave", mrenclave)?;
    let body = serde_json::json!({"op": op, "mrenclave": mrenclave}).to_string();
    let (code, out) = crate::admin_listen::admin_call(
        admin,
        "POST",
        "/v1/admin/log/allowlist/build",
        Some(&body),
    )
    .await?;
    anyhow::ensure!(code == 200, "the log admin listener answered {code}: {out}");
    let v: serde_json::Value = serde_json::from_str(&out).context("the answer is not JSON")?;
    let f = |k: &str| {
        v[k].as_str()
            .map(str::to_string)
            .unwrap_or_else(|| v[k].to_string())
    };
    println!("Fields the governance descriptor binds (read from this node's enclave):");
    for k in [
        "op",
        "mrenclave",
        "escrow",
        "proposed_epoch",
        "prev_allowlist_hash",
        "governing_mrenclave",
        "membership_epoch_digest",
        "descriptor_digest",
    ] {
        println!("  {k:<24} {}", f(k));
    }
    println!();
    println!("The governance key holder signs OFFLINE (the key never touches this host):");
    println!(
        "  perp-dex-orchestrator sign-mrenclave-govern-descriptor --key-file <KEY_FILE> --op {} \\\n    --mrenclave {} --escrow {} --proposed-epoch {} \\\n    --prev-allowlist-hash {} --governing-mrenclave {} \\\n    --membership-epoch-digest {} > <SIG_FILE>",
        f("op"),
        f("mrenclave"),
        f("escrow"),
        f("proposed_epoch"),
        f("prev_allowlist_hash"),
        f("governing_mrenclave"),
        f("membership_epoch_digest")
    );
    println!("and checks that the descriptor_digest it prints equals the one above. Then:");
    println!(
        "  perp-dex-orchestrator log-allowlist-propose --admin {admin} --op {} --mrenclave {} \\\n    --proposed-epoch {} --prev-allowlist-hash {} --descriptor-sigs-file <SIG_FILE>",
        f("op"),
        f("mrenclave"),
        f("proposed_epoch"),
        f("prev_allowlist_hash")
    );
    Ok(())
}

/// `log-allowlist-propose`: hand the signed operation to the node's log admin route.
pub async fn cli_propose(
    admin: &str,
    op: &str,
    mrenclave: &str,
    proposed_epoch: u64,
    prev_allowlist_hash: &str,
    sigs_file: &std::path::Path,
) -> Result<()> {
    let text = std::fs::read_to_string(sigs_file)
        .with_context(|| format!("cannot read {}", sigs_file.display()))?;
    let sigs = read_sigs_text(&text)?;
    let body = serde_json::json!({
        "op": op,
        "mrenclave": mrenclave,
        "proposed_epoch": proposed_epoch,
        "prev_allowlist_hash": prev_allowlist_hash,
        "descriptor_sigs_hex": sigs,
    })
    .to_string();
    let (code, out) = crate::admin_listen::admin_call(
        admin,
        "POST",
        "/v1/admin/log/allowlist/propose",
        Some(&body),
    )
    .await?;
    anyhow::ensure!(code == 200, "the log admin listener answered {code}: {out}");
    println!("{out}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mrenclave_governance::GovernanceOp;
    use std::sync::Mutex;

    struct Head(Mutex<(u64, [u8; 32])>);
    #[async_trait]
    impl AllowlistStatusSource for Head {
        async fn current(&self) -> Result<(u64, [u8; 32])> {
            Ok(*self.0.lock().unwrap())
        }
    }
    struct Ctx;
    #[async_trait]
    impl GovContextSource for Ctx {
        async fn context(&self) -> Result<GovContext> {
            Ok(GovContext {
                governing_mrenclave: [0x0A; 32],
                membership_epoch_digest: [0xED; 32],
            })
        }
    }
    #[derive(Default)]
    struct Coll {
        repro_signers: usize,
        asked: Mutex<Vec<GovernanceOp>>,
    }
    #[async_trait]
    impl GovernanceBundleCollector for Coll {
        async fn collect_governance(&self, op: &GovernanceOp) -> Result<Vec<u8>> {
            self.asked.lock().unwrap().push(op.clone());
            Ok(vec![0x51; 12])
        }
        async fn collect_repro(&self, _: &[u8; 32]) -> Result<(Vec<u8>, usize)> {
            Ok((vec![0x52; 10], self.repro_signers))
        }
    }

    const M: &str = "4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e";

    fn admin(
        repro: usize,
    ) -> (
        Arc<AllowlistAdmin>,
        Arc<Coll>,
        tokio::sync::mpsc::Receiver<crate::log_propose::Local>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let c = Arc::new(Coll {
            repro_signers: repro,
            ..Default::default()
        });
        (
            Arc::new(AllowlistAdmin {
                escrow: [0xE5; 20],
                escrow_r: "rPlaceholderEscrowAddress".into(),
                status: Arc::new(Head(Mutex::new((4, [0x6A; 32])))),
                context: Arc::new(Ctx),
                collector: Some(c.clone()),
                propose: tx,
            }),
            c,
            rx,
        )
    }

    #[tokio::test]
    async fn build_answers_the_bound_fields_and_the_digest_and_proposes_nothing() {
        let (a, c, mut rx) = admin(2);
        let v = build(
            &a,
            BuildReq {
                op: "add".into(),
                mrenclave: M.into(),
            },
        )
        .await
        .unwrap();
        assert_eq!(v["proposed_epoch"], 5);
        assert_eq!(v["prev_allowlist_hash"], hex::encode([0x6A; 32]));
        let want = compute_trusted_mrenclave_descriptor_digest(
            OP_ADD,
            &[0x4E; 32],
            &[0xE5; 20],
            5,
            &[0x6A; 32],
            &GovContext {
                governing_mrenclave: [0x0A; 32],
                membership_epoch_digest: [0xED; 32],
            },
        );
        assert_eq!(v["descriptor_digest"], hex::encode(want));
        assert!(c.asked.lock().unwrap().is_empty(), "nothing collected");
        assert!(rx.try_recv().is_err(), "nothing proposed");
    }

    fn preq(epoch: u64, prev: [u8; 32], sigs: &str) -> ProposeReq {
        ProposeReq {
            op: "add".into(),
            mrenclave: M.into(),
            proposed_epoch: epoch,
            prev_allowlist_hash: hex::encode(prev),
            descriptor_sigs_hex: sigs.into(),
        }
    }

    #[tokio::test]
    async fn propose_encodes_the_e9_and_hands_it_to_the_log_loop() {
        let (a, _c, mut rx) = admin(2);
        let sigs = "5d".repeat(64);
        let t = tokio::spawn(async move {
            let l = rx.recv().await.unwrap();
            let _ = l.reply.send(crate::log_propose::Added::New);
            (l.kind, l.blob)
        });
        let v = propose(&a, preq(5, [0x6A; 32], &sigs)).await.unwrap();
        assert_eq!(v["status"], "held");
        let (kind, blob) = t.await.unwrap();
        assert_eq!(kind, crate::log_propose::TYPE_ALLOWLIST);
        let want = crate::log_propose::encode_allowlist(
            &crate::log_propose::AllowlistOp {
                op: OP_ADD,
                mrenclave: [0x4E; 32],
                escrow: [0xE5; 20],
                proposed_epoch: 5,
                prev_allowlist_hash: [0x6A; 32],
            },
            &[0x51; 12],
            &[0x52; 10],
            &[0x5D; 64],
        )
        .unwrap();
        assert_eq!(blob, want);
    }

    #[tokio::test]
    async fn propose_refuses_a_moved_head_before_collecting() {
        let (a, c, mut rx) = admin(2);
        let sigs = "5d".repeat(64);
        for (epoch, prev) in [(4, [0x6A; 32]), (5, [0x6B; 32])] {
            // A bounded wait: with the guard gone, propose would collect and then wait for an
            // answer that no loop gives, so the test must fail rather than hang.
            let e = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                propose(&a, preq(epoch, prev, &sigs)),
            )
            .await
            .expect("propose answers at once on a moved head")
            .unwrap_err();
            assert!(format!("{e:#}").contains("moved"), "{e:#}");
        }
        assert!(c.asked.lock().unwrap().is_empty(), "no signature collected");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn propose_refuses_bad_signatures_and_a_short_reproduction() {
        let (a, _, mut rx) = admin(2);
        assert!(propose(&a, preq(5, [0x6A; 32], "")).await.is_err());
        assert!(propose(&a, preq(5, [0x6A; 32], &"5d".repeat(63)))
            .await
            .is_err());
        let (a, _, _) = admin(1);
        let e = propose(&a, preq(5, [0x6A; 32], &"5d".repeat(64)))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("reproducible-build"), "{e:#}");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn the_signature_file_is_bare_hex_or_the_signers_output() {
        let h = "ab".repeat(64);
        assert_eq!(read_sigs_text(&format!("{h}\n")).unwrap(), h);
        let printed = format!("op: add\ndescriptor_digest:   00\ndescriptor_sigs_hex: {h}\n");
        assert_eq!(read_sigs_text(&printed).unwrap(), h);
        assert!(
            read_sigs_text("descriptor_sigs_hex: abcd").is_err(),
            "not 64 bytes"
        );
        assert!(read_sigs_text("nothing").is_err());
    }

    #[test]
    fn ops_parse() {
        assert_eq!(parse_op("add").unwrap(), OP_ADD);
        assert_eq!(parse_op("remove").unwrap(), OP_REMOVE);
        assert!(parse_op("set").is_err());
    }
}

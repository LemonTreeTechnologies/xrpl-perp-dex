//! #225 G5: set-change proposals (E8 membership epoch, E9 MRENCLAVE allowlist) on their way into the log.
//!
//! Any member takes a proposal (the admin route) and gossips it to the others. Every member keeps it in a
//! small book, so whoever is the producing leader when a batch is cut includes it, also after a leader
//! change. The leader includes the blob AS IS: its authority (the quorum bundle, the governance-key
//! descriptor, the reproducibility proof) is inside the blob and is verified by every member's enclave at
//! apply. The host checks only the framing, so a malformed blob never costs a batch slot.
//!
//! Batch rules:
//! - every E9 goes before the E8, and a batch holds at most one E8, as its LAST entry (the enclave refuses
//!   anything after an E8: the new signer set applies from the next batch);
//! - a batch that carries an E8 carries no orders.
//!
//! A proposal leaves the book when the enclave answered it at `add` (accepted or refused: a refused one is
//! never retried, its proposer re-submits), or when it expires. A member that is not the leader keeps its
//! copy until it expires; if it becomes the leader, a copy that is already in the log is refused by the
//! enclave (its epoch is no longer current + 1) and dropped.

use anyhow::{ensure, Result};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

pub const TYPE_MEMBERSHIP_EPOCH: u8 = 12;
pub const TYPE_ALLOWLIST: u8 = 13;
/// The largest proposal blob the host takes: it travels as hex inside one gossip message (`MAX_GOSSIP_LEN`,
/// 4 KiB). A 3-member E8 with a 2-of-3 bundle is ~470 bytes; this bound fits a set of about a dozen members.
pub const MAX_BLOB: usize = 1800;
/// At most this many proposals are held at once; a full book refuses a new one.
pub const MAX_HELD: usize = 8;
/// A proposal no leader took within this time is dropped.
pub const TTL: Duration = Duration::from_secs(3600);

/// E8: escrow 20 | u32 quorum | u32 count | u64 epoch | prev 32 | count × 24 | u32 bundle_len | bundle.
const MEMB_FIXED: usize = 20 + 4 + 4 + 8 + 32;
/// E9: op 1 | mrenclave 32 | escrow 20 | u64 epoch | prev 32, then three length-prefixed parts.
const ALLOW_FIXED: usize = 1 + 32 + 20 + 8 + 32;

fn be32(b: &[u8], at: usize) -> usize {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes")) as usize
}

/// The framing the enclave requires (perp_log.h), checked before a proposal is held or gossiped.
pub fn check_blob(kind: u8, b: &[u8]) -> Result<()> {
    ensure!(
        !b.is_empty() && b.len() <= MAX_BLOB,
        "blob length {} out of range",
        b.len()
    );
    match kind {
        TYPE_MEMBERSHIP_EPOCH => {
            ensure!(
                b.len() >= MEMB_FIXED + 4,
                "E8 blob shorter than its fixed part"
            );
            let count = be32(b, 24);
            ensure!(
                (1..=32).contains(&count),
                "E8 signer count {count} out of range"
            );
            let set_end = MEMB_FIXED + count * 24;
            ensure!(
                b.len() >= set_end + 4,
                "E8 blob shorter than its signer set"
            );
            let bl = be32(b, set_end);
            ensure!(
                bl >= 8 && b.len() - set_end - 4 == bl,
                "E8 bundle length does not match the blob"
            );
        }
        TYPE_ALLOWLIST => {
            ensure!(
                b.len() >= ALLOW_FIXED,
                "E9 blob shorter than its fixed part"
            );
            ensure!(
                b[0] == 1 || b[0] == 2,
                "E9 op {} is neither add nor remove",
                b[0]
            );
            let mut off = ALLOW_FIXED;
            let mut lens = [0usize; 3];
            for l in &mut lens {
                ensure!(b.len() - off >= 4, "E9 blob ends inside a length prefix");
                *l = be32(b, off);
                off += 4;
                ensure!(b.len() - off >= *l, "E9 part runs past the blob");
                off += *l;
            }
            ensure!(off == b.len(), "E9 blob has trailing bytes");
            ensure!(lens[0] >= 8, "E9 quorum bundle under 8 bytes");
        }
        k => anyhow::bail!("entry type {k} is not a set-change proposal"),
    }
    Ok(())
}

/// The log entry for a proposal: header (type, body length 32, big-endian) and the blob's SHA-256.
pub fn entry(kind: u8, blob: &[u8]) -> Vec<u8> {
    let mut e = Vec::with_capacity(5 + 32);
    e.push(kind);
    e.extend_from_slice(&32u32.to_be_bytes());
    e.extend_from_slice(&Sha256::digest(blob));
    e
}

/// A lead entry for the producer: (entry, blob).
pub type LeadEntry = (Vec<u8>, Vec<u8>);

#[derive(Debug, Clone)]
struct Held {
    kind: u8,
    blob: Vec<u8>,
    hash: [u8; 32],
    at: Instant,
}

/// What `add` did with a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New,
    /// already held: nothing changes (gossip echoes land here)
    Known,
    /// the book is full
    Full,
}

#[derive(Debug, Default)]
pub struct Book {
    held: Vec<Held>,
}

impl Book {
    /// Hold a checked proposal (the caller ran `check_blob`).
    pub fn add(&mut self, kind: u8, blob: Vec<u8>, now: Instant) -> Added {
        self.expire(now);
        let hash: [u8; 32] = Sha256::digest(&blob).into();
        if self.held.iter().any(|h| h.hash == hash) {
            return Added::Known;
        }
        if self.held.len() >= MAX_HELD {
            return Added::Full;
        }
        self.held.push(Held {
            kind,
            blob,
            hash,
            at: now,
        });
        Added::New
    }

    fn expire(&mut self, now: Instant) {
        self.held.retain(|h| now.duration_since(h.at) < TTL);
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }

    /// The lead entries for the next batch: every held E9 in arrival order, then the oldest E8 (at most
    /// one, last). Returns (entry, blob) pairs and whether an E8 is among them (then the batch takes no
    /// orders).
    pub fn for_batch(&mut self, now: Instant) -> (Vec<LeadEntry>, bool) {
        self.expire(now);
        let mut out: Vec<LeadEntry> = self
            .held
            .iter()
            .filter(|h| h.kind == TYPE_ALLOWLIST)
            .map(|h| (entry(h.kind, &h.blob), h.blob.clone()))
            .collect();
        let e8 = self.held.iter().find(|h| h.kind == TYPE_MEMBERSHIP_EPOCH);
        if let Some(h) = e8 {
            out.push((entry(h.kind, &h.blob), h.blob.clone()));
        }
        (out, e8.is_some())
    }

    /// The enclave answered this blob at `add` (accepted or refused): it leaves the book.
    pub fn settle(&mut self, blob: &[u8]) {
        let hash: [u8; 32] = Sha256::digest(blob).into();
        self.held.retain(|h| h.hash != hash);
    }
}

/// A proposal handed to this node's log loop by the admin route, and where its answer goes.
#[derive(Debug)]
pub struct Local {
    pub kind: u8,
    pub blob: Vec<u8>,
    pub reply: tokio::sync::oneshot::Sender<Added>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeBody {
    /// 12 = E8 membership epoch, 13 = E9 MRENCLAVE allowlist
    kind: u8,
    /// the side blob, hex (the enclave's layout, perp_log.h)
    blob: String,
}

/// The admin route: `POST /v1/admin/log/propose {kind, blob}`. The node checks the framing, holds the
/// proposal and gossips it to the members; the leader of the next batch includes it. The answer says only
/// that the proposal is held: the enclave's verdict comes at apply (watch the log, or the set's status).
pub fn router(tx: tokio::sync::mpsc::Sender<Local>) -> axum::Router {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    axum::Router::new().route(
        "/v1/admin/log/propose",
        axum::routing::post(move |body: axum::body::Bytes| {
            let tx = tx.clone();
            async move {
                let bad = |m: String| {
                    (
                        StatusCode::BAD_REQUEST,
                        axum::Json(serde_json::json!({"error": m})),
                    )
                        .into_response()
                };
                let b: ProposeBody = match serde_json::from_slice(&body) {
                    Ok(b) => b,
                    Err(e) => return bad(format!("body: {e}")),
                };
                let blob = match hex::decode(&b.blob) {
                    Ok(x) => x,
                    Err(_) => return bad("blob is not hex".into()),
                };
                if let Err(e) = check_blob(b.kind, &blob) {
                    return bad(format!("{e:#}"));
                }
                let hash = hex::encode(Sha256::digest(&blob));
                let (rtx, rrx) = tokio::sync::oneshot::channel();
                if tx
                    .send(Local {
                        kind: b.kind,
                        blob,
                        reply: rtx,
                    })
                    .await
                    .is_err()
                {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "the log loop is not running",
                    )
                        .into_response();
                }
                match rrx.await {
                    Ok(Added::New) | Ok(Added::Known) => {
                        axum::Json(serde_json::json!({"status": "held", "blob_sha256": hash}))
                            .into_response()
                    }
                    Ok(Added::Full) => {
                        (StatusCode::TOO_MANY_REQUESTS, "the proposal book is full").into_response()
                    }
                    Err(_) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "the log loop did not answer",
                    )
                        .into_response(),
                }
            }
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e8(count: u32, bundle: &[u8]) -> Vec<u8> {
        let mut b = vec![0xE5; 20];
        b.extend_from_slice(&2u32.to_be_bytes());
        b.extend_from_slice(&count.to_be_bytes());
        b.extend_from_slice(&7u64.to_be_bytes());
        b.extend_from_slice(&[0x6F; 32]);
        for i in 0..count {
            b.extend_from_slice(&[0x50 + i as u8; 20]);
            b.extend_from_slice(&1u32.to_be_bytes());
        }
        b.extend_from_slice(&(bundle.len() as u32).to_be_bytes());
        b.extend_from_slice(bundle);
        b
    }

    fn e9(op: u8, parts: [&[u8]; 3]) -> Vec<u8> {
        let mut b = vec![op];
        b.extend_from_slice(&[0x4D; 32]);
        b.extend_from_slice(&[0xE5; 20]);
        b.extend_from_slice(&1u64.to_be_bytes());
        b.extend_from_slice(&[0x6A; 32]);
        for p in parts {
            b.extend_from_slice(&(p.len() as u32).to_be_bytes());
            b.extend_from_slice(p);
        }
        b
    }

    #[test]
    fn the_framing_is_the_enclaves() {
        assert!(check_blob(TYPE_MEMBERSHIP_EPOCH, &e8(3, b"QUORUMOK")).is_ok());
        assert!(
            check_blob(TYPE_MEMBERSHIP_EPOCH, &e8(0, b"QUORUMOK")).is_err(),
            "zero signers"
        );
        assert!(
            check_blob(TYPE_MEMBERSHIP_EPOCH, &e8(33, b"QUORUMOK")).is_err(),
            "too many signers"
        );
        assert!(
            check_blob(TYPE_MEMBERSHIP_EPOCH, &e8(3, b"QUORUM")).is_err(),
            "bundle under 8"
        );
        let mut t = e8(3, b"QUORUMOK");
        t.push(0);
        assert!(
            check_blob(TYPE_MEMBERSHIP_EPOCH, &t).is_err(),
            "trailing byte"
        );
        t.truncate(t.len() - 2);
        assert!(
            check_blob(TYPE_MEMBERSHIP_EPOCH, &t).is_err(),
            "short bundle"
        );

        assert!(check_blob(TYPE_ALLOWLIST, &e9(1, [b"QUORUMOK", b"REPRO", b"D"])).is_ok());
        assert!(
            check_blob(TYPE_ALLOWLIST, &e9(2, [b"QUORUMOK", b"", b"D"])).is_ok(),
            "a remove has no repro"
        );
        assert!(
            check_blob(TYPE_ALLOWLIST, &e9(3, [b"QUORUMOK", b"", b"D"])).is_err(),
            "unknown op"
        );
        assert!(
            check_blob(TYPE_ALLOWLIST, &e9(1, [b"QUORUM", b"R", b"D"])).is_err(),
            "bundle under 8"
        );
        let mut t = e9(1, [b"QUORUMOK", b"R", b"D"]);
        t.push(0);
        assert!(check_blob(TYPE_ALLOWLIST, &t).is_err(), "trailing byte");
        let t = e9(1, [b"QUORUMOK", b"R", b"D"]);
        assert!(
            check_blob(TYPE_ALLOWLIST, &t[..ALLOW_FIXED + 2]).is_err(),
            "cut length prefix"
        );
        assert!(check_blob(4, &t).is_err(), "not a set-change type");
        assert!(
            check_blob(TYPE_ALLOWLIST, &vec![1; MAX_BLOB + 1]).is_err(),
            "too long"
        );
    }

    #[test]
    fn the_entry_is_type_len_and_blob_hash() {
        let b = e8(3, b"QUORUMOK");
        let e = entry(TYPE_MEMBERSHIP_EPOCH, &b);
        assert_eq!(e.len(), 37);
        assert_eq!(&e[..5], &[12, 0, 0, 0, 32]);
        assert_eq!(&e[5..], Sha256::digest(&b).as_slice());
    }

    #[test]
    fn e9s_lead_and_one_e8_closes_the_batch() {
        let now = Instant::now();
        let mut bk = Book::default();
        let a = e8(3, b"QUORUMOK-a");
        let b = e8(3, b"QUORUMOK-b");
        let x = e9(1, [b"QUORUMOK", b"R", b"D"]);
        assert_eq!(bk.add(TYPE_MEMBERSHIP_EPOCH, a.clone(), now), Added::New);
        assert_eq!(bk.add(TYPE_MEMBERSHIP_EPOCH, b.clone(), now), Added::New);
        assert_eq!(bk.add(TYPE_ALLOWLIST, x.clone(), now), Added::New);
        assert_eq!(
            bk.add(TYPE_ALLOWLIST, x.clone(), now),
            Added::Known,
            "a gossip echo"
        );
        let (lead, has_e8) = bk.for_batch(now);
        assert!(has_e8);
        assert_eq!(lead.len(), 2, "the E9 and ONE E8");
        assert_eq!(lead[0].1, x, "the E9 first");
        assert_eq!(lead[1].1, a, "the oldest E8, last");
        bk.settle(&a);
        bk.settle(&x);
        let (lead, has_e8) = bk.for_batch(now);
        assert!(
            has_e8 && lead.len() == 1 && lead[0].1 == b,
            "the next E8 waits for the next batch"
        );
        bk.settle(&b);
        let (lead, has_e8) = bk.for_batch(now);
        assert!(!has_e8 && lead.is_empty());
    }

    #[test]
    fn a_full_book_refuses_and_old_proposals_expire() {
        let now = Instant::now();
        let mut bk = Book::default();
        for i in 0..MAX_HELD {
            let p = e9(1, [b"QUORUMOK", &[i as u8], b"D"]);
            assert_eq!(bk.add(TYPE_ALLOWLIST, p, now), Added::New);
        }
        assert_eq!(
            bk.add(TYPE_ALLOWLIST, e9(1, [b"QUORUMOK", b"late", b"D"]), now),
            Added::Full
        );
        let later = now + TTL;
        assert_eq!(
            bk.add(TYPE_ALLOWLIST, e9(1, [b"QUORUMOK", b"late", b"D"]), later),
            Added::New
        );
        assert_eq!(bk.len(), 1, "the expired ones are gone");
    }
}

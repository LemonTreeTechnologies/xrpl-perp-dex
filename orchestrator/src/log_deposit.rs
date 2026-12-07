//! #225 D16 E4: SPV-proven deposits on their way into the replicated log.
//!
//! In log mode the enclave refuses the direct deposit ecall (`REFUSE_IF_LOG_MODE`): a balance changes
//! only by a log entry. The deposit scanner (`deposit_spv`) keeps finding escrow payments and building
//! the same XDEP proof it always built, and hands it to this pool instead of the ecall. Every member
//! scans and pools on its own (validations are only available live, so a member that becomes the
//! leader later needs its pool already warm); the producing leader carries the pooled proofs into its
//! next batch as DEPOSIT entries, the proof as the side blob. The proof is self-verifying: every
//! member's enclave re-derives the credit from it against the log's trust section, so the host only
//! sequences bytes.
//!
//! Dedupe. A proof is keyed by the tx id the host derived from it. Once the enclave has answered it at
//! `add` (credited, already credited, or a permanent refusal) the tx id is remembered as settled and is
//! never proposed again by this node, even when the scanner re-scans its ledger. A member that becomes
//! the leader may still hold a proof another leader already committed; its enclave refuses that at
//! `add` with "already credited" (-1002, the dedup ring), so it never reaches a batch, and it is then
//! settled here too.
//!
//! Order. Proofs go out in ledger order: the log accepts a deposit only down to the credited watermark
//! minus `PERP_DEPOSIT_LOG_LAG_LEDGERS`, so an older ledger proposed after a much newer one may be
//! refused as stale (-1086).

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// E4 refusals are banded `PERP_LOG_DEP_RC(rc)` = -1000 + rc (perp_log.h).
pub mod rc {
    /// -2 banded: the dedup ring holds this tx: credited earlier (by this or another leader).
    pub const ALREADY_CREDITED: i64 = -1002;
    /// -85 banded: the SPV-deposit boundary is not armed in the replicated state.
    pub const NOT_ARMED: i64 = -1085;
    /// -80 banded: the ring slot the credit would overwrite is still creditable (F-E4-1).
    pub const RING_HOLDS_CREDITABLE: i64 = -1080;
    /// -81 banded: the ledger is above the pin window (an E2 re-anchor moves the window up).
    pub const ABOVE_WINDOW: i64 = -1081;
    /// -15 banded: the value latch is set.
    pub const LATCH_SET: i64 = -1015;
    /// PERP_LOG_TRUST_UNSET: no genesis yet.
    pub const TRUST_UNSET: i64 = -74;
}

/// At most this many proofs are pooled; a full pool refuses a new one (the scanner logs it).
pub const MAX_POOLED: usize = 64;
/// A proof no leader could carry within this time is dropped (by then the watermark has long passed
/// its ledger: the enclave would refuse it as stale anyway, and it needs reconciliation).
pub const TTL: Duration = Duration::from_secs(1800);
/// How long a proof the enclave refused for a reason that may pass waits before it is tried again.
pub const RETRY_AFTER: Duration = Duration::from_secs(60);
/// How many settled tx ids are remembered (oldest forgotten first).
pub const SETTLED_MEMORY: usize = 4096;

/// What the enclave's answer at `add` means for a pooled proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// In the batch: credited when the batch applies.
    Carried,
    /// Already credited: not a new fact; settled.
    AlreadyCredited,
    /// Refused for a reason that may pass (not armed, ring, pin window, latch, no genesis): kept,
    /// tried again after [`RETRY_AFTER`].
    Retry,
    /// Refused for good (stale, not ours, not in the tree, quorum, malformed, ...): dropped; the
    /// deposit needs reconciliation if it was expected to credit.
    Dropped,
}

pub fn verdict(answer: Result<(), i64>) -> Verdict {
    match answer {
        Ok(()) => Verdict::Carried,
        Err(rc::ALREADY_CREDITED) => Verdict::AlreadyCredited,
        Err(
            rc::NOT_ARMED
            | rc::RING_HOLDS_CREDITABLE
            | rc::ABOVE_WINDOW
            | rc::LATCH_SET
            | rc::TRUST_UNSET,
        ) => Verdict::Retry,
        Err(_) => Verdict::Dropped,
    }
}

/// What `offer` did with a proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offered {
    New,
    /// already pooled (a re-scan of the same ledger)
    Known,
    /// already answered by the enclave on this node: never proposed again
    Settled,
    Full,
}

#[derive(Debug, Clone)]
struct Item {
    blob: Vec<u8>,
    at: Instant,
    retry_at: Option<Instant>,
}

#[derive(Debug, Default)]
pub struct DepositPool {
    /// (ledger, tx id) → proof: iteration is in ledger order.
    items: BTreeMap<(u32, [u8; 32]), Item>,
    settled: HashSet<[u8; 32]>,
    settled_order: VecDeque<[u8; 32]>,
}

/// One proof for the next batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lead {
    pub tx_id: [u8; 32],
    pub entry: Vec<u8>,
    pub blob: Vec<u8>,
}

impl DepositPool {
    pub fn offer(&mut self, tx_id: [u8; 32], ledger: u32, blob: Vec<u8>, now: Instant) -> Offered {
        self.expire(now);
        if self.settled.contains(&tx_id) {
            return Offered::Settled;
        }
        if self.items.keys().any(|(_, t)| *t == tx_id) {
            return Offered::Known;
        }
        if self.items.len() >= MAX_POOLED {
            return Offered::Full;
        }
        self.items.insert(
            (ledger, tx_id),
            Item {
                blob,
                at: now,
                retry_at: None,
            },
        );
        Offered::New
    }

    fn expire(&mut self, now: Instant) {
        self.items
            .retain(|_, i| now.saturating_duration_since(i.at) < TTL);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether a proof is ready to be carried now (the producer cuts a batch for it).
    pub fn has_ready(&self, now: Instant) -> bool {
        self.items
            .values()
            .any(|i| i.retry_at.is_none_or(|t| now >= t) && now.saturating_duration_since(i.at) < TTL)
    }

    /// At most `max` proofs for the next batch, oldest ledger first, skipping those waiting to retry.
    pub fn for_batch(&mut self, now: Instant, max: usize) -> Vec<Lead> {
        self.expire(now);
        self.items
            .iter()
            .filter(|(_, i)| i.retry_at.is_none_or(|t| now >= t))
            .take(max)
            .map(|((_, tx), i)| Lead {
                tx_id: *tx,
                entry: crate::log_entry::encode_deposit(&i.blob),
                blob: i.blob.clone(),
            })
            .collect()
    }

    /// The enclave answered the proof for `tx_id` at `add`.
    pub fn answer(&mut self, tx_id: &[u8; 32], answer: Result<(), i64>, now: Instant) -> Verdict {
        let v = verdict(answer);
        let key = self.items.keys().find(|(_, t)| t == tx_id).copied();
        match v {
            Verdict::Retry => {
                if let Some(k) = key {
                    if let Some(i) = self.items.get_mut(&k) {
                        i.retry_at = Some(now + RETRY_AFTER);
                    }
                }
            }
            Verdict::Carried | Verdict::AlreadyCredited | Verdict::Dropped => {
                if let Some(k) = key {
                    self.items.remove(&k);
                }
                self.settle(*tx_id);
            }
        }
        v
    }

    fn settle(&mut self, tx_id: [u8; 32]) {
        if self.settled.insert(tx_id) {
            self.settled_order.push_back(tx_id);
            while self.settled_order.len() > SETTLED_MEMORY {
                if let Some(old) = self.settled_order.pop_front() {
                    self.settled.remove(&old);
                }
            }
        }
    }
}

pub type SharedPool = std::sync::Arc<std::sync::Mutex<DepositPool>>;

#[cfg(test)]
mod tests {
    use super::*;

    fn tx(n: u8) -> [u8; 32] {
        [n; 32]
    }

    #[test]
    fn proofs_go_out_in_ledger_order_and_each_once() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        assert_eq!(p.offer(tx(1), 30, vec![1], now), Offered::New);
        assert_eq!(p.offer(tx(2), 10, vec![2], now), Offered::New);
        assert_eq!(p.offer(tx(3), 20, vec![3], now), Offered::New);
        assert_eq!(p.offer(tx(2), 10, vec![2], now), Offered::Known, "a re-scan");
        let b = p.for_batch(now, 16);
        assert_eq!(
            b.iter().map(|l| l.tx_id).collect::<Vec<_>>(),
            vec![tx(2), tx(3), tx(1)]
        );
        assert_eq!(b[0].entry, crate::log_entry::encode_deposit(&[2]));
        assert_eq!(b[0].blob, vec![2]);
        assert_eq!(p.for_batch(now, 2).len(), 2, "the cap");
    }

    #[test]
    fn a_settled_tx_is_never_proposed_again() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        p.offer(tx(1), 10, vec![1], now);
        p.offer(tx(2), 11, vec![2], now);
        assert_eq!(p.answer(&tx(1), Ok(()), now), Verdict::Carried);
        assert_eq!(
            p.answer(&tx(2), Err(rc::ALREADY_CREDITED), now),
            Verdict::AlreadyCredited
        );
        assert!(p.for_batch(now, 16).is_empty());
        // the scanner re-scans the ledger (a retry after a partial failure): not pooled again
        assert_eq!(p.offer(tx(1), 10, vec![1], now), Offered::Settled);
        assert_eq!(p.offer(tx(2), 11, vec![9], now), Offered::Settled);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn a_passing_refusal_waits_and_is_tried_again() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        p.offer(tx(1), 10, vec![1], now);
        for c in [
            rc::NOT_ARMED,
            rc::RING_HOLDS_CREDITABLE,
            rc::ABOVE_WINDOW,
            rc::LATCH_SET,
            rc::TRUST_UNSET,
        ] {
            assert_eq!(verdict(Err(c)), Verdict::Retry, "code {c}");
        }
        assert_eq!(p.answer(&tx(1), Err(rc::NOT_ARMED), now), Verdict::Retry);
        assert!(p.for_batch(now, 16).is_empty(), "waits");
        assert!(!p.has_ready(now));
        let later = now + RETRY_AFTER;
        assert!(p.has_ready(later));
        assert_eq!(p.for_batch(later, 16).len(), 1, "tried again");
    }

    #[test]
    fn a_permanent_refusal_is_dropped_and_settled() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        p.offer(tx(1), 10, vec![1], now);
        // -1086 stale, -1087 not in the tree, -1077 below the pin, a banded SPV cause
        for c in [-1086, -1087, -1077, -1208, -73] {
            assert_eq!(verdict(Err(c)), Verdict::Dropped, "code {c}");
        }
        assert_eq!(p.answer(&tx(1), Err(-1086), now), Verdict::Dropped);
        assert_eq!(p.len(), 0);
        assert_eq!(p.offer(tx(1), 10, vec![1], now), Offered::Settled);
    }

    #[test]
    fn the_pool_is_bounded_in_size_and_time() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        for i in 0..MAX_POOLED {
            assert_eq!(
                p.offer([i as u8; 32], i as u32, vec![1], now),
                Offered::New
            );
        }
        assert_eq!(p.offer([0xFF; 32], 1, vec![1], now), Offered::Full);
        assert!(p.for_batch(now + TTL, 16).is_empty(), "expired");
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn settled_memory_is_bounded() {
        let now = Instant::now();
        let mut p = DepositPool::default();
        for i in 0..=SETTLED_MEMORY as u32 {
            let mut t = [0u8; 32];
            t[..4].copy_from_slice(&i.to_be_bytes());
            p.answer(&t, Ok(()), now);
        }
        assert_eq!(p.settled.len(), SETTLED_MEMORY);
        assert!(!p.settled.contains(&[0u8; 32]), "the oldest is forgotten");
    }
}

//! #131 reserves snapshot, version 3: the cross-asset reserves check, versioned snapshot.
//!
//! The enclave publishes `publishReserves(epoch, root, snapshotHash)`. `snapshotHash` is a
//! keccak-256 over a fixed, versioned preimage of every figure the publish check depends on, so
//! anyone holding the published figures can (1) recompute the hash and compare it with the
//! on-chain value, and (2) recompute the check itself — without trusting this process.
//!
//! This module is an INDEPENDENT implementation of the enclave's encoding
//! (`perp_reserves_publish.cpp`) and check (`perp_reserves_cross_asset_gate`), pinned to it by a
//! shared golden vector (`GOLDEN_V3`, asserted by both test suites).
//!
//! The check, all FP8 (1e8 = 1 unit):
//! * XRP side, independent: `custody_xrp >= xrp_liabilities`.
//! * USD side may draw on the XRP surplus only:
//!   `custody_rlusd + surplus_value >= rlusd_liabilities`, where
//!   `xrp_surplus = custody_xrp - xrp_liabilities` and
//!   `surplus_value = floor(floor(xrp_surplus * price / 1e8) * haircut / 1e8)`.
//!   `price` is the replicated log price of the batch at `price_seq`, taken at `price_time`
//!   (that batch header's attested-clock time); `price == 0` means no price was available, the
//!   surplus counts as 0, and `price_seq` and `price_time` are 0 too.
//!
//! Versioning: the version is the domain prefix of the preimage (`PERP-RESERVES-SNAP-v3`).
//! A v2 preimage has a different domain and length, so a v2 hash never matches a v3
//! recomputation, and a bundle without the v3 fields does not parse.

use anyhow::{anyhow, bail, Result};
use serde_json::Value;
use sha3::{Digest, Keccak256};

pub const SNAP_DOMAIN_V3: &[u8] = b"PERP-RESERVES-SNAP-v3";
pub const SNAP_VERSION: u64 = 3;
pub const SNAP_V3_LEN: usize = 21 + 8 * 5 + 4 + 32 + 8 * 6; // 145
const EXCLUDED_DOMAIN: &[u8] = b"PERP-RESERVES-EXCLUDED-v1";
const EXCLUDED_MAX: usize = 64;
const FP_ONE: i128 = 100_000_000;

/// Every field the v3 snapshot hash binds, in preimage order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotV3 {
    pub epoch: u64,
    pub rlusd_liabilities: i64,
    pub xrp_liabilities: i64,
    pub custody_rlusd: i64,
    pub custody_xrp: i64,
    pub leaf_count: u32,
    pub excluded_senders_hash: [u8; 32],
    pub xrp_surplus: i64,
    pub price: i64,
    pub price_seq: u64,
    /// The attested-clock time (unix seconds) in the header of log batch `price_seq`, i.e. when
    /// the price was taken. 0 exactly when `price` is 0.
    pub price_time: u64,
    pub haircut: i64,
    pub surplus_value: i64,
}

impl SnapshotV3 {
    /// The exact 145-byte preimage (SNAP_V3_LEN) (big-endian fields after the domain).
    pub fn preimage(&self) -> [u8; SNAP_V3_LEN] {
        let mut b = [0u8; SNAP_V3_LEN];
        let mut o = 0usize;
        let mut put = |bytes: &[u8]| {
            b[o..o + bytes.len()].copy_from_slice(bytes);
            o += bytes.len();
        };
        put(SNAP_DOMAIN_V3);
        put(&self.epoch.to_be_bytes());
        put(&self.rlusd_liabilities.to_be_bytes());
        put(&self.xrp_liabilities.to_be_bytes());
        put(&self.custody_rlusd.to_be_bytes());
        put(&self.custody_xrp.to_be_bytes());
        put(&self.leaf_count.to_be_bytes());
        put(&self.excluded_senders_hash);
        put(&self.xrp_surplus.to_be_bytes());
        put(&self.price.to_be_bytes());
        put(&self.price_seq.to_be_bytes());
        put(&self.price_time.to_be_bytes());
        put(&self.haircut.to_be_bytes());
        put(&self.surplus_value.to_be_bytes());
        b
    }

    pub fn hash(&self) -> [u8; 32] {
        Keccak256::digest(self.preimage()).into()
    }

    /// Recompute the publish check from these fields alone. True iff the haircut is in
    /// (0, 1.0], the price is >= 0 and names a batch exactly when it is non-zero, the derived
    /// fields (`xrp_surplus`, `surplus_value`) equal their recomputation, and both sides pass.
    pub fn check_passes(&self) -> bool {
        if self.haircut <= 0 || i128::from(self.haircut) > FP_ONE {
            return false;
        }
        // A price names its batch and that batch's time; no price carries neither.
        if self.price < 0
            || ((self.price == 0) != (self.price_seq == 0))
            || ((self.price == 0) != (self.price_time == 0))
        {
            return false;
        }
        if self.custody_rlusd < 0
            || self.custody_xrp < 0
            || self.rlusd_liabilities < 0
            || self.xrp_liabilities < 0
        {
            return false;
        }
        // XRP side, compared before anything is subtracted.
        if self.custody_xrp < self.xrp_liabilities {
            return false;
        }
        // Both operands are >= 0 and custody >= liabilities: this cannot fail, checked anyway.
        let Some(surplus) = self.custody_xrp.checked_sub(self.xrp_liabilities) else {
            return false;
        };
        if self.xrp_surplus != surplus {
            return false;
        }
        // i128 bounds: surplus, price < 2^63 → product < 2^126; / 1e8 → < 2^100;
        // × haircut (<= 1e8 < 2^27) → < 2^127. Operands are >= 0, so `/` is floor.
        let value: i128 = if self.price > 0 && surplus > 0 {
            let v = i128::from(surplus) * i128::from(self.price) / FP_ONE;
            v * i128::from(self.haircut) / FP_ONE
        } else {
            0
        };
        if value > i128::from(i64::MAX) || value != i128::from(self.surplus_value) {
            return false;
        }
        i128::from(self.custody_rlusd) + i128::from(self.surplus_value)
            >= i128::from(self.rlusd_liabilities)
    }

    /// Build from the enclave's reserves-commit response. Refuses any response that is not
    /// explicitly v3 or lacks a v3 field — an older format is never read as this one.
    pub fn from_enclave_response(
        resp: &Value,
        epoch: u64,
        excluded_senders_hash: [u8; 32],
    ) -> Result<Self> {
        let ver = resp
            .get("snapshot_version")
            .and_then(Value::as_u64)
            .ok_or_else(|| anyhow!("reserves-commit response has no snapshot_version"))?;
        if ver != SNAP_VERSION {
            bail!("reserves snapshot version {ver}, expected {SNAP_VERSION}");
        }
        let i = |k: &str| -> Result<i64> {
            resp.get(k)
                .and_then(Value::as_i64)
                .ok_or_else(|| anyhow!("reserves-commit response: `{k}` missing or not i64"))
        };
        let u = |k: &str| -> Result<u64> {
            resp.get(k)
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("reserves-commit response: `{k}` missing or not u64"))
        };
        let leaf_count = u32::try_from(u("leaf_count")?)
            .map_err(|_| anyhow!("reserves-commit response: `leaf_count` exceeds u32"))?;
        Ok(Self {
            epoch,
            rlusd_liabilities: i("rlusd_liabilities")?,
            xrp_liabilities: i("xrp_liabilities")?,
            custody_rlusd: i("custody_rlusd")?,
            custody_xrp: i("custody_xrp")?,
            leaf_count,
            excluded_senders_hash,
            xrp_surplus: i("xrp_surplus")?,
            price: i("price")?,
            price_seq: u("price_seq")?,
            price_time: u("price_time")?,
            haircut: i("haircut")?,
            surplus_value: i("surplus_value")?,
        })
    }

    /// Where P comes from, in words, for the published report.
    pub fn price_source(&self) -> String {
        if self.price > 0 {
            format!("replicated pin of log batch {}", self.price_seq)
        } else {
            "none (no valid pin; XRP surplus counted 0)".to_string()
        }
    }

    /// The published form: every field, the hash, and the recomputed check.
    pub fn to_json(self) -> Value {
        serde_json::json!({
            "version": SNAP_VERSION,
            "domain": String::from_utf8_lossy(SNAP_DOMAIN_V3),
            "epoch": self.epoch,
            "rlusd_liabilities_fp8": self.rlusd_liabilities,
            "xrp_liabilities_fp8": self.xrp_liabilities,
            "custody_rlusd_fp8": self.custody_rlusd,
            "custody_xrp_fp8": self.custody_xrp,
            "leaf_count": self.leaf_count,
            "excluded_senders_hash": format!("0x{}", hex::encode(self.excluded_senders_hash)),
            "xrp_surplus_fp8": self.xrp_surplus,
            "price_fp8": self.price,
            "price_seq": self.price_seq,
            "price_time": self.price_time,
            "price_source": self.price_source(),
            "haircut_fp8": self.haircut,
            "surplus_value_fp8": self.surplus_value,
            "snapshot_hash": format!("0x{}", hex::encode(self.hash())),
            "check_passes": self.check_passes(),
        })
    }
}

/// The enclave's canonical hash of the declared excluded-sender set: raw 20-byte AccountIDs,
/// sorted ascending, de-duplicated, `keccak(DOMAIN || count_be4 || ids)`. Refuses a set over
/// the enclave's cap (the enclave refuses it too) rather than truncating.
pub fn excluded_senders_hash(ids: &[[u8; 20]]) -> Result<[u8; 32]> {
    if ids.len() > EXCLUDED_MAX {
        bail!(
            "excluded-sender set of {} exceeds {EXCLUDED_MAX}",
            ids.len()
        );
    }
    let mut v: Vec<[u8; 20]> = ids.to_vec();
    v.sort_unstable();
    v.dedup();
    let mut h = Keccak256::new();
    h.update(EXCLUDED_DOMAIN);
    h.update((v.len() as u32).to_be_bytes());
    for id in &v {
        h.update(id);
    }
    Ok(h.finalize().into())
}

/// Same, from the hex AccountIDs the publisher sends to the enclave.
pub fn excluded_senders_hash_hex(ids_hex: &[String]) -> Result<[u8; 32]> {
    let ids = ids_hex
        .iter()
        .map(|s| {
            let b = hex::decode(s.trim_start_matches("0x"))
                .map_err(|e| anyhow!("excluded AccountID `{s}` is not hex: {e}"))?;
            <[u8; 20]>::try_from(b.as_slice())
                .map_err(|_| anyhow!("excluded AccountID `{s}` is not 20 bytes"))
        })
        .collect::<Result<Vec<_>>>()?;
    excluded_senders_hash(&ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: i64 = 100_000_000;
    const HAIRCUT: i64 = 90_000_000; // the enclave's XRP_HAIRCUT, as published

    /// keccak(v3 preimage of `fixture()`); the enclave's test_perp_reserves.cpp asserts the SAME
    /// hex (PERP_RES_V3_GOLDEN_HEX). Either side changing the layout turns one suite red.
    const GOLDEN_V3: &str = "1c52bcb074a988fbbcb0b7212626fa2065ca36849f67c395dacc5c51900b7b69";
    /// The enclave's empty-set and {AB.., 01.., AB..} excluded hashes.
    const EXCLUDED_EMPTY: &str = "4512cd38776aaf586ee5d071dfde04e257a1e72332c7abafe65fce9cd1aa7507";
    const EXCLUDED_AB_01_AB: &str =
        "02574049c7cff1a41290280e544d39b23d0d71f4c73361cf240c6127308596f4";

    fn fixture() -> SnapshotV3 {
        SnapshotV3 {
            epoch: 7,
            rlusd_liabilities: 372,
            xrp_liabilities: 110,
            custody_rlusd: 400,
            custody_xrp: 120,
            leaf_count: 9,
            excluded_senders_hash: excluded_senders_hash(&[]).unwrap(),
            xrp_surplus: 10,
            price: 2 * U,
            price_seq: 41,
            price_time: 1_765_112_400,
            haircut: HAIRCUT,
            surplus_value: 18,
        }
    }

    /// What the enclave would publish for these inputs, computed here the long way
    /// (u128 floor-division) so the check is not compared with itself.
    fn published(crl: i64, cx: i64, rl: i64, xl: i64, price: i64) -> SnapshotV3 {
        let surplus = if cx >= xl { cx - xl } else { 0 };
        let p = if price > 0 { price } else { 0 };
        let v1 = (surplus as u128) * (p as u128) / 100_000_000u128;
        let v = v1 * (HAIRCUT as u128) / 100_000_000u128;
        SnapshotV3 {
            epoch: 1,
            rlusd_liabilities: rl,
            xrp_liabilities: xl,
            custody_rlusd: crl,
            custody_xrp: cx,
            leaf_count: 0,
            excluded_senders_hash: [0; 32],
            xrp_surplus: surplus,
            price: p,
            price_seq: if p > 0 { 5 } else { 0 },
            price_time: if p > 0 { 1_765_112_400 } else { 0 },
            haircut: HAIRCUT,
            surplus_value: i64::try_from(v).unwrap(),
        }
    }

    #[test]
    fn golden_vector_matches_the_enclave() {
        assert_eq!(hex::encode(fixture().hash()), GOLDEN_V3);
        assert_eq!(fixture().preimage().len(), 145);
        // price_time sits right after price_seq: domain 21 + 5*8 + 4 + 32 + 3*8 = 121
        assert_eq!(
            &fixture().preimage()[121..129],
            &1_765_112_400u64.to_be_bytes()
        );
        assert_eq!(&fixture().preimage()[..21], SNAP_DOMAIN_V3);
    }

    #[test]
    fn excluded_hash_matches_the_enclave() {
        assert_eq!(
            hex::encode(excluded_senders_hash(&[]).unwrap()),
            EXCLUDED_EMPTY
        );
        let ids = [[0xABu8; 20], [0x01u8; 20], [0xABu8; 20]];
        assert_eq!(
            hex::encode(excluded_senders_hash(&ids).unwrap()),
            EXCLUDED_AB_01_AB
        );
        let hexes: Vec<String> = ids.iter().map(hex::encode).collect();
        assert_eq!(
            excluded_senders_hash_hex(&hexes).unwrap(),
            excluded_senders_hash(&ids).unwrap()
        );
        assert!(excluded_senders_hash(&vec![[0u8; 20]; 65]).is_err());
        assert!(excluded_senders_hash_hex(&["00".into()]).is_err());
    }

    #[test]
    fn every_field_is_bound() {
        let base = fixture().hash();
        type Mutation = (&'static str, fn(&mut SnapshotV3));
        let muts: Vec<Mutation> = vec![
            ("epoch", |s| s.epoch += 1),
            ("rlusd_liabilities", |s| s.rlusd_liabilities += 1),
            ("xrp_liabilities", |s| s.xrp_liabilities += 1),
            ("custody_rlusd", |s| s.custody_rlusd += 1),
            ("custody_xrp", |s| s.custody_xrp += 1),
            ("leaf_count", |s| s.leaf_count += 1),
            ("excluded", |s| s.excluded_senders_hash[31] ^= 1),
            ("xrp_surplus", |s| s.xrp_surplus += 1),
            ("price", |s| s.price += 1),
            ("price_seq", |s| s.price_seq += 1),
            ("price_time", |s| s.price_time += 1),
            ("haircut", |s| s.haircut -= 1),
            ("surplus_value", |s| s.surplus_value += 1),
        ];
        for (name, m) in muts {
            let mut s = fixture();
            m(&mut s);
            assert_ne!(s.hash(), base, "{name} is not bound");
        }
    }

    #[test]
    fn a_v2_hash_never_verifies_as_v3() {
        // The v2 preimage as the enclave built it before v3.
        let s = fixture();
        let mut b = Vec::new();
        b.extend_from_slice(b"PERP-RESERVES-SNAP-v2");
        b.extend_from_slice(&s.epoch.to_be_bytes());
        b.extend_from_slice(&s.rlusd_liabilities.to_be_bytes());
        b.extend_from_slice(&s.xrp_liabilities.to_be_bytes());
        b.extend_from_slice(&s.custody_rlusd.to_be_bytes());
        b.extend_from_slice(&s.custody_xrp.to_be_bytes());
        b.extend_from_slice(&s.leaf_count.to_be_bytes());
        b.extend_from_slice(&s.excluded_senders_hash);
        let v2: [u8; 32] = Keccak256::digest(&b).into();
        assert_ne!(v2, s.hash());
    }

    #[test]
    fn an_old_or_unversioned_response_is_refused() {
        let mut resp = serde_json::json!({
            "rlusd_liabilities": 372, "xrp_liabilities": 110, "custody_rlusd": 400,
            "custody_xrp": 120, "leaf_count": 9,
        });
        let eh = excluded_senders_hash(&[]).unwrap();
        assert!(
            SnapshotV3::from_enclave_response(&resp, 7, eh).is_err(),
            "no version"
        );
        resp["snapshot_version"] = 2.into();
        assert!(
            SnapshotV3::from_enclave_response(&resp, 7, eh).is_err(),
            "v2"
        );
        resp["snapshot_version"] = 3.into();
        assert!(
            SnapshotV3::from_enclave_response(&resp, 7, eh).is_err(),
            "v3 label without v3 fields"
        );
        for (k, v) in [
            ("xrp_surplus", 10),
            ("price", 2 * U),
            ("price_seq", 41),
            ("price_time", 1_765_112_400),
            ("haircut", HAIRCUT),
            ("surplus_value", 18),
        ] {
            resp[k] = v.into();
        }
        let s = SnapshotV3::from_enclave_response(&resp, 7, eh).unwrap();
        assert_eq!(s, fixture());
        assert_eq!(hex::encode(s.hash()), GOLDEN_V3);
        // every v3 field present, but labelled with another version: still refused
        for other in [0u64, 2, 4] {
            resp["snapshot_version"] = other.into();
            assert!(
                SnapshotV3::from_enclave_response(&resp, 7, eh).is_err(),
                "complete fields under version {other}"
            );
        }
    }

    // ── the recompute equals the enclave's verdict on the enclave suite's cases ──

    #[test]
    fn xrp_only_book_with_usd_winners() {
        // surplus 100 XRP @ 2.00 × 0.90 = 180 USD
        let s = published(0, 1100 * U, 180 * U, 1000 * U, 2 * U);
        assert_eq!(s.surplus_value, 180 * U);
        assert!(s.check_passes());
        assert!(!published(0, 1100 * U, 181 * U, 1000 * U, 2 * U).check_passes());
        // the haircut matters: 181..=200 would pass unhaircut
        assert!(!published(0, 1100 * U, 200 * U, 1000 * U, 2 * U).check_passes());
    }

    #[test]
    fn exactly_at_the_boundary_both_directions() {
        assert!(published(20 * U, 1100 * U, 200 * U, 1000 * U, 2 * U).check_passes());
        assert!(!published(20 * U, 1100 * U, 200 * U + 1, 1000 * U, 2 * U).check_passes());
        assert!(published(50 * U, 1000 * U, 50 * U, 1000 * U, 2 * U).check_passes());
    }

    #[test]
    fn xrp_side_short_is_refused_even_when_usd_is_covered() {
        let mut s = published(1_000_000 * U, 999 * U, 0, 1000 * U, 2 * U);
        assert!(!s.check_passes());
        // and a self-consistent claim of a negative surplus does not help
        s.xrp_surplus = -U;
        s.surplus_value = 0;
        assert!(!s.check_passes());
    }

    #[test]
    fn no_price_counts_the_surplus_as_zero() {
        let s = published(0, 1100 * U, U, 1000 * U, 0);
        assert_eq!(s.surplus_value, 0);
        assert!(!s.check_passes());
        assert!(published(10 * U, 1100 * U, 10 * U, 1000 * U, 0).check_passes());
        // a value claimed without a price
        let mut c = s;
        c.surplus_value = 180 * U;
        assert!(!c.check_passes());
        // a price that names no batch, and a negative price
        let mut d = published(0, 1100 * U, 180 * U, 1000 * U, 2 * U);
        assert!(d.check_passes());
        d.price_seq = 0;
        assert!(!d.check_passes());
        // a price without its attested time, and a time without a price
        let mut e = published(0, 1100 * U, 180 * U, 1000 * U, 2 * U);
        e.price_time = 0;
        assert!(!e.check_passes());
        let mut z = published(U, 1100 * U, U, 1000 * U, 0);
        assert!(z.check_passes());
        z.price_time = 1_765_112_400;
        assert!(!z.check_passes());
        // the report names P's source
        assert_eq!(
            published(0, 1100 * U, 180 * U, 1000 * U, 2 * U).price_source(),
            "replicated pin of log batch 5"
        );
        assert!(published(U, 1100 * U, U, 1000 * U, 0)
            .price_source()
            .starts_with("none"));
        let mut n = published(U, 1100 * U, U, 1000 * U, 0);
        n.price = -1;
        n.price_seq = 3;
        n.price_time = 1_765_112_400;
        assert!(!n.check_passes());
    }

    #[test]
    fn rounding_is_down() {
        // 3 units @ 1.0 × 0.9 = 2.7 → 2
        let s = published(0, 3, 2, 0, U);
        assert_eq!(s.surplus_value, 2);
        assert!(s.check_passes());
        assert!(!published(0, 3, 3, 0, U).check_passes());
        // a rounded-up claim is refused
        let mut up = published(0, 3, 3, 0, U);
        up.surplus_value = 3;
        assert!(!up.check_passes());
        // two floors: 7 @ 1.3 = 9.1 → 9; × 0.9 = 8.1 → 8
        assert_eq!(published(0, 7, 0, 0, 130_000_000).surplus_value, 8);
    }

    #[test]
    fn overflow_bounds() {
        // the largest surplus at 1.0 fits and verifies
        let s = published(0, i64::MAX, 0, 0, U);
        assert!(s.check_passes());
        // a bundle whose value would not fit i64 is refused, never wrapped
        let big = SnapshotV3 {
            custody_xrp: i64::MAX,
            xrp_surplus: i64::MAX,
            price: i64::MAX,
            price_seq: 1,
            price_time: 1,
            surplus_value: i64::MAX,
            ..published(0, 0, 0, 0, 0)
        };
        assert!(!big.check_passes());
        // the USD comparison cannot wrap
        let wide = published(i64::MAX, i64::MAX, i64::MAX, 0, U);
        assert!(wide.check_passes());
        // a haircut above 1.0 is refused even when the value is consistent with it
        let mut h = fixture();
        h.haircut = 2 * U;
        h.surplus_value = 40;
        assert!(!h.check_passes());
        assert!(fixture().check_passes());
    }
}

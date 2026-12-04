//! #225 10d-1: the canonical encoding of the trading entries the leader adds to the replicated log.
//!
//! Byte-for-byte the enclave's `perp_log_encode_entry` (perp_log.cpp): a 5-byte header
//! (type u8, body length u32), then the body, every integer big-endian. Since #227 a PLACE and a
//! CANCEL carry the owner's authority INLINE: pubkey 33 | sig_len u8 | sig, zero-padded to 72 |
//! nonce u64 (| expiry u64 on a PLACE). An EVICT (#239) carries no signature. The enclave rebuilds the signed message from these fields and
//! verifies it; this module only frames what the client signed, it never signs. The vectors in the
//! tests were produced by the enclave's own encoder, not derived from this file.

// Wired by the 10d-1 producer loop, which waits for the auditor's 10d-1 ruling; until then only the
// tests use it.
#![allow(dead_code)]

use anyhow::{ensure, Result};

pub const ENTRY_HDR_LEN: usize = 5;
pub const USER_ID_SIZE: usize = 36;
pub const AUTH_SIG_LEN: usize = 72;
pub const AUTH_LEN: usize = 33 + 1 + AUTH_SIG_LEN + 8;
pub const PLACE_LEN: usize = 76 + AUTH_LEN + 8;
pub const CANCEL_LEN: usize = 44 + AUTH_LEN;
pub const FILL_LEN: usize = 32;
pub const EVICT_LEN: usize = 8;
/// E1: the entry names its side blob by SHA-256.
pub const MANIFESTS_LEN: usize = 32;
/// E1: at most this many manifests per blob (`XRPL_ANCHORED_MASTER_COUNT`).
pub const MAX_MANIFESTS: usize = 6;

pub const TYPE_PLACE: u8 = 1;
pub const TYPE_CANCEL: u8 = 2;
pub const TYPE_FILL: u8 = 3;
pub const TYPE_EVICT: u8 = 11;
pub const TYPE_MANIFESTS: u8 = 4;

/// The owner's authority over one order, as the client produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrderAuth {
    pub pubkey: [u8; 33],
    pub sig: Vec<u8>,
    pub nonce: u64,
}

/// A new order. `order_id` is leader-assigned; every other field is what the owner signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub order_id: u64,
    pub user_id: String,
    pub side: u8,
    pub kind: u8,
    pub tif: u8,
    pub reduce_only: u8,
    pub target_position_id: u32,
    pub limit: i64,
    pub size: i64,
    pub leverage: i64,
    pub auth: OrderAuth,
    pub expiry: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cancel {
    pub order_id: u64,
    pub user_id: String,
    /// `auth.nonce` names the TARGET order by the nonce its owner signed it with.
    pub auth: OrderAuth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fill {
    pub taker_order_id: u64,
    pub maker_order_id: u64,
    pub size: i64,
    pub price: i64,
}

/// The enclave's canonical user id: non-empty ASCII, NUL-padded to 36 with no byte after the NUL.
fn put_uid(out: &mut Vec<u8>, u: &str) -> Result<()> {
    let b = u.as_bytes();
    ensure!(
        !b.is_empty() && b.len() < USER_ID_SIZE,
        "user id must be 1..=35 bytes"
    );
    ensure!(!b.contains(&0), "user id must not contain NUL");
    out.extend_from_slice(b);
    out.resize(out.len() + (USER_ID_SIZE - b.len()), 0);
    Ok(())
}

/// The enclave's auth_canonical: sig_len 1..=72, exactly 64 under an ed25519 (0xED) key.
fn put_auth(out: &mut Vec<u8>, a: &OrderAuth, expiry: Option<u64>) -> Result<()> {
    let n = a.sig.len();
    ensure!(
        (1..=AUTH_SIG_LEN).contains(&n),
        "signature length {n} not in 1..=72"
    );
    ensure!(
        a.pubkey[0] != 0xED || n == 64,
        "an ed25519 signature is exactly 64 bytes"
    );
    out.extend_from_slice(&a.pubkey);
    out.push(n as u8); // n <= 72, checked above
    out.extend_from_slice(&a.sig);
    out.resize(out.len() + (AUTH_SIG_LEN - n), 0);
    out.extend_from_slice(&a.nonce.to_be_bytes());
    if let Some(x) = expiry {
        out.extend_from_slice(&x.to_be_bytes());
    }
    Ok(())
}

fn header(t: u8, len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(ENTRY_HDR_LEN + len);
    v.push(t);
    // every body length is a small constant above, so it always fits a u32
    v.extend_from_slice(&(len as u32).to_be_bytes());
    v
}

pub fn encode_place(p: &Place) -> Result<Vec<u8>> {
    let mut v = header(TYPE_PLACE, PLACE_LEN);
    v.extend_from_slice(&p.order_id.to_be_bytes());
    put_uid(&mut v, &p.user_id)?;
    v.extend_from_slice(&[p.side, p.kind, p.tif, p.reduce_only]);
    v.extend_from_slice(&p.target_position_id.to_be_bytes());
    v.extend_from_slice(&p.limit.to_be_bytes());
    v.extend_from_slice(&p.size.to_be_bytes());
    v.extend_from_slice(&p.leverage.to_be_bytes());
    put_auth(&mut v, &p.auth, Some(p.expiry))?;
    debug_assert_eq!(v.len(), ENTRY_HDR_LEN + PLACE_LEN);
    Ok(v)
}

pub fn encode_cancel(c: &Cancel) -> Result<Vec<u8>> {
    let mut v = header(TYPE_CANCEL, CANCEL_LEN);
    v.extend_from_slice(&c.order_id.to_be_bytes());
    put_uid(&mut v, &c.user_id)?;
    put_auth(&mut v, &c.auth, None)?;
    debug_assert_eq!(v.len(), ENTRY_HDR_LEN + CANCEL_LEN);
    Ok(v)
}

pub fn encode_fill(f: &Fill) -> Vec<u8> {
    let mut v = header(TYPE_FILL, FILL_LEN);
    v.extend_from_slice(&f.taker_order_id.to_be_bytes());
    v.extend_from_slice(&f.maker_order_id.to_be_bytes());
    v.extend_from_slice(&f.size.to_be_bytes());
    v.extend_from_slice(&f.price.to_be_bytes());
    v
}

/// #239: the leader removes the taker's first crossing maker when it cannot pay (-147). No signature:
/// the leader holds no user's key, and the enclave itself decides whether the eviction is required.
/// E1's side blob: `[u16 BE len | manifest]{1..MAX_MANIFESTS}`, nothing after.
pub fn manifests_blob(manifests: &[Vec<u8>]) -> Result<Vec<u8>> {
    ensure!(
        (1..=MAX_MANIFESTS).contains(&manifests.len()),
        "E1 carries 1..={MAX_MANIFESTS} manifests, not {}",
        manifests.len()
    );
    let mut v = Vec::new();
    for m in manifests {
        let n = u16::try_from(m.len()).ok().filter(|n| *n > 0);
        let Some(n) = n else {
            anyhow::bail!("a manifest is empty or longer than 65535 bytes");
        };
        v.extend_from_slice(&n.to_be_bytes());
        v.extend_from_slice(m);
    }
    Ok(v)
}

/// E1: the MANIFESTS entry for `blob` (it names the blob by its SHA-256).
pub fn encode_manifests(blob: &[u8]) -> Vec<u8> {
    use sha2::Digest;
    let mut v = header(TYPE_MANIFESTS, MANIFESTS_LEN);
    v.extend_from_slice(&sha2::Sha256::digest(blob));
    v
}

/// A record's side blobs: `[u32 BE len | bytes]*`, no empty blob (`perp_log_split_blobs`).
pub fn frame_side_blobs(blobs: &[Vec<u8>]) -> Result<Vec<u8>> {
    let mut v = Vec::new();
    for b in blobs {
        let n = u32::try_from(b.len()).ok().filter(|n| *n > 0);
        let Some(n) = n else {
            anyhow::bail!("a side blob is empty or too long");
        };
        v.extend_from_slice(&n.to_be_bytes());
        v.extend_from_slice(b);
    }
    Ok(v)
}

pub fn encode_evict(order_id: u64) -> Vec<u8> {
    let mut v = header(TYPE_EVICT, EVICT_LEN);
    v.extend_from_slice(&order_id.to_be_bytes());
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    // Produced by the enclave's perp_log_encode_entry at 161c787e (scratch generator, same fields).
    const PLACE_VEC: &str = "01000000C6010203040506070872505431536A7132594772424D5474745834475A486A4B75396479667A62704159650000010102010A0B0C0D00000000075BCD15FFFFFFFFFFFFFFFB000000000000000702030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F20212247A0A1A2A3A4A5A6A7A8A9AAABACADAEAFB0B1B2B3B4B5B6B7B8B9BABBBCBDBEBFC0C1C2C3C4C5C6C7C8C9CACBCCCDCECFD0D1D2D3D4D5D6D7D8D9DADBDCDDDEDFE0E1E2E3E4E5E6001122334455667788000000006924811E";
    const CANCEL_VEC: &str = "020000009E000000000000002A72505431536A7132594772424D5474745834475A486A4B75396479667A62704159650000ED0102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F2040101112131415161718191A1B1C1D1E1F202122232425262728292A2B2C2D2E2F303132333435363738393A3B3C3D3E3F404142434445464748494A4B4C4D4E4F00000000000000000000000000000009";
    const EVICT_VEC: &str = "0B000000088877665544332211";
    const FILL_VEC: &str =
        "03000000200000000000000005000000000000000300000000000003E8FFFFFFFFFFFFFFFF";
    const UID: &str = "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe";

    fn place() -> Place {
        let mut pk = [0u8; 33];
        for (i, b) in pk.iter_mut().enumerate() {
            *b = 0x02 + i as u8;
        }
        Place {
            order_id: 0x0102030405060708,
            user_id: UID.into(),
            side: 1,
            kind: 1,
            tif: 2,
            reduce_only: 1,
            target_position_id: 0x0A0B0C0D,
            limit: 123456789,
            size: -5,
            leverage: 7,
            auth: OrderAuth {
                pubkey: pk,
                sig: (0..71u8).map(|i| 0xA0u8.wrapping_add(i)).collect(),
                nonce: 0x1122334455667788,
            },
            expiry: 1764000030,
        }
    }

    fn cancel() -> Cancel {
        let mut pk = [0u8; 33];
        pk[0] = 0xED;
        for (i, b) in pk.iter_mut().enumerate().skip(1) {
            *b = i as u8;
        }
        Cancel {
            order_id: 42,
            user_id: UID.into(),
            auth: OrderAuth {
                pubkey: pk,
                sig: (0..64u8).map(|i| 0x10 + i).collect(),
                nonce: 9,
            },
        }
    }

    #[test]
    fn place_matches_the_enclave_encoder() {
        assert_eq!(
            hex::encode_upper(encode_place(&place()).unwrap()),
            PLACE_VEC
        );
        assert_eq!(PLACE_VEC.len() / 2, ENTRY_HDR_LEN + 198);
    }

    #[test]
    fn cancel_matches_the_enclave_encoder() {
        assert_eq!(
            hex::encode_upper(encode_cancel(&cancel()).unwrap()),
            CANCEL_VEC
        );
        assert_eq!(CANCEL_VEC.len() / 2, ENTRY_HDR_LEN + 158);
    }

    #[test]
    fn fill_matches_the_enclave_encoder() {
        let f = Fill {
            taker_order_id: 5,
            maker_order_id: 3,
            size: 1000,
            price: -1,
        };
        assert_eq!(hex::encode_upper(encode_fill(&f)), FILL_VEC);
    }

    #[test]
    fn evict_matches_the_enclave_encoder() {
        assert_eq!(
            hex::encode_upper(encode_evict(0x8877665544332211)),
            EVICT_VEC
        );
    }

    #[test]
    fn non_canonical_authority_is_not_framed() {
        let mut p = place();
        p.auth.sig.clear();
        assert!(encode_place(&p).is_err(), "empty signature");
        p.auth.sig = vec![1; 73];
        assert!(encode_place(&p).is_err(), "signature longer than 72");
        let mut c = cancel();
        c.auth.sig = vec![1; 63];
        assert!(encode_cancel(&c).is_err(), "ed25519 signature must be 64");
        c.auth.sig = vec![1; 72];
        assert!(encode_cancel(&c).is_err(), "ed25519 signature must be 64");
        c.auth.pubkey[0] = 0x02;
        assert!(
            encode_cancel(&c).is_ok(),
            "a 72-byte DER under a secp key is fine"
        );
    }

    #[test]
    fn non_canonical_user_id_is_not_framed() {
        let mut p = place();
        p.user_id = String::new();
        assert!(encode_place(&p).is_err());
        p.user_id = "r".repeat(36);
        assert!(encode_place(&p).is_err(), "36 bytes leaves no NUL");
        p.user_id = "r".repeat(35);
        assert!(encode_place(&p).is_ok());
        p.user_id = "r\0x".into();
        assert!(
            encode_place(&p).is_err(),
            "an inner NUL would truncate in the enclave"
        );
    }
}

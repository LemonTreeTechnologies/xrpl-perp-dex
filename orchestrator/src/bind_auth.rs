//! The account's own authorisation of a deposit BINDING (`PERP_BIND_AUTH_v1`,
//! docs/frontend-api-guide.md §4a).
//!
//! The binder signs a fixed 121-byte statement that routes ONE already-proven probe deposit to its
//! own account: the escrow, the probe's sender, its DestinationTag, its tx hash, the binder's
//! AccountID and an expiry. Encoding as in `withdraw_auth` and the order messages: the domain as raw
//! ASCII, integers little-endian, digest = SHA-256(statement); the key signs the digest or
//! SHA-512Half(digest). The orchestrator only frames what the client signed and checks its shape;
//! the enclave rebuilds the statement (its own escrow, the binder from the key, the probe from its
//! proven deposit log, the expiry against its attested clock) and decides.

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const DOMAIN: &[u8] = b"PERP_BIND_AUTH_v1";
pub const MSG_LEN: usize = 121;
/// The enclave's sig_len bounds (BAUTH_SIG_MIN..WAUTH_SIG_MAX): DER is 8..=72, ed25519 exactly 64.
pub const SIG_MIN: usize = 8;
pub const SIG_MAX: usize = 72;

/// The canonical statement (identical to the enclave's `bind_auth_message`).
pub fn message(
    escrow: &[u8; 20],
    sender: &[u8; 20],
    dest_tag: u32,
    probe_tx_hash: &[u8; 32],
    binder: &[u8; 20],
    expiry: u64,
) -> [u8; MSG_LEN] {
    let mut m = [0u8; MSG_LEN];
    let mut o = 0;
    let mut put = |b: &[u8]| {
        m[o..o + b.len()].copy_from_slice(b);
        o += b.len();
    };
    put(DOMAIN);
    put(escrow);
    put(sender);
    put(&dest_tag.to_le_bytes());
    put(probe_tx_hash);
    put(binder);
    put(&expiry.to_le_bytes());
    m
}

/// What the binder signs: SHA-256 of the statement (directly, or wrapped by SHA-512Half).
pub fn digest(msg: &[u8; MSG_LEN]) -> [u8; 32] {
    Sha256::digest(msg).into()
}

/// A `/v1/deposit-binding` request, shape-checked. Every field is what the binder signed, except
/// `user_id` (derived from the key) and `sender_addr` (kept for the response and the mirror row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindRequest {
    pub user_id: String,
    pub sender_addr: String,
    pub sender_account_id: [u8; 20],
    pub dest_tag: u32,
    pub probe_tx_hash: [u8; 32],
    pub expiry: u64,
    pub pubkey: [u8; 33],
    pub sig: Vec<u8>,
}

/// A u64 as a JSON number or a decimal string (as the order body accepts).
#[derive(Deserialize)]
#[serde(untagged)]
enum U64 {
    N(u64),
    S(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    sender_addr: String,
    dest_tag: u32,
    probe_tx_hash: String,
    expiry: U64,
    pubkey: String,
    sig: String,
    /// optional; when given it must be the signing key's own address
    #[serde(default)]
    user_id: Option<String>,
}

/// An XRPL classic address → its AccountID (base58check, version byte 0).
fn account_id_of_classic(addr: &str) -> Result<[u8; 20], String> {
    let id = crate::xrpl_signer::decode_xrpl_address(addr)
        .map_err(|_| "sender_addr: a classic XRPL address is required".to_string())?;
    // the decoder checks length and checksum; the re-encode pins the version byte to 0
    if crate::membership_projection::account_id_to_r_address(&id) != addr {
        return Err("sender_addr: a classic XRPL address is required".into());
    }
    Ok(id)
}

/// Shape only (lengths, encodings, key prefix, the binder = the key's address). The enclave
/// verifies the signature, the expiry against trusted time and the probe.
pub fn parse_request(body: &[u8]) -> Result<BindRequest, String> {
    let b: Body = serde_json::from_slice(body).map_err(|e| format!("body: {e}"))?;
    let pk = hex::decode(&b.pubkey).map_err(|_| "pubkey: hex required".to_string())?;
    let pubkey: [u8; 33] = pk
        .try_into()
        .map_err(|_| "pubkey: 33 bytes required".to_string())?;
    if !matches!(pubkey[0], 0x02 | 0x03 | 0xED) {
        return Err("pubkey: a secp256k1 (02/03) or ed25519 (ED) key is required".into());
    }
    let sig = hex::decode(&b.sig).map_err(|_| "sig: hex required".to_string())?;
    if !(SIG_MIN..=SIG_MAX).contains(&sig.len()) || (pubkey[0] == 0xED && sig.len() != 64) {
        return Err(format!(
            "sig: {SIG_MIN}..={SIG_MAX} bytes (DER), or exactly 64 for an ed25519 key"
        ));
    }
    let probe_tx_hash = hex::decode(&b.probe_tx_hash)
        .ok()
        .and_then(|v| <[u8; 32]>::try_from(v).ok())
        .ok_or_else(|| "probe_tx_hash: 64 hex chars required".to_string())?;
    let expiry = match b.expiry {
        U64::N(n) => n,
        U64::S(s) => s
            .parse()
            .map_err(|_| "expiry: an unsigned integer is required".to_string())?,
    };
    let sender_account_id = account_id_of_classic(&b.sender_addr)?;
    let user_id = crate::membership_projection::account_id_to_r_address(
        &crate::auth::pubkey_to_account_id(&pubkey),
    );
    if b.user_id.as_ref().is_some_and(|u| *u != user_id) {
        return Err("user_id: must be the signing key's own address".into());
    }
    Ok(BindRequest {
        user_id,
        sender_addr: b.sender_addr,
        sender_account_id,
        dest_tag: b.dest_tag,
        probe_tx_hash,
        expiry,
        pubkey,
        sig,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use k256::ecdsa::signature::hazmat::{PrehashSigner, PrehashVerifier};

    /// The pinned cross-language vector. The SAME bytes are pinned in the enclave
    /// (EthSignerEnclave/tests/test_perp_deposit.cpp, test_vector) and in
    /// docs/vectors/bind-auth-v1.json. Public test keys: secp256k1 secret 32 × 0x41, ed25519 seed
    /// 32 × 0x42. Never fund them.
    pub const V_ESCROW: [u8; 20] = [0x11; 20];
    pub const V_SENDER: [u8; 20] = [0x22; 20];
    pub const V_TAG: u32 = 7;
    pub const V_EXPIRY: u64 = 800_000_030;
    pub fn v_probe() -> [u8; 32] {
        core::array::from_fn(|i| 0xA0 + i as u8)
    }
    const V_STATEMENT: &str = "504552505f42494e445f415554485f76311111111111111111111111111111111111111111222222222222222222222222222222222222222207000000a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebfc53c82d3357f1f299330d585907b7c64b6b7a5f01e08af2f00000000";
    const V_DIGEST: &str = "43ef70805f59dce3676f91f762df375bd8e7c2c7f89ffa44b63229287234e6e7";
    const V_WALLET: &str = "d8111385147f5db8cc10b0d0188bce2a0def5a837252eebaee5dbb6b32712bc1";
    const V_SIG_SECP_DIRECT: &str = "3045022100abb233f1b0324e2c92398fbdc873473a6bc1b08ba0bdc219d2a42d8a44915bf602202b023ddc317caab58032e97e26dc90864998db0714259c388128adecc26a27a2";
    const V_SIG_SECP_WALLET: &str = "304402207843741574ba31d60dce18b3991ae1ef9c261a23dea464cbeb2c93256aea26bf02204e7c43a673c502e790bfbb29132df58f38cef1c114aeded62ceacdffc3bbc930";
    const V_SIG_ED_DIRECT: &str = "6035b6ed62d897ebb31f8b0084bdf8aeb0b4436132486e24cb1c922f59e15b64e5ea69d811f65bcdb58278b24f3b5817664811e95518aaa3efb1089e063e540d";

    pub fn secp_key() -> k256::ecdsa::SigningKey {
        k256::ecdsa::SigningKey::from_slice(&[0x41; 32]).unwrap()
    }
    pub fn secp_pub(k: &k256::ecdsa::SigningKey) -> [u8; 33] {
        k.verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .try_into()
            .unwrap()
    }
    fn ed_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[0x42; 32])
    }
    fn ed_pub(k: &ed25519_dalek::SigningKey) -> [u8; 33] {
        let mut p = [0u8; 33];
        p[0] = 0xED;
        p[1..].copy_from_slice(k.verifying_key().as_bytes());
        p
    }
    fn sha512half(d: &[u8]) -> [u8; 32] {
        let f = sha2::Sha512::digest(d);
        f[..32].try_into().unwrap()
    }
    fn acct(p: &[u8; 33]) -> [u8; 20] {
        crate::auth::pubkey_to_account_id(p)
    }
    pub fn der_sign(k: &k256::ecdsa::SigningKey, h: &[u8; 32]) -> Vec<u8> {
        let s: k256::ecdsa::Signature = k.sign_prehash(h).unwrap();
        s.to_der().as_bytes().to_vec()
    }

    #[test]
    fn cross_language_vector() {
        let k = secp_key();
        let kp = secp_pub(&k);
        let m = message(
            &V_ESCROW,
            &V_SENDER,
            V_TAG,
            &v_probe(),
            &acct(&kp),
            V_EXPIRY,
        );
        assert_eq!(m.len(), MSG_LEN);
        assert_eq!(&m[..17], DOMAIN);
        assert_eq!(hex::encode(m), V_STATEMENT);
        let d = digest(&m);
        assert_eq!(hex::encode(d), V_DIGEST);
        let w = sha512half(&d);
        assert_eq!(hex::encode(w), V_WALLET);
        // RFC 6979: deterministic, so the exact DER is pinned on both sides
        assert_eq!(hex::encode(der_sign(&k, &d)), V_SIG_SECP_DIRECT);
        assert_eq!(hex::encode(der_sign(&k, &w)), V_SIG_SECP_WALLET);
        // and each verifies under its form, and not under the other
        let vk = k.verifying_key();
        let s1 =
            k256::ecdsa::Signature::from_der(&hex::decode(V_SIG_SECP_DIRECT).unwrap()).unwrap();
        let s2 =
            k256::ecdsa::Signature::from_der(&hex::decode(V_SIG_SECP_WALLET).unwrap()).unwrap();
        assert!(vk.verify_prehash(&d, &s1).is_ok());
        assert!(vk.verify_prehash(&w, &s2).is_ok());
        assert!(vk.verify_prehash(&w, &s1).is_err());
        assert!(vk.verify_prehash(&d, &s2).is_err());
        // ed25519 (RFC 8032, deterministic) over the digest
        let e = ed_key();
        let ep = ed_pub(&e);
        let me = message(
            &V_ESCROW,
            &V_SENDER,
            V_TAG,
            &v_probe(),
            &acct(&ep),
            V_EXPIRY,
        );
        use ed25519_dalek::Signer;
        assert_eq!(
            hex::encode(e.sign(&digest(&me)).to_bytes()),
            V_SIG_ED_DIRECT
        );
    }

    /// docs/vectors/bind-auth-v1.json (the client-facing copy) is the same vector, and each of its
    /// signatures verifies over its form of the statement.
    #[test]
    fn the_published_vectors_match() {
        let doc: serde_json::Value =
            serde_json::from_str(include_str!("../../docs/vectors/bind-auth-v1.json")).unwrap();
        let vs = doc["vectors"].as_array().unwrap();
        assert_eq!(vs.len(), 3);
        for v in vs {
            let pk: [u8; 33] = hex::decode(v["pubkey"].as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            let m = message(
                &V_ESCROW,
                &V_SENDER,
                V_TAG,
                &v_probe(),
                &acct(&pk),
                V_EXPIRY,
            );
            assert_eq!(hex::encode(m), v["statement"].as_str().unwrap());
            let d = digest(&m);
            assert_eq!(hex::encode(d), v["digest_sha256"].as_str().unwrap());
            let h = if v["form"] == "sha512half" {
                sha512half(&d)
            } else {
                d
            };
            assert_eq!(hex::encode(h), v["signed_hash"].as_str().unwrap());
            let sig = hex::decode(v["sig"].as_str().unwrap()).unwrap();
            if pk[0] == 0xED {
                let vk =
                    ed25519_dalek::VerifyingKey::from_bytes(&pk[1..].try_into().unwrap()).unwrap();
                let s = ed25519_dalek::Signature::from_slice(&sig).unwrap();
                assert!(vk.verify_strict(&h, &s).is_ok());
            } else {
                let vk = k256::ecdsa::VerifyingKey::from_sec1_bytes(&pk).unwrap();
                let s = k256::ecdsa::Signature::from_der(&sig).unwrap();
                assert!(vk.verify_prehash(&h, &s).is_ok());
            }
        }
        assert_eq!(
            hex::encode(digest(&message(
                &V_ESCROW,
                &V_SENDER,
                V_TAG,
                &v_probe(),
                &acct(&secp_pub(&secp_key())),
                V_EXPIRY
            ))),
            V_DIGEST
        );
    }

    #[test]
    fn layout_is_little_endian_and_every_field_moves_the_digest() {
        let base = message(&[1; 20], &[2; 20], 0x0A0B0C0D, &[3; 32], &[4; 20], 0x0102);
        assert_eq!(
            &base[57..61],
            &[0x0D, 0x0C, 0x0B, 0x0A],
            "tag LE after the sender"
        );
        assert_eq!(
            &base[113..121],
            &[0x02, 0x01, 0, 0, 0, 0, 0, 0],
            "expiry LE last"
        );
        let d0 = digest(&base);
        for m in [
            message(&[9; 20], &[2; 20], 0x0A0B0C0D, &[3; 32], &[4; 20], 0x0102),
            message(&[1; 20], &[9; 20], 0x0A0B0C0D, &[3; 32], &[4; 20], 0x0102),
            message(&[1; 20], &[2; 20], 0x0A0B0C0E, &[3; 32], &[4; 20], 0x0102),
            message(&[1; 20], &[2; 20], 0x0A0B0C0D, &[9; 32], &[4; 20], 0x0102),
            message(&[1; 20], &[2; 20], 0x0A0B0C0D, &[3; 32], &[9; 20], 0x0102),
            message(&[1; 20], &[2; 20], 0x0A0B0C0D, &[3; 32], &[4; 20], 0x0103),
        ] {
            assert_ne!(digest(&m), d0);
        }
    }

    pub fn body(sig_hex: &str, pubkey: &[u8; 33], sender: &str) -> serde_json::Value {
        serde_json::json!({
            "sender_addr": sender,
            "dest_tag": V_TAG,
            "probe_tx_hash": hex::encode(v_probe()),
            "expiry": V_EXPIRY,
            "pubkey": hex::encode(pubkey),
            "sig": sig_hex,
        })
    }

    #[test]
    fn parse_takes_exactly_the_signed_fields() {
        let k = secp_key();
        let kp = secp_pub(&k);
        let me = crate::membership_projection::account_id_to_r_address(&acct(&kp));
        let b = body(V_SIG_SECP_DIRECT, &kp, &me);
        let r = parse_request(b.to_string().as_bytes()).unwrap();
        assert_eq!(r.user_id, me, "the binder is the key's address");
        assert_eq!(r.sender_account_id, acct(&kp));
        assert_eq!(r.dest_tag, V_TAG);
        assert_eq!(r.probe_tx_hash, v_probe());
        assert_eq!(r.expiry, V_EXPIRY);
        assert_eq!(r.sig, hex::decode(V_SIG_SECP_DIRECT).unwrap());
        // expiry as a decimal string
        let mut s = b.clone();
        s["expiry"] = serde_json::json!(V_EXPIRY.to_string());
        assert_eq!(
            parse_request(s.to_string().as_bytes()).unwrap().expiry,
            V_EXPIRY
        );
        // user_id: optional, and only the key's own
        let mut u = b.clone();
        u["user_id"] = serde_json::json!(me);
        assert!(parse_request(u.to_string().as_bytes()).is_ok());
        u["user_id"] = serde_json::json!("rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe");
        assert!(parse_request(u.to_string().as_bytes()).is_err());
    }

    #[test]
    fn a_request_the_enclave_would_refuse_by_shape_is_not_forwarded() {
        let k = secp_key();
        let kp = secp_pub(&k);
        let me = crate::membership_projection::account_id_to_r_address(&acct(&kp));
        let ok = body(V_SIG_SECP_DIRECT, &kp, &me);
        assert!(parse_request(ok.to_string().as_bytes()).is_ok());
        let bad = |f: &dyn Fn(&mut serde_json::Value), what: &str| {
            let mut v = ok.clone();
            f(&mut v);
            assert!(parse_request(v.to_string().as_bytes()).is_err(), "{what}");
        };
        bad(
            &|v| v["sig"] = serde_json::json!("30".repeat(7)),
            "sig 7 bytes",
        );
        bad(
            &|v| v["sig"] = serde_json::json!("30".repeat(73)),
            "sig 73 bytes",
        );
        bad(&|v| v["sig"] = serde_json::json!(""), "empty sig");
        bad(&|v| v["sig"] = serde_json::json!("zz"), "sig not hex");
        bad(
            &|v| v["pubkey"] = serde_json::json!(format!("04{}", "ab".repeat(32))),
            "key prefix",
        );
        bad(&|v| v["pubkey"] = serde_json::json!("02ab"), "short key");
        bad(
            &|v| v["probe_tx_hash"] = serde_json::json!("ab".repeat(31)),
            "short probe",
        );
        bad(
            &|v| v["sender_addr"] = serde_json::json!("rNotAnAddress"),
            "bad sender",
        );
        bad(&|v| v["expiry"] = serde_json::json!(-1), "negative expiry");
        bad(
            &|v| v["expiry"] = serde_json::json!("1.5"),
            "fractional expiry",
        );
        bad(&|v| v["extra"] = serde_json::json!(1), "unknown field");
        bad(
            &|v| {
                v.as_object_mut().unwrap().remove("expiry");
            },
            "no expiry",
        );
        bad(
            &|v| {
                v.as_object_mut().unwrap().remove("sig");
            },
            "no sig",
        );
        // ed25519: exactly 64
        let e = ed_key();
        let ep = ed_pub(&e);
        let eme = crate::membership_projection::account_id_to_r_address(&acct(&ep));
        assert!(parse_request(body(V_SIG_ED_DIRECT, &ep, &eme).to_string().as_bytes()).is_ok());
        assert!(parse_request(body(&"11".repeat(63), &ep, &eme).to_string().as_bytes()).is_err());
        assert!(parse_request(body(&"11".repeat(72), &ep, &eme).to_string().as_bytes()).is_err());
    }
}

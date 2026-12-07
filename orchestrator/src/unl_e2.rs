//! #225 (c) R-c, 10d-1: the auth blob of an E2 (UNL_POLICY) log entry.
//!
//! Layout, as the enclave parses it (perp_log_trust.h, `perp_log_trust_apply_policy`):
//! `[u32 BE bundle_len | signer-set quorum bundle | u32 BE proof_len | XCLK proof of S | owner
//! descriptor signatures, 64 each]`. The enclave proves S itself (quorum of its CURRENT set), so
//! nothing here is trusted by it. The producer re-runs the enclave's window checks BEFORE submitting,
//! so an entry the enclave must refuse (C2 window, watermark, C3 anchor range) is never sent: a refused
//! E2 is loud on the leader and would fence nobody, but it costs a ceremony.
//!
//! The owner's descriptor signatures are present iff the entry changes the trust dials (quorum_num,
//! quorum_den), compared as an exact pair with the section's; an anchor-only E2 (the daily re-anchor)
//! carries none. The enclave decides this itself from its sealed section (`perp_log_trust_owner_required`);
//! this mirror only keeps an honest producer from framing an entry the enclave would refuse (-117).

//!
//! The automatic producer (auditor ruling: safe to wire under three conditions) is ANCHOR-ONLY: it
//! proposes the section's own dials and no owner signature, so it never changes the dials (a dial
//! change stays owner-manual). The leader collects the member quorum over ONE policy, frames it here
//! and appends ONE entry that every member applies.

use anyhow::{bail, ensure, Context, Result};

/// `SEALED_PINNED_UNL_MAX_PIN_WINDOW`: S must lie in [pin, pin + this].
pub const MAX_PIN_WINDOW: u64 = 20_000;
/// `PERP_LOG_UNL_ANCHOR_W`: the new anchor must lie in [S - W, S].
pub const ANCHOR_W: u64 = 256;
/// XCLK transport: "XCLK" | version 1 | u16 BE header length (118) | header | ...; the header begins
/// with the ledger sequence, u32 BE.
const XCLK_SEQ_OFFSET: usize = 4 + 1 + 2;

/// The ledger S an XCLK proof is about, read from its header. The enclave re-reads it after verifying
/// the quorum; here it only drives the pre-checks.
pub fn xclk_ledger_seq(proof: &[u8]) -> Result<u64> {
    ensure!(proof.len() >= XCLK_SEQ_OFFSET + 4, "XCLK proof too short");
    ensure!(
        &proof[..4] == b"XCLK" && proof[4] == 1,
        "not an XCLK v1 proof"
    );
    let hl = u16::from_be_bytes([proof[5], proof[6]]) as usize;
    ensure!(
        hl == crate::spv_proof::HEADER_LEN,
        "XCLK header length {hl} != 118"
    );
    ensure!(
        proof.len() >= XCLK_SEQ_OFFSET + hl + 2,
        "XCLK proof truncated"
    );
    let s = &proof[XCLK_SEQ_OFFSET..XCLK_SEQ_OFFSET + 4];
    Ok(u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]])))
}

/// Why the enclave would refuse, mirrored for the producer (codes as the enclave names them).
#[derive(Debug, PartialEq, Eq)]
pub enum E2Refusal {
    /// -152: S outside [pin, pin + 20000].
    Window,
    /// -153: S below the log's proven-ledger watermark.
    Stale,
    /// -154: the new anchor is not in [S - 256, S].
    AnchorRange,
    /// the anchor would move backward (SEALED_PINNED_UNL_ERR_LEDGER_REGRESS).
    Regress,
}

/// The enclave's order of comparisons, overflow-safe (compare before subtracting).
pub fn precheck(s: u64, pin: u64, proven: u64, new_anchor: u64) -> Result<(), E2Refusal> {
    if new_anchor < pin {
        return Err(E2Refusal::Regress);
    }
    if s < pin || s - pin > MAX_PIN_WINDOW {
        return Err(E2Refusal::Window);
    }
    if s < proven {
        return Err(E2Refusal::Stale);
    }
    if new_anchor > s || s - new_anchor > ANCHOR_W {
        return Err(E2Refusal::AnchorRange);
    }
    Ok(())
}

/// The trust dials (quorum_num, quorum_den).
pub type Dials = (u32, u32);

/// When the producer re-anchors: once the newest provable ledger is this far above the pin, half the
/// C-UNL-2 window. The other half (~10 000 ledgers, ~10 h at ~3.5 s a ledger) is the margin for retries
/// before E4 deposits above the window are refused (-1081) and a proof S can no longer be framed.
pub const REANCHOR_AT: u64 = MAX_PIN_WINDOW / 2;

/// What the producer needs of the log's trust section (`sealed_pinned_unl_t` under the log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub unl_epoch: u64,
    /// `compute_pinned_unl_digest` of the section: the next policy's prev_hash.
    pub digest: [u8; 32],
    pub pinned_ledger_seq: u64,
    pub quorum_num: u32,
    pub quorum_den: u32,
    /// the head's proven-ledger watermark (R-c)
    pub proven_ledger: u64,
}

/// Is a re-anchor due, given the newest ledger S a proof can be had for?
pub fn due(sec: &Section, s: u64) -> bool {
    s >= sec.pinned_ledger_seq && s - sec.pinned_ledger_seq >= REANCHOR_AT
}

/// The new anchor sits this many ledgers below S: every member checks the anchor against ITS OWN
/// validated ledger (`unl_policy::cosigner_accepts`: anchor <= own), and a member's endpoint may trail
/// the leader's by a ledger or two. Far inside C3's [S - 256, S].
pub const ANCHOR_LAG: u64 = 8;

/// The anchor-only step to S: epoch + 1, prev = the section's digest, the anchor S - ANCHOR_LAG (in
/// [S - 256, S]; never below the pin), and the section's OWN dials.
pub fn anchor_only_policy(sec: &Section, s: u64) -> Result<crate::log_entry::UnlPolicy> {
    ensure!(
        sec.unl_epoch < u64::MAX,
        "the section's epoch cannot advance"
    );
    Ok(crate::log_entry::UnlPolicy {
        epoch: sec.unl_epoch + 1,
        prev_hash: sec.digest,
        pinned_ledger_seq: s.saturating_sub(ANCHOR_LAG).max(sec.pinned_ledger_seq),
        quorum_num: sec.quorum_num,
        quorum_den: sec.quorum_den,
    })
}

/// `perp_log_trust_policy_hash` (perp_log_trust.cpp): what each member signs for chain L,
/// SHA-256("PERP_UNL_LOG_POLICY_v1" || epoch u64 LE || prev 32 || pinned u64 LE || num u32 LE ||
/// den u32 LE). The receiver checks its own enclave's signature against it before answering.
pub fn log_policy_hash(p: &crate::log_entry::UnlPolicy) -> [u8; 32] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    h.update(b"PERP_UNL_LOG_POLICY_v1");
    h.update(p.epoch.to_le_bytes());
    h.update(p.prev_hash);
    h.update(p.pinned_ledger_seq.to_le_bytes());
    h.update(p.quorum_num.to_le_bytes());
    h.update(p.quorum_den.to_le_bytes());
    h.finalize().into()
}

/// A member's answer to the log-domain signing request (`[pk33 | u8 len | DER]`, `log_sign_entry`),
/// checked to be a valid secp256k1 signature over [`log_policy_hash`] of `p` under that key.
pub fn member_sig_ok(entry: &[u8], p: &crate::log_entry::UnlPolicy) -> Result<([u8; 33], Vec<u8>)> {
    use k256::ecdsa::{signature::hazmat::PrehashVerifier, Signature, VerifyingKey};
    let (pk, der) = crate::log_wire::parse_sig_entry(entry)?;
    let vk = VerifyingKey::from_sec1_bytes(&pk).context("member key")?;
    let sig = Signature::from_der(&der).context("member signature DER")?;
    vk.verify_prehash(&log_policy_hash(p), &sig)
        .map_err(|_| anyhow::anyhow!("the member signature is not over this policy"))?;
    Ok((pk, der))
}

/// The E2 lead entry: the member quorum `bundle` over `p`, the XCLK `proof` of S, framed anchor-only
/// (the section's dials, no owner signature) with every enclave pre-check run first.
pub fn anchor_only_entry(
    sec: &Section,
    p: &crate::log_entry::UnlPolicy,
    bundle: &[u8],
    proof: &[u8],
) -> Result<(Vec<u8>, Vec<u8>)> {
    let dials = (sec.quorum_num, sec.quorum_den);
    ensure!(
        (p.quorum_num, p.quorum_den) == dials,
        "the automatic E2 is anchor-only: it never changes the dials"
    );
    let blob = frame_auth(
        bundle,
        proof,
        &[],
        sec.pinned_ledger_seq,
        sec.proven_ledger,
        p.pinned_ledger_seq,
        dials,
        dials,
    )?;
    Ok((crate::log_entry::encode_unl_policy(p, &blob), blob))
}

/// Mirrors the enclave's `perp_log_trust_owner_required`: the owner signs a change of the dials, compared
/// as an exact pair (5/6 -> 10/12 is a change), and nothing else.
pub fn owner_required(section: Dials, new: Dials) -> bool {
    section != new
}

/// Frame the E2 auth blob, refusing anything the enclave would refuse on format or window.
#[allow(clippy::too_many_arguments)]
pub fn frame_auth(
    bundle: &[u8],
    xclk_proof: &[u8],
    owner_sigs: &[u8],
    pin: u64,
    proven: u64,
    new_anchor: u64,
    section_dials: Dials,
    new_dials: Dials,
) -> Result<Vec<u8>> {
    ensure!(!bundle.is_empty(), "empty signer-set bundle");
    if owner_required(section_dials, new_dials) {
        ensure!(
            !owner_sigs.is_empty() && owner_sigs.len() % 64 == 0,
            "a dial change needs the owner's signatures: a non-empty multiple of 64 bytes"
        );
    } else {
        ensure!(
            owner_sigs.is_empty(),
            "an anchor-only E2 carries no owner signature"
        );
    }
    let s = xclk_ledger_seq(xclk_proof)?;
    if let Err(r) = precheck(s, pin, proven, new_anchor) {
        bail!(
            "E2 would be refused: {r:?} (S {s}, pin {pin}, proven {proven}, anchor {new_anchor})"
        );
    }
    let blen = u32::try_from(bundle.len()).context("bundle length exceeds u32")?;
    let plen = u32::try_from(xclk_proof.len()).context("proof length exceeds u32")?;
    let mut v = Vec::with_capacity(8 + bundle.len() + xclk_proof.len() + owner_sigs.len());
    v.extend_from_slice(&blen.to_be_bytes());
    v.extend_from_slice(bundle);
    v.extend_from_slice(&plen.to_be_bytes());
    v.extend_from_slice(xclk_proof);
    v.extend_from_slice(owner_sigs);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proof_of(seq: u32) -> Vec<u8> {
        let mut h = [0u8; crate::spv_proof::HEADER_LEN];
        h[..4].copy_from_slice(&seq.to_be_bytes());
        crate::spv_proof::build_xclk_blob(&h, &[]).unwrap()
    }

    #[test]
    fn reads_s_from_the_header_the_transport_builder_wrote() {
        assert_eq!(xclk_ledger_seq(&proof_of(192_722)).unwrap(), 192_722);
        assert_eq!(
            xclk_ledger_seq(&proof_of(u32::MAX)).unwrap(),
            u64::from(u32::MAX)
        );
        let mut bad = proof_of(5);
        bad[0] = b'Y';
        assert!(xclk_ledger_seq(&bad).is_err());
        let mut v2 = proof_of(5);
        v2[4] = 2;
        assert!(xclk_ledger_seq(&v2).is_err(), "version");
        let mut hl = proof_of(5);
        hl[6] = 117;
        assert!(xclk_ledger_seq(&hl).is_err(), "header length");
        assert!(xclk_ledger_seq(&proof_of(5)[..20]).is_err(), "truncated");
    }

    #[test]
    fn window_edges_match_the_enclave() {
        let pin = 1_000;
        // C2: S in [pin, pin + 20000]
        assert_eq!(precheck(pin, pin, 0, pin), Ok(()));
        assert_eq!(precheck(pin - 1, pin, 0, pin), Err(E2Refusal::Window));
        assert_eq!(
            precheck(pin + MAX_PIN_WINDOW, pin, 0, pin + MAX_PIN_WINDOW),
            Ok(())
        );
        assert_eq!(
            precheck(pin + MAX_PIN_WINDOW + 1, pin, 0, pin + MAX_PIN_WINDOW),
            Err(E2Refusal::Window)
        );
        // watermark: equal applies (a quiet chain still rotates), below refuses
        assert_eq!(precheck(5_000, pin, 5_000, 5_000), Ok(()));
        assert_eq!(precheck(5_000, pin, 5_001, 5_000), Err(E2Refusal::Stale));
        // C3: anchor in [S - 256, S]
        assert_eq!(precheck(5_000, pin, 0, 5_000 - ANCHOR_W), Ok(()));
        assert_eq!(
            precheck(5_000, pin, 0, 5_000 - ANCHOR_W - 1),
            Err(E2Refusal::AnchorRange)
        );
        assert_eq!(precheck(5_000, pin, 0, 5_001), Err(E2Refusal::AnchorRange));
        // no regress
        assert_eq!(precheck(5_000, pin, 0, pin - 1), Err(E2Refusal::Regress));
        // the testnet reset of 2026-11-26: a new-chain S far below the old pin can never be framed
        assert_eq!(
            precheck(192_722, 22_605_235, 0, 192_700),
            Err(E2Refusal::Regress)
        );
        // no wrap at the extremes
        assert_eq!(precheck(u64::MAX, 0, 0, u64::MAX), Err(E2Refusal::Window));
    }

    const D: Dials = (5, 6);

    fn sec() -> Section {
        Section {
            unl_epoch: 3,
            digest: [0xDD; 32],
            pinned_ledger_seq: 1_000,
            quorum_num: 5,
            quorum_den: 6,
            proven_ledger: 1_050,
        }
    }

    /// Cross-language: the preimage laid out by hand from perp_log_trust.cpp put_policy (LE fields) under
    /// PERP_LOG_UNL_POLICY_DOMAIN (perp_log_trust.h:83), hashed by Python's hashlib, not by this file.
    #[test]
    fn the_log_policy_hash_matches_the_enclave() {
        let p = crate::log_entry::UnlPolicy {
            epoch: 2,
            prev_hash: core::array::from_fn(|i| 0xA0 + i as u8),
            pinned_ledger_seq: 22_637_171,
            quorum_num: 5,
            quorum_den: 6,
        };
        assert_eq!(
            hex::encode_upper(log_policy_hash(&p)),
            "94DE7A18C8063C7C9BCA005DEC5171E07F515AC6AA45A8132E3F8ED59E300824"
        );
    }

    #[test]
    fn a_member_signature_counts_only_over_this_policy() {
        use k256::ecdsa::{signature::hazmat::PrehashSigner, Signature, SigningKey};
        let sk = SigningKey::from_slice(&[0x42; 32]).unwrap();
        let pk: [u8; 33] = sk
            .verifying_key()
            .to_encoded_point(true)
            .as_bytes()
            .try_into()
            .unwrap();
        let p = anchor_only_policy(&sec(), 1_100).unwrap();
        let sig: Signature = sk.sign_prehash(&log_policy_hash(&p)).unwrap();
        let der = sig.to_der().as_bytes().to_vec();
        let mut entry = pk.to_vec();
        entry.push(der.len() as u8);
        entry.extend(&der);
        assert_eq!(member_sig_ok(&entry, &p).unwrap(), (pk, der.clone()));
        let mut other = p.clone();
        other.pinned_ledger_seq += 1;
        assert!(member_sig_ok(&entry, &other).is_err(), "another anchor");
        // a node-domain signature (the same fields, another domain) does not count
        let node: Signature = sk
            .sign_prehash(&crate::unl_policy::unl_policy_message_hash(
                p.epoch,
                &p.prev_hash,
                p.pinned_ledger_seq,
                p.quorum_num,
                p.quorum_den,
            ))
            .unwrap();
        let nd = node.to_der().as_bytes().to_vec();
        let mut e2 = pk.to_vec();
        e2.push(nd.len() as u8);
        e2.extend(&nd);
        assert!(member_sig_ok(&e2, &p).is_err(), "node domain");
    }

    #[test]
    fn a_re_anchor_is_due_at_half_the_window() {
        let s = sec();
        assert!(!due(&s, 1_000 + REANCHOR_AT - 1));
        assert!(due(&s, 1_000 + REANCHOR_AT));
        assert!(
            !due(&s, 999),
            "a ledger below the pin (a reset chain) is never due"
        );
    }

    #[test]
    fn the_automatic_step_is_anchor_only() {
        let p = anchor_only_policy(&sec(), 1_100).unwrap();
        assert_eq!(p.epoch, 4);
        assert_eq!(p.prev_hash, [0xDD; 32]);
        assert_eq!(p.pinned_ledger_seq, 1_100 - ANCHOR_LAG);
        assert_eq!(
            anchor_only_policy(&sec(), 1_003).unwrap().pinned_ledger_seq,
            1_000,
            "never below the pin"
        );
        assert_eq!(
            (p.quorum_num, p.quorum_den),
            (5, 6),
            "the section's own dials"
        );
        let proof = proof_of(1_100);
        let (entry, blob) = anchor_only_entry(&sec(), &p, &[7; 3], &proof).unwrap();
        assert_eq!(
            blob,
            frame_auth(&[7; 3], &proof, &[], 1_000, 1_050, 1_092, D, D).unwrap()
        );
        assert_eq!(entry, crate::log_entry::encode_unl_policy(&p, &blob));
        assert_eq!(blob.len(), 4 + 3 + 4 + proof.len(), "no owner signature");
        // a dial change is never framed by the automatic path
        let mut q = p.clone();
        q.quorum_den = 7;
        assert!(anchor_only_entry(&sec(), &q, &[7; 3], &proof).is_err());
        // the pre-checks still run: S below the watermark is not framed
        let mut stale = sec();
        stale.proven_ledger = 1_101;
        assert!(anchor_only_entry(&stale, &p, &[7; 3], &proof).is_err());
    }

    #[test]
    fn frames_the_layout_the_enclave_parses() {
        let proof = proof_of(1_100);
        let b = frame_auth(&[7; 3], &proof, &[9; 128], 1_000, 1_050, 1_090, D, (4, 5)).unwrap();
        assert_eq!(&b[..4], &3u32.to_be_bytes());
        assert_eq!(&b[4..7], &[7; 3]);
        assert_eq!(&b[7..11], &(proof.len() as u32).to_be_bytes());
        assert_eq!(&b[11..11 + proof.len()], &proof[..]);
        assert_eq!(&b[11 + proof.len()..], &[9; 128]);
        // anchor-only: the blob ends with the proof
        let a = frame_auth(&[7; 3], &proof, &[], 1_000, 1_050, 1_090, D, D).unwrap();
        assert_eq!(a.len(), 11 + proof.len());
    }

    #[test]
    fn the_owner_signs_dial_changes_only() {
        assert!(!owner_required(D, D));
        assert!(owner_required(D, (10, 12)), "the pair, not the ratio");
        assert!(owner_required(D, (5, 7)));
        assert!(owner_required(D, (4, 6)));
        let proof = proof_of(1_100);
        assert!(frame_auth(&[7], &proof, &[], 1_000, 0, 1_090, D, D).is_ok());
        assert!(
            frame_auth(&[7], &proof, &[9; 64], 1_000, 0, 1_090, D, D).is_err(),
            "anchor-only with owner bytes (-117)"
        );
        assert!(
            frame_auth(&[7], &proof, &[], 1_000, 0, 1_090, D, (10, 12)).is_err(),
            "a dial change without the owner (-117)"
        );
        assert!(frame_auth(&[7], &proof, &[9; 64], 1_000, 0, 1_090, D, (10, 12)).is_ok());
    }

    #[test]
    fn refuses_what_the_enclave_would_refuse() {
        let proof = proof_of(1_100);
        assert!(
            frame_auth(&[], &proof, &[9; 64], 1_000, 0, 1_090, D, (4, 5)).is_err(),
            "empty bundle"
        );
        assert!(
            frame_auth(&[7], &proof, &[], 1_000, 0, 1_090, D, (4, 5)).is_err(),
            "no owner signature"
        );
        assert!(
            frame_auth(&[7], &proof, &[9; 65], 1_000, 0, 1_090, D, (4, 5)).is_err(),
            "ragged signatures"
        );
        assert!(
            frame_auth(&[7], &proof, &[9; 64], 1_000, 1_101, 1_090, D, (4, 5)).is_err(),
            "stale"
        );
        assert!(
            frame_auth(&[7], &proof, &[9; 64], 1_000, 0, 800, D, (4, 5)).is_err(),
            "regress"
        );
        assert!(frame_auth(&[7], &proof, &[9; 64], 1_000, 0, 1_090, D, (4, 5)).is_ok());
    }
}

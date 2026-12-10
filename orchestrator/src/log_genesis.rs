//! #225 inc 11 / 10d-1 S2: the log GENESIS — the one way into log mode besides a sealed snapshot.
//!
//! Two steps, two people:
//! 1. the owner, offline, signs the 52-byte descriptor with the governance key
//!    (`sign-log-genesis-descriptor`). Its digest binds the cluster (escrow), the binary (MRENCLAVE) and
//!    the roster generation (the sealed signer list's epoch digest), so a signature cannot seed another
//!    cluster, another build or another roster;
//! 2. each member's operator seeds THEIR OWN node with the same descriptor and signatures
//!    (`log-genesis`, loopback only). The enclave checks everything again and decides; this command only
//!    refuses early with a readable reason and confirms the result.
//!
//! Never automatic: a node never seeds itself. After genesis the enclave is amnesic, as after every start;
//! the running node's rejoin (S1) clears it at seq 0 once a quorum of members is seeded.

use crate::log_client::{Head, LogClient, LogError};
use crate::mrenclave_governance::GovContext;
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use sha2::{Digest, Sha256};

pub const GENESIS_DOMAIN: &[u8] = b"PERP_LOG_GENESIS_v1";
pub const GENESIS_WIRE_LEN: usize = 52;

/// `perp_log_trust.h` PerpLogGenesis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Genesis {
    pub escrow: [u8; 20],
    pub pinned_ledger_seq: u64,
    pub quorum_num: u32,
    pub quorum_den: u32,
    /// The price-publisher dials the state holds at genesis (replicated from then on).
    pub publisher_mask: u64,
    pub restrict_seq: u64,
}

impl Genesis {
    /// The fields in declaration order, integers little-endian, 52 bytes.
    pub fn wire(&self) -> [u8; GENESIS_WIRE_LEN] {
        let mut w = [0u8; GENESIS_WIRE_LEN];
        w[..20].copy_from_slice(&self.escrow);
        w[20..28].copy_from_slice(&self.pinned_ledger_seq.to_le_bytes());
        w[28..32].copy_from_slice(&self.quorum_num.to_le_bytes());
        w[32..36].copy_from_slice(&self.quorum_den.to_le_bytes());
        w[36..44].copy_from_slice(&self.publisher_mask.to_le_bytes());
        w[44..52].copy_from_slice(&self.restrict_seq.to_le_bytes());
        w
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        ensure!(
            b.len() == GENESIS_WIRE_LEN,
            "a genesis descriptor is {GENESIS_WIRE_LEN} bytes, got {}",
            b.len()
        );
        let u64_at = |i: usize| u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"));
        let u32_at = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"));
        Ok(Self {
            escrow: b[..20].try_into().expect("20 bytes"),
            pinned_ledger_seq: u64_at(20),
            quorum_num: u32_at(28),
            quorum_den: u32_at(32),
            publisher_mask: u64_at(36),
            restrict_seq: u64_at(44),
        })
    }

    /// What the enclave refuses before the signature, checked here so the owner never signs it.
    pub fn check_shape(&self) -> Result<()> {
        ensure!(self.escrow != [0u8; 20], "the escrow is zero");
        ensure!(self.pinned_ledger_seq != 0, "the pinned ledger is 0");
        ensure!(
            self.quorum_num <= self.quorum_den
                && crate::unl_policy::quorum_floor_ok(self.quorum_num, self.quorum_den),
            "quorum {}/{} is below the 80% floor (or num > den)",
            self.quorum_num,
            self.quorum_den
        );
        Ok(())
    }

    /// SHA-256(domain ‖ wire ‖ MRENCLAVE ‖ membership epoch digest) — `perp_log_genesis_digest`.
    pub fn digest(&self, gen: &GovContext) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(GENESIS_DOMAIN);
        h.update(self.wire());
        h.update(gen.governing_mrenclave);
        h.update(gen.membership_epoch_digest);
        h.finalize().into()
    }
}

/// The node, as `log-genesis` sees it.
#[async_trait]
pub trait GenesisNode: Send + Sync {
    async fn head(&self) -> Result<Head, LogError>;
    async fn mrenclave(&self) -> Result<[u8; 32], LogError>;
    async fn membership_epoch_digest(&self) -> Result<Option<[u8; 32]>, LogError>;
    async fn attested_clock(&self) -> Result<(u64, u64), LogError>;
    async fn genesis_seed(&self, descriptor: &[u8], gov_sigs: &[u8]) -> Result<(), LogError>;
    async fn view_digest(&self) -> Result<[u8; 32], LogError>;
}

#[async_trait]
impl GenesisNode for LogClient {
    async fn head(&self) -> Result<Head, LogError> {
        LogClient::head(self).await
    }
    async fn mrenclave(&self) -> Result<[u8; 32], LogError> {
        LogClient::mrenclave(self).await
    }
    async fn membership_epoch_digest(&self) -> Result<Option<[u8; 32]>, LogError> {
        LogClient::membership_epoch_digest(self).await
    }
    async fn attested_clock(&self) -> Result<(u64, u64), LogError> {
        LogClient::attested_clock(self).await
    }
    async fn genesis_seed(&self, descriptor: &[u8], gov_sigs: &[u8]) -> Result<(), LogError> {
        LogClient::genesis_seed(self, descriptor, gov_sigs).await
    }
    async fn view_digest(&self) -> Result<[u8; 32], LogError> {
        Ok(LogClient::view(self).await?.digest)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seeded {
    pub chain_hash: [u8; 32],
    pub view: [u8; 32],
}

/// Seed this node. Preconditions (each a refusal with its reason, before the enclave is asked): not in log
/// mode and not fenced; the enclave runs the MRENCLAVE and roster generation the descriptor was signed for;
/// at least the authority's threshold of DISTINCT governance roles signed it (an early, readable
/// refusal — the enclave verifies again); the attested clock is set. Postcondition: in log mode at seq 0,
/// not fenced. The chain hash and the view are returned so the operators can compare them across members.
pub async fn seed(
    node: &dyn GenesisNode,
    descriptor: &[u8],
    gov_sigs: &[u8],
    expect: &GovContext,
    authority: &crate::gov_authority::GovAuthority,
) -> Result<Seeded> {
    let g = Genesis::decode(descriptor)?;
    g.check_shape()?;
    authority
        .verify(&g.digest(expect), gov_sigs)
        .with_context(|| {
            format!(
            "the signatures do not authorize this descriptor for MRENCLAVE {} and epoch digest {}",
            hex::encode(expect.governing_mrenclave),
            hex::encode(expect.membership_epoch_digest)
        )
        })?;
    let h = node.head().await.context("reading the log head")?;
    ensure!(!h.fenced, "the enclave is fenced; genesis refused");
    ensure!(
        !h.on,
        "the enclave is already in log mode (seq {}); genesis is one-way",
        h.seq
    );
    let mr = node.mrenclave().await.context("reading /version")?;
    ensure!(
        mr == expect.governing_mrenclave,
        "this enclave is MRENCLAVE {}, the descriptor was signed for {}",
        hex::encode(mr),
        hex::encode(expect.governing_mrenclave)
    );
    let Some(ed) = node
        .membership_epoch_digest()
        .await
        .context("reading the signer list's epoch digest")?
    else {
        bail!("the signer list is not bootstrapped; genesis needs the members sealed first")
    };
    ensure!(
        ed == expect.membership_epoch_digest,
        "this enclave's roster generation is {}, the descriptor was signed for {}",
        hex::encode(ed),
        hex::encode(expect.membership_epoch_digest)
    );
    let (clock_seq, _) = node
        .attested_clock()
        .await
        .context("reading the attested clock")?;
    ensure!(
        clock_seq != 0,
        "the attested clock is not set; the log cannot run without it"
    );
    node.genesis_seed(descriptor, gov_sigs)
        .await
        .context("the enclave refused the genesis")?;
    let h = node
        .head()
        .await
        .context("reading the head after genesis")?;
    ensure!(
        h.on && !h.fenced && h.seq == 0,
        "after genesis the head is not a fresh log: on={} fenced={} seq={}",
        h.on,
        h.fenced,
        h.seq
    );
    let view = node.view_digest().await.context("reading the view")?;
    Ok(Seeded {
        chain_hash: h.chain_hash,
        view,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_client::LogOutcome;
    use ed25519_dalek::{Signer, SigningKey};
    use std::sync::Mutex;

    fn g() -> Genesis {
        Genesis {
            escrow: core::array::from_fn(|i| (i + 1) as u8),
            pinned_ledger_seq: 196497,
            quorum_num: 4,
            quorum_den: 5,
            publisher_mask: 3,
            restrict_seq: 7,
        }
    }
    fn gen() -> GovContext {
        GovContext {
            governing_mrenclave: [0xaa; 32],
            membership_epoch_digest: [0xbb; 32],
        }
    }

    #[test]
    fn the_digest_matches_the_enclaves_definition() {
        // python: sha256(b"PERP_LOG_GENESIS_v1" + wire + mrenclave + edigest), the SIM harness's genesis_digest
        assert_eq!(
            hex::encode(g().digest(&gen())),
            "c561c26c826256f73baae244e2b8d0661ce507621b0bef5ecd4e12551ecb3990"
        );
        assert_eq!(Genesis::decode(&g().wire()).unwrap(), g());
        assert!(Genesis::decode(&[0u8; 51]).is_err());
        // every field and both context halves move the digest
        let base = g().digest(&gen());
        let mut c = gen();
        c.governing_mrenclave[0] ^= 1;
        assert_ne!(g().digest(&c), base);
        let mut c = gen();
        c.membership_epoch_digest[31] ^= 1;
        assert_ne!(g().digest(&c), base);
        let mut x = g();
        x.restrict_seq += 1;
        assert_ne!(x.digest(&gen()), base);
    }

    #[test]
    fn shape_refusals() {
        assert!(g().check_shape().is_ok());
        let mut x = g();
        x.escrow = [0; 20];
        assert!(x.check_shape().is_err());
        let mut x = g();
        x.pinned_ledger_seq = 0;
        assert!(x.check_shape().is_err());
        let mut x = g();
        x.quorum_num = 3;
        assert!(x.check_shape().is_err());
        let mut x = g();
        x.quorum_num = 6;
        assert!(x.check_shape().is_err());
    }

    struct Node {
        head: Mutex<Head>,
        mr: [u8; 32],
        ed: Option<[u8; 32]>,
        clock: u64,
        refuse: Option<i64>,
        /// The enclave answers OK but its head does not move (the postcondition must catch it).
        silent: bool,
        seeded: Mutex<u32>,
    }
    fn node() -> Node {
        Node {
            head: Mutex::new(Head {
                seq: 0,
                t_batch: 0,
                chain_hash: [0; 32],
                term: 0,
                fenced: false,
                on: false,
            }),
            mr: [0xaa; 32],
            ed: Some([0xbb; 32]),
            clock: 100,
            refuse: None,
            silent: false,
            seeded: Mutex::new(0),
        }
    }
    #[async_trait]
    impl GenesisNode for Node {
        async fn head(&self) -> Result<Head, LogError> {
            Ok(self.head.lock().unwrap().clone())
        }
        async fn mrenclave(&self) -> Result<[u8; 32], LogError> {
            Ok(self.mr)
        }
        async fn membership_epoch_digest(&self) -> Result<Option<[u8; 32]>, LogError> {
            Ok(self.ed)
        }
        async fn attested_clock(&self) -> Result<(u64, u64), LogError> {
            Ok((self.clock, 0))
        }
        async fn genesis_seed(&self, d: &[u8], _: &[u8]) -> Result<(), LogError> {
            *self.seeded.lock().unwrap() += 1;
            if let Some(c) = self.refuse {
                return Err(LogError::Enclave(LogOutcome::from_rc(c)));
            }
            assert_eq!(d.len(), GENESIS_WIRE_LEN);
            if self.silent {
                return Ok(());
            }
            self.head.lock().unwrap().on = true;
            self.head.lock().unwrap().chain_hash = [9; 32];
            Ok(())
        }
        async fn view_digest(&self) -> Result<[u8; 32], LogError> {
            Ok([8; 32])
        }
    }

    fn one(p: [u8; 32]) -> crate::gov_authority::GovAuthority {
        crate::gov_authority::GovAuthority::new(vec![p], 1).unwrap()
    }

    /// 2-of-3 roles: the genesis seeds only with two distinct roles' signatures.
    #[tokio::test]
    async fn genesis_needs_two_distinct_roles_of_three() {
        let ks: Vec<SigningKey> = (1..=3u8)
            .map(|i| SigningKey::from_bytes(&[i; 32]))
            .collect();
        let auth = crate::gov_authority::GovAuthority::new(
            ks.iter().map(|k| k.verifying_key().to_bytes()).collect(),
            2,
        )
        .unwrap();
        let dg = g().digest(&gen());
        let s = |i: usize| ks[i].sign(&dg).to_bytes().to_vec();
        let foreign = SigningKey::from_bytes(&[9; 32])
            .sign(&dg)
            .to_bytes()
            .to_vec();
        let d = g().wire().to_vec();
        for (what, sigs) in [
            ("one role", s(0)),
            ("the same role twice", [s(1), s(1)].concat()),
            ("one role + a foreign key", [s(2), foreign.clone()].concat()),
        ] {
            let n = node();
            assert!(seed(&n, &d, &sigs, &gen(), &auth).await.is_err(), "{what}");
            assert_eq!(
                *n.seeded.lock().unwrap(),
                0,
                "{what}: the enclave was asked"
            );
        }
        let n = node();
        seed(&n, &d, &[s(0), s(2)].concat(), &gen(), &auth)
            .await
            .expect("two distinct roles seed");
        assert_eq!(*n.seeded.lock().unwrap(), 1);
    }

    fn signed() -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        let sk = SigningKey::from_bytes(&[5; 32]);
        let sig = sk.sign(&g().digest(&gen())).to_bytes().to_vec();
        (g().wire().to_vec(), sig, sk.verifying_key().to_bytes())
    }

    #[tokio::test]
    async fn seeds_and_confirms_a_fresh_log() {
        let (d, s, p) = signed();
        let n = node();
        let r = seed(&n, &d, &s, &gen(), &one(p)).await.unwrap();
        assert_eq!(
            r,
            Seeded {
                chain_hash: [9; 32],
                view: [8; 32]
            }
        );
        assert_eq!(*n.seeded.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn every_precondition_refuses_before_the_enclave_is_asked() {
        let (d, s, p) = signed();
        type Case = (&'static str, Box<dyn Fn(&mut Node)>, Vec<u8>, [u8; 32]);
        let cases: Vec<Case> = vec![
            (
                "already on",
                Box::new(|n| n.head.lock().unwrap().on = true),
                s.clone(),
                p,
            ),
            (
                "fenced",
                Box::new(|n| n.head.lock().unwrap().fenced = true),
                s.clone(),
                p,
            ),
            (
                "other mrenclave",
                Box::new(|n| n.mr = [0xab; 32]),
                s.clone(),
                p,
            ),
            (
                "other roster",
                Box::new(|n| n.ed = Some([0xbc; 32])),
                s.clone(),
                p,
            ),
            ("no roster", Box::new(|n| n.ed = None), s.clone(), p),
            ("no clock", Box::new(|n| n.clock = 0), s.clone(), p),
            ("not the gov key", Box::new(|_| {}), s.clone(), [1; 32]),
            (
                "a bad signature",
                Box::new(|_| {}),
                {
                    let mut b = s.clone();
                    b[0] ^= 1;
                    b
                },
                p,
            ),
            ("no signature", Box::new(|_| {}), vec![], p),
        ];
        for (what, f, sigs, pk) in cases {
            let mut n = node();
            f(&mut n);
            assert!(
                seed(&n, &d, &sigs, &gen(), &one(pk)).await.is_err(),
                "{what}"
            );
            assert_eq!(
                *n.seeded.lock().unwrap(),
                0,
                "{what}: the enclave was asked"
            );
        }
        // an OK the head does not reflect is not a genesis
        let mut n = node();
        n.silent = true;
        let e = seed(&n, &d, &s, &gen(), &one(p)).await.unwrap_err();
        assert!(format!("{e:#}").contains("not a fresh log"), "{e:#}");
        // the enclave's own refusal is surfaced, never confirmed
        let mut n = node();
        n.refuse = Some(-165);
        let e = seed(&n, &d, &s, &gen(), &one(p)).await.unwrap_err();
        assert!(format!("{e:#}").contains("-165"), "{e:#}");
    }
}

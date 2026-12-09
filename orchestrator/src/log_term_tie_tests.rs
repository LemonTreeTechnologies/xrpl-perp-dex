//! Term tie at one seq: two members hold different uncertified batches at seq N from successive terms,
//! and the third member reaches N - 1 only later.
//!
//! The cluster here is three real followers ([`Follower`]), three real elections
//! ([`crate::log_election::Election`], real terms, real timeouts) and three model enclaves that keep the
//! enclave's rules (perp_log.cpp `perp_log_apply_batch`, Enclave.cpp `ecall_perp_log_apply` /
//! `ecall_perp_log_xfer_install`):
//! - a batch is authenticated by a member signature over its chain hash (BAD_SIG otherwise);
//! - seq <= head: ALREADY_APPLIED; seq != head + 1: GAP;
//! - T-ACK: a batch older than LAG on THIS enclave's clock is applied only with a quorum certificate
//!   (STALE otherwise), and is then never signed; a live batch is signed;
//! - a batch of a lower term than the head's: STALE_TERM; a batch that does not extend the head: fork,
//!   fence (DIVERGED);
//! - an install is forward only (fenced: seq >= fenced_at; else seq > head) and needs a quorum
//!   certificate;
//! - NACK / ABANDON (perp_log.cpp `perp_log_nack_verdict` / `perp_log_abandon_verdict` /
//!   `perp_log_install_verdict`): a member NACKs a batch only if it is not fenced, the batch is signed
//!   by a member, is NOT live on its clock, and its head is below the seq or at it on another chain, and
//!   it did not retire that batch itself; the NACK is recorded and that batch is never applied there
//!   again (REFUSED, never a fence). The holder retires its head batch only with NACKs over exactly
//!   that batch from n − t + 1 distinct OTHER members and only once the batch is not live on its own
//!   clock; it then fences, and an install takes it only to the batch's certified parent (N − 1 on the
//!   batch's prev chain) or a certified view above — never back to the retired batch.
//!
//! - #282 (W) the witnessed leader share: commit signs NO APPLIED share; the author's share is a COSIGN
//!   (`perp_log_cosign_verdict`), signed only over its own head batch (-257), only for a batch it built
//!   (-258), only against ANOTHER member's verified APPLIED share over the same batch and view (-259 for
//!   its own, BAD_SIG for none), and never over a head it PROMISED not to sign (-262: it reported MAY_SIGN
//!   0 for it, `head_report_may_sign`; gen15 G6: no live-window check at cosign). Every share it
//!   signs (live apply or cosign) is recorded SIGNED, and a holder never ABANDONs a head it signed
//!   (-261);
//! - #282 (b) the witnessed apply: a batch stale on this enclave's clock is applied and signed on ONE
//!   APPLIED share of ANOTHER member over it (-264 on its own, BAD_SIG on none), never with a
//!   certificate, never a batch it NACKed (-242), never outside the horizon (-260);
//! - #282 (H) the signing horizon after an enclave start: at or below `hi` the node signs, and applies
//!   live, only the pinned batch at `hi` (any batch at `hi` when free); anything else is -260, and a
//!   quorum certificate catches it up (applied, never signed).
//!
//! The clock is LIVE: every model enclave reads `Instant::now()`; nothing stalls or fixes it. The producer
//! step is the one `produce_tick` runs (O-a, then `Follower::prepare_build`, then commit and
//! `finish_own`), and the state transfer is the loop's (a repairable halt, an install, then
//! `store_installed`).
//!
//! The oracle counts every APPLIED signature any model enclave produced: at no seq may two different
//! batches each have a quorum of signers.

use super::*;
use crate::log_client::{rc, Applied, Head, LogOutcome};
use crate::log_election::{Election, ElectionCfg, Msg, TermStore};
use crate::log_follower::{BuildGate, FollowerCfg};
use crate::log_store::{decode_cert, encode_record, Cert, LogRecord, LogStore};
use crate::log_transport::{NackRequest, NackResponse};
use crate::log_wire::{parse_gossip, LogGossip};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// The enclave's live window, scaled down (PERP_LOG_LAG_SECS = 60 s on the real enclave).
const LAG: Duration = Duration::from_millis(1500);
const MEMBERS: [u8; 3] = [1, 2, 3];
const NON_MEMBER: u8 = 9;

fn sha(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().into()
}

fn pk(k: u8) -> [u8; 33] {
    let mut p = [0u8; 33];
    p[0] = 0x02;
    p[1] = k;
    p
}

/// A model signature: the "DER" is a keyed hash, the key the member index (every model enclave knows the
/// member set, as the real one knows the sealed signer list).
fn mac(k: u8, d: &[u8; 32]) -> Vec<u8> {
    let mut v = vec![0x30];
    v.extend(sha(&[b"sig", &[k], d]));
    v
}

fn sig_entry(k: u8, d: &[u8; 32]) -> Vec<u8> {
    let m = mac(k, d);
    let mut e = pk(k).to_vec();
    e.push(m.len() as u8);
    e.extend(m);
    e
}

fn verify_entry(pkey: &[u8], sig: &[u8], d: &[u8; 32]) -> Option<u8> {
    let k = *pkey.get(1)?;
    (MEMBERS.contains(&k) && pkey == pk(k) && sig == mac(k, d)).then_some(k)
}

/// The signers of a quorum bundle (`quorum_bundle::build` layout) whose signatures over `d` verify.
fn bundle_signers(b: &[u8], d: &[u8; 32]) -> HashSet<u8> {
    let mut out = HashSet::new();
    if b.len() < 8 {
        return out;
    }
    let n = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let mut off = 8;
    for _ in 0..n {
        let Some(pkey) = b.get(off..off + 33) else {
            break;
        };
        let Some(&len) = b.get(off + 33) else { break };
        let Some(sig) = b.get(off + 34..off + 34 + len as usize) else {
            break;
        };
        if let Some(k) = verify_entry(pkey, sig, d) {
            out.insert(k);
        }
        off += 34 + len as usize;
    }
    out
}

/// The member whose signature over `chain` a record's signature bundle carries: one raw entry
/// (`pk33 | len | DER`), or a quorum bundle as the producer stores it (the enclave reads a bundle).
fn batch_signer(sig_bundle: &[u8], chain: &[u8; 32]) -> Option<u8> {
    if let (Some(pkey), Some(&len)) = (sig_bundle.get(..33), sig_bundle.get(33)) {
        if let Some(sig) = sig_bundle.get(34..34 + len as usize) {
            if let Some(k) = verify_entry(pkey, sig, chain) {
                return Some(k);
            }
        }
    }
    bundle_signers(sig_bundle, chain).into_iter().min()
}

fn applied_digest(seq: u64, term: u64, chain: &[u8; 32], view: &[u8; 32]) -> [u8; 32] {
    sha(&[
        b"APPLIED",
        &seq.to_be_bytes(),
        &term.to_be_bytes(),
        chain,
        view,
    ])
}

fn view_of(chain: &[u8; 32]) -> [u8; 32] {
    sha(&[b"VIEW", chain])
}

/// A batch with the enclave's header layout: magic | seq @8 | t_batch @16 | prev chain @24 | quote hash
/// @56 | pin @88 | count @96 | term @100.
fn batch(seq: u64, t_ms: u64, prev: &[u8; 32], term: u64) -> Vec<u8> {
    let mut b = vec![0u8; 108];
    b[..8].copy_from_slice(b"PERPLOG1");
    b[8..16].copy_from_slice(&seq.to_be_bytes());
    b[16..24].copy_from_slice(&t_ms.to_be_bytes());
    b[24..56].copy_from_slice(prev);
    b[100..108].copy_from_slice(&term.to_be_bytes());
    b
}

fn record(signer: u8, b: Vec<u8>) -> LogRecord {
    let chain = sha(&[&b]);
    LogRecord {
        seq: u64::from_be_bytes(b[8..16].try_into().unwrap()),
        chain_hash: chain,
        market_id: 0,
        batch: b,
        quote_blob: vec![9; 40],
        side_blobs: vec![],
        sig_bundle: sig_entry(signer, &chain),
    }
}

/// seq -> chain -> the members that signed APPLIED for it
type Signers = HashMap<u64, HashMap<[u8; 32], HashSet<u8>>>;

/// (seq, chain) -> the members that signed a NACK for it
type Nacked = HashMap<(u64, [u8; 32]), HashSet<u8>>;

/// What every model enclave signed or certified: the oracle.
#[derive(Default)]
struct World {
    /// seq -> chain -> the members that signed APPLIED for it
    signed: Mutex<Signers>,
    /// seq -> the chains a quorum certificate was accepted for
    certified: Mutex<HashMap<u64, HashSet<[u8; 32]>>>,
    /// (seq, chain) -> the members that signed a NACK for it
    nacked: Mutex<Nacked>,
    /// the batches a holder retired by ABANDON
    abandoned: Mutex<HashSet<(u64, [u8; 32])>>,
}

impl World {
    fn signs(&self, k: u8, seq: u64, chain: [u8; 32]) {
        self.signed
            .lock()
            .unwrap()
            .entry(seq)
            .or_default()
            .entry(chain)
            .or_default()
            .insert(k);
    }

    /// The batches at `seq` that have a quorum (2 of 3) of APPLIED signers.
    fn quorate(&self, seq: u64) -> Vec<[u8; 32]> {
        self.signed
            .lock()
            .unwrap()
            .get(&seq)
            .map(|m| {
                m.iter()
                    .filter(|(_, s)| s.len() >= 2)
                    .map(|(c, _)| *c)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Never two certificates at one seq: neither two quorate batches nor two accepted certificates.
    fn check(&self) {
        let seqs: Vec<u64> = self.signed.lock().unwrap().keys().copied().collect();
        for s in seqs {
            let q = self.quorate(s);
            assert!(
                q.len() <= 1,
                "two batches with a quorum of signers at seq {s}"
            );
        }
        for (s, c) in self.certified.lock().unwrap().iter() {
            assert!(c.len() <= 1, "two certificates accepted at seq {s}");
        }
        // a retired batch is never certified, and no member signs APPLIED for a batch it NACKed
        for (s, c) in self.abandoned.lock().unwrap().iter() {
            assert!(
                !self.quorate(*s).contains(c),
                "a retired batch has a quorum of signers at seq {s}"
            );
            assert!(
                !self
                    .certified
                    .lock()
                    .unwrap()
                    .get(s)
                    .is_some_and(|x| x.contains(c)),
                "a retired batch was certified at seq {s}"
            );
        }
        let signed = self.signed.lock().unwrap();
        for ((s, c), who) in self.nacked.lock().unwrap().iter() {
            let signers = signed
                .get(s)
                .and_then(|m| m.get(c))
                .cloned()
                .unwrap_or_default();
            assert!(
                signers.is_disjoint(who),
                "a member signed APPLIED for a batch it NACKed at seq {s}"
            );
        }
    }
}

#[derive(Debug, Clone)]
struct St {
    seq: u64,
    term: u64,
    chain: [u8; 32],
    t_batch: u64,
    fenced: bool,
    fenced_at: u64,
    /// the refusal record: (seq, chain) -> (prev, abandoned); `false` = NACKed
    refusals: HashMap<(u64, [u8; 32]), ([u8; 32], bool)>,
    /// #282 the SIGNED records: every (seq, chain) this enclave signed an APPLIED share for
    signed: HashSet<(u64, [u8; 32])>,
    /// #282 the signing horizon of this start (None: no restart under test)
    horizon: Option<Horizon>,
    /// gen15 G6: the PROMISED records: every head this enclave reported MAY_SIGN 0 for (sealed with
    /// the report); it never cosigns one
    promised: HashSet<(u64, [u8; 32])>,
}

/// #282 (H): what a restarted node may sign (or apply live) at or below `hi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pin {
    /// no report at hi may sign there: any batch at hi
    Free,
    /// only this batch at hi
    One([u8; 32]),
    /// nothing at hi
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Horizon {
    hi: u64,
    pin: Pin,
}

impl Horizon {
    /// perp_log_horizon_allows: above hi, or at hi inside the pin.
    fn allows(&self, seq: u64, chain: &[u8; 32]) -> bool {
        seq > self.hi
            || (seq == self.hi
                && match self.pin {
                    Pin::Free => true,
                    Pin::One(c) => c == *chain,
                    Pin::Closed => false,
                })
    }
}

/// The model roster: one epoch and digest every member's enclave holds.
const ROSTER_EPOCH: u64 = 1;
const ROSTER_DIGEST: [u8; 32] = [0xee; 32];

fn account(k: u8) -> [u8; 20] {
    [k; 20]
}

fn nack_digest(seq: u64, chain: &[u8; 32], acct: &[u8; 20]) -> [u8; 32] {
    sha(&[
        b"PERPLOG1-NACK",
        &seq.to_be_bytes(),
        chain,
        acct,
        &ROSTER_EPOCH.to_be_bytes(),
        &ROSTER_DIGEST,
    ])
}

/// The 206-byte NACK: seq | chain | account | roster epoch | roster digest | signature entry, padded.
fn encode_nack(k: u8, seq: u64, chain: &[u8; 32]) -> Vec<u8> {
    let acct = account(k);
    let mut v = Vec::with_capacity(crate::log_client::NACK_LEN);
    v.extend_from_slice(&seq.to_be_bytes());
    v.extend_from_slice(chain);
    v.extend_from_slice(&acct);
    v.extend_from_slice(&ROSTER_EPOCH.to_be_bytes());
    v.extend_from_slice(&ROSTER_DIGEST);
    v.extend(sig_entry(k, &nack_digest(seq, chain, &acct)));
    v.resize(crate::log_client::NACK_LEN, 0);
    v
}

/// The member a NACK names and its signature verify for, with the (seq, chain) it is over.
fn verify_nack(b: &[u8]) -> Result<(u8, u64, [u8; 32], u64), i64> {
    if b.len() != crate::log_client::NACK_LEN {
        return Err(rc::BAD_INPUT);
    }
    let seq = u64::from_be_bytes(b[..8].try_into().unwrap());
    let chain: [u8; 32] = b[8..40].try_into().unwrap();
    let acct: [u8; 20] = b[40..60].try_into().unwrap();
    let epoch = u64::from_be_bytes(b[60..68].try_into().unwrap());
    if b[68..100] != ROSTER_DIGEST {
        return Err(rc::ABANDON_EPOCH);
    }
    let e = &b[100..];
    let len = e[33] as usize;
    let k = verify_entry(&e[..33], &e[34..34 + len], &nack_digest(seq, &chain, &acct))
        .ok_or(rc::BAD_SIG)?;
    if acct != account(k) {
        return Err(rc::ABANDON_NACK);
    }
    Ok((k, seq, chain, epoch))
}

/// One member's enclave (the rules in the module comment). Its clock is the live wall of the test.
struct Sim {
    me: u8,
    epoch: Instant,
    world: Arc<World>,
    st: Mutex<St>,
    /// ABANDON calls this enclave was handed
    abandon_calls: Mutex<u64>,
    /// How far this enclave's attested clock is behind the test's wall (ms): a lagging enclave clock.
    skew_ms: std::sync::atomic::AtomicU64,
    /// O-c receiver: the transfer header a put accepted, for the install.
    xfer_pending: Mutex<Option<crate::log_xfer::HeaderView>>,
    /// #282: cosign calls this enclave was handed, and how many signed a share.
    cosign_calls: std::sync::atomic::AtomicU64,
    cosign_ok: std::sync::atomic::AtomicU64,
    /// The RED baseline: the enclave's commit signs no share, and the host never calls cosign (the
    /// model answers as an enclave without the route: the call does not run).
    cosign_off: std::sync::atomic::AtomicBool,
    /// gen16 (D11.3): the enclave restarted and is amnesic until its head reaches this rejoin target: it
    /// NACKs nothing (-159, the A1-A3 exceptions are not modelled) and signs no share below the target.
    amnesic: Mutex<Option<u64>>,
}

impl Sim {
    fn new(me: u8, epoch: Instant, world: Arc<World>) -> Self {
        Self {
            me,
            epoch,
            world,
            st: Mutex::new(St {
                seq: 0,
                term: 0,
                chain: [0; 32],
                t_batch: 0,
                fenced: false,
                fenced_at: 0,
                refusals: HashMap::new(),
                signed: HashSet::new(),
                horizon: None,
                promised: HashSet::new(),
            }),
            abandon_calls: Mutex::new(0),
            skew_ms: std::sync::atomic::AtomicU64::new(0),
            xfer_pending: Mutex::new(None),
            cosign_calls: std::sync::atomic::AtomicU64::new(0),
            cosign_ok: std::sync::atomic::AtomicU64::new(0),
            cosign_off: std::sync::atomic::AtomicBool::new(false),
            amnesic: Mutex::new(None),
        }
    }

    /// gen16: the enclave restarted (sealed state kept) and rejoined: amnesic until its head reaches
    /// `target`, with this signing horizon.
    fn restart_amnesic(&self, target: u64, h: Horizon) {
        self.restart_with_horizon(h);
        *self.amnesic.lock().unwrap() = Some(target);
    }

    fn is_amnesic(&self) -> bool {
        self.amnesic.lock().unwrap().is_some()
    }

    /// #282: the enclave started again on its sealed state (head, refusal and SIGNED records kept)
    /// and rejoined with this horizon.
    fn restart_with_horizon(&self, h: Horizon) {
        self.st.lock().unwrap().horizon = Some(h);
    }

    /// #282 (W): the author's APPLIED share over its own head batch, against another member's share.
    fn cosign(&self, b: &[u8], auth: &[u8], share: &[u8]) -> Result<Vec<u8>, i64> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(rc::FENCED);
        }
        if b.len() < 108 {
            return Err(rc::MALFORMED);
        }
        let chain = sha(&[b]);
        let seq = u64::from_be_bytes(b[8..16].try_into().unwrap());
        let t = u64::from_be_bytes(b[16..24].try_into().unwrap());
        let term = u64::from_be_bytes(b[100..108].try_into().unwrap());
        if seq != st.seq || chain != st.chain {
            return Err(rc::COSIGN_NOT_HEAD);
        }
        match batch_signer(auth, &chain) {
            Some(k) if k == self.me => {}
            Some(_) => return Err(rc::COSIGN_NOT_OWN),
            None => return Err(rc::BAD_SIG),
        }
        // gen15 G6: a head this enclave promised never to sign (a MAY_SIGN 0 report), before the share
        if st.promised.contains(&(seq, chain)) {
            return Err(rc::COSIGN_STALE);
        }
        let (Some(pkey), Some(&len)) = (share.get(..33), share.get(33)) else {
            return Err(rc::MALFORMED);
        };
        let Some(sig) = share.get(34..34 + len as usize) else {
            return Err(rc::MALFORMED);
        };
        let v = view_of(&chain);
        let d = applied_digest(seq, term, &chain, &v);
        match verify_entry(pkey, sig, &d) {
            Some(k) if k == self.me => return Err(rc::COSIGN_SELF),
            Some(_) => {}
            None => return Err(rc::BAD_SIG),
        }
        if st.horizon.is_some_and(|h| !h.allows(seq, &chain)) {
            return Err(rc::HORIZON);
        }
        let _ = t; // gen15 G6: no live-window check here; the promise refuses
        st.signed.insert((seq, chain));
        self.world.signs(self.me, seq, chain);
        Ok(sig_entry(self.me, &d))
    }

    /// D11.3 / #282 / gen15 G6: this enclave's head report's MAY_SIGN. 1 when it signed its head or the
    /// head is still live on its clock; else 0, and the report first records (seals) the PROMISE never
    /// to cosign that head. A fenced enclave answers no report.
    pub(super) fn head_report_may_sign(&self) -> Result<u8, i64> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(rc::FENCED);
        }
        let head = (st.seq, st.chain);
        if st.signed.contains(&head) {
            return Ok(1);
        }
        if st.seq == 0 {
            return Ok(0);
        }
        if self.live(st.t_batch) {
            return Ok(1);
        }
        // as the enclave: a promise only over a head with no record (a NACKED / ABANDONED head is never
        // signed anyway)
        if !st.refusals.contains_key(&head) {
            st.promised.insert(head);
        }
        Ok(0)
    }

    fn live(&self, t_batch: u64) -> bool {
        let lag = u64::try_from(LAG.as_millis()).unwrap();
        self.now_ms().saturating_sub(t_batch) <= lag
    }

    /// The member's NACK over a batch (the rules in the module comment).
    fn nack(&self, b: &[u8], sig_bundle: &[u8]) -> Result<Vec<u8>, i64> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(rc::FENCED);
        }
        if self.is_amnesic() {
            return Err(rc::AMNESIC);
        }
        if b.len() < 108 {
            return Err(rc::MALFORMED);
        }
        let chain = sha(&[b]);
        if batch_signer(sig_bundle, &chain).is_none() {
            return Err(rc::BAD_SIG);
        }
        let seq = u64::from_be_bytes(b[8..16].try_into().unwrap());
        let t = u64::from_be_bytes(b[16..24].try_into().unwrap());
        let prev: [u8; 32] = b[24..56].try_into().unwrap();
        if self.live(t) {
            return Err(rc::NACK_LIVE);
        }
        if st.seq > seq || (st.seq == seq && st.chain == chain) {
            return Err(rc::NACK_HEAD);
        }
        if st.refusals.get(&(seq, chain)).is_some_and(|(_, ab)| *ab) {
            return Err(rc::NACK_SIGNED);
        }
        st.refusals.insert((seq, chain), (prev, false));
        self.world
            .nacked
            .lock()
            .unwrap()
            .entry((seq, chain))
            .or_default()
            .insert(self.me);
        Ok(encode_nack(self.me, seq, &chain))
    }

    /// The holder retires its head batch with the members' NACKs (the rules in the module comment).
    fn abandon(&self, b: &[u8], nacks: &[u8]) -> Result<(), i64> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(rc::FENCED);
        }
        if b.len() < 108 || nacks.len() % crate::log_client::NACK_LEN != 0 {
            return Err(rc::BAD_INPUT);
        }
        let chain = sha(&[b]);
        let seq = u64::from_be_bytes(b[8..16].try_into().unwrap());
        let t = u64::from_be_bytes(b[16..24].try_into().unwrap());
        let prev: [u8; 32] = b[24..56].try_into().unwrap();
        if seq != st.seq || chain != st.chain {
            return Err(rc::ABANDON_NOT_HEAD);
        }
        if st.signed.contains(&(seq, chain)) {
            return Err(rc::ABANDON_SIGNED);
        }
        if self.live(t) {
            return Err(rc::ABANDON_LIVE);
        }
        let mut seen = HashSet::new();
        for k in nacks.chunks(crate::log_client::NACK_LEN) {
            let (who, s, c, epoch) = verify_nack(k)?;
            if s != seq || c != chain {
                return Err(rc::ABANDON_NACK);
            }
            if epoch != ROSTER_EPOCH {
                return Err(rc::ABANDON_EPOCH);
            }
            if who == self.me || !seen.insert(who) {
                return Err(rc::ABANDON_DUP);
            }
        }
        // n − t + 1 = 3 − 2 + 1
        if seen.len() < 2 {
            return Err(rc::ABANDON_SHORT);
        }
        st.refusals.insert((seq, chain), (prev, true));
        st.fenced = true;
        st.fenced_at = seq;
        self.world.abandoned.lock().unwrap().insert((seq, chain));
        Ok(())
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis())
            .unwrap_or(u64::MAX)
            .saturating_sub(self.skew_ms.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn st(&self) -> St {
        self.st.lock().unwrap().clone()
    }

    /// The leader's begin..commit: a batch over this enclave's head, signed by its author and applied,
    /// with NO APPLIED share (#282: the author's share is a cosign).
    fn commit(&self, term: u64) -> Result<(LogRecord, Applied), i64> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(rc::FENCED);
        }
        if term < st.term {
            return Err(rc::STALE_TERM);
        }
        let seq = st.seq + 1;
        let t = self.now_ms();
        let r = record(self.me, batch(seq, t, &st.chain, term));
        st.seq = seq;
        st.term = term;
        st.chain = r.chain_hash;
        st.t_batch = t;
        let v = view_of(&r.chain_hash);
        Ok((
            r,
            Applied {
                share: vec![],
                view: Some(v),
            },
        ))
    }

    /// O-c: install a certified state (forward only).
    fn install(
        &self,
        seq: u64,
        term: u64,
        chain: [u8; 32],
        view: [u8; 32],
        cert: &[u8],
    ) -> Result<(), i64> {
        let mut st = self.st.lock().unwrap();
        // the ABANDONED record naming the fenced head: back by exactly one seq, to its certified
        // parent; never the retired batch again
        let ab = st
            .refusals
            .get(&(st.seq, st.chain))
            .filter(|(_, ab)| *ab && st.fenced)
            .map(|(prev, _)| *prev);
        if let Some(prev) = ab {
            let Some(parent) = st.seq.checked_sub(1) else {
                return Err(rc::XFER_BACKWARD);
            };
            if seq < parent {
                return Err(rc::XFER_BACKWARD);
            }
            if (seq == parent && chain != prev) || (seq == st.seq && chain == st.chain) {
                return Err(rc::INSTALL_PARENT);
            }
        } else {
            let forward = if st.fenced {
                seq >= st.fenced_at
            } else {
                seq > st.seq
            };
            if seq < st.seq || !forward {
                return Err(rc::XFER_BACKWARD);
            }
        }
        if view != view_of(&chain)
            || bundle_signers(cert, &applied_digest(seq, term, &chain, &view)).len() < 2
        {
            return Err(rc::XFER_CERT);
        }
        let refusals = std::mem::take(&mut st.refusals);
        let signed = std::mem::take(&mut st.signed);
        let promised = std::mem::take(&mut st.promised);
        *st = St {
            seq,
            term,
            chain,
            t_batch: st.t_batch,
            fenced: false,
            fenced_at: 0,
            refusals,
            signed,
            horizon: st.horizon,
            promised,
        };
        Ok(())
    }
}

fn err(c: i64) -> LogError {
    LogError::Enclave(LogOutcome::from_rc(c))
}

#[async_trait]
impl Enclave for Sim {
    async fn head(&self) -> Result<Head, LogError> {
        let s = self.st();
        Ok(Head {
            seq: s.seq,
            t_batch: s.t_batch,
            chain_hash: s.chain,
            term: s.term,
            fenced: s.fenced,
            on: true,
        })
    }

    async fn view(&self) -> Result<crate::log_client::View, LogError> {
        let s = self.st();
        Ok(crate::log_client::View {
            seq: s.seq,
            chain_hash: s.chain,
            digest: view_of(&s.chain),
        })
    }

    async fn apply(&self, i: &ApplyInput<'_>) -> Result<Applied, LogError> {
        let mut st = self.st.lock().unwrap();
        if st.fenced {
            return Err(err(rc::FENCED));
        }
        let b = i.batch;
        if b.len() < 108 {
            return Err(err(rc::MALFORMED));
        }
        let chain = sha(&[b]);
        if batch_signer(i.sig_bundle, &chain).is_none() {
            return Err(err(rc::BAD_SIG));
        }
        let seq = u64::from_be_bytes(b[8..16].try_into().unwrap());
        let t = u64::from_be_bytes(b[16..24].try_into().unwrap());
        let prev: [u8; 32] = b[24..56].try_into().unwrap();
        let term = u64::from_be_bytes(b[100..108].try_into().unwrap());
        if seq <= st.seq {
            return Err(err(rc::ALREADY_APPLIED));
        }
        if seq != st.seq + 1 {
            return Err(err(rc::GAP));
        }
        if st.refusals.contains_key(&(seq, chain)) {
            return Err(err(rc::LOG_REFUSED));
        }
        let lag = u64::try_from(LAG.as_millis()).unwrap();
        // #282 (H): a batch the horizon refuses is applied only with a certificate, never signed
        let live = self.now_ms().saturating_sub(t) <= lag;
        let in_horizon = st.horizon.is_none_or(|h| h.allows(seq, &chain));
        if live && !in_horizon && i.cert_view.is_none() {
            return Err(err(rc::HORIZON));
        }
        // #282 (b) the witnessed apply: a stale batch on ONE other member's share over it
        if i.witness.is_some() && !i.cert_bundle.is_empty() {
            return Err(err(rc::BAD_INPUT));
        }
        let mut witnessed = false;
        if let (false, Some(w)) = (live, i.witness) {
            let Some(cv) = i.cert_view else {
                return Err(err(rc::BAD_INPUT));
            };
            let (Some(pkey), Some(&len)) = (w.get(..33), w.get(33)) else {
                return Err(err(rc::MALFORMED));
            };
            let Some(sig) = w.get(34..34 + len as usize) else {
                return Err(err(rc::MALFORMED));
            };
            match verify_entry(pkey, sig, &applied_digest(seq, term, &chain, cv)) {
                Some(k) if k == self.me => return Err(err(rc::WITNESS_SELF)),
                Some(_) => {}
                None => return Err(err(rc::BAD_SIG)),
            }
            if !in_horizon {
                return Err(err(rc::HORIZON));
            }
            witnessed = true;
        }
        let live = (live && in_horizon) || witnessed;
        if !live {
            let Some(cv) = i.cert_view else {
                return Err(err(rc::STALE));
            };
            if bundle_signers(i.cert_bundle, &applied_digest(seq, term, &chain, cv)).len() < 2 {
                return Err(err(rc::STALE));
            }
            self.world
                .certified
                .lock()
                .unwrap()
                .entry(seq)
                .or_default()
                .insert(chain);
        }
        if term < st.term {
            return Err(err(rc::STALE_TERM));
        }
        if prev != st.chain {
            st.fenced_at = st.seq;
            st.fenced = true;
            return Err(err(rc::DIVERGED));
        }
        st.seq = seq;
        st.term = term;
        st.chain = chain;
        st.t_batch = t;
        let v = view_of(&chain);
        if (!live || witnessed) && i.cert_view != Some(&v) {
            st.fenced_at = st.seq;
            st.fenced = true;
            return Err(err(rc::DIVERGED));
        }
        // gen16 (D11.3): an amnesic enclave signs no share until the apply that reaches its target
        let mut amnesic = self.amnesic.lock().unwrap();
        if amnesic.is_some_and(|t| seq >= t) {
            *amnesic = None;
        }
        let signs = amnesic.is_none();
        drop(amnesic);
        let share = if live && signs {
            st.signed.insert((seq, chain));
            self.world.signs(self.me, seq, chain);
            sig_entry(self.me, &applied_digest(seq, term, &chain, &v))
        } else {
            vec![]
        };
        Ok(Applied {
            share,
            view: Some(v),
        })
    }

    async fn check_applied(
        &self,
        seq: u64,
        term: u64,
        chain: &[u8; 32],
        view: &[u8; 32],
        bundle: &[u8],
        quorum: bool,
    ) -> Result<(), LogError> {
        let need = if quorum { 2 } else { 1 };
        if bundle_signers(bundle, &applied_digest(seq, term, chain, view)).len() < need {
            return Err(err(rc::BAD_SIG));
        }
        if quorum {
            self.world
                .certified
                .lock()
                .unwrap()
                .entry(seq)
                .or_default()
                .insert(*chain);
        }
        Ok(())
    }

    async fn abandon(&self, batch: &[u8], nacks: &[u8]) -> Result<(), LogError> {
        *self.abandon_calls.lock().unwrap() += 1;
        Sim::abandon(self, batch, nacks).map_err(err)
    }

    async fn cosign(&self, batch: &[u8], auth: &[u8], share: &[u8]) -> Result<Vec<u8>, LogError> {
        use std::sync::atomic::Ordering;
        if self.cosign_off.load(Ordering::SeqCst) {
            return Err(LogError::Enclave(LogOutcome::NotRun));
        }
        self.cosign_calls.fetch_add(1, Ordering::SeqCst);
        let r = Sim::cosign(self, batch, auth, share).map_err(err);
        if r.is_ok() {
            self.cosign_ok.fetch_add(1, Ordering::SeqCst);
        }
        r
    }
}

/// The members' network: record and certificate fetches read the peer's store directory (as the
/// transport serves them), gossip goes on a bus the test delivers. A node that is down neither fetches
/// nor is fetched from, and what it publishes is lost.
struct Shared {
    ids: Vec<PeerId>,
    dirs: Vec<PathBuf>,
    up: Mutex<Vec<bool>>,
    bus: Mutex<Vec<(usize, LogGossip)>>,
    /// Drop what this node publishes (its gossip is lost; it can still be fetched from).
    mute: Mutex<Vec<bool>>,
    /// Every member's enclave, for the NACK requests its p2p task answers (a frozen follower's
    /// enclave still answers: the NACK server is not the follower).
    encs: Vec<Arc<Sim>>,
    /// Members whose NACK server is off (an orchestrator before NACKs).
    no_nack: Mutex<Vec<bool>>,
    /// NACK requests sent (by anyone).
    nack_asks: Mutex<u64>,
    /// #282 (b) each member's witness book, as its NACK server reads it.
    books: Vec<crate::log_follower::WitnessBook>,
}

struct SimNet {
    me: usize,
    sh: Arc<Shared>,
}

#[async_trait]
impl Net for SimNet {
    async fn fetch(&self, kind: FetchKind, seq: u64, peer: PeerId) -> Result<Option<Vec<u8>>> {
        let Some(j) = self.sh.ids.iter().position(|p| *p == peer) else {
            bail!("not a member");
        };
        let up = self.sh.up.lock().unwrap().clone();
        if !up[self.me] || !up[j] {
            bail!("unreachable");
        }
        Ok(crate::log_transport::served(&self.sh.dirs[j], kind, seq))
    }
    async fn publish(&self, out: Outgoing) {
        let up = self.sh.up.lock().unwrap()[self.me];
        let mute = self.sh.mute.lock().unwrap()[self.me];
        if up && !mute {
            self.sh
                .bus
                .lock()
                .unwrap()
                .push((self.me, out.gossip().clone()));
        }
    }
    async fn nack(&self, peer: PeerId, req: NackRequest) -> Result<NackResponse> {
        let Some(j) = self.sh.ids.iter().position(|p| *p == peer) else {
            bail!("not a member");
        };
        *self.sh.nack_asks.lock().unwrap() += 1;
        let up = self.sh.up.lock().unwrap().clone();
        if !up[self.me] || !up[j] || self.sh.no_nack.lock().unwrap()[j] {
            bail!("unreachable");
        }
        // the member's NACK server, as `serve_nacks`: declined over a batch it holds a witness for
        if self.sh.books[j].declines_nack(&req.batch) {
            return Ok(NackResponse::None);
        }
        Ok(match self.sh.encs[j].nack(&req.batch, &req.sig_bundle) {
            Ok(b) => NackResponse::Nack(b),
            Err(c) => NackResponse::Refused(c),
        })
    }
}

#[derive(Clone, Default)]
struct MemTerm(Arc<Mutex<(u64, Option<PeerId>)>>);
impl TermStore for MemTerm {
    fn load(&self) -> Result<(u64, Option<PeerId>)> {
        Ok(*self.0.lock().unwrap())
    }
    fn save(&mut self, t: u64, v: Option<PeerId>) -> Result<()> {
        *self.0.lock().unwrap() = (t, v);
        Ok(())
    }
}

struct Node {
    f: Follower,
    el: Election,
    enc: Arc<Sim>,
    net: SimNet,
    /// The election input "may stand" (the loop's ElectState) besides not being halted.
    eligible: bool,
    /// A slow disk: the follower does not step (gossip is still received).
    frozen: bool,
    last_batch: Option<Instant>,
    alarms: Vec<Alarm>,
    /// every seq this node committed as the leader, with its term
    built: Vec<(u64, u64)>,
}

/// After `node` commits `seq`: cut it off from everyone, or make it resign with its gossip of that
/// batch lost and the next leader's follower slow (the live 2729 shape).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Cut {
    Partition,
    Resign,
}

struct Cluster {
    nodes: Vec<Node>,
    sh: Arc<Shared>,
    world: Arc<World>,
    cut: Option<(usize, u64, Cut)>,
    /// no producer builds (to let the cluster settle before comparing heads)
    quiet: bool,
    /// the loop as it was before NACK / ABANDON (the RED baseline): no node retires its head batch
    no_abandon: bool,
    /// gen16: an amnesic member re-runs its rejoin this often (the orchestrator's re-rejoin cadence,
    /// scaled down): every other member answers a head report over its own head (log_node's
    /// `head_report_after_cosigns`, with that member's cosign book)
    rejoin_every: Duration,
    last_rejoin: Vec<Option<Instant>>,
    /// rejoin rounds each node ran while amnesic
    rejoins: Vec<u64>,
    /// a node that ever yielded leadership over its own head batch (Follower::yields_leadership)
    yielded: Vec<bool>,
    /// the most consecutive short NACK rounds each node reached
    max_short: Vec<u32>,
    _dirs: Vec<tempfile::TempDir>,
}

impl Cluster {
    fn new() -> Self {
        let epoch = Instant::now();
        let world = Arc::new(World::default());
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let encs: Vec<Arc<Sim>> = (0..3)
            .map(|i| Arc::new(Sim::new(MEMBERS[i], epoch, world.clone())))
            .collect();
        let sh = Arc::new(Shared {
            ids: ids.clone(),
            dirs: dirs.iter().map(|d| d.path().to_path_buf()).collect(),
            up: Mutex::new(vec![true; 3]),
            bus: Mutex::new(vec![]),
            mute: Mutex::new(vec![false; 3]),
            encs: encs.clone(),
            no_nack: Mutex::new(vec![false; 3]),
            nack_asks: Mutex::new(0),
            books: (0..3)
                .map(|_| crate::log_follower::WitnessBook::default())
                .collect(),
        });
        let now = Instant::now();
        let nodes = (0..3)
            .map(|i| {
                let cfg = FollowerCfg {
                    stale_alarm_after: Duration::from_millis(500),
                    cert_sweep: Duration::from_millis(100),
                    peer_backoff: Duration::from_millis(100),
                    peer_backoff_max: Duration::from_millis(400),
                    idle_probe: Duration::from_millis(50),
                    // twice the live window, as on the real cluster (2 × 60 s)
                    abandon_after: 2 * LAG,
                    abandon_retry: Duration::from_millis(200),
                    ..FollowerCfg::default()
                };
                let peers: Vec<PeerId> = ids.iter().copied().filter(|p| *p != ids[i]).collect();
                let mut ec = ElectionCfg::new(ids[i], ids.clone(), i as u32);
                ec.beat_every = Duration::from_millis(40);
                ec.timeout = Duration::from_millis(300);
                ec.stagger = Duration::from_millis(150);
                ec.jitter = Duration::ZERO;
                let mut f = Follower::new(cfg, peers, LogStore::open(dirs[i].path()).unwrap());
                f.set_witness_book(sh.books[i].clone());
                // as main.rs: this member's key from its signer
                f.set_own_key(pk(MEMBERS[i]));
                Node {
                    f,
                    el: Election::new(ec, Box::new(MemTerm::default()), 0, now).unwrap(),
                    enc: encs[i].clone(),
                    net: SimNet {
                        me: i,
                        sh: sh.clone(),
                    },
                    eligible: true,
                    frozen: false,
                    last_batch: None,
                    alarms: vec![],
                    built: vec![],
                }
            })
            .collect();
        Self {
            nodes,
            sh,
            world,
            cut: None,
            quiet: false,
            no_abandon: false,
            rejoin_every: Duration::from_millis(300),
            last_rejoin: vec![None; 3],
            rejoins: vec![0; 3],
            yielded: vec![false; 3],
            max_short: vec![0; 3],
            _dirs: dirs,
        }
    }

    fn up(&self, i: usize) -> bool {
        self.sh.up.lock().unwrap()[i]
    }

    fn set_up(&self, i: usize, v: bool) {
        self.sh.up.lock().unwrap()[i] = v;
    }

    fn head(&self, i: usize) -> St {
        self.nodes[i].enc.st()
    }

    fn leader(&self) -> Option<usize> {
        let now = Instant::now();
        (0..3).find(|&i| self.up(i) && self.nodes[i].el.producing(now))
    }

    fn elect(&mut self) {
        let now = Instant::now();
        let mut q: Vec<(usize, Msg)> = vec![];
        for i in 0..3 {
            if !self.up(i) {
                continue;
            }
            let n = &mut self.nodes[i];
            let h = n.enc.st();
            n.el.observe_term(h.term, now);
            let el = n.eligible && n.f.may_stand() && !h.fenced && !n.enc.is_amnesic();
            q.extend(
                n.el.tick(now, (h.term, h.seq), el)
                    .into_iter()
                    .map(|m| (i, m)),
            );
        }
        let mut guard = 0;
        while !q.is_empty() {
            guard += 1;
            assert!(guard < 1000, "election message storm");
            for (from, m) in std::mem::take(&mut q) {
                for j in 0..3 {
                    if j == from || !self.up(j) || !self.up(from) {
                        continue;
                    }
                    let from_id = self.sh.ids[from];
                    let n = &mut self.nodes[j];
                    let h = n.enc.st();
                    let el = n.eligible && n.f.may_stand() && !h.fenced && !n.enc.is_amnesic();
                    q.extend(
                        n.el.on_msg(from_id, m.clone(), (h.term, h.seq), el, now)
                            .into_iter()
                            .map(|o| (j, o)),
                    );
                }
            }
        }
    }

    /// The producer step of `produce_tick`: O-a, the build gate, then commit and `finish_own`.
    async fn produce(&mut self, i: usize) {
        let now = Instant::now();
        let n = &mut self.nodes[i];
        if !n.el.producing(now) || n.f.halted().is_some() || self.quiet {
            return;
        }
        if n.f.store().last_seq().is_some_and(|s| !n.f.has_cert(s)) {
            return; // O-a
        }
        if n.last_batch
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(40))
        {
            return;
        }
        let term = n.el.term();
        match n.f.prepare_build(&*n.enc, &n.net, term, now).await {
            BuildGate::Go => {}
            BuildGate::Adopted { .. } | BuildGate::Hold(_) => return,
        }
        let Ok((rec, applied)) = n.enc.commit(term) else {
            return;
        };
        let seq = rec.seq;
        n.last_batch = Some(now);
        n.built.push((seq, term));
        let _ = n.f.finish_own(&*n.enc, &n.net, rec, applied).await;
        if let Some((who, at, how)) = self.cut {
            if who == i && at == seq {
                self.cut = None;
                // what it published about this batch is lost
                self.sh.bus.lock().unwrap().retain(|(f, _)| *f != i);
                match how {
                    Cut::Partition => self.set_up(i, false),
                    Cut::Resign => {
                        self.nodes[i].eligible = false;
                        self.sh.mute.lock().unwrap()[i] = true;
                        // the next leader's disk is slow: its follower does not look at seq N
                        for j in 0..3 {
                            if j != i {
                                self.nodes[j].frozen = true;
                            }
                        }
                    }
                }
            }
        }
    }

    /// O-c, as the loop runs it: a repairable halt takes the certified state from a member (the
    /// producing leader last), then `store_installed` restarts the store there.
    async fn transfer(&mut self, i: usize) {
        let n = &self.nodes[i];
        if !n.f.halt_is_repairable() {
            return;
        }
        let leader = self.leader();
        let mut order: Vec<usize> = (0..3).filter(|&j| j != i && self.up(j)).collect();
        order.sort_by_key(|&j| Some(j) == leader);
        for j in order {
            let h = self.head(j);
            let Some(body) = crate::log_transport::served(&self.sh.dirs[j], FetchKind::Cert, h.seq)
            else {
                continue;
            };
            let Ok(cert) = decode_cert(&body, h.seq) else {
                continue;
            };
            if self.nodes[i]
                .enc
                .install(h.seq, h.term, h.chain, cert.view, &cert.bundle)
                .is_err()
            {
                continue;
            }
            let inst = crate::log_xfer::Installed {
                peer: self.sh.ids[j],
                seq: h.seq,
                term: h.term,
                chain_hash: h.chain,
                cert,
            };
            let peers: Vec<PeerId> = (0..3).filter(|&q| q != i).map(|q| self.sh.ids[q]).collect();
            let n = &mut self.nodes[i];
            store_installed(&mut n.f, &n.net, &peers, &inst)
                .await
                .expect("the installed record is served");
            return;
        }
    }

    async fn follow(&mut self, i: usize) {
        let now = Instant::now();
        let producing = self.nodes[i].el.producing(now);
        let n = &mut self.nodes[i];
        if n.frozen {
            return;
        }
        n.f.set_leading(producing);
        n.f.set_term(n.el.term());
        for _ in 0..4 {
            if !matches!(
                n.f.step(&*n.enc, &n.net, Instant::now()).await,
                Step::Applied { .. }
            ) {
                break;
            }
        }
        n.f.sweep_certs(&*n.enc, &n.net, Instant::now()).await;
        // the loop's tick: an own head batch uncertified past twice the live window is retired
        if n.f.halted().is_none() && !self.no_abandon {
            n.f.try_abandon(&*n.enc, &n.net, Instant::now()).await;
        }
        if n.f.halted().is_some() {
            self.transfer(i).await;
        }
    }

    async fn deliver(&mut self) {
        let now = Instant::now();
        let mut guard = 0;
        loop {
            let msgs = std::mem::take(&mut *self.sh.bus.lock().unwrap());
            if msgs.is_empty() {
                break;
            }
            guard += 1;
            assert!(guard < 100, "gossip storm");
            for (from, g) in msgs {
                if !self.up(from) {
                    continue;
                }
                let Ok(parsed) = parse_gossip(&serde_json::to_vec(&g).unwrap()) else {
                    continue;
                };
                for j in 0..3 {
                    if j == from || !self.up(j) {
                        continue;
                    }
                    let n = &mut self.nodes[j];
                    if let Parsed::ShareRequest(seq) = parsed {
                        if let Some(o) = n.f.share_to_resend(seq, now) {
                            n.net.publish(o).await;
                        }
                        continue;
                    }
                    n.f.on_inbound(
                        &*n.enc,
                        LogInbound {
                            author: self.sh.ids[from],
                            msg: parsed.clone(),
                        },
                    )
                    .await;
                    // as the loop does after a checked share: the author cosigns on its witness
                    n.f.cosign_pending(&*n.enc, &n.net, now).await;
                }
            }
        }
    }

    /// gen16: every amnesic node that is up runs its rejoin at the cadence: each other member that is up
    /// answers a head report (a stale head it did not sign is reported MAY_SIGN 0 and promised).
    async fn rejoin_amnesic(&mut self) {
        let now = Instant::now();
        for i in 0..3 {
            if !self.up(i) || !self.nodes[i].enc.is_amnesic() {
                continue;
            }
            if self.last_rejoin[i]
                .is_some_and(|t| now.saturating_duration_since(t) < self.rejoin_every)
            {
                continue;
            }
            self.last_rejoin[i] = Some(now);
            self.rejoins[i] += 1;
            for j in 0..3 {
                if j == i || !self.up(j) {
                    continue;
                }
                let book = self.nodes[j].f.cosign_book();
                let _ = crate::log_node::head_report_after_cosigns(
                    &*self.nodes[j].enc,
                    &book,
                    &[0; 32],
                )
                .await;
            }
        }
    }

    async fn round(&mut self) {
        self.rejoin_amnesic().await;
        self.elect();
        for i in 0..3 {
            if self.up(i) {
                self.produce(i).await;
            }
        }
        self.deliver().await;
        for i in 0..3 {
            if self.up(i) {
                self.follow(i).await;
            }
        }
        self.deliver().await;
        for i in 0..3 {
            let a = self.nodes[i].f.take_alarms();
            self.nodes[i].alarms.extend(a);
            self.yielded[i] |= self.nodes[i].f.yields_leadership();
            self.max_short[i] =
                self.max_short[i].max(self.nodes[i].f.abandon_status().short_rounds);
        }
        self.world.check();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    /// Run rounds until `done` or `limit` passes; whether `done` was reached.
    async fn run_until(&mut self, limit: Duration, done: impl Fn(&Cluster) -> bool) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            self.round().await;
            if done(self) {
                return true;
            }
        }
        false
    }

    /// Every node's head, leadership, halt, stored tail and recent alarms (for a failure message).
    fn diag(&self) -> String {
        let now = Instant::now();
        (0..3)
            .map(|i| {
                let n = &self.nodes[i];
                let h = n.enc.st();
                let last = n.f.store().last_seq();
                format!(
                    "\n node {i}: up {} seq {} term {} chain {} fenced {}; el term {} producing {}; halted {:?}; stored {:?} cert {}; frozen {} eligible {}; built {:?}; alarms {:?}",
                    self.up(i), h.seq, h.term, hex::encode(&h.chain[..4]), h.fenced, n.el.term(), n.el.producing(now),
                    n.f.halted(), last, last.is_some_and(|s| n.f.has_cert(s)), n.frozen, n.eligible, n.built, n.alarms
                )
            })
            .collect()
    }

    /// Every node that stores a certificate at `seq` stores it beside THE quorate batch (the oracle's
    /// one batch with a quorum of APPLIED signers), never beside another batch.
    fn certs_are_the_quorate_batch(&self, seq: u64, ctx: &str) {
        let q = self.world.quorate(seq);
        for i in 0..3 {
            if self.cert_at(i, seq).is_some() {
                assert_eq!(
                    vec![self.chain_at(i, seq).unwrap()],
                    q,
                    "{ctx}: node {i} stores a certificate at {seq} beside the quorate batch"
                );
            }
        }
    }

    /// #282: the shares the model enclaves signed by a cosign (the suites below are not vacuous about
    /// the witnessed leader share only if this is non-zero).
    fn cosigned(&self) -> u64 {
        (0..3)
            .map(|i| {
                self.nodes[i]
                    .enc
                    .cosign_ok
                    .load(std::sync::atomic::Ordering::SeqCst)
            })
            .sum()
    }

    fn cert_at(&self, i: usize, seq: u64) -> Option<Cert> {
        self.nodes[i].f.store().get_cert(seq).ok().flatten()
    }

    fn chain_at(&self, i: usize, seq: u64) -> Option<[u8; 32]> {
        self.nodes[i]
            .f
            .store()
            .get(seq)
            .ok()
            .flatten()
            .map(|r| r.chain_hash)
    }
}

/// Phase 1 of both shapes: node 0 (A) leads term T; C (node 2) is frozen at c0; A builds c0 + 1 = N - 1,
/// which B (node 1) applies and certifies; then A builds N and is cut as `how` says. Returns N.
///
/// C is frozen only at a round boundary where all three members hold the SAME certified head c0: A and
/// B are then exactly at c0 too, so A's next batch is c0 + 1 = N - 1. (Freezing C while A and B were
/// already past it would make N - 1 a batch C never saw and leave B at N.)
async fn the_live_shape(c: &mut Cluster, how: Cut) -> u64 {
    // deterministic: only A may lead until it has built N (no election race over the first leader)
    c.nodes[1].eligible = false;
    c.nodes[2].eligible = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
            let h = c.head(0);
            c.leader() == Some(0)
                && h.seq >= 2
                && (0..3).all(|i| {
                    c.head(i).seq == h.seq
                        && c.head(i).chain == h.chain
                        && c.cert_at(i, h.seq).is_some()
                })
        })
        .await,
        "A leads and every member is at one certified head, seq 2 or past it: {}",
        c.diag()
    );
    c.nodes[2].frozen = true;
    let c0 = c.head(2).seq;
    let n = c0 + 2;
    c.cut = Some((0, n, how));
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(0).seq == n)
            .await,
        "A builds N: {}",
        c.diag()
    );
    c.nodes[1].eligible = true;
    c.nodes[2].eligible = true;
    assert_eq!(c.head(1).seq, n - 1, "B is at N - 1: {}", c.diag());
    assert!(c.cert_at(1, n - 1).is_some(), "N - 1 is certified");
    assert_eq!(c.head(2).seq, c0, "C is behind at N - 2");
    assert!(c.cert_at(0, n).is_none(), "A's batch N is uncertified");
    n
}

/// The live shape with the holder of N cut off: B leads the next term while C is still behind; C
/// reaches N - 1 only after A's batch has left the live window. Exactly one batch is certified at N,
/// and it is not A's (A is down and its gossip of N was lost, so A's batch can gain no second share):
/// a later term's. A's batch is orphaned, O-c reinstalls A (the repair of a DIVERGED halt: the only
/// way A gets past N), and all three converge — no operator step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_tie_at_one_seq_certifies_the_higher_term_and_reinstalls_the_orphan() {
    let mut c = Cluster::new();
    let n = the_live_shape(&mut c, Cut::Partition).await;
    let term_a = c.head(0).term;
    let chain_a = c.head(0).chain;

    // A leader change: B wins the next term (deterministic: C may not lead until B does; A is cut off)
    c.nodes[2].eligible = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(1))
            .await,
        "B leads"
    );
    c.nodes[2].eligible = true;
    let term_b = c.nodes[1].el.term();
    assert!(term_b > term_a, "a real later term: {term_b} > {term_a}");

    // C stays behind past the live window of A's batch N, then catches up to N - 1
    let t = Instant::now();
    c.run_until(LAG + Duration::from_millis(300), |_| false)
        .await;
    assert!(t.elapsed() > LAG);
    c.nodes[2].frozen = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(2).seq >= n - 1)
            .await,
        "C reaches N - 1"
    );

    // B's batch N (the higher term) is certified by B and C
    assert!(
        c.run_until(Duration::from_secs(10), |c| (1..3)
            .all(|i| c.cert_at(i, n).is_some()))
            .await,
        "N is certified with no operator step"
    );
    // the invariant: exactly one batch certified at N, and not A's (a later term's; which leader's
    // term it is depends on the elections the run went through, so no particular term is asserted)
    let q = c.world.quorate(n);
    assert_eq!(q.len(), 1, "exactly one certified batch at N: {q:?}");
    let winner = q[0];
    assert_ne!(
        winner, chain_a,
        "A's batch (down, its gossip lost) is never certified"
    );
    let rec = c.nodes[1].f.store().get(n).unwrap().unwrap();
    assert_eq!(rec.chain_hash, winner);
    assert!(
        crate::log_store::batch_term(&rec.batch).is_some_and(|t| t > term_a),
        "the certified N is a later term's than A's"
    );

    // A comes back: its lower-term N is orphaned and O-c reinstalls it
    c.set_up(0, true);
    assert!(
        c.run_until(Duration::from_secs(15), |c| c.nodes[0]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::Reinstalled { .. })))
            .await,
        "A is reinstalled: {:?}",
        c.nodes[0].alarms
    );
    assert!(
        c.nodes[0].alarms.contains(&Alarm::Orphaned {
            seq: n,
            term: term_a
        }),
        "A's batch N was orphaned: {:?}",
        c.nodes[0].alarms
    );

    // all three converge
    c.quiet = true;
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
            let h: Vec<St> = (0..3).map(|i| c.head(i)).collect();
            h.iter()
                .all(|x| x.seq == h[0].seq && x.chain == h[0].chain && !x.fenced)
                && (0..3).all(|i| c.nodes[i].f.halted().is_none())
        })
        .await,
        "converged: {:?}",
        (0..3).map(|i| c.head(i)).collect::<Vec<_>>()
    );
    assert!(c.head(0).seq > n, "A follows past N");
    assert!(c.cosigned() > 0, "leaders' shares came by cosign");
    c.world.check();
}

/// The live shape exactly as it happened: the deposed leader A stays reachable, its gossip of N is lost,
/// and the next leader B's follower is slow. B, leading the next term, must take A's N (still live)
/// instead of building a second N; N is then certified by A and B, nobody is orphaned, and C catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_leader_adopts_the_deposed_leaders_batch_instead_of_splitting_the_seq() {
    let mut c = Cluster::new();
    let n = the_live_shape(&mut c, Cut::Resign).await;
    let chain_a = c.head(0).chain;
    let term_a = c.head(0).term;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(1))
            .await,
        "B leads"
    );
    assert!(c.nodes[1].el.term() > term_a, "a real later term");
    c.nodes[0].eligible = true;
    c.sh.mute.lock().unwrap()[0] = false;
    c.nodes[1].frozen = false;
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.cert_at(1, n).is_some())
            .await,
        "N is certified"
    );
    assert_eq!(c.chain_at(1, n), Some(chain_a), "B adopted A's N");
    assert!(
        !c.nodes[1].built.iter().any(|(s, _)| *s == n),
        "B built no second N"
    );
    // C, far behind, catches up on certificates once its disk recovers
    c.run_until(LAG + Duration::from_millis(300), |_| false)
        .await;
    c.nodes[2].frozen = false;
    c.quiet = true;
    assert!(
        c.run_until(Duration::from_secs(10), |c| {
            let h: Vec<St> = (0..3).map(|i| c.head(i)).collect();
            h.iter().all(|x| x.seq == h[0].seq && x.chain == h[0].chain)
        })
        .await,
        "converged: {:?}",
        (0..3).map(|i| c.head(i)).collect::<Vec<_>>()
    );
    assert_eq!(c.chain_at(2, n), Some(chain_a));
    assert!(
        (0..3).all(|i| !c.nodes[i]
            .alarms
            .iter()
            .any(|a| matches!(a, Alarm::Orphaned { .. } | Alarm::Halted { .. }))),
        "nobody orphaned or halted"
    );
    c.world.check();
}

// ── the safety negatives, each on its own ───────────────────────────────

/// Never two certificates at one seq. The property rests on the enclave (one apply per seq, no
/// rollback; a signature only on a live apply); this checks the oracle over both live shapes and that
/// no node stored a certificate for a batch other than the quorate one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_two_certificates_at_one_seq() {
    for how in [Cut::Partition, Cut::Resign] {
        let mut c = Cluster::new();
        let n = the_live_shape(&mut c, how).await;
        c.run_until(Duration::from_secs(1), |c| c.leader() == Some(1))
            .await;
        c.nodes[0].eligible = true;
        c.sh.mute.lock().unwrap()[0] = false;
        c.nodes[1].frozen = false;
        c.run_until(LAG + Duration::from_millis(300), |_| false)
            .await;
        c.nodes[2].frozen = false;
        c.set_up(0, true);
        c.run_until(Duration::from_secs(4), |_| false).await;
        c.world.check();
        for seq in 1..=n + 1 {
            c.certs_are_the_quorate_batch(seq, &format!("{how:?}"));
        }
        assert!(c.cosigned() > 0, "{how:?}: leaders' shares came by cosign");
    }
}

/// A follower at N - 1 with two live batches at N served (the lower term by the member that announced
/// it, so asked first): it applies the higher term's. A leader at N - 1 adopts the higher term's too.
#[tokio::test]
async fn a_lower_term_batch_cannot_win_over_a_higher_term_one() {
    let mut c = Cluster::new();
    // A and B each hold a different batch 1 over genesis, terms 1 and 2, both live; C is at genesis
    let (ra, aa) = c.nodes[0].enc.commit(1).unwrap();
    let (rb, ab) = c.nodes[1].enc.commit(2).unwrap();
    {
        let n = &mut c.nodes[0];
        n.f.finish_own(&*n.enc, &n.net, ra.clone(), aa).await;
        let n = &mut c.nodes[1];
        n.f.finish_own(&*n.enc, &n.net, rb.clone(), ab).await;
    }
    c.sh.bus.lock().unwrap().clear();
    // C hears A's announcement only (A is asked first) and knows term 2
    let body = encode_record(&ra).unwrap();
    let ann = Parsed::Announce(crate::log_wire::Announce {
        seq: 1,
        chain_hash: ra.chain_hash,
        record_len: body.len(),
        record_sha256: Sha256::digest(&body).into(),
    });
    let a_id = c.sh.ids[0];
    let n = &mut c.nodes[2];
    n.f.on_inbound(
        &*n.enc,
        LogInbound {
            author: a_id,
            msg: ann,
        },
    )
    .await;
    n.f.set_term(2);
    assert_eq!(
        n.f.step(&*n.enc, &n.net, Instant::now()).await,
        Step::Applied { seq: 1 }
    );
    assert_eq!(n.enc.st().chain, rb.chain_hash, "the higher term's batch");
    // C's share reaches B, the author, which cosigns on it
    c.deliver().await;
    assert_eq!(
        c.world.quorate(1),
        vec![rb.chain_hash],
        "B and C certify it"
    );

    // the build gate: a leader at genesis adopts the higher term's copy (A's is asked first)
    let mut c = Cluster::new();
    let (ra, aa) = c.nodes[0].enc.commit(1).unwrap();
    let (rb, ab) = c.nodes[1].enc.commit(2).unwrap();
    {
        let n = &mut c.nodes[0];
        n.f.finish_own(&*n.enc, &n.net, ra, aa).await;
        let n = &mut c.nodes[1];
        n.f.finish_own(&*n.enc, &n.net, rb.clone(), ab).await;
    }
    let n = &mut c.nodes[2];
    assert_eq!(
        n.f.prepare_build(&*n.enc, &n.net, 3, Instant::now()).await,
        BuildGate::Adopted { seq: 1 }
    );
    assert_eq!(
        n.enc.st().chain,
        rb.chain_hash,
        "the gate adopts the higher term's"
    );
}

/// The order is by the batch header's term, which the members' signature covers: a copy whose term was
/// raised (its signature no longer verifies) or one signed by a non-member is refused by the enclave
/// and the next copy is tried; neither can make the follower skip the genuine batch or stall it.
#[tokio::test]
async fn a_forged_term_or_a_non_member_cannot_steer_the_choice() {
    let mut c = Cluster::new();
    // the genuine batch 1 (term 2) is B's; A serves it with the term raised to 99 under B's signature
    let (rb, ab) = c.nodes[1].enc.commit(2).unwrap();
    {
        let n = &mut c.nodes[1];
        n.f.finish_own(&*n.enc, &n.net, rb.clone(), ab).await;
    }
    let mut forged = rb.clone();
    forged.batch[100..108].copy_from_slice(&99u64.to_be_bytes());
    forged.chain_hash = sha(&[&forged.batch]);
    // the store serves what is on disk: put the forged copy in A's store directory
    LogStore::open(&c.sh.dirs[0]).unwrap().put(&forged).unwrap();
    c.sh.bus.lock().unwrap().clear();
    let n = &mut c.nodes[2];
    n.f.set_term(2);
    assert_eq!(
        n.f.step(&*n.enc, &n.net, Instant::now()).await,
        Step::Applied { seq: 1 }
    );
    assert_eq!(
        n.enc.st().chain,
        rb.chain_hash,
        "the genuine batch, not the forged term"
    );

    // a non-member's batch with a high term, served by a member
    let mut c = Cluster::new();
    let (rb, ab) = c.nodes[1].enc.commit(2).unwrap();
    {
        let n = &mut c.nodes[1];
        n.f.finish_own(&*n.enc, &n.net, rb.clone(), ab).await;
    }
    let outsider = record(NON_MEMBER, batch(1, c.nodes[0].enc.now_ms(), &[0; 32], 50));
    LogStore::open(&c.sh.dirs[0])
        .unwrap()
        .put(&outsider)
        .unwrap();
    c.sh.bus.lock().unwrap().clear();
    let n = &mut c.nodes[2];
    n.f.set_term(2);
    assert_eq!(
        n.f.step(&*n.enc, &n.net, Instant::now()).await,
        Step::Applied { seq: 1 }
    );
    assert_eq!(
        n.enc.st().chain,
        rb.chain_hash,
        "the member's batch, not the outsider's"
    );
    // the gate is not steered either: a leader at genesis adopts the genuine batch
    let mut c2 = Cluster::new();
    let (rb2, ab2) = c2.nodes[1].enc.commit(2).unwrap();
    {
        let n = &mut c2.nodes[1];
        n.f.finish_own(&*n.enc, &n.net, rb2.clone(), ab2).await;
    }
    let outsider = record(NON_MEMBER, batch(1, c2.nodes[0].enc.now_ms(), &[0; 32], 50));
    LogStore::open(&c2.sh.dirs[0])
        .unwrap()
        .put(&outsider)
        .unwrap();
    let n = &mut c2.nodes[2];
    assert_eq!(
        n.f.prepare_build(&*n.enc, &n.net, 3, Instant::now()).await,
        BuildGate::Adopted { seq: 1 }
    );
    assert_eq!(n.enc.st().chain, rb2.chain_hash);
}

/// The co-signer a new batch waits for must be at THIS node's head: a member that serves a record at
/// the head's seq with another chain hash (another branch) does not count, nor does one that is behind.
#[tokio::test]
async fn a_member_on_another_chain_is_not_a_co_signer() {
    let mut c = Cluster::new();
    // the leader (C) holds batch 1 = X (term 2); A holds a different batch 1 = Y (term 1); B nothing
    let (rx, ax) = c.nodes[2].enc.commit(2).unwrap();
    let (ry, ay) = c.nodes[0].enc.commit(1).unwrap();
    {
        let n = &mut c.nodes[2];
        n.f.finish_own(&*n.enc, &n.net, rx, ax).await;
        let n = &mut c.nodes[0];
        n.f.finish_own(&*n.enc, &n.net, ry, ay).await;
    }
    c.sh.bus.lock().unwrap().clear();
    let n = &mut c.nodes[2];
    let g = n.f.prepare_build(&*n.enc, &n.net, 3, Instant::now()).await;
    assert!(
        matches!(g, BuildGate::Hold(_)),
        "A is on another chain and B is behind: no co-signer ({g:?})"
    );
    // B reaches the leader's head (it applies X): now it can co-sign
    let n = &mut c.nodes[1];
    n.f.set_term(2);
    assert_eq!(
        n.f.step(&*n.enc, &n.net, Instant::now()).await,
        Step::Applied { seq: 1 }
    );
    tokio::time::sleep(Duration::from_millis(60)).await; // past idle_probe
    let n = &mut c.nodes[2];
    assert_eq!(
        n.f.prepare_build(&*n.enc, &n.net, 3, Instant::now()).await,
        BuildGate::Go
    );
}

/// The oracle itself: two batches at one seq, each with two signers, is caught.
#[test]
#[should_panic(expected = "two batches with a quorum of signers")]
fn the_oracle_sees_two_certificates_at_one_seq() {
    let w = World::default();
    w.signs(1, 7, [1; 32]);
    w.signs(2, 7, [1; 32]);
    w.signs(2, 7, [2; 32]);
    w.signs(3, 7, [2; 32]);
    w.check();
}

/// The gate hands its enclave only a batch that extends this node's head: a member's batch at the next
/// seq on another branch would be a fork to this enclave (it fences, DIVERGED). It is skipped, and the
/// leader holds without halting.
#[tokio::test]
async fn the_gate_never_hands_its_enclave_a_batch_off_its_head() {
    let mut c = Cluster::new();
    // C (the leader) holds 1 = X (term 1); A holds 1 = Y and 2 = Z over Y (term 2: a higher term, so
    // the enclave's term check does not refuse Z first and the fork check is what it would reach)
    let (rx, ax) = c.nodes[2].enc.commit(1).unwrap();
    let (ry, ay) = c.nodes[0].enc.commit(2).unwrap();
    let (rz, az) = c.nodes[0].enc.commit(2).unwrap();
    {
        let n = &mut c.nodes[2];
        n.f.finish_own(&*n.enc, &n.net, rx, ax).await;
        let n = &mut c.nodes[0];
        n.f.finish_own(&*n.enc, &n.net, ry, ay).await;
        n.f.finish_own(&*n.enc, &n.net, rz, az).await;
    }
    c.sh.bus.lock().unwrap().clear();
    assert_ne!(c.head(2).chain, c.head(0).chain, "two branches");
    let n = &mut c.nodes[2];
    let g = n.f.prepare_build(&*n.enc, &n.net, 3, Instant::now()).await;
    assert!(matches!(g, BuildGate::Hold(_)), "{g:?}");
    assert!(n.f.halted().is_none(), "not halted");
    assert!(!n.enc.st().fenced, "the enclave was not handed the fork");
}

#[path = "log_abandon_tests.rs"]
mod abandon;

#[cfg(test)]
#[path = "log_abandon_loop_tests.rs"]
mod abandon_loop;

#[path = "log_second_batch_tests.rs"]
mod second_batch;

#[path = "log_cosign_tests.rs"]
mod cosign;

#[path = "log_step_down_tests.rs"]
mod step_down;

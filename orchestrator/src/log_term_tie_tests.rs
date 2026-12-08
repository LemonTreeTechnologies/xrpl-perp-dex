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
//!   certificate.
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

/// What every model enclave signed or certified: the oracle.
#[derive(Default)]
struct World {
    /// seq -> chain -> the members that signed APPLIED for it
    signed: Mutex<Signers>,
    /// seq -> the chains a quorum certificate was accepted for
    certified: Mutex<HashMap<u64, HashSet<[u8; 32]>>>,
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
}

/// One member's enclave (the rules in the module comment). Its clock is the live wall of the test.
struct Sim {
    me: u8,
    epoch: Instant,
    world: Arc<World>,
    st: Mutex<St>,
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
            }),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn st(&self) -> St {
        self.st.lock().unwrap().clone()
    }

    /// The leader's begin..commit: a batch over this enclave's head, signed and applied live.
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
        self.world.signs(self.me, seq, r.chain_hash);
        let share = sig_entry(self.me, &applied_digest(seq, term, &r.chain_hash, &v));
        Ok((
            r,
            Applied {
                share,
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
        let forward = if st.fenced {
            seq >= st.fenced_at
        } else {
            seq > st.seq
        };
        if seq < st.seq || !forward {
            return Err(rc::XFER_BACKWARD);
        }
        if view != view_of(&chain)
            || bundle_signers(cert, &applied_digest(seq, term, &chain, &view)).len() < 2
        {
            return Err(rc::XFER_CERT);
        }
        *st = St {
            seq,
            term,
            chain,
            t_batch: st.t_batch,
            fenced: false,
            fenced_at: 0,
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
        let (Some(pkey), Some(&len)) = (i.sig_bundle.get(..33), i.sig_bundle.get(33)) else {
            return Err(err(rc::BAD_SIG));
        };
        let sig = i.sig_bundle.get(34..34 + len as usize).unwrap_or_default();
        if verify_entry(pkey, sig, &chain).is_none() {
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
        let lag = u64::try_from(LAG.as_millis()).unwrap();
        let live = self.now_ms().saturating_sub(t) <= lag;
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
        if !live && i.cert_view != Some(&v) {
            st.fenced_at = st.seq;
            st.fenced = true;
            return Err(err(rc::DIVERGED));
        }
        let share = if live {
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
    _dirs: Vec<tempfile::TempDir>,
}

impl Cluster {
    fn new() -> Self {
        let epoch = Instant::now();
        let world = Arc::new(World::default());
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let dirs: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        let sh = Arc::new(Shared {
            ids: ids.clone(),
            dirs: dirs.iter().map(|d| d.path().to_path_buf()).collect(),
            up: Mutex::new(vec![true; 3]),
            bus: Mutex::new(vec![]),
            mute: Mutex::new(vec![false; 3]),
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
                    ..FollowerCfg::default()
                };
                let peers: Vec<PeerId> = ids.iter().copied().filter(|p| *p != ids[i]).collect();
                let mut ec = ElectionCfg::new(ids[i], ids.clone(), i as u32);
                ec.beat_every = Duration::from_millis(40);
                ec.timeout = Duration::from_millis(300);
                ec.stagger = Duration::from_millis(150);
                ec.jitter = Duration::ZERO;
                Node {
                    f: Follower::new(cfg, peers, LogStore::open(dirs[i].path()).unwrap()),
                    el: Election::new(ec, Box::new(MemTerm::default()), 0, now).unwrap(),
                    enc: Arc::new(Sim::new(MEMBERS[i], epoch, world.clone())),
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
            let el = n.eligible && n.f.halted().is_none() && !h.fenced;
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
                    let el = n.eligible && n.f.halted().is_none() && !h.fenced;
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
                }
            }
        }
    }

    async fn round(&mut self) {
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
async fn the_live_shape(c: &mut Cluster, how: Cut) -> u64 {
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(0)
            && (0..3).all(
                |i| c.head(i).seq >= 2 && c.cert_at(i, c.head(i).seq).is_some()
            ))
        .await,
        "A leads and every member is at seq 2 or past it, certified"
    );
    c.nodes[2].frozen = true;
    let c0 = c.head(2).seq;
    let n = c0 + 2;
    c.cut = Some((0, n, how));
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.head(0).seq == n)
            .await,
        "A builds N"
    );
    assert_eq!(c.head(1).seq, n - 1, "B is at N - 1");
    assert!(c.cert_at(1, n - 1).is_some(), "N - 1 is certified");
    assert_eq!(c.head(2).seq, c0, "C is behind at N - 2");
    assert!(c.cert_at(0, n).is_none(), "A's batch N is uncertified");
    n
}

/// The live shape with the holder of N cut off: B leads the next term while C is still behind; C
/// reaches N - 1 only after A's batch has left the live window. N is certified (B's, the higher term),
/// A's lower-term batch is orphaned, O-c reinstalls A, and all three converge — no operator step.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_tie_at_one_seq_certifies_the_higher_term_and_reinstalls_the_orphan() {
    let mut c = Cluster::new();
    let n = the_live_shape(&mut c, Cut::Partition).await;
    let term_a = c.head(0).term;

    // A leader change: B wins the next term (C, behind, votes for it; A is cut off)
    assert!(
        c.run_until(Duration::from_secs(10), |c| c.leader() == Some(1))
            .await,
        "B leads"
    );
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
    let q = c.world.quorate(n);
    assert_eq!(q.len(), 1);
    let winner = q[0];
    let rec = c.nodes[1].f.store().get(n).unwrap().unwrap();
    assert_eq!(rec.chain_hash, winner);
    assert_eq!(
        crate::log_store::batch_term(&rec.batch),
        Some(term_b),
        "the certified N is the higher term's"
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
            let q = c.world.quorate(seq);
            for i in 0..3 {
                if c.cert_at(i, seq).is_some() {
                    assert_eq!(
                        vec![c.chain_at(i, seq).unwrap()],
                        q,
                        "{how:?}: node {i} stores a certificate at {seq} beside the quorate batch"
                    );
                }
            }
        }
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

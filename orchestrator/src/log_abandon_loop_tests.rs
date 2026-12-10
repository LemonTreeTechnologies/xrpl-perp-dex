//! Retiring an uncertified batch (NACK / ABANDON) in the REAL node loop: three [`run_follower`] loops,
//! each with its real election task ([`run_election`]), its real producer (`produce_tick` over a
//! producer view of the model enclave) and its real state transfer (`log_xfer::recover` against the
//! peers' `log_xfer::serve_one`, which refuses while the peer is the producing leader). The enclaves are
//! the parent module's model enclaves (the NACK / ABANDON / install rules), the clock is LIVE.
//!
//! The process of a node can be killed at a chosen point (its loop and election tasks are aborted while
//! an enclave call is held) and started again over the same store directory and the same enclave, as a
//! restarted orchestrator finds them.

use super::*;
use crate::log_client::{Committed, XferEvidence, XferExported, XferOpened};
use crate::log_producer::{Mirror, ProducerEnclave};
use crate::log_xfer::{HeaderView, XferEnclave, XferNet, XferReq, XferResponse};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// The ripple-epoch second every producer's attested clock and wall clock read (S3b passes).
const NOW_RIPPLE: u64 = 800_000_000;
/// The common certified prefix 1..=N-1 the tie sits on.
const N: u64 = 4;

/// A node's enclave as its loop sees it: the model enclave, a producer view over it, the O-c sender and
/// receiver, and the crash points the tests hold a call at.
struct LEnc {
    sim: Arc<Sim>,
    /// the term `begin` opened a batch in
    begun: Mutex<Option<u64>>,
    /// Hold an ABANDON on its way into the enclave (the host collected its NACKs; nothing retired yet).
    hold_before_abandon: AtomicBool,
    /// Hold an ABANDON that the enclave accepted (retired and fenced) before it returns to the host.
    hold_after_abandon: AtomicBool,
    /// Hold the receiver's transfer open (the first enclave call of a state transfer).
    hold_xfer_open: AtomicBool,
    /// A call is being held right now.
    held: AtomicBool,
    /// Transfers this node started (receiver opens).
    xfer_opens: AtomicU64,
}

impl LEnc {
    fn new(sim: Arc<Sim>) -> Self {
        Self {
            sim,
            begun: Mutex::new(None),
            hold_before_abandon: AtomicBool::new(false),
            hold_after_abandon: AtomicBool::new(false),
            hold_xfer_open: AtomicBool::new(false),
            held: AtomicBool::new(false),
            xfer_opens: AtomicU64::new(0),
        }
    }

    /// Wait while `flag` is set (a killed process never returns from here).
    async fn hold_while(&self, flag: &AtomicBool) {
        if !flag.load(Ordering::SeqCst) {
            return;
        }
        self.held.store(true, Ordering::SeqCst);
        while flag.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.held.store(false, Ordering::SeqCst);
    }
}

#[async_trait]
impl Enclave for LEnc {
    async fn head(&self) -> Result<Head, LogError> {
        <Sim as Enclave>::head(&self.sim).await
    }
    async fn view(&self) -> Result<crate::log_client::View, LogError> {
        <Sim as Enclave>::view(&self.sim).await
    }
    async fn apply(&self, i: &ApplyInput<'_>) -> Result<Applied, LogError> {
        <Sim as Enclave>::apply(&self.sim, i).await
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
        <Sim as Enclave>::check_applied(&self.sim, seq, term, chain, view, bundle, quorum).await
    }
    async fn abandon(&self, batch: &[u8], nacks: &[u8]) -> Result<(), LogError> {
        self.hold_while(&self.hold_before_abandon).await;
        let r = <Sim as Enclave>::abandon(&self.sim, batch, nacks).await;
        if r.is_ok() {
            // the enclave retired the batch and sealed its fence; the host has not heard yet
            self.hold_while(&self.hold_after_abandon).await;
        }
        r
    }
    async fn cosign(&self, batch: &[u8], auth: &[u8], share: &[u8]) -> Result<Vec<u8>, LogError> {
        <Sim as Enclave>::cosign(&self.sim, batch, auth, share).await
    }
}

#[async_trait]
impl ProducerEnclave for LEnc {
    async fn book(&self) -> Result<Mirror> {
        Ok(Mirror::default())
    }
    async fn begin(&self, _: &[u8], _: u32, term: u64) -> Result<(), LogError> {
        let st = self.sim.st();
        if st.fenced {
            return Err(err(rc::FENCED));
        }
        if term < st.term {
            return Err(err(rc::STALE_TERM));
        }
        *self.begun.lock().unwrap() = Some(term);
        Ok(())
    }
    async fn add(&self, _: &[u8], _: &[u8]) -> Result<(), LogError> {
        Ok(())
    }
    async fn commit(&self) -> Result<Committed, LogError> {
        let term = self
            .begun
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| err(rc::BAD_INPUT))?;
        let (r, a) = self.sim.commit(term).map_err(err)?;
        Ok(Committed {
            batch: r.batch,
            sig: r.sig_bundle,
            cert: a.share,
            view: a.view.expect("the model enclave always has a view"),
        })
    }
    async fn head(&self) -> Result<Head, LogError> {
        <Sim as Enclave>::head(&self.sim).await
    }
    async fn position_size(&self, _: &str, _: u32) -> Result<Option<i64>> {
        Ok(None)
    }
    async fn attested_close_time(&self) -> Result<u64> {
        Ok(NOW_RIPPLE)
    }
    async fn fill_band_bp(&self) -> Result<i64> {
        Ok(100)
    }
}

#[async_trait]
impl XferEnclave for LEnc {
    async fn head(&self) -> Result<Head, LogError> {
        <Sim as Enclave>::head(&self.sim).await
    }
    async fn xfer_challenge(&self) -> Result<[u8; 32], LogError> {
        Ok([self.sim.me; 32])
    }
    async fn target_info(&self) -> Result<Vec<u8>, LogError> {
        Ok(vec![0u8; 512])
    }
    /// The sender exports its head (the host handed it the certificate stored for that head).
    async fn xfer_export(
        &self,
        _: &[u8],
        _: &[u8],
        _: &XferEvidence,
        _: &[u8],
    ) -> Result<XferExported, LogError> {
        let st = self.sim.st();
        if st.fenced {
            return Err(err(rc::FENCED));
        }
        let mut h = vec![0u8; crate::log_client::XFER_HEADER_LEN];
        h[..32].copy_from_slice(&[self.sim.me; 32]);
        h[32..40].copy_from_slice(&st.seq.to_be_bytes());
        h[40..48].copy_from_slice(&st.term.to_be_bytes());
        h[48..80].copy_from_slice(&st.chain);
        h[80..112].copy_from_slice(&view_of(&st.chain));
        h[112..116].copy_from_slice(&1u32.to_be_bytes());
        let header_sig = sig_entry(self.sim.me, &sha(&[&h]));
        Ok(XferExported {
            header: h,
            header_sig,
        })
    }
    async fn xfer_chunk(&self, _: &[u8; 32], _: u32) -> Result<(Vec<u8>, [u8; 16]), LogError> {
        Ok((vec![1u8; 10], [0u8; 16]))
    }
    async fn xfer_open(&self, _: &[u8; 32], _: Option<&[u8]>) -> Result<XferOpened, LogError> {
        self.xfer_opens.fetch_add(1, Ordering::SeqCst);
        self.hold_while(&self.hold_xfer_open).await;
        Ok(XferOpened {
            eph_pub: vec![3u8; 33],
            binding_sig: sig_entry(self.sim.me, &sha(&[b"binding"])),
            evidence: XferEvidence::Quote(vec![4u8; 100]),
        })
    }
    async fn xfer_put(
        &self,
        header: &[u8],
        _: &[u8],
        _: u32,
        _: &[u8],
        _: &[u8; 16],
    ) -> Result<(), LogError> {
        let h = crate::log_xfer::parse_header(header).map_err(|_| err(rc::BAD_INPUT))?;
        *self.sim.xfer_pending.lock().unwrap() = Some(h);
        Ok(())
    }
    /// The model enclave's install rule (forward only; after an ABANDON, the certified parent or a
    /// certified view above, never the retired batch), under the certificate the sender's host sent.
    async fn xfer_install(&self, cert_bundle: &[u8]) -> Result<(), LogError> {
        let h: HeaderView = self
            .sim
            .xfer_pending
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| err(rc::BAD_INPUT))?;
        self.sim
            .install(h.seq, h.term, h.chain_hash, h.view, cert_bundle)
            .map_err(err)
    }
}

#[async_trait]
impl crate::log_rejoin::RejoinEnclave for LEnc {
    async fn rejoin_challenge(&self) -> Result<[u8; 32], LogError> {
        Ok([0u8; 32])
    }
    /// Sealed state survives a host restart here: the enclave is never amnesic, only fenced or not.
    async fn rejoin(&self, _: &[u8]) -> Result<(), LogError> {
        if self.sim.st().fenced {
            return Err(err(rc::FENCED));
        }
        Ok(())
    }
}

/// The members' network as the transport carries it: gossip to the other running loops (election
/// messages to their election tasks), record / certificate fetches from the peer's store directory,
/// NACK requests to the peer's enclave, state-transfer requests to the peer's `serve_one`.
/// One entry per node: `None` while its process is down.
type Slots<T> = Mutex<Vec<Option<T>>>;

struct LSh {
    ids: Vec<PeerId>,
    dirs: Vec<PathBuf>,
    encs: Vec<Arc<LEnc>>,
    up: Mutex<Vec<bool>>,
    log_tx: Slots<mpsc::Sender<LogInbound>>,
    el_tx: Slots<mpsc::Sender<(PeerId, Msg)>>,
    lead: Slots<watch::Receiver<Leadership>>,
    /// NACK requests each node sent
    nack_asks: Vec<AtomicU64>,
    /// state-transfer requests each node sent
    xfer_asks: Vec<AtomicU64>,
}

impl LSh {
    fn reach(&self, a: usize, b: usize) -> bool {
        let up = self.up.lock().unwrap();
        up[a] && up[b]
    }
    fn index(&self, p: &PeerId) -> Result<usize> {
        self.ids
            .iter()
            .position(|q| q == p)
            .ok_or_else(|| anyhow::anyhow!("not a member"))
    }
}

struct LNet {
    me: usize,
    sh: Arc<LSh>,
}

#[async_trait]
impl Net for LNet {
    async fn fetch(&self, kind: FetchKind, seq: u64, peer: PeerId) -> Result<Option<Vec<u8>>> {
        let j = self.sh.index(&peer)?;
        if !self.sh.reach(self.me, j) {
            bail!("unreachable");
        }
        Ok(crate::log_transport::served(&self.sh.dirs[j], kind, seq))
    }
    async fn publish(&self, out: Outgoing) {
        let Ok(parsed) = parse_gossip(&serde_json::to_vec(out.gossip()).unwrap()) else {
            return;
        };
        for j in 0..self.sh.ids.len() {
            if j == self.me || !self.sh.reach(self.me, j) {
                continue;
            }
            let from = self.sh.ids[self.me];
            if let Parsed::Election(m) = &parsed {
                if let Some(tx) = self.sh.el_tx.lock().unwrap()[j].as_ref() {
                    let _ = tx.try_send((from, m.clone()));
                }
            } else if let Some(tx) = self.sh.log_tx.lock().unwrap()[j].as_ref() {
                let _ = tx.try_send(LogInbound {
                    author: from,
                    msg: parsed.clone(),
                });
            }
        }
    }
    async fn nack(&self, peer: PeerId, req: NackRequest) -> Result<NackResponse> {
        let j = self.sh.index(&peer)?;
        self.sh.nack_asks[self.me].fetch_add(1, Ordering::SeqCst);
        if !self.sh.reach(self.me, j) {
            bail!("unreachable");
        }
        Ok(
            match self.sh.encs[j].sim.nack(&req.batch, &req.sig_bundle) {
                Ok(b) => NackResponse::Nack(b),
                Err(c) => NackResponse::Refused(c),
            },
        )
    }
}

#[async_trait]
impl crate::log_rejoin::RejoinNet for LNet {
    async fn head_report(&self, _: PeerId, _: [u8; 32]) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

#[async_trait]
impl XferNet for LNet {
    async fn xfer(&self, peer: PeerId, req: XferReq) -> Result<XferResponse> {
        let j = self.sh.index(&peer)?;
        if matches!(req, XferReq::Hello) {
            self.sh.xfer_asks[self.me].fetch_add(1, Ordering::SeqCst);
        }
        if !self.sh.reach(self.me, j) {
            bail!("unreachable");
        }
        // the peer's own serving rule: never while it is the producing leader
        let leading = self.sh.lead.lock().unwrap()[j]
            .as_ref()
            .is_some_and(|l| l.borrow().producing);
        Ok(crate::log_xfer::serve_one(&*self.sh.encs[j], &self.sh.dirs[j], leading, req).await)
    }
}

struct Synced;

#[async_trait]
impl XrplSource for Synced {
    async fn server_info(&self) -> Result<ServerInfo> {
        Ok(ServerInfo {
            server_state: "full".into(),
            peers: 10,
            validated_seq: 100,
            validated_age_s: 1,
        })
    }
}

struct Q;

#[async_trait]
impl QuoteSource for Q {
    async fn quote(&self, _: u64) -> Result<(Vec<u8>, i64)> {
        Ok((vec![9u8; 40], 100_000_000))
    }
}

/// One running node process: its loop and election tasks.
struct Proc {
    health: Arc<LogHealth>,
    follow: JoinHandle<()>,
    elect: JoinHandle<()>,
    _queue: mpsc::Sender<crate::log_producer::Pending>,
}

struct Loops {
    sh: Arc<LSh>,
    world: Arc<World>,
    terms: Vec<MemTerm>,
    procs: Vec<Option<Proc>>,
    /// The follower's `abandon_after` (twice the model enclave's live window, as on the cluster).
    abandon_after: Duration,
    _dirs: Vec<tempfile::TempDir>,
}

fn leak<T>(t: T) -> &'static T {
    Box::leak(Box::new(t))
}

impl Loops {
    fn new() -> Self {
        // the enclaves' clock started a minute ago: the seeded batches are older than the live window
        let epoch = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .expect("a minute of monotonic clock");
        let world = Arc::new(World::default());
        let ids: Vec<PeerId> = (0..3).map(|_| PeerId::random()).collect();
        let roots: Vec<tempfile::TempDir> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
        // the store directory sits inside the tempdir: moved-aside stores land beside it
        let dirs: Vec<PathBuf> = roots.iter().map(|d| d.path().join("log")).collect();
        let encs = (0..3)
            .map(|i| {
                Arc::new(LEnc::new(Arc::new(Sim::new(
                    MEMBERS[i],
                    epoch,
                    world.clone(),
                ))))
            })
            .collect();
        let sh = Arc::new(LSh {
            ids,
            dirs,
            encs,
            up: Mutex::new(vec![true; 3]),
            log_tx: Mutex::new(vec![None, None, None]),
            el_tx: Mutex::new(vec![None, None, None]),
            lead: Mutex::new(vec![None, None, None]),
            nack_asks: (0..3).map(|_| AtomicU64::new(0)).collect(),
            xfer_asks: (0..3).map(|_| AtomicU64::new(0)).collect(),
        });
        Self {
            sh,
            world,
            terms: (0..3).map(|_| MemTerm::default()).collect(),
            procs: vec![None, None, None],
            abandon_after: 2 * LAG,
            _dirs: roots,
        }
    }

    fn sim(&self, i: usize) -> &Sim {
        &self.sh.encs[i].sim
    }

    fn head(&self, i: usize) -> St {
        self.sim(i).st()
    }

    /// Node `i`'s store, opened (only while its process is not running: opening cleans up temporary
    /// files).
    fn store(&self, i: usize) -> LogStore {
        LogStore::open(&self.sh.dirs[i]).unwrap()
    }

    /// The live shape, as the three enclaves and stores hold it: 1..=N-1 certified everywhere (term 1);
    /// A (node 0) holds its own N of term 1, B (node 1) its own N of term 2, both signed only by their
    /// holder and both already older than the live window; C (node 2) is at N - 1. Returns A's and B's
    /// chain hashes at N.
    fn seed_tie(&self) -> ([u8; 32], [u8; 32]) {
        let mut stores: Vec<LogStore> = (0..3).map(|i| self.store(i)).collect();
        let mut prev = [0u8; 32];
        let mut last = (0u64, [0u8; 32], 0u64);
        for seq in 1..N {
            let t = seq * 1000;
            let r = record(MEMBERS[0], batch(seq, t, &prev, 1));
            let view = view_of(&r.chain_hash);
            let d = applied_digest(seq, 1, &r.chain_hash, &view);
            let bundle = crate::quorum_bundle::build(&[
                (pk(1).to_vec(), mac(1, &d)),
                (pk(2).to_vec(), mac(2, &d)),
            ]);
            self.world.signs(1, seq, r.chain_hash);
            self.world.signs(2, seq, r.chain_hash);
            for s in stores.iter_mut() {
                s.put(&r).unwrap();
                s.put_cert(
                    seq,
                    &Cert {
                        view,
                        bundle: bundle.clone(),
                    },
                )
                .unwrap();
            }
            prev = r.chain_hash;
            last = (seq, r.chain_hash, t);
        }
        for i in 0..3 {
            let mut st = self.sim(i).st.lock().unwrap();
            st.seq = last.0;
            st.term = 1;
            st.chain = last.1;
            st.t_batch = last.2;
        }
        let old = self.sim(0).now_ms()
            - u64::try_from((LAG + Duration::from_millis(200)).as_millis()).unwrap();
        let mut chains = [[0u8; 32]; 2];
        for (i, term) in [(0usize, 1u64), (1, 2)] {
            let r = record(MEMBERS[i], batch(N, old, &prev, term));
            self.world.signs(MEMBERS[i], N, r.chain_hash);
            stores[i].put(&r).unwrap();
            let mut st = self.sim(i).st.lock().unwrap();
            st.seq = N;
            st.term = term;
            st.chain = r.chain_hash;
            st.t_batch = old;
            chains[i] = r.chain_hash;
        }
        (chains[0], chains[1])
    }

    /// Start node `i`'s process over its store directory and its enclave.
    fn start(&mut self, i: usize) {
        let sh = self.sh.clone();
        let me = sh.ids[i];
        let members = sh.ids.clone();
        let peers: Vec<PeerId> = other_members(&members, &me);
        let cfg = FollowerCfg {
            stale_alarm_after: Duration::from_millis(500),
            cert_sweep: Duration::from_millis(100),
            peer_backoff: Duration::from_millis(100),
            peer_backoff_max: Duration::from_millis(400),
            idle_probe: Duration::from_millis(50),
            abandon_after: self.abandon_after,
            abandon_retry: Duration::from_millis(200),
            ..FollowerCfg::default()
        };
        let f = Follower::new(cfg, peers.clone(), LogStore::open(&sh.dirs[i]).unwrap());
        let (in_tx, in_rx) = mpsc::channel(1024);
        let (el_tx, el_rx) = mpsc::channel(1024);
        let mut ec = ElectionCfg::new(me, members.clone(), i as u32);
        ec.beat_every = Duration::from_millis(100);
        ec.timeout = Duration::from_millis(800);
        ec.stagger = Duration::from_millis(300);
        ec.jitter = Duration::ZERO;
        let (link, task) = election_pair((ec, Box::new(self.terms[i].clone())), el_rx);
        sh.lead.lock().unwrap()[i] = Some(link.leadership.clone());
        sh.log_tx.lock().unwrap()[i] = Some(in_tx);
        sh.el_tx.lock().unwrap()[i] = Some(el_tx);
        let health = Arc::new(LogHealth::new("follow"));
        let net: &'static LNet = leak(LNet {
            me: i,
            sh: sh.clone(),
        });
        let enc: &'static LEnc = leak(sh.encs[i].clone()).as_ref();
        let (q_tx, q_rx) = mpsc::channel(16);
        let parts = LoopParts {
            enclave: enc,
            net,
            xrpl: &Synced,
            health: leak(health.clone()).as_ref(),
            me,
            tick: Duration::from_millis(50),
            rejoin_enclave: enc,
            rejoin_net: net,
            peers,
            election: Some(link),
            producer: Some(ProducerParts {
                enclave: enc,
                quotes: &Q,
                queue: q_rx,
                market_id: 0,
                busy: Duration::from_millis(50),
                idle: Duration::from_millis(150),
                wall_ripple_secs: || NOW_RIPPLE,
                manifests: None,
                e1_refresh: Duration::from_secs(3600),
                deposits: None,
                withdrawals: None,
                e2: None,
            }),
            xfer: Some(XferParts {
                enclave: enc,
                net,
                same_platform: false,
                backoff: Duration::from_millis(300),
                retry: Duration::from_millis(200),
            }),
            proposals: None,
            proposal_drops: None,
            quiesce: Default::default(),
            allowlist: None,
            trust: None,
        };
        let follow = tokio::spawn(run_follower(
            f,
            ViewBook::new(me, members.clone(), 16),
            SyncGate::new(Default::default()),
            in_rx,
            parts,
        ));
        let elect = tokio::spawn(run_election(
            task,
            Arc::new(LNet {
                me: i,
                sh: sh.clone(),
            }),
            health.clone(),
        ));
        self.procs[i] = Some(Proc {
            health,
            follow,
            elect,
            _queue: q_tx,
        });
    }

    fn start_all(&mut self) {
        for i in 0..3 {
            self.start(i);
        }
    }

    /// Kill node `i`'s process where it stands (a held enclave call never returns to it).
    async fn kill(&mut self, i: usize) {
        let p = self.procs[i].take().expect("running");
        p.follow.abort();
        p.elect.abort();
        let _ = p.follow.await;
        let _ = p.elect.await;
        self.sh.log_tx.lock().unwrap()[i] = None;
        self.sh.el_tx.lock().unwrap()[i] = None;
        self.sh.lead.lock().unwrap()[i] = None;
    }

    fn status(&self, i: usize) -> LogStatus {
        self.procs[i].as_ref().expect("running").health.snapshot()
    }

    /// Node `i`'s status as its loop published it AFTER `after`, while its head stays uncertified since
    /// a moment no earlier than `start`: the loop computes `abandon.uncertified_for_ms` when it
    /// publishes, so a value above `after - start` proves the snapshot was taken after `after` (and so
    /// reflects every retire round the loop had started by then).
    async fn status_after(&self, i: usize, start: Instant, after: Instant) -> LogStatus {
        let floor = u64::try_from(after.saturating_duration_since(start).as_millis()).unwrap();
        let end = Instant::now() + LIMIT;
        loop {
            let s = self.status(i);
            if s.abandon.uncertified_for_ms.is_some_and(|ms| ms > floor) {
                return s;
            }
            assert!(
                Instant::now() < end,
                "node {i} published no status after the reading: {:?}",
                s.abandon
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn has_alarm(&self, i: usize, prefix: &str) -> bool {
        self.status(i)
            .recent_alarms
            .iter()
            .any(|a| a.starts_with(prefix))
    }

    /// Poll `done` every 10 ms for at most `limit`; whether it held. Checks the oracle every poll.
    async fn wait(&self, limit: Duration, done: impl Fn(&Loops) -> bool) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            self.world.check();
            if done(self) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    /// All three enclaves past N, none fenced, no loop halted, and every stored record from N to the
    /// lowest final seq the same batch on every node (with its certificate).
    fn converged(&self) -> bool {
        let heads: Vec<St> = (0..3).map(|i| self.head(i)).collect();
        if heads.iter().any(|h| h.fenced || h.seq <= N) {
            return false;
        }
        if (0..3).any(|i| self.procs[i].is_none() || self.status(i).halted.is_some()) {
            return false;
        }
        let Some(fin) = (0..3).map(|i| self.status(i).final_seq.unwrap_or(0)).min() else {
            return false;
        };
        if fin <= N {
            return false;
        }
        // a node reinstalled at a later certified head stores from there: every seq is the same batch
        // on every node that stores it, a quorum stores N, and every node stores `fin` and its certificate
        (N..=fin).all(|q| {
            let c: Vec<[u8; 32]> = (0..3).filter_map(|i| self.chain_at(i, q)).collect();
            c.iter().all(|x| *x == c[0])
                && (q != N || c.len() >= 2)
                && (q != fin || (c.len() == 3 && (0..3).all(|i| self.cert_at(i, q))))
        })
    }

    /// Node `i`'s stored record at `seq`, read as the transport serves it (never by opening the store,
    /// which would clean up a live writer's temporary file).
    fn chain_at(&self, i: usize, seq: u64) -> Option<[u8; 32]> {
        crate::log_transport::served(&self.sh.dirs[i], FetchKind::Record, seq)
            .and_then(|b| crate::log_store::decode_record(&b).ok())
            .map(|r| r.chain_hash)
    }

    fn cert_at(&self, i: usize, seq: u64) -> bool {
        crate::log_transport::served(&self.sh.dirs[i], FetchKind::Cert, seq).is_some()
    }

    /// The fresh N: certified, and neither tied batch.
    fn fresh_n(&self, a: [u8; 32], b: [u8; 32]) -> [u8; 32] {
        let q = self.world.quorate(N);
        assert_eq!(q.len(), 1, "one batch at N has a quorum");
        let cosigned: u64 = self
            .sh
            .encs
            .iter()
            .map(|e| e.sim.cosign_ok.load(Ordering::SeqCst))
            .sum();
        assert!(cosigned > 0, "the fresh N's leader share came by cosign");
        assert!(
            q[0] != a && q[0] != b,
            "N is a fresh batch, neither tied one"
        );
        q[0]
    }

    /// Every node's position, leadership, retire state and recent alarms (for a failure message).
    fn diag(&self) -> String {
        (0..3)
            .map(|i| {
                let h = self.head(i);
                let lead = self.sh.lead.lock().unwrap()[i]
                    .as_ref()
                    .map(|l| l.borrow().clone());
                match self.procs[i].as_ref() {
                    Some(p) => {
                        let s = p.health.snapshot();
                        format!(
                            "\n node {i}: enclave seq {} chain {} fenced {} term {}; stored {:?} final {:?} halted {:?} step {}; lead {:?}; abandon {:?}; xfer asks {}; alarms {:?}",
                            h.seq, hex::encode(&h.chain[..4]), h.fenced, h.term, s.stored_seq, s.final_seq, s.halted, s.last_step, lead, s.abandon,
                            self.sh.xfer_asks[i].load(Ordering::SeqCst), s.recent_alarms
                        )
                    }
                    None => format!("\n node {i}: down; enclave seq {} fenced {}", h.seq, h.fenced),
                }
            })
            .collect()
    }

    fn abort_all(&mut self) {
        for p in self.procs.iter_mut().flatten() {
            p.follow.abort();
            p.elect.abort();
        }
    }
}

impl Drop for Loops {
    fn drop(&mut self) {
        self.abort_all();
    }
}

/// The sibling directories of node `i`'s store whose name has `tag` (moved-aside stores and records).
fn aside_dirs(l: &Loops, i: usize, tag: &str) -> Vec<PathBuf> {
    let dir = &l.sh.dirs[i];
    let base = dir.file_name().unwrap().to_str().unwrap().to_string();
    std::fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|f| f.starts_with(&format!("{base}{tag}")))
        })
        .map(|e| e.path())
        .collect()
}

/// Whether a record of batch `chain` at N is kept in a moved-aside directory of node `i`.
fn kept_aside(l: &Loops, i: usize, chain: [u8; 32]) -> bool {
    aside_dirs(l, i, ".").iter().any(|d| {
        std::fs::read(d.join(format!("{N:020}.rec")))
            .ok()
            .and_then(|b| crate::log_store::decode_record(&b).ok())
            .is_some_and(|r| r.chain_hash == chain)
    })
}

const LIMIT: Duration = Duration::from_secs(30);

/// The live shape in the real node loop: two members hold different uncertified batches at N, the
/// third is at N - 1, both batches are past the live window. Each holder's loop asks the members for
/// NACKs past twice the window; a holder retires its batch (ABANDON) and is fenced; the loop's state
/// transfer takes it to the certified N - 1; a fresh N is built and certified; every node converges.
/// RED with the loop's abandon trigger removed (the tie is permanent).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_loop_retires_a_permanent_tie_and_converges() {
    let _ = tracing_subscriber::fmt()
        .with_test_writer()
        .with_env_filter("warn")
        .try_init();
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    l.start_all();
    assert!(
        l.wait(LIMIT, |l| !l.world.abandoned.lock().unwrap().is_empty())
            .await,
        "a holder retires its batch: {:?}",
        (0..3).map(|i| l.status(i).abandon).collect::<Vec<_>>()
    );
    let retired: Vec<(u64, [u8; 32])> = l.world.abandoned.lock().unwrap().iter().copied().collect();
    assert!(retired.iter().all(|(s, c)| *s == N && (*c == a || *c == b)));
    let h = if retired.iter().any(|(_, c)| *c == a) {
        0
    } else {
        1
    };
    // the NACKs were collected by the loop, from both other members
    assert!(
        l.wait(Duration::from_secs(5), |l| l.has_alarm(h, "Abandoned"))
            .await,
        "{:?}",
        l.status(h).recent_alarms
    );
    let st = l.status(h).abandon;
    assert_eq!(st.last_abandoned_seq, Some(N));
    assert_eq!((st.nacks_collected, st.nacks_needed), (2, 2));
    assert!(l.sh.nack_asks[h].load(Ordering::SeqCst) >= 2);
    // fenced, then the transfer installs the certified state and the node goes on
    assert!(
        l.wait(LIMIT, |l| l.has_alarm(h, "Reinstalled")).await,
        "the retirer is reinstalled: {:?}",
        l.status(h)
    );
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {:?}",
        l.diag()
    );
    l.fresh_n(a, b);
    assert!(
        kept_aside(&l, h, if h == 0 { a } else { b }),
        "the retired batch is kept aside"
    );
    l.world.check();
}

fn set(flags: &[&AtomicBool], v: bool) {
    for f in flags {
        f.store(v, Ordering::SeqCst);
    }
}

/// The holder whose enclave call is held right now (A or B).
fn held(l: &Loops) -> Option<usize> {
    (0..2).find(|&i| l.sh.encs[i].held.load(Ordering::SeqCst))
}

/// Gap: the process dies AFTER its enclave accepted the ABANDON (retired the batch and sealed the
/// fence) and BEFORE the store moved the record aside. The restarted process finds the enclave fenced
/// at N while its store still ends with the retired record. With no operator step the loop halts as
/// fenced at start, the state transfer installs the certified state, the store is restarted there (the
/// old store, retired record included, is moved aside and kept), and the cluster converges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_between_the_abandon_and_the_move_aside_it_recovers_on_restart() {
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    set(
        &[
            &l.sh.encs[0].hold_after_abandon,
            &l.sh.encs[1].hold_after_abandon,
        ],
        true,
    );
    l.start_all();
    assert!(
        l.wait(LIMIT, |l| held(l).is_some()).await,
        "a holder's ABANDON is accepted: {}",
        l.diag()
    );
    let h = held(&l).unwrap();
    let mine = if h == 0 { a } else { b };
    l.kill(h).await;
    set(
        &[
            &l.sh.encs[0].hold_after_abandon,
            &l.sh.encs[1].hold_after_abandon,
        ],
        false,
    );
    // what the restarted process finds
    let st = l.head(h);
    assert!(st.fenced && st.seq == N && st.chain == mine, "{st:?}");
    assert!(l.world.abandoned.lock().unwrap().contains(&(N, mine)));
    assert_eq!(
        l.chain_at(h, N),
        Some(mine),
        "the store still ends with the retired record"
    );
    assert!(aside_dirs(&l, h, ".").is_empty(), "nothing was moved aside");
    tokio::time::sleep(Duration::from_millis(300)).await;
    l.start(h);
    assert!(
        l.wait(LIMIT, |l| l.has_alarm(h, "Reinstalled")).await,
        "the restarted node is repaired by the state transfer: {}",
        l.diag()
    );
    assert!(
        l.has_alarm(h, "Fenced"),
        "it halted as fenced at start: {}",
        l.diag()
    );
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {}",
        l.diag()
    );
    l.fresh_n(a, b);
    // the transfer restarted the store at the installed head: the old store, retired record included,
    // was moved aside whole (kept), and the retired batch is never served again
    assert!(
        !aside_dirs(&l, h, ".replaced-at-").is_empty(),
        "the old store was moved aside"
    );
    assert!(kept_aside(&l, h, mine), "the retired record is kept aside");
    assert_ne!(l.chain_at(h, N), Some(mine), "and never served again");
    l.world.check();
}

/// Gap: the process dies AFTER the store moved the retired record aside and BEFORE the state transfer
/// (held at the transfer's first enclave call). The restarted process finds the enclave fenced at N and
/// the store ending at N - 1; it halts as fenced, the transfer repairs it, and the cluster converges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn killed_after_the_move_aside_before_the_transfer_it_recovers_on_restart() {
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    set(
        &[&l.sh.encs[0].hold_xfer_open, &l.sh.encs[1].hold_xfer_open],
        true,
    );
    l.start_all();
    assert!(
        l.wait(LIMIT, |l| held(l).is_some()).await,
        "a holder retires its batch and starts a transfer: {}",
        l.diag()
    );
    let h = held(&l).unwrap();
    let mine = if h == 0 { a } else { b };
    l.kill(h).await;
    set(
        &[&l.sh.encs[0].hold_xfer_open, &l.sh.encs[1].hold_xfer_open],
        false,
    );
    let st = l.head(h);
    assert!(st.fenced && st.seq == N && st.chain == mine, "{st:?}");
    assert_eq!(l.chain_at(h, N), None, "the retired record left the store");
    assert!(l.chain_at(h, N - 1).is_some(), "the store ends at N - 1");
    assert_eq!(aside_dirs(&l, h, &format!(".retired-at-{N}-")).len(), 1);
    assert!(kept_aside(&l, h, mine));
    tokio::time::sleep(Duration::from_millis(300)).await;
    l.start(h);
    assert!(
        l.wait(LIMIT, |l| l.has_alarm(h, "Reinstalled")).await,
        "the restarted node is repaired by the state transfer: {}",
        l.diag()
    );
    assert!(l.has_alarm(h, "Fenced"), "{}", l.diag());
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {}",
        l.diag()
    );
    l.fresh_n(a, b);
    l.world.check();
}

/// Gap: the host's timer (twice the live window) has passed, but an enclave's attested clock lags, so
/// for it the batches are still live: the members it is asked refuse the NACK with NACK_LIVE (-243) and
/// its own ABANDON is refused with ABANDON_LIVE (-248). The loop retries at its pace (`abandon_retry`),
/// never faster, raises no alarm per round and never halts; once the enclave's clock passes, the batch
/// is retired and the cluster converges.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lagging_enclave_clock_is_retried_at_the_pace_without_alarms_until_it_passes() {
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    // B's attested clock is 30 s behind: both batches stay live on it for the whole watch below,
    // however slowly the test runs (the watch is 2 × LAG + 3 s)
    l.sim(1).skew_ms.store(30_000, Ordering::SeqCst);
    let t0 = Instant::now();
    l.start_all();
    let watch = Duration::from_secs(3);
    tokio::time::sleep(l.abandon_after + watch).await;
    assert!(
        l.world.abandoned.lock().unwrap().is_empty(),
        "nothing retired while B's clock lags"
    );
    // The counters are read FIRST, then each node's status as its loop published it after the
    // reading: every round that had asked by then is in the status (rounds only grow), so the
    // per-round bounds below compare one moment, not a counter that kept moving.
    let read = Instant::now();
    let asked = [0, 1].map(|i| l.sh.nack_asks[i].load(Ordering::SeqCst));
    let calls = *l.sim(1).abandon_calls.lock().unwrap();
    let (sa, sb) = (
        l.status_after(0, t0, read).await,
        l.status_after(1, t0, read).await,
    );
    let span = t0.elapsed();
    assert!(
        l.world.abandoned.lock().unwrap().is_empty(),
        "nothing retired while B's clock lags"
    );
    // A: C NACKs, B refuses with NACK_LIVE
    assert_eq!(sa.abandon.state, "short", "{}", l.diag());
    assert_eq!(sa.abandon.last_refusal, Some(rc::NACK_LIVE));
    assert_eq!(sa.abandon.nacks_collected, 1);
    // B: both NACK, its own enclave refuses with ABANDON_LIVE
    assert_eq!(sb.abandon.state, "refused", "{}", l.diag());
    assert_eq!(sb.abandon.last_refusal, Some(rc::ABANDON_LIVE));
    // paced: at most one round per abandon_retry (200 ms) after the 2 × window wait (both statuses
    // were published before `span` was read)
    let pace = Duration::from_millis(200);
    let max_rounds =
        u64::try_from((span - l.abandon_after).as_millis() / pace.as_millis()).unwrap() + 2;
    for (i, s) in [(0, &sa), (1, &sb)] {
        assert!(
            s.abandon.rounds >= 3,
            "node {i} keeps retrying: {:?}",
            s.abandon
        );
        assert!(
            s.abandon.rounds <= max_rounds,
            "node {i} does not spin: {} rounds in {span:?} (max {max_rounds})",
            s.abandon.rounds
        );
        assert!(
            asked[i] <= 2 * s.abandon.rounds,
            "node {i}: two asks per round: {} asks, {} rounds",
            asked[i],
            s.abandon.rounds
        );
        assert_eq!(s.halted, None, "never halts for a refusal");
        assert!(
            !s.recent_alarms
                .iter()
                .any(|x| x.starts_with("Abandoned") || x.starts_with("Halted")),
            "{:?}",
            s.recent_alarms
        );
        assert!(
            s.alarms_total <= 1,
            "no alarm per round: {:?}",
            s.recent_alarms
        );
    }
    assert!(
        calls >= 3 && calls <= sb.abandon.rounds,
        "B's enclave is asked once per round: {calls}"
    );
    assert!(!l.head(0).fenced && !l.head(1).fenced);
    // the enclave's clock passes
    l.sim(1).skew_ms.store(0, Ordering::SeqCst);
    assert!(
        l.wait(LIMIT, |l| !l.world.abandoned.lock().unwrap().is_empty())
            .await,
        "retired once the clock passes: {}",
        l.diag()
    );
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {}",
        l.diag()
    );
    l.fresh_n(a, b);
    l.world.check();
}

/// Gap: O-c after an ABANDON while no member at a certified head is up (C, the only one, is cut off
/// right as the holder retires its batch; the other holder's head is uncertified, so it exports
/// nothing). The holder stays halted and fenced (it applies nothing, its store ends at N - 1), keeps
/// retrying the transfer at its backoff without an alarm storm, and recovers once C is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn after_an_abandon_with_no_certified_member_up_it_stays_fenced_and_recovers_when_one_returns(
) {
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    set(
        &[
            &l.sh.encs[0].hold_after_abandon,
            &l.sh.encs[1].hold_after_abandon,
        ],
        true,
    );
    l.start_all();
    assert!(
        l.wait(LIMIT, |l| held(l).is_some()).await,
        "a holder's ABANDON is accepted: {}",
        l.diag()
    );
    let h = held(&l).unwrap();
    l.sh.up.lock().unwrap()[2] = false;
    set(
        &[
            &l.sh.encs[0].hold_after_abandon,
            &l.sh.encs[1].hold_after_abandon,
        ],
        false,
    );
    assert!(
        l.wait(Duration::from_secs(5), |l| l.status(h).halted
            == Some(rc::FENCED))
            .await,
        "{}",
        l.diag()
    );
    let t0 = Instant::now();
    let asks0 = l.sh.xfer_asks[h].load(Ordering::SeqCst);
    let mut alarms = 0;
    while t0.elapsed() < Duration::from_secs(3) {
        let s = l.status(h);
        assert_eq!(s.halted, Some(rc::FENCED), "stays halted: {}", l.diag());
        let st = l.head(h);
        assert!(
            st.fenced && st.seq == N,
            "its enclave stays fenced at N: {st:?}"
        );
        assert_eq!(l.chain_at(h, N), None);
        alarms = s.alarms_total;
        l.world.check();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asks = l.sh.xfer_asks[h].load(Ordering::SeqCst) - asks0;
    // read after the counter: the window the asks above were counted in is at most this long
    let window = t0.elapsed();
    // one round asks each of the two members once; rounds are at least `retry` (200 ms) apart, and a
    // round already under way at `t0` adds one
    let max_asks = 2 * (u64::try_from(window.as_millis() / 200).unwrap() + 2);
    assert!(asks >= 4, "keeps retrying: {asks} asks");
    assert!(
        asks <= max_asks,
        "at its backoff, not a spin: {asks} asks in {window:?} (max {max_asks})"
    );
    assert!(alarms <= 6, "no alarm storm: {}", l.diag());
    // C is back
    l.sh.up.lock().unwrap()[2] = true;
    assert!(
        l.wait(LIMIT, |l| l.has_alarm(h, "Reinstalled")).await,
        "repaired once a certified member is back: {}",
        l.diag()
    );
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {}",
        l.diag()
    );
    l.fresh_n(a, b);
    l.world.check();
}

/// Both holders retire their batches at once (each collected the other's NACK before either fenced),
/// so the only member at a certified head is C. The cluster still recovers with no operator step.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_holders_retire_at_once_and_the_cluster_still_converges() {
    let mut l = Loops::new();
    let (a, b) = l.seed_tie();
    set(
        &[
            &l.sh.encs[0].hold_before_abandon,
            &l.sh.encs[1].hold_before_abandon,
        ],
        true,
    );
    l.start_all();
    assert!(
        l.wait(LIMIT, |l| (0..2)
            .all(|i| l.sh.encs[i].held.load(Ordering::SeqCst)))
            .await,
        "both holders collected their NACKs: {}",
        l.diag()
    );
    set(
        &[
            &l.sh.encs[0].hold_before_abandon,
            &l.sh.encs[1].hold_before_abandon,
        ],
        false,
    );
    assert!(
        l.wait(LIMIT, |l| l.world.abandoned.lock().unwrap().len() == 2)
            .await,
        "both retired: {}",
        l.diag()
    );
    assert!(
        l.wait(LIMIT, |l| l.converged()).await,
        "converged: {}",
        l.diag()
    );
    l.fresh_n(a, b);
    l.world.check();
}

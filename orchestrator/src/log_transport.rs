//! The replicated-log fetch protocol: a request names a seq, the response carries that record file.
//!
//! Every read is bounded BEFORE it allocates: a request is exactly `FETCH_REQ_LEN` bytes; a response
//! header is 5 bytes and its body length is checked against the record cap before the body is read.
//! Only member peers are served and only member peers' answers are used (the caller enforces both).
#![allow(dead_code)]

use crate::log_store::{Durable, MAX_CERT_FILE, MAX_REC_FILE};
use crate::log_wire::{
    decode_fetch_request, encode_fetch_request, encode_fetch_response, fetch_response_body_len,
    FetchKind, FETCH_REQ_LEN,
};
use libp2p::futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::StreamProtocol;
use std::io;
use std::path::Path;
use tokio::sync::oneshot;

/// A fetch answer: the record file, or `None` when the peer does not have it.
pub type FetchResponse = Option<Vec<u8>>;

/// The protocol name, per cluster: a node of another cluster cannot even negotiate it.
pub fn fetch_protocol(cluster_ns: &str) -> anyhow::Result<StreamProtocol> {
    StreamProtocol::try_from_owned(format!("/perp-dex/{cluster_ns}/log-fetch/1"))
        .map_err(|e| anyhow::anyhow!("log fetch protocol name: {e}"))
}

#[derive(Debug, Clone, Default)]
pub struct LogFetchCodec;

fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

#[async_trait::async_trait]
impl libp2p::request_response::Codec for LogFetchCodec {
    type Protocol = StreamProtocol;
    type Request = (FetchKind, u64);
    type Response = FetchResponse;

    async fn read_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<(FetchKind, u64)>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut b = [0u8; FETCH_REQ_LEN];
        io.read_exact(&mut b).await?;
        decode_fetch_request(&b).map_err(invalid)
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<FetchResponse>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut head = [0u8; 5];
        io.read_exact(&mut head).await?;
        let Some(n) = fetch_response_body_len(&head).map_err(invalid)? else {
            return Ok(None);
        };
        // `fetch_response_body_len` has already bounded n by the record cap.
        debug_assert!(n <= MAX_REC_FILE);
        let mut body = vec![0u8; n];
        io.read_exact(&mut body).await?;
        Ok(Some(body))
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        (kind, seq): (FetchKind, u64),
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&encode_fetch_request(kind, seq)).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        res: FetchResponse,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = encode_fetch_response(res.as_deref()).map_err(invalid)?;
        io.write_all(&bytes).await?;
        io.close().await
    }
}

/// A log message cleared for publishing. Outside tests it is only made from a [`Durable`] proof, so
/// nothing is announced or signed as APPLIED before its record is on disk.
#[derive(Debug, Clone)]
pub struct Outgoing(crate::log_wire::LogGossip);

impl Outgoing {
    pub fn announce(d: &Durable) -> Self {
        Self(crate::log_wire::announce(d))
    }
    pub fn applied(d: &Durable, view: &[u8; 32], entry: &[u8]) -> anyhow::Result<Self> {
        Ok(Self(crate::log_wire::applied(d, view, entry)?))
    }
    /// A view report (read from the enclave; it announces no record and signs nothing).
    pub fn view(v: &crate::log_wire::ViewReport) -> Self {
        Self(crate::log_wire::view(v))
    }
    /// A request for the members' APPLIED shares at `seq` (10d-1d F4; it announces and signs nothing),
    /// numbered `n` by its sender.
    pub fn share_request(seq: u64, n: u64) -> Self {
        Self(crate::log_wire::LogGossip::ShareRequest { seq, n })
    }
    /// A set-change proposal (#225 G5); the caller ran `log_propose::check_blob`.
    pub fn propose(kind: u8, blob: &[u8]) -> Self {
        Self(crate::log_wire::LogGossip::Propose {
            kind,
            blob: hex::encode(blob),
        })
    }
    /// This node's capability claim (upgrade tooling), numbered `n` by its sender.
    pub fn caps(wd_settle_kind5: bool, n: u64) -> Self {
        Self(crate::log_wire::LogGossip::Caps { wd_settle_kind5, n })
    }
    /// This node's kind-6 capability claim (upgrade tooling), numbered `n` by its sender. Its own
    /// message type, so an orchestrator that predates kind 6 still reads the kind-5 claim.
    pub fn caps_kind6(wd_settle_kind6: bool, n: u64) -> Self {
        Self(crate::log_wire::LogGossip::CapsKind6 { wd_settle_kind6, n })
    }
    /// An election message (10d-1b), numbered by its sender.
    pub fn election(m: &crate::log_election::Msg, n: u64) -> Self {
        Self(crate::log_wire::election(m, n))
    }
    pub fn gossip(&self) -> &crate::log_wire::LogGossip {
        &self.0
    }
    #[cfg(test)]
    pub fn unchecked(g: crate::log_wire::LogGossip) -> Self {
        Self(g)
    }
}

/// What the log loop asks the network to do.
#[derive(Debug)]
pub enum LogOutbound {
    /// Publish an announcement or an APPLIED share.
    Publish(Outgoing),
    /// Ask one member peer for one record file or certificate file.
    Fetch {
        kind: FetchKind,
        seq: u64,
        peer: libp2p::PeerId,
        reply: oneshot::Sender<anyhow::Result<FetchResponse>>,
    },
    /// O-c: one state-transfer request to one member peer.
    Xfer {
        req: crate::log_xfer::XferReq,
        peer: libp2p::PeerId,
        reply: oneshot::Sender<anyhow::Result<crate::log_xfer::XferResponse>>,
    },
    /// D11.3 rejoin: ask one member peer for its enclave-signed head report over `challenge`.
    HeadReport {
        challenge: [u8; HEAD_REPORT_CHALLENGE_LEN],
        peer: libp2p::PeerId,
        reply: oneshot::Sender<anyhow::Result<HeadReportResponse>>,
    },
    /// Ask one member peer for a NACK over this node's uncertified head batch.
    Nack {
        req: NackRequest,
        peer: libp2p::PeerId,
        reply: oneshot::Sender<anyhow::Result<NackResponse>>,
    },
}

// ── Retiring an uncertified batch: the NACK protocol ──────────────────
//
// A member whose own head batch has stayed without a certificate past twice the live window asks the
// other members for a NACK over it: each asked member's ENCLAVE decides, from its own head and clock,
// whether it can sign that it never applied that batch live and never will (the host only carries
// bytes). The holder's enclave then retires its batch only with enough NACKs from distinct other
// members. A request is the batch and its member signature; a response is one flag byte and either the
// NACK or the refusal code. Both are read bounded before anything is allocated.

/// The longest batch a NACK request carries (the store's record cap for a batch).
pub const NACK_REQ_MAX_BATCH: usize = crate::log_store::MAX_BATCH_LEN;
/// The longest batch signature bundle a NACK request carries.
pub const NACK_REQ_MAX_SIG: usize = crate::log_store::MAX_SIG_BUNDLE_LEN;

/// One NACK request: a batch and the member signature over its chain hash, as the holder stores them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NackRequest {
    pub batch: Vec<u8>,
    pub sig_bundle: Vec<u8>,
}

/// A NACK answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NackResponse {
    /// The asked member's enclave signed a NACK ([`crate::log_client::NACK_LEN`] bytes).
    Nack(Vec<u8>),
    /// Its enclave refused, with the code (the batch is live there, it holds the batch, ...).
    Refused(i64),
    /// No answer from its enclave (not served here, too many in flight, the enclave unreachable).
    None,
}

/// The protocol name, per cluster.
pub fn nack_protocol(cluster_ns: &str) -> anyhow::Result<StreamProtocol> {
    StreamProtocol::try_from_owned(format!("/perp-dex/{cluster_ns}/log-nack/1"))
        .map_err(|e| anyhow::anyhow!("log NACK protocol name: {e}"))
}

/// A member peer's NACK request, handed to the task that asks this node's enclave.
#[derive(Debug)]
pub struct NackAsk {
    pub req: NackRequest,
    pub reply: oneshot::Sender<NackResponse>,
}

const NACK_FLAG_NONE: u8 = 0;
const NACK_FLAG_REFUSED: u8 = 1;
const NACK_FLAG_NACK: u8 = 2;

/// batch length u32 BE | batch | signature length u32 BE | signature.
pub fn encode_nack_request(r: &NackRequest) -> anyhow::Result<Vec<u8>> {
    anyhow::ensure!(
        !r.batch.is_empty() && r.batch.len() <= NACK_REQ_MAX_BATCH,
        "a NACK request's batch is {} bytes",
        r.batch.len()
    );
    anyhow::ensure!(
        !r.sig_bundle.is_empty() && r.sig_bundle.len() <= NACK_REQ_MAX_SIG,
        "a NACK request's signature is {} bytes",
        r.sig_bundle.len()
    );
    let bl = u32::try_from(r.batch.len())?;
    let sl = u32::try_from(r.sig_bundle.len())?;
    let cap = r
        .batch
        .len()
        .checked_add(r.sig_bundle.len())
        .and_then(|n| n.checked_add(8))
        .ok_or_else(|| anyhow::anyhow!("NACK request length"))?;
    let mut v = Vec::with_capacity(cap);
    v.extend_from_slice(&bl.to_be_bytes());
    v.extend_from_slice(&r.batch);
    v.extend_from_slice(&sl.to_be_bytes());
    v.extend_from_slice(&r.sig_bundle);
    Ok(v)
}

/// One length-prefixed field, its length checked against `cap` (and never zero) before it is read.
async fn read_field<T: AsyncRead + Unpin + Send>(io: &mut T, cap: usize) -> io::Result<Vec<u8>> {
    let mut l = [0u8; 4];
    io.read_exact(&mut l).await?;
    let n = usize::try_from(u32::from_be_bytes(l)).map_err(invalid)?;
    if n == 0 || n > cap {
        return Err(invalid(format!("a NACK request field of {n} bytes")));
    }
    let mut b = vec![0u8; n];
    io.read_exact(&mut b).await?;
    Ok(b)
}

pub fn encode_nack_response(r: &NackResponse) -> anyhow::Result<Vec<u8>> {
    Ok(match r {
        NackResponse::None => vec![NACK_FLAG_NONE],
        NackResponse::Refused(c) => {
            let mut v = vec![NACK_FLAG_REFUSED];
            v.extend_from_slice(&c.to_be_bytes());
            v
        }
        NackResponse::Nack(b) => {
            anyhow::ensure!(
                b.len() == crate::log_client::NACK_LEN,
                "a NACK is {} bytes, got {}",
                crate::log_client::NACK_LEN,
                b.len()
            );
            let mut v = Vec::with_capacity(1 + b.len());
            v.push(NACK_FLAG_NACK);
            v.extend_from_slice(b);
            v
        }
    })
}

#[derive(Debug, Clone, Default)]
pub struct NackCodec;

#[async_trait::async_trait]
impl libp2p::request_response::Codec for NackCodec {
    type Protocol = StreamProtocol;
    type Request = NackRequest;
    type Response = NackResponse;

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<NackRequest>
    where
        T: AsyncRead + Unpin + Send,
    {
        let batch = read_field(io, NACK_REQ_MAX_BATCH).await?;
        let sig_bundle = read_field(io, NACK_REQ_MAX_SIG).await?;
        // exactly the two fields: a trailing byte is malformed
        let mut extra = [0u8; 1];
        if io.read(&mut extra).await? != 0 {
            return Err(invalid("trailing bytes after a NACK request"));
        }
        Ok(NackRequest { batch, sig_bundle })
    }

    async fn read_response<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<NackResponse>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut f = [0u8; 1];
        io.read_exact(&mut f).await?;
        match f[0] {
            NACK_FLAG_NONE => Ok(NackResponse::None),
            NACK_FLAG_REFUSED => {
                let mut c = [0u8; 8];
                io.read_exact(&mut c).await?;
                Ok(NackResponse::Refused(i64::from_be_bytes(c)))
            }
            NACK_FLAG_NACK => {
                let mut b = vec![0u8; crate::log_client::NACK_LEN];
                io.read_exact(&mut b).await?;
                Ok(NackResponse::Nack(b))
            }
            x => Err(invalid(format!("NACK response flag {x}"))),
        }
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        req: NackRequest,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = encode_nack_request(&req).map_err(invalid)?;
        io.write_all(&bytes).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        res: NackResponse,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = encode_nack_response(&res).map_err(invalid)?;
        io.write_all(&bytes).await?;
        io.close().await
    }
}

// ── D11.3 rejoin: the head-report protocol ─────────────────────────────
//
// A restarted enclave is amnesic until it learns, from enclave-signed head reports of the other members,
// the highest head they hold. The report is produced by the PEER's enclave over THIS enclave's fresh
// challenge, so a host can neither replay an old one nor forge one (the enclave verifies the member
// signature and the challenge). The host only carries bytes: a request is the 32-byte challenge, a
// response is a 1-byte flag and, when present, exactly one report. Both are read bounded.
//
// Two report lengths are carried, because the orchestrator is deployed onto the enclave it already runs
// and must keep working once that enclave is swapped: the flag names the length (1 = the earlier report,
// 2 = the report that also binds the allowlist head, 3 = the report that also carries the reporter's clock,
// 4 = the report that also carries MAY_SIGN).
// An earlier orchestrator knows only the flags of the enclaves it was built for.

/// `perp_log.h` PERP_LOG_HEAD_REPORT_LEN before the allowlist head was bound: seq u64 | term u64 |
/// chain_hash 32 | roster_epoch u64 | roster_digest 32 (the reporter's signer set, so a rejoin targets
/// an exact set) | a member signature entry padded to its maximum.
pub const HEAD_REPORT_LEN_V2: usize = 194;
/// `perp_log.h` PERP_LOG_HEAD_REPORT_LEN with the allowlist head: the same fields, then allowlist epoch
/// u64 BE (offset 88) and allowlist digest 32 (offset 96) before the signature entry (domain
/// PERPLOG3-HEAD-REPORT).
pub const HEAD_REPORT_LEN_V3: usize = 234;
/// `perp_log.h` PERP_LOG_HEAD_REPORT_LEN with the reporter's clock: the V3 fields, then its attested
/// clock u64 BE (offset 128) before the signature entry (domain PERPLOG4-HEAD-REPORT).
pub const HEAD_REPORT_LEN_V4: usize = 242;
/// `perp_log.h` PERP_LOG_HEAD_REPORT_LEN with MAY_SIGN: the V4 fields, then one byte (offset 136, 0 or 1:
/// whether the reporter signed its head batch or may still sign it) before the signature entry (domain
/// PERPLOG5-HEAD-REPORT). The host carries it unread; the rejoining enclave checks it.
pub const HEAD_REPORT_LEN_V5: usize = 243;

/// A v5 report's own head when it says MAY_SIGN 0: (seq, chain hash). The reporter's enclave sealed a
/// promise never to sign that head before it signed the report. `None` for any other report.
/// Layout (`perp_log_head_report_encode`): seq u64 BE at 0, term at 8, chain hash at 16..48, MAY_SIGN at 136.
pub fn head_report_promise(r: &[u8]) -> Option<(u64, [u8; 32])> {
    if r.len() != HEAD_REPORT_LEN_V5 || *r.get(136)? != 0 {
        return None;
    }
    let seq = u64::from_be_bytes(r.get(..8)?.try_into().ok()?);
    let chain: [u8; 32] = r.get(16..48)?.try_into().ok()?;
    Some((seq, chain))
}
pub const HEAD_REPORT_CHALLENGE_LEN: usize = 32;

/// A head-report answer: the peer's report, or `None` when it would not give one (not a member, its
/// enclave refused: fenced, unsealed, off).
pub type HeadReportResponse = Option<Vec<u8>>;

/// The protocol name, per cluster.
pub fn head_report_protocol(cluster_ns: &str) -> anyhow::Result<StreamProtocol> {
    StreamProtocol::try_from_owned(format!("/perp-dex/{cluster_ns}/log-head-report/1"))
        .map_err(|e| anyhow::anyhow!("log head-report protocol name: {e}"))
}

/// A member peer's request, handed to the task that asks this node's enclave.
#[derive(Debug)]
pub struct HeadReportAsk {
    pub challenge: [u8; HEAD_REPORT_CHALLENGE_LEN],
    pub reply: oneshot::Sender<HeadReportResponse>,
}

/// A head report of either length an enclave produces.
pub fn head_report_len_ok(n: usize) -> bool {
    n == HEAD_REPORT_LEN_V2
        || n == HEAD_REPORT_LEN_V3
        || n == HEAD_REPORT_LEN_V4
        || n == HEAD_REPORT_LEN_V5
}

/// The flag byte that announces a report of this length.
fn head_report_flag_for(n: usize) -> Option<u8> {
    match n {
        HEAD_REPORT_LEN_V2 => Some(1),
        HEAD_REPORT_LEN_V3 => Some(2),
        HEAD_REPORT_LEN_V4 => Some(3),
        HEAD_REPORT_LEN_V5 => Some(4),
        _ => None,
    }
}

pub fn encode_head_report_response(r: Option<&[u8]>) -> anyhow::Result<Vec<u8>> {
    match r {
        None => Ok(vec![0]),
        Some(b) => {
            let Some(flag) = head_report_flag_for(b.len()) else {
                anyhow::bail!(
                    "a head report is {HEAD_REPORT_LEN_V2}, {HEAD_REPORT_LEN_V3}, {HEAD_REPORT_LEN_V4} or {HEAD_REPORT_LEN_V5} bytes, got {}",
                    b.len()
                );
            };
            let mut v = Vec::with_capacity(1 + b.len());
            v.push(flag);
            v.extend_from_slice(b);
            Ok(v)
        }
    }
}

/// The flag byte: 0 = no report, 1 = a report of [`HEAD_REPORT_LEN_V2`] follows, 2 = one of
/// [`HEAD_REPORT_LEN_V3`], 3 = one of [`HEAD_REPORT_LEN_V4`], 4 = one of [`HEAD_REPORT_LEN_V5`]. Anything
/// else is malformed.
pub fn head_report_flag(b: u8) -> anyhow::Result<Option<usize>> {
    match b {
        0 => Ok(None),
        1 => Ok(Some(HEAD_REPORT_LEN_V2)),
        2 => Ok(Some(HEAD_REPORT_LEN_V3)),
        3 => Ok(Some(HEAD_REPORT_LEN_V4)),
        4 => Ok(Some(HEAD_REPORT_LEN_V5)),
        x => anyhow::bail!("head report flag {x}"),
    }
}

#[derive(Debug, Clone, Default)]
pub struct HeadReportCodec;

#[async_trait::async_trait]
impl libp2p::request_response::Codec for HeadReportCodec {
    type Protocol = StreamProtocol;
    type Request = [u8; HEAD_REPORT_CHALLENGE_LEN];
    type Response = HeadReportResponse;

    async fn read_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<[u8; HEAD_REPORT_CHALLENGE_LEN]>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut b = [0u8; HEAD_REPORT_CHALLENGE_LEN];
        io.read_exact(&mut b).await?;
        Ok(b)
    }

    async fn read_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
    ) -> io::Result<HeadReportResponse>
    where
        T: AsyncRead + Unpin + Send,
    {
        let mut f = [0u8; 1];
        io.read_exact(&mut f).await?;
        let Some(n) = head_report_flag(f[0]).map_err(invalid)? else {
            return Ok(None);
        };
        let mut body = vec![0u8; n];
        io.read_exact(&mut body).await?;
        Ok(Some(body))
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        challenge: [u8; HEAD_REPORT_CHALLENGE_LEN],
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&challenge).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        res: HeadReportResponse,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = encode_head_report_response(res.as_deref()).map_err(invalid)?;
        io.write_all(&bytes).await?;
        io.close().await
    }
}

/// What the network hands to the log loop: a parsed log message and its signed member author.
#[derive(Debug, Clone)]
pub struct LogInbound {
    pub author: libp2p::PeerId,
    pub msg: crate::log_wire::Parsed,
}

/// The file this node serves for (`kind`, `seq`), read bounded from the store directory (no shared lock
/// with the writer: files are only ever renamed into place whole).
pub fn served(store_dir: &Path, kind: FetchKind, seq: u64) -> FetchResponse {
    let (ext, cap) = match kind {
        FetchKind::Record => ("rec", MAX_REC_FILE),
        FetchKind::Cert => ("cert", MAX_CERT_FILE),
    };
    let p = store_dir.join(format!("{seq:020}.{ext}"));
    match std::fs::metadata(&p) {
        Ok(m) if m.len() > 0 && m.len() <= cap as u64 => std::fs::read(&p).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::futures::io::Cursor;
    use libp2p::request_response::Codec;

    fn proto() -> StreamProtocol {
        fetch_protocol("rTest").unwrap()
    }

    #[tokio::test]
    async fn requests_and_responses_round_trip() {
        let mut c = LogFetchCodec;
        let mut buf = Cursor::new(Vec::new());
        c.write_request(&proto(), &mut buf, (FetchKind::Cert, 77))
            .await
            .unwrap();
        let mut r = Cursor::new(buf.into_inner());
        assert_eq!(
            c.read_request(&proto(), &mut r).await.unwrap(),
            (FetchKind::Cert, 77)
        );

        for res in [None, Some(vec![1u8, 2, 3])] {
            let mut buf = Cursor::new(Vec::new());
            c.write_response(&proto(), &mut buf, res.clone())
                .await
                .unwrap();
            let mut r = Cursor::new(buf.into_inner());
            assert_eq!(c.read_response(&proto(), &mut r).await.unwrap(), res);
        }
    }

    #[tokio::test]
    async fn head_reports_round_trip_and_bad_shapes_are_refused() {
        let mut c = HeadReportCodec;
        let p = head_report_protocol("rTest").unwrap();
        let mut buf = Cursor::new(Vec::new());
        c.write_request(&p, &mut buf, [7u8; 32]).await.unwrap();
        let mut r = Cursor::new(buf.into_inner());
        assert_eq!(c.read_request(&p, &mut r).await.unwrap(), [7u8; 32]);
        // both lengths round-trip, each under its own flag (an earlier orchestrator reads flag 1)
        for (res, flag) in [
            (None, 0u8),
            (Some(vec![9u8; HEAD_REPORT_LEN_V2]), 1),
            (Some(vec![9u8; HEAD_REPORT_LEN_V3]), 2),
            (Some(vec![9u8; HEAD_REPORT_LEN_V4]), 3),
            (Some(vec![9u8; HEAD_REPORT_LEN_V5]), 4),
        ] {
            if let Some(b) = &res {
                assert!(head_report_len_ok(b.len()), "{} bytes", b.len());
            }
            let mut buf = Cursor::new(Vec::new());
            c.write_response(&p, &mut buf, res.clone()).await.unwrap();
            let bytes = buf.into_inner();
            assert_eq!(bytes[0], flag);
            let mut r = Cursor::new(bytes);
            assert_eq!(c.read_response(&p, &mut r).await.unwrap(), res);
        }
        // a report of any other length is never written
        for n in [
            HEAD_REPORT_LEN_V2 - 1,
            HEAD_REPORT_LEN_V2 + 1,
            HEAD_REPORT_LEN_V3 - 1,
            HEAD_REPORT_LEN_V3 + 1,
            HEAD_REPORT_LEN_V4 - 1,
            HEAD_REPORT_LEN_V5 + 1,
        ] {
            assert!(!head_report_len_ok(n));
            let mut buf = Cursor::new(Vec::new());
            assert!(c
                .write_response(&p, &mut buf, Some(vec![9u8; n]))
                .await
                .is_err());
        }
        // an unknown flag is malformed; a short body is an error, never a short report
        let mut bad = vec![5u8];
        bad.extend_from_slice(&[0u8; HEAD_REPORT_LEN_V5]);
        let mut r = Cursor::new(bad);
        assert!(
            c.read_response(&p, &mut r).await.is_err(),
            "flag 5 with a full body"
        );
        for (flag, n) in [
            (1u8, HEAD_REPORT_LEN_V2),
            (2, HEAD_REPORT_LEN_V3),
            (3, HEAD_REPORT_LEN_V4),
            (4, HEAD_REPORT_LEN_V5),
        ] {
            let mut short = vec![flag];
            short.extend_from_slice(&[0u8; HEAD_REPORT_LEN_V5][..n - 1]);
            let mut r = Cursor::new(short);
            assert!(c.read_response(&p, &mut r).await.is_err(), "flag {flag}");
        }
        // flag 1 with a long body reads exactly the short report (the stream is bounded by the flag)
        let mut long = vec![1u8];
        long.extend_from_slice(&[4u8; HEAD_REPORT_LEN_V3]);
        let mut r = Cursor::new(long);
        assert_eq!(
            c.read_response(&p, &mut r).await.unwrap(),
            Some(vec![4u8; HEAD_REPORT_LEN_V2])
        );
        // a short challenge is an error
        let mut r = Cursor::new(vec![0u8; 31]);
        assert!(c.read_request(&p, &mut r).await.is_err());
        assert_ne!(p, proto(), "its own protocol name");
    }

    /// The promise a v5 report carries: its head (seq BE at 0, chain at 16..48) when MAY_SIGN (offset
    /// 136) is 0; nothing for MAY_SIGN 1 or for an earlier report length.
    #[test]
    fn a_v5_report_with_may_sign_0_names_its_promised_head() {
        let mut r = vec![0u8; HEAD_REPORT_LEN_V5];
        r[..8].copy_from_slice(&7u64.to_be_bytes());
        r[8..16].copy_from_slice(&3u64.to_be_bytes());
        r[16..48].copy_from_slice(&[0xab; 32]);
        r[136] = 0;
        assert_eq!(head_report_promise(&r), Some((7, [0xab; 32])));
        r[136] = 1;
        assert_eq!(head_report_promise(&r), None, "MAY_SIGN 1 promises nothing");
        let mut v4 = r[..HEAD_REPORT_LEN_V4].to_vec();
        v4[..8].copy_from_slice(&7u64.to_be_bytes());
        assert_eq!(
            head_report_promise(&v4),
            None,
            "a v4 report has no MAY_SIGN"
        );
        assert_eq!(head_report_promise(&[]), None);
    }

    #[tokio::test]
    async fn nack_requests_and_responses_round_trip_and_are_bounded() {
        let mut c = NackCodec;
        let p = nack_protocol("rTest").unwrap();
        assert_ne!(p, proto(), "its own protocol name");
        let req = NackRequest {
            batch: vec![5u8; 300],
            sig_bundle: vec![6u8; 106],
        };
        let mut buf = Cursor::new(Vec::new());
        c.write_request(&p, &mut buf, req.clone()).await.unwrap();
        let bytes = buf.into_inner();
        let mut r = Cursor::new(bytes.clone());
        assert_eq!(c.read_request(&p, &mut r).await.unwrap(), req);
        // a trailing byte, a short body, an empty or oversized field are refused
        let mut long = bytes.clone();
        long.push(0);
        assert!(c.read_request(&p, &mut Cursor::new(long)).await.is_err());
        let short = bytes[..bytes.len() - 1].to_vec();
        assert!(c.read_request(&p, &mut Cursor::new(short)).await.is_err());
        for (bl, sl) in [
            (0u32, 4u32),
            (4, 0),
            (u32::try_from(NACK_REQ_MAX_BATCH + 1).unwrap(), 4),
        ] {
            // only the header exists: a reader that trusted the length would wait for the body
            let mut b = bl.to_be_bytes().to_vec();
            if bl > 0 && bl as usize <= NACK_REQ_MAX_BATCH {
                b.extend(vec![1u8; bl as usize]);
                b.extend_from_slice(&sl.to_be_bytes());
            }
            assert!(
                c.read_request(&p, &mut Cursor::new(b)).await.is_err(),
                "{bl}/{sl}"
            );
        }
        let mut b = 4u32.to_be_bytes().to_vec();
        b.extend([1u8; 4]);
        b.extend_from_slice(&u32::try_from(NACK_REQ_MAX_SIG + 1).unwrap().to_be_bytes());
        assert!(c.read_request(&p, &mut Cursor::new(b)).await.is_err());
        // a request this node would never send is not written either
        for bad in [
            NackRequest {
                batch: vec![],
                sig_bundle: vec![1],
            },
            NackRequest {
                batch: vec![1; NACK_REQ_MAX_BATCH + 1],
                sig_bundle: vec![1],
            },
            NackRequest {
                batch: vec![1],
                sig_bundle: vec![1; NACK_REQ_MAX_SIG + 1],
            },
        ] {
            assert!(c
                .write_request(&p, &mut Cursor::new(Vec::new()), bad)
                .await
                .is_err());
        }
        for res in [
            NackResponse::None,
            NackResponse::Refused(-244),
            NackResponse::Nack(vec![7u8; crate::log_client::NACK_LEN]),
        ] {
            let mut buf = Cursor::new(Vec::new());
            c.write_response(&p, &mut buf, res.clone()).await.unwrap();
            let mut r = Cursor::new(buf.into_inner());
            assert_eq!(c.read_response(&p, &mut r).await.unwrap(), res);
        }
        assert!(c
            .write_response(
                &p,
                &mut Cursor::new(Vec::new()),
                NackResponse::Nack(vec![7u8; crate::log_client::NACK_LEN - 1])
            )
            .await
            .is_err());
        let mut r = Cursor::new(vec![3u8; 300]);
        assert!(c.read_response(&p, &mut r).await.is_err(), "unknown flag");
        let mut short = vec![NACK_FLAG_NACK];
        short.extend([0u8; 205]);
        assert!(c.read_response(&p, &mut Cursor::new(short)).await.is_err());
        let mut long = vec![NACK_FLAG_NACK];
        long.extend([4u8; 300]);
        assert_eq!(
            c.read_response(&p, &mut Cursor::new(long)).await.unwrap(),
            NackResponse::Nack(vec![4u8; 206]),
            "the flag bounds the read"
        );
    }

    #[tokio::test]
    async fn an_oversized_response_is_refused_from_its_header_before_the_body_is_read() {
        let mut c = LogFetchCodec;
        let n = u32::try_from(MAX_REC_FILE + 1).unwrap().to_be_bytes();
        // Only the 5-byte header exists: if the reader trusted the length it would wait for the body
        // (or allocate it) and fail differently.
        let mut r = Cursor::new(vec![0, n[0], n[1], n[2], n[3]]);
        let e = c.read_response(&proto(), &mut r).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        // A body shorter than its header says is an error, not a short record.
        let mut short = Cursor::new(vec![0, 0, 0, 0, 9, 1, 2]);
        assert!(c.read_response(&proto(), &mut short).await.is_err());
        // A request of the wrong magic.
        let mut bad = Cursor::new(b"XXXX\0\0\0\0\0\0\0\0\x01".to_vec());
        assert_eq!(
            c.read_request(&proto(), &mut bad).await.unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn the_protocol_is_per_cluster() {
        assert_ne!(fetch_protocol("rA").unwrap(), fetch_protocol("rB").unwrap());
        assert_eq!(
            fetch_protocol("rA").unwrap().as_ref(),
            "/perp-dex/rA/log-fetch/1"
        );
    }

    #[test]
    fn served_records_are_bounded_reads_of_whole_files() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(served(d.path(), FetchKind::Record, 1), None);
        let p = d.path().join(format!("{:020}.rec", 1));
        std::fs::write(&p, b"abc").unwrap();
        assert_eq!(
            served(d.path(), FetchKind::Record, 1),
            Some(b"abc".to_vec())
        );
        std::fs::write(&p, b"").unwrap();
        assert_eq!(
            served(d.path(), FetchKind::Record, 1),
            None,
            "an empty file is not served"
        );
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(MAX_REC_FILE as u64 + 1).unwrap();
        assert_eq!(
            served(d.path(), FetchKind::Record, 1),
            None,
            "an oversized file is not served"
        );
    }
}

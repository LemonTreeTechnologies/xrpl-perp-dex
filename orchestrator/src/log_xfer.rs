//! #225 10d-1d O-c: the state transfer between members, as the hosts carry it.
//!
//! A member that can no longer follow (its batch was orphaned, its view is in the minority, its enclave
//! fenced itself) takes the cluster's CERTIFIED state from another member instead of waiting for an
//! operator. Every decision is in the two enclaves:
//! - the sender's enclave encrypts only to a key its OWN enclave attested (a report over the receiver's
//!   ephemeral key and the sender's fresh challenge, strict self-measurement);
//! - it exports only a view a quorum certified at its head;
//! - the receiver's enclave installs only forward, under a quorum certificate, after checking the
//!   stream digest. It seals before it answers.
//!
//! The hosts only move bytes over one request/response protocol with three requests:
//! - `Hello` → the sender's challenge, its report target info (same-platform LA) and its head seq;
//! - `Export` → the receiver's eph key, binding, evidence → the header, its signature and the certificate;
//! - `Chunk` → one sealed chunk.
//!
//! A host that lies can only make the transfer fail. The sender never serves while it is the producing
//! leader (a transfer must not compete with the batch loop).

use std::io;
use std::path::PathBuf;

use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use libp2p::futures::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use libp2p::{PeerId, StreamProtocol};
use tokio::sync::{mpsc, oneshot};

use crate::log_client::{LogError, XferEvidence, XferExported, XferOpened, XFER_HEADER_LEN};
use crate::log_store::Cert;

const REQ_MAGIC: &[u8; 4] = b"PLX1";
const REQ_HELLO: u8 = 0;
const REQ_EXPORT: u8 = 1;
const REQ_CHUNK: u8 = 2;
const EV_QUOTE: u8 = 0;
const EV_LA: u8 = 1;
/// A request: an export carries a DCAP quote (a few KiB) and a one-entry bundle.
pub const MAX_XFER_REQ: usize = 64 * 1024;
/// `perp_log_xfer.h` PERP_LOG_XFER_CHUNK_MAX.
pub const XFER_CHUNK_MAX: usize = 1 << 20;
/// A response: the largest is a chunk (tag + ciphertext).
pub const MAX_XFER_RESP: usize = 16 + XFER_CHUNK_MAX;
const TARGET_INFO_LEN: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XferReq {
    Hello,
    Export {
        eph_pub: Vec<u8>,
        binding: Vec<u8>,
        evidence: XferEvidence,
    },
    Chunk {
        transfer_id: [u8; 32],
        index: u32,
    },
}

/// The sender's answer to `Hello`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    pub challenge: [u8; 32],
    pub target_info: Vec<u8>,
    pub head_seq: u64,
}

/// The sender's answer to `Export`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exported {
    pub header: Vec<u8>,
    pub header_sig: Vec<u8>,
    pub cert: Cert,
}

/// The fields of a transfer header the hosts act on (`perp_log_xfer.cpp` encoding, big-endian).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderView {
    pub transfer_id: [u8; 32],
    pub seq: u64,
    pub term: u64,
    pub chain_hash: [u8; 32],
    pub view: [u8; 32],
    pub chunks: u32,
}

pub fn parse_header(h: &[u8]) -> Result<HeaderView> {
    ensure!(
        h.len() == XFER_HEADER_LEN,
        "transfer header of {} bytes",
        h.len()
    );
    let b8 = |o: usize| u64::from_be_bytes(h[o..o + 8].try_into().expect("8 bytes"));
    Ok(HeaderView {
        transfer_id: h[..32].try_into().expect("32"),
        seq: b8(32),
        term: b8(40),
        chain_hash: h[48..80].try_into().expect("32"),
        view: h[80..112].try_into().expect("32"),
        chunks: u32::from_be_bytes(h[112..116].try_into().expect("4")),
    })
}

fn put_blob(v: &mut Vec<u8>, b: &[u8]) -> Result<()> {
    v.extend_from_slice(&u32::try_from(b.len()).context("length")?.to_be_bytes());
    v.extend_from_slice(b);
    Ok(())
}

struct Rd<'a>(&'a [u8]);
impl<'a> Rd<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(self.0.len() >= n, "truncated");
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().expect("4")))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_be_bytes(self.take(8)?.try_into().expect("8")))
    }
    fn blob(&mut self, cap: usize) -> Result<&'a [u8]> {
        let n = self.u32()? as usize;
        ensure!(n <= cap, "field of {n} bytes over {cap}");
        self.take(n)
    }
    fn done(&self) -> Result<()> {
        ensure!(self.0.is_empty(), "{} trailing bytes", self.0.len());
        Ok(())
    }
}

pub fn encode_req(r: &XferReq) -> Result<Vec<u8>> {
    let mut v = REQ_MAGIC.to_vec();
    match r {
        XferReq::Hello => v.push(REQ_HELLO),
        XferReq::Export {
            eph_pub,
            binding,
            evidence,
        } => {
            ensure!(eph_pub.len() == 33, "eph pub of {} bytes", eph_pub.len());
            v.push(REQ_EXPORT);
            v.extend_from_slice(eph_pub);
            put_blob(&mut v, binding)?;
            let (k, b) = match evidence {
                XferEvidence::Quote(q) => (EV_QUOTE, q),
                XferEvidence::LaReport(r) => (EV_LA, r),
            };
            v.push(k);
            put_blob(&mut v, b)?;
        }
        XferReq::Chunk { transfer_id, index } => {
            v.push(REQ_CHUNK);
            v.extend_from_slice(transfer_id);
            v.extend_from_slice(&index.to_be_bytes());
        }
    }
    ensure!(
        v.len() <= MAX_XFER_REQ,
        "transfer request of {} bytes",
        v.len()
    );
    Ok(v)
}

pub fn decode_req(b: &[u8]) -> Result<XferReq> {
    ensure!(
        b.len() <= MAX_XFER_REQ,
        "transfer request of {} bytes",
        b.len()
    );
    let mut r = Rd(b);
    ensure!(r.take(4)? == REQ_MAGIC, "bad transfer request magic");
    let req = match r.u8()? {
        REQ_HELLO => XferReq::Hello,
        REQ_EXPORT => {
            let eph_pub = r.take(33)?.to_vec();
            let binding = r.blob(MAX_XFER_REQ)?.to_vec();
            let k = r.u8()?;
            let ev = r.blob(MAX_XFER_REQ)?.to_vec();
            let evidence = match k {
                EV_QUOTE => XferEvidence::Quote(ev),
                EV_LA => XferEvidence::LaReport(ev),
                x => bail!("unknown evidence kind {x}"),
            };
            XferReq::Export {
                eph_pub,
                binding,
                evidence,
            }
        }
        REQ_CHUNK => XferReq::Chunk {
            transfer_id: r.take(32)?.try_into().expect("32"),
            index: r.u32()?,
        },
        k => bail!("unknown transfer request {k}"),
    };
    r.done()?;
    Ok(req)
}

pub fn encode_hello(h: &Hello) -> Result<Vec<u8>> {
    ensure!(
        h.target_info.len() == TARGET_INFO_LEN,
        "target info of {} bytes",
        h.target_info.len()
    );
    let mut v = h.challenge.to_vec();
    v.extend_from_slice(&h.target_info);
    v.extend_from_slice(&h.head_seq.to_be_bytes());
    Ok(v)
}

pub fn decode_hello(b: &[u8]) -> Result<Hello> {
    let mut r = Rd(b);
    let h = Hello {
        challenge: r.take(32)?.try_into().expect("32"),
        target_info: r.take(TARGET_INFO_LEN)?.to_vec(),
        head_seq: r.u64()?,
    };
    r.done()?;
    Ok(h)
}

pub fn encode_exported(e: &Exported) -> Result<Vec<u8>> {
    ensure!(
        e.header.len() == XFER_HEADER_LEN,
        "header of {} bytes",
        e.header.len()
    );
    let mut v = e.header.clone();
    put_blob(&mut v, &e.header_sig)?;
    put_blob(&mut v, &e.cert.bundle)?;
    v.extend_from_slice(&e.cert.view);
    Ok(v)
}

pub fn decode_exported(b: &[u8]) -> Result<Exported> {
    let mut r = Rd(b);
    let header = r.take(XFER_HEADER_LEN)?.to_vec();
    let header_sig = r.blob(1024)?.to_vec();
    let bundle = r.blob(64 * 1024)?.to_vec();
    let view = r.take(32)?.try_into().expect("32");
    r.done()?;
    Ok(Exported {
        header,
        header_sig,
        cert: Cert { view, bundle },
    })
}

pub fn encode_chunk(ct: &[u8], tag: &[u8; 16]) -> Result<Vec<u8>> {
    ensure!(
        !ct.is_empty() && ct.len() <= XFER_CHUNK_MAX,
        "chunk of {} bytes",
        ct.len()
    );
    let mut v = tag.to_vec();
    v.extend_from_slice(ct);
    Ok(v)
}

pub fn decode_chunk(b: &[u8]) -> Result<(Vec<u8>, [u8; 16])> {
    ensure!(
        b.len() > 16 && b.len() <= MAX_XFER_RESP,
        "chunk response of {} bytes",
        b.len()
    );
    Ok((b[16..].to_vec(), b[..16].try_into().expect("16")))
}

/// A member signature entry (`pk33 | len | DER`, as an ecall returns it) as a one-entry quorum bundle,
/// through the crate's single bundle producer.
pub fn one_entry_bundle(entry: &[u8]) -> Result<Vec<u8>> {
    ensure!(entry.len() > 34, "signature entry of {} bytes", entry.len());
    let n = entry[33] as usize;
    ensure!(
        entry.len() >= 34 + n,
        "signature entry shorter than its DER"
    );
    Ok(crate::quorum_bundle::build(&[(
        entry[..33].to_vec(),
        entry[34..34 + n].to_vec(),
    )]))
}

// ── the p2p protocol ───────────────────────────────────────────────────

/// A response: `None` when the sender would not serve (leading, fenced, refused by its enclave).
pub type XferResponse = Option<Vec<u8>>;

pub fn protocol(cluster_ns: &str) -> Result<StreamProtocol> {
    StreamProtocol::try_from_owned(format!("/perp-dex/{cluster_ns}/log-xfer/1"))
        .map_err(|e| anyhow::anyhow!("log transfer protocol name: {e}"))
}

fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

async fn read_bounded<T: AsyncRead + Unpin + Send>(io: &mut T, cap: usize) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    io.take(cap as u64 + 1).read_to_end(&mut v).await?;
    if v.len() > cap {
        return Err(invalid(format!("message over {cap} bytes")));
    }
    Ok(v)
}

#[derive(Debug, Clone, Default)]
pub struct XferCodec;

#[async_trait]
impl libp2p::request_response::Codec for XferCodec {
    type Protocol = StreamProtocol;
    type Request = XferReq;
    type Response = XferResponse;

    async fn read_request<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<XferReq>
    where
        T: AsyncRead + Unpin + Send,
    {
        decode_req(&read_bounded(io, MAX_XFER_REQ).await?).map_err(invalid)
    }

    async fn read_response<T>(&mut self, _: &Self::Protocol, io: &mut T) -> io::Result<XferResponse>
    where
        T: AsyncRead + Unpin + Send,
    {
        let b = read_bounded(io, 1 + MAX_XFER_RESP).await?;
        match b.split_first() {
            Some((0, [])) => Ok(None),
            Some((1, body)) if !body.is_empty() => Ok(Some(body.to_vec())),
            _ => Err(invalid("malformed transfer response")),
        }
    }

    async fn write_request<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        r: XferReq,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        io.write_all(&encode_req(&r).map_err(invalid)?).await?;
        io.close().await
    }

    async fn write_response<T>(
        &mut self,
        _: &Self::Protocol,
        io: &mut T,
        r: XferResponse,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        match r {
            None => io.write_all(&[0]).await?,
            Some(b) => {
                if b.is_empty() || b.len() > MAX_XFER_RESP {
                    return Err(invalid("transfer response size"));
                }
                io.write_all(&[1]).await?;
                io.write_all(&b).await?;
            }
        }
        io.close().await
    }
}

/// A member peer's request, handed to the task that asks this node's enclave.
#[derive(Debug)]
pub struct XferAsk {
    pub req: XferReq,
    pub reply: oneshot::Sender<XferResponse>,
}

// ── the enclave and the network, as the transfer sees them ─────────────

#[async_trait]
pub trait XferEnclave: Send + Sync {
    async fn head(&self) -> Result<crate::log_client::Head, LogError>;
    // sender
    async fn xfer_challenge(&self) -> Result<[u8; 32], LogError>;
    async fn target_info(&self) -> Result<Vec<u8>, LogError>;
    async fn xfer_export(
        &self,
        eph_pub: &[u8],
        binding: &[u8],
        evidence: &XferEvidence,
        cert_bundle: &[u8],
    ) -> Result<XferExported, LogError>;
    async fn xfer_chunk(
        &self,
        transfer_id: &[u8; 32],
        index: u32,
    ) -> Result<(Vec<u8>, [u8; 16]), LogError>;
    // receiver
    async fn xfer_open(
        &self,
        challenge: &[u8; 32],
        target_info: Option<&[u8]>,
    ) -> Result<XferOpened, LogError>;
    async fn xfer_put(
        &self,
        header: &[u8],
        header_bundle: &[u8],
        index: u32,
        ct: &[u8],
        tag: &[u8; 16],
    ) -> Result<(), LogError>;
    async fn xfer_install(&self, cert_bundle: &[u8]) -> Result<(), LogError>;
}

#[async_trait]
pub trait XferNet: Send + Sync {
    async fn xfer(&self, peer: PeerId, req: XferReq) -> Result<XferResponse>;
}

// ── the sender ─────────────────────────────────────────────────────────

/// Answer one request from a member peer. `None` refuses it (the requester tries another member).
pub async fn serve_one(
    enclave: &dyn XferEnclave,
    store_dir: &std::path::Path,
    leading: bool,
    req: XferReq,
) -> XferResponse {
    if leading {
        return None;
    }
    let r: Result<Vec<u8>> = async {
        match req {
            XferReq::Hello => {
                let head = enclave.head().await?;
                ensure!(!head.fenced, "this node is fenced");
                let challenge = enclave.xfer_challenge().await?;
                let target_info = enclave.target_info().await?;
                encode_hello(&Hello {
                    challenge,
                    target_info,
                    head_seq: head.seq,
                })
            }
            XferReq::Export {
                eph_pub,
                binding,
                evidence,
            } => {
                let head = enclave.head().await?;
                let file = crate::log_transport::served(
                    store_dir,
                    crate::log_wire::FetchKind::Cert,
                    head.seq,
                )
                .with_context(|| {
                    format!("no certificate stored for this node's head {}", head.seq)
                })?;
                let cert = crate::log_store::decode_cert(&file, head.seq)?;
                let e = enclave
                    .xfer_export(&eph_pub, &binding, &evidence, &cert.bundle)
                    .await?;
                encode_exported(&Exported {
                    header: e.header,
                    header_sig: e.header_sig,
                    cert,
                })
            }
            XferReq::Chunk { transfer_id, index } => {
                let (ct, tag) = enclave.xfer_chunk(&transfer_id, index).await?;
                encode_chunk(&ct, &tag)
            }
        }
    }
    .await;
    match r {
        Ok(b) => Some(b),
        Err(e) => {
            tracing::warn!("state transfer request refused: {e:#}");
            None
        }
    }
}

/// Serve member peers' transfer requests until the channel closes. `leading` is read per request.
pub async fn serve(
    enclave: &dyn XferEnclave,
    store_dir: PathBuf,
    leading: impl Fn() -> bool + Send,
    mut asks: mpsc::Receiver<XferAsk>,
) {
    while let Some(a) = asks.recv().await {
        let r = serve_one(enclave, &store_dir, leading(), a.req).await;
        let _ = a.reply.send(r);
    }
}

// ── the receiver ───────────────────────────────────────────────────────

/// What a successful transfer installed, and from whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    pub peer: PeerId,
    pub seq: u64,
    pub term: u64,
    pub chain_hash: [u8; 32],
    pub cert: Cert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XferFail {
    /// No member is ahead of this node yet (every enclave answered "not forward"): wait for the cluster
    /// to certify a later head.
    NotAhead,
    /// Every member failed; the last reason.
    Failed(String),
}

fn refused_with(e: &LogError, code: i64) -> bool {
    matches!(e, LogError::Enclave(crate::log_client::LogOutcome::Refused(c)) if *c == code)
}

async fn from_peer(
    enclave: &dyn XferEnclave,
    net: &dyn XferNet,
    peer: PeerId,
    same_platform: bool,
) -> Result<Installed, (bool, String)> {
    let fail = |e: String| (false, e);
    let hello = net
        .xfer(peer, XferReq::Hello)
        .await
        .map_err(|e| fail(format!("hello: {e:#}")))?
        .ok_or_else(|| fail("hello refused".into()))?;
    let hello = decode_hello(&hello).map_err(|e| fail(format!("hello: {e:#}")))?;
    let opened = enclave
        .xfer_open(
            &hello.challenge,
            same_platform.then_some(&hello.target_info[..]),
        )
        .await
        .map_err(|e| fail(format!("open: {e}")))?;
    let binding =
        one_entry_bundle(&opened.binding_sig).map_err(|e| fail(format!("binding: {e:#}")))?;
    let exp = net
        .xfer(
            peer,
            XferReq::Export {
                eph_pub: opened.eph_pub,
                binding,
                evidence: opened.evidence,
            },
        )
        .await
        .map_err(|e| fail(format!("export: {e:#}")))?
        .ok_or_else(|| fail("export refused".into()))?;
    let exp = decode_exported(&exp).map_err(|e| fail(format!("export: {e:#}")))?;
    let h = parse_header(&exp.header).map_err(|e| fail(format!("{e:#}")))?;
    if h.view != exp.cert.view {
        return Err(fail(
            "the certificate is over another view than the header's".into(),
        ));
    }
    let hb = one_entry_bundle(&exp.header_sig).map_err(|e| fail(format!("header sig: {e:#}")))?;
    for i in 0..h.chunks {
        let c = net
            .xfer(
                peer,
                XferReq::Chunk {
                    transfer_id: h.transfer_id,
                    index: i,
                },
            )
            .await
            .map_err(|e| fail(format!("chunk {i}: {e:#}")))?
            .ok_or_else(|| fail(format!("chunk {i} refused")))?;
        let (ct, tag) = decode_chunk(&c).map_err(|e| fail(format!("chunk {i}: {e:#}")))?;
        enclave
            .xfer_put(&exp.header, &hb, i, &ct, &tag)
            .await
            .map_err(|e| fail(format!("put {i}: {e}")))?;
    }
    match enclave.xfer_install(&exp.cert.bundle).await {
        Ok(()) => Ok(Installed {
            peer,
            seq: h.seq,
            term: h.term,
            chain_hash: h.chain_hash,
            cert: exp.cert,
        }),
        Err(e) => Err((
            refused_with(&e, crate::log_client::rc::XFER_BACKWARD),
            format!("install: {e}"),
        )),
    }
}

/// Take the certified state from the first member that gives it. `same_platform`: the members share
/// this machine (SIM), so the evidence is an LA report to the sender; otherwise a DCAP quote.
pub async fn recover(
    enclave: &dyn XferEnclave,
    net: &dyn XferNet,
    peers: &[PeerId],
    same_platform: bool,
) -> Result<Installed, XferFail> {
    let mut last = String::from("no member peers");
    let mut not_ahead = 0usize;
    for &p in peers {
        match from_peer(enclave, net, p, same_platform).await {
            Ok(i) => {
                tracing::info!(peer = %p, seq = i.seq, term = i.term, "state transfer installed the certified view");
                return Ok(i);
            }
            Err((backward, e)) => {
                tracing::warn!(peer = %p, "state transfer: {e}");
                not_ahead += usize::from(backward);
                last = e;
            }
        }
    }
    if not_ahead > 0 && not_ahead == peers.len() {
        return Err(XferFail::NotAhead);
    }
    Err(XferFail::Failed(last))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_client::{Head, LogOutcome};
    use std::sync::Mutex;

    fn header(seq: u64, view: [u8; 32], chunks: u32) -> Vec<u8> {
        let mut h = vec![0u8; XFER_HEADER_LEN];
        h[..32].copy_from_slice(&[7u8; 32]);
        h[32..40].copy_from_slice(&seq.to_be_bytes());
        h[40..48].copy_from_slice(&2u64.to_be_bytes());
        h[48..80].copy_from_slice(&[9u8; 32]);
        h[80..112].copy_from_slice(&view);
        h[112..116].copy_from_slice(&chunks.to_be_bytes());
        h
    }

    fn entry() -> Vec<u8> {
        let mut e = vec![2u8; 33];
        e.push(8);
        e.extend_from_slice(&[0x30; 8]);
        e
    }

    #[test]
    fn requests_round_trip_and_refuse_trailing_bytes() {
        for r in [
            XferReq::Hello,
            XferReq::Export {
                eph_pub: vec![3u8; 33],
                binding: vec![1, 2, 3],
                evidence: XferEvidence::Quote(vec![4u8; 4000]),
            },
            XferReq::Export {
                eph_pub: vec![3u8; 33],
                binding: vec![1],
                evidence: XferEvidence::LaReport(vec![5u8; 432]),
            },
            XferReq::Chunk {
                transfer_id: [8u8; 32],
                index: 3,
            },
        ] {
            let mut b = encode_req(&r).unwrap();
            assert_eq!(decode_req(&b).unwrap(), r);
            b.push(0);
            assert!(decode_req(&b).is_err(), "a trailing byte is refused");
        }
        assert!(decode_req(b"PLX2\x00").is_err());
        assert!(decode_req(b"PLX1\x07").is_err());
    }

    #[test]
    fn responses_round_trip() {
        let h = Hello {
            challenge: [1u8; 32],
            target_info: vec![2u8; 512],
            head_seq: 42,
        };
        assert_eq!(decode_hello(&encode_hello(&h).unwrap()).unwrap(), h);
        let e = Exported {
            header: header(5, [4u8; 32], 2),
            header_sig: entry(),
            cert: Cert {
                view: [4u8; 32],
                bundle: vec![9u8; 200],
            },
        };
        assert_eq!(decode_exported(&encode_exported(&e).unwrap()).unwrap(), e);
        let (ct, tag) = decode_chunk(&encode_chunk(&[5u8; 100], &[6u8; 16]).unwrap()).unwrap();
        assert_eq!((ct, tag), (vec![5u8; 100], [6u8; 16]));
        let p = parse_header(&e.header).unwrap();
        assert_eq!((p.seq, p.term, p.chunks, p.view), (5, 2, 2, [4u8; 32]));
    }

    #[test]
    fn a_signature_entry_becomes_a_one_entry_bundle() {
        let b = one_entry_bundle(&entry()).unwrap();
        assert_eq!(&b[..8], &[1, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&b[8..], &entry()[..]);
        assert!(
            one_entry_bundle(&entry()[..40]).is_err(),
            "shorter than its DER length"
        );
    }

    #[tokio::test]
    async fn the_codec_bounds_both_directions() {
        use libp2p::futures::io::Cursor;
        use libp2p::request_response::Codec;
        let p = protocol("rTest").unwrap();
        let mut c = XferCodec;
        let mut buf = Cursor::new(Vec::new());
        c.write_response(&p, &mut buf, Some(vec![1u8; 10]))
            .await
            .unwrap();
        let mut r = Cursor::new(buf.into_inner());
        assert_eq!(
            c.read_response(&p, &mut r).await.unwrap(),
            Some(vec![1u8; 10])
        );
        let mut over = vec![1u8];
        over.extend(vec![0u8; MAX_XFER_RESP + 1]);
        assert!(c.read_response(&p, &mut Cursor::new(over)).await.is_err());
        let mut big = REQ_MAGIC.to_vec();
        big.extend(vec![0u8; MAX_XFER_REQ]);
        assert!(c.read_request(&p, &mut Cursor::new(big)).await.is_err());
    }

    // A two-enclave model: the sender's chunks are the stream itself, the receiver records what it got.
    struct Fake {
        fenced: bool,
        seq: u64,
        install: Mutex<Option<i64>>,
        got: Mutex<Vec<(u32, Vec<u8>)>>,
        installed: Mutex<Option<Vec<u8>>>,
        opened_with_ti: Mutex<Option<bool>>,
    }

    impl Fake {
        fn new(seq: u64) -> Self {
            Self {
                fenced: false,
                seq,
                install: Mutex::new(None),
                got: Mutex::new(vec![]),
                installed: Mutex::new(None),
                opened_with_ti: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl XferEnclave for Fake {
        async fn head(&self) -> Result<Head, LogError> {
            Ok(Head {
                seq: self.seq,
                t_batch: 0,
                chain_hash: [9u8; 32],
                term: 2,
                fenced: self.fenced,
                on: true,
            })
        }
        async fn xfer_challenge(&self) -> Result<[u8; 32], LogError> {
            Ok([1u8; 32])
        }
        async fn target_info(&self) -> Result<Vec<u8>, LogError> {
            Ok(vec![2u8; 512])
        }
        async fn xfer_export(
            &self,
            eph: &[u8],
            binding: &[u8],
            ev: &XferEvidence,
            cert: &[u8],
        ) -> Result<XferExported, LogError> {
            assert_eq!(eph, &[3u8; 33][..]);
            assert_eq!(binding, &one_entry_bundle(&entry()).unwrap()[..]);
            assert_eq!(ev, &XferEvidence::LaReport(vec![4u8; 432]));
            assert_eq!(
                cert,
                &[0xCCu8; 70][..],
                "the certificate stored for the head"
            );
            Ok(XferExported {
                header: header(self.seq, [4u8; 32], 2),
                header_sig: entry(),
            })
        }
        async fn xfer_chunk(&self, _: &[u8; 32], i: u32) -> Result<(Vec<u8>, [u8; 16]), LogError> {
            Ok((vec![i as u8 + 1; 10], [0u8; 16]))
        }
        async fn xfer_open(
            &self,
            ch: &[u8; 32],
            ti: Option<&[u8]>,
        ) -> Result<XferOpened, LogError> {
            assert_eq!(ch, &[1u8; 32]);
            *self.opened_with_ti.lock().unwrap() = Some(ti.is_some());
            Ok(XferOpened {
                eph_pub: vec![3u8; 33],
                binding_sig: entry(),
                evidence: XferEvidence::LaReport(vec![4u8; 432]),
            })
        }
        async fn xfer_put(
            &self,
            _: &[u8],
            hb: &[u8],
            i: u32,
            ct: &[u8],
            _: &[u8; 16],
        ) -> Result<(), LogError> {
            assert_eq!(hb, &one_entry_bundle(&entry()).unwrap()[..]);
            self.got.lock().unwrap().push((i, ct.to_vec()));
            Ok(())
        }
        async fn xfer_install(&self, cert: &[u8]) -> Result<(), LogError> {
            if let Some(c) = *self.install.lock().unwrap() {
                return Err(LogError::Enclave(LogOutcome::Refused(c)));
            }
            *self.installed.lock().unwrap() = Some(cert.to_vec());
            Ok(())
        }
    }

    /// The network: each peer is a sender enclave served through `serve_one` over a real store dir.
    struct Peers {
        senders: Vec<(PeerId, Fake, tempfile::TempDir, bool)>,
    }

    #[async_trait]
    impl XferNet for Peers {
        async fn xfer(&self, peer: PeerId, req: XferReq) -> Result<XferResponse> {
            let (_, e, d, leading) = self
                .senders
                .iter()
                .find(|s| s.0 == peer)
                .context("unknown peer")?;
            let req = decode_req(&encode_req(&req)?)?;
            Ok(serve_one(e, d.path(), *leading, req).await)
        }
    }

    fn sender(seq: u64, leading: bool) -> (PeerId, Fake, tempfile::TempDir, bool) {
        let d = tempfile::tempdir().unwrap();
        let mut st = crate::log_store::LogStore::open(d.path()).unwrap();
        let rec = crate::log_store::LogRecord {
            seq,
            chain_hash: [9u8; 32],
            market_id: 0,
            batch: vec![1u8; 4],
            quote_blob: vec![1u8; 4],
            side_blobs: vec![],
            sig_bundle: vec![1u8; 8],
        };
        st.put(&rec).unwrap();
        st.put_cert(
            seq,
            &Cert {
                view: [4u8; 32],
                bundle: vec![0xCCu8; 70],
            },
        )
        .unwrap();
        (PeerId::random(), Fake::new(seq), d, leading)
    }

    #[tokio::test]
    async fn a_transfer_runs_end_to_end_through_the_wire_and_skips_the_leader() {
        let net = Peers {
            senders: vec![sender(7, true), sender(7, false)],
        };
        let peers: Vec<_> = net.senders.iter().map(|s| s.0).collect();
        let me = Fake::new(5);
        let i = recover(&me, &net, &peers, true).await.unwrap();
        assert_eq!(i.peer, peers[1], "the producing leader never serves");
        assert_eq!((i.seq, i.term, i.chain_hash), (7, 2, [9u8; 32]));
        assert_eq!(
            *me.opened_with_ti.lock().unwrap(),
            Some(true),
            "same platform: an LA report"
        );
        assert_eq!(
            *me.got.lock().unwrap(),
            vec![(0, vec![1u8; 10]), (1, vec![2u8; 10])]
        );
        assert_eq!(
            me.installed.lock().unwrap().as_deref(),
            Some(&[0xCCu8; 70][..])
        );
    }

    #[tokio::test]
    async fn cross_machine_the_receiver_quotes_instead() {
        let net = Peers {
            senders: vec![sender(7, false)],
        };
        let me = Fake::new(5);
        recover(&me, &net, &[net.senders[0].0], false)
            .await
            .unwrap();
        assert_eq!(*me.opened_with_ti.lock().unwrap(), Some(false));
    }

    #[tokio::test]
    async fn a_fenced_sender_does_not_serve_and_backward_everywhere_is_not_ahead() {
        let mut s = sender(7, false);
        s.1.fenced = true;
        let net = Peers { senders: vec![s] };
        let me = Fake::new(5);
        assert!(matches!(
            recover(&me, &net, &[net.senders[0].0], true).await,
            Err(XferFail::Failed(_))
        ));

        let net = Peers {
            senders: vec![sender(5, false), sender(5, false)],
        };
        let peers: Vec<_> = net.senders.iter().map(|s| s.0).collect();
        let me = Fake::new(5);
        *me.install.lock().unwrap() = Some(crate::log_client::rc::XFER_BACKWARD);
        assert_eq!(
            recover(&me, &net, &peers, true).await,
            Err(XferFail::NotAhead)
        );
        *me.install.lock().unwrap() = Some(crate::log_client::rc::XFER_CERT);
        assert!(matches!(
            recover(&me, &net, &peers, true).await,
            Err(XferFail::Failed(_))
        ));
    }

    #[tokio::test]
    async fn a_sender_without_a_certificate_at_its_head_refuses_the_export() {
        let (id, mut e, d, l) = sender(7, false);
        e.seq = 8; // its head moved past the last certificate it stored
        let net = Peers {
            senders: vec![(id, e, d, l)],
        };
        let me = Fake::new(5);
        let r = recover(&me, &net, &[id], true).await;
        assert!(
            matches!(r, Err(XferFail::Failed(ref s)) if s.contains("export refused")),
            "{r:?}"
        );
        assert!(me.installed.lock().unwrap().is_none());
    }
}

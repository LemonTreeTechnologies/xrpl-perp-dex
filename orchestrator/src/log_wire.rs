//! Wire pieces of the replicated-log transport, kept free of networking so each rule is testable.
//!
//! - Gossip carries only small headers: an [`LogGossip::Announce`] of a stored record (seq, chain hash,
//!   exact length, SHA-256 of the record file) and [`LogGossip::Applied`] shares. Record bodies move by
//!   request-response, which is also the catch-up path.
//! - A fetched body is checked against the announced length and hash BEFORE it is decoded, stored or
//!   given to the enclave; a mismatch means "try another peer", never "use it".
//! - Fetching is bounded: a fixed number of attempts over distinct peers.
//! - APPLIED shares are collected per (seq, chain hash, view digest) and assembled into the enclave's
//!   quorum bundle; a share for a different chain hash at the same seq is reported and never mixed in;
//!   a share for a different view at the same (seq, chain hash) is reported and kept apart, so one
//!   diverged member cannot keep the others from certifying.
#![allow(dead_code)]

use crate::log_store::{decode_record, Durable, LogRecord, MAX_REC_FILE};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

/// Largest gossip header accepted (the headers are a few hundred bytes).
pub const MAX_GOSSIP_LEN: usize = 4 * 1024;
/// One member signature entry from the enclave: pubkey 33 | DER length 1 | DER ≤ 72.
pub const SIG_ENTRY_MAX: usize = 33 + 1 + 72;
/// Smallest DER ECDSA signature the format admits.
const DER_MIN: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LogGossip {
    /// "I have stored record `seq`; its file is `record_len` bytes with this SHA-256."
    Announce {
        seq: u64,
        chain_hash: String,
        record_len: u32,
        record_sha256: String,
    },
    /// One member's APPLIED signature entry for (seq, term, chain_hash, view): `view` is the member's own
    /// post-batch state digest.
    Applied {
        seq: u64,
        term: u64,
        chain_hash: String,
        view: String,
        share: String,
    },
    /// "After applying `seq`, my replicated state hashes to `digest`" (the C1 cross-member compare).
    View {
        seq: u64,
        chain_hash: String,
        digest: String,
    },
    /// 10d-1b election (log_election::Msg). `n` is a per-sender counter: gossipsub drops a message
    /// identical to one it has seen, and a repeated vote or beat must still go out.
    ElectVote {
        term: u64,
        prevote: bool,
        transfer: bool,
        head_term: u64,
        head_seq: u64,
        n: u64,
    },
    ElectReply {
        term: u64,
        prevote: bool,
        granted: bool,
        to: String,
        n: u64,
    },
    ElectBeat {
        term: u64,
        n: u64,
    },
    ElectAck {
        term: u64,
        to: String,
        n: u64,
    },
    ElectTimeoutNow {
        term: u64,
        to: String,
        n: u64,
    },
    /// 10d-1d F4: "no member serves a certificate for `seq`; re-send your APPLIED share for it". `n` is a
    /// per-sender counter (gossipsub drops a repeat identical to one it has seen).
    ShareRequest {
        seq: u64,
        n: u64,
    },
    /// #225 G5: a set-change proposal (E8 = 12, E9 = 13) for whichever member leads. Its authority is
    /// inside the blob and is verified by every enclave at apply.
    Propose {
        kind: u8,
        blob: String,
    },
    /// Upgrade tooling: "my enclave settles withdrawal kind 5 (R-f)", from its own `/version`
    /// `capabilities.wd_settle_kind5`, read within the last few seconds. A leader offers kind 5 only
    /// when every member said true recently (`log_withdraw::MemberCaps`). `n` numbers the sender's
    /// messages (gossipsub drops a repeat of an identical one).
    Caps {
        wd_settle_kind5: bool,
        n: u64,
    },
    /// Upgrade tooling: "my enclave settles withdrawal kind 6 (R-f proven historically)", from its own
    /// `/version` `capabilities.wd_settle_kind6`. A message of its own, sent next to [`Self::Caps`],
    /// rather than a new field in it: `Caps` is parsed with unknown fields refused, so an orchestrator
    /// that predates kind 6 would refuse a `Caps` carrying one and lose the sender's kind-5 claim too.
    /// Such an orchestrator refuses this whole message instead (an unknown `type`), which costs it
    /// nothing; a member that never sends it counts as not kind-6 capable.
    CapsKind6 {
        wd_settle_kind6: bool,
        n: u64,
    },
}

fn hex32(s: &str, what: &str) -> Result<[u8; 32]> {
    let b = hex::decode(s).with_context(|| format!("{what} is not hex"))?;
    b.try_into()
        .map_err(|_| anyhow::anyhow!("{what} is not 32 bytes"))
}

/// A checked announcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Announce {
    pub seq: u64,
    pub chain_hash: [u8; 32],
    pub record_len: usize,
    pub record_sha256: [u8; 32],
}

/// A checked APPLIED share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Share {
    pub seq: u64,
    pub term: u64,
    pub chain_hash: [u8; 32],
    pub view: [u8; 32],
    pub pubkey: [u8; 33],
    pub der: Vec<u8>,
}

/// A member's replicated view after one seq.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewReport {
    pub seq: u64,
    pub chain_hash: [u8; 32],
    pub digest: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Announce(Announce),
    Applied(Share),
    View(ViewReport),
    Election(crate::log_election::Msg),
    /// 10d-1d F4: a member asks for APPLIED shares at this seq.
    ShareRequest(u64),
    /// #225 G5: a set-change proposal whose framing checked.
    Propose {
        kind: u8,
        blob: Vec<u8>,
    },
    /// A member's capability claim (see [`LogGossip::Caps`]).
    Caps {
        wd_settle_kind5: bool,
    },
    /// A member's kind-6 capability claim (see [`LogGossip::CapsKind6`]).
    CapsKind6 {
        wd_settle_kind6: bool,
    },
}

/// Parse one gossip message strictly (size first, unknown fields refused, every field checked).
pub fn parse_gossip(data: &[u8]) -> Result<Parsed> {
    ensure!(
        data.len() <= MAX_GOSSIP_LEN,
        "log gossip is {} bytes",
        data.len()
    );
    match serde_json::from_slice::<LogGossip>(data).context("log gossip is not well-formed")? {
        LogGossip::Announce {
            seq,
            chain_hash,
            record_len,
            record_sha256,
        } => {
            let record_len = record_len as usize;
            ensure!(
                record_len > 0 && record_len <= MAX_REC_FILE,
                "announced length {record_len} out of range"
            );
            Ok(Parsed::Announce(Announce {
                seq,
                chain_hash: hex32(&chain_hash, "chain_hash")?,
                record_len,
                record_sha256: hex32(&record_sha256, "record_sha256")?,
            }))
        }
        LogGossip::Applied {
            seq,
            term,
            chain_hash,
            view,
            share,
        } => {
            let raw = hex::decode(&share).context("share is not hex")?;
            let (pubkey, der) = parse_sig_entry(&raw)?;
            Ok(Parsed::Applied(Share {
                seq,
                term,
                chain_hash: hex32(&chain_hash, "chain_hash")?,
                view: hex32(&view, "view")?,
                pubkey,
                der,
            }))
        }
        LogGossip::View {
            seq,
            chain_hash,
            digest,
        } => Ok(Parsed::View(ViewReport {
            seq,
            chain_hash: hex32(&chain_hash, "chain_hash")?,
            digest: hex32(&digest, "digest")?,
        })),
        LogGossip::ElectVote {
            term,
            prevote,
            transfer,
            head_term,
            head_seq,
            n: _,
        } => Ok(Parsed::Election(crate::log_election::Msg::Vote {
            term,
            prevote,
            transfer,
            head: (head_term, head_seq),
        })),
        LogGossip::ElectReply {
            term,
            prevote,
            granted,
            to,
            n: _,
        } => Ok(Parsed::Election(crate::log_election::Msg::Reply {
            term,
            prevote,
            granted,
            to: peer(&to)?,
        })),
        LogGossip::ElectBeat { term, n: _ } => {
            Ok(Parsed::Election(crate::log_election::Msg::Beat { term }))
        }
        LogGossip::ElectAck { term, to, n: _ } => {
            Ok(Parsed::Election(crate::log_election::Msg::Ack {
                term,
                to: peer(&to)?,
            }))
        }
        LogGossip::ElectTimeoutNow { term, to, n: _ } => {
            Ok(Parsed::Election(crate::log_election::Msg::TimeoutNow {
                term,
                to: peer(&to)?,
            }))
        }
        LogGossip::ShareRequest { seq, n: _ } => Ok(Parsed::ShareRequest(seq)),
        LogGossip::Propose { kind, blob } => {
            let blob = hex::decode(&blob).context("blob is not hex")?;
            crate::log_propose::check_blob(kind, &blob)?;
            Ok(Parsed::Propose { kind, blob })
        }
        LogGossip::Caps {
            wd_settle_kind5,
            n: _,
        } => Ok(Parsed::Caps { wd_settle_kind5 }),
        LogGossip::CapsKind6 {
            wd_settle_kind6,
            n: _,
        } => Ok(Parsed::CapsKind6 { wd_settle_kind6 }),
    }
}

#[cfg(test)]
mod caps_tests {
    use super::*;

    #[test]
    fn a_caps_claim_round_trips_and_is_parsed_strictly() {
        for cap in [true, false] {
            let b = serde_json::to_vec(&LogGossip::Caps {
                wd_settle_kind5: cap,
                n: 3,
            })
            .unwrap();
            assert!(
                matches!(parse_gossip(&b).unwrap(), Parsed::Caps { wd_settle_kind5 } if wd_settle_kind5 == cap)
            );
        }
        for bad in [
            r#"{"type":"caps","wd_settle_kind5":"true","n":1}"#,
            r#"{"type":"caps","wd_settle_kind5":1,"n":1}"#,
            r#"{"type":"caps","n":1}"#,
            r#"{"type":"caps","wd_settle_kind5":true}"#,
            r#"{"type":"caps","wd_settle_kind5":true,"n":1,"extra":0}"#,
        ] {
            assert!(parse_gossip(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_kind6_claim_round_trips_and_is_parsed_strictly() {
        for cap in [true, false] {
            let b = serde_json::to_vec(&LogGossip::CapsKind6 {
                wd_settle_kind6: cap,
                n: 3,
            })
            .unwrap();
            assert_eq!(
                String::from_utf8(b.clone()).unwrap(),
                format!(r#"{{"type":"caps_kind6","wd_settle_kind6":{cap},"n":3}}"#)
            );
            assert_eq!(
                parse_gossip(&b).unwrap(),
                Parsed::CapsKind6 {
                    wd_settle_kind6: cap
                }
            );
        }
        for bad in [
            r#"{"type":"caps_kind6","wd_settle_kind6":"true","n":1}"#,
            r#"{"type":"caps_kind6","n":1}"#,
            r#"{"type":"caps_kind6","wd_settle_kind6":true}"#,
            r#"{"type":"caps_kind6","wd_settle_kind6":true,"n":1,"extra":0}"#,
            // a kind-6 claim is never read out of the kind-5 message
            r#"{"type":"caps","wd_settle_kind5":true,"wd_settle_kind6":true,"n":1}"#,
        ] {
            assert!(parse_gossip(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    /// Rolling deploy, older sender: the kind-5 message an orchestrator that predates kind 6 sends is
    /// byte-for-byte what this one still sends and parses; it carries no kind-6 claim, so that member
    /// stays not kind-6 capable (see log_withdraw's gate tests).
    #[test]
    fn an_older_members_caps_message_is_unchanged_and_says_nothing_about_kind6() {
        let old = r#"{"type":"caps","wd_settle_kind5":true,"n":7}"#;
        assert_eq!(
            parse_gossip(old.as_bytes()).unwrap(),
            Parsed::Caps {
                wd_settle_kind5: true
            }
        );
        let ours = serde_json::to_vec(&LogGossip::Caps {
            wd_settle_kind5: true,
            n: 7,
        })
        .unwrap();
        assert_eq!(ours, old.as_bytes(), "the kind-5 message is not changed");
    }

    /// Rolling deploy, older receiver: the decoder of an orchestrator that predates kind 6 is this
    /// same strict, internally tagged enum without the `caps_kind6` variant. Modelled here with only
    /// the variant that matters: it still takes this node's kind-5 message, and refuses the kind-6
    /// message as an unknown type (dropped with a warning at the transport, nothing recorded).
    #[test]
    fn an_older_members_decoder_keeps_the_kind5_claim_and_refuses_only_the_kind6_message() {
        #[derive(Debug, Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
        enum OldGossip {
            Caps { wd_settle_kind5: bool, n: u64 },
        }
        let k5 = serde_json::to_vec(&LogGossip::Caps {
            wd_settle_kind5: true,
            n: 1,
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_slice::<OldGossip>(&k5).unwrap(),
            OldGossip::Caps {
                wd_settle_kind5: true,
                n: 1
            }
        ));
        let k6 = serde_json::to_vec(&LogGossip::CapsKind6 {
            wd_settle_kind6: true,
            n: 1,
        })
        .unwrap();
        assert!(serde_json::from_slice::<OldGossip>(&k6).is_err());
        // what a field added to `Caps` would have done to that decoder: the kind-5 claim lost too
        let widened = br#"{"type":"caps","wd_settle_kind5":true,"wd_settle_kind6":true,"n":1}"#;
        assert!(serde_json::from_slice::<OldGossip>(widened).is_err());
    }
}

fn peer(s: &str) -> Result<libp2p::PeerId> {
    s.parse().context("not a peer id")
}

/// An election message, numbered `n` by its sender.
pub fn election(m: &crate::log_election::Msg, n: u64) -> LogGossip {
    use crate::log_election::Msg;
    match m {
        Msg::Vote {
            term,
            prevote,
            transfer,
            head,
        } => LogGossip::ElectVote {
            term: *term,
            prevote: *prevote,
            transfer: *transfer,
            head_term: head.0,
            head_seq: head.1,
            n,
        },
        Msg::Reply {
            term,
            prevote,
            granted,
            to,
        } => LogGossip::ElectReply {
            term: *term,
            prevote: *prevote,
            granted: *granted,
            to: to.to_string(),
            n,
        },
        Msg::Beat { term } => LogGossip::ElectBeat { term: *term, n },
        Msg::Ack { term, to } => LogGossip::ElectAck {
            term: *term,
            to: to.to_string(),
            n,
        },
        Msg::TimeoutNow { term, to } => LogGossip::ElectTimeoutNow {
            term: *term,
            to: to.to_string(),
            n,
        },
    }
}

/// This node's view after one seq, as the enclave reported it.
pub fn view(v: &ViewReport) -> LogGossip {
    LogGossip::View {
        seq: v.seq,
        chain_hash: hex::encode(v.chain_hash),
        digest: hex::encode(v.digest),
    }
}

/// The announcement of a durably stored record.
pub fn announce(d: &Durable) -> LogGossip {
    LogGossip::Announce {
        seq: d.seq(),
        chain_hash: hex::encode(d.chain_hash()),
        // A stored record file is within MAX_REC_FILE, which fits u32.
        record_len: u32::try_from(d.file_len()).expect("a stored record fits u32"),
        record_sha256: hex::encode(d.file_sha256()),
    }
}

/// This node's APPLIED share for a durably stored record. `entry` is the enclave's signature entry and
/// `view` the post-batch view digest the enclave signed it over.
pub fn applied(d: &Durable, view: &[u8; 32], entry: &[u8]) -> Result<LogGossip> {
    parse_sig_entry(entry)?;
    let term = d
        .term()
        .context("the stored batch has no header term: no APPLIED share")?;
    Ok(LogGossip::Applied {
        seq: d.seq(),
        term,
        chain_hash: hex::encode(d.chain_hash()),
        view: hex::encode(view),
        share: hex::encode(entry),
    })
}

/// The announcement for an arbitrary record file (tests build headers for records not in a store).
#[cfg(test)]
pub fn announce_for(seq: u64, chain_hash: &[u8; 32], record_file: &[u8]) -> Result<LogGossip> {
    ensure!(
        !record_file.is_empty() && record_file.len() <= MAX_REC_FILE,
        "record file length out of range"
    );
    Ok(LogGossip::Announce {
        seq,
        chain_hash: hex::encode(chain_hash),
        record_len: u32::try_from(record_file.len()).context("record length")?,
        record_sha256: hex::encode(Sha256::digest(record_file)),
    })
}

/// Split one enclave signature entry. Strict: compressed key prefix, DER length in range, exact size.
pub fn parse_sig_entry(b: &[u8]) -> Result<([u8; 33], Vec<u8>)> {
    ensure!(
        b.len() >= 34 && b.len() <= SIG_ENTRY_MAX,
        "signature entry is {} bytes",
        b.len()
    );
    ensure!(
        b[0] == 0x02 || b[0] == 0x03,
        "not a compressed secp256k1 key"
    );
    let n = b[33] as usize;
    ensure!((DER_MIN..=72).contains(&n), "DER length {n} out of range");
    ensure!(
        b.len() == 34 + n,
        "signature entry length does not match its DER length"
    );
    Ok((b[..33].try_into().expect("33 bytes"), b[34..].to_vec()))
}

/// Check a fetched record file against its announcement, then decode it. Length and hash are checked
/// before anything is parsed.
pub fn verify_fetched(a: &Announce, file: &[u8]) -> Result<LogRecord> {
    ensure!(
        file.len() == a.record_len,
        "fetched {} bytes, announced {}",
        file.len(),
        a.record_len
    );
    ensure!(
        Sha256::digest(file).as_slice() == a.record_sha256,
        "fetched record does not match the announced hash"
    );
    let r = decode_record(file)?;
    ensure!(
        r.seq == a.seq,
        "fetched record is seq {}, announced {}",
        r.seq,
        a.seq
    );
    ensure!(
        r.chain_hash == a.chain_hash,
        "fetched record has a different chain hash than announced"
    );
    Ok(r)
}

// ── Fetch request/response framing ─────────────────────────────────────

const FETCH_MAGIC: &[u8; 4] = b"PLF1";
/// magic 4 | kind 1 | seq 8.
pub const FETCH_REQ_LEN: usize = 4 + 1 + 8;

/// What a fetch asks for: the record file, or the stored quorum certificate file (catch-up).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FetchKind {
    Record,
    Cert,
}
const RESP_HAVE: u8 = 0;
const RESP_NONE: u8 = 1;

pub fn encode_fetch_request(kind: FetchKind, seq: u64) -> Vec<u8> {
    let mut v = FETCH_MAGIC.to_vec();
    v.push(match kind {
        FetchKind::Record => 0,
        FetchKind::Cert => 1,
    });
    v.extend_from_slice(&seq.to_be_bytes());
    v
}

pub fn decode_fetch_request(b: &[u8]) -> Result<(FetchKind, u64)> {
    ensure!(
        b.len() == FETCH_REQ_LEN,
        "fetch request is {} bytes",
        b.len()
    );
    ensure!(&b[..4] == FETCH_MAGIC, "bad fetch request magic");
    let kind = match b[4] {
        0 => FetchKind::Record,
        1 => FetchKind::Cert,
        k => anyhow::bail!("unknown fetch kind {k}"),
    };
    Ok((
        kind,
        u64::from_be_bytes(b[5..].try_into().expect("8 bytes")),
    ))
}

/// Response: a 5-byte header (status, u32 length) then the record file; "not present" carries length 0.
pub fn encode_fetch_response(file: Option<&[u8]>) -> Result<Vec<u8>> {
    match file {
        None => Ok(vec![RESP_NONE, 0, 0, 0, 0]),
        Some(f) => {
            ensure!(f.len() <= MAX_REC_FILE, "record file too large to serve");
            let mut v = Vec::with_capacity(5 + f.len());
            v.push(RESP_HAVE);
            v.extend_from_slice(&u32::try_from(f.len()).context("length")?.to_be_bytes());
            v.extend_from_slice(f);
            Ok(v)
        }
    }
}

/// The longest response a reader may ever accept.
pub const MAX_FETCH_RESP: usize = 1 + 4 + MAX_REC_FILE;

/// Read the response header and return how many body bytes follow (the caller reads exactly that many,
/// having checked it against the bound first). `None` = the peer does not have the record.
pub fn fetch_response_body_len(head: &[u8; 5]) -> Result<Option<usize>> {
    match head[0] {
        RESP_NONE => {
            ensure!(
                head[1..] == [0, 0, 0, 0],
                "a 'not present' response carries a length"
            );
            Ok(None)
        }
        RESP_HAVE => {
            let n = u32::from_be_bytes(head[1..].try_into().expect("4 bytes")) as usize;
            ensure!(
                n > 0 && n <= MAX_REC_FILE,
                "response body length {n} out of range"
            );
            Ok(Some(n))
        }
        s => anyhow::bail!("unknown fetch response status {s}"),
    }
}

// ── Bounded fetch plan ────────────────────────────────────────────────

/// Which peer to ask next for one record: each peer at most once, at most `max_attempts` in total.
#[derive(Debug)]
pub struct FetchPlan<P> {
    queue: Vec<P>,
    tried: usize,
    max_attempts: usize,
}

impl<P: Clone + PartialEq> FetchPlan<P> {
    /// `announcer` (who said they have it) is asked first; then the other members, in order.
    pub fn new(announcer: Option<P>, members: &[P], max_attempts: usize) -> Self {
        let mut queue = Vec::new();
        for p in announcer.into_iter().chain(members.iter().cloned()) {
            if !queue.contains(&p) {
                queue.push(p);
            }
        }
        Self {
            queue,
            tried: 0,
            max_attempts,
        }
    }

    pub fn next_peer(&mut self) -> Option<P> {
        if self.tried >= self.max_attempts || self.tried >= self.queue.len() {
            return None;
        }
        let p = self.queue[self.tried].clone();
        self.tried += 1;
        Some(p)
    }

    pub fn exhausted(&self) -> bool {
        self.tried >= self.max_attempts || self.tried >= self.queue.len()
    }
}

// ── APPLIED share collection ──────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareOutcome {
    /// Recorded; not yet enough distinct signers.
    Pending,
    /// Already had this signer's share for this seq.
    Duplicate,
    /// Enough distinct signers: the bundle to verify in the enclave and store.
    Ready(Vec<u8>),
    /// A share for another chain hash at a seq whose chain hash is already known: two different
    /// batches at one seq. Not mixed in; the caller raises the alarm.
    Conflict { seq: u64 },
    /// A share for the known chain hash but another view than shares already held: members disagree on
    /// the state after the same batch. Recorded in its own group (never mixed with another view's);
    /// the caller raises the alarm.
    ViewConflict { seq: u64 },
    /// Outside the window the collector keeps (too old or too far ahead).
    OutOfWindow,
}

/// Collects APPLIED shares per seq. Bounded: only seqs within `window` of THIS node's own position in the
/// log (the caller's `anchor`, e.g. its last stored seq) are kept — never of the largest seq a peer
/// claimed, which one forged share could push out of reach — and a seq holds fewer than `min_shares` shares before it completes and is dropped.
/// Shares gathered so far for one seq: the chain hash they sign, and per view digest the (pubkey, DER)
/// of each signer. A signer is in at most one group per seq.
type Pending = ([u8; 32], BTreeMap<[u8; 32], Vec<([u8; 33], Vec<u8>)>>);

#[derive(Debug)]
pub struct CertCollector {
    min_shares: usize,
    window: u64,
    by_seq: BTreeMap<u64, Pending>,
    done: HashSet<u64>,
}

impl CertCollector {
    pub fn new(min_shares: usize, window: u64) -> Self {
        assert!(min_shares >= 1 && window >= 1);
        Self {
            min_shares,
            window,
            by_seq: BTreeMap::new(),
            done: HashSet::new(),
        }
    }

    pub fn add(&mut self, s: Share, anchor: u64) -> ShareOutcome {
        self.add_inner(s, anchor, false)
    }

    /// This node's OWN share: the batch it applied at that seq. The seq collects for that batch from
    /// here on; shares gathered for another batch at the seq (one this node did not apply: a tied,
    /// retired or orphaned batch whose holder still re-sends its share) are dropped and never block
    /// the certificate of the batch this node holds.
    pub fn add_own(&mut self, s: Share, anchor: u64) -> ShareOutcome {
        self.add_inner(s, anchor, true)
    }

    fn add_inner(&mut self, s: Share, anchor: u64, own: bool) -> ShareOutcome {
        self.prune(anchor);
        let too_old = s.seq.saturating_add(self.window) <= anchor;
        let too_new = s.seq > anchor.saturating_add(self.window);
        if too_old || too_new {
            return ShareOutcome::OutOfWindow;
        }
        if self.done.contains(&s.seq) {
            return ShareOutcome::Duplicate;
        }
        let entry = self
            .by_seq
            .entry(s.seq)
            .or_insert_with(|| (s.chain_hash, BTreeMap::new()));
        if entry.0 != s.chain_hash {
            if !own {
                return ShareOutcome::Conflict { seq: s.seq };
            }
            *entry = (s.chain_hash, BTreeMap::new());
        }
        if entry
            .1
            .values()
            .any(|g| g.iter().any(|(pk, _)| *pk == s.pubkey))
        {
            return ShareOutcome::Duplicate;
        }
        let other_view = entry.1.keys().any(|v| *v != s.view);
        let group = entry.1.entry(s.view).or_default();
        group.push((s.pubkey, s.der));
        let ready = group.len() >= self.min_shares;
        let bundle = ready.then(|| {
            let pairs: Vec<(Vec<u8>, Vec<u8>)> = group
                .iter()
                .map(|(pk, d)| (pk.to_vec(), d.clone()))
                .collect();
            crate::quorum_bundle::build(&pairs)
        });
        match bundle {
            Some(b) => {
                self.by_seq.remove(&s.seq);
                self.done.insert(s.seq);
                ShareOutcome::Ready(b)
            }
            None if other_view => ShareOutcome::ViewConflict { seq: s.seq },
            None => ShareOutcome::Pending,
        }
    }

    fn prune(&mut self, anchor: u64) {
        let floor = anchor.saturating_sub(self.window);
        self.by_seq.retain(|&q, _| q > floor);
        self.done.retain(|&q| q > floor);
    }

    pub fn tracked(&self) -> usize {
        self.by_seq.len() + self.done.len()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_proposal_parses_only_with_the_enclaves_framing() {
        let mut e9 = vec![1u8];
        e9.extend_from_slice(&[3; 92]);
        for p in [&b"QUORUMOK"[..], b"R", b"D"] {
            e9.extend_from_slice(&(p.len() as u32).to_be_bytes());
            e9.extend_from_slice(p);
        }
        let ok = serde_json::to_vec(&LogGossip::Propose {
            kind: 13,
            blob: hex::encode(&e9),
        })
        .unwrap();
        assert_eq!(
            parse_gossip(&ok).unwrap(),
            Parsed::Propose {
                kind: 13,
                blob: e9.clone()
            }
        );
        let wrong_kind = serde_json::to_vec(&LogGossip::Propose {
            kind: 12,
            blob: hex::encode(&e9),
        })
        .unwrap();
        assert!(parse_gossip(&wrong_kind).is_err(), "an E9 blob is no E8");
        let not_hex = br#"{"type":"propose","kind":13,"blob":"zz"}"#;
        assert!(parse_gossip(not_hex).is_err());
        let extra = br#"{"type":"propose","kind":13,"blob":"00","x":1}"#;
        assert!(parse_gossip(extra).is_err(), "unknown fields refused");
    }

    #[test]
    fn election_messages_round_trip_strictly() {
        use crate::log_election::Msg;
        let to = libp2p::PeerId::random();
        for m in [
            Msg::Vote {
                term: 4,
                prevote: true,
                transfer: false,
                head: (3, 77),
            },
            Msg::Vote {
                term: 5,
                prevote: false,
                transfer: true,
                head: (0, 0),
            },
            Msg::Reply {
                term: 4,
                prevote: true,
                granted: true,
                to,
            },
            Msg::Beat { term: 9 },
            Msg::Ack { term: 9, to },
            Msg::TimeoutNow { term: 9, to },
        ] {
            let b = serde_json::to_vec(&election(&m, 7)).unwrap();
            assert!(b.len() < MAX_GOSSIP_LEN);
            match parse_gossip(&b).unwrap() {
                Parsed::Election(x) => assert_eq!(x, m),
                other => panic!("{other:?}"),
            }
        }
        // the counter makes a repeated message distinct on the wire (gossipsub drops duplicates)
        let a = serde_json::to_vec(&election(&Msg::Beat { term: 1 }, 1)).unwrap();
        let b = serde_json::to_vec(&election(&Msg::Beat { term: 1 }, 2)).unwrap();
        assert_ne!(a, b);
        for bad in [
            r#"{"type":"elect_ack","term":1,"to":"nope","n":1}"#,
            r#"{"type":"elect_beat","term":1,"n":1,"leader":"x"}"#,
            r#"{"type":"elect_beat","term":1}"#,
        ] {
            assert!(parse_gossip(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    use super::*;
    use crate::log_store::encode_record;

    fn entry(prefix: u8, der_len: usize) -> Vec<u8> {
        let mut e = vec![0x02];
        e.extend([prefix; 32]);
        e.push(der_len as u8);
        e.extend(vec![0x30; der_len]);
        e
    }

    fn rec(seq: u64) -> LogRecord {
        LogRecord {
            seq,
            chain_hash: [7; 32],
            market_id: 0,
            batch: {
                let mut b = vec![0u8; 108];
                b[100..108].copy_from_slice(&9u64.to_be_bytes());
                b
            },
            quote_blob: vec![4; 10],
            side_blobs: vec![],
            sig_bundle: entry(1, 70),
        }
    }

    #[test]
    fn signature_entries_parse_strictly() {
        let e = entry(9, 70);
        let (pk, der) = parse_sig_entry(&e).unwrap();
        assert_eq!((pk[0], pk[1], der.len()), (0x02, 9, 70));
        let mut bad_prefix = e.clone();
        bad_prefix[0] = 0x04;
        assert!(parse_sig_entry(&bad_prefix).is_err());
        let mut short = e.clone();
        short.pop();
        assert!(
            parse_sig_entry(&short).is_err(),
            "length must match the DER length byte"
        );
        assert!(
            parse_sig_entry(&entry(9, 7)).is_err(),
            "DER below the minimum"
        );
        assert!(parse_sig_entry(&entry(9, 73)).is_err(), "DER above 72");
        assert!(parse_sig_entry(&e[..20]).is_err());
    }

    #[test]
    fn gossip_round_trips_and_refuses_bad_shapes() {
        let file = encode_record(&rec(5)).unwrap();
        let g = announce_for(5, &[7; 32], &file).unwrap();
        let bytes = serde_json::to_vec(&g).unwrap();
        let Parsed::Announce(a) = parse_gossip(&bytes).unwrap() else {
            panic!()
        };
        assert_eq!(
            (a.seq, a.record_len, a.chain_hash),
            (5, file.len(), [7; 32])
        );
        let share = serde_json::to_vec(&LogGossip::Applied {
            seq: 5,
            term: 2,
            chain_hash: hex::encode([7; 32]),
            view: hex::encode([6; 32]),
            share: hex::encode(entry(3, 70)),
        })
        .unwrap();
        assert!(
            matches!(parse_gossip(&share).unwrap(), Parsed::Applied(s) if s.seq == 5 && s.pubkey[1] == 3 && s.view == [6; 32])
        );
        // 10d (a): a share without its view, or with a short one, is not a share.
        let no_view = format!(
            r#"{{"type":"applied","seq":5,"term":2,"chain_hash":"{h}","share":"{e}"}}"#,
            h = hex::encode([7; 32]),
            e = hex::encode(entry(3, 70))
        );
        assert!(parse_gossip(no_view.as_bytes()).is_err(), "no view");
        let short_view = format!(
            r#"{{"type":"applied","seq":5,"term":2,"chain_hash":"{h}","view":"{v}","share":"{e}"}}"#,
            h = hex::encode([7; 32]),
            v = hex::encode([6; 31]),
            e = hex::encode(entry(3, 70))
        );
        assert!(parse_gossip(short_view.as_bytes()).is_err(), "31-byte view");
        let zero = format!(
            r#"{{"type":"announce","seq":1,"chain_hash":"{h}","record_len":0,"record_sha256":"{h}"}}"#,
            h = "00".repeat(32)
        );
        assert!(parse_gossip(zero.as_bytes())
            .unwrap_err()
            .to_string()
            .contains("out of range"));
        assert!(
            announce_for(1, &[0; 32], &[]).is_err(),
            "nothing to announce"
        );
        assert!(
            announce_for(1, &[0; 32], &vec![0; MAX_REC_FILE + 1]).is_err(),
            "over the cap"
        );
        let huge = format!(
            r#"{{"type":"announce","seq":1,"chain_hash":"{h}","record_len":{n},"record_sha256":"{h}"}}"#,
            h = "00".repeat(32),
            n = MAX_REC_FILE + 1
        );
        assert!(parse_gossip(huge.as_bytes())
            .unwrap_err()
            .to_string()
            .contains("out of range"));
        let extra = format!(
            r#"{{"type":"announce","seq":1,"chain_hash":"{h}","record_len":5,"record_sha256":"{h}","x":1}}"#,
            h = "00".repeat(32)
        );
        assert!(
            parse_gossip(extra.as_bytes()).is_err(),
            "unknown fields are refused"
        );
        let short_hash = format!(
            r#"{{"type":"announce","seq":1,"chain_hash":"{h}","record_len":5,"record_sha256":"00"}}"#,
            h = "00".repeat(32)
        );
        assert!(parse_gossip(short_hash.as_bytes()).is_err());
        assert!(parse_gossip(&vec![b' '; MAX_GOSSIP_LEN + 1])
            .unwrap_err()
            .to_string()
            .contains("bytes"));
        let v = ViewReport {
            seq: 9,
            chain_hash: [1; 32],
            digest: [2; 32],
        };
        let vb = serde_json::to_vec(&view(&v)).unwrap();
        assert_eq!(parse_gossip(&vb).unwrap(), Parsed::View(v));
        let short_digest = format!(
            r#"{{"type":"view","seq":1,"chain_hash":"{h}","digest":"00"}}"#,
            h = "00".repeat(32)
        );
        assert!(parse_gossip(short_digest.as_bytes())
            .unwrap_err()
            .to_string()
            .contains("digest"));
        let extra = format!(
            r#"{{"type":"view","seq":1,"chain_hash":"{h}","digest":"{h}","x":1}}"#,
            h = "00".repeat(32)
        );
        assert!(parse_gossip(extra.as_bytes()).is_err());
    }

    #[test]
    fn announcements_and_shares_are_made_from_the_store_proof() {
        let d = tempfile::tempdir().unwrap();
        let mut s = crate::log_store::LogStore::open(d.path()).unwrap();
        let proof = s.put(&rec(5)).unwrap();
        let file = std::fs::read(d.path().join(format!("{:020}.rec", 5))).unwrap();
        assert_eq!(
            announce(&proof),
            announce_for(5, &[7; 32], &file).unwrap(),
            "the header describes the file on disk"
        );
        let again = s.put(&rec(5)).unwrap();
        assert_eq!(
            announce(&again),
            announce(&proof),
            "re-storing proves the same file"
        );
        let Parsed::Applied(sh) = parse_gossip(
            &serde_json::to_vec(&applied(&proof, &[0x5e; 32], &entry(3, 70)).unwrap()).unwrap(),
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            (sh.seq, sh.term, sh.chain_hash, sh.view, sh.pubkey[1]),
            (5, 9, [7; 32], [0x5e; 32], 3)
        );
        assert!(
            applied(&proof, &[0x5e; 32], &entry(3, 7)).is_err(),
            "a malformed entry is not published"
        );
        // D11.2: a share is over seq ‖ term ‖ chain hash; a stored body too short to carry the header's term
        // gets no share at all (never a guessed term).
        let mut short = rec(6);
        short.batch = vec![1, 2, 3];
        let p = s.put(&short).unwrap();
        assert_eq!(p.term(), None);
        assert!(
            applied(&p, &[0x5e; 32], &entry(3, 70)).is_err(),
            "no term → no APPLIED share"
        );
    }

    #[test]
    fn the_batch_term_is_read_big_endian_at_byte_100() {
        let mut b = vec![0u8; 108];
        b[100..108].copy_from_slice(&0x0102_0304_0506_0708u64.to_be_bytes());
        assert_eq!(
            crate::log_store::batch_term(&b),
            Some(0x0102_0304_0506_0708)
        );
        assert_eq!(
            crate::log_store::batch_term(&b[..107]),
            None,
            "one byte short"
        );
        assert_eq!(crate::log_store::batch_term(&[]), None);
    }

    #[test]
    fn a_fetched_body_must_match_its_announcement_before_it_is_decoded() {
        let file = encode_record(&rec(5)).unwrap();
        let Parsed::Announce(a) =
            parse_gossip(&serde_json::to_vec(&announce_for(5, &[7; 32], &file).unwrap()).unwrap())
                .unwrap()
        else {
            panic!()
        };
        assert_eq!(verify_fetched(&a, &file).unwrap(), rec(5));
        // A different, internally valid record of the same length: only the hash tells them apart.
        let mut other = rec(5);
        other.batch[0] = 9;
        let other_file = encode_record(&other).unwrap();
        assert_eq!(other_file.len(), file.len());
        assert!(verify_fetched(&a, &other_file)
            .unwrap_err()
            .to_string()
            .contains("hash"));
        // A short body is refused on its length, before the hash is computed.
        assert!(verify_fetched(&a, &file[..file.len() - 1])
            .unwrap_err()
            .to_string()
            .contains("bytes, announced"));
        // Announced seq / chain hash must match what the record itself says.
        let mut wrong_seq = a;
        wrong_seq.seq = 6;
        assert!(verify_fetched(&wrong_seq, &file)
            .unwrap_err()
            .to_string()
            .contains("seq"));
        let mut wrong_chain = a;
        wrong_chain.chain_hash = [8; 32];
        assert!(verify_fetched(&wrong_chain, &file)
            .unwrap_err()
            .to_string()
            .contains("chain hash"));
    }

    #[test]
    fn fetch_framing_is_exact_and_bounded() {
        for k in [FetchKind::Record, FetchKind::Cert] {
            assert_eq!(
                decode_fetch_request(&encode_fetch_request(k, 42)).unwrap(),
                (k, 42)
            );
        }
        assert!(decode_fetch_request(b"PLF1\0\0\0").is_err());
        assert!(decode_fetch_request(b"XXXX\0\0\0\0\0\0\0\0\x01").is_err());
        assert!(decode_fetch_request(b"PLF1\x02\0\0\0\0\0\0\0\x01")
            .unwrap_err()
            .to_string()
            .contains("kind"));
        let r = encode_fetch_response(Some(b"abc")).unwrap();
        let head: [u8; 5] = r[..5].try_into().unwrap();
        assert_eq!(fetch_response_body_len(&head).unwrap(), Some(3));
        assert_eq!(&r[5..], b"abc");
        assert_eq!(fetch_response_body_len(&[1, 0, 0, 0, 0]).unwrap(), None);
        assert_eq!(
            encode_fetch_response(None).unwrap(),
            vec![1, 0, 0, 0, 0],
            "the header is always 5 bytes"
        );
        assert!(
            fetch_response_body_len(&[1, 0, 0, 0, 3]).is_err(),
            "'not present' with a length"
        );
        let over = u32::try_from(MAX_REC_FILE + 1).unwrap().to_be_bytes();
        assert!(fetch_response_body_len(&[0, over[0], over[1], over[2], over[3]]).is_err());
        assert!(
            fetch_response_body_len(&[0, 0, 0, 0, 0]).is_err(),
            "an empty body is not a record"
        );
        assert!(fetch_response_body_len(&[2, 0, 0, 0, 1]).is_err());
        assert!(encode_fetch_response(Some(&vec![0; MAX_REC_FILE + 1])).is_err());
    }

    #[test]
    fn the_fetch_plan_is_bounded_and_asks_each_peer_once() {
        let mut p = FetchPlan::new(Some("b"), &["a", "b", "c", "d"], 3);
        assert_eq!(
            (p.next_peer(), p.next_peer(), p.next_peer(), p.next_peer()),
            (Some("b"), Some("a"), Some("c"), None)
        );
        assert!(p.exhausted());
        let mut q = FetchPlan::new(None, &["a"], 5);
        assert_eq!((q.next_peer(), q.next_peer()), (Some("a"), None));
    }

    fn share(seq: u64, signer: u8, chain: u8) -> Share {
        share_v(seq, signer, chain, 0x11)
    }
    fn share_v(seq: u64, signer: u8, chain: u8, view: u8) -> Share {
        Share {
            seq,
            term: 0,
            chain_hash: [chain; 32],
            view: [view; 32],
            pubkey: [signer; 33],
            der: vec![0x30; 70],
        }
    }

    #[test]
    fn shares_assemble_into_the_enclave_bundle_at_the_threshold() {
        let mut c = CertCollector::new(2, 16);
        assert_eq!(c.add(share(1, 2, 7), 1), ShareOutcome::Pending);
        assert_eq!(
            c.add(share(1, 2, 7), 1),
            ShareOutcome::Duplicate,
            "same signer twice"
        );
        let ShareOutcome::Ready(b) = c.add(share(1, 3, 7), 1) else {
            panic!()
        };
        let expected = crate::quorum_bundle::build(&[
            (vec![2; 33], vec![0x30; 70]),
            (vec![3; 33], vec![0x30; 70]),
        ]);
        assert_eq!(b, expected);
        assert_eq!(
            c.add(share(1, 4, 7), 1),
            ShareOutcome::Duplicate,
            "a seq is finished once"
        );
    }

    #[test]
    fn a_share_for_another_chain_at_the_same_seq_is_a_conflict_not_a_vote() {
        let mut c = CertCollector::new(2, 16);
        assert_eq!(c.add(share(4, 2, 7), 1), ShareOutcome::Pending);
        assert_eq!(c.add(share(4, 3, 8), 1), ShareOutcome::Conflict { seq: 4 });
        assert_eq!(
            c.add(share(4, 3, 7), 1),
            ShareOutcome::Ready(crate::quorum_bundle::build(&[
                (vec![2; 33], vec![0x30; 70]),
                (vec![3; 33], vec![0x30; 70]),
            ]))
        );
    }

    #[test]
    fn a_foreign_batch_seen_first_does_not_block_the_batch_this_node_applied() {
        // A tied batch's holder re-sends its share (chain 8) before this node applies the batch the
        // cluster goes on with (chain 7). The node's own share takes the seq; a peer's share for 7
        // then completes the certificate, and the foreign batch's shares are not mixed in.
        let mut c = CertCollector::new(2, 16);
        assert_eq!(c.add(share(4, 9, 8), 3), ShareOutcome::Pending);
        assert_eq!(c.add(share(4, 2, 7), 3), ShareOutcome::Conflict { seq: 4 });
        assert_eq!(c.add_own(share(4, 3, 7), 3), ShareOutcome::Pending);
        assert_eq!(c.add(share(4, 9, 8), 3), ShareOutcome::Conflict { seq: 4 });
        assert_eq!(
            c.add(share(4, 2, 7), 3),
            ShareOutcome::Ready(crate::quorum_bundle::build(&[
                (vec![3; 33], vec![0x30; 70]),
                (vec![2; 33], vec![0x30; 70]),
            ]))
        );
        // a peer's share never takes the seq from the batch already collected
        let mut d = CertCollector::new(2, 16);
        assert_eq!(d.add_own(share(5, 3, 7), 4), ShareOutcome::Pending);
        assert_eq!(d.add(share(5, 9, 8), 4), ShareOutcome::Conflict { seq: 5 });
        assert_eq!(d.add(share(5, 2, 8), 4), ShareOutcome::Conflict { seq: 5 });
    }

    #[test]
    fn shares_over_different_views_never_mix_and_one_odd_member_does_not_block() {
        let b = |a: u8, c: u8| {
            crate::quorum_bundle::build(&[
                (vec![a; 33], vec![0x30; 70]),
                (vec![c; 33], vec![0x30; 70]),
            ])
        };
        // The odd member's share arrives FIRST; the two that agree still certify their view.
        let mut c = CertCollector::new(2, 16);
        assert_eq!(c.add(share_v(4, 9, 7, 0xbd), 1), ShareOutcome::Pending);
        assert_eq!(
            c.add(share_v(4, 2, 7, 0x11), 1),
            ShareOutcome::ViewConflict { seq: 4 },
            "a second view at one (seq, chain) is reported"
        );
        assert_eq!(
            c.add(share_v(4, 3, 7, 0x11), 1),
            ShareOutcome::Ready(b(2, 3))
        );
        // Two signers of two different views are not a quorum of either.
        let mut d = CertCollector::new(2, 16);
        assert_eq!(d.add(share_v(5, 2, 7, 0xaa), 1), ShareOutcome::Pending);
        assert_eq!(
            d.add(share_v(5, 3, 7, 0xbb), 1),
            ShareOutcome::ViewConflict { seq: 5 }
        );
        // A signer cannot vote for both views.
        assert_eq!(d.add(share_v(5, 2, 7, 0xbb), 1), ShareOutcome::Duplicate);
        assert_eq!(
            d.add(share_v(5, 4, 7, 0xbb), 1),
            ShareOutcome::Ready(b(3, 4))
        );
    }

    #[test]
    fn the_collector_stays_bounded() {
        let mut c = CertCollector::new(3, 4);
        for q in 0..100 {
            c.add(share(q, 2, 7), q);
        }
        assert!(c.tracked() <= 5, "kept {}", c.tracked());
        assert_eq!(
            c.add(share(10, 3, 7), 99),
            ShareOutcome::OutOfWindow,
            "too old"
        );
        assert_eq!(
            c.add(share(1000, 3, 7), 99),
            ShareOutcome::OutOfWindow,
            "too far ahead"
        );
        // A forged far-ahead share does not move the window: real shares near our position still count.
        let mut f = CertCollector::new(2, 4);
        assert_eq!(f.add(share(u64::MAX, 9, 7), 10), ShareOutcome::OutOfWindow);
        assert_eq!(f.add(share(11, 2, 7), 10), ShareOutcome::Pending);
        assert!(matches!(f.add(share(11, 3, 7), 10), ShareOutcome::Ready(_)));
    }

    #[test]
    fn a_share_request_round_trips_and_its_fields_are_strict() {
        let g = LogGossip::ShareRequest { seq: 42, n: 3 };
        let b = serde_json::to_vec(&g).unwrap();
        assert_eq!(parse_gossip(&b).unwrap(), Parsed::ShareRequest(42));
        assert!(parse_gossip(br#"{"type":"share_request","seq":1,"n":1,"x":0}"#).is_err());
        assert!(parse_gossip(br#"{"type":"share_request","seq":-1,"n":1}"#).is_err());
    }
}

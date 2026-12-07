//! #225 10d-1c: the leader's producer. It builds one batch at a time in its own enclave: begin (with a
//! signed quote blob that fixes the batch pin), the queued owner-signed PLACE / CANCEL entries, the host
//! matcher's FILL and EVICT entries, commit. The enclave re-derives every matcher decision (F-10d-2), so
//! this module's job is only to propose the sequence the enclave accepts; a wrong proposal is refused and
//! changes nothing (REQ-225-10d1c P4/P5).
//!
//! The host never verifies an owner signature (the enclave does) and never holds an owner key: a
//! same-owner crossing maker is skipped, never cancelled for self-trade.
//!
//! Replies are NOT sent here: the batch outcome carries them, and the log loop sends them only after the
//! record is durable (Q3).

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::log_client::{BookOrder, Committed, Head, LogError, LogOutcome};
use crate::log_entry::{Cancel, Fill, Place};

/// The enclave's order codes the producer acts on (perp_orders.h).
pub mod ord {
    pub const ID_REUSED: i64 = -41;
    pub const FILL_PRICE: i64 = -141;
    pub const FILL_SIZE: i64 = -142;
    pub const PRIORITY: i64 = -143;
    pub const WITHHELD: i64 = -144;
    pub const SELF_TRADE: i64 = -146;
    pub const UNFUNDED_MAKER: i64 = -147;
}

/// `SIDE_LONG` (PerpState.h) and `ORDER_TIF_GTC` (perp_orders.h).
pub const SIDE_LONG: u8 = 1;
pub const TIF_GTC: u8 = 1;

/// Q2: at most this many queued requests per batch (the matcher's entries come on top).
/// Adds in a row with an unknown outcome (no enclave code) one taker's matching tolerates before the
/// batch is lost (and wedges): a re-read can explain one, it cannot explain a node that keeps failing.
const MAX_UNKNOWN_ADDS: u32 = 3;

pub const MAX_REQS_PER_BATCH: usize = 256;

/// The host's copy of the enclave book, kept between re-syncs by the producer's own accepted entries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mirror {
    pub orders: Vec<BookOrder>,
    pub last_order_id: u64,
}

fn left(o: &BookOrder) -> Option<i64> {
    o.size.checked_sub(o.filled).filter(|l| *l > 0)
}

/// F-10d-2 `crosses`: m is on the other side, a GTC, and its limit is at or better than t's.
fn crosses(t: &BookOrder, m: &BookOrder) -> bool {
    if m.order_id == t.order_id || m.side == t.side || m.tif != TIF_GTC {
        return false;
    }
    if t.side == SIDE_LONG {
        m.limit <= t.limit
    } else {
        m.limit >= t.limit
    }
}

/// F-10d-2 `better`: from the taker's side, the better price first, then the older order.
fn better(t: &BookOrder, a: &BookOrder, b: &BookOrder) -> bool {
    if a.limit != b.limit {
        return if t.side == SIDE_LONG {
            a.limit < b.limit
        } else {
            a.limit > b.limit
        };
    }
    a.order_id < b.order_id
}

impl Mirror {
    fn find(&self, id: u64) -> Option<usize> {
        self.orders.iter().position(|o| o.order_id == id)
    }

    /// The next order id (D5): one past the highest the enclave has assigned.
    pub fn next_id(&self) -> Option<u64> {
        self.last_order_id.checked_add(1)
    }

    /// F-10d-2 `first_unskippable` without the settlement dry run: the first crossing maker in priority,
    /// skipping (a) the taker's owner and (c) a limit outside the fill band around the batch pin. (b), a
    /// maker that cannot pay, is not skipped: the enclave refuses its fill (-147) and the producer evicts
    /// it. `band` = `fill_band_range(pin, fill_band_bp)`; `None` (no pin) means no candidate at all.
    pub fn candidate(&self, taker_id: u64, band: Option<(i64, i64)>) -> Option<&BookOrder> {
        let (lo, hi) = band?;
        let t = &self.orders[self.find(taker_id)?];
        let mut best: Option<&BookOrder> = None;
        for m in &self.orders {
            if !crosses(t, m) || m.user_id == t.user_id || m.limit < lo || m.limit > hi {
                continue;
            }
            if best.is_none_or(|b| better(t, m, b)) {
                best = Some(m);
            }
        }
        best
    }

    fn place(&mut self, o: BookOrder) {
        self.last_order_id = self.last_order_id.max(o.order_id);
        self.orders.push(o);
    }

    fn remove(&mut self, id: u64) {
        self.orders.retain(|o| o.order_id != id);
    }

    /// One accepted fill: both legs filled by `size`; a fully filled order leaves the book.
    fn fill(&mut self, taker: u64, maker: u64, size: i64) {
        for id in [taker, maker] {
            if let Some(i) = self.find(id) {
                match self.orders[i].filled.checked_add(size) {
                    Some(f) if f < self.orders[i].size => self.orders[i].filled = f,
                    _ => {
                        self.orders.remove(i);
                    }
                }
            }
        }
    }
}

/// What the producer needs from this node's enclave.
#[async_trait]
pub trait ProducerEnclave: Send + Sync {
    /// The whole book (all pages) and the last order id.
    async fn book(&self) -> Result<Mirror>;
    async fn begin(&self, quote_blob: &[u8], market_id: u32, term: u64) -> Result<(), LogError>;
    async fn add(&self, entry: &[u8], blob: &[u8]) -> Result<(), LogError>;
    async fn commit(&self) -> Result<Committed, LogError>;
    async fn head(&self) -> Result<Head, LogError>;
    /// The size (FP8) of `user`'s open position `position_id`, if it is open: the reduce_only bound.
    async fn position_size(&self, user: &str, position_id: u32) -> Result<Option<i64>>;
    /// S3b: the enclave's attested close time (ripple-epoch seconds; 0 = none): the next t_batch.
    async fn attested_close_time(&self) -> Result<u64>;
    /// The enclave's fill band in basis points (`FILL_BAND_BP`, read, never a host copy).
    async fn fill_band_bp(&self) -> Result<i64>;
}

/// One client request waiting for a batch.
#[derive(Debug)]
pub enum Req {
    /// `order_id` is ignored: the producer assigns it (D5).
    Place(Place),
    Cancel(Cancel),
    /// E3: a user's signed deposit binding: the DEPOSIT_BINDING entry and its side blob. Answered
    /// `Committed` with `order_id` 0.
    Bind {
        entry: Vec<u8>,
        blob: Vec<u8>,
    },
    /// E5: a user's authorised withdrawal: the WITHDRAW_RESERVE entry and its side blob (the Payment
    /// and the authorisation). Answered `Committed` with `order_id` 0.
    Withdraw {
        entry: Vec<u8>,
        blob: Vec<u8>,
    },
}

impl Req {
    /// Whether the request carries a side blob (it takes one of the record's PERP_LOG_MAX_BLOBS slots).
    pub fn has_blob(&self) -> bool {
        matches!(self, Req::Bind { .. } | Req::Withdraw { .. })
    }
}

/// The requests for the next batch: at most `max_reqs`, in arrival order, stopping before the first one
/// whose side blob would not fit the `blob_room` slots the lead entries left (it waits for the next batch).
pub fn take_for_batch(
    backlog: &mut std::collections::VecDeque<Pending>,
    max_reqs: usize,
    blob_room: usize,
) -> Vec<Pending> {
    let mut n = 0;
    let mut blobs = 0;
    for p in backlog.iter() {
        if n == max_reqs {
            break;
        }
        if p.req.has_blob() {
            if blobs == blob_room {
                break;
            }
            blobs += 1;
        }
        n += 1;
    }
    backlog.drain(..n).collect()
}

/// The answer to one request, sent only after the batch is durable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// In the batch at `seq` (the order's id for a PLACE; the target's for a CANCEL), of leader term
    /// `term`, whose record has chain hash `chain_hash` (10d-1d F2: a client compares it with what the
    /// other members hold at `seq`).
    Committed {
        order_id: u64,
        seq: u64,
        term: u64,
        chain_hash: [u8; 32],
    },
    /// The enclave refused the entry with this code; nothing changed.
    Refused(i64),
    /// No answer can be given (the batch was not committed, or this node stopped producing).
    Failed(String),
    /// D6: this node is not the producing leader (now): ask the leader. Never forwarded.
    NotLeader,
}

#[derive(Debug)]
pub struct Pending {
    pub req: Req,
    pub reply: oneshot::Sender<Reply>,
}

/// What a request will be answered once the batch is durable: Ok(order id) or the refusal.
pub type Deferred = (oneshot::Sender<Reply>, std::result::Result<u64, Reply>);

/// Findings the log loop turns into alarms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Finding {
    /// The enclave refused a matcher proposal twice for the same taker after a re-sync: a host
    /// matcher bug (P4.3).
    MatcherRefused { taker: u64, code: i64 },
}

/// How one batch ended.
#[derive(Debug)]
pub enum BatchEnd {
    Committed {
        committed: Box<Committed>,
        head: Head,
        replies: Vec<Deferred>,
        findings: Vec<Finding>,
        /// the record's side blobs: those of the lead entries the enclave ACCEPTED, framed
        side_blobs: Vec<u8>,
        /// per lead entry: Ok, or the enclave's refusal code
        lead: Vec<std::result::Result<(), i64>>,
    },
    /// No batch was opened; the requests are handed back for the next try.
    NotBegun { why: BeginFail, reqs: Vec<Pending> },
    /// Q-P5: a batch is OPEN in the enclave and cannot be committed, or a commit's outcome is unknown.
    /// The node must stop (sticky) and resign; every request is answered Failed.
    Wedged { why: String, findings: Vec<Finding> },
}

#[derive(Debug)]
pub enum BeginFail {
    /// Δ3: the enclave has seen a higher term than ours.
    StaleTerm,
    /// The enclave has no batch time yet (-92) or the pin was refused: retry next tick.
    NotNow(i64),
    /// The book could not be read before the batch (nothing opened).
    Book(String),
    Other(String),
}

fn code_of(e: &LogError) -> Option<i64> {
    match e {
        LogError::Enclave(LogOutcome::Refused(c))
        | LogError::Enclave(LogOutcome::Transient(c))
        | LogError::Enclave(LogOutcome::Halted(c)) => Some(*c),
        _ => None,
    }
}

/// The inputs one batch is built from.
pub struct BatchIn<'a> {
    pub term: u64,
    pub market_id: u32,
    pub quote_blob: &'a [u8],
    /// The pin the quote blob fixes (the enclave derives the same) and the enclave's band, in bp.
    pub pin: i64,
    pub fill_band_bp: i64,
    /// Side-blob entries to lead the batch with (E1): (entry, blob).
    pub lead: Vec<(Vec<u8>, Vec<u8>)>,
}

/// The matcher state of one batch.
struct Run<'a> {
    enc: &'a dyn ProducerEnclave,
    mirror: Mirror,
    band: Option<(i64, i64)>,
    findings: Vec<Finding>,
    /// The book may differ from the mirror (an unknown add outcome, a dropped GTC remainder).
    dirty: bool,
}

/// Outcome of matching one taker.
enum Matched {
    Done,
    /// The enclave's state is unknown and could not be re-read.
    Lost(String),
}

impl<'a> Run<'a> {
    async fn resync(&mut self) -> Result<()> {
        self.mirror = self
            .enc
            .book()
            .await
            .context("re-reading the enclave book")?;
        self.dirty = false;
        Ok(())
    }

    /// The fill size F-10d-2 (f) requires: min(taker left, maker left[, reduce_only target left]).
    async fn size(&self, t: &BookOrder, m: &BookOrder) -> Result<Option<i64>> {
        let (Some(lt), Some(lm)) = (left(t), left(m)) else {
            return Ok(None);
        };
        let mut s = lt.min(lm);
        if t.target_position_id != 0 {
            match self
                .enc
                .position_size(&t.user_id, t.target_position_id)
                .await?
            {
                Some(p) if p > 0 => s = s.min(p),
                _ => return Ok(None),
            }
        }
        Ok(Some(s))
    }

    /// Match the taker until no candidate is left (P4). Every proposal goes to the enclave, which
    /// decides; a refusal it explains is acted on, the rest end this taker.
    async fn match_taker(&mut self, taker: u64) -> Matched {
        let mut resynced = false;
        let mut unknown = 0u32;
        loop {
            // an add whose outcome is unknown is re-read and retried, but not forever: a node whose
            // book reads succeed while its adds keep failing would otherwise never end the batch
            if unknown > MAX_UNKNOWN_ADDS {
                return Matched::Lost(format!(
                    "{unknown} adds in a row with an unknown outcome while matching order {taker}"
                ));
            }
            if self.dirty {
                if let Err(e) = self.resync().await {
                    return Matched::Lost(format!("{e:#}"));
                }
            }
            let Some(t) = self
                .mirror
                .find(taker)
                .map(|i| self.mirror.orders[i].clone())
            else {
                return Matched::Done; // filled, or gone
            };
            let Some(m) = self.mirror.candidate(taker, self.band).cloned() else {
                return Matched::Done;
            };
            let size = match self.size(&t, &m).await {
                Ok(Some(s)) => s,
                Ok(None) => return Matched::Done,
                Err(e) => return Matched::Lost(format!("{e:#}")),
            };
            let fill = Fill {
                taker_order_id: taker,
                maker_order_id: m.order_id,
                size,
                price: m.limit,
            };
            match self
                .enc
                .add(&crate::log_entry::encode_fill(&fill), &[])
                .await
            {
                Ok(()) => {
                    unknown = 0;
                    self.mirror.fill(taker, m.order_id, size)
                }
                Err(e) => match code_of(&e) {
                    Some(ord::UNFUNDED_MAKER) => {
                        // Δ1: the first crossing maker cannot pay; the enclave re-decides the eviction
                        match self
                            .enc
                            .add(&crate::log_entry::encode_evict(m.order_id), &[])
                            .await
                        {
                            Ok(()) => {
                                unknown = 0;
                                self.mirror.remove(m.order_id)
                            }
                            Err(e) if code_of(&e).is_some() && !resynced => {
                                resynced = true;
                                self.dirty = true;
                            }
                            Err(e) if code_of(&e).is_some() => {
                                self.findings.push(Finding::MatcherRefused {
                                    taker,
                                    code: code_of(&e).unwrap_or(0),
                                });
                                return Matched::Done;
                            }
                            Err(_) => {
                                unknown += 1; // unknown outcome: re-read
                                self.dirty = true;
                            }
                        }
                    }
                    Some(
                        c @ (ord::FILL_PRICE | ord::FILL_SIZE | ord::PRIORITY | ord::SELF_TRADE),
                    ) => {
                        if resynced {
                            self.findings
                                .push(Finding::MatcherRefused { taker, code: c });
                            return Matched::Done;
                        }
                        resynced = true;
                        self.dirty = true;
                    }
                    Some(_) => {
                        // the taker's own leg was refused: its matching ends; a GTC remainder is then
                        // dropped by the enclave (g) when the taker ends, so the mirror re-reads first
                        self.dirty = true;
                        return Matched::Done;
                    }
                    None => {
                        unknown += 1; // unknown outcome: re-read and go on
                        self.dirty = true;
                    }
                },
            }
        }
    }
}

/// Build, match and commit one batch from `reqs` (at most [`MAX_REQS_PER_BATCH`]).
pub async fn produce(
    enc: &dyn ProducerEnclave,
    input: BatchIn<'_>,
    reqs: Vec<Pending>,
) -> BatchEnd {
    // the mirror is read BEFORE the batch opens: a failure here opens nothing
    let mirror = match enc.book().await {
        Ok(m) => m,
        Err(e) => {
            return BatchEnd::NotBegun {
                why: BeginFail::Book(format!("{e:#}")),
                reqs,
            }
        }
    };
    if let Err(e) = enc
        .begin(input.quote_blob, input.market_id, input.term)
        .await
    {
        let why = match code_of(&e) {
            Some(crate::log_client::rc::STALE_TERM) => BeginFail::StaleTerm,
            Some(c) => BeginFail::NotNow(c),
            None => BeginFail::Other(e.to_string()),
        };
        // a transport error leaves begin's outcome unknown: if it did open, the next begin is refused
        // (one batch at a time) and the batch is found open below on the next try
        return BatchEnd::NotBegun { why, reqs };
    }
    let mut run = Run {
        enc,
        mirror,
        band: crate::orderbook::fill_band_range(input.pin, input.fill_band_bp),
        findings: Vec::new(),
        dirty: false,
    };
    let mut replies: Vec<Deferred> = Vec::with_capacity(reqs.len());
    let mut last_taker: Option<u64> = None;
    let wedge = |why: String, run: Run<'_>, replies: Vec<Deferred>, rest: Vec<Pending>| {
        for (tx, _) in replies {
            let _ = tx.send(Reply::Failed("the batch was not committed".into()));
        }
        for p in rest {
            let _ = p
                .reply
                .send(Reply::Failed("the batch was not committed".into()));
        }
        BatchEnd::Wedged {
            why,
            findings: run.findings,
        }
    };

    let mut lead_out = Vec::with_capacity(input.lead.len());
    let mut lead_blobs: Vec<Vec<u8>> = Vec::new();
    for (entry, blob) in &input.lead {
        match enc.add(entry, blob).await {
            Ok(()) => {
                if !blob.is_empty() {
                    lead_blobs.push(blob.clone());
                }
                lead_out.push(Ok(()));
            }
            Err(e) => match code_of(&e) {
                // refused: not in the batch, so its blob is not in the record either
                Some(c) => lead_out.push(Err(c)),
                // unknown: it may be in the batch, and then its blob must be in the record
                None => {
                    return wedge(
                        format!("a lead entry's outcome is unknown ({e})"),
                        run,
                        replies,
                        reqs,
                    )
                }
            },
        }
    }
    let mut it = reqs.into_iter();
    while let Some(p) = it.next() {
        match p.req {
            Req::Bind { entry, blob } | Req::Withdraw { entry, blob } => {
                let r = match enc.add(&entry, &blob).await {
                    Ok(()) => {
                        lead_blobs.push(blob);
                        Ok(0)
                    }
                    Err(e) => match code_of(&e) {
                        Some(c) => Err(Reply::Refused(c)),
                        // unknown: it may be in the batch, and then its blob must be in the record
                        None => {
                            let rest: Vec<Pending> = it.collect();
                            replies.push((p.reply, Err(Reply::Failed(format!("{e}")))));
                            return wedge(
                                format!("a side-blob request's outcome is unknown ({e})"),
                                run,
                                replies,
                                rest,
                            );
                        }
                    },
                };
                replies.push((p.reply, r));
            }
            Req::Cancel(c) => {
                let r = match add_cancel(enc, &c).await {
                    Ok(()) => {
                        run.mirror.remove(c.order_id);
                        Ok(c.order_id)
                    }
                    Err(r) => {
                        run.dirty = true;
                        Err(r)
                    }
                };
                replies.push((p.reply, r));
            }
            Req::Place(mut place) => {
                let mut placed = Err(Reply::Failed("not placed".into()));
                for _attempt in 0..2 {
                    if run.dirty {
                        if let Err(e) = run.resync().await {
                            let rest: Vec<Pending> = it.collect();
                            replies.push((p.reply, Err(Reply::Failed(format!("{e:#}")))));
                            return wedge(
                                format!("the book could not be re-read mid-batch: {e:#}"),
                                run,
                                replies,
                                rest,
                            );
                        }
                    }
                    let Some(id) = run.mirror.next_id() else {
                        placed = Err(Reply::Failed("order ids exhausted".into()));
                        break;
                    };
                    place.order_id = id;
                    let entry = match crate::log_entry::encode_place(&place) {
                        Ok(e) => e,
                        Err(e) => {
                            placed = Err(Reply::Failed(format!("{e:#}")));
                            break;
                        }
                    };
                    match enc.add(&entry, &[]).await {
                        Ok(()) => {
                            run.mirror.place(BookOrder {
                                order_id: id,
                                user_id: place.user_id.clone(),
                                side: place.side,
                                kind: place.kind,
                                tif: place.tif,
                                reduce_only: place.reduce_only,
                                target_position_id: place.target_position_id,
                                limit: place.limit,
                                size: place.size,
                                filled: 0,
                                leverage: place.leverage,
                            });
                            placed = Ok(id);
                            break;
                        }
                        Err(e) => match code_of(&e) {
                            Some(ord::ID_REUSED) => run.dirty = true, // D5: re-read the id, once
                            Some(c) => {
                                placed = Err(Reply::Refused(c));
                                break;
                            }
                            None => {
                                // unknown outcome: the book says whether it is there
                                if let Err(e2) = run.resync().await {
                                    let rest: Vec<Pending> = it.collect();
                                    replies.push((p.reply, Err(Reply::Failed(format!("{e2:#}")))));
                                    return wedge(
                                        format!("an add's outcome is unknown and the book cannot be read: {e2:#}"),
                                        run,
                                        replies,
                                        rest,
                                    );
                                }
                                placed = if run.mirror.find(id).is_some()
                                    || run.mirror.last_order_id >= id
                                {
                                    Ok(id)
                                } else {
                                    Err(Reply::Failed(format!("{e}")))
                                };
                                break;
                            }
                        },
                    }
                }
                if let Ok(id) = placed {
                    last_taker = Some(id);
                    if let Matched::Lost(why) = run.match_taker(id).await {
                        let rest: Vec<Pending> = it.collect();
                        replies.push((p.reply, Ok(id)));
                        return wedge(why, run, replies, rest);
                    }
                }
                replies.push((p.reply, placed));
            }
        }
    }

    // the record's side blobs: those of the lead entries and the bindings the enclave accepted
    let side_blobs = match crate::log_entry::frame_side_blobs(&lead_blobs) {
        Ok(b) => b,
        Err(e) => return wedge(format!("side blobs: {e:#}"), run, replies, vec![]),
    };

    // P5: commit; WITHHELD / UNFUNDED at the taker's end leaves the batch open: re-sync, match the
    // taker again, commit again — once.
    for attempt in 0..2 {
        match enc.commit().await {
            Ok(committed) => {
                let head = match enc.head().await {
                    Ok(h) => h,
                    Err(e) => {
                        return wedge(
                            format!("committed, but the head cannot be read: {e}"),
                            run,
                            replies,
                            vec![],
                        )
                    }
                };
                return BatchEnd::Committed {
                    committed: Box::new(committed),
                    head,
                    replies,
                    findings: run.findings,
                    side_blobs,
                    lead: lead_out,
                };
            }
            Err(e) => match code_of(&e) {
                Some(c @ (ord::WITHHELD | ord::UNFUNDED_MAKER)) if attempt == 0 => {
                    run.dirty = true;
                    match last_taker {
                        Some(t) => {
                            if let Matched::Lost(why) = run.match_taker(t).await {
                                return wedge(why, run, replies, vec![]);
                            }
                        }
                        None => {
                            return wedge(
                                format!("commit refused {c} with no taker in this batch"),
                                run,
                                replies,
                                vec![],
                            )
                        }
                    }
                }
                _ => return wedge(format!("commit failed: {e}"), run, replies, vec![]),
            },
        }
    }
    wedge(
        "commit refused twice: a fillable maker stays withheld (host matcher bug)".into(),
        run,
        replies,
        vec![],
    )
}

/// CANCEL through the enclave, as a reply on refusal.
async fn add_cancel(enc: &dyn ProducerEnclave, c: &Cancel) -> std::result::Result<(), Reply> {
    let entry = crate::log_entry::encode_cancel(c).map_err(|e| Reply::Failed(format!("{e:#}")))?;
    enc.add(&entry, &[]).await.map_err(|e| match code_of(&e) {
        Some(code) => Reply::Refused(code),
        None => Reply::Failed(e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_entry::OrderAuth;
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    const SHORT: u8 = 2;
    const IOC: u8 = 2;
    const BAND_BP: i64 = 200;
    const PIN: i64 = 100_0000_0000; // 100.0 in FP8

    fn be64(b: &[u8], at: usize) -> u64 {
        u64::from_be_bytes(b[at..at + 8].try_into().unwrap())
    }
    fn uid(b: &[u8], at: usize) -> String {
        let s = &b[at..at + 36];
        String::from_utf8(s[..s.iter().position(|c| *c == 0).unwrap_or(36)].to_vec()).unwrap()
    }

    /// An enclave double with F-10d-2's acceptance rules, written independently of the matcher above
    /// (sort by the rule, not by `Mirror::candidate`), so the tests cannot agree with the matcher by
    /// construction.
    #[derive(Default)]
    struct St {
        book: Vec<BookOrder>,
        last_id: u64,
        open: bool,
        taker: Option<u64>,
        unfunded: HashSet<String>,
        positions: HashMap<(String, u32), i64>,
        /// orders the NEXT book() read does not show (a mirror that is stale from the start)
        hidden_once: Vec<u64>,
        /// codes PLACE is refused with, per user
        place_refusal: HashMap<String, i64>,
        /// every FILL proposal is refused with this code (a broken matcher, seen from the enclave)
        refuse_fills: Option<i64>,
        /// begin is refused with this code
        begin_refusal: Option<i64>,
        /// the next PLACE with this id is refused ID_REUSED (the id was taken under the mirror)
        id_taken: Option<u64>,
        seq: u64,
        accepted: Vec<String>,
        clock: u64,
        /// E3: every DEPOSIT_BINDING add is refused with this code
        bind_refusal: Option<i64>,
        wd_refusal: Option<i64>,
    }

    struct Fake(Mutex<St>);

    fn err(c: i64) -> LogError {
        LogError::Enclave(LogOutcome::from_rc(c))
    }

    impl St {
        /// the first unskippable crossing maker of the taker, by sorting
        fn expected(&self, t: &BookOrder) -> Option<BookOrder> {
            let (lo, hi) = crate::orderbook::fill_band_range(PIN, BAND_BP).unwrap();
            let mut c: Vec<BookOrder> = self
                .book
                .iter()
                .filter(|m| m.side != t.side && m.tif == 1 && m.order_id != t.order_id)
                .filter(|m| {
                    if t.side == 1 {
                        m.limit <= t.limit
                    } else {
                        m.limit >= t.limit
                    }
                })
                .filter(|m| m.user_id != t.user_id && m.limit >= lo && m.limit <= hi)
                .cloned()
                .collect();
            c.sort_by_key(|m| (if t.side == 1 { m.limit } else { -m.limit }, m.order_id));
            c.into_iter().next()
        }
        fn get(&self, id: u64) -> Option<BookOrder> {
            self.book.iter().find(|o| o.order_id == id).cloned()
        }
        fn size(&self, t: &BookOrder, m: &BookOrder) -> i64 {
            let mut s = (t.size - t.filled).min(m.size - m.filled);
            if t.target_position_id != 0 {
                s = s.min(
                    *self
                        .positions
                        .get(&(t.user_id.clone(), t.target_position_id))
                        .unwrap_or(&0),
                );
            }
            s
        }
        /// end the taker: refused while a fillable (or unfunded) maker is withheld; drops an IOC rest
        fn end_taker(&mut self) -> Result<(), i64> {
            let Some(tid) = self.taker else { return Ok(()) };
            if let Some(t) = self.get(tid) {
                if let Some(m) = self.expected(&t) {
                    if self.size(&t, &m) > 0 {
                        return Err(if self.unfunded.contains(&m.user_id) {
                            ord::UNFUNDED_MAKER
                        } else {
                            ord::WITHHELD
                        });
                    }
                }
                if t.tif == IOC {
                    self.book.retain(|o| o.order_id != tid);
                }
            }
            self.taker = None;
            Ok(())
        }
    }

    #[async_trait]
    impl ProducerEnclave for Fake {
        async fn book(&self) -> Result<Mirror> {
            let mut s = self.0.lock().unwrap();
            let hidden = std::mem::take(&mut s.hidden_once);
            Ok(Mirror {
                orders: s
                    .book
                    .iter()
                    .filter(|o| !hidden.contains(&o.order_id))
                    .cloned()
                    .collect(),
                last_order_id: s.last_id,
            })
        }
        async fn begin(&self, _q: &[u8], _m: u32, _t: u64) -> Result<(), LogError> {
            let mut s = self.0.lock().unwrap();
            if let Some(c) = s.begin_refusal {
                return Err(err(c));
            }
            assert!(!s.open, "one batch at a time");
            s.open = true;
            Ok(())
        }
        async fn add(&self, e: &[u8], blob: &[u8]) -> Result<(), LogError> {
            let mut s = self.0.lock().unwrap();
            assert!(s.open);
            let b = &e[5..];
            match e[0] {
                crate::log_entry::TYPE_DEPOSIT_BINDING => {
                    assert_eq!(&e[37..69], &sha(blob), "the entry names its blob");
                    if let Some(c) = s.bind_refusal {
                        return Err(err(c));
                    }
                    s.accepted.push(format!("BIND {}", blob.len()));
                }
                crate::log_entry::TYPE_WITHDRAW_RESERVE => {
                    assert_eq!(&e[5..37], &sha(blob), "the entry names its blob");
                    if let Some(c) = s.wd_refusal {
                        return Err(err(c));
                    }
                    s.accepted.push(format!("WD {}", blob.len()));
                }
                crate::log_entry::TYPE_PLACE => {
                    let id = be64(b, 0);
                    let user = uid(b, 8);
                    if let Some(c) = s.place_refusal.get(&user) {
                        return Err(err(*c));
                    }
                    if s.id_taken == Some(id) {
                        s.id_taken = None;
                        s.last_id = id;
                        s.book.push(BookOrder {
                            order_id: id,
                            user_id: "someone".into(),
                            side: 1,
                            kind: 1,
                            tif: 1,
                            reduce_only: 0,
                            target_position_id: 0,
                            limit: 1,
                            size: 1,
                            filled: 0,
                            leverage: 1,
                        });
                        return Err(err(ord::ID_REUSED));
                    }
                    if id <= s.last_id {
                        return Err(err(ord::ID_REUSED));
                    }
                    if let Err(c) = s.end_taker() {
                        return Err(err(c));
                    }
                    let o = BookOrder {
                        order_id: id,
                        user_id: user,
                        side: b[44],
                        kind: b[45],
                        tif: b[46],
                        reduce_only: b[47],
                        target_position_id: u32::from_be_bytes(b[48..52].try_into().unwrap()),
                        limit: be64(b, 52) as i64,
                        size: be64(b, 60) as i64,
                        filled: 0,
                        leverage: be64(b, 68) as i64,
                    };
                    s.last_id = id;
                    s.book.push(o);
                    s.taker = Some(id);
                    s.accepted.push(format!("PLACE {id}"));
                }
                crate::log_entry::TYPE_FILL => {
                    if let Some(c) = s.refuse_fills {
                        return Err(err(c));
                    }
                    let (tid, mid) = (be64(b, 0), be64(b, 8));
                    let (size, price) = (be64(b, 16) as i64, be64(b, 24) as i64);
                    if s.taker != Some(tid) {
                        return Err(err(-145));
                    }
                    let t = s.get(tid).unwrap();
                    let Some(m) = s.expected(&t) else {
                        return Err(err(ord::PRIORITY));
                    };
                    if m.order_id != mid {
                        return Err(err(ord::PRIORITY));
                    }
                    if s.unfunded.contains(&m.user_id) {
                        return Err(err(ord::UNFUNDED_MAKER));
                    }
                    if price != m.limit {
                        return Err(err(ord::FILL_PRICE));
                    }
                    if size != s.size(&t, &m) || size <= 0 {
                        return Err(err(ord::FILL_SIZE));
                    }
                    for id in [tid, mid] {
                        let o = s.book.iter_mut().find(|o| o.order_id == id).unwrap();
                        o.filled += size;
                    }
                    if t.target_position_id != 0 {
                        // a reduce_only fill closes that much of its target (as settlement does)
                        let k = (t.user_id.clone(), t.target_position_id);
                        let p = s.positions.get_mut(&k).unwrap();
                        *p -= size;
                        if *p == 0 {
                            s.positions.remove(&k);
                        }
                    }
                    s.book.retain(|o| o.filled < o.size);
                    s.accepted.push(format!("FILL {tid}x{mid} {size}@{price}"));
                }
                crate::log_entry::TYPE_EVICT => {
                    let id = be64(b, 0);
                    let t = s.taker.and_then(|t| s.get(t));
                    let req = t
                        .and_then(|t| s.expected(&t))
                        .is_some_and(|m| m.order_id == id && s.unfunded.contains(&m.user_id));
                    if !req {
                        return Err(err(-155));
                    }
                    s.book.retain(|o| o.order_id != id);
                    s.accepted.push(format!("EVICT {id}"));
                }
                crate::log_entry::TYPE_CANCEL => {
                    let id = be64(b, 0);
                    if let Err(c) = s.end_taker() {
                        return Err(err(c));
                    }
                    if s.get(id).is_none() {
                        return Err(err(-45));
                    }
                    s.book.retain(|o| o.order_id != id);
                    s.accepted.push(format!("CANCEL {id}"));
                }
                t => panic!("unexpected entry type {t}"),
            }
            Ok(())
        }
        async fn commit(&self) -> Result<Committed, LogError> {
            let mut s = self.0.lock().unwrap();
            if let Err(c) = s.end_taker() {
                return Err(err(c)); // the batch stays open
            }
            s.open = false;
            s.seq += 1;
            Ok(Committed {
                batch: vec![1],
                sig: vec![2],
                cert: vec![3],
                view: [4; 32],
            })
        }
        async fn head(&self) -> Result<Head, LogError> {
            let s = self.0.lock().unwrap();
            Ok(Head {
                seq: s.seq,
                t_batch: 1,
                chain_hash: [9; 32],
                term: 1,
                fenced: false,
                on: true,
            })
        }
        async fn attested_close_time(&self) -> Result<u64> {
            Ok(self.0.lock().unwrap().clock)
        }
        async fn fill_band_bp(&self) -> Result<i64> {
            Ok(BAND_BP)
        }
        async fn position_size(&self, user: &str, pid: u32) -> Result<Option<i64>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .positions
                .get(&(user.to_string(), pid))
                .copied())
        }
    }

    const FP: i64 = 1_0000_0000;

    fn resting(id: u64, user: &str, side: u8, limit: i64, size: i64) -> BookOrder {
        BookOrder {
            order_id: id,
            user_id: user.into(),
            side,
            kind: 1,
            tif: 1,
            reduce_only: 0,
            target_position_id: 0,
            limit,
            size,
            filled: 0,
            leverage: 5 * FP,
        }
    }

    fn place(user: &str, side: u8, limit: i64, size: i64, tif: u8) -> Place {
        Place {
            order_id: 0,
            user_id: user.into(),
            side,
            kind: 1,
            tif,
            reduce_only: 0,
            target_position_id: 0,
            limit,
            size,
            leverage: 5 * FP,
            auth: OrderAuth {
                pubkey: [2; 33],
                sig: vec![0x30; 70],
                nonce: 1,
            },
            expiry: 10,
        }
    }

    fn fake(book: Vec<BookOrder>) -> Fake {
        let last_id = book.iter().map(|o| o.order_id).max().unwrap_or(0);
        Fake(Mutex::new(St {
            book,
            last_id,
            ..Default::default()
        }))
    }

    fn input() -> BatchIn<'static> {
        BatchIn {
            term: 1,
            market_id: 1,
            quote_blob: b"q",
            pin: PIN,
            fill_band_bp: BAND_BP,
            lead: vec![],
        }
    }

    async fn run(f: &Fake, reqs: Vec<Req>) -> (BatchEnd, Vec<oneshot::Receiver<Reply>>) {
        let mut rx = vec![];
        let pend = reqs
            .into_iter()
            .map(|req| {
                let (tx, r) = oneshot::channel();
                rx.push(r);
                Pending { req, reply: tx }
            })
            .collect();
        (produce(f, input(), pend).await, rx)
    }

    fn committed(e: &BatchEnd) -> (&Vec<Deferred>, &Vec<Finding>) {
        match e {
            BatchEnd::Committed {
                replies, findings, ..
            } => (replies, findings),
            other => panic!("not committed: {other:?}"),
        }
    }

    fn accepted(f: &Fake) -> Vec<String> {
        f.0.lock().unwrap().accepted.clone()
    }

    #[tokio::test]
    async fn a_taker_fills_the_best_makers_in_price_time_order_at_their_limits() {
        let f = fake(vec![
            resting(1, "m1", SHORT, 101 * FP, 2 * FP),
            resting(2, "m2", SHORT, 100 * FP, FP),
            resting(3, "m3", SHORT, 100 * FP, FP),
        ]);
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, 3 * FP, 1))]).await;
        let (replies, findings) = committed(&end);
        assert!(findings.is_empty());
        assert_eq!(replies[0].1, Ok(4));
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 4".to_string(),
                format!("FILL 4x2 {}@{}", FP, 100 * FP),
                format!("FILL 4x3 {}@{}", FP, 100 * FP),
                format!("FILL 4x1 {}@{}", FP, 101 * FP),
            ]
        );
    }

    #[tokio::test]
    async fn same_owner_and_out_of_band_makers_are_skipped_never_cancelled() {
        let f = fake(vec![
            resting(1, "t", SHORT, 99 * FP, FP), // the taker's own order: skipped (a)
            resting(2, "m", SHORT, 97 * FP, FP), // below the ±2 % band around 100: skipped (c)
            resting(3, "m", SHORT, 100 * FP, FP), // the one to fill
        ]);
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        committed(&end);
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 4".to_string(),
                format!("FILL 4x3 {}@{}", FP, 100 * FP)
            ]
        );
    }

    #[tokio::test]
    async fn an_unfunded_maker_is_evicted_and_matching_goes_on() {
        let f = fake(vec![
            resting(1, "broke", SHORT, 99 * FP, FP),
            resting(2, "m", SHORT, 100 * FP, FP),
        ]);
        f.0.lock().unwrap().unfunded.insert("broke".into());
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        committed(&end);
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 3".to_string(),
                "EVICT 1".to_string(),
                format!("FILL 3x2 {}@{}", FP, 100 * FP)
            ]
        );
    }

    #[tokio::test]
    async fn a_stale_mirror_is_reread_and_the_batch_still_matches_right() {
        // order 3 (the best maker) is hidden from the first book read
        let f = fake(vec![
            resting(2, "m", SHORT, 100 * FP, FP),
            resting(3, "m2", SHORT, 99 * FP, FP),
        ]);
        f.0.lock().unwrap().hidden_once = vec![3];
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, 2 * FP, 1))]).await;
        let (_, findings) = committed(&end);
        assert!(
            findings.is_empty(),
            "one refusal re-read is not a matcher bug: {findings:?}"
        );
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 4".to_string(),
                format!("FILL 4x3 {}@{}", FP, 99 * FP),
                format!("FILL 4x2 {}@{}", FP, 100 * FP),
            ]
        );
    }

    #[tokio::test]
    async fn a_matcher_the_enclave_keeps_refusing_is_reported_and_the_batch_wedges() {
        let f = fake(vec![resting(1, "m", SHORT, 100 * FP, FP)]);
        f.0.lock().unwrap().refuse_fills = Some(ord::PRIORITY);
        let (end, mut rx) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        match end {
            BatchEnd::Wedged { findings, .. } => {
                assert!(findings.contains(&Finding::MatcherRefused {
                    taker: 2,
                    code: ord::PRIORITY
                }))
            }
            other => panic!("expected a wedge, got {other:?}"),
        }
        assert!(
            f.0.lock().unwrap().open,
            "the enclave batch is still open: that IS the wedge"
        );
        assert!(
            matches!(rx.remove(0).await.unwrap(), Reply::Failed(_)),
            "no success for an uncommitted batch"
        );
    }

    #[tokio::test]
    async fn a_refused_place_is_answered_with_its_code_and_others_go_on() {
        let f = fake(vec![resting(1, "m", SHORT, 100 * FP, FP)]);
        f.0.lock()
            .unwrap()
            .place_refusal
            .insert("late".into(), -109);
        let (end, _) = run(
            &f,
            vec![
                Req::Place(place("late", 1, 101 * FP, FP, 1)),
                Req::Place(place("t", 1, 101 * FP, FP, 1)),
            ],
        )
        .await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Err(Reply::Refused(-109)));
        assert_eq!(replies[1].1, Ok(2));
    }

    #[tokio::test]
    async fn an_order_id_taken_under_the_mirror_is_reread_and_retried_once() {
        let f = fake(vec![]);
        f.0.lock().unwrap().id_taken = Some(1);
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Ok(2));
    }

    #[tokio::test]
    async fn a_stale_term_opens_nothing_and_hands_the_requests_back() {
        let f = fake(vec![]);
        f.0.lock().unwrap().begin_refusal = Some(crate::log_client::rc::STALE_TERM);
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        match end {
            BatchEnd::NotBegun {
                why: BeginFail::StaleTerm,
                reqs,
            } => assert_eq!(reqs.len(), 1),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reduce_only_fill_is_bounded_by_the_target_position() {
        let f = fake(vec![resting(1, "m", SHORT, 100 * FP, 5 * FP)]);
        f.0.lock()
            .unwrap()
            .positions
            .insert(("t".into(), 7), FP / 2);
        let mut p = place("t", 1, 101 * FP, 3 * FP, IOC);
        p.reduce_only = 1;
        p.target_position_id = 7;
        let (end, _) = run(&f, vec![Req::Place(p)]).await;
        committed(&end);
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 2".to_string(),
                format!("FILL 2x1 {}@{}", FP / 2, 100 * FP)
            ]
        );
    }

    #[tokio::test]
    async fn a_withheld_commit_rematches_the_taker_once_and_commits() {
        // the second taker's best maker appears only after the first book read (hidden), and the
        // matcher found nothing for it, so commit is refused WITHHELD first
        let f = fake(vec![resting(1, "m", SHORT, 100 * FP, FP)]);
        f.0.lock().unwrap().hidden_once = vec![1];
        let (end, _) = run(&f, vec![Req::Place(place("t", 1, 101 * FP, FP, 1))]).await;
        committed(&end);
        assert_eq!(
            accepted(&f),
            vec![
                "PLACE 2".to_string(),
                format!("FILL 2x1 {}@{}", FP, 100 * FP)
            ]
        );
    }

    /// An add that keeps failing without an enclave answer, while the book reads fine, ends the batch
    /// (wedge) after a bounded number of tries instead of spinning.
    #[tokio::test]
    async fn fills_that_keep_failing_without_an_answer_wedge_instead_of_spinning() {
        struct Flaky(Fake, Mutex<u32>);
        #[async_trait]
        impl ProducerEnclave for Flaky {
            async fn book(&self) -> Result<Mirror> {
                self.0.book().await
            }
            async fn begin(&self, q: &[u8], m: u32, t: u64) -> Result<(), LogError> {
                self.0.begin(q, m, t).await
            }
            async fn add(&self, e: &[u8], b: &[u8]) -> Result<(), LogError> {
                if e[0] == crate::log_entry::TYPE_FILL {
                    *self.1.lock().unwrap() += 1;
                    return Err(LogError::Transport("connection reset".into()));
                }
                self.0.add(e, b).await
            }
            async fn commit(&self) -> Result<Committed, LogError> {
                self.0.commit().await
            }
            async fn head(&self) -> Result<Head, LogError> {
                self.0.head().await
            }
            async fn position_size(&self, u: &str, p: u32) -> Result<Option<i64>> {
                self.0.position_size(u, p).await
            }
            async fn attested_close_time(&self) -> Result<u64> {
                self.0.attested_close_time().await
            }
            async fn fill_band_bp(&self) -> Result<i64> {
                self.0.fill_band_bp().await
            }
        }
        let f = Flaky(
            fake(vec![resting(1, "m1", SHORT, 100 * FP, FP)]),
            Mutex::new(0),
        );
        let (tx, _rx) = oneshot::channel();
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            produce(
                &f,
                input(),
                vec![Pending {
                    req: Req::Place(place("t", 1, 100 * FP, FP, 1)),
                    reply: tx,
                }],
            ),
        )
        .await
        .expect("the batch must end, not spin");
        assert!(matches!(end, BatchEnd::Wedged { .. }), "{end:?}");
        assert_eq!(*f.1.lock().unwrap(), MAX_UNKNOWN_ADDS + 1);
    }

    /// A lead entry's blob goes into the record only if the enclave accepted the entry.
    #[tokio::test]
    async fn only_accepted_lead_entries_put_their_blob_in_the_record() {
        struct Lead(Fake, Option<i64>);
        #[async_trait]
        impl ProducerEnclave for Lead {
            async fn book(&self) -> Result<Mirror> {
                self.0.book().await
            }
            async fn begin(&self, q: &[u8], m: u32, t: u64) -> Result<(), LogError> {
                self.0.begin(q, m, t).await
            }
            async fn add(&self, e: &[u8], b: &[u8]) -> Result<(), LogError> {
                if e[0] == crate::log_entry::TYPE_MANIFESTS {
                    return self.1.map_or(Ok(()), |c| Err(err(c)));
                }
                self.0.add(e, b).await
            }
            async fn commit(&self) -> Result<Committed, LogError> {
                self.0.commit().await
            }
            async fn head(&self) -> Result<Head, LogError> {
                self.0.head().await
            }
            async fn position_size(&self, u: &str, p: u32) -> Result<Option<i64>> {
                self.0.position_size(u, p).await
            }
            async fn attested_close_time(&self) -> Result<u64> {
                self.0.attested_close_time().await
            }
            async fn fill_band_bp(&self) -> Result<i64> {
                self.0.fill_band_bp().await
            }
        }
        let blob = crate::log_entry::manifests_blob(&[vec![7; 10]]).unwrap();
        for (answer, want_blobs, want_lead) in [
            (
                None,
                crate::log_entry::frame_side_blobs(&[blob.clone()]).unwrap(),
                Ok(()),
            ),
            (Some(-72), vec![], Err(-72)),
        ] {
            let f = Lead(fake(vec![]), answer);
            let mut inp = input();
            inp.lead = vec![(crate::log_entry::encode_manifests(&blob), blob.clone())];
            match produce(&f, inp, vec![]).await {
                BatchEnd::Committed {
                    side_blobs, lead, ..
                } => {
                    assert_eq!(side_blobs, want_blobs);
                    assert_eq!(lead, vec![want_lead]);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    fn sha(b: &[u8]) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(b).into()
    }

    fn bind(n: usize) -> Req {
        let blob = vec![0xB0; n];
        Req::Bind {
            entry: crate::log_entry::encode_binding(&[7; 32], &blob),
            blob,
        }
    }

    #[tokio::test]
    async fn a_binding_rides_the_batch_and_its_blob_the_record() {
        let f = fake(vec![]);
        let (end, _) = run(
            &f,
            vec![bind(3), Req::Place(place("t", 1, 100 * FP, FP, 1)), bind(4)],
        )
        .await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Ok(0), "a binding is answered committed");
        assert_eq!(replies[2].1, Ok(0));
        assert_eq!(accepted(&f), vec!["BIND 3", "PLACE 1", "BIND 4"]);
        let BatchEnd::Committed { side_blobs, .. } = &end else {
            unreachable!()
        };
        assert_eq!(
            *side_blobs,
            crate::log_entry::frame_side_blobs(&[vec![0xB0; 3], vec![0xB0; 4]]).unwrap()
        );
    }

    fn wd(n: usize) -> Req {
        let blob = vec![0xD0; n];
        Req::Withdraw {
            entry: crate::log_entry::encode_wd_reserve(&blob),
            blob,
        }
    }

    #[tokio::test]
    async fn a_withdrawal_reserve_rides_the_batch_and_its_blob_the_record() {
        let f = fake(vec![]);
        let (end, _) = run(&f, vec![wd(5), bind(3)]).await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Ok(0), "a reserve is answered committed");
        assert_eq!(accepted(&f), vec!["WD 5", "BIND 3"]);
        let BatchEnd::Committed { side_blobs, .. } = &end else {
            unreachable!()
        };
        assert_eq!(
            *side_blobs,
            crate::log_entry::frame_side_blobs(&[vec![0xD0; 5], vec![0xB0; 3]]).unwrap()
        );
        assert!(wd(1).has_blob(), "a reserve takes a side-blob slot");
    }

    #[tokio::test]
    async fn a_refused_reserve_is_answered_with_its_code_and_leaves_no_blob() {
        let f = fake(vec![]);
        f.0.lock().unwrap().wd_refusal = Some(-2004);
        let (end, _) = run(&f, vec![wd(5)]).await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Err(Reply::Refused(-2004)));
        let BatchEnd::Committed { side_blobs, .. } = &end else {
            unreachable!()
        };
        assert!(side_blobs.is_empty());
    }

    #[tokio::test]
    async fn a_refused_binding_is_answered_with_its_code_and_leaves_no_blob() {
        let f = fake(vec![]);
        f.0.lock().unwrap().bind_refusal = Some(-312);
        let (end, _) = run(&f, vec![bind(3)]).await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Err(Reply::Refused(-312)));
        let BatchEnd::Committed { side_blobs, .. } = &end else {
            unreachable!()
        };
        assert!(side_blobs.is_empty());
    }

    #[test]
    fn bindings_take_only_the_blob_slots_left() {
        let mut q = std::collections::VecDeque::new();
        let mut push = |r: Req| {
            let (tx, _rx) = oneshot::channel();
            q.push_back(Pending { req: r, reply: tx });
        };
        push(Req::Place(place("a", 1, FP, FP, 1)));
        push(bind(1));
        push(Req::Place(place("b", 1, FP, FP, 1)));
        push(bind(2));
        push(Req::Place(place("c", 1, FP, FP, 1)));
        let got = take_for_batch(&mut q, 256, 1);
        assert_eq!(got.len(), 3, "stops before the second binding");
        assert_eq!(q.len(), 2, "the rest waits, in order");
        assert!(q[0].req.has_blob());
        let got = take_for_batch(&mut q, 256, 0);
        assert!(
            got.is_empty() && q.len() == 2,
            "no room: a binding at the head waits"
        );
        let got = take_for_batch(&mut q, 1, 16);
        assert_eq!(got.len(), 1, "the request cap");
        assert!(!q[0].req.has_blob());
    }

    #[tokio::test]
    async fn a_cancel_is_answered_and_leaves_the_book() {
        let f = fake(vec![resting(1, "m", SHORT, 100 * FP, FP)]);
        let c = Cancel {
            order_id: 1,
            user_id: "m".into(),
            auth: OrderAuth {
                pubkey: [2; 33],
                sig: vec![0x30; 70],
                nonce: 1,
            },
        };
        let (end, _) = run(&f, vec![Req::Cancel(c)]).await;
        let (replies, _) = committed(&end);
        assert_eq!(replies[0].1, Ok(1));
        assert!(f.0.lock().unwrap().book.is_empty());
    }
}

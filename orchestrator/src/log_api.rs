//! #225 10d-1c P8/D6/D7: the order API in replicated-log mode.
//!
//! The OWNER signs the order (or the cancel); the node only frames it. The enclave verifies the signature
//! over its canonical message (`PERP_ORDER_AUTH_v1` / `PERP_CANCEL_AUTH_v1`, see docs) at every node, so
//! the host never checks it (that would be decoration) and the host's own auth layer is not in front of
//! these routes: in log mode a server credential is not an order's authority.
//!
//! The gate sits OUTSIDE the auth layer. Once the log is set up on this node it:
//!   - serves `POST /v1/orders` and `DELETE /v1/orders/{id}` from owner-signed bodies, while this node is
//!     the producing leader (D6: 503 otherwise, never forwarded);
//!   - answers 503 on every other trading route (D7: the legacy order paths are unreachable; reads come
//!     in 10d-1d);
//!   - serves `POST /v1/deposit-binding` from a binder-signed body (`PERP_BIND_AUTH_v1`, crate::bind_auth),
//!     framed as the E3 entry and its side blob, on the same leader rule;
//!   - serves `POST /v1/withdraw` from a user-signed body (`PERP_WITHDRAW_AUTH_v1`) as an E5
//!     WITHDRAW_RESERVE, on the same leader rule, and hands the committed Payment to the payout;
//!   - serves `GET /v1/log/batch/{seq}` from this node's store (10d-1d F2: is a batch final here);
//!   - serves the reads (10d-1d R1-R3) from this node's enclave: `GET /v1/markets/{m}/orderbook`,
//!     `GET /v1/orders?user_id=`, `GET /v1/account/balance?user_id=`, each with the enclave seq it was
//!     read at and this node's final seq; 503 on a halted node, on the producing leader (a read there
//!     could see a batch still being built), and on a node more than `READ_MAX_LAG` batches behind;
//!   - lets everything else through (status, markets list, attestation, ...).
//!
//! Before the log is set up (legacy mode) it lets everything through.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::State;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, oneshot, watch};

use crate::log_client::{BookOrder, LogError};
use crate::log_entry::{Cancel, OrderAuth, Place};
use crate::log_node::Leadership;
use crate::log_producer::{Pending, Reply, Req};

/// What the gate needs once the log runs on this node.
pub struct LogApi {
    pub queue: mpsc::Sender<Pending>,
    pub leadership: watch::Receiver<Leadership>,
    /// This node's wall clock, ripple-epoch seconds (the expired-order pre-filter).
    pub wall_ripple_secs: fn() -> u64,
    /// How long a request waits for its batch to be durable.
    pub reply_timeout: Duration,
    /// This node's log store directory (F2 answers from the files in it).
    pub store_dir: std::path::PathBuf,
    /// R1: the enclave the reads are served from.
    pub reads: Arc<dyn LogReads>,
    /// R2/R3: this node's log status (halted, final seq, the highest seq seen).
    pub health: Arc<crate::log_node::LogHealth>,
    /// E5: the withdrawal parts (None: `POST /v1/withdraw` is refused before anything is reserved).
    pub withdraw: Option<crate::log_withdraw::LogWithdraw>,
}

/// 10d-1d R1: what the reads take from this node's enclave.
#[async_trait::async_trait]
pub trait LogReads: Send + Sync {
    async fn read_head(&self) -> Result<crate::log_client::ReadHead, LogError>;
    async fn book(&self) -> Result<Vec<BookOrder>, LogError>;
    /// `None`: the enclave has no account by that id.
    async fn balance(&self, user: &str) -> Result<Option<serde_json::Value>, LogError>;
}

#[async_trait::async_trait]
impl LogReads for crate::log_client::LogClient {
    async fn read_head(&self) -> Result<crate::log_client::ReadHead, LogError> {
        crate::log_client::LogClient::read_head(self).await
    }
    async fn book(&self) -> Result<Vec<BookOrder>, LogError> {
        Ok(self.book_all().await?.orders)
    }
    async fn balance(&self, user: &str) -> Result<Option<serde_json::Value>, LogError> {
        crate::log_client::LogClient::balance(self, user).await
    }
}

/// R3 (K): a non-leader serves reads only while its enclave is at most this many batches behind the
/// highest seq it has seen a member announce.
pub const READ_MAX_LAG: u64 = 2;

pub type LogApiCell = Arc<OnceLock<LogApi>>;

/// An order is certainly dead when its expiry is this far behind the wall clock: S3b keeps t_batch
/// within this of the wall clock, and the enclave refuses expiry < t_batch.
const EXPIRED_SLACK_SECS: u64 = crate::log_node::S3B_MAX_CLOCK_AGE_SECS;

/// Trading routes the legacy engine served: unreachable in log mode (D7).
fn is_trading_path(path: &str) -> bool {
    path == "/v1/orders"
        || path.starts_with("/v1/orders/")
        || path.starts_with("/v1/positions/")
        || path.starts_with("/v1/account/")
        || path == "/v1/withdraw"
        || path == "/v1/deposit-binding"
        || path.starts_with("/v1/markets/")
}

fn answer(status: StatusCode, v: serde_json::Value) -> Response {
    (status, Json(v)).into_response()
}

fn bad(msg: impl Into<String>) -> Response {
    answer(
        StatusCode::BAD_REQUEST,
        json!({"status": "error", "message": msg.into()}),
    )
}

pub async fn log_mode_gate(
    State(cell): State<LogApiCell>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let Some(api) = cell.get() else {
        return next.run(request).await;
    };
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    if method == Method::GET {
        if let Some(seq) = path.strip_prefix("/v1/log/batch/") {
            return batch_state(&api.store_dir, seq);
        }
        let query = request.uri().query().unwrap_or("").to_string();
        let read = if path == "/v1/account/balance" {
            Some(Read::Balance)
        } else if path == "/v1/orders" {
            Some(Read::Orders)
        } else if path.starts_with("/v1/markets/") && path.ends_with("/orderbook") {
            Some(Read::Depth)
        } else {
            None
        };
        if let Some(r) = read {
            return serve_read(api, r, &query).await;
        }
    }
    if !is_trading_path(&path) {
        return next.run(request).await;
    }
    let body = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(b) => b,
        Err(_) => return bad("unreadable body"),
    };
    if method == Method::POST && path == "/v1/orders" {
        return match parse_place(&body, (api.wall_ripple_secs)()) {
            Ok(p) => submit(api, Req::Place(p)).await,
            Err(m) => bad(m),
        };
    }
    if method == Method::POST && path == "/v1/deposit-binding" {
        return match parse_binding(&body, (api.wall_ripple_secs)()) {
            Ok((entry, blob)) => submit(api, Req::Bind { entry, blob }).await,
            Err(m) => bad(m),
        };
    }
    if method == Method::POST && path == "/v1/withdraw" {
        return serve_withdraw(api, &body).await;
    }
    if method == Method::DELETE {
        if let Some(id) = path.strip_prefix("/v1/orders/") {
            let Ok(order_id) = id.parse::<u64>() else {
                return bad("order id must be an unsigned integer");
            };
            return match parse_cancel(&body, order_id) {
                Ok(c) => submit(api, Req::Cancel(c)).await,
                Err(m) => bad(m),
            };
        }
    }
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"status": "error", "message": "not served in replicated-log mode"}),
    )
}

fn not_leader() -> Response {
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"status": "error", "message": "this node is not the log leader; send it to the leader"}),
    )
}

/// Queue one request for the producer and wait for its batch to be durable.
async fn enqueue(api: &LogApi, req: Req) -> Result<Reply, Response> {
    let leader = api.leadership.borrow().clone();
    if !leader.producing {
        return Err(not_leader());
    }
    let (tx, rx) = oneshot::channel();
    if api.queue.try_send(Pending { req, reply: tx }).is_err() {
        return Err(answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "the producer queue is full; retry"}),
        ));
    }
    match tokio::time::timeout(api.reply_timeout, rx).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(_)) | Err(_) => Err(answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "no answer from the producer; the request may or may not be in the log"}),
        )),
    }
}

/// The answer to a reply that is not a commit.
fn not_committed(r: Reply) -> Response {
    match r {
        Reply::Refused(code) => answer(
            StatusCode::CONFLICT,
            json!({"status": "refused", "code": code}),
        ),
        Reply::NotLeader => not_leader(),
        Reply::Failed(m) => answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": m}),
        ),
        Reply::Committed { .. } => answer(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"status": "error", "message": "unexpected commit"}),
        ),
    }
}

async fn submit(api: &LogApi, req: Req) -> Response {
    let binding = matches!(req, Req::Bind { .. });
    match enqueue(api, req).await {
        Err(resp) => resp,
        Ok(Reply::Committed {
            seq,
            term,
            chain_hash,
            ..
        }) if binding => answer(
            StatusCode::OK,
            json!({
                "status": "committed",
                "seq": seq,
                "term": term,
                "chain_hash": hex::encode(chain_hash),
            }),
        ),
        Ok(Reply::Committed {
            order_id,
            seq,
            term,
            chain_hash,
        }) => answer(
            StatusCode::OK,
            json!({
                "status": "committed",
                "order_id": order_id,
                "seq": seq,
                "term": term,
                "chain_hash": hex::encode(chain_hash),
            }),
        ),
        Ok(r) => not_committed(r),
    }
}

/// E5: `POST /v1/withdraw` from the user-signed body (`PERP_WITHDRAW_AUTH_v1`, the legacy route's
/// body). The leader builds the Payment, proposes the reserve, and once it is durable hands the
/// Payment to the payout (sign-only co-signatures, submit). Refused before anything is reserved when
/// this node has no payout configured.
async fn serve_withdraw(api: &LogApi, body: &[u8]) -> Response {
    let Some(w) = api.withdraw.as_ref() else {
        return answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "withdrawals are not configured on this node (signers, signing relay)"}),
        );
    };
    let req: crate::withdrawal::WithdrawRequest = match serde_json::from_slice(body) {
        Ok(r) => r,
        Err(e) => return bad(format!("bad withdrawal body: {e}")),
    };
    if !api.leadership.borrow().producing {
        return not_leader();
    }
    let chain = match w.chain.read().await {
        Ok(c) => c,
        Err(e) => {
            return answer(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"status": "error", "message": format!("cannot read the escrow / ledger: {e:#}")}),
            )
        }
    };
    let p = match crate::log_withdraw::prepare(
        &req,
        &w.escrow,
        w.quorum,
        chain.account_seq,
        chain.high_water,
        chain.validated,
    ) {
        Ok(p) => p,
        Err(m) => return bad(m),
    };
    // As late as possible before the reserve: a Payment that would be included but fail (tec*)
    // consumes the escrow Sequence and delivers nothing.
    let dest = match w.chain.dest(&req.destination).await {
        Ok(d) => d,
        Err(e) => {
            return answer(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"status": "error", "message": format!("cannot read the destination account: {e:#}")}),
            )
        }
    };
    if let Some(m) =
        crate::log_withdraw::dest_refusal(&dest, req.destination_tag.is_some(), p.amount_fp8 / 100)
    {
        return bad(m);
    }
    let req = Req::Withdraw {
        entry: p.entry.clone(),
        blob: p.blob.clone(),
    };
    match enqueue(api, req).await {
        Err(resp) => resp,
        Ok(Reply::Committed {
            seq,
            term,
            chain_hash,
            ..
        }) => {
            let (sequence, last_ledger) = (p.sequence, p.last_ledger);
            w.payout.pay(p).await;
            answer(
                StatusCode::OK,
                json!({
                    "status": "committed",
                    "seq": seq,
                    "term": term,
                    "chain_hash": hex::encode(chain_hash),
                    "escrow_sequence": sequence,
                    "last_ledger_sequence": last_ledger,
                    "message": "reserved in the log; the Payment is being signed and submitted",
                }),
            )
        }
        Ok(r) => not_committed(r),
    }
}

#[derive(Clone, Copy)]
enum Read {
    Balance,
    Orders,
    Depth,
}

fn unavailable(msg: &str) -> Response {
    answer(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"status": "error", "message": msg}),
    )
}

/// The value of `key` in the query string; a key given twice is an error (which one would count?).
fn query_param<'a>(query: &'a str, key: &str) -> Result<Option<&'a str>, String> {
    let mut vals = query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .filter(|(k, _)| *k == key)
        .map(|(_, v)| v);
    let first = vals.next();
    if vals.next().is_some() {
        return Err(format!("{key} is given more than once"));
    }
    Ok(first)
}

/// 10d-1d R1-R3: one read from this node's enclave, at the enclave seq it reports. The head is read
/// before and after; a batch applied in between makes the read retry once, then 503 (the answer must
/// name the one seq it was read at).
async fn serve_read(api: &LogApi, r: Read, query: &str) -> Response {
    // R2: a halted node's state is not the cluster's
    if api.health.refuses_trading() {
        return unavailable(
            "this node's replicated state is not the cluster's (halted); use another node",
        );
    }
    // The producing leader does not serve: its builder is open for most of each batch, and the
    // followers serve the same committed state.
    if api.leadership.borrow().producing {
        return unavailable("reads are not served on the log leader; ask another member");
    }
    let user = match r {
        Read::Balance | Read::Orders => match query_param(query, "user_id") {
            Err(m) => return bad(m),
            Ok(Some(u)) if crate::log_client::plain_account_id(u) => Some(u.to_string()),
            _ => return bad("user_id: a plain account id is required"),
        },
        Read::Depth => None,
    };
    let levels = match query_param(query, "levels") {
        Err(m) => return bad(m),
        Ok(None) => 20,
        Ok(Some(v)) => match v.parse::<usize>() {
            Ok(n) => n.min(100),
            Err(_) => return bad("levels must be an unsigned integer"),
        },
    };
    // R5': a seqlock over the head. Accept only if both head reads show one seq, no open batch and no
    // fence (the auditor's refinement: a failed prologue/apply fences with seq unchanged and the
    // builder closed, so seq + open alone would accept damaged state).
    let clean = |h: &crate::log_client::ReadHead| !h.builder_open && !h.fenced;
    for _ in 0..2 {
        let Ok(head1) = api.reads.read_head().await else {
            return unavailable("the enclave did not answer");
        };
        if head1.fenced {
            return unavailable(
                "this node's replicated state is not the cluster's (fenced); use another node",
            );
        }
        let before = head1.seq;
        // R3: not too far behind what the members have announced
        let seen = api.health.snapshot().max_seen_seq.unwrap_or(0);
        if before.saturating_add(READ_MAX_LAG) < seen {
            return unavailable("this node is behind the cluster; ask another member");
        }
        let data = match r {
            Read::Balance => match api.reads.balance(user.as_deref().unwrap_or("")).await {
                Ok(Some(v)) => Ok(v),
                Ok(None) => Err(answer(
                    StatusCode::NOT_FOUND,
                    json!({"status": "error", "message": "no account by this id"}),
                )),
                Err(_) => Err(unavailable("the enclave did not answer")),
            },
            Read::Orders | Read::Depth => match api.reads.book().await {
                Ok(book) => match r {
                    Read::Orders => Ok(orders_json(&book, user.as_deref().unwrap_or(""))),
                    _ => depth_json(&book, levels).map_err(|m| unavailable(&m)),
                },
                Err(_) => Err(unavailable("the enclave did not answer")),
            },
        };
        let Ok(head2) = api.reads.read_head().await else {
            return unavailable("the enclave did not answer");
        };
        if head2.seq != before || !clean(&head1) || !clean(&head2) {
            continue;
        }
        return match data {
            Ok(v) => answer(
                StatusCode::OK,
                json!({
                    "status": "success",
                    "data": v,
                    "seq": before,
                    "final_seq": api.health.snapshot().final_seq,
                }),
            ),
            Err(resp) => resp,
        };
    }
    unavailable("the log moved during the read; retry")
}

fn fp8_str(v: i64) -> String {
    let sign = if v < 0 { "-" } else { "" };
    let a = v.unsigned_abs();
    format!("{sign}{}.{:08}", a / 100_000_000, a % 100_000_000)
}

/// R1: one account's live orders from the enclave book.
fn orders_json(book: &[BookOrder], user: &str) -> serde_json::Value {
    let rows: Vec<_> = book
        .iter()
        .filter(|o| o.user_id == user)
        .map(|o| {
            json!({
                "order_id": o.order_id,
                "side": o.side,
                "kind": o.kind,
                "tif": o.tif,
                "reduce_only": o.reduce_only,
                "target_position_id": o.target_position_id,
                "limit": fp8_str(o.limit),
                "size": fp8_str(o.size),
                "filled": fp8_str(o.filled),
                "leverage": fp8_str(o.leverage),
            })
        })
        .collect();
    json!({ "orders": rows })
}

/// R1: book depth, price levels of the remaining size: bids (side 1, long) high to low, asks (side 2,
/// short) low to high, `levels` per side.
fn depth_json(book: &[BookOrder], levels: usize) -> Result<serde_json::Value, String> {
    use std::collections::BTreeMap;
    let mut bids: BTreeMap<i64, i64> = BTreeMap::new();
    let mut asks: BTreeMap<i64, i64> = BTreeMap::new();
    for o in book {
        let rest = o
            .size
            .checked_sub(o.filled)
            .filter(|r| *r >= 0)
            .ok_or_else(|| format!("order {} has filled above its size", o.order_id))?;
        if rest == 0 {
            continue;
        }
        let side = match o.side {
            1 => &mut bids,
            2 => &mut asks,
            s => return Err(format!("order {} has side {s}", o.order_id)),
        };
        let lvl = side.entry(o.limit).or_insert(0);
        *lvl = lvl
            .checked_add(rest)
            .ok_or_else(|| format!("level {} overflows", o.limit))?;
    }
    let row = |(p, s): (&i64, &i64)| [fp8_str(*p), fp8_str(*s)];
    Ok(json!({
        "bids": bids.iter().rev().take(levels).map(row).collect::<Vec<_>>(),
        "asks": asks.iter().take(levels).map(row).collect::<Vec<_>>(),
    }))
}

/// 10d-1d F2: what this node holds at `seq`. "final": the record and a certificate (verified in the
/// enclave before it was stored); "stored": the record, no certificate yet; "unknown": no record. A
/// client told "committed" at S asks any member: S final there under a different chain hash means its
/// order is not in the log (orphaned) and its nonce is free again. Read from the files, bounded, like a
/// peer fetch (they are only ever renamed into place whole).
fn batch_state(store_dir: &std::path::Path, seq: &str) -> Response {
    use crate::log_transport::served;
    use crate::log_wire::FetchKind;
    let Ok(seq) = seq.parse::<u64>() else {
        return bad("seq must be an unsigned integer");
    };
    let Some(body) = served(store_dir, FetchKind::Record, seq) else {
        return answer(StatusCode::OK, json!({"seq": seq, "state": "unknown"}));
    };
    let rec = match crate::log_store::decode_record(&body) {
        Ok(r) if r.seq == seq => r,
        _ => {
            return answer(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"status": "error", "message": "the stored record is unreadable"}),
            )
        }
    };
    let Some(term) = crate::log_store::batch_term(&rec.batch) else {
        return answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "the stored record has no batch header"}),
        );
    };
    let certified = served(store_dir, FetchKind::Cert, seq)
        .is_some_and(|c| crate::log_store::decode_cert(&c, seq).is_ok());
    answer(
        StatusCode::OK,
        json!({
            "seq": seq,
            "state": if certified { "final" } else { "stored" },
            "term": term,
            "chain_hash": hex::encode(rec.chain_hash),
        }),
    )
}

/// A u64 given as a JSON number or a decimal string (a nonce can exceed 2^53).
#[derive(Deserialize)]
#[serde(untagged)]
enum U64 {
    N(u64),
    S(String),
}

impl U64 {
    fn get(&self, what: &str) -> Result<u64, String> {
        match self {
            U64::N(n) => Ok(*n),
            U64::S(s) => s
                .parse()
                .map_err(|_| format!("{what}: not an unsigned integer")),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlaceBody {
    user_id: String,
    side: u8,
    kind: u8,
    tif: u8,
    reduce_only: u8,
    #[serde(default)]
    target_position_id: u32,
    /// FP8 raw integers, as decimal strings (exactly what the owner signed)
    limit: String,
    size: String,
    leverage: String,
    nonce: U64,
    expiry: U64,
    pubkey: String,
    sig: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelBody {
    user_id: String,
    /// the TARGET order's nonce (the one its owner signed it with)
    nonce: U64,
    pubkey: String,
    sig: String,
}

fn fp8(s: &str, what: &str) -> Result<i64, String> {
    match s.parse::<i64>() {
        Ok(v) if v > 0 => Ok(v),
        _ => Err(format!(
            "{what}: a positive FP8 raw integer (decimal string) is required"
        )),
    }
}

fn auth(pubkey: &str, sig: &str, nonce: u64) -> Result<OrderAuth, String> {
    let pk = hex::decode(pubkey).map_err(|_| "pubkey: hex required".to_string())?;
    let pubkey: [u8; 33] = pk
        .try_into()
        .map_err(|_| "pubkey: 33 bytes required".to_string())?;
    if !matches!(pubkey[0], 0x02 | 0x03 | 0xED) {
        return Err("pubkey: a secp256k1 (02/03) or ed25519 (ED) key is required".into());
    }
    let sig = hex::decode(sig).map_err(|_| "sig: hex required".to_string())?;
    let max = crate::log_entry::AUTH_SIG_LEN;
    if sig.is_empty() || sig.len() > max || (pubkey[0] == 0xED && sig.len() != 64) {
        return Err(format!(
            "sig: 1..={max} bytes (64 for an ed25519 key) required"
        ));
    }
    if nonce == 0 {
        return Err("nonce: must be > 0".into());
    }
    Ok(OrderAuth { pubkey, sig, nonce })
}

fn user(u: &str) -> Result<String, String> {
    if u.is_empty() || u.len() >= crate::log_entry::USER_ID_SIZE || u.contains('\0') {
        return Err("user_id: 1..=35 bytes, no NUL".into());
    }
    Ok(u.to_string())
}

/// Shape only (lengths, ranges): the enclave verifies the owner's signature and everything stateful.
fn parse_place(body: &[u8], wall_now: u64) -> Result<Place, String> {
    let b: PlaceBody = serde_json::from_slice(body).map_err(|e| format!("body: {e}"))?;
    if !matches!(b.side, 1 | 2) || !matches!(b.kind, 1 | 2) || !matches!(b.tif, 1 | 2) {
        return Err("side, kind, tif: 1 or 2".into());
    }
    if b.reduce_only > 1 {
        return Err("reduce_only: 0 or 1".into());
    }
    let expiry = b.expiry.get("expiry")?;
    // the one cheap liveness filter: an order whose window certainly closed never reaches a batch
    if expiry.saturating_add(EXPIRED_SLACK_SECS) < wall_now {
        return Err("expiry: already passed".into());
    }
    Ok(Place {
        order_id: 0,
        user_id: user(&b.user_id)?,
        side: b.side,
        kind: b.kind,
        tif: b.tif,
        reduce_only: b.reduce_only,
        target_position_id: b.target_position_id,
        limit: fp8(&b.limit, "limit")?,
        size: fp8(&b.size, "size")?,
        leverage: fp8(&b.leverage, "leverage")?,
        auth: auth(&b.pubkey, &b.sig, b.nonce.get("nonce")?)?,
        expiry,
    })
}

fn parse_cancel(body: &[u8], order_id: u64) -> Result<Cancel, String> {
    let b: CancelBody = serde_json::from_slice(body).map_err(|e| format!("body: {e}"))?;
    Ok(Cancel {
        order_id,
        user_id: user(&b.user_id)?,
        auth: auth(&b.pubkey, &b.sig, b.nonce.get("nonce")?)?,
    })
}

/// E3: the binder's PERP_BIND_AUTH_v1 authorisation (`crate::bind_auth`) — the same JSON body the
/// legacy `/v1/deposit-binding` route takes — framed as the enclave's E3 side blob. Shape only, plus
/// the one cheap liveness filter the order route has: an authorisation whose expiry certainly passed
/// never reaches a batch. The enclave rebuilds the statement (its escrow, the binder from the key, the
/// entry's probe), checks the expiry against t_batch and verifies the signature at apply.
fn parse_binding(body: &[u8], wall_now: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
    let r = crate::bind_auth::parse_request(body)?;
    if r.expiry.saturating_add(EXPIRED_SLACK_SECS) < wall_now {
        return Err("expiry: already passed".into());
    }
    let req = crate::log_entry::Binding {
        probe_tx_hash: r.probe_tx_hash,
        user_id: r.user_id,
        pubkey: r.pubkey,
        sig: r.sig,
        sender_account_id: r.sender_account_id,
        dest_tag: r.dest_tag,
        expiry: r.expiry,
    };
    let blob = crate::log_entry::binding_blob(&req).map_err(|e| format!("{e:#}"))?;
    Ok((
        crate::log_entry::encode_binding(&r.probe_tx_hash, &blob),
        blob,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};
    use axum::Router;

    const NOW: u64 = 1_000_000;

    fn place_body(expiry: u64) -> serde_json::Value {
        json!({
            "user_id": "rUser", "side": 1, "kind": 1, "tif": 1, "reduce_only": 0,
            "limit": "10000000000", "size": "100000000", "leverage": "500000000",
            "nonce": "7", "expiry": expiry,
            "pubkey": format!("02{}", "11".repeat(32)), "sig": "30".repeat(70),
        })
    }

    /// A router with a legacy handler behind the gate (it must never be reached in log mode) and a
    /// producer that answers every request it gets.
    fn app(
        producing: bool,
        set: bool,
        answer_with: Option<Reply>,
    ) -> (Router, Arc<std::sync::Mutex<Vec<String>>>) {
        app_at(
            std::path::Path::new("/nonexistent/log-store"),
            producing,
            set,
            answer_with,
        )
    }

    fn app_at(
        store_dir: &std::path::Path,
        producing: bool,
        set: bool,
        answer_with: Option<Reply>,
    ) -> (Router, Arc<std::sync::Mutex<Vec<String>>>) {
        app_with(store_dir, producing, set, answer_with, None)
    }

    fn app_with(
        store_dir: &std::path::Path,
        producing: bool,
        set: bool,
        answer_with: Option<Reply>,
        withdraw: Option<crate::log_withdraw::LogWithdraw>,
    ) -> (Router, Arc<std::sync::Mutex<Vec<String>>>) {
        let cell: LogApiCell = Arc::new(OnceLock::new());
        let (tx, mut rx) = mpsc::channel::<Pending>(8);
        let (_lt, lr) = watch::channel(Leadership {
            term: 1,
            producing,
            leader: None,
        });
        if set {
            let _ = cell.set(LogApi {
                queue: tx,
                leadership: lr,
                wall_ripple_secs: || NOW,
                reply_timeout: Duration::from_secs(2),
                store_dir: store_dir.into(),
                reads: Arc::new(FakeReads::default()),
                health: Arc::new(crate::log_node::LogHealth::new("follow")),
                withdraw,
            });
        }
        let seen = Arc::new(std::sync::Mutex::new(vec![]));
        let s2 = seen.clone();
        tokio::spawn(async move {
            while let Some(p) = rx.recv().await {
                s2.lock()
                    .unwrap()
                    .push(format!("{:?}", p.req).chars().take(6).collect());
                if let Some(r) = answer_with.clone() {
                    let _ = p.reply.send(r);
                }
            }
        });
        let r = Router::new()
            .route("/v1/orders", post(|| async { "legacy" }))
            .route("/v1/account/balance", get(|| async { "legacy" }))
            .route("/v1/system/status", get(|| async { "status" }))
            .layer(axum::middleware::from_fn_with_state(cell, log_mode_gate));
        (r, seen)
    }

    async fn call(r: &Router, m: &str, uri: &str, body: serde_json::Value) -> (StatusCode, String) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        let app = r.clone();
        let srv = tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        let resp = reqwest::Client::new()
            .request(m.parse().unwrap(), format!("http://{a}{uri}"))
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let st = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let b = resp.text().await.unwrap();
        srv.abort();
        (st, b)
    }

    /// A PERP_BIND_AUTH_v1 body (the orchestrator checks shape only; the enclave verifies the signature).
    fn bind_body(pk: &[u8; 33], sig_len: usize, expiry: u64) -> String {
        let me = crate::auth::pubkey_to_xrpl_address(pk);
        json!({
            "sender_addr": me, "dest_tag": 42,
            "probe_tx_hash": "01".repeat(32),
            "expiry": expiry,
            "pubkey": hex::encode(pk),
            "sig": "30".repeat(sig_len),
        })
        .to_string()
    }
    fn secp_pk() -> [u8; 33] {
        let mut pk = [0x11u8; 33];
        pk[0] = 0x02;
        pk
    }

    #[test]
    fn a_binding_request_becomes_the_e3_entry_and_blob() {
        let pk = secp_pk();
        let body = bind_body(&pk, 71, NOW + 10);
        let (entry, blob) = parse_binding(body.as_bytes(), NOW).unwrap();
        // the binder is the signing key's address (derived independently: auth's helper)
        let user = crate::auth::pubkey_to_xrpl_address(&pk);
        let want = crate::log_entry::binding_blob(&crate::log_entry::Binding {
            probe_tx_hash: [1; 32],
            user_id: user.clone(),
            pubkey: pk,
            sig: vec![0x30; 71],
            sender_account_id: crate::auth::pubkey_to_account_id(&pk),
            dest_tag: 42,
            expiry: NOW + 10,
        })
        .unwrap();
        assert_eq!(blob, want, "the blob carries exactly the signed fields");
        assert_eq!(entry, crate::log_entry::encode_binding(&[1; 32], &blob));
        // a user_id in the body must be the signer's
        let mut v: serde_json::Value = serde_json::from_str(&body).unwrap();
        v["user_id"] = json!("rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe");
        assert!(parse_binding(v.to_string().as_bytes(), NOW).is_err());
        v["user_id"] = json!(user);
        assert!(parse_binding(v.to_string().as_bytes(), NOW).is_ok());
        // ed25519 binders too
        let mut ed = [0x33u8; 33];
        ed[0] = 0xED;
        assert!(parse_binding(bind_body(&ed, 64, NOW + 10).as_bytes(), NOW).is_ok());
    }

    #[test]
    fn a_binding_the_enclave_cannot_read_is_refused_here() {
        let pk = secp_pk();
        assert!(
            parse_binding(bind_body(&pk, 73, NOW + 10).as_bytes(), NOW).is_err(),
            "a signature over 72 bytes"
        );
        assert!(
            parse_binding(bind_body(&pk, 7, NOW + 10).as_bytes(), NOW).is_err(),
            "a signature under 8 bytes"
        );
        let mut ed = pk;
        ed[0] = 0xED;
        assert!(
            parse_binding(bind_body(&ed, 70, NOW + 10).as_bytes(), NOW).is_err(),
            "ed25519 is exactly 64"
        );
        assert!(
            parse_binding(bind_body(&pk, 70, 1).as_bytes(), NOW).is_err(),
            "expiry certainly passed"
        );
        assert!(
            parse_binding(bind_body(&pk, 70, NOW - EXPIRED_SLACK_SECS).as_bytes(), NOW).is_ok(),
            "inside the slack the enclave decides"
        );
        let short = bind_body(&pk, 70, NOW + 10).replacen("0101", "01", 1);
        assert!(parse_binding(short.as_bytes(), NOW).is_err());
        assert!(parse_binding(b"{}", NOW).is_err(), "no fields");
    }

    /// Counts reads: a node that is not the leader must not even read the chain.
    #[derive(Default)]
    struct FixedChain(std::sync::atomic::AtomicU32);
    #[async_trait::async_trait]
    impl crate::log_withdraw::WithdrawChain for Arc<FixedChain> {
        async fn read(&self) -> anyhow::Result<crate::log_withdraw::ChainRead> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::log_withdraw::ChainRead {
                account_seq: 100,
                validated: 1000,
                high_water: 100,
            })
        }
        async fn dest(&self, _d: &str) -> anyhow::Result<crate::log_withdraw::DestRead> {
            Ok(crate::log_withdraw::DestRead {
                exists: true,
                flags: 0,
                reserve_base_drops: 1_000_000,
                escrow_authorized: true,
            })
        }
    }
    #[derive(Default)]
    struct SeenPayout(std::sync::Mutex<Vec<u32>>);
    #[async_trait::async_trait]
    impl crate::log_withdraw::WithdrawPayout for Arc<SeenPayout> {
        async fn pay(&self, p: crate::log_withdraw::Prepared) {
            self.0.lock().unwrap().push(p.sequence);
        }
    }

    fn wd_body() -> serde_json::Value {
        json!({
            "user_id": "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe",
            "amount": "5",
            "destination": "rPT1Sjq2YGrBMTttX4GZHjKu9dyfzbpAYe",
            "user_pubkey": format!("02{}", "ab".repeat(32)),
            "user_sig": "30".repeat(70),
            "auth_nonce": "1",
            "max_ledger": 5000,
        })
    }

    fn wd_parts(seen: &Arc<SeenPayout>) -> crate::log_withdraw::LogWithdraw {
        wd_parts_with(seen, &Arc::new(FixedChain::default()))
    }

    fn wd_parts_with(
        seen: &Arc<SeenPayout>,
        chain: &Arc<FixedChain>,
    ) -> crate::log_withdraw::LogWithdraw {
        crate::log_withdraw::LogWithdraw {
            escrow: "rsYxPK8SyEeozagj6CiLKAdi1NAi1Y2Bh7".into(),
            quorum: 2,
            chain: Arc::new(chain.clone()),
            payout: Arc::new(seen.clone()),
        }
    }

    #[tokio::test]
    async fn in_log_mode_a_withdrawal_is_reserved_then_paid_out() {
        let d = tempfile::tempdir().unwrap();
        let paid = Arc::new(SeenPayout::default());
        let committed = Reply::Committed {
            order_id: 0,
            seq: 9,
            term: 1,
            chain_hash: [3; 32],
        };
        let (r, seen) = app_with(d.path(), true, true, Some(committed), Some(wd_parts(&paid)));
        let (st, b) = call(&r, "POST", "/v1/withdraw", wd_body()).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(v["seq"], 9);
        assert_eq!(v["escrow_sequence"], 101, "above the in-flight slot 100");
        assert_eq!(v["last_ledger_sequence"], 1040);
        assert_eq!(*seen.lock().unwrap(), vec!["Withdr".to_string()]);
        assert_eq!(
            *paid.0.lock().unwrap(),
            vec![101],
            "paid out once committed"
        );
    }

    #[tokio::test]
    async fn a_refused_withdrawal_is_answered_with_the_code_and_never_paid() {
        let d = tempfile::tempdir().unwrap();
        let paid = Arc::new(SeenPayout::default());
        let (r, _) = app_with(
            d.path(),
            true,
            true,
            Some(Reply::Refused(-2004)),
            Some(wd_parts(&paid)),
        );
        let (st, b) = call(&r, "POST", "/v1/withdraw", wd_body()).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(b.contains("-2004"), "{b}");
        assert!(paid.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_withdrawal_is_never_reserved_without_a_payout_or_off_the_leader() {
        let d = tempfile::tempdir().unwrap();
        let committed = Reply::Committed {
            order_id: 0,
            seq: 9,
            term: 1,
            chain_hash: [3; 32],
        };
        let (r, seen) = app_with(d.path(), true, true, Some(committed.clone()), None);
        let (st, _) = call(&r, "POST", "/v1/withdraw", wd_body()).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        let paid = Arc::new(SeenPayout::default());
        let chain = Arc::new(FixedChain::default());
        let (r2, seen2) = app_with(
            d.path(),
            false,
            true,
            Some(committed),
            Some(wd_parts_with(&paid, &chain)),
        );
        let (st, b) = call(&r2, "POST", "/v1/withdraw", wd_body()).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(b.contains("not the log leader"), "{b}");
        assert_eq!(
            chain.0.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "off the leader nothing is read or built"
        );
        let mut bad = wd_body();
        bad["max_ledger"] = json!(1001);
        let (r3, seen3) = app_with(d.path(), true, true, None, Some(wd_parts(&paid)));
        let (st, _) = call(&r3, "POST", "/v1/withdraw", bad).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "a deadline that cannot be met");
        assert!(seen.lock().unwrap().is_empty());
        assert!(seen2.lock().unwrap().is_empty());
        assert!(seen3.lock().unwrap().is_empty());
        assert!(paid.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn in_log_mode_a_binding_goes_to_the_producer() {
        let (r, seen) = app(
            true,
            true,
            Some(Reply::Committed {
                order_id: 0,
                seq: 4,
                term: 2,
                chain_hash: [0xcd; 32],
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a = l.local_addr().unwrap();
        let srv = tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        let mut pk = [0x11u8; 33];
        pk[0] = 0x03;
        let resp = reqwest::Client::new()
            .post(format!("http://{a}/v1/deposit-binding"))
            .body(bind_body(&pk, 70, NOW + 10))
            .send()
            .await
            .unwrap();
        let st = resp.status().as_u16();
        let b = resp.text().await.unwrap();
        srv.abort();
        assert_eq!(st, 200, "{b}");
        assert!(b.contains("\"seq\":4") && !b.contains("order_id"), "{b}");
        assert_eq!(*seen.lock().unwrap(), vec!["Bind {".to_string()]);
    }

    #[tokio::test]
    async fn before_log_mode_the_legacy_routes_are_served() {
        let (r, _) = app(true, false, None);
        assert_eq!(
            call(&r, "POST", "/v1/orders", place_body(NOW)).await.1,
            "legacy"
        );
    }

    #[tokio::test]
    async fn in_log_mode_a_signed_order_goes_to_the_producer_and_its_answer_comes_back() {
        let (r, seen) = app(
            true,
            true,
            Some(Reply::Committed {
                order_id: 5,
                seq: 9,
                term: 3,
                chain_hash: [0xab; 32],
            }),
        );
        let (st, b) = call(&r, "POST", "/v1/orders", place_body(NOW)).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert!(
            b.contains("\"order_id\":5") && b.contains("\"seq\":9"),
            "{b}"
        );
        // F2: the client gets what it needs to check the batch on any other member
        assert!(
            b.contains("\"term\":3")
                && b.contains(&format!("\"chain_hash\":\"{}\"", "ab".repeat(32))),
            "{b}"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);
        let (st, b) = call(
            &r,
            "DELETE",
            "/v1/orders/5",
            json!({"user_id": "rUser", "nonce": 7, "pubkey": format!("03{}", "22".repeat(32)), "sig": "30".repeat(71)}),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{b}");
    }

    #[tokio::test]
    async fn an_enclave_refusal_is_409_with_its_code() {
        let (r, _) = app(true, true, Some(Reply::Refused(-109)));
        let (st, b) = call(&r, "POST", "/v1/orders", place_body(NOW)).await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert!(b.contains("-109"), "{b}");
    }

    /// Request idempotency key: a resent signed order (the same bytes, e.g. an upstream retry after a
    /// lost connection) reaches the enclave with the SAME owner-signed nonce and signature, so the
    /// enclave's replicated per-user order nonce applies it at most once. This layer keeps no
    /// cache of its own (it would not survive a leader change): it forwards both copies unchanged
    /// and returns the enclave's refusal of the second as 409 with its code.
    #[tokio::test]
    async fn a_resent_signed_order_reaches_the_enclave_with_its_signed_nonce_and_is_refused_once_applied(
    ) {
        // the enclave's order-nonce refusal through the log (PERP_LOG_OAUTH_RC(OAUTH_ERR_NONCE))
        const NONCE_REFUSED: i64 = -5108;
        let cell: LogApiCell = Arc::new(OnceLock::new());
        let (tx, mut rx) = mpsc::channel::<Pending>(8);
        let (_lt, lr) = watch::channel(Leadership {
            term: 1,
            producing: true,
            leader: None,
        });
        let _ = cell.set(LogApi {
            queue: tx,
            leadership: lr,
            wall_ripple_secs: || NOW,
            reply_timeout: Duration::from_secs(2),
            store_dir: std::path::Path::new("/nonexistent/log-store").into(),
            reads: Arc::new(FakeReads::default()),
            health: Arc::new(crate::log_node::LogHealth::new("follow")),
            withdraw: None,
        });
        // a stand-in for the enclave's rule: a nonce at or below the user's high-water is refused
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let s2 = seen.clone();
        tokio::spawn(async move {
            let mut high_water: u64 = 0;
            let mut next_id = 5u64;
            while let Some(p) = rx.recv().await {
                let Req::Place(pl) = p.req else {
                    panic!("only orders are sent here")
                };
                s2.lock()
                    .unwrap()
                    .push(crate::log_entry::encode_place(&pl).unwrap());
                let r = if pl.auth.nonce <= high_water {
                    Reply::Refused(NONCE_REFUSED)
                } else {
                    high_water = pl.auth.nonce;
                    next_id += 1;
                    Reply::Committed {
                        order_id: next_id,
                        seq: 9,
                        term: 1,
                        chain_hash: [0xab; 32],
                    }
                };
                let _ = p.reply.send(r);
            }
        });
        let r = Router::new()
            .route("/v1/orders", post(|| async { "legacy" }))
            .layer(axum::middleware::from_fn_with_state(cell, log_mode_gate));

        let body = place_body(NOW);
        let (st, b) = call(&r, "POST", "/v1/orders", body.clone()).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let (st, b) = call(&r, "POST", "/v1/orders", body).await;
        assert_eq!(st, StatusCode::CONFLICT, "the resent order is refused: {b}");
        assert!(b.contains(&NONCE_REFUSED.to_string()), "{b}");
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            2,
            "both copies reach the enclave: no host-side cache"
        );
        assert_eq!(
            seen[0], seen[1],
            "the same entry (order_id 0, the producer assigns it): signed nonce and signature unchanged"
        );
    }

    #[tokio::test]
    async fn a_node_that_is_not_producing_answers_503_and_queues_nothing() {
        let (r, seen) = app(
            false,
            true,
            Some(Reply::Committed {
                order_id: 1,
                seq: 1,
                term: 3,
                chain_hash: [0xab; 32],
            }),
        );
        let (st, b) = call(&r, "POST", "/v1/orders", place_body(NOW)).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(b.contains("not the log leader"), "{b}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn in_log_mode_the_legacy_trading_routes_are_unreachable_and_status_is_not() {
        let (r, _) = app(true, true, None);
        let (st, b) = call(&r, "GET", "/v1/account/balance", json!({})).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert_ne!(b, "legacy");
        assert_eq!(
            call(&r, "GET", "/v1/system/status", json!({})).await.1,
            "status"
        );
    }

    #[tokio::test]
    async fn shapes_are_checked_and_a_dead_order_never_queues() {
        let (r, seen) = app(
            true,
            true,
            Some(Reply::Committed {
                order_id: 1,
                seq: 1,
                term: 3,
                chain_hash: [0xab; 32],
            }),
        );
        let mut bad_side = place_body(NOW);
        bad_side["side"] = json!(3);
        let mut ed_short = place_body(NOW);
        ed_short["pubkey"] = json!(format!("ED{}", "11".repeat(32)));
        let mut zero_nonce = place_body(NOW);
        zero_nonce["nonce"] = json!(0);
        let mut neg_size = place_body(NOW);
        neg_size["size"] = json!("-1");
        let mut extra = place_body(NOW);
        extra["order_id"] = json!(3);
        for (what, b) in [
            ("side", bad_side),
            ("ed25519 sig len", ed_short),
            ("nonce 0", zero_nonce),
            ("size", neg_size),
            ("a leader-assigned field from the client", extra),
            ("expired", place_body(NOW - EXPIRED_SLACK_SECS - 1)),
        ] {
            let (st, body) = call(&r, "POST", "/v1/orders", b).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{what}: {body}");
        }
        // the edge of the window still queues
        let (st, _) = call(
            &r,
            "POST",
            "/v1/orders",
            place_body(NOW - EXPIRED_SLACK_SECS),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// 10d-1d F2: a store holding seq 1 with a certificate and seq 2 without.
    fn f2_store() -> (tempfile::TempDir, [u8; 32], [u8; 32]) {
        use crate::log_store::{Cert, LogRecord, LogStore};
        let d = tempfile::tempdir().unwrap();
        let mut st = LogStore::open(d.path()).unwrap();
        let mut chains = [[0u8; 32]; 2];
        for q in 1..=2u64 {
            let mut batch = vec![0u8; 108];
            batch[100..108].copy_from_slice(&(10 + q).to_be_bytes());
            let r = LogRecord {
                seq: q,
                chain_hash: [0x40 + q as u8; 32],
                market_id: 0,
                batch,
                quote_blob: vec![9; 40],
                side_blobs: vec![],
                sig_bundle: vec![7; 72],
            };
            chains[(q - 1) as usize] = r.chain_hash;
            st.put(&r).unwrap();
        }
        st.put_cert(
            1,
            &Cert {
                view: [5; 32],
                bundle: vec![0xc0, 1],
            },
        )
        .unwrap();
        (d, chains[0], chains[1])
    }

    #[tokio::test]
    async fn a_batch_is_final_stored_or_unknown_here_with_its_term_and_chain_hash() {
        let (d, c1, c2) = f2_store();
        let (r, seen) = app_at(d.path(), false, true, None);
        let (st, b) = call(&r, "GET", "/v1/log/batch/1", json!({})).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let v: serde_json::Value = serde_json::from_str(&b).unwrap();
        assert_eq!(
            v,
            json!({"seq": 1, "state": "final", "term": 11, "chain_hash": hex::encode(c1)})
        );
        let v: serde_json::Value =
            serde_json::from_str(&call(&r, "GET", "/v1/log/batch/2", json!({})).await.1).unwrap();
        assert_eq!(
            v,
            json!({"seq": 2, "state": "stored", "term": 12, "chain_hash": hex::encode(c2)}),
            "a record without a certificate is not final"
        );
        let v: serde_json::Value =
            serde_json::from_str(&call(&r, "GET", "/v1/log/batch/3", json!({})).await.1).unwrap();
        assert_eq!(v, json!({"seq": 3, "state": "unknown"}));
        let (st, _) = call(&r, "GET", "/v1/log/batch/x", json!({})).await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // served by a node that is not the leader, and nothing is queued
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_certificate_file_that_does_not_decode_does_not_make_a_batch_final() {
        let (d, _, _) = f2_store();
        std::fs::write(d.path().join(format!("{:020}.cert", 2)), b"junk").unwrap();
        let (r, _) = app_at(d.path(), true, true, None);
        let v: serde_json::Value =
            serde_json::from_str(&call(&r, "GET", "/v1/log/batch/2", json!({})).await.1).unwrap();
        assert_eq!(v["state"], "stored");
    }

    /// R1: the enclave as the reads see it. `heads` are the successive head seqs (the last repeats).
    #[derive(Default)]
    struct FakeReads {
        heads: std::sync::Mutex<std::collections::VecDeque<crate::log_client::ReadHead>>,
        book: Vec<BookOrder>,
        balances: std::collections::HashMap<String, serde_json::Value>,
    }

    #[async_trait::async_trait]
    impl LogReads for FakeReads {
        async fn read_head(&self) -> Result<crate::log_client::ReadHead, LogError> {
            let mut h = self.heads.lock().unwrap();
            let v = *h.front().unwrap_or(&clean_head(0));
            if h.len() > 1 {
                h.pop_front();
            }
            Ok(v)
        }
        async fn book(&self) -> Result<Vec<BookOrder>, LogError> {
            Ok(self.book.clone())
        }
        async fn balance(&self, user: &str) -> Result<Option<serde_json::Value>, LogError> {
            Ok(self.balances.get(user).cloned())
        }
    }

    fn bo(order_id: u64, user: &str, side: u8, limit: i64, size: i64, filled: i64) -> BookOrder {
        BookOrder {
            order_id,
            user_id: user.into(),
            side,
            kind: 1,
            tif: 1,
            reduce_only: 0,
            target_position_id: 0,
            limit,
            size,
            filled,
            leverage: 5_0000_0000,
        }
    }

    const E8: i64 = 1_0000_0000;

    fn clean_head(seq: u64) -> crate::log_client::ReadHead {
        crate::log_client::ReadHead {
            seq,
            fenced: false,
            builder_open: false,
        }
    }

    /// A follower (or the leader) whose enclave is at `heads`, having seen `max_seen` announced.
    fn read_app(
        producing: bool,
        heads: &[u64],
        max_seen: Option<u64>,
    ) -> (Router, Arc<crate::log_node::LogHealth>) {
        let heads: Vec<_> = heads.iter().map(|&s| clean_head(s)).collect();
        read_app_heads(producing, &heads, max_seen)
    }

    fn read_app_heads(
        producing: bool,
        heads: &[crate::log_client::ReadHead],
        max_seen: Option<u64>,
    ) -> (Router, Arc<crate::log_node::LogHealth>) {
        let reads = FakeReads {
            heads: std::sync::Mutex::new(heads.iter().copied().collect()),
            book: vec![
                bo(1, "rAlice", 1, 2 * E8, 10 * E8, 4 * E8),
                bo(2, "rBob", 1, 2 * E8, 3 * E8, 0),
                bo(3, "rBob", 1, 3 * E8, E8, 0),
                bo(4, "rAlice", 2, 5 * E8, 2 * E8, 0),
                bo(5, "rBob", 2, 4 * E8, E8, E8),
            ],
            balances: [("rAlice".to_string(), json!({"margin": "7.00000000"}))].into(),
        };
        read_app_with(producing, max_seen, Arc::new(reads))
    }

    fn read_app_with(
        producing: bool,
        max_seen: Option<u64>,
        reads: Arc<dyn LogReads>,
    ) -> (Router, Arc<crate::log_node::LogHealth>) {
        let cell: LogApiCell = Arc::new(OnceLock::new());
        let (tx, _rx) = mpsc::channel::<Pending>(8);
        let (lt, lr) = watch::channel(Leadership {
            term: 1,
            producing,
            leader: None,
        });
        std::mem::forget(lt);
        let health = Arc::new(crate::log_node::LogHealth::new("follow"));
        health.update(|s| {
            s.max_seen_seq = max_seen;
            s.final_seq = Some(3);
        });
        let _ = cell.set(LogApi {
            queue: tx,
            leadership: lr,
            wall_ripple_secs: || NOW,
            reply_timeout: Duration::from_secs(2),
            store_dir: "/nonexistent/log-store".into(),
            reads,
            health: health.clone(),
            withdraw: None,
        });
        let r = Router::new()
            .route("/v1/account/balance", get(|| async { "legacy" }))
            .layer(axum::middleware::from_fn_with_state(cell, log_mode_gate));
        (r, health)
    }

    async fn get_json(r: &Router, uri: &str) -> (StatusCode, serde_json::Value) {
        let (st, b) = call(r, "GET", uri, json!({})).await;
        (st, serde_json::from_str(&b).unwrap_or(json!(b)))
    }

    /// The public balance read returns every open position: the node's enclave client walks the
    /// balance route page by page (8000 positions = 125 pages), and an unknown account stays 404.
    #[tokio::test]
    async fn the_public_balance_read_returns_every_position() {
        struct EnclaveReads(crate::log_client::LogClient);
        #[async_trait::async_trait]
        impl LogReads for EnclaveReads {
            async fn read_head(&self) -> Result<crate::log_client::ReadHead, LogError> {
                Ok(clean_head(5))
            }
            async fn book(&self) -> Result<Vec<BookOrder>, LogError> {
                Ok(vec![])
            }
            async fn balance(&self, user: &str) -> Result<Option<serde_json::Value>, LogError> {
                LogReads::balance(&self.0, user).await
            }
        }
        for n in [0u32, 65, 8000] {
            let (url, _) = crate::balance_pages::tests::serve_fake_enclave(n, true).await;
            let c = crate::log_client::LogClient::new(&url).unwrap();
            let (r, _) = read_app_with(false, Some(5), Arc::new(EnclaveReads(c)));
            let (st, v) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
            assert_eq!(st, StatusCode::OK, "{v}");
            let ps = v["data"]["positions"].as_array().unwrap();
            assert_eq!(ps.len(), n as usize);
            assert_eq!(v["data"]["positions_total"], json!(n));
            if n > 0 {
                assert_eq!(ps[n as usize - 1]["position_id"], json!(1000 + n - 1));
            }
            let (st, _) = get_json(&r, "/v1/account/balance?user_id=rNobody").await;
            assert_eq!(st, StatusCode::NOT_FOUND);
        }
    }

    #[tokio::test]
    async fn a_follower_reads_from_its_enclave_and_names_the_seq_and_its_final_seq() {
        let (r, _) = read_app(false, &[5], Some(6));
        let (st, v) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            v,
            json!({"status": "success", "data": {"margin": "7.00000000"}, "seq": 5, "final_seq": 3})
        );
        let (st, _) = get_json(&r, "/v1/account/balance?user_id=rNobody").await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        for bad_id in ["", "r%20x", "rAlice&user_id=rBob", &"r".repeat(37)] {
            let (st, _) = get_json(&r, &format!("/v1/account/balance?user_id={bad_id}")).await;
            assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_id:?}");
        }
        let (st, v) = get_json(&r, "/v1/orders?user_id=rAlice").await;
        assert_eq!(st, StatusCode::OK);
        let ids: Vec<u64> = v["data"]["orders"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["order_id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 4], "only this account's orders");
        assert_eq!(v["data"]["orders"][0]["filled"], "4.00000000");
        assert_eq!(v["seq"], 5);
    }

    #[tokio::test]
    async fn depth_sums_the_remaining_size_per_price_best_first() {
        let (r, _) = read_app(false, &[5], None);
        let (st, v) = get_json(&r, "/v1/markets/XRP-RLUSD-PERP/orderbook").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(
            v["data"],
            json!({
                // 2.0: 10-4 + 3 = 9; 3.0: 1; best bid first
                "bids": [["3.00000000", "1.00000000"], ["2.00000000", "9.00000000"]],
                // the fully filled ask at 4.0 is gone
                "asks": [["5.00000000", "2.00000000"]],
            })
        );
        let (_, v) = get_json(&r, "/v1/markets/XRP-RLUSD-PERP/orderbook?levels=1").await;
        assert_eq!(v["data"]["bids"], json!([["3.00000000", "1.00000000"]]));
    }

    #[tokio::test]
    async fn reads_are_refused_on_the_leader_a_halted_node_and_a_lagging_one() {
        let (r, _) = read_app(true, &[5], None);
        let (st, v) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "leader: {v}");

        let (r, h) = read_app(false, &[5], None);
        h.update(|s| s.halted = Some(crate::log_client::rc::DIVERGED));
        let (st, _) = get_json(&r, "/v1/orders?user_id=rAlice").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "halted");

        // K = 2: 5 serves while the cluster is seen at 7, not at 8
        let (r, _) = read_app(false, &[5], Some(7));
        let (st, _) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::OK, "two behind");
        let (r, _) = read_app(false, &[5], Some(8));
        let (st, v) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "three behind: {v}");
    }

    #[tokio::test]
    async fn a_read_the_log_moved_under_is_retried_once_then_refused() {
        // 5 → 6 during the first read, 6 = 6 on the retry: answered at 6
        let (r, _) = read_app(false, &[5, 6, 6, 6], None);
        let (st, v) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["seq"], 6);
        // it moves under both reads
        let (r, _) = read_app(false, &[5, 6, 7, 8], None);
        let (st, _) = get_json(&r, "/v1/account/balance?user_id=rAlice").await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    }

    /// R5': the seqlock refuses a read whose head showed an open batch or a fence at either end,
    /// even with seq unchanged.
    #[tokio::test]
    async fn a_read_is_served_only_between_closed_unfenced_heads_at_one_seq() {
        let h = |seq, builder_open, fenced| crate::log_client::ReadHead {
            seq,
            fenced,
            builder_open,
        };
        let url = "/v1/account/balance?user_id=rAlice";
        // open at the first check, closed at one seq on the retry: answered
        let (r, _) = read_app_heads(
            false,
            &[h(5, true, false), h(5, false, false), h(5, false, false)],
            None,
        );
        let (st, v) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        // open at the FIRST check only, at both passes (seq unchanged): never accepted
        let (r, _) = read_app_heads(
            false,
            &[
                h(5, true, false),
                h(5, false, false),
                h(5, true, false),
                h(5, false, false),
            ],
            None,
        );
        let (st, v) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        // open at the SECOND check only (seq unchanged): not accepted on that pass
        let (r, _) = read_app_heads(
            false,
            &[h(5, false, false), h(5, true, false), h(5, true, false)],
            None,
        );
        let (st, v) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        // a builder left open: every read refused, stale-refused beats torn
        let (r, _) = read_app_heads(false, &[h(5, true, false)], None);
        let (st, _) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        // fenced at the first check: refused at once, as not the cluster's state
        let (r, _) = read_app_heads(false, &[h(5, false, true), h(5, false, false)], None);
        let (st, v) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
        assert!(v["message"].as_str().unwrap().contains("fenced"), "{v}");
        // fenced between the two checks, seq unchanged, builder closed: a failed prologue/apply
        // leaves exactly this — refused
        let (r, _) = read_app_heads(
            false,
            &[h(5, false, false), h(5, false, true), h(5, false, true)],
            None,
        );
        let (st, v) = get_json(&r, url).await;
        assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    }

    #[test]
    fn the_read_head_requires_builder_open() {
        let ok = json!({"status": "success", "seq": 4, "t_batch": 1, "fenced": false, "builder_open": true,
                        "on": true, "term": 1, "chain_hash": "00".repeat(32)});
        let h = crate::log_client::LogClient::parse_read_head_for_test(ok).unwrap();
        assert!(h.builder_open && !h.fenced && h.seq == 4);
        let old = json!({"status": "success", "seq": 4, "t_batch": 1, "fenced": false, "on": true,
                         "term": 1, "chain_hash": "00".repeat(32)});
        assert!(
            crate::log_client::LogClient::parse_read_head_for_test(old).is_err(),
            "an enclave without builder_open: the read gate fails closed"
        );
    }
}

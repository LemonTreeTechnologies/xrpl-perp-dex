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
//!   - serves `GET /v1/log/batch/{seq}` from this node's store (10d-1d F2: is a batch final here);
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
}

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

async fn submit(api: &LogApi, req: Req) -> Response {
    let not_leader = || {
        answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "this node is not the log leader; send it to the leader"}),
        )
    };
    let leader = api.leadership.borrow().clone();
    if !leader.producing {
        return not_leader();
    }
    let (tx, rx) = oneshot::channel();
    if api.queue.try_send(Pending { req, reply: tx }).is_err() {
        return answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "the producer queue is full; retry"}),
        );
    }
    match tokio::time::timeout(api.reply_timeout, rx).await {
        Ok(Ok(Reply::Committed {
            order_id,
            seq,
            term,
            chain_hash,
        })) => answer(
            StatusCode::OK,
            json!({
                "status": "committed",
                "order_id": order_id,
                "seq": seq,
                "term": term,
                "chain_hash": hex::encode(chain_hash),
            }),
        ),
        Ok(Ok(Reply::Refused(code))) => answer(
            StatusCode::CONFLICT,
            json!({"status": "refused", "code": code}),
        ),
        Ok(Ok(Reply::NotLeader)) => not_leader(),
        Ok(Ok(Reply::Failed(m))) => answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": m}),
        ),
        Ok(Err(_)) | Err(_) => answer(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status": "error", "message": "no answer from the producer; the order may or may not be in the log"}),
        ),
    }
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
}

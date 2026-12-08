//! Paginated reads of the enclave's balance route (`GET /v1/perp/balance`).
//!
//! The route pages a user's open positions: with `positions_offset=N` it answers that page plus
//! `positions_total`, `positions_offset` and `positions_next` (`null` on the last page); without the
//! parameter it answers every open position in one page, or 409 when they do not fit one. Every caller
//! here asks with `positions_offset`, starting at 0, and follows `positions_next` until it is `null`,
//! so it always holds the whole list.
//!
//! An enclave that does not know the parameter ignores it and answers the full list without a
//! `positions_next` field: that answer is taken as the single, complete page.
//!
//! The walk is bounded: at most [`MAX_BALANCE_PAGES`] pages, every page must start where the
//! previous one said the next would, and `positions_next` must move forward by exactly the number
//! of positions the page carried. Anything else is an error, never another request.

use serde_json::Value;
use std::collections::HashSet;
use std::future::Future;

/// The enclave's per-shard position capacity (`MAX_PERP_POSITIONS` in the enclave's
/// `PerpState.h`). A user can never hold more open positions than this.
pub const MAX_PERP_POSITIONS: u32 = 8000;

/// Positions per answer (`PERP_BALANCE_POSITIONS_PAGE` in the enclave's `perp_balance_json.h`).
pub const BALANCE_POSITIONS_PAGE: u32 = 64;

/// The most pages one walk may request: every position of the shard, page by page, plus one.
pub const MAX_BALANCE_PAGES: u32 = MAX_PERP_POSITIONS.div_ceil(BALANCE_POSITIONS_PAGE) + 1;

/// Why a walk stopped.
#[derive(Debug)]
pub enum WalkError<E> {
    /// Fetching the page at `offset` failed (`page` 0 is the first request).
    Fetch { page: u32, offset: u32, err: E },
    /// A page did not have the expected shape, or the pages do not add up.
    Shape(String),
}

impl<E: std::fmt::Display> std::fmt::Display for WalkError<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalkError::Fetch { page, offset, err } => {
                write!(f, "balance page {page} (positions_offset {offset}): {err}")
            }
            WalkError::Shape(m) => write!(f, "balance pages: {m}"),
        }
    }
}

impl<E: std::fmt::Debug + std::fmt::Display> std::error::Error for WalkError<E> {}

/// The balance route's path for `user` at `offset` (the caller has checked `user` is a plain id).
pub fn balance_path(user: &str, offset: u32) -> String {
    format!("/perp/balance?user_id={user}&positions_offset={offset}")
}

fn shape<E>(m: impl Into<String>) -> WalkError<E> {
    WalkError::Shape(m.into())
}

fn u32_field<E>(data: &Value, k: &str) -> Result<u32, WalkError<E>> {
    data.get(k)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| shape(format!("{k} is not a u32")))
}

/// Walk every page. `fetch(offset)` returns the route's whole answer (`{"status", "data"}`); the
/// result is the first answer with `data.positions` replaced by every page's positions in order
/// (and `positions_offset` / `positions_next` removed: the list is complete).
pub async fn walk<E, F, Fut>(mut fetch: F) -> Result<Value, WalkError<E>>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<Value, E>>,
{
    let mut first: Option<Value> = None;
    let mut all: Vec<Value> = Vec::new();
    let mut ids: HashSet<u64> = HashSet::new();
    let mut total: Option<u32> = None;
    let mut offset: u32 = 0;
    for page in 0..MAX_BALANCE_PAGES {
        let v = fetch(offset)
            .await
            .map_err(|err| WalkError::Fetch { page, offset, err })?;
        let data = v
            .get("data")
            .filter(|d| d.is_object())
            .ok_or_else(|| shape("missing data"))?;
        // An enclave that ignores positions_offset: its one answer is the whole list.
        let Some(next) = data.get("positions_next") else {
            if page == 0 {
                return Ok(v);
            }
            return Err(shape(format!("page {page} has no positions_next")));
        };
        let positions = data
            .get("positions")
            .and_then(Value::as_array)
            .ok_or_else(|| shape("missing data.positions"))?;

        let at = u32_field(data, "positions_offset")?;
        if at != offset {
            return Err(shape(format!(
                "page {page} starts at {at}, asked for {offset}"
            )));
        }
        let t = u32_field(data, "positions_total")?;
        match total {
            None => total = Some(t),
            Some(prev) if prev != t => {
                return Err(shape(format!(
                    "positions_total changed between pages ({prev} -> {t})"
                )))
            }
            Some(_) => {}
        }
        if t > MAX_PERP_POSITIONS {
            return Err(shape(format!(
                "positions_total {t} exceeds {MAX_PERP_POSITIONS}"
            )));
        }
        let got = u32::try_from(positions.len())
            .ok()
            .filter(|n| *n <= BALANCE_POSITIONS_PAGE)
            .ok_or_else(|| shape(format!("page {page} carries more than one page")))?;
        for p in positions {
            let id = p
                .get("position_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| shape("position without position_id"))?;
            if !ids.insert(id) {
                return Err(shape(format!("position {id} on two pages")));
            }
        }
        all.extend(positions.iter().cloned());
        if first.is_none() {
            first = Some(v.clone());
        }

        if next.is_null() {
            if u32::try_from(all.len()).ok() != Some(t) {
                return Err(shape(format!(
                    "pages carried {} positions, positions_total is {t}",
                    all.len()
                )));
            }
            let mut out = first.unwrap_or(v);
            if let Some(d) = out.get_mut("data").and_then(Value::as_object_mut) {
                d.insert("positions".into(), Value::Array(all));
                d.remove("positions_offset");
                d.remove("positions_next");
            }
            return Ok(out);
        }
        let n = next
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| shape("positions_next is neither null nor a u32"))?;
        // The next page starts right after this one; an empty or non-advancing page is an error.
        if got == 0 || offset.checked_add(got) != Some(n) {
            return Err(shape(format!(
                "page {page} at {offset} carried {got} positions but positions_next is {n}"
            )));
        }
        offset = n;
    }
    Err(shape(format!(
        "more than {MAX_BALANCE_PAGES} pages of positions"
    )))
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;

    /// The enclave's answer for a user with `n` open positions, as `perp_balance_json` builds it:
    /// `paged` = the request carried positions_offset.
    pub fn enclave_answer(n: u32, paged: bool, offset: u32) -> (u16, Value) {
        let pos = |i: u32| {
            json!({"position_id": 1000 + i, "side": "long", "size": "1.00000000",
                   "entry_price": "2.00000000", "margin": "0.50000000", "unrealized_pnl": "0.00000000"})
        };
        let mut data = json!({"shard_id": 0, "margin_balance": "10.00000000", "last_withdraw_nonce": "0",
                              "positions_total": n});
        if !paged {
            if n > BALANCE_POSITIONS_PAGE {
                return (
                    409,
                    json!({"status":"error","message":"Too many open positions for one answer (code -254): page with positions_offset"}),
                );
            }
            data["positions"] = (0..n).map(pos).collect();
            return (200, json!({"status": "success", "data": data}));
        }
        let end = n.min(offset.saturating_add(BALANCE_POSITIONS_PAGE));
        let page: Vec<Value> = (offset.min(n)..end).map(pos).collect();
        let emitted = page.len() as u32;
        data["positions"] = Value::Array(page);
        data["positions_offset"] = json!(offset);
        data["positions_next"] = if emitted > 0 && n - offset > emitted {
            json!(offset + emitted)
        } else {
            Value::Null
        };
        (200, json!({"status": "success", "data": data}))
    }

    /// A fake enclave on loopback whose `/v1/perp/balance` holds `n` open positions for `rAlice`
    /// (any other id: 500 without a code, as the enclave answers an unknown account). `paging`
    /// false = an enclave that ignores positions_offset (always the unpaged answer). Returns the
    /// base URL and the request count.
    pub async fn serve_fake_enclave(
        n: u32,
        paging: bool,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicU32>) {
        use axum::{extract::Query, http::StatusCode, routing::get, Json, Router};
        use std::sync::atomic::{AtomicU32, Ordering};
        let calls = std::sync::Arc::new(AtomicU32::new(0));
        let c = calls.clone();
        let app = Router::new().route(
            "/v1/perp/balance",
            get(
                move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let c = c.clone();
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        if q.get("user_id").map(String::as_str) != Some("rAlice") {
                            return (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                Json(json!({"status":"error","message":"Failed to get balance"})),
                            );
                        }
                        let off = q.get("positions_offset").filter(|_| paging);
                        let (st, v) = match off.map(|o| o.parse::<u32>()) {
                            None => enclave_answer(n, false, 0),
                            Some(Ok(o)) => enclave_answer(n, true, o),
                            Some(Err(_)) => (400, json!({"status":"error"})),
                        };
                        (StatusCode::from_u16(st).unwrap(), Json(v))
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1"), calls)
    }

    async fn walk_n(n: u32) -> (Result<Value, WalkError<String>>, u32) {
        let calls = Cell::new(0u32);
        let r = walk(|off| {
            calls.set(calls.get() + 1);
            let (st, v) = enclave_answer(n, true, off);
            async move {
                if st == 200 {
                    Ok(v)
                } else {
                    Err(format!("{st}"))
                }
            }
        })
        .await;
        (r, calls.get())
    }

    fn ids(v: &Value) -> Vec<u64> {
        v["data"]["positions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["position_id"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn the_page_cap_follows_the_enclave_capacity() {
        assert_eq!(MAX_BALANCE_PAGES, 126);
    }

    #[tokio::test]
    async fn every_position_is_read_across_pages() {
        for (n, pages) in [
            (0u32, 1u32),
            (1, 1),
            (64, 1),
            (65, 2),
            (128, 2),
            (129, 3),
            (8000, 125),
        ] {
            let (r, calls) = walk_n(n).await;
            let v = r.unwrap_or_else(|e| panic!("n={n}: {e}"));
            assert_eq!(calls, pages, "n={n}");
            assert_eq!(
                ids(&v),
                (0..n).map(|i| u64::from(1000 + i)).collect::<Vec<_>>(),
                "n={n}"
            );
            assert_eq!(v["data"]["positions_total"], json!(n));
            assert!(v["data"].get("positions_next").is_none());
            assert!(v["data"].get("positions_offset").is_none());
            assert_eq!(v["data"]["margin_balance"], "10.00000000");
        }
    }

    #[tokio::test]
    async fn an_enclave_that_ignores_the_offset_is_one_full_page() {
        let calls = Cell::new(0u32);
        let r: Result<Value, WalkError<String>> = walk(|_| {
            calls.set(calls.get() + 1);
            // the pre-paging answer: no positions_total / positions_offset / positions_next
            async {
                Ok(
                    json!({"status":"success","data":{"margin_balance":"1.00000000",
                    "positions":[{"position_id":7,"size":"2.00000000"}]}}),
                )
            }
        })
        .await;
        let v = r.unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(ids(&v), vec![7]);
    }

    /// A page whose positions_next does not move past it (or moves past what it carried) is an
    /// error after that one request, not another request.
    #[tokio::test]
    async fn a_non_advancing_next_is_an_error_not_a_loop() {
        for bad_next in [0u32, 1, 63, 65] {
            let calls = Cell::new(0u32);
            let r: Result<Value, WalkError<String>> = walk(|off| {
                calls.set(calls.get() + 1);
                let (_, mut v) = enclave_answer(200, true, off);
                v["data"]["positions_next"] = json!(bad_next);
                async move { Ok(v) }
            })
            .await;
            assert!(
                matches!(r, Err(WalkError::Shape(_))),
                "next={bad_next}: {r:?}"
            );
            assert_eq!(calls.get(), 1, "next={bad_next}");
        }
        // an empty page that still says there is more
        let calls = Cell::new(0u32);
        let r: Result<Value, WalkError<String>> = walk(|off| {
            calls.set(calls.get() + 1);
            async move {
                Ok(
                    json!({"status":"success","data":{"positions":[],"positions_total":5,
                    "positions_offset":off,"positions_next":off}}),
                )
            }
        })
        .await;
        assert!(matches!(r, Err(WalkError::Shape(_))), "{r:?}");
        assert_eq!(calls.get(), 1);
    }

    /// An answer that keeps paging past the shard's capacity stops at the page cap.
    #[tokio::test]
    async fn the_walk_stops_at_the_page_cap() {
        let calls = Cell::new(0u32);
        let r: Result<Value, WalkError<String>> = walk(|off| {
            calls.set(calls.get() + 1);
            let page: Vec<Value> = (0..BALANCE_POSITIONS_PAGE)
                .map(|i| json!({"position_id": off + i}))
                .collect();
            async move {
                Ok(json!({"status":"success","data":{"positions":page,"positions_total":MAX_PERP_POSITIONS,
                    "positions_offset":off,"positions_next":off + BALANCE_POSITIONS_PAGE}}))
            }
        })
        .await;
        assert!(matches!(r, Err(WalkError::Shape(_))), "{r:?}");
        assert_eq!(
            calls.get(),
            126,
            "ceil(8000 / 64) + 1 requests, then an error"
        );
    }

    #[tokio::test]
    async fn pages_that_do_not_add_up_are_errors() {
        // the total moves between pages (a position opened or closed mid-walk)
        let r: Result<Value, WalkError<String>> = walk(|off| {
            let n = if off == 0 { 100 } else { 101 };
            let (_, v) = enclave_answer(n, true, off);
            async move { Ok(v) }
        })
        .await;
        assert!(matches!(r, Err(WalkError::Shape(_))), "{r:?}");
        // the last page arrives short of positions_total
        let r: Result<Value, WalkError<String>> = walk(|off| {
            let (_, mut v) = enclave_answer(3, true, off);
            v["data"]["positions_total"] = json!(4);
            async move { Ok(v) }
        })
        .await;
        assert!(matches!(r, Err(WalkError::Shape(_))), "{r:?}");
        // a page that starts somewhere else than asked
        let r: Result<Value, WalkError<String>> = walk(|off| {
            let (_, mut v) = enclave_answer(100, true, off);
            v["data"]["positions_offset"] = json!(off + 1);
            async move { Ok(v) }
        })
        .await;
        assert!(matches!(r, Err(WalkError::Shape(_))), "{r:?}");
        // a fetch error carries its page
        let r: Result<Value, WalkError<String>> = walk(|off| async move {
            if off == 0 {
                Ok(enclave_answer(100, true, 0).1)
            } else {
                Err("boom".to_string())
            }
        })
        .await;
        assert!(
            matches!(
                r,
                Err(WalkError::Fetch {
                    page: 1,
                    offset: 64,
                    ..
                })
            ),
            "{r:?}"
        );
    }
}

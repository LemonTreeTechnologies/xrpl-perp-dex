# Orders in replicated-log mode (client contract)

[RU](log-mode-orders.ru.md)

On a cluster running the replicated log, **the account owner signs every order and every cancel**.
The node does not sign them and does not check the signature: it frames the order into the log, and
every member's enclave checks the signature against the account named in the order. A node's own
login, API key or session token is **not** an order's authority in this mode, and these two routes
do not need one.

## Routes

| Route | Body | Answer |
|---|---|---|
| `POST /v1/orders` | a signed order (below) | `200 {"status":"committed","order_id":N,"seq":S}` |
| `DELETE /v1/orders/{order_id}` | a signed cancel (below) | `200 {"status":"committed","order_id":N,"seq":S}` |

`seq` is the log batch the entry is in. The batch is stored on the leader before the answer is sent.

Other answers:

| Status | Meaning |
|---|---|
| `400` | the body is malformed (wrong field, range or length; an unknown field; an order whose expiry has already passed). Nothing was sent to the log. |
| `409 {"status":"refused","code":C}` | the enclave refused the entry; nothing changed. See the codes below. |
| `503` "not the log leader" | this node is not producing batches now. Send the order to the leader. Nodes never forward orders. |
| `503` (other) | the queue is full, or no answer arrived in time. A timed-out order **may or may not be in the log**: re-sending it with the same nonce is safe, because a nonce is placed at most once: if the first one is in the log, the resend is refused with `409` code −5108. |

In this mode, the other trading routes (`/v1/account/*`, `/v1/positions/*`, `/v1/markets/{m}/*`,
`/v1/withdraw`, `/v1/deposit-binding`, `GET/DELETE /v1/orders`) answer `503`.
`/v1/system/status` keeps working.

## The order body

```json
{
  "user_id": "rJytcwvMWTb5n6T9EF7ANBX6EWHmxoP6sv",
  "side": 1, "kind": 1, "tif": 1, "reduce_only": 0, "target_position_id": 0,
  "limit": "250000000", "size": "1000000000", "leverage": "500000000",
  "nonce": "7", "expiry": 800000030,
  "pubkey": "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619",
  "sig": "3045…"
}
```

| Field | Value |
|---|---|
| `user_id` | the classic XRPL address of `pubkey` (the enclave checks that the key IS this account) |
| `side` | 1 long, 2 short |
| `kind` | 1 limit, 2 market (`limit` is then the worst price the owner accepts) |
| `tif` | 1 GTC (may rest), 2 IOC (never rests) |
| `reduce_only`, `target_position_id` | 0 and 0, or 1 and the id of the position the order reduces |
| `limit`, `size`, `leverage` | FP8 integers (value × 10^8) as decimal strings, all > 0 |
| `nonce` | > 0, and above every nonce this account has already placed with. Gaps are allowed: a dropped order N never blocks N+1. Number or decimal string. |
| `expiry` | seconds since the ripple epoch (unix − 946684800) |
| `pubkey` | 33 bytes hex: secp256k1 compressed (`02`/`03`) or ed25519 (`ED` + 32 bytes) |
| `sig` | hex: DER for secp256k1 (low-S or high-S), exactly 64 bytes for ed25519 |

**Expiry window.** The enclave accepts an order only if
`t_batch ≤ expiry ≤ t_batch + 30`, where `t_batch` is the batch's time from the XRPL ledger clock.
That clock trails wall time by up to about 17 s, so set **expiry = your wall clock + at most 13 s**.

## The cancel body

```json
{ "user_id": "r…", "nonce": "7", "pubkey": "02…", "sig": "3045…" }
```

`nonce` is the nonce the TARGET order was placed with (not a new one). A cancel consumes nothing, so
it is safe to send twice.

## What is signed

All integers are little-endian.

```
PLACE  message (106 bytes) =
    "PERP_ORDER_AUTH_v1"          18 bytes ASCII
    escrow AccountID              20 bytes  (the cluster's escrow account, decoded from its r-address)
    account AccountID             20 bytes  (RIPEMD-160(SHA-256(pubkey)))
    side, kind, tif, reduce_only   4 × u8
    target_position_id            u32
    limit, size, leverage         3 × i64
    nonce                         u64
    expiry                        u64

CANCEL message (67 bytes) =
    "PERP_CANCEL_AUTH_v1"         19 bytes ASCII
    escrow AccountID              20 bytes
    account AccountID             20 bytes
    target order's nonce          u64

digest = SHA-256(message)
```

The key signs either `digest` itself, or `SHA-512Half(digest)` (the first 32 bytes of SHA-512, which is
what XRPL wallets such as Crossmark sign). The enclave accepts both forms. The escrow in the message
binds the order to one cluster: an order signed for another cluster is refused.

## Test vectors

[`vectors/order-auth-v1.json`](vectors/order-auth-v1.json) was produced by the enclave's own message
encoder and checked by the enclave's own verifier (`"enclave_verify": [0, 0]`). It covers:
- secp256k1 signing the digest;
- secp256k1 signing SHA-512Half(digest);
- ed25519.

The keys in it are **public test keys** (every byte 0x41, or an ed25519 seed of 0x42 bytes). Never
fund them. The escrow in the vectors is twenty 0x11 bytes, an example only.

`orchestrator/scripts/log_order_client.py` is a reference client.
`--self-test docs/vectors/order-auth-v1.json` reproduces every vector byte for byte, signatures
included.

## Refusal codes (`409`)

| Code | Meaning |
|---|---|
| −5100 | malformed authority (key prefix, signature length) |
| −5101 | the key is not the account named in `user_id` |
| −5102 | the signature does not verify (any signed field differs, or the wrong escrow) |
| −5104 | expired: `expiry` is before the batch time |
| −5108 | the nonce is not above this account's highest placed nonce |
| −5109 | `expiry` is more than 30 s after the batch time |
| −5110 | cancel: the nonce is not the target order's |
| −66 | unknown account (no deposit yet) |
| −40 … −52 | order book rules (e.g. −45 no such live order, −46 not the owner, −44 a resting reduce_only order) |

Any other negative code is an enclave rule refusing the order; nothing changed.

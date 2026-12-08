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
| `POST /v1/orders` | a signed order (below) | `200 {"status":"committed","order_id":N,"seq":S,"term":T,"chain_hash":H}` |
| `DELETE /v1/orders/{order_id}` | a signed cancel (below) | `200 {"status":"committed","order_id":N,"seq":S,"term":T,"chain_hash":H}` |
| `GET /v1/log/batch/{seq}` | — | `200 {"seq":S,"state":"final"\|"stored"\|"unknown","term":T,"chain_hash":H}` (any member) |

`seq` is the log batch the entry is in, `term` the leader's term that built it, `chain_hash` (hex) the
batch's hash in the log's chain. The batch is stored on the leader before the answer is sent.

Other answers:

| Status | Meaning |
|---|---|
| `400` | the body is malformed (wrong field, range or length; an unknown field; an order whose expiry has already passed). Nothing was sent to the log. |
| `409 {"status":"refused","code":C}` | the enclave refused the entry; nothing changed. See the codes below. |
| `503` "not the log leader" | this node is not producing batches now. Send the order to the leader. Nodes never forward orders. |
| `503` (other) | the queue is full, or no answer arrived in time. A timed-out order **may or may not be in the log**: re-sending it with the same nonce is safe, because a nonce is placed at most once: if the first one is in the log, the resend is refused with `409` code −5108. |

## Committed is not final

"Committed" means the batch is stored on the leader. It is **final** once two of the three members
have applied it and signed so: then the batch stays in the log whatever happens to any one node.
Until then a leader cut off from the others can lose its last batch. It cannot lose more: a leader
does not start a new batch until its previous one is final.

- `GET /v1/log/batch/{seq}` on any member says what that member holds at `seq`:
  - `final`: the batch and the members' signatures over it;
  - `stored`: the batch, not yet final there;
  - `unknown`: nothing at `seq` there (`term` and `chain_hash` are then absent).
- `/v1/system/status` → `log.final_seq`: every batch up to this seq is final on that node. Anything a
  node reports about a seq above its `final_seq` is not final.
- **The orphan rule.** You got `committed` at `seq` S with chain hash H, and the leader went silent.
  Ask any other member for S. If it answers `final` with a chain hash other than H, your entry is
  **not in the log**: the cluster put another batch at S. Its nonce was never used on the cluster, so
  re-sending the same signed order (same nonce) is safe: it is placed at most once.
  `final` with H: it is in the log. `stored` (with either hash) or `unknown`: not decided there yet;
  ask again later or ask the third member.
- A node whose own batch the cluster replaced stops, and its status shows `log.orphaned_seq` and
  `log.orphaned_term`.
- A batch that two members hold in different versions at one seq, and that stays without a
  certificate for twice the live window (2 × 60 s), is retired by its holder with the other members'
  NACKs; the cluster then puts a fresh batch at that seq. The orphan rule above covers it unchanged:
  an entry in a retired batch is not in the log (`final` at S answers with another chain hash), and
  re-sending the same signed order is safe. The holder's status shows the retired seq and chain hash
  in `log.abandon.last_abandoned_seq` and `log.abandon.last_abandoned_chain`; `log.abandon.state`,
  `nacks_collected`, `nacks_needed` and `last_refusal` show a retirement in progress.
- Protocol update: the leader signs its own batch only after another member's signature over it has
  reached it, and only while the batch is within the live window (60 s) on the leader's clock. The
  leader and one other member are enough, so a batch still becomes final with one member down. When
  that signature reaches the leader only after the window, the leader does not sign the batch; it
  forwards that signature to the members at once, and the third member, for which the batch is also
  past the window, applies the batch on it and signs, so the batch still becomes final. A member that
  holds such a signature for a batch does not sign a request to retire that batch. Status:
  `log.cosign.state` (`idle`, `waiting`, `retrying`, `cosigned`, `stale`, `refused`),
  `log.cosign.seq`, `calls`, `cosigned`, `stale`, `last_stale_seq`, `last_refusal`, `relayed`,
  `witnessed`, `witness_refusals`, `last_witness_refusal` and `nacks_declined`. A member never
  retires a batch it signed: `log.abandon.state` is then `signed`.

## WebSocket channel `log`

Subscribe with `{"action":"subscribe","channels":["log"]}` on `/ws`. The answering node sends:

- `{"type":"final","seq":S}` each time its `final_seq` advances (S is the new top; several batches
  can become final in one step);
- `{"type":"orphaned","seq":S,"term":T}` once, when it finds that the cluster replaced its batch S.
  A stopped node still sends this on the streams already open before it closes them.

`/ws` has no authentication: anyone can subscribe to any channel. So in this mode the per-account
`user:<address>` channels are **not served**: they would show one account's activity to anyone.

## Reads

Served by a member that is **not** the current leader, from its own enclave:

| Route | `data` |
|---|---|
| `GET /v1/account/balance?user_id=A` | the account's balance and positions, as the enclave reports them (`404` if the enclave has no such account) |
| `GET /v1/orders?user_id=A` | `{"orders":[…]}`: the account's live orders (`order_id`, `side`, `kind`, `tif`, `reduce_only`, `target_position_id`, `limit`, `size`, `filled`, `leverage`) |
| `GET /v1/markets/{m}/orderbook?levels=N` | `{"bids":[[price,size]…],"asks":[…]}`: remaining size per price, best first, `N` levels per side (default 20, at most 100) |

Every answer is `{"status":"success","data":…,"seq":S,"final_seq":F}`: `S` is the batch the enclave
had applied when it was read, `F` the answering node's `final_seq`. If `S` > `F`, what you read
includes batches that are not final yet.

`503` when the node is the leader (a read there could see a batch being built), when it has stopped,
or when it is more than 2 batches behind the highest batch it has seen announced: ask another member.
`400` for a missing or malformed `user_id`, or a parameter given twice.

These reads need no login: **anyone who knows an account id can read its balance, positions and
orders**.

## Other routes

In this mode, the other trading routes (`POST /v1/positions/*`, `/v1/account/trades`,
`/v1/account/funding`, `/v1/markets/{m}/ticker|trades|funding`, `/v1/withdraw`,
`DELETE /v1/orders`) answer `503`. `POST /v1/deposit-binding` is served by the leader from a
binder-signed body (`PERP_BIND_AUTH_v1`, see `frontend-api-guide.md` §4a).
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

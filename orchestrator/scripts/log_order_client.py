#!/usr/bin/env python3
"""log_order_client.py — sign and send an order (or a cancel) to a node in replicated-log mode.

The OWNER signs; the node only frames the order, and every member's enclave verifies the signature
(docs/log-mode-orders.en.md). This is the reference client for that contract:

  PLACE  message = "PERP_ORDER_AUTH_v1" || escrow(20) || account(20) || side kind tif reduce_only (4 x u8)
                   || target_position_id u32 LE || limit i64 LE || size i64 LE || leverage i64 LE
                   || nonce u64 LE || expiry u64 LE                                         (106 bytes)
  CANCEL message = "PERP_CANCEL_AUTH_v1" || escrow(20) || account(20) || target nonce u64 LE (67 bytes)
  digest = SHA-256(message); the key signs the digest itself, or (secp256k1 wallets such as Crossmark)
  SHA-512Half(digest). secp256k1: DER; ed25519 (key prefix ED): 64 bytes.

Usage:
  log_order_client.py --self-test <vectors.json>      check this encoder/signer against the enclave's vectors
  log_order_client.py place  --key <file> --escrow <rAddr> --url <node> --side 1 --limit <fp8> --size <fp8>
                             --leverage <fp8> --nonce N [--kind 1] [--tif 1] [--reduce-only 0]
                             [--target 0] [--ttl 13] [--wallet]
  log_order_client.py cancel --key <file> --escrow <rAddr> --url <node> --order-id ID --nonce N [--wallet]

<file> holds {"curve": "secp256k1"|"ed25519", "secret_hex": "..."}: a TEST key. It is never printed.
"""
import argparse
import hashlib
import json
import struct
import sys
import time
import urllib.error
import urllib.request

import ecdsa
import nacl.signing

PLACE_DOMAIN = b"PERP_ORDER_AUTH_v1"
CANCEL_DOMAIN = b"PERP_CANCEL_AUTH_v1"
RIPPLE_EPOCH = 946_684_800
_B58 = "rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz"


def place_message(escrow, account, side, kind, tif, reduce_only, target, limit, size, leverage, nonce, expiry):
    assert len(escrow) == 20 and len(account) == 20
    m = PLACE_DOMAIN + escrow + account + bytes([side, kind, tif, reduce_only])
    m += struct.pack("<I", target) + struct.pack("<q", limit) + struct.pack("<q", size) + struct.pack("<q", leverage)
    m += struct.pack("<Q", nonce) + struct.pack("<Q", expiry)
    assert len(m) == 106
    return m


def cancel_message(escrow, account, target_nonce):
    m = CANCEL_DOMAIN + escrow + account + struct.pack("<Q", target_nonce)
    assert len(m) == 67
    return m


def account_id(pubkey33):
    return hashlib.new("ripemd160", hashlib.sha256(pubkey33).digest()).digest()


def classic(acct20):
    p = b"\x00" + acct20
    p += hashlib.sha256(hashlib.sha256(p).digest()).digest()[:4]
    n = int.from_bytes(p, "big")
    s = ""
    while n:
        n, r = divmod(n, 58)
        s = _B58[r] + s
    return _B58[0] * (len(p) - len(p.lstrip(b"\x00"))) + s


def decode_classic(addr):
    n = 0
    for c in addr:
        n = n * 58 + _B58.index(c)
    raw = n.to_bytes(25, "big")
    assert raw[0] == 0 and hashlib.sha256(hashlib.sha256(raw[:21]).digest()).digest()[:4] == raw[21:], "bad address"
    return raw[1:21]


class Key:
    def __init__(self, curve, secret):
        self.curve = curve
        if curve == "secp256k1":
            self.sk = ecdsa.SigningKey.from_string(secret, curve=ecdsa.SECP256k1)
            self.pub = self.sk.get_verifying_key().to_string("compressed")
        elif curve == "ed25519":
            self.sk = nacl.signing.SigningKey(secret)
            self.pub = b"\xED" + bytes(self.sk.verify_key)
        else:
            raise ValueError(curve)

    def sign(self, digest, wallet=False):
        h = hashlib.sha512(digest).digest()[:32] if wallet else digest
        if self.curve == "ed25519":
            return self.sk.sign(h).signature
        return self.sk.sign_digest_deterministic(h, hashfunc=hashlib.sha256, sigencode=ecdsa.util.sigencode_der_canonize)


def self_test(path):
    d = json.load(open(path))
    esc = bytes.fromhex(d["escrow_account_id_hex"])
    f = d["place_fields"]
    bad = []
    for v in d["vectors"]:
        secret = bytes([0x41] * 32) if v["curve"] == "secp256k1" else bytes([0x42] * 32)
        k = Key(v["curve"], secret)
        wallet = v["form"].startswith("wallet")
        tag = f"{v['curve']}/{v['form']}"
        if k.pub.hex() != v["pubkey"]:
            bad.append(f"{tag}: pubkey")
        acct = account_id(k.pub)
        if acct.hex() != v["account_id_hex"] or classic(acct) != v["user_id"]:
            bad.append(f"{tag}: account / address")
        pm = place_message(esc, acct, f["side"], f["kind"], f["tif"], f["reduce_only"], f["target_position_id"],
                           int(f["limit"]), int(f["size"]), int(f["leverage"]), f["nonce"], f["expiry"])
        cm = cancel_message(esc, acct, f["nonce"])
        if pm.hex() != v["place_message"] or hashlib.sha256(pm).hexdigest() != v["place_digest_sha256"]:
            bad.append(f"{tag}: place message")
        if cm.hex() != v["cancel_message"] or hashlib.sha256(cm).hexdigest() != v["cancel_digest_sha256"]:
            bad.append(f"{tag}: cancel message")
        # deterministic signatures (RFC 6979 low-S / RFC 8032) must reproduce the enclave-verified ones
        if k.sign(hashlib.sha256(pm).digest(), wallet).hex() != v["place_sig"]:
            bad.append(f"{tag}: place signature")
        if k.sign(hashlib.sha256(cm).digest(), wallet).hex() != v["cancel_sig"]:
            bad.append(f"{tag}: cancel signature")
        if v["enclave_verify"] != [0, 0]:
            bad.append(f"{tag}: the vector itself did not verify in the enclave")
    # the checks must be able to fail: a one-byte change to a field must change the message
    pm0 = place_message(esc, b"\x01" * 20, 1, 1, 1, 0, 0, 1, 1, 1, 1, 1)
    pm1 = place_message(esc, b"\x01" * 20, 1, 1, 1, 0, 0, 1, 1, 1, 1, 2)
    if pm0 == pm1:
        bad.append("the expiry is not in the message")
    if bad:
        print("FAIL log_order_client --self-test:\n  " + "\n  ".join(bad))
        return 1
    print(f"log_order_client --self-test: {len(d['vectors'])} enclave vectors reproduced byte for byte")
    return 0


def load_key(path):
    j = json.load(open(path))
    return Key(j["curve"], bytes.fromhex(j["secret_hex"]))


def post(url, method, body):
    req = urllib.request.Request(url, data=json.dumps(body).encode(), method=method,
                                 headers={"content-type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.status, r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["place", "cancel"], nargs="?")
    ap.add_argument("--self-test")
    ap.add_argument("--key")
    ap.add_argument("--escrow")
    ap.add_argument("--url")
    ap.add_argument("--wallet", action="store_true")
    ap.add_argument("--side", type=int)
    ap.add_argument("--kind", type=int, default=1)
    ap.add_argument("--tif", type=int, default=1)
    ap.add_argument("--reduce-only", type=int, default=0)
    ap.add_argument("--target", type=int, default=0)
    ap.add_argument("--limit", type=int)
    ap.add_argument("--size", type=int)
    ap.add_argument("--leverage", type=int)
    ap.add_argument("--nonce", type=int)
    ap.add_argument("--ttl", type=int, default=13, help="expiry = wall clock + ttl (the enclave allows "
                    "t_batch <= expiry <= t_batch + 30, and t_batch trails the wall clock by up to 17 s)")
    ap.add_argument("--order-id", type=int)
    a = ap.parse_args()
    if a.self_test:
        return self_test(a.self_test)
    k = load_key(a.key)
    acct = account_id(k.pub)
    esc = decode_classic(a.escrow)
    user = classic(acct)
    if a.cmd == "place":
        expiry = int(time.time()) - RIPPLE_EPOCH + a.ttl
        m = place_message(esc, acct, a.side, a.kind, a.tif, a.reduce_only, a.target, a.limit, a.size, a.leverage,
                          a.nonce, expiry)
        sig = k.sign(hashlib.sha256(m).digest(), a.wallet)
        body = {"user_id": user, "side": a.side, "kind": a.kind, "tif": a.tif, "reduce_only": a.reduce_only,
                "target_position_id": a.target, "limit": str(a.limit), "size": str(a.size),
                "leverage": str(a.leverage), "nonce": str(a.nonce), "expiry": expiry,
                "pubkey": k.pub.hex(), "sig": sig.hex()}
        st, txt = post(a.url.rstrip("/") + "/v1/orders", "POST", body)
    else:
        m = cancel_message(esc, acct, a.nonce)
        sig = k.sign(hashlib.sha256(m).digest(), a.wallet)
        body = {"user_id": user, "nonce": str(a.nonce), "pubkey": k.pub.hex(), "sig": sig.hex()}
        st, txt = post(a.url.rstrip("/") + f"/v1/orders/{a.order_id}", "DELETE", body)
    print(st, txt)
    return 0 if st == 200 else 2


if __name__ == "__main__":
    sys.exit(main())

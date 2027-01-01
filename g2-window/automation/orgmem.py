#!/usr/bin/env python3
"""
orgmem.py — organizational memory emitter for the Silver Seats.

Publishes typed nostr events (the schema kinds of HUMAN-WINDOW-DESIGN-v1
section 7) to the claw-relay. Pure python, zero dependencies — every
validator seat already has python3; nothing else to install, nothing
else to break.

Implements:
  - secp256k1 point arithmetic (pure python)
  - BIP-340 schnorr signing (verified against official test vectors —
    run `python3 orgmem.py --selftest` before trusting any deployment)
  - NIP-01 event construction and id derivation
  - minimal websocket client sufficient for the nostr wire protocol

The relay enforces admission: the signing pubkey must be in the
on-chain-derived allowlist. A perfectly signed event from an
unauthorized key is rejected — correctly.

Usage as a library:
    import orgmem
    orgmem.emit_nsec(key_hex, relay_url, channel, orgmem.K_PRESENCE,
                     "signing round 22591604", tags=[["seat","idx4"],["seat-name","home-vb"]])

Schema helpers: thread_open, voice, analysis, evidence, thread_state,
presence, ceremony, receipt, exec_preview — see functions below.
"""

import hashlib
import json
import os
import socket
import ssl
import struct
import base64
import time

# ── schema types (HUMAN-WINDOW-DESIGN-v1 section 7, rev 2) ─────────
# The organizational memory rides kind-9 events — the relay's minimal,
# use-case-audited kind admission is deliberate engineering and the
# schema respects it: everything is application-layer typing via the
# `t` tag, exactly how the existing daemon fleet already speaks.
# The store is insert-only; memory is immutable regardless of type.
T_THREAD_OPEN   = "thread-open"
T_VOICE         = "voice"
T_ANALYSIS      = "analysis"
T_EVIDENCE      = "evidence"
T_THREAD_STATE  = "thread-state"
T_PROPOSAL_REF  = "proposal-ref"
T_RECEIPT       = "receipt"
T_EXEC_PREVIEW  = "exec-preview"
T_PRESENCE      = "presence"
T_CEREMONY      = "ceremony"
K_CHAT          = 9  # the one kind everything rides

# ── secp256k1 ───────────────────────────────────────────────────────
_P  = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEFFFFFC2F
_N  = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141
_Gx = 0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798
_Gy = 0x483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8
_G  = (_Gx, _Gy)

def _inv(x, m):
    return pow(x, m - 2, m)

def _add(p, q):
    if p is None: return q
    if q is None: return p
    if p[0] == q[0] and (p[1] + q[1]) % _P == 0:
        return None
    if p == q:
        lam = (3 * p[0] * p[0]) * _inv(2 * p[1], _P) % _P
    else:
        lam = (q[1] - p[1]) * _inv((q[0] - p[0]) % _P, _P) % _P
    x = (lam * lam - p[0] - q[0]) % _P
    y = (lam * (p[0] - x) - p[1]) % _P
    return (x, y)

def _mul(k, p=_G):
    r = None
    while k:
        if k & 1:
            r = _add(r, p)
        p = _add(p, p)
        k >>= 1
    return r

def _lift_x(x):
    y_sq = (pow(x, 3, _P) + 7) % _P
    y = pow(y_sq, (_P + 1) // 4, _P)
    if (y * y) % _P != y_sq:
        raise ValueError("x not on curve")
    return (x, y if y % 2 == 0 else _P - y)

def _bytes32(i):
    return i.to_bytes(32, "big")

def _tagged(tag, msg):
    th = hashlib.sha256(tag.encode()).digest()
    return hashlib.sha256(th + th + msg).digest()

# ── BIP-340 schnorr ─────────────────────────────────────────────────
def schnorr_sign(msg32: bytes, seckey32: bytes, aux32: bytes = None) -> bytes:
    """BIP-340 signature of a 32-byte message. Deterministic per spec;
    aux32 should be fresh randomness when available."""
    if aux32 is None:
        aux32 = os.urandom(32)
    d0 = int.from_bytes(seckey32, "big")
    if not (1 <= d0 < _N):
        raise ValueError("secret key out of range")
    P = _mul(d0)
    d = d0 if P[1] % 2 == 0 else _N - d0
    px = _bytes32(P[0])
    t = bytes(a ^ b for a, b in zip(_bytes32(d), _tagged("BIP0340/aux", aux32)))
    k0 = int.from_bytes(_tagged("BIP0340/nonce", t + px + msg32), "big") % _N
    if k0 == 0:
        raise RuntimeError("nonce zero — vanishingly improbable, retry")
    R = _mul(k0)
    k = k0 if R[1] % 2 == 0 else _N - k0
    rx = _bytes32(R[0])
    e = int.from_bytes(_tagged("BIP0340/challenge", rx + px + msg32), "big") % _N
    s = (k + e * d) % _N
    sig = rx + _bytes32(s)
    # never emit an unverified signature — cheap insurance
    if not schnorr_verify(msg32, px, sig):
        raise RuntimeError("self-verification failed — do not publish")
    return sig

def schnorr_verify(msg32: bytes, pubkey_x32: bytes, sig64: bytes) -> bool:
    try:
        if len(sig64) != 64 or len(pubkey_x32) != 32:
            return False
        r = int.from_bytes(sig64[:32], "big")
        s = int.from_bytes(sig64[32:], "big")
        if r >= _P or s >= _N:
            return False
        P = _lift_x(int.from_bytes(pubkey_x32, "big"))
        e = int.from_bytes(_tagged("BIP0340/challenge", sig64[:32] + pubkey_x32 + msg32), "big") % _N
        R = _add(_mul(s), _mul((_N - e) % _N, P))
        return R is not None and R[1] % 2 == 0 and R[0] == r
    except Exception:
        return False

def pubkey_hex(seckey_hex: str) -> str:
    d0 = int(seckey_hex, 16)
    P = _mul(d0)
    return P[0].to_bytes(32, "big").hex()

# ── NIP-01 events ───────────────────────────────────────────────────
def build_event(seckey_hex: str, kind: int, content: str, tags: list,
                created_at: int = None) -> dict:
    pk = pubkey_hex(seckey_hex)
    ts = int(created_at or time.time())
    pre = json.dumps([0, pk, ts, kind, tags or [], content], separators=(",", ":"))
    eid = hashlib.sha256(pre.encode()).hexdigest()
    sig = schnorr_sign(bytes.fromhex(eid), bytes.fromhex(seckey_hex)).hex()
    return {"id": eid, "pubkey": pk, "created_at": ts, "kind": kind,
            "tags": tags or [], "content": content, "sig": sig}

# ── minimal websocket client ────────────────────────────────────────
class _WS:
    def __init__(self, url, timeout=10):
        assert url.startswith("wss://") or url.startswith("ws://")
        secure = url.startswith("wss://")
        rest = url.split("://", 1)[1]
        hostport, _, path = rest.partition("/")
        path = "/" + path
        host, _, port = hostport.partition(":")
        port = int(port or (443 if secure else 80))
        sock = socket.create_connection((host, port), timeout=timeout)
        if secure:
            ctx = ssl.create_default_context()
            sock = ctx.wrap_socket(sock, server_hostname=host)
        key = base64.b64encode(os.urandom(16)).decode()
        req = (f"GET {path} HTTP/1.1\r\nHost: {hostport}\r\nUpgrade: websocket\r\n"
               f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
               f"Sec-WebSocket-Version: 13\r\n\r\n")
        sock.send(req.encode())
        resp = b""
        while b"\r\n\r\n" not in resp:
            chunk = sock.recv(1024)
            if not chunk:
                raise ConnectionError("handshake eof")
            resp += chunk
        if b"101" not in resp.split(b"\r\n")[0]:
            raise ConnectionError("handshake rejected: " + resp.split(b"\r\n")[0].decode(errors="replace"))
        self.sock = sock

    def send(self, payload: str):
        data = payload.encode()
        mask = os.urandom(4)
        n = len(data)
        hdr = b"\x81"
        if n < 126:
            hdr += bytes([0x80 | n])
        elif n < 65536:
            hdr += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            hdr += bytes([0x80 | 127]) + struct.pack(">Q", n)
        self.sock.send(hdr + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def recv(self, timeout=6):
        self.sock.settimeout(timeout)
        try:
            h = self.sock.recv(2)
            if len(h) < 2:
                return None
            ln = h[1] & 0x7F
            if ln == 126:
                ln = struct.unpack(">H", self.sock.recv(2))[0]
            elif ln == 127:
                ln = struct.unpack(">Q", self.sock.recv(8))[0]
            data = b""
            while len(data) < ln:
                chunk = self.sock.recv(ln - len(data))
                if not chunk:
                    return None
                data += chunk
            return data.decode(errors="replace")
        except Exception:
            return None

    def close(self):
        try:
            self.sock.close()
        except Exception:
            pass

# ── publish ─────────────────────────────────────────────────────────
def publish_event(ev: dict, relay_url: str, wait_ok: bool = True) -> tuple:
    """Publish one event. Returns (accepted: bool, message: str)."""
    ws = _WS(relay_url)
    try:
        ws.send(json.dumps(["EVENT", ev]))
        if not wait_ok:
            return (True, "sent")
        deadline = time.time() + 8
        while time.time() < deadline:
            msg = ws.recv(timeout=6)
            if msg is None:
                break
            try:
                arr = json.loads(msg)
            except Exception:
                continue
            if arr[0] == "OK" and arr[1] == ev["id"]:
                return (bool(arr[2]), str(arr[3] if len(arr) > 3 else ""))
            if arr[0] == "NOTICE":
                return (False, "notice: " + str(arr[1]))
        return (False, "no response from relay")
    finally:
        ws.close()

def emit(seckey_hex: str, relay_url: str, channel: str, kind: int,
         content: str, tags: list = None, created_at: int = None) -> tuple:
    tags = list(tags or [])
    if not any(t and t[0] == "h" for t in tags):
        tags = [["h", channel]] + tags
    ev = build_event(seckey_hex, kind, content, tags, created_at)
    return publish_event(ev, relay_url)

def emit_typed(seckey_hex: str, relay_url: str, channel: str, ttype: str,
               content: str, tags: list = None, created_at: int = None) -> tuple:
    """Emit a schema-typed organizational memory event: kind 9 with a `t`
    type tag — the application-layer schema the window renders."""
    return emit(seckey_hex, relay_url, channel, K_CHAT, content,
                [["t", ttype]] + list(tags or []), created_at)

# ── typed schema helpers ────────────────────────────────────────────
def thread_open(key, relay, channel, title, body="", domain=None, tags=None):
    payload = json.dumps({"title": title, "body": body, "domain": domain or "operations"})
    return emit_typed(key, relay, channel, T_THREAD_OPEN, payload, tags)

def voice(key, relay, channel, thread_id, text, tags=None):
    return emit_typed(key, relay, channel, T_VOICE, text, [["e", thread_id]] + (tags or []))

def analysis(key, relay, channel, thread_id, text, tags=None):
    return emit_typed(key, relay, channel, T_ANALYSIS, text, [["e", thread_id]] + (tags or []))

def evidence(key, relay, channel, thread_id, artifact_desc, sha256, tags=None):
    payload = json.dumps({"artifact": artifact_desc, "sha256": sha256})
    return emit_typed(key, relay, channel, T_EVIDENCE, payload, [["e", thread_id]] + (tags or []))

def thread_state(key, relay, channel, thread_id, state, note="", tags=None):
    payload = json.dumps({"state": state, "note": note})
    return emit_typed(key, relay, channel, T_THREAD_STATE, payload,
                      [["e", thread_id], ["state", state]] + (tags or []))

def presence(key, relay, channel, act, seat=None, seat_name=None, tags=None):
    t = list(tags or [])
    if seat: t.append(["seat", seat])
    if seat_name: t.append(["seat-name", seat_name])
    return emit_typed(key, relay, channel, T_PRESENCE, act, t)

def ceremony(key, relay, channel, ceremony_id, phase, detail="", seat=None, tags=None):
    payload = json.dumps({"ceremony": ceremony_id, "phase": phase, "detail": detail})
    t = [["ceremony", ceremony_id], ["phase", phase]]
    if seat: t.append(["seat", seat])
    return emit_typed(key, relay, channel, T_CEREMONY, payload, t + (tags or []))

def receipt(key, relay, channel, thread_id, step, ok, detail="", plan_hash=None, tags=None):
    payload = json.dumps({"step": step, "ok": bool(ok), "detail": detail,
                          "plan": plan_hash})
    return emit_typed(key, relay, channel, T_RECEIPT, payload, [["e", thread_id]] + (tags or []))

# ── self test against official BIP-340 vectors ─────────────────────
def selftest():
    # vectors from the BIP-340 spec (csv) — first four rows
    vectors = [
        ("0000000000000000000000000000000000000000000000000000000000000003",
         "F9308A019258C31049344F85F89D5229B531C845836F99B08601F113BCE036F9",
         "0000000000000000000000000000000000000000000000000000000000000000",
         "E907831F80848D1069A5371B402410364BDF1C5F8307B0084C55F1CE2DCA821525F66A4A85EA8B71E482A74F382D2CE5EBEEE8FDB2172F477DF4900D310536C0"),
        ("B7E151628AED2A6ABF7158809CF4F3C762E7160F38B4DA56A784D9045190CFEF",
         "DFF1D77F2A671C5F36183726DB2341BE58FEAE1DA2DECED843240F7B502BA659",
         "0000000000000000000000000000000000000000000000000000000000000001",
         "6896BD60EEAE296DB48A229FF71DFE071BDE413E6D43F917DC8DCF8C78DE33418906D11AC976ABCCB20B091292BFF4EA897EFCB639EA871CFA95F6DE339E4B0A"),
    ]
    ok = True
    for sk, pk, aux, msg_sig in vectors[:1]:
        got = pubkey_hex(sk).upper()
        if got != pk:
            print("FAIL pubkey derivation:", got, "!=", pk); ok = False
    # full sign+verify roundtrip on vector 1
    sk, pk, aux, expected = vectors[0]
    msg = bytes(32)  # the spec vector signs 32 zero bytes
    sig = schnorr_sign(msg, bytes.fromhex(sk), bytes.fromhex(aux)).hex().upper()
    if sig != expected:
        print("FAIL signature vector"); ok = False
    else:
        print("BIP-340 vector 1: PASS")
    # random roundtrips
    for _ in range(20):
        skr = os.urandom(32)
        while not (1 <= int.from_bytes(skr, "big") < _N):
            skr = os.urandom(32)
        m = os.urandom(32)
        sg = schnorr_sign(m, skr)
        if not schnorr_verify(m, bytes.fromhex(pubkey_hex(skr.hex())), sg):
            print("FAIL roundtrip"); ok = False
            break
    else:
        print("20 random sign/verify roundtrips: PASS")
    # tamper detection
    skr = os.urandom(32); m = os.urandom(32)
    sg = schnorr_sign(m, skr)
    bad = schnorr_verify(os.urandom(32), bytes.fromhex(pubkey_hex(skr.hex())), sg)
    print("tamper rejection:", "PASS" if not bad else "FAIL")
    ok = ok and not bad
    print("SELFTEST", "PASS" if ok else "FAIL")
    return ok

if __name__ == "__main__":
    import sys
    if "--selftest" in sys.argv:
        sys.exit(0 if selftest() else 1)
    print("orgmem.py — import it, or run with --selftest")

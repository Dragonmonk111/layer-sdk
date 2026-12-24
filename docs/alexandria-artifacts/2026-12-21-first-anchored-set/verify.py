#!/usr/bin/env python3
"""
Alexandria artifact verifier — independent reference implementation.

Verifies the evidence packs and alert bundles anchored to the Alexandria
knowledge-commons contract on JunoClaw g1 (first anchored set, 2026-12-21).

No dependencies beyond the Python standard library. Ed25519 signature
verification is included as a pure-python implementation (RFC 8032).

USAGE:
    python verify.py set/icu-fluid-01.pack.json
    python verify.py set/icu-fluid-01.bundle.json
    python verify.py set/            # verifies everything in the dir

THE CANONICALIZATION RECIPE (the whole ballgame):
    canon(obj) = json.dumps(obj, sort_keys=True, separators=(',',':'))
                 with Python's default ensure_ascii=True escaping
    sha256 hex of those exact bytes.

    pack_hash:    strip pack_hash, pack_sig, agent_pubkey from the pack,
                  canon, sha256.
    completeness: strip certificate_sha256 from the completeness object,
                  canon, sha256 — must equal certificate_sha256.
    bundles:      per-event payload_sha256 = sha256(canon(payload));
                  merkle_root = pair-chained sha256 over the event
                  payload hashes, duplicating the last leaf on odd levels.

THE ONE TRAP: read the files as UTF-8 explicitly. On Windows, Python's
    open() defaults to cp1252 and silently mojibakes the em-dashes in the
    clinical narratives — every hash then mismatches for reasons that look
    like tampering. This is deliberate teaching material: byte-level
    discipline is the entire difference between proof and noise.
"""

import hashlib
import json
import sys
from pathlib import Path


def canon(obj) -> bytes:
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode("utf-8")


def sha256_hex(b: bytes) -> str:
    return hashlib.sha256(b).hexdigest()


# ---------------------------------------------------------------- ed25519 ---
# Minimal pure-python RFC 8032 verification (no external deps).

_q = 2**255 - 19
_l = 2**252 + 27742317777372353535851937790883648493
_d = -121665 * pow(121666, _q - 2, _q) % _q
_I = pow(2, (_q - 1) // 4, _q)


def _xrecover(y):
    xx = (y * y - 1) * pow(_d * y * y + 1, _q - 2, _q)
    x = pow(xx, (_q + 3) // 8, _q)
    if (x * x - xx) % _q != 0:
        x = (x * _I) % _q
    if x % 2 != 0:
        x = _q - x
    return x


_B = (_xrecover(4 * pow(5, _q - 2, _q) % _q), 4 * pow(5, _q - 2, _q) % _q)


def _edwards_add(P, Q):
    (x1, y1), (x2, y2) = P, Q
    denom = pow(1 + _d * x1 * x2 * y1 * y2, _q - 2, _q)
    x3 = (x1 * y2 + x2 * y1) * denom % _q
    denom2 = pow(1 - _d * x1 * x2 * y1 * y2, _q - 2, _q)
    y3 = (y1 * y2 + x1 * x2) * denom2 % _q
    return (x3, y3)


def _scalarmult(P, e):
    Q = (0, 1)
    while e > 0:
        if e & 1:
            Q = _edwards_add(Q, P)
        P = _edwards_add(P, P)
        e >>= 1
    return Q


def _decode_point(data: bytes):
    y = int.from_bytes(data, "little") & ((1 << 255) - 1)
    x = _xrecover(y)
    if (x & 1) != (data[31] >> 7):
        x = _q - x
    return (x, y)


def ed25519_verify(pubkey_hex: str, msg: bytes, sig_hex: str) -> bool:
    try:
        pk = bytes.fromhex(pubkey_hex)
        sig = bytes.fromhex(sig_hex)
        if len(pk) != 32 or len(sig) != 64:
            return False
        A = _decode_point(pk)
        R = _decode_point(sig[:32])
        S = int.from_bytes(sig[32:], "little")
        if S >= _l:
            return False
        h = int.from_bytes(hashlib.sha512(sig[:32] + pk + msg).digest(), "little") % _l
        return _scalarmult(_B, S) == _edwards_add(R, _scalarmult(A, h))
    except Exception:
        return False


# ------------------------------------------------------------- verifiers ---

def verify_pack(path: Path) -> list[str]:
    fails = []
    pack = json.loads(path.read_text(encoding="utf-8"))
    stripped = {k: v for k, v in pack.items()
                if k not in ("pack_hash", "pack_sig", "agent_pubkey")}
    if sha256_hex(canon(stripped)) != pack.get("pack_hash"):
        fails.append("pack_hash mismatch")
    cert = pack.get("completeness")
    if isinstance(cert, dict) and "certificate_sha256" in cert:
        c = {k: v for k, v in cert.items() if k != "certificate_sha256"}
        if sha256_hex(canon(c)) != cert["certificate_sha256"]:
            fails.append("completeness certificate hash mismatch")
    if pack.get("pack_sig") and pack.get("agent_pubkey"):
        ok = ed25519_verify(pack["agent_pubkey"],
                            bytes.fromhex(pack["pack_hash"]),
                            pack["pack_sig"])
        if not ok:
            fails.append("pack signature invalid")
    return fails


def merkle_root(leaves: list[str]) -> str:
    if not leaves:
        return sha256_hex(b"")
    level = [bytes.fromhex(h) for h in leaves]
    while len(level) > 1:
        if len(level) % 2 == 1:
            level.append(level[-1])
        level = [hashlib.sha256(level[i] + level[i + 1]).digest()
                 for i in range(0, len(level), 2)]
    return level[0].hex()


def verify_bundle(path: Path) -> list[str]:
    fails = []
    bundle = json.loads(path.read_text(encoding="utf-8"))
    events = bundle.get("events", [])
    for ev in events:
        if sha256_hex(canon(ev["payload"])) != ev.get("payload_sha256"):
            fails.append(f"event seq={ev.get('seq')} payload hash mismatch")
    leaves = [ev["payload_sha256"] for ev in events]
    if merkle_root(leaves) != bundle.get("merkle_root"):
        fails.append("merkle_root mismatch")
    pub = bundle.get("agent_pubkey")
    if pub:
        bad = 0
        for ev in events:
            msg = canon({k: ev[k] for k in ("seq", "type", "ts_ns", "payload_sha256")})
            if not ed25519_verify(pub, msg, ev.get("sig", "")):
                bad += 1
        if bad:
            fails.append(f"{bad} event signatures invalid")
        if bundle.get("bundle_sig"):
            ok = ed25519_verify(pub, bytes.fromhex(bundle["merkle_root"]),
                                bundle["bundle_sig"])
            if not ok:
                fails.append("bundle signature invalid")
    return fails


def main() -> int:
    targets = []
    for arg in sys.argv[1:]:
        p = Path(arg)
        if p.is_dir():
            targets.extend(sorted(p.glob("*.json")))
        else:
            targets.append(p)
    if not targets:
        print(__doc__)
        return 2
    worst = 0
    for t in targets:
        if ".pack." in t.name:
            fails = verify_pack(t)
            kind = "PACK"
        else:
            fails = verify_bundle(t)
            kind = "BUNDLE"
        if fails:
            worst = 1
            print(f"{kind} VERIFY FAIL — {t.name}")
            for f in fails:
                print(f"  - {f}")
        else:
            print(f"{kind} VERIFY PASS — {t.name}")
    return worst


if __name__ == "__main__":
    sys.exit(main())

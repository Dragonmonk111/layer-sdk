#!/usr/bin/env python3
"""r6-relay-server.py — untrusted mailbox relay with R6 write-role scoping.

Copy-and-extend of relay-server.py. R5 files are not modified.

Keeps the R5 security model:
  * protocol artifacts are public or recipient-sealed; the relay is not a
    secrecy boundary;
  * immutable artifacts are write-once: identical re-PUT succeeds, conflicting
    bytes return 409;
  * GET is unauthenticated by design;
  * bearer tokens only keep the mailbox clean; token values are never logged.

R6 additions:
  * coordinator/seat token roles. Coordinator-only artifacts include dkg-info,
    signal-*, node-toml-*, anchor*, window-*, ceremony-*, shared.json;
  * heartbeat-*, agent-state-*, census-*, and apply-report-* are mutable status
    artifacts, but overwrite requires monotonically increasing numeric seq (or
    increasing ISO ts if no seq exists). This prevents rollback while preserving
    reports;
  * optional append-only access log.

Token file formats (values are secrets; never print this file):
  legacy:  <token> # seat=<ed25519-prefix-or-full-key>;role=coordinator
           <token> # seat=<ed25519-prefix-or-full-key>;role=seat
  jsonl:   {"token":"…","role":"coordinator","seat":"ops"}
When seat is an ed25519 prefix/key, participant artifact ownership is enforced
for ack/dealing/log/finalized/share-request/heartbeat/census names. Seat evidence
is owned even against coordinator tokens, except that coordinators may republish
self-attested share-request inputs they consumed when building the round spec.
For legacy R5 comments, a comment containing 'coordinator' or
'group-transition' is treated as coordinator. Seat tokens without an ed25519
seat label are rejected at startup rather than silently bypassing ownership scoping.
"""

import argparse
import hashlib
import json
import os
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SAFE_NAME = re.compile(r"^[A-Za-z0-9._-]{1,200}$")
MAX_BYTES = 2 * 1024 * 1024

COORDINATOR_EXACT = {"dkg-info.json", "shared.json"}
COORDINATOR_PREFIXES = (
    "dkg-info-r", "dkg-output-", "signal-", "round-control", "node-toml-", "anchor",
    "window-", "ceremony-", "appstate-", "cutover-",
)
MUTABLE_PREFIXES = ("heartbeat-", "agent-state-", "census-", "apply-report-")


def token_entries(path):
    entries = {}
    for lineno, line in enumerate(open(path), 1):
        raw = line.strip()
        if not raw or raw.startswith("#"):
            continue
        if raw.startswith("{"):
            obj = json.loads(raw)
            tok = obj.get("token", "")
            role = obj.get("role", "seat")
            seat = obj.get("seat", "")
        else:
            comment = ""
            if "#" in raw:
                raw, comment = raw.split("#", 1)
                comment = comment.strip().lower()
            tok = raw.strip().split()[0] if raw.strip() else ""
            role = "seat"
            seat = ""
            m = re.search(r"seat=([A-Za-z0-9_.-]+)", comment)
            if m:
                seat = m.group(1)
            m = re.search(r"role=(coordinator|seat)", comment)
            if m:
                role = m.group(1)
            elif "coordinator" in comment or "group-transition" in comment:
                role = "coordinator"
        if not tok:
            raise SystemExit(f"token file line {lineno}: empty token")
        if role not in ("coordinator", "seat"):
            raise SystemExit(f"token file line {lineno}: bad role {role}")
        entries[tok] = {"role": role, "seat": seat}
    if not entries:
        raise SystemExit("token file has no usable tokens")
    if not any(v["role"] == "coordinator" for v in entries.values()):
        raise SystemExit("token file has no coordinator token; R6 relay requires one")
    for tok, ent in entries.items():
        if ent["role"] == "seat" and not re.fullmatch(r"[0-9a-fA-F]{8,64}", str(ent.get("seat") or "")):
            raise SystemExit("seat tokens must be labeled seat=<8..64 hex ed25519 prefix/key>; unlabeled legacy tokens are not R6-safe")
    return entries


def is_coordinator_name(name):
    return name in COORDINATOR_EXACT or any(name.startswith(p) for p in COORDINATOR_PREFIXES)


def is_mutable_name(name):
    return any(name.startswith(p) for p in MUTABLE_PREFIXES)


def owner_prefix_for_artifact(name):
    """Best-effort seat-owner prefix encoded in participant artifact names.

    R6 token files should set seat=<ed25519-prefix-or-full-key>. When they do,
    a seat cannot publish another seat's ack/dealing/log/finalized/heartbeat
    artifact. Seat labels are mandatory in R6; unlabeled seat tokens fail at startup.
    """
    patterns = (
        r"^ack-([0-9a-fA-F]{8})-to-[0-9a-fA-F]{8}\.json$",
        r"^dealing-pub-([0-9a-fA-F]{8})\.json$",
        r"^dealing-priv-([0-9a-fA-F]{8})-for-[0-9a-fA-F]{8}\.json$",
        r"^log-([0-9a-fA-F]{8})\.json$",
        r"^finalized-([0-9a-fA-F]{8})\.json$",
        r"^share-request-([0-9a-fA-F]{8})\.json$",
        r"^heartbeat-([0-9a-fA-F]{8})\.json$",
        r"^agent-state-([0-9a-fA-F]{8})\.json$",
        r"^census-([0-9a-fA-F]{8})\.json$",
        r"^apply-report-([0-9a-fA-F]{8})\.json$",
    )
    for pattern in patterns:
        m = re.match(pattern, name)
        if m:
            return m.group(1).lower()
    return None


def monotonic_ok(old, new):
    """True when new status may replace old status. Fail closed on ambiguity."""
    try:
        oldj = json.loads(old.decode())
        newj = json.loads(new.decode())
    except Exception:
        return False
    if "seq" in oldj or "seq" in newj:
        try:
            return int(newj.get("seq", -1)) > int(oldj.get("seq", -1))
        except Exception:
            return False
    # ISO timestamps sort lexicographically when normalized Z form is used.
    oldts = str(oldj.get("ts", ""))
    newts = str(newj.get("ts", ""))
    return bool(newts and newts > oldts)


def audit_store_dir_clean(store_dir):
    """Fail startup if an operator accidentally pointed the relay at a working dir.

    Ceremony rules are explicit: never serve a directory that may contain live
    key material. The relay normally receives only purpose-named public/sealed
    artifacts through PUT, but checking the initial directory catches the much
    more dangerous operational mistake of reusing a dealer/validator workdir.
    """
    forbidden_exact = {"keys.json", "dealer.seed", "bls-share.json"}
    bad = []
    try:
        names = os.listdir(store_dir)
    except FileNotFoundError:
        return
    for name in names:
        low = name.lower()
        if low in forbidden_exact or low.startswith("keys.json.") or low.endswith(".pem") or low.endswith(".key"):
            bad.append(name)
    if bad:
        raise SystemExit(
            "refusing to serve a directory containing likely secret key material: " +
            ",".join(sorted(bad)[:20]))


def make_handler(store_dir, tokens, access_log=None):
    write_lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            sys.stdout.write("%s - %s\n" % (self.address_string(), fmt % args))
            sys.stdout.flush()

        def _send(self, code, body=b"", ctype="application/octet-stream"):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if body:
                self.wfile.write(body)

        def _name(self):
            prefix = "/files/"
            if not self.path.startswith(prefix):
                return None
            name = self.path[len(prefix):].split("?")[0]
            return name if SAFE_NAME.match(name) and ".." not in name else None

        def _audit(self, event):
            if not access_log:
                return
            try:
                with open(access_log, "a", encoding="utf-8") as f:
                    f.write(json.dumps(event, sort_keys=True) + "\n")
            except Exception:
                # Never take the relay down because audit storage failed; the
                # systemd stdout log is still present.
                pass

        def do_GET(self):
            if self.path == "/health":
                return self._send(200, b"ok", "text/plain")
            if self.path == "/manifest":
                names = sorted(n for n in os.listdir(store_dir)
                               if not n.startswith(".") and os.path.isfile(os.path.join(store_dir, n)))
                return self._send(200, json.dumps(names).encode(), "application/json")
            name = self._name()
            if not name:
                return self._send(404, b"not found", "text/plain")
            path = os.path.join(store_dir, name)
            if not os.path.isfile(path):
                return self._send(404, b"not found", "text/plain")
            with open(path, "rb") as f:
                return self._send(200, f.read())

        def do_PUT(self):
            auth = self.headers.get("Authorization") or ""
            presented = auth[7:] if auth.startswith("Bearer ") else ""
            ent = tokens.get(presented)
            if not ent:
                return self._send(403, b"bad token", "text/plain")
            who = hashlib.sha256(presented.encode()).hexdigest()[:10]
            name = self._name()
            if not name:
                return self._send(400, b"bad name", "text/plain")
            if is_coordinator_name(name) and ent["role"] != "coordinator":
                self._audit({"ts": int(time.time()), "event": "forbidden-write", "name": name,
                             "token_sha256_10": who, "role": ent["role"]})
                return self._send(403, b"coordinator-only artifact", "text/plain")
            owner = owner_prefix_for_artifact(name)
            seat_label = str(ent.get("seat") or "").lower()
            if ent["role"] == "seat" and owner is None:
                self._audit({"ts": int(time.time()), "event": "forbidden-unscoped-write", "name": name,
                             "token_sha256_10": who, "role": ent["role"]})
                return self._send(403, b"seat tokens may write only owned participant artifact names", "text/plain")
            if ent["role"] == "coordinator" and owner is None and not is_coordinator_name(name):
                self._audit({"ts": int(time.time()), "event": "forbidden-unscoped-write", "name": name,
                             "token_sha256_10": who, "role": ent["role"]})
                return self._send(403, b"coordinator tokens may write only scoped control artifacts or attested share-request inputs", "text/plain")
            if owner and seat_label[:8] != owner:
                # Share-requests are self-attested public inputs. The coordinator
                # that built dkg-info must be able to republish the exact request
                # set it consumed; otherwise a silently offline joiner can make
                # observe/finalize impossible even though its non-secret request
                # is already in coordinator custody. Other seat evidence remains
                # strictly owned even against coordinator tokens.
                coordinator_republishing_request = ent["role"] == "coordinator" and name.startswith("share-request-")
                if not coordinator_republishing_request:
                    self._audit({"ts": int(time.time()), "event": "forbidden-owner-write", "name": name,
                                 "token_sha256_10": who, "role": ent["role"]})
                    return self._send(403, b"artifact belongs to a different seat", "text/plain")
            try:
                length = int(self.headers.get("Content-Length") or "0")
            except ValueError:
                return self._send(400, b"bad length", "text/plain")
            if length <= 0 or length > MAX_BYTES:
                return self._send(400, b"bad length", "text/plain")
            data = self.rfile.read(length)
            final = os.path.join(store_dir, name)
            # ThreadingHTTPServer otherwise permits two concurrent first-writers
            # to pass the existence check and last-replace-wins, silently
            # violating write-once immutability. Hold the decision+rename as one
            # critical section.
            with write_lock:
                if os.path.exists(final):
                    with open(final, "rb") as f:
                        existing = f.read()
                    if existing == data:
                        return self._send(200, b"unchanged", "text/plain")
                    if is_mutable_name(name) and monotonic_ok(existing, data):
                        pass  # replace below
                    else:
                        self._audit({"ts": int(time.time()), "event": "conflict", "name": name,
                                     "token_sha256_10": who})
                        return self._send(409, b"conflict: artifact already published or non-monotonic status", "text/plain")
                tmp = os.path.join(store_dir, f".{name}.tmp")
                with open(tmp, "wb") as f:
                    f.write(data)
                os.replace(tmp, final)
                event = {"ts": int(time.time()), "event": "write", "name": name,
                         "bytes": length, "token_sha256_10": who, "role": ent["role"]}
                if ent.get("seat"):
                    event["seat_label"] = ent["seat"]
                self._audit(event)
                print(f"write {name} ({length}B) by token:{who} role:{ent['role']}", flush=True)
            self._send(200, b"stored", "text/plain")

    return Handler


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=8791)
    ap.add_argument("--bind", default="0.0.0.0")
    ap.add_argument("--token-file", required=True)
    ap.add_argument("--tls-cert", default=None)
    ap.add_argument("--tls-key", default=None)
    ap.add_argument("--access-log", default=None, help="append-only JSONL audit log")
    args = ap.parse_args()

    os.makedirs(args.dir, exist_ok=True)
    audit_store_dir_clean(args.dir)
    tokens = token_entries(args.token_file)
    srv = ThreadingHTTPServer((args.bind, args.port), make_handler(args.dir, tokens, args.access_log))
    if args.tls_cert and args.tls_key:
        import ssl
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(args.tls_cert, args.tls_key)
        srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
        scheme = "TLS "
    else:
        scheme = ""
    ncoord = sum(1 for v in tokens.values() if v["role"] == "coordinator")
    print(f"r6-dkg-relay {scheme}serving {args.dir} on {args.bind}:{args.port} "
          f"({len(tokens)} tokens, {ncoord} coordinator)", flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()

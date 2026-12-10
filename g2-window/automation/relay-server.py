#!/usr/bin/env python3
"""dkg-relay — dead-simple artifact exchange for DKG ceremonies.

Threat model: every artifact on this relay is either public by design
(dealing-pub, acks, logs, dkg-info) or sealed to its recipient's identity
(dealing-priv). The relay is therefore an untrusted mailbox: it cannot
read anything that matters, and forged artifacts fail signature checks
in dkg-ack/dkg-finalize/dkg-observe. The write token exists only to keep
the directory clean of random internet noise — it is NOT a secrecy control.

Endpoints:
  PUT  /files/<name>   Authorization: Bearer <token>   (write artifact)
  GET  /files/<name>                                     (read artifact)
  GET  /manifest                                         (JSON list of names)
  GET  /health                                           (200 "ok")

Run:  python3 relay-server.py --dir /home/ubuntu/dkg-relay-data --port 8791 --token-file /home/ubuntu/dkg-relay-token
"""

import argparse
import json
import os
import re
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SAFE_NAME = re.compile(r"^[A-Za-z0-9._-]{1,200}$")
MAX_BYTES = 2 * 1024 * 1024  # DKG artifacts are small JSON; 2MB is generous


def make_handler(store_dir: str, token: str):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            pass  # quiet; access logging is the systemd unit's business

        def _send(self, code: int, body: bytes = b"", ctype: str = "application/octet-stream"):
            self.send_response(code)
            self.send_header("Content-Type", ctype)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _name(self) -> str | None:
            prefix = "/files/"
            if not self.path.startswith(prefix):
                return None
            name = self.path[len(prefix):].split("?")[0]
            return name if SAFE_NAME.match(name) and ".." not in name else None

        def do_GET(self):
            if self.path == "/health":
                return self._send(200, b"ok", "text/plain")
            if self.path == "/manifest":
                names = sorted(f for f in os.listdir(store_dir) if os.path.isfile(os.path.join(store_dir, f)))
                return self._send(200, json.dumps(names).encode(), "application/json")
            name = self._name()
            if name is None:
                return self._send(404)
            path = os.path.join(store_dir, name)
            if not os.path.isfile(path):
                return self._send(404)
            with open(path, "rb") as f:
                return self._send(200, f.read())

        def do_PUT(self):
            if token and self.headers.get("Authorization") != f"Bearer {token}":
                return self._send(403, b"bad token", "text/plain")
            name = self._name()
            if name is None:
                return self._send(400, b"bad name", "text/plain")
            length = int(self.headers.get("Content-Length") or 0)
            if length <= 0 or length > MAX_BYTES:
                return self._send(400, b"bad length", "text/plain")
            data = self.rfile.read(length)
            # write-once immutability: every protocol artifact is written a
            # single time by design. Re-PUT of IDENTICAL bytes is an idempotent
            # success (agents re-upload on resume); different bytes are a 409 —
            # no agent bug or malicious writer can overwrite a published
            # dealing/ack/log mid-round. The coordinator can still correct
            # files directly on the host filesystem if assembly ever needs it.
            final = os.path.join(store_dir, name)
            if os.path.isfile(final):
                with open(final, "rb") as f:
                    existing = f.read()
                if existing == data:
                    return self._send(200, b"unchanged", "text/plain")
                return self._send(409, b"conflict: artifact already published", "text/plain")
            # atomic write: tmp + rename, so readers never see partial files
            tmp = os.path.join(store_dir, f".{name}.tmp")
            with open(tmp, "wb") as f:
                f.write(data)
            os.replace(tmp, final)
            self._send(200, b"stored", "text/plain")

    return Handler


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=8791)
    ap.add_argument("--bind", default="0.0.0.0")
    ap.add_argument("--token-file", required=True)
    args = ap.parse_args()

    os.makedirs(args.dir, exist_ok=True)
    token = open(args.token_file).read().strip()
    srv = ThreadingHTTPServer((args.bind, args.port), make_handler(args.dir, token))
    print(f"dkg-relay serving {args.dir} on {args.bind}:{args.port}")
    srv.serve_forever()


if __name__ == "__main__":
    main()

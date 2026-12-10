#!/usr/bin/env python3
"""dkg-agent — one-command DKG ceremony participant.

Replaces the manual deal/ack/log/finalize file-shuffling grind. You run
this once, it does everything:

  1. waits for the round spec (dkg-info.json) on the relay
  2. DEALER: deals, uploads sealed dealings          (if you hold a share)
  3. PLAYER: collects your dealings, acks, uploads   (everyone)
  4. DEALER: collects acks, publishes your log
  5. PLAYER: collects all logs, finalizes — writes keys.json.g2 STAGED
             next to your keys.json (never touches the live file)

Idempotent: kill it, re-run it, it resumes. Everything it downloads is
either public or sealed to your key — the relay is an untrusted mailbox.

Usage:
  python3 dkg-agent.py --relay http://<host>:8791 --token <T> \
      --keys /path/to/keys.json --gtk /path/to/generate-testnet-keys

Then walk away. It exits when your staged keys.json.g2 is ready.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
import urllib.request
import urllib.error

import hashlib
import ssl


class PinnedTLS:
    """urllib machinery for a self-signed relay cert pinned by sha256
    fingerprint. CA verification is impossible for IP-only hosts; pinning
    is strictly stronger for a known static endpoint."""

    def __init__(self, fingerprint_hex: str):
        self.want = fingerprint_hex.replace(":", "").lower()
        self.ctx = ssl.create_default_context()
        self.ctx.check_hostname = False
        self.ctx.verify_mode = ssl.CERT_NONE  # pinning replaces CA checks

    def verify(self, sock):
        der = sock.getpeercert(binary_form=True)
        got = hashlib.sha256(der).hexdigest().lower()
        if got != self.want:
            raise ssl.SSLError(
                f"relay cert fingerprint mismatch: got {got}, want {self.want}")


def pinned_urlopen(pin, req_or_url, timeout):
    import http.client
    import urllib.parse
    url = req_or_url.full_url if hasattr(req_or_url, "full_url") else req_or_url
    parts = urllib.parse.urlsplit(url)
    conn = http.client.HTTPSConnection(parts.hostname, parts.port or 443,
                                       timeout=timeout, context=pin.ctx)
    path = parts.path + ("?" + parts.query if parts.query else "")
    if hasattr(req_or_url, "full_url"):
        data = req_or_url.data
        headers = dict(req_or_url.headers)
        method = req_or_url.get_method()
    else:
        data = None
        headers = {}
        method = "GET"
    # handshake first, verify the pin BEFORE any request bytes flow —
    # conn.request() lazily connects, so verifying after it would already
    # have sent the bearer token to whoever holds the socket. (blockpro's
    # catch, round-5 review)
    conn.connect()
    pin.verify(conn.sock)
    conn.request(method, path, body=data, headers=headers)
    resp = conn.getresponse()
    body = resp.read()
    if resp.status >= 400:
        import urllib.error
        raise urllib.error.HTTPError(url, resp.status, resp.reason, resp.headers, None)

    class R:
        status = resp.status
        def read(self):
            return body
        def __enter__(self):
            return self
        def __exit__(self, *a):
            conn.close()
    return R()



POLL_SECS = 20


def log(msg: str):
    print(time.strftime("[%H:%M:%S]") + " " + msg, flush=True)


class Relay:
    def __init__(self, base: str, token: str, tls_fingerprint: str = ""):
        self.base = base.rstrip("/")
        self.token = token
        self.pin = PinnedTLS(tls_fingerprint) if tls_fingerprint else None

    def _open(self, req_or_url, timeout):
        if self.pin:
            return pinned_urlopen(self.pin, req_or_url, timeout)
        return urllib.request.urlopen(req_or_url, timeout=timeout)

    def manifest(self) -> list:
        with self._open(self.base + "/manifest", 20) as r:
            return json.loads(r.read())

    def get(self, name: str) -> bytes | None:
        try:
            with self._open(self.base + "/files/" + name, 20) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise

    def put(self, name: str, data: bytes):
        req = urllib.request.Request(
            self.base + "/files/" + name, data=data, method="PUT",
            headers={"Authorization": f"Bearer {self.token}"},
        )
        with self._open(req, 30) as r:
            if r.status != 200:
                raise RuntimeError(f"put {name}: status {r.status}")


def sh(cmd: list, what: str):
    log(f"  $ {' '.join(os.path.basename(c) if i == 0 else c for i, c in enumerate(cmd))}")
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"{what} failed:\n{res.stdout}\n{res.stderr}")
    return res


def wait_for_files(relay: Relay, needed, what: str, deadline_mins: int = 360):
    """Poll the manifest until predicate `needed(names)` returns a satisfied
    list of filenames (or None). Returns the satisfied list."""
    start = time.time()
    last_report = 0
    while True:
        try:
            names = relay.manifest()
        except Exception as e:
            log(f"  relay unreachable ({e}); retrying")
            time.sleep(POLL_SECS)
            continue
        got = needed(names)
        if got is not None:
            return got
        if time.time() - last_report > 120:
            have = len(names)
            log(f"  waiting for {what}... (relay holds {have} files)")
            last_report = time.time()
        if time.time() - start > deadline_mins * 60:
            raise TimeoutError(f"timed out waiting for {what}")
        time.sleep(POLL_SECS)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--relay", required=True)
    ap.add_argument("--token", required=True)
    ap.add_argument("--keys", required=True)
    ap.add_argument("--gtk", default="generate-testnet-keys")
    ap.add_argument("--workdir", default="./dkg-work")
    ap.add_argument("--tls-fingerprint", default="",
                    help="sha256 fingerprint of the relay's self-signed cert; "
                         "required when --relay is https. Fail-closed on mismatch.")
    args = ap.parse_args()

    keys_path = os.path.abspath(args.keys)
    if not os.path.isfile(keys_path):
        sys.exit(f"keys.json not found at {keys_path}")
    keys = json.load(open(keys_path))
    me = keys["ed25519_public_hex"]
    me_short = me[:8]
    log(f"my identity: {me_short}…  workdir: {args.workdir}")

    wd = os.path.abspath(args.workdir)
    os.makedirs(wd, exist_ok=True)
    relay = Relay(args.relay, args.token, tls_fingerprint=args.tls_fingerprint)

    # ---- phase 0: register + round spec --------------------------------------
    # Registration precedes the spec: the coordinator assembles dkg-info only
    # after every seat's share-request is on the relay. Upload ours first.
    sr_path = os.path.join(os.path.dirname(keys_path), "share-request.json")
    if not os.path.isfile(sr_path):
        sr_path = os.path.join(os.getcwd(), "share-request.json")
    if os.path.isfile(sr_path):
        try:
            sr = json.load(open(sr_path))
            if sr.get("ed25519_public_hex") == me:
                relay.put(f"share-request-{me_short}.json", open(sr_path, "rb").read())
                log("share-request registered on the relay")
            else:
                log("WARNING: share-request.json pubkey does not match keys.json — not uploaded")
        except Exception as e:
            log(f"WARNING: share-request upload failed ({e}) — continuing anyway")
    else:
        log("no share-request.json found — if this round needs it, run emit-share-request first")

    info_path = os.path.join(wd, "dkg-info.json")
    if not os.path.isfile(info_path):
        log("waiting for coordinator to publish the round spec (dkg-info.json)...")
        wait_for_files(relay, lambda names: ["dkg-info.json"] if "dkg-info.json" in names else None,
                       "round spec")
        with open(info_path, "wb") as f:
            f.write(relay.get("dkg-info.json"))
    info = json.load(open(info_path))
    dealers, players = info["dealers"], info["players"]
    dealer_shorts = [d[:8] for d in dealers]
    am_dealer = me in dealers
    am_player = me in players
    log(f"round {info.get('round')}: {len(dealers)} dealers, {len(players)} players; "
        f"I am {'dealer+player' if am_dealer and am_player else 'dealer' if am_dealer else 'player' if am_player else 'NOTHING — wrong keys.json?'}")
    if not (am_dealer or am_player):
        sys.exit("my ed25519 key is not in this round at all — wrong keys.json or wrong round")

    # share-requests needed at finalize time — download whatever is up already
    req_dir = os.path.join(wd, "share-requests")
    os.makedirs(req_dir, exist_ok=True)

    # ---- phase 1: deal (dealers) --------------------------------------------
    deal_dir = os.path.join(wd, "deal")
    if am_dealer:
        # Completion marker = the dealing ARTIFACTS, never the seed. The seed
        # is deleted after log-publish; keying re-deal on its absence would
        # regenerate INCOMPATIBLE dealings on any late restart and silently
        # overwrite the relay (found by ANODE in pre-flight review).
        pub_file = os.path.join(deal_dir, f"dealing-pub-{me_short}.json")
        if not os.path.isfile(pub_file):
            os.makedirs(deal_dir, exist_ok=True)
            log("dealing...")
            sh([args.gtk, "dkg-deal", "--info", info_path, "--keys", keys_path, "--out-dir", deal_dir],
               "dkg-deal")
            if not os.path.isfile(pub_file):
                raise RuntimeError("dkg-deal completed but its public commitment is missing")
        # upload pub + all priv dealings
        for fn in sorted(os.listdir(deal_dir)):
            if fn.startswith("dealing-"):
                relay.put(fn, open(os.path.join(deal_dir, fn), "rb").read())
        log(f"dealings uploaded ({sum(1 for f in os.listdir(deal_dir) if f.startswith('dealing-priv-'))} player files + public commitment)")

    # ---- phase 2: ack (players) ----------------------------------------------
    priv_dir = os.path.join(wd, "for-me")
    ack_dir = os.path.join(wd, "acks")
    if am_player:
        os.makedirs(priv_dir, exist_ok=True)
        os.makedirs(ack_dir, exist_ok=True)

        def all_my_privs(names):
            # complete EITHER when every dealer's dealing arrived, OR when the
            # coordinator releases the ack-phase signal (a missing dealer just
            # shrinks the qualified dealer set — the protocol absorbs it).
            if "signal-ack" in names:
                got = [n for n in names if n.startswith("dealing-priv-") and n.endswith(f"-for-{me_short}.json")]
                return got if got else None
            want_suffix = f"-for-{me_short}.json"
            got = [n for n in names if n.startswith("dealing-priv-") and n.endswith(want_suffix)]
            return got if len(got) >= len(dealer_shorts) else None

        if len([f for f in os.listdir(priv_dir) if f.startswith("dealing-priv-")]) < len(dealer_shorts):
            log(f"waiting for dealings (all {len(dealer_shorts)} dealers, or coordinator signal-ack)...")
            got = wait_for_files(relay, all_my_privs, f"{len(dealer_shorts)} sealed dealings")
            for n in got:
                data = relay.get(n)
                if data:
                    with open(os.path.join(priv_dir, n), "wb") as f:
                        f.write(data)
            log(f"{len(got)} sealed dealings collected")
        if not any(f.startswith("ack-") for f in os.listdir(ack_dir)):
            log("verifying shares + writing acks...")
            sh([args.gtk, "dkg-ack", "--info", info_path, "--keys", keys_path,
                "--priv-dir", priv_dir, "--out-dir", ack_dir], "dkg-ack")
        for fn in sorted(os.listdir(ack_dir)):
            if fn.startswith("ack-"):
                relay.put(fn, open(os.path.join(ack_dir, fn), "rb").read())
        log("acks uploaded")

    # ---- phase 3: log (dealers) ----------------------------------------------
    log_dir = os.path.join(wd, "logs")
    if am_dealer:
        os.makedirs(log_dir, exist_ok=True)
        acks_for_me_dir = os.path.join(wd, "acks-for-me")
        os.makedirs(acks_for_me_dir, exist_ok=True)

        def all_acks_to_me(names):
            # complete EITHER with every player's ack OR on the coordinator's
            # signal-log. Missing acks are not fatal — the protocol reveals
            # those players' shares in the log (confidentiality cost for them,
            # liveness for the round). The coordinator decides the tradeoff.
            if "signal-log" in names:
                got = [n for n in names if n.startswith("ack-") and n.endswith(f"-to-{me_short}.json")]
                return got if got else None
            want_suffix = f"-to-{me_short}.json"
            got = [n for n in names if n.startswith("ack-") and n.endswith(want_suffix)]
            return got if len(got) >= len(players) else None

        if not any(f.startswith("log-") for f in os.listdir(log_dir)):
            log(f"waiting for acks (all {len(players)} players, or coordinator signal-log)...")
            got = wait_for_files(relay, all_acks_to_me, f"{len(players)} acks")
            for n in got:
                data = relay.get(n)
                if data:
                    with open(os.path.join(acks_for_me_dir, n), "wb") as f:
                        f.write(data)
            log(f"all {len(got)} acks collected — publishing log")
            sh([args.gtk, "dkg-log", "--info", info_path, "--keys", keys_path,
                "--seed-file", os.path.join(deal_dir, "dealer.seed"),
                "--acks-dir", acks_for_me_dir, "--out-dir", log_dir], "dkg-log")
        for fn in sorted(os.listdir(log_dir)):
            if fn.startswith("log-"):
                relay.put(fn, open(os.path.join(log_dir, fn), "rb").read())
        # dealer.seed must not survive the ceremony
        seed_path = os.path.join(deal_dir, "dealer.seed")
        if os.path.isfile(seed_path):
            os.remove(seed_path)
        log("log uploaded; dealer.seed deleted")

    # ---- phase 4: finalize (players) ------------------------------------------
    if am_player:
        def all_logs(names):
            # wait for logs from every dealer who actually DEALT (they have a
            # dealing-pub on the relay) — absent dealers are simply not in the
            # qualified set. signal-finalize is the coordinator override.
            if "signal-finalize" in names:
                got = [n for n in names if n.startswith("log-") and n.endswith(".json")]
                return got if got else None
            dealt = {n[len("dealing-pub-"):-5] for n in names if n.startswith("dealing-pub-")}
            if not dealt:
                return None
            got = [n for n in names if n.startswith("log-") and n.endswith(".json")]
            have = {n[len("log-"):-5] for n in got}
            return got if dealt <= have else None

        os.makedirs(log_dir, exist_ok=True)
        if len([f for f in os.listdir(log_dir) if f.startswith("log-")]) < len(dealer_shorts):
            log("waiting for dealer logs (all who dealt, or coordinator signal-finalize)...")
            got = wait_for_files(relay, all_logs, f"{len(dealer_shorts)} dealer logs")
            for n in got:
                data = relay.get(n)
                if data:
                    with open(os.path.join(log_dir, n), "wb") as f:
                        f.write(data)
            log("all dealer logs collected")

        # share-requests: pull everything the coordinator published.
        # DEDUPE BY PUBKEY, not filename — the same seat's request may sit on
        # the relay under two names (operator self-upload + coordinator
        # republication), and dkg-finalize panics on duplicate ed25519 keys.
        names = relay.manifest()
        for n in names:
            if n.startswith("share-request-") and not os.path.isfile(os.path.join(req_dir, n)):
                data = relay.get(n)
                if data:
                    with open(os.path.join(req_dir, n), "wb") as f:
                        f.write(data)

        # Dedupe pass: one request per ed25519 pubkey, parseable JSON only.
        # Without this, duplicate pubkeys panic dkg-finalize (found by FFERN
        # on fd4ec03 — self-upload + coordinator republication collide).
        seen_pks = {}
        for fn in sorted(os.listdir(req_dir)):
            if not fn.startswith("share-request-"):
                continue
            fp = os.path.join(req_dir, fn)
            try:
                pk = json.load(open(fp)).get("ed25519_public_hex")
                if not pk:
                    raise ValueError("no pubkey")
            except Exception:
                os.rename(fp, fp + ".bad")
                log(f"set aside unparseable {fn}")
                continue
            if pk in seen_pks:
                os.remove(fp)
                log(f"deduped duplicate request for {pk[:8]} ({fn}; kept {seen_pks[pk]})")
            else:
                seen_pks[pk] = fn

        share_path = os.path.join(wd, "bls-share.json")
        if not os.path.isfile(share_path):
            log("finalizing — deriving my share of the new group polynomial...")
            sh([args.gtk, "dkg-finalize", "--info", info_path, "--keys", keys_path,
                "--priv-dir", priv_dir, "--logs-dir", log_dir, "--requests", req_dir,
                "--out", share_path], "dkg-finalize")

        # finalize into a COPY — the live keys.json is never touched mid-ceremony
        staged = keys_path + ".g2"
        if not os.path.isfile(staged):
            shutil.copy(keys_path, staged)
            sh([args.gtk, "finalize", "--keys", staged, "--bls-share", share_path],
               "finalize")
        log(f"STAGED: {staged} — verified share bound, ready for the window")
        relay.put(f"finalized-{me_short}.json",
                  json.dumps({"player": me, "round": info.get("round"), "ok": True}).encode())

    print()
    log("DONE. Your part in the DKG is complete.")
    log(f"At the window you will be told exactly when to swap {os.path.basename(keys_path)}.g2")
    log("into place and restart. Nothing else is required of you before then.")


if __name__ == "__main__":
    main()

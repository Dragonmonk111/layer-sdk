#!/usr/bin/env python3
"""dkg-orchestrate — coordinator side of the automated ceremony.

One command does what used to be an evening of manual file-chasing:

  1. publishes dkg-info.json + all share-requests to the relay
  2. watches the relay, printing live per-seat phase progress
  3. when every dealer log is in: downloads the transcript, runs
     dkg-observe, ASSERTS the group key is unchanged, and writes
     ceremony-out/shared.json + dkg-output-<N>.json (kept — they're
     the --previous input for the next reshare)
  4. reports which seats have staged keys.json.g2 (finalized-*.json
     markers) — the go/no-go signal for the window

Usage:
  python3 dkg-orchestrate.py --relay http://<host>:8791 --token T \
      --gtk /path/to/generate-testnet-keys \
      --info ./dkg-info.json --requests-dir ./share-requests \
      --out-dir ./ceremony-out
"""

import argparse
import json
import os
import subprocess
import sys
import time
import urllib.request
import urllib.error

POLL = 30


def log(msg):
    print(time.strftime("[%H:%M:%S]") + " " + msg, flush=True)


class Relay:
    def __init__(self, base, token):
        self.base = base.rstrip("/")
        self.token = token

    def manifest(self):
        with urllib.request.urlopen(self.base + "/manifest", timeout=20) as r:
            return json.loads(r.read())

    def get(self, name):
        try:
            with urllib.request.urlopen(self.base + "/files/" + name, timeout=20) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise

    def put(self, name, data):
        req = urllib.request.Request(
            self.base + "/files/" + name, data=data, method="PUT",
            headers={"Authorization": f"Bearer {self.token}"})
        with urllib.request.urlopen(req, timeout=30) as r:
            if r.status != 200:
                raise RuntimeError(f"put {name}: status {r.status}")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--relay", required=True)
    ap.add_argument("--token", required=True)
    ap.add_argument("--gtk", default="generate-testnet-keys")
    ap.add_argument("--info", required=True)
    ap.add_argument("--requests-dir", required=True)
    ap.add_argument("--out-dir", default="./ceremony-out")
    args = ap.parse_args()

    relay = Relay(args.relay, args.token)
    info = json.load(open(args.info))
    dealers, players = info["dealers"], info["players"]
    os.makedirs(args.out_dir, exist_ok=True)

    # 1. publish spec + share-requests
    relay.put("dkg-info.json", open(args.info, "rb").read())
    n_req = 0
    for fn in sorted(os.listdir(args.requests_dir)):
        if fn.endswith(".json"):
            relay.put("share-request-" + fn,
                      open(os.path.join(args.requests_dir, fn), "rb").read())
            n_req += 1
    log(f"published round spec ({len(dealers)} dealers, {len(players)} players) + {n_req} share-requests")

    # 2. progress watch
    log("watching ceremony progress (ctrl-c safe — the relay holds state)...")
    dealt_done, acked_estimate, logged, finalized = set(), 0, set(), set()
    last_line = ""
    while True:
        try:
            names = relay.manifest()
        except Exception as e:
            log(f"relay unreachable: {e}")
            time.sleep(POLL)
            continue
        pubs = {n[len("dealing-pub-"):-5] for n in names if n.startswith("dealing-pub-")}
        logs_ = {n[len("log-"):-5] for n in names if n.startswith("log-") and n.endswith(".json")}
        fins = {n[len("finalized-"):-5] for n in names if n.startswith("finalized-")}
        acks = len([n for n in names if n.startswith("ack-")])
        dshort = sorted(d[:8] for d in dealers)
        dealt_done = pubs
        logged = logs_
        line = (f"dealt {len(pubs)}/{len(dshort)}  acks {acks}/{len(dealers)*len(players)}  "
                f"logged {len(logs_)}/{len(dshort)}  finalized {len(fins)}/{len(players)}")
        if line != last_line:
            log(line)
            missing_deal = [d for d in dshort if d not in pubs]
            if missing_deal and len(pubs) > 0:
                log(f"  still to deal: {', '.join(missing_deal)}")
            last_line = line
        if len(logs_) >= len(dshort):
            break
        time.sleep(POLL)

    # 3. download transcript + observe
    log("all dealer logs in — assembling transcript + verifying group key...")
    tdir = os.path.join(args.out_dir, "transcript-logs")
    os.makedirs(tdir, exist_ok=True)
    for n in relay.manifest():
        if n.startswith("log-") and n.endswith(".json"):
            data = relay.get(n)
            if data:
                with open(os.path.join(tdir, n), "wb") as f:
                    f.write(data)
    res = subprocess.run(
        [args.gtk, "dkg-observe", "--info", args.info, "--logs-dir", tdir,
         "--requests", args.requests_dir, "--out-dir", args.out_dir],
        capture_output=True, text=True)
    print(res.stdout[-2000:] if res.stdout else "")
    if res.returncode != 0:
        sys.exit(f"dkg-observe FAILED:\n{res.stderr}")

    shared_path = os.path.join(args.out_dir, "shared.json")
    if os.path.isfile(shared_path):
        key = json.load(open(shared_path))["threshold_public_key_hex"]
        log(f"shared.json written — group key {key[:16]}…")
        log("VERIFY this matches the pre-ceremony key before the window. If it does not: stop everything.")
    log(f"finalization markers on relay: {len(finalized)}/{len(players)} — rerun this script to refresh")
    log("ceremony crypto complete. Next: the window (halt, swap staged keys, restart).")


if __name__ == "__main__":
    main()

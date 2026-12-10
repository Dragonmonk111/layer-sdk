#!/usr/bin/env python3
"""mk-joiner-pack — the complete new-joiner package for a round-5 seat.

New joiners differ from re-sharing validators in exactly four ways
(hard-won, rule 7 + round-2 lessons):
  1. fresh key material — they receive shares, they don't re-share
  2. node.toml MUST ship with [state_sync] pre-armed — a fresh node
     without executed state cannot verify proposals, and state_sync
     only fires on NoStoredState, so it must be in the FIRST toml the
     seat ever boots. A seat that boots once without it must wipe
     stored state before retrying.
  3. donor gRPC ACL must whitelist the joiner's IP BEFORE the window
  4. the joiner does not hand-build config — this pack is generated

Usage:
  python3 mk-joiner-pack.py --shared shared.json --moniker thoth-fernn \
      --anchor-height <h> --anchor-digest <hex> \
      --joiner-ip <ip> --donors 51.195.201.74:9090 --out joiner-pack-thoth-fernn/

Outputs in the pack dir:
  node.toml            — complete, state_sync armed, peers for full roster
  JOINER-CHECKLIST.md  — the exact ordered steps for the operator
  DONOR-ACTIONS.md     — what the coordinator/donors must do (ufw commands)
"""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--shared", required=True)
    ap.add_argument("--moniker", required=True)
    ap.add_argument("--anchor-height", required=True)
    ap.add_argument("--anchor-digest", required=True)
    ap.add_argument("--joiner-ip", required=True)
    ap.add_argument("--donors",
                    default="51.195.201.74:9090,5.75.244.250:9090,"
                            "2.31.3.204:9090,57.129.103.229:9090",
                    help="comma-separated donor host:port list — default is "
                         "the round-4 donor mesh (ovh, anatoly, posthuman, vahana); "
                         "min_anchor_agree=2 with >=2 donors is the Byzantine gate")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    shared = json.load(open(args.shared))
    monikers = [v["moniker"] for v in shared["validators"]]
    if args.moniker not in monikers:
        sys.exit(f"{args.moniker!r} not in shared.json roster: {monikers}")

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    donors = [d.strip() for d in args.donors.split(",") if d.strip()]

    # node.toml via the canonical generator — never hand-rolled
    cmd = [sys.executable, str(HERE.parent / "mk-node-toml.py"),
           args.shared, args.moniker, args.anchor_height, args.anchor_digest,
           "--state-sync-donors", ",".join(donors)]
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit(f"mk-node-toml failed: {r.stderr}")
    (out / "node.toml").write_text(r.stdout, encoding="utf-8")

    me = next(v for v in shared["validators"] if v["moniker"] == args.moniker)
    n_peers = len(shared["validators"]) - 1

    (out / "JOINER-CHECKLIST.md").write_text(f"""# Joiner checklist — {args.moniker} (round 5)

You are a NEW JOINER: you receive shares in the ceremony; you do not
re-share. Your node.toml is generated for you — do not hand-edit it.

## Before the window (done by now)
- [x] keygen-share — your fresh keys.json (NEVER shared with anyone)
- [x] share-request posted to the group
- [x] mlkem-keygen done, mlkem-keys-pub.json posted (mlkem-keys.json SECRET)
- [x] node IP reported to coordinator for donor whitelist

## At window time (coordinated, ~20 minutes)
1. `dkg-seal.py open` with your keys.json + mlkem-keys.json against the
   published blob — recovers your personal write token
2. relaunch dkg-agent with the TLS endpoint + fingerprint + your token
   (exact command lands with the blob)
3. wait for `dkg-finalize` — your keys.json.g2 now holds your shares at
   validator_index {me['validator_index']}
4. when the coordinator calls cutover:
   - install this pack's node.toml as your config
   - keys.json.g2 becomes keys.json
   - FIRST boot must be with this exact node.toml — state_sync only
     fires on a fresh data dir. If you ever booted a stale config first,
     wipe the data dir before this boot.
5. your node syncs state from the donor(s): {', '.join(donors)}
   — expect a few minutes of catch-up before you start voting
6. confirm participation: `peer mesh` lines + your signature in certs

## Verification (yours to run)
- this node.toml has a [state_sync] block — check before first boot
- your validator_index in the file is {me['validator_index']}
- peers count: {n_peers} (every seat but you)
""", encoding="utf-8")

    ufw_lines = "\n".join(
        f"sudo ufw allow from {args.joiner_ip} to any port "
        f"{d.split(':')[-1]} proto tcp comment '{args.moniker} state-sync donor'"
        for d in donors)
    donor_hosts = {
        "51.195.201.74": "ovh-uk1 (coordinator-controlled — executes automatically)",
        "5.75.244.250": "anatoly-hetzner (EXTERNAL — operator must whitelist)",
        "2.31.3.204": "posthuman (EXTERNAL — operator must whitelist)",
        "57.129.103.229": "vahana (EXTERNAL — operator must whitelist)",
    }
    per_donor = "\n".join(
        f"- {d}: {donor_hosts.get(d.split(':')[0], 'unknown')}" for d in donors)
    (out / "DONOR-ACTIONS.md").write_text(f"""# Donor actions for {args.moniker} — BEFORE the window

Joiner IP: {args.joiner_ip}

{per_donor}

On each donor host the SAME ufw shape:

```
{ufw_lines}
```

Verify after adding:
```
sudo ufw status | grep {args.joiner_ip}
```

Coordinator-controlled donors are whitelisted automatically when the
joiner's IP lands. EXTERNAL donors are asked in the group message with
the exact one-line command — this is the one piece of round-5 homework
for anatoly/posthuman/vahana, and it is tiny.

Post-cutover verification (donor side): watch for the joiner's gRPC
session during its state sync. Absence of a connection 5 minutes after
the joiner's first boot = firewall/path problem, not consensus.
""", encoding="utf-8")

    print(f"joiner pack -> {out}")
    print(f"  node.toml: validator_index {me['validator_index']}, "
          f"{n_peers} peers, state_sync donors {donors}")
    print(f"  JOINER-CHECKLIST.md + DONOR-ACTIONS.md")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""window-r5.py — round-5 cutover coordinator, one command at halt time.

Sequence (run AFTER all seats confirm stopped):
  1. reads last-executed tips from ovh + home-vb over ssh
  2. verifies height/digest agreement (divergence = STOP)
  3. generates all 12 node.tomls into ceremony-r5/window-tomls/
  4. prints the exact publish + fernn-pack steps

Usage: python3 window-r5.py   (interactive — prints anchor before any writes)
"""
import json
import re
import subprocess
import sys
import os

RELAY_SSH = ["ssh", "-o", "BatchMode=yes", "-i", os.path.expanduser("~/.ssh/ovh_g1"),
             "ubuntu@51.195.201.74"]
VB_SSH = ["ssh", "-o", "BatchMode=yes", "-p", "2222", "dragonmonk111@127.0.0.1"]
HERE = os.path.dirname(os.path.abspath(__file__))
SHARED = os.path.join(HERE, "..", "ceremony-r5", "shared.json")

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
TIP_RE = re.compile(r"height=(\d+)[^\n]*?digest=([0-9a-f]{16,})")


def sh(cmd, timeout=40):
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    return r.stdout + r.stderr


def tip_from(host_cmd, remote_cmd):
    out = sh(host_cmd + [remote_cmd])
    # slay3rd logs carry ANSI color codes around field names/values —
    # strip before matching or 'height=14025590' never appears contiguously
    out = ANSI_RE.sub("", out)
    ms = TIP_RE.findall(out)
    if not ms:
        return None, None
    return int(ms[-1][0]), ms[-1][1]


def main():
    print("== window-r5: reading executed tips ==")
    tips = {}
    # pull raw log tails — ANSI stripping + parsing happens client-side
    h, d = tip_from(RELAY_SSH, "journalctl -u junoclaw-g1 --no-pager -n 400 2>/dev/null | tail -200")
    if h:
        tips["ovh-uk1"] = (h, d)
        print(f"  ovh-uk1: height={h} digest={d[:16]}")
    else:
        print("  ovh-uk1: NO TIP READ — check ssh/log path")
    h, d = tip_from(VB_SSH, "tail -c 300000 /mnt/extdrive/junoclaw-node/slay3rd.log")
    if h:
        tips["home-vb"] = (h, d)
        print(f"  home-vb: height={h} digest={d[:16]}")
    else:
        print("  home-vb: NO TIP READ — check ssh/log path")
    if len(tips) < 2:
        print("ERROR: need both coordinator tips — aborting")
        sys.exit(1)

    top = max(t[0] for t in tips.values())
    digests_at_top = {t[1] for t in tips.values() if t[0] == top}
    if len(digests_at_top) != 1:
        print(f"DIVERGENCE at height {top}: {digests_at_top} — STOP, investigate")
        sys.exit(1)
    anchor_h, anchor_d = top, digests_at_top.pop()
    print(f"  ANCHOR CANDIDATE: height={anchor_h} digest={anchor_d}")
    print("  cross-check against external seats' reported tips in the group")
    print("  BEFORE confirming. a majority-agreeing higher tip wins.")
    ok = input("  confirm anchor [y/N]: ").strip().lower()
    if ok != "y":
        print("aborted — nothing written")
        sys.exit(1)

    shared = json.load(open(SHARED))
    print(f"\n== generating {len(shared['validators'])} node.tomls ==")
    outdir = os.path.join(HERE, "..", "ceremony-r5", "window-tomls")
    os.makedirs(outdir, exist_ok=True)
    for v in shared["validators"]:
        mon = v["moniker"]
        r = subprocess.run([sys.executable, os.path.join(HERE, "..", "mk-node-toml.py"),
                            SHARED, mon, str(anchor_h), anchor_d],
                           capture_output=True, text=True)
        if r.returncode != 0:
            print(f"  {mon}: FAILED {r.stderr[:120]}")
            continue
        safe = re.sub(r"[^A-Za-z0-9_.-]+", "_", mon)
        fn = os.path.join(outdir, f"node-toml-{safe}.toml")
        with open(fn, "w", newline="\n") as f:
            f.write(r.stdout)
        print(f"  idx{v['validator_index']:2d} {mon}: written")

    with open(os.path.join(outdir, "anchor.env"), "w") as f:
        f.write(f"ANCHOR_HEIGHT={anchor_h}\nANCHOR_DIGEST={anchor_d}\n")
    print("\n== next manual steps ==")
    print("1. inspect one generated toml (peers count 11, correct idx, anchor)")
    print("2. publish window-tomls/* to relay + anchor in group message")
    print("3. fernn joiner pack: mk-joiner-pack.py with the same anchor")
    print("4. coordinator seats: apply tomls + keys.json.g2 on ovh/home-vb")


if __name__ == "__main__":
    main()

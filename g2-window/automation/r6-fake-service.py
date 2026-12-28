#!/usr/bin/env python3
"""r6-fake-service.py — local process/service simulator for cutover rehearsal.

This is not a validator and never touches chain state. It provides just enough
of the process-control surface for r6-cutover-agent.py to exercise its real
ordering, checkpoint, file-mutation, and boot-evidence logic on any host:

  * start/stop maintain a per-pattern state file under a test state dir;
  * the pgrep subcommand mimics `pgrep -f` against those state files;
  * start optionally appends the exact clean-boot log needle the cutover agent
    requires (`consensus initialized current_view=1`).

All paths are operator-supplied test paths. No recursive deletion is used.
"""

import argparse
import hashlib
import json
import os
import sys
import tempfile
from datetime import datetime, timezone


def utcnow():
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def atomic_write(path, data):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=".tmp-", dir=os.path.dirname(os.path.abspath(path)))
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
        os.replace(tmp, path)
    finally:
        try:
            if os.path.exists(tmp):
                os.unlink(tmp)
        except OSError:
            pass


def state_path(state_dir, pattern):
    return os.path.join(state_dir, hashlib.sha256(pattern.encode()).hexdigest() + ".running")


def read_state(path):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception:
        return {}


def cmd_start(args):
    os.makedirs(args.state_dir, exist_ok=True)
    obj = {
        "type": "r6-fake-service-state",
        "pattern": args.pattern,
        "command": f"fake-slay3rd {args.pattern}",
        "fake_pid": int(args.fake_pid),
        "started_at": utcnow(),
    }
    atomic_write(state_path(args.state_dir, args.pattern),
                 json.dumps(obj, sort_keys=True).encode() + b"\n")
    if args.boot_log:
        os.makedirs(os.path.dirname(os.path.abspath(args.boot_log)), exist_ok=True)
        with open(args.boot_log, "a", encoding="utf-8") as f:
            f.write(f"{utcnow()} INFO slay3rd::consensus consensus initialized current_view=1 fake_node=true pattern={args.pattern}\n")
    print(f"fake service started: {args.pattern}")


def cmd_stop(args):
    path = state_path(args.state_dir, args.pattern)
    if os.path.exists(path):
        os.unlink(path)
    print(f"fake service stopped: {args.pattern}")


def cmd_pgrep(args):
    matches = []
    if os.path.isdir(args.state_dir):
        for fn in sorted(os.listdir(args.state_dir)):
            if not fn.endswith(".running"):
                continue
            obj = read_state(os.path.join(args.state_dir, fn))
            haystack = str(obj.get("command", ""))
            if args.pattern in haystack:
                matches.append(str(obj.get("fake_pid") or "4242"))
    for pid in matches:
        print(pid)
    return 0 if matches else 1


def build_parser():
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)

    def common(p):
        p.add_argument("--state-dir", required=True)
        p.add_argument("--pattern", required=True)

    p = sub.add_parser("start")
    common(p)
    p.add_argument("--boot-log")
    p.add_argument("--fake-pid", type=int, default=4242)
    p.set_defaults(fn=lambda a: (cmd_start(a), 0)[1])

    p = sub.add_parser("stop")
    common(p)
    p.set_defaults(fn=lambda a: (cmd_stop(a), 0)[1])

    p = sub.add_parser("pgrep")
    p.add_argument("--state-dir", required=True)
    p.add_argument("-f", dest="pattern", required=True)
    p.set_defaults(fn=cmd_pgrep)
    return ap


def main():
    args = build_parser().parse_args()
    return int(args.fn(args))


if __name__ == "__main__":
    sys.exit(main())

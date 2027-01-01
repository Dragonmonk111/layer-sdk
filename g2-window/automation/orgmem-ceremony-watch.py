#!/usr/bin/env python3
"""
orgmem-ceremony-watch.py — the ceremony-to-organism bridge.

Watches an r6 agent's state journal (r6-state.json / r6-cutover-state.json)
— files the agents already atomically write as their state-of-record —
and emits typed organizational-memory events (t=ceremony) to the relay
on every phase transition. The Ceremonies view in the human window
renders them live.

Design discipline:
  * ZERO surgery to the rehearsal-proven agents. This watcher is a
    separate process; if it crashes, the ceremony is unaffected.
  * Emission is best-effort: relay unreachable, key absent — the watcher
    logs and continues. The ceremony never waits for the memory.
  * Doubles as the presence emitter during a ceremony: each emit carries
    seat/seat-name tags, so the organism view shows the seat's current
    act ("in ceremony R7, phase DEAL") alongside the ceremony stream.

Usage:
  python3 orgmem-ceremony-watch.py \
    --state /path/to/r6-state.json --ceremony R7 \
    --seat idx4 --seat-name home-vb \
    --channel 810d3c45-acb5-44f8-9155-8bc94b3a12b3 \
    --key-file /opt/buzz/state/ops-bot.sec \
    [--relay ws://127.0.0.1:7070] [--interval 5] [--dry-run]

  --key-file may be omitted or missing: the watcher then runs in
  dry-run mode automatically (logs what it would emit). This is the
  correct default for seats without an npub configured yet.
"""

import argparse
import json
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
try:
    import orgmem
except ImportError:
    print("orgmem.py must be importable (same directory) — aborting", flush=True)
    sys.exit(1)

def log(msg):
    print(f"[ceremony-watch {time.strftime('%H:%M:%S')}] {msg}", flush=True)

def load_key(path):
    if not path or not os.path.isfile(path):
        return None
    raw = open(path).read().strip()
    hexchars = "".join(c for c in raw if c in "0123456789abcdefABCDEF").lower()
    return hexchars if len(hexchars) == 64 else None

def read_state(path):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception:
        return None

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--state", required=True)
    ap.add_argument("--ceremony", required=True)
    ap.add_argument("--seat", default="")
    ap.add_argument("--seat-name", default="")
    ap.add_argument("--channel", required=True)
    ap.add_argument("--key-file", default="")
    ap.add_argument("--relay", default="ws://127.0.0.1:7070")
    ap.add_argument("--interval", type=float, default=5.0)
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--once", action="store_true", help="emit current state once and exit (testing)")
    args = ap.parse_args()

    key = load_key(args.key_file)
    dry = args.dry_run or not key
    if dry:
        log("DRY-RUN mode — events logged, not published" + ("" if key else " (no usable key)"))

    log(f"watching {args.state} for ceremony {args.ceremony}")
    last_phase = None
    last_sig_state = None

    while True:
        st = read_state(args.state)
        if st is None:
            if last_sig_state != "absent":
                log("state file not readable yet — waiting")
                last_sig_state = "absent"
            time.sleep(args.interval)
            continue

        phase = st.get("phase", "UNKNOWN")
        seq = st.get("heartbeat_seq", st.get("seq", "?"))
        if phase != last_phase:
            detail = f"seat {args.seat_name or args.seat} phase transition"
            if phase in ("COMPLETE", "STARTED_CLEAN"):
                detail = "seat complete — evidence in journal"
            elif phase in ("ABORTED", "CHECKPOINT_SAFE_TIMEOUT"):
                detail = f"seat stopped: {phase} — journal preserved for resume"
            payload_detail = f"{detail} · seq {seq}"
            if dry:
                log(f"[would emit] ceremony {args.ceremony} phase={phase}")
            else:
                try:
                    ok, msg = orgmem.ceremony(
                        key, args.relay, args.channel,
                        args.ceremony, phase, payload_detail,
                        seat=args.seat or None)
                    log(f"emitted phase={phase}: {'ok' if ok else 'REJECTED: ' + msg[:80]}")
                except Exception as e:
                    log(f"emit failed (ceremony unaffected): {str(e)[:80]}")
            last_phase = phase

            # terminal phases: final emission made, the watcher's job is done
            if phase in ("COMPLETE", "STARTED_CLEAN", "ABORTED") and not args.once:
                log(f"terminal phase {phase} — watcher exiting")
                return

        if args.once:
            return
        time.sleep(args.interval)

if __name__ == "__main__":
    main()

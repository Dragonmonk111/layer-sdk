#!/bin/bash
# r6-late-dealer-test.sh — rung 3: late/absent dealer handling, two variants.
#
#   Variant A (EXPECT=abort,    DEALERS=8):  zero-redundancy roster — previous
#     threshold IS 8, so one absent dealer makes the reshare cryptographically
#     impossible. The coordinator must publish signal-abort once the close
#     deadline passes, NOT hang forever and NOT close into an impossible reshare.
#   Variant B (EXPECT=finalize, DEALERS=11): redundant roster — 10 present
#     dealers still exceed the floor of 8, so the ceremony must finalize 12/12
#     with the absent dealer excluded by policy.
#
# CRYPTOGRAPHIC CONSTRAINT (confirmed by rehearsal, gtk UnknownDealer panic):
#   dealers must be INCUMBENT share-holders of the previous key — a reshare
#   dealer re-shares its existing share. New joiners are player-only recipients.
#   Therefore DEALERS must never exceed N_OLD (11), and true redundancy means
#   designating MORE incumbents than the cryptographic floor, never padding the
#   dealer cohort with joiners.
#
# Usage:
#   GTK=/path EXPECT=abort    DEALERS=8  bash r6-late-dealer-test.sh
#   GTK=/path EXPECT=finalize DEALERS=11 bash r6-late-dealer-test.sh
set -euo pipefail
cd "$(dirname "$0")"

N_OLD=11
N_NEW=12
DEALERS=${DEALERS:-8}
HOLD_BACK=${HOLD_BACK:-8}
EXPECT=${EXPECT:-abort}
CLOSE_DELAY_SECS=${CLOSE_DELAY_SECS:-150}
RELAY_PORT=${RELAY_PORT:-8892}
GTKX=${GTK:?real gtk path required}

WORK=$(mktemp -d /tmp/r6-latedealer.XXXXXXXX)
mkdir -p "$WORK/seats" "$WORK/relay-data" "$WORK/coord"
if [ "$DEALERS" -gt "$N_OLD" ]; then
  echo "REFUSING: DEALERS=$DEALERS exceeds incumbent count $N_OLD — reshare dealers must hold a share of the previous key" >&2
  exit 2
fi
echo "workspace: $WORK  (EXPECT=$EXPECT DEALERS=$DEALERS HOLD_BACK=$HOLD_BACK)"

echo "== [1] seat identities + genesis =="
for i in $(seq 1 $N_NEW); do
  "$GTKX" keygen-share --output-dir "$WORK/seats/seat$i" --name "seat$i" --p2p "10.0.0.$i:7001" >/dev/null
  chmod 600 "$WORK/seats/seat$i/keys.json"
done
mkdir -p "$WORK/genesis-reqs"
for i in $(seq 1 $N_OLD); do cp "$WORK/seats/seat$i/share-request.json" "$WORK/genesis-reqs/seat$i.json"; done
"$GTKX" assemble-genesis --input-dir "$WORK/genesis-reqs" --output-dir "$WORK/genesis-out" --chain-id rehearsal-late >/dev/null
python3 - "$WORK" "$GTKX" <<'PYEOF'
import json, os, subprocess, sys
work, gtk = sys.argv[1], sys.argv[2]
shares = []
for root, dirs, files in os.walk(os.path.join(work, "genesis-out")):
    if "bls-share.json" in files:
        shares.append(json.load(open(os.path.join(root, "bls-share.json"))))
for i in range(1, 12):
    kpath = os.path.join(work, f"seats/seat{i}/keys.json")
    keys = json.load(open(kpath))
    match = [s for s in shares if s.get("ed25519_public_hex") == keys.get("ed25519_public_hex")]
    assert len(match) == 1
    sp = os.path.join(work, f"seats/seat{i}/bls-share.json")
    json.dump(match[0], open(sp, "w"))
    subprocess.run([gtk, "finalize", "--keys", kpath, "--bls-share", sp], check=True, capture_output=True)
    os.chmod(kpath, 0o600)
print("  11 genesis shares finalized")
PYEOF
cp "$WORK/genesis-out/shared.json" "$WORK/coord/shared.json" 2>/dev/null || \
  find "$WORK/genesis-out" -name shared.json -exec cp {} "$WORK/coord/shared.json" \; -quit

echo "== [2] spec ($DEALERS dealers) =="
mkdir -p "$WORK/coord/g1-keys"
cp "$WORK/seats/seat1/keys.json" "$WORK/coord/g1-keys/seat1.json"
"$GTKX" dkg-synthesize-genesis-output \
  --keys "$WORK/coord/g1-keys/seat1.json" --shared "$WORK/coord/shared.json" \
  --verify-keys "$WORK/coord/g1-keys" --out "$WORK/coord/dkg-output-0.json" >/dev/null
mkdir -p "$WORK/coord/all-requests" "$WORK/coord/dealer-requests"
for i in $(seq 1 $N_NEW); do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/all-requests/seat$i.json"; done
for i in $(seq 1 $DEALERS); do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/dealer-requests/seat$i.json"; done
"$GTKX" dkg-info --requests "$WORK/coord/all-requests" \
  --chain-id rehearsal-late --round 1 \
  --dealers "$WORK/coord/dealer-requests" \
  --previous "$WORK/coord/dkg-output-0.json" \
  --out "$WORK/coord/dkg-info-r1.json" >/dev/null
SPEC_SHA=$(sha256sum "$WORK/coord/dkg-info-r1.json" | awk '{print $1}')

echo "== [3] relay + orchestrator config with close deadline =="
python3 - "$WORK" "$CLOSE_DELAY_SECS" <<'PYEOF'
import json, os, sys
from datetime import datetime, timezone, timedelta
work, delay = sys.argv[1], int(sys.argv[2])
lines = ["coord-rehearsal-token # seat=ops;role=coordinator"]
for i in range(1, 13):
    keys = json.load(open(os.path.join(work, f"seats/seat{i}/keys.json")))
    tok = f"seat{i}-rehearsal-token"
    lines.append(f"{tok} # seat={keys['ed25519_public_hex']};role=seat")
    with open(os.path.join(work, f"seats/seat{i}/relay-token"), "w") as f:
        f.write(tok + "\n")
    os.chmod(os.path.join(work, f"seats/seat{i}/relay-token"), 0o600)
with open(os.path.join(work, "relay-tokens"), "w") as f:
    f.write("\n".join(lines) + "\n")
with open(os.path.join(work, "coord-token"), "w") as f:
    f.write("coord-rehearsal-token\n")
os.chmod(os.path.join(work, "coord-token"), 0o600)
deadline = (datetime.now(timezone.utc) + timedelta(seconds=delay)).isoformat().replace("+00:00", "Z")
config = {
    "ack_close_after": deadline,
    "auto_abort_on_cryptographic_floor": True,
}
with open(os.path.join(work, "orch-config.json"), "w") as f:
    json.dump(config, f)
print(f"  ack_close_after deadline: {deadline}")
PYEOF
python3 r6-relay-server.py --dir "$WORK/relay-data" --bind 127.0.0.1 --port "$RELAY_PORT" \
  --token-file "$WORK/relay-tokens" --access-log "$WORK/relay-audit.jsonl" >"$WORK/relay.log" 2>&1 &
RELAY_PID=$!
sleep 1
curl -sf "http://127.0.0.1:$RELAY_PORT/health" >/dev/null

cleanup() { kill ${ORCH_PID:-} ${RELAY_PID:-} ${PIDS:-} ${LATE_PID:-} 2>/dev/null || true; }
trap cleanup EXIT

echo "== [4] coordinator + agents MINUS held-back seat$HOLD_BACK =="
python3 r6-orchestrate.py \
  --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
  --token-file "$WORK/coord-token" \
  --config "$WORK/orch-config.json" \
  --spec-path "$WORK/coord/dkg-info-r1.json" --spec-name dkg-info-r1.json \
  --share-requests-dir "$WORK/coord/all-requests" \
  --gtk "$GTKX" --workdir "$WORK/orchestrator-work" \
  --previous-output "$WORK/coord/dkg-output-0.json" \
  --publish-spec run >"$WORK/orchestrator.log" 2>&1 &
ORCH_PID=$!

PIDS=""
for i in $(seq 1 $N_NEW); do
  [ "$i" -eq "$HOLD_BACK" ] && continue
  python3 r6-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
    --token-file "$WORK/seats/seat$i/relay-token" \
    --keys "$WORK/seats/seat$i/keys.json" --gtk "$GTKX" \
    --workdir "$WORK/seats/seat$i/dkg-work" \
    --spec-name dkg-info-r1.json --require-spec-sha256 "$SPEC_SHA" \
    > "$WORK/seats/seat$i/agent.log" 2>&1 &
  PIDS="$PIDS $!"
done

if [ "$EXPECT" = "abort" ]; then
  echo "== [5abort] waiting for signal-abort (cryptographic floor enforcement) =="
  WT=0
  until [ -f "$WORK/relay-data/signal-abort" ] || [ $WT -gt 600 ]; do sleep 5; WT=$((WT+5)); done
  if [ ! -f "$WORK/relay-data/signal-abort" ]; then
    echo "TIMEOUT: no signal-abort after close deadline — coordinator hung, which is exactly the failure mode this test exists to catch" >&2
    tail -8 "$WORK/orchestrator.log" >&2 || true
    exit 1
  fi
  echo "  signal-abort published:"
  python3 -c "
import json
d = json.load(open('$WORK/relay-data/signal-abort'))
print('   reason:', str(d.get('reason'))[:160])
assert 'floor' in str(d.get('reason')).lower() or 'cryptographic' in str(d.get('reason')).lower(), 'abort reason should cite the cryptographic floor'
print('VARIANT A PASS — zero-redundancy absent dealer produces loud cryptographic-floor abort, not a hang, not a false close')
"
  exit 0
fi

echo "== [5] waiting for signal-ack (dealing close) =="
WT=0
until [ -f "$WORK/relay-data/signal-ack" ] || [ $WT -gt 600 ]; do sleep 5; WT=$((WT+5)); done
if [ ! -f "$WORK/relay-data/signal-ack" ]; then
  echo "TIMEOUT waiting for signal-ack" >&2
  tail -8 "$WORK/orchestrator.log" >&2 || true
  exit 1
fi
echo "  dealing phase closed; NOW booting late seat$HOLD_BACK"
python3 r6-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
  --token-file "$WORK/seats/seat$HOLD_BACK/relay-token" \
  --keys "$WORK/seats/seat$HOLD_BACK/keys.json" --gtk "$GTKX" \
  --workdir "$WORK/seats/seat$HOLD_BACK/dkg-work" \
  --spec-name dkg-info-r1.json --require-spec-sha256 "$SPEC_SHA" \
  > "$WORK/seats/seat$HOLD_BACK/agent.log" 2>&1 &
LATE_PID=$!

echo "== [6] waiting for canonical finalization =="
WT=0
until [ "$(find "$WORK/relay-data" -maxdepth 1 -name 'finalized-*.json' | wc -l)" -ge "$N_NEW" ] || [ $WT -gt 900 ]; do
  sleep 5; WT=$((WT+5))
done
FIN_COUNT=$(find "$WORK/relay-data" -maxdepth 1 -name 'finalized-*.json' | wc -l)
if [ "$FIN_COUNT" -lt "$N_NEW" ]; then
  echo "TIMEOUT: only $FIN_COUNT finalized markers" >&2
  tail -15 "$WORK/seats/seat$HOLD_BACK/agent.log" >&2 || true
  tail -8 "$WORK/orchestrator.log" >&2 || true
  exit 1
fi

echo "== [7] assertions =="
python3 - "$WORK" "$HOLD_BACK" <<'PYEOF'
import json, os, sys
work, late = sys.argv[1], int(sys.argv[2])
relay = os.path.join(work, "relay-data")
fps, sets, oks = set(), set(), 0
for fn in os.listdir(relay):
    if fn.startswith("finalized-"):
        d = json.load(open(os.path.join(relay, fn)))
        if d.get("ok"):
            oks += 1
            fps.add(d.get("sharing_fp16") or d.get("sharing_fingerprint"))
            sets.add(d.get("canonical_set_hash"))
assert oks == 12, f"finalized ok count {oks}"
assert len(sets) == 1, f"canonical sets diverge: {sets}"
print(f"  12/12 finalized, one canonical set, fps={sorted(fps)}")

sig = json.load(open(os.path.join(relay, "signal-ack")))
print(f"  signal-ack: qualified={len(sig.get('qualified_dealers') or [])} excluded={len(sig.get('excluded_dealers') or [])}")

crashed = []
for i in range(1, 13):
    lg = os.path.join(work, f"seats/seat{i}/agent.log")
    if os.path.exists(lg):
        txt = open(lg, errors="replace").read()
        if "Traceback" in txt and "SystemExit" not in txt:
            crashed.append(i)
print(f"  seats with unexpected tracebacks: {crashed if crashed else 'none'}")
if crashed:
    raise SystemExit("VARIANT B FAIL — seat crashes")
print("VARIANT B PASS — redundant roster finalizes with late dealer excluded by policy")
PYEOF

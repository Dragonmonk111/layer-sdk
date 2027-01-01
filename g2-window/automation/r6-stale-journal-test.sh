#!/bin/bash
# r6-stale-journal-test.sh — rung 4: an agent whose checkpointed workdir belongs
# to round N must REFUSE to boot against a round N+1 spec (no cross-round reuse
# of secret/dealing state). Negative test: expects the exact RuntimeError refusal.
set -euo pipefail
cd "$(dirname "$0")"

GTKX=${GTK:?real gtk path required}
RELAY_PORT=${RELAY_PORT:-8893}
WORK=$(mktemp -d /tmp/r6-stalejournal.XXXXXXXX)
mkdir -p "$WORK/seats" "$WORK/coord" "$WORK/relay-data"
echo "workspace: $WORK"

echo "== [1] minimal cohort + genesis + round-1 spec =="
for i in 1 2 3 4; do
  "$GTKX" keygen-share --output-dir "$WORK/seats/seat$i" --name "seat$i" --p2p "10.0.0.$i:7001" >/dev/null
  chmod 600 "$WORK/seats/seat$i/keys.json"
done
mkdir -p "$WORK/genesis-reqs"
for i in 1 2 3 4; do cp "$WORK/seats/seat$i/share-request.json" "$WORK/genesis-reqs/seat$i.json"; done
"$GTKX" assemble-genesis --input-dir "$WORK/genesis-reqs" --output-dir "$WORK/genesis-out" --chain-id rehearsal-stale >/dev/null
python3 - "$WORK" "$GTKX" <<'PYINNER'
import json, os, subprocess, sys
work, gtk = sys.argv[1], sys.argv[2]
shares = []
for root, dirs, files in os.walk(os.path.join(work, "genesis-out")):
    if "bls-share.json" in files:
        shares.append(json.load(open(os.path.join(root, "bls-share.json"))))
for i in range(1, 5):
    kpath = os.path.join(work, f"seats/seat{i}/keys.json")
    keys = json.load(open(kpath))
    match = [s for s in shares if s.get("ed25519_public_hex") == keys.get("ed25519_public_hex")]
    assert len(match) == 1, f"seat{i} share match {len(match)}"
    sp = os.path.join(work, f"seats/seat{i}/bls-share.json")
    json.dump(match[0], open(sp, "w"))
    subprocess.run([gtk, "finalize", "--keys", kpath, "--bls-share", sp], check=True, capture_output=True)
print("  4 genesis keys finalized")
PYINNER
cp "$WORK/genesis-out/shared.json" "$WORK/coord/shared.json" 2>/dev/null || \
  find "$WORK/genesis-out" -name shared.json -exec cp {} "$WORK/coord/shared.json" \; -quit
mkdir -p "$WORK/coord/g1-keys"
cp "$WORK/seats/seat1/keys.json" "$WORK/coord/g1-keys/seat1.json"
"$GTKX" dkg-synthesize-genesis-output \
  --keys "$WORK/coord/g1-keys/seat1.json" --shared "$WORK/coord/shared.json" \
  --verify-keys "$WORK/coord/g1-keys" --out "$WORK/coord/dkg-output-0.json" >/dev/null 2>&1 || true
if [ ! -f "$WORK/coord/dkg-output-0.json" ]; then
  echo "FATAL: no previous output synthesis — cannot build spec" >&2; exit 1
fi
mkdir -p "$WORK/coord/all-requests" "$WORK/coord/dealer-requests"
for i in 1 2 3 4; do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/all-requests/seat$i.json"; done
for i in 1 2 3; do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/dealer-requests/seat$i.json"; done
"$GTKX" dkg-info --requests "$WORK/coord/all-requests" \
  --chain-id rehearsal-stale --round 1 \
  --dealers "$WORK/coord/dealer-requests" \
  --previous "$WORK/coord/dkg-output-0.json" \
  --out "$WORK/coord/dkg-info-r1.json" >/dev/null

echo "== [2] doctor the spec to round 2 + start relay =="
python3 - "$WORK" <<'PYEOF'
import json, sys, os
work = sys.argv[1]
spec = json.load(open(os.path.join(work, "coord/dkg-info-r1.json")))
spec["round"] = 2
out = os.path.join(work, "relay-data", "dkg-info-r2.json")
json.dump(spec, open(out, "w"))
keys = json.load(open(os.path.join(work, "seats/seat1/keys.json")))
tok = "seat1-stale-test-token"
with open(os.path.join(work, "relay-tokens"), "w") as f:
    f.write("coord-stale-test-token # seat=ops;role=coordinator\n")
    f.write(f"{tok} # seat={keys['ed25519_public_hex']};role=seat\n")
with open(os.path.join(work, "seat1-token"), "w") as f:
    f.write(tok + "\n")
os.chmod(os.path.join(work, "seat1-token"), 0o600)
print("  doctored round-2 spec seeded into relay-data")
PYEOF
SPEC_SHA=$(sha256sum "$WORK/relay-data/dkg-info-r2.json" | awk '{print $1}')
python3 r6-relay-server.py --dir "$WORK/relay-data" --bind 127.0.0.1 --port "$RELAY_PORT" \
  --token-file "$WORK/relay-tokens" >"$WORK/relay.log" 2>&1 &
RELAY_PID=$!
sleep 1
cleanup() { kill ${RELAY_PID:-} 2>/dev/null || true; }
trap cleanup EXIT
curl -sf "http://127.0.0.1:$RELAY_PORT/health" >/dev/null

echo "== [3] plant round-1 checkpoint in seat1 workdir =="
WD="$WORK/seats/seat1/dkg-work"
mkdir -p "$WD"
python3 - "$WD" <<'PYEOF'
import json, sys, os
wd = sys.argv[1]
state = {
    "agent": "r6-agent-test",
    "phase": "COLLECT_DEALINGS",
    "round": 1,
    "spec_name": "dkg-info-r1.json",
    "spec_sha256": "00" * 32,
    "created_at": "2026-01-01T00:00:00Z",
    "updated_at": "2026-01-01T00:00:00Z",
    "heartbeat_seq": 4,
}
json.dump(state, open(os.path.join(wd, "r6-state.json"), "w"), indent=1)
print("  stale checkpoint planted: round=1")
PYEOF

echo "== [4] boot agent against round-2 spec — must REFUSE =="
set +e
timeout 60 python3 r6-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
  --token-file "$WORK/seat1-token" \
  --keys "$WORK/seats/seat1/keys.json" --gtk "$GTKX" \
  --workdir "$WD" \
  --spec-name dkg-info-r2.json --require-spec-sha256 "$SPEC_SHA" \
  > "$WORK/stale-boot.log" 2>&1
RC=$?
set -e

echo "  agent exit code: $RC"
if grep -q "use a fresh workdir rather than reusing secret/dealing state across rounds" "$WORK/stale-boot.log"; then
  echo "STALE-JOURNAL TEST PASS — exact round-mismatch refusal fired before any ceremony action"
  exit 0
fi
echo "--- agent output ---"
tail -15 "$WORK/stale-boot.log"
echo "STALE-JOURNAL TEST FAIL — refusal did not fire as designed" >&2
exit 1

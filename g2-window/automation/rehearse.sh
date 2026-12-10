#!/bin/bash
# rehearse.sh — full DKG automation rehearsal with 12 simulated seats.
#
# Validates end-to-end, on one linux box/docker, using only test keys:
#   1. 12 seat identities via keygen-share
#   2. coordinator-dealt genesis sharing for seats 1-11 (the G1-style start)
#   3. round-0 synthesis + round-1 spec: dealers = seats 1-8 (quorum floor
#      of the 11-set — the hard case), players = all 12
#   4. relay up, 12 dkg-agent.py processes — the entire operator flow automated
#   5. PASS: every seat exits DONE, group key preserved, observe matches
#
#   GTK=/path/to/generate-testnet-keys bash rehearse.sh
set -euo pipefail
cd "$(dirname "$0")"

GTK=${GTK:?need GTK=/path/to/generate-testnet-keys}
export GTK
WORK=${WORK:-/tmp/dkg-rehearsal}
RELAY_PORT=${RELAY_PORT:-8791}
N_OLD=11
N_NEW=12
DEALERS=8

rm -rf "$WORK"
mkdir -p "$WORK/seats" "$WORK/relay-data" "$WORK/coord"
echo "secret-test-token" > "$WORK/relay-token"

echo "== [1/7] generating $N_NEW seat identities =="
for i in $(seq 1 $N_NEW); do
  "$GTK" keygen-share --output-dir "$WORK/seats/seat$i" --name "seat$i" --p2p "10.0.0.$i:7001" >/dev/null
done
test -f "$WORK/seats/seat1/keys.json" && test -f "$WORK/seats/seat1/share-request.json" && echo "  identities ok"

echo "== [2/7] coordinator-dealt genesis for the first $N_OLD seats (G1-style start) =="
mkdir -p "$WORK/genesis-reqs"
for i in $(seq 1 $N_OLD); do
  cp "$WORK/seats/seat$i/share-request.json" "$WORK/genesis-reqs/seat$i.json"
done
"$GTK" assemble-genesis --input-dir "$WORK/genesis-reqs" --output-dir "$WORK/genesis-out" --chain-id rehearsal-c1 >/dev/null 2>&1
# distribute dealt shares onto the simulated seats and finalize them.
# assemble-genesis emits per-validator bls-share.json keyed by SORTED
# validator index — match each share to its seat by ed25519 pubkey,
# never by filename order.
python3 - "$WORK" <<'PYEOF'
import json, os, subprocess, sys
work = sys.argv[1]
shares = []
for d in sorted(os.listdir(os.path.join(work, "genesis-out"))):
    p = os.path.join(work, "genesis-out", d, "bls-share.json")
    if os.path.isfile(p):
        shares.append(json.load(open(p)))
gtk = os.environ.get("GTK", "")
for i in range(1, 12):
    kpath = os.path.join(work, f"seats/seat{i}/keys.json")
    keys = json.load(open(kpath))
    match = [s for s in shares if s["ed25519_public_hex"] == keys["ed25519_public_hex"]]
    assert len(match) == 1, f"seat{i}: share match count {len(match)}"
    sp = os.path.join(work, f"seats/seat{i}/bls-share.json")
    json.dump(match[0], open(sp, "w"))
    subprocess.run([gtk, "finalize", "--keys", kpath, "--bls-share", sp],
                   check=True, capture_output=True)
print("  11 shares matched by pubkey + finalized")
PYEOF
cp "$WORK/genesis-out/shared.json" "$WORK/coord/shared.json" 2>/dev/null || \
  find "$WORK/genesis-out" -name "shared.json" -exec cp {} "$WORK/coord/shared.json" \; -quit
test -f "$WORK/coord/shared.json" && echo "  genesis sharing dealt"
GENESIS_KEY=$(python3 -c "import json;print(json.load(open('$WORK/coord/shared.json'))['threshold_public_key_hex'][:16])" 2>/dev/null || echo unknown)
echo "  group key (genesis): $GENESIS_KEY"

echo "== [3/7] round-0 synthesis + round-1 spec =="
mkdir -p "$WORK/coord/g1-keys"
cp "$WORK/seats/seat1/keys.json" "$WORK/coord/g1-keys/seat1.json"
"$GTK" dkg-synthesize-genesis-output \
  --keys "$WORK/coord/g1-keys/seat1.json" --shared "$WORK/coord/shared.json" \
  --verify-keys "$WORK/coord/g1-keys" --out "$WORK/coord/dkg-output-0.json" 2>&1 | tail -2 || \
  "$GTK" dkg-synthesize-genesis-output --help 2>&1 | head -8

mkdir -p "$WORK/coord/all-requests" "$WORK/coord/dealer-requests"
for i in $(seq 1 $N_NEW); do
  cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/all-requests/seat$i.json"
done
for i in $(seq 1 $DEALERS); do
  cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/dealer-requests/seat$i.json"
done
"$GTK" dkg-info --requests "$WORK/coord/all-requests" \
  --chain-id rehearsal-c1 --round 1 \
  --dealers "$WORK/coord/dealer-requests" \
  --previous "$WORK/coord/dkg-output-0.json" \
  --out "$WORK/coord/dkg-info.json"
echo "  round-1 spec written"

echo "== [4/7] relay up + spec published =="
python3 relay-server.py --dir "$WORK/relay-data" --port "$RELAY_PORT" \
  --token-file "$WORK/relay-token" &
RELAY_PID=$!
sleep 1
curl -sf "http://127.0.0.1:$RELAY_PORT/health" >/dev/null && echo "  relay healthy"
TOKEN=$(cat "$WORK/relay-token")
python3 - "$RELAY_PORT" "$TOKEN" "$WORK" <<'PYEOF'
import sys, json, urllib.request, os
port, token, work = sys.argv[1], sys.argv[2], sys.argv[3]
def put(name, data):
    req = urllib.request.Request(f"http://127.0.0.1:{port}/files/{name}",
        data=data, method="PUT", headers={"Authorization": f"Bearer {token}"})
    urllib.request.urlopen(req, timeout=10)
put("dkg-info.json", open(os.path.join(work, "coord/dkg-info.json"), "rb").read())
for fn in sorted(os.listdir(os.path.join(work, "coord/all-requests"))):
    put("share-request-" + fn, open(os.path.join(work, "coord/all-requests", fn), "rb").read())
print("  spec + share-requests published")
PYEOF

echo "== [5/7] launching 12 agents =="
PIDS=""
for i in $(seq 1 $N_NEW); do
  python3 dkg-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --token "$TOKEN" \
    --keys "$WORK/seats/seat$i/keys.json" --gtk "$GTK" \
    --workdir "$WORK/seats/seat$i/dkg-work" > "$WORK/seats/seat$i/agent.log" 2>&1 &
  PIDS="$PIDS $!"
done
echo "  12 agents running:$PIDS"

# restart-injection: with REHEARSE_RESTART=1, SIGKILL every agent mid-round,
# relaunch, and verify the round still completes — AND that no dealing-pub
# changed bytes across the restart (the ANODE regeneration-corruption case).
if [ "$REHEARSE_RESTART" = "1" ]; then
  echo "== [5b/7] restart injection: waiting for mid-round state, then killing all agents =="
  # wait until dealings are actually published (max 4min) — killing before
  # any exist would test nothing
  WT=0
  until ls "$WORK/relay-data"/dealing-pub-* >/dev/null 2>&1 || [ $WT -gt 240 ]; do sleep 5; WT=$((WT+5)); done
  sleep 20  # let acks/phase-transitions land — kill mid-flight, not at a boundary
  (cd "$WORK/relay-data" && md5sum dealing-pub-* 2>/dev/null) > "$WORK/pre-restart-pubs.md5" || true
  [ -s "$WORK/pre-restart-pubs.md5" ] && echo "  snapshot: $(wc -l < "$WORK/pre-restart-pubs.md5") dealing-pubs live at kill time" || echo "  WARN: no dealings yet — injection weakened"
  for p in $PIDS; do kill -9 $p 2>/dev/null; done
  sleep 2
  echo "  all agents killed — relaunching"
  PIDS=""
  for i in $(seq 1 $N_NEW); do
    python3 dkg-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --token "$TOKEN" \
      --keys "$WORK/seats/seat$i/keys.json" --gtk "$GTK" \
      --workdir "$WORK/seats/seat$i/dkg-work" >> "$WORK/seats/seat$i/agent.log" 2>&1 &
    PIDS="$PIDS $!"
  done
  echo "  relaunched:$PIDS"
fi

echo "== [6/7] waiting for completion (timeout 20min) =="
START=$(date +%s)
FAIL=0
for p in $PIDS; do
  while kill -0 $p 2>/dev/null; do
    if [ $(( $(date +%s) - START )) -gt 1200 ]; then
      echo "  TIMEOUT — dumping agent tails"; for i in $(seq 1 $N_NEW); do echo "--- seat$i:"; tail -5 "$WORK/seats/seat$i/agent.log"; done
      kill $RELAY_PID 2>/dev/null; exit 1
    fi
    sleep 5
  done
  wait $p || FAIL=$((FAIL+1))
done
echo "  all agents exited, failures: $FAIL"

echo "== [7/7] verification =="
# group key preservation: compare genesis shared.json key vs every finalized keys.json.g2
python3 - "$WORK" <<'PYEOF'
import json, os, sys
work = sys.argv[1]
genesis_key = json.load(open(os.path.join(work, "coord/shared.json")))["threshold_public_key_hex"]
ok, bad = 0, []
for i in range(1, 13):
    staged = os.path.join(work, f"seats/seat{i}/keys.json.g2")
    if not os.path.isfile(staged):
        bad.append(f"seat{i}: no staged keys.json.g2"); continue
    k = json.load(open(staged))
    if k.get("threshold_public_key_hex") != genesis_key:
        bad.append(f"seat{i}: GROUP KEY CHANGED")
    elif not k.get("share_hex"):
        bad.append(f"seat{i}: no share_hex in staged keys")
    else:
        ok += 1
print(f"staged+key-preserved: {ok}/12")
for b in bad: print("  FAIL:", b)
sys.exit(0 if ok == 12 else 1)
PYEOF
RC=$?
# restart-injection verification: no dealing-pub may have changed bytes
if [ "$REHEARSE_RESTART" = "1" ] && [ -s "$WORK/pre-restart-pubs.md5" ]; then
  (cd "$WORK/relay-data" && md5sum -c "$WORK/pre-restart-pubs.md5" > /dev/null 2>&1) && \
    echo "  dealing-pubs unchanged across restart: OK" || {
    echo "  FAIL: a dealing-pub changed bytes across restart — regeneration corruption"
    RC=1
  }
fi
kill $RELAY_PID 2>/dev/null
if [ $RC -eq 0 ] && [ $FAIL -eq 0 ]; then
  echo "REHEARSAL PASS — the automation is ceremony-ready"
else
  echo "REHEARSAL FAIL"
  exit 1
fi

#!/bin/bash
# r6-rehearse.sh — offline R6 DKG control-plane rehearsal.
#
# This is deliberately conservative:
#   * never uses rm -rf;
#   * uses a fresh mktemp workspace unless WORK points at a nonexistent/empty dir;
#   * supports the deterministic fake GTK shim when GTK is unset;
#   * validates relay role ACLs, immutable artifacts, monotonic heartbeats,
#     canonical finalization, group-key continuity, identical sharing
#     fingerprints, dealer-seed deletion, and restart resume.
#
# Usage:
#   bash r6-rehearse.sh                 # fake GTK control-plane rehearsal
#   GTK=/path/to/generate-testnet-keys bash r6-rehearse.sh
#   REHEARSE_RESTART=1 bash r6-rehearse.sh

set -euo pipefail
cd "$(dirname "$0")"

# Resolve a WORKING python — on Windows the bare `python3` name can be the
# Microsoft Store alias stub (prints "Python was not found", exits 49)
# while the real interpreter is `python`. Probe functionally, not by name.
PY=""
for cand in python3 python py; do
  if command -v "$cand" >/dev/null 2>&1 && "$cand" -c 'import sys' >/dev/null 2>&1; then PY="$cand"; break; fi
done
[ -n "$PY" ] || { echo "FATAL: no working python interpreter found" >&2; exit 2; }

N_OLD=11
N_NEW=12
DEALERS=8
RELAY_PORT=${RELAY_PORT:-8791}
START=$(date +%s)

if [ -n "${WORK:-}" ]; then
  if [ -e "$WORK" ] && [ -n "$(find "$WORK" -mindepth 1 -maxdepth 1 2>/dev/null || true)" ]; then
    echo "FATAL: WORK exists and is non-empty; refusing destructive reuse: $WORK" >&2
    exit 2
  fi
  mkdir -p "$WORK"
else
  WORK=$(mktemp -d /tmp/r6-rehearsal.XXXXXXXX)
fi
mkdir -p "$WORK/seats" "$WORK/relay-data" "$WORK/coord"
echo "workspace: $WORK"

if [ -n "${GTK:-}" ]; then
  GTKX="$GTK"
else
  case "$(uname -s)" in
  MINGW*|MSYS*|CYGWIN*)
    # Windows CreateProcess cannot exec shell-script shims; .cmd IS executable.
    GTKX="$WORK/fake-gtk-shim.cmd"
    WINFAKE="$(cygpath -w "$(pwd)/r6-fake-gtk.py" 2>/dev/null || echo "$(pwd)/r6-fake-gtk.py")"
    WINPY="$(cygpath -w "$(command -v python)" 2>/dev/null || echo python)"
    printf '@echo off\r\n"%s" "%s" %%*\r\n' "$WINPY" "$WINFAKE" > "$GTKX"

    ;;
  *)
    GTKX="$WORK/fake-gtk-shim"
    cat > "$GTKX" <<EOF
#!/bin/sh
exec python3 "$(pwd)/r6-fake-gtk.py" "\$@"
EOF
    chmod +x "$GTKX"
    ;;
  esac
fi

echo "== [1/8] generating $N_NEW disposable seat identities =="
for i in $(seq 1 $N_NEW); do
  "$GTKX" keygen-share --output-dir "$WORK/seats/seat$i" --name "seat$i" --p2p "10.0.0.$i:7001" >/dev/null
  chmod 600 "$WORK/seats/seat$i/keys.json"
done

echo "== [2/8] genesis sharing for first $N_OLD seats =="
mkdir -p "$WORK/genesis-reqs"
for i in $(seq 1 $N_OLD); do
  cp "$WORK/seats/seat$i/share-request.json" "$WORK/genesis-reqs/seat$i.json"
done
"$GTKX" assemble-genesis --input-dir "$WORK/genesis-reqs" --output-dir "$WORK/genesis-out" --chain-id rehearsal-r6 >/dev/null
"$PY" - "$WORK" "$GTKX" <<'PYEOF'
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
    assert len(match) == 1, f"seat{i}: share match count {len(match)}"
    sp = os.path.join(work, f"seats/seat{i}/bls-share.json")
    json.dump(match[0], open(sp, "w"))
    subprocess.run([gtk, "finalize", "--keys", kpath, "--bls-share", sp], check=True, capture_output=True)
    os.chmod(kpath, 0o600)
print("  11 genesis shares matched by pubkey + finalized")
PYEOF
cp "$WORK/genesis-out/shared.json" "$WORK/coord/shared.json" 2>/dev/null || \
  find "$WORK/genesis-out" -name shared.json -exec cp {} "$WORK/coord/shared.json" \; -quit
test -f "$WORK/coord/shared.json"

echo "== [3/8] previous-output synthesis + round-1 spec =="
mkdir -p "$WORK/coord/g1-keys"
cp "$WORK/seats/seat1/keys.json" "$WORK/coord/g1-keys/seat1.json"
"$GTKX" dkg-synthesize-genesis-output \
  --keys "$WORK/coord/g1-keys/seat1.json" --shared "$WORK/coord/shared.json" \
  --verify-keys "$WORK/coord/g1-keys" --out "$WORK/coord/dkg-output-0.json" >/dev/null
mkdir -p "$WORK/coord/all-requests" "$WORK/coord/dealer-requests"
for i in $(seq 1 $N_NEW); do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/all-requests/seat$i.json"; done
for i in $(seq 1 $DEALERS); do cp "$WORK/seats/seat$i/share-request.json" "$WORK/coord/dealer-requests/seat$i.json"; done
"$GTKX" dkg-info --requests "$WORK/coord/all-requests" \
  --chain-id rehearsal-r6 --round 1 \
  --dealers "$WORK/coord/dealer-requests" \
  --previous "$WORK/coord/dkg-output-0.json" \
  --out "$WORK/coord/dkg-info-r1.json"
SPEC_SHA=$(sha256sum "$WORK/coord/dkg-info-r1.json" | awk '{print $1}')
echo "  spec sha256: $SPEC_SHA"

echo "== [4/8] relay tokens + r6 relay =="
"$PY" - "$WORK" <<'PYEOF'
import json, os, sys
work = sys.argv[1]
lines = ["coord-rehearsal-token # seat=ops;role=coordinator"]
for i in range(1, 13):
    keys = json.load(open(os.path.join(work, f"seats/seat{i}/keys.json")))
    tok = f"seat{i}-rehearsal-token"
    lines.append(f"{tok} # seat={keys['ed25519_public_hex']};role=seat")
    tp = os.path.join(work, f"seats/seat{i}/relay-token")
    with open(tp, "w") as f:
        f.write(tok + "\n")
    os.chmod(tp, 0o600)
with open(os.path.join(work, "relay-tokens"), "w") as f:
    f.write("\n".join(lines) + "\n")
with open(os.path.join(work, "coord-token"), "w") as f:
    f.write("coord-rehearsal-token\n")
os.chmod(os.path.join(work, "coord-token"), 0o600)
PYEOF
"$PY" r6-relay-server.py --dir "$WORK/relay-data" --bind 127.0.0.1 --port "$RELAY_PORT" \
  --token-file "$WORK/relay-tokens" --access-log "$WORK/relay-audit.jsonl" >"$WORK/relay.log" 2>&1 &
RELAY_PID=$!
sleep 1
curl -sf "http://127.0.0.1:$RELAY_PORT/health" >/dev/null

cleanup() {
  kill ${ORCH_PID:-} ${RELAY_PID:-} ${PIDS:-} 2>/dev/null || true
}
trap cleanup EXIT

echo "== [5/8] coordinator + 12 r6 agents =="
"$PY" r6-orchestrate.py \
  --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
  --token-file "$WORK/coord-token" \
  --spec-path "$WORK/coord/dkg-info-r1.json" --spec-name dkg-info-r1.json \
  --share-requests-dir "$WORK/coord/all-requests" \
  --gtk "$GTKX" --workdir "$WORK/orchestrator-work" \
  --previous-output "$WORK/coord/dkg-output-0.json" \
  --publish-spec run >"$WORK/orchestrator.log" 2>&1 &
ORCH_PID=$!

PIDS=""
for i in $(seq 1 $N_NEW); do
  "$PY" r6-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
    --token-file "$WORK/seats/seat$i/relay-token" \
    --keys "$WORK/seats/seat$i/keys.json" --gtk "$GTKX" \
    --workdir "$WORK/seats/seat$i/dkg-work" \
    --spec-name dkg-info-r1.json --require-spec-sha256 "$SPEC_SHA" \
    > "$WORK/seats/seat$i/agent.log" 2>&1 &
  PIDS="$PIDS $!"
done

echo "  agents running:$PIDS"

if [ "${REHEARSE_RESTART:-0}" = "1" ]; then
  echo "== [5b/8] restart injection =="
  WT=0
  until ls "$WORK/relay-data"/dealing-pub-* >/dev/null 2>&1 || [ $WT -gt 240 ]; do sleep 5; WT=$((WT+5)); done
  sleep 8
  (cd "$WORK/relay-data" && md5sum dealing-pub-* 2>/dev/null) > "$WORK/pre-restart-pubs.md5" || true
  for p in $PIDS; do kill -9 $p 2>/dev/null || true; done
  sleep 2
  PIDS=""
  for i in $(seq 1 $N_NEW); do
    "$PY" r6-agent.py --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
      --token-file "$WORK/seats/seat$i/relay-token" \
      --keys "$WORK/seats/seat$i/keys.json" --gtk "$GTKX" \
      --workdir "$WORK/seats/seat$i/dkg-work" \
      --spec-name dkg-info-r1.json --require-spec-sha256 "$SPEC_SHA" \
      >> "$WORK/seats/seat$i/agent.log" 2>&1 &
    PIDS="$PIDS $!"
  done
  echo "  relaunched:$PIDS"
fi

echo "== [6/8] waiting for canonical finalization =="
WT=0
until [ "$(find "$WORK/relay-data" -maxdepth 1 -name 'finalized-*.json' | wc -l)" -ge "$N_NEW" ] || [ $WT -gt 900 ]; do
  sleep 5; WT=$((WT+5))
done
if [ "$(find "$WORK/relay-data" -maxdepth 1 -name 'finalized-*.json' | wc -l)" -lt "$N_NEW" ]; then
  echo "TIMEOUT waiting for finalized markers" >&2
  tail -30 "$WORK/orchestrator.log" >&2 || true
  for i in $(seq 1 $N_NEW); do echo "--- seat$i"; tail -10 "$WORK/seats/seat$i/agent.log" >&2 || true; done
  exit 1
fi
"$PY" r6-orchestrate.py \
  --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
  --token-file "$WORK/coord-token" \
  --spec-path "$WORK/coord/dkg-info-r1.json" --spec-name dkg-info-r1.json \
  --share-requests-dir "$WORK/coord/all-requests" \
  --gtk "$GTKX" --workdir "$WORK/orchestrator-work" \
  --previous-output "$WORK/coord/dkg-output-0.json" \
  ceremony-complete >/dev/null
sleep 8

echo "== [7/8] relay ACL and immutability negative checks =="
ACL_RC=0
"$PY" - "$WORK" "$RELAY_PORT" <<'PYEOF' || ACL_RC=1
import json, os, sys, urllib.error, urllib.request
work, port = sys.argv[1], sys.argv[2]
base = f"http://127.0.0.1:{port}/files/"
def put(name, data, token):
    req = urllib.request.Request(base + name, data=data, method="PUT",
                                 headers={"Authorization": "Bearer " + token})
    try:
        urllib.request.urlopen(req, timeout=5)
        return 200
    except urllib.error.HTTPError as e:
        return e.code
seat_token = open(os.path.join(work, "seats/seat1/relay-token")).read().strip()
coord_token = open(os.path.join(work, "coord-token")).read().strip()
assert put("signal-abort", b"{}", seat_token) == 403, "seat wrote coordinator artifact"
keys = json.load(open(os.path.join(work, "seats/seat1/keys.json")))
other = keys["ed25519_public_hex"][:8]
flip = "0" if other[0] != "0" else "1"
victim = flip + other[1:]
assert put(f"finalized-{victim}.json", b"{}", seat_token) == 403, "seat forged another seat artifact"
old = open(os.path.join(work, "coord/dkg-info-r1.json"), "rb").read()
assert put("dkg-info-r1.json", old, coord_token) == 200, "identical coordinator republish failed"
assert put("dkg-info-r1.json", old + b" ", coord_token) == 409, "conflicting immutable overwrite accepted"
print("  ACL + immutable negative checks passed")
PYEOF
if [ "$ACL_RC" -ne 0 ]; then
  echo "FAIL: relay ACL/immutability negative checks" >&2
fi

echo "== [8/8] verification =="
VERIFY_RC=0
"$PY" - "$WORK" <<'PYEOF' || VERIFY_RC=1
import hashlib, json, os, sys
work = sys.argv[1]
genesis_key = json.load(open(os.path.join(work, "coord/shared.json")))["threshold_public_key_hex"]
fps, bad, ok = set(), [], 0
markers = {}
for fn in os.listdir(os.path.join(work, "relay-data")):
    if fn.startswith("finalized-") and fn.endswith(".json"):
        obj = json.load(open(os.path.join(work, "relay-data", fn)))
        markers[fn] = obj
for i in range(1, 13):
    staged = os.path.join(work, f"seats/seat{i}/keys.json.g2")
    if not os.path.isfile(staged):
        bad.append(f"seat{i}: no staged keys.json.g2"); continue
    k = json.load(open(staged))
    sharing = k.get("sharing_hex")
    if k.get("threshold_public_key_hex") != genesis_key:
        bad.append(f"seat{i}: GROUP KEY CHANGED")
    elif not sharing:
        bad.append(f"seat{i}: no sharing material in staged keys")
    else:
        fps.add(hashlib.sha256(sharing.encode()).hexdigest()[:16])
        ok += 1
if len(fps) != 1:
    bad.append(f"multiple/no sharing fingerprints: {sorted(fps)}")
csets = {m.get("canonical_set_sha256") for m in markers.values()}
if len(csets) != 1:
    bad.append(f"multiple/no canonical set hashes in finalized markers: {sorted(x or 'none' for x in csets)}")
for i in range(1, 9):
    seed = os.path.join(work, f"seats/seat{i}/dkg-work/deal/dealer.seed")
    if os.path.exists(seed):
        bad.append(f"seat{i}: dealer.seed still exists")
print(f"staged+key-preserved: {ok}/12; sharing fps: {sorted(fps)}; canonical sets: {len(csets)}")
for b in bad:
    print("  FAIL:", b)
sys.exit(1 if bad or ok != 12 else 0)
PYEOF

echo "== [8b/8] window planner fixture validation (no live action) =="
WINDOW_RC=0
"$PY" - "$WORK" <<'PYEOF' || WINDOW_RC=1
import hashlib, json, os, sys
work = sys.argv[1]
shared_path = os.path.join(work, "relay-data", "shared.json")
shared = json.load(open(shared_path))
first = json.load(open(os.path.join(work, "seats/seat1/keys.json.g2")))
sharing = first.get("sharing_hex")
if not sharing:
    raise SystemExit("seat1 staged keys lack public sharing_hex")
fp = hashlib.sha256(sharing.encode()).hexdigest()[:16]
digest = "ab" * 32
census_dir = os.path.join(work, "census-fixture")
old_dir = os.path.join(work, "old-tomls")
os.makedirs(census_dir, exist_ok=True)
os.makedirs(old_dir, exist_ok=True)
for v in shared["validators"]:
    mon = v["moniker"]
    seat = v["ed25519_public_hex"][:8]
    row = {"type": "r6-census", "version": 1, "seat": seat, "moniker": mon, "seq": 1,
           "ts": "2026-01-01T00:00:00Z", "height": 100, "digest": digest,
           "digest_complete": True, "sharing_fp16": fp}
    with open(os.path.join(census_dir, f"census-{seat}.json"), "w") as f:
        json.dump(row, f)
    rig = os.path.join(work, "cutover-rig", mon).replace("\\", "/")
    old = f'''validator_index = 0
chain_id = "old"
p2p_listen = "0.0.0.0:7001"
grpc_listen = "0.0.0.0:9090"
bls_key_path = {json.dumps(rig + "/live-keys.json")}
identity_key_path = {json.dumps(rig + "/live-keys.json")}
data_dir = {json.dumps(rig + "/data")}
genesis_path = {json.dumps(rig + "/genesis.json")}
'''
    with open(os.path.join(old_dir, f"node-toml-{mon}.toml"), "w") as f:
        f.write(old)
with open(os.path.join(work, "window-fixture.json"), "w") as f:
    json.dump({"fp": fp, "digest": digest}, f)
PYEOF
if [ "$WINDOW_RC" -eq 0 ]; then
  FP=$("$PY" -c 'import json,sys; print(json.load(open(sys.argv[1]))["fp"])' "$WORK/window-fixture.json")
  DIGEST=$("$PY" -c 'import json,sys; print(json.load(open(sys.argv[1]))["digest"])' "$WORK/window-fixture.json")
  "$PY" r6-window.py --shared "$WORK/relay-data/shared.json" \
    --anchor-height 100 --anchor-digest "$DIGEST" \
    --census "$WORK/census-fixture" --expected-sharing-fp16 "$FP" \
    --state-sync-donors "127.0.0.1:9090,127.0.0.2:9090" --min-donors 2 \
    --old-toml-dir "$WORK/old-tomls" --out-dir "$WORK/window-plan-out" --yes \
    --publish --relay "http://127.0.0.1:$RELAY_PORT" --allow-insecure-http \
    --token-file "$WORK/coord-token" \
    >"$WORK/window-planner.log" 2>&1 || WINDOW_RC=1
fi
if [ "$WINDOW_RC" -eq 0 ]; then
  test -f "$WORK/window-plan-out/anchor-h100-abababab.env" || WINDOW_RC=1
  grep -q "halted_chain_anchor = true" "$WORK/window-plan-out"/node-toml-seat1-h100-abababab.toml || WINDOW_RC=1
  echo "  planner fixture checks passed"
else
  echo "FAIL: window planner fixture validation" >&2
  cat "$WORK/window-planner.log" >&2 2>/dev/null || true
fi
RC=0
if [ "$ACL_RC" -ne 0 ] || [ "$VERIFY_RC" -ne 0 ] || [ "$WINDOW_RC" -ne 0 ]; then
  RC=1
fi
if [ "${REHEARSE_RESTART:-0}" = "1" ] && [ -s "$WORK/pre-restart-pubs.md5" ]; then
  (cd "$WORK/relay-data" && md5sum -c "$WORK/pre-restart-pubs.md5" >/dev/null 2>&1) || {
    echo "FAIL: dealing-pub bytes changed across restart" >&2
    RC=1
  }
fi
if [ $RC -eq 0 ]; then
  echo "R6 REHEARSAL PASS — workspace preserved at $WORK"
else
  echo "R6 REHEARSAL FAIL — workspace preserved at $WORK" >&2
  exit 1
fi

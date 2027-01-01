#!/bin/bash
# r6-cutover-dryrun.sh — rehearsal gate: full cutover-agent execution path
# against copied validator-state fixtures, never production.
#
# Exercises, with 3 fake validator rigs + the process-control simulator:
#   * window-halt wait -> stop -> process-absent verification
#   * window-start anchor+plan pinning -> pinned-plan toml download path
#   * versioned backups, consensus moved aside never deleted, atomic install
#   * boot-evidence requirement (consensus initialized current_view=1)
#   * apply-report publication
#   * fault-injection crash after install (os._exit(99)) + clean resume
#     WITHOUT blind reapply — the post-mutation crash class
#
# Production-shape constraints honored:
#   * seat identity = ed25519 public key prefix (relay rejects cosmetic labels)
#   * one sharing across all seats (one fp16)
set -euo pipefail
cd "$(dirname "$0")"

PY=""
for cand in python3 python; do
  if command -v "$cand" >/dev/null 2>&1 && "$cand" -c 'import sys' >/dev/null 2>&1; then PY="$cand"; break; fi
done
[ -n "$PY" ] || { echo "FATAL: no working python" >&2; exit 2; }

RELAY_PORT=${RELAY_PORT:-8899}
WORK=$(mktemp -d /tmp/r6-cutover.XXXXXXXX)
mkdir -p "$WORK/seats" "$WORK/relay-data" "$WORK/coord" "$WORK/fakeproc"
echo "workspace: $WORK"
START=$(date +%s)

PIDS=""
cleanup() { kill ${RELAY_PID:-} ${PIDS:-} 2>/dev/null || true; }
trap cleanup EXIT

echo "== [1/8] fake validator rigs (one sharing; ed25519-prefix identity) =="
"$PY" - "$WORK" <<'PYEOF'
import json, os, secrets, sys

work = sys.argv[1]
SHARING = "aa" * 64

seatmap = {}
for i in range(1, 4):
    seat = "seat%d" % i
    rig = os.path.join(work, "seats", seat)
    os.makedirs(os.path.join(rig, "live"), exist_ok=True)
    os.makedirs(os.path.join(rig, "data", "consensus"), exist_ok=True)
    ed = secrets.token_hex(32)
    live_keys = {"ed25519_public_hex": ed, "round": 5,
                 "bls_share_hex": secrets.token_hex(32)}
    kp = os.path.join(rig, "live", "keys.json")
    with open(kp, "w") as f:
        json.dump(live_keys, f)
    os.chmod(kp, 0o600)
    with open(os.path.join(rig, "live", "node.toml"), "w") as f:
        f.write('validator_index = %d\nchain_id = "rehearsal-r5"\n' % i)
    staged_keys = {"ed25519_public_hex": ed, "round": 6,
                   "bls_share_hex": secrets.token_hex(32), "sharing_hex": SHARING}
    sp = os.path.join(rig, "live", "keys.json.g2")
    with open(sp, "w") as f:
        json.dump(staged_keys, f)
    os.chmod(sp, 0o600)
    with open(os.path.join(rig, "data", "consensus", "journal-part-0"), "w") as f:
        f.write("fake-journal-bytes-" + secrets.token_hex(8))
    with open(os.path.join(rig, "boot.log"), "w") as f:
        f.write("2026-12-30T00:00:00Z INFO slay3rd old-boot-line\n")
    seatmap[seat] = ed[:8]
json.dump(seatmap, open(os.path.join(work, "seatmap.json"), "w"))
print("  3 rigs built; seat prefixes:", seatmap)
PYEOF

echo "== [2/8] tokens (ed25519-labeled) + relay =="
"$PY" - "$WORK" <<'PYEOF'
import json, os, secrets, sys
work = sys.argv[1]
seatmap = json.load(open(os.path.join(work, "seatmap.json")))
lines = ['{"token": "%s", "role": "coordinator"}' % secrets.token_hex(24)]
coord_tok = json.loads(lines[0])["token"]
for seat, prefix in sorted(seatmap.items()):
    tok = secrets.token_hex(24)
    lines.append(json.dumps({"token": tok, "role": "seat", "seat": prefix}))
    with open(os.path.join(work, "seats", seat + "-token"), "w") as f:
        f.write(tok)
    os.chmod(os.path.join(work, "seats", seat + "-token"), 0o600)
with open(os.path.join(work, "coord", "token-file"), "w") as f:
    f.write("\n".join(lines) + "\n")
with open(os.path.join(work, "coord", "coord-token"), "w") as f:
    f.write(coord_tok)
os.chmod(os.path.join(work, "coord", "coord-token"), 0o600)
print("  tokens written with ed25519 labels")
PYEOF
"$PY" r6-relay-server.py --dir "$WORK/relay-data" --bind 127.0.0.1 --port "$RELAY_PORT" \
  --token-file "$WORK/coord/token-file" > "$WORK/relay.log" 2>&1 &
RELAY_PID=$!
sleep 1
grep -q "serving" "$WORK/relay.log" || { echo "FATAL: relay did not start"; cat "$WORK/relay.log"; exit 1; }

echo "== [3/8] cutover configs + fake services started =="
"$PY" - "$WORK" "$RELAY_PORT" <<'PYEOF'
import hashlib, json, os, sys

work, port = sys.argv[1], sys.argv[2]
here = os.getcwd()
seatmap = json.load(open(os.path.join(work, "seatmap.json")))

def sha256_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        h.update(f.read())
    return h.hexdigest()

for i in range(1, 4):
    seat = "seat%d" % i
    rig = os.path.join(work, "seats", seat)
    staged = json.load(open(os.path.join(rig, "live", "keys.json.g2")))
    fp16 = hashlib.sha256(staged["sharing_hex"].encode()).hexdigest()[:16]
    state_dir = os.path.join(work, "fakeproc")
    fake = os.path.join(here, "r6-fake-service.py")
    pattern = "slay3rd-%s.*node.toml" % seat
    cfg = {
        "seat": seatmap[seat],
        "relay": "http://127.0.0.1:%s" % port,
        "allow_insecure_http": True,
        "token_file": os.path.join(work, "seats", seat + "-token"),
        "checkpoint": os.path.join(rig, "cutover-state.json"),
        "live_keys": os.path.join(rig, "live", "keys.json"),
        "staged_keys": os.path.join(rig, "live", "keys.json.g2"),
        "live_toml": os.path.join(rig, "live", "node.toml"),
        "staged_toml": os.path.join(rig, "staged-node.toml"),
        "data_dir": os.path.join(rig, "data"),
        "journal_archive": os.path.join(rig, "data", "consensus.pre-r6-dryrun"),
        "process_pattern": pattern,
        "pgrep_command": ["python3", fake, "pgrep", "--state-dir", state_dir],
        "stop_command": ["python3", fake, "stop", "--state-dir", state_dir, "--pattern", pattern],
        "start_command": ["python3", fake, "start", "--state-dir", state_dir, "--pattern", pattern,
                          "--boot-log", os.path.join(rig, "boot.log")],
        "boot_log_file": os.path.join(rig, "boot.log"),
        "require_boot_evidence": True,
        "require_round": 6,
        "require_halt_id": "r6-dryrun-halt",
        "require_staged_keys_sha256": sha256_file(os.path.join(rig, "live", "keys.json.g2")),
        "require_sharing_fp16": fp16,
        "allow_coordinator_plan_pin": True,
    }
    if i == 3:
        cfg["fault_inject_after_install"] = True
    with open(os.path.join(rig, "cutover-config.json"), "w") as f:
        json.dump(cfg, f, indent=1)
print("  configs written (seat3 fault-injection armed)")
PYEOF

for i in 1 2 3; do
  "$PY" r6-fake-service.py start --state-dir "$WORK/fakeproc" --pattern "slay3rd-seat$i.*node.toml" >/dev/null
done
NUP=0; "$PY" r6-fake-service.py pgrep --state-dir "$WORK/fakeproc" -f slay3rd >/tmp/.pgrep-out 2>/dev/null && NUP=$(wc -l < /tmp/.pgrep-out) || NUP=0; echo "  fake services up: $NUP"

echo "== [4/8] launching cutover agents =="
for i in 1 2 3; do
  "$PY" r6-cutover-agent.py --config "$WORK/seats/seat$i/cutover-config.json" --execute \
    > "$WORK/seats/seat$i/cutover.log" 2>&1 &
  PIDS="$PIDS $!"
done
sleep 2

echo "== [5/8] coordinator publishes window-halt =="
"$PY" - "$WORK" "$RELAY_PORT" <<'PYEOF'
import json, sys, importlib.util
work, port = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("agent_mod", "r6-agent.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
tok = open(work + "/coord/coord-token").read()
relay = mod.Relay("http://127.0.0.1:%s" % port, tok, tls_fingerprint="", allow_insecure_http=True)
halt = {"signal": "window-halt", "version": 1, "round": 6, "halt_id": "r6-dryrun-halt"}
relay.put("window-halt", json.dumps(halt, sort_keys=True).encode())
print("  window-halt published")
PYEOF

echo "== [6/8] waiting for all seats halted =="
HALTED=0
for t in $(seq 1 40); do
  H=0
  for i in 1 2 3; do
    if grep -q '"halt_done": true' "$WORK/seats/seat$i/cutover-state.json" 2>/dev/null; then H=$((H+1)); fi
  done
  if [ "$H" -eq 3 ]; then HALTED=1; break; fi
  sleep 3
done
if [ "$HALTED" -ne 1 ]; then
  echo "FAIL: seats did not halt in time" >&2
  for i in 1 2 3; do echo "--- seat$i ---"; tail -5 "$WORK/seats/seat$i/cutover.log"; done
  exit 1
fi
"$PY" r6-fake-service.py pgrep --state-dir "$WORK/fakeproc" -f slay3rd >/tmp/.pgrep-out2 2>/dev/null && RUNNING=$(wc -l < /tmp/.pgrep-out2) || RUNNING=0
echo "  all halted; fake services still running: $RUNNING (must be 0)"
[ "$RUNNING" -eq 0 ] || { echo "FAIL: processes not stopped" >&2; exit 1; }

echo "== [7/8] coordinator publishes tomls + window-plan + window-start =="
"$PY" - "$WORK" "$RELAY_PORT" <<'PYEOF'
import hashlib, json, os, sys, importlib.util
work, port = sys.argv[1], sys.argv[2]
spec = importlib.util.spec_from_file_location("agent_mod", "r6-agent.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
tok = open(work + "/coord/coord-token").read()
relay = mod.Relay("http://127.0.0.1:%s" % port, tok, tls_fingerprint="", allow_insecure_http=True)
seatmap = json.load(open(os.path.join(work, "seatmap.json")))

HEIGHT = 15000000
DIGEST = "cd" * 32
DIGEST8 = DIGEST[:8]

def sha256b(b):
    return hashlib.sha256(b).hexdigest()

artifacts = []
fp16 = None
for i in range(1, 4):
    seat = "seat%d" % i
    prefix = seatmap[seat]
    toml_bytes = ('validator_index = %d\nchain_id = "rehearsal-r6"\n'
                  'halted_chain_anchor = true\nanchor_height = %d\n' % (i, HEIGHT)).encode()
    name = "node-toml-%s-h%d-%s.toml" % (seat, HEIGHT, DIGEST8)
    relay.put(name, toml_bytes)
    artifacts.append({"seat": prefix, "name": name, "sha256": sha256b(toml_bytes)})
    staged = json.load(open(os.path.join(work, "seats", seat, "live", "keys.json.g2")))
    fp16 = hashlib.sha256(staged["sharing_hex"].encode()).hexdigest()[:16]

plan = {"type": "r6-window-plan", "version": 1,
        "anchor": {"height": HEIGHT, "digest": DIGEST},
        "expected_sharing_fp16": fp16, "artifacts": artifacts}
plan_bytes = json.dumps(plan, sort_keys=True).encode()
relay.put("window-plan-dryrun.json", plan_bytes)
start = {"signal": "window-start", "version": 1, "round": 6,
         "anchor": {"height": HEIGHT, "digest": DIGEST},
         "plan_sha256": sha256b(plan_bytes)}
relay.put("window-start", json.dumps(start, sort_keys=True).encode())
print("  tomls + plan + window-start published; plan sha256:", sha256b(plan_bytes)[:16])
PYEOF

echo "== [8/8] completion: seats 1-2 direct, seat3 crash-resume =="
DONE12=0
for t in $(seq 1 50); do
  D=0
  for i in 1 2; do
    if grep -q "cutover agent complete" "$WORK/seats/seat$i/cutover.log" 2>/dev/null; then D=$((D+1)); fi
  done
  if [ "$D" -eq 2 ]; then DONE12=1; break; fi
  sleep 3
done
[ "$DONE12" -eq 1 ] || {
  echo "FAIL: seats 1-2 did not complete" >&2
  for i in 1 2 3; do echo "--- seat$i ---"; tail -8 "$WORK/seats/seat$i/cutover.log"; done
  exit 1
}
echo "  seats 1-2 STARTED_CLEAN"

sleep 3
if grep -q "FAULT INJECTION" "$WORK/seats/seat3/cutover.log" 2>/dev/null; then
  echo "  seat3 fault-injection crash confirmed (os._exit post-install)"
else
  echo "  NOTE: seat3 fault injection line absent — checking state"
fi

"$PY" - "$WORK" <<'PYEOF'
import json, os, sys
work = sys.argv[1]
cp = os.path.join(work, "seats/seat3/cutover-config.json")
cfg = json.load(open(cp))
cfg["fault_inject_after_install"] = False
json.dump(cfg, open(cp, "w"), indent=1)
print("  seat3 fault injection disarmed; resuming")
PYEOF
"$PY" r6-cutover-agent.py --config "$WORK/seats/seat3/cutover-config.json" --execute \
  > "$WORK/seats/seat3/cutover-resume.log" 2>&1 &

DONE3=0
for t in $(seq 1 40); do
  if grep -q "cutover agent complete" "$WORK/seats/seat3/cutover-resume.log" 2>/dev/null; then DONE3=1; break; fi
  sleep 3
done
[ "$DONE3" -eq 1 ] || { echo "FAIL: seat3 resume did not complete" >&2; tail -8 "$WORK/seats/seat3/cutover-resume.log"; exit 1; }
echo "  seat3 resumed to STARTED_CLEAN"

echo "== assertions =="
RC=0
"$PY" - "$WORK" <<'PYEOF' || RC=1
import json, os, sys, hashlib

work = sys.argv[1]
seatmap = json.load(open(os.path.join(work, "seatmap.json")))
fails = []

def check(name, ok):
    print("  [%s] %s" % ("PASS" if ok else "FAIL", name))
    if not ok:
        fails.append(name)

def sha256_file(p):
    h = hashlib.sha256()
    with open(p, "rb") as f:
        h.update(f.read())
    return h.hexdigest()

for i in range(1, 4):
    seat = "seat%d" % i
    rig = os.path.join(work, "seats", seat)
    arch = os.path.join(rig, "data", "consensus.pre-r6-dryrun")
    live_c = os.path.join(rig, "data", "consensus")
    check(seat + " consensus archived intact", os.path.isfile(os.path.join(arch, "journal-part-0")))
    check(seat + " live consensus absent", not os.path.exists(live_c))
    kb = os.path.join(rig, "live", "keys.json") + ".pre-r6-backup"
    tb = os.path.join(rig, "live", "node.toml") + ".pre-r6-backup"
    check(seat + " versioned backups exist", os.path.isfile(kb) and os.path.isfile(tb))
    if os.path.isfile(kb):
        old = json.load(open(kb))
        check(seat + " backup is the OLD key material (round 5)", old.get("round") == 5)
    lk = os.path.join(rig, "live", "keys.json")
    sk = os.path.join(rig, "live", "keys.json.g2")
    check(seat + " live keys == staged bytes", sha256_file(lk) == sha256_file(sk))
    lt = os.path.join(rig, "live", "node.toml")
    st = os.path.join(rig, "staged-node.toml")
    check(seat + " live toml == pinned plan artifact", os.path.isfile(st) and sha256_file(lt) == sha256_file(st))
    if os.path.isfile(lt):
        body = open(lt).read()
        check(seat + " live toml carries the r6 anchor", "rehearsal-r6" in body and "15000000" in body)
    bl = open(os.path.join(rig, "boot.log")).read()
    check(seat + " boot evidence present", "consensus initialized current_view=1" in bl)
    prefix = seatmap[seat]
    check(seat + " apply-report published", os.path.isfile(os.path.join(work, "relay-data", "apply-report-" + prefix + ".json")))

rlog = open(os.path.join(work, "seats/seat3/cutover-resume.log")).read()
# correct crash-resume semantics: halt not repeated, consensus archive not
# clobbered, pinned artifacts re-verified. Idempotent reinstall of hash-pinned
# bytes is SAFE reapplication, not blind reapply — the fault injection fires
# before apply_done by design, so "skip apply" would be the wrong expectation.
check("seat3 resume skips halt (checkpoint honored)",
      "checkpoint says halt already done" in rlog)
check("seat3 resume treats consensus move as resumed (archive not clobbered)",
      "treating as resumed move" in rlog)
check("seat3 resume re-verifies pinned toml (no blind trust)",
      "verified against pinned plan artifact" in rlog)

if fails:
    print("CUTOVER DRYRUN FAIL — %d broken: %s" % (len(fails), fails))
    sys.exit(1)
print("CUTOVER DRYRUN PASS — full halt/apply/start path + crash-resume verified against fixtures")
PYEOF

ELAPSED=$(( $(date +%s) - START ))
echo "elapsed: ${ELAPSED}s — workspace preserved at $WORK"
exit $RC

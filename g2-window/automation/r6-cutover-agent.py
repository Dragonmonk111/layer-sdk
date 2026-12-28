#!/usr/bin/env python3
"""r6-cutover-agent.py — validator-side coordinated halt/apply/start scaffold.

This is intentionally strict and host-configured. It does not invent service
names, paths, or guard controls. Production use requires:

  python3 r6-cutover-agent.py --config r6-cutover-seat.json --execute

Without --execute it performs preflight and prints the planned actions only.

Safety properties:
  * waits for immutable coordinator JSON artifacts window-halt / window-start;
  * round, anchor, plan hash, staged key/config hashes, and sharing fingerprint
    are pinned before any mutation;
  * keys/config are backed up under versioned local names; never printed;
  * {data_dir}/consensus is moved aside, never deleted; app state is untouched;
  * commands are JSON arrays executed without a shell;
  * checkpointed/resumable; a crash before completion does not reapply blindly;
  * optional apply-report-<seat>.json relay reports are non-secret.

This file is still an offline/static scaffold until the rehearsal gates pass.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone

POLL_SECS = 20
HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX16 = re.compile(r"^[0-9a-f]{16}$")
VERSION = "r6-cutover-agent-0.1-offline"


def utcnow():
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def log(msg):
    print(time.strftime("[%H:%M:%S]") + " " + msg, flush=True)


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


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


def read_json(path, what, missing_ok=False):
    try:
        with open(path) as f:
            return json.load(f)
    except FileNotFoundError:
        if missing_ok:
            return {}
        raise RuntimeError(f"{what} not found: {path}")
    except Exception as e:
        raise RuntimeError(f"cannot parse {what} at {path}: {e}")


def load_config(path):
    cfg = read_json(path, "cutover config")
    if not isinstance(cfg, dict):
        raise RuntimeError("cutover config must be a JSON object")
    forbidden = {"token", "share_hex", "dealer_seed", "ed25519_seed_hex", "ed25519_private_hex"}
    for k in forbidden:
        if k in cfg:
            raise RuntimeError(f"config must not contain secret field {k}")
    return cfg


def opt(args, name, default=None):
    val = getattr(args, name, None)
    if val is not None:
        return val
    return args.config_data.get(name, default)


def load_r6_agent():
    here = os.path.dirname(os.path.abspath(__file__))
    path = os.path.join(here, "r6-agent.py")
    if not os.path.isfile(path):
        raise RuntimeError("r6-agent.py must be beside r6-cutover-agent.py")
    spec = importlib.util.spec_from_file_location("r6_agent_mod", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def acquire_token(args):
    fd = opt(args, "token_fd")
    if fd is not None:
        chunks = []
        while True:
            b = os.read(int(fd), 4096)
            if not b:
                break
            chunks.append(b)
        os.close(int(fd))
        return b"".join(chunks).decode().strip()
    sealed = opt(args, "sealed_blob")
    if sealed:
        mod = load_r6_agent()
        keys_path = opt(args, "keys_for_token") or opt(args, "live_keys")
        return mod.open_sealed_token(keys_path, sealed,
                                     kem_keys_json=opt(args, "kem_keys_json", "") or "",
                                     kem_pem=opt(args, "kem_pem", "") or "")
    token_file = opt(args, "token_file")
    if token_file:
        with open(token_file, "rb") as f:
            return f.read().decode().strip()
    return ""  # empty is acceptable when reporting is disabled


class Checkpoint:
    def __init__(self, path):
        self.path = path
        self.state = read_json(path, "cutover checkpoint", missing_ok=True)
        if not self.state:
            self.state = {"version": VERSION, "created_at": utcnow(), "report_seq": 0}
            self.save()

    def save(self):
        self.state["updated_at"] = utcnow()
        atomic_write(self.path, json.dumps(self.state, indent=1, sort_keys=True).encode() + b"\n")

    def update(self, **kw):
        for k in kw:
            if any(x in k.lower() for x in ("token", "seed", "share_hex", "private")):
                raise RuntimeError(f"refusing to checkpoint secret-like key {k}")
        self.state.update(kw)
        self.save()

    def next_seq(self):
        seq = int(self.state.get("report_seq") or 0) + 1
        self.state["report_seq"] = seq
        self.save()
        return seq


def run_cmd(cmd, what):
    if not isinstance(cmd, list) or not cmd or not all(isinstance(x, str) and x for x in cmd):
        raise RuntimeError(f"{what} must be a nonempty JSON array of command words")
    log("  $ " + " ".join(cmd))
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"{what} failed rc={res.returncode}: {(res.stderr or res.stdout or '')[-500:]}")
    return res


def command_words(value, what):
    """Normalize a host command override supplied as one string or a JSON array."""
    if isinstance(value, str) and value:
        return [value]
    if isinstance(value, list) and value and all(isinstance(x, str) and x for x in value):
        return list(value)
    raise RuntimeError(f"{what} must be a nonempty string or JSON array of command words")


def process_matches(pattern, pgrep_command=None):
    cmd = command_words(pgrep_command, "pgrep_command") if pgrep_command else ["pgrep"]
    res = subprocess.run(cmd + ["-f", pattern], capture_output=True, text=True)
    if res.returncode == 0:
        return [x for x in res.stdout.splitlines() if x.strip()]
    if res.returncode == 1:
        return []
    raise RuntimeError(f"process probe failed: {(res.stderr or res.stdout)[-200:]}")


def wait_process_absent(pattern, pgrep_command=None):
    log(f"waiting for process pattern to disappear: {pattern}")
    while True:
        matches = process_matches(pattern, pgrep_command)
        if not matches:
            log("process pattern absent")
            return
        time.sleep(2)


def wait_process_present(pattern, pgrep_command=None):
    log(f"waiting for process pattern: {pattern}")
    while True:
        if process_matches(pattern, pgrep_command):
            log("process pattern present")
            return
        time.sleep(2)


def wait_boot_evidence(path, offset, process_pattern=None, pgrep_command=None):
    needle = "consensus initialized current_view=1"
    log(f"waiting for boot evidence in log: {needle}")
    while True:
        if process_pattern and not process_matches(process_pattern, pgrep_command):
            raise RuntimeError("node process disappeared before clean-boot evidence; refusing to declare apply complete")
        try:
            with open(path, "rb") as f:
                f.seek(offset)
                tail = f.read().decode(errors="replace")
            if needle in tail:
                log("boot evidence present: consensus initialized current_view=1")
                return
        except FileNotFoundError:
            pass
        time.sleep(3)


def toml_scalar(path, key):
    try:
        text = open(path).read()
    except Exception as e:
        raise RuntimeError(f"cannot read live toml for {key}: {e}")
    m = re.search(rf"^{re.escape(key)}\s*=\s*\"([^\"]+)\"", text, re.M)
    if not m:
        raise RuntimeError(f"live toml lacks string key {key}")
    return m.group(1)


def sharing_fp(path):
    obj = read_json(path, "staged keys")
    val = obj.get("sharing_hex")
    if not isinstance(val, str) or not val:
        raise RuntimeError(f"{path} lacks sharing_hex; refusing cutover")
    return sha256_bytes(val.encode())


def copy_atomic_secret(src, dst):
    # tempfile.mkstemp-backed atomic_write creates the temporary file 0600 on
    # POSIX. Avoid even a transient copy2-created group/other-readable key.
    atomic_write(dst, open(src, "rb").read())
    if os.name == "posix":
        os.chmod(dst, 0o600)


def copy_atomic_public(src, dst):
    shutil.copy2(src, dst + ".tmp-r6")
    os.replace(dst + ".tmp-r6", dst)


def backup_once(src, dst, expected_sha256=""):
    """Create or validate a versioned backup without comparing it to live state.

    After a crash the live file may already be the newly applied artifact, so
    comparing an old pre-cutover backup to current live bytes makes resume
    impossible. The expected hash, when present, is checkpointed before any
    mutation and represents the pre-mutation live bytes.
    """
    if os.path.exists(dst):
        if expected_sha256 and sha256_file(dst) != expected_sha256:
            raise RuntimeError(f"versioned backup already exists but does not match checkpointed pre-mutation bytes: {dst}")
        return False
    # chmod 600 unconditionally: backups may contain keys.json even when the
    # same helper is also used for the public-ish node.toml backup.
    atomic_write(dst, open(src, "rb").read())
    if os.name == "posix":
        os.chmod(dst, 0o600)
    if expected_sha256 and sha256_file(dst) != expected_sha256:
        raise RuntimeError(f"new backup does not match checkpointed pre-mutation bytes: {dst}")
    return True


def validate_signal(raw, kind, round_no):
    try:
        obj = json.loads(raw.decode())
    except Exception as e:
        raise RuntimeError(f"{kind} is not valid JSON; refusing legacy/empty control artifact: {e}")
    if obj.get("signal") != kind or int(obj.get("version", 0)) != 1:
        raise RuntimeError(f"{kind} has wrong signal/version")
    if int(obj.get("round", -1)) != int(round_no):
        raise RuntimeError(f"{kind} round mismatch")
    return obj


def wait_control(relay, checkpoint, kind, round_no, report):
    log(f"waiting for {kind} (bounded by completion/abort, not wall clock)")
    while True:
        names = relay.manifest()
        if "signal-abort" in names:
            checkpoint.update(phase="ABORTED")
            raise SystemExit(10)
        if kind in names:
            return validate_signal(relay.get(kind), kind, round_no)
        report(f"WAIT_{kind.upper()}")
        time.sleep(POLL_SECS)


def preflight(args):
    required = ["live_keys", "staged_keys", "live_toml", "staged_toml", "journal_archive",
                "process_pattern", "stop_command", "start_command", "seat",
                "require_round", "require_staged_keys_sha256", "require_sharing_fp16"]
    missing = [k for k in required if opt(args, k) in (None, "")]
    if missing:
        raise RuntimeError("missing required config fields: " + ",".join(missing))
    # staged_toml is a destination path, not necessarily a pre-existing file:
    # its exact name/hash are unknowable until the post-halt window plan exists.
    # It is downloaded and hash-verified after window-start. Operators may still
    # pre-stage it and optionally pin require_staged_toml_sha256 as a second factor.
    for k in ("live_keys", "staged_keys", "live_toml"):
        if not os.path.isfile(opt(args, k)):
            raise RuntimeError(f"{k} not found: {opt(args, k)}")
    if os.name == "posix":
        for k in ("live_keys", "staged_keys"):
            if os.stat(opt(args, k)).st_mode & 0o077:
                raise RuntimeError(f"{k} is group/other-readable; chmod 600 before cutover")
    if sha256_file(opt(args, "staged_keys")) != str(opt(args, "require_staged_keys_sha256")).lower():
        raise RuntimeError("staged keys sha256 mismatch; refusing cutover")
    toml_pin = str(opt(args, "require_staged_toml_sha256", "") or "").lower()
    if toml_pin:
        if not HEX64.match(toml_pin):
            raise RuntimeError("require_staged_toml_sha256 must be 64 hex when supplied")
        if os.path.isfile(opt(args, "staged_toml")) and sha256_file(opt(args, "staged_toml")) != toml_pin:
            raise RuntimeError("pre-staged toml sha256 mismatch; refusing cutover")
    seat = str(opt(args, "seat")).lower()
    if not re.fullmatch(r"[0-9a-f]{8,64}", seat):
        raise RuntimeError("seat must be the seat ed25519 prefix/full key (8..64 hex)")
    live_obj = read_json(opt(args, "live_keys"), "live keys")
    live_pub = str(live_obj.get("ed25519_public_hex", "")).lower()
    if live_pub and not live_pub.startswith(seat[:8]):
        raise RuntimeError("configured seat prefix does not match live keys ed25519 public key")
    staged_obj = read_json(opt(args, "staged_keys"), "staged keys")
    staged_pub = str(staged_obj.get("ed25519_public_hex", "")).lower()
    if not staged_pub or not staged_pub.startswith(seat[:8]):
        raise RuntimeError("configured seat prefix does not match staged keys ed25519 public key; refusing identity swap")
    if live_pub and staged_pub != live_pub:
        raise RuntimeError("staged keys would change the validator ed25519 identity across reshare; refusing cutover")
    fp = sharing_fp(opt(args, "staged_keys"))[:16]
    if fp != str(opt(args, "require_sharing_fp16")).lower():
        raise RuntimeError(f"staged keys sharing fingerprint mismatch: got {fp}")
    plan_pin = str(opt(args, "require_plan_sha256", "") or "").lower()
    if plan_pin and not HEX64.match(plan_pin):
        raise RuntimeError("require_plan_sha256 must be 64 hex when supplied")
    if not plan_pin and not opt(args, "allow_coordinator_plan_pin", False):
        raise RuntimeError(
            "no local require_plan_sha256 is pinned. Set allow_coordinator_plan_pin=true only after "
            "accepting that the immutable coordinator window-start artifact is the plan-pinning authority")
    if not HEX16.match(str(opt(args, "require_sharing_fp16")).lower()):
        raise RuntimeError("require_sharing_fp16 must be 16 hex")
    archive = os.path.abspath(opt(args, "journal_archive"))
    data_dir = opt(args, "data_dir") or toml_scalar(opt(args, "live_toml"), "data_dir")
    consensus = os.path.join(data_dir, "consensus")
    return {
        "data_dir": data_dir,
        "consensus": consensus,
        "archive": archive,
        "sharing_fp16": fp,
    }


def fetch_staged_toml(relay, args, start_sig, seat):
    """Resolve and verify this seat's generated toml from the pinned window plan.

    The anchor (and therefore the versioned toml bytes/hash) cannot exist before
    the halt. window-start pins the plan hash; the plan then pins each seat's
    toml artifact name/hash. This two-step verification removes the circular
    need for operators to know a post-halt artifact hash before the halt.
    """
    staged_toml = opt(args, "staged_toml")
    local_pin = str(opt(args, "require_staged_toml_sha256", "") or "").lower()
    if os.path.isfile(staged_toml):
        got = sha256_file(staged_toml)
        if local_pin and got != local_pin:
            raise RuntimeError("pre-staged toml sha256 mismatch; refusing cutover")
        # Even without a local pin, verify the pre-staged bytes against the
        # pinned plan below before accepting them.
    plan_hash = str(start_sig.get("plan_sha256", "")).lower()
    matches = []
    for name in relay.manifest():
        if not (name.startswith("window-plan-") and name.endswith(".json")):
            continue
        data = relay.get(name)
        if data is not None and sha256_bytes(data) == plan_hash:
            matches.append((name, data))
    if not matches:
        raise RuntimeError("no relay window-plan artifact matches window-start plan_sha256")
    # Identical sha256 means identical bytes modulo collision resistance; use
    # the first and treat multiple same-hash names as harmless duplication.
    plan_name, plan_data = matches[0]
    try:
        plan = json.loads(plan_data.decode())
    except Exception as e:
        raise RuntimeError(f"pinned plan {plan_name} is not valid JSON: {e}")
    if plan.get("type") != "r6-window-plan" or int(plan.get("version", 0)) != 1:
        raise RuntimeError("pinned plan has wrong type/version")
    anchor = start_sig.get("anchor") or {}
    panchor = plan.get("anchor") or {}
    if int(panchor.get("height", 0)) != int(anchor.get("height", 0)) or \
            str(panchor.get("digest", "")).lower() != str(anchor.get("digest", "")).lower():
        raise RuntimeError("pinned plan anchor does not match window-start anchor")
    if str(plan.get("expected_sharing_fp16", "")).lower() != str(opt(args, "require_sharing_fp16")).lower():
        raise RuntimeError("pinned plan sharing fingerprint does not match local staged-key fingerprint")
    candidates = []
    for ent in plan.get("artifacts") or []:
        eseat = str(ent.get("seat", "")).lower()
        if eseat and eseat.startswith(seat[:8]):
            candidates.append(ent)
    if len(candidates) != 1:
        raise RuntimeError(f"pinned plan has {len(candidates)} toml artifacts for seat {seat[:8]}")
    ent = candidates[0]
    name = str(ent.get("name", ""))
    want = str(ent.get("sha256", "")).lower()
    if not re.fullmatch(r"[A-Za-z0-9._-]{1,200}", name) or not HEX64.match(want):
        raise RuntimeError("pinned plan contains malformed toml artifact name/hash")
    if os.path.isfile(staged_toml):
        if sha256_file(staged_toml) != want:
            raise RuntimeError("pre-staged toml bytes do not match pinned plan artifact hash")
        log(f"pre-staged toml verified against pinned plan artifact {name}")
        return
    data = relay.get(name)
    if data is None:
        raise RuntimeError(f"relay lacks pinned toml artifact {name}")
    if sha256_bytes(data) != want:
        raise RuntimeError(f"relay toml artifact {name} hash mismatch against pinned plan")
    atomic_write(staged_toml, data)
    log(f"downloaded and pinned staged toml {name} from plan {plan_name}")


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config", required=True)
    ap.add_argument("--execute", action="store_true", help="perform live mutations; absent means dry-run preflight")
    ap.add_argument("--relay")
    ap.add_argument("--tls-fingerprint", dest="tls_fingerprint")
    ap.add_argument("--token-fd", type=int, dest="token_fd")
    ap.add_argument("--token-file", dest="token_file")
    ap.add_argument("--sealed-blob", dest="sealed_blob")
    ap.add_argument("--keys-for-token", dest="keys_for_token")
    ap.add_argument("--kem-pem", dest="kem_pem")
    ap.add_argument("--kem-keys-json", dest="kem_keys_json")
    ap.add_argument("--allow-insecure-http", action="store_true", default=None)
    args = ap.parse_args()
    args.config_data = load_config(args.config)

    try:
        pf = preflight(args)
        round_no = int(opt(args, "require_round"))
        planned = [
            "disable guard if configured",
            "stop node command",
            "verify process pattern absent",
            "wait for window-start with exact anchor/plan hash",
            "download/verify pinned window plan and this seat's pinned node.toml",
            "backup live keys/toml under versioned names",
            f"move {pf['consensus']} -> {pf['archive']} (never delete)",
            "atomically install staged keys and toml",
            "start node command and require boot evidence when configured",
        ]
        if not args.execute:
            print("DRY RUN preflight PASS. Planned actions:")
            for x in planned:
                print(" - " + x)
            print("No command run and no file mutated. Re-run with --execute for the coordinated window.")
            return

        checkpoint = Checkpoint(os.path.abspath(opt(args, "checkpoint", "./r6-cutover-state.json")))
        checkpoint.update(seat=str(opt(args, "seat"))[:8], round=round_no,
                          plan_sha256=str(opt(args, "require_plan_sha256", "") or "").lower(),
                          sharing_fp16=pf["sharing_fp16"])
        relay = None
        if opt(args, "relay"):
            mod = load_r6_agent()
            relay = mod.Relay(opt(args, "relay"), acquire_token(args),
                              tls_fingerprint=opt(args, "tls_fingerprint", "") or "",
                              allow_insecure_http=bool(opt(args, "allow_insecure_http", False)))
        else:
            raise RuntimeError("coordinated cutover requires relay access")

        seat = str(opt(args, "seat")).lower()[:8]
        pgrep_cmd = opt(args, "pgrep_command")
        if pgrep_cmd:
            command_words(pgrep_cmd, "pgrep_command")

        def report(phase, **extra):
            checkpoint.update(phase=phase)
            payload = {"type": "r6-apply-report", "version": 1, "seat": seat,
                       "seq": checkpoint.next_seq(), "ts": utcnow(), "phase": phase,
                       "sharing_fp16": pf["sharing_fp16"]}
            payload.update(extra)
            try:
                relay.put(f"apply-report-{seat}.json", json.dumps(payload, sort_keys=True).encode())
            except Exception as e:
                log(f"WARNING: apply report upload failed: {type(e).__name__}")

        halt_sig = wait_control(relay, checkpoint, "window-halt", round_no, report)
        halt_id = str(halt_sig.get("halt_id", ""))
        want_halt = str(opt(args, "require_halt_id", "") or "")
        if want_halt and halt_id != want_halt:
            raise RuntimeError("window-halt halt_id mismatch; refusing stop")

        if not checkpoint.state.get("halt_done"):
            if opt(args, "guard_disable_command"):
                run_cmd(opt(args, "guard_disable_command"), "guard disable")
            run_cmd(opt(args, "stop_command"), "node stop")
            wait_process_absent(opt(args, "process_pattern"), pgrep_cmd)
            checkpoint.update(halt_done=True, phase="HALTED")
        else:
            log("checkpoint says halt already done; skipping stop")

        start_sig = wait_control(relay, checkpoint, "window-start", round_no, report)
        anchor = start_sig.get("anchor") or {}
        ah, ad = int(anchor.get("height", 0)), str(anchor.get("digest", "")).lower()
        if ah <= 0 or not HEX64.match(ad):
            raise RuntimeError("window-start lacks valid anchor height/digest")
        exp_h = opt(args, "require_anchor_height")
        exp_d = str(opt(args, "require_anchor_digest", "") or "").lower()
        if exp_h is not None and int(exp_h) != ah:
            raise RuntimeError("window-start anchor height differs from local pin")
        if exp_d and exp_d != ad:
            raise RuntimeError("window-start anchor digest differs from local pin")
        local_plan_pin = str(opt(args, "require_plan_sha256", "") or "").lower()
        if local_plan_pin and str(start_sig.get("plan_sha256", "")).lower() != local_plan_pin:
            raise RuntimeError("window-start plan hash mismatch; refusing apply/start")
        if not HEX64.match(str(start_sig.get("plan_sha256", "")).lower()):
            raise RuntimeError("window-start lacks a valid plan_sha256")
        fetch_staged_toml(relay, args, start_sig, seat)

        live_keys = opt(args, "live_keys")
        live_toml = opt(args, "live_toml")
        staged_keys = opt(args, "staged_keys")
        staged_toml = opt(args, "staged_toml")
        key_backup = live_keys + f".pre-r{round_no}-backup"
        toml_backup = live_toml + f".pre-r{round_no}-backup"

        if not checkpoint.state.get("apply_done"):
            if not checkpoint.state.get("backups_done"):
                if not checkpoint.state.get("pre_backup_live_keys_sha256"):
                    # Commit pre-mutation evidence before creating or using any
                    # backup. A crash after partial application must not compare
                    # old backups with already-mutated live files on resume.
                    checkpoint.update(pre_backup_live_keys_sha256=sha256_file(live_keys),
                                      pre_backup_live_toml_sha256=sha256_file(live_toml))
                backup_once(live_keys, key_backup, checkpoint.state.get("pre_backup_live_keys_sha256", ""))
                backup_once(live_toml, toml_backup, checkpoint.state.get("pre_backup_live_toml_sha256", ""))
                checkpoint.update(backups_done=True,
                                  key_backup_sha256=sha256_file(key_backup),
                                  toml_backup_sha256=sha256_file(toml_backup))
            consensus = pf["consensus"]
            archive = pf["archive"]
            if os.path.exists(consensus) and os.path.exists(archive):
                raise RuntimeError(
                    "both live consensus and archive path exist; refusing ambiguous move. "
                    "Inspect manually and choose a fresh archive path")
            if os.path.exists(consensus):
                shutil.move(consensus, archive)
                log(f"consensus journal moved aside: {archive}")
            elif os.path.exists(archive):
                log("consensus archive already exists and live consensus is absent; treating as resumed move")
            else:
                log("WARNING: consensus directory already absent; recording operator-verifiable fact")
            copy_atomic_secret(staged_keys, live_keys)
            copy_atomic_public(staged_toml, live_toml)
            if sha256_file(live_keys) != sha256_file(staged_keys):
                raise RuntimeError("live keys hash does not match staged artifact after install")
            if sha256_file(live_toml) != sha256_file(staged_toml):
                raise RuntimeError("live toml hash does not match staged artifact after install")
            if opt(args, "fault_inject_after_install", False):
                # Rehearsal-only hard-crash hook: os._exit bypasses checkpointing
                # exactly like kill -9 after file mutation but before apply_done.
                log("FAULT INJECTION: exiting after key/toml install before apply_done checkpoint")
                os._exit(99)
            checkpoint.update(apply_done=True, phase="APPLIED",
                              key_backup=key_backup, toml_backup=toml_backup,
                              journal_archive=archive, anchor_height=ah, anchor_digest=ad)
        else:
            log("checkpoint says apply already done; skipping file mutations")

        boot_log = opt(args, "boot_log_file")
        offset = int(checkpoint.state.get("boot_log_offset") or 0)
        if boot_log and not checkpoint.state.get("boot_log_offset"):
            offset = os.path.getsize(boot_log) if os.path.isfile(boot_log) else 0
            checkpoint.update(boot_log_offset=offset)
        if not checkpoint.state.get("start_done"):
            if process_matches(opt(args, "process_pattern"), pgrep_cmd):
                log("process pattern already present before start; treating as resumed start and verifying boot evidence")
            else:
                run_cmd(opt(args, "start_command"), "node start")
            wait_process_present(opt(args, "process_pattern"), pgrep_cmd)
            if boot_log:
                wait_boot_evidence(boot_log, offset, opt(args, "process_pattern"), pgrep_cmd)
            elif opt(args, "require_boot_evidence", True):
                raise RuntimeError("boot_log_file is required for safe automated start evidence")
            if opt(args, "guard_enable_command"):
                run_cmd(opt(args, "guard_enable_command"), "guard enable")
            checkpoint.update(start_done=True, phase="STARTED_CLEAN")
        report("STARTED_CLEAN", anchor_height=ah, anchor_digest=ad)
        log("cutover agent complete: staged artifacts applied, journal archived, clean boot evidence accepted")
    except SystemExit:
        raise
    except Exception as e:
        log(f"FATAL: {type(e).__name__}: {str(e)[:600]}")
        raise SystemExit(2)


if __name__ == "__main__":
    main()

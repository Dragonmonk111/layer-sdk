#!/usr/bin/env python3
"""r6-census-report.py — non-secret validator census reporter.

Publishes/writes census-<ed25519-prefix>.json for r6-window.py. Census evidence
never requires keys.json: height/digest comes from explicit operator input or a
log tail; sharing_fp16 comes from explicit input or the non-secret r6-agent
checkpoint. keys_for_token is used only when the operator deliberately chooses
sealed_blob token opening instead of the preferred external opener→token_fd path.
The report carries no local paths, key material, tokens, or raw log lines.

One-shot example:
  python3 r6-census-report.py --config r6-census.json \
    --moniker home-vb --seat 42031ea0 --log-file /path/slay3rd.log \
    --r6-checkpoint /path/r6-work/r6-state.json --out census.json

Relay publication is optional and uses the same pinned-TLS Relay class as
r6-agent.py. GET remains unauthenticated by design; PUT uses the seat token.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import sys
import tempfile
import time
from datetime import datetime, timezone

ANSI_RE = re.compile(r"\x1b\[[0-9;]*m")
TIP_RE = re.compile(r"height=(\d+)[^\n\r]*?digest=([0-9a-fA-F]{16,64})")
HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX16 = re.compile(r"^[0-9a-f]{16}$")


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


def load_r6_agent():
    here = os.path.dirname(os.path.abspath(__file__))
    path = os.path.join(here, "r6-agent.py")
    if not os.path.isfile(path):
        raise RuntimeError("r6-agent.py must be beside r6-census-report.py for relay publication")
    spec = importlib.util.spec_from_file_location("r6_agent_mod", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def load_config(path):
    if not path:
        return {}
    cfg = read_json(path, "census config")
    if not isinstance(cfg, dict):
        raise RuntimeError("census config must be a JSON object")
    for forbidden in ("token", "ed25519_seed_hex", "ed25519_private_hex", "share_hex"):
        if forbidden in cfg:
            raise RuntimeError(f"config must not contain secret field {forbidden}")
    return cfg


def opt(args, name, default=None):
    val = getattr(args, name, None)
    if val is not None:
        return val
    return args.config_data.get(name, default)


def seat_from_args(args):
    seat = str(opt(args, "seat", "") or "").lower()
    if not seat:
        sr = opt(args, "share_request")
        if sr:
            obj = read_json(sr, "share-request")
            seat = str(obj.get("ed25519_public_hex", "")).lower()
    if not re.fullmatch(r"[0-9a-f]{8,64}", seat or ""):
        raise RuntimeError("seat must be an ed25519 prefix/full key (or derivable from share_request)")
    return seat


def evidence_from_log(path):
    with open(path, "rb") as f:
        try:
            f.seek(0, os.SEEK_END)
            size = f.tell()
            f.seek(max(0, size - 1024 * 1024), os.SEEK_SET)
        except OSError:
            pass
        raw = f.read().decode(errors="replace")
    clean = ANSI_RE.sub("", raw)
    matches = TIP_RE.findall(clean)
    if not matches:
        return None, None, False
    h, d = matches[-1]
    d = d.lower()
    return int(h), d, len(d) == 64


def sharing_fp(args):
    fp = str(opt(args, "sharing_fp16", "") or "").lower()
    if not fp:
        cp = opt(args, "r6_checkpoint")
        if cp:
            obj = read_json(cp, "r6 checkpoint")
            fp = str(obj.get("sharing_fp16", "")).lower()
    if fp and not HEX16.match(fp):
        raise RuntimeError("sharing_fp16 must be exactly 16 hex chars")
    return fp or None


def next_seq(state_path):
    state = read_json(state_path, "census local state", missing_ok=True) if state_path else {}
    seq = int(state.get("seq") or 0) + 1
    if state_path:
        atomic_write(state_path, json.dumps({"seq": seq}, sort_keys=True).encode() + b"\n")
    return seq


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
        keys_path = opt(args, "keys_for_token")
        if not keys_path:
            raise RuntimeError("sealed census token requires keys_for_token in config/CLI")
        return mod.open_sealed_token(keys_path, sealed,
                                     kem_keys_json=opt(args, "kem_keys_json", "") or "",
                                     kem_pem=opt(args, "kem_pem", "") or "")
    token_file = opt(args, "token_file")
    if token_file:
        if os.name == "posix" and (os.stat(token_file).st_mode & 0o077):
            print("WARNING: token_file is group/other-readable", file=sys.stderr)
        with open(token_file, "rb") as f:
            return f.read().decode().strip()
    token = opt(args, "token")
    if token:
        if not opt(args, "allow_argv_token", False):
            raise RuntimeError("refusing argv token; use token_fd/token_file")
        return token
    raise RuntimeError("relay publication requires token_fd or token_file")


def make_report(args):
    seat = seat_from_args(args)
    moniker = opt(args, "moniker")
    if not moniker:
        raise RuntimeError("moniker is required")
    height = opt(args, "height")
    digest = opt(args, "digest")
    complete = False
    source = "operator-explicit"
    if height is None or not digest:
        log_file = opt(args, "log_file")
        if not log_file or not os.path.isfile(log_file):
            raise RuntimeError("supply --height+--digest or a readable --log-file")
        height, digest, complete = evidence_from_log(log_file)
        source = "log-tail"
        if height is None:
            raise RuntimeError("no height/digest evidence found in the last log megabyte")
    else:
        digest = str(digest).lower()
        complete = bool(HEX64.match(digest))
    if not re.fullmatch(r"[0-9a-f]{16,64}", str(digest).lower()):
        raise RuntimeError("digest evidence must be 16..64 hex chars; exact AT classification needs 64")
    report = {
        "type": "r6-census",
        "version": 1,
        "seat": seat[:8],
        "moniker": moniker,
        "seq": next_seq(opt(args, "state_path", "./r6-census-state.json")),
        "ts": utcnow(),
        "height": int(height),
        "digest": str(digest).lower(),
        "digest_complete": bool(complete),
        "evidence_source": source,
    }
    fp = sharing_fp(args)
    if fp:
        report["sharing_fp16"] = fp
    process = opt(args, "process_state")
    if process:
        if process not in ("up", "down", "unknown"):
            raise RuntimeError("process_state must be up/down/unknown")
        report["process"] = process
    return report


def publish_or_write(args, report):
    data = json.dumps(report, indent=1, sort_keys=True).encode() + b"\n"
    out = opt(args, "out")
    relay_url = opt(args, "relay")
    if relay_url:
        mod = load_r6_agent()
        relay = mod.Relay(relay_url, acquire_token(args),
                          tls_fingerprint=opt(args, "tls_fingerprint", "") or "",
                          allow_insecure_http=bool(opt(args, "allow_insecure_http", False)))
        name = f"census-{report['seat']}.json"
        try:
            relay.put(name, data)
        except Exception:
            # Lost local state must not strand the reporter at seq=1. Recover
            # the relay's current sequence once and retry monotonically.
            old_raw = relay.get(name)
            if not old_raw:
                raise
            try:
                old = json.loads(old_raw.decode())
                old_seq = int(old.get("seq") or 0)
            except Exception:
                raise
            if old_seq < int(report["seq"]):
                raise
            report["seq"] = old_seq + 1
            state_path = opt(args, "state_path", "./r6-census-state.json")
            if state_path:
                atomic_write(state_path, json.dumps({"seq": report["seq"]}, sort_keys=True).encode() + b"\n")
            data = json.dumps(report, indent=1, sort_keys=True).encode() + b"\n"
            relay.put(name, data)
        print(f"published census-{report['seat']}.json seq={report['seq']}")
    if out:
        atomic_write(out, data)
        print(f"wrote {out} sha256={hashlib.sha256(data).hexdigest()}")
    if not out and not relay_url:
        print(data.decode(), end="")


def build_parser():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config")
    ap.add_argument("--moniker")
    ap.add_argument("--seat")
    ap.add_argument("--share-request", dest="share_request")
    ap.add_argument("--height", type=int)
    ap.add_argument("--digest")
    ap.add_argument("--log-file", dest="log_file")
    ap.add_argument("--sharing-fp16", dest="sharing_fp16")
    ap.add_argument("--r6-checkpoint", dest="r6_checkpoint")
    ap.add_argument("--process-state", dest="process_state")
    ap.add_argument("--state-path", dest="state_path")
    ap.add_argument("--out")
    ap.add_argument("--relay")
    ap.add_argument("--tls-fingerprint", dest="tls_fingerprint")
    ap.add_argument("--token-fd", type=int, dest="token_fd")
    ap.add_argument("--token-file", dest="token_file")
    ap.add_argument("--sealed-blob", dest="sealed_blob")
    ap.add_argument("--keys-for-token", dest="keys_for_token")
    ap.add_argument("--kem-pem", dest="kem_pem")
    ap.add_argument("--kem-keys-json", dest="kem_keys_json")
    ap.add_argument("--token")
    ap.add_argument("--allow-argv-token", action="store_true", default=None)
    ap.add_argument("--allow-insecure-http", action="store_true", default=None)
    ap.add_argument("--interval-secs", type=int, dest="interval_secs")
    return ap


def main():
    ap = build_parser()
    args = ap.parse_args()
    args.config_data = load_config(args.config)
    try:
        interval = int(opt(args, "interval_secs", 0) or 0)
        while True:
            report = make_report(args)
            publish_or_write(args, report)
            if interval <= 0:
                break
            time.sleep(interval)
    except Exception as e:
        print(f"FATAL: {type(e).__name__}: {str(e)[:500]}", file=sys.stderr)
        raise SystemExit(2)


if __name__ == "__main__":
    main()

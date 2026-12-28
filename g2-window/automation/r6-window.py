#!/usr/bin/env python3
"""r6-window.py — conservative R6 cutover planner/scaffold.

This does NOT stop, start, or reconfigure live validators. It produces a
hard-gated window plan and regenerated node.toml artifacts. Live execution
remains a separate reviewed step until the rehearsal gates pass.

Improvements over window-r5.py:
  * noninteractive by explicit --yes; no EOFError in unattended operation;
  * donors are mandatory in every generated toml, incumbents included;
  * path preservation is mandatory unless --allow-default-paths is explicit;
  * census classifies AT / BEHIND / AHEAD / DIGEST-MISMATCH / UNKNOWN;
  * correct-signer quorum is counted from executable AT-anchor seats, not
    process liveness or TCP ports;
  * plan/artifact hashes are emitted for pinning and later relay publication.

Census input JSON shape (non-secret, operator/chain-observer generated):
[
  {"moniker":"ovh-uk1", "height":14607928,
   "digest":"<64 hex>", "sharing_fp16":"009257a9968cf686",
   "collected_at":"…Z"},
  …
]
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
from datetime import datetime, timezone

HEX64 = re.compile(r"^[0-9a-f]{64}$")
HEX16 = re.compile(r"^[0-9a-f]{16}$")


def utcnow():
    return datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")


def sha256_bytes(data):
    return hashlib.sha256(data).hexdigest()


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


def read_json(path, what):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception as e:
        raise RuntimeError(f"cannot parse {what} at {path}: {e}")


def safe_name(mon):
    return re.sub(r"[^A-Za-z0-9_.-]+", "_", mon)


def parse_anchor_env(path):
    vals = {}
    for line in open(path):
        if "=" in line and not line.strip().startswith("#"):
            k, v = line.strip().split("=", 1)
            vals[k] = v.strip().strip('"')
    return int(vals["ANCHOR_HEIGHT"]), vals["ANCHOR_DIGEST"].lower()


def normalize_census_rows(data, what):
    if isinstance(data, dict) and isinstance(data.get("seats"), list):
        data = data["seats"]
    elif isinstance(data, dict) and data.get("type") == "r6-census":
        data = [data]
    if not isinstance(data, list):
        raise RuntimeError(f"{what} must be a list, census artifact, or object containing a seats list")
    rows = []
    for row in data:
        if not isinstance(row, dict) or not row.get("moniker"):
            raise RuntimeError("census rows require moniker")
        out = dict(row)
        if "height" in out:
            out["height"] = int(out["height"])
        if "digest" in out and out["digest"] is not None:
            out["digest"] = str(out["digest"]).lower()
        if "sharing_fp16" in out and out["sharing_fp16"] is not None:
            out["sharing_fp16"] = str(out["sharing_fp16"]).lower()
        rows.append(out)
    return rows


def load_census(path):
    if not path:
        return []
    if os.path.isdir(path):
        rows = []
        for fn in sorted(os.listdir(path)):
            if fn.startswith("census-") and fn.endswith(".json"):
                rows.extend(normalize_census_rows(read_json(os.path.join(path, fn), fn), fn))
        return rows
    return normalize_census_rows(read_json(path, "seat census"), "seat census")


def load_r6_agent():
    here = os.path.dirname(os.path.abspath(__file__))
    path = os.path.join(here, "r6-agent.py")
    if not os.path.isfile(path):
        raise RuntimeError("r6-agent.py must be beside r6-window.py for relay census fetch")
    spec = importlib.util.spec_from_file_location("r6_agent_mod", path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def fetch_relay_census(args, outdir):
    if not args.relay:
        raise RuntimeError("--fetch-census requires --relay")
    mod = load_r6_agent()
    # Relay GET is intentionally unauthenticated. The empty token is never sent
    # because this function performs no PUT.
    relay = mod.Relay(args.relay, "", tls_fingerprint=args.tls_fingerprint or "",
                      allow_insecure_http=bool(args.allow_insecure_http))
    stamp = utcnow().replace("-", "").replace(":", "")
    inbox = os.path.join(outdir, f"census-fetch-{stamp}")
    os.makedirs(inbox, exist_ok=False)
    rows = []
    for name in sorted(relay.manifest()):
        if not (name.startswith("census-") and name.endswith(".json")):
            continue
        data = relay.get(name)
        if data is None:
            continue
        atomic_write(os.path.join(inbox, name), data)
        rows.extend(normalize_census_rows(json.loads(data.decode()), name))
    return rows, inbox


def merge_census_rows(rows):
    """Choose newest row per moniker; equal-seq conflicts are hard evidence."""
    bymon = {}
    for row in rows:
        mon = row["moniker"]
        old = bymon.get(mon)
        if old is None:
            bymon[mon] = row
            continue
        key = (int(row.get("seq") or 0), str(row.get("ts") or ""))
        oldkey = (int(old.get("seq") or 0), str(old.get("ts") or ""))
        if key == oldkey and (row.get("height"), row.get("digest")) != (old.get("height"), old.get("digest")):
            raise RuntimeError(f"conflicting census rows for {mon} at the same seq/ts")
        if key > oldkey:
            bymon[mon] = row
    return list(bymon.values())


def classify_census(validators, census, anchor_h, anchor_d, expected_fp16=""):
    bymon = {r["moniker"]: r for r in census}
    out = []
    for v in validators:
        mon = v["moniker"]
        row = bymon.get(mon)
        item = {"moniker": mon, "validator_index": v["validator_index"], "status": "UNKNOWN",
                "bootstrap_signer_ready": False}
        if row:
            item.update({k: row.get(k) for k in ("height", "digest", "sharing_fp16", "collected_at") if k in row})
            h = row.get("height")
            d = row.get("digest")
            fp = row.get("sharing_fp16")
            if h is None:
                item["status"] = "UNKNOWN"
            elif h < anchor_h:
                item["status"] = "BEHIND"
                item["gap"] = anchor_h - h
            elif h > anchor_h:
                item["status"] = "AHEAD-DEAD-END-FORK-RISK"
                item["gap"] = h - anchor_h
            elif not d or not HEX64.match(str(d)) or row.get("digest_complete") is False:
                item["status"] = "UNKNOWN-INCOMPLETE-DIGEST"
            elif d != anchor_d:
                item["status"] = "DIGEST-MISMATCH"
            else:
                item["status"] = "AT"
                fp_ok = (not expected_fp16) or (fp == expected_fp16.lower())
                item["bootstrap_signer_ready"] = bool(fp_ok)
                if not fp_ok:
                    item["status"] = "AT-WRONG-POLYNOMIAL-OR-UNREPORTED"
        out.append(item)
    return out


def validate_anchor(height, digest):
    if int(height) <= 0:
        raise RuntimeError("anchor height must be positive")
    if not HEX64.match(str(digest).lower()):
        raise RuntimeError("anchor digest must be 64 lowercase hex chars")


def old_toml_for(mon, args):
    mapping = {}
    if args.old_toml_map:
        mapping = read_json(args.old_toml_map, "old toml map")
    if mon in mapping:
        path = mapping[mon]
        return path if os.path.isfile(path) else None
    if args.old_toml_dir:
        candidate = os.path.join(args.old_toml_dir, f"node-toml-{safe_name(mon)}.toml")
        if os.path.isfile(candidate):
            return candidate
        candidate2 = os.path.join(args.old_toml_dir, f"{safe_name(mon)}.toml")
        if os.path.isfile(candidate2):
            return candidate2
    return None


def generate_tomls(shared, anchor_h, anchor_d, donors, outdir, args):
    mk = os.path.abspath(args.mk_node_toml or os.path.join(os.path.dirname(__file__), "..", "mk-node-toml.py"))
    if not os.path.isfile(mk):
        raise RuntimeError(f"mk-node-toml.py not found at {mk}")
    artifacts = []
    missing_old = [v["moniker"] for v in shared["validators"] if not old_toml_for(v["moniker"], args)]
    if missing_old and not args.allow_default_paths:
        raise RuntimeError(
            "missing live/old toml inputs for path preservation: " + ",".join(missing_old) +
            "; refusing silent /data defaults. Supply --old-toml-dir/--old-toml-map or explicitly --allow-default-paths")
    donor_arg = ",".join(donors)
    for v in shared["validators"]:
        mon = v["moniker"]
        cmd = [sys.executable, mk, args.shared, mon, str(anchor_h), anchor_d]
        old = old_toml_for(mon, args)
        if old:
            cmd.append(old)
        cmd += ["--state-sync-donors", donor_arg]
        res = subprocess.run(cmd, capture_output=True, text=True)
        if res.returncode != 0:
            raise RuntimeError(f"mk-node-toml failed for {mon}: {(res.stderr or res.stdout)[-400:]}")
        body = res.stdout.encode()
        # hard structural gates: every toml has anchor, donors, and exact index
        text = body.decode()
        if "restart_anchor" not in text or "[state_sync]" not in text:
            raise RuntimeError(f"generated toml for {mon} lacks restart_anchor/state_sync")
        if f"validator_index = {v['validator_index']}" not in text:
            raise RuntimeError(f"generated toml for {mon} has wrong/missing validator index")
        if f"committee_activation_height = {anchor_h}" not in text:
            raise RuntimeError(f"generated toml for {mon} lacks committee_activation_height at the anchor")
        if args.halted_chain_anchor:
            if "halted_chain_anchor" not in text:
                # Placement is operational, not cosmetic: appending this key at
                # EOF once nested it under [[peers]] and serde silently dropped
                # it. Put it immediately under the [state_sync] header.
                text = text.replace("[state_sync]\n", "[state_sync]\nhalted_chain_anchor = true\n", 1)
                body = text.encode()
            if "halted_chain_anchor = true" not in text:
                raise RuntimeError(f"generated toml for {mon} lacks halted_chain_anchor=true")
        # Version-stamp by exact anchor. Never overwrite a different artifact
        # under an ambiguous same name (G2 lesson 2).
        fn = f"node-toml-{safe_name(mon)}-h{anchor_h}-{anchor_d[:8]}.toml"
        path = os.path.join(outdir, fn)
        if os.path.exists(path):
            with open(path, "rb") as f:
                if f.read() != body:
                    raise RuntimeError(f"refusing to overwrite differing artifact {fn}; choose a fresh out-dir")
        else:
            atomic_write(path, body)
        artifacts.append({"moniker": mon, "validator_index": v["validator_index"],
                          "seat": str(v["ed25519_public_hex"]).lower(),
                          "name": fn, "sha256": sha256_bytes(body),
                          "path_preserved_from": old or ""})
    return artifacts, missing_old


def acquire_publish_token(args, mod):
    if args.token_fd is not None:
        chunks = []
        while True:
            b = os.read(int(args.token_fd), 4096)
            if not b:
                break
            chunks.append(b)
        os.close(int(args.token_fd))
        return b"".join(chunks).decode().strip()
    if args.sealed_blob:
        if not args.keys:
            raise RuntimeError("--sealed-blob publication requires --keys for token opening")
        return mod.open_sealed_token(args.keys, args.sealed_blob,
                                     kem_keys_json=args.kem_keys_json or "",
                                     kem_pem=args.kem_pem or "")
    if args.token_file:
        if os.name == "posix" and (os.stat(args.token_file).st_mode & 0o077):
            print("WARNING: coordinator token_file is group/other-readable", file=sys.stderr)
        with open(args.token_file, "rb") as f:
            return f.read().decode().strip()
    raise RuntimeError("--publish requires --token-fd, --token-file, or --sealed-blob")


def publish_plan_artifacts(args, plan_path, pdata, anchor_env_path, anchor_env, artifacts):
    if not args.relay:
        raise RuntimeError("--publish requires --relay")
    mod = load_r6_agent()
    token = acquire_publish_token(args, mod)
    relay = mod.Relay(args.relay, token, tls_fingerprint=args.tls_fingerprint or "",
                      allow_insecure_http=bool(args.allow_insecure_http))
    uploads = [(os.path.basename(plan_path), pdata),
               (os.path.basename(anchor_env_path), anchor_env)]
    for ent in artifacts:
        path = os.path.join(os.path.dirname(plan_path), ent["name"])
        with open(path, "rb") as f:
            body = f.read()
        if sha256_bytes(body) != ent["sha256"]:
            raise RuntimeError(f"generated artifact hash changed before publication: {ent['name']}")
        uploads.append((ent["name"], body))
    for name, body in uploads:
        relay.put_once(name, body)
    print(f"published {len(uploads)} immutable window artifacts to relay")


def plan(args):
    shared = read_json(args.shared, "shared roster")
    validators = shared.get("validators")
    if not isinstance(validators, list) or not validators:
        raise RuntimeError("shared roster has no validators")
    indices = []
    keys = []
    for v in validators:
        for k in ("moniker", "validator_index", "ed25519_public_hex", "p2p_address"):
            if k not in v:
                raise RuntimeError(f"shared roster validator lacks {k}")
        indices.append(int(v["validator_index"]))
        pk = str(v["ed25519_public_hex"]).lower()
        if not HEX64.match(pk):
            raise RuntimeError(f"shared roster validator {v.get('moniker')} has invalid ed25519 key")
        keys.append(pk)
    if sorted(indices) != list(range(len(validators))):
        raise RuntimeError("shared roster validator_index values must be exactly 0..n-1")
    if len(set(keys)) != len(keys):
        raise RuntimeError("shared roster contains duplicate ed25519 keys")
    if args.anchor_file:
        anchor_h, anchor_d = parse_anchor_env(args.anchor_file)
    else:
        anchor_h, anchor_d = int(args.anchor_height), str(args.anchor_digest).lower()
    validate_anchor(anchor_h, anchor_d)
    donors = [d.strip() for d in (args.state_sync_donors or "").split(",") if d.strip()]
    if len(donors) < int(args.min_donors):
        raise RuntimeError(f"need at least {args.min_donors} state-sync donors in every toml")
    for d in donors:
        if ":" not in d:
            raise RuntimeError(f"donor must be host:port: {d}")
    outdir = os.path.abspath(args.out_dir)
    os.makedirs(outdir, exist_ok=True)
    census_rows = load_census(args.census)
    census_inbox = ""
    if args.fetch_census:
        fetched, census_inbox = fetch_relay_census(args, outdir)
        census_rows.extend(fetched)
    census = merge_census_rows(census_rows)
    expected_fp = (args.expected_sharing_fp16 or "").lower()
    if expected_fp and not HEX16.match(expected_fp):
        raise RuntimeError("expected sharing fp16 must be exactly 16 hex chars")
    if not expected_fp and not args.allow_unverified_polynomial:
        raise RuntimeError("expected_sharing_fp16 is mandatory; correct-signer planning cannot count an unverified polynomial")
    classified = classify_census(validators, census, anchor_h, anchor_d, expected_fp)
    ready = [x["moniker"] for x in classified if x["bootstrap_signer_ready"]]
    bad = [x for x in classified if x["status"] in ("DIGEST-MISMATCH", "AHEAD-DEAD-END-FORK-RISK", "AT-WRONG-POLYNOMIAL-OR-UNREPORTED")]
    if bad and not args.allow_bad_census:
        raise RuntimeError("census contains seats unsafe for bootstrap: " + json.dumps(bad, sort_keys=True))
    n = len(validators)
    required_bootstrap = (int(args.required_bootstrap_signers) if args.required_bootstrap_signers is not None
                          else n - ((n - 1) // 3))
    if len(ready) < required_bootstrap and not args.allow_short_quorum:
        raise RuntimeError(
            f"only {len(ready)} AT-anchor correct signers ready; require {required_bootstrap}. "
            "This is correct-signer arithmetic, not process/TCP liveness.")
    if not args.yes:
        raise RuntimeError("unattended planner requires explicit --yes after reviewing inputs")

    artifacts, missing_old = generate_tomls(shared, anchor_h, anchor_d, donors, outdir, args)
    plan_obj = {
        "type": "r6-window-plan",
        "version": 1,
        "generated_at": utcnow(),
        "chain_id": shared.get("chain_id"),
        "anchor": {"height": anchor_h, "digest": anchor_d},
        "expected_sharing_fp16": expected_fp,
        "state_sync_donors": donors,
        "halted_chain_anchor_policy": bool(args.halted_chain_anchor),
        "census": classified,
        "census_fetch_inbox": census_inbox,
        "bootstrap_signers_ready": ready,
        "required_bootstrap_signers": required_bootstrap,
        "artifacts": artifacts,
        "missing_old_toml_inputs": missing_old,
        "operator_procedure": [
            "stop node under coordinator GO; disable watchdog/guard first",
            "backup live keys/config/data",
            "install staged keys.json.g2 as live keys.json only at GO",
            "install the seat's hash-pinned node.toml, preserving local path policy",
            "mv {data_dir}/consensus aside; keep {data_dir}/app",
            "start; require boot evidence consensus initialized current_view=1",
            "publish post-start census; success metric is post-anchor finalization by correct signers",
        ],
        "non_execution_notice": "this planner performed no live halt/apply/start actions",
    }
    pdata = json.dumps(plan_obj, indent=1, sort_keys=True).encode() + b"\n"
    stamp = utcnow().replace("-", "").replace(":", "").replace("Z", "Z")
    plan_path = os.path.join(outdir, f"window-plan-{stamp}.json")
    if os.path.exists(plan_path):
        raise RuntimeError(f"plan path unexpectedly exists: {plan_path}")
    atomic_write(plan_path, pdata)
    anchor_env = f"ANCHOR_HEIGHT={anchor_h}\nANCHOR_DIGEST={anchor_d}\n".encode()
    anchor_env_name = f"anchor-h{anchor_h}-{anchor_d[:8]}.env"
    anchor_env_path = os.path.join(outdir, anchor_env_name)
    if os.path.exists(anchor_env_path):
        with open(anchor_env_path, "rb") as f:
            if f.read() != anchor_env:
                raise RuntimeError(f"refusing to overwrite differing {anchor_env_name}")
    else:
        atomic_write(anchor_env_path, anchor_env)
    print(f"window plan written: {plan_path}")
    print(f"plan sha256: {sha256_bytes(pdata)}")
    if args.publish:
        publish_plan_artifacts(args, plan_path, pdata, anchor_env_path, anchor_env, artifacts)
    print(f"bootstrap signer-ready: {len(ready)}/{len(validators)} -> {', '.join(ready) or 'none'}")
    statuses = {}
    for row in classified:
        statuses[row["status"]] = statuses.get(row["status"], 0) + 1
    print("census statuses: " + json.dumps(statuses, sort_keys=True))
    print("NO LIVE ACTION TAKEN. Review plan + artifact hashes before any window execution.")


def build_parser():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--shared", required=True, help="ceremony shared.json roster")
    ap.add_argument("--anchor-height", type=int)
    ap.add_argument("--anchor-digest")
    ap.add_argument("--anchor-file", help="anchor.env alternative")
    ap.add_argument("--census", help="non-secret census JSON file or directory of census-*.json")
    ap.add_argument("--fetch-census", action="store_true", help="download public census-* artifacts from relay before planning")
    ap.add_argument("--relay")
    ap.add_argument("--tls-fingerprint", dest="tls_fingerprint")
    ap.add_argument("--allow-insecure-http", action="store_true")
    ap.add_argument("--expected-sharing-fp16", default="")
    ap.add_argument("--required-bootstrap-signers", type=int, default=None,
                    help="default derives N3f1 quorum from roster size")
    ap.add_argument("--state-sync-donors", required=True, help="comma-separated host:9090 donors for EVERY toml")
    ap.add_argument("--min-donors", type=int, default=2)
    ap.add_argument("--no-halted-chain-anchor", action="store_false", dest="halted_chain_anchor", default=True,
                    help="omit halted_chain_anchor=true only for an explicitly non-halted restart policy")
    ap.add_argument("--old-toml-dir")
    ap.add_argument("--old-toml-map", help="JSON moniker -> live/old toml path")
    ap.add_argument("--allow-default-paths", action="store_true")
    ap.add_argument("--allow-bad-census", action="store_true")
    ap.add_argument("--allow-short-quorum", action="store_true")
    ap.add_argument("--allow-unverified-polynomial", action="store_true",
                    help="rehearsal-only: allow planning without expected sharing fp16")
    ap.add_argument("--mk-node-toml")
    ap.add_argument("--publish", action="store_true", help="publish immutable plan/toml/anchor artifacts to relay as coordinator")
    ap.add_argument("--token-fd", type=int, dest="token_fd")
    ap.add_argument("--token-file", dest="token_file")
    ap.add_argument("--sealed-blob", dest="sealed_blob")
    ap.add_argument("--keys", help="keys.json used only to open a sealed coordinator token")
    ap.add_argument("--kem-pem", dest="kem_pem")
    ap.add_argument("--kem-keys-json", dest="kem_keys_json")
    ap.add_argument("--out-dir", required=True)
    ap.add_argument("--yes", action="store_true", help="explicit noninteractive confirmation")
    return ap


def main():
    args = build_parser().parse_args()
    try:
        if not args.anchor_file and (args.anchor_height is None or not args.anchor_digest):
            raise RuntimeError("supply --anchor-height+--anchor-digest or --anchor-file")
        plan(args)
    except Exception as e:
        print(f"FATAL: {type(e).__name__}: {str(e)[:700]}", file=sys.stderr)
        raise SystemExit(2)


if __name__ == "__main__":
    main()

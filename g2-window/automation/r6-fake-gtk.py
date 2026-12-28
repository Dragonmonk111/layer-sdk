#!/usr/bin/env python3
"""r6-fake-gtk.py — deterministic fake generate-testnet-keys for OFFLINE tests.

This shim is not cryptography and must never be used for a real ceremony. It
approximates the file/CLI control-plane contract exercised by r6-agent.py and
r6-orchestrate.py so relay ACLs, phase signals, restart behavior, canonical-set
pinning, and fingerprint consistency logic can be rehearsed without the real
GTK binary. It is NOT schema-faithful cryptography: share-request attestations,
dealing ciphertext envelopes, signed ack/log payloads, Sharing/Share encodings,
and Output encodings are dummy hashes. It does approximate the reveal-count
stdout note so orchestrator hard-gate control flow can be exercised, but it
does not implement cryptographic dealer-log selection/validation. A passing
fake rehearsal is therefore only control-plane evidence; the same driver must
be rerun with the real pinned GTK binary before any operational use.
"""

import argparse
import hashlib
import json
import os
import sys


def h(x):
    if isinstance(x, str):
        x = x.encode()
    return hashlib.sha256(x).hexdigest()


def readj(path):
    with open(path) as f:
        return json.load(f)


def writej(path, obj):
    os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
    with open(path, "w") as f:
        json.dump(obj, f, indent=1, sort_keys=True)
        f.write("\n")


def load_requests(directory):
    out = []
    for fn in sorted(os.listdir(directory)):
        if fn.endswith(".json"):
            out.append(readj(os.path.join(directory, fn)))
    return out


def pub(obj):
    return obj["ed25519_public_hex"].lower()


def short(x):
    return x.lower()[:8]


def cmd_keygen(args):
    os.makedirs(args.output_dir, exist_ok=True)
    seed = os.urandom(32).hex()
    public = h("fake-ed-public:" + seed)
    keys = {
        "fake_gtk": True,
        "moniker": args.name,
        "ed25519_private_hex": seed,
        "ed25519_public_hex": public,
        "p2p_address": args.p2p,
    }
    req = {
        "fake_gtk": True,
        "moniker": args.name,
        "ed25519_public_hex": public,
        "p2p_address": args.p2p,
    }
    writej(os.path.join(args.output_dir, "keys.json"), keys)
    writej(os.path.join(args.output_dir, "share-request.json"), req)


def quorum(n):
    return n - ((n - 1) // 3)


def cmd_assemble(args):
    reqs = load_requests(args.input_dir)
    if not reqs:
        raise SystemExit("no requests")
    key = h("fake-genesis-group:" + json.dumps(sorted(pub(x) for x in reqs)))
    os.makedirs(args.output_dir, exist_ok=True)
    validators = []
    ordered_reqs = sorted(reqs, key=pub)
    ordered_pks = [pub(x) for x in ordered_reqs]
    for i, req in enumerate(ordered_reqs):
        sharing = h("fake-sharing:" + key)
        share_obj = {
            "fake_gtk": True,
            "ed25519_public_hex": pub(req),
            "validator_index": i,
            "share_index": i + 1,
            "sharing_hex": sharing,
            "share_hex": h("fake-genesis-share:" + sharing + ":" + pub(req)),
            "threshold_public_key_hex": key,
            "threshold_required": quorum(len(ordered_reqs)),
            "threshold_total": len(ordered_reqs),
            "validator_public_keys": ordered_pks,
        }
        writej(os.path.join(args.output_dir, short(pub(req)), "bls-share.json"), share_obj)
        validators.append({
            "moniker": req.get("moniker", short(pub(req))),
            "validator_index": i,
            "ed25519_public_hex": pub(req),
            "p2p_address": req.get("p2p_address", "127.0.0.1:7001"),
        })
    writej(os.path.join(args.output_dir, "shared.json"), {
        "chain_id": args.chain_id,
        "validators": validators,
        "threshold_public_key_hex": key,
        "threshold_required": quorum(len(validators)),
        "threshold_total": len(validators),
    })


def cmd_finalize(args):
    keys = readj(args.keys)
    share = readj(args.bls_share)
    if pub(keys) != pub(share):
        raise SystemExit("share public key mismatch")
    keys.update({
        "sharing_hex": share["sharing_hex"],
        "share_hex": share.get("share_hex", share["sharing_hex"]),
        "threshold_public_key_hex": share["threshold_public_key_hex"],
        "threshold_required": share.get("threshold_required", keys.get("threshold_required", 0)),
        "threshold_total": share.get("threshold_total", keys.get("threshold_total", 0)),
        "validator_public_keys": share.get("validator_public_keys", keys.get("validator_public_keys", [])),
        "share_index": share.get("share_index", keys.get("share_index", 0)),
        "validator_index": share.get("validator_index", keys.get("validator_index", 0)),
    })
    writej(args.keys, keys)


def cmd_synth(args):
    shared = readj(args.shared)
    key = shared["threshold_public_key_hex"]
    n = len(shared["validators"])
    writej(args.out, {
        "fake_gtk": True,
        "chain_id": shared.get("chain_id", "fake-chain"),
        "round": 0,
        # The real Output encoding is opaque cryptographic bytes. For the
        # control-plane shim we deliberately make it carry the fake group key
        # so dkg-info -> deal/finalize continuity can be exercised without
        # implementing BLS output decoding.
        "output_hex": key,
        "threshold_public_key_hex": key,
        "threshold_required": quorum(n),
        "threshold_total": n,
    })


def cmd_info(args):
    players = sorted(load_requests(args.requests), key=pub)
    dealers = sorted(load_requests(args.dealers), key=pub)
    prev = readj(args.previous)
    info = {
        # Real DkgInfoFile fields:
        "chain_id": args.chain_id,
        "round": args.round,
        "players": [pub(x) for x in players],
        "dealers": [pub(x) for x in dealers],
        "previous_output_hex": prev["output_hex"],
        # Explicit shim-only metadata; real dkg-info does not carry these.
        "fake_gtk": True,
        "fake_threshold_public_key_hex": prev["threshold_public_key_hex"],
        "fake_previous_threshold_required": int(prev["threshold_required"]),
    }
    writej(args.out, info)


def cmd_deal(args):
    info = readj(args.info)
    keys = readj(args.keys)
    me = pub(keys)
    if me not in [x.lower() for x in info["dealers"]]:
        raise SystemExit("not a dealer")
    os.makedirs(args.out_dir, exist_ok=True)
    seed_path = os.path.join(args.out_dir, "dealer.seed")
    if os.path.exists(seed_path):
        seed_b = open(seed_path, "rb").read()
        if len(seed_b) != 32:
            raise SystemExit("dealer.seed exists but is not 32 raw bytes")
    else:
        seed_b = os.urandom(32)
        with open(seed_path, "wb") as f:
            f.write(seed_b)
    seed = seed_b.hex()
    pub_msg = h("fake-deal:" + seed)
    writej(os.path.join(args.out_dir, f"dealing-pub-{short(me)}.json"), {
        "fake_gtk": True,
        "dealer": me,
        "round": info["round"],
        "commitment": pub_msg,
        # Real DealingPubFile/DealingPrivFile schema uses pub_msg_hex. The
        # commitment key is shim-only compatibility metadata.
        "pub_msg_hex": pub_msg,
    })
    for player in info["players"]:
        writej(os.path.join(args.out_dir, f"dealing-priv-{short(me)}-for-{short(player)}.json"), {
            "fake_gtk": True,
            "dealer": me,
            "player": player.lower(),
            "round": info["round"],
            "pub_msg_hex": pub_msg,
            "payload": h("fake-priv:" + seed + ":" + player.lower()),
        })


def cmd_ack(args):
    keys = readj(args.keys)
    me = pub(keys)
    os.makedirs(args.out_dir, exist_ok=True)
    count = 0
    for fn in sorted(os.listdir(args.priv_dir)):
        if not (fn.startswith("dealing-priv-") and fn.endswith(f"-for-{short(me)}.json")):
            continue
        obj = readj(os.path.join(args.priv_dir, fn))
        dealer = str(obj["dealer"]).lower()
        writej(os.path.join(args.out_dir, f"ack-{short(me)}-to-{short(dealer)}.json"), {
            "fake_gtk": True,
            "player": me,
            "dealer": dealer,
            "round": readj(args.info)["round"],
            # Real AckFile carries only player/dealer/ack_hex. The round key is
            # shim-only metadata; ack_hex is a deterministic dummy encoding.
            "ack_hex": h("fake-ack:" + me + ":" + dealer + ":" + str(readj(args.info)["round"])),
        })
        count += 1
    # Real GTK exits successfully with zero acks; absence is meaningful input
    # to the dealer-log reveal phase, not a local tool failure.


def cmd_log(args):
    keys = readj(args.keys)
    me = pub(keys)
    if not os.path.isfile(args.seed_file):
        raise SystemExit("dealer seed missing")
    info = readj(args.info)
    suffix = f"-to-{short(me)}.json"
    acks = sorted(x for x in os.listdir(args.acks_dir) if x.startswith("ack-") and x.endswith(suffix))
    acked_shorts = set()
    ackdigests = []
    for fn in acks:
        acked_shorts.add(fn[len("ack-"):].split("-to-", 1)[0])
        with open(os.path.join(args.acks_dir, fn), "rb") as f:
            ackdigests.append(fn + ":" + hashlib.sha256(f.read()).hexdigest())
    seed_b = open(args.seed_file, "rb").read()
    seed = seed_b.hex()
    reveals = []
    for player in sorted(x.lower() for x in info["players"]):
        if short(player) not in acked_shorts:
            reveals.append({
                "player": player,
                "payload": h("fake-priv:" + seed + ":" + player),
            })
    os.makedirs(args.out_dir, exist_ok=True)
    writej(os.path.join(args.out_dir, f"log-{short(me)}.json"), {
        "fake_gtk": True,
        "dealer": me,
        "round": info["round"],
        "ack_count": len(acks),
        "reveals": reveals,
        "log_digest": h("fake-log:" + me + ":" + seed + ":" + str(info["round"]) + ":" + ",".join(ackdigests)),
    })


def fake_group_key(info):
    return (info.get("fake_threshold_public_key_hex")
            or info.get("previous_output_hex")
            or info.get("threshold_public_key_hex"))


def required_commitments(info):
    prev_required = int(info.get("fake_previous_threshold_required")
                        or info.get("threshold_required") or 0)
    return max(quorum(len(info.get("dealers") or [])), prev_required)


def cmd_observe(args):
    info = readj(args.info)
    group = fake_group_key(info)
    logs = [x for x in os.listdir(args.logs_dir) if x.startswith("log-") and x.endswith(".json")]
    required = required_commitments(info)
    if len(logs) < required:
        raise SystemExit(f"only {len(logs)} logs below required commitments {required}")
    reqs = {pub(x): x for x in load_requests(args.requests)}
    validators = []
    for i, pk in enumerate(sorted(x.lower() for x in info["players"])):
        req = reqs.get(pk, {})
        validators.append({
            "moniker": req.get("moniker", short(pk)),
            "validator_index": i,
            "ed25519_public_hex": pk,
            "p2p_address": req.get("p2p_address", "127.0.0.1:7001"),
        })
    # Approximate commonware's reveal classification closely enough for
    # control-plane negative tests: count reveals in the first required sorted
    # logs and emit the same human stdout note shape real GTK emits when the
    # classified revealed set is nonempty. This is not cryptographic selection.
    reveal_counts = {}
    for fn in sorted(logs)[:required]:
        try:
            obj = readj(os.path.join(args.logs_dir, fn))
        except Exception:
            continue
        for ent in obj.get("reveals") or []:
            pk = str(ent.get("player", "")).lower()
            if pk:
                reveal_counts[pk] = reveal_counts.get(pk, 0) + 1
    max_faults = (len(info["players"]) - 1) // 3
    revealed_count = sum(1 for c in reveal_counts.values() if c > max_faults)
    os.makedirs(args.out_dir, exist_ok=True)
    writej(os.path.join(args.out_dir, "shared.json"), {
        "chain_id": info.get("chain_id", "fake-chain"),
        "validators": validators,
        "threshold_public_key_hex": group,
        "threshold_required": quorum(len(info["players"])),
        "threshold_total": len(info["players"]),
    })
    writej(os.path.join(args.out_dir, f"dkg-output-{info['round']}.json"), {
        "fake_gtk": True,
        "chain_id": info.get("chain_id", "fake-chain"),
        "round": info["round"],
        "output_hex": h("fake-output:" + group + ":" + ",".join(sorted(logs))),
        "threshold_public_key_hex": group,
        "threshold_required": quorum(len(info["players"])),
        "threshold_total": len(info["players"]),
    })
    if revealed_count:
        print(f"  note: {revealed_count} player share(s) were revealed in dealer logs")


def cmd_dkg_finalize(args):
    info = readj(args.info)
    keys = readj(args.keys)
    me = pub(keys)
    if me not in [x.lower() for x in info["players"]]:
        raise SystemExit("not a player")
    logs = sorted(x for x in os.listdir(args.logs_dir) if x.startswith("log-") and x.endswith(".json"))
    if len(logs) < required_commitments(info):
        raise SystemExit("insufficient logs")
    logdigests = []
    for fn in logs:
        path = os.path.join(args.logs_dir, fn)
        with open(path, "rb") as f:
            logdigests.append(hashlib.sha256(f.read()).hexdigest())
        dealer_short = fn[len("log-"):-len(".json")]
        priv_name = f"dealing-priv-{dealer_short}-for-{short(me)}.json"
        priv_path = os.path.join(args.priv_dir, priv_name)
        if os.path.isfile(priv_path):
            continue
        log_obj = readj(path)
        reveals = log_obj.get("reveals") or []
        if not any(str(r.get("player", "")).lower() == me for r in reveals):
            raise SystemExit(f"no private dealing or public reveal for me in canonical {fn}")
    group = fake_group_key(info)
    sharing = h("fake-sharing:" + group + ":" + ",".join(logdigests))
    idx = sorted(x.lower() for x in info["players"]).index(me)
    players = sorted(x.lower() for x in info["players"])
    writej(args.out, {
        "fake_gtk": True,
        "ed25519_public_hex": me,
        "validator_index": idx,
        "share_index": idx + 1,
        "sharing_hex": sharing,
        "share_hex": h("fake-share:" + sharing + ":" + me),
        "threshold_public_key_hex": group,
        "threshold_required": quorum(len(players)),
        "threshold_total": len(players),
        "validator_public_keys": players,
    })


def build():
    ap = argparse.ArgumentParser()
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("keygen-share")
    p.add_argument("--output-dir", required=True)
    p.add_argument("--name", required=True)
    p.add_argument("--p2p", required=True)
    p.set_defaults(fn=cmd_keygen)
    p = sub.add_parser("assemble-genesis")
    p.add_argument("--input-dir", required=True)
    p.add_argument("--output-dir", required=True)
    p.add_argument("--chain-id", required=True)
    p.set_defaults(fn=cmd_assemble)
    p = sub.add_parser("finalize")
    p.add_argument("--keys", required=True)
    p.add_argument("--bls-share", required=True)
    p.set_defaults(fn=cmd_finalize)
    p = sub.add_parser("dkg-synthesize-genesis-output")
    p.add_argument("--keys", required=True)
    p.add_argument("--shared", required=True)
    p.add_argument("--verify-keys", required=True)
    p.add_argument("--out", required=True)
    p.set_defaults(fn=cmd_synth)
    p = sub.add_parser("dkg-info")
    p.add_argument("--requests", required=True)
    p.add_argument("--chain-id", required=True)
    p.add_argument("--round", type=int, required=True)
    p.add_argument("--dealers", required=True)
    p.add_argument("--previous", required=True)
    p.add_argument("--out", required=True)
    p.set_defaults(fn=cmd_info)
    p = sub.add_parser("dkg-deal")
    p.add_argument("--info", required=True)
    p.add_argument("--keys", required=True)
    p.add_argument("--out-dir", required=True)
    p.set_defaults(fn=cmd_deal)
    p = sub.add_parser("dkg-ack")
    p.add_argument("--info", required=True)
    p.add_argument("--keys", required=True)
    p.add_argument("--priv-dir", required=True)
    p.add_argument("--out-dir", required=True)
    p.set_defaults(fn=cmd_ack)
    p = sub.add_parser("dkg-log")
    p.add_argument("--info", required=True)
    p.add_argument("--keys", required=True)
    p.add_argument("--seed-file", required=True)
    p.add_argument("--acks-dir", required=True)
    p.add_argument("--out-dir", required=True)
    p.set_defaults(fn=cmd_log)
    p = sub.add_parser("dkg-observe")
    p.add_argument("--info", required=True)
    p.add_argument("--logs-dir", required=True)
    p.add_argument("--requests", required=True)
    p.add_argument("--out-dir", required=True)
    p.set_defaults(fn=cmd_observe)
    p = sub.add_parser("dkg-finalize")
    p.add_argument("--info", required=True)
    p.add_argument("--keys", required=True)
    p.add_argument("--priv-dir", required=True)
    p.add_argument("--logs-dir", required=True)
    p.add_argument("--requests", required=True)
    p.add_argument("--out", required=True)
    p.set_defaults(fn=cmd_dkg_finalize)
    return ap


def main():
    args = build().parse_args()
    args.fn(args)


if __name__ == "__main__":
    main()

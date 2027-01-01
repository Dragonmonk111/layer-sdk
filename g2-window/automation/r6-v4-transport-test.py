#!/usr/bin/env python3
"""r6-v4-transport-test — fixture validation of the v4 dealing transport wiring.

Exercises the agent's actual wrap/unwrap code paths (imported from
r6-agent.py) with the real jc-share binary:

  1. dealer-side wrap produces the v4 scheme with correct framing
  2. player-side unwrap is byte-identical to the original v1 dealing
  3. wrong-seed unwrap fails
  4. tampered transit artifact fails
  5. non-v4 artifact is rejected by the scheme gate
  6. bundle/spec identity mismatch is rejected (substitution attack)

Usage: python3 r6-v4-transport-test.py [--jc-share /path/to/jc-share]
"""

import argparse
import importlib.util
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile

HERE = os.path.dirname(os.path.abspath(__file__))


def load_agent_module():
    spec = importlib.util.spec_from_file_location("r6_agent", os.path.join(HERE, "r6-agent.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class FakeAgent:
    """Minimal stand-in carrying exactly the attrs the v4 helpers touch."""

    def __init__(self, wd, keys, jc_share):
        self.wd = wd
        self.keys = keys
        self.jc_share = jc_share
        self.me_short = "deadbeef"


def sh_capture(cmd, what):
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError(f"{what} failed: {(res.stderr or res.stdout)[-400:]}")
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jc-share", default=shutil.which("jc-share") or "jc-share")
    args = ap.parse_args()
    jc = os.path.abspath(args.jc_share) if os.path.isfile(args.jc_share) else args.jc_share
    mod = load_agent_module()

    wd = tempfile.mkdtemp(prefix="v4transport-test-")
    try:
        # two seats: dealer wraps, player unwraps
        player_seed = secrets.token_bytes(32)
        wrong_seed = secrets.token_bytes(32)
        player_keys = {"ed25519_private_hex": player_seed.hex()}
        wrong_keys = {"ed25519_private_hex": wrong_seed.hex()}

        player_wd = os.path.join(wd, "player")
        wrong_wd = os.path.join(wd, "wrong")
        dealer_wd = os.path.join(wd, "dealer")
        for d in (player_wd, wrong_wd, dealer_wd):
            os.makedirs(d)

        player = FakeAgent(player_wd, player_keys, jc)
        wrongseat = FakeAgent(wrong_wd, wrong_keys, jc)
        dealer = FakeAgent(dealer_wd, {"ed25519_private_hex": secrets.token_bytes(32).hex()}, jc)

        # player's public identity + bundle (as the startup hook produces)
        seedhex = mod.v4_seed_hex_path(player_wd, player_keys)
        bundle = os.path.join(player_wd, "keybundle.json")
        sh_capture([jc, "key-bundle", "--seed", "@" + seedhex,
                    "--out", bundle, "--operator", "player01"], "key-bundle")
        bobj = json.loads(open(bundle, encoding="utf-8").read())
        player_ed = bobj["ed25519_pub_hex"]

        # a synthetic v1 dealing file — stands in for exact GTK output bytes
        v1_bytes = json.dumps({
            "scheme": "x25519-xchacha20poly1305-v1",
            "ephem_hex": secrets.token_hex(32), "nonce_hex": secrets.token_hex(24),
            "ct_hex": secrets.token_hex(64),
        }, indent=1).encode()
        dealing = os.path.join(dealer_wd, "dealing-priv-dealer01-for-player01.json")
        open(dealing, "wb").write(v1_bytes)

        # 1+2: wrap then unwrap through the agent helpers — byte identity
        wrapped = dealing + ".v4wrap"
        mod.v4_wrap_file(dealer, bundle, dealing, wrapped)
        blob = open(wrapped, "rb").read()
        scheme = mod.v4_envelope_scheme(blob)
        assert scheme == mod.V4_SCHEME, f"transit scheme is {scheme}, expected v4"
        kem_len = len(bytes.fromhex(json.loads(blob.decode())["kem_ct_hex"]))
        assert kem_len == 1088 + 208, f"combined kem_ct is {kem_len} bytes, expected 1296"
        back = mod.v4_unwrap_bytes(player, blob, "test-dealing")
        assert back == v1_bytes, "unwrap is not byte-identical to the original v1 dealing"
        print("ok 1: wrap produces v4 with correct 1296-byte framing; unwrap byte-identical")

        # 3: wrong seed must fail
        try:
            mod.v4_unwrap_bytes(wrongseat, blob, "test-dealing")
            print("FAIL 2: wrong seed opened the envelope")
            return 1
        except RuntimeError:
            print("ok 2: wrong-seed unwrap rejected")

        # 4: tampered transit artifact must fail
        obj = json.loads(blob.decode())
        ct = bytearray(bytes.fromhex(obj["ct_hex"]))
        ct[0] ^= 1
        obj["ct_hex"] = ct.hex()
        try:
            mod.v4_unwrap_bytes(player, json.dumps(obj).encode(), "test-dealing")
            print("FAIL 3: tampered artifact opened")
            return 1
        except RuntimeError:
            print("ok 3: tampered transit artifact rejected")

        # 5: non-v4 artifact rejected by the scheme gate (mixed-fleet guard)
        assert mod.v4_envelope_scheme(v1_bytes) != mod.V4_SCHEME
        print("ok 4: bare v1 dealing fails the v4 scheme gate")

        # 6: bundle/spec identity mismatch — substitution attack rejected.
        # fabricate a bundle whose ed identity differs from the spec player
        class FakeRelay:
            def get(self, name):
                return open(bundle, "rb").read()
        fake = FakeAgent(dealer_wd, dealer.keys, jc)
        try:
            # spec says the player is some OTHER ed25519 key
            other_player = secrets.token_hex(32)
            mod.v4_fetch_bundles(fake, FakeRelay(), [other_player])
            print("FAIL 5: mismatched bundle identity accepted")
            return 1
        except RuntimeError as e:
            assert "substitution" in str(e) or "binds" in str(e), f"unexpected error: {e}"
            print("ok 5: bundle/spec identity mismatch rejected (substitution attack)")

        # 7: correct binding passes fetch (sanity of the positive path)
        os.unlink(os.path.join(dealer_wd, "bundles", f"keybundle-{player_ed[:8]}.json")) if os.path.isfile(
            os.path.join(dealer_wd, "bundles", f"keybundle-{player_ed[:8]}.json")) else None
        got = mod.v4_fetch_bundles(fake, FakeRelay(), [player_ed])
        assert player_ed in got
        print("ok 6: correctly-bound bundle passes fetch and identity check")

        print("V4 TRANSPORT FIXTURE: all checks passed")
        return 0
    finally:
        shutil.rmtree(wd, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())

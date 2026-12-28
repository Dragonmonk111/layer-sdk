#!/usr/bin/env python3
"""r6-orchestrate.py — coordinator state machine for an R6 DKG reshare.

Copy-and-extend replacement for dkg-orchestrate.py. It adds:
  * pinned TLS before bearer-token transmission;
  * no six-hour agent-style death clock;
  * explicit JSON phase signals;
  * canonical finalize-set pinning with exact artifact hashes;
  * local dkg-observe + group-key continuity as hard gates before publication;
  * finalized-marker sharing-fingerprint consistency checks;
  * explicit abort artifacts.

Offline/static scaffold: rehearse with a fake GTK shim and local relay before
live use. See R6-AUTOMATION-DESIGN.md.
"""

import argparse
import hashlib
import importlib.util
import json
import os
import re
import shutil
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import http.client
from datetime import datetime, timezone

POLL_SECS = 30
HEX64 = re.compile(r"^[0-9a-f]{64}$")
SAFE_RELAY_NAME = re.compile(r"^[A-Za-z0-9._-]{1,200}$")
ORCH_VERSION = "r6-orchestrate-0.1-offline"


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


def atomic_write_json(path, obj):
    atomic_write(path, json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n")


def read_json(path, what):
    try:
        with open(path) as f:
            return json.load(f)
    except Exception as e:
        raise RuntimeError(f"cannot parse {what} at {path}: {e}")


def canonical_set_hash(entries):
    lines = []
    for ent in sorted(entries, key=lambda x: x["name"]):
        lines.append(f"{ent['name']}:{ent['sha256'].lower()}\n")
    return sha256_bytes("".join(lines).encode())


def parse_time(value):
    if not value:
        return None
    s = str(value)
    if s.endswith("Z"):
        s = s[:-1] + "+00:00"
    dt = datetime.fromisoformat(s)
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=timezone.utc)
    return dt


def past(value):
    dt = parse_time(value)
    return bool(dt and datetime.now(timezone.utc) >= dt)


class PinnedTLS:
    def __init__(self, fingerprint_hex):
        self.want = fingerprint_hex.replace(":", "").lower()
        if not HEX64.match(self.want):
            raise ValueError("TLS fingerprint must be 64 hex chars")
        self.ctx = ssl.create_default_context()
        self.ctx.check_hostname = False
        self.ctx.verify_mode = ssl.CERT_NONE

    def verify(self, sock):
        der = sock.getpeercert(binary_form=True)
        got = hashlib.sha256(der).hexdigest().lower()
        if got != self.want:
            raise ssl.SSLError(f"relay cert fingerprint mismatch: got {got}, want {self.want}")


def pinned_urlopen(pin, req_or_url, timeout):
    url = req_or_url.full_url if hasattr(req_or_url, "full_url") else req_or_url
    parts = urllib.parse.urlsplit(url)
    conn = http.client.HTTPSConnection(parts.hostname, parts.port or 443,
                                       timeout=timeout, context=pin.ctx)
    path = parts.path + ("?" + parts.query if parts.query else "")
    if hasattr(req_or_url, "full_url"):
        data = req_or_url.data
        headers = dict(req_or_url.headers)
        method = req_or_url.get_method()
    else:
        data = None
        headers = {}
        method = "GET"
    conn.connect()
    pin.verify(conn.sock)
    conn.request(method, path, body=data, headers=headers)
    resp = conn.getresponse()
    body = resp.read()
    status = resp.status
    headers_out = resp.headers
    conn.close()
    if status >= 400:
        raise urllib.error.HTTPError(url, status, f"HTTP {status}", headers_out, None)

    class R:
        status = status
        def read(self):
            return body
        def __enter__(self):
            return self
        def __exit__(self, *a):
            return False
    return R()


class Relay:
    def __init__(self, base, token, tls_fingerprint="", allow_insecure_http=False):
        self.base = base.rstrip("/")
        self.token = token
        scheme = urllib.parse.urlsplit(self.base).scheme.lower()
        if scheme == "https":
            if not tls_fingerprint:
                raise ValueError("https relay requires a pinned TLS fingerprint")
            self.pin = PinnedTLS(tls_fingerprint)
        elif scheme == "http":
            if not allow_insecure_http:
                raise ValueError("http relay is rehearsal-only; pass allow_insecure_http explicitly")
            self.pin = None
        else:
            raise ValueError("relay URL must be http or https")

    def _open(self, req_or_url, timeout):
        if self.pin:
            return pinned_urlopen(self.pin, req_or_url, timeout)
        return urllib.request.urlopen(req_or_url, timeout=timeout)

    def manifest(self):
        with self._open(self.base + "/manifest", 20) as r:
            return json.loads(r.read())

    def get(self, name):
        if not SAFE_RELAY_NAME.match(name):
            raise ValueError(f"unsafe relay artifact name {name!r}")
        try:
            with self._open(self.base + "/files/" + name, 20) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise

    def put(self, name, data):
        if not SAFE_RELAY_NAME.match(name):
            raise ValueError(f"unsafe relay artifact name {name!r}")
        req = urllib.request.Request(self.base + "/files/" + name, data=data, method="PUT",
                                     headers={"Authorization": f"Bearer {self.token}"})
        with self._open(req, 30) as r:
            if r.status != 200:
                raise RuntimeError(f"put {name}: status {r.status}")

    def put_once(self, name, data):
        old = self.get(name)
        if old is not None:
            if old == data:
                log(f"{name}: already published byte-identically")
                return False
            raise RuntimeError(f"{name} already exists with different bytes; immutable relay cannot correct it")
        self.put(name, data)
        log(f"published {name} ({len(data)}B)")
        return True


def put_once_control(relay, name, data):
    """Idempotently publish a control artifact despite timestamped JSON.

    A PUT can succeed while its response is lost. Re-running the coordinator
    must not turn that ordinary network failure into a false immutable-bytes
    conflict solely because published_at changed. All substantive fields still
    compare exactly; only top-level published_at is ignored.
    """
    old = relay.get(name)
    if old is None:
        relay.put(name, data)
        log(f"published {name} ({len(data)}B)")
        return True
    if old == data:
        log(f"{name}: already published byte-identically")
        return False
    try:
        oldj = json.loads(old.decode())
        newj = json.loads(data.decode())
        oldj.pop("published_at", None)
        newj.pop("published_at", None)
    except Exception:
        oldj = newj = None
    if oldj is not None and oldj == newj:
        log(f"{name}: already published with identical substantive content")
        return False
    raise RuntimeError(f"{name} already exists with different substantive bytes; immutable relay cannot correct it")


def ensure_spec_binding(relay, spec_name, spec_data, allow_missing=False):
    """Fail closed unless the local spec bytes are exactly the relay artifact.

    Agents pin and sign the relay-published bytes. A coordinator that silently
    validates/observe-gates against a edited or stale local spec would violate
    that binding even though every later artifact hash is exact.
    """
    remote = relay.get(spec_name)
    if remote is None:
        if allow_missing:
            return False
        raise RuntimeError(
            f"relay lacks spec artifact {spec_name}; publish the exact local spec first "
            "or use a coordinator config with publish_spec=true")
    if remote != spec_data:
        raise RuntimeError(
            f"local spec bytes do not match immutable relay artifact {spec_name}; "
            "refusing to coordinate against a different spec than agents pinned")
    return True


def load_config(path):
    if not path:
        return {}
    cfg = read_json(path, "orchestrator config")
    if not isinstance(cfg, dict):
        raise RuntimeError("orchestrator config must be a JSON object")
    for forbidden in ("token", "dealer_seed", "share_hex", "ed25519_seed_hex", "ed25519_private_hex"):
        if forbidden in cfg:
            raise RuntimeError(f"config must not contain secret field {forbidden}")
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
        return None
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
        keys = opt(args, "keys")
        if not keys:
            raise RuntimeError("sealed coordinator token requires keys path in config/CLI")
        mod = load_r6_agent()
        if not mod:
            raise RuntimeError("r6-agent.py is required beside r6-orchestrate.py for sealed token opening")
        return mod.open_sealed_token(keys, sealed,
                                     kem_keys_json=opt(args, "kem_keys_json", "") or "",
                                     kem_pem=opt(args, "kem_pem", "") or "")
    token_file = opt(args, "token_file")
    if token_file:
        if os.name == "posix" and (os.stat(token_file).st_mode & 0o077):
            log("WARNING: coordinator token_file is group/other-readable; fd/sealed intake is preferred")
        with open(token_file, "rb") as f:
            return f.read().decode().strip()
    token = opt(args, "token")
    if token:
        if not opt(args, "allow_argv_token", False):
            raise RuntimeError("refusing argv token; use token_fd/token_file/sealed_blob")
        return token
    raise RuntimeError("no coordinator token source")


def relay_from(args):
    token = acquire_token(args)
    return Relay(opt(args, "relay"), token,
                 tls_fingerprint=opt(args, "tls_fingerprint", "") or "",
                 allow_insecure_http=bool(opt(args, "allow_insecure_http", False)))


def spec_info(args):
    spec_path = opt(args, "spec_path")
    if not spec_path or not os.path.isfile(spec_path):
        raise RuntimeError("spec_path must point at the local round spec JSON")
    data = open(spec_path, "rb").read()
    info = read_json(spec_path, "round spec")
    for k in ("round", "dealers", "players"):
        if k not in info:
            raise RuntimeError(f"round spec lacks {k}")
    for k in ("dealers", "players"):
        vals = info[k]
        if not isinstance(vals, list) or not vals:
            raise RuntimeError(f"round spec {k} must be a nonempty list")
        norm = [str(v).lower() for v in vals]
        if any(not re.fullmatch(r"[0-9a-f]{64}", v) for v in norm):
            raise RuntimeError(f"round spec {k} contains a non-64-hex ed25519 key")
        if len(set(norm)) != len(norm):
            raise RuntimeError(f"round spec {k} contains duplicate keys")
        shorts = [v[:8] for v in norm]
        if len(set(shorts)) != len(shorts):
            raise RuntimeError(
                f"round spec {k} contains colliding 8-hex artifact prefixes; "
                "the file/relay namespace cannot disambiguate these keys")
        info[k] = norm
    prefix_owner = {}
    for role in ("dealers", "players"):
        for key in info[role]:
            short = key[:8]
            other = prefix_owner.get(short)
            if other and other != key:
                raise RuntimeError(
                    f"round spec has cross-role 8-hex artifact prefix collision {short}: "
                    "the file/relay namespace cannot disambiguate these keys")
            prefix_owner[short] = key
    if len(info["players"]) < 4:
        raise RuntimeError("round spec must contain at least 4 players for N3f1 consensus")
    if not isinstance(info.get("chain_id"), str) or not info.get("chain_id"):
        raise RuntimeError("round spec must contain a nonempty chain_id")
    prev_spec_hex = str(info.get("previous_output_hex", "")).lower()
    if not prev_spec_hex or len(prev_spec_hex) % 2 or not re.fullmatch(r"[0-9a-f]+", prev_spec_hex):
        raise RuntimeError(
            "round spec lacks valid previous_output_hex; R6 automation is reshare-only "
            "and refuses accidental fresh-deal key rotation")
    if int(info.get("round", 0)) <= 0:
        raise RuntimeError("round spec round must be positive")
    name = opt(args, "spec_name") or os.path.basename(spec_path)
    if not SAFE_RELAY_NAME.match(str(name)) or os.path.basename(str(name)) != str(name):
        raise RuntimeError(f"unsafe relay spec artifact name: {name!r}")
    if str(name) != "dkg-info.json" and not (str(name).startswith("dkg-info-r") and str(name).endswith(".json")):
        raise RuntimeError(
            "spec artifact name must be dkg-info.json or dkg-info-r*.json so the relay "
            "coordinator ACL accepts it; rename/version-stamp the local spec")
    return spec_path, name, data, info


def required_commitments(info, previous_required):
    """Cryptographic dealer-log floor for a reshare.

    commonware's reshare rule is max(quorum(current dealer set), previous
    threshold). Using only the previous threshold can under-gate rounds whose
    dealer cohort itself has a higher Byzantine quorum requirement.
    """
    n = len(info.get("dealers") or [])
    dealer_quorum = n - ((n - 1) // 3) if n else 0
    return max(int(previous_required), dealer_quorum)


def previous_expectations(args, info=None):
    """Load and cross-bind the exact previous public DKG output.

    The artifact is mandatory for this reshare-only orchestrator. Optional CLI
    expected-group/required-count fields are treated as second-factor pins, not
    as independent authorities: a mismatch is a configuration error rather than
    a silent override of the artifact that the spec itself commits to.
    """
    expected_pin = str(opt(args, "expected_group_public_key_hex", "") or "").lower()
    required_pin = opt(args, "required_dealer_logs")
    previous_path = opt(args, "previous_output")
    if not previous_path:
        raise RuntimeError("previous_output is mandatory; R6 orchestration is reshare-only")
    if not os.path.isfile(previous_path):
        raise RuntimeError(f"previous_output not found: {previous_path}")
    pdata = open(previous_path, "rb").read()
    previous_sha16 = sha256_bytes(pdata)[:16]
    try:
        pobj = json.loads(pdata.decode())
    except Exception as e:
        raise RuntimeError(f"cannot parse previous output: {e}")
    expected = str(pobj.get("threshold_public_key_hex", "")).lower()
    required = pobj.get("threshold_required")
    if not expected or not re.fullmatch(r"[0-9a-f]+", expected) or len(expected) % 2:
        raise RuntimeError("previous output lacks valid threshold_public_key_hex")
    if not required or int(required) <= 0:
        raise RuntimeError("previous output lacks positive threshold_required")
    if "round" not in pobj or int(pobj.get("round", -1)) < 0:
        raise RuntimeError("previous output lacks a valid nonnegative round")
    if expected_pin and expected_pin != expected:
        raise RuntimeError("expected_group_public_key_hex pin does not match previous_output artifact")
    if required_pin is not None and int(required_pin) != int(required):
        raise RuntimeError("required_dealer_logs pin does not match previous_output threshold_required")
    if info is not None:
        if int(pobj.get("round", -1)) >= int(info.get("round", 0)):
            raise RuntimeError(
                f"previous output round {pobj.get('round')} must be below spec round {info.get('round')}")
        pchain = pobj.get("chain_id")
        if not isinstance(pchain, str) or not pchain:
            raise RuntimeError("previous output lacks nonempty chain_id; refusing ambiguous cross-chain evidence")
        if info.get("chain_id") and pchain != info.get("chain_id"):
            raise RuntimeError(
                f"previous output chain_id {pchain!r} does not match spec chain_id {info.get('chain_id')!r}")
        spec_prev = str(info.get("previous_output_hex", "") or "").lower()
        file_prev = str(pobj.get("output_hex", "") or "").lower()
        if not spec_prev:
            raise RuntimeError("spec lacks previous_output_hex although a previous output was supplied; refusing accidental fresh-deal semantics")
        if not file_prev:
            raise RuntimeError("previous output artifact lacks output_hex")
        if spec_prev != file_prev:
            raise RuntimeError("spec previous_output_hex does not match the supplied previous output artifact")
    return expected, int(required), previous_sha16


def names_by_kind(names):
    return {
        "pubs": {n[len("dealing-pub-"):-5] for n in names if n.startswith("dealing-pub-") and n.endswith(".json")},
        "logs": {n[len("log-"):-5] for n in names if n.startswith("log-") and n.endswith(".json")},
        "fins": {n[len("finalized-"):-5] for n in names if n.startswith("finalized-") and n.endswith(".json")},
        "acks": [n for n in names if n.startswith("ack-") and n.endswith(".json")],
        "requests": [n for n in names if n.startswith("share-request-") and n.endswith(".json")],
    }


def acks_to(dealer_short, ack_names):
    suffix = f"-to-{dealer_short}.json"
    return [n for n in ack_names if n.endswith(suffix)]


def ack_players_for(dealer_short, ack_names):
    out = set()
    suffix = f"-to-{dealer_short}.json"
    for n in ack_names:
        if n.startswith("ack-") and n.endswith(suffix):
            player = n[len("ack-"):-len(suffix)]
            if re.fullmatch(r"[0-9a-fA-F]{8}", player):
                out.add(player.lower())
    return sorted(out)


def ack_matrix(players, dealers, ack_names):
    player_shorts = [p[:8].lower() for p in players]
    matrix = {}
    for d in dealers:
        have = set(ack_players_for(d, ack_names)) & set(player_shorts)
        matrix[d] = {
            "present": sorted(have),
            "missing": sorted(set(player_shorts) - have),
            "present_count": len(have),
        }
    return matrix


def validate_ack_material(relay, info, name):
    """Validate non-secret schema/roster metadata for one ack artifact.

    GTK's dkg-log currently panics on malformed JSON/hex and blindly trusts
    the player/dealer fields it can decode. The coordinator cannot verify the
    embedded signature without becoming a GTK implementation, but it can keep
    obviously malformed or roster-inconsistent files out of the frozen input
    set and treat them as missing acks (the protocol's reveal path).
    """
    m = re.fullmatch(r"ack-([0-9a-fA-F]{8})-to-([0-9a-fA-F]{8})\.json", name)
    if not m:
        return None, None, "not an exact ack-<player8>-to-<dealer8>.json artifact name"
    player_short, dealer_short = m.group(1).lower(), m.group(2).lower()
    player_full = next((p for p in info["players"] if p[:8].lower() == player_short), "")
    dealer_full = next((d for d in info["dealers"] if d[:8].lower() == dealer_short), "")
    if not player_full:
        return player_short, dealer_short, "player prefix is outside the spec player roster"
    if not dealer_full:
        return player_short, dealer_short, "dealer prefix is outside the spec dealer roster"
    data = relay.get(name)
    if data is None:
        return player_short, dealer_short, "artifact missing"
    try:
        obj = json.loads(data.decode())
    except Exception as e:
        return player_short, dealer_short, f"unparseable JSON: {type(e).__name__}"
    if str(obj.get("player", "")).lower() != player_full:
        return player_short, dealer_short, "player field does not match the spec key"
    if str(obj.get("dealer", "")).lower() != dealer_full:
        return player_short, dealer_short, "dealer field does not match the spec key"
    ack_hex = str(obj.get("ack_hex", "")).lower()
    if not ack_hex or len(ack_hex) % 2 or not re.fullmatch(r"[0-9a-f]+", ack_hex):
        return player_short, dealer_short, "missing/invalid ack_hex"
    return player_short, dealer_short, None


def filter_valid_acks(relay, info, qualified, ack_names):
    valid = []
    invalid = {}
    q = set(qualified)
    roster = {p[:8].lower() for p in info["players"]}
    for name in sorted(ack_names):
        m = re.fullmatch(r"ack-([0-9a-fA-F]{8})-to-([0-9a-fA-F]{8})\.json", name)
        if not m:
            continue
        player_short, dealer_short = m.group(1).lower(), m.group(2).lower()
        if dealer_short not in q or player_short not in roster:
            continue
        _p, _d, err = validate_ack_material(relay, info, name)
        if err:
            invalid[name] = err
            log(f"treating {name} as a missing ack rather than canonical input: {err}")
        else:
            valid.append(name)
    return valid, invalid


def dealer_priv_complete(info, names, dealer_short):
    """Every player must have exactly-addressed private dealing artifact.

    Qualifying on `dealing-pub-*` alone can strand all players after an
    immutable close signal: the commitment exists, but one recipient ciphertext
    was never uploaded. Artifact presence is not cryptographic validity, but it
    is the minimum complete input set the phase can require before freezing it.
    """
    names = set(names or [])
    want = {f"dealing-priv-{dealer_short}-for-{p[:8]}.json" for p in info["players"]}
    return want.issubset(names)


def validate_dealing_material(relay, info, dealer_short):
    """Validate public/non-secret consistency of one complete dealing set.

    Artifact presence alone is not enough: real GTK private ciphertext files
    carry their own pub_msg_hex, and that commitment must match the public
    dealing artifact the dealer broadcast. This check uses no plaintext share
    material; it only parses public metadata already present in both files.
    """
    dealer_full = next((d for d in info["dealers"] if d[:8] == dealer_short), "")
    if not dealer_full:
        return "dealer prefix is outside the spec dealer roster"
    pub_name = f"dealing-pub-{dealer_short}.json"
    pub_data = relay.get(pub_name)
    if pub_data is None:
        return "public commitment artifact is missing"
    try:
        pub_obj = json.loads(pub_data.decode())
    except Exception as e:
        return f"public commitment is unparseable: {type(e).__name__}"
    if str(pub_obj.get("dealer", "")).lower() != dealer_full:
        return "public commitment dealer field does not match the spec key"
    pub_msg = str(pub_obj.get("pub_msg_hex", "")).lower()
    if not pub_msg or len(pub_msg) % 2 or not re.fullmatch(r"[0-9a-f]+", pub_msg):
        return "public commitment lacks valid pub_msg_hex"
    for player in info["players"]:
        name = f"dealing-priv-{dealer_short}-for-{player[:8]}.json"
        data = relay.get(name)
        if data is None:
            return f"{name} is missing"
        try:
            obj = json.loads(data.decode())
        except Exception as e:
            return f"{name} is unparseable: {type(e).__name__}"
        if str(obj.get("dealer", "")).lower() != dealer_full:
            return f"{name} dealer field mismatch"
        if str(obj.get("player", "")).lower() != player:
            return f"{name} player field mismatch"
        if str(obj.get("pub_msg_hex", "")).lower() != pub_msg:
            return f"{name} pub_msg_hex differs from public commitment"
    return None


def filter_valid_dealings(relay, info, qualified, excluded):
    valid = []
    invalid = []
    for d in qualified:
        err = validate_dealing_material(relay, info, d)
        if err:
            invalid.append(d)
            log(f"excluding dealer {d}: inconsistent/malformed public dealing material: {err}")
        else:
            valid.append(d)
    return valid, sorted(set(excluded) | set(invalid))


def qualified_dealers(info, pubs, explicit_excludes, names=None):
    dealer_shorts = [d[:8] for d in info["dealers"]]
    excludes = {x[:8].lower() for x in (explicit_excludes or [])}
    qualified = []
    for d in dealer_shorts:
        if d not in pubs or d in excludes:
            continue
        if names is not None and not dealer_priv_complete(info, names, d):
            continue
        qualified.append(d)
    return qualified, sorted(excludes | (set(dealer_shorts) - set(qualified)))


def read_signal(relay, name, expected_round=None):
    raw = relay.get(name)
    if raw is None:
        return None
    try:
        obj = json.loads(raw.decode())
    except Exception as e:
        raise RuntimeError(f"{name} is not valid JSON: {e}")
    want = name[len("signal-"):] if name.startswith("signal-") else name
    if obj.get("signal") != want or int(obj.get("version", 0)) != 1:
        raise RuntimeError(f"{name} has wrong signal/version; refusing malformed or legacy control artifact")
    if expected_round is not None and int(obj.get("round", -1)) != int(expected_round):
        raise RuntimeError(f"{name} round mismatch: {obj.get('round')} != {expected_round}")
    return obj


def dealer_sets_from_signal(sig):
    """Return normalized (qualified, excluded) or None when fields are absent.

    Once a phase signal exists it is authoritative. Recomputing eligibility
    from subsequently uploaded artifacts would reintroduce the exact partial-
    finalization race R6 exists to remove.
    """
    if not isinstance(sig, dict) or not isinstance(sig.get("qualified_dealers"), list):
        return None
    q = []
    for v in sig.get("qualified_dealers", []):
        s = str(v).lower()
        if re.fullmatch(r"[0-9a-f]{8,64}", s):
            q.append(s[:8])
    e = []
    for v in sig.get("excluded_dealers", []) or []:
        s = str(v).lower()
        if re.fullmatch(r"[0-9a-f]{8,64}", s):
            e.append(s[:8])
    return sorted(set(q)), sorted(set(e))


def build_signal(kind, info, qualified, excluded, reason, extra=None):
    obj = {
        "signal": kind,
        "version": 1,
        "round": info.get("round"),
        "published_at": utcnow(),
        "coordinator": "r6-orchestrate",
        "qualified_dealers": qualified,
        "excluded_dealers": excluded,
        "reason": reason,
    }
    if extra:
        obj.update(extra)
    return json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n"


def publish_signal_ack(relay, args, info, reason=""):
    names = relay.manifest()
    kind = names_by_kind(names)
    explicit = opt(args, "exclude_dealers", []) or []
    qualified, excluded = qualified_dealers(info, kind["pubs"], explicit, names=names)
    qualified, excluded = filter_valid_dealings(relay, info, qualified, excluded)
    _expected, previous_required, _prev = previous_expectations(args, info)
    required = required_commitments(info, previous_required)
    if len(qualified) < required:
        raise RuntimeError(
            f"only {len(qualified)} qualified dealer dealings; cryptographic dealer floor is {required}. "
            "Refusing to close the dealing phase into an impossible reshare; abort or wait.")
    data = build_signal("ack", info, qualified, excluded,
                        reason or "dealing phase closed by coordinator policy",
                        {"dealing_pub_count": len(kind["pubs"])})
    return put_once_control(relay, "signal-ack", data)


def publish_signal_log(relay, args, info, reason="", allow_reveals=False):
    names = relay.manifest()
    kind = names_by_kind(names)
    prior_sets = dealer_sets_from_signal(read_signal(relay, "signal-ack", info.get("round")))
    if prior_sets:
        qualified, excluded = prior_sets
    else:
        explicit = opt(args, "exclude_dealers", []) or []
        qualified, excluded = qualified_dealers(info, kind["pubs"], explicit, names=names)
        qualified, excluded = filter_valid_dealings(relay, info, qualified, excluded)
    if not qualified:
        raise RuntimeError("no qualified dealers; refusing to publish signal-log")
    _expected, previous_required, _prev = previous_expectations(args, info)
    required = required_commitments(info, previous_required)
    if len(qualified) < required:
        raise RuntimeError(
            f"only {len(qualified)} qualified dealers; cryptographic dealer floor is {required}. "
            "Refusing to close the ack phase into an impossible reshare; abort or repair the roster.")
    players_n = len(info["players"])
    valid_acks, invalid_acks = filter_valid_acks(relay, info, qualified, kind["acks"])
    matrix = ack_matrix(info["players"], qualified, valid_acks)
    missing = {d: {"missing_count": players_n - row["present_count"], "missing_players": row["missing"]}
               for d, row in matrix.items() if row["missing"]}
    if missing and not allow_reveals:
        raise RuntimeError(
            "missing acks would cause permanent reveals; refusing signal-log. " +
            json.dumps(missing, sort_keys=True))
    missing_by_player = {}
    for _d, row in matrix.items():
        for p in row["missing"]:
            missing_by_player[p] = missing_by_player.get(p, 0) + 1
    max_safe = (len(info["players"]) - 1) // 3
    unsafe = {p: c for p, c in sorted(missing_by_player.items()) if c > max_safe}
    if unsafe:
        raise RuntimeError(
            "missing acks would exceed the max-safe reveal bound for player(s) " +
            json.dumps(unsafe, sort_keys=True) +
            f" (max_safe={max_safe}). Abort/repair the roster; do not finalize a compromised reshare")
    canonical_acks = {}
    roster_shorts = {p[:8].lower() for p in info["players"]}
    for d in qualified:
        entries = []
        suffix = f"-to-{d}.json"
        for n in sorted(x for x in valid_acks if x.startswith("ack-") and x.endswith(suffix)):
            player_short = n[len("ack-"):-len(suffix)]
            if player_short.lower() not in roster_shorts:
                # Exact input freezing must also mean exact roster membership.
                # Relay ownership normally prevents forgery, but an off-roster
                # seat artifact must not become part of a dealer's GTK input.
                continue
            data = relay.get(n)
            if data is None:
                raise RuntimeError(f"ack artifact disappeared while closing phase: {n}")
            entries.append({"name": n, "sha256": sha256_bytes(data)})
        canonical_acks[d] = entries
    data = build_signal("log", info, qualified, excluded,
                        reason or "ack matrix closed by coordinator policy",
                        {"missing_ack_counts": missing,
                         "missing_ack_counts_by_player": missing_by_player,
                         "invalid_ack_inputs": invalid_acks,
                         "max_safe_missing_acks_per_player": max_safe,
                         "reveals_accepted": bool(missing and allow_reveals),
                         "canonical_acks": canonical_acks,
                         "ack_input_policy": "exact schema-valid roster artifact names+sha256 at close; late or invalid acks are not incorporated"})
    return put_once_control(relay, "signal-log", data)


def publish_share_requests(relay, args, info):
    """Republish the exact non-secret request set used to build dkg-info.

    Seats normally upload their own requests, but a player can be offline during
    the ceremony and still be entitled to reconstruct from public reveals later.
    Observer/finalizer tooling needs the complete roster metadata regardless.
    Requests are self-attested public artifacts; GTK verifies the attestation.
    """
    reqdir = opt(args, "share_requests_dir", "") or ""
    if not reqdir:
        raise RuntimeError(
            "share_requests_dir is mandatory for run/publish-spec: the coordinator must republish "
            "the exact non-secret request set consumed when building dkg-info, including offline players")
    if not os.path.isdir(reqdir):
        raise RuntimeError(f"share_requests_dir not found: {reqdir}")
    pending = []
    seen_pks = set()
    # Validate the complete local roster before writing anything. Otherwise a
    # bad directory can leave a partial immutable input set in a fresh room.
    for fn in sorted(os.listdir(reqdir)):
        if not fn.endswith(".json"):
            continue
        path = os.path.join(reqdir, fn)
        data = open(path, "rb").read()
        try:
            obj = json.loads(data.decode())
            pk = str(obj.get("ed25519_public_hex", "")).lower()
        except Exception as e:
            raise RuntimeError(f"share request {fn} is not valid JSON: {e}")
        if not re.fullmatch(r"[0-9a-f]{64}", pk):
            raise RuntimeError(f"share request {fn} lacks a 64-hex ed25519 public key")
        if pk in seen_pks:
            raise RuntimeError(f"share_requests_dir contains duplicate ed25519 key {pk[:8]}")
        seen_pks.add(pk)
        pending.append((f"share-request-{pk[:8]}.json", data, obj, pk))
    want = {str(p).lower() for p in info["players"]}
    missing = sorted(want - seen_pks)
    extra = sorted(seen_pks - want)
    if missing or extra:
        raise RuntimeError(
            "share_requests_dir does not exactly match the frozen player roster; " +
            f"missing={[p[:8] for p in missing]} extra={[p[:8] for p in extra]}")
    count = 0
    for name, data, obj, _pk in pending:
        old = relay.get(name)
        if old is not None and old != data:
            raise RuntimeError(
                f"{name} already exists with different bytes; refusing ambiguous roster input. "
                "Copy the exact self-attested artifact bytes used to build the spec rather than regenerating/reformatting it")
        if old is None:
            relay.put(name, data)
        count += 1
    if count:
        log(f"share-request input set available on relay ({count} requests)")
    return count


def download_requests(relay, workdir, required_players=None):
    """Materialize exactly the request set for the frozen player roster.

    Real GTK enumerates every JSON file in --requests and assigns validator
    indices from that list. An extra off-roster request is therefore not
    harmless noise: it changes indices in observe/finalize output. Filter by
    full ed25519 key, not merely the 8-hex artifact prefix.
    """
    req_dir = os.path.join(workdir, "share-requests")
    os.makedirs(req_dir, exist_ok=True)
    names = relay.manifest()
    for n in names_by_kind(names)["requests"]:
        dst = os.path.join(req_dir, n)
        if not os.path.isfile(dst):
            data = relay.get(n)
            if data is not None:
                atomic_write(dst, data)
    seen = {}
    for fn in sorted(os.listdir(req_dir)):
        if not fn.endswith(".json"):
            continue
        path = os.path.join(req_dir, fn)
        try:
            pk = (read_json(path, fn).get("ed25519_public_hex") or "").lower()
            if not re.fullmatch(r"[0-9a-f]{64}", pk):
                raise ValueError("bad pubkey")
        except Exception:
            bad = path + ".bad"
            if not os.path.exists(bad):
                os.rename(path, bad)
            continue
        if pk in seen:
            os.unlink(path)
        else:
            seen[pk] = fn
    if required_players is not None:
        allowed = {str(p).lower() for p in required_players}
        for pk, fn in list(seen.items()):
            if pk not in allowed:
                os.unlink(os.path.join(req_dir, fn))
                del seen[pk]
        missing = sorted(allowed - set(seen))
        if missing:
            raise RuntimeError("share-request input set is incomplete for player roster: " +
                               ",".join(p[:8] for p in missing))
    return req_dir


def validate_candidate_logs(relay, args, info, candidate_entries):
    """Run dkg-observe against exactly the candidate canonical set. Hard gate."""
    expected, previous_required, previous_sha16 = previous_expectations(args, info)
    required = required_commitments(info, previous_required)
    if len(candidate_entries) < required:
        raise RuntimeError(f"candidate has {len(candidate_entries)} logs; cryptographic dealer floor is {required}")
    cset = canonical_set_hash(candidate_entries)
    workdir = os.path.abspath(opt(args, "workdir", "./r6-orchestrator-work"))
    obsdir = os.path.join(workdir, f"observe-candidate-{cset[:12]}")
    logdir = os.path.join(obsdir, "logs")
    outdir = os.path.join(obsdir, "out")
    os.makedirs(logdir, exist_ok=True)
    os.makedirs(outdir, exist_ok=True)
    # A retried observation of the same canonical set must be idempotent.
    # Remove only the two well-known generated public output filenames; never
    # recursively delete the evidence directory.
    for fn in os.listdir(outdir):
        if fn == "shared.json" or (fn.startswith("dkg-output-") and fn.endswith(".json")):
            os.unlink(os.path.join(outdir, fn))
    expected_logs = {ent["name"] for ent in candidate_entries}
    for fn in os.listdir(logdir):
        if fn.startswith("log-") and fn.endswith(".json") and fn not in expected_logs:
            os.unlink(os.path.join(logdir, fn))
    for ent in candidate_entries:
        data = relay.get(ent["name"])
        if data is None:
            raise RuntimeError(f"candidate log missing on relay: {ent['name']}")
        got = sha256_bytes(data)
        if got != ent["sha256"]:
            raise RuntimeError(f"candidate log hash mismatch {ent['name']}: got {got}")
        atomic_write(os.path.join(logdir, ent["name"]), data)
    req_dir = download_requests(relay, workdir, info["players"])
    gtk = opt(args, "gtk", "generate-testnet-keys")
    gtk_path = shutil.which(gtk) if os.path.basename(gtk) == gtk else gtk
    if not gtk_path or not os.path.isfile(gtk_path):
        raise RuntimeError(f"generate-testnet-keys binary not found/executable path invalid: {gtk}")
    want_gtk = str(opt(args, "require_gtk_sha256", "") or "").lower()
    if want_gtk:
        if not HEX64.match(want_gtk):
            raise RuntimeError("require_gtk_sha256 must be 64 hex chars")
        got_gtk = sha256_file(gtk_path)
        if got_gtk != want_gtk:
            raise RuntimeError(f"generate-testnet-keys hash mismatch: got {got_gtk[:16]}…, require {want_gtk[:16]}…")
    spec_path, _spec_name, _spec_data, _info = spec_info(args)
    cmd = [gtk_path, "dkg-observe", "--info", spec_path, "--logs-dir", logdir,
           "--requests", req_dir, "--out-dir", outdir]
    log("hard gate: dkg-observe " + " ".join(os.path.basename(x) if i == 0 else x for i, x in enumerate(cmd)))
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        raise RuntimeError("dkg-observe failed for candidate set; refusing signal-finalize: " +
                           ((res.stderr or res.stdout or "")[-1000:]))
    # GTK currently exposes Output.revealed only as a human stdout note, not a
    # machine-readable field. Treat that note as a hard fail anyway: a nonempty
    # revealed set means at least one player crossed commonware's max_faults+1
    # reveal-classification boundary. This catches malicious/divergent logs that
    # reveal players despite the canonical ack matrix looking safe. Upstream GTK
    # should encode revealed_count/revealed_players in dkg-output JSON.
    observe_text = (res.stdout or "") + "\n" + (res.stderr or "")
    m_revealed = re.search(r"note:\s*(\d+)\s+player share\(s\) were revealed", observe_text)
    if m_revealed and int(m_revealed.group(1)) > 0:
        raise RuntimeError(
            f"dkg-observe reports {m_revealed.group(1)} player(s) beyond the safe reveal boundary; "
            "refusing signal-finalize even if group-key continuity passed")
    shared_path = os.path.join(outdir, "shared.json")
    shared = read_json(shared_path, "observed shared.json")
    got_key = str(shared.get("threshold_public_key_hex", "")).lower()
    if not got_key:
        # Some GTK builds emit the threshold key only in dkg-output-N.json
        # rather than copying it into shared.json. Both are public observe
        # artifacts; fail closed if neither carries the key.
        output_keys = []
        for fn in sorted(os.listdir(outdir)):
            if fn.startswith("dkg-output-") and fn.endswith(".json"):
                try:
                    obj = read_json(os.path.join(outdir, fn), fn)
                    val = str(obj.get("threshold_public_key_hex", "")).lower()
                    if val:
                        output_keys.append((fn, val))
                except Exception:
                    pass
        vals = sorted({v for _fn, v in output_keys})
        if len(vals) == 1:
            got_key = vals[0]
    if not got_key:
        raise RuntimeError("dkg-observe artifacts do not expose threshold_public_key_hex; cannot assert continuity")
    if got_key != expected:
        raise RuntimeError(f"group key continuity failed: got {got_key[:24]}… expected {expected[:24]}…")
    log(f"hard gate PASS: group key continuity {got_key[:16]}…, canonical set {cset[:16]}")
    # Preserve the public observe outputs on the immutable relay. The next
    # reshare's --previous is otherwise only a coordinator-local file, exactly
    # the kind of artifact operators lose between windows. shared.json and
    # dkg-output-* contain no key material.
    observed_artifacts = []
    for fn in sorted(set(["shared.json"] + os.listdir(outdir))):
        path = os.path.join(outdir, fn)
        if not os.path.isfile(path):
            continue
        if fn != "shared.json" and not (fn.startswith("dkg-output-") and fn.endswith(".json")):
            continue
        data = open(path, "rb").read()
        relay.put_once(fn, data)
        observed_artifacts.append({"name": fn, "sha256": sha256_bytes(data)})
    return cset, obsdir, previous_sha16, observed_artifacts


def publish_signal_finalize(relay, args, info, reason="", explicit_logs=None):
    names = relay.manifest()
    kind = names_by_kind(names)
    prior_sets = dealer_sets_from_signal(read_signal(relay, "signal-log", info.get("round")))
    if prior_sets:
        qualified, excluded = prior_sets
    else:
        explicit_excludes = opt(args, "exclude_dealers", []) or []
        qualified, excluded = qualified_dealers(info, kind["pubs"], explicit_excludes, names=names)
    if explicit_logs:
        wanted = [x if x.startswith("log-") else f"log-{x[:8]}.json" for x in explicit_logs]
        allowed = {f"log-{d}.json" for d in qualified}
        illegal = sorted(set(wanted) - allowed)
        if illegal:
            raise RuntimeError("explicit canonical logs outside the frozen qualified dealer set: " + ",".join(illegal))
    else:
        # Canonical finalization may only use dealers qualified by the frozen
        # signal-log set. "All current logs" would reintroduce late/mutable
        # relay state, so there is deliberately no alternate selection mode.
        wanted = [f"log-{d}.json" for d in qualified if f"log-{d}.json" in names]
    entries = []
    missing_selected = []
    for name in sorted(set(wanted)):
        data = relay.get(name)
        if data is None:
            missing_selected.append(name)
            continue
        entries.append({"name": name, "sha256": sha256_bytes(data)})
    if explicit_logs and missing_selected:
        raise RuntimeError("explicit canonical logs are missing on relay: " + ",".join(missing_selected))
    cset, obsdir, previous_sha16, observed_artifacts = validate_candidate_logs(relay, args, info, entries)
    expected, previous_required, _ = previous_expectations(args, info)
    required = required_commitments(info, previous_required)
    extra = {
        "canonical_logs": entries,
        "canonical_set_sha256": cset,
        "expected_group_public_key_hex": expected,
        "previous_output_sha256_16": previous_sha16,
        "required_dealer_logs": required,
        "observe_evidence_dir": obsdir,
        "observed_artifacts": observed_artifacts,
        "policy": "frozen canonical input set; late logs excluded deterministically",
    }
    data = build_signal("finalize", info, qualified, excluded,
                        reason or "canonical qualified dealer-log set frozen after observe hard gate",
                        extra)
    return put_once_control(relay, "signal-finalize", data)


def publish_abort(relay, args, info, reason):
    obj = {
        "signal": "abort",
        "version": 1,
        "round": info.get("round"),
        "published_at": utcnow(),
        "reason": reason or "coordinator abort",
    }
    return put_once_control(relay, "signal-abort", json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n")


def publish_window_halt(relay, args, info):
    # Stopping validators before enough consistent staged shares exist can turn
    # a recoverable DKG attendance problem into an unnecessary chain halt. The
    # normal path therefore requires ceremony-complete, or independently proves
    # the same quorum/one-polynomial/one-canonical-set conditions from markers.
    ceremony_done = read_signal(relay, "ceremony-complete", info.get("round"))
    if ceremony_done is None and not bool(opt(args, "allow_early_halt", False)):
        rows, _fps, consistent = finalized_status(relay, info)
        seats = {str(r.get("seat", "")).lower() for r in rows if r.get("valid")}
        want = {p[:8].lower() for p in info["players"]}
        csets = {str(r.get("canonical_set_sha256", "")).lower() for r in rows if r.get("valid")}
        required = len(info["players"]) - ((len(info["players"]) - 1) // 3)
        ready = len(want & seats)
        if ready < required or not consistent or len(csets) != 1:
            raise RuntimeError(
                f"refusing window-halt before consistent ceremony finalization: "
                f"{ready}/{required} correct finalized markers, sharing_consistent={consistent}, "
                f"canonical_sets={len(csets)}. Use allow_early_halt only as an explicit emergency override")
    halt_id = str(opt(args, "halt_id", "") or "")
    if not halt_id:
        halt_id = f"r{info.get('round')}-halt"
    obj = {
        "signal": "window-halt",
        "version": 1,
        "round": info.get("round"),
        "published_at": utcnow(),
        "halt_id": halt_id,
        "reason": str(opt(args, "reason", "") or "coordinator coordinated halt"),
    }
    return put_once_control(relay, "window-halt", json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n")


def publish_window_start(relay, args, info):
    height = opt(args, "anchor_height")
    digest = str(opt(args, "anchor_digest", "") or "").lower()
    plan_hash = str(opt(args, "plan_sha256", "") or "").lower()
    plan_file = opt(args, "plan_file", "") or ""
    plan_artifact = str(opt(args, "plan_artifact", "") or "")
    plan_bytes = None
    if plan_file:
        if not os.path.isfile(plan_file):
            raise RuntimeError(f"plan_file not found: {plan_file}")
        plan_bytes = open(plan_file, "rb").read()
        file_hash = sha256_bytes(plan_bytes)
        if plan_hash and plan_hash != file_hash:
            raise RuntimeError("plan_sha256 does not match plan_file bytes")
        plan_hash = file_hash
        plan_artifact = plan_artifact or os.path.basename(plan_file)
    if height is None or int(height) <= 0:
        raise RuntimeError("window-start requires positive --anchor-height/anchor_height")
    if not HEX64.match(digest):
        raise RuntimeError("window-start requires exact 64-hex --anchor-digest")
    if not HEX64.match(plan_hash):
        raise RuntimeError("window-start requires exact 64-hex --plan-sha256 or --plan-file")
    if plan_artifact:
        base = os.path.basename(plan_artifact)
        if base != plan_artifact or not (base.startswith("window-plan-") and base.endswith(".json")):
            raise RuntimeError(
                "plan_artifact must be a relay-safe basename matching window-plan-*.json; "
                "cutover agents resolve only that immutable coordinator artifact shape")
    if plan_bytes is None:
        # A manually supplied plan hash is not enough: validators stop before
        # they resolve the plan. Therefore the immutable start signal may not
        # be frozen unless the exact plan bytes are already retrievable from
        # the relay under a window-plan-*.json artifact name.
        matches = []
        for name in relay.manifest():
            if not (name.startswith("window-plan-") and name.endswith(".json")):
                continue
            data = relay.get(name)
            if data is not None and sha256_bytes(data) == plan_hash:
                matches.append((name, data))
        if plan_artifact:
            matches = [x for x in matches if x[0] == plan_artifact]
        if not matches:
            raise RuntimeError(
                "window-start plan_sha256 is not available as a relay window-plan-*.json artifact; "
                "refusing to strand stopped validators")
        plan_artifact = plan_artifact or matches[0][0]
        plan_bytes = matches[0][1]
    # Validate the complete artifact closure before freezing the immutable
    # start artifact. The plan pins every per-seat toml by exact name/hash;
    # each referenced object must already be present with those exact bytes.
    try:
        plan_obj = json.loads(plan_bytes.decode())
    except Exception as e:
        raise RuntimeError(f"window plan is not valid JSON: {e}")
    if plan_obj.get("type") != "r6-window-plan" or int(plan_obj.get("version", 0)) != 1:
        raise RuntimeError("window plan has wrong type/version; refusing window-start")
    panchor = plan_obj.get("anchor") or {}
    if int(panchor.get("height", 0)) != int(height) or str(panchor.get("digest", "")).lower() != digest:
        raise RuntimeError("window plan anchor does not match the requested window-start anchor; refusing inconsistent control artifact")
    if plan_obj.get("chain_id") and plan_obj.get("chain_id") != info.get("chain_id"):
        raise RuntimeError("window plan chain_id does not match the round spec")
    plan_fp = str(plan_obj.get("expected_sharing_fp16", "") or "").lower()
    if not re.fullmatch(r"[0-9a-f]{16}", plan_fp):
        raise RuntimeError("window plan lacks a valid expected_sharing_fp16 correct-polynomial pin")
    configured_fp = str(opt(args, "expected_sharing_fp16", "") or "").lower()
    if configured_fp and configured_fp != plan_fp:
        raise RuntimeError("window plan sharing fingerprint does not match the coordinator expected_sharing_fp16 pin")
    entries = plan_obj.get("artifacts")
    if not isinstance(entries, list) or not entries:
        raise RuntimeError("window plan has no nonempty artifacts list; refusing window-start")
    roster = {str(p).lower() for p in info["players"]}
    covered = {}
    seats_seen = []
    missing_or_bad = []
    for ent in entries:
        if not isinstance(ent, dict):
            missing_or_bad.append("<non-object artifact entry>")
            continue
        name = str(ent.get("name", ""))
        want = str(ent.get("sha256", "")).lower()
        seat = str(ent.get("seat", "")).lower()
        if not name or not HEX64.match(want):
            missing_or_bad.append(f"{name or '<unnamed>'}: malformed plan artifact entry")
            continue
        if os.path.basename(name) != name or not (name.startswith("node-toml-") and name.endswith(".toml")):
            missing_or_bad.append(f"{name}: artifact name is not a relay-safe node-toml-*.toml basename")
            continue
        if re.fullmatch(r"[0-9a-f]{64}", seat):
            seats_seen.append(seat)
        if seat in roster:
            covered[seat] = covered.get(seat, 0) + 1
        data = relay.get(name)
        if data is None:
            missing_or_bad.append(f"{name}: missing on relay")
        elif sha256_bytes(data) != want:
            missing_or_bad.append(f"{name}: relay hash mismatch")
    missing_roster = sorted(roster - set(covered))
    duplicate_roster = sorted(s for s, c in covered.items() if c != 1)
    extra_roster = sorted(set(seats_seen) - roster)
    if missing_roster or duplicate_roster or extra_roster:
        raise RuntimeError(
            "window plan artifact closure does not cover exactly the frozen player roster: " +
            f"missing={[s[:8] for s in missing_roster]} duplicate={[s[:8] for s in duplicate_roster]} " +
            f"extra={[s[:8] for s in extra_roster]}")
    if missing_or_bad:
        raise RuntimeError(
            "window-start plan references unavailable/mismatched node artifacts; refusing to strand stopped validators: " +
            "; ".join(missing_or_bad[:12]))
    if plan_file:
        relay.put_once(plan_artifact, plan_bytes)
    obj = {
        "signal": "window-start",
        "version": 1,
        "round": info.get("round"),
        "published_at": utcnow(),
        "anchor": {"height": int(height), "digest": digest},
        "plan_sha256": plan_hash,
        "plan_artifact": plan_artifact,
        "reason": str(opt(args, "reason", "") or "coordinator anchor/plan pinned; apply and start"),
    }
    return put_once_control(relay, "window-start", json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n")


def publish_complete(relay, args, info, kind):
    if kind not in ("ceremony-complete", "window-complete"):
        raise RuntimeError("bad completion artifact kind")
    if kind == "ceremony-complete" and not bool(opt(args, "allow_incomplete_ceremony", False)):
        rows, fps, consistent = finalized_status(relay, info)
        seats = {str(r.get("seat", "")).lower() for r in rows if r.get("valid")}
        want = {p[:8].lower() for p in info["players"]}
        missing = sorted(want - seats)
        csets = {str(r.get("canonical_set_sha256", "")).lower() for r in rows if r.get("valid")}
        required = len(info["players"]) - ((len(info["players"]) - 1) // 3)
        ready = len(want & seats)
        if ready < required or not consistent or len(csets) != 1:
            raise RuntimeError(
                f"refusing ceremony-complete: consistent finalized players {ready}/{required}, missing={missing}, "
                f"sharing_consistent={consistent}, canonical_sets={len(csets)}. "
                "Use allow_incomplete_ceremony only as explicit override")
    if kind == "window-complete" and not bool(opt(args, "allow_incomplete_window", False)):
        raw = relay.get("window-start")
        if raw is None:
            raise RuntimeError("refusing window-complete before window-start exists")
        try:
            ws = json.loads(raw.decode())
            anchor = ws.get("anchor") or {}
            ah, ad = int(anchor.get("height", 0)), str(anchor.get("digest", "")).lower()
        except Exception as e:
            raise RuntimeError(f"window-start is unparseable; refusing completion: {e}")
        required = len(info["players"]) - ((len(info["players"]) - 1) // 3)
        expected_fp = str(opt(args, "expected_sharing_fp16", "") or "").lower()
        if not expected_fp or not re.fullmatch(r"[0-9a-f]{16}", expected_fp):
            raise RuntimeError(
                "window-complete requires expected_sharing_fp16 so STARTED_CLEAN reports count correct-polynomial signers, "
                "not merely processes at the anchor")
        good = set()
        roster_shorts = {p[:8].lower() for p in info["players"]}
        for n in relay.manifest():
            if not (n.startswith("apply-report-") and n.endswith(".json")):
                continue
            seat_short = n[len("apply-report-"):-len(".json")].lower()
            if seat_short not in roster_shorts:
                continue
            try:
                obj = json.loads((relay.get(n) or b"{}").decode())
            except Exception:
                continue
            if str(obj.get("seat", "")).lower() != seat_short:
                continue
            if obj.get("phase") == "STARTED_CLEAN" and int(obj.get("anchor_height") or 0) == ah and \
                    str(obj.get("anchor_digest", "")).lower() == ad and \
                    str(obj.get("sharing_fp16", "")).lower() == expected_fp:
                good.add(seat_short)
        if len(good) < required:
            raise RuntimeError(
                f"only {len(good)} matching STARTED_CLEAN apply reports; require {required}. "
                "Use allow_incomplete_window only as an explicit operator override")
    obj = {
        "signal": kind,
        "version": 1,
        "round": info.get("round"),
        "published_at": utcnow(),
        "reason": str(opt(args, "reason", "") or "coordinator completion"),
    }
    return put_once_control(relay, kind, json.dumps(obj, indent=1, sort_keys=True).encode() + b"\n")


def finalized_status(relay, info):
    names = relay.manifest()
    fins = sorted(names_by_kind(names)["fins"])
    expected_cset = ""
    if "signal-finalize" in names:
        sig = read_signal(relay, "signal-finalize", info.get("round"))
        entries = sig.get("canonical_logs")
        if not isinstance(entries, list) or not entries:
            raise RuntimeError("signal-finalize lacks canonical_logs; cannot evaluate finalized markers")
        want_cset = str(sig.get("canonical_set_sha256", "")).lower()
        got_cset = canonical_set_hash(entries)
        if want_cset != got_cset:
            raise RuntimeError("signal-finalize canonical_set_sha256 does not match its canonical log entries")
        expected_cset = want_cset
    rows = []
    fps = {}
    roster_shorts = {p[:8].lower() for p in info["players"]}
    for short in fins:
        raw = relay.get(f"finalized-{short}.json")
        row = {"seat": short, "present": True, "parse": False, "valid": False}
        if raw:
            try:
                obj = json.loads(raw.decode())
                row["parse"] = True
                fp = str(obj.get("sharing_fp16", "")).lower()
                cset = str(obj.get("canonical_set_sha256", "")).lower()
                row["sharing_fp16"] = obj.get("sharing_fp16")
                row["canonical_set_sha256"] = obj.get("canonical_set_sha256")
                row["round"] = obj.get("round")
                roster_full = next((p for p in info["players"] if p[:8].lower() == short.lower()), "")
                valid = short.lower() in roster_shorts and \
                    str(obj.get("seat", "")).lower() == short.lower() and \
                    str(obj.get("player", "")).lower() == roster_full and \
                    obj.get("ok") is True and int(obj.get("round", -1)) == int(info.get("round")) and \
                    re.fullmatch(r"[0-9a-f]{16}", fp or "") is not None and \
                    re.fullmatch(r"[0-9a-f]{64}", cset or "") is not None
                if expected_cset and cset != expected_cset:
                    row["wrong_canonical_set"] = True
                    valid = False
                row["valid"] = bool(valid)
                if valid:
                    fps.setdefault(fp, []).append(short)
            except Exception:
                pass
        rows.append(row)
    consistent = len(fps) <= 1
    return rows, fps, consistent


def status_report(relay, args, info, as_json=False):
    names = relay.manifest()
    kind = names_by_kind(names)
    dealers = [d[:8] for d in info["dealers"]]
    players = [p[:8] for p in info["players"]]
    rows, fps, consistent = finalized_status(relay, info)
    heartbeat_rows = []
    now = time.time()
    for p in players:
        raw = relay.get(f"heartbeat-{p}.json")
        if not raw:
            heartbeat_rows.append({"seat": p, "heartbeat": "absent"})
            continue
        try:
            obj = json.loads(raw.decode())
            heartbeat_rows.append({"seat": p, "seq": obj.get("seq"), "phase": obj.get("phase"), "ts": obj.get("ts")})
        except Exception:
            heartbeat_rows.append({"seat": p, "heartbeat": "unparseable-or-legacy"})
    apply_rows = []
    for n in sorted(x for x in names if x.startswith("apply-report-") and x.endswith(".json")):
        row = {"artifact": n, "parse": False}
        raw = relay.get(n)
        if raw:
            try:
                obj = json.loads(raw.decode())
                row.update({"parse": True, "seat": obj.get("seat"), "seq": obj.get("seq"),
                            "phase": obj.get("phase"), "sharing_fp16": obj.get("sharing_fp16"),
                            "anchor_height": obj.get("anchor_height"), "anchor_digest": obj.get("anchor_digest")})
            except Exception:
                pass
        apply_rows.append(row)
    report = {
        "round": info.get("round"),
        "dealings": {"present": sorted(kind["pubs"]), "count": len(kind["pubs"]), "expected": len(dealers)},
        "acks": {"count": len(kind["acks"]), "expected_complete": len(dealers) * len(players)},
        "logs": {"present": sorted(kind["logs"]), "count": len(kind["logs"])},
        "finalized": rows,
        "sharing_fingerprints": {k: sorted(v) for k, v in fps.items()},
        "sharing_consistent": consistent,
        "heartbeats": heartbeat_rows,
        "apply_reports": apply_rows,
        "signals": [n for n in names if n.startswith("signal-")],
    }
    if as_json:
        print(json.dumps(report, indent=1, sort_keys=True))
    else:
        print(f"round {report['round']}: dealt {len(kind['pubs'])}/{len(dealers)}  "
              f"acks {len(kind['acks'])}/{len(dealers)*len(players)}  "
              f"logs {len(kind['logs'])}  finalized {len(rows)}/{len(players)}")
        print("sharing fingerprints: " + (json.dumps(report["sharing_fingerprints"], sort_keys=True) if fps else "none"))
        if not consistent:
            print("ALERT: multiple sharing fingerprints — do not start the window")
        hb_ok = sum(1 for r in heartbeat_rows if r.get("seq"))
        started_clean = sum(1 for r in apply_rows if r.get("phase") == "STARTED_CLEAN")
        print(f"heartbeats with seq: {hb_ok}/{len(players)}; apply STARTED_CLEAN {started_clean}; "
              f"signals: {', '.join(report['signals']) or 'none'}")
    return report


def run_state_machine(relay, args, info):
    expected, previous_required, _ = previous_expectations(args, info)
    required = required_commitments(info, previous_required)
    if len(info["dealers"]) < required:
        raise RuntimeError(
            f"round spec has only {len(info['dealers'])} dealers, below cryptographic dealer floor {required}; "
            "the reshare is impossible regardless of attendance policy")
    publish_spec = bool(opt(args, "publish_spec", False))
    _spec_path, spec_name, spec_data, info = spec_info(args)
    # Validate/publish the exact request roster before freezing the spec. A
    # mismatched local request directory must not leave an orphaned immutable
    # dkg-info artifact in a fresh relay room.
    publish_share_requests(relay, args, info)
    if publish_spec:
        relay.put_once(spec_name, spec_data)
    allow_reveals = bool(opt(args, "allow_reveals", False))
    last_status = 0
    log("run: entering bounded-by-completion coordinator loop")
    log(f"hard gates: required dealer logs >= {required}; group key {expected[:16]}…; "
        f"allow_reveals={allow_reveals}")
    while True:
        names = relay.manifest()
        if "signal-abort" in names:
            log("signal-abort exists; coordinator loop exits")
            return 10
        kind = names_by_kind(names)
        explicit_excludes = opt(args, "exclude_dealers", []) or []
        qualified, excluded = qualified_dealers(info, kind["pubs"], explicit_excludes, names=names)
        sigack = read_signal(relay, "signal-ack", info.get("round")) if "signal-ack" in names else None
        siglog = read_signal(relay, "signal-log", info.get("round")) if "signal-log" in names else None
        ack_sets = dealer_sets_from_signal(sigack)
        log_sets = dealer_sets_from_signal(siglog)
        if ack_sets:
            qualified, excluded = ack_sets
        if log_sets:
            qualified, excluded = log_sets

        if "signal-ack" not in names:
            roster_dealer_shorts = {d[:8] for d in info["dealers"]}
            # Complete coverage means every recipient ciphertext as well as the
            # public commitment. Agents upload the public commitment first;
            # closing on pubs alone can freeze out a healthy dealer in the
            # middle of its ordinary sequential ciphertext upload.
            all_dealt = all(d in kind["pubs"] and dealer_priv_complete(info, names, d)
                            for d in roster_dealer_shorts)
            if all_dealt or past(opt(args, "ack_close_after")):
                if len(qualified) < required and past(opt(args, "ack_close_after")):
                    if bool(opt(args, "auto_abort_on_cryptographic_floor", True)):
                        publish_abort(relay, args, info,
                                      f"ack close reached with {len(qualified)} qualified dealer dealings, below cryptographic dealer floor {required}")
                    elif time.time() - last_status > 120:
                        log(f"hard gate: {len(qualified)} qualified dealings below cryptographic dealer floor {required}; not closing")
                else:
                    try:
                        publish_signal_ack(relay, args, info, reason="auto: complete dealing coverage or ack_close_after")
                    except RuntimeError as e:
                        if all_dealt and bool(opt(args, "auto_abort_on_cryptographic_floor", True)):
                            publish_abort(relay, args, info,
                                          "complete dealer artifact coverage cannot close the phase: " + str(e)[:500])
                        elif time.time() - last_status > 120:
                            log("hard gate holding signal-ack: " + str(e)[:240])

        names = relay.manifest()
        if "signal-ack" in names and "signal-log" not in names:
            valid_acks, _invalid_acks = filter_valid_acks(relay, info, qualified, kind["acks"])
            matrix = ack_matrix(info["players"], qualified, valid_acks)
            missing = {d: row["missing"] for d, row in matrix.items() if row["missing"]}
            complete = not missing
            if complete or past(opt(args, "log_close_after")):
                if missing and not allow_reveals and past(opt(args, "log_close_after")) and bool(opt(args, "auto_abort_on_missing_acks", True)):
                    publish_abort(relay, args, info,
                                  "log close reached with missing acks; refusing permanent reveals: " +
                                  json.dumps(missing, sort_keys=True)[:700])
                else:
                    try:
                        publish_signal_log(relay, args, info, reason="auto: complete ack matrix or log_close_after",
                                           allow_reveals=allow_reveals)
                    except RuntimeError as e:
                        if time.time() - last_status > 120:
                            log("hard gate holding signal-log: " + str(e)[:220])

        names = relay.manifest()
        kind = names_by_kind(names)
        if "signal-log" in names and "signal-finalize" not in names:
            present_logs = [f"log-{d}.json" for d in qualified if f"log-{d}.json" in names]
            all_logged = len(present_logs) >= len(qualified) and bool(qualified)
            if all_logged or past(opt(args, "finalize_close_after")):
                if len(present_logs) >= required:
                    try:
                        publish_signal_finalize(relay, args, info,
                                                reason="auto: complete qualified logs or finalize_close_after")
                    except RuntimeError as e:
                        if bool(opt(args, "auto_abort_on_observe_failure", True)):
                            publish_abort(relay, args, info,
                                          "canonical observe hard gate failed; refusing ambiguous finalize: " + str(e)[:500])
                        else:
                            raise
                elif past(opt(args, "finalize_close_after")) and bool(opt(args, "auto_abort_on_finalizer_short", True)):
                    publish_abort(relay, args, info,
                                  f"finalize close reached with {len(present_logs)} logs, below required {required}")

        if "ceremony-complete" in names:
            log("ceremony-complete exists; coordinator DKG loop exits cleanly")
            return 0
        if "signal-finalize" in names and bool(opt(args, "auto_ceremony_complete", True)):
            rows, fps, consistent = finalized_status(relay, info)
            seats = {str(r.get("seat", "")).lower() for r in rows if r.get("valid")}
            want = {p[:8].lower() for p in info["players"]}
            csets = {str(r.get("canonical_set_sha256", "")).lower() for r in rows if r.get("valid")}
            quorum = len(info["players"]) - ((len(info["players"]) - 1) // 3)
            if len(want & seats) >= quorum and consistent and len(csets) == 1:
                publish_complete(relay, args, info, "ceremony-complete")
                log("quorum consistent finalization observed; coordinator DKG loop complete")
                return 0

        if time.time() - last_status > 60:
            status_report(relay, args, info, as_json=False)
            last_status = time.time()
        time.sleep(POLL_SECS)


def build_parser():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config")
    ap.add_argument("--relay")
    ap.add_argument("--tls-fingerprint", dest="tls_fingerprint")
    ap.add_argument("--token-fd", type=int, dest="token_fd")
    ap.add_argument("--token-file", dest="token_file")
    ap.add_argument("--token")
    ap.add_argument("--allow-argv-token", action="store_true", default=None)
    ap.add_argument("--allow-insecure-http", action="store_true", default=None)
    ap.add_argument("--sealed-blob", dest="sealed_blob")
    ap.add_argument("--keys")
    ap.add_argument("--kem-pem", dest="kem_pem")
    ap.add_argument("--kem-keys-json", dest="kem_keys_json")
    ap.add_argument("--spec-path", dest="spec_path")
    ap.add_argument("--spec-name", dest="spec_name")
    ap.add_argument("--share-requests-dir", dest="share_requests_dir")
    ap.add_argument("--gtk")
    ap.add_argument("--require-gtk-sha256", dest="require_gtk_sha256")
    ap.add_argument("--workdir")
    ap.add_argument("--previous-output", dest="previous_output")
    ap.add_argument("--expected-group-public-key-hex", dest="expected_group_public_key_hex")
    ap.add_argument("--required-dealer-logs", type=int, dest="required_dealer_logs")
    ap.add_argument("--exclude-dealer", action="append", dest="exclude_dealers")
    ap.add_argument("--ack-close-after", dest="ack_close_after")
    ap.add_argument("--log-close-after", dest="log_close_after")
    ap.add_argument("--finalize-close-after", dest="finalize_close_after")
    ap.add_argument("--halt-id", dest="halt_id")
    ap.add_argument("--anchor-height", type=int, dest="anchor_height")
    ap.add_argument("--anchor-digest", dest="anchor_digest")
    ap.add_argument("--plan-sha256", dest="plan_sha256")
    ap.add_argument("--plan-file", dest="plan_file")
    ap.add_argument("--plan-artifact", dest="plan_artifact")
    ap.add_argument("--expected-sharing-fp16", dest="expected_sharing_fp16")
    ap.add_argument("--reason")
    ap.add_argument("--allow-reveals", action="store_true", default=None)
    ap.add_argument("--allow-incomplete-window", action="store_true", default=None)
    ap.add_argument("--allow-incomplete-ceremony", action="store_true", default=None)
    ap.add_argument("--allow-early-halt", action="store_true", default=None,
                    help="emergency override: permit window-halt before consistent finalization evidence")
    ap.add_argument("--no-auto-ceremony-complete", action="store_false", dest="auto_ceremony_complete", default=None)
    ap.add_argument("--publish-spec", action="store_true", default=None)
    ap.add_argument("--json", action="store_true", dest="as_json")
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("status")
    sub.add_parser("publish-spec")
    sub.add_parser("signal-ack")
    sub.add_parser("signal-log")
    fin = sub.add_parser("signal-finalize")
    fin.add_argument("--log", action="append", dest="explicit_logs")
    sub.add_parser("abort")
    sub.add_parser("window-halt")
    sub.add_parser("window-start")
    sub.add_parser("ceremony-complete")
    sub.add_parser("window-complete")
    sub.add_parser("run")
    return ap


def main():
    ap = build_parser()
    args = ap.parse_args()
    args.config_data = load_config(args.config)
    try:
        relay = relay_from(args)
        _spec_path, spec_name, spec_data, info = spec_info(args)
        allow_missing_spec = args.cmd in ("status", "publish-spec") or \
            (args.cmd == "run" and bool(opt(args, "publish_spec", False)))
        ensure_spec_binding(relay, spec_name, spec_data, allow_missing=allow_missing_spec)
        if args.cmd == "publish-spec":
            _expected, previous_required, _prev = previous_expectations(args, info)
            required = required_commitments(info, previous_required)
            if len(info["dealers"]) < required:
                raise RuntimeError(
                    f"round spec has only {len(info['dealers'])} dealers, below cryptographic dealer floor {required}; "
                    "refusing to publish an impossible reshare spec")
            publish_share_requests(relay, args, info)
            relay.put_once(spec_name, spec_data)
            return
        if args.cmd == "status":
            status_report(relay, args, info, as_json=bool(args.as_json))
            return
        if args.cmd == "signal-ack":
            publish_signal_ack(relay, args, info)
            return
        if args.cmd == "signal-log":
            publish_signal_log(relay, args, info, allow_reveals=bool(opt(args, "allow_reveals", False)))
            return
        if args.cmd == "signal-finalize":
            publish_signal_finalize(relay, args, info,
                                    explicit_logs=getattr(args, "explicit_logs", None))
            return
        if args.cmd == "abort":
            publish_abort(relay, args, info, getattr(args, "reason", ""))
            return
        if args.cmd == "window-halt":
            publish_window_halt(relay, args, info)
            return
        if args.cmd == "window-start":
            publish_window_start(relay, args, info)
            return
        if args.cmd in ("ceremony-complete", "window-complete"):
            publish_complete(relay, args, info, args.cmd)
            return
        if args.cmd == "run":
            rc = run_state_machine(relay, args, info)
            raise SystemExit(rc)
    except SystemExit:
        raise
    except Exception as e:
        log(f"FATAL: {type(e).__name__}: {str(e)[:600]}")
        raise SystemExit(2)


if __name__ == "__main__":
    main()

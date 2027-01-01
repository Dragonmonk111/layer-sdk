#!/usr/bin/env python3
"""r6-agent.py — bounded-by-completion, single-command DKG validator agent.

Copy-and-extend replacement for dkg-agent.py. R5 files are left untouched.

Security/operational properties:
  * no six-hour wall-clock death clock: waits for explicit completion/abort;
  * checkpointed and artifact-resumable across process/host restarts;
  * token never enters argv/environment/stdout/disk when the sealed-blob path
    is used; PEM ML-KEM keys stay in PEM and are used through openssl memfd;
  * relay TLS certificate is pinned before the bearer token is sent;
  * finalization is impossible before a canonical JSON signal-finalize pins
    exact dealer-log names and sha256 hashes;
  * staged output is keys.json.g2 only — the live keys.json is never touched.

Depends on the stock R5 seal modules dkg-seal.py and mlkem.py being present in
this directory (or the distributed kit). Those modules contain no network or
ceremony policy logic; this file supplies the R6 policy layer.

This implementation is offline/static only until the rehearsal gates in
R6-AUTOMATION-DESIGN.md are run. Do not point it at a live ceremony yet.
"""

import argparse
import base64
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

POLL_SECS = 20
DEFAULT_HEARTBEAT_SECS = 60
HEX64 = re.compile(r"^[0-9a-f]{64}$")
SAFE_RELAY_NAME = re.compile(r"^[A-Za-z0-9._-]{1,200}$")
AGENT_VERSION = "r6-agent-0.1-offline"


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


def load_side_module(module_name, filename):
    here = os.path.dirname(os.path.abspath(__file__))
    path = os.path.join(here, filename)
    if not os.path.isfile(path):
        raise RuntimeError(f"required kit module missing beside r6-agent.py: {filename}")
    spec = importlib.util.spec_from_file_location(module_name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class PinnedTLS:
    """Pin a self-signed relay cert by sha256 before any request bytes flow."""

    def __init__(self, fingerprint_hex):
        self.want = fingerprint_hex.replace(":", "").lower()
        if not HEX64.match(self.want):
            raise ValueError("TLS fingerprint must be 64 lowercase/uppercase hex chars")
        self.ctx = ssl.create_default_context()
        self.ctx.check_hostname = False
        self.ctx.verify_mode = ssl.CERT_NONE  # pinning replaces CA validation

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
    pin.verify(conn.sock)  # before Authorization/request bytes are sent
    conn.request(method, path, body=data, headers=headers)
    resp = conn.getresponse()
    body = resp.read()
    status = resp.status
    response_headers = resp.headers
    conn.close()
    if status >= 400:
        raise urllib.error.HTTPError(url, status, f"HTTP {status}", response_headers, None)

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

    def health(self):
        with self._open(self.base + "/health", 10) as r:
            return r.read()

    def manifest(self):
        with self._open(self.base + "/manifest", 20) as r:
            return json.loads(r.read())

    def get(self, name):
        if not SAFE_RELAY_NAME.match(name):
            raise ValueError(f"unsafe relay artifact name: {name!r}")
        try:
            with self._open(self.base + "/files/" + name, 20) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 404:
                return None
            raise

    def put(self, name, data):
        if not SAFE_RELAY_NAME.match(name):
            raise ValueError(f"unsafe relay artifact name: {name!r}")
        req = urllib.request.Request(
            self.base + "/files/" + name, data=data, method="PUT",
            headers={"Authorization": f"Bearer {self.token}"})
        with self._open(req, 30) as r:
            if r.status != 200:
                raise RuntimeError(f"put {name}: status {r.status}")

    def put_once(self, name, data):
        """Publish immutable bytes idempotently; fail closed on divergence."""
        old = self.get(name)
        if old is not None:
            if old == data:
                return False
            raise RuntimeError(f"{name} already exists with different bytes; immutable relay cannot correct it")
        self.put(name, data)
        return True


class Checkpoint:
    def __init__(self, workdir):
        self.path = os.path.join(workdir, "r6-state.json")
        self.state = {
            "agent": AGENT_VERSION,
            "phase": "INIT",
            "created_at": utcnow(),
            "updated_at": utcnow(),
            "heartbeat_seq": 0,
        }
        if os.path.isfile(self.path):
            try:
                old = read_json(self.path, "r6 checkpoint")
                if isinstance(old, dict):
                    self.state.update(old)
            except Exception as e:
                log(f"WARNING: unreadable checkpoint ignored ({e})")

    def update(self, **kw):
        forbidden = {"token", "seed", "share_hex", "dealer_seed", "private", "bls_share"}
        for k in kw:
            if any(x in k.lower() for x in forbidden):
                raise ValueError(f"refusing to checkpoint secret-like key {k}")
        self.state.update(kw)
        self.state["updated_at"] = utcnow()
        atomic_write_json(self.path, self.state)

    def get(self, key, default=None):
        return self.state.get(key, default)

    def next_seq(self):
        seq = int(self.state.get("heartbeat_seq") or 0) + 1
        self.state["heartbeat_seq"] = seq
        self.state["updated_at"] = utcnow()
        atomic_write_json(self.path, self.state)
        return seq


def strict_ed25519_seed(keys):
    """Strict replacement for dkg-seal.load_seed: no heuristic guessing."""
    for k in ("ed25519_seed_hex", "ed25519_private_hex", "ed25519_private"):
        v = keys.get(k)
        if isinstance(v, str):
            try:
                raw = bytes.fromhex(v)
            except ValueError:
                raise RuntimeError(f"{k} is not valid hex")
            if len(raw) != 32:
                raise RuntimeError(
                    f"{k} is {len(raw)} bytes, expected exactly 32. commonware ed25519 "
                    "PrivateKey encoding is the raw RFC8032 seed; trailing bytes would "
                    "also change GTK's X25519 dealing-key derivation")
            return raw
        if isinstance(v, dict):
            for kk in ("seed", "seed_hex", "hex", "private"):
                if kk in v:
                    raw = bytes.fromhex(v[kk])
                    if len(raw) != 32:
                        raise RuntimeError(f"{k}.{kk} is {len(raw)} bytes, expected exactly 32")
                    return raw
    raise RuntimeError(
        "keys.json has no recognized exactly-32-byte ed25519 seed/private field; refusing to guess. "
        "Supported: ed25519_seed_hex, ed25519_private_hex, ed25519_private")


def openssl_decap_memfd(pem_path, ct):
    """OpenSSL ML-KEM decap with ciphertext/shared-secret only in memory fds."""
    if not hasattr(os, "memfd_create"):
        raise RuntimeError("PEM opener requires Linux memfd_create; use kem_keys_json only for rehearsal")
    openssl = shutil.which("openssl")
    if not openssl:
        raise RuntimeError("openssl binary not found for PEM ML-KEM decap")
    ct_fd = os.memfd_create("r6-kem-ct")
    ss_fd = os.memfd_create("r6-kem-ss")
    try:
        os.write(ct_fd, ct)
        os.lseek(ct_fd, 0, os.SEEK_SET)
        res = subprocess.run(
            [openssl, "pkeyutl", "-decap", "-inkey", pem_path,
             "-in", f"/proc/self/fd/{ct_fd}", "-out", f"/proc/self/fd/{ss_fd}"],
            capture_output=True, pass_fds=(ct_fd, ss_fd))
        if res.returncode != 0:
            err = res.stderr.decode(errors="replace")[:240]
            raise RuntimeError("openssl ML-KEM decap failed: " + err)
        os.lseek(ss_fd, 0, os.SEEK_SET)
        out = b""
        while True:
            chunk = os.read(ss_fd, 4096)
            if not chunk:
                break
            out += chunk
        if len(out) != 32:
            raise RuntimeError(f"openssl decap returned {len(out)} bytes, expected 32")
        return out
    finally:
        os.close(ct_fd)
        os.close(ss_fd)


def open_sealed_token(keys_path, blob_path, kem_keys_json="", kem_pem=""):
    """Open this seat's relay token entirely inside this process."""
    seal = load_side_module("r6_dkg_seal", "dkg-seal.py")
    keys = read_json(keys_path, "keys.json")
    pub = keys.get("ed25519_public_hex") or keys.get("ed25519_public")
    if isinstance(pub, dict):
        pub = pub.get("hex") or pub.get("public_hex")
    if not isinstance(pub, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", pub):
        raise RuntimeError("keys.json does not contain a valid ed25519 public key")
    pub = pub.lower()
    blob = read_json(blob_path, "sealed token blob")
    short = pub[:8]
    entry = (blob.get("entries") or {}).get(short)
    if not entry:
        raise RuntimeError(f"no sealed token entry for key prefix {short}")
    sealed = entry.get("sealed", entry)
    seed = strict_ed25519_seed(keys)
    scheme = sealed.get("scheme", 0)
    if scheme == 1:
        x_priv = seal.ed25519_seed_to_x25519_priv(seed)
        eph_pub = base64.b64decode(sealed["eph_pub"])
        k1 = seal.x25519(x_priv, eph_pub)
        kem_ct = base64.b64decode(sealed["kem_ct"])
        if kem_pem:
            k2 = openssl_decap_memfd(kem_pem, kem_ct)
        elif kem_keys_json:
            kk = read_json(kem_keys_json, "ML-KEM key json")
            dk_hex = kk.get("dk_hex")
            if not dk_hex:
                raise RuntimeError("ML-KEM key json has no dk_hex")
            mlkem = seal.mlkem
            k2 = mlkem.decaps(bytes.fromhex(dk_hex), kem_ct)
        else:
            raise RuntimeError("hybrid token envelope needs kem_pem or kem_keys_json")
        key = hashlib.sha512(b"dkg-seal-hybrid-v1" + k1 + k2).digest()[:32]
    elif scheme == 0:
        recip_x = seal.ed25519_pub_to_x25519(bytes.fromhex(pub))
        x_priv = seal.ed25519_seed_to_x25519_priv(seed)
        eph_pub = base64.b64decode(sealed["eph_pub"])
        shared = seal.x25519(x_priv, eph_pub)
        key = hashlib.sha512(b"dkg-seal-v1" + eph_pub + recip_x + shared).digest()[:32]
    else:
        raise RuntimeError(f"unknown sealed token scheme {scheme}")
    nonce = base64.b64decode(sealed["nonce"])
    ct = base64.b64decode(sealed["ct"])
    token = seal.aead_decrypt(key, nonce, ct, aad=bytes.fromhex(pub))
    # Python cannot reliably scrub immutable bytes/str objects. The hardening
    # boundary here is narrower and explicit: the token never touches argv,
    # environ, terminal, scrollback, or disk; it exists only in process memory.
    return token.decode().strip()


def canonical_set_hash(entries):
    lines = []
    for ent in sorted(entries, key=lambda x: x["name"]):
        lines.append(f"{ent['name']}:{ent['sha256'].lower()}\n")
    return sha256_bytes("".join(lines).encode())


def validate_finalize_signal(raw, expected_round):
    try:
        sig = json.loads(raw.decode())
    except Exception as e:
        raise RuntimeError(f"signal-finalize is not valid JSON (legacy presence-only signal is forbidden): {e}")
    if sig.get("signal") != "finalize" or int(sig.get("version", 0)) != 1:
        raise RuntimeError("signal-finalize has wrong signal/version")
    if int(sig.get("round", -1)) != int(expected_round):
        raise RuntimeError(f"signal-finalize round {sig.get('round')} does not match spec round {expected_round}")
    entries = sig.get("canonical_logs")
    if not isinstance(entries, list) or not entries:
        raise RuntimeError("signal-finalize has no canonical_logs")
    expected_group = str(sig.get("expected_group_public_key_hex", "")).lower()
    if not expected_group or len(expected_group) % 2 or not re.fullmatch(r"[0-9a-f]+", expected_group):
        raise RuntimeError("signal-finalize lacks a valid expected_group_public_key_hex continuity pin")
    seen = set()
    for ent in entries:
        if not isinstance(ent, dict):
            raise RuntimeError("canonical_logs entries must be objects")
        name = ent.get("name", "")
        digest = str(ent.get("sha256", "")).lower()
        if not SAFE_RELAY_NAME.match(name) or not re.fullmatch(r"log-[0-9a-f]{8}\.json", name):
            raise RuntimeError(f"bad canonical log name {name!r}")
        if not HEX64.match(digest):
            raise RuntimeError(f"bad sha256 for canonical log {name}")
        if name in seen:
            raise RuntimeError(f"duplicate canonical log {name}")
        seen.add(name)
        ent["sha256"] = digest
    want = str(sig.get("canonical_set_sha256", "")).lower()
    got = canonical_set_hash(entries)
    if want != got:
        raise RuntimeError(f"canonical set hash mismatch: signal says {want}, computed {got}")
    return sig


# ── v4 triple-hybrid dealing transport ──────────────────────────────────
#
# GTK seals dealings internally with the v1 X25519-only envelope — sound
# against classical adversaries, naked against harvest-now/decrypt-later.
# Upgrading GTK itself is consensus-adjacent surgery; the correct
# pre-mainnet composition is nested transport: the v1 ciphertext (exactly
# as GTK produced it, deterministic under dealer.seed) travels INSIDE a
# v4 triple-hybrid envelope sealed to the recipient's authenticated key
# bundle. An attacker must defeat x25519 + mlkem768 + mceliece6688128f in
# combination before the inner v1 layer is even reachable.
#
# Discipline notes:
#  * wraps are generated ONCE and persisted next to the dealing files —
#    v4 sealing is ephemeral-randomised, and relay artifacts are immutable
#    write-once, so crash-resume must reuse the exact wrapped bytes.
#  * recipient key bundles are self-signed by the seat's ed25519 identity;
#    the binding check that matters is bundle-ed == the player key in the
#    pinned spec. jc-share verifies the self-signature internally.
#  * failure semantics are loud: a missing bundle or a non-v4 artifact is
#    a hard error. There is no silent downgrade path; the escape hatch is
#    the explicit allow_v1_transport config flag, visible in every log.

def v4_seed_hex_path(wd, keys):
    """Persist the operator seed as hex for jc-share @file references.

    keys.json already holds this secret on the same disk; a 0600 copy in
    the workdir adds no new exposure class and keeps seed material out of
    argv/environment, matching the POSTHUMAN/CryptoQ hardening bar.
    """
    path = os.path.join(wd, ".v4-seedhex")
    if not os.path.isfile(path):
        atomic_write(path, strict_ed25519_seed(keys).hex().encode())
        if os.name == "posix":
            os.chmod(path, 0o600)
    return path


def v4_bundle_publish(agent, relay):
    """Generate (once) and publish this seat's signed key bundle."""
    if agent.jc_share is None:
        return
    name = f"keybundle-{agent.me_short}.json"
    local = os.path.join(agent.wd, "keybundle.json")
    if not os.path.isfile(local):
        seedref = "@" + v4_seed_hex_path(agent.wd, agent.keys)
        sh([agent.jc_share, "key-bundle", "--seed", seedref,
            "--out", local, "--operator", agent.me_short], "jc-share key-bundle")
    try:
        existing = relay.get(name)
    except Exception:
        existing = None
    data = open(local, "rb").read()
    if existing and existing == data:
        return
    try:
        relay.put(name, data)
        log("key bundle registered on the relay (v4 transport)")
    except Exception as e:
        raise RuntimeError(f"key bundle publication failed — the v4 dealing transport "
                           f"requires every seat's bundle on the relay: {type(e).__name__}: {str(e)[:160]}")


def v4_fetch_bundles(agent, relay, players):
    """Download and identity-bind the key bundle for every player.

    Returns {player_full_key: bundle_path}. Hard-fails if any player's
    bundle is missing or binds the wrong ed25519 identity — never falls
    back to a weaker envelope silently.
    """
    out = {}
    bdir = os.path.join(agent.wd, "bundles")
    os.makedirs(bdir, exist_ok=True)
    missing = []
    for player in players:
        short = player[:8]
        path = os.path.join(bdir, f"keybundle-{short}.json")
        if not os.path.isfile(path):
            try:
                data = relay.get(f"keybundle-{short}.json")
            except Exception:
                data = None
            if data:
                atomic_write(path, data)
        if not os.path.isfile(path):
            missing.append(short)
            continue
        try:
            bobj = json.loads(open(path, "r", encoding="utf-8").read())
        except Exception as e:
            raise RuntimeError(f"keybundle-{short}.json is not valid JSON: {e}")
        bed = str(bobj.get("ed25519_pub_hex", "")).lower()
        if bed != player.lower():
            raise RuntimeError(
                f"keybundle-{short}.json binds ed25519 {bed[:16]}… but the pinned spec "
                f"player is {player[:16]}… — bundle substitution or roster drift; refusing to seal")
        out[player] = path
    if missing:
        raise RuntimeError(
            "missing key bundles for players: " + ",".join(sorted(missing)) +
            " — every seat must publish keybundle-<seat>.json before dealings can be sealed. "
            "No silent downgrade: fix the roster or explicitly run with allow_v1_transport.")
    return out


def v4_wrap_file(agent, bundle_path, in_path, out_path):
    sh([agent.jc_share, "seal", "--bundle", bundle_path,
        "--in", in_path, "--out", out_path], "jc-share seal v4")


def v4_unwrap_bytes(agent, blob, what):
    """Open a v4 transit envelope, returning the inner (v1) dealing bytes."""
    seedref = "@" + v4_seed_hex_path(agent.wd, agent.keys)
    tdir = tempfile.mkdtemp(prefix="v4unseal-", dir=agent.wd)
    try:
        inp = os.path.join(tdir, "in.json")
        outp = os.path.join(tdir, "out.json")
        atomic_write(inp, blob)
        sh([agent.jc_share, "unseal", "--seed", seedref,
            "--in", inp, "--out", outp], f"jc-share unseal ({what})")
        return open(outp, "rb").read()
    finally:
        try:
            for fn in os.listdir(tdir):
                fp = os.path.join(tdir, fn)
                if os.path.isfile(fp):
                    os.unlink(fp)
            os.rmdir(tdir)
        except OSError:
            pass


def v4_envelope_scheme(blob):
    try:
        return str(json.loads(blob.decode()).get("scheme", ""))
    except Exception:
        return ""


V4_SCHEME = "x25519-mlkem768-mceliece6688128f-xchacha20poly1305-v4"


def sh(cmd, what):
    printable = " ".join(os.path.basename(c) if i == 0 else c for i, c in enumerate(cmd))
    log(f"  $ {printable}")
    res = subprocess.run(cmd, capture_output=True, text=True)
    if res.returncode != 0:
        err = (res.stderr or res.stdout or "")[-1200:]
        raise RuntimeError(f"{what} failed (rc={res.returncode}): {err}")
    return res


def sharing_fp_from_obj(obj):
    val = obj.get("sharing_hex")
    if not isinstance(val, str) or not val:
        return None
    return sha256_bytes(val.encode())


def load_config(path):
    if not path:
        return {}
    cfg = read_json(path, "r6 agent config")
    if not isinstance(cfg, dict):
        raise RuntimeError("agent config must be a JSON object")
    forbidden = {"token", "dealer_seed", "share_hex", "ed25519_seed_hex", "ed25519_private_hex"}
    for k in cfg:
        if k in forbidden:
            raise RuntimeError(f"config must not contain secret field {k}")
    return cfg


def opt(args, name, default=None):
    val = getattr(args, name, None)
    if val is not None:
        return val
    return args.config_data.get(name, default)


def preflight(args):
    if sys.version_info < (3, 10):
        raise RuntimeError("python >= 3.10 required")
    keys_path = os.path.abspath(opt(args, "keys"))
    if not os.path.isfile(keys_path):
        raise RuntimeError(f"keys.json not found: {keys_path}")
    if os.name == "posix" and (os.stat(keys_path).st_mode & 0o077):
        raise RuntimeError(f"keys.json is group/other-readable; chmod 600 before running the agent: {keys_path}")
    keys = read_json(keys_path, "keys.json")
    pub = keys.get("ed25519_public_hex") or keys.get("ed25519_public")
    if isinstance(pub, dict):
        pub = pub.get("hex") or pub.get("public_hex")
    if not isinstance(pub, str) or not re.fullmatch(r"[0-9a-fA-F]{64}", pub):
        raise RuntimeError("keys.json lacks a valid ed25519 public key")
    gtk = opt(args, "gtk", "generate-testnet-keys")
    gtk_path = shutil.which(gtk) if os.path.basename(gtk) == gtk else gtk
    if not gtk_path or not os.path.isfile(gtk_path):
        raise RuntimeError(f"generate-testnet-keys binary not found/executable path invalid: {gtk}")
    if os.name == "posix" and not os.access(gtk_path, os.X_OK):
        raise RuntimeError(f"generate-testnet-keys is not executable: {gtk_path}")
    want_gtk = str(opt(args, "require_gtk_sha256", "") or "").lower()
    if want_gtk:
        if not HEX64.match(want_gtk):
            raise RuntimeError("require_gtk_sha256 must be 64 hex chars")
        got_gtk = sha256_file(gtk_path)
        if got_gtk != want_gtk:
            raise RuntimeError(f"generate-testnet-keys hash mismatch: got {got_gtk[:16]}…, require {want_gtk[:16]}…")
    jc_share = opt(args, "jc_share", "jc-share")
    jc_path = shutil.which(jc_share) if os.path.basename(jc_share) == jc_share else jc_share
    v4_transport = not bool(opt(args, "allow_v1_transport", False))
    if v4_transport:
        if not jc_path or not os.path.isfile(jc_path):
            raise RuntimeError(
                "jc-share binary not found — required for the v4 triple-hybrid dealing "
                "transport. Build tools/jc-share or set jc_share in the seat config. "
                "The loud emergency escape hatch is allow_v1_transport=true, which "
                "surrenders post-quantum protection of consensus shares in transit.")
        if os.name == "posix" and not os.access(jc_path, os.X_OK):
            raise RuntimeError(f"jc-share is not executable: {jc_path}")
    wd = os.path.abspath(opt(args, "workdir", "./r6-work"))
    os.makedirs(wd, exist_ok=True)
    probe = os.path.join(wd, ".write-probe")
    atomic_write(probe, b"ok")
    os.unlink(probe)
    if not opt(args, "require_spec_sha256") and not opt(args, "allow_unpinned_spec", False):
        raise RuntimeError(
            "spec pinning is mandatory: set require_spec_sha256 in r6-seat.json "
            "(or explicitly allow_unpinned_spec for rehearsal only)")
    kem_pem = opt(args, "kem_pem")
    if kem_pem and os.name == "posix" and os.path.isfile(kem_pem) and (os.stat(kem_pem).st_mode & 0o077):
        raise RuntimeError(f"ML-KEM PEM is group/other-readable; chmod 600 before use: {kem_pem}")
    return keys_path, keys, pub.lower(), gtk_path, wd, (jc_path if v4_transport else None)


def acquire_token(args, keys_path):
    token_fd = opt(args, "token_fd")
    if token_fd is not None:
        chunks = []
        while True:
            b = os.read(int(token_fd), 4096)
            if not b:
                break
            chunks.append(b)
        os.close(int(token_fd))
        return b"".join(chunks).decode().strip()

    sealed_blob = opt(args, "sealed_blob")
    if sealed_blob:
        return open_sealed_token(
            keys_path, os.path.abspath(sealed_blob),
            kem_keys_json=opt(args, "kem_keys_json", "") or "",
            kem_pem=opt(args, "kem_pem", "") or "")

    token_file = opt(args, "token_file")
    if token_file:
        if os.name == "posix":
            mode = os.stat(token_file).st_mode & 0o777
            if mode & 0o077:
                log("WARNING: token_file is readable by group/other; sealed_blob is the production path")
        with open(token_file, "rb") as f:
            return f.read().decode().strip()

    token = opt(args, "token")
    if token:
        if not opt(args, "allow_argv_token", False):
            raise RuntimeError("refusing argv token; use sealed_blob or token_fd (allow_argv_token is rehearsal-only)")
        return token
    raise RuntimeError("no token source: use sealed_blob+kem_pem/kem_keys_json, token_fd, or rehearsal-only alternatives")


class Agent:
    def __init__(self, args):
        self.args = args
        self.keys_path, self.keys, self.me, self.gtk, self.wd, self.jc_share = preflight(args)
        self.me_short = self.me[:8]
        self.checkpoint = Checkpoint(self.wd)
        self.last_heartbeat = 0.0
        self.legacy_hb_warned = False
        self.started = time.time()
        self.safety_timeout_hours = float(opt(args, "safety_timeout_hours", 0) or 0)

    def token_and_relay(self):
        token = acquire_token(self.args, self.keys_path)
        return Relay(opt(self.args, "relay"), token,
                     tls_fingerprint=opt(self.args, "tls_fingerprint", "") or "",
                     allow_insecure_http=bool(opt(self.args, "allow_insecure_http", False)))

    def set_phase(self, phase, **kw):
        self.checkpoint.update(phase=phase, **kw)
        log(f"phase: {phase}")

    def heartbeat(self, relay, force=False, **extra):
        now = time.time()
        interval = float(opt(self.args, "heartbeat_secs", DEFAULT_HEARTBEAT_SECS) or DEFAULT_HEARTBEAT_SECS)
        if not force and now - self.last_heartbeat < interval:
            return
        self.last_heartbeat = now
        seq = self.checkpoint.next_seq()
        payload = {
            "type": "r6-heartbeat",
            "agent": AGENT_VERSION,
            "seat": self.me_short,
            "seq": seq,
            "ts": utcnow(),
            "phase": self.checkpoint.get("phase"),
        }
        sharing_fp = self.checkpoint.get("sharing_fp16")
        if sharing_fp:
            payload["sharing_fp16"] = sharing_fp
        payload.update(extra)
        data = json.dumps(payload, sort_keys=True).encode()
        try:
            relay.put(f"heartbeat-{self.me_short}.json", data)
            relay.put(f"agent-state-{self.me_short}.json", data)
        except Exception as e:
            # A lost local checkpoint must not permanently strand status at
            # seq=1. Recover the relay's current sequence once; the next tick
            # can then continue monotonically.
            try:
                old_raw = relay.get(f"heartbeat-{self.me_short}.json")
                if old_raw:
                    old = json.loads(old_raw.decode())
                    old_seq = int(old.get("seq") or 0)
                    if old_seq >= int(self.checkpoint.state.get("heartbeat_seq") or 0):
                        self.checkpoint.state["heartbeat_seq"] = old_seq
            except Exception:
                pass
            if not self.legacy_hb_warned:
                log(f"WARNING: heartbeat/status upload failed ({type(e).__name__}); "
                    "legacy immutable relays cannot update heartbeats")
                self.legacy_hb_warned = True

    def check_abort(self, names):
        if "signal-abort" not in names and "signal-abort.json" not in names:
            return False
        name = "signal-abort" if "signal-abort" in names else "signal-abort.json"
        raw = self.relay.get(name) or b"{}"
        try:
            obj = json.loads(raw.decode())
            reason = obj.get("reason", "no reason supplied")
        except Exception:
            reason = "unparseable abort artifact"
        self.checkpoint.update(phase="ABORTED", abort_reason=reason[:300])
        # Abort is terminal for this round. Never leave an unused dealer seed
        # behind merely because the abort arrived before log publication.
        try:
            self._delete_dealer_seed()
        except Exception:
            pass
        log(f"ABORT received: {reason}")
        raise SystemExit(10)

    def check_safety_timeout(self):
        if self.safety_timeout_hours <= 0:
            return
        if time.time() - self.started > self.safety_timeout_hours * 3600:
            self.checkpoint.update(phase="CHECKPOINT_SAFE_TIMEOUT")
            log("local safety timeout reached; exiting checkpoint-safely (supervisor may restart)")
            raise SystemExit(12)

    def wait_for(self, predicate, what):
        last_report = 0
        while True:
            try:
                names = self.relay.manifest()
            except SystemExit:
                raise
            except Exception as e:
                log(f"  relay unreachable while waiting for {what}: {type(e).__name__}: {str(e)[:160]}")
                self.check_safety_timeout()
                time.sleep(POLL_SECS)
                continue
            self.check_abort(names)
            # Predicate errors are validation failures, not network failures.
            # They must fail closed rather than being retried as if the relay
            # might eventually repair an invalid immutable signal.
            got = predicate(names)
            self.heartbeat(self.relay)
            if got is not None:
                return got
            now = time.time()
            if now - last_report > 120:
                log(f"  waiting for {what} (bounded by completion/abort, not a 6h timeout)")
                last_report = now
            self.check_safety_timeout()
            time.sleep(POLL_SECS)

    def download_verified(self, name, want_sha256=None):
        data = self.relay.get(name)
        if data is None:
            raise RuntimeError(f"relay artifact missing: {name}")
        got = sha256_bytes(data)
        if want_sha256 and got != want_sha256.lower():
            raise RuntimeError(f"hash mismatch for {name}: got {got}, want {want_sha256.lower()}")
        return data

    def register_share_request(self):
        candidates = [
            os.path.join(os.path.dirname(self.keys_path), "share-request.json"),
            os.path.join(self.wd, "share-request.json"),
            os.path.join(os.getcwd(), "share-request.json"),
        ]
        explicit = opt(self.args, "share_request")
        if explicit:
            candidates.insert(0, explicit)
        for sr_path in candidates:
            if not sr_path or not os.path.isfile(sr_path):
                continue
            try:
                sr = read_json(sr_path, "share-request.json")
                if (sr.get("ed25519_public_hex") or "").lower() == self.me:
                    self.relay.put(f"share-request-{self.me_short}.json", open(sr_path, "rb").read())
                    log("share-request registered on the relay")
                    return
                log("WARNING: share-request.json pubkey mismatch — not uploaded")
            except Exception as e:
                log(f"WARNING: share-request upload failed ({type(e).__name__}: {str(e)[:120]})")
        log("no valid share-request.json found; coordinator may already have it, otherwise registration is incomplete")

    def get_spec(self):
        spec_name = opt(self.args, "spec_name", "dkg-info.json")
        if not SAFE_RELAY_NAME.match(str(spec_name)) or os.path.basename(str(spec_name)) != str(spec_name):
            raise RuntimeError(f"unsafe relay spec artifact name: {spec_name!r}")
        if str(spec_name) != "dkg-info.json" and not (str(spec_name).startswith("dkg-info-r") and str(spec_name).endswith(".json")):
            raise RuntimeError("spec_name must be dkg-info.json or dkg-info-r*.json")
        info_path = os.path.join(self.wd, spec_name)
        pinned = str(opt(self.args, "require_spec_sha256", "") or "").lower()
        if pinned and not HEX64.match(pinned):
            raise RuntimeError("require_spec_sha256 must be 64 hex chars")
        # The relay artifact is the common namespace root even when the
        # operator pre-staged a local pinned copy. Always wait for it and
        # byte-compare: a correct local pin alone cannot protect the round if
        # other seats are signing different relay bytes.
        if spec_name not in self.relay.manifest():
            log(f"waiting for coordinator round spec {spec_name}...")
            self.wait_for(lambda names: [spec_name] if spec_name in names else None, "round spec")
        relay_data = self.download_verified(spec_name)
        if not os.path.isfile(info_path):
            atomic_write(info_path, relay_data)
        data = open(info_path, "rb").read()
        if data != relay_data:
            raise RuntimeError(
                f"local pre-staged spec {info_path} differs from immutable relay artifact {spec_name}; "
                "refusing to sign a divergent round spec")
        digest = sha256_bytes(data)
        if pinned and digest != pinned:
            raise RuntimeError(f"round spec hash mismatch: got {digest}, require {pinned}; refusing to sign")
        if not pinned:
            if not opt(self.args, "allow_unpinned_spec", False):
                raise RuntimeError(
                    "require_spec_sha256 is mandatory before signing; set allow_unpinned_spec=true "
                    "only for explicit offline rehearsal/development")
            log(f"WARNING: explicitly unpinned spec in use; sha256={digest}")
        else:
            log(f"round spec pinned and verified sha256={digest[:16]}…")
        info = read_json(info_path, "round spec")
        for k in ("dealers", "players", "round"):
            if k not in info:
                raise RuntimeError(f"round spec lacks required field {k}")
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
        prev_hex = str(info.get("previous_output_hex", "")).lower()
        if not prev_hex or len(prev_hex) % 2 or not re.fullmatch(r"[0-9a-f]+", prev_hex):
            raise RuntimeError(
                "round spec lacks valid previous_output_hex; R6 automation is reshare-only "
                "and refuses accidental fresh-deal key rotation")
        old_round = self.checkpoint.get("round")
        if old_round is not None and int(old_round) != int(info.get("round")):
            raise RuntimeError(
                f"checkpoint/workdir belongs to round {old_round}, not {info.get('round')}; "
                "use a fresh workdir rather than reusing secret/dealing state across rounds")
        self.checkpoint.update(spec_name=spec_name, spec_sha256=digest, round=info.get("round"))
        return info_path, info

    def signal_doc(self, name):
        raw = self.relay.get(name)
        if raw is None:
            return None
        try:
            obj = json.loads(raw.decode())
        except Exception as e:
            raise RuntimeError(f"{name} is not valid JSON; R6 refuses legacy presence-only signals: {e}")
        want = name[len("signal-"):] if name.startswith("signal-") else name
        if obj.get("signal") != want or int(obj.get("version", 0)) != 1:
            raise RuntimeError(f"{name} has wrong signal/version; refusing malformed or legacy control artifact")
        round_no = self.checkpoint.state.get("round")
        if round_no is not None and int(obj.get("round", -1)) != int(round_no):
            raise RuntimeError(f"{name} round mismatch; refusing cross-round control artifact")
        if name in ("signal-ack", "signal-log", "signal-finalize"):
            if not isinstance(obj.get("qualified_dealers"), list) or not isinstance(obj.get("excluded_dealers"), list):
                raise RuntimeError(f"{name} lacks qualified/excluded dealer lists; refusing ambiguous control artifact")
        return obj

    def deal_phase(self, info_path, info):
        dealers, players = info["dealers"], info["players"]
        if self.me not in dealers:
            return False
        # If the immutable dealing-close signal already exists, it is
        # authoritative. A late/restarted excluded dealer must not generate a
        # fresh seed or upload a pointless late dealing.
        names = self.relay.manifest()
        if "signal-ack" in names:
            sig = self.signal_doc("signal-ack")
            def listed(values):
                if not isinstance(values, list):
                    return False
                return any(str(v).lower() in (self.me, self.me_short) or str(v).lower().startswith(self.me_short)
                           for v in values)
            if listed(sig.get("excluded_dealers") or []) or (
                    isinstance(sig.get("qualified_dealers"), list) and sig.get("qualified_dealers")
                    and not listed(sig.get("qualified_dealers"))):
                self.checkpoint.update(dealer_excluded=True)
                log("signal-ack already excludes this seat as dealer; skipping deal phase")
                # The immutable close means this dealer seed can never be
                # needed for dkg-log; do not retain it merely because this host
                # restarted after the phase closed.
                self._delete_dealer_seed()
                return False

        deal_dir = os.path.join(self.wd, "deal")
        os.makedirs(deal_dir, exist_ok=True)
        pub_name = f"dealing-pub-{self.me_short}.json"
        pub_file = os.path.join(deal_dir, pub_name)
        seed_path = os.path.join(deal_dir, "dealer.seed")
        expected_priv = [f"dealing-priv-{self.me_short}-for-{p[:8]}.json" for p in players]

        def local_bytes(path):
            try:
                data = open(path, "rb").read()
                json.loads(data.decode())
                return data
            except Exception:
                return None

        # Reconcile local partial output with immutable relay bytes before any
        # regeneration. Real GTK re-randomizes recipient encryption even when
        # the seeded plaintext dealing is deterministic, so an already-published
        # ciphertext must remain the byte-for-byte authoritative copy.
        names = self.relay.manifest()
        for name in [pub_name] + expected_priv:
            path = os.path.join(deal_dir, name)
            lb = local_bytes(path) if os.path.isfile(path) else None
            rb = self.relay.get(name) if name in names else None
            if rb is not None:
                if lb is not None and lb != rb:
                    raise RuntimeError(f"local/relay dealing bytes differ for {name}; refusing input drift")
                if lb is None:
                    atomic_write(path, rb)
            elif os.path.isfile(path) and lb is None:
                # A crash in GTK's direct non-atomic JSON write can leave a
                # truncated file. It has not been published, so discard only
                # that exact corrupt artifact and regenerate below.
                os.unlink(path)
                log(f"discarded truncated/unparseable unpublished local artifact {name}")

        missing_priv = [n for n in expected_priv if not os.path.isfile(os.path.join(deal_dir, n))]
        need_deal = missing_priv or not os.path.isfile(pub_file)
        if need_deal:
            have_any = os.path.isfile(pub_file) or any(os.path.isfile(os.path.join(deal_dir, n)) for n in expected_priv)
            if have_any and not os.path.isfile(seed_path):
                raise RuntimeError("partial dealing artifacts exist but dealer.seed is missing; cannot resume deterministic dealing")
            self.set_phase("DEAL")
            if not os.path.isfile(seed_path):
                # Pre-create the exact 32-byte seed with restrictive permissions.
                # GTK would create it itself if absent, but direct Rust file
                # creation follows the process umask and can be transiently
                # group/other-readable before the agent gets a chance to chmod.
                atomic_write(seed_path, os.urandom(32))
                if os.name == "posix":
                    os.chmod(seed_path, 0o600)
            if not have_any:
                sh([self.gtk, "dkg-deal", "--info", info_path, "--keys", self.keys_path,
                    "--out-dir", deal_dir], "dkg-deal")
            else:
                # Regenerate into a temporary sibling using the same dealer.seed,
                # then adopt only files that are missing locally. Never overwrite
                # an extant ciphertext: it may already be immutable on the relay.
                regen = tempfile.mkdtemp(prefix="deal-regen-", dir=self.wd)
                try:
                    atomic_write(os.path.join(regen, "dealer.seed"), open(seed_path, "rb").read())
                    sh([self.gtk, "dkg-deal", "--info", info_path, "--keys", self.keys_path,
                        "--out-dir", regen], "dkg-deal")
                    gen_pub = os.path.join(regen, pub_name)
                    if not os.path.isfile(gen_pub):
                        raise RuntimeError("regenerated dealing lacks public commitment")
                    gen_pub_bytes = open(gen_pub, "rb").read()
                    if os.path.isfile(pub_file):
                        if open(pub_file, "rb").read() != gen_pub_bytes:
                            raise RuntimeError("regenerated public commitment differs; seed/spec/input drift")
                    else:
                        atomic_write(pub_file, gen_pub_bytes)
                    for name in missing_priv:
                        src = os.path.join(regen, name)
                        if not os.path.isfile(src):
                            raise RuntimeError(f"regenerated dealing lacks {name}")
                        atomic_write(os.path.join(deal_dir, name), open(src, "rb").read())
                finally:
                    # Exact-file cleanup only; no recursive deletion. Leaving a
                    # stray directory is safer than deleting an unexpected tree.
                    try:
                        for fn in os.listdir(regen):
                            fp = os.path.join(regen, fn)
                            if os.path.isfile(fp):
                                os.unlink(fp)
                        os.rmdir(regen)
                    except OSError:
                        pass
            if os.name == "posix" and os.path.exists(seed_path):
                os.chmod(seed_path, 0o600)
            if not os.path.isfile(pub_file):
                raise RuntimeError("dkg-deal completed but public commitment is missing")

        missing_priv = [n for n in expected_priv if not os.path.isfile(os.path.join(deal_dir, n))]
        if missing_priv:
            raise RuntimeError("incomplete dealing after regeneration; missing " + ",".join(missing_priv))
        upload_names = [pub_name] + sorted(expected_priv)
        # v4 transport: every per-player dealing crosses the relay nested
        # inside a triple-hybrid envelope sealed to the recipient's bundle.
        # Wraps are generated once and persisted as <name>.v4wrap next to
        # the dealing files — sealing is ephemeral-randomised but relay
        # artifacts are immutable write-once, so crash-resume MUST reuse
        # the exact wrapped bytes. The public commitment stays unwrapped.
        wrap_map = {}
        if self.jc_share is not None:
            bundles = v4_fetch_bundles(self, self.relay, players)
            for fn in sorted(expected_priv):
                # filename shape: dealing-priv-<dealer8>-for-<player8>.json
                player_short = fn.rsplit("-for-", 1)[1][:8]
                full = [pl for pl in players if pl[:8] == player_short]
                if len(full) != 1:
                    raise RuntimeError(f"cannot map {fn} to exactly one spec player")
                src = os.path.join(deal_dir, fn)
                wrapped = src + ".v4wrap"
                if not os.path.isfile(wrapped):
                    v4_wrap_file(self, bundles[full[0]], src, wrapped)
                    if os.name == "posix":
                        os.chmod(wrapped, 0o600)
                wrap_map[fn] = wrapped
        for fn in upload_names:
            if fn in wrap_map:
                self.relay.put(fn, open(wrap_map[fn], "rb").read())
            else:
                self.relay.put(fn, open(os.path.join(deal_dir, fn), "rb").read())
        count_priv = len(expected_priv)
        self.checkpoint.update(dealing_pub_sha256=sha256_file(pub_file), dealing_priv_count=count_priv)
        log(f"dealings uploaded ({count_priv} player files + public commitment)")
        return True

    def ack_phase(self, info_path, info):
        dealers, players = info["dealers"], info["players"]
        if self.me not in players:
            return None
        dealer_shorts = [d[:8] for d in dealers]
        priv_dir = os.path.join(self.wd, "for-me")
        ack_dir = os.path.join(self.wd, "acks")
        os.makedirs(priv_dir, exist_ok=True)
        os.makedirs(ack_dir, exist_ok=True)

        def ready(names):
            def exact_for(shorts):
                got = []
                for ds in sorted(set(shorts)):
                    n = f"dealing-priv-{ds}-for-{self.me_short}.json"
                    if n in names:
                        got.append(n)
                return got

            if "signal-ack" in names:
                sig = self.signal_doc("signal-ack")  # validate JSON if present
                qshorts = set()
                for v in sig.get("qualified_dealers") or []:
                    s = str(v).lower()
                    if re.fullmatch(r"[0-9a-f]{8,64}", s):
                        qshorts.add(s[:8])
                # Once the dealing phase is closed, late dealings are outside
                # the canonical input set even if they appear on the relay.
                # Ack exactly the complete frozen qualified dealer cohort, not
                # whichever partial subset happened to be visible first. A
                # coordinator-qualified dealer is defined as having every exact
                # per-player ciphertext present, so waiting here is safe.
                if not qshorts:
                    raise RuntimeError("signal-ack qualifies zero dealers; refusing ambiguous empty input set")
                got = exact_for(qshorts)
                return got if len(got) == len(qshorts) else None
            got = exact_for(dealer_shorts)
            return got if len(got) == len(dealer_shorts) else None

        needed_now = {f"dealing-priv-{ds}-for-{self.me_short}.json" for ds in dealer_shorts}
        existing = {f for f in os.listdir(priv_dir) if f.startswith("dealing-priv-")}
        if not needed_now.issubset(existing):
            self.set_phase("COLLECT_DEALINGS")
            got = self.wait_for(ready, f"{len(dealer_shorts)} sealed dealings or signal-ack")
            for n in got:
                data = self.download_verified(n)
                if self.jc_share is not None:
                    scheme = v4_envelope_scheme(data)
                    if scheme != V4_SCHEME:
                        raise RuntimeError(
                            f"{n} carries scheme {scheme or '<unparseable>'}, expected the v4 "
                            "triple-hybrid transit envelope — the dealer is running pre-v4 "
                            "tooling or the artifact is not a sealed dealing. No silent "
                            "downgrade: the fleet upgrades together or the round does not run.")
                    data = v4_unwrap_bytes(self, data, n)
                atomic_write(os.path.join(priv_dir, n), data)
            log(f"{len(got)} sealed dealings collected")
        # GTK consumes the whole private-dealing directory. Remove local copies
        # outside the authoritative cohort (late/excluded dealers or stale local
        # artifacts); immutable relay copies remain available for audit.
        if "signal-ack" in self.relay.manifest():
            sig = self.signal_doc("signal-ack")
            qshorts = set()
            for v in sig.get("qualified_dealers") or []:
                s = str(v).lower()
                if re.fullmatch(r"[0-9a-f]{8,64}", s):
                    qshorts.add(s[:8])
            if not qshorts:
                raise RuntimeError("signal-ack qualifies zero dealers; refusing ambiguous empty input set")
            allowed = {f"dealing-priv-{ds}-for-{self.me_short}.json" for ds in qshorts}
        else:
            allowed = {f"dealing-priv-{ds}-for-{self.me_short}.json" for ds in dealer_shorts}
        for fn in list(os.listdir(priv_dir)):
            if fn.startswith("dealing-priv-") and fn.endswith(".json") and fn not in allowed:
                os.unlink(os.path.join(priv_dir, fn))
                log(f"ignored non-authoritative local private dealing {fn}")
        priv_files = sorted(f for f in os.listdir(priv_dir)
                            if f.startswith("dealing-priv-") and f.endswith(".json"))
        fp_lines = []
        for fn in priv_files:
            fp_lines.append(f"{fn}:{sha256_file(os.path.join(priv_dir, fn))}\n")
        ack_input_fp = sha256_bytes("".join(fp_lines).encode())
        if self.checkpoint.get("ack_input_fp") != ack_input_fp:
            self.set_phase("ACK")
            # Regenerate from a clean output directory. Acks are deterministic
            # for unchanged valid inputs, so byte-identical republication is
            # harmless; a crash during the prior GTK run cannot leave a silent
            # partial ack set looking complete.
            for old in list(os.listdir(ack_dir)):
                if old.startswith("ack-") and old.endswith(".json"):
                    os.unlink(os.path.join(ack_dir, old))
            invalid_inputs = []
            # Real GTK currently panics on an undecryptable/malformed private
            # dealing instead of converting that file alone into a complaint.
            # Feeding the whole directory in one invocation would let one bad
            # dealer ciphertext prevent acks to every valid dealer. Isolate one
            # exact artifact per invocation; malformed input becomes a missing
            # ack/reveal case, while tool/system failures still fail closed.
            invalid_markers = (
                "dealing-priv decryption failed",
                "undecodable DealerPrivMsg",
                "bad priv_msg_hex",
                "bad ephem",
                "bad nonce",
                "bad ct hex",
                "unknown dealing-priv scheme",
                "neither priv_msg_hex nor enc",
                "is not valid",
            )
            for fn in priv_files:
                one_dir = tempfile.mkdtemp(prefix="ack-input-", dir=self.wd)
                try:
                    shutil.copyfile(os.path.join(priv_dir, fn), os.path.join(one_dir, fn))
                    res = subprocess.run([self.gtk, "dkg-ack", "--info", info_path, "--keys", self.keys_path,
                                          "--priv-dir", one_dir, "--out-dir", ack_dir],
                                         capture_output=True, text=True)
                    if res.returncode != 0:
                        err = (res.stderr or res.stdout or "")
                        input_decode_failure = any(x in err for x in invalid_markers if x != "is not valid") or \
                            ("is not valid" in err and fn in err)
                        if input_decode_failure:
                            invalid_inputs.append(fn)
                            log(f"invalid/undecryptable private dealing treated as complaint input: {fn}")
                            continue
                        raise RuntimeError(f"dkg-ack failed for isolated input {fn} (rc={res.returncode}): {err[-1200:]}")
                finally:
                    try:
                        for x in os.listdir(one_dir):
                            os.unlink(os.path.join(one_dir, x))
                        os.rmdir(one_dir)
                    except OSError:
                        pass
            if invalid_inputs:
                log("private dealings failed local decode/parse and were not acked: " + ",".join(invalid_inputs))
            self.checkpoint.update(ack_input_fp=ack_input_fp, invalid_ack_inputs=invalid_inputs)
        expected_ack_names = {f"ack-{self.me_short}-to-{ds}.json" for ds in dealer_shorts}
        if "signal-ack" in self.relay.manifest():
            sig = self.signal_doc("signal-ack")
            qshorts = set()
            for v in sig.get("qualified_dealers") or []:
                s = str(v).lower()
                if re.fullmatch(r"[0-9a-f]{8,64}", s):
                    qshorts.add(s[:8])
            expected_ack_names = {f"ack-{self.me_short}-to-{ds}.json" for ds in qshorts}
        ack_files = [f for f in sorted(os.listdir(ack_dir))
                     if f in expected_ack_names and os.path.isfile(os.path.join(ack_dir, f))]
        if not ack_files:
            if "signal-ack" in self.relay.manifest():
                log("zero valid acks after authoritative dealing close; continuing because missing/invalid shares must be revealed in dealer logs")
                self.checkpoint.update(ack_count=0)
                return priv_dir
            raise RuntimeError("dkg-ack produced zero valid acks before dealing close; do not continue silently")
        for fn in ack_files:
            self.relay.put(fn, open(os.path.join(ack_dir, fn), "rb").read())
        self.checkpoint.update(ack_count=len(ack_files))
        log(f"acks uploaded ({len(ack_files)} valid acks)")
        return priv_dir

    def log_phase(self, info_path, info):
        dealers, players = info["dealers"], info["players"]
        if self.me not in dealers:
            return
        log_dir = os.path.join(self.wd, "logs")
        os.makedirs(log_dir, exist_ok=True)
        own_log = f"log-{self.me_short}.json"
        own_log_path = os.path.join(log_dir, own_log)
        acks_for_me_dir = os.path.join(self.wd, "acks-for-me")
        os.makedirs(acks_for_me_dir, exist_ok=True)

        def matches_me(values):
            if not isinstance(values, list):
                return False
            return any(str(v).lower() in (self.me, self.me_short) or str(v).lower().startswith(self.me_short)
                       for v in values)

        def ready(names):
            if "signal-log" not in names:
                return None
            sig = self.signal_doc("signal-log")  # validate JSON if present
            # R6 coordinator signals may explicitly qualify/exclude dealers.
            # An excluded dealer skips log publication instead of waiting
            # forever for acks that correctly never arrived.
            qualified = sig.get("qualified_dealers") if isinstance(sig, dict) else None
            excluded = sig.get("excluded_dealers") if isinstance(sig, dict) else None
            if matches_me(excluded or []):
                return ("EXCLUDED", [])
            if isinstance(qualified, list) and qualified and not matches_me(qualified):
                return ("EXCLUDED", [])
            cacks = sig.get("canonical_acks")
            if not isinstance(cacks, dict) or self.me_short not in cacks:
                raise RuntimeError(
                    "signal-log lacks canonical_acks for this dealer; refusing to incorporate "
                    "timing-dependent late acks. Republish the round with current r6-orchestrate.")
            entries = cacks[self.me_short]
            if not isinstance(entries, list):
                raise RuntimeError("signal-log canonical_acks entry is not a list")
            roster_shorts = {p[:8].lower() for p in players}
            suffix = f"-to-{self.me_short}.json"
            for ent in entries:
                if not isinstance(ent, dict) or not ent.get("name") or not HEX64.match(str(ent.get("sha256", ""))):
                    raise RuntimeError("signal-log canonical_acks contains a malformed name/hash entry")
                nm = str(ent.get("name"))
                if not SAFE_RELAY_NAME.match(nm) or not nm.startswith("ack-") or not nm.endswith(suffix):
                    raise RuntimeError(f"signal-log canonical ack is not an exact ack artifact for this dealer: {nm!r}")
                player_short = nm[len("ack-"):-len(suffix)]
                if player_short.lower() not in roster_shorts:
                    raise RuntimeError(f"signal-log canonical ack is outside the frozen player roster: {nm!r}")
            return ("READY", entries)

        self.set_phase("WAIT_SIGNAL_LOG")
        mode, entries = self.wait_for(ready, "coordinator signal-log")
        if mode == "EXCLUDED":
            log("coordinator signal excludes this seat as dealer; skipping log publication and continuing as player")
            self.checkpoint.update(dealer_excluded=True)
            # The immutable signal means this seed can never be needed again;
            # ceremony secret cleanup applies even to an excluded dealer.
            self._delete_dealer_seed()
            return
        os.makedirs(acks_for_me_dir, exist_ok=True)
        expected_ack_inputs = {ent["name"] for ent in entries}
        for fn in list(os.listdir(acks_for_me_dir)):
            if fn.startswith("ack-") and fn.endswith(".json") and fn not in expected_ack_inputs:
                os.unlink(os.path.join(acks_for_me_dir, fn))
                log(f"ignored non-canonical local ack input {fn}")
        for ent in entries:
            data = self.download_verified(ent["name"], ent["sha256"])
            atomic_write(os.path.join(acks_for_me_dir, ent["name"]), data)
        self.set_phase("PUBLISH_LOG")
        seed_path = os.path.join(self.wd, "deal", "dealer.seed")
        relay_log = self.relay.get(own_log)
        if relay_log is not None:
            # Immutable relay bytes are authoritative. Restore them if a crash
            # occurred after upload but before/while checkpoint-local cleanup.
            if not os.path.isfile(own_log_path) or open(own_log_path, "rb").read() != relay_log:
                atomic_write(own_log_path, relay_log)
                log("restored own dealer log bytes from immutable relay artifact")
            self.relay.put(own_log, relay_log)
            self._delete_dealer_seed()
            log("log already present on relay; dealer.seed deleted")
            return
        if not os.path.isfile(seed_path):
            if os.path.isfile(own_log_path):
                raise RuntimeError(
                    "local dealer log exists but neither immutable relay copy nor dealer.seed exists; "
                    "cannot prove which canonical ack set produced it — refusing ambiguous upload")
            raise RuntimeError("dealer.seed missing before first log publication")
        # Recompute from the exact canonical ack input. If a crash happened after
        # generation but before upload, deterministic output should be identical;
        # if a stale/manual local artifact differs, replace it before first upload.
        regen = tempfile.mkdtemp(prefix="log-regen-", dir=self.wd)
        try:
            sh([self.gtk, "dkg-log", "--info", info_path, "--keys", self.keys_path,
                "--seed-file", seed_path,
                "--acks-dir", acks_for_me_dir, "--out-dir", regen], "dkg-log")
            regen_log = os.path.join(regen, own_log)
            if not os.path.isfile(regen_log):
                raise RuntimeError("dkg-log completed but regenerated own log artifact is missing")
            data = open(regen_log, "rb").read()
            if os.path.isfile(own_log_path):
                old = open(own_log_path, "rb").read()
                if old != data:
                    os.unlink(own_log_path)
                    log("unpublished local dealer log differed from exact canonical regeneration; replaced")
            if not os.path.isfile(own_log_path):
                atomic_write(own_log_path, data)
        finally:
            try:
                if os.path.isdir(regen):
                    for fn in os.listdir(regen):
                        os.unlink(os.path.join(regen, fn))
                    os.rmdir(regen)
            except OSError:
                pass
        self.relay.put(own_log, open(own_log_path, "rb").read())
        self._delete_dealer_seed()
        log("log uploaded; dealer.seed deleted")

    def _delete_dealer_seed(self):
        seed_path = os.path.join(self.wd, "deal", "dealer.seed")
        if os.path.isfile(seed_path):
            os.unlink(seed_path)

    def fetch_share_requests(self, info):
        req_dir = os.path.join(self.wd, "share-requests")
        os.makedirs(req_dir, exist_ok=True)
        names = self.relay.manifest()
        self.check_abort(names)
        for n in names:
            if n.startswith("share-request-") and n.endswith(".json"):
                dst = os.path.join(req_dir, n)
                if not os.path.isfile(dst):
                    data = self.download_verified(n)
                    atomic_write(dst, data)
        seen = {}
        for fn in sorted(os.listdir(req_dir)):
            if not fn.startswith("share-request-") or not fn.endswith(".json"):
                continue
            fp = os.path.join(req_dir, fn)
            try:
                pk = (read_json(fp, fn).get("ed25519_public_hex") or "").lower()
                if not re.fullmatch(r"[0-9a-f]{64}", pk):
                    raise ValueError("bad/missing pubkey")
            except Exception:
                bad = fp + ".bad"
                if not os.path.exists(bad):
                    os.rename(fp, bad)
                log(f"set aside unparseable {fn}")
                continue
            if pk in seen:
                os.unlink(fp)
                log(f"deduped duplicate request for {pk[:8]} ({fn}; kept {seen[pk]})")
            else:
                seen[pk] = fn
        # GTK assigns validator indices by enumerating the requests directory.
        # It must contain exactly the frozen player roster: off-roster public
        # requests are harmless as relay artifacts but poisonous as local input.
        allowed = {str(p).lower() for p in info["players"]}
        for pk, fn in list(seen.items()):
            if pk not in allowed:
                os.unlink(os.path.join(req_dir, fn))
                log(f"ignored off-roster share-request {fn}")
                del seen[pk]
        missing = sorted(allowed - set(seen))
        if missing:
            raise RuntimeError("share-request input set incomplete for frozen player roster: " +
                               ",".join(p[:8] for p in missing))
        return req_dir, seen

    def canonical_inputs(self, sig, priv_dir):
        entries = sig["canonical_logs"]
        cset = sig["canonical_set_sha256"]
        suffix = cset[:12]
        canon_log_dir = os.path.join(self.wd, f"logs-canonical-{suffix}")
        canon_priv_dir = os.path.join(self.wd, f"for-me-canonical-{suffix}")
        os.makedirs(canon_log_dir, exist_ok=True)
        os.makedirs(canon_priv_dir, exist_ok=True)
        self.set_phase("FETCH_CANONICAL_LOGS", canonical_set_sha256=cset)
        expected_log_names = {ent["name"] for ent in entries}
        for fn in list(os.listdir(canon_log_dir)):
            if fn.startswith("log-") and fn.endswith(".json") and fn not in expected_log_names:
                os.unlink(os.path.join(canon_log_dir, fn))
                log(f"ignored non-canonical local log input {fn}")
        for ent in entries:
            data = self.download_verified(ent["name"], ent["sha256"])
            atomic_write(os.path.join(canon_log_dir, ent["name"]), data)
        dealer_shorts = []
        for ent in entries:
            name = ent["name"]
            dealer_shorts.append(name[len("log-"):-len(".json")])
        all_priv_names = {f"dealing-priv-{ds}-for-{self.me_short}.json" for ds in dealer_shorts}
        invalid_inputs = set(self.checkpoint.get("invalid_ack_inputs") or [])
        # A ciphertext that already failed local decode/decryption during
        # isolated dkg-ack must not be replayed into real GTK dkg-finalize:
        # current GTK panics on that file before Player.finalize can fall back
        # to the dealer-log public reveal. Treat it as absent so the reveal
        # path is actually exercised.
        expected_priv_names = all_priv_names - invalid_inputs
        for fn in list(os.listdir(canon_priv_dir)):
            if fn.startswith("dealing-priv-") and fn.endswith(".json") and fn not in expected_priv_names:
                os.unlink(os.path.join(canon_priv_dir, fn))
                log(f"ignored non-canonical/invalid local private-dealing input {fn}")
        missing = []
        for ds in dealer_shorts:
            expected = f"dealing-priv-{ds}-for-{self.me_short}.json"
            src = os.path.join(priv_dir, expected)
            if expected in invalid_inputs:
                missing.append(ds)
                continue
            if not os.path.isfile(src):
                missing.append(ds)
                continue
            atomic_write(os.path.join(canon_priv_dir, expected), open(src, "rb").read())
        if missing:
            # A silent/complaining recipient is not supposed to possess every
            # private ciphertext: the signed dealer log publicly reveals that
            # share so Player.finalize can reconstruct it. Omitting the file is
            # therefore correct. If the log contains no reveal either, real GTK
            # dkg-finalize fails closed with cryptographic evidence.
            log("canonical private dealings absent for dealers (will rely on public reveals): " + ",".join(missing))
            self.checkpoint.update(canonical_missing_cipher_dealers=missing)
        return canon_log_dir, canon_priv_dir

    def finalize_phase(self, info_path, info, priv_dir):
        if self.me not in info["players"]:
            return
        self.set_phase("WAIT_FINALIZE_SIGNAL")

        def ready(names):
            return ["signal-finalize"] if "signal-finalize" in names else None

        self.wait_for(ready, "canonical signal-finalize")
        raw = self.relay.get("signal-finalize")
        sig = validate_finalize_signal(raw, info.get("round"))
        canon_log_dir, canon_priv_dir = self.canonical_inputs(sig, priv_dir)
        req_dir, requests = self.fetch_share_requests(info)
        cset = sig["canonical_set_sha256"]

        share_path = os.path.join(self.wd, "bls-share.json")
        staged = self.keys_path + ".g2"
        recompute = True
        share_obj = None
        if os.path.isfile(share_path):
            try:
                old = read_json(share_path, "existing bls-share.json")
                old_fp = sharing_fp_from_obj(old)
                old_cset = self.checkpoint.get("canonical_set_sha256")
                if old_fp and old_cset == cset:
                    recompute = False
                else:
                    # A superseded private share is still secret key material.
                    # It is reconstructible from the pinned canonical inputs, so
                    # do not retain secret-bearing quarantine copies indefinitely.
                    os.unlink(share_path)
                    log("existing bls-share belongs to a different/unknown input set; deleted, recomputing")
            except Exception:
                try:
                    os.unlink(share_path)
                except FileNotFoundError:
                    pass
                log("existing bls-share is unparseable; deleted, recomputing")
        elif os.path.isfile(staged):
            # Clean restart after the merge+verify step but before completion:
            # bls-share.json has intentionally been deleted, while the staged
            # keys are sufficient non-transient evidence of this seat's share.
            try:
                staged_old = read_json(staged, "staged keys.json.g2")
                if sharing_fp_from_obj(staged_old) and self.checkpoint.get("canonical_set_sha256") == cset:
                    share_obj = staged_old
                    recompute = False
                    log("using verified staged keys from checkpoint; private bls-share artifact already deleted")
            except Exception:
                pass
        if recompute:
            self.set_phase("FINALIZE")
            if not os.path.isfile(share_path):
                # fs::write preserves the mode of an existing destination on
                # POSIX. Pre-create restrictive so the private share never even
                # transiently appears with umask-derived group/other read bits.
                atomic_write(share_path, b"")
                if os.name == "posix":
                    os.chmod(share_path, 0o600)
            sh([self.gtk, "dkg-finalize", "--info", info_path, "--keys", self.keys_path,
                "--priv-dir", canon_priv_dir, "--logs-dir", canon_log_dir,
                "--requests", req_dir, "--out", share_path], "dkg-finalize")
        if share_obj is None:
            share_obj = read_json(share_path, "bls-share.json")
        sharing_fp = sharing_fp_from_obj(share_obj)
        if not sharing_fp:
            raise RuntimeError("bls-share.json lacks sharing_hex; cannot verify cross-seat consistency")
        expected_group = str(sig.get("expected_group_public_key_hex", "")).lower()
        got_group = str(share_obj.get("threshold_public_key_hex", "")).lower()
        if expected_group and got_group and got_group != expected_group:
            raise RuntimeError("group key mismatch after finalize; refusing to stage")
        self.set_phase("VERIFY", sharing_fp16=sharing_fp[:16], canonical_set_sha256=cset)

        need_merge = True
        if os.path.isfile(staged):
            try:
                staged_obj = read_json(staged, "staged keys.json.g2")
                if sharing_fp_from_obj(staged_obj) == sharing_fp:
                    need_merge = False
                else:
                    os.unlink(staged)
                    log("existing staged keys belong to a different sharing; deleted before re-merge")
            except Exception:
                try:
                    os.unlink(staged)
                except FileNotFoundError:
                    pass
                log("existing staged keys are unparseable; deleted before re-merge")
        if need_merge:
            atomic_write(staged, open(self.keys_path, "rb").read())
            if os.name == "posix":
                os.chmod(staged, 0o600)
            sh([self.gtk, "finalize", "--keys", staged, "--bls-share", share_path], "finalize")
            if os.name == "posix":
                os.chmod(staged, 0o600)
        staged_obj = read_json(staged, "staged keys.json.g2")
        staged_fp = sharing_fp_from_obj(staged_obj)
        if staged_fp != sharing_fp:
            raise RuntimeError("staged keys.json.g2 sharing fingerprint does not match bls-share")
        staged_group = str(staged_obj.get("threshold_public_key_hex", "")).lower()
        if expected_group:
            if not staged_group:
                raise RuntimeError("staged keys.json.g2 lacks threshold_public_key_hex; cannot assert group-key continuity")
            if staged_group != expected_group:
                raise RuntimeError("staged keys.json.g2 group key mismatch; refusing to report success")
        if os.path.isfile(share_path):
            try:
                os.unlink(share_path)
                log("private bls-share.json deleted after verified merge into staged keys")
            except OSError as e:
                log(f"WARNING: could not delete private bls-share.json after merge: {e}")
        log(f"STAGED: {staged} — sharing fingerprint {sharing_fp[:16]} canonical-set {cset[:16]}")
        marker = {
            "type": "r6-finalized",
            "player": self.me,
            "seat": self.me_short,
            "round": info.get("round"),
            "ok": True,
            "sharing_fp16": sharing_fp[:16],
            "canonical_set_sha256": cset,
            "verified_at": utcnow(),
            "agent": AGENT_VERSION,
        }
        marker_name = f"finalized-{self.me_short}.json"
        marker_bytes = json.dumps(marker, sort_keys=True).encode()
        existing = self.relay.get(marker_name)
        if existing is None:
            self.relay.put(marker_name, marker_bytes)
        else:
            try:
                old = json.loads(existing.decode())
            except Exception:
                old = {}
            if old.get("sharing_fp16") != sharing_fp[:16] or old.get("canonical_set_sha256") != cset:
                raise RuntimeError(
                    f"{marker_name} already exists with a different sharing/canonical fingerprint; "
                    "this is evidence of input drift — do not overwrite or proceed")
            log("finalized marker already present with matching canonical fingerprint")
        self.set_phase("REPORT", sharing_fp16=sharing_fp[:16], canonical_set_sha256=cset)
        self.heartbeat(self.relay, force=True, sharing_fp16=sharing_fp[:16])

    def idle_window(self):
        self.set_phase("IDLE_WINDOW")
        log("DKG role complete. Idling safely until ceremony-complete/window-complete or abort.")
        log("Do not swap the live keys.json except under the coordinator's window procedure.")
        while True:
            names = self.relay.manifest()
            self.check_abort(names)
            if "ceremony-complete" in names or "window-complete" in names:
                self.checkpoint.update(phase="COMPLETE")
                log("completion artifact observed; agent exiting cleanly")
                return
            self.heartbeat(self.relay)
            self.check_safety_timeout()
            time.sleep(POLL_SECS)

    def run(self):
        self.relay = self.token_and_relay()
        self.relay.health()
        self.set_phase("PRECHECK_OK")
        self.heartbeat(self.relay, force=True)
        log(f"my identity: {self.me_short}…  workdir: {self.wd}")
        self.register_share_request()
        v4_bundle_publish(self, self.relay)
        info_path, info = self.get_spec()
        dealers, players = info["dealers"], info["players"]
        am_dealer = self.me in dealers
        am_player = self.me in players
        role = "dealer+player" if am_dealer and am_player else "dealer" if am_dealer else "player" if am_player else "NOTHING"
        log(f"round {info.get('round')}: {len(dealers)} dealers, {len(players)} players; I am {role}")
        if not (am_dealer or am_player):
            raise RuntimeError("my ed25519 key is not in this round — wrong keys.json or wrong spec")
        self.checkpoint.update(role=role)
        self.deal_phase(info_path, info)
        priv_dir = self.ack_phase(info_path, info)
        self.log_phase(info_path, info)
        if am_player:
            if priv_dir is None:
                priv_dir = os.path.join(self.wd, "for-me")
            self.finalize_phase(info_path, info, priv_dir)
        self.idle_window()


def build_parser():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config", help="non-secret JSON config (see r6-agent.example.json)")
    ap.add_argument("--relay")
    ap.add_argument("--tls-fingerprint", dest="tls_fingerprint")
    ap.add_argument("--keys")
    ap.add_argument("--gtk")
    ap.add_argument("--require-gtk-sha256", dest="require_gtk_sha256")
    ap.add_argument("--workdir")
    ap.add_argument("--spec-name", dest="spec_name")
    ap.add_argument("--require-spec-sha256", dest="require_spec_sha256")
    ap.add_argument("--allow-unpinned-spec", action="store_true", default=None)
    ap.add_argument("--sealed-blob", dest="sealed_blob")
    ap.add_argument("--kem-pem", dest="kem_pem")
    ap.add_argument("--kem-keys-json", dest="kem_keys_json")
    ap.add_argument("--token-fd", type=int, dest="token_fd")
    ap.add_argument("--token-file", dest="token_file")
    ap.add_argument("--token")
    ap.add_argument("--allow-argv-token", action="store_true", default=None)
    ap.add_argument("--allow-insecure-http", action="store_true", default=None)
    ap.add_argument("--share-request", dest="share_request")
    ap.add_argument("--heartbeat-secs", type=int, dest="heartbeat_secs")
    ap.add_argument("--safety-timeout-hours", type=float, dest="safety_timeout_hours")
    return ap


def main():
    ap = build_parser()
    args = ap.parse_args()
    args.config_data = load_config(args.config)
    try:
        Agent(args).run()
    except SystemExit:
        raise
    except Exception as e:
        log(f"FATAL: {type(e).__name__}: {str(e)[:500]}")
        raise SystemExit(2)


if __name__ == "__main__":
    main()

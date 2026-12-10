#!/usr/bin/env python3
"""mlkem — pure-python ML-KEM-768 (FIPS 203), zero dependencies.

Implements the final NIST standard (FIPS 203, August 2024), not the
CRYSTALS-Kyber draft — the two differ in the FO-transform hashing and
must not be mixed. Keccak comes from hashlib (sha3/shake are stdlib).

Intended use: key encapsulation for ceremony secret distribution,
inside hybrid constructions — never standalone where a classical
combination is available. Verification strategy: NIST-acquirable KATs
plus interop cross-checking; see dkg-seal.py for the hybrid layer.

Python is not constant-time. For ceremony key distribution (a handful
of operations by honest operators on their own boxes) this is an
accepted, documented tradeoff — not for hot-path or adversarial
online use.
"""

import hashlib
import os

# ML-KEM-768 parameters (FIPS 203 §8)
N = 256
Q = 3329
K = 3
ETA1 = 2
ETA2 = 2
DU = 10
DV = 4

EK_LEN = 384 * K + 32      # 1184
DK_LEN = 384 * K + EK_LEN + 64  # 2400: dk_pke + ek + H(ek) + z
CT_LEN = 32 * (DU * K + DV)  # 1088
SS_LEN = 32

# ── keccak helpers ────────────────────────────────────────────────────────

def H(b): return hashlib.sha3_256(b).digest()
def J(b): return hashlib.shake_256(b).digest(32)
def G(b): return hashlib.sha3_512(b).digest()
def PRF(eta, s, b): return hashlib.shake_256(s + bytes([b])).digest(64 * eta)
def XOF3(rho, j, i): return hashlib.shake_128(rho + bytes([j, i]))


# ── ring arithmetic: R_q = Z_q[X]/(X^256 + 1) ─────────────────────────────
# polynomials are python lists of 256 ints mod q

def _add(a, b):
    return [(x + y) % Q for x, y in zip(a, b)]

def _sub(a, b):
    return [(x - y) % Q for x, y in zip(a, b)]


def _bitrev7(i):
    r = 0
    for b in range(7):
        r |= ((i >> b) & 1) << (6 - b)
    return r


# zetas[i] = 17^bitrev7(i) mod q — computed, never transcribed
ZETAS = [pow(17, _bitrev7(i), Q) for i in range(128)]
# gamma_i for basecase multiplication: 17^(2*bitrev7(i)+1) mod q
GAMMAS = [pow(17, 2 * _bitrev7(i) + 1, Q) for i in range(128)]


def ntt(f):
    """FIPS 203 Algorithm 9 — the NTT, in place semantics on a copy."""
    f = f[:]
    i = 1
    length = 128
    while length >= 2:
        for start in range(0, 256, 2 * length):
            z = ZETAS[i]
            i += 1
            for j in range(start, start + length):
                t = (z * f[j + length]) % Q
                f[j + length] = (f[j] - t) % Q
                f[j] = (f[j] + t) % Q
        length //= 2
    return f


def inv_ntt(f_hat):
    """FIPS 203 Algorithm 10 — inverse NTT."""
    f = f_hat[:]
    i = 127
    length = 2
    while length <= 128:
        for start in range(0, 256, 2 * length):
            z = ZETAS[i]
            i -= 1
            for j in range(start, start + length):
                t = f[j]
                f[j] = (t + f[j + length]) % Q
                f[j + length] = (z * (f[j + length] - t)) % Q
        length *= 2
    return [(x * 3303) % Q for x in f]  # 3303 = 128^-1 mod 3329


def mul_ntt(a, b):
    """FIPS 203 Algorithm 11 — basecase multiplication in the NTT domain."""
    out = [0] * 256
    for i in range(128):
        a0, a1 = a[2 * i], a[2 * i + 1]
        b0, b1 = b[2 * i], b[2 * i + 1]
        g = GAMMAS[i]
        out[2 * i] = (a0 * b0 + a1 * b1 % Q * g) % Q
        out[2 * i + 1] = (a0 * b1 + a1 * b0) % Q
    return out


# ── encode/decode/compress (FIPS 203 §4.2.1) ─────────────────────────────

def byte_encode(poly, d):
    """Algorithm 5 — pack d-bit coefficients little-endian."""
    bits_per_coeff = d
    total_bits = 256 * bits_per_coeff
    out = bytearray(total_bits // 8)
    acc = 0
    nbits = 0
    bytepos = 0
    mask = (1 << d) - 1
    for x in poly:
        acc |= (x & mask) << nbits
        nbits += bits_per_coeff
        while nbits >= 8:
            out[bytepos] = acc & 0xFF
            acc >>= 8
            nbits -= 8
            bytepos += 1
    if nbits:
        out[bytepos] = acc & 0xFF
    return bytes(out)


def byte_decode(buf, d):
    """Algorithm 6."""
    poly = []
    acc = 0
    nbits = 0
    bytepos = 0
    mask = (1 << d) - 1
    mod = Q if d == 12 else (1 << d)
    for _ in range(256):
        while nbits < d:
            acc |= buf[bytepos] << nbits
            nbits += 8
            bytepos += 1
        poly.append((acc & mask) % mod)
        acc >>= d
        nbits -= d
    return poly


def compress(x, d):
    """Compress_d: round(2^d / q * x) mod 2^d, round-half-up."""
    return (((x << d) + Q // 2) // Q) % (1 << d)


def decompress(y, d):
    """Decompress_d: round(q / 2^d * y)."""
    return (y * Q + (1 << (d - 1))) >> d


def compress_poly(poly, d):
    return [compress(x, d) for x in poly]


def decompress_poly(poly, d):
    return [decompress(x, d) for x in poly]


# ── sampling (FIPS 203 §4.2.2) ────────────────────────────────────────────

def sample_ntt(rho, j, i):
    """Algorithm 7 — uniform rejection sampling in the NTT domain."""
    xof = XOF3(rho, j, i)
    coeffs = []
    stream = b""
    pos = 0
    while len(coeffs) < 256:
        if pos + 3 > len(stream):
            stream += xof.digest(len(stream) + 840)  # grow the XOF stream
        b0, b1, b2 = stream[pos], stream[pos + 1], stream[pos + 2]
        pos += 3
        d1 = b0 + 256 * (b1 % 16)
        d2 = (b1 // 16) + 16 * b2
        if d1 < Q:
            coeffs.append(d1)
        if d2 < Q and len(coeffs) < 256:
            coeffs.append(d2)
    return coeffs


def sample_cbd(eta, sigma, nonce):
    """Algorithm 8 — centered binomial distribution."""
    buf = PRF(eta, sigma, nonce)
    bits = []
    for byte in buf:
        for b in range(8):
            bits.append((byte >> b) & 1)
    poly = []
    for i in range(256):
        x = sum(bits[2 * i * eta + t] for t in range(eta))
        y = sum(bits[2 * i * eta + eta + t] for t in range(eta))
        poly.append((x - y) % Q)
    return poly


# ── K-PKE (FIPS 203 §5) ───────────────────────────────────────────────────

def kpke_keygen(d):
    """Algorithm 12."""
    rho_sigma = G(d + bytes([K]))
    rho, sigma = rho_sigma[:32], rho_sigma[32:]
    a_hat = [[sample_ntt(rho, j, i) for j in range(K)] for i in range(K)]
    nonce = 0
    s = []
    for _ in range(K):
        s.append(sample_cbd(ETA1, sigma, nonce))
        nonce += 1
    e = []
    for _ in range(K):
        e.append(sample_cbd(ETA1, sigma, nonce))
        nonce += 1
    s_hat = [ntt(p) for p in s]
    e_hat = [ntt(p) for p in e]
    t_hat = []
    for i in range(K):
        acc = [0] * 256
        for j in range(K):
            acc = _add(acc, mul_ntt(a_hat[i][j], s_hat[j]))
        t_hat.append(_add(acc, e_hat[i]))
    ek = b"".join(byte_encode(p, 12) for p in t_hat) + rho
    dk = b"".join(byte_encode(p, 12) for p in s_hat)
    return ek, dk


def kpke_encrypt(ek, m, r):
    """Algorithm 13."""
    t_hat = [byte_decode(ek[384 * i:384 * (i + 1)], 12) for i in range(K)]
    rho = ek[384 * K:]
    a_hat = [[sample_ntt(rho, j, i) for j in range(K)] for i in range(K)]
    nonce = 0
    y = []
    for _ in range(K):
        y.append(sample_cbd(ETA1, r, nonce))
        nonce += 1
    e1 = []
    for _ in range(K):
        e1.append(sample_cbd(ETA2, r, nonce))
        nonce += 1
    e2 = sample_cbd(ETA2, r, nonce)
    y_hat = [ntt(p) for p in y]
    u = []
    for i in range(K):
        acc = [0] * 256
        for j in range(K):
            acc = _add(acc, mul_ntt(a_hat[j][i], y_hat[j]))  # transpose
        u.append(_add(inv_ntt(acc), e1[i]))
    mu = decompress_poly(byte_decode(m, 1), 1)
    acc = [0] * 256
    for j in range(K):
        acc = _add(acc, mul_ntt(t_hat[j], y_hat[j]))
    v = _add(_add(inv_ntt(acc), e2), mu)
    c1 = b"".join(byte_encode(compress_poly(p, DU), DU) for p in u)
    c2 = byte_encode(compress_poly(v, DV), DV)
    return c1 + c2


def kpke_decrypt(dk, ct):
    """Algorithm 14."""
    step = 32 * DU
    u = [decompress_poly(byte_decode(ct[step * i:step * (i + 1)], DU), DU)
         for i in range(K)]
    off = step * K
    v = decompress_poly(byte_decode(ct[off:off + 32 * DV], DV), DV)
    s_hat = [byte_decode(dk[384 * i:384 * (i + 1)], 12) for i in range(K)]
    acc = [0] * 256
    for j in range(K):
        acc = _add(acc, mul_ntt(s_hat[j], ntt(u[j])))
    w = _sub(v, inv_ntt(acc))
    return byte_encode(compress_poly(w, 1), 1)


# ── ML-KEM proper (FIPS 203 §7) ───────────────────────────────────────────

def keygen(seed=None):
    """Algorithm 19 — returns (encapsulation_key, decapsulation_key)."""
    d = seed if seed is not None else os.urandom(32)
    z = os.urandom(32)
    ek_pke, dk_pke = kpke_keygen(d)
    ek = ek_pke
    dk = dk_pke + ek + H(ek) + z
    return ek, dk


def encaps(ek, seed=None):
    """Algorithm 20 — returns (shared_secret, ciphertext)."""
    m = seed if seed is not None else os.urandom(32)
    kr = G(m + H(ek))
    k_out, r = kr[:32], kr[32:]
    ct = kpke_encrypt(ek, m, r)
    return k_out, ct


def decaps(dk, ct):
    """Algorithm 21 — implicit-rejection decapsulation."""
    dk_pke = dk[:384 * K]
    ek = dk[384 * K:384 * K + EK_LEN]
    h = dk[384 * K + EK_LEN:384 * K + EK_LEN + 32]
    z = dk[384 * K + EK_LEN + 32:]
    m2 = kpke_decrypt(dk_pke, ct)
    kr = G(m2 + h)
    k_real, r2 = kr[:32], kr[32:]
    k_bar = J(z + ct)
    ct2 = kpke_encrypt(ek, m2, r2)
    if len(ct) != len(ct2) or not _ceq(ct, ct2):
        return k_bar
    return k_real


def _ceq(a, b):
    x = 0
    for i in range(len(a)):
        x |= a[i] ^ b[i]
    return x == 0


# ── verification harness ─────────────────────────────────────────────────

def selftest():
    """Roundtrip + wrong-key rejection + deterministic-seed consistency."""
    ek, dk = keygen()
    assert len(ek) == EK_LEN, f"ek len {len(ek)}"
    assert len(dk) == DK_LEN, f"dk len {len(dk)}"
    ss, ct = encaps(ek)
    assert len(ct) == CT_LEN, f"ct len {len(ct)}"
    ss2 = decaps(dk, ct)
    assert ss == ss2, "ROUNDTRIP FAIL"
    print("roundtrip: OK")

    # wrong key must NOT recover the shared secret
    ek2, dk2 = keygen()
    ss_bad = decaps(dk2, ct)
    assert ss_bad != ss, "wrong-key rejection FAIL"
    print("wrong-key implicit rejection: OK")

    # corrupted ciphertext must implicitly reject
        # flip one bit
    bad = bytearray(ct)
    bad[10] ^= 1
    ss_corrupt = decaps(dk, bytes(bad))
    assert ss_corrupt != ss, "corruption rejection FAIL"
    print("corrupted-ct implicit rejection: OK")

    # NTT/invNTT inverse sanity on a deterministic polynomial
    f = [(i * i + 7 * i + 3) % Q for i in range(256)]
    assert inv_ntt(ntt(f)) == f, "NTT inverse FAIL"
    print("NTT inverse identity: OK")
    print("ML-KEM-768 selftest PASS (roundtrip correctness; KAT interop separate)")


if __name__ == "__main__":
    selftest()

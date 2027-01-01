//! jc-share — sealed bundle exchange for ceremonies (Phase 2, sovereign
//! ceremony transfer plan).
//!
//! Server: content-addressed blob relay — stores ONLY ciphertext keyed by
//! sha256, one-time fetch tokens, TTL sweeper, append-only access log.
//!   jc-share serve --dir blobs --bind 127.0.0.1:8088 [--put-token T] \
//!                  [--access-log access.log]
//!
//! Client:
//!   jc-share seal   --to <ed25519-pubhex> --in <file> --out <file.sealed>
//!   jc-share unseal --seed <hex|@file>    --in <file.sealed> --out <file>
//!   jc-share publish --relay <base-url> --file <blob> [--ttl-secs N] \
//!                  [--downloads N] [--put-token T]
//!   jc-share fetch <url> --out <file> [--unseal --seed <hex|@file>]
//!
//! Seal format is EncField JSON — the same x25519-xchacha20poly1305-v1
//! envelope as generate-testnet-keys dealing-priv files. `seal` uses the
//! "junoclaw-share-v1" key domain; `unseal` tries share then dealing
//! domains so it can open both.

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::Digest;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEME: &str = "x25519-xchacha20poly1305-v1";
const SCHEME_V2: &str = "x25519-mlkem768-xchacha20poly1305-v2";
const SCHEME_V3: &str = "x25519-mceliece6688128f-xchacha20poly1305-v3";
const SCHEME_V4: &str = "x25519-mlkem768-mceliece6688128f-xchacha20poly1305-v4";
const DOMAIN_SHARE: &[u8] = b"junoclaw-share-v1";
const DOMAIN_DEALING: &[u8] = b"junoclaw-dealing-v1";
const DOMAIN_KEM_SEED: &[u8] = b"junoclaw-kem-v1";
const DOMAIN_MCE_SEED: &[u8] = b"junoclaw-mce-v1";

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(sha2::Sha256::digest(b))
}

// ---------------------------------------------------------------- seal ----

#[derive(Clone, Serialize, Deserialize)]
struct EncField {
    scheme: String,
    ephem_hex: String,
    nonce_hex: String,
    ct_hex: String,
    #[serde(default)]
    kem_ct_hex: Option<String>,
}

// Deterministic RNG seeded from SHA-256 — used ONLY for reproducing a
// recipient's ML-KEM keypair from their seed (keygen is the one place a
// deterministic stream is correct). Never used for ephemeral randomness.
struct SeedRng {
    state: [u8; 32],
    ctr: u64,
    buf: [u8; 32],
    pos: usize,
}

impl SeedRng {
    fn new(state: [u8; 32]) -> Self {
        SeedRng { state, ctr: 0, buf: [0u8; 32], pos: 32 }
    }
    fn next_block(&mut self) {
        self.buf = sha2::Sha256::new()
            .chain_update(self.state)
            .chain_update(self.ctr.to_le_bytes())
            .finalize()
            .into();
        self.ctr += 1;
        self.pos = 0;
    }
}

impl rand::RngCore for SeedRng {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }
    fn next_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for b in dest.iter_mut() {
            if self.pos == 32 {
                self.next_block();
            }
            *b = self.buf[self.pos];
            self.pos += 1;
        }
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

impl rand::CryptoRng for SeedRng {}

fn kem_keys_from_seed(
    seed: &[u8],
) -> (
    ml_kem::kem::DecapsulationKey<ml_kem::MlKem768Params>,
    ml_kem::kem::EncapsulationKey<ml_kem::MlKem768Params>,
) {
    use ml_kem::KemCore;
    let state: [u8; 32] = sha2::Sha256::new()
        .chain_update(DOMAIN_KEM_SEED)
        .chain_update(seed)
        .finalize()
        .into();
    ml_kem::MlKem768::generate(&mut SeedRng::new(state))
}

fn x25519_scalar_from_ed_seed(seed: &[u8]) -> [u8; 32] {
    let h = sha2::Sha512::digest(seed);
    let mut s = [0u8; 32];
    s.copy_from_slice(&h[..32]);
    s[0] &= 248;
    s[31] &= 127;
    s[31] |= 64;
    s
}

fn x25519_pub_from_ed_pub(ed: &[u8]) -> [u8; 32] {
    use curve25519_dalek_ng::edwards::CompressedEdwardsY;
    let point = CompressedEdwardsY(ed.try_into().expect("ed pubkey must be 32 bytes"))
        .decompress()
        .expect("recipient ed25519 pubkey is not on the curve");
    point.to_montgomery().0
}

fn aead_key(domain: &[u8], shared: &[u8; 32]) -> [u8; 32] {
    let mut k = [0u8; 32];
    k.copy_from_slice(
        &sha2::Sha256::new().chain_update(domain).chain_update(shared).finalize(),
    );
    k
}

// v2: key = sha256(domain || x25519_shared || mlkem_shared) — recovering the
// plaintext requires breaking BOTH KEMs. A harvest-now/decrypt-later attacker
// with a quantum machine still cannot open the envelope.
fn aead_key_v2(domain: &[u8], x_shared: &[u8; 32], kem_shared: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 32];
    k.copy_from_slice(
        &sha2::Sha256::new()
            .chain_update(domain)
            .chain_update(x_shared)
            .chain_update(kem_shared)
            .finalize(),
    );
    k
}

// v3: identical combiner shape, Classic McEliece shared secret in the KEM
// slot. Same security argument with a 1978 pedigree in the PQ position.
fn aead_key_v3(domain: &[u8], x_shared: &[u8; 32], mce_shared: &[u8]) -> [u8; 32] {
    aead_key_v2(domain, x_shared, mce_shared)
}

// v4: the triple hybrid — x25519 + mlkem768 + mceliece6688128f in one
// combiner. Rationale (2027-01-01, Taj's challenge accepted): x25519
// contributes zero against a quantum adversary, so x25519+mceliece is
// only as strong as mceliece alone in the PQ regime. Two INDEPENDENT PQ
// families (lattice + codes) give redundancy against cryptanalytic
// surprise — SIDH-2022 is the proof a PQ family can collapse overnight.
// mceliece dominates every cost, so the third component is nearly free.
fn aead_key_v4(
    domain: &[u8],
    x_shared: &[u8; 32],
    mlkem_shared: &[u8],
    mce_shared: &[u8],
) -> [u8; 32] {
    let mut k = [0u8; 32];
    k.copy_from_slice(
        &sha2::Sha256::new()
            .chain_update(domain)
            .chain_update(x_shared)
            .chain_update(mlkem_shared)
            .chain_update(mce_shared)
            .finalize(),
    );
    k
}

// v3 recipient keys: derived deterministically from the operator seed, same
// doctrine as v2 — no new key material enters the ceremony inventory.
// Determinism proven in mce-kat day-4 (identical fingerprints across
// processes); wire-format interop vs the reference C implementation proven
// in day-3. classic-mceliece-rust needs a large stack for keygen — callers
// run inside the big-stack thread spawned in main.
fn mce_keys_from_seed(
    seed: &[u8],
) -> (
    classic_mceliece_rust::PublicKey<'static>,
    classic_mceliece_rust::SecretKey<'static>,
) {
    // keygen needs a huge stack (mceliece6688128f control matrices) — always
    // run it on a dedicated big-stack thread so no caller can overflow.
    let seed = seed.to_vec();
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(move || {
            let state: [u8; 32] = sha2::Sha256::new()
                .chain_update(DOMAIN_MCE_SEED)
                .chain_update(&seed)
                .finalize()
                .into();
            let mut rng = SeedRng::new(state);
            classic_mceliece_rust::keypair_boxed(&mut rng)
        })
        .expect("spawn mce keygen thread")
        .join()
        .expect("mce keygen thread panicked")
}

fn seal_bytes(domain: &[u8], recipient_ed_hex: &str, plaintext: &[u8]) -> EncField {
    seal_inner(domain, recipient_ed_hex, None, None, plaintext)
}

fn seal_inner(
    domain: &[u8],
    recipient_ed_hex: &str,
    recipient_kem_hex: Option<&str>,
    recipient_mce_hex: Option<&str>,
    plaintext: &[u8],
) -> EncField {
    use chacha20poly1305::aead::{Aead, KeyInit};
    let ed = hex::decode(recipient_ed_hex).expect("bad recipient ed25519 hex");
    let recip = x25519_dalek::PublicKey::from(x25519_pub_from_ed_pub(&ed));
    let eph = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let shared = eph.diffie_hellman(&recip);

    // v4 takes precedence when BOTH lattice and code-based recipient keys
    // are given — the strongest envelope always wins. Then v3 over v2.
    if let (Some(kem_hex), Some(mce_hex)) = (recipient_kem_hex, recipient_mce_hex) {
        use ml_kem::kem::Encapsulate;
        use ml_kem::EncodedSizeUser;
        // lattice leg
        let ek_bytes = hex::decode(kem_hex).expect("bad recipient kem pub hex");
        let ek_arr: &ml_kem::Encoded<
            ml_kem::kem::EncapsulationKey<ml_kem::MlKem768Params>,
        > = ek_bytes
            .as_slice()
            .try_into()
            .expect("bad recipient kem pub length");
        let ek = ml_kem::kem::EncapsulationKey::<ml_kem::MlKem768Params>::from_bytes(ek_arr);
        let (mlkem_ct, mlkem_ss) = ek
            .encapsulate(&mut rand::rngs::OsRng)
            .expect("mlkem encapsulate failed");
        // code-based leg
        let pk_bytes = hex::decode(mce_hex.trim()).expect("bad recipient mce pub hex");
        let pk_box: Box<[u8; 1044992]> = pk_bytes
            .into_boxed_slice()
            .try_into()
            .expect("recipient mce pubkey must be 1044992 bytes (mceliece6688128f)");
        let pk = classic_mceliece_rust::PublicKey::from(pk_box);
        let (mce_ct, mce_ss) =
            classic_mceliece_rust::encapsulate_boxed(&pk, &mut rand::rngs::OsRng);

        let key = aead_key_v4(
            domain,
            shared.as_bytes(),
            mlkem_ss.as_slice(),
            mce_ss.as_array(),
        );
        let cipher =
            chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).expect("key length");
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let ct = cipher
            .encrypt(chacha20poly1305::XNonce::from_slice(&nonce), plaintext)
            .expect("aead encrypt");
        // kem_ct carries both ciphertexts concatenated: mlkem768 ct is
        // fixed 1088 bytes, mceliece6688128f ct is fixed 208 bytes —
        // unambiguous framing without separators.
        let mut both_ct = mlkem_ct.as_slice().to_vec();
        both_ct.extend_from_slice(mce_ct.as_array());
        return EncField {
            scheme: SCHEME_V4.to_string(),
            ephem_hex: hex::encode(x25519_dalek::PublicKey::from(&eph).to_bytes()),
            nonce_hex: hex::encode(nonce),
            ct_hex: hex::encode(ct),
            kem_ct_hex: Some(hex::encode(both_ct)),
        };
    }

    // v3 takes precedence when a McEliece recipient key is given — the
    // stronger envelope always wins over the lighter one.
    if let Some(mce_hex) = recipient_mce_hex {
        let pk_bytes = hex::decode(mce_hex.trim()).expect("bad recipient mce pub hex");
        let pk_box: Box<[u8; 1044992]> = pk_bytes
            .into_boxed_slice()
            .try_into()
            .expect("recipient mce pubkey must be 1044992 bytes (mceliece6688128f)");
        let pk = classic_mceliece_rust::PublicKey::from(pk_box);
        let (mce_ct, mce_ss) =
            classic_mceliece_rust::encapsulate_boxed(&pk, &mut rand::rngs::OsRng);
        let key = aead_key_v3(domain, shared.as_bytes(), mce_ss.as_array());
        let cipher =
            chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).expect("key length");
        let mut nonce = [0u8; 24];
        OsRng.fill_bytes(&mut nonce);
        let ct = cipher
            .encrypt(chacha20poly1305::XNonce::from_slice(&nonce), plaintext)
            .expect("aead encrypt");
        return EncField {
            scheme: SCHEME_V3.to_string(),
            ephem_hex: hex::encode(x25519_dalek::PublicKey::from(&eph).to_bytes()),
            nonce_hex: hex::encode(nonce),
            ct_hex: hex::encode(ct),
            kem_ct_hex: Some(hex::encode(mce_ct.as_array())),
        };
    }

    let (key, scheme, kem_ct_hex) = match recipient_kem_hex {
        Some(kem_hex) => {
            use ml_kem::kem::Encapsulate;
            use ml_kem::EncodedSizeUser;
            let ek_bytes = hex::decode(kem_hex).expect("bad recipient kem pub hex");
            let ek_arr: &ml_kem::Encoded<
                ml_kem::kem::EncapsulationKey<ml_kem::MlKem768Params>,
            > = ek_bytes
                .as_slice()
                .try_into()
                .expect("bad recipient kem pub length");
            let ek = ml_kem::kem::EncapsulationKey::<ml_kem::MlKem768Params>::from_bytes(ek_arr);
            let (kem_ct, kem_ss) = ek
                .encapsulate(&mut rand::rngs::OsRng)
                .expect("mlkem encapsulate failed");
            (
                aead_key_v2(domain, shared.as_bytes(), &kem_ss),
                SCHEME_V2,
                Some(hex::encode(kem_ct.as_slice())),
            )
        }
        None => (aead_key(domain, shared.as_bytes()), SCHEME, None),
    };

    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).expect("key length");
    let mut nonce = [0u8; 24];
    OsRng.fill_bytes(&mut nonce);
    let ct = cipher
        .encrypt(chacha20poly1305::XNonce::from_slice(&nonce), plaintext)
        .expect("aead encrypt");
    EncField {
        scheme: scheme.to_string(),
        ephem_hex: hex::encode(x25519_dalek::PublicKey::from(&eph).to_bytes()),
        nonce_hex: hex::encode(nonce),
        ct_hex: hex::encode(ct),
        kem_ct_hex,
    }
}

fn unseal_with(domain: &[u8], enc: &EncField, my_seed: &[u8]) -> Option<Vec<u8>> {
    use chacha20poly1305::aead::{Aead, KeyInit};
    let me = x25519_dalek::StaticSecret::from(x25519_scalar_from_ed_seed(my_seed));
    let eph_bytes: [u8; 32] = hex::decode(&enc.ephem_hex).ok()?.try_into().ok()?;
    let shared = me.diffie_hellman(&x25519_dalek::PublicKey::from(eph_bytes));

    let key = if enc.scheme == SCHEME_V4 {
        use ml_kem::kem::Decapsulate;
        let (dk, _ek) = kem_keys_from_seed(my_seed);
        let (_pk, sk) = mce_keys_from_seed(my_seed);
        let ct_bytes = hex::decode(enc.kem_ct_hex.as_deref()?).ok()?;
        // framing: mlkem768 ct 1088 bytes || mceliece6688128f ct 208 bytes
        if ct_bytes.len() != 1088 + 208 {
            return None;
        }
        let kem_ct: ml_kem::Ciphertext<ml_kem::MlKem768> =
            ct_bytes[..1088].try_into().ok()?;
        let mlkem_ss = dk.decapsulate(&kem_ct).ok()?;
        let mce_ct_arr: [u8; 208] = ct_bytes[1088..].try_into().ok()?;
        let mce_ct = classic_mceliece_rust::Ciphertext::from(mce_ct_arr);
        let mce_ss = classic_mceliece_rust::decapsulate_boxed(&mce_ct, &sk);
        aead_key_v4(domain, shared.as_bytes(), mlkem_ss.as_slice(), mce_ss.as_array())
    } else if enc.scheme == SCHEME_V3 {
        let (_pk, sk) = mce_keys_from_seed(my_seed);
        let ct_bytes = hex::decode(enc.kem_ct_hex.as_deref()?).ok()?;
        let ct_arr: [u8; 208] = ct_bytes.as_slice().try_into().ok()?;
        let mce_ct = classic_mceliece_rust::Ciphertext::from(ct_arr);
        let mce_ss = classic_mceliece_rust::decapsulate_boxed(&mce_ct, &sk);
        aead_key_v3(domain, shared.as_bytes(), mce_ss.as_array())
    } else if enc.scheme == SCHEME_V2 {
        use ml_kem::kem::Decapsulate;
        let (dk, _ek) = kem_keys_from_seed(my_seed);
        let ct_bytes = hex::decode(enc.kem_ct_hex.as_deref()?).ok()?;
        let kem_ct: ml_kem::Ciphertext<ml_kem::MlKem768> =
            ct_bytes.as_slice().try_into().ok()?;
        let kem_ss = dk.decapsulate(&kem_ct).ok()?;
        aead_key_v2(domain, shared.as_bytes(), &kem_ss)
    } else {
        aead_key(domain, shared.as_bytes())
    };

    let cipher = chacha20poly1305::XChaCha20Poly1305::new_from_slice(&key).ok()?;
    let nonce = hex::decode(&enc.nonce_hex).ok()?;
    let ct = hex::decode(&enc.ct_hex).ok()?;
    cipher
        .decrypt(chacha20poly1305::XNonce::from_slice(&nonce), ct.as_ref())
        .ok()
}

fn unseal_bytes(enc: &EncField, my_seed: &[u8]) -> Vec<u8> {
    assert!(
        enc.scheme == SCHEME
            || enc.scheme == SCHEME_V2
            || enc.scheme == SCHEME_V3
            || enc.scheme == SCHEME_V4,
        "unknown seal scheme"
    );
    unseal_with(DOMAIN_SHARE, enc, my_seed)
        .or_else(|| unseal_with(DOMAIN_DEALING, enc, my_seed))
        .expect("unseal failed — wrong seed, or file not addressed to this key")
}

// "--flag <hex>" inline, or "--flag @/path/to/file" for material too large
// for the command line (the 1 MB McEliece public key is exactly that).
fn load_hex_or_file(arg: &str) -> String {
    if let Some(path) = arg.strip_prefix('@') {
        String::from_utf8(std::fs::read(path).expect("hex file unreadable"))
            .expect("hex file not utf8")
            .trim()
            .to_string()
    } else {
        arg.trim().to_string()
    }
}

fn load_seed(arg: &str) -> Vec<u8> {
    // "--seed <64-hex>" or "--seed @/path/to/file" (file holds raw seed hex).
    let hex_str = if let Some(path) = arg.strip_prefix('@') {
        String::from_utf8(std::fs::read(path).expect("seed file unreadable"))
            .expect("seed file not utf8")
            .trim()
            .to_string()
    } else {
        arg.trim().to_string()
    };
    hex::decode(&hex_str).expect("seed must be 32-byte hex")
}

// ----------------------------------------------------------- key bundle ---
//
// Operator key-distribution format v1. The operator seed derives three
// public identities: ed25519 (signing, the root identity), ML-KEM-768 and
// Classic McEliece 6688128f (the two KEM recipients). The McEliece key is
// 1,044,992 bytes -- far too large to eyeball or paste -- so the bundle
// makes the ed25519 key the authentication root: it signs both KEM keys,
// and verification of a bundle reduces to one signature check plus a
// fingerprint readout over a second channel. An unsigned or tampered
// bundle must never be sealed to: key substitution is the one attack
// that matters here.

const BUNDLE_FORMAT: &str = "junoclaw-keybundle-v1";
const DOMAIN_BUNDLE: &[u8] = b"junoclaw-keybundle-v1";

#[derive(Serialize, Deserialize)]
struct KeyBundle {
    format: String,
    operator: String,
    created_unix: u64,
    ed25519_pub_hex: String,
    mlkem768_pub_hex: String,
    mceliece6688128f_pub_hex: String,
    signature_hex: String,
}

// Canonical signed message: domain separator, then length-prefixed
// operator string, creation time, and the raw key bytes. Length-prefixing
// makes the encoding unambiguous regardless of field content.
fn bundle_message(operator: &str, created: u64, ed: &[u8], kem: &[u8], mce: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(32 + operator.len() + mce.len() + 4096);
    m.extend_from_slice(DOMAIN_BUNDLE);
    m.extend_from_slice(&(operator.len() as u32).to_le_bytes());
    m.extend_from_slice(operator.as_bytes());
    m.extend_from_slice(&created.to_le_bytes());
    m.extend_from_slice(&(ed.len() as u32).to_le_bytes());
    m.extend_from_slice(ed);
    m.extend_from_slice(&(kem.len() as u32).to_le_bytes());
    m.extend_from_slice(kem);
    m.extend_from_slice(&(mce.len() as u32).to_le_bytes());
    m.extend_from_slice(mce);
    m
}

fn ed_signing_key_from_seed(seed: &[u8]) -> ed25519_dalek::SigningKey {
    let arr: [u8; 32] = seed.try_into().expect("seed must be 32 bytes");
    ed25519_dalek::SigningKey::from_bytes(&arr)
}

fn bundle_create(seed: &[u8], operator: &str) -> KeyBundle {
    use ed25519_dalek::Signer;
    use ml_kem::EncodedSizeUser;
    let sk = ed_signing_key_from_seed(seed);
    let ed_pub = sk.verifying_key().to_bytes().to_vec();
    let (_dk, ek) = kem_keys_from_seed(seed);
    let kem_pub = ek.as_bytes().to_vec();
    let (mce_pk, _mce_sk) = mce_keys_from_seed(seed);
    let mce_pub = mce_pk.as_array().to_vec();
    let created = unix_now();
    let msg = bundle_message(operator, created, &ed_pub, &kem_pub, &mce_pub);
    let sig = sk.sign(&msg);
    KeyBundle {
        format: BUNDLE_FORMAT.to_string(),
        operator: operator.to_string(),
        created_unix: created,
        ed25519_pub_hex: hex::encode(&ed_pub),
        mlkem768_pub_hex: hex::encode(&kem_pub),
        mceliece6688128f_pub_hex: hex::encode(&mce_pub),
        signature_hex: hex::encode(sig.to_bytes()),
    }
}

// Pure bundle authentication -- returns the decoded (ed, kem, mce) key
// bytes or a reason string. Kept separate from process exit so tests can
// exercise the failure paths.
fn bundle_verify(b: &KeyBundle) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>), String> {
    if b.format != BUNDLE_FORMAT {
        return Err(format!("format '{}' is not {BUNDLE_FORMAT}", b.format));
    }
    let ed = hex::decode(&b.ed25519_pub_hex).map_err(|e| format!("bad ed25519 hex: {e}"))?;
    let kem = hex::decode(&b.mlkem768_pub_hex).map_err(|e| format!("bad mlkem hex: {e}"))?;
    let mce =
        hex::decode(&b.mceliece6688128f_pub_hex).map_err(|e| format!("bad mceliece hex: {e}"))?;
    if ed.len() != 32 {
        return Err(format!("ed25519 key is {} bytes, expected 32", ed.len()));
    }
    if mce.len() != 1044992 {
        return Err(format!("mceliece key is {} bytes, expected 1044992", mce.len()));
    }
    let sig_bytes = hex::decode(&b.signature_hex).map_err(|e| format!("bad signature hex: {e}"))?;
    let sig_arr: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| "signature must be 64 bytes".to_string())?;
    let ed_arr: [u8; 32] = ed.as_slice().try_into().map_err(|_| "ed len".to_string())?;
    let vk = ed25519_dalek::VerifyingKey::from_bytes(&ed_arr)
        .map_err(|e| format!("bad ed25519 pubkey: {e}"))?;
    let msg = bundle_message(&b.operator, b.created_unix, &ed, &kem, &mce);
    use ed25519_dalek::Verifier;
    vk.verify(&msg, &ed25519_dalek::Signature::from_bytes(&sig_arr))
        .map_err(|_| "signature INVALID -- do not use this key material".to_string())?;
    Ok((ed, kem, mce))
}

// Parse and authenticate a bundle from disk. Any deviation is fatal,
// because sealing to an unauthenticated key is the one attack this format
// exists to prevent.
fn bundle_load_verified(path: &str) -> (KeyBundle, Vec<u8>, Vec<u8>, Vec<u8>) {
    let raw = std::fs::read_to_string(path).expect("bundle file unreadable");
    let b: KeyBundle = serde_json::from_str(&raw).expect("bundle file is not valid JSON");
    match bundle_verify(&b) {
        Ok((ed, kem, mce)) => (b, ed, kem, mce),
        Err(e) => {
            eprintln!("FATAL: bundle rejected: {e}");
            std::process::exit(1);
        }
    }
}

// --------------------------------------------------------------- server ---

#[derive(Serialize, Deserialize)]
struct Meta {
    expires: u64,
    token_sha: String,
    max_downloads: u32,
    downloads: u32,
}

struct Srv {
    dir: PathBuf,
    put_token: Option<String>,
    access_log: PathBuf,
    max_blob: usize,
    max_ttl: u64,
    default_ttl: u64,
    default_downloads: u32,
}

impl Srv {
    fn blob_path(&self, hash: &str) -> PathBuf {
        self.dir.join(format!("{hash}.blob"))
    }
    fn meta_path(&self, hash: &str) -> PathBuf {
        self.dir.join(format!("{hash}.meta"))
    }
    fn log(&self, op: &str, hash: &str, result: &str) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.access_log)
        {
            let _ = writeln!(f, "{} {op} {hash} {result}", unix_now());
        }
    }
    fn sweep(&self) -> usize {
        let mut swept = 0;
        let now = unix_now();
        if let Ok(rd) = self.dir.read_dir() {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().map_or(true, |x| x != "meta") {
                    continue;
                }
                if let Ok(m) = std::fs::read_to_string(&p)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Meta>(&s).ok())
                    .ok_or(())
                    .map_err(|_| ())
                {
                    if m.expires <= now {
                        let stem = p.with_extension("blob");
                        let _ = std::fs::remove_file(&stem);
                        let _ = std::fs::remove_file(&p);
                        swept += 1;
                    }
                }
            }
        }
        swept
    }
}

async fn put_blob(
    axum::extract::State(srv): axum::extract::State<Arc<Srv>>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, String) {
    use axum::http::StatusCode as S;
    if let Some(tok) = &srv.put_token {
        let ok = headers
            .get("x-put-token")
            .and_then(|v| v.to_str().ok())
            .map_or(false, |v| v == tok);
        if !ok {
            return (S::UNAUTHORIZED, "bad put token".into());
        }
    }
    if body.len() > srv.max_blob {
        srv.log("put", "-", "rejected: too large");
        return (S::PAYLOAD_TOO_LARGE, "blob too large".into());
    }
    let ttl = headers
        .get("x-ttl-secs")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(srv.default_ttl)
        .min(srv.max_ttl);
    let max_dl = headers
        .get("x-downloads")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(srv.default_downloads)
        .max(1);
    let hash = sha256_hex(&body);
    let mut tok_bytes = [0u8; 32];
    OsRng.fill_bytes(&mut tok_bytes);
    let token = hex::encode(tok_bytes);
    let meta = Meta {
        expires: unix_now() + ttl,
        token_sha: sha256_hex(token.as_bytes()),
        max_downloads: max_dl,
        downloads: 0,
    };
    if std::fs::write(srv.blob_path(&hash), &body).is_err()
        || std::fs::write(
            srv.meta_path(&hash),
            serde_json::to_string(&meta).unwrap(),
        )
        .is_err()
    {
        srv.log("put", &hash, "failed: io");
        return (S::INTERNAL_SERVER_ERROR, "store failed".into());
    }
    srv.log("put", &hash, "stored");
    (
        S::OK,
        serde_json::json!({"sha256": hash, "token": token, "expires": meta.expires})
            .to_string(),
    )
}

async fn get_blob(
    axum::extract::State(srv): axum::extract::State<Arc<Srv>>,
    axum::extract::Path(hash): axum::extract::Path<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> (axum::http::StatusCode, axum::body::Bytes) {
    use axum::http::StatusCode as S;
    let bad = |code: S, msg: &str| (code, axum::body::Bytes::from(msg.to_string()));
    if !hash.chars().all(|c| c.is_ascii_hexdigit()) || hash.len() != 64 {
        return bad(S::BAD_REQUEST, "bad hash");
    }
    let meta_raw = match std::fs::read_to_string(srv.meta_path(&hash)) {
        Ok(s) => s,
        Err(_) => {
            srv.log("get", &hash, "miss");
            return bad(S::NOT_FOUND, "no such blob");
        }
    };
    let mut meta: Meta = match serde_json::from_str(&meta_raw) {
        Ok(m) => m,
        Err(_) => return bad(S::INTERNAL_SERVER_ERROR, "corrupt meta"),
    };
    if meta.expires <= unix_now() {
        let _ = std::fs::remove_file(srv.blob_path(&hash));
        let _ = std::fs::remove_file(srv.meta_path(&hash));
        srv.log("get", &hash, "expired");
        return bad(S::GONE, "expired");
    }
    let token = q.get("t").cloned().unwrap_or_default();
    if sha256_hex(token.as_bytes()) != meta.token_sha {
        srv.log("get", &hash, "bad token");
        return bad(S::FORBIDDEN, "bad token");
    }
    let body = match std::fs::read(srv.blob_path(&hash)) {
        Ok(b) => b,
        Err(_) => return bad(S::NOT_FOUND, "blob missing"),
    };
    meta.downloads += 1;
    if meta.downloads >= meta.max_downloads {
        // One-time redemption: first successful download consumes the link.
        let _ = std::fs::remove_file(srv.blob_path(&hash));
        let _ = std::fs::remove_file(srv.meta_path(&hash));
        srv.log("get", &hash, "redeemed+deleted");
    } else {
        let _ = std::fs::write(srv.meta_path(&hash), serde_json::to_string(&meta).unwrap());
        srv.log("get", &hash, "served");
    }
    (S::OK, axum::body::Bytes::from(body))
}

// ----------------------------------------------------------------- main ---

fn take(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

fn usage() -> ! {
    eprintln!(r#"jc-share - sealed blob exchange
serve      --dir <dir> --bind <addr> [--put-token T] [--access-log f]
seal       --bundle <keybundle.json> --in <f> --out <f>  (preferred, authenticated)
seal       --to <ed25519-pubhex> --in <f> --out <f> [--kem-to <hex>] [--mce-to <hex|@file>]
unseal     --seed <hex|@file> --in <f> --out <f>
key-bundle --seed <hex|@file> --out <f> [--operator name]  (signed distribution bundle)
key-verify --in <keybundle.json>   (verify signature, print fingerprints)
kem-keygen --seed <hex|@file>   (prints your ML-KEM-768 pubkey for the roster)
mce-keygen --seed <hex|@file>   (prints raw McEliece pubkey - prefer key-bundle)
ed-pub     --seed <hex|@file>   (prints your ed25519 pubkey)
publish    --relay <url> --file <f> [--ttl-secs N] [--downloads N] [--put-token T]
fetch      <url> --out <f> [--unseal --seed <hex|@file>]

seal with --bundle produces the v4 triple-hybrid envelope
(x25519+mlkem768+mceliece6688128f - two independent post-quantum
families in one KDF). mce-only keys fall back to v3, kem-only to
v2. Raw key flags carry no authentication - a substituted key means
the attacker reads everything. Use key-bundle/key-verify."#);
    std::process::exit(2);
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let rest = &args[2.min(args.len())..];
    match cmd {
        "serve" => {
            let dir = PathBuf::from(take(rest, "--dir").unwrap_or_else(|| "blobs".into()));
            std::fs::create_dir_all(&dir).expect("cannot create blob dir");
            let bind: SocketAddr = take(rest, "--bind")
                .unwrap_or_else(|| "127.0.0.1:8088".into())
                .parse()
                .expect("bad --bind");
            let srv = Arc::new(Srv {
                dir,
                put_token: take(rest, "--put-token"),
                access_log: PathBuf::from(
                    take(rest, "--access-log").unwrap_or_else(|| "access.log".into()),
                ),
                max_blob: take(rest, "--max-blob")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(256 * 1024 * 1024),
                max_ttl: take(rest, "--max-ttl")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(7 * 86400),
                default_ttl: take(rest, "--default-ttl")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(86400),
                default_downloads: take(rest, "--default-downloads")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1),
            });
            let sweeper = srv.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    let n = sweeper.sweep();
                    if n > 0 {
                        sweeper.log("sweep", "-", &format!("{n} expired"));
                    }
                }
            });
            let app = axum::Router::new()
                .route("/blob", axum::routing::put(put_blob))
                .route("/blob/:hash", axum::routing::get(get_blob))
                .with_state(srv);
            eprintln!("jc-share serving on {bind}");
            let listener = tokio::net::TcpListener::bind(bind).await.expect("bind");
            axum::serve(listener, app).await.expect("serve");
        }
        "seal" => {
            // --bundle is the authenticated path: the recipient's keys arrive
            // signed by their own ed25519 identity and are verified before
            // use. Raw --to/--kem-to/--mce-to flags remain for compatibility
            // but carry no authentication -- prefer the bundle always.
            let (to, kem_to, mce_to) = if let Some(bundle_path) = take(rest, "--bundle") {
                let (b, ed, kem, mce) = bundle_load_verified(&bundle_path);
                eprintln!(
                    "bundle verified: operator '{}' ed25519 {}… mce-sha256 {}",
                    b.operator,
                    &b.ed25519_pub_hex[..16],
                    sha256_hex(&mce)
                );
                (
                    hex::encode(&ed),
                    Some(hex::encode(&kem)),
                    Some(hex::encode(&mce)),
                )
            } else {
                (
                    take(rest, "--to").expect("--to or --bundle required"),
                    take(rest, "--kem-to"),
                    take(rest, "--mce-to").map(|v| load_hex_or_file(&v)),
                )
            };
            let inp = take(rest, "--in").expect("--in required");
            let out = take(rest, "--out").expect("--out required");
            let pt = std::fs::read(&inp).expect("cannot read --in");
            let enc = seal_inner(DOMAIN_SHARE, &to, kem_to.as_deref(), mce_to.as_deref(), &pt);
            std::fs::write(&out, serde_json::to_string_pretty(&enc).unwrap()).unwrap();
            println!(
                "sealed {} -> {} ({} bytes, {})",
                inp,
                out,
                pt.len(),
                enc.scheme
            );
        }
        "kem-keygen" => {
            use ml_kem::EncodedSizeUser;
            let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
            let (_dk, ek) = kem_keys_from_seed(&seed);
            println!("{}", hex::encode(ek.as_bytes()));
        }
        "mce-keygen" => {
            let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
            let (pk, _sk) = mce_keys_from_seed(&seed);
            println!("{}", hex::encode(pk.as_array()));
        }
        "key-bundle" => {
            let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
            let operator = take(rest, "--operator").unwrap_or_else(|| "unnamed".into());
            let out = take(rest, "--out").expect("--out required");
            let b = bundle_create(&seed, &operator);
            std::fs::write(&out, serde_json::to_string_pretty(&b).unwrap()).unwrap();
            println!("key bundle written -> {out}");
            println!("  operator        {operator}");
            println!("  ed25519 pub     {}", b.ed25519_pub_hex);
            println!(
                "  mlkem768 sha256  {}",
                sha256_hex(&hex::decode(&b.mlkem768_pub_hex).unwrap())
            );
            println!(
                "  mceliece sha256  {}",
                sha256_hex(&hex::decode(&b.mceliece6688128f_pub_hex).unwrap())
            );
            eprintln!(
                "distribute {out} to the ceremony coordinator; confirm the two \
                 fingerprints above out-of-band before anyone seals to them"
            );
        }
        "key-verify" => {
            let inp = take(rest, "--in").expect("--in required");
            let (b, _ed, kem, mce) = bundle_load_verified(&inp);
            println!("bundle VALID");
            println!("  format          {}", b.format);
            println!("  operator        {}", b.operator);
            println!("  created_unix    {}", b.created_unix);
            println!("  ed25519 pub     {}", b.ed25519_pub_hex);
            println!("  mlkem768 sha256  {}", sha256_hex(&kem));
            println!("  mceliece sha256  {}", sha256_hex(&mce));
        }
        "ed-pub" => {
            use curve25519_dalek_ng::scalar::Scalar;
            let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
            let s = Scalar::from_bytes_mod_order(x25519_scalar_from_ed_seed(&seed));
            let ed_pub = (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
                .compress()
                .0;
            println!("{}", hex::encode(ed_pub));
        }
        "unseal" => {
            let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
            let inp = take(rest, "--in").expect("--in required");
            let out = take(rest, "--out").expect("--out required");
            let enc: EncField =
                serde_json::from_str(&std::fs::read_to_string(&inp).expect("cannot read --in"))
                    .expect("--in is not a sealed file");
            let pt = unseal_bytes(&enc, &seed);
            std::fs::write(&out, &pt).unwrap();
            println!("unsealed {} -> {} ({} bytes)", inp, out, pt.len());
        }
        "publish" => {
            let relay = take(rest, "--relay").expect("--relay required");
            let file = take(rest, "--file").expect("--file required");
            let body = std::fs::read(&file).expect("cannot read --file");
            let client = reqwest::Client::new();
            let mut req = client.put(format!("{}/blob", relay.trim_end_matches('/')));
            if let Some(t) = take(rest, "--put-token") {
                req = req.header("x-put-token", t);
            }
            if let Some(t) = take(rest, "--ttl-secs") {
                req = req.header("x-ttl-secs", t);
            }
            if let Some(d) = take(rest, "--downloads") {
                req = req.header("x-downloads", d);
            }
            let resp: serde_json::Value = serde_json::from_str(
                &req.body(body)
                    .send()
                    .await
                    .expect("publish failed")
                    .text()
                    .await
                    .expect("bad relay response"),
            )
            .expect("relay response is not JSON");
            let hash = resp["sha256"].as_str().unwrap();
            let token = resp["token"].as_str().unwrap();
            println!("sha256 {hash}");
            println!(
                "link   {}/blob/{}?t={}",
                relay.trim_end_matches('/'),
                hash,
                token
            );
        }
        "fetch" => {
            let url = rest.first().filter(|a| !a.starts_with("--")).expect("url required").clone();
            let hash = url
                .split("/blob/")
                .nth(1)
                .and_then(|s| s.split('?').next())
                .expect("url must contain /blob/<sha256>");
            let resp = reqwest::get(&url).await.expect("fetch failed");
            let status = resp.status();
            let body = resp.bytes().await.expect("body");
            if !status.is_success() {
                eprintln!("fetch failed: HTTP {} — {}", status, String::from_utf8_lossy(&body));
                std::process::exit(1);
            }
            if sha256_hex(&body) != hash {
                eprintln!("FATAL: fetched bytes do not match address hash {hash}");
                std::process::exit(1);
            }
            if rest.iter().any(|a| a == "--unseal") {
                let seed = load_seed(&take(rest, "--seed").expect("--seed required"));
                let enc: EncField = serde_json::from_slice(&body).expect("blob is not sealed");
                let pt = unseal_bytes(&enc, &seed);
                let out = take(rest, "--out").expect("--out required");
                std::fs::write(&out, &pt).unwrap();
                println!("fetched+unsealed -> {} ({} bytes)", out, pt.len());
            } else {
                let out = take(rest, "--out").expect("--out required");
                std::fs::write(&out, &body).unwrap();
                println!("fetched -> {} ({} bytes, sha256 verified)", out, body.len());
            }
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seal_unseal_roundtrip_share_domain() {
        // ed25519 pub = clamped_scalar * B in Edwards form; the clamped
        // scalar is exactly what x25519_scalar_from_ed_seed returns
        // (SHA-512(seed)[..32], clamped).
        use curve25519_dalek_ng::scalar::Scalar;
        let mut seed = [7u8; 32];
        seed[0] ^= 0x42;
        let s = Scalar::from_bytes_mod_order(x25519_scalar_from_ed_seed(&seed));
        let ed_pub = (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
            .compress()
            .0;
        let pt = b"hello share";
        let enc = seal_bytes(DOMAIN_SHARE, &hex::encode(ed_pub), pt);
        let back = unseal_bytes(&enc, &seed);
        assert_eq!(back, pt);
    }

    #[test]
    fn unseal_falls_back_to_dealing_domain() {
        let seed = [9u8; 32];
        let s = curve25519_dalek_ng::scalar::Scalar::from_bytes_mod_order(
            x25519_scalar_from_ed_seed(&seed),
        );
        let ed_pub = (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
            .compress()
            .0;
        let enc = seal_bytes(DOMAIN_DEALING, &hex::encode(ed_pub), b"dealing blob");
        let back = unseal_bytes(&enc, &seed);
        assert_eq!(back, b"dealing blob");
    }

    #[test]
    fn seal_v2_hybrid_roundtrip() {
        use curve25519_dalek_ng::scalar::Scalar;
        use ml_kem::EncodedSizeUser;
        let seed = [11u8; 32];
        let s = Scalar::from_bytes_mod_order(x25519_scalar_from_ed_seed(&seed));
        let ed_pub = (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
            .compress()
            .0;
        let (_dk, ek) = kem_keys_from_seed(&seed);
        let kem_pub = hex::encode(ek.as_bytes());
        let pt = b"dealing-priv for idx3";
        let enc = seal_inner(
            DOMAIN_DEALING,
            &hex::encode(ed_pub),
            Some(&kem_pub),
            None,
            pt,
        );
        assert_eq!(enc.scheme, SCHEME_V2);
        assert!(enc.kem_ct_hex.is_some());
        let back = unseal_bytes(&enc, &seed);
        assert_eq!(back, pt);
        // wrong seed must fail (different kem dk AND different x25519 scalar)
        assert!(std::panic::catch_unwind(|| unseal_bytes(&enc, &[12u8; 32])).is_err());
    }

    #[test]
    fn kem_keygen_is_deterministic() {
        use ml_kem::EncodedSizeUser;
        let seed = [5u8; 32];
        let (_d1, e1) = kem_keys_from_seed(&seed);
        let (_d2, e2) = kem_keys_from_seed(&seed);
        assert_eq!(e1.as_bytes(), e2.as_bytes());
    }

    #[test]
    fn unseal_wrong_seed_fails() {
        let seed = [1u8; 32];
        let s = curve25519_dalek_ng::scalar::Scalar::from_bytes_mod_order(
            x25519_scalar_from_ed_seed(&seed),
        );
        let ed_pub = (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
            .compress()
            .0;
        let enc = seal_bytes(DOMAIN_SHARE, &hex::encode(ed_pub), b"secret");
        let other_seed = [2u8; 32];
        assert!(std::panic::catch_unwind(|| unseal_bytes(&enc, &other_seed)).is_err());
    }

    // The bundle's ed25519 identity MUST equal what `ed-pub` prints -- the
    // legacy derivation through curve25519-dalek-ng -- or existing ceremony
    // inventories would silently diverge from bundle identities.
    #[test]
    fn keybundle_ed_pub_matches_legacy_derivation() {
        use curve25519_dalek_ng::scalar::Scalar;
        let seed = [13u8; 32];
        let legacy = {
            let s = Scalar::from_bytes_mod_order(x25519_scalar_from_ed_seed(&seed));
            (&s * &curve25519_dalek_ng::constants::ED25519_BASEPOINT_TABLE)
                .compress()
                .0
        };
        let dalek = ed_signing_key_from_seed(&seed).verifying_key().to_bytes();
        assert_eq!(legacy, dalek);
    }

    #[test]
    fn keybundle_verify_roundtrip() {
        let seed = [21u8; 32];
        let b = bundle_create(&seed, "idx-test");
        assert_eq!(b.format, BUNDLE_FORMAT);
        let (ed, kem, mce) = bundle_verify(&b).expect("fresh bundle must verify");
        assert_eq!(ed.len(), 32);
        assert_eq!(kem.len(), 1184);
        assert_eq!(mce.len(), 1044992);
    }

    #[test]
    fn keybundle_tampered_mce_key_fails() {
        let seed = [22u8; 32];
        let mut b = bundle_create(&seed, "idx-test");
        // flip one hex character well inside the mceliece key
        let pos = 1000;
        let orig = b.mceliece6688128f_pub_hex.as_bytes()[pos] as char;
        let replacement = if orig == 'a' { 'b' } else { 'a' };
        b.mceliece6688128f_pub_hex
            .replace_range(pos..pos + 1, &replacement.to_string());
        assert!(bundle_verify(&b).is_err());
    }

    #[test]
    fn keybundle_tampered_operator_fails() {
        let seed = [23u8; 32];
        let mut b = bundle_create(&seed, "idx-test");
        b.operator = "idx-test-evil".to_string();
        assert!(bundle_verify(&b).is_err());
    }

    #[test]
    fn keybundle_swapped_ed_identity_fails() {
        // attacker splices victim's KEM keys onto their own ed25519 identity
        let victim = bundle_create(&[24u8; 32], "victim");
        let mut evil = bundle_create(&[25u8; 32], "victim");
        evil.mlkem768_pub_hex = victim.mlkem768_pub_hex.clone();
        evil.mceliece6688128f_pub_hex = victim.mceliece6688128f_pub_hex.clone();
        assert!(bundle_verify(&evil).is_err());
    }

    #[test]
    fn seal_with_bundle_keys_roundtrips_v4() {
        // operator bundles carry BOTH PQ public keys — strongest-wins means
        // the bundle path now produces the v4 triple hybrid automatically.
        let seed = [26u8; 32];
        let b = bundle_create(&seed, "idx-test");
        let (_ed, _kem, _mce) = bundle_verify(&b).expect("verify");
        let pt = b"dealing-priv for the bundle recipient";
        let enc = seal_inner(
            DOMAIN_SHARE,
            &b.ed25519_pub_hex,
            Some(&b.mlkem768_pub_hex),
            Some(&b.mceliece6688128f_pub_hex),
            pt,
        );
        assert_eq!(enc.scheme, SCHEME_V4);
        let back = unseal_bytes(&enc, &seed);
        assert_eq!(back, pt);
    }

    #[test]
    fn seal_v4_mce_only_still_yields_v3() {
        // backwards-compat reachability: mce WITHOUT kem must still produce
        // the v3 envelope, not v4 — old operator tooling that only knows
        // v3 keeps working until the fleet upgrades.
        let seed = [27u8; 32];
        let b = bundle_create(&seed, "idx-test");
        let pt = b"legacy v3 dealing";
        let enc = seal_inner(
            DOMAIN_SHARE,
            &b.ed25519_pub_hex,
            None,
            Some(&b.mceliece6688128f_pub_hex),
            pt,
        );
        assert_eq!(enc.scheme, SCHEME_V3);
        let back = unseal_bytes(&enc, &seed);
        assert_eq!(back, pt);
    }

    #[test]
    fn seal_v4_wrong_seed_fails() {
        let seed = [28u8; 32];
        let b = bundle_create(&seed, "idx-test");
        let enc = seal_inner(
            DOMAIN_SHARE,
            &b.ed25519_pub_hex,
            Some(&b.mlkem768_pub_hex),
            Some(&b.mceliece6688128f_pub_hex),
            b"triple-hybrid secret",
        );
        assert_eq!(enc.scheme, SCHEME_V4);
        // wrong seed: all three legs (x25519 scalar, mlkem dk, mce sk) differ
        assert!(std::panic::catch_unwind(|| unseal_bytes(&enc, &[29u8; 32])).is_err());
    }

    #[test]
    fn seal_v4_tampered_ciphertext_fails() {
        let seed = [30u8; 32];
        let b = bundle_create(&seed, "idx-test");
        let enc = seal_inner(
            DOMAIN_SHARE,
            &b.ed25519_pub_hex,
            Some(&b.mlkem768_pub_hex),
            Some(&b.mceliece6688128f_pub_hex),
            b"triple-hybrid secret",
        );
        // corrupt one byte of the AEAD ciphertext — implicit rejection in
        // both KEMs means even a valid-looking decapsulation cannot open it
        let mut bad = enc.clone();
        let mut ct = hex::decode(&bad.ct_hex).unwrap();
        ct[0] ^= 1;
        bad.ct_hex = hex::encode(ct);
        assert!(std::panic::catch_unwind(|| unseal_bytes(&bad, &seed)).is_err());
    }

    #[test]
    fn seal_v4_truncated_kem_ct_rejected() {
        let seed = [31u8; 32];
        let b = bundle_create(&seed, "idx-test");
        let enc = seal_inner(
            DOMAIN_SHARE,
            &b.ed25519_pub_hex,
            Some(&b.mlkem768_pub_hex),
            Some(&b.mceliece6688128f_pub_hex),
            b"triple-hybrid secret",
        );
        // the combined ct must be exactly 1088+208 bytes — truncation or
        // extension must fail framing before any decapsulation happens
        let full = hex::decode(enc.kem_ct_hex.as_deref().unwrap()).unwrap();
        assert_eq!(full.len(), 1088 + 208);
        let mut short = enc.clone();
        short.kem_ct_hex = Some(hex::encode(&full[..full.len() - 1]));
        assert!(std::panic::catch_unwind(|| unseal_bytes(&short, &seed)).is_err());
        let mut long = enc;
        let mut extended = full.clone();
        extended.push(0);
        long.kem_ct_hex = Some(hex::encode(extended));
        assert!(std::panic::catch_unwind(|| unseal_bytes(&long, &seed)).is_err());
    }
}

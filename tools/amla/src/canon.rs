//! Canonical encoding + hashing primitives.
//!
//! Byte-compatible with the Python evidence layer's conventions:
//! `canon(obj)` = JSON with sorted keys and compact separators; sha256 hex;
//! pair-chained Merkle root (duplicate last on odd); ed25519 RFC 8032 sigs.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Canonical JSON bytes: sorted object keys (BTreeMap-backed Value maps),
/// compact separators, no trailing newline, and Python's `ensure_ascii`
/// escaping — every non-ASCII codepoint emitted as \uXXXX (surrogate pairs
/// for astral characters), exactly like Python's `json.dumps`.
pub fn canon(value: &Value) -> Vec<u8> {
    let mut s = String::new();
    write_canon(&mut s, value);
    s.into_bytes()
}

fn write_canon(out: &mut String, v: &Value) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_json_string(out, s),
        Value::Array(a) => {
            out.push('[');
            for (i, item) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canon(out, item);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(out, k);
                out.push(':');
                write_canon(out, val);
            }
            out.push('}');
        }
    }
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x80 => out.push(c),
            c => {
                let cp = c as u32;
                if cp > 0xFFFF {
                    let v = cp - 0x10000;
                    let hi = 0xD800 + (v >> 10);
                    let lo = 0xDC00 + (v & 0x3FF);
                    out.push_str(&format!("\\u{hi:04x}\\u{lo:04x}"));
                } else {
                    out.push_str(&format!("\\u{cp:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// Read a text file the way Python's `Path.read_text()` does on Windows:
/// universal newlines (CRLF and lone CR become LF). Required so raw-file
/// hashes match the Python evidence layer byte-for-byte.
pub fn read_text_normalized(path: &std::path::Path) -> std::io::Result<String> {
    let raw = std::fs::read_to_string(path)?;
    Ok(raw.replace("\r\n", "\n").replace('\r', "\n"))
}

pub fn canon_sha256(value: &Value) -> String {
    sha256_hex(&canon(value))
}

/// Pair-chained Merkle root over hex leaves (duplicate last on odd level).
pub fn merkle_root(leaves: &[String]) -> String {
    if leaves.is_empty() {
        return sha256_hex(b"");
    }
    let mut level: Vec<Vec<u8>> = leaves
        .iter()
        .map(|h| hex::decode(h).expect("hex leaf"))
        .collect();
    while level.len() > 1 {
        if level.len() % 2 == 1 {
            level.push(level.last().unwrap().clone());
        }
        level = level
            .chunks(2)
            .map(|pair| {
                let mut h = Sha256::new();
                h.update(&pair[0]);
                h.update(&pair[1]);
                h.finalize().to_vec()
            })
            .collect();
    }
    hex::encode(&level[0])
}

/// Merkle inclusion proof for `leaves[index]` (sibling hashes bottom-up).
pub fn merkle_proof(leaves: &[String], index: usize) -> Vec<String> {
    let mut level: Vec<Vec<u8>> = leaves
        .iter()
        .map(|h| hex::decode(h).expect("hex leaf"))
        .collect();
    let mut proof = Vec::new();
    let mut i = index;
    while level.len() > 1 {
        if level.len() % 2 == 1 {
            level.push(level.last().unwrap().clone());
        }
        proof.push(hex::encode(&level[i ^ 1]));
        level = level
            .chunks(2)
            .map(|pair| {
                let mut h = Sha256::new();
                h.update(&pair[0]);
                h.update(&pair[1]);
                h.finalize().to_vec()
            })
            .collect();
        i /= 2;
    }
    proof
}

pub fn load_signing_key(path: &str) -> anyhow::Result<SigningKey> {
    let raw = std::fs::read_to_string(path)?;
    let bytes = hex::decode(raw.trim())?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("signing key must be 32 bytes"))?;
    Ok(SigningKey::from_bytes(&key))
}

pub fn pubkey_hex(key: &SigningKey) -> String {
    hex::encode(key.verifying_key().to_bytes())
}

pub fn sign_hex(key: &SigningKey, msg: &[u8]) -> String {
    let sig: Signature = key.sign(msg);
    hex::encode(sig.to_bytes())
}

pub fn verify_hex(pubkey_hex: &str, msg: &[u8], sig_hex: &str) -> bool {
    let Ok(pk_bytes) = hex::decode(pubkey_hex) else {
        return false;
    };
    let Ok(pk_arr) = <[u8; 32]>::try_from(pk_bytes.as_slice()) else {
        return false;
    };
    let Ok(pk) = VerifyingKey::from_bytes(&pk_arr) else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    let Ok(sig_arr) = <[u8; 64]>::try_from(sig_bytes.as_slice()) else {
        return false;
    };
    pk.verify(msg, &Signature::from_bytes(&sig_arr)).is_ok()
}

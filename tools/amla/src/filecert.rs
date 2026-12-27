//! File signatures used by the evidence-backup harness.
//!
//! The signed object is intentionally small: the file digest, the signing
//! public key and the Ed25519 signature over that digest. Restore verification
//! must supply the trusted public key independently; the embedded key is only
//! a consistency check and is never a trust root.

use crate::canon::{pubkey_hex, sha256_hex, sign_hex, verify_hex};
use anyhow::{anyhow, Result};
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};

pub const FILECERT_ALGORITHM: &str = "ed25519-over-sha256-digest";

pub fn signature_for_bytes(bytes: &[u8], key: &SigningKey) -> Value {
    let digest_hex = sha256_hex(bytes);
    let digest = hex::decode(&digest_hex).expect("sha256 hex");
    json!({
        "algorithm": FILECERT_ALGORITHM,
        "file_sha256": digest_hex,
        "public_key": pubkey_hex(key),
        "signature": sign_hex(key, &digest),
    })
}

pub fn verify_bytes(bytes: &[u8], cert: &Value, trusted_pubkey: &str) -> Result<()> {
    if cert["algorithm"].as_str() != Some(FILECERT_ALGORITHM) {
        return Err(anyhow!("unsupported file-signature algorithm"));
    }
    let embedded_pubkey = cert["public_key"]
        .as_str()
        .ok_or_else(|| anyhow!("file signature has no public_key"))?;
    if embedded_pubkey != trusted_pubkey {
        return Err(anyhow!(
            "signature public key does not match the independently supplied trusted key"
        ));
    }
    let digest_hex = sha256_hex(bytes);
    if cert["file_sha256"].as_str() != Some(digest_hex.as_str()) {
        return Err(anyhow!("file digest does not match signed digest"));
    }
    let digest = hex::decode(&digest_hex)?;
    let sig = cert["signature"]
        .as_str()
        .ok_or_else(|| anyhow!("file signature has no signature field"))?;
    if !verify_hex(trusted_pubkey, &digest, sig) {
        return Err(anyhow!("Ed25519 signature verification failed"));
    }
    Ok(())
}

pub fn write_file_signature(path: &str, key: &SigningKey, out: &str) -> Result<Value> {
    let bytes = std::fs::read(path)?;
    let cert = signature_for_bytes(&bytes, key);
    std::fs::write(out, format!("{}\n", serde_json::to_string_pretty(&cert)?))?;
    Ok(cert)
}

pub fn verify_file_signature(path: &str, sig_path: &str, trusted_pubkey: &str) -> Result<()> {
    let bytes = std::fs::read(path)?;
    let cert: Value = serde_json::from_str(&std::fs::read_to_string(sig_path)?)?;
    verify_bytes(&bytes, &cert, trusted_pubkey)
}

pub fn pubkey_from_key_path(path: &str) -> Result<String> {
    let key = crate::canon::load_signing_key(path)?;
    Ok(pubkey_hex(&key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    #[test]
    fn signed_bytes_verify_with_trusted_key() {
        let key = test_key();
        let cert = signature_for_bytes(b"manifest", &key);
        verify_bytes(b"manifest", &cert, &pubkey_hex(&key)).unwrap();
    }

    #[test]
    fn tampered_bytes_fail_digest_check() {
        let key = test_key();
        let cert = signature_for_bytes(b"manifest", &key);
        assert!(verify_bytes(b"tampered", &cert, &pubkey_hex(&key)).is_err());
    }

    #[test]
    fn wrong_trusted_key_fails_even_with_valid_embedded_key() {
        let key = test_key();
        let other = SigningKey::from_bytes(&[8u8; 32]);
        let cert = signature_for_bytes(b"manifest", &key);
        assert!(verify_bytes(b"manifest", &cert, &pubkey_hex(&other)).is_err());
    }
}

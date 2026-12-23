//! Alexandria (formerly Moultbook) integration: Memory C posts its learning
//! artifacts to the Alexandria knowledge-commons contract as 32-byte
//! commitments with a citation graph — the persistent, citable layer of the
//! recursive learning story. This module only EMITS the contract messages;
//! submission is via bls-relayer jc-execute on JunoClaw g1.

use crate::canon::sha256_hex;
use anyhow::{bail, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde_json::{json, Value};
use std::path::Path;

/// The Post message for one alert bundle: commitment = the bundle's Merkle
/// root, content_type tags the artifact kind, refs = citation entry ids.
pub fn post_msg_for_bundle(bundle: &Value, content_type: &str, refs: Vec<String>) -> Result<Value> {
    let root_hex = bundle["merkle_root"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("bundle missing merkle_root"))?;
    let root_bytes = hex::decode(root_hex)?;
    if root_bytes.len() != 32 {
        bail!("merkle_root must be 32 bytes");
    }
    Ok(json!({
        "post": {
            "commitment": B64.encode(&root_bytes),
            "content_type": content_type,
            "size_bytes": bundle.to_string().len() as u64,
            "attestation_ref": null,
            "visibility": "public",
            "refs": refs,
        }
    }))
}

/// The Post message for an evidence pack: commitment = the pack hash.
pub fn post_msg_for_pack(pack: &Value, content_type: &str, refs: Vec<String>) -> Result<Value> {
    let hash_hex = pack["pack_hash"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("pack missing pack_hash"))?;
    let bytes = hex::decode(hash_hex)?;
    if bytes.len() != 32 {
        bail!("pack_hash must be 32 bytes");
    }
    Ok(json!({
        "post": {
            "commitment": B64.encode(&bytes),
            "content_type": content_type,
            "size_bytes": pack.to_string().len() as u64,
            "attestation_ref": null,
            "visibility": "public",
            "refs": refs,
        }
    }))
}

/// Deterministic local preview of the entry id the contract will assign:
/// "moult:" + sha256(commitment || author || posted_at_nanos). The actual id
/// depends on the chain timestamp, so this helper exists only to explain
/// the addressing scheme, never to predict ids.
pub fn entry_id_scheme_note() -> &'static str {
    "entry id = 'moult:' + sha256(commitment || author || posted_at_nanos) — \
     assigned by the contract at post time; refs cite those ids"
}

pub fn read_bundle(path: &Path) -> Result<Value> {
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

/// Exec hint for the operator (printed, never executed here).
pub fn exec_hint(contract: &str, msg: &Value) -> String {
    format!(
        "bls-relayer jc-execute --layer-grpc <g1-endpoint> --contract {contract} \
         --msg '{}' --funds 0ujclaw\n\
         # then query: bls-relayer jc-query --contract {contract} \
         --msg '{{\"get_entry\":{{\"id\":\"<moult entry id>\"}}}}'",
        msg.to_string().replace('\'', "'\\''")
    )
}

/// Content types used by AMLA artifacts.
pub const CT_ALERT: &str = "amla.alert.v1";
pub const CT_PACK: &str = "amla.evidence-pack.v1";
pub const CT_RECALIBRATION: &str = "amla.recalibration.v1";
pub const CT_CORPUS_VERSION: &str = "amla.corpus-version.v1";
pub const CT_RESPONSE: &str = "amla.clinician-response.v1";

/// Commitment for a clinician response / recalibration / corpus version
/// record (any object with response_id or version_root): the record's own
/// committed hash, cited to the alert bundle entry it refers to.
pub fn post_msg_for_record(
    record: &Value,
    hash_field: &str,
    content_type: &str,
    refs: Vec<String>,
) -> Result<Value> {
    let hash_hex = record[hash_field]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("record missing {hash_field}"))?;
    let bytes = hex::decode(hash_hex)?;
    if bytes.len() != 32 {
        bail!("{hash_field} must be 32 bytes");
    }
    Ok(json!({
        "post": {
            "commitment": B64.encode(&bytes),
            "content_type": content_type,
            "size_bytes": record.to_string().len() as u64,
            "attestation_ref": null,
            "visibility": "public",
            "refs": refs,
        }
    }))
}

/// sha256 of the message (for dedupe/logging; not part of the wire format).
pub fn msg_sha256(msg: &Value) -> String {
    sha256_hex(msg.to_string().as_bytes())
}

//! Self-contained evidence bundles: (finality record + Merkle path) for one
//! storage key. A third party holding only the public committee material can
//! re-verify a bundle offline with `jc-light verify-bundle` — the same
//! discipline as the December benchmark artifacts.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::client::Pool;
use crate::merkle::{compute_root, leaf_hash};
use crate::verify::{payload_height, payload_state_root, Verifier};

#[derive(Debug, Serialize, Deserialize)]
pub struct EvidenceBundle {
    pub chain_id: String,
    /// Height whose post-state contains the proven key/value.
    pub state_height: u64,
    /// Finality record height: its payload carries the state_height root
    /// (app-hash semantics), so record_height == state_height + 1.
    pub record_height: u64,
    pub key_hex: String,
    pub value_hex: String,
    pub leaf_index: u64,
    /// Sibling hashes bottom-up; null = promotion level.
    pub siblings: Vec<Option<String>>,
    pub proposal_bytes_hex: String,
    pub certificate_bytes_hex: String,
    pub payload_bytes_hex: String,
}

impl EvidenceBundle {
    pub fn verify(&self, verifier: &Verifier, chain_id: &str) -> Result<()> {
        if self.chain_id != chain_id {
            bail!("bundle chain_id {} != configured {chain_id}", self.chain_id);
        }
        if self.record_height != self.state_height + 1 {
            bail!("record_height must equal state_height + 1");
        }
        let proposal = hex::decode(&self.proposal_bytes_hex)?;
        let certificate = hex::decode(&self.certificate_bytes_hex)?;
        let payload = hex::decode(&self.payload_bytes_hex)?;
        let key = hex::decode(&self.key_hex)?;
        let value = hex::decode(&self.value_hex)?;

        if payload_height(&payload)? != self.record_height {
            bail!("payload height does not match record_height");
        }
        verifier
            .verify(&proposal, &certificate, &payload)
            .context("finality record does not verify against the committee")?;

        let siblings = decode_siblings(&self.siblings)?;
        let computed = compute_root(leaf_hash(&key, &value), self.leaf_index, &siblings);
        let expected = payload_state_root(&payload)?;
        if computed != expected {
            bail!(
                "Merkle path does not bind the key/value to the certified state root \
                 (computed {}, expected {})",
                hex::encode(computed),
                hex::encode(expected)
            );
        }
        Ok(())
    }
}

fn decode_siblings(sibs: &[Option<String>]) -> Result<Vec<Option<[u8; 32]>>> {
    sibs.iter()
        .map(|s| match s {
            None => Ok(None),
            Some(h) => {
                let bytes = hex::decode(h)?;
                if bytes.len() != 32 {
                    bail!("sibling hash must be 32 bytes");
                }
                let mut out = [0u8; 32];
                out.copy_from_slice(&bytes);
                Ok(Some(out))
            }
        })
        .collect()
}

pub async fn build_bundle(pool: &Pool, chain_id: &str, key: Vec<u8>) -> Result<EvidenceBundle> {
    let proof = pool.proof(key.clone()).await?;
    if proof.key != key {
        bail!("served proof echoes a different key");
    }
    let record = pool.block_at(proof.state_height + 1).await?;
    let siblings = proof
        .siblings
        .iter()
        .map(|s| {
            if s.is_empty() {
                None
            } else {
                Some(hex::encode(s))
            }
        })
        .collect();
    Ok(EvidenceBundle {
        chain_id: chain_id.to_string(),
        state_height: proof.state_height,
        record_height: proof.state_height + 1,
        key_hex: hex::encode(&proof.key),
        value_hex: hex::encode(&proof.value),
        leaf_index: proof.leaf_index,
        siblings,
        proposal_bytes_hex: hex::encode(&record.proposal_bytes),
        certificate_bytes_hex: hex::encode(&record.certificate_bytes),
        payload_bytes_hex: hex::encode(&record.payload_bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::{fabricate_payload, fabricate_record, test_committee};
    use crate::verify::build_verifier;

    /// A bundle over a single-leaf state tree: no siblings, so the state root
    /// IS the leaf hash of the proven key/value.
    fn honest_bundle() -> (EvidenceBundle, Verifier) {
        let (cfg, signers) = test_committee(1);
        let key = b"anchors/example".to_vec();
        let value = b"commitment".to_vec();
        let root = leaf_hash(&key, &value);
        let record_height = 42u64;
        let payload = fabricate_payload(record_height, root);
        let (proposal, certificate, payload) = fabricate_record(&signers, record_height, &payload);
        let bundle = EvidenceBundle {
            chain_id: "test-1".into(),
            state_height: record_height - 1,
            record_height,
            key_hex: hex::encode(&key),
            value_hex: hex::encode(&value),
            leaf_index: 0,
            siblings: vec![],
            proposal_bytes_hex: hex::encode(&proposal),
            certificate_bytes_hex: hex::encode(&certificate),
            payload_bytes_hex: hex::encode(&payload),
        };
        let verifier = build_verifier(&cfg).unwrap();
        (bundle, verifier)
    }

    #[test]
    fn honest_bundle_verifies() {
        let (bundle, verifier) = honest_bundle();
        bundle.verify(&verifier, "test-1").unwrap();
    }

    #[test]
    fn wrong_chain_id_is_rejected() {
        let (bundle, verifier) = honest_bundle();
        let err = bundle.verify(&verifier, "other-chain").unwrap_err();
        assert!(
            err.to_string().contains("chain_id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn record_height_must_be_state_height_plus_one() {
        let (mut bundle, verifier) = honest_bundle();
        bundle.state_height += 1;
        let err = bundle.verify(&verifier, "test-1").unwrap_err();
        assert!(
            err.to_string().contains("state_height + 1"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn wrong_value_breaks_the_merkle_binding() {
        let (mut bundle, verifier) = honest_bundle();
        bundle.value_hex = hex::encode(b"forged");
        let err = bundle.verify(&verifier, "test-1").unwrap_err();
        assert!(
            err.to_string().contains("Merkle path"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn broken_merkle_path_is_rejected() {
        let (mut bundle, verifier) = honest_bundle();
        // A spurious sibling level rehashes the leaf — the computed root no
        // longer reaches the certified state root.
        bundle.siblings = vec![Some(hex::encode([9u8; 32]))];
        let err = bundle.verify(&verifier, "test-1").unwrap_err();
        assert!(
            err.to_string().contains("Merkle path"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn swapped_certificate_is_rejected() {
        let (mut bundle, verifier) = honest_bundle();
        // Same payload shape, certified by a foreign committee.
        let (_, foreign) = test_committee(2);
        let root = leaf_hash(b"anchors/example", b"commitment");
        let payload = fabricate_payload(42, root);
        let (_, certificate, _) = fabricate_record(&foreign, 42, &payload);
        bundle.certificate_bytes_hex = hex::encode(certificate);
        let err = bundle.verify(&verifier, "test-1").unwrap_err();
        assert!(
            err.to_string().contains("does not verify"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn swapped_payload_is_rejected() {
        let (mut bundle, verifier) = honest_bundle();
        // A valid payload at the record height but committing to a DIFFERENT
        // state root: the proposal digest no longer matches.
        let payload = fabricate_payload(42, [0xEE; 32]);
        bundle.payload_bytes_hex = hex::encode(payload);
        assert!(bundle.verify(&verifier, "test-1").is_err());
    }

    #[test]
    fn bundle_verifies_offline_with_endpointless_config() {
        // The verify-bundle posture: a config carrying only trust material —
        // zero endpoints — must validate and verify a bundle without any
        // network access.
        let (bundle, _) = honest_bundle();
        let (committee_cfg, _) = test_committee(1);
        let cfg = crate::config::Config {
            chain_id: "test-1".into(),
            endpoints: vec![],
            min_endpoint_agree: 1,
            poll_interval_ms: 2000,
            start_height: 0,
            journal_dir: "jc-light-data".into(),
            committees: vec![committee_cfg],
            committee: None,
        };
        cfg.validate().unwrap();
        assert!(cfg.validate_network().is_err());
        let verifiers = crate::verify::build_verifiers(&cfg).unwrap();
        let verifier = crate::verify::verifier_at(&verifiers, bundle.record_height).unwrap();
        bundle.verify(verifier, &cfg.chain_id).unwrap();
    }
}

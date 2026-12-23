//! Construction of the verifier-only hybrid consensus scheme from public
//! ceremony material, and the single verification entry point.
//!
//! This mirrors slay3rd's state-sync verifier path exactly
//! (app/slay3rd/src/main.rs): `BlsScheme::verifier` + `HybridScheme::new`
//! with `mayo_seed = None` — a scheme that cannot sign but verifies both
//! halves of every certificate. The heavy lifting is shared code, not a
//! reimplementation: `slay3rd::finality::verify_finality` is the same
//! function the node and the IBC client semantics are built against.

use anyhow::{bail, Context, Result};
use commonware_codec::{extensions::DecodeExt, Read};
use commonware_consensus::simplex::scheme::bls12381_threshold::standard::Scheme as BlsScheme;
use commonware_cryptography::bls12381::primitives::sharing::{ModeVersion, Sharing};
use commonware_cryptography::bls12381::primitives::variant::MinSig;
use commonware_cryptography::ed25519;
use commonware_utils::ordered::Set;
use slay3rd::hybrid_scheme::HybridScheme;
use std::collections::BTreeMap;

/// slay3rd's consensus namespace (app/slay3rd/src/main.rs). Part of the trust
/// root: certificates for a different namespace fail verification.
pub const NAMESPACE: &[u8] = b"slay3r-consensus-v1";

pub enum Verifier {
    Hybrid(HybridScheme),
    Classical(BlsScheme<ed25519::PublicKey, MinSig>),
}

impl Verifier {
    pub fn verify(&self, proposal: &[u8], certificate: &[u8], payload: &[u8]) -> Result<()> {
        match self {
            Verifier::Hybrid(s) => {
                slay3rd::finality::verify_finality(s, proposal, certificate, payload)
                    .map_err(|e| anyhow::anyhow!(e))
            }
            Verifier::Classical(s) => {
                slay3rd::finality::verify_finality(s, proposal, certificate, payload)
                    .map_err(|e| anyhow::anyhow!(e))
            }
        }
    }
}

pub fn build_verifier(cfg: &crate::config::CommitteeConfig) -> Result<Verifier> {
    // slay3rd sorts (ed25519, mayo) PAIRS so the MAYO identity table stays
    // aligned with the binary-sorted participant set (main.rs, PQ_PROTOCOL_AUTH
    // §3). The config lists both keys of a pair at the same index; order of
    // the pairs themselves is free — we sort here, exactly like the node.
    let mut pairs = Vec::with_capacity(cfg.participants_ed25519_hex.len());
    let hybrid_mode = !cfg.mayo_public_keys_hex.is_empty();
    for (i, k) in cfg.participants_ed25519_hex.iter().enumerate() {
        let bytes = hex::decode(k).context("participant key hex decode")?;
        let pk = ed25519::PublicKey::decode(bytes::Bytes::from(bytes))
            .map_err(|e| anyhow::anyhow!("participant Ed25519 decode: {e}"))?;
        let mayo = if hybrid_mode {
            hex::decode(&cfg.mayo_public_keys_hex[i]).context("MAYO public key hex decode")?
        } else {
            Vec::new()
        };
        pairs.push((pk, mayo));
    }
    pairs.sort_by(|a, b| {
        let a: &[u8] = a.0.as_ref();
        let b: &[u8] = b.0.as_ref();
        a.cmp(b)
    });
    let keys: Vec<ed25519::PublicKey> = pairs.iter().map(|(pk, _)| pk.clone()).collect();
    let participants =
        Set::try_from(keys.as_slice()).map_err(|e| anyhow::anyhow!("participant set: {e}"))?;
    let n = participants.len() as u32;

    let sharing_bytes = hex::decode(&cfg.sharing_hex).context("sharing_hex decode")?;
    let sharing = Sharing::<MinSig>::read_cfg(
        &mut &sharing_bytes[..],
        &(std::num::NonZeroU32::new(n).unwrap(), ModeVersion::v0()),
    )
    .map_err(|e| anyhow::anyhow!("sharing polynomial decode (participant count {n}): {e}"))?;
    let bls = BlsScheme::verifier(NAMESPACE, participants, sharing);

    if !hybrid_mode {
        return Ok(Verifier::Classical(bls));
    }
    let mayo_pks: Vec<Vec<u8>> = pairs.into_iter().map(|(_, m)| m).collect();
    let hybrid = HybridScheme::new(
        bls,
        NAMESPACE,
        mayo_pks,
        None,
        cfg.threshold_required as usize,
    )
    .context("hybrid scheme construction failed (MAYO table/quorum mismatch)")?;
    Ok(Verifier::Hybrid(hybrid))
}

/// One verifier per committee generation, keyed by activation height.
pub fn build_verifiers(cfg: &crate::config::Config) -> Result<BTreeMap<u64, Verifier>> {
    let mut out = BTreeMap::new();
    for gen in cfg.generations() {
        let verifier = build_verifier(gen).with_context(|| {
            format!(
                "committee generation activated at {}",
                gen.activation_height
            )
        })?;
        out.insert(gen.activation_height, verifier);
    }
    Ok(out)
}

/// The verifier governing `height`: the generation with the greatest
/// activation_height <= height. Absence is fatal config evidence — the
/// trust root does not cover the chain history being followed.
pub fn verifier_at(verifiers: &BTreeMap<u64, Verifier>, height: u64) -> Result<&Verifier> {
    verifiers
        .range(..=height)
        .next_back()
        .map(|(_, v)| v)
        .ok_or_else(|| {
            anyhow::anyhow!("no committee generation activated at or before height {height}")
        })
}

/// Full consistency + certificate check of one served finality record.
/// A failure here is loud fatal evidence, never a skip.
pub fn check_record(
    verifier: &Verifier,
    height: u64,
    rec: &layer_proto::layer::lightclient::v1::QueryBlockResponse,
) -> Result<()> {
    if rec.height != height {
        bail!("served record height {} != requested {height}", rec.height);
    }
    let payload_h = payload_height(&rec.payload_bytes)?;
    if payload_h != height {
        bail!("payload height {payload_h} != record height {height}");
    }
    verifier.verify(
        &rec.proposal_bytes,
        &rec.certificate_bytes,
        &rec.payload_bytes,
    )?;
    Ok(())
}

/// Decode the height and state root from a served payload. The state root is
/// the trailing 32 bytes of the bincode payload (last field), the same
/// shortcut the 08-wasm contract uses; the full decode via slay3rd's
/// BlockPayload gives us the height for consistency checks.
pub fn payload_height(payload: &[u8]) -> Result<u64> {
    let bp = slay3rd::block::BlockPayload::from_bytes(payload).context("BlockPayload decode")?;
    Ok(bp.height)
}

pub fn payload_state_root(payload: &[u8]) -> Result<[u8; 32]> {
    if payload.len() < 32 {
        bail!("payload too short to carry a state root");
    }
    let mut root = [0u8; 32];
    root.copy_from_slice(&payload[payload.len() - 32..]);
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::testkit::{fabricate_payload, fabricate_record, test_committee, Bls};
    use layer_proto::layer::lightclient::v1::QueryBlockResponse;

    /// A served record as the lightclient `Block` endpoint would return it:
    /// payload height == record height, consensus view == height (>= 1).
    fn serve(set: &[Bls], height: u64, state_root: [u8; 32]) -> QueryBlockResponse {
        let payload = fabricate_payload(height, state_root);
        let (proposal, certificate, payload) = fabricate_record(set, height, &payload);
        QueryBlockResponse {
            height,
            timestamp_nanos: 0,
            proposal_bytes: proposal,
            certificate_bytes: certificate,
            payload_bytes: payload,
        }
    }

    #[test]
    fn honest_record_verifies() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let rec = serve(&signers, 7, [0xAA; 32]);
        check_record(&verifier, 7, &rec).unwrap();
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let mut rec = serve(&signers, 7, [0xAA; 32]);
        // A DIFFERENT valid payload at the same height: decodes fine, but the
        // proposal digest no longer matches — the digest binding is what
        // catches this, not a decode failure.
        rec.payload_bytes = fabricate_payload(7, [0xBB; 32]);
        assert!(check_record(&verifier, 7, &rec).is_err());
    }

    #[test]
    fn wrong_proposal_bytes_are_rejected() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let mut rec = serve(&signers, 7, [0xAA; 32]);
        // A proposal over the SAME payload but at a different consensus view:
        // the digest binding still holds, so the rejection must come from the
        // certificate not covering these exact proposal bytes.
        let (other_proposal, _, _) = fabricate_record(&signers, 8, &rec.payload_bytes);
        rec.proposal_bytes = other_proposal;
        let err = check_record(&verifier, 7, &rec).unwrap_err();
        assert!(
            err.to_string().contains("does not verify"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn foreign_committee_certificate_is_rejected() {
        let (cfg, _) = test_committee(1);
        let (_, foreign) = test_committee(2);
        let verifier = build_verifier(&cfg).unwrap();
        // Honest bytes, but certified by a different validator set entirely.
        let rec = serve(&foreign, 7, [0xAA; 32]);
        let err = check_record(&verifier, 7, &rec).unwrap_err();
        assert!(
            err.to_string().contains("does not verify"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn malformed_certificate_is_rejected() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let mut rec = serve(&signers, 7, [0xAA; 32]);
        rec.certificate_bytes = vec![0u8; 7];
        let err = check_record(&verifier, 7, &rec).unwrap_err();
        assert!(
            err.to_string().contains("certificate decode failed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn record_height_mismatch_is_rejected() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let rec = serve(&signers, 7, [0xAA; 32]);
        // Endpoint serves height 7 when asked for height 8.
        assert!(check_record(&verifier, 8, &rec).is_err());
    }

    #[test]
    fn payload_height_mismatch_is_rejected() {
        let (cfg, signers) = test_committee(1);
        let verifier = build_verifier(&cfg).unwrap();
        let mut rec = serve(&signers, 7, [0xAA; 32]);
        // Claim the record is height 8 while the payload says 7: caught
        // before certificate verification even runs.
        rec.height = 8;
        let err = check_record(&verifier, 8, &rec).unwrap_err();
        assert!(
            err.to_string().contains("payload height"),
            "unexpected error: {err}"
        );
    }

    fn two_generations() -> (Config, Vec<Bls>, Vec<Bls>) {
        let (gen_a, signers_a) = test_committee(1);
        let (mut gen_b, signers_b) = test_committee(2);
        gen_b.activation_height = 100;
        let cfg = Config {
            chain_id: "test-1".into(),
            endpoints: vec![],
            min_endpoint_agree: 1,
            poll_interval_ms: 2000,
            start_height: 0,
            journal_dir: "jc-light-data".into(),
            committees: vec![gen_a, gen_b],
            committee: None,
        };
        (cfg, signers_a, signers_b)
    }

    #[test]
    fn generation_routing_selects_by_activation_height() {
        let (cfg, signers_a, signers_b) = two_generations();
        let verifiers = build_verifiers(&cfg).unwrap();
        assert_eq!(verifiers.len(), 2);

        // Pre-activation: generation A governs; its record verifies.
        let rec_a = serve(&signers_a, 99, [0xAA; 32]);
        check_record(verifier_at(&verifiers, 99).unwrap(), 99, &rec_a).unwrap();
        // A generation-B record at the same height must NOT verify — the
        // incoming committee cannot finalize early.
        let rec_b_early = serve(&signers_b, 99, [0xAA; 32]);
        assert!(check_record(verifier_at(&verifiers, 99).unwrap(), 99, &rec_b_early).is_err());

        // At the activation height exactly, generation B governs.
        let rec_b = serve(&signers_b, 100, [0xAA; 32]);
        check_record(verifier_at(&verifiers, 100).unwrap(), 100, &rec_b).unwrap();
        // The old generation's certificates are dead from activation on.
        let rec_a_late = serve(&signers_a, 100, [0xAA; 32]);
        assert!(check_record(verifier_at(&verifiers, 100).unwrap(), 100, &rec_a_late).is_err());

        // Post-activation heights keep routing to generation B.
        let rec_b_late = serve(&signers_b, 150, [0xAA; 32]);
        check_record(verifier_at(&verifiers, 150).unwrap(), 150, &rec_b_late).unwrap();
    }

    #[test]
    fn height_before_any_activation_is_fatal() {
        let (cfg, _, _) = two_generations();
        let mut verifiers = build_verifiers(&cfg).unwrap();
        verifiers.remove(&0);
        let err = match verifier_at(&verifiers, 50) {
            Ok(_) => panic!("expected missing-generation error"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("no committee generation"),
            "unexpected error: {err}"
        );
    }
}

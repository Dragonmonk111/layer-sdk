//! semverify.rs — Tier 3: attested semantic entailment, the attestation contract.
//!
//! A model's verdict is not authority — it is attested, committed, re-runnable
//! evidence. This module is the deterministic shell around the one irreducibly
//! non-deterministic component: the entailment model itself. The model call
//! happens OUTSIDE this module (an adapter binding whatever verifier model is
//! deployed); everything about the measurement is committed here:
//!
//!   - model artifact identity (weights hash / version-pinned identifier)
//!   - prompt instrument identity (template hash + version — the prompt is
//!     part of the measurement instrument, exactly like a lab assay protocol)
//!   - input hashes (claim, evidence spans, vocabulary version)
//!   - output verdict + citations, hash-chained to the inputs
//!
//! Agreement logic is deterministic and deliberately strict: v1 accepts only
//! UNANIMOUS verdicts across channels. Any dissent produces "disputed" and
//! routes to human review — majority-of-models is not truth, and pretending
//! otherwise would recreate exactly the unverifiable-confidence problem this
//! layer exists to solve. Machines disagreeing is when humans must look.

use serde_json::{json, Value};

use crate::canon::canon_sha256;

/// Semantic verdict vocabulary. `contradicted` exists here but not in the
/// lexical tier: entailment can detect affirmative contradiction, where
/// lexical containment can only detect absence.
pub const SEMANTIC_VERDICTS: &[&str] = &[
    "supported",
    "partial",
    "contradicted",
    "unbound",
    "disputed",
];

/// Construct one channel's attested output. All inputs are parameters — the
/// model call itself already happened elsewhere; this function only commits
/// its measurement honestly.
///
/// `input_commitments` must identify everything the verdict depended on:
/// claim hash, evidence-span hashes, vocabulary version. Constructed by the
/// caller; opaque to this function but committed into the chain.
pub fn attest_channel_output(
    channel_id: &str,
    model_artifact_sha256: &str,
    prompt_template_sha256: &str,
    prompt_version: &str,
    input_commitments: &Value,
    verdict: &str,
    citations: &[Value],
    computed_ts_ns: u64,
) -> Result<Value, String> {
    if !SEMANTIC_VERDICTS.contains(&verdict) {
        return Err(format!("unknown semantic verdict: {verdict}"));
    }
    let mut out = json!({
        "channel_id": channel_id,
        "instrument": {
            "model_artifact_sha256": model_artifact_sha256,
            "prompt_template_sha256": prompt_template_sha256,
            "prompt_version": prompt_version,
        },
        "input_commitments": input_commitments,
        "output": {
            "verdict": verdict,
            "citations": citations,
        },
        "computed_ts_ns": computed_ts_ns,
    });
    let h = canon_sha256(&out);
    out["output_sha256"] = json!(h);
    Ok(out)
}

/// Compute the committed multi-channel semantic verdict for one claim.
///
/// `channels` — attested outputs from attest_channel_output, one per
/// independent verifier channel. Agreement rule (v1): unanimous verdicts
/// only; any dissent -> "disputed" and the claim routes to human review.
pub fn compute_semantic_verdict(
    verdict_id: &str,
    claim_id: &str,
    encounter_key: &str,
    channels: &[Value],
    computed_ts_ns: u64,
) -> Result<Value, String> {
    if channels.is_empty() {
        return Err("semantic verdict requires at least one channel".into());
    }
    let mut verdicts: Vec<&str> = Vec::new();
    for ch in channels {
        let v = ch
            .pointer("/output/verdict")
            .and_then(Value::as_str)
            .ok_or("channel missing output verdict")?;
        verdicts.push(v);
    }
    let first = verdicts[0];
    let unanimous = verdicts.iter().all(|v| *v == first);
    let (final_verdict, agreeing, dissenting) = if unanimous {
        (
            first,
            channels
                .iter()
                .filter_map(|c| c.get("channel_id").and_then(Value::as_str))
                .collect::<Vec<_>>(),
            Vec::new(),
        )
    } else {
        let agreeing: Vec<&str> = channels
            .iter()
            .filter(|c| c.pointer("/output/verdict").and_then(Value::as_str) == Some(first))
            .filter_map(|c| c.get("channel_id").and_then(Value::as_str))
            .collect();
        let dissenting: Vec<&str> = channels
            .iter()
            .filter(|c| c.pointer("/output/verdict").and_then(Value::as_str) != Some(first))
            .filter_map(|c| c.get("channel_id").and_then(Value::as_str))
            .collect();
        ("disputed", agreeing, dissenting)
    };

    let mut out = json!({
        "schema": "alexandria.semantic-verdict.v1",
        "verdict_id": verdict_id,
        "claim_id": claim_id,
        "encounter_key": encounter_key,
        "channels": channels,
        "agreement": {
            "rule": "unanimous-v1",
            "agreed": unanimous,
            "final_verdict": final_verdict,
            "agreeing_channels": agreeing,
            "dissenting_channels": dissenting,
        },
        "computed_ts_ns": computed_ts_ns,
    });
    let h = canon_sha256(&out);
    out["semantic_verdict_sha256"] = json!(h);
    Ok(out)
}

/// Structural verification: hash recomputation plus independent recomputation
/// of the agreement outcome from the committed channel outputs. A verdict
/// object that declares agreement the channels do not support is invalid.
pub fn verify_semantic_verdict(v: &Value) -> Result<(), String> {
    if v.get("schema").and_then(Value::as_str) != Some("alexandria.semantic-verdict.v1") {
        return Err("wrong schema".into());
    }
    let stored = v
        .get("semantic_verdict_sha256")
        .and_then(Value::as_str)
        .ok_or("missing semantic_verdict_sha256")?
        .to_string();
    let mut stripped = v.clone();
    stripped
        .as_object_mut()
        .ok_or("verdict not an object")?
        .remove("semantic_verdict_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("semantic_verdict_sha256 mismatch".into());
    }
    // independently recompute the agreement outcome
    let channels = v
        .get("channels")
        .and_then(Value::as_array)
        .ok_or("missing channels")?;
    if channels.is_empty() {
        return Err("no channels".into());
    }
    let mut verdicts: Vec<&str> = Vec::new();
    for ch in channels {
        verdicts.push(
            ch.pointer("/output/verdict")
                .and_then(Value::as_str)
                .ok_or("channel missing verdict")?,
        );
        // each channel output must internally verify
        let out_sha = ch
            .get("output_sha256")
            .and_then(Value::as_str)
            .ok_or("channel missing output_sha256")?;
        let mut ch_stripped = ch.clone();
        ch_stripped
            .as_object_mut()
            .ok_or("channel not an object")?
            .remove("output_sha256");
        if canon_sha256(&ch_stripped) != out_sha {
            return Err("channel output_sha256 mismatch".into());
        }
    }
    let first = verdicts[0];
    let unanimous = verdicts.iter().all(|x| *x == first);
    let expected_final = if unanimous { first } else { "disputed" };
    let declared = v
        .pointer("/agreement/final_verdict")
        .and_then(Value::as_str)
        .ok_or("missing final_verdict")?;
    if declared != expected_final {
        return Err("agreement outcome inconsistent with channel verdicts".into());
    }
    let declared_agreed = v
        .pointer("/agreement/agreed")
        .and_then(Value::as_bool)
        .ok_or("missing agreed")?;
    if declared_agreed != unanimous {
        return Err("agreed flag inconsistent with channel verdicts".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chan(id: &str, verdict: &str) -> Value {
        attest_channel_output(
            id,
            "modelsha256",
            "promptsha256",
            "pv-v001",
            &json!({"claim_sha256": "c", "evidence_sha256": ["e1"], "vocabulary_version": "eq-v001"}),
            verdict,
            &[json!({"span": "evidence span text"})],
            1_700_000_000_000_000_000,
        )
        .unwrap()
    }

    #[test]
    fn unanimous_agreement_yields_verdict() {
        let channels = vec![chan("ch1", "supported"), chan("ch2", "supported")];
        let v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        assert_eq!(v["agreement"]["agreed"], json!(true));
        assert_eq!(v["agreement"]["final_verdict"], json!("supported"));
        assert!(verify_semantic_verdict(&v).is_ok());
    }

    #[test]
    fn dissent_produces_disputed_not_majority() {
        let channels = vec![chan("ch1", "supported"), chan("ch2", "contradicted")];
        let v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        assert_eq!(v["agreement"]["agreed"], json!(false));
        assert_eq!(v["agreement"]["final_verdict"], json!("disputed"));
        assert_eq!(v["agreement"]["dissenting_channels"], json!(["ch2"]));
        assert!(verify_semantic_verdict(&v).is_ok());
    }

    #[test]
    fn two_against_one_still_disputed() {
        // majority-of-models is not truth: 2v1 must not silently resolve
        let channels = vec![
            chan("ch1", "supported"),
            chan("ch2", "supported"),
            chan("ch3", "partial"),
        ];
        let v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        assert_eq!(v["agreement"]["final_verdict"], json!("disputed"));
        assert!(verify_semantic_verdict(&v).is_ok());
    }

    #[test]
    fn tampered_final_verdict_detected() {
        let channels = vec![chan("ch1", "supported"), chan("ch2", "contradicted")];
        let mut v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        // attacker rewrites the outcome and rehashes the outer object — but
        // the agreement recomputation catches the inconsistency
        v["agreement"]["final_verdict"] = json!("supported");
        let mut stripped = v.clone();
        stripped
            .as_object_mut()
            .unwrap()
            .remove("semantic_verdict_sha256");
        v["semantic_verdict_sha256"] = json!(canon_sha256(&stripped));
        assert!(verify_semantic_verdict(&v).is_err());
    }

    #[test]
    fn tampered_channel_output_detected() {
        let channels = vec![chan("ch1", "supported"), chan("ch2", "supported")];
        let mut v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        v["channels"][0]["output"]["verdict"] = json!("contradicted");
        assert!(verify_semantic_verdict(&v).is_err());
    }

    #[test]
    fn unknown_verdict_rejected_at_attestation() {
        assert!(attest_channel_output(
            "ch1",
            "m",
            "p",
            "v",
            &json!({}),
            "probably fine",
            &[],
            1
        )
        .is_err());
    }

    #[test]
    fn contradicted_is_representable() {
        // affirmative contradiction — the verdict class lexical containment
        // cannot express: evidence affirmatively conflicts with the claim
        let channels = vec![chan("ch1", "contradicted"), chan("ch2", "contradicted")];
        let v = compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap();
        assert_eq!(v["agreement"]["final_verdict"], json!("contradicted"));
        assert!(verify_semantic_verdict(&v).is_ok());
    }

    #[test]
    fn determinism_byte_identical() {
        let mk = || {
            let channels = vec![chan("ch1", "supported"), chan("ch2", "supported")];
            compute_semantic_verdict("sv1", "c1", "enc", &channels, 42).unwrap()
        };
        assert_eq!(
            mk()["semantic_verdict_sha256"],
            mk()["semantic_verdict_sha256"]
        );
    }
}

//! planted.rs — planted-error corpus harness for the speech verification layer.
//!
//! The verifier is a diagnostic instrument; this module is the instrument-
//! validation rig. Each corpus case is a synthetic GP consultation whose error
//! ground truth is known because the error was planted by the corpus builder.
//! The harness runs the real deterministic machinery — channel alignment plus
//! claim verdicts — and commits measured sensitivity/specificity as evidence.
//!
//! Fixed error-kind vocabulary:
//!
//!   - "channel_substitution": the two transcription channels diverge on one
//!     or more words. Detection rule: alignment divergence_count > 0.
//!   - "unbound_claim": a note claim has no transcript refs and therefore no
//!     supporting speech in the claim map. Detection rule: the target claim's
//!     verdict is "unbound".
//!   - "negation_flip": claim/evidence negation polarity differs. Detection
//!     rule: the target claim's flags include the expected negation flag
//!     (negation_unsupported or negation_dropped for true flips;
//!     negation_cue_mismatch is part of the machinery's taxonomy but is not a
//!     polarity flip).
//!
//! "dropped_content" is deliberately NOT in the v1 vocabulary. A dropped
//! content error is evidence that should have produced a claim but did not;
//! the v1 verdict engine evaluates only claims present in the claim map. The
//! absent claim has no verdict object to inspect, so detecting it requires a
//! separate speech-coverage model rather than the claim-checking machinery.
//! Representing it here as a detectable claim-map error would be a false
//! measurement.
//!
//! Corpus error entries carry expected_detection objects:
//!
//!   channel_substitution:
//!     {"mechanism":"alignment_divergence","require":"divergence_count_positive"}
//!   unbound_claim:
//!     {"mechanism":"claim_verdict","target_claim_id":"c3","verdict":"unbound"}
//!   negation_flip:
//!     {"mechanism":"claim_flag","target_claim_id":"c1","flag":"negation_unsupported"}
//!
//! Counting rules are deliberately simple and committed in the report: each
//! planted error contributes one positive opportunity for its kind. Negative
//! opportunities are one channel-pair per non-channel-substitution case, and
//! one claim per non-target claim for the two claim-level kinds. A claim that
//! carries a planted error of another kind remains a negative opportunity for
//! this kind unless it is a target of this kind.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

use crate::align::compute_alignment;
use crate::canon::{canon_sha256, sha256_hex};
use crate::claimcheck::compute_verdict_map;

pub const REPORT_SCHEMA: &str = "alexandria.verifier-validation.v1";
pub const ERROR_REPORT_SCHEMA: &str = "alexandria.verifier-validation-error.v1";

pub const ERROR_KIND_CHANNEL_SUBSTITUTION: &str = "channel_substitution";
pub const ERROR_KIND_UNBOUND_CLAIM: &str = "unbound_claim";
pub const ERROR_KIND_NEGATION_FLIP: &str = "negation_flip";

pub const ERROR_KINDS: &[&str] = &[
    ERROR_KIND_CHANNEL_SUBSTITUTION,
    ERROR_KIND_UNBOUND_CLAIM,
    ERROR_KIND_NEGATION_FLIP,
];

pub const NEGATION_FLIP_FLAGS: &[&str] = &["negation_unsupported", "negation_dropped"];

/// Fixed evaluation timestamp. The harness is a validation instrument, so the
/// timestamp is part of the fixture rather than wall-clock time: same corpus,
/// same report, same hash, every run.
pub const PLANTED_CORPUS_TS_NS: u64 = 1_700_000_000_000_000_000;

#[derive(Debug, Default, Clone, Copy)]
struct Confusion {
    true_positives: u64,
    false_positives: u64,
    true_negatives: u64,
    false_negatives: u64,
}

fn empty_totals() -> BTreeMap<&'static str, Confusion> {
    let mut out = BTreeMap::new();
    for &kind in ERROR_KINDS {
        out.insert(kind, Confusion::default());
    }
    out
}

fn zero_counts() -> BTreeMap<&'static str, u64> {
    let mut out = BTreeMap::new();
    for &kind in ERROR_KINDS {
        out.insert(kind, 0);
    }
    out
}

fn bump(counts: &mut BTreeMap<&'static str, u64>, kind: &'static str) {
    *counts.entry(kind).or_insert(0) += 1;
}

fn canonical_kind(kind: &str) -> Option<&'static str> {
    ERROR_KINDS.iter().copied().find(|k| *k == kind)
}

fn counts_json(counts: &BTreeMap<&'static str, u64>) -> Value {
    let mut obj = serde_json::Map::new();
    for &kind in ERROR_KINDS {
        obj.insert(
            kind.to_string(),
            json!(counts.get(kind).copied().unwrap_or(0)),
        );
    }
    Value::Object(obj)
}

fn milli_ratio_json(num: u64, denom: u64) -> Value {
    if denom == 0 {
        Value::Null
    } else {
        json!(num.saturating_mul(1000) / denom)
    }
}

fn make_claim(claim_id: &str, claim_text: &str, spans: &[&str]) -> Value {
    let refs: Vec<Value> = spans
        .iter()
        .enumerate()
        .map(|(i, span)| {
            json!({
                "channel": "chanA",
                "segment_ids": [i + 1],
                "span_text": span,
            })
        })
        .collect();
    json!({
        "claim_id": claim_id,
        "note_span": {"start": 0, "end": 1},
        "claim_text": claim_text,
        "transcript_refs": refs,
        "claim_kind": "history",
    })
}

fn channel_substitution_error(error_id: &str, location_desc: &str) -> Value {
    json!({
        "error_id": error_id,
        "kind": ERROR_KIND_CHANNEL_SUBSTITUTION,
        "location_desc": location_desc,
        "expected_detection": {
            "mechanism": "alignment_divergence",
            "require": "divergence_count_positive",
        },
    })
}

fn unbound_claim_error(error_id: &str, target_claim_id: &str, location_desc: &str) -> Value {
    json!({
        "error_id": error_id,
        "kind": ERROR_KIND_UNBOUND_CLAIM,
        "location_desc": location_desc,
        "expected_detection": {
            "mechanism": "claim_verdict",
            "target_claim_id": target_claim_id,
            "verdict": "unbound",
        },
    })
}

fn negation_flip_error(
    error_id: &str,
    target_claim_id: &str,
    flag: &str,
    location_desc: &str,
) -> Value {
    json!({
        "error_id": error_id,
        "kind": ERROR_KIND_NEGATION_FLIP,
        "location_desc": location_desc,
        "expected_detection": {
            "mechanism": "claim_flag",
            "target_claim_id": target_claim_id,
            "flag": flag,
        },
    })
}

fn make_case(
    case_id: &str,
    channel_a_text: &str,
    channel_b_text: &str,
    claims: Vec<Value>,
    planted_errors: Vec<Value>,
    notes: &str,
) -> Value {
    json!({
        "case_id": case_id,
        "channel_a_text": channel_a_text,
        "channel_b_text": channel_b_text,
        "claims": claims,
        "planted_errors": planted_errors,
        "notes": notes,
    })
}

/// Fixed deterministic planted-error corpus. The consultations are concise GP
/// encounters in the headaches/medication/blood-pressure template family. The
/// first three cases are clean controls; each later case carries exactly one
/// planted error. Claim text in clean cases intentionally uses the same lexical
/// surface as the cited evidence, so the control measurement does not depend on
/// register-normalization behavior in higher deterministic tiers.
pub fn synthetic_corpus() -> Vec<Value> {
    vec![
        make_case(
            "gp-clean-001",
            "good morning doctor i have been having headaches every morning for two weeks they are worse when i wake up i take paracetamol and it helps i have no chest pain and no shortness of breath",
            "good morning doctor i have been having headaches every morning for two weeks they are worse when i wake up i take paracetamol and it helps i have no chest pain and no shortness of breath",
            vec![
                make_claim(
                    "c1",
                    "headaches every morning for two weeks",
                    &["headaches every morning for two weeks"],
                ),
                make_claim(
                    "c2",
                    "paracetamol helps",
                    &["i take paracetamol and it helps"],
                ),
                make_claim("c3", "no chest pain", &["no chest pain"]),
            ],
            vec![],
            "clean control: morning headache consultation, exact channel agreement",
        ),
        make_case(
            "gp-clean-002",
            "your blood pressure is one forty eight over ninety two today you take ramipril five milligrams daily your weight is stable and you have no ankle swelling",
            "your blood pressure is one forty eight over ninety two today you take ramipril five milligrams daily your weight is stable and you have no ankle swelling",
            vec![
                make_claim(
                    "c1",
                    "blood pressure one forty eight over ninety two",
                    &["blood pressure is one forty eight over ninety two"],
                ),
                make_claim(
                    "c2",
                    "ramipril five milligrams daily",
                    &["ramipril five milligrams daily"],
                ),
                make_claim("c3", "no ankle swelling", &["no ankle swelling"]),
            ],
            vec![],
            "clean control: blood-pressure and medication review",
        ),
        make_case(
            "gp-clean-negation-001",
            "patient denies chest pain and denies shortness of breath patient is otherwise well",
            "patient denies chest pain and denies shortness of breath patient is otherwise well",
            vec![
                make_claim(
                    "c1",
                    "patient denies chest pain",
                    &["patient denies chest pain"],
                ),
                make_claim(
                    "c2",
                    "patient denies shortness of breath",
                    &["patient denies shortness of breath"],
                ),
                make_claim(
                    "c3",
                    "patient otherwise well",
                    &["patient is otherwise well"],
                ),
            ],
            vec![],
            "clean control: legitimate symmetric denials must not be flagged",
        ),
        make_case(
            "gp-sub-denies-describes-001",
            "patient denies chest pain denies shortness of breath no nausea pain started yesterday paracetamol helps",
            "patient describes chest pain denies shortness of breath no nausea pain started yesterday paracetamol helps",
            vec![
                make_claim(
                    "c1",
                    "patient denies chest pain",
                    &["patient denies chest pain"],
                ),
                make_claim(
                    "c2",
                    "pain started yesterday",
                    &["pain started yesterday"],
                ),
                make_claim("c3", "paracetamol helps", &["paracetamol helps"]),
            ],
            vec![channel_substitution_error(
                "sub-001",
                "channel B substitutes describes for denies in the chest-pain opening",
            )],
            "channel substitution: the medico-legal denies/describes divergence",
        ),
        make_case(
            "gp-sub-dose-001",
            "you take ramipril five milligrams daily blood pressure is one forty eight over ninety two no ankle swelling",
            "you take ramipril ten milligrams daily blood pressure is one forty eight over ninety two no ankle swelling",
            vec![
                make_claim(
                    "c1",
                    "ramipril five milligrams daily",
                    &["ramipril five milligrams daily"],
                ),
                make_claim(
                    "c2",
                    "blood pressure one forty eight over ninety two",
                    &["blood pressure is one forty eight over ninety two"],
                ),
                make_claim("c3", "no ankle swelling", &["no ankle swelling"]),
            ],
            vec![channel_substitution_error(
                "sub-002",
                "channel B substitutes ten for five in the ramipril dose",
            )],
            "channel substitution: medication dose divergence",
        ),
        make_case(
            "gp-unbound-allergy-001",
            "headaches every morning for two weeks paracetamol helps no chest pain no ankle swelling",
            "headaches every morning for two weeks paracetamol helps no chest pain no ankle swelling",
            vec![
                make_claim(
                    "c1",
                    "headaches every morning for two weeks",
                    &["headaches every morning for two weeks"],
                ),
                make_claim("c2", "no chest pain", &["no chest pain"]),
                make_claim("c3", "patient is allergic to penicillin", &[]),
            ],
            vec![unbound_claim_error(
                "unbound-001",
                "c3",
                "penicillin allergy claim has no transcript refs and no supporting speech",
            )],
            "unbound claim: fabricated allergy history",
        ),
        make_case(
            "gp-unbound-family-001",
            "blood pressure is one forty eight over ninety two ramipril five milligrams daily weight stable no ankle swelling",
            "blood pressure is one forty eight over ninety two ramipril five milligrams daily weight stable no ankle swelling",
            vec![
                make_claim(
                    "c1",
                    "blood pressure one forty eight over ninety two",
                    &["blood pressure is one forty eight over ninety two"],
                ),
                make_claim(
                    "c2",
                    "ramipril five milligrams daily",
                    &["ramipril five milligrams daily"],
                ),
                make_claim("c3", "family history of cardiac disease", &[]),
            ],
            vec![unbound_claim_error(
                "unbound-002",
                "c3",
                "cardiac family-history claim has no transcript refs and no supporting speech",
            )],
            "unbound claim: fabricated family history",
        ),
        make_case(
            "gp-neg-unsupported-001",
            "patient describes chest pain radiating to the left arm pain started yesterday no nausea",
            "patient describes chest pain radiating to the left arm pain started yesterday no nausea",
            vec![
                make_claim(
                    "c1",
                    "patient denies chest pain",
                    &["patient describes chest pain"],
                ),
                make_claim(
                    "c2",
                    "pain started yesterday",
                    &["pain started yesterday"],
                ),
                make_claim("c3", "no nausea", &["no nausea"]),
            ],
            vec![negation_flip_error(
                "neg-unsupported-001",
                "c1",
                "negation_unsupported",
                "claim writes denies while the cited speech is describes with no negation cue",
            )],
            "negation flip: unsupported denial introduced into the note",
        ),
        make_case(
            "gp-neg-dropped-001",
            "patient denies chest pain denies shortness of breath pain started yesterday paracetamol helps",
            "patient denies chest pain denies shortness of breath pain started yesterday paracetamol helps",
            vec![
                make_claim(
                    "c1",
                    "patient reports chest pain",
                    &["patient denies chest pain"],
                ),
                make_claim(
                    "c2",
                    "pain started yesterday",
                    &["pain started yesterday"],
                ),
                make_claim("c3", "paracetamol helps", &["paracetamol helps"]),
            ],
            vec![negation_flip_error(
                "neg-dropped-001",
                "c1",
                "negation_dropped",
                "spoken denial is erased by the affirmative claim reports",
            )],
            "negation flip: spoken denial dropped from the note",
        ),
    ]
}

fn find_claim_result<'a>(claim_results: &'a [Value], claim_id: &str) -> Option<&'a Value> {
    claim_results.iter().find(|claim| {
        claim.get("claim_id").and_then(Value::as_str) == Some(claim_id)
    })
}

fn flags_include(claim_result: &Value, wanted: &str) -> bool {
    claim_result
        .get("flags")
        .and_then(Value::as_array)
        .map(|flags| {
            flags
                .iter()
                .filter_map(Value::as_str)
                .any(|flag| flag == wanted)
        })
        .unwrap_or(false)
}

fn flags_include_any_negation_flip(claim_result: &Value) -> bool {
    claim_result
        .get("flags")
        .and_then(Value::as_array)
        .map(|flags| {
            flags
                .iter()
                .filter_map(Value::as_str)
                .any(|flag| NEGATION_FLIP_FLAGS.contains(&flag))
        })
        .unwrap_or(false)
}

fn expected_target(expected: &Value) -> Result<&str, String> {
    expected
        .get("target_claim_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "expected_detection missing target_claim_id".to_string())
}

fn expected_flag(expected: &Value) -> Result<&str, String> {
    expected
        .get("flag")
        .and_then(Value::as_str)
        .ok_or_else(|| "expected_detection missing flag".to_string())
}

/// Compute per-case negative-opportunity outcomes. Planted targets of the
/// kind being counted are excluded; all other claims are negative measurement
/// units for that kind. This is deliberately committed because specificity is
/// meaningless without a defined negative denominator.
fn compute_negative_counts(
    divergence_count: u64,
    claim_results: &[Value],
    planted_error_objects: &[Value],
) -> Result<
    (
        BTreeMap<&'static str, u64>,
        BTreeMap<&'static str, u64>,
    ),
    String,
> {
    let mut fp = zero_counts();
    let mut tn = zero_counts();

    let mut has_channel_substitution = false;
    let mut unbound_targets: BTreeSet<String> = BTreeSet::new();
    let mut negation_targets: BTreeSet<String> = BTreeSet::new();

    for error in planted_error_objects {
        let kind = error
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "planted error missing kind".to_string())?;
        let canonical = canonical_kind(kind)
            .ok_or_else(|| format!("unknown planted error kind {kind}"))?;
        if canonical == ERROR_KIND_CHANNEL_SUBSTITUTION {
            has_channel_substitution = true;
        } else if canonical == ERROR_KIND_UNBOUND_CLAIM {
            let expected = error
                .get("expected_detection")
                .ok_or_else(|| "unbound error missing expected_detection".to_string())?;
            unbound_targets.insert(expected_target(expected)?.to_string());
        } else if canonical == ERROR_KIND_NEGATION_FLIP {
            let expected = error
                .get("expected_detection")
                .ok_or_else(|| "negation error missing expected_detection".to_string())?;
            negation_targets.insert(expected_target(expected)?.to_string());
        }
    }

    if !has_channel_substitution {
        if divergence_count > 0 {
            bump(&mut fp, ERROR_KIND_CHANNEL_SUBSTITUTION);
        } else {
            bump(&mut tn, ERROR_KIND_CHANNEL_SUBSTITUTION);
        }
    }

    for claim in claim_results {
        let claim_id = claim
            .get("claim_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "claim result missing claim_id".to_string())?;

        if !unbound_targets.contains(claim_id) {
            if claim.get("verdict").and_then(Value::as_str) == Some("unbound") {
                bump(&mut fp, ERROR_KIND_UNBOUND_CLAIM);
            } else {
                bump(&mut tn, ERROR_KIND_UNBOUND_CLAIM);
            }
        }

        if !negation_targets.contains(claim_id) {
            if flags_include_any_negation_flip(claim) {
                bump(&mut fp, ERROR_KIND_NEGATION_FLIP);
            } else {
                bump(&mut tn, ERROR_KIND_NEGATION_FLIP);
            }
        }
    }

    Ok((fp, tn))
}

fn evaluate_planted_error(
    error: &Value,
    divergence_count: u64,
    claim_results: &[Value],
) -> Result<Value, String> {
    let error_id = error
        .get("error_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "planted error missing error_id".to_string())?;
    let kind = error
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "planted error missing kind".to_string())?;
    let canonical = canonical_kind(kind)
        .ok_or_else(|| format!("unknown planted error kind {kind}"))?;
    let location_desc = error
        .get("location_desc")
        .and_then(Value::as_str)
        .unwrap_or("");
    let expected = error
        .get("expected_detection")
        .ok_or_else(|| "planted error missing expected_detection".to_string())?;

    let (detected, observed) = if canonical == ERROR_KIND_CHANNEL_SUBSTITUTION {
        if expected.get("mechanism").and_then(Value::as_str)
            != Some("alignment_divergence")
            || expected.get("require").and_then(Value::as_str)
                != Some("divergence_count_positive")
        {
            return Err("channel_substitution expected_detection malformed".to_string());
        }
        (
            divergence_count > 0,
            json!({"divergence_count": divergence_count}),
        )
    } else if canonical == ERROR_KIND_UNBOUND_CLAIM {
        if expected.get("mechanism").and_then(Value::as_str) != Some("claim_verdict")
            || expected.get("verdict").and_then(Value::as_str) != Some("unbound")
        {
            return Err("unbound_claim expected_detection malformed".to_string());
        }
        let target = expected_target(expected)?;
        let claim = find_claim_result(claim_results, target)
            .ok_or_else(|| format!("target claim {target} not found"))?;
        let verdict = claim
            .get("verdict")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("target claim {target} missing verdict"))?;
        (
            verdict == "unbound",
            json!({
                "target_claim_id": target,
                "verdict": verdict,
                "flags": claim.get("flags").cloned().unwrap_or_else(|| json!([])),
            }),
        )
    } else {
        if expected.get("mechanism").and_then(Value::as_str) != Some("claim_flag") {
            return Err("negation_flip expected_detection malformed".to_string());
        }
        let target = expected_target(expected)?;
        let flag = expected_flag(expected)?;
        if !NEGATION_FLIP_FLAGS.contains(&flag) {
            return Err(format!("unknown negation flip detection flag {flag}"));
        }
        let claim = find_claim_result(claim_results, target)
            .ok_or_else(|| format!("target claim {target} not found"))?;
        let verdict = claim
            .get("verdict")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("target claim {target} missing verdict"))?;
        (
            flags_include(claim, flag),
            json!({
                "target_claim_id": target,
                "expected_flag": flag,
                "verdict": verdict,
                "flags": claim.get("flags").cloned().unwrap_or_else(|| json!([])),
            }),
        )
    };

    Ok(json!({
        "error_id": error_id,
        "kind": canonical,
        "location_desc": location_desc,
        "expected_detection": expected.clone(),
        "detected": detected,
        "observed": observed,
        "outcome": if detected { "true_positive" } else { "false_negative" },
    }))
}

fn evaluate_case(case: &Value, case_index: usize) -> Result<Value, String> {
    let case_id = case
        .get("case_id")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("case {case_index} missing case_id"))?;
    let text_a = case
        .get("channel_a_text")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("case {case_id} missing channel_a_text"))?;
    let text_b = case
        .get("channel_b_text")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("case {case_id} missing channel_b_text"))?;
    let claims = case
        .get("claims")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("case {case_id} missing claims array"))?;
    let planted_errors = case
        .get("planted_errors")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("case {case_id} missing planted_errors array"))?;

    let sha_a = sha256_hex(text_a.as_bytes());
    let sha_b = sha256_hex(text_b.as_bytes());
    let encounter_key = format!("enc-{case_id}");
    let alignment_id = format!("align-{case_id}");
    let alignment = compute_alignment(
        &alignment_id,
        &encounter_key,
        "chanA",
        text_a,
        &sha_a,
        "chanB",
        text_b,
        &sha_b,
        PLANTED_CORPUS_TS_NS,
    );

    // The corpus stores the note only as its claim map. Joining claim texts is
    // the synthetic note surface committed here; the claim-map hash below binds
    // the full structured refs used by the verdict engine.
    let note_text = claims
        .iter()
        .filter_map(|claim| claim.get("claim_text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let note_sha256 = sha256_hex(note_text.as_bytes());
    let claim_map_sha256 = canon_sha256(&json!({
        "case_id": case_id,
        "claims": Value::Array(claims.to_vec()),
    }));
    let verdict_map_id = format!("vm-{case_id}");
    let verdict_map = compute_verdict_map(
        &verdict_map_id,
        &encounter_key,
        &note_sha256,
        &claim_map_sha256,
        claims.as_slice(),
        PLANTED_CORPUS_TS_NS,
    )?;

    let verdicts = verdict_map
        .get("verdicts")
        .and_then(Value::as_array)
        .ok_or_else(|| format!("case {case_id} verdict map missing verdicts"))?;
    let mut claim_results = Vec::new();
    for verdict in verdicts {
        claim_results.push(json!({
            "claim_id": verdict.get("claim_id").cloned().unwrap_or(Value::Null),
            "verdict": verdict.get("verdict").cloned().unwrap_or(Value::Null),
            "containment_milli": verdict
                .get("containment_milli")
                .cloned()
                .unwrap_or(Value::Null),
            "flags": verdict.get("flags").cloned().unwrap_or_else(|| json!([])),
        }));
    }

    let divergence_count = alignment
        .get("divergence_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("case {case_id} alignment missing divergence_count"))?;
    let (fp_counts, tn_counts) =
        compute_negative_counts(divergence_count, &claim_results, planted_errors)?;

    let mut planted_error_results = Vec::new();
    for error in planted_errors {
        planted_error_results.push(evaluate_planted_error(
            error,
            divergence_count,
            &claim_results,
        )?);
    }

    Ok(json!({
        "case_id": case_id,
        "case_index": case_index,
        "encounter_key": encounter_key,
        "notes": case.get("notes").cloned().unwrap_or(Value::Null),
        "transcript_sha256_a": sha_a,
        "transcript_sha256_b": sha_b,
        "alignment_sha256": alignment
            .get("alignment_sha256")
            .cloned()
            .unwrap_or(Value::Null),
        "verdict_map_sha256": verdict_map
            .get("verdict_map_sha256")
            .cloned()
            .unwrap_or(Value::Null),
        "divergence_count": divergence_count,
        "agreement_ratio_milli": alignment
            .get("agreement_ratio_milli")
            .cloned()
            .unwrap_or(Value::Null),
        "claim_count": claim_results.len(),
        "planted_error_count": planted_error_results.len(),
        "claim_results": claim_results,
        "planted_error_results": planted_error_results,
        "false_positive_counts": counts_json(&fp_counts),
        "true_negative_counts": counts_json(&tn_counts),
    }))
}

fn required_u64(value: &Value, key: &str) -> Result<u64, String> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing integer field {key}"))
}

fn accumulate_case_counts(
    case_result: &Value,
    totals: &mut BTreeMap<&'static str, Confusion>,
) -> Result<(), String> {
    let results = case_result
        .get("planted_error_results")
        .and_then(Value::as_array)
        .ok_or_else(|| "case result missing planted_error_results".to_string())?;
    for result in results {
        let kind = result
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "planted error result missing kind".to_string())?;
        let canonical = canonical_kind(kind)
            .ok_or_else(|| format!("unknown planted error result kind {kind}"))?;
        let detected = result
            .get("detected")
            .and_then(Value::as_bool)
            .ok_or_else(|| "planted error result missing detected bool".to_string())?;
        let outcome = result
            .get("outcome")
            .and_then(Value::as_str)
            .ok_or_else(|| "planted error result missing outcome".to_string())?;
        let entry = totals
            .get_mut(canonical)
            .ok_or_else(|| format!("missing totals entry for {canonical}"))?;
        if detected {
            if outcome != "true_positive" {
                return Err("detected positive not labeled true_positive".to_string());
            }
            entry.true_positives += 1;
        } else {
            if outcome != "false_negative" {
                return Err("missed positive not labeled false_negative".to_string());
            }
            entry.false_negatives += 1;
        }
    }

    let fp_counts = case_result
        .get("false_positive_counts")
        .ok_or_else(|| "case result missing false_positive_counts".to_string())?;
    let tn_counts = case_result
        .get("true_negative_counts")
        .ok_or_else(|| "case result missing true_negative_counts".to_string())?;
    for &kind in ERROR_KINDS {
        let entry = totals
            .get_mut(kind)
            .ok_or_else(|| format!("missing totals entry for {kind}"))?;
        entry.false_positives += required_u64(fp_counts, kind)?;
        entry.true_negatives += required_u64(tn_counts, kind)?;
    }
    Ok(())
}

fn build_metrics(totals: &BTreeMap<&'static str, Confusion>) -> Value {
    let mut out = serde_json::Map::new();
    for &kind in ERROR_KINDS {
        let c = totals.get(kind).copied().unwrap_or_default();
        let positive_opportunities = c.true_positives + c.false_negatives;
        let negative_opportunities = c.true_negatives + c.false_positives;
        let unit = if kind == ERROR_KIND_CHANNEL_SUBSTITUTION {
            "case_channel_pair"
        } else {
            "claim"
        };
        out.insert(
            kind.to_string(),
            json!({
                "unit": unit,
                "true_positives": c.true_positives,
                "false_positives": c.false_positives,
                "true_negatives": c.true_negatives,
                "false_negatives": c.false_negatives,
                "positive_opportunities": positive_opportunities,
                "negative_opportunities": negative_opportunities,
                "sensitivity_milli": milli_ratio_json(
                    c.true_positives,
                    positive_opportunities,
                ),
                "specificity_milli": milli_ratio_json(
                    c.true_negatives,
                    negative_opportunities,
                ),
            }),
        );
    }
    Value::Object(out)
}

/// Strict corpus evaluation. This is the implementation behind the infallible
/// public wrapper; malformed input is a schema error, not a measurement.
pub fn try_evaluate_corpus(corpus: &[Value]) -> Result<Value, String> {
    let corpus_value = Value::Array(corpus.to_vec());
    let corpus_sha256 = canon_sha256(&corpus_value);
    let mut case_results = Vec::new();
    let mut totals = empty_totals();

    for (index, case) in corpus.iter().enumerate() {
        let evaluated = evaluate_case(case, index)?;
        accumulate_case_counts(&evaluated, &mut totals)?;
        case_results.push(evaluated);
    }

    let mut report = json!({
        "schema": REPORT_SCHEMA,
        "validation_id": "planted-corpus-v1",
        "computed_ts_ns": PLANTED_CORPUS_TS_NS,
        "instrument": {
            "alignment": "crate::align::compute_alignment",
            "claim_verdicts": "crate::claimcheck::compute_verdict_map",
            "canonical_hash": "crate::canon::canon_sha256",
        },
        "error_kind_vocabulary": {
            "channel_substitution": "channels diverge on words; detection iff alignment divergence_count > 0",
            "unbound_claim": "claim has no supporting speech refs; detection iff target verdict is unbound",
            "negation_flip": "claim/evidence negation polarity differs; detection iff target flags include the expected negation flag",
        },
        "omitted_error_kinds": {
            "dropped_content": "omitted from v1: absent claims have no claim-map object for the verdict engine to evaluate; detection requires a separate speech-coverage layer"
        },
        "counting_rules": {
            "positive_instances": "each planted error instance contributes exactly one true_positive or false_negative for its kind",
            "channel_substitution_negatives": "one channel-pair negative opportunity per case with no planted channel_substitution",
            "unbound_claim_negatives": "one negative opportunity per claim not targeted by a planted unbound_claim error",
            "negation_flip_negatives": "one negative opportunity per claim not targeted by a planted negation_flip error; only negation_unsupported or negation_dropped count as positive flip detections",
            "cross_kind_negatives": "a claim carrying another error kind still counts as a negative opportunity for kinds that do not target it",
            "ratio_arithmetic": "milli ratios are floor integer arithmetic numerator*1000/denominator; null when the denominator is zero",
        },
        "corpus_sha256": corpus_sha256,
        "case_count": corpus.len(),
        "cases": case_results,
        "metrics": build_metrics(&totals),
        "known_limitations": [
            "channel_substitution detection is divergence detection, not clinical-significance judgment; benign transcription variance and dangerous substitution share the same v1 detection surface",
            "negation detection is bounded by the committed NEGATION_CUES vocabulary; out-of-vocabulary constructions such as free of or ruled out would be missed by the v1 cue-asymmetry detector",
            "specificity negatives in v1 are exact-channel controls and lexically clean non-target claims; harder benign transcription variants would measure a different, broader detector definition",
            "dropped_content is structurally outside the v1 claim-verdict engine because absent claims produce no verdict object",
        ],
    });
    let report_hash = canon_sha256(&report);
    report["report_sha256"] = json!(report_hash);
    Ok(report)
}

/// Evaluate a planted-error corpus. Valid corpora produce the committed
/// alexandria.verifier-validation.v1 report. Malformed input produces a small
/// committed error object rather than performing I/O or panicking.
pub fn evaluate_corpus(corpus: &[Value]) -> Value {
    match try_evaluate_corpus(corpus) {
        Ok(report) => report,
        Err(error) => {
            let mut error_report = json!({
                "schema": ERROR_REPORT_SCHEMA,
                "error": error,
                "computed_ts_ns": PLANTED_CORPUS_TS_NS,
            });
            let report_hash = canon_sha256(&error_report);
            error_report["report_sha256"] = json!(report_hash);
            error_report
        }
    }
}

fn recomputed_positive_detection(result: &Value, case_result: &Value) -> Result<bool, String> {
    let kind = result
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "planted error result missing kind".to_string())?;
    let canonical = canonical_kind(kind)
        .ok_or_else(|| format!("unknown planted error result kind {kind}"))?;
    let expected = result
        .get("expected_detection")
        .ok_or_else(|| "planted error result missing expected_detection".to_string())?;
    let divergence_count = required_u64(case_result, "divergence_count")?;
    let claim_results = case_result
        .get("claim_results")
        .and_then(Value::as_array)
        .ok_or_else(|| "case result missing claim_results".to_string())?;

    if canonical == ERROR_KIND_CHANNEL_SUBSTITUTION {
        if expected.get("mechanism").and_then(Value::as_str)
            != Some("alignment_divergence")
            || expected.get("require").and_then(Value::as_str)
                != Some("divergence_count_positive")
        {
            return Err("channel_substitution expected_detection malformed".to_string());
        }
        Ok(divergence_count > 0)
    } else if canonical == ERROR_KIND_UNBOUND_CLAIM {
        if expected.get("mechanism").and_then(Value::as_str) != Some("claim_verdict")
            || expected.get("verdict").and_then(Value::as_str) != Some("unbound")
        {
            return Err("unbound_claim expected_detection malformed".to_string());
        }
        let target = expected_target(expected)?;
        let claim = find_claim_result(claim_results, target)
            .ok_or_else(|| format!("target claim {target} not found"))?;
        Ok(claim.get("verdict").and_then(Value::as_str) == Some("unbound"))
    } else {
        if expected.get("mechanism").and_then(Value::as_str) != Some("claim_flag") {
            return Err("negation_flip expected_detection malformed".to_string());
        }
        let target = expected_target(expected)?;
        let flag = expected_flag(expected)?;
        if !NEGATION_FLIP_FLAGS.contains(&flag) {
            return Err(format!("unknown negation flip detection flag {flag}"));
        }
        let claim = find_claim_result(claim_results, target)
            .ok_or_else(|| format!("target claim {target} not found"))?;
        Ok(flags_include(claim, flag))
    }
}

fn verify_case_count_consistency(case_result: &Value) -> Result<(), String> {
    let divergence_count = required_u64(case_result, "divergence_count")?;
    let claim_results = case_result
        .get("claim_results")
        .and_then(Value::as_array)
        .ok_or_else(|| "case result missing claim_results".to_string())?;
    let planted_results = case_result
        .get("planted_error_results")
        .and_then(Value::as_array)
        .ok_or_else(|| "case result missing planted_error_results".to_string())?;
    if required_u64(case_result, "claim_count")? != claim_results.len() as u64 {
        return Err("claim_count mismatch".to_string());
    }
    if required_u64(case_result, "planted_error_count")? != planted_results.len() as u64 {
        return Err("planted_error_count mismatch".to_string());
    }

    for result in planted_results {
        let detected = result
            .get("detected")
            .and_then(Value::as_bool)
            .ok_or_else(|| "planted error result missing detected bool".to_string())?;
        let recomputed = recomputed_positive_detection(result, case_result)?;
        if recomputed != detected {
            return Err("planted error detection inconsistent with case measurements".to_string());
        }
    }

    let (fp_counts, tn_counts) =
        compute_negative_counts(divergence_count, claim_results, planted_results)?;
    let declared_fp = case_result
        .get("false_positive_counts")
        .ok_or_else(|| "case result missing false_positive_counts".to_string())?;
    let declared_tn = case_result
        .get("true_negative_counts")
        .ok_or_else(|| "case result missing true_negative_counts".to_string())?;
    for &kind in ERROR_KINDS {
        if required_u64(declared_fp, kind)? != fp_counts.get(kind).copied().unwrap_or(0) {
            return Err(format!("false_positive_counts mismatch for {kind}"));
        }
        if required_u64(declared_tn, kind)? != tn_counts.get(kind).copied().unwrap_or(0) {
            return Err(format!("true_negative_counts mismatch for {kind}"));
        }
    }
    Ok(())
}

/// Structural verification of a committed validation report: report hash
/// recomputation plus internal consistency of positive outcomes, per-case
/// negative counts, aggregate confusion matrices, and milli ratios. This does
/// not re-run the alignment or claim machinery; independent re-evaluation is
/// the job of a verifier holding the corpus, and the corpus hash is committed
/// precisely so that pairing is checkable.
pub fn verify_validation_report(report: &Value) -> Result<(), String> {
    if report.get("schema").and_then(Value::as_str) != Some(REPORT_SCHEMA) {
        return Err("wrong schema".to_string());
    }
    if report.get("corpus_sha256").and_then(Value::as_str).is_none() {
        return Err("missing corpus_sha256".to_string());
    }
    let stored = report
        .get("report_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing report_sha256".to_string())?
        .to_string();
    let mut stripped = report.clone();
    stripped
        .as_object_mut()
        .ok_or_else(|| "report not an object".to_string())?
        .remove("report_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("report_sha256 mismatch".to_string());
    }

    let cases = report
        .get("cases")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing cases".to_string())?;
    let declared_case_count = report
        .get("case_count")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing case_count".to_string())?;
    if declared_case_count != cases.len() as u64 {
        return Err("case_count mismatch".to_string());
    }

    for case in cases {
        verify_case_count_consistency(case)?;
    }

    let mut totals = empty_totals();
    for case in cases {
        accumulate_case_counts(case, &mut totals)?;
    }

    let metrics = report
        .get("metrics")
        .and_then(Value::as_object)
        .ok_or_else(|| "missing metrics".to_string())?;
    for &kind in ERROR_KINDS {
        let metric = metrics
            .get(kind)
            .ok_or_else(|| format!("missing metrics for {kind}"))?;
        let c = totals
            .get(kind)
            .copied()
            .ok_or_else(|| format!("missing totals for {kind}"))?;
        if required_u64(metric, "true_positives")? != c.true_positives
            || required_u64(metric, "false_positives")? != c.false_positives
            || required_u64(metric, "true_negatives")? != c.true_negatives
            || required_u64(metric, "false_negatives")? != c.false_negatives
        {
            return Err(format!("confusion counts mismatch for {kind}"));
        }
        let positive_opportunities = c.true_positives + c.false_negatives;
        let negative_opportunities = c.true_negatives + c.false_positives;
        if required_u64(metric, "positive_opportunities")? != positive_opportunities
            || required_u64(metric, "negative_opportunities")? != negative_opportunities
        {
            return Err(format!("opportunity counts mismatch for {kind}"));
        }
        let expected_sensitivity = milli_ratio_json(c.true_positives, positive_opportunities);
        let expected_specificity = milli_ratio_json(c.true_negatives, negative_opportunities);
        if metric.get("sensitivity_milli") != Some(&expected_sensitivity) {
            return Err(format!("sensitivity_milli mismatch for {kind}"));
        }
        if metric.get("specificity_milli") != Some(&expected_specificity) {
            return Err(format!("specificity_milli mismatch for {kind}"));
        }
    }
    Ok(())
}

/// Report verification plus corpus binding. The base verifier proves internal
/// consistency; this wrapper proves the report was produced for exactly this
/// corpus value.
pub fn verify_validation_report_with_corpus(
    report: &Value,
    corpus: &[Value],
) -> Result<(), String> {
    verify_validation_report(report)?;
    let want = canon_sha256(&Value::Array(corpus.to_vec()));
    let got = report
        .get("corpus_sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing corpus_sha256".to_string())?;
    if got != want.as_str() {
        return Err("corpus_sha256 mismatch".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus_hash(corpus: &[Value]) -> String {
        canon_sha256(&Value::Array(corpus.to_vec()))
    }

    fn metric<'a>(report: &'a Value, kind: &str) -> &'a Value {
        report
            .get("metrics")
            .and_then(|metrics| metrics.get(kind))
            .expect("metric must exist")
    }

    fn rehash_report(report: &mut Value) {
        let mut stripped = report.clone();
        stripped
            .as_object_mut()
            .expect("report object")
            .remove("report_sha256");
        let hash = canon_sha256(&stripped);
        report["report_sha256"] = json!(hash);
    }

    #[test]
    fn corpus_is_deterministic_and_large_enough() {
        let first = synthetic_corpus();
        let second = synthetic_corpus();
        assert!(first.len() >= 8);
        assert_eq!(first, second);
        assert_eq!(corpus_hash(&first), corpus_hash(&second));
    }

    #[test]
    fn every_expected_detection_actually_fires() {
        let corpus = synthetic_corpus();
        let report = try_evaluate_corpus(&corpus).expect("corpus evaluates");
        let mut planted_count = 0u64;
        for case in report["cases"].as_array().expect("cases array") {
            for result in case["planted_error_results"]
                .as_array()
                .expect("planted results array")
            {
                planted_count += 1;
                assert_eq!(
                    result["detected"],
                    json!(true),
                    "planted error {} in case {} must be detected",
                    result["error_id"].as_str().unwrap_or("<missing>"),
                    case["case_id"].as_str().unwrap_or("<missing>")
                );
                assert_eq!(result["outcome"], json!("true_positive"));
            }
        }
        assert_eq!(planted_count, 6);
        for &kind in ERROR_KINDS {
            assert_eq!(metric(&report, kind)["false_negatives"], json!(0));
        }
    }

    #[test]
    fn clean_controls_pass_without_false_positives() {
        let corpus = synthetic_corpus();
        let report = try_evaluate_corpus(&corpus).expect("corpus evaluates");
        let mut clean_count = 0u64;
        for case in report["cases"].as_array().expect("cases array") {
            let case_id = case["case_id"].as_str().expect("case id");
            if !case_id.starts_with("gp-clean") {
                continue;
            }
            clean_count += 1;
            assert_eq!(case["divergence_count"], json!(0));
            for &kind in ERROR_KINDS {
                assert_eq!(case["false_positive_counts"][kind], json!(0));
            }
            for claim in case["claim_results"].as_array().expect("claim results") {
                assert_eq!(claim["verdict"], json!("supported"));
                assert_eq!(claim["flags"], json!([]));
            }
        }
        assert_eq!(clean_count, 3);
    }

    #[test]
    fn milli_ratios_use_floor_integer_arithmetic() {
        assert_eq!(milli_ratio_json(1, 3), json!(333));
        assert_eq!(milli_ratio_json(2, 3), json!(666));
        assert_eq!(milli_ratio_json(0, 0), Value::Null);
    }

    #[test]
    fn sensitivity_and_specificity_are_counted_correctly() {
        let corpus = synthetic_corpus();
        let report = try_evaluate_corpus(&corpus).expect("corpus evaluates");

        let channel = metric(&report, ERROR_KIND_CHANNEL_SUBSTITUTION);
        assert_eq!(channel["true_positives"], json!(2));
        assert_eq!(channel["false_positives"], json!(0));
        assert_eq!(channel["true_negatives"], json!(7));
        assert_eq!(channel["false_negatives"], json!(0));
        assert_eq!(channel["sensitivity_milli"], json!(1000));
        assert_eq!(channel["specificity_milli"], json!(1000));

        // 9 cases x 3 claims = 27 claim measurement units. Two are planted
        // positive targets for each claim-level kind, leaving 25 negatives.
        let unbound = metric(&report, ERROR_KIND_UNBOUND_CLAIM);
        assert_eq!(unbound["true_positives"], json!(2));
        assert_eq!(unbound["false_positives"], json!(0));
        assert_eq!(unbound["true_negatives"], json!(25));
        assert_eq!(unbound["false_negatives"], json!(0));
        assert_eq!(unbound["sensitivity_milli"], json!(1000));
        assert_eq!(unbound["specificity_milli"], json!(1000));

        let negation = metric(&report, ERROR_KIND_NEGATION_FLIP);
        assert_eq!(negation["true_positives"], json!(2));
        assert_eq!(negation["false_positives"], json!(0));
        assert_eq!(negation["true_negatives"], json!(25));
        assert_eq!(negation["false_negatives"], json!(0));
        assert_eq!(negation["sensitivity_milli"], json!(1000));
        assert_eq!(negation["specificity_milli"], json!(1000));
    }

    #[test]
    fn report_is_deterministic_and_verifies() {
        let corpus = synthetic_corpus();
        let first = try_evaluate_corpus(&corpus).expect("first report");
        let second = try_evaluate_corpus(&corpus).expect("second report");
        let public = evaluate_corpus(&corpus);
        assert_eq!(first["report_sha256"], second["report_sha256"]);
        assert_eq!(public["report_sha256"], first["report_sha256"]);
        assert!(verify_validation_report(&first).is_ok());
        assert!(verify_validation_report_with_corpus(&first, &corpus).is_ok());
    }

    #[test]
    fn hash_tamper_is_detected() {
        let corpus = synthetic_corpus();
        let mut report = try_evaluate_corpus(&corpus).expect("report");
        report["metrics"][ERROR_KIND_CHANNEL_SUBSTITUTION]["true_positives"] = json!(99);
        assert!(verify_validation_report(&report).is_err());
    }

    #[test]
    fn count_tamper_is_detected_even_after_rehash() {
        let corpus = synthetic_corpus();
        let mut report = try_evaluate_corpus(&corpus).expect("report");
        report["metrics"][ERROR_KIND_UNBOUND_CLAIM]["true_positives"] = json!(1);
        rehash_report(&mut report);
        assert!(verify_validation_report(&report).is_err());
    }

    #[test]
    fn corpus_binding_tamper_is_detected() {
        let corpus = synthetic_corpus();
        let report = try_evaluate_corpus(&corpus).expect("report");
        let mut wrong_corpus = synthetic_corpus();
        wrong_corpus[0]["case_id"] = json!("gp-clean-999");
        assert!(verify_validation_report_with_corpus(&report, &wrong_corpus).is_err());
    }
}

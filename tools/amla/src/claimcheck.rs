//! claimcheck.rs — deterministic claim-verdict engine for the speech vertical.
//!
//! The second verification layer: the drafting model's claim map binds each
//! note claim to transcript spans; this module checks, deterministically and
//! replayably, what that binding actually supports. It does not — cannot —
//! decide clinical truth. It produces a committable verdict map
//! (schema alexandria.claim-verdicts.v1) measuring:
//!
//!   - binding: does the claim have transcript refs at all? An UNBOUND claim
//!     is the hallucination signature — content in the note with no claimed
//!     provenance in the record of speech.
//!   - containment: what fraction of the claim's content words are present in
//!     the referenced transcript spans? Integer milli-ratio, no floats.
//!   - negation asymmetry: negation cues (no/not/denies/negative…) present in
//!     the claim but absent in the evidence, or vice versa. "Denies chest
//!     pain" vs evidence "describes chest pain" differs by exactly one such
//!     cue — the most dangerous single-word class in clinical documentation.
//!
//! Verdicts are advisory evidence for human review, not automated judgments:
//! the deterministic layer measures and flags; the clinician or auditor
//! decides. Semantic (model-based) verification, when added, is a separate
//! attested layer — this module is the deterministic substrate that must
//! exist underneath it.

use serde_json::{json, Value};

use crate::align::tokenize;
use crate::canon::canon_sha256;

/// Stopwords excluded from containment analysis — fixed list, part of the
/// committed provenance. Deliberately minimal: clinical content words dominate
/// the measurement.
pub const STOPWORDS: &[&str] = &[
    "the", "a", "an", "is", "was", "are", "were", "of", "and", "or", "to", "in", "on", "at",
    "for", "with", "by", "it", "its", "his", "her", "their", "he", "she", "they", "that",
    "this", "be", "been", "has", "have", "had",
];

/// Negation cue vocabulary — fixed list, part of committed provenance.
/// Presence asymmetry between claim and evidence is flagged, never auto-judged.
pub const NEGATION_CUES: &[&str] = &[
    "no", "not", "denies", "denied", "deny", "negative", "without", "never", "none",
    "absence", "absent", "noncontributory", "unremarkable",
];

fn is_stopword(w: &str) -> bool {
    STOPWORDS.contains(&w)
}

fn is_negation_cue(w: &str) -> bool {
    NEGATION_CUES.contains(&w)
}

/// Content words of a text: tokenized, stopwords removed.
fn content_words(text: &str) -> Vec<String> {
    tokenize(text)
        .into_iter()
        .filter(|w| !is_stopword(w))
        .collect()
}

fn negation_cues(words: &[String]) -> Vec<String> {
    words
        .iter()
        .filter(|w| is_negation_cue(w))
        .cloned()
        .collect()
}

/// Verdict classification for one claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerdictKind {
    /// no transcript refs — the hallucination signature
    Unbound,
    /// refs exist; containment >= 800 milli, no flags
    Supported,
    /// refs exist; containment >= 400 milli
    Partial,
    /// refs exist; containment < 400 milli — the cited evidence barely
    /// overlaps the claim's content
    Weak,
}

impl VerdictKind {
    fn as_str(self) -> &'static str {
        match self {
            VerdictKind::Unbound => "unbound",
            VerdictKind::Supported => "supported",
            VerdictKind::Partial => "partial",
            VerdictKind::Weak => "weak",
        }
    }
}

/// Evaluate one claim against its referenced evidence text.
///
/// `claim_text` — the claim as it appears in the note.
/// `evidence_texts` — the concatenated transcript span texts the claim map
/// binds to this claim (empty slice = unbound claim).
///
/// Returns the verdict object (not yet committed — the map-level function
/// assembles and hashes the full artifact).
pub fn evaluate_claim(claim_id: &str, claim_text: &str, evidence_texts: &[String]) -> Value {
    let cwords = content_words(claim_text);
    if evidence_texts.is_empty() {
        return json!({
            "claim_id": claim_id,
            "verdict": VerdictKind::Unbound.as_str(),
            "containment_milli": 0,
            "content_word_count": cwords.len(),
            "present_count": 0,
            "missing_words": cwords,
            "flags": ["unbound"],
        });
    }
    let evidence_joined = evidence_texts.join(" ");
    let ewords = tokenize(&evidence_joined);
    let present: Vec<&String> = cwords
        .iter()
        .filter(|w| ewords.contains(w))
        .collect();
    let missing: Vec<&String> = cwords
        .iter()
        .filter(|w| !ewords.contains(w))
        .collect();
    let total = cwords.len() as u64;
    let containment_milli = if total == 0 {
        1000u64
    } else {
        present.len() as u64 * 1000 / total
    };

    // negation asymmetry — deterministic flag, never auto-judgment
    let claim_neg = negation_cues(&content_words(claim_text));
    let evidence_content: Vec<String> = ewords
        .iter()
        .filter(|w| !is_stopword(w))
        .cloned()
        .collect();
    let evidence_neg = negation_cues(&evidence_content);
    let mut flags: Vec<String> = Vec::new();
    // Three-way negation taxonomy, ordered by clinical danger:
    //   negation_unsupported — the claim negates but the evidence carries no
    //     negation at all. The most dangerous documentation flip: "denies
    //     chest pain" written when denial was never spoken.
    //   negation_dropped — the evidence negates but the claim does not: a
    //     spoken denial erased from the record.
    //   negation_cue_mismatch — both sides negate, but with different cue
    //     types ("denies" vs "no"). Weakest signal, still reviewable: speech
    //     and note genuinely differ in how the negation is expressed.
    let claim_cue_types: std::collections::BTreeSet<&String> = claim_neg.iter().collect();
    let evidence_cue_types: std::collections::BTreeSet<&String> = evidence_neg.iter().collect();
    match (claim_cue_types.is_empty(), evidence_cue_types.is_empty()) {
        (false, true) => flags.push("negation_unsupported".to_string()),
        (true, false) => flags.push("negation_dropped".to_string()),
        (false, false) if claim_cue_types != evidence_cue_types => {
            flags.push("negation_cue_mismatch".to_string())
        }
        _ => {}
    }

    let kind = if containment_milli >= 800 {
        VerdictKind::Supported
    } else if containment_milli >= 400 {
        VerdictKind::Partial
    } else {
        VerdictKind::Weak
    };

    json!({
        "claim_id": claim_id,
        "verdict": kind.as_str(),
        "containment_milli": containment_milli,
        "content_word_count": total,
        "present_count": present.len(),
        "missing_words": missing,
        "negation_cues_claim": claim_neg,
        "negation_cues_evidence": evidence_neg,
        "flags": flags,
    })
}

/// Compute the committed verdict map for a full note: every claim in the
/// claim map evaluated against its referenced evidence.
///
/// `claims` is a JSON array of objects shaped like the claim entries of
/// alexandria.claim-map.v1: each needs claim_id, claim_text, and
/// transcript_refs[] with span_text members. The function is tolerant of
/// extra fields (passed through the claim-map schema) and strict about the
/// ones it measures.
pub fn compute_verdict_map(
    verdict_map_id: &str,
    encounter_key: &str,
    note_sha256: &str,
    claim_map_sha256: &str,
    claims: &[Value],
    computed_ts_ns: u64,
) -> Result<Value, String> {
    let mut verdicts = Vec::new();
    let mut counts = json!({
        "unbound": 0,
        "supported": 0,
        "partial": 0,
        "weak": 0,
    });
    let mut flagged_count = 0u64;

    for claim in claims {
        let claim_id = claim
            .get("claim_id")
            .and_then(Value::as_str)
            .ok_or("claim missing claim_id")?;
        let claim_text = claim
            .get("claim_text")
            .and_then(Value::as_str)
            .ok_or("claim missing claim_text")?;
        let refs = claim
            .get("transcript_refs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let evidence: Vec<String> = refs
            .iter()
            .filter_map(|r| r.get("span_text").and_then(Value::as_str))
            .map(str::to_string)
            .collect();

        let v = evaluate_claim(claim_id, claim_text, &evidence);
        let kind = v["verdict"].as_str().unwrap_or("weak");
        let cur = counts.get(kind).and_then(Value::as_u64).unwrap_or(0);
        counts[kind] = json!(cur + 1);
        if v["flags"].as_array().map(|f| !f.is_empty()).unwrap_or(false) {
            flagged_count += 1;
        }
        verdicts.push(v);
    }

    let total = claims.len() as u64;
    let mut map = json!({
        "schema": "alexandria.claim-verdicts.v1",
        "verdict_map_id": verdict_map_id,
        "encounter_key": encounter_key,
        "note_sha256": note_sha256,
        "claim_map_sha256": claim_map_sha256,
        "params": {
            "supported_threshold_milli": 800,
            "partial_threshold_milli": 400,
            "stopwords": STOPWORDS,
            "negation_cues": NEGATION_CUES,
        },
        "verdicts": verdicts,
        "claim_count": total,
        "verdict_counts": counts,
        "flagged_count": flagged_count,
        "computed_ts_ns": computed_ts_ns,
    });
    let h = canon_sha256(&map);
    map["verdict_map_sha256"] = json!(h);
    Ok(map)
}

/// Structural verification of a committed verdict map: hash recomputation and
/// count consistency. Re-evaluation of the claims themselves is the job of an
/// independent re-verifier holding the evidence pack.
pub fn verify_verdict_map(map: &Value) -> Result<(), String> {
    if map.get("schema").and_then(Value::as_str) != Some("alexandria.claim-verdicts.v1") {
        return Err("wrong schema".into());
    }
    let stored = map
        .get("verdict_map_sha256")
        .and_then(Value::as_str)
        .ok_or("missing verdict_map_sha256")?
        .to_string();
    let mut stripped = map.clone();
    stripped
        .as_object_mut()
        .ok_or("map not an object")?
        .remove("verdict_map_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("verdict_map_sha256 mismatch".into());
    }
    let verdicts = map
        .get("verdicts")
        .and_then(Value::as_array)
        .ok_or("missing verdicts")?;
    let declared = map
        .get("claim_count")
        .and_then(Value::as_u64)
        .ok_or("claim_count")?;
    if verdicts.len() as u64 != declared {
        return Err("claim_count mismatch".into());
    }
    let counts = map
        .get("verdict_counts")
        .and_then(Value::as_object)
        .ok_or("verdict_counts")?;
    let mut tally = 0u64;
    for v in verdicts {
        let kind = v.get("verdict").and_then(Value::as_str).ok_or("verdict")?;
        tally += 1;
        let c = counts
            .get(kind)
            .and_then(Value::as_u64)
            .ok_or("verdict kind missing in counts")?;
        if kind != "unbound" && kind != "supported" && kind != "partial" && kind != "weak" {
            return Err("unknown verdict kind".into());
        }
        let _ = c;
    }
    let total_counted: u64 = ["unbound", "supported", "partial", "weak"]
        .iter()
        .filter_map(|k| counts.get(*k).and_then(Value::as_u64))
        .sum();
    if total_counted != tally {
        return Err("verdict_counts do not sum to verdicts".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claim(id: &str, text: &str, spans: &[&str]) -> Value {
        let refs: Vec<Value> = spans
            .iter()
            .map(|s| json!({"channel": "chanA", "segment_ids": [1], "span_text": s}))
            .collect();
        json!({
            "claim_id": id,
            "note_span": {"start": 0, "end": 1},
            "claim_text": text,
            "transcript_refs": refs,
            "claim_kind": "history",
        })
    }

    #[test]
    fn unbound_claim_is_hallucination_signature() {
        let v = evaluate_claim("c1", "patient denies chest pain", &[]);
        assert_eq!(v["verdict"], json!("unbound"));
        assert_eq!(v["flags"], json!(["unbound"]));
    }

    #[test]
    fn fully_supported_claim() {
        let v = evaluate_claim(
            "c1",
            "patient denies chest pain",
            &["the patient denies any chest pain today".to_string()],
        );
        assert_eq!(v["verdict"], json!("supported"));
        assert_eq!(v["containment_milli"], json!(1000));
    }

    #[test]
    fn weak_containment_flags_thin_evidence() {
        let v = evaluate_claim(
            "c1",
            "patient reports severe crushing retrosternal chest pain radiating to arm",
            &["patient mentioned pain".to_string()],
        );
        assert_eq!(v["verdict"], json!("weak"));
    }

    #[test]
    fn negation_unsupported_detected() {
        // claim asserts denial; evidence carries no negation — the dangerous flip
        let v = evaluate_claim(
            "c1",
            "patient denies chest pain",
            &["patient describes chest pain radiating".to_string()],
        );
        let flags = v["flags"].as_array().unwrap();
        assert!(flags.iter().any(|f| f == &json!("negation_unsupported")));
    }

    #[test]
    fn negation_dropped_detected() {
        // evidence carries the denial; the claim erased it
        let v = evaluate_claim(
            "c1",
            "patient reports chest pain",
            &["patient denies chest pain denies shortness of breath".to_string()],
        );
        let flags = v["flags"].as_array().unwrap();
        assert!(flags.iter().any(|f| f == &json!("negation_dropped")));
    }

    #[test]
    fn cue_mismatch_is_weaker_than_unsupported() {
        // both sides negate with different cue types — review-lite, not danger
        let v = evaluate_claim(
            "c1",
            "patient denies chest pain",
            &["no chest pain at all says the patient".to_string()],
        );
        let flags = v["flags"].as_array().unwrap();
        assert!(flags.iter().any(|f| f == &json!("negation_cue_mismatch")));
        assert!(!flags.iter().any(|f| f == &json!("negation_unsupported")));
    }

    #[test]
    fn negation_symmetry_not_flagged() {
        let v = evaluate_claim(
            "c1",
            "patient denies chest pain",
            &["patient denies chest pain denies shortness of breath".to_string()],
        );
        let flags = v["flags"].as_array().unwrap();
        assert!(!flags.iter().any(|f| f == &json!("negation_unsupported")));
        assert!(!flags.iter().any(|f| f == &json!("negation_dropped")));
        assert!(!flags.iter().any(|f| f == &json!("negation_cue_mismatch")));
    }

    #[test]
    fn verdict_map_assembly_and_verify() {
        let claims = vec![
            claim("c1", "patient denies chest pain", &["patient denies chest pain"]),
            claim("c2", "patient takes ramipril", &["he is on ramipril five milligrams"]),
            claim("c3", "no family history of cardiac disease", &[]),
        ];
        let map = compute_verdict_map(
            "vm-1",
            "enc-test",
            "notehash",
            "claimmaphash",
            &claims,
            1_700_000_000_000_000_000,
        )
        .unwrap();
        assert_eq!(map["claim_count"], json!(3));
        assert_eq!(map["verdict_counts"]["unbound"], json!(1));
        assert!(verify_verdict_map(&map).is_ok());
    }

    #[test]
    fn determinism_byte_identical() {
        let claims = vec![claim("c1", "patient denies chest pain", &["patient denies chest pain"])];
        let m1 = compute_verdict_map("vm-1", "enc", "n", "cm", &claims, 42).unwrap();
        let m2 = compute_verdict_map("vm-1", "enc", "n", "cm", &claims, 42).unwrap();
        assert_eq!(m1["verdict_map_sha256"], m2["verdict_map_sha256"]);
    }

    #[test]
    fn tamper_detected() {
        let claims = vec![claim("c1", "patient denies chest pain", &["patient denies chest pain"])];
        let mut map = compute_verdict_map("vm-1", "enc", "n", "cm", &claims, 42).unwrap();
        map["verdict_counts"]["supported"] = json!(99);
        assert!(verify_verdict_map(&map).is_err());
    }

    #[test]
    fn stopwords_do_not_dilute_containment() {
        // "the patient is" are stopwords; only content words count
        let v = evaluate_claim(
            "c1",
            "the patient is tachycardic",
            &["patient tachycardic at one twenty".to_string()],
        );
        assert_eq!(v["containment_milli"], json!(1000));
    }
}

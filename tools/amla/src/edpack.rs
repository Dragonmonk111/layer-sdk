//! ED protocol packs and local policy.
//!
//! Scores are content, not hard-coded clinical authority. Built-in packs
//! provide deterministic reference arithmetic; a local policy can add custom
//! scores and set local response windows. Every pack is content-hashed into
//! Memory B so "which policy produced this bell?" is always answerable.
//!
//! Clinical content is DRAFT reference material requiring formal clinical
//! validation. Questionnaire scores never clear suicide or safeguarding risk.

use serde_json::{json, Value};
use crate::canon::canon_sha256;
use crate::triage;

pub const ED_PACK_VERSION: &str = "edpack-draft-v001";
pub const ED_POLICY_SCHEMA: &str = "alexandria.ed-policy.v1";

pub fn default_policy() -> Value {
    json!({
        "schema": ED_POLICY_SCHEMA,
        "policy_id": "ed-reference-policy",
        "version": "local-draft-v001",
        "sepsis_window_seconds": 3600,
        "ecg_window_seconds": 600,
        "disabled_protocols": [],
        "custom_scores": [],
        "custom_safety_nets": [],
        "evidence_documents": [],
        "clinical_content_status": "draft-reference-requires-local-clinical-validation"
    })
}

pub fn policy_sha256(policy: &Value) -> String {
    canon_sha256(policy)
}

/// Validate a local policy pack. Unknown local scores fail closed; malformed
/// arithmetic is rejected rather than silently ignored.
pub fn validate_policy(policy: &Value) -> Result<(), String> {
    if policy["schema"] != json!(ED_POLICY_SCHEMA) {
        return Err("policy schema mismatch".into());
    }
    if policy["policy_id"].as_str().unwrap_or("").is_empty() {
        return Err("policy_id required".into());
    }
    if policy["version"].as_str().unwrap_or("").is_empty() {
        return Err("policy version required".into());
    }
    for key in ["sepsis_window_seconds", "ecg_window_seconds"] {
        let n = policy[key].as_u64().ok_or_else(|| format!("{} must be integer", key))?;
        if n == 0 || n > 86400 {
            return Err(format!("{} outside defensible bounds", key));
        }
    }
    let mut ids = std::collections::BTreeSet::new();
    for score in policy["custom_scores"].as_array().cloned().unwrap_or_default() {
        let id = score["score_id"].as_str().ok_or("custom score_id required")?;
        if id.is_empty() || !ids.insert(id.to_string()) {
            return Err("custom score ids must be unique and non-empty".into());
        }
        let items = score["items"].as_array().ok_or("custom score items must be array")?;
        if items.is_empty() {
            return Err("custom score must contain items".into());
        }
        for item in items {
            if item["key"].as_str().unwrap_or("").is_empty() {
                return Err("custom score item key required".into());
            }
            if item.get("equals").is_none() && item.get("bands").is_none() {
                return Err("custom score item needs equals or bands".into());
            }
            for band in item["bands"].as_array().cloned().unwrap_or_default() {
                if band["points"].as_i64().is_none() {
                    return Err("band points must be integer".into());
                }
                if band.get("min").is_none() && band.get("max").is_none() {
                    return Err("numeric band needs min or max".into());
                }
            }
        }
    }
    let mut net_ids = std::collections::BTreeSet::new();
    for net in policy["custom_safety_nets"].as_array().cloned().unwrap_or_default() {
        let id = net["protocol_id"].as_str().ok_or("custom safety-net protocol_id required")?;
        if id.is_empty() || !net_ids.insert(id.to_string()) {
            return Err("custom safety-net ids must be unique and non-empty".into());
        }
        let triggers = net["trigger_patterns"].as_array().ok_or("safety-net trigger_patterns must be array")?;
        if triggers.is_empty() || triggers.iter().any(|p| p.as_str().unwrap_or("").is_empty()) {
            return Err("safety-net trigger_patterns must be non-empty strings".into());
        }
        let items = net["items"].as_array().ok_or("safety-net items must be array")?;
        if items.is_empty() {
            return Err("safety-net must contain items".into());
        }
        for item in items {
            if item["item_id"].as_str().unwrap_or("").is_empty() {
                return Err("safety-net item_id required".into());
            }
            if !matches!(item["criticality"].as_str(), Some("red_flag") | Some("important")) {
                return Err("safety-net criticality must be red_flag or important".into());
            }
            match item["kind"].as_str() {
                Some("task") => {
                    if item["keys"].as_array().map(|k| k.is_empty()).unwrap_or(true) {
                        return Err("task item requires keys".into());
                    }
                }
                Some("narrative") => {
                    if item["patterns"].as_array().map(|p| p.is_empty()).unwrap_or(true) {
                        return Err("narrative item requires patterns".into());
                    }
                }
                Some("observation") => {
                    if item["key"].as_str().unwrap_or("").is_empty() {
                        return Err("observation item requires key".into());
                    }
                }
                _ => return Err("safety-net item kind must be task, narrative or observation".into()),
            }
            if item.get("window_seconds").is_some() {
                let w = item["window_seconds"].as_u64().ok_or("window_seconds must be integer")?;
                if w == 0 || w > 86400 {
                    return Err("safety-net window outside bounds".into());
                }
            }
        }
    }
    for doc in policy["evidence_documents"].as_array().cloned().unwrap_or_default() {
        if doc["doc_id"].as_str().unwrap_or("").is_empty() || doc["content"].as_str().unwrap_or("").is_empty() {
            return Err("evidence documents require doc_id and content".into());
        }
    }
    Ok(())
}

pub fn sepsis_window_seconds(policy: &Value) -> u64 {
    policy["sepsis_window_seconds"].as_u64().unwrap_or(3600)
}

pub fn ecg_window_seconds(policy: &Value) -> u64 {
    policy["ecg_window_seconds"].as_u64().unwrap_or(600)
}

pub fn protocol_enabled(policy: &Value, protocol_id: &str) -> bool {
    !policy["disabled_protocols"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .any(|p| p == protocol_id)
}

fn vitals(obs: &Value) -> &Value {
    &obs["vitals"]
}

fn gcs_parts(obs: &Value) -> Option<(u64, u64, u64)> {
    let g = &obs["gcs"];
    Some((
        g["eye"].as_u64()?,
        g["verbal"].as_u64()?,
        g["motor"].as_u64()?,
    ))
}

pub fn compute_gcs(obs: &Value) -> Option<u64> {
    let (e, v, m) = gcs_parts(obs)?;
    if !(1..=4).contains(&e) || !(1..=5).contains(&v) || !(1..=6).contains(&m) {
        return None;
    }
    Some(e + v + m)
}

fn altered_mentation(obs: &Value) -> Option<bool> {
    if let Some(g) = compute_gcs(obs) {
        return Some(g < 15);
    }
    vitals(obs)["acvpu"].as_str().map(|a| a != "alert")
}

/// qSOFA: RR >=22, SBP <=100, altered mentation; one point each.
pub fn compute_qsofa(obs: &Value) -> Option<u64> {
    let rr = vitals(obs)["respiration_rate"].as_u64()?;
    let sbp = vitals(obs)["systolic_bp"].as_u64()?;
    let altered = altered_mentation(obs)?;
    Some((rr >= 22) as u64 + (sbp <= 100) as u64 + altered as u64)
}

/// CURB-65 using integer tenths for urea (75 = 7.5 mmol/L).
pub fn compute_curb65(obs: &Value) -> Option<u64> {
    let age = obs["age"].as_u64()?;
    let urea_tenths = obs["urea_tenths_mmol"].as_u64()?;
    let rr = vitals(obs)["respiration_rate"].as_u64()?;
    let sbp = vitals(obs)["systolic_bp"].as_u64()?;
    let dbp = vitals(obs)["diastolic_bp"].as_u64()?;
    let confusion = obs["new_confusion"].as_bool().or_else(|| altered_mentation(obs))?;
    Some(
        confusion as u64
            + (urea_tenths > 70) as u64
            + (rr >= 30) as u64
            + (sbp < 90 || dbp <= 60) as u64
            + (age >= 65) as u64,
    )
}

pub fn questionnaire_score(instrument: &str, items: &[Value]) -> Result<Value, String> {
    let expected = match instrument {
        "phq9" => 9,
        "gad7" => 7,
        _ => return Err("unsupported questionnaire instrument".into()),
    };
    if items.len() != expected {
        return Err(format!("{} requires {} items", instrument, expected));
    }
    let mut total = 0u64;
    for item in items {
        let n = item.as_u64().ok_or("questionnaire items must be integers")?;
        if n > 3 {
            return Err("questionnaire items must be in 0..=3".into());
        }
        total += n;
    }
    let band = match (instrument, total) {
        ("phq9", 0..=4) => "minimal",
        ("phq9", 5..=9) => "mild",
        ("phq9", 10..=14) => "moderate",
        ("phq9", 15..=19) => "moderately-severe",
        ("phq9", _) => "severe",
        (_, 0..=4) => "minimal",
        (_, 5..=9) => "mild",
        (_, 10..=14) => "moderate",
        _ => "severe",
    };
    let safety_signal = instrument == "phq9" && items[8].as_u64().unwrap_or(0) > 0;
    Ok(json!({
        "instrument": instrument,
        "computed": total,
        "band": band,
        "safety_signal": safety_signal,
        "item_9": if instrument == "phq9" { items[8].clone() } else { Value::Null },
        "score_does_not_clear_suicide_or_safeguarding_risk": true,
    }))
}

fn news2_band(score: u64) -> &'static str {
    if score >= 7 { "high" } else if score >= 5 { "medium" } else if score >= 1 { "low" } else { "zero" }
}

fn built_in_scores(obs: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let complete_news2 = ["respiration_rate", "spo2", "on_oxygen", "systolic_bp", "pulse", "acvpu", "temperature_decideg"]
        .iter().all(|k| !vitals(obs)[*k].is_null());
    if complete_news2 {
        let score = triage::compute_news2(vitals(obs));
        out.push(json!({
            "score_id": "news2", "computed": score, "band": news2_band(score),
            "content_version": triage::NEWS2_VERSION,
        }));
        if let Some(score) = compute_qsofa(obs) {
            out.push(json!({
                "score_id": "qsofa", "computed": score,
                "band": if score >= 2 { "higher-risk-signal" } else { "below-two-not-clearance" },
                "score_does_not_exclude_sepsis": true,
            }));
        }
    }
    if let Some(score) = compute_gcs(obs) {
        out.push(json!({
            "score_id": "gcs", "computed": score,
            "band": if score <= 8 { "severe-airway-risk" } else if score <= 12 { "moderate" } else { "mild" },
            "components": obs["gcs"],
        }));
    }
    if let Some(score) = compute_curb65(obs) {
        out.push(json!({
            "score_id": "curb65", "computed": score,
            "band": if score >= 3 { "high" } else if score == 2 { "moderate" } else { "low" },
        }));
    }
    for instrument in ["phq9", "gad7"] {
        if let Some(items) = obs["questionnaires"][instrument].as_array() {
            if let Ok(mut result) = questionnaire_score(instrument, items) {
                result["score_id"] = json!(instrument);
                out.push(result);
            }
        }
    }
    out
}

fn obs_value(obs: &Value, key: &str) -> Option<Value> {
    match key {
        "age" | "urea_tenths_mmol" | "new_confusion" => obs.get(key).cloned(),
        "gcs_total" => compute_gcs(obs).map(|v| json!(v)),
        _ => vitals(obs).get(key).cloned(),
    }
}

fn custom_score(obs: &Value, definition: &Value) -> Value {
    let id = definition["score_id"].as_str().unwrap_or("custom");
    let mut total = 0i64;
    let mut contributions = Vec::new();
    for item in definition["items"].as_array().cloned().unwrap_or_default() {
        let key = item["key"].as_str().unwrap_or("");
        let Some(value) = obs_value(obs, key) else {
            return json!({"score_id": id, "verdict": "unavailable", "missing_input": key});
        };
        let mut points = 0i64;
        let mut matched = false;
        if let Some(expected) = item.get("equals") {
            if value == *expected {
                points = item["points"].as_i64().unwrap_or(0);
                matched = true;
            }
        }
        if let Some(number) = value.as_i64() {
            for band in item["bands"].as_array().cloned().unwrap_or_default() {
                let min_ok = band["min"].as_i64().map(|m| number >= m).unwrap_or(true);
                let max_ok = band["max"].as_i64().map(|m| number <= m).unwrap_or(true);
                if min_ok && max_ok {
                    points += band["points"].as_i64().unwrap_or(0);
                    matched = true;
                }
            }
        }
        if matched {
            total += points;
        }
        contributions.push(json!({"key": key, "value": value, "points": if matched { points } else { 0 }}));
    }
    let mut band_name = Value::Null;
    for band in definition["bands"].as_array().cloned().unwrap_or_default() {
        let min_ok = band["min"].as_i64().map(|m| total >= m).unwrap_or(true);
        let max_ok = band["max"].as_i64().map(|m| total <= m).unwrap_or(true);
        if min_ok && max_ok {
            band_name = band["name"].clone();
            break;
        }
    }
    json!({"score_id": id, "computed": total, "band": band_name, "contributions": contributions})
}

/// Compute every available built-in and local score, and verify any documented
/// counterpart by recomputation. Missing inputs produce "unavailable", never
/// a reassuring zero.
pub fn score_all(obs: &Value, policy: &Value) -> Vec<Value> {
    let mut out = built_in_scores(obs);
    for definition in policy["custom_scores"].as_array().cloned().unwrap_or_default() {
        out.push(custom_score(obs, &definition));
    }
    let documented = &obs["documented_scores"];
    for score in &mut out {
        let id = score["score_id"].as_str().unwrap_or("");
        let doc = documented[id].as_i64();
        score["documented"] = json!(doc);
        score["verdict"] = match (score.get("computed").and_then(Value::as_i64), doc) {
            (None, _) => json!("unavailable"),
            (_, None) => json!("no-score-documented"),
            (Some(c), Some(d)) if c == d => json!("score-verified"),
            _ => json!("score-mismatch"),
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs() -> Value {
        json!({
            "age": 72,
            "urea_tenths_mmol": 96,
            "new_confusion": true,
            "gcs": {"eye": 3, "verbal": 4, "motor": 6},
            "vitals": {
                "respiration_rate": 30, "spo2": 92, "on_oxygen": true,
                "systolic_bp": 88, "diastolic_bp": 55, "pulse": 120,
                "acvpu": "alert", "temperature_decideg": 390
            }
        })
    }

    #[test]
    fn additional_score_arithmetic() {
        let o = obs();
        assert_eq!(compute_gcs(&o), Some(13));
        assert_eq!(compute_qsofa(&o), Some(3));
        assert_eq!(compute_curb65(&o), Some(5));
    }

    #[test]
    fn questionnaire_item_nine_never_hidden_by_total() {
        let q = questionnaire_score("phq9", &vec![json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(1)]).unwrap();
        assert_eq!(q["computed"], json!(1));
        assert_eq!(q["band"], json!("minimal"));
        assert_eq!(q["safety_signal"], json!(true));
        assert_eq!(q["score_does_not_clear_suicide_or_safeguarding_risk"], json!(true));
    }

    #[test]
    fn documented_score_mismatch_detected() {
        let mut o = obs();
        o["documented_scores"] = json!({"qsofa": 1, "gcs": 13});
        let scores = score_all(&o, &default_policy());
        let q = scores.iter().find(|s| s["score_id"] == json!("qsofa")).unwrap();
        let g = scores.iter().find(|s| s["score_id"] == json!("gcs")).unwrap();
        assert_eq!(q["verdict"], json!("score-mismatch"));
        assert_eq!(g["verdict"], json!("score-verified"));
    }

    #[test]
    fn local_custom_score_is_deterministic() {
        let mut p = default_policy();
        p["custom_scores"] = json!([{
            "score_id": "local-elder-risk", "items": [
                {"key": "age", "bands": [{"min": 65, "points": 1}]},
                {"key": "systolic_bp", "bands": [{"max": 100, "points": 2}]}
            ],
            "bands": [{"min": 3, "name": "high"}]
        }]);
        validate_policy(&p).unwrap();
        let scores = score_all(&obs(), &p);
        let custom = scores.iter().find(|s| s["score_id"] == json!("local-elder-risk")).unwrap();
        assert_eq!(custom["computed"], json!(3));
        assert_eq!(custom["band"], json!("high"));
        assert_eq!(score_all(&obs(), &p), scores);
    }

    #[test]
    fn malformed_policy_fails_closed() {
        let mut p = default_policy();
        p["custom_scores"] = json!([{"score_id": "bad", "items": [{"key": "age"}]}]);
        assert!(validate_policy(&p).is_err());
        let mut p2 = default_policy();
        p2["sepsis_window_seconds"] = json!(0);
        assert!(validate_policy(&p2).is_err());
    }

    #[test]
    fn policy_identity_changes_with_content() {
        let a = default_policy();
        let mut b = a.clone();
        b["ecg_window_seconds"] = json!(900);
        assert_ne!(policy_sha256(&a), policy_sha256(&b));
    }
}

//! Bundle event schema — identical to the Python demo's make_event:
//! {seq, type, ts_ns, payload_sha256, payload, sig}, where sig signs
//! canon({seq, type, ts_ns, payload_sha256}).

use crate::canon::{canon, canon_sha256, sha256_hex, sign_hex};
use crate::patient::evaluate;
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};

pub fn make_event(priv_key: &SigningKey, seq: u64, etype: &str, payload: &Value) -> Value {
    let ts_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    make_event_at(priv_key, seq, etype, payload, ts_ns)
}

/// Deterministic variant for tests: explicit timestamp.
pub fn make_event_at(
    priv_key: &SigningKey,
    seq: u64,
    etype: &str,
    payload: &Value,
    ts_ns: u64,
) -> Value {
    let payload_hash = canon_sha256(payload);
    let sig_input = json!({
        "seq": seq,
        "type": etype,
        "ts_ns": ts_ns,
        "payload_sha256": payload_hash,
    });
    let sig = sign_hex(priv_key, &canon(&sig_input));
    json!({
        "seq": seq,
        "type": etype,
        "ts_ns": ts_ns,
        "payload_sha256": payload_hash,
        "payload": payload,
        "sig": sig,
    })
}

pub fn base_events(case: &Value, priv_key: &SigningKey) -> Vec<Value> {
    // the stream event commits the EFFECTIVE stream view: identical bytes to
    // the raw wide stream for legacy cases (preserving byte-compat), but
    // materialized for series-only cases so bundle production cannot panic.
    // Corrections/gaps resolve through the same semantics the pack consumes.
    let eff_case = crate::patient::case_with_effective_stream(case);
    let stream = &eff_case["stream"];
    let alerts = evaluate(case);
    let mut events = vec![
        make_event(
            priv_key,
            0,
            "case",
            &json!({
                "case_id": case["case_id"],
                "case_sha256": canon_sha256(case),
            }),
        ),
        make_event(
            priv_key,
            1,
            "stream",
            &json!({
                "n_points": stream.as_array().map(|a| a.len()).unwrap_or(0),
                "stream_sha256": canon_sha256(stream),
                "hours": stream.as_array().map(|rows| rows.iter()
                    .map(|p| p["hour"].clone()).collect::<Vec<_>>()).unwrap_or_default(),
            }),
        ),
    ];
    let mut seq = 2u64;
    if alerts.is_empty() {
        events.push(make_event(
            priv_key,
            seq,
            "no_alert",
            &json!({"reason": "trends within bounds"}),
        ));
        seq += 1;
    }
    for (priority, rule, reason) in &alerts {
        events.push(make_event(
            priv_key,
            seq,
            "alert",
            &json!({
                "priority": priority,
                "rule": rule,
                "reasons": [reason],
            }),
        ));
        seq += 1;
    }
    // retrieve + output events mirror the demo's structure (the alexandria
    // pack event carries the literature commitments in detail).
    let retrieved: Vec<String> = alerts
        .iter()
        .flat_map(|(_, rule, _)| match *rule {
            "k_severe" | "k_trend" => vec!["hyperkalemia-management.md"],
            "oliguria_trend" | "cr_trend" => vec!["aki-kdigo.md"],
            "fluid_overload" => vec!["fluid-stewardship.md"],
            _ => vec![],
        })
        .map(|s| s.to_string())
        .collect();
    let mut dedup = retrieved.clone();
    dedup.sort();
    dedup.dedup();
    let docs: Vec<Value> = dedup
        .iter()
        .map(|name| {
            let path = crate::corpus_dir().join(name);
            let body = crate::canon::read_text_normalized(&path).unwrap_or_default();
            json!({"doc_id": name, "doc_sha256": sha256_hex(body.as_bytes()), "score": 1})
        })
        .collect();
    events.push(make_event(
        priv_key,
        seq,
        "retrieve",
        &json!({
            "query_sha256": sha256_hex(case["narrative"].as_str().unwrap_or("").as_bytes()),
            "docs": docs,
        }),
    ));
    seq += 1;
    events.push(make_event(
        priv_key,
        seq,
        "output",
        &json!({
            "output_sha256": sha256_hex(alert_narrative(case).as_bytes()),
        }),
    ));
    events
}

pub fn alert_narrative(case: &Value) -> String {
    let alerts = evaluate(case);
    if alerts.is_empty() {
        return "No alert: trends within expected bounds.".to_string();
    }
    let mut lines = vec![format!(
        "[{}] {} — {}",
        alerts[0].0,
        case["case_id"].as_str().unwrap_or(""),
        case["scenario"].as_str().unwrap_or("")
    )];
    for (_, rule, reason) in &alerts {
        lines.push(format!("  ({rule}) {reason}"));
    }
    lines.push(
        "Literature attached with provenance; every value above is \
                committed in the evidence bundle. Clinician decides."
            .to_string(),
    );
    lines.join("\n")
}

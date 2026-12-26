//! Clinician-audit artifact — the accountability layer of the copilot loop.
//!
//! The copilot verdict says what the consultation LOOKS LIKE. The audit says
//! what the consultation COVERED: for every triggered protocol, which
//! checklist items were resolved (positively or negatively — both are
//! coverage) and which were never addressed at encounter close. Unaddressed
//! red-flag items are omissions-in-fact: the conversation ended with a
//! guideline-mandated question unasked.
//!
//! Epistemic honesty, committed in the artifact itself: coverage is a property
//! of the TRANSCRIPT, not of the clinician's competence. A clinician may hold
//! knowledge never verbalised; the audit cannot see it. What the audit proves
//! is narrower and stronger: the documented record either contains the
//! exclusion or it does not — and in medicine, what is not documented did not
//! happen.
//!
//! Everything deterministic: integer milli scoring, canonical JSON hashing,
//! no clocks, no randomness. `verify_audit` recomputes coverage independently
//! from the verdict content — the artifact is evidence, not testimony.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const AUDIT_SCHEMA: &str = "alexandria.consult-audit.v1";
pub const AUDIT_RULES_VERSION: &str = "ca-v001";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn canonical_json(v: &Value) -> String {
    // deterministic serialisation: object keys sorted, no whitespace
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .iter()
                .map(|k| format!("{}:{}", serde_json::to_string(k).unwrap(), canonical_json(&m[*k])))
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        Value::Array(a) => {
            let inner: Vec<String> = a.iter().map(canonical_json).collect();
            format!("[{}]", inner.join(","))
        }
        other => serde_json::to_string(other).unwrap(),
    }
}

/// Core coverage computation, shared by build and verify. Returns per-protocol
/// coverage rows plus the aggregate omission list. Pure function of the
/// verdict's committed content.
fn compute_coverage(verdict: &Value) -> (Vec<Value>, Vec<Value>, u64, u64) {
    let mut rows = Vec::new();
    let mut omissions = Vec::new();
    let mut total_items = 0u64;
    let mut resolved_items = 0u64;

    let protocols = verdict["triggered_protocols"].as_array().cloned().unwrap_or_default();
    for pe in &protocols {
        let pid = pe["protocol_id"].as_str().unwrap_or("").to_string();
        let items = pe["items"].as_array().cloned().unwrap_or_default();
        let mut resolved = 0u64;
        let mut unresolved_red = Vec::new();
        let mut unresolved_other = Vec::new();
        for it in &items {
            total_items += 1;
            let addressed = it["addressed"] == json!(true);
            if addressed {
                resolved += 1;
                resolved_items += 1;
            } else {
                let entry = json!({
                    "item_id": it["item_id"],
                    "ask_text": it["ask_text"],
                    "criticality": it["criticality"],
                    "protocol_id": pid,
                });
                if it["criticality"] == json!("red_flag") {
                    unresolved_red.push(entry);
                } else {
                    unresolved_other.push(entry);
                }
            }
        }
        let total = items.len() as u64;
        let coverage_milli = if total == 0 { 1000 } else { resolved * 1000 / total };
        rows.push(json!({
            "protocol_id": pid,
            "items_total": total,
            "items_resolved": resolved,
            "coverage_milli": coverage_milli,
            "unresolved_red_flags": unresolved_red,
            "unresolved_other": unresolved_other,
        }));
        for it in &items {
            if it["addressed"] != json!(true) {
                omissions.push(json!({
                    "item_id": it["item_id"],
                    "ask_text": it["ask_text"],
                    "criticality": it["criticality"],
                    "protocol_id": pid,
                }));
            }
        }
    }
    (rows, omissions, total_items, resolved_items)
}

/// Build the audit artifact from a final copilot verdict.
pub fn build_audit(verdict: &Value, computed_ts_ns: u64) -> Value {
    let (rows, omissions, total_items, resolved_items) = compute_coverage(verdict);
    let coverage_milli = if total_items == 0 {
        1000
    } else {
        resolved_items * 1000 / total_items
    };
    let red_omissions = omissions
        .iter()
        .filter(|o| o["criticality"] == json!("red_flag"))
        .count() as u64;
    let bells = verdict["bells"].as_array().cloned().unwrap_or_default();
    let open_critical_bells = bells
        .iter()
        .filter(|b| {
            b["severity"] == json!("critical")
                && (b["rule"] == json!("unaddressed_red_flags_open")
                    || b["rule"] == json!("plan_without_exclusion"))
        })
        .count() as u64;

    let mut artifact = json!({
        "schema": AUDIT_SCHEMA,
        "audit_rules_version": AUDIT_RULES_VERSION,
        "checklist_version": verdict["checklist_version"],
        "encounter_key": verdict["encounter_key"],
        "verdict_sha256": sha256_hex(canonical_json(&strip_volatile(verdict)).as_bytes()),
        "segment_count": verdict["segment_count"],
        "protocol_coverage": rows,
        "omissions": omissions,
        "summary": {
            "items_total": total_items,
            "items_resolved": resolved_items,
            "coverage_milli": coverage_milli,
            "red_flag_omissions": red_omissions,
            "bells_total": bells.len() as u64,
            "open_critical_bells": open_critical_bells,
        },
        "epistemic_scope": "coverage-of-record: measures what the transcript contains, not clinician knowledge or clinical correctness; undocumented care is indistinguishable from absent care",
        "computed_ts_ns": computed_ts_ns,
    });
    let content_hash = sha256_hex(canonical_json(&artifact).as_bytes());
    artifact["audit_sha256"] = json!(content_hash);
    artifact
}

/// Fields excluded from the verdict hash binding — volatile or self-referential.
fn strip_volatile(v: &Value) -> Value {
    let mut c = v.clone();
    if let Some(m) = c.as_object_mut() {
        m.remove("verdict_sha256");
    }
    c
}

/// Independently verify an audit artifact: recompute coverage from the
/// supplied verdict, recompute the hash chain, confirm the artifact's claims
/// are arithmetic rather than assertion.
pub fn verify_audit(artifact: &Value, verdict: &Value) -> Result<(), String> {
    if artifact["schema"] != json!(AUDIT_SCHEMA) {
        return Err("schema mismatch".into());
    }
    let (rows, omissions, total, resolved) = compute_coverage(verdict);
    if artifact["protocol_coverage"] != json!(rows) {
        return Err("protocol coverage does not recompute from verdict".into());
    }
    if artifact["omissions"] != json!(omissions) {
        return Err("omissions do not recompute from verdict".into());
    }
    let s = &artifact["summary"];
    if s["items_total"] != json!(total) || s["items_resolved"] != json!(resolved) {
        return Err("summary counts do not recompute".into());
    }
    let expect_verdict_hash = sha256_hex(canonical_json(&strip_volatile(verdict)).as_bytes());
    if artifact["verdict_sha256"] != json!(expect_verdict_hash) {
        return Err("verdict binding hash mismatch".into());
    }
    let mut stripped = artifact.clone();
    if let Some(m) = stripped.as_object_mut() {
        m.remove("audit_sha256");
    }
    let expect_audit = sha256_hex(canonical_json(&stripped).as_bytes());
    if artifact["audit_sha256"] != json!(expect_audit) {
        return Err("audit content hash mismatch".into());
    }
    Ok(())
}

/// Render the audit as a self-contained HTML visualizer — the clinician's
/// on-the-spot surface. No external assets, no network, printable.
pub fn render_audit_html(artifact: &Value, verdict: &Value) -> String {
    let s = &artifact["summary"];
    let coverage = s["coverage_milli"].as_u64().unwrap_or(0);
    let pic_pos = verdict["picture"]["positive_symptoms"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();
    let pic_neg = verdict["picture"]["negated_symptoms"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(", "))
        .unwrap_or_default();

    let mut proto_rows = String::new();
    for row in artifact["protocol_coverage"].as_array().cloned().unwrap_or_default() {
        let cov = row["coverage_milli"].as_u64().unwrap_or(0);
        let colour = if cov == 1000 { "#1a7f4b" } else if cov >= 500 { "#b07800" } else { "#b02318" };
        proto_rows.push_str(&format!(
            "<tr><td>{}</td><td>{}/{}</td><td style='color:{};font-weight:bold'>{}.{:03}%</td></tr>\n",
            row["protocol_id"].as_str().unwrap_or(""),
            row["items_resolved"].as_u64().unwrap_or(0),
            row["items_total"].as_u64().unwrap_or(0),
            colour,
            cov / 10,
            cov % 10,
        ));
    }

    let mut omission_rows = String::new();
    for o in artifact["omissions"].as_array().cloned().unwrap_or_default() {
        let crit = o["criticality"].as_str().unwrap_or("");
        let colour = if crit == "red_flag" { "#b02318" } else { "#b07800" };
        omission_rows.push_str(&format!(
            "<tr><td style='color:{};font-weight:bold'>{}</td><td>{}</td><td>{}</td></tr>\n",
            colour,
            crit,
            o["ask_text"].as_str().unwrap_or(""),
            o["protocol_id"].as_str().unwrap_or(""),
        ));
    }

    let mut bell_rows = String::new();
    for b in verdict["bells"].as_array().cloned().unwrap_or_default() {
        let sev = b["severity"].as_str().unwrap_or("");
        let colour = if sev == "critical" { "#b02318" } else { "#b07800" };
        bell_rows.push_str(&format!(
            "<tr><td style='color:{};font-weight:bold'>{}</td><td>{}</td><td>{}</td></tr>\n",
            colour,
            sev,
            b["rule"].as_str().unwrap_or(""),
            b["reason"].as_str().unwrap_or(""),
        ));
    }

    format!(
        r#"<!DOCTYPE html>
<html><head><meta charset="utf-8"><title>Dimitrex Consultation Audit — {enc}</title>
<style>
body{{font-family:Georgia,serif;max-width:900px;margin:2em auto;padding:0 1em;color:#1c1c1c;background:#fafaf7}}
h1{{font-size:1.6em;border-bottom:2px solid #2c2c2c;padding-bottom:.3em}}
h2{{font-size:1.15em;margin-top:1.6em;color:#2c2c2c}}
table{{border-collapse:collapse;width:100%;margin:.5em 0}}
td,th{{border:1px solid #ccc;padding:.45em .7em;text-align:left;font-size:.92em}}
th{{background:#efeee7}}
.seal{{font-family:monospace;font-size:.75em;color:#555;word-break:break-all;background:#efeee7;padding:.8em;border-radius:4px}}
.scope{{font-size:.85em;color:#666;font-style:italic;margin-top:2em;border-top:1px solid #ccc;padding-top:.8em}}
.bignum{{font-size:2.4em;font-weight:bold}}
</style></head><body>
<h1>Dimitrex — Consultation Audit — {enc}</h1>
<p><span class="bignum">{cov_major}.{cov_minor}%</span> checklist coverage &nbsp;·&nbsp; {resolved}/{total} items resolved &nbsp;·&nbsp; {redom} red-flag omission(s) &nbsp;·&nbsp; {nbells} bell(s)</p>
<h2>Clinical picture at close</h2>
<p><b>Positive:</b> {pos}<br><b>Excluded:</b> {neg}</p>
<h2>Protocol coverage</h2>
<table><tr><th>Protocol</th><th>Resolved</th><th>Coverage</th></tr>
{protos}</table>
<h2>Omissions — guideline items never addressed</h2>
<table><tr><th>Criticality</th><th>Question</th><th>Protocol</th></tr>
{omissions}</table>
<h2>Bells</h2>
<table><tr><th>Severity</th><th>Rule</th><th>Reason</th></tr>
{bells}</table>
<h2>Verification seal</h2>
<div class="seal">audit_sha256: {ahash}<br>verdict_sha256: {vhash}<br>checklist: {cfv} · audit rules: {arv}</div>
<p class="scope">{scope}</p>
</body></html>"#,
        enc = artifact["encounter_key"].as_str().unwrap_or(""),
        cov_major = coverage / 10,
        cov_minor = coverage % 10,
        resolved = s["items_resolved"].as_u64().unwrap_or(0),
        total = s["items_total"].as_u64().unwrap_or(0),
        redom = s["red_flag_omissions"].as_u64().unwrap_or(0),
        nbells = s["bells_total"].as_u64().unwrap_or(0),
        pos = if pic_pos.is_empty() { "—".to_string() } else { pic_pos },
        neg = if pic_neg.is_empty() { "—".to_string() } else { pic_neg },
        protos = proto_rows,
        omissions = if omission_rows.is_empty() { "<tr><td colspan='3'>none — all items addressed</td></tr>".to_string() } else { omission_rows },
        bells = if bell_rows.is_empty() { "<tr><td colspan='3'>no bells fired</td></tr>".to_string() } else { bell_rows },
        ahash = artifact["audit_sha256"].as_str().unwrap_or(""),
        vhash = artifact["verdict_sha256"].as_str().unwrap_or(""),
        cfv = artifact["checklist_version"].as_str().unwrap_or(""),
        arv = artifact["audit_rules_version"].as_str().unwrap_or(""),
        scope = artifact["epistemic_scope"].as_str().unwrap_or(""),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo_verdict() -> Value {
        // synthesised final-state verdict shape matching copilot output
        json!({
            "schema": "alexandria.consult-verdict.v1",
            "verdict_id": "v-test",
            "encounter_key": "enc-test",
            "segment_count": 5,
            "picture": {
                "positive_symptoms": ["headache"],
                "negated_symptoms": ["fever", "visual_changes"],
                "plan_actions_present": true,
            },
            "triggered_protocols": [{
                "protocol_id": "headache-red-flags",
                "items_addressed": 6,
                "outstanding_red_flags": 1,
                "items": [
                    {"item_id": "visual-disturbance", "ask_text": "Any visual changes?", "criticality": "red_flag", "addressed": true},
                    {"item_id": "fever-systemic", "ask_text": "Any fever?", "criticality": "red_flag", "addressed": true},
                    {"item_id": "cancer-history", "ask_text": "Any history of cancer?", "criticality": "red_flag", "addressed": false},
                    {"item_id": "age-new-onset", "ask_text": "New headache pattern?", "criticality": "important", "addressed": true},
                ],
            }],
            "suggested_questions": [],
            "bells": [
                {"bell_id": "bell-001", "rule": "red_flag_pattern_present", "severity": "critical", "reason": "morning pattern"},
            ],
            "bell_count": 1,
            "checklist_version": CHECKLIST_VERSION_STUB,
            "bell_rules_version": "cb-v001",
            "computed_ts_ns": 1,
        })
    }
    const CHECKLIST_VERSION_STUB: &str = "cf-v001";

    #[test]
    fn audit_coverage_arithmetic() {
        let v = demo_verdict();
        let a = build_audit(&v, 42);
        // 3 of 4 items addressed → 750 milli
        assert_eq!(a["summary"]["items_total"], json!(4));
        assert_eq!(a["summary"]["items_resolved"], json!(3));
        assert_eq!(a["summary"]["coverage_milli"], json!(750));
        // cancer-history is the one omission, and it is a red flag
        assert_eq!(a["omissions"].as_array().unwrap().len(), 1);
        assert_eq!(a["omissions"][0]["item_id"], json!("cancer-history"));
        assert_eq!(a["summary"]["red_flag_omissions"], json!(1));
    }

    #[test]
    fn verify_roundtrip_and_tamper() {
        let v = demo_verdict();
        let a = build_audit(&v, 42);
        verify_audit(&a, &v).expect("honest artifact verifies");

        // tamper: erase the omission — must fail
        let mut bad = a.clone();
        bad["omissions"] = json!([]);
        assert!(verify_audit(&bad, &v).is_err());

        // tamper: inflate coverage — must fail
        let mut bad2 = a.clone();
        bad2["summary"]["coverage_milli"] = json!(1000);
        assert!(verify_audit(&bad2, &v).is_err());

        // tamper: rehash after tampering — STILL fails because coverage
        // recompute is independent of the hash chain
        let mut bad3 = a.clone();
        bad3["omissions"] = json!([]);
        let mut stripped = bad3.clone();
        stripped.as_object_mut().unwrap().remove("audit_sha256");
        bad3["audit_sha256"] = json!(sha256_hex(canonical_json(&stripped).as_bytes()));
        assert!(verify_audit(&bad3, &v).is_err());
    }

    #[test]
    fn html_renders_self_contained() {
        let v = demo_verdict();
        let a = build_audit(&v, 42);
        let html = render_audit_html(&a, &v);
        assert!(html.contains("75.0%"));
        assert!(html.contains("cancer-history") || html.contains("Any history of cancer?"));
        assert!(html.contains("audit_sha256"));
        assert!(!html.contains("http://") && !html.contains("https://"), "no external assets");
    }
}

//! Streaming ED companion — observations, narrative, orders, results and disposition.
//!
//! Memory A: the raw event ledger, hash-chained in arrival order.
//! Memory B: committed protocol packs, local policy and guideline corpus.
//! Memory C: the evolving verdict chain — what was known, suggested and rung.
//!
//! The companion verifies safety-net coverage and clocks; it does not declare
//! diagnoses. Narrative coverage means "documented in the record", not that
//! the underlying clinical judgement was correct. All pathway content is draft
//! reference material pending local clinical validation.

use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use crate::canon::canon_sha256;
use crate::{concept, consultpack, edpack, triage};

pub const ED_SNAPSHOT_SCHEMA: &str = "alexandria.ed-snapshot.v1";
pub const ED_AUDIT_SCHEMA: &str = "alexandria.ed-audit.v1";
pub const ED_RULES_VERSION: &str = "edcopilot-draft-v001";

#[derive(Clone)]
struct EdState {
    ts: u64,
    obs: Value,
    narrative: String,
    interventions: BTreeMap<String, u64>,
    tasks: BTreeMap<String, (String, u64)>,
    response_ts: Option<u64>,
    sepsis_flag_ts: Option<u64>,
    disposition: Option<Value>,
    presentation_ts: BTreeMap<String, u64>,
    event_head: String,
    event_count: u64,
}

impl EdState {
    fn new() -> Self {
        Self {
            ts: 0,
            obs: json!({"vitals": {}, "questionnaires": {}, "documented_scores": {}}),
            narrative: String::new(),
            interventions: BTreeMap::new(),
            tasks: BTreeMap::new(),
            response_ts: None,
            sepsis_flag_ts: None,
            disposition: None,
            presentation_ts: BTreeMap::new(),
            event_head: "GENESIS".into(),
            event_count: 0,
        }
    }

    fn note_presentations(&mut self, ts: u64, policy: &Value) {
        let lower = self.narrative.to_lowercase();
        let mental_questionnaire = self.obs["questionnaires"]
            .as_object()
            .map(|q| !q.is_empty())
            .unwrap_or(false);
        let triggers = [
            ("chest-pain", lower.contains("chest pain") || lower.contains("chest tightness")),
            ("breathlessness", lower.contains("shortness of breath") || lower.contains("breathless") || lower.contains("dyspnoea") || lower.contains("dyspnea")),
            ("mental-health", mental_questionnaire || lower.contains("suicid") || lower.contains("self-harm") || lower.contains("self harm") || lower.contains("overdose") || lower.contains("depression")),
        ];
        for (id, active) in triggers {
            if active && !self.presentation_ts.contains_key(id) {
                self.presentation_ts.insert(id.into(), ts);
            }
        }
        if self.sepsis_flag_ts.is_none() && (lower.contains("sepsis") || lower.contains("septic")) {
            self.sepsis_flag_ts = Some(ts);
        }
        for net in policy["custom_safety_nets"].as_array().cloned().unwrap_or_default() {
            let id = net["protocol_id"].as_str().unwrap_or("");
            let owned_patterns = string_vec(&net["trigger_patterns"]);
            let patterns: Vec<&str> = owned_patterns.iter().map(String::as_str).collect();
            if !id.is_empty() && text_has(&lower, &patterns) && !self.presentation_ts.contains_key(id) {
                self.presentation_ts.insert(id.into(), ts);
            }
        }
    }

    fn apply(&mut self, event: &Value, policy: &Value) -> Result<(), String> {
        let ts = event["ts"].as_u64().ok_or("event ts must be integer")?;
        if ts < self.ts {
            return Err("events must be in nondecreasing timestamp order".into());
        }
        self.ts = ts;
        let kind = event["type"].as_str().ok_or("event type required")?;
        match kind {
            "observation" => {
                if let Some(v) = event.get("vitals") {
                    merge_objects(&mut self.obs["vitals"], v);
                }
                for key in ["age", "urea_tenths_mmol", "new_confusion", "gcs", "documented_scores"] {
                    if let Some(v) = event.get(key) {
                        if key == "documented_scores" {
                            merge_objects(&mut self.obs[key], v);
                        } else {
                            self.obs[key] = v.clone();
                        }
                    }
                }
            }
            "questionnaire" => {
                let instrument = event["instrument"].as_str().ok_or("instrument required")?;
                let items = event["items"].as_array().ok_or("questionnaire items required")?;
                // Validate before committing; invalid scores never enter Memory A-derived state.
                edpack::questionnaire_score(instrument, items)?;
                self.obs["questionnaires"][instrument] = event["items"].clone();
            }
            "narrative" => {
                let text = event["text"].as_str().ok_or("narrative text required")?;
                if !self.narrative.is_empty() {
                    self.narrative.push(' ');
                }
                self.narrative.push_str(text);
            }
            "order" | "result" => {
                let key = required_key(event)?;
                self.tasks.insert(key.into(), (kind.into(), ts));
            }
            "intervention" => {
                let key = required_key(event)?;
                self.interventions.insert(key.into(), ts);
                self.tasks.insert(key.into(), ("done".into(), ts));
            }
            "response" => {
                if self.response_ts.is_none() {
                    self.response_ts = Some(ts);
                }
            }
            "sepsis_flag" => {
                if self.sepsis_flag_ts.is_none() {
                    self.sepsis_flag_ts = Some(ts);
                }
            }
            "disposition" => {
                self.disposition = Some(event.clone());
            }
            other => return Err(format!("unsupported ED event type: {}", other)),
        }
        self.note_presentations(ts, policy);
        self.event_head = canon_sha256(&json!({
            "event": event,
            "previous_event_sha256": self.event_head,
        }));
        self.event_count += 1;
        Ok(())
    }
}

fn merge_objects(target: &mut Value, update: &Value) {
    if let Some(map) = update.as_object() {
        for (k, v) in map {
            target[k] = v.clone();
        }
    }
}

fn required_key(event: &Value) -> Result<&str, String> {
    event["key"].as_str().ok_or_else(|| "event key required".to_string()).map(|k| {
        if k.is_empty() { "missing" } else { k }
    }).and_then(|k| if k == "missing" { Err("event key required".into()) } else { Ok(k) })
}

/// Synthetic reference corpus. Draft content only; local deployments replace
/// this with their validated guideline library, changing the Memory B digest.
pub fn ed_seed_corpus() -> Vec<(String, String)> {
    vec![
        ("ed-chest-pain.md".into(), "chest pain chest_pain ACS cardiac ECG troponin dissection pulmonary embolism exertional radiation sweating nausea safety net. Draft ED reference pathway requiring clinical validation.".into()),
        ("ed-sepsis.md".into(), "sepsis septic fever oxygen blood cultures iv_antibiotics iv_fluids lactate urine output NEWS2 qSOFA one hour golden hour. Draft ED reference pathway requiring clinical validation.".into()),
        ("ed-breathlessness.md".into(), "shortness_of_breath breathless dyspnoea oxygen saturation pneumonia pulmonary embolism heart failure ECG chest xray. Draft ED reference pathway requiring clinical validation.".into()),
        ("ed-mental-health.md".into(), "depression suicide self harm overdose PHQ9 GAD7 safety assessment capacity safeguarding crisis team environment ligature. Draft ED reference pathway requiring clinical validation.".into()),
        ("ed-scores.md".into(), "NEWS2 qSOFA GCS CURB65 PHQ9 GAD7 score arithmetic local policy escalation. Draft ED reference pathway requiring clinical validation.".into()),
    ]
}

fn text_has(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|p| text.contains(p))
}

fn string_vec(value: &Value) -> Vec<String> {
    value.as_array().cloned().unwrap_or_default().iter().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

fn task_done(state: &EdState, keys: &[&str]) -> Option<u64> {
    keys.iter().filter_map(|k| {
        state.tasks.get(*k).map(|(_, ts)| *ts).or_else(|| state.interventions.get(*k).copied())
    }).min()
}

fn item(id: &str, criticality: &str, addressed: bool, evidence: Value) -> Value {
    json!({"item_id": id, "criticality": criticality, "addressed": addressed, "evidence": evidence})
}

fn chest_pain_net(state: &EdState) -> Value {
    let text = state.narrative.to_lowercase();
    let ecg_ts = task_done(state, &["ecg", "12-lead-ecg"]);
    let trop_ts = task_done(state, &["troponin", "hs-troponin"]);
    let items = vec![
        item("exertional-pattern", "red_flag", text_has(&text, &["exertion", "exercise", "walking", "climb", "effort"]), json!("narrative")),
        item("radiation", "red_flag", text_has(&text, &["radiat", "jaw", "arm", "shoulder", "back"]), json!("narrative")),
        item("autonomic-features", "red_flag", text_has(&text, &["sweat", "nausea", "breathless", "vomit"]), json!("narrative")),
        item("dissection-screen", "red_flag", text_has(&text, &["dissection", "tearing", "ripping", "interscapular"]), json!("narrative")),
        item("pe-screen", "red_flag", text_has(&text, &["pulmonary embol", "pleuritic", "haemoptysis", "hemoptysis", "calf", "dvt"]), json!("narrative")),
        item("cardiac-risk-factors", "important", text_has(&text, &["smok", "diabetes", "cholesterol", "family history"]), json!("narrative")),
        item("ecg", "red_flag", ecg_ts.is_some(), json!(ecg_ts)),
        item("troponin-pathway", "red_flag", trop_ts.is_some(), json!(trop_ts)),
        item("acs-assessment", "red_flag", text_has(&text, &["heart score", "acs", "cardiac assessment", "cardiology"]), json!("narrative-or-plan")),
    ];
    json!({"protocol_id": "chest-pain-safety-net", "items": items})
}

fn breathlessness_net(state: &EdState) -> Value {
    let text = state.narrative.to_lowercase();
    let spo2 = state.obs["vitals"]["spo2"].as_u64();
    let cxr = task_done(state, &["cxr", "chest-xray", "chest-x-ray"]);
    let ecg = task_done(state, &["ecg", "12-lead-ecg"]);
    let items = vec![
        item("oxygenation-assessment", "red_flag", spo2.is_some(), json!(spo2)),
        item("infection-screen", "red_flag", text_has(&text, &["fever", "temperature", "infection", "pneumonia", "crackle"]), json!("narrative-or-vitals")),
        item("pe-screen", "red_flag", text_has(&text, &["pulmonary embol", "pleuritic", "haemoptysis", "hemoptysis", "calf", "dvt"]), json!("narrative")),
        item("cardiac-cause-screen", "red_flag", text_has(&text, &["heart failure", "cardiac", "bnp", "pulmonary oedema", "pulmonary edema"]) || ecg.is_some(), json!("narrative-or-ecg")),
        item("chest-imaging", "important", cxr.is_some(), json!(cxr)),
    ];
    json!({"protocol_id": "breathlessness-safety-net", "items": items})
}

fn mental_health_net(state: &EdState) -> Value {
    let text = state.narrative.to_lowercase();
    let phq9_signal = state.obs["questionnaires"]["phq9"].as_array()
        .and_then(|items| items.get(8)).and_then(Value::as_u64).unwrap_or(0) > 0;
    let narrative_signal = text_has(&text, &["suicid", "self-harm", "self harm", "overdose", "end my life", "ending it"]);
    let safety_signal = phq9_signal || narrative_signal;
    let assess = task_done(state, &["safety-assessment", "risk-assessment"]).is_some()
        || text_has(&text, &["safety assessment", "risk assessment", "suicide risk assessed"]);
    let environment = task_done(state, &["environment-safety"]).is_some() || text_has(&text, &["ligature", "environment safe", "safe environment"]);
    let capacity = task_done(state, &["capacity-assessment"]).is_some() || text.contains("capacity");
    let safeguarding = task_done(state, &["safeguarding-review"]).is_some() || text.contains("safeguarding");
    let crisis = task_done(state, &["crisis-review", "psychiatry-review"]).is_some() || text_has(&text, &["crisis team", "psychiatr"]);
    let items = vec![
        item("immediate-safety-assessment", "red_flag", assess, json!("task-or-narrative")),
        item("environment-and-ligature-safety", "red_flag", environment, json!("task-or-narrative")),
        item("capacity-assessment", "important", capacity, json!("task-or-narrative")),
        item("safeguarding-review", "red_flag", safeguarding, json!("task-or-narrative")),
        item("crisis-or-psychiatry-review", "red_flag", crisis, json!("task-or-narrative")),
    ];
    json!({"protocol_id": "mental-health-safety-net", "safety_signal": safety_signal, "phq9_item9_signal": phq9_signal, "items": items})
}

fn custom_net(state: &EdState, definition: &Value) -> Value {
    let text = state.narrative.to_lowercase();
    let id = definition["protocol_id"].as_str().unwrap_or("");
    let items = definition["items"].as_array().cloned().unwrap_or_default().into_iter().map(|i| {
        let kind = i["kind"].as_str().unwrap_or("");
        let (addressed, evidence) = match kind {
            "task" => {
                let owned_keys = string_vec(&i["keys"]);
                let keys: Vec<&str> = owned_keys.iter().map(String::as_str).collect();
                let ts = task_done(state, &keys);
                (ts.is_some(), json!(ts))
            }
            "narrative" => {
                let owned_patterns = string_vec(&i["patterns"]);
                let patterns: Vec<&str> = owned_patterns.iter().map(String::as_str).collect();
                (text_has(&text, &patterns), json!("narrative"))
            }
            "observation" => {
                let key = i["key"].as_str().unwrap_or("");
                let value = match key {
                    "age" | "urea_tenths_mmol" | "new_confusion" => state.obs.get(key).cloned(),
                    "gcs_total" => edpack::compute_gcs(&state.obs).map(|v| json!(v)),
                    _ => state.obs["vitals"].get(key).cloned(),
                };
                (value.is_some(), json!(value))
            }
            _ => (false, json!("invalid-kind")),
        };
        let mut out = item(i["item_id"].as_str().unwrap_or(""), i["criticality"].as_str().unwrap_or("important"), addressed, evidence);
        out["kind"] = i["kind"].clone();
        out["window_seconds"] = i["window_seconds"].clone();
        out
    }).collect::<Vec<_>>();
    json!({"protocol_id": id, "triggered_ts": state.presentation_ts.get(id), "items": items})
}

fn net_outstanding(net: &Value) -> Vec<Value> {
    net["items"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|i| i["addressed"] != json!(true))
        .collect()
}

fn sepsis_clocks(state: &EdState, policy: &Value) -> Vec<Value> {
    let Some(flag) = state.sepsis_flag_ts else { return Vec::new() };
    let window = edpack::sepsis_window_seconds(policy);
    triage::SEPSIS_SIX.iter().map(|key| {
        let done = state.interventions.get(*key).copied();
        let (status, elapsed) = match done {
            Some(t) if t >= flag && t - flag <= window => ("within-window", t - flag),
            Some(t) if t >= flag => ("outside-window", t - flag),
            Some(t) => ("before-flag", flag - t),
            None if state.ts > flag && state.ts - flag > window => ("overdue", state.ts - flag),
            None => ("pending", state.ts.saturating_sub(flag)),
        };
        json!({"intervention": key, "status": status, "elapsed_seconds": elapsed, "window_seconds": window, "completed_ts": done})
    }).collect()
}

fn bell(rule: &str, severity: &str, reason: String, seq: &mut u64, bells: &mut Vec<Value>) {
    *seq += 1;
    bells.push(json!({"bell_id": format!("edb-{:03}", seq), "rule": rule, "severity": severity, "reason": reason}));
}

fn compute_bells(
    state: &EdState,
    policy: &Value,
    scores: &[Value],
    nets: &[Value],
    clocks: &[Value],
) -> Vec<Value> {
    let mut bells = Vec::new();
    let mut seq = 0u64;
    for s in scores {
        if s["verdict"] == json!("score-mismatch") {
            bell("score_arithmetic_error", "critical", format!("{} documented as {:?} recomputes to {:?}", s["score_id"], s["documented"], s["computed"]), &mut seq, &mut bells);
        }
    }
    for net in nets {
        let pid = net["protocol_id"].as_str().unwrap_or("");
        let triggered = net["triggered_ts"].as_u64();
        for i in net["items"].as_array().cloned().unwrap_or_default() {
            if let (Some(start), Some(window)) = (triggered, i["window_seconds"].as_u64()) {
                if i["addressed"] != json!(true) && state.ts.saturating_sub(start) > window {
                    bell("local_protocol_window_exceeded", "critical", format!("{} / {} not documented within {} seconds", pid, i["item_id"], window), &mut seq, &mut bells);
                }
            }
        }
        if pid == "chest-pain-safety-net" {
            let start = state.presentation_ts.get("chest-pain").copied().unwrap_or(state.ts);
            if task_done(state, &["ecg", "12-lead-ecg"]).is_none() && state.ts.saturating_sub(start) > edpack::ecg_window_seconds(policy) {
                bell("ecg_window_exceeded", "critical", format!("chest-pain ECG not documented within {} seconds", edpack::ecg_window_seconds(policy)), &mut seq, &mut bells);
            }
        }
        if pid == "breathlessness-safety-net" {
            let spo2 = state.obs["vitals"]["spo2"].as_u64().unwrap_or(100);
            if spo2 <= 91 && state.interventions.get("oxygen").is_none() && state.response_ts.is_none() {
                bell("severe_hypoxia_without_documented_response", "critical", format!("SpO2 {} with no oxygen or clinical response documented", spo2), &mut seq, &mut bells);
            }
        }
        if pid == "mental-health-safety-net" && net["safety_signal"] == json!(true) {
            for i in net["items"].as_array().cloned().unwrap_or_default() {
                if i["item_id"] == json!("immediate-safety-assessment") && i["addressed"] != json!(true) {
                    bell("suicide_safety_assessment_missing", "critical", "suicide/self-harm signal without documented immediate safety assessment".into(), &mut seq, &mut bells);
                }
                if i["item_id"] == json!("crisis-or-psychiatry-review") && i["addressed"] != json!(true) && state.disposition.is_some() {
                    bell("unsafe_disposition_with_active_suicide_signal", "critical", "disposition recorded while suicide/self-harm signal remains without crisis/psychiatry review".into(), &mut seq, &mut bells);
                }
            }
        }
        if state.disposition.is_some() {
            let open_red = net_outstanding(net).into_iter().filter(|i| i["criticality"] == json!("red_flag")).count();
            if open_red > 0 {
                bell("disposition_with_open_safety_items", "critical", format!("{} has {} unresolved red-flag item(s) at disposition", pid, open_red), &mut seq, &mut bells);
            }
        }
    }
    for c in clocks {
        if c["status"] == json!("overdue") || c["status"] == json!("outside-window") {
            bell("sepsis_window_failure", "critical", format!("sepsis intervention {} — {}", c["intervention"], c["status"]), &mut seq, &mut bells);
        }
    }
    let mut seen = BTreeSet::new();
    bells.retain(|b| seen.insert(format!("{}|{}", b["rule"].as_str().unwrap_or(""), b["reason"].as_str().unwrap_or(""))));
    bells
}

fn snapshot(state: &EdState, policy: &Value, previous_snapshot: &str, corpus: &[(String, String)]) -> Value {
    let scores = edpack::score_all(&state.obs, policy);
    let mut nets = Vec::new();
    for (presentation, net) in [
        ("chest-pain", chest_pain_net(state)),
        ("breathlessness", breathlessness_net(state)),
        ("mental-health", mental_health_net(state)),
    ] {
        if state.presentation_ts.contains_key(presentation) && edpack::protocol_enabled(policy, net["protocol_id"].as_str().unwrap_or("")) {
            nets.push(net);
        }
    }
    for definition in policy["custom_safety_nets"].as_array().cloned().unwrap_or_default() {
        let id = definition["protocol_id"].as_str().unwrap_or("");
        if state.presentation_ts.contains_key(id) && edpack::protocol_enabled(policy, id) {
            nets.push(custom_net(state, &definition));
        }
    }
    let clocks = sepsis_clocks(state, policy);
    let bells = compute_bells(state, policy, &scores, &nets, &clocks);
    let mut suggested = Vec::new();
    for net in &nets {
        for i in net_outstanding(net) {
            suggested.push(json!({"protocol_id": net["protocol_id"], "item_id": i["item_id"], "criticality": i["criticality"]}));
        }
    }
    for c in &clocks {
        if c["status"] == json!("pending") || c["status"] == json!("overdue") {
            suggested.push(json!({"protocol_id": "sepsis-six", "item_id": c["intervention"], "criticality": "red_flag"}));
        }
    }
    suggested.sort_by_key(|s| (s["criticality"] != json!("red_flag"), s["item_id"].as_str().unwrap_or("").to_string()));

    let concepts = concept::extract_concepts(&state.narrative);
    let evidence = consultpack::retrieve_for_concepts(&concepts, corpus, 3);
    let memory_b = json!({
        "ed_rules_version": ED_RULES_VERSION,
        "ed_pack_version": edpack::ED_PACK_VERSION,
        "policy_sha256": edpack::policy_sha256(policy),
        "corpus_sha256": canon_sha256(&json!(corpus)),
    });
    let bell_count = bells.len();
    let mut out = json!({
        "schema": ED_SNAPSHOT_SCHEMA,
        "event_count": state.event_count,
        "ts": state.ts,
        "memory_a": {"event_count": state.event_count, "event_head_sha256": state.event_head},
        "memory_b": memory_b,
        "memory_c": {"previous_snapshot_sha256": previous_snapshot},
        "state": {
            "observations": state.obs,
            "presentations": state.presentation_ts,
            "tasks": state.tasks,
            "interventions": state.interventions,
            "sepsis_flag_ts": state.sepsis_flag_ts,
            "disposition": state.disposition,
        },
        "scores": scores,
        "safety_nets": nets,
        "sepsis_clocks": clocks,
        "suggested_actions": suggested,
        "bells": bells,
        "bell_count": bell_count,
        "evidence_retrieval": evidence,
        "epistemic_scope": "verifies score arithmetic, documented safety-net coverage and protocol clocks; narrative coverage is not proof of clinical correctness and scores never clear suicide or safeguarding risk",
    });
    out["snapshot_sha256"] = json!(canon_sha256(&out));
    out
}

/// Replay an ED event stream and produce the full Memory C chain.
pub fn replay_ed(events: &[Value], policy: &Value) -> Result<Vec<Value>, String> {
    edpack::validate_policy(policy)?;
    let mut corpus = ed_seed_corpus();
    for doc in policy["evidence_documents"].as_array().cloned().unwrap_or_default() {
        corpus.push((doc["doc_id"].as_str().unwrap_or("").to_string(), doc["content"].as_str().unwrap_or("").to_string()));
    }
    let mut state = EdState::new();
    let mut snapshots = Vec::new();
    let mut previous = "GENESIS".to_string();
    for event in events {
        state.apply(event, policy)?;
        let snap = snapshot(&state, policy, &previous, &corpus);
        previous = snap["snapshot_sha256"].as_str().unwrap_or("").to_string();
        snapshots.push(snap);
    }
    Ok(snapshots)
}

pub fn build_ed_audit(encounter_key: &str, snapshots: &[Value]) -> Value {
    let mut history: BTreeMap<String, Value> = BTreeMap::new();
    for snap in snapshots {
        for b in snap["bells"].as_array().cloned().unwrap_or_default() {
            let key = format!("{}|{}", b["rule"].as_str().unwrap_or(""), b["reason"].as_str().unwrap_or(""));
            history.entry(key).or_insert_with(|| json!({"rule": b["rule"], "severity": b["severity"], "reason": b["reason"], "first_seen_event": snap["event_count"]}));
        }
    }
    let final_snapshot = snapshots.last().cloned().unwrap_or_else(|| json!({"event_count": 0, "bells": []}));
    let mut audit = json!({
        "schema": ED_AUDIT_SCHEMA,
        "encounter_key": encounter_key,
        "snapshot_count": snapshots.len(),
        "final_snapshot": final_snapshot,
        "bell_history": history.values().cloned().collect::<Vec<Value>>(),
        "epistemic_scope": "coverage-of-record and clock arithmetic, not a diagnosis or a judgement of care quality; undocumented care is indistinguishable from absent care",
    });
    audit["audit_sha256"] = json!(canon_sha256(&audit));
    audit
}

/// Full independent replay verification — no snapshot or audit hash is trusted.
pub fn verify_ed_audit(audit: &Value, events: &[Value], policy: &Value) -> Result<(), String> {
    if audit["schema"] != json!(ED_AUDIT_SCHEMA) {
        return Err("audit schema mismatch".into());
    }
    let snapshots = replay_ed(events, policy)?;
    let recomputed = build_ed_audit(audit["encounter_key"].as_str().unwrap_or(""), &snapshots);
    let mut a = audit.clone();
    a.as_object_mut().unwrap().remove("audit_sha256");
    let mut b = recomputed.clone();
    b.as_object_mut().unwrap().remove("audit_sha256");
    if a != b {
        return Err("audit does not recompute from raw ED events and policy".into());
    }
    if audit["audit_sha256"] != json!(canon_sha256(&b)) {
        return Err("audit hash mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chest_events() -> Vec<Value> {
        vec![
            json!({"ts": 0, "type": "narrative", "text": "Central chest pain, worse on exertion, radiating to left arm. No sweating or nausea."}),
            json!({"ts": 100, "type": "observation", "age": 60, "vitals": {"respiration_rate": 18, "spo2": 97, "on_oxygen": false, "systolic_bp": 125, "diastolic_bp": 75, "pulse": 84, "acvpu": "alert", "temperature_decideg": 368}}),
            json!({"ts": 700, "type": "response", "text": "reviewed"}),
        ]
    }

    #[test]
    fn ecg_clock_and_closure() {
        let snaps = replay_ed(&chest_events(), &edpack::default_policy()).unwrap();
        let last = snaps.last().unwrap();
        assert!(last["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("ecg_window_exceeded")));
        let mut events = chest_events();
        events.push(json!({"ts": 800, "type": "result", "key": "ecg", "text": "completed"}));
        let snaps2 = replay_ed(&events, &edpack::default_policy()).unwrap();
        assert!(!snaps2.last().unwrap()["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("ecg_window_exceeded")));
        assert_eq!(snaps2.last().unwrap()["memory_c"]["previous_snapshot_sha256"], snaps2[snaps2.len()-2]["snapshot_sha256"]);
    }

    #[test]
    fn local_policy_changes_clock_and_digest() {
        let mut p = edpack::default_policy();
        p["policy_id"] = json!("local-site");
        p["ecg_window_seconds"] = json!(900);
        let snaps = replay_ed(&chest_events(), &p).unwrap();
        assert!(!snaps.last().unwrap()["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("ecg_window_exceeded")));
        assert_ne!(snaps.last().unwrap()["memory_b"]["policy_sha256"], json!(edpack::policy_sha256(&edpack::default_policy())));
    }

    #[test]
    fn additional_scores_and_mismatch_in_stream() {
        let events = vec![json!({"ts": 0, "type": "observation", "age": 72, "urea_tenths_mmol": 96,
            "gcs": {"eye": 3, "verbal": 4, "motor": 6}, "documented_scores": {"qsofa": 1},
            "vitals": {"respiration_rate": 30, "spo2": 92, "on_oxygen": true, "systolic_bp": 88, "diastolic_bp": 55, "pulse": 120, "acvpu": "alert", "temperature_decideg": 390}})];
        let snaps = replay_ed(&events, &edpack::default_policy()).unwrap();
        let scores = snaps[0]["scores"].as_array().unwrap();
        assert!(scores.iter().any(|s| s["score_id"] == json!("curb65") && s["computed"] == json!(5)));
        assert!(scores.iter().any(|s| s["score_id"] == json!("qsofa") && s["computed"] == json!(3) && s["verdict"] == json!("score-mismatch")));
        assert!(snaps[0]["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("score_arithmetic_error")));
    }

    #[test]
    fn sepsis_pending_overdue_and_late_completion() {
        let events = vec![
            json!({"ts": 0, "type": "sepsis_flag"}),
            json!({"ts": 100, "type": "intervention", "key": "oxygen"}),
            json!({"ts": 3700, "type": "response"}),
        ];
        let snaps = replay_ed(&events, &edpack::default_policy()).unwrap();
        let abx = snaps.last().unwrap()["sepsis_clocks"].as_array().unwrap().iter().find(|c| c["intervention"] == json!("iv_antibiotics")).unwrap().clone();
        assert_eq!(abx["status"], json!("overdue"));
        assert!(snaps.last().unwrap()["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("sepsis_window_failure")));
    }

    #[test]
    fn mental_health_item_nine_blocks_quiet_disposition() {
        let items = vec![json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(0),json!(1)];
        let events = vec![
            json!({"ts": 0, "type": "questionnaire", "instrument": "phq9", "items": items}),
            json!({"ts": 100, "type": "disposition", "destination": "home"}),
        ];
        let snaps = replay_ed(&events, &edpack::default_policy()).unwrap();
        let bells = snaps.last().unwrap()["bells"].as_array().unwrap();
        assert!(bells.iter().any(|b| b["rule"] == json!("suicide_safety_assessment_missing")));
        assert!(bells.iter().any(|b| b["rule"] == json!("unsafe_disposition_with_active_suicide_signal")));
        let net = &snaps.last().unwrap()["safety_nets"][0];
        assert_eq!(net["safety_signal"], json!(true));
    }

    #[test]
    fn low_total_never_clears_narrative_risk() {
        let items = vec![json!(0); 9];
        let events = vec![
            json!({"ts": 0, "type": "questionnaire", "instrument": "phq9", "items": items}),
            json!({"ts": 1, "type": "narrative", "text": "Patient describes suicidal thoughts despite a low questionnaire score."}),
        ];
        let snaps = replay_ed(&events, &edpack::default_policy()).unwrap();
        assert_eq!(snaps.last().unwrap()["safety_nets"][0]["safety_signal"], json!(true));
    }

    #[test]
    fn full_audit_replay_and_tamper_detection() {
        let events = chest_events();
        let policy = edpack::default_policy();
        let snaps = replay_ed(&events, &policy).unwrap();
        let audit = build_ed_audit("ed-test", &snaps);
        verify_ed_audit(&audit, &events, &policy).unwrap();
        let mut bad = audit.clone();
        bad["final_snapshot"]["scores"][0]["computed"] = json!(99);
        assert!(verify_ed_audit(&bad, &events, &policy).is_err());
        let mut bad_events = events.clone();
        bad_events[0]["text"] = json!("No chest pain at all");
        assert!(verify_ed_audit(&audit, &bad_events, &policy).is_err());
    }

    #[test]
    fn local_safety_net_pack_triggers_times_and_closes() {
        let mut p = edpack::default_policy();
        p["policy_id"] = json!("local-abdominal-site");
        p["custom_safety_nets"] = json!([{
            "protocol_id": "abdominal-pain-local",
            "trigger_patterns": ["abdominal pain"],
            "items": [
                {"item_id": "ct-abdomen", "criticality": "red_flag", "kind": "task", "keys": ["ct-abdomen"], "window_seconds": 600},
                {"item_id": "aaa-screen", "criticality": "red_flag", "kind": "narrative", "patterns": ["aaa", "aneurysm"]}
            ]
        }]);
        p["evidence_documents"] = json!([{"doc_id": "local-abdominal-guideline.md", "content": "abdominal pain aneurysm ct abdomen local validated draft"}]);
        edpack::validate_policy(&p).unwrap();
        let events = vec![
            json!({"ts": 0, "type": "narrative", "text": "Severe abdominal pain since this morning."}),
            json!({"ts": 700, "type": "response"}),
        ];
        let snaps = replay_ed(&events, &p).unwrap();
        let last = snaps.last().unwrap();
        assert!(last["suggested_actions"].as_array().unwrap().iter().any(|a| a["item_id"] == json!("ct-abdomen")));
        assert!(last["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("local_protocol_window_exceeded")));
        let mut closed = events.clone();
        closed.push(json!({"ts": 800, "type": "result", "key": "ct-abdomen"}));
        closed.push(json!({"ts": 900, "type": "narrative", "text": "AAA considered and excluded; no aneurysm."}));
        let done = replay_ed(&closed, &p).unwrap();
        assert!(!done.last().unwrap()["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("local_protocol_window_exceeded")));
        assert_eq!(done.last().unwrap()["suggested_actions"].as_array().unwrap().len(), 0);
        let audit = build_ed_audit("local-ed", &done);
        verify_ed_audit(&audit, &closed, &p).unwrap();
    }

    #[test]
    fn memory_layers_and_evidence_present() {
        let snaps = replay_ed(&chest_events(), &edpack::default_policy()).unwrap();
        let last = snaps.last().unwrap();
        assert_eq!(last["memory_a"]["event_count"], json!(3));
        assert!(last["memory_b"]["policy_sha256"].as_str().unwrap().len() == 64);
        assert!(last["memory_b"]["corpus_sha256"].as_str().unwrap().len() == 64);
        assert!(last["evidence_retrieval"]["documents"].as_array().unwrap().len() > 0);
    }
}

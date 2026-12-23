//! Calibration reports and effectiveness replay over Memory C clinician responses.
//!
//! Windowed mode counts the full file-ordered series; `window` identifies the
//! latest sequential window (zero-based index), and trend compares it with
//! the prior one for rules present in both. Pack join/missing counts are response-level.

use crate::canon::{canon_sha256, merkle_root, read_text_normalized};
use anyhow::{anyhow, Result};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::Path;

pub fn read_responses(path: &Path) -> Result<Vec<Value>> {
    let text = read_text_normalized(path)
        .map_err(|e| anyhow!("read responses {}: {e}", path.display()))?;
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line_no = i + 1;
        if line.trim().is_empty() {
            return Err(anyhow!("{}:{line_no}: empty JSONL line", path.display()));
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| anyhow!("{}:{line_no}: malformed JSONL line: {e}", path.display()))?;
        if !value.is_object() {
            return Err(anyhow!(
                "{}:{line_no}: response must be a JSON object",
                path.display()
            ));
        }
        out.push(value);
    }
    Ok(out)
}

pub fn join_packs(responses: &[Value], packs_dir: &Path) -> Result<BTreeMap<String, Value>> {
    let wanted: BTreeSet<&str> = responses
        .iter()
        .filter_map(|r| r.get("pack_hash").and_then(Value::as_str))
        .collect();
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    if wanted.is_empty() {
        return Ok(out);
    }
    let entries = match std::fs::read_dir(packs_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(anyhow!("read packs dir {}: {e}", packs_dir.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry
            .map_err(|e| anyhow!("read packs dir {} entry: {e}", packs_dir.display()))?
            .path();
        let is_pack = path
            .file_name()
            .map(|n| n.to_string_lossy().ends_with(".pack.json"))
            .unwrap_or(false);
        if is_pack {
            paths.push(path);
        }
    }
    paths.sort();
    for path in paths {
        let text = read_text_normalized(&path)
            .map_err(|e| anyhow!("read pack {}: {e}", path.display()))?;
        let pack: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("{}: malformed pack JSON: {e}", path.display()))?;
        if !pack.is_object() {
            return Err(anyhow!("{}: pack JSON must be an object", path.display()));
        }
        let hash = pack
            .get("pack_hash")
            .and_then(Value::as_str)
            .map(|s| s.to_string());
        if let Some(hash) = hash {
            if wanted.contains(hash.as_str()) {
                if let Some(existing) = out.get(&hash).cloned() {
                    if existing != pack {
                        return Err(anyhow!(
                            "{}: conflicting duplicate pack hash {hash}",
                            path.display()
                        ));
                    }
                } else {
                    out.insert(hash, pack);
                }
            }
        }
    }
    Ok(out)
}

pub fn rolling_windows(records: &[Value], w: usize) -> Vec<Value> {
    if w == 0 {
        return Vec::new();
    }
    records
        .chunks(w)
        .map(|chunk| Value::Array(chunk.to_vec()))
        .collect()
}

#[derive(Clone, Copy, Default)]
struct Counts {
    n: i64,
    ack: i64,
    acted: i64,
    overruled: i64,
    dismissed: i64,
    other: i64,
}

impl Counts {
    fn add(&mut self, action: &str) {
        self.n += 1;
        match action {
            "ack" => self.ack += 1,
            "acted" => self.acted += 1,
            "overruled" => self.overruled += 1,
            "dismissed" => self.dismissed += 1,
            _ => self.other += 1,
        }
    }
}

struct Aggregate {
    actions: Counts,
    rules: BTreeMap<String, Counts>,
    scenarios: BTreeMap<String, Counts>,
    packs_joined: i64,
    packs_missing: i64,
}

fn rate_milli(numerator: i64, denominator: i64) -> i64 {
    if denominator == 0 {
        0
    } else {
        numerator * 1000 / denominator
    }
}

fn action_of(record: &Value) -> &str {
    record.get("action").and_then(Value::as_str).unwrap_or("")
}

fn rule_of(record: &Value) -> &str {
    record
        .get("alert_rule")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
}

fn aggregate(records: &[Value], packs: &BTreeMap<String, Value>) -> Aggregate {
    let mut agg = Aggregate {
        actions: Counts::default(),
        rules: BTreeMap::new(),
        scenarios: BTreeMap::new(),
        packs_joined: 0,
        packs_missing: 0,
    };
    for record in records {
        let action = action_of(record);
        agg.actions.add(action);
        agg.rules
            .entry(rule_of(record).to_string())
            .or_default()
            .add(action);

        let pack = record
            .get("pack_hash")
            .and_then(Value::as_str)
            .and_then(|hash| packs.get(hash));
        if pack.is_some() {
            agg.packs_joined += 1;
        } else {
            agg.packs_missing += 1;
        }
        let scenario = pack
            .and_then(|p| p.get("scenario"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        agg.scenarios
            .entry(scenario.to_string())
            .or_default()
            .add(action);
    }
    agg
}

fn stats_json(counts: &Counts) -> Value {
    json!({
        "n": counts.n,
        "ack": counts.ack,
        "acted": counts.acted,
        "overruled": counts.overruled,
        "dismissed": counts.dismissed,
        "overrule_rate_milli": rate_milli(counts.overruled, counts.n),
        "acted_rate_milli": rate_milli(counts.acted, counts.n),
    })
}

fn rule_counts(records: &[Value]) -> BTreeMap<String, Counts> {
    let mut out: BTreeMap<String, Counts> = BTreeMap::new();
    for record in records {
        out.entry(rule_of(record).to_string())
            .or_default()
            .add(action_of(record));
    }
    out
}

fn add_trends(per_rule: &mut BTreeMap<String, Value>, records: &[Value], w: usize) {
    let windows = rolling_windows(records, w);
    if windows.len() < 2 {
        return;
    }
    let empty: Vec<Value> = Vec::new();
    let prev_records = windows[windows.len() - 2].as_array().unwrap_or(&empty);
    let curr_records = windows[windows.len() - 1].as_array().unwrap_or(&empty);
    let prev = rule_counts(prev_records);
    let curr = rule_counts(curr_records);
    for (rule, stats) in per_rule.iter_mut() {
        let (Some(prev_counts), Some(curr_counts)) = (prev.get(rule), curr.get(rule)) else {
            continue;
        };
        let prev_rate = rate_milli(prev_counts.overruled, prev_counts.n);
        let curr_rate = rate_milli(curr_counts.overruled, curr_counts.n);
        if let Some(obj) = stats.as_object_mut() {
            obj.insert(
                "trend".to_string(),
                json!({
                    "prev_overrule_rate_milli": prev_rate,
                    "delta_milli": curr_rate - prev_rate,
                }),
            );
        }
    }
}

fn window_json(n_records: usize, w: usize) -> Value {
    let mut of = n_records / w;
    if n_records % w != 0 {
        of += 1;
    }
    let index = if of == 0 { Value::Null } else { json!(of - 1) };
    json!({"size": w, "index": index, "of": of})
}

fn validated_response_ids(responses_path: &Path, responses: &[Value]) -> Result<Vec<String>> {
    let mut response_ids = Vec::new();
    for (i, record) in responses.iter().enumerate() {
        let line_no = i + 1;
        let id = record
            .get("response_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                anyhow!(
                    "{}:{line_no}: missing string response_id",
                    responses_path.display()
                )
            })?;
        hex::decode(id).map_err(|e| {
            anyhow!(
                "{}:{line_no}: response_id is not hex: {e}",
                responses_path.display()
            )
        })?;
        response_ids.push(id.to_string());
    }
    Ok(response_ids)
}

pub fn calibration_report(
    responses_path: &Path,
    packs_dir: &Path,
    window: Option<usize>,
) -> Result<Value> {
    if window == Some(0) {
        return Err(anyhow!("window size must be greater than zero"));
    }
    let responses = read_responses(responses_path)?;
    let packs = join_packs(&responses, packs_dir)?;
    let response_ids = validated_response_ids(responses_path, &responses)?;

    let agg = aggregate(&responses, &packs);
    let mut per_rule: BTreeMap<String, Value> = BTreeMap::new();
    for (rule, counts) in &agg.rules {
        per_rule.insert(rule.clone(), stats_json(counts));
    }
    if let Some(w) = window {
        add_trends(&mut per_rule, &responses, w);
    }
    let per_scenario: Map<String, Value> = agg
        .scenarios
        .iter()
        .map(|(scenario, counts)| (scenario.clone(), stats_json(counts)))
        .collect();

    let mut report = json!({
        "schema": "alexandria.calibration.v1",
        "responses_root": merkle_root(&response_ids),
        "n_responses": responses.len() as i64,
        "window": window.map(|w| window_json(responses.len(), w)).unwrap_or(Value::Null),
        "actions": {
            "ack": agg.actions.ack,
            "acted": agg.actions.acted,
            "overruled": agg.actions.overruled,
            "dismissed": agg.actions.dismissed,
            "other": agg.actions.other,
        },
        "per_rule": per_rule,
        "per_scenario": per_scenario,
        "packs_joined": agg.packs_joined,
        "packs_missing": agg.packs_missing,
    });
    let sha = canon_sha256(&report);
    report
        .as_object_mut()
        .unwrap()
        .insert("report_sha256".to_string(), json!(sha));
    Ok(report)
}

#[derive(Default)]
struct EffectivenessAcc {
    doc_id: String,
    n: i64,
    acted: i64,
    overruled: i64,
    ack: i64,
    dismissed: i64,
    evidence: Vec<Value>,
}

impl EffectivenessAcc {
    fn add(&mut self, doc_id: &str, action: &str, response: &Value, pack_hash: &str) {
        if !matches!(action, "ack" | "acted" | "overruled" | "dismissed") {
            return;
        }
        if self.doc_id.is_empty() || doc_id < self.doc_id.as_str() {
            self.doc_id = doc_id.to_string();
        }
        self.n += 1;
        match action {
            "acted" => self.acted += 1,
            "overruled" => self.overruled += 1,
            "ack" => self.ack += 1,
            "dismissed" => self.dismissed += 1,
            _ => {}
        }
        self.evidence.push(json!({
            "response_id": response.get("response_id").cloned().unwrap_or(Value::Null),
            "bundle_root": response.get("bundle_root").cloned().unwrap_or(Value::Null),
            "pack_hash": pack_hash,
        }));
    }
}

fn add_doc_list(out: &mut BTreeMap<String, String>, docs: Option<&Vec<Value>>) {
    for doc in docs.into_iter().flatten() {
        let Some(sha) = doc.get("doc_sha256").and_then(Value::as_str) else {
            continue;
        };
        let Some(doc_id) = doc.get("doc_id").and_then(Value::as_str) else {
            continue;
        };
        out.entry(sha.to_string())
            .and_modify(|existing| {
                if doc_id < existing.as_str() {
                    *existing = doc_id.to_string();
                }
            })
            .or_insert_with(|| doc_id.to_string());
    }
}

fn pack_doc_union(pack: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    add_doc_list(&mut out, pack.get("retrieved").and_then(Value::as_array));
    add_doc_list(
        &mut out,
        pack.get("required_docs").and_then(Value::as_array),
    );
    add_doc_list(
        &mut out,
        pack.get("required_protocols")
            .and_then(|r| r.get("docs"))
            .and_then(Value::as_array),
    );
    add_doc_list(
        &mut out,
        pack.get("what_not_to_do").and_then(Value::as_array),
    );
    out
}

pub fn build_effectiveness(
    responses_path: &Path,
    packs_dir: &Path,
    out_path: &Path,
) -> Result<Value> {
    let responses = read_responses(responses_path)?;
    let response_ids = validated_response_ids(responses_path, &responses)?;
    let packs = join_packs(&responses, packs_dir)?;
    let mut accrued: BTreeMap<String, EffectivenessAcc> = BTreeMap::new();

    for response in &responses {
        let action = action_of(response);
        if !matches!(action, "ack" | "acted" | "overruled" | "dismissed") {
            continue;
        }
        let Some(pack_hash) = response.get("pack_hash").and_then(Value::as_str) else {
            continue;
        };
        let Some(pack) = packs.get(pack_hash) else {
            continue;
        };
        if !crate::pack::verify_pack(pack).is_empty() {
            continue;
        }
        for (doc_sha256, doc_id) in pack_doc_union(pack) {
            accrued
                .entry(doc_sha256)
                .or_default()
                .add(&doc_id, action, response, pack_hash);
        }
    }

    let mut docs = Map::new();
    let mut leaves = Vec::new();
    for (doc_sha256, acc) in accrued {
        let raw = 3 * acc.acted - 4 * acc.overruled - 2 * acc.dismissed + acc.ack;
        let eff_milli = raw * 1000 / (acc.n + 8);
        let doc = json!({
            "doc_id": acc.doc_id,
            "n": acc.n,
            "acted": acc.acted,
            "overruled": acc.overruled,
            "ack": acc.ack,
            "dismissed": acc.dismissed,
            "eff_milli": eff_milli,
            "evidence": acc.evidence,
        });
        leaves.push(canon_sha256(&doc));
        docs.insert(doc_sha256, doc);
    }
    leaves.sort();

    let mut pack_leaves: Vec<String> = packs.keys().cloned().collect();
    pack_leaves.sort();
    for hash in &pack_leaves {
        hex::decode(hash.as_bytes()).map_err(|e| anyhow!("pack hash {hash} is not hex: {e}"))?;
    }
    let effectiveness = json!({
        "schema": "alexandria.effectiveness.v1",
        "built_from": {
            "responses_root": merkle_root(&response_ids),
            "n_responses": responses.len() as i64,
            "packs_root": merkle_root(&pack_leaves),
        },
        "docs": docs,
        "effectiveness_root": merkle_root(&leaves),
    });
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, serde_json::to_string_pretty(&effectiveness)?)?;
    if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        // effectiveness_update hook — commit the roots this build actually used
        // rather than what happens to be on disk (gather + override).
        let mut inputs = crate::version::gather_inputs(dir, "effectiveness_update");
        inputs.effectiveness_root = effectiveness["effectiveness_root"]
            .as_str()
            .map(String::from);
        inputs.responses_root = effectiveness["built_from"]["responses_root"]
            .as_str()
            .map(String::from);
        crate::version::record_state_change(&dir.join("corpus-versions.jsonl"), &inputs)?;
    }
    Ok(effectiveness)
}

pub fn load_effectiveness(path: &Path) -> Result<Option<Value>> {
    let text = match read_text_normalized(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("read effectiveness {}: {e}", path.display())),
    };
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| anyhow!("{}: malformed effectiveness JSON: {e}", path.display()))?;
    if !value.is_object() {
        return Err(anyhow!(
            "{}: effectiveness JSON must be an object",
            path.display()
        ));
    }
    if value.get("schema").and_then(Value::as_str) != Some("alexandria.effectiveness.v1") {
        return Err(anyhow!(
            "{}: unsupported effectiveness schema",
            path.display()
        ));
    }
    Ok(Some(value))
}

// --- Threshold/probe recalibration (index/thresholds.json, alexandria.thresholds.v1)
//
// Versioned threshold sets. `active` is flipped only by a human/governance
// gate — propose writes a new inactive version plus a deterministic
// recalibration event. The default t-v001 rules are byte-identical in effect
// to the original literal thresholds in patient::evaluate.

fn version_sha256(version: &Value) -> String {
    let mut stripped = version.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("thresholds_sha256");
    }
    canon_sha256(&stripped)
}

fn finish_version(mut version: Value) -> Value {
    let sha = canon_sha256(&version);
    version
        .as_object_mut()
        .unwrap()
        .insert("thresholds_sha256".to_string(), json!(sha));
    version
}

pub fn default_thresholds() -> Value {
    let rules = crate::patient::default_rules();
    let version = finish_version(json!({
        "version_id": "t-v001",
        "supersedes": Value::Null,
        "rules": rules,
        "rule_set_sha256": canon_sha256(&crate::patient::default_rules()),
        "calibration": {
            "report_sha256": Value::Null,
            "responses_root": Value::Null,
            "window": Value::Null,
        },
    }));
    json!({
        "schema": "alexandria.thresholds.v1",
        "active": "t-v001",
        "versions": [version],
    })
}

/// Load thresholds.json, creating the t-v001 defaults when absent (mirrors
/// load_registry's create-on-first-use). Creation is a knowledge-state change,
/// so it fires a best-effort corpus-version hook.
pub fn load_thresholds(path: &Path) -> Result<Value> {
    if path.exists() {
        let text = read_text_normalized(path)
            .map_err(|e| anyhow!("read thresholds {}: {e}", path.display()))?;
        let value: Value = serde_json::from_str(&text)
            .map_err(|e| anyhow!("{}: malformed thresholds JSON: {e}", path.display()))?;
        if value.get("schema").and_then(Value::as_str) != Some("alexandria.thresholds.v1") {
            return Err(anyhow!("{}: unsupported thresholds schema", path.display()));
        }
        return Ok(value);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let doc = default_thresholds();
    std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
    if let Some(dir) = path.parent() {
        let _ = crate::version::hook(dir, "threshold_change");
    }
    Ok(doc)
}

/// The active version object (cloned), or None when the file is inconsistent.
pub fn active_version(doc: &Value) -> Option<Value> {
    let active = doc.get("active").and_then(Value::as_str)?;
    doc.get("versions")
        .and_then(Value::as_array)?
        .iter()
        .find(|v| v.get("version_id").and_then(Value::as_str) == Some(active))
        .cloned()
}

/// The rules object of the active version; defaults when unavailable.
pub fn active_rules(doc: &Value) -> Value {
    active_version(doc)
        .and_then(|v| v.get("rules").cloned())
        .unwrap_or_else(crate::patient::default_rules)
}

fn opt_field(report: Option<&Value>, key: &str) -> Value {
    report
        .and_then(|r| r.get(key))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Pure deterministic proposal: the next version object (inactive until a
/// governance gate flips `active`). `new_rules` is the complete replacement
/// rules object; `report` is the calibration evidence, if any.
pub fn propose_recalibration(
    report: Option<&Value>,
    current: &Value,
    new_rules: &Value,
) -> Result<Value> {
    let cur_id = current
        .get("version_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("current thresholds version has no version_id"))?;
    let n: u64 = cur_id
        .trim_start_matches("t-v")
        .parse()
        .map_err(|_| anyhow!("current version_id {cur_id} is not t-vNNN"))?;
    let version = json!({
        "version_id": format!("t-v{:03}", n + 1),
        "supersedes": cur_id,
        "rules": new_rules,
        "rule_set_sha256": canon_sha256(new_rules),
        "calibration": {
            "report_sha256": opt_field(report, "report_sha256"),
            "responses_root": opt_field(report, "responses_root"),
            "window": opt_field(report, "window"),
        },
    });
    Ok(finish_version(version))
}

/// Per-rule diff between two rules objects: sorted list of changed rule
/// names plus {rule: {from, to}} — both deterministic (BTreeMap-ordered).
pub fn rules_diff(old: &Value, new: &Value) -> (Vec<String>, Value) {
    let mut names: BTreeSet<String> = BTreeSet::new();
    if let Some(o) = old.as_object() {
        names.extend(o.keys().cloned());
    }
    if let Some(o) = new.as_object() {
        names.extend(o.keys().cloned());
    }
    let mut changed = Vec::new();
    let mut diff = Map::new();
    for name in names {
        if old.get(&name) != new.get(&name) {
            changed.push(name.clone());
            diff.insert(
                name.clone(),
                json!({
                    "from": old.get(&name).cloned().unwrap_or(Value::Null),
                    "to": new.get(&name).cloned().unwrap_or(Value::Null),
                }),
            );
        }
    }
    (changed, Value::Object(diff))
}

/// The deterministic recalibration event payload (spec §3). overrule_rate_milli
/// is the report-wide overruled-per-mille (integer truncated), or null without
/// a report.
pub fn recalibration_payload(
    current: &Value,
    version: &Value,
    report: Option<&Value>,
    rationale: &str,
) -> Value {
    let (changed_rules, diff) = rules_diff(
        current.get("rules").unwrap_or(&Value::Null),
        version.get("rules").unwrap_or(&Value::Null),
    );
    let overrule_rate: Value = match report {
        Some(r) => {
            let overruled = r
                .get("actions")
                .and_then(|a| a.get("overruled"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let n = r.get("n_responses").and_then(Value::as_i64).unwrap_or(0);
            let rate = if n == 0 { 0 } else { overruled * 1000 / n };
            json!(rate)
        }
        None => Value::Null,
    };
    json!({
        "from_version": current.get("version_id").cloned().unwrap_or(Value::Null),
        "to_version": version.get("version_id").cloned().unwrap_or(Value::Null),
        "from_sha256": current.get("thresholds_sha256").cloned().unwrap_or(Value::Null),
        "to_sha256": version.get("thresholds_sha256").cloned().unwrap_or(Value::Null),
        "changed_rules": changed_rules,
        "diff": diff,
        "calibration_evidence": {
            "report_sha256": opt_field(report, "report_sha256"),
            "responses_root": opt_field(report, "responses_root"),
            "overrule_rate_milli": overrule_rate,
        },
        "rationale": rationale,
    })
}

/// Validate a version object's self-commitment.
pub fn verify_threshold_version(version: &Value) -> bool {
    let expected_sha = version_sha256(version);
    let sha_ok =
        version.get("thresholds_sha256").and_then(Value::as_str) == Some(expected_sha.as_str());
    let rules_ok = match (
        version.get("rule_set_sha256").and_then(Value::as_str),
        version.get("rules"),
    ) {
        (Some(recorded), Some(rules)) => recorded == canon_sha256(rules),
        _ => false,
    };
    sha_ok && rules_ok
}

/// Write a proposal into thresholds.json: append the new version (active
/// unchanged), append the recalibration event to the audit log, and fire the
/// threshold_change corpus-version hook. Returns (version, event line).
pub fn apply_proposal(
    path: &Path,
    report: Option<&Value>,
    new_rules: &Value,
    rationale: &str,
) -> Result<(Value, Value)> {
    let mut doc = load_thresholds(path)?;
    let current = active_version(&doc)
        .ok_or_else(|| anyhow!("{}: no active thresholds version", path.display()))?;
    let version = propose_recalibration(report, &current, new_rules)?;
    let payload = recalibration_payload(&current, &version, report, rationale);
    let versions = doc
        .get_mut("versions")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow!("{}: versions is not an array", path.display()))?;
    versions.push(version.clone());
    std::fs::write(path, serde_json::to_string_pretty(&doc)?)?;
    let event = json!({"type": "recalibration", "payload": payload});
    if let Some(dir) = path.parent() {
        use std::io::Write;
        let log = dir.join("recalibration-events.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)?;
        file.write_all(format!("{}\n", serde_json::to_string(&event)?).as_bytes())?;
        // The proposal itself is the epistemic event being versioned: the
        // thresholds inputs commit the NEW version's identifiers (the system
        // now knows t-vNNN exists), while every other hook tracks the ACTIVE
        // version. Packs independently bind which version actually fired via
        // thresholds_version_id, so reconstruction is unaffected.
        let mut inputs = crate::version::gather_inputs(dir, "threshold_change");
        inputs.thresholds_version = version["version_id"].as_str().map(String::from);
        inputs.thresholds_sha256 = version["thresholds_sha256"].as_str().map(String::from);
        inputs.rule_set_sha256 = version["rule_set_sha256"].as_str().map(String::from);
        crate::version::record_state_change(&dir.join("corpus-versions.jsonl"), &inputs)?;
    }
    Ok((version, event))
}

#[cfg(test)]
mod tests {
    use super::{
        active_rules, active_version, apply_proposal, build_effectiveness, calibration_report,
        default_thresholds, load_thresholds, propose_recalibration, read_responses,
        recalibration_payload, rolling_windows, rules_diff, verify_threshold_version,
    };
    use crate::canon::{canon, canon_sha256, merkle_root, sha256_hex};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn fixture_dir(name: &str) -> std::path::PathBuf {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "amla-calibrate-{name}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn hex64(n: u64) -> String {
        format!("{n:064x}")
    }

    fn response(n: u64, pack_hash: &str, rule: &str, action: &str, ts_ns: u64) -> Value {
        json!({
            "schema": "alexandria.response.v1",
            "response_id": hex64(n),
            "case_id": format!("case-{n}"),
            "bundle_root": hex64(1000 + n),
            "pack_hash": pack_hash,
            "alert_rule": rule,
            "action": action,
            "clinician_id_sha256": hex64(2000 + n),
            "overrule_reason": Value::Null,
            "latency_s": Value::Null,
            "ts_ns": ts_ns,
        })
    }

    fn write_responses(dir: &Path, records: &[Value]) -> std::path::PathBuf {
        let path = dir.join("clinician-responses.jsonl");
        let mut text = String::new();
        for record in records {
            text.push_str(&serde_json::to_string(record).unwrap());
            text.push('\n');
        }
        std::fs::write(&path, text).unwrap();
        path
    }

    fn write_pack(dir: &Path, name: &str, hash: &str, scenario: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let pack = json!({
            "schema": "alexandria.pack.v1",
            "case_id": name,
            "scenario": scenario,
            "pack_hash": hash,
        });
        let text = serde_json::to_string_pretty(&pack).unwrap();
        std::fs::write(dir.join(format!("{name}.pack.json")), text).unwrap();
    }

    fn doc_ref(doc_id: &str, doc_sha256: &str) -> Value {
        json!({"doc_id": doc_id, "doc_sha256": doc_sha256})
    }

    fn write_verified_pack(
        dir: &Path,
        name: &str,
        retrieved: Vec<Value>,
        required_docs: Vec<Value>,
        what_not_to_do: Vec<Value>,
    ) -> String {
        std::fs::create_dir_all(dir).unwrap();
        let mut cert = json!({
            "required_set": [],
            "present": [],
            "missing": [],
            "missing_concepts": [],
            "verdict": "CLEAR",
        });
        cert["certificate_sha256"] = json!(canon_sha256(&cert));
        let mut pack = json!({
            "schema": "alexandria.pack.v1",
            "case_id": name,
            "scenario": "eff-test",
            "retrieved": retrieved,
            "required_protocols": {
                "set": [],
                "source": {"case_required_docs": [], "registry_required": []},
                "docs": required_docs,
            },
            "what_not_to_do": what_not_to_do,
            "completeness": cert,
        });
        let hash = canon_sha256(&pack);
        pack["pack_hash"] = json!(hash);
        let text = serde_json::to_string_pretty(&pack).unwrap();
        std::fs::write(dir.join(format!("{name}.pack.json")), text).unwrap();
        pack["pack_hash"].as_str().unwrap().to_string()
    }

    type GoldenFixture = (PathBuf, PathBuf, PathBuf, Vec<String>);

    fn golden_fixture() -> GoldenFixture {
        let dir = fixture_dir("golden");
        let packs = dir.join("packs");
        let p1 = hex64(101);
        let p2 = hex64(102);
        let p3 = hex64(103);
        let missing = hex64(199);
        write_pack(&packs, "case-1", &p1, "sepsis");
        write_pack(&packs, "case-2", &p2, "cardiac");
        write_pack(&packs, "case-3", &p3, "sepsis");
        let rows = [
            (1, p1.as_str(), "r1", "ack"),
            (2, p1.as_str(), "r1", "acted"),
            (3, p2.as_str(), "r1", "overruled"),
            (4, p2.as_str(), "r1", "dismissed"),
            (5, p2.as_str(), "r2", "snoozed"),
            (6, missing.as_str(), "r2", "ack"),
            (7, p3.as_str(), "r2", "acted"),
            (8, p3.as_str(), "r2", "overruled"),
            (9, missing.as_str(), "r3", "dismissed"),
            (10, p1.as_str(), "r3", "acted"),
        ];
        let records: Vec<Value> = rows
            .iter()
            .copied()
            .map(|row| response(row.0, row.1, row.2, row.3, row.0))
            .collect();
        let ids = records
            .iter()
            .map(|r| r["response_id"].as_str().unwrap().to_string())
            .collect();
        let path = write_responses(&dir, &records);
        (dir, path, packs, ids)
    }

    #[test]
    fn golden_report_counts_rates_join_and_hash() {
        let (dir, responses, packs, ids) = golden_fixture();
        let report = calibration_report(&responses, &packs, None).unwrap();

        assert_eq!(report["schema"], json!("alexandria.calibration.v1"));
        assert_eq!(report["responses_root"], json!(merkle_root(&ids)));
        assert_eq!(report["n_responses"], json!(10));
        assert!(report["window"].is_null());
        assert_eq!(
            report["actions"],
            json!({
                "ack": 2, "acted": 3, "overruled": 2, "dismissed": 2, "other": 1,
            })
        );
        assert_eq!(
            report["per_rule"]["r1"],
            json!({
                "n": 4, "ack": 1, "acted": 1, "overruled": 1, "dismissed": 1,
                "overrule_rate_milli": 250, "acted_rate_milli": 250,
            })
        );
        assert_eq!(
            report["per_rule"]["r2"],
            json!({
                "n": 4, "ack": 1, "acted": 1, "overruled": 1, "dismissed": 0,
                "overrule_rate_milli": 250, "acted_rate_milli": 250,
            })
        );
        assert_eq!(
            report["per_rule"]["r3"],
            json!({
                "n": 2, "ack": 0, "acted": 1, "overruled": 0, "dismissed": 1,
                "overrule_rate_milli": 0, "acted_rate_milli": 500,
            })
        );
        assert_eq!(
            report["per_scenario"]["sepsis"],
            json!({
                "n": 5, "ack": 1, "acted": 3, "overruled": 1, "dismissed": 0,
                "overrule_rate_milli": 200, "acted_rate_milli": 600,
            })
        );
        assert_eq!(
            report["per_scenario"]["cardiac"],
            json!({
                "n": 3, "ack": 0, "acted": 0, "overruled": 1, "dismissed": 1,
                "overrule_rate_milli": 333, "acted_rate_milli": 0,
            })
        );
        assert_eq!(
            report["per_scenario"]["unknown"],
            json!({
                "n": 2, "ack": 1, "acted": 0, "overruled": 0, "dismissed": 1,
                "overrule_rate_milli": 0, "acted_rate_milli": 0,
            })
        );
        assert_eq!(report["packs_joined"], 8);
        assert_eq!(report["packs_missing"], 2);

        let mut stripped = report.clone();
        let sha = stripped
            .as_object_mut()
            .unwrap()
            .remove("report_sha256")
            .unwrap();
        assert_eq!(sha, json!(canon_sha256(&stripped)));
        assert_eq!(sha, report["report_sha256"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn report_generation_is_deterministic() {
        let (dir, responses, packs, _) = golden_fixture();
        let a = calibration_report(&responses, &packs, Some(3)).unwrap();
        let b = calibration_report(&responses, &packs, Some(3)).unwrap();
        assert_eq!(a["report_sha256"], b["report_sha256"]);
        assert_eq!(canon(&a), canon(&b));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_packs_join_to_unknown_but_rule_counts_remain() {
        let dir = fixture_dir("missing");
        let absent_packs = dir.join("no-such-packs");
        let records = vec![
            response(1, &hex64(101), "r1", "ack", 1),
            response(2, &hex64(102), "r1", "overruled", 2),
        ];
        let path = write_responses(&dir, &records);
        let report = calibration_report(&path, &absent_packs, None).unwrap();

        assert_eq!(report["packs_joined"], 0);
        assert_eq!(report["packs_missing"], 2);
        assert_eq!(report["per_rule"]["r1"]["n"], 2);
        assert_eq!(report["per_rule"]["r1"]["overrule_rate_milli"], 500);
        assert_eq!(report["per_scenario"]["unknown"]["n"], 2);
        assert_eq!(report["per_scenario"].as_object().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_response_file_has_valid_empty_root() {
        let dir = fixture_dir("empty");
        let path = write_responses(&dir, &[]);
        let report = calibration_report(&path, &dir.join("packs"), None).unwrap();

        assert_eq!(report["n_responses"], json!(0));
        assert_eq!(report["responses_root"], json!(sha256_hex(b"")));
        assert_eq!(
            report["actions"],
            json!({
                "ack": 0, "acted": 0, "overruled": 0, "dismissed": 0, "other": 0,
            })
        );
        assert!(report["per_rule"].as_object().unwrap().is_empty());
        assert!(report["per_scenario"].as_object().unwrap().is_empty());
        assert_eq!(report["report_sha256"].as_str().unwrap().len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_use_file_order_and_trend_signs_are_correct() {
        let dir = fixture_dir("window");
        let pack = hex64(101);
        let records = vec![
            response(1, &pack, "baseline", "overruled", 900),
            response(2, &pack, "baseline", "acted", 800),
            response(3, &pack, "up", "ack", 100),
            response(4, &pack, "down", "overruled", 700),
            response(5, &pack, "up", "overruled", 600),
            response(6, &pack, "down", "ack", 500),
        ];
        let windows = rolling_windows(&records, 2);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0][0]["response_id"], json!(hex64(1)));
        assert_eq!(windows[0][1]["response_id"], json!(hex64(2)));
        let mut seven = records.clone();
        seven.push(response(7, &pack, "tail", "ack", 1));
        let windows = rolling_windows(&seven, 2);
        assert_eq!(windows.len(), 4);
        assert_eq!(windows[3].as_array().unwrap().len(), 1);

        let path = write_responses(&dir, &records);
        let report = calibration_report(&path, &dir.join("packs"), Some(2)).unwrap();
        assert_eq!(report["window"], json!({"size": 2, "index": 2, "of": 3}));
        let seven_path = write_responses(&dir, &seven);
        let partial = calibration_report(&seven_path, &dir.join("packs"), Some(2)).unwrap();
        assert_eq!(partial["window"], json!({"size": 2, "index": 3, "of": 4}));
        assert_eq!(
            report["per_rule"]["up"]["trend"],
            json!({
                "prev_overrule_rate_milli": 0, "delta_milli": 1000,
            })
        );
        assert_eq!(
            report["per_rule"]["down"]["trend"],
            json!({
                "prev_overrule_rate_milli": 1000, "delta_milli": -1000,
            })
        );
        assert!(report["per_rule"]["baseline"].get("trend").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effectiveness_formula_on_fixed_counts() {
        let dir = fixture_dir("effectiveness-formula");
        let packs = dir.join("packs");
        let sha_a = hex64(501);
        let sha_b = hex64(502);
        let sha_required = hex64(503);
        let sha_contra = hex64(504);
        let hash_a = write_verified_pack(
            &packs,
            "case-a",
            vec![doc_ref("a.md", &sha_a)],
            vec![doc_ref("required.md", &sha_required)],
            vec![doc_ref("contra.md", &sha_contra)],
        );
        let hash_b = write_verified_pack(
            &packs,
            "case-b",
            vec![doc_ref("b.md", &sha_b)],
            vec![],
            vec![],
        );

        let mut records = Vec::new();
        let mut n = 1u64;
        for action in ["acted", "acted", "acted", "acted", "overruled", "ack"] {
            records.push(response(n, &hash_a, "r1", action, n));
            n += 1;
        }
        for action in ["acted", "overruled", "dismissed", "dismissed"] {
            records.push(response(n, &hash_b, "r1", action, n));
            n += 1;
        }
        let responses = write_responses(&dir, &records);
        let out = dir.join("index/effectiveness.json");
        let eff = build_effectiveness(&responses, &packs, &out).unwrap();

        assert_eq!(eff["schema"], json!("alexandria.effectiveness.v1"));
        assert_eq!(eff["built_from"]["n_responses"], json!(10));
        let a = &eff["docs"][sha_a.as_str()];
        assert_eq!(a["doc_id"], json!("a.md"));
        assert_eq!(a["n"], json!(6));
        assert_eq!(a["acted"], json!(4));
        assert_eq!(a["overruled"], json!(1));
        assert_eq!(a["ack"], json!(1));
        assert_eq!(a["dismissed"], json!(0));
        assert_eq!(a["eff_milli"], json!(642));
        assert_eq!(a["evidence"].as_array().unwrap().len(), 6);
        assert_eq!(a["evidence"][0]["response_id"], json!(hex64(1)));
        assert_eq!(a["evidence"][0]["pack_hash"], json!(hash_a.clone()));

        let b = &eff["docs"][sha_b.as_str()];
        assert_eq!(b["n"], json!(4));
        assert_eq!(b["acted"], json!(1));
        assert_eq!(b["overruled"], json!(1));
        assert_eq!(b["ack"], json!(0));
        assert_eq!(b["dismissed"], json!(2));
        assert_eq!(b["eff_milli"], json!(-416));
        assert_eq!(eff["docs"][sha_required.as_str()]["n"], json!(6));
        assert_eq!(eff["docs"][sha_contra.as_str()]["n"], json!(6));

        let response_ids: Vec<String> = records
            .iter()
            .map(|r| r["response_id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            eff["built_from"]["responses_root"],
            json!(merkle_root(&response_ids))
        );
        let mut pack_leaves = vec![hash_a, hash_b];
        pack_leaves.sort();
        assert_eq!(
            eff["built_from"]["packs_root"],
            json!(merkle_root(&pack_leaves))
        );

        let mut leaves: Vec<String> = eff["docs"]
            .as_object()
            .unwrap()
            .values()
            .map(canon_sha256)
            .collect();
        leaves.sort();
        assert_eq!(eff["effectiveness_root"], json!(merkle_root(&leaves)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effectiveness_ignores_docs_not_committed_by_verified_pack() {
        let dir = fixture_dir("effectiveness-forge");
        let packs = dir.join("packs");
        let real_sha = hex64(511);
        let forged_sha = hex64(512);
        let invalid_sha = hex64(513);
        let hash = write_verified_pack(
            &packs,
            "case-real",
            vec![doc_ref("real.md", &real_sha)],
            vec![],
            vec![],
        );
        let invalid_hash = write_verified_pack(
            &packs,
            "case-invalid",
            vec![doc_ref("invalid.md", &invalid_sha)],
            vec![],
            vec![],
        );

        let invalid_path = packs.join("case-invalid.pack.json");
        let mut invalid: Value =
            serde_json::from_str(&std::fs::read_to_string(&invalid_path).unwrap()).unwrap();
        invalid["note"] = json!("tampered after pack_hash was committed");
        std::fs::write(
            &invalid_path,
            serde_json::to_string_pretty(&invalid).unwrap(),
        )
        .unwrap();

        let mut forged = response(1, &hash, "r1", "acted", 1);
        forged["cited_docs"] = json!([doc_ref("forged.md", &forged_sha)]);
        let invalid_response = response(2, &invalid_hash, "r1", "acted", 2);
        let responses = write_responses(&dir, &[forged, invalid_response]);
        let eff =
            build_effectiveness(&responses, &packs, &dir.join("index/effectiveness.json")).unwrap();

        let docs = eff["docs"].as_object().unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(eff["docs"][real_sha.as_str()]["n"], json!(1));
        assert!(!docs.contains_key(&forged_sha));
        assert!(!docs.contains_key(&invalid_sha));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effectiveness_build_is_deterministic() {
        let dir = fixture_dir("effectiveness-determinism");
        let packs = dir.join("packs");
        let sha = hex64(521);
        let hash = write_verified_pack(
            &packs,
            "case-det",
            vec![doc_ref("det.md", &sha)],
            vec![],
            vec![],
        );
        let records = vec![
            response(1, &hash, "r1", "ack", 1),
            response(2, &hash, "r1", "acted", 2),
        ];
        let responses = write_responses(&dir, &records);
        let out_a = dir.join("index/effectiveness-a.json");
        let out_b = dir.join("index/effectiveness-b.json");
        let a = build_effectiveness(&responses, &packs, &out_a).unwrap();
        let b = build_effectiveness(&responses, &packs, &out_b).unwrap();

        assert_eq!(a["effectiveness_root"], b["effectiveness_root"]);
        assert_eq!(canon(&a), canon(&b));
        assert_eq!(
            std::fs::read(&out_a).unwrap(),
            std::fs::read(&out_b).unwrap()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_lines_and_nonhex_ids_are_errors() {
        let dir = fixture_dir("errors");
        let bad_json = dir.join("bad.jsonl");
        std::fs::write(&bad_json, "{}\nnot-json\n").unwrap();
        let err = read_responses(&bad_json).unwrap_err().to_string();
        assert!(err.contains(":2"), "{err}");

        let mut record = response(1, &hex64(101), "r1", "ack", 1);
        record["response_id"] = json!("not-hex");
        let path = write_responses(&dir, &[record]);
        let err = calibration_report(&path, &dir.join("packs"), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("response_id is not hex"), "{err}");
        assert!(calibration_report(&path, &dir.join("packs"), Some(0)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thresholds_defaults_are_stable_and_match_spec_literals() {
        let dir = fixture_dir("thresholds-defaults");
        let path = dir.join("index/thresholds.json");
        let a = load_thresholds(&path).unwrap();
        let b = load_thresholds(&path).unwrap();
        assert_eq!(canon(&a), canon(&b));
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(canon(&a), canon(&disk));
        // rebuilding the defaults from scratch is byte-identical too
        assert_eq!(canon(&a), canon(&default_thresholds()));

        assert_eq!(a["schema"], json!("alexandria.thresholds.v1"));
        assert_eq!(a["active"], json!("t-v001"));
        let rules = active_rules(&a);
        assert_eq!(rules["k_severe"], json!({"k_min_milli": 6000}));
        assert_eq!(
            rules["k_trend"],
            json!({
            "k_min_milli": 5500, "rise_min_milli": 500, "floor_milli": 5000})
        );
        assert_eq!(
            rules["oliguria_trend"],
            json!({
            "min_consecutive_declines": 3, "ml_per_kg_h_milli": 500})
        );
        assert_eq!(
            rules["fluid_overload"],
            json!({
            "cum_min_ml": 2000, "spo2_drop_min": 2})
        );
        assert_eq!(rules["cr_trend"], json!({"baseline_ratio_milli": 1500}));

        let version = active_version(&a).unwrap();
        assert!(version["supersedes"].is_null());
        assert_eq!(version["rule_set_sha256"], json!(canon_sha256(&rules)));
        assert!(verify_threshold_version(&version));
        // thresholds_sha256 stable across independent reconstruction
        let v2 = active_version(&default_thresholds()).unwrap();
        assert_eq!(version["thresholds_sha256"], v2["thresholds_sha256"]);
        // creation fired the corpus-version hook exactly once
        let manifest = std::fs::read_to_string(dir.join("index/corpus-versions.jsonl")).unwrap();
        assert_eq!(manifest.lines().count(), 1);
        assert!(manifest.contains("threshold_change"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn propose_recalibration_is_deterministic_and_inactive() {
        let dir = fixture_dir("thresholds-propose");
        let path = dir.join("index/thresholds.json");
        let doc = load_thresholds(&path).unwrap();
        let current = active_version(&doc).unwrap();

        let (rdir, report_path, packs, _) = golden_fixture_in(dir.join("rep"));
        let report = calibration_report(&report_path, &packs, None).unwrap();
        let _ = rdir;

        let mut new_rules = current["rules"].clone();
        new_rules["k_severe"]["k_min_milli"] = json!(6200);

        let v1 = propose_recalibration(Some(&report), &current, &new_rules).unwrap();
        let v2 = propose_recalibration(Some(&report), &current, &new_rules).unwrap();
        assert_eq!(canon(&v1), canon(&v2), "proposal must be deterministic");
        assert_eq!(v1["version_id"], json!("t-v002"));
        assert_eq!(v1["supersedes"], json!("t-v001"));
        assert_eq!(v1["rules"]["k_severe"]["k_min_milli"], json!(6200));
        assert_eq!(v1["calibration"]["report_sha256"], report["report_sha256"]);
        assert_eq!(
            v1["calibration"]["responses_root"],
            report["responses_root"]
        );
        assert!(v1["calibration"]["window"].is_null());
        assert!(verify_threshold_version(&v1));

        let p1 = recalibration_payload(&current, &v1, Some(&report), "too noisy");
        let p2 = recalibration_payload(&current, &v1, Some(&report), "too noisy");
        assert_eq!(
            canon(&p1),
            canon(&p2),
            "event payload must be deterministic"
        );
        assert_eq!(p1["from_version"], json!("t-v001"));
        assert_eq!(p1["to_version"], json!("t-v002"));
        assert_eq!(p1["from_sha256"], current["thresholds_sha256"]);
        assert_eq!(p1["to_sha256"], v1["thresholds_sha256"]);
        assert_eq!(p1["changed_rules"], json!(["k_severe"]));
        assert_eq!(p1["diff"]["k_severe"]["to"]["k_min_milli"], json!(6200));
        assert_eq!(p1["rationale"], json!("too noisy"));
        // golden fixture: 2 overruled of 10 -> 200 milli
        assert_eq!(
            p1["calibration_evidence"]["overrule_rate_milli"],
            json!(200)
        );
        assert_eq!(
            p1["calibration_evidence"]["report_sha256"],
            report["report_sha256"]
        );

        let (changed, diff) = rules_diff(&current["rules"], &new_rules);
        assert_eq!(changed, vec!["k_severe".to_string()]);
        assert_eq!(diff["k_severe"]["from"]["k_min_milli"], json!(6000));

        // apply writes the version but never flips active
        let (applied, event) =
            apply_proposal(&path, Some(&report), &new_rules, "too noisy").unwrap();
        assert_eq!(applied["version_id"], json!("t-v002"));
        let after = load_thresholds(&path).unwrap();
        assert_eq!(after["active"], json!("t-v001"));
        assert_eq!(after["versions"].as_array().unwrap().len(), 2);
        assert_eq!(canon(&event["payload"]), canon(&p1));
        let log = std::fs::read_to_string(dir.join("index/recalibration-events.jsonl")).unwrap();
        assert_eq!(log.lines().count(), 1);
        let logged: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        assert_eq!(logged["type"], json!("recalibration"));
        // threshold_change hook recorded the new knowledge state
        let lines =
            crate::version::read_manifest(&dir.join("index/corpus-versions.jsonl")).unwrap();
        assert!(lines.len() >= 2);
        assert!(crate::version::verify_chain(&lines).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// golden_fixture variant rooted at an explicit directory (the propose test
    /// needs its report fixture inside the same tree).
    fn golden_fixture_in(dir: PathBuf) -> (PathBuf, PathBuf, PathBuf, Vec<String>) {
        std::fs::create_dir_all(&dir).unwrap();
        let packs = dir.join("packs");
        let p1 = hex64(101);
        let p2 = hex64(102);
        let p3 = hex64(103);
        let missing = hex64(199);
        write_pack(&packs, "case-1", &p1, "sepsis");
        write_pack(&packs, "case-2", &p2, "cardiac");
        write_pack(&packs, "case-3", &p3, "sepsis");
        let rows = [
            (1, p1.as_str(), "r1", "ack"),
            (2, p1.as_str(), "r1", "acted"),
            (3, p2.as_str(), "r1", "overruled"),
            (4, p2.as_str(), "r1", "dismissed"),
            (5, p2.as_str(), "r2", "snoozed"),
            (6, missing.as_str(), "r2", "ack"),
            (7, p3.as_str(), "r2", "acted"),
            (8, p3.as_str(), "r2", "overruled"),
            (9, missing.as_str(), "r3", "dismissed"),
            (10, p1.as_str(), "r3", "acted"),
        ];
        let records: Vec<Value> = rows
            .iter()
            .copied()
            .map(|row| response(row.0, row.1, row.2, row.3, row.0))
            .collect();
        let ids = records
            .iter()
            .map(|r| r["response_id"].as_str().unwrap().to_string())
            .collect();
        let path = write_responses(&dir, &records);
        (dir, path, packs, ids)
    }
}

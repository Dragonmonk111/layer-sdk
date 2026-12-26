//! Evidence pack: the artifact the high-context agent consumes — trajectory
//! digest + required protocols + what-not-to-do + analog cases + completeness
//! certificate, hash-committed and optionally signed. Plus Memory C's
//! clinician-response calibration hook.

use crate::canon::{
    canon, canon_sha256, merkle_root, pubkey_hex, sha256_hex, sign_hex, verify_hex,
};
use crate::index::{load_lit_index, load_registry};
use crate::patient::{
    case_with_effective_stream, deviation_features_with, evaluate_with,
    get_effective_series_points, get_series, load_or_build_patient_memory,
};
use crate::retrieve::{completeness_cert, find_analogs, retrieve_b_eff};
use anyhow::{anyhow, Result};
use ed25519_dalek::SigningKey;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn effectiveness_sidecar(index_path: &Path) -> Result<Option<Value>> {
    let Some(parent) = index_path.parent() else {
        return Ok(None);
    };
    crate::calibrate::load_effectiveness(&parent.join("effectiveness.json"))
}

#[allow(clippy::too_many_arguments)]
pub fn build_evidence_pack(
    case: &Value,
    priv_key: Option<&SigningKey>,
    corpus_dir: &Path,
    index_path: &Path,
    registry_path: &Path,
    cases_dir: &Path,
    memory_dir: &Path,
) -> Result<Value> {
    let effectiveness = effectiveness_sidecar(index_path)?;
    build_evidence_pack_eff(
        case,
        priv_key,
        corpus_dir,
        index_path,
        registry_path,
        cases_dir,
        memory_dir,
        effectiveness.as_ref(),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_evidence_pack_eff(
    case: &Value,
    priv_key: Option<&SigningKey>,
    corpus_dir: &Path,
    index_path: &Path,
    registry_path: &Path,
    cases_dir: &Path,
    memory_dir: &Path,
    effectiveness: Option<&Value>,
) -> Result<Value> {
    let pmem = load_or_build_patient_memory(case, memory_dir, false)?;
    // Retrieval and analog matching are legacy wide-row consumers. Give them
    // the effective clinical tape (non-superseded charted values; gaps omitted)
    // rather than allowing correction objects or missing cells to coerce to 0.
    let effective_case = case_with_effective_stream(case);
    let index = load_lit_index(index_path, corpus_dir)?;
    let registry = load_registry(registry_path)?;

    // Knowledge-state provenance: the active threshold rules are what actually
    // fire the alerts (t-v001 defaults = the original literals), and the pack
    // commits the corpus-version tip + threshold version + effectiveness root
    // before pack_hash. Missing pieces degrade to defaults/null/zero — never
    // fail a pack build on provenance.
    let index_dir = index_path.parent();
    let (rules, thresholds_version_id) = match index_dir {
        Some(dir) => {
            let t = crate::calibrate::load_thresholds(&dir.join("thresholds.json"))?;
            let active = crate::calibrate::active_version(&t);
            let rules = active
                .as_ref()
                .and_then(|v| v.get("rules"))
                .cloned()
                .unwrap_or_else(crate::patient::default_rules);
            let id = active
                .as_ref()
                .and_then(|v| v.get("version_id"))
                .and_then(Value::as_str)
                .unwrap_or("t-v001")
                .to_string();
            (rules, id)
        }
        None => (crate::patient::default_rules(), "t-v001".to_string()),
    };
    let (corpus_version_id, corpus_version_root) = index_dir
        .map(|d| crate::version::current_or_zero(&d.join("corpus-versions.jsonl")))
        .unwrap_or((0, sha256_hex(b"")));
    let effectiveness_root = effectiveness
        .and_then(|e| e.get("effectiveness_root"))
        .cloned()
        .unwrap_or(Value::Null);

    let alerts_raw = evaluate_with(case, &rules);
    let alerts: Vec<(String, String, String)> = alerts_raw
        .into_iter()
        .map(|(p, r, s)| (p.to_string(), r.to_string(), s))
        .collect();
    let ret = retrieve_b_eff(
        &effective_case,
        &alerts,
        &index,
        &registry,
        corpus_dir,
        6,
        effectiveness,
    );
    // find_analogs is a legacy consumer that indexes the last wide row
    // directly and coerces absent values to zero. Use it only when the last
    // effective row genuinely has both numeric inputs; otherwise analog
    // matching would silently treat missingness as anuria/normal values.
    let analog_inputs_present = effective_case["stream"]
        .as_array()
        .and_then(|rows| rows.last())
        .map(|row| row["k"].is_number() && row["urine_ml"].is_number())
        .unwrap_or(false);
    let analogs = if analog_inputs_present {
        find_analogs(&effective_case, cases_dir, 2)
    } else {
        Vec::new()
    };

    let mut retrieved_ids: Vec<String> = Vec::new();
    for d in ret["retrieved"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .chain(ret["required_docs"].as_array().unwrap_or(&vec![]))
    {
        retrieved_ids.push(d["doc_id"].as_str().unwrap().to_string());
    }
    let required_ids: Vec<String> = ret["required"]["required"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let required_concepts: Vec<String> = ret["required"]["required_concepts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for d in ret["retrieved"]
        .as_array()
        .unwrap_or(&vec![])
        .iter()
        .chain(ret["required_docs"].as_array().unwrap_or(&vec![]))
    {
        for c in d["concepts"].as_array().unwrap_or(&vec![]) {
            covered.insert(c.as_str().unwrap().to_string());
        }
    }
    let cert = completeness_cert(&required_ids, &retrieved_ids, &required_concepts, &covered);

    let mut streams = Map::new();
    let mut series_resolution = Map::new();
    let mut stream_points = Map::new();
    if let Some(series_obj) = pmem["series"].as_object() {
        for (key, series) in series_obj {
            streams.insert(key.clone(), json!(get_series(&pmem, key)));
            if series.get("resolution").is_some() {
                series_resolution.insert(
                    key.clone(),
                    <Value as Clone>::clone(&series["resolution"]),
                );
                stream_points.insert(
                    key.clone(),
                    json!({
                        "committed": <Value as Clone>::clone(&series["points"]),
                        "effective": get_effective_series_points(&pmem, key),
                    }),
                );
            }
        }
    }
    let source_stream_sha256 = canon_sha256(&case["stream"]);
    let effective_stream_sha256 = canon_sha256(&effective_case["stream"]);
    let series_sha256 = case.get("series").map(canon_sha256);
    let chart_series_sha256 = case.get("chart_series").map(canon_sha256);
    let series_input_present = series_sha256.is_some() || chart_series_sha256.is_some();
    let mut pack = json!({
        "schema": "alexandria.pack.v1",
        "case_id": case["case_id"],
        "scenario": case["scenario"],
        "patient_memory_root": pmem["memory_root"],
        "lit_index_root": index["index_root"],
        "trajectory_digest": {
            "streams": streams,
            "hours": effective_case["stream"].as_array().unwrap().iter()
                .map(|p| p["hour"].clone()).collect::<Vec<_>>(),
            "baselines": pmem["baselines"],
            "deviation_features": deviation_features_with(case, &rules),
            "stream_sha256": source_stream_sha256.clone(),
        },
        "alerts": alerts.iter().map(|(p, r, s)| json!({
            "priority": p, "rule": r, "reasons": [s],
        })).collect::<Vec<_>>(),
        "required_protocols": {
            "set": ret["required"]["required"],
            "source": ret["required"]["source"],
            "docs": ret["required_docs"],
        },
        "retrieved": ret["retrieved"],
        "what_not_to_do": ret["what_not_to_do"],
        "analog_cases": analogs,
        "completeness": cert,
        "corpus_version_id": corpus_version_id,
        "corpus_version_root": corpus_version_root,
        "thresholds_version_id": thresholds_version_id,
        "effectiveness_root": effectiveness_root,
        "note": "synthetic — no PHI; pack_hash binds trajectory+required+retrieved+completeness+knowledge-state provenance",
    });
    // Correction/missingness evidence is additive. Pure legacy cases produce
    // the pre-upgrade pack shape byte-identically; enriched tapes additionally
    // carry the deterministic resolution view needed by pack consumers.
    if !series_resolution.is_empty() || series_input_present || source_stream_sha256 != effective_stream_sha256 {
        if let Some(digest) = pack["trajectory_digest"].as_object_mut() {
            digest.insert(
                "stream_semantics".to_string(),
                json!("streams are effective non-superseded charted values; not_charted gaps are omitted, never zero"),
            );
            digest.insert(
                "effective_stream_sha256".to_string(),
                json!(effective_stream_sha256),
            );
            if let Some(sha) = series_sha256 {
                digest.insert("series_sha256".to_string(), json!(sha));
            }
            if let Some(sha) = chart_series_sha256 {
                digest.insert("chart_series_sha256".to_string(), json!(sha));
            }
            if !series_resolution.is_empty() {
                digest.insert("series_resolution".to_string(), Value::Object(series_resolution));
                digest.insert("stream_points".to_string(), Value::Object(stream_points));
            }
        }
    }
    pack["pack_hash"] = json!(canon_sha256(&pack));
    if let Some(key) = priv_key {
        pack["agent_pubkey"] = json!(pubkey_hex(key));
        let sig = sign_hex(key, &hex::decode(pack["pack_hash"].as_str().unwrap())?);
        pack["pack_sig"] = json!(sig);
    }
    Ok(pack)
}

pub fn verify_pack(pack: &Value) -> Vec<String> {
    let mut fails = Vec::new();
    let mut stripped = pack.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("pack_hash");
        obj.remove("pack_sig");
        obj.remove("agent_pubkey");
    }
    if canon_sha256(&stripped) != pack["pack_hash"] {
        fails.push("pack_hash mismatch".to_string());
    }
    let cert = &pack["completeness"];
    if !cert.is_null() {
        let mut c = cert.clone();
        if let Some(obj) = c.as_object_mut() {
            obj.remove("certificate_sha256");
        }
        if canon_sha256(&c) != cert["certificate_sha256"] {
            fails.push("completeness certificate hash mismatch".to_string());
        }
    }
    if pack.get("pack_sig").is_some() && pack.get("agent_pubkey").is_some() {
        let ok = verify_hex(
            pack["agent_pubkey"].as_str().unwrap_or(""),
            &hex::decode(pack["pack_hash"].as_str().unwrap_or("")).unwrap_or_default(),
            pack["pack_sig"].as_str().unwrap_or(""),
        );
        if !ok {
            fails.push("pack signature invalid".to_string());
        }
    }
    fails
}

pub fn pack_to_event(pack: &Value, priv_key: &SigningKey, seq: u64) -> Value {
    crate::events::make_event(
        priv_key,
        seq,
        "evidence_pack",
        &json!({
            "pack_hash": pack["pack_hash"],
            "pack_sha256": canon_sha256(pack),
            "completeness": pack["completeness"]["verdict"],
        }),
    )
}

/// ICU bundle (same event format as the existing demo) + evidence_pack event.
pub fn produce_alexandria_bundle(
    case: &Value,
    priv_key: &SigningKey,
    outdir: &Path,
    packs_dir: &Path,
    corpus_dir: &Path,
) -> Result<(Value, Value)> {
    std::fs::create_dir_all(outdir)?;
    std::fs::create_dir_all(packs_dir)?;
    let index_path = corpus_dir.parent().unwrap().join("index/lit-index.json");
    let registry_path = corpus_dir
        .parent()
        .unwrap()
        .join("index/scenario-registry.json");
    let cases_dir = corpus_dir.parent().unwrap().join("cases");
    let memory_dir = corpus_dir.parent().unwrap().join("memory");

    let pack = build_evidence_pack(
        case,
        Some(priv_key),
        corpus_dir,
        &index_path,
        &registry_path,
        &cases_dir,
        &memory_dir,
    )?;

    // Bundle: the same event schema as the Python demo (case, stream, alerts,
    // retrieve, output) + the evidence_pack event.
    let mut events = crate::events::base_events(case, priv_key);
    events.push(pack_to_event(&pack, priv_key, events.len() as u64));
    let leaves: Vec<String> = events
        .iter()
        .map(|e| e["payload_sha256"].as_str().unwrap().to_string())
        .collect();
    let root = merkle_root(&leaves);
    let narrative = crate::events::alert_narrative(case);
    let bundle = json!({
        "bundle_version": 1,
        "kind": "icu-trend-alert",
        "agent_pubkey": pubkey_hex(priv_key),
        "case_id": case["case_id"],
        "scenario": case["scenario"],
        "alerts": pack["alerts"].clone(),
        "narrative": narrative,
        "output": narrative,
        "output_sha256": sha256_hex(narrative.as_bytes()),
        "events": events,
        "evidence_pack_hash": pack["pack_hash"],
        "merkle_root": root,
        "bundle_sig": sign_hex(priv_key, &hex::decode(&root)?),
        "note": "synthetic ICU stream — no PHI; commitments bind to hashes",
    });
    let case_id = case["case_id"].as_str().unwrap();
    std::fs::write(
        outdir.join(format!("{case_id}.alexandria.bundle.json")),
        serde_json::to_string_pretty(&bundle)?,
    )?;
    std::fs::write(
        packs_dir.join(format!("{case_id}.pack.json")),
        serde_json::to_string_pretty(&pack)?,
    )?;
    Ok((bundle, pack))
}

/// Memory C — clinician response calibration hook (append-only JSONL).
#[allow(clippy::too_many_arguments)]
pub fn record_response(
    path: &Path,
    bundle_root: &str,
    pack_hash: &str,
    case_id: &str,
    alert_rule: &str,
    action: &str,
    clinician_id_sha256: &str,
    ts_ns: u64,
    overrule_reason: Option<&str>,
    latency_s: Option<u64>,
    clinician_priv: Option<&SigningKey>,
) -> Result<Value> {
    let mut rec = json!({
        "schema": "alexandria.response.v1",
        "case_id": case_id,
        "bundle_root": bundle_root,
        "pack_hash": pack_hash,
        "alert_rule": alert_rule,
        "action": action,
        "clinician_id_sha256": clinician_id_sha256,
        "overrule_reason": overrule_reason,
        "latency_s": latency_s,
        "ts_ns": ts_ns,
    });
    rec["response_id"] = json!(canon_sha256(&rec));
    if let Some(key) = clinician_priv {
        let sig = sign_hex(key, &hex::decode(rec["response_id"].as_str().unwrap())?);
        rec["clinician_sig"] = json!(sig);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(&rec)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(format!("{line}\n").as_bytes())?;
    Ok(rec)
}

use std::io::Write;

/// Memory C outcome events (spec §4b, schema alexandria.outcome.v1) — one line
/// per admission in responses/patient-outcomes.jsonl, same append-only rules
/// as clinician responses. Clinician response measures what the user DID;
/// the outcome_class records whether the patient got BETTER. alert_refs cite
/// the pack_hash values of every alert fired during the admission, linking
/// outcome -> alert chain -> evidence pack -> corpus version in one graph walk.
/// Calibration v1 does not consume outcomes; they accumulate from day one so
/// outcome-weighted effectiveness (v2) can be replayed later.
pub const OUTCOME_CLASSES: &[&str] = &[
    "improved",
    "unchanged",
    "deteriorated",
    "expired",
    "transferred",
];

#[allow(clippy::too_many_arguments)]
pub fn record_outcome(
    path: &Path,
    patient_key: &str,
    alert_refs: &[String],
    discharge_summary_sha256: &str,
    outcome_class: &str,
    los_hours: u64,
    recorded_by: &str,
    ts_ns: u64,
    recorder_priv: Option<&SigningKey>,
) -> Result<Value> {
    if !OUTCOME_CLASSES.contains(&outcome_class) {
        return Err(anyhow!(
            "outcome_class {outcome_class} not in controlled vocabulary {OUTCOME_CLASSES:?}"
        ));
    }
    let mut rec = json!({
        "schema": "alexandria.outcome.v1",
        "patient_key": patient_key,
        "alert_refs": alert_refs,
        "discharge_summary_sha256": discharge_summary_sha256,
        "outcome_class": outcome_class,
        "los_hours": los_hours,
        "recorded_by": recorded_by,
        "ts_ns": ts_ns,
    });
    rec["outcome_id"] = json!(canon_sha256(&rec));
    if let Some(key) = recorder_priv {
        let sig = sign_hex(key, &hex::decode(rec["outcome_id"].as_str().unwrap())?);
        rec["recorder_sig"] = json!(sig);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(&rec)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(format!("{line}\n").as_bytes())?;
    Ok(rec)
}

#[cfg(test)]
mod tests {
    use super::{build_evidence_pack, build_evidence_pack_eff};
    use crate::canon::{canon, sha256_hex};
    use serde_json::{json, Map};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    fn fixture_dir(name: &str) -> PathBuf {
        let n = NEXT_DIR.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "amla-pack-{name}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    fn evidence_pack_wires_effectiveness_as_an_option() {
        let dir = fixture_dir("effectiveness-option");
        let corpus = dir.join("guidelines");
        let index_dir = dir.join("index");
        let cases = dir.join("cases");
        let memory = dir.join("memory");
        for path in [&corpus, &index_dir, &cases, &memory] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(corpus.join("a.md"), "alpha").unwrap();
        std::fs::write(corpus.join("z.md"), "alpha alpha").unwrap();
        let sha_a = sha256_hex(b"alpha");
        let sha_z = sha256_hex(b"alpha alpha");
        let mut docs = Map::new();
        for (name, sha) in [("a.md", sha_a.as_str()), ("z.md", sha_z.as_str())] {
            docs.insert(
                name.to_string(),
                json!({
                    "doc_sha256": sha,
                    "concepts": [],
                    "roles": {},
                }),
            );
        }
        let index = json!({"docs": docs, "index_root": sha256_hex(b"index")});
        let index_path = index_dir.join("lit-index.json");
        std::fs::write(&index_path, serde_json::to_string_pretty(&index).unwrap()).unwrap();
        let registry_path = index_dir.join("scenario-registry.json");
        let case = json!({
            "case_id": "case-eff",
            "scenario": "unknown",
            "narrative": "alpha",
            "weight_kg": 70,
            "baseline_creatinine": 1,
            "stream": [{"hour": 0, "k": 4, "urine_ml": 50}],
        });

        let _ = build_evidence_pack_eff(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
            None,
        )
        .unwrap();
        let explicit_none = build_evidence_pack_eff(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
            None,
        )
        .unwrap();
        let absent_sidecar = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();
        assert_eq!(canon(&explicit_none), canon(&absent_sidecar));
        let ids: Vec<&str> = explicit_none["retrieved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["doc_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["z.md", "a.md"]);
        assert!(explicit_none["retrieved"][0]["score_breakdown"]
            .get("effectiveness")
            .is_none());

        let mut eff_docs = Map::new();
        eff_docs.insert(sha_a, json!({"eff_milli": 100, "n": 1}));
        eff_docs.insert(sha_z, json!({"eff_milli": 0, "n": 1}));
        let effectiveness = json!({
            "schema": "alexandria.effectiveness.v1",
            "docs": eff_docs,
        });
        std::fs::write(
            index_dir.join("effectiveness.json"),
            serde_json::to_string_pretty(&effectiveness).unwrap(),
        )
        .unwrap();
        let explicit_some = build_evidence_pack_eff(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
            Some(&effectiveness),
        )
        .unwrap();
        let automatic = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();
        assert_eq!(canon(&explicit_some), canon(&automatic));
        let ids: Vec<&str> = explicit_some["retrieved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["doc_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a.md", "z.md"]);
        assert_eq!(
            explicit_some["retrieved"][0]["score_breakdown"]["effectiveness"],
            json!(1)
        );
        assert_eq!(
            explicit_some["retrieved"][0]["score_breakdown"]["effectiveness_n"],
            json!(1)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_index_fixture(dir: &std::path::Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
        let corpus = dir.join("guidelines");
        let index_dir = dir.join("index");
        let cases = dir.join("cases");
        let memory = dir.join("memory");
        for path in [&corpus, &index_dir, &cases, &memory] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(corpus.join("a.md"), "alpha potassium").unwrap();
        let sha_a = sha256_hex(b"alpha potassium");
        let mut docs = Map::new();
        docs.insert(
            "a.md".to_string(),
            json!({
                "doc_sha256": sha_a,
                "concepts": [],
                "roles": {},
            }),
        );
        let index = json!({"docs": docs, "index_root": sha256_hex(b"index")});
        let index_path = index_dir.join("lit-index.json");
        std::fs::write(&index_path, serde_json::to_string_pretty(&index).unwrap()).unwrap();
        (corpus, index_dir, cases, memory, index_path)
    }

    fn firing_case() -> serde_json::Value {
        json!({
            "case_id": "case-prov",
            "scenario": "unknown",
            "narrative": "alpha",
            "weight_kg": 70,
            "baseline_creatinine": 1,
            "stream": [
                {"hour": 0, "k": 4.9, "urine_ml": 55, "creatinine": 1.0,
                 "spo2": 98, "fluid_balance_cum_ml": 500},
                {"hour": 1, "k": 5.4, "urine_ml": 45, "creatinine": 1.1,
                 "spo2": 96, "fluid_balance_cum_ml": 1100},
                {"hour": 2, "k": 5.9, "urine_ml": 35, "creatinine": 1.3,
                 "spo2": 95, "fluid_balance_cum_ml": 1700},
                {"hour": 3, "k": 6.4, "urine_ml": 25, "creatinine": 1.6,
                 "spo2": 93, "fluid_balance_cum_ml": 2300},
            ],
        })
    }

    #[test]
    fn verify_pack_passes_with_provenance_fields() {
        let dir = fixture_dir("provenance");
        let (corpus, index_dir, cases, memory, index_path) = write_index_fixture(&dir);
        let registry_path = index_dir.join("scenario-registry.json");
        let case = firing_case();
        let pack = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();

        for field in [
            "corpus_version_id",
            "corpus_version_root",
            "thresholds_version_id",
            "effectiveness_root",
        ] {
            assert!(pack.get(field).is_some(), "pack missing {field}");
        }
        assert_eq!(pack["thresholds_version_id"], json!("t-v001"));
        assert!(pack["effectiveness_root"].is_null());
        assert!(super::verify_pack(&pack).is_empty());

        // registry + thresholds creation hooked two corpus versions; the pack
        // commits the tip
        let manifest = index_dir.join("corpus-versions.jsonl");
        let lines = crate::version::read_manifest(&manifest).unwrap();
        assert!(
            lines.len() >= 2,
            "expected creation hooks, got {}",
            lines.len()
        );
        assert!(crate::version::verify_chain(&lines).is_empty());
        let tip = lines.last().unwrap();
        assert_eq!(pack["corpus_version_id"], tip["version_id"]);
        assert_eq!(pack["corpus_version_root"], tip["version_root"]);

        // threshold rules in force are the t-v001 defaults — byte-identical
        // alerts to the pre-refactor evaluate
        assert!(pack["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["rule"] == json!("k_severe")));
        assert!(pack["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["rule"] == json!("cr_trend")));

        // rebuild is byte-identical (provenance stable)
        let again = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();
        assert_eq!(canon(&pack), canon(&again));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_manifest_yields_version_zero_and_empty_hash() {
        let dir = fixture_dir("no-manifest");
        let (corpus, index_dir, cases, memory, index_path) = write_index_fixture(&dir);
        // pre-create registry + thresholds so no creation hooks fire
        let registry_path = index_dir.join("scenario-registry.json");
        std::fs::write(
            &registry_path,
            serde_json::to_string_pretty(&crate::index::default_registry()).unwrap(),
        )
        .unwrap();
        std::fs::write(
            index_dir.join("thresholds.json"),
            serde_json::to_string_pretty(&crate::calibrate::default_thresholds()).unwrap(),
        )
        .unwrap();
        let case = firing_case();
        let pack = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();

        assert!(!index_dir.join("corpus-versions.jsonl").exists());
        assert_eq!(pack["corpus_version_id"], json!(0));
        assert_eq!(pack["corpus_version_root"], json!(sha256_hex(b"")));
        assert!(super::verify_pack(&pack).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_pipeline_index_build_hooks_and_hash_recompute() {
        let dir = fixture_dir("pipeline");
        let corpus = dir.join("guidelines");
        let index_dir = dir.join("index");
        let cases = dir.join("cases");
        let memory = dir.join("memory");
        for path in [&corpus, &index_dir, &cases, &memory] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(
            corpus.join("hyperkalemia-management.md"),
            "# Hyperkalemia\npotassium management",
        )
        .unwrap();
        let index_path = index_dir.join("lit-index.json");
        let index = crate::index::build_lit_index(&corpus, &index_path, false).unwrap();
        assert!(index["docs"]
            .as_object()
            .unwrap()
            .contains_key("hyperkalemia-management.md"));

        // the index build itself is a versioned knowledge-state change
        let lines =
            crate::version::read_manifest(&index_dir.join("corpus-versions.jsonl")).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["reason"], json!("index_build"));
        assert_eq!(lines[0]["lit_index_root"], index["index_root"]);
        assert_eq!(lines[0]["version_id"], json!(1));

        // rebuilding an unchanged index does not append
        crate::index::build_lit_index(&corpus, &index_path, false).unwrap();
        let lines =
            crate::version::read_manifest(&index_dir.join("corpus-versions.jsonl")).unwrap();
        assert_eq!(lines.len(), 1, "unchanged inputs must not append");

        // full pipeline -> pack; verify every committed hash recomputes
        let registry_path = index_dir.join("scenario-registry.json");
        let case = firing_case();
        let pack = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();
        assert!(super::verify_pack(&pack).is_empty());
        let mut stripped = pack.clone();
        stripped.as_object_mut().unwrap().remove("pack_hash");
        assert_eq!(
            crate::canon::canon_sha256(&stripped),
            pack["pack_hash"].as_str().unwrap()
        );

        let lines =
            crate::version::read_manifest(&index_dir.join("corpus-versions.jsonl")).unwrap();
        assert!(crate::version::verify_chain(&lines).is_empty());
        let reasons: Vec<&str> = lines.iter().filter_map(|l| l["reason"].as_str()).collect();
        assert!(reasons.contains(&"index_build"));
        assert!(reasons.contains(&"registry_change"));
        assert!(reasons.contains(&"threshold_change"));
        let tip = lines.last().unwrap();
        assert_eq!(pack["corpus_version_id"], tip["version_id"]);
        assert_eq!(pack["corpus_version_root"], tip["version_root"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nondefault_active_thresholds_change_alerts_and_pack_hash() {
        let dir = fixture_dir("active-thresholds");
        let (corpus, index_dir, cases, memory, index_path) = write_index_fixture(&dir);
        let registry_path = index_dir.join("scenario-registry.json");
        let case = firing_case();
        let baseline = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();

        // flip active to a raised-threshold version (governance action = file edit)
        let mut doc =
            crate::calibrate::load_thresholds(&index_dir.join("thresholds.json")).unwrap();
        let current = crate::calibrate::active_version(&doc).unwrap();
        let mut new_rules = current["rules"].clone();
        new_rules["k_severe"]["k_min_milli"] = json!(6500);
        let v2 = crate::calibrate::propose_recalibration(None, &current, &new_rules).unwrap();
        doc["versions"].as_array_mut().unwrap().push(v2);
        doc["active"] = json!("t-v002");
        std::fs::write(
            index_dir.join("thresholds.json"),
            serde_json::to_string_pretty(&doc).unwrap(),
        )
        .unwrap();

        let raised = build_evidence_pack(
            &case,
            None,
            &corpus,
            &index_path,
            &registry_path,
            &cases,
            &memory,
        )
        .unwrap();
        assert_eq!(raised["thresholds_version_id"], json!("t-v002"));
        assert!(
            raised["alerts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|a| a["rule"] != json!("k_severe")),
            "k 6.4 < 6.5 must not fire k_severe"
        );
        assert!(baseline["alerts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["rule"] == json!("k_severe")));
        assert_ne!(
            pack_hash_of(&baseline),
            pack_hash_of(&raised),
            "threshold change must change pack_hash"
        );
        assert!(super::verify_pack(&raised).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pack_hash_of(pack: &serde_json::Value) -> String {
        pack["pack_hash"].as_str().unwrap().to_string()
    }

    #[test]
    fn outcome_events_append_and_validate() {
        use super::record_outcome;
        let dir = fixture_dir("outcomes");
        let path = dir.join("responses/patient-outcomes.jsonl");
        let refs = vec![sha256_hex(b"pack-1"), sha256_hex(b"pack-2")];
        let rec = record_outcome(
            &path,
            "patient-key-1",
            &refs,
            &sha256_hex(b"discharge"),
            "improved",
            96,
            "recorder-1",
            1_000,
            None,
        )
        .unwrap();
        assert_eq!(rec["schema"], json!("alexandria.outcome.v1"));
        assert_eq!(rec["patient_key"], json!("patient-key-1"));
        assert_eq!(rec["alert_refs"], json!(refs));
        assert_eq!(rec["outcome_class"], json!("improved"));
        assert_eq!(rec["los_hours"], json!(96));
        assert_eq!(rec["outcome_id"].as_str().unwrap().len(), 64);

        // outcome_id recomputes over the record minus the id (same pattern as responses)
        let mut stripped = rec.clone();
        stripped.as_object_mut().unwrap().remove("outcome_id");
        assert_eq!(
            crate::canon::canon_sha256(&stripped),
            rec["outcome_id"].as_str().unwrap()
        );

        // deterministic: identical inputs produce identical outcome_id
        let again = record_outcome(
            &path,
            "patient-key-1",
            &refs,
            &sha256_hex(b"discharge"),
            "improved",
            96,
            "recorder-1",
            1_000,
            None,
        )
        .unwrap();
        assert_eq!(rec["outcome_id"], again["outcome_id"]);

        // append-only: two lines in file order
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);

        // controlled vocabulary is enforced
        let err = record_outcome(
            &path,
            "patient-key-1",
            &refs,
            &sha256_hex(b"discharge"),
            "miraculous",
            96,
            "recorder-1",
            1_000,
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("controlled vocabulary"), "{err}");
        for class in super::OUTCOME_CLASSES.iter().copied() {
            assert!(
                record_outcome(&path, "p", &[], &sha256_hex(b"d"), class, 1, "r", 1, None).is_ok()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

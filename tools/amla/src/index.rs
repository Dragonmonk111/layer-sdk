//! Memory B — literature memory: sidecar index over the guideline corpus
//! (byte-identical corpus; committed hashes stay valid), concept synonyms,
//! and the per-scenario required-protocol registry.

use crate::canon::{merkle_root, sha256_hex};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

pub const CONCEPT_SYNONYMS: &[(&str, &[&str])] = &[
    ("oliguria", &["oliguria", "urine output", "urinary output"]),
    (
        "hyperkalemia",
        &["hyperkalaemia", "hyperkalemia", "potassium", "k+"],
    ),
    ("aki", &["acute kidney injury", "aki", "kdigo", "renal"]),
    (
        "fluid_balance",
        &["fluid balance", "fluid overload", "positive balance"],
    ),
    (
        "nephrotoxin",
        &[
            "nephrotoxin",
            "nsaid",
            "aminoglycoside",
            "vancomycin",
            "ace inhibitor",
            "contrast",
        ],
    ),
    ("sepsis", &["sepsis", "septic", "qsofa", "lactate"]),
];

pub const RULE_CONCEPTS: &[(&str, &[&str])] = &[
    ("oliguria_trend", &["aki", "oliguria"]),
    ("k_trend", &["hyperkalemia"]),
    ("k_severe", &["hyperkalemia"]),
    ("fluid_overload", &["fluid_balance"]),
    ("cr_trend", &["aki"]),
];

pub fn default_registry() -> Value {
    json!({
        "schema": "alexandria.scenario-registry.v1",
        "scenarios": {
            "evolving-aki": {
                "required_protocols": ["aki-kdigo.md", "hyperkalemia-management.md"],
                "required_concepts": ["aki", "oliguria", "hyperkalemia"],
                "contraindication_concepts": ["nephrotoxin", "fluid_balance"],
            },
            "hyperkalemia": {
                "required_protocols": ["hyperkalemia-management.md"],
                "required_concepts": ["hyperkalemia", "potassium"],
                "contraindication_concepts": ["nephrotoxin"],
            },
            "fluid-overload": {
                "required_protocols": ["fluid-stewardship.md"],
                "required_concepts": ["fluid_balance"],
                "contraindication_concepts": ["fluid_balance"],
            },
            "stable-control": {
                "required_protocols": [],
                "required_concepts": [],
                "contraindication_concepts": [],
            },
        },
        "fallback": {"required_protocols": [], "required_concepts": [],
                     "contraindication_concepts": []},
    })
}

fn doc_title_headings(body: &str) -> (String, Vec<String>) {
    let mut title = String::new();
    let mut headings = Vec::new();
    for line in body.lines() {
        if let Some(t) = line.strip_prefix("# ") {
            if title.is_empty() {
                title = t.trim().to_string();
            }
        } else if let Some(h) = line.strip_prefix("## ") {
            headings.push(h.trim().to_string());
        }
    }
    (title, headings)
}

pub fn build_lit_index(corpus_dir: &Path, index_path: &Path, _init: bool) -> Result<Value> {
    let mut docs = Map::new();
    let mut entries: Vec<(String, String)> = Vec::new(); // (name, body)
    for entry in std::fs::read_dir(corpus_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().map(|e| e == "md").unwrap_or(false) {
            let body = crate::canon::read_text_normalized(&path)?;
            entries.push((entry.file_name().to_string_lossy().to_string(), body));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let existing: Map<String, Value> = if index_path.exists() {
        let text = std::fs::read_to_string(index_path)?;
        let v: Value = serde_json::from_str(&text)?;
        v["docs"].as_object().cloned().unwrap_or_default()
    } else {
        Map::new()
    };

    for (name, body) in &entries {
        let (title, headings) = doc_title_headings(body);
        let doc_hash = sha256_hex(body.as_bytes());
        let mut concepts: Vec<String> = Vec::new();
        let mut roles = json!({});
        let mut cautions: Vec<String> = Vec::new();
        if let Some(old) = existing.get(name) {
            if let Some(old_hash) = old["doc_sha256"].as_str() {
                if old_hash != doc_hash {
                    bail!(
                        "INDEX DRIFT: {name} changed since index was built \
                           (index {old_hash} != live {doc_hash})"
                    );
                }
            }
            concepts = old["concepts"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            roles = old["roles"].clone();
            cautions = old["cautions"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
        }
        let lowered = body.to_lowercase();
        for (concept, syns) in CONCEPT_SYNONYMS {
            if syns.iter().any(|s| lowered.contains(s)) {
                concepts.push(concept.to_string());
            }
        }
        concepts.sort();
        concepts.dedup();
        docs.insert(
            name.clone(),
            json!({
                "doc_sha256": doc_hash, "title": title, "headings": headings,
                "concepts": concepts, "roles": roles, "cautions": cautions,
            }),
        );
    }

    let mut concept_to_docs: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut role_to_docs: BTreeMap<String, BTreeMap<String, Vec<String>>> = BTreeMap::new();
    for (name, entry) in &docs {
        for c in entry["concepts"].as_array().unwrap_or(&vec![]) {
            concept_to_docs
                .entry(c.as_str().unwrap().to_string())
                .or_default()
                .push(name.clone());
        }
        if let Some(roles) = entry["roles"].as_object() {
            for (scen, role) in roles {
                role_to_docs
                    .entry(scen.clone())
                    .or_default()
                    .entry(role.as_str().unwrap().to_string())
                    .or_default()
                    .push(name.clone());
            }
        }
    }

    let mut leaves: Vec<String> = docs
        .values()
        .map(|e| e["doc_sha256"].as_str().unwrap().to_string())
        .collect();
    leaves.sort();
    let index = json!({
        "schema": "alexandria.lit-index.v1",
        "built_from": "guidelines/",
        "docs": docs,
        "concept_to_docs": concept_to_docs,
        "role_to_docs": role_to_docs,
        "index_root": merkle_root(&leaves),
    });
    if let Some(parent) = index_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(index_path, serde_json::to_string_pretty(&index)?)?;
    std::fs::write(
        index_path.parent().unwrap().join("lit-index.sha256"),
        sha256_hex(std::fs::read_to_string(index_path)?.as_bytes()),
    )?;
    if let Some(dir) = index_path.parent() {
        crate::version::hook(dir, "index_build")?;
    }
    Ok(index)
}

pub fn load_lit_index(index_path: &Path, corpus_dir: &Path) -> Result<Value> {
    let index: Value = serde_json::from_str(&std::fs::read_to_string(index_path)?)?;
    for (name, entry) in index["docs"].as_object().unwrap_or(&Map::new()) {
        let live = corpus_dir.join(name);
        if !live.exists() {
            bail!("INDEX DRIFT: {name} missing from corpus");
        }
        let body = crate::canon::read_text_normalized(&live)?;
        if sha256_hex(body.as_bytes()) != entry["doc_sha256"] {
            bail!("INDEX DRIFT: {name} hash mismatch vs corpus");
        }
    }
    Ok(index)
}

pub fn load_registry(path: &Path) -> Result<Value> {
    if path.exists() {
        return Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let reg = default_registry();
    std::fs::write(path, serde_json::to_string_pretty(&reg)?)?;
    if let Some(dir) = path.parent() {
        // best-effort: registry creation is a knowledge-state change, but a
        // manifest write failure must never take down a pack build
        let _ = crate::version::hook(dir, "registry_change");
    }
    Ok(reg)
}

pub fn required_set(case: &Value, registry: &Value) -> Value {
    let scenario = case["scenario"].as_str().unwrap_or("");
    let scen = &registry["scenarios"][scenario];
    let scen = if scen.is_null() {
        &registry["fallback"]
    } else {
        scen
    };
    let case_req: Vec<String> = case["required_docs"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let reg_req: Vec<String> = scen["required_protocols"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let mut required: Vec<String> = case_req.iter().chain(reg_req.iter()).cloned().collect();
    required.sort();
    required.dedup();
    json!({
        "required": required,
        "source": {"case_required_docs": case_req, "registry_required": reg_req},
        "required_concepts": scen["required_concepts"],
        "contraindication_concepts": scen["contraindication_concepts"],
    })
}

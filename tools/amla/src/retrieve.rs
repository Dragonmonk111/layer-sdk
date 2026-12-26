//! Retrieval: concept + role + term scoring with optional effectiveness,
//! explainable breakdown, completeness certificate, and case-based analog retrieval.

use crate::canon::{canon_sha256, sha256_hex};
use crate::index::{required_set, RULE_CONCEPTS};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::Path;

const STOP: &[&str] = &[
    "the", "a", "an", "of", "and", "or", "in", "to", "is", "for", "with", "on", "at", "be", "by",
    "as", "are", "was", "that",
];

/// Deterministic term-frequency scorer (matches the Python token_score).
pub fn token_score(query: &str, doc: &str) -> i64 {
    let dl = doc.to_lowercase();
    let mut score = 0i64;
    let mut seen = BTreeSet::new();
    for w in query.split_whitespace() {
        let w = w
            .trim_matches(|c: char| ".,;:()".contains(c))
            .to_lowercase();
        if w.len() > 2 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()) {
            score += dl.matches(&w).count() as i64;
        }
    }
    score
}

fn role_weight(role: Option<&str>) -> i64 {
    match role {
        Some("what-to-do") | Some("both") => 10,
        Some("what-not-to-do") => 6,
        _ => 0,
    }
}

pub fn doc_score_eff(
    query: &str,
    fired: &BTreeSet<String>,
    scenario: &str,
    entry: &Value,
    body: &str,
    eff_milli: Option<i64>,
    effectiveness_n: i64,
) -> Value {
    let concepts: BTreeSet<String> = entry["concepts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let s_concept = 10 * fired.intersection(&concepts).count() as i64;
    let role = entry["roles"][scenario].as_str();
    let s_role = role_weight(role);
    let s_term = token_score(query, body);
    let base = s_concept + s_role + s_term;
    if let Some(eff_milli) = eff_milli {
        let s_eff = eff_milli / 100;
        return json!({"concept": s_concept, "role": s_role, "term": s_term,
               "effectiveness": s_eff, "effectiveness_n": effectiveness_n,
               "total": base + s_eff});
    }
    json!({"concept": s_concept, "role": s_role, "term": s_term, "total": base})
}

pub fn doc_score(
    query: &str,
    fired: &BTreeSet<String>,
    scenario: &str,
    entry: &Value,
    body: &str,
) -> Value {
    doc_score_eff(query, fired, scenario, entry, body, None, 0)
}

fn score_cmp(a: &Value, b: &Value) -> Ordering {
    b["score"]
        .as_i64()
        .cmp(&a["score"].as_i64())
        .then(a["doc_id"].as_str().cmp(&b["doc_id"].as_str()))
}

pub fn retrieve_b(
    case: &Value,
    alerts: &[(String, String, String)],
    index: &Value,
    registry: &Value,
    corpus_dir: &Path,
    top_k: usize,
) -> Value {
    retrieve_b_eff(case, alerts, index, registry, corpus_dir, top_k, None)
}

pub fn retrieve_b_eff(
    case: &Value,
    alerts: &[(String, String, String)],
    index: &Value,
    registry: &Value,
    corpus_dir: &Path,
    top_k: usize,
    effectiveness: Option<&Value>,
) -> Value {
    let scenario = case["scenario"].as_str().unwrap_or("");
    let req = required_set(case, registry);
    let mut fired: BTreeSet<String> = BTreeSet::new();
    for c in req["required_concepts"].as_array().unwrap_or(&vec![]) {
        fired.insert(c.as_str().unwrap().to_string());
    }
    for c in req["contraindication_concepts"]
        .as_array()
        .unwrap_or(&vec![])
    {
        fired.insert(c.as_str().unwrap().to_string());
    }
    for (_, rule, _) in alerts {
        for (r, concepts) in RULE_CONCEPTS {
            if *r == rule {
                for c in concepts.iter() {
                    fired.insert(c.to_string());
                }
            }
        }
    }
    let query = format!(
        "{} {}",
        case["narrative"].as_str().unwrap_or(""),
        alerts
            .iter()
            .map(|(_, _, r)| r.clone())
            .collect::<Vec<_>>()
            .join(" ")
    );

    let mut scored = Vec::new();
    for (name, entry) in index["docs"].as_object().unwrap_or(&Map::new()) {
        let body = crate::canon::read_text_normalized(&corpus_dir.join(name)).unwrap_or_default();
        let eff_doc = effectiveness
            .and_then(|eff| eff.get("docs"))
            .and_then(Value::as_object)
            .and_then(|docs| entry["doc_sha256"].as_str().and_then(|sha| docs.get(sha)));
        let (eff_milli, effectiveness_n) = if effectiveness.is_some() {
            (
                Some(
                    eff_doc
                        .and_then(|d| d.get("eff_milli"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                ),
                eff_doc
                    .and_then(|d| d.get("n"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            )
        } else {
            (None, 0)
        };
        let br = doc_score_eff(
            &query,
            &fired,
            scenario,
            entry,
            &body,
            eff_milli,
            effectiveness_n,
        );
        scored.push(json!({
            "doc_id": name,
            "doc_sha256": entry["doc_sha256"],
            "score": br["total"],
            "score_breakdown": br,
            "role": entry["roles"][scenario],
            "concepts": entry["concepts"],
        }));
    }
    scored.sort_by(score_cmp);

    let mut required_docs = Vec::new();
    for name in req["required"].as_array().unwrap_or(&vec![]) {
        let name = name.as_str().unwrap();
        if let Some(entry) = index["docs"].get(name) {
            required_docs.push(json!({
                "doc_id": name,
                "doc_sha256": entry["doc_sha256"],
                "role": entry["roles"][scenario],
                "concepts": entry["concepts"],
                "matched_via": "required",
            }));
        }
    }

    let retrieved: Vec<Value> = scored
        .iter()
        .filter(|d| matches!(d["role"].as_str(), Some("what-to-do") | Some("both") | None))
        .take(top_k)
        .cloned()
        .collect();
    let contra: BTreeSet<String> = req["contraindication_concepts"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let what_not_to_do: Vec<Value> = scored
        .iter()
        .filter(|d| d["role"].as_str() == Some("what-not-to-do"))
        .filter(|d| {
            let concepts: BTreeSet<String> = d["concepts"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            !concepts.is_disjoint(&contra) || d["score"].as_i64().unwrap_or(0) > 0
        })
        .cloned()
        .collect();

    json!({"required": req, "required_docs": required_docs,
           "retrieved": retrieved, "what_not_to_do": what_not_to_do,
           "fired_concepts": fired.into_iter().collect::<Vec<_>>()})
}

pub fn completeness_cert(
    required_ids: &[String],
    retrieved_ids: &[String],
    required_concepts: &[String],
    covered: &BTreeSet<String>,
) -> Value {
    let req_set: BTreeSet<&String> = required_ids.iter().collect();
    let got_set: BTreeSet<&String> = retrieved_ids.iter().collect();
    let missing: Vec<String> = req_set
        .difference(&got_set)
        .map(|s| s.to_string())
        .collect();
    let missing_concepts: Vec<String> = required_concepts
        .iter()
        .filter(|c| !covered.contains(*c))
        .cloned()
        .collect();
    let verdict = if missing.is_empty() && missing_concepts.is_empty() {
        "CLEAR"
    } else {
        "FLAG"
    };
    let mut cert = json!({
        "required_set": required_ids,
        "present": req_set.intersection(&got_set).map(|s| s.to_string()).collect::<Vec<_>>(),
        "missing": missing,
        "missing_concepts": missing_concepts,
        "verdict": verdict,
    });
    cert["certificate_sha256"] = json!(canon_sha256(&cert));
    cert
}

pub fn find_analogs(case: &Value, cases_dir: &Path, k: usize) -> Vec<Value> {
    // operate on the effective-stream view for both the probe case and the
    // corpus candidates: corrected/superseded values resolve, gaps are
    // censored, and series-only cases materialize into comparable rows.
    // Candidates whose effective last row lacks numeric k or urine_ml are
    // skipped entirely — coercing absence to zero would fabricate a
    // comparison against measurements that were never taken.
    let eff_case = crate::patient::case_with_effective_stream(case);
    let my_feats: BTreeSet<String> = crate::patient::deviation_features(case)
        .iter()
        .map(|f| f["feature"].as_str().unwrap().to_string())
        .collect();
    let eff_rows = match eff_case["stream"].as_array() {
        Some(rows) if !rows.is_empty() => rows,
        _ => return Vec::new(),
    };
    let my_last = &eff_rows[eff_rows.len() - 1];
    let (Some(my_k), Some(my_ur)) = (my_last["k"].as_f64(), my_last["urine_ml"].as_f64())
    else {
        return Vec::new();
    };
    let my_id = case["case_id"].as_str().unwrap_or("");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(cases_dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("icu-") || !name.ends_with(".json") {
            continue;
        }
        let other: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if other["case_id"].as_str().unwrap_or("") == my_id {
            continue;
        }
        let of: BTreeSet<String> = crate::patient::deviation_features(&other)
            .iter()
            .map(|f| f["feature"].as_str().unwrap().to_string())
            .collect();
        let shared: Vec<String> = my_feats.intersection(&of).cloned().collect();
        let eff_other = crate::patient::case_with_effective_stream(&other);
        let Some(orows) = eff_other["stream"].as_array().filter(|r| !r.is_empty()) else {
            continue;
        };
        let olast = &orows[orows.len() - 1];
        let (Some(ok), Some(our)) = (olast["k"].as_f64(), olast["urine_ml"].as_f64()) else {
            continue;
        };
        let distance =
            (-1.0 * shared.len() as f64) + (my_k - ok).abs() + (my_ur - our).abs() / 100.0;
        out.push(json!({
            "case_id": other["case_id"],
            "distance": (distance * 1e4).round() / 1e4,
            "matched_features": shared,
            "case_sha256": sha256_hex(&crate::canon::canon(&other)),
        }));
    }
    out.sort_by(|a, b| {
        a["distance"]
            .as_f64()
            .partial_cmp(&b["distance"].as_f64())
            .unwrap()
            .then(a["case_id"].as_str().cmp(&b["case_id"].as_str()))
    });
    out.truncate(k);
    out
}

#[cfg(test)]
mod tests {
    use super::{retrieve_b, retrieve_b_eff, score_cmp};
    use crate::canon::{canon, sha256_hex};
    use serde_json::{json, Map, Value};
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
            "amla-retrieve-{name}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn write_docs(dir: &std::path::Path, bodies: &[(&str, &str)]) -> Value {
        let mut docs = Map::new();
        for (name, body) in bodies.iter().copied() {
            std::fs::write(dir.join(name), body).unwrap();
            docs.insert(
                name.to_string(),
                json!({
                    "doc_sha256": sha256_hex(body.as_bytes()),
                    "concepts": [],
                    "roles": {},
                }),
            );
        }
        json!({"docs": docs})
    }

    fn registry() -> Value {
        json!({
            "scenarios": {},
            "fallback": {
                "required_protocols": [],
                "required_concepts": [],
                "contraindication_concepts": [],
            },
        })
    }

    fn case() -> Value {
        json!({"scenario": "unknown", "narrative": "alpha"})
    }

    #[test]
    fn retrieve_b_without_effectiveness_is_byte_identical() {
        let dir = fixture_dir("byte-compat");
        let index = write_docs(&dir, &[("a.md", "alpha alpha")]);
        let sha = sha256_hex(b"alpha alpha");
        let direct = retrieve_b(&case(), &[], &index, &registry(), &dir, 10);
        let explicit_none = retrieve_b_eff(&case(), &[], &index, &registry(), &dir, 10, None);
        assert_eq!(canon(&direct), canon(&explicit_none));

        let expected = r#"{"fired_concepts":[],"required":{"contraindication_concepts":[],"required":[],"required_concepts":[],"source":{"case_required_docs":[],"registry_required":[]}},"required_docs":[],"retrieved":[{"concepts":[],"doc_id":"a.md","doc_sha256":"__SHA__","role":null,"score":2,"score_breakdown":{"concept":0,"role":0,"term":2,"total":2}}],"what_not_to_do":[]}"#
            .replace("__SHA__", &sha);
        assert_eq!(String::from_utf8(canon(&direct)).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effectiveness_breaks_scores_but_equal_totals_use_doc_id_tie_break() {
        let dir = fixture_dir("tie-break");
        let index = write_docs(
            &dir,
            &[
                ("a.md", "beta"),
                ("z.md", "alpha alpha alpha alpha alpha alpha"),
            ],
        );
        let sha_a = sha256_hex(b"beta");
        let sha_z = sha256_hex(b"alpha alpha alpha alpha alpha alpha");
        let mut docs = Map::new();
        docs.insert(sha_a, json!({"eff_milli": 642, "n": 6}));
        docs.insert(sha_z, json!({"eff_milli": 0, "n": 1}));
        let effectiveness = json!({"docs": docs});

        let out = retrieve_b_eff(
            &case(),
            &[],
            &index,
            &registry(),
            &dir,
            10,
            Some(&effectiveness),
        );
        let retrieved = out["retrieved"].as_array().unwrap();
        let ids: Vec<&str> = retrieved
            .iter()
            .map(|d| d["doc_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["a.md", "z.md"]);
        assert_eq!(retrieved[0]["score"], json!(6));
        assert_eq!(retrieved[1]["score"], json!(6));
        assert_eq!(retrieved[0]["score_breakdown"]["effectiveness"], json!(6));
        assert_eq!(retrieved[0]["score_breakdown"]["effectiveness_n"], json!(6));
        assert_eq!(retrieved[1]["score_breakdown"]["effectiveness"], json!(0));
        assert_eq!(retrieved[1]["score_breakdown"]["effectiveness_n"], json!(1));

        let mut reversed = vec![
            json!({"doc_id": "z.md", "score": 6}),
            json!({"doc_id": "a.md", "score": 6}),
        ];
        reversed.sort_by(score_cmp);
        assert_eq!(reversed[0]["doc_id"], json!("a.md"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

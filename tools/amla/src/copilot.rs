//! copilot.rs â€” the streaming consultation companion.
//!
//! The closed loop: as a consultation unfolds, this engine consumes committed
//! transcript segments incrementally and continuously produces the evolving
//! clinical verdict â€” what the picture is, which protocols are triggered,
//! which safety-critical questions remain unasked, and when the bells ring.
//! The GP never queries; the system pushes at decision points.
//!
//! Design principles:
//! - Everything deterministic: committed vocabularies, fixed checklists,
//!   integer rules. No model opinion in the safety-critical path. Semantic
//!   enrichment, when bound, is a separate attested layer ABOVE this floor.
//! - The checklists are the questions, and the questions come from guideline
//!   knowledge (SNNOOP10-derived headache red flags, cardiac chest-pain
//!   assessment) â€” not from improvisation. CLINICAL CONTENT IS v001-DRAFT:
//!   correct standard-of-care knowledge, but requiring formal clinical
//!   validation before any real deployment.
//! - Every verdict is committed evidence. Afterwards it is reconstructable:
//!   what the system saw, what it suggested, whether the clinician asked,
//!   whether the bell rang. The loop is accountable in BOTH directions â€”
//!   a bell overridden is committed; a bell that FAILED to ring is equally
//!   committed. Silence, here as everywhere in this architecture, is evidence.
//! - "Addressed" means asked AND answered, in either direction: a negated
//!   symptom ("no chest pain") closes that item as much as a positive one.
//!   Unaddressed red-flag items at the moment plan actions appear is the
//!   dangerous configuration â€” that is what the bells exist to catch.

use serde_json::{json, Value};

use crate::canon::canon_sha256;

pub const CHECKLIST_VERSION: &str = "cf-v001";
pub const BELL_RULES_VERSION: &str = "cb-v001";

/// One red-flag/checklist item. Detection is deliberately dual-channel:
/// concept canonical ids (from concept.rs extraction) OR raw-text patterns
/// over the cumulative transcript. Belt and braces â€” extraction gaps must
/// not silently blind the safety layer.
#[derive(Clone)]
pub struct ChecklistItem {
    pub item_id: &'static str,
    pub ask_text: &'static str,
    pub criticality: &'static str, // "red_flag" | "important"
    pub detect_concepts: &'static [&'static str],
    pub detect_patterns: &'static [&'static str],
}

pub struct Protocol {
    pub protocol_id: &'static str,
    pub trigger_concepts: &'static [&'static str],
    pub trigger_patterns: &'static [&'static str],
    pub items: &'static [ChecklistItem],
}

/// The committed clinical checklist content. v001-draft: standard-of-care
/// knowledge, awaiting formal clinical validation.
pub fn protocols() -> Vec<Protocol> {
    vec![
        Protocol {
            protocol_id: "headache-red-flags",
            trigger_concepts: &["headache", "headaches", "cephalalgia"],
            trigger_patterns: &["headache", "headaches"],
            items: &[
                ChecklistItem {
                    item_id: "visual-disturbance",
                    ask_text: "Any visual changes or disturbances?",
                    criticality: "red_flag",
                    detect_concepts: &["visual_changes", "blurred_vision"],
                    detect_patterns: &["visual", "vision", "blurred"],
                },
                ChecklistItem {
                    item_id: "fever-systemic",
                    ask_text: "Any fever or feeling systemically unwell?",
                    criticality: "red_flag",
                    detect_concepts: &["fever"],
                    detect_patterns: &["fever", "temperature", "rigors"],
                },
                ChecklistItem {
                    item_id: "neck-stiffness",
                    ask_text: "Any neck stiffness or pain on bending the neck?",
                    criticality: "red_flag",
                    detect_concepts: &["neck_stiffness"],
                    detect_patterns: &["neck stiffness", "stiff neck"],
                },
                ChecklistItem {
                    item_id: "sudden-onset",
                    ask_text: "Did the worst headache come on suddenly, within seconds?",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["sudden", "thunderclap", "worst ever", "worst headache"],
                },
                ChecklistItem {
                    item_id: "morning-positional",
                    ask_text: "Are the headaches worse in the morning or when lying down?",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["morning", "lying down", "positional", "wakes"],
                },
                ChecklistItem {
                    item_id: "cancer-history",
                    ask_text: "Any history of cancer?",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["cancer", "malignancy", "tumour", "tumor", "oncology"],
                },
                ChecklistItem {
                    item_id: "age-new-onset",
                    ask_text: "Is this a new headache pattern for you?",
                    criticality: "important",
                    detect_concepts: &[],
                    detect_patterns: &["new", "never had", "first time", "two weeks", "weeks now"],
                },
                ChecklistItem {
                    item_id: "neurosymptoms",
                    ask_text: "Any weakness, numbness, confusion, or trouble speaking?",
                    criticality: "red_flag",
                    detect_concepts: &["weakness", "numbness", "confusion"],
                    detect_patterns: &["weakness", "numbness", "confusion", "speech", "seizure", "fit"],
                },
            ],
        },
        Protocol {
            protocol_id: "chest-pain-cardiac",
            trigger_concepts: &["chest_pain"],
            trigger_patterns: &["chest pain"],
            items: &[
                ChecklistItem {
                    item_id: "exertional-pattern",
                    ask_text: "Does the pain come on with exertion or exercise?",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["exertion", "exercise", "climb", "walking", "effort"],
                },
                ChecklistItem {
                    item_id: "radiation",
                    ask_text: "Does the pain radiate to the arm, jaw, or back?",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["radiat", "arm", "jaw", "shoulder"],
                },
                ChecklistItem {
                    item_id: "associated-autonomic",
                    ask_text: "Any sweating, nausea, or breathlessness with the pain?",
                    criticality: "red_flag",
                    detect_concepts: &["sweating", "diaphoresis", "nausea", "shortness_of_breath"],
                    detect_patterns: &["sweat", "nausea", "breathless", "shortness of breath"],
                },
                ChecklistItem {
                    item_id: "cardiac-risk-factors",
                    ask_text: "Risk factors â€” smoking, diabetes, cholesterol, family history?",
                    criticality: "important",
                    detect_concepts: &[],
                    detect_patterns: &["smok", "diabetes", "cholesterol", "family history"],
                },
            ],
        },
        Protocol {
            protocol_id: "ace-titration-safety",
            trigger_concepts: &["ramipril"],
            trigger_patterns: &["ramipril"],
            items: &[
                ChecklistItem {
                    item_id: "renal-monitoring",
                    ask_text: "Arrange kidney function and potassium check after dose change",
                    criticality: "red_flag",
                    detect_concepts: &[],
                    detect_patterns: &["bloods", "blood test", "kidney function", "creatinine", "potassium", "urea", "check your bloods"],
                },
                ChecklistItem {
                    item_id: "nsaid-interaction",
                    ask_text: "Are you taking any anti-inflammatories like ibuprofen?",
                    criticality: "important",
                    detect_concepts: &["ibuprofen", "naproxen"],
                    detect_patterns: &["ibuprofen", "naproxen", "anti-inflammatory", "painkillers"],
                },
            ],
        },
    ]
}

/// The bell rules â€” the deterministic alarm ladder over consultation state.
/// Each rule is a named, versioned, committed computation. Rules fire on the
/// CONJUNCTION of findings, not single tokens.
pub const BELL_RULES: &[(&str, &str, &str)] = &[
    // (rule_id, severity, human-readable reason template)
    (
        "red_flag_pattern_present",
        "critical",
        "red-flag symptom combination present in history",
    ),
    (
        "plan_without_exclusion",
        "critical",
        "plan actions present while red-flag items remain unasked",
    ),
    (
        "exertional_chest_pain",
        "critical",
        "exertional chest pain pattern â€” cardiac assessment mandatory",
    ),
    (
        "ace_titration_without_monitoring",
        "warning",
        "ACE-inhibitor titration without renal monitoring arranged",
    ),
    (
        "unaddressed_red_flags_open",
        "warning",
        "red-flag items still unaddressed in an active protocol",
    ),
];


/// Collective-denial resolution for distributed question-answer patterns.
/// Clinical speech runs: "any visual changes nausea or vomiting?" / "no,
/// none of that" — the denial is a stand-alone clause answering the whole
/// preceding question clause. Extraction-level windows cannot cross the
/// sentence break (by design — cross-sentence scope is unsafe in general),
/// so this pass resolves the pattern at the consultation level where the
/// question-answer structure is visible.
///
/// Deterministic v1 semantics:
/// - clauses split on . ? ! and newlines;
/// - a DENIAL clause consists solely of denial filler (no, none, nothing,
///   of, that, like, not, really, never) — "no none of that", "no";
/// - the clause immediately before a denial is its answer clause ONLY if it
///   reads as a question/listing (contains any/some/every or ends with a
///   symptom list — v1 approximation: presence of the word "any" or at
///   least two symptom mentions);
/// - every symptom canonical mentioned in the answer clause is collectively
///   denied AT the denial position;
/// - positional recency: a later non-negated mention of the same canonical
///   re-affirms it (the denial covers only what preceded it).
fn collective_denials(text: &str) -> Vec<(String, usize)> {
    const DENIAL_FILLER: &[&str] = &["no", "none", "nothing", "of", "that", "like", "not", "really", "never", "nope"];
    let lower = text.to_lowercase();
    // clause split positions on . ? ! newline
    let mut clauses: Vec<(usize, String)> = Vec::new();
    let mut cur = String::new();
    let mut cur_start = 0usize;
    for (i, c) in lower.char_indices() {
        if cur.trim().is_empty() && !c.is_whitespace() {
            cur_start = i;
        }
        if c == '.' || c == '?' || c == '!' || c == '\n' {
            if !cur.trim().is_empty() {
                clauses.push((cur_start, cur.trim().to_string()));
            }
            cur = String::new();
        } else {
            cur.push(c);
        }
    }
    if !cur.trim().is_empty() {
        clauses.push((cur_start, cur.trim().to_string()));
    }
    let mut out = Vec::new();
    for idx in 1..clauses.len() {
        let (dpos, clause) = &clauses[idx];
        let words: Vec<&str> = clause.split_whitespace().collect();
        if words.is_empty() || words.len() > 6 {
            continue;
        }
        let is_denial = words.iter().all(|w| DENIAL_FILLER.contains(w))
            && words.iter().any(|w| *w == "no" || *w == "none" || *w == "never" || *w == "nope");
        if !is_denial {
            continue;
        }
        let (_, prev) = &clauses[idx - 1];
        let mention_count = crate::concept::SYMPTOM_LEXICON
            .iter()
            .filter(|(form, _)| prev.contains(form))
            .count();
        let is_questionish = prev.contains("any") || mention_count >= 2;
        if !is_questionish {
            continue;
        }
        // lexicon is flat (surface_form, canonical) pairs — group by canonical
        let mut canons: Vec<&str> = Vec::new();
        for (form, canon) in crate::concept::SYMPTOM_LEXICON {
            if prev.contains(form) && !canons.contains(canon) {
                canons.push(canon);
                out.push((canon.to_string(), *dpos));
            }
        }
    }
    out
}

fn text_matches(text: &str, patterns: &[&str]) -> bool {
    let lower = text.to_lowercase();
    patterns.iter().any(|p| lower.contains(p))
}

/// Positive-mention detection with windowed negation: a pattern occurrence
/// counts as positive only if no negation cue appears within +/- 40 chars.
/// Crude compared to true semantic parsing â€” documented v1 heuristic â€” but
/// far more honest than fixed-phrase guards: "worse in the morning. no not
/// really" is correctly read as negated, while a distant unrelated "no" does
/// not suppress a genuine positive.
fn pattern_positive(text: &str, patterns: &[&str]) -> bool {
    const WINDOW: usize = 40;
    const NEGATION_WINDOW_CUES: &[&str] = &[" no ", " not ", "never", "denies", "without", "none"];
    let lower = format!(" {} ", text.to_lowercase());
    for p in patterns {
        let mut start = 0usize;
        while let Some(pos) = lower[start..].find(p).map(|i| i + start) {
            let ws = pos.saturating_sub(WINDOW);
            let we = (pos + p.len() + WINDOW).min(lower.len());
            let window = &lower[ws..we];
            let negated = NEGATION_WINDOW_CUES.iter().any(|c| window.contains(c));
            if !negated {
                return true;
            }
            start = pos + p.len();
            if start >= lower.len() {
                break;
            }
        }
    }
    false
}

/// Which concept canonical ids are present in the extraction (positive or
/// negated â€” both count as the topic having been addressed).
fn concept_canonicals(concepts: &[Value]) -> Vec<String> {
    concepts
        .iter()
        .filter_map(|c| {
            c.get("canonical")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    c.get("concept_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    })
        })
        .collect()
}

/// Evaluate one protocol against the consultation state.
fn eval_protocol(
    proto: &Protocol,
    text: &str,
    canonicals: &[String],
) -> Option<Value> {
    let triggered = proto
        .trigger_concepts
        .iter()
        .any(|t| canonicals.iter().any(|c| c == t))
        || text_matches(text, proto.trigger_patterns);
    if !triggered {
        return None;
    }
    let mut items = Vec::new();
    let mut addressed_count = 0u64;
    let mut outstanding_red_flags = 0u64;
    for item in proto.items {
        let addressed = item
            .detect_concepts
            .iter()
            .any(|dc| canonicals.iter().any(|c| c == dc))
            || text_matches(text, item.detect_patterns);
        if addressed {
            addressed_count += 1;
        } else if item.criticality == "red_flag" {
            outstanding_red_flags += 1;
        }
        items.push(json!({
            "item_id": item.item_id,
            "ask_text": item.ask_text,
            "criticality": item.criticality,
            "addressed": addressed,
        }));
    }
    Some(json!({
        "protocol_id": proto.protocol_id,
        "items_total": proto.items.len(),
        "items_addressed": addressed_count,
        "outstanding_red_flags": outstanding_red_flags,
        "items": items,
    }))
}

/// Evaluate the bell ladder. Returns the fired bells.
fn eval_bells(protocol_evals: &[Value], text: &str, canonicals: &[String], has_plan_actions: bool) -> Vec<Value> {
    let mut bells = Vec::new();
    let mut bell_seq = 0u64;
    let mut push_bell = |rule: &str, severity: &str, reason: String, bells: &mut Vec<Value>| {
        bell_seq += 1;
        bells.push(json!({
            "bell_id": format!("bell-{:03}", bell_seq),
            "rule": rule,
            "severity": severity,
            "reason": reason,
        }));
    };

    for pe in protocol_evals {
        let pid = pe["protocol_id"].as_str().unwrap_or("");
        let outstanding = pe["outstanding_red_flags"].as_u64().unwrap_or(0);
        let items = pe["items"].as_array().cloned().unwrap_or_default();

        // red-flag pattern present: a red-flag item is addressed AND POSITIVE
        // (we approximate: the trigger symptom plus any red-flag topic appearing
        // positively in the text â€” negation handling is upstream in extraction;
        // here a positive red-flag mention is the dangerous signal)
        if pid == "headache-red-flags" {
            // note: deliberately NOT bare "morning" — "good morning" is a
            // greeting, not a red flag
            let morning_positive = pattern_positive(
                text,
                &["in the morning", "worse in the morning", "behind my eyes", "behind her eyes", "behind his eyes"],
            );
            if morning_positive {
                push_bell(
                    "red_flag_pattern_present",
                    "critical",
                    "morning/retro-orbital headache pattern â€” raised-ICP red-flag territory; exclusion required before reassurance".to_string(),
                    &mut bells,
                );
            }
        }
        if pid == "chest-pain-cardiac" {
            let exertional = pattern_positive(text, &["exertion", "exercise", "climb"]);
            let chest_pain_positive = pattern_positive(text, &["chest pain"]);
            if exertional && chest_pain_positive {
                push_bell(
                    "exertional_chest_pain",
                    "critical",
                    "exertional chest pain pattern â€” cardiac assessment mandatory before any non-urgent disposition".to_string(),
                    &mut bells,
                );
            }
        }
        if pid == "ace-titration-safety" {
            let titration = text_matches(text, &["increase the ramipril", "increase ramipril", "up the ramipril"]);
            let monitoring = items.iter().any(|it| {
                it["item_id"] == json!("renal-monitoring") && it["addressed"] == json!(true)
            });
            if titration && !monitoring {
                push_bell(
                    "ace_titration_without_monitoring",
                    "warning",
                    "ramipril titration without kidney/potassium monitoring arranged".to_string(),
                    &mut bells,
                );
            }
        }

        // plan actions present while red flags unasked â€” the dangerous configuration
        if has_plan_actions && outstanding > 0 {
            push_bell(
                "plan_without_exclusion",
                "critical",
                format!(
                    "plan actions underway in protocol {} with {} red-flag item(s) never asked",
                    pid, outstanding
                ),
                &mut bells,
            );
        } else if !has_plan_actions && outstanding > 0 {
            push_bell(
                "unaddressed_red_flags_open",
                "warning",
                format!(
                    "{} red-flag item(s) outstanding in protocol {}",
                    outstanding, pid
                ),
                &mut bells,
            );
        }
    }
    bells
}

/// Compute the consultation verdict for the cumulative state.
///
/// `concepts` â€” output of concept::extract_concepts over the cumulative text
/// (passed in rather than called, so this module stays independent of the
/// extraction implementation while it stabilises).
/// `cumulative_text` â€” the full transcript text so far.
pub fn compute_verdict(
    verdict_id: &str,
    encounter_key: &str,
    segment_count: u64,
    concepts: &[Value],
    cumulative_text: &str,
    computed_ts_ns: u64,
) -> Value {
    let canonicals = concept_canonicals(concepts);
    let protos = protocols();
    let protocol_evals: Vec<Value> = protos
        .iter()
        .filter_map(|p| eval_protocol(p, cumulative_text, &canonicals))
        .collect();

    // plan actions: concept category or lexical fallback
    let has_plan_actions = concepts.iter().any(|c| {
        c.get("category").and_then(Value::as_str) == Some("plan_action")
    }) || text_matches(
        cumulative_text,
        &[
            "increase", "decrease", "start", "stop", "prescribe", "refer", "i think we should",
        ],
    );

    let bells = eval_bells(&protocol_evals, cumulative_text, &canonicals, has_plan_actions);

    // suggested questions: unaddressed items, red flags first â€” the
    // what-to-ask-next surface, anchored to guideline checklists
    let mut suggestions: Vec<(u8, Value)> = Vec::new();
    for pe in &protocol_evals {
        let pid = pe["protocol_id"].as_str().unwrap_or("").to_string();
        for item in pe["items"].as_array().cloned().unwrap_or_default() {
            if item["addressed"] == json!(false) {
                let priority = if item["criticality"] == json!("red_flag") { 0u8 } else { 1u8 };
                suggestions.push((
                    priority,
                    json!({
                        "item_id": item["item_id"],
                        "ask_text": item["ask_text"],
                        "criticality": item["criticality"],
                        "protocol_id": pid,
                    }),
                ));
            }
        }
    }
    suggestions.sort_by_key(|(p, _)| *p);
    let suggested_questions: Vec<Value> = suggestions.into_iter().map(|(_, v)| v).collect();

    // clinical picture: concepts partitioned by polarity, with
    // collective-denial resolution — a canonical mentioned positively inside
    // a question that was collectively denied is re-bucketed as negated,
    // unless a later non-negated mention re-affirms it (positional recency
    // approximated by last textual occurrence of any surface form).
    // polarity resolution: last mention wins. Concepts are emitted in textual
    // order by extraction, so sequential overwrite approximates recency — a
    // symptom positively mentioned in a clinician's screening question and
    // negated in the patient's answer resolves negative. Collective denials
    // then override any positive whose last textual occurrence precedes the
    // denial clause.
    let denials = collective_denials(cumulative_text);
    let lower_text = cumulative_text.to_lowercase();
    let mut polarity: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for c in concepts {
        let canon = c
            .get("canonical")
            .or_else(|| c.get("concept_id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let cat = c.get("category").and_then(Value::as_str).unwrap_or("");
        if cat != "symptom" || canon.is_empty() {
            continue;
        }
        let canon_string = canon.to_string();
        let extractively_negated = c.get("negated") == Some(&json!(true));
        if !polarity.contains_key(&canon_string) {
            order.push(canon_string.clone());
        }
        polarity.insert(canon_string, !extractively_negated);
    }
    for (dc, dpos) in &denials {
        let mut last_pos = 0usize;
        for (form, cn) in crate::concept::SYMPTOM_LEXICON {
            if cn == dc {
                if let Some(p) = lower_text.rfind(form) {
                    last_pos = last_pos.max(p);
                }
            }
        }
        if *dpos > last_pos.saturating_sub(1) {
            if !polarity.contains_key(dc) {
                order.push(dc.clone());
            }
            polarity.insert(dc.clone(), false);
        }
    }
    let positive: Vec<String> = order
        .iter()
        .filter(|k| polarity.get(*k) == Some(&true))
        .cloned()
        .collect();
    let negated: Vec<String> = order
        .iter()
        .filter(|k| polarity.get(*k) == Some(&false))
        .cloned()
        .collect();

    let mut verdict = json!({
        "schema": "alexandria.consult-verdict.v1",
        "verdict_id": verdict_id,
        "encounter_key": encounter_key,
        "segment_count": segment_count,
        "picture": {
            "positive_symptoms": positive,
            "negated_symptoms": negated,
            "plan_actions_present": has_plan_actions,
        },
        "triggered_protocols": protocol_evals,
        "suggested_questions": suggested_questions,
        "bells": bells,
        "bell_count": bells.len(),
        "checklist_version": CHECKLIST_VERSION,
        "bell_rules_version": BELL_RULES_VERSION,
        "computed_ts_ns": computed_ts_ns,
    });
    let h = canon_sha256(&verdict);
    verdict["verdict_sha256"] = json!(h);
    verdict
}

/// Structural verification of a committed consult verdict.
pub fn verify_verdict(v: &Value) -> Result<(), String> {
    if v.get("schema").and_then(Value::as_str) != Some("alexandria.consult-verdict.v1") {
        return Err("wrong schema".into());
    }
    let stored = v
        .get("verdict_sha256")
        .and_then(Value::as_str)
        .ok_or("missing verdict_sha256")?
        .to_string();
    let mut stripped = v.clone();
    stripped
        .as_object_mut()
        .ok_or("verdict not an object")?
        .remove("verdict_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("verdict_sha256 mismatch".into());
    }
    let bells = v
        .get("bells")
        .and_then(Value::as_array)
        .ok_or("missing bells")?;
    let declared = v
        .get("bell_count")
        .and_then(Value::as_u64)
        .ok_or("bell_count")?;
    if bells.len() as u64 != declared {
        return Err("bell_count mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headache_consultation() -> String {
        "i have been having these headaches for about two weeks now doctor. \
         they are mostly in the morning behind my eyes and they ease off by afternoon. \
         any visual changes nausea or vomiting. no none of that. \
         yes ramipril five milligrams for blood pressure and metformin for my diabetes. \
         no known drug allergies. \
         your blood pressure today is one forty eight over ninety two. \
         i think we should increase the ramipril to ten milligrams and check your bloods."
            .to_string()
    }

    fn concepts_stub() -> Vec<Value> {
        vec![
            json!({"concept_id":"headache","category":"symptom","canonical":"headache","negated":false}),
            json!({"concept_id":"nausea","category":"symptom","canonical":"nausea","negated":true}),
            json!({"concept_id":"ramipril","category":"drug","canonical":"ramipril"}),
        ]
    }

    #[test]
    fn headache_protocol_triggers_and_gaps_surface() {
        let text = headache_consultation();
        let concepts = concepts_stub();
        let v = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        let protos = v["triggered_protocols"].as_array().unwrap();
        let hp = protos
            .iter()
            .find(|p| p["protocol_id"] == json!("headache-red-flags"))
            .expect("headache protocol must trigger");
        // visual changes asked (visual/nausea mentioned) â€” fever, neck stiffness not
        assert!(hp["outstanding_red_flags"].as_u64().unwrap() > 0);
        // suggestions exist and red flags come first
        let sq = v["suggested_questions"].as_array().unwrap();
        assert!(!sq.is_empty());
        assert_eq!(sq[0]["criticality"], json!("red_flag"));
        assert!(verify_verdict(&v).is_ok());
    }

    #[test]
    fn morning_pattern_rings_red_flag_bell() {
        let text = headache_consultation();
        let concepts = concepts_stub();
        let v = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(bells
            .iter()
            .any(|b| b["rule"] == json!("red_flag_pattern_present")));
    }

    #[test]
    fn plan_actions_with_unasked_red_flags_ring_critical_bell() {
        let text = headache_consultation(); // contains "i think we should increase"
        let concepts = concepts_stub();
        let v = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(bells
            .iter()
            .any(|b| b["rule"] == json!("plan_without_exclusion")));
    }

    #[test]
    fn exertional_chest_pain_bell_fires() {
        let text = "yes occasionally on exertion i get chest pain when climbing stairs".to_string();
        let concepts = vec![
            json!({"concept_id":"chest_pain","category":"symptom","canonical":"chest_pain","negated":false})
        ];
        let v = compute_verdict("cv-1", "enc", 1, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(bells
            .iter()
            .any(|b| b["rule"] == json!("exertional_chest_pain")));
    }

    #[test]
    fn negated_chest_pain_does_not_fire_cardiac_bell() {
        let text = "do you have any chest pain. no nothing like that. no chest pain at all".to_string();
        let concepts = vec![
            json!({"concept_id":"chest_pain","category":"symptom","canonical":"chest_pain","negated":true})
        ];
        let v = compute_verdict("cv-1", "enc", 1, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(!bells
            .iter()
            .any(|b| b["rule"] == json!("exertional_chest_pain")));
    }

    #[test]
    fn ramipril_titration_with_monitoring_does_not_bell() {
        let text = headache_consultation(); // includes "check your bloods"
        let concepts = concepts_stub();
        let v = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(!bells
            .iter()
            .any(|b| b["rule"] == json!("ace_titration_without_monitoring")));
    }

    #[test]
    fn fully_addressed_consultation_no_critical_bells() {
        let text = "headaches for two weeks. any visual changes. no. any fever. no. \
                    any neck stiffness. no. sudden onset. no gradual. any cancer history. no. \
                    any weakness numbness confusion. no. worse in the morning. no not really."
            .to_string();
        let concepts = vec![
            json!({"concept_id":"headache","category":"symptom","canonical":"headache","negated":false})
        ];
        let v = compute_verdict("cv-1", "enc", 8, &concepts, &text, 42);
        let bells = v["bells"].as_array().unwrap();
        assert!(!bells.iter().any(|b| b["severity"] == json!("critical")),
            "no critical bells when red flags excluded: {:?}", bells);
    }


    #[test]
    fn determinism_and_tamper() {
        let text = headache_consultation();
        let concepts = concepts_stub();
        let v1 = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        let v2 = compute_verdict("cv-1", "enc", 6, &concepts, &text, 42);
        assert_eq!(v1["verdict_sha256"], v2["verdict_sha256"]);
        let mut bad = v1.clone();
        bad["bell_count"] = json!(99);
        assert!(verify_verdict(&bad).is_err());
    }
}

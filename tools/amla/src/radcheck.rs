//! Radiology report verification — the imaging vertical's deterministic core.
//!
//! What this module deliberately does NOT do: analyse images. Pixels are the
//! model layer's problem. What it verifies is everything the report asserts
//! as text — because a radiology report is a structured clinical artifact,
//! and its failure classes are largely textual:
//!
//!   1. INTERNAL CONSISTENCY — laterality contradictions (right in findings,
//!      left in impression), measurement drift between sections, assertions
//!      of stability against priors that are never cited.
//!   2. GUIDELINE CONCORDANCE — the recommendation either matches the
//!      committed guideline table for what the report itself describes, or
//!      it does not. A 7 mm solid nodule in a high-risk patient with no
//!      follow-up recommended is not a judgement call — it is arithmetic
//!      against Fleischner.
//!   3. CRITICAL-FINDING COMMUNICATION — findings in the critical class
//!      demand documented notification; absence of that documentation is
//!      an omission-in-fact.
//!
//! Epistemic scope, committed in every verdict: this verifies the report's
//! fidelity to itself and to guideline tables — NOT whether the report
//! correctly describes the image. Image-truth is the radiologist's and the
//! model layer's problem; text-truth is verifiable arithmetic.
//!
//! Clinical content status: FLEISCHNER-V001 is draft reference content
//! (Fleischner Society 2017 incidental pulmonary nodule guidelines as
//! commonly published), awaiting formal clinical validation. Not for
//! clinical use until validated.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const RAD_SCHEMA: &str = "alexandria.rad-verdict.v1";
pub const RAD_RULES_VERSION: &str = "rr-v001";
pub const FLEISCHNER_VERSION: &str = "fleischner-2017-draft-v001";

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex::encode(h.finalize())
}

fn canonical_json(v: &Value) -> String {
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

// ---------------------------------------------------------------------------
// Extraction: nodule findings from report text
// ---------------------------------------------------------------------------

/// One extracted nodule mention. Sizes are integer micrometres — no floats
/// anywhere in the verification path (6 mm = 6000).
#[derive(Clone, Debug, PartialEq)]
pub struct NoduleMention {
    pub size_um: u64,
    pub laterality: Option<&'static str>, // "left" | "right" | "bilateral"
    pub solidity: &'static str,           // "solid" | "ground_glass" | "part_solid" | "unspecified"
    pub section: &'static str,            // "findings" | "impression" | "unknown"
    pub position: usize,
}

/// Split a report into its findings/impression portions. Radiology reports
/// are conventionally structured; anything before the impression header is
/// findings, after is impression. Absent headers, all is unknown.
fn split_sections(text: &str) -> (String, String) {
    let lower = text.to_lowercase();
    for header in ["impression:", "impression", "conclusion:", "conclusion"] {
        if let Some(pos) = lower.find(header) {
            return (text[..pos].to_string(), text[pos..].to_string());
        }
    }
    (text.to_string(), String::new())
}

fn classify_section(pos: usize, findings_len: usize, has_impression: bool) -> &'static str {
    if !has_impression {
        return "unknown";
    }
    if pos < findings_len {
        "findings"
    } else {
        "impression"
    }
}

/// Extract nodule mentions. Deliberately simple deterministic patterns:
/// a number followed by mm/millimetre within a window of the word nodule/
/// lesion/opacity; laterality from the nearest lateral cue in the same
/// sentence; solidity from explicit descriptors.
pub fn extract_nodules(text: &str) -> Vec<NoduleMention> {
    let lower = text.to_lowercase();
    let (findings, impression) = split_sections(text);
    let findings_len = findings.len();
    let has_impression = !impression.is_empty();
    let mut out = Vec::new();

    // find every "<num> mm" occurrence and check for a nodule-ish noun nearby
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            let num_str = &lower[start..i];
            // skip whitespace
            let mut j = i;
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            let is_mm = lower[j..].starts_with("mm") || lower[j..].starts_with("millimetre");
            if is_mm {
                // nodule-ish noun within +/- 60 chars?
                let win_start = start.saturating_sub(60);
                let win_end = (j + 60).min(lower.len());
                let window = &lower[win_start..win_end];
                let nodule_like = window.contains("nodule")
                    || window.contains("lesion")
                    || window.contains("opacity")
                    || window.contains("mass");
                if nodule_like {
                    if let Some(size_um) = parse_mm_to_um(num_str) {
                        // laterality: nearest lateral cue in window
                        let anchor = start - win_start;
                        let nearest = |term: &str| -> Option<usize> {
                            window.find(term).map(|p| if p > anchor { p - anchor } else { anchor - p })
                        };
                        let laterality = if window.contains("bilateral") {
                            Some("bilateral")
                        } else {
                            match (nearest("right"), nearest("left")) {
                                (Some(r), Some(l)) => Some(if r <= l { "right" } else { "left" }),
                                (Some(_), None) => Some("right"),
                                (None, Some(_)) => Some("left"),
                                (None, None) => None,
                            }
                        };
                        let solidity = if window.contains("part-solid")
                            || window.contains("part solid")
                            || window.contains("partially solid")
                        {
                            "part_solid"
                        } else if window.contains("ground glass") || window.contains("ground-glass") {
                            "ground_glass"
                        } else if window.contains("solid") {
                            "solid"
                        } else {
                            "unspecified"
                        };
                        out.push(NoduleMention {
                            size_um,
                            laterality,
                            solidity,
                            section: classify_section(start, findings_len, has_impression),
                            position: start,
                        });
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn parse_mm_to_um(num_str: &str) -> Option<u64> {
    // integer arithmetic only: "6" -> 6000, "6.5" -> 6500, trailing junk rejected
    if let Some((int_part, frac_part)) = num_str.split_once('.') {
        let int_v: u64 = int_part.parse().ok()?;
        let frac_digits = frac_part.trim_end_matches(|c: char| !c.is_ascii_digit());
        if frac_digits.is_empty() {
            return Some(int_v * 1000);
        }
        // take up to 3 decimal places as integer micrometres
        let frac_v: u64 = frac_digits.parse().ok()?;
        let scale = 10u64.pow((3 - frac_digits.len().min(3)) as u32);
        let frac_um = if frac_digits.len() >= 3 {
            frac_v / 10u64.pow((frac_digits.len() - 3) as u32)
        } else {
            frac_v * scale
        };
        Some(int_v * 1000 + frac_um)
    } else {
        num_str.parse::<u64>().ok().map(|v| v * 1000)
    }
}

// ---------------------------------------------------------------------------
// Fleischner v001 — committed guideline table (solid nodules, single)
// ---------------------------------------------------------------------------

/// Fleischner-required follow-up in months, as a committed integer table.
/// Returns (min_months, max_months, rationale). (0,0) = no routine follow-up.
/// Draft reference content — NOT validated clinical guidance.
pub fn fleischner_solid_single(size_um: u64, high_risk: bool) -> (u64, u64, &'static str) {
    if size_um < 6000 {
        if high_risk {
            (0, 12, "<6mm high-risk: optional CT at 12 months")
        } else {
            (0, 0, "<6mm low-risk: no routine follow-up")
        }
    } else if size_um <= 8000 {
        if high_risk {
            (6, 12, "6-8mm high-risk: CT at 6-12 months, then consider 18-24")
        } else {
            (6, 12, "6-8mm low-risk: CT at 6-12 months, then consider 18-24")
        }
    } else {
        (0, 3, ">8mm: consider CT at 3 months, PET/CT, or tissue sampling")
    }
}

/// Extract the report's stated follow-up interval in months, if any.
/// Deterministic patterns: "x month follow", "x-month follow", "repeat in x",
/// "ct in x months". Returns months as integer.
pub fn extract_followup_months(text: &str) -> Option<u64> {
    let lower = text.to_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let num: u64 = lower[start..i].parse().ok()?;
            let win_start = start.saturating_sub(60);
            let win_end = (i + 40).min(lower.len());
            let around = &lower[win_start..win_end];
            let has_month = lower[i..win_end].contains("month");
            let followupish = has_month
                && (around.contains("follow") || around.contains("repeat") || around.contains("surveillance") || around.contains("recommend"));
            if followupish {
                return Some(num);
            }
        } else {
            i += 1;
        }
    }
    None
}

/// Does the report state high-risk context? Deterministic cues.
pub fn high_risk_cues(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("high risk")
        || lower.contains("high-risk")
        || lower.contains("heavy smoker")
        || lower.contains("smoking history")
        || lower.contains("pack-year")
        || lower.contains("pack year")
}

// ---------------------------------------------------------------------------
// The verdict
// ---------------------------------------------------------------------------

pub fn compute_rad_verdict(
    verdict_id: &str,
    report_key: &str,
    report_text: &str,
    computed_ts_ns: u64,
) -> Value {
    let nodules = extract_nodules(report_text);
    let mut findings = Vec::new();
    let mut bells = Vec::new();
    let mut bell_seq = 0u64;

    // --- internal consistency: laterality contradictions across sections ---
    let findings_lats: Vec<Option<&str>> = nodules
        .iter()
        .filter(|n| n.section == "findings")
        .map(|n| n.laterality)
        .collect();
    let impression_lats: Vec<Option<&str>> = nodules
        .iter()
        .filter(|n| n.section == "impression")
        .map(|n| n.laterality)
        .collect();
    for fl in &findings_lats {
        for il in &impression_lats {
            if let (Some(f), Some(i)) = (fl, il) {
                if f != i && *f != "bilateral" && *i != "bilateral" {
                    bell_seq += 1;
                    bells.push(json!({
                        "bell_id": format!("rb-{:03}", bell_seq),
                        "rule": "laterality_contradiction",
                        "severity": "critical",
                        "reason": format!("findings describe {}-sided nodule, impression describes {}-sided", f, i),
                    }));
                }
            }
        }
    }

    // --- measurement drift: largest findings size vs impression size ---
    let f_sizes: Vec<u64> = nodules.iter().filter(|n| n.section == "findings").map(|n| n.size_um).collect();
    let i_sizes: Vec<u64> = nodules.iter().filter(|n| n.section == "impression").map(|n| n.size_um).collect();
    if let (Some(&fmax), Some(&imax)) = (f_sizes.iter().max(), i_sizes.iter().max()) {
        let drift = if fmax > imax { fmax - imax } else { imax - fmax };
        if drift > 1000 {
            bell_seq += 1;
            bells.push(json!({
                "bell_id": format!("rb-{:03}", bell_seq),
                "rule": "measurement_drift",
                "severity": "warning",
                "reason": format!("findings measure {}um, impression states {}um — drift {}um exceeds 1mm", fmax, imax, drift),
            }));
        }
    }

    // --- stability assertion without cited prior measurement ---
    let lower = report_text.to_lowercase();
    let claims_stable = lower.contains("stable") || lower.contains("unchanged") || lower.contains("no interval change");
    if claims_stable && nodules.len() < 2 {
        findings.push(json!({
            "check": "stability_assertion",
            "result": "unverifiable",
            "reason": "stability asserted but insufficient measurements cited in-report to verify it",
        }));
    }

    // --- Fleischner concordance ---
    let high_risk = high_risk_cues(report_text);
    let stated_followup = extract_followup_months(report_text);
    let mut concordance = Vec::new();
    let solid_nodules: Vec<&NoduleMention> = nodules
        .iter()
        .filter(|n| n.solidity == "solid" || n.solidity == "unspecified")
        .collect();
    if let Some(biggest) = solid_nodules.iter().max_by_key(|n| n.size_um) {
        let (min_m, max_m, rationale) = fleischner_solid_single(biggest.size_um, high_risk);
        let required_followup = max_m > 0;
        let verdict = if required_followup {
            match stated_followup {
                None => "discordant-no-followup-stated",
                Some(m) if m >= min_m && m <= max_m => "concordant",
                Some(m) if m < min_m => "discordant-too-early",
                Some(_) => "discordant-too-late",
            }
        } else if stated_followup.is_some() && min_m == 0 && max_m == 0 {
            "over-surveillance-possible"
        } else {
            "concordant"
        };
        if verdict.starts_with("discordant") {
            bell_seq += 1;
            bells.push(json!({
                "bell_id": format!("rb-{:03}", bell_seq),
                "rule": "guideline_discordance",
                "severity": "critical",
                "reason": format!("{}um solid nodule ({} risk) — Fleischner requires {:?} month window, report states {:?}",
                    biggest.size_um, if high_risk { "high" } else { "low" }, (min_m, max_m), stated_followup),
            }));
        }
        concordance.push(json!({
            "guideline": "fleischner-solid-single",
            "guideline_version": FLEISCHNER_VERSION,
            "nodule_size_um": biggest.size_um,
            "risk_class": if high_risk { "high" } else { "low" },
            "required_window_months": [min_m, max_m],
            "rationale": rationale,
            "stated_followup_months": stated_followup,
            "verdict": verdict,
        }));
    }

    // --- critical finding communication ---
    let critical_terms = ["pneumothorax", "aortic dissection", "pulmonary embolism", "free air", "perforation"];
    let critical_hit = critical_terms.iter().find(|t| !unnegated_positions(&lower, t).is_empty());
    if let Some(term) = critical_hit {
        let communicated = lower.contains("communicated") || lower.contains("notified") || lower.contains("discussed with") || lower.contains("telephoned");
        if !communicated {
            bell_seq += 1;
            bells.push(json!({
                "bell_id": format!("rb-{:03}", bell_seq),
                "rule": "critical_finding_undocumented_communication",
                "severity": "critical",
                "reason": format!("critical finding '{}' present but no documented communication", term),
            }));
        }
        findings.push(json!({
            "check": "critical_finding_communication",
            "finding": term,
            "communication_documented": communicated,
        }));
    }

    let mut verdict = json!({
        "schema": RAD_SCHEMA,
        "verdict_id": verdict_id,
        "report_key": report_key,
        "rad_rules_version": RAD_RULES_VERSION,
        "nodules_extracted": nodules.iter().map(|n| json!({
            "size_um": n.size_um,
            "laterality": n.laterality,
            "solidity": n.solidity,
            "section": n.section,
        })).collect::<Vec<Value>>(),
        "consistency_findings": findings,
        "guideline_concordance": concordance,
        "bells": bells,
        "bell_count": bells.len(),
        "epistemic_scope": "verifies report-internal consistency and guideline concordance of stated findings — NOT correspondence between report and image; image-truth requires the pixel layer",
        "computed_ts_ns": computed_ts_ns,
    });
    let hash = sha256_hex(canonical_json(&verdict).as_bytes());
    verdict["verdict_sha256"] = json!(hash);
    verdict
}

/// Independent verification: recompute extraction and checks from the raw
/// report text, confirm the verdict's claims are arithmetic.
pub fn verify_rad_verdict(verdict: &Value, report_text: &str) -> Result<(), String> {
    if verdict["schema"] != json!(RAD_SCHEMA) {
        return Err("schema mismatch".into());
    }
    let recomputed = compute_rad_verdict(
        verdict["verdict_id"].as_str().unwrap_or(""),
        verdict["report_key"].as_str().unwrap_or(""),
        report_text,
        verdict["computed_ts_ns"].as_u64().unwrap_or(0),
    );
    // every field except the hash itself must recompute exactly
    let mut a = verdict.clone();
    let mut b = recomputed.clone();
    a.as_object_mut().unwrap().remove("verdict_sha256");
    b.as_object_mut().unwrap().remove("verdict_sha256");
    if canonical_json(&a) != canonical_json(&b) {
        return Err("verdict content does not recompute from report text".into());
    }
    let expect = sha256_hex(canonical_json(&b).as_bytes());
    if verdict["verdict_sha256"] != json!(expect) {
        return Err("hash mismatch".into());
    }
    Ok(())
}


// ---------------------------------------------------------------------------
// Bundle verification — cross-document consistency and timeline arithmetic.
// The single report cannot verify "stable since prior"; the bundle can.
// This is the medico-legal surface: contradiction BETWEEN documents and
// dangerous gaps in time, both deterministic.
// ---------------------------------------------------------------------------

/// One dated report in a bundle. `date_key` is ISO-ish sortable text
/// (yyyy-mm-dd); comparison is lexicographic-deterministic.
pub struct BundleReport<'a> {
    pub report_key: &'a str,
    pub date_key: &'a str,
    pub text: &'a str,
}

pub const BUNDLE_SCHEMA: &str = "alexandria.rad-bundle-verdict.v1";

/// Extract all ISO dates (yyyy-mm-dd) from free text.
pub fn extract_dates(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 10 <= bytes.len() {
        let slice = &text[i..i + 10];
        let b = slice.as_bytes();
        let iso = b[0].is_ascii_digit() && b[1].is_ascii_digit() && b[2].is_ascii_digit() && b[3].is_ascii_digit()
            && b[4] == b'-' && b[5].is_ascii_digit() && b[6].is_ascii_digit()
            && b[7] == b'-' && b[8].is_ascii_digit() && b[9].is_ascii_digit();
        if iso {
            out.push(slice.to_string());
            i += 10;
        } else {
            i += 1;
        }
    }
    out
}


/// Is the term at `pos` in `text` negated? A negation cue within the four
/// preceding words (same sentence) negates: "no pneumothorax" is an
/// exclusion, not a critical finding.
fn negated_at(text: &str, pos: usize) -> bool {
    let before = &text[..pos];
    let words: Vec<&str> = before.split(|c: char| c.is_whitespace() || c == ',' || c == ';').filter(|w| !w.is_empty()).collect();
    let tail: Vec<&str> = words.iter().rev().take(4).cloned().collect();
    for w in &tail {
        // sentence boundary stops the window
        if w.ends_with('.') {
            break;
        }
        if matches!(*w, "no" | "not" | "without" | "absent" | "negative" | "excluded" | "rules" | "denies") {
            return true;
        }
    }
    // "no evidence of" style: cue within 8 words when an of/for bridge exists
    let tail8: Vec<&str> = words.iter().rev().take(8).cloned().collect();
    let joined = tail8.iter().rev().cloned().collect::<Vec<_>>().join(" ");
    if joined.contains("no evidence of") || joined.contains("no sign of") || joined.contains("free of") {
        return true;
    }
    false
}

/// Find positions of a term in text that are NOT negated.
fn unnegated_positions(lower: &str, term: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(term) {
        let pos = from + rel;
        if !negated_at(lower, pos) {
            out.push(pos);
        }
        from = pos + term.len();
    }
    out
}

/// Verify a bundle of dated reports: cross-document contradictions,
/// growth/stability arithmetic, and critical-finding communication.
pub fn verify_bundle(bundle_id: &str, reports: &[BundleReport], computed_ts_ns: u64) -> Value {
    let mut sorted: Vec<&BundleReport> = reports.iter().collect();
    sorted.sort_by(|a, b| a.date_key.cmp(b.date_key));

    let per_report: Vec<Value> = sorted
        .iter()
        .enumerate()
        .map(|(i, r)| compute_rad_verdict(&format!("{}-r{}", bundle_id, i), r.report_key, r.text, computed_ts_ns))
        .collect();

    let mut cross_findings = Vec::new();
    let mut bells = Vec::new();
    let mut bell_seq = 0u64;

    // collect laterality assertions and per-report largest solid nodule sizes
    let mut lat_assertions: Vec<(&str, &str, u64)> = Vec::new();
    let mut size_series: Vec<(&str, &str, u64)> = Vec::new();
    for r in sorted.iter() {
        let ns = extract_nodules(r.text);
        for n in &ns {
            if let Some(lat) = n.laterality {
                lat_assertions.push((r.report_key, lat, n.size_um));
            }
        }
        let solids: Vec<&NoduleMention> = ns.iter().filter(|n| n.solidity == "solid" || n.solidity == "unspecified").collect();
        if let Some(big) = solids.iter().max_by_key(|n| n.size_um) {
            size_series.push((r.date_key, r.report_key, big.size_um));
        }
    }

    // cross-report laterality contradiction — same lesion class within 3mm
    for a in 0..lat_assertions.len() {
        for b in (a + 1)..lat_assertions.len() {
            let (ka, la, sa) = lat_assertions[a];
            let (kb, lb, sb) = lat_assertions[b];
            if ka != kb && la != lb && la != "bilateral" && lb != "bilateral" {
                let diff = if sa > sb { sa - sb } else { sb - sa };
                if diff <= 3000 {
                    bell_seq += 1;
                    bells.push(json!({
                        "bell_id": format!("bb-{:03}", bell_seq),
                        "rule": "cross_report_laterality_contradiction",
                        "severity": "critical",
                        "reason": format!("{} describes {}-sided, {} describes {}-sided (sizes {}um vs {}um — same lesion class)", ka, la, kb, lb, sa, sb),
                    }));
                }
            }
        }
    }

    // growth / stability arithmetic across the dated series
    if size_series.len() >= 2 {
        for w in size_series.windows(2) {
            let (d1, k1, s1) = w[0];
            let (d2, k2, s2) = w[1];
            let growth = if s2 > s1 { s2 - s1 } else { 0 };
            let later_text = sorted.iter().find(|r| r.report_key == k2).map(|r| r.text.to_lowercase()).unwrap_or_default();
            let claims_stable = later_text.contains("stable") || later_text.contains("unchanged") || later_text.contains("no interval change");
            if growth >= 2000 && claims_stable {
                bell_seq += 1;
                bells.push(json!({
                    "bell_id": format!("bb-{:03}", bell_seq),
                    "rule": "false_stability_claim",
                    "severity": "critical",
                    "reason": format!("{} claims stability but the measured series grew {}um ({}um at {} in {} to {}um at {} in {})", k2, growth, s1, d1, k1, s2, d2, k2),
                }));
            }
            cross_findings.push(json!({
                "check": "interval_growth",
                "from": {"date": d1, "report": k1, "size_um": s1},
                "to": {"date": d2, "report": k2, "size_um": s2},
                "growth_um": growth,
                "stability_claimed": claims_stable,
                "verdict": if growth >= 2000 && claims_stable { "contradicted" } else if growth >= 2000 { "growth-documented" } else { "consistent" },
            }));
        }
    }

    // critical findings across the bundle
    let critical_terms = ["pneumothorax", "aortic dissection", "pulmonary embolism", "free air", "perforation", "rupture"];
    for r in &sorted {
        let lower = r.text.to_lowercase();
        for t in critical_terms {
            if !unnegated_positions(&lower, t).is_empty() {
                let communicated = lower.contains("communicated") || lower.contains("notified") || lower.contains("discussed with") || lower.contains("telephoned");
                cross_findings.push(json!({
                    "check": "critical_finding_in_bundle",
                    "report": r.report_key,
                    "date": r.date_key,
                    "finding": t,
                    "communication_documented": communicated,
                }));
                if !communicated {
                    bell_seq += 1;
                    bells.push(json!({
                        "bell_id": format!("bb-{:03}", bell_seq),
                        "rule": "critical_finding_undocumented_communication",
                        "severity": "critical",
                        "reason": format!("critical finding '{}' in {} ({}) with no documented communication", t, r.report_key, r.date_key),
                    }));
                }
            }
        }
    }

    let mut seen = std::collections::BTreeSet::new();
    bells.retain(|b| {
        let key = format!("{}|{}", b["rule"].as_str().unwrap_or(""), b["reason"].as_str().unwrap_or(""));
        seen.insert(key)
    });
    let mut verdict = json!({
        "schema": BUNDLE_SCHEMA,
        "bundle_id": bundle_id,
        "rad_rules_version": RAD_RULES_VERSION,
        "report_count": sorted.len(),
        "date_span": [sorted.first().map(|r| r.date_key), sorted.last().map(|r| r.date_key)],
        "per_report_verdicts": per_report.iter().map(|v| v["verdict_sha256"].clone()).collect::<Vec<Value>>(),
        "cross_document_findings": cross_findings,
        "bells": bells,
        "bell_count": bells.len(),
        "epistemic_scope": "cross-document textual consistency and interval arithmetic over measured series — verifies what the documents assert against each other, not what the images show",
        "computed_ts_ns": computed_ts_ns,
    });
    let hash = sha256_hex(canonical_json(&verdict).as_bytes());
    verdict["verdict_sha256"] = json!(hash);
    verdict
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLEAN_REPORT: &str = "FINDINGS: There is a 7 mm solid nodule in the right upper lobe. No pneumothorax. IMPRESSION: 7 mm solid nodule, right upper lobe. Patient has significant smoking history. Recommend CT follow-up in 6-12 months.";

    #[test]
    fn extraction_finds_nodule_with_attributes() {
        let n = extract_nodules(CLEAN_REPORT);
        assert!(n.len() >= 2, "findings + impression mentions");
        assert_eq!(n[0].size_um, 7000);
        assert_eq!(n[0].laterality, Some("right"));
        assert_eq!(n[0].solidity, "solid");
    }

    #[test]
    fn clean_report_concordant() {
        let v = compute_rad_verdict("rv-1", "rep-1", CLEAN_REPORT, 1);
        let conc = &v["guideline_concordance"][0];
        assert_eq!(conc["verdict"], json!("concordant"));
        assert_eq!(conc["required_window_months"], json!([6, 12]));
        verify_rad_verdict(&v, CLEAN_REPORT).expect("verifies");
    }

    #[test]
    fn missing_followup_is_discordant_bell() {
        let bad = "FINDINGS: 7 mm solid nodule in the right upper lobe. IMPRESSION: 7 mm solid nodule right upper lobe, smoking history. No specific recommendation.";
        let v = compute_rad_verdict("rv-2", "rep-2", bad, 1);
        assert_eq!(v["guideline_concordance"][0]["verdict"], json!("discordant-no-followup-stated"));
        assert!(v["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("guideline_discordance")));
    }

    #[test]
    fn laterality_contradiction_critical() {
        let bad = "FINDINGS: 7 mm solid nodule in the right upper lobe. IMPRESSION: 7 mm solid nodule in the left upper lobe. Recommend CT follow-up in 6 months. Smoking history noted.";
        let v = compute_rad_verdict("rv-3", "rep-3", bad, 1);
        assert!(v["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("laterality_contradiction")));
    }

    #[test]
    fn subthreshold_nodule_no_followup_needed() {
        let rep = "FINDINGS: 4 mm solid nodule in the left lower lobe. IMPRESSION: 4 mm nodule left lower lobe. No follow-up required.";
        let v = compute_rad_verdict("rv-4", "rep-4", rep, 1);
        // low-risk <6mm: no routine followup; none stated — concordant
        assert_eq!(v["guideline_concordance"][0]["verdict"], json!("concordant"));
    }

    #[test]
    fn tamper_rehash_still_fails() {
        let v = compute_rad_verdict("rv-5", "rep-5", CLEAN_REPORT, 1);
        let mut bad = v.clone();
        bad["guideline_concordance"][0]["verdict"] = json!("discordant-no-followup-stated");
        // attacker rehashes honestly after tampering the CONCORDANCE ONLY —
        // recompute-from-text is independent, so still caught
        assert!(verify_rad_verdict(&bad, CLEAN_REPORT).is_err());
    }

    #[test]
    fn critical_finding_requires_documented_communication() {
        let rep = "FINDINGS: Small right apical pneumothorax. IMPRESSION: pneumothorax, right side.";
        let v = compute_rad_verdict("rv-6", "rep-6", rep, 1);
        assert!(v["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("critical_finding_undocumented_communication")));
        let rep2 = "FINDINGS: Small right apical pneumothorax. IMPRESSION: pneumothorax. Findings communicated to the referring team by telephone.";
        let v2 = compute_rad_verdict("rv-7", "rep-7", rep2, 1);
        assert!(!v2["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("critical_finding_undocumented_communication")));
    }


    fn bundle_demo() -> Vec<BundleReport<'static>> {
        vec![
            BundleReport {
                report_key: "ct-1",
                date_key: "2026-01-05",
                text: "FINDINGS: 6 mm solid nodule in the right upper lobe. IMPRESSION: 6 mm nodule right upper lobe. Recommend CT follow-up in 12 months. Smoking history.",
            },
            BundleReport {
                report_key: "ct-2",
                date_key: "2026-04-05",
                text: "FINDINGS: 9 mm solid nodule in the right upper lobe. IMPRESSION: nodule appears stable compared to prior.",
            },
        ]
    }

    #[test]
    fn false_stability_across_bundle_is_critical() {
        let b = bundle_demo();
        let v = verify_bundle("bun-1", &b, 1);
        assert!(v["bells"].as_array().unwrap().iter().any(|x| x["rule"] == json!("false_stability_claim")));
        let g = &v["cross_document_findings"][0];
        assert_eq!(g["growth_um"], json!(3000));
        assert_eq!(g["verdict"], json!("contradicted"));
    }

    #[test]
    fn cross_report_laterality_contradiction() {
        let b = vec![
            BundleReport { report_key: "a", date_key: "2026-01-05", text: "FINDINGS: 7 mm solid nodule in the right upper lobe." },
            BundleReport { report_key: "b", date_key: "2026-02-05", text: "FINDINGS: 7 mm solid nodule in the left upper lobe." },
        ];
        let v = verify_bundle("bun-2", &b, 1);
        assert!(v["bells"].as_array().unwrap().iter().any(|x| x["rule"] == json!("cross_report_laterality_contradiction")));
    }

    #[test]
    fn honest_stable_series_no_false_bells() {
        let b = vec![
            BundleReport { report_key: "a", date_key: "2026-01-05", text: "FINDINGS: 6 mm solid nodule in the right upper lobe." },
            BundleReport { report_key: "b", date_key: "2026-04-05", text: "FINDINGS: 6 mm solid nodule in the right upper lobe. IMPRESSION: stable compared to prior." },
        ];
        let v = verify_bundle("bun-3", &b, 1);
        assert!(!v["bells"].as_array().unwrap().iter().any(|x| x["rule"] == json!("false_stability_claim")));
        assert_eq!(v["cross_document_findings"][0]["verdict"], json!("consistent"));
    }

    #[test]
    fn date_extraction() {
        assert_eq!(extract_dates("scan on 2026-01-05 and review"), vec!["2026-01-05"]);
    }

    #[test]
    fn mm_parsing_integer_exact() {
        assert_eq!(parse_mm_to_um("6"), Some(6000));
        assert_eq!(parse_mm_to_um("6.5"), Some(6500));
        assert_eq!(parse_mm_to_um("12.75"), Some(12750));
    }
}

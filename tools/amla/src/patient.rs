//! Memory A — patient-state memory: temporal index over the chart stream
//! with baselines, variability, deviation features and per-series hashes.

use crate::canon::{canon_sha256, merkle_root};
use serde_json::{json, Map, Value};

const UNITS: &[(&str, &str)] = &[
    ("urine_ml", "mL/h"),
    ("map", "mmHg"),
    ("k", "mmol/L"),
    ("creatinine", "mg/dL"),
    ("spo2", "%"),
    ("fluid_balance_cum_ml", "mL"),
    ("rr", "/min"),
];

fn unit_of(key: &str) -> &'static str {
    UNITS
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, u)| *u)
        .unwrap_or("")
}

fn num(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

fn pstdev(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
    (var.sqrt() * 1e6).round() / 1e6
}

fn round6(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// Default rule thresholds — the t-v001 literals, all integer milli
/// (6000 = 6.0 mmol/L, 1500 = 1.5x). Stream values are quantized to milli
/// (1e-3 of the unit) so every comparison is exact integer arithmetic.
pub fn default_rules() -> Value {
    json!({
        "k_severe": {"k_min_milli": 6000},
        "k_trend": {"k_min_milli": 5500, "rise_min_milli": 500, "floor_milli": 5000},
        "oliguria_trend": {"min_consecutive_declines": 3, "ml_per_kg_h_milli": 500},
        "fluid_overload": {"cum_min_ml": 2000, "spo2_drop_min": 2},
        "cr_trend": {"baseline_ratio_milli": 1500},
    })
}

fn milli_of(v: &Value) -> i64 {
    (v.as_f64().unwrap_or(0.0) * 1000.0).round() as i64
}

/// Exact decimal rendering of `units` scaled by 10^-scale, trailing zeros
/// trimmed — byte-identical to Rust's f64 Display for milli-precision values
/// (3500 milli -> "3.5", 3000 -> "3").
fn fmt_decimal(units: i64, scale: u32) -> String {
    let sign = if units < 0 { "-" } else { "" };
    let a = units.unsigned_abs();
    let base = 10u64.pow(scale);
    let int = a / base;
    let frac = a % base;
    if frac == 0 {
        return format!("{sign}{int}");
    }
    let mut f = format!("{:0width$}", frac, width = scale as usize);
    while f.ends_with('0') {
        f.pop();
    }
    format!("{sign}{int}.{f}")
}

fn fmt_milli(m: i64) -> String {
    fmt_decimal(m, 3)
}

/// The alert ladder — same rules as the ICU demo (single source of truth).
/// `rules` is the nested thresholds object (see default_rules); missing
/// fields fall back to the defaults. All arithmetic is integer milli.
pub fn evaluate_with(case: &Value, rules: &Value) -> Vec<(&'static str, &'static str, String)> {
    let mut alerts = Vec::new();
    let stream = case["stream"].as_array().expect("stream array");
    if stream.len() < 2 {
        return alerts;
    }
    let defaults = default_rules();
    let rv = |rule: &str, field: &str| -> i64 {
        rules
            .get(rule)
            .and_then(|r| r.get(field))
            .and_then(Value::as_i64)
            .unwrap_or_else(|| defaults[rule][field].as_i64().unwrap())
    };
    let weight = milli_of(&case["weight_kg"]);
    let first = &stream[0];
    let last = &stream[stream.len() - 1];

    // r_potassium: severe >= k_min IMMEDIATE; >= kt_min or rise >= rise_min (with floor) URGENT
    let k0 = milli_of(&first["k"]);
    let k1 = milli_of(&last["k"]);
    let rise = k1 - k0;
    if k1 >= rv("k_severe", "k_min_milli") {
        alerts.push(("IMMEDIATE", "k_severe", format!(
            "Potassium {} mmol/L (from {}) — severe range. Continuous monitoring, urgent treatment priorities, stop potassium-raising drugs, recheck now.",
            fmt_milli(k1), fmt_milli(k0))));
    } else if k1 >= rv("k_trend", "k_min_milli")
        || (rise >= rv("k_trend", "rise_min_milli") && k1 >= rv("k_trend", "floor_milli"))
    {
        alerts.push(("URGENT", "k_trend", format!(
            "Potassium rising {} -> {} mmol/L over the stream (+{}). With falling urine output this is the combination that must not wait for the next round — recheck potassium and review renal clearance.",
            fmt_milli(k0), fmt_milli(k1), fmt_milli(rise))));
    }

    // r_oliguria: >= N consecutive declines AND latest < rate mL/kg/h -> URGENT
    if stream.len() >= 3 {
        let mut declines = 0usize;
        for i in (1..stream.len()).rev() {
            if milli_of(&stream[i]["urine_ml"]) < milli_of(&stream[i - 1]["urine_ml"]) {
                declines += 1;
            } else {
                break;
            }
        }
        let rate = rv("oliguria_trend", "ml_per_kg_h_milli");
        let latest = milli_of(&last["urine_ml"]);
        // latest < rate/1000 * weight/1000  <=>  latest*1000 < rate*weight  (exact)
        if declines as i64 >= rv("oliguria_trend", "min_consecutive_declines")
            && latest * 1000 < rate * weight
        {
            // rate*weight is the exact threshold in micro-mL/h (1e-6 mL/h).
            let threshold_micro = rate * weight;
            let series: Vec<String> = stream
                .iter()
                .map(|p| fmt_milli(milli_of(&p["urine_ml"])))
                .collect();
            alerts.push(("URGENT", "oliguria_trend", format!(
                "Urine output falling {declines} consecutive hours ({} mL/h); latest {} mL/h is below {} mL/kg/h ({} mL/h at {} kg). Trajectory consistent with evolving AKI — creatinine lags; review perfusion, nephrotoxins, fluid balance now.",
                series.join(" -> "), fmt_milli(latest), fmt_milli(rate),
                fmt_decimal(threshold_micro, 6), fmt_milli(weight))));
        }
    }

    // r_fluid_overload: cumulative >= cum_min AND gain > 0 AND spo2 drop >= drop_min
    let bal0 = milli_of(&first["fluid_balance_cum_ml"]);
    let bal1 = milli_of(&last["fluid_balance_cum_ml"]);
    let gain = bal1 - bal0;
    let spo2_drop = milli_of(&first["spo2"]) - milli_of(&last["spo2"]);
    if bal1 >= rv("fluid_overload", "cum_min_ml") * 1000
        && gain > 0
        && spo2_drop >= rv("fluid_overload", "spo2_drop_min") * 1000
    {
        alerts.push(("URGENT", "fluid_overload", format!(
            "Cumulative balance +{} mL (+{} mL over the stream) with SpO2 falling {} -> {}%. Overload warning, not a reflex fluid challenge — review fluid status and de-escalation.",
            fmt_milli(bal1), fmt_milli(gain),
            fmt_milli(milli_of(&first["spo2"])), fmt_milli(milli_of(&last["spo2"])))));
    }

    // r_creatinine: latest >= ratio x baseline -> REVIEW
    // cr/1000 >= (ratio/1000)*(base/1000)  <=>  cr*1000 >= ratio*base  (exact)
    let base = milli_of(&case["baseline_creatinine"]);
    let latest_cr = milli_of(&last["creatinine"]);
    let ratio = rv("cr_trend", "baseline_ratio_milli");
    if latest_cr * 1000 >= ratio * base {
        alerts.push(("REVIEW", "cr_trend", format!(
            "Creatinine {} mg/dL vs baseline {} (>={}x). Documented for the next round with the trend packaged.",
            fmt_milli(latest_cr), fmt_milli(base), fmt_milli(ratio))));
    }

    let order = |p: &str| match p {
        "IMMEDIATE" => 0,
        "URGENT" => 1,
        _ => 2,
    };
    alerts.sort_by_key(|(p, _, _)| order(p));
    alerts
}

/// The alert ladder with the default (t-v001) thresholds.
pub fn evaluate(case: &Value) -> Vec<(&'static str, &'static str, String)> {
    evaluate_with(case, &default_rules())
}

pub fn deviation_features_with(case: &Value, rules: &Value) -> Vec<Value> {
    evaluate_with(case, rules)
        .into_iter()
        .map(|(priority, rule, reason)| {
            json!({"feature": rule, "detail": reason, "severity_hint": priority})
        })
        .collect()
}

pub fn deviation_features(case: &Value) -> Vec<Value> {
    deviation_features_with(case, &default_rules())
}

pub fn build_patient_memory(case: &Value) -> Value {
    let stream = case["stream"].as_array().expect("stream array");
    let keys: Vec<String> = stream[0]
        .as_object()
        .expect("stream point object")
        .keys()
        .filter(|k| k.as_str() != "hour")
        .cloned()
        .collect();

    let mut series = Map::new();
    let mut baselines = Map::new();
    let mut variability = Map::new();
    let mut series_hashes = Map::new();

    for key in &keys {
        let points: Vec<Value> = stream
            .iter()
            .map(|p| json!({"t": p["hour"], "v": p[key]}))
            .collect();
        series.insert(key.clone(), json!({"points": points, "unit": unit_of(key)}));

        if key == "creatinine" && case.get("baseline_creatinine").is_some() {
            baselines.insert(
                key.clone(),
                json!({
                    "source": "case.baseline_creatinine",
                    "value": case["baseline_creatinine"],
                }),
            );
        } else {
            baselines.insert(
                key.clone(),
                json!({
                    "source": "stream_first_point",
                    "value": stream[0][key],
                }),
            );
        }

        let vals: Vec<f64> = stream.iter().map(|p| num(&p[key])).collect();
        let n = vals.len();
        let delta_last = if n > 1 {
            vals[n - 1] - vals[n - 2]
        } else {
            0.0
        };
        let delta_window = vals[n - 1] - vals[0];
        let slope = round6(delta_window / (n.max(2) - 1) as f64);
        let mut direction: i64 = 0;
        for i in (1..n).rev() {
            if vals[i] > vals[i - 1] {
                direction = if direction >= 0 { direction + 1 } else { 1 };
            } else if vals[i] < vals[i - 1] {
                direction = if direction <= 0 { direction - 1 } else { -1 };
            } else {
                break;
            }
        }
        let sigma = pstdev(&vals);
        let mean = vals.iter().sum::<f64>() / n as f64;
        let z = if sigma > 0.0 {
            round6((vals[n - 1] - mean) / sigma)
        } else {
            0.0
        };
        variability.insert(
            key.clone(),
            json!({
                "n": n, "delta_last": delta_last, "delta_window": delta_window,
                "slope_per_step": slope, "consecutive_direction": direction,
                "sigma": sigma, "z_latest": z,
            }),
        );
        series_hashes.insert(key.clone(), json!(canon_sha256(&series[key]["points"])));
    }

    let mut leaves: Vec<String> = series_hashes
        .iter()
        .map(|(_, v)| v.as_str().unwrap().to_string())
        .collect();
    leaves.sort();
    let memory_root = merkle_root(&leaves);

    json!({
        "schema": "alexandria.patient.v1",
        "case_id": case["case_id"],
        "case_sha256": canon_sha256(case),
        "series": series,
        "baselines": baselines,
        "variability": variability,
        "deviation_features": deviation_features(case),
        "series_hashes": series_hashes,
        "memory_root": memory_root,
    })
}

pub fn get_series(pmem: &Value, signal: &str) -> Vec<f64> {
    pmem["series"][signal]["points"]
        .as_array()
        .map(|pts| pts.iter().map(|p| num(&p["v"])).collect())
        .unwrap_or_default()
}

pub fn load_or_build_patient_memory(
    case: &Value,
    memory_dir: &std::path::Path,
    rebuild: bool,
) -> anyhow::Result<Value> {
    std::fs::create_dir_all(memory_dir)?;
    let case_id = case["case_id"].as_str().unwrap();
    let path = memory_dir.join(format!("{case_id}.patient.json"));
    let case_hash = canon_sha256(case);
    if path.exists() && !rebuild {
        let cached: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
        if cached["case_sha256"] == json!(case_hash) {
            return Ok(cached);
        }
    }
    let mem = build_patient_memory(case);
    std::fs::write(&path, serde_json::to_string_pretty(&mem)?)?;
    Ok(mem)
}

#[cfg(test)]
mod tests {
    use super::{default_rules, evaluate, evaluate_with};
    use serde_json::{json, Value};

    /// The pre-refactor float implementation, frozen verbatim as the reference
    /// for the byte-identity regression. Never edit this function.
    fn evaluate_reference_f64(case: &Value) -> Vec<(&'static str, &'static str, String)> {
        fn num(v: &Value) -> f64 {
            v.as_f64().unwrap_or(0.0)
        }
        fn round6(x: f64) -> f64 {
            (x * 1e6).round() / 1e6
        }
        let mut alerts = Vec::new();
        let stream = case["stream"].as_array().expect("stream array");
        if stream.len() < 2 {
            return alerts;
        }
        let weight = num(&case["weight_kg"]);
        let first = &stream[0];
        let last = &stream[stream.len() - 1];

        let k0 = num(&first["k"]);
        let k1 = num(&last["k"]);
        let rise = if (k1 - k0).abs() < 1e-9 {
            0.0
        } else {
            round6(k1 - k0)
        };
        if k1 >= 6.0 {
            alerts.push(("IMMEDIATE", "k_severe", format!(
                "Potassium {k1} mmol/L (from {k0}) — severe range. Continuous monitoring, urgent treatment priorities, stop potassium-raising drugs, recheck now.")));
        } else if k1 >= 5.5 || (rise >= 0.5 && k1 >= 5.0) {
            alerts.push(("URGENT", "k_trend", format!(
                "Potassium rising {k0} -> {k1} mmol/L over the stream (+{rise}). With falling urine output this is the combination that must not wait for the next round — recheck potassium and review renal clearance.")));
        }

        if stream.len() >= 3 {
            let mut declines = 0usize;
            for i in (1..stream.len()).rev() {
                if num(&stream[i]["urine_ml"]) < num(&stream[i - 1]["urine_ml"]) {
                    declines += 1;
                } else {
                    break;
                }
            }
            let threshold = 0.5 * weight;
            let latest = num(&last["urine_ml"]);
            if declines >= 3 && latest < threshold {
                let series: Vec<String> = stream
                    .iter()
                    .map(|p| num(&p["urine_ml"]).to_string())
                    .collect();
                alerts.push(("URGENT", "oliguria_trend", format!(
                    "Urine output falling {declines} consecutive hours ({} mL/h); latest {latest} mL/h is below 0.5 mL/kg/h ({threshold} mL/h at {weight} kg). Trajectory consistent with evolving AKI — creatinine lags; review perfusion, nephrotoxins, fluid balance now.",
                    series.join(" -> "))));
            }
        }

        let bal0 = num(&first["fluid_balance_cum_ml"]);
        let bal1 = num(&last["fluid_balance_cum_ml"]);
        let gain = bal1 - bal0;
        let spo2_drop = num(&first["spo2"]) - num(&last["spo2"]);
        if bal1 >= 2000.0 && gain > 0.0 && spo2_drop >= 2.0 {
            alerts.push(("URGENT", "fluid_overload", format!(
                "Cumulative balance +{bal1} mL (+{gain} mL over the stream) with SpO2 falling {} -> {}%. Overload warning, not a reflex fluid challenge — review fluid status and de-escalation.",
                num(&first["spo2"]), num(&last["spo2"]))));
        }

        let base = num(&case["baseline_creatinine"]);
        let latest_cr = num(&last["creatinine"]);
        if latest_cr >= 1.5 * base {
            alerts.push(("REVIEW", "cr_trend", format!(
                "Creatinine {latest_cr} mg/dL vs baseline {base} (>=1.5x). Documented for the next round with the trend packaged.")));
        }

        let order = |p: &str| match p {
            "IMMEDIATE" => 0,
            "URGENT" => 1,
            _ => 2,
        };
        alerts.sort_by_key(|(p, _, _)| order(p));
        alerts
    }

    fn point(hour: i64, k: f64, urine: f64, cr: f64, spo2: f64, bal: f64) -> Value {
        json!({"hour": hour, "k": k, "urine_ml": urine, "creatinine": cr,
               "spo2": spo2, "fluid_balance_cum_ml": bal, "map": 70, "rr": 14})
    }

    fn case(id: &str, weight: f64, base_cr: f64, stream: Vec<Value>) -> Value {
        json!({"case_id": id, "scenario": "test", "narrative": "n",
               "weight_kg": weight, "baseline_creatinine": base_cr, "stream": stream})
    }

    fn fixture_cases() -> Vec<Value> {
        vec![
            // no alert — stable
            case(
                "stable",
                70.0,
                1.0,
                vec![
                    point(0, 4.2, 60.0, 1.0, 98.0, 200.0),
                    point(1, 4.2, 60.0, 1.0, 98.0, 250.0),
                    point(2, 4.3, 62.0, 1.0, 98.0, 300.0),
                ],
            ),
            // k_severe boundary exactly 6.0
            case(
                "k-severe-boundary",
                70.0,
                1.0,
                vec![
                    point(0, 5.1, 60.0, 1.0, 98.0, 200.0),
                    point(1, 5.6, 55.0, 1.0, 98.0, 250.0),
                    point(2, 6.0, 50.0, 1.0, 98.0, 300.0),
                ],
            ),
            // k_severe fractional
            case(
                "k-severe",
                72.5,
                1.1,
                vec![
                    point(0, 4.95, 60.0, 1.1, 98.0, 200.0),
                    point(1, 5.85, 55.0, 1.1, 98.0, 250.0),
                    point(2, 6.35, 50.0, 1.2, 98.0, 300.0),
                ],
            ),
            // k_trend via rise-only path (k1 below 5.5 but rise >= 0.5, floor met)
            case(
                "k-rise",
                70.0,
                1.0,
                vec![
                    point(0, 4.6, 60.0, 1.0, 98.0, 200.0),
                    point(1, 4.9, 55.0, 1.0, 98.0, 250.0),
                    point(2, 5.2, 50.0, 1.0, 98.0, 300.0),
                ],
            ),
            // k_trend boundary exactly 5.5
            case(
                "k-trend-boundary",
                70.0,
                1.0,
                vec![
                    point(0, 5.2, 60.0, 1.0, 98.0, 200.0),
                    point(1, 5.3, 55.0, 1.0, 98.0, 250.0),
                    point(2, 5.5, 50.0, 1.0, 98.0, 300.0),
                ],
            ),
            // oliguria, fractional urine + non-integer weight
            case(
                "oliguria",
                72.5,
                1.0,
                vec![
                    point(0, 4.2, 50.5, 1.0, 98.0, 200.0),
                    point(1, 4.2, 40.25, 1.0, 98.0, 250.0),
                    point(2, 4.2, 30.5, 1.0, 98.0, 300.0),
                    point(3, 4.2, 20.75, 1.0, 98.0, 350.0),
                ],
            ),
            // oliguria strict boundary: latest == 0.5*weight exactly -> NO fire
            case(
                "oliguria-boundary",
                70.0,
                1.0,
                vec![
                    point(0, 4.2, 50.0, 1.0, 98.0, 200.0),
                    point(1, 4.2, 45.0, 1.0, 98.0, 250.0),
                    point(2, 4.2, 40.0, 1.0, 98.0, 300.0),
                    point(3, 4.2, 35.0, 1.0, 98.0, 350.0),
                ],
            ),
            // oliguria just under the boundary
            case(
                "oliguria-just-under",
                70.0,
                1.0,
                vec![
                    point(0, 4.2, 50.0, 1.0, 98.0, 200.0),
                    point(1, 4.2, 45.0, 1.0, 98.0, 250.0),
                    point(2, 4.2, 40.0, 1.0, 98.0, 300.0),
                    point(3, 4.2, 34.999, 1.0, 98.0, 350.0),
                ],
            ),
            // fluid overload fractional balances
            case(
                "fluid",
                80.0,
                1.0,
                vec![
                    point(0, 4.2, 60.0, 1.0, 97.5, 500.5),
                    point(1, 4.2, 55.0, 1.0, 96.0, 1200.25),
                    point(2, 4.2, 50.0, 1.0, 95.0, 2100.75),
                ],
            ),
            // fluid boundary: drop exactly 2, balance exactly 2000 -> fires
            case(
                "fluid-boundary",
                80.0,
                1.0,
                vec![
                    point(0, 4.2, 60.0, 1.0, 97.0, 500.0),
                    point(1, 4.2, 55.0, 1.0, 96.0, 1200.0),
                    point(2, 4.2, 50.0, 1.0, 95.0, 2000.0),
                ],
            ),
            // cr_trend exact 1.5x boundary
            case(
                "cr-boundary",
                70.0,
                1.0,
                vec![
                    point(0, 4.2, 60.0, 1.0, 98.0, 200.0),
                    point(1, 4.2, 55.0, 1.2, 98.0, 250.0),
                    point(2, 4.2, 50.0, 1.5, 98.0, 300.0),
                ],
            ),
            // cr fractional baseline
            case(
                "cr-fractional",
                70.0,
                1.1,
                vec![
                    point(0, 4.2, 60.0, 1.1, 98.0, 200.0),
                    point(1, 4.2, 55.0, 1.4, 98.0, 250.0),
                    point(2, 4.2, 50.0, 1.7, 98.0, 300.0),
                ],
            ),
            // everything fires at once
            case(
                "all-rules",
                72.5,
                1.0,
                vec![
                    point(0, 4.9, 55.0, 1.0, 98.0, 500.0),
                    point(1, 5.4, 45.0, 1.1, 96.5, 1100.0),
                    point(2, 5.9, 35.0, 1.3, 95.0, 1700.0),
                    point(3, 6.4, 25.0, 1.6, 93.5, 2300.0),
                ],
            ),
        ]
    }

    #[test]
    fn evaluate_with_defaults_is_byte_identical_to_float_reference() {
        for case in fixture_cases() {
            let reference = evaluate_reference_f64(&case);
            let delegated = evaluate(&case);
            let explicit = evaluate_with(&case, &default_rules());
            assert_eq!(
                reference, delegated,
                "evaluate mismatch on {}",
                case["case_id"]
            );
            assert_eq!(
                reference, explicit,
                "evaluate_with mismatch on {}",
                case["case_id"]
            );
        }
    }

    #[test]
    fn real_corpus_cases_match_float_reference_when_present() {
        // Best-effort: if the clinical-evidence corpus exists on this machine,
        // every icu-*.json case must produce byte-identical reasons. Absent
        // corpus -> vacuous pass (hermetic CI).
        let cases_dir = crate::corpus_home().join("cases");
        let Ok(entries) = std::fs::read_dir(&cases_dir) else {
            return;
        };
        let mut checked = 0usize;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !(name.starts_with("icu-") && name.ends_with(".json")) {
                continue;
            }
            let text = std::fs::read_to_string(entry.path()).unwrap();
            let case: Value = serde_json::from_str(&text).unwrap();
            if case["stream"].as_array().map(|a| a.len()).unwrap_or(0) < 2 {
                continue;
            }
            assert_eq!(
                evaluate_reference_f64(&case),
                evaluate(&case),
                "corpus case {name}"
            );
            checked += 1;
        }
        println!("corpus regression cases checked: {checked}");
    }

    #[test]
    fn raised_k_min_milli_suppresses_k_severe() {
        let case = fixture_cases()
            .into_iter()
            .find(|c| c["case_id"] == "k-severe")
            .unwrap();
        let mut rules = default_rules();
        rules["k_severe"]["k_min_milli"] = json!(6500);
        let alerts = evaluate_with(&case, &rules);
        assert!(!alerts.iter().any(|(_, r, _)| *r == "k_severe"));
        // k1 6.35 still fires k_trend (>= 5500 milli)
        assert!(alerts.iter().any(|(_, r, _)| *r == "k_trend"));
        // and lowering the floor suppresses the trend too
        rules["k_trend"]["k_min_milli"] = json!(7000);
        rules["k_trend"]["floor_milli"] = json!(7000);
        let alerts = evaluate_with(&case, &rules);
        assert!(alerts
            .iter()
            .all(|(_, r, _)| *r != "k_trend" && *r != "k_severe"));
        // defaults still fire
        assert!(evaluate(&case).iter().any(|(_, r, _)| *r == "k_severe"));
    }
}

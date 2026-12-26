//! Memory A — patient-state memory: temporal index over the chart stream
//! with baselines, variability, deviation features and per-series hashes.

use crate::canon::{canon, canon_sha256, merkle_root};
use serde_json::{json, Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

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

// ----- chart-point schema (additive) -------------------------------------
//
// Logical point fields, all optional in the serialized tape for backwards
// compatibility:
//   t           legacy timestamp; when present it is BOTH clocks by default
//   v           numeric measured value (zero included); absent/null means gap
//   t_clin      clinical time (sample/measurement time)
//   t_arr       arrival time (when this system could first know the point)
//   state       "value" | "explicit_zero" | "not_charted"
//               ("zero"/"charted_zero" and "missing"/"gap" are accepted as
//               input aliases; derived effective views use the first vocabulary)
//   supersedes  integer committed index in the same series, or a point hash
//   point_sha256 optional stored copy of the derived point identity hash
//
// A legacy {"t","v"} object is therefore already complete: t is interpreted
// as t_clin and t_arr, and a numeric v (including 0) is a charted value.  We
// deliberately do not expand legacy points when rewriting memory: doing so
// would change every historical hash without adding information.  Enriched
// points carry only the extra fields they actually use.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PointState {
    Value,
    ExplicitZero,
    NotCharted,
}

impl PointState {
    fn charted(self) -> bool {
        matches!(self, Self::Value | Self::ExplicitZero)
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Value => "value",
            Self::ExplicitZero => "explicit_zero",
            Self::NotCharted => "not_charted",
        }
    }
}

#[derive(Clone, Debug)]
struct ParsedPoint {
    index: usize,
    t_clin: Value,
    t_arr: Value,
    state: PointState,
}

#[derive(Clone, Debug)]
struct Resolution {
    /// Non-superseded events (including explicit not-charted markers), one per
    /// clinical timestamp, ordered by t_clin/t_arr/committed index.
    effective_event_indices: Vec<usize>,
    /// Subset of effective_event_indices that carries an actual numeric value.
    effective_value_indices: Vec<usize>,
    /// target committed index -> correction committed index.
    superseded_by: BTreeMap<usize, usize>,
    /// correction committed indices whose supersedes reference did not resolve.
    unresolved_supersedes: Vec<usize>,
}

fn time_rank(v: &Value) -> u8 {
    if v.is_number() {
        0
    } else if v.is_string() {
        1
    } else if v.is_boolean() {
        2
    } else if v.is_null() {
        3
    } else {
        4
    }
}

/// Deterministic total order for the timestamp representations used by the
/// corpus. Numbers compare numerically in integer milli (never as floats);
/// strings compare lexicographically (correct for HH:MM and ISO-8601-shaped
/// zero-padded values); mixed types have a fixed type rank. This is an ordering
/// helper only — it does not reinterpret clinical units.
fn time_cmp(a: &Value, b: &Value) -> Ordering {
    let rank = time_rank(a).cmp(&time_rank(b));
    if rank != Ordering::Equal {
        return rank;
    }
    if a.is_number() && b.is_number() {
        return milli_of(a).cmp(&milli_of(b));
    }
    if let (Some(sa), Some(sb)) = (a.as_str(), b.as_str()) {
        return sa.cmp(sb);
    }
    canon(a).cmp(&canon(b))
}

/// Point identity used by string supersedes references: the canonical sha256
/// of the committed point object with any point_sha256 field removed. The hash
/// is always derived, never trusted from the point itself; a writer may store
/// the derived value as point_sha256 for convenience, and a mismatch is simply
/// not a valid reference target.
pub fn point_sha256(point: &Value) -> String {
    let mut stripped = point.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("point_sha256");
    }
    canon_sha256(&stripped)
}

fn parse_point_state(point: &Value) -> PointState {
    let numeric = point.get("v").filter(|v| v.is_number());
    let nonzero_numeric = numeric.map(|v| milli_of(v) != 0).unwrap_or(false);
    match point.get("state").and_then(Value::as_str) {
        Some("not_charted") | Some("missing") | Some("gap") | Some("uncharted") => {
            PointState::NotCharted
        }
        Some("explicit_zero") | Some("zero") | Some("charted_zero")
        | Some("explicitly_charted_zero") => {
            // A contradictory explicit_zero carrying a nonzero v is treated as
            // unreliable/missing rather than silently choosing one clinical
            // meaning over the other. Valid explicit zeros may omit v (the
            // value is exactly 0) or carry v: 0.
            if nonzero_numeric {
                PointState::NotCharted
            } else {
                PointState::ExplicitZero
            }
        }
        Some("value") | Some("measured") => {
            if numeric.is_some() {
                PointState::Value
            } else {
                PointState::NotCharted
            }
        }
        // Unknown/absent state degrades conservatively: numeric v means a
        // charted value (legacy semantics); anything else is a gap, never 0.
        _ => {
            if numeric.is_some() {
                PointState::Value
            } else {
                PointState::NotCharted
            }
        }
    }
}

fn parse_point(point: &Value, index: usize) -> ParsedPoint {
    let legacy_t = point.get("t");
    let t_clin = point
        .get("t_clin")
        .or(legacy_t)
        .or_else(|| point.get("t_arr"))
        .cloned()
        .unwrap_or(Value::Null);
    let t_arr = point
        .get("t_arr")
        .or(legacy_t)
        .or_else(|| point.get("t_clin"))
        .cloned()
        .unwrap_or(Value::Null);
    ParsedPoint {
        index,
        t_clin,
        t_arr,
        state: parse_point_state(point),
    }
}

fn parse_points(points: &[Value]) -> Vec<ParsedPoint> {
    points
        .iter()
        .enumerate()
        .map(|(i, p)| parse_point(p, i))
        .collect()
}

fn visible_at_arrival(point: &ParsedPoint, as_of_arr: Option<&Value>) -> bool {
    let Some(cutoff) = as_of_arr else {
        return true;
    };
    // A point with no timestamp information at all is malformed but legacy-
    // compatible: treating it as visible preserves the old tape instead of
    // silently erasing evidence.
    if point.t_arr.is_null() {
        return true;
    }
    time_cmp(&point.t_arr, cutoff) != Ordering::Greater
}

fn correction_target_index(points: &[Value], supersedes: &Value) -> Option<usize> {
    if let Some(index) = supersedes.as_u64() {
        return usize::try_from(index).ok().filter(|i| *i < points.len());
    }
    if let Some(hash) = supersedes.as_str() {
        return points.iter().position(|p| point_sha256(p) == hash);
    }
    None
}

fn resolve_points(points: &[Value], as_of_arr: Option<&Value>) -> Resolution {
    let parsed = parse_points(points);
    let mut superseded_by = BTreeMap::new();
    let mut unresolved_supersedes = Vec::new();

    for pp in &parsed {
        if !visible_at_arrival(pp, as_of_arr) {
            continue;
        }
        let Some(supersedes) = points[pp.index].get("supersedes") else {
            continue;
        };
        match correction_target_index(points, supersedes) {
            Some(target) if target != pp.index => {
                superseded_by.insert(target, pp.index);
            }
            _ => unresolved_supersedes.push(pp.index),
        }
    }

    let mut order: Vec<usize> = parsed
        .iter()
        .filter(|pp| visible_at_arrival(pp, as_of_arr))
        .filter(|pp| !superseded_by.contains_key(&pp.index))
        .map(|pp| pp.index)
        .collect();
    order.sort_by(|a, b| {
        let pa = &parsed[*a];
        let pb = &parsed[*b];
        time_cmp(&pa.t_clin, &pb.t_clin)
            .then_with(|| time_cmp(&pa.t_arr, &pb.t_arr))
            .then_with(|| a.cmp(b))
    });

    // Effective resolution is one event per clinical timestamp. If duplicate
    // non-superseded events exist at the same t_clin, the later arrival (then
    // later committed index) is the effective one. Earlier duplicates remain in
    // the committed tape; they are just not the effective value.
    let mut effective_event_indices: Vec<usize> = Vec::new();
    for idx in order {
        if let Some(last) = effective_event_indices.last_mut() {
            if time_cmp(&parsed[*last].t_clin, &parsed[idx].t_clin) == Ordering::Equal {
                *last = idx;
                continue;
            }
        }
        effective_event_indices.push(idx);
    }
    let effective_value_indices = effective_event_indices
        .iter()
        .copied()
        .filter(|idx| parsed[*idx].state.charted())
        .collect();

    Resolution {
        effective_event_indices,
        effective_value_indices,
        superseded_by,
        unresolved_supersedes,
    }
}

/// Committed events visible at an arrival-time cutoff, in as-committed order.
/// This is the historical tape before effective-value resolution.
pub fn committed_points_as_of(points: &[Value], as_of_arr: &Value) -> Vec<Value> {
    parse_points(points)
        .into_iter()
        .filter(|pp| visible_at_arrival(pp, Some(as_of_arr)))
        .map(|pp| points[pp.index].clone())
        .collect()
}

/// Effective non-superseded charted value indices for the complete tape,
/// ordered by clinical time. Superseded originals and not-charted markers are
/// excluded; both remain in the committed `points` array.
pub fn effective_indices(points: &[Value]) -> Vec<usize> {
    resolve_points(points, None).effective_value_indices
}

/// Effective charted value indices as reconstructable at an arrival time.
/// Corrections that had not arrived by the cutoff do not supersede yet, so the
/// original wrong value remains visible in the reconstructed tape.
pub fn effective_indices_as_of(points: &[Value], as_of_arr: &Value) -> Vec<usize> {
    resolve_points(points, Some(as_of_arr)).effective_value_indices
}

fn effective_point_json(point: &Value) -> Value {
    let mut out = point.clone();
    if parse_point_state(point) == PointState::ExplicitZero {
        if let Some(obj) = out.as_object_mut() {
            let missing_numeric_v = obj.get("v").map(|v| !v.is_number()).unwrap_or(true);
            if missing_numeric_v {
                obj.insert("v".to_string(), json!(0));
            }
        }
    }
    out
}

/// Effective charted point objects for the complete tape, ordered by clinical
/// time. An explicit zero that omitted `v` is materialized as `v: 0` in this
/// derived view. Use `points` itself when as-committed/arrival order is required.
pub fn effective_points(points: &[Value]) -> Vec<Value> {
    effective_indices(points)
        .into_iter()
        .map(|i| effective_point_json(&points[i]))
        .collect()
}

/// Effective charted point objects visible at an arrival-time cutoff.
pub fn effective_points_as_of(points: &[Value], as_of_arr: &Value) -> Vec<Value> {
    effective_indices_as_of(points, as_of_arr)
        .into_iter()
        .map(|i| effective_point_json(&points[i]))
        .collect()
}

/// Effective non-superseded events including explicit not-charted markers.
/// Consumers that need gap positions must use this rather than `effective_points`.
pub fn effective_event_points(points: &[Value]) -> Vec<Value> {
    resolve_points(points, None)
        .effective_event_indices
        .into_iter()
        .map(|i| effective_point_json(&points[i]))
        .collect()
}

/// Effective events including gap markers, reconstructed at an arrival cutoff.
pub fn effective_event_points_as_of(points: &[Value], as_of_arr: &Value) -> Vec<Value> {
    resolve_points(points, Some(as_of_arr))
        .effective_event_indices
        .into_iter()
        .map(|i| effective_point_json(&points[i]))
        .collect()
}

fn effective_value_json(point: &Value) -> Option<Value> {
    match parse_point_state(point) {
        PointState::Value => point.get("v").filter(|v| v.is_number()).cloned(),
        PointState::ExplicitZero => Some(
            point
                .get("v")
                .filter(|v| v.is_number())
                .cloned()
                .unwrap_or_else(|| json!(0)),
        ),
        PointState::NotCharted => None,
    }
}

fn effective_value_at_impl(
    points: &[Value],
    t_clin: &Value,
    as_of_arr: Option<&Value>,
    carry_forward: bool,
) -> Option<Value> {
    let resolution = resolve_points(points, as_of_arr);
    let parsed = parse_points(points);
    let mut found = None;
    for idx in resolution.effective_value_indices {
        let cmp = time_cmp(&parsed[idx].t_clin, t_clin);
        if cmp == Ordering::Equal {
            found = effective_value_json(&points[idx]);
        } else if carry_forward && cmp == Ordering::Less {
            found = effective_value_json(&points[idx]);
        } else if cmp == Ordering::Greater {
            break;
        }
    }
    found
}

/// Exact-time effective value lookup on the complete tape.
pub fn effective_value_at(points: &[Value], t_clin: &Value) -> Option<Value> {
    effective_value_at_impl(points, t_clin, None, false)
}

/// Exact-time effective value lookup as reconstructable at an arrival cutoff.
pub fn effective_value_at_as_of(
    points: &[Value],
    t_clin: &Value,
    as_of_arr: &Value,
) -> Option<Value> {
    effective_value_at_impl(points, t_clin, Some(as_of_arr), false)
}

/// Last effective value at or before a clinical time. This is the carry-forward
/// trajectory view; exact gaps remain visible in `effective_event_points` and
/// are never filled with zero.
pub fn effective_value_at_or_before(points: &[Value], t_clin: &Value) -> Option<Value> {
    effective_value_at_impl(points, t_clin, None, true)
}

/// Carry-forward effective value as reconstructable at an arrival cutoff.
pub fn effective_value_at_or_before_as_of(
    points: &[Value],
    t_clin: &Value,
    as_of_arr: &Value,
) -> Option<Value> {
    effective_value_at_impl(points, t_clin, Some(as_of_arr), true)
}

// ----- case-input tape extraction -----------------------------------------
//
// Canonical legacy input remains the wide `stream` row shape. Two additive
// input forms are recognized:
//   * a cell may itself be a point object, e.g.
//     {"hour": 4, "urine_ml": {"v": 0, "state": "explicit_zero",
//                              "t_arr": "16:32"}}
//   * case.series / case.chart_series may contain per-signal point arrays in
//     the same shape as Memory A. A series entry overrides the stream-derived
//     series for that signal; unspecified signals still come from `stream`.
// This keeps every legacy demo fixture byte-compatible while allowing true
// independent chart tapes with corrections and dual clocks.

const RESERVED_STREAM_KEYS: &[&str] = &[
    "hour",
    "t",
    "t_clin",
    "t_arr",
    "arrival",
    "arrival_time",
    "kind",
    "event",
    "schema",
    "meta",
    "correction",
    "corrections",
];

fn get_any<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|key| value.get(*key))
}

fn stream_signal_keys(stream: &[Value]) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for row in stream {
        if let Some(obj) = row.as_object() {
            for key in obj.keys() {
                if !RESERVED_STREAM_KEYS.contains(&key.as_str()) {
                    keys.insert(key.clone());
                }
            }
        }
    }
    keys
}

fn row_is_correction(row: &Value) -> bool {
    row.as_object()
        .map(|obj| {
            obj.values().any(|cell| {
                cell.as_object()
                    .map(|point| point.contains_key("supersedes"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

fn stream_point_for_cell(row: &Value, key: &str, correction_row: bool) -> Option<Value> {
    let obj = row.as_object()?;
    let clin = get_any(row, &["t_clin", "hour", "t"])
        .cloned()
        .unwrap_or(Value::Null);
    let arr_explicit = get_any(row, &["t_arr", "arrival_time", "arrival"]).cloned();

    if let Some(cell) = obj.get(key) {
        let mut point = if cell.is_object() {
            <Value as Clone>::clone(cell)
        } else {
            let mut base = Map::new();
            base.insert("t".to_string(), clin.clone());
            base.insert("v".to_string(), cell.clone());
            if let Some(arr) = &arr_explicit {
                base.insert("t_arr".to_string(), arr.clone());
            }
            Value::Object(base)
        };
        if let Some(point_obj) = point.as_object_mut() {
            let has_time = ["t", "t_clin", "t_arr"]
                .iter()
                .any(|name| point_obj.contains_key(*name));
            if !has_time {
                point_obj.insert("t".to_string(), clin.clone());
            }
            if let Some(arr) = &arr_explicit {
                if !point_obj.contains_key("t_arr") {
                    point_obj.insert("t_arr".to_string(), arr.clone());
                }
            }
            let missing_v = point_obj
                .get("v")
                .map(|v| v.is_null())
                .unwrap_or(true);
            if missing_v && !point_obj.contains_key("state") {
                point_obj.insert("state".to_string(), json!("not_charted"));
            }
        }
        Some(point)
    } else if correction_row {
        // A correction event for one signal is not evidence that every other
        // signal was uncharted at that instant. Do not manufacture gap markers
        // for unrelated series from a sparse correction row.
        None
    } else {
        let mut gap = Map::new();
        gap.insert("t".to_string(), clin);
        gap.insert("state".to_string(), json!("not_charted"));
        if let Some(arr) = arr_explicit {
            gap.insert("t_arr".to_string(), arr);
        }
        Some(Value::Object(gap))
    }
}

fn series_input_points(entry: &Value) -> Option<Vec<Value>> {
    let array = if entry.is_array() {
        entry.as_array()
    } else {
        entry.get("points").and_then(Value::as_array)
    }?;
    Some(
        array
            .iter()
            .filter(|point| point.is_object())
            .map(|point| {
                let mut out = <Value as Clone>::clone(point);
                if let Some(obj) = out.as_object_mut() {
                    let missing_v = obj.get("v").map(Value::is_null).unwrap_or(true);
                    if missing_v && !obj.contains_key("state") {
                        obj.insert("state".to_string(), json!("not_charted"));
                    }
                }
                out
            })
            .collect(),
    )
}

fn case_tapes(case: &Value) -> BTreeMap<String, Vec<Value>> {
    let mut tapes: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    if let Some(stream) = case.get("stream").and_then(Value::as_array) {
        let keys = stream_signal_keys(stream);
        for key in keys {
            let mut points = Vec::new();
            for row in stream {
                let correction_row = row_is_correction(row);
                if let Some(point) = stream_point_for_cell(row, &key, correction_row) {
                    points.push(point);
                }
            }
            tapes.insert(key, points);
        }
    }

    // chart_series first, then series, so `series` wins if both are present.
    for field in ["chart_series", "series"] {
        if let Some(series_obj) = case.get(field).and_then(Value::as_object) {
            for (key, entry) in series_obj {
                if let Some(points) = series_input_points(entry) {
                    tapes.insert(key.clone(), points);
                }
            }
        }
    }
    tapes
}

fn effective_value_entries(points: &[Value]) -> Vec<(Value, Value)> {
    let resolution = resolve_points(points, None);
    let parsed = parse_points(points);
    resolution
        .effective_value_indices
        .into_iter()
        .filter_map(|idx| {
            effective_value_json(&points[idx])
                .map(|value| (parsed[idx].t_clin.clone(), value))
        })
        .collect()
}

/// Wide-row compatibility view of the effective clinical tape. Rows are keyed
/// by `hour` = t_clin and contain only charted non-superseded values. Gaps are
/// omitted rather than serialized as zero.
pub fn effective_stream(case: &Value) -> Vec<Value> {
    let tapes = case_tapes(case);
    let mut times: Vec<Value> = Vec::new();
    for points in tapes.values() {
        for (t_clin, _) in effective_value_entries(points) {
            if !times.iter().any(|t| time_cmp(t, &t_clin) == Ordering::Equal) {
                times.push(t_clin);
            }
        }
    }
    times.sort_by(time_cmp);

    let mut rows = Vec::new();
    for time in times {
        let mut row = Map::new();
        row.insert("hour".to_string(), time.clone());
        for (key, points) in &tapes {
            for (t_clin, value) in effective_value_entries(points) {
                if time_cmp(&t_clin, &time) == Ordering::Equal {
                    row.insert(key.clone(), value);
                    break;
                }
            }
        }
        if row.len() > 1 {
            rows.push(Value::Object(row));
        }
    }
    rows
}

/// Clone `case` with `stream` replaced by the effective compatibility rows.
/// Original committed input remains available to Memory A and hashing callers;
/// this view exists for legacy consumers that only understand wide scalar rows.
pub fn case_with_effective_stream(case: &Value) -> Value {
    let mut out = case.clone();
    if let Some(obj) = out.as_object_mut() {
        obj.insert("stream".to_string(), json!(effective_stream(case)));
    }
    out
}

fn charted_value_milli(point: &Value) -> Option<i64> {
    match parse_point_state(point) {
        PointState::Value => point
            .get("v")
            .filter(|v| v.is_number())
            .map(|v| milli_of(v)),
        PointState::ExplicitZero => Some(
            point
                .get("v")
                .filter(|v| v.is_number())
                .map(|v| milli_of(v))
                .unwrap_or(0),
        ),
        PointState::NotCharted => None,
    }
}

fn series_values_milli(points: &[Value], as_of_arr: Option<&Value>) -> Vec<i64> {
    resolve_points(points, as_of_arr)
        .effective_value_indices
        .into_iter()
        .filter_map(|idx| charted_value_milli(&points[idx]))
        .collect()
}

fn first_value_milli(points: &[Value], as_of_arr: Option<&Value>) -> Option<i64> {
    series_values_milli(points, as_of_arr).first().copied()
}

fn last_value_milli(points: &[Value], as_of_arr: Option<&Value>) -> Option<i64> {
    series_values_milli(points, as_of_arr).last().copied()
}

/// Trailing contiguous decline count over the effective timeline.
///
/// Gap design choice (clinical-safety conservative): a not-charted event is a
/// censoring boundary. It is never numeric zero, never evidence of recovery,
/// and never a reverse/reset of direction. However, there is no *consecutive*
/// measurement pair across the gap, so the count used by oliguria stops at the
/// boundary. Only charted pairs after the most recent gap can extend the
/// trailing consecutive count. If the latest event is not charted, there is no
/// evaluable latest urine value at all and the rule cannot fire.
fn trailing_declines_with_gaps(
    points: &[Value],
    as_of_arr: Option<&Value>,
) -> (usize, Option<i64>, Vec<i64>) {
    let resolution = resolve_points(points, as_of_arr);
    let parsed = parse_points(points);
    let timeline: Vec<(PointState, Option<i64>)> = resolution
        .effective_event_indices
        .iter()
        .map(|idx| {
            let state = parsed[*idx].state;
            (state, charted_value_milli(&points[*idx]))
        })
        .collect();
    let values: Vec<i64> = timeline.iter().filter_map(|(_, v)| *v).collect();
    let Some((last_state, last_value)) = timeline.last().copied() else {
        return (0, None, values);
    };
    if !last_state.charted() || last_value.is_none() {
        return (0, None, values);
    }

    let mut declines = 0usize;
    for i in (1..timeline.len()).rev() {
        match (timeline[i].1, timeline[i - 1].1) {
            (Some(current), Some(previous)) if current < previous => declines += 1,
            (Some(_), Some(_)) => break,
            // Missing on either side breaks measurable consecutiveness. It is
            // deliberately not interpreted as 0 or as an increase.
            _ => break,
        }
    }
    (declines, last_value, values)
}

fn evaluate_tapes_with(
    tapes: &BTreeMap<String, Vec<Value>>,
    weight: i64,
    baseline_cr: i64,
    rules: &Value,
    tape_width: usize,
    as_of_arr: Option<&Value>,
) -> Vec<(&'static str, &'static str, String)> {
    let mut alerts = Vec::new();
    if tape_width < 2 {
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

    // r_potassium: severe >= k_min IMMEDIATE; >= kt_min or rise >= rise_min (with floor) URGENT
    if let Some(k_points) = tapes.get("k") {
        if let (Some(k0), Some(k1)) = (
            first_value_milli(k_points, as_of_arr),
            last_value_milli(k_points, as_of_arr),
        ) {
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
        }
    }

    // r_oliguria: >= N consecutive declines AND latest < rate mL/kg/h -> URGENT
    if tape_width >= 3 {
        if let Some(urine_points) = tapes.get("urine_ml") {
            let (declines, latest_opt, urine_values) =
                trailing_declines_with_gaps(urine_points, as_of_arr);
            let rate = rv("oliguria_trend", "ml_per_kg_h_milli");
            if let Some(latest) = latest_opt {
                // latest < rate/1000 * weight/1000  <=>  latest*1000 < rate*weight  (exact)
                if declines as i64 >= rv("oliguria_trend", "min_consecutive_declines")
                    && latest * 1000 < rate * weight
                {
                    // rate*weight is the exact threshold in micro-mL/h (1e-6 mL/h).
                    let threshold_micro = rate * weight;
                    let series: Vec<String> = urine_values.iter().map(|v| fmt_milli(*v)).collect();
                    alerts.push(("URGENT", "oliguria_trend", format!(
                        "Urine output falling {declines} consecutive hours ({} mL/h); latest {} mL/h is below {} mL/kg/h ({} mL/h at {} kg). Trajectory consistent with evolving AKI — creatinine lags; review perfusion, nephrotoxins, fluid balance now.",
                        series.join(" -> "), fmt_milli(latest), fmt_milli(rate),
                        fmt_decimal(threshold_micro, 6), fmt_milli(weight))));
                }
            }
        }
    }

    // r_fluid_overload: cumulative >= cum_min AND gain > 0 AND spo2 drop >= drop_min
    if let (Some(balance_points), Some(spo2_points)) = (
        tapes.get("fluid_balance_cum_ml"),
        tapes.get("spo2"),
    ) {
        if let (Some(bal0), Some(bal1), Some(spo0), Some(spo1)) = (
            first_value_milli(balance_points, as_of_arr),
            last_value_milli(balance_points, as_of_arr),
            first_value_milli(spo2_points, as_of_arr),
            last_value_milli(spo2_points, as_of_arr),
        ) {
            let gain = bal1 - bal0;
            let spo2_drop = spo0 - spo1;
            if bal1 >= rv("fluid_overload", "cum_min_ml") * 1000
                && gain > 0
                && spo2_drop >= rv("fluid_overload", "spo2_drop_min") * 1000
            {
                alerts.push(("URGENT", "fluid_overload", format!(
                    "Cumulative balance +{} mL (+{} mL over the stream) with SpO2 falling {} -> {}%. Overload warning, not a reflex fluid challenge — review fluid status and de-escalation.",
                    fmt_milli(bal1), fmt_milli(gain), fmt_milli(spo0), fmt_milli(spo1))));
            }
        }
    }

    // r_creatinine: latest >= ratio x baseline -> REVIEW
    // cr/1000 >= (ratio/1000)*(base/1000)  <=>  cr*1000 >= ratio*base  (exact)
    if let Some(cr_points) = tapes.get("creatinine") {
        if let Some(latest_cr) = last_value_milli(cr_points, as_of_arr) {
            let ratio = rv("cr_trend", "baseline_ratio_milli");
            if latest_cr * 1000 >= ratio * baseline_cr {
                alerts.push(("REVIEW", "cr_trend", format!(
                    "Creatinine {} mg/dL vs baseline {} (>={}x). Documented for the next round with the trend packaged.",
                    fmt_milli(latest_cr), fmt_milli(baseline_cr), fmt_milli(ratio))));
            }
        }
    }

    let order = |p: &str| match p {
        "IMMEDIATE" => 0,
        "URGENT" => 1,
        _ => 2,
    };
    alerts.sort_by_key(|(p, _, _)| order(p));
    alerts
}

fn case_tape_width(case: &Value, tapes: &BTreeMap<String, Vec<Value>>) -> usize {
    let series_width = tapes.values().map(|points| points.len()).max().unwrap_or(0);
    if let Some(stream) = case.get("stream").and_then(Value::as_array) {
        stream.len().max(series_width)
    } else {
        series_width
    }
}

/// The alert ladder — same rules as the ICU demo (single source of truth).
/// `rules` is the nested thresholds object (see default_rules); missing
/// fields fall back to the defaults. All arithmetic is integer milli. Rules
/// consume the effective clinical tape: latest non-superseded charted values,
/// with missingness excluded rather than coerced to zero.
pub fn evaluate_with(case: &Value, rules: &Value) -> Vec<(&'static str, &'static str, String)> {
    let tapes = case_tapes(case);
    let width = case_tape_width(case, &tapes);
    evaluate_tapes_with(
        &tapes,
        milli_of(&case["weight_kg"]),
        milli_of(&case["baseline_creatinine"]),
        rules,
        width,
        None,
    )
}

/// Historical re-evaluation using only points whose t_arr is at or before the
/// cutoff. Corrections that arrived later do not alter this reconstruction;
/// they remain in the committed tape for the present-day effective view.
pub fn evaluate_at_arrival_with(
    case: &Value,
    rules: &Value,
    as_of_arr: &Value,
) -> Vec<(&'static str, &'static str, String)> {
    // Keep the original committed arrays intact: integer supersedes references
    // are series-local committed indices, and filtering the tape before
    // resolution would shift those indices. `resolve_points` applies the
    // arrival cutoff without reindexing the evidence.
    let tapes = case_tapes(case);
    let width = tapes
        .values()
        .map(|points| {
            parse_points(points)
                .iter()
                .filter(|point| visible_at_arrival(point, Some(as_of_arr)))
                .count()
        })
        .max()
        .unwrap_or(0);
    evaluate_tapes_with(
        &tapes,
        milli_of(&case["weight_kg"]),
        milli_of(&case["baseline_creatinine"]),
        rules,
        width,
        Some(as_of_arr),
    )
}

/// Historical re-evaluation with the default (t-v001) thresholds.
pub fn evaluate_at_arrival(case: &Value, as_of_arr: &Value) -> Vec<(&'static str, &'static str, String)> {
    evaluate_at_arrival_with(case, &default_rules(), as_of_arr)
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

/// Deviation features reconstructed using only evidence arrived by `as_of_arr`.
pub fn deviation_features_at_arrival_with(
    case: &Value,
    rules: &Value,
    as_of_arr: &Value,
) -> Vec<Value> {
    evaluate_at_arrival_with(case, rules, as_of_arr)
        .into_iter()
        .map(|(priority, rule, reason)| {
            json!({"feature": rule, "detail": reason, "severity_hint": priority})
        })
        .collect()
}

/// Deviation features at an arrival cutoff with default (t-v001) thresholds.
pub fn deviation_features_at_arrival(case: &Value, as_of_arr: &Value) -> Vec<Value> {
    deviation_features_at_arrival_with(case, &default_rules(), as_of_arr)
}

fn first_effective_value_json(points: &[Value]) -> Value {
    resolve_points(points, None)
        .effective_value_indices
        .first()
        .and_then(|idx| effective_value_json(&points[*idx]))
        .unwrap_or(Value::Null)
}

fn consecutive_direction_with_gaps(points: &[Value]) -> i64 {
    let resolution = resolve_points(points, None);
    let timeline: Vec<Option<i64>> = resolution
        .effective_event_indices
        .iter()
        .map(|idx| charted_value_milli(&points[*idx]))
        .collect();
    let mut direction: i64 = 0;
    for i in (1..timeline.len()).rev() {
        match (timeline[i], timeline[i - 1]) {
            (Some(current), Some(previous)) if current > previous => {
                direction = if direction >= 0 { direction + 1 } else { 1 };
            }
            (Some(current), Some(previous)) if current < previous => {
                direction = if direction <= 0 { direction - 1 } else { -1 };
            }
            // Equality OR a censoring gap terminates the contiguous direction
            // run. The gap contributes no opposite sign and is never a zero.
            _ => break,
        }
    }
    direction
}

fn tape_has_extended_semantics(points: &[Value]) -> bool {
    const EXTENDED_KEYS: &[&str] = &["t_clin", "t_arr", "state", "supersedes", "point_sha256"];
    points.iter().any(|point| {
        let Some(obj) = point.as_object() else {
            return false;
        };
        EXTENDED_KEYS.iter().any(|key| obj.contains_key(*key))
            || obj.get("v").map(Value::is_null).unwrap_or(true)
    })
}

fn resolution_json(points: &[Value]) -> Value {
    let Resolution {
        effective_event_indices,
        effective_value_indices,
        superseded_by: resolved_supersedes,
        unresolved_supersedes,
    } = resolve_points(points, None);
    let mut superseded_by = Map::new();
    for (target, correction) in resolved_supersedes {
        superseded_by.insert(target.to_string(), json!(correction));
    }
    json!({
        "points_order": "as_committed",
        "effective_order": "clinical_time_then_arrival_then_committed_index",
        "effective_indices": effective_value_indices,
        "effective_event_indices": effective_event_indices,
        "point_hashes": points.iter().map(|point| point_sha256(point)).collect::<Vec<_>>(),
        "not_charted_indices": parse_points(points)
            .iter()
            .filter(|point| point.state == PointState::NotCharted)
            .map(|point| point.index)
            .collect::<Vec<_>>(),
        "explicit_zero_indices": parse_points(points)
            .iter()
            .filter(|point| point.state == PointState::ExplicitZero)
            .map(|point| point.index)
            .collect::<Vec<_>>(),
        "superseded_by": superseded_by,
        "unresolved_supersedes": unresolved_supersedes,
        "missingness": "not_charted is censored evidence, never numeric zero",
        "time_defaults": "missing t_clin/t_arr fall back to t, then to each other",
    })
}

pub fn build_patient_memory(case: &Value) -> Value {
    let tapes = case_tapes(case);
    let keys: Vec<String> = tapes.keys().cloned().collect();

    let mut series = Map::new();
    let mut baselines = Map::new();
    let mut variability = Map::new();
    let mut series_hashes = Map::new();

    for key in &keys {
        let points = tapes[key.as_str()].clone();
        let mut series_entry = json!({"points": points.clone(), "unit": unit_of(key)});
        // Resolution metadata is additive and is emitted only when the input
        // actually uses the extended point schema (or contains missingness).
        // Pure legacy {"t","v"} tapes therefore retain the exact v1 memory
        // bytes they produced before this upgrade.
        if tape_has_extended_semantics(&points) {
            series_entry["resolution"] = resolution_json(&points);
        }
        series.insert(key.clone(), series_entry);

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
                    "value": first_effective_value_json(&points),
                }),
            );
        }

        let vals: Vec<f64> = resolve_points(&points, None)
            .effective_value_indices
            .into_iter()
            .filter_map(|idx| effective_value_json(&points[idx]))
            .map(|v| num(&v))
            .collect();
        let n = vals.len();
        let delta_last = if n > 1 {
            vals[n - 1] - vals[n - 2]
        } else {
            0.0
        };
        let delta_window = if n > 1 { vals[n - 1] - vals[0] } else { 0.0 };
        let slope = if n > 1 {
            round6(delta_window / (n - 1) as f64)
        } else {
            0.0
        };
        let direction = consecutive_direction_with_gaps(&points);
        let sigma = pstdev(&vals);
        let mean = if n > 0 {
            vals.iter().sum::<f64>() / n as f64
        } else {
            0.0
        };
        let z = if n > 0 && sigma > 0.0 {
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
        // The series hash commits the as-committed point tape, including both
        // originals and corrections. Resolution metadata is deterministic and
        // therefore not mixed into the leaf.
        series_hashes.insert(key.clone(), json!(canon_sha256(&Value::Array(points))));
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

fn memory_series_points<'a>(pmem: &'a Value, signal: &str) -> Option<&'a [Value]> {
    pmem["series"][signal]["points"]
        .as_array()
        .map(|points| points.as_slice())
}

/// Committed compact values in tape order, including superseded values and
/// treating non-numeric/null as zero exactly like the legacy accessor did.
/// New consumers should prefer `get_series` or `get_effective_series_points`.
pub fn get_committed_series(pmem: &Value, signal: &str) -> Vec<f64> {
    memory_series_points(pmem, signal)
        .map(|pts| pts.iter().map(|p| num(&p["v"])).collect())
        .unwrap_or_default()
}

/// Effective compact values in clinical-time order: superseded points and
/// not-charted gaps are omitted, never converted to zero. For a pure legacy
/// tape this is byte-for-byte the same vector as the old `get_series`.
pub fn get_series(pmem: &Value, signal: &str) -> Vec<f64> {
    memory_series_points(pmem, signal)
        .map(|pts| {
            effective_points(pts)
                .iter()
                .filter_map(|point| effective_value_json(point))
                .map(|v| num(&v))
                .collect()
        })
        .unwrap_or_default()
}

/// Structured effective events in clinical-time order, including explicit
/// not-charted markers. Each entry carries its committed index plus logical
/// t_clin/t_arr/state so pack consumers do not need to know the fallback
/// rules. This is a derived view; the committed tape remains `series.points`.
pub fn get_effective_series_points(pmem: &Value, signal: &str) -> Vec<Value> {
    let Some(points) = memory_series_points(pmem, signal) else {
        return Vec::new();
    };
    let resolution = resolve_points(points, None);
    let parsed = parse_points(points);
    resolution
        .effective_event_indices
        .into_iter()
        .map(|idx| {
            let mut out = Map::new();
            out.insert("committed_index".to_string(), json!(idx));
            out.insert("t_clin".to_string(), parsed[idx].t_clin.clone());
            out.insert("t_arr".to_string(), parsed[idx].t_arr.clone());
            out.insert("state".to_string(), json!(parsed[idx].state.as_str()));
            if let Some(value) = effective_value_json(&points[idx]) {
                out.insert("v".to_string(), value);
            }
            if let Some(supersedes) = points[idx].get("supersedes") {
                out.insert(
                    "supersedes".to_string(),
                    <Value as Clone>::clone(supersedes),
                );
            }
            Value::Object(out)
        })
        .collect()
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
        // Case-hash equality is not sufficient across the point-schema upgrade:
        // an old cache entry can commit the same input bytes while lacking the
        // correction/missingness resolution metadata. Require resolution on
        // every series whose input tape uses extended semantics. Pure legacy
        // tapes remain cache-compatible because their upgraded bytes are the same.
        let resolution_current = case_tapes(case).iter().all(|(key, points)| {
            !tape_has_extended_semantics(points)
                || cached["series"][key.as_str()].get("resolution").is_some()
        });
        if cached["case_sha256"] == json!(case_hash) && resolution_current {
            return Ok(cached);
        }
    }
    let mem = build_patient_memory(case);
    std::fs::write(&path, serde_json::to_string_pretty(&mem)?)?;
    Ok(mem)
}

#[cfg(test)]
mod tests {
    use super::{
        build_patient_memory, committed_points_as_of, default_rules, effective_indices,
        effective_indices_as_of, effective_points, effective_points_as_of, effective_value_at,
        effective_value_at_as_of, evaluate, evaluate_at_arrival, evaluate_with, get_series,
        point_sha256,
    };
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

    #[test]
    fn legacy_points_parse_unchanged_and_stay_byte_compact() {
        let points = vec![json!({"t": 0, "v": 4.2}), json!({"t": 1, "v": 4.8})];
        assert_eq!(effective_indices(&points), vec![0, 1]);
        assert_eq!(effective_value_at(&points, &json!(0)), Some(json!(4.2)));
        assert_eq!(
            effective_value_at_as_of(&points, &json!(1), &json!(1)),
            Some(json!(4.8))
        );

        let c = case(
            "legacy-memory",
            70.0,
            1.0,
            vec![
                point(0, 4.2, 60.0, 1.0, 98.0, 200.0),
                point(1, 4.2, 55.0, 1.0, 98.0, 250.0),
            ],
        );
        let mem = build_patient_memory(&c);
        assert_eq!(
            mem["series"]["urine_ml"]["points"][0],
            json!({"t": 0, "v": 60.0})
        );
        assert!(mem["series"]["urine_ml"].get("resolution").is_none());
        assert_eq!(get_series(&mem, "urine_ml"), vec![60.0, 55.0]);
    }

    #[test]
    fn dual_timestamps_use_clinical_time_for_values_and_arrival_for_reconstruction() {
        let points = vec![json!({"t_clin": "14:00", "t_arr": "16:32", "v": 5.1})];
        assert_eq!(
            effective_value_at(&points, &json!("14:00")),
            Some(json!(5.1))
        );
        // At 15:00 the measurement existed clinically but had not arrived, so
        // the verification-time reconstruction must not know it.
        assert_eq!(
            effective_value_at_as_of(&points, &json!("14:00"), &json!("15:00")),
            None
        );
        assert_eq!(
            effective_value_at_as_of(&points, &json!("14:00"), &json!("16:32")),
            Some(json!(5.1))
        );
        assert!(committed_points_as_of(&points, &json!("15:00")).is_empty());
        assert_eq!(
            committed_points_as_of(&points, &json!("16:32")).len(),
            1
        );
    }

    #[test]
    fn correction_supersedes_by_index_and_hash_without_erasing_committed_original() {
        let original = json!({"t_clin": 0, "t_arr": 10, "v": 50});
        let original_hash = point_sha256(&original);
        let by_index = vec![
            original.clone(),
            json!({"t_clin": 0, "t_arr": 11, "v": 35, "supersedes": 0}),
        ];
        assert_eq!(by_index.len(), 2, "committed tape retains original + correction");
        assert_eq!(effective_indices(&by_index), vec![1]);
        assert_eq!(effective_points(&by_index)[0]["v"], json!(35));

        let by_hash = vec![
            original,
            json!({"t_clin": 0, "t_arr": 11, "v": 35, "supersedes": original_hash}),
        ];
        assert_eq!(effective_indices(&by_hash), vec![1]);
        assert_eq!(effective_points(&by_hash)[0]["v"], json!(35));
    }

    #[test]
    fn as_of_reconstruction_keeps_pre_correction_value_until_correction_arrives() {
        let points = vec![
            json!({"t_clin": 0, "t_arr": 10, "v": 50}),
            json!({"t_clin": 0, "t_arr": 12, "v": 35, "supersedes": 0}),
        ];
        let before = effective_points_as_of(&points, &json!(11));
        assert_eq!(before.len(), 1);
        assert_eq!(before[0]["v"], json!(50), "original wrong value was what the system saw");
        let after = effective_points_as_of(&points, &json!(12));
        assert_eq!(after.len(), 1);
        assert_eq!(after[0]["v"], json!(35));
        assert_eq!(committed_points_as_of(&points, &json!(12)).len(), 2);
    }

    #[test]
    fn as_of_resolution_never_reindexes_supersedes_references() {
        // Index 0 has not arrived at the cutoff. Resolution must still interpret
        // `supersedes: 1` against the original committed tape, not against the
        // shifted positions of the arrival-filtered subset.
        let points = vec![
            json!({"t_clin": 99, "t_arr": 99, "v": 4.0}),
            json!({"t_clin": 0, "t_arr": 12, "v": 6.2}),
            json!({"t_clin": 0, "t_arr": 11, "v": 4.2, "supersedes": 1}),
        ];
        assert_eq!(effective_indices_as_of(&points, &json!(12)), vec![2]);
        assert_eq!(
            effective_points_as_of(&points, &json!(12))[0]["v"],
            json!(4.2)
        );
    }

    #[test]
    fn correction_changes_present_evaluation_but_not_arrival_time_history() {
        let c = json!({
            "case_id": "corrected-k",
            "scenario": "test",
            "narrative": "n",
            "weight_kg": 70,
            "baseline_creatinine": 1,
            "series": {
                "k": [
                    {"t_clin": 0, "t_arr": 0, "v": 4.0},
                    {"t_clin": 1, "t_arr": 1, "v": 6.2},
                    {"t_clin": 1, "t_arr": 2, "v": 4.2, "supersedes": 1},
                ],
                "urine_ml": [
                    {"t_clin": 0, "t_arr": 0, "v": 60},
                    {"t_clin": 1, "t_arr": 1, "v": 60},
                ]
            }
        });
        assert!(evaluate_at_arrival(&c, &json!(1))
            .iter()
            .any(|(_, rule, _)| *rule == "k_severe"));
        assert!(!evaluate_at_arrival(&c, &json!(2))
            .iter()
            .any(|(_, rule, _)| *rule == "k_severe"));
        assert!(!evaluate(&c).iter().any(|(_, rule, _)| *rule == "k_severe"));

        let mem = build_patient_memory(&c);
        assert_eq!(mem["series"]["k"]["points"].as_array().unwrap().len(), 3);
        assert_eq!(
            mem["series"]["k"]["resolution"]["effective_indices"],
            json!([0, 2])
        );
        assert_eq!(
            mem["series"]["k"]["resolution"]["superseded_by"]["1"],
            json!(2)
        );
    }

    fn urine_case(id: &str, urine_values: Vec<Value>) -> Value {
        let mut rows = Vec::new();
        for (i, urine) in urine_values.into_iter().enumerate() {
            rows.push(json!({
                "hour": i,
                "k": 4.0,
                "urine_ml": urine,
                "creatinine": 1.0,
                "spo2": 98.0,
                "fluid_balance_cum_ml": 100.0,
                "map": 70,
                "rr": 14,
            }));
        }
        case(id, 70.0, 1.0, rows)
    }

    #[test]
    fn missingness_is_not_zero_and_breaks_consecutive_declines() {
        let omitted_zero = vec![json!({"t": 0, "state": "explicit_zero"})];
        assert_eq!(effective_points(&omitted_zero)[0]["v"], json!(0));

        let missing_latest = urine_case(
            "missing-latest",
            vec![json!(50.0), json!(40.0), json!(30.0), Value::Null],
        );
        assert!(!evaluate(&missing_latest)
            .iter()
            .any(|(_, rule, _)| *rule == "oliguria_trend"));
        let mem = build_patient_memory(&missing_latest);
        assert_eq!(
            mem["series"]["urine_ml"]["points"][3]["state"],
            json!("not_charted")
        );
        assert!(mem["series"]["urine_ml"].get("resolution").is_some());

        // A real charted zero is the opposite clinical fact: it is numeric,
        // evaluable evidence and may be the final step of an oliguric decline.
        let explicit_zero_latest = urine_case(
            "explicit-zero-latest",
            vec![
                json!(50.0),
                json!(40.0),
                json!(30.0),
                json!({"v": 0, "state": "explicit_zero"}),
            ],
        );
        assert!(evaluate(&explicit_zero_latest)
            .iter()
            .any(|(_, rule, _)| *rule == "oliguria_trend"));

        // Conservative chain rule documented in trailing_declines_with_gaps:
        // the gap is censored, not a reversal, but there is no consecutive pair
        // across it. Here only one post-gap decline exists, so the three-decline
        // rule cannot fire even though the effective values continue downward.
        let gap_breaks = urine_case(
            "gap-breaks-chain",
            vec![
                json!(50.0),
                json!(40.0),
                Value::Null,
                json!(30.0),
                json!(20.0),
            ],
        );
        assert!(!evaluate(&gap_breaks)
            .iter()
            .any(|(_, rule, _)| *rule == "oliguria_trend"));
    }
}

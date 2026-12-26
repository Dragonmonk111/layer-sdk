#![allow(dead_code)]
//! Feed-liveness watchdog: committed heartbeats, per-series freshness
//! verdicts, and system-alert transition events.
//!
//! AMLA's clinical alert ladder is intentionally silent for a stable patient.
//! That silence is only meaningful while the measurement feeds are alive. This
//! module makes feed blindness itself committed evidence: heartbeats continue
//! on a fixed cadence independent of clinical activity, and every freshness
//! state transition is a deterministic, replayable system event.
//!
//! All evaluation logic is pure: timestamps and last-event observations go in,
//! canonical JSON values come out. Wall-clock time is used only by the explicit
//! event-creation helper [`make_heartbeat`]. Durations are integer nanoseconds.

use crate::canon::canon_sha256;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const HEARTBEAT_SCHEMA: &str = "alexandria.heartbeat.v1";
pub const LIVENESS_ALERT_SCHEMA: &str = "alexandria.liveness-alert.v1";
pub const LIVENESS_RULES_SCHEMA: &str = "alexandria.liveness-rules.v1";
pub const LIVENESS_RULES_VERSION: &str = "lf-v001";

pub const NS_PER_SECOND: u64 = 1_000_000_000;
pub const NS_PER_MINUTE: u64 = 60 * NS_PER_SECOND;
pub const NS_PER_HOUR: u64 = 60 * NS_PER_MINUTE;

pub const DEFAULT_HEARTBEAT_CADENCE_NS: u64 = NS_PER_MINUTE;
pub const VITALS_EXPECTED_CADENCE_NS: u64 = 5 * NS_PER_MINUTE;
pub const VITALS_STALE_AFTER_NS: u64 = VITALS_EXPECTED_CADENCE_NS;
pub const VITALS_BLIND_AFTER_NS: u64 = 3 * VITALS_EXPECTED_CADENCE_NS;
pub const HOURLY_CHARTED_BLIND_AFTER_NS: u64 = 75 * NS_PER_MINUTE;
pub const POTASSIUM_CADENCE_NS: u64 = 6 * NS_PER_HOUR;
pub const CREATININE_CADENCE_NS: u64 = 24 * NS_PER_HOUR;

/// Versioned lf-v001 freshness defaults. Cadences and thresholds are integer
/// nanoseconds. A class is:
///
/// * `fresh` while `age_ns <= stale_after_ns` — normal missingness between
///   measurements;
/// * `stale` while `stale_after_ns < age_ns < blind_after_ns` — silence past
///   the stated charting cadence, but not yet proof of a dead feed;
/// * `blind` when `age_ns >= blind_after_ns` — the system can no longer know
///   whether the patient is stable.
///
/// The vitals default is a five-minute monitoring cadence with blindness at
/// exactly 3x that cadence. Urine output and cumulative fluid balance use the
/// hourly charting cadence with the requested 75-minute blindness threshold.
/// Lab classes are evaluated against their stated lab-run cadences rather than
/// the vitals multiplier: q6h potassium is blind after two missed runs (12h),
/// and daily creatinine after two missed runs (48h). Deployments with different
/// order sets should version a new rules object rather than editing in place.
pub fn default_liveness_rules() -> Value {
    json!({
        "schema": LIVENESS_RULES_SCHEMA,
        "version_id": LIVENESS_RULES_VERSION,
        "heartbeat_cadence_ns": DEFAULT_HEARTBEAT_CADENCE_NS,
        "classes": {
            "urine_ml": {
                "kind": "hourly_charted",
                "expected_cadence_ns": NS_PER_HOUR,
                "stale_after_ns": NS_PER_HOUR,
                "blind_after_ns": HOURLY_CHARTED_BLIND_AFTER_NS,
            },
            "fluid_balance_cum_ml": {
                "kind": "hourly_charted",
                "expected_cadence_ns": NS_PER_HOUR,
                "stale_after_ns": NS_PER_HOUR,
                "blind_after_ns": HOURLY_CHARTED_BLIND_AFTER_NS,
            },
            "map": {
                "kind": "vitals",
                "expected_cadence_ns": VITALS_EXPECTED_CADENCE_NS,
                "stale_after_ns": VITALS_STALE_AFTER_NS,
                "blind_after_ns": VITALS_BLIND_AFTER_NS,
            },
            "spo2": {
                "kind": "vitals",
                "expected_cadence_ns": VITALS_EXPECTED_CADENCE_NS,
                "stale_after_ns": VITALS_STALE_AFTER_NS,
                "blind_after_ns": VITALS_BLIND_AFTER_NS,
            },
            "rr": {
                "kind": "vitals",
                "expected_cadence_ns": VITALS_EXPECTED_CADENCE_NS,
                "stale_after_ns": VITALS_STALE_AFTER_NS,
                "blind_after_ns": VITALS_BLIND_AFTER_NS,
            },
            "k": {
                "kind": "lab",
                "expected_cadence_ns": POTASSIUM_CADENCE_NS,
                "stale_after_ns": POTASSIUM_CADENCE_NS,
                "blind_after_ns": 2 * POTASSIUM_CADENCE_NS,
            },
            "creatinine": {
                "kind": "lab",
                "expected_cadence_ns": CREATININE_CADENCE_NS,
                "stale_after_ns": CREATININE_CADENCE_NS,
                "blind_after_ns": 2 * CREATININE_CADENCE_NS,
            },
        },
        "default_class": {
            "kind": "unspecified",
            "expected_cadence_ns": NS_PER_HOUR,
            "stale_after_ns": NS_PER_HOUR,
            "blind_after_ns": 2 * NS_PER_HOUR,
        },
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClassPolicy {
    pub expected_cadence_ns: u64,
    pub stale_after_ns: u64,
    pub blind_after_ns: u64,
}

fn value_as_u64(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_i64()
            .and_then(|x| if x >= 0 { Some(x as u64) } else { None })
    })
}

fn u64_field(v: &Value, field: &str) -> Option<u64> {
    v.get(field).and_then(value_as_u64)
}

fn class_config<'a>(rules: &'a Value, data_class: &str) -> Option<&'a Value> {
    rules.get("classes")?.as_object()?.get(data_class)
}

/// Resolve one class policy. Missing fields fall back first to the lf-v001
/// policy for the same class, then to the generic default class. If a caller
/// supplies an inconsistent blind threshold below the stale threshold, blind is
/// clamped upward so the state ordering remains deterministic.
pub fn policy_for_class(data_class: &str, rules: &Value) -> ClassPolicy {
    let defaults = default_liveness_rules();
    let custom = class_config(rules, data_class);
    let default_specific = class_config(&defaults, data_class);
    let default_generic = defaults.get("default_class");
    let pick = |field: &str| -> u64 {
        custom
            .and_then(|v| u64_field(v, field))
            .or_else(|| default_specific.and_then(|v| u64_field(v, field)))
            .or_else(|| default_generic.and_then(|v| u64_field(v, field)))
            .unwrap_or(0)
    };
    let expected_cadence_ns = pick("expected_cadence_ns");
    let stale_after_ns = pick("stale_after_ns");
    let blind_after_ns = pick("blind_after_ns").max(stale_after_ns);
    ClassPolicy {
        expected_cadence_ns,
        stale_after_ns,
        blind_after_ns,
    }
}

/// The active configured classes. A custom rules object's `classes` map is the
/// complete active set; the lf-v001 map is used only when no custom classes are
/// present. Inputs can still add explicitly named classes, which then use the
/// generic fallback policy unless configured.
pub fn configured_data_classes(rules: &Value) -> Vec<String> {
    if let Some(classes) = rules
        .get("classes")
        .and_then(Value::as_object)
        .filter(|classes| !classes.is_empty())
    {
        return classes.keys().cloned().collect();
    }
    default_liveness_rules()["classes"]
        .as_object()
        .map(|classes| classes.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn liveness_rules_version(rules: &Value) -> String {
    rules
        .get("version_id")
        .and_then(Value::as_str)
        .unwrap_or(LIVENESS_RULES_VERSION)
        .to_string()
}

pub fn heartbeat_cadence_ns(rules: &Value) -> u64 {
    u64_field(rules, "heartbeat_cadence_ns")
        .or_else(|| u64_field(&default_liveness_rules(), "heartbeat_cadence_ns"))
        .unwrap_or(DEFAULT_HEARTBEAT_CADENCE_NS)
}

fn state_for_age(age_ns: u64, policy: &ClassPolicy) -> (&'static str, &'static str) {
    if age_ns >= policy.blind_after_ns {
        ("blind", "silence_past_blind_threshold")
    } else if age_ns > policy.stale_after_ns {
        ("stale", "past_charting_cadence")
    } else {
        ("fresh", "between_measurements")
    }
}

/// Pure single-class freshness verdict. `last_event_ts_ns = None` means the
/// class has never been observed in the committed tape; because no evidence of
/// feed life exists, that is `blind` with null silence duration rather than a
/// fourth clinical-looking state.
pub fn freshness_verdict(
    data_class: &str,
    last_event_ts_ns: Option<u64>,
    eval_ts_ns: u64,
    rules: &Value,
) -> Value {
    let policy = policy_for_class(data_class, rules);
    let (state, missingness, silence_duration_ns) = match last_event_ts_ns {
        Some(ts) => {
            // Future timestamps are treated as age zero. A committed tape should
            // not contain them, but saturating subtraction keeps replay total.
            let age = eval_ts_ns.saturating_sub(ts);
            let (state, missingness) = state_for_age(age, &policy);
            (state, missingness, Some(age))
        }
        None => ("blind", "never_seen", None),
    };
    json!({
        "data_class": data_class,
        "state": state,
        "missingness": missingness,
        "last_event_ts_ns": last_event_ts_ns,
        "silence_duration_ns": silence_duration_ns,
        "expected_cadence_ns": policy.expected_cadence_ns,
        "stale_after_ns": policy.stale_after_ns,
        "blind_after_ns": policy.blind_after_ns,
        "rules_version": liveness_rules_version(rules),
    })
}

/// Evaluate all configured classes plus any explicitly observed classes. The
/// returned vector is sorted by data-class name, so canonical bytes are stable.
pub fn evaluate_freshness(
    last_event_ts_ns: &BTreeMap<String, u64>,
    eval_ts_ns: u64,
    rules: &Value,
) -> Vec<Value> {
    let mut classes: BTreeSet<String> = configured_data_classes(rules).into_iter().collect();
    classes.extend(last_event_ts_ns.keys().cloned());
    classes
        .into_iter()
        .map(|class| {
            freshness_verdict(
                &class,
                last_event_ts_ns.get(&class).copied(),
                eval_ts_ns,
                rules,
            )
        })
        .collect()
}

/// Commit timestamp of a tape event. Envelope `ts_ns` wins; bare payload events
/// may carry their own `ts_ns`. Non-integer or absent timestamps make the event
/// unusable for liveness extraction.
pub fn event_commit_ts_ns(event: &Value) -> Option<u64> {
    u64_field(event, "ts_ns").or_else(|| {
        event
            .get("payload")
            .and_then(|payload| u64_field(payload, "ts_ns"))
    })
}

fn scan_object_classes(
    obj: &Map<String, Value>,
    known_classes: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    for class in known_classes {
        if obj.get(class).map(|v| !v.is_null()).unwrap_or(false) {
            out.insert(class.clone());
        }
    }
}

fn scan_measurement_container(
    value: &Value,
    known_classes: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(obj) => scan_object_classes(obj, known_classes, out),
        Value::Array(items) => {
            for item in items {
                if let Value::Object(obj) = item {
                    scan_object_classes(obj, known_classes, out);
                }
            }
        }
        _ => {}
    }
}

/// Extract per-class last commit timestamps from a committed event tape.
///
/// The deployment-independent extractor recognizes explicit class metadata
/// (`data_class`, `series`, or `signal`; plural arrays are also accepted) and
/// measurement-bearing objects named `values`, `measurements`, `observations`,
/// or `series`. Heartbeats and liveness alerts are deliberately ignored so the
/// watchdog can never keep a clinical feed alive by observing itself.
///
/// When several commits mention a class, the maximum commit timestamp wins.
/// This makes extraction insensitive to tape ordering while remaining exact for
/// the canonical ordered tape.
pub fn last_event_times_from_tape(tape: &[Value], rules: &Value) -> BTreeMap<String, u64> {
    last_event_times_from_tape_until(tape, u64::MAX, rules)
}

/// Cutoff variant used by deterministic replay: only events committed at or
/// before `upper_ts_ns` are visible.
pub fn last_event_times_from_tape_until(
    tape: &[Value],
    upper_ts_ns: u64,
    rules: &Value,
) -> BTreeMap<String, u64> {
    let known_classes: BTreeSet<String> = configured_data_classes(rules).into_iter().collect();
    let mut latest = BTreeMap::new();
    for event in tape {
        let Some(ts_ns) = event_commit_ts_ns(event) else {
            continue;
        };
        if ts_ns > upper_ts_ns {
            continue;
        }
        let payload = event
            .get("payload")
            .filter(|payload| payload.is_object())
            .unwrap_or(event);
        let schema = payload.get("schema").and_then(Value::as_str).unwrap_or("");
        if schema == HEARTBEAT_SCHEMA || schema == LIVENESS_ALERT_SCHEMA {
            continue;
        }

        let mut mentioned = BTreeSet::new();
        if let Some(etype) = event.get("type").and_then(Value::as_str) {
            if known_classes.contains(etype) {
                mentioned.insert(etype.to_string());
            }
        }
        for key in ["data_class", "series", "signal"] {
            // payload-carried metadata first, then the same keys at envelope
            // level — adapters differ in where they annotate, and a class
            // signal at either level is a real observation of the feed
            for source in [payload, event] {
                if let Some(class) = source.get(key).and_then(Value::as_str) {
                    if !class.is_empty() {
                        mentioned.insert(class.to_string());
                    }
                }
            }
        }
        for key in ["data_classes", "series_keys", "signals"] {
            for source in [payload, event] {
                if let Some(classes) = source.get(key).and_then(Value::as_array) {
                    for class in classes.iter().filter_map(Value::as_str) {
                        if !class.is_empty() {
                            mentioned.insert(class.to_string());
                        }
                    }
                }
            }
        }
        if let Some(obj) = payload.as_object() {
            scan_object_classes(obj, &known_classes, &mut mentioned);
        }
        for key in ["values", "measurements", "observations", "series"] {
            if let Some(container) = payload.get(key) {
                scan_measurement_container(container, &known_classes, &mut mentioned);
            }
        }

        for class in mentioned {
            latest
                .entry(class)
                .and_modify(|old: &mut u64| *old = (*old).max(ts_ns))
                .or_insert(ts_ns);
        }
    }
    latest
}

/// One-shot tape evaluation helper: extract last commit times, then evaluate
/// at `eval_ts_ns`. Pure and deterministic.
pub fn evaluate_tape_freshness(
    tape: &[Value],
    eval_ts_ns: u64,
    rules: &Value,
) -> Vec<Value> {
    let last = last_event_times_from_tape_until(tape, eval_ts_ns, rules);
    evaluate_freshness(&last, eval_ts_ns, rules)
}

fn class_lists(verdicts: &[Value]) -> (Vec<Value>, Vec<Value>) {
    let mut stale = Vec::new();
    let mut blind = Vec::new();
    for verdict in verdicts {
        let class = verdict["data_class"].clone();
        match verdict["state"].as_str().unwrap_or("") {
            "stale" => stale.push(class),
            "blind" => blind.push(class),
            _ => {}
        }
    }
    (stale, blind)
}

/// Deterministic heartbeat constructor with explicit sequence and timestamp.
/// `sequence` is operator/chain state, not wall-clock data; it lets downstream
/// auditors detect missing heartbeats as well as dead clinical feeds.
///
/// Schema alexandria.heartbeat.v1:
/// schema, heartbeat_id, sequence, ts_ns, rules_version, heartbeat_cadence_ns,
/// feed_stats, stale_classes, blind_classes, heartbeat_sha256. The final hash
/// is `canon_sha256` of the object before `heartbeat_sha256` is inserted — the
/// same hash-before-commit pattern used by packs and response records.
pub fn make_heartbeat_at(
    sequence: u64,
    last_event_ts_ns: &BTreeMap<String, u64>,
    ts_ns: u64,
    rules: &Value,
) -> Value {
    let verdicts = evaluate_freshness(last_event_ts_ns, ts_ns, rules);
    let mut feed_stats = Map::new();
    for verdict in &verdicts {
        let class = verdict["data_class"].as_str().unwrap_or("").to_string();
        feed_stats.insert(
            class,
            json!({
                "last_event_age_ns": verdict["silence_duration_ns"],
                "last_event_ts_ns": verdict["last_event_ts_ns"],
                "state": verdict["state"],
                "missingness": verdict["missingness"],
            }),
        );
    }
    let (stale_classes, blind_classes) = class_lists(&verdicts);
    let mut heartbeat = json!({
        "schema": HEARTBEAT_SCHEMA,
        "heartbeat_id": format!("hb-{sequence:020}"),
        "sequence": sequence,
        "ts_ns": ts_ns,
        "rules_version": liveness_rules_version(rules),
        "heartbeat_cadence_ns": heartbeat_cadence_ns(rules),
        "feed_stats": feed_stats,
        "stale_classes": stale_classes,
        "blind_classes": blind_classes,
    });
    heartbeat["heartbeat_sha256"] = json!(canon_sha256(&heartbeat));
    heartbeat
}

/// Wall-clock heartbeat creation helper. All freshness logic remains in the
/// deterministic `_at` variant; this function only samples time at creation.
pub fn make_heartbeat(
    sequence: u64,
    last_event_ts_ns: &BTreeMap<String, u64>,
    rules: &Value,
) -> Value {
    let ts_ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64;
    make_heartbeat_at(sequence, last_event_ts_ns, ts_ns, rules)
}

/// Verify a heartbeat's committed hash after stripping only the hash member.
pub fn verify_heartbeat(heartbeat: &Value) -> bool {
    let Some(expected) = heartbeat.get("heartbeat_sha256").and_then(Value::as_str) else {
        return false;
    };
    let mut stripped = heartbeat.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("heartbeat_sha256");
    }
    canon_sha256(&stripped) == expected
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LivenessStep {
    pub verdicts: Vec<Value>,
    pub alerts: Vec<Value>,
}

/// Deterministic freshness state machine. The only durable state is the latest
/// freshness state per class; replaying the same evaluation sequence from an
/// empty monitor produces byte-identical transition events.
pub struct LivenessMonitor {
    rules: Value,
    states: BTreeMap<String, String>,
}

impl LivenessMonitor {
    pub fn new(rules: Value) -> Self {
        Self {
            rules,
            states: BTreeMap::new(),
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(default_liveness_rules())
    }

    pub fn state_snapshot(&self) -> Value {
        let states: Map<String, Value> = self
            .states
            .iter()
            .map(|(class, state)| (class.clone(), json!(state)))
            .collect();
        json!({
            "rules_version": liveness_rules_version(&self.rules),
            "states": states,
        })
    }

    /// Evaluate one fixed-cadence tick. `eval_ts_ns` is input data, never read
    /// from the wall clock, so callers can replay historical ticks exactly.
    pub fn evaluate_at(
        &mut self,
        last_event_ts_ns: &BTreeMap<String, u64>,
        eval_ts_ns: u64,
    ) -> LivenessStep {
        let verdicts = evaluate_freshness(last_event_ts_ns, eval_ts_ns, &self.rules);
        let mut alerts = Vec::new();
        for verdict in &verdicts {
            let data_class = verdict["data_class"].as_str().unwrap_or("").to_string();
            let new_state = verdict["state"].as_str().unwrap_or("").to_string();
            let previous = self
                .states
                .get(&data_class)
                .cloned()
                .unwrap_or_else(|| "unestablished".to_string());
            let changed = previous != new_state;
            let startup_fresh = previous == "unestablished" && new_state == "fresh";
            if changed && !startup_fresh {
                alerts.push(transition_event(
                    verdict,
                    &previous,
                    eval_ts_ns,
                    liveness_rules_version(&self.rules),
                ));
            }
            self.states.insert(data_class, new_state);
        }
        LivenessStep { verdicts, alerts }
    }
}

/// Construct one alexandria.liveness-alert.v1 transition event. Duration and
/// threshold fields carry integer nanoseconds in their names, matching the
/// crate's explicit-unit convention. `alert_id` is inserted last as the
/// canonical hash of the alert without that member.
fn transition_event(
    verdict: &Value,
    from_state: &str,
    ts_ns: u64,
    rules_version: String,
) -> Value {
    let actual_state = verdict["state"].as_str().unwrap_or("");
    let to_state = if actual_state == "fresh" {
        "recovered"
    } else {
        actual_state
    };
    let severity = match actual_state {
        "blind" => "SYSTEM_CRITICAL",
        "stale" => "SYSTEM_WARNING",
        _ => "SYSTEM_RECOVERY",
    };
    let threshold_ns = match actual_state {
        "blind" => verdict["blind_after_ns"].clone(),
        "stale" => verdict["stale_after_ns"].clone(),
        _ => Value::Null,
    };
    let mut alert = json!({
        "schema": LIVENESS_ALERT_SCHEMA,
        "data_class": verdict["data_class"],
        "transition": format!("{from_state}->{to_state}"),
        "from_state": from_state,
        "to_state": to_state,
        "last_event_ts_ns": verdict["last_event_ts_ns"],
        "silence_duration_ns": verdict["silence_duration_ns"],
        "threshold_ns": threshold_ns,
        "severity": severity,
        "missingness": verdict["missingness"],
        "rules_version": rules_version,
        "ts_ns": ts_ns,
    });
    alert["alert_id"] = json!(canon_sha256(&alert));
    alert
}

/// Verify a liveness transition event's deterministic identifier. `alert_id`
/// is the canonical hash of the alert with `alert_id` itself stripped.
pub fn verify_liveness_alert(alert: &Value) -> bool {
    let Some(expected) = alert.get("alert_id").and_then(Value::as_str) else {
        return false;
    };
    let mut stripped = alert.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("alert_id");
    }
    canon_sha256(&stripped) == expected
}

/// Replay an explicit sequence of evaluations from an empty monitor. This is a
/// pure fold despite the internal mutable monitor: same input sequence yields
/// the same output bytes every time.
pub fn replay_evaluations(
    evaluations: &[(u64, BTreeMap<String, u64>)],
    rules: &Value,
) -> Vec<Value> {
    let mut monitor = LivenessMonitor::new(rules.clone());
    let mut alerts = Vec::new();
    for (eval_ts_ns, last_event_ts_ns) in evaluations {
        alerts.extend(monitor.evaluate_at(last_event_ts_ns, *eval_ts_ns).alerts);
    }
    alerts
}

/// Replay a committed tape at explicit evaluation times. At each tick only
/// tape events committed at or before that tick are visible; heartbeat and
/// liveness-alert events do not count as clinical-feed evidence.
pub fn replay_tape(tape: &[Value], eval_times_ns: &[u64], rules: &Value) -> Vec<Value> {
    let mut monitor = LivenessMonitor::new(rules.clone());
    let mut alerts = Vec::new();
    for eval_ts_ns in eval_times_ns {
        let last = last_event_times_from_tape_until(tape, *eval_ts_ns, rules);
        alerts.extend(monitor.evaluate_at(&last, *eval_ts_ns).alerts);
    }
    alerts
}

#[cfg(test)]
mod tests {
    use super::{
        default_liveness_rules, evaluate_freshness, make_heartbeat_at, replay_tape,
        verify_heartbeat, verify_liveness_alert, LivenessMonitor, HEARTBEAT_SCHEMA,
        LIVENESS_ALERT_SCHEMA, NS_PER_HOUR, NS_PER_MINUTE,
    };
    use crate::canon::canon;
    use serde_json::{json, Map, Value};
    use std::collections::BTreeMap;

    const T0: u64 = 1_000_000_000_000;

    fn urine_only_rules() -> Value {
        json!({
            "schema": "alexandria.liveness-rules.v1",
            "version_id": "lf-test001",
            "heartbeat_cadence_ns": NS_PER_MINUTE,
            "classes": {
                "urine_ml": {
                    "kind": "hourly_charted",
                    "expected_cadence_ns": NS_PER_HOUR,
                    "stale_after_ns": NS_PER_HOUR,
                    "blind_after_ns": 75 * NS_PER_MINUTE,
                }
            }
        })
    }

    fn last_at(ts_ns: u64) -> BTreeMap<String, u64> {
        let mut last = BTreeMap::new();
        last.insert("urine_ml".to_string(), ts_ns);
        last
    }

    fn observation(ts_ns: u64, data_class: &str) -> Value {
        let mut values = Map::new();
        values.insert(data_class.to_string(), json!(1));
        json!({
            "type": "observation",
            "ts_ns": ts_ns,
            "payload": {
                "data_class": data_class,
                "values": values,
            }
        })
    }

    fn transitions(alerts: &[Value]) -> Vec<String> {
        alerts
            .iter()
            .map(|a| a["transition"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn heartbeat_schema_is_stable_and_hash_committed() {
        let rules = urine_only_rules();
        let ts = T0 + 30 * NS_PER_MINUTE;
        let heartbeat = make_heartbeat_at(42, &last_at(T0), ts, &rules);
        assert_eq!(heartbeat["schema"], json!(HEARTBEAT_SCHEMA));
        assert_eq!(heartbeat["heartbeat_id"], json!("hb-00000000000000000042"));
        assert_eq!(heartbeat["sequence"], json!(42));
        assert_eq!(heartbeat["ts_ns"], json!(ts));
        assert_eq!(heartbeat["heartbeat_cadence_ns"], json!(NS_PER_MINUTE));
        assert_eq!(heartbeat["rules_version"], json!("lf-test001"));
        assert_eq!(
            heartbeat["feed_stats"]["urine_ml"]["last_event_age_ns"],
            json!(30 * NS_PER_MINUTE)
        );
        assert_eq!(
            heartbeat["feed_stats"]["urine_ml"]["state"],
            json!("fresh")
        );
        let keys: Vec<&str> = heartbeat
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "blind_classes",
                "feed_stats",
                "heartbeat_cadence_ns",
                "heartbeat_id",
                "heartbeat_sha256",
                "rules_version",
                "schema",
                "sequence",
                "stale_classes",
                "ts_ns",
            ]
        );
        assert_eq!(
            heartbeat["heartbeat_sha256"].as_str().unwrap().len(),
            64,
            "committed hash must be sha256 hex"
        );
        assert!(verify_heartbeat(&heartbeat));

        let same = make_heartbeat_at(42, &last_at(T0), ts, &rules);
        assert_eq!(
            canon(&heartbeat),
            canon(&same),
            "same heartbeat inputs must produce identical bytes"
        );
        let later = make_heartbeat_at(43, &last_at(T0), ts + NS_PER_MINUTE, &rules);
        assert_ne!(heartbeat["heartbeat_sha256"], later["heartbeat_sha256"]);
    }

    #[test]
    fn fresh_stale_blind_and_recovery_transitions_are_events() {
        let rules = urine_only_rules();
        let mut monitor = LivenessMonitor::new(rules);
        let mut last = last_at(T0);

        let fresh = monitor.evaluate_at(&last, T0 + 30 * NS_PER_MINUTE);
        assert!(fresh.alerts.is_empty(), "startup fresh must not alert");
        assert_eq!(fresh.verdicts[0]["state"], json!("fresh"));

        let boundary = monitor.evaluate_at(&last, T0 + NS_PER_HOUR);
        assert!(boundary.alerts.is_empty(), "exactly at cadence is still fresh");
        assert_eq!(boundary.verdicts[0]["state"], json!("fresh"));

        let stale = monitor.evaluate_at(&last, T0 + NS_PER_HOUR + 1);
        assert_eq!(stale.verdicts[0]["state"], json!("stale"));
        assert_eq!(stale.alerts.len(), 1);
        assert_eq!(stale.alerts[0]["schema"], json!(LIVENESS_ALERT_SCHEMA));
        assert_eq!(stale.alerts[0]["transition"], json!("fresh->stale"));
        assert_eq!(stale.alerts[0]["severity"], json!("SYSTEM_WARNING"));
        assert_eq!(stale.alerts[0]["threshold_ns"], json!(NS_PER_HOUR));

        let blind = monitor.evaluate_at(&last, T0 + 75 * NS_PER_MINUTE);
        assert_eq!(blind.verdicts[0]["state"], json!("blind"));
        assert_eq!(blind.alerts.len(), 1);
        assert_eq!(blind.alerts[0]["transition"], json!("stale->blind"));
        assert_eq!(blind.alerts[0]["severity"], json!("SYSTEM_CRITICAL"));
        assert_eq!(
            blind.alerts[0]["threshold_ns"],
            json!(75 * NS_PER_MINUTE)
        );
        assert_eq!(
            blind.alerts[0]["silence_duration_ns"],
            json!(75 * NS_PER_MINUTE)
        );

        last.insert("urine_ml".to_string(), T0 + 76 * NS_PER_MINUTE);
        let recovered = monitor.evaluate_at(&last, T0 + 76 * NS_PER_MINUTE);
        assert_eq!(recovered.verdicts[0]["state"], json!("fresh"));
        assert_eq!(recovered.alerts.len(), 1);
        assert_eq!(
            recovered.alerts[0]["transition"],
            json!("blind->recovered")
        );
        assert_eq!(
            recovered.alerts[0]["severity"],
            json!("SYSTEM_RECOVERY")
        );
    }

    #[test]
    fn never_seen_feed_is_blind_not_mistaken_for_stable() {
        let rules = urine_only_rules();
        let mut monitor = LivenessMonitor::new(rules);
        let empty = BTreeMap::new();
        let step = monitor.evaluate_at(&empty, T0);
        assert_eq!(step.verdicts[0]["state"], json!("blind"));
        assert_eq!(step.verdicts[0]["missingness"], json!("never_seen"));
        assert!(step.verdicts[0]["last_event_ts_ns"].is_null());
        assert!(step.verdicts[0]["silence_duration_ns"].is_null());
        assert_eq!(step.alerts.len(), 1);
        assert_eq!(
            step.alerts[0]["transition"],
            json!("unestablished->blind")
        );
        assert_eq!(step.alerts[0]["severity"], json!("SYSTEM_CRITICAL"));
    }

    #[test]
    fn per_class_cadences_distinguish_normal_stale_and_blind_missingness() {
        let rules = default_liveness_rules();
        let mut last = BTreeMap::new();
        for class in ["urine_ml", "map", "k", "creatinine"] {
            last.insert(class.to_string(), T0);
        }
        let verdicts = evaluate_freshness(&last, T0 + 7 * NS_PER_HOUR, &rules);
        let state_of = |class: &str| {
            verdicts
                .iter()
                .find(|v| v["data_class"] == json!(class))
                .unwrap()["state"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(state_of("map"), "blind", "vitals are blind after 3x cadence");
        assert_eq!(state_of("urine_ml"), "blind", "urine is blind after 75 minutes");
        assert_eq!(state_of("k"), "stale", "q6h potassium is past one run but not yet blind");
        assert_eq!(state_of("creatinine"), "fresh", "daily creatinine is still within its stated cadence");
    }

    #[test]
    fn tape_replay_is_byte_deterministic_and_recovers() {
        let rules = urine_only_rules();
        let tape = vec![
            observation(T0, "urine_ml"),
            observation(T0 + 77 * NS_PER_MINUTE, "urine_ml"),
        ];
        let eval_times = [
            T0 + 30 * NS_PER_MINUTE,
            T0 + 61 * NS_PER_MINUTE,
            T0 + 76 * NS_PER_MINUTE,
            T0 + 80 * NS_PER_MINUTE,
        ];
        let first = replay_tape(&tape, &eval_times, &rules);
        let second = replay_tape(&tape, &eval_times, &rules);
        assert_eq!(
            canon(&json!(first)),
            canon(&json!(second)),
            "same tape plus same eval times must be byte-identical"
        );
        let alerts = replay_tape(&tape, &eval_times, &rules);
        assert_eq!(
            transitions(&alerts),
            vec!["fresh->stale", "stale->blind", "blind->recovered"]
        );
        for alert in &alerts {
            assert_eq!(alert["schema"], json!(LIVENESS_ALERT_SCHEMA));
            assert_eq!(alert["data_class"], json!("urine_ml"));
            assert_eq!(alert["alert_id"].as_str().unwrap().len(), 64);
            assert!(verify_liveness_alert(alert));
        }
    }

    #[test]
    fn heartbeat_stream_continues_while_feed_goes_blind() {
        let rules = urine_only_rules();
        let last = last_at(T0);
        let early = make_heartbeat_at(1, &last, T0 + 30 * NS_PER_MINUTE, &rules);
        let late = make_heartbeat_at(2, &last, T0 + 80 * NS_PER_MINUTE, &rules);
        assert!(early["blind_classes"].as_array().unwrap().is_empty());
        assert_eq!(early["feed_stats"]["urine_ml"]["state"], json!("fresh"));
        assert_eq!(late["blind_classes"], json!(["urine_ml"]));
        assert_eq!(late["feed_stats"]["urine_ml"]["state"], json!("blind"));
        assert_eq!(
            late["feed_stats"]["urine_ml"]["last_event_age_ns"],
            json!(80 * NS_PER_MINUTE)
        );
        assert!(verify_heartbeat(&early));
        assert!(verify_heartbeat(&late));
        assert_ne!(early["heartbeat_sha256"], late["heartbeat_sha256"]);
    }
}

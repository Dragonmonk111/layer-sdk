//! EHR ingest adapters -- feed-agnostic normalization into canonical events.
//!
//! Implements the adapter layer from the memory-ingest design: hospital data
//! arrives however the institution can provide it (HL7 v2 feeds, FHIR R4
//! resources, or structured CSV extracts) and is normalized here into the
//! canonical JSONL event stream the companions consume. Nothing is
//! interpreted at ingest time -- no clinical judgment, no filtering, no
//! cleaning beyond format normalization. A malformed record is rejected
//! loudly at the boundary, never silently interpreted.
//!
//! Canonical output schema (consumed by edcopilot):
//!   {"ts": <unix secs>, "type": "observation", "vitals": {"spo2": 96, ...}}
//!   {"ts": <unix secs>, "type": "order",        "key": "ecg"}
//!   {"ts": <unix secs>, "type": "intervention", "key": "iv_fluids"}
//!
//! Mapping configuration (JSON) binds source codes to canonical keys:
//!   {"maps": {
//!     "59408-5": {"kind": "vital", "key": "spo2"},
//!     "93000":   {"kind": "task",  "key": "ecg"},
//!     "K":       "potassium"            // shorthand = vital
//!   }}
//! Unknown codes are skipped with a warning count; --strict makes them fatal.

use serde_json::{json, Value};
use std::collections::BTreeMap;

// ------------------------------------------------------------ timestamps ---

// days-from-civil (Howard Hinnant's algorithm) -- date to unix days without
// a calendar dependency.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m as i64 + 9) % 12; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_to_unix(y: i64, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> Result<u64, String> {
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return Err(format!("invalid civil time {y}-{mo}-{d} {h}:{mi}:{s}"));
    }
    let days = days_from_civil(y, mo, d);
    let secs = days * 86400 + h as i64 * 3600 + mi as i64 * 60 + s as i64;
    if secs < 0 {
        return Err("timestamp before 1970".into());
    }
    Ok(secs as u64)
}

fn digits(s: &str, pos: usize, len: usize) -> Result<i64, String> {
    s.get(pos..pos + len)
        .and_then(|x| x.parse::<i64>().ok())
        .ok_or_else(|| format!("bad numeric field in timestamp '{s}'"))
}

/// HL7 v2 TS format: YYYYMMDDHHMMSS with optional +/-HHMM zone offset.
/// Partial precision (date only, or to the minute) is accepted; missing
/// fields zero-fill. Offset is applied so the result is true unix time.
pub fn parse_hl7_ts(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    if raw.len() < 8 {
        return Err(format!("HL7 timestamp too short: '{raw}'"));
    }
    let (body, offset_minutes) = match raw.find(['+', '-']) {
        Some(i) if i >= 8 => {
            let sign = if raw.as_bytes()[i] == b'-' { -1i64 } else { 1i64 };
            let zh = digits(raw, i + 1, 2)?;
            let zm = digits(raw, i + 3, 2).unwrap_or(0);
            (&raw[..i], sign * (zh * 60 + zm))
        }
        _ => (raw, 0),
    };
    if body.len() < 8 || !body[..8].chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("bad HL7 timestamp: '{raw}'"));
    }
    let y = digits(body, 0, 4)?;
    let mo = digits(body, 4, 2)? as u32;
    let d = digits(body, 6, 2)? as u32;
    let h = if body.len() >= 10 { digits(body, 8, 2)? as u32 } else { 0 };
    let mi = if body.len() >= 12 { digits(body, 10, 2)? as u32 } else { 0 };
    let s = if body.len() >= 14 { digits(body, 12, 2)? as u32 } else { 0 };
    let unix = civil_to_unix(y, mo, d, h, mi, s)?;
    Ok((unix as i64 - offset_minutes * 60) as u64)
}

/// ISO 8601 (FHIR effectiveDateTime): YYYY-MM-DD[T ]HH:MM:SS with optional
/// fractional seconds and Z or +/-HH:MM zone. Date-only accepted.
pub fn parse_iso8601(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    if raw.len() < 10 {
        // bare unix integer passthrough
        return raw
            .parse::<u64>()
            .map_err(|_| format!("bad timestamp: '{raw}'"));
    }
    let y = digits(raw, 0, 4)?;
    if raw.as_bytes().get(4) != Some(&b'-') {
        return raw
            .parse::<u64>()
            .map_err(|_| format!("bad ISO timestamp: '{raw}'"));
    }
    let mo = digits(raw, 5, 2)? as u32;
    let d = digits(raw, 8, 2)? as u32;
    if raw.len() < 16 {
        return civil_to_unix(y, mo, d, 0, 0, 0);
    }
    let h = digits(raw, 11, 2)? as u32;
    let mi = digits(raw, 14, 2)? as u32;
    let s = if raw.len() >= 19 && raw.as_bytes().get(16) == Some(&b':') {
        digits(raw, 17, 2)? as u32
    } else {
        0
    };
    let base = civil_to_unix(y, mo, d, h, mi, s)? as i64;
    if raw.ends_with('Z') || raw.ends_with('z') {
        return Ok(base as u64);
    }
    // zone offset, if present, starts at position 19 or later: +/-HH:MM or +/-HHMM
    if raw.len() > 19 {
        if let Some(zi) = raw[19..].find(['+', '-']) {
            let zstr = &raw[19 + zi..];
            let sign = if zstr.starts_with('-') { -1i64 } else { 1i64 };
            let zdigits: String = zstr[1..].chars().filter(|c| c.is_ascii_digit()).collect();
            if zdigits.len() >= 2 {
                let zh: i64 = zdigits[..2].parse().map_err(|_| "bad zone")?;
                let zm: i64 = if zdigits.len() >= 4 {
                    zdigits[2..4].parse().map_err(|_| "bad zone")?
                } else {
                    0
                };
                return Ok((base - sign * (zh * 3600 + zm * 60)) as u64);
            }
        }
    }
    Ok(base as u64)
}

// -------------------------------------------------------------- mapping ----

#[derive(Clone, Debug, PartialEq)]
pub enum MapKind {
    Vital,
    Task,
    Intervention,
}

#[derive(Clone, Debug)]
pub struct MapEntry {
    pub kind: MapKind,
    pub key: String,
}

pub struct CodeMap {
    pub entries: BTreeMap<String, MapEntry>,
}

impl CodeMap {
    pub fn from_json(v: &Value) -> Result<CodeMap, String> {
        let maps = v["maps"].as_object().ok_or("map file needs a 'maps' object")?;
        let mut entries = BTreeMap::new();
        for (code, spec) in maps {
            let entry = if let Some(short) = spec.as_str() {
                MapEntry { kind: MapKind::Vital, key: short.to_string() }
            } else {
                let kind = match spec["kind"].as_str().unwrap_or("") {
                    "vital" => MapKind::Vital,
                    "task" => MapKind::Task,
                    "intervention" => MapKind::Intervention,
                    other => return Err(format!("code {code}: unknown kind '{other}'")),
                };
                let key = spec["key"]
                    .as_str()
                    .ok_or_else(|| format!("code {code}: missing key"))?
                    .to_string();
                MapEntry { kind, key }
            };
            entries.insert(code.clone(), entry);
        }
        Ok(CodeMap { entries })
    }

    /// Built-in default: common LOINC panels plus generic local aliases for
    /// the ICU-AKI pilot data subset. Deployments override with --map.
    pub fn default_pilot() -> CodeMap {
        let mut entries = BTreeMap::new();
        let vitals = [
            ("8867-4", "hr"),
            ("8480-6", "sbp"),
            ("8462-4", "dbp"),
            ("59408-5", "spo2"),
            ("9279-1", "rr"),
            ("8310-5", "temp_c"),
            ("6299-2", "urea_tenths_mmol"),
            // local/shortcut aliases seen in real extracts
            ("HR", "hr"),
            ("SBP", "sbp"),
            ("DBP", "dbp"),
            ("SPO2", "spo2"),
            ("RR", "rr"),
            ("TEMP", "temp_c"),
            ("K", "potassium"),
            ("CR", "creatinine"),
            ("UO", "urine_output_ml_h"),
            ("FB", "fluid_balance_ml"),
        ];
        for (code, key) in vitals {
            entries.insert(
                code.to_string(),
                MapEntry { kind: MapKind::Vital, key: key.to_string() },
            );
        }
        let tasks = [
            ("93000", "ecg"),
            ("ECG", "ecg"),
            ("TROP", "troponin"),
            ("CXR", "cxr"),
        ];
        for (code, key) in tasks {
            entries.insert(
                code.to_string(),
                MapEntry { kind: MapKind::Task, key: key.to_string() },
            );
        }
        CodeMap { entries }
    }

    fn lookup(&self, code: &str) -> Option<&MapEntry> {
        self.entries.get(code)
    }
}

pub struct IngestStats {
    pub events: usize,
    pub skipped_unknown: usize,
    pub skipped_nonnumeric: usize,
}

fn emit(
    out: &mut BTreeMap<u64, Vec<Value>>,
    stats_events: &mut usize,
    ts: u64,
    entry: &MapEntry,
    value: Option<f64>,
) {
    let event = match entry.kind {
        MapKind::Vital => {
            let v = match value {
                Some(v) => v,
                None => return,
            };
            json!({"ts": ts, "type": "observation", "vitals": {entry.key.clone(): v}})
        }
        MapKind::Task => json!({"ts": ts, "type": "order", "key": entry.key}),
        MapKind::Intervention => {
            json!({"ts": ts, "type": "intervention", "key": entry.key})
        }
    };
    out.entry(ts).or_default().push(event);
    *stats_events += 1;
}

// ---------------------------------------------------------------- HL7v2 ----

/// Parse an HL7 v2.x message stream (one or more messages, segments split by
/// \r or \n). Only OBX segments produce events; everything else is ignored
/// except MSH-7 as the timestamp fallback. Malformed segments are fatal.
pub fn parse_hl7v2(
    text: &str,
    map: &CodeMap,
    strict: bool,
) -> Result<(Vec<Value>, IngestStats), String> {
    let mut by_ts: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut stats = IngestStats { events: 0, skipped_unknown: 0, skipped_nonnumeric: 0 };
    let mut msh_ts: Option<u64> = None;
    // normalize segment separators: HL7 uses \r; tolerate \n files too
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    for (segno, segment) in normalized.split('\r').enumerate() {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let fields: Vec<&str> = segment.split('|').collect();
        match fields[0] {
            "MSH" => {
                if fields.len() < 7 {
                    return Err(format!("segment {}: MSH too short", segno + 1));
                }
                // MSH-7 is index 6 when splitting the whole segment on '|'
                // because the encoding-chars field shifts positions by one
                // (MSH|^~\&|...): field 1 is the separator itself.
                let ts_raw = fields.get(6).copied().unwrap_or("");
                if !ts_raw.is_empty() {
                    msh_ts = Some(
                        parse_hl7_ts(ts_raw)
                            .map_err(|e| format!("segment {}: MSH-7: {e}", segno + 1))?,
                    );
                }
            }
            "OBX" => {
                if fields.len() < 6 {
                    return Err(format!("segment {}: OBX too short", segno + 1));
                }
                let code = fields[3].split('^').next().unwrap_or("").trim();
                if code.is_empty() {
                    return Err(format!("segment {}: OBX-3 empty observation id", segno + 1));
                }
                let value_raw = fields[5].trim();
                let ts_raw = fields.get(14).copied().unwrap_or("").trim();
                let ts = if !ts_raw.is_empty() {
                    parse_hl7_ts(ts_raw)
                        .map_err(|e| format!("segment {}: OBX-14: {e}", segno + 1))?
                } else {
                    msh_ts.ok_or_else(|| {
                        format!("segment {}: OBX has no timestamp and no MSH-7 fallback", segno + 1)
                    })?
                };
                let entry = match map.lookup(code) {
                    Some(e) => e,
                    None => {
                        if strict {
                            return Err(format!(
                                "segment {}: unmapped code '{code}' (strict mode)",
                                segno + 1
                            ));
                        }
                        stats.skipped_unknown += 1;
                        continue;
                    }
                };
                let value = if value_raw.is_empty() {
                    None
                } else {
                    match value_raw.parse::<f64>() {
                        Ok(v) => Some(v),
                        Err(_) => {
                            if matches!(entry.kind, MapKind::Vital) {
                                stats.skipped_nonnumeric += 1;
                                continue;
                            }
                            None
                        }
                    }
                };
                emit(&mut by_ts, &mut stats.events, ts, entry, value);
            }
            _ => {} // all other segments ignored by design: no interpretation
        }
    }
    Ok((flatten(by_ts), stats))
}

// ----------------------------------------------------------------- FHIR ----

/// Parse FHIR R4 JSON: a Bundle of Observations or a single Observation.
/// effectiveDateTime + valueQuantity.value + code.coding[0].code drive the
/// mapping. Resources that are not Observation/MedicationRequest are ignored.
pub fn parse_fhir(
    text: &str,
    map: &CodeMap,
    strict: bool,
) -> Result<(Vec<Value>, IngestStats), String> {
    let doc: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    let mut resources: Vec<&Value> = Vec::new();
    if doc["resourceType"].as_str() == Some("Bundle") {
        if let Some(entries) = doc["entry"].as_array() {
            for entry in entries {
                if let Some(res) = entry.get("resource") {
                    resources.push(res);
                }
            }
        }
    } else {
        resources.push(&doc);
    }
    let mut by_ts: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut stats = IngestStats { events: 0, skipped_unknown: 0, skipped_nonnumeric: 0 };
    for res in resources {
        let rtype = res["resourceType"].as_str().unwrap_or("");
        let (code, ts_raw, value) = match rtype {
            "Observation" => {
                let code = res["code"]["coding"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|c| c["code"].as_str())
                    .or_else(|| res["code"]["text"].as_str())
                    .unwrap_or("")
                    .to_string();
                let ts = res["effectiveDateTime"]
                    .as_str()
                    .or_else(|| res["issued"].as_str())
                    .unwrap_or("")
                    .to_string();
                let value = res["valueQuantity"]["value"].as_f64();
                (code, ts, value)
            }
            "MedicationRequest" | "MedicationAdministration" => {
                let code = res["medicationCodeableConcept"]["coding"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|c| c["code"].as_str())
                    .or_else(|| res["medicationCodeableConcept"]["text"].as_str())
                    .unwrap_or("")
                    .to_string();
                let ts = res["authoredOn"]
                    .as_str()
                    .or_else(|| res["effectiveDateTime"].as_str())
                    .unwrap_or("")
                    .to_string();
                (code, ts, None)
            }
            _ => continue, // not an event-bearing resource for this adapter
        };
        if code.is_empty() {
            return Err(format!("{rtype} resource with no codable identity"));
        }
        let entry = match map.lookup(&code) {
            Some(e) => e,
            None => {
                if strict {
                    return Err(format!("unmapped code '{code}' (strict mode)"));
                }
                stats.skipped_unknown += 1;
                continue;
            }
        };
        if ts_raw.is_empty() {
            return Err(format!("{rtype} '{code}' has no usable timestamp"));
        }
        let ts = parse_iso8601(&ts_raw).map_err(|e| format!("{rtype} '{code}': {e}"))?;
        emit(&mut by_ts, &mut stats.events, ts, entry, value);
    }
    Ok((flatten(by_ts), stats))
}

// ------------------------------------------------------------------ CSV ----

/// CSV extract spec (documented for the pilot): header row required,
/// columns exactly: ts,code,value[,unit]
/// ts is ISO8601 or unix seconds; code is looked up in the active map.
pub fn parse_csv(
    text: &str,
    map: &CodeMap,
    strict: bool,
) -> Result<(Vec<Value>, IngestStats), String> {
    let mut lines = text.lines();
    let header = lines.next().ok_or("empty CSV")?;
    let cols: Vec<&str> = header.split(',').map(|c| c.trim()).collect();
    if cols.len() < 3 || cols[0] != "ts" || cols[1] != "code" || cols[2] != "value" {
        return Err(format!(
            "CSV header must be 'ts,code,value[,unit]' -- got '{}'",
            header.trim()
        ));
    }
    let mut by_ts: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut stats = IngestStats { events: 0, skipped_unknown: 0, skipped_nonnumeric: 0 };
    for (i, line) in lines.enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let row: Vec<&str> = line.split(',').map(|c| c.trim()).collect();
        if row.len() < 3 {
            return Err(format!("CSV row {}: too few columns", i + 2));
        }
        let ts = parse_iso8601(row[0]).map_err(|e| format!("CSV row {}: {e}", i + 2))?;
        let entry = match map.lookup(row[1]) {
            Some(e) => e,
            None => {
                if strict {
                    return Err(format!("CSV row {}: unmapped code '{}' (strict mode)", i + 2, row[1]));
                }
                stats.skipped_unknown += 1;
                continue;
            }
        };
        let value = if row[2].is_empty() {
            None
        } else {
            match row[2].parse::<f64>() {
                Ok(v) => Some(v),
                Err(_) => {
                    if matches!(entry.kind, MapKind::Vital) {
                        return Err(format!("CSV row {}: non-numeric value '{}'", i + 2, row[2]));
                    }
                    None
                }
            }
        };
        emit(&mut by_ts, &mut stats.events, ts, entry, value);
    }
    Ok((flatten(by_ts), stats))
}

fn flatten(by_ts: BTreeMap<u64, Vec<Value>>) -> Vec<Value> {
    by_ts.into_values().flatten().collect()
}

// ---------------------------------------------------------------- tests ----

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hl7_ts_full_and_offset() {
        // 2026-12-28 14:30:00 UTC
        let utc = parse_hl7_ts("20261228143000").unwrap();
        // same instant expressed at +0530
        let ist = parse_hl7_ts("20261228200000+0530").unwrap();
        assert_eq!(utc, ist);
        assert_eq!(utc, civil_to_unix(2026, 12, 28, 14, 30, 0).unwrap());
    }

    #[test]
    fn hl7_ts_date_only() {
        let ts = parse_hl7_ts("20261228").unwrap();
        assert_eq!(ts, civil_to_unix(2026, 12, 28, 0, 0, 0).unwrap());
    }

    #[test]
    fn iso8601_variants() {
        let a = parse_iso8601("2026-12-28T14:30:00Z").unwrap();
        let b = parse_iso8601("2026-12-28T20:00:00+05:30").unwrap();
        assert_eq!(a, b);
        assert_eq!(parse_iso8601("1798489800").unwrap(), 1798489800);
    }

    fn sample_oru() -> String {
        concat!(
            "MSH|^~\\&|LAB|STJOHNS|VERIDYA|POD|20261228143000||ORU^R01|MSG001|P|2.5\r",
            "PID|1||12345^^^STJOHNS||PHANTOM^TEST\r",
            "OBR|1|ORD1|CBC^Basic panel\r",
            "OBX|1|NM|59408-5^Oxygen saturation^LN|1|96|%\r",
            "OBX|2|NM|K^Potassium^LOCAL|1|5.4|mmol/L\r",
            "OBX|3|NM|UNKNOWN-X^Mystery^LOCAL|1|42|\r",
        )
        .to_string()
    }

    #[test]
    fn hl7v2_oru_maps_and_skips_unknown() {
        let (events, stats) = parse_hl7v2(&sample_oru(), &CodeMap::default_pilot(), false).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(stats.skipped_unknown, 1);
        assert_eq!(events[0]["type"], "observation");
        assert_eq!(events[0]["vitals"]["spo2"], json!(96.0));
        assert_eq!(events[1]["vitals"]["potassium"], json!(5.4));
        // timestamps inherited from MSH-7 since OBX-14 absent
        let expect = parse_hl7_ts("20261228143000").unwrap();
        assert_eq!(events[0]["ts"], json!(expect));
    }

    #[test]
    fn hl7v2_strict_rejects_unknown() {
        assert!(parse_hl7v2(&sample_oru(), &CodeMap::default_pilot(), true).is_err());
    }

    #[test]
    fn hl7v2_obx_timestamp_preferred() {
        let msg = concat!(
            "MSH|^~\\&|L|S|V|P|20261228143000||ORU^R01|M|P|2.5\r",
            "OBX|1|NM|HR^Heart rate^LOCAL|1|88|/min|||||F|||20261228120000\r",
        );
        let (events, _) = parse_hl7v2(msg, &CodeMap::default_pilot(), false).unwrap();
        assert_eq!(events[0]["ts"], json!(parse_hl7_ts("20261228120000").unwrap()));
        assert_eq!(events[0]["vitals"]["hr"], json!(88.0));
    }

    #[test]
    fn hl7v2_malformed_obx_rejected() {
        let msg = "MSH|^~\\&|L|S|V|P|20261228143000||ORU^R01|M|P|2.5\rOBX|1|NM\r";
        assert!(parse_hl7v2(msg, &CodeMap::default_pilot(), false).is_err());
    }

    #[test]
    fn fhir_observation_bundle() {
        let bundle = json!({
            "resourceType": "Bundle",
            "entry": [
                {"resource": {
                    "resourceType": "Observation",
                    "code": {"coding": [{"code": "59408-5"}]},
                    "effectiveDateTime": "2026-12-28T14:30:00Z",
                    "valueQuantity": {"value": 94.0, "unit": "%"}
                }},
                {"resource": {"resourceType": "Patient", "id": "ignored"}},
                {"resource": {
                    "resourceType": "Observation",
                    "code": {"coding": [{"code": "K"}]},
                    "effectiveDateTime": "2026-12-28T15:00:00Z",
                    "valueQuantity": {"value": 5.1}
                }}
            ]
        });
        let (events, stats) =
            parse_fhir(&serde_json::to_string(&bundle).unwrap(), &CodeMap::default_pilot(), false)
                .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(stats.events, 2);
        assert!(events[0]["ts"].as_u64() <= events[1]["ts"].as_u64());
        assert_eq!(events[0]["vitals"]["spo2"], json!(94.0));
        assert_eq!(events[1]["vitals"]["potassium"], json!(5.1));
    }

    #[test]
    fn csv_extract_roundtrip() {
        let csv = "ts,code,value\n2026-12-28T14:00:00Z,SPO2,97\n2026-12-28T13:00:00Z,K,4.9\n";
        let (events, _) = parse_csv(csv, &CodeMap::default_pilot(), false).unwrap();
        assert_eq!(events.len(), 2);
        // sorted by ts: potassium (13:00) before spo2 (14:00)
        assert!(events[0]["vitals"].get("potassium").is_some());
        assert!(events[1]["vitals"].get("spo2").is_some());
    }

    #[test]
    fn csv_bad_header_rejected() {
        assert!(parse_csv("time,code,value\n1,K,5\n", &CodeMap::default_pilot(), false).is_err());
    }

    #[test]
    fn custom_map_task_kind() {
        let map = CodeMap::from_json(&json!({
            "maps": {"93000": {"kind": "task", "key": "ecg"}}
        }))
        .unwrap();
        let csv = "ts,code,value\n2026-12-28T14:00:00Z,93000,\n";
        let (events, _) = parse_csv(csv, &map, false).unwrap();
        assert_eq!(events[0]["type"], "order");
        assert_eq!(events[0]["key"], "ecg");
    }
}

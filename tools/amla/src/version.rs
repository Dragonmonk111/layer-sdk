//! Epistemic versioning — append-only corpus knowledge-state manifest
//! (index/corpus-versions.jsonl, schema alexandria.corpus-version.v1).
//!
//! One line per knowledge-state change (index_build | registry_change |
//! threshold_change | rule_change | effectiveness_update). Each line commits
//! every input root and chains to the previous line's version_root, so
//! tampering with any historical line breaks the chain. Rerunning a hook
//! with unchanged inputs is a no-op (the manifest grows only on real
//! state changes).

use crate::canon::{canon_sha256, merkle_root, sha256_hex};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::io::ErrorKind;
use std::path::Path;

#[derive(Clone, Default)]
pub struct VersionInputs {
    pub lit_index_root: Option<String>,
    pub registry_sha256: Option<String>,
    pub thresholds_version: Option<String>,
    pub thresholds_sha256: Option<String>,
    pub rule_set_sha256: Option<String>,
    pub effectiveness_root: Option<String>,
    pub responses_root: Option<String>,
    pub reason: String,
}

impl VersionInputs {
    fn fields(&self) -> Value {
        json!({
            "lit_index_root": self.lit_index_root.clone(),
            "registry_sha256": self.registry_sha256.clone(),
            "thresholds_version": self.thresholds_version.clone(),
            "thresholds_sha256": self.thresholds_sha256.clone(),
            "rule_set_sha256": self.rule_set_sha256.clone(),
            "effectiveness_root": self.effectiveness_root.clone(),
            "responses_root": self.responses_root.clone(),
            "reason": self.reason.clone(),
        })
    }

    /// The seven input roots only — `reason` is metadata, not state; identical
    /// roots means no knowledge-state change regardless of why we looked.
    fn roots_match(&self, line: &Value) -> bool {
        let opt = |v: &Value| v.as_str().map(String::from);
        opt(&line["lit_index_root"]) == self.lit_index_root
            && opt(&line["registry_sha256"]) == self.registry_sha256
            && opt(&line["thresholds_version"]) == self.thresholds_version
            && opt(&line["thresholds_sha256"]) == self.thresholds_sha256
            && opt(&line["rule_set_sha256"]) == self.rule_set_sha256
            && opt(&line["effectiveness_root"]) == self.effectiveness_root
            && opt(&line["responses_root"]) == self.responses_root
    }
}

fn read_json(path: &Path) -> Option<Value> {
    let text = crate::canon::read_text_normalized(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn responses_root_for(index_dir: &Path) -> Option<String> {
    let path = index_dir
        .parent()?
        .join("responses/clinician-responses.jsonl");
    let responses = crate::calibrate::read_responses(&path).ok()?;
    let mut ids = Vec::new();
    for r in &responses {
        ids.push(r.get("response_id").and_then(Value::as_str)?.to_string());
    }
    Some(merkle_root(&ids))
}

/// Gather the current knowledge-state inputs from whatever artifacts exist
/// in `index_dir`; missing artifacts commit as null (never an error).
pub fn gather_inputs(index_dir: &Path, reason: &str) -> VersionInputs {
    let lit_index_root = read_json(&index_dir.join("lit-index.json"))
        .and_then(|v| v["index_root"].as_str().map(String::from));
    let registry_sha256 =
        read_json(&index_dir.join("scenario-registry.json")).map(|v| canon_sha256(&v));
    let thresholds = read_json(&index_dir.join("thresholds.json"));
    let active = thresholds
        .as_ref()
        .and_then(|t| crate::calibrate::active_version(t));
    let effectiveness_root = read_json(&index_dir.join("effectiveness.json"))
        .and_then(|v| v["effectiveness_root"].as_str().map(String::from));
    VersionInputs {
        lit_index_root,
        registry_sha256,
        thresholds_version: active
            .as_ref()
            .and_then(|v| v["version_id"].as_str().map(String::from)),
        thresholds_sha256: active
            .as_ref()
            .and_then(|v| v["thresholds_sha256"].as_str().map(String::from)),
        rule_set_sha256: active
            .as_ref()
            .and_then(|v| v["rule_set_sha256"].as_str().map(String::from)),
        effectiveness_root,
        responses_root: responses_root_for(index_dir),
        reason: reason.to_string(),
    }
}

/// Read the manifest. A missing file is an empty history, not an error;
/// malformed lines ARE errors (corruption must surface, not be papered over).
pub fn read_manifest(path: &Path) -> Result<Vec<Value>> {
    let text = match crate::canon::read_text_normalized(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(anyhow!("read corpus manifest {}: {e}", path.display())),
    };
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line).map_err(|e| {
            anyhow!(
                "{}:{}: malformed corpus-version line: {e}",
                path.display(),
                i + 1
            )
        })?;
        out.push(value);
    }
    Ok(out)
}

fn stripped_root(line: &Value) -> String {
    let mut stripped = line.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("version_root");
    }
    canon_sha256(&stripped)
}

/// Append the next version line. version_id = prev + 1 (first line is 1);
/// the genesis prev_version_root is sha256 of the empty byte string.
pub fn next_version(manifest_path: &Path, inputs: &VersionInputs) -> Result<Value> {
    let lines = read_manifest(manifest_path)?;
    let (version_id, prev_root) = match lines.last() {
        Some(last) => (
            last["version_id"].as_i64().unwrap_or(0) + 1,
            last["version_root"].as_str().unwrap_or("").to_string(),
        ),
        None => (1, sha256_hex(b"")),
    };
    let mut line = json!({
        "schema": "alexandria.corpus-version.v1",
        "version_id": version_id,
        "prev_version_root": prev_root,
    });
    if let Value::Object(fields) = inputs.fields() {
        for (k, v) in fields {
            line.as_object_mut().unwrap().insert(k, v);
        }
    }
    let root = canon_sha256(&line);
    line.as_object_mut()
        .unwrap()
        .insert("version_root".to_string(), json!(root));
    if let Some(parent) = manifest_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(manifest_path)?;
    file.write_all(format!("{}\n", serde_json::to_string(&line)?).as_bytes())?;
    Ok(line)
}

/// Append only if the input roots differ from the current tip — knowledge-state
/// changes are what get versioned, not the act of looking.
pub fn record_state_change(manifest_path: &Path, inputs: &VersionInputs) -> Result<Option<Value>> {
    let lines = read_manifest(manifest_path)?;
    if let Some(last) = lines.last() {
        if inputs.roots_match(last) {
            return Ok(None);
        }
    }
    next_version(manifest_path, inputs).map(Some)
}

/// Standard hook: gather inputs from `index_dir` and record if changed.
pub fn hook(index_dir: &Path, reason: &str) -> Result<Option<Value>> {
    let inputs = gather_inputs(index_dir, reason);
    record_state_change(&index_dir.join("corpus-versions.jsonl"), &inputs)
}

/// Verify the chain: sequential ids from 1, genesis prev = sha256(b""),
/// each line's prev_version_root = the previous line's version_root, and
/// every version_root recomputes. Tampering with any middle line breaks it.
pub fn verify_chain(lines: &[Value]) -> Vec<String> {
    let mut fails = Vec::new();
    let mut expected_id: i64 = 1;
    let mut expected_prev = sha256_hex(b"");
    for (i, line) in lines.iter().enumerate() {
        let n = i + 1;
        if line["version_id"].as_i64() != Some(expected_id) {
            fails.push(format!(
                "line {n}: version_id {} != expected {expected_id}",
                line["version_id"]
            ));
        }
        if line["prev_version_root"].as_str() != Some(expected_prev.as_str()) {
            fails.push(format!("line {n}: prev_version_root chain break"));
        }
        if stripped_root(line) != line["version_root"].as_str().unwrap_or("") {
            fails.push(format!("line {n}: version_root does not recompute"));
        }
        expected_id += 1;
        if let Some(root) = line["version_root"].as_str() {
            expected_prev = root.to_string();
        }
    }
    fails
}

/// The current tip, or version 0 + sha256 of the empty byte string when the
/// manifest is missing/unreadable — pack builds must never fail on this.
pub fn current_or_zero(manifest_path: &Path) -> (i64, String) {
    let empty = sha256_hex(b"");
    let Ok(lines) = read_manifest(manifest_path) else {
        return (0, empty);
    };
    match lines.last() {
        Some(line) => (
            line["version_id"].as_i64().unwrap_or(0),
            line["version_root"].as_str().unwrap_or("").to_string(),
        ),
        None => (0, empty),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        current_or_zero, gather_inputs, next_version, read_manifest, record_state_change,
        verify_chain, VersionInputs,
    };
    use crate::canon::sha256_hex;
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
            "amla-version-{name}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn inputs(tag: &str) -> VersionInputs {
        VersionInputs {
            lit_index_root: Some(sha256_hex(tag.as_bytes())),
            reason: "index_build".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn ids_increase_and_chain_verifies() {
        let dir = fixture_dir("chain");
        let manifest = dir.join("corpus-versions.jsonl");
        let first = next_version(&manifest, &inputs("a")).unwrap();
        let second = next_version(&manifest, &inputs("b")).unwrap();
        let third = next_version(&manifest, &inputs("c")).unwrap();

        assert_eq!(first["version_id"], 1);
        assert_eq!(second["version_id"], 2);
        assert_eq!(third["version_id"], 3);
        assert_eq!(first["schema"], "alexandria.corpus-version.v1");
        assert_eq!(
            first["prev_version_root"].as_str().unwrap(),
            sha256_hex(b"")
        );
        assert_eq!(second["prev_version_root"], first["version_root"]);
        assert_eq!(third["prev_version_root"], second["version_root"]);
        assert_eq!(
            first["lit_index_root"].as_str().unwrap(),
            inputs("a").lit_index_root.unwrap()
        );
        assert!(first["effectiveness_root"].is_null());

        let lines = read_manifest(&manifest).unwrap();
        assert_eq!(lines.len(), 3);
        assert!(verify_chain(&lines).is_empty());

        let (id, root) = current_or_zero(&manifest);
        assert_eq!(id, 3);
        assert_eq!(root, third["version_root"].as_str().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tampered_middle_line_breaks_chain_verification() {
        let dir = fixture_dir("tamper");
        let manifest = dir.join("corpus-versions.jsonl");
        next_version(&manifest, &inputs("a")).unwrap();
        next_version(&manifest, &inputs("b")).unwrap();
        next_version(&manifest, &inputs("c")).unwrap();

        let raw = std::fs::read_to_string(&manifest).unwrap();
        let original: Vec<String> = raw.lines().map(String::from).collect();

        // naive tamper: content edited, version_root stale -> line 2 fails recompute
        let mut lines = original.clone();
        let mut middle: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        middle["lit_index_root"] = serde_json::json!(sha256_hex(b"forged"));
        lines[1] = serde_json::to_string(&middle).unwrap();
        std::fs::write(&manifest, format!("{}\n", lines.join("\n"))).unwrap();
        let parsed = read_manifest(&manifest).unwrap();
        let fails = verify_chain(&parsed);
        assert!(
            fails
                .iter()
                .any(|f| f.contains("line 2") && f.contains("recompute")),
            "{fails:?}"
        );

        // sophisticated tamper: attacker recomputes the middle line's root ->
        // line 2 passes but line 3's prev_version_root chain breaks
        let mut lines = original.clone();
        let mut middle: serde_json::Value = serde_json::from_str(&lines[1]).unwrap();
        middle["lit_index_root"] = serde_json::json!(sha256_hex(b"forged"));
        let mut stripped = middle.clone();
        stripped.as_object_mut().unwrap().remove("version_root");
        middle["version_root"] = serde_json::json!(crate::canon::canon_sha256(&stripped));
        lines[1] = serde_json::to_string(&middle).unwrap();
        std::fs::write(&manifest, format!("{}\n", lines.join("\n"))).unwrap();
        let parsed = read_manifest(&manifest).unwrap();
        let fails = verify_chain(&parsed);
        assert!(
            !fails
                .iter()
                .any(|f| f.contains("line 2") && f.contains("recompute")),
            "{fails:?}"
        );
        assert!(
            fails
                .iter()
                .any(|f| f.contains("line 3") && f.contains("chain break")),
            "{fails:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_manifest_defaults_to_zero_and_empty_hash() {
        let dir = fixture_dir("missing");
        let (id, root) = current_or_zero(&dir.join("no-such.jsonl"));
        assert_eq!(id, 0);
        assert_eq!(root, sha256_hex(b""));
        assert!(read_manifest(&dir.join("no-such.jsonl"))
            .unwrap()
            .is_empty());
        assert!(verify_chain(&[]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unchanged_inputs_do_not_append() {
        let dir = fixture_dir("dedup");
        let manifest = dir.join("corpus-versions.jsonl");
        let first = record_state_change(&manifest, &inputs("a")).unwrap();
        assert!(first.is_some());
        let second = record_state_change(&manifest, &inputs("a")).unwrap();
        assert!(second.is_none());
        let changed = record_state_change(&manifest, &inputs("b")).unwrap();
        assert!(changed.is_some());
        assert_eq!(read_manifest(&manifest).unwrap().len(), 2);

        let gathered = gather_inputs(&dir, "index_build");
        assert!(gathered.lit_index_root.is_none());
        assert!(gathered.thresholds_version.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_root_recomputes_deterministically() {
        let dir_a = fixture_dir("det-a");
        let dir_b = fixture_dir("det-b");
        let a = next_version(&dir_a.join("corpus-versions.jsonl"), &inputs("same")).unwrap();
        let b = next_version(&dir_b.join("corpus-versions.jsonl"), &inputs("same")).unwrap();
        assert_eq!(a, b);
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }
}

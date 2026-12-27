//! Pixel-truth attestation — the image layer, honestly architected.
//!
//! The deterministic cores in radcheck.rs verify what documents assert.
//! This module completes the radiology loop: what the IMAGE shows, handled
//! the only way a verification system honestly can — as attested, committed,
//! cross-checked evidence rather than authority.
//!
//! The architecture inherits the Tier-3 contract exactly:
//!
//!   1. INDEPENDENT CHANNELS — multiple vision models (or model instances
//!      with committed version differences) analyse the same image. Each
//!      output is committed with the exact model artifact hash, the input
//!      image hash, and the structured findings. Nothing is trusted; everything
//!      is receipted.
//!   2. UNANIMOUS-OR-DISPUTE — majority-of-models is not truth. Two channels
//!      agreeing can be wrong in correlated ways, but two channels disagreeing
//!      is always information, and here it is never silently resolved: every
//!      disagreement surfaces to the radiologist as committed data.
//!   3. CORRESPONDENCE CLOSURE — once channel findings are structured and
//!      committed, the report text can be verified against them
//!      deterministically. A finding the channels unanimously assert and the
//!      report never mentions is an omission-in-fact — correspondence
//!      arithmetic, not model opinion.
//!
//! Epistemic honesty, committed in every verdict: unanimous model agreement
//! is corroboration, not truth. Channels sharing model families share blind
//! spots. What this layer adds is not certainty — it is the impossibility of
//! silent loss. Nothing the machines saw can vanish without trace.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const PIXEL_SCHEMA: &str = "alexandria.pixel-verdict.v1";
pub const PIXEL_RULES_VERSION: &str = "px-v001";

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

/// One channel's attested output. In deployment the channel writes this;
/// here it is input data — the verification begins at commitment, not before.
///
/// findings: array of {
///   finding_type: string (e.g. "nodule", "pneumothorax", "effusion"),
///   anatomy: string (canonical-ish location, e.g. "right_upper_lobe"),
///   size_um: optional u64,
///   confidence_milli: u64 — committed, never authority
/// }
pub struct ChannelAttestation<'a> {
    pub channel_id: &'a str,
    pub model_version: &'a str,
    pub model_artifact_sha256: &'a str,
    pub input_image_sha256: &'a str,
    pub findings: Value,
}

/// Verify the attestation envelope basics: all channels must attest the
/// SAME input image — comparing outputs across different images is a
/// category error the verifier refuses.
fn check_same_input(attestations: &[ChannelAttestation]) -> Result<(), String> {
    if attestations.is_empty() {
        return Err("no channels".into());
    }
    let first = attestations[0].input_image_sha256;
    if attestations.iter().any(|a| a.input_image_sha256 != first) {
        return Err("channels attest different input images — cross-comparison refused".into());
    }
    Ok(())
}

/// Do two findings refer to the same thing? Same type, same anatomy, sizes
/// (when both present) within 3 mm — the same tolerance as the report layer.
fn same_finding(a: &Value, b: &Value) -> bool {
    if a["finding_type"] != b["finding_type"] || a["anatomy"] != b["anatomy"] {
        return false;
    }
    match (a["size_um"].as_u64(), b["size_um"].as_u64()) {
        (Some(x), Some(y)) => {
            let d = if x > y { x - y } else { y - x };
            d <= 3000
        }
        _ => true,
    }
}

/// Compute the pixel verdict: per-finding unanimity analysis across channels
/// plus correspondence of unanimous findings against the report text.
pub fn compute_pixel_verdict(
    verdict_id: &str,
    attestations: &[ChannelAttestation],
    report_text: &str,
    computed_ts_ns: u64,
) -> Result<Value, String> {
    check_same_input(attestations)?;
    let n_channels = attestations.len() as u64;
    let mut bells = Vec::new();
    let mut bell_seq = 0u64;

    // gather every distinct finding asserted by any channel
    let mut distinct: Vec<Value> = Vec::new();
    for att in attestations {
        for f in att.findings.as_array().cloned().unwrap_or_default() {
            if !distinct.iter().any(|d| same_finding(d, &f)) {
                distinct.push(f);
            }
        }
    }

    // per-finding channel support — unanimity or dispute
    let mut analyses = Vec::new();
    for f in &distinct {
        let mut supporters: Vec<String> = Vec::new();
        for att in attestations {
            let supports = att
                .findings
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .any(|cf| same_finding(cf, f));
            if supports {
                supporters.push(att.channel_id.to_string());
            }
        }
        let support_count = supporters.len() as u64;
        let verdict = if support_count == n_channels {
            "unanimous-positive"
        } else if support_count == 0 {
            "unanimous-absent" // unreachable for a distinct finding, kept for symmetry
        } else {
            "disputed"
        };
        analyses.push(json!({
            "finding_type": f["finding_type"],
            "anatomy": f["anatomy"],
            "size_um": f["size_um"],
            "supporting_channels": supporters,
            "support_count": support_count,
            "channel_count": n_channels,
            "verdict": verdict,
        }));
        if verdict == "disputed" {
            bell_seq += 1;
            bells.push(json!({
                "bell_id": format!("pb-{:03}", bell_seq),
                "rule": "channel_dispute",
                "severity": "warning",
                "reason": format!("{} in {} asserted by {}/{} channels — disagreement surfaced, never averaged", f["finding_type"].as_str().unwrap_or(""), f["anatomy"].as_str().unwrap_or(""), support_count, n_channels),
            }));
        }
    }

    // correspondence closure: unanimous-positive findings vs the report text
    let lower = report_text.to_lowercase();
    let mut correspondence = Vec::new();
    for a in &analyses {
        if a["verdict"] != json!("unanimous-positive") {
            continue;
        }
        let ftype = a["finding_type"].as_str().unwrap_or("").replace('_', " ");
        let anatomy = a["anatomy"].as_str().unwrap_or("").replace('_', " ");
        // textual presence: the finding type must appear; anatomy strengthens
        // but is not required for a mention (reports compress)
        let mentioned = lower.contains(&ftype);
        if !mentioned {
            bell_seq += 1;
            bells.push(json!({
                "bell_id": format!("pb-{:03}", bell_seq),
                "rule": "unanimous_finding_omitted_from_report",
                "severity": "critical",
                "reason": format!("channels unanimously assert {} in {} — report text never mentions it", ftype, anatomy),
            }));
        }
        correspondence.push(json!({
            "finding_type": a["finding_type"],
            "anatomy": a["anatomy"],
            "unanimous": true,
            "mentioned_in_report": mentioned,
            "verdict": if mentioned { "correspondent" } else { "omission-in-fact" },
        }));
    }

    // committed channel provenance — the exact artifacts, pinned
    let provenance: Vec<Value> = attestations
        .iter()
        .map(|a| {
            json!({
                "channel_id": a.channel_id,
                "model_version": a.model_version,
                "model_artifact_sha256": a.model_artifact_sha256,
                "input_image_sha256": a.input_image_sha256,
                "findings_count": a.findings.as_array().map(|x| x.len()).unwrap_or(0),
            })
        })
        .collect();

    let mut verdict = json!({
        "schema": PIXEL_SCHEMA,
        "verdict_id": verdict_id,
        "pixel_rules_version": PIXEL_RULES_VERSION,
        "input_image_sha256": attestations[0].input_image_sha256,
        "channel_count": n_channels,
        "channel_provenance": provenance,
        "finding_analyses": analyses,
        "report_correspondence": correspondence,
        "bells": bells,
        "bell_count": bells.len(),
        "epistemic_scope": "unanimous model agreement is corroboration, not truth; channels sharing model families share blind spots — what this layer guarantees is that nothing the machines saw can vanish without trace",
        "computed_ts_ns": computed_ts_ns,
    });
    let hash = sha256_hex(canonical_json(&verdict).as_bytes());
    verdict["verdict_sha256"] = json!(hash);
    Ok(verdict)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn att<'a>(id: &'a str, img: &'a str, findings: Value) -> ChannelAttestation<'a> {
        ChannelAttestation {
            channel_id: id,
            model_version: "v-test",
            model_artifact_sha256: "deadbeef",
            input_image_sha256: img,
            findings,
        }
    }

    fn nodule() -> Value {
        json!([{"finding_type": "nodule", "anatomy": "right_upper_lobe", "size_um": 7000, "confidence_milli": 900}])
    }

    #[test]
    fn unanimous_finding_omitted_is_critical() {
        let atts = vec![
            att("ch-a", "img-1", nodule()),
            att("ch-b", "img-1", json!([{"finding_type": "nodule", "anatomy": "right_upper_lobe", "size_um": 6500, "confidence_milli": 850}])),
        ];
        let report = "FINDINGS: heart size normal. IMPRESSION: unremarkable study.";
        let v = compute_pixel_verdict("pv-1", &atts, report, 1).unwrap();
        assert_eq!(v["finding_analyses"][0]["verdict"], json!("unanimous-positive"));
        assert_eq!(v["report_correspondence"][0]["verdict"], json!("omission-in-fact"));
        assert!(v["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("unanimous_finding_omitted_from_report")));
    }

    #[test]
    fn unanimous_finding_reported_is_correspondent() {
        let atts = vec![att("ch-a", "img-1", nodule()), att("ch-b", "img-1", nodule())];
        let report = "FINDINGS: 7 mm nodule in the right upper lobe. IMPRESSION: nodule as described.";
        let v = compute_pixel_verdict("pv-2", &atts, report, 1).unwrap();
        assert_eq!(v["report_correspondence"][0]["verdict"], json!("correspondent"));
        assert_eq!(v["bell_count"], json!(0));
    }

    #[test]
    fn dispute_surfaces_never_averaged() {
        let atts = vec![
            att("ch-a", "img-1", nodule()),
            att("ch-b", "img-1", json!([])),
            att("ch-c", "img-1", json!([])),
        ];
        // majority says absent — but the design refuses majority rule
        let v = compute_pixel_verdict("pv-3", &atts, "report text", 1).unwrap();
        assert_eq!(v["finding_analyses"][0]["verdict"], json!("disputed"));
        assert!(v["bells"].as_array().unwrap().iter().any(|b| b["rule"] == json!("channel_dispute")));
        // critically: no omission verdict — disputed findings are not asserted
        assert_eq!(v["report_correspondence"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn different_input_images_refused() {
        let atts = vec![att("ch-a", "img-1", nodule()), att("ch-b", "img-2", nodule())];
        assert!(compute_pixel_verdict("pv-4", &atts, "text", 1).is_err());
    }

    #[test]
    fn size_within_tolerance_same_finding() {
        let a = json!({"finding_type": "nodule", "anatomy": "rul", "size_um": 7000});
        let b = json!({"finding_type": "nodule", "anatomy": "rul", "size_um": 9000});
        let c = json!({"finding_type": "nodule", "anatomy": "rul", "size_um": 11000});
        assert!(same_finding(&a, &b));
        assert!(!same_finding(&a, &c));
    }

    #[test]
    fn recompute_deterministic() {
        let atts1 = vec![att("ch-a", "img-1", nodule()), att("ch-b", "img-1", nodule())];
        let atts2 = vec![att("ch-a", "img-1", nodule()), att("ch-b", "img-1", nodule())];
        let v1 = compute_pixel_verdict("pv-5", &atts1, "some report", 42).unwrap();
        let v2 = compute_pixel_verdict("pv-5", &atts2, "some report", 42).unwrap();
        assert_eq!(v1["verdict_sha256"], v2["verdict_sha256"]);
    }
}

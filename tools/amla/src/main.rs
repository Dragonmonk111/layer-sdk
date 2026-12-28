//! amla — the Agentic Medical Library of Alexandria (Rust binary).
//!
//! Three living memories (patient-state, literature, evidence) around the
//! clinical-evidence corpus, producing signed, hash-committed evidence
//! packs and bundles that are independently recomputable and byte-compatible
//! with the Python evidence layer's conventions.
//!
//!   amla index [--verify]         build/verify the literature index
//!   amla pack <case.json> [--key agent.key] [--out packs/]
//!   amla all [--key agent.key] [--out alex-out/]
//!   amla verify-pack <pack.json>
//!   amla calibrate [--window N] [--out reports/]

mod align;
mod calibrate;
mod claimcheck;
mod canon;
mod concept;
mod consultpack;
mod audit;
mod radcheck;
mod pixverify;
mod triage;
mod copilot;
mod edpack;
mod edcopilot;
mod encounter;
mod events;
mod filecert;
mod index;
mod ingest;
mod liveness;
mod moult;
mod pack;
mod planted;
mod patient;
mod retrieve;
mod semverify;
mod speech_schema;
mod version;

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn corpus_home() -> PathBuf {
    std::env::var("ALEXANDRIA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"C:\tmp\junoclaw\tools\clinical-evidence"))
}

pub fn corpus_dir() -> PathBuf {
    corpus_home().join("guidelines")
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

fn usage() -> ! {
    eprintln!("{}", env!("CARGO_PKG_DESCRIPTION"));
    eprintln!();
    eprintln!("  amla index [--verify]");
    eprintln!("  amla pack <case.json> [--key agent.key] [--out packs/]");
    eprintln!("  amla all [--key agent.key] [--out alex-out/]");
    eprintln!("  amla verify-pack <pack.json>");
    eprintln!("  amla sign-file <file> --key key.hex --out signature.json");
    eprintln!("  amla verify-file <file> --sig signature.json --pubkey hex");
    eprintln!("  amla pubkey --key key.hex");
    eprintln!("  amla calibrate [--responses responses.jsonl] [--packs packs/] [--window N] [--out reports/]");
    eprintln!("  amla thresholds show|propose [--rules rules.json] [--report report.json] [--rationale text]");
    eprintln!("  amla moult <bundle.json|pack.json> [--refs id1,id2] [--contract <addr>]");
    eprintln!("  amla ingest --format hl7v2|fhir|csv --in <file> [--map map.json] [--strict] [--out events.jsonl]");
    eprintln!("  amla liveness <tape.jsonl> [--at ts_ns] [--rules rules.json] [--replay]
  amla align --a ta.txt --b tb.txt [--out alignment.json] [--id id] [--encounter key] [--at ts_ns]
  amla claimcheck --claims claims.json [--out verdicts.json] [--note-sha x] [--claim-map-sha y]");
    std::process::exit(2);
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    let cmd = args[0].as_str();
    let flag = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .map(|i| args.get(i + 1).cloned())
            .flatten()
    };
    let has = |name: &str| args.iter().any(|a| a == name);

    match cmd {
        "index" => {
            let home = corpus_home();
            let idx =
                index::build_lit_index(&corpus_dir(), &home.join("index/lit-index.json"), false)?;
            println!(
                "index built: {} docs, root {}...",
                idx["docs"].as_object().unwrap().len(),
                &idx["index_root"].as_str().unwrap()[..16]
            );
            if has("--verify") {
                index::load_lit_index(&home.join("index/lit-index.json"), &corpus_dir())?;
                println!("index verify PASS (hashes match corpus)");
            }
            for (name, entry) in idx["docs"].as_object().unwrap() {
                if entry["roles"]
                    .as_object()
                    .map(|r| r.is_empty())
                    .unwrap_or(true)
                {
                    println!("  UNTAGGED (add roles/concepts): {name}");
                }
            }
        }
        "pack" => {
            let case_path = args.get(1).cloned().unwrap_or_else(|| usage());
            let case: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(case_path)?)?;
            let key = flag("--key")
                .map(|p| canon::load_signing_key(&p))
                .transpose()?;
            let pack = pack::build_evidence_pack(
                &case,
                key.as_ref(),
                &corpus_dir(),
                &corpus_home().join("index/lit-index.json"),
                &corpus_home().join("index/scenario-registry.json"),
                &corpus_home().join("cases"),
                &corpus_home().join("memory"),
            )?;
            let out = flag("--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| corpus_home().join("packs"));
            std::fs::create_dir_all(&out)?;
            std::fs::write(
                out.join(format!("{}.pack.json", case["case_id"].as_str().unwrap())),
                serde_json::to_string_pretty(&pack)?,
            )?;
            println!(
                "pack {}: hash {}... completeness {}",
                case["case_id"].as_str().unwrap(),
                &pack["pack_hash"].as_str().unwrap()[..16],
                pack["completeness"]["verdict"].as_str().unwrap()
            );
        }
        "all" => {
            let key_path = flag("--key").unwrap_or_else(|| usage());
            let key = canon::load_signing_key(&key_path)?;
            let out = flag("--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| corpus_home().join("alex-out"));
            let packs_dir = corpus_home().join("packs");
            let mut files: Vec<PathBuf> = std::fs::read_dir(corpus_home().join("cases"))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| {
                    let n = p.file_name().unwrap().to_string_lossy();
                    n.starts_with("icu-") && n.ends_with(".json")
                })
                .collect();
            files.sort();
            for f in files {
                let case: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&f)?)?;
                let (bundle, pack) =
                    pack::produce_alexandria_bundle(&case, &key, &out, &packs_dir, &corpus_dir())?;
                let cert = &pack["completeness"];
                println!("\n=== {} ===", case["case_id"].as_str().unwrap());
                println!(
                    "  pack_hash:   {}...",
                    &pack["pack_hash"].as_str().unwrap()[..16]
                );
                println!(
                    "  completeness: {}{}",
                    cert["verdict"].as_str().unwrap(),
                    if cert["missing"]
                        .as_array()
                        .map(|a| !a.is_empty())
                        .unwrap_or(false)
                    {
                        format!(" missing={}", cert["missing"])
                    } else {
                        String::new()
                    }
                );
                println!(
                    "  what_not_to_do: {:?}",
                    pack["what_not_to_do"]
                        .as_array()
                        .map(|a| a
                            .iter()
                            .map(|d| d["doc_id"].as_str().unwrap())
                            .collect::<Vec<_>>())
                        .unwrap_or_default()
                );
                println!(
                    "  analogs:     {:?}",
                    pack["analog_cases"]
                        .as_array()
                        .map(|a| a
                            .iter()
                            .map(|d| d["case_id"].as_str().unwrap())
                            .collect::<Vec<_>>())
                        .unwrap_or_default()
                );
                println!("  bundle_root: {}", bundle["merkle_root"].as_str().unwrap());
            }
            println!(
                "\nbundles -> {}; packs -> {}",
                out.display(),
                packs_dir.display()
            );
        }
        "verify-pack" => {
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let pack: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
            let fails = pack::verify_pack(&pack);
            if !fails.is_empty() {
                println!("PACK VERIFY FAIL:");
                for f in fails {
                    println!("  - {f}");
                }
                std::process::exit(1);
            }
            println!(
                "PACK VERIFY PASS — {} hash {}... completeness {}",
                pack["case_id"].as_str().unwrap(),
                &pack["pack_hash"].as_str().unwrap()[..16],
                pack["completeness"]["verdict"].as_str().unwrap()
            );
        }
        "sign-file" => {
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let key_path = flag("--key").unwrap_or_else(|| usage());
            let out = flag("--out").unwrap_or_else(|| format!("{}.sig.json", path));
            let key = canon::load_signing_key(&key_path)?;
            let cert = filecert::write_file_signature(&path, &key, &out)?;
            println!(
                "file signature written: {} sha256={} pubkey={}...",
                out,
                cert["file_sha256"].as_str().unwrap_or(""),
                &cert["public_key"].as_str().unwrap_or("")[..16]
            );
        }
        "verify-file" => {
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let sig = flag("--sig").unwrap_or_else(|| usage());
            let pubkey = flag("--pubkey").unwrap_or_else(|| usage());
            if let Err(e) = filecert::verify_file_signature(&path, &sig, &pubkey) {
                eprintln!("FILE VERIFY FAIL: {e}");
                std::process::exit(1);
            }
            println!("FILE VERIFY PASS — signature and digest match trusted key");
        }
        "pubkey" => {
            let key_path = flag("--key").unwrap_or_else(|| usage());
            println!("{}", filecert::pubkey_from_key_path(&key_path)?);
        }
        "calibrate" => {
            let home = corpus_home();
            let responses = flag("--responses")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("responses/clinician-responses.jsonl"));
            let packs = flag("--packs")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("packs"));
            let window = flag("--window").map(|s| s.parse::<usize>()).transpose()?;
            let report = calibrate::calibration_report(&responses, &packs, window)?;
            let sha = report["report_sha256"].as_str().unwrap().to_string();
            let out = flag("--out")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join("reports"));
            let out_file = if out.extension().map(|e| e == "json").unwrap_or(false) {
                out
            } else {
                out.join(format!("calibration-{}.json", &sha[..16]))
            };
            if let Some(parent) = out_file.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out_file, serde_json::to_string_pretty(&report)?)?;
            println!(
                "calibration: {} responses, {} joined/{} missing packs",
                report["n_responses"], report["packs_joined"], report["packs_missing"]
            );
            println!("report {} -> {}", &sha[..16], out_file.display());
        }
        "thresholds" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or_else(|| usage());
            let path = corpus_home().join("index/thresholds.json");
            match sub {
                "show" => {
                    let doc = calibrate::load_thresholds(&path)?;
                    let active = calibrate::active_version(&doc)
                        .ok_or_else(|| anyhow::anyhow!("no active thresholds version"))?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "active": doc["active"],
                            "rules": active["rules"],
                            "rule_set_sha256": active["rule_set_sha256"],
                            "thresholds_sha256": active["thresholds_sha256"],
                            "n_versions": doc["versions"].as_array().map(|v| v.len()).unwrap_or(0),
                            "supersedes": active["supersedes"],
                            "calibration": active["calibration"],
                        }))?
                    );
                }
                "propose" => {
                    let rules_path = flag("--rules").unwrap_or_else(|| usage());
                    let patch: serde_json::Value =
                        serde_json::from_str(&std::fs::read_to_string(rules_path)?)?;
                    let doc = calibrate::load_thresholds(&path)?;
                    let current = calibrate::active_version(&doc)
                        .ok_or_else(|| anyhow::anyhow!("no active thresholds version"))?;
                    // the rules file is a partial patch: each named rule object
                    // is field-merged over the current rules
                    let mut merged = current["rules"].clone();
                    if let (Some(base), Some(patch_obj)) =
                        (merged.as_object_mut(), patch.as_object())
                    {
                        for (rule, fields) in patch_obj {
                            let can_merge = base.get(rule).map(|v| v.is_object()).unwrap_or(false)
                                && fields.is_object();
                            if can_merge {
                                let b = base.get_mut(rule).unwrap().as_object_mut().unwrap();
                                for (k, v) in fields.as_object().unwrap() {
                                    b.insert(k.clone(), v.clone());
                                }
                            } else {
                                base.insert(rule.clone(), fields.clone());
                            }
                        }
                    }
                    let report = flag("--report")
                        .map(|p| std::fs::read_to_string(p).map_err(serde_json::Error::io))
                        .transpose()?
                        .map(|t| serde_json::from_str::<serde_json::Value>(&t))
                        .transpose()?;
                    let rationale = flag("--rationale").unwrap_or_default();
                    let (version, event) =
                        calibrate::apply_proposal(&path, report.as_ref(), &merged, &rationale)?;
                    println!("proposed {} (supersedes {}) — active unchanged at {}; governance flips `active`",
                             version["version_id"].as_str().unwrap(),
                             version["supersedes"].as_str().unwrap(),
                             doc["active"].as_str().unwrap());
                    println!("changed rules: {}", event["payload"]["changed_rules"]);
                    println!(
                        "event -> {}",
                        corpus_home()
                            .join("index/recalibration-events.jsonl")
                            .display()
                    );
                }
        _ => usage(),
            }
        }
        "moult" => {
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let artifact = moult::read_bundle(Path::new(&path))?;
            let refs: Vec<String> = flag("--refs")
                .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
                .unwrap_or_default();
            let is_pack =
                artifact.get("pack_hash").is_some() && artifact.get("merkle_root").is_none();
            let msg = if is_pack {
                moult::post_msg_for_pack(&artifact, moult::CT_PACK, refs)?
            } else {
                moult::post_msg_for_bundle(&artifact, moult::CT_ALERT, refs)?
            };
            println!("{}", serde_json::to_string_pretty(&msg)?);
            let contract =
                flag("--contract").unwrap_or_else(|| "<alexandria-contract-addr>".to_string());
            println!("\n# submit:\n{}", moult::exec_hint(&contract, &msg));
        }
        "liveness" => {
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let text = std::fs::read_to_string(path)?;
            let mut tape = Vec::new();
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                tape.push(serde_json::from_str::<serde_json::Value>(line)?);
            }
            let rules = match flag("--rules") {
                Some(p) => serde_json::from_str(&std::fs::read_to_string(p)?)?,
                None => liveness::default_liveness_rules(),
            };
            if has("--replay") {
                // replay evaluations at heartbeat cadence across the tape's
                // committed time span; prints the transition-alert timeline
                let times: Vec<u64> = tape
                    .iter()
                    .filter_map(|e| liveness::event_commit_ts_ns(e))
                    .collect();
                if times.is_empty() {
                    println!("liveness replay: tape carries no committable timestamps");
                    return Ok(());
                }
                let cadence = liveness::heartbeat_cadence_ns(&rules);
                let start = *times.iter().min().unwrap();
                let end = flag("--at")
                    .map(|s| s.parse::<u64>())
                    .transpose()?
                    .unwrap_or_else(|| *times.iter().max().unwrap());
                let mut eval_times = Vec::new();
                let mut t = start;
                while t <= end {
                    eval_times.push(t);
                    t += cadence;
                }
                let alerts = liveness::replay_tape(&tape, &eval_times, &rules);
                println!(
                    "liveness replay: {} evaluations over tape span, {} transition alerts",
                    eval_times.len(),
                    alerts.len()
                );
                for a in &alerts {
                    println!(
                        "  [{}] {} {} silence={}min severity={}",
                        a["ts_ns"],
                        a["data_class"].as_str().unwrap_or(""),
                        a["transition"].as_str().unwrap_or(""),
                        a["silence_duration_ns"].as_u64().unwrap_or(0) / 60_000_000_000,
                        a["severity"].as_str().unwrap_or("")
                    );
                }
                if alerts.iter().any(|a| !liveness::verify_liveness_alert(a)) {
                    println!("ALERT HASH VERIFY FAIL");
                    std::process::exit(1);
                }
            } else {
                let eval_ts = flag("--at")
                    .map(|s| s.parse::<u64>())
                    .transpose()?
                    .unwrap_or_else(now_ns);
                let verdicts = liveness::evaluate_tape_freshness(&tape, eval_ts, &rules);
                let mut any_blind = false;
                println!("liveness evaluation at {eval_ts}:");
                for v in &verdicts {
                    let state = v["state"].as_str().unwrap_or("");
                    if state == "blind" {
                        any_blind = true;
                    }
                    println!(
                        "  {:<24} {:<6} {}",
                        v["data_class"].as_str().unwrap_or(""),
                        state,
                        v["missingness"].as_str().unwrap_or("")
                    );
                }
                if any_blind {
                    println!("BLINDNESS PRESENT — silence is not assurance");
                    std::process::exit(1);
                }
                println!("all classes fresh — silence is meaningful");
            }
        }
        "align" => {
            // speech vertical: deterministic two-channel transcript alignment
            let a_path = flag("--a").unwrap_or_else(|| usage());
            let b_path = flag("--b").unwrap_or_else(|| usage());
            let text_a = std::fs::read_to_string(&a_path)?;
            let text_b = std::fs::read_to_string(&b_path)?;
            let id = flag("--id").unwrap_or_else(|| "align-cli".to_string());
            let enc = flag("--encounter").unwrap_or_else(|| "enc-cli".to_string());
            let sha_a = canon::sha256_hex(text_a.as_bytes());
            let sha_b = canon::sha256_hex(text_b.as_bytes());
            let now = flag("--at")
                .map(|s| s.parse::<u64>())
                .transpose()?
                .unwrap_or_else(now_ns);
            let alignment = align::compute_alignment(
                &id, &enc, "chanA", &text_a, &sha_a, "chanB", &text_b, &sha_b, now,
            );
            align::verify_alignment(&alignment).map_err(anyhow::Error::msg)?;
            if let Some(out) = flag("--out") {
                std::fs::write(&out, serde_json::to_string_pretty(&alignment)?)?;
                println!("alignment written: {out}");
            }
            println!(
                "alignment {}: spans={} divergences={} agreement={}/1000 sha256={}",
                alignment["alignment_id"].as_str().unwrap_or(""),
                alignment["span_count"],
                alignment["divergence_count"],
                alignment["agreement_ratio_milli"],
                alignment["alignment_sha256"].as_str().unwrap_or("")
            );
            for sp in alignment["spans"].as_array().iter().flat_map(|a| a.iter()) {
                if sp["kind"] == serde_json::json!("divergence") {
                    println!(
                        "  divergence: A[{}..{}]={:?} B[{}..{}]={:?}",
                        sp["a_start"], sp["a_end"], sp["a_text"],
                        sp["b_start"], sp["b_end"], sp["b_text"]
                    );
                }
            }
        }
        "claimcheck" => {
            // speech vertical: deterministic claim-verdict map over a claim map
            let claims_path = flag("--claims").unwrap_or_else(|| usage());
            let claims_json: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&claims_path)?)?;
            // accept either a bare claim array or a full claim-map object
            let claims = match claims_json.get("claims").and_then(|c| c.as_array()) {
                Some(arr) => arr.clone(),
                None => claims_json
                    .as_array()
                    .cloned()
                    .unwrap_or_else(|| usage()),
            };
            let note_sha = flag("--note-sha").unwrap_or_else(|| "uncommitted".to_string());
            let cm_sha = flag("--claim-map-sha").unwrap_or_else(|| "uncommitted".to_string());
            let enc = flag("--encounter").unwrap_or_else(|| "enc-cli".to_string());
            let id = flag("--id").unwrap_or_else(|| "vm-cli".to_string());
            let now = flag("--at")
                .map(|s| s.parse::<u64>())
                .transpose()?
                .unwrap_or_else(now_ns);
            let map = claimcheck::compute_verdict_map(&id, &enc, &note_sha, &cm_sha, &claims, now)
                .map_err(anyhow::Error::msg)?;
            claimcheck::verify_verdict_map(&map).map_err(anyhow::Error::msg)?;
            if let Some(out) = flag("--out") {
                std::fs::write(&out, serde_json::to_string_pretty(&map)?)?;
                println!("verdict map written: {out}");
            }
            println!(
                "verdict map {}: claims={} supported={} partial={} weak={} unbound={} flagged={}",
                map["verdict_map_id"].as_str().unwrap_or(""),
                map["claim_count"],
                map["verdict_counts"]["supported"],
                map["verdict_counts"]["partial"],
                map["verdict_counts"]["weak"],
                map["verdict_counts"]["unbound"],
                map["flagged_count"]
            );
            for v in map["verdicts"].as_array().iter().flat_map(|a| a.iter()) {
                let verdict = v["verdict"].as_str().unwrap_or("");
                if verdict != "supported" {
                    println!(
                        "  {} {} containment={}/1000 missing={} flags={}",
                        v["claim_id"].as_str().unwrap_or(""),
                        verdict,
                        v["containment_milli"],
                        v["missing_words"],
                        v["flags"]
                    );
                }
            }
        }
        "copilot" => {
            // streaming consultation companion: lines of the transcript file
            // are segments in arrival order; the verdict is recomputed
            // cumulatively after each segment — the evolving clinical picture,
            // suggested questions, and the bells, as the consultation unfolds.
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let text = std::fs::read_to_string(&path)?;
            let enc = flag("--encounter").unwrap_or_else(|| "enc-copilot".to_string());
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| !l.trim().is_empty())
                .collect();
            let final_only = has("--final");
            // MitrX evidence-on-the-go: the guideline corpus is consulted after
            // every segment, so the literature surface evolves with the picture.
            let corpus = consultpack::gp_seed_corpus();
            let mut cumulative = String::new();
            let mut verdicts = Vec::new();
            let mut evidence_trail = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                if !cumulative.is_empty() {
                    cumulative.push(' ');
                }
                cumulative.push_str(line);
                let concepts = concept::extract_concepts(&cumulative);
                let retrieval = consultpack::retrieve_for_concepts(&concepts, &corpus, 3);
                evidence_trail.push((i + 1, retrieval));
                let v = copilot::compute_verdict(
                    &format!("cv-{:03}", i + 1),
                    &enc,
                    (i + 1) as u64,
                    &concepts,
                    &cumulative,
                    now_ns() + i as u64,
                );
                verdicts.push(v);
            }
            let show: Vec<&serde_json::Value> = if final_only {
                verdicts.iter().rev().take(1).collect()
            } else {
                verdicts.iter().collect()
            };
            for v in show {
                println!(
                    "== segment {} == bells={} suggestions={}",
                    v["segment_count"],
                    v["bell_count"],
                    v["suggested_questions"].as_array().map(|a| a.len()).unwrap_or(0)
                );
                let pic = &v["picture"];
                println!(
                    "  picture: +{:?} -{:?}",
                    pic["positive_symptoms"], pic["negated_symptoms"]
                );
                for b in v["bells"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  BELL [{}] {}: {}",
                        b["severity"].as_str().unwrap_or(""),
                        b["rule"].as_str().unwrap_or(""),
                        b["reason"].as_str().unwrap_or("")
                    );
                }
                for q in v["suggested_questions"]
                    .as_array()
                    .iter()
                    .flat_map(|a| a.iter())
                    .take(4)
                {
                    println!(
                        "  ask [{}]: {}",
                        q["criticality"].as_str().unwrap_or(""),
                        q["ask_text"].as_str().unwrap_or("")
                    );
                }
                let seg = v["segment_count"].as_u64().unwrap_or(0) as usize;
                if let Some((_, retrieval)) = evidence_trail.iter().find(|(s, _)| *s == seg) {
                    let hits: Vec<String> = retrieval["documents"]
                        .as_array()
                        .iter()
                        .flat_map(|a| a.iter())
                        .filter(|d| d["score"].as_i64().unwrap_or(0) > 0)
                        .map(|d| {
                            format!(
                                "{}({})",
                                d["doc_id"].as_str().unwrap_or("?"),
                                d["score"].as_i64().unwrap_or(0)
                            )
                        })
                        .collect();
                    if !hits.is_empty() {
                        println!("  evidence: {}", hits.join(" "));
                    }
                }
            }
            if let Some(last) = verdicts.last() {
                copilot::verify_verdict(last).map_err(anyhow::Error::msg)?;
                println!(
                    "final verdict sha256={} bells={}",
                    last["verdict_sha256"].as_str().unwrap_or(""),
                    last["bell_count"]
                );
                if has("--audit") {
                    let artifact = audit::build_audit(last, now_ns());
                    audit::verify_audit(&artifact, last).map_err(anyhow::Error::msg)?;
                    let cov = artifact["summary"]["coverage_milli"].as_u64().unwrap_or(0);
                    println!(
                        "audit: coverage={}.{}% omissions={} red-flag-omissions={} sha256={}",
                        cov / 10,
                        cov % 10,
                        artifact["omissions"].as_array().map(|a| a.len()).unwrap_or(0),
                        artifact["summary"]["red_flag_omissions"],
                        artifact["audit_sha256"].as_str().unwrap_or("")
                    );
                    let base = std::path::Path::new(&path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("consult");
                    let json_path = format!("{}-audit.json", base);
                    let html_path = format!("{}-audit.html", base);
                    std::fs::write(&json_path, serde_json::to_string_pretty(&artifact)?)?;
                    std::fs::write(&html_path, audit::render_audit_html(&artifact, last))?;
                    println!("audit written: {} {}", json_path, html_path);
                    if let Some((_, final_retrieval)) = evidence_trail.last() {
                        let ev_path = format!("{}-evidence.json", base);
                        std::fs::write(&ev_path, serde_json::to_string_pretty(final_retrieval)?)?;
                        println!("evidence pack written: {}", ev_path);
                    }
                }
            }
        }
                "radcheck" => {
            // radiology verification: single report (one file) or bundle
            // (directory of files named <yyyymmdd>-<key>.txt)
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let meta = std::fs::metadata(&path)?;
            if meta.is_dir() {
                let mut entries: Vec<_> = std::fs::read_dir(&path)?.filter_map(|e| e.ok()).collect();
                entries.sort_by_key(|e| e.file_name());
                let mut owned: Vec<(String, String, String)> = Vec::new();
                for e in entries {
                    let name = e.file_name().to_string_lossy().to_string();
                    if !name.ends_with(".txt") {
                        continue;
                    }
                    let stem = name.trim_end_matches(".txt");
                    let (date, key) = match stem.split_once('-') {
                        Some((d, k)) if d.len() == 8 => (format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]), k.to_string()),
                        _ => ("0000-00-00".to_string(), stem.to_string()),
                    };
                    let text = std::fs::read_to_string(e.path())?;
                    owned.push((date, key, text));
                }
                let br: Vec<radcheck::BundleReport> = owned
                    .iter()
                    .map(|(d, k, t)| radcheck::BundleReport { report_key: k, date_key: d, text: t })
                    .collect();
                let v = radcheck::verify_bundle("bundle-cli", &br, now_ns());
                println!(
                    "bundle: reports={} cross-findings={} bells={} sha256={}",
                    v["report_count"],
                    v["cross_document_findings"].as_array().map(|a| a.len()).unwrap_or(0),
                    v["bell_count"],
                    v["verdict_sha256"].as_str().unwrap_or("")
                );
                for f in v["cross_document_findings"].as_array().iter().flat_map(|a| a.iter()) {
                    println!("  [{}] {}", f["check"].as_str().unwrap_or(""), serde_json::to_string(f).unwrap_or_default());
                }
                for b in v["bells"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  BELL [{}] {}: {}",
                        b["severity"].as_str().unwrap_or(""),
                        b["rule"].as_str().unwrap_or(""),
                        b["reason"].as_str().unwrap_or("")
                    );
                }
            } else {
                let text = std::fs::read_to_string(&path)?;
                let key = flag("--report").unwrap_or_else(|| "rep-001".to_string());
                let v = radcheck::compute_rad_verdict("rv-001", &key, &text, now_ns());
                radcheck::verify_rad_verdict(&v, &text).map_err(anyhow::Error::msg)?;
                println!(
                    "radcheck: nodules={} bells={} sha256={}",
                    v["nodules_extracted"].as_array().map(|a| a.len()).unwrap_or(0),
                    v["bell_count"],
                    v["verdict_sha256"].as_str().unwrap_or("")
                );
                for c in v["guideline_concordance"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  concordance [{}]: {}um nodule, {} risk — required {} months, stated {} — {}",
                        c["guideline"].as_str().unwrap_or(""),
                        c["nodule_size_um"].as_u64().unwrap_or(0),
                        c["risk_class"].as_str().unwrap_or(""),
                        c["required_window_months"],
                        c["stated_followup_months"],
                        c["verdict"].as_str().unwrap_or("")
                    );
                }
                for b in v["bells"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  BELL [{}] {}: {}",
                        b["severity"].as_str().unwrap_or(""),
                        b["rule"].as_str().unwrap_or(""),
                        b["reason"].as_str().unwrap_or("")
                    );
                }
            }
        }
        "triage" => {
            // emergency triage verification: NEWS2 recompute + sepsis-window arithmetic
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let text = std::fs::read_to_string(&path)?;
            let record: serde_json::Value = serde_json::from_str(&text)?;
            let key = flag("--record").unwrap_or_else(|| "rec-001".to_string());
            let v = triage::verify_triage(&key, &record, now_ns());
            triage::verify_triage_verdict(&v, &record).map_err(anyhow::Error::msg)?;
            println!(
                "triage: bells={} sha256={}",
                v["bell_count"],
                v["verdict_sha256"].as_str().unwrap_or("")
            );
            for c in v["checks"].as_array().iter().flat_map(|a| a.iter()) {
                println!("  [{}] {}", c["check"].as_str().unwrap_or(""), serde_json::to_string(c).unwrap_or_default());
            }
            for s in v["sepsis_six"].as_array().iter().flat_map(|a| a.iter()) {
                println!(
                    "  sepsis [{}]: {} ({}s of {}s)",
                    s["intervention"].as_str().unwrap_or(""),
                    s["verdict"].as_str().unwrap_or(""),
                    s["elapsed_seconds"],
                    s["window_seconds"]
                );
            }
            for b in v["bells"].as_array().iter().flat_map(|a| a.iter()) {
                println!(
                    "  BELL [{}] {}: {}",
                    b["severity"].as_str().unwrap_or(""),
                    b["rule"].as_str().unwrap_or(""),
                    b["reason"].as_str().unwrap_or("")
                );
            }
        }
        "edcopilot" => {
            // streaming ED companion: JSONL events in nondecreasing ts order.
            // Local policy packs are optional and committed into every snapshot.
            let path = args.get(1).cloned().unwrap_or_else(|| usage());
            let text = std::fs::read_to_string(&path)?;
            let mut events = Vec::new();
            for (i, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                events.push(serde_json::from_str(line).map_err(|e| anyhow::anyhow!("event line {}: {}", i + 1, e))?);
            }
            let policy = match flag("--policy") {
                Some(p) => serde_json::from_str(&std::fs::read_to_string(p)?)?,
                None => edpack::default_policy(),
            };
            let encounter = flag("--encounter").unwrap_or_else(|| "ed-001".to_string());
            let snapshots = edcopilot::replay_ed(&events, &policy).map_err(anyhow::Error::msg)?;
            let audit = edcopilot::build_ed_audit(&encounter, &snapshots);
            edcopilot::verify_ed_audit(&audit, &events, &policy).map_err(anyhow::Error::msg)?;
            let show: Vec<&serde_json::Value> = if has("--final") {
                snapshots.iter().rev().take(1).collect()
            } else {
                snapshots.iter().collect()
            };
            for s in show {
                let presentations: Vec<&str> = s["state"]["presentations"]
                    .as_object()
                    .map(|m| m.keys().map(String::as_str).collect())
                    .unwrap_or_default();
                println!(
                    "== event {} ts={} == presentations={:?} actions={} bells={}",
                    s["event_count"],
                    s["ts"],
                    presentations,
                    s["suggested_actions"].as_array().map(|a| a.len()).unwrap_or(0),
                    s["bell_count"]
                );
                for score in s["scores"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  score {}={} [{}] {}",
                        score["score_id"].as_str().unwrap_or(""),
                        score["computed"],
                        score["band"].as_str().unwrap_or(""),
                        score["verdict"].as_str().unwrap_or("")
                    );
                }
                for action in s["suggested_actions"].as_array().iter().flat_map(|a| a.iter()).take(5) {
                    println!(
                        "  next [{}] {} / {}",
                        action["criticality"].as_str().unwrap_or(""),
                        action["protocol_id"].as_str().unwrap_or(""),
                        action["item_id"].as_str().unwrap_or("")
                    );
                }
                for b in s["bells"].as_array().iter().flat_map(|a| a.iter()) {
                    println!(
                        "  BELL [{}] {}: {}",
                        b["severity"].as_str().unwrap_or(""),
                        b["rule"].as_str().unwrap_or(""),
                        b["reason"].as_str().unwrap_or("")
                    );
                }
            }
            if let Some(last) = snapshots.last() {
                println!(
                    "ED audit sha256={} events={} bells-total={} memory-a={}",
                    audit["audit_sha256"].as_str().unwrap_or(""),
                    last["event_count"],
                    audit["bell_history"].as_array().map(|a| a.len()).unwrap_or(0),
                    last["memory_a"]["event_head_sha256"].as_str().unwrap_or("")
                );
                if let Some(out) = flag("--out") {
                    let path = format!("{}.json", out);
                    std::fs::write(&path, serde_json::to_string_pretty(&audit)?)?;
                    println!("ED audit written: {}", path);
                }
            }
        }
        "ingest" => {
            // EHR adapter layer: normalize HL7v2 / FHIR R4 / CSV input into
            // the canonical JSONL event stream the companions consume.
            // Nothing interpreted, malformed input rejected loudly.
            let format = flag("--format").unwrap_or_else(|| usage());
            let inp = flag("--in").unwrap_or_else(|| usage());
            let text = std::fs::read_to_string(&inp)
                .map_err(|e| anyhow::anyhow!("cannot read {inp}: {e}"))?;
            let map = match flag("--map") {
                Some(p) => {
                    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&p)?)?;
                    ingest::CodeMap::from_json(&v).map_err(anyhow::Error::msg)?
                }
                None => ingest::CodeMap::default_pilot(),
            };
            let strict = has("--strict");
            let (events, stats) = match format.as_str() {
                "hl7v2" => ingest::parse_hl7v2(&text, &map, strict).map_err(anyhow::Error::msg)?,
                "fhir" => ingest::parse_fhir(&text, &map, strict).map_err(anyhow::Error::msg)?,
                "csv" => ingest::parse_csv(&text, &map, strict).map_err(anyhow::Error::msg)?,
                other => {
                    eprintln!("unknown --format '{other}' (expected hl7v2|fhir|csv)");
                    usage();
                }
            };
            let mut out_text = String::new();
            for ev in &events {
                out_text.push_str(&serde_json::to_string(ev)?);
                out_text.push('\n');
            }
            match flag("--out") {
                Some(p) => {
                    std::fs::write(&p, &out_text)?;
                    println!("wrote {} events -> {}", events.len(), p);
                }
                None => print!("{out_text}"),
            }
            eprintln!(
                "ingest: {} events, {} skipped-unknown-code, {} skipped-nonnumeric{}",
                stats.events, stats.skipped_unknown, stats.skipped_nonnumeric,
                if strict { " (strict)" } else { "" }
            );
        }
        _ => usage(),
    }
    Ok(())
}

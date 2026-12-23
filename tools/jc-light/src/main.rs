//! jc-light — the tier-2 light client. Follows finality certificates only,
//! verifies every one independently against the public committee trust root,
//! and keeps a hash-chained journal of everything it accepted. No state
//! execution, no mempool, no P2P membership. A Pi 5 is enough.
//!
//! Spec: docs/JC-LIGHT-CLIENT-SPEC.md. Failure posture: a verification
//! failure is loud fatal evidence, never a skip; transient endpoint/network
//! failure retries with backoff.

mod client;
mod config;
mod journal;
mod merkle;
mod prove;
#[cfg(test)]
mod testkit;
mod verify;

use anyhow::Result;
use client::Pool;
use config::Config;
use journal::Journal;
use std::time::Duration;
use tracing::{error, info, warn};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let get = |flag: &str| -> Option<String> {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    match cmd {
        "run" => {
            let cfg = Config::load(&required(&get, "--config")?)?;
            cfg.validate_network()?;
            run_follow(cfg).await
        }
        "once" => {
            let cfg = Config::load(&required(&get, "--config")?)?;
            cfg.validate_network()?;
            let height: u64 = required(&get, "--height")?.parse()?;
            let verifiers = verify::build_verifiers(&cfg)?;
            let pool = Pool::new(cfg.endpoints.clone(), cfg.min_endpoint_agree);
            let rec = pool.block_at(height).await?;
            verify::check_record(verify::verifier_at(&verifiers, height)?, height, &rec)?;
            info!(height, "finality record verifies");
            Ok(())
        }
        "prove" => {
            let cfg = Config::load(&required(&get, "--config")?)?;
            cfg.validate_network()?;
            let key = hex::decode(required(&get, "--key")?)?;
            let out = required(&get, "--out")?;
            let pool = Pool::new(cfg.endpoints.clone(), cfg.min_endpoint_agree);
            let bundle = prove::build_bundle(&pool, &cfg.chain_id, key).await?;
            std::fs::write(&out, serde_json::to_string_pretty(&bundle)?)?;
            // Self-check before handing the artifact out.
            let verifiers = verify::build_verifiers(&cfg)?;
            bundle.verify(
                verify::verifier_at(&verifiers, bundle.record_height)?,
                &cfg.chain_id,
            )?;
            info!(
                out,
                state_height = bundle.state_height,
                "evidence bundle written and self-verified"
            );
            Ok(())
        }
        "verify-bundle" => {
            // Offline by design: no endpoints required, no network touched.
            let cfg = Config::load(&required(&get, "--config")?)?;
            let file = required(&get, "--file")?;
            let bundle: prove::EvidenceBundle =
                serde_json::from_str(&std::fs::read_to_string(&file)?)?;
            let verifiers = verify::build_verifiers(&cfg)?;
            bundle.verify(
                verify::verifier_at(&verifiers, bundle.record_height)?,
                &cfg.chain_id,
            )?;
            info!(
                file,
                state_height = bundle.state_height,
                "evidence bundle verifies offline"
            );
            Ok(())
        }
        "committee" => {
            let endpoint = required(&get, "--endpoint")?;
            let pool = Pool::new(vec![endpoint], 1);
            let resp = pool.committee().await?;
            println!("chain_id: {}", resp.chain_id);
            println!("activation_height: {}", resp.activation_height);
            for m in resp.members {
                println!(
                    "signer_index={} ed25519={} mayo={}",
                    m.signer_index,
                    hex::encode(&m.ed25519_pubkey),
                    if m.mayo_pubkey.is_empty() {
                        "-".to_string()
                    } else {
                        hex::encode(&m.mayo_pubkey)
                    }
                );
            }
            Ok(())
        }
        _ => {
            eprintln!(
                "jc-light — independent certificate-following verifier\n\
                 \n\
                 run            --config <file>                 follow + verify every finalized height\n\
                 once           --config <file> --height <n>   verify one finality record\n\
                 prove          --config <file> --key <hex> --out <file>\n\
                 \x20                                               build + self-verify an evidence bundle\n\
                 verify-bundle  --config <file> --file <file>   offline third-party bundle verification\n\
                 committee      --endpoint <url>                print the active committee (RPC probe)\n"
            );
            Ok(())
        }
    }
}

fn required(get: &dyn Fn(&str) -> Option<String>, flag: &str) -> Result<String> {
    get(flag).ok_or_else(|| anyhow::anyhow!("missing required flag {flag}"))
}

async fn run_follow(cfg: Config) -> Result<()> {
    let verifiers = verify::build_verifiers(&cfg)?;
    let pool = Pool::new(cfg.endpoints.clone(), cfg.min_endpoint_agree);
    let mut journal = Journal::open(&cfg.journal_dir)?;
    let mut next = match (&journal.last, cfg.start_height) {
        (Some(last), _) => last.height + 1,
        (None, h) if h > 0 => h,
        (None, _) => pool.latest_height().await?,
    };
    info!(
        chain_id = %cfg.chain_id,
        generations = verifiers.len(),
        endpoints = cfg.endpoints.len(),
        min_agree = cfg.min_endpoint_agree,
        resume_height = next,
        journal = %format!("{}/verified.jsonl", cfg.journal_dir),
        "jc-light: verification starts"
    );

    loop {
        let target = match pool.latest_height().await {
            Ok(h) => h,
            Err(e) => {
                warn!(error = %e, "no endpoint reachable — retrying in 5s");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        while next <= target {
            let rec = pool.block_at(next).await.unwrap_or_else(|e| {
                error!(height = next, error = %e, "FATAL: could not obtain an agreed finality record");
                std::process::exit(2);
            });
            let verifier = match verify::verifier_at(&verifiers, next) {
                Ok(v) => v,
                Err(e) => {
                    error!(
                        height = next,
                        error = %e,
                        "FATAL: trust root does not cover this height — fix the config, \
                         do not skip"
                    );
                    std::process::exit(2);
                }
            };
            if let Err(e) = verify::check_record(verifier, next, &rec) {
                error!(
                    height = next,
                    error = %e,
                    "FATAL: finality verification failed — this is evidence, not a skip; \
                     journal preserved for forensics"
                );
                std::process::exit(2);
            }
            let digest: [u8; 32] = {
                use sha2::{Digest, Sha256};
                Sha256::digest(&rec.payload_bytes).into()
            };
            let fp = slay3rd::finality::cert_fingerprint(&rec.certificate_bytes);
            let signers = slay3rd::finality::cert_signer_bitmap(&rec.certificate_bytes)
                .map(|(s, n, _)| format!("{s}/{n}"))
                .unwrap_or_else(|| "?".to_string());
            journal.append(next, &digest, &fp, &signers)?;
            if next % 100 == 0 || next == target {
                info!(height = next, cert_fp = %fp, signers = %signers, "verified");
            }
            next += 1;
        }
        tokio::time::sleep(Duration::from_millis(cfg.poll_interval_ms)).await;
    }
}

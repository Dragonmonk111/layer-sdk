//! Append-only, hash-chained journal of independently verified heights.
//! Each entry commits to its predecessor, so a jc-light journal is itself a
//! portable, tamper-evident receipt of what this verifier saw and accepted.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JournalEntry {
    pub height: u64,
    pub payload_digest_hex: String,
    pub cert_fingerprint: String,
    pub signers: String,
    pub prev_hash_hex: String,
    pub entry_hash_hex: String,
}

pub struct Journal {
    path: PathBuf,
    pub last: Option<JournalEntry>,
}

impl Journal {
    pub fn open(dir: &str) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating journal dir {dir}"))?;
        let path = Path::new(dir).join("verified.jsonl");
        let mut journal = Journal { path, last: None };
        if journal.path.exists() {
            journal.load_and_validate()?;
        }
        Ok(journal)
    }

    fn hash_entry(prev: &str, height: u64, payload_digest_hex: &str) -> String {
        let mut h = Sha256::new();
        h.update(hex::decode(prev).unwrap_or_default());
        h.update(height.to_be_bytes());
        h.update(hex::decode(payload_digest_hex).unwrap_or_default());
        hex::encode(h.finalize())
    }

    fn load_and_validate(&mut self) -> Result<()> {
        let text = std::fs::read_to_string(&self.path)?;
        let mut prev = "0".repeat(64);
        let mut expected_height = None;
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let entry: JournalEntry =
                serde_json::from_str(line).with_context(|| format!("journal line {}", i + 1))?;
            if entry.prev_hash_hex != prev {
                bail!("journal chain broken at line {}: prev hash mismatch", i + 1);
            }
            if let Some(h) = expected_height {
                if entry.height != h {
                    bail!(
                        "journal height discontinuity at line {}: {}",
                        i + 1,
                        entry.height
                    );
                }
            }
            let expect = Self::hash_entry(&prev, entry.height, &entry.payload_digest_hex);
            if entry.entry_hash_hex != expect {
                bail!("journal entry hash mismatch at line {}", i + 1);
            }
            prev = entry.entry_hash_hex.clone();
            expected_height = Some(entry.height + 1);
            self.last = Some(entry);
        }
        Ok(())
    }

    pub fn append(
        &mut self,
        height: u64,
        payload_digest: &[u8],
        cert_fingerprint: &str,
        signers: &str,
    ) -> Result<()> {
        if let Some(last) = &self.last {
            if height != last.height + 1 {
                bail!(
                    "refusing non-sequential journal append: {height} after {}",
                    last.height
                );
            }
        }
        let prev = self
            .last
            .as_ref()
            .map(|e| e.entry_hash_hex.clone())
            .unwrap_or_else(|| "0".repeat(64));
        let payload_digest_hex = hex::encode(payload_digest);
        let entry_hash_hex = Self::hash_entry(&prev, height, &payload_digest_hex);
        let entry = JournalEntry {
            height,
            payload_digest_hex,
            cert_fingerprint: cert_fingerprint.to_string(),
            signers: signers.to_string(),
            prev_hash_hex: prev,
            entry_hash_hex,
        };
        let line = serde_json::to_string(&entry)? + "\n";
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(line.as_bytes())?;
        f.sync_all()?;
        self.last = Some(entry);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_chain_roundtrip_and_tamper_detection() {
        let dir = std::env::temp_dir().join(format!("jc-light-test-{}", std::process::id()));
        let dir_s = dir.to_string_lossy().to_string();
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut j = Journal::open(&dir_s).unwrap();
            j.append(10, &[1u8; 32], "aa", "9/12").unwrap();
            j.append(11, &[2u8; 32], "bb", "9/12").unwrap();
            assert!(j.append(13, &[3u8; 32], "cc", "9/12").is_err());
        }
        {
            let j = Journal::open(&dir_s).unwrap();
            assert_eq!(j.last.unwrap().height, 11);
        }
        // Tamper with the stored payload digest of the first entry.
        let path = dir.join("verified.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let tampered = text.replace(&hex::encode([1u8; 32]), &hex::encode([9u8; 32]));
        std::fs::write(&path, tampered).unwrap();
        assert!(Journal::open(&dir_s).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

//! Configuration for jc-light. All trust material is PUBLIC ceremony output:
//! the BLS sharing polynomial (group trust root), the ordered Ed25519
//! participant keys (certificate-bitmap order), and the MAYO public keys.
//! No private key material of any kind is read or required.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitteeConfig {
    /// First height this generation finalizes. The generation with the
    /// greatest activation_height <= H governs records at height H; a
    /// reshare cutover is survived by adding the new generation here.
    #[serde(default)]
    pub activation_height: u64,
    /// BLS sharing polynomial, hex-encoded (public ceremony artifact; the
    /// IBC trust root — constant across reshares that preserve the group key).
    pub sharing_hex: String,
    /// Quorum of valid signatures a certificate must carry (BLS threshold and
    /// MAYO quorum are equal by construction in slay3rd).
    pub threshold_required: u32,
    /// Full 32-byte Ed25519 public keys, hex. Order is irrelevant on input:
    /// the verifier sorts binary to obtain certificate-bitmap order.
    pub participants_ed25519_hex: Vec<String>,
    /// MAYO2 public keys, hex, PAIRWISE aligned with
    /// `participants_ed25519_hex` (same index = same validator; the pair
    /// order itself is free — verifier construction sorts pairs into
    /// certificate-bitmap order, exactly like slay3rd).
    /// Empty for classical-only committees.
    #[serde(default)]
    pub mayo_public_keys_hex: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub chain_id: String,
    /// gRPC endpoints of full nodes / observers, e.g. "http://51.195.201.74:9090".
    /// Optional: offline operation (verify-bundle) needs no endpoints.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    /// Minimum number of endpoints that must serve byte-identical
    /// proposal+payload for a height before it is accepted (donor-quorum
    /// model: a lying endpoint is detected, not trusted). Certificate bytes
    /// are excluded from agreement — seats legitimately serve different
    /// valid certificates for the same height (first-quorum assembly).
    #[serde(default = "default_agree")]
    pub min_endpoint_agree: usize,
    #[serde(default = "default_poll_ms")]
    pub poll_interval_ms: u64,
    /// First height to verify when the journal is empty. 0 = start at the
    /// current network tip (recommended for workstation deployments).
    #[serde(default)]
    pub start_height: u64,
    #[serde(default = "default_journal_dir")]
    pub journal_dir: String,
    /// Committee generations, any order on input.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committees: Vec<CommitteeConfig>,
    /// Legacy single-committee key — treated as one generation (its own
    /// activation_height, defaulting to 0). Prefer `committees` in new configs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committee: Option<CommitteeConfig>,
}

fn default_agree() -> usize {
    1
}
fn default_poll_ms() -> u64 {
    2000
}
fn default_journal_dir() -> String {
    "jc-light-data".to_string()
}

impl Config {
    pub fn load(path: &str) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {path}"))?;
        let cfg: Config = serde_json::from_str(&text).with_context(|| format!("parsing {path}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// All committee generations — the legacy `committee` key plus
    /// `committees` — sorted by activation height.
    pub fn generations(&self) -> Vec<&CommitteeConfig> {
        let mut out: Vec<&CommitteeConfig> = self.committees.iter().collect();
        if let Some(c) = &self.committee {
            out.push(c);
        }
        out.sort_by_key(|c| c.activation_height);
        out
    }

    /// Offline-safe invariants: trust material well-formed, no network
    /// requirements. Commands that use the network must additionally call
    /// `validate_network`.
    pub fn validate(&self) -> Result<()> {
        if self.chain_id.is_empty() {
            bail!("chain_id must not be empty");
        }
        let gens = self.generations();
        if gens.is_empty() {
            bail!("at least one committee generation is required");
        }
        let mut activations = std::collections::BTreeSet::new();
        for gen in gens {
            if !activations.insert(gen.activation_height) {
                bail!(
                    "duplicate committee generation activation height {}",
                    gen.activation_height
                );
            }
            validate_committee(gen)?;
        }
        Ok(())
    }

    /// Endpoint invariants for commands that talk to the network
    /// (run / once / prove). verify-bundle is offline and must not require them.
    pub fn validate_network(&self) -> Result<()> {
        if self.endpoints.is_empty() {
            bail!("at least one gRPC endpoint is required for network operation");
        }
        if self.min_endpoint_agree == 0 || self.min_endpoint_agree > self.endpoints.len() {
            bail!(
                "min_endpoint_agree ({}) must be in 1..={} (endpoint count)",
                self.min_endpoint_agree,
                self.endpoints.len()
            );
        }
        Ok(())
    }
}

fn validate_committee(c: &CommitteeConfig) -> Result<()> {
    let n = c.participants_ed25519_hex.len();
    if n == 0 {
        bail!("committee has zero participants");
    }
    if c.threshold_required == 0 || c.threshold_required as usize > n {
        bail!("threshold_required must be in 1..={n}");
    }
    for k in &c.participants_ed25519_hex {
        let bytes = hex::decode(k).context("participant key is not valid hex")?;
        if bytes.len() != 32 {
            bail!(
                "participant Ed25519 keys must be 32 bytes, got {}",
                bytes.len()
            );
        }
    }
    if !c.mayo_public_keys_hex.is_empty() && c.mayo_public_keys_hex.len() != n {
        bail!("MAYO key table must have exactly one key per participant ({n})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn committee() -> CommitteeConfig {
        CommitteeConfig {
            activation_height: 0,
            sharing_hex: "00".into(),
            threshold_required: 1,
            participants_ed25519_hex: vec!["11".repeat(32)],
            mayo_public_keys_hex: vec![],
        }
    }

    fn base() -> Config {
        Config {
            chain_id: "test-1".into(),
            endpoints: vec!["http://127.0.0.1:9090".into()],
            min_endpoint_agree: 1,
            poll_interval_ms: 2000,
            start_height: 0,
            journal_dir: "jc-light-data".into(),
            committees: vec![],
            committee: Some(committee()),
        }
    }

    #[test]
    fn valid_config_passes() {
        let c = base();
        assert!(c.validate().is_ok());
        assert!(c.validate_network().is_ok());
    }

    #[test]
    fn agree_bound_is_enforced() {
        let mut c = base();
        c.min_endpoint_agree = 2;
        assert!(c.validate_network().is_err());
    }

    #[test]
    fn participant_keys_must_be_32_bytes() {
        let mut c = base();
        // 20-byte prefixes (as used in peer display names) are NOT full keys.
        c.committee.as_mut().unwrap().participants_ed25519_hex = vec!["11".repeat(20)];
        assert!(c.validate().is_err());
    }

    #[test]
    fn mayo_table_must_match_participant_count() {
        let mut c = base();
        c.committee.as_mut().unwrap().mayo_public_keys_hex = vec!["00".into(), "00".into()];
        assert!(c.validate().is_err());
    }

    #[test]
    fn legacy_committee_key_is_one_generation() {
        let c = base();
        let gens = c.generations();
        assert_eq!(gens.len(), 1);
        assert_eq!(gens[0].activation_height, 0);
    }

    #[test]
    fn generations_sort_by_activation_height() {
        let mut c = base();
        c.committee = None;
        let mut hi = committee();
        hi.activation_height = 100;
        let lo = committee();
        c.committees = vec![hi, lo];
        let gens = c.generations();
        assert_eq!(gens.len(), 2);
        assert_eq!(gens[0].activation_height, 0);
        assert_eq!(gens[1].activation_height, 100);
        assert!(c.validate().is_ok());
    }

    #[test]
    fn duplicate_activation_heights_are_rejected() {
        let mut c = base();
        // Legacy key defaults to activation 0; an explicit generation at 0
        // collides with it.
        c.committees = vec![committee()];
        assert!(c.validate().is_err());
    }

    #[test]
    fn missing_committee_material_is_rejected() {
        let mut c = base();
        c.committee = None;
        assert!(c.validate().is_err());
    }

    #[test]
    fn empty_endpoints_are_valid_offline_but_not_for_network() {
        let mut c = base();
        c.endpoints = vec![];
        assert!(c.validate().is_ok());
        assert!(c.validate_network().is_err());
    }

    #[test]
    fn legacy_json_shape_still_parses() {
        // Pre-generations config: single `committee` object, no `committees`.
        let json = format!(
            r#"{{
                "chain_id": "test-1",
                "endpoints": ["http://127.0.0.1:9090"],
                "committee": {{
                    "sharing_hex": "00",
                    "threshold_required": 1,
                    "participants_ed25519_hex": ["{}"]
                }}
            }}"#,
            "11".repeat(32)
        );
        let c: Config = serde_json::from_str(&json).unwrap();
        c.validate().unwrap();
        assert_eq!(c.generations().len(), 1);
    }
}

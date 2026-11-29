//! One-shot storage rewrite for the `juno1…` → `jclaw1…` cutover (rc21).
//!
//! Deployed contracts store `Addr` values as bech32 STRINGS and compare them
//! against `info.sender`/`env.contract.address`, which the keeper now renders
//! with the `jclaw` HRP. Several of those contracts cannot be fixed by
//! migrate/redeploy at all (root: no migrate export and no wasmd admin;
//! cw20_base/cw20_stake: no migrate and balance KEYS embed the string), so the
//! upgrade rewrites the strings in place: every valid `juno1…`/`junoclaw1…`
//! substring in both keys and values of the `wasm` namespace is replaced by
//! the same account bytes re-encoded under `jclaw`.
//!
//! The pass runs inside `finalize_block` at `BECH32_REENCODE_HEIGHT` so it
//! lands in one deterministic, consensus-visible commit — every seat applies
//! the same rewrite to identical state at the same height. It is
//! checksum-validated (`AccountId::parse_string`), idempotent (nothing left to
//! rewrite on a second pass), and marker-recorded in the app namespace.

use cosmwasm_std::Order;
use tracing::info;

use layer_std::{AccountId, GasMeter};
use layer_storage::{prefixed, prefixed_read, ReadonlyStorage, Storage};

use crate::error::PulsarResult;
use crate::app::NAMESPACE_APP;

use super::keeper::NAMESPACE_WASM;

/// Height at which the rewrite executes. `0` disables the pass entirely —
/// set this to the announced rc21 window height before cutting the binary
/// so every seat runs it in the same block.
///
/// rc21 g1 window: announced Sun 29 Nov ~17:55-18:10 UTC. Tip was
/// ~9,560,300 at 22:33Z Nov 28 running ~3.1 blk/s (stall tail present);
/// H lands ~18:10Z if the rate holds, hours earlier if stalls clear —
/// operators must roll TONIGHT.
pub const BECH32_REENCODE_HEIGHT: u64 = 9_780_000;

/// Marker key (app namespace): records the height the pass ran. Non-`_`
/// prefixed so it is tracked in the state root like ordinary app data.
const MARKER_KEY: &[u8] = b"bech32_reencode_v1";

/// Legacy HRPs whose spellings get rewritten to the canonical encoding.
/// Order matters: longest first so `junoclaw1` isn't partially matched.
const LEGACY_HRPS: [&str; 2] = ["junoclaw1", "juno1"];

/// bech32 data-part charset (everything after the `1` separator).
const BECH32_CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

/// bech32 data-part lengths for the supported account widths
/// (20-byte → 38 chars, 32-byte → 58 chars). Longest tried first.
const ADDR_DATA_LENS: [usize; 2] = [58, 38];

/// True once the migration marker is committed in the app namespace.
/// Checked at startup (`load_from_storage`) so a seat that syncs or
/// restarts past the cutover height comes up in jclaw mode.
pub(crate) fn already_migrated(
    store: &dyn ReadonlyStorage,
    meter: &GasMeter,
) -> layer_std::GasResult<bool> {
    Ok(store.get(meter, MARKER_KEY)?.is_some())
}

#[derive(Debug, Default)]
pub struct ReencodeStats {
    pub keys_rewritten: u64,
    pub values_rewritten: u64,
    pub addrs_reencoded: u64,
}

/// Execute the rewrite against a block writer. Caller must have already
/// gated on `BECH32_REENCODE_HEIGHT`; this fn additionally skips if the
/// marker is already present (e.g. re-executed block / replay).
pub fn run<S: Storage + ReadonlyStorage>(
    storage: &mut S,
    height: u64,
) -> PulsarResult<ReencodeStats> {
    let meter = GasMeter::infinite();
    // The cutover flips in THIS block: from here on the chain encodes
    // `jclaw1` and accepts all three HRPs. Must happen before the rewrite
    // (canonical re-encoding) and before this block's txs execute.
    layer_std::set_jclaw_mode(true);
    {
        let app = prefixed_read(storage, NAMESPACE_APP);
        if already_migrated(&app, &meter)? {
            info!("bech32 reencode: marker present, skipping");
            return Ok(ReencodeStats::default());
        }
    }

    // Collect everything under the wasm namespace — contract KV plus the
    // code/contract tables. A valid bech32 address (>=43 chars) can only
    // appear where address strings were actually stored, so rewriting all
    // matching substrings is uniformly correct.
    let entries: Vec<_> = {
        let wasm = prefixed_read(storage, NAMESPACE_WASM);
        let iter = wasm.range(&meter, None, None, Order::Ascending)?;
        iter.collect::<Result<_, _>>()?
    };

    let mut stats = ReencodeStats::default();
    {
        let mut wasm = prefixed(storage, NAMESPACE_WASM);
        for (key, value) in entries {
            let (new_key, k_addrs) = reencode(&key);
            let (new_value, v_addrs) = reencode(&value);
            stats.addrs_reencoded += k_addrs + v_addrs;
            if new_key != key {
                wasm.remove(&meter, &key)?;
                wasm.set(&meter, &new_key, &new_value)?;
                stats.keys_rewritten += 1;
            } else if new_value != value {
                wasm.set(&meter, &key, &new_value)?;
            }
            if new_value != value {
                stats.values_rewritten += 1;
            }
        }
    }

    let mut app = prefixed(storage, NAMESPACE_APP);
    app.set(&meter, MARKER_KEY, &height.to_be_bytes())?;
    info!(
        height,
        keys = stats.keys_rewritten,
        values = stats.values_rewritten,
        addrs = stats.addrs_reencoded,
        "bech32 reencode: wasm storage rewritten juno->jclaw"
    );
    Ok(stats)
}

/// Replace every legacy-HRP address substring in `buf` with its canonical
/// `jclaw1` encoding. Returns the rewritten buffer and the number of
/// addresses re-encoded.
fn reencode(buf: &[u8]) -> (Vec<u8>, u64) {
    let mut out = Vec::with_capacity(buf.len() + 8);
    let mut addrs = 0u64;
    let mut i = 0;
    while i < buf.len() {
        match match_legacy(buf, i) {
            Some((addr_len, canonical)) => {
                out.extend_from_slice(canonical.as_bytes());
                i += addr_len;
                addrs += 1;
            }
            None => {
                out.push(buf[i]);
                i += 1;
            }
        }
    }
    (out, addrs)
}

/// If `buf[i..]` begins with a legacy-HRP address whose checksum validates,
/// return its byte length and canonical `jclaw1` string.
fn match_legacy(buf: &[u8], i: usize) -> Option<(usize, String)> {
    for hrp in LEGACY_HRPS {
        let hrp = hrp.as_bytes();
        if !buf[i..].starts_with(hrp) {
            continue;
        }
        let data_start = i + hrp.len();
        let run_len = buf[data_start..]
            .iter()
            .take_while(|&&b| BECH32_CHARSET.contains(&b))
            .count();
        for data_len in ADDR_DATA_LENS {
            if run_len < data_len {
                continue;
            }
            let end = data_start + data_len;
            let Ok(candidate) = std::str::from_utf8(&buf[i..end]) else {
                continue;
            };
            if let Ok(account) = AccountId::parse_string(candidate) {
                return Some((end - i, account.to_string()));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use layer_std::AccountId;

    fn addr(hrp: &str, bytes: &[u8]) -> String {
        use bech32::{ToBase32, Variant};
        bech32::encode(
            hrp,
            bytes.to_base32(),
            Variant::Bech32,
        )
        .unwrap()
    }

    #[test]
    fn reencodes_juno_in_json_value() {
        layer_std::set_jclaw_mode(true);
        let raw = [7u8; 20];
        let juno = addr("juno", &raw);
        let jclaw = addr("jclaw", &raw);
        let input = format!("{{\"admin\":\"{}\",\"memo\":\"pay {}\"}}", juno, juno);
        let (out, n) = reencode(input.as_bytes());
        let out = String::from_utf8(out).unwrap();
        assert_eq!(n, 2);
        assert!(out.contains(&jclaw));
        assert!(!out.contains(&juno));
    }

    #[test]
    fn leaves_plain_text_and_bad_checksum_alone() {
        layer_std::set_jclaw_mode(true);
        let input = b"juno1notarealaddress nope juno1!!!".to_vec();
        let (out, n) = reencode(&input);
        assert_eq!(n, 0);
        assert_eq!(out, input);
    }

    #[test]
    fn leaves_canonical_hrp_alone() {
        layer_std::set_jclaw_mode(true);
        let jclaw = addr("jclaw", &[9u8; 20]);
        let (out, n) = reencode(jclaw.as_bytes());
        assert_eq!(n, 0);
        assert_eq!(out, jclaw.as_bytes());
    }

    #[test]
    fn handles_junoclaw_and_32byte() {
        layer_std::set_jclaw_mode(true);
        let raw = [3u8; 32];
        let junoclaw = addr("junoclaw", &raw);
        let jclaw = addr("jclaw", &raw);
        let (out, n) = reencode(junoclaw.as_bytes());
        assert_eq!(n, 1);
        assert_eq!(out, jclaw.as_bytes());
    }

    #[test]
    fn adjacent_and_key_embedded() {
        layer_std::set_jclaw_mode(true);
        let raw = [5u8; 20];
        let juno = addr("juno", &raw);
        let jclaw = addr("jclaw", &raw);
        let input = format!("balances{}{}", juno, juno);
        let (out, n) = reencode(input.as_bytes());
        assert_eq!(n, 2);
        assert_eq!(String::from_utf8(out).unwrap(), format!("balances{}{}", jclaw, jclaw));
        // sanity: parse result matches AccountId
        assert_eq!(
            AccountId::parse_string(&juno).unwrap().to_string(),
            jclaw
        );
    }
}

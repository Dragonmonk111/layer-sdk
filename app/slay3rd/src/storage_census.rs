//! Native storage census — RC22 "forecast metrics native".
//!
//! The python forecast tool (`tools/jc-storage-forecast.py`) answered storage
//! questions from OUTSIDE the node; this module answers them from inside.
//! Every CENSUS_INTERVAL the task walks `data_dir`, classifies bytes into the
//! same bucket taxonomy as the python tool (logs / journals / state /
//! finality / other), persists a tiny history file in the SAME format
//! (`.jc-storage-history.json` — interoperable with the external tool), and
//! emits one compact log line with per-bucket sizes and the measured growth
//! rate. Operators and jc-status scrape the log line; no external tooling
//! required on the host.
//!
//! Cost discipline: the walk runs inside `tokio::task::spawn_blocking` so it
//! never stalls the consensus runtime, and the interval is coarse — with
//! segment-packed payloads the tree is small (thousands of files, not
//! millions).

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// How often the census runs. 15 minutes is dense enough to catch a growth
/// slope within hours, sparse enough that the walk cost is noise.
const CENSUS_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// History file shared with tools/jc-storage-forecast.py — whichever side
/// writes last wins; both only need (ts, disk) for deltas.
const HISTORY_NAME: &str = ".jc-storage-history.json";

/// Bucket taxonomy — mirrors the python tool so operator runbooks transfer.
// Order matters: first match wins, and "logs" is LAST because ".log" is a
// promiscuous substring — consensus journal segments are literally named
// `seg-*.log` inside journals/, and misclassifying them inflates the log
// bucket by the chain's entire journal volume.
const BUCKETS: [(&str, &[&str]); 4] = [
    ("finality", &["finality", "certs", "certificates"]),
    ("journals", &["journal", "journals", "blobs"]),
    ("state", &["state", "rocks", "db", "app"]),
    ("logs", &["log", "logs", ".log"]),
];

fn classify(rel: &str) -> &'static str {
    let low = rel.to_lowercase();
    for (bucket, keys) in BUCKETS {
        if keys.iter().any(|k| low.contains(k)) {
            return bucket;
        }
    }
    "other"
}

/// Walk `root` summing apparent bytes per bucket. Apparent (not fs-allocated)
/// bytes: segment packing removed the one-file-per-payload slack that made
/// the distinction matter, and len() is portable across unix/windows.
fn walk(root: &Path) -> ([(&'static str, u64); 5], u64) {
    let mut totals: [(&'static str, u64); 5] = [
        ("logs", 0),
        ("journals", 0),
        ("state", 0),
        ("finality", 0),
        ("other", 0),
    ];
    let mut files: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if name == HISTORY_NAME {
                continue;
            }
            let len = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let rel = path
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_else(|_| name.clone());
            let bucket = classify(&rel);
            for b in totals.iter_mut() {
                if b.0 == bucket {
                    b.1 += len;
                }
            }
            files += 1;
        }
    }
    (totals, files)
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Read the previous history sample: (unix_ts, disk_bytes).
fn read_history(root: &Path) -> Option<(u64, u64)> {
    let text = fs::read_to_string(root.join(HISTORY_NAME)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let ts = v.get("ts")?.as_f64()? as u64;
    let disk = v.get("disk")?.as_f64()? as u64;
    Some((ts, disk))
}

fn write_history(root: &Path, ts: u64, disk: u64) {
    // Same shape as the python tool writes: {"ts":..,"disk":..,"height":null}
    let body = format!("{{\"ts\":{ts}.0,\"disk\":{disk}.0,\"height\":null}}");
    let _ = fs::write(root.join(HISTORY_NAME), body);
}

fn gib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0 * 1024.0)
}

/// One census pass: walk, persist history, emit the log line. Exposed for
/// tests; the spawned task loops over it.
pub fn census_once(root: &Path) {
    let (totals, files) = walk(root);
    let total: u64 = totals.iter().map(|b| b.1).sum();
    let now = now_unix();

    let mut growth_note = String::from("growth=insufficient-history");
    if let Some((prev_ts, prev_disk)) = read_history(root) {
        let dt = now.saturating_sub(prev_ts);
        if dt >= 3600 {
            let delta = total as i128 - prev_disk as i128;
            let per_day = delta * 86_400 / dt as i128;
            let sign = if per_day >= 0 { "+" } else { "-" };
            growth_note = format!(
                "growth={sign}{:.0}MiB/day over {:.1}h",
                per_day.abs() as f64 / (1024.0 * 1024.0),
                dt as f64 / 3600.0
            );
        }
    }
    write_history(root, now, total);

    let get = |name: &str| totals.iter().find(|b| b.0 == name).map(|b| b.1).unwrap_or(0);
    info!(
        files,
        total_gib = format_args!("{:.2}", gib(total)),
        "storage census: total={:.2}GiB journals={:.2} state={:.2} logs={:.2} finality={:.2} other={:.2} files={} {}",
        gib(total),
        gib(get("journals")),
        gib(get("state")),
        gib(get("logs")),
        gib(get("finality")),
        gib(get("other")),
        files,
        growth_note,
    );
}

/// Spawn the periodic census task. Fire-and-forget: failures inside a pass
/// are logged once and the next pass retries.
pub fn spawn_census_task(data_dir: String) {
    tokio::spawn(async move {
        // Offset the first pass: startup already logs plenty, and a census at
        // minute-zero has no growth baseline anyway.
        tokio::time::sleep(Duration::from_secs(120)).await;
        loop {
            let dir = data_dir.clone();
            let result = tokio::task::spawn_blocking(move || census_once(Path::new(&dir))).await;
            if let Err(e) = result {
                warn!("storage census pass failed: {e}");
            }
            tokio::time::sleep(CENSUS_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifier_matches_python_taxonomy() {
        assert_eq!(classify("logs/slay3rd.log.2026-12-02"), "logs");
        assert_eq!(classify("journals/consensus/seg-0000000001.log"), "journals");
        assert_eq!(classify("app/000123.ldb"), "state");
        assert_eq!(classify("finality/certs-1024.bin"), "finality");
        assert_eq!(classify("keys.json"), "other");
        assert_eq!(classify("wal/cache/modules/x"), "other");
    }

    #[test]
    fn census_counts_and_history_roundtrip() {
        let dir = std::env::temp_dir().join(format!("census-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("logs")).unwrap();
        fs::create_dir_all(dir.join("journals/x")).unwrap();
        fs::write(dir.join("logs/a.log"), vec![0u8; 1000]).unwrap();
        fs::write(dir.join("journals/x/seg-1.log"), vec![0u8; 2000]).unwrap();
        fs::write(dir.join("misc.bin"), vec![0u8; 500]).unwrap();

        census_once(&dir);
        let (totals, files) = walk(&dir);
        let get = |name: &str| totals.iter().find(|b| b.0 == name).map(|b| b.1).unwrap_or(0);
        assert_eq!(get("logs"), 1000);
        assert_eq!(get("journals"), 2000);
        assert_eq!(get("other"), 500);
        assert_eq!(files, 3);
        // history written and readable
        let h = read_history(&dir);
        assert!(h.is_some());
        let (_, disk) = h.unwrap();
        assert_eq!(disk, 3500);
        let _ = fs::remove_dir_all(&dir);
    }
}

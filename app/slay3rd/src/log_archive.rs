//! Rotated-log compression — RC22 archive compression, item (a).
//!
//! `tracing_appender` rotates `slay3rd.log.<date>` files but has no
//! compression hook; rotated files sit uncompressed until retention drops
//! them. Measured on live testnet logs (20 MiB sample, 2026-12-02): zstd -3
//! compresses ~3.0x — not more, because every finalization line carries
//! ~3kB of incompressible certificate hex. Still worth it: a week of logs
//! at 3x is a third the disk. RC22 also moves the cert hex behind debug!
//! (info lines keep a fingerprint + signer bitmap), so logs written by
//! RC22+ are mostly repetitive text and should compress far better; that
//! ratio is unmeasured until RC22 runs on a live seat.
//!
//! Design discipline:
//! - NEVER compress the file currently being written. Naming-format
//!   coupling is fragile (daily vs hourly vs never), so the guard is
//!   modification time: only files quiet for QUIET_FOR are touched. A file
//!   still receiving writes has a fresh mtime on any rotation cadence.
//! - Write-then-rename: compressed output lands in `<name>.zst.tmp`, is
//!   renamed to `<name>.zst` only when complete, and the original is
//!   deleted only after the rename succeeds. A crash mid-pass leaves at
//!   worst a stale `.tmp` (cleaned next pass), never a lost log.
//! - Compression runs in `spawn_blocking` — zstd on a multi-hundred-MB
//!   rotated file is a second of CPU and must never stall consensus.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tracing::{info, warn};

/// How often the sweeper scans the log directory.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// A rotated file must be unwritten this long before we touch it. Far
/// beyond any write flush cadence, far below any rotation cadence.
const QUIET_FOR: Duration = Duration::from_secs(30 * 60);

/// zstd level 3: measured ~3.0x on live logs at trivial CPU cost; higher
/// levels measured marginally WORSE on this content (the cert-hex fraction
/// is incompressible at any level), so spend nothing extra.
const LEVEL: i32 = 3;

fn compress_file(path: &Path) -> std::io::Result<()> {
    let raw = fs::read(path)?;
    let compressed = zstd::bulk::compress(&raw, LEVEL)?;

    let mut tmp_name = path.as_os_str().to_os_string();
    tmp_name.push(".zst.tmp");
    let tmp = PathBuf::from(tmp_name);

    let mut final_name = path.as_os_str().to_os_string();
    final_name.push(".zst");
    let final_path = PathBuf::from(final_name);

    fs::write(&tmp, &compressed)?;
    fs::rename(&tmp, &final_path)?;
    fs::remove_file(path)?;

    let ratio = if raw.is_empty() {
        1.0
    } else {
        raw.len() as f64 / compressed.len() as f64
    };
    info!(
        file = %path.file_name().unwrap_or_default().to_string_lossy(),
        raw_mib = raw.len() / (1024 * 1024),
        compressed_mib = compressed.len() / (1024 * 1024),
        "log archive: compressed rotated log ({ratio:.1}x smaller)"
    );
    Ok(())
}

/// One sweep pass. Exposed for tests; the spawned task loops over it.
/// Returns (compressed, skipped_active, errors) counts for observability.
pub fn sweep_once(dir: &Path, now: SystemTime) -> (usize, usize, usize) {
    let mut compressed = 0;
    let mut skipped = 0;
    let mut errors = 0;

    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            warn!(error = %e, "log archive: cannot read log dir");
            return (0, 0, 1);
        }
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();

        // Clean interrupted passes regardless of age.
        if name.ends_with(".zst.tmp") {
            let _ = fs::remove_file(&path);
            continue;
        }

        // Exactly the rotated files: `slay3rd.log.<suffix>` — the prefix
        // pins tracing_appender's filename_prefix, the trailing dot means
        // a rotation suffix exists (a "never"-rotation active file is
        // plain `slay3rd.log` and never matches). Already-compressed
        // `.zst` files skip themselves by suffix.
        if !name.starts_with("slay3rd.log.") || name.ends_with(".zst") {
            continue;
        }

        let quiet = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .map(|age| age >= QUIET_FOR)
            .unwrap_or(false);
        if !quiet {
            skipped += 1;
            continue;
        }

        match compress_file(&path) {
            Ok(()) => compressed += 1,
            Err(e) => {
                errors += 1;
                warn!(file = %name, error = %e, "log archive: compression failed");
            }
        }
    }
    (compressed, skipped, errors)
}

/// Spawn the periodic sweeper. Fire-and-forget: a failed pass logs once
/// and the next pass retries.
///
/// A plain std thread, deliberately: logging is initialized in sync
/// `main()` before the tokio runtime exists, and the sweeper touches
/// nothing async — a sleeping thread doing one second of compression
/// work per sweep is exactly the right cost model.
pub fn spawn_log_archive_task(dir: PathBuf) {
    if let Err(e) = std::thread::Builder::new()
        .name("log-archive".into())
        .spawn(move || {
            // First sweep after one interval — at startup there is nothing
            // rotated to compress anyway.
            std::thread::sleep(SWEEP_INTERVAL);
            loop {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    sweep_once(&dir, SystemTime::now());
                }));
                std::thread::sleep(SWEEP_INTERVAL);
            }
        })
    {
        warn!("log archive: sweeper thread spawn failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration as D;

    #[test]
    fn sweeps_old_rotated_skips_active_and_plain() {
        let dir = std::env::temp_dir().join(format!("logarc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // an old rotated file — should compress
        let rotated = dir.join("slay3rd.log.2026-12-01");
        fs::write(&rotated, b"consensus log line\n".repeat(1000)).unwrap();
        // age it: filetime manipulation without extra crates — use the
        // fact that mtime is "now" and instead test the inverse below.
        // Simplest deterministic approach: sweep with a clock 1h in the
        // future, making every file look old.
        let future = SystemTime::now() + D::from_secs(3600);

        // the active file (fresh mtime) — should skip when measured with
        // the real clock
        let active = dir.join("slay3rd.log.2026-12-02");
        fs::write(&active, b"live writes\n").unwrap();

        // a never-rotation live file — must never match the pattern
        let plain = dir.join("slay3rd.log");
        fs::write(&plain, b"live\n").unwrap();

        // sweep with the real clock: nothing is old enough
        let (c, s, e) = sweep_once(&dir, SystemTime::now());
        assert_eq!((c, e), (0, 0));
        assert!(s >= 2, "both rotated files skipped as active, got {s}");
        assert!(plain.exists());
        assert!(!dir.join("slay3rd.log.zst").exists());

        // sweep with the future clock: both rotated compress, plain untouched
        let (c, _s, e) = sweep_once(&dir, future);
        assert_eq!((c, e), (2, 0));
        assert!(dir.join("slay3rd.log.2026-12-01.zst").exists());
        assert!(dir.join("slay3rd.log.2026-12-02.zst").exists());
        assert!(!rotated.exists(), "originals deleted after compression");
        assert!(plain.exists(), "never-rotation live file untouched");
        assert!(!dir.join("slay3rd.log.zst").exists());

        // compressed content round-trips
        let compressed = fs::read(dir.join("slay3rd.log.2026-12-01.zst")).unwrap();
        let back = zstd::bulk::Decompressor::new()
            .unwrap()
            .decompress(&compressed, 1024 * 1024)
            .unwrap();
        assert_eq!(back, b"consensus log line\n".repeat(1000));

        // interruption artifact is cleaned on the next pass
        fs::write(dir.join("slay3rd.log.2026-12-03.zst.tmp"), b"partial").unwrap();
        sweep_once(&dir, SystemTime::now());
        assert!(!dir.join("slay3rd.log.2026-12-03.zst.tmp").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

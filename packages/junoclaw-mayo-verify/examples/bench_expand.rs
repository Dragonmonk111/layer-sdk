//! Microbenchmark: quantifies the per-verification cost of re-expanding the
//! compact public key (the pre-optimization path) versus verifying against
//! a pre-expanded key (item #4).
//!
//! Run: cargo run --release --example bench_expand
//!
//! Deterministic pseudo-random inputs — the measurement is wall-clock cost,
//! not cryptographic content, so fixed bytes suffice.

use junoclaw_mayo_verify::{verify, verify_expanded, ExpandedPublicKey, Mayo2, ParameterSet};
use std::time::Instant;

fn main() {
    // Fixed pseudo-random key material (simple LCG — content is irrelevant,
    // only size and structure matter for verification cost).
    let mut state = 0x12345678u32;
    let mut rnd = move || {
        state = state.wrapping_mul(1664525).wrapping_add(1013904223);
        (state >> 16) as u8
    };
    let pk: Vec<u8> = (0..Mayo2::PK_BYTES).map(|_| rnd()).collect();
    let sig: Vec<u8> = (0..Mayo2::SIG_BYTES).map(|_| rnd()).collect();
    let msg: Vec<u8> = (0..128).map(|_| rnd()).collect();

    // A random signature essentially never verifies — but the verification
    // cost is dominated by the arithmetic (expansion + quadratic map), not
    // by early-exit comparisons, so the timing is representative either way.

    const ITERS: usize = 100;

    // (1) Expansion cost alone, per call.
    let t = Instant::now();
    for _ in 0..ITERS {
        let epk = ExpandedPublicKey::expand::<Mayo2>(&pk).expect("expand");
        std::hint::black_box(&epk);
    }
    let expand_only = t.elapsed() / ITERS as u32;

    // (2) Legacy path: full verify including expansion per call.
    let t = Instant::now();
    for _ in 0..ITERS {
        let r = verify::<Mayo2>(&msg, &sig, &pk);
        std::hint::black_box(r);
    }
    let legacy_verify = t.elapsed() / ITERS as u32;

    // (3) Optimized path: verify against the pre-expanded key.
    let epk = ExpandedPublicKey::expand::<Mayo2>(&pk).expect("expand");
    let t = Instant::now();
    for _ in 0..ITERS {
        let r = verify_expanded::<Mayo2>(&msg, &sig, &epk);
        std::hint::black_box(r);
    }
    let expanded_verify = t.elapsed() / ITERS as u32;

    println!("MAYO2 per-op cost ({} iters avg):", ITERS);
    println!("  expansion alone:          {:>9?}", expand_only);
    println!("  legacy verify:            {:>9?}  (expansion + evaluation per call)", legacy_verify);
    println!("  expanded verify:          {:>9?}  (evaluation only)", expanded_verify);
    let e = expanded_verify.as_nanos();
    if e > 0 {
        println!("  speedup on hot path:      {:>9.1}x", legacy_verify.as_nanos() as f64 / e as f64);
    }
    println!("  expansion share of legacy verify: {:.1}%",
        expand_only.as_nanos() as f64 / legacy_verify.as_nanos() as f64 * 100.0);
}

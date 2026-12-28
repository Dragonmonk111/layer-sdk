//! Pure-Rust MAYO signature verifier for CosmWasm (`no_std` + `alloc`).
//!
//! This crate implements MAYO signature verification without any C dependencies,
//! making it suitable for `wasm32-unknown-unknown` targets (e.g. CosmWasm contracts).
//!
//! Supports all NIST Round 4 parameter sets — **MAYO-1/2/3/5** — each
//! cross-checked bit-for-bit against the MAYO-C reference implementation.
//! MAYO-2 (186-byte signatures) is recommended for on-chain use at Level 1;
//! MAYO-5 (964-byte signatures) provides NIST Level 5.
//!
//! # Usage
//! ```ignore
//! use junoclaw_mayo_verify::Mayo2;
//!
//! let valid = Mayo2::verify(message, signature, public_key).unwrap();
//! ```

#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(not(feature = "test-c"), forbid(unsafe_code))]

extern crate alloc;

pub mod error;
pub mod gf16;
pub mod params;
pub mod verify;

pub use error::{Error, Result};
pub use params::{Mayo1, Mayo2, Mayo3, Mayo5, ParameterSet};
pub use verify::{ExpandedPublicKey, verify, verify_expanded};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mayo2_verify_rejects_garbage() {
        let msg = b"test";
        let sig = [0u8; Mayo2::SIG_BYTES];
        let pk = [0u8; Mayo2::PK_BYTES];
        assert!(!verify::<Mayo2>(msg, &sig, &pk).unwrap());
    }

    /// `verify_expanded` must return bit-identical verdicts to `verify` for
    /// every input, valid or not — the expansion is a performance
    /// representation, never a semantic one. The pipeline executes fully on
    /// garbage inputs, so deterministic pseudo-random key/message/signature
    /// spreads exercise the real arithmetic on both paths.
    #[test]
    fn test_expanded_verdicts_match_compact_verdicts() {
        fn spread<P: ParameterSet>(variant: u8) {
            // xorshift32 — deterministic, no rng dependency
            let mut state = 0x9e3779b9u32 ^ variant as u32;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            let pk: alloc::vec::Vec<u8> = (0..P::PK_BYTES).map(|_| next()).collect();
            let sig: alloc::vec::Vec<u8> = (0..P::SIG_BYTES).map(|_| next()).collect();
            let msg: alloc::vec::Vec<u8> = (0..97).map(|_| next()).collect();

            let epk = ExpandedPublicKey::expand::<P>(&pk).unwrap();
            for probe in 0..4u8 {
                let msg_probe = if probe == 0 { msg.clone() } else { [&msg[..], &[probe]].concat() };
                let a = verify::<P>(&msg_probe, &sig, &pk).unwrap();
                let b = verify_expanded::<P>(&msg_probe, &sig, &epk).unwrap();
                assert_eq!(a, b, "{}: verdict mismatch variant {} probe {}", P::NAME, variant, probe);
            }
        }
        for variant in 0..3u8 {
            spread::<Mayo1>(variant);
            spread::<Mayo2>(variant);
            spread::<Mayo3>(variant);
            spread::<Mayo5>(variant);
        }
    }

    /// Wrong-length inputs must error identically on both paths — the
    /// expanded path still validates the signature length.
    #[test]
    fn test_expanded_length_errors_match() {
        let pk = alloc::vec![0u8; Mayo2::PK_BYTES];
        let epk = ExpandedPublicKey::expand::<Mayo2>(&pk).unwrap();
        let short_sig = [0u8; 8];
        let msg = b"len";
        assert!(verify::<Mayo2>(msg, &short_sig, &pk).is_err());
        assert!(verify_expanded::<Mayo2>(msg, &short_sig, &epk).is_err());
        // Wrong compact-key length errors at expansion time, not verify time
        assert!(ExpandedPublicKey::expand::<Mayo2>(&pk[..16]).is_err());
    }

    /// Cross-check harness against the reference C implementation
    /// (sriracha-mayo). Generates a keypair with the C crate, signs a message,
    /// and asserts that our pure-Rust verifier accepts the signature and
    /// rejects a tampered message. Macro-based so each expansion uses concrete
    /// types (sriracha-mayo's variant trait is not publicly nameable).
    #[cfg(feature = "test-c")]
    macro_rules! cross_check_test {
        ($name:ident, $p:ty, $c:ty) => {
            #[test]
            fn $name() {
                use rand_chacha::ChaCha20Rng;
                use rand_core::SeedableRng;

                let mut rng = ChaCha20Rng::from_seed([42; 32]);
                let msg = b"hello mayo pure-rust verifier";

                let (pk, sk) = sriracha_mayo::SecretKey::<$c>::random(&mut rng).unwrap();
                let sig = sk.sign(msg).unwrap();

                // C impl should accept
                assert!(
                    sig.verify(&pk, msg),
                    "{}: C verify rejected own sig",
                    <$p as ParameterSet>::NAME
                );

                // Our verifier should accept the signature
                assert!(
                    verify::<$p>(msg, sig.as_ref(), pk.as_ref()).unwrap(),
                    "{}: pure-Rust verifier rejected valid sig",
                    <$p as ParameterSet>::NAME
                );

                // Tampered message should fail
                let bad_msg = b"tampered message";
                assert!(
                    !verify::<$p>(bad_msg, sig.as_ref(), pk.as_ref()).unwrap(),
                    "{}: pure-Rust verifier accepted tampered msg",
                    <$p as ParameterSet>::NAME
                );

                // Expanded-key path: bit-identical verdicts on a real signature
                let epk = ExpandedPublicKey::expand::<$p>(pk.as_ref()).unwrap();
                assert!(
                    verify_expanded::<$p>(msg, sig.as_ref(), &epk).unwrap(),
                    "{}: expanded verifier rejected valid sig",
                    <$p as ParameterSet>::NAME
                );
                assert!(
                    !verify_expanded::<$p>(bad_msg, sig.as_ref(), &epk).unwrap(),
                    "{}: expanded verifier accepted tampered msg",
                    <$p as ParameterSet>::NAME
                );
                // Expanded wrong-key must reject (key binding, not just shape)
                let mut other_seed = [7u8; 32];
                other_seed[0] ^= 1;
                let mut other_rng = ChaCha20Rng::from_seed(other_seed);
                let (pk2, _sk2) = sriracha_mayo::SecretKey::<$c>::random(&mut other_rng).unwrap();
                let epk2 = ExpandedPublicKey::expand::<$p>(pk2.as_ref()).unwrap();
                assert!(
                    !verify_expanded::<$p>(msg, sig.as_ref(), &epk2).unwrap(),
                    "{}: expanded verifier accepted sig under wrong key",
                    <$p as ParameterSet>::NAME
                );
            }
        };
    }

    /// Peak-heap instrumentation: a tracking global allocator measures the
    /// high-water mark of heap usage during `verify`. The verify pipeline
    /// executes fully even for garbage inputs (only the final comparison
    /// differs), so zeroed pk/sig give the true memory profile per variant.
    /// Native usize == wasm32 usize for the dominant buffers (u64 limbs),
    /// so this approximates the CosmWasm memory footprint well.
    /// Run: cargo test --features test-c -- peak_heap --nocapture --test-threads=1
    #[cfg(feature = "test-c")]
    mod peak_heap {
        use super::super::*;
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct TrackingAlloc;
        static CURRENT: AtomicUsize = AtomicUsize::new(0);
        static PEAK: AtomicUsize = AtomicUsize::new(0);

        unsafe impl GlobalAlloc for TrackingAlloc {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                let p = System.alloc(layout);
                if !p.is_null() {
                    let cur = CURRENT.fetch_add(layout.size(), Ordering::SeqCst) + layout.size();
                    PEAK.fetch_max(cur, Ordering::SeqCst);
                }
                p
            }
            unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
                System.dealloc(ptr, layout);
                CURRENT.fetch_sub(layout.size(), Ordering::SeqCst);
            }
        }

        #[global_allocator]
        static ALLOC: TrackingAlloc = TrackingAlloc;

        fn measure<P: ParameterSet>() -> usize {
            let msg = b"memory measurement";
            let sig = vec![0u8; P::SIG_BYTES];
            let pk = vec![0u8; P::PK_BYTES];
            PEAK.store(CURRENT.load(Ordering::SeqCst), Ordering::SeqCst);
            let _ = verify::<P>(msg, &sig, &pk).unwrap();
            PEAK.load(Ordering::SeqCst) - CURRENT.load(Ordering::SeqCst)
        }

        #[test]
        fn peak_heap_all_variants() {
            for (name, peak) in [
                ("MAYO-1", measure::<Mayo1>()),
                ("MAYO-2", measure::<Mayo2>()),
                ("MAYO-3", measure::<Mayo3>()),
                ("MAYO-5", measure::<Mayo5>()),
            ] {
                println!("{name}: peak heap = {peak} bytes ({:.1} KB)", peak as f64 / 1024.0);
            }
        }
    }

    #[cfg(feature = "test-c")]
    cross_check_test!(test_mayo1_cross_check_sriracha, Mayo1, sriracha_mayo::Mayo1);
    #[cfg(feature = "test-c")]
    cross_check_test!(test_mayo2_cross_check_sriracha, Mayo2, sriracha_mayo::Mayo2);
    #[cfg(feature = "test-c")]
    cross_check_test!(test_mayo3_cross_check_sriracha, Mayo3, sriracha_mayo::Mayo3);
    #[cfg(feature = "test-c")]
    cross_check_test!(test_mayo5_cross_check_sriracha, Mayo5, sriracha_mayo::Mayo5);

    /// Emit benchmark/test vectors (PK, SIG, SHA-256 PK hash) for each variant,
    /// signed exactly like the cross-check (raw message, seed=[42;32]) so they
    /// are accepted by the on-chain `verify`. Ignored by default; run with:
    ///   cargo test --features test-c -- print_vectors --ignored --nocapture
    #[cfg(feature = "test-c")]
    macro_rules! print_vectors_test {
        ($name:ident, $label:expr, $c:ty) => {
            #[test]
            #[ignore]
            fn $name() {
                use rand_chacha::ChaCha20Rng;
                use rand_core::SeedableRng;
                use sha2::{Digest, Sha256};

                let mut rng = ChaCha20Rng::from_seed([42; 32]);
                let msg = b"hello mayo pure-rust verifier";
                let (pk, sk) = sriracha_mayo::SecretKey::<$c>::random(&mut rng).unwrap();
                let sig = sk.sign(msg).unwrap();
                let pk_hash = hex::encode(Sha256::digest(pk.as_ref()));

                println!("=== {} VECTOR (seed=[42;32]) ===", $label);
                println!("MSG: {}", core::str::from_utf8(msg).unwrap());
                println!("PK_HEX: {}", hex::encode(pk.as_ref()));
                println!("SIG_HEX: {}", hex::encode(sig.as_ref()));
                println!("PK_HASH: {}", pk_hash);
                println!("=== END {} ===", $label);
            }
        };
    }

    #[cfg(feature = "test-c")]
    print_vectors_test!(print_vectors_mayo1, "MAYO-1", sriracha_mayo::Mayo1);
    #[cfg(feature = "test-c")]
    print_vectors_test!(print_vectors_mayo2, "MAYO-2", sriracha_mayo::Mayo2);
    #[cfg(feature = "test-c")]
    print_vectors_test!(print_vectors_mayo3, "MAYO-3", sriracha_mayo::Mayo3);
    #[cfg(feature = "test-c")]
    print_vectors_test!(print_vectors_mayo5, "MAYO-5", sriracha_mayo::Mayo5);

    /// Verify our public-key expansion matches the C implementation bit-for-bit.
    #[cfg(feature = "test-c")]
    #[test]
    fn test_mayo2_expand_pk_matches_c() {
        use sriracha_mayo::Mayo2 as CMayo2;
        use rand_chacha::ChaCha20Rng;
        use rand_core::SeedableRng;
        use core::ffi::c_int;

        extern "C" {
            fn pqmayo_MAYO_2_opt_mayo_expand_pk(pk: *mut u64, cpk: *const u8) -> c_int;
        }

        let mut rng = ChaCha20Rng::from_seed([42; 32]);
        let (cpk_obj, _sk) = sriracha_mayo::SecretKey::<CMayo2>::random(&mut rng).unwrap();
        let cpk = cpk_obj.as_ref();

        // C expansion
        let mut c_epk = vec![0u64; Mayo2::EPK_LIMBS];
        let ret = unsafe { pqmayo_MAYO_2_opt_mayo_expand_pk(c_epk.as_mut_ptr(), cpk.as_ptr()) };
        assert_eq!(ret, 0, "C expand_pk failed");

        // Rust expansion
        let (rust_p1, rust_p2, rust_p3) = verify::expand_pk::<Mayo2>(cpk).unwrap();
        let mut rust_epk = Vec::new();
        rust_epk.extend_from_slice(&rust_p1);
        rust_epk.extend_from_slice(&rust_p2);
        rust_epk.extend_from_slice(&rust_p3);

        assert_eq!(c_epk, rust_epk, "expanded PK mismatch");
    }
}

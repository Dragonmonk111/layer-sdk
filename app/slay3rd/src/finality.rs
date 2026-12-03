//! Local verification of finality records served by peers.
//!
//! A finality record is what the lightclient `Block` endpoint serves: the
//! encoded simplex `Proposal`, the encoded finalization certificate, and the
//! `BlockPayload` bytes whose sha256 is the proposal's payload digest. The
//! validator set is static and every node holds it in its key file, so a
//! joiner can check a record without trusting the peer that served it.

use commonware_codec::{extensions::DecodeExt, Decode};
use commonware_consensus::simplex::scheme::Scheme;
use commonware_consensus::simplex::types::{Finalization, Proposal};
use commonware_cryptography::certificate::Scheme as CertificateScheme;
use commonware_cryptography::sha256;
use commonware_parallel::Sequential;
use sha2::{Digest as _, Sha256};

/// Signature of a finality check: `(proposal_bytes, certificate_bytes,
/// payload_bytes)` → `Ok(())` when the record is certified.
pub type FinalityCheck = dyn Fn(&[u8], &[u8], &[u8]) -> Result<(), String> + Send + Sync;

/// Checks that `certificate_bytes` is a valid finalization certificate under
/// `scheme`'s validator set for the proposal in `proposal_bytes`, and that
/// the proposal finalizes exactly `payload_bytes`.
pub fn verify_finality<S: Scheme<sha256::Digest>>(
    scheme: &S,
    proposal_bytes: &[u8],
    certificate_bytes: &[u8],
    payload_bytes: &[u8],
) -> Result<(), String> {
    let proposal = Proposal::<sha256::Digest>::decode(proposal_bytes)
        .map_err(|e| format!("proposal decode failed: {e}"))?;
    let digest: [u8; 32] = Sha256::digest(payload_bytes).into();
    if proposal.payload.0 != digest {
        return Err("payload bytes do not match the finalized proposal digest".to_string());
    }
    let certificate = <S as CertificateScheme>::Certificate::decode_cfg(
        certificate_bytes,
        &scheme.certificate_codec_config(),
    )
    .map_err(|e| format!("certificate decode failed: {e}"))?;
    let finalization = Finalization::<S, sha256::Digest> {
        proposal,
        certificate,
    };
    if !finalization.verify(&mut rand::rngs::OsRng, scheme, &Sequential) {
        return Err(
            "finalization certificate does not verify against the configured validator set"
                .to_string(),
        );
    }
    Ok(())
}

/// Short, stable identifier for a finalization certificate: the first 8
/// bytes of sha256(certificate) as 16 hex chars. Info-level logs carry this
/// instead of the full certificate; anyone holding the canonical bytes from
/// the finality store (lightclient `Block`) recomputes it to tie a log line
/// to its record.
pub fn cert_fingerprint(certificate_bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(certificate_bytes).into();
    hex::encode(&digest[..8])
}

/// The signer bitmap a finalization certificate carries, as
/// `(signer_count, participants, bitmap_hex)`. Hybrid certificates are
/// `[0x01][48 B BLS][u64 BE participant count][bitmap][MAYO2 sigs]`;
/// classical ones put the count directly after the 48-byte signature. The
/// bitmap bytes are returned verbatim (bit i of byte i/8 = participant i),
/// which is what `verify-cert certs` tallies to find seats that never sign.
/// `None` when the bytes are too short or implausible to hold a bitmap.
pub fn cert_signer_bitmap(certificate_bytes: &[u8]) -> Option<(usize, usize, String)> {
    let off = usize::from(certificate_bytes.first() == Some(&0x01));
    let count_at = off + 48;
    let count_bytes: [u8; 8] = certificate_bytes.get(count_at..count_at + 8)?.try_into().ok()?;
    let participants = u64::from_be_bytes(count_bytes) as usize;
    if participants == 0 || participants > 4096 {
        return None;
    }
    let bitmap = certificate_bytes.get(count_at + 8..count_at + 8 + participants.div_ceil(8))?;
    let signers = (0..participants)
        .filter(|i| (bitmap[i / 8] >> (i % 8)) & 1 == 1)
        .count();
    Some((signers, participants, hex::encode(bitmap)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use commonware_codec::codec::Encode as _;
    use commonware_consensus::simplex::scheme::bls12381_threshold::standard::Scheme as BlsScheme;
    use commonware_consensus::simplex::types::Subject;
    use commonware_consensus::types::{Epoch, Round, View};
    use commonware_cryptography::bls12381::dkg::deal_anonymous;
    use commonware_cryptography::bls12381::primitives::{sharing::Mode, variant::MinSig};
    use commonware_cryptography::{ed25519, Signer as _};
    use commonware_math::algebra::Random as _;
    use commonware_utils::{ordered::Set, N3f1};
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;
    use std::num::NonZeroU32;

    type Bls = BlsScheme<ed25519::PublicKey, MinSig>;
    const NAMESPACE: &[u8] = b"slay3r-consensus-v1";

    fn validator_set(seed: u64) -> Vec<Bls> {
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        let mut keys: Vec<ed25519::PublicKey> = (0..4)
            .map(|_| ed25519::PrivateKey::random(&mut rng).public_key())
            .collect();
        keys.sort_by(|a, b| {
            let a: &[u8] = a.as_ref();
            let b: &[u8] = b.as_ref();
            a.cmp(b)
        });
        let participants = Set::try_from(keys.as_slice()).unwrap();
        let (sharing, shares) = deal_anonymous::<MinSig, N3f1>(
            &mut rng,
            Mode::NonZeroCounter,
            NonZeroU32::new(4).unwrap(),
        );
        shares
            .into_iter()
            .map(|share| Bls::signer(NAMESPACE, participants.clone(), sharing.clone(), share).unwrap())
            .collect()
    }

    fn proposal(view: u64, payload: &[u8]) -> Proposal<sha256::Digest> {
        let digest: [u8; 32] = Sha256::digest(payload).into();
        Proposal::new(
            Round::new(Epoch::new(0), View::new(view)),
            View::new(view - 1),
            sha256::Digest::from(digest),
        )
    }

    fn certify(set: &[Bls], proposal: &Proposal<sha256::Digest>) -> Vec<u8> {
        let attestations: Vec<_> = set
            .iter()
            .take(3)
            .map(|s| {
                s.sign::<sha256::Digest>(Subject::Finalize { proposal })
                    .unwrap()
            })
            .collect();
        set[0]
            .assemble::<_, N3f1>(attestations, &Sequential)
            .unwrap()
            .encode()
            .to_vec()
    }

    #[test]
    fn certified_record_verifies() {
        let set = validator_set(1);
        let p = proposal(7, b"payload-7");
        let cert = certify(&set, &p);
        verify_finality(&set[3], &p.encode(), &cert, b"payload-7").unwrap();
    }

    #[test]
    fn payload_not_matching_the_proposal_is_rejected() {
        let set = validator_set(1);
        let p = proposal(7, b"payload-7");
        let cert = certify(&set, &p);
        let err = verify_finality(&set[0], &p.encode(), &cert, b"forged").unwrap_err();
        assert!(err.contains("do not match"), "{err}");
    }

    #[test]
    fn certificate_from_another_validator_set_is_rejected() {
        let ours = validator_set(1);
        let theirs = validator_set(2);
        let p = proposal(7, b"payload-7");
        let cert = certify(&theirs, &p);
        let err = verify_finality(&ours[0], &p.encode(), &cert, b"payload-7").unwrap_err();
        assert!(err.contains("does not verify"), "{err}");
    }

    #[test]
    fn certificate_for_another_proposal_is_rejected() {
        let set = validator_set(1);
        let signed = proposal(7, b"payload-7");
        let claimed = proposal(8, b"payload-7");
        let cert = certify(&set, &signed);
        let err = verify_finality(&set[0], &claimed.encode(), &cert, b"payload-7").unwrap_err();
        assert!(err.contains("does not verify"), "{err}");
    }

    #[test]
    fn malformed_certificate_is_rejected() {
        let set = validator_set(1);
        let p = proposal(7, b"payload-7");
        let err = verify_finality(&set[0], &p.encode(), &[0u8; 7], b"payload-7").unwrap_err();
        assert!(err.contains("certificate decode failed"), "{err}");
    }

    fn cert_with_bitmap(hybrid: bool, participants: u64, bitmap: &[u8], tail: usize) -> Vec<u8> {
        let mut c = Vec::new();
        if hybrid {
            c.push(0x01);
        }
        c.extend_from_slice(&[0xAAu8; 48]);
        c.extend_from_slice(&participants.to_be_bytes());
        c.extend_from_slice(bitmap);
        c.extend(std::iter::repeat(0x55u8).take(tail));
        c
    }

    #[test]
    fn signer_bitmap_from_hybrid_certificate() {
        // 11 seats, participant 2 missing: 0xfb = 0b1111_1011, 0x07 = bits 8-10.
        let cert = cert_with_bitmap(true, 11, &[0xfb, 0x07], 10 * 186);
        assert_eq!(cert_signer_bitmap(&cert), Some((10, 11, "fb07".to_string())));
    }

    #[test]
    fn signer_bitmap_from_classical_certificate() {
        let cert = cert_with_bitmap(false, 4, &[0x0b], 0);
        assert_eq!(cert_signer_bitmap(&cert), Some((3, 4, "0b".to_string())));
    }

    #[test]
    fn signer_bitmap_rejects_truncated_or_implausible() {
        assert_eq!(cert_signer_bitmap(&[]), None);
        assert_eq!(cert_signer_bitmap(&[0x01; 40]), None);
        // bitmap shorter than the participant count requires
        assert_eq!(cert_signer_bitmap(&cert_with_bitmap(true, 11, &[0xff], 0)), None);
        assert_eq!(cert_signer_bitmap(&cert_with_bitmap(true, 0, &[], 0)), None);
        assert_eq!(cert_signer_bitmap(&cert_with_bitmap(true, 5000, &[0xff; 625], 0)), None);
    }

    #[test]
    fn fingerprint_is_sha256_prefix() {
        let cert = cert_with_bitmap(true, 11, &[0xfb, 0x07], 10 * 186);
        let full: [u8; 32] = Sha256::digest(&cert).into();
        let fp = cert_fingerprint(&cert);
        assert_eq!(fp.len(), 16);
        assert_eq!(fp, hex::encode(&full[..8]));
        assert_ne!(fp, cert_fingerprint(&cert[1..]));
    }
}

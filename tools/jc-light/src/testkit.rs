//! Test-only fabrication of committee trust roots and certified finality
//! records. Mirrors the proven pattern in app/slay3rd/src/finality.rs tests:
//! one anonymous dealing concentrates all shares in one place — something
//! that never happens in a real ceremony, exactly why it is test-only.

use commonware_codec::codec::Encode as _;
use commonware_consensus::simplex::scheme::bls12381_threshold::standard::Scheme as BlsScheme;
use commonware_consensus::simplex::types::{Proposal, Subject};
use commonware_consensus::types::{Epoch, Round, View};
use commonware_cryptography::bls12381::dkg::deal_anonymous;
use commonware_cryptography::bls12381::primitives::{sharing::Mode, variant::MinSig};
use commonware_cryptography::certificate::Scheme as _;
use commonware_cryptography::{ed25519, sha256, Signer as _};
use commonware_math::algebra::Random as _;
use commonware_parallel::Sequential;
use commonware_utils::{ordered::Set, N3f1};
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use sha2::{Digest as _, Sha256};
use std::num::NonZeroU32;

use crate::config::CommitteeConfig;

pub type Bls = BlsScheme<ed25519::PublicKey, MinSig>;

/// A deterministic four-seat committee (quorum 3 of 4): the public trust-root
/// config jc-light would be configured with, plus the signer schemes that
/// fabricate certificates under it.
pub fn test_committee(seed: u64) -> (CommitteeConfig, Vec<Bls>) {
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
    let (sharing, shares) =
        deal_anonymous::<MinSig, N3f1>(&mut rng, Mode::NonZeroCounter, NonZeroU32::new(4).unwrap());
    let signers: Vec<Bls> = shares
        .into_iter()
        .map(|share| {
            Bls::signer(
                crate::verify::NAMESPACE,
                participants.clone(),
                sharing.clone(),
                share,
            )
            .unwrap()
        })
        .collect();
    let cfg = CommitteeConfig {
        activation_height: 0,
        sharing_hex: hex::encode(sharing.encode()),
        threshold_required: 3,
        participants_ed25519_hex: keys
            .iter()
            .map(|k| {
                let bytes: &[u8] = k.as_ref();
                hex::encode(bytes)
            })
            .collect(),
        mayo_public_keys_hex: vec![],
    };
    (cfg, signers)
}

/// bincode BlockPayload bytes carrying `state_root` at `height` — what a
/// lightclient `Block` endpoint serves as `payload_bytes`.
pub fn fabricate_payload(height: u64, state_root: [u8; 32]) -> Vec<u8> {
    slay3rd::block::BlockPayload {
        height,
        timestamp_nanos: 1_000_000_000,
        proposer: vec![0u8; 32],
        txs: vec![],
        parent_digest: [0u8; 32],
        state_root,
    }
    .to_bytes()
}

/// (proposal_bytes, certificate_bytes, payload_bytes) for `payload` at
/// consensus `view` (must be >= 1), finalized by the first three seats of
/// `set` — a quorum of the four-seat test committee.
pub fn fabricate_record(set: &[Bls], view: u64, payload: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let digest: [u8; 32] = Sha256::digest(payload).into();
    let proposal = Proposal::new(
        Round::new(Epoch::new(0), View::new(view)),
        View::new(view - 1),
        sha256::Digest::from(digest),
    );
    let attestations: Vec<_> = set
        .iter()
        .take(3)
        .map(|s| {
            s.sign::<sha256::Digest>(Subject::Finalize {
                proposal: &proposal,
            })
            .unwrap()
        })
        .collect();
    let certificate = set[0]
        .assemble::<_, N3f1>(attestations, &Sequential)
        .unwrap()
        .encode()
        .to_vec();
    (proposal.encode().to_vec(), certificate, payload.to_vec())
}

#![allow(dead_code)]
//! Speech-vertical commitment schemas.
//!
//! These constructors build the committed Memory A' artifacts for the
//! consultation vertical: transcript segments, note-claim bindings, clinician
//! edit events, and the terminal encounter seal. They are pure schema
//! constructors: every evidence input is a parameter, no wall clock or I/O is
//! sampled here, and identical inputs produce identical canonical bytes.
//!
//! Hash commitment follows the crate's hash-before-commit idiom. The object is
//! built without its final `<artifact>_sha256` member, that member is inserted
//! as `canon_sha256` of the preceding object, and verification strips only the
//! hash member before recomputation. The hash is evidence commitment, not a
//! replacement for envelope signatures or chain anchoring.
//!
//! `note_span.start` and `note_span.end` are zero-based UTF-8 byte offsets into
//! the exact note bytes committed by `note_sha256`; `end` is exclusive. Time
//! fields with `_ns` are integer nanoseconds. Commit/edit/window timestamps use
//! the same Unix-epoch convention as the rest of the crate; segment
//! `t_start_ns`/`t_end_ns` are positions on the encounter capture timeline.

use crate::canon::{canon_sha256, merkle_root};
use serde_json::{json, Value};

pub const TRANSCRIPT_SEGMENT_SCHEMA: &str = "alexandria.transcript-segment.v1";
pub const CLAIM_MAP_SCHEMA: &str = "alexandria.claim-map.v1";
pub const EDIT_EVENT_SCHEMA: &str = "alexandria.edit-event.v1";
pub const ENCOUNTER_SEAL_SCHEMA: &str = "alexandria.encounter-seal.v1";

/// Controlled vocabulary for claim provenance kind in v1.
pub const CLAIM_KINDS: &[&str] = &[
    "history",
    "examination",
    "assessment",
    "plan",
    "medication",
    "other",
];

/// Controlled vocabulary for clinician edit kind in v1. `sign` is terminal:
/// it represents the legal signature act rather than another textual revision.
pub const EDIT_KINDS: &[&str] = &[
    "correct",
    "amplify",
    "delete",
    "reformat",
    "sign",
];

fn commit_hash(mut object: Value, hash_field: &str) -> Value {
    let hash = canon_sha256(&object);
    if let Some(obj) = object.as_object_mut() {
        obj.insert(hash_field.to_string(), json!(hash));
    }
    object
}

fn verify_committed_hash(object: &Value, hash_field: &str) -> bool {
    let Some(expected) = object.get(hash_field).and_then(Value::as_str) else {
        return false;
    };
    let mut stripped = object.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove(hash_field);
    }
    canon_sha256(&stripped) == expected
}

/// Construct one `alexandria.transcript-segment.v1` object.
///
/// `segment_id`, `encounter_key`, and `channel` are opaque identifiers supplied
/// by the capture pipeline. `encounter_key` must be pseudonymous and must never
/// encode patient identity. `channel` should identify the transcription model
/// family/version sufficiently for channel-independence audits. `seq` is the
/// integer commit/order position within that channel. `word_count` is committed
/// as channel output metadata; this constructor deliberately does not invent a
/// tokenization rule by recomputing it.
pub fn make_segment_at(
    segment_id: &str,
    encounter_key: &str,
    channel: &str,
    seq: u64,
    t_start_ns: u64,
    t_end_ns: u64,
    text: &str,
    word_count: u64,
    committed_ts_ns: u64,
) -> Value {
    let segment = json!({
        "schema": TRANSCRIPT_SEGMENT_SCHEMA,
        "segment_id": segment_id,
        "encounter_key": encounter_key,
        "channel": channel,
        "seq": seq,
        "t_start_ns": t_start_ns,
        "t_end_ns": t_end_ns,
        "text": text,
        "word_count": word_count,
        "committed_ts_ns": committed_ts_ns,
    });
    commit_hash(segment, "segment_sha256")
}

/// Verify the committed hash of one transcript segment.
pub fn verify_segment(segment: &Value) -> bool {
    verify_committed_hash(segment, "segment_sha256")
}

/// Construct one transcript reference inside a claim.
///
/// `segment_ids` refers to the committed segment identifiers in the cited
/// channel. Order is preserved exactly as supplied because ordering may carry
/// the drafting model's intended reading order.
pub fn make_transcript_ref(
    channel: &str,
    segment_ids: &[String],
    span_text: &str,
) -> Value {
    json!({
        "channel": channel,
        "segment_ids": segment_ids,
        "span_text": span_text,
    })
}

/// Construct one claim object for `alexandria.claim-map.v1`.
///
/// `transcript_refs` may be empty. That is not malformed input: it is the
/// committed hallucination signature (`uncited` at claim level) and is preserved
/// as an empty array rather than normalized away.
pub fn make_claim(
    claim_id: &str,
    note_span_start: u64,
    note_span_end: u64,
    claim_text: &str,
    transcript_refs: &[Value],
    claim_kind: &str,
) -> Value {
    json!({
        "claim_id": claim_id,
        "note_span": {
            "start": note_span_start,
            "end": note_span_end,
        },
        "claim_text": claim_text,
        "transcript_refs": transcript_refs,
        "claim_kind": claim_kind,
    })
}

/// Construct one `alexandria.claim-map.v1` object.
///
/// `claims` must already be in the deterministic order intended for commitment;
/// the constructor preserves order and the map hash covers the array exactly.
pub fn make_claim_map_at(
    claim_map_id: &str,
    encounter_key: &str,
    note_sha256: &str,
    claims: &[Value],
    committed_ts_ns: u64,
) -> Value {
    let claim_map = json!({
        "schema": CLAIM_MAP_SCHEMA,
        "claim_map_id": claim_map_id,
        "encounter_key": encounter_key,
        "note_sha256": note_sha256,
        "claims": claims,
        "committed_ts_ns": committed_ts_ns,
    });
    commit_hash(claim_map, "claim_map_sha256")
}

/// Verify the committed hash of one claim map.
pub fn verify_claim_map(claim_map: &Value) -> bool {
    verify_committed_hash(claim_map, "claim_map_sha256")
}

/// Construct one `alexandria.edit-event.v1` object.
///
/// `editor_id_sha256` must already be the salted/hashed operator identifier;
/// plaintext identifiers must never be passed through this schema. `supersedes`
/// is omitted for the first edit and carries the prior `edit_id` when the edit
/// continues the correction chain. A `sign` edit can carry equal before/after
/// note hashes: signing is the terminal legal act, not necessarily a text edit.
#[allow(clippy::too_many_arguments)]
pub fn make_edit_at(
    edit_id: &str,
    encounter_key: &str,
    note_sha256_before: &str,
    note_sha256_after: &str,
    editor_id_sha256: &str,
    edit_kind: &str,
    supersedes: Option<&str>,
    ts_ns: u64,
) -> Value {
    let mut edit = json!({
        "schema": EDIT_EVENT_SCHEMA,
        "edit_id": edit_id,
        "encounter_key": encounter_key,
        "note_sha256_before": note_sha256_before,
        "note_sha256_after": note_sha256_after,
        "editor_id_sha256": editor_id_sha256,
        "edit_kind": edit_kind,
        "ts_ns": ts_ns,
    });
    if let Some(prior_edit_id) = supersedes {
        edit["supersedes"] = json!(prior_edit_id);
    }
    commit_hash(edit, "edit_sha256")
}

/// Verify the committed hash of one edit event.
pub fn verify_edit(edit: &Value) -> bool {
    verify_committed_hash(edit, "edit_sha256")
}

/// Construct one terminal `alexandria.encounter-seal.v1` object.
///
/// `transcript_segment_sha256s` are the committed `segment_sha256` leaves in
/// canonical encounter commitment order. The Merkle root is order-dependent, so
/// callers must not sort or deduplicate unless that ordering is itself the
/// committed encounter rule. `alignment_refs` and `claim_map_refs` are opaque
/// artifact references (commitment ids or hashes chosen by the pipeline) and
/// are likewise preserved in input order. The destruction attestation is part
/// of the sealed object: after audio destruction, this object is the surviving
/// commitment that verification was performed inside the ephemeral window.
#[allow(clippy::too_many_arguments)]
pub fn make_seal_at(
    seal_id: &str,
    encounter_key: &str,
    window_open_ts_ns: u64,
    window_close_ts_ns: u64,
    channel_ids: &[String],
    transcript_segment_sha256s: &[String],
    alignment_refs: &[String],
    claim_map_refs: &[String],
    audio_destroyed: bool,
    destruction_method: &str,
    attested_by: &str,
) -> Value {
    let transcript_root = merkle_root(transcript_segment_sha256s);
    let seal = json!({
        "schema": ENCOUNTER_SEAL_SCHEMA,
        "seal_id": seal_id,
        "encounter_key": encounter_key,
        "window_open_ts_ns": window_open_ts_ns,
        "window_close_ts_ns": window_close_ts_ns,
        "channel_ids": channel_ids,
        "transcript_root": transcript_root,
        "alignment_refs": alignment_refs,
        "claim_map_refs": claim_map_refs,
        "destruction_attestation": {
            "audio_destroyed": audio_destroyed,
            "destruction_method": destruction_method,
            "attested_by": attested_by,
        },
    });
    commit_hash(seal, "seal_sha256")
}

/// Verify the committed hash of one encounter seal.
///
/// This verifies internal hash commitment only. Verifying that `transcript_root`
/// corresponds to a particular segment set requires those segment hashes as an
/// external input and a fresh `merkle_root` computation by the caller.
pub fn verify_seal(seal: &Value) -> bool {
    verify_committed_hash(seal, "seal_sha256")
}

#[cfg(test)]
mod tests {
    use super::{
        make_claim, make_claim_map_at, make_edit_at, make_seal_at, make_segment_at,
        make_transcript_ref, verify_claim_map, verify_edit, verify_seal, verify_segment,
        CLAIM_MAP_SCHEMA, EDIT_EVENT_SCHEMA, ENCOUNTER_SEAL_SCHEMA, TRANSCRIPT_SEGMENT_SCHEMA,
    };
    use crate::canon::{canon, merkle_root};
    use serde_json::{json, Value};

    const T0: u64 = 1_000_000_000_000;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn keys<'a>(value: &'a Value) -> Vec<&'a str> {
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    fn fixture_segment() -> Value {
        make_segment_at(
            "seg-000001",
            "enc-test-001",
            "whisper-test-family/v1",
            7,
            T0,
            T0 + 2_500_000_000,
            "the patient reports chest pain",
            5,
            T0 + 3_000_000_000,
        )
    }

    #[test]
    fn transcript_segment_schema_is_stable_and_hash_committed() {
        let segment = fixture_segment();
        assert_eq!(segment["schema"], json!(TRANSCRIPT_SEGMENT_SCHEMA));
        assert_eq!(segment["segment_id"], json!("seg-000001"));
        assert_eq!(segment["encounter_key"], json!("enc-test-001"));
        assert_eq!(segment["channel"], json!("whisper-test-family/v1"));
        assert_eq!(segment["seq"], json!(7));
        assert_eq!(segment["t_start_ns"], json!(T0));
        assert_eq!(segment["t_end_ns"], json!(T0 + 2_500_000_000));
        assert_eq!(segment["text"], json!("the patient reports chest pain"));
        assert_eq!(segment["word_count"], json!(5));
        assert_eq!(segment["committed_ts_ns"], json!(T0 + 3_000_000_000));
        assert_eq!(
            keys(&segment),
            vec![
                "channel",
                "committed_ts_ns",
                "encounter_key",
                "schema",
                "segment_id",
                "segment_sha256",
                "seq",
                "t_end_ns",
                "t_start_ns",
                "text",
                "word_count",
            ]
        );
        assert_eq!(segment["segment_sha256"].as_str().unwrap().len(), 64);
        assert!(verify_segment(&segment));

        let same = fixture_segment();
        assert_eq!(
            canon(&segment),
            canon(&same),
            "same segment inputs must produce identical bytes"
        );

        let mut tampered = segment.clone();
        tampered["text"] = json!("the patient denies chest pain");
        assert!(!verify_segment(&tampered));

        let mut missing_hash = segment.clone();
        if let Some(obj) = missing_hash.as_object_mut() {
            obj.remove("segment_sha256");
        }
        assert!(!verify_segment(&missing_hash));
    }

    #[test]
    fn claim_map_schema_is_stable_and_uncited_claim_is_representable() {
        let transcript_ref = make_transcript_ref(
            "whisper-test-family/v1",
            &strings(&["seg-000001", "seg-000002"]),
            "patient reports chest pain",
        );
        let cited = make_claim(
            "claim-001",
            10,
            48,
            "Patient reports chest pain.",
            &[transcript_ref],
            "history",
        );
        let uncited = make_claim(
            "claim-002",
            49,
            83,
            "The pain improved with nitroglycerin.",
            &[],
            "medication",
        );
        assert_eq!(uncited["transcript_refs"], json!([]));
        assert_eq!(
            keys(&uncited),
            vec![
                "claim_id",
                "claim_kind",
                "claim_text",
                "note_span",
                "transcript_refs",
            ]
        );
        assert_eq!(uncited["note_span"], json!({"start": 49, "end": 83}));

        let claims = vec![cited, uncited];
        let claim_map = make_claim_map_at(
            "cm-000001",
            "enc-test-001",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &claims,
            T0 + 4_000_000_000,
        );
        assert_eq!(claim_map["schema"], json!(CLAIM_MAP_SCHEMA));
        assert_eq!(claim_map["claim_map_id"], json!("cm-000001"));
        assert_eq!(claim_map["encounter_key"], json!("enc-test-001"));
        assert_eq!(claim_map["claims"].as_array().unwrap().len(), 2);
        assert_eq!(claim_map["claims"][1]["transcript_refs"], json!([]));
        assert_eq!(
            keys(&claim_map),
            vec![
                "claim_map_id",
                "claim_map_sha256",
                "claims",
                "committed_ts_ns",
                "encounter_key",
                "note_sha256",
                "schema",
            ]
        );
        assert_eq!(claim_map["claim_map_sha256"].as_str().unwrap().len(), 64);
        assert!(verify_claim_map(&claim_map));

        let same = make_claim_map_at(
            "cm-000001",
            "enc-test-001",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &claims,
            T0 + 4_000_000_000,
        );
        assert_eq!(canon(&claim_map), canon(&same));

        let mut tampered = claim_map.clone();
        tampered["claims"][1]["claim_text"] = json!("The pain resolved completely.");
        assert!(!verify_claim_map(&tampered));
    }

    #[test]
    fn edit_chain_links_supersedes_and_sign_is_representable() {
        let first = make_edit_at(
            "edit-001",
            "enc-test-001",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "correct",
            None,
            T0 + 5_000_000_000,
        );
        assert_eq!(first["schema"], json!(EDIT_EVENT_SCHEMA));
        assert!(first.get("supersedes").is_none());
        assert_eq!(
            keys(&first),
            vec![
                "edit_id",
                "edit_kind",
                "edit_sha256",
                "editor_id_sha256",
                "encounter_key",
                "note_sha256_after",
                "note_sha256_before",
                "schema",
                "ts_ns",
            ]
        );
        assert!(verify_edit(&first));

        let correction = make_edit_at(
            "edit-002",
            "enc-test-001",
            "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "amplify",
            Some("edit-001"),
            T0 + 6_000_000_000,
        );
        assert_eq!(correction["supersedes"], json!("edit-001"));
        assert!(verify_edit(&correction));

        let sign = make_edit_at(
            "edit-003",
            "enc-test-001",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd",
            "sign",
            Some("edit-002"),
            T0 + 7_000_000_000,
        );
        assert_eq!(sign["edit_kind"], json!("sign"));
        assert_eq!(sign["note_sha256_before"], sign["note_sha256_after"]);
        assert_eq!(sign["supersedes"], json!("edit-002"));
        assert!(verify_edit(&sign));

        let mut tampered = correction.clone();
        tampered["supersedes"] = json!("edit-000");
        assert!(!verify_edit(&tampered));
    }

    #[test]
    fn encounter_seal_commits_segment_merkle_root_and_destruction_attestation() {
        let first = fixture_segment();
        let second = make_segment_at(
            "seg-000002",
            "enc-test-001",
            "whisper-test-family/v1",
            8,
            T0 + 2_500_000_000,
            T0 + 5_000_000_000,
            "it radiates to the left arm",
            6,
            T0 + 5_500_000_000,
        );
        let third = make_segment_at(
            "seg-000003",
            "enc-test-001",
            "whisper-test-family/v1",
            9,
            T0 + 5_000_000_000,
            T0 + 7_500_000_000,
            "no shortness of breath",
            4,
            T0 + 8_000_000_000,
        );
        let segments = vec![first, second, third];
        let leaves: Vec<String> = segments
            .iter()
            .map(|segment| {
                segment["segment_sha256"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        let channel_ids = strings(&["whisper-test-family/v1", "other-test-family/v2"]);
        let alignment_refs = strings(&["align-000001"]);
        let claim_map_refs = strings(&["cm-000001"]);

        let seal = make_seal_at(
            "seal-000001",
            "enc-test-001",
            T0,
            T0 + 9_000_000_000,
            &channel_ids,
            &leaves,
            &alignment_refs,
            &claim_map_refs,
            true,
            "zeroize-after-streaming-verify",
            "capture-node-key-sha256-test",
        );
        assert_eq!(seal["schema"], json!(ENCOUNTER_SEAL_SCHEMA));
        assert_eq!(seal["seal_id"], json!("seal-000001"));
        assert_eq!(seal["transcript_root"], json!(merkle_root(&leaves)));
        assert_eq!(seal["channel_ids"], json!(channel_ids));
        assert_eq!(seal["alignment_refs"], json!(alignment_refs));
        assert_eq!(seal["claim_map_refs"], json!(claim_map_refs));
        assert_eq!(
            seal["destruction_attestation"],
            json!({
                "audio_destroyed": true,
                "destruction_method": "zeroize-after-streaming-verify",
                "attested_by": "capture-node-key-sha256-test",
            })
        );
        assert_eq!(
            keys(&seal),
            vec![
                "alignment_refs",
                "channel_ids",
                "claim_map_refs",
                "destruction_attestation",
                "encounter_key",
                "schema",
                "seal_id",
                "seal_sha256",
                "transcript_root",
                "window_close_ts_ns",
                "window_open_ts_ns",
            ]
        );
        assert_eq!(seal["seal_sha256"].as_str().unwrap().len(), 64);
        assert!(verify_seal(&seal));

        let same = make_seal_at(
            "seal-000001",
            "enc-test-001",
            T0,
            T0 + 9_000_000_000,
            &channel_ids,
            &leaves,
            &alignment_refs,
            &claim_map_refs,
            true,
            "zeroize-after-streaming-verify",
            "capture-node-key-sha256-test",
        );
        assert_eq!(canon(&seal), canon(&same));

        let mut tampered = seal.clone();
        tampered["destruction_attestation"]["audio_destroyed"] = json!(false);
        assert!(!verify_seal(&tampered));
    }
}

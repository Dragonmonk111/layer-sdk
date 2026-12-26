#![allow(dead_code)]
//! encounter.rs — deterministic end-to-end encounter pipeline driver.
//!
//! This module stitches the speech-vertical proof-before-deletion flow into one
//! commanded, replayable artifact chain:
//!
//!   transcript lines -> committed segments -> per-channel transcript hashes
//!   -> two-channel alignment -> claim map -> verdict map -> terminal sign edit
//!   -> encounter seal -> committed encounter-run object.
//!
//! Everything here is pure: no I/O, no wall clock, no randomness, no floats.
//! Every timestamp is supplied by the caller as integer nanoseconds. Identical
//! inputs produce identical canonical bytes and therefore identical hashes.
//!
//! Segment splitting rule (`TRANSCRIPT_SEGMENTING_RULE`): v1 is line-based, not
//! sentence-based. Rust `str::lines()` splits on LF or CRLF and removes the line
//! terminator; a lone CR is not a separator. Whitespace-only lines are skipped.
//! Non-empty line text is otherwise preserved exactly (it is not trimmed). A
//! transcript with no line breaks is therefore one segment. Segment sequence
//! numbers are zero-based in line order. Segment `word_count` is the length of
//! `align::tokenize(line_text)`, so segment token metadata uses exactly the
//! same normalization as the alignment verifier.
//!
//! Per-channel transcript hash construction
//! (`TRANSCRIPT_SHA256_CONSTRUCTION`): concatenate the committed lowercase hex
//! `segment_sha256` strings in sequence order with no separator, represent that
//! concatenation as one JSON string, canonicalize it with the crate canonical
//! JSON encoder, and SHA-256 the canonical bytes (`canon_sha256`). In other
//! words the hash input is the canonical encoding of JSON string
//! `segment_hash_0 || segment_hash_1 || ...`, including the JSON string quotes;
//! it is not a raw-byte SHA-256 and not a hash of a JSON array.
//!
//! Encounter transcript-root order (`TRANSCRIPT_ROOT_ORDER`): all committed
//! segment hashes from channel A in sequence order, followed by all committed
//! segment hashes from channel B in sequence order. `make_seal_at` computes the
//! order-sensitive Merkle root from that leaf list internally.

use serde_json::{json, Value};

use crate::align::{compute_alignment, tokenize, verify_alignment};
use crate::canon::{canon_sha256, merkle_root};
use crate::claimcheck::{compute_verdict_map, verify_verdict_map};
use crate::speech_schema::{
    make_claim_map_at, make_edit_at, make_seal_at, make_segment_at, verify_claim_map,
    verify_edit, verify_seal, verify_segment, CLAIM_KINDS, CLAIM_MAP_SCHEMA, EDIT_EVENT_SCHEMA,
    ENCOUNTER_SEAL_SCHEMA, TRANSCRIPT_SEGMENT_SCHEMA,
};

pub const ENCOUNTER_RUN_SCHEMA: &str = "alexandria.encounter-run.v1";
pub const TRANSCRIPT_SEGMENTING_RULE: &str =
    "rust-str-lines-v1:split-lf-or-crlf;skip-whitespace-only-lines;preserve-non-empty-line-text";
pub const TRANSCRIPT_SHA256_CONSTRUCTION: &str =
    "canon_sha256(json-string(concat-lowercase-segment_sha256-hex-no-separator))";
pub const TRANSCRIPT_ROOT_ORDER: &str =
    "channel-a-segment-sequence-order-then-channel-b-segment-sequence-order";

pub const REVIEW_ALIGNMENT_DIVERGENCE: &str = "alignment_divergence";
pub const REVIEW_LOW_ALIGNMENT_AGREEMENT: &str = "low_alignment_agreement";
pub const REVIEW_UNBOUND_CLAIM: &str = "unbound_claim";
pub const REVIEW_FLAGGED_CLAIM: &str = "flagged_claim";

/// Explicit capture/commit timestamps for one transcript segment.
///
/// `t_start_ns` and `t_end_ns` are positions on the encounter capture timeline;
/// `committed_ts_ns` is the time at which the segment commitment was made. All
/// are caller-supplied Unix-epoch nanoseconds. The driver checks only that
/// `t_end_ns >= t_start_ns`; capture-window policy belongs to the deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentTiming {
    pub t_start_ns: u64,
    pub t_end_ns: u64,
    pub committed_ts_ns: u64,
}

/// Input for one transcription channel.
///
/// `segment_timings` must have exactly one entry per non-whitespace-only line
/// produced by `split_transcript_lines(text)`, in the same order.
#[derive(Debug, Clone, Copy)]
pub struct EncounterChannelInput<'a> {
    pub label: &'a str,
    pub text: &'a str,
    pub segment_timings: &'a [SegmentTiming],
}

/// Complete input to the pure encounter driver.
///
/// Artifact ids are inputs rather than generated wall-clock/database ids so a
/// re-run is byte-reproducible. `note_sha256` and `editor_id_sha256` must be
/// lowercase 64-character SHA-256 hex strings. The edit produced by this v1
/// driver is the terminal `sign` edit with equal before/after note hashes; use
/// `supersedes_edit_id` when it continues an existing committed edit chain.
/// Claim `transcript_refs` must cite the deterministic segment ids produced by
/// `encounter_segment_id` (`a`/`b` channel roles); unknown channels or segment
/// ids are rejected rather than silently coexisting with the transcripts.
/// `review_agreement_threshold_milli` is inclusive in the sense that agreement
/// exactly equal to the threshold does not raise `low_alignment_agreement`.
#[derive(Debug, Clone)]
pub struct EncounterInput<'a> {
    pub encounter_key: &'a str,
    pub channel_a: EncounterChannelInput<'a>,
    pub channel_b: EncounterChannelInput<'a>,
    pub note_sha256: &'a str,
    pub claims: &'a [Value],
    pub alignment_id: &'a str,
    pub claim_map_id: &'a str,
    pub verdict_map_id: &'a str,
    pub seal_id: &'a str,
    pub sign_edit_id: &'a str,
    pub editor_id_sha256: &'a str,
    pub supersedes_edit_id: Option<&'a str>,
    pub alignment_computed_ts_ns: u64,
    pub claim_map_committed_ts_ns: u64,
    pub verdict_map_computed_ts_ns: u64,
    pub sign_edit_ts_ns: u64,
    pub window_open_ts_ns: u64,
    pub window_close_ts_ns: u64,
    pub destruction_method: &'a str,
    pub destruction_attested_by: &'a str,
    pub audio_destroyed: bool,
    pub review_agreement_threshold_milli: u64,
}

struct CommittedChannel {
    label: String,
    text: String,
    segments: Vec<Value>,
    segment_ids: Vec<String>,
    segment_hashes: Vec<String>,
    transcript_sha256: String,
    word_count: u64,
}

struct ChannelFacts {
    label: String,
    text: String,
    segment_ids: Vec<String>,
    segment_hashes: Vec<String>,
    transcript_sha256: String,
    word_count: u64,
}

/// Apply the documented v1 line-splitting rule. Whitespace-only lines are
/// skipped; all other line bytes are preserved exactly except for the LF/CRLF
/// terminator removed by `str::lines()`.
pub fn split_transcript_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .collect()
}

/// Deterministic segment id rule for encounter-driver-created segments.
///
/// Format: `<encounter_key>:<channel_role>:segment:<zero-padded-seq>` where
/// channel role is `a` or `b` inside this module and sequence numbers are
/// zero-based. The id is deterministic evidence plumbing, not a security
/// boundary; the committed segment hash is the binding commitment.
pub fn encounter_segment_id(encounter_key: &str, channel_role: &str, seq: u64) -> String {
    format!("{}:{}:segment:{:06}", encounter_key, channel_role, seq)
}

/// Compute the documented per-channel transcript commitment hash.
pub fn compute_transcript_sha256(segment_sha256s: &[String]) -> String {
    canon_sha256(&Value::String(segment_sha256s.join("")))
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_sha256_hex(s: &str, name: &str) -> Result<(), String> {
    if is_sha256_hex(s) {
        Ok(())
    } else {
        Err(format!("{} must be lowercase 64-character sha256 hex", name))
    }
}

fn require_nonempty(s: &str, name: &str) -> Result<(), String> {
    if s.is_empty() {
        Err(format!("{} must not be empty", name))
    } else {
        Ok(())
    }
}

fn required_str<'a>(value: &'a Value, field: &str) -> Result<&'a str, String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string {}", field))
}

fn required_u64(value: &Value, field: &str) -> Result<u64, String> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing or non-u64 {}", field))
}

fn required_bool(value: &Value, field: &str) -> Result<bool, String> {
    value
        .get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("missing or non-bool {}", field))
}

fn required_array<'a>(value: &'a Value, field: &str) -> Result<&'a Vec<Value>, String> {
    value
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing or non-array {}", field))
}

fn pointer_str<'a>(value: &'a Value, pointer: &str) -> Result<&'a str, String> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing or non-string {}", pointer))
}

fn pointer_u64(value: &Value, pointer: &str) -> Result<u64, String> {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("missing or non-u64 {}", pointer))
}

fn string_array(value: &Value, field: &str) -> Result<Vec<String>, String> {
    required_array(value, field)?
        .iter()
        .enumerate()
        .map(|(idx, item)| {
            item.as_str().map(str::to_string).ok_or_else(|| {
                format!("{}[{}] must be a string", field, idx)
            })
        })
        .collect()
}

fn owned_str_field(value: &Value, field: &str) -> Result<String, String> {
    required_str(value, field).map(str::to_string)
}

fn validate_input(input: &EncounterInput<'_>) -> Result<(), String> {
    require_nonempty(input.encounter_key, "encounter_key")?;
    require_nonempty(input.channel_a.label, "channel_a.label")?;
    require_nonempty(input.channel_b.label, "channel_b.label")?;
    if input.channel_a.label == input.channel_b.label {
        return Err("channel labels must be distinct for claim-ref resolution".into());
    }
    require_sha256_hex(input.note_sha256, "note_sha256")?;
    require_sha256_hex(input.editor_id_sha256, "editor_id_sha256")?;
    require_nonempty(input.alignment_id, "alignment_id")?;
    require_nonempty(input.claim_map_id, "claim_map_id")?;
    require_nonempty(input.verdict_map_id, "verdict_map_id")?;
    require_nonempty(input.seal_id, "seal_id")?;
    require_nonempty(input.sign_edit_id, "sign_edit_id")?;
    require_nonempty(input.destruction_method, "destruction_method")?;
    require_nonempty(input.destruction_attested_by, "destruction_attested_by")?;
    if input.review_agreement_threshold_milli > 1000 {
        return Err("review_agreement_threshold_milli must be <= 1000".into());
    }
    if input.window_close_ts_ns < input.window_open_ts_ns {
        return Err("window_close_ts_ns must be >= window_open_ts_ns".into());
    }
    Ok(())
}

fn commit_channel(
    channel: &EncounterChannelInput<'_>,
    channel_role: &str,
    encounter_key: &str,
) -> Result<CommittedChannel, String> {
    let lines = split_transcript_lines(channel.text);
    if lines.len() != channel.segment_timings.len() {
        return Err(format!(
            "channel {} has {} committed lines but {} timing entries",
            channel.label,
            lines.len(),
            channel.segment_timings.len()
        ));
    }

    let mut segments = Vec::new();
    let mut segment_ids = Vec::new();
    let mut segment_hashes = Vec::new();
    let mut word_count = 0u64;

    for (idx, line) in lines.iter().enumerate() {
        let line_text = *line;
        let timing = channel.segment_timings[idx];
        if timing.t_end_ns < timing.t_start_ns {
            return Err(format!(
                "channel {} segment {} has t_end_ns before t_start_ns",
                channel.label, idx
            ));
        }
        let seq = idx as u64;
        let segment_id = encounter_segment_id(encounter_key, channel_role, seq);
        let segment_word_count = tokenize(line_text).len() as u64;
        let segment = make_segment_at(
            &segment_id,
            encounter_key,
            channel.label,
            seq,
            timing.t_start_ns,
            timing.t_end_ns,
            line_text,
            segment_word_count,
            timing.committed_ts_ns,
        );
        let segment_hash = owned_str_field(&segment, "segment_sha256")?;
        word_count += segment_word_count;
        segments.push(segment);
        segment_ids.push(segment_id);
        segment_hashes.push(segment_hash);
    }

    let transcript_sha256 = compute_transcript_sha256(&segment_hashes);
    Ok(CommittedChannel {
        label: channel.label.to_string(),
        text: channel.text.to_string(),
        segments,
        segment_ids,
        segment_hashes,
        transcript_sha256,
        word_count,
    })
}

fn validate_claims_against_channels(
    claims: &[Value],
    channel_a_label: &str,
    channel_a_segment_ids: &[String],
    channel_b_label: &str,
    channel_b_segment_ids: &[String],
) -> Result<(), String> {
    for (claim_idx, claim) in claims.iter().enumerate() {
        let claim_id = required_str(claim, "claim_id").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        require_nonempty(claim_id, "claim_id").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        required_str(claim, "claim_text").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        let span_start = pointer_u64(claim, "/note_span/start").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        let span_end = pointer_u64(claim, "/note_span/end").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        if span_end < span_start {
            return Err(format!(
                "claims[{}]: note_span.end must be >= note_span.start",
                claim_idx
            ));
        }
        let claim_kind = required_str(claim, "claim_kind").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        if !CLAIM_KINDS.contains(&claim_kind) {
            return Err(format!(
                "claims[{}]: unknown claim_kind {}",
                claim_idx, claim_kind
            ));
        }

        let refs = required_array(claim, "transcript_refs").map_err(|e| {
            format!("claims[{}]: {}", claim_idx, e)
        })?;
        for (ref_idx, transcript_ref) in refs.iter().enumerate() {
            let channel = required_str(transcript_ref, "channel").map_err(|e| {
                format!("claims[{}].transcript_refs[{}]: {}", claim_idx, ref_idx, e)
            })?;
            let segment_ids_value = required_array(transcript_ref, "segment_ids").map_err(|e| {
                format!("claims[{}].transcript_refs[{}]: {}", claim_idx, ref_idx, e)
            })?;
            required_str(transcript_ref, "span_text").map_err(|e| {
                format!("claims[{}].transcript_refs[{}]: {}", claim_idx, ref_idx, e)
            })?;
            let known_ids = if channel == channel_a_label {
                channel_a_segment_ids
            } else if channel == channel_b_label {
                channel_b_segment_ids
            } else {
                return Err(format!(
                    "claims[{}].transcript_refs[{}]: unknown channel {}",
                    claim_idx, ref_idx, channel
                ));
            };
            for (seg_idx, segment_id_value) in segment_ids_value.iter().enumerate() {
                let segment_id = segment_id_value.as_str().ok_or_else(|| {
                    format!(
                        "claims[{}].transcript_refs[{}].segment_ids[{}] must be a string",
                        claim_idx, ref_idx, seg_idx
                    )
                })?;
                if !known_ids.iter().any(|known| known.as_str() == segment_id) {
                    return Err(format!(
                        "claims[{}].transcript_refs[{}]: unknown segment id {}",
                        claim_idx, ref_idx, segment_id
                    ));
                }
            }
        }
    }
    Ok(())
}

fn channel_json(channel: &CommittedChannel) -> Value {
    json!({
        "label": channel.label.clone(),
        "segment_count": channel.segments.len() as u64,
        "word_count": channel.word_count,
        "segment_ids": channel.segment_ids.clone(),
        "segment_sha256s": channel.segment_hashes.clone(),
        "transcript_sha256": channel.transcript_sha256.clone(),
        "segments": channel.segments.clone(),
    })
}

/// Compute the clinician-facing deterministic triage list.
///
/// Reasons are plain strings in fixed order:
/// `alignment_divergence`, `low_alignment_agreement`, `unbound_claim`,
/// `flagged_claim`. A claim with no transcript refs is both unbound and
/// flagged (the deterministic verdict engine emits the `unbound` flag), so an
/// uncited claim intentionally produces both review reasons.
pub fn compute_requires_review(
    alignment: &Value,
    verdict_map: &Value,
    agreement_ratio_threshold_milli: u64,
) -> Vec<String> {
    let mut reasons = Vec::new();
    let divergence_count = alignment
        .get("divergence_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if divergence_count > 0 {
        reasons.push(REVIEW_ALIGNMENT_DIVERGENCE.to_string());
    }
    let agreement_ratio = alignment
        .get("agreement_ratio_milli")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if agreement_ratio < agreement_ratio_threshold_milli {
        reasons.push(REVIEW_LOW_ALIGNMENT_AGREEMENT.to_string());
    }
    let empty_verdicts = Vec::new();
    let verdicts = verdict_map
        .get("verdicts")
        .and_then(Value::as_array)
        .unwrap_or(&empty_verdicts);
    let any_unbound = verdicts.iter().any(|verdict| {
        verdict.get("verdict").and_then(Value::as_str) == Some("unbound")
    });
    if any_unbound {
        reasons.push(REVIEW_UNBOUND_CLAIM.to_string());
    }
    let any_flagged = verdicts.iter().any(|verdict| {
        verdict
            .get("flags")
            .and_then(Value::as_array)
            .map(|flags| !flags.is_empty())
            .unwrap_or(false)
    });
    if any_flagged {
        reasons.push(REVIEW_FLAGGED_CLAIM.to_string());
    }
    reasons
}

/// Run the complete deterministic encounter pipeline.
///
/// The returned object has schema `alexandria.encounter-run.v1`. Its
/// `encounter_run_sha256` member is inserted last as `canon_sha256` of the
/// object before that member exists, matching the crate's hash-before-commit
/// idiom. The sign edit is part of the run even though the seal schema does
/// not reference edit events directly: the run hash is the terminal object
/// binding seal, verification artifacts, transcripts, and signature together.
pub fn run_encounter(input: &EncounterInput<'_>) -> Result<Value, String> {
    validate_input(input)?;

    let channel_a = commit_channel(&input.channel_a, "a", input.encounter_key)?;
    let channel_b = commit_channel(&input.channel_b, "b", input.encounter_key)?;
    validate_claims_against_channels(
        input.claims,
        &channel_a.label,
        &channel_a.segment_ids,
        &channel_b.label,
        &channel_b.segment_ids,
    )?;

    let alignment = compute_alignment(
        input.alignment_id,
        input.encounter_key,
        input.channel_a.label,
        input.channel_a.text,
        &channel_a.transcript_sha256,
        input.channel_b.label,
        input.channel_b.text,
        &channel_b.transcript_sha256,
        input.alignment_computed_ts_ns,
    );

    let claim_map = make_claim_map_at(
        input.claim_map_id,
        input.encounter_key,
        input.note_sha256,
        input.claims,
        input.claim_map_committed_ts_ns,
    );
    let claim_map_sha256 = owned_str_field(&claim_map, "claim_map_sha256")?;

    let verdict_map = compute_verdict_map(
        input.verdict_map_id,
        input.encounter_key,
        input.note_sha256,
        &claim_map_sha256,
        input.claims,
        input.verdict_map_computed_ts_ns,
    )?;

    let sign_edit = make_edit_at(
        input.sign_edit_id,
        input.encounter_key,
        input.note_sha256,
        input.note_sha256,
        input.editor_id_sha256,
        "sign",
        input.supersedes_edit_id,
        input.sign_edit_ts_ns,
    );

    let mut all_segment_hashes = channel_a.segment_hashes.clone();
    all_segment_hashes.extend(channel_b.segment_hashes.iter().cloned());
    let transcript_root = merkle_root(&all_segment_hashes);

    let alignment_sha256 = owned_str_field(&alignment, "alignment_sha256")?;
    let channel_ids = vec![channel_a.label.clone(), channel_b.label.clone()];
    let alignment_refs = vec![alignment_sha256];
    let claim_map_refs = vec![claim_map_sha256];
    let seal = make_seal_at(
        input.seal_id,
        input.encounter_key,
        input.window_open_ts_ns,
        input.window_close_ts_ns,
        &channel_ids,
        &all_segment_hashes,
        &alignment_refs,
        &claim_map_refs,
        input.audio_destroyed,
        input.destruction_method,
        input.destruction_attested_by,
    );

    let requires_review = compute_requires_review(
        &alignment,
        &verdict_map,
        input.review_agreement_threshold_milli,
    );

    let mut run = json!({
        "schema": ENCOUNTER_RUN_SCHEMA,
        "encounter_key": input.encounter_key,
        "transcripts": {
            "segmenting_rule": TRANSCRIPT_SEGMENTING_RULE,
            "transcript_sha256_construction": TRANSCRIPT_SHA256_CONSTRUCTION,
            "transcript_root_order": TRANSCRIPT_ROOT_ORDER,
            "channel_order": ["channel_a", "channel_b"],
            "channel_a": channel_json(&channel_a),
            "channel_b": channel_json(&channel_b),
            "transcript_root": transcript_root,
        },
        "alignment": alignment,
        "claim_map": claim_map,
        "verdict_map": verdict_map,
        "sign_edit": sign_edit,
        "seal": seal,
        "review_params": {
            "agreement_ratio_threshold_milli": input.review_agreement_threshold_milli,
        },
        "requires_review": requires_review,
    });
    let encounter_run_sha256 = canon_sha256(&run);
    run["encounter_run_sha256"] = json!(encounter_run_sha256);
    Ok(run)
}

fn verify_channel_transcript(
    channel: &Value,
    object_key: &str,
    id_role: &str,
    encounter_key: &str,
) -> Result<ChannelFacts, String> {
    let label = required_str(channel, "label")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    require_nonempty(label, "label").map_err(|e| format!("{}: {}", object_key, e))?;
    let segments = required_array(channel, "segments")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    let segment_id_values = required_array(channel, "segment_ids")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    let segment_hash_values = required_array(channel, "segment_sha256s")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    let declared_count = required_u64(channel, "segment_count")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    if declared_count != segments.len() as u64 {
        return Err(format!("{}: segment_count mismatch", object_key));
    }
    if segment_id_values.len() != segments.len() || segment_hash_values.len() != segments.len() {
        return Err(format!(
            "{}: segment id/hash arrays do not match segment count",
            object_key
        ));
    }

    let mut segment_ids = Vec::new();
    let mut segment_hashes = Vec::new();
    let mut texts = Vec::new();
    let mut total_words = 0u64;

    for (idx, segment) in segments.iter().enumerate() {
        let prefix = format!("{}.segments[{}]", object_key, idx);
        if segment.get("schema").and_then(Value::as_str) != Some(TRANSCRIPT_SEGMENT_SCHEMA) {
            return Err(format!("{}: wrong schema", prefix));
        }
        if !verify_segment(segment) {
            return Err(format!("{}: segment_sha256 mismatch", prefix));
        }
        if required_str(segment, "encounter_key")
            .map_err(|e| format!("{}: {}", prefix, e))?
            != encounter_key
        {
            return Err(format!("{}: encounter_key mismatch", prefix));
        }
        if required_str(segment, "channel")
            .map_err(|e| format!("{}: {}", prefix, e))?
            != label
        {
            return Err(format!("{}: channel label mismatch", prefix));
        }
        let seq = required_u64(segment, "seq")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        if seq != idx as u64 {
            return Err(format!("{}: sequence order mismatch", prefix));
        }
        let expected_id = encounter_segment_id(encounter_key, id_role, seq);
        let segment_id = required_str(segment, "segment_id")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        if segment_id != expected_id.as_str() {
            return Err(format!("{}: segment_id does not follow driver rule", prefix));
        }
        if segment_id_values[idx].as_str() != Some(segment_id) {
            return Err(format!("{}: segment_ids entry mismatch", prefix));
        }

        let text = required_str(segment, "text")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        if text.trim().is_empty() {
            return Err(format!("{}: whitespace-only segment violates splitting rule", prefix));
        }
        let word_count = required_u64(segment, "word_count")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        let expected_word_count = tokenize(text).len() as u64;
        if word_count != expected_word_count {
            return Err(format!("{}: word_count mismatch", prefix));
        }
        let t_start = required_u64(segment, "t_start_ns")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        let t_end = required_u64(segment, "t_end_ns")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        if t_end < t_start {
            return Err(format!("{}: t_end_ns before t_start_ns", prefix));
        }
        required_u64(segment, "committed_ts_ns")
            .map_err(|e| format!("{}: {}", prefix, e))?;

        let segment_hash = required_str(segment, "segment_sha256")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        require_sha256_hex(segment_hash, "segment_sha256")
            .map_err(|e| format!("{}: {}", prefix, e))?;
        if segment_hash_values[idx].as_str() != Some(segment_hash) {
            return Err(format!("{}: segment_sha256s entry mismatch", prefix));
        }

        total_words += word_count;
        segment_ids.push(segment_id.to_string());
        segment_hashes.push(segment_hash.to_string());
        texts.push(text.to_string());
    }

    let transcript_sha256 = required_str(channel, "transcript_sha256")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    require_sha256_hex(transcript_sha256, "transcript_sha256")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    let expected_transcript_sha256 = compute_transcript_sha256(&segment_hashes);
    if transcript_sha256 != expected_transcript_sha256.as_str() {
        return Err(format!("{}: transcript_sha256 mismatch", object_key));
    }
    let declared_word_count = required_u64(channel, "word_count")
        .map_err(|e| format!("{}: {}", object_key, e))?;
    if declared_word_count != total_words {
        return Err(format!("{}: channel word_count mismatch", object_key));
    }

    Ok(ChannelFacts {
        label: label.to_string(),
        text: texts.join("\n"),
        segment_ids,
        segment_hashes,
        transcript_sha256: transcript_sha256.to_string(),
        word_count: total_words,
    })
}

/// Verify a committed encounter-run object and, more importantly, the chain of
/// cross-references that makes it one evidence artifact rather than a bag of
/// independently valid-looking objects.
///
/// In addition to hash verification this function re-derives every derived
/// artifact available inside the run: transcript hashes, alignment, verdict
/// map, sign edit, seal, transcript root, and `requires_review`.
pub fn verify_encounter_run(run: &Value) -> Result<(), String> {
    if run.get("schema").and_then(Value::as_str) != Some(ENCOUNTER_RUN_SCHEMA) {
        return Err("wrong schema".into());
    }
    let stored_run_hash = required_str(run, "encounter_run_sha256")?;
    require_sha256_hex(stored_run_hash, "encounter_run_sha256")?;
    let mut stripped = run.clone();
    stripped
        .as_object_mut()
        .ok_or("encounter run not an object")?
        .remove("encounter_run_sha256");
    if canon_sha256(&stripped) != stored_run_hash {
        return Err("encounter_run_sha256 mismatch".into());
    }

    let encounter_key = required_str(run, "encounter_key")?;
    require_nonempty(encounter_key, "encounter_key")?;
    let transcripts = run
        .get("transcripts")
        .ok_or("missing transcripts")?;
    if required_str(transcripts, "segmenting_rule")? != TRANSCRIPT_SEGMENTING_RULE {
        return Err("transcripts segmenting_rule mismatch".into());
    }
    if required_str(transcripts, "transcript_sha256_construction")?
        != TRANSCRIPT_SHA256_CONSTRUCTION
    {
        return Err("transcripts transcript_sha256_construction mismatch".into());
    }
    if required_str(transcripts, "transcript_root_order")? != TRANSCRIPT_ROOT_ORDER {
        return Err("transcripts transcript_root_order mismatch".into());
    }
    let channel_order = required_array(transcripts, "channel_order")?;
    if channel_order.len() != 2
        || channel_order[0].as_str() != Some("channel_a")
        || channel_order[1].as_str() != Some("channel_b")
    {
        return Err("transcripts channel_order mismatch".into());
    }

    let channel_a_value = transcripts
        .get("channel_a")
        .ok_or("missing transcripts.channel_a")?;
    let channel_b_value = transcripts
        .get("channel_b")
        .ok_or("missing transcripts.channel_b")?;
    let facts_a = verify_channel_transcript(channel_a_value, "channel_a", "a", encounter_key)?;
    let facts_b = verify_channel_transcript(channel_b_value, "channel_b", "b", encounter_key)?;
    if facts_a.label == facts_b.label {
        return Err("channel labels must be distinct".into());
    }

    let mut all_segment_hashes = facts_a.segment_hashes.clone();
    all_segment_hashes.extend(facts_b.segment_hashes.iter().cloned());
    let expected_transcript_root = merkle_root(&all_segment_hashes);
    if required_str(transcripts, "transcript_root")? != expected_transcript_root.as_str() {
        return Err("transcripts transcript_root mismatch".into());
    }

    let alignment = run.get("alignment").ok_or("missing alignment")?;
    verify_alignment(alignment).map_err(|e| format!("alignment: {}", e))?;
    if required_str(alignment, "encounter_key")? != encounter_key {
        return Err("alignment encounter_key mismatch".into());
    }
    if pointer_str(alignment, "/channel_a/label")? != facts_a.label.as_str() {
        return Err("alignment channel_a label mismatch".into());
    }
    if pointer_str(alignment, "/channel_b/label")? != facts_b.label.as_str() {
        return Err("alignment channel_b label mismatch".into());
    }
    if pointer_str(alignment, "/channel_a/transcript_sha256")? != facts_a.transcript_sha256.as_str() {
        return Err("alignment channel_a transcript_sha256 mismatch".into());
    }
    if pointer_str(alignment, "/channel_b/transcript_sha256")? != facts_b.transcript_sha256.as_str() {
        return Err("alignment channel_b transcript_sha256 mismatch".into());
    }
    if pointer_u64(alignment, "/channel_a/word_count")? != facts_a.word_count {
        return Err("alignment channel_a word_count mismatch".into());
    }
    if pointer_u64(alignment, "/channel_b/word_count")? != facts_b.word_count {
        return Err("alignment channel_b word_count mismatch".into());
    }
    let alignment_id = required_str(alignment, "alignment_id")?;
    let alignment_ts = required_u64(alignment, "computed_ts_ns")?;
    let recomputed_alignment = compute_alignment(
        alignment_id,
        encounter_key,
        &facts_a.label,
        &facts_a.text,
        &facts_a.transcript_sha256,
        &facts_b.label,
        &facts_b.text,
        &facts_b.transcript_sha256,
        alignment_ts,
    );
    if &recomputed_alignment != alignment {
        return Err("alignment does not recompute from committed channel segments".into());
    }
    let alignment_sha256 = required_str(&recomputed_alignment, "alignment_sha256")?;
    require_sha256_hex(alignment_sha256, "alignment_sha256")?;

    let claim_map = run.get("claim_map").ok_or("missing claim_map")?;
    if claim_map.get("schema").and_then(Value::as_str) != Some(CLAIM_MAP_SCHEMA) {
        return Err("claim_map wrong schema".into());
    }
    if !verify_claim_map(claim_map) {
        return Err("claim_map_sha256 mismatch".into());
    }
    if required_str(claim_map, "encounter_key")? != encounter_key {
        return Err("claim_map encounter_key mismatch".into());
    }
    let note_sha256 = required_str(claim_map, "note_sha256")?;
    require_sha256_hex(note_sha256, "note_sha256")?;
    let claims = required_array(claim_map, "claims")?;
    validate_claims_against_channels(
        claims,
        &facts_a.label,
        &facts_a.segment_ids,
        &facts_b.label,
        &facts_b.segment_ids,
    )?;
    let claim_map_id = required_str(claim_map, "claim_map_id")?;
    let claim_map_ts = required_u64(claim_map, "committed_ts_ns")?;
    let recomputed_claim_map = make_claim_map_at(
        claim_map_id,
        encounter_key,
        note_sha256,
        claims,
        claim_map_ts,
    );
    if &recomputed_claim_map != claim_map {
        return Err("claim_map does not recompute".into());
    }
    let claim_map_sha256 = required_str(claim_map, "claim_map_sha256")?;
    require_sha256_hex(claim_map_sha256, "claim_map_sha256")?;

    let verdict_map = run.get("verdict_map").ok_or("missing verdict_map")?;
    verify_verdict_map(verdict_map).map_err(|e| format!("verdict_map: {}", e))?;
    if required_str(verdict_map, "encounter_key")? != encounter_key {
        return Err("verdict_map encounter_key mismatch".into());
    }
    if required_str(verdict_map, "note_sha256")? != note_sha256 {
        return Err("verdict_map note_sha256 mismatch".into());
    }
    if required_str(verdict_map, "claim_map_sha256")? != claim_map_sha256 {
        return Err("verdict_map claim_map_sha256 does not match claim map".into());
    }
    let verdict_map_id = required_str(verdict_map, "verdict_map_id")?;
    let verdict_map_ts = required_u64(verdict_map, "computed_ts_ns")?;
    let recomputed_verdict_map = compute_verdict_map(
        verdict_map_id,
        encounter_key,
        note_sha256,
        claim_map_sha256,
        claims,
        verdict_map_ts,
    )
    .map_err(|e| format!("verdict_map recomputation failed: {}", e))?;
    if &recomputed_verdict_map != verdict_map {
        return Err("verdict_map does not recompute from claim map claims".into());
    }

    let sign_edit = run.get("sign_edit").ok_or("missing sign_edit")?;
    if sign_edit.get("schema").and_then(Value::as_str) != Some(EDIT_EVENT_SCHEMA) {
        return Err("sign_edit wrong schema".into());
    }
    if !verify_edit(sign_edit) {
        return Err("edit_sha256 mismatch".into());
    }
    if required_str(sign_edit, "encounter_key")? != encounter_key {
        return Err("sign_edit encounter_key mismatch".into());
    }
    if required_str(sign_edit, "edit_kind")? != "sign" {
        return Err("sign_edit edit_kind must be sign".into());
    }
    if required_str(sign_edit, "note_sha256_before")? != note_sha256
        || required_str(sign_edit, "note_sha256_after")? != note_sha256
    {
        return Err("sign_edit note hashes do not match claim map note".into());
    }
    let editor_id_sha256 = required_str(sign_edit, "editor_id_sha256")?;
    require_sha256_hex(editor_id_sha256, "editor_id_sha256")?;
    let sign_edit_id = required_str(sign_edit, "edit_id")?;
    let sign_edit_ts = required_u64(sign_edit, "ts_ns")?;
    let supersedes = match sign_edit.get("supersedes") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or("sign_edit supersedes must be a string")?,
        ),
    };
    let recomputed_edit = make_edit_at(
        sign_edit_id,
        encounter_key,
        note_sha256,
        note_sha256,
        editor_id_sha256,
        "sign",
        supersedes,
        sign_edit_ts,
    );
    if &recomputed_edit != sign_edit {
        return Err("sign_edit does not recompute".into());
    }

    let seal = run.get("seal").ok_or("missing seal")?;
    if seal.get("schema").and_then(Value::as_str) != Some(ENCOUNTER_SEAL_SCHEMA) {
        return Err("seal wrong schema".into());
    }
    if !verify_seal(seal) {
        return Err("seal_sha256 mismatch".into());
    }
    if required_str(seal, "encounter_key")? != encounter_key {
        return Err("seal encounter_key mismatch".into());
    }
    let window_open = required_u64(seal, "window_open_ts_ns")?;
    let window_close = required_u64(seal, "window_close_ts_ns")?;
    if window_close < window_open {
        return Err("seal window closes before it opens".into());
    }
    let seal_channel_ids = string_array(seal, "channel_ids")?;
    if seal_channel_ids != vec![facts_a.label.clone(), facts_b.label.clone()] {
        return Err("seal channel_ids do not match committed channels".into());
    }
    let seal_alignment_refs = string_array(seal, "alignment_refs")?;
    if seal_alignment_refs != vec![alignment_sha256.to_string()] {
        return Err("seal alignment_refs do not reference alignment_sha256".into());
    }
    let seal_claim_map_refs = string_array(seal, "claim_map_refs")?;
    if seal_claim_map_refs != vec![claim_map_sha256.to_string()] {
        return Err("seal claim_map_refs do not reference claim_map_sha256".into());
    }
    if required_str(seal, "transcript_root")? != expected_transcript_root.as_str() {
        return Err("seal transcript_root mismatch".into());
    }
    let destruction = seal
        .get("destruction_attestation")
        .ok_or("missing seal destruction_attestation")?;
    let audio_destroyed = required_bool(destruction, "audio_destroyed")?;
    let destruction_method = required_str(destruction, "destruction_method")?;
    let attested_by = required_str(destruction, "attested_by")?;
    let seal_id = required_str(seal, "seal_id")?;
    let recomputed_seal = make_seal_at(
        seal_id,
        encounter_key,
        window_open,
        window_close,
        &seal_channel_ids,
        &all_segment_hashes,
        &seal_alignment_refs,
        &seal_claim_map_refs,
        audio_destroyed,
        destruction_method,
        attested_by,
    );
    if &recomputed_seal != seal {
        return Err("seal does not recompute from committed transcript leaves".into());
    }

    let review_params = run
        .get("review_params")
        .ok_or("missing review_params")?;
    let review_threshold = required_u64(review_params, "agreement_ratio_threshold_milli")?;
    if review_threshold > 1000 {
        return Err("review agreement threshold must be <= 1000".into());
    }
    let expected_review = compute_requires_review(alignment, verdict_map, review_threshold);
    let actual_review = run
        .get("requires_review")
        .ok_or("missing requires_review")?;
    if actual_review != &json!(expected_review) {
        return Err("requires_review does not match deterministic triage recomputation".into());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        compute_transcript_sha256, run_encounter, split_transcript_lines, verify_encounter_run,
        EncounterChannelInput, EncounterInput, SegmentTiming, ENCOUNTER_RUN_SCHEMA,
        REVIEW_ALIGNMENT_DIVERGENCE, REVIEW_FLAGGED_CLAIM, REVIEW_LOW_ALIGNMENT_AGREEMENT,
        REVIEW_UNBOUND_CLAIM,
    };
    use crate::canon::canon_sha256;
    use serde_json::{json, Value};

    const T0: u64 = 1_800_000_000_000_000_000;
    const NOTE_SHA: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const EDITOR_SHA: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const ZERO_SHA: &str =
        "0000000000000000000000000000000000000000000000000000000000000000";

    fn refresh_hash(value: &mut Value, field: &str) {
        if let Some(obj) = value.as_object_mut() {
            obj.remove(field);
        }
        let hash = canon_sha256(value);
        if let Some(obj) = value.as_object_mut() {
            obj.insert(field.to_string(), json!(hash));
        }
    }

    fn fixture_input<'a>(
        text_a: &'a str,
        text_b: &'a str,
        timings_a: &'a [SegmentTiming],
        timings_b: &'a [SegmentTiming],
        claims: &'a [Value],
    ) -> EncounterInput<'a> {
        EncounterInput {
            encounter_key: "enc-test-001",
            channel_a: EncounterChannelInput {
                label: "chan-a-model-v1",
                text: text_a,
                segment_timings: timings_a,
            },
            channel_b: EncounterChannelInput {
                label: "chan-b-model-v2",
                text: text_b,
                segment_timings: timings_b,
            },
            note_sha256: NOTE_SHA,
            claims,
            alignment_id: "align-test-001",
            claim_map_id: "cm-test-001",
            verdict_map_id: "vm-test-001",
            seal_id: "seal-test-001",
            sign_edit_id: "edit-test-001",
            editor_id_sha256: EDITOR_SHA,
            supersedes_edit_id: None,
            alignment_computed_ts_ns: T0 + 10_000,
            claim_map_committed_ts_ns: T0 + 20_000,
            verdict_map_computed_ts_ns: T0 + 30_000,
            sign_edit_ts_ns: T0 + 40_000,
            window_open_ts_ns: T0,
            window_close_ts_ns: T0 + 100_000,
            destruction_method: "zeroize-after-streaming-verify",
            destruction_attested_by: "capture-node-key-sha256-test",
            audio_destroyed: true,
            review_agreement_threshold_milli: 950,
        }
    }

    fn fixture_claims() -> Vec<Value> {
        vec![
            json!({
                "claim_id": "claim-001",
                "note_span": {"start": 0, "end": 25},
                "claim_text": "patient denies chest pain",
                "transcript_refs": [{
                    "channel": "chan-a-model-v1",
                    "segment_ids": ["enc-test-001:a:segment:000000"],
                    "span_text": "Patient denies chest pain."
                }],
                "claim_kind": "history"
            }),
            json!({
                "claim_id": "claim-002",
                "note_span": {"start": 26, "end": 59},
                "claim_text": "patient has no shortness of breath",
                "transcript_refs": [{
                    "channel": "chan-b-model-v2",
                    "segment_ids": ["enc-test-001:b:segment:000001"],
                    "span_text": "No shortness of breath."
                }],
                "claim_kind": "examination"
            }),
            json!({
                "claim_id": "claim-003",
                "note_span": {"start": 60, "end": 91},
                "claim_text": "patient takes ramipril daily",
                "transcript_refs": [],
                "claim_kind": "medication"
            }),
        ]
    }

    fn fixture_run() -> Value {
        let text_a = "Patient denies chest pain.\nNo shortness of breath.";
        let text_b = "Patient describes chest pain.\nNo shortness of breath.";
        let timings_a = [
            SegmentTiming {
                t_start_ns: T0,
                t_end_ns: T0 + 1_000,
                committed_ts_ns: T0 + 1_100,
            },
            SegmentTiming {
                t_start_ns: T0 + 2_000,
                t_end_ns: T0 + 3_000,
                committed_ts_ns: T0 + 3_100,
            },
        ];
        let timings_b = [
            SegmentTiming {
                t_start_ns: T0,
                t_end_ns: T0 + 1_000,
                committed_ts_ns: T0 + 1_200,
            },
            SegmentTiming {
                t_start_ns: T0 + 2_000,
                t_end_ns: T0 + 3_000,
                committed_ts_ns: T0 + 3_200,
            },
        ];
        let claims = fixture_claims();
        let input = fixture_input(text_a, text_b, &timings_a, &timings_b, &claims);
        run_encounter(&input).expect("fixture encounter must run")
    }

    #[test]
    fn line_splitting_is_deterministic_and_skips_blank_lines() {
        assert_eq!(
            split_transcript_lines("one\r\n two \n\n   \nthree"),
            vec!["one", " two ", "three"]
        );
        assert!(split_transcript_lines("").is_empty());
    }

    #[test]
    fn synthetic_encounter_end_to_end_verifies_and_surfaces_review() {
        let run = fixture_run();
        assert_eq!(run["schema"], json!(ENCOUNTER_RUN_SCHEMA));
        assert!(run["encounter_run_sha256"].as_str().unwrap().len() == 64);
        assert!(verify_encounter_run(&run).is_ok());
        assert_eq!(
            run["requires_review"],
            json!([
                REVIEW_ALIGNMENT_DIVERGENCE,
                REVIEW_LOW_ALIGNMENT_AGREEMENT,
                REVIEW_UNBOUND_CLAIM,
                REVIEW_FLAGGED_CLAIM,
            ])
        );
        assert_eq!(run["alignment"]["divergence_count"], json!(1));
        assert_eq!(run["verdict_map"]["verdict_counts"]["unbound"], json!(1));
        assert_eq!(
            run["seal"]["transcript_root"],
            run["transcripts"]["transcript_root"]
        );

        let a_hashes = run["transcripts"]["channel_a"]["segment_sha256s"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<String>>();
        assert_eq!(
            run["transcripts"]["channel_a"]["transcript_sha256"],
            json!(compute_transcript_sha256(&a_hashes))
        );
    }

    #[test]
    fn determinism_byte_identical_for_same_inputs() {
        let first = fixture_run();
        let second = fixture_run();
        assert_eq!(first["encounter_run_sha256"], second["encounter_run_sha256"]);
    }

    #[test]
    fn nested_tamper_is_detected() {
        let mut tampered = fixture_run();
        tampered["alignment"]["divergence_count"] = json!(0);
        assert!(verify_encounter_run(&tampered).is_err());
    }

    #[test]
    fn recomputed_outer_hash_does_not_launder_nested_tamper() {
        let mut tampered = fixture_run();
        tampered["alignment"]["divergence_count"] = json!(0);
        refresh_hash(&mut tampered, "encounter_run_sha256");
        let err = verify_encounter_run(&tampered).expect_err("tamper must fail verification");
        assert!(err.contains("alignment"));
    }

    #[test]
    fn verdict_claim_map_cross_reference_corruption_is_detected() {
        let mut corrupted = fixture_run();
        corrupted["verdict_map"]["claim_map_sha256"] = json!(ZERO_SHA);
        refresh_hash(&mut corrupted["verdict_map"], "verdict_map_sha256");
        refresh_hash(&mut corrupted, "encounter_run_sha256");
        let err = verify_encounter_run(&corrupted)
            .expect_err("corrupted verdict-map cross-reference must fail");
        assert!(
            err.contains("claim_map_sha256"),
            "unexpected error: {}",
            err
        );
    }

    #[test]
    fn seal_alignment_cross_reference_corruption_is_detected() {
        let mut corrupted = fixture_run();
        corrupted["seal"]["alignment_refs"] = json!([ZERO_SHA]);
        refresh_hash(&mut corrupted["seal"], "seal_sha256");
        refresh_hash(&mut corrupted, "encounter_run_sha256");
        let err = verify_encounter_run(&corrupted)
            .expect_err("corrupted seal cross-reference must fail");
        assert!(
            err.contains("alignment_refs") || err.contains("seal does not recompute"),
            "unexpected error: {}",
            err
        );
    }
}

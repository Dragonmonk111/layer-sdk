//! align.rs — deterministic two-channel transcript alignment verifier.
//!
//! The epistemic core of the speech vertical: two independent transcription
//! channels capture the same encounter inside the ephemeral window. Before the
//! audio is destroyed, this module computes a span-level agreement/divergence
//! map between them — pure integer dynamic programming, no float, no randomness,
//! no I/O. Same inputs -> same bytes -> same alignment_sha256, forever.
//!
//! The output object (schema alexandria.alignment.v1) is committable evidence:
//! it is what survives after the ground truth is gone. Agreement spans carry
//! word ranges only (recoverable from the committed transcripts); divergence
//! spans carry the actual words, because a divergence is exactly what a reviewer
//! must see — "denies chest pain" vs "describes chest pain" is the difference
//! between a correct record and a dangerous one.
//!
//! Algorithm: Needleman-Wunsch global alignment over normalized word tokens.
//! Integer scores, fixed tie-break order (diagonal, then up, then left) —
//! documented here so independent implementations can reproduce byte-identically.
//! v1 uses a full DP matrix: O(n*m) memory. Consultation-length transcripts
//! (~2-5k words/channel) fit comfortably; banded/windowed alignment over
//! timestamp-anchored segments is a documented future optimization, NOT a
//! correctness requirement, because channels are time-aligned by capture.

use serde_json::{json, Value};

use crate::canon::canon_sha256;

/// Fixed scoring parameters — part of the committed provenance.
pub const MATCH_SCORE: i32 = 2;
pub const MISMATCH_SCORE: i32 = -1;
pub const GAP_SCORE: i32 = -2;
pub const TIE_BREAK_ORDER: &str = "diagonal-up-left";

/// Normalize raw transcript text into a word token stream.
/// Lowercase; tokens split on whitespace; each token keeps only alphanumeric
/// characters (Unicode-aware). Empty tokens dropped. Deterministic.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let tok: String = raw
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        if !tok.is_empty() {
            out.push(tok);
        }
    }
    out
}

/// Needleman-Wunsch global alignment. Returns the aligned path as pairs of
/// word indices: (Some(i), Some(j)) diagonal, (Some(i), None) means the word
/// is present in channel A only, (None, Some(j)) present in channel B only.
///
/// Deterministic: integer arithmetic; backtracking tries diagonal, then up,
/// then left, in that fixed order — the first consistent predecessor wins.
fn align_words(a: &[String], b: &[String]) -> Vec<(Option<usize>, Option<usize>)> {
    let n = a.len();
    let m = b.len();
    if n == 0 && m == 0 {
        return Vec::new();
    }
    let w = m + 1;
    // flat row-major matrix, (n+1) x (m+1)
    let mut dp = vec![0i32; (n + 1) * (m + 1)];
    for i in 1..=n {
        dp[i * w] = dp[(i - 1) * w] + GAP_SCORE;
    }
    for j in 1..=m {
        dp[j] = dp[j - 1] + GAP_SCORE;
    }
    for i in 1..=n {
        for j in 1..=m {
            let cost = if a[i - 1] == b[j - 1] {
                MATCH_SCORE
            } else {
                MISMATCH_SCORE
            };
            let diag = dp[(i - 1) * w + (j - 1)] + cost;
            let up = dp[(i - 1) * w + j] + GAP_SCORE;
            let left = dp[i * w + (j - 1)] + GAP_SCORE;
            dp[i * w + j] = diag.max(up).max(left);
        }
    }
    // backtrack
    let mut path: Vec<(Option<usize>, Option<usize>)> = Vec::new();
    let mut i = n;
    let mut j = m;
    while i > 0 || j > 0 {
        let cur = dp[i * w + j];
        if i > 0 && j > 0 {
            let cost = if a[i - 1] == b[j - 1] {
                MATCH_SCORE
            } else {
                MISMATCH_SCORE
            };
            if cur == dp[(i - 1) * w + (j - 1)] + cost {
                path.push((Some(i - 1), Some(j - 1)));
                i -= 1;
                j -= 1;
                continue;
            }
        }
        if i > 0 && cur == dp[(i - 1) * w + j] + GAP_SCORE {
            path.push((Some(i - 1), None));
            i -= 1;
            continue;
        }
        // left must hold — by construction one of the three always does
        path.push((None, Some(j - 1)));
        j -= 1;
    }
    path.reverse();
    path
}

/// A compressed alignment span. Word ranges are [start, end) into each
/// channel's token vector; an empty range means no words from that channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub agreement: bool,
    pub a_start: usize,
    pub a_end: usize,
    pub b_start: usize,
    pub b_end: usize,
}

/// Compress an alignment path into maximal agreement/divergence spans.
pub fn compress_spans(
    a: &[String],
    b: &[String],
    path: &[(Option<usize>, Option<usize>)],
) -> Vec<Span> {
    let mut spans: Vec<Span> = Vec::new();
    // per-channel cursors through the path
    let mut ai = 0usize;
    let mut bi = 0usize;
    // current open span state: (agreement, a_start, b_start)
    let mut open: Option<(bool, usize, usize)> = None;

    fn close(
        spans: &mut Vec<Span>,
        open: &mut Option<(bool, usize, usize)>,
        ai: usize,
        bi: usize,
    ) {
        if let Some((agr, a_s, b_s)) = open.take() {
            spans.push(Span {
                agreement: agr,
                a_start: a_s,
                a_end: ai,
                b_start: b_s,
                b_end: bi,
            });
        }
    }

    for pair in path {
        let is_match = matches!(pair, (Some(x), Some(y)) if a[*x] == b[*y]);
        let continuing = matches!(open, Some((agr, _, _)) if agr == is_match);
        if !continuing {
            close(&mut spans, &mut open, ai, bi);
            open = Some((is_match, ai, bi));
        }
        match pair {
            (Some(_), Some(_)) => {
                ai += 1;
                bi += 1;
            }
            (Some(_), None) => {
                ai += 1;
            }
            (None, Some(_)) => {
                bi += 1;
            }
            (None, None) => unreachable!("align path never yields empty pair"),
        }
    }
    close(&mut spans, &mut open, ai, bi);
    spans
}

fn join_range(words: &[String], start: usize, end: usize) -> String {
    words[start..end].join(" ")
}

/// Compute the committed alignment object for two transcription channels.
///
/// `transcript_sha256_*` commit the full source transcripts (produced by the
/// capture pipeline); this function consumes plain text and word-tokenizes
/// deterministically. `computed_ts_ns` is an input — the function itself is
/// pure.
pub fn compute_alignment(
    alignment_id: &str,
    encounter_key: &str,
    label_a: &str,
    text_a: &str,
    transcript_sha256_a: &str,
    label_b: &str,
    text_b: &str,
    transcript_sha256_b: &str,
    computed_ts_ns: u64,
) -> Value {
    let wa = tokenize(text_a);
    let wb = tokenize(text_b);
    let path = align_words(&wa, &wb);
    let spans = compress_spans(&wa, &wb, &path);

    let mut matched: u64 = 0;
    for (pa, pb) in &path {
        if let (Some(x), Some(y)) = (pa, pb) {
            if wa[*x] == wb[*y] {
                matched += 1;
            }
        }
    }
    let denom = wa.len().max(wb.len()) as u64;
    let ratio_milli = if denom == 0 {
        1000u64
    } else {
        matched * 1000 / denom
    };

    let mut span_objs = Vec::new();
    let mut divergence_count = 0u64;
    for sp in &spans {
        let mut obj = json!({
            "kind": if sp.agreement { "agreement" } else { "divergence" },
            "a_start": sp.a_start,
            "a_end": sp.a_end,
            "b_start": sp.b_start,
            "b_end": sp.b_end,
        });
        if !sp.agreement {
            divergence_count += 1;
            obj["a_text"] = json!(join_range(&wa, sp.a_start, sp.a_end));
            obj["b_text"] = json!(join_range(&wb, sp.b_start, sp.b_end));
        }
        span_objs.push(obj);
    }

    let mut alignment = json!({
        "schema": "alexandria.alignment.v1",
        "alignment_id": alignment_id,
        "encounter_key": encounter_key,
        "channel_a": {
            "label": label_a,
            "transcript_sha256": transcript_sha256_a,
            "word_count": wa.len(),
        },
        "channel_b": {
            "label": label_b,
            "transcript_sha256": transcript_sha256_b,
            "word_count": wb.len(),
        },
        "params": {
            "match_score": MATCH_SCORE,
            "mismatch_score": MISMATCH_SCORE,
            "gap_score": GAP_SCORE,
            "tie_break": TIE_BREAK_ORDER,
        },
        "spans": span_objs,
        "span_count": spans.len(),
        "divergence_count": divergence_count,
        "agreement_ratio_milli": ratio_milli,
        "computed_ts_ns": computed_ts_ns,
    });
    let h = canon_sha256(&alignment);
    alignment["alignment_sha256"] = json!(h);
    alignment
}

/// Structural verification of a committed alignment object: hash recomputation
/// and internal consistency of span bookkeeping. Does not re-run the DP —
/// full recomputation requires the source transcripts, which is the job of an
/// independent re-verifier holding the encounter evidence pack.
pub fn verify_alignment(alignment: &Value) -> Result<(), String> {
    if alignment.get("schema").and_then(Value::as_str) != Some("alexandria.alignment.v1") {
        return Err("wrong schema".into());
    }
    let stored = alignment
        .get("alignment_sha256")
        .and_then(Value::as_str)
        .ok_or("missing alignment_sha256")?
        .to_string();
    let mut stripped = alignment.clone();
    stripped
        .as_object_mut()
        .ok_or("alignment not an object")?
        .remove("alignment_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("alignment_sha256 mismatch".into());
    }
    let spans = alignment
        .get("spans")
        .and_then(Value::as_array)
        .ok_or("missing spans")?;
    // spans must tile both channels contiguously and exhaustively
    let mut a_cur = 0u64;
    let mut b_cur = 0u64;
    let mut div_count = 0u64;
    for sp in spans {
        let a_s = sp.get("a_start").and_then(Value::as_u64).ok_or("a_start")?;
        let a_e = sp.get("a_end").and_then(Value::as_u64).ok_or("a_end")?;
        let b_s = sp.get("b_start").and_then(Value::as_u64).ok_or("b_start")?;
        let b_e = sp.get("b_end").and_then(Value::as_u64).ok_or("b_end")?;
        if a_s != a_cur || b_s != b_cur {
            return Err("spans not contiguous".into());
        }
        let kind = sp.get("kind").and_then(Value::as_str).ok_or("kind")?;
        if kind == "divergence" {
            div_count += 1;
            if sp.get("a_text").is_none() || sp.get("b_text").is_none() {
                return Err("divergence span missing text".into());
            }
        } else if kind != "agreement" {
            return Err("unknown span kind".into());
        }
        a_cur = a_e;
        b_cur = b_e;
    }
    let wc_a = alignment
        .pointer("/channel_a/word_count")
        .and_then(Value::as_u64)
        .ok_or("channel_a word_count")?;
    let wc_b = alignment
        .pointer("/channel_b/word_count")
        .and_then(Value::as_u64)
        .ok_or("channel_b word_count")?;
    if a_cur != wc_a || b_cur != wc_b {
        return Err("spans do not exhaust word streams".into());
    }
    let declared_div = alignment
        .get("divergence_count")
        .and_then(Value::as_u64)
        .ok_or("divergence_count")?;
    if div_count != declared_div {
        return Err("divergence_count mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn align_two(a: &str, b: &str) -> Value {
        compute_alignment(
            "test-align-1",
            "enc-test",
            "chanA",
            a,
            "deadbeef",
            "chanB",
            b,
            "cafebabe",
            1_700_000_000_000_000_000,
        )
    }

    #[test]
    fn tokenize_normalizes_case_and_punctuation() {
        let toks = tokenize("Patient denies chest-pain. Chest pain!");
        assert_eq!(
            toks,
            vec!["patient", "denies", "chestpain", "chest", "pain"]
        );
    }

    #[test]
    fn identical_transcripts_single_agreement_span() {
        let t = "the patient denies chest pain and shortness of breath";
        let al = align_two(t, t);
        assert_eq!(al["span_count"], json!(1));
        assert_eq!(al["divergence_count"], json!(0));
        assert_eq!(al["agreement_ratio_milli"], json!(1000));
        assert_eq!(al["spans"][0]["kind"], json!("agreement"));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn planted_substitution_is_localized_with_words() {
        let a = "the patient denies chest pain today";
        let b = "the patient describes chest pain today";
        let al = align_two(a, b);
        assert_eq!(al["divergence_count"], json!(1));
        let spans = al["spans"].as_array().unwrap();
        let div = spans
            .iter()
            .find(|s| s["kind"] == json!("divergence"))
            .unwrap();
        assert_eq!(div["a_text"], json!("denies"));
        assert_eq!(div["b_text"], json!("describes"));
        // flanking spans are agreement
        assert_eq!(spans[0]["kind"], json!("agreement"));
        assert_eq!(spans.last().unwrap()["kind"], json!("agreement"));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn planted_insertion_only_in_one_channel() {
        let a = "patient is stable no fever";
        let b = "patient is stable no fever and no rash";
        let al = align_two(a, b);
        assert_eq!(al["divergence_count"], json!(1));
        let spans = al["spans"].as_array().unwrap();
        let div = spans
            .iter()
            .find(|s| s["kind"] == json!("divergence"))
            .unwrap();
        assert_eq!(div["a_text"], json!(""));
        assert_eq!(div["b_text"], json!("and no rash"));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn planted_deletion_is_visible() {
        let a = "no allergies reported patient is stable";
        let b = "patient is stable";
        let al = align_two(a, b);
        assert_eq!(al["divergence_count"], json!(1));
        let spans = al["spans"].as_array().unwrap();
        let div = spans
            .iter()
            .find(|s| s["kind"] == json!("divergence"))
            .unwrap();
        assert_eq!(div["a_text"], json!("no allergies reported"));
        assert_eq!(div["b_text"], json!(""));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn empty_transcripts_align_cleanly() {
        let al = align_two("", "");
        assert_eq!(al["span_count"], json!(0));
        assert_eq!(al["agreement_ratio_milli"], json!(1000));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn completely_different_transcripts_ratio_zero() {
        let al = align_two("alpha beta gamma", "delta epsilon zeta");
        assert_eq!(al["agreement_ratio_milli"], json!(0));
        assert!(verify_alignment(&al).is_ok());
    }

    #[test]
    fn determinism_byte_identical() {
        let a = "the quick brown fox jumps over the lazy dog";
        let b = "the quick brown fox jumped over a lazy dog";
        let al1 = align_two(a, b);
        let al2 = align_two(a, b);
        assert_eq!(al1["alignment_sha256"], al2["alignment_sha256"]);
    }

    #[test]
    fn hash_tamper_detected() {
        let a = "patient denies chest pain";
        let b = "patient denies chest pain";
        let mut al = align_two(a, b);
        al["agreement_ratio_milli"] = json!(999);
        assert!(verify_alignment(&al).is_err());
    }

    #[test]
    fn clinical_headline_case_denies_vs_describes() {
        // the medico-legal divergence the entire vertical exists to catch
        let a = "patient denies chest pain denies shortness of breath no nausea";
        let b = "patient describes chest pain denies shortness of breath no nausea";
        let al = align_two(a, b);
        let spans = al["spans"].as_array().unwrap();
        let div = spans
            .iter()
            .find(|s| s["kind"] == json!("divergence"))
            .expect("must find divergence");
        assert_eq!(div["a_text"], json!("denies"));
        assert_eq!(div["b_text"], json!("describes"));
        // ratio: 9 of 10 words match
        assert_eq!(al["agreement_ratio_milli"], json!(9 * 1000 / 10));
    }

    #[test]
    fn consultation_scale_performance_and_structure() {
        // 600 words per channel with three planted divergences
        let base: Vec<String> = (0..600).map(|i| format!("w{}", i % 50)).collect();
        let ta = base.join(" ");
        let mut mod_words = base.clone();
        mod_words[100] = "planted".to_string();
        mod_words[300] = "changed".to_string();
        mod_words[500] = "altered".to_string();
        let tb = mod_words.join(" ");
        let al = align_two(&ta, &tb);
        assert_eq!(al["divergence_count"], json!(3));
        assert!(verify_alignment(&al).is_ok());
    }
}

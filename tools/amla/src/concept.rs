//! concept.rs — deterministic clinical concept extraction for the speech
//! vertical consultation companion.
//!
//! This module is a committed-vocabulary measurement instrument, not a clinical
//! model. It extracts a small, explicit set of clinical concept classes from
//! committed transcript text using integer-simple rules only. The same input
//! bytes always produce the same concepts, ordering, and canonical JSON bytes.
//!
//! ## Normalization instrument (part of the measurement)
//!
//! Raw text is normalized into positional words as follows:
//!
//! 1. Unicode alphanumeric characters form words; every non-alphanumeric
//!    character is a separator.
//! 2. Words are Unicode-lowercased.
//! 3. Word positions are the zero-based ordinals of the generated word stream.
//!    Original byte offsets are retained so `evidence_text` is the exact input
//!    slice covering the matched words, including internal spaces/punctuation.
//! 4. `.`, `!`, `?`, `;`, `:`, CR, and LF are hard sentence/segment breaks for
//!    negation scope. A dot between digits is a decimal point instead.
//! 5. `/` and decimal-point positions are retained as flags on the following
//!    word. This is necessary to distinguish `148/92` and `38.5` after
//!    punctuation-insensitive normalization.
//!
//! This deliberately differs from `align::tokenize`: alignment strips
//! punctuation inside whitespace tokens (`148/92` -> `14892`), while concept
//! extraction treats punctuation as a token boundary (`148/92` -> `148`,
//! `92`, with a slash flag). That difference is required for positional
//! multiword matching and measurement parsing. Both are deterministic; they
//! are instruments for different measurements.
//!
//! ## Extraction algorithm (part of the measurement)
//!
//! 1. Independent lexicon scans are run for symptoms, drugs, examination
//!    terms, body systems, and plan actions. At each word position every
//!    committed surface form is tested in table order. The longest matching
//!    surface form at that position wins; ties keep the earlier table entry.
//!    On a hit the scan advances past the hit, so matches inside one lexicon
//!    are non-overlapping. The five lexicon passes are independent, so a span
//!    may produce concepts in more than one category (for example
//!    `neurological examination` is both a body-system mention and an
//!    examination concept). Cross-category overlap is intentional.
//! 2. Measurements are scanned with fixed priority at each position: blood
//!    pressure, then pulse/heart-rate, then temperature. A successful pattern
//!    consumes its full numeric expression.
//! 3. Duration and drug-dose scans consume their full number+unit expression.
//!    Decimal expressions are not extracted in cv-v001 and are explicitly
//!    guarded against accidental fractional-part extraction.
//! 4. Negation is lexical and local: a concept is `negated=true` when a
//!    committed cue appears within four words before the concept start or two
//!    words after the concept end. Scanning does not cross hard breaks. The
//!    contrastive/scope words `but`, `however`, `although`, `though`, `yet`,
//!    and `except` terminate the scan. This handles `no chest pain`, `denies
//!    shortness of breath`, and trailing speech such as `chest pain — no`,
//!    but it is not a dependency parse and cannot resolve all scope ambiguity.
//! 5. Plan actions are linked to the nearest adjacent extracted object in a
//!    committed priority class (drug, drug dose, examination, measurement,
//!    symptom, body system): up to five words after the action or two words
//!    before it. The link is evidence of adjacency only, not semantic
//!    attachment certainty.
//! 6. Hits are sorted by start word ascending, end word descending, category,
//!    canonical id, then detection rule. Concept ids are assigned after
//!    sorting as `c000001`, `c000002`, ... . Ids are therefore stable for a
//!    fixed input and vocabulary, but are occurrence identifiers rather than
//!    semantic identifiers.
//!
//! Fixed normalizations: week = 7 days, month = 30 days, year = 365 days.
//! Temperatures are represented in integer tenths of a Celsius degree.
//!
//! Honest extraction limitations are documented at the bottom of the module:
//! this is a recall-oriented deterministic substrate for downstream red-flag
//! evaluation, not a complete clinical NLP system.

use serde_json::{json, Map, Value};

use crate::canon::canon_sha256;

/// Version of the committed extraction vocabulary and pattern rules.
pub const CONCEPT_VOCAB_VERSION: &str = "cv-v001";

/// Fixed concept category vocabulary.
pub const CONCEPT_CATEGORIES: &[&str] = &[
    "symptom",
    "duration",
    "drug",
    "drug_dose",
    "measurement",
    "examination_finding",
    "plan_action",
    "body_system",
];

/// Local negation cue vocabulary. Conceptually aligned with the claim-check
/// cue taxonomy, but committed independently here because concept extraction
/// is a separate measurement instrument.
pub const CONCEPT_NEGATION_CUES: &[&str] = &[
    "no",
    "not",
    "denies",
    "denied",
    "deny",
    "negative",
    "without",
    "never",
    "none",
    "absence",
    "absent",
    "noncontributory",
    "unremarkable",
];

/// Committed negation-window parameters.
pub const NEGATION_PREFIX_WINDOW: usize = 4;
pub const NEGATION_SUFFIX_WINDOW: usize = 2;

/// Contrastive/scope boundary words for the local negation scan.
pub const NEGATION_SCOPE_BREAKS: &[&str] =
    &["but", "however", "although", "though", "yet", "except"];

/// Committed symptom lexicon: (surface form, canonical concept id).
/// Surface forms are lowercase alphanumeric words separated by single spaces.
pub const SYMPTOM_LEXICON: &[(&str, &str)] = &[
    ("shortness of breath", "shortness_of_breath"),
    ("short of breath", "shortness_of_breath"),
    ("breathlessness", "shortness_of_breath"),
    ("dyspnoea", "shortness_of_breath"),
    ("dyspnea", "shortness_of_breath"),
    ("chest pain", "chest_pain"),
    ("chest pains", "chest_pain"),
    ("headache", "headache"),
    ("headaches", "headache"),
    ("nausea", "nausea"),
    ("vomiting", "vomiting"),
    ("visual changes", "visual_changes"),
    ("blurred vision", "visual_changes"),
    ("fever", "fever"),
    ("fevers", "fever"),
    ("dizziness", "dizziness"),
    ("palpitations", "palpitations"),
    ("cough", "cough"),
    ("abdominal pain", "abdominal_pain"),
    ("back pain", "back_pain"),
    ("fatigue", "fatigue"),
    ("weight loss", "weight_loss"),
    ("neck stiffness", "neck_stiffness"),
    ("rash", "rash"),
    ("swelling", "swelling"),
    ("oedema", "swelling"),
    ("edema", "swelling"),
    ("syncope", "syncope"),
    ("fainting", "syncope"),
    ("seizure", "seizure"),
    ("seizures", "seizure"),
    ("fit", "seizure"),
    ("fits", "seizure"),
    ("confusion", "confusion"),
    ("weakness", "weakness"),
    ("numbness", "numbness"),
    ("sweating", "sweating"),
    ("diaphoresis", "sweating"),
];

/// Committed drug lexicon: (surface form, canonical drug id). Class terms are
/// represented as drug-category concepts whose canonical id is the class id;
/// `DRUG_CLASS_MEMBERSHIP` carries the pharmacological mapping.
pub const DRUG_LEXICON: &[(&str, &str)] = &[
    ("ramipril", "ramipril"),
    ("amlodipine", "amlodipine"),
    ("metformin", "metformin"),
    ("atorvastatin", "atorvastatin"),
    ("simvastatin", "simvastatin"),
    ("omeprazole", "omeprazole"),
    ("amoxicillin", "amoxicillin"),
    ("penicillin", "penicillin"),
    ("ibuprofen", "ibuprofen"),
    ("naproxen", "naproxen"),
    ("nsaid", "nsaid"),
    ("nsaids", "nsaid"),
    ("paracetamol", "paracetamol"),
    ("salbutamol", "salbutamol"),
    ("sertraline", "sertraline"),
    ("levothyroxine", "levothyroxine"),
    ("bisoprolol", "bisoprolol"),
    ("losartan", "losartan"),
    ("gliclazide", "gliclazide"),
    ("insulin", "insulin"),
    ("warfarin", "warfarin"),
    ("aspirin", "aspirin"),
    ("prednisolone", "prednisolone"),
    ("ace inhibitor", "ace_inhibitor"),
    ("angiotensin receptor blocker", "arb"),
    ("beta blocker", "beta_blocker"),
    ("statin", "statin"),
    ("biguanide", "biguanide"),
];

/// Correct pharmacological class membership for the committed drug lexicon.
/// Losartan is an ARB, not an ACE inhibitor. Aspirin is both an antiplatelet
/// in the usual low-dose GP sense and pharmacologically an NSAID; both are
/// committed rather than silently choosing one frame.
pub const DRUG_CLASS_MEMBERSHIP: &[(&str, &[&str])] = &[
    ("ramipril", &["ace_inhibitor"]),
    ("amlodipine", &["calcium_channel_blocker"]),
    ("metformin", &["biguanide"]),
    ("atorvastatin", &["statin"]),
    ("simvastatin", &["statin"]),
    ("omeprazole", &["proton_pump_inhibitor"]),
    ("amoxicillin", &["penicillin_antibiotic"]),
    ("penicillin", &["penicillin_antibiotic"]),
    ("ibuprofen", &["nsaid"]),
    ("naproxen", &["nsaid"]),
    ("nsaid", &["nsaid"]),
    ("paracetamol", &["analgesic"]),
    ("salbutamol", &["short_acting_beta2_agonist", "bronchodilator"]),
    ("sertraline", &["ssri"]),
    ("levothyroxine", &["thyroid_hormone"]),
    ("bisoprolol", &["beta_blocker"]),
    ("losartan", &["arb"]),
    ("gliclazide", &["sulfonylurea"]),
    ("insulin", &["insulin"]),
    ("warfarin", &["anticoagulant"]),
    ("aspirin", &["antiplatelet", "nsaid"]),
    ("prednisolone", &["corticosteroid"]),
    ("ace_inhibitor", &["ace_inhibitor"]),
    ("arb", &["arb"]),
    ("beta_blocker", &["beta_blocker"]),
    ("statin", &["statin"]),
    ("biguanide", &["biguanide"]),
];

/// Committed duration number+unit vocabulary:
/// (unit surface form, canonical unit, fixed days per unit). Number parsing is
/// algorithmic (digits plus English number words), while this table commits the
/// accepted unit vocabulary and integer day normalization.
pub const DURATION_PATTERNS: &[(&str, &str, u64)] = &[
    ("day", "day", 1),
    ("days", "day", 1),
    ("week", "week", 7),
    ("weeks", "week", 7),
    ("month", "month", 30),
    ("months", "month", 30),
    ("year", "year", 365),
    ("years", "year", 365),
];

/// Committed measurement pattern identifiers and the canonical measurement
/// they produce: (pattern identifier, canonical measurement id). The pattern
/// syntax itself is integer-simple and documented in the extraction algorithm;
/// this table pins which patterns are part of cv-v001.
pub const MEASUREMENT_PATTERNS: &[(&str, &str)] = &[
    ("bp_slash_digits", "blood_pressure"),
    ("bp_over", "blood_pressure"),
    ("pulse_number", "heart_rate"),
    ("heart_rate_number", "heart_rate"),
    ("temperature_integer", "temperature"),
    ("temperature_decimal_digits", "temperature"),
    ("temperature_spoken_decimal", "temperature"),
];

/// Committed plan-action lexicon: (surface form, canonical action id).
pub const PLAN_ACTION_LEXICON: &[(&str, &str)] = &[
    ("follow up", "follow_up"),
    ("followup", "follow_up"),
    ("increase", "increase"),
    ("increased", "increase"),
    ("increasing", "increase"),
    ("decrease", "decrease"),
    ("decreased", "decrease"),
    ("decreasing", "decrease"),
    ("reduce", "decrease"),
    ("reduced", "decrease"),
    ("start", "start"),
    ("started", "start"),
    ("starting", "start"),
    ("stop", "stop"),
    ("stopped", "stop"),
    ("stopping", "stop"),
    ("continue", "continue"),
    ("continued", "continue"),
    ("continuing", "continue"),
    ("refer", "refer"),
    ("referred", "refer"),
    ("referral", "refer"),
    ("order", "order"),
    ("ordered", "order"),
    ("check", "check"),
    ("checked", "check"),
    ("review", "review"),
    ("reviewed", "review"),
];

/// Committed examination lexicon: (surface form, canonical examination id).
pub const EXAMINATION_LEXICON: &[(&str, &str)] = &[
    ("blood pressure", "blood_pressure"),
    ("pulse", "pulse"),
    ("heart sounds", "heart_sounds"),
    ("chest examination", "chest_examination"),
    ("chest exam", "chest_examination"),
    ("neurological examination", "neurological_examination"),
    ("neurological exam", "neurological_examination"),
    ("fundoscopy", "fundoscopy"),
    ("back of the eyes", "fundoscopy"),
];

/// Explicit body-system vocabulary. This intentionally does not infer a body
/// system from every anatomical noun; doing so would be a different, more
/// error-prone instrument. Anatomical inference is a documented v002 candidate.
pub const BODY_SYSTEM_LEXICON: &[(&str, &str)] = &[
    ("cardiovascular", "cardiovascular"),
    ("cardiac", "cardiovascular"),
    ("respiratory", "respiratory"),
    ("neurological", "neurological"),
    ("neurologic", "neurological"),
    ("nervous system", "neurological"),
    ("gastrointestinal", "gastrointestinal"),
    ("musculoskeletal", "musculoskeletal"),
    ("dermatological", "dermatological"),
    ("endocrine", "endocrine"),
    ("renal", "renal"),
    ("urinary", "urinary"),
    ("psychiatric", "psychiatric"),
    ("mental health", "psychiatric"),
];

/// Number of words around a dose in which a drug mention is linkable.
pub const DOSE_DRUG_PREFIX_WINDOW: usize = 4;
pub const DOSE_DRUG_SUFFIX_WINDOW: usize = 3;

/// Number of words around a plan action in which an object is linkable.
pub const PLAN_OBJECT_SUFFIX_WINDOW: usize = 5;
pub const PLAN_OBJECT_PREFIX_WINDOW: usize = 2;

#[derive(Debug, Clone)]
struct NormWord {
    text: String,
    start_byte: usize,
    end_byte: usize,
    hard_break_before: bool,
    slash_before: bool,
    decimal_before: bool,
}

#[derive(Debug, Clone)]
struct Hit {
    category: &'static str,
    canonical: String,
    start_word: usize,
    end_word: usize,
    evidence_text: String,
    negated: bool,
    detection_rule: String,
    attributes: Vec<(String, Value)>,
}

fn is_hard_break_char(c: char) -> bool {
    matches!(c, '.' | '!' | '?' | ';' | ':' | '\n' | '\r')
}

/// Positional normalization described in the module documentation.
fn normalize_words(text: &str) -> Vec<NormWord> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut cur_start = 0usize;
    let mut cur_hard_before = false;
    let mut cur_slash_before = false;
    let mut cur_decimal_before = false;
    let mut pending_hard = false;
    let mut pending_slash = false;
    let mut pending_decimal = false;

    for idx in 0..chars.len() {
        let (byte, ch) = chars[idx];
        if ch.is_alphanumeric() {
            if !in_word {
                in_word = true;
                cur_start = byte;
                cur_hard_before = pending_hard;
                cur_slash_before = pending_slash;
                cur_decimal_before = pending_decimal;
                pending_hard = false;
                pending_slash = false;
                pending_decimal = false;
            }
            for lower in ch.to_lowercase() {
                cur.push(lower);
            }
        } else {
            let was_in_word = in_word;
            let cur_was_ascii_digits =
                !cur.is_empty() && cur.bytes().all(|b| b.is_ascii_digit());
            if in_word {
                out.push(NormWord {
                    text: cur.clone(),
                    start_byte: cur_start,
                    end_byte: byte,
                    hard_break_before: cur_hard_before,
                    slash_before: cur_slash_before,
                    decimal_before: cur_decimal_before,
                });
                cur.clear();
                in_word = false;
            }

            let next_is_ascii_digit = chars
                .get(idx + 1)
                .map(|(_, next)| next.is_ascii_digit())
                .unwrap_or(false);
            let decimal_point =
                ch == '.' && was_in_word && cur_was_ascii_digits && next_is_ascii_digit;
            if decimal_point {
                pending_decimal = true;
            } else if is_hard_break_char(ch) {
                pending_hard = true;
            }
            if ch == '/' {
                pending_slash = true;
            }
        }
    }

    if in_word {
        out.push(NormWord {
            text: cur,
            start_byte: cur_start,
            end_byte: text.len(),
            hard_break_before: cur_hard_before,
            slash_before: cur_slash_before,
            decimal_before: cur_decimal_before,
        });
    }
    out
}

fn evidence_slice(original: &str, words: &[NormWord], start: usize, end: usize) -> String {
    if start >= end || end > words.len() {
        return String::new();
    }
    original[words[start].start_byte..words[end - 1].end_byte].to_string()
}

fn phrase_len(phrase: &str) -> usize {
    phrase.split_whitespace().count()
}

fn phrase_matches(words: &[NormWord], start: usize, phrase: &str) -> bool {
    let mut idx = start;
    for part in phrase.split_whitespace() {
        let Some(word) = words.get(idx) else {
            return false;
        };
        if word.text != part {
            return false;
        }
        // A multiword lexical concept must not cross a hard sentence/segment
        // boundary. Ordinary commas and dashes remain transparent.
        if idx > start && word.hard_break_before {
            return false;
        }
        idx += 1;
    }
    true
}

fn best_lexicon_match<'a>(
    words: &[NormWord],
    start: usize,
    lexicon: &'a [(&str, &str)],
) -> Option<(&'a str, &'a str, usize)> {
    let mut best: Option<(&'a str, &'a str, usize)> = None;
    let mut best_len = 0usize;
    for &(surface, canonical) in lexicon {
        let len = phrase_len(surface);
        // Strictly greater: equal-length ties keep the earlier committed table
        // entry, making tie-breaking part of the versioned instrument.
        if len > best_len && phrase_matches(words, start, surface) {
            best = Some((surface, canonical, len));
            best_len = len;
        }
    }
    best
}

fn scan_lexicon(
    words: &[NormWord],
    original: &str,
    lexicon: &[(&str, &str)],
    category: &'static str,
    rule_kind: &str,
) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        if let Some((surface, canonical, len)) = best_lexicon_match(words, i, lexicon) {
            out.push(Hit {
                category,
                canonical: canonical.to_string(),
                start_word: i,
                end_word: i + len,
                evidence_text: evidence_slice(original, words, i, i + len),
                negated: false,
                detection_rule: format!("lexicon:{}:{}", rule_kind, surface),
                attributes: Vec::new(),
            });
            i += len;
        } else {
            i += 1;
        }
    }
    out
}

/// Return the committed pharmacological classes for a canonical drug id.
pub fn drug_classes(canonical: &str) -> &'static [&'static str] {
    for &(drug, classes) in DRUG_CLASS_MEMBERSHIP {
        if drug == canonical {
            return classes;
        }
    }
    &[]
}

fn unit_value(tok: &str) -> Option<u64> {
    match tok {
        "zero" => Some(0),
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        _ => None,
    }
}

fn teen_value(tok: &str) -> Option<u64> {
    match tok {
        "ten" => Some(10),
        "eleven" => Some(11),
        "twelve" => Some(12),
        "thirteen" => Some(13),
        "fourteen" => Some(14),
        "fifteen" => Some(15),
        "sixteen" => Some(16),
        "seventeen" => Some(17),
        "eighteen" => Some(18),
        "nineteen" => Some(19),
        _ => None,
    }
}

fn tens_value(tok: &str) -> Option<u64> {
    match tok {
        "twenty" => Some(20),
        "thirty" => Some(30),
        "forty" => Some(40),
        "fifty" => Some(50),
        "sixty" => Some(60),
        "seventy" => Some(70),
        "eighty" => Some(80),
        "ninety" => Some(90),
        _ => None,
    }
}

fn digit_value(tok: &str, max_digits: usize) -> Option<u64> {
    if tok.is_empty() || tok.len() > max_digits {
        return None;
    }
    if !tok.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    tok.parse::<u64>().ok()
}

/// Parse a spoken English integer from zero through ninety-nine.
/// Compound tens (`twenty one`) are consumed. Word positions never cross a
/// hard sentence break.
fn parse_number_words_0_99(words: &[NormWord], pos: usize) -> Option<(u64, usize)> {
    let tok = words.get(pos)?.text.as_str();
    if let Some(tens) = tens_value(tok) {
        if let Some(next) = words.get(pos + 1) {
            if !next.hard_break_before {
                if let Some(unit) = unit_value(next.text.as_str()) {
                    return Some((tens + unit, 2));
                }
            }
        }
        return Some((tens, 1));
    }
    if let Some(teen) = teen_value(tok) {
        return Some((teen, 1));
    }
    if let Some(unit) = unit_value(tok) {
        return Some((unit, 1));
    }
    None
}

fn parse_number_0_99_any(words: &[NormWord], pos: usize) -> Option<(u64, usize)> {
    let tok = words.get(pos)?.text.as_str();
    if let Some(v) = digit_value(tok, 2) {
        return Some((v, 1));
    }
    parse_number_words_0_99(words, pos)
}

/// Parse an integer for doses/durations/measurements. ASCII digit tokens up to
/// nine digits are accepted as one token; spoken words are accepted through
/// ninety-nine (covering and extending the committed one..thirty requirement).
fn parse_number_value(words: &[NormWord], pos: usize) -> Option<(u64, usize)> {
    let tok = words.get(pos)?.text.as_str();
    if let Some(v) = digit_value(tok, 9) {
        return Some((v, 1));
    }
    parse_number_words_0_99(words, pos)
}

fn parse_duration_number(words: &[NormWord], pos: usize) -> Option<(u64, usize)> {
    let tok = words.get(pos)?.text.as_str();
    if tok == "a" || tok == "an" {
        return Some((1, 1));
    }
    parse_number_value(words, pos)
}

fn duration_unit_days(tok: &str) -> Option<(u64, &'static str)> {
    for &(surface, canonical, days) in DURATION_PATTERNS {
        if surface == tok {
            return Some((days, canonical));
        }
    }
    None
}

/// True when a numeric token is either side of a decimal expression. Decimal
/// doses/durations are unsupported in cv-v001; without this guard the
/// fractional half of `2.5 mg` or `two point five milligrams` would be
/// falsely extracted as an integer 5 mg dose.
fn touches_decimal_expression(words: &[NormWord], pos: usize) -> bool {
    if words[pos].decimal_before {
        return true;
    }
    if words
        .get(pos + 1)
        .map(|next| next.decimal_before || next.text == "point")
        .unwrap_or(false)
    {
        return true;
    }
    pos > 0 && words[pos - 1].text == "point"
}

fn scan_durations(words: &[NormWord], original: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        if !touches_decimal_expression(words, i) {
            if let Some((quantity, number_len)) = parse_duration_number(words, i) {
                let unit_idx = i + number_len;
                if let Some(unit_word) = words.get(unit_idx) {
                    if !unit_word.hard_break_before {
                        if let Some((days_per, unit)) = duration_unit_days(unit_word.text.as_str()) {
                            let end = unit_idx + 1;
                            let mut start = i;
                            let mut rule = "pattern:duration:number_unit";
                            // Include a directly preceding "for" in the evidence:
                            // "for a week" is the dominant spoken duration frame.
                            if i > 0 && words[i - 1].text == "for" && !words[i].hard_break_before {
                                start = i - 1;
                                rule = "pattern:duration:for_number_unit";
                            }
                            out.push(Hit {
                                category: "duration",
                                canonical: "duration".to_string(),
                                start_word: start,
                                end_word: end,
                                evidence_text: evidence_slice(original, words, start, end),
                                negated: false,
                                detection_rule: rule.to_string(),
                                attributes: vec![
                                    ("quantity".to_string(), json!(quantity)),
                                    ("unit".to_string(), json!(unit)),
                                    ("days".to_string(), json!(quantity * days_per)),
                                ],
                            });
                            i = end;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

fn dose_unit(tok: &str) -> Option<&'static str> {
    match tok {
        "mg" | "milligram" | "milligrams" => Some("mg"),
        "microgram" | "micrograms" | "mcg" => Some("microgram"),
        "g" | "gram" | "grams" => Some("gram"),
        _ => None,
    }
}

fn linked_drug(drug_hits: &[Hit], dose_start: usize, dose_end: usize) -> Option<String> {
    let mut candidates: Vec<(usize, usize, usize, String)> = Vec::new();
    for drug in drug_hits {
        if drug.end_word <= dose_start {
            let distance = dose_start - drug.end_word;
            if distance <= DOSE_DRUG_PREFIX_WINDOW {
                // direction 0 = preceding; preceding wins an exact distance tie.
                candidates.push((distance, 0usize, drug.start_word, drug.canonical.clone()));
            }
        } else if drug.start_word >= dose_end {
            let distance = drug.start_word - dose_end;
            if distance <= DOSE_DRUG_SUFFIX_WINDOW {
                candidates.push((distance, 1usize, drug.start_word, drug.canonical.clone()));
            }
        }
    }
    candidates.sort();
    candidates.into_iter().next().map(|entry| entry.3)
}

fn scan_drug_doses(words: &[NormWord], original: &str, drug_hits: &[Hit]) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        if !touches_decimal_expression(words, i) {
            if let Some((amount, number_len)) = parse_number_value(words, i) {
                let unit_idx = i + number_len;
                if let Some(unit_word) = words.get(unit_idx) {
                    if !unit_word.hard_break_before {
                        if let Some(unit) = dose_unit(unit_word.text.as_str()) {
                            let end = unit_idx + 1;
                            let mut attributes = vec![
                                ("amount".to_string(), json!(amount)),
                                ("unit".to_string(), json!(unit)),
                            ];
                            if let Some(drug) = linked_drug(drug_hits, i, end) {
                                attributes.push(("drug".to_string(), json!(drug)));
                            }
                            out.push(Hit {
                                category: "drug_dose",
                                canonical: "drug_dose".to_string(),
                                start_word: i,
                                end_word: end,
                                evidence_text: evidence_slice(original, words, i, end),
                                negated: false,
                                detection_rule: "pattern:drug_dose:number_unit".to_string(),
                                attributes,
                            });
                            i = end;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// Parse one BP component. In addition to ordinary integers this recognizes
/// the clinical spoken pair form: `one forty eight` = 148 and
/// `two thirty five` = 235. Standard hundred forms are also recognized:
/// `one hundred forty eight`, `one hundred and forty eight`.
fn parse_bp_number(words: &[NormWord], pos: usize) -> Option<(u64, usize)> {
    let tok = words.get(pos)?.text.as_str();
    if let Some(v) = digit_value(tok, 3) {
        return Some((v, 1));
    }

    if let Some(hundreds_digit) = unit_value(tok) {
        if hundreds_digit > 0 {
            if let Some(hundred_word) = words.get(pos + 1) {
                if hundred_word.text == "hundred" && !hundred_word.hard_break_before {
                    let mut len = 2usize;
                    let mut value = hundreds_digit * 100;
                    if let Some(and_word) = words.get(pos + len) {
                        if and_word.text == "and" && !and_word.hard_break_before {
                            len += 1;
                        }
                    }
                    let rest_word_is_hard_break = words
                        .get(pos + len)
                        .map(|word| word.hard_break_before)
                        .unwrap_or(false);
                    if !rest_word_is_hard_break {
                        if let Some((rest, rest_len)) = parse_number_0_99_any(words, pos + len) {
                            value += rest;
                            len += rest_len;
                        }
                    }
                    if value <= 999 {
                        return Some((value, len));
                    }
                }
            }

            // Clinical spoken digit+pair style. Require the pair to be at
            // least ten so `one five` is not silently reinterpreted as 105.
            if let Some((rest, rest_len)) = parse_number_0_99_any(words, pos + 1) {
                if rest >= 10 && !words[pos + 1].hard_break_before {
                    let value = hundreds_digit * 100 + rest;
                    if value <= 999 {
                        return Some((value, 1 + rest_len));
                    }
                }
            }
        }
    }

    parse_number_0_99_any(words, pos)
}

fn plausible_bp(systolic: u64, diastolic: u64) -> bool {
    (50..=260).contains(&systolic) && (20..=180).contains(&diastolic) && systolic > diastolic
}

fn bp_match_at(words: &[NormWord], pos: usize) -> Option<(usize, u64, u64, &'static str)> {
    // Digit/slash form: normalization yields `148`, `92`, with slash_before
    // on `92`. Whitespace around the slash is tolerated.
    if let Some(systolic) = digit_value(words.get(pos)?.text.as_str(), 3) {
        if let Some(diastolic_word) = words.get(pos + 1) {
            if diastolic_word.slash_before {
                if let Some(diastolic) = digit_value(diastolic_word.text.as_str(), 3) {
                    if plausible_bp(systolic, diastolic) {
                        return Some((
                            pos + 2,
                            systolic,
                            diastolic,
                            "bp_slash_digits",
                        ));
                    }
                }
            }
        }
    }

    // Explicit `over` form, digit or spoken.
    let (systolic, systolic_len) = parse_bp_number(words, pos)?;
    let over_pos = pos + systolic_len;
    let over = words.get(over_pos)?;
    if over.text != "over" || over.hard_break_before {
        return None;
    }
    let dia_pos = over_pos + 1;
    if words.get(dia_pos)?.hard_break_before {
        return None;
    }
    let (diastolic, diastolic_len) = parse_bp_number(words, dia_pos)?;
    if !plausible_bp(systolic, diastolic) {
        return None;
    }
    Some((dia_pos + diastolic_len, systolic, diastolic, "bp_over"))
}

fn has_bp_context(words: &[NormWord], measurement_start: usize) -> bool {
    let lower = measurement_start.saturating_sub(6);
    for i in lower..measurement_start {
        if words[i].text == "bp" {
            return true;
        }
        if i + 1 < measurement_start
            && words[i].text == "blood"
            && words[i + 1].text == "pressure"
        {
            return true;
        }
    }
    false
}

fn pulse_match_at(words: &[NormWord], pos: usize) -> Option<(usize, u64, &'static str)> {
    let (prefix_len, rule) = if words.get(pos)?.text == "pulse" {
        (1usize, "pulse_number")
    } else if phrase_matches(words, pos, "heart rate") {
        (2usize, "heart_rate_number")
    } else {
        return None;
    };

    let mut value_pos = pos + prefix_len;
    if words
        .get(value_pos)
        .map(|w| w.text == "is" || w.text == "was")
        .unwrap_or(false)
    {
        value_pos += 1;
    }
    if words.get(value_pos)?.hard_break_before {
        return None;
    }
    // Heart rate is an integer measurement in cv-v001. Do not silently
    // truncate a decimal expression to its integer part.
    if touches_decimal_expression(words, value_pos) {
        return None;
    }
    let (value, len) = parse_number_value(words, value_pos)?;
    if !(20..=250).contains(&value) {
        return None;
    }
    Some((value_pos + len, value, rule))
}

fn single_digit_value(tok: &str) -> Option<u64> {
    if let Some(v) = digit_value(tok, 1) {
        return Some(v);
    }
    unit_value(tok)
}

fn plausible_temperature_tenths(tenths: u64) -> bool {
    // Celsius only: 25.0..=45.0 degrees. Fahrenheit values are deliberately
    // not guessed; see limitations.
    (250..=450).contains(&tenths)
}

fn temperature_match_at(words: &[NormWord], pos: usize) -> Option<(usize, u64, &'static str)> {
    // Typed decimal form: `38.5 degrees` normalizes to `38`, `5`, `degrees`
    // with a decimal flag on `5`. Require byte adjacency across the dot so
    // `38 . 5` is not reinterpreted as a decimal.
    if let Some(whole) = digit_value(words.get(pos)?.text.as_str(), 2) {
        if let Some(frac_word) = words.get(pos + 1) {
            if frac_word.decimal_before
                && frac_word.start_byte == words[pos].end_byte + 1
                && frac_word.text.len() == 1
            {
                if let Some(frac) = digit_value(frac_word.text.as_str(), 1) {
                    if words.get(pos + 2).map(|w| w.text.as_str()) == Some("degrees") {
                        let tenths = whole * 10 + frac;
                        if plausible_temperature_tenths(tenths) {
                            return Some((pos + 3, tenths, "temperature_decimal_digits"));
                        }
                    }
                }
            }
        }
    }

    let (whole, whole_len) = parse_number_value(words, pos)?;
    let after = pos + whole_len;
    if words.get(after).map(|w| w.text.as_str()) == Some("degrees") {
        let tenths = whole * 10;
        if plausible_temperature_tenths(tenths) {
            return Some((after + 1, tenths, "temperature_integer"));
        }
    }

    // Spoken decimal: `thirty eight point five degrees`.
    if words.get(after).map(|w| w.text.as_str()) == Some("point") {
        if let Some(frac_word) = words.get(after + 1) {
            if let Some(frac) = single_digit_value(frac_word.text.as_str()) {
                if words.get(after + 2).map(|w| w.text.as_str()) == Some("degrees") {
                    let tenths = whole * 10 + frac;
                    if plausible_temperature_tenths(tenths) {
                        return Some((after + 3, tenths, "temperature_spoken_decimal"));
                    }
                }
            }
        }
    }
    None
}

fn measurement_rule(pattern: &str, canonical: &str) -> String {
    // The pattern is internal and already committed in MEASUREMENT_PATTERNS;
    // this lookup keeps the table and emitted rule names tied together.
    let committed = MEASUREMENT_PATTERNS
        .iter()
        .any(|&(name, measurement)| name == pattern && measurement == canonical);
    debug_assert!(committed);
    format!("pattern:measurement:{}", pattern)
}

fn scan_measurements(words: &[NormWord], original: &str) -> Vec<Hit> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < words.len() {
        if let Some((end, systolic, diastolic, pattern)) = bp_match_at(words, i) {
            out.push(Hit {
                category: "measurement",
                canonical: "blood_pressure".to_string(),
                start_word: i,
                end_word: end,
                evidence_text: evidence_slice(original, words, i, end),
                negated: false,
                detection_rule: measurement_rule(pattern, "blood_pressure"),
                attributes: vec![
                    ("systolic".to_string(), json!(systolic)),
                    ("diastolic".to_string(), json!(diastolic)),
                    ("bp_context".to_string(), json!(has_bp_context(words, i))),
                ],
            });
            i = end;
            continue;
        }

        if let Some((end, value, pattern)) = pulse_match_at(words, i) {
            out.push(Hit {
                category: "measurement",
                canonical: "heart_rate".to_string(),
                start_word: i,
                end_word: end,
                evidence_text: evidence_slice(original, words, i, end),
                negated: false,
                detection_rule: measurement_rule(pattern, "heart_rate"),
                attributes: vec![("value_bpm".to_string(), json!(value))],
            });
            i = end;
            continue;
        }

        if let Some((end, tenths, pattern)) = temperature_match_at(words, i) {
            out.push(Hit {
                category: "measurement",
                canonical: "temperature".to_string(),
                start_word: i,
                end_word: end,
                evidence_text: evidence_slice(original, words, i, end),
                negated: false,
                detection_rule: measurement_rule(pattern, "temperature"),
                attributes: vec![("value_tenths_celsius".to_string(), json!(tenths))],
            });
            i = end;
            continue;
        }

        i += 1;
    }
    out
}

fn is_negation_cue(word: &str) -> bool {
    CONCEPT_NEGATION_CUES.contains(&word)
}

fn is_negation_scope_break(word: &str) -> bool {
    NEGATION_SCOPE_BREAKS.contains(&word)
}

fn negation_for_span(words: &[NormWord], start: usize, end: usize) -> bool {
    // Preceding window. `words[pos].hard_break_before` marks a boundary
    // immediately before the word at `pos`; checking it before stepping left
    // prevents scope from crossing into a prior sentence/segment.
    let mut steps = 0usize;
    let mut pos = start;
    while pos > 0 && steps < NEGATION_PREFIX_WINDOW {
        if words[pos].hard_break_before {
            break;
        }
        pos -= 1;
        steps += 1;
        let tok = words[pos].text.as_str();
        if is_negation_scope_break(tok) {
            break;
        }
        if is_negation_cue(tok) {
            return true;
        }
    }

    // Trailing window for spoken repair/confirmation patterns such as
    // "chest pain — no". Hard breaks suppress trailing scope, so a following
    // sentence like "No nausea" is not misread as negating chest pain.
    let upper = (end + NEGATION_SUFFIX_WINDOW).min(words.len());
    for idx in end..upper {
        if words[idx].hard_break_before {
            break;
        }
        let tok = words[idx].text.as_str();
        if is_negation_scope_break(tok) {
            break;
        }
        if is_negation_cue(tok) {
            return true;
        }
    }
    false
}

fn attribute_string<'a>(hit: &'a Hit, key: &str) -> Option<&'a str> {
    hit.attributes
        .iter()
        .find(|(name, _)| name.as_str() == key)
        .and_then(|(_, value)| value.as_str())
}

fn plan_object_priority(category: &str) -> Option<usize> {
    match category {
        "drug" => Some(0),
        "drug_dose" => Some(1),
        "examination_finding" => Some(2),
        "measurement" => Some(3),
        "symptom" => Some(4),
        "body_system" => Some(5),
        _ => None,
    }
}

fn find_plan_object(hits: &[Hit], plan_index: usize) -> Option<(String, String)> {
    let plan = &hits[plan_index];
    let mut candidates: Vec<(usize, usize, usize, String, String)> = Vec::new();
    for (idx, other) in hits.iter().enumerate() {
        if idx == plan_index {
            continue;
        }
        let Some(priority) = plan_object_priority(other.category) else {
            continue;
        };
        let distance = if other.start_word >= plan.end_word {
            let distance = other.start_word - plan.end_word;
            if distance > PLAN_OBJECT_SUFFIX_WINDOW {
                continue;
            }
            distance
        } else if other.end_word <= plan.start_word {
            let distance = plan.start_word - other.end_word;
            if distance > PLAN_OBJECT_PREFIX_WINDOW {
                continue;
            }
            distance
        } else {
            continue;
        };

        // For a linked dose, use its drug attribute when present: "continue
        // five milligrams of ramipril" is more useful as object=ramipril than
        // as object=drug_dose.
        let object = if other.category == "drug_dose" {
            attribute_string(other, "drug")
                .unwrap_or(other.canonical.as_str())
                .to_string()
        } else {
            other.canonical.clone()
        };
        candidates.push((
            distance,
            priority,
            other.start_word,
            object,
            other.category.to_string(),
        ));
    }
    candidates.sort();
    candidates
        .into_iter()
        .next()
        .map(|(_, _, _, object, category)| (object, category))
}

fn cmp_str(a: &str, b: &str) -> std::cmp::Ordering {
    if a < b {
        std::cmp::Ordering::Less
    } else if a > b {
        std::cmp::Ordering::Greater
    } else {
        std::cmp::Ordering::Equal
    }
}

fn hit_to_json(hit: &Hit, ordinal: usize) -> Value {
    let mut attributes = Map::new();
    for (key, value) in &hit.attributes {
        attributes.insert(key.clone(), value.clone());
    }
    json!({
        "concept_id": format!("c{:06}", ordinal),
        "category": hit.category,
        "canonical": hit.canonical.clone(),
        "evidence_text": hit.evidence_text.clone(),
        "negated": hit.negated,
        "detection_rule": hit.detection_rule.clone(),
        "start_word": hit.start_word,
        "end_word": hit.end_word,
        "attributes": Value::Object(attributes),
    })
}

/// Extract deterministic clinical concepts from committed transcript text.
///
/// The required object members are `concept_id`, `category`, `canonical`,
/// `evidence_text`, `negated`, and `detection_rule`. This implementation also
/// commits `start_word`/`end_word` (end-exclusive positions in the normalized
/// word stream) and an `attributes` object carrying typed values such as
/// duration days, BP integers, dose amounts, drug classes, and plan links.
pub fn extract_concepts(text: &str) -> Vec<Value> {
    let words = normalize_words(text);
    let mut hits = Vec::new();

    hits.extend(scan_lexicon(
        &words,
        text,
        SYMPTOM_LEXICON,
        "symptom",
        "symptom",
    ));

    let mut drug_hits = scan_lexicon(&words, text, DRUG_LEXICON, "drug", "drug");
    for hit in &mut drug_hits {
        let classes = json!(drug_classes(hit.canonical.as_str()));
        hit.attributes
            .push(("drug_classes".to_string(), classes));
    }
    hits.extend(drug_hits.iter().cloned());

    hits.extend(scan_lexicon(
        &words,
        text,
        EXAMINATION_LEXICON,
        "examination_finding",
        "examination",
    ));
    hits.extend(scan_lexicon(
        &words,
        text,
        BODY_SYSTEM_LEXICON,
        "body_system",
        "body_system",
    ));
    hits.extend(scan_lexicon(
        &words,
        text,
        PLAN_ACTION_LEXICON,
        "plan_action",
        "plan_action",
    ));

    hits.extend(scan_measurements(&words, text));
    hits.extend(scan_durations(&words, text));
    hits.extend(scan_drug_doses(&words, text, &drug_hits));

    for hit in &mut hits {
        hit.negated = negation_for_span(&words, hit.start_word, hit.end_word);
    }

    // Post-process plan links after all candidate object classes exist. The
    // first pass collects links immutably to keep the update order irrelevant.
    let mut links = Vec::new();
    for (idx, hit) in hits.iter().enumerate() {
        if hit.category == "plan_action" {
            if let Some((object, object_category)) = find_plan_object(&hits, idx) {
                links.push((idx, object, object_category));
            }
        }
    }
    for (idx, object, object_category) in links {
        hits[idx]
            .attributes
            .push(("object".to_string(), json!(object)));
        hits[idx]
            .attributes
            .push(("object_category".to_string(), json!(object_category)));
    }

    hits.sort_by(|a, b| {
        a.start_word
            .cmp(&b.start_word)
            .then_with(|| b.end_word.cmp(&a.end_word))
            .then_with(|| cmp_str(a.category, b.category))
            .then_with(|| a.canonical.cmp(&b.canonical))
            .then_with(|| a.detection_rule.cmp(&b.detection_rule))
    });

    hits.iter()
        .enumerate()
        .map(|(idx, hit)| hit_to_json(hit, idx + 1))
        .collect()
}

fn fixed_count_map() -> Map<String, Value> {
    let mut counts = Map::new();
    for &category in CONCEPT_CATEGORIES {
        counts.insert(category.to_string(), json!(0));
    }
    counts
}

fn increment_count(counts: &mut Map<String, Value>, category: &str) {
    let current = counts
        .get(category)
        .and_then(Value::as_u64)
        .unwrap_or(0);
    counts.insert(category.to_string(), json!(current + 1));
}

fn tally_concepts(concepts: &[Value]) -> (Map<String, Value>, u64) {
    let mut counts = fixed_count_map();
    let mut negated_count = 0u64;
    for concept in concepts {
        if let Some(category) = concept.get("category").and_then(Value::as_str) {
            if CONCEPT_CATEGORIES.contains(&category) {
                increment_count(&mut counts, category);
            }
        }
        if concept.get("negated").and_then(Value::as_bool) == Some(true) {
            negated_count += 1;
        }
    }
    (counts, negated_count)
}

/// Construct the committed concept snapshot object.
///
/// Schema `alexandria.concept-snapshot.v1` commits the concept array, fixed
/// category counts, negated count, vocabulary version, segment count, and the
/// caller-supplied computation timestamp. `snapshot_sha256` is inserted last
/// as `canon_sha256` of the object before that member exists — the crate's
/// hash-before-commit idiom.
///
/// Input contract: `concepts` should be the output of `extract_concepts` (or
/// a verifier-validated equivalent). Invalid foreign categories are rejected
/// by `verify_concept_snapshot`; construction itself is deliberately total.
pub fn concept_snapshot(concepts: &[Value], segment_count: u64, computed_ts_ns: u64) -> Value {
    let (counts, negated_count) = tally_concepts(concepts);
    let mut snapshot = json!({
        "schema": "alexandria.concept-snapshot.v1",
        "vocab_version": CONCEPT_VOCAB_VERSION,
        "segment_count": segment_count,
        "computed_ts_ns": computed_ts_ns,
        "concept_count": concepts.len(),
        "counts_by_category": Value::Object(counts),
        "negated_count": negated_count,
        "concepts": concepts,
    });
    let hash = canon_sha256(&snapshot);
    snapshot["snapshot_sha256"] = json!(hash);
    snapshot
}

/// Verify a committed concept snapshot: hash recomputation plus internal
/// count/category consistency. This is structural verification; independent
/// semantic re-verification means re-running `extract_concepts` over the
/// committed transcript evidence and comparing the resulting concept array.
pub fn verify_concept_snapshot(snapshot: &Value) -> Result<(), String> {
    if snapshot.get("schema").and_then(Value::as_str)
        != Some("alexandria.concept-snapshot.v1")
    {
        return Err("wrong schema".into());
    }
    let stored = snapshot
        .get("snapshot_sha256")
        .and_then(Value::as_str)
        .ok_or("missing snapshot_sha256")?
        .to_string();
    let mut stripped = snapshot.clone();
    stripped
        .as_object_mut()
        .ok_or("snapshot not an object")?
        .remove("snapshot_sha256");
    if canon_sha256(&stripped) != stored {
        return Err("snapshot_sha256 mismatch".into());
    }

    if snapshot.get("vocab_version").and_then(Value::as_str) != Some(CONCEPT_VOCAB_VERSION) {
        return Err("vocab_version mismatch".into());
    }
    if snapshot.get("segment_count").and_then(Value::as_u64).is_none() {
        return Err("missing segment_count".into());
    }
    if snapshot
        .get("computed_ts_ns")
        .and_then(Value::as_u64)
        .is_none()
    {
        return Err("missing computed_ts_ns".into());
    }

    let concepts = snapshot
        .get("concepts")
        .and_then(Value::as_array)
        .ok_or("missing concepts")?;
    let declared_count = snapshot
        .get("concept_count")
        .and_then(Value::as_u64)
        .ok_or("missing concept_count")?;
    if concepts.len() as u64 != declared_count {
        return Err("concept_count mismatch".into());
    }

    let mut counts = fixed_count_map();
    let mut negated_count = 0u64;
    for concept in concepts {
        if !concept.is_object() {
            return Err("concept not an object".into());
        }
        for key in [
            "concept_id",
            "category",
            "canonical",
            "evidence_text",
            "negated",
            "detection_rule",
        ] {
            if concept.get(key).is_none() {
                return Err(format!("concept missing {}", key));
            }
        }
        if concept.get("concept_id").and_then(Value::as_str).is_none()
            || concept.get("canonical").and_then(Value::as_str).is_none()
            || concept
                .get("evidence_text")
                .and_then(Value::as_str)
                .is_none()
            || concept
                .get("detection_rule")
                .and_then(Value::as_str)
                .is_none()
            || concept.get("negated").and_then(Value::as_bool).is_none()
        {
            return Err("concept field type mismatch".into());
        }
        let category = concept
            .get("category")
            .and_then(Value::as_str)
            .ok_or("concept category type mismatch")?;
        if !CONCEPT_CATEGORIES.contains(&category) {
            return Err("unknown concept category".into());
        }
        increment_count(&mut counts, category);
        if concept.get("negated").and_then(Value::as_bool) == Some(true) {
            negated_count += 1;
        }
    }

    let declared_counts = snapshot
        .get("counts_by_category")
        .and_then(Value::as_object)
        .ok_or("missing counts_by_category")?;
    for key in declared_counts.keys() {
        if !CONCEPT_CATEGORIES.contains(&key.as_str()) {
            return Err("counts_by_category contains unknown category".into());
        }
    }
    for &category in CONCEPT_CATEGORIES {
        let actual = counts
            .get(category)
            .and_then(Value::as_u64)
            .ok_or("internal count missing")?;
        let declared = declared_counts
            .get(category)
            .and_then(Value::as_u64)
            .ok_or("counts_by_category missing category")?;
        if actual != declared {
            return Err("category count mismatch".into());
        }
    }

    let declared_negated = snapshot
        .get("negated_count")
        .and_then(Value::as_u64)
        .ok_or("missing negated_count")?;
    if declared_negated != negated_count {
        return Err("negated_count mismatch".into());
    }
    Ok(())
}

/// ## Honest limitations (committed with the instrument)
///
/// - The lexicons are deliberately small GP-oriented vocabularies. Absence of
///   a concept is not absence of the clinical fact; it may be outside cv-v001.
/// - Negation is a local word-window measurement, not scope resolution.
///   Coordination, contrast, hypotheticals, questions, reported speech, and
///   family history can be mis-scoped. Hard-break handling reduces but does
///   not eliminate cross-sentence error.
/// - `no chest pain but nausea` is handled through the committed contrastive
///   break vocabulary, but more complex syntax is not.
/// - Spoken BP supports digits, `148 over 92`, `148/92`, standard hundred
///   forms, and digit+pair forms such as `one forty eight over ninety two`.
///   It does not support digit-by-digit forms (`one four eight`), mixed forms
///   such as `one fourty eight` misspellings, or measurements outside the
///   committed plausibility ranges. `over` is interpreted as blood pressure
///   only when both sides parse and satisfy the BP range/ratio rules.
/// - Typed decimal temperatures require exactly one fractional digit
///   (`38.5`). Fahrenheit is not guessed: values are interpreted as Celsius
///   tenths and outside 25.0..=45.0 C are not extracted.
/// - Drug doses are integer amounts only. Decimal doses (`0.5 mg`,
///   `2.5 milligrams`) are not extracted in cv-v001, including spoken decimal
///   forms such as `two point five milligrams`.
/// - Duration normalization uses fixed integer constants (month=30 days,
///   year=365 days), not calendar arithmetic. Durations below one day and
///   fractional durations are not represented because the committed normalized
///   unit is integer days.
/// - Body-system extraction is explicit vocabulary only; it does not infer
///   cardiac from `chest pain` or respiratory from `cough`.
/// - Plan object attachment is adjacency over already-extracted concepts. It
///   does not parse arbitrary objects such as `refer to cardiology` unless a
///   committed concept spans the object.
///
/// These limitations are part of the honest measurement boundary: downstream
/// red-flag evaluation must treat this output as deterministic positive
/// evidence plus explicit negation evidence, never as proof of absence.
#[cfg(test)]
mod tests {
    use super::*;

    fn find_concept<'a>(
        concepts: &'a [Value],
        category: &str,
        canonical: &str,
    ) -> Option<&'a Value> {
        concepts.iter().find(|concept| {
            concept.get("category").and_then(Value::as_str) == Some(category)
                && concept.get("canonical").and_then(Value::as_str) == Some(canonical)
        })
    }

    #[test]
    fn no_chest_pain_is_negated() {
        let concepts = extract_concepts("no chest pain");
        let concept = find_concept(&concepts, "symptom", "chest_pain").unwrap();
        assert_eq!(concept["negated"], json!(true));
        assert_eq!(concept["evidence_text"], json!("chest pain"));
    }

    #[test]
    fn denies_shortness_of_breath_is_negated() {
        let concepts = extract_concepts("patient denies shortness of breath");
        let concept = find_concept(&concepts, "symptom", "shortness_of_breath").unwrap();
        assert_eq!(concept["negated"], json!(true));
    }

    #[test]
    fn trailing_speech_negation_is_detected() {
        let concepts = extract_concepts("chest pain — no");
        let concept = find_concept(&concepts, "symptom", "chest_pain").unwrap();
        assert_eq!(concept["negated"], json!(true));
    }

    #[test]
    fn hard_break_prevents_cross_sentence_negation() {
        let concepts = extract_concepts("chest pain. No nausea");
        let chest_pain = find_concept(&concepts, "symptom", "chest_pain").unwrap();
        assert_eq!(chest_pain["negated"], json!(false));
        let nausea = find_concept(&concepts, "symptom", "nausea").unwrap();
        assert_eq!(nausea["negated"], json!(true));
    }

    #[test]
    fn headaches_for_two_weeks_extracts_symptom_and_duration() {
        let concepts = extract_concepts("headaches for two weeks");
        let headache = find_concept(&concepts, "symptom", "headache").unwrap();
        assert_eq!(headache["negated"], json!(false));
        let duration = find_concept(&concepts, "duration", "duration").unwrap();
        assert_eq!(duration["attributes"]["days"], json!(14));
        assert_eq!(duration["attributes"]["unit"], json!("week"));
        assert_eq!(duration["evidence_text"], json!("for two weeks"));
    }

    #[test]
    fn spoken_bp_digit_pair_style_extracts_148_over_92() {
        let concepts = extract_concepts("blood pressure one forty eight over ninety two");
        let bp = find_concept(&concepts, "measurement", "blood_pressure").unwrap();
        assert_eq!(bp["attributes"]["systolic"], json!(148));
        assert_eq!(bp["attributes"]["diastolic"], json!(92));
        assert_eq!(bp["attributes"]["bp_context"], json!(true));
        assert_eq!(
            bp["detection_rule"],
            json!("pattern:measurement:bp_over")
        );
    }

    #[test]
    fn slash_bp_extracts_digit_measurement() {
        let concepts = extract_concepts("BP 148/92 today");
        let bp = find_concept(&concepts, "measurement", "blood_pressure").unwrap();
        assert_eq!(bp["attributes"]["systolic"], json!(148));
        assert_eq!(bp["attributes"]["diastolic"], json!(92));
        assert_eq!(bp["attributes"]["bp_context"], json!(true));
    }

    #[test]
    fn ramipril_extracts_drug_and_ace_inhibitor_class() {
        let concepts = extract_concepts("he takes ramipril");
        let drug = find_concept(&concepts, "drug", "ramipril").unwrap();
        let classes = drug["attributes"]["drug_classes"].as_array().unwrap();
        assert!(classes.iter().any(|class| class == &json!("ace_inhibitor")));
    }

    #[test]
    fn losartan_is_arb_not_ace_inhibitor() {
        let concepts = extract_concepts("she takes losartan");
        let drug = find_concept(&concepts, "drug", "losartan").unwrap();
        let classes = drug["attributes"]["drug_classes"].as_array().unwrap();
        assert!(classes.iter().any(|class| class == &json!("arb")));
        assert!(!classes.iter().any(|class| class == &json!("ace_inhibitor")));
    }

    #[test]
    fn increase_ramipril_plan_links_drug_and_dose() {
        let concepts = extract_concepts("increase the ramipril to ten milligrams");
        let plan = find_concept(&concepts, "plan_action", "increase").unwrap();
        assert_eq!(plan["attributes"]["object"], json!("ramipril"));
        assert_eq!(plan["attributes"]["object_category"], json!("drug"));

        let dose = find_concept(&concepts, "drug_dose", "drug_dose").unwrap();
        assert_eq!(dose["attributes"]["amount"], json!(10));
        assert_eq!(dose["attributes"]["unit"], json!("mg"));
        assert_eq!(dose["attributes"]["drug"], json!("ramipril"));
    }

    #[test]
    fn decimal_dose_is_not_fractionally_extracted() {
        let concepts = extract_concepts("take 2.5 mg of ramipril");
        assert!(find_concept(&concepts, "drug_dose", "drug_dose").is_none());
        let concepts = extract_concepts("take two point five milligrams of ramipril");
        assert!(find_concept(&concepts, "drug_dose", "drug_dose").is_none());
    }

    #[test]
    fn extraction_is_deterministic() {
        let text = "no chest pain but headaches for two weeks, pulse seventy two";
        let first = extract_concepts(text);
        let second = extract_concepts(text);
        assert_eq!(first, second);
    }

    #[test]
    fn snapshot_verifies_and_is_deterministic() {
        let concepts = extract_concepts("no chest pain. Headaches for two weeks");
        let snap1 = concept_snapshot(&concepts, 3, 1_700_000_000_000_000_000);
        let snap2 = concept_snapshot(&concepts, 3, 1_700_000_000_000_000_000);
        assert_eq!(snap1["snapshot_sha256"], snap2["snapshot_sha256"]);
        assert!(verify_concept_snapshot(&snap1).is_ok());
        assert_eq!(snap1["counts_by_category"]["symptom"], json!(2));
        assert_eq!(snap1["counts_by_category"]["duration"], json!(1));
        assert_eq!(snap1["negated_count"], json!(1));
    }

    #[test]
    fn snapshot_tamper_is_detected() {
        let concepts = extract_concepts("no chest pain");
        let snapshot = concept_snapshot(&concepts, 1, 42);
        assert!(verify_concept_snapshot(&snapshot).is_ok());
        let mut tampered = snapshot.clone();
        tampered["negated_count"] = json!(0);
        assert!(verify_concept_snapshot(&tampered).is_err());
    }
}

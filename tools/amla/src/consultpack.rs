#![allow(dead_code)]
//! consultpack.rs — consultation evidence packs over extracted clinical concepts.
//!
//! This module is deliberately self-contained: it does not consume the ICU
//! scenario registry or the ICU required-set machinery. Consultation retrieval
//! answers a different question than the ICU tape packs. The input is a
//! deterministic concept extraction snapshot (canonical clinical concepts plus
//! supporting evidence text); the output is a hash-committed evidence artifact
//! binding that snapshot to guideline documents, safety obligations, and an
//! explicit completeness certificate.
//!
//! All functions are pure. The seed corpus is returned as in-memory data; any
//! file writing belongs to the caller. All timestamps are caller supplied, all
//! scoring is integer arithmetic, and there is no I/O or wall-clock access in
//! this module.
//!
//! Accepted concept shape (v1, intentionally tolerant while concept.rs is
//! parallel-built): a concept may be a string canonical id or an object with
//! `canonical_id`/`canonical`/`concept_id`/`id`/`code`. Evidence text is read
//! from `evidence`, `evidence_text`, `text`, `span_text`, `quote`,
//! `transcript_text`, `rationale`, or `summary` (arrays and nested evidence
//! objects are flattened). A concept counts as addressed unless it carries
//! `addressed: false`, `asked: false`, or a missing/unknown/unassessed-style
//! status. Positive and negative findings both count as addressed; this layer
//! measures coverage, not clinical truth.

use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::canon::{canon, canon_sha256, merkle_root, sha256_hex};

pub const CONSULT_PACK_SCHEMA: &str = "alexandria.consult-pack.v1";
pub const CONSULT_RETRIEVAL_SCHEMA: &str = "alexandria.consult-retrieval.v1";
pub const CONSULT_COMPLETENESS_SCHEMA: &str = "alexandria.consult-completeness.v1";
pub const CONCEPT_LEAF_CONSTRUCTION: &str = "sha256(canon_json(canonical_id))";
pub const CORPUS_LEAF_CONSTRUCTION: &str = "sha256(document utf8 bytes as supplied)";
pub const CONCEPT_MATCH_SCORE: i64 = 20;
pub const CANONICAL_TERM_CAP: i64 = 10;
pub const EVIDENCE_TERM_CAP: i64 = 30;
pub const MAX_SECTIONS_PER_DOC: usize = 3;
pub const MAX_EXCERPT_CHARS: usize = 700;

const DRAFT_LABEL: &str = "v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.";

const STOP: &[&str] = &[
    "the", "a", "an", "of", "and", "or", "in", "to", "is", "for", "with", "on", "at", "be", "by",
    "as", "are", "was", "that",
];

const TEXT_KEYS: &[&str] = &[
    "evidence",
    "evidence_text",
    "text",
    "span_text",
    "quote",
    "transcript_text",
    "rationale",
    "summary",
];

/// Concept aliases used only by the consultation vertical. Keys are canonical
/// snake-case ids; aliases are document-language phrases. The resolver also
/// tries controlled containment in the direction canonical-id -> alias text,
/// which lets ids such as `no_thunderclap_onset` resolve to
/// `thunderclap_headache`. Negation is not interpreted as a positive clinical
/// finding: it is coverage evidence that the question was addressed.
pub const CONSULT_CONCEPT_ALIASES: &[(&str, &[&str])] = &[
    ("headache", &["headache", "headaches", "cephalalgia"]),
    (
        "thunderclap_headache",
        &[
            "thunderclap",
            "sudden onset",
            "sudden severe onset",
            "peak within seconds",
            "peaks within seconds",
            "peak within a minute",
            "worst headache",
        ],
    ),
    (
        "neurological_deficit",
        &[
            "neurological deficit",
            "focal neurological",
            "neurological signs",
            "weakness",
            "numbness",
            "speech disturbance",
            "coordination problem",
        ],
    ),
    (
        "fever",
        &["fever", "feverish", "systemic symptoms", "systemically unwell"],
    ),
    (
        "cancer_history",
        &["cancer", "malignancy", "neoplasm", "cancer history"],
    ),
    (
        "age_over_50_new_headache",
        &[
            "age over 50",
            "over 50",
            "age >50",
            "new headache after 50",
            "new onset after age 50",
        ],
    ),
    (
        "positional_morning_headache",
        &[
            "positional",
            "morning pattern",
            "worse in the morning",
            "morning-predominant",
            "behind the eyes",
            "worse lying down",
            "bending over",
            "valsalva",
            "cough",
        ],
    ),
    (
        "visual_symptoms",
        &[
            "visual symptoms",
            "visual disturbance",
            "papilloedema",
            "blurred vision",
            "vision loss",
            "transient visual",
        ],
    ),
    (
        "pregnancy_status",
        &["pregnancy", "pregnant", "postpartum", "post-partum"],
    ),
    (
        "immunosuppression",
        &[
            "immunosuppression",
            "immunosuppressed",
            "immunocompromised",
            "chemotherapy",
            "hiv",
        ],
    ),
    (
        "chest_pain",
        &["chest pain", "chest discomfort", "chest tightness"],
    ),
    (
        "exertional_chest_pain",
        &[
            "exertional",
            "exertion",
            "on exertion",
            "worse with exertion",
            "worse with exercise",
        ],
    ),
    (
        "chest_pain_duration",
        &["duration", "persistent", "continuous", "lasting", "minutes"],
    ),
    (
        "cardiac_radiation",
        &[
            "radiation",
            "radiates",
            "radiating",
            "left arm",
            "right arm",
            "jaw",
            "back",
            "shoulder",
        ],
    ),
    (
        "sweating",
        &["sweating", "sweaty", "diaphoresis", "clammy"],
    ),
    (
        "nausea",
        &["nausea", "nauseous", "vomiting", "feeling sick"],
    ),
    (
        "dyspnoea",
        &[
            "dyspnoea",
            "dyspnea",
            "shortness of breath",
            "breathless",
            "breathing difficulty",
        ],
    ),
    (
        "syncope",
        &["syncope", "faint", "fainted", "collapse", "loss of consciousness"],
    ),
    (
        "cardiovascular_risk_factors",
        &[
            "cardiovascular risk",
            "risk factor",
            "smoking",
            "cholesterol",
            "diabetes",
            "family history",
            "hypertension",
        ],
    ),
    (
        "hypertension",
        &["hypertension", "high blood pressure", "raised blood pressure"],
    ),
    (
        "elevated_bp",
        &[
            "elevated blood pressure",
            "high blood pressure",
            "blood pressure elevation",
            "bp elevated",
        ],
    ),
    (
        "severe_hypertension",
        &["severe hypertension", "180/120", "hypertensive crisis"],
    ),
    (
        "bp_measurement",
        &[
            "blood pressure",
            "clinic blood pressure",
            "ambulatory",
            "home blood pressure",
            "abpm",
            "hbpm",
        ],
    ),
    (
        "hypertension_stage",
        &["stage 1", "stage 2", "staging", "abpm", "hbpm"],
    ),
    (
        "renal_function",
        &[
            "renal function",
            "creatinine",
            "egfr",
            "u&e",
            "urea and electrolytes",
            "kidney function",
        ],
    ),
    (
        "potassium",
        &["potassium", "k+", "hyperkalaemia", "hyperkalemia"],
    ),
    (
        "medication_plan",
        &[
            "medication plan",
            "treatment plan",
            "titration",
            "monitoring plan",
            "follow-up plan",
        ],
    ),
    (
        "ace_inhibitor",
        &[
            "ace inhibitor",
            "ace-inhibitor",
            "angiotensin converting enzyme",
            "ramipril",
            "lisinopril",
            "enalapril",
        ],
    ),
    ("ramipril", &["ramipril"]),
    (
        "angioedema_history",
        &["angioedema", "angio-oedema", "history of angioedema"],
    ),
    (
        "renal_artery_stenosis",
        &[
            "renal artery stenosis",
            "bilateral renal artery stenosis",
            "renovascular disease",
        ],
    ),
    (
        "hyperkalaemia",
        &["hyperkalaemia", "hyperkalemia", "high potassium"],
    ),
    (
        "interacting_medicines",
        &[
            "interaction",
            "interacting medicines",
            "nsaid",
            "nsaids",
            "potassium-sparing",
            "spironolactone",
            "potassium supplement",
            "lithium",
        ],
    ),
    (
        "type2_diabetes",
        &[
            "type 2 diabetes",
            "type-2 diabetes",
            "t2dm",
            "diabetes mellitus",
        ],
    ),
    ("metformin", &["metformin"]),
    (
        "hba1c",
        &["hba1c", "glycated haemoglobin", "glycated hemoglobin"],
    ),
    ("egfr", &["egfr", "estimated glomerular filtration rate"]),
    (
        "metformin_tolerability",
        &[
            "metformin tolerability",
            "gastrointestinal upset",
            "gi upset",
            "diarrhoea",
            "diarrhea",
            "b12",
        ],
    ),
    (
        "renal_impairment",
        &[
            "renal impairment",
            "chronic kidney disease",
            "kidney disease",
            "reduced egfr",
        ],
    ),
];

/// Required-evidence prompts surfaced by the completeness certificate. These
/// are documentation/coverage prompts, not automated clinical instructions.
pub const REQUIRED_EVIDENCE_QUESTIONS: &[(&str, &str)] = &[
    (
        "age_over_50_new_headache",
        "Establish whether this is a new headache beginning after age 50.",
    ),
    (
        "angioedema_history",
        "Ask about any previous angioedema, especially angioedema associated with an ACE inhibitor.",
    ),
    (
        "bp_measurement",
        "Document the blood-pressure measurements and whether ambulatory or home confirmation is needed.",
    ),
    (
        "cancer_history",
        "Ask about current or previous cancer.",
    ),
    (
        "cardiac_radiation",
        "Ask whether the pain radiates to an arm, shoulder, jaw, or back.",
    ),
    (
        "cardiovascular_risk_factors",
        "Document cardiovascular risk factors relevant to immediate risk and longer-term prevention.",
    ),
    (
        "chest_pain_duration",
        "Document onset, duration, persistence, and whether the pain is still present.",
    ),
    (
        "dyspnoea",
        "Ask about shortness of breath or breathing difficulty associated with the pain.",
    ),
    (
        "egfr",
        "Document eGFR when assessing metformin safety and renal dosing considerations.",
    ),
    (
        "exertional_chest_pain",
        "Ask whether the pain is exertional, occurs at rest, or is reproducible by movement or palpation.",
    ),
    (
        "fever",
        "Ask about fever and systemic symptoms.",
    ),
    (
        "hba1c",
        "Document the current HbA1c result and the individualized glycaemic target.",
    ),
    (
        "hypertension_stage",
        "Document the hypertension stage using the applicable clinic/ambulatory/home thresholds.",
    ),
    (
        "immunosuppression",
        "Establish whether the patient is immunosuppressed.",
    ),
    (
        "interacting_medicines",
        "Check for NSAIDs, potassium-sparing diuretics, potassium supplements, lithium, and other interacting medicines.",
    ),
    (
        "medication_plan",
        "Document the medication, titration, monitoring, and follow-up plan.",
    ),
    (
        "metformin_tolerability",
        "Document metformin tolerability, contraindications, and relevant adverse effects.",
    ),
    (
        "nausea",
        "Ask about nausea or vomiting associated with the pain.",
    ),
    (
        "neurological_deficit",
        "Ask about weakness, numbness, speech or coordination change and examine for focal neurological signs.",
    ),
    (
        "positional_morning_headache",
        "Ask about positional, morning-predominant, behind-the-eyes, cough, bending, or Valsalva worsening.",
    ),
    (
        "potassium",
        "Document potassium status and arrange potassium monitoring when treatment changes require it.",
    ),
    (
        "pregnancy_status",
        "Establish pregnancy or recent postpartum status when clinically relevant.",
    ),
    (
        "renal_artery_stenosis",
        "Ask or check the record for known or suspected bilateral renal artery stenosis or renovascular disease.",
    ),
    (
        "renal_function",
        "Document renal function, creatinine/eGFR, and required follow-up monitoring.",
    ),
    (
        "sweating",
        "Ask about sweating, clamminess, or diaphoresis associated with the pain.",
    ),
    (
        "syncope",
        "Ask about syncope, collapse, or loss of consciousness.",
    ),
    (
        "thunderclap_headache",
        "Ask whether onset was sudden or thunderclap and how quickly the pain reached maximum intensity.",
    ),
    (
        "visual_symptoms",
        "Ask about visual symptoms and consider fundoscopy for papilloedema.",
    ),
];

/// A consultation protocol area. `trigger_concepts` decide whether the area is
/// active; `required_concepts` define the evidence-coverage checklist. This is
/// a verification checklist, not a claim that every item is clinically relevant
/// to every patient.
#[derive(Debug, Clone, Copy)]
pub struct ProtocolArea {
    pub area_id: &'static str,
    pub protocol_doc: &'static str,
    pub trigger_concepts: &'static [&'static str],
    pub required_concepts: &'static [&'static str],
}

const HEADACHE_TRIGGER: &[&str] = &[
    "headache",
    "thunderclap_headache",
    "positional_morning_headache",
    "visual_symptoms",
];
const HEADACHE_REQUIRED: &[&str] = &[
    "age_over_50_new_headache",
    "cancer_history",
    "fever",
    "immunosuppression",
    "neurological_deficit",
    "positional_morning_headache",
    "pregnancy_status",
    "thunderclap_headache",
    "visual_symptoms",
];
const CHEST_PAIN_TRIGGER: &[&str] = &[
    "chest_pain",
    "exertional_chest_pain",
    "cardiac_radiation",
];
const CHEST_PAIN_REQUIRED: &[&str] = &[
    "cardiac_radiation",
    "cardiovascular_risk_factors",
    "chest_pain_duration",
    "dyspnoea",
    "exertional_chest_pain",
    "nausea",
    "sweating",
    "syncope",
];
const HYPERTENSION_TRIGGER: &[&str] = &[
    "hypertension",
    "elevated_bp",
    "severe_hypertension",
    "ace_inhibitor",
    "ramipril",
];
const HYPERTENSION_REQUIRED: &[&str] = &[
    "bp_measurement",
    "cardiovascular_risk_factors",
    "hypertension_stage",
    "medication_plan",
    "potassium",
    "renal_function",
];
const ACE_SAFETY_TRIGGER: &[&str] = &[
    "ace_inhibitor",
    "ramipril",
    "angioedema_history",
    "renal_artery_stenosis",
    "hyperkalaemia",
];
const ACE_SAFETY_REQUIRED: &[&str] = &[
    "angioedema_history",
    "interacting_medicines",
    "potassium",
    "pregnancy_status",
    "renal_artery_stenosis",
    "renal_function",
];
const DIABETES_TRIGGER: &[&str] = &["type2_diabetes", "metformin", "hba1c"];
const DIABETES_REQUIRED: &[&str] = &[
    "cardiovascular_risk_factors",
    "egfr",
    "hba1c",
    "medication_plan",
    "metformin_tolerability",
    "renal_function",
];

/// Static GP-vertical protocol registry for consult-pack v1.
pub const PROTOCOL_AREAS: &[ProtocolArea] = &[
    ProtocolArea {
        area_id: "headache_red_flags",
        protocol_doc: "headache-red-flags.md",
        trigger_concepts: HEADACHE_TRIGGER,
        required_concepts: HEADACHE_REQUIRED,
    },
    ProtocolArea {
        area_id: "chest_pain_assessment",
        protocol_doc: "chest-pain-assessment.md",
        trigger_concepts: CHEST_PAIN_TRIGGER,
        required_concepts: CHEST_PAIN_REQUIRED,
    },
    ProtocolArea {
        area_id: "hypertension_management",
        protocol_doc: "hypertension-management.md",
        trigger_concepts: HYPERTENSION_TRIGGER,
        required_concepts: HYPERTENSION_REQUIRED,
    },
    ProtocolArea {
        area_id: "ace_inhibitor_safety",
        protocol_doc: "ace-inhibitor-safety.md",
        trigger_concepts: ACE_SAFETY_TRIGGER,
        required_concepts: ACE_SAFETY_REQUIRED,
    },
    ProtocolArea {
        area_id: "type2_diabetes_review",
        protocol_doc: "type2-diabetes-review.md",
        trigger_concepts: DIABETES_TRIGGER,
        required_concepts: DIABETES_REQUIRED,
    },
];

const HEADACHE_RED_FLAGS: &str = r#"# Headache Red Flags — GP Consultation Reference

> Status: v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.

## Purpose and scope
- Use when a patient presents with headache, head pain, or a new change in headache pattern.
- This is a red-flag safety checklist derived from the SNNOOP10 approach; it does not diagnose the cause.
- A reassuring answer to one item never cancels a positive answer to another.

## Immediate escalation
- Arrange emergency assessment for thunderclap onset, new focal neurological deficit, reduced consciousness, seizure, meningism, or acute severe systemic illness.
- Thunderclap headache reaches maximal intensity within seconds to about a minute; emergency assessment is needed even if the pain improves.
- Suspected carbon monoxide poisoning, acute angle-closure glaucoma, or other time-critical causes require urgent local emergency pathways.

## SNNOOP10-derived checklist
- Systemic symptoms or illness: fever, weight loss, night sweats, myalgia, or feeling systemically unwell.
- Cancer history: new headache in a patient with current or previous malignancy needs heightened suspicion for metastatic or treatment-related disease.
- Neurological signs or symptoms: weakness, numbness, speech disturbance, confusion, coordination problems, visual loss, seizure, or altered consciousness.
- Onset: ask precisely how quickly the pain peaked; sudden onset or thunderclap headache is a red flag.
- Older age: a new headache beginning after age 50 needs explicit assessment; age alone does not prove serious disease but lowers the threshold for investigation.
- Ask specifically about temporal arteritis features after age 50: scalp tenderness, jaw claudication, visual symptoms, and systemic upset.

## Positional, morning, and pressure-pattern red flags
- Positional headache, headache worse lying down, worse with bending over, cough, sneeze, or Valsalva can indicate raised intracranial pressure.
- A morning-predominant pattern, waking the patient from sleep, or pressure behind the eyes is a concerning raised-ICP pattern when new or progressive.
- The behind-the-eyes presentation matters most when combined with morning pattern, visual symptoms, vomiting, or neurological signs.
- Papilloedema on fundoscopy is a red flag requiring urgent assessment; inability to examine the optic discs does not exclude raised pressure.

## Pregnancy and immune status
- Pregnancy and the early postpartum period raise concern for pre-eclampsia, cerebral venous sinus thrombosis, and other secondary causes.
- Check blood pressure, urine/proteinuria context, visual symptoms, and epigastric symptoms when headache occurs in pregnancy or postpartum.
- Immunosuppression, HIV, chemotherapy, transplant medicines, or significant immunocompromise increase concern for infection or malignancy.

## What not to miss
- Do not label recurrent headache as migraine or tension headache without checking for a change in character, red flags, and neurological signs.
- Do not be reassured by normal temperature alone when meningitis or another serious cause is still possible.
- Do not miss temporal arteritis in a new headache after age 50 with visual symptoms or jaw claudication.
- Do not delay referral because analgesia temporarily reduces pain.
- Do not omit pregnancy/postpartum status, cancer history, immune status, or the exact onset pattern from the assessment.

## Documentation and safety-netting
- Record onset speed, duration, position/morning pattern, systemic symptoms, neurological review, pregnancy status, cancer history, and immune status.
- Record examination relevant to risk: consciousness, neurological screen, blood pressure where indicated, temperature, and fundoscopy when feasible.
- Give explicit return precautions: thunderclap pain, weakness, speech or visual change, confusion, fainting, fever with worsening illness, or rapidly progressive symptoms.
- Escalate through local emergency or same-day pathways whenever red flags are present; this checklist does not replace clinical judgment.
"#;

const CHEST_PAIN_ASSESSMENT: &str = r#"# Chest Pain Assessment — GP Consultation Reference

> Status: v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.

## Purpose and scope
- Use for chest pain, chest discomfort, chest tightness, or exertional symptoms that may represent cardiac ischaemia.
- The first task is to distinguish possible acute coronary syndrome and other emergencies from causes suitable for outpatient assessment.
- Non-exertional pain can still be cardiac; exertional pain is higher risk but does not define the only dangerous pattern.

## Immediate red flags
- Pressure, tightness, heaviness, squeezing, or crushing pain raises concern for cardiac ischaemia.
- Radiation to the left or right arm, shoulder, jaw, neck, or back increases concern.
- Associated sweating, clamminess, nausea, vomiting, shortness of breath, palpitations, faintness, or syncope increase concern.
- Pain occurring at rest, waking the patient, rapidly escalating, or lasting more than about 15 minutes requires urgent assessment.
- New exertional chest pain or a clear reduction in exertional tolerance may represent unstable angina.

## When acute referral is mandatory
- Arrange emergency assessment for suspected acute coronary syndrome, ongoing pain, recurrent episodes at rest, syncope, severe breathlessness, or haemodynamic compromise.
- Do not delay referral for a normal examination, a normal single ECG when symptoms are concerning, young age, or apparent response to antacid.
- Do not allow a patient with suspected acute coronary syndrome to drive themselves to hospital when emergency transport is indicated.
- Chest pain with pulmonary embolism features — pleuritic pain, breathlessness, haemoptysis, syncope, or unilateral leg swelling — follows the emergency pathway as well.
- Severe tearing pain radiating to the back, pulse or blood-pressure asymmetry, or neurological deficit raises concern for aortic dissection and requires emergency assessment.

## Focused history
- Document onset, duration, whether pain is present now, frequency, triggers, relieving factors, and exact character.
- Ask specifically whether pain is exertional, occurs at rest, is worse with breathing or position, or is reproducible by movement or palpation.
- Ask about radiation, sweating, nausea or vomiting, dyspnoea, palpitations, syncope, fever, cough, and leg swelling.
- Document cardiovascular risk factors: age, smoking, diabetes, hypertension, cholesterol, chronic kidney disease, prior coronary disease, and family history.
- Document medication, substance use including cocaine, pregnancy/postpartum status where relevant, and previous cardiac investigations.

## Stable angina workup
- Suspected stable angina is typically exertional, predictable, and relieved within minutes by rest or glyceryl trinitrate.
- Arrange appropriate urgent outpatient assessment according to local pathways; frequency, severity, and risk determine urgency.
- Baseline assessment commonly includes ECG, blood pressure, examination, lipids, glucose or HbA1c, renal function, full blood count, and cardiovascular risk review.
- Chest X-ray or further cardiac testing is not automatic for every patient; choose investigations based on the clinical assessment and local pathway.
- Provide explicit safety-netting for pain at rest, increasing frequency or duration, breathlessness, syncope, sweating, or radiation.

## What not to miss or overcall
- Reproducible localized chest-wall pain is less suggestive of ischaemia, but it does not by itself exclude cardiac disease.
- Gastro-oesophageal reflux can coexist with coronary disease; response to antacid is not a reliable exclusion test.
- Do not dismiss chest pain because the patient is young, anxious, or has no prior cardiac history.
- Do not treat episodic pain as stable when episodes are accelerating, occurring at rest, or associated with syncope or autonomic symptoms.
- Document why acute referral was or was not required; uncertainty should favor urgent assessment through local pathways.
"#;

const HYPERTENSION_MANAGEMENT: &str = r#"# Hypertension Management — GP Consultation Reference

> Status: v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.

## Thresholds and confirmation
- Clinic blood pressure of 140/90 mmHg or higher is the usual threshold for further assessment in NICE-style pathways.
- Confirm hypertension with ambulatory blood-pressure monitoring or validated home blood-pressure monitoring unless severe hypertension or acute illness requires faster action.
- Daytime ambulatory or home average of 135/85 mmHg or higher is consistent with stage 1 hypertension; 150/95 mmHg or higher is consistent with stage 2 hypertension.
- Clinic blood pressure of 180/120 mmHg or higher is severe hypertension; assess urgently for symptoms and acute target-organ damage.
- Measure blood pressure correctly: seated, rested, appropriate cuff size, repeat readings, and consider both arms at the initial assessment.

## Assess before treatment
- Document cardiovascular risk, age, diabetes, chronic kidney disease, established cardiovascular disease, smoking, lipids, and family history.
- Look for target-organ damage and secondary causes when clinically indicated.
- Baseline tests commonly include urine albumin/protein assessment, blood glucose or HbA1c, lipids, renal function, creatinine/eGFR, electrolytes including potassium, and ECG when indicated.
- Lifestyle measures apply at every stage: salt reduction, weight management, physical activity, alcohol moderation, smoking cessation, and medication adherence review.

## When medication is considered
- Stage 2 hypertension generally warrants medication, individualized to the patient and local guideline.
- Stage 1 hypertension treatment depends on age, cardiovascular risk, target-organ damage, established cardiovascular disease, diabetes, kidney disease, and patient preference.
- Use the current local guideline for exact treatment thresholds; do not apply this draft as an autonomous prescribing rule.
- Review white-coat effect, masked hypertension, posture-related symptoms, frailty, pregnancy status, and interacting medicines before titration.

## ACE-inhibitor titration logic — ramipril example
- A common titration sequence is ramipril 2.5 mg once daily, then 5 mg once daily, then 10 mg once daily if tolerated and further blood-pressure reduction is needed.
- Check renal function, creatinine/eGFR, electrolytes, and potassium before starting an ACE inhibitor.
- Recheck renal function and potassium within 1–2 weeks after starting and after each dose increase, or sooner in higher-risk patients.
- Increase only after blood pressure, symptoms, renal function, potassium, and adherence have been reviewed; titration intervals are commonly at least 2 weeks.
- Do not up-titrate when symptomatic hypotension, unacceptable renal deterioration, hyperkalaemia, pregnancy, or another contraindication is present.

## Monitoring and targets
- Usual clinic targets are often below 140/90 mmHg in adults under 80, with individualized lower or higher targets depending on age, frailty, diabetes, kidney disease, and tolerance.
- Review blood pressure, adverse effects, adherence, cardiovascular risk, renal function, and electrolytes after medication changes.
- Seek advice or arrange urgent assessment for severe hypertension with neurological, cardiac, renal, visual, or pregnancy-related warning features.
- Record which threshold system was used, whether readings were clinic/ambulatory/home values, and what follow-up interval was chosen.

## What not to do
- Do not start or titrate ramipril without baseline U&E/creatinine/eGFR and potassium when these can be obtained.
- Do not omit the 1–2 week renal-function and potassium check after ACE-inhibitor initiation or dose increase.
- Do not combine an ACE inhibitor with an angiotensin receptor blocker as routine hypertension treatment.
- Do not continue automatic titration when pregnancy, angioedema history, significant renal artery stenosis, hyperkalaemia, or major renal deterioration is identified.
"#;

const ACE_INHIBITOR_SAFETY: &str = r#"# ACE-Inhibitor Safety — What Not To Do Reference

> Status: v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.

## Purpose and scope
- Use before prescribing or titrating an ACE inhibitor such as ramipril, lisinopril, or enalapril.
- This document is intentionally what-not-to-do focused: it surfaces contraindications, monitoring obligations, and interaction hazards.
- It is not a complete prescribing reference; use the local formulary and current clinical guidance for individual decisions.

## Absolute or near-absolute contraindications
- Do not use an ACE inhibitor in pregnancy; exposure can cause fetal renal toxicity, oligohydramnios, growth restriction, and other harm.
- Do not use an ACE inhibitor in a patient with a history of ACE-inhibitor-associated angioedema; recurrence can be life-threatening.
- Do not use an ACE inhibitor in known bilateral renal artery stenosis or renal artery stenosis in a solitary kidney.
- Do not start treatment when potassium is already significantly elevated; correct or investigate hyperkalaemia first according to urgency.
- Do not ignore hypersensitivity to the same drug class.

## High-risk cautions
- Use specialist or senior advice when renovascular disease is suspected, renal function is poor, potassium is near the upper limit, or the patient is volume depleted.
- Use particular caution after diarrhoea, vomiting, poor intake, high-dose diuretics, dialysis change, or acute kidney injury.
- Lower starting doses and slower titration may be needed in older, frail, renally impaired, or hypotension-prone patients.
- Do not combine an ACE inhibitor with an angiotensin receptor blocker as routine practice; dual blockade increases renal and potassium harm.

## Mandatory monitoring obligations
- Measure baseline U&E, creatinine/eGFR, and potassium before starting or titrating whenever testing is clinically feasible.
- Recheck renal function and potassium within 1–2 weeks after initiation and within 1–2 weeks after each dose increase.
- Check sooner when baseline renal impairment, diabetes, heart failure, diuretic use, volume depletion, older age, or interacting medicines increase risk.
- Do not assume a normal baseline result removes the need for post-titration monitoring.
- Record the monitoring plan and who is responsible for acting on abnormal results.

## When not to continue automatic titration
- Do not continue automatic dose escalation if symptomatic hypotension, syncope, or acute illness emerges.
- A creatinine rise of about 30% or more, a major eGFR fall, or potassium of 6.0 mmol/L or higher after initiation/titration requires prompt reassessment and usually stopping or specialist advice rather than routine continuation.
- Smaller renal changes can still matter in context; interpret trend, baseline kidney disease, hydration, and interacting medicines.
- Do not ignore cough, angioedema symptoms, facial or tongue swelling, wheeze, or airway symptoms; angioedema is an emergency.

## Interaction hazards
- NSAIDs, including intermittent ibuprofen or naproxen use, increase acute kidney injury risk especially with diuretics or dehydration.
- Potassium-sparing diuretics such as spironolactone, potassium supplements, and salt substitutes containing potassium increase hyperkalaemia risk.
- Lithium levels can rise with ACE inhibitors; avoid the combination when possible or use specialist monitoring.
- Trimethoprim and other potassium-raising medicines can compound hyperkalaemia risk in susceptible patients.
- Review over-the-counter medicines, herbal products, and intermittent NSAID use rather than relying only on the repeat prescription list.

## Documentation checklist
- Record pregnancy status or pregnancy potential counselling when relevant, angioedema history, renal artery stenosis history, baseline potassium, creatinine/eGFR, and interacting medicines.
- Record the exact post-start/post-titration monitoring date and the action plan for abnormal renal function or potassium.
- If a contraindication cannot be excluded because information is missing, treat that as missing safety evidence rather than as reassurance.
"#;

const TYPE2_DIABETES_REVIEW: &str = r#"# Type 2 Diabetes Review — GP Consultation Reference

> Status: v001-draft — synthetic reference for verification machinery testing; requires clinical validation before any real use.

## Purpose and scope
- Use for routine review of type 2 diabetes, medication review, glycaemic control, cardiovascular risk, and complication surveillance.
- Treatment targets must be individualized for age, frailty, comorbidity, hypoglycaemia risk, pregnancy status, patient preference, and local guideline.
- This reference supports review completeness; it is not an autonomous prescribing protocol.

## Metformin first-line principle
- Metformin is the usual first-line medication for type 2 diabetes when not contraindicated and when tolerated.
- Start low and titrate gradually where possible to reduce gastrointestinal adverse effects; modified-release treatment can help selected patients.
- Assess nausea, diarrhoea, abdominal upset, appetite, adherence, hydration, alcohol use, and renal function rather than assuming intolerance or non-adherence.
- Long-term metformin can reduce vitamin B12; consider testing when anaemia, neuropathy, cognitive symptoms, or clinical suspicion arise.

## Renal-function considerations for metformin
- Check renal function before starting metformin and monitor at least annually, more often when renal impairment or other risk factors are present.
- Review the metformin dose and overall risk when eGFR falls below 45 mL/min/1.73 m2; reduced dosing or closer monitoring may be required by local guidance.
- Metformin is generally stopped or not used when eGFR is below 30 mL/min/1.73 m2 because lactic acidosis risk rises.
- Use particular caution during dehydration, acute kidney injury, severe infection, hypoxia, heart failure decompensation, liver disease, heavy alcohol use, or iodinated contrast pathways.
- Do not treat a single eGFR value in isolation during acute illness; assess trend, hydration, and acute kidney injury risk.

## Review cadence
- Review HbA1c and treatment response about every 3–6 months while treatment is changing or control is unstable.
- Once stable, review at least every 6 months or according to local guidance, with annual complication and cardiovascular-risk review.
- Document renal function, blood pressure, weight, smoking, lipids, urine albumin status, foot risk, retinal screening status, medication adverse effects, and hypoglycaemia where relevant.
- Reinforce diet, physical activity, weight management, smoking cessation, and medication adherence at each review.

## Escalation triggers
- Escalate review when HbA1c remains above the individualized target despite adherence and tolerated therapy, or when control deteriorates.
- Cardiovascular disease, heart failure, chronic kidney disease, and high cardiovascular risk may change medication choice because some agents have organ-protective indications.
- Marked hyperglycaemia symptoms, weight loss, osmotic symptoms, recurrent infection, or suspected ketosis require timely clinical reassessment.
- Pregnancy, planning pregnancy, severe renal impairment, acute illness, or complex multimorbidity requires individualized or specialist input.
- Do not intensify treatment solely because time has passed; base escalation on measured control, patient factors, contraindications, adverse effects, and agreed targets.

## What not to miss
- Do not continue metformin unchanged without considering eGFR, acute kidney injury risk, dehydration, and interacting acute illness.
- Do not miss progressive renal impairment, urine albumin/protein abnormalities, foot ulcer risk, visual symptoms, or missed retinal screening.
- Do not overlook hypoglycaemia risk when insulin or sulfonylureas are part of the regimen.
- Do not ignore non-adherence caused by gastrointestinal adverse effects; assess the reason before escalating treatment.
- Record the next HbA1c, renal-function, medication-review, foot, retinal, and cardiovascular-risk follow-up plan.
"#;

/// Return the five-document GP seed corpus as `(filename, markdown)` pairs.
///
/// The corpus is data, not disk state. Callers that persist it are responsible
/// for choosing a clean output directory and for byte-for-byte writing. The
/// order is fixed and part of the deterministic test surface, though retrieval
/// sorts independently of input order.
pub fn gp_seed_corpus() -> Vec<(String, String)> {
    vec![
        (
            "headache-red-flags.md".to_string(),
            HEADACHE_RED_FLAGS.to_string(),
        ),
        (
            "chest-pain-assessment.md".to_string(),
            CHEST_PAIN_ASSESSMENT.to_string(),
        ),
        (
            "hypertension-management.md".to_string(),
            HYPERTENSION_MANAGEMENT.to_string(),
        ),
        (
            "ace-inhibitor-safety.md".to_string(),
            ACE_INHIBITOR_SAFETY.to_string(),
        ),
        (
            "type2-diabetes-review.md".to_string(),
            TYPE2_DIABETES_REVIEW.to_string(),
        ),
    ]
}

/// Deterministic term-frequency scorer mirroring retrieve.rs token_score.
/// Lowercase substring counts; unique whitespace tokens; tokens of length <= 2
/// and the fixed stopword list are ignored. Substring semantics are deliberate
/// for byte compatibility with the existing evidence layer, not a linguistic
/// claim of token-boundary correctness.
pub fn consult_token_score(query: &str, doc: &str) -> i64 {
    let dl = doc.to_lowercase();
    let mut score = 0i64;
    let mut seen = BTreeSet::new();
    for w in query.split_whitespace() {
        let w = w
            .trim_matches(|c: char| ".,;:()".contains(c))
            .to_lowercase();
        if w.len() > 2 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()) {
            score += dl.matches(&w).count() as i64;
        }
    }
    score
}

/// Normalize a canonical id or status string to lowercase snake_case using
/// Unicode alphanumerics. Any non-alphanumeric run becomes one underscore.
pub fn normalize_concept_id(raw: &str) -> String {
    let mut out = String::new();
    let mut last_was_separator = false;
    for ch in raw.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_was_separator = false;
        } else if !out.is_empty() && !last_was_separator {
            out.push('_');
            last_was_separator = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Resolve a raw concept id to the consultation controlled vocabulary. The
/// original normalized id is always included so unknown-but-exact canonical
/// ids still participate in hashing and text matching. Controlled vocabulary
/// ids are added when the input exactly matches or contains a sufficiently
/// specific alias. This intentionally errs toward coverage recall.
pub fn resolve_concept_id(raw: &str) -> BTreeSet<String> {
    let normalized = normalize_concept_id(raw);
    let mut out = BTreeSet::new();
    if normalized.is_empty() {
        return out;
    }
    out.insert(normalized.clone());
    for &(canonical, aliases) in CONSULT_CONCEPT_ALIASES {
        let canonical_key = normalize_concept_id(canonical);
        let mut hit = normalized == canonical_key;
        if !hit && canonical_key.len() >= 5 && normalized.contains(canonical_key.as_str()) {
            hit = true;
        }
        if !hit {
            for &alias in aliases {
                let alias_key = normalize_concept_id(alias);
                if normalized == alias_key
                    || (alias_key.len() >= 5 && normalized.contains(alias_key.as_str()))
                {
                    hit = true;
                    break;
                }
            }
        }
        if hit {
            out.insert(canonical_key);
        }
    }
    out
}

#[derive(Debug, Clone)]
struct ConceptFact {
    canonical_id: String,
    resolved: BTreeSet<String>,
    evidence: String,
    status: String,
    addressed: bool,
}

#[derive(Debug, Clone)]
struct ScoreBits {
    concept: i64,
    canonical_term: i64,
    evidence_term: i64,
    matched_concepts: BTreeSet<String>,
    matched_resolved: BTreeSet<String>,
}

impl ScoreBits {
    fn total(&self) -> i64 {
        self.concept + self.canonical_term + self.evidence_term
    }
}

fn concept_canonical_id(concept: &Value) -> Option<String> {
    if let Some(raw) = concept.as_str() {
        let normalized = normalize_concept_id(raw);
        return if normalized.is_empty() {
            None
        } else {
            Some(normalized)
        };
    }
    for key in ["canonical_id", "canonical", "concept_id", "id", "code"] {
        if let Some(raw) = concept.get(key).and_then(Value::as_str) {
            let normalized = normalize_concept_id(raw);
            if !normalized.is_empty() {
                return Some(normalized);
            }
        }
    }
    None
}

fn collect_text_bits(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_text_bits(item, out);
            }
        }
        Value::Object(_) => {
            for key in TEXT_KEYS.iter().copied() {
                if let Some(nested) = value.get(key) {
                    collect_text_bits(nested, out);
                }
            }
        }
        _ => {}
    }
}

fn evidence_text_for_concept(concept: &Value) -> String {
    if concept.is_string() {
        return String::new();
    }
    let mut bits = Vec::new();
    for key in TEXT_KEYS.iter().copied() {
        if let Some(value) = concept.get(key) {
            collect_text_bits(value, &mut bits);
        }
    }
    let mut seen = BTreeSet::new();
    let mut unique_bits = Vec::new();
    for bit in bits {
        if seen.insert(bit.clone()) {
            unique_bits.push(bit);
        }
    }
    unique_bits.join(" ")
}

fn status_for_concept(concept: &Value) -> String {
    for key in ["status", "state", "presence", "certainty"] {
        if let Some(raw) = concept.get(key).and_then(Value::as_str) {
            let normalized = normalize_concept_id(raw);
            if !normalized.is_empty() {
                return normalized;
            }
        }
    }
    "unspecified".to_string()
}

fn concept_is_addressed(concept: &Value, status: &str) -> bool {
    if concept.get("addressed").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if concept.get("asked").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    !matches!(
        status,
        "missing"
            | "unknown"
            | "uncertain"
            | "unassessed"
            | "not_assessed"
            | "unasked"
            | "not_asked"
            | "not_documented"
            | "undocumented"
    )
}

fn concept_facts(concepts: &[Value]) -> Vec<ConceptFact> {
    let mut facts = Vec::new();
    for concept in concepts {
        let canonical_id = concept_canonical_id(concept).unwrap_or_default();
        let resolved = if canonical_id.is_empty() {
            BTreeSet::new()
        } else {
            resolve_concept_id(&canonical_id)
        };
        let status = status_for_concept(concept);
        facts.push(ConceptFact {
            canonical_id,
            resolved,
            evidence: evidence_text_for_concept(concept),
            status: status.clone(),
            addressed: concept_is_addressed(concept, &status),
        });
    }
    facts
}

fn alias_phrases_for_fact(fact: &ConceptFact) -> BTreeSet<String> {
    let mut phrases = BTreeSet::new();
    if !fact.canonical_id.is_empty() {
        phrases.insert(fact.canonical_id.replace('_', " "));
    }
    for resolved in &fact.resolved {
        phrases.insert(resolved.replace('_', " "));
        for &(canonical, aliases) in CONSULT_CONCEPT_ALIASES {
            let canonical_key = normalize_concept_id(canonical);
            if canonical_key.as_str() == resolved.as_str() {
                for &alias in aliases {
                    let phrase = alias.trim().to_lowercase();
                    if !phrase.is_empty() {
                        phrases.insert(phrase);
                    }
                }
            }
        }
    }
    phrases
}

fn fact_matches_text(fact: &ConceptFact, text_lower: &str) -> bool {
    if fact.canonical_id.is_empty() {
        return false;
    }
    alias_phrases_for_fact(fact).iter().any(|phrase| {
        let trimmed = phrase.trim();
        trimmed.len() > 2 && text_lower.contains(trimmed)
    })
}

fn score_text_against_facts(text: &str, facts: &[ConceptFact]) -> ScoreBits {
    let text_lower = text.to_lowercase();
    let mut concept = 0i64;
    let mut canonical_term = 0i64;
    let mut evidence_term = 0i64;
    let mut matched_concepts = BTreeSet::new();
    let mut matched_resolved = BTreeSet::new();
    let mut counted_concepts = BTreeSet::new();

    for fact in facts {
        if !fact.canonical_id.is_empty() {
            let canonical_query = fact.canonical_id.replace('_', " ");
            canonical_term += consult_token_score(&canonical_query, text).min(CANONICAL_TERM_CAP);
            if fact_matches_text(fact, &text_lower) {
                matched_concepts.insert(fact.canonical_id.clone());
                for resolved in &fact.resolved {
                    matched_resolved.insert(resolved.clone());
                }
                if counted_concepts.insert(fact.canonical_id.clone()) {
                    concept += CONCEPT_MATCH_SCORE;
                }
            }
        }
        if !fact.evidence.is_empty() {
            evidence_term += consult_token_score(&fact.evidence, text).min(EVIDENCE_TERM_CAP);
        }
    }

    ScoreBits {
        concept,
        canonical_term,
        evidence_term,
        matched_concepts,
        matched_resolved,
    }
}

fn document_title(body: &str) -> String {
    for line in body.lines() {
        if let Some(title) = line.strip_prefix("# ") {
            return title.trim().to_string();
        }
    }
    String::new()
}

fn infer_doc_role(name: &str, body: &str) -> &'static str {
    let lower_name = name.to_lowercase();
    let lower_body = body.to_lowercase();
    let title = document_title(body).to_lowercase();
    if lower_name.contains("safety") || title.contains("safety") {
        "what-not-to-do"
    } else if lower_body.contains("## what not")
        || lower_body.contains("## contraindications")
        || lower_body.contains("## interaction")
    {
        "both"
    } else {
        "what-to-do"
    }
}

#[derive(Debug, Clone)]
struct MdSection {
    index: usize,
    heading: String,
    body: String,
}

fn markdown_sections(body: &str) -> Vec<MdSection> {
    let mut sections = Vec::new();
    let mut heading = "Overview".to_string();
    let mut current = String::new();
    let mut saw_heading = false;

    for line in body.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            if saw_heading || !current.trim().is_empty() {
                let index = sections.len();
                sections.push(MdSection {
                    index,
                    heading: heading.clone(),
                    body: current.trim().to_string(),
                });
            }
            heading = h.trim().to_string();
            current.clear();
            saw_heading = true;
        } else if line.starts_with("# ") {
            // The document title is committed separately as metadata.
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
        }
    }
    if saw_heading || !current.trim().is_empty() {
        let index = sections.len();
        sections.push(MdSection {
            index,
            heading,
            body: current.trim().to_string(),
        });
    }
    if sections.is_empty() && !body.trim().is_empty() {
        sections.push(MdSection {
            index: 0,
            heading: "Overview".to_string(),
            body: body.trim().to_string(),
        });
    }
    sections
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str(" [truncated]");
    out
}

fn matched_sections(body: &str, facts: &[ConceptFact]) -> Vec<Value> {
    let mut out = Vec::new();
    for section in markdown_sections(body) {
        let scoring_text = format!("{}\n{}", section.heading, section.body);
        let bits = score_text_against_facts(&scoring_text, facts);
        let score = bits.total();
        if score <= 0 {
            continue;
        }
        let excerpt_source = if section.body.is_empty() {
            format!("## {}", section.heading)
        } else {
            format!("## {}\n{}", section.heading, section.body)
        };
        out.push(json!({
            "section_index": section.index,
            "heading": section.heading,
            "section_score": score,
            "matched_concepts": bits.matched_concepts.iter().cloned().collect::<Vec<_>>(),
            "excerpt": truncate_chars(&excerpt_source, MAX_EXCERPT_CHARS),
        }));
    }
    out.sort_by(|a, b| {
        b["section_score"]
            .as_i64()
            .unwrap_or(0)
            .cmp(&a["section_score"].as_i64().unwrap_or(0))
            .then(
                a["section_index"]
                    .as_u64()
                    .unwrap_or(0)
                    .cmp(&b["section_index"].as_u64().unwrap_or(0)),
            )
    });
    out.truncate(MAX_SECTIONS_PER_DOC);
    out
}

fn score_documents(facts: &[ConceptFact], docs: &[(String, String)]) -> Vec<Value> {
    let mut scored = Vec::new();
    for (name, body) in docs {
        let bits = score_text_against_facts(body, facts);
        let total = bits.total();
        scored.push(json!({
            "doc_id": name,
            "doc_sha256": sha256_hex(body.as_bytes()),
            "title": document_title(body),
            "role": infer_doc_role(name, body),
            "score": total,
            "score_breakdown": {
                "concept": bits.concept,
                "canonical_term": bits.canonical_term,
                "evidence_term": bits.evidence_term,
                "total": total,
            },
            "matched_concepts": bits.matched_concepts.iter().cloned().collect::<Vec<_>>(),
            "matched_resolved_concepts": bits.matched_resolved.iter().cloned().collect::<Vec<_>>(),
            "matched_sections": matched_sections(body, facts),
        }));
    }
    scored
}

fn compare_scored_docs(a: &Value, b: &Value) -> Ordering {
    b["score"]
        .as_i64()
        .unwrap_or(0)
        .cmp(&a["score"].as_i64().unwrap_or(0))
        .then(
            a["doc_id"]
                .as_str()
                .unwrap_or("")
                .cmp(b["doc_id"].as_str().unwrap_or("")),
        )
}

fn sort_and_rank_scored_docs(mut scored: Vec<Value>) -> Vec<Value> {
    scored.sort_by(compare_scored_docs);
    for (idx, doc) in scored.iter_mut().enumerate() {
        if let Some(obj) = doc.as_object_mut() {
            obj.insert("rank".to_string(), json!((idx + 1) as u64));
        }
    }
    scored
}

fn retrieval_output(scored: &[Value], top_k: usize) -> Value {
    let documents: Vec<Value> = scored.iter().take(top_k).cloned().collect();
    let positive_count = scored
        .iter()
        .filter(|doc| doc["score"].as_i64().unwrap_or(0) > 0)
        .count();
    json!({
        "schema": CONSULT_RETRIEVAL_SCHEMA,
        "top_k": top_k as u64,
        "evaluated_document_count": scored.len() as u64,
        "returned_document_count": documents.len() as u64,
        "positive_score_document_count": positive_count as u64,
        "scoring": {
            "algorithm": "total = 20 per unique canonical-id alias hit + capped canonical token_score (max 10/concept) + capped evidence token_score (max 30/concept); descending total, doc_id ascending tie-break",
            "concept_match_score": CONCEPT_MATCH_SCORE,
            "canonical_term_cap": CANONICAL_TERM_CAP,
            "evidence_term_cap": EVIDENCE_TERM_CAP,
        },
        "documents": documents,
    })
}

/// Retrieve and rank guideline documents for extracted consultation concepts.
///
/// Input order does not affect output order. All documents are scored, then
/// sorted by descending integer score with `doc_id` ascending as the exact
/// tie-break; the top `top_k` are returned in the `documents` array. A zero
/// score does not exclude a document from ranking, because the pack commits
/// the deterministic retrieval surface rather than silently choosing a cutoff.
pub fn retrieve_for_concepts(
    concepts: &[Value],
    docs: &[(String, String)],
    top_k: usize,
) -> Value {
    let facts = concept_facts(concepts);
    let scored = sort_and_rank_scored_docs(score_documents(&facts, docs));
    retrieval_output(&scored, top_k)
}

fn concept_digest(facts: &[ConceptFact]) -> Value {
    let mut canonical_ids = BTreeSet::new();
    let mut by_status: BTreeMap<String, u64> = BTreeMap::new();
    let mut identified_count = 0u64;
    let mut unidentified_count = 0u64;
    for fact in facts {
        *by_status.entry(fact.status.clone()).or_insert(0) += 1;
        if fact.canonical_id.is_empty() {
            unidentified_count += 1;
        } else {
            identified_count += 1;
            canonical_ids.insert(fact.canonical_id.clone());
        }
    }
    let ids: Vec<String> = canonical_ids.iter().cloned().collect();
    let leaves: Vec<String> = ids
        .iter()
        .map(|id| sha256_hex(&canon(&Value::String(id.clone()))))
        .collect();
    json!({
        "input_concept_count": facts.len() as u64,
        "identified_concept_count": identified_count,
        "unidentified_concept_count": unidentified_count,
        "canonical_count": ids.len() as u64,
        "canonical_ids": ids,
        "canonical_id_order": "sorted-unique",
        "by_status": by_status,
        "leaf_sha256s": leaves,
        "leaf_construction": CONCEPT_LEAF_CONSTRUCTION,
        "merkle_root": merkle_root(&leaves),
    })
}

fn corpus_digest(docs: &[(String, String)]) -> Value {
    let mut entries: Vec<(String, String)> = docs
        .iter()
        .map(|(name, body)| (name.clone(), sha256_hex(body.as_bytes())))
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let leaves: Vec<String> = entries.iter().map(|(_, sha)| sha.clone()).collect();
    json!({
        "doc_count": entries.len() as u64,
        "docs": entries.iter().map(|(name, sha)| json!({
            "doc_id": name,
            "doc_sha256": sha,
        })).collect::<Vec<_>>(),
        "doc_order": "sorted-by-doc_id",
        "leaf_construction": CORPUS_LEAF_CONSTRUCTION,
        "merkle_root": merkle_root(&leaves),
    })
}

fn required_question(concept: &str) -> String {
    for &(key, question) in REQUIRED_EVIDENCE_QUESTIONS {
        if key == concept {
            return question.to_string();
        }
    }
    format!(
        "Document assessment evidence for {}.",
        concept.replace('_', " ")
    )
}

fn build_completeness_certificate(
    facts: &[ConceptFact],
    scored_docs: &[Value],
    docs: &[(String, String)],
    top_k: usize,
) -> Value {
    let mut addressed_keys = BTreeSet::new();
    for fact in facts {
        if !fact.canonical_id.is_empty() && fact.addressed {
            for resolved in &fact.resolved {
                addressed_keys.insert(resolved.clone());
            }
        }
    }

    let mut triggered_areas = Vec::new();
    let mut required_protocols = BTreeSet::new();
    let mut present_protocols = BTreeSet::new();
    let mut missing_protocols = BTreeSet::new();
    let mut missing_protocol_details = Vec::new();
    let mut all_required_concepts = BTreeSet::new();
    let mut all_covered_concepts = BTreeSet::new();
    let mut all_missing_concepts = BTreeSet::new();
    let mut missing_evidence = Vec::new();

    for area in PROTOCOL_AREAS {
        let triggered_by: Vec<String> = area
            .trigger_concepts
            .iter()
            .copied()
            .filter(|concept| addressed_keys.contains(*concept))
            .map(|concept| concept.to_string())
            .collect();
        if triggered_by.is_empty() {
            continue;
        }

        let mut covered = Vec::new();
        let mut missing = Vec::new();
        for required in area.required_concepts.iter().copied() {
            all_required_concepts.insert(required.to_string());
            if addressed_keys.contains(required) {
                covered.push(required.to_string());
                all_covered_concepts.insert(required.to_string());
            } else {
                missing.push(required.to_string());
                all_missing_concepts.insert(required.to_string());
                missing_evidence.push(json!({
                    "area_id": area.area_id,
                    "concept": required,
                    "question": required_question(required),
                    "reason": "required-evidence-not-addressed",
                }));
            }
        }
        let coverage_milli = if area.required_concepts.is_empty() {
            1000u64
        } else {
            covered.len() as u64 * 1000 / area.required_concepts.len() as u64
        };

        required_protocols.insert(area.protocol_doc.to_string());
        let corpus_has_doc = docs
            .iter()
            .any(|(name, _)| name.as_str() == area.protocol_doc);
        let scored_doc = scored_docs
            .iter()
            .find(|doc| doc["doc_id"].as_str() == Some(area.protocol_doc));
        let rank = scored_doc.and_then(|doc| doc["rank"].as_u64());
        let score = scored_doc
            .and_then(|doc| doc["score"].as_i64())
            .unwrap_or(0);
        let protocol_present = corpus_has_doc
            && score > 0
            && rank.map(|r| r <= top_k as u64).unwrap_or(false);

        let missing_reason = if !corpus_has_doc {
            Some("protocol-doc-not-in-corpus")
        } else if score <= 0 {
            Some("protocol-doc-scored-zero")
        } else if !protocol_present {
            Some("protocol-doc-outside-top-k")
        } else {
            None
        };
        if let Some(reason) = missing_reason {
            missing_protocols.insert(area.protocol_doc.to_string());
            missing_protocol_details.push(json!({
                "area_id": area.area_id,
                "doc_id": area.protocol_doc,
                "reason": reason,
                "doc_in_corpus": corpus_has_doc,
                "doc_rank": rank,
                "doc_score": score,
            }));
        } else {
            present_protocols.insert(area.protocol_doc.to_string());
        }

        triggered_areas.push(json!({
            "area_id": area.area_id,
            "protocol_doc": area.protocol_doc,
            "triggered_by": triggered_by,
            "required_concepts": area.required_concepts,
            "covered_concepts": covered,
            "missing_concepts": missing,
            "coverage_milli": coverage_milli,
            "protocol_doc_in_corpus": corpus_has_doc,
            "protocol_doc_rank": rank,
            "protocol_doc_score": score,
            "protocol_doc_in_pack": protocol_present,
        }));
    }

    let required_vec: Vec<String> = required_protocols.iter().cloned().collect();
    let present_vec: Vec<String> = present_protocols.iter().cloned().collect();
    let missing_vec: Vec<String> = missing_protocols.iter().cloned().collect();
    let required_concepts_vec: Vec<String> = all_required_concepts.iter().cloned().collect();
    let covered_concepts_vec: Vec<String> = all_covered_concepts.iter().cloned().collect();
    let missing_concepts_vec: Vec<String> = all_missing_concepts.iter().cloned().collect();
    let verdict = if missing_vec.is_empty() && missing_concepts_vec.is_empty() {
        "CLEAR"
    } else {
        "FLAG"
    };

    let mut cert = json!({
        "schema": CONSULT_COMPLETENESS_SCHEMA,
        "coverage_basis": "A concept counts as addressed when its canonical id resolves to the required vocabulary and it is not explicitly missing/unknown/unassessed; affirmed, denied, positive, and negative findings all count as coverage.",
        "triggered_areas": triggered_areas,
        "required_set": required_vec,
        "present": present_vec,
        "missing": missing_vec,
        "missing_protocol_details": missing_protocol_details,
        "required_concepts": required_concepts_vec,
        "covered_concepts": covered_concepts_vec,
        "missing_concepts": missing_concepts_vec,
        "missing_evidence": missing_evidence,
        "verdict": verdict,
    });
    cert["certificate_sha256"] = json!(canon_sha256(&cert));
    cert
}

fn bullet_lines_from_excerpt(excerpt: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in excerpt.lines() {
        let trimmed = line.trim();
        if let Some(item) = trimmed.strip_prefix("- ") {
            let item = item.trim();
            if !item.is_empty() {
                out.push(item.to_string());
            }
        }
    }
    out
}

fn build_what_not_to_do(scored_docs: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for doc in scored_docs {
        if doc["role"].as_str() != Some("what-not-to-do")
            || doc["score"].as_i64().unwrap_or(0) <= 0
        {
            continue;
        }
        let mut items = Vec::new();
        let mut seen = BTreeSet::new();
        let empty_sections = Vec::new();
        let sections = doc["matched_sections"]
            .as_array()
            .unwrap_or(&empty_sections);
        for section in sections {
            if let Some(excerpt) = section["excerpt"].as_str() {
                for item in bullet_lines_from_excerpt(excerpt) {
                    if seen.insert(item.clone()) {
                        items.push(item);
                    }
                }
            }
        }
        out.push(json!({
            "doc_id": doc["doc_id"],
            "doc_sha256": doc["doc_sha256"],
            "rank": doc["rank"],
            "score": doc["score"],
            "matched_concepts": doc["matched_concepts"],
            "cautions": items,
            "excerpts": doc["matched_sections"],
            "source": "safety-document",
        }));
    }
    out
}

/// Build one `alexandria.consult-pack.v1` evidence pack.
///
/// `snapshot_sha256` must commit the exact concept-extraction snapshot used by
/// the caller. `bells` is an opaque caller-supplied array from the streaming
/// engine; it is copied into the pack in input order and is never interpreted
/// here. `pack_sha256` is inserted last as the canonical hash of the pack
/// before that member exists (hash-before-commit).
pub fn build_consult_pack(
    encounter_key: &str,
    concepts: &[Value],
    snapshot_sha256: &str,
    bells: &[Value],
    docs: &[(String, String)],
    top_k: usize,
    computed_ts_ns: u64,
) -> Value {
    let facts = concept_facts(concepts);
    let scored = sort_and_rank_scored_docs(score_documents(&facts, docs));
    let retrieval = retrieval_output(&scored, top_k);
    let evidence_documents = retrieval["documents"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut retrieval_meta = retrieval.clone();
    if let Some(obj) = retrieval_meta.as_object_mut() {
        obj.remove("documents");
    }
    let digest = concept_digest(&facts);
    let corpus = corpus_digest(docs);
    let what_not_to_do = build_what_not_to_do(&scored);
    let completeness = build_completeness_certificate(&facts, &scored, docs, top_k);

    let mut pack = json!({
        "schema": CONSULT_PACK_SCHEMA,
        "encounter_key": encounter_key,
        "snapshot_sha256": snapshot_sha256,
        "computed_ts_ns": computed_ts_ns,
        "concept_digest": digest,
        "corpus_digest": corpus,
        "retrieval": retrieval_meta,
        "evidence_documents": evidence_documents,
        "what_not_to_do": what_not_to_do,
        "bells": bells,
        "completeness": completeness,
        "reference_status": DRAFT_LABEL,
        "note": "consultation evidence retrieval over extracted concepts; deterministic verification artifact, not autonomous medical advice",
    });
    pack["pack_sha256"] = json!(canon_sha256(&pack));
    pack
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn strict_string_vec(value: &Value) -> Option<Vec<String>> {
    let array = value.as_array()?;
    let mut out = Vec::new();
    for item in array {
        out.push(item.as_str()?.to_string());
    }
    Some(out)
}

fn sorted_unique(items: &[String]) -> bool {
    items
        .iter()
        .zip(items.iter().skip(1))
        .all(|(a, b)| a < b)
}

fn optional_u64(value: &Value, field: &str) -> Option<u64> {
    value.get(field).and_then(Value::as_u64)
}

fn verify_concept_digest(pack: &Value, fails: &mut Vec<String>) {
    let Some(digest) = pack.get("concept_digest") else {
        fails.push("missing concept_digest".to_string());
        return;
    };
    let Some(ids) = digest
        .get("canonical_ids")
        .and_then(strict_string_vec)
    else {
        fails.push("concept_digest canonical_ids missing or invalid".to_string());
        return;
    };
    if !sorted_unique(&ids) {
        fails.push("concept_digest canonical_ids not sorted unique".to_string());
    }
    let leaves: Vec<String> = ids
        .iter()
        .map(|id| sha256_hex(&canon(&Value::String(id.clone()))))
        .collect();
    let recomputed_root = merkle_root(&leaves);
    if digest.get("merkle_root").and_then(Value::as_str) != Some(recomputed_root.as_str()) {
        fails.push("concept_digest merkle_root mismatch".to_string());
    }
    if let Some(committed_leaves) = digest
        .get("leaf_sha256s")
        .and_then(strict_string_vec)
    {
        if committed_leaves != leaves {
            fails.push("concept_digest leaf_sha256s mismatch".to_string());
        }
    } else {
        fails.push("concept_digest leaf_sha256s missing or invalid".to_string());
    }

    let input_count = optional_u64(digest, "input_concept_count");
    let identified = optional_u64(digest, "identified_concept_count");
    let unidentified = optional_u64(digest, "unidentified_concept_count");
    let canonical_count = optional_u64(digest, "canonical_count");
    match (input_count, identified, unidentified, canonical_count) {
        (Some(input), Some(identified), Some(unidentified), Some(canonical)) => {
            if identified + unidentified != input {
                fails.push("concept_digest input/identified/unidentified count mismatch".to_string());
            }
            if canonical != ids.len() as u64 {
                fails.push("concept_digest canonical_count mismatch".to_string());
            }
            if ids.len() as u64 > identified {
                fails.push("concept_digest canonical ids exceed identified concepts".to_string());
            }
            let status_sum: u64 = digest
                .get("by_status")
                .and_then(Value::as_object)
                .map(|obj| obj.values().filter_map(Value::as_u64).sum())
                .unwrap_or(0);
            if status_sum != input {
                fails.push("concept_digest by_status count mismatch".to_string());
            }
        }
        _ => fails.push("concept_digest count fields missing or invalid".to_string()),
    }
}

fn verify_corpus_digest(pack: &Value, fails: &mut Vec<String>) {
    let Some(digest) = pack.get("corpus_digest") else {
        fails.push("missing corpus_digest".to_string());
        return;
    };
    let Some(doc_entries) = digest.get("docs").and_then(Value::as_array) else {
        fails.push("corpus_digest docs missing or invalid".to_string());
        return;
    };
    let mut names = Vec::new();
    let mut leaves = Vec::new();
    for entry in doc_entries {
        let Some(name) = entry.get("doc_id").and_then(Value::as_str) else {
            fails.push("corpus_digest doc entry missing doc_id".to_string());
            continue;
        };
        let Some(sha) = entry.get("doc_sha256").and_then(Value::as_str) else {
            fails.push("corpus_digest doc entry missing doc_sha256".to_string());
            continue;
        };
        if !is_sha256_hex(sha) {
            fails.push(format!("corpus_digest {name} sha256 malformed"));
        }
        names.push(name.to_string());
        leaves.push(sha.to_string());
    }
    if !sorted_unique(&names) {
        fails.push("corpus_digest doc ids not sorted unique".to_string());
    }
    if digest.get("doc_count").and_then(Value::as_u64) != Some(names.len() as u64) {
        fails.push("corpus_digest doc_count mismatch".to_string());
    }
    let recomputed_root = merkle_root(&leaves);
    if digest.get("merkle_root").and_then(Value::as_str) != Some(recomputed_root.as_str()) {
        fails.push("corpus_digest merkle_root mismatch".to_string());
    }
}

fn verify_evidence_documents(pack: &Value, fails: &mut Vec<String>) {
    let Some(documents) = pack
        .get("evidence_documents")
        .and_then(Value::as_array)
    else {
        fails.push("evidence_documents missing or invalid".to_string());
        return;
    };
    let mut previous: Option<(i64, String)> = None;
    let mut order_bad = false;
    let mut seen = BTreeSet::new();
    for (idx, doc) in documents.iter().enumerate() {
        let id = doc.get("doc_id").and_then(Value::as_str).unwrap_or("");
        let score = doc.get("score").and_then(Value::as_i64).unwrap_or(0);
        if id.is_empty() {
            fails.push(format!("evidence_documents[{idx}] missing doc_id"));
        }
        if !seen.insert(id.to_string()) {
            fails.push(format!("duplicate evidence document {id}"));
        }
        if doc.get("rank").and_then(Value::as_u64) != Some((idx + 1) as u64) {
            fails.push(format!("evidence document {id} rank mismatch"));
        }
        if !doc
            .get("doc_sha256")
            .and_then(Value::as_str)
            .map(is_sha256_hex)
            .unwrap_or(false)
        {
            fails.push(format!("evidence document {id} sha256 malformed"));
        }
        let breakdown = &doc["score_breakdown"];
        let breakdown_total = breakdown["concept"].as_i64().unwrap_or(0)
            + breakdown["canonical_term"].as_i64().unwrap_or(0)
            + breakdown["evidence_term"].as_i64().unwrap_or(0);
        if breakdown["total"].as_i64() != Some(breakdown_total)
            || breakdown["total"].as_i64() != Some(score)
        {
            fails.push(format!("evidence document {id} score breakdown mismatch"));
        }
        if let Some((prev_score, prev_id)) = &previous {
            if score > *prev_score || (score == *prev_score && id < prev_id.as_str()) {
                order_bad = true;
            }
        }
        previous = Some((score, id.to_string()));
    }
    if order_bad {
        fails.push("evidence_documents ranking order invalid".to_string());
    }

    let retrieval = &pack["retrieval"];
    if retrieval.get("schema").and_then(Value::as_str) != Some(CONSULT_RETRIEVAL_SCHEMA) {
        fails.push("retrieval schema mismatch".to_string());
    }
    let returned = retrieval.get("returned_document_count").and_then(Value::as_u64);
    let evaluated = retrieval.get("evaluated_document_count").and_then(Value::as_u64);
    let top_k = retrieval.get("top_k").and_then(Value::as_u64);
    if returned != Some(documents.len() as u64) {
        fails.push("retrieval returned_document_count mismatch".to_string());
    }
    match (returned, evaluated, top_k) {
        (Some(returned), Some(evaluated), Some(top_k)) => {
            let expected = evaluated.min(top_k);
            if returned != expected {
                fails.push("retrieval top_k/evaluated/returned consistency mismatch".to_string());
            }
        }
        _ => fails.push("retrieval count fields missing or invalid".to_string()),
    }
}

fn verify_completeness_structure(cert: &Value, fails: &mut Vec<String>) {
    if cert.get("schema").and_then(Value::as_str) != Some(CONSULT_COMPLETENESS_SCHEMA) {
        fails.push("completeness schema mismatch".to_string());
    }
    let mut stripped = cert.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("certificate_sha256");
    }
    let expected_hash = cert.get("certificate_sha256").and_then(Value::as_str);
    let recomputed_hash = canon_sha256(&stripped);
    if expected_hash != Some(recomputed_hash.as_str()) {
        fails.push("completeness certificate hash mismatch".to_string());
    }

    let required = cert
        .get("required_set")
        .and_then(strict_string_vec)
        .unwrap_or_default();
    let present = cert
        .get("present")
        .and_then(strict_string_vec)
        .unwrap_or_default();
    let missing = cert
        .get("missing")
        .and_then(strict_string_vec)
        .unwrap_or_default();
    if !sorted_unique(&required) || !sorted_unique(&present) || !sorted_unique(&missing) {
        fails.push("completeness protocol arrays not sorted unique".to_string());
    }
    let required_set: BTreeSet<String> = required.iter().cloned().collect();
    let present_set: BTreeSet<String> = present.iter().cloned().collect();
    let missing_set: BTreeSet<String> = missing.iter().cloned().collect();
    if !present_set.is_subset(&required_set) || !missing_set.is_subset(&required_set) {
        fails.push("completeness present/missing not subsets of required_set".to_string());
    }
    let expected_missing: Vec<String> = required_set
        .difference(&present_set)
        .cloned()
        .collect();
    if expected_missing != missing {
        fails.push("completeness protocol missing mismatch".to_string());
    }

    let covered = cert
        .get("covered_concepts")
        .and_then(strict_string_vec)
        .unwrap_or_default();
    let missing_concepts = cert
        .get("missing_concepts")
        .and_then(strict_string_vec)
        .unwrap_or_default();
    let covered_set: BTreeSet<String> = covered.iter().cloned().collect();
    let missing_concepts_set: BTreeSet<String> = missing_concepts.iter().cloned().collect();
    if !covered_set.is_disjoint(&missing_concepts_set) {
        fails.push("completeness covered/missing concepts overlap".to_string());
    }
    let expected_verdict = if missing.is_empty() && missing_concepts.is_empty() {
        "CLEAR"
    } else {
        "FLAG"
    };
    if cert.get("verdict").and_then(Value::as_str) != Some(expected_verdict) {
        fails.push("completeness verdict inconsistent with missing sets".to_string());
    }

    if let Some(areas) = cert.get("triggered_areas").and_then(Value::as_array) {
        for (area_idx, area) in areas.iter().enumerate() {
            let area_id = area
                .get("area_id")
                .and_then(Value::as_str)
                .unwrap_or("<unknown>");
            let req = area
                .get("required_concepts")
                .and_then(strict_string_vec)
                .unwrap_or_default();
            let cov = area
                .get("covered_concepts")
                .and_then(strict_string_vec)
                .unwrap_or_default();
            let miss = area
                .get("missing_concepts")
                .and_then(strict_string_vec)
                .unwrap_or_default();
            let cov_set: BTreeSet<String> = cov.iter().cloned().collect();
            let miss_set: BTreeSet<String> = miss.iter().cloned().collect();
            let req_set: BTreeSet<String> = req.iter().cloned().collect();
            if cov.len() != cov_set.len()
                || miss.len() != miss_set.len()
                || req.len() != req_set.len()
            {
                fails.push(format!("completeness area {area_id} duplicate concept entries"));
            }
            if !cov_set.is_disjoint(&miss_set) {
                fails.push(format!("completeness area {area_id} coverage overlap"));
            }
            let union: BTreeSet<String> = cov_set.union(&miss_set).cloned().collect();
            if union != req_set {
                fails.push(format!(
                    "completeness area {area_id} required/covered/missing union mismatch"
                ));
            }
            let expected_milli = if req.is_empty() {
                1000u64
            } else {
                cov.len() as u64 * 1000 / req.len() as u64
            };
            if area.get("coverage_milli").and_then(Value::as_u64) != Some(expected_milli) {
                fails.push(format!(
                    "completeness area {area_id} coverage_milli mismatch"
                ));
            }
            if area.get("protocol_doc_rank").is_some()
                && !area["protocol_doc_rank"].is_null()
                && area["protocol_doc_rank"].as_u64().is_none()
            {
                fails.push(format!(
                    "completeness area {area_idx} protocol_doc_rank malformed"
                ));
            }
        }
    } else {
        fails.push("completeness triggered_areas missing or invalid".to_string());
    }
}

/// Verify a consultation pack's hash-before-commit and internal structure.
/// Returns an empty vector for pass; each string is an independent failure.
/// External truth is out of scope: this verifies recomputability and internal
/// consistency, not whether the clinical content or concept extraction itself
/// was correct.
pub fn verify_consult_pack(pack: &Value) -> Vec<String> {
    let mut fails = Vec::new();
    if pack.get("schema").and_then(Value::as_str) != Some(CONSULT_PACK_SCHEMA) {
        fails.push("schema mismatch".to_string());
    }

    let committed_hash = pack.get("pack_sha256").and_then(Value::as_str);
    match committed_hash {
        Some(hash) if is_sha256_hex(hash) => {}
        Some(_) => fails.push("pack_sha256 malformed".to_string()),
        None => fails.push("pack_sha256 missing".to_string()),
    }
    let mut stripped = pack.clone();
    if let Some(obj) = stripped.as_object_mut() {
        obj.remove("pack_sha256");
    }
    let recomputed_hash = canon_sha256(&stripped);
    if committed_hash != Some(recomputed_hash.as_str()) {
        fails.push("pack_sha256 mismatch".to_string());
    }

    if !pack
        .get("snapshot_sha256")
        .and_then(Value::as_str)
        .map(is_sha256_hex)
        .unwrap_or(false)
    {
        fails.push("snapshot_sha256 missing or malformed".to_string());
    }
    if pack.get("computed_ts_ns").and_then(Value::as_u64).is_none() {
        fails.push("computed_ts_ns missing or invalid".to_string());
    }
    if !pack.get("bells").map(Value::is_array).unwrap_or(false) {
        fails.push("bells missing or not an array".to_string());
    }
    if !pack
        .get("what_not_to_do")
        .map(Value::is_array)
        .unwrap_or(false)
    {
        fails.push("what_not_to_do missing or not an array".to_string());
    }

    verify_concept_digest(pack, &mut fails);
    verify_corpus_digest(pack, &mut fails);
    verify_evidence_documents(pack, &mut fails);
    if let Some(cert) = pack.get("completeness") {
        verify_completeness_structure(cert, &mut fails);
    } else {
        fails.push("missing completeness".to_string());
    }
    fails
}

#[cfg(test)]
mod tests {
    use super::{
        build_consult_pack, gp_seed_corpus, retrieve_for_concepts, verify_consult_pack,
        CONSULT_PACK_SCHEMA,
    };
    use serde_json::json;

    const SNAPSHOT: &str =
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn corpus_builder_is_deterministic_and_documents_are_bounded() {
        let first = gp_seed_corpus();
        let second = gp_seed_corpus();
        assert_eq!(first, second);
        assert_eq!(first.len(), 5);
        let expected = vec![
            "headache-red-flags.md",
            "chest-pain-assessment.md",
            "hypertension-management.md",
            "ace-inhibitor-safety.md",
            "type2-diabetes-review.md",
        ];
        let names: Vec<&str> = first.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, expected);
        for (name, body) in &first {
            let line_count = body.lines().count();
            assert!(
                (30..=60).contains(&line_count),
                "{name} has {line_count} lines, expected 30..=60"
            );
            assert!(body.contains("v001-draft"));
            assert!(body.contains("requires clinical validation"));
        }
    }

    #[test]
    fn headache_concepts_rank_headache_red_flags_first() {
        let docs = gp_seed_corpus();
        let concepts = vec![json!({
            "canonical_id": "headache",
            "evidence": "worse in the morning with pressure behind the eyes",
            "status": "affirmed",
        })];
        let out = retrieve_for_concepts(&concepts, &docs, 5);
        assert_eq!(
            out["documents"][0]["doc_id"],
            json!("headache-red-flags.md")
        );
        assert!(
            out["documents"][0]["score"].as_i64().unwrap()
                > out["documents"][1]["score"].as_i64().unwrap()
        );
        let matched = out["documents"][0]["matched_concepts"]
            .as_array()
            .unwrap();
        assert!(matched.iter().any(|v| v == &json!("headache")));
    }

    #[test]
    fn chest_pain_concepts_rank_chest_pain_document_first() {
        let docs = gp_seed_corpus();
        let concepts = vec![json!({
            "canonical_id": "chest_pain",
            "evidence": "crushing exertional chest pain radiating to the left arm with sweating",
            "status": "affirmed",
        })];
        let out = retrieve_for_concepts(&concepts, &docs, 5);
        assert_eq!(
            out["documents"][0]["doc_id"],
            json!("chest-pain-assessment.md")
        );
        assert!(
            out["documents"][0]["score"].as_i64().unwrap()
                > out["documents"][1]["score"].as_i64().unwrap()
        );
    }

    #[test]
    fn ace_concepts_surface_safety_document_in_pack() {
        let docs = gp_seed_corpus();
        let concepts = vec![json!({
            "canonical_id": "ramipril",
            "evidence": "plan to titrate ramipril from 2.5 mg after checking renal function and potassium",
            "status": "affirmed",
        })];
        let pack = build_consult_pack("enc-test", &concepts, SNAPSHOT, &[], &docs, 5, 1_000);
        assert!(pack["what_not_to_do"].as_array().unwrap().iter().any(
            |doc| doc["doc_id"] == json!("ace-inhibitor-safety.md")
        ));
    }

    #[test]
    fn pack_assembly_and_verify_pass() {
        let docs = gp_seed_corpus();
        let concepts = vec![json!({
            "canonical_id": "chest_pain",
            "evidence": [
                {"span_text": "pain radiating to the left arm"},
                {"span_text": "associated sweating"}
            ],
            "status": "affirmed",
        })];
        let bells = vec![json!({"kind": "opaque-test-bell", "seq": 1})];
        let pack = build_consult_pack(
            "enc-test-001",
            &concepts,
            SNAPSHOT,
            &bells,
            &docs,
            3,
            1_234_567_890,
        );
        assert_eq!(pack["schema"], json!(CONSULT_PACK_SCHEMA));
        assert_eq!(pack["bells"], json!(bells));
        assert_eq!(
            pack["evidence_documents"][0]["doc_id"],
            json!("chest-pain-assessment.md")
        );
        assert_eq!(pack["pack_sha256"].as_str().unwrap().len(), 64);
        assert_eq!(verify_consult_pack(&pack), Vec::<String>::new());
    }

    #[test]
    fn tampering_is_detected() {
        let docs = gp_seed_corpus();
        let concepts = vec![json!({
            "canonical_id": "headache",
            "evidence": "worse in the morning",
            "status": "affirmed",
        })];
        let pack = build_consult_pack("enc-test", &concepts, SNAPSHOT, &[], &docs, 3, 2_000);
        let mut tampered = pack.clone();
        if let Some(documents) = tampered["evidence_documents"].as_array_mut() {
            documents[0]["score"] = json!(999_999);
        }
        let fails = verify_consult_pack(&tampered);
        assert!(!fails.is_empty());
        assert!(fails.iter().any(|failure| failure.contains("pack_sha256 mismatch")));

        let mut cert_tampered = pack.clone();
        cert_tampered["completeness"]["verdict"] = json!("CLEAR");
        let fails = verify_consult_pack(&cert_tampered);
        assert!(!fails.is_empty());
    }

    #[test]
    fn partial_headache_consultation_reports_missing_red_flag_evidence() {
        let docs = gp_seed_corpus();
        let concepts = vec![
            json!({
                "canonical_id": "headache",
                "evidence": "new headache for two days",
                "status": "affirmed",
            }),
            json!({
                "canonical_id": "no_thunderclap_onset",
                "evidence": "patient denies sudden onset",
                "status": "denied",
            }),
        ];
        let pack = build_consult_pack("enc-headache", &concepts, SNAPSHOT, &[], &docs, 5, 3_000);
        let cert = &pack["completeness"];
        assert_eq!(cert["verdict"], json!("FLAG"));
        let missing: Vec<&str> = cert["missing_concepts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(missing.contains(&"neurological_deficit"));
        assert!(missing.contains(&"positional_morning_headache"));
        assert!(missing.contains(&"visual_symptoms"));
        assert!(!missing.contains(&"thunderclap_headache"));

        let empty_entries = Vec::new();
        let entries = cert["missing_evidence"].as_array().unwrap_or(&empty_entries);
        assert!(entries.iter().any(|entry| {
            entry["area_id"] == json!("headache_red_flags")
                && entry["concept"] == json!("neurological_deficit")
                && entry["question"].as_str().unwrap().contains("weakness")
        }));
        assert_eq!(verify_consult_pack(&pack), Vec::<String>::new());
    }
}

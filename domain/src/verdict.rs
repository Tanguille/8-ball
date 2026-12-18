use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use crate::{config::BackendKind, question::Kind};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Bands {
    Noul { yes_at: f64, no_at: f64 },
    Level { min_confidence: f64 },
}

impl Bands {
    /// Not tuned for any model: they only keep uncalibrated answers from deciding much.
    /// A reranker scores how well the state matches the question's topic, not whether the answer
    /// is yes, so its noul answers stay `unsure` until calibration fits real thresholds.
    #[must_use]
    pub const fn default_for(kind: &Kind, backend: BackendKind) -> Self {
        match (kind, backend) {
            (Kind::Noul { .. }, BackendKind::Rerank) => Self::Noul {
                yes_at: 1.01,
                no_at: -0.01,
            },
            (Kind::Noul { .. }, _) => Self::Noul {
                yes_at: 0.85,
                no_at: 0.15,
            },
            _ => Self::Level {
                min_confidence: 0.6,
            },
        }
    }
}

fn confidence_choice(probabilities: &[f64]) -> f64 {
    let count = float(probabilities.len());

    ((probabilities[argmax(probabilities)] - 1.0 / count) / (1.0 - 1.0 / count)).max(0.0)
}

fn confidence_score(probabilities: &[f64]) -> f64 {
    let count = float(probabilities.len());
    let mode = float(argmax(probabilities));
    let distance: f64 = (0_u32..)
        .zip(probabilities)
        .map(|(index, probability)| probability * (f64::from(index) - mode).abs())
        .sum();
    let uniform: f64 = (0_u32..)
        .zip(probabilities)
        .map(|(index, _)| (f64::from(index) - (count - 1.0) / 2.0).abs() / count)
        .sum();

    (1.0 - distance / uniform).max(0.0)
}

#[must_use]
pub fn confidence(kind: &Kind, probabilities: &[f64]) -> f64 {
    match kind {
        Kind::Score { .. } => confidence_score(probabilities),
        _ => confidence_choice(probabilities),
    }
}

#[must_use]
pub fn expected_score(probabilities: &[f64]) -> f64 {
    (0_u32..)
        .zip(probabilities)
        .map(|(index, probability)| f64::from(index) * probability)
        .sum()
}

fn argmax(probabilities: &[f64]) -> usize {
    let mut best = 0;
    for i in 1..probabilities.len() {
        if probabilities[i] > probabilities[best] {
            best = i;
        }
    }

    best
}

/// probabilities[0] is P(yes) for noul.
#[must_use]
pub fn verdict(kind: &Kind, probabilities: &[f64], bands: Bands) -> String {
    match (kind, bands) {
        (Kind::Noul { .. }, Bands::Noul { yes_at, no_at }) => {
            let yes = probabilities[0];

            if yes >= yes_at && yes > no_at {
                "yes".into()
            } else if yes <= no_at && yes < yes_at {
                "no".into()
            } else {
                "unsure".into()
            }
        }
        (_, Bands::Level { min_confidence }) => {
            if confidence(kind, probabilities) >= min_confidence {
                kind.labels()[argmax(probabilities)].clone()
            } else {
                "unsure".into()
            }
        }
        // Noul bands on a choice or score question never decide.
        _ => "unsure".into(),
    }
}

/// First 16 hex chars of sha256(text).
#[must_use]
pub fn short_hash(text: &str) -> String {
    let mut hash = String::with_capacity(16);
    for byte in sha2::Sha256::digest(text.as_bytes()).iter().take(8) {
        write!(&mut hash, "{byte:02x}").expect("writing to String");
    }

    hash
}

/// Identity of the question's meaning: type + instructions + criteria (not the id).
#[must_use]
pub fn question_hash(question: &crate::question::Question) -> String {
    short_hash(
        &serde_json::to_string(&(&question.instructions, &question.kind))
            .expect("question serializes"),
    )
}

/// Identity of question + exact model. The url is excluded so a hostname change keeps calibrations.
///
/// Do not rename a `BackendKind` variant: its Debug name is hashed here, so stored calibrations and cached answers would be lost.
#[must_use]
pub fn calibration_id(question_hash: &str, kind: BackendKind, fingerprint: &str) -> String {
    short_hash(&format!("{question_hash}\n{kind:?}\n{fingerprint}"))
}

/// Deterministic draw in [0, 1) for one question and state, so exploration never flips an answer.
#[must_use]
pub fn explore_draw(question_hash: &str, state_hash: &str) -> f64 {
    let hash = sha2::Sha256::digest(format!("{question_hash}\n{state_hash}"));
    let draw = u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]);

    f64::from(draw) / (f64::from(u32::MAX) + 1.0)
}

/// Spec questions learn under their calibration id. Ad-hoc questions get a separate key: a spec also learns from the
/// labels of the same ad-hoc question, but an ad-hoc question never learns from a spec.
#[must_use]
pub fn calibration_key(calibration_id: &str, spec: Option<&str>) -> String {
    match spec {
        Some(_) => calibration_id.into(),
        None => short_hash(&format!("{calibration_id}\nad-hoc")),
    }
}

pub struct Example {
    pub probs: crate::Probs,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Report {
    pub examples: usize,
    pub decided: usize,
    pub correct: usize,
    pub precision: f64,
    pub coverage: f64,
    pub target: f64,
    /// Label -> its examples that the bands decide as something else. A label that loses none is left out.
    #[serde(default)]
    pub lost: BTreeMap<String, usize>,
    pub warnings: Vec<String>,
}

/// A NaN fails too.
pub fn check_target(target: f64) -> Result<(), String> {
    if (0.5..=0.99).contains(&target) {
        Ok(())
    } else {
        Err("precision must be between 0.5 and 0.99".into())
    }
}

/// The bands in use, which an automatic refit starts from.
#[derive(Debug, Clone, Copy)]
pub enum Previous {
    /// Fit new cutoffs. A side that the examples cannot set keeps its cutoff, or gets its default back if it was off
    /// or if `MAX_LOST` no longer allows it.
    Refit(Bands),
    /// Test these cutoffs and fit nothing, so this can only turn a side off.
    Check(Bands),
}

/// The largest share of an answer's labelled cases that a cutoff past its default may decide as something else.
/// Precision does not protect a rare answer: if almost every case is `no`, nearly any no cutoff meets the target.
const MAX_LOST: f64 = 0.1;

/// Fits bands to the examples. Only enough labels of the answers that a cutoff can skip move it past its default.
///
/// Without `previous` (a manual calibration), a side that the examples cannot set never decides. With `previous` (an
/// automatic refit), a side also never decides if the examples show that it misses the target. A later refit tries
/// such a side again at its default cutoff, against the labels of that moment.
pub fn calibrate(
    kind: &Kind,
    backend: BackendKind,
    examples: &[Example],
    target: f64,
    previous: Option<Previous>,
) -> Result<(Bands, Report), String> {
    check_target(target)?;
    let default = Bands::default_for(kind, backend);
    let mut warnings = Vec::new();
    let mut fit = |side: Option<&str>, default: f64, off: f64| {
        let cases = cases(kind, examples, side);
        let limit = |cutoff| held_back(&cases, side, default, cutoff);
        let mut cutoffs = thresholds(&cases, side, target).peekable();
        // Only the loosest cutoff that meets the target shows what the limit changed.
        warnings.extend(cutoffs.peek().and_then(|&cutoff| limit(cutoff)));

        cutoffs
            .find(|&cutoff| limit(cutoff).is_none())
            .unwrap_or_else(|| {
                let name = name(side);
                warnings.push(format!("{name}: not enough evidence for the target"));

                off
            })
    };
    let bands = match default {
        Bands::Noul { yes_at, no_at } => Bands::Noul {
            yes_at: fit(Some("yes"), yes_at, 1.01),
            no_at: fit(Some("no"), no_at, -0.01),
        },
        Bands::Level { min_confidence } => Bands::Level {
            min_confidence: fit(None, min_confidence, 1.01),
        },
    };
    // The correct and all clear answers under `bands`, of one side or of every side.
    let tally = |bands: Bands, side: Option<&str>| {
        let mut correct = 0;
        let mut decided = 0;
        for example in examples {
            let result = verdict(kind, &example.probs, bands);
            if result != "unsure" && side.is_none_or(|side| side == result) {
                decided += 1;
                correct += usize::from(result == example.label);
            }
        }

        (correct, decided)
    };
    let bands = previous.map_or(bands, |previous| {
        let merged = match previous {
            Previous::Refit(previous) => {
                merge(bands, previous, default, |side, previous, default| {
                    let cases = cases(kind, examples, side);
                    let Some(warning) = held_back(&cases, side, default, previous) else {
                        return previous;
                    };
                    // The fit can have the same warning already.
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }

                    default
                })
            }
            Previous::Check(previous) => {
                // The fit above does not count here, so its warnings would describe cutoffs that are not in use.
                warnings.clear();

                previous
            }
        };
        let mut check = |side: Option<&str>, cutoff: f64, off: f64| {
            let (correct, decided) = tally(merged, side);
            if !misses(correct, decided, target) {
                return cutoff;
            }
            let name = name(side);
            warnings.push(format!(
                "{name}: {correct} of {decided} clear answers right, below the {target} target; it now answers unsure"
            ));

            off
        };

        match merged {
            Bands::Noul { yes_at, no_at } => Bands::Noul {
                yes_at: check(Some("yes"), yes_at, 1.01),
                no_at: check(Some("no"), no_at, -0.01),
            },
            Bands::Level { min_confidence } => Bands::Level {
                min_confidence: check(None, min_confidence, 1.01),
            },
        }
    });
    let (correct, decided) = tally(bands, None);
    let mut lost = BTreeMap::new();
    for example in examples {
        let result = verdict(kind, &example.probs, bands);
        if result != "unsure" && result != example.label {
            *lost.entry(example.label.clone()).or_default() += 1;
        }
    }
    if examples.len() < 20 {
        warnings.push("fewer than 20 examples".into());
    }
    let report = Report {
        examples: examples.len(),
        decided,
        correct,
        precision: ratio(correct, decided),
        coverage: ratio(decided, examples.len()),
        target,
        lost,
        warnings,
    };

    Ok((bands, report))
}

/// A threshold outside [0, 1] never decides.
fn decides(threshold: f64) -> bool {
    (0.0..=1.0).contains(&threshold)
}

/// A side without a deciding threshold keeps the previous one if the labels allow it, else the default. `calibrate`
/// then turns off a side that misses the target.
///
/// `limit` gets a side, its previous cutoff and its default, and returns the one of the two that the labels allow.
fn merge(
    fitted: Bands,
    previous: Bands,
    default: Bands,
    mut limit: impl FnMut(Option<&str>, f64, f64) -> f64,
) -> Bands {
    let pick = |fitted: f64, previous: f64, default: f64| {
        if decides(fitted) {
            fitted
        } else if decides(previous) {
            previous
        } else {
            default
        }
    };

    match (fitted, previous, default) {
        (
            Bands::Noul { yes_at, no_at },
            Bands::Noul {
                yes_at: previous_yes,
                no_at: previous_no,
            },
            Bands::Noul {
                yes_at: default_yes,
                no_at: default_no,
            },
        ) => {
            let previous_yes = limit(Some("yes"), previous_yes, default_yes);
            let previous_no = limit(Some("no"), previous_no, default_no);
            let yes_at = pick(yes_at, previous_yes, default_yes);
            let no_at = pick(no_at, previous_no, default_no);
            if yes_at <= no_at {
                return Bands::Noul {
                    yes_at: previous_yes,
                    no_at: previous_no,
                };
            }

            Bands::Noul { yes_at, no_at }
        }
        (
            Bands::Level { min_confidence },
            Bands::Level {
                min_confidence: previous,
            },
            Bands::Level {
                min_confidence: default,
            },
        ) => Bands::Level {
            min_confidence: pick(min_confidence, limit(None, previous, default), default),
        },
        // Fitted and previous bands share the kind's shape: the calibration id includes the kind.
        _ => fitted,
    }
}

/// Whether `correct` of `selected` answers is too few for the target: a side that meets it does this badly with a
/// probability below 1 - `target`. So the evidence needed follows the target. At 0.95, 0 of 2 is enough and 0 of 1
/// is not.
fn misses(correct: usize, selected: usize, target: f64) -> bool {
    // P(X <= correct) for X ~ Binomial(selected, target). Each term comes from its logarithm, because
    // (1 - target)^selected underflows for a few hundred answers.
    let mut ln_term = float(selected) * (1.0 - target).ln();
    let mut probability = ln_term.exp();
    for count in 1..=correct {
        let step = float(selected + 1 - count) / float(count) * target / (1.0 - target);
        ln_term += step.ln();
        probability += ln_term.exp();
    }

    // 0 of 1 has a probability of exactly 1 - target, which rounding must not turn into a miss.
    probability < 1.0 - target - 1e-9
}

/// How warnings name one cutoff. `side` is the noul answer that the cutoff gives, or None for a choice or score question.
fn name(side: Option<&str>) -> String {
    side.map_or_else(|| "question".into(), |side| format!("{side} side"))
}

/// An example as one cutoff sees it.
struct Case<'a> {
    /// P(yes), or the confidence for a choice or score question.
    value: f64,
    label: &'a str,
    /// Whether a clear answer is right.
    correct: bool,
}

fn cases<'a>(kind: &Kind, examples: &'a [Example], side: Option<&str>) -> Vec<Case<'a>> {
    let labels = kind.labels();

    examples
        .iter()
        .map(|example| {
            let (value, answer) = side.map_or_else(
                || {
                    let answer = labels[argmax(&example.probs)].as_str();

                    (confidence(kind, &example.probs), answer)
                },
                |side| (example.probs[0], side),
            );

            Case {
                value,
                label: &example.label,
                correct: example.label == answer,
            }
        })
        .collect()
}

/// Whether a cutoff decides `value`: the no side decides low values, every other cutoff high ones.
fn selects(side: Option<&str>, cutoff: f64, value: f64) -> bool {
    if side == Some("no") {
        value <= cutoff
    } else {
        value >= cutoff
    }
}

/// The fewest cases that can show a share of wrong answers of at most `share`.
fn fewest(share: f64) -> f64 {
    // 1 - 0.9 is not exact in f64, so 1 / (1 - 0.9) is just above 10 and would round up to 11.
    (1.0 / share - 1e-9).ceil()
}

/// Why the labels do not allow a cutoff past its default, or None if they do.
fn held_back(cases: &[Case], side: Option<&str>, default: f64, cutoff: f64) -> Option<String> {
    if selects(side, default, cutoff) {
        return None;
    }
    let skipped = match side {
        Some("yes") => BTreeSet::from(["no"]),
        Some(_) => BTreeSet::from(["yes"]),
        // An option without labels cannot be judged, so it does not block the cutoff.
        None => cases.iter().map(|case| case.label).collect(),
    };
    let fewest = fewest(MAX_LOST);
    let name = name(side);

    skipped.into_iter().find_map(|answer| {
        let labelled = cases.iter().filter(|case| case.label == answer);
        let total = labelled.clone().count();
        let lost = labelled
            .filter(|case| !case.correct && selects(side, cutoff, case.value))
            .count();
        if ratio(lost, total) > MAX_LOST {
            return Some(format!(
                "{name}: {lost} of {total} '{answer}' labels would be lost at {cutoff:.2}, so the cutoff is stricter"
            ));
        }

        (float(total) < fewest).then(|| {
            format!(
                "{name}: {total} of the {fewest} '{answer}' labels needed to go past the default cutoff"
            )
        })
    })
}

/// The cutoffs that meet the target, the loosest first. Only correct values are candidates: a cutoff at a wrong value
/// adds a wrong answer and no correct one.
fn thresholds(cases: &[Case], side: Option<&str>, target: f64) -> impl Iterator<Item = f64> {
    let mut candidates: Vec<_> = cases
        .iter()
        .filter(|case| case.correct)
        .map(|case| case.value)
        .collect();
    candidates.sort_by(f64::total_cmp);
    if side == Some("no") {
        candidates.reverse();
    }
    candidates.dedup();
    let min_side = fewest(1.0 - target);

    candidates.into_iter().filter(move |&cutoff| {
        let (selected, correct) = cases
            .iter()
            .filter(|case| selects(side, cutoff, case.value))
            .fold((0, 0), |(selected, correct), case| {
                (selected + 1, correct + usize::from(case.correct))
            });
        float(selected) >= min_side && ratio(correct, selected) >= target
    })
}

fn ratio(numerator: usize, denominator: usize) -> f64 {
    if denominator == 0 {
        return 0.0;
    }

    float(numerator) / float(denominator)
}

fn float(count: usize) -> f64 {
    f64::from(u32::try_from(count).expect("count fits u32"))
}

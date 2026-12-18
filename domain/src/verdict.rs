use std::fmt::Write as _;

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

    /// Whether a side that decides under these bands never decides under `next`.
    #[must_use]
    pub fn loses_side(self, next: Self) -> bool {
        let lost = |before, after| decides(before) && !decides(after);
        match (self, next) {
            (
                Self::Noul { yes_at, no_at },
                Self::Noul {
                    yes_at: next_yes,
                    no_at: next_no,
                },
            ) => lost(yes_at, next_yes) || lost(no_at, next_no),
            (
                Self::Level { min_confidence },
                Self::Level {
                    min_confidence: next,
                },
            ) => lost(min_confidence, next),
            _ => false,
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

/// Fits bands to the examples.
///
/// Without `previous` (a manual calibration), a side that the examples cannot set never decides. With `previous` (an
/// automatic refit), that side keeps its cutoff, unless the examples show that it misses the target: then it never
/// decides either. A later refit tries such a side again at its default cutoff, against the labels of that moment.
pub fn calibrate(
    kind: &Kind,
    backend: BackendKind,
    examples: &[Example],
    target: f64,
    previous: Option<Bands>,
) -> Result<(Bands, Report), String> {
    check_target(target)?;
    let mut warnings = Vec::new();
    let labels = kind.labels();
    let bands = if matches!(kind, Kind::Noul { .. }) {
        let side = |label: &str| -> Vec<_> {
            examples
                .iter()
                .map(|example| (example.probs[0], example.label == label))
                .collect()
        };
        let yes_at = threshold(&side("yes"), true, target).unwrap_or_else(|| {
            warnings.push("yes side: not enough evidence for the target".into());
            1.01
        });
        let no_at = threshold(&side("no"), false, target).unwrap_or_else(|| {
            warnings.push("no side: not enough evidence for the target".into());
            -0.01
        });

        Bands::Noul { yes_at, no_at }
    } else {
        let data: Vec<_> = examples
            .iter()
            .map(|example| {
                (
                    confidence(kind, &example.probs),
                    labels[argmax(&example.probs)] == example.label,
                )
            })
            .collect();
        let min_confidence = threshold(&data, true, target).unwrap_or_else(|| {
            warnings.push("not enough evidence for the target".into());
            1.01
        });

        Bands::Level { min_confidence }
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
        let merged = merge(bands, previous, Bands::default_for(kind, backend));
        let mut check = |name: &str, side: Option<&str>, cutoff: f64, off: f64| {
            let (correct, decided) = tally(merged, side);
            if !misses(correct, decided, target) {
                return cutoff;
            }
            warnings.push(format!(
                "{name}: {correct} of {decided} clear answers right, below the {target} target; it now answers unsure"
            ));

            off
        };

        match merged {
            Bands::Noul { yes_at, no_at } => Bands::Noul {
                yes_at: check("yes side", Some("yes"), yes_at, 1.01),
                no_at: check("no side", Some("no"), no_at, -0.01),
            },
            Bands::Level { min_confidence } => Bands::Level {
                min_confidence: check("question", None, min_confidence, 1.01),
            },
        }
    });
    let (correct, decided) = tally(bands, None);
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
        warnings,
    };

    Ok((bands, report))
}

/// A threshold outside [0, 1] never decides.
fn decides(threshold: f64) -> bool {
    (0.0..=1.0).contains(&threshold)
}

/// Thin evidence alone never makes a question less certain: a side without a deciding threshold
/// keeps the previous one, else the default. `calibrate` then turns off a side that misses the target.
fn merge(fitted: Bands, previous: Bands, default: Bands) -> Bands {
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
            let yes_at = pick(yes_at, previous_yes, default_yes);
            let no_at = pick(no_at, previous_no, default_no);
            if yes_at <= no_at {
                return previous;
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
            min_confidence: pick(min_confidence, previous, default),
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

/// Only correct values are candidates: a cutoff at a wrong value adds a wrong answer and no correct one.
fn threshold(data: &[(f64, bool)], above: bool, target: f64) -> Option<f64> {
    let mut candidates: Vec<_> = data
        .iter()
        .filter(|(_, correct)| *correct)
        .map(|(value, _)| *value)
        .collect();
    candidates.sort_by(f64::total_cmp);
    if !above {
        candidates.reverse();
    }
    candidates.dedup();
    // 1 - 0.9 is not exact in f64, so 1 / (1 - 0.9) is just above 10 and would round up to 11.
    let min_side = (1.0 / (1.0 - target) - 1e-9).ceil();

    candidates.into_iter().find(|threshold| {
        let (selected, correct) = data
            .iter()
            .filter(|(value, _)| {
                if above {
                    value >= threshold
                } else {
                    value <= threshold
                }
            })
            .fold((0, 0), |(selected, correct), (_, is_correct)| {
                (selected + 1, correct + usize::from(*is_correct))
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

use domain::{
    config::BackendKind,
    question::Kind,
    verdict::{self, Bands, Example, Previous},
};

const fn noul() -> Kind {
    Kind::Noul { criteria: None }
}
fn choice(options: &[&str]) -> Kind {
    Kind::Choice {
        criteria: options
            .iter()
            .map(|option| ((*option).into(), String::new()))
            .collect(),
    }
}
fn example(probabilities: f64, label: &str) -> Example {
    Example {
        probs: vec![probabilities, 1.0 - probabilities],
        label: label.into(),
    }
}

#[test]
fn confidence_values() {
    let score = Kind::Score {
        criteria: vec![String::new(); 4],
    };
    for (kind, probabilities, expected) in [
        (
            choice(&["a", "b", "c"]),
            &[0.9998, 0.0001, 0.0001][..],
            0.9997,
        ),
        (score, &[0.0023, 0.116, 0.6753, 0.2064], 0.673),
        (noul(), &[0.5, 0.5], 0.0),
    ] {
        let confidence = verdict::confidence(&kind, probabilities);
        assert!(
            (confidence - expected).abs() < 1e-9,
            "{kind:?}: {confidence}"
        );
    }
}
#[test]
fn noul_default_bands() {
    let kind = noul();
    for (probabilities, want) in [
        (0.9, "yes"),
        (0.85, "yes"),
        (0.5, "unsure"),
        (0.15, "no"),
        (0.05, "no"),
    ] {
        assert_eq!(
            verdict::verdict(
                &kind,
                &[probabilities, 1.0 - probabilities],
                Bands::default_for(&kind, BackendKind::Systemone)
            ),
            want
        );
    }
}
#[test]
fn choice_default_bands() {
    let kind = choice(&["a", "b", "c"]);
    assert!((verdict::confidence(&kind, &[0.9, 0.05, 0.05]) - 0.85).abs() < 1e-9);
    assert_eq!(
        verdict::verdict(
            &kind,
            &[0.9, 0.05, 0.05],
            Bands::default_for(&kind, BackendKind::Systemone)
        ),
        "a"
    );
    assert_eq!(
        verdict::verdict(
            &kind,
            &[0.4, 0.35, 0.25],
            Bands::default_for(&kind, BackendKind::Systemone)
        ),
        "unsure"
    );
}
#[test]
fn score_verdict_is_mode_index() {
    let kind = Kind::Score {
        criteria: vec!["low".into(), "mid".into(), "high".into()],
    };
    assert_eq!(
        verdict::verdict(
            &kind,
            &[0.1, 0.8, 0.1],
            Bands::default_for(&kind, BackendKind::Systemone)
        ),
        "1"
    );
    assert!((verdict::expected_score(&[0.1, 0.8, 0.1]) - 1.0).abs() < 1e-9);
}

#[test]
fn uncalibrated_rerank_noul_is_unsure() {
    // A reranker scores topic match, not the answer, so even extreme scores must not decide.
    let kind = noul();
    for p_yes in [0.0, 0.001, 0.5, 0.999, 1.0] {
        assert_eq!(
            verdict::verdict(
                &kind,
                &[p_yes, 1.0 - p_yes],
                Bands::default_for(&kind, BackendKind::Rerank)
            ),
            "unsure"
        );
    }
}
#[test]
fn separable_noul() {
    let examples: Vec<_> = (0_u32..24)
        .map(|i| example(0.80 + 0.19 * f64::from(i) / 23.0, "yes"))
        .chain((0_u32..24).map(|i| example(0.01 + 0.19 * f64::from(i) / 23.0, "no")))
        .collect();
    let (bands, report) =
        verdict::calibrate(&noul(), BackendKind::Systemone, &examples, 0.95, None).unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };
    assert!((yes_at - 0.80).abs() < 1e-9);
    assert!((no_at - 0.20).abs() < 1e-9);
    assert!((report.coverage - 1.0).abs() < 1e-9);
    assert!((report.precision - 1.0).abs() < 1e-9);
    assert_eq!(report.decided, 48);
}
#[test]
fn too_few_examples() {
    let examples: Vec<_> = (0..5)
        .map(|_| example(0.9, "yes"))
        .chain((0..5).map(|_| example(0.1, "no")))
        .collect();
    let (bands, report) =
        verdict::calibrate(&noul(), BackendKind::Systemone, &examples, 0.95, None).unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };
    assert!((yes_at - 1.01).abs() < 1e-9);
    assert!((no_at + 0.01).abs() < 1e-9);
    assert!(report.warnings.len() >= 2);
    assert_eq!(report.decided, 0);
}
#[test]
fn bad_target() {
    for target in [0.4, 1.0, f64::NAN] {
        assert!(verdict::calibrate(&noul(), BackendKind::Systemone, &[], target, None).is_err());
    }
}
#[test]
fn overlap_gives_unsure() {
    assert_eq!(
        verdict::verdict(
            &noul(),
            &[0.5, 0.5],
            Bands::Noul {
                yes_at: 0.3,
                no_at: 0.7
            }
        ),
        "unsure"
    );
}
#[test]
fn choice_threshold() {
    let kind = choice(&["a", "b"]);
    let examples: Vec<_> = (0..20)
        .map(|_| example(0.9, "a"))
        .chain((0..10).map(|_| example(0.55, "b")))
        .collect();
    let (bands, report) =
        verdict::calibrate(&kind, BackendKind::Systemone, &examples, 0.95, None).unwrap();
    let Bands::Level { min_confidence } = bands else {
        panic!("level bands")
    };
    assert!(min_confidence > 0.1 && min_confidence < 0.9);
    assert_eq!(report.decided, 20);
    assert_eq!(report.correct, 20);
}
#[test]
fn question_hash_changes() {
    let question = domain::question::Question {
        id: "first".into(),
        instructions: "Greeting?".into(),
        kind: noul(),
    };
    let mut other = question.clone();
    other.id = "second".into();
    assert_eq!(
        verdict::question_hash(&question),
        verdict::question_hash(&other)
    );
    other.instructions = "Storage risk?".into();
    assert_ne!(
        verdict::question_hash(&question),
        verdict::question_hash(&other)
    );
    assert_eq!(verdict::short_hash("hello"), "2cf24dba5fb0a30e");
}
#[test]
fn calibration_id_changes_with_fingerprint() {
    assert_ne!(
        verdict::calibration_id("q", BackendKind::Systemone, "file@b1"),
        verdict::calibration_id("q", BackendKind::Systemone, "file@b2")
    );
}
#[test]
fn explore_draw_is_deterministic() {
    let first = verdict::explore_draw("question", "state one");
    assert_eq!(
        first.to_bits(),
        (f64::from(0x01d0_f38e_u32) / 4_294_967_296.0).to_bits()
    );
    assert!((0.0..1.0).contains(&first));
    let second = verdict::explore_draw("question", "state two");
    assert!((0.0..1.0).contains(&second));
    assert!((first - second).abs() > f64::EPSILON);
}
#[test]
fn calibration_key_separates_ad_hoc() {
    assert_eq!(verdict::calibration_key("abc", Some("s")), "abc");
    assert_ne!(verdict::calibration_key("abc", None), "abc");
}
#[test]
fn merge_keeps_previous_side_without_evidence() {
    let examples: Vec<_> = (0..25).map(|_| example(0.97, "yes")).collect();
    let previous = Bands::Noul {
        yes_at: 0.85,
        no_at: 0.15,
    };
    let (bands, report) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &examples,
        0.95,
        Some(Previous::Refit(previous)),
    )
    .unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };
    assert!((yes_at - 0.97).abs() < 1e-9);
    assert!((no_at - 0.15).abs() < 1e-9);
    assert_eq!(report.decided, 25);
}
#[test]
fn merge_falls_back_to_defaults() {
    let previous = Bands::Noul {
        yes_at: 1.01,
        no_at: -0.01,
    };
    let (bands, _) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &[],
        0.95,
        Some(Previous::Refit(previous)),
    )
    .unwrap();
    assert_eq!(bands, Bands::default_for(&noul(), BackendKind::Systemone));
}
#[test]
fn merge_crossing_returns_previous() {
    // The no side decides at 0.9, above the previous yes_at of 0.85. One wrong yes is too few to turn that side off.
    // Enough yes labels above 0.9 let the no side go there.
    let examples: Vec<_> = (0..24)
        .map(|_| example(0.5, "no"))
        .chain([example(0.9, "no")])
        .chain((0..10).map(|_| example(0.95, "yes")))
        .collect();
    let previous = Bands::Noul {
        yes_at: 0.85,
        no_at: 0.15,
    };
    let (bands, _) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &examples,
        0.95,
        Some(Previous::Refit(previous)),
    )
    .unwrap();
    assert_eq!(bands, previous);
}
#[test]
fn merge_level_keeps_previous() {
    let kind = choice(&["a", "b"]);
    let previous = Bands::Level {
        min_confidence: 0.7,
    };
    let (bands, _) = verdict::calibrate(
        &kind,
        BackendKind::Systemone,
        &[],
        0.95,
        Some(Previous::Refit(previous)),
    )
    .unwrap();
    assert_eq!(bands, previous);
}
#[test]
fn a_refit_turns_off_a_side_that_misses_the_target() {
    let previous = Bands::Noul {
        yes_at: 0.9,
        no_at: 0.1,
    };
    for (right, wrong, expected) in [
        (3, 7, 1.01),
        (0, 2, 1.01),
        (0, 1, 0.9),
        (1, 1, 0.9),
        (19, 1, 0.97),
        // 0.05^300 underflows to 0, which must not read as a miss.
        (300, 0, 0.97),
    ] {
        let examples: Vec<_> = (0..right)
            .map(|_| example(0.97, "yes"))
            .chain((0..wrong).map(|_| example(0.97, "no")))
            .collect();
        let (bands, report) = verdict::calibrate(
            &noul(),
            BackendKind::Systemone,
            &examples,
            0.95,
            Some(Previous::Refit(previous)),
        )
        .unwrap();
        let case = format!("{right} right, {wrong} wrong");
        assert_eq!(
            bands,
            Bands::Noul {
                yes_at: expected,
                no_at: 0.1
            },
            "{case}"
        );
        let off = expected > 1.0;
        let warning = format!(
            "yes side: {right} of {} clear answers right, below the 0.95 target; it now answers unsure",
            right + wrong
        );
        assert_eq!(report.warnings.contains(&warning), off, "{case}");
        let decided = if off { (0, 0) } else { (right, right + wrong) };
        assert_eq!((report.correct, report.decided), decided, "{case}");
    }
}
#[test]
fn one_wrong_answer_never_turns_a_side_off() {
    // Its probability is exactly 1 - target, and rounding put it below that at targets such as 0.97 and 0.99.
    let previous = Bands::default_for(&noul(), BackendKind::Systemone);
    for target in [0.5, 0.9, 0.97, 0.99] {
        let (bands, _) = verdict::calibrate(
            &noul(),
            BackendKind::Systemone,
            &[example(0.97, "no")],
            target,
            Some(Previous::Refit(previous)),
        )
        .unwrap();
        assert_eq!(bands, previous, "target {target}");
    }
}
#[test]
fn a_refit_turns_off_a_no_side_or_a_level_that_misses_the_target() {
    for (kind, probability, label, previous, expected) in [
        (
            noul(),
            0.03,
            "yes",
            Bands::Noul {
                yes_at: 0.85,
                no_at: 0.15,
            },
            Bands::Noul {
                yes_at: 0.85,
                no_at: -0.01,
            },
        ),
        (
            choice(&["a", "b"]),
            0.97,
            "b",
            Bands::Level {
                min_confidence: 0.6,
            },
            Bands::Level {
                min_confidence: 1.01,
            },
        ),
    ] {
        let examples = [example(probability, label), example(probability, label)];
        let (bands, report) = verdict::calibrate(
            &kind,
            BackendKind::Systemone,
            &examples,
            0.95,
            Some(Previous::Refit(previous)),
        )
        .unwrap();
        assert_eq!(bands, expected);
        assert_eq!(report.decided, 0);
    }
}
#[test]
fn a_later_refit_turns_a_side_on_again() {
    // 20 of 22 fits no cutoff, but it is not clearly below the target either.
    let examples: Vec<_> = (0..20)
        .map(|_| example(0.97, "yes"))
        .chain((0..2).map(|_| example(0.97, "no")))
        .collect();
    let off = Bands::Noul {
        yes_at: 1.01,
        no_at: 0.15,
    };
    let (bands, _) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &examples,
        0.95,
        Some(Previous::Refit(off)),
    )
    .unwrap();
    assert_eq!(bands, Bands::default_for(&noul(), BackendKind::Systemone));
}
#[test]
fn rerank_side_without_evidence_stays_undecided() {
    // 10 no labels let the yes side decide, and are too few to fit the no side.
    let examples: Vec<_> = (0..25)
        .map(|_| example(0.97, "yes"))
        .chain((0..10).map(|_| example(0.5, "no")))
        .collect();
    let previous = Bands::default_for(&noul(), BackendKind::Rerank);
    let (bands, _) = verdict::calibrate(
        &noul(),
        BackendKind::Rerank,
        &examples,
        0.95,
        Some(Previous::Refit(previous)),
    )
    .unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };
    assert!((yes_at - 0.97).abs() < 1e-9);
    // Falling back to the generic 0.15 would let raw topic scores answer `no` again.
    assert!(no_at < 0.0);
}
#[test]
fn minimum_side_is_exact_at_targets_0_9_and_0_8() {
    // 1 / (1 - target) is 10 and 5, but floating point made both one higher before the rounding fix.
    for (target, count) in [(0.9, 10), (0.8, 5)] {
        let examples: Vec<_> = (0..count).map(|_| example(0.97, "yes")).collect();
        let (bands, _) =
            verdict::calibrate(&noul(), BackendKind::Systemone, &examples, target, None).unwrap();
        let Bands::Noul { yes_at, .. } = bands else {
            panic!("noul bands")
        };
        assert!(
            (yes_at - 0.97).abs() < 1e-9,
            "target {target}: yes_at = {yes_at}"
        );
    }
}
#[test]
fn level_cutoff_ignores_wrong_examples() {
    // A cutoff at the wrong example's confidence adds a wrong answer and no correct one.
    let examples: Vec<_> = (0..100)
        .map(|_| example(0.9, "a"))
        .chain([example(0.75, "b")])
        .collect();
    let (bands, _) = verdict::calibrate(
        &choice(&["a", "b"]),
        BackendKind::Systemone,
        &examples,
        0.95,
        None,
    )
    .unwrap();
    let Bands::Level { min_confidence } = bands else {
        panic!("level bands")
    };
    assert!(
        (min_confidence - 0.8).abs() < 1e-9,
        "min_confidence = {min_confidence}"
    );
}
/// Cases of one `label`, with P(yes) evenly spread up to `to`.
fn spread(count: u32, from: f64, to: f64, label: &str) -> Vec<Example> {
    (1..=count)
        .map(|i| {
            example(
                (to - from).mul_add(f64::from(i) / f64::from(count), from),
                label,
            )
        })
        .collect()
}
/// The same cases for the question that asks the opposite, so the yes side gets what the no side had.
fn opposite(examples: &[Example]) -> Vec<Example> {
    examples
        .iter()
        .map(|case| {
            example(
                case.probs[1],
                if case.label == "yes" { "no" } else { "yes" },
            )
        })
        .collect()
}
fn fit(examples: &[Example], previous: Option<Previous>) -> (f64, f64, Vec<String>) {
    let (bands, report) =
        verdict::calibrate(&noul(), BackendKind::Systemone, examples, 0.95, previous).unwrap();
    let Bands::Noul { yes_at, no_at } = bands else {
        panic!("noul bands")
    };

    (yes_at, no_at, report.warnings)
}
#[test]
fn a_cutoff_stays_within_its_default_without_labels_of_the_other_answer() {
    let default = Bands::default_for(&noul(), BackendKind::Systemone);
    let examples = spread(25, 0.0, 0.8, "no");
    let warning = "no side: 0 of the 10 'yes' labels needed to go past the default cutoff";
    let (_, no_at, warnings) = fit(&examples, None);
    assert!(no_at <= 0.15, "manual no_at = {no_at}");
    assert!(warnings.contains(&warning.into()), "{warnings:?}");
    let (_, no_at, warnings) = fit(&examples, Some(Previous::Refit(default)));
    assert!((no_at - 0.15).abs() < 1e-9, "refit no_at = {no_at}");
    assert!(warnings.contains(&warning.into()), "{warnings:?}");

    let examples = opposite(&examples);
    let warning = "yes side: 0 of the 10 'no' labels needed to go past the default cutoff";
    let (yes_at, _, warnings) = fit(&examples, None);
    assert!(yes_at >= 0.85, "manual yes_at = {yes_at}");
    assert!(warnings.contains(&warning.into()), "{warnings:?}");
    let (yes_at, _, warnings) = fit(&examples, Some(Previous::Refit(default)));
    assert!((yes_at - 0.85).abs() < 1e-9, "refit yes_at = {yes_at}");
    assert!(warnings.contains(&warning.into()), "{warnings:?}");
}
#[test]
fn a_cutoff_does_not_swallow_the_rare_answer() {
    // 100 of 105 cases at or below 0.6 are `no`, so precision alone allows that cutoff. It skips 5 of the 6 yes cases.
    let mut examples = spread(100, 0.0, 0.6, "no");
    examples.extend([0.2, 0.3, 0.35, 0.4, 0.5, 0.7].map(|yes| example(yes, "yes")));
    let (_, no_at, warnings) = fit(&examples, None);
    assert!((0.0..=0.15).contains(&no_at), "no_at = {no_at}");
    let warning = "no side: 5 of 6 'yes' labels would be lost at 0.60, so the cutoff is stricter";
    assert!(warnings.contains(&warning.into()), "{warnings:?}");

    let (yes_at, _, warnings) = fit(&opposite(&examples), None);
    assert!((0.85..=1.0).contains(&yes_at), "yes_at = {yes_at}");
    let warning = "yes side: 5 of 6 'no' labels would be lost at 0.40, so the cutoff is stricter";
    assert!(warnings.contains(&warning.into()), "{warnings:?}");
}
#[test]
fn a_cutoff_past_its_default_loses_at_most_a_tenth_of_the_other_answer() {
    // 0.6 loses 2 of 10 yes cases, so the fit takes the highest no case below 0.5, which loses 1 of 10.
    let mut examples = spread(100, 0.0, 0.6, "no");
    examples.extend([0.3, 0.5].map(|yes| example(yes, "yes")));
    examples.extend((0..8).map(|_| example(0.9, "yes")));
    let (_, no_at, _) = fit(&examples, None);
    assert!((no_at - 0.498).abs() < 1e-9, "no_at = {no_at}");

    // With one yes label less, a cutoff from 0.3 loses more than a tenth of them. Below it, 9 labels are too few.
    examples.pop();
    let (_, no_at, _) = fit(&examples, None);
    assert!(no_at <= 0.15, "no_at = {no_at}");
}
#[test]
fn enough_labels_of_the_other_answer_still_move_a_cutoff_past_its_default() {
    let mut examples = spread(38, 0.0, 0.79, "no");
    examples.push(example(0.6, "yes"));
    examples.extend((0..11).map(|_| example(0.9, "yes")));
    let (_, no_at, _) = fit(&examples, None);
    assert!((no_at - 0.79).abs() < 1e-9, "no_at = {no_at}");
    let (yes_at, _, _) = fit(&opposite(&examples), None);
    assert!((yes_at - 0.21).abs() < 1e-9, "yes_at = {yes_at}");
}
#[test]
fn a_rare_option_limits_the_confidence_cutoff() {
    // 40 right answers at confidence 0.5. `c` never has a label, and that does not block the cutoff.
    let kind = choice(&["a", "b", "c"]);
    let case = |probs: [f64; 3], label: &str| Example {
        probs: probs.to_vec(),
        label: label.into(),
    };
    let weak_a = [2.0 / 3.0, 1.0 / 6.0, 1.0 / 6.0];
    for (right, wrong, expected, warning) in [
        (0, 0, 0.5, None),
        (
            3,
            0,
            0.6,
            Some("question: 3 of the 10 'b' labels needed to go past the default cutoff"),
        ),
        (10, 0, 0.5, None),
        (9, 1, 0.5, None),
        (
            8,
            2,
            0.6,
            Some("question: 2 of 10 'b' labels would be lost at 0.50, so the cutoff is stricter"),
        ),
    ] {
        let examples: Vec<_> = (0..40)
            .map(|_| case(weak_a, "a"))
            .chain((0..right).map(|_| case([0.05, 0.9, 0.05], "b")))
            .chain((0..wrong).map(|_| case(weak_a, "b")))
            .collect();
        let previous = Previous::Refit(Bands::default_for(&kind, BackendKind::Systemone));
        let (bands, report) = verdict::calibrate(
            &kind,
            BackendKind::Systemone,
            &examples,
            0.95,
            Some(previous),
        )
        .unwrap();
        let Bands::Level { min_confidence } = bands else {
            panic!("level bands")
        };
        let case = format!("{right} right, {wrong} wrong: {:?}", report.warnings);
        assert!(
            (min_confidence - expected).abs() < 1e-9,
            "{min_confidence}, {case}"
        );
        assert!(
            warning.is_none_or(|warning| report.warnings.contains(&warning.into())),
            "{case}"
        );
    }
}
#[test]
fn a_check_does_not_report_the_limits_of_a_fit_it_discards() {
    let previous = Bands::Noul {
        yes_at: 0.85,
        no_at: 0.79,
    };
    let mut examples: Vec<_> = (0..25).map(|_| example(0.7, "no")).collect();
    examples.push(example(0.3, "yes"));
    let (bands, report) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &examples,
        0.95,
        Some(Previous::Check(previous)),
    )
    .unwrap();
    assert_eq!(bands, previous);
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
}
#[test]
fn a_refit_drops_a_previous_cutoff_past_its_default_that_the_labels_do_not_allow() {
    // 5 cases of one label fit no cutoff, so without the limit each previous cutoff stays.
    let noul_case = |yes_at, no_at| (noul(), Bands::Noul { yes_at, no_at });
    let level_case = |min_confidence| (choice(&["a", "b"]), Bands::Level { min_confidence });
    let cases = |label: &str, other: &str, others: usize| -> Vec<_> {
        let yes = |label: &str| {
            if ["yes", "a"].contains(&label) {
                0.95
            } else {
                0.05
            }
        };
        (0..5)
            .map(|_| example(yes(label), label))
            .chain((0..others).map(|_| example(yes(other), other)))
            .collect()
    };
    for ((kind, previous), backend, examples, (_, expected)) in [
        (
            noul_case(0.85, 0.5),
            BackendKind::Systemone,
            cases("no", "yes", 9),
            noul_case(0.85, 0.15),
        ),
        (
            noul_case(0.85, 0.5),
            BackendKind::Systemone,
            cases("no", "yes", 10),
            noul_case(0.85, 0.5),
        ),
        (
            noul_case(0.5, 0.15),
            BackendKind::Systemone,
            cases("yes", "no", 9),
            noul_case(0.85, 0.15),
        ),
        (
            noul_case(0.5, 0.15),
            BackendKind::Systemone,
            cases("yes", "no", 10),
            noul_case(0.5, 0.15),
        ),
        // A stricter cutoff needs no labels of the other answer.
        (
            noul_case(0.9, 0.1),
            BackendKind::Systemone,
            cases("no", "yes", 0),
            noul_case(0.9, 0.1),
        ),
        // The no side fits at 0.9 and crosses the yes side, so the previous cutoffs stay, within the limit.
        (
            noul_case(0.5, 0.1),
            BackendKind::Systemone,
            cases("no", "yes", 10)
                .into_iter()
                .chain((0..20).map(|_| example(0.5, "no")))
                .chain([example(0.9, "no")])
                .collect(),
            noul_case(0.85, 0.1),
        ),
        // A reranker never decides by default, so there every cutoff that decides has the limit.
        (
            noul_case(0.9, 0.1),
            BackendKind::Rerank,
            cases("no", "yes", 0),
            noul_case(1.01, -0.01),
        ),
        (
            level_case(0.3),
            BackendKind::Systemone,
            cases("a", "b", 9),
            level_case(0.6),
        ),
        (
            level_case(0.3),
            BackendKind::Systemone,
            cases("a", "b", 0),
            level_case(0.6),
        ),
    ] {
        let (bands, report) = verdict::calibrate(
            &kind,
            backend,
            &examples,
            0.95,
            Some(Previous::Refit(previous)),
        )
        .unwrap();
        let case = format!(
            "{backend:?} {previous:?}, {} cases: {:?}",
            examples.len(),
            report.warnings
        );
        assert_eq!(bands, expected, "{case}");
        assert_eq!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("' labels ")),
            bands != previous,
            "{case}"
        );
    }
}
#[test]
fn the_report_counts_lost_answers_per_label() {
    // 1 no case gets `yes`. An unsure case is not lost.
    let mut examples: Vec<_> = (0..24).map(|_| example(0.97, "yes")).collect();
    examples.extend([example(0.97, "no"), example(0.5, "yes")]);
    let previous = Previous::Refit(Bands::default_for(&noul(), BackendKind::Systemone));
    let (_, report) = verdict::calibrate(
        &noul(),
        BackendKind::Systemone,
        &examples,
        0.95,
        Some(previous),
    )
    .unwrap();
    let mut report = serde_json::to_value(report).unwrap();
    assert_eq!(report["lost"], serde_json::json!({"no": 1}));

    // Reports from before this field still load.
    report.as_object_mut().unwrap().remove("lost");
    assert!(serde_json::from_value::<verdict::Report>(report).is_ok());
}

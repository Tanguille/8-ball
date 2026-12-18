use serde_json::json;

use domain::verdict;

use common::{indices, label_under_old_model, requests};

#[path = "utils/common.rs"]
mod common;

struct App {
    service: std::sync::Arc<service::Service>,
    store: store::Store,
    mock: wiremock::MockServer,
    directory: tempfile::TempDir,
}

/// `common::systemone` as endpoint `d3`.
async fn fixture(learning: &str) -> App {
    let (service, store, mock, directory) = common::d3(&format!(
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\n[specs.bucket]\ntype='choice'\ninstructions='Bucket?'\ncriteria={{a='',b=''}}\n[learning]\n{learning}"
    ))
    .await;

    App {
        service,
        store,
        mock,
        directory,
    }
}

async fn spec(app: &App, state: &str) -> service::Decision {
    common::ask(&app.service, json!({"spec":"greeting","state":state})).await
}

/// The stored `greeting` fit on `d3`.
async fn fit(app: &App) -> Option<(verdict::Bands, verdict::Report)> {
    common::greeting_fit(
        &app.store,
        domain::config::BackendKind::Systemone,
        &app.mock.uri(),
    )
    .await
}

#[tokio::test]
async fn ask_reports_worked_and_unsure_decisions() {
    let app = fixture("explore = 0.0").await;
    let yes = spec(&app, "yes-1").await;
    let maybe = spec(&app, "maybe-1").await;
    let no = spec(&app, "no-1").await;
    let bucket = common::ask(&app.service, json!({"spec":"bucket","state":"yes-1"})).await;
    assert_eq!(
        [&yes, &maybe, &no, &bucket].map(|decision| decision.verdict.as_str()),
        ["yes", "unsure", "no", "a"]
    );
    assert!(yes.report && maybe.report);
    assert!(!no.report && !bucket.report);
    assert!(!no.explored && !yes.remembered);
    let adhoc = common::ask(
        &app.service,
        json!({"state":"maybe-1","questions":[{"id":"q","type":"noul","instructions":"Urgent?"}]}),
    )
    .await;
    assert!(adhoc.report, "a fresh ad-hoc question stores its text");

    let app = fixture("report = false").await;
    for state in ["yes-1", "maybe-1", "no-1"] {
        let decision = spec(&app, state).await;
        assert!(!decision.report && !decision.explored, "{state}");
    }
    let bucket = common::ask(&app.service, json!({"spec":"bucket","state":"yes-1"})).await;
    assert!(!bucket.report);
}

#[tokio::test]
async fn triage_reports_kept_and_unsure_but_never_rejected() {
    let app = fixture("explore = 0.0").await;
    let response = common::triage(
        &app.service,
        json!({"spec":"greeting","keep":"no","items":["no-1","no-2","yes-1","maybe-1"]}),
    )
    .await;
    assert_eq!(indices(&response.kept), [0, 1]);
    assert_eq!(indices(&response.rejected), [2]);
    assert_eq!(indices(&response.unsure), [3]);
    assert!(response.kept.iter().all(|item| item.decision.report));
    assert!(!response.rejected[0].decision.report);
    assert!(response.unsure[0].decision.report);
}

#[tokio::test]
async fn remembered_label_answers_without_the_model() {
    let app = fixture("").await;
    let labelled = label_under_old_model(&app.store, "maybe-1", "yes").await;
    let decision = spec(&app, "maybe-1").await;
    assert_eq!(decision.verdict, "yes");
    assert_eq!(decision.id, labelled);
    assert!(decision.remembered && decision.cached);
    assert!(!decision.report && !decision.explored);
    assert!(requests(&app.mock).await.is_empty());
}

#[tokio::test]
async fn exploration_returns_skipped_answers_as_unsure() {
    let app = fixture("explore = 1.0").await;
    for _ in 0..2 {
        let decision = spec(&app, "no-1").await;
        assert_eq!(decision.verdict, "unsure");
        assert!(decision.explored && decision.report);
    }
    let yes = spec(&app, "yes-1").await;
    assert_eq!(yes.verdict, "yes");
    assert!(!yes.explored);
    let response = common::triage(
        &app.service,
        json!({"spec":"greeting","keep":"yes","items":["no-1","no-2","yes-1"]}),
    )
    .await;
    assert_eq!(indices(&response.unsure), [0, 1]);
    assert_eq!(indices(&response.kept), [2]);
    assert!(response.rejected.is_empty());
    assert!(response.unsure.iter().all(|item| item.decision.explored));

    let app = fixture("explore = 1.0\nreport = false").await;
    let decision = spec(&app, "no-1").await;
    assert_eq!(decision.verdict, "no");
    assert!(!decision.explored && !decision.report);
}

#[tokio::test]
async fn learn_false_returns_the_model_alone() {
    let app = fixture("explore = 1.0").await;
    label_under_old_model(&app.store, "maybe-1", "yes").await;
    let maybe = common::ask(
        &app.service,
        json!({"spec":"greeting","state":"maybe-1","learn":false}),
    )
    .await;
    assert_eq!(maybe.verdict, "unsure");
    assert!(!maybe.remembered && !maybe.explored && !maybe.report);
    let no = common::ask(
        &app.service,
        json!({"spec":"greeting","state":"no-1","learn":false}),
    )
    .await;
    assert_eq!(no.verdict, "no");
    assert!(!no.explored && !no.report);
    // Over REST, as `8ball evaluate` sends it.
    let url = common::serve(app.service.clone(), None).await;
    let response: service::TriageResponse = reqwest::Client::new()
        .post(format!("{url}/v1/triage"))
        .json(&json!({"spec":"greeting","items":["no-1","maybe-1"],"learn":false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(indices(&response.rejected), [0]);
    assert_eq!(indices(&response.unsure), [1]);
    assert!(!response.unsure[0].decision.remembered);
    assert!(!response.unsure[0].decision.report);
}

#[tokio::test]
async fn labels_refit_once_recalibrate_after_is_reached() {
    let app = fixture("recalibrate_after = 25").await;
    for i in 1..=24 {
        let id = spec(&app, &format!("yes-{i}")).await.id;
        app.service.label(id, "yes".into()).await.unwrap();
    }
    assert!(fit(&app).await.is_none());
    assert!(!spec(&app, "maybe-1").await.calibrated);

    let id = spec(&app, "yes-25").await.id;
    let before = requests(&app.mock).await.len();
    app.service.label(id, "yes".into()).await.unwrap();
    assert_eq!(
        requests(&app.mock).await.len(),
        before,
        "a refit uses cached answers only"
    );
    let (bands, report) = fit(&app).await.unwrap();
    assert_eq!(
        bands,
        verdict::Bands::Noul {
            yes_at: 0.97,
            no_at: 0.15
        }
    );
    assert_eq!(report.examples, 25);
    assert!(spec(&app, "maybe-2").await.calibrated);
}

#[tokio::test]
async fn labels_that_contradict_clear_answers_turn_the_side_off_at_once() {
    let app = fixture("explore = 0.0").await;
    for state in ["yes-1", "yes-2"] {
        assert!(
            fit(&app).await.is_none(),
            "one wrong answer is too few to turn the side off"
        );
        let decision = spec(&app, state).await;
        assert_eq!(decision.verdict, "yes");
        app.service.label(decision.id, "no".into()).await.unwrap();
    }
    let (bands, report) = fit(&app).await.unwrap();
    assert_eq!(
        bands,
        verdict::Bands::Noul {
            yes_at: 1.01,
            no_at: 0.15
        }
    );
    assert_eq!(report.examples, 2);
    assert_eq!(spec(&app, "yes-3").await.verdict, "unsure");
    assert_eq!(spec(&app, "no-1").await.verdict, "no");
}

#[tokio::test]
async fn an_early_refit_only_turns_a_side_off() {
    let app = fixture("explore = 0.0").await;
    for i in 1..=20 {
        let id = spec(&app, &format!("yes-{i}")).await.id;
        app.store.set_label(id, "yes").await.unwrap();
    }
    // Without "no" examples, this turns the no side off. The next regular refit puts it back on its default.
    app.service
        .calibrate("greeting", None, false)
        .await
        .unwrap();
    let before = verdict::Bands::Noul {
        yes_at: 0.97,
        no_at: -0.01,
    };
    // 20 of 23 right can still meet the target by chance, 20 of 24 cannot.
    for i in 21..=24 {
        assert_eq!(fit(&app).await.unwrap().0, before, "before yes-{i}");
        let id = spec(&app, &format!("yes-{i}")).await.id;
        app.service.label(id, "no".into()).await.unwrap();
    }
    assert_eq!(
        fit(&app).await.unwrap().0,
        verdict::Bands::Noul {
            yes_at: 1.01,
            no_at: -0.01
        }
    );
}

#[tokio::test]
async fn an_early_refit_tests_the_cutoff_in_use() {
    // The wrong answers collect just above the cutoff in use, so a fit would pass at 0.95. But that cutoff has to wait
    // for a regular refit, and the one in use misses the target.
    let app = fixture("explore = 0.0").await;
    let calibration_id = verdict::calibration_id(
        &verdict::question_hash(&common::greeting()),
        domain::config::BackendKind::Systemone,
        &app.mock.uri(),
    );
    let rows = std::iter::once(0.86)
        .chain([0.95; 39])
        .chain([0.88; 6])
        .enumerate()
        .map(|(i, yes)| common::greeting_row(&calibration_id, &format!("state-{i}"), yes))
        .collect();
    let ids = app.store.insert_many(rows).await.unwrap();
    for &id in &ids[..40] {
        app.store.set_label(id, "yes").await.unwrap();
    }
    app.service
        .calibrate("greeting", None, false)
        .await
        .unwrap();
    for &id in &ids[40..] {
        assert_eq!(
            fit(&app).await.unwrap().0,
            verdict::Bands::Noul {
                yes_at: 0.86,
                no_at: -0.01
            },
            "before decision {id}"
        );
        app.service.label(id, "no".into()).await.unwrap();
    }
    let (bands, report) = fit(&app).await.unwrap();
    assert_eq!(
        bands,
        verdict::Bands::Noul {
            yes_at: 1.01,
            no_at: -0.01
        }
    );
    assert_eq!(report.examples, 46);
}

#[tokio::test]
async fn a_corrected_label_turns_the_side_on_again() {
    let app = fixture("explore = 0.0").await;
    let ids = [spec(&app, "yes-1").await.id, spec(&app, "yes-2").await.id];
    for (label, yes_at) in [("no", 1.01), ("yes", 0.85)] {
        for id in ids {
            app.service.label(id, label.into()).await.unwrap();
        }
        assert_eq!(
            fit(&app).await.unwrap().0,
            verdict::Bands::Noul {
                yes_at,
                no_at: 0.15
            },
            "labels {label}"
        );
    }
}

#[tokio::test]
async fn ad_hoc_labels_turn_a_spec_side_off_and_on_again() {
    let app = fixture("explore = 0.0").await;
    let mut ids = Vec::new();
    for state in ["yes-1", "yes-2"] {
        let request = json!({"state":state,"questions":[common::greeting()]});
        ids.push(common::ask(&app.service, request).await.id);
    }
    for (label, yes_at) in [("no", 1.01), ("yes", 0.85)] {
        for &id in &ids {
            app.service.label(id, label.into()).await.unwrap();
        }
        assert_eq!(
            fit(&app).await.map(|(bands, _)| bands),
            Some(verdict::Bands::Noul {
                yes_at,
                no_at: 0.15
            }),
            "labels {label}"
        );
    }
}

#[tokio::test]
async fn a_contradiction_waits_for_a_running_refit() {
    let app = fixture("explore = 0.0").await;
    // The 20th `bucket` label refits 20 states, which is still running when the second contradiction comes in.
    let mut bucket = 0;
    for i in 1..=20 {
        let request = json!({"spec":"bucket","state":format!("yes-{i}")});
        bucket = common::ask(&app.service, request).await.id;
        if i < 20 {
            app.store.set_label(bucket, "a").await.unwrap();
        }
    }
    let ids = [spec(&app, "yes-1").await.id, spec(&app, "yes-2").await.id];
    app.service.label(ids[0], "no".into()).await.unwrap();
    let (refit, contradiction) = tokio::join!(
        app.service.label(bucket, "a".into()),
        app.service.label(ids[1], "no".into())
    );
    refit.unwrap();
    contradiction.unwrap();
    assert_eq!(
        fit(&app).await.map(|(bands, _)| bands),
        Some(verdict::Bands::Noul {
            yes_at: 1.01,
            no_at: 0.15
        })
    );
}

#[tokio::test]
async fn a_refit_keeps_the_precision_target_of_the_last_calibration() {
    let app = fixture("recalibrate_after = 20").await;
    // Labels set straight in the store skip the refit, so the 20th label refits after the manual calibration.
    for i in 1..=19 {
        let id = spec(&app, &format!("yes-{i}")).await.id;
        app.store.set_label(id, "yes").await.unwrap();
    }
    app.service
        .calibrate("greeting", Some(0.99), false)
        .await
        .unwrap();
    let id = spec(&app, "yes-20").await.id;
    app.service.label(id, "yes".into()).await.unwrap();
    let (_, report) = fit(&app).await.unwrap();
    assert_eq!(report.examples, 20);
    assert!((report.target - 0.99).abs() < f64::EPSILON, "{report:?}");
}

#[tokio::test]
async fn calibrate_reasks_the_model_instead_of_remembering() {
    let app = fixture("").await;
    label_under_old_model(&app.store, "yes-old", "yes").await;
    app.service.calibrate("greeting", None, true).await.unwrap();
    let asked = requests(&app.mock).await;
    assert!(asked.iter().any(|body| body["state"] == "yes-old"));
}

#[tokio::test]
async fn a_bad_precision_asks_no_model() {
    let app = fixture("").await;
    label_under_old_model(&app.store, "yes-old", "yes").await;
    let error = app.service.calibrate("greeting", Some(2.0), true).await;
    assert!(matches!(error, Err(service::ServiceError::BadRequest(_))));
    assert!(requests(&app.mock).await.is_empty());
}

#[tokio::test]
async fn ad_hoc_questions_learn_by_their_stored_text() {
    let urgent = json!({"id":"q","type":"noul","instructions":"Urgent?"});
    let app = fixture("").await;
    let id = common::ask(
        &app.service,
        json!({"state":"maybe-1","questions":[urgent]}),
    )
    .await
    .id;
    assert_eq!(
        app.service.label(id, "true".into()).await.unwrap().label,
        "yes"
    );
    let questions = app
        .service
        .questions(service::QuestionsRequest::default())
        .await
        .unwrap()
        .questions;
    assert!(questions[0].spec.is_none() && questions[0].labelable);

    let app = fixture("ad_hoc = false").await;
    let id = common::ask(
        &app.service,
        json!({"state":"maybe-1","questions":[urgent]}),
    )
    .await
    .id;
    let error = app.service.label(id, "yes".into()).await.unwrap_err();
    assert!(error.to_string().contains("ad-hoc question"), "{error}");

    let app = fixture("").await;
    let id = common::ask(
        &app.service,
        json!({"state":"maybe-1","questions":[urgent]}),
    )
    .await
    .id;
    let mut connection = common::connection(&app.directory).await;
    sqlx::query("DELETE FROM questions")
        .execute(&mut connection)
        .await
        .unwrap();
    let error = app.service.label(id, "yes".into()).await.unwrap_err();
    assert!(
        error.to_string().contains("question text unknown"),
        "{error}"
    );
}

#[tokio::test]
async fn triage_lists_duplicates_under_their_first_decision() {
    let app = fixture("explore = 0.0").await;
    let response = common::triage(
        &app.service,
        json!({"spec":"greeting","items":["yes-1","no-1","yes-1","maybe-1","no-1"]}),
    )
    .await;
    assert_eq!(indices(&response.kept), [0, 2]);
    assert_eq!(indices(&response.rejected), [1, 4]);
    assert_eq!(response.rejected[0].decision.verdict, "no");
    assert_eq!(indices(&response.unsure), [3]);
    assert!(response.prefiltered.is_empty());
    assert_eq!(response.dropped, 2);
    assert_eq!(response.kept[0].decision.id, response.kept[1].decision.id);
    assert_eq!(requests(&app.mock).await.len(), 3);
}

#[tokio::test]
async fn a_score_keep_is_a_minimum_level() {
    let app = fixture("explore = 0.0").await;
    let question =
        json!({"id":"q","type":"score","instructions":"Urgent?","criteria":["low","mid","high"]});
    for (keep, kept, rejected) in [
        ("0", vec![0, 1, 2], vec![]),
        ("1", vec![1, 2], vec![0]),
        ("2", vec![2], vec![0, 1]),
    ] {
        let response = common::triage(
            &app.service,
            json!({"question":question,"keep":keep,"items":["level-0","level-1","level-2"]}),
        )
        .await;
        assert_eq!(indices(&response.kept), kept, "keep {keep}");
        assert_eq!(indices(&response.rejected), rejected, "keep {keep}");
    }
}

#[tokio::test]
async fn a_refit_that_keeps_the_bands_stores_its_report() {
    let app = fixture("recalibrate_after = 20").await;
    // Labels set straight in the store skip the refit, as a failed probe would. The 22nd, through the service, runs the
    // refit missed at 20; the 40th runs the next one, which gives the same bands.
    for i in 1..=40 {
        let id = spec(&app, &format!("yes-{i}")).await.id;
        if i == 22 || i == 40 {
            app.service.label(id, "yes".into()).await.unwrap();
            assert_eq!(fit(&app).await.unwrap().1.examples, i);
        } else {
            app.store.set_label(id, "yes").await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_spec_refit_does_not_hold_back_its_ad_hoc_twin() {
    // The ad-hoc question has the spec's text, so the same calibration id, but its own calibration and label count.
    let app = fixture("recalibrate_after = 20").await;
    let twin = json!({"id":"q","type":"noul","instructions":"Greeting?"});
    for i in 1..=20 {
        let id = spec(&app, &format!("yes-{i}")).await.id;
        app.service.label(id, "yes".into()).await.unwrap();
    }
    for i in 1..=20 {
        let request = json!({"state":format!("yes-twin-{i}"),"questions":[twin]});
        let id = common::ask(&app.service, request).await.id;
        app.service.label(id, "yes".into()).await.unwrap();
    }
    let calibration_id = verdict::calibration_id(
        &verdict::question_hash(&common::greeting()),
        domain::config::BackendKind::Systemone,
        &app.mock.uri(),
    );
    assert!(fit(&app).await.is_some());
    assert!(
        app.store
            .calibration(&calibration_id, None)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_spec_learns_from_the_labels_of_its_ad_hoc_twin() {
    let (service, store, mock, _directory) = common::d3("[learning]\nexplore=0.0").await;
    let twin = json!({"id":"q","type":"noul","instructions":"Greeting?"});
    for i in 1..=20 {
        let request = json!({"state":format!("yes-{i}"),"questions":[twin]});
        let id = common::ask(&service, request).await.id;
        service.label(id, "yes".into()).await.unwrap();
    }
    let asked = requests(&mock).await.len();

    // Save the question as a spec, over the same store.
    let config = common::config(
        &mock.uri(),
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\n[learning]\nexplore=0.0",
    );
    let service = service::Service::new(toml::from_str(&config).unwrap(), store);
    let response = service.calibrate("greeting", None, false).await.unwrap();
    assert_eq!(response.report.examples, 20);
    let decision = common::ask(&service, json!({"spec":"greeting","state":"yes-1"})).await;
    assert!(decision.remembered && decision.calibrated);
    assert_eq!(
        requests(&mock).await.len(),
        asked,
        "the ad-hoc answers serve the spec's fit"
    );
}

#[tokio::test]
async fn a_label_that_a_spec_reuses_from_its_ad_hoc_twin_can_be_corrected() {
    let (service, store, mock, _directory) = common::d3("[learning]\nexplore=0.0").await;
    let request = json!({"state":"yes-1","questions":[common::greeting()]});
    let id = common::ask(&service, request).await.id;
    service.label(id, "no".into()).await.unwrap();

    // Save the question as a spec, over the same store.
    let config = common::config(
        &mock.uri(),
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\n[learning]\nad_hoc=false",
    );
    let service = service::Service::new(toml::from_str(&config).unwrap(), store);
    let request = json!({"spec":"greeting","state":"yes-1"});
    let decision = common::ask(&service, request.clone()).await;
    assert!(decision.remembered);
    assert_eq!((decision.id, decision.verdict.as_str()), (id, "no"));
    let questions = service
        .questions(service::QuestionsRequest::default())
        .await
        .unwrap()
        .questions;
    assert!(questions[0].spec.is_none() && questions[0].labelable);
    service.label(decision.id, "yes".into()).await.unwrap();
    assert_eq!(common::ask(&service, request).await.verdict, "yes");
}

#[tokio::test]
async fn questions_shows_the_calibration_of_an_ad_hoc_question() {
    let (service, store, _mock, _directory) = common::d3(
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\n[learning]\nexplore=0.0",
    )
    .await;
    let urgent = json!({"id":"q","type":"noul","instructions":"Urgent?"});
    for i in 1..=20 {
        let request = json!({"state":format!("yes-{i}"),"questions":[urgent]});
        let id = common::ask(&service, request).await.id;
        service.label(id, "yes".into()).await.unwrap();
    }
    common::ask(&service, json!({"spec":"greeting","state":"yes-1"})).await;

    // The list needs only the database, so it also works while the endpoint is down.
    let config = toml::from_str(&common::config("http://127.0.0.1:1", "")).unwrap();
    let questions = service::Service::new(config, store)
        .questions(service::QuestionsRequest::default())
        .await
        .unwrap()
        .questions;
    let [adhoc, spec] =
        [&questions[0], &questions[1]].map(|row| serde_json::to_value(row).unwrap());
    assert!(adhoc["spec"].is_null(), "{adhoc}");
    let calibrations = adhoc["calibrations"].as_array().unwrap();
    assert_eq!(calibrations.len(), 1);
    assert_eq!(calibrations[0]["endpoint"], "d3");
    assert_eq!(
        calibrations[0]["bands"],
        json!({"yes_at":0.97,"no_at":0.15})
    );
    assert_eq!(calibrations[0]["report"]["examples"], 20);
    assert_eq!(spec["spec"], "greeting");
    assert!(spec.get("calibrations").is_none(), "{spec}");
}

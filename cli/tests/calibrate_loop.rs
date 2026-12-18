use serde_json::{Value, json};
use tokio::process::Command;
use wiremock::MockServer;

use domain::config::Config;
use service::Service;

use common::requests;

#[path = "../../service/tests/utils/common.rs"]
mod common;

struct App {
    service: std::sync::Arc<Service>,
    model: MockServer,
    _directory: tempfile::TempDir,
    url: String,
    config: Config,
    store: store::Store,
}
async fn app() -> App {
    let model = common::systemone().await;
    let config: Config = toml::from_str(&common::config(
        &model.uri(),
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\n[specs.team]\ntype='choice'\ninstructions='Team?'\ncriteria={a='',b=''}\n[specs.urgency]\ntype='score'\ninstructions='Urgent?'\ncriteria=['low','high']\n[learning]\nrecalibrate_after=0\nad_hoc=false\nexplore=0.0",
    ))
    .unwrap();
    let (service, store, directory) = common::service(config.clone()).await;
    let url = common::serve(service.clone(), None).await;

    App {
        service,
        model,
        _directory: directory,
        url,
        config,
        store,
    }
}
async fn post(app: &App, path: &str, body: Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{}{path}", app.url))
        .json(&body)
        .send()
        .await
        .unwrap()
}
async fn ask(service: &Service, spec: &str, state: &str) -> service::Decision {
    service
        .ask(serde_json::from_value(json!({"spec":spec,"state":state})).unwrap())
        .await
        .unwrap()
        .results
        .remove(0)
}
#[tokio::test]
async fn full_ask_label_calibrate_loop_reuses_cache_and_invalidates_edits() {
    let app = app().await;
    for number in 0..50 {
        let yes = number < 25;
        let state = if yes {
            format!("hello message {number}")
        } else {
            format!("no-{number}")
        };
        let decision = ask(&app.service, "greeting", &state).await;
        assert_eq!(
            post(
                &app,
                "/v1/label",
                json!({"id":decision.id,"value":if yes {"yes"} else {"no"}})
            )
            .await
            .status(),
            200
        );
    }
    let before = requests(&app.model).await.len();
    let result = post(
        &app,
        "/v1/calibrate",
        json!({"spec":"greeting","precision":0.95,"dry_run":true}),
    )
    .await;
    assert_eq!(result.status(), 200);
    let dry: Value = result.json().await.unwrap();
    assert_eq!(dry["stored"], false);
    assert!(
        !ask(&app.service, "greeting", "hello dry run")
            .await
            .calibrated
    );
    let before_stored = requests(&app.model).await.len();
    assert_eq!(before_stored, before + 1);
    let result = post(
        &app,
        "/v1/calibrate",
        json!({"spec":"greeting","precision":0.95,"dry_run":false}),
    )
    .await;
    assert_eq!(result.status(), 200);
    let result: Value = result.json().await.unwrap();
    assert_eq!(result["stored"], true);
    assert!(result["report"]["coverage"].as_f64().unwrap() > 0.9);
    assert_eq!(requests(&app.model).await.len(), before_stored);
    assert!(
        ask(&app.service, "greeting", "hello new state")
            .await
            .calibrated
    );
    let mut config = app.config.clone();
    config.specs["greeting"].instructions.push_str(" clearly");
    let changed = Service::new(config, app.store.clone());
    assert!(
        !ask(&changed, "greeting", "hello new state")
            .await
            .calibrated
    );
    assert_eq!(
        changed
            .calibrate("greeting", Some(0.95), false)
            .await
            .unwrap()
            .report
            .examples,
        0
    );
}
#[tokio::test]
async fn label_validation_rejects_unknown_old_and_invalid_values() {
    let app = app().await;
    assert!(
        app.service
            .label(99_999, "yes".into())
            .await
            .unwrap_err()
            .to_string()
            .contains("no decision")
    );
    for (spec, good, bad) in [
        ("greeting", "true", "maybe"),
        ("team", "a", "c"),
        ("urgency", "1", "2"),
    ] {
        let id = ask(&app.service, spec, "hello label").await.id;
        let result = app.service.label(id, good.into()).await.unwrap();
        assert_eq!(result.label, if spec == "greeting" { "yes" } else { good });
        assert!(app.service.label(id, bad.into()).await.is_err());
    }
    let id = ask(&app.service, "greeting", "hello old").await.id;
    let mut config = app.config.clone();
    config.specs["greeting"].instructions.push_str(" now");
    let changed = Service::new(config, app.store.clone());
    assert!(
        changed
            .label(id, "yes".into())
            .await
            .unwrap_err()
            .to_string()
            .contains("older version")
    );
}
#[tokio::test]
async fn conflicting_labels_are_excluded() {
    let app = app().await;
    let state = "hello conflict";
    let id = ask(&app.service, "greeting", state).await.id;
    app.service.label(id, "yes".into()).await.unwrap();
    common::label_under_old_model(&app.store, state, "no").await;
    let result = app
        .service
        .calibrate("greeting", Some(0.95), true)
        .await
        .unwrap();
    assert_eq!(result.report.examples, 0);
    assert!(
        result
            .report
            .warnings
            .iter()
            .any(|warning| warning.starts_with("conflicting labels for decision ids"))
    );
}

/// Runs `8ball` with `args`, checks that it succeeded, and returns its JSON output.
async fn cli(args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
        .args(args)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    serde_json::from_slice(&output.stdout).unwrap()
}
#[tokio::test]
async fn cli_supports_spec_labels_review_and_calibration() {
    let app = app().await;
    let url = app.url.as_str();
    let result = cli(&[
        "ask",
        "--spec",
        "greeting",
        "--state",
        "hello cli",
        "--url",
        url,
    ])
    .await;
    let id = result["results"][0]["id"].as_i64().unwrap().to_string();
    cli(&["label", &id, "yes", "--url", url]).await;
    // The only decision is labelled now, so --unlabelled lists none.
    let unlabelled = cli(&[
        "decisions",
        "--spec",
        "greeting",
        "--unlabelled",
        "--url",
        url,
    ])
    .await;
    assert_eq!(unlabelled["decisions"], json!([]));
    let questions = cli(&["questions", "--url", url]).await;
    assert_eq!(questions["questions"].as_array().unwrap().len(), 1);
    assert_eq!(questions["questions"][0]["spec"], "greeting");
    assert_eq!(questions["questions"][0]["labelled"], 1);
    let report = cli(&["calibrate", "greeting", "--dry-run", "--url", url]).await;
    assert_eq!(report["stored"], false);
}

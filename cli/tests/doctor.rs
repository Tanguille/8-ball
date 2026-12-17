#[path = "../../service/tests/utils/common.rs"]
mod common;

/// `extra` goes after the endpoint tables.
async fn service(
    default: &str,
    extra: &str,
) -> (
    std::sync::Arc<service::Service>,
    wiremock::MockServer,
    tempfile::TempDir,
) {
    let mock = common::systemone().await;
    let config: domain::config::Config =
        toml::from_str(
            &format!(
                "default='{default}'\n[endpoints.healthy]\nurl='{}'\nkind='systemone'\n[endpoints.dead]\nurl='http://127.0.0.1:9'\n{extra}",
                mock.uri(),
            ),
        )
        .unwrap();
    let (service, _, directory) = common::service(config).await;

    (service, mock, directory)
}
#[tokio::test]
async fn reports_healthy_probe_and_dead_error() {
    let (service, _mock, _dir) = service("healthy", "").await;
    let report = service.doctor().await;
    let healthy = report
        .endpoints
        .iter()
        .find(|endpoint| endpoint.name == "healthy")
        .unwrap();
    assert_eq!(healthy.probe.as_ref().unwrap()["verdict"], "yes");
    assert!(healthy.error.is_none());
    let dead = report
        .endpoints
        .iter()
        .find(|endpoint| endpoint.name == "dead")
        .unwrap();
    assert!(dead.error.is_some());
    assert!(report.embedder.is_none());
    assert!(report.specs.is_empty());
}
#[tokio::test]
async fn a_failing_rerank_endpoint_fails_its_probe() {
    let rerank = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(501))
        .mount(&rerank)
        .await;
    let (service, _mock, _dir) = service(
        "healthy",
        &format!("[endpoints.rerank]\nurl='{}'\nkind='rerank'", rerank.uri()),
    )
    .await;
    let report = service.doctor().await;
    let endpoint = report
        .endpoints
        .iter()
        .find(|endpoint| endpoint.name == "rerank")
        .unwrap();
    assert!(endpoint.error.is_none());
    assert!(endpoint.probe.as_ref().unwrap()["error"].is_string());
}
#[tokio::test]
async fn cli_exit_depends_on_default_endpoint() {
    for (default, want) in [("healthy", 0), ("dead", 4)] {
        let (service, _mock, _dir) = service(default, "").await;
        let url = common::serve(service, None).await;
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_8ball"))
            .args(["doctor", "--url", &url])
            .output()
            .await
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(want),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["endpoints"].as_array().unwrap().len(), 2);
    }
}
#[tokio::test]
async fn a_dead_endpoint_counts_one_backend_error() {
    let (service, _mock, _dir) = service(
        "healthy",
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'\nendpoint='dead'",
    )
    .await;
    let report = service.doctor().await;
    assert!(report.specs[0]["error"].is_string());
    let metrics = service.metrics();
    assert!(
        metrics.contains("eightball_backend_errors_total{endpoint=\"dead\"} 1\n"),
        "{metrics}"
    );
}

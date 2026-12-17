use rmcp::ServiceExt;
use serde_json::json;

#[path = "utils/common.rs"]
mod common;

async fn serve(mock: &wiremock::MockServer, database_path: &std::path::Path) -> String {
    let config = toml::from_str(&common::config(
        &mock.uri(),
        "[specs.greeting]\ntype='noul'\ninstructions='Greeting?'",
    ))
    .unwrap();
    let service = service::Service::new(config, store::Store::open(database_path).await.unwrap());

    common::serve(std::sync::Arc::new(service), Some("k")).await
}
#[tokio::test]
async fn mcp_over_http_with_key_reads_cache_after_restart() {
    let mock = common::systemone().await;
    let directory = tempfile::Builder::new().prefix("8ball-").tempdir().unwrap();
    let database_path = directory.path().join("db.sqlite");
    for restart in [false, true] {
        let url = serve(&mock, &database_path).await;
        let client = ()
            .serve(rmcp::transport::StreamableHttpClientTransport::from_config(
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(format!("{url}/mcp"))
                    .auth_header("k"),
            ))
            .await
            .unwrap();
        let tools = client.list_all_tools().await.unwrap();
        let mut names: Vec<_> = tools.iter().map(|tool| tool.name.as_ref()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "decision_ask",
                "decision_label",
                "decision_questions",
                "decision_review",
                "decision_triage"
            ]
        );
        let info = client.peer_info().unwrap();
        let instructions = info.instructions.as_deref().unwrap();
        assert!(
            instructions.contains("greeting") && instructions.contains("about 2000 characters"),
            "{instructions}"
        );
        let ask = |state| {
            client.call_tool(
                rmcp::model::CallToolRequestParams::new("decision_ask")
                    .with_arguments(rmcp::object!({"state":state,"spec":"greeting"})),
            )
        };
        let body = ask("hi").await.unwrap().structured_content.unwrap();
        assert_eq!(body["results"][0]["verdict"], "yes");
        assert_eq!(body["results"][0]["cached"], restart);
        // A failed model call is a tool error that tells the agent to fail open, not a protocol error.
        let failed = ask("fail").await.unwrap();
        assert_eq!(failed.is_error, Some(true));
        assert!(
            failed
                .content
                .iter()
                .filter_map(|content| content.as_text())
                .any(|text| text.text.contains("Fail open"))
        );
        client.cancel().await.unwrap();
    }
}
#[tokio::test]
async fn bearer_allows_non_loopback_host_header() {
    let (service, _store, _mock, _directory) = common::d3("").await;
    let url = common::serve(service, Some("k")).await;
    let response = reqwest::Client::new()
        .post(format!("{url}/mcp"))
        .header("Host", "8ball.example")
        .header("Accept", "application/json, text/event-stream")
        .bearer_auth("k")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

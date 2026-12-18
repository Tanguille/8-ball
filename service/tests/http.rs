use reqwest::Client;
use serde_json::{Value, json};

#[path = "utils/common.rs"]
mod common;

async fn app(key: Option<&str>) -> (String, wiremock::MockServer, tempfile::TempDir) {
    let (service, _, mock, directory) = common::d3("").await;

    (common::serve(service, key).await, mock, directory)
}
fn ask() -> Value {
    json!({"state":"hi","questions":[{"id":"q","type":"noul","instructions":"Greeting?"}]})
}
#[tokio::test]
async fn noul_ask_returns_probabilities_and_verdict() {
    let (url, _mock, _dir) = app(None).await;
    let response = Client::new()
        .post(format!("{url}/v1/ask"))
        .json(&ask())
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["results"][0]["verdict"], "yes");
    assert_eq!(body["results"][0]["probabilities"]["yes"], 0.97);
    assert!((body["results"][0]["probabilities"]["no"].as_f64().unwrap() - 0.03).abs() < 1e-9);
    assert!(body["results"][0]["id"].as_i64().unwrap() > 0);
    assert_eq!(body["results"][0]["cached"], false);
    assert_eq!(body["results"][0]["calibrated"], false);
}
#[tokio::test]
async fn backend_failure_is_502() {
    let (url, _mock, _dir) = app(None).await;
    let response = Client::new()
        .post(format!("{url}/v1/ask"))
        .json(&json!({"state":"fail","questions":[{"id":"q","type":"noul","instructions":"Greeting?"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    assert!(
        response.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("500")
    );
}
#[tokio::test]
async fn empty_questions_or_blank_state_is_400() {
    let (url, _mock, _dir) = app(None).await;
    for body in [
        json!({"state":"hi","questions":[]}),
        json!({"state":" \n","questions":[{"id":"q","type":"noul","instructions":"Greeting?"}]}),
    ] {
        let response = Client::new()
            .post(format!("{url}/v1/ask"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
    }
}
#[tokio::test]
async fn bearer_required_for_rest_and_mcp() {
    let (url, _mock, _dir) = app(Some("k")).await;
    // "x" has the key's length, so only the byte comparison rejects it; "wrong" is stopped by its length.
    for key in [None, Some("wrong"), Some("x"), Some("k")] {
        let mut request = Client::new().post(format!("{url}/v1/ask")).json(&ask());
        if let Some(key) = key {
            request = request.bearer_auth(key);
        }
        assert_eq!(
            request.send().await.unwrap().status(),
            if key == Some("k") { 200 } else { 401 }
        );
    }
    for path in ["/v1/triage", "/v1/label", "/v1/calibrate", "/mcp"] {
        assert_eq!(
            Client::new()
                .post(format!("{url}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
    }
    assert_eq!(
        reqwest::get(format!("{url}/v1/doctor"))
            .await
            .unwrap()
            .status(),
        401
    );
}
#[tokio::test]
async fn health_metrics_and_oauth_probes_are_public() {
    let (url, _mock, _dir) = app(Some("k")).await;
    for path in ["/healthz", "/metrics"] {
        assert_eq!(
            reqwest::get(format!("{url}{path}")).await.unwrap().status(),
            200
        );
    }
    let response = reqwest::get(format!("{url}/.well-known/oauth-protected-resource"))
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert!(
        response.json::<Value>().await.unwrap()["error"]
            .as_str()
            .unwrap()
            .contains("OAuth")
    );
    let response = Client::new()
        .post(format!("{url}/register"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert!(response.json::<Value>().await.unwrap()["error"].is_string());
}
#[tokio::test]
async fn keyless_server_accepts_empty_bearer_header() {
    let (url, _mock, _dir) = app(None).await;
    let response = Client::new()
        .post(format!("{url}/v1/ask"))
        .header("authorization", "Bearer ")
        .json(&ask())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}
#[tokio::test]
async fn keyless_server_rejects_other_hosts() {
    let (url, _mock, _dir) = app(None).await;
    let port = url.rsplit_once(':').unwrap().1;
    // A DNS-rebinding page reaches 127.0.0.1 but sends its own host name.
    for (host, status) in [
        ("rebind.example".to_owned(), 403),
        (format!("rebind.example:{port}"), 403),
        (format!("localhost:{port}"), 200),
        (format!("[::1]:{port}"), 200),
    ] {
        let response = Client::new()
            .post(format!("{url}/v1/questions"))
            .header("host", &host)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{host}");
    }
    // Public routes stay reachable.
    let health = Client::new()
        .get(format!("{url}/healthz"))
        .header("host", "rebind.example")
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "ok");
}
#[tokio::test]
async fn bearer_scheme_is_case_insensitive() {
    let (url, _mock, _dir) = app(Some("k")).await;
    let response = Client::new()
        .post(format!("{url}/v1/questions"))
        .header("Authorization", "bearer k")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let other_scheme = Client::new()
        .post(format!("{url}/v1/questions"))
        .header("Authorization", "Basic k")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(other_scheme.status(), 401);
}

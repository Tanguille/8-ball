use std::{process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers};

use service::TriageResponse;

use common::{indices, requests};

#[path = "../../service/tests/utils/common.rs"]
mod common;

async fn app(embed: Option<bool>) -> (String, MockServer, MockServer, tempfile::TempDir) {
    app_with(embed, "", Duration::ZERO).await
}
/// `endpoint` holds extra `[endpoints.d3]` lines; `delay` slows every model answer.
async fn app_with(
    embed: Option<bool>,
    endpoint: &str,
    delay: Duration,
) -> (String, MockServer, MockServer, tempfile::TempDir) {
    let model = MockServer::start().await;
    let embedding = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/v1/systemone"))
        .respond_with(move |request: &Request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let probabilities = match body["state"].as_str().unwrap() {
                "bad" => return ResponseTemplate::new(500),
                "no" => 0.01,
                "unsure" => 0.5,
                _ => 0.97,
            };
            let answers: serde_json::Map<String, Value> = body["questions"]
                .as_object()
                .unwrap()
                .keys()
                .map(|id| (id.clone(), json!({"type":"noul","noul":probabilities})))
                .collect();

            ResponseTemplate::new(200)
                .set_body_json(json!({"answers":answers}))
                .set_delay(delay)
        })
        .mount(&model)
        .await;
    if let Some(healthy) = embed {
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/embeddings"))
            .respond_with(move |request: &Request| {
                if !healthy {
                    return ResponseTemplate::new(500);
                }
                let body: Value = serde_json::from_slice(&request.body).unwrap();
                let data: Vec<_> = body["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .enumerate()
                    .map(|(index, input)| {
                        let vector =
                            if index == 0 || matches!(input.as_str(), Some("three" | "four")) {
                                [1.0, 0.0]
                            } else {
                                [0.0, 1.0]
                            };

                        json!({"index":index,"embedding":vector})
                    })
                    .collect();

                ResponseTemplate::new(200).set_body_json(json!({"data":data}))
            })
            .mount(&embedding)
            .await;
    }
    let extra = if embed.is_some() {
        format!("\n[embedder]\nurl='{}'\nmodel='embed'", embedding.uri())
    } else {
        String::new()
    };
    let config: domain::config::Config = toml::from_str(&format!(
        "default='d3'\n[endpoints.d3]\nurl='{}'\nkind='systemone'\n{endpoint}\n{extra}\n[specs.relevant]\ntype='noul'\ninstructions='Is this relevant?'\n[learning]\nexplore=0.0",
        model.uri()
    ))
    .unwrap();
    let (service, _, directory) = common::service(config).await;
    let url = common::serve(service, None).await;

    (url, model, embedding, directory)
}
fn request(items: &Value) -> Value {
    json!({"items":items,"question":{"id":"q","type":"noul","instructions":"Is this relevant?"}})
}
async fn triage(url: &str, body: &Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{url}/v1/triage"))
        .json(body)
        .send()
        .await
        .unwrap()
}
/// `8ball triage` with `items` on stdin, whatever its exit code.
async fn cli_triage_output(args: &[&str], items: &[u8]) -> std::process::Output {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_8ball"))
        .arg("triage")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(items).await.unwrap();

    child.wait_with_output().await.unwrap()
}
async fn cli_triage(args: &[&str], items: &[u8]) -> std::process::Output {
    let output = cli_triage_output(args, items).await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    output
}
#[tokio::test]
async fn dedupes_and_partitions_verdicts() {
    let (url, model, _embedding, _dir) = app(None).await;
    let response = triage(
        &url,
        &request(&json!(["yes1", "yes2", "unsure", "no", "yes1"])),
    )
    .await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["kept"].as_array().unwrap().len(), 3);
    assert_eq!(body["unsure"].as_array().unwrap().len(), 1);
    assert_eq!(body["dropped"], 1);
    assert_eq!(body["kept"][0]["index"], 0);
    assert_eq!(body["kept"][1]["index"], 1);
    assert_eq!(body["kept"][2]["index"], 4);
    assert_eq!(requests(&model).await.len(), 4);
}
#[tokio::test]
async fn sixty_five_items_rejected() {
    let (url, _model, _embedding, _dir) = app(None).await;
    assert_eq!(
        triage(&url, &request(&json!(vec!["item"; 65])))
            .await
            .status(),
        400
    );
}
#[tokio::test]
async fn invalid_keep_is_rejected_before_model_requests() {
    let (url, model, _embedding, _dir) = app(None).await;
    for (question, keep) in [
        (
            json!({"id":"q","type":"noul","instructions":"Relevant?"}),
            "typo",
        ),
        (
            json!({"id":"q","type":"choice","instructions":"Which?","criteria":{"a":"","b":""}}),
            "yes",
        ),
        (
            json!({"id":"q","type":"score","instructions":"Urgent?","criteria":["low","high"]}),
            "no",
        ),
        (
            json!({"id":"q","type":"score","instructions":"Urgent?","criteria":["low","high"]}),
            "2",
        ),
        (
            json!({"id":"q","type":"score","instructions":"Urgent?","criteria":["low","high"]}),
            "-1",
        ),
        (
            json!({"id":"q","type":"score","instructions":"Urgent?","criteria":["low","high"]}),
            "01",
        ),
    ] {
        let response = triage(
            &url,
            &json!({"items":["one"],"question":question,"keep":keep}),
        )
        .await;
        assert_eq!(response.status(), 400, "keep={keep}");
        assert!(response.text().await.unwrap().contains("keep"));
    }
    assert_eq!(requests(&model).await.len(), 0);
}
#[tokio::test]
async fn prefilter_judges_only_closest_items() {
    let (url, model, _embedding, _dir) = app(Some(true)).await;
    let mut body = request(&json!(["one", "two", "three", "four", "one", "three"]));
    body["top_k"] = json!(2);
    let response = triage(&url, &body).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["kept"][0]["index"], 2);
    assert_eq!(body["kept"][1]["index"], 3);
    assert_eq!(body["kept"][2]["index"], 5);
    assert_eq!(body["prefiltered"], json!([0, 1, 4]));
    assert_eq!(body["dropped"], 3);
    assert!(body.get("warning").is_none());
    assert_eq!(requests(&model).await.len(), 2);
}
#[tokio::test]
async fn named_spec_triage_uses_the_spec_question_id() {
    let (url, _model, _embedding, _dir) = app(None).await;
    let response = triage(&url, &json!({"items":["yes1","no"],"spec":"relevant"})).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["kept"][0]["decision"]["question"], "relevant");
    assert_eq!(body["dropped"], 1);
}
#[tokio::test]
async fn failed_embedder_judges_every_item_with_warning() {
    let (url, model, _embedding, _dir) = app(Some(false)).await;
    let mut body = request(&json!(["one", "two", "three", "four"]));
    body["top_k"] = json!(2);
    let response = triage(&url, &body).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["kept"].as_array().unwrap().len(), 4);
    assert!(
        body["warning"]
            .as_str()
            .unwrap()
            .starts_with("prefilter skipped")
    );
    assert_eq!(requests(&model).await.len(), 4);
}
#[tokio::test]
async fn top_k_requires_embedder() {
    let (url, _model, _embedding, _dir) = app(None).await;
    let mut body = request(&json!(["one", "two"]));
    body["top_k"] = json!(1);
    assert_eq!(triage(&url, &body).await.status(), 400);
}
#[tokio::test]
async fn one_failed_judgment_fails_open_to_unsure() {
    let (url, _model, _embedding, _dir) = app(None).await;
    let response = triage(&url, &request(&json!(["yes1", "bad"]))).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["kept"][0]["index"], 0);
    let failed = &body["unsure"][0];
    assert_eq!(failed["index"], 1);
    assert_eq!(failed["decision"]["id"], 0);
    assert_eq!(failed["decision"]["verdict"], "unsure");
    assert!(
        failed["decision"]["error"]
            .as_str()
            .unwrap()
            .contains("HTTP 500")
    );
    assert_eq!(failed["decision"]["report"], false);
    assert!(
        body["warning"]
            .as_str()
            .unwrap()
            .starts_with("1 of 2 items failed and are unsure: ")
    );
}
#[tokio::test]
async fn every_failed_judgment_fails_the_triage() {
    let (url, _model, _embedding, _dir) = app(None).await;
    assert_eq!(triage(&url, &request(&json!(["bad"]))).await.status(), 502);
}
#[tokio::test]
async fn sixty_four_items_on_one_slot_all_answer() {
    // 64 calls of 50 ms on one slot take 3.2 s, longer than the 1 s call timeout.
    let (url, _model, _embedding, _dir) = app_with(
        None,
        "concurrency = 1\ntimeout_secs = 1",
        Duration::from_millis(50),
    )
    .await;
    let items: Vec<_> = (0..64).map(|i| format!("yes{i}")).collect();
    let response = triage(&url, &request(&json!(items))).await;
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let groups = ["kept", "unsure", "rejected"].map(|key| body[key].as_array().unwrap());
    assert_eq!(groups.iter().map(|group| group.len()).sum::<usize>(), 64);
    assert!(
        groups
            .iter()
            .flat_map(|group| group.iter())
            .all(|item| item["decision"].get("error").is_none())
    );
}
#[tokio::test]
async fn cli_no_learn_sends_learn_false() {
    let server = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"kept":[],"unsure":[],"rejected":[],"prefiltered":[],"dropped":0}),
        ))
        .mount(&server)
        .await;
    cli_triage(
        &["--spec", "relevant", "--no-learn", "--url", &server.uri()],
        b"[]",
    )
    .await;
    assert_eq!(requests(&server).await[0]["learn"], false);
}
#[tokio::test]
async fn cli_splits_large_arrays_and_keeps_input_indices() {
    let (url, _model, _embedding, _dir) = app(Some(true)).await;
    let mut items: Vec<_> = (0..130).map(|i| format!("yes{i}")).collect();
    items[65] = "no".into();
    items[70] = "bad".into();
    items[129] = "bad".into();
    let items = json!(items).to_string();
    let output = cli_triage(&["Is this relevant?", "--url", &url], items.as_bytes()).await;
    let body: TriageResponse = serde_json::from_slice(&output.stdout).unwrap();
    let kept: Vec<usize> = (0..130)
        .filter(|index| ![65, 70, 129].contains(index))
        .collect();
    assert_eq!(indices(&body.kept), kept);
    assert_eq!(indices(&body.rejected), [65]);
    assert_eq!(indices(&body.unsure), [70, 129]);
    assert_eq!(body.dropped, 1);
    let warning = body.warning.unwrap();
    assert!(
        warning.starts_with("1 of 64 items failed") && warning.contains("; 1 of 2 items failed"),
        "{warning}"
    );
    // Each request keeps its own top_k closest items: "three" in the first, "four" in the second.
    let mut items: Vec<_> = (0..66).map(|i| format!("other{i}")).collect();
    items[0] = "three".into();
    items[65] = "four".into();
    let items = json!(items).to_string();
    let output = cli_triage(
        &["Is this relevant?", "--top-k", "1", "--url", &url],
        items.as_bytes(),
    )
    .await;
    let body: TriageResponse = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(indices(&body.kept), [0, 65]);
    assert_eq!(body.prefiltered, (1..65).collect::<Vec<_>>());
    assert_eq!(body.dropped, 64);
}
#[tokio::test]
async fn cli_reads_json_items_from_stdin() {
    let (url, _model, _embedding, _dir) = app(None).await;
    let output = cli_triage(&["Is this relevant?", "--url", &url], br#"["yes1","no"]"#).await;
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["kept"][0]["index"], 0);
    assert_eq!(body["dropped"], 1);
}

#[tokio::test]
async fn context_is_model_data_and_part_of_cache_identity() {
    let (url, model, _embedding, _dir) = app(None).await;
    let mut body =
        json!({"items":[{"title":"backup change"}],"spec":"relevant","context":"uses kopiur"});
    let first: Value = triage(&url, &body).await.json().await.unwrap();
    let repeated: Value = triage(&url, &body).await.json().await.unwrap();
    body["context"] = json!("uses another backup tool");
    let changed: Value = triage(&url, &body).await.json().await.unwrap();
    body["context"] = json!("uses kopiur");
    body["items"] = json!([{"title":"other change"}]);
    let changed_item: Value = triage(&url, &body).await.json().await.unwrap();
    assert_eq!(first["kept"][0]["decision"]["cached"], false);
    assert_eq!(repeated["kept"][0]["decision"]["cached"], true);
    assert_eq!(changed["kept"][0]["decision"]["cached"], false);
    assert_eq!(changed_item["kept"][0]["decision"]["cached"], false);
    assert_ne!(
        first["kept"][0]["decision"]["id"],
        changed_item["kept"][0]["decision"]["id"]
    );
    assert_ne!(
        first["kept"][0]["decision"]["id"],
        changed["kept"][0]["decision"]["id"]
    );
    let calls = requests(&model).await;
    assert_eq!(calls.len(), 3);
    let state: Value = serde_json::from_str(calls[0]["state"].as_str().unwrap()).unwrap();
    assert_eq!(
        state,
        json!({"context":"uses kopiur","item":{"title":"backup change"}})
    );
    assert_eq!(calls[0]["questions"], calls[1]["questions"]);
}

#[tokio::test]
async fn oversized_contextual_batch_is_rejected_before_any_judgment() {
    let (url, model, embedding, _dir) = app(Some(true)).await;
    for mut body in [
        json!({"items":["short", "界".repeat(2001)],"spec":"relevant","context":"current inventory"}),
        json!({"items":["first", "second"],"spec":"relevant","context":"界".repeat(2001)}),
    ] {
        for top_k in [Value::Null, json!(1)] {
            body["top_k"] = top_k;
            let response = triage(&url, &body).await;
            assert_eq!(response.status(), 400);
            let error: Value = response.json().await.unwrap();
            assert_eq!(
                error["error"],
                "bad request: context and item exceed the endpoint state limit; shorten the evidence"
            );
        }
    }
    assert!(embedding.received_requests().await.unwrap().is_empty());
    assert_eq!(requests(&model).await.len(), 0);
}

#[tokio::test]
async fn serialized_object_order_is_preserved_with_and_without_context() {
    let (url, model, _embedding, _dir) = app(None).await;
    let items: Value = serde_json::from_str(
        r#"[{"id":"a","title":"t"},{"title":"t","id":"a"},{"id":"a","title":"t"}]"#,
    )
    .unwrap();
    for context in [Value::Null, json!("current inventory")] {
        let body = json!({"items":items,"spec":"relevant","context":context});
        let response = triage(&url, &body).await;
        assert_eq!(response.status(), 200);
        let response: TriageResponse = response.json().await.unwrap();
        assert_eq!(indices(&response.kept), [0, 1, 2]);
    }
    assert_eq!(requests(&model).await.len(), 4);
}

#[tokio::test]
async fn rejected_decisions_are_distinct_from_unjudged_prefiltered_items() {
    let (url, _model, _embedding, _dir) = app(Some(true)).await;
    let body: Value = triage(&url, &request(&json!(["no", "unsure", "yes1"])))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(body["rejected"][0]["index"], 0);
    assert_eq!(body["rejected"][0]["decision"]["verdict"], "no");
    assert_eq!(body["prefiltered"], json!([]));
    let mut request = request(&json!(["one", "three"]));
    request["top_k"] = json!(1);
    let body: Value = triage(&url, &request).await.json().await.unwrap();
    assert_eq!(body["prefiltered"], json!([0]));
    assert_eq!(body["rejected"], json!([]));
    assert_eq!(body["dropped"], 1);
}

#[tokio::test]
async fn cli_supports_named_spec_and_context_file() {
    let (url, model, _embedding, directory) = app(None).await;
    let context_path = directory.path().join("context.txt");
    std::fs::write(&context_path, "uses kopiur\n").unwrap();
    cli_triage(
        &[
            "--spec",
            "relevant",
            "--context-file",
            context_path.to_str().unwrap(),
            "--url",
            &url,
        ],
        br#"["backup change"]"#,
    )
    .await;
    let body = &requests(&model).await[0];
    let state: Value = serde_json::from_str(body["state"].as_str().unwrap()).unwrap();
    assert_eq!(state["context"], "uses kopiur");
    assert!(body["questions"].get("relevant").is_some());
}

#[tokio::test]
async fn zero_top_k_is_rejected() {
    let (url, model, _embedding, _dir) = app(Some(true)).await;
    let mut body = request(&json!(["one", "two"]));
    body["top_k"] = json!(0);
    assert_eq!(triage(&url, &body).await.status(), 400);
    assert_eq!(requests(&model).await.len(), 0);
}

#[tokio::test]
async fn prefilter_ranks_contextual_items_by_the_item_alone() {
    let (url, _model, _embedding, _dir) = app(Some(true)).await;
    let mut body = request(&json!(["one", "two", "three", "four"]));
    body["context"] = json!("c");
    body["top_k"] = json!(2);
    let response: TriageResponse = triage(&url, &body).await.json().await.unwrap();
    assert_eq!(indices(&response.kept), [2, 3]);
    assert_eq!(response.prefiltered, [0, 1]);
}

#[tokio::test]
async fn cli_rejects_stdin_that_is_not_a_json_array() {
    let output = cli_triage_output(
        &["Is this relevant?", "--url", "http://127.0.0.1:9"],
        br#"{"items":[]}"#,
    )
    .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(4), "{stderr}");
    assert!(stderr.contains("JSON array"), "{stderr}");
}

use std::process::{Command, Stdio};

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers};

#[path = "../../service/tests/utils/common.rs"]
mod common;
#[path = "utils/server.rs"]
mod server;

fn serve(mock: &MockServer) -> server::Server {
    let config = format!(
        "default='d3'\n[endpoints.d3]\nurl='{}'\nkind='systemone'\n[learning]\nexplore=0.0",
        mock.uri()
    );

    server::serve(&["--config-toml", &config])
}
#[tokio::test]
async fn noul_exit_codes() {
    let mock = common::systemone().await;
    let server = serve(&mock);
    for (state, code, want) in [
        ("yes-1", 0, "yes"),
        ("no-1", 1, "no"),
        ("maybe-1", 3, "unsure"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
            .args([
                "ask",
                "noul",
                "Is this a greeting?",
                "--state",
                state,
                "--exit-code",
                "--url",
                &server.url,
            ])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["results"][0]["verdict"], want);
    }
}
#[tokio::test]
async fn spec_exit_codes_do_not_probe_doctor() {
    for (kind, code) in [("noul", 1), ("choice", 0)] {
        let mock = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/ask"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"results":[{"type":kind,"verdict":"no"}]})),
            )
            .mount(&mock)
            .await;
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_8ball"))
            .args([
                "ask",
                "--spec",
                "named",
                "--state",
                "hi",
                "--exit-code",
                "--url",
                &mock.uri(),
            ])
            .output()
            .await
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    }
}
#[tokio::test]
async fn no_learn_and_stdin_state_without_trailing_newlines() {
    let mock = MockServer::start().await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/v1/ask"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results":[]})))
        .mount(&mock)
        .await;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_8ball"))
        .args(["ask", "--spec", "named", "--no-learn", "--url", &mock.uri()])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hi\n\n")
        .await
        .unwrap();
    assert!(child.wait().await.unwrap().success());
    let request = &common::requests(&mock).await[0];
    assert_eq!(request["learn"], false);
    assert_eq!(request["state"], "hi");
}
#[tokio::test]
async fn choice_prints_billing() {
    let mock = common::systemone().await;
    let server = serve(&mock);
    let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
        .args([
            "ask",
            "choice",
            "Team?",
            "--option",
            "billing",
            "--option",
            "shipping",
            "--state",
            "x",
            "--url",
            &server.url,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let body: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(body["results"][0]["verdict"], "billing");
}
#[test]
fn dead_server_exits_four() {
    let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
        .args([
            "ask",
            "noul",
            "Greeting?",
            "--state",
            "hi",
            "--url",
            "http://127.0.0.1:9",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(output.stderr.starts_with(b"8ball:"));
}
#[test]
fn invalid_arguments_exit_two() {
    // A missing config and a closed port make a command that gets past clap exit 4, not hang.
    let dead = "http://127.0.0.1:9";
    for args in [
        &[
            "serve",
            "--api-key",
            "",
            "--config",
            "/nonexistent/8ball.toml",
        ][..],
        &[
            "ask",
            "--spec",
            "named",
            "noul",
            "Greeting?",
            "--state",
            "hi",
            "--url",
            dead,
        ],
        &[
            "ask", "--spec", "named", "--option", "a", "--state", "hi", "--url", dead,
        ],
        &["ask", "--state", "hi", "--url", dead],
        &[
            "triage",
            "Which team?",
            "--option",
            "a",
            "--option",
            "b",
            "--url",
            dead,
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
            .args(args)
            .env_remove("EIGHTBALL_CONFIG_TOML")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
#[test]
fn config_check_reads_eightball_config() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("8ball.toml");
    std::fs::write(
        &path,
        "default='d3'\n[endpoints.d3]\nurl='http://127.0.0.1:9'",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_8ball"))
        .args(["config", "check"])
        .env("EIGHTBALL_CONFIG", &path)
        // An empty config home, so the default path cannot pass by accident.
        .env("XDG_CONFIG_HOME", directory.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

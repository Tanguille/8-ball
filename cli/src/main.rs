use std::{
    io::{self, IsTerminal},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use reqwest::Client;
use serde_json::{Value, json};
use tracing::info;

use domain::{
    config::{self, Config},
    question::{Kind, Question},
};
use service::{MAX_TRIAGE_ITEMS, Service, TriageResponse};

mod evaluate;

/// The evaluate deadline: the server's triage deadline plus a margin for endpoint info and saving. Evaluate sets it,
/// not `Remote::client`, so that calibrate is not limited by it.
const DECISION_TIMEOUT_MS: u64 = service::TRIAGE_DEADLINE.as_secs() * 1000 + 30_000;

#[derive(Parser)]
#[command(
    name = "8ball",
    version = option_env!("EIGHTBALL_VERSION")
        .filter(|version| !version.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION")),
    about = "Cheap typed judgments from small decision models"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, ValueEnum)]
enum QuestionKind {
    Noul,
    Choice,
    Score,
}

#[derive(Args)]
struct AskArgs {
    #[arg(required_unless_present = "spec")]
    kind: Option<QuestionKind>,
    #[arg(required_unless_present = "spec")]
    instructions: Option<String>,
    #[arg(long, conflicts_with_all = ["kind", "instructions", "options", "levels"])]
    spec: Option<String>,
    /// choice option, repeatable: name or name=description
    #[arg(long = "option")]
    options: Vec<String>,
    /// score level, repeatable, lowest first
    #[arg(long = "level")]
    levels: Vec<String>,
    #[arg(long)]
    state: Option<String>,
    #[arg(long)]
    endpoint: Option<String>,
    /// exit 0 yes / 1 no / 3 unsure (noul); 0 decided / 3 unsure (choice, score)
    #[arg(long)]
    exit_code: bool,
    /// Turn off remembered labels, exploration and reports, for scripts that never label.
    #[arg(long)]
    no_learn: bool,
    #[command(flatten)]
    remote: Remote,
}

#[derive(Args)]
struct TriageArgs {
    #[arg(required_unless_present = "spec", conflicts_with = "spec")]
    instructions: Option<String>,
    #[arg(long, conflicts_with_all = ["kind", "options", "levels"])]
    spec: Option<String>,
    /// UTF-8 file containing shared evidence for every item.
    #[arg(long)]
    context_file: Option<PathBuf>,
    #[arg(long = "type", default_value = "noul")]
    kind: QuestionKind,
    /// choice option, repeatable: name or name=description
    #[arg(long = "option")]
    options: Vec<String>,
    /// score level, repeatable, lowest first
    #[arg(long = "level")]
    levels: Vec<String>,
    /// Verdict to keep: yes (default), no, an option name, or a minimum level index.
    #[arg(long)]
    keep: Option<String>,
    /// Judge only the k items closest to the question, per group of 64; needs [embedder].
    #[arg(long)]
    top_k: Option<usize>,
    #[arg(long)]
    endpoint: Option<String>,
    /// Turn off remembered labels, exploration and reports, for scripts that never label.
    #[arg(long)]
    no_learn: bool,
    #[command(flatten)]
    remote: Remote,
}

#[derive(Args)]
struct EvaluateArgs {
    #[arg(long)]
    spec: String,
    #[arg(long)]
    endpoint: Option<String>,
    /// Verdict to keep: yes (default), no, an option name, or a minimum level index.
    #[arg(long, default_value = "yes")]
    keep: String,
    #[command(flatten)]
    remote: Remote,
}

/// Where the CLI client finds the `8ball serve` REST API.
#[derive(Args)]
struct Remote {
    /// Total request deadline; defaults to the server's triage deadline plus 30 s for evaluate, otherwise unset.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    timeout_ms: Option<u64>,
    #[arg(long, env = "EIGHTBALL_URL", default_value = "http://127.0.0.1:8080")]
    url: String,
    #[arg(long, env = "EIGHTBALL_API_KEY", hide_env_values = true)]
    api_key: Option<String>,
}

impl Remote {
    fn client(&self) -> Result<Client> {
        let mut builder = Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some(timeout_ms) = self.timeout_ms {
            builder = builder.timeout(std::time::Duration::from_millis(timeout_ms));
        }

        Ok(builder.build()?)
    }

    async fn post(&self, path: &str, body: &Value) -> Result<Value> {
        self.send(self.client()?.post(self.at(path)).json(body))
            .await
    }

    async fn print(&self, path: &str, body: &Value) -> Result<i32> {
        println!("{}", self.post(path, body).await?);

        Ok(0)
    }

    fn at(&self, path: &str) -> String {
        format!("{}{path}", self.url.trim_end_matches('/'))
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = backend::authed(request, self.api_key.as_deref())
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            let body: Value = response.json().await.unwrap_or_default();
            bail!(
                "HTTP {status}: {}",
                body["error"].as_str().unwrap_or("request failed")
            );
        }

        Ok(response.json().await?)
    }
}

/// Where `serve` reads its configuration and keeps its database.
#[derive(Args)]
struct ConfigArgs {
    #[arg(long, env = "EIGHTBALL_CONFIG")]
    config: Option<PathBuf>,
    /// Configuration TOML text, instead of a file.
    #[arg(
        long,
        env = "EIGHTBALL_CONFIG_TOML",
        conflicts_with = "config",
        hide_env_values = true
    )]
    config_toml: Option<String>,
    #[arg(long, env = "EIGHTBALL_DB")]
    db: Option<PathBuf>,
}

impl ConfigArgs {
    async fn service(self) -> Result<Arc<Service>> {
        let config = match self.config_toml {
            Some(text) => Config::parse(&text, "EIGHTBALL_CONFIG_TOML")?,
            None => Config::load(&self.config.unwrap_or_else(config::default_config_path))?,
        };
        let db = self.db.unwrap_or_else(config::default_db_path);
        let store = store::Store::open(&db)
            .await
            .with_context(|| format!("cannot open {}", db.display()))?;
        let pruned = store.prune(config.retention_days).await?;
        info!("pruned {pruned} old decisions");

        Ok(Arc::new(Service::new(config, store)))
    }
}

#[derive(Subcommand)]
enum Command {
    /// Run the HTTP server (REST + MCP).
    Serve {
        #[command(flatten)]
        config: ConfigArgs,
        #[arg(long, env = "EIGHTBALL_LISTEN", default_value = "127.0.0.1:8080")]
        listen: String,
        #[arg(
            long,
            env = "EIGHTBALL_API_KEY",
            hide_env_values = true,
            value_parser = clap::builder::NonEmptyStringValueParser::new()
        )]
        api_key: Option<String>,
    },
    /// Ask an ad-hoc question or a --spec (state from --state or stdin).
    Ask(AskArgs),
    /// Judge a JSON array from stdin.
    Triage(TriageArgs),
    /// Replay labelled JSONL cases from stdin without changing calibration.
    Evaluate(EvaluateArgs),
    /// Inspect endpoint detection and health.
    Doctor(Remote),
    /// Label a saved decision: a current spec, or an ad-hoc question when `learning.ad_hoc` is on or a spec asks the
    /// same question.
    Label {
        id: i64,
        value: String,
        #[command(flatten)]
        remote: Remote,
    },
    /// List stored questions, most decisions first, with decision, unsure and label counts and calibrations.
    Questions {
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        remote: Remote,
    },
    /// List the stored decisions of a spec (current version) or an ad-hoc question, to review and label.
    Decisions {
        #[arg(long, required_unless_present = "question")]
        spec: Option<String>,
        /// Question hash from `8ball questions`; with --spec, an older spec version or a spec removed from the config.
        #[arg(long)]
        question: Option<String>,
        #[arg(long)]
        unlabelled: bool,
        #[arg(long)]
        limit: Option<usize>,
        #[command(flatten)]
        remote: Remote,
    },
    /// Fit decision bands from labelled states.
    Calibrate {
        spec: String,
        /// Precision target, 0.5 to 0.99 (default 0.95).
        #[arg(long)]
        precision: Option<f64>,
        /// Report the bands without saving them. This still asks the model about labelled states that have no stored
        /// answer, and stores those answers.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        remote: Remote,
    },
    /// Validate a config file.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
}

#[derive(Subcommand)]
enum ConfigAction {
    /// Validate a config file without a server.
    Check {
        #[arg(env = "EIGHTBALL_CONFIG")]
        path: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // rmcp logs every MCP session at info; a polling client buried everything else.
                .unwrap_or_else(|_| "info,rmcp=warn".into()),
        )
        .init();
    let code = run().await.unwrap_or_else(|e| {
        eprintln!("8ball: {e:#}");
        4
    });

    std::process::exit(code);
}

async fn run() -> Result<i32> {
    match Cli::parse().command {
        Command::Serve {
            config,
            listen,
            api_key,
        } => {
            serve(config, listen, api_key).await?;

            Ok(0)
        }
        Command::Ask(args) => ask(args).await,
        Command::Triage(args) => triage(args).await,
        Command::Evaluate(args) => evaluate(args).await,
        Command::Doctor(remote) => doctor(&remote).await,
        Command::Label { id, value, remote } => {
            remote
                .print("/v1/label", &json!({"id":id,"value":value}))
                .await
        }
        Command::Questions { limit, remote } => {
            remote
                .print("/v1/questions", &json!(service::QuestionsRequest { limit }))
                .await
        }
        Command::Decisions {
            spec,
            question,
            unlabelled,
            limit,
            remote,
        } => {
            remote
                .print(
                    "/v1/decisions",
                    &json!(service::DecisionsRequest {
                        spec,
                        question,
                        unlabelled,
                        limit,
                    }),
                )
                .await
        }
        Command::Calibrate {
            spec,
            precision,
            dry_run,
            remote,
        } => {
            remote
                .print(
                    "/v1/calibrate",
                    &json!({"spec":spec,"precision":precision,"dry_run":dry_run}),
                )
                .await
        }
        Command::Config {
            action: ConfigAction::Check { path },
        } => {
            Config::load(&path.unwrap_or_else(config::default_config_path))?;
            println!("ok");

            Ok(0)
        }
    }
}

async fn serve(config: ConfigArgs, listen: String, api_key: Option<String>) -> Result<()> {
    let service = config.service().await?;
    let cancellation_token = tokio_util::sync::CancellationToken::new();
    let listener = tokio::net::TcpListener::bind(&listen).await?;
    let address = listener.local_addr()?;
    if api_key.is_none() && !address.ip().is_loopback() {
        tracing::warn!(
            "no EIGHTBALL_API_KEY set and listening on {address}: anyone on the network can use this server"
        );
    }
    info!("listening on {address}");
    axum::serve(
        listener,
        service::http::router(service, api_key.as_deref(), &cancellation_token),
    )
    .with_graceful_shutdown(async move {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {}
        }
        cancellation_token.cancel();
    })
    .await?;

    Ok(())
}

fn make_question(
    kind: QuestionKind,
    instructions: String,
    options: Vec<String>,
    levels: Vec<String>,
) -> Question {
    let kind = match kind {
        QuestionKind::Noul if options.is_empty() && levels.is_empty() => {
            Kind::Noul { criteria: None }
        }
        QuestionKind::Choice if levels.is_empty() => Kind::Choice {
            criteria: options
                .into_iter()
                .map(|text| {
                    let (name, description) = text.split_once('=').unwrap_or((&text, ""));
                    (name.into(), description.into())
                })
                .collect(),
        },
        QuestionKind::Score if options.is_empty() => Kind::Score { criteria: levels },
        _ => Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--option needs a choice question and --level a score question",
            )
            .exit(),
    };

    Question {
        id: "q".into(),
        instructions,
        kind,
    }
}

async fn ask(args: AskArgs) -> Result<i32> {
    // Clap gives either --spec or both positionals, so a spec leaves this empty.
    let question = args
        .kind
        .zip(args.instructions)
        .map(|(kind, instructions)| make_question(kind, instructions, args.options, args.levels));
    let state = match args.state {
        Some(state) => state,
        None => stdin("the state from stdin; end with Ctrl-D, or give --state")?
            .trim_end_matches('\n')
            .to_owned(),
    };
    let body = args
        .remote
        .post(
            "/v1/ask",
            &json!({"state":state,"questions":question.as_slice(),"spec":args.spec,
            "endpoint":args.endpoint,"learn":!args.no_learn}),
        )
        .await?;
    println!("{body}");
    let verdict = body["results"][0]["verdict"].as_str().unwrap_or("unsure");

    Ok(if !args.exit_code {
        0
    } else if verdict == "unsure" {
        3
    } else {
        i32::from(verdict == "no" && body["results"][0]["type"] == "noul")
    })
}

/// Reads all of stdin. It waits for EOF, so on a terminal it first says what it reads and how to end it.
fn stdin(hint: &str) -> Result<String> {
    if io::stdin().is_terminal() {
        eprintln!("8ball: reading {hint}");
    }

    Ok(io::read_to_string(io::stdin())?)
}

fn read(path: &std::path::Path) -> Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

async fn doctor(remote: &Remote) -> Result<i32> {
    let report = remote
        .send(remote.client()?.get(remote.at("/v1/doctor")))
        .await?;
    println!("{report}");
    let healthy = report["endpoints"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|endpoint| {
            endpoint["name"] == report["default"]
                && endpoint["error"].is_null()
                && endpoint["probe"]["error"].is_null()
        });

    Ok(if healthy { 0 } else { 4 })
}

async fn triage(args: TriageArgs) -> Result<i32> {
    let question = args
        .instructions
        .map(|instructions| make_question(args.kind, instructions, args.options, args.levels));
    let context = args.context_file.as_deref().map(read).transpose()?;
    let context = context.as_deref().map(|text| text.trim_end_matches('\n'));
    let items: Vec<Value> =
        serde_json::from_str(&stdin("a JSON array from stdin; end with Ctrl-D")?)
            .context("stdin must be a JSON array of items")?;
    let mut body = json!({
        "context":context, "spec":args.spec, "question":question, "keep":args.keep,
        "top_k":args.top_k, "endpoint":args.endpoint, "learn":!args.no_learn
    });
    // ponytail: chunks go one at a time, and top_k and duplicate sharing work per chunk; send them in parallel or
    // split on the server if large arrays need that.
    // An empty array still makes one request, so the server checks the question.
    let chunks = items
        .chunks(MAX_TRIAGE_ITEMS)
        .chain(items.is_empty().then_some(&[][..]));
    let client = args.remote.client()?;
    let mut merged = TriageResponse::default();
    let mut warnings = Vec::new();
    for (start, chunk) in (0..).step_by(MAX_TRIAGE_ITEMS).zip(chunks) {
        body["items"] = json!(chunk);
        let request = client.post(args.remote.at("/v1/triage")).json(&body);
        let response = serde_json::from_value(args.remote.send(request).await?)?;
        merge(&mut merged, &mut warnings, response, start);
    }
    merged.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    println!("{}", serde_json::to_string(&merged)?);

    Ok(0)
}

/// Appends the response for the chunk whose first index is `start`. It takes every field by name, so a new field
/// fails to compile here instead of staying at its default.
fn merge(
    merged: &mut TriageResponse,
    warnings: &mut Vec<String>,
    response: TriageResponse,
    start: usize,
) {
    let TriageResponse {
        kept,
        unsure,
        dropped,
        rejected,
        prefiltered,
        warning,
    } = response;
    for (all, items) in [
        (&mut merged.kept, kept),
        (&mut merged.unsure, unsure),
        (&mut merged.rejected, rejected),
    ] {
        all.extend(items.into_iter().map(|mut item| {
            item.index += start;
            item
        }));
    }
    merged
        .prefiltered
        .extend(prefiltered.into_iter().map(|index| index + start));
    merged.dropped += dropped;
    warnings.extend(warning);
}

async fn evaluate(mut args: EvaluateArgs) -> Result<i32> {
    args.remote.timeout_ms.get_or_insert(DECISION_TIMEOUT_MS);
    let cases = evaluate::parse(&stdin("JSONL cases from stdin; end with Ctrl-D")?)?;
    let client = args.remote.client()?;
    let mut observations = Vec::with_capacity(cases.len());
    for case in cases {
        let start = std::time::Instant::now();
        let response = args
            .remote
            .send(client.post(args.remote.at("/v1/triage")).json(
                &json!({"spec":args.spec,"endpoint":args.endpoint,"keep":args.keep,
                "items":[case.item],"context":case.context,"learn":false,"escalate":false}),
            ))
            .await
            .and_then(|body| Ok(serde_json::from_value::<TriageResponse>(body)?))
            .map_err(|e| format!("{e:#}"));
        observations.push(evaluate::Observation::new(case, start.elapsed(), response));
    }
    let report = evaluate::Report::from_observations(&observations);
    let code = if report.errors == 0 { 0 } else { 4 };
    println!(
        "{}",
        json!({"spec":args.spec,"endpoint":args.endpoint,"keep":args.keep,
        "report":report,"observations":observations})
    );

    Ok(code)
}

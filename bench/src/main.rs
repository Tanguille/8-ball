//! Benchmark 8-ball endpoints on fixed public cases. See docs/benchmark.md.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    fs,
    io::{self, BufRead as _, Read as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use parquet::{
    file::reader::{FileReader as _, SerializedFileReader},
    record::Field,
};
use serde_json::{Map, Value, json};

/// A yes/no gate over a public dataset. `yes` holds the labels where the answer is yes.
struct Task {
    spec: &'static str,
    repo: &'static str,
    sha: &'static str,
    paths: &'static [&'static str],
    field: &'static str,
    yes: &'static [i64],
}

// Pinned revisions, so that every run judges the same cases.
const TASKS: [Task; 3] = [
    Task {
        spec: "spam",
        repo: "ucirvine/sms_spam",
        sha: "cae486f927c250fe1d4a5b55f11357964ed1646c",
        paths: &["plain_text/train-00000-of-00001.parquet"],
        field: "sms",
        yes: &[1],
    },
    Task {
        spec: "positive",
        repo: "stanfordnlp/sst2",
        sha: "8d51e7e4887a4caaa95b3fbebbf53c0490b58bbb",
        paths: &["data/validation-00000-of-00001.parquet"],
        field: "sentence",
        yes: &[1],
    },
    Task {
        spec: "lost-card",
        repo: "PolyAI/banking77",
        sha: "1846984189f2bc0ac51c6fc3a600fa9e1714e0c6",
        // The test file alone has only 80 cases with the answer yes.
        paths: &[
            "data/train-00000-of-00001.parquet",
            "data/test-00000-of-00001.parquet",
        ],
        field: "text",
        yes: &[22, 41], // compromised_card, lost_or_stolen_card
    },
];

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Split {
    Test,
    Dev,
}

#[derive(Parser)]
struct Args {
    /// Cases per expected answer, per task. A task with fewer uses all it has.
    #[arg(long, default_value_t = 200)]
    per_side: usize,
    /// Each case belongs to one split by its id, so the two never share a case. Tune questions and
    /// policies on `dev`; report only `test`.
    #[arg(long, value_enum, default_value_t = Split::Test)]
    split: Split,
    /// Endpoints to run, from dev/config.toml, dev/bench.toml and `--config`.
    #[arg(long, value_delimiter = ',', default_value = "d3,rerank,chat,big")]
    endpoints: Vec<String>,
    /// Two endpoints: the first decides, the second answers its `unsure` cases. Skipped when one is not run.
    #[arg(long, value_delimiter = ',', default_value = "d3,big")]
    cascade: Vec<String>,
    /// The endpoint that the other rows compare with. Defaults to the last endpoint.
    #[arg(long)]
    reference: Option<String>,
    /// More TOML (endpoints, `requests_per_minute`) appended to the configuration.
    #[arg(long)]
    config: Vec<PathBuf>,
    /// Drop endpoints that fail their doctor probe (no logprobs, no access) instead of stopping.
    #[arg(long)]
    skip_unavailable: bool,
    /// Methods whose changes from `--baseline` are shown but never fail the run.
    #[arg(long, value_delimiter = ',')]
    report_only: Vec<String>,
    /// Fail if an endpoint exceeds the 1% call error limit. Still write the report and observations.
    #[arg(long)]
    require_reliable: bool,
    /// A summary.json of an earlier run: exit 1 if a task got worse by more than 1% of its cases.
    #[arg(long)]
    baseline: Option<PathBuf>,
    /// Directory for the dataset files, observations.json, summary.json and page.md.
    #[arg(long, default_value = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/bench"))]
    out: PathBuf,
}

/// Observations of one method, per task in `TASKS` order.
type Runs = Vec<Vec<Value>>;

/// The table rows: the endpoints, then the cascade, which reuses two endpoints' observations.
struct Methods {
    names: Vec<String>,
    /// The model file or id behind each endpoint, from `8ball doctor`.
    models: Vec<String>,
    reference: usize,
    /// Indices of the cascade's two endpoints.
    cascade: Option<(usize, usize)>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = Args::parse();
    fs::create_dir_all(&args.out)?;
    let dev = Path::new(env!("CARGO_MANIFEST_DIR")).join("../dev");
    let mut config = String::new();
    let base = [dev.join("config.toml"), dev.join("bench.toml")];
    for path in base.iter().chain(&args.config) {
        config += &fs::read_to_string(path).with_context(|| path.display().to_string())?;
        config += "\n";
    }

    // A new database for each run, so no answer comes from the cache.
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("bench.db");
    // The report for stdout. page.md gets the same text without the rows of excluded methods.
    let mut text = String::new();
    let (methods, runs) = {
        let server = Server::start(eightball()?, &config, &db)?;
        let doctor = doctor(&server.url).await?;
        args.endpoints = available(&args, &doctor, &mut text)?;
        let methods = methods(&args, &doctor)?;
        let runs = run(&server.url, &args, methods.cascade).await?;

        (methods, runs)
    };

    let saved: BTreeMap<_, BTreeMap<_, _>> = methods
        .names
        .iter()
        .zip(&runs)
        .map(|(name, by_task)| {
            (
                name,
                TASKS.iter().map(|task| task.spec).zip(by_task).collect(),
            )
        })
        .collect();
    fs::write(
        args.out.join("observations.json"),
        serde_json::to_string(&saved)?,
    )?;
    let excluded = excluded(&methods, &runs);
    let summary = summary(&methods, &runs, &args, &excluded);
    fs::write(
        args.out.join("summary.json"),
        serde_json::to_string_pretty(&summary)?,
    )?;
    // One flaky model must not hide the others on the published page, so the page leaves out its rows. Both the
    // page and the full report name it.
    if !excluded.is_empty() {
        writeln!(
            text,
            "Left off the published page, with errors on more than 1% of their cases: {}.\n",
            excluded.join(", ")
        )?;
    }
    let mut page = text.clone();
    report(&mut text, &methods, &runs, &[])?;
    report(&mut page, &methods, &runs, &excluded)?;
    // A baseline error comes after the tables are printed and the page is written, so the run still reports.
    // The result comes from the full comparison, so a regression of an excluded method still fails the run.
    let ok = args.baseline.as_ref().map_or(Ok(true), |path| {
        let baseline: Value = serde_json::from_str(&fs::read_to_string(path)?)?;
        compare(&mut page, &summary, &baseline, &args.report_only, &excluded)?;
        compare(&mut text, &summary, &baseline, &args.report_only, &[])
    });
    print!("{text}");
    fs::write(args.out.join("page.md"), page)?;
    ensure!(
        !args.require_reliable || excluded.is_empty(),
        "the 1% call error limit excludes: {}",
        excluded.join(", ")
    );
    ensure!(
        ok?,
        "a task got worse than the baseline by more than 1% of its cases"
    );

    Ok(())
}

/// The 8ball built next to this binary, so the benchmark measures this checkout, never an older install.
fn eightball() -> Result<Command> {
    let path = std::env::current_exe()?.with_file_name("8ball");
    ensure!(
        path.exists(),
        "{} not found; build with `cargo build --release -p cli -p bench`, then run target/release/bench",
        path.display()
    );
    let mut command = Command::new(path);
    // The private server needs no key, and doctor() sends none.
    command.env_remove("EIGHTBALL_API_KEY");

    Ok(command)
}

async fn doctor(url: &str) -> Result<Value> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?
        .get(format!("{url}/v1/doctor"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}

struct Server {
    child: std::process::Child,
    url: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(mut command: Command, config: &str, db: &Path) -> Result<Self> {
        let child = command
            .args([
                "serve",
                "--config-toml",
                config,
                "--listen",
                "127.0.0.1:0",
                "--db",
            ])
            .arg(db)
            .env("RUST_LOG", "info")
            .env_remove("EIGHTBALL_CONFIG")
            .stderr(Stdio::piped())
            .spawn()
            .context("start 8ball serve")?;
        // Built before the url is known, so Drop kills the child on every early return.
        let mut server = Self {
            child,
            url: String::new(),
        };
        let mut stderr = io::BufReader::new(server.child.stderr.take().context("server stderr")?);
        let (send, receive) = mpsc::channel();
        // Not joined: once Drop reaps the child, its stderr closes and the thread ends.
        thread::spawn(move || {
            let result = listening_url(&mut stderr);
            let _ = send.send(result);
            // Keep the child writable while doctor and evaluate run.
            let _ = io::copy(&mut stderr, &mut io::sink());
        });
        server.url = receive
            .recv_timeout(Duration::from_secs(10))
            .context("waiting for 8ball serve to announce its listening address")??;

        Ok(server)
    }
}

fn listening_url(stderr: &mut impl io::BufRead) -> Result<String> {
    let mut line = Vec::new();
    let mut last = String::new();
    loop {
        line.clear();
        if stderr.by_ref().take(4096).read_until(b'\n', &mut line)? == 0 {
            bail!("8ball serve exited before listening: {last}");
        }
        let message = String::from_utf8_lossy(&line);
        if let Some((_, address)) = message.split_once("listening on ")
            && let Ok(address) = address.trim().parse::<std::net::SocketAddrV4>()
            && address.ip().is_loopback()
            && address.port() != 0
        {
            return Ok(format!("http://{address}"));
        }
        if !message.trim().is_empty() {
            message.trim_end().clone_into(&mut last);
        }
    }
}

fn doctor_endpoint<'a>(doctor: &'a Value, name: &str) -> Option<&'a Value> {
    doctor["endpoints"]
        .as_array()?
        .iter()
        .find(|endpoint| endpoint["name"] == name)
}

/// The endpoints that passed their doctor probe. A model that cannot answer (no logprobs, no
/// access) fails here, before hundreds of cases; `--skip-unavailable` drops it with a note instead.
fn available(args: &Args, doctor: &Value, out: &mut String) -> Result<Vec<String>> {
    let mut kept = Vec::new();
    let mut skipped = 0_usize;
    for name in &args.endpoints {
        let endpoint = doctor_endpoint(doctor, name)
            .with_context(|| format!("endpoint {name} is not configured"))?;
        let error = [&endpoint["error"], &endpoint["probe"]["error"]]
            .into_iter()
            .find(|error| !error.is_null());
        match error {
            None => kept.push(name.clone()),
            Some(_) if args.skip_unavailable => skipped += 1,
            // bench-hosted.yaml greps for this text to retry a provider that is down.
            Some(error) => bail!("endpoint {name} failed its doctor probe: {error}"),
        }
    }
    // Only the count: the names of unavailable catalog entries do not belong on a public page.
    if skipped > 0 {
        writeln!(out, "Skipped {skipped} endpoint(s) that cannot answer.\n")?;
    }
    ensure!(!kept.is_empty(), "no endpoint passed its doctor probe");

    Ok(kept)
}

fn methods(args: &Args, doctor: &Value) -> Result<Methods> {
    let position = |name: &String| args.endpoints.iter().position(|endpoint| endpoint == name);
    // A cascade whose endpoint is not run (or was skipped) is left out.
    let cascade = match args.cascade.as_slice() {
        [first, second] => position(first).zip(position(second)),
        _ => bail!("--cascade takes two endpoints"),
    };
    let mut names = args.endpoints.clone();
    if let Some((first, second)) = cascade {
        names.push(format!(
            "{}, then {} for unsure",
            names[first], names[second]
        ));
    }
    let reference = match &args.reference {
        Some(name) => position(name).with_context(|| {
            format!("--reference {name} is not run (not in --endpoints, or skipped)")
        })?,
        None => args.endpoints.len() - 1,
    };
    let models = args
        .endpoints
        .iter()
        .map(|name| {
            doctor_endpoint(doctor, name)
                .and_then(|endpoint| endpoint["fingerprint"].as_str()?.rsplit('/').next())
                .unwrap_or_default()
                .to_owned()
        })
        .collect();

    Ok(Methods {
        names,
        models,
        reference,
        cascade,
    })
}

async fn run(url: &str, args: &Args, cascade_pair: Option<(usize, usize)>) -> Result<Vec<Runs>> {
    let mut runs: Vec<Runs> = vec![Vec::new(); args.endpoints.len()];
    for task in &TASKS {
        let mut lines = String::new();
        let cases = cases(task, args.per_side, args.split, &args.out).await?;
        for case in &cases {
            writeln!(lines, "{case}")?;
        }
        for (endpoint, by_task) in args.endpoints.iter().zip(&mut runs) {
            eprintln!("{} / {endpoint} ...", task.spec);
            let mut observations = evaluate(url, task.spec, endpoint, &lines)?;
            // Keep the text with each answer, so misses can be read in observations.json.
            for (observation, case) in observations.iter_mut().zip(&cases) {
                observation["item"] = case["item"].clone();
            }
            by_task.push(observations);
        }
    }
    if let Some((first, second)) = cascade_pair {
        let cascade = runs[first]
            .iter()
            .zip(&runs[second])
            .map(|(decider, fallback)| cascade(decider, fallback))
            .collect();
        runs.push(cascade);
    }

    Ok(runs)
}

async fn cases(task: &Task, per_side: usize, split: Split, cache: &Path) -> Result<Vec<Value>> {
    // SMS spam repeats some messages, so keep one case per trimmed text. Among rows with the same label, the
    // last one wins, which the pinned revision fixes. A text with both labels has no right answer: it is dropped.
    let mut rows: HashMap<String, (String, bool)> = HashMap::new();
    let mut conflicts = HashSet::new();
    for path in task.paths {
        read_rows(
            task,
            &download(task, path, cache).await?,
            &mut rows,
            &mut conflicts,
        )?;
    }
    rows.retain(|text, _| !conflicts.contains(text));
    // The id hashes the raw text; sorting by it gives a fixed sample that no one picked by hand.
    let mut all: Vec<_> = rows
        .into_iter()
        .map(|(item, (raw, keep))| (domain::verdict::short_hash(&raw), item, keep))
        .filter(|(id, _, _)| is_test(id) == (split == Split::Test))
        .collect();
    all.sort_unstable();
    let side = |keep: bool| all.iter().filter(move |case| case.2 == keep).take(per_side);

    Ok(side(true)
        .chain(side(false))
        .map(|(id, item, keep)| json!({"id": id, "item": item, "expected_keep": keep}))
        .collect())
}

/// Half of the ids start with an even hex digit: those cases form the test split.
fn is_test(id: &str) -> bool {
    id.chars()
        .next()
        .and_then(|c| c.to_digit(16))
        .is_some_and(|digit| digit % 2 == 0)
}

async fn download(task: &Task, path: &str, cache: &Path) -> Result<PathBuf> {
    let file = cache.join(format!(
        "{}-{}-{}",
        task.repo.replace('/', "__"),
        &task.sha[..12],
        path.replace('/', "__")
    ));
    if !file.exists() {
        let url = format!(
            "https://huggingface.co/datasets/{}/resolve/{}/{path}",
            task.repo, task.sha
        );
        // A killed write leaves only the .part file, never a short file that later runs trust.
        let part = file.with_extension("part");
        fs::write(
            &part,
            reqwest::get(url).await?.error_for_status()?.bytes().await?,
        )?;
        fs::rename(&part, &file)?;
    }

    Ok(file)
}

fn read_rows(
    task: &Task,
    file: &Path,
    rows: &mut HashMap<String, (String, bool)>,
    conflicts: &mut HashSet<String>,
) -> Result<()> {
    for row in SerializedFileReader::new(fs::File::open(file)?)?.get_row_iter(None)? {
        let (mut text, mut label) = (None, None);
        for (name, value) in row?.get_column_iter() {
            match value {
                Field::Str(value) if name == task.field => text = Some(value.clone()),
                Field::Long(value) if name == "label" => label = Some(*value),
                _ => {}
            }
        }
        let (Some(text), Some(label)) = (text, label) else {
            bail!("{}: row without {} or label", task.repo, task.field);
        };
        let keep = task.yes.contains(&label);
        let key = text.trim().to_owned();
        if rows.get(&key).is_some_and(|(_, seen)| *seen != keep) {
            conflicts.insert(key.clone());
        }
        rows.insert(key, (text, keep));
    }

    Ok(())
}

fn evaluate(url: &str, spec: &str, endpoint: &str, lines: &str) -> Result<Vec<Value>> {
    let mut child = eightball()?
        .env("EIGHTBALL_URL", url)
        .args(["evaluate", "--spec", spec, "--endpoint", endpoint])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // evaluate reads all of stdin before it prints, so writing first cannot deadlock.
    child
        .stdin
        .take()
        .context("stdin")?
        .write_all(lines.as_bytes())?;
    let output = child.wait_with_output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        matches!(output.status.code(), Some(0 | 4)),
        "8ball evaluate {spec} {endpoint} failed: {stderr}"
    );
    let mut output: Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("8ball evaluate {spec} {endpoint}: {stderr}"))?;
    // The answer cache is keyed by model, not endpoint: a cached answer would fake the time.
    ensure!(
        output["report"]["cached"] == 0,
        "{spec} {endpoint}: cached answers; give each endpoint its own model"
    );

    match output["observations"].take() {
        Value::Array(observations) => Ok(observations),
        _ => bail!("{spec} {endpoint}: no observations"),
    }
}

/// The first endpoint decides; its unsure cases go to the second. The time is the sum of both calls.
/// evaluate keeps the input order, so both lists line up.
fn cascade(first: &[Value], second: &[Value]) -> Vec<Value> {
    first
        .iter()
        .zip(second)
        .map(|(decider, fallback)| {
            if verdict(decider) != "unsure" {
                return decider.clone();
            }
            let total = elapsed(decider) + elapsed(fallback);
            let mut fallback = fallback.clone();
            fallback["elapsed_ms"] = json!(total);
            fallback
        })
        .collect()
}

fn verdict(observation: &Value) -> &str {
    observation["decision"]["verdict"]
        .as_str()
        .filter(|_| observation["error"].is_null())
        .unwrap_or("error")
}

fn elapsed(observation: &Value) -> f64 {
    observation["elapsed_ms"].as_f64().unwrap_or_default()
}

#[derive(Default)]
struct Score {
    total: u32,
    decided: u32,
    correct: u32,
    errors: u32,
    elapsed_ms: f64,
}

impl Score {
    fn of<'a>(observations: impl IntoIterator<Item = &'a Value>) -> Self {
        let mut score = Self::default();
        for observation in observations {
            score.total += 1;
            score.elapsed_ms += elapsed(observation);
            score.correct += u32::from(correct(observation));
            match verdict(observation) {
                "error" => score.errors += 1,
                "unsure" => {}
                _ => score.decided += 1,
            }
        }

        score
    }

    fn share(&self) -> f64 {
        f64::from(self.decided) / f64::from(self.total)
    }

    /// "-" when nothing was decided, so 0 of 0 does not read as 0% accurate.
    fn accuracy_text(&self) -> String {
        if self.decided == 0 {
            "-".into()
        } else {
            format!(
                "{:.1}%",
                100.0 * f64::from(self.correct) / f64::from(self.decided)
            )
        }
    }

    fn mean_ms(&self) -> f64 {
        self.elapsed_ms / f64::from(self.total)
    }
}

/// Decided and right. `unsure` and errors count as not correct.
fn correct(observation: &Value) -> bool {
    !matches!(verdict(observation), "unsure" | "error")
        && observation["would_keep"] == observation["expected_keep"]
}

/// Mean of `first - second` over paired cases, with a 95% bootstrap interval.
// ponytail: xorshift instead of a rand dependency; 2000 resamples are plenty for a 95% interval.
fn paired_difference(first: &[bool], second: &[bool]) -> (f64, f64, f64) {
    let count = first.len();
    let mean = |indices: &mut dyn Iterator<Item = usize>| {
        let sum: i32 = indices
            .map(|i| i32::from(first[i]) - i32::from(second[i]))
            .sum();
        f64::from(sum) / f64::from(u32::try_from(count).expect("case count fits u32"))
    };
    let observed = mean(&mut (0..count));
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut samples: Vec<f64> = (0..2000)
        .map(|_| {
            mean(&mut (0..count).map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                usize::try_from(state % count as u64).expect("index fits usize")
            }))
        })
        .collect();
    samples.sort_by(f64::total_cmp);

    (observed, samples[50], samples[1949])
}

/// Accuracy on the `percent` of cases the method is most sure of, deciding every one of
/// them by the larger probability. Methods with other bands then compare at the same coverage.
fn accuracy_at(observations: &[&Value], percent: usize) -> f64 {
    let mut ranked: Vec<(f64, bool)> = observations
        .iter()
        .map(|observation| {
            let yes = observation["decision"]["probabilities"]["yes"].as_f64();
            // An error ranks last and counts as wrong.
            yes.map_or((-1.0, false), |yes| {
                (
                    yes.max(1.0 - yes),
                    (yes >= 0.5) == observation["expected_keep"].as_bool().unwrap_or_default(),
                )
            })
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0));
    let kept = (ranked.len() * percent).div_ceil(100);
    let right = ranked.iter().take(kept).filter(|(_, right)| *right).count();
    let count = |value: usize| f64::from(u32::try_from(value).expect("count fits u32"));

    count(right) / count(kept)
}

/// Writes the tables and the footer, without the rows and errors of the methods in `excluded`. The reference row
/// always stays, because every other row is compared with it.
fn report(out: &mut String, methods: &Methods, runs: &[Runs], excluded: &[String]) -> Result<()> {
    let shown =
        |index: usize| index == methods.reference || !excluded.contains(&methods.names[index]);
    let label = |index: usize| {
        let name = &methods.names[index];
        methods
            .models
            .get(index)
            .map_or_else(|| name.clone(), |model| format!("{name} ({model})"))
    };
    let pooled: Vec<Vec<&Value>> = runs
        .iter()
        .map(|by_task| by_task.iter().flatten().collect())
        .collect();
    let totals: Vec<Score> = pooled
        .iter()
        .map(|obs| Score::of(obs.iter().copied()))
        .collect();
    let flags: Vec<Vec<bool>> = pooled
        .iter()
        .map(|obs| obs.iter().copied().map(correct).collect())
        .collect();
    let reference = methods.reference;
    let reference_ms = totals[reference].mean_ms();
    let short = &methods.names[reference];
    writeln!(
        out,
        "| Method | Decided | Wrong | Accuracy of decided | Correct of all | Correct vs {short} (95% CI) | Accuracy at 90% coverage | Mean time | Speed vs {short} |"
    )?;
    writeln!(out, "|{}", " --- |".repeat(9))?;
    for (index, score) in totals.iter().enumerate().filter(|(index, _)| shown(*index)) {
        let versus = if index == reference {
            "reference".to_owned()
        } else {
            let (mean, low, high) = paired_difference(&flags[index], &flags[reference]);
            format!(
                "{:+.1} ({:+.1} to {:+.1})",
                100.0 * mean,
                100.0 * low,
                100.0 * high
            )
        };
        writeln!(
            out,
            "| {} | {:.0}% | {} | {} | {:.1}% | {versus} | {:.1}% | {:.0} ms | {:.1}x |",
            label(index),
            100.0 * score.share(),
            score.decided - score.correct,
            score.accuracy_text(),
            100.0 * f64::from(score.correct) / f64::from(score.total),
            100.0 * accuracy_at(&pooled[index], 90),
            score.mean_ms(),
            reference_ms / score.mean_ms()
        )?;
    }
    writeln!(out, "\nPer task, accuracy of decided (decided share):\n")?;
    writeln!(
        out,
        "| Method | {} |",
        TASKS.map(|task| task.spec).join(" | ")
    )?;
    writeln!(out, "| --- |{}", " --- |".repeat(TASKS.len()))?;
    for (index, by_task) in runs.iter().enumerate().filter(|(index, _)| shown(*index)) {
        let cells: Vec<_> = by_task
            .iter()
            .map(Score::of)
            .map(|score| format!("{} ({:.0}%)", score.accuracy_text(), 100.0 * score.share()))
            .collect();
        writeln!(out, "| {} | {} |", label(index), cells.join(" | "))?;
    }
    let sizes: Vec<_> = runs[0]
        .iter()
        .zip(&TASKS)
        .map(|(obs, task)| {
            let yes = obs
                .iter()
                .filter(|observation| observation["expected_keep"] == true)
                .count();
            format!("{} {yes}/{}", task.spec, obs.len() - yes)
        })
        .collect();
    // The cascade reuses endpoint observations, so its errors are already counted. A shown cascade has
    // shown endpoints.
    let errors: u32 = totals[..methods.models.len()]
        .iter()
        .enumerate()
        .filter(|(index, _)| shown(*index))
        .map(|(_, score)| score.errors)
        .sum();
    writeln!(
        out,
        "\n{} cases per method (yes/no: {}), {errors} errors. Hardware: {}.",
        totals[0].total,
        sizes.join(", "),
        hardware()
    )?;

    Ok(())
}

/// Counts per method and task, for a later run's `--baseline`.
fn summary(methods: &Methods, runs: &[Runs], args: &Args, excluded: &[String]) -> Value {
    let rows: Map<String, Value> = methods
        .names
        .iter()
        .zip(runs)
        .map(|(name, by_task)| {
            let tasks: Map<String, Value> = TASKS
                .iter()
                .zip(by_task)
                .map(|(task, obs)| {
                    let score = Score::of(obs);
                    (task.spec.to_owned(), json!({"cases": score.total, "decided": score.decided, "wrong": score.decided - score.correct, "errors": score.errors}))
                })
                .collect();
            (name.clone(), Value::Object(tasks))
        })
        .collect();

    json!({
        "per_side": args.per_side,
        "split": args.split.to_possible_value().expect("no skipped variants").get_name(),
        "methods": rows,
        "excluded": excluded,
        "publish": publish(methods, excluded),
    })
}

/// Whether dev/publish-bench.sh replaces the page: d3, the anchor of every run, is not excluded, and at least 2
/// methods are left. The CPU and matrix runs do not use --require-reliable, so the error limit can leave d3
/// alone; then the page keeps its old numbers. The 27b run fails first through --require-reliable.
fn publish(methods: &Methods, excluded: &[String]) -> bool {
    !excluded.iter().any(|name| name == "d3") && methods.names.len() - excluded.len() >= 2
}

/// Methods with errors on more than 1% of their cases, which page.md leaves out. A cascade
/// goes when either of its endpoints goes, never for its own errors.
fn excluded(methods: &Methods, runs: &[Runs]) -> Vec<String> {
    let mut bad: Vec<bool> = runs[..methods.models.len()]
        .iter()
        .map(|by_task| {
            let score = Score::of(by_task.iter().flatten());
            score.errors * 100 > score.total
        })
        .collect();
    if let Some((first, second)) = methods.cascade {
        bad.push(bad[first] || bad[second]);
    }

    methods
        .names
        .iter()
        .zip(bad)
        .filter(|(_, bad)| *bad)
        .map(|(name, _)| name.clone())
        .collect()
}

/// Writes how each method and task changed from `baseline`. A task regresses when its wrong
/// count rises, or its decided count drops, by more than 1% of its cases (at least 1 case):
/// CPU and GPU builds can flip a borderline verdict. Returns false on a regression. The methods in
/// `excluded` are left out, also from the result.
fn compare(
    out: &mut String,
    summary: &Value,
    baseline: &Value,
    report_only: &[String],
    excluded: &[String],
) -> Result<bool> {
    ensure!(
        summary["per_side"] == baseline["per_side"] && summary["split"] == baseline["split"],
        "the baseline used another --per-side or --split"
    );
    let mut ok = true;
    writeln!(out, "\nCompared with the baseline (decided, wrong):\n")?;
    writeln!(out, "| Method | Task | Decided | Wrong | Result |")?;
    writeln!(out, "| --- | --- | --- | --- | --- |")?;
    for (name, tasks) in summary["methods"].as_object().into_iter().flatten() {
        if excluded.contains(name) {
            continue;
        }
        for (task, now) in tasks.as_object().into_iter().flatten() {
            let before = &baseline["methods"][name][task];
            let count = |value: &Value, key: &str| value[key].as_i64().unwrap_or_default();
            if before.is_null() {
                writeln!(
                    out,
                    "| {name} | {task} | {} | {} | new |",
                    count(now, "decided"),
                    count(now, "wrong")
                )?;
                continue;
            }
            let margin = (count(now, "cases") + 99) / 100;
            let decided = count(now, "decided") - count(before, "decided");
            let wrong = count(now, "wrong") - count(before, "wrong");
            let worse = wrong > margin || -decided > margin;
            let result = if worse && report_only.contains(name) {
                "worse (report only)"
            } else if worse {
                ok = false;
                "**regressed**"
            } else if wrong < -margin || decided > margin {
                "improved"
            } else {
                "same"
            };
            writeln!(
                out,
                "| {name} | {task} | {} ({decided:+}) | {} ({wrong:+}) | {result} |",
                count(now, "decided"),
                count(now, "wrong")
            )?;
        }
    }

    Ok(ok)
}

fn hardware() -> String {
    let cpu = fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|info| {
            let line = info.lines().find(|line| line.starts_with("model name"))?;
            Some(line.split_once(':')?.1.trim().to_owned())
        })
        .unwrap_or_else(|| "unknown CPU".into());
    // None when lspci cannot run: like dev/models.sh, that keeps GPU offload.
    let gpus: Option<Vec<_>> = Command::new("lspci").output().ok().map(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                let line = line.to_lowercase();
                // A virtual display adapter (CI runners) has no GPU behind it, as in dev/models.sh.
                ["vga", "display", "3d controller"]
                    .iter()
                    .any(|kind| line.contains(kind))
                    && ![
                        "hyper-v", "virtual", "virtio", "qxl", "vmware", "bochs", "cirrus",
                    ]
                    .iter()
                    .any(|kind| line.contains(kind))
            })
            .filter_map(|line| Some(line.split_once(": ")?.1.to_owned()))
            .collect()
    });
    let gpu = match &gpus {
        None => "unknown GPU".into(),
        Some(gpus) if gpus.is_empty() => "no GPU".into(),
        Some(gpus) => gpus.join("; "),
    };
    // dev/models.sh runs on the CPU without a GPU, whatever EIGHTBALL_DEV_NGL says.
    let offload =
        if Path::new("/dev/dri").exists() && gpus.as_ref().is_none_or(|gpus| !gpus.is_empty()) {
            let layers = std::env::var("EIGHTBALL_DEV_NGL").unwrap_or_else(|_| "all".into());
            format!("GPU offload {layers} layers")
        } else {
            "CPU only".into()
        };

    format!("{cpu}, {gpu}, {offload}")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn startup_failure_reports_child_stderr() {
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "echo invalid-config >&2; echo >&2; exit 1", "--"]);
        let error = super::Server::start(command, "", std::path::Path::new("unused"))
            .err()
            .expect("the child exited before listening");
        assert!(format!("{error:#}").contains("invalid-config"));
    }

    #[test]
    fn missing_eightball_names_the_bench_binary_that_finds_it() {
        // The test binary lives in deps/, where cargo puts no unhashed 8ball.
        let error = super::eightball().expect_err("no 8ball next to the test binary");
        // A debug bench looks in target/debug, which the release build never fills.
        assert!(format!("{error}").contains("then run target/release/bench"));
    }

    #[test]
    fn paired_difference_is_zero_for_equal_methods_and_brackets_a_real_gap() {
        let same = [true, false, true, true];
        assert_eq!(super::paired_difference(&same, &same), (0.0, 0.0, 0.0));
        let better: Vec<_> = (0..200).map(|i| i % 10 != 0).collect();
        let worse: Vec<_> = (0..200).map(|i| i % 5 != 0).collect();
        let (mean, low, high) = super::paired_difference(&better, &worse);
        assert!((mean - 0.1).abs() < 1e-9);
        assert!(low > 0.0 && low < mean && mean < high);
    }

    #[test]
    fn accuracy_at_keeps_the_most_sure_cases() {
        let case = |yes: f64, keep: bool| json!({"decision": {"probabilities": {"yes": yes}}, "expected_keep": keep});
        // Sure and right, sure and right, unsure and wrong, error.
        let cases = [
            case(0.99, true),
            case(0.02, false),
            case(0.55, false),
            json!({"error": "x"}),
        ];
        let refs: Vec<_> = cases.iter().collect();
        assert!((super::accuracy_at(&refs, 50) - 1.0).abs() < 1e-9);
        assert!((super::accuracy_at(&refs, 100) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn compare_allows_one_percent_and_flags_more() {
        let run = |decided: u32, wrong: u32| {
            json!({"per_side": 100, "split": "test",
                "methods": {"d3": {"spam": {"cases": 200, "decided": decided, "wrong": wrong}}}})
        };
        let baseline = run(180, 4);
        let compare = |run: &_, report_only: &[String]| {
            super::compare(&mut String::new(), run, &baseline, report_only, &[])
        };
        // 1% of 200 cases is 2.
        assert!(compare(&run(178, 6), &[]).unwrap());
        assert!(!compare(&run(180, 7), &[]).unwrap());
        assert!(!compare(&run(177, 4), &[]).unwrap());
        assert!(compare(&run(180, 7), &["d3".into()]).unwrap());
        // The page render leaves an excluded method out, regression included.
        let mut page = String::new();
        assert!(super::compare(&mut page, &run(180, 7), &baseline, &[], &["d3".into()]).unwrap());
        assert!(!page.contains("| d3 |"));
        let other_size = json!({"per_side": 200, "split": "test", "methods": {}});
        assert!(compare(&other_size, &[]).is_err());
    }

    #[test]
    fn publish_needs_d3_and_two_methods() {
        let methods = super::Methods {
            names: ["d3", "bad", "cascade"].map(String::from).to_vec(),
            models: ["m", "n"].map(String::from).to_vec(),
            reference: 0,
            cascade: Some((0, 1)),
        };
        let publish = |excluded: &[&str]| {
            super::publish(
                &methods,
                &excluded
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<Vec<_>>(),
            )
        };
        assert!(publish(&[]) && publish(&["bad"]));
        assert!(!publish(&["d3"]) && !publish(&["bad", "cascade"]));
    }

    #[test]
    fn excluded_takes_endpoints_over_one_percent_errors_and_their_cascade() {
        // One task of 100 cases, of which `errors` failed.
        let run = |errors: usize| {
            let case =
                |i| json!({"decision": {"verdict": "yes"}, "error": (i < errors).then_some("x")});
            vec![(0..100).map(case).collect()]
        };
        let methods = |cascade| super::Methods {
            names: ["d3", "bad", "edge", "cascade"].map(String::from).to_vec(),
            models: vec![String::new(); 3],
            reference: 0,
            cascade: Some(cascade),
        };
        // 1% of errors is allowed, and a cascade never goes for its own errors.
        let runs = [run(0), run(2), run(1), run(50)];
        assert_eq!(super::excluded(&methods((0, 2)), &runs), ["bad"]);
        assert_eq!(super::excluded(&methods((0, 1)), &runs), ["bad", "cascade"]);
    }

    #[test]
    fn report_leaves_out_the_rows_and_errors_of_excluded_methods() {
        let case = |error: Option<&str>| json!({"decision": {"verdict": "yes"}, "would_keep": true, "expected_keep": true, "elapsed_ms": 1.0, "error": error});
        let methods = super::Methods {
            names: ["d3", "bad"].map(String::from).to_vec(),
            models: ["m", "n"].map(String::from).to_vec(),
            reference: 0,
            cascade: None,
        };
        let runs = [vec![vec![case(None)]], vec![vec![case(Some("x"))]]];
        let mut out = String::new();
        super::report(&mut out, &methods, &runs, &["bad".into()]).unwrap();
        assert_eq!(out.matches("| d3 (m) |").count(), 2);
        assert!(!out.contains("| bad (n) |") && out.contains(", 0 errors."));
        // An excluded reference keeps its row, because the other rows are compared with it.
        let mut out = String::new();
        let reference = super::Methods {
            reference: 1,
            ..methods
        };
        super::report(&mut out, &reference, &runs, &["bad".into()]).unwrap();
        assert_eq!(out.matches("| bad (n) |").count(), 2);
    }

    #[test]
    fn splits_are_disjoint_halves() {
        let test: Vec<_> = "0123456789abcdef"
            .chars()
            .map(|c| super::is_test(&c.to_string()))
            .collect();
        assert_eq!(test.iter().filter(|t| **t).count(), 8);
        assert!(super::is_test("a1") && !super::is_test("b1"));
    }
}

use domain::config::Config;

const MINIMAL: &str = "default = 'd3'\n[endpoints.d3]\nurl = 'http://h:1/v1/'\n";
const TWO_ENDPOINTS: &str =
    "default = 'd3'\n[endpoints.d3]\nurl = 'http://h:1'\n[endpoints.big]\nurl = 'http://h:2'\n";

#[test]
fn minimal_config_takes_the_defaults() {
    let config = Config::parse(MINIMAL, "test").unwrap();
    assert_eq!(config.endpoints["d3"].url, "http://h:1");
    assert_eq!(config.retention_days, 90);
    let learning = config.learning;
    assert!(learning.report && learning.remember && learning.ad_hoc);
    assert!((learning.explore - 0.05).abs() < 1e-9);
    assert_eq!(learning.recalibrate_after, 20);
}

#[test]
fn rejects_invalid_configs() {
    let mut cases = vec![
        (format!("{MINIMAL}colour = 'red'\n"), "colour"),
        (
            MINIMAL.replace("default = 'd3'", "default = 'nope'"),
            "nope",
        ),
        (
            format!("{MINIMAL}\n[specs.Bad_Name]\ntype = 'noul'\ninstructions = 'x'\n"),
            "Bad_Name",
        ),
        (
            format!("{MINIMAL}\n[specs.s]\ntype = 'noul'\ninstructions = 'x'\nendpont = 'd3'\n"),
            "spec s: unknown field endpont",
        ),
        (format!("{MINIMAL}kind = 'logprob'\n"), "model"),
        (format!("{MINIMAL}[learning]\ncolour = 1\n"), "colour"),
        (
            format!("{TWO_ENDPOINTS}[escalation]\nendpoint = 'nope'\n"),
            "escalation: unknown endpoint nope",
        ),
        (
            format!("{TWO_ENDPOINTS}[escalation]\nendpoint = 'd3'\n"),
            "is the default endpoint",
        ),
        (
            format!("{TWO_ENDPOINTS}[escalation]\nendpoint = 'big'\nper_minute = 0\n"),
            "nonzero",
        ),
        (
            format!("{TWO_ENDPOINTS}[escalation]\nendpoint = 'big'\nmargin = 0.2\n"),
            "margin",
        ),
    ];
    cases.extend(
        ["concurrency", "timeout_secs", "requests_per_minute"]
            .map(|field| (format!("{MINIMAL}{field} = 0\n"), "nonzero")),
    );
    cases.extend(["1.5", "-0.1", "nan"].map(|explore| {
        (
            format!("{MINIMAL}[learning]\nexplore = {explore}\n"),
            "learning.explore must be between 0 and 1",
        )
    }));
    cases.extend([0, 1].map(|maximum| {
        (
            format!("{MINIMAL}max_state_chars = {maximum}\n"),
            "max_state_chars must be at least 2",
        )
    }));
    for (text, expected) in cases {
        let error = Config::parse(&text, "test").unwrap_err().to_string();
        assert!(error.contains(expected), "{text}: {error}");
    }
}

#[test]
fn spec_parses() {
    let endpoint_config = Config::parse(&format!("{MINIMAL}\n[specs.team]\ntype = 'choice'\ninstructions = 'Which team?'\ncriteria = {{ billing = '', shipping = 'Parcels' }}\n"), "test").unwrap();
    assert_eq!(
        endpoint_config.specs["team"].kind.labels(),
        ["billing", "shipping"]
    );
}

#[test]
fn learning_overrides() {
    let learning = Config::parse(
        &format!("{MINIMAL}[learning]\nexplore = 0.0\nad_hoc = false\n"),
        "test",
    )
    .unwrap()
    .learning;
    assert!(learning.explore.abs() < 1e-9);
    assert!(!learning.ad_hoc);
}

/// The CLI prints errors with `{e:#}`, which appends the source; the message must not repeat it.
#[test]
fn read_error_prints_the_io_error_once() {
    let error = Config::load(std::path::Path::new("/nonexistent/8ball.toml")).unwrap_err();
    assert_eq!(error.to_string(), "cannot read /nonexistent/8ball.toml");
    assert!(std::error::Error::source(&error).is_some());
}

#[test]
fn escalation_parses_with_default_budget() {
    let config = Config::parse(
        &format!("{TWO_ENDPOINTS}[escalation]\nendpoint = 'big'\n"),
        "test",
    )
    .unwrap();
    let escalation = config.escalation.unwrap();
    assert_eq!(escalation.endpoint, "big");
    assert_eq!(escalation.per_minute.get(), 30);
}

#[test]
fn spec_escalate_parses() {
    let spec = |extra: &str| {
        Config::parse(
            &format!("{MINIMAL}\n[specs.s]\ntype = 'noul'\ninstructions = 'x'\n{extra}"),
            "test",
        )
        .unwrap()
        .specs["s"]
            .escalate
    };
    assert_eq!(spec("escalate = false\n"), Some(false));
    assert_eq!(spec(""), None);
}

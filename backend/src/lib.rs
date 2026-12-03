use std::{num::NonZeroUsize, sync::Arc, time::Duration};

use reqwest::{Client, Error, RequestBuilder, StatusCode};
use serde_json::Value;
use tokio::{
    sync::{Mutex, Semaphore},
    time::Instant,
};

use domain::config::{BackendKind, EndpointConfig};

pub mod embed;
mod logprob;
mod rerank;
mod systemone;

pub struct Endpoint {
    name: String,
    config: EndpointConfig,
    api_key: Option<String>,
    client: Client,
    /// The last detected info and when it was detected.
    info: Mutex<Option<(Instant, Arc<Info>)>>,
    /// The earliest time for the next request under `requests_per_minute`.
    next_request: Mutex<Instant>,
}

// Decision models answer in under 1 s; 20 s only absorbs a cold model load. It bounds one HTTP attempt once the call
// has a slot (see `EndpointConfig::timeout_secs`). It does not wrap `info()`, so endpoint detection is bounded only by
// its 5 s GETs and by the deadline of the request.
const DECISION_TIMEOUT: Duration = Duration::from_secs(20);
// A new model behind the same URL gets its own fingerprint, and so its own cache and calibration, within this time.
// Only /props shows a new model: an endpoint without it keeps its first identity, at the cost of one GET a minute.
const INFO_TTL: Duration = Duration::from_secs(60);
// A 429 that asks for a longer wait fails at once instead of holding the caller that long.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(10);
// The shortest wait before a retry, so that `Retry-After: 0` cannot spin.
const MIN_RETRY: Duration = Duration::from_secs(1);

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct BackendError(pub String);

impl From<Error> for BackendError {
    /// reqwest's message leaves out its causes, such as "Connection refused", so this joins them in.
    fn from(error: Error) -> Self {
        let causes = std::iter::successors(Some(&error as &dyn std::error::Error), |cause| {
            cause.source()
        });

        Self(
            causes
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(": "),
        )
    }
}

/// llama.cpp answers 503 while it loads a model, and a proxy or hosted gateway answers 502 while its upstream restarts.
/// Both serve the request soon.
const fn answers_soon(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE
    )
}

impl Endpoint {
    #[must_use]
    pub fn new(name: &str, config: &EndpointConfig, api_key: Option<String>) -> Self {
        Self {
            name: name.into(),
            config: config.clone(),
            api_key,
            client: Client::new(),
            info: Mutex::new(None),
            next_request: Mutex::new(Instant::now()),
        }
    }

    /// Detects the endpoint, again once `INFO_TTL` has passed.
    // ponytail: callers wait on one lock while a refresh runs (at most 5 s per GET); fine at one refresh a minute.
    pub async fn info(&self) -> Result<Arc<Info>, BackendError> {
        let mut slot = self.info.lock().await;
        let previous = match slot.as_ref() {
            Some((detected_at, info)) if detected_at.elapsed() < INFO_TTL => {
                return Ok(info.clone());
            }
            other => other.map(|(_, info)| info.clone()),
        };
        let info = match (self.detect(previous.is_some()).await, previous) {
            // Reuse the old value while nothing changed, so requests in flight and new ones share one semaphore.
            (Ok(detected), Some(previous)) if previous.same_identity(&detected) => previous,
            (Ok(detected), _) => Arc::new(detected),
            // A failed refresh keeps the last identity. A dead backend still fails the request that follows.
            (Err(_), Some(previous)) => previous,
            (Err(e), None) => return Err(e),
        };
        *slot = Some((Instant::now(), info.clone()));
        drop(slot);

        Ok(info)
    }

    async fn get_info_json(&self, path: &str) -> Result<Value, Error> {
        let request = self
            .client
            .get(format!("{}{path}", self.config.url))
            .timeout(Duration::from_secs(5));

        authed(request, self.api_key.as_deref())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }

    /// Takes the permit from the `info` that `ask` fetched, so each call does not lock `Endpoint::info` again.
    async fn post_json(
        &self,
        info: &Info,
        path: &str,
        mut body: Value,
    ) -> Result<Value, BackendError> {
        if let Some(model) = &self.config.model {
            body["model"] = model.as_str().into();
        }
        let timeout = self
            .config
            .timeout_secs
            .map_or(DECISION_TIMEOUT, |secs| Duration::from_secs(secs.get()));
        let timed_out = |error: Error| {
            if error.is_timeout() {
                BackendError(format!("timed out after {timeout:?}"))
            } else {
                error.into()
            }
        };
        let mut retried = false;
        let (status, text) = loop {
            self.pace().await;
            let permit = info.permits.acquire().await.expect("never closed");
            let request = self
                .client
                .post(format!("{}{path}", self.config.url))
                .json(&body)
                .timeout(timeout);
            let response = authed(request, self.api_key.as_deref())
                .send()
                .await
                .map_err(timed_out)?;
            let status = response.status();
            // An HTTP-date counts as too long: reading it would need a date crate.
            let retry_after =
                response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .map_or(MIN_RETRY, |value| {
                        value
                            .to_str()
                            .ok()
                            .and_then(|text| text.trim().parse().ok())
                            .map_or(Duration::MAX, Duration::from_secs)
                            .max(MIN_RETRY)
                    });
            let text = response.text().await.map_err(timed_out)?;
            drop(permit);
            // One retry: a short 429 after its wait, and a 502 or 503, which a hosted gateway may answer from another upstream the next time.
            let wait = match status {
                StatusCode::TOO_MANY_REQUESTS if retry_after <= MAX_RETRY_AFTER => {
                    Some(retry_after)
                }
                status if answers_soon(status) => Some(MIN_RETRY),
                _ => None,
            };
            match wait {
                Some(wait) if !retried => {
                    retried = true;
                    tokio::time::sleep(wait).await;
                }
                _ => break (status, text),
            }
        };
        if !status.is_success() {
            let hint = if status == StatusCode::NOT_IMPLEMENTED {
                "; not a decision model"
            } else {
                ""
            };

            return Err(http_error(status, &text, hint));
        }

        serde_json::from_str(&text)
            .map_err(|e| http_error(status, &text, &format!("; not JSON: {e}")))
    }

    /// Waits for this request's turn under `requests_per_minute`.
    async fn pace(&self) {
        let Some(per_minute) = self.config.requests_per_minute else {
            return;
        };
        let mut next = self.next_request.lock().await;
        let start = (*next).max(Instant::now());
        *next = start + Duration::from_secs(60) / per_minute.get();
        drop(next);
        tokio::time::sleep_until(start).await;
    }

    async fn detect(&self, refresh: bool) -> Result<Info, BackendError> {
        let properties = match self.get_info_json("/props").await {
            Ok(properties) => properties,
            // Without /props the fingerprint falls back to the model id, which would switch caches; keep the old one. A
            // server that is down, slow or still loading serves /props soon, so do not cache the fallback.
            Err(e)
                if refresh
                    || e.is_connect()
                    || e.is_timeout()
                    || e.status().is_some_and(answers_soon) =>
            {
                return Err(e.into());
            }
            Err(_) => Value::Null,
        };
        let mut models = Value::Null;
        let kind = if let Some(kind) = self.config.kind {
            kind
        } else {
            models = self.get_info_json("/v1/models").await.map_err(|e| {
                BackendError(format!(
                    "cannot detect kind of {}: {}; set kind in config",
                    self.name,
                    BackendError::from(e)
                ))
            })?;
            let data = models["data"].as_array().map_or(&[][..], Vec::as_slice);
            // A hosted catalog lists the endpoints that each model serves.
            let served = |endpoint: &str| {
                data.iter().any(|model| {
                    model["id"].as_str() == self.config.model.as_deref()
                        && model["endpoints"]
                            .as_array()
                            .is_some_and(|endpoints| endpoints.iter().any(|e| e == endpoint))
                })
            };
            if served("decisions") {
                BackendKind::Decisions
            } else if served("chat/completions") {
                BackendKind::Logprob
            } else if data.iter().any(|model| {
                model["architecture"]["output_modalities"]
                    .as_array()
                    .is_some_and(|modes| modes.iter().any(|mode| mode == "decisions"))
            }) {
                BackendKind::Systemone
            } else if self.config.model.is_some()
                && data.iter().any(|model| model.get("architecture").is_some())
            {
                BackendKind::Logprob
            } else {
                return Err(BackendError(format!(
                    "cannot detect kind of {}: no decisions model and no `model` set; set kind in config",
                    self.name
                )));
            }
        };
        // The model file alone: a llama.cpp build bump, often daily, must not drop the cache and calibration.
        let fingerprint = properties["model_path"]
            .as_str()
            .or(self.config.model.as_deref())
            .or_else(|| models["data"][0]["id"].as_str())
            .unwrap_or(&self.config.url)
            .into();
        let concurrency = self
            .config
            .concurrency
            .or_else(|| {
                properties["total_slots"]
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .and_then(NonZeroUsize::new)
            })
            .map_or(2, NonZeroUsize::get);

        Ok(Info {
            kind,
            fingerprint,
            concurrency,
            permits: Semaphore::new(concurrency),
        })
    }

    #[must_use]
    pub fn fitted(&self, info: &Info, state: &str) -> String {
        let maximum = self.config.max_state_chars.or(match info.kind {
            BackendKind::Systemone | BackendKind::Decisions | BackendKind::Rerank => Some(2000),
            BackendKind::Logprob => None,
        });

        fit(state, maximum)
    }

    /// Ask all questions about an already-fitted state.
    pub async fn ask(
        &self,
        state: &str,
        questions: &[domain::question::Question],
    ) -> Result<Vec<domain::Probs>, BackendError> {
        let info = self.info().await?;

        match info.kind {
            BackendKind::Systemone | BackendKind::Decisions => {
                systemone::ask(self, &info, state, questions).await
            }
            BackendKind::Logprob => logprob::ask(self, &info, state, questions).await,
            BackendKind::Rerank => rerank::ask(self, &info, state, questions).await,
        }
    }
}

/// Keeps the first 500 characters of the body.
pub(crate) fn http_error(status: StatusCode, text: &str, hint: &str) -> BackendError {
    let text: String = text.chars().take(500).collect();

    BackendError(format!("HTTP {status}: {text}{hint}"))
}

pub fn authed(request: RequestBuilder, key: Option<&str>) -> RequestBuilder {
    match key {
        Some(key) => request.bearer_auth(key),
        None => request,
    }
}

/// Keep the first and last maximum/2 characters (chars, not bytes), joined by "\n…\n".
#[must_use]
pub fn fit(state: &str, maximum: Option<usize>) -> String {
    let Some(maximum) = maximum else {
        return state.into();
    };
    let count = state.chars().count();
    if count <= maximum {
        return state.into();
    }
    let head: String = state.chars().take(maximum / 2).collect();
    let tail: String = state.chars().skip(count - maximum / 2).collect();

    format!("{head}\n…\n{tail}")
}

#[derive(Debug)]
pub struct Info {
    pub kind: BackendKind,
    pub fingerprint: String,
    pub concurrency: usize,
    permits: Semaphore,
}

impl Info {
    fn same_identity(&self, other: &Self) -> bool {
        self.kind == other.kind
            && self.fingerprint == other.fingerprint
            && self.concurrency == other.concurrency
    }
}

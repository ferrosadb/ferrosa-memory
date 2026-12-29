//! The transport every role shares: one URL, one key, one deadline.
use super::EndpointConfig;
use crate::embedding::{FailureEdges, OutcomeEdge, read_local_bearer_file};
use serde_json::Value;
use std::time::Duration;

/// Longest deadline an operator may set.
const MAX_TIMEOUT: Duration = Duration::from_secs(600);

/// Why a model server gave no usable answer. Messages name the role and the
/// server, never the request text, the reply or the key.
#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("[models.{role}] {reason}")]
    Config { role: &'static str, reason: String },
    #[error("no {0} server is configured; set [models.{0}] base_url")]
    Off(&'static str),
    #[error("{role} server {url} is unreachable: {detail}")]
    Unreachable {
        role: &'static str,
        url: String,
        detail: String,
    },
    #[error("{role} server {url} gave no answer within {} ms", limit.as_millis())]
    Timeout {
        role: &'static str,
        url: String,
        limit: Duration,
    },
    #[error("{role} server {url} answered status {status}")]
    Status {
        role: &'static str,
        url: String,
        status: u16,
    },
    #[error("{role} server {url} sent a malformed reply: {reason}")]
    Malformed {
        role: &'static str,
        url: String,
        reason: String,
    },
    #[error("{role} request is invalid: {reason}")]
    Request { role: &'static str, reason: String },
}

impl ModelError {
    /// What a search client is told: which server failed and how, without its
    /// address.
    pub(crate) fn plain(&self) -> String {
        match self {
            Self::Config { role, .. } | Self::Off(role) => {
                format!("no {role} server is configured")
            }
            Self::Unreachable { role, .. } => format!("the {role} server is unreachable"),
            Self::Timeout { role, .. } => format!("the {role} server gave no answer in time"),
            Self::Status { role, status, .. } => {
                format!("the {role} server answered status {status}")
            }
            Self::Malformed { role, .. } => format!("the {role} server sent a malformed reply"),
            Self::Request { role, .. } => format!("the {role} server cannot take this request"),
        }
    }
}

/// Bounds on one call.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    pub reply_bytes: usize,
    /// Shortens the endpoint's own deadline for a caller that cannot wait.
    pub deadline: Option<Duration>,
}

impl Limits {
    pub const fn bytes(reply_bytes: usize) -> Self {
        Self {
            reply_bytes,
            deadline: None,
        }
    }
}

/// One configured server.
#[derive(Debug)]
pub struct Endpoint {
    role: &'static str,
    root: String,
    model: String,
    revision: String,
    timeout: Duration,
    http: reqwest::Client,
    edges: FailureEdges,
}

fn loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || address
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The server root without a trailing slash or `/v1`.
fn root(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|e| format!("base_url is not a URL: {e}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("base_url holds a credential; use api_key_file".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("base_url must not have a query or fragment".into());
    }
    match url.scheme() {
        "https" => {}
        "http" if loopback(&url) => {}
        "http" => return Err("base_url needs https outside localhost".into()),
        other => return Err(format!("base_url scheme {other} is not http or https")),
    }
    let root = url.as_str().trim_end_matches('/');
    let root = root.strip_suffix("/v1").unwrap_or(root);
    Ok(root.trim_end_matches('/').to_owned())
}

impl Endpoint {
    /// The endpoint for `config`, or `None` when its `base_url` is empty.
    ///
    /// # Errors
    ///
    /// A half-configured role, or a URL, key file or deadline that cannot be
    /// used.
    pub(super) fn from_config(
        role: &'static str,
        config: &EndpointConfig,
        default_timeout: Duration,
    ) -> Result<Option<Self>, ModelError> {
        let wrong = |reason: String| ModelError::Config { role, reason };
        if config.base_url.trim().is_empty() {
            if *config != EndpointConfig::default() {
                return Err(wrong("sets options but no base_url".into()));
            }
            return Ok(None);
        }
        if config.model.trim().is_empty() {
            return Err(wrong("sets base_url but no model".into()));
        }
        let timeout = config
            .timeout_ms
            .map_or(default_timeout, Duration::from_millis);
        if timeout.is_zero() || timeout > MAX_TIMEOUT {
            return Err(wrong("timeout_ms must be in 1..=600000".into()));
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(path) = &config.api_key_file {
            let token = read_local_bearer_file(path)
                .map_err(|_| wrong("api_key_file is not a private (0600) token file".into()))?;
            let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| wrong("api_key_file holds an unusable token".into()))?;
            value.set_sensitive(true);
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        // The key and the memory text go to the configured server only.
        let http = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(timeout)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| wrong(format!("HTTP client: {e}")))?;
        Ok(Some(Self {
            role,
            root: root(&config.base_url).map_err(wrong)?,
            model: config.model.trim().to_owned(),
            revision: config.revision.trim().to_owned(),
            timeout,
            http,
            edges: FailureEdges::default(),
        }))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    /// Deadline for one request.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Model and revision, as recorded with stored output.
    pub fn identity(&self) -> String {
        format!("{}@{}", self.model, self.revision)
    }

    pub(super) fn malformed(&self, reason: impl Into<String>) -> ModelError {
        ModelError::Malformed {
            role: self.role,
            url: self.root.clone(),
            reason: reason.into(),
        }
    }

    pub(super) fn invalid(&self, reason: impl Into<String>) -> ModelError {
        ModelError::Request {
            role: self.role,
            reason: reason.into(),
        }
    }

    /// POST `body` and check the reply with `read`. The outcome, including a
    /// reply `read` refuses, is logged when the server starts or stops failing.
    pub(super) async fn call<T>(
        &self,
        path: &str,
        body: &Value,
        limits: Limits,
        read: impl FnOnce(Value) -> Result<T, ModelError>,
    ) -> Result<T, ModelError> {
        let outcome = self.post(path, body, limits).await.and_then(read);
        self.note(outcome.as_ref().err());
        outcome
    }

    fn note(&self, error: Option<&ModelError>) {
        match (self.edges.record(error.is_none()), error) {
            (OutcomeEdge::StartedFailing, Some(error)) => {
                tracing::warn!(role = self.role, %error, "model server started failing");
            }
            (OutcomeEdge::Recovered, _) => {
                tracing::info!(role = self.role, url = %self.root, "model server answering again");
            }
            _ => {}
        }
    }

    fn transport(&self, error: reqwest::Error, limit: Duration) -> ModelError {
        if error.is_timeout() {
            return ModelError::Timeout {
                role: self.role,
                url: self.root.clone(),
                limit,
            };
        }
        ModelError::Unreachable {
            role: self.role,
            url: self.root.clone(),
            detail: error.without_url().to_string(),
        }
    }

    async fn post(&self, path: &str, body: &Value, limits: Limits) -> Result<Value, ModelError> {
        let deadline = limits
            .deadline
            .map_or(self.timeout, |d| d.min(self.timeout));
        let limit = limits.reply_bytes;
        let mut response = self
            .http
            .post(format!("{}{path}", self.root))
            .json(body)
            .timeout(deadline)
            .send()
            .await
            .map_err(|e| self.transport(e, deadline))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ModelError::Status {
                role: self.role,
                url: self.root.clone(),
                status: status.as_u16(),
            });
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| self.transport(e, deadline))?
        {
            if bytes.len() + chunk.len() > limit {
                return Err(self.malformed(format!("reply is larger than {limit} bytes")));
            }
            bytes.extend_from_slice(&chunk);
        }
        // The parser's message can quote the reply, so only the position is kept.
        serde_json::from_slice(&bytes).map_err(|e| {
            self.malformed(format!(
                "not JSON at line {} column {}",
                e.line(),
                e.column()
            ))
        })
    }
}

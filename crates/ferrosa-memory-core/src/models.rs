//! Clients for external model servers.
//!
//! This process loads no weights. Entity and relation extraction, yes/no
//! decisions, list reranking and grounded reading are each a role that the
//! operator points at an HTTP server in `[models.<role>]`. Embeddings keep
//! their own `[embeddings]` section and client ([`crate::embedding`]).
//!
//! | Role | Request |
//! |---|---|
//! | extractor | `POST {base}/v1/ner` with `text`, `labels`, `relations` |
//! | decision | `POST {base}/v1/systemone` with `state`, `questions` |
//! | reranker | `POST {base}/v1/rerank` with `query`, `documents` |
//! | reader | `POST {base}/v1/chat/completions` |
//!
//! An empty `base_url` turns a role off, and callers report it as off. A
//! configured role that fails returns a [`ModelError`]: a caller never reads
//! an outage as "no entities" or "not supported".

mod decision;
mod endpoint;
mod extractor;
mod reader;
mod reranker;
#[cfg(test)]
mod stub;
#[cfg(test)]
mod tests;

pub use decision::DecisionClient;
pub use endpoint::{Endpoint, ModelError};
pub use extractor::{ExtractorClient, RelationSchema};
pub use reader::ReaderClient;
pub use reranker::RerankerClient;
#[cfg(test)]
pub(crate) use stub::{Answer, Stub};

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// One external model server.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct EndpointConfig {
    /// Server root, with or without a trailing `/v1`. Empty turns the role off.
    pub base_url: String,
    /// Model name sent in every request.
    pub model: String,
    /// Which weights the server has loaded. Free text. It is recorded with
    /// Dream's output, so changing it rebuilds what the old weights produced.
    pub revision: String,
    /// A file (mode 0600) holding the bearer token.
    pub api_key_file: Option<PathBuf>,
    /// Deadline for one request. Each role has its own default.
    pub timeout_ms: Option<u64>,
}

/// `[models]`: the external servers and the reader's own settings.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ModelsConfig {
    pub extractor: EndpointConfig,
    pub decision: EndpointConfig,
    pub reranker: EndpointConfig,
    pub reader: EndpointConfig,
    /// `reasoning_effort` sent to the reader. Unset sends nothing, and a model
    /// that thinks by default can then spend its token limit on reasoning.
    pub reader_reasoning: Option<String>,
    /// File with the reader's instructions, in place of the built-in ones.
    pub reader_system_file: Option<PathBuf>,
    /// File with the reader's question template. It holds `{{ question }}`
    /// and `{{ context }}` once each.
    pub reader_user_file: Option<PathBuf>,
}

/// The configured clients. A role that is off is `None`.
#[derive(Debug, Default)]
pub struct Models {
    pub extractor: Option<ExtractorClient>,
    pub decision: Option<DecisionClient>,
    pub reranker: Option<RerankerClient>,
    pub reader: Option<ReaderClient>,
}

impl Models {
    /// Build every configured client.
    ///
    /// # Errors
    ///
    /// A half-configured role, an unusable URL, key file or prompt file, or a
    /// reader setting without a reader.
    pub fn from_config(config: &ModelsConfig) -> Result<Self, ModelError> {
        Ok(Self {
            extractor: ExtractorClient::from_config(&config.extractor)?,
            decision: DecisionClient::from_config(&config.decision)?,
            reranker: RerankerClient::from_config(&config.reranker)?,
            reader: ReaderClient::from_config(config)?,
        })
    }

    /// The extractor, or an error naming the setting that is missing.
    ///
    /// # Errors
    ///
    /// The role is off.
    pub fn extractor(&self) -> Result<&ExtractorClient, ModelError> {
        self.extractor.as_ref().ok_or(ModelError::Off("extractor"))
    }

    /// The decision client, or an error naming the setting that is missing.
    ///
    /// # Errors
    ///
    /// The role is off.
    pub fn decision(&self) -> Result<&DecisionClient, ModelError> {
        self.decision.as_ref().ok_or(ModelError::Off("decision"))
    }

    /// The reader, or an error naming the setting that is missing.
    ///
    /// # Errors
    ///
    /// The role is off.
    pub fn reader(&self) -> Result<&ReaderClient, ModelError> {
        self.reader.as_ref().ok_or(ModelError::Off("reader"))
    }

    /// Which models produced Dream's stored output. Part of the extractor
    /// version, so a different model or revision rebuilds it.
    pub fn dream_identity(&self) -> String {
        let mut identity = String::new();
        for (role, endpoint) in [
            (
                "ner",
                self.extractor.as_ref().map(ExtractorClient::endpoint),
            ),
            ("dec", self.decision.as_ref().map(DecisionClient::endpoint)),
        ] {
            if let Some(endpoint) = endpoint {
                identity.push_str(&format!("-{role}:{}", endpoint.identity()));
            }
        }
        identity
    }
}

static INSTALLED: OnceLock<Arc<Models>> = OnceLock::new();

/// Make `models` the clients of this process. Called once, at startup.
///
/// # Errors
///
/// Clients were already installed.
pub fn install(models: Arc<Models>) -> Result<(), ModelError> {
    INSTALLED.set(models).map_err(|_| ModelError::Config {
        role: "models",
        reason: "model clients are already installed".into(),
    })
}

#[cfg(test)]
tokio::task_local! {
    static SCOPED: Arc<Models>;
}

/// Run `work` with `models` in place of the installed clients.
#[cfg(test)]
pub(crate) async fn scoped<F: std::future::Future>(models: Arc<Models>, work: F) -> F::Output {
    SCOPED.scope(models, work).await
}

/// The clients of this process. Every role is off until [`install`].
pub fn current() -> Arc<Models> {
    #[cfg(test)]
    if let Ok(models) = SCOPED.try_with(Arc::clone) {
        return models;
    }
    INSTALLED.get().cloned().unwrap_or_default()
}

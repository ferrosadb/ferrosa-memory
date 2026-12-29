//! HTTP client for embedding endpoints (Ollama, OpenAI-compatible).
//!
//! The embedding client calls out to an external endpoint to generate vector
//! embeddings for text. It does not run a model itself — it's a thin HTTP
//! client with timeout and health check support.
//!
//! ## Graceful degradation
//!
//! If the embedding endpoint is down, tools that require embeddings
//! (memo store, fold retrieval, entity retrieval) fail fast with a clear error.
//! Tools that don't need embeddings (plan_tools, feedback_tools) are unaffected.

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::EmbeddingConfig;

/// Embedding client errors.
#[derive(Debug, thiserror::Error)]
pub enum EmbeddingError {
    #[error("embedding endpoint unavailable: {0}")]
    Unavailable(String),
    #[error("embedding request failed: {0}")]
    RequestFailed(String),
    #[error("unexpected response format: {0}")]
    BadResponse(String),
    #[error("dimension mismatch: expected {expected}, got {actual}")]
    DimensionMismatch { expected: u32, actual: usize },
    /// The model rejected the input as longer than its context, and it still
    /// did not fit after splitting down to the smallest piece the client sends.
    #[error("embedding input too large: the model rejected it even at {chars} chars: {detail}")]
    InputTooLarge { chars: usize, detail: String },
}

/// Ollama embedding response body.
#[derive(Deserialize)]
struct OllamaEmbedResponse {
    embeddings: Vec<Vec<f64>>,
}

/// OpenAI-compatible embedding response body.
#[derive(Deserialize)]
struct OpenAiEmbedResponse {
    data: Vec<OpenAiEmbedDatum>,
}

#[derive(Deserialize)]
struct OpenAiEmbedDatum {
    embedding: Vec<f64>,
    /// Which input this is. OpenAI and llama-server send it; a server that
    /// omits it is taken to answer in input order.
    #[serde(default)]
    index: Option<usize>,
}

/// The vectors of an OpenAI-compatible reply, in input order.
fn openai_vectors_in_order(mut data: Vec<OpenAiEmbedDatum>) -> Vec<Vec<f64>> {
    if data.iter().all(|datum| datum.index.is_some()) {
        data.sort_by_key(|datum| datum.index);
    }
    data.into_iter().map(|datum| datum.embedding).collect()
}

/// A text's embedding and how it was made.
#[derive(Debug, Clone, PartialEq)]
pub struct EmbeddedText {
    pub vector: Vec<f32>,
    /// Pieces of `max_input_chars` the text splits into.
    pub pieces: usize,
    /// Pieces embedded: fewer than `pieces` when the text was longer than
    /// `MAX_PIECES` pieces and was sampled.
    pub pieces_embedded: usize,
}

/// Whether the server takes an array `input`, as far as the client has seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ArrayInput {
    Unknown = 0,
    Accepted = 1,
    Refused = 2,
}

impl ArrayInput {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Accepted,
            2 => Self::Refused,
            _ => Self::Unknown,
        }
    }
}

/// A failed request, and whether the server refused it for being an array.
struct GroupFailure {
    error: EmbeddingError,
    array_refused: bool,
}

impl From<EmbeddingError> for GroupFailure {
    fn from(error: EmbeddingError) -> Self {
        Self {
            error,
            array_refused: false,
        }
    }
}

/// Most pieces of `max_input_chars` one text is embedded from.
const MAX_PIECES: usize = 8;
/// Splits one text may spend on failures other than a too-large input. A
/// down server costs this many extra requests, then the text fails.
const PIECE_RETRIES: usize = 3;
/// Hard ceiling on requests for one text, whatever the splitting does.
const MAX_REQUESTS_PER_TEXT: usize = 4_096;

/// Add `vector` into the running sum.
fn add_into(sum: &mut Option<Vec<f64>>, vector: Vec<f64>) {
    match sum {
        Some(total) => {
            for (slot, value) in total.iter_mut().zip(vector) {
                *slot += value;
            }
        }
        None => *sum = Some(vector),
    }
}

/// At most `keep` of `pieces`, spread evenly from the first to the last.
fn spread_evenly(pieces: Vec<String>, keep: usize) -> Vec<String> {
    let total = pieces.len();
    let keep = keep.max(1);
    if total <= keep {
        return pieces;
    }
    let chosen: Vec<usize> = if keep == 1 {
        vec![total / 2]
    } else {
        (0..keep).map(|i| i * (total - 1) / (keep - 1)).collect()
    };
    debug_assert!(
        chosen.windows(2).all(|w| w[0] < w[1]),
        "indices are distinct"
    );
    let mut wanted = chosen.into_iter().peekable();
    pieces
        .into_iter()
        .enumerate()
        .filter_map(|(index, piece)| {
            (wanted.peek() == Some(&index)).then(|| {
                wanted.next();
                piece
            })
        })
        .collect()
}

/// Which wire protocol a provider speaks.
///
/// Runtimes are grouped by PROTOCOL rather than listed individually, so adding
/// another OpenAI-compatible server is a one-line alias and not a new code path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmbeddingApi {
    Ollama,
    OpenAiCompatible,
    Synthetic,
}

impl EmbeddingApi {
    fn from_provider(provider: &str) -> Option<Self> {
        match provider.trim().to_ascii_lowercase().as_str() {
            "ollama" | "ollama.com" => Some(Self::Ollama),
            "openai" | "openai_compatible" | "openai-compatible" | "lmstudio" | "lm-studio"
            | "llamacpp" | "llama.cpp" | "llama-cpp" | "vllm" | "vllm-metal" => {
                Some(Self::OpenAiCompatible)
            }
            "synthetic" => Some(Self::Synthetic),
            _ => None,
        }
    }
}

/// Which side of a retrieval a piece of text is on.
///
/// Several embedding models are trained asymmetrically: the text being stored
/// and the text being searched with get different instruction prefixes, and
/// the model learns to place a query near the documents that answer it rather
/// than near documents that merely resemble it.
///
/// Passing the wrong variant is not an error anyone will see. It produces a
/// vector in a slightly different place and a ranking that still looks
/// plausible, which is why this is an explicit argument rather than a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingTask {
    /// Text being stored and later retrieved.
    Document,
    /// Text being searched with.
    Query,
}

/// Identifies the exact configuration a stored vector was produced with.
///
/// Two vectors are only comparable if they came from the same model, the same
/// dimensionality, and the same task prefixes. Change any of those and the
/// vectors still have the right shape and still produce a similarity score —
/// they are simply measuring positions in different spaces. Nothing errors, and
/// the ranking looks plausible. Recording the recipe is what makes that
/// detectable instead of invisible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingRecipe(String);

impl EmbeddingRecipe {
    /// Derive the recipe for a configuration.
    ///
    /// Every input that changes the vector space belongs here. The provider is
    /// deliberately NOT part of it: two providers serving the same model at the
    /// same dimensions with the same prefixes produce interchangeable vectors,
    /// and treating a provider switch as a re-embed trigger would force
    /// needless backfills.
    pub fn from_config(config: &EmbeddingConfig) -> Self {
        // Field-separated with a character that cannot appear in a model name,
        // so ("ab", "c") and ("a", "bc") cannot collide into one recipe.
        Self(format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            config.model, config.dimensions, config.document_prefix, config.query_prefix
        ))
    }

    /// The stored form, for writing alongside a vector.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether a stored recipe is this one.
    ///
    /// `None` and empty are both NOT a match. A vector with no recorded recipe
    /// predates provenance tracking — which means it predates task prefixes,
    /// which means it is in a different space from anything written since.
    /// Absence is evidence of staleness, not of agreement, and defaulting the
    /// other way would silently mix embedding spaces.
    pub fn matches(&self, stored: Option<&str>) -> bool {
        match stored {
            None => false,
            Some("") => false,
            Some(recorded) => recorded == self.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct TextOptions {
    pub(crate) document_prefix: String,
    pub(crate) query_prefix: String,
    pub(crate) max_input_chars: usize,
    pub(crate) truncate_dimensions: bool,
}
impl From<&EmbeddingConfig> for TextOptions {
    fn from(c: &EmbeddingConfig) -> Self {
        Self {
            document_prefix: c.document_prefix.clone(),
            query_prefix: c.query_prefix.clone(),
            max_input_chars: c.max_input_chars,
            truncate_dimensions: c.truncate_dimensions,
        }
    }
}
impl Default for TextOptions {
    fn default() -> Self {
        Self::from(&EmbeddingConfig::default())
    }
}

/// HTTP client for generating text embeddings.
pub struct EmbeddingClient {
    http: reqwest::Client,
    configuration_error: Option<&'static str>,
    provider: String,
    base_url: String,
    model: String,
    dimensions: u32,
    max_input_chars: usize,
    truncate_dimensions: bool,
    /// [`ArrayInput`] as a u8: whether the server takes an array input.
    array_input: std::sync::atomic::AtomicU8,
    /// The largest input, in chars, the model has been seen to accept after
    /// rejecting a longer one. Starts unbounded; only ever lowered.
    learned_max_chars: std::sync::atomic::AtomicUsize,
    document_prefix: String,
    query_prefix: String,
}

/// Keep the first `dimensions` values and restore unit length. A shorter
/// vector, or one that has no length, stays as it is and fails the check.
fn shorten(vector: &mut Vec<f64>, dimensions: usize) {
    if vector.len() <= dimensions {
        return;
    }
    let norm = vector[..dimensions]
        .iter()
        .map(|v| v * v)
        .sum::<f64>()
        .sqrt();
    if norm > 0.0 && norm.is_finite() {
        vector.truncate(dimensions);
        vector.iter_mut().for_each(|v| *v /= norm);
    }
}

/// The smallest piece the client will split an over-long input into. A model
/// that rejects this much is misconfigured, not merely short of context.
const MIN_EMBED_PIECE_CHARS: usize = 16;

/// Whether an embedding server's error reply says the input was longer than
/// the model accepts. llama-server answers 500 "input (N tokens) is too large
/// to process"; OpenAI-compatible servers answer 400 with "maximum context
/// length"; some proxies answer 413.
fn reply_says_input_too_large(status: reqwest::StatusCode, body: &str) -> bool {
    let size_status = matches!(status.as_u16(), 400 | 413 | 500);
    let body = body.to_ascii_lowercase();
    size_status
        && (body.contains("too large")
            || body.contains("too long")
            || body.contains("context length")
            || body.contains("maximum context"))
}

/// Split `text` in two near its middle, at whitespace when there is any.
fn split_in_half(text: &str) -> (String, String) {
    let chars: Vec<char> = text.chars().collect();
    let middle = chars.len() / 2;
    let cut = (0..middle)
        .rev()
        .find(|&i| chars[i].is_whitespace())
        .filter(|&i| i > 0)
        .unwrap_or(middle.max(1));
    let left: String = chars[..cut].iter().collect();
    let right: String = chars[cut..].iter().collect();
    (left, right)
}

impl EmbeddingClient {
    fn validate_configuration(&self) -> Result<(), EmbeddingError> {
        match self.configuration_error {
            Some(message) => Err(EmbeddingError::RequestFailed(message.into())),
            None => Ok(()),
        }
    }
    /// A client for `config`, or `None` when the operator turned embedding
    /// off ([`EmbeddingConfig::is_disabled`]). A disabled embedder is the
    /// designed lexical-only mode, not a client that fails every call.
    pub fn when_enabled(config: &EmbeddingConfig) -> Option<Self> {
        (!config.is_disabled())
            .then(|| Self::new(config))
            .filter(|c| c.provider != "disabled")
    }

    /// Create a new embedding client from config.
    ///
    /// The HTTP client is configured with a 10-second timeout to fail fast
    /// if the embedding endpoint is unavailable (FMEA F25).
    pub fn new(config: &EmbeddingConfig) -> Self {
        let mut configuration_error = None;
        let timeout = if (1..=300).contains(&config.request_timeout_seconds) {
            config.request_timeout_seconds
        } else {
            configuration_error = Some("embedding request_timeout_seconds must be in 1..=300");
            10
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(path) = &config.api_key_file {
            match read_local_bearer_file(path) {
                Ok(token) => {
                    let mut value =
                        reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                            .expect("validated bearer characters");
                    value.set_sensitive(true);
                    headers.insert(reqwest::header::AUTHORIZATION, value);
                }
                Err(_) => configuration_error = Some("invalid embedding bearer credential file"),
            }
        }
        let mut builder = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(std::time::Duration::from_secs(timeout));
        if config.api_key_file.is_some() {
            // The explicit token must not follow redirects or environment
            // proxies. In particular the pool token is local caller auth.
            builder = builder
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none());
        }
        let http = builder.build().expect("failed to build HTTP client");

        Self {
            http,
            configuration_error,
            provider: config.provider.clone(),
            // `base_url` is the general setting; `ollama_base_url` is kept as a
            // fallback so configs written before multi-runtime support keep
            // working without edits.
            base_url: if config.base_url.trim().is_empty() {
                config.ollama_base_url.clone()
            } else {
                config.base_url.clone()
            },
            model: config.model.clone(),
            dimensions: config.dimensions,
            max_input_chars: config.max_input_chars,
            truncate_dimensions: config.truncate_dimensions,
            array_input: std::sync::atomic::AtomicU8::new(ArrayInput::Unknown as u8),
            learned_max_chars: std::sync::atomic::AtomicUsize::new(usize::MAX),
            document_prefix: config.document_prefix.clone(),
            query_prefix: config.query_prefix.clone(),
        }
    }

    /// The prefix this client applies for `task`, empty when unconfigured.
    fn prefix_for(&self, task: EmbeddingTask) -> &str {
        match task {
            EmbeddingTask::Document => &self.document_prefix,
            EmbeddingTask::Query => &self.query_prefix,
        }
    }

    /// Generate an embedding for a single text input.
    ///
    /// # Errors
    ///
    /// - [`EmbeddingError::Unavailable`] if the endpoint can't be reached
    /// - [`EmbeddingError::DimensionMismatch`] if the response has wrong dimensions
    pub async fn embed(&self, text: &str, task: EmbeddingTask) -> Result<Vec<f32>, EmbeddingError> {
        self.embed_text(text, task)
            .await
            .map(|embedded| embedded.vector)
    }

    /// Passage vectors must stay separate. The ordinary multi-piece path
    /// averages pieces of one document, which would mix unrelated speakers.
    pub(crate) async fn turn_vectors(
        &self,
        texts: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        self.validate_configuration()?;
        let api = EmbeddingApi::from_provider(&self.provider)
            .ok_or_else(|| EmbeddingError::RequestFailed("unknown embedding provider".into()))?;
        let prefix = self.prefix_for(EmbeddingTask::Document);
        let mut result = Vec::with_capacity(texts.len());
        for batch in texts.chunks(32) {
            let fits =
                |s: &String| s.chars().count() + prefix.chars().count() <= self.max_input_chars;
            let vectors = if self.array_input() != ArrayInput::Refused && batch.iter().all(fits) {
                match self.embed_group(api, prefix, batch).await {
                    Ok(vectors) => Some(vectors),
                    Err(failure) => {
                        tracing::warn!(error = %failure.error, texts = batch.len(), "embedding a batch failed; sending its texts one by one");
                        None
                    }
                }
            } else {
                None
            };
            if let Some(vectors) = vectors {
                result.extend(
                    vectors
                        .into_iter()
                        .map(|v| v.into_iter().map(|x| x as f32).collect::<Vec<_>>()),
                );
            } else {
                for text in batch {
                    result.push(self.embed(text, EmbeddingTask::Document).await?);
                }
            }
        }
        Ok(result)
    }

    pub(crate) fn turn_dimensions(&self) -> usize {
        self.dimensions as usize
    }

    /// The model that makes stored passage vectors, `None` for a provider
    /// this client does not know. Vectors made under another identity are
    /// never compared.
    pub(crate) fn turn_model(&self) -> Option<String> {
        EmbeddingApi::from_provider(&self.provider)?;
        Some(format!(
            "{:?}",
            (
                &self.provider,
                &self.base_url,
                &self.model,
                self.dimensions,
                &self.document_prefix
            )
        ))
    }

    /// Embed `text` and say how: how many pieces it splits into and how many
    /// were embedded. A text over `MAX_PIECES` pieces is
    /// embedded from that many pieces spread evenly across it.
    ///
    /// The pieces go to the server in one request with an array input. A
    /// server that refuses an array is sent one request per piece from then
    /// on, logged once. A failed request is split and only its failed part
    /// resent, so the pieces already embedded are kept.
    ///
    /// # Errors
    ///
    /// As [`Self::embed`].
    pub async fn embed_text(
        &self,
        text: &str,
        task: EmbeddingTask,
    ) -> Result<EmbeddedText, EmbeddingError> {
        self.validate_configuration()?;
        // Resolve the protocol BEFORE doing any work: an unknown provider must
        // fail by name rather than quietly behaving like Ollama and producing
        // baffling 404s from someone else's server.
        let api = EmbeddingApi::from_provider(&self.provider).ok_or_else(|| {
            EmbeddingError::RequestFailed(format!(
                "unsupported embedding provider '{}'; expected one of: ollama, openai, \
openai_compatible, lmstudio, llamacpp, vllm, synthetic",
                self.provider
            ))
        })?;
        let prefix = self.prefix_for(task);

        if api == EmbeddingApi::Synthetic {
            return Ok(EmbeddedText {
                vector: synthetic_embedding(&format!("{prefix}{text}"), self.dimensions),
                pieces: 1,
                pieces_embedded: 1,
            });
        }

        // The content budget shrinks by the prefix, because the prefix goes on
        // EVERY piece: each piece is a separate string sent to the model, and
        // a model that wants an instruction prefix wants it on each one.
        //
        // saturating_sub with a floor of 1: a prefix longer than the whole
        // budget would otherwise produce a zero-width piece and an infinite
        // split.
        let limit = self.max_input_chars.min(
            self.learned_max_chars
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        let content_budget = limit.saturating_sub(prefix.chars().count()).max(1);
        let all = chunk_text_for_embedding(text, content_budget);
        let pieces = all.len();
        let sample = spread_evenly(all, MAX_PIECES);
        if sample.len() < pieces {
            tracing::debug!(
                chars = text.chars().count(),
                pieces,
                pieces_embedded = sample.len(),
                "embedding a long text from pieces spread evenly across it"
            );
        }
        let pieces_embedded = sample.len();
        let vector = self.embed_pieces(api, prefix, sample).await?;
        Ok(EmbeddedText {
            vector,
            pieces,
            pieces_embedded,
        })
    }

    /// Embed `pieces` and average their vectors.
    ///
    /// Work is a queue of groups. A group is one request; it fails whole, so
    /// a failed group of several pieces is split in two and each half resent,
    /// and a failed single piece is halved. Groups that succeeded are never
    /// resent. Splitting for a too-large input is bounded by the piece sizes;
    /// splitting for any other failure spends [`PIECE_RETRIES`].
    async fn embed_pieces(
        &self,
        api: EmbeddingApi,
        prefix: &str,
        pieces: Vec<String>,
    ) -> Result<Vec<f32>, EmbeddingError> {
        assert!(!pieces.is_empty(), "a text always has at least one piece");
        let mut pending: std::collections::VecDeque<Vec<String>> =
            if self.array_input() == ArrayInput::Refused {
                pieces.into_iter().map(|piece| vec![piece]).collect()
            } else {
                std::iter::once(pieces).collect()
            };
        let mut sum: Option<Vec<f64>> = None;
        let mut count = 0usize;
        let mut retries_left = PIECE_RETRIES;
        let mut requests = 0usize;

        while let Some(group) = pending.pop_front() {
            requests += 1;
            if requests > MAX_REQUESTS_PER_TEXT {
                return Err(EmbeddingError::RequestFailed(format!(
                    "embedding one text took more than {MAX_REQUESTS_PER_TEXT} requests"
                )));
            }
            let failure = match self.embed_group(api, prefix, &group).await {
                Ok(vectors) => {
                    if group.len() > 1 {
                        self.note_array_accepted();
                    }
                    for vector in vectors {
                        add_into(&mut sum, vector);
                        count += 1;
                    }
                    continue;
                }
                Err(failure) => failure,
            };
            if failure.array_refused && group.len() > 1 && self.note_array_refused(&failure.error) {
                for piece in group.into_iter().rev() {
                    pending.push_front(vec![piece]);
                }
                continue;
            }
            let retry =
                self.split_after_failure(group, prefix, failure.error, &mut retries_left)?;
            for part in retry.into_iter().rev() {
                pending.push_front(part);
            }
        }

        let Some(mut averaged) = sum else {
            return Err(EmbeddingError::BadResponse(
                "no embedding chunks produced".into(),
            ));
        };
        for value in &mut averaged {
            *value /= count as f64;
        }
        Ok(averaged.into_iter().map(|v| v as f32).collect())
    }

    /// What to resend after `group` failed with `error`, in order, or the
    /// error when nothing is worth resending.
    fn split_after_failure(
        &self,
        mut group: Vec<String>,
        prefix: &str,
        error: EmbeddingError,
        retries_left: &mut usize,
    ) -> Result<Vec<Vec<String>>, EmbeddingError> {
        let too_large = matches!(error, EmbeddingError::InputTooLarge { .. });
        let transient = matches!(
            error,
            EmbeddingError::Unavailable(_) | EmbeddingError::RequestFailed(_)
        );
        if !too_large {
            if !transient || *retries_left == 0 {
                return Err(error);
            }
            *retries_left -= 1;
            tracing::warn!(
                pieces = group.len(),
                chars = group.iter().map(|p| p.chars().count()).sum::<usize>(),
                retries_left = *retries_left,
                error = %error,
                "embedding request failed; resending only its pieces, split in two"
            );
        }
        if group.len() > 1 {
            let right = group.split_off(group.len() / 2);
            return Ok(vec![group, right]);
        }
        let piece = group.pop().expect("a group holds at least one piece");
        let piece_chars = piece.chars().count();
        if piece_chars <= MIN_EMBED_PIECE_CHARS {
            return match error {
                EmbeddingError::InputTooLarge { detail, .. } => {
                    Err(EmbeddingError::InputTooLarge {
                        chars: piece_chars,
                        detail,
                    })
                }
                // Too small to halve: resend it whole.
                _ => Ok(vec![vec![piece]]),
            };
        }
        if let EmbeddingError::InputTooLarge { detail, .. } = &error {
            self.lower_learned_limit(piece_chars / 2 + prefix.chars().count(), detail);
        }
        let (left, right) = split_in_half(&piece);
        Ok(vec![vec![left], vec![right]])
    }

    fn array_input(&self) -> ArrayInput {
        ArrayInput::from_u8(self.array_input.load(std::sync::atomic::Ordering::Relaxed))
    }

    fn note_array_accepted(&self) {
        // Only from Unknown: a server once seen to refuse stays refused.
        let _ = self.array_input.compare_exchange(
            ArrayInput::Unknown as u8,
            ArrayInput::Accepted as u8,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Record that the server refused an array input. True when the client
    /// should resend the group one piece at a time: the server had not
    /// accepted an array before. Logged once per client.
    fn note_array_refused(&self, error: &EmbeddingError) -> bool {
        match self.array_input.compare_exchange(
            ArrayInput::Unknown as u8,
            ArrayInput::Refused as u8,
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
        ) {
            Ok(_) => {
                tracing::warn!(
                    model = %self.model,
                    base_url = %self.base_url,
                    error = %error,
                    "embedding server refused an array input; sending one request per piece from now on"
                );
                true
            }
            Err(current) => current == ArrayInput::Refused as u8,
        }
    }

    /// Record that the model rejected an input longer than `chars`. Logged
    /// each time the limit drops, which happens a bounded number of times.
    fn lower_learned_limit(&self, chars: usize, detail: &str) {
        let previous = self
            .learned_max_chars
            .fetch_min(chars, std::sync::atomic::Ordering::Relaxed);
        if chars < previous {
            tracing::warn!(
                model = %self.model,
                configured_max_input_chars = self.max_input_chars,
                learned_max_input_chars = chars,
                detail,
                "embedding model rejected an input as too large; splitting inputs to fit its context"
            );
        }
    }

    /// One request for `pieces`: a plain string for one piece, an array for
    /// several. One vector per piece, in order.
    async fn embed_group(
        &self,
        api: EmbeddingApi,
        prefix: &str,
        pieces: &[String],
    ) -> Result<Vec<Vec<f64>>, GroupFailure> {
        let inputs: Vec<String> = pieces.iter().map(|p| format!("{prefix}{p}")).collect();
        let input = match inputs.as_slice() {
            [one] => serde_json::Value::String(one.clone()),
            _ => serde_json::Value::from(inputs.clone()),
        };
        let url = match api {
            EmbeddingApi::Ollama => format!("{}/api/embed", self.base_url.trim_end_matches('/')),
            EmbeddingApi::OpenAiCompatible => {
                format!("{}/embeddings", openai_api_root(&self.base_url))
            }
            EmbeddingApi::Synthetic => {
                return Ok(inputs
                    .iter()
                    .map(|text| {
                        synthetic_embedding(text, self.dimensions)
                            .into_iter()
                            .map(f64::from)
                            .collect()
                    })
                    .collect());
            }
        };
        let mut body = serde_json::json!({ "model": self.model, "input": input });
        if self.truncate_dimensions {
            body["dimensions"] = self.dimensions.into();
        }

        let resp = self
            .http
            .post(&url)
            .json(&body)
            .send()
            .await
            .map_err(|e| GroupFailure::from(EmbeddingError::Unavailable(e.to_string())))?;

        let status = resp.status();
        if !status.is_success() {
            // The body says why; keep a bounded prefix of it.
            let detail: String = match resp.text().await {
                Ok(body) => body.chars().take(512).collect(),
                Err(error) => format!("(error body unreadable: {error})"),
            };
            if reply_says_input_too_large(status, &detail) {
                return Err(GroupFailure::from(EmbeddingError::InputTooLarge {
                    chars: inputs.iter().map(|i| i.chars().count()).max().unwrap_or(0),
                    detail,
                }));
            }
            // Name the URL: a bare "status 404" is how a doubled /v1 segment
            // went unnoticed on every install.
            return Err(GroupFailure {
                array_refused: inputs.len() > 1 && matches!(status.as_u16(), 400 | 415 | 422),
                error: EmbeddingError::RequestFailed(format!(
                    "status {status} from POST {url}: {detail}"
                )),
            });
        }

        let mut vectors =
            match api {
                EmbeddingApi::Ollama => {
                    let parsed: OllamaEmbedResponse = resp.json().await.map_err(|e| {
                        GroupFailure::from(EmbeddingError::BadResponse(e.to_string()))
                    })?;
                    parsed.embeddings
                }
                EmbeddingApi::OpenAiCompatible => {
                    let parsed: OpenAiEmbedResponse = resp.json().await.map_err(|e| {
                        GroupFailure::from(EmbeddingError::BadResponse(e.to_string()))
                    })?;
                    openai_vectors_in_order(parsed.data)
                }
                EmbeddingApi::Synthetic => unreachable!("handled above"),
            };
        if vectors.len() != inputs.len() {
            return Err(GroupFailure::from(EmbeddingError::BadResponse(format!(
                "sent {} inputs, got {} embeddings",
                inputs.len(),
                vectors.len()
            ))));
        }
        if self.truncate_dimensions {
            for vector in &mut vectors {
                shorten(vector, self.dimensions as usize);
            }
        }
        if let Some(wrong) = vectors.iter().find(|v| v.len() != self.dimensions as usize) {
            return Err(GroupFailure::from(EmbeddingError::DimensionMismatch {
                expected: self.dimensions,
                actual: wrong.len(),
            }));
        }
        Ok(vectors)
    }

    /// Health check: verify the embedding endpoint is reachable AND the
    /// configured model is loaded.
    ///
    /// Returns `Err(Unavailable)` if Ollama can't be reached, or
    /// `Err(RequestFailed)` with a clear message if the configured model is
    /// not in the loaded model list.
    pub async fn health_check(&self) -> Result<(), EmbeddingError> {
        self.validate_configuration()?;
        let api = EmbeddingApi::from_provider(&self.provider).ok_or_else(|| {
            EmbeddingError::RequestFailed(format!(
                "unsupported embedding provider '{}'; expected one of: ollama, openai, \
openai_compatible, lmstudio, llamacpp, vllm, synthetic",
                self.provider
            ))
        })?;
        if api == EmbeddingApi::Synthetic {
            return Ok(());
        }

        let url = match api {
            EmbeddingApi::Ollama => format!("{}/api/tags", self.base_url.trim_end_matches('/')),
            // OpenAI-compatible servers have no /api/tags; /v1/models is the
            // equivalent. Without this a healthy llama.cpp reported itself
            // unavailable.
            //
            // The route comes from the same `openai_api_root` the embed call
            // uses, so the check cannot pass on a URL shape the embed call
            // gets wrong (see that function).
            EmbeddingApi::OpenAiCompatible => format!("{}/models", openai_api_root(&self.base_url)),
            EmbeddingApi::Synthetic => unreachable!("handled above"),
        };

        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| EmbeddingError::Unavailable(e.to_string()))?;

        if !resp.status().is_success() {
            return Err(EmbeddingError::Unavailable(format!(
                "status {} from GET {url}",
                resp.status()
            )));
        }

        match api {
            EmbeddingApi::Ollama => {
                let body: OllamaTagsResponse = resp
                    .json()
                    .await
                    .map_err(|e| EmbeddingError::BadResponse(e.to_string()))?;
                if !is_model_loaded(&body.models, &self.model) {
                    return Err(EmbeddingError::RequestFailed(format!(
                        "model '{}' not loaded; loaded models: {}",
                        self.model,
                        body.models
                            .iter()
                            .map(|m| m.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
            EmbeddingApi::OpenAiCompatible => {
                // A successful status is the whole check, deliberately. The body
                // shape is NOT portable: OpenAI returns {"data":[...]} while
                // llama.cpp returns {"models":[...]}, so parsing it would make
                // this fail against a healthy server for no benefit.
                //
                // Nor is the model name checked: single-model servers report the
                // gguf filename or --alias, not the configured model name. A
                // genuinely wrong model still fails loudly on the first embed
                // with DimensionMismatch.
            }
            EmbeddingApi::Synthetic => unreachable!("handled above"),
        }

        Ok(())
    }
}

/// Read an explicit private local bearer file without exposing its path or
/// contents in errors. Shared by whatever serves the endpoint, so caller and server
/// enforce the same bounded token format. A trailing line ending is allowed.
pub fn read_local_bearer_file(path: &std::path::Path) -> Result<String, EmbeddingError> {
    use std::io::Read;
    let invalid =
        || EmbeddingError::RequestFailed("invalid embedding bearer credential file".into());
    let metadata = std::fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > 4098 {
        return Err(invalid());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(invalid());
        }
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(4099).read_to_end(&mut bytes))
        .map_err(|_| invalid())?;
    let token = std::str::from_utf8(&bytes)
        .map_err(|_| invalid())?
        .trim_end_matches(['\r', '\n']);
    if token.is_empty()
        || token.len() > 4096
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
    {
        return Err(invalid());
    }
    Ok(token.to_owned())
}

/// A change in whether a repeated operation is succeeding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeEdge {
    /// Same state as the previous call: log nothing above DEBUG.
    Unchanged,
    /// The first failure after a success (or the first call ever failing).
    StartedFailing,
    /// The first success after one or more failures.
    Recovered,
}

/// Reports the EDGES of a per-call failure, not every event.
///
/// Query embeddings run on every search. Logging each failure at WARN would
/// bury the one line that matters under thousands; logging them at DEBUG (as
/// search did) made a total outage invisible. This keeps one bit per stream so
/// the caller logs two lines per outage however long it lasts.
#[derive(Debug, Default)]
pub struct FailureEdges {
    failing: std::sync::atomic::AtomicBool,
}

impl FailureEdges {
    /// Record one outcome and say whether it crossed an edge.
    pub fn record(&self, succeeded: bool) -> OutcomeEdge {
        let was_failing = self
            .failing
            .swap(!succeeded, std::sync::atomic::Ordering::Relaxed);
        match (was_failing, succeeded) {
            (false, false) => OutcomeEdge::StartedFailing,
            (true, true) => OutcomeEdge::Recovered,
            _ => OutcomeEdge::Unchanged,
        }
    }
}

/// What the background embedding probe believes about the provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeState {
    /// Not yet answered since startup, still inside the startup grace.
    Starting,
    Available,
    Unavailable,
}

/// A transition the background probe must log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeTransition {
    None,
    /// Answered for the first time, or again after being unavailable.
    BecameAvailable,
    /// Never answered within the startup grace, or stopped answering.
    BecameUnavailable,
}

/// Schedule and state for the long-lived embedding health probe.
///
/// On a fresh install llama-server comes up tens of minutes after the memory
/// server (it downloads a model first), so a probe that gives up after half a
/// minute leaves a warning standing that stops being true. This keeps probing
/// for the life of the process, cheaply:
///
/// - `STARTUP_GRACE_ATTEMPTS` probes `MIN_DELAY` apart, so the ordinary race
///   with llama-server's bind is not reported as an outage;
/// - then exponential backoff capped at `MAX_DELAY` while unavailable, one
///   local GET a minute at worst;
/// - `HEALTHY_INTERVAL` between probes while available, so a later outage is
///   noticed.
///
/// Pure state: the caller owns the clock and the logging, so every transition
/// is unit-testable without sleeping.
#[derive(Debug, Clone)]
pub struct EmbeddingProbe {
    state: ProbeState,
    consecutive_failures: u32,
    /// Failures since entering `Unavailable`; drives the backoff so a later
    /// outage backs off the same way a missing-at-startup provider does.
    unavailable_failures: u32,
}

impl Default for EmbeddingProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl EmbeddingProbe {
    pub const MIN_DELAY: std::time::Duration = std::time::Duration::from_secs(3);
    pub const MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
    pub const HEALTHY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
    pub const STARTUP_GRACE_ATTEMPTS: u32 = 10;

    pub fn new() -> Self {
        Self {
            state: ProbeState::Starting,
            consecutive_failures: 0,
            unavailable_failures: 0,
        }
    }

    pub fn state(&self) -> ProbeState {
        self.state
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Record one probe outcome and return the transition to log, if any.
    pub fn observe(&mut self, healthy: bool) -> ProbeTransition {
        if healthy {
            self.consecutive_failures = 0;
            self.unavailable_failures = 0;
            let was = std::mem::replace(&mut self.state, ProbeState::Available);
            return if was == ProbeState::Available {
                ProbeTransition::None
            } else {
                ProbeTransition::BecameAvailable
            };
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        match self.state {
            ProbeState::Available => {
                self.state = ProbeState::Unavailable;
                self.unavailable_failures = 1;
                ProbeTransition::BecameUnavailable
            }
            ProbeState::Starting if self.consecutive_failures >= Self::STARTUP_GRACE_ATTEMPTS => {
                self.state = ProbeState::Unavailable;
                self.unavailable_failures = 1;
                ProbeTransition::BecameUnavailable
            }
            ProbeState::Starting => ProbeTransition::None,
            ProbeState::Unavailable => {
                self.unavailable_failures = self.unavailable_failures.saturating_add(1);
                ProbeTransition::None
            }
        }
    }

    /// How long to wait before the next probe.
    pub fn next_delay(&self) -> std::time::Duration {
        match self.state {
            ProbeState::Available => Self::HEALTHY_INTERVAL,
            ProbeState::Starting => Self::MIN_DELAY,
            ProbeState::Unavailable => {
                // Each failure while unavailable doubles the delay from
                // MIN_DELAY. The shift is clamped so it cannot overflow
                // however long the provider stays down.
                let doublings = self.unavailable_failures.min(16);
                Self::MIN_DELAY
                    .saturating_mul(1u32 << doublings)
                    .min(Self::MAX_DELAY)
            }
        }
    }
}

/// The OpenAI-compatible API root for a configured base URL, always ending in
/// exactly one `/v1` and no trailing slash.
///
/// A base URL may be written with or without the version segment:
///
/// ```text
/// http://127.0.0.1:33777        (bare host, as most docs show)
/// http://127.0.0.1:33777/v1     (as the installer writes it)
/// ```
///
/// Both the embed call and the health check build their routes from this one
/// function. They used to each append `/v1/...` themselves; the health check
/// learned to tolerate a trailing `/v1` and the embed call did not, so on a
/// real install the check passed while every embedding went to
/// `/v1/v1/embeddings` and 404'd.
fn openai_api_root(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let unversioned = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    format!("{unversioned}/v1")
}

fn synthetic_embedding(text: &str, dimensions: u32) -> Vec<f32> {
    let dimensions = dimensions.max(1) as usize;
    let mut out = Vec::with_capacity(dimensions);
    let mut counter = 0u64;

    while out.len() < dimensions {
        let mut hasher = Sha256::new();
        hasher.update(counter.to_le_bytes());
        hasher.update(text.as_bytes());
        for byte in hasher.finalize() {
            if out.len() == dimensions {
                break;
            }
            out.push((byte as f32 / 127.5) - 1.0);
        }
        counter += 1;
    }

    out
}

fn chunk_text_for_embedding(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    if text.is_empty() {
        return vec![String::new()];
    }

    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;

    for ch in text.chars() {
        if current_chars == max_chars {
            chunks.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current.push(ch);
        current_chars += 1;
    }

    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Shape of Ollama's `/api/tags` response (subset we care about).
#[derive(Deserialize)]
struct OllamaTagsResponse {
    models: Vec<OllamaLoadedModel>,
}

#[derive(Deserialize)]
struct OllamaLoadedModel {
    name: String,
}

/// Check if a model matching `target` is in the loaded list.
///
/// Ollama appends `:latest` to unqualified names (`nomic-embed-text` becomes
/// `nomic-embed-text:latest` in the tags output). Match on both the full name
/// and the prefix-before-colon so config can specify either form.
fn is_model_loaded(loaded: &[OllamaLoadedModel], target: &str) -> bool {
    loaded.iter().any(|m| {
        m.name == target
            || m.name.split(':').next() == Some(target)
            || target.split(':').next() == m.name.split(':').next()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    #[test]
    fn client_creation_with_defaults() {
        let config = EmbeddingConfig::default();
        let client = EmbeddingClient::new(&config);
        assert_eq!(client.dimensions, 768);
        assert_eq!(client.model, "nomic-embed-text-v2-moe");
        assert_eq!(client.max_input_chars, 6_000);
    }

    #[test]
    fn embedding_chunks_keep_oversized_input_below_configured_limit() {
        let chunks = chunk_text_for_embedding("abcdefghijklmnop", 5);
        assert_eq!(chunks, vec!["abcde", "fghij", "klmno", "p"]);
        assert!(chunks.iter().all(|chunk| chunk.len() <= 5));
    }

    #[tokio::test]
    async fn synthetic_provider_returns_deterministic_local_vectors() {
        let config = EmbeddingConfig {
            provider: "synthetic".into(),
            ollama_base_url: String::new(),
            model: "synthetic-ci".into(),
            dimensions: 8,
            ..EmbeddingConfig::default()
        };
        let client = EmbeddingClient::new(&config);

        client.health_check().await.unwrap();
        let first = client
            .embed("same input", EmbeddingTask::Document)
            .await
            .unwrap();
        let second = client
            .embed("same input", EmbeddingTask::Document)
            .await
            .unwrap();
        let different = client
            .embed("different input", EmbeddingTask::Document)
            .await
            .unwrap();

        assert_eq!(first.len(), 8);
        assert_eq!(first, second);
        assert_ne!(first, different);
    }

    #[tokio::test]
    async fn embed_sends_long_inputs_as_bounded_chunks_and_averages_vectors() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[1.0,3.0],[3.0,5.0],[5.0,7.0]]}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            max_input_chars: 4,
            ..EmbeddingConfig::default()
        };

        let embedding = EmbeddingClient::new(&config)
            .embed("aaaabbbbcccc", EmbeddingTask::Document)
            .await
            .unwrap();

        assert_eq!(embedding, vec![3.0, 5.0]);
        let bodies = requests.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1, "the pieces go in one array request");
        assert!(bodies.iter().all(|body| body.contains("\"input\":[")));
        assert!(bodies.iter().any(|body| body.contains("aaaa")));
        assert!(bodies.iter().any(|body| body.contains("bbbb")));
        assert!(bodies.iter().any(|body| body.contains("cccc")));
        handle.join().unwrap();
    }

    /// A server that embeds inputs up to `limit` chars and answers longer ones
    /// the way llama-server does: 500 with "input (N tokens) is too large".
    /// Serves at most `max_requests` connections; records each input.
    /// Each input the server saw, and whether it fit.
    pub(crate) type SeenInputs = Arc<Mutex<Vec<(String, bool)>>>;

    pub(crate) fn spawn_context_limited_server(
        limit: usize,
        max_requests: usize,
    ) -> (String, SeenInputs) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let body = read_http_body(&mut stream);
                let inputs = request_inputs(&body);
                // Like llama-server: one over-long input fails the request.
                let fits = inputs.iter().all(|input| input.chars().count() <= limit);
                captured
                    .lock()
                    .unwrap()
                    .extend(inputs.iter().map(|input| (input.clone(), fits)));
                let (status, reply) = if fits {
                    let vectors = vec!["[1.0,1.0]"; inputs.len()].join(",");
                    ("200 OK", format!("{{\"embeddings\":[{vectors}]}}"))
                } else {
                    (
                        "500 Internal Server Error",
                        "{\"error\":{\"code\":500,\"message\":\"input (900 tokens) is too large to process. increase the physical batch size (current batch size: 512)\",\"type\":\"server_error\"}}".to_string(),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// The `input` of an embedding request: one string, or each of an array.
    fn request_inputs(body: &str) -> Vec<String> {
        let request: serde_json::Value = serde_json::from_str(body).unwrap();
        match &request["input"] {
            serde_json::Value::Array(items) => items
                .iter()
                .map(|item| item.as_str().unwrap().to_string())
                .collect(),
            other => vec![other.as_str().unwrap().to_string()],
        }
    }

    /// One request a [`spawn_piece_server`] saw.
    #[derive(Debug, Clone)]
    pub(crate) struct SeenRequest {
        pub array: bool,
        pub inputs: Vec<String>,
        pub answered: u16,
    }

    /// An OpenAI-compatible server that records every request. With
    /// `accepts_arrays` false it answers an array input the way a server
    /// that only takes a string does (400, "expected a string"). The first
    /// request with an input containing `refuse_once` gets a 503.
    pub(crate) fn spawn_piece_server(
        accepts_arrays: bool,
        refuse_once: Option<&'static str>,
        max_requests: usize,
    ) -> (String, Arc<Mutex<Vec<SeenRequest>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        thread::spawn(move || {
            let mut refused = false;
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let body = read_http_body(&mut stream);
                let array =
                    serde_json::from_str::<serde_json::Value>(&body).unwrap()["input"].is_array();
                let inputs = request_inputs(&body);
                let hit = refuse_once
                    .is_some_and(|marker| inputs.iter().any(|input| input.contains(marker)));
                let (status, reply) = if array && !accepts_arrays {
                    (
                        400,
                        "{\"error\":\"invalid type: sequence, expected a string\"}".to_string(),
                    )
                } else if hit && !refused {
                    refused = true;
                    (503, "{\"error\":\"server busy\"}".to_string())
                } else {
                    let data: Vec<String> = (0..inputs.len())
                        .map(|i| format!("{{\"embedding\":[1.0,1.0],\"index\":{i}}}"))
                        .collect();
                    (200, format!("{{\"data\":[{}]}}", data.join(",")))
                };
                captured.lock().unwrap().push(SeenRequest {
                    array,
                    inputs,
                    answered: status,
                });
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn piece_client(base_url: String, max_input_chars: usize) -> EmbeddingClient {
        EmbeddingClient::new(&EmbeddingConfig {
            provider: "llamacpp".into(),
            base_url,
            dimensions: 2,
            max_input_chars,
            ..EmbeddingConfig::default()
        })
    }

    /// Eight pieces of [`PIECE`] chars each, numbered so each is
    /// recognisable: "p1-aaa…a " .. "p8-aaa…a ". 40 chars, so a piece is
    /// long enough to halve.
    const PIECE: usize = 40;

    fn piece(i: usize) -> String {
        format!("p{i}-{} ", "a".repeat(PIECE - 4))
    }

    fn eight_pieces() -> String {
        (1..=8).map(piece).collect()
    }

    /// Embedding every piece of a 512 KiB chunk would take ~560 requests. A
    /// text longer than `MAX_PIECES` pieces is embedded from that many
    /// pieces, spread evenly over the whole text.
    #[tokio::test]
    async fn a_full_size_chunk_is_embedded_from_at_most_eight_pieces() {
        let (base_url, seen) = spawn_piece_server(false, None, 64);
        let client = piece_client(base_url, 1_000);
        let text: String = (0..524_288 / 8)
            .map(|i| format!("{:07} ", i % 10_000_000))
            .collect();

        let embedded = client
            .embed_text(&text, EmbeddingTask::Document)
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        let embedded_inputs: Vec<&String> = seen
            .iter()
            .filter(|r| r.answered == 200)
            .flat_map(|r| &r.inputs)
            .collect();
        assert!(
            seen.iter().filter(|r| !r.array).count() <= 8,
            "{} requests for one chunk",
            seen.len()
        );
        assert_eq!(embedded_inputs.len(), 8);
        assert_eq!(embedded.pieces, 525);
        assert_eq!(embedded.pieces_embedded, 8);
        // Spread over the whole text: the first piece and the last are in.
        let pieces = chunk_text_for_embedding(&text, 1_000);
        assert_eq!(embedded_inputs[0], &pieces[0]);
        assert_eq!(embedded_inputs[7], pieces.last().unwrap());
    }

    /// A text within the cap is embedded whole and is not reported sampled.
    #[tokio::test]
    async fn a_text_within_the_cap_is_not_sampled() {
        let (base_url, _seen) = spawn_piece_server(true, None, 4);
        let embedded = piece_client(base_url, PIECE)
            .embed_text(&eight_pieces(), EmbeddingTask::Document)
            .await
            .unwrap();
        assert_eq!((embedded.pieces, embedded.pieces_embedded), (8, 8));
    }

    /// A piece that fails must not cost the pieces already embedded: only
    /// the failed piece is halved and resent. Before, the whole text failed
    /// and the backfill's next attempt started from piece 1 again.
    #[tokio::test]
    async fn a_failed_piece_is_resent_alone_and_completed_pieces_are_kept() {
        let (base_url, seen) = spawn_piece_server(false, Some("p5-"), 64);
        let client = piece_client(base_url, PIECE);

        let vector = client
            .embed(&eight_pieces(), EmbeddingTask::Document)
            .await
            .unwrap();

        assert_eq!(vector, vec![1.0, 1.0]);
        let seen = seen.lock().unwrap().clone();
        let singles: Vec<&SeenRequest> = seen.iter().filter(|r| !r.array).collect();
        for i in 1..=4 {
            let marker = format!("p{i}-");
            let sent = singles
                .iter()
                .filter(|r| r.inputs[0].contains(&marker))
                .count();
            assert_eq!(sent, 1, "piece {i} was sent {sent} times: {seen:?}");
        }
        let refused: Vec<&&SeenRequest> = singles.iter().filter(|r| r.answered == 503).collect();
        assert_eq!(refused.len(), 1, "{seen:?}");
        // The refused piece came back in two halves, each embedded.
        let halves: Vec<&String> = singles
            .iter()
            .filter(|r| r.answered == 200)
            .map(|r| &r.inputs[0])
            .filter(|input| piece(5).contains(input.as_str()) && input.len() < PIECE)
            .collect();
        assert_eq!(halves.len(), 2, "{seen:?}");
    }

    /// The pieces of one text go in one request when the server takes an
    /// array input (/v1/embeddings does).
    #[tokio::test]
    async fn a_capped_chunk_is_one_request_to_a_server_that_takes_arrays() {
        let (base_url, seen) = spawn_piece_server(true, None, 64);
        let client = piece_client(base_url, PIECE);
        let text = eight_pieces().repeat(10);

        let embedded = client
            .embed_text(&text, EmbeddingTask::Document)
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0].array);
        assert_eq!(seen[0].inputs.len(), 8);
        assert_eq!(embedded.pieces_embedded, 8);
    }

    /// A server that refuses an array is detected once; the client sends one
    /// request per piece from then on and does not retry the array.
    #[tokio::test]
    async fn a_server_that_refuses_arrays_is_sent_one_piece_per_request() {
        let (base_url, seen) = spawn_piece_server(false, None, 64);
        let client = piece_client(base_url, PIECE);
        for _ in 0..2 {
            client
                .embed(&eight_pieces(), EmbeddingTask::Document)
                .await
                .unwrap();
        }
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.iter().filter(|r| r.array).count(), 1, "{seen:?}");
        assert_eq!(seen.iter().filter(|r| !r.array).count(), 16, "{seen:?}");
    }

    /// A server that fails every request costs a bounded number of
    /// requests, then the text fails by name: no partial average.
    #[tokio::test]
    async fn a_failing_server_costs_a_bounded_number_of_requests() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(Mutex::new(0usize));
        let counted = Arc::clone(&count);
        thread::spawn(move || {
            for _ in 0..64 {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                read_http_body(&mut stream);
                *counted.lock().unwrap() += 1;
                let reply = "{\"error\":\"down\"}";
                let response = format!(
                    "HTTP/1.1 503 X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        let error = piece_client(format!("http://{addr}"), PIECE)
            .embed(&eight_pieces(), EmbeddingTask::Document)
            .await
            .unwrap_err();
        assert!(matches!(error, EmbeddingError::RequestFailed(_)), "{error}");
        assert_eq!(*count.lock().unwrap(), 1 + PIECE_RETRIES);
    }

    fn read_http_body(stream: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "client closed before sending a whole request");
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw).to_string();
            let Some(split) = text.find("\r\n\r\n") else {
                continue;
            };
            let length = text[..split]
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if raw.len() >= split + 4 + length {
                return String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string();
            }
        }
    }

    fn words(count: usize) -> String {
        (0..count)
            .map(|i| format!("w{i:04}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// The default max_input_chars (6,000) is far above a 512-token model's
    /// context. Every dream chunk over the real limit came back 500 and was
    /// stored with no vector. The client must fit the model it is talking to.
    #[tokio::test]
    async fn an_input_over_the_model_context_is_split_until_it_fits() {
        let (base_url, seen) = spawn_context_limited_server(100, 64);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..EmbeddingConfig::default()
        };
        assert!(
            config.max_input_chars > 450,
            "the test needs the default to overshoot"
        );
        let client = EmbeddingClient::new(&config);
        let text = words(90); // 90 * 6 - 1 = 539 chars

        let vector = client.embed(&text, EmbeddingTask::Document).await.unwrap();

        assert_eq!(vector, vec![1.0, 1.0]);
        let accepted: Vec<String> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, fits)| *fits)
            .map(|(input, _)| input.clone())
            .collect();
        for word in text.split(' ') {
            assert!(
                accepted.iter().any(|piece| piece.contains(word)),
                "{word} never reached the model in an accepted request"
            );
        }
    }

    /// Once the client has met the model's limit it starts below it, rather
    /// than paying a rejected request for every later input.
    #[tokio::test]
    async fn the_learned_limit_is_kept_for_later_inputs() {
        let (base_url, seen) = spawn_context_limited_server(100, 64);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..EmbeddingConfig::default()
        };
        let client = EmbeddingClient::new(&config);
        client
            .embed(&words(90), EmbeddingTask::Document)
            .await
            .unwrap();
        let rejected_before = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, fits)| !fits)
            .count();
        assert!(rejected_before > 0);

        client
            .embed(&words(80), EmbeddingTask::Document)
            .await
            .unwrap();

        let rejected_after = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, fits)| !fits)
            .count();
        assert_eq!(
            rejected_before, rejected_after,
            "the second input was sent over the limit again"
        );
    }

    /// An input that cannot fit even when split small is a named error, and
    /// the client stops after a bounded number of requests.
    #[tokio::test]
    async fn an_input_that_never_fits_is_a_named_error_after_bounded_attempts() {
        let (base_url, seen) = spawn_context_limited_server(0, 64);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..EmbeddingConfig::default()
        };
        let error = EmbeddingClient::new(&config)
            .embed(&words(90), EmbeddingTask::Document)
            .await
            .unwrap_err();
        assert!(
            matches!(error, EmbeddingError::InputTooLarge { .. }),
            "{error}"
        );
        assert!(seen.lock().unwrap().len() < 32, "unbounded splitting");
    }

    // ---- task-instruction prefixes -------------------------------------
    //
    // Some embedding models require a task prefix on every input string:
    // nomic wants "search_document: " / "search_query: ", e5 wants
    // "passage: " / "query: ", and gte and bge-m3 want none at all. The
    // prefixes therefore live in CONFIG rather than in code, and default to
    // empty so a model that needs none is unaffected.

    #[tokio::test]
    async fn document_task_prepends_the_configured_document_prefix() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[1.0,2.0]]}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            document_prefix: "search_document: ".into(),
            query_prefix: "search_query: ".into(),
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config)
            .embed("the content", EmbeddingTask::Document)
            .await
            .unwrap();

        let bodies = requests.lock().unwrap().clone();
        assert_eq!(bodies.len(), 1);
        assert!(
            bodies[0].contains("search_document: the content"),
            "document embedding must carry the document prefix, got: {}",
            bodies[0]
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn query_task_prepends_the_configured_query_prefix() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[1.0,2.0]]}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            document_prefix: "search_document: ".into(),
            query_prefix: "search_query: ".into(),
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config)
            .embed("the question", EmbeddingTask::Query)
            .await
            .unwrap();

        let bodies = requests.lock().unwrap().clone();
        assert!(
            bodies[0].contains("search_query: the question"),
            "query embedding must carry the query prefix, got: {}",
            bodies[0]
        );
        assert!(
            !bodies[0].contains("search_document"),
            "query must not carry the document prefix"
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn unconfigured_prefixes_send_the_text_unchanged() {
        // The provider-agnostic default. A model that wants no prefix — gte,
        // bge-m3 — must behave exactly as it did before prefixes existed, so
        // switching providers is a config edit and not a code change.
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[1.0,2.0]]}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config)
            .embed("bare text", EmbeddingTask::Document)
            .await
            .unwrap();

        let bodies = requests.lock().unwrap().clone();
        assert!(
            bodies[0].contains("\"bare text\""),
            "unconfigured prefixes must not alter the input, got: {}",
            bodies[0]
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn prefix_is_applied_to_every_chunk_not_only_the_first() {
        // Each chunk is a separate string sent to the model, and a model that
        // wants an instruction prefix wants it on each one. Prefixing only the
        // first chunk would leave every later chunk off-distribution — and
        // would look correct in any test that only embedded short text.
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[1.0,1.0],[1.0,1.0],[1.0,1.0]]}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            // Budget of 8 with a 4-char prefix leaves 4 chars of content per
            // chunk, so 12 characters of input is exactly three chunks.
            max_input_chars: 8,
            document_prefix: "doc:".into(),
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config)
            .embed("aaaabbbbcccc", EmbeddingTask::Document)
            .await
            .unwrap();

        let bodies = requests.lock().unwrap().clone();
        assert_eq!(
            bodies.len(),
            1,
            "expected one array request, got {bodies:?}"
        );
        let body = &bodies[0];
        assert!(
            body.contains("[\"doc:aaaa\",\"doc:bbbb\",\"doc:cccc\"]"),
            "every chunk must carry the prefix: {body}"
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn synthetic_vectors_differ_by_task_so_behaviour_is_uniform() {
        // Synthetic returns before any HTTP call, so it would be easy to skip
        // prefixing there. Skipping it would make synthetic the one provider
        // whose vectors ignore the task, which is exactly the kind of
        // per-provider special case that hides a bug in tests.
        let config = EmbeddingConfig {
            provider: "synthetic".into(),
            ollama_base_url: String::new(),
            model: "synthetic-ci".into(),
            dimensions: 8,
            document_prefix: "search_document: ".into(),
            query_prefix: "search_query: ".into(),
            ..EmbeddingConfig::default()
        };
        let client = EmbeddingClient::new(&config);

        let doc = client.embed("same", EmbeddingTask::Document).await.unwrap();
        let query = client.embed("same", EmbeddingTask::Query).await.unwrap();

        assert_ne!(
            doc, query,
            "the same text embedded as document and as query must differ once prefixes are configured"
        );
    }

    // ---- vector provenance ---------------------------------------------

    #[test]
    fn a_vector_with_no_provenance_is_never_current() {
        // THE RULE. A vector whose recipe is unknown predates provenance
        // tracking, which means it predates task prefixes, which means it is
        // in a different embedding space from everything written since.
        //
        // Treating unknown as current would silently mix spaces and produce
        // confident, wrong rankings — so unknown is stale, always, and the
        // burden of proof is on being current rather than on being broken.
        let current = EmbeddingRecipe::from_config(&EmbeddingConfig::default());

        assert!(
            !current.matches(None),
            "a vector with no recorded recipe must never be treated as current"
        );
    }

    #[test]
    fn an_empty_recorded_recipe_is_treated_as_absent() {
        // A blank column is what a partially-migrated row looks like. It is
        // absence wearing a value's clothing, and must not compare equal to a
        // config that happens to have empty prefixes.
        let current = EmbeddingRecipe::from_config(&EmbeddingConfig::default());
        assert!(!current.matches(Some("")));
    }

    #[test]
    fn the_same_configuration_always_yields_the_same_recipe() {
        let a = EmbeddingRecipe::from_config(&EmbeddingConfig::default());
        let b = EmbeddingRecipe::from_config(&EmbeddingConfig::default());
        assert_eq!(a, b);
        assert!(a.matches(Some(b.as_str())));
    }

    #[test]
    fn changing_only_the_prefixes_changes_the_recipe() {
        // The case that motivated provenance. Same model, same dimensions,
        // different prefixes — vectors that look identical in every stored
        // field and are not comparable.
        let unprefixed = EmbeddingRecipe::from_config(&EmbeddingConfig::default());
        let prefixed = EmbeddingRecipe::from_config(&EmbeddingConfig {
            document_prefix: "search_document: ".into(),
            query_prefix: "search_query: ".into(),
            ..EmbeddingConfig::default()
        });

        assert_ne!(unprefixed, prefixed);
        assert!(
            !prefixed.matches(Some(unprefixed.as_str())),
            "a vector embedded without prefixes must not pass as current once prefixes are configured"
        );
    }

    #[test]
    fn changing_the_model_or_dimensions_changes_the_recipe() {
        let base = EmbeddingRecipe::from_config(&EmbeddingConfig::default());

        let other_model = EmbeddingRecipe::from_config(&EmbeddingConfig {
            model: "bge-m3".into(),
            ..EmbeddingConfig::default()
        });
        let other_dims = EmbeddingRecipe::from_config(&EmbeddingConfig {
            dimensions: 1024,
            ..EmbeddingConfig::default()
        });

        assert_ne!(base, other_model);
        assert_ne!(base, other_dims);
    }

    #[test]
    fn recipe_fields_cannot_collide_across_boundaries() {
        // Without a separator, model "ab" + prefix "c" and model "a" +
        // prefix "bc" would produce the same string and two incompatible
        // spaces would compare as one.
        let left = EmbeddingRecipe::from_config(&EmbeddingConfig {
            model: "ab".into(),
            document_prefix: "c".into(),
            ..EmbeddingConfig::default()
        });
        let right = EmbeddingRecipe::from_config(&EmbeddingConfig {
            model: "a".into(),
            document_prefix: "bc".into(),
            ..EmbeddingConfig::default()
        });
        assert_ne!(left, right);
    }

    #[test]
    fn a_provider_switch_alone_does_not_invalidate_vectors() {
        // Ollama and llama.cpp serving the same model at the same dimensions
        // produce interchangeable vectors. Treating a provider change as a
        // re-embed trigger would force backfills that change nothing.
        let ollama = EmbeddingRecipe::from_config(&EmbeddingConfig {
            provider: "ollama".into(),
            ..EmbeddingConfig::default()
        });
        let llamacpp = EmbeddingRecipe::from_config(&EmbeddingConfig {
            provider: "llamacpp".into(),
            ..EmbeddingConfig::default()
        });
        assert_eq!(ollama, llamacpp);
    }

    #[tokio::test]
    async fn embed_rejects_ollama_error_payload_even_when_http_status_is_success() {
        let (base_url, _requests, handle) =
            spawn_embedding_server(vec!["{\"error\":\"input exceeds context length\"}"]);
        let config = EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            max_input_chars: 100,
            ..EmbeddingConfig::default()
        };

        let err = EmbeddingClient::new(&config)
            .embed("too long", EmbeddingTask::Document)
            .await
            .unwrap_err();
        assert!(
            matches!(err, EmbeddingError::BadResponse(_)),
            "HTTP 200 with an Ollama error payload must fail hard, got {err:?}"
        );
        handle.join().unwrap();
    }

    /// llama.cpp, vLLM, LM Studio and OpenAI all speak the same embeddings
    /// shape; Ollama does not. The client was hardcoded to Ollama's
    /// `/api/embed` + `{"embeddings":[[..]]}`, so none of the others could be
    /// used as a runtime at all.
    #[tokio::test]
    async fn openai_compatible_provider_uses_the_v1_embeddings_contract() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"data\":[{\"embedding\":[1.0,2.0],\"index\":0}]}"]);
        let config = EmbeddingConfig {
            provider: "openai_compatible".into(),
            base_url: base_url.clone(),
            model: "nomic-embed-text-v2-moe".into(),
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        let embedding = EmbeddingClient::new(&config)
            .embed("hello", EmbeddingTask::Document)
            .await
            .unwrap();

        assert_eq!(embedding, vec![1.0, 2.0]);
        let body = requests.lock().unwrap()[0].clone();
        assert!(
            body.starts_with("POST /v1/embeddings "),
            "must POST the OpenAI route, got: {}",
            body.lines().next().unwrap_or_default()
        );
        assert!(
            body.contains("\"model\":\"nomic-embed-text-v2-moe\""),
            "{body}"
        );
        assert!(body.contains("\"input\":"), "{body}");
        handle.join().unwrap();
    }

    /// Existing Ollama installs must keep working byte for byte: same route,
    /// same request shape, same response shape.
    #[tokio::test]
    async fn ollama_provider_is_unchanged() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"embeddings\":[[4.0,5.0]]}"]);
        let config = EmbeddingConfig {
            provider: "ollama".into(),
            ollama_base_url: base_url,
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        let embedding = EmbeddingClient::new(&config)
            .embed("hello", EmbeddingTask::Document)
            .await
            .unwrap();

        assert_eq!(embedding, vec![4.0, 5.0]);
        let body = requests.lock().unwrap()[0].clone();
        assert!(
            body.starts_with("POST /api/embed "),
            "Ollama must keep its own route, got: {}",
            body.lines().next().unwrap_or_default()
        );
        handle.join().unwrap();
    }

    /// LM Studio was already named in the config docs as an OpenAI-compatible
    /// server; it must route there rather than silently falling back to Ollama.
    #[tokio::test]
    async fn lmstudio_and_llamacpp_aliases_route_to_the_openai_contract() {
        for provider in ["lmstudio", "llamacpp", "llama.cpp", "openai", "vllm"] {
            let (base_url, requests, handle) =
                spawn_embedding_server(vec!["{\"data\":[{\"embedding\":[7.0]}]}"]);
            let config = EmbeddingConfig {
                provider: provider.into(),
                base_url: base_url.clone(),
                dimensions: 1,
                ..EmbeddingConfig::default()
            };

            EmbeddingClient::new(&config)
                .embed("x", EmbeddingTask::Document)
                .await
                .unwrap();

            let body = requests.lock().unwrap()[0].clone();
            assert!(
                body.starts_with("POST /v1/embeddings "),
                "{provider} must use the OpenAI route"
            );
            handle.join().unwrap();
        }
    }

    /// Config written before this change has no `base_url`, only
    /// `ollama_base_url`. Those files must keep working untouched.
    #[tokio::test]
    async fn base_url_falls_back_to_ollama_base_url_for_existing_configs() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"data\":[{\"embedding\":[9.0]}]}"]);
        let config = EmbeddingConfig {
            provider: "openai_compatible".into(),
            ollama_base_url: base_url,
            dimensions: 1,
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config)
            .embed("x", EmbeddingTask::Document)
            .await
            .unwrap();
        assert!(requests.lock().unwrap()[0].starts_with("POST /v1/embeddings "));
        handle.join().unwrap();
    }

    /// An unknown provider must fail loudly rather than quietly behaving like
    /// Ollama and producing confusing 404s from someone else's server.
    #[tokio::test]
    async fn unknown_provider_fails_with_a_named_error() {
        let config = EmbeddingConfig {
            provider: "definitely-not-a-runtime".into(),
            base_url: "http://127.0.0.1:9".into(),
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        let err = EmbeddingClient::new(&config)
            .embed("x", EmbeddingTask::Document)
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("definitely-not-a-runtime"),
            "the error must name the unsupported provider: {message}"
        );
    }

    /// The health check was Ollama-only (`/api/tags` + loaded-model list). An
    /// OpenAI-compatible server has no such route, so a perfectly healthy
    /// llama.cpp would report itself unavailable.
    #[tokio::test]
    async fn health_check_uses_the_right_route_per_protocol() {
        let (base_url, requests, handle) =
            spawn_embedding_server(vec!["{\"object\":\"list\",\"data\":[{\"id\":\"nomic\"}]}"]);
        let config = EmbeddingConfig {
            provider: "llamacpp".into(),
            base_url: base_url.clone(),
            model: "nomic".into(),
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config).health_check().await.unwrap();

        let request = requests.lock().unwrap()[0].clone();
        assert!(
            request.starts_with("GET /v1/models "),
            "OpenAI-compatible health must query /v1/models, got: {}",
            request.lines().next().unwrap_or_default()
        );
        handle.join().unwrap();
    }

    /// A base_url that already ends in `/v1` must not become `/v1/v1/models`.
    ///
    /// This is what ships. The installer writes
    ///
    ///     [embeddings] base_url = "http://127.0.0.1:33777/v1"
    ///
    /// and the health check appended `/v1/models` to it, so it requested
    /// /v1/v1/models and got 404 every time -- on a llama-server that answers
    /// /v1/models with 200. The check could never pass on a real install.
    ///
    /// The test above cannot see this: it points at a bare `host:port` with no
    /// path, which is not the shape the product configures.
    #[tokio::test]
    async fn health_does_not_double_a_versioned_base_url() {
        let (base, requests, handle) =
            spawn_embedding_server(vec!["HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"]);

        let config = EmbeddingConfig {
            provider: "llamacpp".into(),
            // As the installer writes it.
            base_url: format!("{base}/v1"),
            model: "nomic".into(),
            dimensions: 2,
            ..EmbeddingConfig::default()
        };

        EmbeddingClient::new(&config).health_check().await.unwrap();

        let request = requests.lock().unwrap()[0].clone();
        let line = request.lines().next().unwrap_or_default().to_owned();
        assert!(
            line.starts_with("GET /v1/models "),
            "a base_url ending in /v1 must still query /v1/models, got: {line}"
        );
        assert!(
            !line.contains("/v1/v1/"),
            "the version segment was doubled: {line}"
        );
        handle.join().unwrap();
    }

    /// The embed call is the half that matters, and it had the same defect
    /// the health check was cured of: it appended `/v1/embeddings` to a
    /// base_url that already ended in `/v1`. Every query embedding on a real
    /// install went to /v1/v1/embeddings and 404'd, while the health check
    /// (fixed separately) reported the runtime healthy. Search then said
    /// `embedding_status: failed` with nothing at WARN to explain why.
    ///
    /// Every shape a person or the installer can write must reach exactly
    /// `POST /v1/embeddings` and `GET /v1/models`.
    #[tokio::test]
    async fn every_base_url_shape_reaches_the_same_v1_routes() {
        for suffix in ["", "/", "/v1", "/v1/"] {
            let (base, requests, handle) = spawn_embedding_server(vec![
                "{\"data\":[{\"embedding\":[3.0,4.0],\"index\":0}]}",
                "{\"object\":\"list\",\"data\":[]}",
            ]);
            let config = EmbeddingConfig {
                provider: "llamacpp".into(),
                base_url: format!("{base}{suffix}"),
                model: "nomic".into(),
                dimensions: 2,
                ..EmbeddingConfig::default()
            };
            let client = EmbeddingClient::new(&config);

            let embedding = client
                .embed("anything", EmbeddingTask::Document)
                .await
                .unwrap_or_else(|e| panic!("embed with base_url suffix {suffix:?} failed: {e}"));
            assert_eq!(embedding, vec![3.0, 4.0]);
            client
                .health_check()
                .await
                .unwrap_or_else(|e| panic!("health with base_url suffix {suffix:?} failed: {e}"));

            let captured = requests.lock().unwrap().clone();
            let embed_line = captured[0].lines().next().unwrap_or_default().to_owned();
            let health_line = captured[1].lines().next().unwrap_or_default().to_owned();
            assert!(
                embed_line.starts_with("POST /v1/embeddings "),
                "suffix {suffix:?} must POST /v1/embeddings, got: {embed_line}"
            );
            assert!(
                health_line.starts_with("GET /v1/models "),
                "suffix {suffix:?} must GET /v1/models, got: {health_line}"
            );
            handle.join().unwrap();
        }
    }

    #[test]
    fn failure_edges_report_only_the_first_failure_and_the_recovery() {
        let edges = FailureEdges::default();
        assert_eq!(edges.record(true), OutcomeEdge::Unchanged);
        assert_eq!(edges.record(false), OutcomeEdge::StartedFailing);
        for _ in 0..100 {
            assert_eq!(edges.record(false), OutcomeEdge::Unchanged);
        }
        assert_eq!(edges.record(true), OutcomeEdge::Recovered);
        assert_eq!(edges.record(true), OutcomeEdge::Unchanged);
        assert_eq!(edges.record(false), OutcomeEdge::StartedFailing);
    }

    #[test]
    fn failure_edges_report_a_failure_on_the_very_first_call() {
        // A search that fails before any has succeeded is the install case:
        // it must still reach WARN.
        let edges = FailureEdges::default();
        assert_eq!(edges.record(false), OutcomeEdge::StartedFailing);
    }

    #[test]
    fn probe_tolerates_the_startup_race_then_reports_unavailable_once() {
        let mut probe = EmbeddingProbe::new();
        for attempt in 1..EmbeddingProbe::STARTUP_GRACE_ATTEMPTS {
            assert_eq!(
                probe.observe(false),
                ProbeTransition::None,
                "attempt {attempt}"
            );
            assert_eq!(probe.next_delay(), EmbeddingProbe::MIN_DELAY);
        }
        assert_eq!(probe.observe(false), ProbeTransition::BecameUnavailable);
        assert_eq!(probe.state(), ProbeState::Unavailable);
        for _ in 0..50 {
            assert_eq!(probe.observe(false), ProbeTransition::None);
        }
    }

    #[test]
    fn probe_backs_off_to_the_cap_and_never_gives_up() {
        let mut probe = EmbeddingProbe::new();
        for _ in 0..EmbeddingProbe::STARTUP_GRACE_ATTEMPTS {
            probe.observe(false);
        }
        let mut delays = vec![probe.next_delay()];
        for _ in 0..200 {
            probe.observe(false);
            delays.push(probe.next_delay());
        }
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "{delays:?}");
        assert_eq!(delays[0], std::time::Duration::from_secs(6));
        assert_eq!(*delays.last().unwrap(), EmbeddingProbe::MAX_DELAY);
        // A server that appears 45 minutes later is still noticed.
        assert_eq!(probe.observe(true), ProbeTransition::BecameAvailable);
        assert_eq!(probe.next_delay(), EmbeddingProbe::HEALTHY_INTERVAL);
    }

    #[test]
    fn probe_reports_each_transition_of_a_later_outage() {
        let mut probe = EmbeddingProbe::new();
        assert_eq!(probe.observe(true), ProbeTransition::BecameAvailable);
        assert_eq!(probe.observe(true), ProbeTransition::None);
        // No grace once it has been seen healthy: an outage is an outage.
        assert_eq!(probe.observe(false), ProbeTransition::BecameUnavailable);
        assert_eq!(probe.next_delay(), std::time::Duration::from_secs(6));
        assert_eq!(probe.observe(false), ProbeTransition::None);
        assert_eq!(probe.observe(true), ProbeTransition::BecameAvailable);
        assert_eq!(probe.state(), ProbeState::Available);
    }

    #[test]
    fn openai_root_strips_one_version_segment_and_trailing_slashes() {
        assert_eq!(openai_api_root("http://h:1"), "http://h:1/v1");
        assert_eq!(openai_api_root("http://h:1/"), "http://h:1/v1");
        assert_eq!(openai_api_root("http://h:1/v1"), "http://h:1/v1");
        assert_eq!(openai_api_root("http://h:1/v1/"), "http://h:1/v1");
        assert_eq!(openai_api_root(" http://h:1/v1// "), "http://h:1/v1");
        // A proxy prefix is kept; only the version segment is normalised.
        assert_eq!(
            openai_api_root("https://gw.example/llm/v1"),
            "https://gw.example/llm/v1"
        );
        assert_eq!(
            openai_api_root("https://gw.example/llm"),
            "https://gw.example/llm/v1"
        );
    }

    fn spawn_embedding_server(
        responses: Vec<&'static str>,
    ) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let handle = thread::spawn(move || {
            for response_body in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    response_body.len(),
                    response_body
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), requests, handle)
    }

    fn model(name: &str) -> OllamaLoadedModel {
        OllamaLoadedModel { name: name.into() }
    }

    #[test]
    fn is_model_loaded_exact_match() {
        let loaded = vec![model("nomic-embed-text:latest")];
        assert!(is_model_loaded(&loaded, "nomic-embed-text:latest"));
    }

    #[test]
    fn is_model_loaded_target_unqualified_loaded_latest() {
        // Config says "nomic-embed-text"; Ollama reports "nomic-embed-text:latest".
        let loaded = vec![model("nomic-embed-text:latest")];
        assert!(is_model_loaded(&loaded, "nomic-embed-text"));
    }

    #[test]
    fn is_model_loaded_target_latest_loaded_unqualified() {
        let loaded = vec![model("nomic-embed-text")];
        assert!(is_model_loaded(&loaded, "nomic-embed-text:latest"));
    }

    #[test]
    fn is_model_loaded_rejects_missing_model() {
        let loaded = vec![model("qwen3.5:latest"), model("gemma4:26b")];
        assert!(!is_model_loaded(&loaded, "nomic-embed-text"));
    }

    #[test]
    fn is_model_loaded_rejects_empty_list() {
        assert!(!is_model_loaded(&[], "nomic-embed-text"));
    }
}

#[cfg(test)]
mod pool_credentials_tests {
    use super::*;
    #[tokio::test]
    async fn configured_missing_credential_fails_before_health_or_embedding_io() {
        let config: EmbeddingConfig = serde_json::from_value(serde_json::json!({
            "provider":"synthetic","api_key_file":"/nonexistent/PRIVATE-TOKEN-PATH"}))
        .unwrap();
        let client = EmbeddingClient::new(&config);
        for result in [
            client.health_check().await,
            client
                .embed("secret prompt", EmbeddingTask::Document)
                .await
                .map(|_| ()),
        ] {
            let error = result
                .expect_err(
                    "configured missing credentials must fail closed before any provider work",
                )
                .to_string();
            assert!(!error.contains("PRIVATE-TOKEN-PATH"));
            assert!(!error.contains("secret prompt"));
        }
    }
    #[tokio::test]
    async fn invalid_request_deadline_fails_before_provider_work() {
        for seconds in [0, 301, u64::MAX] {
            let config: EmbeddingConfig = serde_json::from_value(
                serde_json::json!({"provider":"synthetic","request_timeout_seconds":seconds}),
            )
            .unwrap();
            assert!(EmbeddingClient::new(&config).health_check().await.is_err());
        }
    }
}

#[cfg(test)]
mod pool_token_file_tests {
    use super::*;
    #[test]
    fn bearer_files_are_bounded_private_and_errors_redact_contents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        for content in [
            "",
            "PRIVATE SECRET",
            "PRIVATE\nSECRET",
            "PRIVATE\rSECRET",
            "PRIVATE\0SECRET",
        ] {
            std::fs::write(&path, content).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            let error = read_local_bearer_file(&path).unwrap_err().to_string();
            assert!(!error.contains("PRIVATE"));
            assert!(!error.contains("SECRET"));
        }
        std::fs::write(&path, "valid_token-._~+/=\n").unwrap();
        assert_eq!(read_local_bearer_file(&path).unwrap(), "valid_token-._~+/=");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_local_bearer_file(&path).is_err());
        }
    }
}

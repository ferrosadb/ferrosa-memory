//! Module: Dream's use of the embedding server, which may be slow or absent.
//! Correctness: an embedding server that is missing, crashed or hanging never
//! fails a Dream run. Text is stored for word search without its vector, the
//! run says so, and the session is dreamed again once the server answers.
//!
//! Three parts:
//! - [`EmbeddingOutage`], shared by every run of one worker: after the server
//!   could not be reached, nothing asks it again for [`EmbeddingOutage::PAUSE`].
//!   Each request can wait out a whole timeout, so asking once per text would
//!   hold a session past its lease.
//! - [`DreamEmbedder`], one phase's view of the server: a vector or nothing,
//!   and afterwards what was missed and why.
//! - [`EmbeddingRetry`], when the worker looks for the server's return.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use tokio::time::Instant;

use crate::embedding::{EmbeddingClient, EmbeddingError, EmbeddingTask};

/// Whether the embedding server was unreachable moments ago.
#[derive(Debug, Default)]
pub struct EmbeddingOutage {
    /// Unix milliseconds; nothing is asked before then.
    paused_until: AtomicI64,
}

impl EmbeddingOutage {
    pub const PAUSE: Duration = Duration::from_secs(60);

    fn is_paused(&self, now: Timestamp) -> bool {
        now.as_millisecond() < self.paused_until.load(Ordering::Relaxed)
    }

    fn pause(&self, now: Timestamp) {
        let until = now.as_millisecond() + Self::PAUSE.as_millis() as i64;
        self.paused_until.store(until, Ordering::Relaxed);
    }

    fn clear(&self) {
        self.paused_until.store(0, Ordering::Relaxed);
    }
}

/// What a phase could not embed, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingGap {
    pub reason: String,
    /// Dreaming the session again can fill the gap. False when the model
    /// refuses the text itself, which no retry changes.
    pub retry: bool,
}

/// One phase's embedding calls. Never returns an error: see [`Self::gap`].
pub struct DreamEmbedder<'a> {
    client: Option<(&'a EmbeddingClient, &'a EmbeddingOutage)>,
    asked: usize,
    missed: usize,
    server_failure: Option<String>,
    refused_text: Option<String>,
}

impl<'a> DreamEmbedder<'a> {
    /// With no client every text goes without a vector and nothing is a gap:
    /// embedding is turned off.
    pub fn new(client: Option<&'a EmbeddingClient>, outage: &'a EmbeddingOutage) -> Self {
        Self {
            client: client.map(|client| (client, outage)),
            asked: 0,
            missed: 0,
            server_failure: None,
            refused_text: None,
        }
    }

    pub fn is_off(&self) -> bool {
        self.client.is_none()
    }

    pub async fn embed(&mut self, text: &str) -> Option<Vec<f32>> {
        let (client, outage) = self.client?;
        self.asked += 1;
        if outage.is_paused(Timestamp::now()) {
            self.missed += 1;
            self.server_failure
                .get_or_insert_with(|| "the embedding server could not be reached".to_string());
            return None;
        }
        let work = client.embed(text, EmbeddingTask::Document);
        let result = if let Some(model) = client.turn_model() {
            crate::dream_pipeline::memo::infer(&model, text.as_bytes(), work).await
        } else {
            work.await
        };
        let error = match result {
            Ok(vector) => return Some(vector),
            Err(error) => error,
        };
        self.failed(error);
        None
    }

    /// Only embedding errors are recoverable. Propagate storage and data failures.
    pub(crate) fn passage_result(
        &mut self,
        result: anyhow::Result<usize>,
    ) -> anyhow::Result<Option<usize>> {
        match result {
            Ok(n) => Ok(Some(n)),
            Err(e) => {
                let error = e.downcast::<EmbeddingError>()?;
                self.asked += 1;
                self.failed(error);
                Ok(None)
            }
        }
    }

    fn failed(&mut self, error: EmbeddingError) {
        self.missed += 1;
        match &error {
            EmbeddingError::InputTooLarge { .. } => {
                self.refused_text.get_or_insert(error.to_string());
            }
            EmbeddingError::Unavailable(_) => {
                if let Some((_, outage)) = self.client {
                    outage.pause(Timestamp::now());
                }
                self.server_failure.get_or_insert(error.to_string());
            }
            // The server answered, so the other texts are still worth asking.
            _ => {
                self.server_failure.get_or_insert(error.to_string());
            }
        }
    }

    /// What was missed, or `None` when every text got its vector.
    pub fn gap(&self) -> Option<EmbeddingGap> {
        let first = self
            .server_failure
            .as_ref()
            .or(self.refused_text.as_ref())?;
        Some(EmbeddingGap {
            reason: format!(
                "{} of {} texts have no embedding: {first}",
                self.missed, self.asked
            ),
            retry: self.server_failure.is_some(),
        })
    }
}

/// Whether the server embeds a short text now. Ends the pause when it does.
pub async fn embedding_available(
    client: Option<&EmbeddingClient>,
    outage: &EmbeddingOutage,
) -> bool {
    let Some(client) = client else {
        return false;
    };
    // A real embedding rather than `health_check`, which some servers pass
    // while every embedding fails.
    match client
        .embed("availability check", EmbeddingTask::Document)
        .await
    {
        Ok(_) => {
            outage.clear();
            true
        }
        Err(error) => {
            tracing::debug!(%error, "dream: the embedding server is still unavailable");
            false
        }
    }
}

/// When to look for the embedding server's return.
///
/// The wait doubles each time, up to [`Self::MAX_WAIT`]. A server that answers
/// the check and then fails real work would otherwise have every waiting
/// session dreamed again on each poll.
#[derive(Debug, Clone)]
pub struct EmbeddingRetry {
    due: Option<Instant>,
    wait: Duration,
}

impl Default for EmbeddingRetry {
    fn default() -> Self {
        Self {
            due: None,
            wait: Self::MIN_WAIT,
        }
    }
}

impl EmbeddingRetry {
    pub const MIN_WAIT: Duration = Duration::from_secs(60);
    pub const MAX_WAIT: Duration = Duration::from_secs(60 * 60);

    /// Sessions are waiting for the server. True when that is news, so an
    /// outage is logged once.
    pub fn wait(&mut self, now: Instant) -> bool {
        if self.due.is_some() {
            return false;
        }
        self.due = Some(now + self.wait);
        true
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_some_and(|due| now >= due)
    }

    /// The check at `now` found the server still unavailable.
    pub fn still_down(&mut self, now: Instant) {
        self.lengthen();
        self.due = Some(now + self.wait);
    }

    /// The server answered. The next wait is longer until
    /// [`Self::embedded`] shows it does real work.
    pub fn answered(&mut self) {
        self.lengthen();
        self.due = None;
    }

    /// A run finished with every vector.
    pub fn embedded(&mut self) {
        if self.due.is_none() {
            self.wait = Self::MIN_WAIT;
        }
    }

    fn lengthen(&mut self) {
        self.wait = self.wait.saturating_mul(2).min(Self::MAX_WAIT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(base_url: String) -> EmbeddingClient {
        EmbeddingClient::new(&crate::config::EmbeddingConfig {
            ollama_base_url: base_url,
            dimensions: 2,
            ..crate::config::EmbeddingConfig::default()
        })
    }

    #[tokio::test]
    async fn an_unreachable_server_is_asked_once_then_left_alone() {
        let outage = EmbeddingOutage::default();
        let dead = client("http://127.0.0.1:1".into());
        let mut first = DreamEmbedder::new(Some(&dead), &outage);
        assert_eq!(first.embed("a").await, None);
        assert!(outage.is_paused(Timestamp::now()));

        // A server that would answer is not asked during the pause, and a
        // later phase reports its own gap.
        let (base_url, seen) = crate::embedding::tests::spawn_context_limited_server(100, 8);
        let live = client(base_url);
        let mut second = DreamEmbedder::new(Some(&live), &outage);
        assert_eq!(second.embed("b").await, None);
        assert!(seen.lock().unwrap().is_empty());
        let gap = second.gap().expect("the missed text is a gap");
        assert!(gap.retry);
        assert!(gap.reason.starts_with("1 of 1 texts"), "{}", gap.reason);

        // The check is a real request, and ends the pause.
        assert!(embedding_available(Some(&live), &outage).await);
        assert!(second.embed("b").await.is_some());
    }

    #[tokio::test]
    async fn a_text_the_model_refuses_is_not_retried_and_stops_nothing_else() {
        let outage = EmbeddingOutage::default();
        // Refuses everything longer than four characters.
        let (base_url, _) = crate::embedding::tests::spawn_context_limited_server(4, 512);
        let live = client(base_url);
        let mut embedder = DreamEmbedder::new(Some(&live), &outage);
        assert_eq!(embedder.embed(&"long ".repeat(40)).await, None);
        assert!(embedder.embed("ok").await.is_some());
        let gap = embedder.gap().expect("the refused text is a gap");
        assert!(!gap.retry, "{gap:?}");
    }

    #[tokio::test]
    async fn embedding_turned_off_is_not_a_gap() {
        let outage = EmbeddingOutage::default();
        let mut embedder = DreamEmbedder::new(None, &outage);
        assert_eq!(embedder.embed("a").await, None);
        assert_eq!(embedder.gap(), None);
        assert!(!embedding_available(None, &outage).await);
    }

    #[test]
    fn the_retry_backs_off_until_real_work_succeeds() {
        let start = Instant::now();
        let mut retry = EmbeddingRetry::default();
        assert!(!retry.is_due(start));
        assert!(retry.wait(start), "the first wait is news");
        assert!(!retry.wait(start), "the same outage is not");
        assert!(!retry.is_due(start));
        assert!(retry.is_due(start + EmbeddingRetry::MIN_WAIT));

        // It answers the check and fails the work: wait longer each time.
        retry.answered();
        retry.wait(start);
        assert!(!retry.is_due(start + EmbeddingRetry::MIN_WAIT));
        for _ in 0..20 {
            retry.still_down(start);
        }
        assert!(!retry.is_due(start + EmbeddingRetry::MAX_WAIT - Duration::from_secs(1)));
        assert!(retry.is_due(start + EmbeddingRetry::MAX_WAIT));

        retry.answered();
        retry.embedded();
        retry.wait(start);
        assert!(retry.is_due(start + EmbeddingRetry::MIN_WAIT));
    }
}

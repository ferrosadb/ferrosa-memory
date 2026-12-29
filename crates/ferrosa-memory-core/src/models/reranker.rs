//! One relevance score per document, all documents ranked in one request.
use super::endpoint::Limits;
use super::{Endpoint, EndpointConfig, ModelError};
use serde_json::{Value, json};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(60);
const REPLY_BYTES: usize = 1 << 20;
/// Most documents one request may rank.
pub const MAX_DOCUMENTS: usize = 256;

#[derive(Debug)]
pub struct RerankerClient(Endpoint);

impl RerankerClient {
    pub(super) fn from_config(config: &EndpointConfig) -> Result<Option<Self>, ModelError> {
        Ok(Endpoint::from_config("reranker", config, TIMEOUT)?.map(Self))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.0
    }

    /// Scores in document order. A listwise model scores a document against
    /// the others in the same request, so never compare scores across calls.
    ///
    /// # Errors
    ///
    /// The server failed, or did not score every document exactly once.
    pub async fn scores(&self, query: &str, documents: &[String]) -> Result<Vec<f64>, ModelError> {
        if documents.is_empty() || documents.len() > MAX_DOCUMENTS {
            return Err(self
                .0
                .invalid(format!("1 to {MAX_DOCUMENTS} documents per call")));
        }
        let body = json!({
            "model": self.0.model(),
            "query": query,
            "documents": documents,
            "return_documents": false,
        });
        self.0
            .call("/v1/rerank", &body, Limits::bytes(REPLY_BYTES), |reply| {
                self.read(&reply, documents.len())
            })
            .await
    }

    fn read(&self, reply: &Value, count: usize) -> Result<Vec<f64>, ModelError> {
        let results = reply["results"]
            .as_array()
            .ok_or_else(|| self.0.malformed("no results list"))?;
        let mut scores = vec![None; count];
        for result in results {
            let index = result["index"]
                .as_u64()
                .and_then(|i| usize::try_from(i).ok());
            let score = result["relevance_score"].as_f64().filter(|s| s.is_finite());
            let (Some(index), Some(score)) = (index, score) else {
                return Err(self.0.malformed("a result has no index or finite score"));
            };
            let slot = scores
                .get_mut(index)
                .ok_or_else(|| self.0.malformed("a result has an unknown index"))?;
            if slot.replace(score).is_some() {
                return Err(self.0.malformed("a document was scored twice"));
            }
        }
        scores
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| self.0.malformed("some documents were not scored"))
    }
}

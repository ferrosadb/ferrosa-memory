//! `POST /v1/rerank`: requests, limits and replies.
use anyhow::Result;
use model_engine::Error;
use model_engine::qr::{QrRanker, Style};
use model_http::{Failure, Identity, Loaded, Service};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Query and documents together: more than fits the model in most languages.
/// The engine counts the tokens.
const TEXT_BYTES: usize = 512 << 10;
const MAX_DOCUMENTS: usize = 1024;

/// A field this server does not know is an error: ignoring an option would
/// answer a different question than the one asked.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    model: Option<String>,
    query: String,
    documents: Vec<String>,
    /// Part of the common request format. Only `false` is supported.
    #[serde(default)]
    return_documents: bool,
    /// How many results to return. All documents are read either way.
    top_n: Option<usize>,
}

/// Compare scores only within one reply.
#[derive(Debug, PartialEq, Serialize)]
struct Ranked {
    /// Position in the request's `documents`.
    index: usize,
    relevance_score: f32,
}

#[derive(Debug, Serialize)]
struct Usage {
    input_tokens: usize,
}

/// The results, best first.
#[derive(Debug, Serialize)]
pub struct Reply {
    model: String,
    results: Vec<Ranked>,
    usage: Usage,
}

/// The rerank service for one model directory.
pub struct Ranker {
    name: String,
    dir: PathBuf,
    style: Style,
}

impl Ranker {
    /// `name` is what callers send as `model`.
    pub fn new(name: String, dir: PathBuf, style: Style) -> Self {
        Self { name, dir, style }
    }
}

impl Service for Ranker {
    const PATH: &'static str = "/v1/rerank";
    // The longest text with every character escaped, and the JSON around it.
    const BODY_BYTES: usize = 4 << 20;
    type Request = Request;
    type Reply = Reply;
    type Model = QrRanker;

    fn name(&self) -> &str {
        &self.name
    }

    fn load(&self) -> Result<Loaded<QrRanker>> {
        let model = QrRanker::load(&self.dir)?;
        let identity = Identity {
            backend: QrRanker::BACKEND.into(),
            revision: format!("sha256:{}", QrRanker::revision()),
        };
        Ok(Loaded { model, identity })
    }

    fn requested(request: &Request) -> Option<&str> {
        request.model.as_deref()
    }

    fn check(&self, request: &Request) -> Result<(), Failure> {
        check(request)
    }

    fn infer(&self, ranker: &mut QrRanker, request: Request) -> Result<Reply, Failure> {
        let documents: Vec<_> = request.documents.iter().map(String::as_str).collect();
        let ranking = ranker
            .rank(&request.query, &documents, self.style)
            .map_err(failure)?;
        if ranking.scores.len() != documents.len() {
            let detail = "a document has no score";
            return Err(Failure::model("QRRanker gave no usable score", detail));
        }
        Ok(Reply {
            model: self.name.clone(),
            results: sorted(&ranking.scores, request.top_n),
            usage: Usage {
                input_tokens: ranking.input_tokens,
            },
        })
    }
}

/// Best first. Equal scores keep the order of the request.
fn sorted(scores: &[f32], top_n: Option<usize>) -> Vec<Ranked> {
    let mut results: Vec<_> = scores
        .iter()
        .enumerate()
        .map(|(index, &relevance_score)| Ranked {
            index,
            relevance_score,
        })
        .collect();
    results.sort_by(|a, b| b.relevance_score.total_cmp(&a.relevance_score));
    results.truncate(top_n.unwrap_or(usize::MAX));
    results
}

fn failure(error: Error) -> Failure {
    match error {
        Error::Invalid(message) => Failure::invalid(message),
        Error::TooLong { .. } => Failure::too_large(error.to_string()),
        Error::Model(detail) => Failure::model("QRRanker failed", format!("{detail:#}")),
    }
}

fn check(request: &Request) -> Result<(), Failure> {
    if request.query.trim().is_empty() {
        return Err(Failure::invalid("query is empty"));
    }
    if request.documents.is_empty() {
        return Err(Failure::invalid("documents is empty"));
    }
    if request.return_documents {
        let message = "return_documents is not supported; use each result's index";
        return Err(Failure::invalid(message));
    }
    if request.top_n == Some(0) {
        return Err(Failure::invalid("top_n must be 1 or more"));
    }
    let count = request.documents.len();
    if count > MAX_DOCUMENTS {
        return Err(Failure::too_large(format!(
            "{count} documents and the limit is {MAX_DOCUMENTS}"
        )));
    }
    let texts = request.documents.iter().map(String::len);
    let bytes = texts.sum::<usize>() + request.query.len();
    if bytes > TEXT_BYTES {
        return Err(Failure::too_large(format!(
            "query and documents are {bytes} bytes and the limit is {TEXT_BYTES}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn status(body: Value) -> u16 {
        let request: Request = serde_json::from_value(body).unwrap();
        check(&request).map_or_else(|failure| failure.status().as_u16(), |()| 200)
    }

    #[test]
    fn usual_requests_pass() {
        let plain = json!({"query": "q", "documents": ["a", ""]});
        assert_eq!(status(plain), 200);
        let full = json!({"model": "m", "query": "q", "documents": ["a"],
            "return_documents": false, "top_n": 5});
        assert_eq!(status(full), 200);
    }

    #[test]
    fn requests_that_cannot_be_answered_are_invalid() {
        for body in [
            json!({"query": " ", "documents": ["a"]}),
            json!({"query": "q", "documents": []}),
            json!({"query": "q", "documents": ["a"], "top_n": 0}),
            json!({"query": "q", "documents": ["a"], "return_documents": true}),
        ] {
            assert_eq!(status(body.clone()), 400, "{body}");
        }
    }

    #[test]
    fn requests_over_a_limit_are_too_large() {
        let half = "x".repeat(TEXT_BYTES / 2);
        for body in [
            json!({"query": "q", "documents": vec!["a"; MAX_DOCUMENTS + 1]}),
            json!({"query": "q", "documents": [half, half]}),
        ] {
            assert_eq!(status(body), 413);
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let batched = json!({"query": "q", "documents": ["a"], "batch_size": 8});
        assert!(serde_json::from_value::<Request>(batched).is_err());
    }

    #[test]
    fn results_are_sorted_and_cut_to_top_n() {
        let order = |top_n| -> Vec<_> {
            let results = sorted(&[0.5, 2.0, 0.5, 1.0], top_n);
            results.into_iter().map(|result| result.index).collect()
        };
        assert_eq!(order(None), [1, 3, 0, 2]);
        assert_eq!(order(Some(2)), [1, 3]);
        assert_eq!(order(Some(9)).len(), 4);
    }

    #[test]
    fn engine_errors_keep_their_meaning() {
        let long = Error::TooLong {
            what: "the query",
            tokens: 9,
            limit: 8,
        };
        assert_eq!(failure(long).status(), 413);
        assert_eq!(failure(Error::Invalid("no".into())).status(), 400);
        assert_eq!(failure(anyhow::anyhow!("no device").into()).status(), 500);
    }
}

//! Calibrated yes/no questions about a rendered state.
use super::endpoint::Limits;
use super::{Endpoint, EndpointConfig, ModelError};
use serde_json::{Map, Value, json};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_BYTES: usize = 256 << 10;
/// Most questions one request may carry.
const MAX_QUESTIONS: usize = 8;

/// Order of state fields in the prompt: a passage before the claim about it,
/// a query before its evidence, a subject before its predicate and object.
/// `serde_json` sorts keys, so the state is sent as rendered text.
const FIELDS: &[&str] = &[
    "query",
    "passage",
    "claim",
    "evidence",
    "speaker",
    "timestamp",
    "text",
    "A",
    "verb",
    "B",
    "original",
    "actor",
    "action",
    "subject",
    "predicate",
    "object",
    "other",
];
const MAX_DEPTH: usize = 16;

#[derive(Debug)]
pub struct DecisionClient(Endpoint);

fn render(value: &Value, depth: usize) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let pad = "  ".repeat(depth);
    Some(match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(key, _)| {
                FIELDS
                    .iter()
                    .position(|field| field == key)
                    .unwrap_or(FIELDS.len())
            });
            let mut lines = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                let nested = value.is_object() || value.is_array();
                let separator = if nested { ":\n" } else { ": " };
                lines.push(format!(
                    "{pad}{key}{separator}{}",
                    render(value, depth + 1)?
                ));
            }
            lines.join("\n")
        }
        Value::Array(items) => {
            let mut lines = Vec::with_capacity(items.len());
            for item in items {
                let text = render(item, depth + 1)?;
                lines.push(format!("{pad}- {}", text.trim_start()));
            }
            lines.join("\n")
        }
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(number) => number.to_string(),
    })
}

impl DecisionClient {
    pub(super) fn from_config(config: &EndpointConfig) -> Result<Option<Self>, ModelError> {
        Ok(Endpoint::from_config("decision", config, TIMEOUT)?.map(Self))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.0
    }

    /// The request body for `state` and `questions`.
    ///
    /// # Errors
    ///
    /// No questions, more than the protocol allows, or a state nested too
    /// deeply to render.
    pub(crate) fn request(
        &self,
        state: &Value,
        questions: &[(&str, &str)],
    ) -> Result<Value, ModelError> {
        if questions.is_empty() || questions.len() > MAX_QUESTIONS {
            return Err(self
                .0
                .invalid(format!("1 to {MAX_QUESTIONS} questions per call")));
        }
        let state = render(state, 0).ok_or_else(|| self.0.invalid("state is nested too deeply"))?;
        let questions: Map<_, _> = questions
            .iter()
            .map(|(key, text)| {
                (
                    (*key).to_owned(),
                    json!({"type":"noul","instructions":text}),
                )
            })
            .collect();
        Ok(json!({"model": self.0.model(), "state": state, "questions": questions}))
    }

    /// The probability of "yes" for each question, in order.
    ///
    /// # Errors
    ///
    /// The server failed, truncated the state, or did not answer every
    /// question with a probability.
    pub async fn ask(
        &self,
        state: &Value,
        questions: &[(&str, &str)],
    ) -> Result<Vec<f64>, ModelError> {
        self.ask_within(state, questions, None).await
    }

    /// [`Self::ask`] with a deadline shorter than the configured one.
    ///
    /// # Errors
    ///
    /// As [`Self::ask`].
    pub async fn ask_within(
        &self,
        state: &Value,
        questions: &[(&str, &str)],
        deadline: Option<Duration>,
    ) -> Result<Vec<f64>, ModelError> {
        let limits = Limits {
            reply_bytes: REPLY_BYTES,
            deadline,
        };
        let body = self.request(state, questions)?;
        self.0
            .call("/v1/systemone", &body, limits, |reply| {
                if reply["truncated"].as_bool().unwrap_or(false) {
                    return Err(self.0.malformed("the state was truncated"));
                }
                questions
                    .iter()
                    .map(|(key, _)| {
                        reply["answers"][*key]["noul"]
                            .as_f64()
                            .filter(|p| (0.0..=1.0).contains(p))
                            .ok_or_else(|| {
                                self.0.malformed("a question has no probability in 0..1")
                            })
                    })
                    .collect()
            })
            .await
    }
}

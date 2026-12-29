//! Entities and relation slots with byte offsets into one text.
use super::endpoint::Limits;
use super::{Endpoint, EndpointConfig, ModelError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);
const REPLY_BYTES: usize = 4 << 20;

/// One relation to look for, with the names of its slots.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RelationSchema {
    pub name: String,
    pub roles: Vec<String>,
}

#[derive(Debug)]
pub struct ExtractorClient(Endpoint);

#[derive(Deserialize)]
struct Reply {
    entities: Option<Vec<Entity>>,
    relations: Option<Vec<Relation>>,
}
#[derive(Deserialize)]
struct Entity {
    label: String,
    text: String,
    score: f64,
    start: usize,
    end: usize,
}
#[derive(Deserialize)]
struct Relation {
    name: String,
    /// Which instance of the relation this filler belongs to.
    slot: u64,
    role: String,
    text: String,
    score: f64,
    start: usize,
    end: usize,
    /// What found the relation, from a server that has more than one way.
    source: Option<String>,
}

impl ExtractorClient {
    pub(super) fn from_config(config: &EndpointConfig) -> Result<Option<Self>, ModelError> {
        Ok(Endpoint::from_config("extractor", config, TIMEOUT)?.map(Self))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.0
    }

    /// The request body for `text`.
    pub(crate) fn request(
        &self,
        text: &str,
        labels: &[&str],
        relations: &[RelationSchema],
    ) -> Value {
        let mut body = json!({"model": self.0.model(), "text": text, "labels": labels});
        if !relations.is_empty() {
            body["relations"] = json!(relations);
        }
        body
    }

    /// Spans as `[task, slot, label, text, score, start, end]` rows. Entities
    /// have task `entities`; a relation filler has its relation's name, and
    /// its source as an eighth value if the server names one.
    ///
    /// # Errors
    ///
    /// The server failed, or left out a list that was asked for, or returned
    /// a span that is not in `text` at its UTF-8 byte offsets.
    pub async fn extract(
        &self,
        text: &str,
        labels: &[&str],
        relations: &[RelationSchema],
    ) -> Result<Vec<Value>, ModelError> {
        if labels.is_empty() && relations.is_empty() {
            return Err(self.0.invalid("nothing to extract"));
        }
        let body = self.request(text, labels, relations);
        self.0
            .call("/v1/ner", &body, Limits::bytes(REPLY_BYTES), |reply| {
                self.rows(reply, text, labels, relations)
            })
            .await
    }

    fn rows(
        &self,
        reply: Value,
        text: &str,
        labels: &[&str],
        relations: &[RelationSchema],
    ) -> Result<Vec<Value>, ModelError> {
        let reply: Reply = serde_json::from_value(reply).map_err(|_| {
            self.0
                .malformed("entities or relations have the wrong shape")
        })?;
        // A server without relation support must not read as "none found".
        if !relations.is_empty() && reply.relations.is_none() {
            return Err(self.0.malformed("no relations list for a relation request"));
        }
        if !labels.is_empty() && reply.entities.is_none() {
            return Err(self.0.malformed("no entities list for a label request"));
        }
        let mut rows = Vec::new();
        for e in reply.entities.unwrap_or_default() {
            if !labels.contains(&e.label.as_str()) {
                return Err(self
                    .0
                    .malformed("an entity has a label that was not asked for"));
            }
            self.check(text, &e.text, e.score, e.start, e.end)?;
            rows.push(json!([
                "entities", 0, e.label, e.text, e.score, e.start, e.end
            ]));
        }
        for r in reply.relations.unwrap_or_default() {
            let known = relations
                .iter()
                .any(|schema| schema.name == r.name && schema.roles.contains(&r.role));
            if !known {
                return Err(self
                    .0
                    .malformed("a relation has a role that was not asked for"));
            }
            self.check(text, &r.text, r.score, r.start, r.end)?;
            let mut row = vec![
                json!(r.name),
                json!(r.slot),
                json!(r.role),
                json!(r.text),
                json!(r.score),
                json!(r.start),
                json!(r.end),
            ];
            row.extend(r.source.map(Value::from));
            rows.push(Value::Array(row));
        }
        Ok(rows)
    }

    fn check(
        &self,
        source: &str,
        span: &str,
        score: f64,
        start: usize,
        end: usize,
    ) -> Result<(), ModelError> {
        if source.get(start..end) != Some(span) {
            return Err(self
                .0
                .malformed("a span is not in the text at its UTF-8 byte offsets"));
        }
        if !(0.0..=1.0).contains(&score) {
            return Err(self.0.malformed("a span score is outside 0..1"));
        }
        Ok(())
    }
}

//! `POST /v1/ner`: requests, limits and replies.
use crate::engine::{ENTITIES, Model};
use crate::extract::{self, Entity, Filler, Range, Relation};
use crate::files::{Architecture, Export};
use crate::tagger::Tagger;
use anyhow::Result;
use model_http::{Failure, Identity, Loaded, Service};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::Instant;

/// GLiNER2.5 reads windows of the text. How much one request may cost is
/// limited in tokens, by [`crate::windows`].
const BOUNDARY_TEXT_BYTES: usize = 32 << 10;
/// GLiNER2 reads the text at once.
const SPAN_TEXT_BYTES: usize = 8 << 10;
const MAX_LABELS: usize = 64;
const MAX_RELATIONS: usize = 64;
const MAX_ROLES: usize = 8;
const MAX_NAME_BYTES: usize = 256;
/// The labels, relation names and roles of one request together. The model
/// reads them in front of every window.
const MAX_SCHEMA_BYTES: usize = 8 << 10;

/// A field this server does not know is an error: ignoring an option would
/// answer a different question than the one asked.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    model: Option<String>,
    text: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    relations: Vec<Relation>,
}

/// Both lists are always present, so an empty one means nothing was found.
#[derive(Debug, Serialize)]
pub struct Reply {
    model: String,
    entities: Vec<Entity>,
    relations: Vec<Filler>,
    /// Runs of data that the model was not given. Left out when there are none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unread: Vec<Range>,
    latency_ms: u64,
}

/// The extraction service for one export.
pub struct Extractor<M> {
    name: String,
    export: Export,
    tagger: Option<Tagger>,
    load: Load<M>,
}

/// Loads a model whose files have been checked.
type Load<M> = Box<dyn Fn(&Export) -> Result<M> + Send + Sync>;

impl<M> Extractor<M> {
    /// `name` is what callers send as `model`. It defaults to the published
    /// model of this architecture. `load` runs after the files were checked.
    pub fn new(
        name: Option<String>,
        export: Export,
        load: impl Fn(&Export) -> Result<M> + Send + Sync + 'static,
    ) -> Self {
        let name = name.unwrap_or_else(|| export.architecture().model_name().into());
        Self {
            name,
            export,
            tagger: None,
            load: Box::new(load),
        }
    }

    /// Also answer with the relations `tagger` finds.
    #[must_use]
    pub fn with_tagger(self, tagger: Option<Tagger>) -> Self {
        Self { tagger, ..self }
    }
}

impl<M: Model> Service for Extractor<M> {
    const PATH: &'static str = "/v1/ner";
    // The longest text with every character escaped, and the longest schema.
    const BODY_BYTES: usize = 256 << 10;
    type Request = Request;
    type Reply = Reply;
    type Model = M;

    fn name(&self) -> &str {
        &self.name
    }

    fn load(&self) -> Result<Loaded<M>> {
        let mut revision = format!("sha256:{}", self.export.verify()?);
        if let Some(tagger) = &self.tagger {
            revision = format!("{revision}+{}", tagger.sha256());
        }
        let model = (self.load)(&self.export)?;
        let identity = Identity {
            backend: "onnxruntime-cpu".into(),
            revision,
        };
        Ok(Loaded { model, identity })
    }

    fn requested(request: &Request) -> Option<&str> {
        request.model.as_deref()
    }

    fn check(&self, request: &Request) -> Result<(), Failure> {
        let limit = match self.export.architecture() {
            Architecture::Boundary => BOUNDARY_TEXT_BYTES,
            Architecture::Span => SPAN_TEXT_BYTES,
        };
        check(request, limit)
    }

    fn infer(&self, model: &mut M, request: Request) -> Result<Reply, Failure> {
        let start = Instant::now();
        let Request {
            text,
            labels,
            relations,
            ..
        } = request;
        let found = model.mentions(&text, &labels, &relations)?;
        let (entities, mut fillers) = extract::sort(&text, &relations, found.mentions)?;
        if let Some(tagger) = &self.tagger {
            tagger.extend(&text, &relations, &found.unread, &mut fillers);
        }
        Ok(Reply {
            model: self.name.clone(),
            entities,
            relations: fillers,
            unread: found.unread,
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

fn check(request: &Request, text_limit: usize) -> Result<(), Failure> {
    let Request {
        text,
        labels,
        relations,
        ..
    } = request;
    if text.len() > text_limit {
        let size = text.len();
        return Err(Failure::too_large(format!(
            "text is {size} bytes and the limit is {text_limit}"
        )));
    }
    if labels.is_empty() && relations.is_empty() {
        return Err(Failure::invalid("labels and relations are both empty"));
    }
    count("labels", labels.len(), MAX_LABELS)?;
    count("relations", relations.len(), MAX_RELATIONS)?;
    names("labels", labels)?;
    let relation_names: Vec<_> = relations.iter().map(|r| r.name.as_str()).collect();
    names("relations", &relation_names)?;
    if relation_names.contains(&ENTITIES) {
        return Err(Failure::invalid(format!(
            "a relation cannot be named {ENTITIES:?}"
        )));
    }
    for relation in relations {
        if relation.roles.is_empty() {
            return Err(Failure::invalid("a relation has no roles"));
        }
        count("roles", relation.roles.len(), MAX_ROLES)?;
        names("roles", &relation.roles)?;
    }
    let roles = relations.iter().flat_map(|r| &r.roles);
    let schema: usize = labels.iter().chain(roles).map(String::len).sum::<usize>()
        + relation_names.iter().map(|name| name.len()).sum::<usize>();
    if schema > MAX_SCHEMA_BYTES {
        return Err(Failure::too_large(format!(
            "labels, relation names and roles are {schema} bytes and the limit is {MAX_SCHEMA_BYTES}"
        )));
    }
    Ok(())
}

fn count(what: &str, count: usize, limit: usize) -> Result<(), Failure> {
    if count > limit {
        let message = format!("{count} {what} and the limit is {limit}");
        return Err(Failure::too_large(message));
    }
    Ok(())
}

/// Names must be usable and distinct: spans are matched to them by name.
fn names<T: AsRef<str>>(what: &str, names: &[T]) -> Result<(), Failure> {
    let mut seen = HashSet::new();
    for name in names.iter().map(AsRef::as_ref) {
        if name.trim().is_empty() {
            return Err(Failure::invalid(format!("{what} holds an empty name")));
        }
        if name.len() > MAX_NAME_BYTES {
            let message = format!("a name in {what} is over {MAX_NAME_BYTES} bytes");
            return Err(Failure::too_large(message));
        }
        if !seen.insert(name) {
            return Err(Failure::invalid(format!("{what} holds {name:?} twice")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn status(body: Value) -> u16 {
        let request: Request = serde_json::from_value(body).unwrap();
        match check(&request, 100) {
            Ok(()) => 200,
            Err(failure) => failure.status().as_u16(),
        }
    }

    #[test]
    fn usual_requests_pass() {
        let head_tail = json!({"text": "x", "labels": ["person"],
            "relations": [{"name": "owns", "roles": ["head", "tail"]}]});
        assert_eq!(status(head_tail), 200);
        let action = json!({"text": "x", "labels": [],
            "relations": [{"name": "action", "roles": ["who", "verb", "object"]}]});
        assert_eq!(status(action), 200);
        assert_eq!(status(json!({"text": "", "labels": ["person"]})), 200);
    }

    #[test]
    fn requests_that_cannot_be_answered_are_invalid() {
        let owns = |roles: Value| json!({"name": "owns", "roles": roles});
        let relations = |list: Value| json!({"text": "x", "relations": list});
        for body in [
            json!({"text": "x"}),
            json!({"text": "x", "labels": ["person", "person"]}),
            json!({"text": "x", "labels": [" "]}),
            relations(json!([owns(json!([]))])),
            relations(json!([owns(json!(["head", "head"]))])),
            relations(json!([owns(json!(["a"])), owns(json!(["b"]))])),
            relations(json!([{"name": "entities", "roles": ["a"]}])),
        ] {
            assert_eq!(status(body.clone()), 400, "{body}");
        }
    }

    #[test]
    fn requests_over_a_limit_are_too_large() {
        let labels = |n: usize, size: usize| -> Vec<String> {
            (0..n).map(|i| format!("{i:0size$}")).collect()
        };
        let roles = labels(MAX_ROLES + 1, 2);
        for body in [
            json!({"text": "x".repeat(101), "labels": ["person"]}),
            json!({"text": "x", "labels": labels(MAX_LABELS + 1, 2)}),
            json!({"text": "x", "labels": [&"x".repeat(MAX_NAME_BYTES + 1)]}),
            json!({"text": "x", "labels": labels(MAX_LABELS, 200)}),
            json!({"text": "x", "relations": [{"name": "owns", "roles": roles}]}),
        ] {
            assert_eq!(status(body.clone()), 413, "{body}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let misspelled = json!({"text": "x", "labels": ["person"], "relation": []});
        assert!(serde_json::from_value::<Request>(misspelled).is_err());
    }
}

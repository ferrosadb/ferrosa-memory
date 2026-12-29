//! Bounded, idempotent entity/relation/temporal extraction over stored memory.
//!
//! Extraction is an offline/nearline process. It streams stored entities,
//! calls a pluggable [`EntityExtractor`], and writes the resulting structure
//! through an [`ExtractionSink`]. It never runs on the read or write hot path.
//!
//! The process is keyed by `(content_hash, ontology_version,
//! extractor_version)`: unchanged content is skipped, while an ontology or
//! extractor upgrade reprocesses each item exactly once. Cursors are
//! checkpointed through the existing [`crate::migration_backfill::Checkpoints`] so a
//! crash resumes mid-stream.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::knowledge_lifecycle::{self, FactAssertion, Polarity};
use crate::migration_backfill::{Checkpoints, Cursor, RowStream};
use crate::storage::Storage;
use crate::types::{EntityEntry, MemoryState, TenantContext};

/// Rows read per page, and extracted per checkpoint.
const BATCH_ROWS: usize = 100;

/// The extractor version that also records the names found in each source.
pub(crate) const WITH_MENTIONS: &str = "profiles-v1";

/// How much of a session one call extracts, and as which extractor.
#[derive(Debug, Clone, Copy)]
pub struct ExtractionSlice<'a> {
    /// Source rows examined at most.
    pub max_items: usize,
    /// Extractor identity; a new one extracts every row again.
    pub extractor_version: &'a str,
    /// Start at the session's first row.
    pub fresh: bool,
}

/// Versioned ontology vocabulary used by an extraction job.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OntologySpec {
    pub version: String,
    pub entity_labels: Vec<String>,
    pub relation_labels: Vec<String>,
    /// Opt-in lexical hints shared across all slices of the extraction job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery: Option<std::sync::Arc<crate::ontology_discovery::Profile>>,
}

/// A single extraction job identity. Changing either version reprocesses
/// matching content exactly once.
#[derive(Debug, Clone)]
pub struct ExtractionJob {
    pub id: String,
    pub ontology: OntologySpec,
    pub extractor_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EntityProposal {
    pub name: String,
    pub entity_type: String,
    #[serde(default)]
    pub properties: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelationProposal {
    pub head: String,
    pub relation: String,
    pub tail: String,
    #[serde(default)]
    pub confidence: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TemporalFact {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub created_at: String,
    pub valid_at: Option<String>,
    pub invalid_at: Option<String>,
    pub expired_at: Option<String>,
    /// Optional scope/mask (for example `with_cream`).
    #[serde(default)]
    pub qualifier: Option<String>,
    #[serde(default)]
    pub polarity: Polarity,
    #[serde(default)]
    pub source_ids: Vec<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Extraction {
    pub entities: Vec<EntityProposal>,
    pub relations: Vec<RelationProposal>,
    pub temporal: Vec<TemporalFact>,
    /// Structured assertions ready for the knowledge lifecycle.
    #[serde(default)]
    pub assertions: Vec<FactAssertion>,
}

impl Extraction {
    /// Convert legacy temporal proposal rows into lifecycle assertions.
    /// Rows without a parseable creation/validity timestamp are skipped rather
    /// than assigned a fabricated time.
    pub fn into_assertions(self) -> Vec<FactAssertion> {
        fn parse(value: &str) -> Option<jiff::Timestamp> {
            value.parse::<jiff::Timestamp>().ok()
        }

        let mut assertions = self.assertions;
        for temporal in self.temporal {
            let created_at = parse(&temporal.created_at);
            let valid_at = temporal.valid_at.as_deref().and_then(parse).or(created_at);
            let (Some(created_at), Some(valid_at)) = (created_at, valid_at) else {
                continue;
            };
            assertions.push(FactAssertion {
                assertion_id: Uuid::new_v4(),
                subject: temporal.subject,
                predicate: temporal.predicate,
                object: temporal.object,
                qualifier: temporal.qualifier,
                polarity: temporal.polarity,
                created_at,
                valid_at,
                invalid_at: temporal.invalid_at.as_deref().and_then(parse),
                expired_at: temporal.expired_at.as_deref().and_then(parse),
                source_ids: temporal.source_ids,
                confidence: temporal.confidence.unwrap_or(1.0),
                uncertainty_set_id: None,
            });
        }
        assertions
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtractionReport {
    pub processed: u64,
    pub skipped: u64,
    pub failed: u64,
    pub entities: u64,
    pub relations: u64,
    pub temporal: u64,
    pub assertions: u64,
    pub resumed: bool,
}

/// Pluggable extractor: the built-in heuristics or a deterministic test
/// implementation. Implementations must not call an LLM.
pub trait EntityExtractor {
    fn extract(
        &self,
        text: &str,
        ontology: &OntologySpec,
    ) -> impl Future<Output = Result<Extraction>> + Send;

    /// Extract with the source row available. Extractors that can use
    /// provenance metadata (speaker, source ids, attrs) override this; the
    /// default preserves the original text-only contract.
    fn extract_source(
        &self,
        source: &EntityEntry,
        ontology: &OntologySpec,
    ) -> impl Future<Output = Result<Extraction>> + Send {
        self.extract(&source.context_snippet, ontology)
    }
}

/// Multi-entity NER over one source item.
///
/// This emits every candidate in the
/// text, resolves candidate types through the declared ontology vocabulary,
/// records the speaker metadata that conversation ingest already carries, and
/// proposes same-source co-occurrence relations. It is deterministic and
/// model-free. A configured extraction server adds its proposals separately.
#[derive(Debug, Clone)]
pub struct NerEntityExtractor {
    pub vocabulary: Vec<crate::rule_palette::VocabularyTerm>,
    pub max_entities: usize,
    pub relation_confidence: f64,
}

impl NerEntityExtractor {
    /// An extractor over the declared proposal vocabulary.
    ///
    /// Fails when no vocabulary is usable. It used to run with an empty one,
    /// which types every candidate as its raw label and says nothing;
    /// `proposal_vocabulary` documents `None` as
    /// "cannot propose", not "nothing to propose".
    pub fn from_declared_vocabulary() -> anyhow::Result<Self> {
        let vocabulary = crate::ner_proposal::proposal_vocabulary()
            .context("NER has no usable proposal vocabulary")?;
        Ok(Self {
            vocabulary,
            max_entities: 6,
            relation_confidence: 0.6,
        })
    }

    /// How many declared terms this extractor resolves candidate types to.
    pub fn vocabulary_len(&self) -> usize {
        self.vocabulary.len()
    }

    fn entity_type(&self, candidate_type: &str) -> String {
        crate::ner_proposal::term_for(candidate_type, &self.vocabulary)
            .map(|term| term.id.clone())
            .unwrap_or_else(|| candidate_type.to_string())
    }
}

/// Whether `text` has `term` as whole words, in any letter case.
fn mentions_term(text: &str, term: &str) -> bool {
    let (text, term) = (text.to_ascii_lowercase(), term.to_ascii_lowercase());
    !term.is_empty()
        && text.match_indices(&term).any(|(start, found)| {
            let before = text[..start].chars().next_back();
            let after = text[start + found.len()..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
}

pub(crate) fn parse_source_timestamp(value: &str) -> Option<jiff::Timestamp> {
    if let Ok(timestamp) = value.parse::<jiff::Timestamp>() {
        return Some(timestamp);
    }
    let civil = jiff::civil::DateTime::strptime("%I:%M %p on %d %B, %Y", value).ok()?;
    civil
        .to_zoned_datetime(jiff::tz::TimeZone::UTC)
        .ok()
        .map(|zoned| zoned.timestamp())
}

impl EntityExtractor for NerEntityExtractor {
    async fn extract_source(
        &self,
        source: &EntityEntry,
        ontology: &OntologySpec,
    ) -> Result<Extraction> {
        let mut value: serde_json::Value = serde_json::from_str(&source.context_snippet)
            .unwrap_or_else(|_| serde_json::json!({ "content": source.context_snippet.clone() }));
        if value
            .get("content")
            .and_then(|value| value.as_str())
            .is_none()
        {
            value["content"] = serde_json::Value::String(source.context_snippet.clone());
        }
        for key in ["speaker", "session_id"] {
            let present = value
                .get(key)
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.is_empty());
            if present {
                continue;
            }
            let from_properties = source
                .properties
                .get(key)
                .or_else(|| {
                    source
                        .properties
                        .get("attrs")
                        .and_then(|attrs| attrs.get(key))
                })
                .cloned();
            if let Some(value_from_properties) = from_properties {
                value[key] = value_from_properties;
            }
        }
        self.extract(&value.to_string(), ontology).await
    }

    async fn extract(&self, text: &str, ontology: &OntologySpec) -> Result<Extraction> {
        let value: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
        let content = value
            .get("content")
            .and_then(|value| value.as_str())
            .unwrap_or(text);
        let source_message_id = value
            .get("id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        let source_timestamp = value
            .get("timestamp")
            .and_then(|value| value.as_str())
            .and_then(parse_source_timestamp);

        let mut candidates: Vec<(String, String)> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        if let Some(speaker) = value
            .get("speaker")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|speaker| !speaker.is_empty())
        {
            let key = speaker.to_ascii_lowercase();
            if seen.insert(key) {
                candidates.push((speaker.to_string(), self.entity_type("person")));
            }
        }
        if let Some(p) = ontology.discovery.as_deref() {
            for (name, kind) in p.names(content, self.max_entities) {
                if seen.insert(name.to_lowercase()) {
                    candidates.push((name, self.entity_type(&kind)));
                }
            }
        }
        for (name, candidate_type) in crate::smart_ingest::extract_entity_candidates(content) {
            if seen.insert(name.to_ascii_lowercase()) {
                candidates.push((name, self.entity_type(&candidate_type)));
            }
        }
        // Dictionary NER: ontology labels and declared synonyms catch concepts
        // that the capitalized-span pass cannot see (and stay within the
        // ontology's vocabulary). Only a class names a thing. The label of a
        // relation or property is how a sentence says it: "is a", "sold".
        for term in self.vocabulary.iter().filter(|term| term.kind == "class") {
            for label in std::iter::once(&term.label).chain(term.alt_labels.iter()) {
                if label.trim().len() < 3 {
                    continue;
                }
                if mentions_term(content, label) && seen.insert(label.to_ascii_lowercase()) {
                    candidates.push((label.clone(), term.id.clone()));
                }
            }
        }
        candidates.truncate(self.max_entities);

        let entities: Vec<EntityProposal> = candidates
            .iter()
            .map(|(name, entity_type)| EntityProposal {
                name: name.clone(),
                entity_type: entity_type.clone(),
                properties: serde_json::json!({
                    "source_message_id": source_message_id,
                    "extractor": "ner-v1",
                }),
            })
            .collect();
        let mut relations = Vec::new();
        for (index, (head, _)) in candidates.iter().enumerate() {
            for (tail, _) in candidates.iter().skip(index + 1) {
                relations.push(RelationProposal {
                    head: head.clone(),
                    relation: "co_occurs".to_string(),
                    tail: tail.clone(),
                    confidence: Some(self.relation_confidence.to_string()),
                });
            }
        }
        relations.truncate(4);
        let temporal = if let Some(timestamp) = source_timestamp {
            let timestamp = timestamp.to_string();
            relations
                .iter()
                .map(|relation| TemporalFact {
                    subject: relation.head.clone(),
                    predicate: relation.relation.clone(),
                    object: relation.tail.clone(),
                    created_at: timestamp.clone(),
                    valid_at: Some(timestamp.clone()),
                    invalid_at: None,
                    expired_at: None,
                    qualifier: None,
                    polarity: Polarity::Affirmed,
                    source_ids: vec![source_message_id.clone()],
                    confidence: Some(self.relation_confidence),
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(Extraction {
            entities,
            relations,
            temporal,
            assertions: Vec::new(),
        })
    }
}

/// Destination for extracted structure. Production writes entities, typed
/// edges, and temporal facts; tests record calls in memory.
pub trait ExtractionSink {
    fn already_extracted(
        &self,
        source: &EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
    ) -> impl Future<Output = Result<bool>> + Send;

    fn write(
        &mut self,
        source: EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
        extraction: Extraction,
    ) -> impl Future<Output = Result<()>> + Send;

    fn record_failure(
        &mut self,
        source: EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
        error: &str,
    ) -> impl Future<Output = Result<()>> + Send;

    fn flush(&mut self) -> impl Future<Output = Result<()>> + Send;
}

/// Entity types written by the extraction lifecycle itself. They are internal
/// bookkeeping and must not be fed back through extraction or recall.
const INTERNAL_ENTITY_TYPES: &[&str] = &[
    "extraction_checkpoint",
    EXTRACTION_STATE_ENTITY_TYPE,
    "extraction_proposal",
    knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE,
];

/// Marks a source as already extracted for one job.
pub(crate) const EXTRACTION_STATE_ENTITY_TYPE: &str = "extraction_state";

/// True for rows written by the extraction/dream lifecycle itself. These are
/// bookkeeping, never source evidence for extraction or retrieval indexes.
pub(crate) fn is_internal_entity_type(entity_type: &str) -> bool {
    entity_type.starts_with("dream_") || INTERNAL_ENTITY_TYPES.contains(&entity_type)
}

fn checkpoint_entity_id(session_id: Uuid, job: &str) -> Uuid {
    Uuid::new_v5(
        &session_id,
        format!("extraction-checkpoint:{job}").as_bytes(),
    )
}

fn state_entity_id(source_entity_id: Uuid, job: &ExtractionJob) -> Uuid {
    Uuid::new_v5(
        &source_entity_id,
        format!("extraction-state:{}", job.checkpoint_key()).as_bytes(),
    )
}

fn internal_entity(
    entity_id: Uuid,
    session_id: Uuid,
    tenant_id: Uuid,
    name: String,
    entity_type: &str,
    properties: serde_json::Value,
) -> EntityEntry {
    let now = jiff::Timestamp::now();
    EntityEntry {
        tenant_id,
        entity_id,
        session_id,
        entity_name: name,
        entity_type: entity_type.to_string(),
        context_snippet: String::new(),
        entity_embedding: None,
        confidence: 1.0,
        state: MemoryState::Unavailable,
        created_at: now,
        properties,
        content_hash: None,
        updated_at: Some(now),
        ..Default::default()
    }
}

async fn put_quarantined<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    entry: &EntityEntry,
) -> Result<()> {
    storage.entity_put(ctx, entry).await?;
    // CQL `entity_put` does not persist `state`; use the explicit state path so
    // extraction output is actually quarantined from recall.
    storage
        .entity_update_state(
            ctx,
            entry.session_id,
            entry.entity_id,
            MemoryState::Unavailable,
        )
        .await?;
    crate::dream_pipeline::journal::recorded(ctx, entry).await
}

/// Checkpoint store backed by ordinary memory entities in the same tenant and
/// session. Internal state is `Unavailable`, so it is not retrievable.
pub struct EntityCheckpoints<'a, S: Storage + ?Sized> {
    pub storage: &'a S,
    pub ctx: &'a TenantContext,
    pub session_id: Uuid,
}

impl<S: Storage + ?Sized> Checkpoints for EntityCheckpoints<'_, S> {
    async fn load(&self, job: &str) -> Result<Option<Cursor>> {
        let id = checkpoint_entity_id(self.session_id, job);
        let Some(entry) = self
            .storage
            .entity_get_by_id(self.ctx, self.session_id, id)
            .await?
        else {
            return Ok(None);
        };
        let Some(encoded) = entry
            .properties
            .get("cursor_hex")
            .and_then(|value| value.as_str())
        else {
            return Ok(None);
        };
        Ok(Some(
            hex::decode(encoded).context("invalid extraction cursor")?,
        ))
    }

    async fn save(&self, job: &str, cursor: &[u8]) -> Result<()> {
        let entry = internal_entity(
            checkpoint_entity_id(self.session_id, job),
            self.session_id,
            self.ctx.tenant_id,
            format!("extraction checkpoint {job}"),
            "extraction_checkpoint",
            serde_json::json!({
                "job": job,
                "cursor_hex": hex::encode(cursor),
            }),
        );
        put_quarantined(self.storage, self.ctx, &entry).await?;
        Ok(())
    }
}

fn extraction_state_entity(
    source: &EntityEntry,
    content_hash: &str,
    job: &ExtractionJob,
    status: &str,
    error: Option<&str>,
) -> EntityEntry {
    let mut properties = serde_json::json!({
        "content_hash": content_hash,
        "ontology_version": job.ontology.version,
        "extractor_version": job.extractor_version,
        "status": status,
        "source_entity_id": source.entity_id,
    });
    if let Some(error) = error {
        properties["error"] = serde_json::Value::String(error.chars().take(1000).collect());
    }
    internal_entity(
        state_entity_id(source.entity_id, job),
        source.session_id,
        source.tenant_id,
        format!("extraction state {}", source.entity_id),
        EXTRACTION_STATE_ENTITY_TYPE,
        properties,
    )
}

/// The id of an extracted entity: canonical within the tenant, so the same
/// entity mentioned by many source messages resolves to one node, which is
/// what lets a two-hop traversal go message -> entity -> message. The source
/// id is kept on the `mentions` edge metadata, not baked into the entity id.
///
/// Builds before 0.8.6 derived it per source message
/// (`new_v5(source_id, "entity:{type}:{name}")`); see
/// `dream_pipeline::retire_legacy_proposals` for how those rows are handled.
pub(crate) fn canonical_proposal_id(tenant_id: Uuid, name: &str, entity_type: &str) -> Uuid {
    let normalized = name.trim().to_ascii_lowercase();
    Uuid::new_v5(
        &tenant_id,
        format!("canonical-entity:{entity_type}:{normalized}").as_bytes(),
    )
}

/// The per-source id builds before 0.8.6 gave an extracted entity. Only for
/// recognising those rows; nothing writes this form any more.
pub(crate) fn legacy_proposal_id(source_entity_id: Uuid, name: &str, entity_type: &str) -> Uuid {
    Uuid::new_v5(
        &source_entity_id,
        format!("entity:{entity_type}:{name}").as_bytes(),
    )
}

/// Production extraction sink. It writes only through the normal entity and
/// graph seams; the source corpus is never rewritten.
pub struct EntityExtractionSink<'a, S: Storage + ?Sized> {
    pub storage: &'a S,
    pub ctx: &'a TenantContext,
}

impl<S: Storage + ?Sized> EntityExtractionSink<'_, S> {
    fn proposal_entity_id(source: &EntityEntry, name: &str, entity_type: &str) -> Uuid {
        canonical_proposal_id(source.tenant_id, name, entity_type)
    }

    async fn ensure_endpoint_entity(&self, source: &EntityEntry, name: &str) -> Result<Uuid> {
        let id = Self::proposal_entity_id(source, name, "concept");
        let mut properties = serde_json::json!({
            "source_entity_id": source.entity_id,
            "proposal": true,
            "extraction_derived": true,
        });
        if let Some(object) = properties.as_object_mut() {
            object.insert(
                "extractor_version".into(),
                serde_json::Value::String(String::new()),
            );
        }
        let entry = EntityEntry {
            tenant_id: source.tenant_id,
            entity_id: id,
            session_id: source.session_id,
            entity_name: name.to_string(),
            entity_type: "concept".to_string(),
            context_snippet: source.context_snippet.clone(),
            confidence: source.confidence,
            // Extraction output is quarantined until resolution/dedup. It
            // must not displace source evidence in normal recall.
            state: MemoryState::Unavailable,
            created_at: source.created_at,
            properties,
            ..Default::default()
        };
        put_quarantined(self.storage, self.ctx, &entry).await?;
        Ok(id)
    }

    fn deterministic_assertion_id(source_id: Uuid, assertion: &FactAssertion) -> Uuid {
        let key = format!(
            "assertion:{}:{}:{}:{:?}:{}:{:?}:{:?}",
            assertion.subject,
            assertion.predicate,
            assertion.object,
            assertion.qualifier,
            assertion.polarity.as_str(),
            assertion.valid_at,
            assertion.invalid_at,
        );
        Uuid::new_v5(&source_id, key.as_bytes())
    }
}

impl<S: Storage + ?Sized> ExtractionSink for EntityExtractionSink<'_, S> {
    async fn already_extracted(
        &self,
        source: &EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
    ) -> Result<bool> {
        let id = state_entity_id(source.entity_id, job);
        let properties = if let Some(properties) =
            crate::dream_pipeline::journal::previous(self.ctx, source.session_id, id).await?
        {
            properties
        } else {
            let Some(entry) = self
                .storage
                .entity_get_by_id(self.ctx, source.session_id, id)
                .await?
            else {
                return Ok(false);
            };
            entry.properties
        };
        Ok(
            properties.get("status").and_then(|v| v.as_str()) == Some("ok")
                && properties.get("content_hash").and_then(|v| v.as_str()) == Some(content_hash)
                && properties.get("ontology_version").and_then(|v| v.as_str())
                    == Some(job.ontology.version.as_str())
                && properties.get("extractor_version").and_then(|v| v.as_str())
                    == Some(job.extractor_version.as_str()),
        )
    }

    async fn write(
        &mut self,
        source: EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
        extraction: Extraction,
    ) -> Result<()> {
        let Extraction {
            entities,
            relations,
            temporal,
            assertions,
        } = extraction;

        let source_message_id = serde_json::from_str::<serde_json::Value>(&source.context_snippet)
            .ok()
            .and_then(|value| {
                value
                    .get("id")
                    .and_then(|id| id.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| source.entity_id.to_string());
        let mut entity_ids = HashMap::new();
        for proposal in &entities {
            let id = Self::proposal_entity_id(&source, &proposal.name, &proposal.entity_type);
            entity_ids.insert(proposal.name.clone(), id);
            let mut properties = if proposal.properties.is_object() {
                proposal.properties.clone()
            } else {
                serde_json::json!({})
            };
            if let Some(object) = properties.as_object_mut() {
                object.insert(
                    "source_entity_id".into(),
                    serde_json::json!(source.entity_id),
                );
                object.insert("extraction_derived".into(), serde_json::Value::Bool(true));
                object.insert(
                    "ontology_version".into(),
                    serde_json::Value::String(job.ontology.version.clone()),
                );
                object.insert(
                    "extractor_version".into(),
                    serde_json::Value::String(job.extractor_version.clone()),
                );
            }
            let entry = EntityEntry {
                tenant_id: source.tenant_id,
                entity_id: id,
                session_id: source.session_id,
                entity_name: proposal.name.clone(),
                entity_type: proposal.entity_type.clone(),
                context_snippet: source.context_snippet.clone(),
                confidence: source.confidence,
                // Extraction output is quarantined until resolution/dedup.
                state: MemoryState::Unavailable,
                created_at: source.created_at,
                properties,
                ..Default::default()
            };
            put_quarantined(self.storage, self.ctx, &entry).await?;
            let metadata = serde_json::json!({
                "source_entity_id": source.entity_id,
                "source_message_id": source_message_id,
                "confidence": source.confidence,
                "support_count": 1,
                "extractor_version": job.extractor_version,
            })
            .to_string();
            crate::graph_write::create_typed_edge(
                self.storage,
                self.ctx,
                source.session_id,
                source.entity_id,
                "mentions",
                id,
                source.confidence,
                Some(metadata),
            )
            .await?;
        }

        for relation in &relations {
            let head_id = match entity_ids.get(&relation.head) {
                Some(id) => *id,
                None => self.ensure_endpoint_entity(&source, &relation.head).await?,
            };
            let tail_id = match entity_ids.get(&relation.tail) {
                Some(id) => *id,
                None => self.ensure_endpoint_entity(&source, &relation.tail).await?,
            };
            let weight = match relation.confidence.as_deref().map(str::parse::<f64>) {
                Some(Ok(weight)) => weight,
                Some(Err(error)) => {
                    tracing::warn!(source = %source.entity_id, %error, "a relation has a confidence that is not a number; using 1");
                    1.0
                }
                None => 1.0,
            };
            let metadata = serde_json::json!({
                "source_entity_id": source.entity_id,
                "source_message_id": source_message_id,
                "confidence": weight,
                "support_count": 1,
                "ontology_version": job.ontology.version,
                "extractor_version": job.extractor_version,
            })
            .to_string();
            crate::graph_write::create_typed_edge(
                self.storage,
                self.ctx,
                source.session_id,
                head_id,
                relation.relation.clone(),
                tail_id,
                weight,
                Some(metadata),
            )
            .await?;
        }

        let mut all_assertions = assertions;
        all_assertions.extend(
            Extraction {
                temporal,
                ..Default::default()
            }
            .into_assertions(),
        );
        for assertion in &mut all_assertions {
            let source_id = source.entity_id.to_string();
            if !assertion.source_ids.iter().any(|id| id == &source_id) {
                assertion.source_ids.push(source_id);
            }
            assertion.assertion_id = Self::deterministic_assertion_id(source.entity_id, assertion);
        }
        knowledge_lifecycle::persist_assertions(
            self.storage,
            self.ctx,
            source.session_id,
            &all_assertions,
        )
        .await?;

        let mut state = extraction_state_entity(&source, content_hash, job, "ok", None);
        if job.extractor_version == WITH_MENTIONS {
            state.properties["mentions"] = serde_json::to_value(
                entities
                    .iter()
                    .map(|e| (&e.entity_type, &e.name))
                    .collect::<Vec<_>>(),
            )?;
        }
        put_quarantined(self.storage, self.ctx, &state).await?;
        crate::derived_copies::clear_if_forgotten(self.storage, self.ctx, &source).await
    }

    async fn record_failure(
        &mut self,
        source: EntityEntry,
        content_hash: &str,
        job: &ExtractionJob,
        error: &str,
    ) -> Result<()> {
        let state = extraction_state_entity(&source, content_hash, job, "failed", Some(error));
        put_quarantined(self.storage, self.ctx, &state).await?;
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Row stream over a session's normal entity store.
///
/// Streams the partition in `chunk_size` pages (`entity_stream_session`), so
/// a slice reads only as far as it consumes plus the channel's read-ahead,
/// and a session of any size can be extracted. It used to list the whole
/// session on every slice, and `entity_list_session` refuses a partition past
/// its row cap, so a large session could not be extracted at all.
/// The stream carries every state; retracted rows are skipped
/// here, as the listing skipped them.
pub struct EntityRowStream<S> {
    storage: Arc<S>,
    ctx: TenantContext,
    session_id: Uuid,
    chunk_size: usize,
    turn_evidence: bool,
    live: Option<LiveSessionStream>,
    buffer: std::vec::IntoIter<EntityEntry>,
    consumed: u64,
    skip_remaining: u64,
}

/// The producer reading the partition and the channel it fills. The producer
/// is polled alongside the receiver, so it needs no task of its own and a
/// panic in it surfaces here rather than looking like the end of the session.
struct LiveSessionStream {
    producer: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    producer_done: bool,
    rx: tokio::sync::mpsc::Receiver<Result<Vec<EntityEntry>>>,
}

impl<S: Storage + 'static> EntityRowStream<S> {
    pub async fn new(
        storage: Arc<S>,
        ctx: TenantContext,
        session_id: Uuid,
        chunk_size: usize,
    ) -> Result<Self> {
        Ok(Self {
            storage,
            ctx,
            session_id,
            chunk_size: chunk_size.max(1),
            turn_evidence: false,
            live: None,
            buffer: Vec::new().into_iter(),
            consumed: 0,
            skip_remaining: 0,
        })
    }

    fn start(&self) -> LiveSessionStream {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let storage = Arc::clone(&self.storage);
        let ctx = self.ctx.clone();
        let session_id = self.session_id;
        let chunk_size = self.chunk_size;
        let producer = Box::pin(async move {
            storage
                .entity_stream_session(ctx, session_id, chunk_size, tx)
                .await;
        });
        LiveSessionStream {
            producer,
            producer_done: false,
            rx,
        }
    }

    /// The next page of the partition, or `None` once it is exhausted.
    async fn next_chunk(&mut self) -> Result<Option<Vec<EntityEntry>>> {
        if let Some(page) = crate::dream_pipeline::extraction_page(
            &self.ctx,
            self.session_id,
            self.consumed,
            self.chunk_size,
        )
        .await?
        {
            self.skip_remaining = 0;
            return Ok((!page.is_empty()).then_some(page));
        }
        if self.live.is_none() {
            self.live = Some(self.start());
        }
        let session_id = self.session_id;
        let Some(live) = self.live.as_mut() else {
            anyhow::bail!("entity row stream for session {session_id} was not started");
        };
        let chunk = loop {
            if live.producer_done {
                // The producer has returned and dropped its sender, so the
                // channel holds what is left and then closes.
                break live.rx.recv().await;
            }
            tokio::select! {
                biased;
                chunk = live.rx.recv() => break chunk,
                () = &mut live.producer => live.producer_done = true,
            }
        };
        // One place turns a page into a result, so a read error is never
        // mistaken for the end of the session.
        chunk
            .transpose()
            .with_context(|| format!("streaming session {session_id} for extraction"))
    }
}

impl<S: Storage + 'static> RowStream for EntityRowStream<S> {
    type Row = EntityEntry;

    async fn seek(&mut self, cursor: Cursor) -> Result<()> {
        let skip = match cursor.as_slice().try_into() {
            Ok(bytes) => u64::from_le_bytes(bytes),
            Err(_) => anyhow::bail!("invalid entity extraction cursor"),
        };
        // A seek restarts the walk from the head of the partition.
        self.live = None;
        self.buffer = Vec::new().into_iter();
        self.skip_remaining = skip;
        self.consumed = skip;
        Ok(())
    }

    async fn next_row(&mut self) -> Result<Option<EntityEntry>> {
        loop {
            let Some(entry) = self.buffer.next() else {
                match self.next_chunk().await? {
                    Some(chunk) => {
                        self.buffer = chunk.into_iter();
                        continue;
                    }
                    None => return Ok(None),
                }
            };
            if !entry.state.is_retrievable()
                || is_internal_entity_type(&entry.entity_type)
                || entry
                    .properties
                    .get("extraction_derived")
                    .and_then(|value| value.as_bool())
                    == Some(true)
            {
                continue;
            }
            // The cursor counts source rows only. Internal extraction state
            // must not shift the resume point or hide unprocessed source rows.
            if self.skip_remaining > 0 {
                self.skip_remaining -= 1;
                continue;
            }
            if self.turn_evidence {
                crate::ontology_reasoning::evidence_graph::turns::record(
                    self.storage.as_ref(),
                    &self.ctx,
                    &entry,
                )
                .await?;
            }
            self.consumed += 1;
            return Ok(Some(entry));
        }
    }

    fn cursor(&self) -> Option<Cursor> {
        (self.consumed > 0).then(|| self.consumed.to_le_bytes().to_vec())
    }
}

/// One bounded slice of a dream's extraction over a session.
///
/// Examines at most `slice.max_items` source rows, resuming from
/// the job cursor. `fresh` restarts the cursor at the first row: a new dream
/// must re-walk the session, because the cursor counts rows and a turn
/// written since the last dream can sort before it in the partition, where a
/// resumed walk would never reach it. Rows already extracted are skipped by
/// content hash, so the re-walk extracts only what changed.
pub async fn run_dream_extraction_slice<S, E>(
    storage: Arc<S>,
    ctx: TenantContext,
    session_id: Uuid,
    extractor: &E,
    ontology: &OntologySpec,
    slice: ExtractionSlice<'_>,
) -> Result<ExtractionReport>
where
    S: Storage + 'static,
    E: EntityExtractor,
{
    let job = ExtractionJob {
        id: format!("entity-extraction:{}:{session_id}", ctx.tenant_id),
        ontology: ontology.clone(),
        extractor_version: slice.extractor_version.to_owned(),
    };
    let mut stream =
        EntityRowStream::new(Arc::clone(&storage), ctx.clone(), session_id, BATCH_ROWS).await?;
    let checkpoints = EntityCheckpoints {
        storage: storage.as_ref(),
        ctx: &ctx,
        session_id,
    };
    stream.turn_evidence = crate::ontology_reasoning::evidence_graph::enabled();
    if slice.fresh {
        checkpoints
            .save(&job.checkpoint_key(), &0u64.to_le_bytes())
            .await?;
    }
    let mut sink = EntityExtractionSink {
        storage: storage.as_ref(),
        ctx: &ctx,
    };
    backfill_entities(
        &mut stream,
        &checkpoints,
        extractor,
        &mut sink,
        &job,
        BATCH_ROWS as u64,
        slice.max_items,
    )
    .await
}

/// Stable content hash for idempotency. The hash covers the exact stored
/// context text; any edit re-extracts the item.
pub fn content_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    format!("sha256:{}", hex::encode(digest))
}

impl ExtractionJob {
    /// Checkpoint key scoped by ontology/extractor version.
    pub fn checkpoint_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.id, self.ontology.version, self.extractor_version
        )
    }
}

/// Stream stored entities through an extractor with resume and version-aware
/// skipping. `max_items` bounds one tick; the caller resumes later.
pub async fn backfill_entities<S, C, E, K>(
    source: &mut S,
    checkpoints: &C,
    extractor: &E,
    sink: &mut K,
    job: &ExtractionJob,
    checkpoint_every: u64,
    max_items: usize,
) -> Result<ExtractionReport>
where
    S: RowStream<Row = EntityEntry>,
    C: Checkpoints,
    E: EntityExtractor,
    K: ExtractionSink,
{
    anyhow::ensure!(checkpoint_every > 0, "checkpoint_every must be > 0");
    let mut report = ExtractionReport::default();
    // Cursors are scoped by ontology/extractor version: a version bump is a
    // fresh logical job and must reprocess from the start.
    let checkpoint_job = job.checkpoint_key();
    if let Some(cursor) = checkpoints.load(&checkpoint_job).await? {
        source.seek(cursor).await?;
        report.resumed = true;
    }

    let mut examined = 0usize;
    while examined < max_items {
        let Some(entry) = source.next_row().await? else {
            break;
        };
        examined += 1;
        let hash = content_hash(&entry.context_snippet);
        if sink.already_extracted(&entry, &hash, job).await? {
            report.skipped += 1;
        } else {
            match extractor.extract_source(&entry, &job.ontology).await {
                Ok(mut extraction) => {
                    if let Some(profile) = &job.ontology.discovery
                        && let Some(proposal) = profile.proposal(&entry, &hash)
                    {
                        extraction.entities.push(proposal);
                    }
                    report.entities += extraction.entities.len() as u64;
                    report.relations += extraction.relations.len() as u64;
                    report.temporal += extraction.temporal.len() as u64;
                    report.assertions += extraction.assertions.len() as u64;
                    sink.write(entry, &hash, job, extraction).await?;
                    report.processed += 1;
                }
                Err(error) => {
                    sink.record_failure(entry, &hash, job, &error.to_string())
                        .await?;
                    report.failed += 1;
                }
            }
        }

        if examined.is_multiple_of(checkpoint_every as usize) {
            sink.flush().await?;
            if let Some(cursor) = source.cursor() {
                checkpoints.save(&checkpoint_job, &cursor).await?;
            }
        }
    }
    sink.flush().await?;
    if let Some(cursor) = source.cursor() {
        checkpoints.save(&checkpoint_job, &cursor).await?;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    fn entry(id: u128, text: &str) -> EntityEntry {
        EntityEntry {
            entity_id: Uuid::from_u128(id),
            context_snippet: text.to_string(),
            ..Default::default()
        }
    }

    struct VecStream {
        rows: std::vec::IntoIter<EntityEntry>,
        consumed: u64,
    }

    impl RowStream for VecStream {
        type Row = EntityEntry;
        async fn seek(&mut self, cursor: Cursor) -> Result<()> {
            let skip = u64::from_le_bytes(cursor.as_slice().try_into().unwrap());
            for _ in 0..skip {
                self.rows.next();
            }
            self.consumed = skip;
            Ok(())
        }
        async fn next_row(&mut self) -> Result<Option<EntityEntry>> {
            let row = self.rows.next();
            if row.is_some() {
                self.consumed += 1;
            }
            Ok(row)
        }
        fn cursor(&self) -> Option<Cursor> {
            (self.consumed > 0).then(|| self.consumed.to_le_bytes().to_vec())
        }
    }

    struct MemCheckpoints {
        cursors: RefCell<HashMap<String, Cursor>>,
    }

    impl Checkpoints for MemCheckpoints {
        async fn load(&self, job: &str) -> Result<Option<Cursor>> {
            Ok(self.cursors.borrow().get(job).cloned())
        }
        async fn save(&self, job: &str, cursor: &[u8]) -> Result<()> {
            self.cursors
                .borrow_mut()
                .insert(job.to_string(), cursor.to_vec());
            Ok(())
        }
    }

    struct FakeExtractor {
        fail_on: Option<String>,
    }

    impl EntityExtractor for FakeExtractor {
        async fn extract(&self, text: &str, _ontology: &OntologySpec) -> Result<Extraction> {
            if self.fail_on.as_deref() == Some(text) {
                anyhow::bail!("extractor failed");
            }
            Ok(Extraction {
                entities: vec![EntityProposal {
                    name: text.to_string(),
                    entity_type: "topic".into(),
                    properties: serde_json::Value::Null,
                }],
                relations: vec![],
                temporal: vec![],
                assertions: vec![],
            })
        }
    }

    #[derive(Default)]
    struct FakeSink {
        state: HashMap<Uuid, (String, String, String, String)>,
        written: Vec<(Uuid, Extraction)>,
        failures: Vec<(Uuid, String)>,
    }

    impl ExtractionSink for FakeSink {
        async fn already_extracted(
            &self,
            source: &EntityEntry,
            content_hash: &str,
            job: &ExtractionJob,
        ) -> Result<bool> {
            Ok(self.state.get(&source.entity_id).is_some_and(
                |(hash, ontology, extractor, status)| {
                    hash == content_hash
                        && ontology == &job.ontology.version
                        && extractor == &job.extractor_version
                        && status == "ok"
                },
            ))
        }

        async fn write(
            &mut self,
            source: EntityEntry,
            content_hash: &str,
            job: &ExtractionJob,
            extraction: Extraction,
        ) -> Result<()> {
            self.state.insert(
                source.entity_id,
                (
                    content_hash.to_string(),
                    job.ontology.version.clone(),
                    job.extractor_version.clone(),
                    "ok".into(),
                ),
            );
            self.written.push((source.entity_id, extraction));
            Ok(())
        }

        async fn record_failure(
            &mut self,
            source: EntityEntry,
            _content_hash: &str,
            _job: &ExtractionJob,
            error: &str,
        ) -> Result<()> {
            self.failures.push((source.entity_id, error.to_string()));
            Ok(())
        }

        async fn flush(&mut self) -> Result<()> {
            Ok(())
        }
    }

    fn job() -> ExtractionJob {
        ExtractionJob {
            id: "entity-extraction-test".into(),
            ontology: OntologySpec {
                version: "bfo-ro-v1".into(),
                entity_labels: vec!["topic".into()],
                relation_labels: vec!["related_to".into()],
                discovery: None,
            },
            extractor_version: "fake-v1".into(),
        }
    }

    #[tokio::test]
    async fn ontology_installed_ner_prefers_longest_label_before_heuristics() {
        let mut ontology = job().ontology;
        ontology.discovery = Some(std::sync::Arc::new(
            serde_json::from_value(serde_json::json!({
              "named_entities":{"new":"other","new haven":"location"}
            }))
            .unwrap(),
        ));
        let extractor = NerEntityExtractor {
            vocabulary: vec![],
            max_entities: 1,
            relation_confidence: 0.6,
        };
        let output = extractor
            .extract("New Haven hosted the event.", &ontology)
            .await
            .unwrap();
        assert_eq!(output.entities[0].name, "New Haven");
        assert_eq!(output.entities[0].entity_type, "location");
    }

    #[tokio::test]
    async fn ontology_discovery_is_source_scoped_and_does_not_assert_edges() {
        let mut job = job();
        job.ontology.discovery = Some(Default::default());
        let mut source = VecStream {
            rows: vec![
                entry(
                    1,
                    r#"{"@id":"x","custom:maps":{"@id":"z","@type":"Z"},"@type":"X"}"#,
                ),
                entry(2, r#"{"@id":"y","calibratedBy":"z"}"#),
            ]
            .into_iter(),
            consumed: 0,
        };
        let checkpoints = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        let mut sink = FakeSink::default();
        backfill_entities(
            &mut source,
            &checkpoints,
            &FakeExtractor { fail_on: None },
            &mut sink,
            &job,
            1,
            100,
        )
        .await
        .unwrap();
        let proposals: Vec<_> = sink
            .written
            .iter()
            .map(|(_, e)| {
                assert!(e.relations.is_empty() && e.assertions.is_empty());
                e.entities
                    .iter()
                    .find(|p| p.entity_type == "ontology_proposal")
                    .unwrap()
            })
            .collect();
        assert_ne!(proposals[0].name, proposals[1].name);
        let candidates = proposals[0].properties["candidates"].as_array().unwrap();
        assert!(candidates.iter().any(|v| v["predicate"] == "custom:maps"
            && v["observed_domain"] == "X"
            && v["observed_range"] == "Z"));
    }

    #[tokio::test]
    async fn streams_once_and_skips_unchanged_on_rerun() {
        let rows = vec![entry(1, "alpha"), entry(2, "beta")];
        let mut source = VecStream {
            rows: rows.clone().into_iter(),
            consumed: 0,
        };
        let checkpoints = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        let extractor = FakeExtractor { fail_on: None };
        let mut sink = FakeSink::default();

        let first = backfill_entities(
            &mut source,
            &checkpoints,
            &extractor,
            &mut sink,
            &job(),
            1,
            100,
        )
        .await
        .unwrap();
        assert_eq!(first.processed, 2);
        assert_eq!(first.entities, 2);
        assert_eq!(sink.written.len(), 2);

        let mut source = VecStream {
            rows: rows.clone().into_iter(),
            consumed: 0,
        };
        let second = backfill_entities(
            &mut source,
            &checkpoints,
            &extractor,
            &mut sink,
            &job(),
            1,
            100,
        )
        .await
        .unwrap();
        assert!(second.resumed);
        assert_eq!(second.skipped, 0, "a resumed cursor is not re-examined");
        assert_eq!(sink.written.len(), 2, "resume writes nothing");

        // A fresh cursor re-examines rows; the state ledger skips them.
        let fresh = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        let mut source = VecStream {
            rows: rows.into_iter(),
            consumed: 0,
        };
        let third = backfill_entities(&mut source, &fresh, &extractor, &mut sink, &job(), 1, 100)
            .await
            .unwrap();
        assert_eq!(third.skipped, 2);
        assert_eq!(sink.written.len(), 2, "unchanged content is not rewritten");
    }

    #[tokio::test]
    async fn version_bump_reprocesses_exactly_once() {
        let rows = vec![entry(1, "alpha")];
        let extractor = FakeExtractor { fail_on: None };
        let mut sink = FakeSink::default();
        let checkpoints = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        backfill_entities(
            &mut VecStream {
                rows: rows.clone().into_iter(),
                consumed: 0,
            },
            &checkpoints,
            &extractor,
            &mut sink,
            &job(),
            1,
            100,
        )
        .await
        .unwrap();

        let mut bumped = job();
        bumped.ontology.version = "bfo-ro-v2".into();
        let report = backfill_entities(
            &mut VecStream {
                rows: rows.into_iter(),
                consumed: 0,
            },
            &checkpoints,
            &extractor,
            &mut sink,
            &bumped,
            1,
            100,
        )
        .await
        .unwrap();
        assert_eq!(report.processed, 1);
        assert_eq!(sink.written.len(), 2);
    }

    #[tokio::test]
    async fn extractor_failure_is_recorded_and_does_not_advance_state() {
        let rows = vec![entry(1, "bad"), entry(2, "good")];
        let extractor = FakeExtractor {
            fail_on: Some("bad".into()),
        };
        let mut sink = FakeSink::default();
        let checkpoints = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        let report = backfill_entities(
            &mut VecStream {
                rows: rows.into_iter(),
                consumed: 0,
            },
            &checkpoints,
            &extractor,
            &mut sink,
            &job(),
            1,
            100,
        )
        .await
        .unwrap();
        assert_eq!(report.failed, 1);
        assert_eq!(report.processed, 1);
        assert_eq!(sink.failures.len(), 1);
        assert_eq!(sink.written.len(), 1);
    }

    #[tokio::test]
    async fn max_items_bounds_one_tick() {
        let rows = vec![entry(1, "a"), entry(2, "b"), entry(3, "c")];
        let extractor = FakeExtractor { fail_on: None };
        let mut sink = FakeSink::default();
        let checkpoints = MemCheckpoints {
            cursors: RefCell::new(HashMap::new()),
        };
        let report = backfill_entities(
            &mut VecStream {
                rows: rows.into_iter(),
                consumed: 0,
            },
            &checkpoints,
            &extractor,
            &mut sink,
            &job(),
            2,
            2,
        )
        .await
        .unwrap();
        assert_eq!(report.processed, 2);
        assert_eq!(sink.written.len(), 2);
    }

    /// The dream's NER resolves types through the declared vocabulary, never
    /// an empty one.
    #[test]
    fn ner_carries_the_declared_vocabulary() {
        let extractor = NerEntityExtractor::from_declared_vocabulary().unwrap();
        assert_eq!(
            extractor.vocabulary_len(),
            crate::rule_palette::vocabulary().len()
        );
        assert!(extractor.vocabulary_len() > 0);
    }

    #[tokio::test]
    async fn ner_extracts_speaker_entities_relations_and_time() {
        let extractor = NerEntityExtractor::from_declared_vocabulary().unwrap();
        let context = serde_json::json!({
            "id": "s1:1",
            "speaker": "Adelaide",
            "content": "Adelaide met Paris with Acme Corp.",
            "timestamp": "2:05 pm on 8 May, 2023",
        });
        let ontology = OntologySpec {
            version: "test-v1".into(),
            entity_labels: Vec::new(),
            relation_labels: Vec::new(),
            discovery: None,
        };
        let extraction = extractor
            .extract(&context.to_string(), &ontology)
            .await
            .unwrap();
        let names: Vec<&str> = extraction
            .entities
            .iter()
            .map(|entity| entity.name.as_str())
            .collect();
        assert!(names.contains(&"Adelaide"));
        assert!(names.contains(&"Paris"));
        assert!(names.contains(&"Acme Corp"));
        assert!(
            extraction
                .relations
                .iter()
                .any(|relation| relation.relation == "co_occurs")
        );
        assert!(
            extraction
                .temporal
                .iter()
                .any(|fact| fact.source_ids == vec!["s1:1".to_string()])
        );
    }

    /// The labels of relations are how a sentence says something, not things
    /// it names, and a term is found as a word, not inside one.
    #[tokio::test]
    async fn plain_words_do_not_become_names() {
        let mut extractor = NerEntityExtractor::from_declared_vocabulary().unwrap();
        extractor.max_entities = 100;
        let ontology = production_job().ontology;
        for (text, names) in [
            ("Quillon is a sailor. We sold our boat.", &["Quillon"][..]),
            ("She documented the source of the title.", &[]),
            ("I keep the document in Lisbon.", &["Lisbon", "Document"]),
        ] {
            let found = extractor.extract(text, &ontology).await.unwrap().entities;
            let found: Vec<_> = found.iter().map(|entity| entity.name.as_str()).collect();
            assert_eq!(found, names, "{text}");
        }
    }

    #[tokio::test]
    async fn ner_reads_speaker_from_source_properties_when_context_is_raw() {
        let extractor = NerEntityExtractor::from_declared_vocabulary().unwrap();
        let source = EntityEntry {
            entity_id: Uuid::from_u128(7),
            context_snippet: serde_json::json!({
                "id": "s1:1",
                "content": "We adopted a dog named Biscuit.",
                "timestamp": "2:05 pm on 8 May, 2023",
            })
            .to_string(),
            properties: serde_json::json!({"speaker": "Adelaide"}),
            ..Default::default()
        };
        let ontology = OntologySpec {
            version: "test-v1".into(),
            entity_labels: Vec::new(),
            relation_labels: Vec::new(),
            discovery: None,
        };
        let extraction = extractor.extract_source(&source, &ontology).await.unwrap();
        assert!(
            extraction
                .entities
                .iter()
                .any(|entity| entity.name == "Adelaide")
        );
    }

    fn test_ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    fn production_job() -> ExtractionJob {
        ExtractionJob {
            id: "test-extraction".into(),
            ontology: OntologySpec {
                version: "ontology-v1".into(),
                entity_labels: vec!["person".into(), "concept".into()],
                relation_labels: vec!["likes".into()],
                discovery: None,
            },
            extractor_version: "extractor-v1".into(),
        }
    }

    #[tokio::test]
    async fn production_sink_writes_entities_edges_assertions_and_state() {
        use crate::storage::mock::MockStorage;

        let storage = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let source = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::from_u128(1),
            session_id,
            entity_name: "message-1".into(),
            entity_type: "message".into(),
            context_snippet: "Alice likes coffee with cream.".into(),
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        storage.entity_put(&ctx, &source).await.unwrap();
        let job = production_job();
        let assertion = FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: "alice".into(),
            predicate: "likes".into(),
            object: "coffee".into(),
            qualifier: Some("with_cream".into()),
            polarity: Polarity::Negated,
            created_at: jiff::Timestamp::now(),
            valid_at: jiff::Timestamp::now(),
            invalid_at: None,
            expired_at: None,
            source_ids: vec!["message-1".into()],
            confidence: 0.9,
            uncertainty_set_id: None,
        };
        let extraction = Extraction {
            entities: vec![
                EntityProposal {
                    name: "Alice".into(),
                    entity_type: "person".into(),
                    properties: serde_json::Value::Null,
                },
                EntityProposal {
                    name: "coffee".into(),
                    entity_type: "concept".into(),
                    properties: serde_json::Value::Null,
                },
            ],
            relations: vec![RelationProposal {
                head: "Alice".into(),
                relation: "likes".into(),
                tail: "coffee".into(),
                confidence: Some("0.8".into()),
            }],
            temporal: vec![],
            assertions: vec![assertion],
        };
        let mut sink = EntityExtractionSink {
            storage: &storage,
            ctx: &ctx,
        };
        let hash = content_hash(&source.context_snippet);
        sink.write(source.clone(), &hash, &job, extraction)
            .await
            .unwrap();

        let entities = storage.entity_list_all(&ctx).await.unwrap();
        assert!(entities.iter().any(|entry| entry.entity_name == "Alice"));
        assert!(entities.iter().any(|entry| entry.entity_name == "coffee"));
        let assertion_entity = entities
            .iter()
            .find(|entry| entry.entity_type == knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE)
            .unwrap();
        assert!(assertion_entity.context_snippet.contains("with_cream"));
        let edges = storage
            .typed_edge_list_session(&ctx, session_id)
            .await
            .unwrap();
        assert!(edges.iter().any(|edge| edge.edge_type == "likes"));
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.edge_type == "mentions")
                .count(),
            2
        );
        assert!(sink.already_extracted(&source, &hash, &job).await.unwrap());
    }

    #[tokio::test]
    async fn production_sink_retries_changed_or_failed_state() {
        use crate::storage::mock::MockStorage;

        let storage = MockStorage::new();
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let source = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::from_u128(2),
            session_id,
            entity_name: "message-2".into(),
            entity_type: "message".into(),
            context_snippet: "Alice likes tea.".into(),
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        // Output for a source that is not stored is cleared as forgotten.
        storage.entity_put(&ctx, &source).await.unwrap();
        let job = production_job();
        let mut sink = EntityExtractionSink {
            storage: &storage,
            ctx: &ctx,
        };
        let hash = content_hash(&source.context_snippet);
        assert!(!sink.already_extracted(&source, &hash, &job).await.unwrap());
        sink.record_failure(source.clone(), &hash, &job, "bad row")
            .await
            .unwrap();
        assert!(!sink.already_extracted(&source, &hash, &job).await.unwrap());
        sink.write(source.clone(), &hash, &job, Extraction::default())
            .await
            .unwrap();
        assert!(sink.already_extracted(&source, &hash, &job).await.unwrap());
        assert!(
            !sink
                .already_extracted(&source, "different", &job)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn entity_row_stream_skips_internal_rows_and_resumes() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        for id in 1..=5u128 {
            let mut entry = entry(id, &format!("message {id}"));
            entry.tenant_id = ctx.tenant_id;
            entry.session_id = session_id;
            entry.entity_type = if id == 2 {
                "extraction_state".into()
            } else if id == 4 {
                knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE.into()
            } else {
                "message".into()
            };
            storage.entity_put(&ctx, &entry).await.unwrap();
        }

        let mut stream = EntityRowStream::new(Arc::clone(&storage), ctx.clone(), session_id, 2)
            .await
            .unwrap();
        let mut first_pass = Vec::new();
        while let Some(row) = stream.next_row().await.unwrap() {
            first_pass.push(row.entity_id);
        }
        assert_eq!(
            first_pass,
            vec![Uuid::from_u128(1), Uuid::from_u128(3), Uuid::from_u128(5)]
        );
        let cursor = stream.cursor().unwrap();
        assert_eq!(cursor, 3u64.to_le_bytes().to_vec());

        let mut resumed = EntityRowStream::new(storage, ctx, session_id, 2)
            .await
            .unwrap();
        resumed.seek(cursor).await.unwrap();
        assert!(resumed.next_row().await.unwrap().is_none());
    }

    /// The row stream reads every state, so it skips retracted rows itself
    /// (the listing it replaced hid them); and a seek after reading restarts
    /// the walk from the head of the partition.
    #[tokio::test]
    async fn the_row_stream_skips_retracted_rows_and_reseeks_from_the_head() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        for id in 1..=3u128 {
            let mut entry = entry(id, &format!("message {id}"));
            entry.tenant_id = ctx.tenant_id;
            entry.session_id = session_id;
            entry.entity_type = "message".into();
            storage.entity_put(&ctx, &entry).await.unwrap();
        }
        storage
            .entity_update_state(
                &ctx,
                session_id,
                Uuid::from_u128(2),
                MemoryState::Unavailable,
            )
            .await
            .unwrap();

        let mut stream = EntityRowStream::new(Arc::clone(&storage), ctx, session_id, 1)
            .await
            .unwrap();
        let mut seen = Vec::new();
        while let Some(row) = stream.next_row().await.unwrap() {
            seen.push(row.entity_id);
        }
        assert_eq!(seen, vec![Uuid::from_u128(1), Uuid::from_u128(3)]);

        stream.seek(1u64.to_le_bytes().to_vec()).await.unwrap();
        let next = stream.next_row().await.unwrap().map(|row| row.entity_id);
        assert_eq!(next, Some(Uuid::from_u128(3)));
    }

    /// A session read that fails mid-walk is an error, never the end of the
    /// session: a short walk would checkpoint the extraction as complete.
    #[tokio::test]
    async fn a_row_stream_read_failure_is_an_error() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let mut row = entry(1, "message 1");
        row.tenant_id = ctx.tenant_id;
        row.session_id = session_id;
        row.entity_type = "message".into();
        storage.entity_put(&ctx, &row).await.unwrap();
        storage
            .failing_session_lists
            .store(1, std::sync::atomic::Ordering::SeqCst);

        let mut stream = EntityRowStream::new(Arc::clone(&storage), ctx, session_id, 1)
            .await
            .unwrap();
        let error = stream
            .next_row()
            .await
            .expect_err("a refused session read ended the walk quietly");
        assert!(
            format!("{error:#}").contains("streaming session"),
            "{error:#}"
        );
    }

    #[tokio::test]
    async fn extraction_writes_once_and_skips_an_unchanged_rerun() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        let mut source = entry(10, "Alice likes coffee.");
        source.tenant_id = ctx.tenant_id;
        source.session_id = session_id;
        source.entity_type = "message".into();
        storage.entity_put(&ctx, &source).await.unwrap();
        let extractor = FakeExtractor { fail_on: None };
        let ontology = production_job().ontology;

        let first = run_dream_extraction_slice(
            Arc::clone(&storage),
            ctx.clone(),
            session_id,
            &extractor,
            &ontology,
            ExtractionSlice {
                max_items: 5000,
                extractor_version: "extractor-v1",
                fresh: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(first.processed, 1);
        let extracted = storage
            .entity_list_all(&ctx)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.entity_type == "topic")
            .count();
        assert_eq!(extracted, 1);

        let second = run_dream_extraction_slice(
            Arc::clone(&storage),
            ctx,
            session_id,
            &extractor,
            &ontology,
            ExtractionSlice {
                max_items: 5000,
                extractor_version: "extractor-v1",
                fresh: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(second.processed, 0);
        assert!(second.resumed);
    }

    #[tokio::test]
    async fn a_fresh_walk_reaches_rows_added_after_the_last_one() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        for id in 0..10u128 {
            let mut source = entry(id, &format!("message {id}"));
            source.tenant_id = ctx.tenant_id;
            source.session_id = session_id;
            source.entity_type = "message".into();
            storage.entity_put(&ctx, &source).await.unwrap();
        }
        let extractor = FakeExtractor { fail_on: None };
        let ontology = production_job().ontology;
        let first = run_dream_extraction_slice(
            Arc::clone(&storage),
            ctx.clone(),
            session_id,
            &extractor,
            &ontology,
            ExtractionSlice {
                max_items: 5000,
                extractor_version: "extractor-v1",
                fresh: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(first.processed, 10);

        for id in 10..20u128 {
            let mut source = entry(id, &format!("message {id}"));
            source.tenant_id = ctx.tenant_id;
            source.session_id = session_id;
            source.entity_type = "message".into();
            storage.entity_put(&ctx, &source).await.unwrap();
        }
        let second = run_dream_extraction_slice(
            Arc::clone(&storage),
            ctx.clone(),
            session_id,
            &extractor,
            &ontology,
            ExtractionSlice {
                max_items: 5000,
                extractor_version: "extractor-v1",
                fresh: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(second.processed, 10);
        assert_eq!(second.skipped, 10);
        let state_count = storage
            .entity_list_all(&ctx)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.entity_type == "extraction_state")
            .count();
        assert_eq!(state_count, 20);
    }

    #[tokio::test]
    async fn large_session_processes_every_source_row() {
        use crate::storage::mock::MockStorage;

        let storage = Arc::new(MockStorage::new());
        let ctx = test_ctx();
        let session_id = Uuid::new_v4();
        for id in 0..450u128 {
            let mut source = entry(id, &format!("message {id}"));
            source.tenant_id = ctx.tenant_id;
            source.session_id = session_id;
            source.entity_type = "message".into();
            storage.entity_put(&ctx, &source).await.unwrap();
        }
        let extractor = FakeExtractor { fail_on: None };
        let ontology = production_job().ontology;
        let report = run_dream_extraction_slice(
            Arc::clone(&storage),
            ctx.clone(),
            session_id,
            &extractor,
            &ontology,
            ExtractionSlice {
                max_items: 5000,
                extractor_version: "extractor-v1",
                fresh: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.processed, 450);
        let state_count = storage
            .entity_list_all(&ctx)
            .await
            .unwrap()
            .into_iter()
            .filter(|entry| entry.entity_type == "extraction_state")
            .count();
        assert_eq!(state_count, 450);
    }

    #[test]
    fn temporal_proposals_become_scoped_lifecycle_assertions() {
        let extraction = Extraction {
            temporal: vec![TemporalFact {
                subject: "alice".into(),
                predicate: "likes".into(),
                object: "coffee".into(),
                created_at: "2026-08-30T09:00:00Z".into(),
                valid_at: Some("2026-08-30T09:00:00Z".into()),
                invalid_at: Some("2027-02-02T09:00:00Z".into()),
                expired_at: None,
                qualifier: Some("with_cream".into()),
                polarity: Polarity::Negated,
                source_ids: vec!["m1".into()],
                confidence: Some(0.8),
            }],
            ..Default::default()
        };
        let assertions = extraction.into_assertions();
        assert_eq!(assertions.len(), 1);
        assert_eq!(assertions[0].qualifier.as_deref(), Some("with_cream"));
        assert_eq!(assertions[0].polarity, Polarity::Negated);
        assert_eq!(assertions[0].source_ids, vec!["m1".to_string()]);
        assert!(
            assertions[0]
                .valid_at_instant("2026-09-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap())
        );
    }
}

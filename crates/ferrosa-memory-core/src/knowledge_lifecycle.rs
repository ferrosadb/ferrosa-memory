//! Source-grounded knowledge lifecycle: dedupe, scoped negation, temporal
//! supersession, and explicit uncertainty.
//!
//! The lifecycle is deliberately separate from the LLM. Extraction proposes
//! [`FactAssertion`] values; this module decides whether two assertions are
//! duplicates, compatible, temporally ordered, or genuinely contradictory.
//! It never generates a fact. Assertions are persisted as ordinary
//! `fact_assertion` entities so the existing ingest, retrieval, feedback, and
//! forgetting paths remain the only memory system.

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::storage::Storage;
use crate::types::{EntityEntry, MemoryState, TenantContext};

pub const FACT_ASSERTION_ENTITY_TYPE: &str = "fact_assertion";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    #[default]
    Affirmed,
    Negated,
}

impl Polarity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Affirmed => "affirmed",
            Self::Negated => "negated",
        }
    }
}

fn default_confidence() -> f64 {
    1.0
}

fn normalize(value: &str) -> String {
    value.trim().to_lowercase()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AssertionKey {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub qualifier: Option<String>,
    pub polarity: Polarity,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScopeKey {
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub qualifier: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TopicKey {
    pub subject: String,
    pub predicate: String,
    pub object: String,
}

/// A single source-grounded assertion. `valid_at` is when the assertion became
/// true in the world; `invalid_at` is when it stopped being true;
/// `expired_at` is when the system learned it was no longer current.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FactAssertion {
    pub assertion_id: Uuid,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    #[serde(default)]
    pub qualifier: Option<String>,
    #[serde(default)]
    pub polarity: Polarity,
    pub created_at: Timestamp,
    pub valid_at: Timestamp,
    #[serde(default)]
    pub invalid_at: Option<Timestamp>,
    #[serde(default)]
    pub expired_at: Option<Timestamp>,
    #[serde(default)]
    pub source_ids: Vec<String>,
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    #[serde(default)]
    pub uncertainty_set_id: Option<Uuid>,
}

impl FactAssertion {
    pub fn key(&self) -> AssertionKey {
        AssertionKey {
            subject: normalize(&self.subject),
            predicate: normalize(&self.predicate),
            object: normalize(&self.object),
            qualifier: self.qualifier.as_deref().map(normalize),
            polarity: self.polarity,
        }
    }

    pub fn scope_key(&self) -> ScopeKey {
        ScopeKey {
            subject: normalize(&self.subject),
            predicate: normalize(&self.predicate),
            object: normalize(&self.object),
            qualifier: self.qualifier.as_deref().map(normalize),
        }
    }

    pub fn topic_key(&self) -> TopicKey {
        TopicKey {
            subject: normalize(&self.subject),
            predicate: normalize(&self.predicate),
            object: normalize(&self.object),
        }
    }

    /// Whether this assertion is valid at a world-time instant.
    #[cfg(test)]
    pub(crate) fn valid_at_instant(&self, at: Timestamp) -> bool {
        self.valid_at <= at && self.invalid_at.is_none_or(|end| at < end)
    }

    pub fn search_text(&self) -> String {
        let mut text = format!(
            "{} {} {} {}",
            self.polarity.as_str(),
            self.subject,
            self.predicate,
            self.object
        );
        if let Some(qualifier) = &self.qualifier {
            text.push_str(" [");
            text.push_str(qualifier);
            text.push(']');
        }
        text
    }

    pub fn to_entity_entry(&self, tenant_id: Uuid, session_id: Uuid) -> EntityEntry {
        EntityEntry {
            tenant_id,
            entity_id: self.assertion_id,
            session_id,
            entity_name: self.search_text(),
            entity_type: FACT_ASSERTION_ENTITY_TYPE.to_string(),
            context_snippet: self.search_text(),
            entity_embedding: None,
            confidence: self.confidence,
            state: MemoryState::Active,
            created_at: self.created_at,
            properties: serde_json::json!(self),
            content_hash: Some(format!(
                "assertion:{}:{}:{}:{}:{}",
                normalize(&self.subject),
                normalize(&self.predicate),
                normalize(&self.object),
                self.qualifier.as_deref().map(normalize).unwrap_or_default(),
                self.polarity.as_str()
            )),
            updated_at: Some(Timestamp::now()),
            ..Default::default()
        }
    }

    pub fn from_entity_entry(entry: &EntityEntry) -> Result<Option<Self>> {
        if entry.entity_type != FACT_ASSERTION_ENTITY_TYPE {
            return Ok(None);
        }
        if entry.properties.get("subject").is_some() {
            return serde_json::from_value(entry.properties.clone())
                .map(Some)
                .context("invalid fact_assertion properties");
        }
        serde_json::from_str(&entry.context_snippet)
            .map(Some)
            .context("invalid fact_assertion context")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssertionRelation {
    Duplicate,
    Compatible,
    ScopedNegation,
    TemporalSupersession,
    UnresolvedConflict,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UncertaintySet {
    pub set_id: Uuid,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub qualifier: Option<String>,
    pub assertion_ids: Vec<Uuid>,
    pub created_at: Timestamp,
}

impl UncertaintySet {
    fn scope_key(&self) -> ScopeKey {
        ScopeKey {
            subject: normalize(&self.subject),
            predicate: normalize(&self.predicate),
            object: normalize(&self.object),
            qualifier: self.qualifier.as_deref().map(normalize),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub relation: AssertionRelation,
    pub assertion_id: Uuid,
    pub uncertainty_set_id: Option<Uuid>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleReport {
    pub assertions_seen: usize,
    pub deduplicated: usize,
    pub superseded: usize,
    pub conflicts: usize,
    pub uncertainty_sets: usize,
    pub written: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnowledgeLifecycle {
    assertions: Vec<FactAssertion>,
    uncertainty_sets: Vec<UncertaintySet>,
}

impl KnowledgeLifecycle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn assertions(&self) -> &[FactAssertion] {
        &self.assertions
    }

    pub fn uncertainty_sets(&self) -> &[UncertaintySet] {
        &self.uncertainty_sets
    }

    fn uncertainty_set_id_for(scope: &ScopeKey) -> Uuid {
        let key = format!(
            "{}\u{1f}{}\u{1f}{}\u{1f}{}",
            scope.subject,
            scope.predicate,
            scope.object,
            scope.qualifier.clone().unwrap_or_default()
        );
        Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())
    }

    /// Merge one source-grounded assertion into the lifecycle.
    ///
    /// Duplicate identity ignores observation time and source ids: repeating
    /// the same scoped assertion unions provenance instead of creating a new
    /// row. Opposite polarity at the same scope and same `valid_at` is an
    /// unresolved conflict. Different `valid_at` values are a state transition,
    /// so the later assertion invalidates the earlier one and history remains
    /// queryable.
    pub fn upsert(
        &mut self,
        mut assertion: FactAssertion,
        observed_at: Timestamp,
    ) -> Result<UpsertOutcome> {
        if let Some(invalid_at) = assertion.invalid_at {
            anyhow::ensure!(
                assertion.valid_at <= invalid_at,
                "valid_at must be <= invalid_at"
            );
        }

        let key = assertion.key();
        if let Some(existing) = self.assertions.iter_mut().find(|item| item.key() == key) {
            for source in assertion.source_ids {
                if !existing.source_ids.contains(&source) {
                    existing.source_ids.push(source);
                }
            }
            existing.confidence = existing.confidence.max(assertion.confidence);
            existing.created_at = existing.created_at.min(assertion.created_at);
            existing.valid_at = existing.valid_at.min(assertion.valid_at);
            existing.invalid_at = match (existing.invalid_at, assertion.invalid_at) {
                (Some(left), Some(right)) => Some(left.max(right)),
                _ => None,
            };
            return Ok(UpsertOutcome {
                relation: AssertionRelation::Duplicate,
                assertion_id: existing.assertion_id,
                uncertainty_set_id: existing.uncertainty_set_id,
            });
        }

        let scope = assertion.scope_key();
        let topic = assertion.topic_key();
        let scoped_negation = self.assertions.iter().any(|existing| {
            existing.topic_key() == topic
                && existing.scope_key() != scope
                && existing.polarity != assertion.polarity
        });

        let conflict_indices: Vec<usize> = self
            .assertions
            .iter()
            .enumerate()
            .filter(|(_, existing)| {
                existing.scope_key() == scope
                    && existing.polarity != assertion.polarity
                    && existing.valid_at == assertion.valid_at
            })
            .map(|(index, _)| index)
            .collect();

        if !conflict_indices.is_empty() {
            let set_id = Self::uncertainty_set_id_for(&scope);
            let set_index = self
                .uncertainty_sets
                .iter()
                .position(|set| set.scope_key() == scope);
            let set_index = match set_index {
                Some(index) => index,
                None => {
                    self.uncertainty_sets.push(UncertaintySet {
                        set_id,
                        subject: assertion.subject.clone(),
                        predicate: assertion.predicate.clone(),
                        object: assertion.object.clone(),
                        qualifier: assertion.qualifier.clone(),
                        assertion_ids: Vec::new(),
                        created_at: observed_at,
                    });
                    self.uncertainty_sets.len() - 1
                }
            };
            assertion.uncertainty_set_id = Some(set_id);
            for index in conflict_indices {
                self.assertions[index].uncertainty_set_id = Some(set_id);
                let id = self.assertions[index].assertion_id;
                if !self.uncertainty_sets[set_index].assertion_ids.contains(&id) {
                    self.uncertainty_sets[set_index].assertion_ids.push(id);
                }
            }
            if !self.uncertainty_sets[set_index]
                .assertion_ids
                .contains(&assertion.assertion_id)
            {
                self.uncertainty_sets[set_index]
                    .assertion_ids
                    .push(assertion.assertion_id);
            }
            self.assertions.push(assertion);
            return Ok(UpsertOutcome {
                relation: AssertionRelation::UnresolvedConflict,
                assertion_id: self
                    .assertions
                    .last()
                    .map(|item| item.assertion_id)
                    .unwrap_or_default(),
                uncertainty_set_id: Some(set_id),
            });
        }

        let mut superseded = false;
        for existing in &mut self.assertions {
            if existing.scope_key() != scope || existing.polarity == assertion.polarity {
                continue;
            }
            superseded = true;
            if assertion.valid_at > existing.valid_at {
                let end = assertion.valid_at;
                existing.invalid_at = Some(match existing.invalid_at {
                    Some(current) => current.min(end),
                    None => end,
                });
                existing.expired_at = Some(observed_at);
            } else {
                let end = existing.valid_at;
                assertion.invalid_at = Some(match assertion.invalid_at {
                    Some(current) => current.min(end),
                    None => end,
                });
                assertion.expired_at = Some(observed_at);
            }
        }

        let relation = if superseded {
            AssertionRelation::TemporalSupersession
        } else if scoped_negation {
            AssertionRelation::ScopedNegation
        } else {
            AssertionRelation::Compatible
        };
        let assertion_id = assertion.assertion_id;
        self.assertions.push(assertion);
        Ok(UpsertOutcome {
            relation,
            assertion_id,
            uncertainty_set_id: None,
        })
    }
}

/// Persist lifecycle assertions through the normal entity store, making them
/// available to the same FTS/vector/graph retrieval as any other memory.
pub async fn persist_assertions(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    assertions: &[FactAssertion],
) -> Result<usize> {
    for assertion in assertions {
        let entry = assertion.to_entity_entry(ctx.tenant_id, session_id);
        storage.entity_put(ctx, &entry).await?;
        crate::dream_pipeline::journal::recorded(ctx, &entry).await?;
    }
    Ok(assertions.len())
}

/// Reconcile `fact_assertion` entities in a session through the lifecycle.
/// Duplicate rows are removed after their provenance is merged; superseded and
/// conflicting assertions remain queryable as history/uncertainty.
pub async fn reconcile_entities_at(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    observed_at: Timestamp,
) -> Result<LifecycleReport> {
    // Streamed: only the assertions are held, never the session's other
    // rows. It used to list the whole session, which also refused a session
    // past the listing's row cap.
    let mut parsed: Vec<(Uuid, FactAssertion)> = Vec::new();
    let mut undecodable: Option<anyhow::Error> = None;
    crate::dream_pipeline::for_each_session_row(storage, ctx, session_id, |entry| {
        if undecodable.is_some() || !entry.state.is_retrievable() {
            return;
        }
        match FactAssertion::from_entity_entry(&entry) {
            Ok(Some(assertion)) => parsed.push((entry.entity_id, assertion)),
            Ok(None) => {}
            Err(error) => {
                undecodable = Some(error.context(format!("assertion row {}", entry.entity_id)));
            }
        }
    })
    .await?;
    if let Some(error) = undecodable {
        return Err(error);
    }
    parsed.sort_by_key(|(_, assertion)| (assertion.valid_at, assertion.created_at));

    let mut lifecycle = KnowledgeLifecycle::new();
    let mut report = LifecycleReport {
        assertions_seen: parsed.len(),
        ..Default::default()
    };
    let mut duplicate_entity_ids = Vec::new();
    for (entity_id, assertion) in parsed {
        let outcome = lifecycle.upsert(assertion, observed_at)?;
        match outcome.relation {
            AssertionRelation::Duplicate => {
                report.deduplicated += 1;
                if outcome.assertion_id != entity_id {
                    duplicate_entity_ids.push(entity_id);
                }
            }
            AssertionRelation::TemporalSupersession => report.superseded += 1,
            AssertionRelation::UnresolvedConflict => report.conflicts += 1,
            _ => {}
        }
    }

    report.written = persist_assertions(storage, ctx, session_id, lifecycle.assertions()).await?;
    for entity_id in duplicate_entity_ids {
        storage.entity_delete(ctx, session_id, entity_id).await?;
    }
    report.uncertainty_sets = lifecycle.uncertainty_sets().len();
    Ok(report)
}

pub async fn reconcile_entities(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
) -> Result<LifecycleReport> {
    reconcile_entities_at(storage, ctx, session_id, Timestamp::now()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: u32) -> Timestamp {
        jiff::civil::date(2026, 2, day as i8)
            .at(12, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .unwrap()
            .timestamp()
    }

    fn assertion(
        subject: &str,
        predicate: &str,
        object: &str,
        qualifier: Option<&str>,
        polarity: Polarity,
        valid_at: Timestamp,
        source: &str,
    ) -> FactAssertion {
        FactAssertion {
            assertion_id: Uuid::new_v4(),
            subject: subject.into(),
            predicate: predicate.into(),
            object: object.into(),
            qualifier: qualifier.map(str::to_string),
            polarity,
            created_at: valid_at,
            valid_at,
            invalid_at: None,
            expired_at: None,
            source_ids: vec![source.into()],
            confidence: 0.9,
            uncertainty_set_id: None,
        }
    }

    /// Every "alice likes coffee" assertion with this qualifier, oldest first.
    fn coffee<'a>(
        lifecycle: &'a KnowledgeLifecycle,
        qualifier: Option<&str>,
    ) -> Vec<&'a FactAssertion> {
        let mut rows: Vec<_> = lifecycle
            .assertions()
            .iter()
            .filter(|fact| fact.subject == "alice" && fact.qualifier.as_deref() == qualifier)
            .collect();
        rows.sort_by_key(|fact| (fact.valid_at, fact.created_at));
        rows
    }

    fn valid_at(rows: Vec<&FactAssertion>, at: Timestamp) -> usize {
        rows.iter().filter(|fact| fact.valid_at_instant(at)).count()
    }

    #[test]
    fn scoped_negation_is_compatible_not_uncertainty() {
        let mut lifecycle = KnowledgeLifecycle::new();
        lifecycle
            .upsert(
                assertion(
                    "alice",
                    "likes",
                    "coffee",
                    None,
                    Polarity::Affirmed,
                    at(1),
                    "m1",
                ),
                at(1),
            )
            .unwrap();
        let outcome = lifecycle
            .upsert(
                assertion(
                    "alice",
                    "likes",
                    "coffee",
                    Some("with_cream"),
                    Polarity::Negated,
                    at(1),
                    "m2",
                ),
                at(1),
            )
            .unwrap();

        assert_eq!(outcome.relation, AssertionRelation::ScopedNegation);
        assert!(lifecycle.uncertainty_sets().is_empty());
        assert_eq!(lifecycle.assertions().len(), 2);
        assert_eq!(valid_at(coffee(&lifecycle, None), at(2)), 1);
        assert_eq!(valid_at(coffee(&lifecycle, Some("with_cream")), at(2)), 1);
    }

    #[test]
    fn temporal_change_preserves_history_and_supersedes_current() {
        let mut lifecycle = KnowledgeLifecycle::new();
        let positive = assertion(
            "alice",
            "likes",
            "coffee",
            None,
            Polarity::Affirmed,
            at(1),
            "aug-30",
        );
        let positive_id = positive.assertion_id;
        lifecycle.upsert(positive, at(1)).unwrap();
        let outcome = lifecycle
            .upsert(
                assertion(
                    "alice",
                    "likes",
                    "coffee",
                    None,
                    Polarity::Negated,
                    at(2),
                    "feb-02",
                ),
                at(2),
            )
            .unwrap();

        assert_eq!(outcome.relation, AssertionRelation::TemporalSupersession);
        let history = coffee(&lifecycle, None);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].assertion_id, positive_id);
        assert_eq!(history[0].invalid_at, Some(at(2)));
        assert_eq!(history[0].expired_at, Some(at(2)));
        assert!(history[0].valid_at_instant(at(1)));
        assert!(!history[0].valid_at_instant(at(2)));
        assert_eq!(valid_at(coffee(&lifecycle, None), at(2)), 1);
    }

    #[test]
    fn same_time_opposite_claims_remain_an_uncertainty_set() {
        let mut lifecycle = KnowledgeLifecycle::new();
        lifecycle
            .upsert(
                assertion(
                    "alice",
                    "likes",
                    "coffee",
                    None,
                    Polarity::Affirmed,
                    at(1),
                    "m1",
                ),
                at(1),
            )
            .unwrap();
        let outcome = lifecycle
            .upsert(
                assertion(
                    "alice",
                    "likes",
                    "coffee",
                    None,
                    Polarity::Negated,
                    at(1),
                    "m2",
                ),
                at(1),
            )
            .unwrap();

        assert_eq!(outcome.relation, AssertionRelation::UnresolvedConflict);
        assert_eq!(lifecycle.uncertainty_sets().len(), 1);
        let current = coffee(&lifecycle, None);
        assert_eq!(valid_at(current.clone(), at(1)), 2);
        assert!(
            current
                .iter()
                .all(|assertion| assertion.uncertainty_set_id.is_some())
        );
    }

    #[test]
    fn duplicate_assertions_merge_provenance_without_growing() {
        let mut lifecycle = KnowledgeLifecycle::new();
        let first = assertion(
            "alice",
            "likes",
            "coffee",
            None,
            Polarity::Affirmed,
            at(1),
            "m1",
        );
        let first_id = first.assertion_id;
        lifecycle.upsert(first, at(1)).unwrap();
        let outcome = lifecycle
            .upsert(
                assertion(
                    "Alice",
                    "likes",
                    "coffee",
                    None,
                    Polarity::Affirmed,
                    at(1),
                    "m2",
                ),
                at(2),
            )
            .unwrap();

        assert_eq!(outcome.relation, AssertionRelation::Duplicate);
        assert_eq!(outcome.assertion_id, first_id);
        assert_eq!(lifecycle.assertions().len(), 1);
        assert_eq!(
            lifecycle.assertions()[0].source_ids,
            vec!["m1".to_string(), "m2".to_string()]
        );
    }

    #[test]
    fn invalid_interval_is_rejected() {
        let mut lifecycle = KnowledgeLifecycle::new();
        let mut bad = assertion(
            "alice",
            "likes",
            "coffee",
            None,
            Polarity::Affirmed,
            at(2),
            "m1",
        );
        bad.invalid_at = Some(at(1));
        assert!(lifecycle.upsert(bad, at(2)).is_err());
    }

    #[tokio::test]
    async fn reconcile_persists_deduped_assertions_as_entities() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        let mut first = assertion(
            "alice",
            "likes",
            "coffee",
            None,
            Polarity::Affirmed,
            at(1),
            "m1",
        );
        first.assertion_id = Uuid::from_u128(1);
        let duplicate = FactAssertion {
            assertion_id: Uuid::from_u128(2),
            source_ids: vec!["m2".into()],
            ..first.clone()
        };
        for assertion in [first, duplicate] {
            store
                .entity_put(&ctx, &assertion.to_entity_entry(ctx.tenant_id, session_id))
                .await
                .unwrap();
        }

        let report = reconcile_entities_at(&store, &ctx, session_id, at(2))
            .await
            .unwrap();
        assert_eq!(report.deduplicated, 1);
        let entities = store.entity_list_session(&ctx, session_id).await.unwrap();
        assert_eq!(entities.len(), 1);
        let loaded = FactAssertion::from_entity_entry(&entities[0])
            .unwrap()
            .unwrap();
        assert_eq!(loaded.source_ids, vec!["m1".to_string(), "m2".to_string()]);
    }

    #[tokio::test]
    async fn assertions_are_retrievable_through_existing_hybrid_search() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        let fact = assertion(
            "alice",
            "likes",
            "coffee",
            None,
            Polarity::Affirmed,
            at(1),
            "m1",
        );
        let assertion_id = fact.assertion_id;
        persist_assertions(&store, &ctx, session_id, &[fact])
            .await
            .unwrap();

        let results = crate::hybrid_search::hybrid_search(
            &store,
            &ctx,
            session_id,
            "coffee",
            None,
            10,
            None,
            None,
            None,
            &crate::hybrid_search::FusionConfig::default(),
            None,
        )
        .await
        .unwrap();

        assert!(results.iter().any(|result| result.id == assertion_id));
    }
}

//! Smart ingestion with prediction error gating.
//!
//! Inspired by vestige's prediction_error module and neuroscience research
//! (Sinclair & Bhavnani 2020, Lee et al. 2017). When new content arrives,
//! compare against existing memories to decide: CREATE new, UPDATE existing,
//! SUPERSEDE outdated, or SKIP what is already stored.
//!
//! The same name and type mean the same thing, so it is updated. Under another
//! name nothing is overwritten. Only another spelling of the same name, such as
//! "Retry Policy" for "retry-policy", can supersede an entry (its own row
//! stays); texts that read alike say nothing about whether two names mean one
//! thing. Any other entry that reads alike is kept beside the new one and named
//! in the answer, and only a text that is already stored is skipped. A forgotten
//! entry counts as not there: its name is free, and it stays forgotten.
//!
//! A text that comes without a name gets one guessed from its words. The guess
//! says what the text mentions, not that it is a new version of the entry of
//! that name, so such a text never replaces anything: it is stored under a name
//! that is free, or skipped when an entry of a guessed name already holds it.
//!
//! What is reported is what was written: every outcome but `Skipped` follows a
//! write, and `Skipped` says that nothing was written.

use anyhow::Context;
use uuid::Uuid;

use crate::storage::Storage;
use crate::types::TenantContext;

/// Decision made by the prediction error gate.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "action")]
pub enum IngestDecision {
    /// Stored as a new entry. `similar` is another entry that may be about the
    /// same thing; it was left as it was.
    Created {
        entity_id: Uuid,
        #[serde(skip_serializing_if = "Option::is_none")]
        similar: Option<SimilarEntry>,
    },
    /// An entry with this exact name and type exists — its text was replaced.
    Updated { entity_id: Uuid, similarity: f64 },
    /// Stored as a new entry that replaces one with a similar text and another
    /// spelling of the same name. The old entry's row stays; the links in its
    /// session are removed.
    Superseded {
        new_entity_id: Uuid,
        old_entity_id: Uuid,
        similarity: f64,
    },
    /// An entry under a variant of this name already holds this text —
    /// nothing was written.
    Skipped {
        existing_entity_id: Uuid,
        similarity: f64,
        reason: String,
    },
}

/// An existing entry that an ingest was compared with and left untouched.
#[derive(Debug, serde::Serialize)]
pub struct SimilarEntry {
    pub entity_id: Uuid,
    pub entity_name: String,
    pub entity_type: String,
    pub similarity: f64,
}

/// Thresholds for prediction error gating.
pub struct IngestConfig {
    /// Below this similarity, create new memory (content is novel).
    pub create_threshold: f64,
    /// Above this similarity, skip if the text is in fact the same.
    pub skip_threshold: f64,
    /// From create up to this similarity, supersede another spelling of the
    /// name. Above it, a correction and a second thing described in the same
    /// words look alike: keep both.
    pub update_threshold: f64,
    /// Asks whether an equal name also means the same fact. `None`, or a
    /// `Models` without a decision server, keeps the exact-name verdict.
    pub models: Option<std::sync::Arc<crate::models::Models>>,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            create_threshold: 0.3,
            skip_threshold: 0.9,
            update_threshold: 0.6,
            models: None,
        }
    }
}

/// How many of the nearest entries by meaning an ingest looks at. The index is
/// approximate: asked for three, it can leave out the nearest one, and the entry
/// of the same name with it.
const NEAREST: usize = 20;

/// NER configuration for LLM-based entity extraction.
pub struct NerConfig {
    pub http: reqwest::Client,
    pub ollama_base_url: String,
    pub model: String,
}

/// Three-tier entity name resolution.
/// Tier 1: explicit name -> Tier 2: LLM extraction -> Tier 3: heuristic
async fn resolve_entity_name(
    explicit_name: Option<&str>,
    content: &str,
    caller_type: &str,
    ner_config: Option<&NerConfig>,
) -> (String, String) {
    // Tier 1: explicit name provided
    if let Some(name) = explicit_name
        && !name.trim().is_empty()
    {
        return (name.trim().to_string(), caller_type.to_string());
    }

    // Tier 2+3: LLM extraction with heuristic fallback
    if let Some(ner) = ner_config {
        return crate::ner::extract_entity_from_content(
            &ner.http,
            &ner.ollama_base_url,
            &ner.model,
            content,
            caller_type,
        )
        .await;
    }

    // No NER config — heuristic only
    crate::ner::heuristic_extract_entity(content)
}

/// The decision server's answer, or `None` when it was not asked or failed.
async fn is_same_fact(
    config: &IngestConfig,
    existing: &crate::types::EntityEntry,
    content: &str,
) -> Option<bool> {
    let client = config.models.as_ref()?.decision.as_ref()?;
    let entity_id = existing.entity_id;
    match crate::same_fact::same_fact(client, &existing.context_snippet, content).await {
        Ok(same) => Some(same),
        Err(error) => {
            // The client warns when an outage starts and ends. This line
            // names the one ingest that kept the exact-name verdict.
            tracing::debug!(%error, %entity_id, "same-fact question failed; updating by name");
            None
        }
    }
}

/// Is this name one of the hook's derived ids, `turn:<sid>:<n>` or
/// `notify:<sid>:<n>`?
///
/// The shape the fmem hook's sink mints (`crates/fmem-cli/src/hook/sink.rs`):
/// a literal prefix, then the session's transcript id, then `:<n>`. The
/// session id itself contains hyphens but never a colon, so the first colon
/// after the prefix ends it and what follows must be `:<digits>` — anything
/// else (`turn:`, `turnx:…`) is an ordinary name and keeps the full dedup.
fn is_derived_hook_name(name: &str) -> bool {
    for prefix in ["turn:", "notify:"] {
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        // rest is "<session-id>:<n>"; the session id has no colon.
        let Some((session, tail)) = rest.split_once(':') else {
            continue;
        };
        if session.is_empty() || tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        return true;
    }
    false
}

/// Smart ingest: decide whether to create, update, supersede, or skip.
///
/// Uses entity search to find similar existing memories, then applies
/// prediction error gating based on similarity thresholds.
#[allow(clippy::too_many_arguments)] // source_fold_id is per-call provenance, not config
pub async fn smart_ingest(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    content: &str,
    entity_type: &str,
    embedding: Option<&[f32]>,
    source_fold_id: Option<Uuid>,
    config: &IngestConfig,
    entity_name: Option<&str>,
    ner_config: Option<&NerConfig>,
) -> anyhow::Result<IngestDecision> {
    // Resolve entity name once for all code paths
    let is_named = entity_name.is_some_and(|name| !name.trim().is_empty());
    let (mut resolved_name, resolved_type) =
        resolve_entity_name(entity_name, content, entity_type, ner_config).await;

    // Issue #148: derive the scope from the type and resolve the physical
    // storage partition ONCE. A global-scope entity must live under the tenant
    // global-sentinel partition (not the caller's session) so a later session
    // can read it — setting the `scope` label alone leaves the row session-keyed
    // and invisible cross-session. Every dedup lookup and write below uses
    // `storage_session`; for session-scoped types it resolves back to the
    // caller's own session, so session-scoped behavior is unchanged.
    let scope = crate::scope::default_scope_for(&resolved_type);
    let (storage_session, ingested_by) =
        crate::scope::resolve_storage_session(session_id, scope, ctx.tenant_id);

    // Always check for an exact-name match first.
    let mut existing = Vec::new();
    if is_named {
        existing.extend(
            find_by_name(
                storage,
                ctx,
                storage_session,
                &resolved_name,
                &resolved_type,
            )
            .await,
        );
    } else {
        let mut free = None;
        for name in guessed_names(resolved_name.clone(), content) {
            match find_by_name(storage, ctx, storage_session, &name, &resolved_type).await {
                Some(entry) if same_words(content, &entry.context_snippet) => {
                    return repeated(storage, ctx, &entry, embedding).await;
                }
                Some(_) => {}
                None => {
                    free = Some(name);
                    break;
                }
            }
        }
        // All of them can be taken, because an entry can be edited afterwards.
        resolved_name = free.unwrap_or_else(|| {
            let unique = Uuid::new_v4().simple().to_string();
            format!("{resolved_name} ({})", &unique[..12])
        });
    }

    // If no exact name match, fall back to semantic/phonetic search. These reads
    // are best-effort duplicate suppression only; availability of memory writes
    // is more important than fuzzy dedup when a quorum read times out.
    if existing.is_empty() {
        existing = if let Some(emb) = embedding {
            match storage
                .entity_search_ann(ctx, storage_session, emb, NEAREST)
                .await
            {
                Ok(matches) => matches,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "smart_ingest: ANN dedup lookup failed; continuing with create path"
                    );
                    Vec::new()
                }
            }
        } else {
            let name_hint = if !resolved_name.is_empty() {
                resolved_name.clone()
            } else {
                content
                    .split_whitespace()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            match storage
                .entity_find_phonetic(ctx, storage_session, &name_hint)
                .await
            {
                Ok(matches) => matches,
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        name_hint = %name_hint,
                        "smart_ingest: fuzzy dedup lookup failed; continuing with create path"
                    );
                    Vec::new()
                }
            }
        };
    }

    let entry = crate::types::EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id: Uuid::new_v4(),
        session_id: storage_session,
        entity_name: resolved_name.clone(),
        entity_type: resolved_type.clone(),
        // Issue #148: store under the resolved partition (global sentinel for
        // global types, caller's session otherwise) and record the caller as
        // ingested_by for global entities so the audit/re-rank signal survives.
        scope,
        ingested_by_session: ingested_by,
        source_fold_id,
        context_snippet: content.to_string(),
        entity_embedding: embedding.map(|e| e.to_vec()),
        confidence: 1.0,
        state: crate::types::MemoryState::default(),
        created_at: jiff::Timestamp::now(),
        ..Default::default()
    };

    let Some(closest) = closest(existing, &resolved_name, &resolved_type) else {
        // No similar memories — create new
        return create(storage, ctx, &entry, None).await;
    };

    // Compare with most similar existing memory.
    // Phonetic matches are lightweight (no context), so fetch full entity for comparison.
    let best_match = if closest.context_snippet.is_empty() {
        // Lightweight match — fetch full entity for similarity comparison
        storage
            .entity_get_by_id(ctx, closest.session_id, closest.entity_id)
            .await?
            .unwrap_or(closest)
    } else {
        closest
    };
    let same_type = best_match.entity_type == resolved_type;

    // An equal name is a candidate. A decision server, when configured, says
    // whether the two texts state the same fact; without one, or when the
    // question fails, the entry is updated whatever the texts say. This handles
    // the case where the same entity is being updated with new info (e.g.,
    // marking a bug as resolved). A guessed name never gets here.
    if is_named && same_type && best_match.entity_name == resolved_name {
        if is_same_fact(config, &best_match, content).await == Some(false) {
            // Another fact under the same name: leave the existing entry alone.
            let similar = SimilarEntry {
                entity_id: best_match.entity_id,
                entity_name: best_match.entity_name.clone(),
                entity_type: best_match.entity_type.clone(),
                similarity: compute_text_similarity(content, &best_match.context_snippet),
            };
            return create(storage, ctx, &entry, Some(similar)).await;
        }
        let updated = crate::types::EntityEntry {
            context_snippet: content.to_string(),
            entity_embedding: embedding.map(|e| e.to_vec()),
            created_at: jiff::Timestamp::now(),
            // Preserve the physical session partition, but retain the caller
            // that most recently refreshed this entity as provenance.
            ingested_by_session: Some(session_id),
            ..best_match.clone()
        };
        storage.entity_put(ctx, &updated).await?;
        tracing::info!(
            entity_id = %best_match.entity_id,
            "smart_ingest: UPDATED (exact name match)"
        );
        return Ok(IngestDecision::Updated {
            entity_id: best_match.entity_id,
            similarity: 1.0,
        });
    }

    // From here on the name or the type differs, so this may be another thing
    // that happens to read alike. Its entry is never overwritten, and the new
    // text is only left out when that entry already holds it.
    let similarity = compute_text_similarity(content, &best_match.context_snippet);

    if same_type
        && similarity > config.skip_threshold
        && same_words(content, &best_match.context_snippet)
        && is_name_variant(&resolved_name, &best_match.entity_name)
    {
        tracing::debug!(
            entity_id = %best_match.entity_id,
            similarity,
            "smart_ingest: SKIPPED (same text)"
        );
        return Ok(skipped(&best_match, similarity));
    }

    if is_named
        && same_type
        && similarity > config.create_threshold
        && similarity <= config.update_threshold
        && same_spelling(&resolved_name, &best_match.entity_name)
    {
        // Moderately similar but different — supersede
        let new_id = replacement_id(storage, ctx, best_match.entity_id, &entry).await?;
        let entry = crate::types::EntityEntry {
            entity_id: new_id,
            ..entry
        };
        supersede(storage, ctx, &best_match, &entry).await?;
        return Ok(IngestDecision::Superseded {
            new_entity_id: new_id,
            old_entity_id: best_match.entity_id,
            similarity,
        });
    }

    // Different, or not to be told from a second thing: keep both, and name the
    // other one where the caller may have meant it.
    let may_be_meant = same_spelling(&resolved_name, &best_match.entity_name)
        || similarity > config.update_threshold
        || (similarity > config.create_threshold
            && is_name_variant(&resolved_name, &best_match.entity_name));
    let similar = may_be_meant.then(|| SimilarEntry {
        entity_id: best_match.entity_id,
        entity_name: best_match.entity_name.clone(),
        entity_type: best_match.entity_type.clone(),
        similarity,
    });
    create(storage, ctx, &entry, similar).await
}

/// The live entry with exactly this name and type: in `session_id` if there is
/// one, else in any session of the tenant.
///
/// Finding duplicates must not keep a memory from being stored, so a lookup that
/// fails is logged and counts as finding none. Across sessions only the exact
/// name counts: two sessions can discuss similarly named but unrelated things.
async fn find_by_name<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    name: &str,
    entity_type: &str,
) -> Option<crate::types::EntityEntry> {
    if name.is_empty() {
        return None;
    }
    let live = |found: anyhow::Result<Option<crate::types::EntityEntry>>, place: &str| match found {
        Ok(entry) => entry.filter(is_live),
        Err(error) => {
            tracing::warn!(%error, entity_name = %name, %entity_type, place,
                "smart_ingest: exact dedup lookup failed; continuing with create path");
            None
        }
    };
    let own = storage
        .entity_find_by_exact_name(ctx, session_id, name, entity_type)
        .await;
    if let Some(entry) = live(own, "session") {
        return Some(entry);
    }
    // No other session can hold a name derived from this one's transcript id, so
    // there is nothing to look for.
    if is_derived_hook_name(name) {
        return None;
    }
    let any = storage
        .entity_find_by_exact_name_any_session(ctx, name, entity_type)
        .await;
    live(any, "tenant")
}

/// The longest opening of a text that is used in its name, in characters.
const OPENING_CHARS: usize = 120;

/// Names for a text that came without one, the plainest first: the guess, the
/// opening words of the text, and those with a digest of the whole text, which
/// only the same text has.
fn guessed_names(guess: String, content: &str) -> [String; 3] {
    let words: Vec<&str> = content.split_whitespace().collect();
    let opening: String = words[..words.len().min(8)]
        .join(" ")
        .chars()
        .take(OPENING_CHARS)
        .collect();
    let digest = Uuid::new_v5(&Uuid::NAMESPACE_OID, words.join(" ").as_bytes());
    let digest = digest.simple().to_string();
    let with_digest = format!("{opening} ({})", &digest[..12]);
    [guess, opening, with_digest]
}

/// The answer to an ingest of a text that `entry` already holds.
fn skipped(entry: &crate::types::EntityEntry, similarity: f64) -> IngestDecision {
    IngestDecision::Skipped {
        existing_entity_id: entry.entity_id,
        similarity,
        reason: format!(
            "{:?} already holds this text; nothing was written",
            entry.entity_name
        ),
    }
}

/// The answer to a text without a name that `entry` already holds. The embedding
/// is written after the text, so an ingest that failed, or ran without a model,
/// can have left an entry that search by meaning does not find. It is added now.
async fn repeated<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    entry: &crate::types::EntityEntry,
    embedding: Option<&[f32]>,
) -> anyhow::Result<IngestDecision> {
    if let Some(embedding) = embedding
        && let Some(stored) = storage
            .entity_get_by_id(ctx, entry.session_id, entry.entity_id)
            .await?
        && stored.entity_embedding.is_none()
        && same_words(&stored.context_snippet, &entry.context_snippet)
    {
        let completed = crate::types::EntityEntry {
            entity_embedding: Some(embedding.to_vec()),
            ..stored
        };
        storage.entity_put(ctx, &completed).await?;
        tracing::info!(entity_id = %entry.entity_id, "smart_ingest: UPDATED (added the embedding)");
        return Ok(IngestDecision::Updated {
            entity_id: entry.entity_id,
            similarity: 1.0,
        });
    }
    Ok(skipped(entry, 1.0))
}

/// Whether an entry a lookup found is there for an ingest. A forgotten one can
/// still be restored, and until then its row must not take a new text: nobody
/// could find it, and it is deleted when its time to restore is over.
fn is_live(entry: &crate::types::EntityEntry) -> bool {
    entry.state.is_retrievable()
}

/// The match to compare an ingest with. Matches come nearest first, but one that
/// shares the name is the likelier one meant than one that only reads alike.
fn closest(
    matches: Vec<crate::types::EntityEntry>,
    name: &str,
    entity_type: &str,
) -> Option<crate::types::EntityEntry> {
    matches.into_iter().min_by_key(|entry| {
        let same_type = entry.entity_type == entity_type;
        if same_type && entry.entity_name == name {
            0
        } else if same_type && same_spelling(&entry.entity_name, name) {
            1
        } else if is_name_variant(&entry.entity_name, name) {
            2
        } else {
            3
        }
    })
}

/// Store `entry` as a new entry.
async fn create<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    entry: &crate::types::EntityEntry,
    similar: Option<SimilarEntry>,
) -> anyhow::Result<IngestDecision> {
    storage.entity_put(ctx, entry).await?;
    tracing::info!(entity_id = %entry.entity_id, ?similar, "smart_ingest: CREATED");
    Ok(IngestDecision::Created {
        entity_id: entry.entity_id,
        similar,
    })
}

/// Whether two texts are the same but for whitespace.
fn same_words(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

/// The parts of a name that tell numbered or lettered things apart, in order:
/// `1` in "Server 1", `v2` in "API v2", `b` in "Plan B".
fn name_markers(name: &str) -> Vec<String> {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().any(|c| c.is_numeric()) || word.chars().count() == 1)
        .map(str::to_lowercase)
        .collect()
}

/// Whether two names can be spellings of one: one contains the other, and any
/// number in them is the same.
fn is_name_variant(a: &str, b: &str) -> bool {
    let contains = |inner: &str, outer: &str| {
        crate::entity::name_match_rank(&inner.to_lowercase(), outer).is_some()
    };
    name_markers(a) == name_markers(b) && (contains(a, b) || contains(b, a))
}

/// Whether two names are one name spelled in two ways: the same words, apart
/// from case and whether spaces, hyphens or underscores divide them.
fn same_spelling(a: &str, b: &str) -> bool {
    let divides = |c: char| c.is_whitespace() || c == '-' || c == '_';
    a.to_lowercase()
        .split(divides)
        .eq(b.to_lowercase().split(divides))
}

/// Namespace of [`replacement_id`].
const REPLACEMENT_NS: Uuid = Uuid::from_u128(0x6c1f_0f5e_84d3_4b6a_9a57_2e0c_d1b8_73f4);

/// How many times one name can replace one entry, and that id be forgotten or
/// come to belong to another entry, before the id stops being derived.
const MAX_REPLACEMENTS: u32 = 8;

/// The id under which `new` replaces the entry `old_id`. Derived rather than
/// random, so an ingest repeated after a partial failure continues the same
/// replacement instead of starting a second one, and two at once are one.
///
/// An id that was forgotten is not used again: what the forget left under it
/// would hide the new entry from search, or delete it with the old one. Nor is
/// one whose row is no longer this entry, because it was renamed, given another
/// type or hidden since: storing `new` there would overwrite it.
async fn replacement_id<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    old_id: Uuid,
    new: &crate::types::EntityEntry,
) -> anyhow::Result<Uuid> {
    let name = &new.entity_name;
    for round in 0..MAX_REPLACEMENTS {
        let mut key = Vec::with_capacity(36 + name.len());
        key.extend_from_slice(ctx.tenant_id.as_bytes());
        key.extend_from_slice(old_id.as_bytes());
        key.extend_from_slice(&round.to_be_bytes());
        key.extend_from_slice(name.as_bytes());
        let id = Uuid::new_v5(&REPLACEMENT_NS, &key);
        if crate::forget::was_forgotten(storage, ctx, id).await? {
            continue;
        }
        let row = storage.entity_get_by_id(ctx, new.session_id, id).await?;
        // A row without a name holds no entry; a link can leave one behind.
        let is_free = row.is_none_or(|row| {
            row.entity_name.is_empty()
                || (is_live(&row) && row.entity_name == *name && row.entity_type == new.entity_type)
        });
        if is_free {
            return Ok(id);
        }
    }
    tracing::warn!(%old_id, "smart_ingest: every derived replacement id is taken or was forgotten; using a random one");
    Ok(Uuid::new_v4())
}

/// Store `new` as the replacement of `old`: the history that links them, then
/// the entry, and only then remove the old entry's links.
///
/// The old entry's own row is never touched. Until the new entry is stored its
/// links are not either, so a failure up to there loses nothing and the same
/// ingest completes the replacement. A failure after it is reported as such; by
/// then the new entry exists, so a repeat updates it.
async fn supersede<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    old: &crate::types::EntityEntry,
    new: &crate::types::EntityEntry,
) -> anyhow::Result<()> {
    crate::temporal::record_replacement(
        storage,
        ctx,
        new.entity_id,
        &new.context_snippet,
        new.session_id,
        old,
    )
    .await
    .context("the replacement's history was not recorded; nothing was replaced")?;
    storage.entity_put(ctx, new).await?;
    let removed_edges =
        delete_typed_edges_referencing_entity(storage, ctx, old.session_id, old.entity_id)
            .await
            .with_context(|| {
                format!(
                    "the new entry {} is stored, but links of the entry it replaces, {}, remain",
                    new.entity_id, old.entity_id
                )
            })?;
    tracing::info!(
        new_id = %new.entity_id,
        old_id = %old.entity_id,
        removed_edges,
        "smart_ingest: SUPERSEDED"
    );
    Ok(())
}

async fn delete_typed_edges_referencing_entity<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<usize> {
    let edges = storage.typed_edge_list_session(ctx, session_id).await?;
    let mut deleted = 0;
    for edge in edges
        .into_iter()
        .filter(|edge| edge.src_id == entity_id || edge.dst_id == entity_id)
    {
        if storage
            .typed_edge_delete(ctx, session_id, edge.src_id, &edge.edge_type, edge.dst_id)
            .await?
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Delete every typed edge that references `entity_id` (as src or dst) across
/// the WHOLE tenant, not just one session. Session-scoped cleanup misses edges
/// whose `session_id` drifted (see `fix_edge_sessions`), which is how deleted
/// entities leave dangling `CO_OCCURS_WITH` edges behind.
///
/// Call this BEFORE deleting the entity: the graph-backed `typed_edge_delete`
/// anchors its Cypher on the endpoint `:Entity` nodes, so it only works while
/// at least the surviving endpoint still exists. Returns edges removed.
pub(crate) async fn delete_typed_edges_referencing_entity_tenant_wide<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<usize> {
    let edges = storage.typed_edge_list_all(ctx).await?;
    let mut deleted = 0;
    for edge in edges
        .into_iter()
        .filter(|edge| edge.src_id == entity_id || edge.dst_id == entity_id)
    {
        if storage
            .typed_edge_delete(
                ctx,
                edge.session_id,
                edge.src_id,
                &edge.edge_type,
                edge.dst_id,
            )
            .await?
        {
            deleted += 1;
        }
    }
    Ok(deleted)
}

/// Extract candidate entities from text using simple heuristics.
/// Returns (name, entity_type) pairs.
///
/// Finds capitalized multi-word phrases (2+ capital-letter words) which are
/// likely named entities (people, places, orgs, technical concepts). Also
/// captures standalone capitalized words that are not common English words.
/// A name ends where its sentence or its place in a list ends, and before a
/// pronoun. Uses [`infer_entity_type`] to classify each candidate.
pub fn extract_entity_candidates(text: &str) -> Vec<(String, String)> {
    let mut candidates = Vec::new();
    let mut name: Vec<&str> = Vec::new();
    let mut words = text.split_whitespace().peekable();
    while let Some(word) = words.next() {
        let capitalized = word.len() > 1 && word.starts_with(char::is_uppercase);
        let plain = bare_word(word);
        let part = capitalized && !is_pronoun(plain) && !(name.is_empty() && is_common_word(plain));
        if part {
            name.push(word);
        }
        if !part || ends_name(word, words.peek().copied()) {
            push_candidate(&mut candidates, &name);
            name.clear();
        }
    }
    push_candidate(&mut candidates, &name);
    candidates.dedup_by(|a, b| a.0 == b.0);
    candidates
}

fn push_candidate(candidates: &mut Vec<(String, String)>, name: &[&str]) {
    let phrase = name.join(" ");
    let clean = phrase.trim_end_matches(|c: char| c.is_ascii_punctuation());
    if clean.len() > 1 {
        candidates.push((clean.to_string(), infer_entity_type(clean).to_string()));
    }
}

/// `word` without the punctuation after it and without a contracted ending:
/// "Yes." is "Yes", "We're" and "It's" are "We" and "It".
fn bare_word(word: &str) -> &str {
    let word = word.trim_end_matches(|c: char| !c.is_alphanumeric());
    let Some(cut) = word.find(['\'', '\u{2019}']) else {
        return word;
    };
    let ending = word[cut..].trim_start_matches(['\'', '\u{2019}']);
    match ending {
        "s" | "m" | "re" | "ve" | "ll" | "d" => &word[..cut],
        "t" => word[..cut].trim_end_matches('n'),
        _ => word,
    }
}

/// Whether no word after `word` belongs to the same name. "Dr. Ada", "J. Smith"
/// and "Acme, Inc." go on; "Lisbon. The" and "Lisbon, Porto" do not.
fn ends_name(word: &str, next: Option<&str>) -> bool {
    const TITLES: [&str; 20] = [
        "Capt", "Col", "Dr", "Fr", "Ft", "Gen", "Gov", "Hon", "Lt", "Maj", "Mr", "Mrs", "Ms", "Mt",
        "Prof", "Rep", "Rev", "Sen", "Sgt", "St",
    ];
    let word = word.trim_end_matches(['"', '\'', ')', ']', '\u{201d}', '\u{2019}']);
    if word.ends_with(',') {
        return !next.is_some_and(|next| {
            let next = next.trim_end_matches(|c: char| !c.is_alphanumeric());
            matches!(next, "Inc" | "Ltd" | "LLC" | "LLP" | "Corp" | "Jr" | "Sr")
        });
    }
    let Some(stem) = word.strip_suffix('.') else {
        return word.ends_with(['!', '?', ';', ':', '\u{2026}']);
    };
    let goes_on = stem.chars().count() == 1 || stem.contains('.') || TITLES.contains(&stem);
    !goes_on || next.is_some_and(|next| is_common_word(bare_word(next)))
}

/// Words that stand for a name and are never part of one.
fn is_pronoun(word: &str) -> bool {
    matches!(
        word,
        "I" | "We"
            | "He"
            | "She"
            | "It"
            | "They"
            | "You"
            | "Me"
            | "Him"
            | "Her"
            | "Them"
            | "My"
            | "Our"
            | "His"
            | "Its"
            | "Their"
            | "Your"
            | "Mine"
            | "Ours"
            | "Yours"
            | "Theirs"
            | "Someone"
            | "Everyone"
            | "Nobody"
            | "Something"
            | "Everything"
            | "Nothing"
    )
}

/// Heuristic entity type inference from a capitalized phrase.
///
/// Classification priority (first match wins):
/// 1. Organization suffixes (Inc, Corp, Ltd, Foundation, Labs, etc.)
/// 2. All-caps acronyms (2–6 chars) → organization
/// 3. Known tech/tool names → tool
/// 4. Two-word phrase where first word is a common given name → person
/// 5. Everything else → concept
pub fn infer_entity_type(name: &str) -> &'static str {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "concept";
    }

    // 1. Organization suffixes
    let lower = trimmed.to_lowercase();
    if has_org_suffix(&lower) {
        return "organization";
    }

    // 2. All-caps acronym (e.g. AWS, IBM, NIST, NASA)
    let alpha_only: String = trimmed.chars().filter(|c| c.is_alphabetic()).collect();
    if (2..=6).contains(&alpha_only.len()) && alpha_only.chars().all(|c| c.is_uppercase()) {
        return "organization";
    }

    // 3. Known tool / technology names
    if is_known_tool(trimmed) {
        return "tool";
    }

    // 4. Person heuristic: exactly 2 words, first is a common given name
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 && is_common_given_name(parts[0]) {
        return "person";
    }

    "concept"
}

fn has_org_suffix(lower: &str) -> bool {
    let last = lower.split_whitespace().next_back().unwrap_or("");
    matches!(
        last,
        "inc"
            | "inc."
            | "corp"
            | "corp."
            | "corporation"
            | "ltd"
            | "ltd."
            | "llc"
            | "llp"
            | "foundation"
            | "labs"
            | "laboratory"
            | "institute"
            | "university"
            | "group"
            | "systems"
            | "technologies"
            | "partners"
            | "association"
            | "consortium"
    )
}

/// Small curated list of well-known tech tools and platforms.
fn is_known_tool(name: &str) -> bool {
    matches!(
        name,
        "Docker"
            | "Kubernetes"
            | "Terraform"
            | "Ansible"
            | "Jenkins"
            | "Grafana"
            | "Prometheus"
            | "Kafka"
            | "Redis"
            | "PostgreSQL"
            | "Postgres"
            | "MongoDB"
            | "Cassandra"
            | "Elasticsearch"
            | "Nginx"
            | "Git"
            | "GitHub"
            | "GitLab"
            | "Cargo"
            | "Rustup"
            | "Clippy"
            | "Neo4j"
            | "ScyllaDB"
            | "Ferrosa"
            | "Linux"
            | "Vim"
            | "Neovim"
            | "Emacs"
            | "Webpack"
            | "Vite"
            | "Node"
            | "Deno"
            | "Bun"
            | "Ollama"
            | "LangChain"
            | "Tokio"
            | "Axum"
            | "Actix"
            | "Flask"
            | "FastAPI"
            | "Django"
            | "Phoenix"
            | "React"
            | "Vue"
            | "Svelte"
            | "Playwright"
    )
}

/// Common English given names (~120). A two-word phrase starting with one
/// of these is likely a person name.
fn is_common_given_name(word: &str) -> bool {
    matches!(
        word,
        "Aaron"
            | "Adam"
            | "Alex"
            | "Alice"
            | "Amanda"
            | "Amy"
            | "Andrea"
            | "Andrew"
            | "Angela"
            | "Anna"
            | "Anthony"
            | "Ashley"
            | "Barbara"
            | "Ben"
            | "Benjamin"
            | "Beth"
            | "Brandon"
            | "Brian"
            | "Carol"
            | "Charles"
            | "Charlotte"
            | "Chris"
            | "Christina"
            | "Christopher"
            | "Claire"
            | "Craig"
            | "Dan"
            | "Daniel"
            | "Dave"
            | "David"
            | "Deborah"
            | "Diana"
            | "Donald"
            | "Donna"
            | "Dorothy"
            | "Edward"
            | "Elizabeth"
            | "Emily"
            | "Eric"
            | "Frank"
            | "Gary"
            | "George"
            | "Grace"
            | "Hannah"
            | "Helen"
            | "Henry"
            | "Jack"
            | "Jacob"
            | "James"
            | "Jane"
            | "Jason"
            | "Jeff"
            | "Jennifer"
            | "Jessica"
            | "Jim"
            | "Joe"
            | "John"
            | "Jonathan"
            | "Joseph"
            | "Josh"
            | "Joshua"
            | "Julie"
            | "Justin"
            | "Karen"
            | "Kate"
            | "Katherine"
            | "Kelly"
            | "Ken"
            | "Kevin"
            | "Kim"
            | "Laura"
            | "Lauren"
            | "Linda"
            | "Lisa"
            | "Luke"
            | "Margaret"
            | "Maria"
            | "Mark"
            | "Martin"
            | "Mary"
            | "Matt"
            | "Matthew"
            | "Megan"
            | "Michael"
            | "Michelle"
            | "Mike"
            | "Nancy"
            | "Nathan"
            | "Nicholas"
            | "Nick"
            | "Nicole"
            | "Noah"
            | "Olivia"
            | "Patrick"
            | "Paul"
            | "Peter"
            | "Rachel"
            | "Rebecca"
            | "Richard"
            | "Robert"
            | "Ronald"
            | "Ryan"
            | "Sam"
            | "Samuel"
            | "Sandra"
            | "Sarah"
            | "Scott"
            | "Sean"
            | "Sharon"
            | "Sophia"
            | "Stephen"
            | "Steve"
            | "Steven"
            | "Susan"
            | "Thomas"
            | "Tim"
            | "Timothy"
            | "Tom"
            | "Tony"
            | "Tyler"
            | "Victoria"
            | "William"
    )
}

fn is_common_word(word: &str) -> bool {
    matches!(
        word,
        "The"
            | "This"
            | "That"
            | "These"
            | "Those"
            | "When"
            | "Where"
            | "Which"
            | "What"
            | "How"
            | "For"
            | "With"
            | "From"
            | "Into"
            | "After"
            | "Before"
            | "During"
            | "Between"
            | "Through"
            | "About"
            | "Each"
            | "Every"
            | "Also"
            | "Both"
            | "Either"
            | "Neither"
            | "Some"
            | "Any"
            | "All"
            | "Most"
            | "Other"
            | "Another"
            | "Such"
            | "Only"
            | "Very"
            | "Just"
            | "But"
            | "And"
            | "Not"
            | "Yet"
            | "Still"
            | "Already"
            | "However"
            | "Therefore"
            | "Thus"
            | "Hence"
            | "Since"
            | "Because"
            | "Although"
            | "While"
            | "Until"
            | "Unless"
            | "Once"
            | "Here"
            | "There"
            | "Then"
            | "Now"
            | "If"
            | "Or"
            | "So"
            | "A"
            | "An"
            | "As"
            | "At"
            | "By"
            | "In"
            | "Of"
            | "On"
            | "To"
            | "Who"
            | "Whose"
            | "Why"
            | "Is"
            | "Are"
            | "Was"
            | "Were"
            | "Do"
            | "Does"
            | "Did"
            | "Has"
            | "Have"
            | "Had"
            | "Ca"
            | "Can"
            | "Could"
            | "Should"
            | "Would"
            | "Wo"
            | "Let"
            | "Please"
            | "Yes"
            | "No"
            | "Ok"
            | "Okay"
            | "Oh"
            | "Hey"
            | "Hi"
            | "Hello"
            | "Thanks"
            | "Thank"
            | "Sure"
            | "Well"
            | "Maybe"
            | "Perhaps"
            | "Even"
            | "Today"
            | "Yesterday"
            | "Tomorrow"
            | "Later"
            | "Finally"
            | "Meanwhile"
            | "Instead"
            | "Usually"
            | "Sometimes"
            | "Recently"
            | "Many"
            | "Much"
            | "More"
            | "Never"
            | "Always"
            | "Again"
            | "Too"
            | "Next"
            | "Last"
    )
}

/// Simple text similarity using word overlap (Jaccard coefficient).
/// For production, this should use embedding cosine similarity.
pub fn compute_text_similarity(a: &str, b: &str) -> f64 {
    let words_a: std::collections::HashSet<&str> = a.split_whitespace().collect();
    let words_b: std::collections::HashSet<&str> = b.split_whitespace().collect();
    let intersection = words_a.intersection(&words_b).count();
    let union = words_a.union(&words_b).count();
    if union == 0 {
        0.0
    } else {
        intersection as f64 / union as f64
    }
}

#[cfg(test)]
mod outcome_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tenant_wide_edge_cleanup_removes_cross_session_edges() {
        use crate::storage::Storage;
        use crate::storage::mock::MockStorage;
        use crate::types::TypedEdge;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let target = Uuid::new_v4();
        let other = Uuid::new_v4();
        let drift_session = Uuid::new_v4(); // edges stored under a mismatched session

        let mk = |src, etype: &str, dst| TypedEdge {
            tenant_id: ctx.tenant_id,
            session_id: drift_session,
            src_id: src,
            edge_type: etype.to_string(),
            dst_id: dst,
            weight: 1.0,
            metadata: None,
            created_at: jiff::Timestamp::now(),
        };
        // Two edges touch `target` (as src, then as dst), under a drifted session.
        store
            .typed_edge_put(&ctx, &mk(target, "CO_OCCURS_WITH", other))
            .await
            .unwrap();
        store
            .typed_edge_put(&ctx, &mk(other, "references", target))
            .await
            .unwrap();
        // One unrelated edge must survive.
        let keep_a = Uuid::new_v4();
        let keep_b = Uuid::new_v4();
        store
            .typed_edge_put(&ctx, &mk(keep_a, "references", keep_b))
            .await
            .unwrap();

        let deleted = delete_typed_edges_referencing_entity_tenant_wide(&store, &ctx, target)
            .await
            .unwrap();
        assert_eq!(deleted, 2, "both edges touching the target must be removed");

        let remaining = store.typed_edge_list_all(&ctx).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].src_id, keep_a);
    }

    #[test]
    fn text_similarity_identical() {
        assert!((compute_text_similarity("hello world", "hello world") - 1.0).abs() < 0.01);
    }

    #[test]
    fn text_similarity_different() {
        assert!(compute_text_similarity("hello world", "foo bar baz") < 0.1);
    }

    #[test]
    fn text_similarity_partial() {
        let sim = compute_text_similarity("the quick brown fox", "the quick red fox jumps");
        assert!(sim > 0.3 && sim < 0.8);
    }

    #[tokio::test]
    async fn smart_ingest_creates_on_empty_store() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };

        let result = smart_ingest(
            &store,
            &ctx,
            Uuid::new_v4(),
            "Ferrosa is a Rust-native Cassandra-compatible database",
            "concept",
            None,
            None,
            &IngestConfig::default(),
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(result, IngestDecision::Created { .. }));
    }

    #[tokio::test]
    async fn smart_ingest_new_memory_is_not_blocked_by_fuzzy_lookup_failure() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        *store.force_phonetic_error.lock().await =
            Some("simulated LOCAL_QUORUM fuzzy lookup timeout".into());

        let result = smart_ingest(
            &store,
            &ctx,
            Uuid::new_v4(),
            "Memory writes must remain available when best-effort dedup lookup times out",
            "pattern",
            None,
            None,
            &IngestConfig::default(),
            Some("fmem save availability"),
            None,
        )
        .await
        .expect("a fuzzy dedup read timeout must not block creating a new memory");

        assert!(matches!(result, IngestDecision::Created { .. }));
    }

    #[tokio::test]
    async fn smart_ingest_scopes_entities_by_type_not_session() {
        // Issue 13 regression: smart_ingest must derive scope from the entity
        // type via default_scope_for, not leave every write at the Session
        // default. A global type (skill/concept/...) lands Global so the memory
        // is durable across sessions; a session type (bug/...) stays Session.
        // Passing a name keeps resolve_entity_name from re-classifying the type.
        use crate::storage::mock::MockStorage;
        use crate::types::EntityScope;

        for (entity_type, expected) in [
            ("skill", EntityScope::Global),
            ("bug", EntityScope::Session),
        ] {
            let store = MockStorage::new();
            let ctx = TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "test".into(),
            };
            let result = smart_ingest(
                &store,
                &ctx,
                Uuid::new_v4(),
                "novel content exercising the scope-wiring regression",
                entity_type,
                None,
                None,
                &IngestConfig::default(),
                Some("scope wiring regression entity"),
                None,
            )
            .await
            .expect("ingest should create a new entity");
            assert!(matches!(result, IngestDecision::Created { .. }));

            let entities = store.entities.lock().await;
            assert_eq!(entities.len(), 1);
            assert_eq!(
                entities[0].scope, expected,
                "{entity_type} must ingest as {expected:?} via default_scope_for, not the Session default"
            );
        }
    }

    #[tokio::test]
    async fn smart_ingest_global_entity_is_stored_in_the_global_partition() {
        // Issue #148: setting scope=Global on the record is not enough. The CQL
        // write must be rerouted to the tenant global-sentinel partition, or the
        // entity lives in a session-keyed row no other session can read. Before
        // the fix, `session_id` on the stored row is the caller's session.
        use crate::scope::tenant_global_session_uuid;
        use crate::storage::mock::MockStorage;
        use crate::types::EntityScope;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let caller = Uuid::new_v4();
        let sentinel = tenant_global_session_uuid(ctx.tenant_id);

        // "decision" is a global type per default_scope_for.
        smart_ingest(
            &store,
            &ctx,
            caller,
            "route global entities to the sentinel partition",
            "decision",
            None,
            None,
            &IngestConfig::default(),
            Some("global-partition routing decision"),
            None,
        )
        .await
        .expect("ingest should create a new entity");

        let entities = store.entities.lock().await;
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].scope, EntityScope::Global);
        assert_eq!(
            entities[0].session_id, sentinel,
            "a global entity must be stored under the tenant global-sentinel partition, not the caller's session (Issue #148)"
        );
        assert_ne!(
            entities[0].session_id, caller,
            "global entity must NOT live in the caller's session partition"
        );
        assert_eq!(
            entities[0].ingested_by_session,
            Some(caller),
            "global entity must record the originating session for audit"
        );
    }

    #[tokio::test]
    async fn global_entity_ingested_in_one_session_is_visible_from_another() {
        // Issue #148 headline ("context that survives sessions"): a global entity
        // ingested in session A must be readable from the global partition by a
        // brand-new session B. Asserted via a direct partition read (Storage),
        // NOT hybrid_search — ANN scope leakage (#147) would give a false positive.
        use crate::scope::tenant_global_session_uuid;
        use crate::storage::Storage;
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_a = Uuid::new_v4();
        let session_b = Uuid::new_v4();
        let canary = "xyzzy-canary-8842 global routing works";

        smart_ingest(
            &store,
            &ctx,
            session_a,
            canary,
            "decision",
            None,
            None,
            &IngestConfig::default(),
            Some("cross session canary"),
            None,
        )
        .await
        .expect("ingest should create a new entity");

        // Session B reads the GLOBAL partition directly.
        let global = store
            .entity_list_session(&ctx, tenant_global_session_uuid(ctx.tenant_id))
            .await
            .unwrap();
        assert!(
            global.iter().any(|e| e.context_snippet.contains(canary)),
            "a global entity ingested in session A must be readable from the global partition in session B (Issue #148)"
        );

        // ...and must not be stranded in the caller's session partition.
        let in_a = store.entity_list_session(&ctx, session_a).await.unwrap();
        assert!(
            !in_a.iter().any(|e| e.context_snippet.contains(canary)),
            "a global entity must not be stranded in the caller's session partition"
        );
        let _ = session_b;
    }

    #[tokio::test]
    async fn smart_ingest_updates_exact_name_match_from_another_session() {
        use crate::storage::Storage;
        use crate::storage::mock::MockStorage;
        use crate::types::EntityEntry;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let original_session_id = Uuid::new_v4();
        let ingest_session_id = Uuid::new_v4();
        let entity_id = Uuid::new_v4();

        store
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id,
                    session_id: original_session_id,
                    entity_name: "BRIGHT-Pro".into(),
                    entity_type: "concept".into(),
                    context_snippet: "BRIGHT-Pro evaluates reasoning-intensive retrieval".into(),
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let result = smart_ingest(
            &store,
            &ctx,
            ingest_session_id,
            "BRIGHT-Pro adds aspect-aware retrieval metrics for agentic search",
            "concept",
            None,
            None,
            &IngestConfig::default(),
            Some("BRIGHT-Pro"),
            None,
        )
        .await
        .unwrap();

        match result {
            IngestDecision::Updated {
                entity_id: updated_id,
                similarity,
            } => {
                assert_eq!(updated_id, entity_id);
                assert_eq!(similarity, 1.0);
            }
            other => panic!("expected cross-session exact duplicate to update, got {other:?}"),
        }

        let entities = store.entities.lock().await;
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].entity_id, entity_id);
        assert_eq!(entities[0].session_id, original_session_id);
        assert_eq!(entities[0].ingested_by_session, Some(ingest_session_id));
        assert_eq!(
            entities[0].context_snippet,
            "BRIGHT-Pro adds aspect-aware retrieval metrics for agentic search"
        );
    }

    #[tokio::test]
    async fn smart_ingest_supersede_removes_typed_edges_referencing_old_entity() {
        use crate::storage::Storage;
        use crate::storage::mock::MockStorage;
        use crate::types::{EntityEntry, TypedEdge};

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        // "concept" is a global type: global entities and their typed edges live
        // in the tenant global-sentinel partition (Issue #148). Set the fixture up
        // there and assert edge cleanup there, while the ingest is still driven
        // from the caller's `session_id`.
        let storage_session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        let old_entity_id = Uuid::new_v4();
        let other_entity_id = Uuid::new_v4();
        let unrelated_src_id = Uuid::new_v4();
        let unrelated_dst_id = Uuid::new_v4();

        store
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: old_entity_id,
                    session_id: storage_session,
                    entity_name: "Retry Policy".into(),
                    entity_type: "concept".into(),
                    context_snippet: "alpha beta gamma".into(),
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        for (src_id, edge_type, dst_id) in [
            (old_entity_id, "related_to", other_entity_id),
            (other_entity_id, "references", old_entity_id),
            (unrelated_src_id, "keeps", unrelated_dst_id),
        ] {
            store
                .typed_edge_put(
                    &ctx,
                    &TypedEdge {
                        tenant_id: ctx.tenant_id,
                        session_id: storage_session,
                        src_id,
                        edge_type: edge_type.into(),
                        dst_id,
                        weight: 1.0,
                        metadata: None,
                        created_at: jiff::Timestamp::now(),
                    },
                )
                .await
                .unwrap();
        }

        let result = smart_ingest(
            &store,
            &ctx,
            session_id,
            "alpha beta delta",
            "concept",
            Some(&[0.1, 0.2]),
            None,
            &IngestConfig::default(),
            Some("retry-policy"),
            None,
        )
        .await
        .unwrap();

        assert!(matches!(result, IngestDecision::Superseded { .. }));
        let typed_edges = store
            .typed_edge_list_session(&ctx, storage_session)
            .await
            .unwrap();
        assert!(
            typed_edges
                .iter()
                .all(|edge| edge.src_id != old_entity_id && edge.dst_id != old_entity_id),
            "supersede must not leave typed_edges pointing at the old entity: {typed_edges:?}"
        );
        assert!(
            typed_edges
                .iter()
                .any(|edge| edge.src_id == unrelated_src_id && edge.dst_id == unrelated_dst_id),
            "supersede cleanup should preserve unrelated typed_edges"
        );
    }

    /// A supersession must be recorded as a temporal fact, not only as an edge.
    ///
    /// `temporal_events` and `supersedes` both held ZERO rows on the live
    /// cluster after 103,664 entities were ingested. The supersede branch here
    /// writes a SUPERSEDES edge directly and never records the fact, so the
    /// temporal chain — what this entity used to say, and when that stopped
    /// being true — is never written for the one event that is unambiguously a
    /// change of truth.
    ///
    /// `temporal::write_temporal_fact` already does both halves: it invalidates
    /// the prior fact, sets `supersedes_id`, and creates the SUPERSEDES edge.
    /// Calling it here is what makes a supersession visible to a reader asking
    /// "what did this used to be?".
    #[tokio::test]
    async fn superseding_an_entity_records_a_temporal_fact() {
        use crate::storage::Storage;
        use crate::storage::mock::MockStorage;
        use crate::types::EntityEntry;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session_id = Uuid::new_v4();
        let storage_session = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        let old_entity_id = Uuid::new_v4();

        store
            .entity_put(
                &ctx,
                &EntityEntry {
                    tenant_id: ctx.tenant_id,
                    entity_id: old_entity_id,
                    session_id: storage_session,
                    entity_name: "Retry Policy".into(),
                    entity_type: "concept".into(),
                    context_snippet: "alpha beta gamma".into(),
                    created_at: jiff::Timestamp::now(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        let result = smart_ingest(
            &store,
            &ctx,
            session_id,
            "alpha beta delta",
            "concept",
            Some(&[0.1, 0.2]),
            None,
            &IngestConfig::default(),
            Some("retry-policy"),
            None,
        )
        .await
        .unwrap();
        assert!(
            matches!(result, IngestDecision::Superseded { .. }),
            "fixture must reach the supersede branch, or this proves nothing: {result:?}"
        );

        let events = store.temporal_events.lock().await.clone();
        assert!(
            !events.is_empty(),
            "superseding an entity must record a temporal fact; temporal_events is empty"
        );
        assert!(
            events.iter().any(|e| e.entity_id == old_entity_id
                || matches!(&result, IngestDecision::Superseded { new_entity_id, .. }
                            if e.entity_id == *new_entity_id)),
            "the fact must be recorded against the entity that changed: {events:?}"
        );

        // The point of the exercise: `supersedes` must actually fill. The
        // temporal fact alone is not enough — a fact chain is per entity, and
        // the supersession that matters here spans TWO entities, the new one
        // replacing the old.
        let edges = store.edges.lock().await.clone();
        assert!(
            edges.iter().any(|e| e.edge_type == "SUPERSEDES"),
            "a supersession must leave a SUPERSEDES edge linking new to old; \
             edges were {edges:?}"
        );
    }

    #[test]
    fn extract_entities_from_technical_text() {
        let text = "uses Ferrosa with LSM-tree storage and S3 tiering";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(names.contains(&"Ferrosa"), "should extract Ferrosa");
        assert!(names.contains(&"LSM-tree"), "should extract LSM-tree");
        assert!(names.contains(&"S3"), "should extract S3");
    }

    #[test]
    fn extract_entities_filters_common_words() {
        let text = "However the system Also provides Some features";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(!names.contains(&"However"), "should filter However");
        assert!(!names.contains(&"Also"), "should filter Also");
        assert!(!names.contains(&"Some"), "should filter Some");
    }

    #[test]
    fn extract_entities_at_sentence_start() {
        let text = "Cassandra is great. Redis is fast.";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(
            names.contains(&"Cassandra"),
            "should extract entity at sentence start, got: {names:?}"
        );
        assert!(
            names.contains(&"Redis"),
            "should extract mid-sentence entity, got: {names:?}"
        );
    }

    #[test]
    fn extract_entities_at_position_zero() {
        let text = "Grace Hopper built Ferrosa from scratch";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(
            names.contains(&"Grace Hopper"),
            "should extract entity at position 0, got: {names:?}"
        );
    }

    #[test]
    fn extract_entities_multi_word_phrase() {
        let text = "uses Apache Kafka for streaming";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(
            names.contains(&"Apache Kafka"),
            "should extract multi-word phrase, got: {names:?}"
        );
    }

    #[test]
    fn extract_entities_empty_text() {
        let candidates = extract_entity_candidates("");
        assert!(candidates.is_empty());
    }

    #[test]
    fn extract_entities_all_lowercase() {
        let candidates = extract_entity_candidates("everything is lowercase here");
        assert!(candidates.is_empty());
    }

    fn candidate_names(text: &str) -> Vec<String> {
        let found = extract_entity_candidates(text);
        found.into_iter().map(|(name, _)| name).collect()
    }

    #[test]
    fn a_name_ends_with_its_sentence_or_list_item() {
        for (text, names) in [
            ("I met Quillon. It rained.", &["Quillon"][..]),
            ("We flew to Lisbon. The hotel was old.", &["Lisbon"]),
            ("She left Porto! Braga was next.", &["Porto", "Braga"]),
            ("He said \"see Lisbon.\" Porto too.", &["Lisbon", "Porto"]),
            ("uses Docker, Redis; Kafka", &["Docker", "Redis", "Kafka"]),
            // A full stop that ends no sentence.
            ("met Dr. Ada Lovelace", &["Dr. Ada Lovelace"]),
            ("read J. R. Tolkien", &["J. R. Tolkien"]),
            ("chose Plan B. The rest failed.", &["Plan B"]),
            ("joined Acme, Inc. The pay is fine.", &["Acme, Inc"]),
            ("saw Grace Hopper today", &["Grace Hopper"]),
        ] {
            assert_eq!(candidate_names(text), names, "{text}");
        }
    }

    #[test]
    fn a_pronoun_or_a_plain_word_is_no_name() {
        for text in [
            "Yes. The rain stopped.",
            "We sold it. Our boat was old.",
            "She said so. They agreed.",
            "It's late. We're off. Don't wait. I\u{2019}m tired.",
            "My lantern broke. Thanks! Okay, sure.",
        ] {
            assert_eq!(candidate_names(text), [""; 0], "{text}");
        }
        assert_eq!(candidate_names("Yesterday We met Ada"), ["Ada"]);
        assert_eq!(candidate_names("My Toyota broke"), ["Toyota"]);
    }

    // --- infer_entity_type tests ---

    #[test]
    fn infer_type_person() {
        assert_eq!(infer_entity_type("Grace Hopper"), "person");
        assert_eq!(infer_entity_type("Alice Smith"), "person");
        assert_eq!(infer_entity_type("David Chen"), "person");
    }

    #[test]
    fn infer_type_organization_suffix() {
        assert_eq!(infer_entity_type("Acme Corp"), "organization");
        assert_eq!(infer_entity_type("Mozilla Foundation"), "organization");
        assert_eq!(infer_entity_type("HashiCorp Labs"), "organization");
    }

    #[test]
    fn infer_type_organization_acronym() {
        assert_eq!(infer_entity_type("AWS"), "organization");
        assert_eq!(infer_entity_type("IBM"), "organization");
        assert_eq!(infer_entity_type("NASA"), "organization");
        assert_eq!(infer_entity_type("NIST"), "organization");
    }

    #[test]
    fn infer_type_tool() {
        assert_eq!(infer_entity_type("Docker"), "tool");
        assert_eq!(infer_entity_type("Ferrosa"), "tool");
        assert_eq!(infer_entity_type("Neo4j"), "tool");
        assert_eq!(infer_entity_type("Tokio"), "tool");
    }

    #[test]
    fn infer_type_concept_fallback() {
        assert_eq!(infer_entity_type("Memory Lifecycle"), "concept");
        assert_eq!(infer_entity_type("Dream Consolidation"), "concept");
    }

    #[test]
    fn infer_type_empty() {
        assert_eq!(infer_entity_type(""), "concept");
        assert_eq!(infer_entity_type("  "), "concept");
    }

    #[test]
    fn extract_entities_uses_ner() {
        let text = "uses Docker and Grace Hopper built Ferrosa at Acme Labs";
        let candidates = extract_entity_candidates(text);
        let by_name: std::collections::HashMap<&str, &str> = candidates
            .iter()
            .map(|(n, t)| (n.as_str(), t.as_str()))
            .collect();
        assert_eq!(by_name.get("Docker"), Some(&"tool"));
        assert_eq!(by_name.get("Grace Hopper"), Some(&"person"));
        assert_eq!(by_name.get("Ferrosa"), Some(&"tool"));
        assert_eq!(by_name.get("Acme Labs"), Some(&"organization"));
    }

    // --- has_org_suffix tests ---

    #[test]
    fn has_org_suffix_inc() {
        assert!(has_org_suffix("acme inc"));
        assert!(has_org_suffix("acme inc."));
    }

    #[test]
    fn has_org_suffix_corp() {
        assert!(has_org_suffix("acme corp"));
        assert!(has_org_suffix("acme corp."));
        assert!(has_org_suffix("acme corporation"));
    }

    #[test]
    fn has_org_suffix_ltd() {
        assert!(has_org_suffix("acme ltd"));
        assert!(has_org_suffix("acme ltd."));
    }

    #[test]
    fn has_org_suffix_llc_llp() {
        assert!(has_org_suffix("acme llc"));
        assert!(has_org_suffix("acme llp"));
    }

    #[test]
    fn has_org_suffix_foundation_labs() {
        assert!(has_org_suffix("mozilla foundation"));
        assert!(has_org_suffix("hashicorp labs"));
    }

    #[test]
    fn has_org_suffix_institute_university() {
        assert!(has_org_suffix("mit institute"));
        assert!(has_org_suffix("stanford university"));
    }

    #[test]
    fn has_org_suffix_group_systems() {
        assert!(has_org_suffix("carlyle group"));
        assert!(has_org_suffix("bae systems"));
    }

    #[test]
    fn has_org_suffix_technologies_partners() {
        assert!(has_org_suffix("palantir technologies"));
        assert!(has_org_suffix("andreessen partners"));
    }

    #[test]
    fn has_org_suffix_association_consortium() {
        assert!(has_org_suffix("national association"));
        assert!(has_org_suffix("w3c consortium"));
    }

    #[test]
    fn has_org_suffix_laboratory() {
        assert!(has_org_suffix("bell laboratory"));
    }

    #[test]
    fn has_org_suffix_false_for_non_org() {
        assert!(!has_org_suffix("hello world"));
        assert!(!has_org_suffix("docker"));
        assert!(!has_org_suffix("rust programming"));
        assert!(!has_org_suffix(""));
    }

    #[test]
    fn has_org_suffix_single_word_suffix() {
        // A single word that is itself a suffix
        assert!(has_org_suffix("foundation"));
        assert!(has_org_suffix("university"));
    }

    // --- is_known_tool tests ---

    #[test]
    fn is_known_tool_matches_various_tools() {
        assert!(is_known_tool("Docker"));
        assert!(is_known_tool("Kubernetes"));
        assert!(is_known_tool("Terraform"));
        assert!(is_known_tool("Redis"));
        assert!(is_known_tool("PostgreSQL"));
        assert!(is_known_tool("Git"));
        assert!(is_known_tool("GitHub"));
        assert!(is_known_tool("Cargo"));
        assert!(is_known_tool("Neo4j"));
        assert!(is_known_tool("Tokio"));
        assert!(is_known_tool("Ollama"));
        assert!(is_known_tool("React"));
        assert!(is_known_tool("Svelte"));
        assert!(is_known_tool("Playwright"));
    }

    #[test]
    fn is_known_tool_case_sensitive() {
        // is_known_tool is case-sensitive
        assert!(!is_known_tool("docker"));
        assert!(!is_known_tool("DOCKER"));
        assert!(!is_known_tool("kubernetes"));
    }

    #[test]
    fn is_known_tool_false_for_non_tools() {
        assert!(!is_known_tool("FooBar"));
        assert!(!is_known_tool("Hello"));
        assert!(!is_known_tool(""));
        assert!(!is_known_tool("Memory"));
        assert!(!is_known_tool("Consolidation"));
    }

    #[test]
    fn is_known_tool_rust_ecosystem() {
        assert!(is_known_tool("Rustup"));
        assert!(is_known_tool("Clippy"));
        assert!(is_known_tool("Axum"));
        assert!(is_known_tool("Actix"));
    }

    #[test]
    fn is_known_tool_js_ecosystem() {
        assert!(is_known_tool("Webpack"));
        assert!(is_known_tool("Vite"));
        assert!(is_known_tool("Node"));
        assert!(is_known_tool("Deno"));
        assert!(is_known_tool("Bun"));
        assert!(is_known_tool("Vue"));
    }

    #[test]
    fn is_known_tool_python_ecosystem() {
        assert!(is_known_tool("Flask"));
        assert!(is_known_tool("FastAPI"));
        assert!(is_known_tool("Django"));
    }

    #[test]
    fn is_known_tool_databases() {
        assert!(is_known_tool("MongoDB"));
        assert!(is_known_tool("Cassandra"));
        assert!(is_known_tool("Elasticsearch"));
        assert!(is_known_tool("ScyllaDB"));
        assert!(is_known_tool("Postgres"));
    }

    // --- is_common_given_name tests ---

    #[test]
    fn is_common_given_name_matches() {
        assert!(is_common_given_name("Alice"));
        assert!(is_common_given_name("Ben"));
        assert!(is_common_given_name("David"));
        assert!(is_common_given_name("Emily"));
        assert!(is_common_given_name("John"));
        assert!(is_common_given_name("Sarah"));
        assert!(is_common_given_name("William"));
    }

    #[test]
    fn is_common_given_name_case_sensitive() {
        assert!(!is_common_given_name("alice"));
        assert!(!is_common_given_name("ALICE"));
        assert!(!is_common_given_name("ben"));
    }

    #[test]
    fn is_common_given_name_non_matches() {
        assert!(!is_common_given_name("Docker"));
        assert!(!is_common_given_name("Zzyzx"));
        assert!(!is_common_given_name(""));
        assert!(!is_common_given_name("Gandalf"));
        assert!(!is_common_given_name("Xander"));
    }

    #[test]
    fn is_common_given_name_edge_names() {
        // Short names
        assert!(is_common_given_name("Kim"));
        assert!(is_common_given_name("Sam"));
        assert!(is_common_given_name("Tom"));
        assert!(is_common_given_name("Joe"));
        assert!(is_common_given_name("Dan"));
        assert!(is_common_given_name("Jim"));
        assert!(is_common_given_name("Ken"));
        assert!(is_common_given_name("Ben"));
        assert!(is_common_given_name("Amy"));
    }

    // --- infer_entity_type edge cases ---

    #[test]
    fn infer_type_mixed_case_acronym() {
        // Not all-caps, so not treated as org acronym
        assert_ne!(infer_entity_type("AwS"), "organization");
    }

    #[test]
    fn infer_type_single_word_not_tool() {
        // Single word, not a known tool, not an acronym
        assert_eq!(infer_entity_type("Consolidation"), "concept");
    }

    #[test]
    fn infer_type_three_word_phrase() {
        // Three words: not exactly 2 words, so person heuristic doesn't apply
        assert_eq!(infer_entity_type("Alice Bob Charlie"), "concept");
    }

    #[test]
    fn infer_type_trailing_whitespace() {
        assert_eq!(infer_entity_type("  Docker  "), "tool");
        assert_eq!(infer_entity_type("  AWS  "), "organization");
    }

    #[test]
    fn infer_type_org_suffix_takes_priority() {
        // "Jenkins Labs" — "Jenkins" is a known tool, but org suffix takes priority
        assert_eq!(infer_entity_type("Jenkins Labs"), "organization");
    }

    #[test]
    fn infer_type_two_char_acronym() {
        // Two-char all-caps is still treated as org
        assert_eq!(infer_entity_type("AI"), "organization");
    }

    #[test]
    fn infer_type_six_char_acronym() {
        // Six-char all-caps is the max for acronym
        assert_eq!(infer_entity_type("ABCDEF"), "organization");
    }

    #[test]
    fn infer_type_seven_char_acronym_not_org() {
        // Seven-char all-caps exceeds the acronym range
        assert_ne!(infer_entity_type("ABCDEFG"), "organization");
    }

    #[test]
    fn infer_type_person_with_known_first_name() {
        assert_eq!(infer_entity_type("Chris Evans"), "person");
        assert_eq!(infer_entity_type("Grace Hopper"), "person");
        assert_eq!(infer_entity_type("Noah Smith"), "person");
    }

    #[test]
    fn infer_type_single_known_name_not_person() {
        // Single word that is a common name but not 2 words — not "person"
        // "Alice" alone — not a known tool, not an org suffix, not an acronym
        assert_eq!(infer_entity_type("Alice"), "concept");
    }

    // --- text similarity edge cases ---

    #[test]
    fn text_similarity_empty_strings() {
        assert_eq!(compute_text_similarity("", ""), 0.0);
    }

    #[test]
    fn text_similarity_one_empty() {
        assert_eq!(compute_text_similarity("hello world", ""), 0.0);
        assert_eq!(compute_text_similarity("", "hello world"), 0.0);
    }

    #[test]
    fn text_similarity_single_word_match() {
        assert!((compute_text_similarity("hello", "hello") - 1.0).abs() < 0.01);
    }

    #[test]
    fn text_similarity_subset() {
        let sim = compute_text_similarity("a b", "a b c d");
        // intersection = 2, union = 4, expected = 0.5
        assert!((sim - 0.5).abs() < 0.01);
    }

    // --- is_common_word tests ---

    #[test]
    fn is_common_word_filters_expected() {
        assert!(is_common_word("The"));
        assert!(is_common_word("This"));
        assert!(is_common_word("However"));
        assert!(is_common_word("Because"));
        assert!(is_common_word("If"));
        assert!(is_common_word("Or"));
    }

    #[test]
    fn is_common_word_does_not_filter_entities() {
        assert!(!is_common_word("Docker"));
        assert!(!is_common_word("Alice"));
        assert!(!is_common_word("NASA"));
        assert!(!is_common_word("Ferrosa"));
    }

    // --- IngestConfig default tests ---

    #[test]
    fn ingest_config_default_thresholds() {
        let cfg = IngestConfig::default();
        assert!((cfg.create_threshold - 0.3).abs() < f64::EPSILON);
        assert!((cfg.skip_threshold - 0.9).abs() < f64::EPSILON);
        assert!((cfg.update_threshold - 0.6).abs() < f64::EPSILON);
    }

    // --- extract_entity_candidates edge cases ---

    #[test]
    fn extract_entities_deduplicates() {
        let text = "uses Docker and Docker again";
        let candidates = extract_entity_candidates(text);
        let docker_count = candidates.iter().filter(|(n, _)| n == "Docker").count();
        // dedup_by removes consecutive duplicates
        assert!(docker_count <= 1);
    }

    #[test]
    fn extract_entities_strips_trailing_punctuation() {
        let text = "uses Docker, Redis. PostgreSQL!";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        // Names should not have trailing punctuation
        for name in &names {
            assert!(
                !name.ends_with(','),
                "name should not end with comma: {name}"
            );
            assert!(
                !name.ends_with('.'),
                "name should not end with period: {name}"
            );
            assert!(
                !name.ends_with('!'),
                "name should not end with bang: {name}"
            );
        }
    }

    #[test]
    fn extract_entities_single_word_entity() {
        // Single capitalized word that is not common should be extracted
        let text = "uses Ferrosa for storage";
        let candidates = extract_entity_candidates(text);
        let names: Vec<&str> = candidates.iter().map(|c| c.0.as_str()).collect();
        assert!(names.contains(&"Ferrosa"));
    }

    #[tokio::test]
    async fn smart_ingest_uses_explicit_entity_name() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };

        let result = smart_ingest(
            &store,
            &ctx,
            Uuid::new_v4(),
            "Grace Hopper is the developer of ferrosa-memory-mcp and has ops background",
            "person",
            None,
            None,
            &IngestConfig::default(),
            Some("Grace Hopper"),
            None,
        )
        .await
        .unwrap();

        assert!(matches!(result, IngestDecision::Created { .. }));

        let entities = store.entities.lock().await;
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].entity_name, "Grace Hopper");
    }

    #[tokio::test]
    async fn smart_ingest_without_name_falls_back_to_heuristic() {
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };

        let result = smart_ingest(
            &store,
            &ctx,
            Uuid::new_v4(),
            "The project called Docker is widely used in production",
            "concept",
            None,
            None,
            &IngestConfig::default(),
            None,
            None,
        )
        .await
        .unwrap();

        assert!(matches!(result, IngestDecision::Created { .. }));

        let entities = store.entities.lock().await;
        assert_eq!(entities.len(), 1);
        assert_eq!(entities[0].entity_name, "Docker");
        assert_eq!(entities[0].entity_type, "tool");
    }
}

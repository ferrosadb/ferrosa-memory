//! Module: Remove every copy of a forgotten entity that background work made.
//!
//! Consolidation and Dream copy an entity's text and name out of its row:
//! into folds, scenes, the session profile, conversation chunks, fact
//! assertions, quarantined proposals and the name, topic and mention indexes.
//! Search returns most of those, so a forget that only hides the row leaves
//! the text findable.
//!
//! Correctness: Correct when, after a forget, no stored artifact carries the
//! entity's text, nothing search returns names what only it named, and no
//! order of a forget and a running Dream leaves one that does. The forget
//! hides the entity and then calls `clear_copies_of`; a writer writes and then
//! calls `clear_if_forgotten`. Whichever goes second sees the other's work. A
//! writer that is killed before it has looked leaves rows that cite a source
//! the session no longer has; the next run finds and clears those
//! (`clear_orphans`).
//!
//! Text a note share stored is not derived and cannot come back from a run;
//! [`crate::shared_copies`] deletes it once the forget is permanent.
//!
//! Every artifact here is derived, so nothing is marked for restore: the
//! session is queued again and the next run derives it from the entities that
//! are left, or from all of them after a restore.
//! Last revised: 2026-12-29
//! Last changed: Names, edges and what an interrupted run left are cleared.

use std::collections::HashSet;

use uuid::Uuid;

use crate::entity_extraction::EXTRACTION_STATE_ENTITY_TYPE;
use crate::knowledge_lifecycle::FactAssertion;
use crate::storage::Storage;
use crate::types::{EntityEntry, TenantContext};

/// Clear copies of every entry in `read` that a forget took away while the
/// caller was writing from them. `present` is who is there now.
pub(crate) async fn clear_gone_since(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    read: &[EntityEntry],
    present: &HashSet<Uuid>,
) -> anyhow::Result<()> {
    for gone in read.iter().filter(|e| !present.contains(&e.entity_id)) {
        clear_copies_of(storage, ctx, gone).await?;
    }
    Ok(())
}

/// Remove what background work copied out of `gone`, and queue its session to
/// be derived again.
///
/// Idempotent, so journal recovery may repeat it. Errors are returned, never
/// logged away: a forget that could not clear a copy has not forgotten.
pub(crate) async fn clear_copies_of(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> anyhow::Result<()> {
    let folds = clear_folds(storage, ctx, gone).await?;
    let scenes = rebuild_scenes(storage, ctx, gone).await?;
    let chunks = delete_chunks(storage, ctx, gone).await?;
    let extracted = clear_extracted(storage, ctx, gone.session_id, &[gone.into()]).await?;
    let claims =
        crate::ontology_reasoning::remove_source(storage, ctx, gone.session_id, gone.entity_id)
            .await?;
    crate::ontology_reasoning::evidence_graph::turns::clear_preview(storage, ctx, gone).await?;
    let passage = storage
        .entity_delete(
            ctx,
            gone.session_id,
            crate::entity_multihop::turns::passages::id(gone.session_id, gone.entity_id),
        )
        .await?;
    let window = if let Some((id, _)) = crate::entity_multihop::turns::windows::key(gone) {
        storage.entity_delete(ctx, gone.session_id, id).await?
    } else {
        false
    };
    if window || passage || claims || folds + scenes + chunks + extracted > 0 {
        storage
            .consolidation_request_upsert(ctx, gone.session_id)
            .await?;
        tracing::info!(
            entity_id = %gone.entity_id, session_id = %gone.session_id,
            folds, scenes, chunks, extracted, claims,
            "cleared derived copies of a forgotten entity"
        );
    }
    Ok(())
}

/// Clear the copies a writer has just made of `source` if a forget took it
/// away in the meantime. Call it after the writes, never before.
pub(crate) async fn clear_if_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    source: &EntityEntry,
) -> anyhow::Result<()> {
    let now = storage
        .entity_get_by_id(ctx, source.session_id, source.entity_id)
        .await?;
    if now.is_some_and(|row| row.state.is_retrievable()) {
        return Ok(());
    }
    clear_late_copies(storage, ctx, source).await
}

/// Clear what a writer made of `gone` after the forget that took it away. The
/// forget may have deleted the row, and an edge written to it since then has
/// brought back its node.
pub(crate) async fn clear_late_copies(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> anyhow::Result<()> {
    clear_copies_of(storage, ctx, gone).await?;
    let (session_id, id) = (gone.session_id, gone.entity_id);
    if storage
        .entity_get_by_id(ctx, session_id, id)
        .await?
        .is_none()
    {
        delete_row(storage, ctx, session_id, id).await?;
    }
    Ok(())
}

/// Clear what an earlier writer left that stopped between writing and looking
/// whether its source was still there. `cited` are sources that stored rows
/// name and the session no longer lists. Returns whether anything was cleared.
pub(crate) async fn clear_orphans(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    cited: Vec<Source>,
) -> anyhow::Result<bool> {
    let mut gone = Vec::new();
    let mut deleted = Vec::new();
    for source in cited {
        match storage.entity_get_by_id(ctx, session_id, source.id).await? {
            Some(row) if row.state.is_retrievable() => continue,
            Some(row) => gone.push(Source::from(&row)),
            None => {
                deleted.push(source.id);
                gone.push(source);
            }
        }
    }
    if gone.is_empty() {
        return Ok(false);
    }
    let cleared = clear_extracted(storage, ctx, session_id, &gone).await?;
    for id in deleted {
        delete_row(storage, ctx, session_id, id).await?;
    }
    tracing::info!(
        %session_id, sources = gone.len(), cleared,
        "cleared copies that an interrupted run had left of forgotten entities"
    );
    Ok(true)
}

/// Whether consolidation wrote this fold. Its ids are UUIDv5; a fold an agent
/// starts gets a v7 id, and its text is the agent's own, not a derivation.
fn is_consolidation_fold(fold_id: Uuid) -> bool {
    fold_id.get_version_num() == 5
}

/// Empty each consolidation fold that carries the entity. The row stays: later
/// folds name it as their parent.
async fn clear_folds(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> anyhow::Result<usize> {
    let session_id = gone.session_id;
    // The edges find a fold holding text the entity has since replaced; the
    // text finds a fold whose edge was never written.
    let linked: HashSet<Uuid> = storage
        .edge_list_for_entity(ctx, gone.entity_id)
        .await?
        .into_iter()
        .filter(|(_, edge_type)| edge_type == "MENTIONED_IN")
        .map(|(fold_id, _)| fold_id)
        .collect();
    let carries = |text: &str| {
        [&gone.context_snippet, &gone.entity_name]
            .into_iter()
            .any(|own| !own.trim().is_empty() && text.contains(own.as_str()))
    };
    let mut cleared = 0;
    for fold_id in storage.fold_ids_in_session(ctx, session_id).await? {
        if !is_consolidation_fold(fold_id) {
            continue;
        }
        let Some(fold) = storage.fold_get(ctx, session_id, fold_id).await? else {
            continue;
        };
        let has_text = !fold.raw_trajectory.is_empty() || fold.fold_summary.is_some();
        if has_text
            && (linked.contains(&fold_id)
                || carries(&fold.raw_trajectory)
                || fold.fold_summary.as_deref().is_some_and(carries))
        {
            storage.fold_clear(ctx, session_id, fold_id).await?;
            cleared += 1;
        }
    }
    Ok(cleared)
}

/// Rewrite each scene the entity belongs to from its other members, then the
/// session profile from the scenes.
async fn rebuild_scenes(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> anyhow::Result<usize> {
    let session_id = gone.session_id;
    let mut scenes = storage.scene_list_session(ctx, session_id).await?;
    let mut rebuilt = 0;
    for scene in &mut scenes {
        if !scene.member_ids.contains(&gone.entity_id) {
            continue;
        }
        scene.member_ids.retain(|id| *id != gone.entity_id);
        let rows = storage
            .entity_get_batch(ctx, session_id, &scene.member_ids)
            .await?;
        let members: Vec<&EntityEntry> = rows.iter().filter(|e| e.state.is_retrievable()).collect();
        scene.summary = crate::dream::scene_summary(&members);
        scene.scene_embedding = crate::dream::mean_embedding(&members);
        storage.scene_put(ctx, scene).await?;
        rebuilt += 1;
    }
    if rebuilt > 0 {
        let profile = crate::dream::session_profile(ctx, session_id, &scenes);
        storage.profile_put(ctx, &profile).await?;
    }
    Ok(rebuilt)
}

/// Delete each Dream conversation chunk that holds the entity's turn. Its
/// other turns stay searchable as entities until the next run rebuilds it.
async fn delete_chunks(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    gone: &EntityEntry,
) -> anyhow::Result<usize> {
    let Some(turn_id) = crate::dream_pipeline::conversation_turn_id(gone) else {
        return Ok(0);
    };
    let session_id = gone.session_id;
    let document_id = crate::dream_pipeline::semantic_document_id(session_id);
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let producer = storage.document_chunk_id_stream(ctx.clone(), session_id, document_id, tx);
    let consumer = async move {
        let mut deleted = 0;
        while let Some(page) = rx.recv().await {
            for chunk_id in page? {
                let Some(chunk) = storage
                    .document_chunk_get(ctx, session_id, chunk_id)
                    .await?
                else {
                    continue;
                };
                // A chunk that does not say what it was made from is deleted: it can
                // be derived again, and keeping it could keep the text.
                let holds_turn = chunk.metadata["source_message_ids"]
                    .as_array()
                    .is_none_or(|ids| ids.iter().any(|id| id.as_str() == Some(turn_id.as_str())));
                if holds_turn {
                    storage
                        .document_chunk_delete(ctx, session_id, chunk_id)
                        .await?;
                    deleted += 1;
                }
            }
        }
        anyhow::Ok(deleted)
    };
    tokio::join!(producer, consumer).1
}

/// Clear what extraction and indexing wrote from `gone`: index rows that cite
/// one are deleted, facts they alone support are deleted, facts others support
/// lose them as a source, names only they mention are deleted, and their
/// "already extracted" rows go, so a restore extracts them again.
async fn clear_extracted(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    gone: &[Source],
) -> anyhow::Result<usize> {
    let found = FromGone::find(storage, ctx, session_id, gone).await?;
    let cleared =
        found.facts.len() + found.names.len() + found.own_rows.len() + found.indexes.len();
    for id in found.indexes {
        storage.entity_delete(ctx, session_id, id).await?;
    }
    for (row, fact) in found.facts {
        clear_fact(storage, ctx, row, fact, gone).await?;
    }
    if !found.names.is_empty() || !found.own_rows.is_empty() {
        crate::extracted_names::clear(storage, ctx, session_id, gone, found.names).await?;
    }
    // Last: after a crash these rows show that the names are not done.
    for id in found.own_rows {
        delete_row(storage, ctx, session_id, id).await?;
    }
    Ok(cleared)
}

/// An entity that is gone, as the rows made from it name it.
pub(crate) struct Source {
    pub(crate) id: Uuid,
    /// The id the message had in its own conversation, when it is known.
    pub(crate) message_id: Option<String>,
}

impl From<&EntityEntry> for Source {
    fn from(entry: &EntityEntry) -> Self {
        Self {
            id: entry.entity_id,
            message_id: crate::dream_pipeline::source_message_id(entry),
        }
    }
}

impl Source {
    pub(crate) fn is_named(&self, id: &str) -> bool {
        self.message_id.as_deref() == Some(id) || self.id.to_string() == id
    }
}

/// The rows of one session that were made from sources that are gone.
#[derive(Default)]
struct FromGone {
    facts: Vec<(EntityEntry, FactAssertion)>,
    names: Vec<EntityEntry>,
    own_rows: Vec<Uuid>,
    indexes: Vec<Uuid>,
}

impl FromGone {
    async fn find(
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        session_id: Uuid,
        gone: &[Source],
    ) -> anyhow::Result<Self> {
        let mut found = Self::default();
        let mut undecodable = None;
        crate::dream_pipeline::for_each_session_row(storage, ctx, session_id, |row| {
            let id = row.entity_id;
            if let Err(error) = found.take(row, gone) {
                undecodable.get_or_insert(error.context(format!("assertion row {id}")));
            }
        })
        .await?;
        if let Some(error) = undecodable {
            return Err(error.context("cannot tell whether a fact came from the forgotten entity"));
        }
        Ok(found)
    }

    fn take(&mut self, row: EntityEntry, gone: &[Source]) -> anyhow::Result<()> {
        if gone.iter().any(|source| source.id == row.entity_id) {
            return Ok(());
        }
        if crate::dream_pipeline::INDEX_TYPES.contains(&row.entity_type.as_str()) {
            // An index row names every source it holds words of. One about a
            // whole speaker, place or day goes too: the next run writes it
            // again from the sources that are left.
            if names_any(&row.properties, gone) {
                self.indexes.push(row.entity_id);
            }
            return Ok(());
        }
        let cited = row.properties["source_entity_id"].as_str();
        if cited.is_some_and(|id| gone.iter().any(|source| source.id.to_string() == id)) {
            // Both belong to one source; an ontology proposal quotes it.
            if matches!(
                row.entity_type.as_str(),
                EXTRACTION_STATE_ENTITY_TYPE | "ontology_proposal"
            ) {
                self.own_rows.push(row.entity_id);
            } else {
                self.names.push(row);
            }
        } else if let Some(fact) = FactAssertion::from_entity_entry(&row)?
            && gone
                .iter()
                .any(|source| fact.source_ids.contains(&source.id.to_string()))
        {
            self.facts.push((row, fact));
        }
        Ok(())
    }
}

/// Whether `value` holds the id of one of `sources`, as a string or a key.
fn names_any(value: &serde_json::Value, sources: &[Source]) -> bool {
    use serde_json::Value;
    let named = |text: &str| sources.iter().any(|source| source.is_named(text));
    let mut open = vec![value];
    while let Some(value) = open.pop() {
        match value {
            Value::String(text) if named(text) => return true,
            Value::Array(items) => open.extend(items),
            Value::Object(fields) => {
                if fields.keys().any(|key| named(key)) {
                    return true;
                }
                open.extend(fields.values());
            }
            _ => {}
        }
    }
    false
}

/// Take `gone` out of the sources of `fact`, and delete it if none is left.
async fn clear_fact(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mut row: EntityEntry,
    mut fact: FactAssertion,
    gone: &[Source],
) -> anyhow::Result<()> {
    fact.source_ids
        .retain(|id| !gone.iter().any(|source| source.is_named(id)));
    // A fact names each source by its own id and by its id in the conversation.
    // Where the latter is not known, a fact with no other source has only that.
    let unknown = gone.iter().any(|source| source.message_id.is_none());
    let supported = |id: &String| !unknown || Uuid::parse_str(id).is_ok();
    if fact.source_ids.iter().any(supported) {
        row.properties = serde_json::to_value(&fact)?;
        return storage.entity_put(ctx, &row).await;
    }
    delete_row(storage, ctx, row.session_id, row.entity_id).await
}

/// Delete one entity row with all that finds it: its name index row, its
/// locator, its node and every edge on it. Idempotent, and it also removes the
/// empty row that a late edge write leaves in place of a deleted one.
pub(crate) async fn delete_row(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<()> {
    // The row says under which name it is indexed, and deleting the node
    // deletes the row.
    storage
        .entity_index_delete(ctx, session_id, entity_id)
        .await?;
    storage
        .delete_entity_node(ctx, session_id, entity_id)
        .await?;
    storage.entity_delete(ctx, session_id, entity_id).await?;
    Ok(())
}

//! Bounded, explicit source-order conversation import.
//!
//! The caller must serialize writers per (tenant, session, conversation). The
//! read/validate/write sequence is not a database transaction or distributed CAS.
//! A storage failure can leave a prefix; exact same-page replay redoes indexing
//! and repairs either missing temporal direction. No history scan is required.

use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

use crate::context_segment::TemporalEdge;
use crate::storage::Storage;
use crate::transport::{INTERNAL_ERROR, INVALID_PARAMS};
use crate::types::{EntityEntry, EntityScope, TenantContext};

type Result<T> = std::result::Result<T, (i32, String)>;
const MAX_TURNS: usize = 64;
const MAX_SOURCE_BYTES: usize = 1_048_576;
// These IDs are repeated in turn/edge provenance; the page cap alone would
// allow a near-MiB conversation ID to multiply across a whole page.
const MAX_SOURCE_ID_BYTES: usize = 512;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversationPage {
    session_id: Uuid,
    conversation_id: String,
    turns: Vec<SourceTurn>,
    previous_turn_id: Option<Uuid>,
    #[serde(default)]
    options: ConversationOptions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceTurn {
    id: String,
    ordinal: u64,
    role: String,
    content: String,
    timestamp: Option<String>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ConversationOptions {
    pub embed_missing: bool,
    pub embedding_model: Option<String>,
}

impl Default for ConversationOptions {
    fn default() -> Self {
        Self {
            embed_missing: true,
            embedding_model: None,
        }
    }
}

pub(crate) struct PreparedTurn {
    pub id: Uuid,
    pub name: String,
    pub content: String,
    pub properties: Value,
}

pub(crate) struct PreparedPage {
    pub session_id: Uuid,
    pub conversation_id: String,
    pub turns: Vec<PreparedTurn>,
    pub links: Vec<TemporalEdge>,
    pub options: ConversationOptions,
}

fn invalid(message: impl Into<String>) -> (i32, String) {
    (INVALID_PARAMS, message.into())
}

fn storage_error(error: impl std::fmt::Display) -> (i32, String) {
    (
        INTERNAL_ERROR,
        format!("conversation import incomplete (same-page replay may repair): {error}"),
    )
}

// Namespace each component separately: opaque IDs containing delimiters cannot
// alias concatenated identities. Persisted values are still compared exactly;
// UUID hashing is a reference scheme, not proof that collisions cannot occur.
fn conversation_namespace(ctx: &TenantContext, session_id: Uuid, conversation: &str) -> Uuid {
    let tenant = Uuid::new_v5(&ctx.tenant_id, b"ferrosa-memory:conversation:v1");
    let session = Uuid::new_v5(&tenant, session_id.as_bytes());
    Uuid::new_v5(&session, conversation.as_bytes())
}

// Retained turns reserve ordinal slots even if every temporal link is missing.
fn native_id(ctx: &TenantContext, session_id: Uuid, conversation: &str, ordinal: u64) -> Uuid {
    Uuid::new_v5(
        &conversation_namespace(ctx, session_id, conversation),
        &ordinal.to_be_bytes(),
    )
}

// The independent exact-name index prevents a source ID moving to another slot.
fn source_name(ctx: &TenantContext, session_id: Uuid, conversation: &str, source: &str) -> String {
    let source = Uuid::new_v5(
        &conversation_namespace(ctx, session_id, conversation),
        source.as_bytes(),
    );
    format!("conversation-turn:{source}")
}

fn validate_reference(
    row: &EntityEntry,
    ctx: &TenantContext,
    session_id: Uuid,
    conversation: &str,
) -> Result<u64> {
    let source = row.properties["source_turn_id"].as_str();
    let ordinal = row.properties["ordinal"].as_u64();
    if row.tenant_id != ctx.tenant_id
        || row.session_id != session_id
        || row.scope != EntityScope::Session
        || row.entity_type != "conversation_turn"
        || row.properties["conversation_id"].as_str() != Some(conversation)
        || source.is_none_or(|id| {
            id.trim().is_empty()
                || source_name(ctx, session_id, conversation, id) != row.entity_name
        })
        || ordinal
            .is_none_or(|value| native_id(ctx, session_id, conversation, value) != row.entity_id)
    {
        return Err(invalid(
            "turn reference has conflicting source identity or scope",
        ));
    }
    Ok(ordinal.expect("validated ordinal"))
}

async fn check_direction<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    src: Uuid,
    kind: &str,
    expected: Option<Uuid>,
) -> Result<()> {
    let edges = storage
        .temporal_edge_list_from(ctx, session_id, src, kind)
        .await
        .map_err(storage_error)?;
    if edges.len() > 1
        || edges.iter().any(|edge| {
            edge.tenant_id != ctx.tenant_id
                || edge.session_id != session_id
                || edge.src_id != src
                || edge.edge_type != kind
                || Some(edge.dst_id) != expected
        })
    {
        return Err(invalid(format!("conflicting {kind} for turn {src}")));
    }
    Ok(())
}

/// Validate all source records, persisted identities, and affected edge slots
/// before any write. Only the bounded page, its predecessor and optional next
/// neighbor are read; process-local session state is not an idempotency store.
pub(crate) async fn prepare<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    page: ConversationPage,
) -> Result<PreparedPage> {
    if page.conversation_id.trim().is_empty()
        || page.turns.is_empty()
        || page.turns.len() > MAX_TURNS
    {
        return Err(invalid("conversation_id and 1..64 turns are required"));
    }
    if page.conversation_id.len() > MAX_SOURCE_ID_BYTES
        || page
            .turns
            .iter()
            .any(|turn| turn.id.len() > MAX_SOURCE_ID_BYTES)
    {
        return Err(invalid(
            "conversation and turn IDs must not exceed 512 UTF-8 bytes",
        ));
    }
    let source_bytes = page
        .turns
        .iter()
        .try_fold(page.conversation_id.len(), |bytes, turn| {
            [
                turn.id.len(),
                turn.role.len(),
                turn.content.len(),
                turn.timestamp.as_ref().map_or(0, String::len),
                8,
            ]
            .into_iter()
            .try_fold(bytes, usize::checked_add)
        });
    if source_bytes.is_none_or(|bytes| bytes > MAX_SOURCE_BYTES) {
        return Err(invalid("conversation page exceeds 1 MiB source bytes"));
    }
    let mut source_ids = HashSet::with_capacity(page.turns.len());
    let mut expected_ordinal = page.turns[0].ordinal;
    for (index, turn) in page.turns.iter().enumerate() {
        if turn.id.trim().is_empty()
            || turn.content.trim().is_empty()
            || !matches!(turn.role.as_str(), "user" | "assistant" | "system")
            || !source_ids.insert(&turn.id)
            || turn.ordinal != expected_ordinal
        {
            return Err(invalid(
                "turns require unique IDs, nonblank content, user/assistant/system roles and contiguous nonnegative ordinals",
            ));
        }
        if index + 1 < page.turns.len() {
            expected_ordinal = expected_ordinal
                .checked_add(1)
                .ok_or_else(|| invalid("turn ordinal overflow"))?;
        }
    }
    let first_ordinal = page.turns[0].ordinal;
    let predecessor = match page.previous_turn_id {
        Some(id) => {
            let row = storage
                .entity_get_by_id(ctx, page.session_id, id)
                .await
                .map_err(storage_error)?
                .ok_or_else(|| invalid("previous_turn_id not found in this session"))?;
            let ordinal = validate_reference(&row, ctx, page.session_id, &page.conversation_id)?;
            if row.entity_id != id || ordinal.checked_add(1) != Some(first_ordinal) {
                return Err(invalid("previous_turn_id must have the preceding ordinal"));
            }
            Some(row)
        }
        None if first_ordinal == 0 => None,
        None => {
            return Err(invalid(
                "append pages require previous_turn_id; initial pages start at ordinal 0",
            ));
        }
    };
    // Release borrowed source IDs before moving the bounded page's payloads.
    drop(source_ids);
    let mut previous_id = page.previous_turn_id;
    let mut previous_time = predecessor.as_ref().map(|row| row.created_at);
    let mut turns = Vec::with_capacity(page.turns.len());
    let mut links = Vec::with_capacity(page.turns.len() * 2);
    let mut native_ids = HashSet::with_capacity(page.turns.len());
    let mut source_names = HashSet::with_capacity(page.turns.len());
    let now = jiff::Timestamp::now();
    for turn in page.turns {
        let id = native_id(ctx, page.session_id, &page.conversation_id, turn.ordinal);
        let name = source_name(ctx, page.session_id, &page.conversation_id, &turn.id);
        if !native_ids.insert(id)
            || !source_names.insert(name.clone())
            || Some(id) == page.previous_turn_id
        {
            return Err(invalid("native turn identity collision within page"));
        }
        let properties = json!({
            "conversation_id": page.conversation_id,
            "source_turn_id": turn.id,
            "ordinal": turn.ordinal,
            "role": turn.role,
            "timestamp": turn.timestamp,
            "previous_turn_id": previous_id,
        });
        let existing = storage
            .entity_get_by_id(ctx, page.session_id, id)
            .await
            .map_err(storage_error)?;
        let existing_source = storage
            .entity_find_by_exact_name(ctx, page.session_id, &name, "conversation_turn")
            .await
            .map_err(storage_error)?;
        for row in existing.iter().chain(existing_source.iter()) {
            validate_reference(row, ctx, page.session_id, &page.conversation_id)?;
            if row.entity_id != id
                || row.entity_name != name
                || row.context_snippet != turn.content
                || row.properties != properties
            {
                return Err(invalid(format!(
                    "conflicting replay or native identity collision for {id}"
                )));
            }
        }
        // Legacy ingest can move scope; explicit source imports must never do
        // that as a side effect of an identity collision.
        let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        if global != page.session_id
            && storage
                .entity_get_by_id(ctx, global, id)
                .await
                .map_err(storage_error)?
                .is_some()
        {
            return Err(invalid("native turn ID already exists in tenant scope"));
        }
        check_direction(
            storage,
            ctx,
            page.session_id,
            id,
            "previous_turn",
            previous_id,
        )
        .await?;
        let relation_time = existing.as_ref().map(|row| row.created_at).unwrap_or(now);
        if let Some(prev) = previous_id {
            check_direction(storage, ctx, page.session_id, prev, "next_turn", Some(id)).await?;
            for (src_id, edge_type, dst_id, time) in [
                (prev, "next_turn", id, relation_time),
                (id, "previous_turn", prev, previous_time.unwrap_or(now)),
            ] {
                links.push(TemporalEdge {
                    tenant_id: ctx.tenant_id,
                    session_id: page.session_id,
                    src_id,
                    edge_type: edge_type.into(),
                    dst_id,
                    relation_time: time,
                    // One neighbor per direction; source ordinal lives intact
                    // in properties and governs validation, not wall time.
                    ordinal: 0,
                    metadata: json!({"conversation_id": page.conversation_id}).to_string(),
                    created_at: now,
                });
            }
        }
        previous_id = Some(id);
        previous_time = Some(relation_time);
        turns.push(PreparedTurn {
            id,
            name,
            content: turn.content,
            properties,
        });
    }
    // A replay may be a prefix of a conversation already extended by another
    // page. Validate that one neighbor without materializing the history.
    let tail = turns.last().expect("nonempty validated page");
    let next = storage
        .temporal_edge_list_from(ctx, page.session_id, tail.id, "next_turn")
        .await
        .map_err(storage_error)?;
    if next.len() > 1 {
        return Err(invalid("tail has multiple next_turn links"));
    }
    if let Some(edge) = next.first() {
        check_direction(
            storage,
            ctx,
            page.session_id,
            tail.id,
            "next_turn",
            Some(edge.dst_id),
        )
        .await?;
        let neighbor = storage
            .entity_get_by_id(ctx, page.session_id, edge.dst_id)
            .await
            .map_err(storage_error)?
            .ok_or_else(|| invalid("tail next_turn points to missing turn"))?;
        let ordinal = validate_reference(&neighbor, ctx, page.session_id, &page.conversation_id)?;
        if tail.properties["ordinal"]
            .as_u64()
            .and_then(|value| value.checked_add(1))
            != Some(ordinal)
            || neighbor.properties["previous_turn_id"] != json!(tail.id)
        {
            return Err(invalid("tail next_turn has conflicting source order"));
        }
    }
    Ok(PreparedPage {
        session_id: page.session_id,
        conversation_id: page.conversation_id,
        turns,
        links,
        options: page.options,
    })
}

/// Repair missing directions individually, and require an exact persisted
/// readiness receipt for every planned pair. Existing edges are left untouched.
pub(crate) async fn write_links<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    links: &[TemporalEdge],
) -> Result<usize> {
    let mut repaired = 0;
    for link in links {
        let existing = storage
            .temporal_edge_list_from(ctx, session_id, link.src_id, &link.edge_type)
            .await
            .map_err(storage_error)?;
        if existing.is_empty() {
            storage
                .temporal_edge_put(ctx, link)
                .await
                .map_err(storage_error)?;
            repaired += 1;
        }
        let receipt = storage
            .temporal_edge_list_from(ctx, session_id, link.src_id, &link.edge_type)
            .await
            .map_err(storage_error)?;
        if receipt.len() != 1
            || receipt.iter().any(|edge| {
                edge.tenant_id != ctx.tenant_id
                    || edge.session_id != session_id
                    || edge.src_id != link.src_id
                    || edge.edge_type != link.edge_type
                    || edge.dst_id != link.dst_id
            })
        {
            return Err(storage_error(
                "temporal link not visible with expected values",
            ));
        }
    }
    Ok(repaired)
}

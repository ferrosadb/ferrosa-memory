//! Scoped, finite context reads over native source rows. No source text is cut.
//! The budget is a UTF-8 byte estimate, not provider token telemetry or serialized
//! request admission. Legacy specialized readers retain their existing behavior.

use std::collections::HashSet;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::context_segment::ContextSegment;
use crate::storage::Storage;
use crate::transport::{INTERNAL_ERROR, INVALID_PARAMS};
use crate::types::{DocumentChunk, EntityEntry, EntityScope, TenantContext};

type Result<T> = std::result::Result<T, (i32, String)>;

pub(crate) const MAX_NEIGHBORS: u64 = 20;
pub(crate) const MAX_TOKENS: u64 = 100_000;

fn invalid(message: &str) -> (i32, String) {
    (INVALID_PARAMS, message.into())
}

fn storage_error(error: impl std::fmt::Display) -> (i32, String) {
    (
        INTERNAL_ERROR,
        format!("context storage read failed: {error}"),
    )
}

fn limit(args: &Value, key: &str, default: u64, min: u64, max: u64) -> Result<u64> {
    let value = match args.get(key) {
        None => default,
        Some(value) => value
            .as_u64()
            .ok_or_else(|| invalid("context limits must be integers"))?,
    };
    if !(min..=max).contains(&value) {
        return Err(invalid("context limit outside advertised bounds"));
    }
    Ok(value)
}

enum Source {
    Turn(EntityEntry),
    Chunk(DocumentChunk),
    Segment(ContextSegment),
}

impl Source {
    fn id(&self) -> Uuid {
        match self {
            Self::Turn(row) => row.entity_id,
            Self::Chunk(row) => row.chunk_id,
            Self::Segment(row) => row.segment_id,
        }
    }

    fn ordinal(&self) -> Option<u64> {
        match self {
            Self::Turn(row) => row.properties["ordinal"].as_u64(),
            Self::Chunk(row) => u64::try_from(row.ordinal).ok(),
            Self::Segment(row) => u64::try_from(row.segment_index).ok(),
        }
    }

    fn scoped(&self, ctx: &TenantContext, session: Uuid, id: Uuid) -> bool {
        let (tenant, stored_session, valid) = match self {
            Self::Turn(row) => (
                row.tenant_id,
                row.session_id,
                row.scope == EntityScope::Session
                    && row.entity_type == "conversation_turn"
                    && row.properties["conversation_id"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                    && row.properties["source_turn_id"]
                        .as_str()
                        .is_some_and(|s| !s.trim().is_empty())
                    && matches!(
                        row.properties["role"].as_str(),
                        Some("user" | "assistant" | "system")
                    ),
            ),
            Self::Chunk(row) => (
                row.tenant_id,
                row.session_id,
                !row.source_doc_id.trim().is_empty(),
            ),
            Self::Segment(row) => (
                row.tenant_id,
                row.session_id,
                !row.conversation_id.trim().is_empty()
                    && row.start_turn >= 0
                    && row.end_turn >= row.start_turn,
            ),
        };
        tenant == ctx.tenant_id
            && stored_session == session
            && self.id() == id
            && self.ordinal().is_some()
            && valid
    }

    fn follows(&self, current: &Self, forward: bool) -> bool {
        let same_source = match (self, current) {
            (Self::Turn(a), Self::Turn(b)) => {
                a.properties["conversation_id"] == b.properties["conversation_id"]
            }
            (Self::Chunk(a), Self::Chunk(b)) => {
                a.document_id == b.document_id && a.source_doc_id == b.source_doc_id
            }
            (Self::Segment(a), Self::Segment(b)) => {
                a.conversation_id == b.conversation_id && a.source_session == b.source_session
            }
            _ => false,
        };
        let (left, right) = if forward {
            (current.ordinal(), self.ordinal())
        } else {
            (self.ordinal(), current.ordinal())
        };
        same_source
            && left
                .and_then(|n| n.checked_add(1))
                .is_some_and(|n| Some(n) == right)
    }

    fn text(&self) -> &str {
        match self {
            Self::Turn(row) => &row.context_snippet,
            Self::Chunk(row) => &row.content,
            Self::Segment(row) => &row.segment_text,
        }
    }

    fn cost(&self) -> u64 {
        (self.text().len() as u64).div_ceil(4).max(1)
    }

    // Explicit projection excludes unvalidated neighbor IDs, arbitrary metadata,
    // embeddings and summaries. Provenance and original content are retained.
    fn into_item(self) -> Value {
        match self {
            Self::Turn(row) => json!({
                "id": row.entity_id, "content": row.context_snippet,
                "conversation_id": row.properties["conversation_id"],
                "source_turn_id": row.properties["source_turn_id"],
                "ordinal": row.properties["ordinal"], "role": row.properties["role"],
                "timestamp": row.properties["timestamp"],
            }),
            Self::Chunk(row) => json!({
                "id": row.chunk_id, "content": row.content, "document_id": row.document_id,
                "source_doc_id": row.source_doc_id, "ordinal": row.ordinal,
                "title": row.title, "section_path": row.section_path, "semantic_kind": row.semantic_kind,
            }),
            Self::Segment(row) => json!({
                "id": row.segment_id, "content": row.segment_text,
                "conversation_id": row.conversation_id, "source_session": row.source_session,
                "source_fold_id": row.source_fold_id, "segment_index": row.segment_index,
                "start_turn": row.start_turn, "end_turn": row.end_turn,
                "start_time": row.start_time, "end_time": row.end_time,
            }),
        }
    }

    async fn load_like<S: Storage>(
        &self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
        id: Uuid,
    ) -> Result<Option<Self>> {
        match self {
            Self::Turn(_) => storage
                .entity_get_by_id(ctx, session, id)
                .await
                .map(|r| r.map(Self::Turn)),
            Self::Chunk(_) => storage
                .document_chunk_get(ctx, session, id)
                .await
                .map(|r| r.map(Self::Chunk)),
            Self::Segment(_) => storage
                .context_segment_get(ctx, session, id)
                .await
                .map(|r| r.map(Self::Segment)),
        }
        .map_err(storage_error)
    }

    async fn neighbor<S: Storage>(
        &self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
        forward: bool,
    ) -> Result<Neighbor> {
        let kind = match self {
            Self::Chunk(row) => {
                return Ok(
                    match if forward {
                        row.next_chunk_id
                    } else {
                        row.prev_chunk_id
                    } {
                        Some(id) => Neighbor::Id(id),
                        None => Neighbor::End,
                    },
                );
            }
            Self::Turn(_) => {
                if forward {
                    "next_turn"
                } else {
                    "previous_turn"
                }
            }
            Self::Segment(_) => {
                if forward {
                    "next_context_segment"
                } else {
                    "previous_context_segment"
                }
            }
        };
        let edges = storage
            .temporal_edge_list_from(ctx, session, self.id(), kind)
            .await
            .map_err(storage_error)?;
        // The native API returns a partition vector; never process an unbounded
        // fanout or choose an arbitrary first candidate from a corrupt slot.
        if edges.len() > 1 {
            return Ok(Neighbor::Broken);
        }
        match edges.first() {
            None => Ok(Neighbor::End),
            Some(edge)
                if edge.tenant_id == ctx.tenant_id
                    && edge.session_id == session
                    && edge.src_id == self.id()
                    && edge.edge_type == kind =>
            {
                Ok(Neighbor::Id(edge.dst_id))
            }
            _ => Ok(Neighbor::Broken),
        }
    }
}

enum Neighbor {
    End,
    Id(Uuid),
    Broken,
}

/// Verify a final search anchor with one typed read in the configured session.
/// Never traverse neighbors or interpret source text to construct a hint.
pub(crate) async fn hint_eligible<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    id: Uuid,
    result_type: &str,
) -> Result<bool> {
    let anchor = match result_type {
        "entity" => storage
            .entity_get_by_id(ctx, session, id)
            .await
            .map(|row| row.map(Source::Turn)),
        "document_chunk" => storage
            .document_chunk_get(ctx, session, id)
            .await
            .map(|row| row.map(Source::Chunk)),
        "context_segment" => storage
            .context_segment_get(ctx, session, id)
            .await
            .map(|row| row.map(Source::Segment)),
        _ => return Ok(false),
    }
    .map_err(storage_error)?;
    Ok(anchor.is_some_and(|row| row.scoped(ctx, session, id) && row.cost() <= 8000))
}

struct Side {
    rows: Vec<Source>,
    more: bool,
    broken: bool,
}

struct WalkScope<'a, S> {
    storage: &'a S,
    ctx: &'a TenantContext,
    session: Uuid,
}

async fn walk<S: Storage>(
    scope: &WalkScope<'_, S>,
    anchor: &Source,
    forward: bool,
    count: u64,
    visited: &mut HashSet<Uuid>,
    tokens: &mut u64,
    budget: u64,
) -> Result<Side> {
    let WalkScope {
        storage,
        ctx,
        session,
    } = *scope;
    let mut side = Side {
        rows: Vec::new(),
        more: false,
        broken: false,
    };
    // One extra bounded endpoint check distinguishes a complete window from a
    // count boundary without emitting an unvalidated continuation handle.
    for hop in 0..=count {
        let current = side.rows.last().unwrap_or(anchor);
        let id = match current.neighbor(storage, ctx, session, forward).await? {
            Neighbor::End => break,
            Neighbor::Broken => {
                side.broken = true;
                break;
            }
            Neighbor::Id(id) => id,
        };
        if visited.contains(&id) {
            side.broken = true;
            break;
        }
        let Some(row) = current.load_like(storage, ctx, session, id).await? else {
            side.broken = true;
            break;
        };
        if !row.scoped(ctx, session, id) || !row.follows(current, forward) {
            side.broken = true;
            break;
        }
        // Admit whole validated rows nearest first against the shared budget.
        // Stop at the first omitted row without loading the rest of this side.
        let cost = row.cost();
        if hop == count || *tokens + cost > budget {
            side.more = true;
            break;
        }
        *tokens += cost;
        visited.insert(id);
        side.rows.push(row);
    }
    Ok(side)
}

/// Read a UUID in the configured original session, without locator scope
/// inference, scans, providers, or writes. Dispatch owns MCP envelope metadata.
///
/// Public arguments are only `id`, `prev`, `next`, and `max_tokens`. After
/// model-facing schema validation, trusted transport may attach `session_id`
/// and `tenant_id`. These reserved fields must match server context exactly;
/// they never select scope. All other extra fields are rejected without echoing
/// caller-controlled keys or values into the error.
pub(crate) async fn lookup<S: Storage>(
    storage: &S,
    ctx: &TenantContext,
    configured_session: Option<Uuid>,
    args: Value,
) -> Result<Value> {
    let session = configured_session
        .ok_or_else(|| invalid("context requires a configured server session"))?;
    let fields = args
        .as_object()
        .ok_or_else(|| invalid("invalid context arguments"))?;
    for (key, value) in fields {
        match key.as_str() {
            "id" | "prev" | "next" | "max_tokens" => {}
            "session_id" | "tenant_id" => {
                let expected = if key == "session_id" {
                    session
                } else {
                    ctx.tenant_id
                };
                let supplied = value.as_str().and_then(|value| Uuid::parse_str(value).ok());
                if supplied != Some(expected) {
                    return Err(invalid("invalid context arguments"));
                }
            }
            _ => return Err(invalid("invalid context arguments")),
        }
    }
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| invalid("context requires a native UUID id"))?;
    let prev = limit(&args, "prev", 1, 0, MAX_NEIGHBORS)?;
    let next = limit(&args, "next", 1, 0, MAX_NEIGHBORS)?;
    let budget = limit(&args, "max_tokens", 8000, 1, MAX_TOKENS)?;
    let anchor = if let Some(row) = storage
        .entity_get_by_id(ctx, session, id)
        .await
        .map_err(storage_error)?
    {
        Source::Turn(row)
    } else if let Some(row) = storage
        .document_chunk_get(ctx, session, id)
        .await
        .map_err(storage_error)?
    {
        Source::Chunk(row)
    } else if let Some(row) = storage
        .context_segment_get(ctx, session, id)
        .await
        .map_err(storage_error)?
    {
        Source::Segment(row)
    } else {
        return Err(invalid(
            "context anchor not found in authenticated tenant and configured session",
        ));
    };
    if !anchor.scoped(ctx, session, id) {
        return Err(invalid(
            "context anchor has invalid source identity or scope",
        ));
    }
    let mut tokens = anchor.cost();
    if tokens > budget {
        return Err(invalid("context anchor exceeds max_tokens estimate budget"));
    }
    let mut visited = HashSet::from([id]);
    let scope = WalkScope {
        storage,
        ctx,
        session,
    };
    let mut before = walk(
        &scope,
        &anchor,
        false,
        prev,
        &mut visited,
        &mut tokens,
        budget,
    )
    .await?;
    let after = walk(
        &scope,
        &anchor,
        true,
        next,
        &mut visited,
        &mut tokens,
        budget,
    )
    .await?;
    before.rows.reverse();
    let mut items: Vec<_> = before.rows.into_iter().map(Source::into_item).collect();
    items.push(anchor.into_item());
    items.extend(after.rows.into_iter().map(Source::into_item));
    let corrupt = before.broken || after.broken;
    Ok(json!({
        "items": items, "has_more_prev": before.more, "has_more_next": after.more,
        "truncated": corrupt || before.more || after.more,
        "warnings": if corrupt { vec!["Malformed or cyclic context neighbor omitted"] } else { vec![] },
        "token_count": tokens, "token_estimate": "sum of ceil(original UTF-8 source bytes / 4), minimum 1 per item; not model tokens or serialized input admission",
    }))
}

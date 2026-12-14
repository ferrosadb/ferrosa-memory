//! Moving entities between storage scopes: a session's partition and the
//! tenant's global partition (visible to every session of the tenant).
//!
//! Promotion (`to = Tenant`) and demotion (`to = Session`) are moves, not
//! copies: an entity has one identity and lives in exactly one partition. Its
//! typed edges follow by one rule — an edge lives in the narrowest partition
//! that can see both of its ends. So when an entity moves to the tenant
//! partition, an edge whose other end is already tenant-scoped (or moves in the
//! same call) moves with it, and an edge to an entity that stays session-scoped
//! stays in the session, where both ends are visible.
//!
//! A move is idempotent and resumable: writes go to the target first and are
//! read back, and only then is the source deleted. A crash in between leaves the
//! entity in both partitions; re-running the move finishes it.
//!
//! Edge writes go through `Storage::typed_edge_put` / `typed_edge_delete`, the
//! graph-owned path, never direct CQL.

use crate::scope::tenant_global_session_uuid;
use crate::storage::Storage;
use crate::types::{EntityScope, TenantContext, TypedEdge};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetScope {
    /// The caller's session partition.
    Session,
    /// The tenant's global partition, visible to every session of the tenant.
    Tenant,
}

impl TargetScope {
    /// Parse the wire value. `server` is reserved and refused until it has a design.
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "session" => Ok(Self::Session),
            "tenant" => Ok(Self::Tenant),
            "server" => Err(
                "scope `server` (visible to every tenant) is not implemented; use `tenant`".into(),
            ),
            other => Err(format!(
                "unknown scope `{other}`; expected session or tenant"
            )),
        }
    }

    pub fn as_entity_scope(self) -> EntityScope {
        match self {
            Self::Session => EntityScope::Session,
            Self::Tenant => EntityScope::Global,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveStatus {
    Moved,
    AlreadyInScope,
    NotFound,
    Failed,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct MoveOutcome {
    pub entity_id: String,
    pub status: MoveStatus,
    pub edges_moved: usize,
    pub edges_kept: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Move `entity_ids` into `to`, relative to the caller's session.
pub async fn move_entities<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    caller_session: Uuid,
    entity_ids: &[Uuid],
    to: TargetScope,
) -> anyhow::Result<Vec<MoveOutcome>> {
    let global = tenant_global_session_uuid(ctx.tenant_id);
    let (from_session, to_session) = match to {
        TargetScope::Tenant => (caller_session, global),
        TargetScope::Session => (global, caller_session),
    };
    let batch: BTreeSet<Uuid> = entity_ids.iter().copied().collect();
    // Whether an entity is (or will be, after this call) in the global partition.
    let mut in_global: BTreeMap<Uuid, bool> = BTreeMap::new();
    let mut outcomes = Vec::with_capacity(entity_ids.len());
    let mut seen = BTreeSet::new();
    for &id in entity_ids {
        if !seen.insert(id) {
            continue;
        }
        let outcome = move_one(
            storage,
            ctx,
            id,
            from_session,
            to_session,
            to,
            &batch,
            &mut in_global,
        )
        .await;
        outcomes.push(match outcome {
            Ok(o) => o,
            Err(error) => MoveOutcome {
                entity_id: id.to_string(),
                status: MoveStatus::Failed,
                edges_moved: 0,
                edges_kept: 0,
                reason: Some(format!("{error:#}")),
            },
        });
    }
    Ok(outcomes)
}

#[allow(clippy::too_many_arguments)]
async fn move_one<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    id: Uuid,
    from_session: Uuid,
    to_session: Uuid,
    to: TargetScope,
    batch: &BTreeSet<Uuid>,
    in_global: &mut BTreeMap<Uuid, bool>,
) -> anyhow::Result<MoveOutcome> {
    let source = storage.entity_get_by_id(ctx, from_session, id).await?;
    let target = storage.entity_get_by_id(ctx, to_session, id).await?;
    let Some(source) = source else {
        let status = if target.is_some() {
            MoveStatus::AlreadyInScope
        } else {
            MoveStatus::NotFound
        };
        return Ok(MoveOutcome {
            entity_id: id.to_string(),
            status,
            edges_moved: 0,
            edges_kept: 0,
            reason: None,
        });
    };
    // Target first. When an interrupted earlier move left a target copy, the
    // newer of the two wins, so a resumed move never regresses an update.
    let mut entry = match target {
        Some(existing)
            if existing.updated_at.unwrap_or(existing.created_at)
                > source.updated_at.unwrap_or(source.created_at) =>
        {
            existing
        }
        _ => source.clone(),
    };
    entry.session_id = to_session;
    entry.scope = to.as_entity_scope();
    if to == TargetScope::Tenant {
        entry.ingested_by_session = entry.ingested_by_session.or(Some(from_session));
    }
    entry.updated_at = Some(jiff::Timestamp::now());
    storage.entity_put(ctx, &entry).await?;
    if storage
        .entity_get_by_id(ctx, to_session, id)
        .await?
        .is_none()
    {
        anyhow::bail!(
            "entity row not visible in the target partition after write; the source is left in place"
        );
    }
    in_global.insert(id, to == TargetScope::Tenant);

    let mut edges: Vec<TypedEdge> = storage.typed_edge_list_from(ctx, from_session, id).await?;
    edges.extend(storage.typed_edge_list_to(ctx, from_session, id).await?);
    let (mut moved, mut kept) = (0, 0);
    let mut done = BTreeSet::new();
    for edge in edges {
        let key = (edge.src_id, edge.edge_type.clone(), edge.dst_id);
        if !done.insert(key) {
            continue; // a self-edge appears in both lists
        }
        let other = if edge.src_id == id {
            edge.dst_id
        } else {
            edge.src_id
        };
        let follows = match to {
            // To the tenant: only when the other end is (or becomes) tenant-scoped.
            TargetScope::Tenant => {
                other == id
                    || batch.contains(&other)
                    || is_global(storage, ctx, other, in_global).await?
            }
            // Back to a session: a global edge always has both ends global, so it
            // must leave the global partition with this entity.
            TargetScope::Session => true,
        };
        if !follows {
            kept += 1;
            continue;
        }
        let mut moved_edge = edge.clone();
        moved_edge.session_id = to_session;
        storage.typed_edge_put(ctx, &moved_edge).await?;
        storage
            .typed_edge_delete(ctx, from_session, edge.src_id, &edge.edge_type, edge.dst_id)
            .await?;
        moved += 1;
    }
    storage.entity_delete(ctx, from_session, id).await?;
    Ok(MoveOutcome {
        entity_id: id.to_string(),
        status: MoveStatus::Moved,
        edges_moved: moved,
        edges_kept: kept,
        reason: None,
    })
}

async fn is_global<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    id: Uuid,
    cache: &mut BTreeMap<Uuid, bool>,
) -> anyhow::Result<bool> {
    if let Some(v) = cache.get(&id) {
        return Ok(*v);
    }
    let found = storage
        .entity_get_by_id(ctx, tenant_global_session_uuid(ctx.tenant_id), id)
        .await?
        .is_some();
    cache.insert(id, found);
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use crate::types::{EntityEntry, MemoryState};

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::from_u128(7),
            session_origin: "test".into(),
        }
    }

    fn entity(session: Uuid, id: Uuid, name: &str) -> EntityEntry {
        let now = jiff::Timestamp::now();
        EntityEntry {
            tenant_id: ctx().tenant_id,
            entity_id: id,
            session_id: session,
            entity_name: name.into(),
            entity_type: "concept".into(),
            source_fold_id: None,
            context_snippet: format!("{name} context"),
            entity_embedding: None,
            confidence: 1.0,
            state: MemoryState::Active,
            created_at: now,
            description: None,
            description_embedding: None,
            tags: vec![],
            properties: serde_json::json!({}),
            content_hash: None,
            updated_at: Some(now),
            scope: EntityScope::Session,
            ingested_by_session: None,
        }
    }

    fn edge(session: Uuid, src: Uuid, dst: Uuid, kind: &str) -> TypedEdge {
        TypedEdge {
            tenant_id: ctx().tenant_id,
            session_id: session,
            src_id: src,
            edge_type: kind.into(),
            dst_id: dst,
            weight: 1.0,
            metadata: None,
            created_at: jiff::Timestamp::now(),
        }
    }

    async fn setup() -> (MockStorage, Uuid, [Uuid; 3]) {
        let store = MockStorage::new();
        let session = Uuid::from_u128(1);
        let ids = [
            Uuid::from_u128(10),
            Uuid::from_u128(11),
            Uuid::from_u128(12),
        ];
        for (id, name) in ids.iter().zip(["account", "vm", "note"]) {
            store
                .entity_put(&ctx(), &entity(session, *id, name))
                .await
                .expect("put");
        }
        // vm -> account (both promoted below), note -> vm (note stays in the session)
        store
            .typed_edge_put(&ctx(), &edge(session, ids[1], ids[0], "depends_on"))
            .await
            .expect("edge");
        store
            .typed_edge_put(&ctx(), &edge(session, ids[2], ids[1], "related_to"))
            .await
            .expect("edge");
        (store, session, ids)
    }

    #[tokio::test]
    async fn promotion_moves_the_entity_and_only_edges_whose_other_end_is_tenant_scoped() {
        let (store, session, [account, vm, note]) = setup().await;
        let global = tenant_global_session_uuid(ctx().tenant_id);
        let out = move_entities(&store, &ctx(), session, &[account, vm], TargetScope::Tenant)
            .await
            .expect("move");
        assert!(out.iter().all(|o| o.status == MoveStatus::Moved), "{out:?}");
        for id in [account, vm] {
            let row = store
                .entity_get_by_id(&ctx(), global, id)
                .await
                .expect("get")
                .expect("in global");
            assert_eq!(row.scope, EntityScope::Global);
            assert_eq!(
                row.ingested_by_session,
                Some(session),
                "provenance keeps the originating session"
            );
            assert!(
                store
                    .entity_get_by_id(&ctx(), session, id)
                    .await
                    .expect("get")
                    .is_none(),
                "moved, not copied"
            );
        }
        let global_edges = store
            .typed_edge_list_from(&ctx(), global, vm)
            .await
            .expect("edges");
        assert_eq!(
            global_edges.len(),
            1,
            "vm -> account: both ends now tenant-scoped"
        );
        let session_edges = store
            .typed_edge_list_from(&ctx(), session, note)
            .await
            .expect("edges");
        assert_eq!(
            session_edges.len(),
            1,
            "note -> vm stays where both ends are visible"
        );
        assert!(
            store
                .entity_get_by_id(&ctx(), session, note)
                .await
                .expect("get")
                .is_some()
        );
    }

    #[tokio::test]
    async fn promoting_twice_is_a_no_op_and_unknown_ids_are_reported() {
        let (store, session, [account, _, _]) = setup().await;
        move_entities(&store, &ctx(), session, &[account], TargetScope::Tenant)
            .await
            .expect("first");
        let again = move_entities(
            &store,
            &ctx(),
            session,
            &[account, Uuid::from_u128(99)],
            TargetScope::Tenant,
        )
        .await
        .expect("second");
        assert_eq!(again[0].status, MoveStatus::AlreadyInScope);
        assert_eq!(again[1].status, MoveStatus::NotFound);
    }

    #[tokio::test]
    async fn demotion_moves_back_into_the_callers_session_with_its_edges() {
        let (store, session, [account, vm, _]) = setup().await;
        let global = tenant_global_session_uuid(ctx().tenant_id);
        move_entities(&store, &ctx(), session, &[account, vm], TargetScope::Tenant)
            .await
            .expect("promote");
        let out = move_entities(&store, &ctx(), session, &[vm], TargetScope::Session)
            .await
            .expect("demote");
        assert_eq!(out[0].status, MoveStatus::Moved);
        assert_eq!(out[0].edges_moved, 1);
        let row = store
            .entity_get_by_id(&ctx(), session, vm)
            .await
            .expect("get")
            .expect("back in session");
        assert_eq!(row.scope, EntityScope::Session);
        assert!(
            store
                .typed_edge_list_from(&ctx(), global, vm)
                .await
                .expect("edges")
                .is_empty(),
            "no global edge to a session entity"
        );
        assert_eq!(
            store
                .typed_edge_list_from(&ctx(), session, vm)
                .await
                .expect("edges")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn an_interrupted_move_is_finished_by_running_it_again() {
        let (store, session, [account, _, _]) = setup().await;
        let global = tenant_global_session_uuid(ctx().tenant_id);
        // Simulate a crash after the target write: the entity is in both partitions.
        let mut copy = entity(global, account, "account");
        copy.scope = EntityScope::Global;
        store.entity_put(&ctx(), &copy).await.expect("put");
        let out = move_entities(&store, &ctx(), session, &[account], TargetScope::Tenant)
            .await
            .expect("resume");
        assert_eq!(out[0].status, MoveStatus::Moved);
        assert!(
            store
                .entity_get_by_id(&ctx(), session, account)
                .await
                .expect("get")
                .is_none()
        );
        assert!(
            store
                .entity_get_by_id(&ctx(), global, account)
                .await
                .expect("get")
                .is_some()
        );
    }

    #[test]
    fn server_scope_is_refused_until_designed() {
        assert!(
            TargetScope::parse("server")
                .expect_err("refused")
                .contains("not implemented")
        );
        assert_eq!(TargetScope::parse("tenant"), Ok(TargetScope::Tenant));
    }
}

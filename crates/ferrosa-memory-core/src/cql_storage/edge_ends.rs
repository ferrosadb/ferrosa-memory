// Uses the scylla 0.15 LegacySession API, as the storage this extends does.
//! Typed edges whose ends live in different partitions.
//!
//! An entity of a shared type (decision, concept, pattern, ...) is stored under
//! the tenant's global session, every other one under the session that wrote it.
//! A `typed_edges` row carries one session of its own and only the *ids* of its
//! ends, while the graph addresses an end by its full key. Naming an end by the
//! edge's session when its row is elsewhere makes `MERGE` write a second, empty
//! `entity_store` row, and makes `MATCH` find nothing.
//!
//! So each end is looked up here, by primary key, before the graph is asked.
//! The methods take the graph client because the serving path holds its own.
//!
//! Empty rows from before this module are left where they are. No read prefers
//! one to the entity's real row.
//!
//! The graph reaches an edge through its source. For one whose source is gone,
//! deleting writes the source's key back for as long as the graph needs it.

use super::*;
use crate::graph::{EdgeEnd, GraphClient};

impl CqlStorage {
    /// Write `edge`, joining its ends where their rows are.
    pub async fn put_typed_edge_through(
        &self,
        graph: &GraphClient,
        ctx: &TenantContext,
        edge: &TypedEdge,
    ) -> anyhow::Result<()> {
        let src = self.end_or_placeholder(ctx, edge, edge.src_id).await?;
        let dst = self.end_or_placeholder(ctx, edge, edge.dst_id).await?;
        graph
            .put_typed_edge_between(ctx.tenant_id, edge, src, dst)
            .await
    }

    /// Delete one typed edge, whether or not its ends are still stored. `false`
    /// when there is no such edge.
    pub async fn delete_typed_edge_through(
        &self,
        graph: &GraphClient,
        ctx: &TenantContext,
        session_id: Uuid,
        src_id: Uuid,
        edge_type: &str,
        dst_id: Uuid,
    ) -> anyhow::Result<bool> {
        let exists = self
            .typed_edge_list_from(ctx, session_id, src_id)
            .await?
            .into_iter()
            .any(|edge| edge.dst_id == dst_id && edge.edge_type == edge_type);
        if !exists {
            return Ok(false);
        }
        // Before the lookup, so that an entity stored after it is newer.
        let now = jiff::Timestamp::now().as_microsecond();
        if let Some(src) = self.edge_end(ctx, session_id, src_id).await? {
            graph
                .delete_typed_edge(ctx.tenant_id, session_id, src, edge_type, dst_id)
                .await?;
            return Ok(true);
        }
        let src = EdgeEnd {
            session_id,
            entity_id: src_id,
        };
        self.write_empty_row(ctx, src, now).await?;
        let deleted = graph
            .delete_typed_edge(ctx.tenant_id, session_id, src, edge_type, dst_id)
            .await;
        self.delete_empty_row(ctx, src, now).await?;
        deleted?;
        Ok(true)
    }

    /// Write a row with nothing but its key for an entity that is not stored,
    /// as of `at` (microseconds).
    async fn write_empty_row(
        &self,
        ctx: &TenantContext,
        end: EdgeEnd,
        at: i64,
    ) -> anyhow::Result<()> {
        self.typed_session()
            .query_unpaged(
                format!(
                    "INSERT INTO {}.entity_store (tenant_id, session_id, entity_id) \
                     VALUES (?, ?, ?) USING TIMESTAMP {at}",
                    self.keyspace
                ),
                (ctx.tenant_id, end.session_id, end.entity_id),
            )
            .await?;
        Ok(())
    }

    /// Delete what [`Self::write_empty_row`] wrote with the same `at`. An
    /// entity stored under that key since then is newer, and stays.
    async fn delete_empty_row(
        &self,
        ctx: &TenantContext,
        end: EdgeEnd,
        at: i64,
    ) -> anyhow::Result<()> {
        self.typed_session()
            .query_unpaged(
                format!(
                    "DELETE FROM {}.entity_store USING TIMESTAMP {at} \
                     WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                    self.keyspace
                ),
                (ctx.tenant_id, end.session_id, end.entity_id),
            )
            .await?;
        Ok(())
    }

    /// Mark or unmark every edge of an entity in its own session, including
    /// those whose other end is in another one. See
    /// [`GraphClient::set_entity_edges_retracted`].
    pub async fn set_entity_edges_retracted_through(
        &self,
        graph: &GraphClient,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<()> {
        graph
            .set_entity_edges_retracted(ctx.tenant_id, session_id, entity_id, mark)
            .await?;
        // The graph finds a source only in the session it is told to look in, so
        // inbound edges from elsewhere still carry the old mark.
        for (src_id, edge_type) in self
            .inbound_edges_not_marked(ctx, session_id, entity_id, mark)
            .await?
        {
            let Some(src) = self.edge_end(ctx, session_id, src_id).await? else {
                tracing::warn!(%session_id, %src_id, dst_id = %entity_id, edge_type,
                    "typed edge keeps its retract mark: its source entity is not stored");
                continue;
            };
            graph
                .set_inbound_edge_retracted(
                    ctx.tenant_id,
                    session_id,
                    src,
                    &edge_type,
                    entity_id,
                    mark,
                )
                .await?;
        }
        Ok(())
    }

    /// The `(src_id, edge_type)` of the edges into `dst_id` whose target mark is
    /// not `mark`.
    async fn inbound_edges_not_marked(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        dst_id: Uuid,
        mark: Option<Uuid>,
    ) -> anyhow::Result<Vec<(Uuid, String)>> {
        let mut rows = self
            .typed_session()
            .query_iter(
                format!(
                    "SELECT src_id, edge_type, dst_retracted_by FROM {}.typed_edges \
                     WHERE tenant_id = ? AND session_id = ? AND dst_id = ? ALLOW FILTERING",
                    self.keyspace
                ),
                (ctx.tenant_id, session_id, dst_id),
            )
            .await?
            .rows_stream::<(Uuid, String, Option<Uuid>)>()?;
        let mut unmarked = Vec::new();
        while let Some(row) = rows.next().await {
            let (src_id, edge_type, marked_by) = row?;
            if marked_by != mark {
                unmarked.push((src_id, edge_type));
            }
        }
        Ok(unmarked)
    }

    /// Where an end of `edge` is stored; its own session if it is not, where the
    /// graph then writes a placeholder. An edge may be written before its ends.
    async fn end_or_placeholder(
        &self,
        ctx: &TenantContext,
        edge: &TypedEdge,
        entity_id: Uuid,
    ) -> anyhow::Result<EdgeEnd> {
        if let Some(end) = self.edge_end(ctx, edge.session_id, entity_id).await? {
            return Ok(end);
        }
        tracing::warn!(session_id = %edge.session_id, %entity_id, edge_type = %edge.edge_type,
            "typed edge names an entity that is not stored; the graph writes a placeholder");
        Ok(EdgeEnd {
            session_id: edge.session_id,
            entity_id,
        })
    }

    /// Where an end of an edge in `edge_session` is stored: in that session, or
    /// else wherever the entity is. `None` when the tenant has no such entity.
    async fn edge_end(
        &self,
        ctx: &TenantContext,
        edge_session: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<EdgeEnd>> {
        let session_id = if self.entity_is_named(ctx, edge_session, entity_id).await? {
            Some(edge_session)
        } else {
            self.entity_located_session(ctx, entity_id).await?
        };
        Ok(session_id.map(|session_id| EdgeEnd {
            session_id,
            entity_id,
        }))
    }

    /// The session holding an entity's real row, by point reads: the shared one,
    /// then those the locator lists.
    pub(super) async fn entity_located_session(
        &self,
        ctx: &TenantContext,
        entity_id: Uuid,
    ) -> anyhow::Result<Option<Uuid>> {
        let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        if self.entity_is_named(ctx, global, entity_id).await? {
            return Ok(Some(global));
        }
        for location in self.item_locate(ctx, entity_id).await? {
            if location.kind == ItemKind::Entity
                && location.session_id != global
                && self
                    .entity_is_named(ctx, location.session_id, entity_id)
                    .await?
            {
                return Ok(Some(location.session_id));
            }
        }
        Ok(None)
    }

    /// Whether this row is an entity and not the placeholder of an edge end,
    /// which has nothing but its key.
    async fn entity_is_named(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        entity_id: Uuid,
    ) -> anyhow::Result<bool> {
        let row = self
            .typed_session()
            .query_unpaged(
                format!(
                    "SELECT entity_name FROM {}.entity_store \
                     WHERE tenant_id = ? AND session_id = ? AND entity_id = ?",
                    self.keyspace
                ),
                (ctx.tenant_id, session_id, entity_id),
            )
            .await?
            .into_rows_result()?
            .maybe_first_row::<(Option<String>,)>()?;
        Ok(row.is_some_and(|(name,)| name.is_some()))
    }
}

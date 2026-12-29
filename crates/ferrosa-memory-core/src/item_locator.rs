//! Resolve a stored item by its id alone.
//!
//! Every kind of row `search` returns — entities, document chunks, context
//! segments, folds, scenes, foresight facts, session profiles — is partitioned
//! by `(tenant_id, session_id)` (profiles by the session alone). The session is an internal placement detail: a
//! caller holding an id from `search` never has it and must never be asked for
//! it. The item locator (migration 075) maps `(tenant_id, item_id)` to the
//! partitions the id is stored in, so every by-id read here is one locator
//! partition read followed by one primary-key read.

use uuid::Uuid;

use crate::cql_storage::cql_ts_value;
use crate::storage::Storage;
use crate::types::{EntityEntry, ItemKind, ItemLocation, TenantContext};

/// The locator insert, bound as `(tenant_id, item_id, session_id, item_kind,
/// located_at)`. Every writer of a located table — the storage layer, the sync
/// view, the backfill — uses this one statement.
pub fn insert_cql(keyspace: &str) -> String {
    format!(
        "INSERT INTO {keyspace}.item_locator \
         (tenant_id, item_id, session_id, item_kind, located_at) VALUES (?, ?, ?, ?, ?)"
    )
}

/// The id `search` gives a session's profile. `mem_profiles` is keyed by the
/// session alone, so the id is derived from it; search and the locator both
/// call this, so a profile hit is always fetchable by the id search printed.
pub fn profile_item_id(session_id: Uuid) -> Uuid {
    Uuid::from_u128(session_id.as_u128() ^ 0x9201_9201_9201_9201_9201_9201_9201_9201)
}

/// Pick the partition to read when an id is stored in more than one session.
///
/// The tenant's global session wins, because promoted/curated copies live
/// there; otherwise the first location in locator (clustering) order, so the
/// choice is deterministic across calls and replicas.
pub fn preferred_location(
    tenant_id: Uuid,
    locations: &[ItemLocation],
    kind: Option<ItemKind>,
) -> Option<ItemLocation> {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    let mut candidates = locations
        .iter()
        .filter(|loc| kind.is_none_or(|k| loc.kind == k));
    let first = candidates.next().copied()?;
    if first.session_id == global {
        return Some(first);
    }
    Some(
        candidates
            .find(|loc| loc.session_id == global)
            .copied()
            .unwrap_or(first),
    )
}

/// The session partition holding `item_id` in `kind`'s table, or `None` when
/// the tenant has no such item.
pub async fn resolve_session<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    item_id: Uuid,
    kind: ItemKind,
) -> anyhow::Result<Option<Uuid>> {
    let locations = storage.item_locate(ctx, item_id).await?;
    Ok(preferred_location(ctx.tenant_id, &locations, Some(kind)).map(|loc| loc.session_id))
}

/// The entity `entity_id`, read from `session_id` if it is there and otherwise
/// from wherever it is stored. An edge names its ends by id alone, and an entity
/// of a shared type is not in the edge's session.
pub async fn find_entity<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<Option<EntityEntry>> {
    if let Some(entity) = storage.entity_get_by_id(ctx, session_id, entity_id).await? {
        return Ok(Some(entity));
    }
    match storage.entity_find_session(ctx, entity_id).await? {
        Some(owner) => storage.entity_get_by_id(ctx, owner, entity_id).await,
        None => Ok(None),
    }
}

/// Where a located table's item id comes from.
#[derive(Clone, Copy)]
enum LocatedId {
    /// A column of the row.
    Column(&'static str),
    /// Derived from the session by [`profile_item_id`]; the table is keyed by
    /// session alone.
    ProfileOfSession,
}

/// One table whose rows the locator must cover.
struct LocatedTable {
    table: &'static str,
    id: LocatedId,
    kind: ItemKind,
}

/// Every table `search` returns rows of. Completion is marked per table, so a
/// table added here is backfilled on the next start even where the original
/// three are already marked done.
const LOCATED_TABLES: &[LocatedTable] = &[
    LocatedTable {
        table: "entity_store",
        id: LocatedId::Column("entity_id"),
        kind: ItemKind::Entity,
    },
    LocatedTable {
        table: "document_chunks",
        id: LocatedId::Column("chunk_id"),
        kind: ItemKind::DocumentChunk,
    },
    LocatedTable {
        table: "context_segments",
        id: LocatedId::Column("segment_id"),
        kind: ItemKind::ContextSegment,
    },
    LocatedTable {
        table: "trajectory_folds",
        id: LocatedId::Column("fold_id"),
        kind: ItemKind::Fold,
    },
    LocatedTable {
        table: "mem_scenes",
        id: LocatedId::Column("scene_id"),
        kind: ItemKind::Scene,
    },
    LocatedTable {
        table: "foresight_facts",
        id: LocatedId::Column("fact_id"),
        kind: ItemKind::Foresight,
    },
    LocatedTable {
        table: "mem_profiles",
        id: LocatedId::ProfileOfSession,
        kind: ItemKind::Profile,
    },
];

/// Locator writes in flight at once during the backfill. Bounded so a large
/// table cannot open an unbounded number of requests against the cluster.
const BACKFILL_CONCURRENCY: usize = 32;

/// Rows each table contributed to the locator during one backfill run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillOutcome {
    pub table: &'static str,
    /// `None` when the table was already marked complete and was not scanned.
    pub rows_located: Option<u64>,
}

/// Make every row written before migration 075 locatable by id.
///
/// Streams each source table once (paged; one row resident per in-flight
/// write), writes its locator row, then records completion in
/// `item_locator_backfill_status` so later starts skip the scan. Locator
/// writes are idempotent upserts, so a run interrupted before its marker is
/// written simply rescans that table. Any read or write error aborts the run
/// with the marker unwritten: a partial backfill is never recorded as done.
#[allow(deprecated)]
pub async fn backfill(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<Vec<BackfillOutcome>> {
    let mut outcomes = Vec::with_capacity(LOCATED_TABLES.len());
    for source in LOCATED_TABLES {
        if backfill_marked_complete(session, keyspace, source.table).await? {
            outcomes.push(BackfillOutcome {
                table: source.table,
                rows_located: None,
            });
            continue;
        }
        let located = backfill_table(session, keyspace, source).await?;
        session
            .query_unpaged(
                format!(
                    "INSERT INTO {keyspace}.item_locator_backfill_status \
                     (source_table, rows_located, completed_at) VALUES (?, ?, ?)"
                ),
                (
                    source.table,
                    located as i64,
                    cql_ts_value(jiff::Timestamp::now()),
                ),
            )
            .await
            .map_err(|e| {
                anyhow::anyhow!("recording item_locator backfill of {}: {e}", source.table)
            })?;
        tracing::info!(
            table = source.table,
            rows_located = located,
            "item locator backfill complete"
        );
        outcomes.push(BackfillOutcome {
            table: source.table,
            rows_located: Some(located),
        });
    }
    Ok(outcomes)
}

/// Whether every entity row is locatable: the backfill of rows older than the
/// locator has completed. Until then an entity with no location may still exist.
pub(crate) async fn entities_backfilled(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<bool> {
    backfill_marked_complete(session, keyspace, "entity_store").await
}

#[allow(deprecated)]
async fn backfill_marked_complete(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
    table: &str,
) -> anyhow::Result<bool> {
    let result = session
        .query_unpaged(
            format!(
                "SELECT completed_at FROM {keyspace}.item_locator_backfill_status \
                 WHERE source_table = ?"
            ),
            (table,),
        )
        .await
        .map_err(|e| anyhow::anyhow!("reading item_locator backfill marker for {table}: {e}"))?;
    Ok(!result.rows_or_empty().is_empty())
}

#[allow(deprecated)]
async fn backfill_table(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
    source: &LocatedTable,
) -> anyhow::Result<u64> {
    use futures_util::StreamExt;

    use crate::cql_storage::{build_col_map, cql_get};

    let id_select = match source.id {
        LocatedId::Column(column) => format!(", {column}"),
        LocatedId::ProfileOfSession => String::new(),
    };
    let select = session
        .prepare(format!(
            "SELECT tenant_id, session_id{id_select} FROM {keyspace}.{table}",
            table = source.table
        ))
        .await?;
    let insert = session.prepare(insert_cql(keyspace)).await?;
    let mut rows = session.execute_iter(select, ()).await?;
    let col_map = build_col_map(rows.get_column_specs());
    let now = jiff::Timestamp::now();

    let mut in_flight = futures_util::stream::FuturesUnordered::new();
    let mut located = 0u64;
    while let Some(row) = rows.next().await {
        let row = row.map_err(|e| anyhow::anyhow!("scanning {}: {e}", source.table))?;
        let tenant_id: Uuid = cql_get(&row, &col_map, "tenant_id")?;
        let session_id: Uuid = cql_get(&row, &col_map, "session_id")?;
        let item_id: Uuid = match source.id {
            LocatedId::Column(column) => cql_get(&row, &col_map, column)?,
            LocatedId::ProfileOfSession => profile_item_id(session_id),
        };
        let insert = &insert;
        in_flight.push(async move {
            session
                .execute_unpaged(
                    insert,
                    (
                        tenant_id,
                        item_id,
                        session_id,
                        source.kind.as_str(),
                        cql_ts_value(now),
                    ),
                )
                .await
                .map_err(|e| anyhow::anyhow!("locating {} {item_id}: {e}", source.kind.as_str()))
        });
        if in_flight.len() >= BACKFILL_CONCURRENCY
            && let Some(done) = in_flight.next().await
        {
            done?;
            located += 1;
        }
    }
    while let Some(done) = in_flight.next().await {
        done?;
        located += 1;
    }
    Ok(located)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(session_id: Uuid, kind: ItemKind) -> ItemLocation {
        ItemLocation { session_id, kind }
    }

    #[test]
    fn global_copy_wins_over_an_earlier_session_copy() {
        let tenant = Uuid::new_v4();
        let global = crate::scope::tenant_global_session_uuid(tenant);
        let session = Uuid::new_v4();
        let picked = preferred_location(
            tenant,
            &[
                loc(session, ItemKind::Entity),
                loc(global, ItemKind::Entity),
            ],
            Some(ItemKind::Entity),
        );
        assert_eq!(picked, Some(loc(global, ItemKind::Entity)));
    }

    #[test]
    fn kind_filter_skips_locations_in_other_tables() {
        let tenant = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let picked = preferred_location(
            tenant,
            &[loc(a, ItemKind::Entity), loc(b, ItemKind::DocumentChunk)],
            Some(ItemKind::DocumentChunk),
        );
        assert_eq!(picked, Some(loc(b, ItemKind::DocumentChunk)));
    }

    #[test]
    fn unknown_id_resolves_to_none() {
        assert_eq!(preferred_location(Uuid::new_v4(), &[], None), None);
    }
}

//! CQL for the learner pack apply store (migration 077), called from
//! `impl Storage for CqlStorage`. The row types and the protocol are
//! documented in [`crate::learner_pack`].

use uuid::Uuid;

use super::{ColMap, CqlSession, build_col_map, cql_get};
use crate::learner_pack::{LearnerPackKey, LearnerPackPointer, LearnerPackStage};
use crate::types::TenantContext;

fn to_bigint(version: u64) -> anyhow::Result<i64> {
    i64::try_from(version)
        .map_err(|_| anyhow::anyhow!("pack version {version} does not fit a CQL bigint"))
}

fn from_bigint(version: i64) -> anyhow::Result<u64> {
    u64::try_from(version).map_err(|_| anyhow::anyhow!("stored pack version {version} is negative"))
}

fn to_int(n: u32) -> anyhow::Result<i32> {
    i32::try_from(n).map_err(|_| anyhow::anyhow!("chunk number {n} does not fit a CQL int"))
}

pub(crate) async fn applied_get(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    pack_id: Uuid,
) -> anyhow::Result<Option<LearnerPackPointer>> {
    let query = format!(
        "SELECT applied_version, content_digest FROM {ks}.learner_pack_applied \
         WHERE tenant_id = ? AND pack_id = ?"
    );
    let result = session
        .query_unpaged(query, (ctx.tenant_id, pack_id))
        .await?;
    let map = build_col_map(result.col_specs());
    let Some(row) = result.rows_or_empty().into_iter().next() else {
        return Ok(None);
    };
    Ok(Some(LearnerPackPointer {
        pack_version: from_bigint(cql_get::<i64>(&row, &map, "applied_version")?)?,
        content_digest: cql_get::<String>(&row, &map, "content_digest")?,
    }))
}

pub(crate) async fn applied_cas(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    pack_id: Uuid,
    expected_version: Option<u64>,
    next: &LearnerPackPointer,
) -> anyhow::Result<bool> {
    let version = to_bigint(next.pack_version)?;
    let now = chrono::Utc::now();
    let result = match expected_version {
        None => {
            let query = format!(
                "INSERT INTO {ks}.learner_pack_applied \
                 (tenant_id, pack_id, applied_version, content_digest, applied_at) \
                 VALUES (?, ?, ?, ?, ?) IF NOT EXISTS"
            );
            session
                .query_unpaged(
                    query,
                    (
                        ctx.tenant_id,
                        pack_id,
                        version,
                        next.content_digest.as_str(),
                        now,
                    ),
                )
                .await?
        }
        Some(expected) => {
            let query = format!(
                "UPDATE {ks}.learner_pack_applied \
                 SET applied_version = ?, content_digest = ?, applied_at = ? \
                 WHERE tenant_id = ? AND pack_id = ? IF applied_version = ?"
            );
            session
                .query_unpaged(
                    query,
                    (
                        version,
                        next.content_digest.as_str(),
                        now,
                        ctx.tenant_id,
                        pack_id,
                        to_bigint(expected)?,
                    ),
                )
                .await?
        }
    };
    let map = build_col_map(result.col_specs());
    let row = result
        .rows_or_empty()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("learner_pack_applied LWT returned no [applied] row"))?;
    cql_get::<bool>(&row, &map, "[applied]")
}

pub(crate) async fn applied_page(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    after: Option<Uuid>,
    limit: usize,
) -> anyhow::Result<Vec<(Uuid, LearnerPackPointer)>> {
    let limit = i32::try_from(limit.max(1))
        .map_err(|_| anyhow::anyhow!("page limit {limit} does not fit a CQL int"))?;
    let result = match after {
        None => {
            let query = format!(
                "SELECT pack_id, applied_version, content_digest FROM {ks}.learner_pack_applied \
                 WHERE tenant_id = ? LIMIT ?"
            );
            session.query_unpaged(query, (ctx.tenant_id, limit)).await?
        }
        Some(after) => {
            let query = format!(
                "SELECT pack_id, applied_version, content_digest FROM {ks}.learner_pack_applied \
                 WHERE tenant_id = ? AND pack_id > ? LIMIT ?"
            );
            session
                .query_unpaged(query, (ctx.tenant_id, after, limit))
                .await?
        }
    };
    let map = build_col_map(result.col_specs());
    result
        .rows_or_empty()
        .iter()
        .map(|row| {
            Ok((
                cql_get::<Uuid>(row, &map, "pack_id")?,
                LearnerPackPointer {
                    pack_version: from_bigint(cql_get::<i64>(row, &map, "applied_version")?)?,
                    content_digest: cql_get::<String>(row, &map, "content_digest")?,
                },
            ))
        })
        .collect()
}

pub(crate) async fn stage_put(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    stage: &LearnerPackStage,
) -> anyhow::Result<()> {
    let query = format!(
        "INSERT INTO {ks}.learner_pack_stage \
         (tenant_id, pack_id, pack_version, content_digest, chunk_count, complete, staged_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?)"
    );
    session
        .query_unpaged(
            query,
            (
                ctx.tenant_id,
                stage.key.pack_id,
                to_bigint(stage.key.pack_version)?,
                stage.key.content_digest.as_str(),
                to_int(stage.chunk_count)?,
                stage.complete,
                chrono::Utc::now(),
            ),
        )
        .await?;
    Ok(())
}

pub(crate) async fn stage_chunk_put(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    key: &LearnerPackKey,
    index: u32,
    bytes: &[u8],
) -> anyhow::Result<()> {
    let query = format!(
        "INSERT INTO {ks}.learner_pack_stage_chunk \
         (tenant_id, pack_id, pack_version, content_digest, chunk_index, bytes) \
         VALUES (?, ?, ?, ?, ?, ?)"
    );
    session
        .query_unpaged(
            query,
            (
                ctx.tenant_id,
                key.pack_id,
                to_bigint(key.pack_version)?,
                key.content_digest.as_str(),
                to_int(index)?,
                bytes,
            ),
        )
        .await?;
    Ok(())
}

fn row_to_stage(
    row: &scylla::frame::response::result::Row,
    map: &ColMap,
    pack_id: Uuid,
) -> anyhow::Result<LearnerPackStage> {
    let chunk_count = cql_get::<i32>(row, map, "chunk_count")?;
    Ok(LearnerPackStage {
        key: LearnerPackKey {
            pack_id,
            pack_version: from_bigint(cql_get::<i64>(row, map, "pack_version")?)?,
            content_digest: cql_get::<String>(row, map, "content_digest")?,
        },
        chunk_count: u32::try_from(chunk_count)
            .map_err(|_| anyhow::anyhow!("stored chunk_count {chunk_count} is negative"))?,
        complete: cql_get::<bool>(row, map, "complete")?,
    })
}

pub(crate) async fn stage_get(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    key: &LearnerPackKey,
) -> anyhow::Result<Option<LearnerPackStage>> {
    let query = format!(
        "SELECT pack_version, content_digest, chunk_count, complete FROM {ks}.learner_pack_stage \
         WHERE tenant_id = ? AND pack_id = ? AND pack_version = ? AND content_digest = ?"
    );
    let result = session
        .query_unpaged(
            query,
            (
                ctx.tenant_id,
                key.pack_id,
                to_bigint(key.pack_version)?,
                key.content_digest.as_str(),
            ),
        )
        .await?;
    let map = build_col_map(result.col_specs());
    result
        .rows_or_empty()
        .first()
        .map(|row| row_to_stage(row, &map, key.pack_id))
        .transpose()
}

pub(crate) async fn stage_chunk_get(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    key: &LearnerPackKey,
    index: u32,
) -> anyhow::Result<Option<Vec<u8>>> {
    let query = format!(
        "SELECT bytes FROM {ks}.learner_pack_stage_chunk \
         WHERE tenant_id = ? AND pack_id = ? AND pack_version = ? AND content_digest = ? \
         AND chunk_index = ?"
    );
    let result = session
        .query_unpaged(
            query,
            (
                ctx.tenant_id,
                key.pack_id,
                to_bigint(key.pack_version)?,
                key.content_digest.as_str(),
                to_int(index)?,
            ),
        )
        .await?;
    let map = build_col_map(result.col_specs());
    result
        .rows_or_empty()
        .first()
        .map(|row| cql_get::<Vec<u8>>(row, &map, "bytes"))
        .transpose()
}

pub(crate) async fn stage_list(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    pack_id: Uuid,
) -> anyhow::Result<Vec<LearnerPackStage>> {
    let query = format!(
        "SELECT pack_version, content_digest, chunk_count, complete FROM {ks}.learner_pack_stage \
         WHERE tenant_id = ? AND pack_id = ?"
    );
    // Paged: each page is decoded and dropped as it is read. One pack's
    // staging holds a row per version-and-content ever staged and not yet
    // swept, which the apply protocol keeps small.
    let mut iter = session.query_iter(query, (ctx.tenant_id, pack_id)).await?;
    let map = build_col_map(iter.get_column_specs());
    let mut stages = Vec::new();
    while let Some(row) = futures_util::StreamExt::next(&mut iter).await {
        stages.push(row_to_stage(&row?, &map, pack_id)?);
    }
    Ok(stages)
}

pub(crate) async fn stage_delete(
    session: &CqlSession,
    ks: &str,
    ctx: &TenantContext,
    key: &LearnerPackKey,
) -> anyhow::Result<()> {
    let version = to_bigint(key.pack_version)?;
    // Chunks first: a crash between the two leaves the bookkeeping row,
    // which the next sweep finds and finishes. The other order would
    // orphan chunk rows nothing can find.
    let chunks = format!(
        "DELETE FROM {ks}.learner_pack_stage_chunk \
         WHERE tenant_id = ? AND pack_id = ? AND pack_version = ? AND content_digest = ?"
    );
    session
        .query_unpaged(
            chunks,
            (
                ctx.tenant_id,
                key.pack_id,
                version,
                key.content_digest.as_str(),
            ),
        )
        .await?;
    let stage = format!(
        "DELETE FROM {ks}.learner_pack_stage \
         WHERE tenant_id = ? AND pack_id = ? AND pack_version = ? AND content_digest = ?"
    );
    session
        .query_unpaged(
            stage,
            (
                ctx.tenant_id,
                key.pack_id,
                version,
                key.content_digest.as_str(),
            ),
        )
        .await?;
    Ok(())
}

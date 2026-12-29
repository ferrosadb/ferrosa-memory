//! Resolve an entity by `(tenant, name, type)` alone — without knowing its session.
//!
//! `entity_store` is partitioned `((tenant_id, session_id), entity_id)`, so the
//! cross-session exact-name dedup `smart_ingest` runs had no partition to read:
//! its `ALLOW FILTERING` query fans out over the whole tenant and costs tens of
//! seconds on a busy one. Migration 108's `entity_name_index` is
//! partitioned by the lookup key instead: one single-partition read per dedup.
//!
//! The same contract as `item_locator` (migration 075): the write path maintains
//! it beside every `entity_put`/`entity_delete`, a resumable startup backfill
//! covers the rows that predate it, and a hit is never authoritative on its own
//! — the caller confirms it against `entity_store` before deciding anything, so
//! a stale or missing index row degrades to the scan it replaced, never to a
//! wrong answer.

use uuid::Uuid;

use crate::cql_storage::cql_ts_value;

/// The index insert, bound as `(tenant_id, entity_name, entity_type,
/// session_id, entity_id, indexed_at)`. Every writer of an entity — the
/// storage layer, the backfill — uses this one statement.
pub fn insert_cql(keyspace: &str) -> String {
    format!(
        "INSERT INTO {keyspace}.entity_name_index \
         (tenant_id, entity_name, entity_type, session_id, entity_id, indexed_at) \
         VALUES (?, ?, ?, ?, ?, ?)"
    )
}

/// The delete for one entity row, bound as
/// `(tenant_id, entity_name, entity_type, session_id, entity_id)`.
pub fn delete_cql(keyspace: &str) -> String {
    format!(
        "DELETE FROM {keyspace}.entity_name_index \
         WHERE tenant_id = ? AND entity_name = ? AND entity_type = ? \
           AND session_id = ? AND entity_id = ?"
    )
}

/// The point read for the dedup lookup, bound as `(tenant_id, entity_name,
/// entity_type)`: every session the name is stored under, in clustering order.
pub fn lookup_cql(keyspace: &str) -> String {
    format!(
        "SELECT session_id, entity_id FROM {keyspace}.entity_name_index \
         WHERE tenant_id = ? AND entity_name = ? AND entity_type = ?"
    )
}

/// One index row: where the entity with this name lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameIndexHit {
    pub session_id: Uuid,
    pub entity_id: Uuid,
}

/// Order the hits to confirm: the tenant's global session first (promoted /
/// curated copies live there), then the rest in clustering order. The same
/// preference `item_locator::preferred_location` applies; every hit is still
/// tried, so the preference only decides which live copy answers.
#[must_use]
pub fn confirmation_order(tenant_id: Uuid, mut hits: Vec<NameIndexHit>) -> Vec<NameIndexHit> {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    // Stable: equal keys keep clustering order.
    hits.sort_by_key(|h| h.session_id != global);
    hits
}

/// The index-row key a rename or retype leaves behind: `previous` is the
/// stored row's `(name, type)` before this put, `None` for a new entity.
#[must_use]
pub fn stale_key_after_put(
    previous: Option<(&str, &str)>,
    entry: &crate::types::EntityEntry,
) -> Option<(String, String)> {
    let (name, entity_type) = previous?;
    (name != entry.entity_name || entity_type != entry.entity_type)
        .then(|| (name.to_owned(), entity_type.to_owned()))
}

/// Whether the backfill has covered every row written before migration 108.
/// Until it has, an empty index is not evidence of absence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexCoverage {
    /// The backfill marker exists: every live entity has an index row, so a
    /// name with no confirmed hit does not exist.
    Complete,
    /// No marker (backfill pending, failed, or migrations disabled): a name
    /// with no confirmed hit may still exist in a pre-108 row, so the
    /// tenant-wide scan answers.
    Pending,
}

/// What a cross-session name lookup found, and what it cost.
#[derive(Debug, Clone)]
pub struct Resolution {
    pub entry: Option<crate::types::EntityEntry>,
    /// Index rows that no longer named a live entity of this name and type.
    pub stale_hits: usize,
    /// Whether the tenant-wide scan ran.
    pub scanned: bool,
}

fn is_exact(entry: &crate::types::EntityEntry, name: &str, entity_type: &str) -> bool {
    entry.entity_name == name && entry.entity_type == entity_type
}

/// Resolve `(tenant, name, type)` from its index hits.
///
/// Every hit is confirmed against `entity_store` (`hydrate`) in
/// [`confirmation_order`]; a hit whose row is gone, or whose row now carries a
/// different name or type (a rename or retype the index has not caught up
/// with), is stale: logged and skipped, never the answer and never the end of
/// the search. With no confirmed hit, [`IndexCoverage::Complete`] makes that a
/// definite miss; [`IndexCoverage::Pending`] runs `scan`, whose answer is held
/// to the same exact name and type (ferrosa's PHONETIC index can return fuzzy
/// names for an equality predicate).
///
/// Forgetting an entry frees its name and leaves its index row. So a forgotten
/// entry never ends the search either: it is the answer only when no other
/// entry has the name.
pub async fn resolve<H, HF, S, SF>(
    tenant_id: Uuid,
    name: &str,
    entity_type: &str,
    hits: Vec<NameIndexHit>,
    coverage: IndexCoverage,
    mut hydrate: H,
    scan: S,
) -> anyhow::Result<Resolution>
where
    H: FnMut(NameIndexHit) -> HF,
    HF: std::future::Future<Output = anyhow::Result<Option<crate::types::EntityEntry>>>,
    S: FnOnce() -> SF,
    SF: std::future::Future<Output = anyhow::Result<Vec<crate::types::EntityEntry>>>,
{
    let mut stale_hits = 0;
    let mut forgotten = None;
    for hit in confirmation_order(tenant_id, hits) {
        match hydrate(hit.clone()).await? {
            Some(entry) if is_exact(&entry, name, entity_type) => {
                if !entry.state.is_retrievable() {
                    forgotten.get_or_insert(entry);
                    continue;
                }
                return Ok(Resolution {
                    entry: Some(entry),
                    stale_hits,
                    scanned: false,
                });
            }
            Some(entry) => {
                stale_hits += 1;
                tracing::warn!(
                    %tenant_id,
                    name,
                    entity_type,
                    session_id = %hit.session_id,
                    entity_id = %hit.entity_id,
                    now_named = %entry.entity_name,
                    now_typed = %entry.entity_type,
                    "entity_name_index: stale row, the entity was renamed or retyped; skipped"
                );
            }
            None => {
                stale_hits += 1;
                tracing::warn!(
                    %tenant_id,
                    name,
                    entity_type,
                    session_id = %hit.session_id,
                    entity_id = %hit.entity_id,
                    "entity_name_index: stale row, the entity is gone; skipped"
                );
            }
        }
    }
    if coverage == IndexCoverage::Complete {
        return Ok(Resolution {
            entry: forgotten,
            stale_hits,
            scanned: false,
        });
    }
    let mut live = None;
    for entry in scan().await? {
        if !is_exact(&entry, name, entity_type) {
            continue;
        }
        if entry.state.is_retrievable() {
            live = Some(entry);
            break;
        }
        forgotten.get_or_insert(entry);
    }
    Ok(Resolution {
        entry: live.or(forgotten),
        stale_hits,
        scanned: true,
    })
}

/// Edges of the scan fallback: one WARN when the first lookup falls back to
/// the tenant-wide scan, one INFO when the backfill marker appears and the
/// fallback stops, with the number of scans in between. Lock-free.
#[derive(Debug, Default)]
pub struct ScanFallbackEdges {
    scans: std::sync::atomic::AtomicU64,
    stopped: std::sync::atomic::AtomicBool,
}

/// What [`ScanFallbackEdges`] reported for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackEdge {
    Started,
    Unchanged,
    Stopped { scans: u64 },
}

impl ScanFallbackEdges {
    /// A lookup is about to scan because the index is not yet complete.
    pub fn record_scan(&self) -> FallbackEdge {
        use std::sync::atomic::Ordering;
        if self.scans.fetch_add(1, Ordering::Relaxed) == 0 {
            tracing::warn!(
                "entity_name_index backfill marker absent: cross-session dedup falls back to the \
                 tenant-wide ALLOW FILTERING scan until it completes"
            );
            FallbackEdge::Started
        } else {
            FallbackEdge::Unchanged
        }
    }

    /// The backfill marker was found. Reports the stop once, and only if a
    /// scan ever ran.
    pub fn record_complete(&self) -> FallbackEdge {
        use std::sync::atomic::Ordering;
        let scans = self.scans.load(Ordering::Relaxed);
        if scans == 0 || self.stopped.swap(true, Ordering::Relaxed) {
            return FallbackEdge::Unchanged;
        }
        tracing::info!(
            scans,
            "entity_name_index backfill complete: cross-session dedup no longer scans"
        );
        FallbackEdge::Stopped { scans }
    }

    /// Scans run since this process started.
    pub fn scans(&self) -> u64 {
        self.scans.load(std::sync::atomic::Ordering::Relaxed)
    }
}

// ── Backfill (migration 108's data half) ────────────────────────────────────

/// Index writes in flight at once during the backfill. Bounded so a large
/// table cannot open an unbounded number of requests against the cluster.
const BACKFILL_CONCURRENCY: usize = 32;

/// Rows per backfill page; the checkpoint is written after each page.
pub const BACKFILL_PAGE_SIZE: i32 = 1_000;

/// The status row's key: the table the backfill reads.
const SOURCE_TABLE: &str = "entity_store";

/// What one backfill run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackfillOutcome {
    /// The marker was already set; nothing was scanned.
    AlreadyComplete,
    /// The run reached the end of `entity_store` and set the marker. Counts
    /// are cumulative across every resumed run.
    Completed {
        rows_indexed: u64,
        rows_skipped: u64,
    },
    /// The run stopped after its page budget with the checkpoint saved
    /// (tests and bounded runs only).
    Paused {
        rows_indexed: u64,
        rows_skipped: u64,
    },
}

/// Where a backfill stands: the cumulative counts and the page to resume at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Checkpoint {
    rows_indexed: u64,
    rows_skipped: u64,
    paging_state: Option<Vec<u8>>,
    completed: bool,
}

/// Index every entity row written before migration 108, resuming from the
/// last saved page.
///
/// Reads `entity_store` one page at a time, writes each page's index rows
/// (bounded concurrency), then saves the checkpoint: the cumulative counts and
/// the paging state of the next page. A run interrupted mid-page redoes only
/// that page (index writes are idempotent upserts). The marker
/// (`completed_at`) is written only after the last page. Rows with no name or
/// type cannot be keyed and are counted as skipped; they stay findable only
/// through the scan, which the lookup keeps until the marker exists.
pub async fn backfill(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<BackfillOutcome> {
    backfill_pages(session, keyspace, BACKFILL_PAGE_SIZE, None).await
}

/// [`backfill`] with an explicit page size and an optional page budget, after
/// which the run pauses with its checkpoint saved.
pub async fn backfill_pages(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
    page_size: i32,
    max_pages: Option<usize>,
) -> anyhow::Result<BackfillOutcome> {
    use scylla::statement::PagingState;

    anyhow::ensure!(page_size > 0, "backfill page size must be positive");
    let mut checkpoint = read_checkpoint(session, keyspace).await?;
    if checkpoint.completed {
        return Ok(BackfillOutcome::AlreadyComplete);
    }
    let legacy = session;
    if checkpoint.paging_state.is_some() {
        tracing::info!(
            rows_indexed = checkpoint.rows_indexed,
            rows_skipped = checkpoint.rows_skipped,
            "entity name index backfill resuming from its checkpoint"
        );
    }
    // The typed (non-legacy) API: single-page reads with a resumable paging
    // state, rows deserialized as typed tuples.
    let session = &crate::cql_storage::share_typed_session(session);
    let mut select = session
        .prepare(format!(
            "SELECT tenant_id, session_id, entity_id, entity_name, entity_type \
             FROM {keyspace}.{SOURCE_TABLE}"
        ))
        .await?;
    select.set_page_size(page_size);
    let insert = session.prepare(insert_cql(keyspace)).await?;
    let mut pages = 0usize;
    loop {
        if max_pages.is_some_and(|max| pages >= max) {
            return Ok(BackfillOutcome::Paused {
                rows_indexed: checkpoint.rows_indexed,
                rows_skipped: checkpoint.rows_skipped,
            });
        }
        let paging = checkpoint
            .paging_state
            .clone()
            .map_or_else(PagingState::start, PagingState::new_from_raw_bytes);
        let (result, response) = session
            .execute_single_page(&select, (), paging)
            .await
            .map_err(|e| anyhow::anyhow!("scanning {SOURCE_TABLE}: {e}"))?;
        let (indexed, skipped) = index_page(session, &insert, result).await?;
        checkpoint.rows_indexed += indexed;
        checkpoint.rows_skipped += skipped;
        pages += 1;
        checkpoint.paging_state = match response.into_paging_control_flow() {
            std::ops::ControlFlow::Break(()) => None,
            std::ops::ControlFlow::Continue(state) => {
                Some(state.as_bytes_slice().map(|b| b.to_vec()).ok_or_else(|| {
                    anyhow::anyhow!("{SOURCE_TABLE} page omitted its paging state")
                })?)
            }
        };
        checkpoint.completed = checkpoint.paging_state.is_none();
        write_checkpoint(legacy, keyspace, &checkpoint).await?;
        if checkpoint.completed {
            if checkpoint.rows_skipped > 0 {
                tracing::warn!(
                    rows_skipped = checkpoint.rows_skipped,
                    "entity name index backfill skipped entity rows with no name or type; \
                     the name index cannot key them"
                );
            }
            tracing::info!(
                rows_indexed = checkpoint.rows_indexed,
                rows_skipped = checkpoint.rows_skipped,
                "entity name index backfill complete"
            );
            return Ok(BackfillOutcome::Completed {
                rows_indexed: checkpoint.rows_indexed,
                rows_skipped: checkpoint.rows_skipped,
            });
        }
    }
}

/// Index one page's rows; returns `(indexed, skipped)`.
async fn index_page(
    session: &scylla::Session,
    insert: &scylla::prepared_statement::PreparedStatement,
    result: scylla::QueryResult,
) -> anyhow::Result<(u64, u64)> {
    use futures_util::StreamExt;

    let result = result.into_rows_result()?;
    let now = cql_ts_value(jiff::Timestamp::now());
    let mut in_flight = futures_util::stream::FuturesUnordered::new();
    let (mut indexed, mut skipped) = (0u64, 0u64);
    type Row = (Uuid, Uuid, Uuid, Option<String>, Option<String>);
    for row in result.rows::<Row>()? {
        let (tenant_id, session_id, entity_id, name, entity_type) =
            row.map_err(|e| anyhow::anyhow!("reading an {SOURCE_TABLE} row: {e}"))?;
        // The index partition IS the name: a row without one cannot be keyed.
        let (Some(name), Some(entity_type)) = (name, entity_type) else {
            skipped += 1;
            continue;
        };
        in_flight.push(async move {
            session
                .execute_unpaged(
                    insert,
                    (tenant_id, name, entity_type, session_id, entity_id, now),
                )
                .await
                .map_err(|e| anyhow::anyhow!("indexing entity {entity_id}: {e}"))
        });
        if in_flight.len() >= BACKFILL_CONCURRENCY
            && let Some(done) = in_flight.next().await
        {
            done?;
            indexed += 1;
        }
    }
    while let Some(done) = in_flight.next().await {
        done?;
        indexed += 1;
    }
    Ok((indexed, skipped))
}

/// The marker read the lookup uses: has the backfill finished?
pub async fn backfill_marked_complete(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<bool> {
    Ok(read_checkpoint(session, keyspace).await?.completed)
}

async fn read_checkpoint(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
) -> anyhow::Result<Checkpoint> {
    type Marker = (
        Option<i64>,
        Option<i64>,
        Option<Vec<u8>>,
        Option<scylla::frame::value::CqlTimestamp>,
    );
    let marker = crate::cql_storage::share_typed_session(session)
        .query_unpaged(
            format!(
                "SELECT rows_indexed, rows_skipped, paging_state, completed_at \
                 FROM {keyspace}.entity_name_index_backfill_status WHERE source_table = ?"
            ),
            (SOURCE_TABLE,),
        )
        .await
        .map_err(|e| anyhow::anyhow!("reading the entity_name_index backfill checkpoint: {e}"))?
        .into_rows_result()?
        .maybe_first_row::<Marker>()?;
    let Some((indexed, skipped, paging_state, completed_at)) = marker else {
        return Ok(Checkpoint::default());
    };
    Ok(Checkpoint {
        rows_indexed: indexed.map_or(Ok(0), u64::try_from)?,
        rows_skipped: skipped.map_or(Ok(0), u64::try_from)?,
        paging_state,
        completed: completed_at.is_some(),
    })
}

async fn write_checkpoint(
    session: &crate::cql_storage::CqlSession,
    keyspace: &str,
    checkpoint: &Checkpoint,
) -> anyhow::Result<()> {
    let completed_at = checkpoint
        .completed
        .then(|| cql_ts_value(jiff::Timestamp::now()));
    crate::cql_storage::share_typed_session(session)
        .query_unpaged(
            format!(
                "INSERT INTO {keyspace}.entity_name_index_backfill_status \
                 (source_table, rows_indexed, rows_skipped, paging_state, completed_at) \
                 VALUES (?, ?, ?, ?, ?)"
            ),
            (
                SOURCE_TABLE,
                i64::try_from(checkpoint.rows_indexed)?,
                i64::try_from(checkpoint.rows_skipped)?,
                checkpoint.paging_state.clone(),
                completed_at,
            ),
        )
        .await
        .map_err(|e| anyhow::anyhow!("saving the entity_name_index backfill checkpoint: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_copy_wins_over_an_earlier_session_copy() {
        let tenant = Uuid::new_v4();
        let global = crate::scope::tenant_global_session_uuid(tenant);
        let session = Uuid::new_v4();
        let picked = confirmation_order(
            tenant,
            vec![
                NameIndexHit {
                    session_id: session,
                    entity_id: Uuid::new_v4(),
                },
                NameIndexHit {
                    session_id: global,
                    entity_id: Uuid::new_v4(),
                },
            ],
        );
        assert_eq!(picked[0].session_id, global);
    }

    #[test]
    fn first_hit_wins_when_no_global_copy_exists() {
        let tenant = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let picked = confirmation_order(
            tenant,
            vec![
                NameIndexHit {
                    session_id: a,
                    entity_id: Uuid::new_v4(),
                },
                NameIndexHit {
                    session_id: b,
                    entity_id: Uuid::new_v4(),
                },
            ],
        );
        assert_eq!(picked[0].session_id, a);
    }

    use crate::types::EntityEntry;
    use std::collections::HashMap;

    fn entity(tenant: Uuid, session_id: Uuid, name: &str, entity_type: &str) -> EntityEntry {
        EntityEntry {
            tenant_id: tenant,
            entity_id: Uuid::new_v4(),
            session_id,
            entity_name: name.into(),
            entity_type: entity_type.into(),
            ..Default::default()
        }
    }

    fn hit(e: &EntityEntry) -> NameIndexHit {
        NameIndexHit {
            session_id: e.session_id,
            entity_id: e.entity_id,
        }
    }

    /// Resolve against `rows` (what entity_store holds), with `scan_rows` as
    /// the scan's answer; panics if the scan runs when `scan_rows` is None.
    async fn run(
        tenant: Uuid,
        hits: Vec<NameIndexHit>,
        rows: &[EntityEntry],
        coverage: IndexCoverage,
        scan_rows: Option<Vec<EntityEntry>>,
    ) -> Resolution {
        let store: HashMap<Uuid, EntityEntry> =
            rows.iter().map(|e| (e.entity_id, e.clone())).collect();
        resolve(
            tenant,
            "Foo",
            "concept",
            hits,
            coverage,
            |h| {
                let found = store.get(&h.entity_id).cloned();
                async move { Ok(found) }
            },
            || async move { Ok(scan_rows.expect("the scan must not run here")) },
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_stale_preferred_hit_does_not_hide_a_live_one() {
        let tenant = Uuid::new_v4();
        let global = crate::scope::tenant_global_session_uuid(tenant);
        let gone = entity(tenant, global, "Foo", "concept");
        let live = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let found = run(
            tenant,
            vec![hit(&live), hit(&gone)],
            std::slice::from_ref(&live),
            IndexCoverage::Complete,
            None,
        )
        .await;
        assert_eq!(found.entry.map(|e| e.entity_id), Some(live.entity_id));
        assert_eq!(
            found.stale_hits, 1,
            "the deleted global copy was tried first"
        );
    }

    /// Forgetting leaves the index row, and the name is free: whatever the order
    /// and wherever the live entry is found, it is the answer.
    #[tokio::test]
    async fn a_forgotten_entry_answers_only_when_no_other_has_the_name() {
        let tenant = Uuid::new_v4();
        let global = crate::scope::tenant_global_session_uuid(tenant);
        let mut forgotten = entity(tenant, global, "Foo", "concept");
        forgotten.state = crate::types::MemoryState::Unavailable;
        let live = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let rows = [forgotten.clone(), live.clone()];
        let id = |found: Resolution| found.entry.map(|e| e.entity_id);

        let hits = vec![hit(&forgotten), hit(&live)];
        let found = run(tenant, hits, &rows, IndexCoverage::Complete, None).await;
        assert_eq!(found.stale_hits, 0, "it is still an entry of this name");
        assert_eq!(id(found), Some(live.entity_id));

        let hits = vec![hit(&forgotten)];
        let found = run(tenant, hits.clone(), &rows, IndexCoverage::Complete, None).await;
        assert_eq!(id(found), Some(forgotten.entity_id));

        let scan = Some(vec![forgotten.clone(), live.clone()]);
        let found = run(tenant, hits.clone(), &rows, IndexCoverage::Pending, scan).await;
        assert_eq!(id(found), Some(live.entity_id), "not yet in the index");

        let found = run(tenant, hits, &rows, IndexCoverage::Pending, Some(vec![])).await;
        assert_eq!(id(found), Some(forgotten.entity_id));
    }

    #[tokio::test]
    async fn a_hit_whose_entity_was_renamed_is_stale_not_the_answer() {
        let tenant = Uuid::new_v4();
        let mut renamed = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let old_hit = hit(&renamed);
        renamed.entity_name = "Bar".into();
        let mut retyped = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let retyped_hit = hit(&retyped);
        retyped.entity_type = "person".into();
        let found = run(
            tenant,
            vec![old_hit, retyped_hit],
            &[renamed, retyped],
            IndexCoverage::Complete,
            None,
        )
        .await;
        assert!(
            found.entry.is_none(),
            "neither row is named Foo/concept any more"
        );
        assert_eq!(found.stale_hits, 2);
        assert!(!found.scanned);
    }

    #[tokio::test]
    async fn with_the_marker_an_unconfirmed_name_is_a_definite_miss() {
        let tenant = Uuid::new_v4();
        let found = run(tenant, vec![], &[], IndexCoverage::Complete, None).await;
        assert!(found.entry.is_none());
        assert!(!found.scanned, "an empty complete index never scans");
    }

    #[tokio::test]
    async fn before_the_marker_the_scan_answers_and_is_held_to_the_exact_name() {
        let tenant = Uuid::new_v4();
        let fuzzy = entity(tenant, Uuid::new_v4(), "Fu", "concept");
        let exact = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let found = run(
            tenant,
            vec![],
            &[],
            IndexCoverage::Pending,
            Some(vec![fuzzy, exact.clone()]),
        )
        .await;
        assert!(found.scanned);
        assert_eq!(found.entry.map(|e| e.entity_id), Some(exact.entity_id));

        let gone = entity(tenant, Uuid::new_v4(), "Foo", "concept");
        let only_fuzzy = run(
            tenant,
            vec![hit(&gone)],
            &[],
            IndexCoverage::Pending,
            Some(vec![entity(tenant, Uuid::new_v4(), "Fooo", "concept")]),
        )
        .await;
        assert!(
            only_fuzzy.entry.is_none(),
            "a phonetic near-miss is not a match"
        );
        assert_eq!(only_fuzzy.stale_hits, 1);
    }

    #[test]
    fn the_scan_fallback_reports_its_start_once_and_its_stop_once() {
        let edges = ScanFallbackEdges::default();
        assert_eq!(
            edges.record_complete(),
            FallbackEdge::Unchanged,
            "no scan, no stop"
        );
        assert_eq!(edges.record_scan(), FallbackEdge::Started);
        assert_eq!(edges.record_scan(), FallbackEdge::Unchanged);
        assert_eq!(edges.record_scan(), FallbackEdge::Unchanged);
        assert_eq!(edges.record_complete(), FallbackEdge::Stopped { scans: 3 });
        assert_eq!(edges.record_complete(), FallbackEdge::Unchanged);
        assert_eq!(edges.scans(), 3);
    }

    #[test]
    fn a_rename_or_retype_names_the_old_key_and_a_refresh_names_none() {
        let tenant = Uuid::new_v4();
        let e = entity(tenant, Uuid::new_v4(), "Bar", "concept");
        assert_eq!(
            stale_key_after_put(Some(("Foo", "concept")), &e),
            Some(("Foo".into(), "concept".into()))
        );
        assert_eq!(
            stale_key_after_put(Some(("Bar", "person")), &e),
            Some(("Bar".into(), "person".into()))
        );
        assert_eq!(stale_key_after_put(Some(("Bar", "concept")), &e), None);
        assert_eq!(
            stale_key_after_put(None, &e),
            None,
            "a new entity leaves nothing"
        );
    }

    /// The PRIMARY KEY columns of `entity_name_index` in migration 108's DDL,
    /// in declaration order (partition columns first).
    fn ddl_primary_key() -> Vec<String> {
        let ddl = include_str!("../../../ddl/108_entity_name_index.cql");
        let table = ddl
            .split("CREATE TABLE")
            .find(|t| t.contains("agent_memory.entity_name_index ("))
            .expect("108 creates entity_name_index");
        let key = table
            .split("PRIMARY KEY")
            .nth(1)
            .expect("entity_name_index declares a PRIMARY KEY");
        let key = &key[..key.find(";").expect("the statement ends")];
        key.replace(['(', ')'], " ")
            .split([',', ' ', '\n'])
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// Every column the delete binds must be a key column: ferrosa's
    /// route_delete drops a predicate on a non-key column without an error,
    /// so a delete keyed short of entity_id removes every same-name row in the
    /// session, and two same-name entities in one session share one row.
    #[test]
    fn the_108_key_ends_in_entity_id_and_covers_every_column_the_delete_binds() {
        let key = ddl_primary_key();
        assert_eq!(
            key,
            [
                "tenant_id",
                "entity_name",
                "entity_type",
                "session_id",
                "entity_id"
            ],
            "entity_id must be the last clustering column"
        );
        let delete = delete_cql("agent_memory");
        let bound: Vec<&str> = delete
            .split("WHERE")
            .nth(1)
            .unwrap()
            .split("AND")
            .map(|p| p.split('=').next().unwrap().trim())
            .collect();
        for column in bound {
            assert!(
                key.iter().any(|k| k == column),
                "the delete binds {column}, which is not a key column"
            );
        }
    }

    #[test]
    fn the_statements_name_the_108_tables_and_bind_the_lookup_key() {
        let insert = insert_cql("agent_memory");
        assert!(insert.contains("entity_name_index"));
        assert!(insert.contains("indexed_at"));
        let lookup = lookup_cql("agent_memory");
        assert!(lookup.contains("WHERE tenant_id = ? AND entity_name = ? AND entity_type = ?"));
        assert!(!lookup.contains("ALLOW FILTERING"));
        let delete = delete_cql("agent_memory");
        assert!(delete.contains("DELETE FROM agent_memory.entity_name_index"));
    }
}

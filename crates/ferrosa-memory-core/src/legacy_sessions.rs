//! Adopting the session partitions earlier server processes stranded (DT-44).
//!
//! Until `scope::server_owned_session_uuid` existed, a server with no
//! configured session and no agent session minted a random default session on
//! every process start. Session-scoped entities are partitioned by
//! `(tenant_id, session_id)`, so each restart — an upgrade, a reboot, a crash —
//! moved the server to a new, empty partition. `list` (tenant-wide by default)
//! still showed the old entries; `search` and `find`, which read only the
//! caller's session plus the global and nil partitions, never returned them.
//!
//! The stable server-owned session stops that from happening again. This
//! module makes the entries already stranded reachable: discovery finds the
//! partitions earlier processes minted in each tenant, and every search from
//! the server-owned session reads them as part of its own.
//!
//! ## Why adoption, not a row move
//!
//! Moving the rows into the stable partition would be the tidier end state,
//! but it is not a safe one to do automatically: `entity_put` stamps
//! `created_at` with the current time, `entity_by_tag` and the other
//! projections are keyed by session, typed edges live in the old partition,
//! and the sync listener replicates rows by their full key. A read-side
//! adoption changes no stored byte, is recomputed (so idempotent) on every
//! process start, and can be removed without leaving anything behind.
//!
//! ## What is adopted
//!
//! A partition is adopted when its session id is a random (v4) UUID. Every
//! session a first-party path derives is v5 or nil — see
//! [`crate::scope::is_random_session`]. A client that mints its own v4 session
//! ids is adopted too; that widens only what the server's own hookless
//! callers see, inside one tenant, and every adopted partition is logged.
//!
//! ## Discovery never blocks a search
//!
//! Discovery used to run inside the first search, under a mutex every other
//! search waited on, for up to 10 s; and a discovery that stopped at that
//! deadline was cached for the life of the process, so the partitions past it
//! were never searched until a restart. Now:
//!
//! - It runs in the background ([`spawn_discovery_worker`]). A search reads
//!   the latest published state through [`LegacySessionRegistry`], a lock-free
//!   `ArcSwap` snapshot, and never waits. A search that runs before discovery
//!   finishes reads what has been found so far, and its response says so.
//! - One discovery per tenant at a time (single flight): the first search to
//!   find no state claims the tenant with a compare-and-swap.
//! - A running discovery publishes what it has found every
//!   [`DiscoveryLimits::progress_every`] partitions, so adoption grows while
//!   it runs.
//! - It is bounded ([`DiscoveryLimits`]), and a discovery that failed or
//!   stopped at its bound is not final: the first search after
//!   [`DiscoveryLimits::retry_after`] claims it again. A retry keeps what
//!   earlier attempts found, so adoption never shrinks.
//!
//! ## Partitions, not rows
//!
//! `entity_store` is partitioned by `(tenant_id, session_id)`, so the session
//! ids are the partition keys. Discovery used to read every entity row of the
//! tenant to learn them, a cost that grew with the number of entities. It now
//! reads one entry per partition ([`Storage::entity_session_partitions`],
//! `SELECT DISTINCT tenant_id, session_id`), then ranks only the candidates —
//! random-v4 sessions other than the server's own and the tenant-global one —
//! by a single-partition `COUNT(*)` each ([`Storage::entity_count`]), keeping
//! the [`MAX_ADOPTED_SESSIONS`] largest. The selected set is the same one the
//! row scan chose; only the cost changed.
//!
//! The fan-out adoption adds is bounded too ([`MAX_ADOPTED_SESSIONS`]); every
//! limit is logged and carried in the search response, never silently applied.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use uuid::Uuid;

use crate::storage::{SessionPartitionScan, Storage, TextScanBudget, TextScanStop};
use crate::types::TenantContext;

/// Most entity rows a request-path discovery ([`tenant_wide_filter`]) reads
/// for one tenant.
pub const DISCOVERY_MAX_ROWS: usize = 500_000;

/// Wall-clock allowance for a request-path discovery ([`tenant_wide_filter`])
/// in one tenant.
pub const DISCOVERY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// Most stranded partitions one search reads. Each adds one round trip per
/// enabled search leg, so this bounds the extra fan-out; the partitions with
/// the most entities are kept.
pub const MAX_ADOPTED_SESSIONS: usize = 16;

/// Most discoveries waiting to start. Discovery is single-flight per tenant,
/// so this is only reached with more tenants than slots; a request that does
/// not fit is logged and retried after [`DiscoveryLimits::retry_after`].
pub const DISCOVERY_QUEUE: usize = 64;

/// Bounds on one background discovery of one tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveryLimits {
    /// Most partition keys one attempt reads, every tenant's included.
    pub max_partitions: usize,
    /// Wall-clock allowance for one claim, every attempt and backoff included.
    pub deadline: std::time::Duration,
    /// Partitions (enumerated, then counted) between progress publications.
    pub progress_every: usize,
    /// Attempts per claim before it is recorded as failed.
    pub attempts: u32,
    /// How long after a failed or bounded discovery a search may claim it
    /// again.
    pub retry_after: std::time::Duration,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_partitions: 10_000_000,
            deadline: std::time::Duration::from_secs(30 * 60),
            progress_every: 10_000,
            attempts: 5,
            retry_after: std::time::Duration::from_secs(60),
        }
    }
}

/// Stranded partitions adopted for one tenant, and anything that limited the
/// discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacySessionAdoption {
    /// Partitions to read alongside the server-owned session, most entities
    /// first.
    pub sessions: Vec<Uuid>,
    /// Stranded partitions found but not adopted because of
    /// [`MAX_ADOPTED_SESSIONS`].
    pub omitted: usize,
}

impl LegacySessionAdoption {
    fn from_counts(counts: &BTreeMap<Uuid, usize>, server_session: Uuid, tenant_id: Uuid) -> Self {
        let (sessions, omitted) = select_adoptable(counts, server_session, tenant_id);
        Self { sessions, omitted }
    }
}

/// Where one tenant's discovery stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiscoveryStatus {
    /// Claimed, queued or scanning.
    Running,
    /// Every entity row of the tenant was read.
    Complete,
    /// Stopped at its [`DiscoveryLimits`] bound with rows unread; claimed
    /// again by the first search after `retry_at`.
    Bounded {
        stop: TextScanStop,
        retry_at: tokio::time::Instant,
    },
    /// Every attempt failed; claimed again by the first search after
    /// `retry_at`.
    Failed {
        error: String,
        retry_at: tokio::time::Instant,
    },
}

/// The published discovery state of one tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryState {
    pub status: DiscoveryStatus,
    /// Adoption candidates found so far, with their entity counts: random
    /// sessions other than the server's own and the tenant-global one. A
    /// candidate not counted yet is 0. A retry merges into this (largest
    /// count wins), so what earlier attempts found is kept.
    pub counts: BTreeMap<Uuid, usize>,
    /// Most partition keys any attempt has read.
    pub partitions_scanned: usize,
    /// The partitions searches adopt now.
    pub adoption: LegacySessionAdoption,
}

impl DiscoveryState {
    fn running_from(previous: Option<&DiscoveryState>) -> Self {
        match previous {
            Some(previous) => Self {
                status: DiscoveryStatus::Running,
                ..previous.clone()
            },
            None => Self {
                status: DiscoveryStatus::Running,
                counts: BTreeMap::new(),
                partitions_scanned: 0,
                adoption: LegacySessionAdoption::default(),
            },
        }
    }

    /// Whether a search may claim this tenant's discovery again.
    fn claimable(&self, now: tokio::time::Instant) -> bool {
        match &self.status {
            DiscoveryStatus::Running | DiscoveryStatus::Complete => false,
            DiscoveryStatus::Bounded { retry_at, .. }
            | DiscoveryStatus::Failed { retry_at, .. } => now >= *retry_at,
        }
    }

    /// A note for the search response whenever adoption is incomplete, so a
    /// caller cannot mistake a partial adoption for a complete one.
    pub fn note(&self) -> Option<String> {
        let found = self.adoption.sessions.len();
        let mut parts = Vec::new();
        match &self.status {
            DiscoveryStatus::Complete => {}
            DiscoveryStatus::Running => parts.push(format!(
                "discovering them is still running in the background ({} partitions read so \
                 far), so this search read only the {found} found so far and some may be missing",
                self.partitions_scanned
            )),
            DiscoveryStatus::Bounded { stop, .. } => {
                let limit = match stop {
                    TextScanStop::RowBudget => "partition bound",
                    TextScanStop::Deadline => "deadline",
                };
                parts.push(format!(
                    "discovering them stopped at its {limit} after {} partitions, so this search \
                     read only the {found} found and some may be missing; it will be retried",
                    self.partitions_scanned
                ));
            }
            DiscoveryStatus::Failed { error, .. } => parts.push(format!(
                "discovering them failed ({error}), so this search read only the {found} found \
                 before it failed; it will be retried"
            )),
        }
        if self.adoption.omitted > 0 {
            parts.push(format!(
                "{} older server session(s) beyond the first {MAX_ADOPTED_SESSIONS} were not searched",
                self.adoption.omitted
            ));
        }
        (!parts.is_empty()).then(|| {
            format!(
                "Entries stored by earlier server processes are searched from their own sessions; {}.",
                parts.join("; ")
            )
        })
    }
}

/// Choose the partitions to adopt from `(session_id, entity count)` pairs.
///
/// Pure so the policy is testable without a store.
pub fn select_adoptable(
    counts: &BTreeMap<Uuid, usize>,
    server_session: Uuid,
    tenant_id: Uuid,
) -> (Vec<Uuid>, usize) {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    let mut stranded: Vec<(Uuid, usize)> = counts
        .iter()
        .filter(|(sid, _)| **sid != server_session && **sid != global && !sid.is_nil())
        .filter(|(sid, _)| crate::scope::is_random_session(**sid))
        .map(|(sid, n)| (*sid, *n))
        .collect();
    // Most entities first; the id breaks ties so the choice is stable across
    // processes and a capped adoption does not flicker between restarts.
    stranded.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let omitted = stranded.len().saturating_sub(MAX_ADOPTED_SESSIONS);
    stranded.truncate(MAX_ADOPTED_SESSIONS);
    (stranded.into_iter().map(|(sid, _)| sid).collect(), omitted)
}

/// A tenant whose discovery a search has claimed.
#[derive(Debug, Clone)]
pub struct DiscoveryRequest {
    pub ctx: TenantContext,
    /// The server-owned session, which is never adopted.
    pub server_session: Uuid,
}

/// Per-tenant discovery state, published lock-free.
///
/// Readers (every search) load one `Arc` snapshot and never wait. Writers
/// (claims and the discovery tasks) replace the whole map with
/// compare-and-swap (`ArcSwap::rcu`); the map holds one small entry per
/// tenant and changes a handful of times per discovery.
#[derive(Debug, Default)]
pub struct LegacySessionRegistry {
    tenants: arc_swap::ArcSwap<HashMap<Uuid, Arc<DiscoveryState>>>,
    /// The attached worker's queue and its [`DiscoveryLimits::retry_after`].
    worker: std::sync::OnceLock<(
        tokio::sync::mpsc::Sender<DiscoveryRequest>,
        std::time::Duration,
    )>,
    /// Edge for the "no discovery worker" warning: logged once, not per search.
    missing_worker_logged: AtomicBool,
}

impl LegacySessionRegistry {
    /// The published state of one tenant's discovery.
    pub fn state(&self, tenant_id: Uuid) -> Option<Arc<DiscoveryState>> {
        self.tenants.load().get(&tenant_id).cloned()
    }

    /// Partitions `server_session` reads as its own in this tenant, and a note
    /// when that set is incomplete. Never waits: it reads the latest published
    /// state, and claims a discovery when none has run or a failed or bounded
    /// one is due again.
    pub fn adoption_for(
        &self,
        ctx: &TenantContext,
        server_session: Uuid,
    ) -> (Vec<Uuid>, Option<String>) {
        let Some((worker, retry_after)) = self.worker.get() else {
            if !self.missing_worker_logged.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    tenant_id = %ctx.tenant_id,
                    "legacy session discovery has no worker in this process; searches do not \
                     read partitions earlier server processes stranded"
                );
            }
            return (
                Vec::new(),
                Some(
                    "Entries stored by earlier server processes were not searched: this process \
                     runs no discovery for their sessions."
                        .to_owned(),
                ),
            );
        };
        if self.claim(ctx.tenant_id, tokio::time::Instant::now()) {
            let request = DiscoveryRequest {
                ctx: ctx.clone(),
                server_session,
            };
            if let Err(e) = worker.try_send(request) {
                let error = format!("discovery could not be queued: {e}");
                tracing::warn!(tenant_id = %ctx.tenant_id, "legacy session adoption: {error}");
                // Not final: the next search after `retry_after` claims it again.
                self.publish_failed(
                    ctx.tenant_id,
                    error,
                    tokio::time::Instant::now() + *retry_after,
                );
            }
        }
        match self.state(ctx.tenant_id) {
            Some(state) => (state.adoption.sessions.clone(), state.note()),
            None => (
                Vec::new(),
                Some(
                    "Entries stored by earlier server processes were not searched: discovering \
                     their sessions has not started."
                        .to_owned(),
                ),
            ),
        }
    }

    /// Mark the tenant Running if no discovery has run, or a failed or
    /// bounded one is due. True when THIS call claimed it (single flight).
    pub fn claim(&self, tenant_id: Uuid, now: tokio::time::Instant) -> bool {
        let mut claimed = false;
        self.tenants.rcu(|map| {
            let previous = map.get(&tenant_id);
            // `rcu` may run this again after losing a race, so the flag is
            // recomputed from the map it was given every time.
            claimed = previous.is_none_or(|state| state.claimable(now));
            if !claimed {
                return Arc::clone(map);
            }
            let mut next = HashMap::clone(map);
            next.insert(
                tenant_id,
                Arc::new(DiscoveryState::running_from(previous.map(Arc::as_ref))),
            );
            Arc::new(next)
        });
        claimed
    }

    /// Replace one tenant's state with `update(previous)`.
    fn publish(&self, tenant_id: Uuid, update: impl Fn(Option<&DiscoveryState>) -> DiscoveryState) {
        self.tenants.rcu(|map| {
            let mut next = HashMap::clone(map);
            next.insert(
                tenant_id,
                Arc::new(update(map.get(&tenant_id).map(Arc::as_ref))),
            );
            Arc::new(next)
        });
    }

    /// Merge counts found so far into the published state.
    fn publish_progress(&self, tenant_id: Uuid, server_session: Uuid, found: &Found) {
        self.publish(tenant_id, |previous| {
            let mut state = DiscoveryState::running_from(previous);
            merge_found(&mut state, found);
            state.adoption =
                LegacySessionAdoption::from_counts(&state.counts, server_session, tenant_id);
            state
        });
    }

    /// Publish a finished attempt: complete, or bounded and due again at
    /// `retry_at`.
    fn publish_finished(
        &self,
        tenant_id: Uuid,
        server_session: Uuid,
        found: &Found,
        retry_at: tokio::time::Instant,
    ) {
        self.publish(tenant_id, |previous| {
            let mut state = DiscoveryState::running_from(previous);
            match found.stopped {
                // A complete attempt is authoritative: it replaces what
                // partial attempts merged.
                None => {
                    state.counts = found.counts.clone();
                    state.partitions_scanned = found.partitions_scanned;
                    state.status = DiscoveryStatus::Complete;
                }
                Some(stop) => {
                    merge_found(&mut state, found);
                    state.status = DiscoveryStatus::Bounded { stop, retry_at };
                }
            }
            state.adoption =
                LegacySessionAdoption::from_counts(&state.counts, server_session, tenant_id);
            state
        });
    }

    /// Publish a failed discovery, keeping what earlier progress found.
    fn publish_failed(&self, tenant_id: Uuid, error: String, retry_at: tokio::time::Instant) {
        self.publish(tenant_id, |previous| DiscoveryState {
            status: DiscoveryStatus::Failed {
                error: error.clone(),
                retry_at,
            },
            ..DiscoveryState::running_from(previous)
        });
    }

    fn attach_worker(
        &self,
        sender: tokio::sync::mpsc::Sender<DiscoveryRequest>,
        retry_after: std::time::Duration,
    ) -> anyhow::Result<()> {
        self.worker
            .set((sender, retry_after))
            .map_err(|_| anyhow::anyhow!("a legacy session discovery worker is already attached"))
    }
}

/// What one discovery attempt has found: the adoption candidates with their
/// entity counts (0 until counted), and what it cost.
#[derive(Debug, Default, Clone)]
struct Found {
    counts: BTreeMap<Uuid, usize>,
    partitions_scanned: usize,
    stopped: Option<TextScanStop>,
}

impl Found {
    /// Candidates from an enumeration so far, none counted yet.
    fn from_partitions(scan: &SessionPartitionScan, server_session: Uuid, tenant_id: Uuid) -> Self {
        let global = crate::scope::tenant_global_session_uuid(tenant_id);
        Self {
            counts: scan
                .sessions
                .iter()
                .filter(|sid| **sid != server_session && **sid != global && !sid.is_nil())
                .filter(|sid| crate::scope::is_random_session(**sid))
                .map(|sid| (*sid, 0))
                .collect(),
            partitions_scanned: scan.partitions_scanned,
            stopped: scan.stopped,
        }
    }
}

/// Merge `found` into `state`, largest count per session winning: a partial
/// count is a lower bound, so the larger of two is still one.
fn merge_found(state: &mut DiscoveryState, found: &Found) {
    for (session, count) in &found.counts {
        let entry = state.counts.entry(*session).or_insert(0);
        *entry = (*entry).max(*count);
    }
    state.partitions_scanned = state.partitions_scanned.max(found.partitions_scanned);
}

/// Start the background worker that runs the discoveries searches claim, and
/// attach it to `registry`.
///
/// Each claimed tenant runs as its own task; single flight bounds those to
/// one per tenant. A discovery task that panics is recorded as failed, so its
/// tenant is not left Running forever.
pub fn spawn_discovery_worker<S>(
    storage: Arc<S>,
    registry: Arc<LegacySessionRegistry>,
    limits: DiscoveryLimits,
) -> anyhow::Result<tokio::task::JoinHandle<()>>
where
    S: Storage + Send + Sync + 'static,
{
    anyhow::ensure!(limits.attempts > 0, "discovery needs at least one attempt");
    anyhow::ensure!(limits.progress_every > 0, "progress_every must be positive");
    let (sender, mut requests) = tokio::sync::mpsc::channel(DISCOVERY_QUEUE);
    registry.attach_worker(sender, limits.retry_after)?;
    Ok(tokio::spawn(async move {
        while let Some(request) = requests.recv().await {
            let tenant_id = request.ctx.tenant_id;
            let task = tokio::spawn(discover_in_background(
                Arc::clone(&storage),
                Arc::clone(&registry),
                request,
                limits,
            ));
            let registry = Arc::clone(&registry);
            tokio::spawn(async move {
                if let Err(e) = task.await {
                    tracing::error!(%tenant_id, error = %e, "legacy session discovery task died");
                    registry.publish_failed(
                        tenant_id,
                        format!("discovery task died: {e}"),
                        tokio::time::Instant::now() + limits.retry_after,
                    );
                }
            });
        }
        tracing::info!("legacy session discovery worker stopped: its queue closed");
    }))
}

/// Run one claimed discovery to completion, its bound, or its last attempt.
async fn discover_in_background<S: Storage + ?Sized>(
    storage: Arc<S>,
    registry: Arc<LegacySessionRegistry>,
    request: DiscoveryRequest,
    limits: DiscoveryLimits,
) {
    let tenant_id = request.ctx.tenant_id;
    let deadline = tokio::time::Instant::now() + limits.deadline;
    tracing::info!(
        %tenant_id,
        server_session = %request.server_session,
        "legacy session adoption: discovering partitions stranded by earlier server processes"
    );
    let mut last_error = String::new();
    for attempt in 1..=limits.attempts {
        match discover_once(storage.as_ref(), &registry, &request, limits, deadline).await {
            Ok(found) => {
                let retry_at = tokio::time::Instant::now() + limits.retry_after;
                registry.publish_finished(tenant_id, request.server_session, &found, retry_at);
                log_discovery_finished(&registry, tenant_id, attempt);
                return;
            }
            Err(e) => {
                last_error = format!("{e:#}");
                tracing::warn!(
                    %tenant_id,
                    attempt,
                    attempts = limits.attempts,
                    error = %last_error,
                    "legacy session discovery attempt failed"
                );
                if attempt < limits.attempts {
                    let backoff = std::time::Duration::from_secs(1 << attempt.min(6));
                    if tokio::time::timeout_at(deadline, tokio::time::sleep(backoff))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
    registry.publish_failed(
        tenant_id,
        last_error,
        tokio::time::Instant::now() + limits.retry_after,
    );
    tracing::warn!(
        %tenant_id,
        retry_after_s = limits.retry_after.as_secs(),
        "legacy session discovery failed; searches read what it found, and the first search after \
         the retry delay starts it again"
    );
}

/// One attempt: enumerate the tenant's partitions (one entry per partition,
/// never per entity row), then count only the adoption candidates, one
/// single-partition `COUNT(*)` each, so they can be ranked. Progress is
/// published as it goes. Stopping at `deadline` returns what was found, marked
/// stopped; a storage error is returned.
async fn discover_once<S: Storage + ?Sized>(
    storage: &S,
    registry: &LegacySessionRegistry,
    request: &DiscoveryRequest,
    limits: DiscoveryLimits,
    deadline: tokio::time::Instant,
) -> anyhow::Result<Found> {
    let tenant_id = request.ctx.tenant_id;
    let server_session = request.server_session;
    let budget = TextScanBudget {
        max_rows: limits.max_partitions,
        deadline,
    };
    let mut progress = |scan: &SessionPartitionScan| {
        tracing::debug!(
            %tenant_id,
            partitions_scanned = scan.partitions_scanned,
            "legacy session discovery progress"
        );
        registry.publish_progress(
            tenant_id,
            server_session,
            &Found::from_partitions(scan, server_session, tenant_id),
        );
    };
    // The backend checks the deadline between pages; this also bounds a
    // backend that does not, or a single page that never answers.
    let scan = match tokio::time::timeout_at(
        deadline,
        storage.entity_session_partitions(
            &request.ctx,
            budget,
            limits.progress_every,
            &mut progress,
        ),
    )
    .await
    {
        Ok(scan) => scan?,
        Err(_) => SessionPartitionScan {
            stopped: Some(TextScanStop::Deadline),
            ..SessionPartitionScan::default()
        },
    };
    let mut found = Found::from_partitions(&scan, server_session, tenant_id);
    registry.publish_progress(tenant_id, server_session, &found);
    let candidates: Vec<Uuid> = found.counts.keys().copied().collect();
    for (counted, session) in candidates.into_iter().enumerate() {
        match tokio::time::timeout_at(deadline, storage.entity_count(&request.ctx, session)).await {
            Ok(count) => {
                found.counts.insert(session, count?);
            }
            Err(_) => {
                found.stopped = Some(TextScanStop::Deadline);
                break;
            }
        }
        if (counted + 1) % limits.progress_every == 0 {
            registry.publish_progress(tenant_id, server_session, &found);
        }
    }
    Ok(found)
}

fn log_discovery_finished(registry: &LegacySessionRegistry, tenant_id: Uuid, attempt: u32) {
    let Some(state) = registry.state(tenant_id) else {
        tracing::error!(%tenant_id, "legacy session discovery finished but published no state");
        return;
    };
    for sid in &state.adoption.sessions {
        tracing::info!(
            %tenant_id,
            adopted_session = %sid,
            entities = state.counts.get(sid).copied().unwrap_or(0),
            "legacy session adoption: searching a partition an earlier server process stranded"
        );
    }
    if let Some(note) = state.note() {
        tracing::warn!(%tenant_id, partitions_scanned = state.partitions_scanned, "legacy session adoption limited: {note}");
    }
    tracing::info!(
        %tenant_id,
        attempt,
        adopted = state.adoption.sessions.len(),
        omitted = state.adoption.omitted,
        candidates = state.counts.len(),
        partitions_scanned = state.partitions_scanned,
        status = ?state.status,
        "legacy session adoption: discovery finished"
    );
}

/// Most tenant partitions one desktop-app retrieval reads.
///
/// The desktop app and its local AI speak for the tenant's owner, not for one
/// MCP client, so they read every partition the tenant has, not just one
/// session's. Each partition adds a round trip per search leg, so the fan-out
/// is bounded; the partitions with the most entities are kept and the cut is
/// logged.
pub const MAX_TENANT_SESSIONS: usize = 32;

/// Choose the partitions a tenant-wide read covers from `(session_id, entity
/// count)` pairs, excluding the two the search scope already reads (the tenant
/// global sentinel and nil). Pure so the policy is testable without a store.
pub fn select_tenant_sessions(
    counts: &BTreeMap<Uuid, usize>,
    tenant_id: Uuid,
) -> (Vec<Uuid>, usize) {
    let global = crate::scope::tenant_global_session_uuid(tenant_id);
    let mut sessions: Vec<(Uuid, usize)> = counts
        .iter()
        .filter(|(sid, _)| **sid != global && !sid.is_nil())
        .map(|(sid, n)| (*sid, *n))
        .collect();
    sessions.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let omitted = sessions.len().saturating_sub(MAX_TENANT_SESSIONS);
    sessions.truncate(MAX_TENANT_SESSIONS);
    (sessions.into_iter().map(|(sid, _)| sid).collect(), omitted)
}

/// A search filter that reads the whole tenant: the caller's session, the
/// tenant global partition and nil (scope `Both`), plus every other partition
/// the tenant has, up to [`MAX_TENANT_SESSIONS`].
///
/// This is for callers that are the tenant owner's own surface (the desktop
/// app's local AI). It is bounded by the tenant: every partition comes from
/// [`Storage::entity_session_counts`], which is scoped to `ctx.tenant_id`, and
/// every read that follows is keyed by `(tenant_id, session_id)`. Another
/// tenant's partitions are never discovered and cannot be read.
///
/// The scan is bounded by [`DISCOVERY_MAX_ROWS`] and [`DISCOVERY_DEADLINE`];
/// hitting either, or the session cap, is logged at WARN and returned as a
/// note. A storage failure is returned to the caller, which must say so.
pub async fn tenant_wide_filter(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
) -> anyhow::Result<(crate::hybrid_search::SearchFilter, Option<String>)> {
    let budget = TextScanBudget {
        max_rows: DISCOVERY_MAX_ROWS,
        deadline: tokio::time::Instant::now() + DISCOVERY_DEADLINE,
    };
    let scan = storage.entity_session_counts(ctx, budget).await?;
    let (sessions, omitted) = select_tenant_sessions(&scan.counts, ctx.tenant_id);
    let mut limits = Vec::new();
    if omitted > 0 {
        limits.push(format!(
            "{omitted} session(s) beyond the first {MAX_TENANT_SESSIONS} were not searched"
        ));
    }
    if let Some(stop) = scan.stopped {
        limits.push(format!("session discovery stopped early ({stop:?})"));
    }
    let note = (!limits.is_empty()).then(|| limits.join("; "));
    if let Some(note) = &note {
        tracing::warn!(tenant_id = %ctx.tenant_id, "tenant-wide search limited: {note}");
    }
    tracing::info!(
        tenant_id = %ctx.tenant_id,
        sessions = sessions.len(),
        rows_scanned = scan.rows_scanned,
        "tenant-wide search: partitions discovered"
    );
    let filter = crate::hybrid_search::SearchFilter {
        scope: crate::hybrid_search::SearchScope::Both,
        adopted_sessions: sessions,
        ..Default::default()
    };
    Ok((filter, note))
}

/// Fetch the entities a search returned, from whichever partition of the
/// filter's scope holds each one.
///
/// Search results carry an entity id but not its session, and
/// [`Storage::entity_get_batch`] is keyed by session. Hydrating from the caller's
/// session alone returned nothing for an entity found in another partition,
/// which the tag rules then treated as absent (DT-31). Ids already found are
/// not asked for again, so the common case (one or two partitions hold
/// everything) stops early. A storage failure is returned, not skipped.
pub async fn hydrate_across_partitions(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    caller_session: Uuid,
    filter: &crate::hybrid_search::SearchFilter,
    ids: &[Uuid],
) -> anyhow::Result<Vec<crate::types::EntityEntry>> {
    let mut remaining: Vec<Uuid> = ids.to_vec();
    let mut found = Vec::with_capacity(ids.len());
    for session in
        crate::hybrid_search::sessions_for_filter(caller_session, ctx.tenant_id, Some(filter))
    {
        if remaining.is_empty() {
            break;
        }
        let batch = storage.entity_get_batch(ctx, session, &remaining).await?;
        remaining.retain(|id| !batch.iter().any(|entry| entry.entity_id == *id));
        found.extend(batch);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v5(name: &str) -> Uuid {
        Uuid::new_v5(&Uuid::NAMESPACE_URL, name.as_bytes())
    }

    #[test]
    fn only_random_sessions_other_than_the_server_session_are_adopted() {
        let tenant = Uuid::new_v4();
        let server = crate::scope::server_owned_session_uuid("");
        let stranded = Uuid::new_v4();
        let mut counts = BTreeMap::new();
        counts.insert(stranded, 3);
        counts.insert(server, 5);
        counts.insert(Uuid::nil(), 2);
        counts.insert(crate::scope::tenant_global_session_uuid(tenant), 9);
        counts.insert(v5("agent-session"), 4);

        let (adopted, omitted) = select_adoptable(&counts, server, tenant);
        assert_eq!(adopted, vec![stranded]);
        assert_eq!(omitted, 0);
    }

    #[test]
    fn adoption_is_capped_largest_first_and_the_cap_is_reported() {
        let tenant = Uuid::new_v4();
        let server = crate::scope::server_owned_session_uuid("");
        let mut counts = BTreeMap::new();
        let biggest = Uuid::new_v4();
        counts.insert(biggest, 1_000);
        for _ in 0..MAX_ADOPTED_SESSIONS + 2 {
            counts.insert(Uuid::new_v4(), 1);
        }
        let (adopted, omitted) = select_adoptable(&counts, server, tenant);
        assert_eq!(adopted.len(), MAX_ADOPTED_SESSIONS);
        assert_eq!(adopted[0], biggest);
        assert_eq!(omitted, 3);
        let note = complete(LegacySessionAdoption {
            sessions: adopted,
            omitted,
        })
        .note()
        .expect("a capped adoption must say so");
        assert!(note.contains("were not searched"), "{note}");
    }

    fn complete(adoption: LegacySessionAdoption) -> DiscoveryState {
        DiscoveryState {
            status: DiscoveryStatus::Complete,
            counts: BTreeMap::new(),
            partitions_scanned: 0,
            adoption,
        }
    }

    fn tenant_ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    /// Single flight: of many searches arriving before discovery publishes
    /// anything, exactly one claims the tenant.
    #[tokio::test]
    async fn only_the_first_claim_on_a_tenant_wins() {
        let registry = Arc::new(LegacySessionRegistry::default());
        let tenant = Uuid::new_v4();
        let now = tokio::time::Instant::now();
        let claims = (0..32)
            .map(|_| {
                let registry = Arc::clone(&registry);
                tokio::spawn(async move { registry.claim(tenant, now) })
            })
            .collect::<Vec<_>>();
        let mut won = 0;
        for claim in claims {
            won += usize::from(claim.await.unwrap());
        }
        assert_eq!(won, 1);
        assert_eq!(
            registry.state(tenant).map(|state| state.status.clone()),
            Some(DiscoveryStatus::Running)
        );
        assert!(
            !registry.claim(tenant, now),
            "a running discovery is not claimable"
        );
    }

    /// Wait (in virtual time) until the tenant's discovery is no longer
    /// Running. Bounded so a stuck discovery fails the test.
    async fn settled(registry: &LegacySessionRegistry, tenant: Uuid) -> Arc<DiscoveryState> {
        for _ in 0..10_000 {
            if let Some(state) = registry.state(tenant)
                && state.status != DiscoveryStatus::Running
            {
                return state;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!(
            "discovery for {tenant} never settled: {:?}",
            registry.state(tenant)
        );
    }

    async fn put_entity(
        store: &crate::storage::mock::MockStorage,
        ctx: &TenantContext,
        session: Uuid,
    ) {
        store
            .entity_put(
                ctx,
                &entity(ctx.tenant_id, session, "old", "stored by an old process"),
            )
            .await
            .unwrap();
    }

    /// The defect this replaces: discovery ran inside the first search,
    /// holding a mutex every other search queued behind. A search must return
    /// at once with what is known, say discovery is running, and pick the
    /// partitions up once it finishes.
    #[tokio::test(start_paused = true)]
    async fn a_search_never_waits_for_discovery_and_says_it_is_running() {
        let store = Arc::new(crate::storage::mock::MockStorage::new());
        let ctx = tenant_ctx();
        let server = crate::scope::server_owned_session_uuid("");
        let stranded = Uuid::new_v4();
        put_entity(&store, &ctx, stranded).await;
        store.leg_delay.lock().unwrap().insert(
            "entity_session_partitions",
            std::time::Duration::from_secs(30),
        );
        let registry = Arc::new(LegacySessionRegistry::default());
        spawn_discovery_worker(
            Arc::clone(&store),
            Arc::clone(&registry),
            DiscoveryLimits::default(),
        )
        .unwrap();

        let asked = tokio::time::Instant::now();
        let (sessions, note) = registry.adoption_for(&ctx, server);
        assert_eq!(
            asked.elapsed(),
            std::time::Duration::ZERO,
            "adoption_for must not wait"
        );
        assert!(sessions.is_empty());
        let note = note.expect("a search during discovery must say so");
        assert!(note.contains("still running"), "{note}");

        let state = settled(&registry, ctx.tenant_id).await;
        assert_eq!(state.status, DiscoveryStatus::Complete);
        let (sessions, note) = registry.adoption_for(&ctx, server);
        assert_eq!(sessions, vec![stranded]);
        assert_eq!(note, None);
    }

    /// A discovery that stopped at its bound used to be cached for the life of
    /// the process. It must be retried, keep what it found, and complete.
    #[tokio::test(start_paused = true)]
    async fn a_bounded_discovery_is_retried_until_complete() {
        let store = Arc::new(crate::storage::mock::MockStorage::new());
        let ctx = tenant_ctx();
        let server = crate::scope::server_owned_session_uuid("");
        let stranded = Uuid::new_v4();
        put_entity(&store, &ctx, stranded).await;
        let limits = DiscoveryLimits {
            deadline: std::time::Duration::from_secs(10),
            retry_after: std::time::Duration::from_secs(60),
            ..DiscoveryLimits::default()
        };
        // The first attempt outlives its deadline.
        store.leg_delay.lock().unwrap().insert(
            "entity_session_partitions",
            std::time::Duration::from_secs(20),
        );
        let registry = Arc::new(LegacySessionRegistry::default());
        spawn_discovery_worker(Arc::clone(&store), Arc::clone(&registry), limits).unwrap();

        registry.adoption_for(&ctx, server);
        let state = settled(&registry, ctx.tenant_id).await;
        assert!(
            matches!(
                state.status,
                DiscoveryStatus::Bounded {
                    stop: TextScanStop::Deadline,
                    ..
                }
            ),
            "{state:?}"
        );
        let (_, note) = registry.adoption_for(&ctx, server);
        let note = note.expect("a bounded discovery must say so");
        assert!(
            note.contains("deadline") && note.contains("retried"),
            "{note}"
        );

        // Not final: once the retry delay passes, the next search claims it.
        store.leg_delay.lock().unwrap().clear();
        tokio::time::sleep(limits.retry_after).await;
        let (_, note) = registry.adoption_for(&ctx, server);
        assert!(note.is_some_and(|note| note.contains("still running")));
        let state = settled(&registry, ctx.tenant_id).await;
        assert_eq!(state.status, DiscoveryStatus::Complete);
        assert_eq!(registry.adoption_for(&ctx, server), (vec![stranded], None));
    }

    /// A failed discovery says so, keeps what earlier progress found, and is
    /// retried by a later search rather than by every one.
    #[tokio::test(start_paused = true)]
    async fn a_failed_discovery_is_reported_and_retried_after_its_delay() {
        let store = Arc::new(crate::storage::mock::MockStorage::new());
        let ctx = tenant_ctx();
        let server = crate::scope::server_owned_session_uuid("");
        let stranded = Uuid::new_v4();
        put_entity(&store, &ctx, stranded).await;
        *store.force_session_partitions_error.lock().await = Some("replica unavailable".into());
        let limits = DiscoveryLimits {
            attempts: 2,
            ..DiscoveryLimits::default()
        };
        let registry = Arc::new(LegacySessionRegistry::default());
        spawn_discovery_worker(Arc::clone(&store), Arc::clone(&registry), limits).unwrap();

        registry.adoption_for(&ctx, server);
        let state = settled(&registry, ctx.tenant_id).await;
        assert!(
            matches!(state.status, DiscoveryStatus::Failed { .. }),
            "{state:?}"
        );
        let (sessions, note) = registry.adoption_for(&ctx, server);
        assert!(sessions.is_empty());
        let note = note.expect("a failed discovery must say so");
        assert!(note.contains("replica unavailable"), "{note}");
        assert!(
            matches!(
                registry.state(ctx.tenant_id).unwrap().status,
                DiscoveryStatus::Failed { .. }
            ),
            "a search inside the retry delay must not restart discovery"
        );

        *store.force_session_partitions_error.lock().await = None;
        tokio::time::sleep(limits.retry_after).await;
        registry.adoption_for(&ctx, server);
        assert_eq!(
            settled(&registry, ctx.tenant_id).await.status,
            DiscoveryStatus::Complete
        );
        assert_eq!(registry.adoption_for(&ctx, server), (vec![stranded], None));
    }

    /// Discovery used to read every entity row of the tenant to learn its
    /// session ids, a cost that grew with the number of entities. It must read
    /// one entry per partition, count only the adoption candidates, and still
    /// choose exactly the set the row scan chose.
    #[tokio::test(start_paused = true)]
    async fn discovery_reads_partitions_not_rows_and_chooses_the_same_sessions() {
        let store = Arc::new(crate::storage::mock::MockStorage::new());
        let ctx = tenant_ctx();
        let other = tenant_ctx();
        let server = crate::scope::server_owned_session_uuid("");
        // More candidates than MAX_ADOPTED_SESSIONS, of different sizes, so
        // the ranking (and so the counts) decides which are kept.
        let mut partitions = Vec::new();
        for i in 0..MAX_ADOPTED_SESSIONS + 4 {
            partitions.push((Uuid::new_v4(), 1 + i % 5));
        }
        partitions.push((Uuid::new_v4(), 300));
        partitions.push((server, 7));
        partitions.push((crate::scope::tenant_global_session_uuid(ctx.tenant_id), 9));
        partitions.push((v5("agent-session"), 4));
        partitions.push((Uuid::nil(), 2));
        for (session, entities) in &partitions {
            for _ in 0..*entities {
                put_entity(&store, &ctx, *session).await;
            }
        }
        put_entity(&store, &other, Uuid::new_v4()).await;
        let rows: usize = partitions.iter().map(|(_, n)| n).sum();

        // What the row scan chose: counts over every row of the tenant.
        let mut row_counts = BTreeMap::new();
        for entry in store.entities.lock().await.iter() {
            if entry.tenant_id == ctx.tenant_id {
                *row_counts.entry(entry.session_id).or_insert(0) += 1;
            }
        }
        let (expected, expected_omitted) = select_adoptable(&row_counts, server, ctx.tenant_id);

        let registry = Arc::new(LegacySessionRegistry::default());
        spawn_discovery_worker(
            Arc::clone(&store),
            Arc::clone(&registry),
            DiscoveryLimits::default(),
        )
        .unwrap();
        registry.adoption_for(&ctx, server);
        let state = settled(&registry, ctx.tenant_id).await;

        assert_eq!(state.status, DiscoveryStatus::Complete);
        assert_eq!(
            state.partitions_scanned,
            partitions.len(),
            "one read per partition of the tenant, not one per row ({rows} rows)"
        );
        assert_eq!(
            store
                .entity_list_all_calls
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "discovery must not read every entity row"
        );
        assert_eq!(state.adoption.sessions, expected);
        assert_eq!(state.adoption.omitted, expected_omitted);
        assert_eq!(
            state.adoption.sessions[0],
            partitions[MAX_ADOPTED_SESSIONS + 4].0
        );
    }

    /// A process with no worker attached does not pretend to have adopted
    /// anything.
    #[test]
    fn without_a_worker_adoption_says_nothing_was_searched() {
        let registry = LegacySessionRegistry::default();
        let (sessions, note) =
            registry.adoption_for(&tenant_ctx(), crate::scope::server_owned_session_uuid(""));
        assert!(sessions.is_empty());
        assert!(note.is_some_and(|note| note.contains("runs no discovery")));
    }

    #[test]
    fn a_complete_adoption_has_no_note() {
        assert_eq!(complete(LegacySessionAdoption::default()).note(), None);
    }

    #[test]
    fn tenant_sessions_skip_the_two_the_scope_already_reads_and_are_capped() {
        let tenant = Uuid::new_v4();
        let mut counts = BTreeMap::new();
        counts.insert(Uuid::nil(), 1);
        counts.insert(crate::scope::tenant_global_session_uuid(tenant), 1);
        let agent = v5("agent-session");
        counts.insert(agent, 2);
        let (sessions, omitted) = select_tenant_sessions(&counts, tenant);
        assert_eq!(sessions, vec![agent]);
        assert_eq!(omitted, 0);
        for i in 0..MAX_TENANT_SESSIONS + 3 {
            counts.insert(v5(&format!("s{i}")), 1);
        }
        let (sessions, omitted) = select_tenant_sessions(&counts, tenant);
        assert_eq!(sessions.len(), MAX_TENANT_SESSIONS);
        assert_eq!(sessions[0], agent, "largest partition first");
        assert_eq!(omitted, 4);
    }

    fn entity(tenant: Uuid, session: Uuid, name: &str, content: &str) -> crate::types::EntityEntry {
        crate::types::EntityEntry {
            tenant_id: tenant,
            entity_id: Uuid::new_v4(),
            session_id: session,
            entity_name: name.to_owned(),
            entity_type: "fact".to_owned(),
            context_snippet: content.to_owned(),
            confidence: 1.0,
            state: crate::types::MemoryState::Active,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        }
    }

    /// DT-28 / DT-31: what the desktop app's local AI asks. The listener has no
    /// session of its own (it searches as nil), so an entry an MCP client stored
    /// in the server's session, and a note the app stored in the tenant-global
    /// partition, were both outside `SessionOnly`. Content words must find
    /// both, and another tenant's entry with the same words must not appear.
    #[tokio::test]
    async fn the_tenant_wide_filter_finds_mcp_entries_and_app_notes_by_content_only_within_the_tenant()
     {
        use crate::hybrid_search::{FusionConfig, hybrid_search};
        use crate::storage::mock::MockStorage;

        let store = MockStorage::new();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let other = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let mcp_session = crate::scope::server_owned_session_uuid("");
        let global = crate::scope::tenant_global_session_uuid(ctx.tenant_id);
        store
            .entity_put(
                &ctx,
                &entity(
                    ctx.tenant_id,
                    mcp_session,
                    "Kitchen chores",
                    "Remember to descale the kettle monthly",
                ),
            )
            .await
            .unwrap();
        store
            .entity_put(
                &ctx,
                &entity(
                    ctx.tenant_id,
                    global,
                    "fern watering",
                    "fern needs water on sundays",
                ),
            )
            .await
            .unwrap();
        store
            .entity_put(
                &other,
                &entity(
                    other.tenant_id,
                    crate::scope::server_owned_session_uuid(""),
                    "Their chores",
                    "descale the kettle, water the fern (other tenant)",
                ),
            )
            .await
            .unwrap();

        let fusion = FusionConfig::profile("auto").unwrap();
        let ask = |query: &'static str, filter: Option<crate::hybrid_search::SearchFilter>| {
            let (store, ctx, fusion) = (&store, &ctx, &fusion);
            async move {
                hybrid_search(
                    store,
                    ctx,
                    Uuid::nil(),
                    query,
                    None,
                    5,
                    None,
                    None,
                    None,
                    fusion,
                    filter.as_ref(),
                )
                .await
                .unwrap()
            }
        };

        // Red: today's listener call (no filter) sees neither.
        assert!(ask("descale the kettle", None).await.is_empty());
        assert!(ask("fern", None).await.is_empty());

        let (filter, note) = tenant_wide_filter(&store, &ctx).await.unwrap();
        assert_eq!(note, None);
        let kettle = ask("descale the kettle", Some(filter.clone())).await;
        assert_eq!(kettle.len(), 1, "{kettle:?}");
        assert!(
            kettle[0].content.contains("descale the kettle monthly"),
            "{kettle:?}"
        );
        assert!(!kettle[0].content.contains("other tenant"), "{kettle:?}");
        // The hits carry no session; hydrating them must still reach every
        // partition, and only this tenant's.
        let ids: Vec<Uuid> = kettle.iter().map(|hit| hit.id).collect();
        let hydrated = hydrate_across_partitions(&store, &ctx, Uuid::nil(), &filter, &ids)
            .await
            .unwrap();
        assert_eq!(hydrated.len(), 1);
        assert_eq!(hydrated[0].session_id, mcp_session);
        let fern = ask("fern", Some(filter)).await;
        assert_eq!(fern.len(), 1, "{fern:?}");
        assert!(fern[0].content.contains("fern needs water"), "{fern:?}");
        assert!(!fern[0].content.contains("other tenant"), "{fern:?}");
    }
}

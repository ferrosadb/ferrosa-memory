//! The authority scores a forget lowers, and how a restore puts them back.
//!
//! Search ranks by an entry's reputation and rank, and drops one whose
//! reputation is `-1`. A forget sets the forgotten entry to that, and lowers
//! the entries that link to it for review.
//!
//! What the scores were is recorded in the forget's journal before anything is
//! lowered. A restore puts a score back only where it still is what the forget
//! left, so a change made since then stands, and keeps an entry lowered while
//! something else it links to is still forgotten. Consolidation removes the rows
//! of entries that score low, which these do, so a score that is not there
//! counts as what the forget left.
//!
//! Releases before this module lowered the scores and recorded nothing, and
//! their restores left them. Those scores come back neutral: what they were is
//! not known, and neutral is what an entry starts with.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::*;
use crate::types::{DecayZone, WarmthEntry};

/// The reputation of a forgotten entry. Search drops it at any relevance.
pub(super) const FORGOTTEN: f64 = -1.0;
/// The reputation of an entry that links to a forgotten one.
pub(super) const DEPENDENT: f64 = -0.35;

/// What a forget lowered, for its caller.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LoweredAuthority {
    pub forgotten_hard_negative: Vec<Uuid>,
    pub dependents_demoted: Vec<Uuid>,
    pub dependent_reputation: f64,
}

impl LoweredAuthority {
    /// What [`lower`] does for `targets`.
    pub(super) fn of(targets: &[ParsedTarget]) -> Self {
        let recorded = targets.iter().filter_map(|t| t.prior_authority.as_ref());
        let dependents: BTreeSet<Uuid> = recorded
            .flat_map(|prior| &prior.dependents)
            .map(|dependent| dependent.id)
            .collect();
        Self {
            forgotten_hard_negative: targets.iter().map(|t| t.object_id).collect(),
            dependents_demoted: dependents.into_iter().collect(),
            dependent_reputation: DEPENDENT,
        }
    }
}

/// A target's scores before its forget, and those of the entries linking to it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct PriorAuthority {
    reputation: f64,
    pagerank: f64,
    dependents: Vec<PriorDependent>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct PriorDependent {
    id: Uuid,
    reputation: f64,
}

/// Record in `targets` the scores [`lower`] is about to change.
pub(super) async fn record(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    targets: &mut [ParsedTarget],
) -> anyhow::Result<()> {
    let forgotten: HashSet<Uuid> = targets.iter().map(|t| t.object_id).collect();
    for target in targets.iter_mut() {
        let mut ids = linking_to(storage, ctx, target.session_id, target.object_id).await?;
        ids.retain(|id| !forgotten.contains(id));
        let (reputation, pagerank) = scores(storage, ctx, target.object_id).await?;
        let mut dependents = Vec::with_capacity(ids.len());
        for id in ids {
            let (reputation, _) = scores(storage, ctx, id).await?;
            dependents.push(PriorDependent { id, reputation });
        }
        target.prior_authority = Some(PriorAuthority {
            reputation,
            pagerank,
            dependents,
        });
    }
    unlower(storage, ctx, targets).await
}

/// Where a recorded score is one another forget had already lowered, record
/// what it was before that one instead.
async fn unlower(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    targets: &mut [ParsedTarget],
) -> anyhow::Result<()> {
    let mut recorded: Vec<(Uuid, &mut f64)> = Vec::new();
    for target in targets {
        if let Some(prior) = &mut target.prior_authority {
            recorded.push((target.object_id, &mut prior.reputation));
            recorded.extend(
                prior
                    .dependents
                    .iter_mut()
                    .map(|d| (d.id, &mut d.reputation)),
            );
        }
    }
    recorded.retain(|(_, reputation)| **reputation == DEPENDENT);
    let ids = recorded.iter().map(|(id, _)| *id).collect();
    let before = lowered_by_others(storage, ctx, &ids, None).await?;
    for (id, reputation) in recorded {
        if let Some(prior) = before.get(&id) {
            *reputation = *prior;
        }
    }
    Ok(())
}

/// Lower the scores of the forgotten `target` and of the entries linking to it.
/// Repeatable. Only what the journal recorded is lowered, so a restore can
/// always undo it: a journal of an earlier release lowers nothing here.
pub(super) async fn lower(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    target: &ParsedTarget,
) -> anyhow::Result<()> {
    let Some(prior) = &target.prior_authority else {
        return Ok(());
    };
    set_scores(
        storage,
        ctx,
        target.object_id,
        target.session_id,
        0.0,
        |row| {
            row.reputation = FORGOTTEN;
            row.pagerank = 0.0;
        },
    )
    .await?;
    for dependent in &prior.dependents {
        set_scores(storage, ctx, dependent.id, target.session_id, 0.0, |row| {
            row.reputation = row.reputation.min(DEPENDENT);
        })
        .await?;
    }
    Ok(())
}

/// Undo what the forget `forget_id` did to the scores of `entity_id` and of
/// the entries linking to it. The entry's links must be visible again.
/// Repeatable: a score that is back is not touched.
pub(super) async fn put_back(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
    forget_id: Option<Uuid>,
) -> anyhow::Result<()> {
    let prior = match recorded_prior(storage, ctx, entity_id, forget_id).await? {
        Some(prior) => prior,
        None => {
            tracing::info!(%entity_id, ?forget_id,
                "restore: the scores before this forget were not recorded; using neutral ones");
            let ids = linking_to(storage, ctx, session_id, entity_id).await?;
            PriorAuthority {
                dependents: ids
                    .into_iter()
                    .map(|id| PriorDependent {
                        id,
                        reputation: 0.0,
                    })
                    .collect(),
                ..Default::default()
            }
        }
    };
    let mut ids: HashSet<Uuid> = prior.dependents.iter().map(|d| d.id).collect();
    ids.insert(entity_id);
    let still_lowered = lowered_by_others(storage, ctx, &ids, Some(entity_id)).await?;

    // The forget left the entry out of search. Whatever is recorded, a restored
    // entry is in it.
    let own = if still_lowered.contains_key(&entity_id) {
        DEPENDENT
    } else if prior.reputation <= FORGOTTEN {
        0.0
    } else {
        prior.reputation
    };
    set_scores(storage, ctx, entity_id, session_id, FORGOTTEN, |row| {
        if row.reputation == FORGOTTEN {
            row.reputation = own;
        }
        if row.pagerank == 0.0 {
            row.pagerank = prior.pagerank;
        }
    })
    .await?;
    for dependent in &prior.dependents {
        if !still_lowered.contains_key(&dependent.id) {
            set_scores(storage, ctx, dependent.id, session_id, DEPENDENT, |row| {
                if row.reputation == DEPENDENT {
                    row.reputation = dependent.reputation;
                }
            })
            .await?;
        }
    }
    Ok(())
}

/// Whether an entry that is not retracted has the scores of a forgotten one,
/// which is how releases before this module restored it.
pub(super) async fn left_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<bool> {
    Ok(scores(storage, ctx, entity_id).await? == (FORGOTTEN, 0.0))
}

/// Whether a forget left `entity_id` with the score that hides an entry from
/// search. A hard forget leaves it when nothing else of the entry is left.
pub(super) async fn is_hidden(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<bool> {
    let (reputation, _) = scores(storage, ctx, entity_id).await?;
    Ok(reputation <= FORGOTTEN)
}

/// What the journal of `forget_id` recorded for `entity_id`. `None` when there
/// is no journal or it is from a release that recorded no scores.
async fn recorded_prior(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    forget_id: Option<Uuid>,
) -> anyhow::Result<Option<PriorAuthority>> {
    let Some(forget_id) = forget_id else {
        return Ok(None);
    };
    let Some(journal) = storage.forget_journal_get(ctx, forget_id).await? else {
        return Ok(None);
    };
    let targets = decode_targets(&journal.target_ids)
        .map_err(|e| anyhow::anyhow!("restore {entity_id}: forget journal {forget_id}: {e}"))?;
    Ok(targets
        .into_iter()
        .find(|t| t.object_id == entity_id)
        .and_then(|t| t.prior_authority))
}

/// Which of `ids` are lowered because another entry than `except` is forgotten,
/// with the reputation each had before. Reads the tenant's journal, so only
/// when there is something to ask.
async fn lowered_by_others(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    ids: &HashSet<Uuid>,
    except: Option<Uuid>,
) -> anyhow::Result<HashMap<Uuid, f64>> {
    let mut lowered = HashMap::new();
    let mut pages = crate::shared_copies::Pages::default();
    while !ids.is_empty() && !pages.finished {
        let page = storage
            .forget_journal_page(ctx, pages.cursor.clone())
            .await?;
        for entry in page.rows {
            let targets = match decode_targets(&entry.target_ids) {
                Ok(targets) => targets,
                Err(e) => {
                    tracing::warn!(forget_id = %entry.forget_id, error = %e,
                        "a forget journal is unreadable; the scores it lowered are not considered");
                    continue;
                }
            };
            for target in targets.iter().filter(|t| Some(t.object_id) != except) {
                let dependents = target.prior_authority.iter().flat_map(|p| &p.dependents);
                let named: Vec<_> = dependents.filter(|d| ids.contains(&d.id)).collect();
                if !named.is_empty() && is_forgotten(storage, ctx, &entry, target).await? {
                    lowered.extend(named.iter().map(|d| (d.id, d.reputation)));
                }
            }
        }
        pages.advance(page.next)?;
    }
    Ok(lowered)
}

/// Whether `target` is still forgotten by the forget of `entry`.
async fn is_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entry: &ForgetJournalEntry,
    target: &ParsedTarget,
) -> anyhow::Result<bool> {
    if entry.mode == ForgetMode::Hard.as_str() {
        return Ok(true);
    }
    let retraction = storage.retraction_get_latest(ctx, target.object_id).await?;
    Ok(retraction.is_some_and(|r| r.forget_id == entry.forget_id))
}

/// The entries with a visible link to `entity_id`.
async fn linking_to(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<BTreeSet<Uuid>> {
    let inbound = storage
        .typed_edge_list_to(ctx, session_id, entity_id)
        .await?;
    Ok(inbound
        .into_iter()
        .map(|edge| edge.src_id)
        .filter(|src_id| *src_id != entity_id)
        .collect())
}

/// An entry's reputation and rank; both zero until something scores it.
async fn scores(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<(f64, f64)> {
    let row = storage.warmth_get(ctx, entity_id).await?;
    Ok(row.map_or((0.0, 0.0), |row| (row.reputation, row.pagerank)))
}

/// Change an entry's scores and nothing else of its row. Writes only if they
/// changed; an entry without a row is changed from the reputation `absent`, and
/// gets a row in `session_id` unless its scores are then what no row means.
async fn set_scores(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    session_id: Uuid,
    absent: f64,
    change: impl FnOnce(&mut WarmthEntry),
) -> anyhow::Result<()> {
    let now = jiff::Timestamp::now();
    let stored = storage.warmth_get(ctx, entity_id).await?;
    let before = stored
        .as_ref()
        .map_or((0.0, 0.0), |row| (row.reputation, row.pagerank));
    let mut row = stored.unwrap_or(WarmthEntry {
        tenant_id: ctx.tenant_id,
        entity_id,
        session_id,
        warmth: 0.0,
        pagerank: 0.0,
        reputation: absent,
        last_accessed_at: now,
        access_count: 0,
        decay_zone: DecayZone::Knowledge,
        updated_at: now,
        decayed_at: None,
    });
    change(&mut row);
    if (row.reputation, row.pagerank) == before {
        return Ok(());
    }
    row.updated_at = now;
    storage.warmth_put(ctx, &row).await
}

//! Module: The Review inbox's three views of the knowledge store.
//! Correctness: Correct when every stored item is in exactly one of open,
//! expired and decided at a given instant (review-inbox I4), when expiry has
//! one definition derived at read time (I3), when a page is in priority, then
//! newest, then id order (I5), and when following `next_cursor` reaches every
//! item in the view (C9).
//! Last revised: 2026-11-06
//! Last changed: approved work lapses at read time too (C13): a lapsed
//! approved item is expired, not decided.
//!
//! # Access path and its bound
//!
//! Each view reads only the `knowledge_by_review` partitions of the stored
//! states it can contain (open: proposed, revisit; expired: expired, proposed,
//! revisit, approved; decided: approved, rejected, superseded). Every
//! partition is in the same `review_key` order, so a page is a k-way merge
//! of k ascending seeks resumed from ONE cursor, the key of the last row
//! considered.
//!
//! A view that shares a partition with another tells them apart by
//! `expires_at` on the index row (open and expired share proposed and revisit;
//! expired and decided share approved), so a row of the other view is skipped
//! without a point read. Skipping makes the rows read per page depend on how
//! many such rows sit between this view's, so the walk is capped: at most
//! [`REVIEW_SCAN_ROUNDS`] rounds of `limit + 1` rows per partition, which is
//! `4 × 8 × 51 = 1,632` index rows at the 50-row page maximum, plus one point
//! read of `knowledge_item` per row returned. Only one round's rows are held
//! at once. A page cut short by the cap still carries a `next_cursor`, so the
//! list stays reachable in full and the cost of a backlog shows up as more
//! requests rather than as one unbounded one.

use chrono::{DateTime, Utc};

use crate::knowledge::{KnowledgeItem, KnowledgeState, KnowledgeStore, ReviewEntry, is_review_key};
use crate::types::TenantContext;

/// Rounds of partition reads one page may make before it returns short.
pub const REVIEW_SCAN_ROUNDS: usize = 8;

/// The most rows one page may ask for.
pub const REVIEW_PAGE_MAX: usize = 50;

/// The one order the views are served in.
///
/// Named as what it is. The list used to advertise `expiry`, `recent` and
/// `priority` and serve only expiry order, so two of three controls did
/// nothing (C3).
pub const REVIEW_SORT: &str = "priority_recent";

/// A Review inbox filter. Together the three partition the store (I4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewView {
    /// Still needs a person and has not lapsed.
    Open,
    /// Lapsed: stored `expired`, or stored proposed, revisit or approved with
    /// its expiry passed (C13).
    Expired,
    /// Settled and not lapsed: rejected, superseded, or approved and still
    /// within its expiry.
    Decided,
}

impl ReviewView {
    /// Every view, in the order a device offers them.
    pub const ALL: [Self; 3] = [Self::Open, Self::Expired, Self::Decided];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Expired => "expired",
            Self::Decided => "decided",
        }
    }

    /// `None` for anything else. An unknown view is refused by the caller,
    /// never read as open: a filter that silently means something else is
    /// worse than one that says it does not exist.
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|view| view.as_str() == raw)
    }

    /// The stored states whose review partitions can hold this view's items.
    pub fn partitions(self) -> &'static [KnowledgeState] {
        use KnowledgeState::*;
        match self {
            Self::Open => &[Proposed, Revisit],
            Self::Expired => &[Expired, Proposed, Revisit, Approved],
            Self::Decided => &[Approved, Rejected, Superseded],
        }
    }
}

/// The one definition of where an item is shown (I3).
///
/// Exhaustive over the states, so a state added later cannot fall into no
/// view (I4) without this failing to compile.
pub fn view_of(
    state: KnowledgeState,
    expires_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> ReviewView {
    use KnowledgeState::*;
    // Every state with an expire transition lapses at read time (C13):
    // proposed, revisit AND approved. Approval resets an expiry rather than
    // removing it, so approved work goes stale like a claim does.
    let lapsed = expires_at.is_some_and(|expires| expires < now);
    match state {
        Proposed | Revisit if lapsed => ReviewView::Expired,
        Proposed | Revisit => ReviewView::Open,
        Approved if lapsed => ReviewView::Expired,
        Approved => ReviewView::Decided,
        Expired => ReviewView::Expired,
        Rejected | Superseded => ReviewView::Decided,
    }
}

/// Whether a stored state can lapse at read time: exactly the states
/// [`crate::knowledge::transition`] lets reach `expired`.
fn can_lapse(state: KnowledgeState) -> bool {
    use KnowledgeState::*;
    matches!(state, Proposed | Revisit | Approved)
}

/// One row of a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewRow {
    pub item: KnowledgeItem,
    pub view: ReviewView,
}

impl ReviewRow {
    /// The state a device shows: `expired` for a lapsed item even while the
    /// store still says proposed, revisit or approved, because that is what
    /// it is (I3, C13).
    pub fn shown_state(&self) -> &'static str {
        match self.derived_from() {
            Some(_) => KnowledgeState::Expired.as_str(),
            None => self.item.state.as_str(),
        }
    }

    /// The stored state, when the shown one was derived rather than stored.
    /// Sent beside it so the derivation is visible rather than hidden.
    pub fn derived_from(&self) -> Option<KnowledgeState> {
        (self.view == ReviewView::Expired && can_lapse(self.item.state)).then_some(self.item.state)
    }
}

/// A page of a view and where to resume.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReviewPage {
    pub rows: Vec<ReviewRow>,
    /// `Some` while the walk is unfinished. The next page may be short, or
    /// even empty, when the scan cap cut this one off; `None` is the end.
    pub next_cursor: Option<String>,
}

/// One page of `view`, ordered priority descending, newest first, then id.
///
/// `now` is taken once by the caller for the whole request, so a claim
/// lapsing mid-request cannot be counted in two views or in none.
pub async fn review_page<K: KnowledgeStore>(
    store: &K,
    ctx: &TenantContext,
    view: ReviewView,
    cursor: Option<&str>,
    limit: usize,
    now: DateTime<Utc>,
) -> anyhow::Result<ReviewPage> {
    anyhow::ensure!(limit > 0, "a page of no claims is not a page");
    // The bound stated at the top of this module assumes it.
    anyhow::ensure!(
        limit <= REVIEW_PAGE_MAX,
        "a page of {limit} claims is over the {REVIEW_PAGE_MAX}-row maximum"
    );
    if let Some(cursor) = cursor {
        anyhow::ensure!(
            is_review_key(cursor),
            "that cursor did not come from this list; start again without one"
        );
    }
    let batch = limit.saturating_add(1);
    let mut position: Option<String> = cursor.map(str::to_owned);
    let mut rows: Vec<ReviewRow> = Vec::with_capacity(limit);

    for _ in 0..REVIEW_SCAN_ROUNDS {
        let round = read_round(store, ctx, view, position.as_deref(), batch).await?;
        for (index, (state, entry)) in round.merged.iter().enumerate() {
            if view_of(*state, entry.expires_at, now) != view {
                continue;
            }
            if let Some(row) = resolve(store, ctx, view, *state, entry, now).await? {
                rows.push(row);
            }
            if rows.len() == limit {
                let rest = &round.merged[index + 1..];
                let more = round.partition_goes_on
                    || rest
                        .iter()
                        .any(|(state, entry)| view_of(*state, entry.expires_at, now) == view);
                return Ok(ReviewPage {
                    rows,
                    next_cursor: more.then_some(entry.review_key.clone()),
                });
            }
        }
        if !round.partition_goes_on {
            return Ok(ReviewPage {
                rows,
                next_cursor: None,
            });
        }
        // Everything up to the frontier has been considered in every
        // partition; resume past it.
        position = round.frontier;
    }
    tracing::info!(
        view = view.as_str(),
        returned = rows.len(),
        limit,
        rounds = REVIEW_SCAN_ROUNDS,
        "review page cut short by the scan cap; the cursor continues the walk"
    );
    Ok(ReviewPage {
        rows,
        next_cursor: position,
    })
}

/// One round: a seek into each partition, merged up to the point every
/// partition is known to be complete.
struct Round {
    merged: Vec<(KnowledgeState, ReviewEntry)>,
    /// Whether any partition holds rows past what was read.
    partition_goes_on: bool,
    /// The last key every partition is complete up to, when one goes on.
    frontier: Option<String>,
}

async fn read_round<K: KnowledgeStore>(
    store: &K,
    ctx: &TenantContext,
    view: ReviewView,
    after: Option<&str>,
    batch: usize,
) -> anyhow::Result<Round> {
    let mut merged = Vec::new();
    let mut frontier: Option<String> = None;
    for state in view.partitions() {
        let slice = store.review_slice(ctx, *state, after, batch).await?;
        // A partition that goes on is only known complete up to its last
        // key; rows of other partitions beyond it may be preceded by rows of
        // this one not read yet.
        if slice.more
            && let Some(last) = slice.entries.last()
            && frontier.as_ref().is_none_or(|f| last.review_key < *f)
        {
            frontier = Some(last.review_key.clone());
        }
        merged.extend(slice.entries.into_iter().map(|entry| (*state, entry)));
    }
    if let Some(frontier) = &frontier {
        merged.retain(|(_, entry)| entry.review_key <= *frontier);
    }
    merged.sort_by(|(_, a), (_, b)| a.review_key.cmp(&b.review_key));
    Ok(Round {
        merged,
        partition_goes_on: frontier.is_some(),
        frontier,
    })
}

/// The item behind an index row, if it is still where the row says.
///
/// The item is the authority. An index row that disagrees with its item is
/// not shown, and says so in the log, rather than listing an item in a view
/// it is not in.
///
/// A row under a state the item has LEFT is also removed. That is safe
/// because the lifecycle never re-enters a state it left (`transition`: the
/// only self-loop is revisit to revisit, the same partition), so such a row
/// can never become right again. It arises when the migration-80 backfill
/// reads an item, a decision moves it, and the backfill's write lands after
/// the decision's delete — observed in the live suite, not hypothetical.
/// Left in place it would be skipped, and logged, on every read forever.
async fn resolve<K: KnowledgeStore>(
    store: &K,
    ctx: &TenantContext,
    view: ReviewView,
    indexed_as: KnowledgeState,
    entry: &ReviewEntry,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<ReviewRow>> {
    let Some(item) = store.item(ctx, entry.knowledge_id).await? else {
        tracing::warn!(
            knowledge_id = %entry.knowledge_id,
            indexed_as = indexed_as.as_str(),
            "review index row has no knowledge item; not listed"
        );
        return Ok(None);
    };
    if item.state != indexed_as {
        tracing::warn!(
            knowledge_id = %entry.knowledge_id,
            indexed_as = indexed_as.as_str(),
            stored = item.state.as_str(),
            "review index row is under a state its item has left; removing it"
        );
        store
            .remove_review_entry(ctx, indexed_as, &entry.review_key)
            .await?;
        return Ok(None);
    }
    let actual = view_of(item.state, item.expires_at, now);
    if actual != view {
        tracing::warn!(
            knowledge_id = %entry.knowledge_id,
            indexed_as = indexed_as.as_str(),
            stored = item.state.as_str(),
            view = view.as_str(),
            "review index row disagrees with its item; not listed here"
        );
        return Ok(None);
    }
    Ok(Some(ReviewRow { item, view }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::{ClaimDraft, InMemoryKnowledgeStore, review_key};
    use uuid::Uuid;

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "review-test".to_owned(),
        }
    }

    fn draft(title: &str, priority: i32, expires_in_days: i64) -> ClaimDraft {
        ClaimDraft {
            title: title.to_owned(),
            kind: "pull_request".to_owned(),
            body_url: None,
            summary: None,
            author_agent: Some("claude".to_owned()),
            author_session: None,
            task_id: None,
            priority,
            repo: None,
            expires_in_days,
        }
    }

    /// Propose, then wait past the millisecond so creation times differ and
    /// "newest first" is a fact rather than a tie.
    async fn propose(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        title: &str,
        priority: i32,
        expires_in_days: i64,
    ) -> KnowledgeItem {
        let item = store
            .propose(ctx, draft(title, priority, expires_in_days))
            .await
            .expect("propose");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        item
    }

    async fn titles(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        view: ReviewView,
    ) -> Vec<String> {
        titles_at(store, ctx, view, Utc::now()).await
    }

    async fn titles_at(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        view: ReviewView,
        now: DateTime<Utc>,
    ) -> Vec<String> {
        review_page(store, ctx, view, None, 50, now)
            .await
            .expect("page")
            .rows
            .into_iter()
            .map(|row| row.item.title)
            .collect()
    }

    /// C2: a claim past its expiry is still stored proposed, and used to
    /// vanish from every list. It is expired, shown so, and not open.
    #[tokio::test]
    async fn a_claim_past_its_expiry_is_expired_and_not_open() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        let lapsed = propose(&store, &ctx, "lapsed", 50, -1).await;
        assert_eq!(
            store
                .item(&ctx, lapsed.knowledge_id)
                .await
                .expect("read")
                .expect("exists")
                .state,
            KnowledgeState::Proposed,
            "nothing writes expired; the store still says proposed"
        );

        assert!(titles(&store, &ctx, ReviewView::Open).await.is_empty());
        let expired = review_page(&store, &ctx, ReviewView::Expired, None, 50, Utc::now())
            .await
            .expect("expired");
        assert_eq!(expired.rows.len(), 1);
        let row = &expired.rows[0];
        assert_eq!(row.item.title, "lapsed");
        assert_eq!(row.shown_state(), "expired");
        assert_eq!(row.derived_from(), Some(KnowledgeState::Proposed));
    }

    /// The old walk stopped thirty days out, so a claim filed with a longer
    /// window was in no list at all. There is no horizon now.
    #[tokio::test]
    async fn a_claim_expiring_in_forty_days_is_open() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        propose(&store, &ctx, "far", 50, 40).await;
        assert_eq!(titles(&store, &ctx, ReviewView::Open).await, ["far"]);
        assert!(titles(&store, &ctx, ReviewView::Expired).await.is_empty());
    }

    /// Sent back is still open (D3).
    #[tokio::test]
    async fn a_claim_sent_back_is_open() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        let item = propose(&store, &ctx, "again", 50, 7).await;
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Revisit,
                Some("ben"),
                Some("needs numbers"),
            )
            .await
            .expect("send back");
        let open = review_page(&store, &ctx, ReviewView::Open, None, 50, Utc::now())
            .await
            .expect("open");
        assert_eq!(open.rows.len(), 1);
        assert_eq!(open.rows[0].shown_state(), "revisit");
        assert_eq!(open.rows[0].derived_from(), None);
    }

    /// I4: every stored item is in exactly one view.
    #[tokio::test]
    async fn the_three_views_partition_the_store() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        propose(&store, &ctx, "open", 50, 7).await;
        propose(&store, &ctx, "lapsed", 50, -1).await;
        let approved = propose(&store, &ctx, "approved", 50, 7).await;
        let rejected = propose(&store, &ctx, "rejected", 10, 7).await;
        let expired = propose(&store, &ctx, "stored-expired", 10, 7).await;
        let revisit = propose(&store, &ctx, "revisit", 70, 7).await;
        let live = propose(&store, &ctx, "approved-live", 60, 7).await;
        for (item, to) in [
            (&approved, KnowledgeState::Approved),
            (&live, KnowledgeState::Approved),
            (&rejected, KnowledgeState::Rejected),
            (&expired, KnowledgeState::Expired),
            (&revisit, KnowledgeState::Revisit),
        ] {
            store
                .decide(&ctx, item.knowledge_id, to, Some("ben"), Some("why"))
                .await
                .expect("decide");
        }
        store
            .decide(
                &ctx,
                approved.knowledge_id,
                KnowledgeState::Superseded,
                None,
                None,
            )
            .await
            .expect("supersede");

        let everything = [
            "approved",
            "approved-live",
            "lapsed",
            "open",
            "rejected",
            "revisit",
            "stored-expired",
        ];
        // At two instants: now, and after every expiry in the store (claims
        // at 7 days, the approval at 30) has passed. The partition must hold
        // at both, which is what makes it a read-time derivation (I3, C13).
        let now = Utc::now();
        let later = now + chrono::Duration::days(31);
        for at in [now, later] {
            let mut seen: Vec<String> = Vec::new();
            for view in ReviewView::ALL {
                seen.extend(titles_at(&store, &ctx, view, at).await);
            }
            seen.sort();
            assert_eq!(
                seen, everything,
                "each item exactly once across open, expired and decided at {at}"
            );
        }
        assert_eq!(
            titles_at(&store, &ctx, ReviewView::Open, now).await,
            ["revisit", "open"]
        );
        // "approved" was superseded; "approved-live" is approved and current.
        assert_eq!(
            titles_at(&store, &ctx, ReviewView::Decided, now).await,
            ["approved-live", "approved", "rejected"]
        );
        assert!(
            titles_at(&store, &ctx, ReviewView::Open, later)
                .await
                .is_empty()
        );
        assert_eq!(
            titles_at(&store, &ctx, ReviewView::Decided, later).await,
            ["approved", "rejected"],
            "a lapsed approval leaves decided; terminal states never lapse"
        );
    }

    /// C13: approval resets an expiry rather than removing it, so approved
    /// work lapses too. Past its expiry it is expired, shown so with its
    /// stored state beside it, and no longer decided.
    #[tokio::test]
    async fn an_approved_claim_past_its_expiry_is_expired_and_not_decided() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        let item = propose(&store, &ctx, "ratified", 50, 7).await;
        let approved = store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect("approve");
        let expires = approved.expires_at.expect("approval sets an expiry");

        let before = expires - chrono::Duration::seconds(1);
        assert_eq!(
            titles_at(&store, &ctx, ReviewView::Decided, before).await,
            ["ratified"]
        );
        assert!(
            titles_at(&store, &ctx, ReviewView::Expired, before)
                .await
                .is_empty()
        );

        let after = expires + chrono::Duration::seconds(1);
        assert!(
            titles_at(&store, &ctx, ReviewView::Decided, after)
                .await
                .is_empty(),
            "a lapsed approval is not decided"
        );
        let expired = review_page(&store, &ctx, ReviewView::Expired, None, 50, after)
            .await
            .expect("expired");
        assert_eq!(expired.rows.len(), 1);
        assert_eq!(expired.rows[0].shown_state(), "expired");
        assert_eq!(
            expired.rows[0].derived_from(),
            Some(KnowledgeState::Approved)
        );
        assert!(
            titles_at(&store, &ctx, ReviewView::Open, after)
                .await
                .is_empty()
        );
    }

    /// A row left under a state its item has since left — a late backfill
    /// write after a decision — is not listed, and is removed rather than
    /// skipped on every read.
    #[tokio::test]
    async fn a_row_under_a_state_its_item_left_is_removed() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        let item = propose(&store, &ctx, "moved", 50, 7).await;
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect("approve");
        store
            .plant_review_row(&ctx, KnowledgeState::Proposed, &item)
            .expect("plant");

        assert!(titles(&store, &ctx, ReviewView::Open).await.is_empty());
        let left = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("slice");
        assert!(left.entries.is_empty(), "the stale row was removed");
        assert_eq!(
            titles(&store, &ctx, ReviewView::Decided).await,
            ["moved"],
            "the item is still where it belongs"
        );
    }

    /// The states that lapse at read time are exactly the ones the lifecycle
    /// lets reach expired, so the derivation and the transitions cannot drift.
    #[test]
    fn the_states_that_lapse_are_the_ones_that_can_expire() {
        use KnowledgeState::*;
        for state in [Proposed, Revisit, Approved, Expired, Superseded, Rejected] {
            assert_eq!(
                can_lapse(state),
                crate::knowledge::transition(state, Expired).is_ok(),
                "{state:?}"
            );
        }
    }

    /// D2/I5: priority descending, then newest first.
    #[tokio::test]
    async fn a_view_is_in_priority_then_newest_order() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        propose(&store, &ctx, "low-old", 10, 7).await;
        propose(&store, &ctx, "high-old", 90, 7).await;
        propose(&store, &ctx, "mid", 60, 7).await;
        propose(&store, &ctx, "high-new", 90, 7).await;
        propose(&store, &ctx, "low-new", 10, 7).await;
        assert_eq!(
            titles(&store, &ctx, ReviewView::Open).await,
            ["high-new", "high-old", "mid", "low-new", "low-old"]
        );
    }

    /// I5's last tie-break is the id, ascending, so equal priority and equal
    /// creation still draw one order.
    #[test]
    fn a_tie_on_priority_and_creation_breaks_on_id_ascending() {
        let at = DateTime::from_timestamp_millis(1_767_225_600_000).expect("millis");
        let a = review_key(50, at, Uuid::from_u128(1)).expect("key");
        let b = review_key(50, at, Uuid::from_u128(2)).expect("key");
        assert!(a < b);
        let newer = review_key(
            50,
            at + chrono::Duration::milliseconds(1),
            Uuid::from_u128(9),
        )
        .expect("key");
        assert!(newer < a, "newer sorts first whatever its id");
        let higher = review_key(51, at, Uuid::from_u128(9)).expect("key");
        assert!(
            higher < newer,
            "higher priority sorts first whatever its age"
        );
        let extreme = review_key(i32::MIN, at, Uuid::from_u128(1)).expect("key");
        let top = review_key(i32::MAX, at, Uuid::from_u128(1)).expect("key");
        assert!(top < extreme);
        assert!(crate::knowledge::is_review_key(&extreme));
        assert!(crate::knowledge::is_review_key(&top));
    }

    /// C9: a list longer than one page is reachable in full by its cursor,
    /// each row once, in order, and the last page says it is the last.
    #[tokio::test]
    async fn following_the_cursor_reaches_every_claim_once() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        let mut expected = Vec::new();
        for n in 0..7 {
            let priority = if n % 2 == 0 { 80 } else { 20 };
            expected.push((
                priority,
                propose(&store, &ctx, &format!("c{n}"), priority, 7).await,
            ));
            // Lapsed claims between them must be stepped over, not counted.
            propose(&store, &ctx, &format!("lapsed{n}"), priority, -1).await;
        }
        expected.sort_by(|(pa, a), (pb, b)| pb.cmp(pa).then(b.created_at.cmp(&a.created_at)));
        let expected: Vec<String> = expected.into_iter().map(|(_, i)| i.title).collect();

        let now = Utc::now();
        let mut cursor: Option<String> = None;
        let mut got: Vec<String> = Vec::new();
        let mut pages = 0;
        loop {
            let page = review_page(&store, &ctx, ReviewView::Open, cursor.as_deref(), 3, now)
                .await
                .expect("page");
            pages += 1;
            assert!(page.rows.len() <= 3);
            got.extend(page.rows.into_iter().map(|row| row.item.title));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
            assert!(pages < 10, "the cursor must make progress");
        }
        assert_eq!(got, expected);
        assert_eq!(pages, 3, "seven rows at three a page");
    }

    /// The scan cap bounds the work of one page, never what is reachable: a
    /// backlog of lapsed claims ahead of an open one makes the first page
    /// short, and its cursor still leads to the open claim.
    #[tokio::test]
    async fn a_backlog_of_lapsed_claims_shortens_a_page_but_hides_nothing() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        propose(&store, &ctx, "behind the backlog", 50, 7).await;
        // Newer, same priority, so all of these sort ahead of it. More than
        // one page's worth of rounds at limit 1 (8 rounds x 2 rows).
        for n in 0..(REVIEW_SCAN_ROUNDS * 2 + 4) {
            propose(&store, &ctx, &format!("lapsed{n}"), 50, -1).await;
        }
        let now = Utc::now();
        let first = review_page(&store, &ctx, ReviewView::Open, None, 1, now)
            .await
            .expect("first");
        assert!(first.rows.is_empty(), "the cap cut the first page short");
        let cursor = first.next_cursor.expect("a short page still continues");
        let second = review_page(&store, &ctx, ReviewView::Open, Some(&cursor), 1, now)
            .await
            .expect("second");
        assert_eq!(second.rows.len(), 1);
        assert_eq!(second.rows[0].item.title, "behind the backlog");
        assert_eq!(second.next_cursor, None);
    }

    /// A page that exactly drains the view does not hand out a cursor to an
    /// empty page.
    #[tokio::test]
    async fn an_exactly_full_last_page_has_no_cursor() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        for n in 0..3 {
            propose(&store, &ctx, &format!("c{n}"), 50, 7).await;
        }
        propose(&store, &ctx, "lapsed", 40, -1).await;
        let page = review_page(&store, &ctx, ReviewView::Open, None, 3, Utc::now())
            .await
            .expect("page");
        assert_eq!(page.rows.len(), 3);
        assert_eq!(page.next_cursor, None);
    }

    /// A cursor the list did not produce is refused, not compared against
    /// the clustering column to start somewhere arbitrary.
    #[tokio::test]
    async fn a_foreign_cursor_is_refused() {
        let store = InMemoryKnowledgeStore::default();
        let ctx = ctx();
        for cursor in ["", "0000000000001-abc", "not a cursor"] {
            let error = review_page(&store, &ctx, ReviewView::Open, Some(cursor), 5, Utc::now())
                .await
                .expect_err("refused");
            assert!(error.to_string().contains("cursor"), "{error}");
        }
    }

    #[test]
    fn views_parse_by_name_and_nothing_else() {
        for view in ReviewView::ALL {
            assert_eq!(ReviewView::parse(view.as_str()), Some(view));
        }
        for other in ["", "Open", "all", "proposed", "expiry"] {
            assert_eq!(ReviewView::parse(other), None, "{other:?}");
        }
    }

    /// Every stored state belongs to the partitions of the view it lands in,
    /// or a view would never read the partition that holds it.
    #[test]
    fn each_state_is_read_by_the_view_it_lands_in() {
        use KnowledgeState::*;
        let now = Utc::now();
        for state in [Proposed, Revisit, Approved, Expired, Superseded, Rejected] {
            for expires in [None, Some(now - chrono::Duration::days(1)), Some(now)] {
                let view = view_of(state, expires, now);
                assert!(
                    view.partitions().contains(&state),
                    "{state:?} lands in {view:?}, which never reads its partition"
                );
            }
        }
    }
}

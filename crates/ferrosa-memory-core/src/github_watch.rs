//! Module: The GitHub watcher's decisions (review-inbox D6, D7).
//! Correctness: Correct when a `pull_request` claim that reads OPEN at the
//! watcher's read time (I3, C16) is decided from GitHub's outcome and recorded
//! as `github:<login>`; when a claim that does not read open is never
//! rewritten, only flagged where GitHub disagrees with it (C15); and when the
//! GitHub reads per sweep are bounded and a refusal backs off, logged on its
//! edges rather than per sweep.
//! Last revised: 2026-11-06
//! Last changed: Created, from ReviewInbox.lean `watch`.
//!
//! # What the watcher reads
//!
//! Two views, each from its own cursor so a long queue is covered across
//! sweeps rather than re-read from the top: the open view, which it decides,
//! and the decided view, which it only checks for disagreement. A claim whose
//! current version is not a github.com pull request is passed over without a
//! GitHub read. The expired view is not read: a lapsed claim stays expired
//! whatever GitHub does (C16), so there is nothing to decide there.
//!
//! # Why it re-reads before writing
//!
//! A sweep lists a claim, then asks GitHub, then decides. A person can decide
//! the same claim in between. The server's relation lets `approved` become
//! `rejected`, so a watcher trusting its listing would overwrite an in-app
//! approval when the PR later closed and record GitHub as the reviewer (C15).
//! It re-reads the item, decides only if that read is still open, and makes
//! the write conditional on the item being unchanged since
//! ([`KnowledgeStore::decide_unchanged`]).

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::knowledge::{
    GithubDisagreement, GithubOutcome, KnowledgeItem, KnowledgeStore, review_key,
};
use crate::knowledge_review::{ReviewView, review_page, view_of};
use crate::types::TenantContext;

/// The claim kind the watcher decides.
pub const PULL_REQUEST_KIND: &str = "pull_request";

/// Recorded as the reviewer when GitHub names nobody for a merge or a close.
pub const UNKNOWN_GITHUB_LOGIN: &str = "unknown";

/// The longest a backed-off sweep waits, however long GitHub refuses.
pub const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Unreadable pull requests tracked for edge logging. Past this the watcher
/// says once that it has stopped tracking, rather than growing without bound.
const UNREADABLE_TRACKED: usize = 256;

/// A pull request on github.com, parsed from a claim's version URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullRef {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

impl PullRef {
    /// `https://github.com/<owner>/<repo>/pull/<number>`, with anything after
    /// the number ignored (`/files`, a query, a fragment). `None` for any other
    /// host or shape.
    ///
    /// The parts are checked against GitHub's own name rules because they
    /// become arguments to `gh api`: an owner such as `-X` must never reach an
    /// argument list as a flag.
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("https://github.com/")?;
        let rest = rest.split(['?', '#']).next()?;
        let mut parts = rest.split('/');
        let owner = parts.next()?;
        let repo = parts.next()?;
        if parts.next()? != "pull" {
            return None;
        }
        let number = parts.next()?;
        let owner_ok = (1..=39).contains(&owner.len())
            && !owner.starts_with('-')
            && owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-');
        let repo_ok = (1..=100).contains(&repo.len())
            && !repo.starts_with('-')
            && repo != "."
            && repo != ".."
            && repo
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
        let number_ok =
            (1..=10).contains(&number.len()) && number.bytes().all(|b| b.is_ascii_digit());
        if !(owner_ok && repo_ok && number_ok) {
            return None;
        }
        let number: u64 = number.parse().ok().filter(|n| *n > 0)?;
        Some(Self {
            owner: owner.to_owned(),
            repo: repo.to_owned(),
            number,
        })
    }

    pub fn url(&self) -> String {
        format!(
            "https://github.com/{}/{}/pull/{}",
            self.owner, self.repo, self.number
        )
    }
}

/// What GitHub says a pull request is now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrState {
    Open,
    /// `by` is the merger's login.
    Merged {
        by: Option<String>,
    },
    /// Closed unmerged; `by` is whoever closed it.
    Closed {
        by: Option<String>,
    },
}

/// Why GitHub could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubError {
    /// `gh` is absent, has no login, or GitHub refused the login. Nothing is
    /// decided until it has one.
    NotSignedIn(String),
    /// GitHub answered 403 or 429: slow down.
    Throttled(String),
    /// This one pull request could not be read: not found, not visible to the
    /// login, a timeout, or an answer that did not parse.
    Unreadable(String),
}

impl std::fmt::Display for GithubError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotSignedIn(why) => write!(f, "not signed in to GitHub: {why}"),
            Self::Throttled(why) => write!(f, "GitHub is refusing reads: {why}"),
            Self::Unreadable(why) => write!(f, "could not read the pull request: {why}"),
        }
    }
}

/// The machine's read-only view of GitHub. A trait so the watcher is tested
/// against a fake; the real one is the machine's `gh` login.
pub trait GitHub: Send + Sync {
    /// The login GitHub accepts this machine as.
    fn login(&self) -> impl std::future::Future<Output = Result<String, GithubError>> + Send;

    fn pull_state(
        &self,
        pull: &PullRef,
    ) -> impl std::future::Future<Output = Result<PrState, GithubError>> + Send;
}

/// Whether the watcher can read GitHub, as a device is told it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GithubStatus {
    /// No sweep has run yet.
    Unknown,
    SignedIn {
        login: String,
    },
    NotSignedIn {
        reason: String,
    },
}

/// What one sweep may cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchLimits {
    /// Open pull-request claims read from GitHub per sweep.
    pub open_claims: usize,
    /// Decided pull-request claims checked for disagreement per sweep.
    pub decided_claims: usize,
    /// Rows per review page.
    pub page: usize,
    /// Review pages read per view per sweep, so a view full of claims that
    /// are not pull requests cannot make a sweep walk the whole store.
    pub pages: usize,
}

impl Default for WatchLimits {
    fn default() -> Self {
        Self {
            open_claims: 15,
            decided_claims: 5,
            page: 25,
            pages: 4,
        }
    }
}

/// What one sweep did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Pull requests read from GitHub.
    pub checked: usize,
    pub decided: usize,
    /// Disagreements newly recorded.
    pub flagged: usize,
    /// Claims that moved between the watcher's read and its write.
    pub moved: usize,
    /// GitHub refused and the sweep stopped early.
    pub throttled: bool,
}

/// What [`apply`] did to one claim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// The claim read open and was decided.
    Decided(KnowledgeItem),
    /// A disagreement was recorded.
    Flagged(GithubDisagreement),
    /// The same disagreement was already recorded.
    AlreadyFlagged,
    /// The claim changed between the re-read and the write; nothing written.
    Moved,
    /// Nothing to do: the PR is open, GitHub agrees, or the claim is gone.
    Nothing,
}

/// The D6 step for one claim and one GitHub answer.
///
/// Re-reads the item and evaluates its view at `now`, the time of that read:
/// open is decided, anything else is never rewritten and at most flagged.
/// The disagreement test is on the STORED state (ReviewInbox.lean `watch`), so
/// a lapsed approval GitHub closed is flagged as well.
pub async fn apply<K: KnowledgeStore>(
    store: &K,
    ctx: &TenantContext,
    knowledge_id: Uuid,
    pull: &PullRef,
    state: PrState,
    now: DateTime<Utc>,
) -> anyhow::Result<Applied> {
    let (outcome, by) = match state {
        PrState::Open => return Ok(Applied::Nothing),
        PrState::Merged { by } => (GithubOutcome::Merged, by),
        PrState::Closed { by } => (GithubOutcome::Closed, by),
    };
    let login = by.unwrap_or_else(|| {
        tracing::warn!(
            %knowledge_id,
            pr = %pull.url(),
            outcome = outcome.as_str(),
            "GitHub named nobody for this pull request; recording the reviewer as \
             github:{UNKNOWN_GITHUB_LOGIN}"
        );
        UNKNOWN_GITHUB_LOGIN.to_owned()
    });
    let actor = format!("github:{login}");
    let Some(item) = store.item(ctx, knowledge_id).await? else {
        return Ok(Applied::Nothing);
    };
    if view_of(item.state, item.expires_at, now) == ReviewView::Open {
        return match store
            .decide_unchanged(ctx, &item, outcome.decision(), &actor)
            .await?
        {
            Some(decided) => {
                tracing::info!(
                    %knowledge_id,
                    pr = %pull.url(),
                    state = decided.state.as_str(),
                    reviewer = %actor,
                    "GitHub decided a pull request claim"
                );
                Ok(Applied::Decided(decided))
            }
            None => {
                tracing::info!(
                    %knowledge_id,
                    pr = %pull.url(),
                    "claim changed between the watcher's read and its write; left as it is"
                );
                Ok(Applied::Moved)
            }
        };
    }
    if !outcome.disagrees_with(item.state) {
        return Ok(Applied::Nothing);
    }
    let flag = GithubDisagreement {
        knowledge_id,
        stored_state: item.state,
        outcome,
        actor,
        pr_url: pull.url(),
        observed_at: now,
    };
    if let Some(existing) = store.github_disagreement(ctx, knowledge_id).await?
        && existing.stored_state == flag.stored_state
        && existing.outcome == flag.outcome
        && existing.actor == flag.actor
    {
        return Ok(Applied::AlreadyFlagged);
    }
    store.flag_github_disagreement(ctx, &flag).await?;
    tracing::warn!(
        %knowledge_id,
        pr = %flag.pr_url,
        stored = flag.stored_state.as_str(),
        github = flag.outcome.as_str(),
        by = %flag.actor,
        "GitHub disagrees with a decided claim; the decision stands and the item is flagged"
    );
    Ok(Applied::Flagged(flag))
}

/// The pull request a claim is about, from its current version's URL.
async fn pull_of<K: KnowledgeStore>(
    store: &K,
    ctx: &TenantContext,
    item: &KnowledgeItem,
) -> anyhow::Result<Option<PullRef>> {
    if item.kind != PULL_REQUEST_KIND {
        return Ok(None);
    }
    let versions = store.versions(ctx, item.knowledge_id).await?;
    let current = match item.current_version {
        Some(version) => versions.iter().find(|v| v.version == version),
        None => versions.last(),
    };
    Ok(current
        .and_then(|version| version.body_url.as_deref())
        .and_then(PullRef::parse))
}

/// The watcher's memory between sweeps: where each view's walk resumes, what
/// it last said about GitHub, and the edges it has logged.
pub struct Watcher {
    limits: WatchLimits,
    /// Open, then decided.
    cursors: [Option<String>; 2],
    status: GithubStatus,
    throttled_sweeps: u32,
    unreadable: HashSet<Uuid>,
    unreadable_overflow: bool,
}

/// One view's walk: which cursor it resumes, and how many GitHub reads it
/// may spend.
#[derive(Clone, Copy)]
struct Walk {
    slot: usize,
    view: ReviewView,
    budget: usize,
}

/// How a view's walk ended.
enum Walked {
    Done,
    /// GitHub refused or lost the login; the sweep stops.
    Stopped,
}

impl Watcher {
    pub fn new(limits: WatchLimits) -> Self {
        assert!(
            limits.page > 0 && limits.pages > 0,
            "a walk of no pages reads nothing"
        );
        Self {
            limits,
            cursors: [None, None],
            status: GithubStatus::Unknown,
            throttled_sweeps: 0,
            unreadable: HashSet::new(),
            unreadable_overflow: false,
        }
    }

    pub fn status(&self) -> &GithubStatus {
        &self.status
    }

    /// Record the status, logging only when it changes. Returns whether it did.
    pub fn set_status(&mut self, status: GithubStatus) -> bool {
        if status == self.status {
            return false;
        }
        match &status {
            GithubStatus::SignedIn { login } => {
                tracing::info!(
                    login,
                    "GitHub watcher: signed in; pull request claims are watched"
                )
            }
            GithubStatus::NotSignedIn { reason } => tracing::warn!(
                reason,
                "GitHub watcher: github: not signed in; no pull request claim is decided \
                 from GitHub until this machine's gh has a login"
            ),
            GithubStatus::Unknown => {}
        }
        self.status = status;
        true
    }

    /// How long to wait before the next sweep: `interval`, doubled per
    /// backed-off sweep, capped at [`MAX_BACKOFF`].
    pub fn next_delay(&self, interval: std::time::Duration) -> std::time::Duration {
        let factor = 1u32 << self.throttled_sweeps.min(4);
        interval
            .saturating_mul(factor)
            .min(MAX_BACKOFF.max(interval))
    }

    /// One bounded pass over the open and decided views.
    ///
    /// `clock` is read for each page and for each re-read, so the view a
    /// claim is judged in is the one at the moment it is judged.
    pub async fn sweep<K: KnowledgeStore, G: GitHub>(
        &mut self,
        store: &K,
        ctx: &TenantContext,
        github: &G,
        clock: &(impl Fn() -> DateTime<Utc> + Sync),
    ) -> anyhow::Result<SweepReport> {
        let mut report = SweepReport::default();
        match github.login().await {
            Ok(login) => {
                self.set_status(GithubStatus::SignedIn { login });
            }
            Err(GithubError::Throttled(why)) => {
                self.throttled(&why);
                report.throttled = true;
                return Ok(report);
            }
            Err(GithubError::NotSignedIn(reason) | GithubError::Unreadable(reason)) => {
                self.set_status(GithubStatus::NotSignedIn { reason });
                return Ok(report);
            }
        }
        let walks = [
            Walk {
                slot: 0,
                view: ReviewView::Open,
                budget: self.limits.open_claims,
            },
            Walk {
                slot: 1,
                view: ReviewView::Decided,
                budget: self.limits.decided_claims,
            },
        ];
        for walk in walks {
            let walked = self
                .walk(store, ctx, github, clock, walk, &mut report)
                .await?;
            if matches!(walked, Walked::Stopped) {
                return Ok(report);
            }
        }
        self.recovered();
        Ok(report)
    }

    async fn walk<K: KnowledgeStore, G: GitHub>(
        &mut self,
        store: &K,
        ctx: &TenantContext,
        github: &G,
        clock: &(impl Fn() -> DateTime<Utc> + Sync),
        Walk { slot, view, budget }: Walk,
        report: &mut SweepReport,
    ) -> anyhow::Result<Walked> {
        let mut checked = 0;
        for _ in 0..self.limits.pages {
            if checked >= budget {
                break;
            }
            let page = review_page(
                store,
                ctx,
                view,
                self.cursors[slot].as_deref(),
                self.limits.page,
                clock(),
            )
            .await?;
            let mut cut_short = false;
            for row in &page.rows {
                if checked >= budget {
                    cut_short = true;
                    break;
                }
                if let Some(pull) = pull_of(store, ctx, &row.item).await? {
                    checked += 1;
                    report.checked += 1;
                    match github.pull_state(&pull).await {
                        Ok(state) => {
                            self.readable(row.item.knowledge_id, &pull);
                            let id = row.item.knowledge_id;
                            match apply(store, ctx, id, &pull, state, clock()).await? {
                                Applied::Decided(_) => report.decided += 1,
                                Applied::Flagged(_) => report.flagged += 1,
                                Applied::Moved => report.moved += 1,
                                Applied::AlreadyFlagged | Applied::Nothing => {}
                            }
                        }
                        // The cursor stays BEFORE this row, so it is read
                        // again once GitHub lets the watcher back in.
                        Err(GithubError::Throttled(why)) => {
                            self.throttled(&why);
                            report.throttled = true;
                            return Ok(Walked::Stopped);
                        }
                        Err(GithubError::NotSignedIn(reason)) => {
                            self.set_status(GithubStatus::NotSignedIn { reason });
                            return Ok(Walked::Stopped);
                        }
                        Err(GithubError::Unreadable(why)) => {
                            self.unreadable(row.item.knowledge_id, &pull, &why);
                        }
                    }
                }
                self.cursors[slot] = Some(review_key(
                    row.item.priority,
                    row.item.created_at,
                    row.item.knowledge_id,
                )?);
            }
            if cut_short {
                break;
            }
            // The page's own cursor, not the last row's key: the page may
            // have skipped rows of another view beyond its last row.
            self.cursors[slot] = page.next_cursor;
            if self.cursors[slot].is_none() {
                // The end of the view. The next sweep starts it again.
                break;
            }
        }
        Ok(Walked::Done)
    }

    /// GitHub refused. Logged on the first refusal of a run of them.
    /// Returns whether it logged.
    pub fn throttled(&mut self, why: &str) -> bool {
        self.throttled_sweeps = self.throttled_sweeps.saturating_add(1);
        if self.throttled_sweeps == 1 {
            tracing::warn!(why, "GitHub watcher: GitHub is refusing reads; backing off");
            return true;
        }
        false
    }

    /// A sweep ran to the end. Logged once, if it ends a run of refusals.
    /// Returns whether it logged.
    pub fn recovered(&mut self) -> bool {
        if self.throttled_sweeps == 0 {
            return false;
        }
        tracing::info!(
            backed_off_sweeps = self.throttled_sweeps,
            "GitHub watcher: GitHub reads recovered"
        );
        self.throttled_sweeps = 0;
        true
    }

    fn unreadable(&mut self, knowledge_id: Uuid, pull: &PullRef, why: &str) {
        if self.unreadable.contains(&knowledge_id) {
            return;
        }
        if self.unreadable.len() >= UNREADABLE_TRACKED {
            if !self.unreadable_overflow {
                self.unreadable_overflow = true;
                tracing::warn!(
                    tracked = UNREADABLE_TRACKED,
                    "GitHub watcher: more unreadable pull requests than are tracked; \
                     further ones are not logged until some recover"
                );
            }
            return;
        }
        self.unreadable.insert(knowledge_id);
        tracing::warn!(%knowledge_id, pr = %pull.url(), why, "GitHub watcher: pull request unreadable");
    }

    fn readable(&mut self, knowledge_id: Uuid, pull: &PullRef) {
        if self.unreadable.remove(&knowledge_id) {
            self.unreadable_overflow = false;
            tracing::info!(%knowledge_id, pr = %pull.url(), "GitHub watcher: pull request readable again");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge::{
        ClaimDraft, DEFAULT_EXPIRY_DAYS, InMemoryKnowledgeStore, KnowledgeState,
    };
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// GitHub as a table: a login and one answer per PR number.
    struct FakeGitHub {
        login: Mutex<Result<String, GithubError>>,
        pulls: Mutex<HashMap<u64, Result<PrState, GithubError>>>,
        reads: AtomicUsize,
    }

    impl FakeGitHub {
        fn signed_in() -> Self {
            Self {
                login: Mutex::new(Ok("ferrosa-bot".to_owned())),
                pulls: Mutex::new(HashMap::new()),
                reads: AtomicUsize::new(0),
            }
        }

        fn set(&self, number: u64, state: Result<PrState, GithubError>) {
            self.pulls.lock().expect("fake").insert(number, state);
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    impl GitHub for FakeGitHub {
        async fn login(&self) -> Result<String, GithubError> {
            self.login.lock().expect("fake").clone()
        }

        async fn pull_state(&self, pull: &PullRef) -> Result<PrState, GithubError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.pulls
                .lock()
                .expect("fake")
                .get(&pull.number)
                .cloned()
                .unwrap_or(Ok(PrState::Open))
        }
    }

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::now_v7(),
            session_origin: "github-watch-test".to_owned(),
        }
    }

    fn pr_url(number: u64) -> String {
        format!("https://github.com/ferrosadb/ferrosa-memory-private/pull/{number}")
    }

    async fn claim(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        number: u64,
    ) -> KnowledgeItem {
        claim_of(store, ctx, PULL_REQUEST_KIND, Some(pr_url(number))).await
    }

    async fn claim_of(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        kind: &str,
        url: Option<String>,
    ) -> KnowledgeItem {
        store
            .propose(
                ctx,
                ClaimDraft {
                    title: format!("{kind} {url:?}"),
                    kind: kind.to_owned(),
                    body_url: url,
                    summary: None,
                    author_agent: Some("agent".to_owned()),
                    author_session: None,
                    task_id: None,
                    priority: 50,
                    repo: None,
                    expires_in_days: DEFAULT_EXPIRY_DAYS,
                },
            )
            .await
            .expect("proposed")
    }

    async fn stored(
        store: &InMemoryKnowledgeStore,
        ctx: &TenantContext,
        id: Uuid,
    ) -> KnowledgeItem {
        store.item(ctx, id).await.expect("read").expect("exists")
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    #[tokio::test]
    async fn a_merged_pull_request_approves_its_open_claim_as_the_merger() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 7).await;
        github.set(
            7,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        // Read twice: decided from the open view, then seen again, agreeing,
        // from the decided view.
        assert_eq!((report.checked, report.decided, report.flagged), (2, 1, 0));
        let after = stored(&store, &ctx, item.knowledge_id).await;
        assert_eq!(after.state, KnowledgeState::Approved);
        assert_eq!(after.reviewed_by.as_deref(), Some("github:octocat"));
    }

    #[tokio::test]
    async fn a_pull_request_closed_unmerged_rejects_its_open_claim_as_the_closer() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 8).await;
        github.set(
            8,
            Ok(PrState::Closed {
                by: Some("hubot".into()),
            }),
        );

        Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        let after = stored(&store, &ctx, item.knowledge_id).await;
        assert_eq!(after.state, KnowledgeState::Rejected);
        assert_eq!(after.reviewed_by.as_deref(), Some("github:hubot"));
    }

    #[tokio::test]
    async fn a_revisit_claim_reads_open_and_is_decided() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 9).await;
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Revisit,
                Some("device:a"),
                Some("more"),
            )
            .await
            .expect("sent back");
        github.set(
            9,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );

        Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        assert_eq!(
            stored(&store, &ctx, item.knowledge_id).await.state,
            KnowledgeState::Approved
        );
    }

    #[tokio::test]
    async fn an_open_pull_request_changes_nothing() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 10).await;

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        assert_eq!((report.checked, report.decided), (1, 0));
        assert_eq!(stored(&store, &ctx, item.knowledge_id).await, item);
    }

    /// C15: a person approved in the app, then the PR was closed. The
    /// approval stands, its reviewer stays the person, and the item is
    /// flagged with what GitHub did.
    #[tokio::test]
    async fn an_app_approval_then_a_closed_pr_stays_approved_and_is_flagged() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 11).await;
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("device:ben"),
                None,
            )
            .await
            .expect("approved in the app");
        github.set(
            11,
            Ok(PrState::Closed {
                by: Some("hubot".into()),
            }),
        );

        let mut watcher = Watcher::new(WatchLimits::default());
        let report = watcher
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        assert_eq!((report.decided, report.flagged), (0, 1));
        let after = stored(&store, &ctx, item.knowledge_id).await;
        assert_eq!(after.state, KnowledgeState::Approved);
        assert_eq!(after.reviewed_by.as_deref(), Some("device:ben"));
        let flag = store
            .github_disagreement(&ctx, item.knowledge_id)
            .await
            .expect("read")
            .expect("flagged");
        assert_eq!(flag.stored_state, KnowledgeState::Approved);
        assert_eq!(flag.outcome, GithubOutcome::Closed);
        assert_eq!(flag.actor, "github:hubot");
        assert_eq!(flag.pr_url, pr_url(11));

        // Seen again on the next pass of the decided view: not re-recorded.
        let again = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");
        assert_eq!(again.flagged, 0);
    }

    /// C15, the race: the watcher listed the claim while it was open, and a
    /// person approved it before the watcher wrote. The re-read sees the
    /// approval, so the closed PR flags it rather than rejecting it.
    #[tokio::test]
    async fn an_approval_landing_after_the_listing_is_not_overwritten() {
        let (store, ctx) = (InMemoryKnowledgeStore::default(), ctx());
        let item = claim(&store, &ctx, 12).await;
        let pull = PullRef::parse(&pr_url(12)).expect("parses");
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("device:ben"),
                None,
            )
            .await
            .expect("approved in the app");

        let applied = apply(
            &store,
            &ctx,
            item.knowledge_id,
            &pull,
            PrState::Closed {
                by: Some("hubot".into()),
            },
            now(),
        )
        .await
        .expect("applied");

        assert!(matches!(applied, Applied::Flagged(_)), "{applied:?}");
        let after = stored(&store, &ctx, item.knowledge_id).await;
        assert_eq!(after.state, KnowledgeState::Approved);
        assert_eq!(after.reviewed_by.as_deref(), Some("device:ben"));
    }

    /// The write is conditional on the re-read: a decision landing between
    /// them refuses the watcher's write instead of being overwritten.
    #[tokio::test]
    async fn a_write_on_a_stale_read_is_refused() {
        let (store, ctx) = (InMemoryKnowledgeStore::default(), ctx());
        let item = claim(&store, &ctx, 13).await;
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("device:ben"),
                None,
            )
            .await
            .expect("approved in the app");

        let written = store
            .decide_unchanged(&ctx, &item, KnowledgeState::Rejected, "github:hubot")
            .await
            .expect("refused, not failed");

        assert_eq!(written, None);
        assert_eq!(
            stored(&store, &ctx, item.knowledge_id).await.state,
            KnowledgeState::Approved
        );
    }

    /// C16: a claim that lapsed before its PR merged stays expired. It is not
    /// in the open view the watcher decides from, and a direct apply at that
    /// time decides nothing either.
    #[tokio::test]
    async fn a_lapsed_claim_whose_pr_merged_stays_expired() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 14).await;
        github.set(
            14,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );
        let later = || Utc::now() + chrono::Duration::days(DEFAULT_EXPIRY_DAYS + 1);

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &later)
            .await
            .expect("sweep");
        let applied = apply(
            &store,
            &ctx,
            item.knowledge_id,
            &PullRef::parse(&pr_url(14)).expect("parses"),
            PrState::Merged {
                by: Some("octocat".into()),
            },
            later(),
        )
        .await
        .expect("applied");

        assert_eq!((report.checked, report.decided), (0, 0));
        assert_eq!(github.reads(), 0, "a lapsed claim costs no GitHub read");
        assert_eq!(applied, Applied::Nothing);
        let after = stored(&store, &ctx, item.knowledge_id).await;
        assert_eq!(after, item, "neither state nor reviewer is written");
        assert_eq!(
            view_of(after.state, after.expires_at, later()),
            ReviewView::Expired
        );
    }

    #[tokio::test]
    async fn not_signed_in_decides_nothing_and_says_so() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        *github.login.lock().expect("fake") = Err(GithubError::NotSignedIn(
            "gh is not installed on this machine".into(),
        ));
        let item = claim(&store, &ctx, 15).await;
        github.set(
            15,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );

        let mut watcher = Watcher::new(WatchLimits::default());
        let report = watcher
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        assert_eq!(report, SweepReport::default());
        assert_eq!(github.reads(), 0);
        assert_eq!(stored(&store, &ctx, item.knowledge_id).await, item);
        assert_eq!(
            watcher.status(),
            &GithubStatus::NotSignedIn {
                reason: "gh is not installed on this machine".into()
            }
        );
        // Logged on the edge, once.
        assert!(!watcher.set_status(watcher.status().clone()));
    }

    #[tokio::test]
    async fn a_refusal_backs_off_logs_its_edges_and_retries_the_same_claim() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let item = claim(&store, &ctx, 16).await;
        github.set(16, Err(GithubError::Throttled("HTTP 429".into())));
        let interval = std::time::Duration::from_secs(300);
        let mut watcher = Watcher::new(WatchLimits::default());

        let first = watcher
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");
        assert!(first.throttled);
        assert_eq!(watcher.next_delay(interval), interval * 2);
        watcher
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");
        assert_eq!(watcher.next_delay(interval), interval * 4);
        assert!(
            !watcher.throttled("again"),
            "only the first refusal of a run logs"
        );

        github.set(
            16,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );
        let recovered = watcher
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");
        assert_eq!(recovered.decided, 1, "the refused claim is read again");
        assert_eq!(watcher.next_delay(interval), interval);
        assert!(!watcher.recovered(), "recovery logs once");
        assert_eq!(
            stored(&store, &ctx, item.knowledge_id).await.state,
            KnowledgeState::Approved
        );
    }

    #[test]
    fn the_backoff_is_capped() {
        let mut watcher = Watcher::new(WatchLimits::default());
        for _ in 0..40 {
            watcher.throttled("HTTP 403");
        }
        assert_eq!(
            watcher.next_delay(std::time::Duration::from_secs(300)),
            MAX_BACKOFF
        );
    }

    /// At most `open_claims` GitHub reads per sweep, and the next sweep
    /// resumes where this one stopped, so every claim is reached.
    #[tokio::test]
    async fn a_sweep_reads_a_bounded_number_and_the_next_resumes() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        for number in 1..=7 {
            claim(&store, &ctx, number).await;
        }
        let limits = WatchLimits {
            open_claims: 3,
            decided_claims: 0,
            page: 2,
            pages: 4,
        };
        let mut watcher = Watcher::new(limits);
        let mut per_sweep = Vec::new();
        for _ in 0..4 {
            let before = github.reads();
            watcher
                .sweep(&store, &ctx, &github, &now)
                .await
                .expect("sweep");
            per_sweep.push(github.reads() - before);
        }
        assert_eq!(
            per_sweep,
            [3, 3, 1, 3],
            "3, 3, the last 1, then from the top"
        );
    }

    #[tokio::test]
    async fn only_github_pull_request_claims_are_read() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        claim_of(&store, &ctx, "report", Some(pr_url(1))).await;
        claim_of(
            &store,
            &ctx,
            PULL_REQUEST_KIND,
            Some("https://gitlab.com/o/r/pull/1".into()),
        )
        .await;
        claim_of(&store, &ctx, PULL_REQUEST_KIND, None).await;

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        assert_eq!(report.checked, 0);
        assert_eq!(github.reads(), 0);
    }

    #[tokio::test]
    async fn an_unreadable_pull_request_is_passed_over() {
        let (store, ctx, github) = (
            InMemoryKnowledgeStore::default(),
            ctx(),
            FakeGitHub::signed_in(),
        );
        let lost = claim(&store, &ctx, 20).await;
        let found = claim(&store, &ctx, 21).await;
        github.set(20, Err(GithubError::Unreadable("HTTP 404".into())));
        github.set(
            21,
            Ok(PrState::Merged {
                by: Some("octocat".into()),
            }),
        );

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &now)
            .await
            .expect("sweep");

        // 20 and 21 from the open view, then 21 again from the decided view.
        assert_eq!((report.checked, report.decided), (3, 1));
        assert_eq!(
            stored(&store, &ctx, lost.knowledge_id).await.state,
            KnowledgeState::Proposed
        );
        assert_eq!(
            stored(&store, &ctx, found.knowledge_id).await.state,
            KnowledgeState::Approved
        );
    }

    #[test]
    fn disagreement_is_the_lean_relation() {
        use KnowledgeState::*;
        for state in [Proposed, Revisit, Approved, Expired, Superseded, Rejected] {
            assert_eq!(
                GithubOutcome::Closed.disagrees_with(state),
                state == Approved,
                "{state:?}"
            );
            assert_eq!(
                GithubOutcome::Merged.disagrees_with(state),
                state == Rejected,
                "{state:?}"
            );
        }
    }

    #[test]
    fn a_pull_request_url_parses_and_nothing_else_does() {
        let pull = PullRef::parse("https://github.com/ferrosadb/ferrosa/pull/320/files?w=1#x")
            .expect("parses");
        assert_eq!(
            pull,
            PullRef {
                owner: "ferrosadb".into(),
                repo: "ferrosa".into(),
                number: 320
            }
        );
        assert_eq!(pull.url(), "https://github.com/ferrosadb/ferrosa/pull/320");
        for refused in [
            "https://github.com/o/r/issues/1",
            "http://github.com/o/r/pull/1",
            "https://github.com.evil/o/r/pull/1",
            "https://github.com/-X/r/pull/1",
            "https://github.com/o/-r/pull/1",
            "https://github.com/o/../pull/1",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/1x",
            "https://github.com/o/r/pull/",
            "https://github.com/o r/r/pull/1",
            "https://github.com/o/r",
        ] {
            assert_eq!(PullRef::parse(refused), None, "{refused}");
        }
    }
}

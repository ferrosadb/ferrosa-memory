//! Live conformance: the CQL store must behave as the in-memory reference does.
//!
//! In `needs_cluster` because it needs a cluster. `InMemoryKnowledgeStore` is the
//! specification; this proves the CQL one agrees with it on the behaviours that
//! were expensive to get right — chiefly that a state change MOVES rows between
//! queue partitions rather than copying them, which is a fault this project has
//! now shipped once and caught twice.
//! Last revised: 2026-08-26
//! Last changed: Reused the shared test-cluster contract for CI address and keyspace selection.

mod needs_cluster {
    use ferrosa_memory_core::knowledge::*;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::TenantContext;
    use uuid::Uuid;

    async fn store() -> CqlKnowledgeStore {
        let (session, keyspace) = session().await;
        CqlKnowledgeStore::new(session, keyspace)
    }

    async fn session() -> (
        std::sync::Arc<ferrosa_memory_core::cql_storage::CqlSession>,
        String,
    ) {
        let cluster = TestClusterConfig::from_env_or_panic();
        let keyspace = cluster.keyspace.clone();
        let cfg = ferrosa_memory_core::config::FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![cluster.contact_point()],
            keyspace: keyspace.clone(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let session =
            ferrosa_memory_core::cql_storage::connect_session(&cfg, &cfg.username, &cfg.password)
                .await
                .expect("connect to the cluster");
        (session, keyspace)
    }

    /// A fresh tenant per test, so live runs cannot see each other's rows.
    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "knowledge-live".to_owned(),
        }
    }

    fn draft(title: &str, priority: i32) -> ClaimDraft {
        ClaimDraft {
            title: title.to_owned(),
            kind: "pull_request".to_owned(),
            body_url: Some("https://github.com/ferrosadb/ferrosa-memory-private/pull/1".to_owned()),
            summary: Some("a summary".to_owned()),
            author_agent: Some("claude".to_owned()),
            author_session: Some(Uuid::new_v4()),
            task_id: Some("t_0d313bb0".to_owned()),
            priority,
            repo: Some("ferrosa-memory".to_owned()),
            expires_in_days: 7,
        }
    }

    /// The trap, against real partitions: both queues are keyed BY state, so
    /// approving must take the row out of the old partition, not just add one to
    /// the new.
    #[tokio::test]
    async fn approving_moves_the_row_between_queue_partitions() {
        let store = store().await;
        let ctx = ctx();
        let item = store
            .propose(&ctx, draft("a deck", 80))
            .await
            .expect("propose");

        let claims = store
            .page(&ctx, KnowledgeState::Proposed, "high", None, 10)
            .await
            .expect("claims");
        assert_eq!(claims.items.len(), 1, "the claim is queued for review");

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

        let claims = store
            .page(&ctx, KnowledgeState::Proposed, "high", None, 10)
            .await
            .expect("claims");
        let knowledge = store
            .page(&ctx, KnowledgeState::Approved, "high", None, 10)
            .await
            .expect("knowledge");
        assert_eq!(claims.items.len(), 0, "it must LEAVE the claims partition");
        assert_eq!(
            knowledge.items.len(),
            1,
            "and appear in knowledge exactly once"
        );
    }

    #[tokio::test]
    async fn every_field_survives_a_write_and_read() {
        let store = store().await;
        let ctx = ctx();
        let written = store
            .propose(&ctx, draft("a report", 65))
            .await
            .expect("propose");
        let read = store
            .item(&ctx, written.knowledge_id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(read.title, written.title);
        assert_eq!(read.kind, written.kind);
        assert_eq!(read.state, KnowledgeState::Proposed);
        assert_eq!(read.priority, 65);
        assert_eq!(read.author_agent, written.author_agent);
        assert_eq!(
            read.author_session, written.author_session,
            "the session is what a replacement agent picks up"
        );
        assert_eq!(read.task_id, written.task_id);
        assert_eq!(read.repo, written.repo);
        assert!(read.expires_at.is_some(), "a claim carries an expiry");

        let chain = store
            .versions(&ctx, written.knowledge_id)
            .await
            .expect("versions");
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].version, 1);
        assert!(chain[0].body_url.is_some(), "a pull request is a link");
    }

    /// The expiry bucket is keyed by state too, so it moves as well — otherwise
    /// the sweep keeps finding an item that has already been decided.
    #[tokio::test]
    async fn approval_moves_the_expiry_bucket_too() {
        let store = store().await;
        let ctx = ctx();
        let claim = store
            .propose(&ctx, draft("a deck", 80))
            .await
            .expect("propose");
        let claim_day = expiry_day(claim.expires_at.expect("claims expire"));

        let due = store
            .expiring_on(&ctx, KnowledgeState::Proposed, &claim_day, 50)
            .await
            .expect("sweep");
        assert_eq!(due.len(), 1, "the claim is pending expiry");

        let approved = store
            .decide(
                &ctx,
                claim.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect("approve");

        let still = store
            .expiring_on(&ctx, KnowledgeState::Proposed, &claim_day, 50)
            .await
            .expect("sweep");
        assert!(still.is_empty(), "the old bucket must not keep a copy");
        assert!(
            approved.expires_at.expect("approved expiry") > claim.expires_at.expect("claim expiry"),
            "approval resets the expiry rather than inheriting the claim's"
        );
    }

    #[tokio::test]
    async fn an_illegal_transition_writes_nothing() {
        let store = store().await;
        let ctx = ctx();
        let item = store
            .propose(&ctx, draft("a deck", 80))
            .await
            .expect("propose");
        store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Rejected,
                Some("ben"),
                None,
            )
            .await
            .expect("reject");
        let err = store
            .decide(
                &ctx,
                item.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect_err("rejected is terminal");
        assert!(format!("{err:#}").contains("already left the lifecycle"));

        let still = store
            .item(&ctx, item.knowledge_id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(still.state, KnowledgeState::Rejected, "nothing moved");
    }

    fn ids(slice: &ReviewSlice) -> Vec<Uuid> {
        slice
            .entries
            .iter()
            .map(|entry| entry.knowledge_id)
            .collect()
    }

    /// The review index, against real partitions: ascending is priority
    /// descending then newest, the cursor resumes after a key, and a decision
    /// MOVES the row to the new state's partition.
    #[tokio::test]
    async fn the_review_index_is_in_review_order_and_moves_on_decision() {
        let store = store().await;
        let ctx = ctx();
        let low = store.propose(&ctx, draft("low", 10)).await.expect("low");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let high_old = store
            .propose(&ctx, draft("high-old", 90))
            .await
            .expect("ho");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let high_new = store
            .propose(&ctx, draft("high-new", 90))
            .await
            .expect("hn");

        let all = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("slice");
        assert_eq!(
            ids(&all),
            [
                high_new.knowledge_id,
                high_old.knowledge_id,
                low.knowledge_id
            ]
        );
        assert!(!all.more);
        assert!(all.entries.iter().all(|entry| entry.expires_at.is_some()));

        let first = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 1)
            .await
            .expect("first");
        assert!(first.more, "a partition that goes on says so");
        let rest = store
            .review_slice(
                &ctx,
                KnowledgeState::Proposed,
                Some(&first.entries[0].review_key),
                10,
            )
            .await
            .expect("rest");
        assert_eq!(ids(&rest), [high_old.knowledge_id, low.knowledge_id]);

        store
            .decide(
                &ctx,
                high_old.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect("approve");
        let proposed = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("proposed");
        let approved = store
            .review_slice(&ctx, KnowledgeState::Approved, None, 10)
            .await
            .expect("approved");
        assert_eq!(ids(&proposed), [high_new.knowledge_id, low.knowledge_id]);
        assert_eq!(ids(&approved), [high_old.knowledge_id], "moved, not copied");
    }

    /// C2 against the real store: a lapsed claim is expired and not open, a
    /// claim forty days out is open, and nothing is in two views.
    #[tokio::test]
    async fn the_views_partition_the_cql_store() {
        use ferrosa_memory_core::knowledge_review::{ReviewView, review_page};
        let store = store().await;
        let ctx = ctx();
        let mut lapsed = draft("lapsed", 50);
        lapsed.expires_in_days = -1;
        let mut far = draft("far", 50);
        far.expires_in_days = 40;
        store.propose(&ctx, lapsed).await.expect("lapsed");
        store.propose(&ctx, far).await.expect("far");
        let kept = store.propose(&ctx, draft("kept", 40)).await.expect("kept");
        store
            .decide(
                &ctx,
                kept.knowledge_id,
                KnowledgeState::Approved,
                Some("ben"),
                None,
            )
            .await
            .expect("approve");
        let decided = store.propose(&ctx, draft("decided", 50)).await.expect("d");
        store
            .decide(
                &ctx,
                decided.knowledge_id,
                KnowledgeState::Rejected,
                Some("ben"),
                None,
            )
            .await
            .expect("reject");

        let now = chrono::Utc::now();
        let mut titles = Vec::new();
        for view in ReviewView::ALL {
            let page = review_page(&store, &ctx, view, None, 50, now)
                .await
                .expect("page");
            assert_eq!(page.next_cursor, None);
            titles.push(
                page.rows
                    .iter()
                    .map(|row| (row.item.title.clone(), row.shown_state()))
                    .collect::<Vec<_>>(),
            );
        }
        assert_eq!(titles[0], [("far".to_owned(), "proposed")]);
        assert_eq!(titles[1], [("lapsed".to_owned(), "expired")]);
        assert_eq!(
            titles[2],
            [
                ("decided".to_owned(), "rejected"),
                ("kept".to_owned(), "approved")
            ]
        );

        // C13: past the approval's expiry the approved row reads from the
        // approved partition into expired, and leaves decided.
        let later = now + chrono::Duration::days(DEFAULT_EXPIRY_DAYS + 1);
        let expired = review_page(&store, &ctx, ReviewView::Expired, None, 50, later)
            .await
            .expect("expired later");
        let lapsed_approval = expired
            .rows
            .iter()
            .find(|row| row.item.title == "kept")
            .expect("the lapsed approval is expired");
        assert_eq!(lapsed_approval.shown_state(), "expired");
        assert_eq!(
            lapsed_approval.derived_from(),
            Some(KnowledgeState::Approved)
        );
        let decided = review_page(&store, &ctx, ReviewView::Decided, None, 50, later)
            .await
            .expect("decided later");
        let decided: Vec<&str> = decided
            .rows
            .iter()
            .map(|row| row.item.title.as_str())
            .collect();
        assert_eq!(decided, ["decided"]);
    }

    /// A keyspace of its own holding only the knowledge tables.
    ///
    /// The backfill scans the WHOLE keyspace. Run in the shared one, it read
    /// another test's claim, that test approved it, and the backfill's write
    /// then put a stale proposed row back: the race `resolve` repairs, made
    /// by the test suite itself. A private keyspace keeps the two apart.
    #[allow(deprecated)]
    async fn private_keyspace(session: &ferrosa_memory_core::cql_storage::CqlSession) -> String {
        use ferrosa_memory_core::migration::{qualify_ddl, split_cql};
        // 48 characters at most: "kbf_" and a 32-digit uuid is 36.
        let keyspace = format!("kbf_{}", Uuid::new_v4().simple());
        session
            .query_unpaged(
                format!(
                    "CREATE KEYSPACE {keyspace} WITH replication = \
                     {{'class': 'SimpleStrategy', 'replication_factor': 1}}"
                ),
                (),
            )
            .await
            .expect("create the keyspace");
        for ddl in [
            include_str!("../../../ddl/056_knowledge_items.cql"),
            include_str!("../../../ddl/080_knowledge_review_index.cql"),
        ] {
            for statement in split_cql(&qualify_ddl(ddl, &keyspace)) {
                session
                    .query_unpaged(statement, ())
                    .await
                    .expect("apply knowledge DDL");
            }
        }
        keyspace
    }

    /// Migration 80's data half puts an item written before the index existed
    /// back into it, under its current state, and records that it finished.
    #[tokio::test]
    async fn the_backfill_indexes_an_item_the_review_index_lacks() {
        let (session, _) = session().await;
        let keyspace = private_keyspace(&session).await;
        let store = CqlKnowledgeStore::new(session.clone(), keyspace.clone());
        let ctx = ctx();
        let item = store
            .propose(&ctx, draft("legacy", 70))
            .await
            .expect("item");
        // Make it look written before migration 80: no review row.
        #[allow(deprecated)]
        session
            .query_unpaged(
                format!(
                    "DELETE FROM {keyspace}.knowledge_by_review \
                     WHERE tenant_id = ? AND state = ? AND review_key = ?"
                ),
                (
                    ctx.tenant_id,
                    "proposed",
                    review_key(70, item.created_at, item.knowledge_id).expect("key"),
                ),
            )
            .await
            .expect("remove the review row");
        let empty = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("slice");
        assert!(empty.entries.is_empty(), "the precondition: not indexed");
        assert!(!store.review_index_built().await.expect("marker"));

        let indexed = backfill_review_index(&session, &keyspace)
            .await
            .expect("backfill")
            .expect("it ran");
        assert!(indexed >= 1);
        let slice = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("slice");
        assert_eq!(ids(&slice), [item.knowledge_id]);
        assert!(store.review_index_built().await.expect("marker"));
        assert_eq!(
            backfill_review_index(&session, &keyspace)
                .await
                .expect("second run"),
            None,
            "a finished backfill does not rescan"
        );

        // The straggler: the item is approved, then a late backfill write
        // puts its proposed row back. A read removes it instead of skipping
        // it forever.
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
        #[allow(deprecated)]
        session
            .query_unpaged(
                format!(
                    "INSERT INTO {keyspace}.knowledge_by_review \
                     (tenant_id, state, review_key, knowledge_id, expires_at) \
                     VALUES (?, ?, ?, ?, ?)"
                ),
                (
                    ctx.tenant_id,
                    "proposed",
                    review_key(70, item.created_at, item.knowledge_id).expect("key"),
                    item.knowledge_id,
                    item.expires_at,
                ),
            )
            .await
            .expect("the stale row");
        let open = ferrosa_memory_core::knowledge_review::review_page(
            &store,
            &ctx,
            ferrosa_memory_core::knowledge_review::ReviewView::Open,
            None,
            10,
            chrono::Utc::now(),
        )
        .await
        .expect("open");
        assert!(open.rows.is_empty(), "an approved item is not open");
        let proposed = store
            .review_slice(&ctx, KnowledgeState::Proposed, None, 10)
            .await
            .expect("slice");
        assert!(proposed.entries.is_empty(), "the stale row was removed");

        #[allow(deprecated)]
        session
            .query_unpaged(format!("DROP KEYSPACE {keyspace}"), ())
            .await
            .expect("drop the private keyspace");
    }

    /// GitHub as a table, for the watcher against real partitions.
    struct TableGitHub(std::collections::HashMap<u64, ferrosa_memory_core::github_watch::PrState>);

    impl ferrosa_memory_core::github_watch::GitHub for TableGitHub {
        async fn login(&self) -> Result<String, ferrosa_memory_core::github_watch::GithubError> {
            Ok("ferrosa-bot".to_owned())
        }

        async fn pull_state(
            &self,
            pull: &ferrosa_memory_core::github_watch::PullRef,
        ) -> Result<
            ferrosa_memory_core::github_watch::PrState,
            ferrosa_memory_core::github_watch::GithubError,
        > {
            Ok(self
                .0
                .get(&pull.number)
                .cloned()
                .unwrap_or(ferrosa_memory_core::github_watch::PrState::Open))
        }
    }

    fn pull_draft(title: &str, number: u64) -> ClaimDraft {
        ClaimDraft {
            body_url: Some(format!(
                "https://github.com/ferrosadb/ferrosa-memory-private/pull/{number}"
            )),
            ..draft(title, 50)
        }
    }

    /// D6 and C15 on the CQL store: a merged PR approves its open claim as
    /// the merger, and a closed PR against an in-app approval leaves the
    /// approval standing with the disagreement recorded and read back.
    #[tokio::test]
    async fn the_github_watcher_decides_open_claims_and_flags_decided_ones() {
        use ferrosa_memory_core::github_watch::{PrState, WatchLimits, Watcher};
        let store = store().await;
        let ctx = ctx();
        let merged = store
            .propose(&ctx, pull_draft("merged", 101))
            .await
            .expect("proposed");
        let approved = store
            .propose(&ctx, pull_draft("approved in the app", 102))
            .await
            .expect("proposed");
        store
            .decide(
                &ctx,
                approved.knowledge_id,
                KnowledgeState::Approved,
                Some("device:ben"),
                None,
            )
            .await
            .expect("approved in the app");
        let github = TableGitHub(
            [
                (
                    101,
                    PrState::Merged {
                        by: Some("octocat".to_owned()),
                    },
                ),
                (
                    102,
                    PrState::Closed {
                        by: Some("hubot".to_owned()),
                    },
                ),
            ]
            .into_iter()
            .collect(),
        );

        let report = Watcher::new(WatchLimits::default())
            .sweep(&store, &ctx, &github, &chrono::Utc::now)
            .await
            .expect("sweep");

        assert_eq!((report.decided, report.flagged), (1, 1), "{report:?}");
        let after = store
            .item(&ctx, merged.knowledge_id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(after.state, KnowledgeState::Approved);
        assert_eq!(after.reviewed_by.as_deref(), Some("github:octocat"));
        let kept = store
            .item(&ctx, approved.knowledge_id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(kept.state, KnowledgeState::Approved);
        assert_eq!(kept.reviewed_by.as_deref(), Some("device:ben"));
        let flag = store
            .github_disagreement(&ctx, approved.knowledge_id)
            .await
            .expect("read")
            .expect("flagged");
        assert_eq!(flag.stored_state, KnowledgeState::Approved);
        assert_eq!(flag.outcome, GithubOutcome::Closed);
        assert_eq!(flag.actor, "github:hubot");
        assert_eq!(
            flag.pr_url,
            "https://github.com/ferrosadb/ferrosa-memory-private/pull/102"
        );
        assert_eq!(
            store
                .github_disagreement(&ctx, merged.knowledge_id)
                .await
                .expect("read"),
            None
        );
    }

    /// The watcher's write is conditional on its read: on the CQL store a
    /// decision landing after the read refuses the write.
    #[tokio::test]
    async fn a_github_decision_on_a_stale_read_is_refused() {
        let store = store().await;
        let ctx = ctx();
        let seen = store
            .propose(&ctx, pull_draft("raced", 103))
            .await
            .expect("proposed");
        store
            .decide(
                &ctx,
                seen.knowledge_id,
                KnowledgeState::Approved,
                Some("device:ben"),
                None,
            )
            .await
            .expect("approved in the app");

        let written = store
            .decide_unchanged(&ctx, &seen, KnowledgeState::Rejected, "github:hubot")
            .await
            .expect("refused, not failed");

        assert_eq!(written, None);
        let after = store
            .item(&ctx, seen.knowledge_id)
            .await
            .expect("read")
            .expect("exists");
        assert_eq!(after.state, KnowledgeState::Approved);
        assert_eq!(after.reviewed_by.as_deref(), Some("device:ben"));

        // And an unchanged read is written.
        let current = after;
        let written = store
            .decide_unchanged(&ctx, &current, KnowledgeState::Rejected, "github:hubot")
            .await
            .expect("written");
        assert_eq!(
            written.map(|item| item.state),
            Some(KnowledgeState::Rejected)
        );
    }
}

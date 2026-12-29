// Uses the scylla 0.15 LegacySession API, as every live test in this crate does.
#![allow(deprecated)]
//! Live coverage for forget-token redemption (Q-RET-06/07, F-04).
//!
//! `confirm` spends a token by writing the forget journal row with
//! `INSERT ... IF NOT EXISTS`, then marks it `completed` with a plain UPDATE.
//! The unit tests run that against `MockStorage`, which cannot show what
//! Ferrosa does with it: LWT-written cells once carried timestamps 1000x too
//! high, so every later plain write to the row silently lost. This test reads
//! the status back from a real cluster, and checks that a replay of the token
//! is refused by the engine's conditional insert and leaves a restored item
//! restored.
//!
//! Run against the isolated test cluster (never the memory cluster):
//!   scripts/start-test-cluster.sh
//!   FERROSA_TEST_CQL_PORT=19542 cargo nextest run --profile needs_cluster \
//!     -p ferrosa-memory-core --test forget_redemption_live

mod needs_cluster {
    use ferrosa_memory_core::config::FerrosaCqlConfig;
    use ferrosa_memory_core::cql_storage::CqlStorage;
    use ferrosa_memory_core::forget::{self, CandidateRef, ForgetMode, ForgetToken};
    use ferrosa_memory_core::storage::Storage;
    use ferrosa_memory_core::test_cluster::TestClusterConfig;
    use ferrosa_memory_core::types::{EntityEntry, MemoryState, TenantContext};
    use scylla::SessionBuilder;
    use uuid::Uuid;

    const KEY: &[u8] = b"forget-live-key-0000000000000000";

    fn cluster() -> TestClusterConfig {
        TestClusterConfig::from_env_or_panic()
    }

    /// A fresh keyspace migrated by the production runner, then a `CqlStorage` on it.
    async fn bare_storage(cfg: &TestClusterConfig, keyspace: &str) -> CqlStorage {
        let admin = SessionBuilder::new()
            .known_node(cfg.contact_point())
            .build_legacy()
            .await
            .expect("connect to the test cluster");
        admin
            .query_unpaged(format!("DROP KEYSPACE IF EXISTS {keyspace}"), ())
            .await
            .expect("drop a leftover test keyspace");
        ferrosa_memory_core::migration::run_migrations(&admin, keyspace)
            .await
            .expect("every migration applies to a fresh keyspace");
        CqlStorage::connect(&FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![cfg.contact_point()],
            keyspace: keyspace.to_owned(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        })
        .await
        .expect("CqlStorage connects to the migrated keyspace")
    }

    /// Positive forget cases use the same graph-backed adapter as serving.
    async fn storage(cfg: &TestClusterConfig, keyspace: &str) -> CqlStorage {
        use ferrosa_memory_core::graph::{GraphClient, GraphConfig};
        let storage = bare_storage(cfg, keyspace).await;
        let graph = GraphClient::connect(&GraphConfig {
            http_url: cfg.graph_url.clone(),
            username: "ferrosa_admin".into(),
            password: "ferrosa_admin".into(),
            keyspace: keyspace.into(),
        })
        .await
        .expect("connect graph for positive forget cases");
        storage.with_graph_client(std::sync::Arc::new(graph))
    }

    /// Mint the token `propose` would hand back for `entity`. Minted directly so
    /// the test depends on the redemption path, not on the search legs.
    fn token_for(ctx: &TenantContext, entity: &EntityEntry) -> String {
        let token = ForgetToken {
            candidates: vec![CandidateRef {
                object_id: entity.entity_id,
                object_type: "entity".into(),
                session_id: entity.session_id,
                content_hash: forget::entity_content_hash(entity),
            }],
            scope_hash: "forget-redemption-live".into(),
            created_at: jiff::Timestamp::now().as_second(),
            tenant_id: ctx.tenant_id,
            actor: ctx.session_origin.clone(),
            nonce: Uuid::new_v4(),
        };
        forget::encode(&token, KEY).expect("encode the token")
    }

    async fn confirm(
        storage: &CqlStorage,
        ctx: &TenantContext,
        token: &str,
        id: Uuid,
    ) -> anyhow::Result<forget::ConfirmResult> {
        forget::confirm(
            storage,
            ctx,
            token,
            &[id],
            ForgetMode::Retract,
            false,
            "live",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
    }

    async fn state(storage: &CqlStorage, ctx: &TenantContext, entity: &EntityEntry) -> MemoryState {
        storage
            .entity_get_by_id(ctx, entity.session_id, entity.entity_id)
            .await
            .expect("read the entity")
            .expect("a retract never deletes the row")
            .state
    }

    /// Confirm spends the token with a conditional insert; the later status
    /// update lands on that row; a replay after a restore is refused and the
    /// restore stands.
    #[tokio::test]
    async fn a_redeemed_token_is_completed_and_a_replay_is_refused() {
        let cfg = cluster();
        let storage = storage(&cfg, "forget_redemption_live").await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let entity = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            entity_name: "Forget redemption fixture".into(),
            entity_type: "concept".into(),
            context_snippet: "forget me once".into(),
            confidence: 1.0,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        storage
            .entity_put(&ctx, &entity)
            .await
            .expect("write the fixture");
        let token = token_for(&ctx, &entity);

        let confirmed = confirm(&storage, &ctx, &token, entity.entity_id)
            .await
            .expect("the first confirm redeems the token");
        assert_eq!(confirmed.forgotten.len(), 1, "{confirmed:?}");
        let journal = storage
            .forget_journal_get(&ctx, confirmed.forget_id)
            .await
            .expect("read the journal row")
            .expect("the conditional insert wrote the journal row");
        assert_eq!(
            journal.status, "completed",
            "the plain status UPDATE must land on the LWT-written row"
        );
        assert!(
            storage
                .forget_journal_list_unfinished(&ctx)
                .await
                .expect("list unfinished journals")
                .is_empty(),
            "nothing is left for recovery"
        );
        assert_eq!(
            state(&storage, &ctx, &entity).await,
            MemoryState::Unavailable
        );

        assert!(
            forget::restore(&storage, &ctx, entity.entity_id, 7, jiff::Timestamp::now())
                .await
                .expect("restore")
        );
        let err = confirm(&storage, &ctx, &token, entity.entity_id)
            .await
            .expect_err("a replayed token must be refused");
        assert!(err.to_string().contains("already used"), "{err}");
        assert_eq!(
            state(&storage, &ctx, &entity).await,
            MemoryState::Active,
            "the restore stands"
        );
    }

    /// A permanent forget takes the name with it. The graph delete removes the
    /// entity's row, and only that row says under which name it is indexed.
    #[tokio::test]
    async fn a_permanent_forget_leaves_no_name_and_no_locator() {
        let keyspace = "forget_name_index_live";
        let storage = storage(&cluster(), keyspace).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let entity = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            entity_name: "Zqrareville".into(),
            entity_type: "location".into(),
            context_snippet: "a secret place".into(),
            confidence: 1.0,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        let written = storage.entity_put(&ctx, &entity).await;
        written.expect("write the fixture");
        for (table, expected) in [("entity_name_index", 1), ("item_locator", 1)] {
            let query = format!("SELECT * FROM {{ks}}.{table}");
            assert_eq!(run(&storage, keyspace, &query, ()).await, expected);
        }

        let token = token_for(&ctx, &entity);
        let forgotten = forget::confirm(
            &storage,
            &ctx,
            &token,
            &[entity.entity_id],
            ForgetMode::Hard,
            true,
            "live",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .expect("forget for good");
        assert_eq!(forgotten.forgotten.len(), 1, "{forgotten:?}");

        for table in ["entity_name_index", "item_locator", "entity_store"] {
            let query = format!("SELECT * FROM {{ks}}.{table}");
            let left = run(&storage, keyspace, &query, ()).await;
            assert_eq!(left, 0, "{table} still has the forgotten entity");
        }
    }

    /// Shares that release 0.59.2 stored, over several pages of the driver: the
    /// sweep deletes the ones whose note the journal says was permanently
    /// forgotten, keeps the rest, and has nothing to do once the table is gone.
    #[tokio::test]
    async fn the_sweep_deletes_stored_shares_of_forgotten_notes_across_pages() {
        use ferrosa_memory_core::shared_copies::{SharedCopySweep, sweep_forgotten_copies};
        use ferrosa_memory_core::types::ForgetJournalEntry;
        const FORGOTTEN: usize = 1100;
        const UNPROVEN: usize = 50;
        let cfg = cluster();
        let keyspace = "forget_shared_copies_live";
        let storage = bare_storage(&cfg, keyspace).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let (note, session_id) = (Uuid::new_v4(), Uuid::new_v4());
        for i in 0..FORGOTTEN + UNPROVEN {
            let note_id = if i < FORGOTTEN { note } else { Uuid::new_v4() };
            storage
                .session()
                .query_unpaged(
                    format!(
                        "INSERT INTO {keyspace}.note_share_entitlements \
                         (share_id, owner_account_id, note_id, recipient_account_id, \
                          entitlement_json, revoked) VALUES (?, ?, ?, ?, ?, false)"
                    ),
                    (
                        Uuid::new_v4(),
                        ctx.tenant_id,
                        note_id,
                        Uuid::new_v4(),
                        "private text",
                    ),
                )
                .await
                .expect("store a share");
        }
        let now = jiff::Timestamp::now();
        let journal = ForgetJournalEntry {
            tenant_id: ctx.tenant_id,
            forget_id: Uuid::new_v4(),
            target_ids: serde_json::json!([{
                "object_type": "entity", "object_id": note, "session_id": session_id,
            }])
            .to_string(),
            mode: "hard".into(),
            step_states: "{}".into(),
            status: "completed".into(),
            reason: "live".into(),
            actor: "tester".into(),
            created_at: now,
            updated_at: now,
            lease_version: None,
            lease_expires_at: None,
        };
        assert!(
            storage
                .forget_journal_insert_if_absent(&ctx, &journal)
                .await
                .expect("record the forget")
        );

        let swept = |deleted, unproven| SharedCopySweep {
            deleted,
            kept: 0,
            unproven,
        };
        let too_early = sweep_forgotten_copies(&storage, "test")
            .await
            .expect("sweep before the backfill");
        assert_eq!(too_early, swept(0, FORGOTTEN + UNPROVEN));
        // A server start does this before it serves.
        ferrosa_memory_core::item_locator::backfill(storage.session(), keyspace)
            .await
            .expect("backfill the locator");
        let first = sweep_forgotten_copies(&storage, "test")
            .await
            .expect("sweep");
        assert_eq!(first, swept(FORGOTTEN, UNPROVEN));
        let second = sweep_forgotten_copies(&storage, "test")
            .await
            .expect("sweep again");
        assert_eq!(second, swept(0, UNPROVEN));

        storage
            .session()
            .query_unpaged(format!("DROP TABLE {keyspace}.note_share_entitlements"), ())
            .await
            .expect("drop the table");
        let third = sweep_forgotten_copies(&storage, "test")
            .await
            .expect("a database without the table has nothing to sweep");
        assert_eq!(third, swept(0, 0));
    }

    fn note_in(ctx: &TenantContext, session_id: Uuid) -> EntityEntry {
        EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id,
            entity_name: "a note".into(),
            entity_type: "fact".into(),
            context_snippet: "still stored text".into(),
            confidence: 1.0,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        }
    }

    /// Run `cql` in the test keyspace, `{ks}` standing for its name.
    async fn run(
        storage: &CqlStorage,
        keyspace: &str,
        cql: &str,
        values: impl scylla::serialize::row::SerializeRow,
    ) -> usize {
        storage
            .session()
            .query_unpaged(cql.replace("{ks}", keyspace), values)
            .await
            .expect(cql)
            .rows_or_empty()
            .len()
    }

    async fn share_note(storage: &CqlStorage, keyspace: &str, owner: Uuid, note: Uuid) -> Uuid {
        let share_id = Uuid::new_v4();
        run(
            storage,
            keyspace,
            "INSERT INTO {ks}.note_share_entitlements \
             (share_id, owner_account_id, note_id, recipient_account_id, entitlement_json, \
              revoked) VALUES (?, ?, ?, ?, 'private text', false)",
            (share_id, owner, note, Uuid::new_v4()),
        )
        .await;
        share_id
    }

    async fn share_is_stored(storage: &CqlStorage, keyspace: &str, share_id: Uuid) -> bool {
        let query = "SELECT share_id FROM {ks}.note_share_entitlements WHERE share_id = ?";
        run(storage, keyspace, query, (share_id,)).await == 1
    }

    async fn journal_forget(
        storage: &CqlStorage,
        ctx: &TenantContext,
        (note, session_id): (Uuid, Uuid),
        mode: &str,
        status: &str,
    ) {
        let at = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(5);
        let journal = ferrosa_memory_core::types::ForgetJournalEntry {
            tenant_id: ctx.tenant_id,
            forget_id: Uuid::new_v4(),
            target_ids: serde_json::json!([{
                "object_type": "entity", "object_id": note, "session_id": session_id,
            }])
            .to_string(),
            mode: mode.into(),
            step_states: "{}".into(),
            status: status.into(),
            reason: "live".into(),
            actor: "tester".into(),
            created_at: at,
            updated_at: at,
            lease_version: None,
            lease_expires_at: None,
        };
        let written = storage.forget_journal_insert_if_absent(ctx, &journal).await;
        assert!(written.expect("record the forget"));
    }

    /// A note row with a required column missing cannot be read as an entity, but
    /// the note is still stored: the sweep keeps its share. A row recreated by a
    /// state update that lost to the delete holds no note, and does not.
    #[tokio::test]
    async fn the_sweep_keeps_the_share_of_a_damaged_note_but_not_of_an_empty_row() {
        use ferrosa_memory_core::shared_copies::sweep_forgotten_copies;
        let keyspace = "forget_damaged_note_live";
        let storage = bare_storage(&cluster(), keyspace).await;
        ferrosa_memory_core::item_locator::backfill(storage.session(), keyspace)
            .await
            .expect("backfill the locator");
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let session_id = Uuid::new_v4();
        for column in ["entity_name", "entity_type", "context_snippet"] {
            let note = note_in(&ctx, session_id);
            let key = (ctx.tenant_id, session_id, note.entity_id);
            storage.entity_put(&ctx, &note).await.expect("store a note");
            let share = share_note(&storage, keyspace, ctx.tenant_id, note.entity_id).await;
            // Retracted and restored: a completed journal, no retraction record.
            let target = (note.entity_id, session_id);
            journal_forget(&storage, &ctx, target, "retract", "completed").await;
            let damage = format!(
                "DELETE {column} FROM {{ks}}.entity_store \
                 WHERE tenant_id = ? AND session_id = ? AND entity_id = ?"
            );
            run(&storage, keyspace, &damage, key).await;
            sweep_forgotten_copies(&storage, "test")
                .await
                .expect("sweep");
            assert!(
                share_is_stored(&storage, keyspace, share).await,
                "without {column}"
            );

            let deleted = storage
                .entity_delete(&ctx, session_id, note.entity_id)
                .await;
            assert!(deleted.expect("delete the note"), "without {column}");
            let late = "UPDATE {ks}.entity_store SET state = 'active' \
                        WHERE tenant_id = ? AND session_id = ? AND entity_id = ?";
            run(&storage, keyspace, late, key).await;
            let row = "SELECT entity_id FROM {ks}.entity_store \
                       WHERE tenant_id = ? AND session_id = ? AND entity_id = ?";
            assert_eq!(run(&storage, keyspace, row, key).await, 1);
            sweep_forgotten_copies(&storage, "test")
                .await
                .expect("sweep");
            assert!(!share_is_stored(&storage, keyspace, share).await);
        }
    }

    /// An interrupted hard forget names a session its note has since left. While
    /// the locator cannot say where the note is, nothing of it is deleted and the
    /// forget stays open; once it can, the forget is closed and the note kept.
    #[tokio::test]
    async fn a_start_keeps_a_moved_note_whether_or_not_the_locator_knows_it() {
        let keyspace = "forget_moved_note_live";
        let storage = storage(&cluster(), keyspace).await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let note = note_in(&ctx, Uuid::new_v4());
        storage.entity_put(&ctx, &note).await.expect("store a note");
        let fact = ferrosa_memory_core::types::TemporalEvent {
            tenant_id: ctx.tenant_id,
            entity_id: note.entity_id,
            event_time: jiff::Timestamp::now(),
            event_id: Uuid::now_v7(),
            fact_text: "a fact".into(),
            supersedes_id: None,
            valid_until: None,
            source_session: note.session_id,
            confidence: 1.0,
        };
        storage
            .temporal_put(&ctx, &fact)
            .await
            .expect("store a fact");
        let share = share_note(&storage, keyspace, ctx.tenant_id, note.entity_id).await;
        // As a row from before migration 075: stored, but not located.
        let unlocate = "DELETE FROM {ks}.item_locator WHERE tenant_id = ? AND item_id = ?";
        run(
            &storage,
            keyspace,
            unlocate,
            (ctx.tenant_id, note.entity_id),
        )
        .await;
        let target = (note.entity_id, Uuid::new_v4());
        journal_forget(&storage, &ctx, target, "hard", "in_progress").await;

        for located in [false, true] {
            if located {
                ferrosa_memory_core::item_locator::backfill(storage.session(), keyspace)
                    .await
                    .expect("backfill the locator");
            }
            let now = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(1);
            let finished = forget::finish_permanent_forgets(&storage, "test", now).await;
            assert_eq!(finished.is_ok(), located, "{finished:?}");
            let open = storage.forget_journal_list_unfinished(&ctx).await;
            assert_eq!(open.expect("read the journal").is_empty(), located);
            assert_eq!(state(&storage, &ctx, &note).await, MemoryState::Active);
            let fact = storage.temporal_get_current(&ctx, note.entity_id).await;
            assert!(fact.expect("read the fact").is_some());
            assert!(share_is_stored(&storage, keyspace, share).await);
        }
    }

    /// The journal lease is a conditional update on the `int` fencing token: a
    /// claim from the token the row holds wins, a second claim from the same
    /// token loses and changes nothing, and a claim on a missing row loses. The
    /// row starts with no token, as one from before migration 78 does, so this
    /// also shows `IF lease_version = null` matching it. (The condition is on an
    /// `int` because Ferrosa never matches one on a `timestamp`.)
    #[tokio::test]
    async fn the_journal_lease_is_taken_by_exactly_one_claim() {
        use ferrosa_memory_core::types::ForgetJournalEntry;
        let cfg = cluster();
        let storage = storage(&cfg, "forget_journal_lease_live").await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let ms = |t: jiff::Timestamp| {
            t.round(
                jiff::TimestampRound::new()
                    .smallest(jiff::Unit::Millisecond)
                    .mode(jiff::RoundMode::Trunc),
            )
            .unwrap()
        };
        let now = ms(jiff::Timestamp::now());
        let entry = ForgetJournalEntry {
            tenant_id: ctx.tenant_id,
            forget_id: Uuid::new_v4(),
            target_ids: "[]".into(),
            mode: "retract".into(),
            step_states: "{}".into(),
            status: "in_progress".into(),
            reason: "live".into(),
            actor: "tester".into(),
            created_at: now,
            updated_at: now,
            lease_version: None,
            lease_expires_at: None,
        };
        assert!(
            storage
                .forget_journal_insert_if_absent(&ctx, &entry)
                .await
                .expect("write the journal row")
        );
        let claim = |observed: Option<i32>, next: i32, forget_id: Uuid| {
            let storage = &storage;
            let ctx = &ctx;
            let created_at = entry.created_at;
            async move {
                storage
                    .forget_journal_claim(
                        ctx,
                        created_at,
                        forget_id,
                        observed,
                        next,
                        now.checked_add(jiff::Span::new().seconds(i64::from(next)))
                            .expect("timestamp arithmetic stays in range"),
                    )
                    .await
                    .expect("claim")
            }
        };

        assert!(
            claim(None, 1, entry.forget_id).await,
            "a claim from null wins"
        );
        assert!(
            !claim(None, 1, entry.forget_id).await,
            "a second claim from null loses"
        );
        assert!(
            claim(Some(1), 2, entry.forget_id).await,
            "a renewal from 1 wins"
        );
        assert!(
            !claim(Some(1), 3, entry.forget_id).await,
            "a stale claim from 1 loses"
        );
        let row = storage
            .forget_journal_get(&ctx, entry.forget_id)
            .await
            .expect("read the journal row")
            .expect("the row exists");
        assert_eq!(
            row.lease_version,
            Some(2),
            "the losing claims changed nothing"
        );
        assert_eq!(
            row.lease_expires_at,
            Some(
                now.checked_add(jiff::Span::new().seconds(2))
                    .expect("timestamp arithmetic stays in range")
            )
        );
        assert!(
            !claim(None, 1, Uuid::new_v4()).await,
            "a claim on a missing row loses"
        );
    }

    /// A retract mark on an item's facts (migration 78) hides them from every
    /// fact reader, and removing it gives back exactly the rows that were there:
    /// the mark is one column of the row and touches no other.
    #[tokio::test]
    async fn a_retract_mark_hides_an_items_facts_and_unmarking_restores_them() {
        use ferrosa_memory_core::types::TemporalEvent;
        let cfg = cluster();
        let storage = storage(&cfg, "forget_retract_mark_live").await;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let ms = |t: jiff::Timestamp| {
            t.round(
                jiff::TimestampRound::new()
                    .smallest(jiff::Unit::Millisecond)
                    .mode(jiff::RoundMode::Trunc),
            )
            .unwrap()
        };
        let (entity, other) = (Uuid::new_v4(), Uuid::new_v4());
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        let fact = |entity_id: Uuid, event_id: Uuid, age: i64, until: Option<i64>| TemporalEvent {
            tenant_id: ctx.tenant_id,
            entity_id,
            event_time: ms(jiff::Timestamp::now()
                .checked_sub(jiff::Span::new().hours(age * 24))
                .expect("timestamp arithmetic stays in range")),
            event_id,
            fact_text: format!("fact {event_id}"),
            supersedes_id: None,
            valid_until: until.map(|d| {
                ms(jiff::Timestamp::now()
                    .checked_sub(jiff::Span::new().hours(d * 24))
                    .expect("timestamp arithmetic stays in range"))
            }),
            source_session: Uuid::new_v4(),
            confidence: 0.75,
        };
        let facts = [
            fact(entity, old, 3, Some(2)),
            fact(entity, new, 2, None),
            fact(other, Uuid::new_v4(), 1, None),
        ];
        for f in &facts {
            storage.temporal_put(&ctx, f).await.expect("write a fact");
        }
        let of = |all: Vec<TemporalEvent>, id: Uuid| {
            let mut rows: Vec<String> = all
                .into_iter()
                .filter(|f| f.entity_id == id)
                .map(|f| format!("{f:?}"))
                .collect();
            rows.sort();
            rows
        };
        let before = of(storage.temporal_list_all(&ctx).await.unwrap(), entity);
        assert_eq!(before.len(), 2);
        let current = storage
            .temporal_get_current(&ctx, entity)
            .await
            .unwrap()
            .expect("the newer fact is current");
        assert_eq!(current.event_id, new, "the superseded fact is not current");

        storage
            .temporal_set_retracted(&ctx, entity, Some(Uuid::new_v4()))
            .await
            .expect("mark the facts");
        let all = storage.temporal_list_all(&ctx).await.unwrap();
        assert_eq!(of(all.clone(), entity), Vec::<String>::new());
        assert_eq!(of(all, other).len(), 1, "another item's facts stay");
        assert!(
            storage
                .temporal_get_current(&ctx, entity)
                .await
                .unwrap()
                .is_none()
        );

        storage
            .temporal_set_retracted(&ctx, entity, None)
            .await
            .expect("unmark the facts");
        assert_eq!(
            of(storage.temporal_list_all(&ctx).await.unwrap(), entity),
            before
        );
        assert_eq!(
            format!(
                "{:?}",
                storage.temporal_get_current(&ctx, entity).await.unwrap()
            ),
            format!("{:?}", Some(current))
        );
    }

    /// The batch's storage (`CqlStorage`) makes a forget's graph writes only with
    /// a graph client. Without one a retract fails before it changes anything and
    /// leaves its journal pending; a purge used to delete the entity row and
    /// leave its edges. Given one, recovery rolls the forget forward and the
    /// purge removes the item with its edges.
    #[tokio::test]
    async fn cql_storage_forgets_through_its_graph_client_and_fails_without_one() {
        use ferrosa_memory_core::graph::{GraphClient, GraphConfig};
        use std::sync::Arc;
        async fn scoped_graph_node_count(
            cfg: &TestClusterConfig,
            keyspace: &str,
            ctx: &TenantContext,
            entity: &EntityEntry,
        ) -> u64 {
            let query = format!(
                "MATCH (n:Entity {{tenant_id: '{}', session_id: '{}', entity_id: '{}'}}) RETURN count(n)",
                ctx.tenant_id, entity.session_id, entity.entity_id,
            );
            let client = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap();
            let mut response = client
                .post(format!(
                    "{}/graph/query",
                    cfg.graph_url.trim_end_matches('/')
                ))
                .basic_auth("ferrosa_admin", Some("ferrosa_admin"))
                .json(&serde_json::json!({"query": query, "keyspace": keyspace}))
                .send()
                .await
                .expect("scoped graph node probe")
                .error_for_status()
                .expect("scoped graph probe must be accepted");
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.expect("scoped scalar response") {
                assert!(body.len() + chunk.len() <= 65536, "bounded scalar response");
                body.extend_from_slice(&chunk);
            }
            let result: serde_json::Value = serde_json::from_slice(&body).unwrap();
            result["rows"][0][0].as_u64().expect("scoped vertex count")
        }
        let cfg = cluster();
        let keyspace = "forget_cql_graph_live";
        let bare = bare_storage(&cfg, keyspace).await;
        let graph_config = GraphConfig {
            http_url: cfg.graph_url.clone(),
            username: "ferrosa_admin".into(),
            password: "ferrosa_admin".into(),
            keyspace: keyspace.into(),
        };
        let graph = Arc::new(
            GraphClient::connect(&graph_config)
                .await
                .expect("connect the graph client"),
        );
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "stdio".into(),
        };
        let entity = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: Uuid::new_v4(),
            session_id: Uuid::new_v4(),
            entity_name: "Forget through the graph fixture".into(),
            entity_type: "concept".into(),
            context_snippet: "purge me with my edges".into(),
            confidence: 1.0,
            created_at: jiff::Timestamp::now(),
            ..Default::default()
        };
        bare.entity_put(&ctx, &entity)
            .await
            .expect("write the fixture");
        graph
            .put_co_occurs_edge(
                ctx.tenant_id,
                entity.session_id,
                entity.entity_id,
                Uuid::new_v4(),
                0.5,
            )
            .await
            .expect("write an edge");
        assert_eq!(graph.count_edges(ctx.tenant_id).await.unwrap(), 1);
        assert_eq!(
            scoped_graph_node_count(&cfg, keyspace, &ctx, &entity).await,
            1,
            "the public edge writer must leave its scoped Entity vertex"
        );

        let err = confirm(&bare, &ctx, &token_for(&ctx, &entity), entity.entity_id)
            .await
            .expect_err("a retract without a graph client must fail");
        assert!(err.to_string().contains("GraphClient"), "{err}");
        assert_eq!(state(&bare, &ctx, &entity).await, MemoryState::Active);
        assert_eq!(
            bare.forget_journal_list_unfinished(&ctx)
                .await
                .unwrap()
                .len(),
            1,
            "the forget stays pending for recovery"
        );

        let storage = bare.with_graph_client(graph.clone());
        let later = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().hours(1))
            .expect("timestamp arithmetic stays in range");
        assert_eq!(
            forget::recover_unfinished_forgets(&storage, &ctx, 7, later)
                .await
                .expect("recovery rolls the forget forward"),
            1
        );
        assert_eq!(
            state(&storage, &ctx, &entity).await,
            MemoryState::Unavailable
        );
        assert_eq!(
            graph.count_edges(ctx.tenant_id).await.unwrap(),
            0,
            "a retracted item's edge is hidden"
        );

        assert_eq!(
            scoped_graph_node_count(&cfg, keyspace, &ctx, &entity).await,
            1,
            "soft retraction must preserve the scoped vertex needed by hard purge"
        );

        let after_window = later
            .checked_add(jiff::Span::new().hours(8 * 24))
            .expect("timestamp arithmetic stays in range");
        assert_eq!(
            forget::purge_expired_retractions(&storage, &ctx, after_window)
                .await
                .expect("purge"),
            1
        );
        assert!(
            storage
                .entity_get_by_id(&ctx, entity.session_id, entity.entity_id)
                .await
                .unwrap()
                .is_none(),
            "the purge deletes the item"
        );
        // Read the edge table directly: the readers skip a marked row, so only
        // the table shows whether the purge deleted it.
        let rows = storage
            .session()
            .query_unpaged(
                format!(
                    "SELECT entity_b FROM {keyspace}.co_occurs_with \
                 WHERE entity_a = ? AND tenant_id = ? ALLOW FILTERING"
                ),
                (entity.entity_id, ctx.tenant_id),
            )
            .await
            .expect("read the edge table")
            .rows_or_empty();
        assert!(rows.is_empty(), "the purge deletes the edge, marked or not");
    }
}

//! Tenant dashboard counts. The directory records partition identities,
//! never fact totals. Deletes, partial writes and TTL expiry are reflected
//! by counting the live rows of each partition at refresh time.
use super::*;
use std::time::{Duration, Instant, SystemTime};

const READERS: usize = 6;
const VERIFY_MS: i64 = 3_600_000;

fn verified_at(sample: Option<i64>, now: i64) -> bool {
    sample.is_some_and(|t| (0..VERIFY_MS).contains(&now.saturating_sub(t)))
}

impl CqlStorage {
    pub(super) async fn register_derived_key(
        &self,
        tenant: Uuid,
        kind: &str,
        key: &str,
    ) -> anyhow::Result<()> {
        let sql = format!(
            "INSERT INTO {}.derived_keys_by_tenant (tenant_id,kind,cache_key,registered_ms) VALUES (?,?,?,?)",
            self.keyspace
        );
        self.session
            .query_unpaged(
                sql,
                (tenant, kind, key, jiff::Timestamp::now().as_millisecond()),
            )
            .await?;
        Ok(())
    }

    async fn directory_verified(&self, tenant: Uuid) -> anyhow::Result<bool> {
        let sql = format!(
            "SELECT registered_ms FROM {}.derived_keys_by_tenant WHERE tenant_id = ? AND kind = 'verified' AND cache_key = 'v1'",
            self.keyspace
        );
        let result = self.session.query_unpaged(sql, (tenant,)).await?;
        let map = build_col_map(result.col_specs());
        let rows = result.rows_or_empty();
        let sample = rows
            .first()
            .map(|row| cql_get(row, &map, "registered_ms"))
            .transpose()?;
        Ok(verified_at(sample, jiff::Timestamp::now().as_millisecond()))
    }

    async fn populate_directory(&self, tenant: Uuid) -> anyhow::Result<()> {
        use futures_util::TryStreamExt;
        let sql = format!(
            "SELECT DISTINCT tenant_id, cache_key FROM {}.derived_cache_by_query WHERE tenant_id = ? ALLOW FILTERING",
            self.keyspace
        );
        let session = share_typed_session(&self.session);
        let keys = session
            .query_iter(
                scylla::statement::query::Query::new(sql).with_page_size(128),
                (tenant,),
            )
            .await?
            .rows_stream::<(Uuid, String)>()?;
        keys.map_err(anyhow::Error::from)
            .try_for_each_concurrent(READERS, |(owner, key)| async move {
                anyhow::ensure!(tenant == owner, "unexpected tenant in derived key scan");
                self.register_derived_key(tenant, "key", &key).await
            })
            .await
    }

    async fn partition_total(&self, tenant: Uuid) -> anyhow::Result<usize> {
        let sql = format!(
            "SELECT cache_key FROM {}.derived_keys_by_tenant WHERE tenant_id = ? AND kind = 'key'",
            self.keyspace
        );
        let session = share_typed_session(&self.session);
        let keys = session
            .query_iter(
                scylla::statement::query::Query::new(sql).with_page_size(128),
                (tenant,),
            )
            .await?
            .rows_stream::<(String,)>()?;
        let count = self.session.prepare(format!("SELECT count(*) FROM {}.derived_cache_by_query WHERE tenant_id = ? AND cache_key = ?",self.keyspace)).await?;
        let mut counts = keys
            .map(|row| {
                let count = &count;
                async move {
                    let (key,) = row?;
                    let result = self.session.execute_unpaged(count, (tenant, key)).await?;
                    let map = build_col_map(result.col_specs());
                    let rows = result.rows_or_empty();
                    let row = rows
                        .first()
                        .ok_or_else(|| anyhow::anyhow!("missing partition count"))?;
                    let n = cql_get_i64_from_single_aggregate(
                        row,
                        &map,
                        &["system.count", "count", "count(*)"],
                    )?;
                    Ok::<usize, anyhow::Error>(n.try_into()?)
                }
            })
            .buffer_unordered(READERS);
        let mut total = 0usize;
        while let Some(n) = counts.next().await {
            total = total
                .checked_add(n?)
                .ok_or_else(|| anyhow::anyhow!("derived count overflow"))?;
        }
        Ok(total)
    }

    async fn refresh_derived(&self, ctx: &TenantContext) -> anyhow::Result<usize> {
        let tenant = ctx.tenant_id;
        if self.directory_verified(tenant).await? {
            return self.partition_total(tenant).await;
        }
        let exact = self.derived_cache_count(ctx).await?;
        // An incomplete bootstrap never marks a directory ready.
        if let Err(error) = self.verify_directory(tenant, exact).await {
            tracing::warn!(%error,"derived directory unverified; keeping the exact count");
        }
        Ok(exact)
    }

    async fn verify_directory(&self, tenant: Uuid, exact: usize) -> anyhow::Result<()> {
        // Only repair a mismatched directory. Hourly verification should not
        // rewrite thousands of unchanged rows.
        let mut total = self.partition_total(tenant).await?;
        if total != exact {
            self.populate_directory(tenant).await?;
            total = self.partition_total(tenant).await?;
        }
        anyhow::ensure!(
            total == exact,
            "derived partitions total {total}, expected {exact}"
        );
        self.register_derived_key(tenant, "verified", "v1").await
    }

    pub(super) fn derived_snapshot(&self, ctx: &TenantContext) -> EdgeCountSnapshot {
        let scope = EdgeCountScope {
            tenant_id: ctx.tenant_id,
            session_id: None,
        };
        let cache = self.derived_count_cache.clone();
        let (snapshot, start) = cache.snapshot_or_start_refresh(scope, Instant::now());
        if start {
            let storage = self.clone();
            let ctx = ctx.clone();
            tokio::spawn(async move {
                let result =
                    tokio::time::timeout(Duration::from_secs(120), storage.refresh_derived(&ctx))
                        .await;
                match result {
                    Ok(Ok(count)) => {
                        cache.record_success(scope, count, Instant::now(), SystemTime::now())
                    }
                    failure => {
                        cache.record_failure(scope, Instant::now());
                        tracing::warn!(
                            ?failure,
                            "derived count unavailable; retaining previous sample"
                        );
                    }
                }
            });
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn directory_requires_recent_verification() {
        assert!(!verified_at(None, VERIFY_MS));
        assert!(!verified_at(Some(0), VERIFY_MS));
        assert!(!verified_at(Some(VERIFY_MS + 1), VERIFY_MS));
        assert!(verified_at(Some(1), VERIFY_MS));
    }
}

#[cfg(test)]
mod needs_cluster {
    use super::*;

    /// Every row this test writes is under a fresh tenant id and the schema
    /// comes from the shared already-migrated keyspace, so it can run beside
    /// any other `needs_cluster` test. A requirement the default run cannot
    /// meet lives in the module name, never in `#[ignore]` — which would also
    /// mean the test never ran anywhere (check-no-ignored-tests.sh).
    #[tokio::test]
    async fn derived_directory_live() -> anyhow::Result<()> {
        let test = crate::test_cluster::TestClusterConfig::from_env_or_panic();
        let cfg = crate::config::FerrosaCqlConfig {
            tls_ca_path: None,
            tls_skip_hostname_verify: false,
            contact_points: vec![test.contact_point()],
            keyspace: crate::test_cluster::SHARED_MIGRATED_KEYSPACE.to_owned(),
            replication_factor: 1,
            consistency: "ONE".into(),
            username: "ferrosa_user".into(),
            password: "ferrosa_user".into(),
            admin_username: None,
            admin_password: None,
            auth_enabled: None,
        };
        let raw = connect_session(&cfg, &cfg.username, &cfg.password).await?;
        crate::migration::run_migrations(&raw, &cfg.keyspace).await?;
        let storage = CqlStorage::connect(&cfg).await?;
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let other = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let facts = [DerivedFact {
            src_id: Uuid::new_v4().to_string(),
            dst_id: Uuid::new_v4().to_string(),
            pred: "about".into(),
            confidence: 1.,
            rule_id: "test".into(),
            support_count: 1,
            provenance: vec![],
        }];
        let key = format!("consolidation:{}", Uuid::new_v4());
        storage.derived_cache_put(&ctx, &key, &facts).await?;
        storage.derived_cache_put(&other, &key, &facts).await?;
        // Exercise the page boundary and include non-session keys.
        for i in 0..130 {
            storage
                .derived_cache_put(&ctx, &format!("legacy-{i}"), &facts)
                .await?;
        }
        // Simulate partitions written before migration. The keyspace comes from
        // the connection, never a hardcoded `agent_memory`: this runs in the
        // shared migrated keyspace, and a stale name would delete nothing here
        // while silently wiping rows in whichever keyspace it did name.
        raw.query_unpaged(
            format!(
                "DELETE FROM {}.derived_keys_by_tenant WHERE tenant_id = ?",
                cfg.keyspace
            ),
            (ctx.tenant_id,),
        )
        .await?;
        assert_eq!(storage.refresh_derived(&ctx).await?, 131);
        assert!(storage.directory_verified(ctx.tenant_id).await?);
        assert!(!storage.directory_verified(other.tenant_id).await?);
        storage.derived_cache_put(&ctx, "lookup", &facts).await?;
        storage.derived_cache_put(&ctx, "lookup", &facts).await?;
        assert_eq!(storage.refresh_derived(&ctx).await?, 132);
        storage.derived_cache_clear(&ctx, &key).await?;
        assert_eq!(storage.refresh_derived(&ctx).await?, 131);
        assert_eq!(storage.derived_cache_count(&ctx).await?, 131);
        let cold = storage.derived_snapshot(&ctx);
        assert!(cold.refreshing && cold.count.is_none());
        let warm = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let snapshot = storage.derived_snapshot(&ctx);
                if !snapshot.refreshing {
                    break snapshot;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await?;
        assert_eq!(warm.count, Some(131));
        assert!(!warm.stale);
        Ok(())
    }
}

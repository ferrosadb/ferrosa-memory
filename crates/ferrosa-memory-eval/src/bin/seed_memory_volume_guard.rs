use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use ferrosa_memory_core::config::FerrosaCqlConfig;
use ferrosa_memory_core::cql_storage::connect_session_to_configured_nodes;
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(about = "Seed an isolated Ferrosa Memory guard baseline")]
struct Args {
    #[arg(long, default_value = "127.0.0.1:19542")]
    cql_contact_point: String,
    #[arg(long, default_value = "agent_memory_test")]
    keyspace: String,
    #[arg(long, default_value = "")]
    cql_username: String,
    #[arg(long, default_value = "")]
    cql_password: String,
    #[arg(long, default_value_t = 3)]
    entities: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let config = FerrosaCqlConfig {
        contact_points: vec![args.cql_contact_point.clone()],
        keyspace: args.keyspace.clone(),
        replication_factor: 1,
        consistency: "ONE".to_string(),
        username: args.cql_username.clone(),
        password: args.cql_password.clone(),
        admin_username: None,
        admin_password: None,
        auth_enabled: None,
        tls_ca_path: None,
        tls_skip_hostname_verify: false,
    };
    let session =
        connect_session_to_configured_nodes(&config, &args.cql_username, &args.cql_password)
            .await?;

    let ks = &args.keyspace;
    exec(&session, &format!("CREATE KEYSPACE IF NOT EXISTS {ks} WITH replication = {{'class': 'SimpleStrategy', 'replication_factor': 1}}"), ()).await?;
    exec(&session, &format!("CREATE TABLE IF NOT EXISTS {ks}.entity_store (tenant_id uuid, session_id uuid, entity_id uuid, entity_name text, entity_type text, context_snippet text, entity_embedding vector<float, 768>, confidence float, state text, created_at timestamp, PRIMARY KEY ((tenant_id, session_id), entity_id))"), ()).await?;
    exec(
        &session,
        &format!(
            "CREATE INDEX IF NOT EXISTS idx_entity_by_tenant ON {ks}.entity_store (tenant_id)"
        ),
        (),
    )
    .await?;
    exec(
        &session,
        &format!("CREATE INDEX IF NOT EXISTS idx_entity_by_id ON {ks}.entity_store (entity_id)"),
        (),
    )
    .await?;
    exec(&session, &format!("CREATE INDEX IF NOT EXISTS idx_entity_name_phonetic ON {ks}.entity_store (entity_name) USING 'phonetic' WITH OPTIONS = {{'algorithm': 'double_metaphone'}}"), ()).await?;
    exec(&session, &format!("CREATE INDEX IF NOT EXISTS idx_entity_embedding ON {ks}.entity_store (entity_embedding) USING 'vector' WITH OPTIONS = {{'method': 'hnsw', 'metric': 'cosine', 'dimensions': '768'}}"), ()).await?;
    exec(&session, &format!("CREATE INDEX IF NOT EXISTS idx_entity_name_fts ON {ks}.entity_store (entity_name) USING 'fulltext'"), ()).await?;
    exec(&session, &format!("CREATE INDEX IF NOT EXISTS idx_entity_context_snippet_fts ON {ks}.entity_store (context_snippet) USING 'fulltext'"), ()).await?;

    exec(&session, &format!("CREATE TABLE IF NOT EXISTS {ks}.co_occurs_with (entity_a uuid, entity_b uuid, tenant_id uuid, session_id uuid, weight float, created_at timestamp, PRIMARY KEY ((entity_a), entity_b))"), ()).await?;
    exec(
        &session,
        &format!(
            "CREATE INDEX IF NOT EXISTS idx_co_occurs_by_tenant ON {ks}.co_occurs_with (tenant_id)"
        ),
        (),
    )
    .await?;
    for table in [
        "mentioned_in",
        "folded_into",
        "supersedes",
        "typed_edges",
        "temporal_edges",
    ] {
        exec(
            &session,
            &format!(
                "CREATE TABLE IF NOT EXISTS {ks}.{table} (id uuid PRIMARY KEY, tenant_id uuid)"
            ),
            (),
        )
        .await?;
    }

    let tenant_id = Uuid::parse_str("9a5f8fbf-d842-4d30-8ea5-1aa931e618a8")?;
    let session_id = Uuid::nil();
    let mut ids = Vec::new();
    for i in 0..args.entities {
        let entity_id = Uuid::new_v4();
        ids.push(entity_id);
        exec(
            &session,
            &format!("INSERT INTO {ks}.entity_store (tenant_id, session_id, entity_id, entity_name, entity_type, context_snippet, confidence, state, created_at) VALUES (?, ?, ?, ?, 'canary', ?, 1.0, 'active', toTimestamp(now()))"),
            (
                tenant_id,
                session_id,
                entity_id,
                format!("memory_volume_guard_canary_{i}"),
                format!("isolated guard baseline canary {i}"),
            ),
        )
        .await?;
    }
    if ids.len() >= 2 {
        exec(
            &session,
            &format!(
                "INSERT INTO {ks}.co_occurs_with (entity_a, entity_b, tenant_id) VALUES (?, ?, ?)"
            ),
            (ids[0], ids[1], tenant_id),
        )
        .await?;
    }
    println!(
        "seeded keyspace={} entities={} edges={}",
        args.keyspace,
        args.entities,
        usize::from(ids.len() >= 2)
    );
    Ok(())
}

async fn exec<V>(
    session: &ferrosa_memory_core::cql_storage::CqlSession,
    statement: &str,
    values: V,
) -> anyhow::Result<()>
where
    V: scylla::serialize::row::SerializeRow + Send + Sync + 'static,
{
    #[allow(deprecated)]
    tokio::time::timeout(
        Duration::from_secs(30),
        session.query_unpaged(statement.to_string(), values),
    )
    .await
    .context("CQL statement timed out")??;
    Ok(())
}

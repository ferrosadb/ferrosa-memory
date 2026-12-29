//! Dream owns passage inference. Search only reads verified, revision-bound
//! internal rows in its existing session stream.
use super::*;
use crate::{
    dream_pipeline::{index_entity, index_id, write_index_entity},
    embedding::EmbeddingClient,
    entity_extraction::content_hash,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};

pub(crate) const KIND: &str = "dream_passage_v1";
pub(crate) fn id(session: Uuid, source: Uuid) -> Uuid {
    index_id(KIND, session, &source.to_string())
}

pub(crate) fn configured(client: Option<&EmbeddingClient>) -> Option<&EmbeddingClient> {
    client.filter(|c| c.turn_model().is_some())
}
pub(crate) fn version(model: &str) -> String {
    content_hash(&format!("{KIND}:{model}"))
}

/// The vector in `row`, or `None` when it is stale or was made for another
/// model or length. Such a turn has one vote less until Dream has rebuilt it.
pub(super) fn decode(
    row: &EntityEntry,
    model: &str,
    passage: &str,
    dim: usize,
) -> Option<Vec<f32>> {
    decode_kind(row, model, passage, dim, KIND)
}
pub(super) fn decode_kind(
    row: &EntityEntry,
    model: &str,
    passage: &str,
    dim: usize,
    kind: &str,
) -> Option<Vec<f32>> {
    if row.entity_type != kind
        || row.state.is_retrievable()
        || row.properties["model"] != version(model)
        || row.properties["revision"] != content_hash(passage)
    {
        return None;
    }
    let encoded = row.properties["vector"].as_str()?;
    if encoded.len() != dim.checked_mul(4)?.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    if bytes.len() != dim * 4 {
        return None;
    }
    let vector: Vec<_> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .copied()
        .map(f32::from_le_bytes)
        .collect();
    valid(&vector).then_some(vector)
}

pub(crate) async fn publish<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    client: &EmbeddingClient,
    entries: &[EntityEntry],
) -> anyhow::Result<usize> {
    let Some(_) = client.turn_model() else {
        return Ok(0);
    };
    let mut turns = vec![];
    for row in entries.iter().filter(|e| {
        e.tenant_id == ctx.tenant_id
            && e.session_id == session
            && e.state.is_retrievable()
            && matches!(e.scope, crate::types::EntityScope::Session)
            && e.context_snippet.len() <= 16384
    }) {
        let Some(msg) = parse_message_context(row) else {
            continue;
        };
        let (Some(speaker), Some(content), Some(key)) = (msg.speaker, msg.content, msg.id) else {
            continue;
        };
        if key.is_empty() || speaker.trim().is_empty() || content.trim().is_empty() {
            continue;
        }
        turns.push((
            id(session, row.entity_id),
            speaker::passage(&speaker, msg.timestamp.as_deref(), &content),
        ));
    }
    write_vectors(storage, ctx, session, client, KIND, &turns).await
}
pub(super) async fn write_vectors<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    client: &EmbeddingClient,
    kind: &str,
    turns: &[(Uuid, String)],
) -> anyhow::Result<usize> {
    let Some(model) = client.turn_model() else {
        return Ok(0);
    };
    let mut written = 0;
    for batch in turns.chunks(32) {
        let ids = batch.iter().map(|r| r.0).collect::<Vec<_>>();
        let previous: HashMap<_, _> = storage
            .entity_get_batch(ctx, session, &ids)
            .await?
            .into_iter()
            .map(|e| (e.entity_id, e))
            .collect();
        let missing = batch
            .iter()
            .filter(|(key, text)| {
                previous
                    .get(key)
                    .and_then(|r| decode_kind(r, &model, text, client.turn_dimensions(), kind))
                    .is_none()
            })
            .collect::<Vec<_>>();
        if missing.is_empty() {
            continue;
        }
        let texts = missing.iter().map(|r| r.1.clone()).collect::<Vec<_>>();
        let vectors = client.turn_vectors(&texts).await?;
        anyhow::ensure!(vectors.len() == texts.len(), "incomplete passage batch");
        for ((key, text), vector) in missing.into_iter().zip(vectors) {
            anyhow::ensure!(
                valid(&vector) && vector.len() == client.turn_dimensions(),
                "invalid passage vector"
            );
            let bytes = vector
                .into_iter()
                .flat_map(f32::to_le_bytes)
                .collect::<Vec<_>>();
            let row = index_entity(
                ctx,
                session,
                *key,
                kind,
                "passage vector".into(),
                json!({
                    "model":version(&model),"revision":content_hash(text),"vector":STANDARD.encode(bytes)
                }),
            );
            write_index_entity(storage, ctx, &row).await?;
            written += 1;
        }
    }
    Ok(written)
}

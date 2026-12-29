//! Module: Take a forgotten message out of the names extraction found in it.
//!
//! One row stands for a name in every message of a session that mentions it.
//! That row, and each `co_occurs` edge between two names, cites the one message
//! it was last written from.
//!
//! Correctness: Correct when, afterwards, no name and no edge between names
//! cites a message that is gone, a name that a message still mentions stays,
//! and a name that none mentions is deleted. A name somebody published, or
//! linked to something themselves, stays too: that is their data.
//!
//! The edges are read twice and only ids are kept: first the edges that cite
//! the message, then the mentions of the names those join.

use std::collections::{BTreeMap, BTreeSet};

use uuid::Uuid;

use crate::derived_copies::{Source, delete_row};
use crate::storage::Storage;
use crate::types::{EntityEntry, TenantContext, TypedEdge};

/// Edges read from storage at a time.
const PAGE: usize = 1_000;

/// Take `gone` out of `names`, the rows that cite one of them, and out of the
/// edges between names.
pub(crate) async fn clear(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    gone: &[Source],
    names: Vec<EntityEntry>,
) -> anyhow::Result<()> {
    let is_gone = |id: Uuid| gone.iter().any(|source| source.id == id);
    let mut cited = Vec::new();
    for_each_edge(storage, ctx, session_id, |edge| {
        let from_gone = cites(&edge).is_some_and(is_gone);
        if from_gone && !is_gone(edge.src_id) && !is_gone(edge.dst_id) {
            cited.push(edge);
        }
    })
    .await?;

    let mut wanted: BTreeSet<Uuid> = names.iter().map(|row| row.entity_id).collect();
    wanted.extend(cited.iter().flat_map(|edge| [edge.src_id, edge.dst_id]));
    let mut mentions = Mentions::default();
    for_each_edge(storage, ctx, session_id, |edge| {
        if !is_gone(edge.src_id) {
            mentions.add(&edge, &wanted);
        }
    })
    .await?;

    for edge in cited {
        let both = mentions.of_both(edge.src_id, edge.dst_id);
        let other = match edge.edge_type.as_str() {
            "co_occurs" => mentions.first_live(storage, ctx, session_id, both).await?,
            _ => None,
        };
        move_edge(storage, ctx, edge, other).await?;
    }
    for row in names {
        let all = mentions.of(row.entity_id);
        let other = mentions.first_live(storage, ctx, session_id, all).await?;
        let keep = row.state.is_retrievable()
            || row.properties["extraction_derived"] != true
            || mentions.linked.contains(&row.entity_id);
        move_name(storage, ctx, row, other, keep).await?;
    }
    Ok(())
}

/// Who mentions the names a forget touches.
#[derive(Default)]
struct Mentions {
    /// Name to the messages that mention it, each with its conversation id.
    by_name: BTreeMap<Uuid, BTreeMap<Uuid, Option<String>>>,
    /// Names that something other than Dream has linked.
    linked: BTreeSet<Uuid>,
    /// Whether a message is there, for those looked up.
    live: BTreeMap<Uuid, bool>,
}

/// A message that a name or an edge can cite instead of the forgotten one.
type Witness = (Uuid, Option<String>);

impl Mentions {
    fn add(&mut self, edge: &TypedEdge, wanted: &BTreeSet<Uuid>) {
        let data = metadata(edge);
        if edge.edge_type == "mentions" && wanted.contains(&edge.dst_id) {
            let message = data["source_message_id"].as_str().map(str::to_owned);
            let by = self.by_name.entry(edge.dst_id).or_default();
            by.insert(edge.src_id, message);
        }
        let by_dream = data["source_entity_id"].is_string() || data["method"].is_string();
        if !by_dream {
            let ends = [edge.src_id, edge.dst_id];
            self.linked
                .extend(ends.into_iter().filter(|id| wanted.contains(id)));
        }
    }

    fn of(&self, name: Uuid) -> Vec<Witness> {
        let by = self.by_name.get(&name).into_iter().flatten();
        by.map(|(id, message)| (*id, message.clone())).collect()
    }

    fn of_both(&self, left: Uuid, right: Uuid) -> Vec<Witness> {
        let right = self.by_name.get(&right);
        let mut both = self.of(left);
        both.retain(|(id, _)| right.is_some_and(|by| by.contains_key(id)));
        both
    }

    async fn first_live(
        &mut self,
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        session_id: Uuid,
        witnesses: Vec<Witness>,
    ) -> anyhow::Result<Option<Witness>> {
        for witness in witnesses {
            let live = match self.live.get(&witness.0) {
                Some(live) => *live,
                None => {
                    let row = storage.entity_get_by_id(ctx, session_id, witness.0).await?;
                    let live = row.is_some_and(|row| row.state.is_retrievable());
                    *self.live.entry(witness.0).or_insert(live)
                }
            };
            if live {
                return Ok(Some(witness));
            }
        }
        Ok(None)
    }
}

fn metadata(edge: &TypedEdge) -> serde_json::Value {
    let Some(text) = &edge.metadata else {
        return serde_json::Value::Null;
    };
    serde_json::from_str(text).unwrap_or_else(|error| {
        tracing::warn!(
            src = %edge.src_id, dst = %edge.dst_id, edge_type = %edge.edge_type, %error,
            "edge metadata does not decode; the edge is taken as not made by Dream"
        );
        serde_json::Value::Null
    })
}

/// The message an edge says it was made from.
fn cites(edge: &TypedEdge) -> Option<Uuid> {
    Uuid::parse_str(metadata(edge)["source_entity_id"].as_str()?).ok()
}

/// Make `data` cite `other`, or nothing.
fn cite(data: &mut serde_json::Value, other: Option<Witness>) {
    let Some(data) = data.as_object_mut() else {
        return;
    };
    data.remove("source_entity_id");
    data.remove("source_message_id");
    if let Some((id, message)) = other {
        data.insert("source_entity_id".into(), serde_json::json!(id));
        if let Some(message) = message {
            data.insert("source_message_id".into(), serde_json::json!(message));
        }
    }
}

async fn move_edge(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mut edge: TypedEdge,
    other: Option<Witness>,
) -> anyhow::Result<()> {
    if other.is_none() {
        storage
            .typed_edge_delete(
                ctx,
                edge.session_id,
                edge.src_id,
                &edge.edge_type,
                edge.dst_id,
            )
            .await?;
        return Ok(());
    }
    let mut data = metadata(&edge);
    cite(&mut data, other);
    edge.metadata = Some(data.to_string());
    storage.typed_edge_put(ctx, &edge).await
}

async fn move_name(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mut row: EntityEntry,
    other: Option<Witness>,
    keep: bool,
) -> anyhow::Result<()> {
    if other.is_none() && !keep {
        return delete_row(storage, ctx, row.session_id, row.entity_id).await;
    }
    row.context_snippet.clear();
    cite(&mut row.properties, other);
    storage.entity_put(ctx, &row).await?;
    // Storing a row does not store its state.
    storage
        .entity_update_state(ctx, row.session_id, row.entity_id, row.state)
        .await
}

async fn for_each_edge(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    mut visit: impl FnMut(TypedEdge),
) -> anyhow::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let producer = storage.typed_edge_stream_session(ctx.clone(), session_id, PAGE, tx);
    let consumer = async move {
        while let Some(page) = rx.recv().await {
            let page = page.map_err(|e| e.context(format!("edges of session {session_id}")))?;
            page.into_iter().for_each(&mut visit);
        }
        anyhow::Ok(())
    };
    tokio::join!(producer, consumer).1
}

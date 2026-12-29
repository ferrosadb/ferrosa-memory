//! Share overlapping requests. With `[search] keep_snapshot`, retain at most
//! one session per process for a bounded period, checked against its revision.
use super::*;
use crate::embedding::EmbeddingClient;

static SLOT: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

struct Cached {
    revision: Option<[u8; 32]>,
    retained: Option<(Arc<Snapshot>, tokio::sync::SemaphorePermit<'static>)>,
    key: (Uuid, Uuid, usize, String, Option<usize>),
    created: Instant,
    snapshot: std::sync::Weak<Snapshot>,
}

#[derive(Default)]
pub struct Cache(Arc<Mutex<Option<Cached>>>);

pub(super) struct Dialogue {
    pub session: String,
    pub text: String,
    pub stamp: String,
    pub sequence: Option<u64>,
}

pub(super) struct Feature {
    pub dialogue: Dialogue,
    pub position: usize,
    pub id: String,
    pub speaker: String,
    pub terms: HashSet<String>,
    pub vector: Option<Vec<f32>>,
    passage: String,
}

pub(crate) struct Snapshot {
    pub(super) windows: Vec<windows::Window>,
    pub(super) corpus: std::sync::OnceLock<bridge::Corpus>,
    pub(crate) rows: Arc<Vec<EntityEntry>>,
    positions: HashMap<Uuid, usize>,
    pub(super) features: Vec<Feature>,
}

impl Snapshot {
    pub(crate) fn turn(&self, id: Uuid) -> Option<&EntityEntry> {
        self.rows.get(self.feature(id)?.position)
    }

    /// The row after a nominated turn, for combined reranking.
    pub(crate) fn next_row(&self, id: Uuid) -> Option<&EntityEntry> {
        self.rows
            .get(self.feature(id)?.position + 1)
            .filter(|r| r.state.is_retrievable())
    }
    pub(super) fn feature(&self, id: Uuid) -> Option<&Feature> {
        // Parsing and duplicate removal preserve source row order.
        let position = self.positions.get(&id)?;
        let i = self
            .features
            .binary_search_by_key(position, |f| f.position)
            .ok()?;
        self.features.get(i)
    }

    pub(super) fn parse(mut rows: Vec<EntityEntry>) -> Self {
        // Stream order depends on physical partitions and per-install UUIDs.
        // Establish monitored file order before assigning positional ranks.
        if rows
            .iter()
            .any(|r| r.entity_type == "agent_event" && r.properties["offset"].is_u64())
        {
            rows.sort_by_key(|r| {
                (
                    r.properties["generation"].as_u64(),
                    r.properties["offset"].as_u64(),
                )
            });
        }
        let mut features = Vec::new();
        let mut counts = HashMap::new();
        for (position, row) in rows.iter().enumerate() {
            if !row.state.is_retrievable() {
                continue;
            }
            let Some(msg) = parse_message_context(row) else {
                continue;
            };
            let Some(id) = msg.id.filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(speaker) = msg.speaker.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            let Some(content) = msg.content.filter(|s| !s.trim().is_empty()) else {
                continue;
            };
            *counts.entry(id.clone()).or_insert(0usize) += 1;
            features.push(Feature {
                position,
                id,
                terms: content_terms(&format!("{speaker} {content}")),
                passage: speaker::passage(&speaker, msg.timestamp.as_deref(), &content),
                dialogue: Dialogue {
                    session: msg.session_id.unwrap_or_default(),
                    text: content,
                    stamp: msg
                        .timestamp
                        .or_else(|| message_timestamp(row))
                        .unwrap_or_default(),
                    sequence: row.properties.get("turn_index").and_then(Value::as_u64),
                },
                speaker,
                vector: None,
            });
        }
        features.retain(|f| counts[&f.id] == 1);
        Self {
            windows: Vec::new(),
            corpus: Default::default(),
            positions: rows
                .iter()
                .enumerate()
                .map(|(i, row)| (row.entity_id, i))
                .collect(),
            rows: Arc::new(rows),
            features,
        }
    }

    /// Give each turn the vectors Dream stored for it, and release the text
    /// they were checked against. `model` is the query's model and dimensions.
    fn attach(
        &mut self,
        session: Uuid,
        vectors: &HashMap<Uuid, EntityEntry>,
        model: Option<(&str, usize)>,
    ) {
        if let Some((model, dim)) = model.filter(|_| windows::enabled()) {
            self.windows = windows::load(self, vectors, model, dim);
        }
        for feature in &mut self.features {
            if let Some((model, dim)) = model {
                let source = self.rows[feature.position].entity_id;
                feature.vector = vectors
                    .get(&passages::id(session, source))
                    .and_then(|row| passages::decode(row, model, &feature.passage, dim));
            }
            feature.passage = String::new();
        }
    }

    pub(crate) fn lookup(&self, ids: &[Uuid]) -> Vec<EntityEntry> {
        ids.iter()
            .filter_map(|id| self.positions.get(id).map(|i| self.rows[*i].clone()))
            .collect()
    }

    pub(crate) async fn ranked<S: Storage + ?Sized>(
        &self,
        lookup: crate::entity_multihop::Lookup<'_, S>,
        vector: &[f32],
        pool: &[SearchResult],
        limit: usize,
    ) -> Option<(Vec<SearchResult>, Value)> {
        let crate::entity_multihop::Lookup {
            storage,
            ctx,
            session_id: session,
            query,
        } = lookup;
        let votes = initial_votes(self, pool, query, vector, limit)?;
        let (mut hits, report) = finish(self, votes, query, limit)?;
        let returned: HashSet<_> = hits.iter().map(|h| h.id).collect();

        // Only the shortlist is reread. A stale snapshot must never return
        // modified, deleted or forgotten dialogue from its previous revision.
        let mut witnesses = returned;
        for w in &self.windows {
            let ids = || {
                w.members
                    .iter()
                    .map(|&i| self.rows[self.features[i].position].entity_id)
            };
            if ids().any(|id| witnesses.contains(&id)) {
                witnesses.extend(ids());
            }
        }
        let ids = witnesses.into_iter().collect::<Vec<_>>();
        let live = match storage.entity_get_batch(ctx, session, &ids).await {
            Ok(live) => live,
            Err(error) => {
                tracing::warn!(%error, "turn search cannot check its evidence; using ordinary search");
                return None;
            }
        };
        if !ids.iter().all(|id| {
            self.positions.get(id).is_some_and(|&n| {
                live.iter().any(|r| {
                    r.entity_id == *id
                        && r.tenant_id == ctx.tenant_id
                        && r.session_id == session
                        && r.state.is_retrievable()
                        && matches!(r.scope, crate::types::EntityScope::Session)
                        && r.context_snippet == self.rows[n].context_snippet
                })
            })
        }) {
            return None;
        }
        events::enrich(storage, ctx, session, query, &mut hits).await;
        reader::assemble(query, self, &mut hits);
        Some((hits, report))
    }
}

impl Cache {
    /// The turns of `session`, and whether they had to be read.
    ///
    /// `passages` is the embedding client and the length of the query vector.
    /// A missing or stale passage vector is one vote less, so search works
    /// while Dream rebuilds them.
    pub(crate) async fn prepare<S: Storage + ?Sized>(
        &self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
        max_scan: usize,
        passages: Option<(&EmbeddingClient, usize)>,
    ) -> Option<(Arc<Snapshot>, bool)> {
        let named = passages.and_then(|(client, dim)| Some((client.turn_model()?, dim)));
        let (model, dimensions) = named.map_or_else(
            || (String::new(), None),
            |(model, dimensions)| (model, Some(dimensions)),
        );
        let key = (ctx.tenant_id, session, max_scan, model, dimensions);
        let mut guard = self.0.lock().await;
        let retain = crate::settings::current().search.keep_snapshot;
        let revision = if retain {
            revision_of(storage, ctx, session).await
        } else {
            None
        };
        if let Some(cached) = guard.as_ref()
            && cached.key == key
            && cached.revision == revision
            && (!retain || revision.is_some())
            && cached.created.elapsed() < CACHE_TTL
            && let Some(snapshot) = cached.snapshot.upgrade()
        {
            return Some((snapshot, false));
        }
        *guard = None;
        let (rows, vectors) = scan(storage, ctx, session, max_scan, dimensions.is_some()).await?;
        let mut snapshot = Snapshot::parse(rows);
        if snapshot.features.is_empty() {
            return None;
        }
        snapshot.attach(
            session,
            &vectors,
            dimensions.map(|dim| (key.3.as_str(), dim)),
        );
        drop(vectors);
        let snapshot = Arc::new(snapshot);
        let retained = if revision.is_some() && revision_of(storage, ctx, session).await == revision
        {
            SLOT.try_acquire()
                .ok()
                .map(|permit| (Arc::clone(&snapshot), permit))
        } else {
            None
        };
        tracing::debug!(
            checked = revision.is_some(),
            retained = retained.is_some(),
            "turn snapshot refresh"
        );
        if retained.is_some() {
            self.expire(&snapshot);
        }
        *guard = Some(Cached {
            revision,
            retained,
            key,
            created: Instant::now(),
            snapshot: Arc::downgrade(&snapshot),
        });
        Some((snapshot, true))
    }

    /// Release a kept snapshot after [`CACHE_TTL`], also when nobody searches.
    fn expire(&self, snapshot: &Arc<Snapshot>) {
        let cache = Arc::downgrade(&self.0);
        let target = Arc::downgrade(snapshot);
        tokio::spawn(async move {
            let expires = tokio::time::Instant::now() + CACHE_TTL;
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(cache) = cache.upgrade() else { break };
                let mut guard = cache.lock().await;
                let Some(entry) = guard.as_mut() else { break };
                if !entry.snapshot.ptr_eq(&target) {
                    break;
                }
                if tokio::time::Instant::now() >= expires {
                    entry.retained = None;
                    break;
                }
            }
        });
    }

    pub(crate) async fn invalidate(&self, snapshot: &Arc<Snapshot>) {
        let mut guard = self.0.lock().await;
        if guard
            .as_ref()
            .is_some_and(|c| c.snapshot.ptr_eq(&Arc::downgrade(snapshot)))
        {
            *guard = None;
        }
    }
}

/// The revision a retained snapshot is checked against. `None` keeps nothing.
async fn revision_of<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
) -> Option<[u8; 32]> {
    match storage.turn_revision(ctx, session).await {
        Ok(revision) => revision,
        Err(error) => {
            tracing::warn!(%error, "turn revision unavailable; the snapshot is not kept");
            None
        }
    }
}

//! Giving stored passages their vectors.
//!
//! Vectors come after the text and may take hours for a large folder, so this
//! runs in small steps, one request to the embedding server at a time, and can
//! stop after any passage. A passage records the recipe of its vector
//! ([`crate::embedding::EmbeddingRecipe`]); changing the model makes every
//! file wait for vectors again.

use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use uuid::Uuid;

use super::Partitions;
use super::folder::context;
use super::ledger::{FileRow, FileState, Ledger, PassageMeta, part_id, passage_meta};
use super::suppress;
use crate::embedding::{EmbeddingClient, EmbeddingError, EmbeddingRecipe, EmbeddingTask};
use crate::storage::Storage;
use crate::types::TenantContext;

const RETRY_MIN: Duration = Duration::from_secs(15);
const RETRY_MAX: Duration = Duration::from_secs(5 * 60);

/// The embedding server and the name of what it makes. Clones share one place
/// in its queue, so that folders never keep a search waiting for more than one
/// passage.
#[derive(Clone)]
pub struct Embedder {
    client: Arc<EmbeddingClient>,
    recipe: String,
    turn: Arc<Semaphore>,
}

impl Embedder {
    #[must_use]
    pub fn new(client: Arc<EmbeddingClient>, recipe: &EmbeddingRecipe) -> Self {
        // A short name: it is stored with every passage.
        let digest = hex::encode(Sha256::digest(recipe.as_str().as_bytes()));
        Self {
            client,
            recipe: digest[..16].to_owned(),
            turn: Arc::new(Semaphore::new(1)),
        }
    }
}

#[cfg(test)]
impl Embedder {
    /// One that needs no server.
    pub(super) fn synthetic() -> Self {
        let config = crate::config::EmbeddingConfig {
            provider: "synthetic".into(),
            ..Default::default()
        };
        let client = Arc::new(EmbeddingClient::new(&config));
        Self::new(client, &EmbeddingRecipe::from_config(&config))
    }
}

/// How far [`Vectors::store`] got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vectored {
    All,
    /// It was asked to stop, or the embedding server does not answer.
    Some,
}

/// Stores vectors for the files of one folder.
pub struct Vectors<S> {
    storage: Arc<S>,
    ctx: TenantContext,
    partitions: Partitions,
    embedder: Embedder,
    /// Set while the embedding server does not answer.
    outage: Option<Outage>,
}

struct Outage {
    problem: String,
    wait: Duration,
    retry_at: Instant,
}

impl<S: Storage> Vectors<S> {
    #[must_use]
    pub fn new(storage: Arc<S>, tenant: Uuid, folder: Uuid, embedder: Embedder) -> Self {
        Self {
            storage,
            ctx: context(tenant),
            partitions: Partitions::of(tenant, folder),
            embedder,
            outage: None,
        }
    }

    /// Whether every passage of `row` has the vector it should have.
    #[must_use]
    pub fn are_in(&self, row: &FileRow) -> bool {
        row.vectors.as_ref() == Some(&self.embedder.recipe)
            || (row.sealed.is_none() && row.passages.is_empty())
    }

    /// Whether to go on now.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.retry_at().is_none_or(|at| at <= Instant::now())
    }

    #[must_use]
    pub fn retry_at(&self) -> Option<Instant> {
        self.outage.as_ref().map(|outage| outage.retry_at)
    }

    #[must_use]
    pub fn problem(&self) -> Option<String> {
        self.outage.as_ref().map(|outage| outage.problem.clone())
    }

    fn ledger(&self) -> Ledger<'_, S> {
        Ledger {
            storage: &self.storage,
            ctx: &self.ctx,
            files: self.partitions.files,
        }
    }

    /// Store the missing vectors of the file `id` for as long as `go_on`.
    ///
    /// # Errors
    ///
    /// The database failed. A failing embedding server is not an error: see
    /// [`Self::problem`].
    pub async fn store(&mut self, id: Uuid, go_on: impl Fn() -> bool) -> anyhow::Result<Vectored> {
        let embedder = self.embedder.clone();
        let Some(mut file) = self.ledger().get(id).await? else {
            return Ok(Vectored::All);
        };
        for row in text_rows(&file, &embedder.recipe) {
            if self.store_row(&embedder, row, &go_on).await? == Vectored::Some {
                return Ok(Vectored::Some);
            }
        }
        if let Some(sealed) = &mut file.sealed {
            sealed.vectored = Some((sealed.parts, embedder.recipe.clone()));
        }
        file.vectors = Some(embedder.recipe);
        self.ledger().put(&file).await?;
        Ok(Vectored::All)
    }

    async fn store_row(
        &mut self,
        embedder: &Embedder,
        id: Uuid,
        go_on: &impl Fn() -> bool,
    ) -> anyhow::Result<Vectored> {
        let Some(mut row) = self.ledger().get(id).await? else {
            return Ok(Vectored::All);
        };
        if self.are_in(&row) {
            return Ok(Vectored::All);
        }
        for passage in &row.passages {
            if !self.store_passage(embedder, passage.0).await? || !go_on() {
                return Ok(Vectored::Some);
            }
        }
        row.vectors = Some(embedder.recipe.clone());
        self.ledger().put(&row).await?;
        Ok(Vectored::All)
    }

    /// Returns `false` when the embedding server does not answer.
    async fn store_passage(&mut self, embedder: &Embedder, id: Uuid) -> anyhow::Result<bool> {
        let partition = self.partitions.passages;
        let stored = self
            .storage
            .document_chunk_get(&self.ctx, partition, id)
            .await?;
        let Some(mut row) = stored else {
            // Forgotten since the file was read.
            return Ok(true);
        };
        let meta = passage_meta(&row).ok_or_else(|| anyhow::anyhow!("{id} is not a passage"))?;
        if meta.recipe.as_ref() == Some(&embedder.recipe) {
            return Ok(true);
        }
        let turn = embedder.turn.acquire().await?;
        let vector = embedder
            .client
            .embed(&row.bm25_text, EmbeddingTask::Document)
            .await;
        drop(turn);
        row.chunk_embedding = match vector {
            Ok(vector) => Some(vector),
            Err(error) => match outage(embedder, error, id).await {
                Some(problem) => {
                    self.note_outage(problem);
                    return Ok(false);
                }
                None => None,
            },
        };
        self.note_answer();
        row.metadata = serde_json::to_value(PassageMeta {
            recipe: Some(embedder.recipe.clone()),
            ..meta
        })?;
        self.storage.folder_row_put(&self.ctx, &row, true).await?;
        // A forget that ran since the read above deleted the row this write
        // has brought back.
        if suppress::is_forgotten(&*self.storage, &self.ctx, &self.partitions, id).await? {
            self.storage
                .folder_row_delete(&self.ctx, partition, id, true)
                .await?;
        }
        Ok(true)
    }
    fn note_outage(&mut self, problem: String) {
        let wait = match &self.outage {
            Some(outage) => (outage.wait * 2).min(RETRY_MAX),
            None => {
                tracing::warn!(%problem, "no vectors for monitored folders: the embedding server \
                    does not answer. Their text is found by its words; trying again until it \
                    answers (logged once)");
                RETRY_MIN
            }
        };
        self.outage = Some(Outage {
            problem,
            wait,
            retry_at: Instant::now() + wait,
        });
    }

    fn note_answer(&mut self) {
        if self.outage.take().is_some() {
            tracing::info!("the embedding server answers again; storing vectors");
        }
    }
}

/// What is wrong with the embedding server, or `None` when it only refuses
/// this one passage.
async fn outage(embedder: &Embedder, error: EmbeddingError, passage: Uuid) -> Option<String> {
    if !matches!(error, EmbeddingError::RequestFailed(_)) {
        return Some(error.to_string());
    }
    if let Err(down) = embedder.client.health_check().await {
        return Some(down.to_string());
    }
    tracing::warn!(%passage, %error,
        "the embedding server refused a passage; it is found by its words only");
    None
}

/// The rows that hold passages of `file` without vectors of `recipe`: the file
/// itself, or parts of a log.
fn text_rows(file: &FileRow, recipe: &str) -> Vec<Uuid> {
    match &file.sealed {
        _ if file.state != FileState::Stored => Vec::new(),
        None => vec![file.id],
        Some(sealed) => {
            let done = sealed.vectored.as_ref().filter(|(_, made)| made == recipe);
            (done.map_or(0, |(parts, _)| *parts)..=sealed.parts)
                .map(|number| part_id(file.id, number))
                .collect()
        }
    }
}

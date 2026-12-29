//! Runs the folder monitor ([`ferrosa_memory_core::folder_monitor`]) for the
//! life of the server.
//!
//! It starts when the database is ready. A server that ends in an orderly way
//! stops it first, so that the next one finds no half-done import to look for;
//! one that is killed leaves nothing worse than that search.

use std::sync::Arc;
use std::time::Duration;

use ferrosa_memory_core::config::{Config, resolve_config_path};
use ferrosa_memory_core::embedding::{EmbeddingClient, EmbeddingRecipe};
use ferrosa_memory_core::folder_monitor::grants::GrantStore;
use ferrosa_memory_core::folder_monitor::vectors::Embedder;
use ferrosa_memory_core::folder_monitor::worker::{Worker, run};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::ReconnectingStorage;

/// How long an ending server waits for the writes under way.
const STOP: Duration = Duration::from_secs(5);

/// The running monitor.
pub struct FolderMonitoring {
    stop: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

/// Start monitoring for the tenants the server serves, unless the config turns
/// it off or there is no config file for grants to be beside.
pub fn start(
    config: &Config,
    storage: Arc<ReconnectingStorage>,
    tenants: Box<dyn Fn() -> Vec<Uuid> + Send + Sync>,
) -> Option<FolderMonitoring> {
    if !config.monitor.enabled {
        tracing::info!("[monitor] enabled = false: this server reads no folders");
        return None;
    }
    let config_path = resolve_config_path()?;
    let client = Arc::new(EmbeddingClient::new(&config.embeddings));
    let recipe = EmbeddingRecipe::from_config(&config.embeddings);
    let mut ready = storage.ready.subscribe();
    let worker = Worker {
        storage,
        grants: GrantStore::beside(&config_path),
        tenants,
        embedder: Embedder::new(client, &recipe),
    };
    let (stop, mut stopping) = watch::channel(false);
    let handle = tokio::spawn(async move {
        tokio::select! {
            ready = ready.wait_for(|ready| *ready) => {
                if ready.is_err() {
                    return;
                }
            }
            _ = stopping.wait_for(|stop| *stop) => return,
        }
        run(worker, stopping).await;
    });
    Some(FolderMonitoring { stop, handle })
}

impl FolderMonitoring {
    /// Finish what is being written and stop.
    pub async fn stop(self) {
        self.stop.send_replace(true);
        if tokio::time::timeout(STOP, self.handle).await.is_err() {
            tracing::warn!("the folder monitor did not stop in time; its next start checks more");
        }
    }
}

//! The process that keeps the granted folders in memory.
//!
//! Every server started with one configuration runs [`run`], and several often
//! do: one for the web port and one per connected client. An operating system
//! lock on a file beside the grants lets exactly one of them do the work. The
//! system releases it when that process ends, however it ends, and the next
//! one takes over at that moment.
//!
//! The worker compares what is granted with what runs whenever the grants
//! change. A folder is started, paused or removed in this one place.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use notify::Watcher as _;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::folder::{self, Event, FolderTask, Reporter};
use super::grants::{Grant, GrantStore, Wanted};
use super::vectors::{Embedder, Vectors};
use crate::storage::Storage;

/// How often the grants are looked at without being told of a change.
const LOOK: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_secs(10);

/// What the worker needs from the server it runs in.
pub struct Worker<S> {
    pub storage: Arc<S>,
    pub grants: GrantStore,
    /// The tenants this server answers for now. It reads folders of no other.
    pub tenants: Box<dyn Fn() -> Vec<Uuid> + Send + Sync>,
    pub embedder: Embedder,
}

/// Keep the granted folders in memory until `stop` says so. Returns at once
/// when this server cannot have grants.
pub async fn run<S: Storage + Send + Sync + 'static>(
    worker: Worker<S>,
    mut stop: watch::Receiver<bool>,
) {
    if let Err(error) = worker.grants.prepare() {
        tracing::warn!(error = %format!("{error:#}"),
            "folders are not monitored: the directory for their grants is not usable");
        return;
    }
    let lock_path = worker.grants.lock_path();
    let lock = tokio::select! {
        lock = take_lock(&lock_path) => lock,
        () = stopped(&mut stop) => return,
    };
    let _lock = match lock {
        Ok(lock) => lock,
        Err(error) => {
            tracing::error!(%error, "folders are not monitored: their lock cannot be taken");
            return;
        }
    };
    let mut running = Running {
        worker,
        tasks: HashMap::new(),
        problems: BTreeSet::new(),
    };
    let (changed, mut changes) = watch::channel(());
    let _watcher = watch_grants(running.worker.grants.dir(), changed);
    loop {
        // Cancelled by `stop` at any point: each step can be repeated.
        let next = tokio::select! {
            next = running.look() => next,
            () = stopped(&mut stop) => break,
        };
        tokio::select! {
            Ok(()) = changes.changed() => {}
            () = tokio::time::sleep(next) => {}
            () = stopped(&mut stop) => break,
        }
    }
    running.stop_all().await;
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stop| *stop).await.is_err() {
        tracing::debug!("the server that monitors folders is gone");
    }
}

/// Wait until this process holds the lock at `path`. The lock ends with the
/// returned file.
async fn take_lock(path: &Path) -> std::io::Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(std::fs::TryLockError::Error(e)) => return Err(e),
    }
    tracing::info!("another memory server monitors the folders; this one takes over when it ends");
    let (tx, rx) = oneshot::channel();
    // Not a task: waiting has no end of its own, and must not keep the runtime
    // from shutting down.
    std::thread::Builder::new()
        .name("folder-lock".into())
        .spawn(move || {
            if tx.send(file.lock().map(|()| file)).is_err() {
                tracing::debug!("the folder lock came after the server stopped");
            }
        })?;
    rx.await.map_err(std::io::Error::other)?
}

/// Tell `changed` when a file in `dir` is written. Without it the grants are
/// looked at every [`LOOK`].
fn watch_grants(dir: &Path, changed: watch::Sender<()>) -> Option<notify::RecommendedWatcher> {
    let watching = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok_and(|event| event.kind.is_access()) {
            return;
        }
        // Fails only after the worker ended.
        changed.send_replace(());
    })
    .and_then(|mut watcher| {
        watcher.watch(dir, notify::RecursiveMode::NonRecursive)?;
        Ok(watcher)
    });
    match watching {
        Ok(watcher) => Some(watcher),
        Err(error) => {
            tracing::warn!(%error, "changes to monitored folders are noticed within a minute, \
                not at once: the system does not report them");
            None
        }
    }
}

struct Task {
    grant: Grant,
    stop: watch::Sender<bool>,
    report: Reporter,
    handle: JoinHandle<()>,
    /// The last request to look again that was passed on.
    asked: Option<String>,
}

struct Running<S> {
    worker: Worker<S>,
    tasks: HashMap<Uuid, Task>,
    /// What was logged and still holds.
    problems: BTreeSet<String>,
}

impl<S: Storage + Send + Sync + 'static> Running<S> {
    /// Bring what runs in line with the grants. Returns when to look again.
    async fn look(&mut self) -> Duration {
        let mut problems = BTreeSet::new();
        let mut next = LOOK;
        let tenants = (self.worker.tenants)();
        match self.worker.grants.list() {
            Ok((grants, unusable)) => {
                problems.extend(unusable);
                self.stop_ungranted(&grants).await;
                for grant in grants {
                    if !tenants.contains(&grant.tenant) {
                        problems.insert(format!(
                            "folder {:?} belongs to tenant {}, which this server does not serve",
                            grant.label, grant.tenant
                        ));
                        continue;
                    }
                    if let Err(error) = self.apply(&grant).await {
                        problems.insert(format!("folder {:?}: {error:#}", grant.label));
                        next = RETRY;
                    }
                }
            }
            Err(error) => {
                problems.insert(format!("{error:#}"));
            }
        }
        for problem in problems.difference(&self.problems) {
            tracing::warn!(%problem, "a monitored folder has a problem (logged once)");
        }
        for problem in self.problems.difference(&problems) {
            tracing::info!(%problem, "a problem with a monitored folder is over");
        }
        self.problems = problems;
        next
    }

    async fn stop_ungranted(&mut self, grants: &[Grant]) {
        let gone: Vec<Uuid> = self
            .tasks
            .keys()
            .filter(|id| !grants.iter().any(|grant| grant.id == **id))
            .copied()
            .collect();
        for id in gone {
            self.stop(id).await;
            tracing::info!(folder = %id, "a folder's grant is gone; it is not read any more");
        }
    }

    async fn apply(&mut self, grant: &Grant) -> anyhow::Result<()> {
        let storage = &self.worker.storage;
        match grant.wanted {
            Wanted::Active => self.keep(grant).await,
            Wanted::Paused => {
                self.stop(grant.id).await;
                folder::mark_paused(&*self.worker.storage, grant).await
            }
            Wanted::Removed => {
                let storage = storage.clone();
                self.stop(grant.id).await;
                folder::remove_stored(&storage, grant.tenant, grant.id).await?;
                self.worker.grants.delete(grant.id)?;
                tracing::info!(folder = %grant.label, "a monitored folder was removed from memory");
                Ok(())
            }
        }
    }

    /// Have a task running for `grant`, as it is now.
    async fn keep(&mut self, grant: &Grant) -> anyhow::Result<()> {
        let asked = self.worker.grants.check_request(grant.id)?;
        if let Some(task) = self.tasks.get_mut(&grant.id)
            && task.grant == *grant
            && !task.handle.is_finished()
        {
            if task.asked != asked {
                task.asked = asked;
                task.report.send(Event::Look);
            }
            return Ok(());
        }
        self.stop(grant.id).await;
        let vectors = Vectors::new(
            self.worker.storage.clone(),
            grant.tenant,
            grant.id,
            self.worker.embedder.clone(),
        );
        let (stop, stopping) = watch::channel(false);
        let (report, inbox) = folder::channel(stopping);
        let storage = self.worker.storage.clone();
        let task = FolderTask::new(storage, grant.clone(), vectors, report.clone())?;
        tracing::info!(folder = %grant.label, "monitoring a folder");
        let task = Task {
            grant: grant.clone(),
            stop,
            report,
            handle: tokio::spawn(task.run(inbox)),
            asked,
        };
        self.tasks.insert(grant.id, task);
        Ok(())
    }

    /// Stop the folder's task and wait for the writes it has under way.
    async fn stop(&mut self, id: Uuid) {
        let Some(task) = self.tasks.get_mut(&id) else {
            return;
        };
        task.stop.send_replace(true);
        // The task stays in the map until it ended, so that cancelling this
        // wait does not lose track of it.
        if let Err(error) = (&mut task.handle).await {
            tracing::error!(folder = %task.grant.label, %error, "a folder's task failed");
        }
        self.tasks.remove(&id);
    }

    async fn stop_all(&mut self) {
        for task in self.tasks.values() {
            task.stop.send_replace(true);
        }
        let ids: Vec<Uuid> = self.tasks.keys().copied().collect();
        for id in ids {
            self.stop(id).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::super::ledger;
    use super::*;
    use crate::storage::mock::MockStorage;

    const TENANT: Uuid = Uuid::from_u128(7);

    #[tokio::test]
    async fn the_lock_is_taken_over_when_its_holder_ends() {
        let dir = tempfile::tempdir().unwrap();
        let grants = GrantStore::beside(&dir.path().join("memory.toml"));
        grants.prepare().unwrap();
        assert!(!grants.has_reader());
        let path = grants.lock_path();
        let first = take_lock(&path).await.unwrap();
        assert!(grants.has_reader());
        let mut second = Box::pin(take_lock(&path));
        assert!((&mut second).now_or_never().is_none());
        drop(first);
        let second = second.await.unwrap();
        assert!(grants.has_reader());
        drop(second);
        assert!(!grants.has_reader());
    }

    #[tokio::test]
    async fn folders_are_started_paused_and_removed_as_granted() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().canonicalize().unwrap().join("notes");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("a.md"), "alpha").unwrap();
        let grants = GrantStore::beside(&dir.path().join("memory.toml"));
        let storage = Arc::new(MockStorage::new());
        let mut grant = Grant {
            id: Uuid::from_u128(1),
            tenant: TENANT,
            path: Some(folder),
            label: "notes".into(),
            files: Vec::new(),
            wanted: Wanted::Active,
        };
        let mut running = Running {
            worker: Worker {
                storage: storage.clone(),
                grants: grants.clone(),
                tenants: Box::new(|| vec![TENANT]),
                embedder: Embedder::synthetic(),
            },
            tasks: HashMap::new(),
            problems: BTreeSet::new(),
        };
        let foreign = Grant {
            id: Uuid::from_u128(2),
            tenant: Uuid::from_u128(8),
            ..grant.clone()
        };
        grants.save(&foreign).unwrap();
        grants.save(&grant).unwrap();
        assert_eq!(running.look().await, LOOK);
        assert_eq!(running.tasks.keys().collect::<Vec<_>>(), [&grant.id]);
        assert_eq!(running.problems.len(), 1, "{:?}", running.problems);

        // The same grant leaves the task alone; a request is passed on once.
        grants.request_check(grant.id).unwrap();
        running.look().await;
        assert!(running.tasks[&grant.id].asked.is_some());
        assert!(!running.tasks[&grant.id].handle.is_finished());

        grant.wanted = Wanted::Paused;
        grants.save(&grant).unwrap();
        running.look().await;
        assert!(running.tasks.is_empty());
        let ctx = folder::context(TENANT);
        if let Some(row) = ledger::get_folder(&*storage, &ctx, grant.id).await.unwrap() {
            assert_eq!(row.state, ledger::FolderState::Paused);
        }

        grant.wanted = Wanted::Removed;
        grants.save(&grant).unwrap();
        running.look().await;
        assert_eq!(storage.document_chunks.lock().await.len(), 0);
        assert_eq!(grants.list().unwrap().0, [foreign]);
    }
}

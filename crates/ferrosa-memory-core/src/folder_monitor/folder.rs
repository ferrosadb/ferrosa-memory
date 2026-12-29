//! The task that keeps one folder in memory.
//!
//! A *check* lists the folder, or the parts of it that changed, and brings
//! every file that differs from its row up to date. The task checks everything
//! when it starts, when it lost track of changes, and once an hour in case the
//! system did not report one; otherwise it checks what the system reports.
//! Between checks it stores vectors, one file at a time, so new text is found
//! by its words at once and by its meaning a little later.
//!
//! Correctness: passages are deleted only for a file that a listing which
//! could have seen it did not find. A folder that cannot be read, or that is
//! not the folder it was (an unmounted disk leaves an empty one), deletes
//! nothing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use arc_swap::ArcSwap;
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use jiff::Timestamp;
use notify::Watcher as _;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use uuid::Uuid;

use super::Partitions;
use super::grants::Grant;
use super::import::{Imported, Importer, Wanted};
use super::ledger::{self, FileRow, FileState, FolderRow, FolderState};
use super::select::{Kind, Selection, Skip};
use super::suppress::{self, Forgotten};
use super::text::READER_VERSION;
use super::vectors::{Vectored, Vectors};
use super::walk::{Found, Root, Signature, Walk};
use crate::storage::Storage;
use crate::types::TenantContext;

const FILES_AT_ONCE: usize = 8;
/// Changes are gathered for this long, so that a file written many times a
/// second costs one read each time. It is a limit on work, not on correctness.
const GATHER: Duration = Duration::from_secs(2);
const FULL_CHECK: Duration = Duration::from_secs(60 * 60);
/// Between checks when the system reports no changes for this folder.
const POLL: Duration = Duration::from_secs(5 * 60);
/// Between looks at a folder that cannot be opened. No portable event says
/// that a disk is back.
const UNAVAILABLE_LOOK: Duration = Duration::from_secs(30);
const RETRY_MIN: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(5 * 60);
/// Files between two updates of the counts others see.
const PROGRESS_FILES: usize = 100;
/// More changed places than this are checked as one: everything.
const MAX_PLACES: usize = 512;
const EXAMPLES: usize = 12;
/// Known files looked for before a folder with another inode is trusted.
const FAMILIAR_FILES: usize = 100;

/// What the task is told.
#[derive(Debug)]
pub enum Event {
    /// Something changed at this path in the folder.
    Changed(String),
    /// Look at everything, also at what was forgotten.
    Look,
}

/// What the task keeps in mind about a file.
#[derive(Debug, Clone)]
struct Known {
    id: Uuid,
    signature: Signature,
    kind: Kind,
    passages: u64,
    redacted: u32,
    stored: bool,
    /// The row is from an older reader or an unfinished write.
    read_again: bool,
    /// The last check that saw the file.
    seen: u32,
}

/// Keeps one folder in memory until told to stop.
pub struct FolderTask<S> {
    storage: Arc<S>,
    ctx: TenantContext,
    grant: Grant,
    path: PathBuf,
    selection: Arc<Selection>,
    partitions: Partitions,
    importer: Importer<S>,
    vectors: Vectors<S>,
    row: FolderRow,
    files: BTreeMap<String, Known>,
    by_inode: HashMap<u64, String>,
    /// Files that need vectors.
    waiting: BTreeSet<String>,
    check: u32,
    watching: Option<Watching>,
    report: Reporter,
    failing: bool,
}

/// Where the system's change reports go.
#[derive(Debug, Clone)]
pub struct Reporter {
    events: mpsc::Sender<Event>,
    /// Reports were dropped, so everything has to be checked.
    lost: Arc<AtomicBool>,
    /// Skipped folders. A build may change thousands of files in one, so
    /// changes in them are dropped before they reach the task.
    excluded: Arc<ArcSwap<BTreeSet<String>>>,
}

/// The receiving side of a [`Reporter`].
#[derive(Debug)]
pub struct Inbox {
    events: mpsc::Receiver<Event>,
    lost: Arc<AtomicBool>,
    stop: watch::Receiver<bool>,
}

/// A way to tell a folder's task something. Room for a burst of changes; one
/// that does not fit turns into a check of everything.
#[must_use]
pub fn channel(stop: watch::Receiver<bool>) -> (Reporter, Inbox) {
    let (tx, rx) = mpsc::channel(1024);
    let lost = Arc::new(AtomicBool::new(false));
    let reporter = Reporter {
        events: tx,
        lost: lost.clone(),
        excluded: Arc::default(),
    };
    let inbox = Inbox {
        events: rx,
        lost,
        stop,
    };
    (reporter, inbox)
}

impl Reporter {
    pub fn send(&self, event: Event) {
        if self.events.try_send(event).is_err() {
            self.lost.store(true, Ordering::SeqCst);
            // The task looks at the flag after it has emptied the channel. If
            // it did so before the flag was set there is room for this now.
            if self.events.try_send(Event::Look).is_err() {
                tracing::trace!("the task has events to wake up for");
            }
        }
    }

    fn changed(&self, path: String) {
        let excluded = self.excluded.load();
        let skipped = |(at, _): (usize, &str)| excluded.contains(&path[..at]);
        if excluded.is_empty() || !path.match_indices('/').any(skipped) {
            self.send(Event::Changed(path));
        }
    }
}

impl Inbox {
    fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    fn quiet(&self) -> bool {
        !self.stopped() && self.events.is_empty() && !self.lost.load(Ordering::SeqCst)
    }

    /// Resolves when the task should end, also when nobody can tell it to.
    async fn until_stopped(stop: &mut watch::Receiver<bool>) {
        if stop.wait_for(|stop| *stop).await.is_err() {
            tracing::debug!("a folder's task has no owner any more and ends");
        }
    }
}

struct Watching {
    watcher: notify::RecommendedWatcher,
    inode: u64,
}

/// Where the system can watch a whole tree it is told once; elsewhere every
/// folder is added as it is listed, which leaves out the ignored ones.
const WATCHES_TREES: bool = cfg!(target_os = "macos");

/// What a check found out besides the files.
#[derive(Default)]
struct Tally {
    skipped: BTreeMap<Skip, u64>,
    examples: Vec<(String, Skip)>,
    /// Places whose files must be kept although they were not seen.
    unknown: Vec<String>,
    /// Skipped folders.
    excluded: BTreeSet<String>,
}

impl Tally {
    /// Count `found`, or return it if it is a file to read.
    fn file(&mut self, found: Found) -> Option<(String, Signature, Kind)> {
        match found {
            Found::File {
                path,
                signature,
                kind,
            } => return Some((path, signature, kind)),
            Found::Unread { path } => self.skip(path, Skip::Unreadable),
            Found::Skipped {
                path,
                reason,
                folder,
            } => {
                if folder && !reason.is_temporary() {
                    self.excluded.insert(path.clone());
                }
                self.skip(path, reason);
            }
        }
        None
    }

    fn skip(&mut self, path: String, reason: Skip) {
        *self.skipped.entry(reason).or_default() += 1;
        if reason != Skip::Hidden && self.examples.len() < EXAMPLES {
            self.examples.push((path.clone(), reason));
        }
        if reason.is_temporary() {
            self.unknown.push(path);
        }
    }

    fn keeps(&self, path: &str) -> bool {
        self.unknown.iter().any(|place| within(path, place))
    }
}

/// Whether `path` is `place` or below it.
fn within(path: &str, place: &str) -> bool {
    place.is_empty()
        || path
            .strip_prefix(place)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What one unit of work on a file led to.
enum Done {
    Renamed {
        from: String,
        to: String,
        signature: Signature,
    },
    Read {
        path: String,
        outcome: Imported,
    },
}

impl<S: Storage + Send + Sync + 'static> FolderTask<S> {
    /// # Errors
    ///
    /// The grant has no path or a pattern that is not a glob.
    pub fn new(
        storage: Arc<S>,
        grant: Grant,
        vectors: Vectors<S>,
        report: Reporter,
    ) -> anyhow::Result<Self> {
        let path = grant
            .path
            .clone()
            .ok_or_else(|| anyhow::anyhow!("the grant of {} names no folder", grant.label))?;
        let ctx = context(grant.tenant);
        let row = FolderRow::new(
            grant.id,
            grant.label.clone(),
            path.to_string_lossy().into_owned(),
            grant.files.clone(),
        );
        Ok(Self {
            selection: Arc::new(Selection::new(&grant.files)?),
            partitions: Partitions::of(grant.tenant, grant.id),
            importer: Importer::new(storage.clone(), ctx.clone(), grant.id),
            storage,
            ctx,
            grant,
            path,
            vectors,
            row,
            files: BTreeMap::new(),
            by_inode: HashMap::new(),
            waiting: BTreeSet::new(),
            check: 0,
            watching: None,
            report,
            failing: false,
        })
    }

    /// Keep the folder in memory until `inbox` says to stop. A failure of the
    /// database is logged once and tried again, from what the database holds.
    pub async fn run(mut self, mut inbox: Inbox) {
        let mut wait = RETRY_MIN;
        while !inbox.stopped() {
            let Err(error) = self.keep(&mut inbox).await else {
                return;
            };
            if self.failing {
                wait = (wait * 2).min(RETRY_MAX);
            } else {
                wait = RETRY_MIN;
                self.failing = true;
                tracing::warn!(folder = %self.grant.label, error = %format!("{error:#}"),
                    "monitoring a folder failed; trying again until it works (logged once)");
            }
            tokio::select! {
                () = Inbox::until_stopped(&mut inbox.stop) => return,
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn keep(&mut self, inbox: &mut Inbox) -> anyhow::Result<()> {
        self.load().await?;
        let everything = BTreeSet::from([String::new()]);
        self.check(everything.clone(), inbox).await?;
        if self.failing {
            self.failing = false;
            tracing::info!(folder = %self.grant.label, "monitoring the folder works again");
        }
        let mut full = Instant::now() + self.next_full();
        while !inbox.stopped() {
            if inbox.quiet() && self.vectors.ready() && !self.waiting.is_empty() {
                self.store_vectors(inbox).await?;
                continue;
            }
            let retry_vectors = self.vectors.retry_at().filter(|_| !self.waiting.is_empty());
            let places = tokio::select! {
                () = Inbox::until_stopped(&mut inbox.stop) => break,
                event = inbox.events.recv() => match event {
                    Some(event) => gather(event, inbox).await,
                    None => break,
                },
                () = tokio::time::sleep_until(full) => everything.clone(),
                () = tokio::time::sleep_until(retry_vectors.unwrap_or(full)),
                    if retry_vectors.is_some() => continue,
            };
            if places.is_empty() || inbox.stopped() {
                continue;
            }
            let whole = places.contains("");
            self.check(places, inbox).await?;
            if whole {
                full = Instant::now() + self.next_full();
            }
        }
        Ok(())
    }

    fn next_full(&self) -> Duration {
        match self.row.state {
            FolderState::Unavailable => UNAVAILABLE_LOOK,
            _ if self.row.polled => POLL,
            _ => FULL_CHECK,
        }
    }

    /// Read back what is stored for the folder.
    async fn load(&mut self) -> anyhow::Result<()> {
        self.files.clear();
        self.by_inode.clear();
        self.waiting.clear();
        self.watching = None;
        if let Some(stored) = ledger::get_folder(&*self.storage, &self.ctx, self.grant.id).await? {
            self.row = FolderRow {
                label: self.row.label.clone(),
                path: self.row.path.clone(),
                files_pattern: self.row.files_pattern.clone(),
                ..stored
            };
        }
        self.row.state = FolderState::Checking;
        let mut parts: HashMap<Uuid, BTreeMap<u32, u64>> = HashMap::new();
        let mut finished: HashMap<Uuid, u32> = HashMap::new();
        let mut cursor = None;
        loop {
            let page = self
                .storage
                .folder_rows_page(&self.ctx, self.partitions.files, cursor)
                .await?;
            for row in &page.rows {
                let row = ledger::file_row(row)?;
                if let Some((file, number)) = row.part_of {
                    let count = row.passages.len() as u64;
                    parts.entry(file).or_default().insert(number, count);
                    continue;
                }
                if let Some(sealed) = &row.sealed {
                    finished.insert(row.id, sealed.parts);
                }
                self.know(&row, None);
            }
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        for known in self.files.values_mut() {
            let open = finished.get(&known.id).zip(parts.get(&known.id));
            known.passages += open.and_then(|(at, all)| all.get(at)).unwrap_or(&0);
        }
        for (file, numbers) in parts {
            // Written by an import that did not get to its last write. The log
            // is read again from the last part its row knows.
            let known = finished.get(&file).map_or(0, |parts| parts + 1);
            let last = numbers.keys().next_back().map_or(0, |last| last + 1);
            self.importer.remove_parts(file, known..last).await?;
        }
        ledger::put_folder(&*self.storage, &self.ctx, &self.row).await
    }

    /// Remember `row`, which has `passages` (by default those it lists).
    fn know(&mut self, row: &FileRow, passages: Option<u64>) {
        let sealed = row.sealed.as_ref().map_or(0, |sealed| sealed.passages);
        let known = Known {
            id: row.id,
            signature: row.signature,
            kind: row.kind,
            passages: passages.unwrap_or(sealed + row.passages.len() as u64),
            redacted: row.redacted,
            stored: row.state == FileState::Stored,
            read_again: row.reader != READER_VERSION
                || !row.stale.is_empty()
                || row.state == FileState::Removing,
            seen: self.check,
        };
        if known.stored && !self.vectors.are_in(row) {
            self.waiting.insert(row.path.clone());
        } else {
            self.waiting.remove(&row.path);
        }
        self.by_inode.insert(row.signature.inode, row.path.clone());
        self.files.insert(row.path.clone(), known);
    }

    fn unknow(&mut self, path: &str) -> Option<Known> {
        self.waiting.remove(path);
        let known = self.files.remove(path)?;
        if self
            .by_inode
            .get(&known.signature.inode)
            .is_some_and(|p| p == path)
        {
            self.by_inode.remove(&known.signature.inode);
        }
        Some(known)
    }

    async fn publish(&mut self) -> anyhow::Result<()> {
        let stored = || self.files.values().filter(|file| file.stored);
        self.row.files = stored().count() as u64;
        self.row.passages = stored().map(|file| file.passages).sum();
        self.row.redacted = stored().map(|file| u64::from(file.redacted)).sum();
        self.row.waiting_for_vectors = self.waiting.len() as u64;
        self.row.vector_problem = self.vectors.problem();
        ledger::put_folder(&*self.storage, &self.ctx, &self.row).await
    }

    /// Bring everything at and below `places` up to date.
    async fn check(&mut self, places: BTreeSet<String>, inbox: &Inbox) -> anyhow::Result<()> {
        let began = Timestamp::now();
        let root = match self.open_root().await? {
            Ok(root) => Arc::new(root),
            Err(problem) => return self.unavailable(problem, began).await,
        };
        let forgotten =
            Arc::new(suppress::load(&*self.storage, &self.ctx, &self.partitions).await?);
        // What is forgotten applies to every file.
        let forced = forgotten.digest != self.row.forgotten
            || (places.contains("") && !forgotten.restored.is_empty());
        let whole = forced || places.contains("");
        let places = if whole {
            BTreeSet::from([String::new()])
        } else {
            places
        };
        let was_interrupted = self.row.interrupted;
        self.row.problem = None;
        self.row.inode = root.inode;
        self.check += 1;

        let mut tally = Tally::default();
        let changed = self
            .read_places(&places, &root, &forgotten, forced, &mut tally, inbox)
            .await?;
        if inbox.stopped() {
            // Nothing is under way, so nothing was left half done.
            self.row.interrupted = was_interrupted;
            return self.publish().await;
        }
        let removed = self.remove_missing(&places, &tally).await?;
        if whole {
            self.row.skipped = tally.skipped;
            self.row.skipped_examples = tally.examples;
            if was_interrupted {
                self.sweep().await?;
            }
            if forced {
                self.settle_forgotten(&forgotten, tally.unknown.is_empty())
                    .await?;
            }
        }
        if changed || removed {
            self.row.last_change = Some(Timestamp::now());
        }
        let news = changed || removed || whole || self.row.interrupted;
        self.row.interrupted = was_interrupted && !whole;
        self.row.state = FolderState::UpToDate;
        self.row.last_check = Some(began);
        if news { self.publish().await } else { Ok(()) }
    }

    /// Every file was read with `applied` in force. Files that could not be
    /// read may still owe a passage that is wanted back (`complete` is false);
    /// then the next full check reads everything again.
    async fn settle_forgotten(
        &mut self,
        applied: &Forgotten,
        complete: bool,
    ) -> anyhow::Result<()> {
        let (storage, ctx, partitions) = (&*self.storage, &self.ctx, &self.partitions);
        if complete {
            suppress::clear_restored(storage, ctx, partitions, &applied.restored).await?;
        }
        let now = suppress::load(storage, ctx, partitions).await?;
        if now.units == applied.units && (now.restored.is_empty() || !complete) {
            self.row.forgotten = now.digest;
        } else {
            // Someone forgot or restored more meanwhile.
            self.row.forgotten.clone_from(&applied.digest);
            self.report.send(Event::Look);
        }
        Ok(())
    }

    /// Open the folder if it is there and is the one that was read before.
    async fn open_root(&mut self) -> anyhow::Result<Result<Root, String>> {
        let path = self.path.clone();
        let expected = self.row.inode;
        // Another inode at the same path is another folder, unless it holds
        // files of this one: then it was copied or restored.
        let familiar: Vec<(String, u64)> = self
            .files
            .iter()
            .take(FAMILIAR_FILES)
            .map(|(path, known)| (path.clone(), known.signature.size))
            .collect();
        let opened = tokio::task::spawn_blocking(move || {
            let root = Root::open(&path).map_err(|e| describe_unavailable(&path, &e))?;
            let known = expected == 0 || expected == root.inode || familiar.is_empty();
            let same = |(path, size): &(String, u64)| {
                root.look(path)
                    .is_ok_and(|now| now.is_some_and(|(now, _)| now.size == *size))
            };
            if known || familiar.iter().any(same) {
                Ok(root)
            } else {
                Err(format!(
                    "{} is not the folder that was added (is a disk not mounted?). What is \
                     stored was kept. If this is the new content, remove the folder and add it \
                     again",
                    path.display()
                ))
            }
        });
        Ok(opened.await?)
    }

    async fn unavailable(&mut self, problem: String, began: Timestamp) -> anyhow::Result<()> {
        self.watching = None;
        let known = self.row.state == FolderState::Unavailable
            && self.row.problem.as_ref() == Some(&problem);
        if !known {
            tracing::warn!(folder = %self.grant.label, %problem,
                "a monitored folder is unavailable; what is stored is kept (logged once)");
        }
        self.row.state = FolderState::Unavailable;
        self.row.problem = Some(problem);
        self.row.last_check = Some(began);
        self.publish().await
    }

    /// Note in the database that passages may exist that no file lists yet.
    async fn begin_changes(&mut self) -> anyhow::Result<()> {
        if self.row.interrupted {
            return Ok(());
        }
        self.row.interrupted = true;
        self.publish().await
    }

    async fn read_places(
        &mut self,
        places: &BTreeSet<String>,
        root: &Arc<Root>,
        forgotten: &Arc<Forgotten>,
        forced: bool,
        tally: &mut Tally,
        inbox: &Inbox,
    ) -> anyhow::Result<bool> {
        let (mut found, listing) = self.list(places, root);
        let mut working = FuturesUnordered::new();
        let (mut listed, mut changed, mut finished) = (false, false, 0);
        loop {
            if inbox.stopped() {
                // Ends the listing; work under way is completed below.
                listed = true;
                found.close();
            }
            tokio::select! {
                next = found.recv(), if !listed && working.len() < FILES_AT_ONCE => {
                    let Some(next) = next else {
                        listed = true;
                        continue;
                    };
                    let Some((path, signature, kind)) = tally.file(next) else {
                        continue;
                    };
                    if self.is_current(&path, signature, kind) && !forced {
                        continue;
                    }
                    self.begin_changes().await?;
                    let job = self.job(path, signature, kind, forced);
                    working.push(job.run(root.clone(), forgotten.clone()));
                }
                Some(done) = working.next(), if !working.is_empty() => {
                    changed |= self.apply(done?, tally);
                    finished += 1;
                    if finished % PROGRESS_FILES == 0 {
                        self.publish().await?;
                    }
                }
                else => break,
            }
        }
        drop(found);
        self.watching = listing.await??;
        let mut excluded = BTreeSet::clone(&self.report.excluded.load());
        excluded.retain(|folder| !places.iter().any(|place| within(folder, place)));
        excluded.append(&mut tally.excluded);
        self.report.excluded.store(Arc::new(excluded));
        self.row.polled = self.watching.is_none();
        Ok(changed)
    }

    /// List `places` on a thread of its own, watching each folder first.
    fn list(
        &mut self,
        places: &BTreeSet<String>,
        root: &Arc<Root>,
    ) -> (
        mpsc::Receiver<Found>,
        tokio::task::JoinHandle<anyhow::Result<Option<Watching>>>,
    ) {
        let (tx, rx) = mpsc::channel(256);
        let (places, root) = (places.clone(), root.clone());
        let selection = self.selection.clone();
        let watching = self.watching.take().filter(|w| w.inode == root.inode);
        let report = self.report.clone();
        let label = self.grant.label.clone();
        let was_polled = self.row.polled;
        let listing = tokio::task::spawn_blocking(move || {
            let mut problem = None;
            let mut watching = match watching {
                Some(watching) => Some(watching),
                None => watch_folder(&root, report)
                    .map_err(|e| problem = Some(e))
                    .ok(),
            };
            let mut entering = |folder: &std::path::Path| {
                if WATCHES_TREES {
                    return;
                }
                if let Some(watching) = &mut watching
                    && let Err(e) = watching
                        .watcher
                        .watch(folder, notify::RecursiveMode::NonRecursive)
                {
                    problem.get_or_insert(e);
                }
            };
            let mut walk = Walk {
                root: &root,
                selection: &selection,
                entering: &mut entering,
            };
            for place in &places {
                walk.run(place, &mut |found| match tx.blocking_send(found) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                });
            }
            if let Some(error) = problem {
                if !was_polled {
                    tracing::warn!(folder = %label, %error,
                        "the system does not report changes in this folder; it is checked every \
                         five minutes instead (logged once)");
                }
                watching = None;
            }
            Ok(watching)
        });
        (rx, listing)
    }

    /// Whether the file is stored as it is now. Marks it as seen.
    fn is_current(&mut self, path: &str, signature: Signature, kind: Kind) -> bool {
        let Some(known) = self.files.get_mut(path) else {
            return false;
        };
        known.seen = self.check;
        !known.read_again && known.signature == signature && known.kind == kind
    }

    fn job(&mut self, path: String, signature: Signature, kind: Kind, forced: bool) -> Job<S> {
        let known = self.files.get(&path);
        let same_file = |from: &&String| {
            self.files.get(*from).is_some_and(|old| {
                !forced
                    && !old.read_again
                    && old.kind == kind
                    && old.signature.size == signature.size
                    && old.signature.modified_ns == signature.modified_ns
            })
        };
        let renamed_from = match known {
            Some(_) => None,
            None => self
                .by_inode
                .get(&signature.inode)
                .filter(same_file)
                .cloned(),
        };
        if renamed_from.is_some() {
            // Only one of the names that appear for a file takes over its row.
            self.by_inode.remove(&signature.inode);
        }
        let known = self.files.get(&path);
        Job {
            importer: self.importer.clone(),
            signature,
            renamed_from: renamed_from
                .and_then(|from| self.files.get(&from).map(|known| (from, known.id))),
            file: Wanted {
                path,
                kind,
                known: known.map(|known| known.id),
                whole: forced || known.is_some_and(|known| known.read_again),
            },
        }
    }

    fn apply(&mut self, done: Done, tally: &mut Tally) -> bool {
        match done {
            Done::Renamed {
                from,
                to,
                signature,
            } => {
                let waiting = self.waiting.contains(&from);
                if let Some(known) = self.unknow(&from) {
                    self.by_inode.insert(signature.inode, to.clone());
                    if waiting {
                        self.waiting.insert(to.clone());
                    }
                    let known = Known {
                        signature,
                        seen: self.check,
                        ..known
                    };
                    self.files.insert(to, known);
                }
                true
            }
            Done::Read {
                outcome:
                    Imported::Row {
                        row,
                        passages,
                        changed,
                    },
                ..
            } => {
                if row.state == FileState::NotText {
                    tally.skip(row.path.clone(), Skip::NotText);
                }
                self.know(&row, Some(passages));
                changed
            }
            Done::Read {
                outcome: Imported::Gone,
                path,
            } => {
                if let Some(known) = self.files.get_mut(&path) {
                    known.seen = 0;
                }
                false
            }
            Done::Read {
                outcome: Imported::Unreadable(error),
                path,
            } => {
                tracing::debug!(%path, %error, "a monitored file could not be read");
                tally.skip(path, Skip::Unreadable);
                false
            }
        }
    }

    /// Delete what is stored for files that are not in `places` any more.
    async fn remove_missing(
        &mut self,
        places: &BTreeSet<String>,
        tally: &Tally,
    ) -> anyhow::Result<bool> {
        let mut missing = Vec::new();
        for place in places {
            let below = if place.is_empty() {
                self.files.range::<String, _>(..)
            } else {
                // `0` is the character after `/`.
                self.files.range(format!("{place}/")..format!("{place}0"))
            };
            missing.extend(
                self.files
                    .get_key_value(place)
                    .into_iter()
                    .chain(below)
                    .filter(|(path, known)| known.seen != self.check && !tally.keeps(path))
                    .map(|(path, known)| (path.clone(), known.id)),
            );
        }
        if missing.is_empty() {
            return Ok(false);
        }
        self.begin_changes().await?;
        for (path, id) in missing {
            self.importer.remove(id).await?;
            self.unknow(&path);
        }
        Ok(true)
    }

    /// Delete passages no file lists, left by a check that did not end.
    async fn sweep(&self) -> anyhow::Result<()> {
        let mut cursor = None;
        loop {
            let page = self
                .storage
                .folder_rows_page(&self.ctx, self.partitions.passages, cursor)
                .await?;
            let owners: HashSet<Uuid> = page.rows.iter().map(|row| row.document_id).collect();
            let mut listed = HashSet::new();
            for owner in owners {
                if let Some(file) = self.importer.ledger().get(owner).await? {
                    listed.extend(file.passages.iter().map(|p| p.0));
                }
            }
            let orphans: Vec<Uuid> = page
                .rows
                .iter()
                .map(|row| row.chunk_id)
                .filter(|id| !listed.contains(id))
                .collect();
            self.importer.delete_passages(&orphans).await?;
            cursor = page.next;
            if cursor.is_none() {
                return Ok(());
            }
        }
    }

    /// Store vectors for one waiting file, or stop when something else is due.
    async fn store_vectors(&mut self, inbox: &Inbox) -> anyhow::Result<()> {
        let Some(path) = self.waiting.first().cloned() else {
            return Ok(());
        };
        let Some(id) = self.files.get(&path).map(|known| known.id) else {
            self.waiting.remove(&path);
            return Ok(());
        };
        let had_problem = self.vectors.problem().is_some();
        let outcome = self.vectors.store(id, || inbox.quiet()).await?;
        if outcome == Vectored::All {
            self.waiting.remove(&path);
        }
        let news = had_problem != self.vectors.problem().is_some();
        if news || self.waiting.is_empty() || self.waiting.len().is_multiple_of(PROGRESS_FILES) {
            self.publish().await?;
        }
        Ok(())
    }
}

/// The places to check after `first` and the changes that follow it.
async fn gather(first: Event, inbox: &mut Inbox) -> BTreeSet<String> {
    tokio::select! {
        () = Inbox::until_stopped(&mut inbox.stop) => return BTreeSet::new(),
        () = tokio::time::sleep(GATHER) => {}
    }
    let mut places = BTreeSet::new();
    let mut next = Some(first);
    while let Some(event) = next {
        match event {
            Event::Look => {
                places.insert(String::new());
            }
            Event::Changed(path) => {
                places.insert(path);
            }
        }
        next = inbox.events.try_recv().ok();
    }
    if inbox.lost.swap(false, Ordering::SeqCst) || places.len() > MAX_PLACES {
        return BTreeSet::from([String::new()]);
    }
    // A place inside another one is checked with it.
    let all: Vec<String> = places.iter().cloned().collect();
    places.retain(|path| !all.iter().any(|other| other != path && within(path, other)));
    places
}

/// One file to bring up to date.
struct Job<S> {
    importer: Importer<S>,
    signature: Signature,
    /// The path and row of a stored file this one seems to be, renamed.
    renamed_from: Option<(String, Uuid)>,
    file: Wanted,
}

impl<S: Storage + Send + Sync + 'static> Job<S> {
    async fn run(self, root: Arc<Root>, forgotten: Arc<Forgotten>) -> anyhow::Result<Done> {
        if let Some((from, id)) = self.renamed_from {
            let (at, old, inode) = (root.clone(), from.clone(), self.signature.inode);
            let left = tokio::task::spawn_blocking(move || at.look(&old)).await??;
            // Still there under one name: the volume ignores case and this is
            // the same name written differently.
            if left.is_none_or(|(now, names)| now.inode == inode && names == 1) {
                let to = self.file.path;
                self.importer.rename(id, &to, self.signature).await?;
                return Ok(Done::Renamed {
                    from,
                    to,
                    signature: self.signature,
                });
            }
        }
        let path = self.file.path.clone();
        let outcome = self.importer.import(root, forgotten, self.file).await?;
        Ok(Done::Read { path, outcome })
    }
}

/// The context the task writes with.
#[must_use]
pub fn context(tenant: Uuid) -> TenantContext {
    TenantContext {
        tenant_id: tenant,
        session_origin: "folder-monitor".to_owned(),
    }
}

fn describe_unavailable(path: &std::path::Path, error: &std::io::Error) -> String {
    let hint = if error.kind() == std::io::ErrorKind::PermissionDenied {
        if cfg!(target_os = "macos") {
            ". macOS may be blocking the memory server: allow it under System Settings, Privacy & \
             Security, Files and Folders"
        } else {
            ". The memory server's user may not read it"
        }
    } else {
        ""
    };
    format!("cannot open {}: {error}{hint}", path.display())
}

/// Have the system report changes in the folder to `report`.
fn watch_folder(root: &Root, report: Reporter) -> notify::Result<Watching> {
    let base = root.full_path("");
    let mut watcher = notify::recommended_watcher({
        let base = base.clone();
        move |event: notify::Result<notify::Event>| match event {
            Ok(event) if event.need_rescan() => report.send(Event::Changed(String::new())),
            // Reading a file is reported too, and would make every check
            // cause the next one.
            Ok(event) if event.kind.is_access() => {}
            Ok(event) => {
                for path in &event.paths {
                    if let Some(place) = changed_place(&base, path) {
                        report.changed(place);
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, "a change report was lost; checking the whole folder");
                report.send(Event::Changed(String::new()));
            }
        }
    })?;
    if WATCHES_TREES {
        watcher.watch(&base, notify::RecursiveMode::Recursive)?;
    }
    Ok(Watching {
        watcher,
        inode: root.inode,
    })
}

/// The place in the folder to check after a change at `path`.
fn changed_place(base: &std::path::Path, path: &std::path::Path) -> Option<String> {
    let place = path.strip_prefix(base).ok()?.to_str()?;
    let (parent, name) = place.rsplit_once('/').unwrap_or(("", place));
    let hidden = |path: &str| path.split('/').any(|name| name.starts_with('.'));
    if matches!(name, ".gitignore" | ".fmemignore") && !hidden(parent) {
        return Some(parent.to_owned());
    }
    (!hidden(place)).then(|| place.to_owned())
}

/// Delete everything stored for `folder` but what was forgotten in it, which
/// must stay forgotten if the folder is added again.
///
/// # Errors
///
/// The database failed. Repeating the call finishes it.
pub async fn remove_stored<S: Storage + Send + Sync + 'static>(
    storage: &Arc<S>,
    tenant: Uuid,
    folder: Uuid,
) -> anyhow::Result<()> {
    let ctx = context(tenant);
    if let Some(mut row) = ledger::get_folder(&**storage, &ctx, folder).await? {
        // From here on no search looks into it.
        row.state = FolderState::Removing;
        ledger::put_folder(&**storage, &ctx, &row).await?;
    }
    let partitions = Partitions::of(tenant, folder);
    let importer = Importer::new(storage.clone(), ctx.clone(), folder);
    for partition in [partitions.passages, partitions.files] {
        let mut cursor = None;
        loop {
            let page = storage.folder_rows_page(&ctx, partition, cursor).await?;
            let ids: Vec<Uuid> = page.rows.iter().map(|row| row.chunk_id).collect();
            if partition == partitions.passages {
                importer.delete_passages(&ids).await?;
            } else {
                for id in ids {
                    importer.ledger().delete(id).await?;
                }
            }
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
    }
    storage
        .folder_row_delete(&ctx, super::folders_partition(tenant), folder, false)
        .await
}

/// Mark a folder nothing reads any more as paused.
///
/// # Errors
///
/// The database failed.
pub async fn mark_paused(storage: &impl Storage, grant: &Grant) -> anyhow::Result<()> {
    let ctx = context(grant.tenant);
    let Some(mut row) = ledger::get_folder(storage, &ctx, grant.id).await? else {
        return Ok(());
    };
    if row.state != FolderState::Paused {
        row.state = FolderState::Paused;
        ledger::put_folder(storage, &ctx, &row).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

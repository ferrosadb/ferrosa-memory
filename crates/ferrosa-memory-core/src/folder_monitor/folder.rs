//! The task that keeps one folder in memory.
//!
//! A *check* lists the folder, or the parts of it that changed, and brings
//! every file that differs from its row up to date. The task checks everything
//! when it starts, when it lost track of changes, and once an hour in case the
//! system did not report one; otherwise it checks what the system reports.
//!
//! What takes long is not part of a check: reading the rest of a large log and
//! storing vectors. The task does that in small steps, in turn, and checks what
//! changed in between. So small files and a pause do not wait for a large one,
//! and new text is found by its words at once and by its meaning a little
//! later. The folder counts as being read until every log is read to its end.
//!
//! Correctness: passages are deleted only for a file that a listing which
//! could have seen it did not find. A folder that cannot be read, or that is
//! not the folder it was (an unmounted disk leaves an empty one), deletes
//! nothing. No two jobs work on the same file's row at a time. Jobs are tasks
//! of their own: this task writes to the database while they run, and a job that
//! nobody polls may hold what that write waits for.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use notify::Watcher as _;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use uuid::Uuid;

mod inbox;
mod skips;

pub use inbox::{Event, Inbox, Reporter, channel};
use skips::{Listed, Skips, Tally, under};

use super::Partitions;
use super::grants::Grant;
use super::import::{Imported, Importer, Wanted};
use super::ledger::{self, FileRow, FileState, FolderRow, FolderState};
use super::logs::Unfinished;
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
/// Between looks at files the system does not report on, at least. A look at
/// very many of them takes longer, and then there are longer breaks.
const LINKED_LOOK: Duration = Duration::from_secs(10);
/// Files between two updates of the counts others see.
const PROGRESS_FILES: usize = 100;
/// Known files looked for before a folder with another inode is trusted.
const FAMILIAR_FILES: usize = 100;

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
    /// A log whose finished parts are to be compared at the next full check.
    unverified: bool,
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
    /// `row` holds what is stored, not only what the grant says.
    row_is_loaded: bool,
    files: BTreeMap<String, Known>,
    by_inode: HashMap<u64, String>,
    /// Files that need vectors.
    waiting: BTreeSet<String>,
    /// Logs that are not read to their end yet.
    reading: BTreeMap<String, Unfinished>,
    /// Whether the last step was one on a log.
    read_log_last: bool,
    skips: Skips,
    /// Files that had several names since the task began. The system reports an
    /// edit for the name it was made through only, and macOS does not report
    /// the deletion of the last name of a file that had more.
    linked: BTreeSet<String>,
    look_at_linked: Instant,
    /// What was forgotten, as of the last check.
    forgotten: Arc<Forgotten>,
    /// Set while every file is read again with `forgotten` in force: whether
    /// no file was left out.
    applying: Option<bool>,
    /// Passages may exist that no file lists, from a run that did not end.
    unswept: bool,
    check: u32,
    watching: Option<Watching>,
    report: Reporter,
    /// The same, for the changes the system reports.
    system: Reporter,
    failing: bool,
}

struct Watching {
    watcher: notify::RecommendedWatcher,
    inode: u64,
}

/// Where the system can watch a whole tree it is told once; elsewhere every
/// folder is added as it is listed, which leaves out the ignored ones.
const WATCHES_TREES: bool = cfg!(target_os = "macos");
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
            row_is_loaded: false,
            files: BTreeMap::new(),
            by_inode: HashMap::new(),
            waiting: BTreeSet::new(),
            reading: BTreeMap::new(),
            read_log_last: false,
            skips: Skips::default(),
            linked: BTreeSet::new(),
            look_at_linked: Instant::now() + LINKED_LOOK,
            forgotten: Arc::default(),
            applying: None,
            unswept: false,
            check: 0,
            watching: None,
            system: report.clone(),
            report,
            failing: false,
        })
    }

    /// Keep the folder in memory until `inbox` says to stop. A failure is
    /// logged once and tried again, from what the database holds.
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
            self.show_failure(&error).await;
            until_retry(&mut inbox, wait).await;
        }
    }

    /// Say in the list of folders that the last check failed. A command that
    /// waits for a check sees that too.
    async fn show_failure(&mut self, error: &anyhow::Error) {
        let shown = async {
            // Not over what is stored: it says which folder this is.
            if !self.row_is_loaded {
                self.load_row().await?;
            }
            self.row.state = FolderState::Failing;
            self.row.problem = Some(format!("{error:#}"));
            self.row.last_check = Some(Timestamp::now());
            ledger::put_folder(&*self.storage, &self.ctx, &self.row).await
        };
        if let Err(error) = shown.await {
            // Then the database is what failed, and that is in the log.
            tracing::debug!(%error, "a folder's failure could not be stored either");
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
        // When to check what was reported.
        let mut due = None;
        while !inbox.stopped() {
            if !inbox.quiet() {
                due.get_or_insert_with(|| Instant::now() + GATHER);
            }
            let at = due.map_or(full, |due| full.min(due));
            if Instant::now() < at {
                if !self.linked.is_empty() && self.look_at_linked <= Instant::now() {
                    self.look_at_linked().await?;
                }
                if self.step(inbox, at, due.is_some()).await? {
                    continue;
                }
                let retry_vectors = self.vectors.retry_at();
                let retry_vectors = retry_vectors.filter(|_| self.next_waiting().is_some());
                let news = async {
                    match due {
                        None => inbox.until_told().await,
                        Some(_) => inbox.until_stopped().await,
                    }
                };
                tokio::select! {
                    () = news => {}
                    () = tokio::time::sleep_until(at) => {}
                    () = tokio::time::sleep_until(retry_vectors.unwrap_or(at)),
                        if retry_vectors.is_some() => {}
                    () = tokio::time::sleep_until(self.look_at_linked),
                        if !self.linked.is_empty() => {}
                }
                continue;
            }
            due = None;
            let mut places = inbox.places();
            if full <= Instant::now() {
                places.clone_from(&everything);
            }
            let whole = places.contains("");
            self.check(places, inbox).await?;
            if whole || self.row.state == FolderState::Unavailable {
                full = Instant::now() + self.next_full();
            }
        }
        Ok(())
    }

    /// Do one step of the work that is not part of a check, until `end` at the
    /// latest. The next look at files with several names ends it too, and a
    /// change reported meanwhile, unless changes are being `gathered` until
    /// then. Returns whether there was any work.
    async fn step(&mut self, inbox: &Inbox, end: Instant, gathered: bool) -> anyhow::Result<bool> {
        let look = (!self.linked.is_empty()).then_some(self.look_at_linked);
        let end = look.map_or(end, |look| end.min(look));
        let waiting = self.next_waiting().filter(|_| self.vectors.ready());
        match waiting {
            Some(path) if self.reading.is_empty() || self.read_log_last => {
                self.read_log_last = false;
                let go_on =
                    || !inbox.stopped() && Instant::now() < end && (gathered || inbox.quiet());
                self.store_vectors(path, go_on).await?;
            }
            _ if self.reading.is_empty() => return Ok(false),
            _ => {
                self.read_log_last = true;
                self.read_log().await?;
            }
        }
        Ok(true)
    }

    /// The next file to store vectors for. A log that is being read waits: its
    /// row changes with every step.
    fn next_waiting(&self) -> Option<String> {
        let mut waiting = self.waiting.iter();
        waiting
            .find(|path| !self.reading.contains_key(*path))
            .cloned()
    }

    /// Do the next step on a log that is not read to its end.
    async fn read_log(&mut self) -> anyhow::Result<()> {
        let Some((path, log)) = self.reading.pop_first() else {
            return Ok(());
        };
        let Ok(root) = self.open_root().await?.map(Arc::new) else {
            // A check says what is wrong, and reads the logs again when it can.
            self.reading.clear();
            self.report.send(Event::Changed(String::new()));
            return Ok(());
        };
        self.begin_changes().await?;
        let forgotten = self.forgotten.clone();
        let outcome = self.importer.go_on(root, forgotten, log).await?;
        let changed = match outcome {
            Imported::Gone => {
                // A check finds out what became of it.
                self.report.send(Event::Changed(path));
                false
            }
            Imported::Unreadable(error) => {
                tracing::debug!(%path, %error, "a monitored log could not be read");
                self.applying = self.applying.map(|_| false);
                self.skips.add(path, Skip::Unreadable);
                false
            }
            outcome => self.record(outcome),
        };
        if changed {
            self.row.last_change = Some(Timestamp::now());
        }
        if self.reading.is_empty() {
            self.settle().await?;
        }
        self.publish().await
    }

    /// Check the files the system does not report on.
    async fn look_at_linked(&mut self) -> anyhow::Result<()> {
        let began = Instant::now();
        let known: Vec<(String, Signature)> = self
            .linked
            .iter()
            .filter_map(|path| Some((path.clone(), self.files.get(path)?.signature)))
            .collect();
        let path = self.path.clone();
        let changed = tokio::task::spawn_blocking(move || {
            let root = Root::open(&path)?;
            let same = |path: &str, known: &Signature| {
                root.look(path)
                    .is_ok_and(|now| now.is_some_and(|(now, _)| now == *known))
            };
            let changed = known.into_iter().filter(|(path, known)| !same(path, known));
            anyhow::Ok(changed.map(|(path, _)| path).collect::<Vec<_>>())
        });
        match changed.await? {
            Ok(changed) => {
                for path in changed {
                    self.report.send(Event::Changed(path));
                }
            }
            // The list says so already.
            Err(_) if self.row.state == FolderState::Unavailable => {}
            Err(error) => {
                // A check finds out what is wrong and shows it in the list.
                tracing::debug!(folder = %self.grant.label, error = %format!("{error:#}"),
                    "a monitored folder could not be opened to look at files with several names");
                self.report.send(Event::Changed(String::new()));
            }
        }
        self.look_at_linked = Instant::now() + LINKED_LOOK.max(began.elapsed() * 50);
        Ok(())
    }

    fn next_full(&self) -> Duration {
        match self.row.state {
            FolderState::Unavailable => UNAVAILABLE_LOOK,
            _ if self.row.polled => POLL,
            _ => FULL_CHECK,
        }
    }

    /// Read back the folder's own row, if it has one.
    async fn load_row(&mut self) -> anyhow::Result<()> {
        if let Some(stored) = ledger::get_folder(&*self.storage, &self.ctx, self.grant.id).await? {
            self.row = FolderRow {
                label: self.row.label.clone(),
                path: self.row.path.clone(),
                files_pattern: self.row.files_pattern.clone(),
                ..stored
            };
        }
        self.row_is_loaded = true;
        Ok(())
    }

    /// Read back what is stored for the folder.
    async fn load(&mut self) -> anyhow::Result<()> {
        self.files.clear();
        self.by_inode.clear();
        self.waiting.clear();
        self.reading.clear();
        self.applying = None;
        self.watching = None;
        self.load_row().await?;
        self.unswept = self.row.interrupted;
        if self.row.state != FolderState::Failing {
            self.row.state = FolderState::Checking;
        }
        let mut parts: HashMap<Uuid, BTreeMap<u32, u64>> = HashMap::new();
        let mut finished: HashMap<Uuid, u32> = HashMap::new();
        let mut second = Vec::new();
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
                if self.files.contains_key(&row.path) {
                    second.push(row.id);
                } else {
                    self.know(&row, None);
                }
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
            self.importer.remove_parts(file, known, last).await?;
        }
        self.remove_second(second).await?;
        ledger::put_folder(&*self.storage, &self.ctx, &self.row).await
    }

    /// Remove rows whose path another row has. No task writes such a row, but a
    /// database may be changed or restored by hand, and no check would look at
    /// it again.
    async fn remove_second(&self, rows: Vec<Uuid>) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        tracing::warn!(folder = %self.grant.label, rows = rows.len(),
            "several stored files had the same path; one of each is kept and checked");
        for id in rows {
            self.importer.remove(id).await?;
        }
        Ok(())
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
            unverified: row.sealed.as_ref().is_some_and(|sealed| sealed.unverified),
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
        self.reading.remove(path);
        self.linked.remove(path);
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
        let not_text = self.files.iter().filter(|(_, file)| !file.stored);
        (self.row.skipped, self.row.skipped_examples) =
            self.skips.describe(not_text.map(|(path, _)| path));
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
        let in_force = match self.applying {
            Some(_) => &self.forgotten.digest,
            None => &self.row.forgotten,
        };
        let wanted_back = self.applying.is_none() && !forgotten.restored.is_empty();
        let forced = forgotten.digest != *in_force || (places.contains("") && wanted_back);
        let whole = forced || places.contains("");
        let places = if whole {
            BTreeSet::from([String::new()])
        } else {
            places
        };
        self.forgotten = forgotten;
        self.row.inode = root.inode;
        self.check += 1;

        let mut tally = Tally::default();
        let changed = self
            .read_places(&places, &root, forced, &mut tally, inbox)
            .await?;
        if inbox.stopped() {
            // Nothing is under way, so nothing was left half done.
            self.row.interrupted = self.unswept;
            return self.publish().await;
        }
        let removed = self.remove_missing(&places, &tally).await?;
        if whole && self.unswept {
            self.sweep().await?;
            self.unswept = false;
        }
        if forced {
            self.applying = Some(tally.is_complete());
        }
        let skips_changed = self.skips.replace(&places, tally.skips);
        if changed || removed {
            self.row.last_change = Some(Timestamp::now());
        }
        let news = changed || removed || whole || skips_changed;
        let news = news || self.row.problem.is_some() || self.row.state != FolderState::UpToDate;
        self.row.problem = None;
        self.row.last_check = Some(began);
        if self.reading.is_empty() {
            self.settle().await?;
        } else {
            self.row.state = FolderState::Checking;
        }
        if news { self.publish().await } else { Ok(()) }
    }

    /// Everything a check found to do is done, also the logs.
    async fn settle(&mut self) -> anyhow::Result<()> {
        if let Some(complete) = self.applying.take() {
            self.settle_forgotten(complete).await?;
        }
        self.row.interrupted = self.unswept;
        self.row.state = FolderState::UpToDate;
        Ok(())
    }

    /// Every file was read with what was forgotten in force. Files that could
    /// not be read may still owe a passage that is wanted back (`complete` is
    /// false); then the next full check reads everything again.
    async fn settle_forgotten(&mut self, complete: bool) -> anyhow::Result<()> {
        let applied = self.forgotten.clone();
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
            self.report.send(Event::Changed(String::new()));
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

    /// Note in the database that the folder is being read, and that passages
    /// may exist that no file lists yet.
    async fn begin_changes(&mut self) -> anyhow::Result<()> {
        if self.row.interrupted && self.row.state != FolderState::UpToDate {
            return Ok(());
        }
        self.row.interrupted = true;
        if self.row.state != FolderState::Failing {
            self.row.state = FolderState::Checking;
        }
        self.publish().await
    }

    async fn read_places(
        &mut self,
        places: &BTreeSet<String>,
        root: &Arc<Root>,
        forced: bool,
        tally: &mut Tally,
        inbox: &Inbox,
    ) -> anyhow::Result<bool> {
        let (found, listing) = self.list(places, root);
        let mut working = JoinSet::new();
        let whole = places.contains("");
        let read = self
            .read_found(found, root, (whole, forced), tally, inbox, &mut working)
            .await;
        // After an error nothing goes on writing.
        working.shutdown().await;
        let changed = read?;
        self.watch(listing.await??, places, std::mem::take(&mut tally.excluded));
        Ok(changed)
    }

    /// Read the files that are `found` by a check of the `whole` folder or of
    /// parts of it. Returns whether anything changed.
    async fn read_found(
        &mut self,
        mut found: mpsc::Receiver<Found>,
        root: &Arc<Root>,
        (whole, forced): (bool, bool),
        tally: &mut Tally,
        inbox: &Inbox,
        working: &mut JoinSet<(Vec<String>, anyhow::Result<Done>)>,
    ) -> anyhow::Result<bool> {
        // Paths whose rows a job works on, and files that wait for one of them.
        let (mut busy, mut held) = (HashSet::new(), Vec::new());
        let (mut listed, mut changed, mut finished) = (false, false, 0);
        loop {
            if inbox.stopped() {
                // Ends the listing; work under way is completed below.
                listed = true;
                found.close();
            }
            tokio::select! {
                next = found.recv(),
                    if !listed && working.len() < FILES_AT_ONCE && held.len() < FILES_AT_ONCE =>
                {
                    let Some(next) = next else {
                        listed = true;
                        continue;
                    };
                    held.extend(tally.file(next));
                }
                Some(job) = working.join_next(), if !working.is_empty() => {
                    let (paths, done) = job?;
                    for path in paths {
                        busy.remove(&path);
                    }
                    changed |= self.apply(done?, tally);
                    finished += 1;
                    if finished % PROGRESS_FILES == 0 {
                        self.publish().await?;
                    }
                }
                else => break,
            }
            for file in std::mem::take(&mut held) {
                if inbox.stopped() {
                    break;
                }
                if self.rows_of(&file).iter().any(|path| busy.contains(path)) {
                    held.push(file);
                } else if let Some(job) = self.job(file, whole, forced) {
                    self.begin_changes().await?;
                    let paths = job.paths();
                    busy.extend(paths.iter().cloned());
                    let done = job.run(root.clone(), self.forgotten.clone());
                    working.spawn(async move { (paths, done.await) });
                }
            }
        }
        Ok(changed)
    }

    /// Go on with `watching`, and hear no more of changes in the folders
    /// `found` to be skipped in `places`.
    fn watch(
        &mut self,
        watching: Option<Watching>,
        places: &BTreeSet<String>,
        mut found: BTreeSet<String>,
    ) {
        self.row.polled = watching.is_none();
        self.watching = watching;
        let mut excluded = BTreeSet::clone(&self.system.excluded.load());
        excluded.retain(|folder| !places.iter().any(|place| within(folder, place)));
        excluded.append(&mut found);
        self.system.excluded.store(Arc::new(excluded));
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
        let report = self.system.clone();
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
            walk.run(&places, &mut |found| match tx.blocking_send(found) {
                Ok(()) => ControlFlow::Continue(()),
                Err(_) => ControlFlow::Break(()),
            });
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

    /// The files whose rows importing `file` may change: its own, and the one
    /// it seems to be a new name of.
    fn rows_of(&self, file: &Listed) -> Vec<String> {
        let other = self.by_inode.get(&file.signature.inode);
        let other = other.filter(|path| **path != file.path);
        other
            .cloned()
            .into_iter()
            .chain([file.path.clone()])
            .collect()
    }

    /// Whether the file is stored as it is now, or is being read. Marks it as
    /// seen.
    fn is_current(&mut self, file: &Listed, whole: bool) -> bool {
        let Some(known) = self.files.get_mut(&file.path) else {
            return false;
        };
        known.seen = self.check;
        if known.read_again || known.kind != file.kind {
            return false;
        }
        self.reading.contains_key(&file.path)
            || (known.signature == file.signature && !(whole && known.unverified))
    }

    /// What to do for `file`, found by a check of the `whole` folder or of a
    /// part of it, if anything.
    fn job(&mut self, file: Listed, whole: bool, forced: bool) -> Option<Job<S>> {
        if file.linked {
            // The other name may have been the only one when it was seen last,
            // and is not reported for getting company.
            self.linked.extend(self.rows_of(&file));
        }
        if self.is_current(&file, whole) && !forced {
            return None;
        }
        self.reading.remove(&file.path);
        let known = self.files.get(&file.path);
        let same_file = |from: &&String| {
            self.files.get(*from).is_some_and(|old| {
                !forced
                    && !old.read_again
                    && old.kind == file.kind
                    && old.signature.size == file.signature.size
                    && old.signature.modified_ns == file.signature.modified_ns
            })
        };
        let inode = &file.signature.inode;
        let renamed_from = match known {
            Some(_) => None,
            None => self.by_inode.get(inode).filter(same_file).cloned(),
        };
        if renamed_from.is_some() {
            // Only one of the names that appear for a file takes over its row.
            self.by_inode.remove(inode);
        }
        let known = self.files.get(&file.path);
        Some(Job {
            importer: self.importer.clone(),
            signature: file.signature,
            renamed_from: renamed_from
                .and_then(|from| self.files.get(&from).map(|known| (from, known.id))),
            file: Wanted {
                path: file.path,
                kind: file.kind,
                known: known.map(|known| known.id),
                whole: forced || known.is_some_and(|known| known.read_again),
                compare: whole,
            },
        })
    }

    fn apply(&mut self, done: Done, tally: &mut Tally) -> bool {
        match done {
            Done::Renamed {
                from,
                to,
                signature,
            } => {
                self.renamed(&from, to, signature);
                true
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
            Done::Read { outcome, .. } => self.record(outcome),
        }
    }

    fn renamed(&mut self, from: &str, to: String, signature: Signature) {
        let waiting = self.waiting.contains(from);
        let linked = self.linked.contains(from);
        let Some(known) = self.unknow(from) else {
            return;
        };
        self.by_inode.insert(signature.inode, to.clone());
        if waiting {
            self.waiting.insert(to.clone());
        }
        if linked {
            self.linked.insert(to.clone());
        }
        let known = Known {
            signature,
            seen: self.check,
            ..known
        };
        self.files.insert(to, known);
    }

    /// Remember what was read. Returns whether the text changed.
    fn record(&mut self, outcome: Imported) -> bool {
        match outcome {
            Imported::Row {
                row,
                passages,
                changed,
            } => {
                self.know(&row, Some(passages));
                changed
            }
            Imported::Partly { row, changed, rest } => {
                if let Some((row, passages)) = row {
                    self.know(&row, Some(passages));
                }
                self.reading.insert(rest.file.path.clone(), *rest);
                changed
            }
            Imported::Gone | Imported::Unreadable(_) => false,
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
            missing.extend(
                under(&self.files, place)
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

    /// Store vectors for the file `path` for as long as `go_on`.
    async fn store_vectors(
        &mut self,
        path: String,
        go_on: impl Fn() -> bool,
    ) -> anyhow::Result<()> {
        let Some(id) = self.files.get(&path).map(|known| known.id) else {
            self.waiting.remove(&path);
            return Ok(());
        };
        let had_problem = self.vectors.problem().is_some();
        let outcome = self.vectors.store(id, go_on).await?;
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

/// One file to bring up to date.
struct Job<S> {
    importer: Importer<S>,
    signature: Signature,
    /// The path and row of a stored file this one seems to be, renamed.
    renamed_from: Option<(String, Uuid)>,
    file: Wanted,
}

impl<S: Storage + Send + Sync + 'static> Job<S> {
    /// The files whose rows it changes.
    fn paths(&self) -> Vec<String> {
        let from = self.renamed_from.iter().map(|(from, _)| from.clone());
        from.chain([self.file.path.clone()]).collect()
    }

    async fn run(self, root: Arc<Root>, forgotten: Arc<Forgotten>) -> anyhow::Result<Done> {
        if let Some((from, id)) = self.renamed_from {
            let (at, old, inode) = (root.clone(), from.clone(), self.signature.inode);
            let left = tokio::task::spawn_blocking(move || at.look(&old)).await?;
            // Still there under one name: the volume ignores case and this is
            // the same name written differently. When it cannot be told whether
            // the old name is still there, this is a file of its own.
            let renamed = left
                .is_ok_and(|left| left.is_none_or(|(now, names)| now.inode == inode && names == 1));
            if renamed {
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

/// Wait for `wait` after a failure, or until someone asks for a look or for the
/// task to end.
async fn until_retry(inbox: &mut Inbox, wait: Duration) {
    tokio::select! {
        () = inbox.until_asked() => {}
        () = tokio::time::sleep(wait) => {}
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

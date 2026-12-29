//! Bringing what is stored for one file in line with the file.
//!
//! The order of writes is what makes a crash harmless (see
//! [`crate::folder_monitor`]): new passages, then the file row, then the
//! deletes. Every step can be repeated.
//!
//! A log is read in parts and steps: see [`super::logs`].

use std::collections::HashSet;
use std::io::Read as _;
use std::sync::Arc;

use futures_util::future::try_join_all;
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::Partitions;
use super::ledger::{FileRow, FileState, Ledger, Placed, part_id, passage_row};
use super::logs::{LogReader, Part, STEP_PARTS, Unfinished};
use super::secrets;
use super::select::{Kind, MAX_DOCUMENT_BYTES};
use super::suppress::Forgotten;
use super::text::{self, Passage, READER_VERSION};
use super::walk::{Root, Signature};
use crate::storage::Storage;
use crate::types::TenantContext;

/// How often a file that changes while it is read is read again at once. The
/// version read last is stored either way, and the change is seen later.
const READ_ATTEMPTS: usize = 3;
/// Passage writes in flight for one folder.
const WRITES_AT_ONCE: usize = 16;

/// What became of one file.
#[derive(Debug)]
pub enum Imported {
    /// What is stored now, how many passages it has, and whether its text
    /// changed.
    Row {
        row: Box<FileRow>,
        passages: u64,
        changed: bool,
    },
    /// A log of which one step is done.
    Partly {
        /// Its row, if that changed, and how many passages it has now.
        row: Option<(Box<FileRow>, u64)>,
        changed: bool,
        rest: Box<Unfinished>,
    },
    /// It is not there any more, or is not a file fmem reads.
    Gone,
    /// It could not be read now. What is stored for it stays.
    Unreadable(String),
}

/// Reads files of one folder into the database.
#[derive(Debug)]
pub struct Importer<S> {
    storage: Arc<S>,
    ctx: TenantContext,
    folder: Uuid,
    partitions: Partitions,
    writes: Arc<Semaphore>,
}

impl<S> Clone for Importer<S> {
    fn clone(&self) -> Self {
        Self {
            storage: self.storage.clone(),
            ctx: self.ctx.clone(),
            folder: self.folder,
            partitions: self.partitions,
            writes: self.writes.clone(),
        }
    }
}

/// One file to import.
#[derive(Debug, Clone)]
pub struct Wanted {
    pub path: String,
    pub kind: Kind,
    /// Its row, when it has one.
    pub known: Option<Uuid>,
    /// Read all of it, also the finished parts of a log.
    pub whole: bool,
    /// Compare the finished parts of a log with the file.
    pub compare: bool,
}

impl<S: Storage + Send + Sync + 'static> Importer<S> {
    #[must_use]
    pub fn new(storage: Arc<S>, ctx: TenantContext, folder: Uuid) -> Self {
        Self {
            partitions: Partitions::of(ctx.tenant_id, folder),
            storage,
            ctx,
            folder,
            writes: Arc::new(Semaphore::new(WRITES_AT_ONCE)),
        }
    }

    #[must_use]
    pub fn ledger(&self) -> Ledger<'_, S> {
        Ledger {
            storage: &self.storage,
            ctx: &self.ctx,
            files: self.partitions.files,
        }
    }

    /// Read `file` and store its text in place of what was stored for it.
    ///
    /// # Errors
    ///
    /// The database failed. Repeating the import finishes it.
    pub async fn import(
        &self,
        root: Arc<Root>,
        forgotten: Arc<Forgotten>,
        file: Wanted,
    ) -> anyhow::Result<Imported> {
        let before = match file.known {
            Some(id) => self.ledger().get(id).await?,
            None => None,
        };
        let id = before.as_ref().map_or_else(Uuid::new_v4, |row| row.id);
        if file.kind == Kind::Log {
            let seen = before.as_ref().map(|row| row.signature).unwrap_or_default();
            let sealed = before.as_ref().and_then(|row| row.sealed.clone());
            let log = Unfinished::new(file, seen, sealed);
            return self.log_step(root, forgotten, log, id, before).await;
        }
        let (path, rules) = (file.path.clone(), forgotten.clone());
        let read = tokio::task::spawn_blocking(move || {
            read_document(&root, &path).map(|read| read.cut(id, file.kind, &rules))
        })
        .await?;
        let read = match read {
            Ok(read) => read,
            Err(outcome) => return Ok(outcome),
        };
        let row = FileRow {
            id,
            path: file.path,
            state: if read.passages.is_some() {
                FileState::Stored
            } else {
                FileState::NotText
            },
            kind: file.kind,
            signature: read.signature,
            reader: READER_VERSION,
            passages: Vec::new(),
            stale: Vec::new(),
            vectors: None,
            redacted: read.redacted,
            sealed: None,
            part_of: None,
        };
        let was_log = before.as_ref().and_then(|row| row.sealed.clone());
        let passages = read.passages.unwrap_or_default();
        let (row, changed) = self.store(row, before, passages, &forgotten).await?;
        if let Some(sealed) = &was_log {
            self.remove_parts(id, 0, sealed.parts + 1).await?;
        }
        Ok(Imported::Row {
            passages: row.passages.len() as u64,
            changed: changed || was_log.is_some(),
            row: Box::new(row),
        })
    }

    /// Make `passages` the text of `row`, which replaces `before`.
    async fn store(
        &self,
        mut row: FileRow,
        before: Option<FileRow>,
        passages: Vec<Passage>,
        forgotten: &Forgotten,
    ) -> anyhow::Result<(FileRow, bool)> {
        let had: HashSet<Uuid> = before
            .iter()
            .flat_map(|before| before.passages.iter().map(|p| p.0))
            .collect();
        let has: HashSet<Uuid> = passages.iter().map(|p| p.id).collect();
        let fresh: Vec<&Passage> = passages
            .iter()
            .filter(|p| !had.contains(&p.id) || forgotten.restored.contains(&p.id))
            .collect();
        let (owner, changed) = (row.id, !fresh.is_empty() || had != has);
        try_join_all(fresh.iter().map(|p| self.put_passage(owner, p))).await?;

        if fresh.is_empty() {
            row.vectors = before.as_ref().and_then(|before| before.vectors.clone());
        }
        row.passages = passages
            .iter()
            .map(|p| Placed(p.id, p.first_line, p.last_line))
            .collect();
        let leftover = before
            .iter()
            .flat_map(|before| before.stale.iter().copied());
        row.stale = leftover
            .chain(had.iter().copied())
            .filter(|id| !has.contains(id))
            .collect();
        if before.as_ref() != Some(&row) {
            self.ledger().put(&row).await?;
        }
        if !row.stale.is_empty() {
            self.delete_passages(&row.stale).await?;
            row.stale.clear();
            self.ledger().put(&row).await?;
        }
        Ok((row, changed))
    }

    async fn put_passage(&self, owner: Uuid, passage: &Passage) -> anyhow::Result<()> {
        let row = passage_row(self.partitions.passages, self.folder, owner, passage)?;
        let _permit = self.writes.acquire().await?;
        self.storage.folder_row_put(&self.ctx, &row, true).await
    }

    pub(super) async fn delete_passages(&self, ids: &[Uuid]) -> anyhow::Result<()> {
        try_join_all(ids.iter().map(|id| self.delete_passage(*id))).await?;
        Ok(())
    }

    async fn delete_passage(&self, id: Uuid) -> anyhow::Result<()> {
        let _permit = self.writes.acquire().await?;
        self.storage
            .folder_row_delete(&self.ctx, self.partitions.passages, id, true)
            .await
    }

    /// Do the next step on a log that [`Imported::Partly`] was returned for.
    ///
    /// # Errors
    ///
    /// The database failed. Importing the log again finishes it.
    pub async fn go_on(
        &self,
        root: Arc<Root>,
        forgotten: Arc<Forgotten>,
        log: Unfinished,
    ) -> anyhow::Result<Imported> {
        let before = match log.file.known {
            Some(id) => self.ledger().get(id).await?,
            None => None,
        };
        match before.as_ref().map(|row| row.id) {
            Some(id) => self.log_step(root, forgotten, log, id, before).await,
            None => Ok(Imported::Gone),
        }
    }

    async fn log_step(
        &self,
        root: Arc<Root>,
        forgotten: Arc<Forgotten>,
        log: Unfinished,
        id: Uuid,
        before: Option<FileRow>,
    ) -> anyhow::Result<Imported> {
        let file = Wanted {
            known: Some(id),
            ..log.file.clone()
        };
        let opened = tokio::task::spawn_blocking(move || {
            let mut log = LogReader::open(&root, log)?;
            let compared = log.compare().map_err(|e| unread(&e))?;
            Ok((log, compared))
        });
        let log = match opened.await? {
            Ok((log, true)) => log,
            Ok((log, false)) => {
                return Ok(Imported::Partly {
                    row: None,
                    changed: false,
                    rest: Box::new(log.rest(file)),
                });
            }
            Err(outcome) => return Ok(outcome),
        };
        let mut row = log_row(id, file.path.clone(), log.signature);
        let (log, read) = self.read_parts(log, &mut row, &forgotten).await?;
        let mut read = match read {
            Ok(read) => read,
            Err(problem) => return Ok(Imported::Unreadable(problem)),
        };
        row.sealed = Some(log.sealed.clone());
        read.changed |= self.commit_log(&mut row, before, read.ended).await?;
        let (row, passages, changed) = (Box::new(row), read.passages, read.changed);
        if !read.ended {
            return Ok(Imported::Partly {
                row: Some((row, passages)),
                changed,
                rest: Box::new(log.rest(file)),
            });
        }
        let parts = match row.state {
            FileState::NotText => 0,
            _ => log.sealed.parts + 1,
        };
        self.remove_parts(id, parts, parts).await?;
        Ok(Imported::Row {
            row,
            passages,
            changed,
        })
    }

    /// Store the row of a log in place of `before`. Unless it was read to its
    /// end (`ended`) the row only makes the finished parts visible, and is the
    /// place to go on from after a crash. Returns whether it was a document
    /// before, whose passages are deleted.
    async fn commit_log(
        &self,
        row: &mut FileRow,
        before: Option<FileRow>,
        ended: bool,
    ) -> anyhow::Result<bool> {
        if !ended {
            // No file has this signature, so the log does not pass for read.
            row.signature = Signature::default();
        }
        if before.as_ref() != Some(row) {
            self.ledger().put(row).await?;
        }
        let Some(before) = before.filter(|row| !row.passages.is_empty()) else {
            return Ok(false);
        };
        let ids: Vec<Uuid> = before.passages.iter().map(|p| p.0).collect();
        self.delete_passages(&ids).await?;
        Ok(true)
    }

    /// Store the next parts of `log`, whose row is `row`. The inner error says
    /// why the log cannot be read now.
    async fn read_parts(
        &self,
        mut log: LogReader,
        row: &mut FileRow,
        forgotten: &Arc<Forgotten>,
    ) -> anyhow::Result<(LogReader, Result<ReadLog, String>)> {
        let mut read = ReadLog::default();
        for _ in 0..STEP_PARTS {
            let (id, rules) = (row.id, forgotten.clone());
            let next = tokio::task::spawn_blocking(move || {
                let part = log.read_part(id, &rules);
                (log, part)
            });
            let part;
            (log, part) = next.await?;
            let part = match part {
                Ok(Some(part)) => part,
                Ok(None) => {
                    row.state = FileState::NotText;
                    (read.changed, read.ended) = (true, true);
                    return Ok((log, Ok(read)));
                }
                Err(e) => return Ok((log, Err(e.to_string()))),
            };
            let (stored, changed) = self.store_part(row, &part, forgotten).await?;
            row.redacted = log.sealed.redacted + part.redacted;
            read.changed |= changed;
            read.passages = log.sealed.passages + stored;
            if !part.finished {
                read.ended = true;
                break;
            }
            log.finish(part, stored);
        }
        Ok((log, Ok(read)))
    }

    async fn store_part(
        &self,
        log: &FileRow,
        part: &Part,
        forgotten: &Forgotten,
    ) -> anyhow::Result<(u64, bool)> {
        let id = part_id(log.id, part.number);
        let before = self.ledger().get(id).await?;
        let row = FileRow {
            id,
            path: String::new(),
            state: FileState::Stored,
            redacted: part.redacted,
            part_of: Some((log.id, part.number)),
            ..log.clone()
        };
        let (row, changed) = self
            .store(row, before, part.passages.clone(), forgotten)
            .await?;
        Ok((row.passages.len() as u64, changed))
    }

    /// Delete the parts of the log `file` from number `first` to `end`, and
    /// those that follow: reading a log again may have left more than its row
    /// says.
    pub(super) async fn remove_parts(
        &self,
        file: Uuid,
        first: u32,
        end: u32,
    ) -> anyhow::Result<()> {
        for number in first.. {
            if !self.remove_row(part_id(file, number)).await? && number >= end {
                break;
            }
        }
        Ok(())
    }

    /// Delete everything stored for the file `id`.
    ///
    /// # Errors
    ///
    /// The database failed. Repeating the call finishes it.
    pub async fn remove(&self, id: Uuid) -> anyhow::Result<()> {
        let Some(mut row) = self.ledger().get(id).await? else {
            return Ok(());
        };
        if let Some(end) = row.sealed.as_ref().map(|sealed| sealed.parts + 1) {
            row.state = FileState::Removing;
            self.ledger().put(&row).await?;
            self.remove_parts(id, 0, end).await?;
        }
        self.remove_row(id).await?;
        Ok(())
    }

    /// Delete a row and its passages. Returns whether it was there.
    async fn remove_row(&self, id: Uuid) -> anyhow::Result<bool> {
        let Some(mut row) = self.ledger().get(id).await? else {
            return Ok(false);
        };
        row.stale.extend(row.passages.drain(..).map(|p| p.0));
        if !row.stale.is_empty() {
            // First, so that a crash in between leaves a row that says so, not
            // one that lists passages that are gone.
            row.state = FileState::Removing;
            self.ledger().put(&row).await?;
            self.delete_passages(&row.stale).await?;
        }
        self.ledger().delete(id).await?;
        Ok(true)
    }

    /// Record that the file `id` is now at `path`. Its text stays as it is.
    ///
    /// # Errors
    ///
    /// The database failed, or the row is gone.
    pub async fn rename(&self, id: Uuid, path: &str, signature: Signature) -> anyhow::Result<()> {
        let mut row = self
            .ledger()
            .get(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("no row for the renamed file {path}"))?;
        path.clone_into(&mut row.path);
        row.signature = signature;
        self.ledger().put(&row).await
    }
}

/// The row of a log of which nothing is stored yet.
fn log_row(id: Uuid, path: String, signature: Signature) -> FileRow {
    FileRow {
        id,
        path,
        state: FileState::Stored,
        kind: Kind::Log,
        signature,
        reader: READER_VERSION,
        passages: Vec::new(),
        stale: Vec::new(),
        vectors: None,
        redacted: 0,
        sealed: None,
        part_of: None,
    }
}

/// What one step on a log led to.
#[derive(Default)]
struct ReadLog {
    /// Passages in the log up to where the step ended.
    passages: u64,
    changed: bool,
    /// It was read to its end.
    ended: bool,
}

/// A document's bytes.
struct Document {
    signature: Signature,
    bytes: Vec<u8>,
}

/// A document's passages; `None` when it is not text.
struct Cut {
    signature: Signature,
    passages: Option<Vec<Passage>>,
    redacted: u32,
}

impl Document {
    fn cut(self, file: Uuid, kind: Kind, forgotten: &Forgotten) -> Cut {
        let mut cut = Cut {
            signature: self.signature,
            passages: None,
            redacted: 0,
        };
        if let Some(text) = text::decode(&self.bytes) {
            let (text, redacted) = secrets::redact(&text, kind);
            cut.redacted = redacted;
            cut.passages = Some(text::cut(&text, kind, file, 1, &forgotten.units));
        }
        cut
    }
}

pub(super) fn unread(error: &std::io::Error) -> Imported {
    match error.raw_os_error() {
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP | libc::EISDIR) => Imported::Gone,
        _ if error.kind() == std::io::ErrorKind::NotFound => Imported::Gone,
        _ => Imported::Unreadable(error.to_string()),
    }
}

fn read_document(root: &Root, path: &str) -> Result<Document, Imported> {
    let mut attempts = READ_ATTEMPTS;
    loop {
        attempts -= 1;
        let (file, signature) = root.open_file(path).map_err(|e| unread(&e))?;
        let mut bytes = Vec::with_capacity(usize::try_from(signature.size).unwrap_or(0));
        file.take(MAX_DOCUMENT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| unread(&e))?;
        if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
            // It grew since it was listed. The next check says why it is out.
            return Err(Imported::Gone);
        }
        // Compared with the path, not the open file: an editor that saves by
        // replacing the file leaves the open one unchanged.
        let unchanged = root
            .look(path)
            .is_ok_and(|now| now.is_some_and(|(now, _)| now == signature));
        if unchanged || attempts == 0 {
            return Ok(Document { signature, bytes });
        }
    }
}

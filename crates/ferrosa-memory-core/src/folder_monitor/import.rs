//! Bringing what is stored for one file in line with the file.
//!
//! The order of writes is what makes a crash harmless (see
//! [`crate::folder_monitor`]): new passages, then the file row, then the
//! deletes. Every step can be repeated.
//!
//! A log is read in parts of [`PART_BYTES`]. A part followed by more text is
//! finished: it is not read again, so an append costs one part however long
//! the log is. Its first bytes and those before the open part are compared with what was there
//! ([`Sealed::seam`]); when they differ the log was replaced or cut short, and
//! it is read from its start.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::sync::Arc;

use futures_util::future::try_join_all;
use sha2::{Digest as _, Sha256};
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::Partitions;
use super::ledger::{FileRow, FileState, Ledger, Placed, Sealed, part_id, passage_row};
use super::select::{Kind, MAX_DOCUMENT_BYTES};
use super::suppress::Forgotten;
use super::text::{self, Passage, READER_VERSION};
use super::walk::{Root, Signature};
use crate::storage::Storage;
use crate::types::TenantContext;

/// How much of a log is one part. Tests that crash at every write use small
/// parts to have few of them.
pub const PART_BYTES: u64 = if cfg!(test) { 16 } else { 256 } * 1024;
const SEAM_BYTES: u64 = 512;
/// Finished parts between two writes of a log's own row while it is read.
const CHECKPOINT_PARTS: u32 = 16;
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
            return self.import_log(root, forgotten, file, id, before).await;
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
        let parts = before
            .as_ref()
            .and_then(|row| row.sealed.as_ref())
            .map_or(0, |sealed| sealed.parts + 1);
        let passages = read.passages.unwrap_or_default();
        let (row, changed) = self.store(row, before, passages, &forgotten).await?;
        // It was a log before it was given another name.
        self.remove_parts(id, 0..parts).await?;
        Ok(Imported::Row {
            passages: row.passages.len() as u64,
            changed: changed || parts > 0,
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

    async fn import_log(
        &self,
        root: Arc<Root>,
        forgotten: Arc<Forgotten>,
        file: Wanted,
        id: Uuid,
        before: Option<FileRow>,
    ) -> anyhow::Result<Imported> {
        let known = before.as_ref().and_then(|row| row.sealed.clone());
        let old_parts = known.as_ref().map_or(0, |sealed| sealed.parts + 1);
        let resume = known.filter(|_| !file.whole).unwrap_or_default();
        let path = file.path.clone();
        let opened = tokio::task::spawn_blocking(move || LogReader::open(&root, &path, resume));
        let log = match opened.await? {
            Ok(log) => log,
            Err(outcome) => return Ok(outcome),
        };
        let mut row = FileRow {
            id,
            path: file.path,
            state: FileState::Stored,
            kind: Kind::Log,
            signature: log.signature,
            reader: READER_VERSION,
            passages: Vec::new(),
            stale: Vec::new(),
            vectors: None,
            redacted: 0,
            sealed: None,
            part_of: None,
        };
        let read = match self.read_parts(log, &mut row, &forgotten).await? {
            Ok(read) => read,
            Err(problem) => return Ok(Imported::Unreadable(problem)),
        };
        let mut changed = read.changed;
        let parts = match row.state {
            FileState::NotText => 0,
            _ => read.sealed.parts + 1,
        };
        row.sealed = Some(read.sealed);
        if before.as_ref() != Some(&row) {
            self.ledger().put(&row).await?;
        }
        if let Some(before) = before.filter(|row| !row.passages.is_empty()) {
            // It was a document before it was given another name.
            let ids: Vec<Uuid> = before.passages.iter().map(|p| p.0).collect();
            self.delete_passages(&ids).await?;
            changed = true;
        }
        self.remove_parts(id, parts..old_parts).await?;
        Ok(Imported::Row {
            passages: read.passages,
            row: Box::new(row),
            changed,
        })
    }

    /// Store the parts of `log`, whose row is `row`, from where it stands to
    /// its end. The inner error says why the log cannot be read now.
    async fn read_parts(
        &self,
        mut log: LogReader,
        row: &mut FileRow,
        forgotten: &Arc<Forgotten>,
    ) -> anyhow::Result<Result<ReadLog, String>> {
        loop {
            let (id, rules) = (row.id, forgotten.clone());
            let read = tokio::task::spawn_blocking(move || log.next_part(id, &rules));
            let part;
            (log, part) = read.await?;
            let part = match part {
                Ok(Some(part)) => part,
                Ok(None) => {
                    row.state = FileState::NotText;
                    return Ok(Ok(ReadLog {
                        sealed: log.sealed,
                        passages: 0,
                        changed: true,
                    }));
                }
                Err(e) => return Ok(Err(e.to_string())),
            };
            let (stored, changed) = self.store_part(row, &part, forgotten).await?;
            row.redacted = log.sealed.redacted + part.redacted;
            if !part.finished {
                return Ok(Ok(ReadLog {
                    passages: log.sealed.passages + stored,
                    sealed: log.sealed,
                    changed,
                }));
            }
            log.finish(&part, stored);
            if part.number.is_multiple_of(CHECKPOINT_PARTS) {
                self.checkpoint(row, &log.sealed).await?;
            }
        }
    }

    /// Make the finished parts of a long log visible, and the place to go on
    /// from after a crash. The signature is one no file has, so that the log
    /// does not pass for read.
    async fn checkpoint(&self, log: &FileRow, sealed: &Sealed) -> anyhow::Result<()> {
        let row = FileRow {
            signature: Signature::default(),
            sealed: Some(sealed.clone()),
            ..log.clone()
        };
        self.ledger().put(&row).await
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

    pub(super) async fn remove_parts(
        &self,
        file: Uuid,
        numbers: std::ops::Range<u32>,
    ) -> anyhow::Result<()> {
        for number in numbers {
            self.remove_row(part_id(file, number)).await?;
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
        if let Some(parts) = row.sealed.as_ref().map(|sealed| sealed.parts + 1) {
            row.state = FileState::Removing;
            self.ledger().put(&row).await?;
            self.remove_parts(id, 0..parts).await?;
        }
        self.remove_row(id).await
    }

    async fn remove_row(&self, id: Uuid) -> anyhow::Result<()> {
        let Some(mut row) = self.ledger().get(id).await? else {
            return Ok(());
        };
        row.stale.extend(row.passages.drain(..).map(|p| p.0));
        if !row.stale.is_empty() {
            // First, so that a crash in between leaves a row that says so, not
            // one that lists passages that are gone.
            row.state = FileState::Removing;
            self.ledger().put(&row).await?;
            self.delete_passages(&row.stale).await?;
        }
        self.ledger().delete(id).await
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

/// How reading a log to its end went.
struct ReadLog {
    sealed: Sealed,
    passages: u64,
    changed: bool,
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
            let (text, redacted) = text::redact(&text, kind);
            cut.redacted = redacted;
            cut.passages = Some(text::cut(&text, kind, file, 1, &forgotten.units));
        }
        cut
    }
}

fn unread(error: &std::io::Error) -> Imported {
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

struct LogReader {
    file: File,
    signature: Signature,
    sealed: Sealed,
}

struct Part {
    number: u32,
    bytes: u64,
    lines: u32,
    passages: Vec<Passage>,
    redacted: u32,
    seam: String,
    /// More text follows, so this part will not change any more.
    finished: bool,
}

impl LogReader {
    /// Open the log to go on after `sealed`, or at its start when the bytes
    /// there are not the ones that were read.
    fn open(root: &Root, path: &str, sealed: Sealed) -> Result<Self, Imported> {
        let (mut file, signature) = root.open_file(path).map_err(|e| unread(&e))?;
        let same = sealed.bytes <= signature.size
            && seam(&mut file, sealed.bytes).map_err(|e| unread(&e))? == sealed.seam;
        Ok(Self {
            file,
            signature,
            sealed: if same { sealed } else { Sealed::default() },
        })
    }

    /// Read and cut the part after the finished ones; `None` when the log does
    /// not hold text.
    fn next_part(
        mut self,
        file: Uuid,
        forgotten: &Forgotten,
    ) -> (Self, std::io::Result<Option<Part>>) {
        let part = self.read_part(file, forgotten);
        (self, part)
    }

    fn read_part(&mut self, file: Uuid, forgotten: &Forgotten) -> std::io::Result<Option<Part>> {
        self.file.seek(SeekFrom::Start(self.sealed.bytes))?;
        let mut bytes = Vec::new();
        (&self.file).take(PART_BYTES + 1).read_to_end(&mut bytes)?;
        let finished = bytes.len() as u64 > PART_BYTES;
        if finished {
            let window = &bytes[..bytes.len() - 1];
            let end = window.iter().rposition(|b| *b == b'\n');
            // Without a line end the cut is as good anywhere.
            let end = end.map_or(window.len(), |at| at + 1);
            bytes.truncate(end);
        }
        let sample = &bytes[..bytes.len().min(8192)];
        if self.sealed.parts == 0 && sample.contains(&0) {
            return Ok(None);
        }
        // Logs do hold a torn character or a hole now and then; that must not
        // hide the rest.
        let text = String::from_utf8_lossy(&bytes)
            .replace('\0', "")
            .replace("\r\n", "\n");
        let (text, redacted) = text::redact(&text, Kind::Log);
        let id = part_id(file, self.sealed.parts);
        let first_line = self.sealed.lines + 1;
        let end = self.sealed.bytes + bytes.len() as u64;
        Ok(Some(Part {
            number: self.sealed.parts,
            bytes: bytes.len() as u64,
            lines: u32::try_from(bytes.iter().filter(|b| **b == b'\n').count()).unwrap_or(u32::MAX),
            passages: text::cut(&text, Kind::Log, id, first_line, &forgotten.units),
            redacted,
            seam: seam(&mut self.file, end)?,
            finished,
        }))
    }

    fn finish(&mut self, part: &Part, passages: u64) {
        self.sealed.parts += 1;
        self.sealed.bytes += part.bytes;
        self.sealed.lines = self.sealed.lines.saturating_add(part.lines);
        self.sealed.passages += passages;
        self.sealed.redacted += part.redacted;
        self.sealed.seam.clone_from(&part.seam);
    }
}

/// Hash of the first bytes and of those before `end`; empty at the start of the
/// file.
fn seam(file: &mut File, end: u64) -> std::io::Result<String> {
    if end == 0 {
        return Ok(String::new());
    }
    let mut bytes = Vec::new();
    for start in [0, end.saturating_sub(SEAM_BYTES)] {
        file.seek(SeekFrom::Start(start))?;
        file.take(SEAM_BYTES.min(end)).read_to_end(&mut bytes)?;
    }
    Ok(hex::encode(Sha256::digest(&bytes)))
}

//! The rows stored for a monitored folder, and their form in the database.
//!
//! See the table in [`crate::folder_monitor`]. All of them are
//! `document_chunks` rows; what does not fit a column of its own is in
//! `metadata` as JSON.

use std::collections::BTreeMap;

use anyhow::Context as _;
use jiff::Timestamp;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;

use super::select::{Kind, Skip};
use super::text::{Passage, UnitKey};
use super::walk::Signature;
use crate::storage::Storage;
use crate::types::{DocumentChunk, TenantContext};

/// `semantic_kind` of a passage of a monitored file.
pub const PASSAGE: &str = "folder_passage";
const FILE: &str = "folder_file";
const FOLDER: &str = "folder";
pub(super) const FORGOTTEN: &str = "folder_forgotten";

/// Whether a file's text is in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileState {
    Stored,
    /// Its bytes are not text. Kept so that it is not opened on every check.
    NotText,
    /// Its passages are being deleted, and then this row.
    Removing,
}

/// A passage of a file and the lines it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed(pub Uuid, pub u32, pub u32);

/// How far a log has been cut into finished parts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Sealed {
    pub parts: u32,
    pub bytes: u64,
    pub lines: u32,
    /// Hash of the log's first bytes and of the last ones before `bytes`. When
    /// it differs the log was replaced, not appended to.
    pub seam: String,
    /// Digest of everything in the finished parts.
    pub digest: String,
    /// The log grew since the finished parts were last compared with `digest`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified: bool,
    /// Passages in the finished parts.
    pub passages: u64,
    /// Secrets removed from the finished parts.
    pub redacted: u32,
    /// How many parts, from the first, have vectors, and of which recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectored: Option<(u32, String)>,
}

/// One file, or one part of a log.
///
/// A log has a file row without passages and one row per part: `sealed.parts`
/// finished ones, which an append does not read again, and one open part after
/// them ([`super::logs`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRow {
    #[serde(skip)]
    pub id: Uuid,
    /// From the folder, with `/` between names. Empty for a part.
    pub path: String,
    pub state: FileState,
    pub kind: Kind,
    pub signature: Signature,
    /// The [`super::text::READER_VERSION`] that cut it.
    pub reader: u32,
    /// The file's text, in order. The only passages of it that exist for a
    /// reader.
    pub passages: Vec<Placed>,
    /// Passages it had before, not deleted yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stale: Vec<Uuid>,
    /// The embedding recipe all of its passages have vectors of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vectors: Option<String>,
    /// Secrets removed from the text.
    #[serde(default)]
    pub redacted: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed: Option<Sealed>,
    /// For a part: the row of its log, and its number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_of: Option<(Uuid, u32)>,
}

/// The row id of part `number` of the log `file`.
#[must_use]
pub fn part_id(file: Uuid, number: u32) -> Uuid {
    Uuid::new_v5(&file, format!("part:{number}").as_bytes())
}

/// What a folder's task is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderState {
    Checking,
    UpToDate,
    Paused,
    /// The folder cannot be read. What is stored stays and is searched.
    Unavailable,
    /// The last check failed and is tried again. What is stored stays and is
    /// searched.
    Failing,
    Removing,
}

/// One folder of a tenant, as `folders` lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderRow {
    #[serde(skip)]
    pub id: Uuid,
    pub label: String,
    pub path: String,
    #[serde(default)]
    pub files_pattern: Vec<String>,
    pub state: FolderState,
    pub files: u64,
    pub passages: u64,
    /// Files whose passages do not have vectors yet: found by their words, not
    /// by their meaning.
    pub waiting_for_vectors: u64,
    pub redacted: u64,
    /// Entries not read, by reason.
    #[serde(default)]
    pub skipped: BTreeMap<Skip, u64>,
    /// A few of them, for `folders` to show.
    #[serde(default)]
    pub skipped_examples: Vec<(String, Skip)>,
    #[serde(default)]
    pub problem: Option<String>,
    #[serde(default)]
    pub vector_problem: Option<String>,
    /// Changes are found by a regular check only, not as they happen.
    #[serde(default)]
    pub polled: bool,
    /// When the last check that ended began. A command that asked for a check
    /// waits until this is later than its request.
    pub last_check: Option<Timestamp>,
    pub last_change: Option<Timestamp>,
    /// The folder's own inode, to tell it from another folder at its path.
    #[serde(default)]
    pub inode: u64,
    /// A check began and did not end: passages may exist that no file lists.
    #[serde(default)]
    pub interrupted: bool,
    /// The forgotten passages every file was last cut with.
    #[serde(default)]
    pub forgotten: String,
}

impl FolderRow {
    #[must_use]
    pub fn new(id: Uuid, label: String, path: String, files_pattern: Vec<String>) -> Self {
        Self {
            id,
            label,
            path,
            files_pattern,
            state: FolderState::Checking,
            files: 0,
            passages: 0,
            waiting_for_vectors: 0,
            redacted: 0,
            skipped: BTreeMap::new(),
            skipped_examples: Vec::new(),
            problem: None,
            vector_problem: None,
            polled: false,
            last_check: None,
            last_change: None,
            inode: 0,
            interrupted: false,
            forgotten: String::new(),
        }
    }
}

/// What a passage row carries beside its text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassageMeta {
    pub folder: Uuid,
    /// Keys of its units, for forgetting it.
    pub units: Vec<UnitKey>,
    /// The embedding recipe its vector was made with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
}

/// An empty row with the given place and `metadata`.
pub(super) fn blank(
    partition: Uuid,
    id: Uuid,
    kind: &str,
    metadata: &impl Serialize,
) -> anyhow::Result<DocumentChunk> {
    let now = Timestamp::now();
    Ok(DocumentChunk {
        tenant_id: Uuid::nil(),
        session_id: partition,
        document_id: id,
        chunk_id: id,
        ordinal: 0,
        source_doc_id: String::new(),
        title: String::new(),
        section_path: String::new(),
        semantic_kind: kind.to_owned(),
        content: String::new(),
        bm25_text: String::new(),
        chunk_embedding: None,
        token_count: 0,
        content_hash: String::new(),
        prev_chunk_id: None,
        next_chunk_id: None,
        overlap_from_prev: false,
        overlap_to_next: false,
        metadata: serde_json::to_value(metadata)?,
        created_at: now,
        updated_at: now,
    })
}

pub(super) fn decode<T: DeserializeOwned>(row: &DocumentChunk, kind: &str) -> anyhow::Result<T> {
    anyhow::ensure!(
        row.semantic_kind == kind,
        "row {} is a {:?}, not a {kind:?}",
        row.chunk_id,
        row.semantic_kind
    );
    T::deserialize(&row.metadata).with_context(|| format!("reading {kind} row {}", row.chunk_id))
}

/// The row of `passage`, which belongs to the file or part `owner`.
///
/// # Errors
///
/// Its metadata cannot be written as JSON.
pub fn passage_row(
    partition: Uuid,
    folder: Uuid,
    owner: Uuid,
    passage: &Passage,
) -> anyhow::Result<DocumentChunk> {
    let meta = PassageMeta {
        folder,
        units: passage.units.clone(),
        recipe: None,
    };
    let bm25_text = if passage.section.is_empty() {
        passage.text.clone()
    } else {
        format!("{}\n{}", passage.section, passage.text)
    };
    Ok(DocumentChunk {
        document_id: owner,
        section_path: passage.section.clone(),
        token_count: i32::try_from(passage.text.split_whitespace().count()).unwrap_or(i32::MAX),
        content: passage.text.clone(),
        bm25_text,
        ..blank(partition, passage.id, PASSAGE, &meta)?
    })
}

/// What the metadata of a passage row says, or `None` when `row` is not a
/// passage of a monitored file.
#[must_use]
pub fn passage_meta(row: &DocumentChunk) -> Option<PassageMeta> {
    decode(row, PASSAGE).ok()
}

/// A path as words to search: the names, and the words inside `camelCase`.
pub(super) fn path_words(path: &str) -> String {
    let mut words = String::with_capacity(path.len() * 2);
    let mut lower = false;
    for c in path.chars() {
        if c.is_uppercase() && lower {
            words.push(' ');
        }
        lower = c.is_lowercase();
        words.push(c);
    }
    if words == path {
        words
    } else {
        format!("{path} {words}")
    }
}

/// Reads and writes the rows of one folder.
#[derive(Debug)]
pub struct Ledger<'a, S: ?Sized> {
    pub storage: &'a S,
    pub ctx: &'a TenantContext,
    pub files: Uuid,
}

impl<S: Storage + ?Sized> Ledger<'_, S> {
    /// # Errors
    ///
    /// The database refused the write.
    pub async fn put(&self, file: &FileRow) -> anyhow::Result<()> {
        let mut row = blank(self.files, file.id, FILE, file)?;
        // Only a file that is in memory is found by its name.
        if file.state == FileState::Stored {
            row.title = file.path.rsplit('/').next().unwrap_or_default().to_owned();
            row.bm25_text = path_words(&file.path);
        }
        self.storage.folder_row_put(self.ctx, &row, false).await
    }

    /// # Errors
    ///
    /// The database could not be read, or holds something else under `id`.
    pub async fn get(&self, id: Uuid) -> anyhow::Result<Option<FileRow>> {
        self.storage
            .document_chunk_get(self.ctx, self.files, id)
            .await?
            .map(|row| file_row(&row))
            .transpose()
    }

    /// # Errors
    ///
    /// The database refused the delete.
    pub async fn delete(&self, id: Uuid) -> anyhow::Result<()> {
        self.storage
            .folder_row_delete(self.ctx, self.files, id, false)
            .await
    }
}

/// # Errors
///
/// `row` is not a file row.
pub fn file_row(row: &DocumentChunk) -> anyhow::Result<FileRow> {
    let mut file: FileRow = decode(row, FILE)?;
    file.id = row.chunk_id;
    Ok(file)
}

/// # Errors
///
/// The database refused the write.
pub async fn put_folder(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    folder: &FolderRow,
) -> anyhow::Result<()> {
    let mut row = blank(
        super::folders_partition(ctx.tenant_id),
        folder.id,
        FOLDER,
        folder,
    )?;
    row.title = folder.label.clone();
    storage.folder_row_put(ctx, &row, false).await
}

/// # Errors
///
/// The database could not be read, or holds something else under `id`.
pub async fn get_folder(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    id: Uuid,
) -> anyhow::Result<Option<FolderRow>> {
    storage
        .document_chunk_get(ctx, super::folders_partition(ctx.tenant_id), id)
        .await?
        .map(|row| folder_row(&row))
        .transpose()
}

/// Every folder of the tenant. There are at most a few per installation.
///
/// # Errors
///
/// The database could not be read.
pub async fn list_folders(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
) -> anyhow::Result<Vec<FolderRow>> {
    let mut folders = Vec::new();
    let mut cursor = None;
    loop {
        let page = storage
            .folder_rows_page(ctx, super::folders_partition(ctx.tenant_id), cursor)
            .await?;
        for row in &page.rows {
            folders.push(folder_row(row)?);
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    folders.sort_by(|a, b| (&a.label, a.id).cmp(&(&b.label, b.id)));
    Ok(folders)
}

fn folder_row(row: &DocumentChunk) -> anyhow::Result<FolderRow> {
    let mut folder: FolderRow = decode(row, FOLDER)?;
    folder.id = row.chunk_id;
    Ok(folder)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_searchable_by_their_words() {
        assert_eq!(path_words("docs/guide.md"), "docs/guide.md");
        assert_eq!(
            path_words("src/retryPolicy.rs"),
            "src/retryPolicy.rs src/retry Policy.rs"
        );
    }

    #[test]
    fn a_passage_row_is_recognised_and_other_rows_are_not() {
        let passage = Passage {
            id: Uuid::from_u128(3),
            section: "A > B".into(),
            text: "text".into(),
            first_line: 1,
            last_line: 2,
            units: vec![u64::MAX],
        };
        let row = passage_row(
            Uuid::nil(),
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            &passage,
        )
        .unwrap();
        assert_eq!(row.bm25_text, "A > B\ntext");
        let meta = passage_meta(&row).unwrap();
        assert_eq!(
            (meta.folder, meta.units),
            (Uuid::from_u128(1), vec![u64::MAX])
        );
        assert!(file_row(&row).is_err());
        assert!(
            passage_meta(&DocumentChunk {
                semantic_kind: "paragraph".into(),
                ..row
            })
            .is_none()
        );
    }
}

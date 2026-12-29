//! Passages of monitored files that a person had forgotten.
//!
//! The file still holds the text, so deleting the passage is not enough: the
//! next check would read it back. Forgetting therefore writes one row that
//! holds the keys of the passage's units ([`super::text`]) and never the text.
//! It is written before the passage is deleted; from that write on no reader
//! returns the passage and no check stores its text again, in this file or
//! another one of the folder.
//!
//! Undoing marks the row `restored`; the folder's next check stores the
//! passage again and then deletes the row. A permanent forget cannot be undone.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::Partitions;
use super::ledger::{FORGOTTEN, blank, decode, passage_meta};
use super::text::UnitKey;
use crate::storage::Storage;
use crate::types::{DocumentChunk, TenantContext};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ForgottenRow {
    passage: Uuid,
    units: Vec<UnitKey>,
    permanent: bool,
    #[serde(default)]
    restored: bool,
}

fn row_id(partition: Uuid, passage: Uuid) -> Uuid {
    Uuid::new_v5(&partition, passage.as_bytes())
}

/// What must stay out of a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forgotten {
    pub units: HashSet<UnitKey>,
    /// Passages that were forgotten and are wanted back.
    pub restored: HashSet<Uuid>,
    /// Changes whenever the set of rows does.
    pub digest: String,
}

/// # Errors
///
/// The database could not be read.
pub async fn load(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    partitions: &Partitions,
) -> anyhow::Result<Forgotten> {
    let mut all = Forgotten::default();
    let mut digest: Option<Sha256> = None;
    let mut cursor = None;
    loop {
        let page = storage
            .folder_rows_page(ctx, partitions.forgotten, cursor)
            .await?;
        for row in &page.rows {
            let row: ForgottenRow = decode(row, FORGOTTEN)?;
            let hash = digest.get_or_insert_default();
            hash.update(row.passage.as_bytes());
            hash.update([u8::from(row.restored)]);
            if row.restored {
                all.restored.insert(row.passage);
            } else {
                all.units.extend(row.units);
            }
        }
        cursor = page.next;
        if cursor.is_none() {
            break;
        }
    }
    all.digest = digest.map_or_else(String::new, |hash| hex::encode(hash.finalize()));
    Ok(all)
}

/// Whether `passage` was forgotten and not restored.
///
/// # Errors
///
/// The database could not be read.
pub async fn is_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    partitions: &Partitions,
    passage: Uuid,
) -> anyhow::Result<bool> {
    let id = row_id(partitions.forgotten, passage);
    match storage
        .document_chunk_get(ctx, partitions.forgotten, id)
        .await?
    {
        Some(row) => Ok(!decode::<ForgottenRow>(&row, FORGOTTEN)?.restored),
        None => Ok(false),
    }
}

/// Forget `passage`, a row of a monitored folder. Repeating it is harmless.
/// Returns the folder.
///
/// # Errors
///
/// The database refused a write. If that was after the first one, the passage
/// is already forgotten and the folder's next check finishes the rest.
pub async fn forget(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    passage: &DocumentChunk,
    permanent: bool,
) -> anyhow::Result<Uuid> {
    let meta = passage_meta(passage)
        .ok_or_else(|| anyhow::anyhow!("{} is not from a folder", passage.chunk_id))?;
    let partitions = Partitions::of(ctx.tenant_id, meta.folder);
    let row = blank(
        partitions.forgotten,
        row_id(partitions.forgotten, passage.chunk_id),
        FORGOTTEN,
        &ForgottenRow {
            passage: passage.chunk_id,
            units: meta.units,
            permanent,
            restored: false,
        },
    )?;
    storage.folder_row_put(ctx, &row, false).await?;
    storage
        .folder_row_delete(ctx, partitions.passages, passage.chunk_id, true)
        .await?;
    Ok(meta.folder)
}

/// Ask for a forgotten passage back. Returns the folder that will read it
/// again, or `None` when no folder of the tenant forgot it.
///
/// # Errors
///
/// The database failed, or the passage was forgotten permanently.
pub async fn restore(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    passage: Uuid,
) -> anyhow::Result<Option<Uuid>> {
    for folder in super::ledger::list_folders(storage, ctx).await? {
        let partition = Partitions::of(ctx.tenant_id, folder.id).forgotten;
        let id = row_id(partition, passage);
        let Some(row) = storage.document_chunk_get(ctx, partition, id).await? else {
            continue;
        };
        let row: ForgottenRow = decode(&row, FORGOTTEN)?;
        anyhow::ensure!(
            !row.permanent,
            "{passage} was forgotten permanently and cannot be restored"
        );
        let row = ForgottenRow {
            restored: true,
            ..row
        };
        let row = blank(partition, id, FORGOTTEN, &row)?;
        storage.folder_row_put(ctx, &row, false).await?;
        return Ok(Some(folder.id));
    }
    Ok(None)
}

/// Drop the rows of passages that are back in memory.
///
/// # Errors
///
/// The database refused a delete.
pub(super) async fn clear_restored(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    partitions: &Partitions,
    restored: &HashSet<Uuid>,
) -> anyhow::Result<()> {
    for passage in restored {
        let id = row_id(partitions.forgotten, *passage);
        storage
            .folder_row_delete(ctx, partitions.forgotten, id, false)
            .await?;
    }
    Ok(())
}

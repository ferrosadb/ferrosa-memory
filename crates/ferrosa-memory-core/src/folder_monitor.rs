//! Keeping whole folders in memory.
//!
//! A person names a folder once (`fmem monitor <folder>`). From then on its
//! readable text is in memory, `search` finds it with its file and lines, and
//! it follows the folder as files are added, edited, renamed and deleted.
//!
//! # Who does what
//!
//! - [`grants`]: the local files that allow a server to read a path. Only the
//!   command line writes them; no tool a client can call takes a path.
//! - [`walk`]: lists a folder without leaving it, and says why it skips what it
//!   skips ([`select`]).
//! - [`text`]: one file's text, cut into passages, after [`secrets`] removed
//!   what must not be stored.
//! - [`ledger`]: what is stored for each file.
//! - [`import`]: brings the stored passages of one file in line with the file.
//! - [`logs`]: reads a log in parts, so that it can be larger than memory.
//! - [`folder`]: one folder's task: check and watch.
//! - [`vectors`]: gives stored passages their vectors.
//! - [`worker`]: the one process per configuration that runs those tasks.
//! - [`lookup`]: the read side, for `search`, `get`, `chunk_ctx`, `folders`.
//! - [`suppress`]: passages a person had forgotten, which must not come back.
//!
//! # Storage
//!
//! Everything is rows of `document_chunks`, in partitions of their own, so a
//! folder needs no table of its own and no other search reads its rows:
//!
//! | partition | one row per |
//! |---|---|
//! | [`Partitions::passages`] | passage of text |
//! | [`Partitions::files`] | file: its path, state and ordered passages |
//! | [`Partitions::forgotten`] | passage a person had forgotten |
//! | [`folders_partition`] | folder of the tenant: its state and counts |
//!
//! The file row is the commit point. New passages are written first, one write
//! of the file row makes them the file's text, and the old ones are deleted
//! last. A passage its file row does not list is never returned, so a crash or
//! a search in between shows the old text or the new text, never a mixture.
//! A passage holds no path: renaming a file rewrites one row.

pub mod folder;
pub mod grants;
pub mod import;
pub mod ledger;
pub mod logs;
pub mod lookup;
pub mod secrets;
pub mod select;
pub mod suppress;
pub mod text;
pub mod vectors;
pub mod walk;
pub mod worker;

use uuid::Uuid;

/// The partition that lists a tenant's folders.
#[must_use]
pub fn folders_partition(tenant: Uuid) -> Uuid {
    Uuid::new_v5(&tenant, b"monitored-folders:v1")
}

/// Where one folder's rows are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partitions {
    pub passages: Uuid,
    pub files: Uuid,
    pub forgotten: Uuid,
}

impl Partitions {
    #[must_use]
    pub fn of(tenant: Uuid, folder: Uuid) -> Self {
        let passages = Uuid::new_v5(&tenant, format!("monitored-folder:v1:{folder}").as_bytes());
        Self {
            passages,
            files: Uuid::new_v5(&passages, b"files"),
            forgotten: Uuid::new_v5(&passages, b"forgotten"),
        }
    }
}

#[cfg(test)]
mod partition_tests {
    use super::*;

    #[test]
    fn folders_and_tenants_never_share_a_partition() {
        let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let mut all = std::collections::BTreeSet::new();
        for tenant in [a, b] {
            all.insert(folders_partition(tenant));
            for folder in [a, b] {
                let p = Partitions::of(tenant, folder);
                all.extend([p.passages, p.files, p.forgotten]);
            }
        }
        assert_eq!(all.len(), 2 + 2 * 2 * 3);
    }
}

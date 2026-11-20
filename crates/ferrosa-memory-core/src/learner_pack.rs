//! Learner pack apply store: the database rows behind P2P pack ingest
//! (migration 077).
//!
//! A received pack is written as **staged** rows first and made visible by a
//! single conditional write on a per-pack **applied pointer**:
//!
//! - `learner_pack_stage` — one row per staged `(pack_id, pack_version,
//!   content_digest)`, with its chunk count and whether staging completed.
//! - `learner_pack_stage_chunk` — the staged pack's bytes, in order.
//! - `learner_pack_applied` — per pack, the applied version and its content
//!   digest. Readers resolve a pack only through this row, so staged rows of a
//!   version that never flipped are invisible. It is advanced by an LWT that
//!   compares the version the writer observed, so the applied version only
//!   ever moves forward and a lost race is seen by the writer that lost it.
//!
//! Nothing here is graph-owned: all three tables are application tables.
//! The CQL lives with the rest of `CqlStorage` in
//! `cql_storage::learner_pack_cql`; the apply protocol on top of these rows
//! lives in `ferrosa_memory_p2p::learner_store`.

use uuid::Uuid;

/// Identity of one staged pack: a version of a pack with specific content.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LearnerPackKey {
    pub pack_id: Uuid,
    pub pack_version: u64,
    /// Hex SHA-256 of the staged pack's canonical JSON.
    pub content_digest: String,
}

/// What a pack's applied pointer says is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnerPackPointer {
    pub pack_version: u64,
    pub content_digest: String,
}

/// One staged pack's bookkeeping row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearnerPackStage {
    pub key: LearnerPackKey,
    /// How many chunk rows the staged bytes occupy.
    pub chunk_count: u32,
    /// Set only after every chunk row is written. A flip refuses an
    /// incomplete stage.
    pub complete: bool,
}

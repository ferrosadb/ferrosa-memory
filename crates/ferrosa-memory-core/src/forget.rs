//! Candidate-confirmed forgetting (the `forget` tool's engine).
//!
//! Implements the **propose → confirm → forget** workflow. This module is
//! the storage-facing core; the MCP dispatch wiring (ToolDefs + arms) lives in
//! [`crate::dispatch`].
//!
//! ## Workflow
//!
//! - [`propose`] is **read-only**: it runs a cross-session [`hybrid_search`],
//!   computes each candidate's blast radius (edges / temporal chains / derived
//!   refs / inbound references) and content hash, and returns an HMAC-signed
//!   [`ForgetToken`]. It mutates nothing.
//! - [`confirm`] decodes + verifies the token (format, HMAC, TTL), refuses it
//!   for any tenant or actor but the one it was proposed to, re-fetches each
//!   selected entity, and **skips** any whose content hash changed since
//!   propose (TOCTOU guard, URS-FORGET-006). It then writes ONE
//!   [`ForgetJournalEntry`] for every survivor, recording each one's prior
//!   state and authority scores, *before* mutating — conditionally, keyed by the token, which is
//!   what spends the token. It then retracts (default, reversible) or
//!   hard-deletes each entity with its edges and derived rows, marks the
//!   journal `completed` and writes an audit row.
//! - [`restore`] reverses a retraction via [`crate::entity::restore_entity`],
//!   and puts the authority scores back (see the `authority` module).
//! - [`recover_unfinished_forgets`] rolls every journal left `in_progress` by a
//!   crash forward to the end: the journal row is the commitment point
//!   (Q-RET-04/05).
//!
//! ## Passages of monitored folders
//!
//! A passage is no entity: it has no edges, facts or state to hide, and its
//! file still holds the text. Forgetting one is a single write that keeps the
//! text out from then on ([`crate::folder_monitor::suppress`]), so it is not
//! part of the journal. A confirm that fails before that write has forgotten
//! nothing of the passage and says so by failing.
//!
//! ## Token scheme
//!
//! The token is `"v2." + hex(json(payload)) + "." + hex(hmac_sha256(key, json))`.
//! Transport is hex; the tag is `Hmac<Sha256>` from the `hmac` crate, checked
//! in constant time on the decoded bytes (an RFC 4231 test guards it, and a
//! pinned token guards the format byte for byte). The payload
//! carries the candidate set (id, type, session, content hash), a scope hash,
//! the tenant and actor it is bound to, a single-use nonce, and a `created_at`
//! epoch second for TTL enforcement (Q-RET-06/07).
//!
//! **Single-use.** The nonce is the `forget_id` of the confirm that redeems
//! the token, and the journal row is inserted `IF NOT EXISTS` at a key derived
//! from the token, so a replay — even after a restore — is refused. A token
//! without the `v2.` prefix comes from an earlier release, has no binding and
//! no nonce, and is refused with a message to re-propose.
//!
//! ## Edges and facts (soft retract, Q-RET-01)
//!
//! A retract deletes nothing an item hangs off. It marks it (migration 78):
//! the item's side of every edge on its node (typed edges in both directions,
//! `MENTIONED_IN`, `CO_OCCURS_WITH` on either side), the `SUPERSEDES` edges
//! between its facts, and the facts themselves. Graph edges are marked through
//! the graph API, facts in their app-owned table, and every read path skips a
//! marked row.
//!
//! - **Restore clears the marks**, so every edge and fact comes back exactly
//!   as it was, timestamps, weights and strengths included
//!   (`restore ∘ retract = id`, MEM-04).
//! - **One mark per endpoint.** Retracting two neighbours writes different
//!   columns of the edge between them, so restoring one cannot reveal an edge
//!   the other still hides.
//! - **Derived stores are cleared** in the same unit as the item (Q-RET-02):
//!   the derived cache and confidence scores are recomputed from the source
//!   data, not restored. So is everything consolidation and Dream copied out
//!   of the item (`derived_copies`).
//! - **Hard deletes everything.** `hard_delete_entity` issues a graph
//!   `DETACH DELETE` ([`crate::storage::Storage::delete_entity_node`]) for the
//!   node and every incident edge, marked or not, then deletes the facts and
//!   the `SUPERSEDES` edges between them.
//! - **Hard also deletes shared copies.** The text that releases up to 0.59
//!   stored when a note was shared goes with the note, before the journal is
//!   completed (or, for a purge, before the retraction record is dropped). See
//!   [`crate::shared_copies`].
//!
//! A release from before migration 78 neither writes nor reads the marks, so
//! during a mixed-version deploy an old replica still shows what a new one
//! retracted, until it is upgraded.
//!
//! ## One actor per journal (the lease)
//!
//! A confirm, a [`restore`] of one of its items, and recovery can all work the
//! same journal, and a forget's writes span several tables, so no single
//! conditional write can order them. The journal row instead carries a lease
//! (migration 78): an `int` fencing token, `lease_version`, and an expiry.
//! Whoever works the journal claims or renews it before each target by setting
//! the token to one more than the value it read, conditionally on that value
//! (`IF lease_version = ?`), and pushing the expiry out by
//! [`FORGET_LEASE_SECS`]. The token is an `int` because Ferrosa never matches
//! an LWT condition on a `timestamp`.
//!
//! - **A live forget keeps it.** Until the expiry plus
//!   [`FORGET_LEASE_SKEW_MARGIN_SECS`] has passed on the caller's clock, a
//!   restore of one of its items is refused with a message to retry, and
//!   recovery leaves the journal alone. Without this a restore that landed
//!   mid-confirm was retracted again by that confirm.
//! - **An abandoned one is taken over.** After that, a restore or recovery
//!   claims the row and rolls the forget forward. Of two claimants one wins.
//! - **An overtaken confirm stops.** A confirm that stalled past its lease
//!   finds the token changed at its next renewal and fails before its next
//!   target.
//!
//! Residual: the renewal is per target, so a confirm stalled past the lease
//! *inside* one target's writes finishes those writes after a takeover, and
//! can retract again the item it was on. A row written by a release before
//! the lease has no token or expiry: its lease is judged from `updated_at`
//! (the insert, while its confirm still runs), and a claim from the null
//! token matches it. Such a confirm renews nothing, so it is not fenced.

mod authority;

pub use authority::LoweredAuthority;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::folder_monitor::{lookup, suppress};
use crate::hybrid_search::{FusionConfig, SearchFilter, SearchScope, hybrid_search};
use crate::storage::Storage;
use crate::types::{EntityEntry, ForgetJournalEntry, MemoryState, RetractionRecord, TenantContext};

/// `object_type` of a passage of a monitored folder. Everything else is an
/// `entity`.
const PASSAGE: &str = "folder_passage";
/// The outcome of forgetting one.
pub const PASSAGE_FORGOTTEN: &str = "passage_forgotten";

/// A single candidate the user may choose to forget, as captured in the token.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CandidateRef {
    pub object_id: Uuid,
    pub object_type: String,
    pub session_id: Uuid,
    /// Content hash at propose time — re-checked at confirm (TOCTOU guard).
    pub content_hash: String,
}

/// The signed forget token. Carries everything `confirm` needs to validate a
/// selection; the only server-side state is the record that it was redeemed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ForgetToken {
    pub candidates: Vec<CandidateRef>,
    /// Hash of the propose-time scope, so a token can't be replayed against a
    /// different scope.
    pub scope_hash: String,
    /// Epoch seconds at propose time; TTL is enforced against this.
    pub created_at: i64,
    /// The tenant it was proposed to. Confirm refuses any other.
    pub tenant_id: Uuid,
    /// The authenticated origin that proposed it
    /// ([`TenantContext::session_origin`]). Confirm refuses any other.
    pub actor: String,
    /// Single-use id. The confirm that redeems the token uses it as its
    /// `forget_id`, so a second confirm finds it taken.
    pub nonce: Uuid,
}

/// Disposition mode for a confirmed forget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForgetMode {
    /// Reversible: entity → `Unavailable` + retraction record. Default.
    Retract,
    /// Permanent: entity + edges + derived rows deleted. Irreversible.
    Hard,
}

impl ForgetMode {
    /// The name stored in the journal's `mode` column and the audit operation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Retract => "retract",
            Self::Hard => "hard",
        }
    }
}

/// The blast radius of a candidate — how much references it, in each dimension.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlastRadius {
    /// Total distinct edges referencing the entity (inbound + outbound, typed +
    /// legacy, de-duplicated).
    pub edges: usize,
    /// Temporal supersession/fact chains for the entity.
    pub temporal_chains: usize,
    /// Best-effort count of derived-cache rows referencing the entity.
    pub derived_refs: usize,
    /// Inbound references (edges whose `dst` is the entity) — the ones that
    /// would dangle if missed.
    pub referenced_by: usize,
}

/// One proposed candidate, enriched with blast radius for disclosure.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProposedCandidate {
    pub object_id: Uuid,
    pub object_type: String,
    pub session_id: Uuid,
    pub name: String,
    pub snippet: String,
    pub match_score: f64,
    pub state: String,
    pub last_accessed: jiff::Timestamp,
    pub content_hash: String,
    pub blast_radius: BlastRadius,
    pub high_impact: bool,
}

/// Summary counts for a propose response.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ProposeSummary {
    pub candidate_count: usize,
    pub high_impact_count: usize,
}

/// Result of [`propose`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProposeResult {
    /// The signed, TTL-bounded token to hand back on confirm.
    pub forget_token: String,
    pub candidates: Vec<ProposedCandidate>,
    pub summary: ProposeSummary,
    pub warnings: Vec<String>,
}

/// Per-item outcome from [`confirm`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct ForgottenItem {
    pub id: Uuid,
    pub outcome: String,
    pub new_state: String,
}

/// A skipped selection and why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SkippedItem {
    pub id: Uuid,
    pub reason: String,
}

/// Result of [`confirm`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConfirmResult {
    pub forgotten: Vec<ForgottenItem>,
    pub skipped: Vec<SkippedItem>,
    pub restorable_until: Option<jiff::Timestamp>,
    pub forget_id: Uuid,
    pub authority: LoweredAuthority,
}

// ─── Content hashing ──────────────────────────────────────────────

/// Stable content hash of an entity, used to detect material change between
/// propose and confirm (URS-FORGET-006). Hashes a stable subset — name,
/// description, context snippet, properties, and *sorted* tags — so benign
/// metadata touches (warmth, `last_accessed`, state) don't spuriously skip a
/// valid forget. Tags are sorted so ordering changes don't matter.
pub fn entity_content_hash(entity: &EntityEntry) -> String {
    let mut tags = entity.tags.clone();
    tags.sort();
    let properties = serde_json::to_string(&entity.properties).unwrap_or_default();

    let mut hasher = Sha256::new();
    hasher.update(entity.entity_name.as_bytes());
    hasher.update([0u8]);
    hasher.update(entity.description.as_deref().unwrap_or("").as_bytes());
    hasher.update([0u8]);
    hasher.update(entity.context_snippet.as_bytes());
    hasher.update([0u8]);
    hasher.update(properties.as_bytes());
    hasher.update([0u8]);
    hasher.update(tags.join("\u{1f}").as_bytes());
    hex::encode(hasher.finalize())
}

// ─── Token encode/decode ──────────────────────────────────────────

/// The current token format's prefix. A token without it was minted by an
/// earlier release, carries no tenant/actor binding and no nonce, and is
/// refused. A release before this one fails to hex-decode a prefixed token,
/// so neither side accepts the other's tokens mid-deploy.
const TOKEN_FORMAT: &str = "v2.";

/// An HMAC-SHA256 (RFC 2104) keyed with `key`, fed `payload`.
fn token_mac(key: &[u8], payload: &[u8]) -> anyhow::Result<Hmac<Sha256>> {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key)
        .map_err(|e| anyhow::anyhow!("forget token key rejected: {e}"))?;
    mac.update(payload);
    Ok(mac)
}

/// HMAC-SHA256 of `payload` under `key`, hex-encoded: the token's tag.
fn hmac_sha256(key: &[u8], payload: &[u8]) -> anyhow::Result<String> {
    Ok(hex::encode(
        token_mac(key, payload)?.finalize().into_bytes(),
    ))
}

/// Encode a token as `v2.` + `hex(json)` + `.` + `hex(hmac_sha256(key, json))`.
pub fn encode(token: &ForgetToken, key: &[u8]) -> anyhow::Result<String> {
    let json = serde_json::to_vec(token)?;
    let tag = hmac_sha256(key, &json)?;
    Ok(format!("{TOKEN_FORMAT}{}.{}", hex::encode(&json), tag))
}

/// Decode + verify a token: checks the format, the HMAC and the TTL.
///
/// Returns an error (never a silent default) when the token is malformed, the
/// signature does not verify, or it has expired — so `confirm` rejects loudly
/// and the caller must re-propose. It does not check the binding or whether
/// the token was spent; [`confirm`] does.
pub fn decode(
    s: &str,
    key: &[u8],
    ttl_seconds: u64,
    now: jiff::Timestamp,
) -> anyhow::Result<ForgetToken> {
    let body = s.strip_prefix(TOKEN_FORMAT).ok_or_else(|| {
        anyhow::anyhow!(
            "token expired/invalid: not a current-format forget token (an earlier \
             release may have issued it); re-propose"
        )
    })?;
    let (body_hex, tag) = body
        .split_once('.')
        .ok_or_else(|| anyhow::anyhow!("token expired/invalid: malformed"))?;
    let json = hex::decode(body_hex)
        .map_err(|_| anyhow::anyhow!("token expired/invalid: bad encoding"))?;

    // Constant-time comparison of the decoded tag bytes.
    let tag = hex::decode(tag)
        .map_err(|_| anyhow::anyhow!("token expired/invalid: bad signature encoding"))?;
    token_mac(key, &json)?
        .verify_slice(&tag)
        .map_err(|_| anyhow::anyhow!("token expired/invalid: signature mismatch"))?;

    let token: ForgetToken = serde_json::from_slice(&json)
        .map_err(|_| anyhow::anyhow!("token expired/invalid: bad payload"))?;

    let age = now.as_second() - token.created_at;
    if age < 0 || age as u64 > ttl_seconds {
        anyhow::bail!("token expired/invalid: ttl exceeded");
    }

    Ok(token)
}

/// Stable hash of a scope filter description, bound into the token.
fn scope_hash(query: &str, scope_filters: &[String]) -> String {
    let mut sorted = scope_filters.to_vec();
    sorted.sort();
    let mut hasher = Sha256::new();
    hasher.update(query.as_bytes());
    hasher.update([0u8]);
    hasher.update(sorted.join("\u{1f}").as_bytes());
    hex::encode(hasher.finalize())
}

// ─── Blast radius ─────────────────────────────────────────────────

/// Compute a candidate's blast radius: distinct referencing edges (inbound +
/// outbound, typed + legacy), temporal chains, derived refs, and the inbound
/// count. Read-only.
async fn blast_radius(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<BlastRadius> {
    let out = storage
        .typed_edge_list_from(ctx, session_id, entity_id)
        .await?;
    let inbound = storage
        .typed_edge_list_to(ctx, session_id, entity_id)
        .await?;

    // De-dup typed edges across the two directions by full key, and fold in the
    // legacy bidirectional neighbors so the count reflects every reference.
    let mut keys: std::collections::HashSet<(Uuid, String, Uuid)> =
        std::collections::HashSet::new();
    for e in out.iter().chain(inbound.iter()) {
        keys.insert((e.src_id, e.edge_type.clone(), e.dst_id));
    }
    let referenced_by = inbound.len();

    let legacy = storage.edge_list_for_entity(ctx, entity_id).await?;
    for (neighbor, edge_type) in &legacy {
        // Legacy edges are undirected pairs; key them with the entity as one
        // endpoint so they don't collide with typed edges.
        keys.insert((entity_id, format!("legacy:{edge_type}"), *neighbor));
    }

    // Temporal chains: read-only presence check. The storage layer exposes the
    // *current* fact (`temporal_get_current`); a full chain count would require
    // a scan, so v1 reports 1 when a temporal fact exists, 0 otherwise.
    let temporal_chains = match storage.temporal_get_current(ctx, entity_id).await {
        Ok(Some(_)) => 1,
        Ok(None) => 0,
        // Best-effort: a backend without temporal storage must not block a
        // forget. Log and treat as zero (observable, not silent corruption).
        Err(e) => {
            tracing::debug!(%entity_id, error = %e, "temporal blast-radius probe failed");
            0
        }
    };
    // Derived refs: there is no read-only by-entity count primitive (the delete
    // path scans), so v1 reports 0 here (best-effort). The confirm path still
    // invalidates derived rows regardless of this count.
    let derived_refs = 0;

    Ok(BlastRadius {
        edges: keys.len(),
        temporal_chains,
        derived_refs,
        referenced_by,
    })
}

// ─── Propose ──────────────────────────────────────────────────────

/// The page propose asks search for: search's own maximum.
const SEARCH_POOL: usize = 50;

/// Propose candidates for forgetting (read-only). Runs a cross-session hybrid
/// search, enriches the top entity candidates with blast radius + content hash,
/// and returns a signed token plus the candidate list. **Mutates nothing.**
#[allow(clippy::too_many_arguments)]
pub async fn propose(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    query: &str,
    scope_filters: &[String],
    limit: usize,
    candidate_max: usize,
    high_impact_edge_threshold: usize,
    key: &[u8],
    now: jiff::Timestamp,
) -> anyhow::Result<ProposeResult> {
    anyhow::ensure!(!query.is_empty(), "forget propose: query must not be empty");

    let effective_limit = limit.min(candidate_max).clamp(1, 50);
    let filter = SearchFilter {
        scope: SearchScope::Both,
        ..SearchFilter::default()
    };
    // Ask search for its widest page, then keep the entities. Search also
    // ranks documents, skills and contexts; asking for only `effective_limit`
    // hits let those fill the page, so an entity `search` returned could be
    // absent from the proposal (a code word `search` found and
    // forget did not). Only entities are forgettable, so only they are kept.
    let results = hybrid_search(
        storage,
        ctx,
        session_id,
        query,
        None,
        SEARCH_POOL,
        None,
        None,
        None,
        &FusionConfig::default(),
        Some(&filter),
    )
    .await?;

    let mut candidates = Vec::new();
    let mut warnings = Vec::new();
    let mut high_impact_count = 0usize;
    let mut truncated = false;

    for r in results.iter().filter(|r| r.result_type == "entity") {
        if candidates.len() >= effective_limit {
            truncated = true;
            break;
        }
        // Re-fetch the entity to compute a stable content hash and read its
        // current state.
        //
        // Search does not say which session a hit came from, so try the
        // caller's session first and then ask where the entity actually
        // lives. Skipping on the first miss is what made an unscoped forget
        // useless: the caller has no session to name, the default resolves to
        // one nothing is stored under, and every hit was dropped — leaving a
        // signed token proposing nothing.
        let Some(entity) = crate::item_locator::find_entity(storage, ctx, session_id, r.id).await?
        else {
            // Genuinely gone between the search and this read.
            warnings.push(format!("candidate {} not resolvable in session", r.id));
            continue;
        };

        let radius = blast_radius(storage, ctx, entity.session_id, entity.entity_id).await?;
        let high_impact = radius.edges >= high_impact_edge_threshold;
        if high_impact {
            high_impact_count += 1;
        }

        candidates.push(ProposedCandidate {
            object_id: entity.entity_id,
            object_type: "entity".to_string(),
            session_id: entity.session_id,
            name: entity.entity_name.clone(),
            snippet: entity.context_snippet.clone(),
            match_score: r.score,
            state: entity.state.to_string(),
            last_accessed: entity.created_at,
            content_hash: entity_content_hash(&entity),
            blast_radius: radius,
            high_impact,
        });
    }

    let free = effective_limit - candidates.len();
    let most = free.max(effective_limit / 2);
    let passages = propose_passages(storage, ctx, query, most).await;
    warnings.extend(passages.warnings);
    truncated |= candidates.len() + passages.candidates.len() > effective_limit;
    candidates.truncate(effective_limit - passages.candidates.len());
    candidates.extend(passages.candidates);

    // Only the limit counts as truncation. `results` also holds non-entity
    // hits and any candidate skipped above, and folding those into one warning
    // reported "truncated to limit" for a proposal that had hit no limit.
    if truncated {
        warnings.push("candidate set truncated to limit".to_string());
    }

    // An empty proposal still mints a valid, signed token. Say so: without a
    // warning the caller gets a well-formed token, `candidate_count: 0` and no
    // indication anything went wrong, which reads as "nothing matched" whether
    // the query genuinely matched nothing or every hit failed to resolve.
    if candidates.is_empty() {
        warnings.push(if results.is_empty() {
            format!("no memories matched {query:?}; nothing to forget")
        } else {
            format!(
                "{} search hit(s) for {query:?}, but none resolved to a \
                 forgettable entity; nothing to forget",
                results.len()
            )
        });
    }

    let token = ForgetToken {
        candidates: candidates
            .iter()
            .map(|c| CandidateRef {
                object_id: c.object_id,
                object_type: c.object_type.clone(),
                session_id: c.session_id,
                content_hash: c.content_hash.clone(),
            })
            .collect(),
        scope_hash: scope_hash(query, scope_filters),
        created_at: now.as_second(),
        tenant_id: ctx.tenant_id,
        actor: ctx.session_origin.clone(),
        nonce: Uuid::new_v4(),
    };
    let forget_token = encode(&token, key)?;

    let summary = ProposeSummary {
        candidate_count: candidates.len(),
        high_impact_count,
    };

    Ok(ProposeResult {
        forget_token,
        candidates,
        summary,
        warnings,
    })
}

struct ProposedPassages {
    candidates: Vec<ProposedCandidate>,
    warnings: Vec<String>,
}

/// Passages of monitored folders that match `query`, at most `limit`.
async fn propose_passages(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    query: &str,
    limit: usize,
) -> ProposedPassages {
    let config = FusionConfig::default();
    let query = lookup::FolderQuery {
        text: query,
        vector: None,
        limit,
        text_weight: config.document_bm25_weight,
        vector_weight: 0.0,
    };
    let hits = lookup::search(storage, ctx, &query).await;
    let mut warnings = hits.notes;
    if !hits.results.is_empty() {
        warnings.push(
            "candidates of type folder_passage are text of files on disk: forgetting one keeps \
             its text out of memory and does not change the file"
                .to_string(),
        );
    }
    let candidates = hits.results.into_iter().map(|hit| {
        let at = &hits.locations[&hit.id];
        let place = |key: &str| at[key].as_str().unwrap_or_default().to_owned();
        ProposedCandidate {
            object_id: hit.id,
            object_type: PASSAGE.to_string(),
            session_id: hits.partitions[&hit.id],
            name: format!("{}:{}", place("path"), place("lines")),
            content_hash: hex::encode(Sha256::digest(hit.content.as_bytes())),
            snippet: hit.content.chars().take(300).collect(),
            match_score: hit.score,
            state: MemoryState::Active.to_string(),
            last_accessed: jiff::Timestamp::now(),
            blast_radius: BlastRadius::default(),
            high_impact: false,
        }
    });
    ProposedPassages {
        candidates: candidates.collect(),
        warnings,
    }
}

/// Forget the selected passages. Returns what was done with each.
async fn forget_passages(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    passages: &[&CandidateRef],
    mode: ForgetMode,
    now: jiff::Timestamp,
) -> anyhow::Result<(Vec<ForgottenItem>, Vec<SkippedItem>)> {
    let (mut forgotten, mut skipped) = (Vec::new(), Vec::new());
    for passage in passages {
        let (partition, id) = (passage.session_id, passage.object_id);
        if lookup::read_passage(storage, ctx, partition, id)
            .await?
            .is_none()
        {
            skipped.push(SkippedItem {
                id,
                reason: "changed since proposed".to_string(),
            });
            continue;
        }
        let row = storage.document_chunk_get(ctx, partition, id).await?;
        let row = row.ok_or_else(|| anyhow::anyhow!("passage {id} went away; propose again"))?;
        suppress::forget(storage, ctx, &row, mode == ForgetMode::Hard).await?;
        forgotten.push(ForgottenItem {
            id,
            outcome: PASSAGE_FORGOTTEN.to_string(),
            new_state: "forgotten".to_string(),
        });
    }
    if !forgotten.is_empty() {
        audit_forget(storage, ctx, mode, "document_chunks", &forgotten, now).await?;
    }
    Ok((forgotten, skipped))
}

// ─── Confirm ──────────────────────────────────────────────────────

/// Confirm a forget: verify the token and its binding, apply the TOCTOU and
/// high-impact guards, redeem the token, and disposition every surviving
/// selection as one journaled unit.
///
/// **Single-use (F-04, Q-RET-06/07).** Redeeming the token *is* writing the
/// unit's journal row, conditional on no row existing under the token's
/// nonce: one write spends the token and commits the forget (Q-RET-04/05: the
/// journal row is the commitment point, and recovery rolls it forward). A
/// second confirm with the same token finds the row and is refused, including
/// after a restore. A confirm refused for its tenant, actor or selection does
/// not spend the token; one that gets past those spends it even when every
/// selection is then skipped, and the caller re-proposes.
#[allow(clippy::too_many_arguments)]
pub async fn confirm(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    token_str: &str,
    selected_ids: &[Uuid],
    mode: ForgetMode,
    ack_high_impact: bool,
    reason: &str,
    actor: &str,
    key: &[u8],
    ttl_seconds: u64,
    purge_days: u32,
    high_impact_edge_threshold: usize,
    now: jiff::Timestamp,
) -> anyhow::Result<ConfirmResult> {
    let token = decode(token_str, key, ttl_seconds, now)?;
    check_binding(&token, ctx)?;

    let (passages, entities): (Vec<&CandidateRef>, Vec<&CandidateRef>) =
        selected_candidates(&token, selected_ids)?
            .into_iter()
            .partition(|candidate| candidate.object_type == PASSAGE);
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    for candidate in entities {
        let screened = screen_candidate(
            storage,
            ctx,
            candidate,
            ack_high_impact,
            high_impact_edge_threshold,
        )
        .await?;
        match screened {
            Ok(target) => targets.push(target),
            Err(reason) => skipped.push(SkippedItem {
                id: candidate.object_id,
                reason,
            }),
        }
    }

    authority::record(storage, ctx, &mut targets).await?;
    let journal = journal_entry(ctx, &token, &targets, mode, reason, actor, now)?;
    redeem(storage, ctx, &journal).await?;

    let (forgotten_passages, skipped_passages) =
        forget_passages(storage, ctx, &passages, mode, now).await?;
    skipped.extend(skipped_passages);

    let restorable_until = now
        .checked_add(jiff::Span::new().hours((purge_days as i64) * 24))
        .expect("timestamp arithmetic stays in range");
    let mut lease = JournalLease::of(&journal);
    let mut forgotten = Vec::with_capacity(targets.len());
    for target in &targets {
        // A restore or recovery that took the journal over owns the rest;
        // going on would retract an item it has already put back.
        lease.renew(storage, ctx, jiff::Timestamp::now()).await?;
        forgotten.push(dispose(storage, ctx, mode, target, &journal, restorable_until, now).await?);
    }
    if mode == ForgetMode::Hard {
        lease.renew(storage, ctx, jiff::Timestamp::now()).await?;
        delete_shared_copies(storage, ctx, &targets).await?;
    }
    storage
        .forget_journal_update_status(
            ctx,
            journal.forget_id,
            "completed",
            &step_states(mode, "done"),
            now,
        )
        .await?;
    audit_forget(storage, ctx, mode, "entity", &forgotten, now).await?;

    let restorable = matches!(mode, ForgetMode::Retract) && !forgotten.is_empty();
    forgotten.extend(forgotten_passages);
    Ok(ConfirmResult {
        forgotten,
        skipped,
        restorable_until: restorable.then_some(restorable_until),
        forget_id: journal.forget_id,
        authority: LoweredAuthority::of(&targets),
    })
}

/// The candidates of `token` that were selected. An id it does not hold is an
/// error, for all of them.
fn selected_candidates<'a>(
    token: &'a ForgetToken,
    selected_ids: &[Uuid],
) -> anyhow::Result<Vec<&'a CandidateRef>> {
    selected_ids
        .iter()
        .map(|id| {
            let mut candidates = token.candidates.iter();
            candidates.find(|c| c.object_id == *id).ok_or_else(|| {
                anyhow::anyhow!("selected id {id} is not in the token's candidate set")
            })
        })
        .collect()
}

/// How long a journal's lease lasts without renewal, in seconds. Whoever works
/// a journal (the confirm that wrote it, a restore, recovery) renews it before
/// each target, so a live owner refreshes it far more often than this. A
/// journal not renewed for this long is taken to be abandoned by a crash.
pub const FORGET_LEASE_SECS: i64 = 120;

/// How far past a lease's recorded expiry a claimer waits before taking the
/// journal over. The expiry is written from the holder's clock and judged
/// against the claimer's, so two actors can overlap only if their clocks
/// differ by more than this: a broken-NTP condition, not routine drift. Same
/// margin and reasoning as the consolidation lease.
pub const FORGET_LEASE_SKEW_MARGIN_SECS: i64 = 30;

fn forget_lease() -> jiff::SignedDuration {
    jiff::SignedDuration::from_secs(FORGET_LEASE_SECS)
}

/// When `entry`'s lease runs out. A row from before the lease (migration 78)
/// records no expiry; its confirm renewed nothing, so its lease is taken to
/// run from the row's last write, which is the insert for a confirm still
/// running. That keeps a confirm from an older release safe from a restore
/// during a mixed-version deploy for as long as a new one would be.
fn lease_expiry(entry: &ForgetJournalEntry) -> jiff::Timestamp {
    entry.lease_expires_at.unwrap_or(
        entry
            .updated_at
            .checked_add(forget_lease())
            .expect("lease window stays in range"),
    )
}

/// Whether `entry`'s holder may still be working it at `now`, judged on the
/// claimer's clock with [`FORGET_LEASE_SKEW_MARGIN_SECS`] of slack. The claim's
/// conditional update is what decides a race; this only decides whether to
/// attempt one.
fn lease_is_live(entry: &ForgetJournalEntry, now: jiff::Timestamp) -> bool {
    now < claimable_at(entry)
}

/// When `entry` counts as abandoned unless its lease is renewed before then.
fn claimable_at(entry: &ForgetJournalEntry) -> jiff::Timestamp {
    lease_expiry(entry)
        .checked_add(jiff::Span::new().seconds(FORGET_LEASE_SKEW_MARGIN_SECS))
        .expect("timestamp arithmetic stays in range")
}

/// This actor's hold on one journal row's lease: the fencing token it last
/// wrote there.
struct JournalLease {
    created_at: jiff::Timestamp,
    forget_id: Uuid,
    version: Option<i32>,
}

impl JournalLease {
    /// The lease as `entry` shows it. Not yet held: [`Self::renew`] takes it.
    fn of(entry: &ForgetJournalEntry) -> Self {
        Self {
            created_at: entry.created_at,
            forget_id: entry.forget_id,
            version: entry.lease_version,
        }
    }

    /// Take or renew the lease: bump the fencing token from the one this
    /// actor holds and push the expiry to `at` plus the lease, conditionally on
    /// the token. Fails if anyone else claimed the row since, which means
    /// another actor has taken the journal over.
    async fn renew(
        &mut self,
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        at: jiff::Timestamp,
    ) -> anyhow::Result<()> {
        let next = self.version.unwrap_or(0).checked_add(1).ok_or_else(|| {
            anyhow::anyhow!("forget {}: lease version overflowed", self.forget_id)
        })?;
        let won = storage
            .forget_journal_claim(
                ctx,
                self.created_at,
                self.forget_id,
                self.version,
                next,
                at + forget_lease(),
            )
            .await?;
        anyhow::ensure!(
            won,
            "forget {}: another actor (a restore or recovery) holds its journal now",
            self.forget_id
        );
        self.version = Some(next);
        Ok(())
    }
}

/// Refuse a token proposed to another tenant or another actor. Checked before
/// redemption, so a refused confirm does not spend its owner's token.
fn check_binding(token: &ForgetToken, ctx: &TenantContext) -> anyhow::Result<()> {
    anyhow::ensure!(
        token.tenant_id == ctx.tenant_id,
        "token expired/invalid: issued to another tenant; re-propose"
    );
    anyhow::ensure!(
        token.actor == ctx.session_origin,
        "token expired/invalid: issued to another actor; re-propose"
    );
    Ok(())
}

/// Re-fetch a selected candidate and apply the guards: skip on a material
/// change since propose (TOCTOU, URS-FORGET-006) or on an unacknowledged
/// high-impact item. `Ok(Err(reason))` is a skip.
async fn screen_candidate(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    candidate: &CandidateRef,
    ack_high_impact: bool,
    high_impact_edge_threshold: usize,
) -> anyhow::Result<Result<ParsedTarget, String>> {
    let changed = || Err("changed since proposed".to_string());
    let Some(entity) = storage
        .entity_get_by_id(ctx, candidate.session_id, candidate.object_id)
        .await?
    else {
        return Ok(changed());
    };
    if entity_content_hash(&entity) != candidate.content_hash {
        return Ok(changed());
    }
    let radius = blast_radius(storage, ctx, entity.session_id, entity.entity_id).await?;
    if radius.edges >= high_impact_edge_threshold && !ack_high_impact {
        return Ok(Err("high-impact requires acknowledgement".to_string()));
    }
    Ok(Ok(ParsedTarget {
        object_id: entity.entity_id,
        session_id: entity.session_id,
        prior_state: Some(entity.state),
        prior_authority: None,
    }))
}

/// The journal's `step_states`, every step at `state`. Only a permanent forget
/// has shared copies to delete.
fn step_states(mode: ForgetMode, state: &str) -> String {
    let mut steps = serde_json::json!({"entity": state, "edges": state, "derived": state});
    if mode == ForgetMode::Hard {
        steps["shared_copies"] = state.into();
    }
    steps.to_string()
}

/// Delete the shared copies of a hard forget's targets, once they are gone
/// ([`crate::shared_copies::delete_copies_of`]).
async fn delete_shared_copies(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    targets: &[ParsedTarget],
) -> anyhow::Result<usize> {
    let notes = targets.iter().map(|t| t.object_id).collect();
    crate::shared_copies::delete_copies_of(storage, ctx, &notes).await
}

/// The unit's journal row, keyed by the token: `forget_id` is the token's
/// nonce and `created_at` its propose second, so every confirm of one token
/// addresses the same row. Each target carries its prior state: after a crash
/// between the retract's two writes the entity row says `Unavailable`, and
/// recovery must not record that as the state to restore.
fn journal_entry(
    ctx: &TenantContext,
    token: &ForgetToken,
    targets: &[ParsedTarget],
    mode: ForgetMode,
    reason: &str,
    actor: &str,
    now: jiff::Timestamp,
) -> anyhow::Result<ForgetJournalEntry> {
    let created_at = jiff::Timestamp::from_second(token.created_at)
        .map_err(|_| anyhow::anyhow!("token expired/invalid: bad created_at"))?;
    let journaled: Vec<JournalTarget> = targets.iter().map(JournalTarget::from).collect();
    Ok(ForgetJournalEntry {
        tenant_id: ctx.tenant_id,
        forget_id: token.nonce,
        target_ids: serde_json::to_string(&journaled)?,
        mode: mode.as_str().to_string(),
        step_states: step_states(mode, "pending"),
        status: "in_progress".to_string(),
        reason: reason.to_string(),
        actor: actor.to_string(),
        created_at,
        updated_at: now,
        lease_version: Some(1),
        lease_expires_at: Some(now + forget_lease()),
    })
}

/// Spend the token by writing its journal row if none exists. A row already
/// there means the token was redeemed before.
async fn redeem(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    journal: &ForgetJournalEntry,
) -> anyhow::Result<()> {
    let applied = storage
        .forget_journal_insert_if_absent(ctx, journal)
        .await?;
    anyhow::ensure!(
        applied,
        "token expired/invalid: already used (forget {} was confirmed with it); re-propose",
        journal.forget_id
    );
    Ok(())
}

/// Disposition one target of a redeemed token: its scores, then the entry.
async fn dispose(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mode: ForgetMode,
    target: &ParsedTarget,
    journal: &ForgetJournalEntry,
    restorable_until: jiff::Timestamp,
    now: jiff::Timestamp,
) -> anyhow::Result<ForgottenItem> {
    authority::lower(storage, ctx, target).await?;
    let (outcome, new_state) = match mode {
        ForgetMode::Retract => {
            roll_retract_forward(storage, ctx, target, journal, restorable_until, now).await?;
            ("retracted", "unavailable")
        }
        ForgetMode::Hard => {
            hard_delete_entity(storage, ctx, target.session_id, target.object_id).await?;
            ("deleted", "deleted")
        }
    };
    Ok(ForgottenItem {
        id: target.object_id,
        outcome: outcome.to_string(),
        new_state: new_state.to_string(),
    })
}

/// Audit the forget (URS-FORGET-005).
async fn audit_forget(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mode: ForgetMode,
    table: &str,
    forgotten: &[ForgottenItem],
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    let audit = crate::types::AuditEntry {
        tenant_id: ctx.tenant_id,
        audit_id: Uuid::new_v4(),
        operation: format!("forget:{}", mode.as_str()),
        target_table: table.to_string(),
        target_id: forgotten
            .iter()
            .map(|f| f.id.to_string())
            .collect::<Vec<_>>()
            .join(","),
        session_id: Uuid::nil(),
        created_at: now,
    };
    storage.audit_put(ctx, &audit).await
}

/// Mark (`Some(forget_id)`) or unmark (`None`) everything a retract hides of
/// `entity_id` besides its own row: its side of every edge on its node, the
/// `SUPERSEDES` edges between its facts, and the facts. Every step is a mark,
/// idempotent, so a re-run after a crash converges; nothing is deleted, so
/// unmarking gives back exactly what was there.
async fn set_retracted(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
    mark: Option<Uuid>,
) -> anyhow::Result<()> {
    storage
        .entity_edges_set_retracted(ctx, session_id, entity_id, mark)
        .await?;
    storage
        .supersedes_set_retracted(ctx, entity_id, mark)
        .await?;
    storage.temporal_set_retracted(ctx, entity_id, mark).await
}

/// Clear the derived stores that name `entity_id` (Q-RET-02): they are
/// recomputed from the source data, so a retract clears them in the same unit
/// as the item and a restore leaves them to be derived again.
async fn clear_derived(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<()> {
    storage.confidence_delete_by_entity(ctx, entity_id).await?;
    storage
        .derived_cache_delete_by_entity(ctx, entity_id)
        .await?;
    Ok(())
}

/// Clear what consolidation and Dream copied out of the entity. A row that is
/// gone has nothing to go by: a hard delete clears before it deletes the row.
async fn clear_copies(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<()> {
    match storage.entity_get_by_id(ctx, session_id, entity_id).await? {
        Some(entity) => crate::derived_copies::clear_copies_of(storage, ctx, &entity).await,
        None => Ok(()),
    }
}

/// Permanently delete an entity and everything that hangs off it.
///
/// Teardown of the **graph node and all its incident edges** is a single atomic
/// engine op: [`Storage::delete_entity_node`] issues a Cypher `DETACH DELETE`
/// against the `:Entity` node, removing it together with every relationship that
/// touches it — typed edges *and* the legacy `CO_OCCURS_WITH`/`MENTIONED_IN`
/// edges, in both directions, marked by an earlier retract or not.
/// `SUPERSEDES` links the entity's `:Fact` nodes, not its own, and goes with
/// them in [`delete_facts_and_derived`]. The CQL-side rows (entity_store row,
/// confidence, temporal, derived cache) live in separate stores from the graph
/// node and are deleted explicitly below.
///
/// This is the single HARD-delete primitive, shared by [`confirm`] (hard mode)
/// and [`purge_expired_retractions`] (I9). It is idempotent: re-running it on an
/// already-deleted entity is a no-op (`DETACH DELETE` on a missing node matches
/// nothing, and `entity_delete` on a missing row is a no-op in the storage
/// model). A `CqlStorage` without a graph client (`with_graph_client`) fails
/// at `delete_entity_node` instead of leaving the edges.
pub(crate) async fn hard_delete_entity(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<()> {
    // Hidden first, so a running Dream either sees that the entity is gone or
    // has written its copies before they are cleared here. Cleared before the
    // row goes, so a crash in between is finished by recovery.
    if storage
        .entity_get_by_id(ctx, session_id, entity_id)
        .await?
        .is_some()
    {
        storage
            .entity_update_state(ctx, session_id, entity_id, MemoryState::Unavailable)
            .await?;
        clear_copies(storage, ctx, session_id, entity_id).await?;
    }

    // Its name index row and locator, then the graph node with the row and ALL
    // incident edges (typed + legacy, both directions) in one atomic DETACH
    // DELETE. Fails loud if the graph op fails (no swallow).
    crate::derived_copies::delete_row(storage, ctx, session_id, entity_id).await?;

    // Its facts and every derived row keyed by it.
    delete_facts_and_derived(storage, ctx, entity_id).await
}

/// Delete the entity's facts and the derived data naming it, so a forgotten
/// fact cannot resurface through a stale derivation. The `SUPERSEDES` edges
/// between the facts go first rather than be left pointing at facts that are
/// gone; a retract's marks on any of them go with the rows.
async fn delete_facts_and_derived(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<()> {
    for (new_event_id, old_event_id) in storage
        .edge_supersedes_list_for_entity(ctx, entity_id)
        .await?
    {
        storage
            .edge_supersedes_delete(ctx, new_event_id, old_event_id)
            .await?;
    }
    storage.temporal_delete_by_entity(ctx, entity_id).await?;
    clear_derived(storage, ctx, entity_id).await
}

/// Whether `entity_id` was forgotten and not restored, so that a new entry
/// stored under it would be hidden, or purged with the forgotten one.
pub(crate) async fn was_forgotten(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<bool> {
    Ok(storage
        .retraction_get_latest(ctx, entity_id)
        .await?
        .is_some()
        || authority::is_hidden(storage, ctx, entity_id).await?)
}

// ─── Restore ──────────────────────────────────────────────────────

/// Restore a retracted entity to its prior state, with everything the retract
/// hid. Returns whether a retraction record was found (and therefore whether
/// anything was restored).
///
/// The retract's marks are cleared first (edges, `SUPERSEDES`, facts), so
/// each comes back exactly as it was, timestamps and strengths included
/// (`restore ∘ retract = id`, MEM-04), and the authority scores the forget
/// lowered are put back. Then [`crate::entity::restore_entity`]
/// puts the state back and drops the retraction record, last, so a restore
/// that crashes part way is retried from the start. The derived stores the
/// retract cleared are derived again from the source data, not restored.
///
/// **Ordered after the forget.** A forget whose journal is still pending is
/// rolled forward and marked `completed` first, so recovery has nothing left
/// to redo and cannot undo the restore (Q-RET-04/05 make the journal row the
/// commitment point; without this the user's later restore silently lost to
/// the earlier forget). If that forget is still running (its lease is live,
/// see the module docs), or its journal cannot be finished, or a pending
/// journal cannot be read and so might name this item, the restore is refused
/// with a message to retry, rather than accepted and then lost.
pub async fn restore(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<bool> {
    complete_pending_forgets_of(storage, ctx, entity_id, purge_days, now).await?;
    let Some(rec) = storage.retraction_get_latest(ctx, entity_id).await? else {
        return finish_older_restore(storage, ctx, entity_id).await;
    };
    set_retracted(storage, ctx, rec.session_id, entity_id, None).await?;
    let forget_id = Some(rec.forget_id);
    authority::put_back(storage, ctx, rec.session_id, entity_id, forget_id).await?;
    let restored = crate::entity::restore_entity(storage, ctx, entity_id).await?;
    // The copies the forget cleared come back from the next run.
    storage
        .consolidation_request_upsert(ctx, rec.session_id)
        .await?;
    Ok(restored)
}

/// Put back the scores of an entry that an earlier release restored without
/// them, which left it hidden from search. `false` when there is no such entry.
async fn finish_older_restore(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
) -> anyhow::Result<bool> {
    if !authority::left_forgotten(storage, ctx, entity_id).await? {
        return Ok(false);
    }
    // A hard forget leaves the scores of an entry that is gone.
    let Some(owner) = storage.entity_find_session(ctx, entity_id).await? else {
        return Ok(false);
    };
    match storage.entity_get_by_id(ctx, owner, entity_id).await? {
        Some(entity) if entity.state.is_retrievable() => {
            authority::put_back(storage, ctx, owner, entity_id, None).await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Roll forward every unfinished forget journal that names `entity_id`.
async fn complete_pending_forgets_of(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entity_id: Uuid,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    for entry in storage.forget_journal_list_unfinished(ctx).await? {
        let targets = decode_targets(&entry.target_ids).map_err(|e| {
            anyhow::anyhow!(
                "restore {entity_id} refused: forget journal {} is pending and unreadable \
                 ({e}), so a forget of this item may still be completing; retry after recovery",
                entry.forget_id
            )
        })?;
        if targets.iter().any(|t| t.object_id == entity_id) {
            // A confirm still running would retract the item again after
            // this restore put it back, so its forget must
            // finish first.
            anyhow::ensure!(
                !lease_is_live(&entry, now),
                "restore {entity_id} refused: forget {} of this item is in progress \
                 (its journal was renewed at {}); retry once it finishes",
                entry.forget_id,
                entry.updated_at
            );
            let mut lease = JournalLease::of(&entry);
            lease.renew(storage, ctx, now).await.map_err(|e| {
                anyhow::anyhow!(
                    "restore {entity_id} refused: forget {} of this item is in progress \
                     ({e}); retry once it finishes",
                    entry.forget_id
                )
            })?;
            recover_journal(storage, ctx, &entry, &mut lease, purge_days, now)
                .await
                .map_err(|e| {
                    anyhow::anyhow!(
                        "restore {entity_id} refused: forget {} is still completing and \
                         could not be finished ({e}); retry",
                        entry.forget_id
                    )
                })?;
        }
    }
    Ok(())
}

// ─── Journal crash-recovery (T-FORGET-012) ────────────────────────

/// One target in a `forget_journal` entry's `target_ids` JSON.
#[derive(serde::Serialize, serde::Deserialize)]
struct JournalTarget {
    object_type: String,
    object_id: String,
    session_id: String,
    /// The item's state before the forget. Absent in journals written before
    /// it was recorded.
    #[serde(default)]
    prior_state: Option<String>,
    /// The scores the forget lowers. Absent in journals written before they
    /// were recorded.
    #[serde(default)]
    prior_authority: Option<authority::PriorAuthority>,
}

impl From<&ParsedTarget> for JournalTarget {
    fn from(t: &ParsedTarget) -> Self {
        Self {
            object_type: "entity".to_string(),
            object_id: t.object_id.to_string(),
            session_id: t.session_id.to_string(),
            prior_state: t.prior_state.as_ref().map(ToString::to_string),
            prior_authority: t.prior_authority.clone(),
        }
    }
}

/// Replay forget operations left `in_progress` by a crash mid-forget so the
/// system converges — the durability guarantee that justifies the journal
/// (Accord being unusable for atomic multi-row writes).
///
/// **Rolls forward, idempotently.** Every step of every target runs again
/// (see `roll_retract_forward`); an existing retraction record is kept, so
/// recovery never writes a duplicate, and a target already gone is a no-op for
/// its row but still has its edges and derived rows cleared. Safe to run on every
/// startup and from the maintenance job. A journal whose lease is live
/// belongs to a forget still running and is left alone (logged, not an
/// error); an abandoned one is claimed first (see the module docs). Returns
/// the number of journal entries recovered (marked `completed`).
///
/// **Fails loud.** A journal that cannot be decoded or rolled forward is left
/// `in_progress` for the next run, logged, and counted; the others are still
/// recovered, and the call then returns an error naming how many were left.
/// An undecodable journal is never read as an empty one.
pub async fn recover_unfinished_forgets(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<usize> {
    let unfinished = storage.forget_journal_list_unfinished(ctx).await?;
    let recovery = recover_journals(storage, ctx, unfinished, purge_days, now).await?;
    Ok(recovery.recovered)
}

/// What rolling journals forward did.
struct Recovery {
    recovered: usize,
    /// When the last journal still held by its lease can be taken over.
    held_until: Option<jiff::Timestamp>,
}

/// [`recover_unfinished_forgets`], for the `unfinished` journals.
async fn recover_journals(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    unfinished: Vec<ForgetJournalEntry>,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<Recovery> {
    let mut abandoned = 0usize;
    let mut recovered = 0usize;
    let mut held_until = None;
    for entry in unfinished {
        if lease_is_live(&entry, now) {
            held_until = held_until.max(Some(claimable_at(&entry)));
            tracing::info!(
                forget_id = %entry.forget_id,
                renewed_at = %entry.updated_at,
                "forget recovery: journal is held by a live forget, not recovered"
            );
            continue;
        }
        abandoned += 1;
        match take_over_and_recover(storage, ctx, &entry, purge_days, now).await {
            Ok(()) => recovered += 1,
            Err(e) => tracing::error!(
                forget_id = %entry.forget_id,
                error = %e,
                "forget recovery: journal left in_progress for retry"
            ),
        }
    }
    let left = abandoned - recovered;
    anyhow::ensure!(
        left == 0,
        "forget recovery: {left} of {abandoned} abandoned journal(s) could not be rolled \
         forward and remain in_progress ({recovered} recovered); see logs"
    );
    Ok(Recovery {
        recovered,
        held_until,
    })
}

/// Finish what permanent forgets left undone, for every tenant: roll forward
/// the hard forgets a crash interrupted, then delete the shared copies left by
/// earlier releases ([`crate::shared_copies::sweep_forgotten_copies`]). A
/// server runs this once per start, because nothing else is certain to: the
/// retention sweep is a separate job, and a user cannot forget again a note
/// that is already deleted.
///
/// Interrupted retracts are left to the retention sweep and to
/// [`restore`]: they are reversible, and nothing of theirs is lost by waiting.
///
/// Returns when to run it again if a hard forget is still held by its lease.
/// A server that crashed a moment ago leaves one, and only time tells it from a
/// forget that is still running.
///
/// **Continues, then fails loud**, like the two parts it runs.
pub async fn finish_permanent_forgets(
    storage: &(impl Storage + ?Sized),
    origin: &str,
    now: jiff::Timestamp,
) -> anyhow::Result<Option<jiff::Timestamp>> {
    let held_until = recover_hard_forgets(storage, origin, now).await;
    let swept = crate::shared_copies::sweep_forgotten_copies(storage, origin).await;
    match (held_until, swept) {
        (Ok(held_until), Ok(_)) => Ok(held_until),
        (Err(e), Ok(_)) | (Ok(_), Err(e)) => Err(e),
        (Err(r), Err(s)) => Err(anyhow::anyhow!("{r:#}; and {s:#}")),
    }
}

/// Roll forward every tenant's abandoned hard forgets. Returns when the last
/// one still held by its lease can be taken over.
async fn recover_hard_forgets(
    storage: &(impl Storage + ?Sized),
    origin: &str,
    now: jiff::Timestamp,
) -> anyhow::Result<Option<jiff::Timestamp>> {
    let mut held_until = None;
    let mut failures = 0usize;
    for tenant_id in storage.unfinished_hard_forget_tenants().await? {
        let ctx = TenantContext {
            tenant_id,
            session_origin: origin.to_string(),
        };
        let recovery = async {
            let mut unfinished = storage.forget_journal_list_unfinished(&ctx).await?;
            unfinished.retain(|entry| entry.mode != ForgetMode::Retract.as_str());
            // The purge window applies to retracts only.
            recover_journals(storage, &ctx, unfinished, 0, now).await
        };
        match recovery.await {
            Ok(recovery) => {
                held_until = held_until.max(recovery.held_until);
                if recovery.recovered > 0 {
                    tracing::info!(
                        %tenant_id,
                        recovered = recovery.recovered,
                        "forget recovery: interrupted permanent forgets finished"
                    );
                }
            }
            Err(e) => {
                failures += 1;
                tracing::error!(
                    %tenant_id,
                    error = %format!("{e:#}"),
                    "forget recovery: tenant has permanent forgets that are not finished"
                );
            }
        }
    }
    anyhow::ensure!(
        failures == 0,
        "forget recovery: {failures} tenant(s) have permanent forgets that could not be \
         finished; see logs"
    );
    Ok(held_until)
}

/// Take an abandoned journal's lease, then roll it forward. Losing the lease
/// means another actor took it first; that is an error here, so the journal
/// is reported as not recovered by this run rather than counted.
async fn take_over_and_recover(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entry: &ForgetJournalEntry,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    let mut lease = JournalLease::of(entry);
    lease.renew(storage, ctx, now).await?;
    recover_journal(storage, ctx, entry, &mut lease, purge_days, now).await
}

/// Roll one journal forward under a held lease and mark it `completed`.
async fn recover_journal(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    entry: &ForgetJournalEntry,
    lease: &mut JournalLease,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    let mode = match entry.mode.as_str() {
        "hard" => ForgetMode::Hard,
        "retract" => ForgetMode::Retract,
        other => anyhow::bail!("unknown forget mode {other:?}"),
    };
    let targets = decode_targets(&entry.target_ids)?;
    for t in &targets {
        lease.renew(storage, ctx, jiff::Timestamp::now()).await?;
        authority::lower(storage, ctx, t).await?;
        recover_entity_target(storage, ctx, mode, t, entry, purge_days, now).await?;
    }
    if mode == ForgetMode::Hard {
        // For every target, gone already or not: the crash may have come
        // after the note was deleted and before its shared copies were.
        lease.renew(storage, ctx, jiff::Timestamp::now()).await?;
        delete_shared_copies(storage, ctx, &targets).await?;
    }
    storage
        .forget_journal_update_status(
            ctx,
            entry.forget_id,
            "completed",
            r#"{"recovered":"done"}"#,
            now,
        )
        .await
}

/// A journal target with its ids parsed.
pub(crate) struct ParsedTarget {
    pub(crate) object_id: Uuid,
    pub(crate) session_id: Uuid,
    prior_state: Option<MemoryState>,
    prior_authority: Option<authority::PriorAuthority>,
}

/// Decode a journal's `target_ids`. Any malformed part is an error: only
/// entities are journaled in v1, so another object type means the row is not
/// one this code wrote.
pub(crate) fn decode_targets(target_ids: &str) -> anyhow::Result<Vec<ParsedTarget>> {
    let targets: Vec<JournalTarget> = serde_json::from_str(target_ids)
        .map_err(|e| anyhow::anyhow!("undecodable target_ids: {e}"))?;
    targets
        .into_iter()
        .map(|t| {
            anyhow::ensure!(
                t.object_type == "entity",
                "unsupported object type {:?}",
                t.object_type
            );
            Ok(ParsedTarget {
                object_id: Uuid::parse_str(&t.object_id)
                    .map_err(|e| anyhow::anyhow!("bad object_id {:?}: {e}", t.object_id))?,
                session_id: Uuid::parse_str(&t.session_id)
                    .map_err(|e| anyhow::anyhow!("bad session_id {:?}: {e}", t.session_id))?,
                prior_state: t
                    .prior_state
                    .as_deref()
                    .map(crate::entity::parse_memory_state)
                    .transpose()?,
                prior_authority: t.prior_authority,
            })
        })
        .collect()
}

/// Idempotently finish the disposition of a single entity target.
#[allow(clippy::too_many_arguments)]
async fn recover_entity_target(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    mode: ForgetMode,
    target: &ParsedTarget,
    entry: &ForgetJournalEntry,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    let (session_id, object_id) = (target.session_id, target.object_id);
    match mode {
        ForgetMode::Retract => {
            let restorable_until = now
                .checked_add(jiff::Span::new().hours((purge_days as i64) * 24))
                .expect("timestamp arithmetic stays in range");
            roll_retract_forward(storage, ctx, target, entry, restorable_until, now).await?;
        }
        ForgetMode::Hard => {
            // Facts are stored by note, not by session, so a note that moved
            // away would lose them. An error here leaves the journal open.
            if !storage
                .entity_row_exists(ctx, session_id, object_id)
                .await?
                && !crate::shared_copies::note_is_gone(storage, ctx, object_id).await?
            {
                tracing::warn!(
                    entity_id = %object_id,
                    %session_id,
                    "forget recovery: the item now lives in another session and is kept"
                );
                return Ok(());
            }
            // With the row gone the rest still runs: the crash can have come
            // between the row and its facts.
            hard_delete_entity(storage, ctx, session_id, object_id).await?;
        }
    }
    Ok(())
}

/// Run a retract unit to its end from wherever a crash left it: mark the
/// item's edges, `SUPERSEDES` links and facts, clear its derived rows, then
/// retract the item itself (Q-RET-04/05: the journal rolls forward).
///
/// Every step is idempotent and every step runs. A retraction record that
/// already exists is kept, never duplicated, but the steps after it still
/// run: skipping the target because its record exists is what left derived
/// rows naming a retracted item live for good (Lean: the defect is
/// `prefix_guarded_recovery_leaves_derived_live`, this fix is
/// `fixed_recovery_rolls_forward`). An entity row that is gone has
/// nothing to retract, but its edges and facts are still marked and its
/// derived rows cleared.
async fn roll_retract_forward(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    target: &ParsedTarget,
    entry: &ForgetJournalEntry,
    restorable_until: jiff::Timestamp,
    now: jiff::Timestamp,
) -> anyhow::Result<()> {
    let (session_id, object_id) = (target.session_id, target.object_id);
    // Before the marks, which hide the edges that lead to the copies.
    clear_copies(storage, ctx, session_id, object_id).await?;
    set_retracted(storage, ctx, session_id, object_id, Some(entry.forget_id)).await?;
    clear_derived(storage, ctx, object_id).await?;
    if let Some(entity) = storage.entity_get_by_id(ctx, session_id, object_id).await? {
        if storage
            .retraction_get_latest(ctx, object_id)
            .await?
            .is_none()
        {
            let rec = RetractionRecord {
                object_id,
                object_type: "entity".to_string(),
                session_id,
                retracted_at: now,
                reason: entry.reason.clone(),
                actor: entry.actor.clone(),
                prior_state: recovery_prior_state(target, &entity)?.to_string(),
                restorable_until,
                forget_id: entry.forget_id,
            };
            crate::entity::apply_retraction(storage, ctx, &rec).await?;
        } else if entity.state != MemoryState::Unavailable {
            storage
                .entity_update_state(ctx, session_id, object_id, MemoryState::Unavailable)
                .await?;
        }
        // Again now that the item is hidden, for a run that read it before
        // and wrote its copies after the first pass.
        clear_copies(storage, ctx, session_id, object_id).await?;
    }
    Ok(())
}

/// The state recovery records as the item's prior state: the journal's.
///
/// A journal written before the prior state was journaled falls back to the
/// row, which holds it until the retract's first write. If the row is already
/// `Unavailable` with no retraction record, the crash fell between the two
/// writes and the prior state is lost; recording `Unavailable` would make the
/// forget irreversible in silence, so this refuses and the journal stays
/// pending for an operator.
fn recovery_prior_state(
    target: &ParsedTarget,
    entity: &EntityEntry,
) -> anyhow::Result<MemoryState> {
    if let Some(prior) = &target.prior_state {
        return Ok(prior.clone());
    }
    anyhow::ensure!(
        entity.state != MemoryState::Unavailable,
        "entity {}: the journal predates recorded prior states and the item is already \
         Unavailable with no retraction record; its prior state is unknown, refusing to \
         record Unavailable",
        entity.entity_id
    );
    Ok(entity.state.clone())
}

// ─── Purge sweep (I9) ─────────────────────────────────────────────

/// Hard-purge every retraction whose restore window has elapsed.
///
/// For each record returned by [`Storage::retraction_list_purgeable`] (all of
/// which are past their `restorable_until`), this permanently removes the
/// underlying object and then deletes the retraction record itself, so the
/// audit row for an expired retraction does not linger forever.
///
/// Disposition by object type:
/// - `"entity"` → `hard_delete_entity` (edges + entity + derived rows), then
///   its shared copies, all of a sweep's in one pass over the stored shares.
///   The record is deleted last, so a sweep that stops part way is redone.
/// - anything else → **skipped with a logged warning** in v1 (no other object
///   type is retractable through the forget tool yet). The retraction record is
///   still deleted so the sweep is eventually consistent.
///
/// **Continues, then fails loud.** A failure on one record (bad delete,
/// transient storage error) is logged and the sweep continues to the next
/// record so a single poisoned row can't stall purging. If any record failed,
/// the call then returns an error naming how many, so a partial purge is never
/// reported as a clean one; the failed records stay for the next run.
///
/// Returns the number of records purged when every one was.
pub async fn purge_expired_retractions(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    now: jiff::Timestamp,
) -> anyhow::Result<usize> {
    let purgeable = storage.retraction_list_purgeable(ctx, now).await?;
    let total = purgeable.len();
    let mut purged = 0usize;
    let mut failures = 0usize;
    let mut record_failed = |rec: &RetractionRecord, e: anyhow::Error| {
        failures += 1;
        tracing::warn!(
            object_id = %rec.object_id,
            object_type = %rec.object_type,
            error = %format!("{e:#}"),
            "purge: record failed; continuing sweep"
        );
    };

    let mut gone = Vec::with_capacity(total);
    for rec in purgeable {
        match purge_object(storage, ctx, &rec).await {
            Ok(()) => gone.push(rec),
            Err(e) => record_failed(&rec, e),
        }
    }
    let notes = gone
        .iter()
        .filter(|rec| rec.object_type == "entity")
        .map(|rec| rec.object_id)
        .collect();
    let copies = crate::shared_copies::delete_copies_of(storage, ctx, &notes).await;
    for rec in gone {
        // Without its shared copies deleted, an entity is not purged yet.
        let done = match &copies {
            Err(e) if rec.object_type == "entity" => {
                Err(anyhow::anyhow!("its shared copies were not deleted: {e:#}"))
            }
            _ => {
                storage
                    .retraction_delete(ctx, rec.object_id, rec.retracted_at)
                    .await
            }
        };
        match done {
            Ok(()) => purged += 1,
            Err(e) => record_failed(&rec, e),
        }
    }

    anyhow::ensure!(
        failures == 0,
        "purge: {failures} of {total} purgeable record(s) failed and remain \
         ({purged} purged); see logs"
    );
    Ok(purged)
}

/// Hard-delete the object of one expired retraction, when it is an entity. The
/// caller drops the retraction record.
async fn purge_object(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    rec: &crate::types::RetractionRecord,
) -> anyhow::Result<()> {
    if rec.object_type == "entity" {
        hard_delete_entity(storage, ctx, rec.session_id, rec.object_id).await?;
    } else {
        // v1: only entities are retractable through the forget tool. Other
        // object types have no hard-delete primitive here yet, so skip the
        // object teardown but still drop the expired record (observable).
        tracing::warn!(
            object_id = %rec.object_id,
            object_type = %rec.object_type,
            "purge: non-entity object type has no hard-delete path in v1; \
             dropping retraction record only"
        );
    }
    Ok(())
}

// ─── Retention sweep across tenants ───────────────────────────────

/// What a retention sweep did for one tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TenantSweepOutcome {
    pub tenant_id: Uuid,
    /// Expired retractions hard-purged.
    pub purged: usize,
    /// Unfinished forget journals rolled forward.
    pub recovered: usize,
}

/// The outcome of [`sweep_registered_tenants`]: every tenant swept, and every
/// tenant whose sweep failed with why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionSweepReport {
    pub swept: Vec<TenantSweepOutcome>,
    pub failed: Vec<(Uuid, String)>,
    /// Shared copies left by permanent forgets of earlier releases.
    pub shared_copies: crate::shared_copies::SharedCopySweep,
    /// Why that part did not finish, if it did not.
    pub shared_copies_error: Option<String>,
}

/// Run the retention sweep (purge expired retractions, then roll forward
/// unfinished forgets) for every tenant in the tenant registry, then delete the
/// shared copies left by forgets of earlier releases
/// ([`crate::shared_copies::sweep_forgotten_copies`]), in one pass for all.
///
/// Every registered tenant is swept, archived ones included: an archived
/// tenant's data still has to leave on time. A tenant whose sweep fails is
/// logged at ERROR and listed in [`RetentionSweepReport::failed`], and the
/// sweep goes on to the next; the caller decides how to fail. A registry
/// that cannot be read is an error, never an empty sweep.
pub async fn sweep_registered_tenants(
    storage: &(impl Storage + ?Sized),
    origin: &str,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<RetentionSweepReport> {
    let tenants = storage
        .tenant_registry_list()
        .await
        .map_err(|e| anyhow::anyhow!("retention sweep: listing the tenant registry: {e}"))?;
    if tenants.is_empty() {
        tracing::warn!("retention sweep: the tenant registry lists no tenants; nothing to sweep");
    }
    let mut report = RetentionSweepReport::default();
    for registration in tenants {
        let ctx = TenantContext {
            tenant_id: registration.tenant_id,
            session_origin: origin.to_string(),
        };
        match sweep_tenant(storage, &ctx, purge_days, now).await {
            Ok(outcome) => {
                tracing::info!(
                    tenant_id = %outcome.tenant_id,
                    status = registration.status.as_str(),
                    purged = outcome.purged,
                    recovered = outcome.recovered,
                    "retention sweep: tenant swept"
                );
                report.swept.push(outcome);
            }
            Err(e) => {
                tracing::error!(
                    tenant_id = %ctx.tenant_id,
                    error = %e,
                    "retention sweep: tenant failed"
                );
                report.failed.push((ctx.tenant_id, format!("{e:#}")));
            }
        }
    }
    match crate::shared_copies::sweep_forgotten_copies(storage, origin).await {
        Ok(swept) => report.shared_copies = swept,
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "retention sweep: shared copies failed");
            report.shared_copies_error = Some(format!("{e:#}"));
        }
    }
    Ok(report)
}

/// Sweep one tenant. Recovery runs even when the purge failed, so one stuck
/// retraction does not also leave every pending forget pending; both
/// failures are reported.
async fn sweep_tenant(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    purge_days: u32,
    now: jiff::Timestamp,
) -> anyhow::Result<TenantSweepOutcome> {
    let purged = purge_expired_retractions(storage, ctx, now).await;
    let recovered = recover_unfinished_forgets(storage, ctx, purge_days, now).await;
    match (purged, recovered) {
        (Ok(purged), Ok(recovered)) => Ok(TenantSweepOutcome {
            tenant_id: ctx.tenant_id,
            purged,
            recovered,
        }),
        (Err(p), Ok(_)) => Err(p),
        (Ok(_), Err(r)) => Err(r),
        (Err(p), Err(r)) => Err(anyhow::anyhow!("{p:#}; and {r:#}")),
    }
}

// ─── Integrity sweep (I8) ─────────────────────────────────────────

/// Outcome of an [`integrity_sweep`]: how many typed edges were scanned, how
/// many were found dangling (pointing at a missing or retracted entity), and
/// how many were repaired (deleted) when `repair` was set.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct IntegrityReport {
    pub scanned_edges: usize,
    pub dangling_edges: usize,
    pub repaired: usize,
}

/// Scan all typed edges and detect (optionally repair) dangling ones.
///
/// An edge is **dangling** if either endpoint (`src` or `dst`) fails to resolve
/// to a *retrievable* entity — i.e. the entity is missing entirely, or it is
/// present but in a non-retrievable state (`MemoryState::is_retrievable` is
/// false, e.g. `Unavailable` after a retraction). Such an edge would otherwise
/// surface a forgotten/absent fact through graph traversal.
///
/// When `repair` is true, each dangling edge is deleted via
/// [`Storage::typed_edge_delete`]. An endpoint is looked up in the edge's own
/// session first, then wherever it is stored.
///
/// Read-only when `repair` is false. Returns counts in an [`IntegrityReport`].
pub async fn integrity_sweep(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    repair: bool,
) -> anyhow::Result<IntegrityReport> {
    let edges = storage.typed_edge_list_all(ctx).await?;
    let mut report = IntegrityReport {
        scanned_edges: edges.len(),
        ..IntegrityReport::default()
    };

    for edge in edges {
        let src_ok = endpoint_retrievable(storage, ctx, edge.session_id, edge.src_id).await?;
        let dst_ok = endpoint_retrievable(storage, ctx, edge.session_id, edge.dst_id).await?;
        if src_ok && dst_ok {
            continue;
        }
        report.dangling_edges += 1;
        if repair {
            let deleted = storage
                .typed_edge_delete(
                    ctx,
                    edge.session_id,
                    edge.src_id,
                    &edge.edge_type,
                    edge.dst_id,
                )
                .await?;
            report.repaired += usize::from(deleted);
        }
    }

    Ok(report)
}

/// Whether `entity_id` resolves, from `session_id`, to an entity that both exists
/// and is currently retrievable (not retracted/`Unavailable`).
async fn endpoint_retrievable(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    session_id: Uuid,
    entity_id: Uuid,
) -> anyhow::Result<bool> {
    let entity = crate::item_locator::find_entity(storage, ctx, session_id, entity_id).await?;
    Ok(entity.is_some_and(|entity| entity.state.is_retrievable()))
}

#[cfg(test)]
mod authority_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::mock::MockStorage;
    use crate::types::{MemoryState, RetractionRecord, TemporalEvent, TypedEdge};

    const KEY: &[u8] = b"forget-test-key-0000000000000000";

    fn ctx() -> TenantContext {
        TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        }
    }

    async fn put_entity(
        store: &MockStorage,
        ctx: &TenantContext,
        session_id: Uuid,
        name: &str,
        snippet: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let entry = EntityEntry {
            tenant_id: ctx.tenant_id,
            entity_id: id,
            session_id,
            entity_name: name.to_string(),
            entity_type: "concept".to_string(),
            source_fold_id: None,
            context_snippet: snippet.to_string(),
            entity_embedding: None,
            confidence: 1.0,
            state: MemoryState::Active,
            created_at: jiff::Timestamp::now(),
            description: None,
            description_embedding: None,
            tags: Vec::new(),
            properties: serde_json::Value::Null,
            content_hash: None,
            updated_at: None,
            scope: Default::default(),
            ingested_by_session: None,
        };
        store.entity_put(ctx, &entry).await.unwrap();
        id
    }

    async fn add_typed_edge(
        store: &MockStorage,
        ctx: &TenantContext,
        session_id: Uuid,
        src: Uuid,
        edge_type: &str,
        dst: Uuid,
    ) {
        store.typed_edges.lock().await.push(TypedEdge {
            tenant_id: ctx.tenant_id,
            session_id,
            src_id: src,
            edge_type: edge_type.to_string(),
            dst_id: dst,
            weight: 1.0,
            metadata: None,
            created_at: jiff::Timestamp::now(),
        });
    }

    #[tokio::test]
    async fn token_roundtrip_and_ttl() {
        let token = ForgetToken {
            candidates: vec![CandidateRef {
                object_id: Uuid::new_v4(),
                object_type: "entity".into(),
                session_id: Uuid::new_v4(),
                content_hash: "abc".into(),
            }],
            scope_hash: "scope".into(),
            created_at: jiff::Timestamp::now().as_second(),
            tenant_id: Uuid::new_v4(),
            actor: "test".into(),
            nonce: Uuid::new_v4(),
        };
        let encoded = encode(&token, KEY).unwrap();
        let decoded = decode(&encoded, KEY, 600, jiff::Timestamp::now()).unwrap();
        assert_eq!(decoded, token);

        // Wrong key fails.
        assert!(
            decode(
                &encoded,
                b"different-key-aaaaaaaaaaaaaaaaaaa",
                600,
                jiff::Timestamp::now()
            )
            .is_err()
        );

        // Expired fails.
        let later = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().seconds(601))
            .expect("timestamp arithmetic stays in range");
        assert!(decode(&encoded, KEY, 600, later).is_err());
    }

    // RFC 4231 test cases 2 and 6 (a short key; a key longer than a block).
    #[test]
    fn hmac_sha256_matches_rfc_4231() {
        assert_eq!(
            hmac_sha256(b"Jefe", b"what do ya want for nothing?").unwrap(),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )
            .unwrap(),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    // A v2 token minted by any build must verify on any other: the encoding
    // of a fixed token is pinned byte for byte, and the pinned string decodes.
    #[test]
    fn v2_token_encoding_is_pinned() {
        let token = ForgetToken {
            candidates: vec![CandidateRef {
                object_id: Uuid::from_u128(1),
                object_type: "entity".into(),
                session_id: Uuid::from_u128(2),
                content_hash: "abc".into(),
            }],
            scope_hash: "scope".into(),
            created_at: 1_793_000_000,
            tenant_id: Uuid::from_u128(3),
            actor: "test".into(),
            nonce: Uuid::from_u128(4),
        };
        const PINNED: &str = "v2.7b2263616e64696461746573223a5b7b226f626a6563745f6964223a2230303030303030302d303030302d303030302d303030302d303030303030303030303031222c226f626a6563745f74797065223a22656e74697479222c2273657373696f6e5f6964223a2230303030303030302d303030302d303030302d303030302d303030303030303030303032222c22636f6e74656e745f68617368223a22616263227d5d2c2273636f70655f68617368223a2273636f7065222c22637265617465645f6174223a313739333030303030302c2274656e616e745f6964223a2230303030303030302d303030302d303030302d303030302d303030303030303030303033222c226163746f72223a2274657374222c226e6f6e6365223a2230303030303030302d303030302d303030302d303030302d303030303030303030303034227d.5a5708c1c5e5c65788fadbc1b9c80198bea2ed38ee545978da4bfbbe1ac955fa";
        assert_eq!(encode(&token, KEY).unwrap(), PINNED);
        let at = jiff::Timestamp::from_second(1_793_000_000).unwrap();
        assert_eq!(decode(PINNED, KEY, 600, at).unwrap(), token);
    }

    #[tokio::test]
    async fn propose_returns_ranked_candidates_and_mutates_nothing() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        put_entity(
            &store,
            &ctx,
            sid,
            "outbound port exhaustion",
            "sockets held",
        )
        .await;
        put_entity(&store, &ctx, sid, "unrelated topic", "nothing here").await;

        let before_entities = store.entities.lock().await.len();
        let before_retractions = store.retractions.lock().await.len();

        let res = propose(
            &store,
            &ctx,
            sid,
            "outbound port",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        assert!(!res.candidates.is_empty(), "should find candidates");
        assert!(res.candidates.iter().any(|c| c.name.contains("outbound")));
        // Token decodes.
        assert!(decode(&res.forget_token, KEY, 600, jiff::Timestamp::now()).is_ok());
        // Nothing mutated.
        assert_eq!(store.entities.lock().await.len(), before_entities);
        assert_eq!(store.retractions.lock().await.len(), before_retractions);
        assert!(store.forget_journal.lock().await.is_empty());
    }

    #[tokio::test]
    async fn confirm_retract_hides_entity_writes_record_and_journal_and_audit() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Secret Fact", "to forget").await;

        let res = propose(
            &store,
            &ctx,
            sid,
            "Secret Fact",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        let now = jiff::Timestamp::now();
        let confirmed = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false,
            "user said forget",
            "tester",
            KEY,
            600,
            7,
            25,
            now,
        )
        .await
        .unwrap();

        assert_eq!(confirmed.forgotten.len(), 1);
        assert_eq!(confirmed.forgotten[0].new_state, "unavailable");
        assert!(confirmed.skipped.is_empty());
        assert!(confirmed.restorable_until.is_some());

        // Entity moved to Unavailable + excluded from phonetic recall.
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entity.state, MemoryState::Unavailable);
        let recall = store
            .entity_find_phonetic(&ctx, sid, "secret")
            .await
            .unwrap();
        assert!(recall.iter().all(|e| e.entity_id != id));

        // Retraction record written.
        assert!(
            store
                .retraction_get_latest(&ctx, id)
                .await
                .unwrap()
                .is_some()
        );

        // Journal completed.
        let journal = store
            .forget_journal_get(&ctx, confirmed.forget_id)
            .await
            .unwrap()
            .expect("journal entry present");
        assert_eq!(journal.status, "completed");
        assert_eq!(journal.mode, "retract");

        // Audit row written.
        let audits = store.audit_entries.lock().await;
        assert!(audits.iter().any(|a| a.operation == "forget:retract"));
    }

    #[tokio::test]
    async fn confirm_hard_deletes_entity_and_edges() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Throwaway", "delete me").await;
        let other = Uuid::new_v4();
        add_typed_edge(&store, &ctx, sid, id, "RELATES_TO", other).await;
        add_typed_edge(&store, &ctx, sid, other, "RELATES_TO", id).await;

        let res = propose(
            &store,
            &ctx,
            sid,
            "Throwaway",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        let confirmed = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Hard,
            false,
            "purge",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        assert_eq!(confirmed.forgotten.len(), 1);
        assert_eq!(confirmed.forgotten[0].new_state, "deleted");
        assert!(confirmed.restorable_until.is_none());

        // Entity gone.
        assert!(
            store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .is_none()
        );
        // No surviving typed edge references it.
        assert!(
            store
                .typed_edge_list_from(&ctx, sid, id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .typed_edge_list_to(&ctx, sid, id)
                .await
                .unwrap()
                .is_empty()
        );
        let remaining = store.typed_edges.lock().await;
        assert!(
            remaining.iter().all(|e| e.src_id != id && e.dst_id != id),
            "no edge should reference the deleted entity"
        );
    }

    #[tokio::test]
    async fn toctou_changed_candidate_is_skipped() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Mutable", "original snippet").await;

        let res = propose(
            &store,
            &ctx,
            sid,
            "Mutable",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        // Mutate content between propose and confirm (changes the hash).
        {
            let mut entities = store.entities.lock().await;
            let e = entities.iter_mut().find(|e| e.entity_id == id).unwrap();
            e.context_snippet = "DIFFERENT now".to_string();
        }

        let confirmed = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        assert!(confirmed.forgotten.is_empty());
        assert_eq!(confirmed.skipped.len(), 1);
        assert_eq!(confirmed.skipped[0].reason, "changed since proposed");
        // Entity untouched.
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entity.state, MemoryState::Active);
    }

    #[tokio::test]
    async fn expired_token_confirm_errors() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Old", "stale").await;

        let propose_time = jiff::Timestamp::now();
        let res = propose(&store, &ctx, sid, "Old", &[], 10, 50, 25, KEY, propose_time)
            .await
            .unwrap();

        let later = propose_time
            .checked_add(jiff::Span::new().seconds(601))
            .expect("timestamp arithmetic stays in range");
        let err = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            later,
        )
        .await;
        assert!(err.is_err());
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("token expired/invalid")
        );
    }

    #[tokio::test]
    async fn high_impact_without_ack_is_skipped() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Hub", "central node").await;
        // Give it 3 edges and use a threshold of 2 -> high impact.
        for _ in 0..3 {
            add_typed_edge(&store, &ctx, sid, id, "RELATES_TO", Uuid::new_v4()).await;
        }

        let res = propose(
            &store,
            &ctx,
            sid,
            "Hub",
            &[],
            10,
            50,
            2,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        assert!(res.candidates.iter().any(|c| c.high_impact));

        let confirmed = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false, // no ack
            "r",
            "tester",
            KEY,
            600,
            7,
            2,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        assert!(confirmed.forgotten.is_empty());
        assert_eq!(confirmed.skipped.len(), 1);
        assert_eq!(
            confirmed.skipped[0].reason,
            "high-impact requires acknowledgement"
        );
    }

    #[tokio::test]
    async fn restore_brings_retracted_entity_back() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Comeback", "restore me").await;
        // Put it in Dormant so restore must read the prior state.
        store
            .entity_update_state(&ctx, sid, id, MemoryState::Dormant)
            .await
            .unwrap();

        let res = propose(
            &store,
            &ctx,
            sid,
            "Comeback",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        // Retracted.
        assert_eq!(
            store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .unwrap()
                .state,
            MemoryState::Unavailable
        );

        let restored = restore(&store, &ctx, id, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert!(restored);
        assert_eq!(
            store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .unwrap()
                .state,
            MemoryState::Dormant
        );

        // Restoring again finds no record.
        assert!(
            !restore(&store, &ctx, id, 7, jiff::Timestamp::now())
                .await
                .unwrap()
        );
    }

    async fn put_retraction(
        store: &MockStorage,
        ctx: &TenantContext,
        session_id: Uuid,
        object_id: Uuid,
        retracted_at: jiff::Timestamp,
        restorable_until: jiff::Timestamp,
    ) {
        store
            .retraction_put(
                ctx,
                &RetractionRecord {
                    object_id,
                    object_type: "entity".to_string(),
                    session_id,
                    retracted_at,
                    reason: "test".to_string(),
                    actor: "tester".to_string(),
                    prior_state: "active".to_string(),
                    restorable_until,
                    forget_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn purge_removes_expired_entity_and_record_but_spares_future() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let now = jiff::Timestamp::now();

        // Expired (past restore window) -> should be purged.
        let expired_id = put_entity(&store, &ctx, sid, "Expired", "gone soon").await;
        put_retraction(
            &store,
            &ctx,
            sid,
            expired_id,
            now.checked_sub(jiff::Span::new().hours(10 * 24))
                .expect("timestamp arithmetic stays in range"),
            now.checked_sub(jiff::Span::new().hours(24))
                .expect("timestamp arithmetic stays in range"),
        )
        .await;

        // Still within restore window -> must be spared.
        let future_id = put_entity(&store, &ctx, sid, "Future", "still restorable").await;
        put_retraction(
            &store,
            &ctx,
            sid,
            future_id,
            now.checked_sub(jiff::Span::new().hours(24))
                .expect("timestamp arithmetic stays in range"),
            now.checked_add(jiff::Span::new().hours(5 * 24))
                .expect("timestamp arithmetic stays in range"),
        )
        .await;

        let purged = purge_expired_retractions(&store, &ctx, now).await.unwrap();
        assert_eq!(purged, 1, "exactly one record is past its restore window");

        // Expired entity and its retraction record are gone.
        assert!(
            store
                .entity_get_by_id(&ctx, sid, expired_id)
                .await
                .unwrap()
                .is_none(),
            "expired entity hard-deleted"
        );
        assert!(
            store
                .retraction_get_latest(&ctx, expired_id)
                .await
                .unwrap()
                .is_none(),
            "expired retraction record removed"
        );

        // The not-yet-expired one is untouched.
        assert!(
            store
                .entity_get_by_id(&ctx, sid, future_id)
                .await
                .unwrap()
                .is_some(),
            "future-window entity spared"
        );
        assert!(
            store
                .retraction_get_latest(&ctx, future_id)
                .await
                .unwrap()
                .is_some(),
            "future-window retraction record spared"
        );
    }

    #[tokio::test]
    async fn integrity_sweep_detects_then_repairs_dangling_edge() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();

        let a = put_entity(&store, &ctx, sid, "Alpha", "alive").await;
        let b = put_entity(&store, &ctx, sid, "Beta", "to retract").await;
        add_typed_edge(&store, &ctx, sid, a, "RELATES_TO", b).await;

        // Clean graph: both endpoints retrievable -> no dangling edges.
        let clean = integrity_sweep(&store, &ctx, false).await.unwrap();
        assert_eq!(clean.scanned_edges, 1);
        assert_eq!(clean.dangling_edges, 0);
        assert_eq!(clean.repaired, 0);

        // Retract Beta (Unavailable -> not retrievable). The edge now dangles.
        store
            .entity_update_state(&ctx, sid, b, MemoryState::Unavailable)
            .await
            .unwrap();

        let detected = integrity_sweep(&store, &ctx, false).await.unwrap();
        assert_eq!(detected.scanned_edges, 1);
        assert_eq!(detected.dangling_edges, 1);
        assert_eq!(detected.repaired, 0, "report-only mode mutates nothing");
        // Edge still present after a non-repair scan.
        assert_eq!(store.typed_edges.lock().await.len(), 1);

        // Repair pass deletes the dangling edge.
        let repaired = integrity_sweep(&store, &ctx, true).await.unwrap();
        assert_eq!(repaired.dangling_edges, 1);
        assert_eq!(repaired.repaired, 1);

        // Re-scan now reports a clean graph.
        let after = integrity_sweep(&store, &ctx, false).await.unwrap();
        assert_eq!(after.scanned_edges, 0);
        assert_eq!(after.dangling_edges, 0);
    }

    // ─── Journal crash-recovery (T-FORGET-012) ───────────────────────

    #[allow(clippy::too_many_arguments)]
    async fn put_journal(
        store: &MockStorage,
        ctx: &TenantContext,
        forget_id: Uuid,
        targets: &[(Uuid, Uuid)], // (object_id, session_id)
        mode: &str,
        status: &str,
        created_at: jiff::Timestamp,
    ) {
        let arr: Vec<_> = targets
            .iter()
            .map(|(oid, sid)| {
                serde_json::json!({
                    "object_type": "entity",
                    "object_id": oid.to_string(),
                    "session_id": sid.to_string(),
                })
            })
            .collect();
        store
            .forget_journal_put(
                ctx,
                &ForgetJournalEntry {
                    tenant_id: ctx.tenant_id,
                    forget_id,
                    target_ids: serde_json::to_string(&arr).unwrap(),
                    mode: mode.to_string(),
                    step_states: "{}".to_string(),
                    status: status.to_string(),
                    reason: "test".to_string(),
                    actor: "tester".to_string(),
                    created_at,
                    updated_at: created_at,
                    // Left by a forget that crashed: its lease ran out.
                    lease_version: Some(1),
                    lease_expires_at: Some(
                        created_at
                            .checked_sub(
                                jiff::Span::new().seconds(FORGET_LEASE_SKEW_MARGIN_SECS + 1),
                            )
                            .expect("timestamp arithmetic stays in range"),
                    ),
                },
            )
            .await
            .unwrap();
    }

    /// A time after the lease of any forget started by now has run out, as
    /// on a restart after a crash.
    fn after_lease() -> jiff::Timestamp {
        jiff::Timestamp::now()
            .checked_add(forget_lease())
            .expect("timestamp arithmetic stays in range")
            .checked_add(jiff::Span::new().seconds(FORGET_LEASE_SKEW_MARGIN_SECS + 1))
            .expect("timestamp arithmetic stays in range")
    }

    // T1 (starter): no unfinished journals → no-op, returns 0.
    #[tokio::test]
    async fn recover_no_unfinished_journals_is_noop() {
        let store = MockStorage::new();
        let ctx = ctx();
        let n = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(n, 0);
    }

    // T2: in_progress retract journal + live target → entity retracted
    // (Unavailable + retraction record) and the journal is marked completed.
    #[tokio::test]
    async fn recover_completes_inprogress_retract() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "doomed concept", "snip").await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "retract",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;

        let n = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(n, 1);
        let e = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(e.state, MemoryState::Unavailable);
        assert!(
            store
                .retraction_get_latest(&ctx, id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .forget_journal_list_unfinished(&ctx)
                .await
                .unwrap()
                .is_empty()
        );
    }

    // T3: in_progress hard journal + live target → entity hard-deleted.
    #[tokio::test]
    async fn recover_completes_inprogress_hard() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "doomed hard", "snip").await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "hard",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;

        let n = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(
            store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .is_none()
        );
    }

    // T4 (idempotency driver): crash AFTER retraction but before the status
    // write → recovery must NOT write a second retraction record.
    #[tokio::test]
    async fn recover_is_idempotent_when_already_retracted() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "already gone", "snip").await;
        let original_ts = jiff::Timestamp::now();
        put_retraction(
            &store,
            &ctx,
            sid,
            id,
            original_ts,
            original_ts
                .checked_add(jiff::Span::new().hours(7 * 24))
                .expect("timestamp arithmetic stays in range"),
        )
        .await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "retract",
            "in_progress",
            original_ts,
        )
        .await;

        // Recover with a LATER clock; if it wrongly re-retracted, the latest
        // record's timestamp would advance.
        let later = original_ts
            .checked_add(jiff::Span::new().hours(1))
            .expect("timestamp arithmetic stays in range");
        let n = recover_unfinished_forgets(&store, &ctx, 7, later)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let rec = store
            .retraction_get_latest(&ctx, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            rec.retracted_at, original_ts,
            "recovery must not duplicate/overwrite the existing retraction"
        );
    }

    // T5: completed journals are not reprocessed.
    #[tokio::test]
    async fn recover_ignores_completed_journals() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "kept", "snip").await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "retract",
            "completed",
            jiff::Timestamp::now(),
        )
        .await;

        let n = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(n, 0);
        // The entity is untouched.
        assert!(
            store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .is_some()
        );
    }

    // ─── Single-use, bound tokens (MEM-03, Q-RET-06/07) ───────────────

    #[allow(clippy::too_many_arguments)]
    async fn confirm_retract(
        store: &MockStorage,
        ctx: &TenantContext,
        token: &str,
        id: Uuid,
    ) -> anyhow::Result<ConfirmResult> {
        confirm(
            store,
            ctx,
            token,
            &[id],
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
    }

    // F-04: a confirmed token is spent. Replaying it after the user restored
    // the item must not forget the item again (Lean: the defect is
    // `prefix_stateless_token_replays`, this fix is `fixed_replay_refused`).
    #[tokio::test]
    async fn a_replayed_token_is_refused_and_the_restored_item_stays_restored() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Replayable", "forget me once").await;
        let res = propose(
            &store,
            &ctx,
            sid,
            "Replayable",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        confirm_retract(&store, &ctx, &res.forget_token, id)
            .await
            .unwrap();
        assert!(
            restore(&store, &ctx, id, 7, jiff::Timestamp::now())
                .await
                .unwrap()
        );

        let err = confirm_retract(&store, &ctx, &res.forget_token, id)
            .await
            .expect_err("a replayed token must be refused");
        assert!(err.to_string().contains("already used"), "{err}");
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entity.state, MemoryState::Active, "the restore stands");
    }

    // The token is bound to the tenant and actor it was proposed to.
    #[tokio::test]
    async fn a_token_is_refused_for_another_tenant_or_actor() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Bound", "mine").await;
        let res = propose(
            &store,
            &ctx,
            sid,
            "Bound",
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();

        let other_tenant = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: ctx.session_origin.clone(),
        };
        let other_actor = TenantContext {
            tenant_id: ctx.tenant_id,
            session_origin: "http:mallory".into(),
        };
        let err = confirm_retract(&store, &other_tenant, &res.forget_token, id)
            .await
            .expect_err("another tenant's confirm must be refused");
        assert!(err.to_string().contains("tenant"), "{err}");
        let err = confirm_retract(&store, &other_actor, &res.forget_token, id)
            .await
            .expect_err("another actor's confirm must be refused");
        assert!(err.to_string().contains("actor"), "{err}");

        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            entity.state,
            MemoryState::Active,
            "a refused confirm changes nothing"
        );
        // The refusals did not spend it: its owner can still confirm.
        confirm_retract(&store, &ctx, &res.forget_token, id)
            .await
            .unwrap();
    }

    // Mid-deploy, a token minted by the previous release carries no binding
    // and no nonce. It is refused with a message saying to re-propose, not
    // accepted unbound.
    #[tokio::test]
    async fn a_token_from_the_previous_format_is_refused_with_re_propose() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Legacy", "old token").await;
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        let json = serde_json::to_vec(&serde_json::json!({
            "candidates": [{
                "object_id": id,
                "object_type": "entity",
                "session_id": sid,
                "content_hash": entity_content_hash(&entity),
            }],
            "scope_hash": scope_hash("Legacy", &[]),
            "created_at": jiff::Timestamp::now().as_second(),
        }))
        .unwrap();
        let mut hasher = Sha256::new();
        hasher.update(KEY);
        hasher.update(&json);
        let old = format!("{}.{}", hex::encode(&json), hex::encode(hasher.finalize()));

        let err = confirm_retract(&store, &ctx, &old, id)
            .await
            .expect_err("a previous-format token must be refused");
        assert!(err.to_string().contains("re-propose"), "{err}");
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entity.state, MemoryState::Active);
    }

    // ─── Crash at every write of a confirm, then recovery (MEM-02) ───

    /// The state a crash sweep leaves behind.
    struct CrashRun {
        store: MockStorage,
        ctx: TenantContext,
        sid: Uuid,
        id: Uuid,
        /// Whether the confirm ran to the end (the crash point was past it).
        confirm_completed: bool,
    }

    /// [`crash_confirm`], then the restart's recovery.
    async fn crash_confirm_then_recover(k: usize) -> CrashRun {
        let run = crash_confirm(k).await;
        recover_unfinished_forgets(&run.store, &run.ctx, 7, after_lease())
            .await
            .unwrap();
        run
    }

    /// A Dormant entity with a typed edge and a derived fact naming it, and a
    /// retract-mode confirm that crashes before its `k`-th write. No recovery.
    async fn crash_confirm(k: usize) -> CrashRun {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Crashable fact", "crash me").await;
        store
            .entity_update_state(&ctx, sid, id, MemoryState::Dormant)
            .await
            .unwrap();
        add_typed_edge(&store, &ctx, sid, id, "RELATES_TO", Uuid::new_v4()).await;
        store.derived_cache.lock().await.insert(
            "q".to_string(),
            vec![crate::types::DerivedFact {
                src_id: id.to_string(),
                pred: "relates".to_string(),
                dst_id: Uuid::new_v4().to_string(),
                confidence: 1.0,
                rule_id: "r".to_string(),
                support_count: 1,
                provenance: Vec::new(),
            }],
        );
        let now = jiff::Timestamp::now();
        let res = propose(
            &store,
            &ctx,
            sid,
            "Crashable fact",
            &[],
            10,
            50,
            25,
            KEY,
            now,
        )
        .await
        .unwrap();

        store.arm_forget_crash(k);
        let confirmed = confirm(
            &store,
            &ctx,
            &res.forget_token,
            &[id],
            ForgetMode::Retract,
            false,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            now,
        )
        .await;
        store.disarm_forget_crash();
        CrashRun {
            store,
            ctx,
            sid,
            id,
            confirm_completed: confirmed.is_ok(),
        }
    }

    async fn state_of(run: &CrashRun) -> MemoryState {
        run.store
            .entity_get_by_id(&run.ctx, run.sid, run.id)
            .await
            .unwrap()
            .expect("a retract never deletes the row")
            .state
    }

    // Retraction is reversible from every crash point: after recovery the item
    // is either untouched or retracted, and a retracted item restores to the
    // state it held before the forget (`restore ∘ retract = id`).
    #[tokio::test]
    async fn crash_at_every_write_then_recover_then_restore_returns_the_prior_state() {
        let mut k = 0;
        loop {
            assert!(k < 64, "confirm never ran to completion");
            let run = crash_confirm_then_recover(k).await;
            if state_of(&run).await == MemoryState::Unavailable {
                assert!(
                    restore(&run.store, &run.ctx, run.id, 7, jiff::Timestamp::now())
                        .await
                        .unwrap(),
                    "crash before write {k}: retracted with no retraction record"
                );
                assert_eq!(
                    state_of(&run).await,
                    MemoryState::Dormant,
                    "crash before write {k}: restore must return the prior state"
                );
            } else {
                assert_eq!(state_of(&run).await, MemoryState::Dormant, "write {k}");
            }
            assert_eq!(
                run.store
                    .typed_edge_list_from(&run.ctx, run.sid, run.id)
                    .await
                    .unwrap()
                    .len(),
                1,
                "crash before write {k}: the item's edge did not survive retract + restore"
            );
            if run.confirm_completed {
                break;
            }
            k += 1;
        }
    }

    // A restore asked for while the forget's journal is still pending must not
    // be lost to the later roll-forward: it is ordered after the forget, so
    // whatever recovery does next, the item stays at its prior state (Lean:
    // `prefix_restore_while_pending_is_rolled_forward` is the lost update;
    // `fixed_restore_while_pending_survives` is this fix).
    #[tokio::test]
    async fn a_restore_while_the_forget_is_pending_survives_recovery() {
        let mut k = 0;
        loop {
            assert!(k < 64, "confirm never ran to completion");
            let run = crash_confirm(k).await;
            restore(&run.store, &run.ctx, run.id, 7, after_lease())
                .await
                .unwrap();
            recover_unfinished_forgets(&run.store, &run.ctx, 7, after_lease())
                .await
                .unwrap();
            assert_eq!(
                state_of(&run).await,
                MemoryState::Dormant,
                "crash before write {k}: the restore was undone by recovery"
            );
            assert!(
                run.store
                    .retraction_get_latest(&run.ctx, run.id)
                    .await
                    .unwrap()
                    .is_none(),
                "crash before write {k}: a retraction record survived the restore"
            );
            if run.confirm_completed {
                break;
            }
            k += 1;
        }
    }

    // A restore that lands while a confirm is still running (not
    // crashed) must not be retracted again by that confirm. The confirm is
    // paused before each of its writes in turn, a restore runs in the gap,
    // then the confirm goes on. A restore that reported success must stand;
    // one that was refused must succeed once the confirm is done. Either way
    // the item ends at its prior state with its edges.
    #[tokio::test]
    async fn a_restore_during_a_live_confirm_is_never_overridden_by_it() {
        let mut k = 1;
        loop {
            assert!(k < 128, "confirm never ran to completion");
            let store = MockStorage::new();
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let id = entity_with_edges(&store, &ctx, sid).await;
            let edges_before = visible_of(&store, &ctx, sid, id).await;
            let res = propose(
                &store,
                &ctx,
                sid,
                "Connected fact",
                &[],
                10,
                50,
                25,
                KEY,
                jiff::Timestamp::now(),
            )
            .await
            .unwrap();

            let pause = store.pause_forget_before(k);
            let confirming = async {
                let confirmed = confirm(
                    &store,
                    &ctx,
                    &res.forget_token,
                    &[id],
                    ForgetMode::Retract,
                    true,
                    "r",
                    "tester",
                    KEY,
                    600,
                    7,
                    25,
                    jiff::Timestamp::now(),
                )
                .await;
                pause.reached.notify_one();
                confirmed
            };
            let restoring = async {
                pause.reached.notified().await;
                let fired = pause.fired.load(std::sync::atomic::Ordering::SeqCst);
                let restored = if fired {
                    Some(restore(&store, &ctx, id, 7, jiff::Timestamp::now()).await)
                } else {
                    None
                };
                pause.resume.notify_one();
                restored
            };
            let (confirmed, restored) = tokio::join!(confirming, restoring);
            confirmed.unwrap();
            let Some(restored) = restored else {
                break; // the confirm made fewer than k writes
            };

            let state = store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .unwrap()
                .state;
            if matches!(restored, Ok(true)) {
                assert_eq!(
                    state,
                    MemoryState::Dormant,
                    "paused before write {k}: the restore reported success and the \
                     confirm that began earlier retracted the item again"
                );
            } else {
                assert!(
                    restore(&store, &ctx, id, 7, jiff::Timestamp::now())
                        .await
                        .unwrap(),
                    "paused before write {k}: a restore after the confirm finished \
                     found nothing to restore (first attempt: {restored:?})"
                );
            }
            let state = store
                .entity_get_by_id(&ctx, sid, id)
                .await
                .unwrap()
                .unwrap()
                .state;
            assert_eq!(state, MemoryState::Dormant, "paused before write {k}");
            assert_eq!(
                visible_of(&store, &ctx, sid, id).await,
                edges_before,
                "paused before write {k}: the item's edges"
            );
            k += 1;
        }
    }

    // Recovery leaves a journal whose lease is live to the forget working it,
    // and takes it over once the lease has run out.
    #[tokio::test]
    async fn recovery_leaves_a_live_forget_alone_until_its_lease_runs_out() {
        let mut k = 0;
        let run = loop {
            assert!(k < 64, "no crash point left a pending journal");
            let run = crash_confirm(k).await;
            let pending = run
                .store
                .forget_journal_list_unfinished(&run.ctx)
                .await
                .unwrap();
            if !pending.is_empty() {
                break run;
            }
            k += 1;
        };
        let now = recover_unfinished_forgets(&run.store, &run.ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(now, 0, "a journal inside its lease was taken over");
        assert_eq!(
            run.store
                .forget_journal_list_unfinished(&run.ctx)
                .await
                .unwrap()
                .len(),
            1
        );
        let later = recover_unfinished_forgets(&run.store, &run.ctx, 7, after_lease())
            .await
            .unwrap();
        assert_eq!(later, 1, "an abandoned journal was not recovered");
        assert_eq!(state_of(&run).await, MemoryState::Unavailable);
    }

    // A journal written by a release before the lease has no fencing token
    // and no expiry. Its lease runs from its last write, and once that has
    // passed it is claimed from the null token and rolled forward.
    #[tokio::test]
    async fn a_journal_from_before_the_lease_is_judged_from_its_last_write() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "Old forget", "pre-lease").await;
        let now = jiff::Timestamp::now();
        let mut entry = ForgetJournalEntry {
            tenant_id: ctx.tenant_id,
            forget_id: Uuid::new_v4(),
            target_ids: serde_json::json!([{
                "object_type": "entity",
                "object_id": id.to_string(),
                "session_id": sid.to_string(),
            }])
            .to_string(),
            mode: "retract".into(),
            step_states: "{}".into(),
            status: "in_progress".into(),
            reason: "old".into(),
            actor: "tester".into(),
            created_at: jiff::Timestamp::from_second(now.as_second()).unwrap(),
            updated_at: now,
            lease_version: None,
            lease_expires_at: None,
        };
        store.forget_journal_put(&ctx, &entry).await.unwrap();

        let err = restore(&store, &ctx, id, 7, now).await.unwrap_err();
        assert!(err.to_string().contains("in progress"), "{err}");
        assert_eq!(
            recover_unfinished_forgets(&store, &ctx, 7, now)
                .await
                .unwrap(),
            0,
            "a pre-lease confirm inside its lease was taken over"
        );

        let later = after_lease();
        assert_eq!(
            recover_unfinished_forgets(&store, &ctx, 7, later)
                .await
                .unwrap(),
            1
        );
        entry = store
            .forget_journal_get(&ctx, entry.forget_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entry.status, "completed");
        assert!(
            entry.lease_version.is_some(),
            "recovery claimed the row from its null token"
        );
        assert!(restore(&store, &ctx, id, 7, later).await.unwrap());
    }

    // A confirm that stalls past its lease is taken over by a restore of its
    // second target. When it wakes it must stop at its next renewal rather
    // than go on to retract that item again. A stall inside the writes of the
    // target it is already on is the residual case the module docs describe,
    // which is why the restore here names the second target: a fenced confirm
    // never reaches it again.
    #[tokio::test]
    async fn a_confirm_overtaken_after_its_lease_stops_at_its_next_target() {
        let mut fenced = 0;
        let mut k = 1;
        loop {
            assert!(k < 128, "confirm never ran to completion");
            let store = MockStorage::new();
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let first = put_entity(&store, &ctx, sid, "Stalled fact one", "a").await;
            let second = put_entity(&store, &ctx, sid, "Stalled fact two", "b").await;
            for id in [first, second] {
                store
                    .entity_update_state(&ctx, sid, id, MemoryState::Dormant)
                    .await
                    .unwrap();
            }
            let res = propose(
                &store,
                &ctx,
                sid,
                "Stalled fact",
                &[],
                10,
                50,
                25,
                KEY,
                jiff::Timestamp::now(),
            )
            .await
            .unwrap();
            assert_eq!(res.candidates.len(), 2, "{:?}", res.candidates);

            let pause = store.pause_forget_before(k);
            let confirming = async {
                let confirmed = confirm(
                    &store,
                    &ctx,
                    &res.forget_token,
                    &[first, second],
                    ForgetMode::Retract,
                    true,
                    "r",
                    "tester",
                    KEY,
                    600,
                    7,
                    25,
                    jiff::Timestamp::now(),
                )
                .await;
                pause.reached.notify_one();
                confirmed
            };
            let restoring = async {
                pause.reached.notified().await;
                let fired = pause.fired.load(std::sync::atomic::Ordering::SeqCst);
                // The stall outlasted the lease: the restore sees it expired.
                let restored = if fired {
                    Some(restore(&store, &ctx, second, 7, after_lease()).await)
                } else {
                    None
                };
                pause.resume.notify_one();
                restored
            };
            let (confirmed, restored) = tokio::join!(confirming, restoring);
            let Some(restored) = restored else {
                confirmed.unwrap();
                break;
            };
            if let Err(e) = confirmed {
                assert!(
                    e.to_string().contains("another actor"),
                    "paused before write {k}: {e}"
                );
                assert!(restored.unwrap(), "paused before write {k}");
                let state = store
                    .entity_get_by_id(&ctx, sid, second)
                    .await
                    .unwrap()
                    .unwrap()
                    .state;
                assert_eq!(
                    state,
                    MemoryState::Dormant,
                    "paused before write {k}: the overtaken confirm undid the restore"
                );
                fenced += 1;
            }
            k += 1;
        }
        assert!(fenced > 0, "no pause point exercised the takeover");
    }

    // A pending journal that cannot be read might name the item. The restore
    // is refused with a retry, not accepted and then lost.
    #[tokio::test]
    async fn a_restore_is_refused_while_an_unreadable_journal_is_pending() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "maybe pending", "snip").await;
        put_retraction(
            &store,
            &ctx,
            sid,
            id,
            jiff::Timestamp::now(),
            jiff::Timestamp::now()
                .checked_add(jiff::Span::new().hours(7 * 24))
                .expect("timestamp arithmetic stays in range"),
        )
        .await;
        let garbled = Uuid::new_v4();
        put_journal(
            &store,
            &ctx,
            garbled,
            &[],
            "retract",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;
        store
            .forget_journal
            .lock()
            .await
            .iter_mut()
            .find(|e| e.forget_id == garbled)
            .unwrap()
            .target_ids = "{not json".to_string();

        let err = restore(&store, &ctx, id, 7, jiff::Timestamp::now())
            .await
            .expect_err("an unreadable pending journal must refuse the restore");
        assert!(err.to_string().contains("retry"), "{err}");
        assert!(
            store
                .retraction_get_latest(&ctx, id)
                .await
                .unwrap()
                .is_some(),
            "a refused restore changes nothing"
        );
    }

    // Recovery rolls the whole unit forward: no crash point leaves a live
    // derived row naming an item that ended up retracted.
    #[tokio::test]
    async fn crash_at_every_write_then_recover_leaves_no_derived_row_for_a_retracted_item() {
        let mut k = 0;
        loop {
            assert!(k < 64, "confirm never ran to completion");
            let run = crash_confirm_then_recover(k).await;
            if state_of(&run).await == MemoryState::Unavailable {
                let target = run.id.to_string();
                let cache = run.store.derived_cache.lock().await;
                assert!(
                    cache
                        .values()
                        .flatten()
                        .all(|f| f.src_id != target && f.dst_id != target),
                    "crash before write {k}: a derived row still names the retracted item"
                );
            }
            if run.confirm_completed {
                break;
            }
            k += 1;
        }
    }

    /// Every consolidation artifact of `sid` that a search can return, as text.
    async fn consolidated_text(store: &MockStorage, ctx: &TenantContext, sid: Uuid) -> String {
        let mut text = String::new();
        for fold in store.folds.lock().await.iter() {
            text.push_str(&fold.raw_trajectory);
            text.push_str(fold.fold_summary.as_deref().unwrap_or_default());
        }
        for scene in store.scene_list_session(ctx, sid).await.unwrap() {
            text.push_str(&scene.summary);
        }
        if let Some(profile) = store.profile_get(ctx, sid).await.unwrap() {
            text.push_str(&profile.summary);
        }
        text
    }

    async fn forget_by_name(
        store: &MockStorage,
        ctx: &TenantContext,
        sid: Uuid,
        name: &str,
        id: Uuid,
        mode: ForgetMode,
    ) {
        let now = jiff::Timestamp::now();
        let res = propose(store, ctx, sid, name, &[], 10, 50, 25, KEY, now)
            .await
            .unwrap();
        let done = confirm(
            store,
            ctx,
            &res.forget_token,
            &[id],
            mode,
            true,
            "test",
            "tester",
            KEY,
            600,
            30,
            25,
            now,
        )
        .await
        .unwrap();
        assert_eq!(done.forgotten.len(), 1, "{done:?}");
    }

    // Consolidation can run between the save and the forget. Search must not go
    // on returning the forgotten memory from the fold it was copied into.
    #[tokio::test]
    async fn a_forgotten_item_leaves_every_consolidation_artifact() {
        for mode in [ForgetMode::Retract, ForgetMode::Hard] {
            let store = MockStorage::new();
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let secret =
                put_entity(&store, &ctx, sid, "Zorblax Secret", "the zqrare keyword").await;
            put_entity(&store, &ctx, sid, "Glorptastic", "kept one").await;
            put_entity(&store, &ctx, sid, "Wibblewobble", "kept two").await;
            put_entity(&store, &ctx, sid, "Flibbertigibbet", "kept three").await;
            crate::dream::run_consolidation(&store, &ctx, sid)
                .await
                .unwrap();
            let before = consolidated_text(&store, &ctx, sid).await;
            assert!(
                before.contains("Zorblax") && before.contains("zqrare"),
                "fixture: {before}"
            );

            forget_by_name(&store, &ctx, sid, "Zorblax Secret", secret, mode).await;

            let after = consolidated_text(&store, &ctx, sid).await;
            assert!(
                !after.contains("Zorblax") && !after.contains("zqrare"),
                "{mode:?}: the forgotten text survives in a consolidation artifact: {after}"
            );
            assert!(
                after.contains("Glorptastic"),
                "{mode:?}: the kept members stay: {after}"
            );
        }
    }

    // Both kinds of copy at once: a retract clears what consolidation derived
    // and keeps the shared copy, which a restore still needs. The purge that
    // ends the restore window deletes that too, and a hard forget deletes both.
    #[tokio::test]
    async fn derived_and_shared_copies_of_one_item_both_go() {
        for mode in [ForgetMode::Retract, ForgetMode::Hard] {
            let store = MockStorage::new();
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let secret =
                put_entity(&store, &ctx, sid, "Zorblax Secret", "the zqrare keyword").await;
            put_entity(&store, &ctx, sid, "Glorptastic", "kept one").await;
            put_entity(&store, &ctx, sid, "Wibblewobble", "kept two").await;
            put_entity(&store, &ctx, sid, "Flibbertigibbet", "kept three").await;
            store.note_shares.lock().await.insert(
                Uuid::new_v4(),
                crate::storage::mock::MockNoteShare {
                    owner: Some(ctx.tenant_id),
                    note_id: Some(secret),
                    entitlement_json: r#"{"content":{"FrozenSummary":"zqrare"}}"#.into(),
                },
            );
            crate::dream::run_consolidation(&store, &ctx, sid)
                .await
                .unwrap();
            let before = consolidated_text(&store, &ctx, sid).await;
            assert!(before.contains("zqrare"), "fixture: {before}");

            forget_by_name(&store, &ctx, sid, "Zorblax Secret", secret, mode).await;

            let after = consolidated_text(&store, &ctx, sid).await;
            assert!(!after.contains("zqrare"), "{mode:?}: {after}");
            assert!(after.contains("Glorptastic"), "{mode:?}: {after}");
            let shared = store.note_shares.lock().await.len();
            if mode == ForgetMode::Hard {
                assert_eq!(shared, 0, "a hard forget deletes the shared copy");
                continue;
            }
            assert_eq!(shared, 1, "a restorable item keeps its shared copy");
            // The next run must not derive the hidden text again.
            crate::dream::run_consolidation(&store, &ctx, sid)
                .await
                .unwrap();
            let window_over =
                jiff::Timestamp::now() + jiff::SignedDuration::from_hours(30 * 24 + 1);
            assert_eq!(
                purge_expired_retractions(&store, &ctx, window_over)
                    .await
                    .unwrap(),
                1
            );
            assert!(store.note_shares.lock().await.is_empty());
            let purged = consolidated_text(&store, &ctx, sid).await;
            assert!(!purged.contains("zqrare"), "{purged}");
            assert!(purged.contains("Glorptastic"), "{purged}");
        }
    }

    // A fold an agent wrote is source data, not a derivation: forget leaves it.
    #[tokio::test]
    async fn forget_does_not_clear_a_fold_an_agent_wrote() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let secret = put_entity(&store, &ctx, sid, "Zorblax Secret", "the zqrare keyword").await;
        let fold =
            crate::fold::start_fold(&store, &ctx, sid, 0, None, "my own turn on Zorblax Secret")
                .await
                .unwrap();
        forget_by_name(
            &store,
            &ctx,
            sid,
            "Zorblax Secret",
            secret,
            ForgetMode::Retract,
        )
        .await;
        let kept = store.fold_get(&ctx, sid, fold).await.unwrap().unwrap();
        assert_eq!(kept.raw_trajectory, "my own turn on Zorblax Secret");
    }

    // Restoring gives the same membership, hence the same fold id. The next
    // consolidation must fill that cleared fold again, not take it as done.
    #[tokio::test]
    async fn consolidation_after_a_restore_refills_the_cleared_fold() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let secret = put_entity(&store, &ctx, sid, "Zorblax Secret", "the zqrare keyword").await;
        put_entity(&store, &ctx, sid, "Glorptastic", "kept one").await;
        crate::dream::run_consolidation(&store, &ctx, sid)
            .await
            .unwrap();
        forget_by_name(
            &store,
            &ctx,
            sid,
            "Zorblax Secret",
            secret,
            ForgetMode::Retract,
        )
        .await;
        assert!(
            restore(&store, &ctx, secret, 30, jiff::Timestamp::now())
                .await
                .unwrap()
        );
        crate::dream::run_consolidation(&store, &ctx, sid)
            .await
            .unwrap();
        let text = consolidated_text(&store, &ctx, sid).await;
        assert!(
            text.contains("zqrare") && text.contains("Zorblax"),
            "{text}"
        );
    }

    // Recovery clears them too.
    #[tokio::test]
    async fn recovery_clears_consolidation_artifacts_of_a_forgotten_item() {
        for mode in ["retract", "hard"] {
            let store = MockStorage::new();
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let secret =
                put_entity(&store, &ctx, sid, "Zorblax Secret", "the zqrare keyword").await;
            put_entity(&store, &ctx, sid, "Glorptastic", "kept one").await;
            crate::dream::run_consolidation(&store, &ctx, sid)
                .await
                .unwrap();
            let now = jiff::Timestamp::now();
            let targets = [(secret, sid)];
            put_journal(
                &store,
                &ctx,
                Uuid::new_v4(),
                &targets,
                mode,
                "in_progress",
                now,
            )
            .await;

            assert_eq!(
                recover_unfinished_forgets(&store, &ctx, 7, now)
                    .await
                    .unwrap(),
                1
            );

            let text = consolidated_text(&store, &ctx, sid).await;
            assert!(
                !text.contains("zqrare") && !text.contains("Zorblax"),
                "{mode}: {text}"
            );
        }
    }

    // Dream copies a message's text into conversation chunks, live facts and
    // quarantined proposals. None may outlive the message.
    #[tokio::test]
    async fn a_forgotten_message_leaves_nothing_dream_made_from_it() {
        for mode in [ForgetMode::Retract, ForgetMode::Hard] {
            let store = std::sync::Arc::new(MockStorage::new());
            let ctx = ctx();
            let sid = Uuid::new_v4();
            let turn = |id: &str, text: &str| {
                serde_json::json!({
                    "id": id, "speaker": "Adelaide", "session_id": "s1",
                    "content": text, "timestamp": "2:05 pm on 8 May, 2023",
                })
                .to_string()
            };
            let secret_text = turn("s1:1", "Adelaide visited Zqrareville.");
            let secret = put_entity(&store, &ctx, sid, "s1:1", &secret_text).await;
            let kept_text = turn("s1:2", "Adelaide visited Paris.");
            let kept = put_entity(&store, &ctx, sid, "s1:2", &kept_text).await;
            dream(&store, &ctx, sid).await;
            assert!(!cited_by(&store, secret).await.is_empty(), "fixture");
            let before = dream_text(&store, secret).await;
            assert!(before.contains("zqrareville"), "fixture: {before}");
            for kind in [
                "ontology_proposal",
                "dream_ontology_v1",
                "dream_turn_evidence",
                "dream_synthesis_v1",
                "dream_entity_profile_v1",
            ] {
                let rows = store.entities.lock().await;
                let stored = rows.iter().any(|row| {
                    let text = row.properties.to_string().to_lowercase();
                    row.entity_type == kind && text.contains("zqrareville")
                });
                assert!(stored, "fixture: no {kind} row from the message");
            }

            let now = jiff::Timestamp::now();
            let res = propose(&*store, &ctx, sid, "s1:1", &[], 10, 50, 25, KEY, now)
                .await
                .unwrap();
            let token = &res.forget_token;
            confirm(
                &*store,
                &ctx,
                token,
                &[secret],
                mode,
                true,
                "test",
                "tester",
                KEY,
                600,
                30,
                25,
                now,
            )
            .await
            .unwrap();

            let after = dream_text(&store, secret).await;
            assert!(!after.contains("zqrareville"), "{mode:?}: {after}");
            assert_eq!(cited_by(&store, secret).await, [""; 0], "{mode:?}");
            if mode == ForgetMode::Hard {
                assert_eq!(traces_of(&store, secret).await, [""; 0]);
            }
            // The other message mentions the speaker too, so her name stays.
            let speaker = named(&store, "Adelaide").await;
            let speaker = speaker.expect("a name that is still mentioned");
            let cites = &speaker.properties["source_entity_id"];
            assert_eq!(*cites, kept.to_string(), "{mode:?}");

            // The forget queued the session, and the next run brings the
            // message that was kept back into the chunks.
            dream(&store, &ctx, sid).await;
            let rebuilt = dream_text(&store, secret).await;
            assert!(!rebuilt.contains("zqrareville"), "{mode:?}: {rebuilt}");
            assert!(rebuilt.contains("visited paris"), "{mode:?}: {rebuilt}");
        }
    }

    /// Rows, index entries and edges that still name `gone` as what they were
    /// made from. Its own row and links are not counted: a retraction hides
    /// those and keeps them for a restore.
    async fn cited_by(store: &MockStorage, gone: Uuid) -> Vec<String> {
        let id = gone.to_string();
        let mut found = Vec::new();
        for row in store.entities.lock().await.iter() {
            let made_from = row.properties.to_string().contains(&id);
            if row.entity_id != gone && (made_from || row.entity_name.contains(&id)) {
                found.push(format!("row {} {}", row.entity_type, row.entity_name));
            }
        }
        for row in store.entity_name_index.lock().await.iter() {
            if row.entity_name.contains(&id) {
                found.push(format!("name index {}", row.entity_name));
            }
        }
        for edge in store.typed_edges.lock().await.iter() {
            let made_from = edge.metadata.as_deref().is_some_and(|m| m.contains(&id));
            if made_from && edge.src_id != gone && edge.dst_id != gone {
                found.push(format!("edge {}", edge.edge_type));
            }
        }
        found
    }

    /// Everything stored that a hard forget of `gone` has to remove.
    async fn traces_of(store: &MockStorage, gone: Uuid) -> Vec<String> {
        let mut found = cited_by(store, gone).await;
        if store
            .entities
            .lock()
            .await
            .iter()
            .any(|row| row.entity_id == gone)
        {
            found.push("its row".into());
        }
        for row in store.entity_name_index.lock().await.iter() {
            if row.entity_id == gone {
                found.push(format!("its name {}", row.entity_name));
            }
        }
        for edge in store.typed_edges.lock().await.iter() {
            if edge.src_id == gone || edge.dst_id == gone {
                found.push(format!("its edge {}", edge.edge_type));
            }
        }
        if dream_text(store, gone).await.contains("zqrareville") {
            found.push("its words".into());
        }
        found
    }

    /// Forgets a message for good when a phase is about to run.
    struct ForgetBefore {
        phase: crate::dream_pipeline::DreamPhase,
        message: Uuid,
        inner: crate::dream_pipeline::StorageDreamRunner<MockStorage>,
    }

    impl crate::dream_pipeline::DreamPhaseRunner for ForgetBefore {
        fn ontology_version(&self) -> String {
            self.inner.ontology_version()
        }
        fn extractor_version(&self) -> String {
            self.inner.extractor_version()
        }
        async fn run_phase(
            &self,
            ctx: &TenantContext,
            session_id: Uuid,
            phase: crate::dream_pipeline::DreamPhase,
            cursor: &[u8],
            budget: usize,
        ) -> anyhow::Result<crate::dream_pipeline::PhaseOutcome> {
            use crate::dream_pipeline::DreamPhase;
            let store = &*self.inner.storage;
            // Search returns facts from the moment Resolve has stored them, so
            // the end of the run would be late to take one back.
            let before = [DreamPhase::Scan, DreamPhase::Extract, DreamPhase::Resolve];
            if phase == DreamPhase::Temporal && before.contains(&self.phase) {
                let left = traces_of(store, self.message).await;
                assert_eq!(left, [""; 0], "after Resolve, {:?}", self.phase);
            }
            if phase == self.phase {
                hard_delete_entity(store, ctx, session_id, self.message).await?;
            }
            self.inner
                .run_phase(ctx, session_id, phase, cursor, budget)
                .await
        }
    }

    // A run works from what it read when it began. Whichever phase a forget
    // comes before, and also when the run stops for a nap before its last
    // phases, no run may leave anything of the message behind.
    #[tokio::test]
    async fn a_message_forgotten_during_a_dream_stays_forgotten() {
        use crate::dream_pipeline::{DreamPhase, pacing};
        for phase in [
            DreamPhase::Scan,
            DreamPhase::Extract,
            DreamPhase::Resolve,
            DreamPhase::Temporal,
            DreamPhase::Spatial,
            DreamPhase::Relate,
            DreamPhase::Index,
            DreamPhase::Export,
        ] {
            for nap in [false, true] {
                let store = std::sync::Arc::new(MockStorage::new());
                let ctx = ctx();
                let sid = Uuid::new_v4();
                let [secret, _] = two_places(&store, &ctx, sid).await;
                let mut completed = false;
                for _ in 0..10 {
                    let inner = dream_runner(&store);
                    let runner = ForgetBefore {
                        phase,
                        message: secret,
                        inner,
                    };
                    let run = dream_with(&store, &ctx, sid, runner);
                    completed = if nap {
                        pacing::scheduled(0, run).await
                    } else {
                        run.await
                    };
                    let rows = store.entities.lock().await;
                    let forgotten = !rows.iter().any(|row| row.entity_id == secret);
                    drop(rows);
                    if forgotten {
                        let left = traces_of(&store, secret).await;
                        assert_eq!(left, [""; 0], "{phase:?}, nap: {nap}");
                    }
                    if completed {
                        break;
                    }
                }
                assert!(completed, "{phase:?}, nap: {nap}");
            }
        }
    }

    // A process that died between a write and its check leaves rows that cite
    // a message the session no longer lists. The next run clears them.
    #[tokio::test]
    async fn a_dream_clears_what_a_killed_run_left_of_a_forgotten_message() {
        let store = std::sync::Arc::new(MockStorage::new());
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let [secret, kept] = two_places(&store, &ctx, sid).await;
        dream(&store, &ctx, sid).await;
        let rows = std::mem::take(&mut *store.entities.lock().await);
        let made: Vec<EntityEntry> = rows
            .iter()
            .filter(|row| row.entity_id != secret && row.session_id == sid)
            .cloned()
            .collect();
        let edges = store.typed_edges.lock().await.clone();
        *store.entities.lock().await = rows;
        hard_delete_entity(&*store, &ctx, sid, secret)
            .await
            .unwrap();
        *store.entities.lock().await = made;
        *store.typed_edges.lock().await = edges;
        assert!(!traces_of(&store, secret).await.is_empty(), "fixture");

        dream(&store, &ctx, sid).await;

        assert_eq!(traces_of(&store, secret).await, [""; 0]);
        let text = dream_text(&store, secret).await;
        assert!(text.contains("visited paris"), "{text}");
        assert!(!cited_by(&store, kept).await.is_empty());
    }

    // A fact names its message by the id it had in its conversation too, and
    // some systems use UUIDs for that. It is no entity, and it is not gone.
    #[tokio::test]
    async fn a_dream_keeps_message_ids_that_look_like_entities() {
        let store = std::sync::Arc::new(MockStorage::new());
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let message = Uuid::new_v4().to_string();
        let text = serde_json::json!({
            "id": message, "speaker": "Adelaide", "session_id": "s1",
            "content": "Adelaide visited Paris.", "timestamp": "2:05 pm on 8 May, 2023",
        });
        put_entity(&store, &ctx, sid, &message, &text.to_string()).await;
        let citing = || async {
            let rows = store.entities.lock().await;
            let cite = |row: &&EntityEntry| {
                let sources = row.properties["source_ids"].as_array();
                sources.is_some_and(|ids| ids.iter().any(|id| *id == message))
            };
            rows.iter().filter(cite).count()
        };
        dream(&store, &ctx, sid).await;
        let first = citing().await;
        assert!(first > 0, "fixture: no fact cites the message id");

        dream(&store, &ctx, sid).await;

        assert_eq!(citing().await, first);
    }

    // Only the row says under which name an entity is indexed, and deleting
    // the graph node deletes the row.
    #[tokio::test]
    async fn a_hard_forget_deletes_the_name_index_row() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let secret = put_entity(&store, &ctx, sid, "Zqrareville", "a place").await;
        assert_eq!(store.entity_name_index.lock().await.len(), 1);

        hard_delete_entity(&store, &ctx, sid, secret).await.unwrap();

        let left = store.entity_name_index.lock().await.len();
        assert_eq!(left, 0, "the name outlived the entity");
    }

    // Writing an edge makes the nodes it joins, so one written after a forget
    // brings back the node of what was forgotten.
    #[tokio::test]
    async fn an_edge_written_after_a_forget_is_removed_with_its_node() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let secret = put_entity(&store, &ctx, sid, "Zqrareville", "a place").await;
        let row = store.entity_get_by_id(&ctx, sid, secret).await;
        let row = row.unwrap().unwrap();
        hard_delete_entity(&store, &ctx, sid, secret).await.unwrap();
        add_typed_edge(&store, &ctx, sid, secret, "mentions", Uuid::new_v4()).await;

        crate::derived_copies::clear_if_forgotten(&store, &ctx, &row)
            .await
            .unwrap();

        assert_eq!(traces_of(&store, secret).await, [""; 0]);
    }

    // Names are Dream's until somebody links them to something themselves.
    #[tokio::test]
    async fn a_name_that_somebody_linked_outlives_the_message_it_came_from() {
        let store = std::sync::Arc::new(MockStorage::new());
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let [secret, _] = two_places(&store, &ctx, sid).await;
        dream(&store, &ctx, sid).await;
        let place = named(&store, "Zqrareville").await;
        let place = place.expect("a name from the message").entity_id;
        let own = put_entity(&store, &ctx, sid, "Holiday", "my plans").await;
        add_typed_edge(&store, &ctx, sid, own, "located_in", place).await;

        hard_delete_entity(&*store, &ctx, sid, secret)
            .await
            .unwrap();

        let kept = store.entity_get_by_id(&ctx, sid, place).await.unwrap();
        assert_eq!(kept.expect("a linked name").context_snippet, "");
        assert_eq!(cited_by(&store, secret).await, [""; 0]);
        let edges = store.typed_edge_list_from(&ctx, sid, own).await.unwrap();
        assert_eq!(edges.len(), 1);
    }

    async fn named(store: &MockStorage, name: &str) -> Option<EntityEntry> {
        let rows = store.entities.lock().await;
        rows.iter().find(|row| row.entity_name == name).cloned()
    }

    /// Two messages by one speaker, each about a place of its own.
    async fn two_places(store: &MockStorage, ctx: &TenantContext, sid: Uuid) -> [Uuid; 2] {
        let mut ids = [Uuid::nil(); 2];
        for (i, place) in ["Zqrareville", "Paris"].into_iter().enumerate() {
            let name = format!("s1:{}", i + 1);
            let text = serde_json::json!({
                "id": name, "speaker": "Adelaide", "session_id": "s1",
                "content": format!("Adelaide visited {place}."),
                "timestamp": "2:05 pm on 8 May, 2023",
            });
            ids[i] = put_entity(store, ctx, sid, &name, &text.to_string()).await;
        }
        ids
    }

    /// Run Dream over `sid` to its end.
    async fn dream(store: &std::sync::Arc<MockStorage>, ctx: &TenantContext, sid: Uuid) {
        assert!(dream_with(store, ctx, sid, dream_runner(store)).await);
    }

    fn dream_runner(
        store: &std::sync::Arc<MockStorage>,
    ) -> crate::dream_pipeline::StorageDreamRunner<MockStorage> {
        use crate::dream_pipeline::{DreamPipelineOptions, StorageDreamRunner};
        let mut ontology = crate::dream_pipeline::default_ontology();
        ontology.entity_labels = vec!["location".into()];
        let forms = serde_json::json!({"forms": {"visited": ["visit"]}});
        ontology.discovery = Some(serde_json::from_value(forms).unwrap());
        StorageDreamRunner {
            storage: std::sync::Arc::clone(store),
            ontology,
            embedding: None,
            embedding_outage: Default::default(),
            options: DreamPipelineOptions {
                synthesis: true,
                ..Default::default()
            },
        }
    }

    /// Run Dream over `sid` as the server does, from a queued request. Returns
    /// whether the run went through all its phases.
    async fn dream_with(
        store: &std::sync::Arc<MockStorage>,
        ctx: &TenantContext,
        sid: Uuid,
        runner: impl crate::dream_pipeline::DreamPhaseRunner + Send + Sync,
    ) -> bool {
        store.consolidation_request_upsert(ctx, sid).await.unwrap();
        let store = std::sync::Arc::clone(store);
        let worker = crate::dream_pipeline::DreamWorker::new(store, runner, "test");
        let extractor = place_extractor().await;
        let config = crate::models::ModelsConfig {
            extractor: crate::models::EndpointConfig {
                base_url: extractor.url.clone(),
                model: "m".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        let models = crate::models::Models::from_config(&config).unwrap();
        let run = worker.run_session(ctx, sid);
        let report = crate::models::scoped(std::sync::Arc::new(models), run).await;
        report.unwrap().completed
    }

    /// An extraction server that takes the last word of a sentence as a place.
    async fn place_extractor() -> crate::models::Stub {
        crate::models::Stub::start(|request| {
            let text = request.body["text"].as_str().unwrap_or_default();
            let end = text.trim_end_matches('.').len();
            let start = text[..end].rfind(' ').map_or(0, |i| i + 1);
            let place = &text[start..end];
            let entities: Vec<_> = (request.body["labels"].as_array().into_iter().flatten())
                .filter(|label| *label == "location")
                .map(|label| {
                    serde_json::json!({"text": place, "label": label, "score": 0.99,
                        "start": start, "end": end})
                })
                .collect();
            crate::models::Answer::Json(serde_json::json!({"entities": entities, "relations": []}))
        })
        .await
    }

    // Dream reads a session, then writes from what it read. A forget that
    // finishes in between must not be undone by that write.
    #[tokio::test]
    async fn dream_writing_after_a_forget_does_not_bring_the_text_back() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let turn = serde_json::json!({
            "id": "s1:1", "speaker": "Adelaide", "content": "Adelaide visited Zqrareville.",
        })
        .to_string();
        let secret = put_entity(&store, &ctx, sid, "s1:1", &turn).await;
        let read = store.entity_list_session(&ctx, sid).await.unwrap();
        hard_delete_entity(&store, &ctx, sid, secret).await.unwrap();

        let options = crate::dream_pipeline::DreamPipelineOptions::default();
        crate::dream_pipeline::index_stream::chunk_entries(
            &store,
            &ctx,
            sid,
            &read,
            &mut crate::dream_embedding::DreamEmbedder::new(None, &Default::default()),
            &options,
        )
        .await
        .unwrap();
        assert!(dream_text(&store, secret).await.contains("zqrareville"));

        crate::derived_copies::clear_gone_since(&store, &ctx, &read, &Default::default())
            .await
            .unwrap();
        assert!(!dream_text(&store, secret).await.contains("zqrareville"));
    }

    /// All text Dream stored, in lower case: chunks, and every row but the
    /// message itself.
    async fn dream_text(store: &MockStorage, message: Uuid) -> String {
        let mut text = String::new();
        for chunk in store.document_chunks.lock().await.iter() {
            text.push_str(&chunk.content);
            text.push_str(&chunk.bm25_text);
        }
        for row in store.entities.lock().await.iter() {
            if row.entity_id == message {
                continue;
            }
            text.push_str(&row.context_snippet);
            text.push_str(&row.properties.to_string());
            text.push_str(&row.entity_name);
        }
        for row in store.entity_name_index.lock().await.iter() {
            text.push_str(&row.entity_name);
        }
        text.to_lowercase()
    }

    // A journal from before prior states were journaled, left after a crash
    // between the retract's two writes: the prior state is gone. Recovery
    // must not record `Unavailable` as it; it refuses and keeps the journal.
    #[tokio::test]
    async fn recover_refuses_a_legacy_journal_whose_prior_state_is_lost() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "half retracted", "snip").await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "retract",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;
        store
            .entity_update_state(&ctx, sid, id, MemoryState::Unavailable)
            .await
            .unwrap();

        let err = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .expect_err("a lost prior state must not be recorded as Unavailable");
        assert!(err.to_string().contains("1 of 1"), "{err}");
        assert!(
            store
                .retraction_get_latest(&ctx, id)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store
                .forget_journal_list_unfinished(&ctx)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    // An undecodable journal is not an empty one. Recovery must leave it
    // in_progress for a retry and say so, and must still roll a readable
    // journal beside it forward.
    #[tokio::test]
    async fn recover_leaves_an_undecodable_journal_pending_and_fails_loud() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = put_entity(&store, &ctx, sid, "readable", "snip").await;
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(id, sid)],
            "retract",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;
        let garbled = Uuid::new_v4();
        put_journal(
            &store,
            &ctx,
            garbled,
            &[],
            "retract",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;
        store
            .forget_journal
            .lock()
            .await
            .iter_mut()
            .find(|e| e.forget_id == garbled)
            .unwrap()
            .target_ids = "{not json".to_string();

        let err = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .expect_err("an undecodable journal must fail recovery");
        assert!(err.to_string().contains("1 of 2"), "names the count: {err}");
        let pending = store.forget_journal_list_unfinished(&ctx).await.unwrap();
        assert_eq!(pending.len(), 1, "only the undecodable journal is left");
        assert_eq!(pending[0].forget_id, garbled);
        let e = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            e.state,
            MemoryState::Unavailable,
            "the readable one rolled forward"
        );
    }

    // T6 (edge): target already gone → recovery completes without error.
    #[tokio::test]
    async fn recover_handles_missing_target() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let gone = Uuid::new_v4(); // never created
        put_journal(
            &store,
            &ctx,
            Uuid::new_v4(),
            &[(gone, sid)],
            "hard",
            "in_progress",
            jiff::Timestamp::now(),
        )
        .await;

        let n = recover_unfinished_forgets(&store, &ctx, 7, jiff::Timestamp::now())
            .await
            .unwrap();
        assert_eq!(n, 1);
        assert!(
            store
                .forget_journal_list_unfinished(&ctx)
                .await
                .unwrap()
                .is_empty()
        );
    }

    // ─── Edges and facts of a forgotten item (GAP-01, Q-RET-01) ───────

    /// Every stored row a retract may hide for `id`, verbatim: typed edges and
    /// legacy edges touching it (including `SUPERSEDES` it owns) and its
    /// facts, with every property and timestamp. Marks are kept beside the
    /// rows, so a retract must leave this unchanged.
    async fn stored_rows_of(store: &MockStorage, id: Uuid) -> Vec<String> {
        let mut rows: Vec<String> = Vec::new();
        for e in store.typed_edges.lock().await.iter() {
            if e.src_id == id || e.dst_id == id {
                rows.push(format!("{e:?}"));
            }
        }
        for e in store.edges.lock().await.iter() {
            if e.source == id || e.target == id || e.entity_id == Some(id) {
                rows.push(format!("{e:?}"));
            }
        }
        for f in store.temporal_events.lock().await.iter() {
            if f.entity_id == id {
                rows.push(format!("{f:?}"));
            }
        }
        rows.sort();
        rows
    }

    /// What the readers show of `id`: its typed edges both ways, its
    /// neighbours over the legacy edges, every fact and the current one.
    async fn visible_of(
        store: &MockStorage,
        ctx: &TenantContext,
        sid: Uuid,
        id: Uuid,
    ) -> Vec<String> {
        let mut seen: Vec<String> = Vec::new();
        for e in store.typed_edge_list_from(ctx, sid, id).await.unwrap() {
            seen.push(format!("from {e:?}"));
        }
        for e in store.typed_edge_list_to(ctx, sid, id).await.unwrap() {
            seen.push(format!("to {e:?}"));
        }
        for (n, kind) in store.edge_list_for_entity(ctx, id).await.unwrap() {
            seen.push(format!("legacy {kind} {n}"));
        }
        for (a, b, kind) in store.edge_list_session(ctx, sid).await.unwrap() {
            if a == id || b == id {
                seen.push(format!("session {kind} {a}->{b}"));
            }
        }
        for f in store.temporal_list_all(ctx).await.unwrap() {
            if f.entity_id == id {
                seen.push(format!("fact {f:?}"));
            }
        }
        if let Some(f) = store.temporal_get_current(ctx, id).await.unwrap() {
            seen.push(format!("current {f:?}"));
        }
        seen.sort();
        seen
    }

    /// An entity in `sid` with typed edges in both directions, a mention,
    /// co-occurrences on both sides, and two facts, the newer superseding the
    /// older.
    async fn entity_with_edges(store: &MockStorage, ctx: &TenantContext, sid: Uuid) -> Uuid {
        let id = put_entity(store, ctx, sid, "Connected fact", "has edges").await;
        store
            .entity_update_state(ctx, sid, id, MemoryState::Dormant)
            .await
            .unwrap();
        let (a, b, c, d, fold) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        );
        let created = jiff::Timestamp::now()
            .checked_sub(jiff::Span::new().hours(3 * 24))
            .expect("timestamp arithmetic stays in range");
        for (src, edge_type, dst, weight, metadata) in [
            (id, "RELATES_TO", a, 0.7, Some(r#"{"k":1}"#.to_string())),
            (b, "CAUSES", id, 0.3, None),
        ] {
            store
                .typed_edge_put(
                    ctx,
                    &TypedEdge {
                        tenant_id: ctx.tenant_id,
                        session_id: sid,
                        src_id: src,
                        edge_type: edge_type.to_string(),
                        dst_id: dst,
                        weight,
                        metadata,
                        created_at: created,
                    },
                )
                .await
                .unwrap();
        }
        store.edge_mentioned_in(ctx, id, fold, sid).await.unwrap();
        store.edge_co_occurs(ctx, id, c, sid, 0.6).await.unwrap();
        store.edge_co_occurs(ctx, d, id, sid, 0.4).await.unwrap();
        let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
        for (event_id, text, supersedes_id, valid_until, age) in [
            (
                old,
                "was true",
                None,
                Some(
                    created
                        .checked_add(jiff::Span::new().hours(24))
                        .expect("timestamp arithmetic stays in range"),
                ),
                3,
            ),
            (new, "is true", Some(old), None, 2),
        ] {
            store
                .temporal_put(
                    ctx,
                    &TemporalEvent {
                        tenant_id: ctx.tenant_id,
                        entity_id: id,
                        event_time: jiff::Timestamp::now()
                            .checked_sub(jiff::Span::new().hours(age * 24))
                            .expect("timestamp arithmetic stays in range"),
                        event_id,
                        fact_text: text.to_string(),
                        supersedes_id,
                        valid_until,
                        source_session: sid,
                        confidence: 0.8,
                    },
                )
                .await
                .unwrap();
        }
        store.edge_supersedes(ctx, new, old, id).await.unwrap();
        id
    }

    async fn confirm_mode(
        store: &MockStorage,
        ctx: &TenantContext,
        sid: Uuid,
        query: &str,
        id: Uuid,
        mode: ForgetMode,
    ) -> ConfirmResult {
        let res = propose(
            store,
            ctx,
            sid,
            query,
            &[],
            10,
            50,
            25,
            KEY,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        confirm(
            store,
            ctx,
            &res.forget_token,
            &[id],
            mode,
            true,
            "r",
            "tester",
            KEY,
            600,
            7,
            25,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap()
    }

    // restore ∘ retract = id (Q-RET-01, MEM-04): while retracted no reader
    // shows any edge or fact of the item, yet every row stays stored as it was,
    // so restore gives back exactly what the readers showed before, every
    // weight, strength, metadata, timestamp and fact included. The defect
    // deleted the typed edges and facts for good and left the legacy edges
    // visible.
    #[tokio::test]
    async fn restore_after_retract_gives_back_exactly_what_was_there() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = entity_with_edges(&store, &ctx, sid).await;
        let stored_before = stored_rows_of(&store, id).await;
        let visible_before = visible_of(&store, &ctx, sid, id).await;
        // 2 typed, mention, 2 co-occurs, supersedes, 2 facts.
        assert_eq!(stored_before.len(), 8, "{stored_before:#?}");
        assert!(
            visible_before.iter().any(|v| v.starts_with("current ")),
            "{visible_before:#?}"
        );

        let confirmed =
            confirm_mode(&store, &ctx, sid, "Connected fact", id, ForgetMode::Retract).await;
        assert_eq!(confirmed.forgotten.len(), 1, "{:?}", confirmed.skipped);
        assert_eq!(
            visible_of(&store, &ctx, sid, id).await,
            Vec::<String>::new(),
            "a retracted item shows no edge and no fact"
        );
        assert_eq!(
            stored_rows_of(&store, id).await,
            stored_before,
            "a retract only marks rows"
        );

        assert!(
            restore(&store, &ctx, id, 7, jiff::Timestamp::now())
                .await
                .unwrap()
        );
        assert_eq!(stored_rows_of(&store, id).await, stored_before);
        assert_eq!(visible_of(&store, &ctx, sid, id).await, visible_before);
        assert!(store.retract_marks.lock().await.is_empty());
        let entity = store
            .entity_get_by_id(&ctx, sid, id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(entity.state, MemoryState::Dormant);
    }

    // Two neighbours retracted by two forgets mark different sides of their
    // shared edge, so restoring one does not bring back an edge to the other,
    // which is still retracted.
    #[tokio::test]
    async fn an_edge_between_two_retracted_items_returns_only_when_both_do() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let a = put_entity(&store, &ctx, sid, "Alpha item", "first").await;
        let b = put_entity(&store, &ctx, sid, "Beta item", "second").await;
        store.edge_co_occurs(&ctx, a, b, sid, 0.5).await.unwrap();

        confirm_mode(&store, &ctx, sid, "Alpha item", a, ForgetMode::Retract).await;
        confirm_mode(&store, &ctx, sid, "Beta item", b, ForgetMode::Retract).await;
        assert!(
            restore(&store, &ctx, a, 7, jiff::Timestamp::now())
                .await
                .unwrap()
        );
        assert_eq!(
            store.edge_list_for_entity(&ctx, a).await.unwrap(),
            Vec::new(),
            "b is still retracted, so the edge stays hidden"
        );

        assert!(
            restore(&store, &ctx, b, 7, jiff::Timestamp::now())
                .await
                .unwrap()
        );
        assert_eq!(
            store.edge_list_for_entity(&ctx, a).await.unwrap(),
            vec![(b, "CO_OCCURS".to_string())]
        );
    }

    // The purge of an expired retraction is a hard delete: the marked rows go
    // with the item, and so do their marks.
    #[tokio::test]
    async fn the_purge_of_a_retraction_deletes_the_rows_it_marked() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = entity_with_edges(&store, &ctx, sid).await;
        confirm_mode(&store, &ctx, sid, "Connected fact", id, ForgetMode::Retract).await;
        assert!(!store.retract_marks.lock().await.is_empty());

        let after_window = jiff::Timestamp::now()
            .checked_add(jiff::Span::new().hours(8 * 24))
            .expect("timestamp arithmetic stays in range");
        assert_eq!(
            purge_expired_retractions(&store, &ctx, after_window)
                .await
                .unwrap(),
            1
        );
        assert_eq!(stored_rows_of(&store, id).await, Vec::<String>::new());
        assert!(store.retract_marks.lock().await.is_empty());
    }

    // A hard forget leaves no edge of any kind and no fact: typed, legacy, or
    // the SUPERSEDES links between the item's facts.
    #[tokio::test]
    async fn a_hard_forget_leaves_no_edge_of_any_kind() {
        let store = MockStorage::new();
        let ctx = ctx();
        let sid = Uuid::new_v4();
        let id = entity_with_edges(&store, &ctx, sid).await;

        confirm_mode(&store, &ctx, sid, "Connected fact", id, ForgetMode::Hard).await;

        assert_eq!(stored_rows_of(&store, id).await, Vec::<String>::new());
        assert!(store.retract_marks.lock().await.is_empty());
    }

    // ─── Retention sweep across registered tenants ───────────────────

    async fn register(store: &MockStorage, ctx: &TenantContext, now: jiff::Timestamp) {
        store
            .tenant_registry_insert_if_absent(&crate::tenant_registry::TenantRegistration::adopted(
                ctx.tenant_id,
                now,
            ))
            .await
            .unwrap();
    }

    // The batch sweep ran under a fresh random tenant, so it never reached a
    // real tenant's rows and logged `purged=0 recovered=0` as success. It must
    // reach an expired retraction and a pending forget of a registered tenant.
    #[tokio::test]
    async fn the_retention_sweep_reaches_items_of_a_registered_tenant() {
        let store = MockStorage::new();
        let tenant = ctx();
        let now = jiff::Timestamp::now();
        register(&store, &tenant, now).await;
        let sid = Uuid::new_v4();
        let expired = put_entity(&store, &tenant, sid, "expired", "purge me").await;
        put_retraction(
            &store,
            &tenant,
            sid,
            expired,
            now.checked_sub(jiff::Span::new().hours(10 * 24))
                .expect("timestamp arithmetic stays in range"),
            now.checked_sub(jiff::Span::new().hours(24))
                .expect("timestamp arithmetic stays in range"),
        )
        .await;
        let pending = put_entity(&store, &tenant, sid, "pending", "finish me").await;
        let forget_id = Uuid::new_v4();
        put_journal(
            &store,
            &tenant,
            forget_id,
            &[(pending, sid)],
            "retract",
            "in_progress",
            now,
        )
        .await;

        let report = sweep_registered_tenants(&store, "test-sweep", 7, now)
            .await
            .unwrap();

        assert_eq!(
            report,
            RetentionSweepReport {
                swept: vec![TenantSweepOutcome {
                    tenant_id: tenant.tenant_id,
                    purged: 1,
                    recovered: 1,
                }],
                ..RetentionSweepReport::default()
            }
        );
        assert!(
            store
                .entity_get_by_id(&tenant, sid, expired)
                .await
                .unwrap()
                .is_none(),
            "the expired item was purged"
        );
        let journal = store
            .forget_journal_get(&tenant, forget_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(journal.status, "completed", "the pending forget finished");
    }

    // One tenant's failure is reported against that tenant and does not stop
    // the sweep reaching the others.
    #[tokio::test]
    async fn a_failed_tenant_sweep_is_reported_and_the_others_still_run() {
        let store = MockStorage::new();
        let now = jiff::Timestamp::now();
        let (broken, healthy) = (ctx(), ctx());
        register(&store, &broken, now).await;
        register(&store, &healthy, now).await;
        put_journal(
            &store,
            &broken,
            Uuid::new_v4(),
            &[],
            "no-such-mode",
            "in_progress",
            now,
        )
        .await;
        let sid = Uuid::new_v4();
        let pending = put_entity(&store, &healthy, sid, "pending", "finish me").await;
        put_journal(
            &store,
            &healthy,
            Uuid::new_v4(),
            &[(pending, sid)],
            "retract",
            "in_progress",
            now,
        )
        .await;

        let report = sweep_registered_tenants(&store, "test-sweep", 7, now)
            .await
            .unwrap();

        assert_eq!(report.failed.len(), 1, "{report:?}");
        assert_eq!(report.failed[0].0, broken.tenant_id);
        assert!(report.failed[0].1.contains("1 of 1"), "{report:?}");
        assert_eq!(
            report.swept,
            vec![TenantSweepOutcome {
                tenant_id: healthy.tenant_id,
                purged: 0,
                recovered: 1,
            }]
        );
    }

    // An unreadable registry is an error, never an empty sweep.
    #[tokio::test]
    async fn the_retention_sweep_fails_when_the_registry_is_unreadable() {
        let store = MockStorage::new();
        *store.force_tenant_registry_error.lock().await = Some("no table".into());
        let err = sweep_registered_tenants(&store, "test-sweep", 7, jiff::Timestamp::now())
            .await
            .expect_err("an unreadable registry must fail the sweep");
        assert!(err.to_string().contains("tenant registry"), "{err}");
    }
}

//! Creating concepts once, and linking each mention to them.
//!
//! ## Why this is not part of extraction
//!
//! An extractor proposes a *name* per mention. That is not a concept. In a real
//! corpus the same concept appears in many chunks and many documents, spelled
//! `backpressure`, `Backpressure`, and `backpressure ` with a trailing space. If
//! each mention became its own node then every "backpressure" in the store would
//! be a different thing, nothing would ever connect to anything, and "everything
//! about backpressure" would be unanswerable — which is the only question a concept
//! exists to answer.
//!
//! So a concept is created **once** per canonical name, and every mention becomes a
//! **link** to it. The link is the evidence; the concept is the identity.
//!
//! ## Two names, deliberately
//!
//! [`ConceptLink`] carries both the canonical key that decided the identity and the
//! author's spelling for display. Collapsing them would mean either the graph forks
//! on capitalisation or the store silently rewrites what the author wrote. Neither
//! is acceptable, so they are separate fields.
//!
//! ## The relation is declared
//!
//! `ferrosa:mentions` (domain `ferrosa:Artifact`, range `ferrosa:Concept`) comes from
//! the ontology. It asserts reference and nothing stronger, so creating a link never
//! claims more than was observed.

use serde::{Deserialize, Serialize};

use crate::ner_proposal::ProposedEntity;

/// The ontology relation a concept link uses.
pub const MENTIONS_RELATION: &str = "ferrosa:mentions";

/// The ontology class a concept must be declared as to be linked.
pub const CONCEPT_CLASS: &str = "ferrosa:Concept";

/// A mention linked to a concept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConceptLink {
    /// The concept's identity, derived from the canonical name. Stable across runs
    /// and shared by every mention of the same concept.
    pub concept_id: uuid::Uuid,
    /// The canonical key that decided the identity. Lowercased and whitespace-folded;
    /// a key, not a label.
    pub concept_key: String,
    /// The name as the author wrote it, for display. Never rewritten to the key.
    pub concept_name: String,
    /// The declared vocabulary term id, always [`CONCEPT_CLASS`] for a concept link.
    pub term_id: String,
    /// The relation asserted, always [`MENTIONS_RELATION`].
    pub relation: String,
    /// The extractor that proposed the mention, carried through for auditability.
    pub extractor: String,
    /// Where the mention was, so the link can be checked against the text.
    pub span: crate::ner_proposal::Span,
    /// The chunk the mention came from, when the evidence was chunked.
    pub chunk_ordinal: Option<usize>,
}

/// The result of linking a text's concepts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConceptOutcome {
    /// Mentions were linked. The concepts among them are created once each.
    Linked { links: Vec<ConceptLink> },
    /// Nothing in the input was a concept.
    Nothing,
}

/// The canonical key for a concept name.
///
/// Case- and whitespace-insensitive, because `Backpressure` and `backpressure ` are
/// the same concept and a corpus will contain both. Unicode whitespace is folded via
/// [`char::is_whitespace`] rather than an ASCII-only table, and runs of whitespace
/// collapse to one space, so a non-breaking space between words does not fork the
/// identity.
///
/// What this deliberately does NOT do is stem, singularise, or otherwise guess that
/// two different words mean one thing. `backpressure` and `back-pressure` stay
/// distinct. Merging on a guess would fuse concepts that a reader can see are
/// different, and there is no way back from a wrong merge — whereas the ontology
/// already provides [`crate::rule_palette::VocabularyTerm::alt_labels`] for a
/// curator to state, explicitly, that two names are one concept.
fn canonical_key(name: &str) -> String {
    let mut key = String::with_capacity(name.len());
    let mut last_was_space = false;
    for ch in name.trim().chars() {
        if ch.is_whitespace() {
            if !last_was_space {
                key.push(' ');
            }
            last_was_space = true;
        } else {
            key.extend(ch.to_lowercase());
            last_was_space = false;
        }
    }
    key
}

/// Namespace for concept ids, dedicated the way tag entities have their own.
///
/// A dedicated namespace rather than the shared OID one: `uuid5(OID, "concept:rust")`
/// is a value any other derived id in the codebase could also produce, and two
/// unrelated things sharing an id is not a collision to discover later.
const FMEM_CONCEPT_NS: uuid::Uuid =
    uuid::Uuid::from_u128(0x9f40_2b17_5c8d_4a61_be03_77d2_8f19_c4a6);

/// A concept's identity, derived from its owning tenant and its canonical key.
///
/// Derived rather than random so re-running an ingest resolves to the same concept
/// instead of creating a second node for one that already exists. Scoped to the
/// tenant because two tenants declaring `rust` are two different concepts, and a shared
/// id would leak one tenant's concept into another's graph -- the tag entities are
/// scoped the same way (`scope::tenant_tag_entity_uuid`).
pub fn concept_id_for(tenant_id: uuid::Uuid, key: &str) -> uuid::Uuid {
    let mut bytes: Vec<u8> = Vec::with_capacity(16 + key.len());
    bytes.extend_from_slice(tenant_id.as_bytes());
    bytes.extend_from_slice(key.as_bytes());
    uuid::Uuid::new_v5(&FMEM_CONCEPT_NS, &bytes)
}

/// What a persistence pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PersistOutcome {
    /// Concept entities upserted.
    pub concepts_written: usize,
    /// Concept upserts that failed. The edge is still written against the derived id.
    pub concepts_failed: usize,
    /// `mentions` edges written.
    pub links_written: usize,
    /// Links that could not be written.
    pub links_failed: usize,
}

/// Store the concepts a document declared, and link the document to each.
///
/// ## The concept is Global, the link is not
///
/// A concept is shared knowledge: it must be visible from every session, or two
/// documents that both declare `rust` would each get a private concept and nothing
/// would connect. So the concept entity is written into the tenant's global-sentinel
/// session, the same partition tags live in (`scope::resolve_storage_session`).
///
/// The edge, by contrast, is evidence *about this document*, so it is written from the
/// declaring document's session and names that document as its source.
///
/// ## A failed upsert does not drop the link
///
/// The concept id is derived, so the edge can name the concept before the concept row
/// exists. When the upsert fails the edge is still written and the failure is counted:
/// a sibling ingest or a later retry materializes the row, and the link is not lost.
/// Skipping the edge on a transient failure is how a document ends up unlinked from a
/// concept it plainly declares -- the same mistake the tag path already fixed.
pub async fn persist_concepts<S: crate::storage::Storage + ?Sized>(
    storage: &S,
    ctx: &crate::types::TenantContext,
    document_id: uuid::Uuid,
    caller_session: uuid::Uuid,
    outcome: &ConceptOutcome,
) -> anyhow::Result<PersistOutcome> {
    let ConceptOutcome::Linked { links } = outcome else {
        // Nothing declared, nothing written. Not an error: most documents declare
        // nothing, and treating that as a failure would make a normal ingest noisy.
        return Ok(PersistOutcome::default());
    };

    let (storage_session, ingested_by) = crate::scope::resolve_storage_session(
        caller_session,
        crate::types::EntityScope::Global,
        ctx.tenant_id,
    );
    let now = chrono::Utc::now();
    let mut stats = PersistOutcome::default();

    // One upsert per distinct concept, however many links name it.
    let mut upserted: std::collections::BTreeSet<uuid::Uuid> = std::collections::BTreeSet::new();

    for link in links {
        if upserted.insert(link.concept_id) {
            match ensure_concept_entity(
                storage,
                ctx,
                storage_session,
                ingested_by,
                &link.concept_id,
                &link.concept_name,
                now,
            )
            .await
            {
                Ok(()) => stats.concepts_written += 1,
                Err(error) => {
                    stats.concepts_failed += 1;
                    tracing::warn!(
                        concept = %link.concept_name,
                        error = %error,
                        "concept upsert failed; writing the mentions edge against the                          derived id anyway -- a sibling or later ingest is expected to                          materialize the row"
                    );
                }
            }
        }

        match crate::graph_write::create_typed_edge(
            storage,
            ctx,
            caller_session,
            document_id,
            MENTIONS_RELATION,
            link.concept_id,
            1.0,
            None,
        )
        .await
        {
            Ok(_) => stats.links_written += 1,
            Err(error) => {
                stats.links_failed += 1;
                tracing::warn!(
                    concept = %link.concept_name,
                    document = %document_id,
                    error = %error,
                    "mentions edge write failed"
                );
            }
        }
    }

    Ok(stats)
}

/// Upsert one concept entity under its derived id.
async fn ensure_concept_entity<S: crate::storage::Storage + ?Sized>(
    storage: &S,
    ctx: &crate::types::TenantContext,
    storage_session: uuid::Uuid,
    ingested_by: Option<uuid::Uuid>,
    concept_id: &uuid::Uuid,
    concept_name: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let entry = crate::types::EntityEntry {
        tenant_id: ctx.tenant_id,
        entity_id: *concept_id,
        session_id: storage_session,
        entity_name: concept_name.to_owned(),
        // The type the platform already scopes as Global and that NER resolves against.
        entity_type: "concept".to_owned(),
        source_fold_id: None,
        context_snippet: String::new(),
        created_at: now,
        scope: crate::types::EntityScope::Global,
        ingested_by_session: ingested_by,
        ..Default::default()
    };
    storage.entity_put(ctx, &entry).await
}

/// The front-matter keys that declare a document's concepts.
///
/// `tags` is how this corpus states its concepts. `category` is a single subject, not
/// a concept list, and is deliberately not included: reading it would put one
/// document's filing cabinet into the concept space.
const CONCEPT_KEYS: [&str; 1] = ["tags"];

/// Create concepts from what a document declares in its front matter.
///
/// ## Why the declaration and not the text
///
/// A concept pass keyed off capitalisation cannot see the concepts a corpus actually
/// declares: this corpus writes `tags: [rust, memory, allocator, jemalloc]`, all
/// lowercase, none of which a capitalised-phrase extractor will ever report. Reading
/// the declaration is also strictly better epistemically — the author is *stating*
/// what the document is about, so a concept drawn from it is a claim someone made
/// rather than a guess we inferred from orthography.
///
/// ## Failing closed
///
/// A front matter block that is absent, unterminated, or whose key holds a structure
/// this reader does not understand yields nothing. Creating a phantom tag from a
/// nested block that was never a tag list is exactly the class of silent invention
/// this module exists to prevent, so the reader refuses rather than repairs.
pub fn concepts_from_front_matter(tenant_id: uuid::Uuid, document: &str) -> ConceptOutcome {
    let Some(block) = front_matter_block(document) else {
        return ConceptOutcome::Nothing;
    };

    let mut links = Vec::new();
    for line in block.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !CONCEPT_KEYS.contains(&key.trim()) {
            continue;
        }
        for declared in parse_declared_list(value) {
            let Some(concept_key) = crate::artifact::normalize_user_tag(&declared).ok() else {
                // An empty or reserved name is not a concept. Reusing the crate's
                // tag rule here means one normalization dialect rather than a
                // second one that drifts from it.
                continue;
            };
            links.push(ConceptLink {
                concept_id: concept_id_for(tenant_id, &concept_key),
                concept_key,
                concept_name: declared,
                term_id: CONCEPT_CLASS.to_owned(),
                relation: MENTIONS_RELATION.to_owned(),
                extractor: DECLARATION_EXTRACTOR.to_owned(),
                span: crate::ner_proposal::Span { start: 0, end: 0 },
                chunk_ordinal: None,
            });
        }
    }

    if links.is_empty() {
        ConceptOutcome::Nothing
    } else {
        ConceptOutcome::Linked { links }
    }
}

/// The extractor name recorded for a concept taken from a document's declaration.
pub const DECLARATION_EXTRACTOR: &str = "front-matter/v1";

/// The body of a leading `---` front matter block.
fn front_matter_block(document: &str) -> Option<String> {
    let text = document.strip_prefix("\u{feff}").unwrap_or(document);
    let rest = text.strip_prefix("---")?;
    // The opening fence must end its line: `---foo` is not front matter.
    let after_open = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))?;
    let mut block = String::new();
    for line in after_open.lines() {
        if line.trim_end() == "---" {
            return Some(block);
        }
        block.push_str(line);
        block.push('\n');
    }
    // Unterminated: refuse rather than treat the whole document as front matter.
    None
}

/// Parse the value side of a declaration into the names it lists.
///
/// Three forms are supported, which is what the corpus and its neighbours use:
///
/// ```text
/// tags: [rust, memory]     an inline list
/// tags: [rust, memory      an inline list with an unclosed bracket
/// tags: solo               a bare scalar
/// tags: "solo"             a quoted scalar
/// ```
///
/// Anything else yields nothing. In particular a nested block (`tags:` followed by
/// indented `key: value` lines) is not a list of names, and reading its keys as tags
/// would invent concepts the author never declared.
fn parse_declared_list(value: &str) -> Vec<String> {
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }

    let inner = if let Some(stripped) = value.strip_prefix('[') {
        stripped.strip_suffix(']').unwrap_or(stripped)
    } else {
        value
    };

    inner
        .split(',')
        .map(strip_quotes)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Remove one layer of matching single or double quotes, leaving the spelling inside.
fn strip_quotes(raw: &str) -> &str {
    let trimmed = raw.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = trimmed
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
        {
            return inner;
        }
    }
    trimmed
}

/// Link every concept mention in `proposals`, creating each concept once.
///
/// Non-concept proposals are skipped, not coerced: an `Organization` linked as a
/// concept would put a company in the concept space and make "everything about X"
/// wrong. Every mention becomes its own link, so two mentions of one concept are one
/// concept and two links.
pub fn link_concepts(tenant_id: uuid::Uuid, proposals: &[ProposedEntity]) -> ConceptOutcome {
    let links: Vec<ConceptLink> = proposals
        .iter()
        .filter(|proposal| proposal.term_id == CONCEPT_CLASS)
        .map(|proposal| {
            let concept_key = canonical_key(&proposal.name);
            ConceptLink {
                concept_id: concept_id_for(tenant_id, &concept_key),
                concept_key,
                concept_name: proposal.name.clone(),
                term_id: proposal.term_id.clone(),
                relation: MENTIONS_RELATION.to_owned(),
                extractor: proposal.extractor.clone(),
                span: proposal.span,
                chunk_ordinal: proposal.chunk_ordinal,
            }
        })
        .collect();

    if links.is_empty() {
        ConceptOutcome::Nothing
    } else {
        ConceptOutcome::Linked { links }
    }
}

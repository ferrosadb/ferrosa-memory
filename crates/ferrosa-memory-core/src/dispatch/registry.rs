//! Tool registry — the single source of truth for a tool's canonical name,
//! wire (public) name, aliases, category, tier, and write classification.
//!
//! Correctness: Correct when the served catalog, the tier-1 visibility filter,
//! the alias resolution, and the consolidation write flag all read from one
//! table, so two lists that must agree cannot drift apart.
//!
//! The table below is the captured pre-registry behavior at `e2c5faf`. It is the
//! equivalence oracle: `tests/tool_registry_contract.rs` fails if any row
//! changes, which is the point — a classification change is now one visible,
//! reviewable edit instead of edits to one of three independent lists.
//!
//! Last revised: 2026-10-04
//! Last changed: Introduced; replaced `canonical_tool_name`, `short_tool_name`,
//! `is_tier1`, and `is_write_tool` as independent sources.

use std::collections::HashMap;
use std::sync::OnceLock;

/// One tool's stable discovery and scheduling metadata.
pub struct ToolMeta {
    /// The canonical (long) tool name, used internally.
    pub name: &'static str,
    /// The public name served in `tools/list`.
    pub wire: &'static str,
    /// Accepted alternative names that resolve to this tool.
    pub aliases: &'static [&'static str],
    /// Catalog category, used for exact-category discovery filtering.
    pub category: &'static str,
    /// Whether the tool is visible in the default `tools/list`.
    pub tier1: bool,
    /// Whether the tool mutates stored data, which dirties idle consolidation.
    pub write: bool,
}

/// Why a registration was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegisterError {
    /// Two tools claimed the same canonical name.
    Duplicate { name: &'static str },
    /// Two tools claimed the same alias.
    AliasCollision {
        alias: &'static str,
        name: &'static str,
    },
}

impl RegisterError {
    /// The offending name, for a diagnostic that names the fix.
    pub fn name(&self) -> &'static str {
        match self {
            RegisterError::Duplicate { name } => name,
            RegisterError::AliasCollision { alias, .. } => alias,
        }
    }
}

/// The frozen tool table. See the module docs for why it is a literal.
pub const TOOLS: &[ToolMeta] = &[
    ToolMeta {
        name: "all_tools",
        wire: "all_tools",
        aliases: &[],
        category: "discovery",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "append_to_fold",
        wire: "fold_append",
        aliases: &["fold_append"],
        category: "folds",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "application_revision_append",
        wire: "application_revision_append",
        aliases: &[],
        category: "applications",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "application_revision_get",
        wire: "application_revision_get",
        aliases: &[],
        category: "applications",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "batch_create_edges",
        wire: "edges_add",
        aliases: &["edges_add"],
        category: "graph",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "batch_delete_edges",
        wire: "edges_delete",
        aliases: &["edges_delete"],
        category: "graph",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "batch_delete_entities",
        wire: "entities_delete",
        aliases: &["entities_delete"],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "batch_ingest",
        wire: "ingest_batch",
        aliases: &["ingest_batch"],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "batch_update_edges",
        wire: "edges_update",
        aliases: &["edges_update"],
        category: "graph",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "batch_update_entities",
        wire: "entities_update",
        aliases: &["entities_update"],
        category: "entities",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "check_intentions",
        wire: "check",
        aliases: &["check"],
        category: "intentions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "check_memo_cache",
        wire: "memo",
        aliases: &["memo"],
        category: "sessions",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "complete_fold",
        wire: "fold_done",
        aliases: &["fold_done"],
        category: "folds",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "complete_intention",
        wire: "done",
        aliases: &["done"],
        category: "intentions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "configure",
        wire: "config",
        aliases: &["config"],
        category: "feedback",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "count_entities_by_type",
        wire: "type_counts",
        aliases: &["type_counts"],
        category: "operations",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "create_edge",
        wire: "edge",
        aliases: &["edge"],
        category: "graph",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "delete_session",
        wire: "delete_session",
        aliases: &[],
        category: "sessions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "demote_memory",
        wire: "demote",
        aliases: &["demote"],
        category: "lifecycle",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "describe",
        wire: "describe",
        aliases: &[
            "ferrosa_memory.system.describe",
            "system.describe",
            "system_describe",
        ],
        category: "operations",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "enrich_entities",
        wire: "enrich",
        aliases: &["enrich"],
        category: "enrichment",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "ensure_parent_tag",
        wire: "tag_parent",
        aliases: &["tag_parent"],
        category: "skills",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "evaluate",
        wire: "evaluate",
        aliases: &[],
        category: "reasoning",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "explain_derived",
        wire: "explain",
        aliases: &["explain"],
        category: "governance",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "explore_connections",
        wire: "explore",
        aliases: &["explore"],
        category: "graph",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "feedback_record",
        wire: "feedback_record",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "find_duplicates",
        wire: "duplicates",
        aliases: &["duplicates"],
        category: "entities",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "find_memory_chain",
        wire: "chain",
        aliases: &["chain"],
        category: "graph",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "forget",
        wire: "forget",
        aliases: &[],
        category: "operations",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "get_chunk_context",
        wire: "chunk_ctx",
        aliases: &["chunk_ctx"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "get_context_window",
        wire: "ctx_window",
        aliases: &["ctx_window"],
        category: "sessions",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "get_context",
        wire: "context",
        aliases: &["context"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "get_item",
        wire: "get",
        aliases: &["get"],
        category: "search",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "get_effective_rule_set",
        wire: "ruleset",
        aliases: &["ruleset"],
        category: "governance",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "get_plan_context",
        wire: "plan",
        aliases: &["plan"],
        category: "sessions",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "get_stats",
        wire: "stats",
        aliases: &["stats"],
        category: "operations",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "get_temporal_chain",
        wire: "history",
        aliases: &["history"],
        category: "temporal",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "get_turn_chain",
        wire: "turn_chain",
        aliases: &["turn_chain"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "hybrid_search",
        wire: "search",
        aliases: &["search"],
        category: "search",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "importance_score",
        wire: "importance",
        aliases: &["importance"],
        category: "scoring",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "ingest_context_segments",
        wire: "ctx_ingest",
        aliases: &["ctx_ingest"],
        category: "sessions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "ingest_conversation",
        wire: "ingest_conversation",
        aliases: &[],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "ingest_entities",
        wire: "ingest_many",
        aliases: &["ingest_many"],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "ingest_skill",
        wire: "skill_ingest",
        aliases: &["skill_ingest"],
        category: "skills",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "invoke_skill",
        wire: "skill",
        aliases: &["skill"],
        category: "skills",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "list_derived_cache",
        wire: "derived_cache",
        aliases: &["derived_cache"],
        category: "reasoning",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "list_entities",
        wire: "list",
        aliases: &["list"],
        category: "entities",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "list_intentions",
        wire: "intentions",
        aliases: &["intentions"],
        category: "intentions",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "manage_aliases",
        wire: "aliases",
        aliases: &["aliases"],
        category: "governance",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "manage_approvals",
        wire: "approvals",
        aliases: &["approvals"],
        category: "governance",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "manage_authority",
        wire: "authority",
        aliases: &["authority"],
        category: "search",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "manage_claims",
        wire: "claims",
        aliases: &["claims"],
        category: "governance",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "manage_rules",
        wire: "rules",
        aliases: &["rules"],
        category: "governance",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "memory_metrics",
        wire: "metrics",
        aliases: &["metrics"],
        category: "operations",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "migration_status",
        wire: "migrations",
        aliases: &["migrations"],
        category: "operations",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "note_share_create",
        wire: "note_share_create",
        aliases: &[],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "note_share_read",
        wire: "note_share_read",
        aliases: &[],
        category: "entities",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "note_share_revoke",
        wire: "note_share_revoke",
        aliases: &[],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "predict_needed",
        wire: "predict",
        aliases: &["predict"],
        category: "retrieval",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "promote_memory",
        wire: "promote",
        aliases: &["promote"],
        category: "lifecycle",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "promote_entity_scope",
        wire: "promote_scope",
        aliases: &["promote_scope"],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "promote_predicate",
        wire: "pred_promote",
        aliases: &["pred_promote"],
        category: "reasoning",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "pull_commit",
        wire: "pull_commit",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "pull_preview",
        wire: "pull_preview",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "query_derived",
        wire: "derive",
        aliases: &["derive"],
        category: "reasoning",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "record_feedback",
        wire: "feedback",
        aliases: &["feedback"],
        category: "feedback",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "record_outcome",
        wire: "outcome",
        aliases: &["outcome"],
        category: "feedback",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "recursive_explore",
        wire: "recurse",
        aliases: &["recurse"],
        category: "retrieval",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_add",
        wire: "remote_add",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_capabilities",
        wire: "remote_capabilities",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_detail",
        wire: "remote_detail",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_explain_policy",
        wire: "remote_explain_policy",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_health",
        wire: "remote_health",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_list",
        wire: "remote_list",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_remove",
        wire: "remote_remove",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "remote_update_policy",
        wire: "remote_update_policy",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "restore_forgotten",
        wire: "restore",
        aliases: &["restore"],
        category: "operations",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "retrieve_entities",
        wire: "find",
        aliases: &["find"],
        category: "entities",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "retrieve_fold_context",
        wire: "fold",
        aliases: &["fold"],
        category: "folds",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "retrieve_skills_for_context",
        wire: "skills",
        aliases: &["skills"],
        category: "skills",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "run_consolidation",
        wire: "consolidate",
        aliases: &["consolidate"],
        category: "consolidation",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "search_context_segments",
        wire: "ctx_search",
        aliases: &["ctx_search"],
        category: "sessions",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "session_task_cancel",
        wire: "task_cancel",
        aliases: &["task_cancel"],
        category: "sessions",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "session_task_complete",
        wire: "task_done",
        aliases: &["task_done"],
        category: "sessions",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "session_task_current",
        wire: "task_current",
        aliases: &["task_current"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "session_task_focus",
        wire: "task_focus",
        aliases: &["task_focus"],
        category: "sessions",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "session_task_get",
        wire: "task_get",
        aliases: &["task_get"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "session_task_list",
        wire: "task_list",
        aliases: &["task_list"],
        category: "sessions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "session_task_observe",
        wire: "task_observe",
        aliases: &["task_observe"],
        category: "sessions",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "session_task_put",
        wire: "task_put",
        aliases: &["task_put"],
        category: "sessions",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "set_foresight",
        wire: "set_foresight",
        aliases: &[],
        category: "intentions",
        tier1: true,
        write: false,
    },
    ToolMeta {
        name: "set_intention",
        wire: "intend",
        aliases: &["intend"],
        category: "intentions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "smart_ingest",
        wire: "ingest",
        aliases: &["ingest"],
        category: "cognitive",
        tier1: true,
        write: true,
    },
    ToolMeta {
        name: "snooze_intention",
        wire: "snooze",
        aliases: &["snooze"],
        category: "intentions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "spread_activation",
        wire: "spread",
        aliases: &["spread"],
        category: "retrieval",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "start_fold",
        wire: "fold_start",
        aliases: &["fold_start"],
        category: "folds",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "store_memo_result",
        wire: "memo_store",
        aliases: &["memo_store"],
        category: "sessions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "teach_query_stream",
        wire: "teach_query_stream",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "trust_update",
        wire: "trust_update",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "update_plan_node",
        wire: "plan_update",
        aliases: &["plan_update"],
        category: "sessions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "upsert_entity",
        wire: "upsert",
        aliases: &["upsert"],
        category: "entities",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "usage_mark",
        wire: "usage_mark",
        aliases: &[],
        category: "remotes",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "verify_skill",
        wire: "skill_verify",
        aliases: &["skill_verify"],
        category: "skills",
        tier1: false,
        write: false,
    },
    ToolMeta {
        name: "write_plan_node",
        wire: "plan_write",
        aliases: &["plan_write"],
        category: "sessions",
        tier1: false,
        write: true,
    },
    ToolMeta {
        name: "write_temporal_fact",
        wire: "fact",
        aliases: &["fact"],
        category: "temporal",
        tier1: false,
        write: true,
    },
];

/// Resolves tool names and answers the tier, write, and wire-name questions
/// from one table.
pub struct ToolRegistry {
    canonical: HashMap<&'static str, &'static ToolMeta>,
    alias: HashMap<&'static str, &'static str>,
    order: Vec<&'static str>,
}

impl ToolRegistry {
    /// An empty registry, for tests and for building a subset.
    pub fn empty() -> Self {
        Self {
            canonical: HashMap::new(),
            alias: HashMap::new(),
            order: Vec::new(),
        }
    }

    /// The standard registry containing every tool in [`TOOLS`].
    pub fn standard() -> Self {
        let mut registry = Self::empty();
        for meta in TOOLS {
            registry
                .register(meta)
                .expect("the frozen tool table has no duplicate names or aliases");
        }
        registry
    }

    /// Register one tool. Refuses a duplicate canonical name, a duplicate wire
    /// name, or a colliding alias, so an ambiguous registry cannot be built.
    pub fn register(&mut self, meta: &'static ToolMeta) -> Result<(), RegisterError> {
        if self.canonical.contains_key(meta.name) || self.alias.contains_key(meta.wire) {
            return Err(RegisterError::Duplicate { name: meta.name });
        }
        for alias in meta.aliases {
            if self.alias.contains_key(*alias) || self.canonical.contains_key(*alias) {
                return Err(RegisterError::AliasCollision {
                    alias,
                    name: meta.name,
                });
            }
        }
        for alias in meta.aliases {
            self.alias.insert(alias, meta.name);
        }
        self.alias.insert(meta.wire, meta.name);
        self.canonical.insert(meta.name, meta);
        self.order.push(meta.name);
        Ok(())
    }

    /// The canonical name for a tool name, wire name, or alias. An unknown name
    /// is returned unchanged so callers can still report it in an error.
    pub fn canonical<'a>(&self, name: &'a str) -> &'a str {
        match self.alias.get(name) {
            Some(canonical) => canonical,
            None => name,
        }
    }

    /// Whether a name, wire name, or alias is registered.
    pub fn contains(&self, name: &str) -> bool {
        self.canonical.contains_key(self.canonical(name))
    }

    /// The registry entry for a name, wire name, or alias.
    pub fn get(&self, name: &str) -> Option<&'static ToolMeta> {
        self.canonical.get(self.canonical(name)).copied()
    }

    /// The public name served in `tools/list` for a name or alias.
    pub fn wire<'a>(&self, name: &'a str) -> &'a str {
        match self.get(name) {
            Some(meta) => meta.wire,
            None => name,
        }
    }

    /// The catalog category for a tool, or `None` when unknown.
    pub fn category(&self, name: &str) -> Option<&'static str> {
        self.get(name).map(|meta| meta.category)
    }

    /// Whether the tool is visible in the default `tools/list`.
    pub fn is_tier1(&self, name: &str) -> bool {
        self.get(name).is_some_and(|meta| meta.tier1)
    }

    /// Whether the tool mutates stored data.
    pub fn is_write(&self, name: &str) -> bool {
        self.get(name).is_some_and(|meta| meta.write)
    }

    /// Every canonical tool name, in registration order.
    pub fn names(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.order.iter().copied()
    }

    /// How many tools are registered.
    pub fn len(&self) -> usize {
        self.order.len()
    }

    /// Whether the registry holds no tools.
    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::standard()
    }
}

static STANDARD: OnceLock<ToolRegistry> = OnceLock::new();

/// The process-wide standard registry.
///
/// Callers on the serving path use this rather than [`ToolRegistry::standard`]
/// so the table is indexed once, not rebuilt per tool call.
pub fn tools() -> &'static ToolRegistry {
    STANDARD.get_or_init(ToolRegistry::standard)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_registry_contains_every_tool() {
        let registry = ToolRegistry::standard();
        assert_eq!(registry.len(), TOOLS.len());
        for meta in TOOLS {
            assert!(registry.contains(meta.name));
            assert_eq!(registry.wire(meta.name), meta.wire);
            assert_eq!(registry.category(meta.name), Some(meta.category));
        }
    }

    #[test]
    fn every_alias_and_wire_name_resolves_to_its_canonical_tool() {
        let registry = ToolRegistry::standard();
        for meta in TOOLS {
            assert_eq!(registry.canonical(meta.wire), meta.name);
            for alias in meta.aliases {
                assert_eq!(registry.canonical(alias), meta.name);
            }
        }
    }
}

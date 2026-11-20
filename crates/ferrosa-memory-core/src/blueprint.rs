//! Module: account-scoped launch blueprints.
//!
//! A BLUEPRINT is a reusable launch configuration. The operator picks one,
//! changes options, and REALIZES it into something running; realizing does not
//! consume it, so a blueprint is a template and this module stores templates,
//! never runs.
//!
//! Blueprints belong to the ACCOUNT, not to a machine or a conversation
//! (teams-wiring D7), which is why `ddl/067_account_blueprints.cql` partitions
//! on the account alone rather than on the `(tenant_id, session_id)` pair
//! everything else here uses. The reasoning is recorded in that file's header.
//!
//! ## A blueprint is a GRAPH, not one flat agent
//!
//! It carries `nodes` and `edges`. D11: "a blueprint may realize to a team --
//! its nodes are exactly runtime + harness + prompt + capabilities, which is
//! what a blueprint already is. One mechanism, whether it realizes one agent
//! or several." A single-agent blueprint is a one-node, zero-edge blueprint
//! and takes the same path; nothing here special-cases it.
//!
//! The first real blueprint is `note-to-work-items`, the team that actually
//! ran: a `claude` summariser handing to a `codex` filer across one edge. Two
//! DIFFERENT harnesses in one blueprint is the thing the flat shape this
//! replaced could not express.
//!
//! ## Why the graph is carried as verbatim JSON
//!
//! `nodes` and `edges` are held and stored as the JSON arrays they arrived as,
//! and are never destructured into typed fields here.
//!
//! The names inside them -- `runtime`, `harness`, each entry of
//! `capabilities` -- are the coordinator's own `Runtime::name()`,
//! `Harness::name()` and `Capability::name()` spellings. Per D9 the
//! coordinator's enum is canonical and this is a projection of it, so a copy
//! of that enum compiled into ferrosa-memory would only ever be older: a newer
//! coordinator's runtime would come back as this build's default, and the
//! client could never report what it actually got.
//!
//! The same argument reaches one level further than the names. A typed struct
//! of a closed shape drops a FIELD it has never heard of just as silently as a
//! closed enum drops a name, and the operator's blueprint comes back missing
//! something they wrote. Keeping the graph as JSON is what makes "comes back
//! spelled exactly as it went in" true of the whole node, not only of the two
//! fields someone thought to list.
//!
//! What IS checked is the shape a realize path has to iterate: each is an
//! array, every entry is an object, and both are bounded. Nothing about what
//! is INSIDE an entry.
//!
//! Correctness: correct when a blueprint written on one machine reads back
//! unchanged on another, an unknown runtime, harness, capability or node field
//! survives that trip, node and edge order is the author's, and a blueprint
//! with no id is refused rather than stored under an invented one.
//!
//! Last revised: 2026-09-20
//! Last changed: A blueprint became a graph of nodes and edges.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Longest accepted blueprint id. A slug, not a paragraph.
pub const MAX_BLUEPRINT_ID_BYTES: usize = 128;

/// Longest accepted value for a short descriptive field.
pub const MAX_BLUEPRINT_FIELD_BYTES: usize = 4 * 1024;

/// Most nodes one blueprint may declare.
pub const MAX_BLUEPRINT_NODES: usize = 32;

/// Most edges one blueprint may declare.
///
/// Larger than the node bound because a dense graph has more edges than nodes,
/// and D3 permits cycles.
pub const MAX_BLUEPRINT_EDGES: usize = 128;

/// Longest accepted serialization of `nodes`, and of `edges`, separately.
///
/// Bounded by SIZE as well as by count: a handful of nodes carrying very long
/// system prompts is the realistic way to overrun a CQL row, and a count bound
/// alone would not see it.
pub const MAX_BLUEPRINT_GRAPH_BYTES: usize = 256 * 1024;

/// One reusable launch configuration belonging to an account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blueprint {
    /// Stable operator-chosen slug, unique within the account.
    pub id: String,
    /// Display name.
    pub title: String,
    /// One-line description of what it launches.
    pub summary: String,
    /// What the operator gets out of running it.
    pub outcome: String,
    /// Icon name the shells render it with.
    pub icon: String,
    /// Where it sits in the operator's journey.
    pub stage: String,
    /// What realizing it produces -- one agent, a team, and so on.
    pub solution_kind: String,
    /// The graph's nodes: a JSON array of objects, verbatim.
    ///
    /// Each carries runtime, harness, prompt and capabilities in the
    /// coordinator's spellings. Deliberately not a typed collection -- see the
    /// module header.
    pub nodes: serde_json::Value,
    /// The graph's edges: a JSON array of objects, verbatim.
    ///
    /// ADR-009 keeps an edge's two prompts apart -- `condition` (when the
    /// source should involve the target) and `message` (what the target is
    /// told). Storing the object whole is what keeps them apart here too.
    pub edges: serde_json::Value,
    /// When this template last changed.
    pub updated_at: DateTime<Utc>,
}

/// Every short descriptive field, paired with the wire key it is read from.
///
/// One list so a field cannot be read on the way in and forgotten on the way
/// out, which is how a wire shape drifts from itself.
const TEXT_FIELDS: [&str; 6] = [
    "title",
    "summary",
    "outcome",
    "icon",
    "stage",
    "solution_kind",
];

impl Blueprint {
    /// Read one blueprint off the wire.
    ///
    /// `updated_at` is the one field the SERVER owns: an absent or unparseable
    /// value is stamped with the current time rather than refused, because the
    /// client is not the authority on when the row changed. Every other field
    /// is taken exactly as given.
    pub fn from_wire(value: &serde_json::Value) -> Result<Self, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "a blueprint must be a JSON object".to_owned())?;
        let id = object
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "blueprint_put needs an id".to_owned())?
            .to_owned();
        if id.len() > MAX_BLUEPRINT_ID_BYTES {
            return Err(format!(
                "blueprint id is {} bytes, over the {MAX_BLUEPRINT_ID_BYTES}-byte limit",
                id.len()
            ));
        }
        let mut text: BTreeMap<&str, String> = BTreeMap::new();
        for key in TEXT_FIELDS {
            let raw = optional_string(object, key)?;
            if raw.len() > MAX_BLUEPRINT_FIELD_BYTES {
                return Err(format!(
                    "blueprint {key} is {} bytes, over the {MAX_BLUEPRINT_FIELD_BYTES}-byte limit",
                    raw.len()
                ));
            }
            text.insert(key, raw);
        }
        let nodes = graph_array(object, "nodes", MAX_BLUEPRINT_NODES)?;
        let edges = graph_array(object, "edges", MAX_BLUEPRINT_EDGES)?;
        // Server-owned. An absent or malformed timestamp is stamped, NOT
        // refused: the client does not decide when the account's copy changed.
        let updated_at = object
            .get("updated_at")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|parsed| parsed.with_timezone(&Utc))
            .unwrap_or_else(Utc::now);
        let take = |key: &str| text.get(key).cloned().unwrap_or_default();
        Ok(Self {
            id,
            title: take("title"),
            summary: take("summary"),
            outcome: take("outcome"),
            icon: take("icon"),
            stage: take("stage"),
            solution_kind: take("solution_kind"),
            nodes,
            edges,
            updated_at,
        })
    }

    /// Render one blueprint onto the wire, in the shape the shells parse.
    pub fn to_wire(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "summary": self.summary,
            "outcome": self.outcome,
            "icon": self.icon,
            "stage": self.stage,
            "solution_kind": self.solution_kind,
            "nodes": self.nodes,
            "edges": self.edges,
            "updated_at": self.updated_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        })
    }
}

/// Read `nodes` or `edges`: an array of objects, bounded, otherwise verbatim.
///
/// Absent is an EMPTY graph rather than a refusal -- a blueprint being drafted
/// has no nodes yet, and that is a state worth saving. A value of the wrong
/// type is an error, because an operator who sent one meant something.
///
/// Nothing looks inside an entry. Validating a node's `runtime` or `harness`
/// here would be an older store overruling a newer build about its own
/// vocabulary; the check that a named runtime can actually be RUN belongs in
/// the realize path, which is the only layer that knows what this host has.
fn graph_array(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    max_entries: usize,
) -> Result<serde_json::Value, String> {
    let entries = match object.get(key) {
        None | Some(serde_json::Value::Null) => return Ok(serde_json::Value::Array(Vec::new())),
        Some(serde_json::Value::Array(entries)) => entries,
        Some(_) => return Err(format!("blueprint {key} must be an array")),
    };
    if entries.len() > max_entries {
        return Err(format!(
            "a blueprint may declare at most {max_entries} {key}, and this one declares {}",
            entries.len()
        ));
    }
    if !entries.iter().all(serde_json::Value::is_object) {
        return Err(format!("every entry in blueprint {key} must be an object"));
    }
    let encoded = serde_json::to_string(entries)
        .map_err(|error| format!("blueprint {key} could not be encoded: {error}"))?;
    if encoded.len() > MAX_BLUEPRINT_GRAPH_BYTES {
        return Err(format!(
            "blueprint {key} is {} bytes, over the {MAX_BLUEPRINT_GRAPH_BYTES}-byte limit",
            encoded.len()
        ));
    }
    Ok(serde_json::Value::Array(entries.clone()))
}

/// Read a graph back out of its stored TEXT column.
///
/// PURE, and public-in-crate SO IT CAN BE TESTED. The CQL read path needs a
/// live cluster to call, which is exactly how this decision went unguarded:
/// reverting it to `unwrap_or_default()` left the whole suite green, because
/// nothing could reach the branch. `classify_command` in
/// `ferrosa-memory-sync` was extracted for the same reason and says so.
///
/// Three outcomes, and the difference between the second and third is the
/// whole point:
///
/// - absent or blank -> an EMPTY graph. A row written before the column
///   existed, or a blueprint still being drafted, genuinely has no nodes.
/// - unreadable -> an ERROR. Answering `[]` would hand the operator their own
///   blueprint with its team silently removed, rendered as something they
///   never wrote, with nothing anywhere to say a row failed to parse.
/// - readable -> exactly what was stored, entries and order intact, including
///   fields this build has never heard of.
pub(crate) fn stored_graph(
    blueprint_id: &str,
    column: &str,
    stored: Option<&str>,
) -> anyhow::Result<serde_json::Value> {
    let Some(raw) = stored.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(serde_json::Value::Array(Vec::new()));
    };
    let parsed: serde_json::Value = serde_json::from_str(raw).map_err(|error| {
        anyhow::anyhow!("blueprint {blueprint_id} has unreadable {column}: {error}")
    })?;
    let serde_json::Value::Array(entries) = parsed else {
        anyhow::bail!("blueprint {blueprint_id} has {column} that is not an array");
    };
    if !entries.iter().all(serde_json::Value::is_object) {
        anyhow::bail!("blueprint {blueprint_id} has an entry in {column} that is not an object");
    }
    Ok(serde_json::Value::Array(entries))
}

/// Read one optional string field, refusing a value of the wrong TYPE.
///
/// Absent is empty; a number or an object where a string belongs is an error
/// rather than a silent empty, because the two mean different things and a
/// client that sent the wrong type needs to hear so.
fn optional_string(
    object: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Result<String, String> {
    match object.get(key) {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("blueprint {key} must be a string")),
    }
}

/// Storage seam for account-scoped blueprints.
///
/// Behind a small dyn-compatible trait for the same reason `NoteMemoryWriter`
/// is: the listener's protocol tests prove list/put end to end without a live
/// CQL cluster, while the listener itself supplies `CqlStorage`.
pub trait BlueprintStore: Send + Sync {
    /// Every blueprint this account holds, in blueprint-id order.
    fn list_blueprints<'a>(
        &'a self,
        account_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<Blueprint>>> + Send + 'a>>;

    /// Store or replace one blueprint. An upsert: a blueprint is a template,
    /// and saving it again is an edit rather than a second row.
    fn put_blueprint<'a>(
        &'a self,
        account_id: Uuid,
        blueprint: &'a Blueprint,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>;
}

/// Deterministic in-memory store for protocol and domain tests.
///
/// Keyed the way the table is -- account, then blueprint id -- so a test that
/// passes here is exercising the same scoping rule the CQL partition enforces.
#[derive(Default)]
pub struct InMemoryBlueprintStore {
    rows: Mutex<BTreeMap<(Uuid, String), Blueprint>>,
}

impl InMemoryBlueprintStore {
    /// An empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl BlueprintStore for InMemoryBlueprintStore {
    fn list_blueprints<'a>(
        &'a self,
        account_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<Blueprint>>> + Send + 'a>> {
        Box::pin(async move {
            let rows = self
                .rows
                .lock()
                .map_err(|error| anyhow::anyhow!("blueprint store poisoned: {error}"))?;
            Ok(rows
                .iter()
                .filter(|((account, _), _)| *account == account_id)
                .map(|(_, blueprint)| blueprint.clone())
                .collect())
        })
    }

    fn put_blueprint<'a>(
        &'a self,
        account_id: Uuid,
        blueprint: &'a Blueprint,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut rows = self
                .rows
                .lock()
                .map_err(|error| anyhow::anyhow!("blueprint store poisoned: {error}"))?;
            rows.insert((account_id, blueprint.id.clone()), blueprint.clone());
            Ok(())
        })
    }
}

/// The one partition read and the one upsert `ddl/067_account_blueprints.cql`
/// was shaped for.
///
/// `nodes` and `edges` are TEXT columns holding the JSON arrays verbatim. The
/// row is keyed by account and blueprint id and is always read WHOLE, so
/// nothing needs to query inside the graph -- and a typed CQL collection of a
/// closed shape is exactly where the "comes back spelled as it went in"
/// guarantee would be quietly lost.
///
/// Every column is read by NAME, and a row whose stored graph cannot be parsed
/// is an ERROR rather than a skipped row: a listing that silently dropped one
/// blueprint would show the operator a shorter list with nothing to say why.
// The same scylla 0.15 LegacySession API the rest of `cql_storage` uses, and
// deprecated upstream for the same reason. Scoped here rather than crate-wide
// so the migration to the generic deserialization API finds this call site by
// grep along with the others, instead of it hiding behind a module-level
// allow. See the header of `cql_storage.rs`.
#[allow(deprecated)]
impl BlueprintStore for crate::cql_storage::CqlStorage {
    fn list_blueprints<'a>(
        &'a self,
        account_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<Blueprint>>> + Send + 'a>> {
        Box::pin(async move {
            let query = format!(
                "SELECT blueprint_id, title, summary, outcome, icon, stage, solution_kind, \
                 nodes, edges, updated_at \
                 FROM {}.account_blueprints WHERE account_id = ?",
                self.keyspace()
            );
            let result = self.session().query_unpaged(query, (account_id,)).await?;
            let map = crate::cql_storage::build_col_map(result.col_specs());
            result
                .rows_or_empty()
                .iter()
                .map(|row| {
                    let text = |name: &str| -> anyhow::Result<String> {
                        Ok(
                            crate::cql_storage::cql_get::<Option<String>>(row, &map, name)?
                                .unwrap_or_default(),
                        )
                    };
                    let id = text("blueprint_id")?;
                    // The decision lives in `stored_graph`, which a test can
                    // reach. Inline here it could not be, and a revert to
                    // `unwrap_or_default()` passed every test in the crate.
                    let graph = |name: &str| -> anyhow::Result<serde_json::Value> {
                        let stored =
                            crate::cql_storage::cql_get::<Option<String>>(row, &map, name)?;
                        stored_graph(&id, name, stored.as_deref())
                    };
                    Ok(Blueprint {
                        title: text("title")?,
                        summary: text("summary")?,
                        outcome: text("outcome")?,
                        icon: text("icon")?,
                        stage: text("stage")?,
                        solution_kind: text("solution_kind")?,
                        nodes: graph("nodes")?,
                        edges: graph("edges")?,
                        // A row with no timestamp is a row written before the
                        // column existed, not a reason to hide it. Stamped at
                        // the epoch so it sorts oldest and is visibly odd,
                        // rather than at "now", which would look freshly saved.
                        updated_at: crate::cql_storage::cql_get::<Option<DateTime<Utc>>>(
                            row,
                            &map,
                            "updated_at",
                        )?
                        .unwrap_or_else(|| {
                            DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_default()
                        }),
                        id,
                    })
                })
                .collect()
        })
    }

    fn put_blueprint<'a>(
        &'a self,
        account_id: Uuid,
        blueprint: &'a Blueprint,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let query = format!(
                "INSERT INTO {}.account_blueprints (account_id, blueprint_id, title, summary, \
                 outcome, icon, stage, solution_kind, nodes, edges, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                self.keyspace()
            );
            self.session()
                .query_unpaged(
                    query,
                    (
                        account_id,
                        &blueprint.id,
                        &blueprint.title,
                        &blueprint.summary,
                        &blueprint.outcome,
                        &blueprint.icon,
                        &blueprint.stage,
                        &blueprint.solution_kind,
                        serde_json::to_string(&blueprint.nodes)?,
                        serde_json::to_string(&blueprint.edges)?,
                        blueprint.updated_at,
                    ),
                )
                .await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod stored_graph_tests {
    use super::*;

    /// An unreadable stored graph is an ERROR, never an empty one.
    ///
    /// Extracted from the CQL read path and tested HERE, the way
    /// `classify_command` was extracted in `control_session.rs`: the read path
    /// needs a live cluster to call, so nothing could reach this decision, and
    /// a revert to `unwrap_or_default()` passed the entire suite. That revert
    /// was made deliberately and every test stayed green.
    ///
    /// What it would have looked like in the field: the operator's two-node
    /// team comes back with no nodes and no edges, rendered as a blueprint
    /// they never wrote, with nothing in any log to say a row failed to parse.
    #[test]
    fn an_unreadable_stored_graph_is_an_error_not_an_empty_graph() {
        let error = stored_graph("note-to-work-items", "nodes", Some("{not json"))
            .expect_err("unreadable stored JSON must not be read as an empty graph");
        let message = error.to_string();
        assert!(message.contains("note-to-work-items"), "{message}");
        assert!(message.contains("nodes"), "{message}");
    }

    /// A row written before the column existed has an EMPTY graph, which is a
    /// real state a draft blueprint is in -- distinct from unreadable.
    #[test]
    fn an_absent_or_blank_stored_graph_is_an_empty_graph() {
        assert_eq!(
            stored_graph("x", "nodes", None).unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            stored_graph("x", "edges", Some("   ")).unwrap(),
            serde_json::json!([])
        );
    }

    /// Stored JSON that parses but is not an array of objects is an error
    /// too. It cannot have been written by `put_blueprint`, so the row was
    /// edited by something else and the graph is not what it claims.
    #[test]
    fn a_stored_graph_that_is_not_an_array_of_objects_is_an_error() {
        let error = stored_graph("x", "nodes", Some(r#"{"id":"summariser"}"#))
            .expect_err("an object where an array belongs must be refused");
        assert!(error.to_string().contains("nodes"), "{error}");
    }

    /// What the store wrote comes back as what it wrote, entries and order
    /// intact, including a field this build does not know.
    #[test]
    fn a_readable_stored_graph_comes_back_whole() {
        let raw =
            r#"[{"id":"summariser","harness":"claude","inference_provider":"x"},{"id":"filer"}]"#;
        let graph = stored_graph("x", "nodes", Some(raw)).unwrap();
        let entries = graph.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["id"], serde_json::json!("summariser"));
        assert_eq!(
            entries[0]["inference_provider"],
            serde_json::json!("x"),
            "a stored field this build does not know was dropped on read"
        );
        assert_eq!(entries[1]["id"], serde_json::json!("filer"), "order held");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first real blueprint: the `note-to-work-items` team that actually
    /// ran, two nodes with DIFFERENT harnesses joined by one live edge.
    fn wire() -> serde_json::Value {
        serde_json::json!({
            "id": "note-to-work-items",
            "title": "Note to work items",
            "summary": "Turn a captured note into filed work items.",
            "outcome": "Nothing you said out loud is lost.",
            "icon": "text.badge.checkmark",
            "stage": "delegate",
            "solution_kind": "agent_team",
            "nodes": [
                {
                    "id": "summariser",
                    "role": "summariser",
                    "harness": "claude",
                    "runtime": "host_process",
                    "system_prompt": "Summarise the note into discrete items.",
                    "capabilities": ["memory_access"]
                },
                {
                    "id": "filer",
                    "role": "filer",
                    "harness": "codex",
                    "runtime": "host_process",
                    "system_prompt": "File each item on the board.",
                    "capabilities": ["memory_access", "write_workspace"]
                }
            ],
            "edges": [
                {
                    "from": "summariser",
                    "to": "filer",
                    "condition": "the summariser produced at least one item",
                    "message": "File these work items: {{output}}"
                }
            ],
            "updated_at": "2026-09-20T12:00:00Z"
        })
    }

    /// The property the wire shape exists for: what one side writes, the other
    /// reads back unchanged. Another shell parses this exact JSON.
    #[test]
    fn a_blueprint_round_trips_through_the_wire_shape() {
        let parsed = Blueprint::from_wire(&wire()).expect("the documented shape must parse");
        assert_eq!(parsed.id, "note-to-work-items");
        assert_eq!(
            parsed.to_wire(),
            wire(),
            "a blueprint did not render back to the JSON it was read from"
        );
    }

    /// A blueprint carries a GRAPH. Two nodes with different harnesses and one
    /// edge between them is the shape the first real blueprint has, and the
    /// flat single-agent shape it replaced could not express it.
    #[test]
    fn a_blueprint_carries_nodes_and_edges_not_one_flat_agent() {
        let parsed = Blueprint::from_wire(&wire()).unwrap();
        let nodes = parsed.nodes.as_array().expect("nodes must be an array");
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0]["harness"], serde_json::json!("claude"));
        assert_eq!(
            nodes[1]["harness"],
            serde_json::json!("codex"),
            "two nodes of one blueprint must be able to use different harnesses"
        );
        let edges = parsed.edges.as_array().expect("edges must be an array");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0]["from"], serde_json::json!("summariser"));
        assert_eq!(edges[0]["to"], serde_json::json!("filer"));
    }

    /// One mechanism, not two: a single-agent blueprint is a one-node,
    /// zero-edge blueprint. Nothing here special-cases it.
    #[test]
    fn a_single_agent_blueprint_is_one_node_and_no_edges() {
        let raw = serde_json::json!({
            "id": "daily-brief",
            "title": "Daily Brief",
            "summary": "A private morning summary.",
            "outcome": "Start the day knowing what changed.",
            "icon": "sun.horizon",
            "stage": "start",
            "solution_kind": "single_agent",
            "nodes": [{
                "id": "brief",
                "role": "brief",
                "harness": "claude",
                "runtime": "micro_vm",
                "system_prompt": "Summarise what changed overnight.",
                "capabilities": ["memory_access"]
            }],
            "edges": [],
            "updated_at": "2026-09-20T12:00:00Z"
        });
        let parsed = Blueprint::from_wire(&raw).expect("a one-node blueprint is a blueprint");
        assert_eq!(parsed.nodes.as_array().unwrap().len(), 1);
        assert!(parsed.edges.as_array().unwrap().is_empty());
        assert_eq!(parsed.to_wire(), raw);
    }

    /// The rule the storage layer must not break: an unknown runtime, harness
    /// or capability is a NEWER build's vocabulary, not a mistake. D9 makes
    /// the coordinator's enum canonical, so normalising here would mean an
    /// older listener silently rewriting a name it had not learnt -- and the
    /// client could never report what it actually got.
    #[test]
    fn an_unknown_runtime_harness_or_capability_survives_verbatim() {
        let mut raw = wire();
        raw["nodes"][0]["runtime"] = serde_json::json!("warp_drive");
        raw["nodes"][0]["harness"] = serde_json::json!("some_harness_from_2027");
        raw["nodes"][0]["capabilities"] = serde_json::json!(["read_the_future"]);
        let parsed = Blueprint::from_wire(&raw).expect("an unknown name is not a parse failure");
        let rendered = parsed.to_wire();
        assert_eq!(
            rendered["nodes"][0]["runtime"],
            serde_json::json!("warp_drive")
        );
        assert_eq!(
            rendered["nodes"][0]["harness"],
            serde_json::json!("some_harness_from_2027")
        );
        assert_eq!(
            rendered["nodes"][0]["capabilities"],
            serde_json::json!(["read_the_future"]),
            "an unknown capability was rewritten on the way through"
        );
    }

    /// The reason `nodes` and `edges` are carried as verbatim JSON rather than
    /// parsed into structs: a FIELD this build has never heard of survives
    /// too. A typed shape drops it silently, and the operator's blueprint
    /// comes back missing something they wrote.
    #[test]
    fn a_node_field_this_build_does_not_know_survives_too() {
        let mut raw = wire();
        raw["nodes"][0]["inference_provider"] = serde_json::json!("some-provider");
        raw["edges"][0]["retry_budget"] = serde_json::json!(3);
        let parsed = Blueprint::from_wire(&raw).expect("an unknown field is not a parse failure");
        let rendered = parsed.to_wire();
        assert_eq!(
            rendered["nodes"][0]["inference_provider"],
            serde_json::json!("some-provider"),
            "an unknown node field was dropped"
        );
        assert_eq!(
            rendered["edges"][0]["retry_budget"],
            serde_json::json!(3),
            "an unknown edge field was dropped"
        );
        assert_eq!(rendered, raw, "the graph did not survive whole");
    }

    /// Node and edge ORDER is the author's. A store that sorted them would
    /// reorder a pipeline, which is a different program.
    #[test]
    fn node_and_edge_order_is_the_authors_order() {
        let mut raw = wire();
        let reversed: Vec<serde_json::Value> = raw["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .cloned()
            .collect();
        raw["nodes"] = serde_json::Value::Array(reversed);
        let parsed = Blueprint::from_wire(&raw).unwrap();
        assert_eq!(
            parsed.to_wire()["nodes"][0]["id"],
            serde_json::json!("filer"),
            "node order was normalised"
        );
    }

    /// A blueprint with no id has nowhere to live: the id is the clustering
    /// key. Storing one under an invented id would give the operator a second
    /// template every time they saved.
    #[test]
    fn a_blueprint_without_an_id_is_refused() {
        let mut raw = wire();
        raw.as_object_mut().unwrap().remove("id");
        assert_eq!(
            Blueprint::from_wire(&raw),
            Err("blueprint_put needs an id".to_owned())
        );
        let mut blank = wire();
        blank["id"] = serde_json::json!("   ");
        assert_eq!(
            Blueprint::from_wire(&blank),
            Err("blueprint_put needs an id".to_owned()),
            "whitespace is not an id"
        );
    }

    /// `nodes` and `edges` must be ARRAYS OF OBJECTS. That is the only thing
    /// checked about the graph -- enough that a realize path can iterate it,
    /// and not so much that a newer node shape is refused by an older store.
    #[test]
    fn a_graph_that_is_not_an_array_of_objects_is_refused() {
        let mut not_array = wire();
        not_array["nodes"] = serde_json::json!({"id": "summariser"});
        assert_eq!(
            Blueprint::from_wire(&not_array),
            Err("blueprint nodes must be an array".to_owned())
        );
        let mut not_objects = wire();
        not_objects["nodes"] = serde_json::json!(["summariser"]);
        assert_eq!(
            Blueprint::from_wire(&not_objects),
            Err("every entry in blueprint nodes must be an object".to_owned())
        );
        let mut bad_edges = wire();
        bad_edges["edges"] = serde_json::json!("summariser -> filer");
        assert_eq!(
            Blueprint::from_wire(&bad_edges),
            Err("blueprint edges must be an array".to_owned())
        );
    }

    /// An absent graph is an EMPTY graph, not a refusal: a blueprint being
    /// drafted has no nodes yet, and that is a state worth saving.
    #[test]
    fn an_absent_graph_is_empty_rather_than_refused() {
        let mut raw = wire();
        let object = raw.as_object_mut().unwrap();
        object.remove("nodes");
        object.remove("edges");
        let parsed = Blueprint::from_wire(&raw).expect("a draft blueprint is still a blueprint");
        assert_eq!(parsed.to_wire()["nodes"], serde_json::json!([]));
        assert_eq!(parsed.to_wire()["edges"], serde_json::json!([]));
    }

    /// A field of the wrong type is an error, not a silent empty string. The
    /// two look identical downstream and mean different things.
    #[test]
    fn a_field_of_the_wrong_type_is_refused_rather_than_emptied() {
        let mut raw = wire();
        raw["title"] = serde_json::json!(7);
        assert_eq!(
            Blueprint::from_wire(&raw),
            Err("blueprint title must be a string".to_owned())
        );
    }

    /// `updated_at` is the server's, so a missing one is stamped rather than
    /// refused -- but nothing else is invented.
    #[test]
    fn a_missing_updated_at_is_stamped_and_nothing_else_is_invented() {
        let mut raw = wire();
        raw.as_object_mut().unwrap().remove("updated_at");
        let before = Utc::now();
        let parsed = Blueprint::from_wire(&raw).expect("a missing timestamp is not fatal");
        assert!(parsed.updated_at >= before - chrono::Duration::seconds(1));
        assert_eq!(parsed.title, "Note to work items", "the rest is untouched");
    }

    /// An oversized graph is refused HERE, before it reaches CQL, so the
    /// operator hears a bounded reason instead of a driver error.
    #[test]
    fn an_oversized_graph_is_refused_with_its_size() {
        let mut raw = wire();
        raw["nodes"][0]["system_prompt"] =
            serde_json::json!("x".repeat(MAX_BLUEPRINT_GRAPH_BYTES + 1));
        let error = Blueprint::from_wire(&raw).expect_err("an oversized graph must be refused");
        assert!(error.contains("nodes"), "{error}");
        assert!(
            error.contains(&MAX_BLUEPRINT_GRAPH_BYTES.to_string()),
            "{error}"
        );
    }

    /// Too many nodes is refused by COUNT as well as by size, so a graph of
    /// ten thousand tiny nodes cannot slip under the byte bound.
    #[test]
    fn too_many_nodes_is_refused_by_count() {
        let mut raw = wire();
        raw["nodes"] = serde_json::Value::Array(
            std::iter::repeat_with(|| serde_json::json!({"id": "n"}))
                .take(MAX_BLUEPRINT_NODES + 1)
                .collect(),
        );
        let error = Blueprint::from_wire(&raw).expect_err("too many nodes must be refused");
        assert!(error.contains(&MAX_BLUEPRINT_NODES.to_string()), "{error}");
    }

    /// The scoping rule D7 exists for: one account cannot read another's
    /// blueprints. The partition key enforces it in CQL; the double enforces
    /// the same thing so a test that passes here means something.
    #[tokio::test]
    async fn one_accounts_blueprints_are_not_another_accounts() {
        let store = InMemoryBlueprintStore::new();
        let mine = Uuid::now_v7();
        let theirs = Uuid::now_v7();
        let blueprint = Blueprint::from_wire(&wire()).unwrap();
        store.put_blueprint(mine, &blueprint).await.unwrap();
        assert_eq!(store.list_blueprints(mine).await.unwrap().len(), 1);
        assert!(
            store.list_blueprints(theirs).await.unwrap().is_empty(),
            "an account read another account's blueprints"
        );
    }

    /// Realizing a blueprint does not consume it, and saving it again is an
    /// EDIT. Two rows for one id would give the operator a duplicate template
    /// every time they changed a word.
    #[tokio::test]
    async fn saving_a_blueprint_twice_replaces_it_rather_than_duplicating_it() {
        let store = InMemoryBlueprintStore::new();
        let account = Uuid::now_v7();
        let first = Blueprint::from_wire(&wire()).unwrap();
        store.put_blueprint(account, &first).await.unwrap();
        let mut edited_wire = wire();
        edited_wire["title"] = serde_json::json!("Note to tasks");
        let edited = Blueprint::from_wire(&edited_wire).unwrap();
        store.put_blueprint(account, &edited).await.unwrap();
        let listed = store.list_blueprints(account).await.unwrap();
        assert_eq!(listed.len(), 1, "an edit created a second template");
        assert_eq!(listed[0].title, "Note to tasks");
    }
}

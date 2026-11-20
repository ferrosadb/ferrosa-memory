//! Synthetic initialization guidance contract; no cluster or providers needed.

use super::*;
use crate::storage::mock::MockStorage;
use crate::types::TenantContext;
use std::collections::BTreeSet;

async fn initialize_guide() -> String {
    let result = dispatch(
        "initialize",
        Value::Null,
        &MockStorage::new(),
        &TenantContext {
            tenant_id: uuid::Uuid::new_v4(),
            session_origin: "synthetic-guide-test".into(),
        },
        &SessionState::default(),
    )
    .await
    .expect("synthetic initialize succeeds");
    let guide = result["instructions"]
        .as_str()
        .expect("initialize instructions");
    assert_eq!(guide, MEMORY_GUIDE);
    guide.to_owned()
}

fn words(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect()
}

#[tokio::test]
async fn initialize_guide_names_correspond_to_public_catalog() {
    let guide = initialize_guide().await;
    let words = words(&guide);
    let session = SessionState::default();
    let catalog = tool_definitions(&session.entity_types);
    let mut failures = Vec::new();
    // Resolve through the existing alias authority, never a second alias map.
    for internal in [
        "check_intentions",
        "hybrid_search",
        "get_chunk_context",
        "record_feedback",
        "smart_ingest",
        "create_edge",
        "set_intention",
        "run_consolidation",
        "restore_forgotten",
        "record_outcome",
        "forget",
        "all_tools",
    ] {
        let public = short_tool_name(internal).unwrap_or(internal);
        assert_eq!(registry::tools().wire(internal), public);
        assert_eq!(registry::tools().canonical(public), internal);
        assert!(
            catalog.iter().any(|tool| tool.name == public),
            "catalog: {public}"
        );
        if !words.contains(public) {
            failures.push(format!("initialize guidance missing public tool {public}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn initialize_guide_does_not_instruct_legacy_calls() {
    let guide = initialize_guide().await;
    let words = words(&guide);
    let mut legacy = Vec::new();
    for tool in registry::TOOLS {
        // Old names remain accepted by dispatch, but must not be taught here.
        assert_eq!(registry::tools().canonical(tool.name), tool.name);
        assert_eq!(registry::tools().canonical(tool.wire), tool.name);
        for name in std::iter::once(tool.name).chain(tool.aliases.iter().copied()) {
            if name != tool.wire && words.contains(name) {
                legacy.push(name);
            }
        }
    }
    assert!(
        legacy.is_empty(),
        "legacy callable names in initialize: {legacy:?}"
    );
}

#[tokio::test]
async fn initialize_guide_respects_optional_and_subset_capabilities() {
    let guide = initialize_guide().await;
    let capability = guide
        .split("\n\n")
        .find(|paragraph| paragraph.starts_with("CAPABILITIES:"))
        .expect("guidance needs an explicit capability boundary");
    for required in [
        "only tools exposed to this client",
        "base advertised tools",
        "optional workflows",
        "If `all_tools` is available",
        "discover optional tools",
        "If it is unavailable",
        "skip workflows whose tools are not exposed",
    ] {
        assert!(
            capability.contains(required),
            "capability boundary: {required}"
        );
    }
    let catalog = tool_definitions(&SessionState::default().entity_types);
    let base: BTreeSet<_> = catalog
        .iter()
        .filter(|tool| registry::tools().is_tier1(&tool.name))
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(base.contains("all_tools"));
    // The same static instructions also reach clients exposing a smaller set.
    let subset = BTreeSet::from(["search", "ingest"]);
    assert!(!subset.contains("all_tools"));
    for (section, internal) in [
        ("INTENTIONS:", "set_intention"),
        ("CONSOLIDATION:", "run_consolidation"),
        ("FORGETTING:", "restore_forgotten"),
        ("FEEDBACK:", "record_outcome"),
    ] {
        let public = short_tool_name(internal).unwrap();
        assert!(
            !base.contains(public),
            "optional catalog workflow: {public}"
        );
        assert!(!subset.contains(public));
        let paragraph = guide
            .split("\n\n")
            .find(|paragraph| paragraph.starts_with(section))
            .unwrap();
        assert!(
            paragraph.contains(&format!("if `{public}` is exposed")),
            "{section} must qualify the optional {public} workflow"
        );
    }
}

#[tokio::test]
async fn initialize_guide_preserves_memory_and_forget_safety() {
    let guide = initialize_guide().await;
    for required in [
        "Use it BEFORE grep, find, or reading files",
        "CREATE/UPDATE/SUPERSEDE/SKIP",
        "not raw file contents",
        "depends_on, contains, part_of, related_to, calls, implements, uses, references",
        "automatically queues consolidation after enough new ingest-created entities",
        "only to force a background consolidation request",
        "program_type=\"retrieval_miss\"",
        "document_chunk",
        "+1/-1",
        "next page before falling back",
    ] {
        assert!(guide.contains(required), "preserved semantics: {required}");
    }
    let forget = guide
        .split("\n\n")
        .find(|paragraph| paragraph.starts_with("FORGETTING:"))
        .unwrap();
    for required in [
        "with a query to PROPOSE candidates",
        "show them what was found (with blast radius)",
        "only call forget again with confirm=true and the user-approved selected_ids",
        "Never pass confirm=true on the user's behalf",
        "Default mode retract is reversible",
        "mode hard is permanent",
    ] {
        assert!(forget.contains(required), "forget safety: {required}");
    }
    assert!(forget.find("PROPOSE").unwrap() < forget.find("confirm=true").unwrap());
}

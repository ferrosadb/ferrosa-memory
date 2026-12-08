//! Preparation-only native context contract packet. No execution receipt yet.
//!
//! Primary RED (gated until native ingest is explicitly confirmed GREEN):
//! cargo test -p ferrosa-memory-core --features mock-storage --test conversation_context_protocol conversation_context_middle_anchor_returns_source_ordered_window -- --exact --nocapture
//!
//! Test list: source order/provenance; append boundary; hostile temporal links;
//! foreign anchors; malformed/unknown IDs; cycles; count/budget validation;
//! whole-source budget admission; chunk/segment delegation; public alias.
//!
//! The lookup envelope is proposed, not implemented in the inspected source.
//! The adapters below accept one explicitly named ordered list, one source row
//! per item, and explicit bounds/truncation. They never recursively search JSON
//! for convenient values. Envelope spelling can change without changing the
//! behavior assertions. No internal conversation helpers or ID algorithm used.
//! Unsettled wire details are isolated here: ordered-list/row spelling, bounds
//! placement, and the truncation boolean. Defaults, exact hard caps, tokenizer
//! identity, and admission of an anchor larger than the entire budget are not
//! specified by this packet. Invalid inputs use the existing INVALID_PARAMS
//! convention; missing tools and internal errors never satisfy that assertion.

use std::collections::HashSet;

use jiff::Timestamp;
use ferrosa_memory_core::context_segment::{
    ContextMessage, IngestContextSegmentsParams, SegmentationConfig, TemporalEdge,
    ingest_context_segments,
};
use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::{Storage, mock::MockStorage};
use ferrosa_memory_core::transport::INVALID_PARAMS;
use ferrosa_memory_core::types::{DocumentChunk, TenantContext};
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture {
    storage: MockStorage,
    ctx: TenantContext,
    session: SessionState,
}

fn session(id: Uuid) -> SessionState {
    SessionState {
        default_session_id: Some(id),
        embed_provider: "disabled".into(),
        ollama_base_url: String::new(),
        enrich_llm_url: String::new(),
        entity_types: vec!["turn".into(), "conversation_turn".into()],
        ..SessionState::default()
    }
}

impl Fixture {
    fn new() -> Self {
        Self {
            storage: MockStorage::new(),
            ctx: TenantContext {
                tenant_id: Uuid::new_v4(),
                session_origin: "conversation-context-protocol".into(),
            },
            session: session(Uuid::new_v4()),
        }
    }

    async fn call(&self, name: &str, args: Value) -> Value {
        call(&self.storage, &self.ctx, &self.session, name, args).await
    }

    async fn lookup(&self, id: Uuid, prev: usize, next: usize, max_tokens: u64) -> Value {
        self.call(
            "get_context",
            json!({
                "id": id, "prev": prev, "next": next, "max_tokens": max_tokens
            }),
        )
        .await
    }
}

async fn call(
    storage: &MockStorage,
    ctx: &TenantContext,
    state: &SessionState,
    name: &str,
    args: Value,
) -> Value {
    let out = dispatch(
        "tools/call",
        json!({"name": name, "arguments": args}),
        storage,
        ctx,
        state,
    )
    .await
    .unwrap_or_else(|error| panic!("{name} must succeed, including scope checks: {error:?}"));
    successful_body(&out, name)
}

fn successful_body(out: &Value, name: &str) -> Value {
    assert_ne!(out["isError"], true, "{name}: {out}");
    let body = out
        .get("structuredContent")
        .expect("native structured tool result");
    assert_eq!(body["is_error"], false, "{name}: {body}");
    assert!(body.get("error").is_none(), "{name}: {body}");
    body.clone()
}

async fn invalid(f: &Fixture, ctx: &TenantContext, state: &SessionState, name: &str, args: Value) {
    let (code, message) = dispatch(
        "tools/call",
        json!({"name": name, "arguments": args}),
        &f.storage,
        ctx,
        state,
    )
    .await
    .expect_err("invalid lookup must be a public error");
    // An unknown-tool or internal failure does not establish input/scope safety.
    assert_eq!(code, INVALID_PARAMS, "{name}: {message}");
    assert!(
        !message.trim().is_empty(),
        "public error needs an explanation"
    );
    let normalized = message
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        ![
            "unknown tool",
            "unrecognized tool",
            "unrecognised tool",
            "unsupported tool",
            "tool is unknown",
            "tool is unrecognized",
            "tool is unrecognised",
            "tool not found",
            "no such tool",
            "tool does not exist",
            "unregistered tool",
            "tool not registered",
            "unknown method",
            "unrecognized method",
            "method not found",
            "unknowntool",
            "unrecognizedtool",
            "unrecognisedtool",
        ]
        .iter()
        .any(|marker| normalized.contains(*marker)),
        "missing/unrecognized tool cannot establish negative-path correctness: {name}: {message}"
    );
}

fn turns() -> Vec<Value> {
    vec![
        json!({"id": "source/z:first?opaque", "ordinal": 0, "role": "user",
            "content": "  First source turn.\nPreserve café and whitespace.  ",
            "timestamp": "2026-11-10T12:00:00.000-08:00"}),
        json!({"id": "source/a:middle#opaque", "ordinal": 1, "role": "assistant",
            "content": "Middle owned answer.\nNo summary substitution.",
            "timestamp": "2025-01-01T00:00:00+00:00"}),
        json!({"id": "source/m:last/opaque", "ordinal": 2, "role": "system",
            "content": "Final original source — keep punctuation.\n",
            "timestamp": "2024-01-01T00:00:00Z"}),
    ]
}

async fn import(
    f: &Fixture,
    ctx: &TenantContext,
    state: &SessionState,
    conversation: &str,
    source: &[Value],
    previous: Option<Uuid>,
) -> Vec<Uuid> {
    let mut page = json!({"conversation_id": conversation, "turns": source,
        "options": {"embed_missing": false}});
    if let Some(id) = previous {
        page["previous_turn_id"] = json!(id);
    }
    // Session is supplied by native dispatch, never an invented import argument.
    let out = call(&f.storage, ctx, state, "ingest_conversation", page).await;
    assert_eq!(out["ready"], true, "native import readiness: {out}");
    let ids: Vec<Uuid> = out["turn_ids"]
        .as_array()
        .expect("native returned turn_ids")
        .iter()
        .map(|id| {
            Uuid::parse_str(id.as_str().expect("opaque native ID string"))
                .expect("native UUID handle")
        })
        .collect();
    assert_eq!(ids.len(), source.len());
    assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
    ids
}

// These are narrow wire adapters, not a lookup implementation. Only these
// top-level list names and native row wrappers are recognized; ambiguity fails.
fn items(body: &Value) -> &[Value] {
    let lists: Vec<_> = ["items", "turns", "chunks", "segments"]
        .into_iter()
        .filter_map(|key| body.get(key))
        .collect();
    assert_eq!(
        lists.len(),
        1,
        "one unambiguous ordered context list: {body}"
    );
    lists[0].as_array().expect("context list must be an array")
}

fn row(item: &Value) -> &Value {
    let rows: Vec<_> = ["turn", "entity", "chunk", "segment"]
        .into_iter()
        .filter_map(|key| item.get(key))
        .collect();
    assert!(rows.len() <= 1, "one source row per ordered item: {item}");
    rows.first().copied().unwrap_or(item)
}

fn field<'a>(item: &'a Value, names: &[&str]) -> &'a Value {
    let row = row(item);
    let mut values = Vec::new();
    for container in [
        Some(row),
        row.get("properties"),
        row.get("source"),
        row.get("provenance"),
    ]
    .into_iter()
    .flatten()
    {
        for name in names {
            if let Some(value) = container.get(*name) {
                values.push(value);
            }
        }
    }
    assert!(
        !values.is_empty(),
        "explicit {names:?} value required on source row: {item}"
    );
    let first = values[0];
    assert!(
        !first.is_null(),
        "actual {names:?} value required on source row: {item}"
    );
    assert!(
        values.iter().all(|value| *value == first),
        "conflicting explicit {names:?} values on source row: {item}"
    );
    first
}

fn item_id(item: &Value) -> Uuid {
    Uuid::parse_str(
        field(item, &["id", "entity_id", "chunk_id", "segment_id"])
            .as_str()
            .expect("native item ID"),
    )
    .expect("native UUID handle")
}

fn content(item: &Value) -> &str {
    field(item, &["content", "context_snippet", "segment_text"])
        .as_str()
        .expect("original source content")
}

fn flags(body: &Value) -> (bool, bool, bool) {
    let bounds = body.get("bounds").unwrap_or(body);
    let prev = bounds["has_more_prev"]
        .as_bool()
        .expect("explicit previous bound");
    let next = bounds["has_more_next"]
        .as_bool()
        .expect("explicit next bound");
    let truncated = body["truncated"]
        .as_bool()
        .expect("explicit truncation boolean");
    (prev, next, truncated)
}

fn assert_partial_window_disclosed(body: &Value) {
    let (_, _, truncated) = flags(body);
    // Only explicit top-level warning fields count, never unrelated nested data.
    let warned = ["warning", "warnings"]
        .into_iter()
        .filter_map(|key| body.get(key))
        .any(|warning| match warning {
            Value::String(text) => !text.trim().is_empty(),
            Value::Array(warnings) => warnings
                .iter()
                .any(|warning| warning.as_str().is_some_and(|text| !text.trim().is_empty())),
            _ => false,
        });
    assert!(
        truncated || warned,
        "malformed-neighbor/cycle window must disclose truncation or a nonempty warning: {body}"
    );
}

fn assert_turns(body: &Value, ids: &[Uuid], source: &[Value], conversation: &str) {
    let actual = items(body);
    assert_eq!(actual.len(), source.len(), "exact source window: {body}");
    assert_eq!(ids.len(), source.len());
    for ((item, id), expected) in actual.iter().zip(ids).zip(source) {
        assert_eq!(item_id(item), *id);
        assert_eq!(content(item), expected["content"].as_str().unwrap());
        assert_eq!(field(item, &["conversation_id"]), &json!(conversation));
        assert_eq!(field(item, &["source_turn_id"]), &expected["id"]);
        assert_eq!(field(item, &["role"]), &expected["role"]);
        assert_eq!(field(item, &["ordinal"]), &expected["ordinal"]);
    }
}

async fn link(f: &Fixture, src: Uuid, kind: &str, dst: Uuid) {
    let now = jiff::Timestamp::now();
    f.storage
        .temporal_edge_put(
            &f.ctx,
            &TemporalEdge {
                tenant_id: f.ctx.tenant_id,
                session_id: f.session.default_session_id.unwrap(),
                src_id: src,
                edge_type: kind.into(),
                dst_id: dst,
                relation_time: now,
                ordinal: 0,
                metadata: json!({"conversation_id": "owned"}).to_string(),
                created_at: now,
            },
        )
        .await
        .expect("public temporal fixture write");
}

#[tokio::test]
async fn conversation_context_middle_anchor_returns_source_ordered_window() {
    let f = Fixture::new();
    let source = turns();
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    let out = f.lookup(ids[1], 1, 1, 8000).await;
    assert_turns(&out, &ids, &source, "owned");
    assert_eq!(flags(&out), (false, false, false));
}

#[tokio::test]
async fn conversation_context_append_resolves_across_page_boundary() {
    let f = Fixture::new();
    let source = turns();
    let mut ids = import(&f, &f.ctx, &f.session, "owned", &source[..2], None).await;
    let appended = import(&f, &f.ctx, &f.session, "owned", &source[2..], Some(ids[1])).await;
    ids.extend(appended);
    let left = f.lookup(ids[1], 1, 1, 8000).await;
    let right = f.lookup(ids[2], 2, 0, 8000).await;
    for out in [&left, &right] {
        assert_turns(out, &ids, &source, "owned");
        assert_eq!(flags(out), (false, false, false));
    }
}

#[tokio::test]
async fn conversation_context_hostile_neighbors_cannot_cross_conversation_session_or_tenant() {
    for scope in ["conversation", "session", "tenant"] {
        let f = Fixture::new();
        let source = turns();
        let own = import(&f, &f.ctx, &f.session, "owned", &source[..1], None).await;
        let other_ctx = TenantContext {
            tenant_id: if scope == "tenant" {
                Uuid::new_v4()
            } else {
                f.ctx.tenant_id
            },
            session_origin: "foreign-fixture".into(),
        };
        let other_session = session(if scope == "session" {
            Uuid::new_v4()
        } else {
            f.session.default_session_id.unwrap()
        });
        let conversation = if scope == "conversation" {
            "foreign"
        } else {
            "owned"
        };
        let mut foreign_source = turns();
        foreign_source[1]["content"] = json!(format!("SECRET FROM OTHER {scope}"));
        let foreign = import(
            &f,
            &other_ctx,
            &other_session,
            conversation,
            &foreign_source[..2],
            None,
        )
        .await;
        // Endpoints in the local edge partition deliberately name foreign rows.
        // The next target even has the plausible next source ordinal (1).
        link(&f, own[0], "next_turn", foreign[1]).await;
        link(&f, own[0], "previous_turn", foreign[1]).await;
        for tool in ["get_context", "context"] {
            let response = dispatch(
                "tools/call",
                json!({"name": tool, "arguments": {
                    "id": own[0], "prev": 2, "next": 2, "max_tokens": 8000
                }}),
                &f.storage,
                &f.ctx,
                &f.session,
            )
            .await
            .expect("hostile neighbors must leave a successful scoped local window");
            // Check the entire public envelope, including textual output and hints.
            let public_response = response.to_string();
            assert!(
                !public_response.contains("SECRET FROM OTHER"),
                "{scope}: {response}"
            );
            let public_response_lower = public_response.to_lowercase();
            for id in &foreign {
                assert!(
                    !public_response_lower.contains(&id.to_string()),
                    "foreign UUID must not escape in content, warnings or actionable hints: {scope}: {response}"
                );
            }
            let out = successful_body(&response, tool);
            assert_turns(&out, &own, &source[..1], "owned");
            assert_partial_window_disclosed(&out);
        }
    }
}

#[tokio::test]
async fn conversation_context_foreign_anchors_are_explicit_public_errors() {
    let f = Fixture::new();
    let source = turns();
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    let other_ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "foreign-reader".into(),
    };
    let other_session = session(Uuid::new_v4());
    for tool in ["get_context", "context"] {
        for (ctx, state) in [(&other_ctx, &f.session), (&f.ctx, &other_session)] {
            invalid(
                &f,
                ctx,
                state,
                tool,
                json!({
                    "id": ids[1], "prev": 1, "next": 1, "max_tokens": 8000
                }),
            )
            .await;
        }
    }
}

#[tokio::test]
async fn conversation_context_malformed_and_unknown_ids_are_explicit_public_errors() {
    let f = Fixture::new();
    for tool in ["get_context", "context"] {
        for id in [
            json!("not-a-native-id"),
            json!(Uuid::new_v4()),
            Value::Null,
            json!(42),
        ] {
            invalid(
                &f,
                &f.ctx,
                &f.session,
                tool,
                json!({
                    "id": id, "prev": 1, "next": 1, "max_tokens": 8000
                }),
            )
            .await;
        }
        invalid(&f, &f.ctx, &f.session, tool, json!({"prev": 0, "next": 0})).await;
    }
}

#[tokio::test]
async fn conversation_context_cycles_return_unique_bounded_source_items() {
    let f = Fixture::new();
    let source = turns();
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    link(&f, ids[2], "next_turn", ids[0]).await;
    link(&f, ids[0], "previous_turn", ids[2]).await;
    let out = f.lookup(ids[1], 8, 8, 8000).await;
    assert_turns(&out, &ids, &source, "owned");
    assert_eq!(
        items(&out)
            .iter()
            .map(item_id)
            .collect::<HashSet<_>>()
            .len(),
        3
    );
    assert_partial_window_disclosed(&out);

    let single = Fixture::new();
    let id = import(
        &single,
        &single.ctx,
        &single.session,
        "owned",
        &source[..1],
        None,
    )
    .await[0];
    link(&single, id, "previous_turn", id).await;
    link(&single, id, "next_turn", id).await;
    let out = single.lookup(id, 8, 8, 8000).await;
    assert_turns(&out, &[id], &source[..1], "owned");
    assert_partial_window_disclosed(&out);
}

#[tokio::test]
async fn conversation_context_counts_bound_each_side_and_report_remaining_context() {
    let f = Fixture::new();
    let source = turns();
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    for (prev, next, start, end, more_prev, more_next) in [
        (0, 0, 1, 2, true, true),
        (1, 0, 0, 2, false, true),
        (0, 1, 1, 3, true, false),
        (8, 8, 0, 3, false, false),
    ] {
        let out = f.lookup(ids[1], prev, next, 8000).await;
        assert_turns(&out, &ids[start..end], &source[start..end], "owned");
        let (actual_prev, actual_next, truncated) = flags(&out);
        assert_eq!((actual_prev, actual_next), (more_prev, more_next));
        if !more_prev && !more_next {
            assert!(!truncated, "complete source window is not truncated: {out}");
        }
    }
}

#[tokio::test]
async fn conversation_context_token_budget_omits_whole_neighbors_and_reports_truncation() {
    let f = Fixture::new();
    let mut source = turns();
    source[0]["content"] = json!(format!("  {}\n", "previous café ".repeat(256)));
    source[1]["content"] = json!("anchor");
    source[2]["content"] = json!(format!("{}\n  ", "next original ".repeat(256)));
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    let complete = f.lookup(ids[1], 1, 1, 8000).await;
    assert_turns(&complete, &ids, &source, "owned");
    assert_eq!(flags(&complete), (false, false, false));
    let bounded = f.lookup(ids[1], 1, 1, 8).await;
    assert_turns(&bounded, &ids[1..2], &source[1..2], "owned");
    assert_eq!(flags(&bounded), (true, true, true));
    let tokens = field(&bounded, &["token_count", "total_tokens"])
        .as_u64()
        .expect("nonnegative public token estimate");
    assert!(
        tokens > 0 && tokens <= 8,
        "budget must be honored: {bounded}"
    );
}

#[tokio::test]
async fn conversation_context_rejects_invalid_counts_and_token_budgets() {
    let f = Fixture::new();
    let ids = import(&f, &f.ctx, &f.session, "owned", &turns(), None).await;
    for tool in ["get_context", "context"] {
        for (key, bad) in [
            ("prev", json!(-1)),
            ("next", json!(-1)),
            ("prev", json!(1.5)),
            ("next", json!("2")),
            ("prev", Value::Null),
            ("next", json!(true)),
            ("prev", json!(u64::MAX)),
            ("next", json!(u64::MAX)),
            ("max_tokens", json!(0)),
            ("max_tokens", json!(-1)),
            ("max_tokens", json!(1.5)),
            ("max_tokens", json!("8")),
            ("max_tokens", Value::Null),
            ("max_tokens", json!(u64::MAX)),
        ] {
            let mut args = json!({"id": ids[1], "prev": 1, "next": 1, "max_tokens": 8000});
            args[key] = bad;
            invalid(&f, &f.ctx, &f.session, tool, args).await;
        }
    }
}

#[tokio::test]
async fn conversation_context_document_chunks_preserve_legacy_content_and_provenance() {
    let f = Fixture::new();
    let document_id = Uuid::new_v4();
    let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
    let text = [
        "  Before document.\n",
        "Middle document café.",
        "After document.  ",
    ];
    let now = jiff::Timestamp::now();
    for (i, id) in ids.iter().enumerate() {
        f.storage
            .document_chunk_put(
                &f.ctx,
                &DocumentChunk {
                    tenant_id: f.ctx.tenant_id,
                    session_id: f.session.default_session_id.unwrap(),
                    document_id,
                    chunk_id: *id,
                    ordinal: i as i32,
                    source_doc_id: "opaque:document/source".into(),
                    title: "Source title".into(),
                    section_path: "Root/Original".into(),
                    semantic_kind: "paragraph".into(),
                    content: text[i].into(),
                    bm25_text: text[i].into(),
                    chunk_embedding: None,
                    token_count: 8,
                    content_hash: format!("fixture:document:{i}"),
                    prev_chunk_id: i.checked_sub(1).map(|n| ids[n]),
                    next_chunk_id: ids.get(i + 1).copied(),
                    overlap_from_prev: false,
                    overlap_to_next: false,
                    metadata: json!({}),
                    created_at: now,
                    updated_at: now,
                },
            )
            .await
            .expect("public chunk fixture write");
    }
    let legacy = f
        .call(
            "chunk_ctx",
            json!({
                "chunk_id": ids[1], "prev": 1, "next": 1, "max_tokens": 8000
            }),
        )
        .await;
    let out = f.lookup(ids[1], 1, 1, 8000).await;
    assert_eq!(items(&legacy).len(), 3);
    assert_eq!(items(&out).len(), 3);
    for (i, (actual, old)) in items(&out).iter().zip(items(&legacy)).enumerate() {
        assert_eq!(item_id(actual), ids[i]);
        assert_eq!(content(actual), text[i]);
        assert_eq!(content(actual), content(old));
        for key in ["document_id", "source_doc_id", "ordinal", "section_path"] {
            assert_eq!(field(actual, &[key]), field(old, &[key]));
        }
    }
    assert_eq!(flags(&out), (false, false, false));
    let alias = f
        .call(
            "context",
            json!({
                "id": ids[1], "prev": 1, "next": 1, "max_tokens": 8000
            }),
        )
        .await;
    assert_eq!(items(&alias), items(&out));
    assert_eq!(flags(&alias), flags(&out));
}

#[tokio::test]
async fn conversation_context_segments_preserve_legacy_source_text_and_provenance() {
    let f = Fixture::new();
    let messages: Vec<_> = ["before context", "middle context", "after context"]
        .into_iter()
        .enumerate()
        .map(|(i, content)| ContextMessage {
            role: if i == 1 { "assistant" } else { "user" }.into(),
            content: content.into(),
            turn_index: i as i32,
            created_at: None,
            metadata: Value::Null,
        })
        .collect();
    let imported = ingest_context_segments(
        &f.storage,
        &f.ctx,
        IngestContextSegmentsParams {
            session_id: f.session.default_session_id.unwrap(),
            conversation_id: "opaque:segment/conversation".into(),
            messages,
            segmentation: SegmentationConfig {
                target_tokens: 2,
                max_tokens: 6,
                ..SegmentationConfig::default()
            },
            embed_missing: false,
        },
        None,
    )
    .await
    .expect("public segment fixture ingest");
    assert_eq!(imported.segments.len(), 3);
    let id = imported.segments[1].segment_id;
    let legacy = f
        .call(
            "ctx_window",
            json!({
                "segment_id": id, "prev": 1, "next": 1, "max_tokens": 8000
            }),
        )
        .await;
    let out = f.lookup(id, 1, 1, 8000).await;
    assert_eq!(items(&legacy).len(), 3);
    assert_eq!(items(&out).len(), 3);
    for (i, (actual, old)) in items(&out).iter().zip(items(&legacy)).enumerate() {
        assert_eq!(item_id(actual), imported.segments[i].segment_id);
        assert_eq!(content(actual), content(old));
        assert!(!content(actual).is_empty());
        for key in [
            "conversation_id",
            "source_session",
            "segment_index",
            "start_turn",
            "end_turn",
        ] {
            assert_eq!(field(actual, &[key]), field(old, &[key]));
        }
    }
    assert_eq!(flags(&out), (false, false, false));
    let alias = f
        .call(
            "context",
            json!({
                "id": id, "prev": 1, "next": 1, "max_tokens": 8000
            }),
        )
        .await;
    assert_eq!(items(&alias), items(&out));
    assert_eq!(flags(&alias), flags(&out));
}

#[tokio::test]
async fn conversation_context_alias_matches_canonical_scoped_window() {
    let f = Fixture::new();
    let source = turns();
    let ids = import(&f, &f.ctx, &f.session, "owned", &source, None).await;
    for (prev, next) in [(1, 1), (0, 0)] {
        let args = json!({"id": ids[1], "prev": prev, "next": next, "max_tokens": 8000});
        let canonical = f.call("get_context", args.clone()).await;
        let alias = f.call("context", args).await;
        let (start, end) = if prev == 0 { (1, 2) } else { (0, 3) };
        for out in [&canonical, &alias] {
            assert_turns(out, &ids[start..end], &source[start..end], "owned");
        }
        assert_eq!(items(&canonical), items(&alias));
        assert_eq!(flags(&canonical), flags(&alias));
    }
}

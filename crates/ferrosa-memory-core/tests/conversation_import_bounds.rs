//! Repeated source IDs must not amplify a bounded page into oversized metadata.
use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::transport::INVALID_PARAMS;
use ferrosa_memory_core::types::TenantContext;
use serde_json::{Value, json};
use uuid::Uuid;

async fn import(conversation: String, source_id: String, accepted: bool) {
    let storage = MockStorage::new();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "conversation-identifier-bound".into(),
    };
    let session = SessionState {
        default_session_id: Some(Uuid::new_v4()),
        embed_provider: "disabled".into(),
        entity_types: vec!["conversation_turn".into()],
        ..SessionState::default()
    };
    let result = dispatch(
        "tools/call",
        json!({"name":"ingest_conversation", "arguments":{
            "conversation_id": conversation,
            "turns":[{"id":source_id,"ordinal":0,"role":"user","content":"Original source."}],
            "options":{"embed_missing":false}
        }}),
        &storage,
        &ctx,
        &session,
    )
    .await;
    if accepted {
        let reply = result.expect("512 UTF-8 bytes remain a valid opaque identifier");
        assert_eq!(reply["structuredContent"]["ready"], Value::Bool(true));
        assert!(!storage.entities.lock().await.is_empty());
    } else {
        let (code, _) = result.expect_err("oversized identifiers must fail before writes");
        assert_eq!(code, INVALID_PARAMS);
        assert!(storage.entities.lock().await.is_empty());
        assert!(storage.temporal_edges.lock().await.is_empty());
    }
}

#[tokio::test]
async fn conversation_identifiers_accept_exact_ascii_byte_limit() {
    import("c".repeat(512), "t".repeat(512), true).await;
}

#[tokio::test]
async fn conversation_identifiers_accept_exact_multibyte_limit() {
    import("é".repeat(256), "界".repeat(170) + "ab", true).await;
}

#[tokio::test]
async fn conversation_identifiers_reject_oversized_conversation_before_writes() {
    import("c".repeat(513), "turn".into(), false).await;
}

#[tokio::test]
async fn conversation_identifiers_reject_oversized_turn_before_writes() {
    import("conversation".into(), "t".repeat(513), false).await;
}

#[tokio::test]
async fn conversation_identifiers_measure_utf8_bytes_before_writes() {
    import("é".repeat(256) + "a", "turn".into(), false).await;
    import("conversation".into(), "界".repeat(171), false).await;
}

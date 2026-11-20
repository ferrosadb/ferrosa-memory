//! Resource regression through native dispatch, not a model of the context walk.
//! Keep exactly one test in this binary: the allocator measures process-wide
//! requested live bytes, including transient source rows omitted from the result.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use ferrosa_memory_core::dispatch::{SessionState, dispatch};
use ferrosa_memory_core::storage::mock::MockStorage;
use ferrosa_memory_core::types::TenantContext;
use serde_json::{Value, json};
use uuid::Uuid;

struct TrackingSystem;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn allocated(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::SeqCst) + bytes;
    PEAK.fetch_max(live, Ordering::SeqCst);
}

// SAFETY: every operation delegates to System with the caller's unchanged
// pointer/layout contract. The hooks only update atomics and never allocate.
// Tracking is always on, including setup, so freeing a pre-baseline buffer
// subtracts bytes that were previously counted rather than underflowing LIVE.
unsafe impl GlobalAlloc for TrackingSystem {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: GlobalAlloc's caller supplies a valid allocation layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: same layout contract as System's zeroed allocation.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            allocated(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
        // SAFETY: caller supplies a live System allocation and its layout.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: caller supplies the original allocation/layout and valid size.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                allocated(new_size - layout.size());
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::SeqCst);
            }
        }
        // On failure the old allocation remains live and its count is unchanged.
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: TrackingSystem = TrackingSystem;

fn body(response: &Value) -> &Value {
    assert_ne!(response["isError"], true, "native tool failed: {response}");
    let body = response
        .get("structuredContent")
        .expect("native structured tool result");
    assert_eq!(body["is_error"], false, "native tool failed: {body}");
    assert!(body.get("error").is_none(), "native tool failed: {body}");
    body
}

#[tokio::test(flavor = "current_thread")]
async fn tiny_context_budget_bounds_native_lookup_peak_allocation() {
    const ANCHOR_TEXT: &str = "  anchor\n";
    const NEIGHBORS: usize = 20;
    const SOURCE_BYTES: usize = 32 * 1024;
    // Allows a full omitted candidate for source/scope validation, dispatch
    // envelopes and fixed metadata, but not twenty retained 32 KiB source rows.
    const MAX_EXTRA_LIVE_BYTES: usize = 192 * 1024;

    let storage = MockStorage::new();
    let ctx = TenantContext {
        tenant_id: Uuid::new_v4(),
        session_origin: "conversation-context-allocation".into(),
    };
    let session = SessionState {
        default_session_id: Some(Uuid::new_v4()),
        embed_provider: "disabled".into(),
        ollama_base_url: String::new(),
        enrich_llm_url: String::new(),
        entity_types: vec!["turn".into(), "conversation_turn".into()],
        ..SessionState::default()
    };

    let anchor_id = {
        let mut turns = vec![json!({
            "id": "source:anchor", "ordinal": 0, "role": "user",
            "content": ANCHOR_TEXT
        })];
        for ordinal in 1..=NEIGHBORS {
            let mut content = format!("  Original source turn {ordinal}: ");
            content.push_str(&"x".repeat(SOURCE_BYTES - content.len() - 1));
            content.push('\n');
            assert_eq!(content.len(), SOURCE_BYTES);
            turns.push(json!({
                "id": format!("source:turn:{ordinal}"), "ordinal": ordinal,
                "role": "assistant", "content": content
            }));
        }
        let page = json!({
            "conversation_id": "allocation-source", "turns": turns,
            "options": {"embed_missing": false}
        });
        assert!(serde_json::to_vec(&page).unwrap().len() < 1024 * 1024);
        let response = dispatch(
            "tools/call",
            json!({"name": "ingest_conversation", "arguments": page}),
            &storage,
            &ctx,
            &session,
        )
        .await
        .expect("native conversation import succeeds without embeddings");
        let imported = body(&response);
        assert_eq!(imported["ready"], true);
        let ids = imported["turn_ids"].as_array().expect("native turn IDs");
        assert_eq!(ids.len(), NEIGHBORS + 1);
        Uuid::parse_str(ids[0].as_str().expect("native anchor ID")).unwrap()
    }; // Drop import request, source buffers and receipt before measurement.

    let request = json!({"name": "get_context", "arguments": {
        "id": anchor_id, "prev": 0, "next": NEIGHBORS, "max_tokens": 8
    }});
    // No other tests or Tokio worker threads run in this binary. Hooks use no
    // TLS, locks, formatting or heap memory. This is requested-live high-water,
    // not RSS, cumulative allocation traffic, or serialized output length.
    let baseline = LIVE.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    let result = dispatch("tools/call", request, &storage, &ctx, &session).await;
    let peak = PEAK.load(Ordering::SeqCst);
    let extra_live_bytes = peak - baseline;

    eprintln!(
        "native get_context requested-live bytes: baseline={baseline}, peak={peak}, \
         above_baseline={extra_live_bytes}, required_bound=<{MAX_EXTRA_LIVE_BYTES}"
    );
    let response = result.expect("native bounded context lookup succeeds");
    let context = body(&response);
    let items = context["items"].as_array().expect("ordered native items");
    assert_eq!(items.len(), 1, "only the whole original anchor fits");
    assert_eq!(items[0]["id"], json!(anchor_id));
    assert_eq!(items[0]["content"], ANCHOR_TEXT);
    assert_eq!(items[0]["conversation_id"], "allocation-source");
    assert_eq!(items[0]["source_turn_id"], "source:anchor");
    assert_eq!(items[0]["ordinal"], 0);
    assert_eq!(items[0]["role"], "user");
    assert_eq!(context["has_more_prev"], false);
    assert_eq!(context["has_more_next"], true);
    assert_eq!(context["truncated"], true);
    assert_eq!(context["token_count"], ANCHOR_TEXT.len().div_ceil(4));
    assert!(
        extra_live_bytes < MAX_EXTRA_LIVE_BYTES,
        "native lookup must stop at the first valid whole neighbor that cannot \
         fit: peak {peak} - baseline {baseline} = {extra_live_bytes} bytes, \
         required <{MAX_EXTRA_LIVE_BYTES}; farther source rows must not be materialized"
    );
}

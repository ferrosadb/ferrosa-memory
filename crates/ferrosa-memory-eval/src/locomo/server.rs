//! The MCP calls the harness makes: ingest a conversation and search.
//! Correctness: distinguish requested reranking from observed application without changing recall.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::dataset::History;
use crate::mcp_client::{HttpMcpClient, ToolCallResult};

pub const DOCUMENT_TYPE: &str = "benchmark_document";
const INGEST_BATCH: usize = 50;

/// Deterministic per-run namespace for one conversation.
pub fn conversation_namespace(tenant_id: Uuid, run_label: &str, conversation: &str) -> Uuid {
    Uuid::new_v5(
        &tenant_id,
        format!("locomo:{run_label}:{conversation}").as_bytes(),
    )
}

pub fn message_entity_id(namespace: Uuid, message_id: &str) -> Uuid {
    Uuid::new_v5(&namespace, message_id.as_bytes())
}

/// Entity id -> dialog id, for hit shapes that only carry the entity id.
pub fn entity_to_message(namespace: Uuid, history: &History) -> HashMap<String, String> {
    history
        .messages
        .iter()
        .map(|m| {
            (
                message_entity_id(namespace, &m.id).to_string(),
                m.id.clone(),
            )
        })
        .collect()
}

/// Parse a tool result. A tool-level error is an error here, never a value.
pub fn tool_json(result: ToolCallResult) -> Result<Value> {
    let response = result.response;
    let value = if let Some(structured) = response.get("structuredContent") {
        structured.clone()
    } else {
        let text = response
            .get("content")
            .and_then(|content| content.get(0))
            .and_then(|item| item.get("text"))
            .and_then(Value::as_str)
            .context("tool response has neither structuredContent nor text content")?;
        serde_json::from_str(text).with_context(|| format!("tool content is not JSON: {text}"))?
    };
    if response.get("isError").and_then(Value::as_bool) == Some(true)
        || value.get("is_error").and_then(Value::as_bool) == Some(true)
    {
        bail!("tool returned an error: {value}");
    }
    Ok(value)
}

pub async fn call(client: &mut HttpMcpClient, tool: &str, args: Value) -> Result<Value> {
    let result = client
        .call_tool(tool, args)
        .await
        .with_context(|| format!("MCP {tool}"))?;
    tool_json(result).with_context(|| format!("MCP {tool}"))
}

pub async fn activate(client: &mut HttpMcpClient, namespace: Uuid) -> Result<()> {
    let value = call(
        client,
        "config",
        json!({"session_start": true, "session_id": namespace}),
    )
    .await?;
    ensure!(
        value.get("session_configured").and_then(Value::as_bool) != Some(false),
        "server refused session namespace {namespace}: {value}"
    );
    Ok(())
}

fn message_entity(history: &History, namespace: Uuid, index: usize) -> Result<Value> {
    let message = &history.messages[index];
    let context = json!({
        "id": message.id,
        "role": message.role,
        "content": message.content,
        "timestamp": message.timestamp,
        "speaker": history.speakers.get(&message.id),
        "session_id": history.session_for(index).map(|span| span.id.as_str()),
    });
    Ok(json!({
        "id": message_entity_id(namespace, &message.id),
        "name": format!("{namespace}::{}", message.id),
        "entity_type": DOCUMENT_TYPE,
        "context": serde_json::to_string(&context)?,
        "confidence": 1.0,
        "attrs": {"history_id": history.id, "message_id": message.id, "track": "raw-history"}
    }))
}

/// Ids of every item an `ingest_many` reply says it did not store, embed or
/// index. Servers before the partial-ingest fix answer `is_error: false` even
/// when items fail, so the lists are read whatever the flag says.
pub fn ingest_failures(reply: &Value) -> Result<Vec<String>> {
    // Chunk vectors that failed are only counted, with no id to resend, so a
    // batch that lost any is an error rather than a corpus with silent holes.
    let lost = reply
        .pointer("/document_index/chunk_embeddings_failed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    ensure!(lost == 0, "{lost} chunk embedding(s) failed: {reply}");
    let mut ids = std::collections::BTreeSet::new();
    for section in ["entities", "document_index", "embeddings"] {
        let Some(failed) = reply.get(section).and_then(|s| s.get("failed")) else {
            continue;
        };
        let failed = failed
            .as_array()
            .with_context(|| format!("{section}.failed is not an array: {failed}"))?;
        for item in failed {
            let id = item
                .as_str()
                .or_else(|| item.get("id").and_then(Value::as_str))
                .with_context(|| format!("{section}.failed entry names no id: {item}"))?;
            ids.insert(id.to_string());
        }
    }
    Ok(ids.into_iter().collect())
}

/// An `ingest_many` reply as a report. A server with the partial-ingest fix
/// answers isError with the whole report under `partial_failure`; that is a
/// report to retry from. Any other tool error, or a partial failure that
/// names no id to resend, is an error.
pub fn ingest_reply(result: ToolCallResult) -> Result<Value> {
    let structured = result.response.get("structuredContent").cloned();
    let Some(report) = structured.filter(|value| value.get("partial_failure").is_some()) else {
        return tool_json(result);
    };
    ensure!(
        !ingest_failures(&report)?.is_empty(),
        "partial ingest names no item to resend: {report}"
    );
    Ok(report)
}

/// Attempts per ingest batch: the first send plus retries of what failed.
const INGEST_ATTEMPTS: usize = 4;

async fn ingest_batch(
    client: &mut HttpMcpClient,
    tenant_id: Uuid,
    namespace: Uuid,
    batch: &[Value],
    label: &str,
) -> Result<()> {
    let mut pending: Vec<Value> = batch.to_vec();
    let mut on_conflict = "error";
    for attempt in 1..=INGEST_ATTEMPTS {
        activate(client, namespace).await?;
        let args = json!({
            "tenant_id": tenant_id,
            "session_id": namespace,
            "entities": pending,
            "edges": [],
            "options": {"embed_missing": true, "on_conflict": on_conflict, "strict_edges": true, "dry_run": false}
        });
        let result = client
            .call_tool("ingest_many", args)
            .await
            .with_context(|| format!("MCP ingest_many: {label} attempt {attempt}"))?;
        let reply = ingest_reply(result).with_context(|| format!("{label} attempt {attempt}"))?;
        let failed = ingest_failures(&reply)?;
        if failed.is_empty() {
            return Ok(());
        }
        eprintln!(
            "{label} attempt {attempt}/{INGEST_ATTEMPTS}: {} item(s) not stored; first reason: {}",
            failed.len(),
            first_failure_reason(&reply)
        );
        pending.retain(|entity| {
            entity
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| failed.iter().any(|failed| failed == id))
        });
        ensure!(
            pending.len() == failed.len(),
            "{label}: the server reported failures for ids this batch never sent: {failed:?}"
        );
        // A retry may meet a half-written row; update makes it whole.
        on_conflict = "update";
        tokio::time::sleep(Duration::from_secs(2 * attempt as u64)).await;
    }
    bail!(
        "{label}: {} item(s) still not stored after {INGEST_ATTEMPTS} attempts",
        pending.len()
    )
}

fn first_failure_reason(reply: &Value) -> String {
    ["entities", "document_index", "embeddings"]
        .iter()
        .filter_map(|section| reply.pointer(&format!("/{section}/failed/0/reason")))
        .filter_map(Value::as_str)
        .next()
        .unwrap_or("(none given)")
        .chars()
        .take(300)
        .collect()
}

/// Ingest every turn of `history` into `namespace`, retrying the items the
/// server reports as failed, then confirm it holds exactly that many source
/// documents there.
pub async fn ingest_history(
    client: &mut HttpMcpClient,
    tenant_id: Uuid,
    history: &History,
    namespace: Uuid,
) -> Result<()> {
    let entities = (0..history.messages.len())
        .map(|index| message_entity(history, namespace, index))
        .collect::<Result<Vec<_>>>()?;
    for (batch_index, batch) in entities.chunks(INGEST_BATCH).enumerate() {
        let label = format!("{} ingest batch {batch_index}", history.id);
        ingest_batch(client, tenant_id, namespace, batch, &label).await?;
    }
    let stored = count_documents(client, namespace).await?;
    ensure!(
        stored == history.messages.len(),
        "{}: ingested {} turns but the server holds {stored} in {namespace}",
        history.id,
        history.messages.len()
    );
    Ok(())
}

pub async fn count_documents(client: &mut HttpMcpClient, namespace: Uuid) -> Result<usize> {
    activate(client, namespace).await?;
    let value = call(
        client,
        "count_entities_by_type",
        json!({"session_id": namespace, "scope": "session"}),
    )
    .await?;
    let counts = value
        .get("by_entity_type")
        .and_then(Value::as_object)
        .with_context(|| format!("count_entities_by_type returned no by_entity_type: {value}"))?;
    // Absent means zero documents of that type, which the caller checks.
    Ok(counts
        .get(DOCUMENT_TYPE)
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize)
}

/// Search arguments shared by every question of a run.
#[derive(Debug, Clone)]
pub struct SearchConfig {
    pub k: usize,
    pub datalog_frontier: bool,
    /// Live judge reranking. Off by default: the retrieval track measures
    /// fusion alone.
    pub rerank: bool,
}

impl SearchConfig {
    /// The argument template, recorded verbatim in the manifest. The query is
    /// the question as written: no harness-side expansion or synonym lists.
    pub fn args(&self) -> Value {
        json!({
            "scope": "session",
            "limit": self.k,
            "fusion_profile": "all",
            "rerank": self.rerank,
            "datalog_frontier": self.datalog_frontier,
        })
    }
}

pub async fn search(
    client: &mut HttpMcpClient,
    namespace: Uuid,
    question: &str,
    config: &SearchConfig,
) -> Result<(Vec<Value>, f64)> {
    let (hits, elapsed, _) = search_with_report(client, namespace, question, config).await?;
    Ok((hits, elapsed))
}

/// Keep the server's actual decision separate from the requested flag.
pub async fn search_with_report(
    client: &mut HttpMcpClient,
    namespace: Uuid,
    question: &str,
    config: &SearchConfig,
) -> Result<(Vec<Value>, f64, super::scoring::SearchActivity)> {
    activate(client, namespace).await?;
    let mut args = config.args();
    args["session_id"] = json!(namespace);
    args["query"] = json!(question);
    let started = Instant::now();
    let value = call(client, "hybrid_search", args).await?;
    let elapsed = started.elapsed().as_secs_f64();
    let results = value
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .with_context(|| format!("hybrid_search reply has no results array: {value}"))?;
    Ok((
        results,
        elapsed,
        super::scoring::SearchActivity::from_reply(&value),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_differ_per_run_label_and_conversation() {
        let tenant = Uuid::from_u128(7);
        let a = conversation_namespace(tenant, "r1", "conv-26");
        assert_ne!(a, conversation_namespace(tenant, "r2", "conv-26"));
        assert_ne!(a, conversation_namespace(tenant, "r1", "conv-30"));
        assert_eq!(a, conversation_namespace(tenant, "r1", "conv-26"));
    }

    #[test]
    fn search_args_carry_no_query_expansion() {
        let args = SearchConfig {
            k: 20,
            datalog_frontier: false,
            rerank: false,
        }
        .args();
        assert!(args.get("query_variants").is_none());
        assert_eq!(args["limit"], 20);
        assert_eq!(args["rerank"], false);
    }

    #[test]
    fn search_args_carry_the_rerank_choice_verbatim() {
        let args = SearchConfig {
            k: 20,
            datalog_frontier: false,
            rerank: true,
        }
        .args();
        assert_eq!(args["rerank"], true);
    }

    #[test]
    fn every_per_item_failure_in_an_ingest_reply_is_collected() {
        // Shape of a real reply: is_error false, and ten
        // entities plus one document chunk failed on a commit-log stall.
        let reply = json!({
            "is_error": false,
            "entities": {"inserted": 40, "failed": [
                {"id": "e1", "reason": "commit log not durable"},
                {"id": "e2", "reason": "commit log not durable"}
            ]},
            "document_index": {"failed": [{"id": "e3", "reason": "item_locator write"}]},
            "embeddings": {"failed": [{"id": "e2", "reason": "timeout"}, "e4"]}
        });
        assert_eq!(ingest_failures(&reply).unwrap(), ["e1", "e2", "e3", "e4"]);
        assert!(
            ingest_failures(&json!({"entities": {"failed": []}}))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_failure_without_an_id_is_an_error_not_a_skip() {
        let reply = json!({"entities": {"failed": [{"reason": "no id"}]}});
        assert!(ingest_failures(&reply).is_err());
    }

    #[test]
    fn lost_chunk_vectors_are_an_error_even_when_no_id_is_listed() {
        let reply = json!({"document_index": {"chunk_embeddings_failed": 2, "failed": []}});
        assert!(ingest_failures(&reply).is_err());
    }

    fn tool_result(response: Value) -> ToolCallResult {
        ToolCallResult {
            response,
            latency: Duration::ZERO,
            request_id: 1,
        }
    }

    #[test]
    fn a_partial_ingest_error_yields_the_report_so_failed_ids_can_be_resent() {
        // The fixed server answers isError with the whole report.
        let partial = tool_result(json!({
            "isError": true,
            "content": [{"type": "text", "text": "{}"}],
            "structuredContent": {
                "is_error": true,
                "entities": {"inserted": 1, "failed": [{"id": "t-2", "reason": "stall"}]},
                "partial_failure": {"failed_items": 1}
            }
        }));
        let report = ingest_reply(partial).unwrap();
        assert_eq!(ingest_failures(&report).unwrap(), vec!["t-2".to_string()]);
    }

    #[test]
    fn an_ingest_error_without_a_report_still_fails() {
        let error = tool_result(json!({
            "isError": true,
            "content": [{"type": "text", "text": "unknown tenant"}]
        }));
        assert!(ingest_reply(error).is_err());
        // A partial failure that names no id cannot be resent: fail.
        let unnamed = tool_result(json!({
            "isError": true,
            "structuredContent": {
                "is_error": true,
                "document_index": {"chunk_embeddings_failed": 2, "failed": []},
                "partial_failure": {"failed_items": 2}
            }
        }));
        assert!(ingest_reply(unnamed).is_err());
    }

    #[test]
    fn a_tool_error_is_an_error() {
        let result = ToolCallResult {
            response: json!({"isError": true, "content": [{"type": "text", "text": "{\"error\":\"x\"}"}]}),
            latency: Duration::ZERO,
            request_id: 1,
        };
        assert!(tool_json(result).is_err());
    }
}

//! Module: Brokered capabilities in this endpoint's `tools/list` and
//! `tools/call` (ferrosa-suite `specs/harness-plugins/broker/design.md` B8).
//! Correctness: Correct when a brokered tool is listed once, after memory's
//! own, on the last page only; when a name memory owns can never reach a
//! provider; and when a refused or failed brokered call says which.
//! Last revised: 2026-11-19
//! Last changed: Created.
//!
//! The decisions themselves are `ferrosa_memory_broker`'s. This module only
//! derives the caller (the stdio process owner, qualified by the harness id),
//! keeps memory's names out of the broker's reach, and renders the answer.

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use arc_swap::ArcSwap;
use ferrosa_memory_broker::{Broker, BrokerConfig, BrokerError, BrokeredTool, Caller};
use serde_json::{Value, json};

/// Turns the broker off for this process. Set on the mux's local child, so a
/// brokered tool is listed by the outer process only.
pub(crate) const DISABLE_ENV: &str = "FERROSA_MEMORY_DISABLE_BROKER";

/// Names the mux answers itself; a provider may not take them either.
const MUX_OWN_TOOLS: &[&str] = &["memory", "hybrid_search"];

/// The broker for this endpoint, and who it serves.
pub(crate) struct Brokered {
    broker: Arc<Broker>,
    caller: Caller,
    /// Collisions already logged, so each is said once per process.
    collisions: ArcSwap<HashSet<String>>,
}

impl Brokered {
    /// The broker for a stdio endpoint under `prefix`, unless turned off.
    pub(crate) fn for_stdio(
        prefix: &Path,
        disabled: bool,
        harness_id: Option<String>,
    ) -> Option<Self> {
        if disabled {
            tracing::info!("{DISABLE_ENV}=1: serving no brokered capabilities");
            return None;
        }
        Some(Self::over(
            Broker::new(BrokerConfig::for_prefix(prefix)),
            harness_id,
        ))
    }

    /// The endpoint layer over an already-configured broker.
    pub(crate) fn over(broker: Arc<Broker>, harness_id: Option<String>) -> Self {
        Self {
            broker,
            caller: Caller::Local { harness_id },
            collisions: ArcSwap::from_pointee(HashSet::new()),
        }
    }

    /// Serve one request: brokered calls here, everything else through
    /// `inner`, and brokered tools merged onto `inner`'s last `tools/list` page.
    pub(crate) async fn handle<F, Fut>(
        &self,
        method: &str,
        params: Value,
        inner: F,
    ) -> Result<Value, (i32, String)>
    where
        F: FnOnce(String, Value) -> Fut,
        Fut: Future<Output = Result<Value, (i32, String)>>,
    {
        match method {
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(name) = name.filter(|name| !owned_by_memory(name)) {
                    let arguments = params
                        .get("arguments")
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if let Some(outcome) = self.broker.call(&self.caller, &name, arguments).await {
                        return render_call(&name, outcome);
                    }
                }
                inner(method.to_owned(), params).await
            }
            "tools/list" => {
                let page = inner(method.to_owned(), params).await?;
                if !is_last_page(&page) {
                    return Ok(page);
                }
                let brokered = self.broker.tools(&self.caller).await;
                Ok(self.merge(page, brokered))
            }
            _ => inner(method.to_owned(), params).await,
        }
    }

    fn merge(&self, page: Value, brokered: Vec<BrokeredTool>) -> Value {
        let (merged, collided) = merge_tools(page, brokered);
        if collided.is_empty() {
            return merged;
        }
        let previous = self.collisions.rcu(|logged| {
            let mut logged = (**logged).clone();
            logged.extend(collided.iter().cloned());
            logged
        });
        for name in collided.iter().filter(|name| !previous.contains(*name)) {
            tracing::warn!(tool = %name, "a capability provider offered a tool memory already serves; memory's tool wins");
        }
        merged
    }
}

/// Whether `name` is one of memory's tools (by name, wire name or alias) or
/// the mux's own, which a provider may never answer.
fn owned_by_memory(name: &str) -> bool {
    MUX_OWN_TOOLS.contains(&name) || ferrosa_memory_core::dispatch::registry::tools().contains(name)
}

/// A `tools/list` page with no `nextCursor` is the last.
fn is_last_page(page: &Value) -> bool {
    page.get("nextCursor").is_none_or(Value::is_null)
}

/// Append each brokered tool memory does not already serve. Returns the page
/// and the names that collided.
fn merge_tools(mut page: Value, brokered: Vec<BrokeredTool>) -> (Value, Vec<String>) {
    let Some(tools) = page.get_mut("tools").and_then(Value::as_array_mut) else {
        return (page, Vec::new());
    };
    let listed: HashSet<String> = tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut collided = Vec::new();
    for tool in brokered {
        if listed.contains(&tool.name) || owned_by_memory(&tool.name) {
            collided.push(tool.name);
        } else {
            tools.push(tool.to_mcp());
        }
    }
    (page, collided)
}

/// A brokered call's answer as an MCP `tools/call` result. A refusal is a
/// JSON-RPC error; a tool that ran and failed is an `isError` result, as MCP
/// reports tool failures.
fn render_call(name: &str, outcome: Result<Value, BrokerError>) -> Result<Value, (i32, String)> {
    let text =
        |value: &Value| serde_json::to_string(value).map_err(|error| (-32603, error.to_string()));
    match outcome {
        Ok(value) => Ok(json!({
            "content": [{"type": "text", "text": text(&value)?}],
            "isError": false,
        })),
        Err(BrokerError::ToolFailed(reason)) => Ok(json!({
            "content": [{"type": "text", "text": format!("{name} failed: {reason}")}],
            "isError": true,
        })),
        Err(BrokerError::InvalidArguments(reason)) => Err((-32602, reason)),
        Err(error @ (BrokerError::Refused(_) | BrokerError::Unavailable(_))) => {
            Err((-32000, format!("{name}: {error}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ed25519_dalek::SigningKey;
    use ferrosa_memory_broker::wire::ToolDescriptor;
    use ferrosa_memory_broker::{ProviderSpec, Serving, serve, socket};

    use super::*;

    fn brokered_tool(name: &str) -> BrokeredTool {
        BrokeredTool {
            name: name.into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    #[test]
    fn brokered_tools_join_the_last_page_after_memorys_own() {
        let page = json!({"tools": [{"name": "search"}]});
        let (merged, collided) = merge_tools(page, vec![brokered_tool("listener_status")]);
        assert!(collided.is_empty());
        let names: Vec<_> = merged["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect();
        assert_eq!(names, ["search", "listener_status"]);
        assert_eq!(merged["tools"][1]["inputSchema"], json!({"type": "object"}));
        assert!(is_last_page(&json!({"tools": []})));
        assert!(is_last_page(&json!({"tools": [], "nextCursor": null})));
        assert!(!is_last_page(&json!({"tools": [], "nextCursor": "abc"})));
    }

    /// F13 at the merge: a brokered name memory serves, by any spelling, or
    /// one already on the page, is dropped and reported.
    #[test]
    fn a_brokered_name_memory_serves_is_dropped() {
        let page = json!({"tools": [{"name": "listener_status"}]});
        let offered = [
            "hybrid_search",
            "memory",
            "listener_status",
            "listener_other",
        ]
        .map(brokered_tool)
        .to_vec();
        let (merged, collided) = merge_tools(page, offered);
        assert_eq!(collided, ["hybrid_search", "memory", "listener_status"]);
        assert_eq!(merged["tools"].as_array().expect("tools").len(), 2);
    }

    #[test]
    fn a_brokered_answer_renders_as_an_mcp_tool_result() {
        let ok = render_call("listener_status", Ok(json!({"a": 1}))).expect("ok");
        assert_eq!(ok["isError"], json!(false));
        assert_eq!(ok["content"][0]["text"], json!("{\"a\":1}"));
        let failed = render_call("listener_status", Err(BrokerError::ToolFailed("x".into())))
            .expect("a tool failure is a result");
        assert_eq!(failed["isError"], json!(true));
        let refused = render_call("listener_status", Err(BrokerError::Refused("no".into())))
            .expect_err("a refusal is an error");
        assert!(refused.1.contains("refused: no"), "{}", refused.1);
        let invalid = render_call("x", Err(BrokerError::InvalidArguments("big".into())));
        assert_eq!(invalid.expect_err("invalid").0, -32602);
    }

    struct Live {
        prefix: tempfile::TempDir,
        _serving: Serving,
        calls: Arc<AtomicUsize>,
    }

    /// A real provider `hybrid` offering `search` (exposed `hybrid_search`,
    /// memory's own name) and `status`.
    async fn live_provider() -> Live {
        let prefix = tempfile::Builder::new()
            .prefix("bm")
            .tempdir_in("/tmp")
            .expect("tempdir");
        let key = SigningKey::from_bytes(&[3; 32]);
        let policy = socket::policy_path(prefix.path());
        std::fs::create_dir_all(policy.parent().expect("config")).expect("config");
        std::fs::write(
            &policy,
            format!(
                "[[provider]]\nid = \"hybrid\"\npublic_key = \"{}\"\nmay_offer = [\"observe\"]\n\n\
                 [callers]\nlocal = [\"observe\"]\n",
                ferrosa_memory_broker::wire::b64_encode(key.verifying_key().as_bytes())
            ),
        )
        .expect("policy");
        std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o600)).expect("chmod");
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let tool = |name: &str| ToolDescriptor {
            name: name.into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            grant: "observe".into(),
            timeout_ms: None,
        };
        let serving = serve(
            &socket::providers_dir(prefix.path()),
            ProviderSpec {
                id: "hybrid".into(),
                key,
                tools: vec![tool("search"), tool("status")],
                handler: Arc::new(move |tool, _, _| {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Box::pin(async move { Ok(json!({"from": tool})) })
                }),
            },
        )
        .await
        .expect("serving");
        Live {
            prefix,
            _serving: serving,
            calls,
        }
    }

    fn inner_answer(method: String, _: Value) -> std::future::Ready<Result<Value, (i32, String)>> {
        std::future::ready(Ok(
            json!({"tools": [{"name": "hybrid_search"}], "inner": method}),
        ))
    }

    /// F13 end to end: the shadowing tool is neither listed nor called; the
    /// provider's other tool is both.
    #[tokio::test]
    async fn a_brokered_tool_cannot_shadow_a_memory_tool() {
        let live = live_provider().await;
        let brokered = Brokered::for_stdio(live.prefix.path(), false, None).expect("enabled");

        let listed = brokered
            .handle("tools/list", json!({}), inner_answer)
            .await
            .expect("listed");
        let names: Vec<_> = listed["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .map(|tool| tool["name"].as_str().expect("name").to_owned())
            .collect();
        assert_eq!(names, ["hybrid_search", "hybrid_status"]);

        let search = brokered
            .handle("tools/call", json!({"name": "hybrid_search"}), inner_answer)
            .await
            .expect("answered");
        assert_eq!(
            search["inner"],
            json!("tools/call"),
            "memory answered its own tool"
        );
        assert_eq!(live.calls.load(Ordering::SeqCst), 0);

        let status = brokered
            .handle("tools/call", json!({"name": "hybrid_status"}), inner_answer)
            .await
            .expect("brokered");
        assert_eq!(status["content"][0]["text"], json!("{\"from\":\"status\"}"));
        assert_eq!(live.calls.load(Ordering::SeqCst), 1);
    }

    /// Memory's catalog is paged; brokered tools join the last page only, so
    /// a client walking every page sees each once.
    #[tokio::test]
    async fn brokered_tools_are_not_added_to_a_page_with_more_after_it() {
        let live = live_provider().await;
        let brokered = Brokered::for_stdio(live.prefix.path(), false, None).expect("enabled");
        let first_page = |_: String, _: Value| {
            std::future::ready(Ok(
                json!({"tools": [{"name": "search"}], "nextCursor": "c1"}),
            ))
        };
        let page = brokered
            .handle("tools/list", json!({}), first_page)
            .await
            .expect("listed");
        assert_eq!(page["tools"].as_array().expect("tools").len(), 1, "{page}");
        let last_page = |_: String, _: Value| std::future::ready(Ok(json!({"tools": []})));
        let page = brokered
            .handle("tools/list", json!({"cursor": "c1"}), last_page)
            .await
            .expect("listed");
        assert_eq!(page["tools"][0]["name"], json!("hybrid_status"), "{page}");
    }

    #[test]
    fn the_broker_can_be_turned_off() {
        assert!(Brokered::for_stdio(Path::new("/nonexistent"), true, None).is_none());
    }
}

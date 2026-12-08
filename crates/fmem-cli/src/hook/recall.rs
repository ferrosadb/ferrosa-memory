//! What `prompt-submit` injects: memory recalled for the prompt being submitted.
//!
//! A port of `recall_context` in `scripts/hooks/ferrosa-memory-turn-hook.py`, so
//! retiring that script (harness-plugins D14) does not retire recall with it. The
//! same three calls, the same filters, the same output:
//!
//! 1. `configure` with the session, so a session-scoped search has a session;
//! 2. `check_intentions` for the prompt, each triggered one as `Intention: ...`;
//! 3. `hybrid_search` in the session (overlap with the prompt as the guard), and
//!    only when that finds nothing, across sessions for procedural memory (plus
//!    semantic when allowed) with a higher score floor and the reranker's judgment
//!    required.
//!
//! What is new is the deadline. The whole recall runs under one
//! [`RecallSettings::deadline`]; a memory that is slow costs the prompt that long
//! and no longer, and then injects nothing. A failed call is reported and the other
//! calls still run, as in the script. Whether a failure is *reported* is the
//! caller's choice (edges, not events: [`run`](mod@super::run)).
//!
//! The functions that decide what is injected are pure and tested on their own; the
//! I/O is [`recall`] over a [`ToolCaller`], so the deadline is testable without a
//! server.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::Value;

/// The words that say nothing about what a prompt is about. The script's list.
const QUERY_STOPWORDS: &[&str] = &[
    "about", "after", "again", "also", "and", "are", "because", "been", "before", "better", "but",
    "can", "did", "does", "doing", "done", "for", "from", "get", "had", "has", "have", "how",
    "into", "its", "just", "let", "like", "now", "our", "out", "should", "that", "the", "then",
    "there", "these", "this", "those", "through", "was", "were", "what", "when", "where", "with",
    "would", "you", "your",
];

/// The memory kinds a result can carry, and the default allow-list.
pub const MEMORY_KINDS: &[&str] = &["episodic", "procedural", "semantic"];

/// The longest piece of one recalled result, as in the script.
const MAX_PIECE_CHARS: usize = 1200;

/// The longest focused query sent to search.
const MAX_QUERY_CHARS: usize = 200;

/// The longest prompt sent to `check_intentions`.
const MAX_INTENTION_CONTEXT_CHARS: usize = 2000;

/// The ceiling on [`RecallSettings::deadline`], so a typo cannot hang a prompt.
pub const MAX_DEADLINE: jiff::SignedDuration = Duration::from_secs(20);

/// What recall searches for and how much of it it keeps.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallSettings {
    /// `FERROSA_MEMORY_HOOK_SEARCH_LIMIT` (5).
    pub limit: u64,
    /// `FERROSA_MEMORY_HOOK_MIN_SCORE` (0.0).
    pub min_score: f64,
    /// `FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE` (1.0).
    pub min_judge_score: f64,
    /// `FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT` (true): cross-session results need a
    /// reranker verdict.
    pub require_judgment: bool,
    /// `FERROSA_MEMORY_HOOK_INCLUDE_HINTS` (false).
    pub include_hints: bool,
    /// `FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS` (2): a session result must share this
    /// many terms with the prompt.
    pub min_query_terms: usize,
    /// `FERROSA_MEMORY_HOOK_ALLOWED_KINDS` (episodic,procedural,semantic).
    pub allowed_kinds: BTreeSet<String>,
    /// `FERROSA_MEMORY_HOOK_ALLOW_CROSS_SESSION_SEMANTIC` (false).
    pub allow_cross_session_semantic: bool,
    /// `FERROSA_MEMORY_HOOK_MAX_CONTEXT_CHARS` (4000): the injected context's body.
    pub max_context_chars: usize,
    /// `FERROSA_MEMORY_HOOK_RECALL_DEADLINE_MS` (3000, at most [`MAX_DEADLINE`]).
    pub deadline: jiff::SignedDuration,
}

impl Default for RecallSettings {
    fn default() -> Self {
        Self {
            limit: 5,
            min_score: 0.0,
            min_judge_score: 1.0,
            require_judgment: true,
            include_hints: false,
            min_query_terms: 2,
            allowed_kinds: MEMORY_KINDS.iter().map(|k| (*k).to_owned()).collect(),
            allow_cross_session_semantic: false,
            max_context_chars: 4000,
            deadline: jiff::SignedDuration::from_millis(3000),
        }
    }
}

impl RecallSettings {
    /// Settings from the environment. A value that does not parse keeps the default
    /// and says so in `warnings`, as the script did; it is never silently ignored.
    pub fn from_env(warnings: &mut Vec<String>) -> Self {
        Self::from_lookup(|name| std::env::var(name).ok(), warnings)
    }

    /// The same over any lookup, so a test needs no process environment.
    pub fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        warnings: &mut Vec<String>,
    ) -> Self {
        let mut settings = Self::default();
        let mut number = |name: &str, apply: &mut dyn FnMut(f64) -> bool| {
            if let Some(raw) = lookup(name) {
                match raw.trim().parse::<f64>() {
                    Ok(value) if value.is_finite() && apply(value) => {}
                    _ => warnings.push(format!("invalid {name}={raw:?}; using the default")),
                }
            }
        };
        number("FERROSA_MEMORY_HOOK_SEARCH_LIMIT", &mut |v| {
            (v >= 1.0 && v.fract() == 0.0) && {
                settings.limit = v as u64;
                true
            }
        });
        number("FERROSA_MEMORY_HOOK_MIN_SCORE", &mut |v| {
            settings.min_score = v.max(0.0);
            true
        });
        number("FERROSA_MEMORY_HOOK_MIN_JUDGE_SCORE", &mut |v| {
            settings.min_judge_score = v;
            true
        });
        number("FERROSA_MEMORY_HOOK_MIN_QUERY_TERMS", &mut |v| {
            (v >= 0.0 && v.fract() == 0.0) && {
                settings.min_query_terms = v as usize;
                true
            }
        });
        number("FERROSA_MEMORY_HOOK_MAX_CONTEXT_CHARS", &mut |v| {
            (v >= 1.0 && v.fract() == 0.0) && {
                settings.max_context_chars = v as usize;
                true
            }
        });
        number("FERROSA_MEMORY_HOOK_RECALL_DEADLINE_MS", &mut |v| {
            let deadline = Duration::from_millis(v.max(0.0) as u64);
            (v >= 1.0 && deadline <= MAX_DEADLINE) && {
                settings.deadline = deadline;
                true
            }
        });
        let mut flag = |name: &str, target: &mut bool| {
            if let Some(raw) = lookup(name) {
                match raw.trim().to_ascii_lowercase().as_str() {
                    "1" | "true" | "yes" | "on" => *target = true,
                    "0" | "false" | "no" | "off" => *target = false,
                    _ => warnings.push(format!("invalid {name}={raw:?}; using the default")),
                }
            }
        };
        flag(
            "FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT",
            &mut settings.require_judgment,
        );
        flag(
            "FERROSA_MEMORY_HOOK_INCLUDE_HINTS",
            &mut settings.include_hints,
        );
        flag(
            "FERROSA_MEMORY_HOOK_ALLOW_CROSS_SESSION_SEMANTIC",
            &mut settings.allow_cross_session_semantic,
        );
        if let Some(raw) = lookup("FERROSA_MEMORY_HOOK_ALLOWED_KINDS") {
            let kinds: BTreeSet<String> = raw
                .split(',')
                .map(|kind| kind.trim().to_ascii_lowercase())
                .filter(|kind| !kind.is_empty())
                .collect();
            if kinds.is_empty() {
                warnings.push(format!(
                    "invalid FERROSA_MEMORY_HOOK_ALLOWED_KINDS={raw:?}; using the default"
                ));
            } else {
                settings.allowed_kinds = kinds;
            }
        }
        settings
    }
}

/// One prompt to recall for.
#[derive(Debug, Clone)]
pub struct RecallRequest {
    pub prompt: String,
    pub cwd: String,
    pub session_id: uuid::Uuid,
    /// The harness's own session id, for `configure`.
    pub native_session_id: String,
    pub harness: String,
}

/// The first `n` characters of `text`, on a character boundary.
fn clip(text: &str, n: usize) -> &str {
    match text.char_indices().nth(n) {
        Some((index, _)) => &text[..index],
        None => text,
    }
}

/// The signal-dense head of a prompt: its first sentence or clause, at most
/// 200 characters (`MAX_QUERY_CHARS`). Entity names are short, so a whole paragraph matches them
/// worse than its first clause.
#[must_use]
pub fn focus_query(prompt: &str) -> String {
    for separator in [". ", "\n", "; ", ", "] {
        if let Some(index) = prompt.find(separator)
            && index > 0
            && prompt[..index].chars().count() < MAX_QUERY_CHARS
        {
            return clip(prompt[..index].trim(), MAX_QUERY_CHARS).to_owned();
        }
    }
    clip(prompt, MAX_QUERY_CHARS).trim().to_owned()
}

/// The lowercase words of three or more characters (`[A-Za-z][A-Za-z0-9_-]{2,}`)
/// that are not stopwords.
#[must_use]
pub fn query_terms(text: &str) -> BTreeSet<String> {
    let mut terms = BTreeSet::new();
    let mut word = String::new();
    let mut flush = |word: &mut String| {
        if word.chars().count() >= 3 {
            let lower = word.to_ascii_lowercase();
            if !QUERY_STOPWORDS.contains(&lower.as_str()) {
                terms.insert(lower);
            }
        }
        word.clear();
    };
    for c in text.chars() {
        let continues = c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if word.is_empty() {
            if c.is_ascii_alphabetic() {
                word.push(c);
            }
        } else if continues {
            word.push(c);
        } else {
            flush(&mut word);
        }
    }
    flush(&mut word);
    terms
}

/// How many of the prompt's terms `text` shares.
#[must_use]
pub fn overlap(prompt_terms: &BTreeSet<String>, text: &str) -> usize {
    query_terms(text).intersection(prompt_terms).count()
}

/// `prefix[N]: payload`, the shape a raw context segment's lines take.
fn raw_context_line(line: &str) -> Option<(&str, &str)> {
    let open = line.find('[')?;
    let prefix = &line[..open];
    if prefix.is_empty() || !prefix.chars().all(|c| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }
    let rest = &line[open + 1..];
    let close = rest.find(']')?;
    if close == 0 || !rest[..close].chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let payload = rest[close + 1..].strip_prefix(':')?;
    Some((prefix, payload.trim_start()))
}

/// Text with any raw context-segment lines removed.
fn clean_recall_text(value: &str) -> String {
    value
        .trim()
        .lines()
        .filter(|line| raw_context_line(line.trim()).is_none())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Every readable text inside a transcript entry's content.
fn content_texts(value: &Value, depth: usize, out: &mut Vec<String>) {
    // The nesting a transcript entry actually has is two or three levels.
    if depth > 8 {
        return;
    }
    match value {
        Value::String(text) => {
            let cleaned = clean_recall_text(text);
            if !cleaned.is_empty() {
                out.push(cleaned);
            }
        }
        Value::Object(map) => {
            for key in ["text", "content", "stdout", "stderr"] {
                if let Some(Value::String(text)) = map.get(key) {
                    let cleaned = clean_recall_text(text);
                    if !cleaned.is_empty() {
                        out.push(cleaned);
                    }
                }
            }
            for key in ["message", "toolUseResult"] {
                if let Some(inner) = map.get(key) {
                    content_texts(inner, depth + 1, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                content_texts(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

/// One transcript entry as `User: ...`, `Assistant: ...` or `Tool result: ...`.
fn transcript_entry_text(prefix: &str, entry: &serde_json::Map<String, Value>) -> Option<String> {
    let message = entry.get("message").and_then(Value::as_object);
    let role = message
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or(prefix);
    let content = message.and_then(|m| m.get("content"));
    let mut texts = Vec::new();
    if let Some(content) = content {
        content_texts(content, 0, &mut texts);
    }
    if texts.is_empty()
        && let Some(result) = entry.get("toolUseResult")
    {
        content_texts(result, 0, &mut texts);
    }
    if texts.is_empty() {
        return None;
    }
    let tool_result = role == "user"
        && content
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|i| i["type"] == "tool_result"));
    let label = match (role, tool_result) {
        (_, true) => "Tool result",
        ("assistant", _) => "Assistant",
        _ => "User",
    };
    Some(format!(
        "{label}: {}",
        clip(&texts.join(" "), MAX_PIECE_CHARS)
    ))
}

/// A recalled result's content, compacted: raw context segments become one line per
/// entry, anything else is kept whole.
fn compact_result_content(content: &str) -> Vec<String> {
    let mut pieces = Vec::new();
    let mut any_raw = false;
    for line in content.lines() {
        let Some((prefix, payload)) = raw_context_line(line.trim()) else {
            continue;
        };
        any_raw = true;
        if payload.starts_with('{') {
            if let Ok(Value::Object(entry)) = serde_json::from_str::<Value>(payload)
                && let Some(text) = transcript_entry_text(prefix, &entry)
            {
                pieces.push(text);
            }
            continue;
        }
        let payload = payload.trim();
        if payload.is_empty() {
            continue;
        }
        let lower = prefix.to_ascii_lowercase();
        let label = if lower.contains("tool") {
            "Tool result"
        } else if lower == "assistant" {
            "Assistant"
        } else {
            "User"
        };
        pieces.push(format!("{label}: {}", clip(payload, MAX_PIECE_CHARS)));
    }
    if !pieces.is_empty() || any_raw {
        return pieces;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        Vec::new()
    } else {
        vec![trimmed.to_owned()]
    }
}

/// A result's memory kind: its own, else inferred from where it came from.
fn memory_kind(result: &serde_json::Map<String, Value>) -> String {
    if let Some(kind) = result.get("memory_kind").and_then(Value::as_str)
        && !kind.trim().is_empty()
    {
        return kind.trim().to_ascii_lowercase();
    }
    let source = result.get("source").and_then(Value::as_str);
    match (result.get("result_type").and_then(Value::as_str), source) {
        (Some("context_segment"), _) => "episodic".to_owned(),
        (_, Some("context_bm25" | "context_ann" | "fold_ann")) => "episodic".to_owned(),
        _ => "semantic".to_owned(),
    }
}

fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// The reranker's verdict per result id, when it ran: judged at or above the floor.
fn judgments(parsed: &serde_json::Map<String, Value>, min_judge_score: f64) -> Vec<(String, bool)> {
    let Some(reranker) = parsed.get("reranker").and_then(Value::as_object) else {
        return Vec::new();
    };
    if reranker.get("applied").and_then(Value::as_bool) != Some(true) {
        return Vec::new();
    }
    let (Some(ids), Some(scores)) = (
        reranker.get("judged_ids").and_then(Value::as_array),
        reranker.get("judge_scores").and_then(Value::as_array),
    ) else {
        return Vec::new();
    };
    ids.iter()
        .zip(scores)
        .filter_map(|(id, score)| {
            let id = id.as_str()?.to_owned();
            Some((id, number(score).is_some_and(|s| s >= min_judge_score)))
        })
        .collect()
}

/// Each triggered intention as `Intention: ...`.
#[must_use]
pub fn triggered_intentions(parsed: &Value) -> Vec<String> {
    let Some(triggered) = parsed.get("triggered").and_then(Value::as_array) else {
        return Vec::new();
    };
    triggered
        .iter()
        .filter_map(|item| {
            let text = match item {
                Value::String(text) => Some(text.as_str()),
                Value::Object(map) => ["description", "content", "context", "name", "id"]
                    .iter()
                    .find_map(|key| map.get(*key).and_then(Value::as_str))
                    .filter(|text| !text.trim().is_empty()),
                _ => None,
            }?;
            let text = text.trim();
            (!text.is_empty()).then(|| format!("Intention: {}", clip(text, MAX_PIECE_CHARS)))
        })
        .collect()
}

/// What one recall pass keeps.
#[derive(Debug, Clone)]
pub struct Filter {
    pub min_score: f64,
    pub min_judge_score: f64,
    pub require_judgment: bool,
    pub include_hints: bool,
    /// `None` keeps every kind.
    pub allowed_kinds: Option<BTreeSet<String>>,
}

/// The agent-useful pieces of one tool answer (the script's `compact_recall_block`).
#[must_use]
pub fn recall_pieces(answer: &Value, filter: &Filter) -> Vec<String> {
    let parsed = match answer {
        Value::Object(map) => map,
        Value::String(text) if !text.trim().is_empty() => return vec![text.trim().to_owned()],
        _ => return Vec::new(),
    };
    let intentions = triggered_intentions(answer);
    if !intentions.is_empty() {
        return intentions;
    }
    let hints: Vec<String> = ["_hint", "hint"]
        .iter()
        .filter_map(|key| parsed.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|hint| !hint.is_empty())
        .map(str::to_owned)
        .collect();
    let judged = judgments(parsed, filter.min_judge_score);
    let mut pieces = Vec::new();
    for result in parsed
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
    {
        let kind = memory_kind(result);
        if let Some(allowed) = &filter.allowed_kinds
            && !allowed.contains(&kind)
        {
            continue;
        }
        if judged.is_empty() {
            if filter.require_judgment {
                continue;
            }
        } else {
            let id = result.get("id").and_then(Value::as_str);
            let passed = id.is_some_and(|id| judged.iter().any(|(j, ok)| j == id && *ok));
            if !passed {
                continue;
            }
        }
        match result.get("score").and_then(number) {
            None if filter.min_score > 0.0 => continue,
            Some(score) if score < filter.min_score => continue,
            _ => {}
        }
        let Some(content) = result.get("content").and_then(Value::as_str) else {
            continue;
        };
        let label = match kind.as_str() {
            "episodic" => "Episodic memory",
            "procedural" => "Procedural memory",
            "semantic" => "Semantic memory",
            _ => "Memory",
        };
        pieces.extend(
            compact_result_content(content)
                .into_iter()
                .map(|piece| format!("{label}: {piece}")),
        );
    }
    if pieces.is_empty() {
        return Vec::new();
    }
    if filter.include_hints {
        return hints.into_iter().chain(pieces).collect();
    }
    pieces
}

/// The injected context: a header naming the directory, then the pieces, the body
/// capped at `max_chars` characters. Empty when nothing was recalled.
#[must_use]
pub fn render(cwd: &str, pieces: &[String], max_chars: usize) -> String {
    if pieces.is_empty() {
        return String::new();
    }
    let joined = pieces.join("\n");
    format!(
        "Ferrosa Memory context for cwd={cwd}:\n{}",
        clip(&joined, max_chars)
    )
}

/// The one thing recall needs from a server: call a tool, get its answer.
pub trait ToolCaller {
    /// Call `name` with `arguments`. An error is the server's or the transport's.
    fn call(
        &self,
        name: &str,
        arguments: Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send;
}

impl ToolCaller for crate::mcp::McpClient {
    async fn call(&self, name: &str, arguments: Value) -> Result<Value, String> {
        self.call_tool(name, arguments)
            .await
            .map_err(|error| error.to_string())
    }
}

/// What a recall produced.
#[derive(Debug, Default)]
pub struct Recalled {
    /// The context to inject; empty when there was nothing to say.
    pub context: String,
    /// One line per call that failed. The recall still ran the others.
    pub failures: Vec<String>,
}

/// The `configure` payload that registers a session (the script's
/// `configure_session_start`), with the tenant when one is known.
#[must_use]
pub fn session_start_arguments(
    session_id: uuid::Uuid,
    harness: &str,
    cwd: &str,
    native_session_id: &str,
    tenant: Option<&str>,
) -> Value {
    let mut metadata = serde_json::json!({
        "agent": harness,
        "workspace": cwd,
        "cwd": cwd,
        "agent_session_id": native_session_id,
        "session_id": session_id.to_string(),
    });
    if let Some(tenant) = tenant
        && let Some(object) = metadata.as_object_mut()
    {
        object.insert("tenant_id".into(), Value::String(tenant.to_owned()));
    }
    serde_json::json!({ "session_start": metadata })
}

/// Recall for one prompt, within `settings.deadline`.
///
/// # Errors
///
/// The deadline passed. Nothing is injected then, whatever the calls had found:
/// half a recall would read as all of it.
pub async fn recall<T: ToolCaller + Sync>(
    tools: &T,
    request: &RecallRequest,
    settings: &RecallSettings,
    tenant: Option<&str>,
) -> Result<Recalled, String> {
    tokio::time::timeout(
        settings.deadline,
        recall_unbounded(tools, request, settings, tenant),
    )
    .await
    .map_err(|_| {
        format!(
            "recall took longer than {} ms; nothing was injected for this prompt",
            settings.deadline.as_millis()
        )
    })
}

async fn recall_unbounded<T: ToolCaller + Sync>(
    tools: &T,
    request: &RecallRequest,
    settings: &RecallSettings,
    tenant: Option<&str>,
) -> Recalled {
    let mut out = Recalled::default();
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return out;
    }
    // The session must exist for a session-scoped search to find anything.
    let configure = session_start_arguments(
        request.session_id,
        &request.harness,
        &request.cwd,
        &request.native_session_id,
        tenant,
    );
    if let Err(error) = tools.call("configure", configure).await {
        out.failures.push(format!("configure failed: {error}"));
    }

    let mut pieces = Vec::new();
    match tools
        .call(
            "check_intentions",
            serde_json::json!({
                "context": clip(prompt, MAX_INTENTION_CONTEXT_CHARS),
                "repo": request.cwd,
            }),
        )
        .await
    {
        Ok(answer) => pieces.extend(recall_pieces(
            &answer,
            &Filter {
                min_score: settings.min_score,
                min_judge_score: settings.min_judge_score,
                require_judgment: false,
                include_hints: false,
                allowed_kinds: None,
            },
        )),
        Err(error) => out
            .failures
            .push(format!("check_intentions failed: {error}")),
    }

    let terms = query_terms(prompt);
    // Session-local recall is scoped to this conversation already, so overlap with
    // the prompt and the score are a stronger guard than a reranker that may abstain.
    let session = Pass {
        scope: "session",
        require_judgment: false,
        min_score: settings.min_score,
        min_query_terms: settings.min_query_terms,
        kinds: settings.allowed_kinds.clone(),
    };
    let mut found = match search(tools, request, settings, &session, &terms).await {
        Ok(found) => found,
        Err(error) => {
            out.failures.push(format!("hybrid_search failed: {error}"));
            Vec::new()
        }
    };
    if found.is_empty() {
        let mut kinds: BTreeSet<String> = ["procedural".to_owned()].into();
        if settings.allow_cross_session_semantic {
            kinds.insert("semantic".to_owned());
        }
        kinds.retain(|kind| settings.allowed_kinds.contains(kind));
        let wider = Pass {
            scope: "both",
            require_judgment: settings.require_judgment,
            min_score: settings.min_score.max(0.35),
            min_query_terms: settings.min_query_terms.max(3),
            kinds,
        };
        match search(tools, request, settings, &wider, &terms).await {
            Ok(wide) => found = wide,
            Err(error) => out.failures.push(format!("hybrid_search failed: {error}")),
        }
    }
    pieces.extend(found);
    out.context = render(&request.cwd, &pieces, settings.max_context_chars);
    out
}

/// One `hybrid_search` pass.
struct Pass {
    scope: &'static str,
    require_judgment: bool,
    min_score: f64,
    min_query_terms: usize,
    kinds: BTreeSet<String>,
}

async fn search<T: ToolCaller + Sync>(
    tools: &T,
    request: &RecallRequest,
    settings: &RecallSettings,
    pass: &Pass,
    terms: &BTreeSet<String>,
) -> Result<Vec<String>, String> {
    if pass.kinds.is_empty() {
        return Ok(Vec::new());
    }
    let answer = tools
        .call(
            "hybrid_search",
            serde_json::json!({
                "session_id": request.session_id.to_string(),
                "query": focus_query(&request.prompt),
                "query_decomposition": "heuristic",
                "limit": settings.limit,
                "scope": pass.scope,
                "cwd": request.cwd,
                "min_score": pass.min_score,
                "memory_kinds": pass.kinds.iter().collect::<Vec<_>>(),
            }),
        )
        .await?;
    let pieces = recall_pieces(
        &answer,
        &Filter {
            min_score: pass.min_score,
            min_judge_score: settings.min_judge_score,
            require_judgment: pass.require_judgment,
            include_hints: settings.include_hints,
            allowed_kinds: Some(pass.kinds.clone()),
        },
    );
    Ok(pieces
        .into_iter()
        .filter(|piece| pass.min_query_terms == 0 || overlap(terms, piece) >= pass.min_query_terms)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn request(prompt: &str) -> RecallRequest {
        RecallRequest {
            prompt: prompt.to_owned(),
            cwd: "/w/project".to_owned(),
            session_id: uuid::Uuid::nil(),
            native_session_id: "s1".to_owned(),
            harness: "claude-code".to_owned(),
        }
    }

    /// A server that answers from a script and records what it was asked.
    struct Scripted {
        answers: Mutex<Vec<(String, Result<Value, String>)>>,
        calls: Mutex<Vec<(String, Value)>>,
        delay: jiff::SignedDuration,
    }

    impl Scripted {
        fn new(answers: Vec<(&str, Result<Value, String>)>) -> Self {
            Self {
                answers: Mutex::new(
                    answers
                        .into_iter()
                        .map(|(name, answer)| (name.to_owned(), answer))
                        .collect(),
                ),
                calls: Mutex::new(Vec::new()),
                delay: jiff::SignedDuration::ZERO,
            }
        }

        fn calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().expect("calls").clone()
        }
    }

    impl ToolCaller for Scripted {
        async fn call(&self, name: &str, arguments: Value) -> Result<Value, String> {
            self.calls
                .lock()
                .expect("calls")
                .push((name.to_owned(), arguments));
            if !self.delay.is_zero() {
                tokio::time::sleep(self.delay).await;
            }
            let mut answers = self.answers.lock().expect("answers");
            match answers.iter().position(|(n, _)| n == name) {
                Some(index) => answers.remove(index).1,
                None => Ok(serde_json::json!({})),
            }
        }
    }

    fn run<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }

    #[test]
    fn the_focus_query_is_the_first_clause() {
        assert_eq!(
            focus_query("Fix the RRD streaming boundary. Then rerun the soak."),
            "Fix the RRD streaming boundary"
        );
        assert_eq!(focus_query("one line\nsecond"), "one line");
        let long = "x".repeat(500);
        assert_eq!(focus_query(&long).chars().count(), MAX_QUERY_CHARS);
    }

    #[test]
    fn query_terms_drop_short_words_and_stopwords() {
        let terms = query_terms("Why does the RRD-retention test fail on ab with x_y2?");
        assert!(terms.contains("rrd-retention"));
        assert!(terms.contains("fail"));
        assert!(terms.contains("why"), "not a stopword in the script's list");
        assert!(!terms.contains("the") && !terms.contains("does") && !terms.contains("ab"));
        assert!(
            terms.contains("x_y2"),
            "one letter, then any of [A-Za-z0-9_-]"
        );
    }

    #[test]
    fn intentions_win_over_results() {
        let answer = serde_json::json!({
            "triggered": [{"description": "repin the widget"}, "check the soak"],
            "results": [{"content": "ignored", "id": "a"}],
        });
        let filter = Filter {
            min_score: 0.0,
            min_judge_score: 1.0,
            require_judgment: false,
            include_hints: false,
            allowed_kinds: None,
        };
        assert_eq!(
            recall_pieces(&answer, &filter),
            vec!["Intention: repin the widget", "Intention: check the soak"]
        );
    }

    #[test]
    fn results_need_a_judgment_when_one_is_required() {
        let answer = serde_json::json!({
            "results": [
                {"id": "a", "content": "kept", "score": 0.9, "memory_kind": "procedural"},
                {"id": "b", "content": "judged too low", "score": 0.9, "memory_kind": "procedural"},
                {"id": "c", "content": "unjudged", "score": 0.9, "memory_kind": "procedural"},
            ],
            "reranker": {"applied": true, "judged_ids": ["a", "b"], "judge_scores": [1.0, "0.2"]},
        });
        let mut filter = Filter {
            min_score: 0.0,
            min_judge_score: 1.0,
            require_judgment: true,
            include_hints: false,
            allowed_kinds: None,
        };
        assert_eq!(
            recall_pieces(&answer, &filter),
            vec!["Procedural memory: kept"]
        );
        // No reranker: a required judgment keeps nothing, an optional one keeps all.
        let unjudged = serde_json::json!({"results": [{"id": "a", "content": "kept"}]});
        assert!(recall_pieces(&unjudged, &filter).is_empty());
        filter.require_judgment = false;
        assert_eq!(
            recall_pieces(&unjudged, &filter),
            vec!["Semantic memory: kept"]
        );
    }

    #[test]
    fn scores_and_kinds_filter_results() {
        let answer = serde_json::json!({"results": [
            {"content": "low", "score": 0.1, "result_type": "context_segment"},
            {"content": "high", "score": 0.8, "result_type": "context_segment"},
            {"content": "no score"},
            {"content": "wrong kind", "score": 0.9, "memory_kind": "procedural"},
        ]});
        let filter = Filter {
            min_score: 0.5,
            min_judge_score: 1.0,
            require_judgment: false,
            include_hints: false,
            allowed_kinds: Some(["episodic".to_owned()].into()),
        };
        assert_eq!(
            recall_pieces(&answer, &filter),
            vec!["Episodic memory: high"]
        );
    }

    #[test]
    fn raw_context_segments_become_one_line_per_entry() {
        let entry = serde_json::json!({"message": {"role": "assistant", "content": [
            {"type": "text", "text": "Decided: ship the pump"}]}});
        let content = format!("assistant[3]: {entry}\nuser[4]: plain words\ntool_result[5]:  \n");
        assert_eq!(
            compact_result_content(&content),
            vec!["Assistant: Decided: ship the pump", "User: plain words"]
        );
        assert_eq!(compact_result_content("  just text "), vec!["just text"]);
    }

    #[test]
    fn the_context_is_capped_and_names_the_directory() {
        let pieces = vec!["é".repeat(10)];
        let context = render("/w", &pieces, 4);
        assert_eq!(context, "Ferrosa Memory context for cwd=/w:\néééé");
        assert!(
            render("/w", &[], 4).is_empty(),
            "nothing recalled, nothing injected"
        );
    }

    #[test]
    fn a_session_hit_is_injected_and_the_wider_search_is_skipped() {
        let server = Scripted::new(vec![
            ("check_intentions", Ok(serde_json::json!({"triggered": []}))),
            (
                "hybrid_search",
                Ok(serde_json::json!({"results": [
                    {"content": "the soak test needs the slow-tests feature", "score": 0.7}
                ]})),
            ),
        ]);
        let recalled = run(recall(
            &server,
            &request("why does the soak test skip the slow-tests feature?"),
            &RecallSettings::default(),
            Some("9a5f8fbf-d842-4d30-8ea5-1aa931e618a8"),
        ))
        .expect("inside the deadline");
        assert!(recalled.failures.is_empty(), "{:?}", recalled.failures);
        assert_eq!(
            recalled.context,
            "Ferrosa Memory context for cwd=/w/project:\nSemantic memory: the soak test needs the slow-tests feature"
        );
        let calls = server.calls();
        let names: Vec<&str> = calls.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["configure", "check_intentions", "hybrid_search"]);
        assert_eq!(
            calls[0].1["session_start"]["tenant_id"],
            "9a5f8fbf-d842-4d30-8ea5-1aa931e618a8"
        );
        assert_eq!(calls[2].1["scope"], "session");
        assert_eq!(calls[2].1["query_decomposition"], "heuristic");
    }

    #[test]
    fn an_empty_session_widens_to_judged_procedural_memory() {
        let server = Scripted::new(vec![
            ("hybrid_search", Ok(serde_json::json!({"results": []}))),
            (
                "hybrid_search",
                Ok(serde_json::json!({
                    "results": [{"id": "p", "content": "run soak tests with the slow-tests feature flag", "score": 0.6, "memory_kind": "procedural"}],
                    "reranker": {"applied": true, "judged_ids": ["p"], "judge_scores": [1.0]},
                })),
            ),
        ]);
        let recalled = run(recall(
            &server,
            &request("how do I run the soak tests with slow-tests enabled?"),
            &RecallSettings::default(),
            None,
        ))
        .expect("inside the deadline");
        assert!(
            recalled
                .context
                .contains("Procedural memory: run soak tests")
        );
        let wide = &server.calls()[3].1;
        assert_eq!(wide["scope"], "both");
        assert_eq!(wide["memory_kinds"], serde_json::json!(["procedural"]));
        assert_eq!(wide["min_score"], 0.35);
    }

    #[test]
    fn a_failed_call_is_reported_and_the_rest_still_run() {
        let server = Scripted::new(vec![
            ("check_intentions", Err("unknown tool".to_owned())),
            (
                "hybrid_search",
                Ok(
                    serde_json::json!({"results": [{"content": "soak tests need slow-tests", "score": 0.5}]}),
                ),
            ),
        ]);
        let recalled = run(recall(
            &server,
            &request("soak tests slow-tests"),
            &RecallSettings::default(),
            None,
        ))
        .expect("inside the deadline");
        assert_eq!(
            recalled.failures,
            vec!["check_intentions failed: unknown tool"]
        );
        assert!(recalled.context.contains("soak tests need slow-tests"));
    }

    #[test]
    fn a_slow_memory_costs_the_deadline_and_injects_nothing() {
        let mut server = Scripted::new(vec![]);
        server.delay = Duration::from_secs(5);
        let settings = RecallSettings {
            deadline: jiff::SignedDuration::from_millis(50),
            ..RecallSettings::default()
        };
        let started = std::time::Instant::now();
        let error = run(recall(
            &server,
            &request("anything at all here"),
            &settings,
            None,
        ))
        .expect_err("past the deadline");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(error.contains("50 ms"), "{error}");
    }

    #[test]
    fn an_empty_prompt_asks_nothing() {
        let server = Scripted::new(vec![]);
        let recalled = run(recall(
            &server,
            &request("   "),
            &RecallSettings::default(),
            None,
        ))
        .expect("nothing to do");
        assert!(recalled.context.is_empty());
        assert!(server.calls().is_empty());
    }

    #[test]
    fn settings_come_from_the_scripts_variables_and_bad_values_are_named() {
        let env = |name: &str| match name {
            "FERROSA_MEMORY_HOOK_SEARCH_LIMIT" => Some("9".to_owned()),
            "FERROSA_MEMORY_HOOK_MIN_SCORE" => Some("not a number".to_owned()),
            "FERROSA_MEMORY_HOOK_REQUIRE_JUDGMENT" => Some("off".to_owned()),
            "FERROSA_MEMORY_HOOK_ALLOWED_KINDS" => Some(" Procedural, ".to_owned()),
            "FERROSA_MEMORY_HOOK_RECALL_DEADLINE_MS" => Some("999999".to_owned()),
            _ => None,
        };
        let mut warnings = Vec::new();
        let settings = RecallSettings::from_lookup(env, &mut warnings);
        assert_eq!(settings.limit, 9);
        assert!(!settings.require_judgment);
        assert_eq!(settings.allowed_kinds, ["procedural".to_owned()].into());
        assert_eq!(settings.min_score, 0.0);
        assert_eq!(settings.deadline, RecallSettings::default().deadline);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("MIN_SCORE")));
        assert!(warnings.iter().any(|w| w.contains("RECALL_DEADLINE_MS")));
    }
}

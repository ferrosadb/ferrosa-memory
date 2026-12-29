//! Named entity recognition — extraction and classification via Ollama.
//!
//! Three-tier entity extraction from content:
//! 1. Explicit name (caller provides `entity_name`)
//! 2. LLM extraction via Ollama (returns name + type)
//! 3. Heuristic fallback (capitalized phrases + `infer_entity_type`)
//!
//! Also provides standalone classification for existing entity names.

use serde::Deserialize;

/// Entity types the classifier can return.
const VALID_TYPES: &[&str] = &[
    "person",
    "organization",
    "tool",
    "project",
    "place",
    "event",
    "concept",
];

/// Ollama generate response (non-streaming).
#[derive(Deserialize)]
struct OllamaGenerateResponse {
    response: String,
}

/// Classify an entity name using the local Ollama LLM.
///
/// Sends a structured prompt to the model asking it to classify the entity
/// into one of the known types. Falls back to "concept" on any error.
pub async fn llm_classify_entity(
    http: &reqwest::Client,
    ollama_base_url: &str,
    model: &str,
    entity_name: &str,
    context: &str,
) -> String {
    match llm_classify_inner(http, ollama_base_url, model, entity_name, context).await {
        Ok(t) => {
            note_ner_llm_outcome(model, ollama_base_url, None);
            t
        }
        Err(e) => {
            // Designed fallback, reported on its edges by note_ner_llm_outcome.
            note_ner_llm_outcome(model, ollama_base_url, Some(&e));
            crate::smart_ingest::infer_entity_type(entity_name).to_string()
        }
    }
}

async fn llm_classify_inner(
    http: &reqwest::Client,
    ollama_base_url: &str,
    model: &str,
    entity_name: &str,
    context: &str,
) -> anyhow::Result<String> {
    let context_line = if context.is_empty() {
        String::new()
    } else {
        format!("\nContext: {context}")
    };

    let prompt = format!(
        "/no_think\nClassify this entity into exactly one type.\n\
         Entity: {entity_name}{context_line}\n\
         Types: person, organization, tool, project, place, event, concept\n\
         Reply with ONLY the type, nothing else."
    );

    let body = serde_json::json!({
        "model": model,
        "prompt": prompt,
        "stream": false,
        "options": {
            "temperature": 0.0,
            "num_predict": 10
        }
    });

    let resp = http
        .post(format!("{ollama_base_url}/api/generate"))
        .json(&body)
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("Ollama returned {}", resp.status());
    }

    let parsed: OllamaGenerateResponse = resp.json().await?;
    let raw = parsed.response.trim().to_lowercase();

    // Extract the first valid type from the response.
    let classified = VALID_TYPES
        .iter()
        .find(|&&t| raw.contains(t))
        .copied()
        .unwrap_or("concept");

    Ok(classified.to_string())
}

/// Parse an LLM JSON response containing `{"name": "...", "type": "..."}`.
///
/// Handles embedded JSON in surrounding text, missing fields, and invalid JSON.
/// Returns `(name, type)` where an empty name means extraction failed, and
/// type defaults to `"concept"`.
pub fn parse_extraction_response(raw: &str) -> (String, String) {
    #[derive(Deserialize)]
    struct ExtractionResponse {
        name: Option<String>,
        #[serde(rename = "type")]
        entity_type: Option<String>,
    }

    let trimmed = raw.trim();
    let json_start = trimmed.find('{');
    let json_end = trimmed.rfind('}');

    let json_str = match (json_start, json_end) {
        (Some(s), Some(e)) if e > s => &trimmed[s..=e],
        _ => return (String::new(), "concept".to_string()),
    };

    match serde_json::from_str::<ExtractionResponse>(json_str) {
        Ok(resp) => {
            let name = resp.name.unwrap_or_default().trim().to_string();
            let etype = resp
                .entity_type
                .map(|t| t.trim().to_lowercase())
                .filter(|t| VALID_TYPES.contains(&t.as_str()))
                .unwrap_or_else(|| "concept".to_string());
            (name, etype)
        }
        Err(_) => (String::new(), "concept".to_string()),
    }
}

/// Apply a type override: only replace the caller's type when it was `"concept"`.
pub fn apply_type_override(caller_type: &str, extracted_type: &str) -> String {
    if caller_type == "concept" {
        extracted_type.to_string()
    } else {
        caller_type.to_string()
    }
}

/// Extract an entity from content using heuristics.
///
/// Tries [`crate::smart_ingest::extract_entity_candidates`] first, ranking them
/// by quality (multi-word typed entities beat single-word concepts), then falls
/// back to an 8-word truncation classified by [`crate::smart_ingest::infer_entity_type`].
pub fn heuristic_extract_entity(content: &str) -> (String, String) {
    let candidates = crate::smart_ingest::extract_entity_candidates(content);
    if let Some((name, etype)) = rank_candidates(candidates) {
        (name, etype)
    } else {
        let truncated: String = content
            .split_whitespace()
            .take(8)
            .collect::<Vec<_>>()
            .join(" ");
        let etype = crate::smart_ingest::infer_entity_type(&truncated);
        (truncated, etype.to_string())
    }
}

/// Pick the best candidate from a list by scoring each one.
///
/// Scoring: multi-word + non-concept = 3, single-word + non-concept = 2,
/// multi-word + concept = 1, single-word + concept = 0.
fn rank_candidates(candidates: Vec<(String, String)>) -> Option<(String, String)> {
    if candidates.is_empty() {
        return None;
    }
    let mut best = &candidates[0];
    let mut best_score = candidate_score(best);
    for candidate in &candidates[1..] {
        let score = candidate_score(candidate);
        if score > best_score {
            best = candidate;
            best_score = score;
        }
    }
    Some((best.0.clone(), best.1.clone()))
}

/// Score a single candidate: higher is better.
fn candidate_score(candidate: &(String, String)) -> u8 {
    let multi_word = candidate.0.split_whitespace().count() >= 2;
    let typed = candidate.1 != "concept";
    match (multi_word, typed) {
        (true, true) => 3,
        (false, true) => 2,
        (true, false) => 1,
        (false, false) => 0,
    }
}

/// Truncate content for LLM prompts, breaking at word boundaries.
fn truncate_for_prompt(content: &str, max_bytes: usize) -> String {
    if content.len() <= max_bytes {
        return content.to_string();
    }
    let head = &content[..content.floor_char_boundary(max_bytes)];
    let boundary = head.rfind(' ').unwrap_or(head.len());
    format!("{}...", &head[..boundary])
}

/// Call Ollama to extract the primary named entity from content.
async fn llm_extract_entity(
    http: &reqwest::Client,
    ollama_base_url: &str,
    model: &str,
    content: &str,
) -> anyhow::Result<(String, String)> {
    let truncated_content = truncate_for_prompt(content, 500);
    let prompt = format!(
        "/no_think\nExtract the single most important named entity from this text.\n\
         Return JSON: {{\"name\": \"<entity name>\", \"type\": \"<one of: person|org|tool|project|place|event|concept|decision|pattern|preference>\"}}\n\
         Rules:\n\
         - name must be a proper noun or specific name (e.g. \"Grace Hopper\", \"Docker\", \"Ferrosa\")\n\
         - name must NOT be empty\n\
         - name must NOT be a generic word like \"Storage\" or \"Original\"\n\
         Text: {truncated_content}\n\
         JSON:"
    );

    let body = serde_json::json!({
        "model": model,
        "prompt": prompt,
        "stream": false,
        "options": {
            "temperature": 0.0,
            "num_predict": 60
        }
    });

    let resp = http
        .post(format!("{ollama_base_url}/api/generate"))
        .json(&body)
        .send()
        .await?;

    if !resp.status().is_success() {
        anyhow::bail!("Ollama returned {}", resp.status());
    }

    let parsed: OllamaGenerateResponse = resp.json().await?;
    let (name, etype) = parse_extraction_response(&parsed.response);

    if name.is_empty() {
        anyhow::bail!("LLM returned empty entity name");
    }

    Ok((name, etype))
}

/// Extract an entity from free-text content using a three-tier strategy:
///
/// 1. **Tier 2** — LLM extraction via Ollama (returns name + type)
/// 2. **Tier 3** — Heuristic fallback (capitalized phrases + `infer_entity_type`)
///
/// Tier 1 (explicit caller-provided name) is handled upstream before calling
/// this function.
pub async fn extract_entity_from_content(
    http: &reqwest::Client,
    ollama_base_url: &str,
    model: &str,
    content: &str,
    caller_type: &str,
) -> (String, String) {
    // Tier 2: Heuristic extraction (fast, free)
    let (heuristic_name, heuristic_type) = heuristic_extract_entity(content);

    // If heuristic found a clean entity (not a truncated sentence fragment),
    // use it directly. A name with ≤5 words that isn't the 8-word truncation
    // fallback is considered clean.
    let is_truncation_fallback = heuristic_name.split_whitespace().count() >= 6;
    if !is_truncation_fallback {
        let final_type = apply_type_override(caller_type, &heuristic_type);
        return (heuristic_name, final_type);
    }

    // No NER model configured: the LLM tier is off, and the heuristic name
    // is the designed result, not a fallback.
    if model.trim().is_empty() {
        let final_type = apply_type_override(caller_type, &heuristic_type);
        return (heuristic_name, final_type);
    }

    // Tier 3: LLM extraction (heuristic failed — got a sentence fragment)
    match llm_extract_entity(http, ollama_base_url, model, content).await {
        Ok((name, extracted_type)) => {
            note_ner_llm_outcome(model, ollama_base_url, None);
            let final_type = apply_type_override(caller_type, &extracted_type);
            tracing::debug!(name = %name, extracted_type, final_type, "LLM entity extraction succeeded");
            (name, final_type)
        }
        Err(e) => {
            // Designed fallback: ingest keeps the heuristic name. Observable:
            // the outage's start and end are logged (see note_ner_llm_outcome).
            note_ner_llm_outcome(model, ollama_base_url, Some(&e));
            let final_type = apply_type_override(caller_type, &heuristic_type);
            (heuristic_name, final_type)
        }
    }
}

/// Models whose last NER call failed. Keyed by model so one configured
/// model's outage is one episode; capped because models come from config.
/// Lock-free: the success path is a load and a lookup, no allocation.
static NER_LLM_FAILING: std::sync::LazyLock<arc_swap::ArcSwap<std::collections::BTreeSet<String>>> =
    std::sync::LazyLock::new(|| arc_swap::ArcSwap::from_pointee(std::collections::BTreeSet::new()));
const NER_LLM_FAILING_CAP: usize = 64;

/// Report the edges of an NER LLM outage: one WARN when calls start
/// failing, one INFO when they recover, nothing for each call in between.
/// `rcu` returns the set it replaced, so exactly one racing caller sees
/// each transition. Past the cap a failing model is not remembered, so it
/// warns on every call: noisy, never silent.
fn note_ner_llm_outcome(model: &str, base_url: &str, error: Option<&anyhow::Error>) {
    let was_failing = NER_LLM_FAILING.load().contains(model);
    match error {
        Some(error) if !was_failing => {
            let previous = NER_LLM_FAILING.rcu(|set| {
                let mut next = (**set).clone();
                if next.len() < NER_LLM_FAILING_CAP {
                    next.insert(model.to_string());
                }
                next
            });
            if !previous.contains(model) {
                tracing::warn!(
                    error = "ner_llm_unreachable",
                    model,
                    base_url,
                    cause = %error,
                    "entity-extraction LLM is configured but failing; ingest uses heuristic \
                     entity names until it recovers"
                );
            }
        }
        None if was_failing => {
            let previous = NER_LLM_FAILING.rcu(|set| {
                let mut next = (**set).clone();
                next.remove(model);
                next
            });
            if previous.contains(model) {
                tracing::info!(
                    event = "ner_llm_recovered",
                    model,
                    base_url,
                    "entity-extraction LLM recovered"
                );
            }
        }
        _ => {}
    }
}

/// Classify an entity using heuristics first, falling back to LLM for
/// ambiguous ("concept") cases. With no NER model configured the LLM tier
/// is off and the heuristic answer stands.
pub async fn classify_entity(
    http: &reqwest::Client,
    ollama_base_url: &str,
    model: &str,
    entity_name: &str,
    context: &str,
) -> String {
    let heuristic = crate::smart_ingest::infer_entity_type(entity_name);
    if heuristic != "concept" || model.trim().is_empty() {
        return heuristic.to_string();
    }

    // Heuristic was uncertain — ask the LLM.
    llm_classify_entity(http, ollama_base_url, model, entity_name, context).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_types_are_lowercase() {
        for t in VALID_TYPES {
            assert_eq!(*t, t.to_lowercase(), "type must be lowercase");
        }
    }

    #[test]
    fn valid_types_contains_expected_set() {
        assert!(VALID_TYPES.contains(&"person"));
        assert!(VALID_TYPES.contains(&"organization"));
        assert!(VALID_TYPES.contains(&"tool"));
        assert!(VALID_TYPES.contains(&"project"));
        assert!(VALID_TYPES.contains(&"place"));
        assert!(VALID_TYPES.contains(&"event"));
        assert!(VALID_TYPES.contains(&"concept"));
        assert_eq!(VALID_TYPES.len(), 7);
    }

    #[test]
    fn heuristic_shortcuts_known_types() {
        // classify_entity is async but the heuristic path doesn't need the LLM.
        // We test the heuristic directly.
        assert_ne!(crate::smart_ingest::infer_entity_type("Docker"), "concept");
        assert_ne!(
            crate::smart_ingest::infer_entity_type("Grace Hopper"),
            "concept"
        );
        assert_ne!(crate::smart_ingest::infer_entity_type("AWS"), "concept");
    }

    #[test]
    fn heuristic_shortcut_returns_tool_for_known_tool() {
        assert_eq!(crate::smart_ingest::infer_entity_type("Docker"), "tool");
        assert_eq!(crate::smart_ingest::infer_entity_type("Kubernetes"), "tool");
    }

    #[test]
    fn heuristic_shortcut_returns_person_for_name() {
        assert_eq!(
            crate::smart_ingest::infer_entity_type("Alice Smith"),
            "person"
        );
    }

    #[test]
    fn heuristic_shortcut_returns_org_for_acronym() {
        assert_eq!(
            crate::smart_ingest::infer_entity_type("NASA"),
            "organization"
        );
    }

    #[test]
    fn heuristic_returns_concept_for_ambiguous() {
        // "Memory Lifecycle" is not a known tool, org, or person
        assert_eq!(
            crate::smart_ingest::infer_entity_type("Memory Lifecycle"),
            "concept"
        );
    }

    #[tokio::test]
    async fn classify_entity_uses_heuristic_for_known_tool() {
        let http = reqwest::Client::new();
        // classify_entity should short-circuit on heuristic — no LLM call needed
        let result =
            classify_entity(&http, "http://invalid:99999", "fake-model", "Docker", "").await;
        assert_eq!(result, "tool");
    }

    #[tokio::test]
    async fn classify_entity_uses_heuristic_for_person() {
        let http = reqwest::Client::new();
        let result = classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Grace Hopper",
            "",
        )
        .await;
        assert_eq!(result, "person");
    }

    #[tokio::test]
    async fn classify_entity_uses_heuristic_for_org_acronym() {
        let http = reqwest::Client::new();
        let result = classify_entity(&http, "http://invalid:99999", "fake-model", "IBM", "").await;
        assert_eq!(result, "organization");
    }

    #[tokio::test]
    async fn classify_entity_uses_heuristic_for_org_suffix() {
        let http = reqwest::Client::new();
        let result = classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Mozilla Foundation",
            "",
        )
        .await;
        assert_eq!(result, "organization");
    }

    #[tokio::test]
    async fn classify_entity_falls_back_for_concept() {
        // "Dream Consolidation" is a concept — heuristic returns "concept",
        // so it tries LLM, which fails (invalid URL), then falls back to heuristic again.
        let http = reqwest::Client::new();
        let result = classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Dream Consolidation",
            "",
        )
        .await;
        // LLM fails, fallback to heuristic which returns "concept"
        assert_eq!(result, "concept");
    }

    #[tokio::test]
    async fn llm_classify_entity_falls_back_on_network_error() {
        let http = reqwest::Client::new();
        let result = llm_classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "SomeEntity",
            "some context",
        )
        .await;
        // Should fall back to heuristic result, not panic
        assert!(!result.is_empty());
    }

    /// Test parsing logic: extract valid type from response containing "person"
    #[test]
    fn extract_valid_type_from_raw_response() {
        let raw = "person";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "person");
    }

    /// Test parsing logic: response with extra whitespace/text
    #[test]
    fn extract_valid_type_from_noisy_response() {
        let raw = "the entity is a tool for developers";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "tool");
    }

    /// Test parsing logic: response with multiple types picks the first match
    #[test]
    fn extract_first_valid_type_from_multi_type_response() {
        // "person" comes before "organization" in VALID_TYPES
        let raw = "person or organization";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "person");
    }

    /// Test parsing logic: garbage response falls back to concept
    #[test]
    fn garbage_response_falls_back_to_concept() {
        let raw = "xyz123 not a real type";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "concept");
    }

    /// Test parsing logic: empty response falls back to concept
    #[test]
    fn empty_response_falls_back_to_concept() {
        let raw = "";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "concept");
    }

    /// Test parsing logic: response with only whitespace falls back to concept
    #[test]
    fn whitespace_response_falls_back_to_concept() {
        let raw = "   \n\t  ";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "concept");
    }

    /// Test that "event" is correctly extracted
    #[test]
    fn extract_event_type() {
        let raw = "event";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "event");
    }

    /// Test that "place" is correctly extracted
    #[test]
    fn extract_place_type() {
        let raw = "this is a place";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "place");
    }

    /// Test that "project" is correctly extracted
    #[test]
    fn extract_project_type() {
        let raw = "project";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "project");
    }

    /// Test that "organization" is correctly extracted
    #[test]
    fn extract_organization_type() {
        let raw = "organization";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "organization");
    }

    /// Response with uppercase type still matches after lowercasing
    #[test]
    fn uppercase_response_handled_by_lowercase_conversion() {
        // Simulating what llm_classify_inner does: raw = parsed.response.trim().to_lowercase()
        let raw = "TOOL".to_lowercase();
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "tool");
    }

    /// Response with mixed case and extra text
    #[test]
    fn mixed_case_response_with_extra_text() {
        let raw = "I think it is a Person".to_lowercase();
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "person");
    }

    /// Deserialization of OllamaGenerateResponse
    #[test]
    fn deserialize_ollama_response() {
        let json = r#"{"response": "  tool\n"}"#;
        let parsed: OllamaGenerateResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.response.trim(), "tool");
    }

    /// Deserialization of OllamaGenerateResponse with empty response
    #[test]
    fn deserialize_ollama_response_empty() {
        let json = r#"{"response": ""}"#;
        let parsed: OllamaGenerateResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.response, "");
    }

    /// Prompt construction: context line is empty when context is empty
    #[test]
    fn context_line_empty_when_no_context() {
        let context = "";
        let context_line = if context.is_empty() {
            String::new()
        } else {
            format!("\nContext: {context}")
        };
        assert_eq!(context_line, "");
    }

    /// Prompt construction: context line included when context is non-empty
    #[test]
    fn context_line_included_when_context_provided() {
        let context = "used in a Rust project";
        let context_line = if context.is_empty() {
            String::new()
        } else {
            format!("\nContext: {context}")
        };
        assert_eq!(context_line, "\nContext: used in a Rust project");
    }

    /// classify_entity heuristic path for person with common name
    #[tokio::test]
    async fn classify_entity_heuristic_common_name_person() {
        let http = reqwest::Client::new();
        let result = classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Alice Johnson",
            "",
        )
        .await;
        assert_eq!(result, "person");
    }

    /// classify_entity heuristic path for known tool
    #[tokio::test]
    async fn classify_entity_heuristic_redis_tool() {
        let http = reqwest::Client::new();
        let result =
            classify_entity(&http, "http://invalid:99999", "fake-model", "Redis", "").await;
        assert_eq!(result, "tool");
    }

    /// classify_entity heuristic path for org suffix
    #[tokio::test]
    async fn classify_entity_heuristic_org_university() {
        let http = reqwest::Client::new();
        let result = classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Stanford University",
            "",
        )
        .await;
        assert_eq!(result, "organization");
    }

    /// llm_classify_entity fallback returns non-empty for ambiguous entity
    #[tokio::test]
    async fn llm_classify_fallback_returns_heuristic_for_ambiguous() {
        let http = reqwest::Client::new();
        let result = llm_classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Memory Lifecycle",
            "",
        )
        .await;
        // Falls back to heuristic, which returns "concept"
        assert_eq!(result, "concept");
    }

    /// llm_classify_entity fallback for a known tool still returns "tool"
    #[tokio::test]
    async fn llm_classify_fallback_returns_tool_for_known() {
        let http = reqwest::Client::new();
        let result = llm_classify_entity(
            &http,
            "http://invalid:99999",
            "fake-model",
            "Kubernetes",
            "container orchestration",
        )
        .await;
        // LLM fails (invalid URL), falls back to heuristic which returns "tool"
        assert_eq!(result, "tool");
    }

    /// Response containing "concept" embedded in another word still matches
    #[test]
    fn response_with_concept_substring() {
        // "concept" appears as a standalone word
        let raw = "the concept is";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        // "person" comes first in VALID_TYPES but isn't present
        assert_eq!(classified, "concept");
    }

    /// VALID_TYPES does not contain duplicates
    #[test]
    fn valid_types_no_duplicates() {
        let mut seen = std::collections::HashSet::new();
        for t in VALID_TYPES {
            assert!(seen.insert(*t), "duplicate type found: {t}");
        }
    }

    /// Response with "place" surrounded by text
    #[test]
    fn extract_place_from_sentence() {
        let raw = "this entity refers to a place on the map";
        let classified = VALID_TYPES
            .iter()
            .find(|&&t| raw.contains(t))
            .copied()
            .unwrap_or("concept");
        assert_eq!(classified, "place");
    }

    // --- parse_extraction_response tests ---

    #[test]
    fn parse_llm_json_response_extracts_name_and_type() {
        let json = r#"{"name": "Grace Hopper", "type": "person"}"#;
        let (name, etype) = parse_extraction_response(json);
        assert_eq!(name, "Grace Hopper");
        assert_eq!(etype, "person");
    }

    #[test]
    fn parse_llm_json_response_garbage_returns_none() {
        let (name, etype) = parse_extraction_response("not json at all");
        assert!(name.is_empty());
        assert_eq!(etype, "concept");
    }

    #[test]
    fn parse_llm_json_response_missing_name_returns_empty() {
        let json = r#"{"type": "person"}"#;
        let (name, etype) = parse_extraction_response(json);
        assert!(name.is_empty());
        assert_eq!(etype, "person");
    }

    #[test]
    fn parse_llm_json_embedded_in_text() {
        let raw = "Here is the result: {\"name\": \"Docker\", \"type\": \"tool\"} hope that helps";
        let (name, etype) = parse_extraction_response(raw);
        assert_eq!(name, "Docker");
        assert_eq!(etype, "tool");
    }

    // --- heuristic_extract_entity tests ---

    #[test]
    fn heuristic_extraction_finds_capitalized_entity() {
        // Note: extract_entity_candidates skips position-0 words (sentence starters),
        // so we prefix with a lowercase word to push named entities past index 0.
        let (name, etype) =
            heuristic_extract_entity("the developer Grace Hopper built Ferrosa from scratch");
        assert_eq!(name, "Grace Hopper");
        assert_eq!(etype, "person");
    }

    #[test]
    fn heuristic_extraction_falls_back_to_truncation() {
        let (name, etype) =
            heuristic_extract_entity("everything is lowercase no entities here at all today");
        assert_eq!(name, "everything is lowercase no entities here at all");
        assert_eq!(etype, "concept");
    }

    // --- apply_type_override tests ---

    #[test]
    fn type_override_only_for_concept() {
        assert_eq!(apply_type_override("concept", "person"), "person");
        assert_eq!(apply_type_override("person", "tool"), "person");
        assert_eq!(apply_type_override("org", "concept"), "org");
    }

    // --- extract_entity_from_content tests ---

    #[tokio::test]
    async fn extract_entity_from_content_uses_heuristic_when_llm_down() {
        let http = reqwest::Client::new();
        let (name, etype) = extract_entity_from_content(
            &http,
            "http://invalid:99999",
            "fake-model",
            "The project called Docker is widely used",
            "concept",
        )
        .await;
        assert_eq!(name, "Docker");
        assert_eq!(etype, "tool");
    }

    // --- rank_candidates / candidate_score tests ---

    #[test]
    fn heuristic_prefers_multi_word_over_single_word() {
        let (name, _) = heuristic_extract_entity("Storage design by Grace Hopper is excellent");
        assert_eq!(name, "Grace Hopper");
    }

    #[test]
    fn heuristic_prefers_typed_over_concept() {
        let (name, etype) = heuristic_extract_entity("Original design uses Docker containers");
        assert_eq!(name, "Docker");
        assert_eq!(etype, "tool");
    }

    #[test]
    fn rank_candidates_empty_returns_none() {
        assert!(rank_candidates(vec![]).is_none());
    }

    #[test]
    fn rank_candidates_single_returns_it() {
        let result = rank_candidates(vec![("Foo".into(), "concept".into())]);
        assert_eq!(result, Some(("Foo".into(), "concept".into())));
    }

    #[test]
    fn truncate_for_prompt_short_content() {
        let short = "Grace Hopper built Ferrosa";
        assert_eq!(truncate_for_prompt(short, 500), short);
    }

    #[test]
    fn truncate_for_prompt_long_content() {
        let long = "word ".repeat(200); // 1000 chars
        let result = truncate_for_prompt(&long, 500);
        assert!(result.len() <= 504); // 500 + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn truncate_for_prompt_cuts_between_characters() {
        // Two bytes each and no space, so byte 5 is inside a character.
        assert_eq!(truncate_for_prompt("ééééé", 5), "éé...");
        assert_eq!(truncate_for_prompt("ab ééééé", 6), "ab...");
    }

    #[test]
    fn truncate_for_prompt_breaks_at_word_boundary() {
        let text = "hello world this is a test of truncation";
        let result = truncate_for_prompt(text, 15);
        // Should break at word boundary, not mid-word
        assert_eq!(result, "hello world...");
    }

    /// Content whose heuristic name is the 8-word truncation fallback, so
    /// extraction reaches the LLM tier.
    const FRAGMENT: &str = "the quick brown fox jumps over the lazy dog again and again";

    /// A local endpoint that counts requests and answers each with `reply`.
    async fn endpoint(
        reply: &'static str,
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = calls.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = vec![0u8; 16 * 1024];
                let _read = stream.read(&mut buf).await;
                let _sent = stream.write_all(reply.as_bytes()).await;
            }
        });
        (url, calls)
    }

    /// An address nothing listens on: bind, read the port, drop the socket.
    async fn refused_url() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        url
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<(tracing::Level, String)>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Captured {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct Text(String);
            impl tracing::field::Visit for Text {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    self.0.push_str(&format!(" {}={value:?}", field.name()));
                }
            }
            let mut text = Text(String::new());
            event.record(&mut text);
            self.0
                .lock()
                .unwrap()
                .push((*event.metadata().level(), text.0));
        }
    }

    impl Captured {
        fn at(&self, level: tracing::Level, needle: &str) -> usize {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|(l, text)| *l == level && text.contains(needle))
                .count()
        }
    }

    #[tokio::test]
    async fn an_empty_ner_model_means_off_and_makes_no_llm_call() {
        let (url, calls) =
            endpoint("HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n").await;
        let http = reqwest::Client::new();
        let (name, _) = extract_entity_from_content(&http, &url, "", FRAGMENT, "note").await;
        assert_eq!(name, heuristic_extract_entity(FRAGMENT).0);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an unconfigured NER model must not be called"
        );
    }

    /// RED before the fix: the failure was logged at debug only, so an
    /// operator saw nothing while every ingest fell back to the heuristic.
    #[tokio::test]
    async fn an_unreachable_ner_model_is_reported_on_its_edges_not_silently() {
        use tracing_subscriber::layer::SubscriberExt;
        let captured = Captured::default();
        let _guard =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(captured.clone()));
        let http = reqwest::Client::new();
        let refused = refused_url().await;
        let ok_reply = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 55\r\n\r\n\
                        {\"response\":\"{\\\"name\\\":\\\"Priya\\\",\\\"type\\\":\\\"person\\\"}\"}";
        let (ok_url, _) = endpoint(ok_reply).await;

        let (name, _) =
            extract_entity_from_content(&http, &refused, "edge-test-model", FRAGMENT, "note").await;
        assert_eq!(
            name,
            heuristic_extract_entity(FRAGMENT).0,
            "fallback keeps ingest working"
        );
        assert_eq!(captured.at(tracing::Level::WARN, "ner_llm_unreachable"), 1);

        extract_entity_from_content(&http, &refused, "edge-test-model", FRAGMENT, "note").await;
        assert_eq!(
            captured.at(tracing::Level::WARN, "ner_llm_unreachable"),
            1,
            "a standing outage is reported once, not per ingest"
        );

        let (name, _) =
            extract_entity_from_content(&http, &ok_url, "edge-test-model", FRAGMENT, "note").await;
        assert_eq!(name, "Priya");
        assert_eq!(captured.at(tracing::Level::INFO, "ner_llm_recovered"), 1);

        extract_entity_from_content(&http, &refused, "edge-test-model", FRAGMENT, "note").await;
        assert_eq!(
            captured.at(tracing::Level::WARN, "ner_llm_unreachable"),
            2,
            "a new outage after recovery is a new edge"
        );
    }
}

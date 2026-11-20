//! `fmem get <id>`: fetch one item by the id `fmem search` printed.
//!
//! The server resolves the id to its table and partition; this CLI sends the id
//! and nothing else. Session and tenant are the server's to know — the tenant
//! comes from this CLI's configured credentials, never from an argument.

/// Parse the `fmem get` operand. `default` is named explicitly because it was
/// this command's only operand before item fetch took the name: an old script
/// running `fmem get default` gets a pointer to where that moved, not a UUID
/// parse error.
///
/// An item id is a UUID, or a board task id (`t_…`) for task hits.
pub fn parse_item_id(raw: &str) -> Result<String, String> {
    if raw == "default" {
        return Err(
            "`fmem get default` moved to `fmem config get default`; `fmem get` now fetches \
             an item by the id `fmem search` prints"
                .to_owned(),
        );
    }
    if is_board_task_id(raw) {
        return Ok(raw.to_owned());
    }
    uuid::Uuid::parse_str(raw)
        .map(|id| id.to_string())
        .map_err(|error| {
            format!(
                "{raw:?} is not an item id (a UUID, or a t_… task id, from `fmem search`): {error}"
            )
        })
}

/// The board's id shape, `t_` then letters and digits. Mirrors the server's
/// `task_board_search::is_board_task_id`; this crate does not link the server.
fn is_board_task_id(raw: &str) -> bool {
    raw.strip_prefix("t_")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
}

/// Call the server's `get` tool.
pub async fn run_get(
    client: &crate::mcp::McpClient,
    id: &str,
) -> Result<serde_json::Value, crate::mcp::McpError> {
    client
        .call_tool("get", serde_json::json!({ "id": id }))
        .await
}

/// Render a `get` payload for a terminal: the identifying fields, then the
/// content in full. A payload without `item_kind` or `item` is an error, not an
/// empty rendering — it means the server is not the one this CLI speaks to.
pub fn render_text(payload: &serde_json::Value) -> Result<String, String> {
    let kind = payload
        .get("item_kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("the server's `get` reply has no item_kind: {payload}"))?;
    let item = payload
        .get("item")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("the server's `get` reply has no item: {payload}"))?;
    let id = payload
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("the server's `get` reply has no id: {payload}"))?;

    let (header, body): (&[&str], &str) = match kind {
        "entity" => (
            &["entity_name", "entity_type", "tags", "description"],
            "context_snippet",
        ),
        "document_chunk" => (
            &["title", "section_path", "ordinal", "document_id"],
            "content",
        ),
        "context_segment" => (
            &["conversation_id", "start_turn", "end_turn"],
            "segment_text",
        ),
        "fold" => (&["depth", "status", "token_count"], "raw_trajectory"),
        "scene" => (&["member_ids"], "summary"),
        "foresight" => (&["valid_from", "valid_until"], "content"),
        "profile" => (&["scene_count", "updated_at"], "summary"),
        "task" => (
            &[
                "title",
                "status",
                "priority",
                "assignee",
                "created_by",
                "summary",
                "result",
            ],
            "body",
        ),
        other => {
            return Err(format!(
                "the server returned an unknown item_kind {other:?}"
            ));
        }
    };

    let mut out = format!("{kind} {id}\n");
    for field in header {
        if let Some(value) = item.get(*field).filter(|v| !v.is_null()) {
            out.push_str(&format!("  {field}: {}\n", scalar(value)));
        }
    }
    if let Some(properties) = item
        .get("properties")
        .filter(|v| v.as_object().is_some_and(|o| !o.is_empty()))
    {
        out.push_str(&format!(
            "  properties: {}\n",
            serde_json::to_string_pretty(properties).unwrap_or_else(|_| properties.to_string())
        ));
    }
    let content = item
        .get(body)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("the {kind} has no {body} field: {payload}"))?;
    out.push('\n');
    out.push_str(content);
    if !content.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// A value as one line: strings bare, everything else as JSON.
fn scalar(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_get_default_points_at_its_new_home() {
        let error = parse_item_id("default").unwrap_err();
        assert!(error.contains("fmem config get default"), "{error}");
    }

    #[test]
    fn a_board_task_id_is_an_item_id() {
        assert_eq!(parse_item_id("t_582ec2f5").unwrap(), "t_582ec2f5");
    }

    #[test]
    fn a_task_renders_its_body_after_its_identity() {
        let payload = serde_json::json!({
            "id": "t_582ec2f5",
            "item_kind": "task",
            "item": {
                "task_id": "t_582ec2f5",
                "title": "remove session_id from tool schemas",
                "status": "triage",
                "priority": 60,
                "assignee": null,
                "body": "67 schemas still declare session_id."
            }
        });
        let text = render_text(&payload).unwrap();
        assert!(text.starts_with("task t_582ec2f5\n"), "{text}");
        assert!(
            text.contains("  title: remove session_id from tool schemas\n"),
            "{text}"
        );
        assert!(
            !text.contains("assignee"),
            "null fields are omitted: {text}"
        );
        assert!(
            text.ends_with("\n67 schemas still declare session_id.\n"),
            "{text}"
        );
    }

    #[test]
    fn a_non_uuid_operand_is_refused_by_name() {
        let error = parse_item_id("rust").unwrap_err();
        assert!(error.contains("\"rust\" is not an item id"), "{error}");
    }

    #[test]
    fn entity_renders_its_full_content_after_its_identity() {
        let payload = serde_json::json!({
            "id": "00c1aaf4-45e4-5f19-af5e-3a66000d4cf8",
            "item_kind": "entity",
            "item": {
                "entity_name": "Programming Rust",
                "entity_type": "book",
                "tags": ["rust"],
                "description": null,
                "properties": { "edition": 2 },
                "context_snippet": "Ownership moves values; borrows lend them."
            }
        });
        let text = render_text(&payload).unwrap();
        assert_eq!(
            text,
            "entity 00c1aaf4-45e4-5f19-af5e-3a66000d4cf8\n\
             \x20 entity_name: Programming Rust\n\
             \x20 entity_type: book\n\
             \x20 tags: [\"rust\"]\n\
             \x20 properties: {\n  \"edition\": 2\n}\n\
             \nOwnership moves values; borrows lend them.\n"
        );
    }

    #[test]
    fn a_reply_without_content_is_an_error_not_a_blank_item() {
        let payload = serde_json::json!({
            "id": "x", "item_kind": "document_chunk", "item": { "title": "T" }
        });
        let error = render_text(&payload).unwrap_err();
        assert!(error.contains("has no content field"), "{error}");
    }
}

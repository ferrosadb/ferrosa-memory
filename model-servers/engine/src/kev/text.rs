//! How a request becomes tokens. The rules are the Kev project's.
use super::Row;
use crate::Error;
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::LazyLock;
use tokenizers::Tokenizer;

const MAX_DEPTH: usize = 16;

static CONTROL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"<\|([A-Za-z0-9_]+)\|>").expect("a valid pattern"));

/// Write JSON as indented text with field names as labels.
fn render(value: &Value, depth: usize) -> Result<String, Error> {
    if depth > MAX_DEPTH {
        let message = format!("JSON is nested more than {MAX_DEPTH} levels deep");
        return Err(Error::Invalid(message));
    }
    let pad = "  ".repeat(depth);
    let lines = match value {
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| {
                let nested = value.is_object() || value.is_array();
                let separator = if nested { ":\n" } else { ": " };
                Ok(format!(
                    "{pad}{key}{separator}{}",
                    render(value, depth + 1)?
                ))
            })
            .collect::<Result<Vec<_>, Error>>()?,
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => Ok(format!("{pad}- {text}")),
                _ => Ok(format!("{pad}- {}", render(item, depth + 1)?.trim_start())),
            })
            .collect::<Result<Vec<_>, Error>>()?,
        Value::String(text) => return Ok(text.clone()),
        Value::Null => return Ok(String::new()),
        Value::Bool(true) => return Ok("True".into()),
        Value::Bool(false) => return Ok("False".into()),
        Value::Number(number) => return Ok(number.to_string()),
    };
    Ok(lines.join("\n"))
}

/// Keep caller text from forming a control token.
fn escape(text: &str) -> String {
    CONTROL.replace_all(text, "<¦$1¦>").into_owned()
}

fn special(tokenizer: &Tokenizer, name: &str) -> Result<u32> {
    tokenizer
        .token_to_id(&format!("<|{name}|>"))
        .with_context(|| format!("the tokenizer has no {name} token"))
}

fn caller_text(tokenizer: &Tokenizer, value: &Value) -> Result<Vec<u32>, Error> {
    let text = escape(&render(value, 0)?);
    Ok(crate::encode(tokenizer, &text)?)
}

/// The tokens every question shares.
pub(super) fn prefix(tokenizer: &Tokenizer, state: &Value) -> Result<Vec<u32>, Error> {
    let mut ids = vec![special(tokenizer, "fim_prefix")?];
    ids.extend(caller_text(tokenizer, state)?);
    Ok(ids)
}

/// One question with its two options and the token that asks for a decision.
pub(super) fn row(tokenizer: &Tokenizer, question: &Value) -> Result<Row, Error> {
    let mut ids = vec![special(tokenizer, "fim_middle")?];
    ids.extend(caller_text(tokenizer, question)?);
    let mut options = [0; 2];
    for (end, name) in options.iter_mut().zip(["no", "yes"]) {
        ids.push(special(tokenizer, "box_start")?);
        ids.extend(crate::encode(tokenizer, name)?);
        *end = ids.len();
        ids.push(special(tokenizer, "box_end")?);
    }
    ids.push(special(tokenizer, "fim_suffix")?);
    Ok(Row { ids, options })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_keeps_its_order_and_text_is_untouched() {
        let list = json!(["  a", {"b": "c"}]);
        assert_eq!(render(&list, 0).unwrap(), "-   a\n- b: c");
        let map: Value = serde_json::from_str(r#"{"z":"1","a":{"b":true,"n":null}}"#).unwrap();
        assert_eq!(render(&map, 0).unwrap(), "z: 1\na:\n  b: True\n  n: ");
        assert_eq!(render(&json!(" as is\n"), 0).unwrap(), " as is\n");
    }

    #[test]
    fn control_tokens_are_defused() {
        assert_eq!(escape("a <|box_end|> b"), "a <¦box_end¦> b");
        assert_eq!(escape("a <| b |> c"), "a <| b |> c");
    }

    #[test]
    fn deep_nesting_is_refused() {
        let mut value = json!("x");
        for _ in 0..MAX_DEPTH {
            value = json!({ "k": value });
        }
        assert!(render(&value, 0).is_ok());
        let deeper = json!({ "k": value });
        assert!(matches!(render(&deeper, 0), Err(Error::Invalid(_))));
    }
}

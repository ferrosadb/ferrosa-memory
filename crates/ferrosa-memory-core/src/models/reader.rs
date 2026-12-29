//! Text generation over an OpenAI-compatible chat endpoint.
use super::endpoint::Limits;
use super::{Endpoint, ModelError, ModelsConfig};
use serde_json::json;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(120);
const REPLY_BYTES: usize = 64 << 10;
const MAX_TOKENS: u32 = 768;

const PROMPT_BYTES: u64 = 16384;

#[derive(Debug)]
pub struct ReaderClient {
    endpoint: Endpoint,
    reasoning: Option<String>,
    system: Option<String>,
    user: Option<String>,
}

fn refused(reason: String) -> ModelError {
    ModelError::Config {
        role: "reader",
        reason,
    }
}

/// Read one operator prompt. It is read once, so a later edit needs a restart.
fn prompt(setting: &str, path: Option<&Path>) -> Result<Option<String>, ModelError> {
    let Some(path) = path else { return Ok(None) };
    let fail = |why: String| refused(format!("{setting} {}: {why}", path.display()));
    let file = std::fs::File::open(path).map_err(|e| fail(e.to_string()))?;
    let is_file = file.metadata().map_err(|e| fail(e.to_string()))?.is_file();
    if !is_file {
        return Err(fail("not a regular file".into()));
    }
    let mut text = String::new();
    file.take(PROMPT_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| fail(e.to_string()))?;
    if text.trim().is_empty() {
        return Err(fail("the file is empty".into()));
    }
    if text.len() as u64 > PROMPT_BYTES {
        return Err(fail(format!("longer than {PROMPT_BYTES} bytes")));
    }
    if text.contains("<|") {
        return Err(fail("a prompt cannot contain \"<|\"".into()));
    }
    Ok(Some(text))
}

fn user_prompt(path: Option<&Path>) -> Result<Option<String>, ModelError> {
    let user = prompt("reader_user_file", path)?;
    for field in ["{{ question }}", "{{ context }}"] {
        if user.as_ref().is_some_and(|u| u.matches(field).count() != 1) {
            return Err(refused(format!(
                "reader_user_file must contain {field} exactly once"
            )));
        }
    }
    Ok(user)
}

impl ReaderClient {
    pub(super) fn from_config(config: &ModelsConfig) -> Result<Option<Self>, ModelError> {
        let Some(endpoint) = Endpoint::from_config("reader", &config.reader, TIMEOUT)? else {
            for (setting, set) in [
                ("reader_reasoning", config.reader_reasoning.is_some()),
                ("reader_system_file", config.reader_system_file.is_some()),
                ("reader_user_file", config.reader_user_file.is_some()),
            ] {
                if set {
                    return Err(refused(format!("{setting} needs [models.reader] base_url")));
                }
            }
            return Ok(None);
        };
        Ok(Some(Self {
            endpoint,
            reasoning: config.reader_reasoning.clone(),
            system: prompt("reader_system_file", config.reader_system_file.as_deref())?,
            user: user_prompt(config.reader_user_file.as_deref())?,
        }))
    }

    /// The operator's instructions, if `reader_system_file` is set.
    pub fn system(&self) -> Option<&str> {
        self.system.as_deref()
    }

    /// The operator's question template, if `reader_user_file` is set.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The model's whole answer to `user` under `system`.
    ///
    /// # Errors
    ///
    /// The server failed, stopped at its token limit, or sent no text.
    pub async fn generate(&self, system: &str, user: &str) -> Result<String, ModelError> {
        let mut body = json!({
            "model": self.endpoint.model(),
            "temperature": 0,
            "max_tokens": MAX_TOKENS,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        });
        if let Some(effort) = &self.reasoning {
            body["reasoning_effort"] = json!(effort);
        }
        self.endpoint
            .call(
                "/v1/chat/completions",
                &body,
                Limits::bytes(REPLY_BYTES),
                |reply| {
                    let choice = &reply["choices"][0];
                    if choice["finish_reason"] == "length" {
                        return Err(self
                            .endpoint
                            .malformed("the answer was cut off at the token limit"));
                    }
                    choice["message"]["content"]
                        .as_str()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned)
                        .ok_or_else(|| self.endpoint.malformed("no message content"))
                },
            )
            .await
    }
}

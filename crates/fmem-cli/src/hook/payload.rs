//! The harness payload, and the one session identity (ADR-001 §2, §5).
//!
//! Standard input is the harness's own JSON, unmodified. Fields that are present
//! are used; a missing field degrades **one** extracted fact and never the whole
//! invocation (§2's closing sentence). So this module reads the payload field by
//! field, with `Option` at each step, and never fails an invocation because a
//! field the harness did not send is absent.
//!
//! # The identity
//!
//! §5.1: there is no join between an fmem session and an app session because there
//! is no second identity. The session UUID is derived, not looked up:
//!
//! ```text
//! uuid5(NAMESPACE_URL,
//!       "ferrosa-memory:agent-session:v1:{harness}:{cwd}:{external}")
//! ```
//!
//! `external` is the harness's own session id. The value computed here is the same
//! one the memory surface already sends in `shell_memory_item`, which is what makes
//! a Resume row and a memory row for one session agree rather than merely resemble
//! each other.
//!
//! The Python implementation of this derivation is deleted in the change that lands
//! the Rust one (§5.1, *Consequences*): while both exist, a divergence is one
//! session silently split into two. [`session_uuid`] below is the Rust one, and
//! `tests::the_derivation_matches_the_python_reference` pins it to a literal.

use serde_json::Value;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use super::vocab::Harness;

/// The namespace family both derivations share. Changing this string renames every
/// session in the product, so it is a constant with the version inside it.
const SESSION_KEY_PREFIX: &str = "ferrosa-memory:agent-session:v1";

/// The share-sheet family (§5.3 case 5), which keys on the machine and the capture
/// rather than on a harness session.
const CAPTURE_KEY_PREFIX: &str = "ferrosa-memory:captured-session:v1";

/// The harness payload, as far as anything here reads it.
///
/// Deliberately not a struct of required fields: §2 says a missing field degrades
/// one fact. Every accessor is therefore an `Option` and the caller decides what a
/// given event needs.
#[derive(Debug, Clone)]
pub struct Payload {
    /// The raw object, kept so a caller can read a field this build predates
    /// without a second parse.
    raw: Value,
}

impl Payload {
    /// Parse standard input. A body that is not a JSON object is an error the
    /// caller reports once, on stderr — §Failure semantics: "unreadable payload".
    pub fn parse(input: &str) -> Result<Self, String> {
        let raw: Value = serde_json::from_str(input)
            .map_err(|error| format!("the payload is not JSON: {error}"))?;
        if !raw.is_object() {
            return Err("the payload is not a JSON object".to_owned());
        }
        Ok(Self { raw })
    }

    /// Wrap an already-built object (the tests, and `fmem notify`).
    #[must_use]
    pub fn from_value(raw: Value) -> Self {
        Self { raw }
    }

    #[must_use]
    pub fn raw(&self) -> &Value {
        &self.raw
    }

    /// A string field, trimmed, treating `""` as absent.
    ///
    /// The empty-string rule matters for `transcript_path`: alter-zero sends an
    /// explicit `null` when there is no rollout, but a harness that sends `""`
    /// means the same thing, and `Path::new("")` is a path that exists on disk as
    /// the current directory — which would make every turn look like it had a
    /// transcript.
    #[must_use]
    pub fn text(&self, key: &str) -> Option<&str> {
        self.raw
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// `hook_event_name`, the native event the harness called us for.
    #[must_use]
    pub fn event(&self) -> Option<&str> {
        self.text("hook_event_name")
    }

    /// The harness's own session id.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.text("session_id")
    }

    /// The working directory, which §1.5 requires to be non-absent: the payload's
    /// `cwd`, else the hook process's own directory.
    #[must_use]
    pub fn cwd(&self) -> PathBuf {
        self.text("cwd")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }

    /// The transcript, when the harness exposes one. `null` and absent are the
    /// same answer (Hermes sends neither).
    #[must_use]
    pub fn transcript_path(&self) -> Option<PathBuf> {
        self.text("transcript_path").map(PathBuf::from)
    }

    /// The reply text a `turn-end` carries. §2.4 rung 2's whole input:
    ///
    /// - `last_assistant_message` — Claude Code's field, and alter-zero's.
    /// - `extra.assistant_response` — Hermes' `post_llm_call` shape.
    #[must_use]
    pub fn last_assistant_message(&self) -> Option<&str> {
        self.text("last_assistant_message").or_else(|| {
            self.raw
                .get("extra")
                .and_then(|extra| extra.get("assistant_response"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    }

    /// The submitted prompt, for `prompt-submit`: `prompt` (Claude Code, Codex), then
    /// the other names the Python hook read, then Hermes' `extra.user_message`.
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        ["prompt", "user_prompt", "user_message", "message"]
            .iter()
            .find_map(|key| self.text(key))
            .or_else(|| {
                let extra = self.raw.get("extra")?;
                ["user_message", "prompt", "message"]
                    .iter()
                    .find_map(|key| {
                        extra
                            .get(*key)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                    })
            })
    }

    /// The error text a `StopFailure` carries, which is also its matcher.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.text("error")
    }

    /// Whether this payload is a **subagent**'s, which is how a harness
    /// distinguishes the two (Claude Code's rule: presence of `agent_id`).
    #[must_use]
    pub fn agent_id(&self) -> Option<&str> {
        self.text("agent_id")
    }
}

/// The fmem session UUID for a hook invocation (§5.1).
///
/// `external` is the harness's own session id verbatim. `cwd` is the absolute
/// working directory the harness reports.
#[must_use]
pub fn session_uuid(harness: Harness, cwd: &Path, external: &str) -> Uuid {
    let key = format!(
        "{SESSION_KEY_PREFIX}:{harness}:{}:{external}",
        cwd.display()
    );
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

/// The fmem session UUID for a share-sheet capture (§5.3 case 5, D044).
///
/// Deterministic so a capture drained twice lands on one session without an
/// allocation table.
#[must_use]
pub fn capture_session_uuid(machine_id: &str, capture_id: &str) -> Uuid {
    let key = format!("{CAPTURE_KEY_PREFIX}:{machine_id}:{capture_id}");
    Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes())
}

/// The cursor's per-session file key (§3.1): the first 32 hex characters of
/// `sha256(<native session id>)`.
///
/// A digest rather than the id itself because the id is harness-supplied text that
/// may contain `/`, `..`, or exceed a filename's length — a digest cannot escape the
/// cursor directory. The verbatim id is stored *inside* the file, which is what
/// makes a collision detectable instead of silently merged.
#[must_use]
pub fn session_key(native_session_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(native_session_id.as_bytes());
    hex::encode(digest)[..32].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(json: Value) -> Payload {
        Payload::from_value(json)
    }

    #[test]
    fn the_derivation_matches_the_python_reference() {
        // The Python hook derives
        //   uuid5(NAMESPACE_URL, f"ferrosa-memory:agent-session:v1:{agent}:{cwd}:{external}")
        // (`scripts/hooks/ferrosa-memory-turn-hook.py:442`). §5.1 deletes that
        // implementation when this one lands, so the two must agree on a literal
        // before the deletion — otherwise the change splits one session into two.
        let literal = "16cba180-ecbe-51fa-a8f5-c6c6b06e79ae";
        let derived = session_uuid(
            Harness::ClaudeCode,
            Path::new("/Users/k/src/project"),
            "abc123",
        );
        // Asserted against the Python output rather than recomputed here: a test
        // that recomputes the same expression proves only that the expression is
        // deterministic.
        assert_eq!(
            derived.to_string(),
            literal,
            "if this moved, regenerate the literal with python3 -c \
             \"import uuid;print(uuid.uuid5(uuid.NAMESPACE_URL,\
             'ferrosa-memory:agent-session:v1:claude-code:/Users/k/src/project:abc123'))\""
        );
    }

    #[test]
    fn alter_zeros_derivation_matches_pythons_too() {
        // Same function, a second harness, so the literal is checked where the
        // harness segment changed and not only where it did not.
        let derived = session_uuid(
            Harness::AlterZero,
            Path::new("/Users/k/src/project"),
            "abc123",
        );
        assert_eq!(derived.to_string(), "2811a869-3eee-5c6c-a199-09b37cb6ef5a");
    }

    #[test]
    fn one_session_derives_one_uuid_whatever_the_callsite() {
        let a = session_uuid(Harness::AlterZero, Path::new("/w"), "s1");
        let b = session_uuid(Harness::AlterZero, Path::new("/w"), "s1");
        assert_eq!(a, b, "two invocations for one session must agree");
    }

    #[test]
    fn the_harness_segment_keeps_two_programs_apart() {
        // §5.2: the harness segment is the only thing separating two harnesses'
        // sessions in one namespace. Borrowing `claude-code` for alter-zero would
        // merge them, which is the argument against the shim.
        let claude = session_uuid(Harness::ClaudeCode, Path::new("/w"), "same");
        let alter = session_uuid(Harness::AlterZero, Path::new("/w"), "same");
        assert_ne!(claude, alter);
    }

    #[test]
    fn a_capture_session_is_deterministic_across_drains() {
        let first = capture_session_uuid("m-1", "c-9");
        let second = capture_session_uuid("m-1", "c-9");
        assert_eq!(first, second, "D044: drained twice, one session");
        assert_ne!(first, capture_session_uuid("m-2", "c-9"));
        assert_ne!(first, capture_session_uuid("m-1", "c-8"));
    }

    #[test]
    fn the_cursor_key_is_32_hex_chars_and_cannot_escape() {
        for hostile in [
            "../../etc/passwd",
            "a/b/c",
            "..",
            &"x".repeat(4096),
            "sess with spaces.json",
        ] {
            let key = session_key(hostile);
            assert_eq!(key.len(), 32, "{hostile:?}");
            assert!(
                key.chars().all(|c| c.is_ascii_hexdigit()),
                "{hostile:?} produced {key}"
            );
            assert!(!key.contains('/') && !key.contains('.'), "{hostile:?}");
        }
    }

    #[test]
    fn a_missing_field_degrades_that_fact_and_not_the_payload() {
        // The rule §2 states, and the reason every accessor is an Option.
        let bare = payload(serde_json::json!({}));
        assert!(bare.session_id().is_none());
        assert!(bare.transcript_path().is_none());
        assert!(bare.last_assistant_message().is_none());
        assert!(bare.event().is_none());
        // cwd falls back to the process's, never to a guess.
        assert!(bare.cwd().is_absolute() || bare.cwd() == Path::new("."));
    }

    #[test]
    fn an_empty_transcript_path_is_absent_not_the_current_directory() {
        // Path::new("") is the cwd and exists, so an untrimmed empty string would
        // make every turn look like it had a transcript.
        let p = payload(serde_json::json!({"transcript_path": ""}));
        assert_eq!(p.transcript_path(), None);
        let n = payload(serde_json::json!({"transcript_path": null}));
        assert_eq!(n.transcript_path(), None);
    }

    #[test]
    fn alter_zeros_reply_text_is_read_from_last_assistant_message() {
        let p = payload(serde_json::json!({
            "hook_event_name": "Stop",
            "last_assistant_message": "Decision: ship it."
        }));
        assert_eq!(p.last_assistant_message(), Some("Decision: ship it."));
    }

    #[test]
    fn hermes_reply_text_is_read_from_extra_assistant_response() {
        // §2.3: Hermes has no transcript, so this field is its only reply text.
        let p = payload(serde_json::json!({
            "hook_event_name": "post_llm_call",
            "extra": {"assistant_response": "Next step: rerun the suite."}
        }));
        assert_eq!(
            p.last_assistant_message(),
            Some("Next step: rerun the suite.")
        );
    }

    #[test]
    fn last_assistant_message_wins_over_the_hermes_shape() {
        let p = payload(serde_json::json!({
            "last_assistant_message": "first",
            "extra": {"assistant_response": "second"}
        }));
        assert_eq!(p.last_assistant_message(), Some("first"));
    }

    #[test]
    fn a_subagent_payload_is_recognised_by_agent_id_presence() {
        let main = payload(serde_json::json!({"session_id": "s"}));
        assert_eq!(main.agent_id(), None);
        let sub = payload(serde_json::json!({"session_id": "s", "agent_id": "a"}));
        assert_eq!(sub.agent_id(), Some("a"));
    }

    #[test]
    fn a_non_object_payload_is_refused_rather_than_read_as_empty() {
        assert!(Payload::parse("[]").is_err());
        assert!(Payload::parse("null").is_err());
        assert!(Payload::parse("not json").is_err());
        assert!(Payload::parse("{}").is_ok());
    }
}

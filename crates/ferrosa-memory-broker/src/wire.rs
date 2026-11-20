//! The broker protocol's messages, names, bounds and framing.
//!
//! Each message is `[u32 big-endian length][JSON]`. The length is checked
//! against [`MAX_FRAME_BYTES`] BEFORE anything is allocated, so a corrupt or
//! hostile length cannot make either side reserve gigabytes. There is no
//! binary body: brokered capabilities carry JSON tool arguments and results,
//! never media.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The protocol both halves speak. A peer offering another is refused.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest frame either side accepts or sends.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

/// Largest serialised tool arguments the broker forwards.
pub const MAX_ARGUMENT_BYTES: usize = 256 * 1024;

/// Largest serialised `input_schema` one descriptor may carry.
pub const MAX_SCHEMA_BYTES: usize = 16 * 1024;

/// Most tools one provider may register.
pub const MAX_TOOLS_PER_PROVIDER: usize = 64;

/// Longest call deadline a descriptor may ask for, in milliseconds.
pub const MAX_TIMEOUT_MS: u64 = 120_000;

/// The deadline of a descriptor that names none, in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Prefix of every signed registration, so a signature made for this protocol
/// cannot be presented as one made for anything else.
pub const SIGNATURE_DOMAIN: &[u8] = b"ferrosa-memory-broker/v1\0";

/// Length of the per-connection challenge.
pub const CHALLENGE_BYTES: usize = 32;

/// One message on a provider connection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// Broker to provider, first: the protocol and a fresh challenge to sign.
    Hello {
        /// Must equal [`PROTOCOL_VERSION`].
        protocol: u32,
        /// [`CHALLENGE_BYTES`] random bytes, base64url without padding.
        challenge: String,
    },
    /// Provider to broker: who it is and what it offers, signed.
    Register {
        /// Must equal [`PROTOCOL_VERSION`].
        protocol: u32,
        /// The provider id; must equal the socket's file stem.
        provider: String,
        /// A [`Registration`] as JSON text. Text, so the signature covers the
        /// exact bytes the broker parses.
        registration: String,
        /// Ed25519 over [`signed_bytes`], base64url without padding.
        signature: String,
    },
    /// Broker to provider: registered, with the names memory exposes.
    Accepted {
        /// Exposed MCP tool names.
        tools: Vec<String>,
    },
    /// Broker to provider: not registered, and why. The connection closes.
    Refused {
        /// Said to the provider, which logs it.
        reason: String,
    },
    /// Broker to provider: a call memory has already decided to make.
    Call {
        /// Monotonic per connection; echoed on the result.
        id: u64,
        /// The descriptor name (not the exposed name).
        tool: String,
        /// The MCP arguments, at most [`MAX_ARGUMENT_BYTES`] serialised.
        arguments: Value,
        /// Who asked, for the provider's audit log. Already authorized.
        caller: CallerInfo,
    },
    /// Provider to broker: what the call produced.
    Result {
        /// The call's id.
        id: u64,
        /// What happened.
        outcome: Outcome,
    },
}

/// What a call produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    /// The tool's answer.
    Ok {
        /// Returned to the MCP caller as the tool result.
        value: Value,
    },
    /// The tool refused or failed.
    Failed {
        /// Returned to the MCP caller as an error result.
        reason: String,
    },
}

/// Who an authorized call is on behalf of, as the provider sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerInfo {
    /// `local` on the stdio endpoint.
    pub kind: String,
    /// The harness profile id, when the endpoint has one.
    pub harness_id: Option<String>,
}

/// What a provider registers: the signed payload of [`Message::Register`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    /// Must equal the message's `provider`.
    pub provider: String,
    /// Every capability offered.
    pub tools: Vec<ToolDescriptor>,
}

/// One capability: an MCP tool and the grant a caller must hold to call it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDescriptor {
    /// `^[a-z][a-z0-9_]{0,39}$`; exposed as `<provider>_<name>`.
    pub name: String,
    /// Shown to the MCP caller.
    pub description: String,
    /// The MCP `inputSchema`: a JSON object.
    pub input_schema: Value,
    /// A word of the public grant vocabulary (`crate::policy::Grant`).
    pub grant: String,
    /// Deadline for one call, 1..=[`MAX_TIMEOUT_MS`]; default
    /// [`DEFAULT_TIMEOUT_MS`].
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

impl ToolDescriptor {
    /// The call deadline this descriptor asks for.
    #[must_use]
    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS))
    }
}

/// Whether `id` is a valid provider id: `^[a-z][a-z0-9]{0,23}$`.
///
/// No underscore, so `<provider>_<tool>` splits at its first `_`.
#[must_use]
pub fn valid_provider_id(id: &str) -> bool {
    let mut chars = id.chars();
    matches!(chars.next(), Some('a'..='z'))
        && id.len() <= 24
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9'))
}

/// Whether `name` is a valid tool name: `^[a-z][a-z0-9_]{0,39}$`.
#[must_use]
pub fn valid_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 40
        && chars.all(|c| matches!(c, 'a'..='z' | '0'..='9' | '_'))
}

/// The MCP name a provider's tool is exposed as.
#[must_use]
pub fn exposed_name(provider: &str, tool: &str) -> String {
    format!("{provider}_{tool}")
}

/// Split an exposed name into (provider, tool), if it has that shape.
#[must_use]
pub fn split_exposed(name: &str) -> Option<(&str, &str)> {
    let (provider, tool) = name.split_once('_')?;
    (valid_provider_id(provider) && valid_tool_name(tool)).then_some((provider, tool))
}

/// Check one descriptor against the shape rules, naming the first it breaks.
pub fn check_descriptor(tool: &ToolDescriptor) -> Result<(), String> {
    if !valid_tool_name(&tool.name) {
        return Err(format!(
            "tool name {:?} is not [a-z][a-z0-9_]{{0,39}}",
            tool.name
        ));
    }
    if !tool.input_schema.is_object() {
        return Err(format!("{}: input_schema is not a JSON object", tool.name));
    }
    let schema_len = serde_json::to_vec(&tool.input_schema)
        .map_err(|error| format!("{}: input_schema: {error}", tool.name))?
        .len();
    if schema_len > MAX_SCHEMA_BYTES {
        return Err(format!(
            "{}: input_schema of {schema_len} bytes exceeds {MAX_SCHEMA_BYTES}",
            tool.name
        ));
    }
    match tool.timeout_ms {
        Some(ms) if ms == 0 || ms > MAX_TIMEOUT_MS => Err(format!(
            "{}: timeout_ms {ms} is outside 1..={MAX_TIMEOUT_MS}",
            tool.name
        )),
        _ => Ok(()),
    }
}

/// The bytes a provider signs: the domain, the challenge, the registration.
#[must_use]
pub fn signed_bytes(challenge: &[u8], registration: &str) -> Vec<u8> {
    let mut bytes =
        Vec::with_capacity(SIGNATURE_DOMAIN.len() + challenge.len() + registration.len());
    bytes.extend_from_slice(SIGNATURE_DOMAIN);
    bytes.extend_from_slice(challenge);
    bytes.extend_from_slice(registration.as_bytes());
    bytes
}

/// base64url without padding, the encoding of every binary field.
#[must_use]
pub fn b64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode a base64url-without-padding field.
pub fn b64_decode(text: &str) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|error| format!("not base64url: {error}"))
}

/// Write one message as one frame.
///
/// One `write_all` of the assembled frame, so a length never reaches the
/// socket without its JSON behind it.
pub async fn write_message(
    out: &mut (impl AsyncWrite + Unpin),
    message: &Message,
) -> io::Result<()> {
    let json = serde_json::to_vec(message).map_err(io::Error::other)?;
    if json.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {} bytes exceeds {MAX_FRAME_BYTES}", json.len()),
        ));
    }
    let length = u32::try_from(json.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame length exceeds u32"))?;
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&json);
    out.write_all(&frame).await?;
    out.flush().await
}

/// Read one frame and parse it.
///
/// `UnexpectedEof` on a clean close before a frame starts; `InvalidData` for
/// an oversized length or JSON that does not parse. Either way the caller
/// closes the connection: a stream that has lost its framing cannot be
/// resynchronised.
///
/// # Cancel Safety
///
/// Not cancel safe: a cancelled read loses the bytes already consumed. Run it
/// in a task of its own, never as a `select!` branch.
pub async fn read_message(input: &mut (impl AsyncRead + Unpin)) -> io::Result<Message> {
    let mut length = [0u8; 4];
    input.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame of {length} bytes exceeds {MAX_FRAME_BYTES}"),
        ));
    }
    let mut json = vec![0u8; length];
    input.read_exact(&mut json).await?;
    serde_json::from_slice(&json).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn round_trip(message: Message) -> Message {
        let mut buffer = Vec::new();
        write_message(&mut buffer, &message).await.expect("write");
        read_message(&mut buffer.as_slice()).await.expect("read")
    }

    #[tokio::test]
    async fn every_message_round_trips() {
        let messages = [
            Message::Hello {
                protocol: PROTOCOL_VERSION,
                challenge: b64_encode(&[7; CHALLENGE_BYTES]),
            },
            Message::Register {
                protocol: PROTOCOL_VERSION,
                provider: "listener".into(),
                registration: "{}".into(),
                signature: "sig".into(),
            },
            Message::Accepted {
                tools: vec!["listener_status".into()],
            },
            Message::Refused {
                reason: "no".into(),
            },
            Message::Call {
                id: 3,
                tool: "status".into(),
                arguments: serde_json::json!({"x": 1}),
                caller: CallerInfo {
                    kind: "local".into(),
                    harness_id: Some("claude-code".into()),
                },
            },
            Message::Result {
                id: 3,
                outcome: Outcome::Ok {
                    value: serde_json::json!({"ok": true}),
                },
            },
            Message::Result {
                id: 4,
                outcome: Outcome::Failed {
                    reason: "broken".into(),
                },
            },
        ];
        for message in messages {
            assert_eq!(round_trip(message.clone()).await, message);
        }
    }

    /// Checked before allocation: a length past the bound is refused without
    /// reading or reserving the bytes it claims.
    #[tokio::test]
    async fn an_oversized_length_is_refused_before_it_is_read() {
        let frame = ((MAX_FRAME_BYTES + 1) as u32).to_be_bytes();
        let error = read_message(&mut frame.as_slice())
            .await
            .expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("exceeds"), "{error}");
    }

    #[tokio::test]
    async fn an_oversized_message_is_refused_on_write() {
        let message = Message::Refused {
            reason: "x".repeat(MAX_FRAME_BYTES),
        };
        let error = write_message(&mut Vec::new(), &message)
            .await
            .expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn json_that_does_not_parse_is_invalid_data() {
        let mut frame = 5u32.to_be_bytes().to_vec();
        frame.extend_from_slice(b"nope!");
        let error = read_message(&mut frame.as_slice())
            .await
            .expect_err("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_closed_stream_reads_as_eof() {
        let error = read_message(&mut [].as_slice()).await.expect_err("eof");
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn names_split_at_the_first_underscore_and_nowhere_else() {
        assert!(valid_provider_id("listener"));
        assert!(valid_provider_id("pool2"));
        for bad in [
            "",
            "Listener",
            "2pool",
            "my_listener",
            "a-b",
            &"a".repeat(25),
        ] {
            assert!(!valid_provider_id(bad), "{bad:?}");
        }
        assert!(valid_tool_name("session_status"));
        for bad in ["", "_x", "Status", "a-b", &"a".repeat(41)] {
            assert!(!valid_tool_name(bad), "{bad:?}");
        }
        assert_eq!(
            exposed_name("listener", "session_status"),
            "listener_session_status"
        );
        assert_eq!(
            split_exposed("listener_session_status"),
            Some(("listener", "session_status"))
        );
        assert_eq!(split_exposed("hybrid_search"), Some(("hybrid", "search")));
        assert_eq!(split_exposed("search"), None);
        assert_eq!(split_exposed("Listener_x"), None);
    }

    fn descriptor() -> ToolDescriptor {
        ToolDescriptor {
            name: "status".into(),
            description: "d".into(),
            input_schema: serde_json::json!({"type": "object"}),
            grant: "observe".into(),
            timeout_ms: None,
        }
    }

    #[test]
    fn a_descriptor_breaking_a_shape_rule_names_the_rule() {
        assert_eq!(check_descriptor(&descriptor()), Ok(()));
        assert_eq!(
            descriptor().timeout().as_millis(),
            u128::from(DEFAULT_TIMEOUT_MS)
        );
        let cases: [(ToolDescriptor, &str); 4] = [
            (
                ToolDescriptor {
                    name: "Bad".into(),
                    ..descriptor()
                },
                "tool name",
            ),
            (
                ToolDescriptor {
                    input_schema: serde_json::json!([]),
                    ..descriptor()
                },
                "not a JSON object",
            ),
            (
                ToolDescriptor {
                    input_schema: serde_json::json!({"d": "x".repeat(MAX_SCHEMA_BYTES)}),
                    ..descriptor()
                },
                "exceeds",
            ),
            (
                ToolDescriptor {
                    timeout_ms: Some(MAX_TIMEOUT_MS + 1),
                    ..descriptor()
                },
                "timeout_ms",
            ),
        ];
        for (tool, says) in cases {
            let error = check_descriptor(&tool).expect_err("refused");
            assert!(error.contains(says), "{error} should say {says}");
        }
        let zero = ToolDescriptor {
            timeout_ms: Some(0),
            ..descriptor()
        };
        assert!(check_descriptor(&zero).is_err());
    }

    #[test]
    fn the_signed_bytes_bind_domain_challenge_and_registration() {
        let a = signed_bytes(&[1; 32], "{\"x\":1}");
        assert!(a.starts_with(SIGNATURE_DOMAIN));
        assert_ne!(a, signed_bytes(&[2; 32], "{\"x\":1}"));
        assert_ne!(a, signed_bytes(&[1; 32], "{\"x\":2}"));
    }
}

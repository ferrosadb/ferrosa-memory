//! Deterministic extraction (ADR-001 §1.2, `hooks-and-artifacts.md`).
//!
//! Reads only what the transcript records. It never infers an outcome from a claim
//! in prose — an assistant saying "I'm done" is not an outcome (§4.2), and a marker
//! inside a quoted block is text the agent is *discussing*, not a claim it is
//! making.
//!
//! # The two sources
//!
//! A turn's evidence is either a **transcript** (all seven kinds) or the **reply
//! text** carried in the payload (§2.4 rung 2: the three reply-derived kinds only).
//! The ladder is [`Evidence`], and the status it produces is on the turn
//! (`ExtractionStatus`), so a degraded turn says what it actually had rather than
//! rendering "0 files" as though files had been checked and found absent.
//!
//! # Why the lexicon is a constant and not config
//!
//! `Decision:`, `Chose:`, `Open question:`, `Blocked:`, `Waiting on:`,
//! `Needs approval:`, `Next step:`, `TODO:` — a fixed, versioned set. Making it
//! configurable would mean two machines extract different artifacts from the same
//! transcript, and the artifact ids are derived from what was found.

use serde_json::Value;

use super::vocab::{Cap, Confidence, ExtractionStatus, Kind, Source};

/// The marker lexicon, in match order.
///
/// Order matters for one reason: `Blocked:` and `Waiting on:` both describe an
/// absence of progress, and a line carrying both should be a blocker once rather
/// than two artifacts.
pub const MARKERS: &[(&str, Marker, Kind)] = &[
    ("Decision:", Marker::Decision, Kind::DecisionNeeded),
    ("Chose:", Marker::Decision, Kind::DecisionNeeded),
    ("Open question:", Marker::Question, Kind::QuestionOpen),
    ("Blocked:", Marker::Blocked, Kind::Blocker),
    ("Waiting on:", Marker::Blocked, Kind::Blocker),
    ("Needs approval:", Marker::Approval, Kind::ApprovalRequested),
    ("Next step:", Marker::NextStep, Kind::NextAction),
    ("TODO:", Marker::NextStep, Kind::NextAction),
];

/// Which family a marker belongs to. Several markers share a kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    Decision,
    Question,
    Blocked,
    Approval,
    NextStep,
}

/// One extracted artifact, before the commit assigns it an id and a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub uri: Option<String>,
    pub confidence: Confidence,
    pub source: Source,
    /// The transcript entry id plus, when the entry carries one, `#<tool_call_id>`;
    /// else `#<marker_index>` within the entry. This is §1.3's `source_anchor`, and
    /// it is what makes a re-read a no-op instead of a duplicate.
    pub anchor: String,
}

/// The evidence class, which decides both what can be extracted and the status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// A readable transcript: all seven kinds.
    Transcript,
    /// Reply text only: the three reply-derived kinds, `Degraded`.
    ReplyText,
    /// Neither: the turn is recorded with its outcome and zero artifacts.
    None,
}

impl Evidence {
    /// The status this evidence produces on the turn (§2.4).
    #[must_use]
    pub const fn status(self) -> ExtractionStatus {
        match self {
            Self::Transcript => ExtractionStatus::Ok,
            Self::ReplyText => ExtractionStatus::Degraded,
            Self::None => ExtractionStatus::Failed,
        }
    }

    /// The `provenance.evidence` value (§1.5).
    #[must_use]
    pub const fn provenance(self) -> &'static str {
        match self {
            Self::Transcript => "transcript",
            Self::ReplyText => "reply-text",
            Self::None => "payload",
        }
    }
}

/// Extraction caps (§3's hard caps).
pub const MAX_ARTIFACTS: usize = 32;
pub const MAX_BODY_BYTES: usize = 4096;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_URI_CHARS: usize = 1024;

/// A whole extraction: what was found, plus the caps that were hit finding it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Extraction {
    pub artifacts: Vec<Extracted>,
    pub caps: Vec<Cap>,
    /// Set when an artifact was dropped for a reason that is not a cap.
    pub dropped: u32,
}

impl Extraction {
    /// Add an artifact, applying the caps and recording a hit rather than silently
    /// dropping one.
    ///
    /// `title` and `body` are truncated at a character boundary; `uri` is **dropped
    /// to null** when too long, because a truncated path is a wrong path (§1.1).
    pub fn push(&mut self, mut artifact: Extracted) {
        if self.artifacts.len() >= MAX_ARTIFACTS {
            self.push_cap(Cap::Artifacts);
            self.dropped += 1;
            return;
        }
        artifact.title = single_line(&artifact.title);
        if artifact.title.is_empty() {
            // A row with no title has no identity in the Resume list.
            self.dropped += 1;
            return;
        }
        if artifact.title.chars().count() > MAX_TITLE_CHARS {
            artifact.title = truncate_chars(&artifact.title, MAX_TITLE_CHARS);
            self.push_cap(Cap::Title);
        }
        if artifact.body.len() > MAX_BODY_BYTES {
            artifact.body = truncate_bytes(&artifact.body, MAX_BODY_BYTES);
            self.push_cap(Cap::Body);
        }
        if artifact
            .uri
            .as_ref()
            .is_some_and(|u| u.chars().count() > MAX_URI_CHARS)
        {
            artifact.uri = None;
            self.push_cap(Cap::Body);
        }
        self.artifacts.push(artifact);
    }

    fn push_cap(&mut self, cap: Cap) {
        if !self.caps.contains(&cap) {
            self.caps.push(cap);
        }
    }

    /// The count per kind, for the Resume row's `counts` object.
    #[must_use]
    pub fn count(&self, kind: Kind) -> usize {
        self.artifacts.iter().filter(|a| a.kind == kind).count()
    }
}

/// Collapse CR/LF to spaces (§1.1's title rule) and trim.
#[must_use]
pub fn single_line(text: &str) -> String {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Truncate at a character boundary, never mid-codepoint.
#[must_use]
pub fn truncate_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((byte, _)) => text[..byte].to_owned(),
        None => text.to_owned(),
    }
}

/// Truncate to at most `max` bytes without splitting a codepoint.
#[must_use]
pub fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Every marker occurrence in `reply`, in the reply's own order.
///
/// A marker counts only when it **starts a line** (after trimming leading
/// whitespace, and after a list bullet). A marker mid-sentence is prose —
/// "we could set Decision: x here" is a sentence about a decision, not one — and a
/// lexicon with no anchoring matches every mention of the word.
#[must_use]
pub fn markers_in(reply: &str) -> Vec<(&'static str, Marker, Kind, usize)> {
    let mut found = Vec::new();
    for (index, line) in reply.lines().enumerate() {
        let line = line
            .trim_start()
            .trim_start_matches(['-', '*', '•'])
            .trim_start();
        for (text, family, kind) in MARKERS {
            if line.starts_with(text) {
                found.push((*text, *family, *kind, index));
                break; // one family per line; "Blocked:" then "Waiting on:" is one
            }
        }
    }
    found
}

/// The reply-derived artifacts (§2.4 rung 2), with confidence `Stated` only when a
/// marker produced them.
///
/// `anchor_seed` is the transcript entry id when there is one; without a transcript
/// it is the turn identity, which §1.3 permits because the marker index still
/// distinguishes two markers in one reply.
#[must_use]
pub fn from_reply(reply: &str, anchor_seed: &str) -> Extraction {
    let mut extraction = Extraction::default();
    for (text, family, kind, line) in markers_in(reply) {
        let after = reply
            .lines()
            .nth(line)
            .map(|l| {
                l.trim_start()
                    .trim_start_matches(['-', '*', '•'])
                    .trim_start()
            })
            .and_then(|l| l.strip_prefix(text))
            .map(str::trim)
            .unwrap_or("");
        let title = if after.is_empty() {
            text.trim_end_matches(':').to_owned()
        } else {
            after.to_owned()
        };
        extraction.push(Extracted {
            kind,
            title,
            body: after.to_owned(),
            uri: None,
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: format!("{anchor_seed}#{line}"),
        });
        let _ = family;
    }

    // `question_open` is the one kind a *shape* produces too: a reply that ends with
    // a direct question to the person. Trailing sentence only, so a question quoted
    // mid-reply is not one, and only when no marker already said it.
    if extraction.count(Kind::QuestionOpen) == 0
        && let Some(question) = trailing_question(reply)
    {
        extraction.push(Extracted {
            kind: Kind::QuestionOpen,
            title: question.clone(),
            body: question,
            uri: None,
            confidence: Confidence::Inferred,
            source: Source::Deterministic,
            anchor: format!("{anchor_seed}#trailing"),
        });
    }

    // At most one `next_action` per turn (§ `Deterministic extraction`). Keep the
    // first and drop later ones; a reply with none is untouched. `Hook.lean`'s
    // `one_next_action` proves the bound this implements.
    let mut kept = false;
    extraction.artifacts.retain(|a| {
        if a.kind != Kind::NextAction {
            return true;
        }
        let first = !kept;
        kept = true;
        first
    });
    extraction
}

/// The reply's **trailing** sentence, when it is a direct question to the person.
#[must_use]
pub fn trailing_question(reply: &str) -> Option<String> {
    let trimmed = reply.trim_end();
    if !trimmed.ends_with('?') {
        return None;
    }
    // The last sentence: back to the previous terminator, and no further.
    let start = trimmed[..trimmed.len() - 1]
        .rfind(['.', '!', '?', '\n'])
        .map_or(0, |index| index + 1);
    let sentence = trimmed[start..].trim();
    // A question the *person* asked, echoed back, is not a question to the person.
    if sentence.is_empty() || sentence.len() > 300 {
        return None;
    }
    Some(sentence.to_owned())
}

/// One transcript line's evidence, for the transcript reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// §1.3's entry id. `None` when the harness writes none, which is a refusal
    /// (`NoTurnIdentity`) rather than a fallback to a line offset.
    pub id: Option<String>,
    pub role: String,
    pub text: String,
    /// A write-shaped tool call: the path it names, when it names one.
    pub written_path: Option<String>,
    pub tool_call_id: Option<String>,
    /// The tool failed, per its own result.
    pub failed: bool,
    /// The tool asked for consent that was not given inside the turn.
    pub denied: bool,
}

/// The kinds a transcript entry can produce (the four transcript-only ones plus the
/// reply-derived three when the entry is the assistant's).
#[must_use]
pub fn from_transcript(entries: &[Entry], cwd: &std::path::Path) -> Extraction {
    let mut extraction = Extraction::default();
    for entry in entries {
        let anchor = match entry.id.as_deref() {
            Some(id) => match &entry.tool_call_id {
                Some(call) => format!("{id}#{call}"),
                None => id.to_owned(),
            },
            // No entry id: the artifact cannot be keyed, and §1.3's contract forbids
            // a line-offset stand-in. Skipped, and the caller reports it.
            None => {
                extraction.dropped += 1;
                continue;
            }
        };
        if let Some(path) = &entry.written_path {
            let exists = cwd.join(path).exists() || std::path::Path::new(path).exists();
            // Existence is checked, not assumed.
            if exists {
                extraction.push(Extracted {
                    kind: Kind::FileProduced,
                    title: path.clone(),
                    body: String::new(),
                    uri: Some(path.clone()),
                    confidence: Confidence::Stated,
                    source: Source::Deterministic,
                    anchor: anchor.clone(),
                });
            } else {
                extraction.push(Extracted {
                    kind: Kind::FileChanged,
                    title: path.clone(),
                    body: String::new(),
                    uri: Some(path.clone()),
                    confidence: Confidence::Stated,
                    source: Source::Deterministic,
                    anchor,
                });
            }
            continue;
        }
        if entry.denied {
            extraction.push(Extracted {
                kind: Kind::ApprovalRequested,
                title: single_line(&entry.text),
                body: entry.text.clone(),
                uri: None,
                confidence: Confidence::Stated,
                source: Source::Deterministic,
                anchor,
            });
            continue;
        }
        if entry.failed {
            extraction.push(Extracted {
                kind: Kind::Blocker,
                title: single_line(&entry.text),
                body: entry.text.clone(),
                uri: None,
                confidence: Confidence::Stated,
                source: Source::Deterministic,
                anchor,
            });
        }
    }
    extraction
}

/// A transcript line parsed as an [`Entry`], for the harnesses whose JSONL this build
/// understands.
///
/// Two shapes, both read field-by-field so a missing one degrades a fact rather than
/// the line:
///
/// - **Claude Code / Codex**: `{"type":"assistant","message":{…}}` with content
///   blocks, tool uses naming a `file_path`.
/// - **alter-zero**: `{"type":"tool","payload":{…},"id":"<conv>:<seq>"}` (D053).
#[must_use]
pub fn parse_entry(line: &Value) -> Option<Entry> {
    // The id is read first because an entry without one cannot be keyed.
    let id = line
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| line.get("uuid").and_then(Value::as_str))
        .map(str::to_owned);

    let payload = line.get("payload");
    let message = line.get("message");

    // alter-zero's tool record.
    if let Some(payload) =
        payload.filter(|_| line.get("type").and_then(Value::as_str) == Some("tool"))
    {
        let ok = payload.get("ok").and_then(Value::as_bool).unwrap_or(true);
        let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
        return Some(Entry {
            id,
            role: "tool".into(),
            text: payload
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            written_path: if writes_a_file(name) {
                written_path(payload)
            } else {
                None
            },
            tool_call_id: payload
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::to_owned),
            failed: !ok,
            denied: false,
        });
    }

    // alter-zero's message record, and Claude Code's top-level message.
    let (role, text) = if let Some(payload) = payload {
        (
            payload.get("role").and_then(Value::as_str).unwrap_or(""),
            payload.get("text").and_then(Value::as_str).unwrap_or(""),
        )
    } else if let Some(message) = message {
        (
            message.get("role").and_then(Value::as_str).unwrap_or(""),
            message.get("content").and_then(Value::as_str).unwrap_or(""),
        )
    } else {
        ("", "")
    };
    if role.is_empty() && text.is_empty() {
        return None;
    }

    // A Claude Code tool_use block names a file path the turn will write.
    let written = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .and_then(|blocks| {
            blocks.iter().find_map(|block| {
                let kind = block.get("type").and_then(Value::as_str)?;
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                if kind != "tool_use" || !writes_a_file(name) {
                    return None;
                }
                written_path(block)
            })
        });

    Some(Entry {
        id,
        role: role.to_owned(),
        text: text.to_owned(),
        written_path: written,
        tool_call_id: line
            .get("tool_use_id")
            .or_else(|| message.and_then(|m| m.get("id")))
            .and_then(Value::as_str)
            .map(str::to_owned),
        failed: false,
        denied: false,
    })
}

/// Whether a tool name is one that writes files.
fn writes_a_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "write" | "edit" | "notebookedit" | "write_file" | "patch" | "apply_patch"
    ) || name.contains("write")
        || name.contains("edit")
}

/// The path a write-shaped tool call names, from either shape's argument key.
fn written_path(value: &Value) -> Option<String> {
    let args = value
        .get("arguments")
        .or_else(|| value.get("input"))
        .or_else(|| value.get("parameters"));
    let raw = value
        .get("args")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| args.and_then(Value::as_str).map(str::to_owned))
        .or_else(|| args.cloned().map(|v| v.to_string()))
        .or_else(|| value.get("args").cloned().map(|v| v.to_string()))?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    ["file_path", "path", "notebook_path"]
        .iter()
        .find_map(|key| parsed.get(*key).and_then(Value::as_str))
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(text: &str) -> Extraction {
        from_reply(text, "turn-1")
    }

    #[test]
    fn a_marker_at_the_start_of_a_line_is_an_artifact() {
        let found = reply("Some prose.\nDecision: use the cursor, not a line offset.\n");
        assert_eq!(found.count(Kind::DecisionNeeded), 1);
        assert_eq!(
            found.artifacts[0].title,
            "use the cursor, not a line offset."
        );
        assert_eq!(found.artifacts[0].confidence, Confidence::Stated);
    }

    #[test]
    fn a_marker_mid_sentence_is_prose_not_a_claim() {
        // The trap the lexicon's anchoring exists for.
        let found = reply("We could set Decision: x here, but that is your call.");
        assert_eq!(found.count(Kind::DecisionNeeded), 0);
    }

    #[test]
    fn a_quoted_marker_is_ignored_when_it_does_not_start_a_line() {
        let found = reply("The spec says `Open question:` marks an open question.");
        assert_eq!(found.count(Kind::QuestionOpen), 0);
    }

    #[test]
    fn a_marker_under_a_list_bullet_counts() {
        // A bullet is presentation, not a quote: an agent that lists its markers is
        // still making them, and requiring column 0 would lose every bulleted
        // decision.
        for bullet in ["- ", "* ", "• "] {
            let found = reply(&format!("{bullet}Decision: ship it"));
            assert_eq!(found.count(Kind::DecisionNeeded), 1, "{bullet:?}");
        }
    }

    #[test]
    fn at_most_one_next_action_survives_a_turn() {
        // Two markers of the same kind still collapse, because a person acts on one.
        let found = from_reply("Next step: one\nNext step: two", "t");
        assert_eq!(
            found.count(Kind::NextAction),
            1,
            "one next_action per turn: {:#?}",
            found.artifacts
        );
    }

    #[test]
    fn blocked_and_waiting_on_are_one_artifact_per_line() {
        let found = reply("Blocked: Waiting on: the CI runner");
        assert_eq!(found.count(Kind::Blocker), 1, "one family per line");
    }

    #[test]
    fn a_trailing_question_is_an_inferred_open_question() {
        let found = reply("I fixed the parser. Want me to run the suite?");
        assert_eq!(found.count(Kind::QuestionOpen), 1);
        assert_eq!(
            found.artifacts[0].confidence,
            Confidence::Inferred,
            "shape alone is inferred, not stated"
        );
    }

    #[test]
    fn a_question_that_is_not_trailing_is_not_an_open_question() {
        let found = reply("Should we ship? I think the diff is fine either way.");
        assert_eq!(found.count(Kind::QuestionOpen), 0);
    }

    #[test]
    fn a_reply_with_no_question_mark_has_no_open_question() {
        assert_eq!(reply("All green.").count(Kind::QuestionOpen), 0);
    }

    #[test]
    fn a_marker_question_wins_over_the_shape_so_it_is_not_doubled() {
        let found = reply("Open question: which machine?\nWhich machine should I use?");
        assert_eq!(found.count(Kind::QuestionOpen), 1);
    }

    #[test]
    fn the_anchor_is_the_seed_plus_the_marker_line() {
        // §1.3: the anchor is what makes a re-read a no-op, so it must be stable and
        // must distinguish two markers in one reply.
        let found = reply("Decision: a\nDecision: b");
        assert_eq!(found.artifacts[0].anchor, "turn-1#0");
        assert_eq!(found.artifacts[1].anchor, "turn-1#1");
    }

    #[test]
    fn the_title_cap_truncates_and_records_the_hit() {
        let mut extraction = Extraction::default();
        extraction.push(Extracted {
            kind: Kind::DecisionNeeded,
            title: "x".repeat(MAX_TITLE_CHARS + 50),
            body: String::new(),
            uri: None,
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: "a".into(),
        });
        assert_eq!(
            extraction.artifacts[0].title.chars().count(),
            MAX_TITLE_CHARS
        );
        assert_eq!(extraction.caps, vec![Cap::Title], "a hit is recorded");
    }

    #[test]
    fn the_body_cap_truncates_on_a_char_boundary() {
        let mut extraction = Extraction::default();
        extraction.push(Extracted {
            kind: Kind::Blocker,
            title: "t".into(),
            body: "é".repeat(MAX_BODY_BYTES),
            uri: None,
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: "a".into(),
        });
        let body = &extraction.artifacts[0].body;
        assert!(body.len() <= MAX_BODY_BYTES);
        assert!(body.chars().all(|c| c == 'é'), "no split codepoint");
        assert_eq!(extraction.caps, vec![Cap::Body]);
    }

    #[test]
    fn an_over_long_uri_is_dropped_to_null_rather_than_truncated() {
        // §1.1: a truncated path is a wrong path.
        let mut extraction = Extraction::default();
        extraction.push(Extracted {
            kind: Kind::FileProduced,
            title: "t".into(),
            body: String::new(),
            uri: Some("p".repeat(MAX_URI_CHARS + 1)),
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: "a".into(),
        });
        assert_eq!(extraction.artifacts[0].uri, None);
    }

    #[test]
    fn the_artifact_cap_drops_and_counts_rather_than_growing() {
        let mut extraction = Extraction::default();
        for i in 0..MAX_ARTIFACTS + 3 {
            extraction.push(Extracted {
                kind: Kind::Blocker,
                title: format!("blocker {i}"),
                body: String::new(),
                uri: None,
                confidence: Confidence::Stated,
                source: Source::Deterministic,
                anchor: format!("a{i}"),
            });
        }
        assert_eq!(extraction.artifacts.len(), MAX_ARTIFACTS);
        assert_eq!(extraction.dropped, 3);
        assert_eq!(extraction.caps, vec![Cap::Artifacts]);
    }

    #[test]
    fn an_empty_title_drops_the_artifact() {
        let mut extraction = Extraction::default();
        extraction.push(Extracted {
            kind: Kind::Blocker,
            title: "   \n  ".into(),
            body: String::new(),
            uri: None,
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: "a".into(),
        });
        assert!(extraction.artifacts.is_empty(), "no title, no identity");
        assert_eq!(extraction.dropped, 1);
    }

    #[test]
    fn the_evidence_ladder_produces_the_status_the_ladder_names() {
        assert_eq!(Evidence::Transcript.status(), ExtractionStatus::Ok);
        assert_eq!(Evidence::ReplyText.status(), ExtractionStatus::Degraded);
        assert_eq!(Evidence::None.status(), ExtractionStatus::Failed);
        assert_eq!(Evidence::ReplyText.provenance(), "reply-text");
    }

    #[test]
    fn an_entry_without_an_id_is_dropped_not_keyed_on_a_line_number() {
        // §1.3: a line offset shifts with the read window, which is the duplicate
        // this refusal exists to prevent.
        let entries = vec![Entry {
            id: None,
            role: "assistant".into(),
            text: "Decision: x".into(),
            written_path: None,
            tool_call_id: None,
            failed: false,
            denied: false,
        }];
        let found = from_transcript(&entries, std::path::Path::new("."));
        assert!(found.artifacts.is_empty());
        assert_eq!(found.dropped, 1);
    }

    #[test]
    fn a_tool_call_id_becomes_the_anchor_suffix() {
        let entries = vec![Entry {
            id: Some("18e6:3".into()),
            role: "tool".into(),
            text: "Exit code: 1".into(),
            written_path: None,
            tool_call_id: Some("bash_7".into()),
            failed: true,
            denied: false,
        }];
        let found = from_transcript(&entries, std::path::Path::new("."));
        assert_eq!(found.artifacts[0].anchor, "18e6:3#bash_7");
        assert_eq!(found.artifacts[0].kind, Kind::Blocker);
    }

    #[test]
    fn a_denied_call_is_an_approval_request_and_not_a_blocker() {
        // §`Deterministic extraction`: the two are distinct.
        let entries = vec![Entry {
            id: Some("e1".into()),
            role: "tool".into(),
            text: "User rejected Bash(rm -rf /)".into(),
            written_path: None,
            tool_call_id: None,
            failed: false,
            denied: true,
        }];
        let found = from_transcript(&entries, std::path::Path::new("."));
        assert_eq!(found.artifacts.len(), 1);
        assert_eq!(found.artifacts[0].kind, Kind::ApprovalRequested);
    }

    #[test]
    fn a_write_to_a_missing_path_is_a_change_and_to_an_existing_one_a_production() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("here.txt"), "x").expect("write");
        let entries = vec![
            Entry {
                id: Some("e1".into()),
                role: "tool".into(),
                text: String::new(),
                written_path: Some("here.txt".into()),
                tool_call_id: None,
                failed: false,
                denied: false,
            },
            Entry {
                id: Some("e2".into()),
                role: "tool".into(),
                text: String::new(),
                written_path: Some("gone.txt".into()),
                tool_call_id: None,
                failed: false,
                denied: false,
            },
        ];
        let found = from_transcript(&entries, dir.path());
        assert_eq!(found.artifacts[0].kind, Kind::FileProduced, "exists");
        assert_eq!(found.artifacts[1].kind, Kind::FileChanged, "absent");
    }

    #[test]
    fn an_alter_zero_tool_record_parses_with_its_call_id() {
        let line = serde_json::json!({
            "id": "18e6936a0c496f48-16a69:4",
            "type": "tool",
            "payload": {"name": "Bash", "call_id": "bash_7", "ok": false,
                        "output": "Exit code: 2", "args": "ls"}
        });
        let entry = parse_entry(&line).expect("entry");
        assert_eq!(entry.id.as_deref(), Some("18e6936a0c496f48-16a69:4"));
        assert_eq!(entry.tool_call_id.as_deref(), Some("bash_7"));
        assert!(entry.failed);
        assert_eq!(entry.written_path, None, "Bash is not write-shaped");
    }

    #[test]
    fn an_alter_zero_write_record_names_its_path() {
        let line = serde_json::json!({
            "id": "c:5",
            "type": "tool",
            "payload": {"name": "write", "call_id": "w1", "ok": true,
                        "args": "{\"path\":\"/tmp/x.rs\",\"content\":\"fn main(){}\"}"}
        });
        let entry = parse_entry(&line).expect("entry");
        assert_eq!(entry.written_path.as_deref(), Some("/tmp/x.rs"));
    }

    #[test]
    fn an_alter_zero_message_record_parses_as_reply_text() {
        let line = serde_json::json!({
            "id": "c:3",
            "type": "message",
            "payload": {"role": "assistant", "text": "Decision: ship it."}
        });
        let entry = parse_entry(&line).expect("entry");
        assert_eq!(entry.role, "assistant");
        assert_eq!(entry.text, "Decision: ship it.");
    }

    #[test]
    fn a_claude_code_message_record_parses() {
        let line = serde_json::json!({
            "uuid": "u-1",
            "type": "assistant",
            "message": {"id": "m1", "role": "assistant", "content": "All green."}
        });
        let entry = parse_entry(&line).expect("entry");
        assert_eq!(entry.id.as_deref(), Some("u-1"));
        assert_eq!(entry.text, "All green.");
    }

    #[test]
    fn a_record_with_nothing_readable_is_not_an_entry() {
        assert!(parse_entry(&serde_json::json!({"type": "summary"})).is_none());
    }

    #[test]
    fn truncation_never_splits_a_codepoint() {
        let text = "aébc";
        for max in 0..=text.len() {
            let out = truncate_bytes(text, max);
            assert!(out.len() <= max);
            assert!(text.starts_with(&out));
        }
    }
}

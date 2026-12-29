//! The pinned LoCoMo source and its normalization.
//!
//! LoCoMo (Maharana et al., 2024) is licensed CC BY-NC 4.0: name the authors,
//! and no commercial use. It is downloaded to a cache you name and is not part
//! of this repository.
//!
//! The source is `data/locomo10.json` from snap-research/locomo at a fixed
//! commit, verified by sha256 before anything reads it. Normalization keeps
//! everything: one history per conversation, one message per dialog turn, every
//! question, category 5 scored as abstention. Nothing is repaired silently: evidence ids
//! that do not name a turn are kept verbatim and reported by
//! [`Dataset::evidence_anomalies`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The one LoCoMo source this harness accepts.
pub struct PinnedSource {
    pub url: &'static str,
    pub commit: &'static str,
    pub sha256: &'static str,
    pub bytes: u64,
}

/// snap-research/locomo `data/locomo10.json`, last changed 2024-08-10.
pub const LOCOMO10: PinnedSource = PinnedSource {
    url: "https://raw.githubusercontent.com/snap-research/locomo/cbfbc1dba6bc53d00625212a0f22d55ffee7c1fc/data/locomo10.json",
    commit: "cbfbc1dba6bc53d00625212a0f22d55ffee7c1fc",
    sha256: "79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4",
    bytes: 2_805_274,
};

/// Download size cap: the pinned file is under 3 MB, so anything far larger
/// is not the pinned file and is refused before it is buffered.
const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Check bytes against the pin. A mismatch is an error, never a warning.
pub fn verify_pinned(bytes: &[u8], pin: &PinnedSource) -> Result<()> {
    let actual = sha256_hex(bytes);
    ensure!(
        actual == pin.sha256,
        "LoCoMo source sha256 mismatch: expected {}, got {actual} ({} bytes)",
        pin.sha256,
        bytes.len()
    );
    Ok(())
}

/// Return the verified source bytes, downloading into `cache_dir` only when
/// the cached copy is absent. A cached copy that fails verification is an
/// error: it is reported, not overwritten, so a tampered cache is noticed.
pub async fn fetch_pinned(cache_dir: &Path) -> Result<(PathBuf, Vec<u8>)> {
    let path = cache_dir.join(format!("locomo10-{}.json", &LOCOMO10.sha256[..16]));
    if path.exists() {
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        verify_pinned(&bytes, &LOCOMO10)
            .with_context(|| format!("cached source {} is not the pinned file", path.display()))?;
        return Ok((path, bytes));
    }
    std::fs::create_dir_all(cache_dir)
        .with_context(|| format!("create {}", cache_dir.display()))?;
    let response = reqwest::Client::new()
        .get(LOCOMO10.url)
        .send()
        .await
        .with_context(|| format!("GET {}", LOCOMO10.url))?
        .error_for_status()
        .with_context(|| format!("GET {}", LOCOMO10.url))?;
    if let Some(length) = response.content_length() {
        ensure!(
            length <= MAX_SOURCE_BYTES,
            "LoCoMo source is {length} bytes; refusing anything over {MAX_SOURCE_BYTES}"
        );
    }
    let bytes = response.bytes().await.context("read LoCoMo source body")?;
    ensure!(
        bytes.len() as u64 <= MAX_SOURCE_BYTES,
        "LoCoMo source body exceeded {MAX_SOURCE_BYTES} bytes"
    );
    verify_pinned(&bytes, &LOCOMO10)?;
    let partial = path.with_extension("json.partial");
    std::fs::write(&partial, &bytes).with_context(|| format!("write {}", partial.display()))?;
    std::fs::rename(&partial, &path).with_context(|| format!("rename to {}", path.display()))?;
    Ok((path, bytes.to_vec()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub role: String,
    pub content: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSpan {
    pub id: String,
    pub timestamp: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub id: String,
    pub messages: Vec<Message>,
    /// Dialog id -> speaker name.
    pub speakers: BTreeMap<String, String>,
    pub sessions: Vec<SessionSpan>,
}

impl History {
    pub fn session_for(&self, index: usize) -> Option<&SessionSpan> {
        self.sessions
            .iter()
            .find(|span| index >= span.start && index < span.end)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    pub id: String,
    pub history_id: String,
    pub category: u8,
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Gold {
    pub id: String,
    /// Scoring reference. Category 5 is the abstention string.
    pub reference: Value,
    pub metric: String,
    /// The source evidence annotation, verbatim.
    pub evidence_message_ids: Vec<String>,
    /// Category 5 only: the decoy answer the source supplies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adversarial_answer: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Conversation {
    pub history: Option<History>,
    pub questions: Vec<Question>,
    pub gold: Vec<Gold>,
}

#[derive(Debug, Clone, Default)]
pub struct Dataset {
    /// Keyed by conversation id (`sample_id`), in source order.
    pub conversations: BTreeMap<String, Conversation>,
}

/// One evidence id that names no turn in its conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvidenceAnomaly {
    pub question_id: String,
    pub evidence_id: String,
}

pub const ABSTENTION_REFERENCE: &str = "No information available";

pub const CATEGORY_NAMES: [(u8, &str); 5] = [
    (1, "multi-hop"),
    (2, "temporal"),
    (3, "open-domain"),
    (4, "single-hop"),
    (5, "adversarial"),
];

pub fn category_name(category: u8) -> &'static str {
    CATEGORY_NAMES
        .iter()
        .find(|(number, _)| *number == category)
        .map(|(_, name)| *name)
        .unwrap_or("unknown")
}

fn text<'a>(value: Option<&'a Value>, name: &str) -> Result<&'a str> {
    match value.and_then(Value::as_str) {
        Some(text) if !text.trim().is_empty() => Ok(text),
        _ => bail!("{name} must be a nonempty string"),
    }
}

fn session_number(key: &str) -> Option<u32> {
    let number = key.strip_prefix("session_")?;
    if number.starts_with('0') || !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

fn normalize_history(
    id: &str,
    conversation: &serde_json::Map<String, Value>,
    captions: bool,
) -> Result<History> {
    let speaker_a = text(conversation.get("speaker_a"), "speaker_a")?;
    let speaker_b = text(conversation.get("speaker_b"), "speaker_b")?;
    let mut numbers: Vec<u32> = conversation
        .keys()
        .filter_map(|key| session_number(key))
        .collect();
    ensure!(
        !numbers.is_empty(),
        "{id}: conversation has no numbered sessions"
    );
    numbers.sort_unstable();
    for key in conversation.keys() {
        let known = key == "speaker_a"
            || key == "speaker_b"
            || session_number(key).is_some()
            || key
                .strip_suffix("_date_time")
                .is_some_and(|prefix| session_number(prefix).is_some());
        ensure!(known, "{id}: unknown conversation field {key}");
    }
    let mut history = History {
        id: id.to_string(),
        messages: Vec::new(),
        speakers: BTreeMap::new(),
        sessions: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    for number in numbers {
        let key = format!("session_{number}");
        let timestamp = text(
            conversation.get(&format!("{key}_date_time")),
            &format!("{id} {key}_date_time"),
        )?;
        let turns = conversation[&key]
            .as_array()
            .filter(|turns| !turns.is_empty())
            .with_context(|| format!("{id} {key} must be a nonempty array"))?;
        let start = history.messages.len();
        for turn in turns {
            let dia_id = text(turn.get("dia_id"), "dia_id")?;
            ensure!(
                seen.insert(dia_id.to_string()),
                "{id}: duplicate dialog id {dia_id}"
            );
            let speaker = text(turn.get("speaker"), "speaker")?;
            ensure!(
                speaker == speaker_a || speaker == speaker_b,
                "{id} {dia_id}: unknown speaker {speaker}"
            );
            let content = text(turn.get("text"), &format!("{id} {dia_id} text"))?;
            let mut content = content.to_owned();
            // Only the supplied caption is observation data. Image search
            // queries and gold annotations must never enter a message.
            if captions
                && let Some(label) = turn
                    .get("blip_caption")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
            {
                content.push_str(&format!(" [Automatic image caption: {label}]"));
            }
            history.messages.push(Message {
                id: dia_id.to_string(),
                role: "user".to_string(),
                content,
                timestamp: timestamp.to_string(),
            });
            history
                .speakers
                .insert(dia_id.to_string(), speaker.to_string());
        }
        history.sessions.push(SessionSpan {
            id: key,
            timestamp: timestamp.to_string(),
            start,
            end: history.messages.len(),
        });
    }
    Ok(history)
}

fn normalize_qa(id: &str, qa: &[Value]) -> Result<(Vec<Question>, Vec<Gold>)> {
    ensure!(!qa.is_empty(), "{id}: qa must be a nonempty array");
    let mut questions = Vec::with_capacity(qa.len());
    let mut gold = Vec::with_capacity(qa.len());
    for (index, item) in qa.iter().enumerate() {
        let question_id = format!("{id}:qa:{index}");
        let category = item
            .get("category")
            .and_then(Value::as_u64)
            .filter(|category| (1..=5).contains(category))
            .with_context(|| format!("{question_id}: category must be an integer 1..5"))?
            as u8;
        let question = text(item.get("question"), &format!("{question_id} question"))?;
        let source_answer = if category == 5 {
            item.get("adversarial_answer")
        } else {
            item.get("answer")
        };
        let source_answer = match source_answer {
            Some(value @ (Value::String(_) | Value::Number(_))) => value.clone(),
            _ => bail!("{question_id}: missing or malformed answer"),
        };
        let evidence = match item.get("evidence") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(values)) => values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .filter(|text| !text.is_empty())
                        .map(str::to_string)
                        .with_context(|| format!("{question_id}: evidence must be dialog ids"))
                })
                .collect::<Result<Vec<_>>>()?,
            Some(_) => bail!("{question_id}: evidence must be an array"),
        };
        questions.push(Question {
            id: question_id.clone(),
            history_id: id.to_string(),
            category,
            question: question.to_string(),
        });
        let (reference, metric, adversarial_answer) = if category == 5 {
            (
                Value::String(ABSTENTION_REFERENCE.to_string()),
                "locomo-adversarial",
                Some(source_answer),
            )
        } else {
            (source_answer, "locomo-f1", None)
        };
        gold.push(Gold {
            id: question_id,
            reference,
            metric: metric.to_string(),
            evidence_message_ids: evidence,
            adversarial_answer,
        });
    }
    Ok((questions, gold))
}

impl Dataset {
    /// Normalize the raw `locomo10.json` array.
    pub fn from_locomo_json(bytes: &[u8]) -> Result<Self> {
        Self::with_image_captions(bytes, false)
    }

    /// The same with image captions, which change the text a run is given.
    pub fn with_image_captions(bytes: &[u8], captions: bool) -> Result<Self> {
        let raw: Vec<Value> =
            serde_json::from_slice(bytes).context("LoCoMo source is not a JSON array")?;
        let mut dataset = Dataset::default();
        for record in &raw {
            let id = text(record.get("sample_id"), "sample_id")?;
            let conversation = record
                .get("conversation")
                .and_then(Value::as_object)
                .with_context(|| format!("{id}: conversation must be an object"))?;
            let qa = record
                .get("qa")
                .and_then(Value::as_array)
                .with_context(|| format!("{id}: qa must be an array"))?;
            let history = normalize_history(id, conversation, captions)?;
            let (questions, gold) = normalize_qa(id, qa)?;
            let previous = dataset.conversations.insert(
                id.to_string(),
                Conversation {
                    history: Some(history),
                    questions,
                    gold,
                },
            );
            ensure!(previous.is_none(), "duplicate conversation {id}");
        }
        ensure!(
            !dataset.conversations.is_empty(),
            "LoCoMo source has no conversations"
        );
        Ok(dataset)
    }

    /// Stable digest of one conversation's normalized content. The split
    /// seal records these, so any drift in source or normalization is caught
    /// before a run, not discovered in its numbers.
    pub fn conversation_digest(&self, id: &str) -> Result<String> {
        let conversation = self
            .conversations
            .get(id)
            .with_context(|| format!("unknown conversation {id}"))?;
        let bytes = serde_json::to_vec(conversation)?;
        Ok(sha256_hex(&bytes))
    }

    /// Evidence ids that name no turn of their own conversation. They count
    /// as unrecallable misses in scoring; the manifest lists them.
    pub fn evidence_anomalies(&self) -> Vec<EvidenceAnomaly> {
        let mut anomalies = Vec::new();
        for conversation in self.conversations.values() {
            let Some(history) = &conversation.history else {
                continue;
            };
            let ids: BTreeSet<&str> = history.messages.iter().map(|m| m.id.as_str()).collect();
            for gold in &conversation.gold {
                for evidence in &gold.evidence_message_ids {
                    if !ids.contains(evidence.as_str()) {
                        anomalies.push(EvidenceAnomaly {
                            question_id: gold.id.clone(),
                            evidence_id: evidence.clone(),
                        });
                    }
                }
            }
        }
        anomalies
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Vec<u8> {
        serde_json::to_vec(&json!([{
            "sample_id": "conv-x",
            "conversation": {
                "speaker_a": "Ana",
                "speaker_b": "Bea",
                "session_2_date_time": "2:00 pm on 2 May, 2023",
                "session_2": [{"speaker": "Ana", "dia_id": "D2:1", "text": "later"}],
                "session_10_date_time": "1:00 pm on 9 May, 2023",
                "session_10": [{"speaker": "Bea", "dia_id": "D10:1", "text": "last"}],
                "session_1_date_time": "1:00 pm on 1 May, 2023",
                "session_1": [
                    {"speaker": "Ana", "dia_id": "D1:1", "text": "hello"},
                    {"speaker": "Bea", "dia_id": "D1:2", "text": "hi", "blip_caption": "a cat"}
                ],
                "session_11_date_time": "no body for this one"
            },
            "qa": [
                {"question": "When?", "answer": "1 May", "evidence": ["D1:1"], "category": 2},
                {"question": "Trap?", "adversarial_answer": "decoy", "evidence": ["D9:9"], "category": 5},
                {"question": "Year?", "answer": 2023, "category": 4}
            ]
        }]))
        .unwrap()
    }

    #[test]
    fn sessions_are_ordered_numerically_not_lexically() {
        let dataset = Dataset::from_locomo_json(&sample()).unwrap();
        let history = dataset.conversations["conv-x"].history.as_ref().unwrap();
        let ids: Vec<&str> = history.messages.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["D1:1", "D1:2", "D2:1", "D10:1"]);
        assert_eq!(history.sessions[2].id, "session_10");
        assert_eq!(
            history.session_for(3).unwrap().timestamp,
            "1:00 pm on 9 May, 2023"
        );
        assert_eq!(history.speakers["D1:2"], "Bea");
        assert_eq!(history.messages[1].content, "hi");
        let rich = Dataset::with_image_captions(&sample(), true).unwrap();
        assert_eq!(
            rich.conversations["conv-x"]
                .history
                .as_ref()
                .unwrap()
                .messages[1]
                .content,
            "hi [Automatic image caption: a cat]"
        );
    }

    #[test]
    fn category_five_is_scored_as_abstention_and_keeps_the_decoy() {
        let dataset = Dataset::from_locomo_json(&sample()).unwrap();
        let gold = &dataset.conversations["conv-x"].gold;
        assert_eq!(gold[1].reference, json!(ABSTENTION_REFERENCE));
        assert_eq!(gold[1].adversarial_answer, Some(json!("decoy")));
        assert_eq!(gold[2].reference, json!(2023));
        assert!(gold[2].evidence_message_ids.is_empty());
    }

    #[test]
    fn evidence_naming_no_turn_is_reported_not_dropped() {
        let dataset = Dataset::from_locomo_json(&sample()).unwrap();
        assert_eq!(
            dataset.evidence_anomalies(),
            vec![EvidenceAnomaly {
                question_id: "conv-x:qa:1".into(),
                evidence_id: "D9:9".into()
            }]
        );
        assert_eq!(
            dataset.conversations["conv-x"].gold[1].evidence_message_ids,
            ["D9:9"]
        );
    }

    #[test]
    fn unknown_speaker_and_unknown_fields_fail_loudly() {
        let mut raw: Value = serde_json::from_slice(&sample()).unwrap();
        raw[0]["conversation"]["session_1"][0]["speaker"] = json!("Mallory");
        assert!(Dataset::from_locomo_json(&serde_json::to_vec(&raw).unwrap()).is_err());
        let mut raw: Value = serde_json::from_slice(&sample()).unwrap();
        raw[0]["conversation"]["summary"] = json!("x");
        assert!(Dataset::from_locomo_json(&serde_json::to_vec(&raw).unwrap()).is_err());
    }

    #[test]
    fn pin_rejects_any_other_bytes() {
        assert!(verify_pinned(b"not locomo", &LOCOMO10).is_err());
    }

    #[test]
    fn digest_changes_when_a_turn_changes() {
        let dataset = Dataset::from_locomo_json(&sample()).unwrap();
        let before = dataset.conversation_digest("conv-x").unwrap();
        let mut raw: Value = serde_json::from_slice(&sample()).unwrap();
        raw[0]["conversation"]["session_1"][0]["text"] = json!("hello!");
        let changed = Dataset::from_locomo_json(&serde_json::to_vec(&raw).unwrap()).unwrap();
        assert_ne!(before, changed.conversation_digest("conv-x").unwrap());
    }
}

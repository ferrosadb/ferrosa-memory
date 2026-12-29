//! The committed conversation-level dev/holdout seal.
//!
//! Splitting is by conversation, never by question: every question about a
//! conversation lands on the same side, so tuning on dev cannot see a holdout
//! conversation's turns. The seal records the source digest and a digest of
//! each normalized conversation. A run refuses to start if the source, the
//! normalization, or the partition has drifted from what was sealed.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::dataset::{Dataset, LOCOMO10};

pub const SEAL_SCHEMA: &str = "ferrosa-locomo-split-seal/v1";

/// The seal file shipped with this crate.
pub const COMMITTED_SEAL: &str = include_str!("../../locomo/split-seal.json");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Dev,
    Holdout,
}

impl Split {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::Holdout => "holdout",
        }
    }
}

impl std::str::FromStr for Split {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "dev" => Ok(Self::Dev),
            "holdout" => Ok(Self::Holdout),
            other => bail!("unknown split {other}: expected dev or holdout"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedConversation {
    pub split: Split,
    pub digest: String,
    pub messages: usize,
    pub questions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitSeal {
    pub schema: String,
    pub source_sha256: String,
    pub source_commit: String,
    /// Where the partition came from, for the record.
    pub provenance: String,
    pub conversations: BTreeMap<String, SealedConversation>,
}

impl SplitSeal {
    pub fn committed() -> Result<Self> {
        serde_json::from_str(COMMITTED_SEAL).context("committed split seal is not valid JSON")
    }

    /// Build a seal for an explicit partition. Used once, to write the
    /// committed file; runs only ever verify.
    pub fn create(
        dataset: &Dataset,
        partition: &BTreeMap<String, Split>,
        provenance: &str,
    ) -> Result<Self> {
        let source: BTreeSet<&String> = dataset.conversations.keys().collect();
        let assigned: BTreeSet<&String> = partition.keys().collect();
        ensure!(
            source == assigned,
            "partition must assign every conversation exactly once: source {source:?}, partition {assigned:?}"
        );
        let mut conversations = BTreeMap::new();
        for (id, split) in partition {
            let conversation = &dataset.conversations[id];
            conversations.insert(
                id.clone(),
                SealedConversation {
                    split: *split,
                    digest: dataset.conversation_digest(id)?,
                    messages: conversation
                        .history
                        .as_ref()
                        .map_or(0, |h| h.messages.len()),
                    questions: conversation.questions.len(),
                },
            );
        }
        Ok(Self {
            schema: SEAL_SCHEMA.to_string(),
            source_sha256: LOCOMO10.sha256.to_string(),
            source_commit: LOCOMO10.commit.to_string(),
            provenance: provenance.to_string(),
            conversations,
        })
    }

    /// Fail unless `dataset` is exactly what was sealed.
    pub fn verify(&self, dataset: &Dataset) -> Result<()> {
        ensure!(
            self.schema == SEAL_SCHEMA,
            "unknown seal schema {}",
            self.schema
        );
        ensure!(
            self.source_sha256 == LOCOMO10.sha256,
            "seal names source {}, but the harness pins {}",
            self.source_sha256,
            LOCOMO10.sha256
        );
        let sealed: BTreeSet<&String> = self.conversations.keys().collect();
        let present: BTreeSet<&String> = dataset.conversations.keys().collect();
        ensure!(
            sealed == present,
            "sealed conversations {sealed:?} differ from the dataset's {present:?}"
        );
        for (id, sealed) in &self.conversations {
            let digest = dataset.conversation_digest(id)?;
            ensure!(
                digest == sealed.digest,
                "{id}: normalized content digest {digest} differs from the sealed {}",
                sealed.digest
            );
        }
        ensure!(
            self.conversations.values().any(|c| c.split == Split::Dev)
                && self
                    .conversations
                    .values()
                    .any(|c| c.split == Split::Holdout),
            "a seal needs at least one dev and one holdout conversation"
        );
        Ok(())
    }

    pub fn conversations_in(&self, split: Split) -> Vec<String> {
        self.conversations
            .iter()
            .filter(|(_, sealed)| sealed.split == split)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn dataset(text: &str) -> Dataset {
        let conversation = |id: &str| {
            json!({
                "sample_id": id,
                "conversation": {
                    "speaker_a": "A", "speaker_b": "B",
                    "session_1_date_time": "1:00 pm on 1 May, 2023",
                    "session_1": [{"speaker": "A", "dia_id": "D1:1", "text": text}]
                },
                "qa": [{"question": "q?", "answer": "a", "evidence": ["D1:1"], "category": 4}]
            })
        };
        let raw = json!([conversation("c1"), conversation("c2")]);
        Dataset::from_locomo_json(&serde_json::to_vec(&raw).unwrap()).unwrap()
    }

    fn partition() -> BTreeMap<String, Split> {
        BTreeMap::from([("c1".into(), Split::Dev), ("c2".into(), Split::Holdout)])
    }

    #[test]
    fn a_seal_verifies_the_dataset_it_was_made_from() {
        let data = dataset("hello");
        let seal = SplitSeal::create(&data, &partition(), "test").unwrap();
        seal.verify(&data).unwrap();
        assert_eq!(seal.conversations_in(Split::Holdout), ["c2"]);
    }

    #[test]
    fn drifted_content_is_refused() {
        let seal = SplitSeal::create(&dataset("hello"), &partition(), "test").unwrap();
        let error = seal.verify(&dataset("hello, edited")).unwrap_err();
        assert!(error.to_string().contains("digest"), "{error}");
    }

    #[test]
    fn a_partial_partition_is_refused() {
        let partial = BTreeMap::from([("c1".into(), Split::Dev)]);
        assert!(SplitSeal::create(&dataset("x"), &partial, "test").is_err());
    }

    #[test]
    fn the_committed_seal_parses_and_partitions_ten_conversations() {
        let seal = SplitSeal::committed().unwrap();
        assert_eq!(seal.conversations.len(), 10);
        assert_eq!(
            seal.conversations_in(Split::Dev),
            ["conv-26", "conv-41", "conv-48", "conv-49"]
        );
        assert_eq!(seal.source_sha256, LOCOMO10.sha256);
    }
}

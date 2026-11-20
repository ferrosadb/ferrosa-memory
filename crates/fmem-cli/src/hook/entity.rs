//! The turn and artifact entities (ADR-001 §1), and the notify preview.
//!
//! # The two identities, and why neither is minted
//!
//! A turn's identity is `(harness, session_id, turn_id)` (§`Idempotency and
//! duplicates`); an artifact's id is **derived**, never supplied:
//!
//! ```text
//! artifact_id = uuid5(NAMESPACE_OID, "<session_id>/<turn_id>/<kind>/<source_anchor>")
//! ```
//!
//! That derivation is the whole idempotency story. A re-read of the same transcript
//! — after a backfill, after a killed hook, after a harness retry — produces the same
//! entry ids, so it produces the same `artifact_id` and the commit adds nothing. An
//! ordinal would shift when the read window shifts, which is exactly the backfill
//! case, and would write a second copy of every artifact.
//!
//! `NAMESPACE_OID` is the namespace `fmem-cli` already derives deterministic
//! artifact ids with (`pack.rs`), so an id is checkable by the same rule everywhere.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::extract::{Extracted, Extraction};
use super::vocab::{
    ArtifactState, Cap, Confidence, ExtractionStatus, Harness, Kind, Outcome, Source,
};

/// What §1.5 records about where an artifact came from.
///
/// `cwd` cannot be absent; the transcript sub-fields degrade to null, never to a
/// guess. `git_branch`/`git_sha` are null outside a work tree and are **never**
/// inferred from the path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub cwd: String,
    pub git_branch: Option<String>,
    pub git_sha: Option<String>,
    pub transcript: Option<TranscriptProvenance>,
    /// `transcript` | `payload` | `reply-text` — what actually produced the artifact,
    /// which is what the app uses to explain a degraded turn (§2.4).
    pub evidence: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptProvenance {
    pub path: String,
    pub offset: u64,
    pub entry_id: Option<String>,
    pub bytes_read: u64,
}

/// One artifact, ready to commit (§1.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub artifact_id: Uuid,
    pub kind: Kind,
    pub title: String,
    pub body: String,
    pub uri: Option<String>,
    pub session_id: Uuid,
    pub turn_id: String,
    pub harness: Harness,
    pub source: Source,
    pub confidence: Confidence,
    pub state: ArtifactState,
    pub provenance: Provenance,
    pub backfilled: bool,
    pub created_at: String,
    pub model: Option<String>,
    pub caps_hit: Vec<Cap>,
    /// §1.3's anchor, kept beside the derived id so a person reading a row can see
    /// which transcript entry produced it.
    pub source_anchor: String,
}

/// §1.3's derivation.
#[must_use]
pub fn artifact_id(session_id: Uuid, turn_id: &str, kind: Kind, anchor: &str) -> Uuid {
    let key = format!("{session_id}/{turn_id}/{}/{}", kind.id(), anchor);
    Uuid::new_v5(&Uuid::NAMESPACE_OID, key.as_bytes())
}

/// The turn — the transaction; the artifact is the unit that outlives it (§1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub turn_id: String,
    pub session_id: Uuid,
    pub harness: Harness,
    pub outcome: Outcome,
    /// Absent when `prompt-submit` was not wired: the row says so rather than
    /// inventing a start (§1.6).
    pub started_at: Option<String>,
    pub ended_at: Option<String>,
    pub backfilled: bool,
    pub extraction: ExtractionRecord,
    pub artifact_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionRecord {
    pub status: ExtractionStatus,
    pub reason: Option<String>,
    pub dropped: u32,
}

impl Turn {
    /// A turn created by a `turn-end`, which is the common case.
    #[must_use]
    pub fn ended(
        turn_id: &str,
        session_id: Uuid,
        harness: Harness,
        outcome: Outcome,
        ended_at: &str,
        backfilled: bool,
    ) -> Self {
        Self {
            turn_id: turn_id.to_owned(),
            session_id,
            harness,
            outcome,
            started_at: None,
            ended_at: Some(ended_at.to_owned()),
            backfilled,
            extraction: ExtractionRecord {
                status: ExtractionStatus::Ok,
                reason: None,
                dropped: 0,
            },
            artifact_count: 0,
        }
    }

    /// Whether a later event for this turn identity may change the outcome.
    ///
    /// §4.4: the first outcome is immutable. This is what makes `Stop` followed by
    /// `SubagentStop` safe without a precedence table.
    #[must_use]
    pub fn accepts_outcome(&self) -> bool {
        !self.outcome.ended()
    }

    /// Whether this turn may request a notification at all (D045).
    #[must_use]
    pub fn notifiable(&self) -> bool {
        self.outcome.notifiable()
    }
}

/// What one commit would write: the turn, and its artifacts already keyed.
#[derive(Debug, Clone)]
pub struct Commit {
    pub turn: Turn,
    pub artifacts: Vec<Artifact>,
    pub caps: Vec<Cap>,
}

impl Commit {
    /// Build the commit from an extraction, deriving every artifact id.
    ///
    /// The `caps_hit` on each artifact is the turn's, copied rather than recomputed:
    /// §1.1 says it is "copied from the turn", so a reader of one row sees the same
    /// hit the turn recorded.
    #[must_use]
    pub fn build(
        mut turn: Turn,
        extraction: Extraction,
        provenance: Provenance,
        now: &str,
        model: Option<String>,
    ) -> Self {
        let caps = extraction.caps.clone();
        let artifacts: Vec<Artifact> = extraction
            .artifacts
            .into_iter()
            .map(|found: Extracted| Artifact {
                artifact_id: artifact_id(turn.session_id, &turn.turn_id, found.kind, &found.anchor),
                kind: found.kind,
                title: found.title,
                body: found.body,
                uri: found.uri,
                session_id: turn.session_id,
                turn_id: turn.turn_id.clone(),
                harness: turn.harness,
                source: found.source,
                confidence: found.confidence,
                state: ArtifactState::Open,
                provenance: provenance.clone(),
                backfilled: turn.backfilled,
                created_at: now.to_owned(),
                model: model.clone(),
                caps_hit: caps.clone(),
                source_anchor: found.anchor,
            })
            .collect();
        turn.artifact_count = artifacts.len() as u32;
        turn.extraction.dropped = extraction.dropped;
        Self {
            turn,
            artifacts,
            caps,
        }
    }

    /// The count per kind, for the Resume row.
    #[must_use]
    pub fn count(&self, kind: Kind) -> usize {
        self.artifacts.iter().filter(|a| a.kind == kind).count()
    }
}

/// The notify preview (`hooks-and-artifacts.md` *Notify*).
///
/// Composed from counted facts, never generated prose, so it cannot claim work that
/// no artifact records. An LLM may shorten a too-long preview into the same facts
/// only; it may not introduce a fact — which is why this returns a struct rather
/// than a string an upstream could edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// What leads: the blocker, the approval request, the decision, or completion.
    pub lead: Lead,
    pub text: String,
    /// `true` when an artifact of an attention kind is present. This is the
    /// *attention* signal, and it changes preview content only — never whether a
    /// notification is sent, which is [`Turn::notifiable`]'s decision (D056).
    pub needs_attention: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lead {
    Blocker,
    Approval,
    Decision,
    Completion,
}

impl Lead {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Blocker => "blocker",
            Self::Approval => "approval",
            Self::Decision => "decision",
            Self::Completion => "completion",
        }
    }
}

/// The summary's hard limit from D005.
pub const PREVIEW_MAX_CHARS: usize = 140;

/// Derive the preview from a commit's recorded artifacts.
#[must_use]
pub fn preview(commit: &Commit) -> Preview {
    let blockers = commit.count(Kind::Blocker);
    let approvals = commit.count(Kind::ApprovalRequested);
    let decisions = commit.count(Kind::DecisionNeeded);
    let files = commit.count(Kind::FileProduced) + commit.count(Kind::FileChanged);
    let questions = commit.count(Kind::QuestionOpen);
    let attention = blockers > 0 || approvals > 0;

    let first = |kind: Kind| {
        commit
            .artifacts
            .iter()
            .find(|a| a.kind == kind)
            .map(|a| a.title.clone())
    };

    let (lead, text) = if blockers > 0 {
        (
            Lead::Blocker,
            match first(Kind::Blocker) {
                Some(title) => title,
                None => format!("{blockers} blocked"),
            },
        )
    } else if approvals > 0 {
        (
            Lead::Approval,
            match first(Kind::ApprovalRequested) {
                Some(title) => format!("Needs approval: {title}"),
                None => format!("{approvals} awaiting approval"),
            },
        )
    } else if decisions > 0 {
        (
            Lead::Decision,
            match first(Kind::DecisionNeeded) {
                Some(title) => format!("Decision needed: {title}"),
                None => format!("{decisions} decisions needed"),
            },
        )
    } else {
        // Completion reports counted facts: the files and the next action.
        let mut text = if files == 0 {
            "Turn finished".to_owned()
        } else {
            format!("{files} file{} changed", if files == 1 { "" } else { "s" })
        };
        if let Some(next) = first(Kind::NextAction) {
            text.push_str(&format!(" \u{b7} next: {next}"));
        } else if questions > 0 {
            text.push_str(&format!(
                " \u{b7} {questions} question{} open",
                if questions == 1 { "" } else { "s" }
            ));
        }
        (Lead::Completion, text)
    };

    let text = super::extract::truncate_chars(&text, PREVIEW_MAX_CHARS);
    Preview {
        lead,
        text,
        needs_attention: attention,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::extract::Extracted;

    fn provenance() -> Provenance {
        Provenance {
            cwd: "/w".into(),
            git_branch: None,
            git_sha: None,
            transcript: None,
            evidence: "transcript".into(),
        }
    }

    fn found(kind: Kind, title: &str, anchor: &str) -> Extracted {
        Extracted {
            kind,
            title: title.into(),
            body: String::new(),
            uri: None,
            confidence: Confidence::Stated,
            source: Source::Deterministic,
            anchor: anchor.into(),
        }
    }

    fn commit_of(items: Vec<Extracted>) -> Commit {
        let session = Uuid::nil();
        let turn = Turn::ended(
            "turn-1",
            session,
            Harness::AlterZero,
            Outcome::Completed,
            "2026-11-09T18:04:11Z",
            false,
        );
        let mut extraction = Extraction::default();
        for item in items {
            extraction.push(item);
        }
        Commit::build(turn, extraction, provenance(), "2026-11-09T18:04:11Z", None)
    }

    #[test]
    fn an_artifact_id_is_derived_and_stable_across_re_reads() {
        let session = Uuid::parse_str("9a5f8fbf-d842-4d30-8ea5-1aa931e618a8").expect("uuid");
        let a = artifact_id(session, "18e6:3", Kind::Blocker, "18e6:3#bash_7");
        let b = artifact_id(session, "18e6:3", Kind::Blocker, "18e6:3#bash_7");
        assert_eq!(
            a, b,
            "§1.3: a re-read derives the same id and commits nothing"
        );
    }

    #[test]
    fn two_blockers_in_one_turn_stay_distinct_by_tool_call_id() {
        let session = Uuid::nil();
        let a = artifact_id(session, "t", Kind::Blocker, "t#bash_1");
        let b = artifact_id(session, "t", Kind::Blocker, "t#bash_2");
        assert_ne!(a, b);
    }

    #[test]
    fn a_different_kind_or_turn_or_session_is_a_different_id() {
        let session = Uuid::nil();
        let base = artifact_id(session, "t", Kind::Blocker, "a");
        assert_ne!(base, artifact_id(session, "t", Kind::DecisionNeeded, "a"));
        assert_ne!(base, artifact_id(session, "t2", Kind::Blocker, "a"));
        assert_ne!(
            base,
            artifact_id(
                Uuid::parse_str("9a5f8fbf-d842-4d30-8ea5-1aa931e618a8").expect("uuid"),
                "t",
                Kind::Blocker,
                "a"
            )
        );
    }

    #[test]
    fn the_derived_id_is_a_fixed_point_of_its_own_key() {
        // A shortened/derived name must not drift: same inputs, same bytes.
        let session = Uuid::nil();
        let one = artifact_id(session, "t", Kind::FileProduced, "a#b");
        let two = artifact_id(session, "t", Kind::FileProduced, "a#b");
        assert_eq!(one.as_bytes(), two.as_bytes());
    }

    #[test]
    fn the_commit_keys_every_artifact_and_counts_them() {
        let commit = commit_of(vec![
            found(Kind::FileProduced, "/a", "1"),
            found(Kind::FileProduced, "/b", "2"),
            found(Kind::Blocker, "boom", "3"),
        ]);
        assert_eq!(commit.turn.artifact_count, 3);
        assert_eq!(commit.count(Kind::FileProduced), 2);
        assert_eq!(commit.count(Kind::Blocker), 1);
        for artifact in &commit.artifacts {
            assert_eq!(artifact.turn_id, "turn-1");
            assert_eq!(artifact.session_id, Uuid::nil());
            assert_eq!(artifact.state, ArtifactState::Open);
            assert!(!artifact.artifact_id.is_nil());
        }
    }

    #[test]
    fn the_artifacts_share_the_turns_caps() {
        let mut extraction = Extraction::default();
        for i in 0..crate::hook::extract::MAX_ARTIFACTS + 1 {
            extraction.push(found(Kind::Blocker, &format!("b{i}"), &format!("a{i}")));
        }
        let turn = Turn::ended(
            "t",
            Uuid::nil(),
            Harness::AlterZero,
            Outcome::Completed,
            "now",
            false,
        );
        let commit = Commit::build(turn, extraction, provenance(), "now", None);
        assert_eq!(commit.caps, vec![Cap::Artifacts]);
        assert!(
            commit
                .artifacts
                .iter()
                .all(|a| a.caps_hit == vec![Cap::Artifacts])
        );
    }

    #[test]
    fn the_outcome_is_immutable_once_it_is_terminal() {
        let mut turn = Turn::ended(
            "t",
            Uuid::nil(),
            Harness::ClaudeCode,
            Outcome::Completed,
            "now",
            false,
        );
        assert!(!turn.accepts_outcome(), "§4.4: the first outcome is kept");
        turn.outcome = Outcome::Cancelled;
        assert!(!turn.accepts_outcome(), "a terminal outcome stays terminal");

        let running = Turn {
            outcome: Outcome::Running,
            ended_at: None,
            ..turn
        };
        assert!(running.accepts_outcome(), "a running turn may still end");
    }

    #[test]
    fn a_cancelled_turn_is_terminal_and_never_notifiable() {
        let turn = Turn::ended(
            "t",
            Uuid::nil(),
            Harness::Codex,
            Outcome::Cancelled,
            "now",
            false,
        );
        assert!(turn.outcome.ended());
        assert!(!turn.notifiable(), "D045: a cancelled run must not page");
    }

    #[test]
    fn the_preview_leads_with_a_blocker() {
        let commit = commit_of(vec![
            found(Kind::DecisionNeeded, "which db", "1"),
            found(Kind::Blocker, "Exit code: 1", "2"),
        ]);
        let preview = preview(&commit);
        assert_eq!(preview.lead, Lead::Blocker);
        assert!(preview.text.contains("Exit code: 1"));
        assert!(preview.needs_attention);
    }

    #[test]
    fn an_approval_leads_when_there_is_no_blocker() {
        let commit = commit_of(vec![found(
            Kind::ApprovalRequested,
            "User rejected Bash(rm -rf /)",
            "1",
        )]);
        let preview = preview(&commit);
        assert_eq!(preview.lead, Lead::Approval);
        assert!(preview.text.starts_with("Needs approval:"));
        assert!(preview.needs_attention);
    }

    #[test]
    fn a_decision_leads_when_nothing_blocks() {
        let commit = commit_of(vec![found(Kind::DecisionNeeded, "use sqlite", "1")]);
        let preview = preview(&commit);
        assert_eq!(preview.lead, Lead::Decision);
        assert!(preview.text.contains("use sqlite"));
        assert!(
            !preview.needs_attention,
            "a decision is not an attention kind"
        );
    }

    #[test]
    fn completion_reports_counts_and_the_next_action() {
        let commit = commit_of(vec![
            found(Kind::FileProduced, "/a", "1"),
            found(Kind::FileChanged, "/b", "2"),
            found(Kind::NextAction, "rerun the suite", "3"),
        ]);
        let preview = preview(&commit);
        assert_eq!(preview.lead, Lead::Completion);
        assert!(
            preview.text.starts_with("2 files changed"),
            "{}",
            preview.text
        );
        assert!(preview.text.contains("next: rerun the suite"));
        assert!(!preview.needs_attention);
    }

    #[test]
    fn completion_with_nothing_to_report_says_so_without_inventing_work() {
        let commit = commit_of(vec![]);
        let preview = preview(&commit);
        assert_eq!(preview.text, "Turn finished");
        assert_eq!(preview.lead, Lead::Completion);
    }

    #[test]
    fn the_preview_never_exceeds_the_summary_limit() {
        // D005's bound, enforced where the text is composed rather than at the door.
        let commit = commit_of(vec![found(Kind::Blocker, &"x".repeat(400), "1")]);
        assert!(preview(&commit).text.chars().count() <= PREVIEW_MAX_CHARS);
    }

    #[test]
    fn one_file_is_singular() {
        let commit = commit_of(vec![found(Kind::FileProduced, "/a", "1")]);
        assert!(preview(&commit).text.starts_with("1 file changed"));
    }
}

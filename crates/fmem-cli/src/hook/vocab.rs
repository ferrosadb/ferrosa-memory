//! The closed sets of ADR-001 §1–§2, as types.
//!
//! Every enumeration in the hook contract is closed: a value outside the set is a
//! refusal with a named reason, never a coercion to a default. That rule is the
//! reason this module exists at all — the extraction, the cursor and the notify
//! policy all key on these values, so a set that silently widened somewhere would
//! change what "one turn" means without touching any of them.
//!
//! The refusals are the ADR's own names (`unknown_harness`, `no_session`,
//! `no_turn_identity`, …) because those strings are what a person reads on stderr
//! and what the tests assert. Renaming one here renames it on screen.
//!
//! ADR sections: §1.2 (`kind`), §1.1 (`source`, `confidence`, `state`), §1.6
//! (`outcome`, `extraction.status`), §2.1 (`harness`). Decisions D046, D051.

use serde::{Deserialize, Serialize};
use std::fmt;

/// The five hook harnesses plus the two non-hook sources of a turn.
///
/// `alter-zero` is the sixth value added by D051; the coordinator's
/// `InspectableHarness::id` must spell it exactly this way, and a test there
/// asserts the intersection — the string is the wire form, the cursor directory
/// name and the harness segment of the session derivation all at once, so a
/// second spelling anywhere would split one session into two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Hermes,
    AlterZero,
    /// The share-sheet path (D035). Carries no harness session of its own; §5.3
    /// case 5 derives one from `(machine_id, capture_id)`.
    Shared,
    /// Legacy rows only. This build never produces it (D046): a hook invoked
    /// with no harness, or one outside the set, is refused.
    Unknown,
}

impl Harness {
    /// The closed set, in the ADR's order.
    pub const ALL: [Self; 6] = [
        Self::ClaudeCode,
        Self::Codex,
        Self::Hermes,
        Self::AlterZero,
        Self::Shared,
        Self::Unknown,
    ];

    /// The harnesses a `fmem hook` invocation may name. `shared` arrives through
    /// the control channel's `capture_turn`, and `unknown` is legacy-only, so
    /// neither is a legal `--harness` argument.
    pub const HOOKABLE: [Self; 4] = [Self::ClaudeCode, Self::Codex, Self::Hermes, Self::AlterZero];

    /// The wire form — the ADR's string, the doc's table column, the argument.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Hermes => "hermes",
            Self::AlterZero => "alter-zero",
            Self::Shared => "shared",
            Self::Unknown => "unknown",
        }
    }

    /// The value a `--harness` string names, or `None` outside the closed set.
    #[must_use]
    pub fn from_id(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|h| h.id() == value)
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// The seven artifact kinds (ADR §1.2). Adding an eighth is a vocabulary change
/// and needs an ADR amendment, not a new `match` arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    FileProduced,
    FileChanged,
    Blocker,
    ApprovalRequested,
    DecisionNeeded,
    QuestionOpen,
    NextAction,
}

impl Kind {
    pub const ALL: [Self; 7] = [
        Self::FileProduced,
        Self::FileChanged,
        Self::Blocker,
        Self::ApprovalRequested,
        Self::DecisionNeeded,
        Self::QuestionOpen,
        Self::NextAction,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::FileProduced => "file_produced",
            Self::FileChanged => "file_changed",
            Self::Blocker => "blocker",
            Self::ApprovalRequested => "approval_requested",
            Self::DecisionNeeded => "decision_needed",
            Self::QuestionOpen => "question_open",
            Self::NextAction => "next_action",
        }
    }

    /// The kinds §2.4 rung 2 can produce: the reply-derived three.
    ///
    /// The other four need tool-call evidence, which only a transcript carries, so
    /// a harness with no transcript (Hermes, and an alter-zero turn whose rollout
    /// was unreadable) must never claim them.
    #[must_use]
    pub const fn is_reply_derived(self) -> bool {
        matches!(
            self,
            Self::DecisionNeeded | Self::QuestionOpen | Self::NextAction
        )
    }

    /// Whether an artifact of this kind is what makes a turn need attention.
    ///
    /// This is the notify ordering of `hooks-and-artifacts.md` *Notify*: a blocker
    /// or an approval request leads, a decision next, completion last. It decides
    /// preview content, never whether to notify — that predicate is D045's, and
    /// it is on [`Outcome`].
    #[must_use]
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::Blocker | Self::ApprovalRequested)
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// What produced an artifact (ADR §1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    #[default]
    Deterministic,
    /// The `--analyze` pass. Always accompanied by a `model`.
    Llm,
    /// The share-sheet capture path.
    SharedCapture,
}

impl Source {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Llm => "llm",
            Self::SharedCapture => "shared-capture",
        }
    }
}

/// How much the extraction trusts itself about one artifact (ADR §1.1).
///
/// Per kind, not per call: a blocker read off a failed tool result is `Stated`
/// however shy the extractor is elsewhere. `unknown` exists for legacy rows only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Confidence {
    /// A transcript fact, or a lexicon marker.
    Stated,
    /// A shape the extractor inferred, or anything the LLM pass produced.
    #[default]
    Inferred,
    Unknown,
}

impl Confidence {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Stated => "stated",
            Self::Inferred => "inferred",
            Self::Unknown => "unknown",
        }
    }

    /// The confidence a kind carries when the deterministic pass produced it.
    ///
    /// `file_produced`, `file_changed`, `blocker` and `approval_requested` are
    /// transcript evidence and are always `Stated`; the reply-derived three are
    /// `Stated` only when a marker produced them, which the extractor decides per
    /// artifact. This is the default for the four that cannot vary.
    #[must_use]
    pub const fn for_kind(kind: Kind) -> Self {
        if kind.is_reply_derived() {
            Self::Inferred
        } else {
            Self::Stated
        }
    }
}

/// An artifact's stored lifecycle state (ADR §1.4).
///
/// `stale` is deliberately absent: it is computed at answer time from the age, and
/// a stored value is a validation error, so it cannot be represented here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArtifactState {
    #[default]
    Open,
    Answered,
    Approved,
    Done,
}

impl ArtifactState {
    pub const ALL: [Self; 4] = [Self::Open, Self::Answered, Self::Approved, Self::Done];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Answered => "answered",
            Self::Approved => "approved",
            Self::Done => "done",
        }
    }
}

/// How a turn ended (ADR §1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The default for a created turn. Not ended, never notifies.
    #[default]
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl Outcome {
    pub const ALL: [Self; 5] = [
        Self::Running,
        Self::Completed,
        Self::Failed,
        Self::Cancelled,
        Self::Interrupted,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    /// "This turn is over and its record is final" (D045).
    #[must_use]
    pub const fn ended(self) -> bool {
        !matches!(self, Self::Running)
    }

    /// "This turn may request a notification" (D045).
    ///
    /// Two predicates, not one. A cancelled or interrupted turn is *ended* and its
    /// record is final, but paging "done" for a run the person stopped is worse
    /// than a missed page, so it is not *notifiable*. `hooks-and-artifacts.md`
    /// called these two non-terminal; that sentence is corrected, and this pair of
    /// methods is where the correction lives.
    #[must_use]
    pub const fn notifiable(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// How well extraction went for one turn (ADR §1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExtractionStatus {
    Ok,
    /// Something was recovered, but less than a readable transcript would give —
    /// §2.4 rung 2, reply text with no tool evidence.
    Degraded,
    Failed,
}

impl ExtractionStatus {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
        }
    }
}

/// A per-invocation cap that was reached (ADR §1.1 `caps_hit`).
///
/// A hit is recorded on the turn, never swallowed: a silent cap is a turn that
/// claims to have been read whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cap {
    Read,
    Lines,
    Artifacts,
    Body,
    Title,
}

impl Cap {
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Lines => "lines",
            Self::Artifacts => "artifacts",
            Self::Body => "body",
            Self::Title => "title",
        }
    }
}

/// The whole-invocation refusals (ADR §1.1's "Missing or invalid value" column).
///
/// Each is a refusal of the *invocation*, not of one artifact: nothing is written,
/// because none of these has a value a turn could be keyed on. The strings are the
/// ADR's reasons verbatim, and they are what `fmem hook` prints on stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No `session_id`, and none derivable. D029.
    NoSession,
    /// No `turn_id` in the payload and none derivable from the transcript; without
    /// it the commit has no idempotency key.
    NoTurnIdentity,
    /// The machine is enrolled under no identity.
    NoMachineIdentity,
    /// The machine is enrolled to no person. An artifact nobody owns can never be
    /// shown to anyone.
    NoOwner,
    /// The harness is absent, or outside the closed set. Never recorded as
    /// `unknown` (D046).
    UnknownHarness(String),
    /// A caller supplied an `artifact_id`. Ids are derived (§1.3).
    ArtifactIdForbidden,
}

impl Refusal {
    /// The ADR's reason string.
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::NoSession => "no_session",
            Self::NoTurnIdentity => "no_turn_identity",
            Self::NoMachineIdentity => "no_machine_identity",
            Self::NoOwner => "no_owner",
            Self::UnknownHarness(_) => "unknown_harness",
            Self::ArtifactIdForbidden => "artifact_id_forbidden",
        }
    }

    /// What a person reads: the reason, and what to do about it.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::NoSession => {
                "the payload carries no session id and none could be derived".to_owned()
            }
            Self::NoTurnIdentity => {
                "the payload carries no turn id and the transcript has no entry id".to_owned()
            }
            Self::NoMachineIdentity => "this machine is enrolled under no identity".to_owned(),
            Self::NoOwner => "this machine is enrolled to no person".to_owned(),
            Self::UnknownHarness(got) => format!(
                "harness {got:?} is not one of {}. `unknown` is never recorded (ADR-001 \
                 §2.1): pass the harness that actually ran the turn",
                Harness::HOOKABLE
                    .iter()
                    .map(|h| h.id())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::ArtifactIdForbidden => {
                "artifact ids are derived from the turn, never supplied (ADR-001 §1.3)".to_owned()
            }
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for Refusal {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_harness_set_has_six_values_and_the_hook_set_four() {
        assert_eq!(Harness::ALL.len(), 6, "ADR-001 §2.1, D051");
        assert_eq!(
            Harness::HOOKABLE.len(),
            4,
            "shared and unknown never arrive here"
        );
        let ids: std::collections::BTreeSet<_> = Harness::ALL.iter().map(|h| h.id()).collect();
        assert_eq!(ids.len(), 6, "two harnesses must never share a spelling");
    }

    #[test]
    fn alter_zero_is_the_sixth_value_and_round_trips() {
        assert_eq!(Harness::from_id("alter-zero"), Some(Harness::AlterZero));
        assert_eq!(Harness::AlterZero.id(), "alter-zero");
    }

    #[test]
    fn an_unknown_harness_string_is_not_coerced_to_unknown() {
        // The trap this guards: `from_id("gemini")` returning `Unknown` would make
        // every unrecognised harness record the same legacy value instead of
        // refusing (D046).
        assert_eq!(Harness::from_id("gemini"), None);
        assert_eq!(Harness::from_id(""), None);
        assert_eq!(Harness::from_id("Alter Zero"), None);
    }

    #[test]
    fn the_seven_kinds_are_unique_and_only_three_are_reply_derived() {
        assert_eq!(Kind::ALL.len(), 7, "ADR-001 §1.2");
        let ids: std::collections::BTreeSet<_> = Kind::ALL.iter().map(|k| k.id()).collect();
        assert_eq!(ids.len(), 7);
        let reply: Vec<_> = Kind::ALL
            .iter()
            .copied()
            .filter(|k| k.is_reply_derived())
            .collect();
        assert_eq!(
            reply,
            vec![Kind::DecisionNeeded, Kind::QuestionOpen, Kind::NextAction],
            "ADR-001 §2.4 rung 2 is exactly these three"
        );
    }

    #[test]
    fn transcript_kinds_are_stated_and_reply_kinds_default_to_inferred() {
        assert_eq!(Confidence::for_kind(Kind::Blocker), Confidence::Stated);
        assert_eq!(Confidence::for_kind(Kind::FileProduced), Confidence::Stated);
        // Inferred is only the *default*; a marker raises it to Stated, which the
        // extractor decides per artifact.
        assert_eq!(
            Confidence::for_kind(Kind::DecisionNeeded),
            Confidence::Inferred
        );
    }

    #[test]
    fn terminal_and_notifiable_are_different_predicates() {
        // D045, and the sentence of `hooks-and-artifacts.md` it corrects.
        for outcome in [Outcome::Completed, Outcome::Failed] {
            assert!(outcome.ended());
            assert!(outcome.notifiable());
        }
        for outcome in [Outcome::Cancelled, Outcome::Interrupted] {
            assert!(outcome.ended(), "{outcome:?} is terminal");
            assert!(!outcome.notifiable(), "{outcome:?} must never page");
        }
        assert!(!Outcome::Running.ended());
        assert!(!Outcome::Running.notifiable());
    }

    #[test]
    fn only_the_two_attention_kinds_lead_a_preview() {
        assert!(Kind::Blocker.needs_attention());
        assert!(Kind::ApprovalRequested.needs_attention());
        for kind in [
            Kind::DecisionNeeded,
            Kind::QuestionOpen,
            Kind::NextAction,
            Kind::FileProduced,
            Kind::FileChanged,
        ] {
            assert!(!kind.needs_attention(), "{kind:?}");
        }
    }

    #[test]
    fn stale_is_not_a_storable_state() {
        // ADR §1.4: `stale` is rendered, never written. The type is the enforcement.
        let ids: Vec<_> = ArtifactState::ALL.iter().map(|s| s.id()).collect();
        assert_eq!(ids, ["open", "answered", "approved", "done"]);
        assert!(!ids.contains(&"stale"));
    }

    #[test]
    fn refusals_carry_the_adr_reason_strings() {
        assert_eq!(Refusal::NoSession.id(), "no_session");
        assert_eq!(Refusal::NoTurnIdentity.id(), "no_turn_identity");
        assert_eq!(Refusal::NoMachineIdentity.id(), "no_machine_identity");
        assert_eq!(Refusal::NoOwner.id(), "no_owner");
        assert_eq!(Refusal::UnknownHarness("x".into()).id(), "unknown_harness");
        assert_eq!(Refusal::ArtifactIdForbidden.id(), "artifact_id_forbidden");
    }

    #[test]
    fn the_harness_refusal_names_the_alternatives() {
        // A refusal that only says "bad harness" sends the person to the docs.
        let message = Refusal::UnknownHarness("gemini".into()).message();
        for harness in Harness::HOOKABLE {
            assert!(message.contains(harness.id()), "{message} names {harness}");
        }
        assert!(message.contains("gemini"));
    }
}

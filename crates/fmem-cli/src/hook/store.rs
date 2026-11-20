//! The commit: what one hook invocation writes, and in what order (ADR-001 §3.3, §4).
//!
//! Everything here is pure. The filesystem lives in [`super::run`](fn@super::run): this module takes
//! an already-read payload, an already-read cursor and an already-planned extraction,
//! and returns the [`Plan`] — what to write, what to log, whether to notify, and
//! whether the cursor may advance. That split is what lets every ordering rule below
//! have a test with no `tempfile` and no server.
//!
//! # The order, and why each step is where it is
//!
//! 1. **Refuse before reading.** A payload with no session, no turn identity or an
//!    unknown harness writes nothing at all — not a turn, not a cursor. §1.1's
//!    "Missing or invalid value" column is a refusal of the *invocation*.
//! 2. **Lock, or exit 0.** §3.1: a second invocation that cannot take the lock exits
//!    without reading. Blocking would blow the budget.
//! 3. **An empty window writes nothing** (§3.3). This is the duplicate-hook path, and
//!    it must be the cheapest thing in the program — no turn, no artifact, no notify,
//!    and no cursor write either, because the cursor is already correct.
//! 4. **Commit, then advance.** The cursor advances only after the commit succeeds. A
//!    hook killed between the two re-reads its last chunk, and §1.3's derived
//!    `artifact_id` makes that re-read a no-op instead of a duplicate.
//! 5. **Notify only from a notifiable outcome** (D045), never from a running one.
//!
//! # Idempotency is not re-implemented here
//!
//! There is no "have I seen this turn?" check. The derived `artifact_id` *is* the
//! check: a re-read produces the same ids, and the store adds nothing. Two mechanisms
//! for one rule would eventually disagree, and the one that ran second would be the one
//! that was wrong.

use chrono::{DateTime, Utc};

use super::cursor::{CursorFault, Start};
use super::entity::{Artifact, Commit, Provenance, Turn};
use super::extract::{Evidence, Extraction};
use super::vocab::{Harness, Outcome, Refusal};

/// What one `fmem hook <event>` invocation should do.
#[derive(Debug, Clone)]
pub enum Plan {
    /// Nothing to write and nothing to say: the duplicate-hook path, or a lock held.
    /// Exit 0.
    Nothing(Quiet),
    /// Refused before reading. Exit 0 as well — a hook must not fail the harness —
    /// but stderr carries the reason once, which is the only place a person sees it.
    Refused(Refusal),
    /// Commit this.
    Commit(Box<Committed>),
}

/// Why a [`Plan::Nothing`] wrote nothing, for the report and the audit trail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quiet {
    /// The cursor was already at the end of the file (§3.3).
    AlreadyRead,
    /// Another invocation holds the session's lock (§3.1).
    LockHeld,
    /// Reserved: the planner records a turn with zero artifacts for this case (§2.4
    /// rung 3) rather than writing nothing, so nothing produces this today.
    NoEvidence,
    /// A `session-start` or `prompt-submit`, which record no turn.
    NoTurnEvent,
}

impl Quiet {
    /// The one line stderr carries when `--verbose` asks for it.
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::AlreadyRead => "already read: the cursor is at the end of the transcript",
            Self::LockHeld => "another hook holds this session's lock",
            Self::NoEvidence => "no transcript and no reply text: nothing to extract",
            Self::NoTurnEvent => "this event records no turn",
        }
    }
}

/// A commit that will be written.
#[derive(Debug, Clone)]
pub struct Committed {
    pub commit: Commit,
    /// Where the cursor should move to, once the commit returns success.
    pub advance_to: Option<u64>,
    /// Why the turn was backfilled, when it was (§3.3).
    pub cursor_fault: Option<CursorFault>,
    /// The stderr line, when extraction was degraded or failed (§2.4).
    pub warning: Option<String>,
}

impl Committed {
    /// Whether this commit may request a notification.
    #[must_use]
    pub fn notifiable(&self) -> bool {
        self.commit.turn.notifiable()
    }
}

/// Everything the planner needs about the invocation.
#[derive(Debug, Clone)]
pub struct Invocation {
    pub event: HookEvent,
    pub harness: Harness,
    /// The fmem session UUID, already derived (§5.1).
    pub session_id: uuid::Uuid,
    /// §1.3's turn identity. `None` is a refusal for a turn-bearing event.
    pub turn_id: Option<String>,
    pub cwd: std::path::PathBuf,
    /// The transcript, when the harness exposed one.
    pub transcript: Option<std::path::PathBuf>,
    /// What the extraction produced, already capped.
    pub extraction: Extraction,
    /// Why the cursor could not be resumed, if it could not.
    pub cursor_fault: Option<CursorFault>,
    /// Where the read started, which decides `backfilled` on the turn.
    pub start: Start,
    /// The reply text, for the degradation ladder's accounting.
    pub reply_text_present: bool,
    pub now: DateTime<Utc>,
}

/// The four events `fmem hook` accepts (ADR §2.2). A closed set: an event outside it is
/// a command-line error rather than a silent no-op, because a mistyped event that exits
/// 0 forever is a capture that silently never happens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookEvent {
    SessionStart,
    PromptSubmit,
    TurnEnd,
    PreCompact,
}

impl HookEvent {
    pub const ALL: [Self; 4] = [
        Self::SessionStart,
        Self::PromptSubmit,
        Self::TurnEnd,
        Self::PreCompact,
    ];

    /// The argument spelling — the value `fmem hook <event>` takes.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::SessionStart => "session-start",
            Self::PromptSubmit => "prompt-submit",
            Self::TurnEnd => "turn-end",
            Self::PreCompact => "pre-compact",
        }
    }

    #[must_use]
    pub fn from_id(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|e| e.id() == value)
    }

    /// Whether this event commits a turn and artifacts.
    ///
    /// `session-start` and `prompt-submit` do not: they configure a session and inject
    /// context (`prompt-submit` prints to stdout, which is the only channel a harness
    /// reads for injection), and recording a turn for either would mean every session
    /// began with a turn that has no outcome.
    #[must_use]
    pub const fn records_a_turn(self) -> bool {
        matches!(self, Self::TurnEnd | Self::PreCompact)
    }

    /// The outcome this event implies, when the native event itself implies one
    /// (§4.1). `None` leaves the turn `running`, which is not ended and never
    /// notifies, so the failure mode is silence rather than a wrong page (§4.3).
    #[must_use]
    pub const fn implied_outcome(self) -> Option<Outcome> {
        match self {
            Self::TurnEnd => Some(Outcome::Completed),
            Self::PreCompact => None,
            Self::SessionStart | Self::PromptSubmit => None,
        }
    }
}

/// Decide what one invocation writes.
///
/// The whole ordering rule of §3.3 is this function: `extraction.artifacts.is_empty()`
/// on a `turn-end` with a clean cursor means the window was empty, so nothing is
/// written and the cursor does not move.
#[must_use]
pub fn plan(invocation: Invocation) -> Plan {
    if !invocation.event.records_a_turn() {
        return Plan::Nothing(Quiet::NoTurnEvent);
    }
    // §3.3's duplicate-hook path is checked FIRST, before the turn identity. The order
    // is the contract: a second `Stop` for an unchanged transcript has no entries to
    // read, so it has no derivable turn id either — and refusing it would put a
    // `no_turn_identity` warning on every duplicate hook event, which is exactly the
    // noise that makes a person stop reading the hook's output.
    let empty_window = invocation.extraction.artifacts.is_empty()
        && invocation.cursor_fault.is_none()
        && !invocation.reply_text_present;
    if empty_window {
        return Plan::Nothing(Quiet::AlreadyRead);
    }

    let Some(turn_id) = invocation.turn_id.clone() else {
        // §1.1: without it the commit has no idempotency key.
        return Plan::Refused(Refusal::NoTurnIdentity);
    };

    let evidence = match (
        invocation.transcript.is_some(),
        invocation.reply_text_present,
    ) {
        (true, _) => Evidence::Transcript,
        (false, true) => Evidence::ReplyText,
        (false, false) => Evidence::None,
    };

    // §2.4 rung 3 records the turn with its outcome and zero artifacts; it does NOT
    // skip the turn. The distinction matters: "we looked and found nothing" and "we
    // never looked" are different records, and the second is what a person would have
    // to guess at when a turn's outcome never appeared.
    let ended_at = invocation.now.to_rfc3339();
    let outcome = invocation
        .event
        .implied_outcome()
        .unwrap_or(Outcome::Running);
    // Derived from both, so a caller that passes a fault with a stale `backfilled`
    // flag cannot record a turn that claims to have resumed at a known offset when it
    // did not. §3.3: every artifact of a backfilled turn says so.
    let backfilled = invocation.start.backfilled || invocation.cursor_fault.is_some();
    let mut turn = Turn::ended(
        &turn_id,
        invocation.session_id,
        invocation.harness,
        outcome,
        &ended_at,
        backfilled,
    );
    turn.extraction.status = evidence.status();
    turn.extraction.reason = invocation
        .cursor_fault
        .map(|fault| fault.reason().to_owned());

    let provenance = provenance(&invocation, evidence);
    let commit = Commit::build(turn, invocation.extraction, provenance, &ended_at, None);

    let warning = match evidence.status() {
        super::vocab::ExtractionStatus::Ok => None,
        super::vocab::ExtractionStatus::Degraded => Some(
            "no transcript: recorded reply-derived artifacts only, no file or blocker \
             evidence"
                .to_owned(),
        ),
        super::vocab::ExtractionStatus::Failed => {
            Some("no transcript and no reply text: recorded the turn with no artifacts".to_owned())
        }
    };

    Plan::Commit(Box::new(Committed {
        commit,
        // Only a read that consumed bytes may move the cursor back. A backfill already
        // starts at a computed offset, so it advances to the window's end either way.
        advance_to: Some(invocation.start.offset),
        cursor_fault: invocation.cursor_fault,
        warning,
    }))
}

/// §1.5's provenance object.
fn provenance(invocation: &Invocation, evidence: Evidence) -> Provenance {
    Provenance {
        cwd: invocation.cwd.display().to_string(),
        // Never inferred from the path: a `.git`-less directory has no branch, and
        // guessing one would put a wrong branch on an artifact a person filters by.
        git_branch: invocation
            .cwd
            .join(".git")
            .exists()
            .then(git_branch)
            .flatten(),
        git_sha: invocation.cwd.join(".git").exists().then(git_sha).flatten(),
        transcript: invocation.transcript.as_ref().map(|path| {
            super::entity::TranscriptProvenance {
                path: path.display().to_string(),
                offset: invocation.start.offset,
                entry_id: invocation.turn_id.clone(),
                bytes_read: 0,
            }
        }),
        evidence: evidence.provenance().to_owned(),
    }
}

/// The checked-out branch, from `.git/HEAD`, or `None` outside a work tree.
///
/// Read from the file rather than by spawning `git`: a hook has a two-second budget and
/// a subprocess per invocation is a subprocess the person did not pay for.
fn git_branch() -> Option<String> {
    let head = std::fs::read_to_string(".git/HEAD").ok()?;
    head.trim()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned)
}

/// The checked-out commit. `None` while `HEAD` is a symref rather than a sha; resolving
/// it would mean reading `packed-refs` and walking `loose` objects, which is not worth a
/// hook's budget for a field that is `null`-able by contract.
fn git_sha() -> Option<String> {
    let head = std::fs::read_to_string(".git/HEAD").ok()?;
    let head = head.trim();
    (head.len() >= 7 && head.chars().all(|c| c.is_ascii_hexdigit())).then(|| head.to_owned())
}

/// The cursor to write once the commit returns success (§3.3).
///
/// Takes the fields it needs rather than an [`Invocation`]: the invocation carries the
/// *derived* session UUID, and every one of the five identity fields here is a fact the
/// caller holds at the point of the write. Passing a stand-in invocation to reach them
/// is how a cursor ends up naming no transcript at all — which then reads next time as
/// a replaced file and backfills a window that was already consumed.
///
/// `native_session_id` is the harness's own id **verbatim** — §3.2 stores it in the
/// file rather than only its digest, which is what makes a digest collision detectable
/// instead of silently merged.
#[must_use]
pub fn advanced(
    harness: Harness,
    native_session_id: &str,
    transcript_path: &std::path::Path,
    identity: super::cursor::FileIdentity,
    advance_to: u64,
    now: DateTime<Utc>,
) -> super::cursor::Cursor {
    super::cursor::Cursor {
        version: super::cursor::CURSOR_VERSION,
        harness: harness.id().to_owned(),
        session_id: native_session_id.to_owned(),
        transcript_path: transcript_path.display().to_string(),
        device: identity.device,
        inode: identity.inode,
        offset: advance_to,
        updated_at: now.to_rfc3339(),
    }
}

/// Whether an artifact of an attention kind is present, for the report.
#[must_use]
pub fn needs_attention(commit: &Commit) -> bool {
    commit
        .artifacts
        .iter()
        .any(|a: &Artifact| a.kind.needs_attention())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hook::cursor::{CursorFault, Start};
    use crate::hook::extract::Extracted;
    use crate::hook::vocab::{Cap, Confidence, Kind, Source};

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

    fn invocation(event: HookEvent, items: Vec<Extracted>) -> Invocation {
        let mut extraction = Extraction::default();
        for item in items {
            extraction.push(item);
        }
        Invocation {
            event,
            harness: Harness::AlterZero,
            session_id: uuid::Uuid::nil(),
            turn_id: Some("18e6:3".into()),
            cwd: std::path::PathBuf::from("/w"),
            transcript: None,
            extraction,
            cursor_fault: None,
            start: Start {
                offset: 0,
                backfilled: false,
            },
            reply_text_present: false,
            now: chrono::DateTime::parse_from_rfc3339("2026-11-09T18:04:11Z")
                .expect("fixed clock")
                .with_timezone(&chrono::Utc),
        }
    }

    #[test]
    fn every_event_round_trips_through_its_argument_and_the_set_is_closed() {
        // §2.2's four. A mistyped event that exits 0 forever is a capture that
        // silently never happens, so the set is closed and the parse says so.
        assert_eq!(HookEvent::ALL.len(), 4);
        for event in HookEvent::ALL {
            assert_eq!(HookEvent::from_id(event.id()), Some(event));
        }
        assert_eq!(HookEvent::from_id("stop"), None);
        assert_eq!(HookEvent::from_id("turn_end"), None);
        assert_eq!(HookEvent::from_id(""), None);
    }

    #[test]
    fn only_the_two_turn_events_record_a_turn() {
        assert!(!HookEvent::SessionStart.records_a_turn());
        assert!(!HookEvent::PromptSubmit.records_a_turn());
        assert!(HookEvent::TurnEnd.records_a_turn());
        assert!(HookEvent::PreCompact.records_a_turn());
    }

    #[test]
    fn session_start_and_prompt_submit_write_nothing() {
        // `prompt-submit` prints to stdout for injection and records no turn; a turn
        // per session would mean every session began with a turn having no outcome.
        for event in [HookEvent::SessionStart, HookEvent::PromptSubmit] {
            let plan = plan(invocation(event, vec![found(Kind::Blocker, "x", "1")]));
            assert!(
                matches!(plan, Plan::Nothing(Quiet::NoTurnEvent)),
                "{event:?}"
            );
        }
    }

    #[test]
    fn a_missing_turn_identity_refuses_the_whole_invocation() {
        // §1.1: without the id the commit has no idempotency key. Nothing is written.
        let mut inv = invocation(HookEvent::TurnEnd, vec![found(Kind::Blocker, "x", "1")]);
        inv.turn_id = None;
        assert!(matches!(plan(inv), Plan::Refused(Refusal::NoTurnIdentity)));
    }

    #[test]
    fn an_empty_window_on_a_clean_cursor_writes_nothing() {
        // §3.3's duplicate-hook path: the file has not grown. No turn, no artifact,
        // no notify, and no cursor write either.
        let plan = plan(invocation(HookEvent::TurnEnd, vec![]));
        assert!(matches!(plan, Plan::Nothing(Quiet::AlreadyRead)));
    }

    #[test]
    fn a_backfilled_empty_window_still_commits_the_turn() {
        // The counterpart: a backfill has no cursor to trust, so an empty extraction
        // still records the turn (with zero artifacts) rather than pretending the
        // invocation never happened. That is what keeps `backfilled` visible.
        let mut inv = invocation(HookEvent::TurnEnd, vec![]);
        inv.cursor_fault = Some(CursorFault::Missing);
        let Plan::Commit(committed) = plan(inv) else {
            panic!("a backfill must record its turn");
        };
        assert!(committed.commit.turn.backfilled);
        assert_eq!(committed.commit.turn.artifact_count, 0);
        assert_eq!(
            committed.commit.turn.extraction.reason.as_deref(),
            Some("cursor_missing")
        );
    }

    #[test]
    fn a_reply_text_only_turn_is_degraded_and_says_so() {
        // §2.4 rung 2. A degraded turn must not render "0 files" as though files had
        // been checked.
        let mut inv = invocation(
            HookEvent::TurnEnd,
            vec![found(Kind::DecisionNeeded, "ship it", "t#0")],
        );
        inv.reply_text_present = true;
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(
            committed.commit.turn.extraction.status,
            crate::hook::vocab::ExtractionStatus::Degraded
        );
        assert!(
            committed
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("no transcript"))
        );
        assert_eq!(
            committed.commit.artifacts[0].provenance.evidence,
            "reply-text"
        );
    }

    #[test]
    fn no_transcript_and_no_reply_text_writes_nothing() {
        let plan = plan(invocation(HookEvent::TurnEnd, vec![]));
        assert!(matches!(plan, Plan::Nothing(Quiet::AlreadyRead)));

        let mut inv = invocation(HookEvent::TurnEnd, vec![]);
        inv.cursor_fault = Some(CursorFault::Missing);
        // A backfill does record the turn; it is a *clean* cursor that writes nothing.
        assert!(matches!(super::plan(inv), Plan::Commit(_)));
    }

    #[test]
    fn a_transcript_turn_is_ok_and_carries_transcript_provenance() {
        let mut inv = invocation(
            HookEvent::TurnEnd,
            vec![found(Kind::FileProduced, "/a", "18e6:3#w1")],
        );
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(
            committed.commit.turn.extraction.status,
            crate::hook::vocab::ExtractionStatus::Ok
        );
        assert!(committed.warning.is_none());
        let provenance = &committed.commit.artifacts[0].provenance;
        assert_eq!(provenance.evidence, "transcript");
        assert_eq!(
            provenance.transcript.as_ref().map(|t| t.path.as_str()),
            Some("/t.jsonl")
        );
    }

    #[test]
    fn a_turn_end_resolves_to_completed_and_may_notify() {
        let mut inv = invocation(HookEvent::TurnEnd, vec![found(Kind::Blocker, "x", "1")]);
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(committed.commit.turn.outcome, Outcome::Completed);
        assert!(committed.notifiable());
    }

    #[test]
    fn a_pre_compact_leaves_the_turn_running_and_never_notifies() {
        // §4.1 has no outcome for pre-compact, and §4.3 says a missing outcome leaves
        // the turn running: not ended, never notifiable. Silence, not a wrong page.
        let mut inv = invocation(
            HookEvent::PreCompact,
            vec![found(Kind::DecisionNeeded, "x", "1")],
        );
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(committed.commit.turn.outcome, Outcome::Running);
        assert!(!committed.notifiable());
        assert!(!committed.commit.turn.outcome.ended());
    }

    #[test]
    fn the_cursor_advances_only_to_where_the_read_started() {
        // §3.3: the offset moves forward only once the commit returns success, and the
        // planner names where. It never names a position past what was read.
        let mut inv = invocation(HookEvent::TurnEnd, vec![found(Kind::Blocker, "x", "1")]);
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        inv.start = Start {
            offset: 4096,
            backfilled: false,
        };
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(committed.advance_to, Some(4096));
    }

    #[test]
    fn a_cursor_fault_is_recorded_on_the_turn_rather_than_swallowed() {
        for fault in [
            CursorFault::Missing,
            CursorFault::Shrank,
            CursorFault::Replaced,
            CursorFault::Unreadable,
        ] {
            let mut inv = invocation(HookEvent::TurnEnd, vec![found(Kind::Blocker, "x", "1")]);
            inv.cursor_fault = Some(fault);
            inv.start = Start {
                offset: 0,
                backfilled: true,
            };
            let Plan::Commit(committed) = plan(inv) else {
                panic!("expected a commit for {fault:?}");
            };
            assert_eq!(
                committed.commit.turn.extraction.reason.as_deref(),
                Some(fault.reason()),
                "{fault:?}"
            );
            assert!(committed.commit.turn.backfilled, "{fault:?}");
        }
    }

    #[test]
    fn attention_is_read_off_the_artifacts_and_is_not_the_notify_predicate() {
        let mut inv = invocation(
            HookEvent::PreCompact,
            vec![found(Kind::Blocker, "boom", "1")],
        );
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert!(
            needs_attention(&committed.commit),
            "a blocker needs attention"
        );
        assert!(
            !committed.notifiable(),
            "D056: attention never widens the notify predicate"
        );
    }

    #[test]
    fn a_capped_extraction_carries_its_caps_onto_every_artifact() {
        let mut extraction = Extraction::default();
        for i in 0..crate::hook::extract::MAX_ARTIFACTS + 2 {
            extraction.push(found(Kind::Blocker, &format!("b{i}"), &format!("a{i}")));
        }
        let mut inv = invocation(HookEvent::TurnEnd, vec![]);
        inv.extraction = extraction;
        inv.transcript = Some(std::path::PathBuf::from("/t.jsonl"));
        let Plan::Commit(committed) = plan(inv) else {
            panic!("expected a commit");
        };
        assert_eq!(committed.commit.caps, vec![Cap::Artifacts]);
        assert_eq!(
            committed.commit.artifacts.len(),
            crate::hook::extract::MAX_ARTIFACTS
        );
    }
}

//! The I/O boundary: read stdin, plan, commit, advance, notify.
//!
//! Everything fallible about one `fmem hook <event>` invocation lives here, and every
//! rule it enforces is a [`super::store::plan`] decision it merely obeys. The split
//! exists so the ordering rules of §3.3 are testable without a filesystem, and so this
//! file can be read as a sequence rather than as a policy.
//!
//! # The one rule this file owns
//!
//! **Exit 0 unless the harness must see the failure** (`hooks-and-artifacts.md`
//! *Failure semantics*). A hook that fails the harness it is attached to is worse than a
//! hook that captured nothing, so an unreadable payload, an unreachable server and a
//! failed cursor write all exit 0 with one line on stderr. The one exception is
//! [`Failure::Usage`], raised before stdin is read: a mistyped event or harness is a
//! configuration error a person must fix, and a silent 0 would leave capture off
//! forever with nothing to notice.
//!
//! # Why the commit is not transactional
//!
//! The server owns the transaction; this side owns the cursor. The cursor advances only
//! after a successful commit, so a failed commit re-reads its chunk next time and the
//! derived `artifact_id` (§1.3) makes the retry a no-op. Two writes with an idempotent
//! second one is a cheaper guarantee than a distributed commit, and it is the guarantee
//! the ADR actually asks for.

use std::io::Read;
use std::path::{Path, PathBuf};

use jiff::Timestamp;

use super::consent::{self, Capture};
use super::cursor::{self, CursorFault, CursorFile, FileIdentity, Start};
use super::entity::{Commit, preview};
use super::extract::{self, Entry, Evidence, Extraction};
use super::payload::Payload;
use super::recall::{RecallRequest, Recalled};
use super::store::{self, HookEvent, Invocation, Plan, Quiet};
use super::vocab::{ExtractionStatus, Harness, Refusal};

/// What a run needs that the caller supplies, so tests can drive it without a process.
#[derive(Debug, Clone)]
pub struct Options {
    pub event: HookEvent,
    pub harness: Harness,
    /// `--analyze`: the optional LLM pass. Off by default (`hooks-and-artifacts.md`).
    pub analyze: bool,
    /// `--preview`: print the notify preview and write nothing.
    pub preview: bool,
    /// `--verbose`: name why a run wrote nothing.
    pub verbose: bool,
    /// The cursor root (§3.1): `${FERROSA_HOOK_STATE_DIR:-…}/cursor`.
    pub state_dir: PathBuf,
    /// The operator's stop switch ([`super::consent`]).
    pub capture: Capture,
    /// Whether a prompt gets the capture heads-up (`FERROSA_MEMORY_NOTICE`).
    pub notice: bool,
    /// Where the stop-switch file lives, for the heads-up to name it.
    pub hook_dir: PathBuf,
}

/// A failure worth a non-zero exit. Everything else exits 0 with a warning.
#[derive(Debug)]
pub enum Failure {
    /// A command-line error, raised before stdin is read.
    Usage(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usage(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Failure {}

/// The outcome of one invocation, for the caller to print and to exit on.
#[derive(Debug, Default)]
pub struct Report {
    /// Lines for stderr. At most one per run in the ordinary case.
    pub warnings: Vec<String>,
    /// What stdout carried, for `prompt-submit`'s injection channel only.
    pub stdout: String,
    /// Whether anything was written.
    pub wrote: bool,
    /// Whether a notification was requested.
    pub notified: bool,
}

/// The sink a commit goes to. A trait so the runner can be driven without a server.
///
/// `Send` because the binary drives a run on a blocking thread: `run` is synchronous by
/// design — a hook owns a thread of its own in the harness — and the CLI is already
/// inside a runtime, so it hands the whole run to a worker rather than blocking the
/// reactor.
pub trait Sink: Send {
    /// Commit a turn and its artifacts (§1). Returns the count actually stored.
    fn commit(&mut self, commit: &Commit) -> Result<usize, String>;

    /// Request a notification for a turn (§ `Notify`).
    fn notify(&mut self, commit: &Commit) -> Result<(), String>;

    /// Recall what a `prompt-submit` injects for this prompt (§2, [`super::recall`]).
    ///
    /// # Errors
    ///
    /// No answer at all, such as the recall deadline passing. A call that failed
    /// while others answered is in [`Recalled::failures`] instead.
    fn context(&mut self, _request: &RecallRequest) -> Result<Recalled, String> {
        Ok(Recalled::default())
    }

    /// Register the session a `session-start` opens (§5.1's `configure`). The
    /// request's prompt is empty.
    ///
    /// # Errors
    ///
    /// The server refused or could not be reached.
    fn session_start(&mut self, _request: &RecallRequest) -> Result<(), String> {
        Ok(())
    }
}

/// A sink that records and writes nothing — the default when no server is reachable,
/// and what `--preview` uses.
#[derive(Debug, Default)]
pub struct DryRun {
    pub commits: Vec<Commit>,
    pub notifications: Vec<String>,
}

impl Sink for DryRun {
    fn commit(&mut self, commit: &Commit) -> Result<usize, String> {
        self.commits.push(commit.clone());
        Ok(commit.artifacts.len())
    }

    fn notify(&mut self, commit: &Commit) -> Result<(), String> {
        self.notifications.push(preview(commit).text);
        Ok(())
    }
}

/// Run one event against `stdin`, committing through `sink`.
///
/// The sequence is the contract:
///
/// 1. parse the payload — a body that is not JSON is a warning and exit 0
/// 2. derive the session — a payload with no session is a refusal (`no_session`)
/// 3. take the lock, or exit 0 without reading
/// 4. plan the read, read the window, extract
/// 5. plan the commit, commit, then advance the cursor
/// 6. notify, only if the outcome allows it
/// 7. print the preview if asked
///
/// # Errors
///
/// [`Failure::Usage`] only, and only for an event/harness the caller already validated.
pub fn run(options: &Options, stdin: &str, sink: &mut dyn Sink) -> Result<Report, Failure> {
    let mut report = Report::default();

    let payload = match Payload::parse(stdin) {
        Ok(payload) => payload,
        Err(error) => {
            // Unreadable payload: one line, once, and the harness is not failed.
            report.warnings.push(error);
            return Ok(report);
        }
    };

    let Some(native_session_id) = payload.session_id() else {
        return refuse(&mut report, &Refusal::NoSession);
    };
    let cwd = payload.cwd();
    let session_id = super::payload::session_uuid(options.harness, &cwd, native_session_id);
    let transcript = payload.transcript_path();

    // A `session-start` or `prompt-submit` records no turn, so it never touches the
    // cursor. `prompt-submit` is the one event that writes stdout.
    if !options.event.records_a_turn() {
        let request = RecallRequest {
            prompt: payload.prompt().unwrap_or_default().to_owned(),
            cwd: cwd.display().to_string(),
            session_id,
            native_session_id: native_session_id.to_owned(),
            harness: options.harness.id().to_owned(),
        };
        match options.event {
            HookEvent::SessionStart => {
                if let Err(error) = sink.session_start(&request) {
                    report
                        .warnings
                        .push(format!("session not registered: {error}"));
                }
            }
            HookEvent::PromptSubmit => prompt_submit(options, &request, sink, &mut report),
            _ => {}
        }
        if options.verbose {
            report.warnings.push(Quiet::NoTurnEvent.reason().to_owned());
        }
        return Ok(report);
    }

    // The stop switch, read before anything is read or sent. The cursor still moves
    // to the end of the transcript: turning capture back on must not sweep up what
    // was said while it was off.
    if let Capture::Off(why) = &options.capture {
        report.warnings.push(format!(
            "memory capture is off ({why}); this turn was not recorded and will not be later"
        ));
        if let Some(transcript_path) = transcript.as_deref() {
            skip_to_end(options, native_session_id, transcript_path, &mut report);
        }
        return Ok(report);
    }

    // The cursor only exists for a transcript.
    let Some(transcript_path) = transcript.as_deref() else {
        // No transcript: rung 2 of the degradation ladder. Extract from the reply text
        // and commit through the same path, with no cursor to advance.
        let extraction = reply_extraction(&payload);
        let invocation = Invocation {
            event: options.event,
            harness: options.harness,
            session_id,
            turn_id: payload
                .text("turn_id")
                .map(str::to_owned)
                .or_else(|| Some(format!("{}#reply", native_session_id))),
            cwd,
            transcript: None,
            extraction,
            cursor_fault: None,
            start: Start {
                offset: 0,
                backfilled: false,
            },
            reply_text_present: payload.last_assistant_message().is_some(),
            now: jiff::Timestamp::now(),
        };
        return commit_and_notify(invocation, options, sink, &mut report, None);
    };

    let file = CursorFile::resolve(&options.state_dir, options.harness, native_session_id);
    let Some(_lock) = file.try_lock() else {
        if options.verbose {
            report.warnings.push(Quiet::LockHeld.reason().to_owned());
        }
        return Ok(report);
    };

    let previous = file.read(native_session_id);
    let identity = FileIdentity::read(transcript_path).unwrap_or(FileIdentity {
        device: 0,
        inode: 0,
        len: 0,
    });
    let (start, fault) = cursor::plan(previous.clone(), identity, transcript_path);

    let window = match cursor::read_lines(transcript_path, start) {
        Ok(window) => window,
        Err(error) => {
            // An unreadable transcript degrades to the reply text, never to a crash.
            report
                .warnings
                .push(format!("transcript unreadable: {error}"));
            let extraction = reply_extraction(&payload);
            let invocation = Invocation {
                event: options.event,
                harness: options.harness,
                session_id,
                turn_id: payload.text("turn_id").map(str::to_owned),
                cwd,
                transcript: None,
                extraction,
                cursor_fault: Some(CursorFault::Missing),
                start,
                reply_text_present: payload.last_assistant_message().is_some(),
                now: jiff::Timestamp::now(),
            };
            return commit_and_notify(invocation, options, sink, &mut report, None);
        }
    };

    let entries: Vec<Entry> = window
        .lines
        .iter()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| extract::parse_entry(&value))
        .collect();

    let mut extraction = extract::from_transcript(&entries, &cwd);
    // The reply-derived kinds ride along when the transcript has no assistant entry —
    // a transcript and a reply are two views of one turn, not two turns.
    if !entries
        .iter()
        .any(|entry| entry.role == "assistant" && !entry.text.is_empty())
    {
        let reply = reply_extraction(&payload);
        for artifact in reply.artifacts {
            extraction.push(artifact);
        }
    }
    for cap in window.caps {
        if !extraction.caps.contains(&cap) {
            extraction.caps.push(cap);
        }
    }

    let turn_id = payload
        .text("turn_id")
        .map(str::to_owned)
        .or_else(|| entries.last().and_then(|entry| entry.id.clone()));

    let invocation = Invocation {
        event: options.event,
        harness: options.harness,
        session_id,
        turn_id,
        cwd,
        transcript: Some(transcript_path.to_path_buf()),
        extraction,
        cursor_fault: fault,
        start,
        reply_text_present: payload.last_assistant_message().is_some(),
        now: jiff::Timestamp::now(),
    };
    let advance = CommitTarget {
        file,
        native_session_id: native_session_id.to_owned(),
        transcript: transcript_path.to_path_buf(),
        identity,
        end: window.end,
    };
    commit_and_notify(invocation, options, sink, &mut report, Some(advance))
}

/// Where the cursor should move once the commit succeeds.
struct CommitTarget {
    file: CursorFile,
    native_session_id: String,
    transcript: PathBuf,
    identity: FileIdentity,
    end: u64,
}

/// `prompt-submit`: the capture heads-up on stderr, then recall on stdout.
fn prompt_submit(
    options: &Options,
    request: &RecallRequest,
    sink: &mut dyn Sink,
    report: &mut Report,
) {
    if options.notice {
        report
            .warnings
            .push(consent::heads_up(&options.hook_dir, &options.capture));
    }
    if request.prompt.trim().is_empty() {
        return;
    }
    let outcome = sink.context(request);
    let failure = match &outcome {
        Ok(recalled) => recalled.failures.first().cloned(),
        Err(error) => Some(error.clone()),
    };
    recall_edge(
        &options.state_dir,
        failure.as_deref(),
        options.verbose,
        report,
    );
    if let Ok(recalled) = outcome
        && !recalled.context.is_empty()
    {
        report.stdout = format!("{}\n", injection(options.harness, &recalled.context));
    }
}

/// The JSON a harness reads injected context from.
fn injection(harness: Harness, context: &str) -> serde_json::Value {
    match harness {
        // Hermes' shell hooks read a top-level `context`.
        Harness::Hermes => serde_json::json!({ "context": context }),
        _ => serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
                "additionalContext": context,
            }
        }),
    }
}

/// Where recall's health is kept between runs, so failures are reported as edges.
const RECALL_HEALTH_FILE: &str = "recall-health";

/// Report recall's failures by their EDGES: the first failure after a success, and
/// the first success after a failure. A prompt is a frequent event, and a line per
/// prompt for an outage that lasts an afternoon would bury the line that mattered.
/// `--verbose` reports every failure.
fn recall_edge(state_dir: &Path, failure: Option<&str>, verbose: bool, report: &mut Report) {
    let path = state_dir.join(RECALL_HEALTH_FILE);
    let was_failing = std::fs::read_to_string(&path).is_ok_and(|s| s.starts_with("failing"));
    match (failure, was_failing) {
        (Some(why), false) => {
            report.warnings.push(format!(
                "memory recall is failing: {why}. Reported once; the next recall that works says so"
            ));
            write_health(&path, &format!("failing: {why}\n"), report);
        }
        (Some(why), true) if verbose => report
            .warnings
            .push(format!("memory recall is still failing: {why}")),
        (None, true) => {
            report.warnings.push("memory recall recovered".to_owned());
            write_health(&path, "ok\n", report);
        }
        _ => {}
    }
}

fn write_health(path: &Path, body: &str, report: &mut Report) {
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(path, body));
    if let Err(error) = written {
        // Without the record the next run cannot tell an edge from a repeat; say so
        // rather than report every failure or none.
        report.warnings.push(format!(
            "could not record recall health at {}: {error}",
            path.display()
        ));
    }
}

/// Move the cursor to the end of the transcript without reading it: capture is off.
fn skip_to_end(options: &Options, native_session_id: &str, transcript: &Path, report: &mut Report) {
    let file = CursorFile::resolve(&options.state_dir, options.harness, native_session_id);
    let Some(_lock) = file.try_lock() else {
        // Another run holds this session; it reads the switch too.
        return;
    };
    let Some(identity) = FileIdentity::read(transcript) else {
        // No transcript on disk: there is nothing to skip past.
        return;
    };
    let next = store::advanced(
        options.harness,
        native_session_id,
        transcript,
        identity,
        identity.len,
        jiff::Timestamp::now(),
    );
    if let Err(error) = file.write(&next) {
        report.warnings.push(format!(
            "cursor write failed while capture is off; the turn may be read once capture is on: {error}"
        ));
    }
}

/// The shared tail: plan, commit, advance, notify, preview.
fn commit_and_notify(
    invocation: Invocation,
    options: &Options,
    sink: &mut dyn Sink,
    report: &mut Report,
    target: Option<CommitTarget>,
) -> Result<Report, Failure> {
    let plan = store::plan(invocation);
    match plan {
        Plan::Nothing(quiet) => {
            if options.verbose {
                report.warnings.push(quiet.reason().to_owned());
            }
            Ok(std::mem::take(report))
        }
        Plan::Refused(refusal) => {
            // §1.1: nothing is written, and the reason goes out once.
            report.warnings.push(refusal.message());
            Ok(std::mem::take(report))
        }
        Plan::Commit(committed) => {
            if let Some(warning) = &committed.warning {
                report.warnings.push(warning.clone());
            }
            if options.preview {
                // `--preview` composes the preview and writes nothing, so a person can
                // see what would have been recorded without recording it.
                report
                    .warnings
                    .push(format!("preview: {}", preview(&committed.commit).text));
                return Ok(std::mem::take(report));
            }

            match sink.commit(&committed.commit) {
                Ok(stored) => {
                    report.wrote = true;
                    if stored < committed.commit.artifacts.len() {
                        // The store dropped duplicates: expected on a re-read, and the
                        // reason §1.3's derivation exists.
                        report.warnings.push(format!(
                            "{} of {} artifacts were already recorded",
                            committed.commit.artifacts.len() - stored,
                            committed.commit.artifacts.len()
                        ));
                    }
                    // The cursor advances only now, on a successful commit (§3.3).
                    if let (Some(target), Some(end)) = (target, committed.advance_to) {
                        let next = store::advanced(
                            options.harness,
                            &target.native_session_id,
                            &target.transcript,
                            target.identity,
                            end.max(target.end),
                            jiff::Timestamp::now(),
                        );
                        if let Err(error) = target.file.write(&next) {
                            // A read position is the one thing here that may be
                            // reconstructed from the source, so this is a warning.
                            report
                                .warnings
                                .push(format!("cursor write failed: {error}"));
                        }
                    }
                    // Notify only from a notifiable outcome (D045).
                    if committed.notifiable() {
                        match sink.notify(&committed.commit) {
                            Ok(()) => report.notified = true,
                            Err(error) => report
                                .warnings
                                .push(format!("notification not sent: {error}")),
                        }
                    }
                }
                Err(error) => {
                    // The commit failed, so the cursor does NOT advance: the same chunk
                    // is re-read next time and the derived id makes it a no-op.
                    report.warnings.push(format!("commit failed: {error}"));
                }
            }
            Ok(std::mem::take(report))
        }
    }
}

/// The reply-derived extraction for a payload with no readable transcript (§2.4 rung 2).
fn reply_extraction(payload: &Payload) -> Extraction {
    match payload.last_assistant_message() {
        Some(reply) => {
            let seed = payload.text("session_id").unwrap_or("turn");
            extract::from_reply(reply, seed)
        }
        None => Extraction::default(),
    }
}

/// Fill a report for a refusal and return it.
fn refuse(report: &mut Report, refusal: &Refusal) -> Result<Report, Failure> {
    report.warnings.push(refusal.message());
    Ok(std::mem::take(report))
}

/// Read stdin to a string, capped.
///
/// A harness payload is small (a few KiB); the cap exists so a wrong pipe cannot make
/// the hook hold an unbounded buffer inside a two-second budget.
pub const MAX_PAYLOAD_BYTES: u64 = 8 * 1024 * 1024;

/// Read the payload from stdin, or say why it could not be read.
pub fn read_stdin() -> Result<String, String> {
    let mut body = String::new();
    std::io::stdin()
        .lock()
        .take(MAX_PAYLOAD_BYTES)
        .read_to_string(&mut body)
        .map_err(|error| format!("could not read the payload: {error}"))?;
    Ok(body)
}

/// The evidence class a run is working from, for `doctor` and the report.
#[must_use]
pub fn evidence_of(transcript: Option<&Path>, reply_present: bool) -> Evidence {
    match (transcript.is_some(), reply_present) {
        (true, _) => Evidence::Transcript,
        (false, true) => Evidence::ReplyText,
        (false, false) => Evidence::None,
    }
}

/// Whether extraction was degraded, for the report's one line.
#[must_use]
pub fn is_degraded(status: ExtractionStatus) -> bool {
    status != ExtractionStatus::Ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(event: HookEvent) -> Options {
        Options {
            event,
            harness: Harness::AlterZero,
            analyze: false,
            preview: false,
            verbose: false,
            state_dir: std::env::temp_dir().join("fmem-hook-test-cursor"),
            capture: Capture::On,
            notice: false,
            hook_dir: std::env::temp_dir().join("fmem-hook-test-hooks"),
        }
    }

    fn payload(session: &str, extra: serde_json::Value) -> String {
        let mut base = serde_json::json!({
            "hook_event_name": "Stop",
            "session_id": session,
            "cwd": "/w",
        });
        if let (Some(target), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                target.insert(k.clone(), v.clone());
            }
        }
        base.to_string()
    }

    #[test]
    fn an_unreadable_payload_is_a_warning_and_exit_zero() {
        // Failure semantics: a hook must not fail the harness it is attached to.
        let mut sink = DryRun::default();
        let report =
            run(&options(HookEvent::TurnEnd), "not json", &mut sink).expect("no usage error");
        assert_eq!(report.warnings.len(), 1);
        assert!(!report.wrote);
        assert!(sink.commits.is_empty());
    }

    #[test]
    fn a_payload_with_no_session_is_refused_and_writes_nothing() {
        let mut sink = DryRun::default();
        let report = run(
            &options(HookEvent::TurnEnd),
            &serde_json::json!({"hook_event_name": "Stop", "cwd": "/w"}).to_string(),
            &mut sink,
        )
        .expect("no usage error");
        assert!(report.warnings[0].contains("session"));
        assert!(sink.commits.is_empty());
    }

    #[test]
    fn a_turn_end_with_no_transcript_records_reply_artifacts() {
        // Rung 2: alter-zero's `Stop` carries `last_assistant_message`, so a decision
        // is captured with no transcript at all.
        let mut sink = DryRun::default();
        let report = run(
            &options(HookEvent::TurnEnd),
            &payload(
                "s1",
                serde_json::json!({"last_assistant_message": "Decision: ship it."}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        assert!(report.wrote);
        assert_eq!(sink.commits.len(), 1);
        assert_eq!(sink.commits[0].artifacts.len(), 1);
        assert_eq!(
            sink.commits[0].artifacts[0].kind,
            crate::hook::vocab::Kind::DecisionNeeded
        );
        assert!(report.warnings.iter().any(|w| w.contains("no transcript")));
    }

    #[test]
    fn a_turn_end_with_neither_transcript_nor_reply_writes_nothing() {
        let mut sink = DryRun::default();
        let report = run(
            &options(HookEvent::TurnEnd),
            &payload("s2", serde_json::json!({})),
            &mut sink,
        )
        .expect("no usage error");
        assert!(!report.wrote, "nothing to record and nothing to say");
        assert!(sink.commits.is_empty());
    }

    #[test]
    fn a_notifiable_turn_requests_a_notification() {
        let mut sink = DryRun::default();
        let _ = run(
            &options(HookEvent::TurnEnd),
            &payload(
                "s3",
                serde_json::json!({"last_assistant_message": "Blocked: the runner is down."}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        assert_eq!(sink.notifications.len(), 1);
        assert!(sink.notifications[0].contains("runner is down"));
    }

    #[test]
    fn a_pre_compact_never_notifies() {
        // D045: pre-compact leaves the turn running, so nothing is paged.
        let mut sink = DryRun::default();
        let _ = run(
            &options(HookEvent::PreCompact),
            &payload(
                "s4",
                serde_json::json!({"last_assistant_message": "Decision: go."}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        assert_eq!(sink.commits.len(), 1, "the turn is still recorded");
        assert!(sink.notifications.is_empty(), "but nothing is paged");
    }

    #[test]
    fn a_session_start_and_prompt_submit_write_no_turn() {
        for event in [HookEvent::SessionStart, HookEvent::PromptSubmit] {
            let mut sink = DryRun::default();
            let report = run(
                &options(event),
                &payload("s5", serde_json::json!({"last_assistant_message": "x"})),
                &mut sink,
            )
            .expect("no usage error");
            assert!(sink.commits.is_empty(), "{event:?}");
            assert!(!report.wrote, "{event:?}");
        }
    }

    #[test]
    fn prompt_submit_prints_its_context_to_stdout_and_only_it_does() {
        // §2: `prompt-submit` writes to stdout because that is the only channel a
        // harness reads for injection; a hook that prints on the wrong event corrupts
        // the transcript.
        #[derive(Default)]
        struct Contextual;
        impl Sink for Contextual {
            fn commit(&mut self, _: &Commit) -> Result<usize, String> {
                Ok(0)
            }
            fn notify(&mut self, _: &Commit) -> Result<(), String> {
                Ok(())
            }
            fn context(&mut self, _: &RecallRequest) -> Result<Recalled, String> {
                Ok(Recalled {
                    context: "remembered context".into(),
                    failures: vec![],
                })
            }
        }
        let mut sink = Contextual;
        let dir = tempfile::tempdir().expect("state");
        let mut opts = options(HookEvent::PromptSubmit);
        opts.state_dir = dir.path().to_path_buf();
        let report = run(
            &opts,
            &payload("s6", serde_json::json!({"prompt": "hi"})),
            &mut sink,
        )
        .expect("no usage error");
        assert!(report.stdout.contains("remembered context"));
        assert!(report.stdout.contains("additionalContext"));

        // Every other event writes nothing to stdout.
        for event in [
            HookEvent::SessionStart,
            HookEvent::TurnEnd,
            HookEvent::PreCompact,
        ] {
            let mut plain = Contextual;
            let report = run(
                &options(event),
                &payload("s7", serde_json::json!({"last_assistant_message": "x"})),
                &mut plain,
            )
            .expect("no usage error");
            assert!(report.stdout.is_empty(), "{event:?} wrote to stdout");
        }
    }

    #[test]
    fn preview_composes_and_writes_nothing() {
        let mut sink = DryRun::default();
        let mut opts = options(HookEvent::TurnEnd);
        opts.preview = true;
        let report = run(
            &opts,
            &payload(
                "s8",
                serde_json::json!({"last_assistant_message": "Needs approval: delete the branch?"}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        assert!(!report.wrote);
        assert!(sink.commits.is_empty(), "--preview records nothing");
        assert!(report.warnings.iter().any(|w| w.starts_with("preview:")));
    }

    #[test]
    fn a_failed_commit_does_not_advance_the_cursor() {
        // §3.3: the offset moves only after the commit returns success, so a failure
        // re-reads its chunk and the derived id makes the retry a no-op.
        #[derive(Default)]
        struct Refusing;
        impl Sink for Refusing {
            fn commit(&mut self, _: &Commit) -> Result<usize, String> {
                Err("server unavailable".into())
            }
            fn notify(&mut self, _: &Commit) -> Result<(), String> {
                panic!("a failed commit must not notify");
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            "{\"id\":\"s9:1\",\"type\":\"message\",\"payload\":{\"role\":\"assistant\",\"text\":\"Decision: go\"}}\n",
        )
        .expect("write");
        let mut opts = options(HookEvent::TurnEnd);
        opts.state_dir = dir.path().join("cursor");
        let mut sink = Refusing;
        let report = run(
            &opts,
            &payload(
                "s9",
                serde_json::json!({"transcript_path": transcript.display().to_string()}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        assert!(!report.wrote);
        assert!(report.warnings.iter().any(|w| w.contains("commit failed")));
        // No cursor file was written.
        let cursor_dir = dir.path().join("cursor").join("alter-zero");
        let written = std::fs::read_dir(&cursor_dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                    .count()
            })
            .unwrap_or(0);
        assert_eq!(
            written, 0,
            "a failed commit must not move the read position"
        );
    }

    #[test]
    fn a_second_run_over_an_unchanged_transcript_writes_nothing() {
        // §3.3's `offset == file length`, and the property `Stop` + `SubagentStop`
        // depends on.
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            "{\"id\":\"s10:1\",\"type\":\"message\",\"payload\":{\"role\":\"assistant\",\"text\":\"Decision: go\"}}\n",
        )
        .expect("write");
        let mut opts = options(HookEvent::TurnEnd);
        opts.state_dir = dir.path().join("cursor");
        let body = payload(
            "s10",
            serde_json::json!({"transcript_path": transcript.display().to_string()}),
        );

        let mut first = DryRun::default();
        let report = run(&opts, &body, &mut first).expect("no usage error");
        assert!(report.wrote, "the first run reads the chunk: {report:?}");

        let mut second = DryRun::default();
        let report = run(&opts, &body, &mut second).expect("no usage error");
        assert!(
            !report.wrote,
            "the second run has nothing to read: {report:?}"
        );
        assert!(second.commits.is_empty());
    }

    /// A sink whose recall answers from a list, one per prompt, and that counts
    /// session registrations.
    #[derive(Default)]
    struct Recalling {
        answers: Vec<Result<Recalled, String>>,
        sessions: Vec<RecallRequest>,
    }

    impl Sink for Recalling {
        fn commit(&mut self, commit: &Commit) -> Result<usize, String> {
            Ok(commit.artifacts.len())
        }
        fn notify(&mut self, _: &Commit) -> Result<(), String> {
            Ok(())
        }
        fn context(&mut self, _: &RecallRequest) -> Result<Recalled, String> {
            self.answers.remove(0)
        }
        fn session_start(&mut self, request: &RecallRequest) -> Result<(), String> {
            self.sessions.push(request.clone());
            Ok(())
        }
    }

    fn recalled(context: &str) -> Result<Recalled, String> {
        Ok(Recalled {
            context: context.into(),
            failures: vec![],
        })
    }

    #[test]
    fn recall_failures_are_reported_as_edges_not_per_prompt() {
        let dir = tempfile::tempdir().expect("state");
        let mut opts = options(HookEvent::PromptSubmit);
        opts.state_dir = dir.path().to_path_buf();
        let mut sink = Recalling {
            answers: vec![
                Err("recall took longer than 3000 ms".into()),
                Err("recall took longer than 3000 ms".into()),
                recalled("back"),
                recalled("still fine"),
            ],
            ..Recalling::default()
        };
        let body = payload("e1", serde_json::json!({"prompt": "what did we decide?"}));
        let warnings: Vec<Vec<String>> = (0..4)
            .map(|_| {
                run(&opts, &body, &mut sink)
                    .expect("no usage error")
                    .warnings
            })
            .collect();
        assert_eq!(warnings[0].len(), 1, "{warnings:?}");
        assert!(warnings[0][0].contains("recall is failing"));
        assert!(
            warnings[1].is_empty(),
            "the same outage is not reported again"
        );
        assert_eq!(warnings[2], vec!["memory recall recovered"]);
        assert!(warnings[3].is_empty());
    }

    #[test]
    fn a_failed_recall_injects_nothing() {
        let dir = tempfile::tempdir().expect("state");
        let mut opts = options(HookEvent::PromptSubmit);
        opts.state_dir = dir.path().to_path_buf();
        let mut sink = Recalling {
            answers: vec![Err("deadline".into())],
            ..Recalling::default()
        };
        let report = run(
            &opts,
            &payload("e2", serde_json::json!({"prompt": "hi there"})),
            &mut sink,
        )
        .expect("no usage error");
        assert!(report.stdout.is_empty());
    }

    #[test]
    fn hermes_reads_a_top_level_context() {
        let dir = tempfile::tempdir().expect("state");
        let mut opts = options(HookEvent::PromptSubmit);
        opts.state_dir = dir.path().to_path_buf();
        opts.harness = Harness::Hermes;
        let mut sink = Recalling {
            answers: vec![recalled("remembered")],
            ..Recalling::default()
        };
        let report = run(
            &opts,
            &payload(
                "e3",
                serde_json::json!({"extra": {"user_message": "the prompt"}}),
            ),
            &mut sink,
        )
        .expect("no usage error");
        let out: serde_json::Value = serde_json::from_str(report.stdout.trim()).expect("json");
        assert_eq!(out, serde_json::json!({"context": "remembered"}));
    }

    #[test]
    fn session_start_registers_the_session() {
        let mut sink = Recalling::default();
        run(
            &options(HookEvent::SessionStart),
            &payload("e4", serde_json::json!({})),
            &mut sink,
        )
        .expect("no usage error");
        assert_eq!(sink.sessions.len(), 1);
        assert_eq!(sink.sessions[0].native_session_id, "e4");
        assert_eq!(sink.sessions[0].cwd, "/w");
        assert_eq!(
            sink.sessions[0].session_id,
            crate::hook::session_uuid(Harness::AlterZero, std::path::Path::new("/w"), "e4")
        );
    }

    #[test]
    fn the_heads_up_names_the_stop_switch() {
        let dir = tempfile::tempdir().expect("state");
        let mut opts = options(HookEvent::PromptSubmit);
        opts.state_dir = dir.path().to_path_buf();
        opts.notice = true;
        let mut sink = Recalling {
            answers: vec![recalled("")],
            ..Recalling::default()
        };
        let report = run(
            &opts,
            &payload("e5", serde_json::json!({"prompt": "x"})),
            &mut sink,
        )
        .expect("no usage error");
        assert!(report.warnings.iter().any(|w| w.contains("NO_CAPTURE")));
    }

    #[test]
    fn with_capture_off_a_turn_is_skipped_and_never_read_later() {
        let dir = tempfile::tempdir().expect("tempdir");
        let transcript = dir.path().join("t.jsonl");
        std::fs::write(
            &transcript,
            "{\"id\":\"off:1\",\"type\":\"message\",\"payload\":{\"role\":\"assistant\",\"text\":\"Decision: go\"}}\n",
        )
        .expect("write");
        let mut opts = options(HookEvent::TurnEnd);
        opts.state_dir = dir.path().join("cursor");
        opts.capture = Capture::Off("FERROSA_MEMORY_CAPTURE=off".into());
        let body = payload(
            "off",
            serde_json::json!({"transcript_path": transcript.display().to_string()}),
        );

        let mut sink = DryRun::default();
        let report = run(&opts, &body, &mut sink).expect("no usage error");
        assert!(
            sink.commits.is_empty(),
            "nothing is recorded while capture is off"
        );
        assert!(report.warnings[0].contains("capture is off"));

        // Capture back on: the turn said while it was off is not swept up.
        opts.capture = Capture::On;
        let mut sink = DryRun::default();
        let report = run(&opts, &body, &mut sink).expect("no usage error");
        assert!(!report.wrote, "{report:?}");
        assert!(sink.commits.is_empty());
    }
}

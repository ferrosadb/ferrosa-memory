//! `fmem hook` — the one binary entry point a harness's lifecycle event calls.
//!
//! Replaces the five shell/Python wrappers and the 50,192-byte program they run
//! (`hooks-and-artifacts.md` *Why the scripts go*). Installed configuration becomes
//! a fixed command line, so upgrading `fmem` upgrades capture, and a payload field
//! this build does not recognise is a field it ignores rather than a crash inside a
//! script nobody updated.
//!
//! Specification: `specs/turn-notifications/hooks-and-artifacts.md`, frozen by
//! `adr-001-hook-artifact-and-join-contract.md` (decisions D043–D056).

pub mod consent;
pub mod cursor;
pub mod entity;
pub mod extract;
pub mod payload;
pub mod recall;
pub mod run;
pub mod sink;
pub mod store;
pub mod vocab;

pub use payload::{Payload, capture_session_uuid, session_key, session_uuid};
pub use run::{DryRun, Options, Report, Sink, read_stdin, run};
pub use sink::McpSink;
pub use store::{HookEvent, Invocation, Plan};
pub use vocab::{
    ArtifactState, Cap, Confidence, ExtractionStatus, Harness, Kind, Outcome, Refusal, Source,
};

#[cfg(test)]
mod formal_conformance {
    //! The Rust constants and the Lean model must not drift.
    //!
    //! `specs/turn-notifications/formal/lean4/TurnFormal/Hook.lean` mirrors these
    //! numbers and `Pipeline.lean` mirrors the older ones. A model that still says
    //! `2097152` after the product moved to a different window is a proof about a
    //! program that no longer exists — it reads as verification while verifying
    //! nothing. These tests are the seam: change a bound in the product and the
    //! build tells you to change the model in the same commit.
    //!
    //! The reverse direction (a model value with no product counterpart) cannot be
    //! caught from here; `tests/formal_conformance.rs` reads the `.lean` sources and
    //! asserts every mirrored literal is still present, which closes it.

    #[test]
    fn the_extraction_bounds_are_the_models() {
        // Hook.lean: `maxTitle`, `maxUri`, `MAX_ARTIFACTS`, `MAX_BODY_BYTES`.
        assert_eq!(super::extract::MAX_ARTIFACTS, 32);
        assert_eq!(super::extract::MAX_BODY_BYTES, 4096);
        assert_eq!(super::extract::MAX_TITLE_CHARS, 200);
        assert_eq!(super::extract::MAX_URI_CHARS, 1024);
    }

    #[test]
    fn the_cursor_bounds_are_the_models() {
        // Hook.lean: `backfillBytes`, `MAX_LINES`.
        assert_eq!(super::cursor::BACKFILL_BYTES, 2_097_152);
        assert_eq!(super::cursor::MAX_LINES, 20_000);
    }

    #[test]
    fn the_preview_bound_is_the_models() {
        // Pipeline.lean: `clipped`, whose ceiling is 139 (`< 140`, D005).
        assert_eq!(
            super::entity::PREVIEW_MAX_CHARS - 1,
            139,
            "Pipeline.lean's `clipped` bounds the rendered length at 139"
        );
    }

    #[test]
    fn the_closed_sets_have_the_models_arity() {
        // Hook.lean and Pipeline.lean both enumerate these; an eighth kind or a
        // seventh harness is an ADR amendment, not an edit here.
        assert_eq!(super::vocab::Kind::ALL.len(), 7);
        assert_eq!(super::vocab::Harness::ALL.len(), 6);
        assert_eq!(super::vocab::Harness::HOOKABLE.len(), 4);
        assert_eq!(super::vocab::Outcome::ALL.len(), 5);
        assert_eq!(super::vocab::ArtifactState::ALL.len(), 4);
    }

    #[test]
    fn no_server_is_an_error_not_a_dry_run_that_advances_the_cursor() {
        let settings = super::recall::RecallSettings::default;
        let refused = super::sink_for(
            false,
            Err("the default names an unknown server".into()),
            None,
            settings(),
        );
        let error = refused.err().expect("no client must not become a sink");
        assert!(error.contains("not recorded"), "{error}");
        assert!(error.contains("unknown server"), "{error}");
        // --preview records nothing anyway, so it needs no server.
        assert!(super::sink_for(true, Err("no server".into()), None, settings()).is_ok());
    }

    #[test]
    fn a_tenant_must_be_a_uuid_and_unset_is_none() {
        assert_eq!(super::tenant_from(None), Ok(None));
        assert_eq!(super::tenant_from(Some("  ")), Ok(None));
        assert_eq!(
            super::tenant_from(Some("9A5F8FBF-D842-4D30-8EA5-1AA931E618A8")),
            Ok(Some("9a5f8fbf-d842-4d30-8ea5-1aa931e618a8".to_owned()))
        );
        assert!(super::tenant_from(Some("tenant-one")).is_err());
    }

    #[test]
    fn the_identity_derivation_matches_the_python_reference() {
        // `session_uuid` is `uuid5(NAMESPACE_URL, …)` exactly as
        // `scripts/hooks/ferrosa-memory-turn-hook.py:442` computes it. §5.1 deletes
        // the Python copy when the Rust one lands; until then a divergence splits one
        // session in two, so the agreement is pinned.
        use crate::hook::{Harness, session_uuid};
        let derived = session_uuid(
            Harness::ClaudeCode,
            std::path::Path::new("/Users/k/src/project"),
            "abc123",
        );
        assert_eq!(derived.to_string(), "16cba180-ecbe-51fa-a8f5-c6c6b06e79ae");
    }
}

/// The options `fmem hook` builds from its arguments, so the binary holds no policy.
#[derive(Debug, Clone, Default)]
pub struct HookArgs {
    pub event: Option<String>,
    pub doctor: bool,
    pub harness: Option<String>,
    pub preview: bool,
    pub verbose: bool,
    pub state_dir: Option<std::path::PathBuf>,
}

/// The cursor root for this run (§3.1): `${FERROSA_HOOK_STATE_DIR:-…}/cursor`.
#[must_use]
pub fn state_dir(explicit: Option<&std::path::Path>) -> std::path::PathBuf {
    if let Some(dir) = explicit {
        return dir.join("cursor");
    }
    let base = std::env::var_os("FERROSA_HOOK_STATE_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .map(|home| home.join(".config").join("ferrosa-memory").join("hooks"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    base.join("cursor")
}

/// The memory client for a hook run, or why there is none.
pub fn client(
    root: &std::path::Path,
    system: Option<u16>,
) -> Result<crate::mcp::McpClient, String> {
    crate::mcp::client_for_command(root, None, system).map_err(|error| error.to_string())
}

/// The sink one run commits through, or why there is none.
///
/// `--preview` writes nothing, so it needs no server. Otherwise a missing client is
/// an `Err`, never a [`DryRun`]: a dry run reports every commit as stored, the
/// runner then advances the read cursor, and the chunk it skipped over is never
/// recorded anywhere. That is the silent loss this refuses.
///
/// # Errors
///
/// No preview, and no memory server could be chosen.
pub fn sink_for(
    preview: bool,
    client: Result<crate::mcp::McpClient, String>,
    tenant: Option<String>,
    recall: recall::RecallSettings,
) -> Result<Box<dyn Sink>, String> {
    if preview {
        return Ok(Box::new(DryRun::default()));
    }
    client
        .map_err(|error| format!("not recorded, no memory server: {error}"))
        .and_then(|client| {
            McpSink::new(client, tenant).map_err(|error| format!("not recorded: {error}"))
        })
        .map(|sink| Box::new(sink.with_recall(recall)) as Box<dyn Sink>)
}

/// The tenant a hook names to the server: `FERROSA_MEMORY_TENANT_ID` (what the agent
/// hook installer and the plugin's `tenant` option set), which must be a UUID.
///
/// Unset is `Ok(None)`: the server derives the tenant from the credential. The
/// Python hook fell back to a shared development tenant there, which the server
/// rejects for any other principal, so every ingest dropped; that fallback is not
/// carried over.
///
/// # Errors
///
/// Set but not a UUID. Sending it would be refused, and guessing another is worse.
pub fn tenant_from(value: Option<&str>) -> Result<Option<String>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(raw) => uuid::Uuid::parse_str(raw)
            .map(|tenant| Some(tenant.to_string()))
            .map_err(|_| format!("FERROSA_MEMORY_TENANT_ID={raw:?} is not a tenant UUID")),
    }
}

/// Read each hookable harness's configuration back and report what is wired (§2.3).
///
/// `wired` means the harness **will actually run** the hook. For alter-zero that is
/// more than "a command appears in a file": the app runs no hook a person has not
/// approved, and the approval lives outside the hook configuration in `trust.json`
/// (decision D054). A doctor that reads `hooks.json` and stops reports a green row for a
/// hook that has never executed — the silent-stop failure this command exists to catch.
#[must_use]
pub fn doctor_lines(home: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    for harness in Harness::HOOKABLE {
        for event in store::HookEvent::ALL {
            let (state, detail) = hook_state(home, harness, event);
            out.push(format!(
                "{:<12} {:<14} {:<15} {detail}",
                harness.id(),
                event.id(),
                state
            ));
        }
    }
    out
}

/// One `(harness, event)`'s state, as `fmem hook doctor` reports it.
///
/// The three non-`wired` states are `not-applicable` (§2.3: the harness emits no such
/// event), `pending-trust` (D054: configured but not approved), and `missing`.
fn hook_state(
    home: &std::path::Path,
    harness: Harness,
    event: store::HookEvent,
) -> (&'static str, String) {
    // Hermes emits no compaction event (§2.2 correction 3), so nothing can be wired.
    if harness == Harness::Hermes && event == store::HookEvent::PreCompact {
        return (
            "not-applicable",
            "hermes has no compaction event".to_owned(),
        );
    }
    // No harness emits an interrupt hook, and only `turn-end` would cover it.
    let config = match harness {
        Harness::AlterZero => home.join(".alter-zero").join("hooks.json"),
        Harness::ClaudeCode => home.join(".claude").join("settings.json"),
        Harness::Codex => home.join(".codex").join("hooks.json"),
        Harness::Hermes => home.join(".hermes").join("config.yaml"),
        _ => return ("not-applicable", "not a hook harness".to_owned()),
    };
    let Ok(body) = std::fs::read_to_string(&config) else {
        return ("missing", format!("no {}", config.display()));
    };
    // The four events map onto the harness's own names; a body naming none of them for
    // this event is not wired for it.
    let name = native_event_name(harness, event);
    if !body.contains(name) {
        return ("missing", format!("{} names no {name}", config.display()));
    }
    // Configured. For alter-zero that is not yet enough: the hook runs only once the
    // person approves it, and the approval is recorded separately.
    if harness == Harness::AlterZero {
        let trust = home.join(".alter-zero").join("trust.json");
        let approved = std::fs::read_to_string(&trust)
            .map(|body| body.contains(name))
            .unwrap_or(false);
        if !approved {
            return (
                "pending-trust",
                format!("configured in {}; approve it at startup", config.display()),
            );
        }
    }
    ("wired", format!("{}", config.display()))
}

/// The harness's own name for one of the four events (ADR-001 §2.2).
fn native_event_name(harness: Harness, event: store::HookEvent) -> &'static str {
    use store::HookEvent;
    match (harness, event) {
        (Harness::Hermes, HookEvent::SessionStart) => "on_session_start",
        (Harness::Hermes, HookEvent::PromptSubmit) => "pre_llm_call",
        (Harness::Hermes, HookEvent::TurnEnd) => "post_llm_call",
        (_, HookEvent::SessionStart) => "SessionStart",
        (_, HookEvent::PromptSubmit) => "UserPromptSubmit",
        (_, HookEvent::TurnEnd) => "Stop",
        (_, HookEvent::PreCompact) => "PreCompact",
    }
}

/// `fmem hook doctor` against this account's home.
pub fn doctor(_root: &std::path::Path, _system: Option<u16>) -> Result<Vec<String>, String> {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_owned())?;
    Ok(doctor_lines(&home))
}

/// The same, with an `anyhow` error so a binary can use `?` directly.
pub fn doctor_anyhow(root: &std::path::Path, system: Option<u16>) -> anyhow::Result<Vec<String>> {
    doctor(root, system).map_err(|error| anyhow::anyhow!(error))
}

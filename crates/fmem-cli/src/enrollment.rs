//! What a memory system records about being enrolled.
//!
//! Kept BESIDE the device key rather than inside it, so the key file keeps the
//! exact shape `memory-sync p2p-keygen` writes and `peer_cli::load_identity`
//! reads. `control-listen` and the peer commands go on working against the same
//! file; widening that struct would fork the format for no gain.
//!
//! This file holds no secret. The key next to it does.
//!
//! # One system, several consoles
//!
//! A memory system can be enrolled with more than one console (say
//! `console.fmem.ai` and `console.ent.ferrosa.ai`), always with the SAME device
//! key. Each enrollment is its own record, in the same shape:
//!
//! - `config/devices/<port>.enrollment.json` is the system's FIRST enrollment.
//!   It keeps exactly the shape and location fmem has always written, because
//!   other tools read it there: ferrosa-coordinator's `host_identity` counts the
//!   `*.enrollment.json` files in `config/devices` to find the host's one
//!   enrollment, and the installer's guest services read
//!   `43971.enrollment.json` for its `console_url`.
//! - `config/devices/<port>.enrollments/<console-host>.enrollment.json` holds
//!   every further one. A subdirectory, so the coordinator's flat scan still
//!   sees exactly one record per system.
//!
//! The contract string stays `ferrosa-memory.enrollment.v1`: the fields added
//! since (`gateway_url`, `gateway_source`) are optional and additive, so every
//! existing record is still a valid record and every existing reader (which
//! ignores unknown fields) still reads new ones. Bumping the contract would
//! make the coordinator refuse every host enrolled after this change.
//!
//! # Two Rust types for one file
//!
//! [`Enrollment`] keeps exactly its original eight fields, because the menu bar
//! agent (ferrosa-installer `fmem-menubar`) builds it with a struct literal and
//! links this crate by path at whatever ferrosa-memory tag its manifest pins.
//! A new field there would break that build. The gateway lives on
//! [`EnrollmentRecord`], which flattens an [`Enrollment`] and adds the gateway
//! fields: the same JSON, a wider type. [`load`]/[`save`] keep their original
//! signatures for those callers; [`parse`]/[`save_record`] carry the gateway.
//! [`save`] writes no gateway, so it is for NEW records only — overwriting a
//! record that has one with it would drop the gateway.
//!
//! Correctness: Correct when a recorded enrollment matches the key it sits
//! beside, a mismatch is refused rather than reported as enrolled, and adding a
//! console never rewrites or removes an enrollment already on disk.
//! Last revised: 2026-10-15
//! Last changed: Several consoles per system; the gateway URL is recorded.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::system::MemorySystem;

/// Where an enrollment's memory gateway URL came from.
///
/// Recorded beside the URL because the answer changes what an operator should
/// do when the gateway is wrong: a console-reported URL is fixed at the
/// console, an operator-typed one is fixed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewaySource {
    /// The console reported it when the device was approved.
    Console,
    /// `fmem login --gateway`, because the console reported none.
    Flag,
    /// `FMEM_GATEWAY_URL` at login, because the console reported none.
    Environment,
    /// `fmem set gateway`, after the fact.
    Operator,
}

impl GatewaySource {
    /// How to describe this in one short phrase.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Console => "reported by the console",
            Self::Flag => "from --gateway",
            Self::Environment => "from FMEM_GATEWAY_URL",
            Self::Operator => "set with `fmem set gateway`",
        }
    }
}

/// The non-secret record of an enrollment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    /// Schema marker, so a future format change is detectable rather than
    /// silently misread.
    pub contract: String,
    /// MCP port of the memory system this belongs to.
    pub system_port: u16,
    /// Device id the gateway assigned.
    pub device_id: String,
    /// Fingerprint the gateway derived. Checked against the local key on read.
    pub fingerprint: String,
    /// What it enrolled as. Immutable server-side (trust D15).
    pub kind: String,
    /// Label it enrolled under.
    pub label: String,
    /// Account it bound to, for display.
    pub email: Option<String>,
    /// Console origin it enrolled against, so an operator can see which
    /// control plane a system belongs to without guessing.
    pub console_url: String,
}

impl Enrollment {
    /// The stable id this enrollment is listed and selected by:
    /// `<console-host>@<port>`, e.g. `console.fmem.ai@43971`.
    #[must_use]
    pub fn server_id(&self) -> String {
        server_id(&self.console_url, self.system_port)
    }
}

/// An enrollment record as stored: the [`Enrollment`] plus its memory gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentRecord {
    #[serde(flatten)]
    pub enrollment: Enrollment,
    /// The memory gateway this enrollment's signed requests go to.
    ///
    /// `None` on every record written before fmem recorded it, and on one
    /// whose console reported none with no explicit fallback given. Nothing
    /// substitutes a built-in host for it: see [`GatewaySource`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_url: Option<String>,
    /// Where [`EnrollmentRecord::gateway_url`] came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_source: Option<GatewaySource>,
}

impl EnrollmentRecord {
    /// See [`Enrollment::server_id`].
    #[must_use]
    pub fn server_id(&self) -> String {
        self.enrollment.server_id()
    }
}

/// `<console-host>@<port>`: the id of the enrollment of system `port` with the
/// console at `console_url`.
#[must_use]
pub fn server_id(console_url: &str, port: u16) -> String {
    format!("{}@{port}", console_key(console_url))
}

/// The console's host, with its port when it is not the scheme's default.
///
/// `https://console.fmem.ai/` -> `console.fmem.ai`;
/// `http://127.0.0.1:5555` -> `127.0.0.1:5555`. A value that does not parse as
/// a URL is used as written, minus scheme and slashes, so an odd record is
/// still listed under something recognisable rather than dropped.
#[must_use]
pub fn console_key(console_url: &str) -> String {
    let trimmed = console_url.trim();
    if let Ok(url) = reqwest::Url::parse(trimmed)
        && let Some(host) = url.host_str()
    {
        return match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        }
        .to_ascii_lowercase();
    }
    trimmed
        .split("://")
        .last()
        .unwrap_or(trimmed)
        .trim_matches('/')
        .to_ascii_lowercase()
}

/// Whether two console origins name the same console.
///
/// Compared on scheme, host and port, so `https://console.fmem.ai/` and
/// `https://CONSOLE.fmem.ai` are one console. Two DIFFERENT hostnames for one
/// control plane (a custom domain and its Fly name) are not recognised as the
/// same: nothing local can know that, and the console would mint a second
/// device row for the second name.
#[must_use]
pub fn same_console(a: &str, b: &str) -> bool {
    match (reqwest::Url::parse(a.trim()), reqwest::Url::parse(b.trim())) {
        (Ok(a), Ok(b)) => a.origin() == b.origin(),
        _ => a
            .trim()
            .trim_end_matches('/')
            .eq_ignore_ascii_case(b.trim().trim_end_matches('/')),
    }
}

/// Normalise and check a memory gateway URL: http(s), a host, no credentials,
/// no query, no trailing slash.
///
/// # Errors
///
/// A value that is not such a URL, with the reason.
pub fn normalize_gateway(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    let parsed =
        reqwest::Url::parse(trimmed).map_err(|e| format!("{trimmed:?} is not a URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(format!("{trimmed:?} is not an http(s) URL with a host"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("a gateway URL must not embed a credential".to_string());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(format!("{trimmed:?} must not carry a query or fragment"));
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Why a gateway backfill did not record anything.
#[derive(Debug, thiserror::Error)]
pub enum BackfillError {
    #[error("asking the console for its memory gateway failed: {0}")]
    Console(#[from] crate::device_auth::AuthError),
    #[error("the console reported a memory gateway that is unusable: {0}")]
    Unusable(String),
    #[error(transparent)]
    Save(#[from] EnrollmentError),
}

/// Fill in a missing gateway from the record's own console.
///
/// For records written before fmem recorded gateways: asks
/// `GET {console}/v1/device-auth/config` and, when it answers, writes the URL
/// to the record at `path` with [`GatewaySource::Console`]. Returns the updated
/// record, or `None` when the console does not serve that route (an older
/// console). A record that already has a gateway is returned unchanged.
///
/// # Errors
///
/// The console answered with something other than a usable URL or a 404, or
/// the record could not be written.
pub async fn backfill_gateway(
    client: &reqwest::Client,
    path: &Path,
    record: &EnrollmentRecord,
) -> Result<Option<EnrollmentRecord>, BackfillError> {
    if record.gateway_url.is_some() {
        return Ok(Some(record.clone()));
    }
    let Some(reported) =
        crate::device_auth::console_config(client, &record.enrollment.console_url).await?
    else {
        return Ok(None);
    };
    let url = normalize_gateway(&reported).map_err(BackfillError::Unusable)?;
    let updated = EnrollmentRecord {
        gateway_url: Some(url),
        gateway_source: Some(GatewaySource::Console),
        ..record.clone()
    };
    save_record(path, &updated)?;
    Ok(Some(updated))
}

/// The gateway an enrollment is recorded with, and every warning about how it
/// was chosen. Warnings are for the operator's screen, not for a log only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayChoice {
    pub url: Option<String>,
    pub source: Option<GatewaySource>,
    pub warnings: Vec<String>,
}

/// Decide which gateway URL to record for a new enrollment.
///
/// Precedence: what the console reported, then `--gateway`, then
/// `FMEM_GATEWAY_URL`. The console wins because it is the control plane that
/// actually enrolled the device; an explicit value that disagrees with it is
/// reported, not silently dropped. With none of the three there is NO URL —
/// a built-in host is exactly the default that once put a production machine
/// on the development control plane (see `settings`).
#[must_use]
pub fn choose_gateway(
    console: Option<&str>,
    flag: Option<&str>,
    environment: Option<&str>,
) -> GatewayChoice {
    let mut warnings = Vec::new();
    let console = console.map(str::trim).filter(|v| !v.is_empty());
    let console = match console.map(normalize_gateway) {
        Some(Ok(url)) => Some(url),
        Some(Err(reason)) => {
            warnings.push(format!(
                "the console reported a memory gateway that is unusable ({reason}); ignoring it"
            ));
            None
        }
        None => None,
    };
    let explicit = [
        (flag, GatewaySource::Flag, "--gateway"),
        (environment, GatewaySource::Environment, "FMEM_GATEWAY_URL"),
    ];
    let mut fallback: Option<(String, GatewaySource)> = None;
    for (value, source, name) in explicit {
        let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
            continue;
        };
        match normalize_gateway(value) {
            Ok(url) => {
                if fallback.is_none() {
                    fallback = Some((url, source));
                }
            }
            Err(reason) => warnings.push(format!("{name} is unusable ({reason}); ignoring it")),
        }
    }

    if let Some(url) = console {
        if let Some((other, source)) = &fallback
            && other != &url
        {
            warnings.push(format!(
                "{} says {other}, but the console reported {url}. Recording the console's.",
                if *source == GatewaySource::Flag {
                    "--gateway"
                } else {
                    "FMEM_GATEWAY_URL"
                }
            ));
        }
        return GatewayChoice {
            url: Some(url),
            source: Some(GatewaySource::Console),
            warnings,
        };
    }
    match fallback {
        Some((url, source)) => {
            warnings.push(format!(
                "the console did not report a memory gateway; recording {url} {}",
                source.describe()
            ));
            GatewayChoice {
                url: Some(url),
                source: Some(source),
                warnings,
            }
        }
        None => {
            warnings.push(
                "the console did not report a memory gateway, and none was given with \
                 --gateway or FMEM_GATEWAY_URL. The enrollment is recorded WITHOUT one; \
                 commands that talk to the gateway will refuse until you run \
                 `fmem set gateway <id> <url>`."
                    .to_string(),
            );
            GatewayChoice {
                url: None,
                source: None,
                warnings,
            }
        }
    }
}

/// The current schema marker.
pub const CONTRACT: &str = "ferrosa-memory.enrollment.v1";

/// The marker written before the spelling was normalised to `enrollment`.
///
/// Accepted on read, never written. Records with it exist on real machines —
/// the first memory system was enrolled under it — and refusing them would
/// report an enrolled system as unenrolled, which makes the next `fmem login`
/// mint a SECOND device row for one system. Rejecting a readable record is
/// worse than the inconsistent spelling it was written with.
const LEGACY_CONTRACT: &str = "ferrosa-memory.enrolment.v1";

#[derive(Debug, thiserror::Error)]
pub enum EnrollmentError {
    #[error("writing {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path} is not a readable enrollment record: {reason}")]
    Malformed { path: PathBuf, reason: String },
    #[error(
        "{path} records fingerprint {recorded} but the key beside it is {actual}. \
         The record and the key have diverged; delete the record and enroll again."
    )]
    Mismatch {
        path: PathBuf,
        recorded: String,
        actual: String,
    },
    #[error("{path} is an enrollment record, but there is no device key at {key}")]
    NoKey { path: PathBuf, key: PathBuf },
    #[error("{path} already exists; this system is already enrolled with that console")]
    Exists { path: PathBuf },
}

/// Write the record, atomically.
///
/// Write-then-rename for the same reason the key file uses it: a crash
/// mid-write must not leave a half-parsed record that reads as a corrupt
/// enrollment for a device that is actually fine.
pub fn save(path: &Path, record: &Enrollment) -> Result<(), EnrollmentError> {
    write_json(path, record)
}

/// Write a full record, gateway included, atomically.
pub fn save_record(path: &Path, record: &EnrollmentRecord) -> Result<(), EnrollmentError> {
    write_json(path, record)
}

fn write_json<T: Serialize>(path: &Path, record: &T) -> Result<(), EnrollmentError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| EnrollmentError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let json = serde_json::to_vec_pretty(record).map_err(|e| EnrollmentError::Malformed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &json).map_err(|source| EnrollmentError::Io {
        path: tmp.clone(),
        source,
    })?;
    std::fs::rename(&tmp, path).map_err(|source| EnrollmentError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Read the record, verifying it belongs to the key beside it.
///
/// `actual_fingerprint` is derived from the key file this record sits next to.
/// A mismatch means the key was regenerated without the record being cleared,
/// which would otherwise report a system as enrolled under an identity it can
/// no longer sign for — the failure would surface much later as a gateway
/// refusing every request.
pub fn load(path: &Path, actual_fingerprint: &str) -> Result<Option<Enrollment>, EnrollmentError> {
    let Some(record) = parse(path)? else {
        return Ok(None);
    };
    verify(path, &record.enrollment, actual_fingerprint)?;
    Ok(Some(record.enrollment))
}

/// Read and parse a record WITHOUT checking it against a key.
///
/// Separate from [`load`] so a record that fails verification can still be
/// LISTED under the console it names, as a problem, rather than vanishing from
/// the inventory the operator is using to find it.
pub fn parse(path: &Path) -> Result<Option<EnrollmentRecord>, EnrollmentError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(EnrollmentError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let record: EnrollmentRecord =
        serde_json::from_slice(&bytes).map_err(|e| EnrollmentError::Malformed {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
    let contract = &record.enrollment.contract;
    if contract != CONTRACT && contract != LEGACY_CONTRACT {
        return Err(EnrollmentError::Malformed {
            path: path.to_path_buf(),
            reason: format!("unknown contract {contract:?}, expected {CONTRACT}"),
        });
    }
    Ok(Some(record))
}

/// Check a parsed record against the fingerprint of the key beside it.
pub fn verify(
    path: &Path,
    record: &Enrollment,
    actual_fingerprint: &str,
) -> Result<(), EnrollmentError> {
    if record.fingerprint.eq_ignore_ascii_case(actual_fingerprint) {
        return Ok(());
    }
    Err(EnrollmentError::Mismatch {
        path: path.to_path_buf(),
        recorded: record.fingerprint.clone(),
        actual: actual_fingerprint.to_string(),
    })
}

/// One enrollment record found on disk for a system.
#[derive(Debug)]
pub struct Located {
    /// The file it was read from.
    pub path: PathBuf,
    /// Whether this is the system's primary `<port>.enrollment.json`.
    pub primary: bool,
    /// The record, when it parsed. Present even when [`Located::problem`] is
    /// set for a key mismatch, so it can be listed by the console it names.
    pub record: Option<EnrollmentRecord>,
    /// Why this record cannot be used as-is, if it cannot.
    pub problem: Option<EnrollmentError>,
}

impl Located {
    /// The record, only when it parsed AND matches the key.
    #[must_use]
    pub fn usable(&self) -> Option<&EnrollmentRecord> {
        if self.problem.is_some() {
            return None;
        }
        self.record.as_ref()
    }
}

/// Every enrollment record `system` has, primary first, each verified against
/// `fingerprint` when one is given.
///
/// `fingerprint` is `None` when the system has no key: every record found is
/// then reported as a problem, because a record with no key beside it cannot
/// sign anything.
///
/// # Errors
///
/// Only when the additional-enrollments directory exists and cannot be read. A
/// record that is malformed or diverged is returned with its problem set, never
/// skipped.
pub fn load_all(
    root: &Path,
    system: &MemorySystem,
    fingerprint: Option<&str>,
) -> Result<Vec<Located>, EnrollmentError> {
    let mut paths = vec![(system.enrollment_path(root), true)];
    let dir = system.additional_enrollments_dir(root);
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            let mut extra = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|source| EnrollmentError::Io {
                    path: dir.clone(),
                    source,
                })?;
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(".enrollment.json"))
                {
                    extra.push((path, false));
                }
            }
            extra.sort();
            paths.extend(extra);
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => return Err(EnrollmentError::Io { path: dir, source }),
    }

    let mut found = Vec::new();
    for (path, primary) in paths {
        let located = match parse(&path) {
            Ok(None) => continue,
            Ok(Some(record)) => {
                let problem = match fingerprint {
                    Some(fp) => verify(&path, &record.enrollment, fp).err(),
                    None => Some(EnrollmentError::NoKey {
                        path: path.clone(),
                        key: system.key_path(root),
                    }),
                };
                Located {
                    path,
                    primary,
                    record: Some(record),
                    problem,
                }
            }
            Err(problem) => Located {
                path,
                primary,
                record: None,
                problem: Some(problem),
            },
        };
        found.push(located);
    }
    Ok(found)
}

/// Record a NEW enrollment for `system`, never replacing one.
///
/// The first enrollment goes to the primary file; every later one to the
/// additional directory, named by its console. Returns where it was written.
///
/// # Errors
///
/// An enrollment for that console already on disk, or a write failure.
pub fn add(
    root: &Path,
    system: &MemorySystem,
    record: &EnrollmentRecord,
) -> Result<PathBuf, EnrollmentError> {
    let primary = system.enrollment_path(root);
    let path = if primary.exists() {
        system.additional_enrollments_dir(root).join(format!(
            "{}.enrollment.json",
            file_key(&record.enrollment.console_url)
        ))
    } else {
        primary
    };
    if path.exists() {
        return Err(EnrollmentError::Exists { path });
    }
    save_record(&path, record)?;
    Ok(path)
}

/// The console key as a file name: `:` is not portable in one.
fn file_key(console_url: &str) -> String {
    console_key(console_url)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Remove one enrollment record of `system`.
///
/// When the primary record is removed and others remain, the first remaining
/// one is MOVED into the primary file, so a reader of
/// `<port>.enrollment.json` (the coordinator, the installer) still finds the
/// system enrolled. Returns the promoted record's console, if one was.
///
/// # Errors
///
/// Removing or moving a file failed. Nothing is silently left half-done: the
/// error names the file.
pub fn remove(
    root: &Path,
    system: &MemorySystem,
    target: &Path,
) -> Result<Option<String>, EnrollmentError> {
    let primary = system.enrollment_path(root);
    let was_primary = target == primary;
    std::fs::remove_file(target).map_err(|source| EnrollmentError::Io {
        path: target.to_path_buf(),
        source,
    })?;
    if !was_primary {
        return Ok(None);
    }
    let survivors = load_all(root, system, None)?;
    let Some(next) = survivors.into_iter().find(|l| !l.primary) else {
        return Ok(None);
    };
    let destination = system.canonical_enrollment_path(root);
    std::fs::rename(&next.path, &destination).map_err(|source| EnrollmentError::Io {
        path: next.path.clone(),
        source,
    })?;
    Ok(Some(next.record.map_or_else(
        || next.path.display().to_string(),
        |r| r.enrollment.console_url,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Built with a struct literal of exactly the original eight fields: that
    /// literal compiling IS the source-compatibility guarantee the menu bar
    /// agent relies on. Do not add a field here to make a test pass.
    fn record(fingerprint: &str) -> Enrollment {
        Enrollment {
            contract: CONTRACT.to_string(),
            system_port: 43971,
            device_id: "11111111-1111-4111-8111-111111111111".to_string(),
            fingerprint: fingerprint.to_string(),
            kind: "memory".to_string(),
            label: "studio:43971".to_string(),
            email: Some("ben@example.com".to_string()),
            console_url: "https://example.test".to_string(),
        }
    }

    fn full(fingerprint: &str, console: &str) -> EnrollmentRecord {
        let mut enrollment = record(fingerprint);
        enrollment.console_url = console.to_string();
        EnrollmentRecord {
            enrollment,
            gateway_url: None,
            gateway_source: None,
        }
    }

    /// A record with a gateway: the full type round-trips it, and the original
    /// `load` (the menu bar's) still reads the same file, ignoring the gateway.
    #[test]
    fn a_gateway_round_trips_and_the_original_reader_still_reads_the_file() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        let mut written = full("aa", "https://console.fmem.ai");
        written.gateway_url = Some("https://gw.example".into());
        written.gateway_source = Some(GatewaySource::Console);
        save_record(&path, &written).expect("save");

        assert_eq!(parse(&path).expect("parse"), Some(written.clone()));
        let original = load(&path, "aa").expect("load").expect("present");
        assert_eq!(original, written.enrollment);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"gateway_source\": \"console\""), "{text}");
    }

    #[test]
    fn a_record_round_trips() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("devices").join("43971.enrollment.json");
        let written = record("aa");

        save(&path, &written).expect("save");
        let read = load(&path, "aa").expect("load").expect("present");
        assert_eq!(read, written);
    }

    /// Absent is a normal answer, not an error: a system that has never
    /// enrolled is the starting state.
    #[test]
    fn a_missing_record_is_not_an_error() {
        let tmp = tempfile::tempdir().expect("tmp");
        let got = load(&tmp.path().join("nope.json"), "aa").expect("no error");
        assert!(got.is_none());
    }

    /// The check that matters. A regenerated key with a stale record would
    /// report the system as enrolled under an identity it can no longer sign
    /// for, and the symptom would appear much later as the gateway refusing
    /// every request.
    #[test]
    fn a_record_that_does_not_match_its_key_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        save(&path, &record("aa")).expect("save");

        match load(&path, "bb") {
            Err(EnrollmentError::Mismatch {
                recorded, actual, ..
            }) => {
                assert_eq!(recorded, "aa");
                assert_eq!(actual, "bb");
            }
            other => panic!("expected a mismatch, got {other:?}"),
        }
    }

    /// Fingerprints are hex; case must not make a record look foreign.
    #[test]
    fn the_fingerprint_check_ignores_case() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        save(&path, &record("abcdef")).expect("save");

        assert!(load(&path, "ABCDEF").expect("load").is_some());
    }

    /// The pre-rename spelling is still readable.
    ///
    /// A record written before `enrolment` became `enrollment` describes a live
    /// device. Refusing it would report that system as unenrolled and send the
    /// next login to enroll it a second time.
    #[test]
    fn the_legacy_contract_spelling_is_still_accepted() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        let mut legacy = record("aa");
        legacy.contract = LEGACY_CONTRACT.to_string();
        save(&path, &legacy).expect("save");

        let read = load(&path, "aa").expect("load").expect("present");
        assert_eq!(read.contract, LEGACY_CONTRACT);
    }

    /// An unknown contract is refused, not best-effort parsed. A future format
    /// read as this one would produce a confidently wrong record.
    #[test]
    fn an_unknown_contract_is_refused() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        let mut future = record("aa");
        future.contract = "ferrosa-memory.enrollment.v99".to_string();
        save(&path, &future).expect("save");

        match load(&path, "aa") {
            Err(EnrollmentError::Malformed { reason, .. }) => {
                assert!(reason.contains("v99"), "{reason}");
            }
            other => panic!("expected malformed, got {other:?}"),
        }
    }

    /// The error must tell the operator how to recover, because the fix
    /// (delete the record) is not guessable.
    #[test]
    fn the_mismatch_error_says_how_to_recover() {
        let err = EnrollmentError::Mismatch {
            path: PathBuf::from("/x/43971.enrollment.json"),
            recorded: "aa".into(),
            actual: "bb".into(),
        };
        let message = err.to_string();
        assert!(message.contains("delete the record"), "{message}");
        assert!(message.contains("enroll again"), "{message}");
    }

    /// Garbage on disk is named as such, with its path.
    #[test]
    fn a_corrupt_record_names_the_file() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        std::fs::write(&path, b"{not json").expect("write");

        match load(&path, "aa") {
            Err(EnrollmentError::Malformed { path: p, .. }) => assert_eq!(p, path),
            other => panic!("expected malformed, got {other:?}"),
        }
    }

    /// A record exactly as fmem 0.30 wrote it (no gateway fields) still reads,
    /// with no gateway — the migration of enrollment records is "none needed".
    #[test]
    fn a_record_written_before_gateways_were_recorded_still_reads() {
        let tmp = tempfile::tempdir().expect("tmp");
        let path = tmp.path().join("43971.enrollment.json");
        std::fs::write(
            &path,
            br#"{"contract":"ferrosa-memory.enrollment.v1","system_port":43971,
                "device_id":"d","fingerprint":"aa","kind":"memory","label":"l",
                "email":null,"console_url":"https://console.fmem.ai"}"#,
        )
        .expect("write");
        let read = parse(&path).expect("parse").expect("present");
        assert!(read.gateway_url.is_none() && read.gateway_source.is_none());
        assert_eq!(read.server_id(), "console.fmem.ai@43971");

        // Saving it back without a gateway writes no gateway keys at all, so
        // the bytes other tools read keep their shape.
        save_record(&path, &read).expect("save");
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(!text.contains("gateway"), "{text}");
    }

    #[test]
    fn console_keys_are_host_and_explicit_port() {
        assert_eq!(console_key("https://console.fmem.ai/"), "console.fmem.ai");
        assert_eq!(console_key("http://127.0.0.1:5555"), "127.0.0.1:5555");
        assert_eq!(
            console_key("https://CONSOLE.fmem.ai:443"),
            "console.fmem.ai"
        );
        assert!(same_console(
            "https://console.fmem.ai/",
            "https://CONSOLE.fmem.ai"
        ));
        assert!(!same_console(
            "https://console.fmem.ai",
            "https://console.dev.fmem.ai"
        ));
    }

    /// The console's answer wins; a disagreeing explicit value is reported;
    /// with nothing, there is NO gateway and a warning says so.
    #[test]
    fn the_gateway_choice_prefers_the_console_and_never_invents_one() {
        let both = choose_gateway(Some("https://gw.c/"), Some("https://gw.f"), None);
        assert_eq!(both.url.as_deref(), Some("https://gw.c"));
        assert_eq!(both.source, Some(GatewaySource::Console));
        assert!(both.warnings.iter().any(|w| w.contains("--gateway")));

        let flag = choose_gateway(None, Some("https://gw.f"), Some("https://gw.e"));
        assert_eq!(flag.url.as_deref(), Some("https://gw.f"));
        assert_eq!(flag.source, Some(GatewaySource::Flag));
        assert!(!flag.warnings.is_empty(), "a fallback is never silent");

        let env = choose_gateway(None, None, Some("https://gw.e"));
        assert_eq!(env.source, Some(GatewaySource::Environment));

        let none = choose_gateway(None, None, None);
        assert!(none.url.is_none() && none.source.is_none());
        assert!(none.warnings.iter().any(|w| w.contains("fmem set gateway")));

        let junk = choose_gateway(Some("not a url"), None, None);
        assert!(junk.url.is_none());
        assert!(junk.warnings.iter().any(|w| w.contains("unusable")));
    }

    /// The first enrollment is the primary file; a second goes beside it in the
    /// subdirectory; removing the primary promotes the survivor into its place.
    #[test]
    fn add_never_replaces_and_remove_promotes() {
        let tmp = tempfile::tempdir().expect("tmp");
        let system = MemorySystem {
            port: 43971,
            config_path: None,
        };
        let a = full("aa", "https://console.fmem.ai");
        let b = full("aa", "https://console.ent.ferrosa.ai");

        let first = add(tmp.path(), &system, &a).expect("add a");
        assert_eq!(first, system.canonical_enrollment_path(tmp.path()));
        let second = add(tmp.path(), &system, &b).expect("add b");
        assert_eq!(
            second,
            system
                .additional_enrollments_dir(tmp.path())
                .join("console.ent.ferrosa.ai.enrollment.json")
        );
        assert!(matches!(
            add(tmp.path(), &system, &b),
            Err(EnrollmentError::Exists { .. })
        ));

        let all = load_all(tmp.path(), &system, Some("aa")).expect("load all");
        assert_eq!(all.len(), 2);
        assert!(all[0].primary && all.iter().all(|l| l.usable().is_some()));

        let promoted = remove(tmp.path(), &system, &first).expect("remove a");
        assert_eq!(promoted.as_deref(), Some("https://console.ent.ferrosa.ai"));
        let left = load_all(tmp.path(), &system, Some("aa")).expect("load all");
        assert_eq!(left.len(), 1);
        assert!(left[0].primary);
        assert_eq!(
            left[0]
                .record
                .as_ref()
                .map(|r| r.enrollment.console_url.as_str()),
            Some("https://console.ent.ferrosa.ai")
        );
    }

    /// Without a key, every record is a problem, and still listed.
    #[test]
    fn records_without_a_key_are_problems_not_omissions() {
        let tmp = tempfile::tempdir().expect("tmp");
        let system = MemorySystem {
            port: 43971,
            config_path: None,
        };
        add(tmp.path(), &system, &full("aa", "https://example.test")).expect("add");
        let all = load_all(tmp.path(), &system, None).expect("load");
        assert_eq!(all.len(), 1);
        assert!(matches!(
            all[0].problem,
            Some(EnrollmentError::NoKey { .. })
        ));
        assert!(all[0].record.is_some());
    }
}

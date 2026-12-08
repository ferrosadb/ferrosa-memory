//! Every memory server `fmem` knows, which one is the default, and their names.
//!
//! # The model
//!
//! A memory server is one of three kinds, each with a STABLE id:
//!
//! | kind       | id                          | where it comes from                                  |
//! |------------|-----------------------------|------------------------------------------------------|
//! | local      | `local:43971`               | a `[server] http_port` config, or a key/record under `config/devices` |
//! | enrollment | `console.fmem.ai@43971`     | an enrollment record of that system with that console |
//! | remote     | `remote:gpu.local:8080`     | `fmem remote add`                                    |
//!
//! Local systems and enrollments are DISCOVERED from disk every time — the
//! records stay the source of truth, so there is no second copy to drift. The
//! registry `config/servers.toml` holds only what nothing else records:
//!
//! ```toml
//! schema_version = 2
//!
//! [default]
//! server = "console.fmem.ai@43971"
//! tenant = "acme"            # optional; not yet validated against the server
//!
//! [names]
//! "console.fmem.ai@43971" = "Studio (prod)"
//!
//! [[remotes]]
//! id = "remote:gpu-memory.local:8080"
//! url = "http://gpu-memory.local:8080/"
//! ```
//!
//! Names are human labels, editable with `fmem set name`; ids never change. Any
//! command that takes a server accepts either, and a name two servers share is
//! REFUSED rather than resolved to whichever came first.
//!
//! `config/fmem.toml`'s `[console] url` is not a server: it is which console
//! `fmem login` enrolls with when `--console` is not given. A console becomes a
//! server here once a system is enrolled with it.
//!
//! # Versions and migration
//!
//! Schema 1 is the layout before this registry: HTTP remotes and their default
//! in `config/remotes.toml`. Schema 2 is `servers.toml` above. Migration is an
//! ordered chain (`1 -> 2`, and each later step after it), run on first load,
//! announced on stderr, and data-preserving: the file it replaces is renamed to
//! `remotes.toml.v1-migrated`, never deleted. Enrollment records are not
//! migrated at all — see `enrollment` for why their shape is unchanged.
//!
//! Correctness: Correct when every server on disk is listed (a broken one as a
//! problem, never dropped), selection by id or name is exact or refused, and
//! no migration loses a byte of what it replaces.
//! Last revised: 2026-10-15
//! Last changed: Created (t_982b7c43).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::enrollment::{self, EnrollmentRecord, GatewaySource};
use crate::system::{self, MemorySystem};

/// The registry schema this build writes.
pub const SCHEMA_VERSION: u32 = 2;

/// The default server, and optionally a tenant on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultSelection {
    /// A server id.
    pub server: String,
    /// A tenant on that server, by name or short id, exactly as given.
    ///
    /// Stored and shown, but NOT yet validated: the server-side tenant listing
    /// it will be checked against does not exist yet. Output says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
}

/// One HTTP remote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    pub id: String,
    pub url: String,
}

/// `config/servers.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registry {
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<DefaultSelection>,
    #[serde(default)]
    pub names: BTreeMap<String, String>,
    #[serde(default)]
    pub remotes: Vec<Remote>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            default: None,
            names: BTreeMap::new(),
            remotes: Vec::new(),
        }
    }
}

#[must_use]
pub fn registry_path(root: &Path) -> PathBuf {
    root.join("config").join("servers.toml")
}

fn legacy_remotes_path(root: &Path) -> PathBuf {
    root.join("config").join("remotes.toml")
}

fn legacy_backup_path(root: &Path) -> PathBuf {
    root.join("config").join("remotes.toml.v1-migrated")
}

/// Load the registry, migrating an older layout first.
///
/// # Errors
///
/// A registry that cannot be read or parsed, one written by a newer fmem, or a
/// migration step that fails. None of these fall back to an empty registry:
/// an empty one would read as "no default, no remotes" while both exist.
pub fn load(root: &Path) -> Result<Registry> {
    let path = registry_path(root);
    match fs::read_to_string(&path) {
        Ok(text) => {
            let registry: Registry =
                toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
            if registry.schema_version > SCHEMA_VERSION {
                bail!(
                    "{} is schema {}, written by a newer fmem; this one understands up to {}. \
                     Upgrade fmem rather than letting an older one misread it.",
                    path.display(),
                    registry.schema_version,
                    SCHEMA_VERSION
                );
            }
            if registry.schema_version < SCHEMA_VERSION {
                bail!(
                    "{} claims schema {}, which was never written as servers.toml",
                    path.display(),
                    registry.schema_version
                );
            }
            Ok(registry)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => migrate(root, 1),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Run every migration step from `from` up to [`SCHEMA_VERSION`], in order.
fn migrate(root: &Path, from: u32) -> Result<Registry> {
    let mut version = from;
    let mut registry = Registry::default();
    // Bounded by the schema number: each step advances it by exactly one.
    while version < SCHEMA_VERSION {
        registry = match version {
            1 => migrate_v1_to_v2(root)?,
            other => bail!("no migration from registry schema {other}"),
        };
        version += 1;
    }
    Ok(registry)
}

/// The shape of `config/remotes.toml` (schema 1).
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct LegacyRegistry {
    default: Option<String>,
    servers: Vec<LegacyRemote>,
}

#[derive(Debug, Deserialize)]
struct LegacyRemote {
    name: String,
    url: String,
}

/// Schema 1 -> 2: `remotes.toml` becomes `servers.toml`.
///
/// Each remote keeps its URL and gets an id from it; its old alias becomes its
/// name when it differs from the host the id already shows; the old default
/// (an alias) becomes the default server. The old file is renamed, not
/// deleted. With no `remotes.toml` there is nothing to migrate and nothing is
/// written.
fn migrate_v1_to_v2(root: &Path) -> Result<Registry> {
    let legacy_path = legacy_remotes_path(root);
    let text = match fs::read_to_string(&legacy_path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Registry::default()),
        Err(e) => return Err(e).with_context(|| format!("read {}", legacy_path.display())),
    };
    let legacy: LegacyRegistry = toml::from_str(&text)
        .with_context(|| format!("parse {} for migration", legacy_path.display()))?;

    let mut registry = Registry::default();
    for old in &legacy.servers {
        let url = normalize_remote_url(&old.url).with_context(|| {
            format!(
                "migrating remote '{}' from {}",
                old.name,
                legacy_path.display()
            )
        })?;
        let id = remote_id(&url);
        if let Some(clash) = registry.remotes.iter().find(|r| r.id == id) {
            bail!(
                "cannot migrate {}: '{}' ({}) and another remote ({}) both become {id}. \
                 Remove one with an older fmem, or edit the file, then run this again.",
                legacy_path.display(),
                old.name,
                url,
                clash.url
            );
        }
        if old.name != url.host_str().unwrap_or_default() {
            registry.names.insert(id.clone(), old.name.clone());
        }
        registry.remotes.push(Remote {
            id,
            url: url.to_string(),
        });
    }
    if let Some(default) = &legacy.default {
        match legacy
            .servers
            .iter()
            .zip(&registry.remotes)
            .find(|(old, _)| old.name == *default)
        {
            Some((_, remote)) => {
                registry.default = Some(DefaultSelection {
                    server: remote.id.clone(),
                    tenant: None,
                });
            }
            None => eprintln!(
                "fmem: WARNING: {} named default '{default}', which is not one of its remotes; \
                 no default is carried over.",
                legacy_path.display()
            ),
        }
    }

    save(root, &registry)?;
    let backup = legacy_backup_path(root);
    if backup.exists() {
        bail!(
            "migrated {} to {}, but {} already exists, so the original was left in place. \
             Move one of them aside; the new registry is already in use.",
            legacy_path.display(),
            registry_path(root).display(),
            backup.display()
        );
    }
    fs::rename(&legacy_path, &backup).with_context(|| {
        format!(
            "migrated to {}, but could not keep the original as {}",
            registry_path(root).display(),
            backup.display()
        )
    })?;
    eprintln!(
        "fmem: migrated {} (registry schema 1) to {} (schema {SCHEMA_VERSION}); the original is kept as {}.",
        legacy_path.display(),
        registry_path(root).display(),
        backup.display()
    );
    Ok(registry)
}

/// Write the registry atomically, owner-only.
///
/// # Errors
///
/// Any filesystem failure, naming the file.
pub fn save(root: &Path, registry: &Registry) -> Result<()> {
    let path = registry_path(root);
    let parent = path.parent().context("registry path has no parent")?;
    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("secure {}", parent.display()))?;
    }
    let contents = toml::to_string_pretty(registry).context("serialize the server registry")?;
    let temp = path.with_extension(format!("toml.tmp.{}", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .with_context(|| format!("create {}", temp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .with_context(|| format!("secure {}", temp.display()))?;
    }
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = written.and_then(|()| fs::rename(&temp, &path)) {
        discard_temp(&temp);
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

/// Best-effort removal of a temp file on a path that is already failing.
/// Its own failure is reported, not swallowed: a stray temp file is harmless,
/// but an operator wondering why one exists deserves the reason.
fn discard_temp(temp: &Path) {
    if let Err(e) = fs::remove_file(temp)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!("fmem: could not remove {}: {e}", temp.display());
    }
}

/// Parse a remote host or URL. Hostnames default to `https://`.
///
/// # Errors
///
/// Anything that is not an http(s) URL with a host, or that embeds a
/// credential, query or fragment.
pub fn normalize_remote_url(host: &str) -> Result<reqwest::Url> {
    let host = host.trim();
    if host.is_empty() {
        bail!("remote host cannot be empty");
    }
    let candidate = if host.contains("://") {
        host.to_owned()
    } else {
        format!("https://{host}")
    };
    let url =
        reqwest::Url::parse(&candidate).context("remote must be a hostname or http(s) URL")?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        bail!("remote must be an http(s) URL with a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!("credentials must not be embedded in remote URLs");
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("remote URLs must not contain a query or fragment");
    }
    Ok(url)
}

/// `remote:<host>[:<port>][<path>]`.
#[must_use]
pub fn remote_id(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    format!("remote:{host}{port}{path}")
}

/// What kind of server an entry is, with what each kind knows.
#[derive(Debug)]
pub enum Kind {
    Local {
        system: MemorySystem,
        /// Whether a device key exists for it.
        has_key: bool,
        /// How many usable enrollments it has.
        enrollments: usize,
    },
    Enrollment {
        system: MemorySystem,
        located: Box<enrollment::Located>,
    },
    Remote {
        url: String,
        /// Whether a gateway credential is stored for it.
        logged_in: bool,
    },
}

/// One known memory server.
#[derive(Debug)]
pub struct Server {
    pub id: String,
    pub name: Option<String>,
    pub kind: Kind,
}

impl Server {
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            Kind::Local { .. } => "local",
            Kind::Enrollment { .. } => "enrollment",
            Kind::Remote { .. } => "remote",
        }
    }

    /// One phrase for the login state, always including "logged in" or
    /// "not logged in" (or PROBLEM) so it reads the same for every kind.
    #[must_use]
    pub fn state(&self) -> String {
        match &self.kind {
            Kind::Local {
                system,
                has_key,
                enrollments,
            } => {
                let base = format!("MCP port {}", system.port);
                match (has_key, enrollments) {
                    (false, _) => format!("{base}; not logged in (no device key yet)"),
                    (true, 0) => format!("{base}; not logged in"),
                    (true, 1) => format!("{base}; logged in to 1 console"),
                    (true, n) => format!("{base}; logged in to {n} consoles"),
                }
            }
            Kind::Enrollment { located, .. } => enrollment_state(located),
            Kind::Remote { url, logged_in } => {
                if *logged_in {
                    format!("{url}; logged in (credential stored)")
                } else {
                    format!("{url}; not logged in (no credential stored)")
                }
            }
        }
    }
}

fn enrollment_state(located: &enrollment::Located) -> String {
    if let Some(problem) = &located.problem {
        return format!("PROBLEM: {problem}");
    }
    let Some(record) = &located.record else {
        return "PROBLEM: unreadable record".to_string();
    };
    let account = record
        .enrollment
        .email
        .as_deref()
        .map(|e| format!(" as {e}"))
        .unwrap_or_default();
    let gateway = match (&record.gateway_url, record.gateway_source) {
        (Some(url), Some(source)) => format!("gateway {url} ({})", source.describe()),
        (Some(url), None) => format!("gateway {url}"),
        (None, _) => "gateway NOT RECORDED".to_string(),
    };
    format!(
        "{}; logged in{account}; {gateway}",
        record.enrollment.console_url
    )
}

/// Every port that has a config, a key, or an enrollment record.
///
/// # Errors
///
/// A config or devices directory that exists and cannot be read.
pub fn known_systems(root: &Path) -> Result<Vec<MemorySystem>> {
    let mut systems = system::discover(root)?;
    let devices = root.join("config").join("devices");
    match fs::read_dir(&devices) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.with_context(|| format!("read {}", devices.display()))?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let Some((stem, rest)) = name.split_once('.') else {
                    continue;
                };
                let recognised = matches!(
                    rest,
                    "json" | "enrollment.json" | "enrolment.json" | "enrollments"
                );
                if !recognised {
                    continue;
                }
                let Ok(port) = stem.parse::<u16>() else {
                    continue;
                };
                if !systems.iter().any(|s| s.port == port) {
                    systems.push(MemorySystem {
                        port,
                        config_path: None,
                    });
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("read {}", devices.display())),
    }
    systems.sort_by_key(|s| s.port);
    Ok(systems)
}

/// Every memory server known on this host, default first.
///
/// # Errors
///
/// A directory that exists and cannot be read, or a credential store that
/// cannot be read. A single broken record is NOT an error: it is listed.
pub fn inventory(root: &Path, registry: &Registry) -> Result<Vec<Server>> {
    let mut servers = Vec::new();
    for system in known_systems(root)? {
        let key_path = system.key_path(root);
        // The device key's fingerprint, computed from the key file with
        // core's own loader (the p2p crate's peer_cli is private; the key
        // file format lives in core::device_key for the public tree).
        let fingerprint = if key_path.exists() {
            let identity = ferrosa_memory_core::device_key::load_identity(&key_path)
                .with_context(|| format!("reading {}", key_path.display()))?;
            Some(identity.public_identity().public_key_fingerprint.0)
        } else {
            None
        };
        let located = enrollment::load_all(root, &system, fingerprint.as_deref())?;
        let usable = located.iter().filter(|l| l.usable().is_some()).count();
        servers.push(Server {
            id: system.server_id(),
            name: None,
            kind: Kind::Local {
                system: system.clone(),
                has_key: fingerprint.is_some(),
                enrollments: usable,
            },
        });
        for found in located {
            let id = match &found.record {
                Some(record) => record.server_id(),
                None => format!(
                    "unreadable:{}",
                    found
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("?")
                ),
            };
            servers.push(Server {
                id,
                name: None,
                kind: Kind::Enrollment {
                    system: system.clone(),
                    located: Box::new(found),
                },
            });
        }
    }
    let mut remotes: Vec<&Remote> = registry.remotes.iter().collect();
    remotes.sort_by(|a, b| a.id.cmp(&b.id));
    for remote in remotes {
        let logged_in = crate::auth::token_for(root, &remote.url)?.is_some();
        servers.push(Server {
            id: remote.id.clone(),
            name: None,
            kind: Kind::Remote {
                url: remote.url.clone(),
                logged_in,
            },
        });
    }
    for server in &mut servers {
        server.name = registry.names.get(&server.id).cloned();
    }
    if let Some(default) = &registry.default
        && let Some(index) = servers.iter().position(|s| s.id == default.server)
    {
        let chosen = servers.remove(index);
        servers.insert(0, chosen);
    }
    Ok(servers)
}

/// Why a selector did not pick exactly one server.
#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    #[error(
        "'{selector}' is ambiguous: it is the name of {}. Select by id instead, or rename one \
         with `fmem set name <id> <new name>`.",
        .ids.join(" and ")
    )]
    Ambiguous { selector: String, ids: Vec<String> },
    #[error(
        "no memory server is called '{selector}'. Known servers: {}. See `fmem list`.",
        known_list(.known)
    )]
    Unknown {
        selector: String,
        known: Vec<String>,
    },
}

fn known_list(known: &[String]) -> String {
    if known.is_empty() {
        "none".to_string()
    } else {
        known.join(", ")
    }
}

/// Pick the one server `selector` names: an id, else a name, else (for
/// compatibility) a bare port or a remote's host or URL.
///
/// # Errors
///
/// [`SelectError::Ambiguous`] when a name is shared; [`SelectError::Unknown`]
/// otherwise, listing every known id.
pub fn select<'a>(servers: &'a [Server], selector: &str) -> Result<&'a Server, SelectError> {
    let wanted = selector.trim();
    if let Some(by_id) = servers.iter().find(|s| s.id.eq_ignore_ascii_case(wanted)) {
        return Ok(by_id);
    }
    let named: Vec<&Server> = servers
        .iter()
        .filter(|s| {
            s.name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
        })
        .collect();
    match named.as_slice() {
        [one] => return Ok(one),
        [] => {}
        several => {
            return Err(SelectError::Ambiguous {
                selector: wanted.to_string(),
                ids: several.iter().map(|s| s.id.clone()).collect(),
            });
        }
    }
    if let Ok(port) = wanted.parse::<u16>()
        && let Some(local) = servers.iter().find(|s| s.id == format!("local:{port}"))
    {
        return Ok(local);
    }
    let by_address: Vec<&Server> = servers
        .iter()
        .filter(|s| match &s.kind {
            Kind::Remote { url, .. } => remote_matches(url, wanted),
            _ => false,
        })
        .collect();
    match by_address.as_slice() {
        [one] => Ok(one),
        [] => Err(SelectError::Unknown {
            selector: wanted.to_string(),
            known: servers.iter().map(|s| s.id.clone()).collect(),
        }),
        several => Err(SelectError::Ambiguous {
            selector: wanted.to_string(),
            ids: several.iter().map(|s| s.id.clone()).collect(),
        }),
    }
}

fn remote_matches(url: &str, wanted: &str) -> bool {
    if url.eq_ignore_ascii_case(wanted) || url.trim_end_matches('/').eq_ignore_ascii_case(wanted) {
        return true;
    }
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .is_some_and(|host| host.eq_ignore_ascii_case(wanted))
}

/// Refuse a name that would make selection ambiguous or shadow an id.
///
/// # Errors
///
/// The name is empty, has control characters, is another server's id, or is
/// already another server's name.
pub fn check_name(servers: &[Server], for_id: &str, name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("a name cannot be empty");
    }
    if name.chars().any(char::is_control) {
        bail!("a name cannot contain control characters");
    }
    for other in servers.iter().filter(|s| s.id != for_id) {
        if other.id.eq_ignore_ascii_case(name.trim()) {
            bail!(
                "'{name}' is the id of {}; a name may not shadow an id",
                other.id
            );
        }
        if other
            .name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(name.trim()))
        {
            bail!(
                "'{name}' is already the name of {}; two servers with one name could not be \
                 told apart. Rename that one first, or choose another.",
                other.id
            );
        }
    }
    Ok(())
}

/// How a server is shown in one phrase: `id ("name")`.
#[must_use]
pub fn describe(server: &Server) -> String {
    match &server.name {
        Some(name) => format!("{} ({name})", server.id),
        None => server.id.clone(),
    }
}

/// `fmem set default <server> [--tenant <t>]`.
///
/// # Errors
///
/// The selector does not name exactly one server, or the registry cannot be
/// written.
pub fn set_default(root: &Path, selector: &str, tenant: Option<&str>) -> Result<()> {
    let mut registry = load(root)?;
    let servers = inventory(root, &registry)?;
    let chosen = select(&servers, selector)?;
    let tenant = tenant.map(str::trim).filter(|t| !t.is_empty());
    if let Some(t) = tenant
        && t.chars().any(char::is_control)
    {
        bail!("a tenant cannot contain control characters");
    }
    registry.default = Some(DefaultSelection {
        server: chosen.id.clone(),
        tenant: tenant.map(str::to_string),
    });
    let shown = describe(chosen);
    save(root, &registry)?;
    println!("Default memory server is {shown}.");
    if let Some(t) = tenant {
        println!(
            "  tenant {t} (not validated against the server yet: tenant listing is not available)"
        );
    }
    Ok(())
}

/// `fmem get default`.
///
/// # Errors
///
/// No default is set, or the one set is not a server this host knows. Both
/// are errors so a script that reads the default cannot mistake "none" for an
/// answer.
pub fn get_default(root: &Path) -> Result<()> {
    let registry = load(root)?;
    let Some(default) = &registry.default else {
        bail!(
            "no default memory server is set. Choose one with `fmem set default <id|name>`; see `fmem list`."
        );
    };
    let servers = inventory(root, &registry)?;
    let Some(server) = servers.iter().find(|s| s.id == default.server) else {
        bail!(
            "the default is {}, which this host no longer knows. Choose another with \
             `fmem set default <id|name>`; see `fmem list`.",
            default.server
        );
    };
    println!(
        "{}\t{}\t{}",
        server.id,
        server.name.as_deref().unwrap_or("-"),
        server.kind_name()
    );
    if let Some(tenant) = &default.tenant {
        println!("tenant {tenant} (not validated against the server yet)");
    }
    Ok(())
}

/// `fmem set name <server> <name>`. An empty name clears it.
///
/// # Errors
///
/// The selector does not name exactly one server, or the name is refused by
/// [`check_name`].
pub fn set_name(root: &Path, selector: &str, name: &str) -> Result<()> {
    let mut registry = load(root)?;
    let servers = inventory(root, &registry)?;
    let chosen = select(&servers, selector)?;
    let id = chosen.id.clone();
    if name.trim().is_empty() {
        registry.names.remove(&id);
        save(root, &registry)?;
        println!("{id} no longer has a name.");
        return Ok(());
    }
    check_name(&servers, &id, name)?;
    registry.names.insert(id.clone(), name.trim().to_string());
    save(root, &registry)?;
    println!("{id} is now named '{}'.", name.trim());
    Ok(())
}

/// `fmem set gateway <enrollment> <url>`: record the memory gateway for an
/// enrollment whose console did not report one (every enrollment made before
/// fmem recorded gateways).
///
/// # Errors
///
/// The selector is not exactly one usable enrollment, or the URL is not a
/// usable gateway URL, or the record cannot be written.
pub fn set_gateway(root: &Path, selector: &str, url: &str) -> Result<()> {
    let registry = load(root)?;
    let servers = inventory(root, &registry)?;
    let chosen = select(&servers, selector)?;
    let Kind::Enrollment { located, .. } = &chosen.kind else {
        bail!(
            "{} is a {} server; only a console enrollment has a memory gateway",
            chosen.id,
            chosen.kind_name()
        );
    };
    if let Some(problem) = &located.problem {
        bail!("{} cannot be updated: {problem}", chosen.id);
    }
    let Some(record) = &located.record else {
        bail!("{} has no readable record", chosen.id);
    };
    let normalized = enrollment::normalize_gateway(url).map_err(anyhow::Error::msg)?;
    let updated = EnrollmentRecord {
        gateway_url: Some(normalized.clone()),
        gateway_source: Some(GatewaySource::Operator),
        ..record.clone()
    };
    enrollment::save_record(&located.path, &updated)?;
    println!("{} now uses memory gateway {normalized}.", chosen.id);
    if let Some(previous) = &record.gateway_url
        && previous != &normalized
    {
        println!("  (it was {previous})");
    }
    Ok(())
}

/// The server table `fmem list` prints, default first.
#[must_use]
pub fn render(servers: &[Server], registry: &Registry) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if servers.is_empty() {
        out.push_str(
            "No memory servers are known on this host. Enroll one with `fmem login`, or add one \
             with `fmem remote add <host>`.\n",
        );
        return out;
    }
    let id_width = servers.iter().map(|s| s.id.len()).max().unwrap_or(0);
    let name_width = servers
        .iter()
        .map(|s| s.name.as_deref().map_or(1, str::len))
        .max()
        .unwrap_or(1);
    out.push_str("Memory servers (* = default):\n");
    for server in servers {
        let is_default = registry
            .default
            .as_ref()
            .is_some_and(|d| d.server == server.id);
        let marker = if is_default { '*' } else { ' ' };
        let _ = writeln!(
            out,
            "{marker} {:<id_width$}  {:<name_width$}  {:<10}  {}",
            server.id,
            server.name.as_deref().unwrap_or("-"),
            server.kind_name(),
            server.state()
        );
        if is_default
            && let Some(tenant) = registry.default.as_ref().and_then(|d| d.tenant.as_deref())
        {
            let _ = writeln!(
                out,
                "    tenant {tenant} (not validated against the server yet)"
            );
        }
    }
    match &registry.default {
        None => {
            out.push_str("\nNo default is set. Choose one with `fmem set default <id|name>`.\n")
        }
        Some(d) if !servers.iter().any(|s| s.id == d.server) => {
            let _ = writeln!(
                out,
                "\nWARNING: the default is {}, which this host no longer knows. Choose another \
                 with `fmem set default <id|name>`.",
                d.server
            );
        }
        Some(_) => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_legacy(root: &Path, body: &str) {
        fs::create_dir_all(root.join("config")).unwrap();
        fs::write(legacy_remotes_path(root), body).unwrap();
    }

    #[test]
    fn remote_ids_are_host_port_and_path() {
        let id = |s: &str| remote_id(&normalize_remote_url(s).unwrap());
        assert_eq!(id("mac-memory.example"), "remote:mac-memory.example");
        assert_eq!(id("http://gpu.local:8080/"), "remote:gpu.local:8080");
        assert_eq!(
            id("https://m.example:43971/mcp"),
            "remote:m.example:43971/mcp"
        );
        assert_eq!(id("https://M.example:443/"), "remote:m.example");
    }

    /// The migration step on its own: aliases, URLs and the default carry over,
    /// and the original file is kept byte for byte.
    #[test]
    fn schema_1_migrates_to_2_preserving_everything() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = "default = \"gpu\"\n[[servers]]\nname = \"gpu\"\nurl = \"http://gpu.local:8080/\"\n[[servers]]\nname = \"mac.example\"\nurl = \"https://mac.example/\"\n";
        write_legacy(tmp.path(), legacy);

        let registry = load(tmp.path()).unwrap();
        assert_eq!(registry.schema_version, 2);
        assert_eq!(
            registry.default,
            Some(DefaultSelection {
                server: "remote:gpu.local:8080".into(),
                tenant: None
            })
        );
        assert_eq!(
            registry
                .names
                .get("remote:gpu.local:8080")
                .map(String::as_str),
            Some("gpu")
        );
        // An alias equal to the host adds nothing the id does not already show.
        assert!(!registry.names.contains_key("remote:mac.example"));
        assert_eq!(registry.remotes.len(), 2);
        assert_eq!(
            fs::read_to_string(legacy_backup_path(tmp.path())).unwrap(),
            legacy
        );
        assert!(!legacy_remotes_path(tmp.path()).exists());

        // Loading again reads the new file; nothing is migrated twice.
        assert_eq!(load(tmp.path()).unwrap(), registry);
    }

    #[test]
    fn nothing_to_migrate_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(tmp.path()).unwrap(), Registry::default());
        assert!(!registry_path(tmp.path()).exists());
    }

    /// A newer schema is refused, not misread.
    #[test]
    fn a_newer_schema_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("config")).unwrap();
        fs::write(registry_path(tmp.path()), "schema_version = 99\n").unwrap();
        let error = load(tmp.path()).unwrap_err().to_string();
        assert!(error.contains("newer fmem"), "{error}");
    }

    /// A broken legacy file stops the migration and is left untouched.
    #[test]
    fn a_malformed_legacy_registry_is_refused_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        write_legacy(tmp.path(), "not [ toml");
        assert!(load(tmp.path()).is_err());
        assert!(legacy_remotes_path(tmp.path()).exists());
        assert!(!registry_path(tmp.path()).exists());
    }

    /// The tenant round-trips through the file, and is absent when unset.
    #[test]
    fn the_default_tenant_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry {
            default: Some(DefaultSelection {
                server: "local:1".into(),
                tenant: Some("acme".into()),
            }),
            ..Registry::default()
        };
        save(tmp.path(), &registry).unwrap();
        assert_eq!(load(tmp.path()).unwrap(), registry);
    }
}

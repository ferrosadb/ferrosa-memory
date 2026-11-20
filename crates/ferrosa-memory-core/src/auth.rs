//! Tenant authentication and context extraction.
//!
//! Last revised: 2026-10-13
//! Last changed: A reload applies ADDED tenants live and still refuses a removed one.
//!
//! The auth module is the security boundary that ensures every tool handler
//! receives a validated [`TenantContext`]. The `tenant_id` is NEVER client-supplied —
//! it is derived from the authenticated session.
//!
//! ## Transport modes
//!
//! - **stdio**: inherits process owner credentials (local trust model).
//!   The `tenant_id` is read from the config file or environment.
//! - **HTTP**: HTTP Basic auth against CQL credentials. The server extracts
//!   `tenant_id` from the authenticated user mapping.
//!
//! ## Invariant
//!
//! Tool handlers take `TenantContext` as a required (non-Option) parameter.
//! This is enforced at compile time — a handler cannot execute without auth.

use std::collections::HashMap;
use std::fs;
use std::sync::{Arc, RwLock};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::gateway_assertion::GatewayAssertionConfig;
use crate::types::TenantContext;

/// Authentication error types.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("missing credentials")]
    MissingCredentials,
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("unrecognized session origin: {0}")]
    UnrecognizedOrigin(String),
    #[error("failed to load auth file: {0}")]
    AuthFileLoad(String),
    #[error(
        "auth tenant set changed: a tenant was removed; restart required to reconcile tenant \
         background workers"
    )]
    TenantSetChanged,
}

/// What a [`FileAuthValidator::reload_preserving_tenants`] did.
#[derive(Debug, Clone)]
pub struct ReloadOutcome {
    /// Principals the auth file now holds.
    pub principals: usize,
    /// Tenants the reload ADDED — tenants no principal named before. The caller
    /// must start the background work these need before they serve; an empty
    /// list means nothing new has to be started.
    pub added_tenants: Vec<Uuid>,
}

#[derive(Debug, Deserialize)]
struct AuthFile {
    #[serde(default)]
    principal: Vec<AuthPrincipal>,
    /// How a `kind = "gateway"` principal's per-request assertion is verified
    /// (see [`crate::gateway_assertion`]).
    #[serde(default)]
    gateway_assertion: Option<GatewayAssertionSection>,
}

/// One `[[principal]]`.
///
/// `kind` absent or `"tenant"`: a tenant principal, bound to `tenant_id` —
/// every pre-existing auth file, unchanged. `kind = "gateway"`: the memory
/// gateway, which has NO tenant of its own and is served only with a valid
/// signed assertion.
#[derive(Debug, Deserialize)]
struct AuthPrincipal {
    username: String,
    password_sha256: String,
    #[serde(default)]
    tenant_id: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayAssertionSection {
    issuer: String,
    audience: String,
    #[serde(default)]
    keys: Vec<GatewayKeyEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewayKeyEntry {
    kid: String,
    /// Raw 32-byte Ed25519 public key, base64url without padding.
    public_key: String,
}

/// Who a set of credentials belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthenticatedPrincipal {
    /// A tenant principal: its requests are served as this tenant.
    Tenant(Uuid),
    /// The memory gateway: served only with a verified tenant assertion.
    Gateway { username: String },
}

/// Whether a file mode lets anyone but the owner read or write it.
pub fn mode_is_shared(mode: u32) -> bool {
    mode & 0o077 != 0
}

/// Who can read the auth file, as far as its mode says.
#[cfg(unix)]
#[derive(Debug)]
enum AuthFileMode {
    /// Readable and writable by its owner only.
    Private,
    /// Open to group or others; the permission bits.
    Shared(u32),
    /// The mode could not be read.
    Unreadable(std::io::Error),
}

#[cfg(unix)]
fn auth_file_mode(path: &str) -> AuthFileMode {
    use std::os::unix::fs::PermissionsExt;
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            if mode_is_shared(mode) {
                AuthFileMode::Shared(mode)
            } else {
                AuthFileMode::Private
            }
        }
        Err(error) => AuthFileMode::Unreadable(error),
    }
}

/// Warn, once per load, when the auth file is open to other users.
///
/// Warned rather than refused: installs made before provisioning created it
/// 0600 (t_d57b3a65) have a 0644 file, and refusing would stop their server
/// from starting. `ferrosa-memory provision-tenant` tightens it.
#[cfg(unix)]
fn warn_if_readable_by_others(path: &str) {
    match auth_file_mode(path) {
        AuthFileMode::Private => {}
        AuthFileMode::Shared(mode) => tracing::warn!(
            path,
            mode = %format!("{mode:o}"),
            "auth file is open to other users; it holds credential hashes, so chmod \
             600 it (ferrosa-memory provision-tenant does this)"
        ),
        AuthFileMode::Unreadable(error) => {
            tracing::warn!(path, %error, "could not read the auth file's permissions")
        }
    }
}

#[cfg(not(unix))]
fn warn_if_readable_by_others(_path: &str) {}

#[derive(Debug)]
pub struct FileAuthValidator {
    state: RwLock<LoadedAuth>,
    path: String,
}

/// Everything one auth-file load produced, swapped as a unit so a reload can
/// never pair new principals with old gateway keys or the reverse.
#[derive(Debug, Default)]
struct LoadedAuth {
    principals: HashMap<String, PrincipalRecord>,
    gateway: Option<Arc<GatewayAssertionConfig>>,
}

#[derive(Debug, Clone)]
struct PrincipalRecord {
    password_sha256: String,
    kind: PrincipalKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrincipalKind {
    Tenant(Uuid),
    Gateway,
}

impl FileAuthValidator {
    /// Every distinct tenant this server is configured to serve, sorted.
    ///
    /// These are the tenant principals' tenants. A gateway principal names no
    /// tenant; the tenants it reaches come from the tenant registry
    /// ([`crate::tenant_registry`]). Background work that needs a tenant has to
    /// ask here or there rather than invent one.
    pub fn tenants(&self) -> Vec<Uuid> {
        let guard = self.read_state();
        Self::tenant_ids(&guard.principals)
    }

    /// The `[gateway_assertion]` section, when the auth file has one.
    pub fn gateway_assertion(&self) -> Option<Arc<GatewayAssertionConfig>> {
        self.read_state().gateway.clone()
    }

    fn read_state(&self) -> std::sync::RwLockReadGuard<'_, LoadedAuth> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn from_path(path: &str) -> Result<Self, AuthError> {
        let loaded = Self::load(path)?;
        warn_if_readable_by_others(path);
        if loaded.principals.is_empty() {
            tracing::warn!(
                path,
                "auth file loaded but contains no principals — all requests will be rejected with 401"
            );
        }
        Ok(Self {
            state: RwLock::new(loaded),
            path: path.to_string(),
        })
    }

    pub fn reload(&self) -> Result<usize, AuthError> {
        let loaded = Self::load(&self.path)?;
        let count = loaded.principals.len();
        if count == 0 {
            tracing::warn!(
                path = %self.path,
                "auth file loaded but contains no principals — all requests will be rejected with 401"
            );
        }
        *self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = loaded;
        Ok(count)
    }

    /// Reload the auth file, applying ADDITIONS live and refusing REMOVALS.
    ///
    /// HTTP consolidation workers are created once per tenant. A tenant the new
    /// file ADDS has no worker yet, so this reload reports it in
    /// [`ReloadOutcome::added_tenants`] and the caller starts its worker before
    /// it serves — that is what makes onboarding a tenant possible without a
    /// restart. A tenant the new file REMOVES is still refused: its worker would
    /// keep running against data nobody can authenticate for any more, and
    /// killing it mid-flight risks dropping that tenant's queued consolidation
    /// work. Refusing the removal is the fail-closed choice; the operator
    /// restarts to shrink the tenant set.
    ///
    /// The new file is read and parsed BEFORE the write lock is taken, so a bad
    /// file returns early and leaves the old principals intact.
    pub fn reload_preserving_tenants(&self) -> Result<ReloadOutcome, AuthError> {
        let loaded = Self::load(&self.path)?;
        let count = loaded.principals.len();
        if count == 0 {
            tracing::warn!(
                path = %self.path,
                "auth file loaded but contains no principals — all requests will be rejected with 401"
            );
        }
        let new_tenants = Self::tenant_ids(&loaded.principals);
        let mut guard = self
            .state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let serving_tenants = Self::tenant_ids(&guard.principals);
        if serving_tenants.iter().any(|old| !new_tenants.contains(old)) {
            return Err(AuthError::TenantSetChanged);
        }
        let added_tenants = new_tenants
            .iter()
            .copied()
            .filter(|tenant| !serving_tenants.contains(tenant))
            .collect();
        *guard = loaded;
        Ok(ReloadOutcome {
            principals: count,
            added_tenants,
        })
    }

    pub fn path(&self) -> &str {
        &self.path
    }

    fn load(path: &str) -> Result<LoadedAuth, AuthError> {
        let raw = fs::read_to_string(path).map_err(|e| AuthError::AuthFileLoad(e.to_string()))?;
        let parsed: AuthFile =
            toml::from_str(&raw).map_err(|e| AuthError::AuthFileLoad(e.to_string()))?;

        let mut principals = HashMap::new();
        for principal in parsed.principal {
            let kind = principal_kind(&principal).map_err(AuthError::AuthFileLoad)?;
            principals.insert(
                principal.username,
                PrincipalRecord {
                    password_sha256: principal.password_sha256.to_ascii_lowercase(),
                    kind,
                },
            );
        }
        let gateway = parsed
            .gateway_assertion
            .map(|section| {
                let keys: Vec<(String, String)> = section
                    .keys
                    .into_iter()
                    .map(|key| (key.kid, key.public_key))
                    .collect();
                GatewayAssertionConfig::from_file(&section.issuer, &section.audience, &keys)
                    .map(Arc::new)
                    .map_err(AuthError::AuthFileLoad)
            })
            .transpose()?;
        let has_gateway = principals
            .values()
            .any(|record| record.kind == PrincipalKind::Gateway);
        if has_gateway && gateway.is_none() {
            return Err(AuthError::AuthFileLoad(
                "a kind = \"gateway\" principal needs a [gateway_assertion] section with its \
                 issuer, audience and public keys; without it no gateway request could ever \
                 be verified"
                    .into(),
            ));
        }
        if !has_gateway && gateway.is_some() {
            tracing::warn!(
                path,
                "auth file has a [gateway_assertion] section but no kind = \"gateway\" \
                 principal; the keys are unused"
            );
        }
        Ok(LoadedAuth {
            principals,
            gateway,
        })
    }

    fn tenant_ids(principals: &HashMap<String, PrincipalRecord>) -> Vec<Uuid> {
        let mut tenants: Vec<Uuid> = principals
            .values()
            .filter_map(|p| match p.kind {
                PrincipalKind::Tenant(tenant) => Some(tenant),
                PrincipalKind::Gateway => None,
            })
            .collect();
        tenants.sort();
        tenants.dedup();
        tenants
    }

    /// Who these credentials belong to, of either kind.
    pub fn authenticate(&self, username: &str, password: &str) -> Option<AuthenticatedPrincipal> {
        let guard = self.read_state();
        let record = guard.principals.get(username)?;
        let provided = sha256_hex(password);
        if !constant_time_eq(record.password_sha256.as_bytes(), provided.as_bytes()) {
            return None;
        }
        Some(match record.kind {
            PrincipalKind::Tenant(tenant) => AuthenticatedPrincipal::Tenant(tenant),
            PrincipalKind::Gateway => AuthenticatedPrincipal::Gateway {
                username: username.to_string(),
            },
        })
    }

    /// The tenant for TENANT-principal credentials.
    ///
    /// A gateway principal is refused here (`None`): every path that serves a
    /// request as "the principal's tenant" — the workbench, viz, subscriptions,
    /// and `/mcp` without an assertion — must never serve the gateway, which
    /// has no tenant of its own.
    pub fn validate(&self, username: &str, password: &str) -> Option<Uuid> {
        match self.authenticate(username, password)? {
            AuthenticatedPrincipal::Tenant(tenant) => Some(tenant),
            AuthenticatedPrincipal::Gateway { .. } => None,
        }
    }
}

/// Classify one `[[principal]]`, refusing any shape that leaves its tenant
/// ambiguous.
fn principal_kind(principal: &AuthPrincipal) -> Result<PrincipalKind, String> {
    let name = &principal.username;
    match principal.kind.as_deref() {
        None | Some("tenant") => {
            let raw = principal
                .tenant_id
                .as_deref()
                .ok_or_else(|| format!("principal {name:?} has no tenant_id"))?;
            Uuid::parse_str(raw)
                .map(PrincipalKind::Tenant)
                .map_err(|e| format!("principal {name:?} tenant_id: {e}"))
        }
        Some("gateway") if principal.tenant_id.is_some() => Err(format!(
            "gateway principal {name:?} sets tenant_id; a gateway has no tenant of its own"
        )),
        Some("gateway") => Ok(PrincipalKind::Gateway),
        Some(other) => Err(format!(
            "principal {name:?} has unknown principal kind {other:?} (expected tenant or gateway)"
        )),
    }
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }

    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Authenticate a stdio session. In stdio mode, the process is trusted and
/// the tenant_id comes from the local config or environment.
///
/// # Arguments
///
/// * `tenant_id` — The configured tenant UUID for this local installation.
pub fn authenticate_stdio(tenant_id: Uuid) -> TenantContext {
    TenantContext {
        tenant_id,
        session_origin: "stdio".into(),
    }
}

/// Authenticate an HTTP session from Basic auth credentials.
///
/// # Arguments
///
/// * `username` — HTTP Basic auth username
/// * `password` — HTTP Basic auth password
/// * `credential_validator` — closure that validates credentials and returns tenant_id
///
/// # Errors
///
/// Returns `AuthError::InvalidCredentials` if the validator rejects the credentials.
pub fn authenticate_http<F>(
    username: &str,
    password: &str,
    credential_validator: F,
) -> Result<TenantContext, AuthError>
where
    F: FnOnce(&str, &str) -> Option<Uuid>,
{
    let tenant_id =
        credential_validator(username, password).ok_or(AuthError::InvalidCredentials)?;

    Ok(TenantContext {
        tenant_id,
        session_origin: "http".into(),
    })
}

/// Validate that a session origin is recognized by the server.
/// Implements the MCPShield pattern: reject unrecognized origins before storage.
pub fn validate_origin(origin: &str) -> Result<(), AuthError> {
    match origin {
        "stdio" | "http" | "sse" => Ok(()),
        other => Err(AuthError::UnrecognizedOrigin(other.into())),
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn only_an_owner_only_mode_is_private() {
        assert!(!super::mode_is_shared(0o600));
        assert!(!super::mode_is_shared(0o400));
        assert!(super::mode_is_shared(0o644));
        assert!(super::mode_is_shared(0o640));
        assert!(super::mode_is_shared(0o602));
    }

    /// A temp file with `mode`, removed when the returned guard drops.
    #[cfg(unix)]
    struct ModeFile(std::path::PathBuf);

    #[cfg(unix)]
    impl ModeFile {
        fn new(mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let path = std::env::temp_dir().join(format!("fmem-auth-mode-{}.toml", Uuid::new_v4()));
            std::fs::write(&path, "").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            Self(path)
        }

        fn path(&self) -> &str {
            self.0.to_str().unwrap()
        }
    }

    #[cfg(unix)]
    impl Drop for ModeFile {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_file(&self.0) {
                eprintln!("could not remove test file {}: {error}", self.0.display());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_owner_only_auth_file_is_private() {
        for mode in [0o600, 0o400] {
            let file = ModeFile::new(mode);
            let verdict = super::auth_file_mode(file.path());
            assert!(
                matches!(verdict, super::AuthFileMode::Private),
                "{mode:o}: {verdict:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_group_or_world_readable_auth_file_is_shared_with_its_mode() {
        for mode in [0o644, 0o640, 0o604] {
            let file = ModeFile::new(mode);
            match super::auth_file_mode(file.path()) {
                super::AuthFileMode::Shared(seen) => assert_eq!(seen, mode),
                other => panic!("{mode:o}: {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_auth_file_is_unreadable_with_the_error() {
        let path = std::env::temp_dir().join(format!("fmem-auth-absent-{}.toml", Uuid::new_v4()));
        match super::auth_file_mode(path.to_str().unwrap()) {
            super::AuthFileMode::Unreadable(error) => {
                assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("{other:?}"),
        }
    }

    /// The verdict reaches the operator: a shared file is warned about with
    /// its mode, a private one is not.
    #[cfg(unix)]
    #[test]
    fn loading_a_shared_auth_file_warns_with_its_mode_and_a_private_one_does_not() {
        let shared = ModeFile::new(0o644);
        let private = ModeFile::new(0o600);
        let (log, _guard) = crate::test_log::capture();
        FileAuthValidator::from_path(shared.path()).unwrap();
        let warned = log.at("WARN", "auth file is open to other users");
        assert_eq!(warned.len(), 1, "{:?}", log.lines());
        assert!(warned[0].contains("mode=644"), "{}", warned[0]);

        FileAuthValidator::from_path(private.path()).unwrap();
        assert_eq!(log.at("WARN", "open to other users").len(), 1);
    }

    /// The tenant list must come from the principals, and never be invented.
    ///
    /// This is what the HTTP consolidation worker polls with. It used to call
    /// `stdio_tenant_id(&config)`, whose fallback is `Uuid::new_v4()` -- and
    /// `validate_shared_http_config` refuses to start an HTTP server that sets
    /// `server.tenant_id`, so the fallback was guaranteed to fire. The worker
    /// therefore polled a brand-new tenant that owned nothing, on every boot.
    ///
    /// Live evidence, 2026-08-22: 275 consolidation requests going back to
    /// 2026-06-28, 270 with `attempt_count = 0`, `consolidation_runs` empty,
    /// and 63 orphan tenants in `entity_store` -- one per boot.
    #[test]
    fn tenants_come_from_the_principals_and_are_deduped() {
        let shared = Uuid::new_v4();
        let other = Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("fmem-auth-{}.toml", Uuid::new_v4()));
        let body = format!(
            "[[principal]]\nusername = \"a\"\npassword_sha256 = \"x\"\ntenant_id = \"{shared}\"\n\n\
[[principal]]\nusername = \"b\"\npassword_sha256 = \"y\"\ntenant_id = \"{shared}\"\n\n\
[[principal]]\nusername = \"c\"\npassword_sha256 = \"z\"\ntenant_id = \"{other}\"\n"
        );
        std::fs::write(&path, body).unwrap();

        let v = FileAuthValidator::from_path(path.to_str().unwrap()).unwrap();
        let mut expected = vec![shared, other];
        expected.sort();

        assert_eq!(
            v.tenants(),
            expected,
            "two principals sharing a tenant must yield it once, and a distinct \
             tenant must not be dropped"
        );
        std::fs::remove_file(&path).ok();
    }

    /// No principals means no tenant -- not a fabricated one.
    ///
    /// The caller must be able to tell "nothing to serve" from "serving
    /// something", because a worker polling an invented tenant looks exactly
    /// like a worker that is healthy and idle. That resemblance is why this
    /// went unnoticed for two months.
    #[test]
    fn no_principals_yields_no_tenants() {
        let path = std::env::temp_dir().join(format!("fmem-auth-{}.toml", Uuid::new_v4()));
        std::fs::write(&path, "").unwrap();
        let v = FileAuthValidator::from_path(path.to_str().unwrap()).unwrap();
        assert!(
            v.tenants().is_empty(),
            "an empty auth file must yield no tenants rather than a random one"
        );
        std::fs::remove_file(&path).ok();
    }
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn stdio_auth_sets_origin() {
        let tid = Uuid::new_v4();
        let ctx = authenticate_stdio(tid);
        assert_eq!(ctx.tenant_id, tid);
        assert_eq!(ctx.session_origin, "stdio");
    }

    #[test]
    fn http_auth_valid_credentials() {
        let tid = Uuid::new_v4();
        let ctx = authenticate_http("user", "pass", |u, p| {
            if u == "user" && p == "pass" {
                Some(tid)
            } else {
                None
            }
        })
        .expect("valid credentials should succeed");
        assert_eq!(ctx.tenant_id, tid);
        assert_eq!(ctx.session_origin, "http");
    }

    #[test]
    fn http_auth_invalid_credentials() {
        let err = authenticate_http("user", "wrong", |_, _| None);
        assert!(matches!(err, Err(AuthError::InvalidCredentials)));
    }

    #[test]
    fn validate_known_origins() {
        assert!(validate_origin("stdio").is_ok());
        assert!(validate_origin("http").is_ok());
        assert!(validate_origin("sse").is_ok());
    }

    #[test]
    fn reject_unknown_origin() {
        assert!(matches!(
            validate_origin("websocket"),
            Err(AuthError::UnrecognizedOrigin(_))
        ));
    }

    #[test]
    fn file_auth_validator_accepts_valid_credentials() {
        let tenant_id = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("s3cret"),
            tenant_id
        )
        .unwrap();

        let validator = FileAuthValidator::from_path(file.path().to_str().unwrap()).unwrap();
        assert_eq!(validator.validate("alice", "s3cret"), Some(tenant_id));
    }

    #[test]
    fn file_auth_validator_rejects_invalid_credentials() {
        let tenant_id = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("s3cret"),
            tenant_id
        )
        .unwrap();

        let validator = FileAuthValidator::from_path(file.path().to_str().unwrap()).unwrap();
        assert_eq!(validator.validate("alice", "wrong"), None);
        assert_eq!(validator.validate("bob", "s3cret"), None);
    }

    #[test]
    fn reload_picks_up_new_password() {
        let tenant_id = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("old_password"),
            tenant_id
        )
        .unwrap();

        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();
        assert_eq!(validator.validate("alice", "old_password"), Some(tenant_id));
        assert_eq!(validator.validate("alice", "new_password"), None);

        let new_tenant = Uuid::new_v4();
        let mut file2 = NamedTempFile::new().unwrap();
        writeln!(
            file2,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("new_password"),
            new_tenant
        )
        .unwrap();
        std::fs::copy(file2.path(), &path).unwrap();

        let count = validator.reload().unwrap();
        assert_eq!(count, 1);
        assert_eq!(validator.validate("alice", "old_password"), None);
        assert_eq!(
            validator.validate("alice", "new_password"),
            Some(new_tenant)
        );
    }

    #[test]
    fn reload_preserving_tenants_rejects_tenant_set_changes() {
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("old_password"),
            tenant_a
        )
        .unwrap();

        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();

        let replacement = format!(
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("new_password"),
            tenant_b
        );
        std::fs::write(&path, replacement).unwrap();

        let error = validator.reload_preserving_tenants().unwrap_err();
        assert!(
            error.to_string().contains("restart required"),
            "tenant-set reload rejection must tell the operator how to apply it: {error}"
        );
        assert_eq!(validator.tenants(), vec![tenant_a]);
        assert_eq!(validator.validate("alice", "old_password"), Some(tenant_a));
        assert_eq!(validator.validate("alice", "new_password"), None);
    }

    #[test]
    fn reload_preserving_tenants_accepts_credential_changes() {
        let tenant = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("old_password"),
            tenant
        )
        .unwrap();

        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();
        let replacement = format!(
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("new_password"),
            tenant
        );
        std::fs::write(&path, replacement).unwrap();

        let outcome = validator.reload_preserving_tenants().unwrap();
        assert_eq!(outcome.principals, 1);
        assert!(
            outcome.added_tenants.is_empty(),
            "a credential change must not look like a tenant addition"
        );
        assert_eq!(validator.tenants(), vec![tenant]);
        assert_eq!(validator.validate("alice", "old_password"), None);
        assert_eq!(validator.validate("alice", "new_password"), Some(tenant));
    }

    #[test]
    fn reload_preserves_old_principals_on_bad_file() {
        let tenant_id = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("s3cret"),
            tenant_id
        )
        .unwrap();

        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();
        assert_eq!(validator.validate("alice", "s3cret"), Some(tenant_id));

        std::fs::write(&path, "this is invalid toml {{{").unwrap();
        let result = validator.reload();
        assert!(result.is_err());

        assert_eq!(validator.validate("alice", "s3cret"), Some(tenant_id));
    }

    #[test]
    fn reload_adds_and_removes_principals() {
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("password_a"),
            tenant_a
        )
        .unwrap();

        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();
        assert_eq!(validator.validate("alice", "password_a"), Some(tenant_a));
        assert_eq!(validator.validate("bob", "password_b"), None);

        let mut file2 = NamedTempFile::new().unwrap();
        writeln!(
            file2,
            "[[principal]]\nusername = \"bob\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("password_b"),
            tenant_b
        )
        .unwrap();
        std::fs::copy(file2.path(), &path).unwrap();

        validator.reload().unwrap();
        assert_eq!(validator.validate("alice", "password_a"), None);
        assert_eq!(validator.validate("bob", "password_b"), Some(tenant_b));
    }

    /// I1: a reload that cannot parse the new file must leave the OLD principals
    /// authenticating. This is the reload path the SIGHUP handler calls, and the
    /// file has to be read BEFORE the write lock is taken — a malformed file must
    /// not empty the map on its way to failing.
    #[test]
    fn reload_preserving_tenants_keeps_the_old_principals_on_a_bad_file() {
        let tenant_id = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("s3cret"),
            tenant_id
        )
        .unwrap();
        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();
        assert_eq!(validator.validate("alice", "s3cret"), Some(tenant_id));

        std::fs::write(&path, "this is invalid toml {{{").unwrap();
        let error = validator.reload_preserving_tenants().unwrap_err();
        assert!(
            matches!(error, AuthError::AuthFileLoad(_)),
            "a malformed file is a load error, not a tenant-set change: {error}"
        );

        assert_eq!(validator.tenants(), vec![tenant_id]);
        assert_eq!(
            validator.validate("alice", "s3cret"),
            Some(tenant_id),
            "a bad file must leave the running principals alone"
        );
    }

    /// I2: a tenant is never invented. What a reload reports as ADDED must be
    /// exactly the tenants the file's principals name: a second principal joining
    /// an existing tenant adds no tenant, and one new tenant shared by two
    /// principals is added once.
    #[test]
    fn a_reload_adds_exactly_the_tenants_the_principals_name() {
        let existing = Uuid::new_v4();
        let fresh = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("password_a"),
            existing
        )
        .unwrap();
        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();

        let replacement = format!(
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{existing}\"\n\n\
             [[principal]]\nusername = \"bob\"\npassword_sha256 = \"{}\"\ntenant_id = \"{existing}\"\n\n\
             [[principal]]\nusername = \"carol\"\npassword_sha256 = \"{}\"\ntenant_id = \"{fresh}\"\n\n\
             [[principal]]\nusername = \"dave\"\npassword_sha256 = \"{}\"\ntenant_id = \"{fresh}\"\n",
            sha256_hex("password_a"),
            sha256_hex("password_b"),
            sha256_hex("password_c"),
            sha256_hex("password_d"),
        );
        std::fs::write(&path, replacement).unwrap();

        let outcome = validator.reload_preserving_tenants().unwrap();
        assert_eq!(
            outcome.added_tenants,
            vec![fresh],
            "the only tenant to start is the one a principal newly names"
        );
        let mut expected = vec![existing, fresh];
        expected.sort();
        assert_eq!(
            validator.tenants(),
            expected,
            "the tenant set must be exactly the principals' tenants, nothing else"
        );
        assert_eq!(validator.validate("carol", "password_c"), Some(fresh));
        assert_eq!(validator.validate("dave", "password_d"), Some(fresh));
    }

    // --- M2: gateway principals --------------------------------------------

    fn gateway_key_b64(seed: u8) -> String {
        use base64::Engine as _;
        let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.verifying_key().to_bytes())
    }

    fn gateway_section(kid: &str, seed: u8) -> String {
        format!(
            "[gateway_assertion]\nissuer = \"gateway:ent-1\"\naudience = \"memory:cluster-a\"\n\n\
             [[gateway_assertion.keys]]\nkid = \"{kid}\"\npublic_key = \"{}\"\n",
            gateway_key_b64(seed)
        )
    }

    fn load(body: &str) -> Result<FileAuthValidator, AuthError> {
        let mut file = NamedTempFile::new().unwrap();
        write!(file, "{body}").unwrap();
        let path = file.into_temp_path().keep().unwrap();
        FileAuthValidator::from_path(path.to_str().unwrap())
    }

    /// A `kind = "gateway"` principal authenticates as the gateway, has no
    /// tenant, and is invisible to every tenant-principal path: `validate`
    /// (which the workbench, viz and the legacy MCP path use) refuses it.
    #[test]
    fn a_gateway_principal_authenticates_as_the_gateway_and_never_as_a_tenant() {
        let tenant = Uuid::new_v4();
        let body = format!(
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{tenant}\"\n\n\
             [[principal]]\nusername = \"ferrosa-gateway\"\npassword_sha256 = \"{}\"\nkind = \"gateway\"\n\n{}",
            sha256_hex("pa"),
            sha256_hex("pg"),
            gateway_section("k1", 1)
        );
        let v = load(&body).unwrap();
        assert_eq!(
            v.authenticate("ferrosa-gateway", "pg"),
            Some(AuthenticatedPrincipal::Gateway {
                username: "ferrosa-gateway".into()
            })
        );
        assert_eq!(v.validate("ferrosa-gateway", "pg"), None);
        assert_eq!(v.authenticate("ferrosa-gateway", "wrong"), None);
        assert_eq!(
            v.authenticate("alice", "pa"),
            Some(AuthenticatedPrincipal::Tenant(tenant))
        );
        assert_eq!(v.validate("alice", "pa"), Some(tenant));
        assert_eq!(
            v.tenants(),
            vec![tenant],
            "a gateway principal names no tenant"
        );
        let config = v
            .gateway_assertion()
            .expect("the assertion config is loaded");
        assert_eq!(config.audience, "memory:cluster-a");
        assert_eq!(config.keys.len(), 1);
    }

    #[test]
    fn explicit_kind_tenant_is_a_tenant_principal() {
        let tenant = Uuid::new_v4();
        let body = format!(
            "[[principal]]\nusername = \"a\"\npassword_sha256 = \"{}\"\nkind = \"tenant\"\ntenant_id = \"{tenant}\"\n",
            sha256_hex("p")
        );
        assert_eq!(load(&body).unwrap().validate("a", "p"), Some(tenant));
    }

    /// Every misconfiguration that would leave a gateway unverifiable, or a
    /// principal without a clear tenant, fails the load loudly.
    #[test]
    fn gateway_misconfiguration_fails_the_load() {
        let tenant = Uuid::new_v4();
        let gw = |extra: &str| {
            format!(
                "[[principal]]\nusername = \"gw\"\npassword_sha256 = \"x\"\nkind = \"gateway\"\n{extra}\n"
            )
        };
        let cases = [
            (gw(""), "gateway_assertion"),
            (
                gw(&format!(
                    "tenant_id = \"{tenant}\"\n{}",
                    gateway_section("k1", 1)
                )),
                "no tenant of its own",
            ),
            (
                "[[principal]]\nusername = \"a\"\npassword_sha256 = \"x\"\n".to_string(),
                "tenant_id",
            ),
            (
                "[[principal]]\nusername = \"a\"\npassword_sha256 = \"x\"\nkind = \"admin\"\n"
                    .to_string(),
                "unknown principal kind",
            ),
            (
                gw("[gateway_assertion]\nissuer = \"i\"\naudience = \"a\"\nkeys = []\n"),
                "no keys",
            ),
            (
                gw(
                    "[gateway_assertion]\nissuer = \"i\"\naudience = \"a\"\n\n[[gateway_assertion.keys]]\nkid = \"k\"\npublic_key = \"AAAA\"\n",
                ),
                "32",
            ),
        ];
        for (body, needle) in cases {
            match load(&body) {
                Err(AuthError::AuthFileLoad(message)) => {
                    assert!(message.contains(needle), "{needle}: {message}\n{body}")
                }
                other => {
                    panic!("expected a load error containing {needle:?}, got {other:?}\n{body}")
                }
            }
        }
    }

    /// Key rotation is a SIGHUP: the reload swaps the key list, and adding a
    /// gateway principal is not a tenant-set change.
    #[test]
    fn a_reload_rotates_the_gateway_keys() {
        let tenant = Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("fmem-auth-{}.toml", Uuid::new_v4()));
        let principals = format!(
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{tenant}\"\n\n\
             [[principal]]\nusername = \"gw\"\npassword_sha256 = \"{}\"\nkind = \"gateway\"\n\n",
            sha256_hex("pa"),
            sha256_hex("pg")
        );
        std::fs::write(&path, format!("{principals}{}", gateway_section("old", 1))).unwrap();
        let v = FileAuthValidator::from_path(path.to_str().unwrap()).unwrap();
        assert_eq!(v.gateway_assertion().unwrap().keys[0].kid, "old");

        std::fs::write(&path, format!("{principals}{}", gateway_section("new", 2))).unwrap();
        let outcome = v.reload_preserving_tenants().unwrap();
        assert!(outcome.added_tenants.is_empty());
        assert_eq!(v.gateway_assertion().unwrap().keys[0].kid, "new");
        std::fs::remove_file(&path).ok();
    }

    /// I5: a reload that REMOVES a tenant is still refused, even when it adds one
    /// in the same edit, and the tenant set that was serving keeps serving.
    ///
    /// A removed tenant's worker would keep polling data nobody can authenticate
    /// for, and cancelling it mid-flight could drop that tenant's queued
    /// consolidation work. Shrinking the tenant set stays a restart.
    #[test]
    fn reload_preserving_tenants_refuses_a_removal_and_keeps_the_old_tenants_serving() {
        let removed = Uuid::new_v4();
        let replacement_tenant = Uuid::new_v4();
        let added = Uuid::new_v4();
        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            "[[principal]]\nusername = \"alice\"\npassword_sha256 = \"{}\"\ntenant_id = \"{}\"",
            sha256_hex("password_a"),
            removed
        )
        .unwrap();
        let path = file.path().to_str().unwrap().to_string();
        let validator = FileAuthValidator::from_path(&path).unwrap();

        let replacement = format!(
            "[[principal]]\nusername = \"bob\"\npassword_sha256 = \"{}\"\ntenant_id = \"{replacement_tenant}\"\n\n\
             [[principal]]\nusername = \"carol\"\npassword_sha256 = \"{}\"\ntenant_id = \"{added}\"\n",
            sha256_hex("password_b"),
            sha256_hex("password_c"),
        );
        std::fs::write(&path, replacement).unwrap();

        let error = validator.reload_preserving_tenants().unwrap_err();
        assert!(
            error.to_string().contains("restart required"),
            "the refusal must tell the operator how to apply it: {error}"
        );
        assert_eq!(
            validator.tenants(),
            vec![removed],
            "a refused reload must not change which tenants are served"
        );
        assert_eq!(validator.validate("alice", "password_a"), Some(removed));
        assert_eq!(validator.validate("bob", "password_b"), None);
        assert_eq!(
            validator.validate("carol", "password_c"),
            None,
            "a tenant added alongside a removal must not be half-applied"
        );
    }
}

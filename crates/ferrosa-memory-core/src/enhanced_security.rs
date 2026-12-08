//! Enhanced security mode for rule and claim authorization (U45, D10).
//!
//! Default mode is single-approver: one person on the control channel
//! authorizes a rule or claim (PR #100's human-only flow, never regressed).
//! When the operator enables `enhanced_security_mode`, a rule or claim
//! authorizes only after TWO distinct approvals of the same artifact kind,
//! reference and version, from two different approved controller devices,
//! each with its required review note. Both approvals are ledgered with
//! principal and device fingerprint. While the second approval is pending the
//! artifact stays unauthorized, matching PR #100's fail-closed evaluator.
//!
//! The mode is read ONCE at startup and logged with the source that decided
//! it, the same convention as the registry freshness bound. The effective
//! mode is the strictest of the environment variable and the config-file key
//! (GAP-09): either can turn it on, neither can turn off what the other
//! turned on, and an environment value that is not a recognised flag refuses
//! startup instead of reading as off. Changing it is an
//! operator action that requires a restart; the resolution in this process is
//! final. Disabling the mode does not retroactively cancel artifacts approved
//! while it was on: their ledgered approvals are historical records, not
//! live state to migrate.
//!
//! Server binaries call [`resolve_env_or_config`] once at startup and
//! [`install`] the result, before they serve. Reading the mode before that
//! refuses (GAP-10): an unknown mode authorizes nothing rather than reading
//! the single-approver default. Tests pin a mode with
//! [`install_for_tests`], the only re-settable entry point, so a
//! running server can never drift mid-life. The slot is lock-free
//! (`ArcSwapOption`), installed once by compare-and-swap.

/// Where the effective mode came from, for the startup log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The `FERROSA_MEMORY_ENHANCED_SECURITY_MODE` environment variable.
    Env,
    /// The `security.enhanced_security_mode` config-file key.
    ConfigFile,
    /// Neither named it: the single-approver default.
    Default,
    /// A test pinned the mode directly. Never produced by a server binary.
    Test,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Env => write!(f, "env:FERROSA_MEMORY_ENHANCED_SECURITY_MODE"),
            Self::ConfigFile => write!(f, "config-file:security.enhanced_security_mode"),
            Self::Default => write!(f, "default"),
            Self::Test => write!(f, "test"),
        }
    }
}

/// The resolved mode this process runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Whether two-person approval is required to authorize rules and claims.
    pub enabled: bool,
    /// Where the value came from, for the audit trail.
    pub source: Source,
}

/// The installed mode, or nothing before startup installed it. Lock-free:
/// installed once with a compare-and-swap and read on every authorization.
static SETTINGS: arc_swap::ArcSwapOption<Settings> = arc_swap::ArcSwapOption::const_empty();

/// Whether an uninstalled read has been reported, so a misconfigured process
/// logs the first refusal loudly instead of one line per query.
static UNINSTALLED_READ_REPORTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The environment variable that names the mode.
pub const ENV_VAR: &str = "FERROSA_MEMORY_ENHANCED_SECURITY_MODE";

/// Longest environment value echoed back in a refusal. Anything longer is
/// described by its length, so a misplaced secret is not copied into a log.
const MAX_ECHOED_VALUE_CHARS: usize = 16;

/// Why the mode could not be resolved or installed. A server binary that
/// gets one of these refuses to start: guessing the approval policy is how
/// a self-hoster who asked for two-person approval ends up with one.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    #[error(
        "{ENV_VAR}={shown} is not a recognised value; use true, TRUE, True, 1, false, FALSE, \
         False or 0. Refusing to start rather than guess the approval policy"
    )]
    UnparseableEnv { shown: String },
    #[error(
        "{ENV_VAR} is not valid unicode. Refusing to start rather than guess the approval policy"
    )]
    NonUnicodeEnv,
    #[error(
        "enhanced_security_mode was initialized twice with different values (running {running}, \
         asked for {asked}); it is read once at startup"
    )]
    Conflict { running: bool, asked: bool },
    #[error(
        "not_installed: the enhanced security mode was read before startup installed it, so \
         whether one approval or two authorizes is unknown; refusing rather than assuming \
         single-approver"
    )]
    NotInstalled,
}

/// The spellings a flag accepts. Anything else is not a value.
fn parse_flag(raw: &str) -> Option<bool> {
    match raw {
        "true" | "TRUE" | "True" | "1" => Some(true),
        "false" | "FALSE" | "False" | "0" => Some(false),
        _ => None,
    }
}

/// A refused value as it may appear in a log: short values quoted (escaped,
/// so control characters stay visible), long ones only by length.
fn shown_value(raw: &str) -> String {
    let chars = raw.chars().count();
    if chars <= MAX_ECHOED_VALUE_CHARS {
        format!("{raw:?}")
    } else {
        format!("<{chars} characters, not shown>")
    }
}

/// Read the environment variable. Absent is `None`; a value that is not
/// unicode refuses rather than reading as absent.
pub fn read_env() -> Result<Option<String>, ModeError> {
    match std::env::var(ENV_VAR) {
        Ok(raw) => Ok(Some(raw)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(ModeError::NonUnicodeEnv),
    }
}

/// Resolve the mode the way every server binary does at startup (GAP-09):
/// the effective mode is the STRICTEST of the sources that name it, so
/// enhanced mode is on if either the environment or the config file turns it
/// on, and neither can switch off what the other switched on. An environment
/// value that is not a recognised flag refuses. When the two sources
/// disagree the log says which won and why.
pub fn resolve_env_or_config(
    env_raw: Option<String>,
    config_enabled: bool,
) -> Result<Settings, ModeError> {
    let Some(raw) = env_raw else {
        return Ok(Settings {
            enabled: config_enabled,
            source: if config_enabled {
                Source::ConfigFile
            } else {
                Source::Default
            },
        });
    };
    let Some(env_enabled) = parse_flag(&raw) else {
        return Err(ModeError::UnparseableEnv {
            shown: shown_value(&raw),
        });
    };
    let settings = Settings {
        enabled: env_enabled || config_enabled,
        source: if env_enabled || !config_enabled {
            Source::Env
        } else {
            Source::ConfigFile
        },
    };
    if env_enabled != config_enabled {
        tracing::warn!(
            env_enabled,
            config_enabled,
            enhanced_security_mode = settings.enabled,
            source = %settings.source,
            "{ENV_VAR} and security.enhanced_security_mode disagree; running enhanced security \
             mode because the strictest source wins (neither can switch off what the other \
             switched on)"
        );
    }
    Ok(settings)
}

/// Install the resolved setting. Refuses a second, conflicting
/// initialization: the mode is read once at startup, and a silent flip
/// mid-process would run one policy while the operator asked for another.
pub fn install(settings: Settings) -> Result<(), ModeError> {
    let fresh = Some(std::sync::Arc::new(settings));
    let previous = SETTINGS.compare_and_swap(&None::<std::sync::Arc<Settings>>, fresh);
    if let Some(installed) = previous.as_deref()
        && installed.enabled != settings.enabled
    {
        return Err(ModeError::Conflict {
            running: installed.enabled,
            asked: settings.enabled,
        });
    }
    tracing::info!(
        enhanced_security_mode = settings.enabled,
        source = %settings.source,
        "enhanced security mode resolved (read once at startup; changing it \
         requires a restart. Disabling it later does not cancel approvals \
         recorded while it was on)"
    );
    Ok(())
}

/// The effective mode. Before startup installed it the mode is unknown and
/// the read refuses with [`ModeError::NotInstalled`] (GAP-10): a caller
/// deciding an authorization treats that as "not authorized". The first such
/// read is logged at error level; later ones are not, so a misconfigured
/// process reports the fault once instead of once per query.
pub fn settings() -> Result<Settings, ModeError> {
    if let Some(installed) = SETTINGS.load().as_deref() {
        return Ok(*installed);
    }
    if !UNINSTALLED_READ_REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        tracing::error!(
            "enhanced security mode read before startup installed it; every authorization \
             in this process refuses until it is installed (a server binary must call \
             config::install_enhanced_security_mode before serving)"
        );
    }
    Err(ModeError::NotInstalled)
}

/// Whether two distinct approvals are required to authorize a rule or claim.
/// Refuses before install, like [`settings`].
pub fn enabled() -> Result<bool, ModeError> {
    settings().map(|settings| settings.enabled)
}

/// Re-install the setting from a test. A compiled-in production path never
/// calls this, so a live server cannot flip its policy mid-life; tests rely
/// on the `serial` test mutex to share the single static safely.
#[doc(hidden)]
pub fn install_for_tests(settings: Settings) {
    SETTINGS.store(Some(std::sync::Arc::new(settings)));
}

/// Pin the single-approver default from a test, as a server binary does at
/// startup when neither source names the mode. Every fixture that models a
/// running server needs this or another install; without one, authorization
/// refuses (GAP-10).
#[doc(hidden)]
pub fn install_single_approver_for_tests() {
    install_for_tests(Settings {
        enabled: false,
        source: Source::Test,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(env: &str, config: bool) -> Result<Settings, ModeError> {
        resolve_env_or_config(Some(env.to_owned()), config)
    }

    /// The flag accepts exactly eight spellings. Every other value, near
    /// misses included, is not a value: it neither enables nor disables the
    /// mode, whatever the config file says.
    #[test]
    fn env_parsing_accepts_exactly_the_flag_spellings() {
        for config in [false, true] {
            for raw in ["true", "TRUE", "True", "1"] {
                let settings = resolve(raw, config).expect("a true spelling resolves");
                assert!(settings.enabled, "{raw} must read as enabled");
                assert_eq!(settings.source, Source::Env);
            }
            for raw in ["false", "FALSE", "False", "0"] {
                let settings = resolve(raw, config).expect("a false spelling resolves");
                assert_eq!(settings.enabled, config, "{raw} must never override config");
            }
            for raw in [
                "yes-please",
                "",
                "yes",
                "on",
                "off",
                "no",
                "tRUE",
                " true",
                "2",
            ] {
                let error = resolve(raw, config).expect_err("garbage must refuse");
                assert!(
                    matches!(error, ModeError::UnparseableEnv { .. }),
                    "{raw:?} gave {error:?}"
                );
            }
        }
    }

    /// GAP-09: a source that names the strict mode is never overridden by
    /// another. `false` in the environment must not turn off what the config
    /// file turned on.
    #[test]
    fn env_false_never_weakens_config_true() {
        let settings = resolve("false", true).expect("false is a flag");
        assert!(
            settings.enabled,
            "env=false + config=true must resolve to enhanced mode, got {settings:?}"
        );
        assert_eq!(settings.source, Source::ConfigFile);
    }

    /// GAP-09: `yes` is not a flag. It used to read as off, so `yes` in the
    /// environment silently ran single-approver mode over a config that asked
    /// for two people. Now it refuses startup, naming the variable.
    #[test]
    fn unrecognised_env_value_refuses_startup() {
        let error = resolve("yes", true).expect_err("yes is not a flag");
        let message = error.to_string();
        assert!(message.contains(ENV_VAR), "{message}");
        assert!(message.contains("\"yes\""), "{message}");
        assert!(message.contains("Refusing to start"), "{message}");
    }

    /// A long value is described, never echoed, so a pasted secret in the
    /// wrong variable does not land in the startup log.
    #[test]
    fn long_unrecognised_value_is_not_echoed() {
        // Built at runtime: a key-shaped literal here trips the repo's secret scan.
        let secret = "s".repeat(29);
        let secret = secret.as_str();
        let message = resolve(secret, false).expect_err("not a flag").to_string();
        assert!(!message.contains(secret), "{message}");
        assert!(message.contains("characters, not shown"), "{message}");
    }

    #[test]
    fn absent_env_follows_the_config_file() {
        let on = resolve_env_or_config(None, true).expect("no env");
        assert_eq!((on.enabled, on.source), (true, Source::ConfigFile));
        let off = resolve_env_or_config(None, false).expect("no env");
        assert_eq!((off.enabled, off.source), (false, Source::Default));
    }
}

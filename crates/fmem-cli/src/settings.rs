//! Where `fmem` gets its console URL and its root directory.
//!
//! Config comes from the `--console` flag, then the environment, then a file —
//! and the resolved value is always REPORTED, with its source. A URL that
//! silently differs from what the operator expects points enrollment at the
//! wrong control plane, and enrollment is not undoable.
//!
//! # There is no built-in default, on purpose
//!
//! There used to be one: `https://maas-dev-console.fly.dev`, the DEVELOPMENT
//! control plane. A machine whose config could not be read — missing file,
//! malformed TOML, or the flat `console_url` key that 0.3.3 wrote instead of a
//! `[console]` table — fell through to it, enrolled successfully, and was
//! wrong. Nothing failed; a production install simply lived on the dev control
//! plane. `ferrosa-installer/manifest.toml` refuses to let a build NAME that
//! host for exactly this reason, and this file handed it out anyway.
//!
//! Replacing it with production would be the same defect pointed somewhere
//! friendlier: the machine would still enrol somewhere nobody chose. So an
//! unresolved console is an ERROR that names every place that was consulted.
//!
//! Correctness: Correct when the effective console URL and where it came from
//! are both visible before anything is sent to it, and when no URL at all is
//! refused rather than invented.
//! Last revised: 2026-09-21
//! Last changed: Removed the built-in dev-console fallback; unresolved is now an error.

use std::path::{Path, PathBuf};

/// Environment variable naming the console origin.
pub const CONSOLE_URL_ENV: &str = "FMEM_CONSOLE_URL";

/// Environment variable naming the Ferrosa root.
pub const ROOT_ENV: &str = "FERROSA_HOME";

/// Where a setting came from, so it can be shown alongside its value.
///
/// Every variant is a place a HUMAN put a value. There is no variant for a
/// value this program chose on its own, because it no longer chooses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// From the `--console` flag.
    Flag,
    /// From [`CONSOLE_URL_ENV`].
    Environment,
    /// From `config/fmem.toml`.
    ConfigFile,
}

impl Source {
    /// How to describe this in one short phrase.
    #[must_use]
    pub fn describe(self) -> &'static str {
        match self {
            Self::Flag => "--console",
            Self::Environment => CONSOLE_URL_ENV,
            Self::ConfigFile => "config/fmem.toml",
        }
    }
}

/// A resolved setting and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub value: String,
    pub source: Source,
}

/// What the config file turned out to be, when it did not yield a console URL.
///
/// These are kept apart rather than collapsed into "no URL" because they send
/// an operator to four different actions, and the previous code discarded the
/// difference with `.ok()?` on both the read and the parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigState {
    /// No file at that path.
    Missing,
    /// The file is there and could not be read. Carries the OS reason.
    Unreadable(String),
    /// The file is there and is not valid TOML. Carries the parser's reason.
    Malformed(String),
    /// Valid TOML with no usable `[console]` `url`.
    ///
    /// `legacy_flat_key` records that a top-level `console_url` was found
    /// instead. 0.3.3 wrote that shape, and it is read by nothing — the reader
    /// wants `parsed["console"]["url"]`, so a flat key is not an error, it is
    /// simply absent. That is the mismatch that made the old fallback fire on
    /// real machines, and naming it here is what turns a confusing file into a
    /// one-read diagnosis.
    NoConsoleUrl { legacy_flat_key: bool },
}

/// No console origin could be resolved, and everything that was consulted.
///
/// Deliberately not a fallback. See this module's header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unconfigured {
    /// The config file that was consulted, whether or not it exists.
    pub config_path: PathBuf,
    /// What that file turned out to be.
    pub config_state: ConfigState,
}

impl std::fmt::Display for Unconfigured {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let path = self.config_path.display();
        writeln!(f, "no console origin is configured.")?;
        writeln!(f)?;
        // All three sources are listed, in precedence order, each with what it
        // actually held. An operator who set one of them needs to see which one
        // this program did not see.
        writeln!(f, "  {:<18}not given", "--console")?;
        writeln!(f, "  {CONSOLE_URL_ENV:<18}unset or empty")?;
        write!(f, "  {path}\n      ")?;
        match &self.config_state {
            ConfigState::Missing => writeln!(f, "does not exist")?,
            ConfigState::Unreadable(reason) => writeln!(f, "could not be read: {reason}")?,
            ConfigState::Malformed(reason) => writeln!(f, "is not valid TOML: {reason}")?,
            ConfigState::NoConsoleUrl {
                legacy_flat_key: false,
            } => writeln!(f, "has no [console] url")?,
            // Said outright, because the file LOOKS correct to a reader who
            // does not know the reader wants a table. This is the 0.3.3 shape.
            ConfigState::NoConsoleUrl {
                legacy_flat_key: true,
            } => writeln!(
                f,
                "has a top-level `console_url`, which is not read.\n      \
                 The value must live under a [console] table, as below."
            )?,
        }
        writeln!(f)?;
        writeln!(f, "Set one of:")?;
        writeln!(f, "  fmem --console https://console.fmem.ai ...")?;
        writeln!(f, "  {CONSOLE_URL_ENV}=https://console.fmem.ai")?;
        writeln!(f, "  {path}")?;
        writeln!(f, "      [console]")?;
        writeln!(f, "      url = \"https://console.fmem.ai\"")?;
        writeln!(f)?;
        write!(
            f,
            "There is no built-in default on purpose: one used to point at the \
             development\ncontrol plane, so a machine that reached this point \
             enrolled there and succeeded.\nEnrollment is not undoable."
        )
    }
}

impl std::error::Error for Unconfigured {}

/// The Ferrosa root directory.
///
/// `FERROSA_HOME` first so a test, or a second install, can point somewhere
/// else without touching the operator's real one.
#[must_use]
pub fn root() -> PathBuf {
    if let Ok(dir) = std::env::var(ROOT_ENV) {
        let trimmed = dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    home().join(".ferrosa")
}

fn home() -> PathBuf {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from)
}

/// Resolve the console origin, given an optional explicit override.
///
/// Precedence: the `--console` flag, then the environment, then
/// `config/fmem.toml`. The flag is separate from the environment so a one-off
/// command can point elsewhere without exporting anything into a shell that
/// later runs a different command.
///
/// # Errors
///
/// [`Unconfigured`] when none of the three named a usable origin. There is no
/// fourth source to fall through to; see this module's header.
pub fn console_url(root: &Path, flag: Option<&str>) -> Result<Resolved, Unconfigured> {
    if let Some(value) = flag.map(str::trim).filter(|v| !v.is_empty()) {
        return Ok(Resolved {
            value: normalize(value),
            source: Source::Flag,
        });
    }
    if let Some(value) = std::env::var(CONSOLE_URL_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        return Ok(Resolved {
            value: normalize(&value),
            source: Source::Environment,
        });
    }
    let config_path = config_path(root);
    match console_url_from_config(&config_path) {
        Ok(value) => Ok(Resolved {
            value: normalize(&value),
            source: Source::ConfigFile,
        }),
        Err(config_state) => Err(Unconfigured {
            config_path,
            config_state,
        }),
    }
}

/// Where the console config lives, under a given root.
#[must_use]
pub fn config_path(root: &Path) -> PathBuf {
    root.join("config").join("fmem.toml")
}

/// Read `[console] url` from `config/fmem.toml`.
///
/// Every failure is NAMED. This used to be `.ok()?` twice over, so an
/// unreadable file and a malformed one were indistinguishable from an absent
/// one — and all three landed on the same silent dev-console default.
fn console_url_from_config(path: &Path) -> Result<String, ConfigState> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(ConfigState::Missing),
        Err(e) => return Err(ConfigState::Unreadable(e.to_string())),
    };
    let parsed: toml::Value =
        toml::from_str(&text).map_err(|e| ConfigState::Malformed(e.message().to_string()))?;

    if let Some(url) = parsed
        .get("console")
        .and_then(|c| c.get("url"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|u| !u.is_empty())
    {
        return Ok(url.to_string());
    }

    Err(ConfigState::NoConsoleUrl {
        legacy_flat_key: parsed.get("console_url").is_some(),
    })
}

/// Strip a trailing slash so `{base}/v1/...` never doubles it.
fn normalize(url: &str) -> String {
    url.trim().trim_end_matches('/').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A root with a `config/fmem.toml` containing `body`.
    fn root_with_config(body: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().expect("tmp");
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).expect("mkdir");
        std::fs::write(cfg.join("fmem.toml"), body).expect("write");
        tmp
    }

    /// A flag beats everything, so one command can point elsewhere without
    /// changing the shell every later command inherits.
    #[test]
    fn an_explicit_flag_wins() {
        let tmp = tempfile::tempdir().expect("tmp");
        let got = console_url(tmp.path(), Some("https://flag.test/")).expect("resolved");
        assert_eq!(got.value, "https://flag.test");
        assert_eq!(got.source, Source::Flag);
    }

    /// Every source describes ITSELF.
    ///
    /// The report exists so an operator can see where the URL came from before
    /// enrolling against it. A flag that reported "FMEM_CONSOLE_URL" would send
    /// someone to check an environment variable they never set — which is what
    /// this did until a live run put the wrong label on screen.
    #[test]
    fn each_source_describes_itself_accurately() {
        assert_eq!(Source::Flag.describe(), "--console");
        assert_eq!(Source::Environment.describe(), CONSOLE_URL_ENV);
        assert_eq!(Source::ConfigFile.describe(), "config/fmem.toml");

        let all = [Source::Flag, Source::Environment, Source::ConfigFile];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a.describe(), b.describe(), "two sources read the same");
            }
        }
    }

    /// A config file resolves, and says so.
    #[test]
    fn a_config_file_resolves_and_is_labelled() {
        let tmp = root_with_config("[console]\nurl = \"https://console.dev.fmem.ai\"\n");
        let got = console_url(tmp.path(), None).expect("resolved");
        assert_eq!(got.value, "https://console.dev.fmem.ai");
        assert_eq!(got.source, Source::ConfigFile);
    }

    /// THE POINT OF THIS MODULE.
    ///
    /// With nothing configured there is no URL. There was one:
    /// `maas-dev-console.fly.dev`, the development control plane. A machine
    /// that got here enrolled against it, succeeded, and was wrong — silently,
    /// because a successful enrollment looks identical either way.
    #[test]
    fn nothing_configured_is_an_error_not_a_default() {
        let tmp = tempfile::tempdir().expect("tmp");
        let error = console_url(tmp.path(), None).expect_err("must not resolve");
        assert_eq!(error.config_state, ConfigState::Missing);
        assert_eq!(error.config_path, tmp.path().join("config/fmem.toml"));
    }

    /// The message must name the file that was consulted, by full path, and
    /// every other place a value could have come from. An error that says only
    /// "no console configured" sends an operator looking for the file.
    #[test]
    fn the_error_names_every_place_that_was_consulted() {
        let tmp = tempfile::tempdir().expect("tmp");
        let message = console_url(tmp.path(), None)
            .expect_err("must not resolve")
            .to_string();

        let path = tmp.path().join("config/fmem.toml");
        assert!(
            message.contains(&path.display().to_string()),
            "no config path in:\n{message}"
        );
        assert!(message.contains("--console"), "no flag in:\n{message}");
        assert!(
            message.contains(CONSOLE_URL_ENV),
            "no env var in:\n{message}"
        );
        assert!(
            message.contains("[console]") && message.contains("url = "),
            "no example of the shape to write in:\n{message}"
        );
        assert!(
            message.contains("does not exist"),
            "does not say WHY the file yielded nothing:\n{message}"
        );
    }

    /// The four config failures are told apart, because they need four
    /// different actions. They used to be one silent `.ok()?`.
    #[test]
    fn each_way_the_config_can_fail_is_reported_distinctly() {
        let missing = tempfile::tempdir().expect("tmp");
        assert_eq!(
            console_url(missing.path(), None).unwrap_err().config_state,
            ConfigState::Missing
        );

        let broken = root_with_config("not [ valid");
        assert!(matches!(
            console_url(broken.path(), None).unwrap_err().config_state,
            ConfigState::Malformed(_)
        ));

        let empty = root_with_config("[console]\nurl = \"\"\n");
        assert_eq!(
            console_url(empty.path(), None).unwrap_err().config_state,
            ConfigState::NoConsoleUrl {
                legacy_flat_key: false
            }
        );

        let other = root_with_config("[something]\nelse = 1\n");
        assert_eq!(
            console_url(other.path(), None).unwrap_err().config_state,
            ConfigState::NoConsoleUrl {
                legacy_flat_key: false
            }
        );
    }

    /// A malformed config is now FATAL, where it used to fall back.
    ///
    /// It fell back to the development console, so a typo in this file moved a
    /// production machine onto the dev control plane and nothing said a word.
    /// The message has to carry the parser's own reason, or the operator is
    /// told the file is broken without being told where.
    #[test]
    fn a_broken_config_fails_and_says_what_is_broken() {
        let tmp = root_with_config("not [ valid");
        let message = console_url(tmp.path(), None)
            .expect_err("a broken config must not resolve")
            .to_string();
        assert!(
            message.contains("is not valid TOML"),
            "does not say the file is malformed:\n{message}"
        );
    }

    /// The 0.3.3 shape, diagnosable in ONE read of the message.
    ///
    /// Those machines have a flat top-level `console_url`. The reader wants
    /// `parsed["console"]["url"]`, so the flat key is not an error — it is
    /// absent, and the old code fell through to the dev console. The file LOOKS
    /// right to anyone who does not already know a table is required, so the
    /// message has to point at the key itself. (Teaching the reader to accept
    /// the flat key is tracked separately as t_808fdfd6; this only diagnoses.)
    #[test]
    fn a_flat_console_url_key_is_named_rather_than_ignored() {
        let tmp = root_with_config("console_url = \"https://console.fmem.ai\"\n");
        let error = console_url(tmp.path(), None).expect_err("a flat key is not read");
        assert_eq!(
            error.config_state,
            ConfigState::NoConsoleUrl {
                legacy_flat_key: true
            }
        );

        let message = error.to_string();
        assert!(
            message.contains("console_url"),
            "does not name the key that is present:\n{message}"
        );
        assert!(
            message.contains("[console]"),
            "does not show the shape it must have instead:\n{message}"
        );
    }

    /// Trailing slashes are stripped everywhere, from every source.
    ///
    /// `{base}/v1/device-auth/start` with a trailing slash produces a double
    /// slash, which some proxies 404 and others silently rewrite — a difference
    /// that shows up only in deployment.
    #[test]
    fn a_trailing_slash_never_survives() {
        let tmp = tempfile::tempdir().expect("tmp");
        assert_eq!(
            console_url(tmp.path(), Some("https://x.test///"))
                .expect("resolved")
                .value,
            "https://x.test"
        );

        let cfg = root_with_config("[console]\nurl = \"https://y.test/\"\n");
        assert_eq!(
            console_url(cfg.path(), None).expect("resolved").value,
            "https://y.test"
        );
    }

    /// An empty flag or an empty config value falls through rather than
    /// producing an empty base URL that would build nonsense requests. With
    /// nothing left to fall through TO, that is now an error.
    #[test]
    fn empty_values_fall_through_to_the_error() {
        let tmp = tempfile::tempdir().expect("tmp");
        assert!(console_url(tmp.path(), Some("   ")).is_err());

        let cfg = root_with_config("[console]\nurl = \"   \"\n");
        assert!(console_url(cfg.path(), None).is_err());
    }

    /// No constant in this module may hold a console URL.
    ///
    /// The regression this guards is not "the default is wrong" — it is "there
    /// is a default at all". Pointing it at production would be the same
    /// defect: a machine whose config cannot be read would still enrol
    /// somewhere nobody chose, and still succeed.
    ///
    /// It matches a DECLARATION, not the word "const" near the word "https".
    /// The first draft of this test flagged its own detector line, which is the
    /// failure `tests/container/smoke.sh` in ferrosa-installer records: a check
    /// that cannot tell a setting from prose about a setting is not checking
    /// the thing it is named for. The prose above is deliberate and must not
    /// trip it.
    ///
    /// Scope, so this is not over-trusted: it catches only the CONST form. A
    /// URL written inline in the resolver slips past it, and is caught instead
    /// by `nothing_configured_is_an_error_not_a_default` and the four beside
    /// it, which is where the behavioural guarantee actually lives. Verified by
    /// sabotage: an inline `Ok(...)` fallback fails six of these tests and not
    /// this one.
    #[test]
    fn this_module_hands_out_no_console_url_of_its_own() {
        let declarations: Vec<_> = include_str!("settings.rs")
            .lines()
            .enumerate()
            .filter(|(_, line)| {
                let code = line.trim_start();
                (code.starts_with("const ") || code.starts_with("pub const "))
                    && code.contains("= \"http")
            })
            .map(|(i, line)| format!("{}: {}", i + 1, line.trim()))
            .collect();
        assert!(
            declarations.is_empty(),
            "a console URL constant is back:\n{}",
            declarations.join("\n")
        );
    }
}

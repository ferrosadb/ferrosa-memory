//! Command-line arguments of the `ferrosa-memory-mcp` server.
//!
//! Lives in core so the setup CLI's client-config previews can be tested
//! against the exact set of flags the server accepts. The server rejects every
//! other argument: silently ignoring one is how a `--config` launch once
//! started, reported healthy, and loaded no config at all.

use std::path::PathBuf;

/// Flags that take a value (`--flag value` or `--flag=value`).
pub const VALUE_FLAGS: &[&str] = &["--config"];

/// Flags that take no value.
pub const SWITCH_FLAGS: &[&str] = &["--debug", "--allow-default-config"];

/// Flags answered before startup (`main` prints and exits).
pub const META_FLAGS: &[&str] = &["--version", "-V", "--help", "-h"];

/// Parsed server arguments.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct McpArgs {
    /// Verbose logging.
    pub debug: bool,
    /// Explicit config file; highest precedence, never falls back.
    pub config: Option<PathBuf>,
    /// Dev-only opt-in to start with the built-in localhost defaults when no
    /// config is found anywhere.
    pub allow_default_config: bool,
}

/// An argument the server cannot accept.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CliError {
    /// Not a flag this binary defines.
    #[error("unknown argument `{0}`")]
    Unknown(String),
    /// A value flag with no (or an empty, or flag-like) value.
    #[error("`{0}` requires a value")]
    MissingValue(String),
    /// A value flag given twice.
    #[error("`{0}` was given more than once")]
    Repeated(String),
}

/// Parse the arguments after the program name.
///
/// Rejects anything not listed in [`VALUE_FLAGS`], [`SWITCH_FLAGS`] or
/// [`META_FLAGS`], including positional arguments.
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<McpArgs, CliError> {
    let mut out = McpArgs::default();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if VALUE_FLAGS.contains(&n) => (n.to_string(), Some(v.to_string())),
            _ => (arg.clone(), None),
        };
        match name.as_str() {
            "--debug" if inline.is_none() => out.debug = true,
            "--allow-default-config" if inline.is_none() => out.allow_default_config = true,
            n if META_FLAGS.contains(&n) => {}
            "--config" => {
                let value = inline.or_else(|| it.next()).unwrap_or_default();
                if value.is_empty() || value.starts_with("--") {
                    return Err(CliError::MissingValue(name));
                }
                if out.config.replace(PathBuf::from(value)).is_some() {
                    return Err(CliError::Repeated(name));
                }
            }
            _ => return Err(CliError::Unknown(arg)),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn no_arguments_is_the_default() {
        assert_eq!(parse_args(args(&[])), Ok(McpArgs::default()));
    }

    #[test]
    fn config_takes_a_separate_or_equals_value() {
        for v in [
            args(&["--config", "/x/m.toml"]),
            args(&["--config=/x/m.toml"]),
        ] {
            let got = parse_args(v).expect("valid");
            assert_eq!(got.config, Some(PathBuf::from("/x/m.toml")));
        }
    }

    #[test]
    fn switches_are_recognised() {
        let got = parse_args(args(&["--debug", "--allow-default-config"])).expect("valid");
        assert!(got.debug && got.allow_default_config);
    }

    #[test]
    fn unknown_arguments_are_rejected_and_named() {
        for bad in [&["--bogus"][..], &["serve"], &["--config-file=x"], &["-x"]] {
            let err = parse_args(args(bad)).expect_err("must reject");
            assert!(err.to_string().contains(bad[0]), "{err}");
        }
    }

    #[test]
    fn config_without_a_value_is_rejected() {
        for bad in [&["--config"][..], &["--config="], &["--config", "--debug"]] {
            assert!(parse_args(args(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn repeated_config_is_rejected() {
        assert!(parse_args(args(&["--config", "a", "--config=b"])).is_err());
    }

    #[test]
    fn meta_flags_are_accepted_by_the_parser() {
        for f in ["--version", "-V", "--help", "-h"] {
            assert!(parse_args(args(&[f])).is_ok(), "{f}");
        }
    }
}

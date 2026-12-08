//! The operator's stop switch for capture, as `scripts/hooks/ferrosa-memory-turn-hook.py`
//! has it, so retiring that script does not retire the switch.
//!
//! Either of two switches stops every capture: `FERROSA_MEMORY_CAPTURE=off` (or `0`,
//! `false`, `no`, `disabled`) in the hook's environment, or a `NO_CAPTURE` file in the
//! hook directory (`$FERROSA_MEMORY_HOOK_DIR`, else `~/.config/ferrosa-memory/hooks`).
//! While one is set, a turn-ending event records nothing **and** moves the read
//! cursor past the turn, so turning capture back on never sweeps up what was said
//! while it was off.
//!
//! What the script did and this does not: its `announce` step wrote a notice file that
//! the following `ingest-turn` process had to find before writing. That handshake
//! existed because the installed wrapper ran two processes for one event; `fmem hook`
//! is one process, so the check it stood for is the switch read at commit time. The
//! heads-up the script printed while a turn ran is [`heads_up`].

use std::path::{Path, PathBuf};

/// The values of `FERROSA_MEMORY_CAPTURE` that turn capture off.
pub const CAPTURE_OFF_VALUES: &[&str] = &["off", "0", "false", "no", "disabled"];

/// The file whose presence stops every capture for this install.
pub const NO_CAPTURE_FILENAME: &str = "NO_CAPTURE";

/// Whether this run may capture.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Capture {
    /// Capture is on.
    #[default]
    On,
    /// Capture is off, and why: the switch that did it.
    Off(String),
}

/// The hook directory: `$FERROSA_MEMORY_HOOK_DIR`, else `~/.config/ferrosa-memory/hooks`.
#[must_use]
pub fn hook_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FERROSA_MEMORY_HOOK_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("ferrosa-memory")
        .join("hooks")
}

/// The stop-switch file under `hook_dir`.
#[must_use]
pub fn stop_switch(hook_dir: &Path) -> PathBuf {
    hook_dir.join(NO_CAPTURE_FILENAME)
}

/// The capture state for `FERROSA_MEMORY_CAPTURE`'s value and this hook directory.
#[must_use]
pub fn capture_state(env_value: Option<&str>, hook_dir: &Path) -> Capture {
    if let Some(value) = env_value {
        let value = value.trim().to_ascii_lowercase();
        if CAPTURE_OFF_VALUES.contains(&value.as_str()) {
            return Capture::Off(format!("FERROSA_MEMORY_CAPTURE={value}"));
        }
    }
    let switch = stop_switch(hook_dir);
    if switch.exists() {
        return Capture::Off(format!("{} exists", switch.display()));
    }
    Capture::On
}

/// The capture state of this process.
#[must_use]
pub fn current() -> Capture {
    capture_state(
        std::env::var("FERROSA_MEMORY_CAPTURE").ok().as_deref(),
        &hook_dir(),
    )
}

/// The heads-up a prompt gets while its turn runs: that the turn will be captured
/// when it ends, and how to stop it. `FERROSA_MEMORY_NOTICE=off` silences it.
#[must_use]
pub fn heads_up(hook_dir: &Path, capture: &Capture) -> String {
    match capture {
        Capture::On => format!(
            "this turn will be captured to memory when it ends; stop it with: touch {} \
             (or FERROSA_MEMORY_CAPTURE=off)",
            stop_switch(hook_dir).display()
        ),
        Capture::Off(why) => {
            format!("memory capture is off ({why}); nothing from this turn will be written")
        }
    }
}

/// Whether `FERROSA_MEMORY_NOTICE` asks for the heads-up (default on).
#[must_use]
pub fn notice_wanted(env_value: Option<&str>) -> bool {
    !matches!(
        env_value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn either_switch_turns_capture_off_and_names_itself() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(capture_state(None, dir.path()), Capture::On);
        assert_eq!(capture_state(Some("on"), dir.path()), Capture::On);
        assert_eq!(
            capture_state(Some(" Disabled "), dir.path()),
            Capture::Off("FERROSA_MEMORY_CAPTURE=disabled".into())
        );
        std::fs::write(stop_switch(dir.path()), "").expect("switch");
        let Capture::Off(why) = capture_state(None, dir.path()) else {
            panic!("the NO_CAPTURE file must turn capture off");
        };
        assert!(why.contains("NO_CAPTURE"), "{why}");
    }

    #[test]
    fn the_heads_up_names_the_switch() {
        let dir = Path::new("/h");
        assert!(heads_up(dir, &Capture::On).contains("touch /h/NO_CAPTURE"));
        assert!(heads_up(dir, &Capture::Off("x".into())).contains("capture is off (x)"));
        assert!(notice_wanted(None) && notice_wanted(Some("yes")));
        assert!(!notice_wanted(Some("off")));
    }
}

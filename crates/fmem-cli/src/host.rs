//! Small host-facing helpers shared by every front end that enrolls a system.
//!
//! These were private to the `fmem` binary until the menu bar agent needed the
//! same four behaviours. They are here rather than duplicated because three of
//! them encode a decision that is not obvious from the code:
//!
//! - [`open_browser`] never fails an enrollment. The code and URL are on screen
//!   before it is called, so a machine with no browser still enrolls.
//! - [`hostname`] always returns something. An empty label enrolls a device with
//!   no name at all, in the one list an operator uses to tell devices apart.
//! - [`group`] breaks a fingerprint up. An unbroken 64-character run is what
//!   people skip rather than compare, and comparing it is the security content
//!   of every screen that shows one.
//!
//! Correctness: Correct when a missing browser or hostname degrades the display
//! and never the enrollment.
//! Last revised: 2026-08-25
//! Last changed: Lifted from the fmem binary so the menu bar agent can reuse it.

/// Try to open a URL in the operator's browser.
///
/// Best effort by design, and its failure is never fatal: the code and URL are
/// already on screen, so a machine with no browser is not a machine that cannot
/// enroll. Returns whether a launcher was found and exited cleanly.
pub fn open_browser(url: &str) -> std::io::Result<bool> {
    let launcher = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "windows") {
        "explorer"
    } else {
        "xdg-open"
    };
    Ok(std::process::Command::new(launcher)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false))
}

/// This host's short name, never empty.
#[must_use]
pub fn hostname() -> String {
    std::process::Command::new("hostname")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|h| h.trim().trim_end_matches(".local").to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown-host".to_string())
}

/// Lower-case hex, for public keys on the wire.
#[must_use]
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Group a fingerprint for reading. An unbroken 64-character run is what people
/// skip rather than compare.
#[must_use]
pub fn group(fingerprint: &str) -> String {
    fingerprint
        .as_bytes()
        .chunks(4)
        .take(8)
        .map(|c| String::from_utf8_lossy(c).to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fingerprint_is_grouped_for_reading() {
        let fp = "a8b5d7b03245836841d1e30cf27d550b";
        let shown = group(fp);
        assert!(shown.starts_with("a8b5 d7b0"), "{shown}");
        // Truncated for display, but never re-joined into something that looks
        // like a different full fingerprint.
        assert_eq!(shown.replace(' ', ""), &fp[..32.min(fp.len())]);
    }

    #[test]
    fn hex_round_trips_a_public_key() {
        assert_eq!(hex(&[0x00, 0x0f, 0xff]), "000fff");
        assert_eq!(hex(&[]), "");
    }

    /// A hostname is always produced, even where the command is unavailable —
    /// an empty label would enroll a device with no name at all.
    #[test]
    fn a_hostname_is_never_empty() {
        assert!(!hostname().is_empty());
    }
}

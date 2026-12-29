//! The bearer token: read from a private file, compared in constant time.
use anyhow::{Context, Result, ensure};
use axum::http::{HeaderMap, header};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use subtle::ConstantTimeEq;

const MIN_BYTES: usize = 16;
const MAX_BYTES: usize = 4096;

/// A bearer token. It has no `Debug` or `Display`, so it cannot be logged.
pub struct Token(String);

impl Token {
    /// Read the token from a file only its owner can read.
    ///
    /// # Errors
    ///
    /// The file cannot be read, other users can access it, or it does not hold
    /// one token of 16 to 4096 characters. The error names the file and never
    /// its content.
    pub fn from_file(path: &Path) -> Result<Self> {
        Self::read(path).with_context(|| format!("token file {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "is not a regular file");
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "is open to other users; run chmod 600 on it"
        );
        let mut bytes = Vec::with_capacity(MAX_BYTES);
        // Two bytes over the limit for a line ending, one to notice more.
        file.take(MAX_BYTES as u64 + 3).read_to_end(&mut bytes)?;
        while bytes.last().is_some_and(|b| matches!(b, b'\r' | b'\n')) {
            bytes.pop();
        }
        ensure!(
            (MIN_BYTES..=MAX_BYTES).contains(&bytes.len()),
            "must hold one token of {MIN_BYTES} to {MAX_BYTES} characters"
        );
        ensure!(
            bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(b)),
            "holds a character that a bearer token cannot have"
        );
        let token = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("is not ASCII"))?;
        Ok(Self(token))
    }

    /// Whether the request carries this token. Only a wrong length can be
    /// told from the time this takes.
    pub(crate) fn authorizes(&self, headers: &HeaderMap) -> bool {
        let Some(value) = headers.get(header::AUTHORIZATION) else {
            return false;
        };
        let Some((scheme, sent)) = value
            .as_bytes()
            .split_at_checked(b"Bearer ".len())
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case(b"Bearer "))
        else {
            return false;
        };
        debug_assert_eq!(scheme.len(), b"Bearer ".len());
        self.0.as_bytes().ct_eq(sent).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::fs::Permissions;

    const TOKEN: &str = "0123456789abcdef-token";

    fn file(content: &[u8], mode: u32) -> tempfile::NamedTempFile {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), content).unwrap();
        std::fs::set_permissions(file.path(), Permissions::from_mode(mode)).unwrap();
        file
    }

    fn refused(content: &[u8], mode: u32) -> String {
        let file = file(content, mode);
        let error = Token::from_file(file.path()).err().expect("refused");
        let text = format!("{error:#}");
        assert!(text.contains(&file.path().display().to_string()), "{text}");
        text
    }

    #[test]
    fn a_private_file_with_a_line_ending_is_read() {
        let file = file(format!("{TOKEN}\r\n").as_bytes(), 0o600);
        assert_eq!(Token::from_file(file.path()).unwrap().0, TOKEN);
    }

    #[test]
    fn unusable_files_are_refused_without_quoting_them() {
        assert!(refused(TOKEN.as_bytes(), 0o640).contains("chmod 600"));
        assert!(refused(b"short", 0o600).contains("16 to 4096"));
        assert!(refused(&[b'a'; MAX_BYTES + 1], 0o600).contains("16 to 4096"));
        let two = refused(b"0123456789abcdef secret", 0o600);
        assert!(
            !two.contains("secret") && two.contains("character"),
            "{two}"
        );
        let missing = Token::from_file(Path::new("/nonexistent/token")).err();
        assert!(format!("{:#}", missing.unwrap()).contains("/nonexistent/token"));
    }

    #[test]
    fn only_the_whole_token_authorizes() {
        let token = Token(TOKEN.into());
        let sent = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::AUTHORIZATION, HeaderValue::from_str(value).unwrap());
            token.authorizes(&headers)
        };
        assert!(sent(&format!("Bearer {TOKEN}")));
        assert!(sent(&format!("bearer {TOKEN}")));
        assert!(!sent(TOKEN));
        assert!(!sent("Bearer "));
        assert!(!sent("Bear"));
        assert!(!sent(&format!("Bearer {}", &TOKEN[1..])));
        assert!(!sent(&format!("Bearer {TOKEN}x")));
        assert!(!sent(&format!("Basic  {TOKEN}")));
        assert!(!token.authorizes(&HeaderMap::new()));
    }
}

//! Removing secrets from a file's text before it is stored or sent.
//!
//! Token shapes (cloud keys, private keys, passwords in URLs, ...) go
//! everywhere ([`crate::secret_patterns`]). What is written after a
//! secret-sounding name (`password: ...`) goes by what kind of file it is in:
//!
//! - settings and logs: always.
//! - prose, and comments in code: unless it plainly is no secret. It is kept
//!   when it reads like a sentence (`Password: must have 12 characters`), names
//!   where the secret is (`$PASSWORD`, `config.password`) or is an expression.
//!   When in doubt it goes: a lost line is a smaller loss than a stored
//!   password.
//! - code: when it is written like a value. `let token = next_token();` stays.
//!
//! Correctness: the number of lines stays, so passages keep their line
//! numbers. It is a guard, not a guarantee, and the documentation says what it
//! misses: a password without such a name on its line.

use std::ops::Range;

use super::select::Kind;
use crate::secret_patterns;

/// Replace the secrets in `text` with a placeholder. Returns the text and how
/// many were replaced.
#[must_use]
pub fn redact(text: &str, kind: Kind) -> (String, u32) {
    redact_part(text, 0..text.len(), kind)
}

/// The same for the `part` of a longer `text`. What is around the part tells
/// that something is a secret when its name or its first half is outside.
/// Counts the secrets that begin in the part.
#[must_use]
pub fn redact_part(text: &str, part: Range<usize>, kind: Kind) -> (String, u32) {
    let mut out = String::with_capacity(part.len());
    let (mut at, mut count) = (part.start, 0);
    for found in secret_patterns::find_judged(text, |value| judge(text, kind, value)) {
        let (start, end) = (found.start.max(part.start), found.end.min(part.end));
        if start >= end {
            continue;
        }
        out.push_str(&text[at..start]);
        out.push_str(if found.id == secret_patterns::PRIVATE_KEY_BLOCK {
            "[redacted private key]"
        } else {
            "[redacted]"
        });
        out.extend(text[start..end].chars().filter(|c| *c == '\n'));
        at = end;
        count += u32::from(found.start >= part.start);
    }
    out.push_str(&text[at..part.end]);
    (out, count)
}

/// What of the value `at` of a secret-sounding name is a secret.
fn judge(text: &str, kind: Kind, at: Range<usize>) -> Option<Range<usize>> {
    if matches!(kind, Kind::Settings | Kind::Log) {
        return Some(at);
    }
    let (before, value) = (&text[..at.start], &text[at.clone()]);
    let line = &before[before.rfind('\n').map_or(0, |i| i + 1)..];
    if line.is_empty() || before.ends_with("$$") {
        // A block on the lines below its name, or a quoted block of SQL.
        return Some(at);
    }
    if before.ends_with(['"', '\'']) {
        let closed = text[at.end..].starts_with(['"', '\'']);
        let is_prose = kind != Kind::Code || is_comment(line);
        let triple = before.ends_with(r#"""""#) || before.ends_with("'''");
        if closed && (triple || !(is_prose && value.contains('\n') || has_blank_line(value))) {
            return (value.chars().count() >= 4).then_some(at);
        }
        // The quote is not closed where it should be, so it is no quote.
        let end = at.start + value.find('\n').unwrap_or(value.len());
        return prose(line, text, at.start..end);
    }
    if is_flag(line) {
        let word = first_word(value);
        return (!word.starts_with(['$', '<', '-', '(', '{', '`'])).then(|| range(at.start, word));
    }
    if kind == Kind::Code && !is_comment(line) {
        return is_literal(line, value).then_some(at);
    }
    prose(line, text, at)
}

fn range(start: usize, of: &str) -> Range<usize> {
    start..start + of.len()
}

fn has_blank_line(value: &str) -> bool {
    let mut inner = value.split('\n').skip(1);
    inner.any(|line| line.trim().is_empty())
}

fn first_word(value: &str) -> &str {
    value.split_whitespace().next().unwrap_or("")
}

/// `... --password `, with the value after it.
fn is_flag(line: &str) -> bool {
    line.ends_with([' ', '\t'])
        && line
            .split_whitespace()
            .next_back()
            .is_some_and(|name| name.starts_with('-') && !name.contains([':', '=']))
}

fn is_comment(line: &str) -> bool {
    let marks = ["//", "#", "--", "/*", "*", ";", "%", "<!--"];
    let begins = |mark: &&str| line.trim_start().starts_with(*mark);
    marks.iter().any(begins) || line.contains(" //") || line.contains(" # ")
}

/// Whether `value`, unquoted in code, is written like a secret.
fn is_literal(line: &str, value: &str) -> bool {
    let plain = !value.contains(|c: char| c.is_whitespace() || "()[]{}<>\"'`".contains(c));
    let has = |class: fn(&char) -> bool| value.chars().any(|c| class(&c));
    let mixed = value.len() >= 8
        && has(char::is_ascii_digit)
        && has(char::is_ascii_alphabetic)
        && !value.contains(['.', '$']);
    // `PASSWORD=...` alone on its line, as a shell reads it.
    let name = line.strip_suffix('=').unwrap_or("").trim_start();
    let words = [
        "export ",
        "set ",
        "local ",
        "declare ",
        "readonly ",
        "ENV ",
        "ARG ",
    ];
    let name = words
        .iter()
        .find_map(|word| name.strip_prefix(word))
        .unwrap_or(name);
    let shell = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    plain && (mixed || (shell && !value.starts_with('$')))
}

/// What of the value `at` in prose, after `line`, is a secret.
fn prose(line: &str, text: &str, at: Range<usize>) -> Option<Range<usize>> {
    let value = &text[at];
    let marks = |c: char| "*_`\"'".contains(c) || c.is_whitespace();
    let value = value.trim_start_matches(marks);
    if is_expression(value.trim_end_matches(marks)) {
        return None;
    }
    let value = before_explanation(value).trim_end_matches(marks);
    let start = value.as_ptr().addr() - text.as_ptr().addr();
    if value.is_empty() || is_expression(value) || says_no_secret(value) {
        return None;
    }
    let word = first_word(value);
    let word = word.trim_end_matches([',', '.', ';', ':', ')']);
    let explains = value.split_whitespace().nth(1).is_some()
        && value
            .split(|c: char| !c.is_alphanumeric() && c != '\'')
            .any(|word| EXPLAINING.contains(&word.to_lowercase().as_str()));
    // Two plain words after `token` are about tokens. After `password` they
    // may be the password.
    let about = !names_password(line)
        && value.contains(' ')
        && value.chars().all(|c| c.is_alphabetic() || c == ' ');
    if !explains && !about {
        return Some(range(start, value));
    }
    (line.ends_with('=') || looks_chosen(word)).then(|| range(start, word))
}

/// `value` up to what is said about it: `hunter2 (the old one)`.
fn before_explanation(value: &str) -> &str {
    let ends = [
        ", ", " (", "; ", " - ", " – ", " — ", ". ", " #", " //", " |", "<br",
    ];
    let end = ends.iter().filter_map(|end| value.find(end)).min();
    &value[..end.unwrap_or(value.len())]
}

fn names_password(line: &str) -> bool {
    let name = line.trim_end_matches(|c: char| !c.is_alphanumeric());
    let name = name.rsplit(|c: char| c.is_whitespace()).next();
    let name = name.unwrap_or("").to_lowercase();
    ["passw", "passphrase"]
        .iter()
        .any(|word| name.contains(word))
}

/// Whether a word is one a person would choose as a password and not write in a
/// sentence: with a digit, a sign inside, or a capital inside.
fn looks_chosen(word: &str) -> bool {
    let has = |class: fn(char) -> bool| word.chars().any(class);
    let inner = word.chars().skip(1);
    let odd = |c: char| c.is_ascii_uppercase() || "!@#$%^&*+=?".contains(c);
    word.len() >= 4
        && (has(|c| c.is_ascii_digit())
            || (has(|c| c.is_ascii_lowercase()) && inner.clone().any(odd)))
}

/// Code, or a name for a secret that is elsewhere.
fn is_expression(value: &str) -> bool {
    let value = value.trim_end_matches([';', ',']);
    let placeholder = [
        ("<", ">"),
        ("{", "}"),
        ("${", "}"),
        ("$(", ")"),
        ("%", "%"),
        ("[", "]"),
    ];
    let name = |c: char| c.is_ascii_alphanumeric() || "_.:".contains(c);
    let is_name = |s: &str| !s.is_empty() && s.chars().all(name);
    let variable = value.strip_prefix('$');
    // `next_token(1)`, `os.environ["TOKEN"]`, `Option<String>`
    let called = value
        .find(['(', '[', '<'])
        .filter(|_| value.trim_end_matches('?').ends_with([')', ']', '>']));
    // `config.password`: where it is, not what it is. `Summer.password1` is not.
    let last = value.rsplit(['.', ':']).next().unwrap_or("");
    let place = last.len() < value.len()
        && is_name(value)
        && !value.contains(|c: char| c.is_ascii_digit())
        && secret_patterns::is_secret_key(last);
    let wrapped = |(open, close): &(&str, &str)| value.starts_with(open) && value.ends_with(close);
    placeholder.iter().any(wrapped)
        || variable.is_some_and(is_name)
        || called.is_some_and(|at| is_name(value[..at].trim_start_matches(['&', '*'])))
        || value.starts_with("&'")
        || value.starts_with("http://")
        || value.starts_with("https://")
        || place
}

/// Words that stand where a value would, and masked values.
fn says_no_secret(value: &str) -> bool {
    let masked = |c: char| "*•.x-_?…".contains(c);
    NO_VALUES.contains(&value.to_lowercase().as_str()) || value.chars().all(masked)
}

const NO_VALUES: &[&str] = &[
    "any",
    "bool",
    "boolean",
    "bytes",
    "false",
    "hidden",
    "int",
    "integer",
    "n/a",
    "nil",
    "no",
    "none",
    "null",
    "number",
    "optional",
    "required",
    "same",
    "secret",
    "str",
    "string",
    "tbd",
    "text",
    "todo",
    "true",
    "undefined",
    "unknown",
    "varchar",
    "yes",
];

/// Words of sentences about secrets, which a password of several words does not
/// have.
const EXPLAINING: &[&str] = &[
    "a",
    "after",
    "an",
    "and",
    "are",
    "as",
    "at",
    "be",
    "been",
    "before",
    "between",
    "but",
    "by",
    "can",
    "cannot",
    "characters",
    "chars",
    "default",
    "do",
    "does",
    "don't",
    "each",
    "every",
    "field",
    "for",
    "from",
    "has",
    "have",
    "how",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "least",
    "letters",
    "long",
    "max",
    "maximum",
    "may",
    "min",
    "minimum",
    "must",
    "no",
    "not",
    "of",
    "on",
    "only",
    "optional",
    "or",
    "per",
    "required",
    "same",
    "see",
    "should",
    "so",
    "string",
    "than",
    "that",
    "the",
    "their",
    "then",
    "these",
    "they",
    "this",
    "those",
    "to",
    "unless",
    "until",
    "use",
    "used",
    "uses",
    "via",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "which",
    "who",
    "will",
    "with",
    "without",
    "you",
    "your",
];

#[cfg(test)]
mod tests {
    use super::*;

    const EVERY: [Kind; 5] = [
        Kind::Markdown,
        Kind::Text,
        Kind::Code,
        Kind::Settings,
        Kind::Log,
    ];

    /// What is left of `text`.
    fn left(text: &str, kind: Kind) -> String {
        redact(text, kind).0
    }

    #[test]
    fn keys_go_and_lines_stay() {
        let key = [
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\nMIIE\nabcd\n-----END RSA ",
            "PRIVATE KEY-----",
        ]
        .concat();
        let text = format!("one\n{key}\nlast");
        for kind in EVERY {
            let (clean, count) = redact(&text, kind);
            assert_eq!(count, 1);
            assert!(!clean.contains("MIIE") && clean.ends_with("last"));
            assert_eq!(clean.matches('\n').count(), text.matches('\n').count());
            assert_eq!(redact(&clean, kind), (clean.clone(), 0));
        }
    }

    #[test]
    fn passwords_in_notes_go() {
        for (text, want) in [
            ("WiFi password: hunter2", "WiFi password: [redacted]"),
            ("Bank password: Sommer.2024", "Bank password: [redacted]"),
            (
                "mail password: correct horse battery",
                "mail password: [redacted]",
            ),
            ("password=abc.def123", "password=[redacted]"),
            ("passwd: qwerty", "passwd: [redacted]"),
            ("secret: my$ecret99", "secret: [redacted]"),
            ("- **Password:** hunter2", "- **Password:** [redacted]"),
            ("**Password**: `hunter2`", "**Password**: `[redacted]`"),
            (
                "Password: hunter2 (the old one was better)",
                "Password: [redacted] (the old one was better)",
            ),
            (
                "Password: qwerty, the same as for mail",
                "Password: [redacted], the same as for mail",
            ),
            (
                "Password: tr0ub4dor is what you type",
                "Password: [redacted] is what you type",
            ),
            (
                "password=qwerty and then restart it",
                "password=[redacted] and then restart it",
            ),
            (
                "run it --password hunter and wait for the end",
                "run it --password [redacted] and wait for the end",
            ),
            (
                "password: \"hunter\" for all",
                "password: \"[redacted]\" for all",
            ),
            ("api token: abcdefgh", "api token: [redacted]"),
        ] {
            for kind in [Kind::Markdown, Kind::Text] {
                assert_eq!(left(text, kind), want);
            }
            assert_eq!(left(&format!("# {text}"), Kind::Code), format!("# {want}"));
        }
    }

    #[test]
    fn sentences_and_places_about_secrets_stay() {
        for text in [
            "let token = next_token();",
            "Password: must have at least 12 characters",
            "Password: 12 characters at least",
            "Password: required, and never shown",
            "secret = os.environ[\"SECRET\"]",
            "token: &'a str,",
            "`token`: string, the key of the user",
            "Token: the unit a model reads.",
            "Token: short lived",
            "password: $DB_PASSWORD",
            "password: ${DB_PASSWORD}",
            "password: <your password>",
            "password = config.password",
            "password: ********",
            "password: https://wiki.example/how-to-reset",
            "The token: \"abc and then the rest\nof the note, with \"quotes\" later.",
        ] {
            for kind in [Kind::Markdown, Kind::Text] {
                assert_eq!(left(text, kind), text);
            }
        }
    }

    #[test]
    fn code_loses_literals_and_keeps_expressions() {
        for text in [
            "let password = \"hunter\";",
            "password = \"\"\"hunter\nhorse\"\"\"",
            "export API_TOKEN=a1b2c3d4e5",
            "DB_PASSWORD=qwerty",
            "mysql --password hunter -h db",
            "x = 1  # password: hunter2",
        ] {
            assert_eq!(redact(text, Kind::Code).1, 1, "{text}");
        }
        for text in [
            "let token = next_token();",
            "pub token: String,",
            "    password: password.clone(),",
            "connect(password=settings.password)",
            "PASSWORD=$(cat file)",
            "PASSWORD=$OTHER",
            "mysql --password $PASSWORD",
            "/// token: the token of the session",
        ] {
            assert_eq!(left(text, Kind::Code), text);
        }
    }

    #[test]
    fn settings_and_logs_lose_every_value() {
        for kind in [Kind::Settings, Kind::Log] {
            for text in [
                "password: hunter two",
                "db_password=hunter",
                "secret: a word in the config",
            ] {
                assert_eq!(redact(text, kind).1, 1, "{text}");
            }
        }
    }

    #[test]
    fn a_quote_that_is_never_closed_ends_with_its_line() {
        let text = "The password: \"hunter2\n\n## Next\n\nMore of the note.";
        let want = "The password: \"[redacted]\n\n## Next\n\nMore of the note.";
        for kind in EVERY {
            assert_eq!(left(text, kind), want, "{kind:?}");
        }
        // The next quote is in another paragraph, so it does not close it.
        let text = "The password: \"hunter2\n\n## Next\n\nThe \"note\" goes on.";
        assert!(
            left(text, Kind::Markdown)
                .ends_with("\"\n\n## Next\n\nThe \"note\" goes on.".trim_start_matches('"'))
        );
    }

    #[test]
    fn a_secret_that_goes_on_outside_the_part_is_removed_from_it() {
        let text = "{\"password\":\"hunter two\"} and more";
        let cut = text.find("ter two").unwrap();
        for (at, first) in [(text.find("hunter").unwrap(), ""), (cut, "[redacted]")] {
            let (left, a) = redact_part(text, 0..at, Kind::Log);
            let (right, b) = redact_part(text, at..text.len(), Kind::Log);
            assert_eq!(left, format!("{{\"password\":\"{first}"));
            assert_eq!(right, "[redacted]\"} and more");
            assert_eq!(a + b, 1, "counted once");
        }
    }
}

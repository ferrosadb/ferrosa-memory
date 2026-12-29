//! Removing secrets from a file's text before it is stored or sent.
//!
//! Token shapes (cloud keys, private keys, passwords in URLs, ...) go
//! everywhere ([`crate::secret_patterns`]). What is written with a
//! secret-sounding name (`password: ...`) goes by what kind of file it is in:
//!
//! - settings and logs: always, except what follows the bare word `token` in a
//!   log. That is mostly a message of a parser, so it is treated as prose.
//! - prose, and comments in code: unless it plainly is no secret. It is kept
//!   when it reads like a sentence (`Password: must have 12 characters`), names
//!   where the secret is (`$PASSWORD`, `config.password`) or is an expression.
//!   When in doubt it goes: a lost line is a smaller loss than a stored
//!   password.
//! - code: when it is written like a value. `let token = next_token();` stays.
//!
//! Correctness: the number of lines stays, so passages keep their line
//! numbers. It is a guard, not a guarantee. `docs/folder-monitor.md` lists the
//! forms it knows and those it misses, and a test here holds every example of
//! that list.

use std::ops::Range;

use super::select::Kind;
use crate::secret_patterns::{self, Assigned, Form, Quote};

/// How much of a value is read to tell what it is, and how much of the line
/// before it. With a bound the time does not grow with the square of a line.
const LOOK_BYTES: usize = 512;
/// A small number (`token: 5`) counts tokens and is none.
const COUNT_DIGITS: usize = 6;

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
    for found in secret_patterns::find_judged(text, |found| judge(text, kind, found)) {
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

/// What of the value `found` with a secret-sounding name is a secret.
fn judge(text: &str, kind: Kind, found: &Assigned) -> Option<Range<usize>> {
    let at = found.value.clone();
    let value = &text[at.clone()];
    if is_count(&text[found.name.clone()], value) {
        return None;
    }
    let line = line_before(text, found.name.start);
    let is_code = kind == Kind::Code && !is_comment(line);
    match found.form {
        Form::Block => Some(at),
        Form::Parameter => (!value.starts_with('$')).then_some(at),
        Form::Below => (kind == Kind::Settings).then_some(at),
        Form::Element => {
            let stands_for_one = is_expression(value) || says_no_secret(value);
            (is_config(kind) || !stands_for_one).then_some(at)
        }
        Form::Flag if found.quote == Quote::None => {
            let word = first_word(value);
            let named = word.starts_with(['$', '<', '-', '(', '{', '`']);
            (!named).then(|| range(at.start, word))
        }
        Form::Spaced => spaced(kind, is_code, line, text, found),
        Form::Described if is_code => None,
        Form::Assigned | Form::Described | Form::Flag if found.quote == Quote::None => {
            unquoted(text, kind, is_code, line, found)
        }
        Form::Assigned | Form::Described | Form::Flag => quoted(text, kind, is_code, line, found),
    }
}

/// Settings and logs, where a value is a value and not a sentence.
fn is_config(kind: Kind) -> bool {
    matches!(kind, Kind::Settings | Kind::Log)
}

/// What of a value that begins with a quote is a secret.
fn quoted(
    text: &str,
    kind: Kind,
    is_code: bool,
    line: &str,
    found: &Assigned,
) -> Option<Range<usize>> {
    let at = found.value.clone();
    let value = &text[at.clone()];
    if found.quote == Quote::Closed && closes(text, kind, is_code, &at) {
        let any = if is_in_message(text, kind, found) {
            looks_chosen(value) || (value.contains(char::is_alphanumeric) && !names_text(line))
        } else {
            is_config(kind) || value.chars().count() >= 4
        };
        return any.then_some(at);
    }
    // The quote is not closed where it should be, so it is no quote.
    let end = at.start + value.find('\n').unwrap_or(value.len());
    if is_config(kind) {
        (end > at.start).then_some(at.start..end)
    } else {
        prose(text, found, at.start..end)
    }
}

/// What of a value without quotes is a secret.
fn unquoted(
    text: &str,
    kind: Kind,
    is_code: bool,
    line: &str,
    found: &Assigned,
) -> Option<Range<usize>> {
    let at = found.value.clone();
    if is_code {
        return literal(text, line, found);
    }
    if found.form == Form::Described {
        return described(text, found);
    }
    if is_in_message(text, kind, found) {
        let word = first_word(&text[at.clone()]);
        return if names_text(line) {
            looks_chosen(word).then(|| range(at.start, word))
        } else {
            prose(text, found, at)
        };
    }
    if is_config(kind) {
        Some(at)
    } else {
        prose(text, found, at)
    }
}

/// Whether this is `token: ...` in a log, which is mostly a message of a parser.
fn is_in_message(text: &str, kind: Kind, found: &Assigned) -> bool {
    let is_token = text[found.name.clone()].to_lowercase().ends_with("token");
    kind == Kind::Log && is_token && !found.quoted_name && between(text, found).contains(':')
}

/// The text between a name and its value.
fn between<'a>(text: &'a str, found: &Assigned) -> &'a str {
    &text[found.name.end..found.value.start]
}

/// `text` up to `at`, from the start of the line or [`LOOK_BYTES`] before.
fn line_before(text: &str, at: usize) -> &str {
    let window = &text[text.floor_char_boundary(at.saturating_sub(LOOK_BYTES))..at];
    &window[window.rfind('\n').map_or(0, |at| at + 1)..]
}

/// Whether the quote after the value `at` is the one that ends it. When it is
/// on another line it may as well begin the next text in quotes.
fn closes(text: &str, kind: Kind, is_code: bool, at: &Range<usize>) -> bool {
    let value = &text[at.clone()];
    if !value.contains('\n') {
        return true;
    }
    let quote = text[at.end..].chars().next().unwrap_or('"');
    if text[..at.start].ends_with([quote; 3].iter().collect::<String>().as_str()) {
        return true;
    }
    let behind = &text[at.end + 1..];
    let behind = behind.split('\n').next().unwrap_or("").trim_start();
    match kind {
        Kind::Log => false,
        Kind::Settings => {
            behind.is_empty() || behind.starts_with([',', ';', '}', ']', ')', '#', '/', '>'])
        }
        _ => is_code && !has_blank_line(value),
    }
}

/// `max_token: 4096`
fn is_count(name: &str, value: &str) -> bool {
    let number = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_digit() || ".,".contains(c));
    let name = name.to_lowercase();
    let others = ["passw", "passphrase", "secret", "key", "credential"];
    number && value.len() < COUNT_DIGITS && !others.iter().any(|other| name.contains(other))
}

/// Whether what follows is a token of a text and not one that opens something:
/// `line` ends as in `unexpected token: }`.
fn names_text(line: &str) -> bool {
    let word = line.split_whitespace().next_back().unwrap_or("");
    let word = word.trim_start_matches(|c: char| !c.is_alphabetic());
    [
        "unexpected",
        "invalid",
        "illegal",
        "unknown",
        "unrecognized",
        "expected",
        "bad",
        "next",
    ]
    .contains(&word.to_lowercase().as_str())
}

/// A value with only a space before it: what is known to be written so.
fn spaced(
    kind: Kind,
    is_code: bool,
    line: &str,
    text: &str,
    found: &Assigned,
) -> Option<Range<usize>> {
    let at = found.value.clone();
    let value = &text[at.clone()];
    let command = line.trim();
    let quoted = found.quote == Quote::Closed;
    let one_word = !quoted && !value.contains(char::is_whitespace);
    let is_value = match kind {
        // `password hunter2`, alone on its line
        Kind::Settings => command.is_empty() && (one_word || quoted),
        Kind::Code => {
            let name = &text[found.name.clone()];
            let sql = is_code
                && name.eq_ignore_ascii_case("password")
                && text[..at.start].ends_with('\'');
            (quoted && (sql || command == "#define"))
                || (one_word && command == "ENV" && !value.starts_with('$'))
        }
        _ => false,
    };
    is_value.then_some(at)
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

fn is_comment(line: &str) -> bool {
    let marks = ["//", "#", "--", "/*", "*", ";", "%", "<!--"];
    let begins = |mark: &&str| line.trim_start().starts_with(*mark);
    marks.iter().any(begins) || line.contains(" //") || line.contains(" # ")
}

/// What of the value `found`, without quotes in code, is written like a secret.
fn literal(text: &str, line: &str, found: &Assigned) -> Option<Range<usize>> {
    let at = found.value.clone();
    let value = &text[at.clone()];
    if let Some((inner, _)) = value
        .strip_prefix('`')
        .and_then(|value| value.split_once('`'))
    {
        // Text in JavaScript and Go, a command in a shell.
        let plain = !inner.contains(|c: char| c.is_whitespace() || c == '$');
        return (plain && inner.len() >= 4).then(|| range(at.start + 1, inner));
    }
    let is_plain =
        |value: &str| !value.contains(|c: char| c.is_whitespace() || "()[]{}<>\"'`".contains(c));
    // `PASSWORD=...`, as a shell reads it: up to the next space when the name
    // is all capitals, or alone on its line.
    let name = &text[found.name.clone()];
    if between(text, found) == "=" && !value.starts_with('$') {
        let variable = |c: char| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_';
        let word = first_word(value).trim_end_matches(';');
        if name.chars().all(variable) && !word.is_empty() && is_plain(word) {
            return Some(range(at.start, word));
        }
        let command = line.trim();
        let declares = [
            "", "export", "set", "local", "declare", "readonly", "ENV", "ARG",
        ];
        let is_name = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if declares.contains(&command) && is_name && is_plain(value) {
            return Some(at);
        }
    }
    let has = |class: fn(&char) -> bool| value.chars().any(|c| class(&c));
    let mixed = value.len() >= 8
        && is_plain(value)
        && has(char::is_ascii_digit)
        && has(char::is_ascii_alphabetic)
        && !value.contains(['.', '$']);
    mixed.then_some(at)
}

/// What of the value `at` in prose is a secret.
fn prose(text: &str, found: &Assigned, at: Range<usize>) -> Option<Range<usize>> {
    let marks = |c: char| "*_`\"'".contains(c) || c.is_whitespace();
    let whole = &text[at.clone()];
    let looked_at = whole[..whole.floor_char_boundary(LOOK_BYTES)].trim_start_matches(marks);
    if is_expression(looked_at.trim_end_matches(marks)) {
        return None;
    }
    let start = looked_at.as_ptr().addr() - text.as_ptr().addr();
    let is_password = names_password(&text[found.name.clone()]);
    let value = before_explanation(looked_at, is_password);
    // Nothing is said about it in what was looked at, so it goes on.
    let goes_on = value.len() == looked_at.len() && whole.len() > LOOK_BYTES;
    let value = value.trim_end_matches(marks);
    if !value.contains(char::is_alphanumeric) || is_expression(value) || says_no_secret(value) {
        return None;
    }
    let all = if goes_on {
        start..at.end
    } else {
        range(start, value)
    };
    if value.split_whitespace().nth(1).is_none() {
        return Some(all);
    }
    let word = first_word(value).trim_end_matches([',', '.', ';', ':', ')']);
    let certain = || {
        let assigned = text[..at.start].ends_with('=');
        let is_value = assigned && word.contains(char::is_alphanumeric);
        (is_value || looks_chosen(word)).then(|| range(start, word))
    };
    if is_password {
        return match before_sentence(value) {
            Some(before) if before.len() == value.len() => Some(all),
            Some(before) => Some(range(start, before)),
            None => certain(),
        };
    }
    // Two plain words after `token` are about tokens. After `password` they
    // may be the password.
    let about = value.chars().all(|c| c.is_alphabetic() || c == ' ');
    if words(value).any(is_explaining) || about {
        return certain();
    }
    Some(all)
}

/// What of a value is a secret when there are words between it and its name.
fn described(text: &str, found: &Assigned) -> Option<Range<usize>> {
    let secret = prose(text, found, found.value.clone())?;
    let value = &text[secret.clone()];
    if looks_chosen(first_word(value)) {
        return Some(secret);
    }
    // `Password for the router`, `Password (old)`, `The password is`. Other
    // words make another thing of it (`Password reset`), and what is said of
    // a token or a key in so many words is mostly no value.
    let words = between(text, found).trim_start_matches(['*', '_', '`', ' ', '\t']);
    let links = [
        "for", "of", "to", "on", "at", "in", "from", "is", "was", "are",
    ];
    let linked = links.contains(&first_word(words))
        || words.starts_with(|c: char| "([#".contains(c) || c.is_ascii_digit());
    (linked && names_password(&text[found.name.clone()])).then_some(secret)
}

fn words(value: &str) -> impl Iterator<Item = &str> {
    let ends = |c: char| !c.is_alphanumeric() && c != '\'';
    value.split(ends).filter(|word| !word.is_empty())
}

fn is_explaining(word: &str) -> bool {
    EXPLAINING.contains(&word.to_lowercase().as_str())
}

/// The words of a value after `password` that come before a sentence about
/// it: `hunter` of `hunter for guests`. `None` when all of it is a sentence.
fn before_sentence(value: &str) -> Option<&str> {
    let first = words(value).next()?.to_lowercase();
    let names_one = |word: &str| secret_patterns::is_secret_key(word.trim_end_matches('s'));
    let is_chosen = value.split_whitespace().any(looks_chosen);
    if INSTRUCTIONS.contains(&first.as_str()) || (!is_chosen && words(value).any(names_one)) {
        return None;
    }
    let end = words(value).find(|word| is_explaining(word));
    let end = end.map_or(value.len(), |word| {
        word.as_ptr().addr() - value.as_ptr().addr()
    });
    let before = value[..end].trim_end();
    (before.len() >= 4 && !before.starts_with(|c: char| c.is_ascii_digit()) || looks_chosen(before))
        .then_some(before)
}

/// `value` up to what is said about it: `hunter2 (the old one)`. After a comma
/// a password may go on: `horse, battery, staple`.
fn before_explanation(value: &str, is_password: bool) -> &str {
    let ends = [
        " (", "; ", " - ", " – ", " — ", ". ", " #", " //", " |", "<br", " }", "` ", "`,", "`.",
        "`)",
    ];
    let end = ends.iter().filter_map(|end| value.find(end)).min();
    let value = &value[..end.unwrap_or(value.len())];
    let Some((before, after)) = value.split_once(", ") else {
        return value;
    };
    let names_more = after.contains([':', '=']) && !after.split_whitespace().any(looks_chosen);
    if is_password && !names_more && !words(after).any(is_explaining) && !says_no_secret(before) {
        value
    } else {
        before
    }
}

fn names_password(name: &str) -> bool {
    let name = name.to_lowercase();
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
    // `$PASSWORD`, `$password`, and not `$ummer2024`
    let variable = value
        .strip_prefix('$')
        .filter(|name| !looks_chosen(name) || secret_patterns::is_secret_key(name));
    // `next_token(1)`, `os.environ["TOKEN"]`, `Option<String>`, `Token![;]`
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
        || called.is_some_and(|at| {
            let name = value[..at].trim_start_matches(['&', '*']);
            is_name(name.strip_suffix('!').unwrap_or(name))
        })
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

/// Words that begin a sentence on what to do with a password, or on what became
/// of it. Only looked for when more words follow.
const INSTRUCTIONS: &[&str] = &[
    "ask",
    "change",
    "changed",
    "check",
    "choose",
    "contact",
    "create",
    "empty",
    "encrypted",
    "enter",
    "expired",
    "expires",
    "forgotten",
    "generate",
    "get",
    "hashed",
    "incorrect",
    "invalid",
    "keep",
    "kept",
    "leave",
    "lost",
    "missing",
    "never",
    "pick",
    "plain",
    "please",
    "raw",
    "read",
    "remember",
    "request",
    "required",
    "reset",
    "rotate",
    "saved",
    "send",
    "sent",
    "set",
    "shared",
    "stored",
    "try",
    "type",
    "unchanged",
    "update",
    "updated",
    "wrong",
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

    const GUIDE: &str = include_str!("../../../../docs/folder-monitor.md");

    /// The examples in the documentation: what it says is replaced is, in every
    /// kind of file it names, and what it says is stored is stored.
    #[test]
    fn the_documentation_says_what_is_replaced() {
        use Kind::{Code, Log, Markdown, Settings, Text};
        let notes = &[Markdown, Text][..];
        let config = &[Settings, Log][..];
        for (kinds, example) in [
            (&EVERY[..], "postgres://user:hunter2@host"),
            (notes, "WiFi password: hunter2"),
            (notes, "**Password:** hunter2"),
            (notes, "Password for the router: hunter2"),
            (notes, "The password is: hunter2"),
            (notes, "API key = hunter2"),
            (notes, "--password hunter2"),
            (config, "db_password: hunter2"),
            (config, "\"password\": \"hunter2\""),
            (config, "\"passwords\": [\"hunter2\"]"),
            (config, "<password>hunter2</password>"),
            (&[Code], "password = \"hunter2\""),
            (&[Code], "password := \"hunter2\""),
            (&[Code], "const password: string = \"hunter2\""),
            (&[Code], "'password' => 'hunter2'"),
            (&[Code], "PASSWORD=hunter2"),
        ] {
            assert!(GUIDE.contains(&format!("`{example}`")), "{example}");
            for kind in kinds {
                let (text, count) = redact(example, *kind);
                assert_eq!(count, 1, "{kind:?} {example}");
                assert_eq!(text, example.replace("hunter2", "[redacted]"));
            }
        }
        for (kinds, example) in [
            (&EVERY[..], "pw: hunter2"),
            (&EVERY[..], "pin: 4711"),
            (&EVERY[..], "Passwort: hunter2"),
            (&EVERY[..], "the password is hunter2"),
            (notes, "Password: the quick brown fox"),
            (&[Code], "login(\"bob\", \"hunter2\")"),
            (&[Settings], "passwords: {mail: hunter2}"),
        ] {
            assert!(GUIDE.contains(&format!("`{example}`")), "{example}");
            for kind in kinds {
                assert_eq!(left(example, *kind), example, "{kind:?}");
            }
        }
    }

    #[test]
    fn a_password_goes_with_words_around_it() {
        for (text, want) in [
            ("Password (old): sunflower", "Password (old): [redacted]"),
            (
                "Password of Anna: sunflower",
                "Password of Anna: [redacted]",
            ),
            (
                "**Password for the router:** hunter2",
                "**Password for the router:** [redacted]",
            ),
            ("secret key: hunter2", "secret key: [redacted]"),
            (
                "WiFi password: sunflower for guests",
                "WiFi password: [redacted] for guests",
            ),
            ("password: horse, battery, staple", "password: [redacted]"),
            (
                "https://example.org/a?token=abc123&page=2 is it",
                "https://example.org/a?token=[redacted]&page=2 is it",
            ),
        ] {
            for kind in [Kind::Markdown, Kind::Text] {
                assert_eq!(left(text, kind), want);
            }
        }
        for text in [
            "Password reset: see the wiki",
            "The password policy: at least 12 characters",
            "Token bucket: a way to limit requests",
            "Password: ask the desk for it",
            "Password: stored in the safe",
        ] {
            assert_eq!(left(text, Kind::Markdown), text);
        }
    }

    #[test]
    fn code_loses_text_in_the_forms_of_its_languages() {
        for text in [
            "const PASSWORD: &str = \"hunter2\";",
            "static TOKEN: &'static str = \"hunter2\";",
            "password: str = \"hunter2\"",
            "password: Optional[str] = 'hunter2'",
            "var password string = \"hunter2\"",
            "const char *password = \"hunter2\";",
            "char password[] = \"hunter2\";",
            "private final String password = \"hunter2\";",
            "config[\"password\"] = \"hunter2\"",
            "$config['db_password'] = 'hunter2';",
            "define('DB_PASSWORD', 'hunter2');",
            "#define PASSWORD \"hunter2\"",
            "ENV DB_PASSWORD hunter2",
            "CREATE USER bob WITH PASSWORD 'hunter2';",
            "const user = {password: `hunter2`};",
            r#"    "password = \"hunter2\"\n","#,
        ] {
            assert_eq!(
                left(text, Kind::Code),
                text.replace("hunter2", "[redacted]")
            );
        }
        for text in [
            "semi_token: Token![;],",
            "Kind::Token => \"token\",",
            "fn token(password: &str) -> String {",
            "secret = os.environ[\"SECRET\"]",
        ] {
            assert_eq!(left(text, Kind::Code), text);
        }
    }

    #[test]
    fn settings_and_logs_lose_values_in_other_forms() {
        for text in [
            "- name: PASSWORD\n  value: hunter2\n",
            "passwords:\n  - hunter2\nuser: bob\n",
            "{\"name\": \"API_TOKEN\", \"value\": \"hunter2\"}",
            "<key>password</key><string>hunter2</string>",
            "<add key=\"password\" value=\"hunter2\"/>",
            "password hunter2",
            // A cell of a notebook.
            r#"{"source": ["password = \"hunter2\"\n", "print(1)"]}"#,
        ] {
            let want = text.replace("hunter2", "[redacted]");
            assert_eq!(left(text, Kind::Settings), want);
        }
        // JSON in a string of JSON, and a text in one.
        for text in [
            r#"{"msg":"{\"password\":\"hunter2\",\"user\":\"bob\"}","x":1}"#,
            r#"{"msg":"login password=hunter2","x":"stays"}"#,
        ] {
            let want = text.replace("hunter2", "[redacted]");
            assert_eq!(left(text, Kind::Log), want);
        }
    }

    #[test]
    fn a_log_keeps_what_is_said_about_tokens() {
        for text in [
            "ERROR invalid token: expected ; at line 5",
            "unexpected token: } in file a.js line 4",
            "Unexpected token: 'else' at 3",
            "{\"token_count\":5}",
        ] {
            assert_eq!(left(text, Kind::Log), text);
        }
        for (text, want) in [
            ("token: a1b2c3d4", "token: [redacted]"),
            (
                "invalid token: a1b2c3d4 from 10.0.0.1",
                "invalid token: [redacted] from 10.0.0.1",
            ),
            ("access_token=abcdef", "access_token=[redacted]"),
            ("password: 12345", "password: [redacted]"),
        ] {
            assert_eq!(left(text, Kind::Log), want);
        }
    }

    #[test]
    fn a_quote_that_is_not_closed_leaves_the_next_lines() {
        let text = "password: \"abc\nline two stays\nname = \"other\"\n";
        let want = "password: \"[redacted]\nline two stays\nname = \"other\"\n";
        for kind in [Kind::Settings, Kind::Log] {
            assert_eq!(left(text, kind), want, "{kind:?}");
        }
        // One that is closed on another line, where nothing else follows.
        let text = "password: \"abc\n  def\"\nname: other\n";
        let want = "password: \"[redacted]\n\"\nname: other\n";
        assert_eq!(left(text, Kind::Settings), want);
    }

    /// Only the start of a long value is read to tell what it is.
    #[test]
    fn a_long_value_is_judged_by_its_start() {
        let words = "crane ".repeat(LOOK_BYTES);
        assert!(line_before(&words, words.len()).len() <= LOOK_BYTES + 4);
        let text = format!("password: {}and that is all", "crane ".repeat(100));
        assert_eq!(left(&text, Kind::Text), "password: [redacted]");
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

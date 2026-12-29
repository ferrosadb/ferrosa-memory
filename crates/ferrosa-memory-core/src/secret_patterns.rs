//! Module: where the secrets are in a text, from the one shared list of
//! secret shapes (`secret_patterns/secret-patterns.json`, vendored
//! byte-identical from ferrosadb/forge `crates/secret-patterns/`).
//!
//! Two kinds of finding:
//! - token shapes: the catalogue's `token_patterns` with `uses: redact`
//!   (cloud keys, GitHub/Anthropic/OpenAI/Slack/... tokens, private key
//!   blocks, JWTs, passwords in URLs, Authorization values, long mixed-case
//!   keys that are not made of words, as a path or a long name is);
//! - assigned values: the value after a key the catalogue's `secret_keys`
//!   name (`password`, `passphrase`, `secret`, `token`, `api_key`, ...), in
//!   `key=value`, `key: value`, JSON `"key": "value"`, YAML (including `|`
//!   and `>` block scalars), `export KEY=...` and `--key value` /
//!   `--key=value` forms, also with the key in Markdown emphasis. A quoted
//!   value is taken whole up to its closing quote, across lines. One that is
//!   never closed ends with its line, as an unquoted one does: the rest of the
//!   text is not a secret because of a missing quote. Whole values, not their
//!   first word.
//!
//! A caller that knows what kind of text it has can narrow or drop assigned
//! values ([`find_judged`]); token shapes are always found.
//!
//! Correctness: findings never overlap (overlaps are merged), never cover a
//! placeholder already redacted (`[redacted...`), so a redactor built on
//! [`find`] is idempotent. It is a pattern guard: a secret with no known
//! shape and no secret-named key is not found. Never logs what it found.

use std::ops::Range;
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde::Deserialize;

/// The vendored catalogue, byte-identical to forge's.
pub const CATALOGUE_JSON: &str = include_str!("secret_patterns/secret-patterns.json");

/// The id findings of assigned values carry.
pub const ASSIGNED_VALUE: &str = "ASSIGNED_VALUE";
/// The id of long mixed-case keys, the one shape that ordinary names can have.
const GENERIC_KEY: &str = "GENERIC_KEY";
const GENERIC_KEY_BYTES: usize = 32;
/// The id of a private key block (redactors may say so in their placeholder).
pub const PRIVATE_KEY_BLOCK: &str = "PRIVATE_KEY_BLOCK";

#[derive(Debug, Deserialize)]
struct Catalogue {
    version: u32,
    token_patterns: Vec<TokenPattern>,
    secret_keys: Vec<SecretKey>,
}

/// One token shape from the catalogue.
#[derive(Debug, Deserialize)]
pub struct TokenPattern {
    pub id: String,
    pub label: String,
    pub severity: String,
    pub uses: Vec<String>,
    pub regex: String,
    /// Character classes the secret must contain: `upper`, `lower`, `digit`.
    #[serde(default)]
    pub require: Vec<String>,
}

/// A key whose assigned value is a secret.
#[derive(Debug, Deserialize)]
pub struct SecretKey {
    /// One word, or words separated by a space for consecutive segments.
    pub word: String,
    #[serde(rename = "match")]
    pub how: KeyMatch,
}

/// How a key word is matched against a key name.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum KeyMatch {
    /// Anywhere in the lower-cased name (`DBPASSWORD`).
    Substring,
    /// Whole segments, split at `_ - .` and camelCase (`accessToken`, not
    /// `tokens`).
    Segment,
}

struct Compiled {
    id: &'static str,
    regex: Regex,
    require: &'static [String],
}

struct Engine {
    catalogue: &'static Catalogue,
    tokens: Vec<Compiled>,
    assignment: Regex,
}

/// A secret's byte range in the text, and what found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub start: usize,
    pub end: usize,
    pub id: &'static str,
}

static ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    // The catalogue is compiled in; `catalogue_loads` proves it parses and
    // every regex compiles, so this cannot fail in a tested build.
    Engine::load(CATALOGUE_JSON).expect("the vendored secret-pattern catalogue is valid")
});

/// A key, its separator: `--key `, `"key": `, `key=`, `export KEY=`.
/// A key's parts are joined by single `-` (`db-password`), never a run of
/// them, so `KEY-----` of a key block is not read as a key.
const ASSIGNMENT: &str = r#"(?P<flag>--?)?(?:"(?P<k1>[A-Za-z_][\w.]*(?:-[\w.]+)*)"|'(?P<k2>[A-Za-z_][\w.]*(?:-[\w.]+)*)'|(?P<k3>[A-Za-z_][\w.]*(?:-[\w.]+)*))(?P<sep>[*`]{0,3}[ \t]*[:=][ \t]*|[ \t]+)"#;

impl Engine {
    fn load(json: &'static str) -> Result<Self, String> {
        let catalogue: &'static Catalogue = Box::leak(Box::new(
            serde_json::from_str::<Catalogue>(json).map_err(|e| format!("catalogue: {e}"))?,
        ));
        if catalogue.version != 1 {
            return Err(format!("catalogue version {} is not 1", catalogue.version));
        }
        let mut tokens = Vec::new();
        for p in catalogue
            .token_patterns
            .iter()
            .filter(|p| p.uses.iter().any(|u| u == "redact"))
        {
            let regex = Regex::new(&p.regex).map_err(|e| format!("{}: {e}", p.id))?;
            if let Some(bad) = p
                .require
                .iter()
                .find(|c| !matches!(c.as_str(), "upper" | "lower" | "digit"))
            {
                return Err(format!("{}: unknown character class {bad}", p.id));
            }
            tokens.push(Compiled {
                id: p.id.as_str(),
                regex,
                require: &p.require,
            });
        }
        let assignment = Regex::new(ASSIGNMENT).map_err(|e| e.to_string())?;
        Ok(Self {
            catalogue,
            tokens,
            assignment,
        })
    }
}

/// Every token shape in the catalogue (all uses).
pub fn token_patterns() -> impl Iterator<Item = &'static TokenPattern> {
    ENGINE.catalogue.token_patterns.iter()
}

/// The catalogue's secret keys.
pub fn secret_keys() -> impl Iterator<Item = &'static SecretKey> {
    ENGINE.catalogue.secret_keys.iter()
}

/// Every secret in `text`: sorted, non-overlapping, none a placeholder.
#[must_use]
pub fn find(text: &str) -> Vec<Found> {
    find_judged(text, Some)
}

/// Like [`find`], where `judge` says what of each assigned value, given by its
/// range, is a secret. The search goes on after what it returns, so a secret
/// inside a value it drops is still found.
#[must_use]
pub fn find_judged(text: &str, judge: impl Fn(Range<usize>) -> Option<Range<usize>>) -> Vec<Found> {
    let mut found = token_spans(text);
    found.extend(assigned_spans(text, judge));
    found.retain(|f| f.end > f.start && !text[f.start..f.end].starts_with("[redacted"));
    merge(found)
}

fn token_spans(text: &str) -> Vec<Found> {
    let mut out = Vec::new();
    for rule in &ENGINE.tokens {
        for caps in rule.regex.captures_iter(text) {
            let Some(m) = caps.name("s").or_else(|| caps.get(0)) else {
                continue;
            };
            if !has_classes(m.as_str(), rule.require) {
                continue;
            }
            let mut ranges = Vec::new();
            match rule.id {
                GENERIC_KEY => ranges = keys_in(m.range(), m.as_str(), rule.require),
                PRIVATE_KEY_BLOCK => ranges.push(m.start()..m.start() + key_block(m.as_str())),
                _ => ranges.push(m.range()),
            }
            out.extend(ranges.into_iter().map(|range| Found {
                start: range.start,
                end: range.end,
                id: rule.id,
            }));
        }
    }
    out
}

/// What of `run`, which is at `at` and has the shape of a long key, is one: all
/// of it, or, where it is a path of ordinary names, the names that are not.
fn keys_in(at: Range<usize>, run: &str, require: &[String]) -> Vec<Range<usize>> {
    let mut keys = Vec::new();
    if !made_of_words(run) {
        keys.push(at);
        return keys;
    }
    let mut start = at.start;
    for name in run.split('/') {
        let is_key = name.len() >= GENERIC_KEY_BYTES && has_classes(name, require);
        if is_key && !made_of_words(name) {
            keys.push(start..start + name.len());
        }
        start += name.len() + 1;
    }
    keys
}

/// Whether `run` reads as names (`projects2026/HarborCranePlans`) and not as
/// random characters: most letters are in words of four or more, and its pieces
/// are three characters long on average. Of random keys of 32 characters about
/// one in 3000 passes for names, and fewer of longer ones.
fn made_of_words(run: &str) -> bool {
    let (mut pieces, mut characters) = (0, 0);
    let (mut letters, mut in_words) = (0, 0);
    let mut rest = run;
    while let Some(first) = rest.chars().next() {
        let length_of = |class: fn(&u8) -> bool| rest.bytes().take_while(class).count();
        let length = if first.is_ascii_digit() {
            length_of(u8::is_ascii_digit)
        } else {
            let upper = length_of(u8::is_ascii_uppercase);
            let lower = rest[upper..]
                .bytes()
                .take_while(u8::is_ascii_lowercase)
                .count();
            match (upper, lower) {
                // The last capital of `HTTPServer` begins the next word.
                (2.., 1..) => upper - 1,
                _ => upper + lower,
            }
        };
        let piece = &rest[..length];
        rest = &rest[length.max(first.len_utf8())..];
        if length == 0 {
            continue;
        }
        pieces += 1;
        characters += length;
        if !first.is_ascii_digit() {
            letters += length;
            if length >= 4 && piece.ends_with(|c: char| c.is_ascii_lowercase()) {
                in_words += length;
            }
        }
    }
    characters >= 3 * pieces && in_words * 100 >= letters * 65
}

/// How much of `text`, which begins with the first line of a private key, is
/// the key. Without its last line it ends where the lines stop looking like
/// one: a text that only mentions the first line is not a key to its end.
fn key_block(text: &str) -> usize {
    if text.contains("-----END ") {
        return text.len();
    }
    let looks_like_a_key = |line: &str| {
        let line = line.trim();
        let base64 = |c: char| c.is_ascii_alphanumeric() || "+/=".contains(c);
        let header = line.split_once(": ").map(|(name, _)| name);
        line.is_empty()
            || (line.len() >= 16 && line.chars().all(base64))
            || header.is_some_and(|name| !name.contains(' '))
    };
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().unwrap_or(text);
    let body: usize = lines
        .take_while(|line| looks_like_a_key(line))
        .map(str::len)
        .sum();
    text[..first.len() + body].trim_end().len()
}

fn has_classes(s: &str, require: &[String]) -> bool {
    require.iter().all(|class| match class.as_str() {
        "upper" => s.chars().any(|c| c.is_ascii_uppercase()),
        "lower" => s.chars().any(|c| c.is_ascii_lowercase()),
        "digit" => s.chars().any(|c| c.is_ascii_digit()),
        // Unreachable: `Engine::load` refuses any other class.
        _ => false,
    })
}

/// Union overlapping or touching findings; a private key block keeps its id.
fn merge(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by_key(|f| (f.start, std::cmp::Reverse(f.end)));
    let mut out: Vec<Found> = Vec::with_capacity(found.len());
    for f in found {
        match out.last_mut() {
            Some(last) if f.start < last.end => {
                last.end = last.end.max(f.end);
                if f.id == PRIVATE_KEY_BLOCK {
                    last.id = PRIVATE_KEY_BLOCK;
                }
            }
            _ => out.push(f),
        }
    }
    out
}

/// Whether a key name names a secret (see [`KeyMatch`]).
#[must_use]
pub fn is_secret_key(name: &str) -> bool {
    let lower = name.to_lowercase();
    let segments = segments(name);
    secret_keys().any(|key| match key.how {
        KeyMatch::Substring => lower.contains(&key.word),
        KeyMatch::Segment => {
            let words: Vec<&str> = key.word.split(' ').collect();
            segments
                .windows(words.len())
                .any(|w| w.iter().zip(&words).all(|(a, b)| a == b))
        }
    })
}

/// `accessToken` -> `[access, token]`; `DB_PASSWORD` -> `[db, password]`.
fn segments(name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn assigned_spans(text: &str, judge: impl Fn(Range<usize>) -> Option<Range<usize>>) -> Vec<Found> {
    let mut out = Vec::new();
    let mut at = 0;
    // Bounded: every pass moves `at` forward past a match.
    while let Some(caps) = ENGINE.assignment.captures_at(text, at) {
        let whole = caps.get(0).map_or(text.len(), |m| m.end());
        at = whole.max(at + 1);
        let value = assigned_value(text, &caps, whole);
        if let Some(value) = value.and_then(|(start, end)| judge(start..end)) {
            at = at.max(value.end);
            out.push(Found {
                start: value.start,
                end: value.end,
                id: ASSIGNED_VALUE,
            });
        }
        if at >= text.len() {
            break;
        }
    }
    out
}

/// The value span after a secret key, if this match is an assignment of one.
fn assigned_value(text: &str, caps: &Captures<'_>, value_at: usize) -> Option<(usize, usize)> {
    let key = caps
        .name("k1")
        .or_else(|| caps.name("k2"))
        .or_else(|| caps.name("k3"))?;
    let sep = caps.name("sep")?.as_str();
    let flag = caps.name("flag").is_some();
    let colon = sep.contains(':');
    if !(flag || colon || sep.contains('=')) || !is_secret_key(key.as_str()) {
        return None;
    }
    let rest = &text[value_at..];
    // `Secret::new`, `password == x`, `token => x`: code, not an assignment.
    if rest.starts_with(':') || rest.starts_with('=') || (!colon && rest.starts_with('>')) {
        return None;
    }
    if flag && !colon && !sep.contains('=') && rest.starts_with("--") {
        return None;
    }
    let json_key = caps.name("k1").is_some() || caps.name("k2").is_some();
    value_span(text, value_at, colon, json_key)
}

/// The value at `at`: quoted, dollar-quoted, a block scalar, or unquoted to
/// the end of the line (after a quoted key, as in JSON, to the next `,`,
/// `}` or `]`).
fn value_span(text: &str, at: usize, colon: bool, json_key: bool) -> Option<(usize, usize)> {
    let rest = &text[at..];
    if let Some((open, close)) = quoted(rest) {
        return Some((at + open, at + close)).filter(|(s, e)| e > s);
    }
    if let Some(body) = rest.strip_prefix("$$") {
        let end = body.find("$$").map_or(text.len(), |i| at + 2 + i);
        return Some((at + 2, end)).filter(|(s, e)| e > s);
    }
    let line_end = rest.find('\n').map_or(text.len(), |i| at + i);
    let mut line = text[at..line_end].trim_end();
    if json_key {
        line = line.split([',', '}', ']']).next().unwrap_or("").trim_end();
    }
    let value = line.trim_end_matches([',', ';']).trim_end();
    if colon && is_block_scalar(value) {
        return block_scalar(text, at, line_end);
    }
    if not_a_secret(value) {
        return None;
    }
    Some((at, at + value.len()))
}

/// For a value starting with a quote: where the text in the quotes begins and
/// ends (`\"` and `''` escapes honoured, three quotes in a row are one). A
/// quote that never closes ends with its line.
fn quoted(rest: &str) -> Option<(usize, usize)> {
    let q = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let line_end = rest.find('\n').unwrap_or(rest.len());
    for triple in [r#"""""#, "'''"] {
        if let Some(body) = rest.strip_prefix(triple) {
            let close = body.find(triple).map_or(line_end, |i| i + 3);
            return Some((3, close.max(3)));
        }
    }
    let bytes = rest.as_bytes();
    let mut i = 1;
    // Bounded by the text length.
    while i < bytes.len() {
        let b = bytes[i];
        if q == '"' && b == b'\\' {
            i += 2;
            continue;
        }
        if b == q as u8 {
            if q == '\'' && bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some((1, i));
        }
        i += 1;
    }
    Some((1, line_end.max(1)))
}

fn not_a_secret(value: &str) -> bool {
    value.is_empty()
        || value.starts_with(['{', '[', '('])
        || matches!(value, "true" | "false" | "null" | "None" | "nil" | "~")
}

fn is_block_scalar(value: &str) -> bool {
    let v = value.split('#').next().unwrap_or("").trim();
    !v.is_empty() && v.len() <= 3 && (v.starts_with('|') || v.starts_with('>'))
}

/// A YAML block scalar: the following lines indented deeper than the key's.
fn block_scalar(text: &str, value_at: usize, line_end: usize) -> Option<(usize, usize)> {
    let line_start = text[..value_at].rfind('\n').map_or(0, |i| i + 1);
    let indent = indent_of(&text[line_start..]);
    let start = (line_end + 1).min(text.len());
    let mut end = start;
    let mut pos = start;
    // Bounded: each pass consumes one line.
    while pos < text.len() {
        let next = text[pos..].find('\n').map_or(text.len(), |i| pos + i);
        let line = &text[pos..next];
        if !line.trim().is_empty() && indent_of(line) <= indent {
            break;
        }
        if !line.trim().is_empty() {
            end = next;
        }
        pos = next + 1;
    }
    Some((start, end)).filter(|(s, e)| e > s)
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

#[cfg(test)]
mod tests;

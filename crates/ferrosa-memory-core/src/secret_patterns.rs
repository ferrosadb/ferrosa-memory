//! Module: where the secrets are in a text, from the one shared list of
//! secret shapes (`secret_patterns/secret-patterns.json`, vendored
//! byte-identical from ferrosadb/forge `crates/secret-patterns/`).
//!
//! Two kinds of finding:
//! - token shapes: the catalogue's `token_patterns` with `uses: redact`
//!   (cloud keys, GitHub/Anthropic/OpenAI/Slack/... tokens, private key
//!   blocks, JWTs, passwords in URLs, Authorization values, long mixed-case
//!   keys that look random, as a path or a long name does not);
//! - assigned values: the value written with a key the catalogue's
//!   `secret_keys` name (`password`, `passphrase`, `secret`, `token`,
//!   `api_key`, ...), in the forms of configuration, code and notes that
//!   [`Form`] lists. A quoted value is taken whole up to its closing quote,
//!   across lines. One that is never closed ends with its line, as an unquoted
//!   one does: the rest of the text is not a secret because of a missing quote.
//!   Whole values, not their first word.
//!
//! A caller that knows what kind of text it has says which assigned values are
//! secrets ([`find_judged`]); token shapes are always found.
//!
//! Correctness: findings never overlap (overlaps are merged), never cover a
//! placeholder already redacted (`[redacted...`), so a redactor built on
//! [`find`] is idempotent. It is a pattern guard: a secret with no known
//! shape and no secret-named key is not found. Never logs what it found.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;

mod assigned;

pub use assigned::{Assigned, Form, Quote};

/// The vendored catalogue, byte-identical to forge's.
pub const CATALOGUE_JSON: &str = include_str!("secret_patterns/secret-patterns.json");

/// The id findings of assigned values carry.
pub const ASSIGNED_VALUE: &str = "ASSIGNED_VALUE";
/// The id of long mixed-case keys, the one shape that ordinary names can have.
const GENERIC_KEY: &str = "GENERIC_KEY";
/// The shortest key looked for in a part of a path or an address.
const PART_KEY_BYTES: usize = 24;
/// How far before a run of characters the `://` of its address is looked for.
const ADDRESS_BYTES: usize = 512;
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
        Ok(Self { catalogue, tokens })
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

/// Every secret in `text`: sorted, non-overlapping, none a placeholder. Leaves
/// out values that only a sentence connects with their name.
#[must_use]
pub fn find(text: &str) -> Vec<Found> {
    find_judged(text, |found| {
        let in_sentence = matches!(found.form, Form::Described | Form::Spaced);
        (!in_sentence).then(|| found.value.clone())
    })
}

/// Like [`find`], where `judge` says what of each assigned value is a secret.
/// The search goes on after what it returns, so a secret inside a value it
/// drops is still found.
#[must_use]
pub fn find_judged(text: &str, judge: impl Fn(&Assigned) -> Option<Range<usize>>) -> Vec<Found> {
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
                GENERIC_KEY => ranges = keys_in(text, m.range(), rule.require),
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

/// What of the text at `run`, which has the shape of a long key, is one: all of
/// it, or the parts of a path or an address that are.
fn keys_in(text: &str, run: Range<usize>, require: &[String]) -> Vec<Range<usize>> {
    let all = &text[run.clone()];
    if !in_address(text, run.start) && is_random(all) {
        return vec![run];
    }
    let mut keys = Vec::new();
    let mut start = run.start;
    for part in all.split(['/', '=']) {
        if part.len() >= PART_KEY_BYTES && has_classes(part, require) && is_random(part) {
            keys.push(start..start + part.len());
        }
        start += part.len() + 1;
    }
    keys
}

/// Whether the place `at` is in a web address.
fn in_address(text: &str, at: usize) -> bool {
    let window = &text[text.floor_char_boundary(at.saturating_sub(ADDRESS_BYTES))..at];
    let ends = |c: char| c.is_whitespace() || "\"'<>()[]`".contains(c);
    window
        .rsplit(ends)
        .next()
        .is_some_and(|word| word.contains("://"))
}

/// Whether `run` reads as random characters and not as names
/// (`projects2026/HarborCranePlans`, `T2_x86_64_unknown_linux_gnu`). Between two
/// signs a name is mostly one piece: small letters, capitals, digits or a word
/// with its capital. In random letters and digits a new piece begins at every
/// second character. The exception is a name of many short words written
/// together, whose letters are nearly all in words of four or more.
///
/// Some keys pass for names: about 1 in 250 of 32 letters and digits and 1 in
/// 1000 of 40, which `random_keys_seldom_pass_for_names` keeps an eye on. Strings
/// of hexadecimal digits in one case are not looked at. They are checksums.
fn is_random(run: &str) -> bool {
    let (mut characters, mut changes) = (0, 0);
    let (mut letters, mut in_words) = (0, 0);
    let parts = run.split(|c: char| !c.is_ascii_alphanumeric());
    for part in parts.filter(|part| !part.is_empty()) {
        characters += part.len();
        let mut rest = part;
        while !rest.is_empty() {
            let (piece, behind) = rest.split_at(piece_length(rest.as_bytes()));
            rest = behind;
            changes += usize::from(!rest.is_empty());
            if !piece.starts_with(|c: char| c.is_ascii_digit()) {
                letters += piece.len();
                let is_word = piece.len() >= 4 && piece.ends_with(|c: char| c.is_ascii_lowercase());
                in_words += if is_word { piece.len() } else { 0 };
            }
        }
    }
    characters >= 20 && changes * 100 >= characters * 20 && in_words * 100 < letters * 75
}

/// The length of the digits, the capitals or the word that `text`, letters and
/// digits only, begins with.
fn piece_length(text: &[u8]) -> usize {
    let count = |from: usize, class: fn(&u8) -> bool| {
        text[from..].iter().take_while(|byte| class(byte)).count()
    };
    let digits = count(0, u8::is_ascii_digit);
    if digits > 0 {
        return digits;
    }
    let upper = count(0, u8::is_ascii_uppercase);
    match (upper, count(upper, u8::is_ascii_lowercase)) {
        // The last capital of `HTTPServer` begins the next word.
        (2.., 1..) => upper - 1,
        (upper, lower) => upper + lower,
    }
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

fn assigned_spans(text: &str, judge: impl Fn(&Assigned) -> Option<Range<usize>>) -> Vec<Found> {
    let mut out = Vec::new();
    assigned::each(text, |value| {
        let secret = judge(value)?;
        out.push(Found {
            start: secret.start,
            end: secret.end,
            id: ASSIGNED_VALUE,
        });
        Some(secret.end)
    });
    out
}

#[cfg(test)]
mod tests;

//! From a file's bytes to passages: decode, remove secrets, cut.
//!
//! Text is cut into units (a paragraph, a heading, a code block, a log line)
//! and neighbouring units are packed into passages of at most [`MAX_PASSAGE`]
//! bytes. A unit depends on its own text only, so an edit changes the passages
//! around it and leaves the rest of the file, and its vectors, as they were.
//!
//! Each unit has a key. Forgetting a passage remembers the keys of its units;
//! [`cut`] leaves out units with those keys, so the text stays forgotten when
//! an edit elsewhere moves the passage boundaries or the file is renamed or
//! copied.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::select::Kind;
use crate::secret_patterns;

/// Raised when the same bytes would give other passages, so that files read by
/// an older version are read again.
pub const READER_VERSION: u32 = 1;

/// Largest passage, in bytes.
pub const MAX_PASSAGE: usize = 2000;

/// A unit shorter than this is common (`}`, `Yes.`), so its key includes where
/// it stands.
const TELLING_BYTES: usize = 24;

/// Identifies a unit of text without storing it.
pub type UnitKey = u64;

/// A passage ready to be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    /// Derived from the file, the section and the text: the same passage of
    /// the same file always has the same id.
    pub id: Uuid,
    /// The headings above it, outermost first, joined with ` > `.
    pub section: String,
    pub text: String,
    pub first_line: u32,
    pub last_line: u32,
    pub units: Vec<UnitKey>,
}

/// The text of `bytes`, or `None` when they are not UTF-8 text.
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    Some(
        text.strip_prefix('\u{feff}')
            .unwrap_or(text)
            .replace("\r\n", "\n"),
    )
}

/// Replace what looks like a secret with a placeholder, keeping the number of
/// lines. Returns the text and how many were replaced.
///
/// Token shapes (cloud keys, private keys, passwords in URLs, ...) go
/// everywhere. The value of a secret-sounding key goes everywhere in settings
/// and logs. In prose and code it goes when it is written like a value: `let
/// token = next_token();` and `Password: at least 12 characters` stay.
#[must_use]
pub fn redact(text: &str, kind: Kind) -> (String, u32) {
    let every_value = matches!(kind, Kind::Settings | Kind::Log);
    let mut out = String::with_capacity(text.len());
    let (mut at, mut count) = (0, 0);
    for found in secret_patterns::find(text) {
        let value = &text[found.start..found.end];
        if found.id == secret_patterns::ASSIGNED_VALUE
            && !every_value
            && !written_like_a_value(&text[..found.start], value)
        {
            continue;
        }
        out.push_str(&text[at..found.start]);
        out.push_str(if found.id == secret_patterns::PRIVATE_KEY_BLOCK {
            "[redacted private key]"
        } else {
            "[redacted]"
        });
        out.extend(value.chars().filter(|c| *c == '\n'));
        (at, count) = (found.end, count + 1);
    }
    out.push_str(&text[at..]);
    (out, count)
}

fn written_like_a_value(before: &str, value: &str) -> bool {
    if before.ends_with(['"', '\'']) {
        return value.len() >= 4;
    }
    let has = |class: fn(&char) -> bool| value.chars().any(|c| class(&c));
    value.len() >= 8
        && has(char::is_ascii_digit)
        && has(char::is_ascii_alphabetic)
        && !value.contains(|c: char| c.is_whitespace() || "()[]{}<>.$".contains(c))
}

#[derive(Debug)]
struct Unit {
    bytes: Range<usize>,
    first_line: u32,
    last_line: u32,
    section: Rc<str>,
    heading: bool,
}

/// Cut `text`, whose first line is line `first_line` of the file `file`, into
/// passages, leaving out the units in `forgotten`.
#[must_use]
pub fn cut(
    text: &str,
    kind: Kind,
    file: Uuid,
    first_line: u32,
    forgotten: &HashSet<UnitKey>,
) -> Vec<Passage> {
    let mut packer = Packer {
        text,
        file,
        open: Vec::new(),
        seen: HashMap::new(),
        out: Vec::new(),
    };
    let mut before = "";
    for unit in units(text, kind, first_line) {
        let content = &text[unit.bytes.clone()];
        let key = unit_key(&unit.section, before, content);
        before = content;
        if !forgotten.is_empty() && forgotten.contains(&key) {
            packer.close(true);
        } else {
            packer.add(unit, key);
        }
    }
    packer.close(false);
    packer.out
}

fn unit_key(section: &str, before: &str, text: &str) -> UnitKey {
    let mut hash = Sha256::new();
    let text = text.trim();
    if text.len() < TELLING_BYTES {
        for part in [section, before.trim()] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
    }
    hash.update(text.as_bytes());
    let digest: [u8; 32] = hash.finalize().into();
    let mut first = [0; 8];
    first.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(first)
}

/// Packs units, in order, into passages.
struct Packer<'a> {
    text: &'a str,
    file: Uuid,
    open: Vec<(Unit, UnitKey)>,
    /// How often a passage with this id base was already made.
    seen: HashMap<Uuid, u32>,
    out: Vec<Passage>,
}

impl Packer<'_> {
    fn add(&mut self, unit: Unit, key: UnitKey) {
        if let (Some((first, _)), Some((last, _))) = (self.open.first(), self.open.last()) {
            let fits = unit.bytes.end - first.bytes.start <= MAX_PASSAGE;
            let starts_section = unit.heading || unit.section != last.section;
            if !fits || starts_section {
                self.close(false);
            }
        }
        self.open.push((unit, key));
    }

    /// Finish the open passage. When what follows it was `forgotten`, a
    /// heading alone would only say what is missing, so it goes too.
    fn close(&mut self, forgotten: bool) {
        let open = std::mem::take(&mut self.open);
        let (Some((first, _)), Some((last, _))) = (open.first(), open.last()) else {
            return;
        };
        let only_heading = open.iter().all(|(unit, _)| unit.heading);
        if only_heading && forgotten {
            return;
        }
        let text = &self.text[first.bytes.start..last.bytes.end];
        let base = Uuid::new_v5(&self.file, format!("{}\0{text}", first.section).as_bytes());
        let repeat = self.seen.entry(base).or_insert(0);
        *repeat += 1;
        let id = match *repeat {
            1 => base,
            n => Uuid::new_v5(&base, &n.to_be_bytes()),
        };
        self.out.push(Passage {
            id,
            section: first.section.to_string(),
            text: text.to_owned(),
            first_line: first.first_line,
            last_line: last.last_line,
            // A heading is remembered only when it is all there is: a common
            // title must not disappear from other files.
            units: open
                .iter()
                .filter(|(unit, _)| only_heading || !unit.heading)
                .map(|(_, key)| *key)
                .collect(),
        });
    }
}

/// Collects lines into units.
struct Splitter<'a> {
    text: &'a str,
    section: Rc<str>,
    /// The headings above the current line.
    headings: Vec<(usize, &'a str)>,
    /// The unit being collected: its bytes and first line.
    open: Option<(Range<usize>, u32)>,
    out: Vec<Unit>,
}

fn units(text: &str, kind: Kind, first_line: u32) -> Vec<Unit> {
    let mut splitter = Splitter {
        text,
        section: Rc::from(""),
        headings: Vec::new(),
        open: None,
        out: Vec::new(),
    };
    let mut fence: Option<&str> = None;
    let mut start = 0;
    for (number, line) in (first_line..).zip(text.split('\n')) {
        let bytes = start..start + line.len();
        start = bytes.end + 1;
        let mark = (kind == Kind::Markdown).then(|| fence_mark(line)).flatten();
        match (fence, mark) {
            (Some(open), Some(mark)) if mark.starts_with(open) && line.trim() == mark => {
                splitter.extend(bytes, number);
                splitter.close();
                fence = None;
            }
            (Some(_), _) => splitter.extend(bytes, number),
            (None, Some(mark)) => {
                splitter.close();
                splitter.extend(bytes, number);
                fence = Some(mark);
            }
            (None, None) if line.trim().is_empty() => splitter.close(),
            (None, None) => {
                if let Some(heading) = heading(line).filter(|_| kind == Kind::Markdown) {
                    splitter.close();
                    splitter.heading(heading, bytes, number);
                    continue;
                }
                splitter.extend(bytes, number);
                if kind == Kind::Log {
                    splitter.close();
                }
            }
        }
    }
    splitter.close();
    splitter.out
}

/// The run of backticks or tildes that opens or closes a code block.
fn fence_mark(line: &str) -> Option<&str> {
    let line = line.trim_start();
    let mark = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run = &line[..line.len() - line.trim_start_matches(mark).len()];
    (run.len() >= 3).then_some(run)
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let level = line.len() - line.trim_start_matches('#').len();
    let title = line[level..].strip_prefix([' ', '\t'])?;
    let title = title.trim().trim_end_matches('#').trim_end();
    ((1..=6).contains(&level) && !title.is_empty()).then_some((level, title))
}

impl<'a> Splitter<'a> {
    fn extend(&mut self, line: Range<usize>, number: u32) {
        match &mut self.open {
            Some((bytes, _)) => bytes.end = line.end,
            None => self.open = Some((line, number)),
        }
    }

    fn heading(&mut self, (level, title): (usize, &'a str), bytes: Range<usize>, line: u32) {
        self.headings.retain(|(above, _)| *above < level);
        self.headings.push((level, title));
        let titles: Vec<&str> = self.headings.iter().map(|(_, title)| *title).collect();
        self.section = Rc::from(titles.join(" > "));
        self.out.push(Unit {
            bytes,
            first_line: line,
            last_line: line,
            section: self.section.clone(),
            heading: true,
        });
    }

    /// Finish the open unit, cutting it at line ends if it is too long for one
    /// passage, and inside a line only when the line itself is.
    fn close(&mut self) {
        let Some((bytes, first_line)) = self.open.take() else {
            return;
        };
        let (mut start, mut line) = (bytes.start, first_line);
        while start < bytes.end {
            let end = start + piece(&self.text[start..bytes.end]);
            let content = &self.text[start..end];
            let breaks = content.matches('\n').count();
            let last = line + u32::try_from(breaks).unwrap_or(u32::MAX);
            if !content.trim().is_empty() {
                self.out.push(Unit {
                    bytes: start..end,
                    first_line: line,
                    last_line: last,
                    section: self.section.clone(),
                    heading: false,
                });
            }
            let newline = self.text[end..bytes.end].starts_with('\n');
            start = end + usize::from(newline);
            line = last + u32::from(newline);
        }
    }
}

/// How many bytes of `rest` go into one passage.
fn piece(rest: &str) -> usize {
    if rest.len() <= MAX_PASSAGE {
        return rest.len();
    }
    let limit = rest.floor_char_boundary(MAX_PASSAGE);
    let head = &rest[..limit];
    head.rfind('\n')
        .or_else(|| head.rfind(' ').map(|at| at + 1))
        .filter(|at| *at > 0)
        .unwrap_or(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: Uuid = Uuid::from_u128(1);

    fn cut_all(text: &str, kind: Kind) -> Vec<Passage> {
        cut(text, kind, FILE, 1, &HashSet::new())
    }

    fn texts(passages: &[Passage]) -> Vec<&str> {
        passages.iter().map(|p| p.text.as_str()).collect()
    }

    #[test]
    fn markdown_is_cut_at_headings_with_sections_and_lines() {
        let text = "# Guide\n\nIntro.\n\n## Setup\nRun it.\n\n```sh\n# not a heading\n\nmake\n```\n\n## Use\nYes.\n";
        let got = cut_all(text, Kind::Markdown);
        let shape: Vec<_> = got
            .iter()
            .map(|p| (p.section.as_str(), p.first_line, p.last_line))
            .collect();
        assert_eq!(
            shape,
            [
                ("Guide", 1, 3),
                ("Guide > Setup", 5, 12),
                ("Guide > Use", 14, 15)
            ]
        );
        assert!(got[1].text.contains("# not a heading\n\nmake\n```"));
    }

    #[test]
    fn every_line_is_in_a_passage_at_its_own_number() {
        let text: String = (1..=900)
            .map(|n| match n % 7 {
                0 => "\n".to_owned(),
                _ => format!("    line {n} of the code\n"),
            })
            .collect();
        for kind in [Kind::Text, Kind::Log, Kind::Settings, Kind::Markdown] {
            let got = cut_all(&text, kind);
            let lines: Vec<&str> = text.split('\n').collect();
            let mut covered = 0;
            for p in &got {
                assert!(p.text.len() <= MAX_PASSAGE);
                let want = &lines[p.first_line as usize - 1..p.last_line as usize];
                assert_eq!(p.text, want.join("\n"));
                covered += want.iter().filter(|l| !l.is_empty()).count();
            }
            assert_eq!(covered, lines.iter().filter(|l| !l.is_empty()).count());
        }
    }

    #[test]
    fn a_very_long_line_is_cut_between_words_and_loses_nothing() {
        let text = "wörd ".repeat(3000);
        let got = cut_all(&text, Kind::Text);
        assert!(got.len() > 1);
        assert!(got.iter().all(|p| (p.first_line, p.last_line) == (1, 1)));
        let words: usize = got.iter().map(|p| p.text.matches("wörd").count()).sum();
        assert_eq!(words, 3000);
        let unbroken = "é".repeat(5000);
        let joined: String = texts(&cut_all(&unbroken, Kind::Text)).concat();
        assert_eq!(joined, unbroken);
    }

    #[test]
    fn an_edit_keeps_the_ids_of_the_other_passages() {
        let section = |n: u32, body: &str| format!("## Part {n}\n\n{body}\n\n");
        let before: String = (0..5).map(|n| section(n, "The same body text.")).collect();
        let after = before.replacen("## Part 2\n\nThe same", "## Part 2\n\nAn edited", 1);
        let ids = |text: &str| -> HashSet<Uuid> {
            cut_all(text, Kind::Markdown).iter().map(|p| p.id).collect()
        };
        assert_eq!(ids(&before).intersection(&ids(&after)).count(), 4);
    }

    #[test]
    fn repeated_text_gets_an_id_for_each_occurrence() {
        let text = "## A\n\nsame\n\n## A\n\nsame\n";
        let got = cut_all(text, Kind::Markdown);
        assert_eq!(got.len(), 2);
        assert_ne!(got[0].id, got[1].id);
    }

    #[test]
    fn forgotten_text_stays_out_when_the_text_around_it_changes() {
        let secret = "The launch date is the third of May and nobody may know.";
        let short = "Ask Kim.";
        let filler = "Some other paragraph that fills the page.\n\n".repeat(60);
        let text = format!("# Plan\n\n{secret}\n\n{short}\n\n## Rest\n\n{filler}");
        let hit = &cut_all(&text, Kind::Markdown)[0];
        assert!(hit.text.contains(secret) && hit.text.contains(short));
        let forgotten: HashSet<UnitKey> = hit.units.iter().copied().collect();

        for moved in [
            text.clone(),
            format!("# Plan\n\n{filler}{secret}\n\n{short}\n\n## Rest\n\nx"),
            format!("# Other file\n\n{secret}\n"),
        ] {
            let got = cut(&moved, Kind::Markdown, Uuid::from_u128(2), 1, &forgotten);
            assert!(!texts(&got).concat().contains(secret));
        }
        let got = cut(&text, Kind::Markdown, FILE, 1, &forgotten);
        assert!(!texts(&got).concat().contains(short));
        assert!(
            !texts(&got).concat().contains("# Plan"),
            "a bare heading is left"
        );
        assert!(texts(&got).concat().contains("Some other paragraph"));
        // Common short text elsewhere is not affected.
        let other = cut("# Else\n\nAsk Kim.\n", Kind::Markdown, FILE, 1, &forgotten);
        assert_eq!(texts(&other), ["# Else\n\nAsk Kim."]);
    }

    #[test]
    fn decoding_accepts_text_only() {
        assert_eq!(decode(b"\xef\xbb\xbfa\r\nb").as_deref(), Some("a\nb"));
        assert_eq!(decode(b"a\0b"), None);
        assert_eq!(decode(b"\xff\xfea\0"), None);
        assert_eq!(decode(b"caf\xe9"), None);
        assert_eq!(decode(b"").as_deref(), Some(""));
    }

    #[test]
    fn secrets_go_and_lines_stay() {
        let key = [
            "-----BEGIN RSA ",
            "PRIVATE KEY-----\nMIIE\nabcd\n-----END RSA ",
            "PRIVATE KEY-----",
        ]
        .concat();
        let text = format!("one\n{key}\nlast");
        let (clean, count) = redact(&text, Kind::Text);
        assert_eq!(count, 1);
        assert!(!clean.contains("MIIE"));
        assert_eq!(clean.matches('\n').count(), text.matches('\n').count());
        assert_eq!(redact(&clean, Kind::Text), (clean.clone(), 0));
    }

    #[test]
    fn settings_lose_every_secret_value_and_code_only_literals() {
        let gone = |text: &str, kind| redact(text, kind).1 == 1;
        assert!(gone("password: hunter two", Kind::Settings));
        assert!(gone("db_password=hunter", Kind::Log));
        assert!(gone("let password = \"hunter\";", Kind::Text));
        assert!(gone("export API_TOKEN=a1b2c3d4e5", Kind::Text));
        for kept in [
            "let token = next_token();",
            "Password: must have at least 12 characters",
            "secret = os.environ[\"SECRET\"]",
            "token: &'a str,",
        ] {
            assert!(!gone(kept, Kind::Text), "{kept}");
            assert!(!gone(kept, Kind::Markdown), "{kept}");
        }
    }
}

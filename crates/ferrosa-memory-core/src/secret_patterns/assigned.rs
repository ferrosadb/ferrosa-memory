//! Values that are written with a secret-sounding name, and how.
//!
//! The search goes from name to name ([`super::is_secret_key`]). What stands
//! around a name says how its value is written ([`Form`]), and only then the
//! value itself is cut out: a quoted one up to its closing quote, others up to
//! the end of the line.
//!
//! Correctness: what is looked at for one name is bounded ([`MAX_LINE`],
//! [`MAX_QUOTED`]), so the time grows with the text, not with its square, also
//! when all of it is one line. Whether a value is a secret is not decided here.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use super::is_secret_key;

/// How much of a line is looked at for a value without quotes.
const MAX_LINE: usize = 8 * 1024;
/// How far away the closing quote of a value may be.
const MAX_QUOTED: usize = 64 * 1024;

/// How a value is written with its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Form {
    /// `name: value`, `name = value`, `name := value`, `"name" => value`,
    /// `name: type = "value"`, `name: X, value: value`.
    Assigned,
    /// `<name>value</name>`
    Element,
    /// `--name value`, `--name=value`
    Flag,
    /// `?name=value&` in an address
    Parameter,
    /// The indented lines after `name: |`.
    Block,
    /// A list item or a word on the lines below `name:`.
    Below,
    /// With words between: `name for the router: value`.
    Described,
    /// With only a space between: `name value`. Mostly a sentence.
    Spaced,
}

/// Whether a value is in quotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quote {
    None,
    Closed,
    /// It has an opening quote only, and ends with its line.
    Open,
}

/// A value and the name it has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assigned {
    pub name: Range<usize>,
    /// The name is in quotes, as in JSON.
    pub quoted_name: bool,
    pub value: Range<usize>,
    pub quote: Quote,
    pub form: Form,
}

struct Grammar {
    name: Regex,
    assign: Regex,
    typed: Regex,
    described: Regex,
    field: Regex,
    element: Regex,
    argument: Regex,
    opening: Regex,
    in_json: Regex,
}

static GRAMMAR: LazyLock<Grammar> = LazyLock::new(|| {
    // Every pattern is a constant that any test which finds a value compiles.
    let compile = |pattern: &str| Regex::new(pattern).expect("a constant pattern is valid");
    Grammar {
        // A name's parts are joined by a single `-` (`db-password`), never a
        // run of them, so `KEY-----` of a key block is not read as a name.
        name: compile(r"[A-Za-z_][\w.]*(?:-[\w.]+)*"),
        assign: compile(concat!(
            r#"^[?!]?(?:\\*["'])?(?:\]|\[[0-9A-Za-z_]{0,6}\])?(?:</[0-9A-Za-z_]{1,10}>)?[*_`]{0,3}[ \t]*"#,
            r"(?P<op>=>|:=|::[ \t]|[?+]?=|:|：)",
            r"(?:</[0-9A-Za-z_]{1,10}>)?(?:[*_`]{1,3}[ \t]+|[ \t]*)",
        )),
        // The types text has in common languages, so that a value with an `=`
        // in it is not taken for one.
        typed: compile(concat!(
            r"^[?!]?(?:[ \t]*:|[ \t])[ \t]*&?(?:'[0-9A-Za-z_]+[ \t]+)?(?:[0-9A-Za-z_.]*(?:::|<|\[)){0,3}",
            r"[0-9A-Za-z_]*(?i:str|text|char|bytes|buffer|u8|any|final)[0-9A-Za-z_]*",
            r"(?:<[^>\n=]{0,40}>|\[[^\]\n=]{0,40}\]|;[ \t]?[0-9A-Za-z_]{1,10}|[ \t]*\|[ \t]*[0-9A-Za-z_]+|[?!>\]])*",
            r"[ \t]*=[ \t]*",
        )),
        described: compile(concat!(
            r"^[*_`]{0,3}(?P<words>(?:[ \t]+(?:[(\[][^()\[\]\n]{1,40}[)\]]|[\w#@/&'’.+-]+)){1,8})",
            r"[*_`]{0,3}[ \t]*[:=：](?:[*_`]{1,3}[ \t]+|[ \t]+)",
        )),
        field: compile(concat!(
            r#"^\\{0,7}["']?(?:</key>[ \t\r\n]*<string>|[ \t\r\n]*[,;:=]?[ \t\r\n]*\{?[ \t\r\n]*"#,
            r#"\\{0,7}["']?(?i:value|default)\\{0,7}["']?[ \t]*[:=][ \t]*)"#,
        )),
        element: compile(r"^(?P<attributes>[ \t\r\n][^<>]{0,200})?>[ \t\r\n]*(?:<!\[CDATA\[)?"),
        argument: compile(r#"^["'][ \t]*,[ \t]*"#),
        opening: compile(concat!(
            r##"^(?:(?i:[bfrul]|rb|br|fr|rf|u8)|[$@]|r#{1,3})?"##,
            r#"(?P<escape>\\{1,15})?(?P<quote>"""|'''|"|')"#,
        )),
        in_json: compile(r#"\\*"[ \t]*(?:[,}\]:]|$)"#),
    }
});

/// Call `take` with every value in `text` that is written with a
/// secret-sounding name. It returns the end of what it took of the value; the
/// search goes on there, or behind the name when it took nothing.
pub(super) fn each(text: &str, mut take: impl FnMut(&Assigned) -> Option<usize>) {
    let mut at = 0;
    // Bounded: every pass moves `at` behind a name.
    while let Some(word) = GRAMMAR.name.find_at(text, at) {
        at = word.end();
        let Some(name) = secret_name(text, word.range()) else {
            continue;
        };
        for value in values(text, name) {
            if value.value.start >= at
                && let Some(end) = take(&value)
            {
                at = at.max(end);
            }
        }
    }
}

/// The name in `word`, if it is one of a secret.
fn secret_name(text: &str, word: Range<usize>) -> Option<Range<usize>> {
    let name = &text[word.clone()];
    if is_secret_key(name) {
        return Some(word);
    }
    // `\ntoken` in a string of JSON.
    let escaped = name.starts_with(['n', 'r', 't']) && text[..word.start].ends_with('\\');
    if escaped && is_secret_key(&name[1..]) {
        return Some(word.start + 1..word.end);
    }
    // `API key`, `private key`
    if name.eq_ignore_ascii_case("key") || name.eq_ignore_ascii_case("keys") {
        let before = text[..word.start].strip_suffix(' ')?;
        let letters = before.bytes().rev().take(16);
        let length = letters.take_while(u8::is_ascii_alphanumeric).count();
        let start = before.len() - length;
        if is_secret_key(&text[start..word.end]) {
            return Some(start..word.end);
        }
    }
    None
}

/// What is known about a name before its value is looked for.
struct Name<'a> {
    text: &'a str,
    at: Range<usize>,
    quoted: bool,
}

/// The values of the secret `name`.
fn values(text: &str, name: Range<usize>) -> Vec<Assigned> {
    let before = &text[..name.start];
    let name = Name {
        quoted: before.ends_with(['"', '\'']),
        text,
        at: name,
    };
    if before.ends_with(['<', ':'])
        && let Some(value) = name.element(before)
    {
        return vec![value];
    }
    let rest = &text[name.at.end..];
    let g = &*GRAMMAR;
    if let Some(field) = g.field.find(rest) {
        if field.as_str().ends_with('>') {
            return name.up_to(field.end(), |c| c == '<', Form::Element);
        }
        return name.value(field.end(), Form::Assigned, true);
    }
    if name.quoted && before[..before.len() - 1].trim_end().ends_with("define(") {
        let argument = g.argument.find(rest);
        return argument.map_or_else(Vec::new, |found| {
            name.value(found.end(), Form::Assigned, false)
        });
    }
    if !name.quoted
        && let Some(typed) = g.typed.find(rest)
        && g.opening.is_match(&rest[typed.end()..])
    {
        return name.value(typed.end(), Form::Assigned, false);
    }
    let flag = before.ends_with('-');
    if let Some(assign) = g.assign.captures(rest) {
        let end = assign.get(0).map_or(0, |all| all.end());
        return match assign.name("op").map(|op| op.as_str()) {
            Some(op) if name.is_assigned(op, end) => {
                if op == "=" && before.ends_with(['?', '&']) {
                    let ends = |c: char| c.is_whitespace() || "&#\"'`<>()[]{}\\|".contains(c);
                    return name.up_to(end, ends, Form::Parameter);
                }
                let form = if flag && !op.starts_with(':') {
                    Form::Flag
                } else {
                    Form::Assigned
                };
                name.value(end, form, op.ends_with(':'))
            }
            _ => Vec::new(),
        };
    }
    if name.quoted {
        return Vec::new();
    }
    if !flag
        && let Some(described) = g.described.captures(rest)
        && let Some(words) = described.name("words").map(|words| words.as_str())
        && !words.contains(". ")
        && !words.contains(" - ")
    {
        let end = described.get(0).map_or(0, |all| all.end());
        return name.value(end, Form::Described, false);
    }
    let spaces = rest.len() - rest.trim_start_matches([' ', '\t']).len();
    if spaces == 0 || (flag && rest[spaces..].starts_with("--")) {
        return Vec::new();
    }
    name.value(spaces, if flag { Form::Flag } else { Form::Spaced }, false)
}

impl Name<'_> {
    fn found(&self, value: Range<usize>, quote: Quote, form: Form) -> Assigned {
        Assigned {
            name: self.at.clone(),
            quoted_name: self.quoted,
            value,
            quote,
            form,
        }
    }

    /// Whether `op`, which ends `end` bytes behind the name, gives it a value.
    fn is_assigned(&self, op: &str, end: usize) -> bool {
        let before = &self.text[..self.at.start];
        let rest = &self.text[self.at.end + end..];
        match op {
            // In other places `=>` begins a function or an arm of a `match`.
            "=>" => {
                self.quoted
                    || before.ends_with('[')
                    || (before.ends_with(':') && !before.ends_with("::"))
            }
            // `password == x`, `token =~ x`, `Secret::new`
            "=" => !rest.starts_with(['=', '~']),
            ":" => !rest.starts_with(':'),
            _ => true,
        }
    }

    /// `<name>value</name>`
    fn element(&self, before: &str) -> Option<Assigned> {
        let prefix = before.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == ':');
        let rest = &self.text[self.at.end..];
        let open = GRAMMAR.element.captures(rest)?;
        let attributes = open.name("attributes").map_or("", |found| found.as_str());
        if !prefix.ends_with('<') || attributes.ends_with('/') {
            return None;
        }
        let start = open.get(0)?.end();
        let body = &rest[start..floor(rest, start + MAX_QUOTED)];
        let is_data = rest[..start].ends_with("[CDATA[");
        let end = body.find(if is_data { "]]>" } else { "<" })?;
        let after = body[end..].trim_start_matches("]]>").trim_start();
        let closing = after.strip_prefix("</")?;
        let closing = closing.split('>').next().unwrap_or("");
        let closes = closing.rsplit(':').next() == Some(&self.text[self.at.clone()]);
        let end = body[..end].trim_end().len();
        let start = self.at.end + start;
        let value = start..start + end;
        (closes && end > 0).then(|| self.found(value, Quote::None, Form::Element))
    }

    /// The value `offset` bytes behind the name, up to a character that `ends`
    /// it: `?name=value&`, `<key>name</key><string>value</string>`.
    fn up_to(&self, offset: usize, ends: impl Fn(char) -> bool, form: Form) -> Vec<Assigned> {
        let at = self.at.end + offset;
        let line = &self.text[at..];
        let line = &line[..line_end(line)];
        let end = line.find(ends).unwrap_or(line.len());
        let found = || self.found(at..at + end, Quote::None, form);
        Vec::from_iter((end > 0).then(found))
    }

    /// The value, or the values of a list, `offset` bytes behind the name.
    /// `below` says that they may be on the lines that follow.
    fn value(&self, offset: usize, form: Form, below: bool) -> Vec<Assigned> {
        let mut at = self.at.end + offset;
        let rest = &self.text[at..];
        if self.quoted && rest.starts_with(['\n', '\r']) {
            at += rest.len() - rest.trim_start().len();
        }
        let rest = &self.text[at..];
        if let Some((value, quote)) = quoted(rest) {
            let value = at + value.start..at + value.end;
            return Vec::from_iter((!value.is_empty()).then(|| self.found(value, quote, form)));
        }
        if let Some(body) = rest.strip_prefix("$$") {
            let end = body.find("$$").unwrap_or(body.len());
            let value = at + 2..at + 2 + end;
            return Vec::from_iter(
                (end > 0).then(|| self.found(value, Quote::Closed, Form::Block)),
            );
        }
        // `passwords = ["..."]`, and not `token-stream = ["quote", "syn"]`.
        let name = self.text[self.at.clone()].rsplit(['-', '_', '.']).next();
        let may_list = form == Form::Assigned && name.is_some_and(is_secret_key);
        if may_list && rest.starts_with('[') && !rest.starts_with("[redacted") {
            return self.list(at + 1);
        }
        let line = &rest[..line_end(rest)];
        let value = unquoted(line, self.quoted);
        if below && !self.quoted && is_block_scalar(value) {
            let block = block_scalar(self.text, at, at + line.len());
            return Vec::from_iter(block.map(|block| self.found(block, Quote::None, Form::Block)));
        }
        if below && !self.quoted && value.is_empty() {
            return self.below(at + line.len());
        }
        if not_a_secret(value) {
            return Vec::new();
        }
        vec![self.found(at..at + value.len(), Quote::None, form)]
    }

    /// The items of a list whose first one is at `at`.
    fn list(&self, at: usize) -> Vec<Assigned> {
        let (mut at, mut items) = (at, Vec::new());
        let end = floor(self.text, at + MAX_LINE);
        // Bounded: each pass goes behind an item.
        while at < end {
            let rest = &self.text[at..end];
            at += rest.len() - rest.trim_start_matches([' ', '\t', '\r', '\n', ',']).len();
            let rest = &self.text[at..end];
            let (value, quote) = match quoted(rest) {
                Some((_, Quote::Open)) => break,
                Some(quoted) => quoted,
                None => {
                    let item = rest.find([',', ']', '\n', '{', '[']).unwrap_or(rest.len());
                    (0..rest[..item].trim_end().len(), Quote::None)
                }
            };
            if rest.is_empty() || value.is_empty() {
                break;
            }
            if !not_a_secret(&rest[value.clone()]) {
                let item = at + value.start..at + value.end;
                items.push(self.found(item, quote, Form::Assigned));
            }
            let rest = &rest[value.end..];
            let behind = rest.trim_start_matches(['\\', '"', '\'']);
            at += value.end + rest.len() - behind.len();
        }
        items
    }

    /// List items, or a word, on the lines after `line_end`, which are indented
    /// deeper than the name.
    fn below(&self, line_end: usize) -> Vec<Assigned> {
        let line_start = self.text[..self.at.start]
            .rfind('\n')
            .map_or(0, |at| at + 1);
        let indent = indent_of(&self.text[line_start..]);
        let mut at = (line_end + 1).min(self.text.len());
        let end = floor(self.text, at + MAX_LINE);
        let mut items = Vec::new();
        for line in self.text[at..end].split_inclusive('\n') {
            let deep = indent_of(line);
            let content = line.trim();
            let start = at + deep;
            at += line.len();
            let item = content.strip_prefix("- ").map(str::trim_start);
            if deep < indent + usize::from(item.is_none()) {
                break;
            }
            let value = item.unwrap_or(content);
            if value.is_empty() || value.contains(": ") || value.ends_with(':') {
                break;
            }
            let start = start + content.len() - value.len();
            let inner = quoted(value).map_or(0..value.len(), |(inner, _)| inner);
            items.push(self.found(
                start + inner.start..start + inner.end,
                Quote::None,
                Form::Below,
            ));
        }
        items
    }
}

/// The largest place in `text` up to `at` that is between two characters.
fn floor(text: &str, at: usize) -> usize {
    text.floor_char_boundary(at.min(text.len()))
}

/// Where the first line of `rest` ends, or what is looked at of it.
fn line_end(rest: &str) -> usize {
    let window = &rest[..floor(rest, MAX_LINE)];
    window.find('\n').unwrap_or(window.len())
}

/// The value without quotes at the start of `line`. Behind a name in quotes, as
/// in JSON, it ends at the next `,`, `}` or `]`. In a string of JSON it ends
/// with the string, or with the line that the string holds.
fn unquoted(line: &str, quoted_name: bool) -> &str {
    let mut value = line;
    if quoted_name {
        value = value.split([',', '}', ']']).next().unwrap_or("");
    } else if let Some(end) = string_end(value) {
        value = &value[..end];
        let escapes = value.match_indices('\\').map(|(at, _)| at);
        let line = escapes
            .filter(|at| value[at + 1..].starts_with(['n', 'r']))
            .map(|at| value[..at].trim_end_matches('\\').len())
            .next();
        value = &value[..line.unwrap_or(value.len())];
    }
    value.trim_end().trim_end_matches([',', ';']).trim_end()
}

/// Where the string of JSON ends that began before `line`: at a quote that does
/// not belong to one in the line, as in `os.environ["TOKEN"]`.
fn string_end(line: &str) -> Option<usize> {
    let (mut quotes, mut counted) = (0, 0);
    let mut ends = GRAMMAR.in_json.find_iter(line).map(|end| end.start());
    ends.find(|end| {
        quotes += line[counted..*end].matches('"').count();
        counted = *end;
        quotes % 2 == 0
    })
}

/// For a value that starts with a quote: where the text in the quotes is
/// (`\"` and `''` honoured, three quotes in a row are one), and whether they
/// close. In a string of JSON the quotes have a `\` themselves.
fn quoted(rest: &str) -> Option<(Range<usize>, Quote)> {
    let open = GRAMMAR.opening.captures(rest)?;
    let quote = open.name("quote")?;
    let start = quote.end();
    let window = &rest[start..floor(rest, start + MAX_QUOTED)];
    let close = if let Some(escape) = open.name("escape") {
        let mark = &rest[escape.start()..start];
        let line = &window[..line_end(window)];
        let mut marks = line.match_indices(mark).map(|(at, _)| at);
        marks.find(|at| !line[..*at].ends_with('\\'))
    } else if quote.len() == 3 {
        window.find(quote.as_str())
    } else {
        closing_quote(window, quote.as_str().as_bytes()[0])
    };
    Some(match close {
        Some(close) => (start..start + close, Quote::Closed),
        None => (start..start + line_end(window), Quote::Open),
    })
}

fn closing_quote(text: &str, quote: u8) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    // Bounded by the text length.
    while i < bytes.len() {
        let next = bytes.get(i + 1);
        match bytes[i] {
            b'\\' if quote == b'"' => i += 1,
            // `'it\'s'` in most languages, `'C:\'` in some.
            b'\\' if next == Some(&b'\'') => {
                let rest = text.get(i + 2..).unwrap_or("");
                i += usize::from(rest[..line_end(rest)].contains('\''));
            }
            b if b != quote => {}
            b'\'' if next == Some(&b'\'') => i += 1,
            _ => return Some(i),
        }
        i += 1;
    }
    None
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
fn block_scalar(text: &str, value_at: usize, line_end: usize) -> Option<Range<usize>> {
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
    (end > start).then_some(start..end)
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start_matches([' ', '\t']).len()
}

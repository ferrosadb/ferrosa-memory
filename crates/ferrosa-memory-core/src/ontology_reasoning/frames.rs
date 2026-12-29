//! Sentence-local observations. No guesses about cross-turn coreference.
//! An anonymous handle names a mention, not a globally distinct person.
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Detail {
    Group {
        role: String,
        minimum: u32,
        exact: bool,
    },
    Event {
        recipient: String,
    },
}

#[derive(Debug, Serialize)]
pub(crate) struct Frame {
    pub actor: String,
    pub predicate: String,
    pub item: String,
    pub offset: usize,
    pub detail: Detail,
}

fn number(word: &str) -> Option<u32> {
    match word {
        "a" | "an" => Some(1),
        "no" => Some(0),
        _ => [
            "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
            "eleven", "twelve",
        ]
        .iter()
        .position(|&n| n == word)
        .map(|n| n as u32)
        .or_else(|| word.parse::<u32>().ok().filter(|n| *n <= 10000)),
    }
}

// Exact totals are reserved for the whole category. A count of daughters
// bounds the number of children but cannot rule out other children.
fn role(word: &str) -> Option<(&'static str, bool, bool)> {
    let base = match word {
        "children" | "kids" => "child",
        "kid" => "child",
        w => w.strip_suffix('s').unwrap_or(w),
    };
    let plural = matches!(word, "children" | "kids") || word.ends_with('s');
    let predicate = super::registry::definitions()
        .iter()
        .find(|(_, d)| d.roles.iter().any(|r| r == base))?
        .0;
    let general = matches!(
        base,
        "child"
            | "sibling"
            | "parent"
            | "neighbor"
            | "neighbour"
            | "colleague"
            | "friend"
            | "acquaintance"
            | "relative"
            | "student"
            | "teacher"
            | "guardian"
            | "dependent"
            | "spouse"
    );
    Some((predicate, plural, general))
}

fn counted(s: &str) -> Option<(&'static str, String, u32, bool)> {
    let rest = s.strip_prefix("i have ")?;
    let (rest, bounded) = if let Some(r) = rest.strip_prefix("at least ") {
        (r, true)
    } else {
        (rest.strip_prefix("exactly ").unwrap_or(rest), false)
    };
    let (amount, noun) = rest.split_once(' ')?;
    let n = number(amount)?;
    let (key, plural, general) = role(noun)?;
    if (n != 1) != plural && !(n == 0 && amount == "no") {
        return None;
    }
    Some((
        key,
        noun.into(),
        n,
        general && !bounded && !matches!(amount, "a" | "an"),
    ))
}

fn possessive(s: &str) -> Option<(&'static str, String, u32, bool)> {
    let rest = s.strip_prefix("my ")?;
    let mut words = rest.split_whitespace();
    let first = words.next()?;
    let quantity = number(first);
    let noun = if quantity.is_some()
        || matches!(
            first,
            "oldest" | "youngest" | "older" | "younger" | "eldest"
        ) {
        words.next()?
    } else {
        first
    };
    let (key, plural, _) = role(noun)?;
    let mut n = quantity.unwrap_or(if plural { 2 } else { 1 });
    if n == 0 || plural != (n > 1) {
        return None;
    }
    let next = words.next();
    if next == Some("and") && words.next() == Some("my") {
        let other = words.next()?;
        let (k, many, _) = role(other)?;
        // Only disjoint roles imply another person.
        if k == key
            && !many
            && matches!(
                (noun, other),
                ("son", "daughter")
                    | ("daughter", "son")
                    | ("brother", "sister")
                    | ("sister", "brother")
                    | ("mother", "father")
                    | ("father", "mother")
            )
        {
            n += 1;
            return Some((key, format!("{noun} and {other}"), n, false));
        }
    }
    if matches!(next, Some("is" | "was"))
        && words
            .next()
            .is_some_and(|w| matches!(w, "fictional" | "imaginary" | "hypothetical"))
    {
        return None;
    }
    Some((key, noun.into(), n, false))
}

fn person<'a>(word: &'a str, speaker: &'a str) -> Option<&'a str> {
    match word {
        "I" | "me" => Some(speaker),
        "He" | "She" | "We" | "They" | "You" | "It" | "Who" | "Someone" | "Nobody" | "This"
        | "That" | "His" | "Her" | "Their" | "My" | "The" => None,
        _ if word.starts_with(char::is_uppercase)
            && word
                .chars()
                .all(|c| c.is_alphabetic() || matches!(c, '-' | '’' | '\'')) =>
        {
            Some(word)
        }
        _ => None,
    }
}

fn transfer(s: &str, speaker: &str) -> Option<(String, String, String, String)> {
    static ACTIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\S+) (recommended|recommends|recommend|gave|gives|give|sold|sells|sell|lent|lends|lend|transferred|transfers|transfer) (.+) to (\S+)$").unwrap()
    });
    static DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\S+) (gave|gives|give|lent|lends|lend|sold|sells|sell) (\S+) ((?:a|an|the|my|his|her|their) .+)$").unwrap()
    });
    static PASSIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(.+) was (recommended|given|sold|lent|transferred) to (\S+) by (\S+)$")
            .unwrap()
    });
    static REVERSE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(\S+) (borrowed|received|bought) (.+) from (\S+)$").unwrap()
    });
    let (c, [a, p, o, r]) = if let Some(c) = ACTIVE.captures(s) {
        (c, [1, 2, 3, 4])
    } else if let Some(c) = PASSIVE.captures(s) {
        (c, [4, 2, 1, 3])
    } else if let Some(c) = DOUBLE.captures(s) {
        (c, [1, 2, 4, 3])
    } else {
        (REVERSE.captures(s)?, [4, 2, 3, 1])
    };
    let actor = person(&c[a], speaker)?;
    let recipient = person(&c[r], speaker)?;
    if actor.eq_ignore_ascii_case(recipient) {
        return None;
    }
    let verb = match &c[p] {
        "recommended" | "recommends" | "recommend" => "recommended",
        "gave" | "give" | "given" | "gives" | "received" => "gave",
        "sold" | "sells" | "sell" | "bought" => "sold",
        "lent" | "lends" | "lend" | "borrowed" => "lends",
        "transferred" | "transfers" | "transfer" => "transferred",
        _ => return None,
    };
    let item = c[o].trim();
    let item = item
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(item);
    if item.is_empty()
        || item.len() > 128
        || item.split_whitespace().count() > 10
        || !item
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '’' | '\'' | '-'))
        || item.to_lowercase().split_whitespace().any(|w| {
            matches!(
                w,
                "it" | "this"
                    | "that"
                    | "them"
                    | "him"
                    | "us"
                    | "you"
                    | "to"
                    | "and"
                    | "from"
                    | "by"
                    | "because"
                    | "but"
                    | "said"
                    | "told"
                    | "if"
            )
        })
    {
        return None;
    }
    Some((actor.into(), verb.into(), item.into(), recipient.into()))
}

pub(crate) fn parse(text: &str, speaker: &str) -> Vec<Frame> {
    if speaker.trim().is_empty() || speaker.len() > 120 || text.len() > 8192 {
        return vec![];
    }
    let mut offset = 0;
    let mut out = Vec::new();
    for chunk in text.split_inclusive(['.', '!', '?', '\n']) {
        let start = offset + chunk.len() - chunk.trim_start().len();
        offset += chunk.len();
        let sentence = chunk.trim();
        if sentence.ends_with('?') || sentence.contains([':', ';', '“', '”']) {
            continue;
        }
        let s = sentence.trim_end_matches(['.', '!']);
        // A named role belongs to the ordinary claim path. Inferring a
        // second anonymous person would bypass inverse denials.
        if s.split_once(" is ").is_some_and(|(role, name)| {
            role.to_ascii_lowercase().starts_with("my ") && name.starts_with(char::is_uppercase)
        }) {
            continue;
        }
        let lower = s.to_lowercase();
        if lower.split_whitespace().any(|w| {
            matches!(
                w,
                "if" | "whether"
                    | "may"
                    | "might"
                    | "maybe"
                    | "could"
                    | "would"
                    | "should"
                    | "not"
                    | "never"
                    | "without"
                    | "or"
                    | "imaginary"
                    | "fictional"
                    | "pretend"
                    | "unless"
            ) || w.ends_with("n't")
                || w.ends_with("n’t")
        }) {
            continue;
        }
        if let Some((predicate, role, minimum, exact)) =
            counted(&lower).or_else(|| possessive(&lower))
        {
            out.push(Frame {
                actor: speaker.into(),
                predicate: predicate.into(),
                item: String::new(),
                offset: start,
                detail: Detail::Group {
                    role,
                    minimum,
                    exact,
                },
            });
        } else if let Some((actor, predicate, item, recipient)) = transfer(s, speaker) {
            out.push(Frame {
                actor,
                predicate,
                item,
                offset: start,
                detail: Detail::Event { recipient },
            });
        }
        if out.len() == 16 {
            break;
        }
    }
    out
}

//! Which sentences state something that happened, and who did what in them.
//!
//! Everything here errs on the side of saying nothing. Questions, denials,
//! wishes, conditions and reported speech are skipped, and so is a sentence
//! that can be read in two ways.
use super::Tagger;
use super::decode::{
    ADJECTIVE, AUXILIARY, CONJUNCTION, DETERMINER, Link, NAME, NOUN, PREPOSITION, PRONOUN, VERB,
    classify, links,
};
use regex::Regex;
use std::ops::Range;
use std::sync::LazyLock;

/// Words in one clause. Longer ones are where the attachment goes wrong.
const CLAUSE_WORDS: std::ops::RangeInclusive<usize> = 3..=18;
/// A sentence longer than this is not split into clauses.
const SPLIT_BYTES: usize = 2048;
const SPLIT_WORDS: usize = 54;
const SPLIT_CLAUSES: usize = 4;
/// Longest introduction, as in "Two days ago, I".
const PREFACE_WORDS: usize = 6;
/// Longest name in front of a message, as in "Zoë: ".
const SPEAKER_WORDS: usize = 3;
const SPEAKER_BYTES: usize = 64;

/// One thing somebody did. The ranges are UTF-8 byte offsets into the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Event {
    pub subject: Range<usize>,
    /// The verb up to the last word that belongs to it, as in "signed up for".
    pub verb: Range<usize>,
    pub object: Range<usize>,
    /// The verb and its particles in lowercase, as the text has them.
    pub phrase: String,
    /// The same with the verb in its base form. [`Event::phrase`] when the
    /// file does not say what that is.
    pub base: String,
    /// "Kim was offered a job": the subject did not do it.
    pub passive: bool,
}

/// A piece of the text and where it starts.
#[derive(Debug, Clone, Copy)]
struct Part<'a> {
    at: usize,
    text: &'a str,
}

impl<'a> Part<'a> {
    /// The bytes in `range` of this piece.
    fn slice(self, range: Range<usize>) -> Self {
        Self {
            at: self.at + range.start,
            text: &self.text[range],
        }
    }

    fn trim(self) -> Self {
        let start = self.text.len() - self.text.trim_start().len();
        let end = start + self.text.trim().len();
        self.slice(start..end)
    }

    fn words(self) -> impl Iterator<Item = Self> {
        let mut next = 0;
        let pieces = self.text.split_inclusive(char::is_whitespace);
        let words = pieces.map(move |piece| {
            let start = next;
            next += piece.len();
            self.slice(start..start + piece.trim_end().len())
        });
        words.filter(|word| !word.text.is_empty())
    }

    fn span(self) -> Range<usize> {
        self.at..self.at + self.text.len()
    }
}

/// A word as the model sees it and the span it stands for.
struct Token {
    text: String,
    span: Range<usize>,
}

impl Token {
    fn new(text: impl Into<String>, span: Range<usize>) -> Self {
        let text = text.into();
        Self { text, span }
    }

    fn is(&self, word: &str) -> bool {
        self.text.eq_ignore_ascii_case(word)
    }
}

/// Every event in `text`, in order.
pub(super) fn events(tagger: &Tagger, text: &str) -> Vec<Event> {
    let mut events = Vec::new();
    let mut next = 0;
    let message = without_speaker(text);
    for sentence in message.text.split_inclusive(['.', '!', '?', '\n']) {
        let part = message.slice(next..next + sentence.len()).trim();
        next += sentence.len();
        if is_unasserted(part.text) {
            continue;
        }
        if let Some(event) = clause(tagger, None, part) {
            events.push(event);
        } else if part.text.contains(',') || COORDINATOR.is_match(part.text) {
            events.extend(split(tagger, part).unwrap_or_default());
        }
    }
    events.retain(|event| !is_pointer(&text[event.object.clone()]));
    events
}

/// The text after a speaker's name, as in "Zoë: I moved to Kraków."
fn without_speaker(text: &str) -> Part<'_> {
    let whole = Part { at: 0, text };
    match text.split_once(": ") {
        Some((name, _))
            if name.len() <= SPEAKER_BYTES
                && (1..=SPEAKER_WORDS).contains(&name.split_whitespace().count())
                && !name.contains([',', ';', '!', '?', '"', '“', '”', '\n'])
                && !is_unasserted(name) =>
        {
            whole.slice(name.len() + 2..text.len())
        }
        _ => whole,
    }
}

/// Whether the sentence asks, denies, supposes, wishes or quotes.
fn is_unasserted(sentence: &str) -> bool {
    sentence.ends_with('?')
        || sentence.contains(['“', '”', '"', ':'])
        || sentence.split_whitespace().any(|word| {
            let word = word.trim_matches([',', ';', '.', '!']).to_lowercase();
            matches!(
                word.as_str(),
                "if" | "unless"
                    | "whether"
                    | "assuming"
                    | "or"
                    | "nor"
                    | "without"
                    | "not"
                    | "never"
                    | "no"
                    | "cannot"
                    | "may"
                    | "might"
                    | "would"
                    | "could"
                    | "should"
                    | "will"
                    | "can"
                    | "perhaps"
                    | "maybe"
                    | "hardly"
                    | "barely"
                    | "rarely"
                    | "suppose"
                    | "imagine"
            ) || ["n't", "n’t", "'d", "’d", "'ll", "’ll"]
                .iter()
                .any(|ending| word.ends_with(ending))
        })
}

/// Whether the object only points at something said elsewhere.
fn is_pointer(object: &str) -> bool {
    let words: Vec<_> = object.split_whitespace().map(str::to_lowercase).collect();
    matches!(
        words.join(" ").as_str(),
        "so" | "so too" | "to" | "that" | "this" | "it" | "them" | "those" | "these"
    )
}

/// The event of one clause. `subject` is the "I" of an earlier clause when
/// this one has no subject of its own.
fn clause(tagger: &Tagger, subject: Option<Range<usize>>, part: Part<'_>) -> Option<Event> {
    if part.text.ends_with('?') || part.text.contains([',', ';', ':', '"', '“', '”']) {
        return None;
    }
    let body = part.text.trim_end_matches(['.', '!']).len();
    let mut words = Vec::new();
    words.extend(subject.map(|span| Token::new("I", span)));
    words.extend(
        part.slice(0..body)
            .words()
            .take(CLAUSE_WORDS.end() + 1)
            .map(|word| Token::new(word.text, word.span())),
    );
    let joins = |word: &Token| word.is("and") || word.is("but");
    if !CLAUSE_WORDS.contains(&words.len()) || words.iter().any(joins) {
        return None;
    }
    let mut tokens = contractions(words)?;
    if let Some(mark) = part.text[body..].chars().next_back() {
        let end = part.span().end;
        tokens.push(Token::new(mark, end - mark.len_utf8()..end));
    }
    let words: Vec<_> = tokens.iter().map(|token| token.text.as_str()).collect();
    let classes = classify(&words, &tagger.classes);
    match links(&words, &classes, &tagger.links)[..] {
        [link] => event(tagger, &tokens, &classes, link),
        _ => None,
    }
}

/// Split "I've" the way the model was trained. `None` for "Kim's" and "I'd",
/// which can mean two things.
fn contractions(words: Vec<Token>) -> Option<Vec<Token>> {
    let mut tokens = Vec::with_capacity(words.len());
    for word in words {
        let Some((stem, ending)) = word.text.rsplit_once(['\'', '’']) else {
            tokens.push(word);
            continue;
        };
        match ending.to_ascii_lowercase().as_str() {
            "s" | "d" => return None,
            "ve" | "m" | "re" => {
                let middle = word.span.start + stem.len();
                tokens.push(Token::new(stem, word.span.start..middle));
                let ending = format!("'{ending}");
                tokens.push(Token::new(ending, middle..word.span.end));
            }
            _ => tokens.push(word),
        }
    }
    Some(tokens)
}

/// The spans around `link`, or `None` when they are not clear enough.
fn event(tagger: &Tagger, tokens: &[Token], classes: &[usize], link: Link) -> Option<Event> {
    let (s, v, o) = (link.subject, link.verb, link.object);
    // "Kim is ready to give a lecture" does not say that she gave one.
    if v > s + 1 && tokens[v - 1].is("to") {
        return None;
    }
    let end = object_end(tokens, classes, o)?;
    let subject = match classes[s] {
        _ if tokens[s].is("i") => s,
        NAME | NOUN => phrase_start(classes, s),
        _ => return None,
    };
    let mut start = phrase_start(classes, o);
    if start > v + 1 && (classes[start - 1] == DETERMINER || is_article(&tokens[start - 1])) {
        start -= 1;
    }
    let mut particles = start;
    while particles > v + 1
        && (classes[particles - 1] == PREPOSITION || tokens[particles - 1].is("to"))
    {
        particles -= 1;
    }
    // In "bought tickets to Toronto" the preposition belongs to the object.
    if particles < start && classes[v + 1..particles].contains(&NOUN) {
        start = v + 1;
        particles = start;
    }
    let verb = tokens[v].text.to_lowercase();
    let after: String = tokens[particles..start]
        .iter()
        .map(|token| format!(" {}", token.text.to_lowercase()))
        .collect();
    let last = if after.is_empty() { v } else { start - 1 };
    Some(Event {
        subject: tokens[subject].span.start..tokens[s].span.end,
        verb: tokens[v].span.start..tokens[last].span.end,
        object: tokens[start].span.start..tokens[end].span.end,
        base: format!("{}{after}", tagger.base(&verb).unwrap_or(&verb)),
        phrase: format!("{verb}{after}"),
        passive: !verb.ends_with("ing") && tokens[s + 1..v].iter().any(is_form_of_be),
    })
}

fn is_article(token: &Token) -> bool {
    matches!(
        token.text.to_lowercase().as_str(),
        "a" | "an" | "the" | "my" | "your" | "his" | "her" | "our" | "their" | "its"
    )
}

fn is_form_of_be(token: &Token) -> bool {
    matches!(
        token.text.to_ascii_lowercase().as_str(),
        "am" | "is" | "are" | "was" | "were" | "been" | "'m" | "'re"
    )
}

/// Where the name, noun and adjectives that end at `i` begin.
fn phrase_start(classes: &[usize], i: usize) -> usize {
    let rest = classes[..i].iter().rev();
    i - rest
        .take_while(|class| matches!(**class, NAME | NOUN | ADJECTIVE))
        .count()
}

/// The last word of the object whose head is at `o`. `None` when the clause
/// has a second verb, or the head is not a noun.
fn object_end(tokens: &[Token], classes: &[usize], o: usize) -> Option<usize> {
    let verbs = classes.iter().filter(|class| **class == VERB).count();
    let is_activity = classes[o] == VERB && tokens[o].text.to_lowercase().ends_with("ing");
    if is_activity {
        return (verbs == 2).then(|| activity_end(tokens, classes, o))?;
    }
    if verbs != 1 || !matches!(classes[o], NAME | NOUN | ADJECTIVE) {
        return None;
    }
    if !tokens.get(o + 1).is_some_and(|token| token.is("of")) {
        return Some(o);
    }
    // "boxes of spare parts", up to the next verb or preposition.
    let mut end = o;
    for (i, class) in classes.iter().enumerate().skip(o + 2) {
        match *class {
            NAME | NOUN => end = i,
            ADJECTIVE => {}
            _ => break,
        }
    }
    Some(end)
}

/// The end of "making pottery", which has to end the sentence.
fn activity_end(tokens: &[Token], classes: &[usize], o: usize) -> Option<usize> {
    let more = classes[o + 1..]
        .iter()
        .take_while(|class| matches!(**class, NAME | NOUN | ADJECTIVE | DETERMINER))
        .count();
    let end = o + more;
    let ends_sentence = tokens[end + 1..]
        .iter()
        .all(|token| matches!(token.text.as_str(), "." | "!"));
    let is_whole = more == 0 || matches!(classes[end], NAME | NOUN);
    (ends_sentence && is_whole).then_some(end)
}

static COORDINATOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:,\s*|\s+)(?:and|but)\s+|;\s*").expect("a constant pattern")
});

/// The events of "I repaired a pump and calibrated the sensors". All clauses
/// have to be clear and about the speaker, or there are none.
fn split(tagger: &Tagger, sentence: Part<'_>) -> Option<Vec<Event>> {
    if sentence.text.len() > SPLIT_BYTES || sentence.words().count() > SPLIT_WORDS {
        return None;
    }
    let mut events: Vec<Event> = Vec::new();
    for (index, part) in clauses(sentence).enumerate() {
        if index == SPLIT_CLAUSES {
            return None;
        }
        let part = without_preface(tagger, part)?;
        let subject = if is_first_person(part.text) {
            None
        } else {
            let verb = part.words().next()?.text.to_lowercase();
            // Without an inflected verb this can be a list: "tea and coffee".
            let inflected = tagger.base(&verb).is_some_and(|base| base != verb);
            if !inflected || sentence.text.contains(';') {
                return None;
            }
            Some(events.last()?.subject.clone())
        };
        let event = clause(tagger, subject, part)?;
        if !is_first_person(&sentence.text[event.subject.start - sentence.at..]) {
            return None;
        }
        events.push(event);
    }
    Some(events)
}

fn clauses(sentence: Part<'_>) -> impl Iterator<Item = Part<'_>> {
    let joints = COORDINATOR.find_iter(sentence.text).map(|m| m.range());
    let end = sentence.text.len();
    let mut start = 0;
    joints.chain(std::iter::once(end..end)).map(move |joint| {
        let part = sentence.slice(start..joint.start).trim();
        start = joint.end;
        part
    })
}

/// Drop "Two days ago," and the like. Only before an "I" of its own, because
/// a longer introduction can change what the sentence says.
fn without_preface<'a>(tagger: &Tagger, part: Part<'a>) -> Option<Part<'a>> {
    if !part.text.contains(',') {
        return Some(part);
    }
    let speaker = part.words().find(|word| is_first_person(word.text))?;
    let start = speaker.at - part.at;
    let (intro, rest) = part.text.split_at(start);
    if start == 0 || !intro.contains(',') || rest.contains(',') {
        return None;
    }
    let words: Vec<_> = intro
        .trim_end()
        .trim_end_matches(',')
        .split_whitespace()
        .collect();
    let holds_a_clause = |class: &usize| matches!(*class, VERB | PRONOUN | AUXILIARY | CONJUNCTION);
    let is_short = (1..=PREFACE_WORDS).contains(&words.len());
    (is_short && !classify(&words, &tagger.classes).iter().any(holds_a_clause))
        .then(|| part.slice(start..part.text.len()))
}

fn is_first_person(text: &str) -> bool {
    let word = text.split_whitespace().next().map(str::to_ascii_lowercase);
    matches!(word.as_deref(), Some("i" | "i've" | "i’ve" | "i'm" | "i’m"))
}

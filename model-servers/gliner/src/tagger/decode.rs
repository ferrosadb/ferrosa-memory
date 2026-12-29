//! Word classes, and which words around a verb are its subject and object.
//!
//! Two averaged perceptrons, both greedy and with integer weights. The strings
//! hashed in [`class_features`] and [`link_features`] are part of the file
//! format: weights only fit the exact features they were trained with.
use std::collections::HashMap;

/// A row of scores per hashed feature. `N` is the number of answers.
pub(super) type Weights<const N: usize> = HashMap<u32, [i16; N]>;

/// Word classes. Class 0 is anything else, 8 an adverb and 10 punctuation.
pub(super) const CLASSES: usize = 12;
pub(super) const NAME: usize = 1;
pub(super) const VERB: usize = 2;
pub(super) const NOUN: usize = 3;
pub(super) const PRONOUN: usize = 4;
pub(super) const ADJECTIVE: usize = 5;
pub(super) const PREPOSITION: usize = 6;
pub(super) const AUXILIARY: usize = 7;
pub(super) const DETERMINER: usize = 9;
pub(super) const CONJUNCTION: usize = 11;

/// What a word is to a verb. Role 0 is nothing.
pub(super) const ROLES: usize = 5;
const SUBJECT: usize = 1;
const OBJECT: usize = 2;
const COMPLEMENT: usize = 3;
const OBLIQUE: usize = 4;

/// How many words away from its verb a subject or object can be.
const REACH: usize = 9;
const FEATURES: usize = 14;

/// Subject, verb and object as positions in the word list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Link {
    pub subject: usize,
    pub verb: usize,
    pub object: usize,
}

/// The feature every word and every pair has. Weights without it were made
/// for other features.
pub(super) fn bias() -> u32 {
    hash("bias")
}

/// 32-bit FNV-1a.
fn hash(feature: &str) -> u32 {
    feature.bytes().fold(2_166_136_261, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(16_777_619)
    })
}

/// The lowercase word at `i`, or `#` outside the sentence.
fn word(words: &[&str], i: Option<usize>) -> String {
    i.and_then(|i| words.get(i))
        .map_or_else(|| "#".into(), |word| word.to_lowercase())
}

/// The class at `i`, or [`CLASSES`] where there is none (yet).
fn class(classes: &[usize], i: Option<usize>) -> usize {
    i.and_then(|i| classes.get(i)).copied().unwrap_or(CLASSES)
}

/// `classes` holds the words before `i` only.
fn class_features(words: &[&str], classes: &[usize], i: usize) -> [u32; FEATURES] {
    let w = word(words, Some(i));
    let previous = word(words, i.checked_sub(1));
    let next = word(words, Some(i + 1));
    let a = class(classes, i.checked_sub(1));
    let b = class(classes, i.checked_sub(2));
    let capital = words[i].starts_with(char::is_uppercase);
    let last_three: String = w.chars().rev().take(3).collect();
    let last_two: String = last_three.chars().take(2).collect();
    let number = w.starts_with(char::is_numeric);
    [
        hash(&format!("w{w}")),
        hash(&format!("s{last_three}")),
        hash(&format!("e{last_two}")),
        hash(&format!("p{previous}")),
        hash(&format!("n{next}")),
        hash(&format!("t{a}")),
        hash(&format!("b{b}:{a}")),
        hash(&format!("c{capital}:{}", i == 0)),
        hash(&format!("C{capital}:{a}")),
        hash(&format!("x{a}:{last_two}")),
        hash(&format!("z{a}:{w}")),
        hash(&format!("u{a}:{next}")),
        hash(&format!("d{number}")),
        bias(),
    ]
}

/// How the word at `i` relates to the verb at `v`.
fn link_features(words: &[&str], classes: &[usize], v: usize, i: usize) -> [u32; FEATURES] {
    // Signed: a subject has a negative distance.
    let distance = if i < v {
        format!("-{}", v - i)
    } else {
        (i - v).to_string()
    };
    let between = &classes[i.min(v) + 1..i.max(v)];
    let mask = between.iter().fold(0_usize, |mask, c| mask | (1 << c));
    let a = classes[i];
    let previous = class(classes, i.checked_sub(1));
    let next = class(classes, Some(i + 1));
    let before = i < v;
    let w = word(words, Some(i));
    let verb = word(words, Some(v));
    [
        hash(&format!("offset{distance}")),
        hash(&format!("{before}:{a}:{distance}")),
        hash(&format!("t{before}:{a}")),
        hash(&format!("m{before}:{mask}")),
        hash(&format!("a{before}:{a}:{mask}")),
        hash(&format!("w{before}:{w}")),
        hash(&format!("v{before}:{verb}")),
        hash(&format!("p{before}:{previous}:{a}")),
        hash(&format!("n{before}:{a}:{next}")),
        hash(&format!("b{before}:{previous}:{a}:{next}")),
        hash(&format!("q{before}:{a}:{verb}")),
        hash(&format!("s{before}:{between:?}")),
        hash(&format!("f{before}:{}:{a}", class(classes, Some(v + 1)))),
        bias(),
    ]
}

/// The best answer and how far it is ahead of answer 0. The lowest number wins
/// a tie.
fn best<const N: usize>(weights: &Weights<N>, features: &[u32]) -> (usize, i32) {
    let mut scores = [0_i32; N];
    for row in features.iter().filter_map(|feature| weights.get(feature)) {
        for (score, weight) in scores.iter_mut().zip(row) {
            *score += i32::from(*weight);
        }
    }
    let answer = (1..N).fold(0, |best, k| if scores[k] > scores[best] { k } else { best });
    (answer, scores[answer] - scores[0])
}

/// The class of every word, left to right.
pub(super) fn classify(words: &[&str], weights: &Weights<CLASSES>) -> Vec<usize> {
    let mut classes = Vec::with_capacity(words.len());
    for i in 0..words.len() {
        classes.push(best(weights, &class_features(words, &classes, i)).0);
    }
    classes
}

/// At most one subject and one object for every verb that has both. A direct
/// object or complement is preferred to a noun behind a preposition.
pub(super) fn links(words: &[&str], classes: &[usize], weights: &Weights<ROLES>) -> Vec<Link> {
    let verbs = (0..words.len()).filter(|&v| classes[v] == VERB);
    verbs
        .filter_map(|v| {
            let mut subject = None;
            let mut object = None;
            let near = v.saturating_sub(REACH)..words.len().min(v + REACH + 1);
            for i in near.filter(|&i| i != v && can_be_linked(classes[i])) {
                let (role, lead) = best(weights, &link_features(words, classes, v, i));
                if role == SUBJECT && i < v && subject.is_none_or(|(most, _)| lead > most) {
                    subject = Some((lead, i));
                }
                if matches!(role, OBJECT | COMPLEMENT | OBLIQUE) && i > v {
                    let rank = (role != OBLIQUE, lead);
                    if object.is_none_or(|(most, _)| rank > most) {
                        object = Some((rank, i));
                    }
                }
            }
            Some(Link {
                subject: subject?.1,
                verb: v,
                object: object?.1,
            })
        })
        .collect()
}

fn can_be_linked(class: usize) -> bool {
    matches!(class, NAME | PRONOUN | NOUN | VERB | ADJECTIVE)
}

/// Weights that give `words` exactly these classes, and the word at `verb`
/// this subject and object.
#[cfg(test)]
pub(super) fn fitted(
    words: &[&str],
    classes: &[usize],
    link: Link,
) -> (Weights<CLASSES>, Weights<ROLES>) {
    let mut by_class = Weights::from([(bias(), [0; CLASSES])]);
    for (i, &class) in classes.iter().enumerate() {
        let mut row = [0; CLASSES];
        row[class] = 10;
        by_class.insert(class_features(words, &classes[..i], i)[0], row);
    }
    let mut by_role = Weights::from([(bias(), [0; ROLES])]);
    for (i, role) in [(link.subject, SUBJECT), (link.object, OBJECT)] {
        let mut row = [0; ROLES];
        row[role] = 10;
        by_role.insert(link_features(words, classes, link.verb, i)[0], row);
    }
    (by_class, by_role)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADVERB: usize = 8;

    #[test]
    fn features_are_hashed_with_fnv_1a() {
        assert_eq!(hash(""), 0x811c_9dc5);
        assert_eq!(hash("a"), 0xe40c_292c);
        assert_eq!(hash("foobar"), 0xbf9c_f968);
    }

    /// Changing a feature string makes every existing file useless.
    #[test]
    fn feature_strings_are_the_ones_files_were_trained_with() {
        let words = ["Zoë", "often", "Repairs", "old", "clocks"];
        let classes = [NAME, ADVERB, VERB, ADJECTIVE, NOUN];
        let expected = [
            "wrepairs",
            "ssri",
            "esr",
            "poften",
            "nold",
            "t8",
            "b1:8",
            "ctrue:false",
            "Ctrue:8",
            "x8:sr",
            "z8:repairs",
            "u8:old",
            "dfalse",
            "bias",
        ];
        assert_eq!(class_features(&words, &classes[..2], 2), expected.map(hash));

        let subject = [
            "offset-2",
            "true:1:-2",
            "ttrue:1",
            "mtrue:256",
            "atrue:1:256",
            "wtrue:zoë",
            "vtrue:repairs",
            "ptrue:12:1",
            "ntrue:1:8",
            "btrue:12:1:8",
            "qtrue:1:repairs",
            "strue:[8]",
            "ftrue:5:1",
            "bias",
        ];
        assert_eq!(link_features(&words, &classes, 2, 0), subject.map(hash));
        let object = link_features(&words, &classes, 2, 4);
        assert_eq!(object[0], hash("offset2"));
        assert_eq!(object[1], hash("false:3:2"));
        assert_eq!(object[11], hash("sfalse:[5]"));
    }

    #[test]
    fn the_lowest_answer_wins_a_tie() {
        let weights = Weights::from([(1, [0, 3, 3, 0, 0]), (2, [1, 0, 0, 0, 0])]);
        assert_eq!(best(&weights, &[1, 2, 99]), (1, 2));
        assert_eq!(best(&weights, &[99]), (0, 0));
    }

    #[test]
    fn a_verb_without_a_subject_or_object_has_no_link() {
        let words = ["Ada", "transmits", "pulses", "today"];
        let classes = [NAME, VERB, NOUN, NOUN];
        let link = Link {
            subject: 0,
            verb: 1,
            object: 2,
        };
        let (by_class, by_role) = fitted(&words, &classes, link);
        assert_eq!(classify(&words, &by_class), classes);
        assert_eq!(links(&words, &classes, &by_role), [link]);
        assert!(links(&words[1..], &classes[1..], &by_role).is_empty());
        assert!(links(&words[..2], &classes[..2], &by_role).is_empty());
    }
}

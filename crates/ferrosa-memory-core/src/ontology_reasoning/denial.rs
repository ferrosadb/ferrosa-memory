//! What a sentence such as "I didn't sell my lantern" takes back.
//!
//! Correct when a denial removes a claim that says the same thing in another
//! form of the verb ("sold my lantern"), and leaves other claims alone. The
//! comparison is made on words, not meaning. A denial also covers a claim
//! that stops earlier than it does, if it stops where a phrase ends: "sold my
//! lantern" for "did not sell my lantern last week", but not "bought a
//! guitar" for "did not buy a guitar case". When in doubt after that a claim
//! is dropped. The message stays searchable either way.
use super::*;

/// Most words of a denial that are compared.
const MAX_WORDS: usize = 12;

const DETERMINERS: [&str; 13] = [
    "a", "an", "the", "my", "our", "your", "his", "her", "its", "their", "any", "this", "that",
];

/// Words that begin a new phrase, so the thing named before them is complete.
/// "of" is not one: a box of chocolates is not a box.
#[rustfmt::skip]
const PHRASE_STARTS: [&str; 71] = [
    // Prepositions and conjunctions.
    "about", "after", "along", "and", "around", "as", "at", "because", "before", "behind",
    "beside", "but", "by", "despite", "during", "for", "from", "if", "in", "inside", "into",
    "near", "nor", "on", "onto", "or", "outside", "over", "since", "so", "than", "through", "to",
    "toward", "towards", "under", "when", "where", "which", "while", "who", "with", "within",
    "without",
    // When, where and how often.
    "again", "ago", "alone", "already", "anymore", "anywhere", "either", "ever", "here", "last",
    "next", "now", "once", "then", "there", "today", "together", "tomorrow", "tonight", "too",
    "twice", "yesterday", "yet",
    // Quantity that starts a noun phrase of its own.
    "all", "each", "every", "some",
];

/// What a thing was turned into: "did not paint the kitchen green" denies
/// that the kitchen was painted.
const COLOURS: [&str; 14] = [
    "beige", "black", "blue", "brown", "gold", "gray", "green", "grey", "orange", "pink", "purple",
    "red", "white", "yellow",
];

/// Things whose names look like adverbs.
const LY_NOUNS: [&str; 15] = [
    "ally",
    "anomaly",
    "assembly",
    "belly",
    "bully",
    "butterfly",
    "dolly",
    "family",
    "firefly",
    "jelly",
    "lily",
    "monopoly",
    "rally",
    "reply",
    "supply",
];

/// Whether what is said before `word` is complete without it.
fn starts_phrase(word: &str) -> bool {
    PHRASE_STARTS.contains(&word)
        || COLOURS.contains(&word)
        || (word.len() > 4 && word.ends_with("ly") && !LY_NOUNS.contains(&word))
        || word.ends_with("self")
        || word.ends_with("selves")
}

/// Past forms that the regular endings do not explain, with their base form.
#[rustfmt::skip]
const IRREGULAR: &[(&str, &str)] = &[
    ("agreed", "agree"), ("ate", "eat"), ("became", "become"), ("began", "begin"),
    ("begun", "begin"), ("bent", "bend"), ("blew", "blow"), ("borne", "bear"),
    ("bought", "buy"), ("bred", "breed"), ("broke", "break"), ("broken", "break"),
    ("brought", "bring"), ("built", "build"), ("burnt", "burn"), ("came", "come"),
    ("caught", "catch"), ("chose", "choose"), ("chosen", "choose"), ("dealt", "deal"),
    ("did", "do"), ("done", "do"), ("dove", "dive"), ("drank", "drink"),
    ("drawn", "draw"), ("drew", "draw"), ("driven", "drive"), ("drove", "drive"),
    ("dug", "dig"), ("eaten", "eat"), ("fallen", "fall"), ("fed", "feed"),
    ("fell", "fall"), ("felt", "feel"), ("flew", "fly"), ("flown", "fly"),
    ("forgot", "forget"), ("forgotten", "forget"), ("fought", "fight"), ("found", "find"),
    ("freed", "free"), ("froze", "freeze"), ("frozen", "freeze"), ("gave", "give"),
    ("given", "give"), ("gone", "go"), ("got", "get"), ("gotten", "get"),
    ("grew", "grow"), ("grown", "grow"), ("had", "have"), ("has", "have"),
    ("heard", "hear"), ("held", "hold"), ("hidden", "hide"), ("hid", "hide"),
    ("hung", "hang"), ("kept", "keep"), ("knew", "know"), ("known", "know"),
    ("laid", "lay"), ("led", "lead"), ("left", "leave"), ("lent", "lend"),
    ("lit", "light"), ("lost", "lose"), ("made", "make"), ("meant", "mean"),
    ("met", "meet"), ("paid", "pay"), ("ran", "run"), ("rang", "ring"),
    ("ridden", "ride"), ("risen", "rise"), ("rode", "ride"), ("rose", "rise"),
    ("said", "say"), ("sang", "sing"), ("sat", "sit"), ("saw", "see"),
    ("seen", "see"), ("sent", "send"), ("shaken", "shake"), ("shone", "shine"),
    ("shook", "shake"), ("shot", "shoot"), ("shown", "show"), ("slept", "sleep"),
    ("sold", "sell"), ("sought", "seek"), ("spent", "spend"), ("spoke", "speak"),
    ("spoken", "speak"), ("spun", "spin"), ("stole", "steal"), ("stolen", "steal"),
    ("stood", "stand"), ("stuck", "stick"), ("sung", "sing"), ("swam", "swim"),
    ("swept", "sweep"), ("swore", "swear"), ("swum", "swim"), ("taken", "take"),
    ("taught", "teach"), ("thought", "think"), ("threw", "throw"), ("thrown", "throw"),
    ("told", "tell"), ("took", "take"), ("tore", "tear"), ("torn", "tear"),
    ("understood", "understand"), ("went", "go"), ("woke", "wake"), ("woken", "wake"),
    ("won", "win"), ("wore", "wear"), ("worn", "wear"), ("written", "write"),
    ("wrote", "write"),
];

/// One key for every form of a verb, and whether `word` is a past form. The
/// key need not be a word: "bake" and "baked" both give "bak".
fn verb(word: &str) -> (String, bool) {
    let known = IRREGULAR.iter().find(|(form, _)| *form == word);
    let base = known.map_or(word, |(_, base)| base);
    let mut past = known.is_some() && word != "has";
    let long = base.len() > 4;
    let ending = |end: &str| base.strip_suffix(end).filter(|_| known.is_none());
    let stem = if let Some(stem) = ending("ied").filter(|_| long) {
        past = true;
        format!("{stem}y")
    } else if let Some(stem) = ending("ies").filter(|_| long) {
        format!("{stem}y")
    } else if let Some(stem) = ending("ed").filter(|stem| !stem.ends_with('e') && stem.len() > 1) {
        past = true;
        stem.to_owned()
    } else if let Some(stem) = ending("s").filter(|stem| !stem.ends_with(['s', 'u'])) {
        stem.to_owned()
    } else {
        base.to_owned()
    };
    // "stopped" and "stop", "missed" and "miss", "baked" and "bake".
    let mut key = stem.trim_end_matches('e').to_owned();
    let mut last = key.chars().rev();
    if let (Some(a), Some(b)) = (last.next(), last.next())
        && a == b
    {
        key.pop();
    }
    (key, past)
}

/// The words of a statement after its subject, in a form that two ways of
/// saying the same thing share. The first word is the verb.
#[derive(Default)]
struct Statement {
    words: Vec<String>,
    past: bool,
    /// How many of the words make a statement of their own.
    ends: Vec<usize>,
}

fn statement(text: &str) -> Statement {
    let plain = text.replace('_', " ");
    let mut said = Statement::default();
    // Punctuation or a determiner came before the next word.
    let mut starts = false;
    for raw in plain.split_whitespace() {
        let word = raw
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase();
        if word.is_empty() || (!said.words.is_empty() && DETERMINERS.contains(&word.as_str())) {
            starts = true;
            continue;
        }
        if said.words.is_empty() {
            let (key, past) = verb(&word);
            said.past = past;
            said.words.push(key);
        } else {
            if starts || starts_phrase(&word) {
                said.ends.push(said.words.len());
            }
            said.words.push(word);
        }
        starts = raw.ends_with([',', ';', ':', ')']);
    }
    said.ends.push(said.words.len());
    said
}

fn phrase(subject: &str, words: &[String], past: bool) -> RelationKey {
    let tense = if past { "past" } else { "" };
    (subject.to_owned(), tense.into(), words.join(" "))
}

/// What a claim is compared by when its relation has no opposite direction.
pub(super) fn claim((subject, predicate, object): &RelationKey) -> RelationKey {
    let said = statement(&format!("{predicate} {object}"));
    phrase(subject, &said.words, said.past)
}

/// The statement `words` makes in each tense that a denial takes back.
fn tenses(subject: &str, words: &[String], past: bool) -> impl Iterator<Item = RelationKey> {
    let tenses = if past { &[false, true][..] } else { &[false] };
    tenses.iter().map(move |t| phrase(subject, words, *t))
}

/// Everything the denial of `key` takes back, as claims compare themselves.
/// `past` is false for "I do not own a bike", which leaves "I owned a bike".
pub(super) fn covered(key: &RelationKey, past: bool) -> BTreeSet<RelationKey> {
    let (subject, predicate, object) = key;
    let mut found = BTreeSet::from([registry::identity(key)]);
    let Statement {
        words: denied,
        ends,
        ..
    } = statement(&format!("{predicate} {object}"));
    let ends = ends.into_iter().filter(|end| (2..=MAX_WORDS).contains(end));
    let ends: Vec<usize> = ends.collect();
    for &end in &ends {
        found.extend(tenses(subject, &denied[..end], past));
    }
    // The same relation under the names the registry has for it.
    for (name, definition) in registry::definitions() {
        let Some(used) = (definition.forms.iter())
            .map(|form| statement(form).words)
            .find(|form| denied.len() > form.len() && denied.starts_with(form))
        else {
            continue;
        };
        let name_words = statement(name).words;
        for &end in ends.iter().filter(|end| **end > used.len()) {
            let object = &denied[used.len()..end];
            let named = [&name_words, object].concat();
            found.extend(tenses(subject, &named, past));
            let key = (subject.clone(), name.clone(), object.join(" "));
            found.insert(registry::identity(&key));
        }
    }
    found
}

/// The denials in `text`, whose "I" is `speaker`.
pub(super) fn read(p: &Profile, text: &str, speaker: &str) -> Vec<Value> {
    const MARKERS: [(&str, bool); 7] = [
        (" does not ", false),
        (" do not ", false),
        (" did not ", true),
        (" have not ", true),
        (" has not ", true),
        (" had not ", true),
        (" never ", true),
    ];
    let mut rows = Vec::new();
    for clause in text.split_inclusive(['.', '!', '?', '\n']) {
        let lower = norm(clause)
            .replace('\u{2019}', "'")
            .replace("n't ", " not ");
        // A question denies nothing.
        if lower.ends_with('?') {
            continue;
        }
        let Some((subject, rest, past)) = MARKERS.iter().find_map(|(marker, past)| {
            let (subject, rest) = lower.split_once(marker)?;
            Some((subject, rest, *past))
        }) else {
            continue;
        };
        let rest = rest.trim_end_matches(['.', '!', ' ']);
        let Some((verb, object)) = denied(rest).and_then(|said| said.split_once(' ')) else {
            continue;
        };
        // After an auxiliary the verb is in base form, which may be missing
        // as a surface form in a corpus-scoped model.
        let predicate = match p.forms.get(verb).map(Vec::as_slice) {
            Some([root]) => root.as_str(),
            _ => verb,
        };
        rows.push(serde_json::json!({
            "subject": denier(subject, speaker), "predicate": predicate,
            "object": object.trim(), "denied": true, "past": past,
        }));
    }
    rows
}

/// What is denied by `words`, which follow the "not", from its verb on.
/// `None` when they say that it did happen: "did not only borrow a ladder",
/// "did not visit Lisbon until May".
fn denied(mut words: &str) -> Option<&str> {
    if words
        .split(' ')
        .any(|word| matches!(word.trim_end_matches(','), "until" | "till"))
    {
        return None;
    }
    while let Some((first, rest)) = words.split_once(' ')
        && (first.ends_with("ly") || matches!(first, "even" | "ever" | "just" | "yet"))
    {
        if matches!(
            first,
            "only" | "just" | "merely" | "simply" | "solely" | "purely"
        ) {
            return None;
        }
        words = rest;
    }
    Some(words)
}

/// Who denies it: "well, i" and "but i" are the speaker, "my sister and i"
/// is not the speaker alone.
fn denier<'a>(subject: &'a str, speaker: &'a str) -> &'a str {
    let last = subject
        .rsplit([',', ';', ':'])
        .next()
        .unwrap_or(subject)
        .trim();
    let own = last
        .strip_prefix("but ")
        .or_else(|| last.strip_prefix("and "))
        .or_else(|| last.strip_prefix("so "))
        .unwrap_or(last);
    if own == "i" { speaker } else { last }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_of_one_verb_share_a_key() {
        for forms in [
            ["sell", "sold", "sells"],
            ["buy", "bought", "buys"],
            ["repair", "repaired", "repairs"],
            ["bake", "baked", "bakes"],
            ["stop", "stopped", "stops"],
            ["miss", "missed", "misses"],
            ["carry", "carried", "carries"],
            ["watch", "watched", "watches"],
            ["need", "needed", "needs"],
            ["agree", "agreed", "agrees"],
            ["focus", "focused", "focuses"],
            ["go", "went", "goes"],
        ] {
            let [base, past, third] = forms.map(verb);
            assert_eq!((&base.0, &base.0), (&past.0, &third.0), "{forms:?}");
            assert_eq!([base.1, past.1, third.1], [false, true, false], "{forms:?}");
        }
    }

    /// Whether `denial`, said by Ana, takes back "Ana `predicate` `object`".
    fn takes_back(denial: &str, predicate: &str, object: &str) -> bool {
        let claim = |verb: &str, object: &str| {
            let row = Value::Null;
            let key = ("ana".into(), verb.into(), object_label(&row, object));
            registry::identity(&key)
        };
        read(&Profile::default(), denial, "ana").iter().any(|row| {
            let word = |name: &str| row[name].as_str().unwrap().to_owned();
            let key = (word("subject"), word("predicate"), word("object"));
            covered(&key, row["past"] == true).contains(&claim(predicate, object))
        })
    }

    #[test]
    fn ordinary_denials_take_back_the_claim() {
        for (denial, verb, object) in [
            ("I did not sell my lantern.", "sold", "my lantern"),
            ("I didn't repair the gazebo.", "repaired", "the gazebo"),
            (
                "I didn\u{2019}t repair the gazebo!",
                "repaired",
                "the gazebo",
            ),
            ("I did not buy a saddle.", "bought", "a saddle"),
            ("I did not buy a saddle.", "purchased", "a saddle"),
            ("I did not adopt a grey parrot.", "adopted", "a grey parrot"),
            (
                "I did not paint the kitchen green.",
                "painted",
                "the kitchen",
            ),
            (
                "Well, I didn't actually sell my lantern yet.",
                "sold",
                "my lantern",
            ),
            ("I haven't sold my lantern", "sold", "my lantern"),
            ("I never sold my lantern.", "sold", "my lantern"),
            ("I did not sign up for a class.", "signed up for", "a class"),
            ("I don't own a bike.", "own", "a bike"),
            ("I don't own a bike.", "owns", "a bike"),
            ("I did not visit Paris.", "visited", "Paris"),
            ("I did not sell my lantern last week.", "sold", "my lantern"),
            (
                "I did not sell my lantern, I lent it.",
                "sold",
                "my lantern",
            ),
            (
                "I did not buy a saddle for my pony.",
                "purchased",
                "a saddle",
            ),
            ("I did not lend Ana the ladder.", "lent", "Ana"),
            // Said of one day, but nothing else says that it was another.
            (
                "I did not sharpen a chisel yesterday.",
                "sharpened",
                "a chisel",
            ),
        ] {
            assert!(
                takes_back(denial, verb, object),
                "{denial} / {verb} {object}"
            );
        }
    }

    #[test]
    fn other_claims_stay() {
        for (denial, verb, object) in [
            ("I did not sell my lantern.", "sold", "my boat"),
            ("I did not sell my lantern.", "bought", "my lantern"),
            ("I don't own a bike.", "owned", "a bike"),
            (
                "My sister and I did not sell my lantern.",
                "sold",
                "my lantern",
            ),
            (
                "Did you know I did not sell my lantern?",
                "sold",
                "my lantern",
            ),
            (
                "I did not paint the kitchen.",
                "painted",
                "the kitchen green",
            ),
            // Part of a thing's name is not the thing.
            ("I did not purchase a guitar case.", "purchased", "a guitar"),
            ("I did not purchase a guitar case.", "bought", "a guitar"),
            ("I did not repair the clock tower.", "repaired", "the clock"),
            ("I never watered the plant pot.", "watered", "the plant"),
            ("I did not eat a box of chocolates.", "ate", "a box"),
            ("I did not call the family doctor.", "called", "the family"),
            // These say that it happened.
            ("I did not visit Lisbon until May.", "visited", "Lisbon"),
            ("I didn't only borrow a ladder.", "borrowed", "a ladder"),
            ("I did not just sell my lantern.", "sold", "my lantern"),
        ] {
            assert!(
                !takes_back(denial, verb, object),
                "{denial} / {verb} {object}"
            );
        }
    }
}

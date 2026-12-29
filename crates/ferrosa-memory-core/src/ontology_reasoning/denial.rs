//! What a sentence such as "I didn't sell my lantern" takes back.
//!
//! Correct when a denial removes a claim that says the same thing in another
//! form of the verb ("sold my lantern"), and leaves other claims alone. The
//! comparison is made on words, not meaning: a denial also covers a claim
//! that stops earlier than it does ("sold my lantern" for "did not sell my
//! lantern last week"). When in doubt a claim is dropped. The message stays
//! searchable either way.
use super::*;

/// Most words of a denial that are compared.
const MAX_WORDS: usize = 12;

const DETERMINERS: [&str; 13] = [
    "a", "an", "the", "my", "our", "your", "his", "her", "its", "their", "any", "this", "that",
];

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
fn words(text: &str) -> (Vec<String>, bool) {
    let plain = text.replace('_', " ");
    let mut all = plain
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty());
    let Some(first) = all.next() else {
        return (Vec::new(), false);
    };
    let (key, past) = verb(&first.to_lowercase());
    let rest = all
        .map(str::to_lowercase)
        .filter(|w| !DETERMINERS.contains(&w.as_str()));
    (std::iter::once(key).chain(rest).collect(), past)
}

fn phrase(subject: &str, words: &[String], past: bool) -> RelationKey {
    let tense = if past { "past" } else { "" };
    (subject.to_owned(), tense.into(), words.join(" "))
}

/// What a claim is compared by when its relation has no opposite direction.
pub(super) fn claim((subject, predicate, object): &RelationKey) -> RelationKey {
    let (words, past) = words(&format!("{predicate} {object}"));
    phrase(subject, &words, past)
}

/// The statement `words` makes, and each one that stops earlier.
fn shortened(subject: &str, words: &[String], past: bool) -> impl Iterator<Item = RelationKey> {
    let tenses = if past { &[false, true][..] } else { &[false] };
    (2..=words.len()).flat_map(move |end| {
        tenses
            .iter()
            .map(move |t| phrase(subject, &words[..end], *t))
    })
}

/// Everything the denial of `key` takes back, as claims compare themselves.
/// `past` is false for "I do not own a bike", which leaves "I owned a bike".
pub(super) fn covered(key: &RelationKey, past: bool) -> BTreeSet<RelationKey> {
    let (subject, predicate, object) = key;
    let mut found = BTreeSet::from([registry::identity(key)]);
    let (mut denied, _) = words(&format!("{predicate} {object}"));
    denied.truncate(MAX_WORDS);
    found.extend(shortened(subject, &denied, past));
    // The same relation under the names the registry has for it.
    for (name, definition) in registry::definitions() {
        let Some(used) = (definition.forms.iter())
            .map(|form| words(form).0)
            .find(|form| denied.len() > form.len() && denied.starts_with(form))
        else {
            continue;
        };
        let rest = &denied[used.len()..];
        let mut named = words(name).0;
        named.extend_from_slice(rest);
        found.extend(shortened(subject, &named, past));
        for end in 1..=rest.len() {
            let object = rest[..end].join(" ");
            found.insert(registry::identity(&(subject.clone(), name.clone(), object)));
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
        let Some((verb, object)) = after_adverbs(rest).split_once(' ') else {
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

fn after_adverbs(mut words: &str) -> &str {
    while let Some((first, rest)) = words.split_once(' ')
        && (first.ends_with("ly") || matches!(first, "even" | "ever" | "yet"))
    {
        words = rest;
    }
    words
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
        ] {
            assert!(
                !takes_back(denial, verb, object),
                "{denial} / {verb} {object}"
            );
        }
    }
}

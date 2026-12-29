//! What the tagger finds, and what it leaves alone.
use crate::lexicon;
use gliner_server::extract::{Filler, Relation, Source};
use gliner_server::tagger::{ACTION, Tagger};
use serde_json::{Value, json};

fn tagger(weights: &Value) -> Tagger {
    let (file, sha256) = lexicon::file(weights);
    Tagger::open(file.path(), &sha256).unwrap()
}

fn relation(name: &str, roles: &[&str]) -> Relation {
    Relation {
        name: name.into(),
        roles: roles.iter().map(|role| (*role).to_owned()).collect(),
    }
}

/// Every relation found, as `role text|role text`, checked against `text`.
fn ask(tagger: &Tagger, text: &str, relation: Relation) -> Vec<Vec<String>> {
    let roles = relation.roles.clone();
    let mut fillers = Vec::new();
    tagger.extend(text, &[relation], &[], &mut fillers);
    for (i, f) in fillers.iter().enumerate() {
        assert_eq!(text.get(f.start..f.end), Some(f.text.as_str()));
        assert_eq!((f.slot, f.score), (i / roles.len(), 1.0));
        assert_eq!(f.source, Source::Tagger);
    }
    let texts: Vec<_> = fillers.into_iter().map(|f| f.text).collect();
    texts.chunks(roles.len()).map(<[_]>::to_vec).collect()
}

fn actions(text: &str) -> Vec<Vec<String>> {
    ask(
        &tagger(&lexicon::weights()),
        text,
        relation("action", &ACTION),
    )
}

fn pairs(name: &str, text: &str) -> Vec<Vec<String>> {
    ask(
        &tagger(&lexicon::weights()),
        text,
        relation(name, &["head", "tail"]),
    )
}

#[test]
fn an_action_has_the_words_of_the_text() {
    for (text, expected) in [
        (
            "I repaired the old bike.",
            ["I", "repaired", "the old bike"],
        ),
        // "ë", "ó" and the curly apostrophe take more than one byte.
        ("Zoë: I’ve often repaired bike!", ["I", "repaired", "bike"]),
        ("Zoë moved to Kraków", ["Zoë", "moved to", "Kraków"]),
        (
            "I signed  up for\ta class.",
            ["I", "signed  up for", "a class"],
        ),
        (
            "Kim moved back to Kraków.",
            ["Kim", "moved back to", "Kraków"],
        ),
        (
            "I bought tickets to Kraków.",
            ["I", "bought", "tickets to Kraków"],
        ),
        (
            "Kim repaired boxes of spare parts.",
            ["Kim", "repaired", "boxes of spare parts"],
        ),
        ("I enjoy making pottery.", ["I", "enjoy", "making pottery"]),
    ] {
        assert_eq!(actions(text), [expected], "{text}");
    }
}

#[test]
fn clauses_joined_by_and_keep_their_speaker() {
    let text = "Kim: Two days ago, I repaired a pump and calibrated the sensors. I own a bike.";
    assert_eq!(
        actions(text),
        [
            ["I", "repaired", "a pump"],
            ["I", "calibrated", "the sensors"],
            ["I", "own", "a bike"],
        ]
    );
    for text in [
        "I bought tea and coffee.",
        "I repaired a pump; calibrated the sensors.",
        "I repaired a pump and Kim calibrated the sensors.",
        "Kim repaired a pump and calibrated the sensors.",
        "I often Kim repaired a pump and calibrated the sensors.",
        "She often read, I repaired a pump and calibrated the sensors.",
    ] {
        assert!(actions(text).is_empty(), "{text}");
    }
}

#[test]
fn what_is_not_stated_is_left_out() {
    for text in [
        "",
        "I repaired it.",
        "I repaired this.",
        "She repaired a pump.",
        "I repaired a pump?",
        "I never repaired a pump.",
        "I didn’t repaired a pump and calibrated the sensors.",
        "I'd repaired a pump.",
        "Kim's repaired a pump.",
        "If I repaired a pump, I bought coffee.",
        "Kim has to give a lecture.",
        "Kim said: I repaired a pump: twice.",
        "“I repaired a pump.”",
        "Not true: I repaired a pump.",
    ] {
        assert!(actions(text).is_empty(), "{text}");
    }
}

#[test]
fn a_pair_is_found_by_the_name_of_its_verb() {
    for (name, text) in [
        ("owns", "I own a bike."),
        ("own", "I own a bike."),
        ("repaired", "I repaired a bike."),
        ("Repair", "I repaired a bike."),
    ] {
        assert_eq!(pairs(name, text), [["I", "a bike"]], "{name}");
    }
    assert_eq!(
        pairs("signed_up_for", "I signed up for a class."),
        [["I", "a class"]]
    );
    let text = "I repaired a bike.";
    for name in [
        "owns",
        "repairing",
        "repaired for",
        "calibrated",
        "related to",
        " ",
    ] {
        assert!(pairs(name, text).is_empty(), "{name}");
    }
    // "repaired" does not ask for what Kim keeps doing.
    assert!(pairs("repaired", "Kim repairs a bike.").is_empty());
    assert_eq!(pairs("repair", "Kim repairs a bike."), [["Kim", "a bike"]]);

    // Swapped roles name the same spans, and other roles are not known.
    let tagger = tagger(&lexicon::weights());
    let mut fillers: Vec<Filler> = Vec::new();
    tagger.extend(
        text,
        &[relation("repaired", &["tail", "head"])],
        &[],
        &mut fillers,
    );
    let found: Vec<_> = fillers.iter().map(|f| (&*f.role, &*f.text)).collect();
    assert_eq!(found, [("head", "I"), ("tail", "a bike")]);
    assert!(ask(&tagger, text, relation("repaired", &["who", "what"])).is_empty());
}

#[test]
fn the_passive_is_not_an_action_of_its_subject() {
    assert!(actions("Kim was offered a job.").is_empty());
    assert!(pairs("offered", "Kim was offered a job.").is_empty());
    let managed = "Kim was managed by Lee.";
    assert!(actions(managed).is_empty());
    assert!(pairs("manages", managed).is_empty());
    assert_eq!(pairs("managed_by", managed), [["Kim", "Lee"]]);
}

#[test]
fn without_verb_forms_only_the_words_of_the_text_count() {
    let mut weights = lexicon::weights();
    weights.as_object_mut().unwrap().remove("forms");
    let tagger = tagger(&weights);
    let pair = |name| relation(name, &["head", "tail"]);
    let text = "I repaired a bike.";
    assert_eq!(ask(&tagger, text, pair("repaired")).len(), 1);
    assert!(ask(&tagger, text, pair("repair")).is_empty());
    let joined = "I repaired a pump and calibrated the sensors.";
    assert!(ask(&tagger, joined, relation("action", &ACTION)).is_empty());
}

#[test]
fn a_file_that_does_not_fit_is_refused_by_name() {
    let opened = |weights: &Value| {
        let (file, sha256) = lexicon::file(weights);
        let error = format!("{:#}", Tagger::open(file.path(), &sha256).unwrap_err());
        assert!(error.contains(file.path().to_str().unwrap()), "{error}");
        error
    };
    let good = lexicon::weights();
    let with = |key: &str, value: Value| {
        let mut weights = good.clone();
        weights[key] = value;
        weights
    };
    assert!(opened(&with("pos", json!({}))).contains("something else"));
    assert!(opened(&with("arcs", good["pos"].clone())).contains("line 1"));
    assert!(opened(&with("pos", good["arcs"].clone())).contains("length 5"));
    assert!(opened(&with("arcs", json!({"x": [0, 0, 0, 0, 0]}))).contains("line 1"));
    assert!(opened(&with("forms", json!({"Owns": ["own"]}))).contains("\"Owns\""));
    assert!(opened(&with("forms", json!({"owns": []}))).contains("\"owns\""));
    assert!(opened(&with("version", json!("1"))).contains("version"));

    let (file, _) = lexicon::file(&good);
    let error = Tagger::open(file.path(), &"0".repeat(64)).unwrap_err();
    assert!(format!("{error:#}").contains("damaged"), "{error:#}");
    let missing = Tagger::open("/nonexistent/tagger.json".as_ref(), "").unwrap_err();
    assert!(format!("{missing:#}").contains("/nonexistent/tagger.json"));
}

//! Every tool that a reply or a prompt tells an agent to use is one the agent
//! can see.
//!
//! Tools have an internal name, which old clients may still send, and the name
//! the catalog shows. A client offers its agent the second only, so a hint with
//! the first names a tool that does not exist there. The hints are spread over
//! many handlers, and reaching each at run time would miss the next one added,
//! so this reads the text of the sources that build replies.

use super::*;
use std::collections::BTreeSet;

const SOURCES: &[(&str, &str)] = &[
    ("context_lookup.rs", include_str!("../context_lookup.rs")),
    ("conversation.rs", include_str!("../conversation.rs")),
    ("dispatch.rs", include_str!("../dispatch.rs")),
    ("forget.rs", include_str!("../forget.rs")),
    ("hybrid_search.rs", include_str!("../hybrid_search.rs")),
    (
        "recursive_explore.rs",
        include_str!("../recursive_explore.rs"),
    ),
    ("session_task.rs", include_str!("../session_task.rs")),
    ("skill.rs", include_str!("../skill.rs")),
    ("smart_ingest.rs", include_str!("../smart_ingest.rs")),
    ("stats_health.rs", include_str!("../stats_health.rs")),
];

/// Words that make the next one a tool to call, whether or not it exists.
const ORDERS: &[&str] = &["call", "run", "try", "use"];

/// Words that also come before the name of a tool, and before other names.
const LEADS: &[&str] = &[
    "after",
    "from",
    "future",
    "or",
    "successful",
    "then",
    "with",
];

/// The source without its comments and its main test module, with string
/// literals that continue over several lines joined.
fn shipped_text(source: &str) -> String {
    let end = source.find("\nmod tests {").unwrap_or(source.len());
    source[..end]
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .map(|line| line.strip_suffix('\\').unwrap_or(line))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The words of `text` in the position of a tool's name: after one of the words
/// above, and between "the" and "tool".
fn named_tools(text: &str) -> BTreeSet<&str> {
    let bare = |word: &'_ str| -> String {
        word.trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase()
    };
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut named = BTreeSet::new();
    for (i, word) in words.iter().enumerate().skip(1) {
        // `name`, a name at the end of a sentence, or a name before a comma.
        let name = word.trim_matches(|c: char| "`.,;:)\"'".contains(c));
        let is_name = |c: char| c.is_ascii_lowercase() || c == '_';
        if name.is_empty() || !name.chars().all(is_name) {
            continue;
        }
        let before = bare(words[i - 1]);
        let registered = registry::tools().contains(name);
        let after_verb = if name.contains('_') {
            ORDERS.contains(&before.as_str()) || (registered && LEADS.contains(&before.as_str()))
        } else {
            // A one-word name is mostly the plain word.
            registered && before == "call"
        };
        let the_tool = before == "the" && words.get(i + 1).is_some_and(|w| bare(w) == "tool");
        if after_verb || the_tool {
            named.insert(name);
        }
    }
    named
}

#[test]
fn every_tool_named_in_a_hint_is_in_the_public_catalog() {
    let session = SessionState::default();
    let catalog = tool_definitions(&session.entity_types);
    let public: BTreeSet<&str> = catalog.iter().map(|tool| tool.name.as_str()).collect();
    let mut unknown = Vec::new();
    for (file, source) in SOURCES {
        let text = shipped_text(source);
        for name in named_tools(&text) {
            if !public.contains(name) {
                unknown.push(format!("{file}: {name}"));
            }
        }
    }
    assert!(
        unknown.is_empty(),
        "hints name tools that are not in the catalog:\n{}",
        unknown.join("\n")
    );
}

/// Every text under a `description` key of a tool's input schema.
fn descriptions<'a>(schema: &'a Value, found: &mut Vec<&'a str>) {
    match schema {
        Value::Object(map) => {
            for (key, value) in map {
                match value.as_str() {
                    Some(text) if key == "description" => found.push(text),
                    _ => descriptions(value, found),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| descriptions(item, found)),
        _ => {}
    }
}

/// The same for what is read as a whole: the catalog itself, the guide an agent
/// is given and the README. Any mention of an internal name counts.
#[test]
fn the_catalog_and_the_guides_use_the_public_names() {
    let session = SessionState::default();
    let catalog = tool_definitions(&session.entity_types);
    let public: BTreeSet<&str> = catalog.iter().map(|tool| tool.name.as_str()).collect();
    let mut texts = vec![
        (
            "MEMORY_GUIDE.md",
            include_str!("../../../../MEMORY_GUIDE.md"),
        ),
        ("README.md", include_str!("../../../../README.md")),
    ];
    for tool in &catalog {
        let mut found = vec![tool.description.as_str()];
        descriptions(&tool.input_schema, &mut found);
        texts.extend(found.into_iter().map(|text| (tool.name.as_str(), text)));
    }
    let mut internal = BTreeSet::new();
    for (place, text) in texts {
        for word in text.split(|c: char| !c.is_ascii_lowercase() && c != '_') {
            if word.contains('_') && registry::tools().contains(word) && !public.contains(word) {
                internal.insert(format!("{place}: {word}"));
            }
        }
    }
    assert!(
        internal.is_empty(),
        "internal names of tools: {internal:#?}"
    );
}

/// The check above is worth something only while it finds the names.
#[test]
fn the_names_of_tools_are_found_in_hints() {
    let text = "Use create_edge for links, or run_consolidation. Call `configure`; \
                the edge tool, record it with memo_store. Use edges for the edge, \
                with forget_token. Use gone_tool.";
    let expected = BTreeSet::from([
        "create_edge",
        "run_consolidation",
        "configure",
        "edge",
        "gone_tool",
        "memo_store",
    ]);
    assert_eq!(named_tools(text), expected);
}

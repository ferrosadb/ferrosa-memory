//! Module: What a rule can be built out of, discovered from the engine itself.
//! Correctness: Correct when a block is offered only if this build's parser
//! actually accepts what it compiles to, when a composition round-trips to the
//! text it produced, and when an unknown block is refused rather than guessed.
//! Last revised: 2026-09-13
//! Last changed: Uses verified ontology terms as the rule palette and compiler vocabulary.
//!
//! # Why the palette is probed and not written down
//!
//! The rule language is growing — negation has landed, aggregates are in
//! flight, and more operators follow. A palette listed by hand goes stale the
//! day the next one merges, and the failure is silent in the worst direction:
//! a block offered for an operator this build cannot parse produces a rule the
//! server then rejects, with the person told their sentence was wrong when it
//! was the palette that was.
//!
//! So each block carries a **probe** — a rule using that operator and nothing
//! else new — and the block is advertised only if [`crate::datalog::parse_rule`]
//! accepts it here. One source of truth, and it is the parser.
//!
//! # Why the client posts a tree and never syntax
//!
//! The client has no grammar (D1). It arranges named blocks and fills slots;
//! the server turns that into text. A client that generated
//! a predicate would know the grammar as of the day it shipped, which is the
//! thing this design exists to avoid.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Where a block can sit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Slot {
    /// A condition. "Anything that is…"
    When,
    /// A conclusion. "…classify as"
    Then,
}

/// What kind of value fills a block's hole.
///
/// Typed so the app can offer real choices for ontology terms while retaining a
/// text field for user-owned tag values. Filesystem folders and DIKW tiers are
/// backend concerns, not the user's organizing vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fill {
    /// A user-owned tag value.
    Tag,
    /// A class or type from the server's ontology catalog.
    Class,
    /// A relationship/property from the server's ontology catalog.
    Relation,
    /// Any term from the server's ontology catalog.
    Vocabulary,
    /// Free text, when nothing narrower is true.
    Text,
    /// A number used by a comparison block.
    Number,
    /// One of the memory state predicates this build exposes.
    State,
}

/// One thing a person can put in a rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    /// Stable across versions. The app posts this, never a label.
    pub id: String,
    /// What the block says on screen, with `{}` where the fill goes.
    pub label: String,
    pub slot: Slot,
    pub fill: Fill,
    /// Whether this block negates. Drawn differently, and it makes the whole
    /// rule live rather than materialised.
    pub negates: bool,
}

/// A term the server is willing to expose to the composer.
///
/// These identifiers are canonical ontology terms, not UI labels. The initial
/// catalog is small and stable; it is shaped so the versioned
/// `ferrosa-ontology` package can replace it without changing the mobile API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VocabularyTerm {
    pub id: String,
    pub label: String,
    pub namespace: String,
    pub kind: String,
    pub definition: String,
    pub source: String,
    pub version: String,
    /// Other names this term is known by (`skos:altLabel`).
    ///
    /// The id is the authority; a synonym is a name that resolves TO it, so there
    /// is exactly one place a name resolves and no second vocabulary to keep in
    /// sync. Declared explicitly rather than guessed at: an extractor that says
    /// `organization` and a term whose id is `ferrosa:Organization` look alike
    /// today, and a guess that they are the same is a guess that breaks the
    /// moment either is renamed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alt_labels: Vec<String>,
}

/// The server-authored vocabulary used by the first composition slice.
pub fn vocabulary() -> Vec<VocabularyTerm> {
    vec![
        term(
            "ferrosa:Document",
            "Document",
            "class",
            "A document artifact.",
            "ferrosa",
        ),
        term(
            "ferrosa:Artifact",
            "Artifact",
            "class",
            "A shareable knowledge artifact.",
            "ferrosa",
        ),
        term(
            "schema:CreativeWork",
            "Creative work",
            "class",
            "A creative work or authored resource.",
            "schema.org",
        ),
        term(
            "schema:SoftwareApplication",
            "Software application",
            "class",
            "An application or executable software artifact.",
            "schema.org",
        ),
        term(
            "dcterms:title",
            "Title",
            "property",
            "A name given to the resource.",
            "Dublin Core Terms",
        ),
        term(
            "dcterms:description",
            "Description",
            "property",
            "An account of the resource.",
            "Dublin Core Terms",
        ),
        term(
            "dcterms:subject",
            "Subject",
            "property",
            "The topic or subject of a resource.",
            "Dublin Core Terms",
        ),
        term(
            "dcterms:relation",
            "Relation",
            "property",
            "A related resource.",
            "Dublin Core Terms",
        ),
        term(
            "dcterms:creator",
            "Creator",
            "property",
            "An entity primarily responsible for a resource.",
            "Dublin Core Terms",
        ),
        term(
            "dcterms:source",
            "Source",
            "property",
            "A related resource from which this resource is derived.",
            "Dublin Core Terms",
        ),
        term(
            "prov:wasDerivedFrom",
            "Was derived from",
            "relation",
            "A derivation relationship between resources.",
            "PROV-O",
        ),
        term(
            "prov:wasGeneratedBy",
            "Was generated by",
            "relation",
            "A generation relationship to an activity.",
            "PROV-O",
        ),
        term(
            "skos:broader",
            "Broader concept",
            "relation",
            "A concept hierarchy relationship.",
            "SKOS",
        ),
        term(
            "org:memberOf",
            "Member of",
            "relation",
            "An organization membership relationship.",
            "ORG",
        ),
    ]
}

/// Project vocabulary resources from a verified ontology package into the
/// compiler catalog. JSON-LD is content here: only the package's declared
/// terms become selectable, and no path or directory is exposed as a rule
/// value.
pub fn vocabulary_from_package(
    package: &crate::ontology::ValidatedOntology,
) -> anyhow::Result<Vec<VocabularyTerm>> {
    let mut terms = Vec::new();
    for resource in &package.resources {
        if resource.metadata.kind != crate::ontology::ResourceKind::Vocabulary {
            continue;
        }
        let document: serde_json::Value =
            serde_json::from_str(&resource.content).map_err(|error| {
                anyhow::anyhow!("vocabulary {} is not JSON: {error}", resource.metadata.id)
            })?;
        // Canonical JSON-LD is a `@graph` document; `terms` is the legacy
        // container that predates it. Both are read while the two idioms are
        // reconciled.
        //
        // No container at all is the case that must not be a blanket refusal. A
        // profile document legitimately declares prefixes and an identity with
        // no term list -- `core.jsonld` is one, and it is declared as a
        // vocabulary resource because that is the resource kind that carries
        // JSON-LD. Refusing it would make the real package unimportable.
        //
        // What IS refused is a container that declares entries this reader
        // cannot use, below. That distinction is the whole point: skip nothing
        // that looks like a term list, tolerate a document that has none.
        let entries = match (
            document.get("@graph").and_then(serde_json::Value::as_array),
            document.get("terms").and_then(serde_json::Value::as_array),
        ) {
            (Some(graph), _) => graph,
            (None, Some(terms)) => terms,
            (None, None) => continue,
        };
        for entry in entries {
            // Identity and type may be aliased through the document's @context.
            // ferrosa-experts' meta-ontology aliases them to plain `id`/`type`
            // (`"id": "@id"`), which is legitimate JSON-LD and which this reader
            // must accept: reading only the `@`-prefixed keys found the @graph
            // and then skipped every entry in it, so the document imported as
            // zero terms while reporting success.
            let id = entry
                .get("@id")
                .or_else(|| entry.get("id"))
                .and_then(serde_json::Value::as_str);
            let raw_type = entry
                .get("@type")
                .or_else(|| entry.get("type"))
                .and_then(serde_json::Value::as_str);
            let (Some(id), Some(raw_type)) = (id, raw_type) else {
                anyhow::bail!(
                    "vocabulary {} has an entry with no id or no type, so it cannot be read as JSON-LD",
                    resource.metadata.id
                );
            };
            let Some(label) = entry.get("label").and_then(serde_json::Value::as_str) else {
                anyhow::bail!(
                    "vocabulary {} term {id} has no label, so it cannot be a selectable term",
                    resource.metadata.id
                );
            };
            let kind = match raw_type
                .rsplit(':')
                .next()
                .unwrap_or(raw_type)
                .to_ascii_lowercase()
                .as_str()
            {
                "class" => "class",
                "property" => "property",
                // The meta-ontology names its relation type `fo:Relationship`;
                // the palette calls the same thing a relation. Matching only
                // `relation` dropped all five relationship terms in the base
                // document without a word.
                "relation" | "relationship" => "relation",
                _ => continue,
            };
            let namespace = id.split_once(':').map(|(prefix, _)| prefix).unwrap_or(id);
            // `skos:altLabel` is a string or a list of strings in JSON-LD, and
            // both spellings appear in the wild, so both are accepted.
            let alt_labels = match entry.get("altLabel") {
                Some(serde_json::Value::String(one)) => vec![one.clone()],
                Some(serde_json::Value::Array(many)) => many
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                _ => Vec::new(),
            };
            terms.push(VocabularyTerm {
                id: id.to_owned(),
                label: label.to_owned(),
                namespace: namespace.to_owned(),
                kind: kind.to_owned(),
                definition: entry
                    .get("definition")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                source: package.manifest.issuer.clone(),
                version: package.manifest.version.clone(),
                alt_labels,
            });
        }
    }
    terms.sort_by(|left, right| left.id.cmp(&right.id));
    terms.dedup_by(|left, right| left.id == right.id);
    anyhow::ensure!(
        !terms.is_empty(),
        "verified ontology package contains no supported vocabulary terms"
    );
    Ok(terms)
}

fn term(id: &str, label: &str, kind: &str, definition: &str, source: &str) -> VocabularyTerm {
    let namespace = id.split_once(':').map(|(prefix, _)| prefix).unwrap_or(id);
    VocabularyTerm {
        id: id.to_owned(),
        label: label.to_owned(),
        namespace: namespace.to_owned(),
        kind: kind.to_owned(),
        definition: definition.to_owned(),
        source: source.to_owned(),
        version: "0.2.0".to_owned(),
        alt_labels: Vec::new(),
    }
}

/// A block, plus the machinery to compile and prove it.
struct Definition {
    block: Block,
    /// A complete rule exercising this block, used to ask the parser whether
    /// this build supports it.
    probe: &'static str,
    /// A token that must NOT survive as a body-atom predicate.
    ///
    /// Parsing successfully is not evidence of support, and assuming it was
    /// is a mistake this file made first. Datalog has no reserved predicate
    /// names, so on a build without negation `not source_root(E, "y")` parses
    /// perfectly — as a relation *called* `"not source_root"`, which has no
    /// rows. The rule is accepted, derives nothing, and reads as "no matches".
    ///
    /// So the probe asks what the parser BUILT, not whether it succeeded. If
    /// the operator is still sitting there as an ordinary predicate, this
    /// build does not have it.
    absent_from_atoms: Option<&'static str>,
    /// A body atom this block's output depends on, emitted ONCE however many
    /// blocks need it.
    ///
    /// A filter can only speak about a variable something else bound. Three
    /// blocks that each need the root in hand must not each emit
    /// `source_root(E, R)`: the duplicate is harmless to the engine and
    /// confusing to read, and the rule text is what a person sees in the
    /// advanced editor.
    requires: Option<&'static str>,
    /// How the block becomes a datalog literal.
    render: fn(&str) -> String,
}

fn quote(value: &str) -> String {
    // Datalog string literals here are double-quoted with no escape sequence,
    // so a value containing a quote cannot be represented. Refused at
    // compile time rather than silently mangled — see `compile`.
    value.replace('"', "")
}

fn definitions() -> Vec<Definition> {
    vec![
        Definition {
            block: Block {
                id: "has_tag".into(),
                label: "has tag {}".into(),
                slot: Slot::When,
                fill: Fill::Tag,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "x")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("tag(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "not_has_tag".into(),
                label: "does not have tag {}".into(),
                slot: Slot::When,
                fill: Fill::Tag,
                negates: true,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "x"), not tag(E, "y")."#,
            absent_from_atoms: Some("not "),
            requires: Some("node(E)"),
            render: |v| format!("not tag(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "has_name".into(),
                label: "has name {}".into(),
                slot: Slot::When,
                fill: Fill::Text,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- node_name(E, "x")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("node_name(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "not_has_name".into(),
                label: "does not have name {}".into(),
                slot: Slot::When,
                fill: Fill::Text,
                negates: true,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- node(E), not node_name(E, "x")."#,
            absent_from_atoms: Some("not "),
            requires: Some("node(E)"),
            render: |v| format!("not node_name(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "has_state".into(),
                label: "is in state {}".into(),
                slot: Slot::When,
                fill: Fill::State,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- active(E)."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("{}(E)", quote(v)),
        },
        Definition {
            block: Block {
                id: "confidence_at_least".into(),
                label: "has confidence at least {}".into(),
                slot: Slot::When,
                fill: Fill::Number,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- confidence(E, S), S >= 0.8."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("confidence(E, S), S >= {}", quote(v)),
        },
        Definition {
            block: Block {
                id: "warmth_at_least".into(),
                label: "has warmth at least {}".into(),
                slot: Slot::When,
                fill: Fill::Number,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- warmth(E, W), W >= 0.5."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("warmth(E, W), W >= {}", quote(v)),
        },
        Definition {
            block: Block {
                id: "is_a".into(),
                label: "is a {}".into(),
                slot: Slot::When,
                fill: Fill::Class,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- instance_of(E, "ferrosa:Document")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("instance_of(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "related_via".into(),
                label: "is related via {}".into(),
                slot: Slot::When,
                fill: Fill::Relation,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- edge(E, "dcterms:relation", X)."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("edge(E, \"{}\", X)", quote(v)),
        },
        Definition {
            block: Block {
                id: "related_to_tag".into(),
                label: "is related to something tagged {}".into(),
                slot: Slot::When,
                fill: Fill::Tag,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- edge(E, P, X), tag(X, "x")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("edge(E, P, X), tag(X, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "classify_as".into(),
                label: "classify as {}".into(),
                slot: Slot::Then,
                fill: Fill::Vocabulary,
                negates: false,
            },
            probe: r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "x")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("classified_as(E, \"{}\")", quote(v)),
        },
        Definition {
            block: Block {
                id: "propose_tag".into(),
                label: "propose tag {}".into(),
                slot: Slot::Then,
                fill: Fill::Tag,
                negates: false,
            },
            probe: r#"proposed_tag(E, "x") :- tag(E, "seed")."#,
            absent_from_atoms: None,
            requires: None,
            render: |v| format!("proposed_tag(E, \"{}\")", quote(v)),
        },
    ]
}

/// The blocks this build can actually honour.
///
/// Each is offered only if the parser here accepts its probe. A build without
/// negation simply does not advertise the negating blocks, and the composer
/// shows what it can do rather than offering something that will be refused.
pub fn palette() -> Vec<Block> {
    definitions()
        .into_iter()
        .filter(supported)
        .map(|definition| definition.block)
        .collect()
}

/// Whether this build really has the operator a block needs.
///
/// Two questions, and the second is the one that matters. Parsing must
/// succeed — and whatever the parser produced must not still contain the
/// operator as a plain relation, which is what an unsupported operator
/// degrades into rather than an error.
fn supported(definition: &Definition) -> bool {
    let Ok(rule) = crate::datalog::parse_rule(definition.probe) else {
        return false;
    };
    let Some(token) = definition.absent_from_atoms else {
        return true;
    };
    !rule.body.iter().any(|atom| atom.predicate.contains(token))
}

/// One placed block: which block, and what fills it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placed {
    pub block_id: String,
    pub value: String,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum CompileError {
    #[error("no block called {0} on this machine")]
    UnknownBlock(String),
    #[error("a rule needs something to look for")]
    NoCondition,
    #[error("a rule needs to say where things go")]
    NoConclusion,
    #[error("a rule can only put things in one place, and this names {0}")]
    ManyConclusions(usize),
    #[error("{0} was left empty")]
    EmptyValue(String),
    #[error("{value} is not an offered {kind} vocabulary term")]
    UnknownVocabularyTerm { value: String, kind: &'static str },
    #[error("a value cannot contain a quotation mark")]
    QuoteInValue,
    #[error("{0} is not a valid number")]
    InvalidNumber(String),
    #[error("{0} is not a supported memory state")]
    UnknownState(String),
}

/// Turn a composition into rule text.
///
/// The text is the rule (D14); this is the only place a tree becomes one, and
/// the caller must still hand the result to `parse_rule` before storing it.
/// Compiling and validating are kept apart on purpose: this function knows how
/// to write the language, and only the parser knows whether the result is in
/// it.
pub fn compile(placed: &[Placed]) -> Result<String, CompileError> {
    compile_with_vocabulary(placed, &vocabulary())
}

/// Compile against the vocabulary the serving memory instance has configured.
/// Keeping the built-in wrapper above preserves the small core API used by
/// callers and tests that do not have an ontology package.
pub fn compile_with_vocabulary(
    placed: &[Placed],
    vocabulary: &[VocabularyTerm],
) -> Result<String, CompileError> {
    let by_id: BTreeMap<String, Definition> = definitions()
        .into_iter()
        .map(|definition| (definition.block.id.clone(), definition))
        .collect();

    let mut required: Vec<&'static str> = Vec::new();
    let mut whens = Vec::new();
    let mut thens = Vec::new();

    for item in placed {
        let Some(definition) = by_id.get(&item.block_id) else {
            return Err(CompileError::UnknownBlock(item.block_id.clone()));
        };
        let value = item.value.trim();
        if value.is_empty() {
            return Err(CompileError::EmptyValue(definition.block.label.clone()));
        }
        if value.contains('"') {
            return Err(CompileError::QuoteInValue);
        }
        match definition.block.fill {
            Fill::Number if value.parse::<f64>().map_or(true, |n| !n.is_finite()) => {
                return Err(CompileError::InvalidNumber(value.to_owned()));
            }
            Fill::State if !matches!(value, "active" | "dormant" | "silent" | "unavailable") => {
                return Err(CompileError::UnknownState(value.to_owned()));
            }
            _ => {}
        }
        let expected_kind = match definition.block.fill {
            Fill::Class => Some("class"),
            Fill::Relation => Some("relation or property"),
            Fill::Vocabulary => Some("vocabulary"),
            Fill::Tag | Fill::Text | Fill::Number | Fill::State => None,
        };
        if let Some(kind) = expected_kind {
            let accepted = vocabulary.iter().any(|term| {
                term.id == value
                    && (kind == "vocabulary"
                        || term.kind == kind
                        || (kind == "relation or property" && term.kind == "property"))
            });
            if !accepted {
                return Err(CompileError::UnknownVocabularyTerm {
                    value: value.to_owned(),
                    kind,
                });
            }
        }
        if let Some(needs) = definition.requires
            && !required.contains(&needs)
        {
            required.push(needs);
        }
        let rendered = (definition.render)(value);
        match definition.block.slot {
            Slot::When => whens.push(rendered),
            Slot::Then => thens.push(rendered),
        }
    }

    if whens.is_empty() {
        return Err(CompileError::NoCondition);
    }

    // Bindings first: a filter can only speak about a variable already in
    // hand, so the atom that binds it has to precede every filter reading it.
    let mut body: Vec<String> = required.into_iter().map(str::to_owned).collect();
    body.extend(whens);

    match thens.len() {
        0 => Err(CompileError::NoConclusion),
        1 => Ok(format!("{} :- {}.", thens[0], body.join(", "))),
        many => Err(CompileError::ManyConclusions(many)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placed(id: &str, value: &str) -> Placed {
        Placed {
            block_id: id.to_owned(),
            value: value.to_owned(),
        }
    }

    /// The ordinary case, and the shape the composer produces most often.
    #[test]
    fn a_tag_and_a_class_compile_to_a_rule() {
        let text = compile(&[
            placed("has_tag", "research"),
            placed("classify_as", "ferrosa:Artifact"),
        ])
        .expect("compiles");
        assert_eq!(
            text,
            r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "research")."#
        );
    }

    #[test]
    fn vocabulary_contains_canonical_document_and_relationship_terms() {
        let terms = vocabulary();
        assert!(terms.iter().any(|term| term.id == "dcterms:title"));
        assert!(terms.iter().any(|term| term.id == "dcterms:relation"));
        assert!(terms.iter().any(|term| term.id == "prov:wasDerivedFrom"));
        assert!(terms.iter().any(|term| term.id == "skos:broader"));
        assert!(terms.iter().any(|term| term.id == "org:memberOf"));
        assert!(terms.iter().all(|term| !term.label.contains(':')));
    }

    #[test]
    fn verified_package_vocabulary_can_replace_the_builtin_catalog() {
        let package = crate::ontology::ValidatedOntology {
            manifest: crate::ontology::OntologyManifest {
                schema_version: crate::ontology::MANIFEST_SCHEMA_VERSION,
                package_id: "test.package".into(),
                version: "9.0.0".into(),
                trust: crate::ontology::TrustLevel::Local,
                issuer: "test-ontology".into(),
                resources: Vec::new(),
            },
            resources: vec![crate::ontology::ValidatedResource {
                metadata: crate::ontology::OntologyResource {
                    id: "test-vocab".into(),
                    kind: crate::ontology::ResourceKind::Vocabulary,
                    path: "vocab.jsonld".into(),
                    sha256: "unused-in-validated-fixture".into(),
                    profile: None,
                    lifecycle: None,
                    permissioning: false,
                },
                content: r#"{
                    "terms": [{
                        "@id": "example:Concept",
                        "@type": "ferrosa:Class",
                        "label": "Concept",
                        "definition": "A package-defined concept."
                    }]
                }"#
                .into(),
            }],
        };

        let terms = vocabulary_from_package(&package).expect("package vocabulary");
        assert_eq!(terms.len(), 1);
        assert_eq!(terms[0].id, "example:Concept");
        assert_eq!(terms[0].source, "test-ontology");
        assert_eq!(terms[0].version, "9.0.0");
    }

    fn vocabulary_package_with(resources: &[(&str, &str)]) -> crate::ontology::ValidatedOntology {
        crate::ontology::ValidatedOntology {
            manifest: crate::ontology::OntologyManifest {
                schema_version: crate::ontology::MANIFEST_SCHEMA_VERSION,
                package_id: "test.package".into(),
                version: "9.0.0".into(),
                trust: crate::ontology::TrustLevel::Local,
                issuer: "test-ontology".into(),
                resources: Vec::new(),
            },
            resources: resources
                .iter()
                .map(|(id, content)| crate::ontology::ValidatedResource {
                    metadata: crate::ontology::OntologyResource {
                        id: (*id).into(),
                        kind: crate::ontology::ResourceKind::Vocabulary,
                        path: format!("{id}.jsonld"),
                        sha256: "unused-in-validated-fixture".into(),
                        profile: None,
                        lifecycle: None,
                        permissioning: false,
                    },
                    content: (*content).into(),
                })
                .collect(),
        }
    }

    /// Invariant 3: the canonical `@graph` form and the legacy `terms` form must
    /// yield the same terms. The meta-ontology is written in `@graph`, so until
    /// this holds it imports as nothing.
    #[test]
    fn graph_form_vocabulary_imports_the_same_terms_as_the_terms_form() {
        let terms_form = vocabulary_package_with(&[(
            "terms-vocab",
            r#"{"@context":{"ferrosa":"https://ferrosa.dev/ontology/"},
                "terms":[{"@id":"dcterms:title","@type":"ferrosa:Property","label":"Title","definition":"A name."}]}"#,
        )]);
        let graph_form = vocabulary_package_with(&[(
            "graph-vocab",
            r#"{"@context":{"ferrosa":"https://ferrosa.dev/ontology/","dcterms":"http://purl.org/dc/terms/"},
                "@graph":[{"@id":"dcterms:title","@type":"ferrosa:Property","label":"Title","definition":"A name."}]}"#,
        )]);

        let legacy = vocabulary_from_package(&terms_form).expect("terms form");
        let canonical = vocabulary_from_package(&graph_form).expect("graph form");

        assert_eq!(legacy.len(), 1, "legacy form must still work");
        assert_eq!(canonical.len(), 1, "canonical @graph form must import");
        assert_eq!(legacy[0].id, canonical[0].id);
        assert_eq!(legacy[0].kind, canonical[0].kind);
        assert_eq!(legacy[0].label, canonical[0].label);
    }

    /// The canonical document as ferrosa-experts actually writes it: `@graph`
    /// with context-ALIASED `id`/`type` keys. PR #117 fixed the container and not
    /// the keys, so this document still imported as zero terms: the `@graph` was
    /// found, then every entry was skipped for lacking `@id`.
    ///
    /// The fixture is a slice of the real file, not an invented one -- the aliased
    /// keys are what make it the document the consumer actually receives.
    #[test]
    fn an_at_graph_document_with_aliased_keys_imports_its_terms() {
        let package = vocabulary_package_with(&[(
            "experts-meta-ontology",
            r#"{
                "@context": {
                    "fo": "https://ferrosa.ai/ontology/v1#",
                    "id": "@id",
                    "type": "@type",
                    "label": "http://www.w3.org/2004/02/skos/core#prefLabel",
                    "definition": "http://www.w3.org/2004/02/skos/core#definition"
                },
                "@graph": [
                    {"id":"fo:Class","type":"fo:Class","label":"Class","definition":"A concept whose instances may be classified."},
                    {"id":"fo:Property","type":"fo:Property","label":"Property","definition":"A named attribute with a declared domain and range."}
                ]
            }"#,
        )]);

        let terms = vocabulary_from_package(&package).expect("aliased @graph vocabulary");
        assert_eq!(
            terms.len(),
            2,
            "an @graph document using the canonical aliased id/type keys must import \
             its terms; got {terms:?}"
        );
        assert!(
            terms
                .iter()
                .any(|term| term.id == "fo:Class" && term.kind == "class")
        );
        assert!(
            terms
                .iter()
                .any(|term| term.id == "fo:Property" && term.kind == "property")
        );
    }

    /// Invariant 2: a term list this reader cannot use must fail loudly, not be
    /// skipped. Before the fix, one readable vocabulary masked an unreadable one
    /// and the package imported silently short.
    #[test]
    fn a_mixed_package_does_not_silently_drop_an_unreadable_term_list() {
        let package = vocabulary_package_with(&[
            (
                "readable-vocab",
                r#"{"terms":[{"@id":"dcterms:title","@type":"ferrosa:Property","label":"Title","definition":"A name."}]}"#,
            ),
            // A term list whose entries carry no id: readable container, unusable
            // content. This is the shape that must refuse.
            (
                "unreadable-vocab",
                r#"{"@graph":[{"label":"No identity here"}]}"#,
            ),
        ]);

        let error = vocabulary_from_package(&package)
            .expect_err("a declared term list with unusable entries must not be skipped");
        assert!(
            error.to_string().contains("unreadable-vocab"),
            "the error must name the offending resource so it is findable: {error}"
        );
    }

    /// The counter-invariant, and the reason the rule is split rather than blunt:
    /// a profile document legitimately has no term list. `core.jsonld` is one,
    /// declared as a vocabulary resource because that kind carries JSON-LD. A
    /// blanket refusal would make the real published package unimportable.
    #[test]
    fn a_profile_document_with_no_term_list_is_tolerated() {
        let package = vocabulary_package_with(&[
            (
                "profile-doc",
                r#"{"@context":{"ferrosa":"https://ferrosa.ai/ontology/v1#"},
                    "@id":"ferrosa:profile/first-run","@type":"ferrosa:OntologyProfile","label":"First run"}"#,
            ),
            (
                "terms-vocab",
                r#"{"@graph":[{"@id":"ferrosa:Artifact","@type":"ferrosa:Class","label":"Artifact"}]}"#,
            ),
        ]);

        let terms = vocabulary_from_package(&package)
            .expect("a profile document beside a term list must not refuse the package");
        assert_eq!(
            terms.len(),
            1,
            "only the term list contributes terms: {terms:?}"
        );
        assert_eq!(terms[0].id, "ferrosa:Artifact");
    }

    #[test]
    fn typed_slots_reject_terms_outside_the_server_catalog() {
        assert_eq!(
            compile(&[
                placed("has_tag", "research"),
                placed("is_a", "invented:Class"),
                placed("classify_as", "ferrosa:Artifact"),
            ]),
            Err(CompileError::UnknownVocabularyTerm {
                value: "invented:Class".to_owned(),
                kind: "class",
            })
        );
    }

    #[test]
    fn palette_uses_tags_and_relationships_not_folders_or_buckets() {
        let blocks = palette();
        let ids: Vec<&str> = blocks.iter().map(|block| block.id.as_str()).collect();
        assert!(ids.contains(&"has_tag"));
        assert!(ids.contains(&"has_name"));
        assert!(ids.contains(&"has_state"));
        assert!(ids.contains(&"confidence_at_least"));
        assert!(ids.contains(&"warmth_at_least"));
        assert!(ids.contains(&"related_via"));
        assert!(ids.contains(&"related_to_tag"));
        assert!(ids.contains(&"classify_as"));
        assert!(!ids.iter().any(|id| id.contains("folder")));
        assert!(!ids.iter().any(|id| id.contains("bucket")));
    }

    /// Whatever the composer emits must be something the engine accepts. This
    /// is the contract between the two halves, and the reason compiling and
    /// validating are separate steps.
    #[test]
    fn everything_the_palette_can_build_parses() {
        for block in palette() {
            if block.slot != Slot::When {
                continue;
            }
            let value = match block.fill {
                Fill::Class => "ferrosa:Document",
                Fill::Relation => "dcterms:relation",
                Fill::Vocabulary => "ferrosa:Artifact",
                Fill::Tag | Fill::Text => "research",
                Fill::Number => "0.8",
                Fill::State => "active",
            };
            let text = compile(&[
                placed(&block.id, value),
                placed("classify_as", "ferrosa:Artifact"),
            ])
            .expect("a palette block must compile");
            crate::datalog::parse_rule(&text).unwrap_or_else(|error| {
                panic!(
                    "palette block {} produced a rule the parser refuses: {text} — {error}",
                    block.id
                )
            });
        }
    }

    /// The probe has to actually gate, and on the right question.
    ///
    /// An earlier version of this test asserted the block was offered exactly
    /// when its probe PARSED. That is the wrong criterion and it passed on a
    /// build with no negation at all — see
    /// `parsing_alone_is_not_evidence_of_support` for why. The criterion is
    /// what the parser built.
    #[test]
    fn a_block_whose_operator_is_missing_is_not_offered() {
        let offered: Vec<String> = palette().into_iter().map(|b| b.id).collect();

        let negation_is_real = crate::datalog::parse_rule(
            r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "x"), not tag(E, "y")."#,
        )
        .map(|rule| !rule.body.iter().any(|a| a.predicate.contains("not ")))
        .unwrap_or(false);

        assert_eq!(
            offered.contains(&"not_has_tag".to_owned()),
            negation_is_real,
            "the negating block must be offered exactly when this build has real negation"
        );

        // These use no operator beyond plain atoms, so they work on every
        // build. Their absence would mean the gate itself is broken.
        assert!(offered.contains(&"has_tag".to_owned()));
        assert!(offered.contains(&"classify_as".to_owned()));
    }

    /// A rule with nothing to look for is not a rule, and the message says so
    /// in the words the person used rather than in the parser's.
    #[test]
    fn a_composition_missing_a_half_is_refused_in_plain_words() {
        assert_eq!(
            compile(&[placed("classify_as", "ferrosa:Artifact")]),
            Err(CompileError::NoCondition)
        );
        assert_eq!(
            compile(&[placed("has_tag", "x")]),
            Err(CompileError::NoConclusion)
        );
    }

    /// Two conclusions is a composition the shapes should have prevented. It is
    /// still refused here, because the client's shape checking and the server's
    /// rules can disagree and the server is the one that decides.
    #[test]
    fn two_conclusions_are_refused() {
        assert_eq!(
            compile(&[
                placed("has_tag", "x"),
                placed("classify_as", "ferrosa:Artifact"),
                placed("classify_as", "schema:CreativeWork"),
            ]),
            Err(CompileError::ManyConclusions(2))
        );
    }

    /// A block id this build does not have is refused by NAME, never ignored.
    ///
    /// Dropping it would compile a rule missing one of its conditions — a rule
    /// that is valid, accepted, and not the one the person built.
    #[test]
    fn an_unknown_block_is_refused_rather_than_dropped() {
        assert_eq!(
            compile(&[
                placed("has_tag", "x"),
                placed("from_the_future", "y"),
                placed("classify_as", "ferrosa:Artifact"),
            ]),
            Err(CompileError::UnknownBlock("from_the_future".to_owned()))
        );
    }

    /// There is no escape sequence in this quoting, so a quote in a value
    /// cannot be represented. Refused rather than stripped: stripping would
    /// silently store a rule about a different string.
    #[test]
    fn a_quote_in_a_value_is_refused_not_stripped() {
        assert_eq!(
            compile(&[
                placed("has_tag", "a\"b"),
                placed("classify_as", "ferrosa:Artifact"),
            ]),
            Err(CompileError::QuoteInValue)
        );
    }

    #[test]
    fn an_empty_value_is_refused() {
        assert!(matches!(
            compile(&[
                placed("has_tag", "   "),
                placed("classify_as", "ferrosa:Artifact")
            ]),
            Err(CompileError::EmptyValue(_))
        ));
    }

    #[test]
    fn numeric_and_state_blocks_validate_their_values() {
        assert_eq!(
            compile(&[
                placed("confidence_at_least", "high"),
                placed("classify_as", "ferrosa:Artifact"),
            ]),
            Err(CompileError::InvalidNumber("high".to_owned()))
        );
        assert_eq!(
            compile(&[
                placed("has_state", "pending"),
                placed("classify_as", "ferrosa:Artifact"),
            ]),
            Err(CompileError::UnknownState("pending".to_owned()))
        );
        assert_eq!(
            compile(&[
                placed("confidence_at_least", "0.8"),
                placed("classify_as", "ferrosa:Artifact"),
            ])
            .unwrap(),
            r#"classified_as(E, "ferrosa:Artifact") :- confidence(E, S), S >= 0.8."#
        );
    }

    /// Every block's label has exactly one hole, or the app cannot render it.
    #[test]
    fn every_label_has_one_slot_marker() {
        for block in palette() {
            assert_eq!(
                block.label.matches("{}").count(),
                1,
                "block {} must have exactly one fill marker",
                block.id
            );
        }
    }

    /// The mistake this file made first, pinned so it cannot come back.
    ///
    /// Datalog has no reserved predicate names, so an unsupported operator
    /// does not fail to parse — it becomes an ordinary relation with no rows.
    /// `parse_rule` returning `Ok` therefore proves nothing, and a palette
    /// gated on it offered every block on a build that had none of them. The
    /// rules it produced were accepted and derived nothing, which reads as "no
    /// matches" rather than as "your machine cannot do this".
    #[test]
    fn parsing_alone_is_not_evidence_of_support() {
        let probe = r#"classified_as(E, "ferrosa:Artifact") :- tag(E, "x"), not tag(E, "y")."#;
        let parsed = crate::datalog::parse_rule(probe);
        assert!(
            parsed.is_ok(),
            "the probe must parse either way — that is the trap"
        );

        let rule = parsed.expect("parsed");
        let degraded = rule.body.iter().any(|atom| atom.predicate.contains("not "));

        // Whichever build this is, the palette must AGREE with the structure.
        let offers_negation = palette().iter().any(|b| b.id == "not_has_tag");
        assert_eq!(
            offers_negation, !degraded,
            "the block is offered exactly when the parser produced real negation \
             rather than a relation called \"not source_root\""
        );
    }

    /// No block may be offered whose operator the parser turned into a plain
    /// relation. Covers every block at once, including ones added later.
    #[test]
    fn no_offered_block_degraded_into_a_relation() {
        for definition in definitions() {
            let Some(token) = definition.absent_from_atoms else {
                continue;
            };
            let offered = palette().iter().any(|b| b.id == definition.block.id);
            if !offered {
                continue;
            }
            let rule = crate::datalog::parse_rule(definition.probe)
                .expect("an offered block's probe must parse");
            let leaked: Vec<&str> = rule
                .body
                .iter()
                .map(|atom| atom.predicate.as_str())
                .filter(|predicate| predicate.contains(token))
                .collect();
            assert!(
                leaked.is_empty(),
                "block {} is offered, but {token:?} survived as {leaked:?} — this build \
                 does not really support it",
                definition.block.id
            );
        }
    }

    /// PROOF against the real ferrosa-experts document (copied verbatim).
    #[test]
    fn the_real_experts_meta_ontology_imports() {
        let real = include_str!("real_experts_ontology.jsonld");
        let package = vocabulary_package_with(&[("ferrosa.experts.base", real)]);
        let terms = vocabulary_from_package(&package).expect("the real meta-ontology must import");
        assert!(
            terms.len() >= 14,
            "the real meta-ontology declares 14 graph entries; got {}: {terms:?}",
            terms.len()
        );
        for want in ["fo:Ontology", "fo:Class", "fo:Relationship", "fo:Property"] {
            assert!(terms.iter().any(|t| t.id == want), "missing {want}");
        }
        assert!(terms.iter().all(|t| !t.kind.is_empty()));
    }

    /// End-to-end proof against the real converted package: real manifest loader,
    /// real digest verification, real vocabulary projection. The package is
    /// vendored byte-for-byte under `tests/fixtures/ontology-first-run-package`
    /// (provenance in its README), so this runs everywhere.
    #[test]
    fn the_real_converted_package_imports_end_to_end() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/ontology-first-run-package");
        let manifest =
            crate::ontology::load_manifest(root.join("manifest.json")).expect("manifest loads");
        let package = crate::ontology::validate_package(&root, manifest).expect("digests verify");
        let terms = vocabulary_from_package(&package).expect("vocabulary projects");
        eprintln!("=== projected {} terms ===", terms.len());
        for term in &terms {
            eprintln!("  {:24} {:9} {}", term.id, term.kind, term.label);
        }
        assert!(
            terms.len() >= 16,
            "expected the composition terms; got {}",
            terms.len()
        );
        for want in [
            // Upstream renamed the entity namespace to `fai:` at 3061cccd.
            "fai:Document",
            "fai:Artifact",
            "dcterms:title",
            "dcterms:creator",
            "prov:wasDerivedFrom",
            "skos:broader",
            "odrl:hasPolicy",
            "org:memberOf",
            "time:hasTime",
            "schema:CreativeWork",
        ] {
            assert!(terms.iter().any(|t| t.id == want), "missing {want}");
        }
    }
}

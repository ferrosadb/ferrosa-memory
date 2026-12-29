//! An optional second source of relations: who did what, read from the grammar
//! of English sentences.
//!
//! GLiNER scores the relations it is asked for. This tagger instead finds a
//! verb with its subject and object, whatever the verb is, and then looks
//! which of the requested relations it answers. It is a small linear model and
//! runs in well under a millisecond per sentence. Its weights are a file that
//! the operator names.

mod clause;
mod decode;

use crate::extract::{self, Filler, Relation, Source};
use crate::files;
use anyhow::{Context, Result, ensure};
use clause::Event;
use decode::{CLASSES, ROLES, Weights};
use serde::Deserialize;
use std::collections::HashMap;
use std::io::Read;
use std::ops::Range;
use std::path::Path;

/// Roles of the relation that takes any verb.
pub const ACTION: [&str; 3] = [
    "who performed the action",
    "action verb",
    "object affected by the action",
];
/// Roles of a relation whose name is the verb.
pub const PAIR: [&str; 2] = ["head", "tail"];

/// The tagger finds a relation or does not. It has no probability to give.
const SCORE: f64 = 1.0;
/// Far above any real file, and small enough to read by mistake.
const MAX_BYTES: u64 = 64 << 20;

/// The file, as JSON. Rows have one weight per answer.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// Word classes by hashed feature.
    pos: Weights<CLASSES>,
    /// Subjects and objects by hashed feature.
    arcs: Weights<ROLES>,
    /// Base forms of a verb: `"signed": ["sign"]`. May be left out.
    #[serde(default)]
    forms: HashMap<String, Vec<String>>,
}

/// Loaded weights.
#[derive(Debug)]
pub struct Tagger {
    classes: Weights<CLASSES>,
    links: Weights<ROLES>,
    forms: HashMap<String, Vec<String>>,
    sha256: String,
}

impl Tagger {
    /// Read the file at `path`. `sha256` is the checksum it must have, in
    /// lowercase.
    ///
    /// # Errors
    ///
    /// The file cannot be read, has another checksum, or holds no weights for
    /// this tagger. The error names the file.
    pub fn open(path: &Path, sha256: &str) -> Result<Self> {
        Self::read(path, sha256).with_context(|| format!("tagger weights {}", path.display()))
    }

    fn read(path: &Path, sha256: &str) -> Result<Self> {
        let mut json = Vec::new();
        let file = std::fs::File::open(path)?;
        file.take(MAX_BYTES + 1).read_to_end(&mut json)?;
        ensure!(json.len() as u64 <= MAX_BYTES, "over {MAX_BYTES} bytes");
        let actual = files::sha256(&json);
        ensure!(
            actual == sha256,
            "damaged or a different version: the SHA-256 is {actual}, expected {sha256}"
        );
        Self::parse(&json, actual)
    }

    fn parse(json: &[u8], sha256: String) -> Result<Self> {
        let File { pos, arcs, forms } = serde_json::from_slice(json)?;
        // Without this feature the weights belong to other features, and the
        // tagger would quietly find nothing.
        let bias = decode::bias();
        ensure!(
            pos.contains_key(&bias) && arcs.contains_key(&bias),
            "the weights were trained for something else"
        );
        for (form, bases) in &forms {
            let words = bases.iter().chain([form]);
            let is_word = |word: &String| !word.is_empty() && *word == word.trim().to_lowercase();
            ensure!(
                !bases.is_empty() && words.into_iter().all(is_word),
                "forms: {form:?} needs base forms, all in lowercase"
            );
        }
        Ok(Self {
            classes: pos,
            links: arcs,
            forms,
            sha256,
        })
    }

    /// The checksum of the loaded file.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// The base form of a verb, when the file knows exactly one.
    fn base(&self, verb: &str) -> Option<&str> {
        match self.forms.get(verb)?.as_slice() {
            [base] => Some(base),
            _ => None,
        }
    }

    /// Append the requested relations that `text` states to `fillers`, in
    /// slots that are not taken. The reply says that nobody read `unread`, so
    /// nothing is said about it here either.
    pub fn extend(
        &self,
        text: &str,
        relations: &[Relation],
        unread: &[extract::Range],
        fillers: &mut Vec<Filler>,
    ) {
        let mut events = clause::events(self, text);
        events.retain(|event| {
            let spans = [&event.subject, &event.verb, &event.object];
            !spans.iter().any(|span| {
                unread
                    .iter()
                    .any(|u| span.start < u.end && u.start < span.end)
            })
        });
        for relation in relations {
            let taken = fillers.iter().filter(|f| f.name == relation.name);
            let mut slot = taken.map(|f| f.slot + 1).max().unwrap_or(0);
            for event in &events {
                let Some(roles) = self.answer(event, relation) else {
                    continue;
                };
                fillers.extend(roles.map(|(role, span)| Filler {
                    name: relation.name.clone(),
                    slot,
                    role: role.to_owned(),
                    text: text[span.clone()].to_owned(),
                    score: SCORE,
                    start: span.start,
                    end: span.end,
                    source: Source::Tagger,
                }));
                slot += 1;
            }
        }
    }

    /// Each role of `relation` with its span, when `event` is one.
    fn answer<'a>(
        &self,
        event: &'a Event,
        relation: &Relation,
    ) -> Option<impl Iterator<Item = (&'static str, &'a Range<usize>)> + use<'a>> {
        let spans = [&event.subject, &event.verb, &event.object];
        let roles = if has_roles(relation, &ACTION) && !event.passive {
            ACTION.map(Some)
        } else if has_roles(relation, &PAIR) && self.is_named(event, &relation.name) {
            [Some(PAIR[0]), None, Some(PAIR[1])]
        } else {
            return None;
        };
        let roles = roles.into_iter().zip(spans);
        Some(roles.filter_map(|(role, span)| Some((role?, span))))
    }

    /// Whether `name` says what happened: "own", "owns" or "owned" when the
    /// text says "owned".
    fn is_named(&self, event: &Event, name: &str) -> bool {
        let name = name.replace('_', " ").to_lowercase();
        let words: Vec<_> = name.split_whitespace().collect();
        let name = words.join(" ");
        // "offered" is not what Kim did in "Kim was offered a job", but
        // "managed by" is what holds in "Kim was managed by Lee".
        if event.passive {
            return words.len() > 1 && name == event.phrase;
        }
        if name == event.phrase || name == event.base {
            return true;
        }
        // Only the -s form stands for every tense. "visited" does not say
        // that somebody visits.
        let Some((verb, rest)) = words.split_first() else {
            return false;
        };
        let base = self.base(verb).filter(|_| verb.ends_with('s'));
        base.is_some_and(|base| [&[base], rest].concat().join(" ") == event.base)
    }
}

fn has_roles(relation: &Relation, roles: &[&str]) -> bool {
    relation.roles.len() == roles.len()
        && roles.iter().all(|r| relation.roles.iter().any(|x| x == r))
}

//! Module: Who can see which part of the graph, decided by tags.
//! Correctness: Correct when nothing is visible without a positive grant, when
//! a denied node cannot be traversed rather than merely hidden from the
//! result, and when a truncated evaluation is refused instead of trusted.
//! Last revised: 2026-09-06
//! Last changed: New.
//!
//! # Why tags rather than a sensitivity level
//!
//! Confidentiality here is categorical, not ordered. Finance and engineering
//! are not above or below one another and HR is not "more secret" so much as
//! different. A level would force an ordering that does not exist, and there
//! is no level in this system to reuse: access is scoped by `tenant_id`, and
//! `Tier` is about curation — `tiers.rs` says Wisdom means someone vouched for
//! an item, never that it was verified.
//!
//! `tag(Entity, Name)` is already a fact the loader emits, so this is a new
//! use of an existing relation rather than a new relation.
//!
//! # Why a grant must be positive
//!
//! The obvious reading of "finance and engineering but not HR" is
//! `visible(X) :- node(X), not tag(X, "hr")`. That grants everything which is
//! not HR: untagged items, items carrying a tag nobody anticipated, and every
//! tag created after the rule was written. Absence of a deny is not
//! permission, so a grant is required and a deny subtracts from it.
//!
//! # Why visibility constrains the walk, not the answer
//!
//! `related(A, B) :- edge(A, X), edge(X, B)` with an HR-tagged `X` tells the
//! caller that two items are related THROUGH something they may not see. No HR
//! row is returned and the disclosure has still happened, because the path is
//! the disclosure. So every hop requires its target to be visible, and a walk
//! that leaves the visible set does not come back.
//!
//! `sharing.rs` makes this same argument for its tier floor and generates the
//! same rule shape. This is that shape, keyed on tags.
//!
//! Decisions in `ferrosa-suite/specs/knowledge-assist/adr-011-tag-based-subgraph-authorization.md`.

use std::collections::BTreeSet;

use uuid::Uuid;

use crate::datalog::{Completeness, evaluate_checked, parse_rule};
use crate::types::{FactSet, Term};

/// The most hops a grant may walk.
///
/// Bounded because each hop is one generated rule and the walk is what makes
/// this expensive. Deliberately small: a grant that needs to reach further is
/// a grant that should name more seeds.
pub const MAX_HOPS: usize = 6;

/// What went wrong, in the caller's terms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    /// No grant was supplied. Distinct from "granted nothing": an empty grant
    /// set is a caller mistake, not a policy that denies everything.
    NoGrant,
    /// More hops than `MAX_HOPS`.
    TooManyHops { asked: usize },
    /// A generated rule did not parse. Cannot happen from caller input alone;
    /// it means this module generated something the engine rejects.
    Rule { body: String, message: String },
    /// The fixpoint did not settle, so the answer is a prefix. Refused rather
    /// than returned: an under-derived `denied` widens access.
    Truncated { detail: String },
    /// A scope tag that cannot be written into a rule as it is. Refused, never
    /// rewritten: stripping the offending character turns a denial of one tag
    /// into a denial of a different one and leaves the original visible.
    UnsafeTag { tag: String },
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoGrant => write!(f, "no grant supplied; a grant must be positive"),
            Self::TooManyHops { asked } => {
                write!(f, "{asked} hops requested, limit is {MAX_HOPS}")
            }
            Self::Rule { body, message } => write!(f, "generated rule rejected: {body}: {message}"),
            Self::Truncated { detail } => {
                write!(
                    f,
                    "authorization evaluation did not settle ({detail}); refusing"
                )
            }
            Self::UnsafeTag { tag } => write!(
                f,
                "tag {tag:?} contains a quote, backslash or control character and cannot be \
                 written into an access rule; refusing rather than rewriting it"
            ),
        }
    }
}

/// One caller's reach into the graph.
#[derive(Debug, Clone)]
pub struct TagGrant {
    /// Tags this caller may see. Empty is an error, never "see everything".
    grant: BTreeSet<String>,
    /// Tags that remove visibility even when a grant would allow it.
    deny: BTreeSet<String>,
    /// Where the walk starts.
    seeds: Vec<Uuid>,
    /// How far it may walk.
    hops: usize,
}

impl TagGrant {
    pub fn new(
        grant: impl IntoIterator<Item = String>,
        deny: impl IntoIterator<Item = String>,
        seeds: Vec<Uuid>,
        hops: usize,
    ) -> Result<Self, AccessError> {
        let grant: BTreeSet<String> = grant.into_iter().collect();
        let deny: BTreeSet<String> = deny.into_iter().collect();
        if grant.is_empty() {
            return Err(AccessError::NoGrant);
        }
        if hops > MAX_HOPS {
            return Err(AccessError::TooManyHops { asked: hops });
        }
        // Before anything is built from them. A tag that is refused here can
        // never reach `quote`, so `quote` has nothing to rewrite.
        for tag in grant.iter().chain(deny.iter()) {
            validate_scope_tag(tag)?;
        }
        Ok(Self {
            grant,
            deny,
            seeds,
            hops,
        })
    }

    /// The rules this grant becomes.
    ///
    /// Generated as text and run by the same engine as every other inference,
    /// so a grant can be read, audited and explained the way a rule is —
    /// rather than being a walk written in Rust that only this module
    /// understands.
    pub fn as_datalog(&self) -> Vec<String> {
        let mut rules = Vec::new();

        // Deny first. It lands in an earlier stratum than `visible` because
        // `visible` reads `not denied`, which is the ordering the engine
        // derives on its own — and the ordering that keeps a truncated
        // evaluation from widening access.
        for tag in &self.deny {
            rules.push(format!("denied(E) :- tag(E, {}).", quote(tag)));
        }

        // A grant is positive: an item is visible because a tag says so, never
        // because no tag said otherwise.
        for tag in &self.grant {
            if self.deny.is_empty() {
                rules.push(format!("visible(E) :- tag(E, {}).", quote(tag)));
            } else {
                rules.push(format!(
                    "visible(E) :- tag(E, {}), not denied(E).",
                    quote(tag)
                ));
            }
        }

        // Hop zero: a seed that is not itself visible reaches nothing. A grant
        // whose own subject is excluded shares nothing, which is the honest
        // reading of such a grant rather than an edge case.
        rules.push("reach_0(E) :- seed(E), visible(E).".to_owned());

        // Every hop requires its TARGET to be visible. This is the line that
        // makes a denied node untraversable rather than merely unreturned.
        for hop in 1..=self.hops {
            rules.push(format!(
                "reach_{hop}(Y) :- reach_{}(X), edge(X, _, Y), visible(Y).",
                hop - 1
            ));
        }

        for hop in 0..=self.hops {
            rules.push(format!("reachable(E) :- reach_{hop}(E)."));
        }
        rules
    }

    /// Everything this grant can see, given the graph as facts.
    ///
    /// `tag/2` and `edge/3` come from the caller; the seeds are added here so a
    /// grant cannot be evaluated against seeds other than its own.
    pub fn resolve(&self, graph: &FactSet, max_facts: usize) -> Result<Vec<Uuid>, AccessError> {
        let bodies = self.as_datalog();
        let mut rules = Vec::with_capacity(bodies.len());
        for body in &bodies {
            rules.push(parse_rule(body).map_err(|error| AccessError::Rule {
                body: body.clone(),
                message: error.to_string(),
            })?);
        }

        let mut facts = graph.clone();
        for seed in &self.seeds {
            facts.insert("seed", vec![Term::Const(*seed)]);
        }

        // Iteration budget. The first instinct is one round per rule, since
        // the program is a fixed chain. That is too tight: `max_iterations` is
        // spent ACROSS strata from one shared pot, and the deny, grant, hop and
        // collector rules do not all land in the same stratum. A budget sized
        // to just fit today's shape turns any added rule into a refusal.
        //
        // Refusing is the safe direction — `Truncated` denies rather than
        // grants — but a legitimate grant refused for an arithmetic reason is
        // still a bug, and from outside it looks exactly like a policy
        // decision. So: two rounds per rule plus headroom. Runaway is not what
        // this bounds; `max_facts` is what stops real work.
        let iteration_budget = rules.len() * 2 + 8;
        // An unstratifiable access program is refused, which denies. The
        // program is generated here, so that is this module's bug, reported
        // as the generated rules being rejected.
        let (derived, _, completeness) = evaluate_checked(
            &rules,
            &facts,
            iteration_budget,
            max_facts,
            jiff::Timestamp::now(),
        )
        .map_err(|error| AccessError::Rule {
            body: bodies.join(" "),
            message: error.to_string(),
        })?;

        // Refuse a prefix. An under-derived `denied` makes `not denied(E)`
        // match rows it should not, so a truncated authorization grants MORE
        // than the policy says. There is no safe way to use this answer.
        if !completeness.is_settled() {
            return Err(AccessError::Truncated {
                detail: match completeness {
                    Completeness::Truncated { exhausted, stratum } => {
                        format!("{exhausted:?} exhausted at stratum {stratum}")
                    }
                    Completeness::Settled => unreachable!("guarded by is_settled"),
                },
            });
        }

        let mut seen = BTreeSet::new();
        for row in derived.get("reachable").into_iter().flatten() {
            if let Some(Term::Const(id)) = row.first() {
                seen.insert(*id);
            }
        }
        Ok(seen.into_iter().collect())
    }
}

/// Whether a tag may appear in a scope (a grant, a deny, or a wanted tag).
///
/// A tag becomes a quoted literal inside a generated access rule, so a quote or
/// a backslash would end or escape that literal, and a control character would
/// break the rule text. There is no legitimate tag with one. Refuse it: the
/// alternative, removing the character, turns a denial of `a"b` into a denial of
/// `ab` and leaves the tag that was meant to be denied visible.
pub fn validate_scope_tag(tag: &str) -> Result<(), AccessError> {
    if tag.chars().any(|c| c == '"' || c == '\\' || c.is_control()) {
        return Err(AccessError::UnsafeTag {
            tag: tag.to_owned(),
        });
    }
    Ok(())
}

/// Quote a tag for embedding in a rule body.
///
/// Rejecting a quote rather than escaping it: a tag containing one has no
/// legitimate use here, and an escaping bug in a string that becomes an ACCESS
/// RULE is the kind of defect that grants rather than errors.
///
/// Writes the tag exactly as given. `TagGrant::new` has already refused any tag
/// `validate_scope_tag` rejects; if one ever got here anyway, the rule would
/// fail to parse and the grant would be refused, rather than a character being
/// silently dropped.
fn quote(tag: &str) -> String {
    debug_assert!(
        validate_scope_tag(tag).is_ok(),
        "unvalidated scope tag reached quote: {tag:?}"
    );
    format!("\"{tag}\"")
}

#[cfg(test)]
mod tests {
    //! Access control by tag: what a grant reaches, and what it must not.
    //!
    //! The two tests that carry the weight are `path_through_denied_node_*`. A
    //! naive implementation that filters denied rows out of the RESULT passes
    //! every other test here and fails those two, which is why they exist.
    //!
    //! These live in the module rather than in `tests/` on purpose. The
    //! coverage gate runs `--lib --bins`, which never compiles `tests/*.rs`,
    //! so as an integration test every one of these lines counted against
    //! coverage while proving nothing to it. They need no cluster and no
    //! async runtime, so there was never a reason for them to sit outside.

    use super::*;
    use crate::types::{FactSet, Term};

    use uuid::Uuid;

    /// A graph as the loader would emit it: `tag/2` per tag, `edge/3` per edge.
    struct Graph {
        facts: FactSet,
    }

    impl Graph {
        fn new() -> Self {
            Self {
                facts: FactSet::new(),
            }
        }
        fn node(&mut self, id: Uuid, tags: &[&str]) -> &mut Self {
            self.facts.insert("node", vec![Term::Const(id)]);
            for t in tags {
                self.facts.insert(
                    "tag",
                    vec![Term::Const(id), Term::ConstStr((*t).to_owned())],
                );
            }
            self
        }
        fn edge(&mut self, a: Uuid, b: Uuid) -> &mut Self {
            self.facts.insert(
                "edge",
                vec![
                    Term::Const(a),
                    Term::ConstStr("links".to_owned()),
                    Term::Const(b),
                ],
            );
            self
        }
    }

    fn grant(g: &[&str], d: &[&str], seeds: Vec<Uuid>, hops: usize) -> TagGrant {
        TagGrant::new(
            g.iter().map(|s| (*s).to_owned()),
            d.iter().map(|s| (*s).to_owned()),
            seeds,
            hops,
        )
        .expect("grant is well formed")
    }

    #[test]
    fn a_grant_reaches_what_it_is_granted() {
        let (fin, eng) = (Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(fin, &["finance"]).node(eng, &["engineering"]);
        g.edge(fin, eng);

        let seen = grant(&["finance", "engineering"], &[], vec![fin], 2)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(seen.contains(&fin) && seen.contains(&eng));
    }

    #[test]
    fn an_untagged_node_is_not_visible() {
        // Default-deny. `not tag(X,"hr")` would make this node visible, which is
        // the failure mode this whole shape exists to avoid.
        let (fin, untagged) = (Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(fin, &["finance"]).node(untagged, &[]);
        g.edge(fin, untagged);

        let seen = grant(&["finance"], &[], vec![fin], 2)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(seen.contains(&fin));
        assert!(
            !seen.contains(&untagged),
            "an untagged node was reachable; the grant is not default-deny"
        );
    }

    #[test]
    fn a_tag_outside_the_grant_is_not_visible() {
        let (fin, hr) = (Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(fin, &["finance"]).node(hr, &["hr"]);
        g.edge(fin, hr);

        let seen = grant(&["finance"], &[], vec![fin], 2)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(!seen.contains(&hr), "an ungranted tag was reachable");
    }

    #[test]
    fn a_deny_beats_a_grant_on_the_same_node() {
        // A node carrying both tags is denied: deny subtracts from grant, and
        // lands in an earlier stratum so it settles first.
        let both = Uuid::new_v4();
        let mut g = Graph::new();
        g.node(both, &["finance", "hr"]);

        let seen = grant(&["finance"], &["hr"], vec![both], 1)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(seen.is_empty(), "deny did not override grant: {seen:?}");
    }

    #[test]
    fn path_through_denied_node_derives_nothing() {
        // finance -> hr -> finance. Both endpoints are granted; the bridge is
        // denied. Filtering denied rows from the RESULT would return both finance
        // nodes and leak that they are related through HR. Constraining the walk
        // does not.
        let (a, bridge, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(a, &["finance"])
            .node(bridge, &["hr"])
            .node(c, &["finance"]);
        g.edge(a, bridge).edge(bridge, c);

        let seen = grant(&["finance"], &["hr"], vec![a], MAX_HOPS)
            .resolve(&g.facts, 10_000)
            .expect("settles");

        assert!(seen.contains(&a), "the seed itself should be visible");
        assert!(!seen.contains(&bridge), "the denied bridge was returned");
        assert!(
            !seen.contains(&c),
            "reached a node THROUGH a denied bridge — visibility is filtering the \
             result rather than constraining the walk"
        );
    }

    #[test]
    fn path_through_ungranted_node_derives_nothing() {
        // Same shape, but the bridge is merely untagged rather than explicitly
        // denied. Default-deny has to stop this too, or "deny" becomes the only
        // thing that protects anything.
        let (a, bridge, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(a, &["finance"])
            .node(bridge, &[])
            .node(c, &["finance"]);
        g.edge(a, bridge).edge(bridge, c);

        let seen = grant(&["finance"], &[], vec![a], MAX_HOPS)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(!seen.contains(&c), "reached through an untagged bridge");
    }

    #[test]
    fn a_reachable_path_wholly_inside_the_grant_still_works() {
        // The counterweight to the two tests above: if this fails, they could be
        // passing because nothing is ever reachable.
        let (a, mid, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(a, &["finance"])
            .node(mid, &["engineering"])
            .node(c, &["finance"]);
        g.edge(a, mid).edge(mid, c);

        let seen = grant(&["finance", "engineering"], &["hr"], vec![a], MAX_HOPS)
            .resolve(&g.facts, 10_000)
            .expect("settles");
        assert!(
            seen.contains(&c),
            "a fully permitted path did not connect; the other tests may be vacuous"
        );
    }

    #[test]
    fn an_empty_grant_is_an_error_not_permission() {
        let err = TagGrant::new(Vec::<String>::new(), vec![], vec![Uuid::new_v4()], 1)
            .expect_err("empty grant must not be accepted");
        assert_eq!(err, AccessError::NoGrant);
    }

    #[test]
    fn hops_are_bounded() {
        let err = TagGrant::new(
            vec!["finance".to_owned()],
            vec![],
            vec![Uuid::new_v4()],
            MAX_HOPS + 1,
        )
        .expect_err("must refuse more hops than the limit");
        assert!(matches!(err, AccessError::TooManyHops { .. }));
    }

    #[test]
    fn a_truncated_evaluation_is_refused_not_returned() {
        // A fact budget too small to settle. The answer would be a prefix, and an
        // under-derived `denied` grants MORE, so it must not be usable at all.
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut g = Graph::new();
        g.node(a, &["finance"]).node(b, &["finance"]);
        g.edge(a, b);

        let err = grant(&["finance"], &["hr"], vec![a], MAX_HOPS)
            .resolve(&g.facts, 1)
            .expect_err("a truncated authorization must be refused");
        assert!(
            matches!(err, AccessError::Truncated { .. }),
            "expected refusal, got {err:?}"
        );
    }

    #[test]
    fn a_deep_grant_at_the_hop_limit_still_settles() {
        // Regression guard for the iteration budget. `max_iterations` is spent
        // across strata, so a budget sized to the rule count alone starves a
        // legitimate deep grant and refuses it. That fails closed, but a real
        // grant refused for an arithmetic reason is still a bug — and one that
        // looks exactly like a policy decision from outside.
        let ids: Vec<Uuid> = (0..=MAX_HOPS).map(|_| Uuid::new_v4()).collect();
        let mut g = Graph::new();
        for id in &ids {
            g.node(*id, &["finance"]);
        }
        for pair in ids.windows(2) {
            g.edge(pair[0], pair[1]);
        }

        let seen = grant(&["finance"], &["hr"], vec![ids[0]], MAX_HOPS)
            .resolve(&g.facts, 100_000)
            .expect("a chain exactly MAX_HOPS long must settle, not be refused");
        assert!(
            seen.contains(ids.last().expect("non-empty")),
            "the far end of a fully permitted chain was not reached"
        );
        assert_eq!(
            seen.len(),
            ids.len(),
            "every node on the chain should be visible"
        );
    }

    /// These strings are not debug output. `Truncated` is interpolated into
    /// the summary a model reads aloud, and `NoGrant` explains a refusal to
    /// whoever hit it -- so each has to say which of the four happened.
    #[test]
    fn every_refusal_says_which_one_it_was() {
        let shown = [
            AccessError::NoGrant.to_string(),
            AccessError::TooManyHops { asked: 99 }.to_string(),
            AccessError::Rule {
                body: "bad(X) :-".to_owned(),
                message: "unparseable".to_owned(),
            }
            .to_string(),
            AccessError::Truncated {
                detail: "budget".to_owned(),
            }
            .to_string(),
        ];

        assert!(shown[0].contains("grant"), "{}", shown[0]);
        assert!(
            shown[1].contains("99") && shown[1].contains(&MAX_HOPS.to_string()),
            "{}",
            shown[1]
        );
        assert!(
            shown[2].contains("bad(X) :-") && shown[2].contains("unparseable"),
            "{}",
            shown[2]
        );
        assert!(shown[3].contains("budget"), "{}", shown[3]);

        let distinct: std::collections::BTreeSet<&str> = shown.iter().map(String::as_str).collect();
        assert_eq!(distinct.len(), shown.len(), "two refusals read the same");
    }

    // ---- a scope tag is refused, never rewritten -------------------------

    fn refused(grant: &[&str], deny: &[&str]) -> Option<AccessError> {
        TagGrant::new(
            grant.iter().map(|t| (*t).to_owned()),
            deny.iter().map(|t| (*t).to_owned()),
            vec![],
            1,
        )
        .err()
    }

    #[test]
    fn a_deny_tag_with_a_quote_is_refused_not_rewritten() {
        let error = refused(&["finance"], &["a\"b"]).expect("must be refused");
        assert_eq!(error, AccessError::UnsafeTag { tag: "a\"b".into() });
    }

    #[test]
    fn a_grant_tag_with_a_backslash_is_refused() {
        assert_eq!(
            refused(&["fin\\ance"], &[]),
            Some(AccessError::UnsafeTag {
                tag: "fin\\ance".into()
            })
        );
    }

    #[test]
    fn a_tag_with_a_newline_or_control_character_is_refused() {
        for bad in ["a\nb", "a\rb", "a\u{0}b", "a\tb"] {
            assert!(
                matches!(
                    refused(&["ok"], &[bad]),
                    Some(AccessError::UnsafeTag { .. })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_ordinary_tag_is_accepted_and_written_verbatim() {
        let grant = TagGrant::new(
            [
                "finance".to_owned(),
                "q3-review".to_owned(),
                "team:ops".to_owned(),
            ],
            ["hr".to_owned()],
            vec![],
            1,
        )
        .expect("ordinary tags are fine");
        let rules = grant.as_datalog().join("\n");
        for tag in ["finance", "q3-review", "team:ops", "hr"] {
            assert!(
                rules.contains(&format!("\"{tag}\"")),
                "{tag} must appear as written: {rules}"
            );
        }
    }

    #[test]
    fn the_refusal_names_the_tag_and_says_it_was_not_rewritten() {
        let text = AccessError::UnsafeTag { tag: "a\"b".into() }.to_string();
        assert!(text.contains("a\\\"b") || text.contains("a\"b"), "{text}");
        assert!(text.contains("refusing"), "{text}");
    }

    #[test]
    fn unicode_and_punctuation_that_are_not_quotes_stay_valid() {
        for ok in ["café", "日本語", "a.b", "a/b", "a b", "a'b", "#tag", "100%"] {
            assert!(validate_scope_tag(ok).is_ok(), "{ok:?}");
        }
    }
}

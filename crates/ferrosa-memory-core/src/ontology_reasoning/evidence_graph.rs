//! Dream-only evidence links. Never promote a model proposal or a conversational
//! continuation to an asserted relationship. Every link has a source revision.
pub(crate) mod turns;
use super::*;
use anyhow::Result;
/// Dream links evidence as soon as there is an extraction server to ask.
pub(crate) fn enabled() -> bool {
    crate::models::current().extractor.is_some()
}
pub(super) fn hint(c: &Claim) -> bool {
    c.predicate.starts_with("ev:")
}
pub(super) fn turn(id: Uuid) -> String {
    format!("urn:turn:{id}")
}

fn labels(text: &str) -> Vec<String> {
    let t = norm(text);
    let words = t
        .split(|c: char| !c.is_alphanumeric())
        .collect::<BTreeSet<_>>();
    let mut labels = registry::definitions()
        .iter()
        .filter(|(_, d)| {
            d.forms
                .iter()
                .chain(&d.roles)
                .chain(&d.lemmas)
                .any(|w| predicate_match(&words, w))
        })
        .map(|(name, _)| name.replace('_', " "))
        .collect::<Vec<_>>();
    if labels.is_empty() {
        labels.extend(["related to".to_owned(), "participates in".to_owned()]);
    }
    labels
}

/// Whether a speaker who says `words` means themselves.
fn oneself(words: &str) -> bool {
    matches!(norm(words).as_str(), "i" | "i'm" | "i've" | "me" | "myself")
}

fn canonical_span(p: &Profile, kind: &str, text: &str, speaker: &str) -> Option<String> {
    if oneself(text) {
        return Some(norm(speaker));
    }
    let mut raw = norm(text);
    if matches!(
        raw.as_str(),
        "you"
            | "your"
            | "they"
            | "them"
            | "we"
            | "he"
            | "she"
            | "him"
            | "her"
            | "it"
            | "this"
            | "that"
            | "us"
            | "someone"
            | "everyone"
    ) {
        return None;
    }
    if !matches!(kind, "person" | "organization") && !text.starts_with(char::is_uppercase) {
        if let Some((article, rest)) = raw.split_once(' ')
            && matches!(article, "the" | "a" | "an")
        {
            raw = rest.into();
        }
        if let Some(label) = p.noun_aliases.get(&raw) {
            raw = norm(label);
        }
    }
    (!raw.is_empty() && raw.len() <= 160 && !raw.starts_with("urn:")).then_some(raw)
}

fn link(row: &EntityEntry, a: &str, p: &str, b: &str) -> Claim {
    Claim {
        subject: a.into(),
        predicate: format!("ev:{p}"),
        object: b.into(),
        surprise: 0,
        observation: None,
        spellings: BTreeMap::new(),
        witnesses: vec![(row.entity_id, content_hash(&row.context_snippet))],
    }
}

struct Span<'a> {
    task: &'a str,
    role: &'a str,
    slot: u64,
    text: &'a str,
    score: f64,
}
fn checked<'a>(a: &'a Value, source: &str) -> Option<Span<'a>> {
    let (start, end) = (
        usize::try_from(a[5].as_u64()?).ok()?,
        usize::try_from(a[6].as_u64()?).ok()?,
    );
    let text = a[3].as_str()?;
    let score = a[4].as_f64()?;
    if text.trim().is_empty()
        || source.get(start..end) != Some(text)
        || !(0.60..=1.).contains(&score)
    {
        return None;
    }
    Some(Span {
        task: a[0].as_str()?,
        role: a[2].as_str()?,
        slot: a[1].as_u64()?,
        text,
        score,
    })
}

fn extract(
    p: &Profile,
    row: &EntityEntry,
    speaker: &str,
    source: &str,
    reply: &Value,
    labels: &[String],
) -> Vec<Claim> {
    let id = turn(row.entity_id);
    let actor = norm(speaker);
    let mut links = BTreeSet::from([(actor.clone(), "said".into(), id.clone())]);
    let mut pairs = BTreeMap::<(&str, u64), BTreeMap<&str, BTreeSet<String>>>::new();
    for span in reply["spans"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| checked(a, source))
    {
        let Some(label) = canonical_span(p, span.role, span.text, speaker) else {
            continue;
        };
        if span.task == "entities" {
            if label == actor {
                continue;
            }
            let role = if matches!(span.role, "person" | "organization") {
                "refers_to"
            } else {
                "about"
            };
            links.insert((id.clone(), role.into(), label));
        } else if span.score >= 0.85 && labels.iter().any(|name| name == span.task) {
            pairs
                .entry((span.task, span.slot))
                .or_default()
                .entry(span.role)
                .or_default()
                .insert(label);
        }
    }
    for ((pred, _), slots) in pairs {
        let (Some(head), Some(tail)) = (slots.get("head"), slots.get("tail")) else {
            continue;
        };
        if head.len() != 1 || tail.len() != 1 {
            continue;
        }
        let (a, b) = (head.first().unwrap(), tail.first().unwrap());
        if a == b || !(a == &actor || b == &actor) {
            continue;
        }
        links.insert((
            a.clone(),
            format!("proposal:{}", pred.replace(' ', "_")),
            b.clone(),
        ));
    }
    links
        .into_iter()
        .map(|(a, r, b)| link(row, &a, &r, &b))
        .collect()
}

pub(super) async fn collect(
    p: &Profile,
    entry: &EntityEntry,
    output: &mut Vec<Claim>,
) -> Result<()> {
    let Some((speaker, body)) = structure::dialogue(entry) else {
        return Ok(());
    };
    let text = format!("{speaker}: {body}");
    let labels = labels(&body);
    let answer = planner::extraction::evidence(&text, &labels).await?;
    output.extend(extract(p, entry, &speaker, &text, &answer, &labels));
    Ok(())
}

// Key dialogue turns by their explicit message sequence. Never bridge gaps,
// duplicate sequence numbers or unrelated conversations by insertion order.
pub(super) fn remember(c: &rusqlite::Connection, row: &EntityEntry) -> Result<()> {
    let Some((speaker, body)) = structure::dialogue(row) else {
        return Ok(());
    };
    let data: Value = serde_json::from_str(&row.context_snippet)?;
    let Some(session) = data["session_id"].as_str().filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    let Some(seq) = data["sequence"]
        .as_i64()
        .or_else(|| data["id"].as_str()?.rsplit_once(':')?.1.parse().ok())
    else {
        return Ok(());
    };
    let cue = body.split(|c: char| !c.is_alphanumeric()).take(6).any(|t| {
        matches!(
            norm(t).as_str(),
            "it" | "that"
                | "those"
                | "this"
                | "also"
                | "too"
                | "yes"
                | "yeah"
                | "they"
                | "them"
                | "its"
        )
    });
    c.execute(
        "INSERT INTO dialogue VALUES(?,?,?,?,?,?,?)",
        rusqlite::params![
            session,
            seq,
            speaker,
            row.entity_id,
            content_hash(&row.context_snippet),
            cue,
            body.trim_end().ends_with('?')
        ],
    )?;
    Ok(())
}
pub(super) fn continuations(
    c: &rusqlite::Connection,
    mut put: impl FnMut(Claim) -> Result<()>,
) -> Result<()> {
    let mut q=c.prepare("WITH ordered AS (SELECT *,count(*) OVER(PARTITION BY session,seq) AS n FROM dialogue)
    SELECT a.id,a.rev,b.id,b.rev FROM ordered a JOIN ordered b ON a.session=b.session AND a.seq=b.seq+1
    WHERE a.n=1 AND b.n=1 AND (a.cue OR (a.speaker!=b.speaker AND b.question))")?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        let (a, b) = (row.get(0)?, row.get(2)?);
        put(Claim {
            subject: turn(a),
            object: turn(b),
            predicate: "ev:continuation_of".into(),
            surprise: 0,
            observation: None,
            spellings: BTreeMap::new(),
            witnesses: vec![(a, row.get(1)?), (b, row.get(3)?)],
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn message(id: &str, body: &str) -> EntityEntry {
        EntityEntry {
            entity_id: Uuid::new_v4(),
            context_snippet: json!({"speaker":"Ada","content":body,"session_id":"chat","id":id})
                .to_string(),
            ..Default::default()
        }
    }
    #[test]
    fn exact_spans_aliases_and_proposals_are_retrieval_only() {
        let mut p = Profile::default();
        p.noun_aliases.insert("bicycle".into(), "bike".into());
        let e = message("s:1", "I own a bicycle.");
        let reply = json!({"spans":[
            ["entities",0,"object","bicycle",0.95,13,20],
            ["entities",0,"person","Bob",0.98,0,3],
            ["owns",0,"head","Ada",0.99,0,3],
            ["owns",0,"tail","bicycle",0.99,13,20],
            ["owns",1,"tail","bike",0.99,13,20]
        ]});
        let edges = extract(
            &p,
            &e,
            "Ada",
            "Ada: I own a bicycle.",
            &reply,
            &["owns".into()],
        );
        assert!(
            edges
                .iter()
                .any(|c| c.predicate == "ev:about" && c.object == "bike")
        );
        assert!(
            edges
                .iter()
                .any(|c| c.predicate == "ev:proposal:owns" && c.subject == "ada")
        );
        assert!(!edges.iter().any(|c| c.object == "bob"));
        let mut f = FactSet::new();
        project_edges(&edges, &mut f);
        assert!(f.get("ontology_relation").is_none());
        assert_eq!(f.get("ontology_evidence").unwrap().len(), 3);
    }
    #[test]
    fn names_and_unresolved_pronouns_do_not_use_noun_aliases() {
        let mut p = Profile::default();
        p.noun_aliases.insert("rose".into(), "flower".into());
        assert_eq!(
            canonical_span(&p, "person", "Rose", "Ada").as_deref(),
            Some("rose")
        );
        assert!(canonical_span(&p, "person", "they", "Ada").is_none());
        assert_eq!(
            canonical_span(&p, "person", "I", "Ada").as_deref(),
            Some("ada")
        );
    }
    #[test]
    fn ordered_continuations_cross_pages_but_not_gaps_or_ambiguous_positions() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(pages::SCHEMA).unwrap();
        for id in ["s:4", "s:2", "s:1", "s:5", "s:5", "s:6"] {
            remember(&db, &message(id, "That was great")).unwrap();
        }
        let mut edges = vec![];
        continuations(&db, |edge| {
            edges.push(edge);
            Ok(())
        })
        .unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].witnesses.len(), 2);
    }
}

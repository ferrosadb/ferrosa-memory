//! Disk-backed breadth-first nomination, one shortest path per node. Traversal
//! may follow an edge backwards but its reported predicate never changes.
//! No co-occurrence walk entails a new predicate.
use super::*;
use crate::dream_pipeline::scratch::ScratchDb;
use anyhow::Result;
use rusqlite::{Connection, params};
const SCHEMA: &str = "
CREATE TABLE edge(id INTEGER PRIMARY KEY,a TEXT,b TEXT,quality INTEGER,body BLOB);
CREATE INDEX by_a ON edge(a);
CREATE INDEX by_b ON edge(b);
CREATE TABLE seen(node TEXT PRIMARY KEY,level INTEGER,via INTEGER,parent TEXT);
CREATE INDEX depth ON seen(level);
CREATE TABLE reached(id INTEGER PRIMARY KEY,level INTEGER,via TEXT);";
pub(in crate::ontology_reasoning) struct Graph(ScratchDb);
impl Graph {
    pub(in crate::ontology_reasoning) async fn new() -> Result<Self> {
        Ok(Self(ScratchDb::new(SCHEMA).await?))
    }
    pub(in crate::ontology_reasoning) async fn add(
        &self,
        plan: &Plan,
        claims: Vec<Claim>,
    ) -> Result<()> {
        let batch = claims
            .into_iter()
            .filter(|c| {
                !c.witnesses.is_empty()
                    && c.subject != c.object
                    && !c
                        .observation
                        .as_ref()
                        .is_some_and(|o| o.participant().is_none())
            })
            .map(|c| {
                let score = if c.predicate == "ev:said" || c.predicate == "ev:continuation_of" {
                    -1
                } else if plan.matches(&c, &plan.words) {
                    3
                } else if plan.matches(&c, &plan.lexicon.synonyms) {
                    2
                } else if plan.matches(&c, &plan.lexicon.antonyms) {
                    1
                } else {
                    0
                };
                (
                    plan.anchored(&c.subject),
                    plan.anchored(&c.object),
                    score,
                    c,
                )
            })
            .collect::<Vec<_>>();
        self.0
            .run(move |conn| {
                let tx = conn.transaction()?;
                for (a, b, score, c) in batch {
                    // A compound object can be found through a shared noun.
                    // Preserve the original phrase and witness. These index
                    // terms are never inserted into the assertion store.
                    if !evidence_graph::hint(&c)
                        && c.object.contains(' ')
                        && !c.object.starts_with("urn:")
                    {
                        for word in tokens(&c.object).filter(|w| w.len() >= 5) {
                            let mut term = c.clone();
                            term.subject = c.object.clone();
                            term.predicate = "mentions_term".into();
                            term.object = word.to_owned();
                            term.surprise = 0;
                            tx.execute(
                                "INSERT INTO edge(a,b,quality,body) VALUES(?,?,0,?)",
                                params![term.subject, term.object, serde_json::to_vec(&term)?],
                            )?;
                        }
                    }
                    for (flag, node) in [(a, &c.subject), (b, &c.object)] {
                        if flag {
                            tx.execute("INSERT OR IGNORE INTO seen VALUES(?,0,NULL,NULL)", [node])?;
                        }
                    }
                    tx.execute(
                        "INSERT INTO edge(a,b,quality,body) VALUES(?,?,?,?)",
                        params![c.subject, c.object, score, serde_json::to_vec(&c)?],
                    )?;
                }
                tx.commit()?;
                Ok(())
            })
            .await
    }
    pub(in crate::ontology_reasoning) async fn paths(
        self,
        hops: usize,
        limit: usize,
    ) -> Result<Vec<Vec<Claim>>> {
        self.0.run(move |c| walk(c, hops, limit)).await
    }
}
fn walk(c: &Connection, hops: usize, limit: usize) -> Result<Vec<Vec<Claim>>> {
    for d in 1..=i64::try_from(hops)? {
        c.execute(
            "INSERT OR IGNORE INTO reached
            SELECT e.id,?1,s.node FROM seen s JOIN edge e ON (s.node=e.a OR s.node=e.b)
            WHERE s.level=?1-1 ORDER BY e.id,s.node",
            [d],
        )?;
        let count = c.execute(
            "INSERT OR IGNORE INTO seen
            SELECT CASE WHEN e.a=r.via THEN e.b ELSE e.a END,?1,e.id,r.via
            FROM reached r JOIN edge e USING(id) WHERE r.level=?1
            ORDER BY e.quality DESC,e.id",
            [d],
        )?;
        if count == 0 {
            break;
        }
    }
    let mut query = c.prepare(
        "SELECT r.via,e.body FROM reached r JOIN edge e USING(id)
        WHERE e.quality>0 OR (r.level=1 AND e.quality=0) ORDER BY e.quality DESC,r.level,e.id LIMIT ?",
    )?;
    let mut rows = query.query([i64::try_from(limit)?])?;
    let mut paths = vec![];
    while let Some(row) = rows.next()? {
        let mut node: String = row.get(0)?;
        let mut path: Vec<Claim> = vec![serde_json::from_slice(row.get_ref(1)?.as_blob()?)?];
        while path.len() < hops {
            use rusqlite::OptionalExtension;
            let parent: Option<(String, Vec<u8>)> = c
                .query_row(
                    "SELECT parent,body FROM seen JOIN edge ON edge.id=seen.via WHERE node=?",
                    [&node],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((prev, body)) = parent else { break };
            node = prev;
            path.push(serde_json::from_slice(&body)?);
        }
        path.reverse();
        paths.push(path);
    }
    Ok(paths)
}

// Bind the hop number in each join. A missing intermediate witness breaks the
// proof, even if the endpoints are independently present.
pub(super) fn proven(plan: &Plan, path: &[Claim]) -> Result<bool> {
    let mut f = FactSet::new();
    for (i, c) in path.iter().enumerate() {
        let Some((id, _)) = c.witnesses.first() else {
            return Ok(false);
        };
        for (a, b) in [(&c.subject, &c.object), (&c.object, &c.subject)] {
            if i == 0 && plan.anchored(a) {
                f.insert("reach", terms(&["0", a]));
            }
            let mut edge = terms(&[&i.to_string(), a, &(i + 1).to_string(), b]);
            edge.push(Term::Const(*id));
            f.insert("step", edge);
        }
    }
    let rules = [datalog::parse_rule(
        "reach(J,Y) :- reach(I,X), step(I,X,J,Y,W).",
    )?];
    let (facts, _, status) =
        datalog::evaluate_checked(&rules, &f, path.len() + 2, 1024, jiff::Timestamp::now())?;
    Ok(status.is_settled()
        && path.last().is_some_and(|c| {
            [&c.subject, &c.object]
                .iter()
                .any(|end| facts.contains("reach", &terms(&[&path.len().to_string(), end])))
        }))
}
pub(in crate::ontology_reasoning) async fn select<S: Storage + ?Sized>(
    graph: Graph,
    plan: &mut Plan,
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    depth: usize,
) -> Result<Vec<Claim>> {
    let paths = graph.paths(plan.hops, depth).await?;
    let sizes: Vec<_> = paths.iter().map(Vec::len).collect();
    let mut candidates: Vec<_> = paths.into_iter().flatten().collect();
    // Verify in one batched pass. Preserve indices even for stale edges.
    let ids = candidates
        .iter()
        .flat_map(|c| c.witnesses.iter().map(|w| w.0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let live = packet::live(storage, ctx, session, &ids).await?;
    let mut unique = BTreeSet::new();
    let mut selected = Vec::new();
    let mut offset = 0;
    for n in sizes {
        let path = &mut candidates[offset..offset + n];
        offset += n;
        for c in path.iter_mut() {
            c.witnesses.retain(|(id, revision)| {
                live.get(id)
                    .is_some_and(|e| content_hash(&e.context_snippet) == *revision)
            });
        }
        if path
            .iter()
            .any(|c| c.predicate == "ev:continuation_of" && c.witnesses.len() != 2)
            || !proven(plan, path)?
        {
            continue;
        }
        let route = path.iter().map(|c| c.witnesses[0].0).collect::<Vec<_>>();
        if let Some(last) = path.last()
            && (plan.matches(last, &plan.words) || plan.matches(last, &plan.lexicon.synonyms))
        {
            plan.matched.insert(last.witnesses[0].0);
        }
        plan.routes.push(route);
        for c in path.iter() {
            if unique.insert((
                c.subject.clone(),
                c.predicate.clone(),
                c.object.clone(),
                c.witnesses[0].0,
            )) {
                selected.push(c.clone());
            }
        }
    }
    Ok(selected)
}

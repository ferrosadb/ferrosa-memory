//! The sources one grounded search returns, and the check that an answer read
//! from them still cites live, unchanged text.
use super::*;
use crate::{hybrid_search::SearchResult, types::EntityScope};
use anyhow::{Context, Result, ensure};
/// Content hash of every source in a packet.
pub(crate) type Revisions = BTreeMap<Uuid, String>;
/// Source bytes an evidence-only page returns.
const BUDGET: usize = 6000;
/// Source bytes one answered or reranked search may give the reader.
pub(crate) const READER_BYTES: usize = 48 * 1024;
fn expansion(adaptive: bool, contexts: usize, linked: usize) -> usize {
    if !adaptive {
        return 0;
    }
    // One additional short exchange per independent context or path.
    let breadth = contexts.saturating_sub(1).max(linked.saturating_sub(1));
    breadth.saturating_mul(768).min(2 * BUDGET)
}
fn source(e: &EntityEntry) -> Value {
    let v = serde_json::from_str::<Value>(&e.context_snippet).unwrap_or_default();
    let mut item =
        json!({"id":e.entity_id,"text":v["content"].as_str().unwrap_or(&e.context_snippet)});
    for key in ["speaker", "timestamp", "blip_caption"] {
        if let Some(s) = v[key].as_str() {
            item[key] = json!(s);
        }
    }
    if item["blip_caption"].is_string() {
        for key in ["scene", "objects", "actions", "text"] {
            if let Some(s) = v["image_details"][key]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            {
                item["unverified_image_details"][key] =
                    json!(s.chars().take(320).collect::<String>());
            }
        }
    }
    item
}
// Only attach ordering data and derived dates after validating the live source.
fn reader_metadata(item: &mut Value, row: &EntityEntry, hint: Option<&str>) {
    let msg = serde_json::from_str::<Value>(&row.context_snippet).unwrap_or_default();
    let sequence = row.properties["turn_index"]
        .as_u64()
        .or_else(|| row.properties["offset"].as_u64())
        .or_else(|| msg["id"].as_str()?.rsplit_once(':')?.1.parse::<u64>().ok());
    if let Some(n) = sequence {
        item["sequence"] = json!(n);
    }
    let calendar = crate::entity_multihop::turns::reader::calendar_hint(hint).or_else(|| {
        crate::temporal::relative_date_hint(item["timestamp"].as_str()?, item["text"].as_str()?)
    });
    if let Some(cue) = calendar {
        item["calendar"] = json!(cue);
    }
}

pub(crate) async fn live<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    ids: &[Uuid],
) -> Result<BTreeMap<Uuid, EntityEntry>> {
    let mut rows = BTreeMap::new();
    for chunk in ids.chunks(32) {
        for e in storage.entity_get_batch(ctx, session, chunk).await? {
            if e.tenant_id == ctx.tenant_id
                && e.session_id == session
                && e.state.is_retrievable()
                && matches!(e.scope, EntityScope::Session)
                && chunk.contains(&e.entity_id)
            {
                rows.insert(e.entity_id, e);
            }
        }
    }
    Ok(rows)
}
pub(crate) async fn respond<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    query_id: Uuid,
    plan: &Plan,
    hits: &[SearchResult],
    proofs: &BTreeMap<Uuid, Vec<[String; 3]>>,
) -> Result<(Value, Revisions)> {
    let ids = hits.iter().map(|h| h.id).collect::<Vec<_>>();
    let mut rows = live(storage, ctx, session, &ids).await?;
    let mut revisions = Revisions::new();
    let mut evidence_revs = Revisions::new();
    let include_dates = plan.answering || crate::settings::current().search.source_dates;
    let enabled = evidence_graph::enabled();
    // Rank before rendering. Reader prompts omit per-hit graph metadata.
    let mut remaining = if plan.answering || plan.ranked {
        READER_BYTES
    } else {
        BUDGET
    };
    let mut seen = BTreeSet::new();
    let mut sources = vec![];
    let mut extras = vec![];
    let mut contexts = BTreeSet::new();
    let linked: BTreeSet<_> = plan
        .routes
        .iter()
        .filter(|route| route.last().is_some_and(|id| plan.matched.contains(id)))
        .flatten()
        .copied()
        .collect();
    // Preserve the lead hit. Bring whole supported topical paths forward
    // before generic neighbours. No rank boost for opposites.
    let mut order = Vec::new();
    if let Some(h) = hits.first() {
        order.push(h);
    }
    // The reranker has already placed matched path witnesses. Hoisting them
    // again would displace higher-scoring sources before packing.
    if !plan.ranked {
        for route in &plan.routes {
            if route.last().is_some_and(|id| plan.matched.contains(id))
                && route.iter().all(|id| rows.contains_key(id))
            {
                order.extend(
                    route
                        .iter()
                        .filter_map(|id| hits.iter().find(|h| h.id == *id)),
                );
            }
        }
    }
    order.extend(hits);
    for h in order {
        let Some(row) = rows.remove(&h.id) else {
            continue;
        };
        if row.context_snippet != h.content {
            continue;
        }
        if enabled {
            evidence_revs.insert(h.id, evidence_graph::turns::row_revision(&row));
        }
        let mut item = source(&row);
        let key = json!([
            item["speaker"],
            item["timestamp"],
            item["text"],
            item["blip_caption"]
        ])
        .to_string();
        if !seen.insert(key) {
            continue;
        }
        if let Some(edges) = proofs.get(&h.id) {
            // Source IDs and navigational arcs are already carried by the
            // path field. Don't repeat them in the model's reading budget.
            let facts = edges
                .iter()
                .filter(|e| !e[1].starts_with("ev:") && e[1] != "mentions_term")
                .collect::<Vec<_>>();
            if !facts.is_empty() {
                item["candidate_edges"] = json!(facts);
            }
        }
        let text = norm(item["text"].as_str().unwrap_or(""));
        if plan.lexicon.antonyms.iter().any(|a| mentions(&text, a)) {
            item["contrast_candidate"] = json!(true);
        }
        // An external reader needs the same source-local dates as the embedded one.
        if include_dates {
            reader_metadata(&mut item, &row, h.hint.as_deref());
        }
        let size = serde_json::to_vec(&item)?.len() + 1;
        let named = item["speaker"]
            .as_str()
            .is_some_and(|name| plan.anchored(&norm(name)));
        let direct = tokens(&text).any(|term| plan.words.contains(term));
        let related = linked.contains(&h.id)
            || direct
            || plan.lexicon.synonyms.iter().any(|w| mentions(&text, w));
        if related && let Some(time) = item["timestamp"].as_str() {
            contexts.insert(time.to_owned());
        }
        if size > remaining {
            if plan.adaptive && (related || (named && !text.ends_with('?'))) {
                let tier = if linked.contains(&h.id) || direct && named {
                    0
                } else if related {
                    1
                } else {
                    2
                };
                extras.push((tier, h.id, content_hash(&row.context_snippet), item, size));
            }
            continue;
        }
        remaining -= size;
        revisions.insert(h.id, content_hash(&row.context_snippet));
        sources.push(item);
    }
    // Preserve the exact fixed packet as a prefix for controlled replay.
    // Distinct relevant conversation dates grow the reading budget. No
    // expansion for a single isolated witness without a connecting path.
    let base_count = sources.len();
    let extra_bytes = expansion(
        plan.adaptive && !plan.answering,
        contexts.len(),
        linked.len(),
    );
    let mut room = extra_bytes;
    extras.sort_by_key(|x| x.0);
    for (_, id, hash, item, size) in extras {
        if size <= room {
            room -= size;
            revisions.insert(id, hash);
            sources.push(item);
        }
    }
    let routes = plan
        .routes
        .iter()
        .filter(|r| r.iter().all(|id| revisions.contains_key(id)))
        .collect::<Vec<_>>();
    let mut verified_by_length = BTreeMap::<usize, usize>::new();
    for path in &plan.routes {
        *verified_by_length.entry(path.len()).or_default() += 1;
    }
    if !evidence_revs.is_empty() {
        evidence_graph::turns::attach(storage, ctx, session, &mut sources, &evidence_revs).await?;
    }
    let chronology = chronology::select(storage, ctx, session, plan, &sources).await?;
    let response = json!({"query_id":query_id,"base_count":base_count,"extra_bytes":extra_bytes-room,"verified_by_length":verified_by_length,"plan":plan,"paths":routes,"count":sources.len(),"results":sources,
        "omitted":hits.len()-revisions.len(),"exhaustive":false,
        "instructions":"Answer from these sources only and cite the ids that support each statement, including intermediate facts. Candidate edges, image descriptions and lexical matches are leads, not evidence. Say so if the sources do not support an answer."});
    let mut response = response;
    if !chronology.is_empty() {
        response["temporal_links"] = json!(chronology);
        let mut guidance = String::from(
            "Read temporal_links alongside their cited sources. They order statements, not necessarily events. Sequence and similarity alone do not establish cause. ",
        );
        if plan.intent == "causes" {
            guidance.push_str("Identify the change and when it first occurred. Distinguish the initial trigger from later reinforcement using direct evidence. ");
        }
        guidance.push_str(response["instructions"].as_str().unwrap_or_default());
        response["instructions"] = json!(guidance);
    }
    Ok((response, revisions))
}

/// What the reader said and the packet sources it named for it.
pub(super) struct Cited {
    pub text: String,
    pub sources: Vec<Uuid>,
}

/// Read every source of the packet again and return the answer with its
/// citations. `quote` means the answer is one source's complete text;
/// `cited_unverified` that only the reader says the sources support it.
///
/// # Errors
///
/// A source is gone or changed since the reader was shown it, or the answer
/// cites a source outside the packet.
pub(super) async fn cite<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    revisions: &Revisions,
    answer: Option<Cited>,
) -> Result<Value> {
    let ids = revisions.keys().copied().collect::<Vec<_>>();
    let rows = live(storage, ctx, session, &ids).await?;
    for (id, hash) in revisions {
        let row = rows.get(id).context("source gone")?;
        ensure!(
            *hash == content_hash(&row.context_snippet),
            "source changed"
        );
    }
    let mut claims = Vec::new();
    let mut cited = Vec::new();
    if let Some(answer) = answer {
        ensure!(
            answer.sources.iter().all(|id| rows.contains_key(id)),
            "citation outside the packet"
        );
        let quote = matches!(answer.sources.as_slice(), [id]
            if source(&rows[id])["text"].as_str() == Some(&answer.text));
        let status = if quote { "quote" } else { "cited_unverified" };
        claims.push(json!({"text":answer.text,"sources":answer.sources,"status":status}));
        cited = answer.sources;
    }
    let uncited = ids
        .into_iter()
        .filter(|id| !cited.contains(id))
        .collect::<Vec<_>>();
    Ok(json!({"abstained":claims.is_empty(),"claims":claims,
        "uncited_sources":uncited,"exhaustive":false}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adaptive_expansion_grows_only_for_distributed_evidence() {
        assert_eq!(expansion(false, 12, 12), 0);
        assert_eq!(expansion(true, 1, 1), 0);
        assert!(expansion(true, 3, 1) > 0);
        assert!(expansion(true, 1, 3) > 0);
        assert_eq!(expansion(true, usize::MAX, 1), 2 * BUDGET);
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use crate::storage::MockStorage;

    #[tokio::test]
    async fn a_reranked_page_keeps_its_order_and_a_plain_one_leads_with_paths() -> Result<()> {
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let mut hits = Vec::new();
        for i in 0..4 {
            let row = EntityEntry {
                tenant_id: ctx.tenant_id,
                session_id: sid,
                entity_id: Uuid::new_v4(),
                context_snippet:
                    json!({"speaker":"Jo","timestamp":"2024-04-01","content":format!("Entry {i}")})
                        .to_string(),
                ..Default::default()
            };
            store.entity_put(&ctx, &row).await?;
            hits.push(crate::entity_multihop::entry_to_result(&row));
        }
        let mut plan = Plan::default();
        plan.routes.push(vec![hits[2].id, hits[3].id]);
        plan.matched.insert(hits[3].id);
        for (ranked, order) in [(true, [0, 1, 2, 3]), (false, [0, 2, 3, 1])] {
            plan.ranked = ranked;
            let (packet, _) = respond(
                &store,
                &ctx,
                sid,
                Uuid::nil(),
                &plan,
                &hits,
                &BTreeMap::new(),
            )
            .await?;
            for (row, hit) in order.into_iter().enumerate() {
                assert_eq!(packet["results"][row]["id"], json!(hits[hit].id));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn an_answer_cites_only_live_unchanged_sources_of_its_packet() -> Result<()> {
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let sid = Uuid::new_v4();
        let query_id = Uuid::new_v4();
        let mut hits = vec![];
        for i in 0..100 {
            let row=EntityEntry {
                tenant_id:ctx.tenant_id, session_id:sid, entity_id:Uuid::new_v4(),
                properties:json!({"offset":i*100}),
                context_snippet:json!({"speaker":"A","timestamp":"2024-04-01T00:00:00Z","content":format!("I moved yesterday. {i} {}", "x".repeat(120))}).to_string(),
                ..Default::default()
            };
            store.entity_put(&ctx, &row).await?;
            hits.push(crate::entity_multihop::entry_to_result(&row));
        }
        let mut plan = Plan::default();
        let (compact, _) =
            respond(&store, &ctx, sid, query_id, &plan, &hits, &BTreeMap::new()).await?;
        assert!(compact["count"].as_u64().unwrap() < 100);
        assert!(compact["results"][0]["calendar"].is_string());
        plan.answering = true;
        let (wide, revisions) =
            respond(&store, &ctx, sid, query_id, &plan, &hits, &BTreeMap::new()).await?;
        assert_eq!(wide["count"], 100);
        assert_eq!(wide["results"][3]["sequence"], 300);
        assert!(
            wide["results"][3]["calendar"]
                .as_str()
                .unwrap()
                .contains("2024-03-31")
        );
        let cited = |text: &str, sources: Vec<Uuid>| {
            Some(Cited {
                text: text.into(),
                sources,
            })
        };
        let answer = cite(
            &store,
            &ctx,
            sid,
            &revisions,
            cited("A moved on March 31.", vec![hits[0].id]),
        )
        .await?;
        assert_eq!(answer["claims"][0]["status"], "cited_unverified");
        assert_eq!(answer["uncited_sources"].as_array().map(Vec::len), Some(99));
        let whole = wide["results"][0]["text"].as_str().unwrap();
        let quote = cite(
            &store,
            &ctx,
            sid,
            &revisions,
            cited(whole, vec![hits[0].id]),
        )
        .await?;
        assert_eq!(quote["claims"][0]["status"], "quote");
        let none = cite(&store, &ctx, sid, &revisions, None).await?;
        assert_eq!(none["abstained"], true);
        let outside = cited("A moved.", vec![Uuid::new_v4()]);
        assert!(cite(&store, &ctx, sid, &revisions, outside).await.is_err());
        assert!(
            cite(&store, &ctx, Uuid::new_v4(), &revisions, None)
                .await
                .is_err()
        );
        let mut changed = store
            .entity_get_by_id(&ctx, sid, hits[0].id)
            .await?
            .unwrap();
        changed.context_snippet = "new".into();
        store.entity_put(&ctx, &changed).await?;
        assert!(cite(&store, &ctx, sid, &revisions, None).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn source_dates_can_be_left_out() -> Result<()> {
        let store = MockStorage::default();
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let row = EntityEntry {
            tenant_id: ctx.tenant_id,
            session_id: Uuid::new_v4(),
            entity_id: Uuid::new_v4(),
            context_snippet: json!({"speaker":"A","timestamp":"2024-04-01T00:00:00Z","content":"I moved yesterday."}).to_string(),
            ..Default::default()
        };
        store.entity_put(&ctx, &row).await?;
        let hits = [crate::entity_multihop::entry_to_result(&row)];
        for source_dates in [true, false] {
            let settings = crate::settings::Settings {
                search: crate::settings::SearchOptions {
                    source_dates,
                    ..Default::default()
                },
            };
            let (plan, none) = (Plan::default(), BTreeMap::new());
            let search = respond(
                &store,
                &ctx,
                row.session_id,
                Uuid::nil(),
                &plan,
                &hits,
                &none,
            );
            let (packet, _) = crate::settings::scoped(settings, search).await?;
            assert_eq!(packet["results"][0].get("calendar").is_some(), source_dates);
        }
        Ok(())
    }
}

//! Keep direct, dated links between visible witnesses separate from causal
//! claims. A packet can only nominate a link if it contains both endpoints.
use super::*;
use jiff::Timestamp;

#[derive(Serialize)]
pub(super) struct Link {
    earlier: Uuid,
    later: Uuid,
    weight: f64,
}

struct Witness {
    time: Timestamp,
    named: bool,
    topical: bool,
}

fn witness(item: &Value, plan: &Plan) -> Option<(Uuid, Witness)> {
    let id = item["id"].as_str()?.parse().ok()?;
    let time = crate::entity_extraction::parse_source_timestamp(item["timestamp"].as_str()?)?;
    let speaker = norm(item["speaker"].as_str().unwrap_or_default());
    let named = plan.names().any(|name| name == &speaker);
    let text = norm(item["text"].as_str()?);
    let topical = plan.words.iter().any(|w| mentions(&text, w));
    Some((
        id,
        Witness {
            time,
            named,
            topical,
        },
    ))
}

#[derive(Default)]
struct Timeline {
    dated: BTreeMap<Uuid, Witness>,
    // Keep at most one successor per source, preferring topical witnesses.
    next: BTreeMap<Uuid, Link>,
}
impl Timeline {
    fn offer(&mut self, earlier: Uuid, later: Uuid, weight: f64) {
        let (Some(a), Some(b)) = (self.dated.get(&earlier), self.dated.get(&later)) else {
            return;
        };
        if a.time >= b.time || !(0.0..=1.0).contains(&weight) || weight == 0.0 {
            return;
        }
        let rank = |id: Uuid, w: f64| {
            let dest = &self.dated[&id];
            (
                dest.named,
                dest.topical,
                w.to_bits(),
                std::cmp::Reverse((dest.time, id)),
            )
        };
        if self
            .next
            .get(&earlier)
            .is_none_or(|old| rank(later, weight) > rank(old.later, old.weight))
        {
            self.next.insert(
                earlier,
                Link {
                    earlier,
                    later,
                    weight,
                },
            );
        }
    }
    fn ordered(self) -> Vec<Link> {
        let mut links = self.next.into_values().collect::<Vec<_>>();
        links.sort_by_key(|link| (self.dated[&link.earlier].time, link.earlier));
        links
    }
}

pub(super) async fn select<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    plan: &Plan,
    sources: &[Value],
) -> anyhow::Result<Vec<Link>> {
    let mut timeline = Timeline {
        dated: sources.iter().filter_map(|v| witness(v, plan)).collect(),
        ..Default::default()
    };
    let ids = timeline.dated.keys().copied().collect::<Vec<_>>();
    if ids.len() > 1 {
        storage
            .visit_temporal_links(ctx, session, &ids, &mut |a, b, w| timeline.offer(a, b, w))
            .await?;
    }
    Ok(timeline.ordered())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordering_needs_visible_strictly_dated_witnesses_and_a_direct_edge() {
        let p = Plan::parse("What prompted Jules to move?", Default::default());
        assert_eq!(p.intent, "causes");
        let [a, b, c, d] = [1, 2, 3, 4].map(Uuid::from_u128);
        let mut t = Timeline::default();
        for (id, day) in [(a, 1), (b, 2), (c, 2)] {
            let (k, v) = witness(
                &json!({"id":id,"timestamp":format!("2025-06-0{day}T00:00:00Z"),"text":"moved"}),
                &p,
            )
            .unwrap();
            t.dated.insert(k, v);
        }
        assert!(t.next.is_empty());
        for (x, y) in [(a, d), (d, b), (b, c), (b, a), (a, a)] {
            t.offer(x, y, 0.9);
        }
        t.offer(a, b, f64::NAN);
        assert!(t.next.is_empty());
        t.offer(a, b, 0.7);
        t.offer(a, c, 0.4);
        let links = t.ordered();
        assert_eq!(links.len(), 1);
        assert_eq!((links[0].earlier, links[0].later), (a, b));
    }
}

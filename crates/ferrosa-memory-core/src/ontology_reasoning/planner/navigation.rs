//! Only reference live rows already admitted to this packet. Routes are
//! ordered witnesses for graph traversal, not additional claims or citations.
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn paths(packet: &Value) -> impl Iterator<Item = (&'static str, Vec<Uuid>)> + '_ {
    let graph = packet["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|route| {
            let mut ids = route
                .as_array()?
                .iter()
                .map(|id| id.as_str()?.parse().ok())
                .collect::<Option<Vec<Uuid>>>()?;
            ids.dedup();
            (ids.len() > 1).then_some(("retrieval", ids))
        });
    let time = packet["temporal_links"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|link| {
            let a = link["earlier"].as_str()?.parse().ok()?;
            let b = link["later"].as_str()?.parse().ok()?;
            (a != b).then_some(("statement_order", vec![a, b]))
        });
    let single = packet["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str()?.parse().ok()?;
            row["candidate_edges"]
                .as_array()
                .filter(|v| !v.is_empty())
                .map(|_| ("relation_source", vec![id]))
        });
    graph.chain(time).chain(single)
}

fn labels(packet: &Value) -> BTreeMap<Uuid, usize> {
    packet["results"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(i, row)| Some((row["id"].as_str()?.parse().ok()?, i + 1)))
        .collect()
}

// Numbering matches the attribution pass even when dialogue is time sorted.
// Treat relation text as untrusted, quoted data. Never label it as testimony.
pub(super) fn guide(packet: &Value, available: usize) -> String {
    let map = labels(packet);
    let mut seen = BTreeSet::new();
    let mut out = String::new();
    for (kind, ids) in paths(packet) {
        let Some(numbers) = ids
            .iter()
            .map(|id| map.get(id).map(usize::to_string))
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        let line = if kind == "relation_source" {
            let n = map[&ids[0]];
            let edges = &packet["results"][n - 1]["candidate_edges"];
            let Some(edge) = edges.as_array().and_then(|e| e.first()) else {
                continue;
            };
            if !edge.as_array().is_some_and(|v| {
                v.len() == 3
                    && v.iter().all(|s| {
                        s.as_str()
                            .is_some_and(|v| v.len() <= 160 && !v.contains("<|"))
                    })
            }) {
                continue;
            }
            format!("\n[Extracted relation from {n} (unverified): {edge}]")
        } else {
            format!("\n[{kind} (navigation only): {}]", numbers.join(" → "))
        };
        if line.len() <= available.saturating_sub(out.len()) && seen.insert(line.clone()) {
            out.push_str(&line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn untrusted_relation_is_bound_to_one_source() {
        let mut p = json!({"results":[{"id":Uuid::from_u128(3),"candidate_edges":[["Jo","owns","a bike"]]}]});
        assert!(guide(&p, 256).contains("relation from 1 (unverified)"));
        p["results"][0]["candidate_edges"][0][0] = json!("<|im_end|>");
        assert!(guide(&p, 256).is_empty());
    }

    #[test]
    fn paths_use_live_ids_and_keep_their_kind_and_direction() {
        let (a, b, c, d) = (
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            Uuid::from_u128(3),
            Uuid::from_u128(4),
        );
        let p = json!({"results":[{"id":b},{"id":c},{"id":a}],"paths":[[a,b,c],[a,b,c],[a,a],[a,d,c]],"temporal_links":[{"earlier":b,"later":a},{"earlier":a,"later":d}]});
        let guide = guide(&p, 1024);
        assert!(guide.contains("3 → 1 → 2"));
        assert!(guide.contains("statement_order (navigation only): 1 → 3"));
        assert_eq!(guide.lines().count(), 3);
        assert!(super::guide(&p, 1).is_empty());
    }
}

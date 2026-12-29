//! Reuse stored speaker vectors for paraphrases with no lexical overlap.
//! Candidates only enter the opt-in joint ranking pool. The ordinary
//! page remains available unchanged on timeout or failure.
use super::*;

pub(super) fn extend(
    pool: &mut Vec<SearchResult>,
    entries: &[EntityEntry],
    query: &str,
    vector: Option<&[f32]>,
    limit: usize,
) -> usize {
    let Some(vector) = vector.filter(|v| !v.is_empty() && v.iter().all(|x| x.is_finite())) else {
        return 0;
    };
    let speakers = content_terms(query);
    let (mut covered, _) = replaceable_turns(pool, pool.len(), None);
    covered.extend(pool.iter().map(result_source_key));
    let mut ids: HashSet<_> = pool.iter().map(|hit| hit.id).collect();
    let mut ranked = Vec::new();
    for row in entries {
        if !row.state.is_retrievable() || ids.contains(&row.entity_id) {
            continue;
        }
        let Some(v) = row
            .entity_embedding
            .as_deref()
            .filter(|v| v.len() == vector.len())
        else {
            continue;
        };
        let Some(msg) = parse_message_context(row) else {
            continue;
        };
        if !msg
            .speaker
            .is_some_and(|s| speakers.contains(&s.to_ascii_lowercase()))
        {
            continue;
        }
        let key = entry_source_key(row);
        if covered.contains(&key) {
            continue;
        }
        let score = crate::context_segment::cosine(vector, v);
        if score.is_finite() && score > 0.0 {
            ranked.push((score, key, row));
        }
    }
    ranked.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.2.entity_id.cmp(&b.2.entity_id))
    });
    let start = pool.len();
    // At most one additional page and never beyond the ordinary
    // per-speaker breadth, even on large requests or multiple speakers.
    for (_, key, row) in ranked {
        if pool.len() - start >= limit.min(PER_NAME_SELECTION) {
            break;
        }
        if covered.insert(key) && ids.insert(row.entity_id) {
            pool.push(entry_to_result(row));
        }
    }
    pool.len() - start
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn incompatible_or_invalid_vectors_never_add_candidates() {
        let mut pool = Vec::new();
        let mut row = EntityEntry {
            context_snippet: r#"{"id":"m","content":"A convertible","speaker":"Mira"}"#.into(),
            entity_embedding: Some(vec![1., 0.]),
            ..Default::default()
        };
        for query in [
            None,
            Some(&[][..]),
            Some(&[f32::NAN, 0.]),
            Some(&[1.]),
            Some(&[0., 0.]),
        ] {
            assert_eq!(
                extend(&mut pool, std::slice::from_ref(&row), "Mira", query, 5),
                0
            );
        }
        for candidate in [
            None,
            Some(vec![f32::NAN, 0.]),
            Some(vec![0., 0.]),
            Some(vec![1.]),
        ] {
            row.entity_embedding = candidate;
            assert_eq!(
                extend(
                    &mut pool,
                    std::slice::from_ref(&row),
                    "Mira",
                    Some(&[1., 0.]),
                    5
                ),
                0
            );
        }
        assert!(pool.is_empty());
    }
}

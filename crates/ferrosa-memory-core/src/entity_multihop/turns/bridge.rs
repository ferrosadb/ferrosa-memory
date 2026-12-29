//! Second-hop expansion of a verified event page. A shared term is
//! evidence for retrieval only. It never creates a fact or a persistent edge.
use super::*;
use std::cmp::Reverse;
use std::collections::BinaryHeap;

#[derive(Default)]
pub(super) struct Corpus {
    frequency: HashMap<String, usize>,
    speakers: HashSet<String>,
}

impl Corpus {
    pub(super) fn new(features: &[snapshot::Feature]) -> Self {
        let mut corpus = Self::default();
        for f in features {
            corpus.speakers.extend(content_terms(&f.speaker));
            for term in &f.terms {
                *corpus.frequency.entry(term.clone()).or_default() += 1;
            }
        }
        corpus
    }
    pub(super) fn weight(&self, term: &str, n: usize) -> f64 {
        if self.speakers.contains(term) {
            return 0.;
        }
        let df = self.frequency.get(term).copied().unwrap_or(0);
        if df == 0 {
            return 0.;
        }
        ((1. + n as f64) / (1. + df as f64)).ln()
    }
}

#[derive(Eq, PartialEq, Ord, PartialOrd)]
struct Choice<'a> {
    score: std::cmp::Reverse<u64>,
    id: &'a str,
    index: usize,
}
/// Preserve existing temporal groups and hints. Consider all live dialogue,
/// including turns missed by every first-hop generator. Keep only the best
/// remaining slots and never build the pairwise turn graph.
pub(super) fn extend(
    snapshot: &Snapshot,
    query: &str,
    ranked: &[usize],
    selected: &mut Vec<usize>,
    limit: usize,
) {
    let spare = limit.saturating_sub(selected.len());
    if spare == 0 || selected.is_empty() {
        return;
    }
    let features = &snapshot.features;
    let corpus = snapshot.corpus.get_or_init(|| Corpus::new(features));
    let weight = |term: &str| corpus.weight(term, features.len());
    let words = content_terms(query);
    let strength = |i: usize| {
        features[i]
            .terms
            .intersection(&words)
            .map(|w| weight(w))
            .fold(0., f64::max)
    };
    let mut links = HashMap::<&str, f64>::new();
    let mut best = 0_f64;
    for &i in selected.iter() {
        let confidence = strength(i);
        if confidence == 0. {
            continue;
        }
        best = best.max(confidence);
        for word in features[i].terms.difference(&words) {
            let score = weight(word) * confidence;
            if score > 0. {
                let entry = links.entry(word).or_default();
                *entry = entry.max(score);
            }
        }
    }
    if best == 0. {
        return;
    }
    let seen: HashSet<usize> = selected.iter().copied().collect();
    let positions: HashMap<usize, usize> = ranked
        .iter()
        .copied()
        .enumerate()
        .map(|(r, i)| (i, r))
        .collect();
    // A direct term can be unique. A bridge has at least two witnesses,
    // so its strongest possible IDF is attained at document frequency two.
    let peak = |df: f64| {
        ((features.len() as f64 + 1.) / (df + 1.))
            .ln()
            .max(f64::EPSILON)
    };
    let direct_peak = peak(1.);
    let shared_peak = peak(2.);
    let mut heap = BinaryHeap::new();
    for (i, f) in features.iter().enumerate() {
        if seen.contains(&i) {
            continue;
        }
        let shared = f
            .terms
            .iter()
            .filter_map(|w| links.get(w.as_str()).copied())
            .fold(0., f64::max);
        let direct = strength(i);
        let rank = positions.get(&i).map_or(0., |&r| 60. / (60. + r as f64));
        // A strong named topic or a rare intermediate witness can cross the
        // speaker boundary. A weak common token alone cannot fill the page.
        let related = shared / best / shared_peak;
        if direct == 0. && related < 0.5 && rank == 0. {
            continue;
        }
        let score = rank + (direct / direct_peak).max(related);
        heap.push(Choice {
            score: Reverse(score.to_bits()),
            id: &f.id,
            index: i,
        });
        if heap.len() > spare {
            heap.pop();
        }
    }
    selected.extend(heap.into_sorted_vec().into_iter().map(|c| c.index));
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(reverse: bool) -> Snapshot {
        let mut rows = vec![];
        for i in 1..=24 {
            let (speaker, text) = match i {
                1 => ("Kai", "My telescope came from Skyworks"),
                2 => ("Luz", "Skyworks relocated to Bristol"),
                3 => ("Kai", "Baking is my favorite activity"),
                _ => ("Luz", "Meet tomorrow"),
            };
            rows.push(EntityEntry {
                entity_id: Uuid::from_u128(i),
                context_snippet: json!({"speaker":speaker,"id":format!("d{i}"),"content":text})
                    .to_string(),
                ..Default::default()
            });
        }
        if reverse {
            rows.reverse();
        }
        Snapshot::parse(rows)
    }
    #[test]
    fn rare_intermediate_crosses_speakers_and_first_stage_pool() {
        for reverse in [true, false] {
            let snap = fixture(reverse);
            let find = |name: &str| snap.features.iter().position(|f| f.id == name).unwrap();
            let mut chosen = vec![find("d1")];
            let mut ranked = vec![find("d1"), find("d3")];
            ranked.extend((4..=24).map(|i| find(&format!("d{i}"))));
            extend(
                &snap,
                "Where is Kai's telescope supplier?",
                &ranked,
                &mut chosen,
                2,
            );
            assert_eq!(chosen, vec![find("d1"), find("d2")]);
            extend(&snap, "telescope", &ranked, &mut chosen, 2);
            assert_eq!(chosen.len(), 2);
        }
    }
    #[test]
    fn speaker_alone_is_not_a_bridge() {
        let snap = fixture(false);
        let mut selected = vec![0];
        extend(&snap, "Kai", &[0, 1, 2], &mut selected, 3);
        assert_eq!(selected, [0]);
        extend(&snap, "telescope", &[0, 1, 2], &mut selected, 0);
        assert_eq!(selected, [0]);
    }
    #[test]
    fn stable_ties_and_no_duplicate_selections() {
        let snap = fixture(false);
        let mut selected = vec![0, 1];
        extend(&snap, "telescope", &[0, 1, 1, 2, 2], &mut selected, 3);
        assert_eq!(selected, [0, 1, 2]);
    }
}

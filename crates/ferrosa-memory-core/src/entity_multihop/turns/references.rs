//! Retrieve possible antecedents inside one authorized snapshot. This adds
//! original dialogue to the reader, never an assertion or a persisted edge.
use super::*;
use crate::temporal::{evidence::Row, relative::source_day};

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
}

// Conservative English surface variants, used for retrieval only.
fn forms(word: &str) -> Vec<String> {
    let mut out = vec![word.to_owned()];
    if let Some(root) = word.strip_suffix("ed").or_else(|| word.strip_suffix("ing"))
        && root.len() >= 3
    {
        out.push(root.to_owned());
        out.push(format!("{root}e"));
    }
    out
}

fn cue(text: &str) -> Option<String> {
    let mut last = ["".to_owned(), "".to_owned(), "".to_owned()];
    for word in words(text) {
        let vague = matches!(
            last[1].as_str(),
            "what" | "something" | "that" | "those" | "it"
        ) || (matches!(last[0].as_str(), "that" | "the" | "those" | "this")
            && matches!(
                last[1].as_str(),
                "thing" | "things" | "stuff" | "one" | "ones" | "item" | "items"
            ));
        if vague
            && last[2] == "i"
            && word.len() >= 4
            && !matches!(
                word.as_str(),
                "have"
                    | "will"
                    | "could"
                    | "would"
                    | "should"
                    | "think"
                    | "know"
                    | "feel"
                    | "want"
                    | "said"
                    | "just"
                    | "been"
            )
        {
            return Some(word);
        }
        last.rotate_left(1);
        last[2] = word;
    }
    None
}

pub(super) fn extend(
    s: &Snapshot,
    rows: &[Row<'_>],
    query: &str,
    page: &mut Vec<usize>,
    limit: usize,
) {
    if page.len() >= limit {
        return;
    }
    let f = &s.features;
    let mut topics = content_terms(query);
    let corpus = s.corpus.get_or_init(|| bridge::Corpus::new(f));
    topics.retain(|t| corpus.weight(t, f.len()) > 0.);
    // Index just the cues on the selected page. Stream prior dialogue once.
    let mut wanted: HashMap<String, Vec<usize>> = HashMap::new();
    for (pos, &i) in page.iter().enumerate() {
        if !rows[i].session.is_empty()
            && !topics.is_disjoint(&f[i].terms)
            && let Some(action) = cue(rows[i].text)
        {
            for form in forms(&action) {
                wanted.entry(form).or_default().push(pos);
            }
        }
    }
    if wanted.is_empty() {
        return;
    }
    let mut prior = vec![None; page.len()];
    for (j, row) in rows.iter().enumerate() {
        for pos in f[j]
            .terms
            .iter()
            .filter_map(|term| wanted.get(term))
            .flatten()
            .copied()
        {
            let i = page[pos];
            if f[i].speaker != f[j].speaker
                || row.session.is_empty()
                || rows[i].session == row.session
            {
                continue;
            }
            let (Some(day), Some(anchor)) = (source_day(row.stamp), source_day(rows[i].stamp))
            else {
                continue;
            };
            if day >= anchor {
                continue;
            }
            let choice = (day, &f[j].id, j);
            if prior[pos].is_none_or(|best| choice > best) {
                prior[pos] = Some(choice);
            }
        }
    }
    let mut seen = page.iter().copied().collect::<HashSet<_>>();
    for (_, _, j) in prior.into_iter().flatten() {
        if page.len() == limit {
            break;
        }
        if seen.insert(j) {
            page.push(j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prior_dialogue_requires_topic_speaker_and_strictly_earlier_day() {
        let data = [
            ("Kai", "a", "2026-01-01", "I will repair the violin."),
            ("Luz", "b", "2026-01-02", "I repair clocks."),
            (
                "Kai",
                "c",
                "2026-01-03",
                "I delivered that thing I repaired.",
            ),
            ("Kai", "d", "2026-01-04", "I repair more clocks."),
            ("Kai", "e", "2026-01-03", "I repair my truck."),
            ("Kai", "f", "unknown", "I repair a bike."),
            ("Kai", "c", "2026-01-02", "I repair a desk."),
        ];
        let snapshot=Snapshot::parse(data.iter().enumerate().map(|(i,(speaker,session,stamp,text))|EntityEntry{
            entity_id:Uuid::from_u128(i as u128+1),
            context_snippet:json!({"id":format!("d:{i}"),"session_id":session,"speaker":speaker,"timestamp":stamp,"content":text}).to_string(),
            ..Default::default()
        }).collect());
        let rows = data
            .iter()
            .map(|&(_, session, stamp, text)| Row {
                id: "",
                session,
                stamp,
                text,
                sequence: None,
            })
            .collect::<Vec<_>>();
        let mut page = vec![2];
        extend(&snapshot, &rows, "Kai delivered", &mut page, 1);
        extend(&snapshot, &rows, "Kai garden", &mut page, 2);
        assert_eq!(page, [2]);
        extend(&snapshot, &rows, "Kai delivered", &mut page, 2);
        assert_eq!(page, [2, 0]);
        extend(&snapshot, &rows, "Kai delivered", &mut page, 3);
        assert_eq!(page, [2, 0]);
    }
    #[test]
    fn vague_cue_requires_action() {
        assert!(cue("That was fun").is_none());
        assert!(cue("Something I think about").is_none());
        assert!(forms(&cue("that stuff I painted").unwrap()).contains(&"paint".to_string()));
        assert!(forms(&cue("what I made").unwrap()).contains(&"made".to_string()));
    }
}

//! Bounded event context selection for ranked dialogue.
use super::relative;
use std::collections::BTreeMap;
pub(crate) struct Row<'a> {
    pub sequence: Option<u64>,
    pub id: &'a str,
    pub session: &'a str,
    pub text: &'a str,
    pub stamp: &'a str,
}
#[derive(Default)]
pub(crate) struct Plan {
    pub selected: Vec<usize>,
    pub hints: BTreeMap<usize, String>,
    pub groups: Vec<Vec<usize>>,
}
// Reader guidance only. A tense cue is never a hard constraint or proof of occurrence.
pub(crate) fn event_hint(stamp: &str, text: &str) -> Option<String> {
    let anchor = relative::source_day(stamp)?;
    let mut expressions = relative::expressions(text);
    let expression = expressions.next()?;
    let basic = || relative::relative_date_hint(stamp, text);
    let label = expression.as_str().to_ascii_lowercase().replace(' ', "_");
    if !label.starts_with("on_") || expressions.next().is_some() {
        return basic();
    }
    let prefix = text[..expression.start()]
        .rsplit(['.', '?', '!', ';'])
        .next()?
        .to_ascii_lowercase();
    let words = prefix.split_whitespace().collect::<Vec<_>>();
    if words.iter().any(|w| {
        matches!(
            *w,
            "not"
                | "never"
                | "if"
                | "might"
                | "could"
                | "would"
                | "may"
                | "planned"
                | "wanted"
                | "hoped"
                | "scheduled"
                | "supposed"
                | "expected"
                | "should"
        ) || w.ends_with("n't")
    }) || text[expression.end()..].trim_start().starts_with('?')
    {
        return basic();
    }
    let planned =
        words.contains(&"will") || prefix.contains("going to ") || prefix.contains("plan to ");
    let completed = words.windows(2).any(|w| {
        matches!(w[0], "i" | "we" | "they" | "he" | "she")
            && ((w[1].len() > 4 && w[1].ends_with("ed"))
                || matches!(
                    w[1],
                    "went" | "saw" | "met" | "won" | "took" | "did" | "had"
                ))
    });
    let (past, future) = relative::adjacent_weekdays(anchor, &label)?;
    if anchor.weekday() == past.weekday() {
        return basic();
    }
    let (state, day) = match (completed, planned) {
        (true, false) => ("completed", past),
        (false, true) => ("planned", future),
        _ => return basic(),
    };
    Some(format!(
        "Reported {anchor}. Likely {state} event {} ({day})",
        expression.as_str()
    ))
}

pub(crate) fn sequence(row: &Row<'_>) -> Option<u64> {
    if let Some(n) = row.sequence {
        return Some(n);
    }
    let (_, number) = row.id.rsplit_once(':')?;
    number.parse().ok()
}
fn words(text: &str) -> std::collections::BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| s.len() >= 4)
        .map(str::to_lowercase)
        .filter(|s| {
            !matches!(
                s.as_str(),
                "what"
                    | "when"
                    | "where"
                    | "which"
                    | "does"
                    | "have"
                    | "they"
                    | "that"
                    | "with"
                    | "from"
                    | "were"
                    | "their"
                    | "about"
                    | "would"
                    | "there"
                    | "this"
            )
        })
        .collect()
}

pub(crate) fn time_query(query: &str) -> bool {
    query.to_lowercase().split_whitespace().any(|s| {
        matches!(
            s,
            "when"
                | "date"
                | "year"
                | "day"
                | "month"
                | "week"
                | "long"
                | "before"
                | "after"
                | "time"
        )
    })
}
pub(crate) fn neighbors(rows: &[Row<'_>]) -> Vec<Vec<usize>> {
    let mut positions = BTreeMap::new();
    for (i, row) in rows.iter().enumerate() {
        if !row.session.is_empty()
            && let Some(n) = sequence(row)
        {
            positions
                .entry((row.session, n))
                .and_modify(|v| *v = None)
                .or_insert(Some(i));
        }
    }
    rows.iter()
        .enumerate()
        .map(|(i, row)| {
            let Some(n) = sequence(row) else {
                return vec![];
            };
            if positions.get(&(row.session, n)) != Some(&Some(i)) {
                return vec![];
            }
            [n.checked_sub(1), n.checked_add(1)]
                .into_iter()
                .flatten()
                .filter_map(|j| positions.get(&(row.session, j)).copied().flatten())
                .collect()
        })
        .collect()
}
// Rank is always authoritative for the base page. Add observed replies only
// when an exchange is incomplete. Never infer order from storage scan order.
pub(crate) fn plan(rows: &[Row<'_>], ranked: &[usize], query: &str, limit: usize) -> Plan {
    let mut p = Plan::default();
    let mut seen = std::collections::HashSet::new();
    p.selected.extend(
        ranked
            .iter()
            .copied()
            .filter(|i| seen.insert(*i))
            .take(limit.min(60)),
    );
    let adjacent = neighbors(rows);
    let terms = words(query);
    let temporal = time_query(query);
    let mut anchors = p
        .selected
        .iter()
        .copied()
        .map(|i| (i, words(rows[i].text).intersection(&terms).count()))
        .collect::<Vec<_>>();
    anchors.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
    let mut grouped = std::collections::HashSet::new();
    for (i, score) in anchors {
        if grouped.contains(&i) || (score == 0 && !p.groups.is_empty()) {
            continue;
        }
        let mut group = vec![i];
        for &k in &adjacent[i] {
            if !grouped.contains(&k) && (seen.contains(&k) || p.selected.len() < limit) {
                if seen.insert(k) {
                    p.selected.push(k);
                }
                group.push(k);
            }
        }
        if temporal {
            for &k in &group {
                if p.hints.len() < 3
                    && let Some(cue) = event_hint(rows[k].stamp, rows[k].text)
                {
                    p.hints.insert(k, cue);
                }
            }
        }
        grouped.extend(group.iter().copied());
        p.groups.push(group);
        if p.groups.len() == 12 {
            break;
        }
    }
    p
}
#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: &'static str, s: &'static str, text: &'static str) -> Row<'static> {
        Row {
            sequence: None,
            id,
            session: s,
            text,
            stamp: "2023-03-13",
        }
    }
    #[test]
    fn separate_report_from_event() {
        let rows = [
            row("a:1", "a", "I completed the course on Friday."),
            row("b:1", "b", "I will visit on Friday."),
        ];
        let p = plan(
            &rows,
            &[0, 1],
            "When was the course completed and when is the visit?",
            60,
        );
        assert!(p.hints[&0].contains("completed") && p.hints[&0].contains("2023-03-10"));
        assert!(p.hints[&1].contains("planned") && p.hints[&1].contains("2023-03-17"));
    }
    #[test]
    fn group_only_real_neighbors_preserving_budget() {
        let rows = [
            row("a:1", "a", "I completed the course."),
            row("a:2", "a", "Yesterday."),
            row("a:3", "b", "Other chat"),
            row("a:5", "a", "Missing turn"),
        ];
        let p = plan(&rows, &[0], "When did the course finish?", 3);
        assert_eq!(p.selected, vec![0, 1]);
        assert_eq!(p.groups, vec![vec![0, 1]]);
        assert_eq!(
            plan(&rows, &[0], "When did the course finish?", 1).selected,
            vec![0]
        );
    }

    #[test]
    fn explicit_sequence_allows_opaque_ids_but_rejects_ambiguous_positions() {
        let mut a = row("opaque", "chat", "course");
        a.sequence = Some(7);
        let mut b = row("other", "chat", "reply");
        b.sequence = Some(8);
        let mut c = row("duplicate", "chat", "different reply");
        c.sequence = Some(8);
        let rows = [a, b, c];
        assert_eq!(neighbors(&rows[..2])[0], vec![1]);
        assert!(neighbors(&rows)[0].is_empty());
    }
    #[test]
    fn tense_cues_are_conditional() {
        for s in [
            "I had planned a visit on Friday.",
            "If we went on Friday",
            "We met on Friday?",
            "We will not go on Friday.",
        ] {
            let cue = event_hint("2023-03-13", s).unwrap();
            assert!(
                cue.contains("nearest past") && cue.contains("nearest future"),
                "{cue}"
            );
        }
    }
}

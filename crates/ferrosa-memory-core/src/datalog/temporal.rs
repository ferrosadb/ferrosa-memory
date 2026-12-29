//! Relative dates are alternatives for one temporal mention, conditional
//! on the text referring to an event. They are not extraction confidence.
use super::{FactSet, OrderedFloat, Term, Uuid};
use crate::temporal::relative;
use jiff::civil::Date;

use crate::types::{EntityEntry, TypedEdge};
use std::collections::{HashMap, HashSet};

mod constraints;
pub(crate) mod stream;
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Mention {
    statement: Date,
    source: Uuid,
    id: Uuid,
    label: String,
    offset: usize,
    days: Vec<Date>,
}

fn alternatives(anchor: Date, label: &str) -> Option<Vec<Date>> {
    // Nearest weekday readings form a sparse set, never the days between.
    if label.starts_with("on_") {
        let (past, future) = relative::adjacent_weekdays(anchor, label)?;
        let mut days = vec![past];
        if anchor.weekday() == past.weekday() {
            days.push(anchor);
        }
        days.push(future);
        return Some(days);
    }
    if let Some((nearest, calendar)) = relative::weekday_readings(anchor, label) {
        let mut days = vec![nearest, calendar];
        days.sort_unstable();
        days.dedup();
        return Some(days);
    }
    let (start, n) = relative::window(anchor, label)?;
    (0..n)
        .map(|i| start.checked_add(jiff::Span::new().days(i)).ok())
        .collect()
}

pub(crate) fn extract(entry: &EntityEntry, anchor: Date, out: &mut Vec<Mention>) {
    let parsed = serde_json::from_str::<serde_json::Value>(&entry.context_snippet).ok();
    let text = match &parsed {
        Some(value) => match value.get("content").and_then(|v| v.as_str()) {
            Some(content) => content,
            None => return,
        },
        None => &entry.context_snippet,
    };
    // Keep occurrences distinct. Editing the text invalidates a stale confirmation.
    let revision = Uuid::new_v5(&entry.entity_id, text.as_bytes());
    // Keep UTC recording buckets unchanged, but resolve relative dates
    // in the speaker's local calendar when an offset was recorded.
    let mut expressions = relative::expressions(text).peekable();
    if expressions.peek().is_none() {
        return;
    }
    let anchor = crate::dream_pipeline::source_timestamp(entry)
        .and_then(|raw| relative::source_day(&raw))
        .unwrap_or(anchor);
    for m in expressions {
        let label = m.as_str().to_ascii_lowercase().replace(' ', "_");
        let Some(days) = alternatives(anchor, &label) else {
            continue;
        };
        let id = Uuid::new_v5(&revision, m.start().to_string().as_bytes());
        out.push(Mention {
            statement: anchor,
            source: entry.entity_id,
            id,
            label,
            offset: m.start(),
            days,
        });
    }
}

#[derive(serde::Deserialize)]
struct Confirmation {
    mention_id: Uuid,
    date: String,
}

fn resolve_date(raw: &str, days: &[Date]) -> Option<Date> {
    if let Some((m, d)) = raw.split_once('/') {
        let month = m.parse::<i8>().ok()?;
        let day = d.parse::<i8>().ok()?;
        let mut matches = days
            .iter()
            .filter(|date| date.month() == month && date.day() == day);
        let only = *matches.next()?;
        return matches.next().is_none().then_some(only);
    }
    let date = raw.parse::<Date>().ok()?;
    (date.to_string() == raw && days.contains(&date)).then_some(date)
}

pub(crate) fn project(facts: &mut FactSet, mentions: &[Mention], edges: &[TypedEdge]) {
    if mentions.is_empty() {
        return;
    }
    let domains = constraints::solve(facts, mentions, edges);
    for m in mentions {
        m.project(facts, &domains[&m.id]);
    }
}

impl Mention {
    fn project(&self, facts: &mut FactSet, domain: &[Date]) {
        let source = Term::Const(self.source);
        let id = Term::Const(self.id);
        let day = |d: Date| Term::ConstStr(d.to_string());
        let number = |n: f64| Term::ConstFloat(OrderedFloat(n));
        facts.insert(
            "event_date_window",
            vec![
                source.clone(),
                id.clone(),
                Term::ConstStr(self.label.clone()),
                day(self.days[0]),
                day(self.days[self.days.len() - 1]),
                number(1.0),
            ],
        );
        facts.insert(
            "event_date_offset",
            vec![id.clone(), number(self.offset as f64)],
        );
        facts.insert("event_statement_day", vec![id.clone(), day(self.statement)]);
        if domain.is_empty() {
            facts.insert("event_date_conflict", vec![source, id]);
            return;
        }
        facts.insert(
            "event_date_interval",
            vec![id.clone(), day(domain[0]), day(domain[domain.len() - 1])],
        );
        let mass = 1.0 / domain.len() as f64;
        for &date in domain {
            facts.insert(
                "possible_event_date",
                vec![source.clone(), id.clone(), day(date), number(mass)],
            );
        }
    }
}

#[cfg(test)]
mod constraints_tests;

/// Reuse the same hard constraints for the reader. Explicit evidence
/// supersedes tense hints. Keep the original mention offset for attribution.
fn render_hints(ms: Vec<Mention>, domains: &HashMap<Uuid, Vec<Date>>) -> HashMap<Uuid, String> {
    let mut hints = HashMap::<Uuid, String>::new();
    for m in ms {
        let days = &domains[&m.id];
        if days == &m.days {
            continue;
        }
        let text = hints
            .entry(m.source)
            .or_insert_with(|| format!("Reported {}.", m.statement));
        let range = match days.as_slice() {
            [] => "conflicting evidence".to_string(),
            [d] => d.to_string(),
            [a, b] => format!("{a} or {b}"),
            _ => format!(
                "{} through {} ({} possible days)",
                days[0],
                days[days.len() - 1],
                days.len()
            ),
        };
        use std::fmt::Write;
        if text.len() < 512 {
            let _ = write!(
                text,
                " {} at byte {} → {range}.",
                m.label.replace('_', " "),
                m.offset
            );
        }
    }
    hints
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datalog::{evaluate_caller_rules, term_to_json};
    use crate::storage::{Storage, mock::MockStorage};
    use crate::types::{EntityEntry, TenantContext};

    #[test]
    fn windows_follow_calendar_boundaries() {
        let anchor = "2024-03-01".parse().unwrap();
        let month = alternatives(anchor, "last_month").unwrap();
        assert_eq!(month.len(), 29);
        assert_eq!(month[28].to_string(), "2024-02-29");
        assert_eq!(alternatives(anchor, "yesterday").unwrap(), vec![month[28]]);
        assert_eq!(resolve_date("2/30", &month), None);
        assert_eq!(resolve_date("2023-02-28", &month), None);
        let mut mentions = Vec::new();
        extract(
            &EntityEntry {
                context_snippet: "last weekend and last week of May".into(),
                ..Default::default()
            },
            anchor,
            &mut mentions,
        );
        assert!(mentions.is_empty());
    }

    #[tokio::test]
    async fn last_week_is_one_distribution_with_deduplicated_union() {
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        let store = MockStorage::default();
        let row = EntityEntry {
            tenant_id: ctx.tenant_id,
            session_id: session,
            entity_id: Uuid::new_v4(),
            entity_type: "message".into(),
            context_snippet: serde_json::json!({
            "timestamp":"2022-04-18T09:00:00Z","content":"I dyed my hair last week."})
            .to_string(),
            ..Default::default()
        };
        store.entity_put(&ctx, &row).await.unwrap();
        let rules = [
            "days(S,M,D,P) :- possible_event_date(S,M,D,P).",
            "window(S,M,L,A,B,P) :- event_date_window(S,M,L,A,B,P).",
            "chosen(M,D,P) :- days(S,M,D,P), D <= \"2022-04-12\".",
            "chosen(M,D,P) :- days(S,M,D,P), D >= \"2022-04-12\", D <= \"2022-04-13\".",
            "mass(M,T) :- window(S,M,L,A,B,W), sum(chosen(M,D,P),P,T).",
            "total(M,T) :- window(S,M,L,A,B,W), sum(days(S,M,D,P),P,T).",
        ]
        .map(String::from);
        let out = evaluate_caller_rules(
            &store,
            &ctx,
            session,
            &rules,
            &["mass", "total", "window", "days"].map(String::from),
            &Default::default(),
            jiff::Timestamp::now(),
        )
        .await
        .unwrap();
        let days = &out.results["days"].tuples;
        assert_eq!(days.len(), 7);
        let window = &out.results["window"].tuples;
        assert_eq!(window.len(), 1);
        let w = &window[0];
        assert_eq!(w[0], Term::Const(row.entity_id));
        assert_eq!(term_to_json(&w[2]), "last_week");
        assert_eq!(term_to_json(&w[3]), "2022-04-11");
        assert_eq!(term_to_json(&w[4]), "2022-04-17");
        assert_eq!(term_to_json(&w[5]), 1.0);
        for (i, day) in days.iter().enumerate() {
            assert_eq!(day[..2], w[..2]);
            assert_eq!(term_to_json(&day[2]), format!("2022-04-{}", 11 + i));
            assert_eq!(term_to_json(&day[3]), 1.0 / 7.0);
        }
        for (pred, expected) in [("mass", 3.0 / 7.0), ("total", 1.0)] {
            let rows = &out.results[pred].tuples;
            assert_eq!(rows.len(), 1);
            assert!((term_to_json(&rows[0][1]).as_f64().unwrap() - expected).abs() < 1e-12);
        }
    }
    #[tokio::test]
    async fn confirmed_date_conditions_only_one_mention_and_retracts_cleanly() {
        let ctx = TenantContext {
            tenant_id: Uuid::new_v4(),
            session_origin: "test".into(),
        };
        let session = Uuid::new_v4();
        let store = MockStorage::default();
        let mut row=EntityEntry{tenant_id:ctx.tenant_id,session_id:session,entity_id:Uuid::new_v4(),
            entity_type:"message".into(),context_snippet:serde_json::json!({
            "timestamp":"2022-04-18T09:00:00Z","content":"I dyed my hair last week. I went swimming last week."}).to_string(),
            ..Default::default()};
        let original = row.entity_id;
        store.entity_put(&ctx, &row).await.unwrap();
        row.entity_id = Uuid::new_v4();
        row.context_snippet =
            serde_json::json!({"content":"Mary dyed Rory's hair on 4/12."}).to_string();
        store.entity_put(&ctx, &row).await.unwrap();
        let load = || super::super::load_session_facts(&store, &ctx, session);
        let initial = load().await.unwrap();
        let rows = initial.get("possible_event_date").unwrap();
        assert_eq!(rows.len(), 14);
        let mention = initial
            .get("event_date_offset")
            .unwrap()
            .iter()
            .min_by_key(|r| term_to_json(&r[1]).as_f64().unwrap() as usize)
            .map(|r| r[0].clone())
            .unwrap();
        let Term::Const(mention) = mention else {
            panic!("mention must be an ID")
        };
        let edge = crate::types::TypedEdge {
            tenant_id: ctx.tenant_id,
            session_id: session,
            src_id: row.entity_id,
            dst_id: original,
            edge_type: "confirms_event_date".into(),
            weight: 1.0,
            metadata: Some(serde_json::json!({"mention_id":mention,"date":"4/12"}).to_string()),
            created_at: jiff::Timestamp::now(),
        };
        store.typed_edge_put(&ctx, &edge).await.unwrap();
        let resolved = load().await.unwrap();
        let dates = resolved.get("possible_event_date").unwrap();
        assert_eq!(dates.len(), 8);
        assert!(resolved.contains(
            "possible_event_date",
            &[
                Term::Const(original),
                Term::Const(mention),
                Term::ConstStr("2022-04-12".into()),
                Term::ConstFloat(OrderedFloat(1.0))
            ]
        ));
        assert_eq!(resolved.get("event_date_support").unwrap().len(), 1);
        let mut second = edge.clone();
        row.entity_id = Uuid::new_v4();
        store.entity_put(&ctx, &row).await.unwrap();
        second.src_id = row.entity_id;
        second.metadata =
            Some(serde_json::json!({"mention_id":mention,"date":"2022-04-13"}).to_string());
        store.typed_edge_put(&ctx, &second).await.unwrap();
        let conflict = load().await.unwrap();
        assert!(conflict.contains(
            "event_date_conflict",
            &[Term::Const(original), Term::Const(mention)]
        ));
        assert_eq!(conflict.get("possible_event_date").unwrap().len(), 7);
        store.typed_edges.lock().await.clear();
        assert_eq!(load().await.unwrap().get("possible_event_date"), Some(rows));
    }

    #[test]
    fn elapsed_days_and_weeks_are_anchored_and_bounded() {
        let mut mentions = Vec::new();
        let entry = EntityEntry {
            context_snippet:
                "Three days ago, 2 weeks ago, a year ago, last Wednesday and 999999 days ago".into(),
            ..Default::default()
        };
        extract(&entry, "2024-03-03".parse().unwrap(), &mut mentions);
        assert_eq!(
            mentions
                .iter()
                .filter(|m| m.days.len() == 1)
                .map(|m| m.days[0].to_string())
                .collect::<Vec<_>>(),
            ["2024-02-29", "2024-02-18"]
        );
    }

    #[test]
    fn dates_resolve_locally_without_materializing_weekday_guesses() {
        let entry=EntityEntry{context_snippet:serde_json::json!({"timestamp":"2024-03-01T00:05:00+08:00","content":"Yesterday. Last Thursday. A month ago."}).to_string(),..Default::default()};
        let mut mentions = Vec::new();
        extract(&entry, "2024-02-29".parse().unwrap(), &mut mentions);
        assert_eq!(mentions.len(), 2);
        assert_eq!(mentions[0].days[0].to_string(), "2024-02-29");
        assert_eq!(
            mentions[1]
                .days
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["2024-02-22", "2024-02-29"]
        );
    }
}

//! Non-overlapping windows. Dream sorts on disk and retains only the open
//! group across input pages. Readers reproduce its revision from live turns.
use super::*;
use crate::{dream_pipeline::index_id, embedding::EmbeddingClient};

pub(crate) const KIND: &str = "dream_dialogue_window_v1";
const WIDTH: u64 = 6;
pub(crate) fn enabled() -> bool {
    on(TurnFeature::Windows)
}

pub(crate) fn key(row: &EntityEntry) -> Option<(Uuid, u64)> {
    let msg = parse_message_context(row)?;
    let session = msg.session_id.filter(|s| !s.trim().is_empty())?;
    // Message turn_index is zero-based. Dialogue ID suffixes are one-based.
    let n = if let Some(index) = row.properties.get("turn_index").and_then(Value::as_u64) {
        index
    } else {
        msg.id?
            .rsplit_once(':')?
            .1
            .parse::<u64>()
            .ok()?
            .checked_sub(1)?
    };
    let group = n / WIDTH;
    Some((
        index_id(KIND, row.session_id, &format!("{group}:{session}")),
        n,
    ))
}

fn line(row: &EntityEntry) -> Option<String> {
    if !row.state.is_retrievable()
        || !matches!(row.scope, crate::types::EntityScope::Session)
        || row.context_snippet.len() > 16384
    {
        return None;
    }
    let msg = parse_message_context(row)?;
    let text = msg.content?;
    let name = msg.speaker?;
    if text.trim().is_empty() || name.trim().is_empty() || msg.id?.is_empty() {
        return None;
    }
    Some(speaker::passage(&name, msg.timestamp.as_deref(), &text))
}

#[derive(Default)]
pub(crate) struct Writer {
    open: Option<(Uuid, u64, String)>,
    batch: Vec<(Uuid, String)>,
}
impl Writer {
    fn close(&mut self) {
        if let Some((id, _, text)) = self.open.take()
            && !text.is_empty()
        {
            self.batch.push((id, text))
        }
    }
    pub(crate) fn push(&mut self, row: &EntityEntry) {
        let Some((id, n)) = key(row) else { return };
        if self.open.as_ref().is_some_and(|t| t.0 != id) {
            self.close()
        }
        let Some((_, last, text)) = &mut self.open else {
            self.open = Some((id, n, line(row).unwrap_or_default()));
            return;
        };
        if text.is_empty() || last.checked_add(1) != Some(n) {
            text.clear();
            return;
        }
        *last = n;
        if let Some(s) = line(row) {
            text.push('\n');
            text.push_str(&s)
        } else {
            text.clear()
        }
    }
    pub(crate) async fn flush<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
        client: &EmbeddingClient,
        end: bool,
    ) -> anyhow::Result<usize> {
        if end {
            self.close()
        }
        if self.batch.is_empty() || (!end && self.batch.len() < 16) {
            return Ok(0);
        }
        let written =
            passages::write_vectors(storage, ctx, session, client, KIND, &self.batch).await?;
        self.batch.clear();
        Ok(written)
    }
}

pub(super) struct Window {
    pub members: Vec<usize>,
    vector: Vec<f32>,
}
pub(super) fn load(
    s: &Snapshot,
    stored: &HashMap<Uuid, EntityEntry>,
    model: &str,
    dim: usize,
) -> Vec<Window> {
    let mut groups = BTreeMap::<Uuid, Vec<_>>::new();
    for (i, f) in s.features.iter().enumerate() {
        if let Some((id, n)) = key(&s.rows[f.position])
            && stored.contains_key(&id)
        {
            groups.entry(id).or_default().push((n, i))
        }
    }
    groups
        .into_iter()
        .filter_map(|(id, mut rows)| {
            rows.sort_unstable();
            if rows
                .windows(2)
                .any(|w| w[0].0.checked_add(1) != Some(w[1].0))
            {
                return None;
            }
            let members: Vec<_> = rows.iter().map(|r| r.1).collect();
            let text = members
                .iter()
                .map(|&i| line(&s.rows[s.features[i].position]))
                .collect::<Option<Vec<_>>>()?
                .join("\n");
            let vector = passages::decode_kind(&stored[&id], model, &text, dim, KIND)?;
            Some(Window { members, vector })
        })
        .collect()
}

// A window vote is evidence of relevance only, never of attribution.
pub(super) fn vote(s: &Snapshot, turns: &mut BTreeMap<String, Turn>, query: &[f32], depth: usize) {
    let mut scores = s
        .windows
        .iter()
        .filter(|w| w.vector.len() == query.len())
        .map(|w| (crate::context_segment::cosine(query, &w.vector), w))
        .collect::<Vec<_>>();
    scores.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (rank, (_, w)) in scores
        .into_iter()
        .take(depth.div_ceil(WIDTH as usize))
        .enumerate()
    {
        for &i in &w.members {
            if let Some(t) = turns.get_mut(&s.features[i].id) {
                t.sources.insert("window", rank);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(i: usize) -> EntityEntry {
        EntityEntry{entity_id:Uuid::from_u128(i as u128),context_snippet:json!({"speaker":"Alex","session_id":"one","id":format!("m:{i}"),"content":format!("message {i}")}).to_string(),..Default::default()}
    }
    #[test]
    fn windows_span_pages_and_reject_gaps() {
        let mut w = Writer::default();
        for page in (1..=8).collect::<Vec<_>>().chunks(4) {
            for &i in page {
                w.push(&row(i))
            }
        }
        w.close();
        assert_eq!(w.batch.len(), 2);
        assert_eq!(w.batch[0].1.lines().count(), 6);
        assert_ne!(key(&row(6)).unwrap().0, key(&row(7)).unwrap().0);
        for i in 0..13 {
            let mut indexed = row(i + 1);
            indexed.properties = json!({"turn_index":i});
            assert_eq!(key(&indexed), key(&row(i + 1)));
        }
        for seq in [[1, 3], [2, 2]] {
            let mut w = Writer::default();
            for i in seq {
                w.push(&row(i))
            }
            w.close();
            assert!(w.batch.is_empty());
        }
    }
    #[test]
    fn window_revision_covers_each_member() {
        let mut w = Writer::default();
        w.push(&row(1));
        w.push(&row(2));
        w.close();
        let (id, text) = w.batch.pop().unwrap();
        let mut e = row(1);
        e.entity_type = KIND.into();
        e.state = crate::types::MemoryState::Unavailable;
        e.properties = json!({"model":passages::version("test"),"revision":crate::entity_extraction::content_hash(&text),"vector":"AACAPwAAAAA="});
        let stored = HashMap::from([(id, e)]);
        let s = Snapshot::parse(vec![row(2), row(1)]);
        let found = load(&s, &stored, "test", 2);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].members, vec![1, 0]);
        assert!(load(&Snapshot::parse(vec![row(1)]), &stored, "test", 2).is_empty());
        assert!(load(&s, &stored, "other", 2).is_empty());
    }
}

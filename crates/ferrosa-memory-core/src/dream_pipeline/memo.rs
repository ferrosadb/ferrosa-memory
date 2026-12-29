//! A bounded in-process cache of successful model responses. Only available
//! during a leased Dream. Claims, joins and provenance are rebuilt every run.
use super::*;
use std::collections::{HashMap, VecDeque};

type Key = [u8; 32];
#[derive(Default)]
pub(super) struct Cache {
    entries: HashMap<Key, Arc<[u8]>>,
    order: VecDeque<Key>,
    bytes: usize,
}
impl Cache {
    fn get(&self, k: &Key) -> Option<Arc<[u8]>> {
        self.entries.get(k).cloned()
    }
    fn put(&mut self, key: Key, value: Vec<u8>, capacity: usize) {
        if value.is_empty() || value.len() > capacity || self.entries.contains_key(&key) {
            return;
        }
        while self.bytes + value.len() > capacity || self.order.len() >= 32768 {
            let Some(first) = self.order.pop_front() else {
                break;
            };
            if let Some(old) = self.entries.remove(&first) {
                self.bytes -= old.len();
            }
        }
        self.bytes += value.len();
        self.entries.insert(key, value.into());
        self.order.push_back(key);
    }
}

/// A cache after a panic elsewhere holds whole entries, and is still usable.
fn open(cache: &std::sync::Mutex<Cache>) -> std::sync::MutexGuard<'_, Cache> {
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn fingerprint(tenant: Uuid, session: Uuid, version: &str, kind: &str, request: &[u8]) -> Key {
    let mut h = sha2::Sha256::new();
    h.update(tenant.as_bytes());
    h.update(session.as_bytes());
    for field in [version.as_bytes(), kind.as_bytes(), request] {
        h.update((field.len() as u64).to_le_bytes());
        h.update(field);
    }
    h.finalize().into()
}

// Only fixed-size link digests survive a lease. Inference outputs can
// contain source spans and belong to RunInputs, including on cancellation.
static CACHE: std::sync::LazyLock<std::sync::Mutex<Cache>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) async fn infer<T: Serialize + serde::de::DeserializeOwned, E>(
    kind: &str,
    request: &[u8],
    work: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, E> {
    let Ok(key) = INPUTS.try_with(|r| fingerprint(r.tenant, r.session, &r.version, kind, request))
    else {
        return work.await;
    };
    // Embedding fingerprints include provider URLs. Keep metric keys bounded and private.
    let metric = match kind {
        "extractor" => "model.extractor",
        "decision" => "model.decision",
        _ => "model.embedding",
    };
    let hit = INPUTS.with(|r| open(&r.responses).get(&key));
    if let Some(bytes) = hit
        && let Ok(result) = serde_json::from_slice(&bytes)
    {
        measure::count(metric, |m| m.cached += 1);
        tracing::trace!(kind, "Dream inference cache hit");
        return Ok(result);
    }
    let start = std::time::Instant::now();
    let res = work.await;
    measure::count(metric, |m| m.observe(start, res.is_err()));
    let result = res?;
    match serde_json::to_vec(&result) {
        Ok(bytes) => INPUTS.with(|r| open(&r.responses).put(key, bytes, 32 << 20)),
        Err(error) => tracing::warn!(kind, %error, "a model reply cannot be cached"),
    }
    Ok(result)
}

pub(super) fn known_digest(run: &RunInputs, revision: &str, id: Uuid, hash: &[u8]) -> bool {
    let key = fingerprint(
        run.tenant,
        run.session,
        &run.version,
        revision,
        id.as_bytes(),
    );
    open(&CACHE)
        .get(&key)
        .is_some_and(|prev| prev.as_ref() == hash)
}

// Publish only after the entire graph write and checkpoint succeeded. A lost
// cache entry, restart or a new checkpoint generation simply forces a probe.
pub(super) async fn remember_links(run: &Arc<RunInputs>, revision: String) -> Result<()> {
    if let Some(db) = run.witnesses.get() {
        remember(
            run,
            db,
            format!("mentions/{revision}"),
            "SELECT id,digest FROM witnesses",
        )
        .await?;
    }
    if let Some(db) = run.linked.get() {
        remember(run, db, revision, "SELECT id,digest FROM vectors").await?;
    }
    Ok(())
}

async fn remember(
    run: &Arc<RunInputs>,
    db: &scratch::ScratchDb,
    revision: String,
    query: &'static str,
) -> Result<()> {
    let run = run.clone();
    db.run(move |c| {
        let mut q = c.prepare(query)?;
        let mut rows = q.query([])?;
        while let Some(row) = rows.next()? {
            let id: Uuid = row.get(0)?;
            let key = fingerprint(
                run.tenant,
                run.session,
                &run.version,
                &revision,
                id.as_bytes(),
            );
            open(&CACHE).put(key, row.get(1)?, 32 << 20);
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revisions_and_namespaces_do_not_share_outputs() {
        let tenant = Uuid::new_v4();
        let session = Uuid::new_v4();
        let key = |t, s, v: &str, input: &str| fingerprint(t, s, v, "roles", input.as_bytes());
        let first = key(tenant, session, "v1", "old");
        let mut cache = Cache::default();
        cache.put(first, vec![1], 2);
        assert_eq!(cache.get(&first).unwrap().as_ref(), &[1]);
        for other in [
            key(tenant, session, "v1", "new"),
            key(tenant, session, "v2", "old"),
            key(Uuid::new_v4(), session, "v1", "old"),
            key(tenant, Uuid::new_v4(), "v1", "old"),
        ] {
            assert!(cache.get(&other).is_none());
        }
        cache.put(key(tenant, session, "v1", "new"), vec![2, 3], 2);
        assert!(cache.get(&first).is_none());
    }
}

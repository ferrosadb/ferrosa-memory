//! One paged source scan plus a final liveness scan. The temporary database
//! owns the sort keys, payloads and liveness flags, including on cancellation.
use super::scratch::ScratchDb;
use super::*;
use crate::document_chunking::TurnWindow;
use crate::entity_multihop::turns::{passages, windows};
use crate::ontology_reasoning::{Builder, evidence_graph, publish_builder};
use rusqlite::{Connection, params};
use tokio::sync::mpsc;

const PAGE: usize = 32;
static SLOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const SCHEMA:&str="
 CREATE TABLE states(id BLOB PRIMARY KEY,properties BLOB) WITHOUT ROWID;
 CREATE TABLE proposals(id BLOB PRIMARY KEY,body BLOB) WITHOUT ROWID;
 CREATE TABLE facts(id BLOB PRIMARY KEY,topic BLOB,valid BLOB,created BLOB,body BLOB) WITHOUT ROWID;
 CREATE INDEX topic_order ON facts(topic,valid,created,id);
 CREATE TABLE resolved(id BLOB PRIMARY KEY,body BLOB) WITHOUT ROWID;
 CREATE TABLE duplicates(id BLOB PRIMARY KEY) WITHOUT ROWID;
 CREATE TABLE legacy(body BLOB);
 CREATE TABLE digest(id BLOB PRIMARY KEY, value BLOB) WITHOUT ROWID;
 CREATE TABLE source(id BLOB PRIMARY KEY, body BLOB, stamp BLOB, turn TEXT COLLATE turn_order, speaker TEXT, win BLOB, seq BLOB, live INTEGER DEFAULT 0);
 CREATE INDEX chronology ON source(stamp,turn) WHERE turn IS NOT NULL;
 CREATE INDEX speakers ON source(speaker) WHERE speaker IS NOT NULL;
 CREATE TABLE indexed(id BLOB PRIMARY KEY, kind TEXT, source BLOB) WITHOUT ROWID;
 CREATE TABLE cited(id BLOB PRIMARY KEY, message TEXT) WITHOUT ROWID;
 CREATE TABLE messages(id BLOB PRIMARY KEY) WITHOUT ROWID;
";

/// Where a run notes the index rows it writes.
pub(super) async fn renewed_rows() -> Result<ScratchDb> {
    ScratchDb::new("CREATE TABLE renewed(id BLOB PRIMARY KEY) WITHOUT ROWID;").await
}

pub(super) async fn renew(run: &RunInputs, id: Uuid) -> Result<()> {
    run.renewed
        .run(move |c| {
            c.prepare_cached("INSERT OR IGNORE INTO renewed VALUES(?)")?
                .execute([id])?;
            Ok(())
        })
        .await
}

/// Delete the index rows of `kind` that were stored when this run began and
/// that it has not written again: every source they cite is gone. Call it
/// once the run has written all of that kind.
pub(super) async fn sweep<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    kind: &'static str,
) -> Result<()> {
    match inputs(ctx, session) {
        Some(run) => {
            let rows = run.sources.0.stream(move |c, tx| {
                id_pages(c, tx, "SELECT id FROM indexed WHERE kind=?", params![kind])
            });
            delete_rows(storage, ctx, session, rows, Some(&run.renewed)).await
        }
        None => Ok(()),
    }
}

fn id_pages(
    c: &Connection,
    tx: &mpsc::Sender<Result<Vec<Uuid>>>,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<()> {
    let mut query = c.prepare(sql)?;
    let mut rows = query.query(params)?;
    let mut page = Vec::with_capacity(PAGE);
    while let Some(row) = rows.next()? {
        page.push(row.get(0)?);
        if page.len() == PAGE && tx.blocking_send(Ok(std::mem::take(&mut page))).is_err() {
            return Ok(());
        }
    }
    if !page.is_empty() && tx.blocking_send(Ok(page)).is_err() {
        tracing::debug!("the reader of a Dream id list stopped early");
    }
    Ok(())
}

async fn delete_rows<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    mut pages: mpsc::Receiver<Result<Vec<Uuid>>>,
    renewed: Option<&ScratchDb>,
) -> Result<()> {
    while let Some(page) = pages.recv().await {
        let mut page = page?;
        if let Some(renewed) = renewed {
            page = renewed
                .run(move |c| {
                    let mut known = c.prepare("SELECT 1 FROM renewed WHERE id=?")?;
                    let mut stale = Vec::new();
                    for id in page {
                        if !known.exists([id])? {
                            stale.push(id);
                        }
                    }
                    Ok(stale)
                })
                .await?;
        }
        for id in page {
            storage.entity_delete(ctx, session, id).await?;
        }
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Scratch(pub(super) ScratchDb);

/// Note which sources a stored row says it was made from.
fn note_cited(c: &Connection, e: &EntityEntry) -> Result<()> {
    let mut put = c.prepare_cached(
        "INSERT INTO cited VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET message=coalesce(message,?2)",
    )?;
    if let Some(id) = e.properties["source_entity_id"].as_str() {
        let message = e.properties["source_message_id"].as_str();
        let message = message.filter(|message| !message.is_empty());
        match Uuid::parse_str(id) {
            Ok(id) => put.execute(params![id, message])?,
            Err(error) => {
                tracing::warn!(entity_id = %e.entity_id, %error, "a stored row cites a source that is no id");
                0
            }
        };
    } else if let Some(fact) = FactAssertion::from_entity_entry(e)? {
        // The others are ids that messages have in their conversation.
        for id in fact.source_ids.iter().flat_map(|id| Uuid::parse_str(id)) {
            put.execute(params![id, None::<String>])?;
        }
    }
    Ok(())
}

fn store_page(
    c: &mut Connection,
    rows: Vec<EntityEntry>,
    tenant: Uuid,
    session: Uuid,
) -> Result<u64> {
    let mut count = 0;
    let tr = c.transaction()?;
    {
        let mut put = tr.prepare(
            "INSERT INTO source(id,body,stamp,turn,speaker,win,seq) VALUES(?,?,?,?,?,?,?)",
        )?;
        for mut e in rows {
            anyhow::ensure!(
                e.session_id == session && e.tenant_id == tenant,
                "out-of-scope Dream row"
            );
            if is_legacy_proposal(&e) {
                tr.execute("INSERT INTO legacy VALUES(?)", [serde_json::to_vec(&e)?])?;
            }
            journal::stage(&tr, &e)?;
            if INDEX_TYPES.contains(&e.entity_type.as_str()) {
                let source = e.properties["source"]
                    .as_str()
                    .and_then(|id| Uuid::parse_str(id).ok());
                tr.execute(
                    "INSERT OR IGNORE INTO indexed VALUES(?,?,?)",
                    params![e.entity_id, e.entity_type, source],
                )?;
            }
            // A retry may resume after Resolve without executing it again.
            if e.entity_type == knowledge_lifecycle::FACT_ASSERTION_ENTITY_TYPE
                && e.state.is_retrievable()
            {
                tr.execute(
                    "INSERT INTO resolved VALUES(?,?)",
                    params![e.entity_id, serde_json::to_vec(&e)?],
                )?;
            }
            if !is_source_entry(&e) {
                note_cited(&tr, &e)?;
                continue;
            }
            tr.execute(
                "INSERT INTO digest VALUES(?,?)",
                params![e.entity_id, source_digest(&e).to_le_bytes()],
            )?;
            if !e.state.is_retrievable() {
                continue;
            }
            count += 1;
            // A message's id in its conversation can be a UUID as well, and
            // facts cite it next to the entity's.
            if let Some(Ok(id)) = source_message_id(&e).map(|id| Uuid::parse_str(&id)) {
                tr.execute("INSERT OR IGNORE INTO messages VALUES(?)", [id])?;
            }
            if let Some(properties) = e.properties.as_object_mut() {
                properties.remove("speaker_entity");
            }
            e.entity_embedding = None;
            e.description_embedding = None;
            let turn = conversation_turn_from_entry(&e);
            // Big-endian sign-biased nanos preserve Timestamp ordering across
            // the Unix epoch. NULL dates precede known dates as in Option.
            let stamp = turn
                .as_ref()
                .and_then(|t| t.timestamp)
                .map(|t| (t.as_nanosecond() ^ i128::MIN).to_be_bytes());
            let win = windows::enabled().then(|| windows::key(&e)).flatten();
            put.execute(params![
                e.entity_id,
                serde_json::to_vec(&e)?,
                stamp,
                turn.map(|t| t.source_id),
                source_speaker(&e),
                win.map(|r| r.0),
                win.map(|r| r.1.to_be_bytes())
            ])?;
        }
    }
    tr.commit()?;
    Ok(count)
}

impl Scratch {
    pub(super) async fn scan<S: Storage + ?Sized>(
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<Self> {
        if let Some(run) = inputs(ctx, session) {
            return Ok(run.sources.clone());
        }
        Ok(Self::prepare(storage, ctx, session).await?.0)
    }

    // The extraction cursor counts retrievable sources in arrival order.
    // Source rows are append-only, so rowid is a dense one-based seek key.
    pub(super) async fn page_after(&self, offset: u64, limit: usize) -> Result<Vec<EntityEntry>> {
        self.0
            .run(move |c| {
                let mut q = c.prepare_cached(
                    "SELECT body FROM source WHERE rowid>? ORDER BY rowid LIMIT ?",
                )?;
                let mut rows = q.query(params![
                    i64::try_from(offset)?,
                    i64::try_from(limit.min(PAGE))?
                ])?;
                let mut page = Vec::new();
                let mut size = 0;
                while let Some(row) = rows.next()? {
                    let bytes = row.get_ref(0)?.as_blob()?;
                    if !page.is_empty() && size + bytes.len() > 1 << 20 {
                        break;
                    }
                    page.push(serde_json::from_slice(bytes)?);
                    size += bytes.len();
                }
                Ok(page)
            })
            .await
    }

    /// [`Self::prepare`], after clearing what an interrupted run had left of
    /// sources that are gone.
    pub(super) async fn prepare_clean<S: Storage + ?Sized>(
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<(Self, u64, String)> {
        let prepared = Self::prepare(storage, ctx, session).await?;
        let cited = prepared.0.missing_sources().await?;
        if crate::derived_copies::clear_orphans(storage, ctx, session, cited).await? {
            return Self::prepare(storage, ctx, session).await;
        }
        Ok(prepared)
    }

    /// The sources that stored rows cite and that this session does not list.
    async fn missing_sources(&self) -> Result<Vec<crate::derived_copies::Source>> {
        self.0
            .run(|c| {
                let mut query = c.prepare(
                    "SELECT id,message FROM cited WHERE NOT EXISTS(
                        SELECT 1 FROM source WHERE source.id=cited.id) AND NOT EXISTS(
                        SELECT 1 FROM messages WHERE messages.id=cited.id)",
                )?;
                let rows = query.query_map([], |row| {
                    Ok(crate::derived_copies::Source {
                        id: row.get(0)?,
                        message_id: row.get(1)?,
                    })
                })?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    pub(super) async fn prepare<S: Storage + ?Sized>(
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<(Self, u64, String)> {
        let db = ScratchDb::new(SCHEMA).await?;
        let mut count = 0;
        let (tx, mut rx) = mpsc::channel(1);
        let producer = storage.entity_stream_session(ctx.clone(), session, PAGE, tx);
        let tenant = ctx.tenant_id;
        let consumer = async move {
            while let Some(rows) = rx.recv().await {
                let rows = rows?;
                count += db
                    .run(move |c| store_page(c, rows, tenant, session))
                    .await?;
            }
            let fingerprint = db
                .run(|c| {
                    let mut hash = sha2::Sha256::new();
                    let mut q = c.prepare("SELECT id,value FROM digest ORDER BY id")?;
                    let mut rows = q.query([])?;
                    while let Some(row) = rows.next()? {
                        hash.update(row.get_ref(0)?.as_blob()?);
                        hash.update(row.get_ref(1)?.as_blob()?);
                    }
                    Ok(format!("{:016x}", first_u64(&hash.finalize())))
                })
                .await?;
            anyhow::Ok((Self(db), count, fingerprint))
        };
        let (_, result) = tokio::join!(producer, consumer);
        result
    }

    pub(super) fn pages(&self, sql: &'static str) -> mpsc::Receiver<Result<Vec<EntityEntry>>> {
        self.0.stream(move |c, tx| {
            let mut q = c.prepare(sql)?;
            let mut rows = q.query([])?;
            let mut page = Vec::new();
            let mut size = 0;
            while let Some(row) = rows.next()? {
                let bytes = row.get_ref(0)?.as_blob()?;
                // Flush early on large payloads. Even a single oversized row
                // makes progress, and no source is truncated.
                if !page.is_empty() && (page.len() >= PAGE || size + bytes.len() > 1 << 20) {
                    if tx.blocking_send(Ok(std::mem::take(&mut page))).is_err() {
                        return Ok(());
                    }
                    size = 0;
                }
                size += bytes.len();
                page.push(serde_json::from_slice(bytes)?);
            }
            if !page.is_empty() {
                let _ = tx.blocking_send(Ok(page));
            }
            Ok(())
        })
    }

    // The persisted speaker format is one record per speaker. Flush each
    // record before reading the next group instead of retaining all groups.
    pub(super) async fn speakers<S: Storage + ?Sized>(
        &self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<usize> {
        let mut stream =
            self.pages("SELECT body FROM source WHERE speaker IS NOT NULL ORDER BY speaker");
        let mut group = BTreeMap::new();
        let mut written = 0;
        while let Some(batch) = stream.recv().await {
            for row in batch? {
                if let Some(name) = source_speaker(&row)
                    && !group.is_empty()
                    && !group.contains_key(&name)
                {
                    finish_speakers(&mut group);
                    written +=
                        write_speakers(storage, ctx, session, std::mem::take(&mut group)).await?;
                }
                add_speaker(&mut group, &row);
            }
        }
        finish_speakers(&mut group);
        Ok(written + write_speakers(storage, ctx, session, group).await?)
    }

    /// Clear what this run wrote from sources that a forget has taken away
    /// since they were read. A run calls it after it has written, and wherever
    /// it ends: the next run does not know these sources any more.
    pub(super) async fn cleanup<S: Storage + ?Sized>(
        &self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
    ) -> Result<()> {
        self.0
            .run(|c| {
                c.execute("UPDATE source SET live=0 WHERE live<>0", [])?;
                Ok(())
            })
            .await?;
        let (tx, mut rx) = mpsc::channel(1);
        let producer = storage.entity_stream_session(ctx.clone(), session, PAGE, tx);
        let consumer = async move {
            while let Some(chunk) = rx.recv().await {
                let keys: Vec<_> = chunk?
                    .into_iter()
                    .filter(|e| {
                        e.state.is_retrievable()
                            && is_source_entry(e)
                            && e.session_id == session
                            && e.tenant_id == ctx.tenant_id
                    })
                    .map(|e| (e.entity_id, source_digest(&e).to_le_bytes()))
                    .collect();
                self.0
                    .run(move |c| {
                        let tr = c.transaction()?;
                        {
                            let mut mark = tr.prepare("UPDATE source SET live=1 WHERE id=? AND (SELECT value FROM digest WHERE id=source.id)=?")?;
                            for key in keys {
                                mark.execute(key)?;
                            }
                        }
                        tr.commit()?;
                        Ok(())
                    })
                    .await?;
            }
            anyhow::Ok(())
        };
        let (_, marked) = tokio::join!(producer, consumer);
        marked?;
        let mut stream = self.pages("SELECT body FROM source WHERE live=0 ORDER BY id");
        while let Some(page) = stream.recv().await {
            for row in page? {
                crate::derived_copies::clear_late_copies(storage, ctx, &row).await?;
            }
        }
        // What an earlier, interrupted run noted about a turn that is gone.
        let orphans = self.0.stream(|c, tx| {
            id_pages(
                c,
                tx,
                "SELECT id FROM indexed WHERE source IS NOT NULL AND NOT EXISTS(
                    SELECT 1 FROM source WHERE source.id=indexed.source AND live=1)",
                [],
            )
        });
        delete_rows(storage, ctx, session, orphans, None).await
    }
    async fn chunks<S: Storage + ?Sized>(
        &mut self,
        storage: &S,
        ctx: &TenantContext,
        session: Uuid,
        embedder: &mut DreamEmbedder<'_>,
        options: &DreamPipelineOptions,
    ) -> Result<usize> {
        let mut turns =
            self.pages("SELECT body FROM source WHERE turn IS NOT NULL ORDER BY stamp,turn");
        // Oversized custom windows cause earlier flushes. Never reject a
        // session or drop the next turn just to bound an overlap buffer.
        let mut config = options.chunk.clone();
        config.max_turns = config.max_turns.min(128);
        config.max_chars = config.max_chars.min(1 << 20);
        let mut window = TurnWindow::default();
        let mut pending = None;
        let mut prev = None;
        let now = Timestamp::now();
        let ids = ScratchDb::new("CREATE TABLE current(id BLOB PRIMARY KEY) WITHOUT ROWID").await?;
        let mut count = 0;
        while let Some(page) = turns.recv().await {
            let batch = page?;
            for row in batch {
                let turn = conversation_turn_from_entry(&row).context("invalid spooled turn")?;
                if let Some(chunk) = window.push(turn, &config)
                    && let Some(last) = pending.replace(chunk)
                {
                    let next = pending.as_ref().map(|c| semantic_id(session, c));
                    write_chunk(
                        storage,
                        ctx,
                        session,
                        &last,
                        embedder,
                        ChunkLinks { now, prev, next },
                    )
                    .await?;
                    let id = semantic_id(session, &last);
                    ids.run(move |c| {
                        c.execute("INSERT OR IGNORE INTO current VALUES (?)", [id])?;
                        Ok(())
                    })
                    .await?;
                    prev = Some(id);
                    count += 1;
                }
            }
        }
        let mut rest = pending.into_iter().chain(window.finish()).peekable();
        while let Some(last) = rest.next() {
            let next = rest.peek().map(|c| semantic_id(session, c));
            write_chunk(
                storage,
                ctx,
                session,
                &last,
                embedder,
                ChunkLinks { now, prev, next },
            )
            .await?;
            let id = semantic_id(session, &last);
            ids.run(move |c| {
                c.execute("INSERT OR IGNORE INTO current VALUES (?)", [id])?;
                Ok(())
            })
            .await?;
            prev = Some(id);
            count += 1;
        }
        // Prune only after the complete replacement is durable. Read keys
        // through a bounded channel and look up membership in scratch.
        let (tx, mut rx) = mpsc::channel(1);
        let producer = storage.document_chunk_id_stream(
            ctx.clone(),
            session,
            semantic_document_id(session),
            tx,
        );
        let consumer = async move {
            while let Some(page) = rx.recv().await {
                let page = page?;
                let stale = ids
                    .run(move |c| {
                        let mut q = c.prepare("SELECT 1 FROM current WHERE id=?")?;
                        let mut stale = vec![];
                        for id in page {
                            if !q.exists([id])? {
                                stale.push(id);
                            }
                        }
                        Ok(stale)
                    })
                    .await?;
                for id in stale {
                    storage.document_chunk_delete(ctx, session, id).await?;
                }
            }
            anyhow::Ok(())
        };
        tokio::join!(producer, consumer).1?;
        Ok(count)
    }
}

pub(super) async fn run<S: Storage + Send + Sync + 'static>(
    runner: &StorageDreamRunner<S>,
    ctx: &TenantContext,
    session: Uuid,
) -> Result<PhaseOutcome> {
    let _slot = SLOT.lock().await;
    let storage = runner.storage.as_ref();
    let opts = &runner.options;
    let mut scratch = Scratch::scan(storage, ctx, session)
        .await
        .context("dream Index could not load session")?;
    let mut embedder = DreamEmbedder::new(runner.embedding.as_ref(), &runner.embedding_outage);
    let result = async {
        // The extraction server finds relationships without a dictionary.
        let plain = crate::ontology_discovery::Profile::default();
        let profile = (runner.ontology.discovery.as_deref())
            .or_else(|| evidence_graph::enabled().then_some(&plain));
        if opts.synthesis {
            Box::pin(super::synthesis::build(storage, ctx, session, &scratch)).await?;
            Box::pin(super::profiles::build(storage, ctx, session, &scratch)).await?;
        }
        for kind in [super::synthesis::KIND, super::profiles::KIND] {
            sweep(storage, ctx, session, kind).await?;
        }
        let mut builder = Builder::default();
        let mut client = passages::configured(runner.embedding.as_ref());
        let mut written = 0;
        if profile.is_some() || client.is_some() {
            let mut pages = scratch.pages("SELECT body FROM source ORDER BY rowid");
            while let Some(batch) = pages.recv().await {
                let batch = batch?;
                if let Some(profile) = profile {
                    builder.batch(profile, ctx, session, &batch).await?;
                }
                if let Some(active) = client {
                    match embedder.passage_result(
                        passages::publish(storage, ctx, session, active, &batch).await,
                    )? {
                        Some(n) => written += n,
                        None => client = None,
                    }
                }
            }
        }
        if let Some(client) = client
            && windows::enabled()
        {
            let mut writer = windows::Writer::default();
            let mut pages =
                scratch.pages("SELECT body FROM source WHERE win IS NOT NULL ORDER BY win,seq,id");
            let mut complete = true;
            while let Some(batch) = pages.recv().await {
                for row in batch? {
                    writer.push(&row)
                }
                let Some(n) = embedder
                    .passage_result(writer.flush(storage, ctx, session, client, false).await)?
                else {
                    complete = false;
                    break;
                };
                written += n;
            }
            if complete {
                written += embedder
                    .passage_result(writer.flush(storage, ctx, session, client, true).await)?
                    .unwrap_or_default();
            }
        }
        let promoted = measure::writes(
            "index.promote",
            publish_builder(storage, ctx, session, profile.map(|_| builder)),
        )
        .await?;
        written +=
            measure::writes("index.speakers", scratch.speakers(storage, ctx, session)).await?;
        sweep(storage, ctx, session, SPEAKER_INDEX_TYPE).await?;
        written += measure::writes(
            "index.chunks",
            scratch.chunks(storage, ctx, session, &mut embedder, opts),
        )
        .await?;
        Ok::<_, anyhow::Error>((promoted, written as u64))
    }
    .await;
    // A source forgotten during a partial write must still lose all copies.
    scratch
        .cleanup(storage, ctx, session)
        .await
        .context("dream Index could not load session during cleanup")?;
    let (promoted, written) = result?;
    let stats = DreamPhaseStats {
        facts: promoted as u64,
        processed: written,
        entities: written,
        ..Default::default()
    };
    Ok(PhaseOutcome {
        embedding_gap: embedder.gap(),
        ..PhaseOutcome::with_stats(written, stats)
    })
}

/// Write the chunks of `entries` as the index phase does after reading them.
#[cfg(test)]
pub(crate) async fn chunk_entries<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
    entries: &[EntityEntry],
    embedder: &mut DreamEmbedder<'_>,
    options: &DreamPipelineOptions,
) -> Result<usize> {
    let db = ScratchDb::new(SCHEMA).await?;
    let (tenant, rows) = (ctx.tenant_id, entries.to_vec());
    db.run(move |c| store_page(c, rows, tenant, session))
        .await?;
    Scratch(db)
        .chunks(storage, ctx, session, embedder, options)
        .await
}

/// Write every name index search reads, from what `session` stores.
#[cfg(test)]
pub(crate) async fn index_names<S: Storage + ?Sized>(
    storage: &S,
    ctx: &TenantContext,
    session: Uuid,
) -> Result<()> {
    let scratch = Scratch::scan(storage, ctx, session).await?;
    scratch.speakers(storage, ctx, session).await?;
    for phase in [
        DreamPhase::Temporal,
        DreamPhase::Spatial,
        DreamPhase::Relate,
    ] {
        lifecycle_stream::run(storage, ctx, session, phase).await?;
    }
    Ok(())
}

#[cfg(test)]
mod retention {
    use super::*;

    #[cfg(target_os = "macos")]
    fn sample(stage: &str) {
        // SAFETY: a null zone asks malloc to aggregate across all zones.
        let heap = unsafe {
            let mut stats: libc::malloc_statistics_t = std::mem::zeroed();
            libc::malloc_zone_statistics(std::ptr::null_mut(), &mut stats);
            stats
        };
        eprintln!(
            "stage={stage} live_bytes={} allocated_bytes={}",
            heap.size_in_use, heap.size_allocated
        );
    }
    #[cfg(not(target_os = "macos"))]
    fn sample(_: &str) {}

    #[test]
    fn source_counts_exclude_prior_extraction_outputs() -> Result<()> {
        let mut con = Connection::open_in_memory()?;
        con.create_collation("turn_order", str::cmp)?;
        con.execute_batch(SCHEMA)?;
        let tenant = Uuid::new_v4();
        let session = Uuid::new_v4();
        let mut row = EntityEntry {
            tenant_id: tenant,
            session_id: session,
            entity_id: Uuid::new_v4(),
            entity_type: "agent_event".into(),
            state: MemoryState::Active,
            ..Default::default()
        };
        let mut rows = vec![row.clone()];
        row.entity_id = Uuid::new_v4();
        row.properties = serde_json::json!({"extraction_derived":true});
        rows.push(row);
        assert_eq!(store_page(&mut con, rows, tenant, session)?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn conversation_pages_release_scratch_on_completion_and_cancel() -> Result<()> {
        let tenant = Uuid::new_v4();
        let session = Uuid::new_v4();
        // Generate on the producer side so the test never holds a source corpus.
        sample("start");
        for cancel in [false, true, false, true] {
            let db = ScratchDb::new(SCHEMA).await?;
            let released = db.release_probe();
            db.run(move |c|{
                for page in 0..32 {
                    let rows=(0..PAGE).map(|n|{
                        let id=page*PAGE+n+1;
                        EntityEntry{
                            tenant_id:tenant,session_id:session,entity_id:Uuid::from_u128(id as u128),
                            entity_type:"agent_event".into(),
                            context_snippet:serde_json::json!({"speaker":"Test","session_id":session,"id":id.to_string(),"content":"x".repeat(16384)}).to_string(),
                            state:crate::types::MemoryState::Active,
                            ..Default::default()
                        }
                    }).collect();
                    store_page(c,rows,tenant,session)?;
                }
                Ok(())
            }).await?;
            sample("written");
            let mut rx = Scratch(db).pages("SELECT body FROM source ORDER BY rowid");
            let mut count = 0;
            while let Some(page) = rx.recv().await {
                let page = page?;
                assert!(page.len() <= PAGE);
                count += page.len();
                if count == PAGE {
                    sample("reading");
                }
                if cancel {
                    break;
                }
            }
            assert_eq!(count, if cancel { PAGE } else { 32 * PAGE });
            drop(rx);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !released() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await?;
            sample(if cancel { "cancelled" } else { "finished" });
        }
        Ok(())
    }
}

//! Reading what monitored folders hold, for `search`, `get`, `chunk_ctx` and
//! `folders`.
//!
//! A stored passage is returned only after `hydrate` found it in its file's
//! row and not among the forgotten ones. That one rule hides text of a deleted
//! or changed file, text a crash left behind and text that was forgotten, each
//! from the moment it stops being current.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use ordered_float::OrderedFloat;
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use super::Partitions;
use super::ledger::{self, FileRow, FileState, FolderRow, FolderState, Ledger, Placed, part_id};
use super::suppress;
use crate::cql_storage::telling_words;
use crate::hybrid_search::SearchResult;
use crate::storage::Storage;
use crate::types::{DocumentChunk, TenantContext};

const FOLDERS_AT_ONCE: usize = 4;
/// How long a search waits for all folders together. Later answers are left
/// out, and the search says so.
const BUDGET: Duration = Duration::from_secs(2);
/// Files looked for by name, per folder.
const FILES_BY_NAME: usize = 4;
const HYDRATE_AT_ONCE: usize = 8;
/// What a passage found only by its meaning counts, against 1 for one that
/// holds every word of the query.
const MEANING_ONLY: f64 = 0.3;

/// What to look for.
#[derive(Debug, Clone, Copy)]
pub struct FolderQuery<'a> {
    pub text: &'a str,
    pub vector: Option<&'a [f32]>,
    pub limit: usize,
    /// Weights of the two rankings, on the scale of
    /// [`crate::hybrid_search::FusionConfig`].
    pub text_weight: f64,
    pub vector_weight: f64,
}

/// What was found, best first.
#[derive(Debug, Default)]
pub struct FolderHits {
    pub results: Vec<SearchResult>,
    /// Where each result is: folder, file and lines.
    pub locations: HashMap<Uuid, Value>,
    /// The partition each result is in.
    pub partitions: HashMap<Uuid, Uuid>,
    /// What the search has to tell its caller, such as a folder left out.
    pub notes: Vec<String>,
}

/// Search every folder of the tenant. Never fails: a folder that cannot be
/// searched is named in the notes.
pub async fn search(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    query: &FolderQuery<'_>,
) -> FolderHits {
    let mut hits = FolderHits::default();
    let deadline = Instant::now() + BUDGET;
    let listed = tokio::time::timeout_at(deadline, ledger::list_folders(storage, ctx)).await;
    let folders = match listed.map_err(anyhow::Error::from).flatten() {
        Ok(folders) => folders,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "listing monitored folders failed");
            hits.notes
                .push("Monitored folders were not searched: their list could not be read.".into());
            return hits;
        }
    };
    let found = hits
        .search_all(storage, ctx, &folders, query, deadline)
        .await;
    // Started in order, and only as many as it takes to fill the page.
    let rows: Vec<_> = found
        .into_iter()
        .map(|(folder, c)| async move {
            let row = hydrate(storage, ctx, folder, c.row).await;
            (folder, c.score, c.source, row)
        })
        .collect();
    let mut current = stream::iter(rows).buffered(HYDRATE_AT_ONCE);
    while hits.results.len() < query.limit
        && let Some((folder, score, source, row)) = current.next().await
    {
        match row {
            Ok(Some(row)) => hits.add(score, source, row),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(error = %format!("{error:#}"), "reading a passage's file failed");
                hits.notes.push(format!(
                    "A match in the folder {:?} was left out: its file could not be read.",
                    folder.label
                ));
            }
        }
    }
    drop(current);
    hits
}

impl FolderHits {
    /// What every folder has, best first. Notes the folders that fail.
    async fn search_all<'f>(
        &mut self,
        storage: &(impl Storage + ?Sized),
        ctx: &TenantContext,
        folders: &'f [FolderRow],
        query: &FolderQuery<'_>,
        deadline: Instant,
    ) -> Vec<(&'f FolderRow, Candidate)> {
        let words = telling_words(query.text);
        let searches: Vec<_> = folders
            .iter()
            .filter(|folder| folder.state != FolderState::Removing)
            .map(|folder| {
                let candidates = candidates(storage, ctx, folder, query, &words);
                async move { (folder, tokio::time::timeout_at(deadline, candidates).await) }
            })
            .collect();
        let searched: Vec<_> = stream::iter(searches)
            .buffered(FOLDERS_AT_ONCE)
            .collect()
            .await;

        let mut found = Vec::new();
        for (folder, outcome) in searched {
            match outcome.map_err(anyhow::Error::from).flatten() {
                Ok(candidates) => found.extend(candidates.into_iter().map(|c| (folder, c))),
                Err(error) => {
                    tracing::warn!(folder = %folder.label, error = %format!("{error:#}"),
                        "searching a monitored folder failed");
                    self.notes.push(format!(
                        "The folder {:?} was not searched: it failed or did not answer in time.",
                        folder.label
                    ));
                }
            }
        }
        found.sort_by_key(|(_, candidate)| Reverse(OrderedFloat(candidate.score)));
        found
    }

    fn add(&mut self, score: f64, source: &str, row: DocumentChunk) {
        let kind = crate::hybrid_search::classify_memory_kind("document_chunk", source, None);
        self.results.push(SearchResult {
            id: row.chunk_id,
            source: source.to_owned(),
            memory_kind: kind.to_owned(),
            content: row.content,
            score,
            result_type: "document_chunk".to_owned(),
            document_id: Some(row.document_id),
            prev_chunk_id: row.prev_chunk_id,
            next_chunk_id: row.next_chunk_id,
            hint: None,
            expanded_context: Vec::new(),
            fetch_id: None,
        });
        self.locations.insert(row.chunk_id, row.metadata);
        self.partitions.insert(row.chunk_id, row.session_id);
    }
}

/// Put `found` among `results`, which are sorted best first, and keep `limit`.
/// Folders hold far more text than a person's notes, so they get at most half
/// of the places, and more only when nothing else fills them.
pub fn merge(results: &mut Vec<SearchResult>, mut found: Vec<SearchResult>, limit: usize) {
    found.truncate(limit.div_ceil(2).max(limit.saturating_sub(results.len())));
    results.extend(found);
    results.sort_by_key(|result| Reverse(OrderedFloat(result.score)));
    results.truncate(limit);
}

struct Candidate {
    row: DocumentChunk,
    source: &'static str,
    score: f64,
}

/// One passage while the rankings that found it are put together.
struct Ranked {
    row: DocumentChunk,
    /// Which words of the query it holds, one bit each.
    words: u64,
    text_rank: Option<usize>,
    vector_rank: Option<usize>,
}

/// Passages of one folder that may answer the query.
async fn candidates(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    folder: &FolderRow,
    query: &FolderQuery<'_>,
    words: &[String],
) -> anyhow::Result<Vec<Candidate>> {
    let partitions = Partitions::of(ctx.tenant_id, folder.id);
    let by_text = async {
        if query.text_weight > 0.0 && !words.is_empty() {
            storage
                .folder_text_search(ctx, partitions.passages, query.text, query.limit)
                .await
        } else {
            Ok(Vec::new())
        }
    };
    let by_name = async {
        if query.text_weight > 0.0 && !words.is_empty() {
            files_by_name(storage, ctx, &partitions, query.text).await
        } else {
            Ok(Vec::new())
        }
    };
    let by_vector = async {
        match query.vector.filter(|_| query.vector_weight > 0.0) {
            Some(vector) => {
                storage
                    .folder_vector_search(ctx, partitions.passages, vector, query.limit)
                    .await
            }
            None => Ok(Vec::new()),
        }
    };
    let (by_text, by_name, by_vector) = tokio::try_join!(by_text, by_name, by_vector)?;

    let mut ranking = Ranking::default();
    for (n, row) in by_text.into_iter().enumerate() {
        let held = words_in(words, &row.bm25_text);
        ranking.add(row, held).text(n);
    }
    for (n, (path, row)) in by_name.into_iter().enumerate() {
        let held = words_in(words, &path) | words_in(words, &row.bm25_text);
        ranking.add(row, held).text(n);
    }
    for (n, row) in by_vector.into_iter().enumerate() {
        ranking.add(row, 0).vector_rank = Some(n);
    }
    let scored = ranking.0.into_values();
    Ok(scored.map(|r| r.score(words.len(), query)).collect())
}

#[derive(Default)]
struct Ranking(HashMap<Uuid, Ranked>);

impl Ranking {
    /// The place of `row`, which holds `words` of the query.
    fn add(&mut self, row: DocumentChunk, words: u64) -> &mut Ranked {
        let ranked = self.0.entry(row.chunk_id).or_insert(Ranked {
            row,
            words: 0,
            text_rank: None,
            vector_rank: None,
        });
        ranked.words |= words;
        ranked
    }
}

impl Ranked {
    fn text(&mut self, rank: usize) {
        self.text_rank = Some(self.text_rank.map_or(rank, |known| known.min(rank)));
    }

    /// On the scale of the merged search: reciprocal ranks, as each leg there
    /// has, plus the share a result of the main query gets.
    fn score(self, words: usize, query: &FolderQuery<'_>) -> Candidate {
        let coverage = f64::from(self.words.count_ones()) / words.max(1) as f64;
        let share = |rank: Option<usize>| rank.map_or(0.0, |n| 1.0 / (61.0 + n as f64));
        let meaning = if self.vector_rank.is_some() {
            MEANING_ONLY
        } else {
            0.0
        };
        let best = share(
            [self.text_rank, self.vector_rank]
                .into_iter()
                .flatten()
                .min(),
        );
        Candidate {
            source: match (self.text_rank, self.vector_rank) {
                (Some(_), Some(_)) => "folder_text+folder_vector",
                (None, Some(_)) => "folder_vector",
                _ => "folder_text",
            },
            score: query.text_weight * coverage * share(self.text_rank)
                + query.vector_weight * share(self.vector_rank)
                + 4.0 * coverage.max(meaning) * best,
            row: self.row,
        }
    }
}

/// Which of `words` are words of `text`, one bit each.
fn words_in(words: &[String], text: &str) -> u64 {
    let mut held = 0;
    for token in text.split(|c: char| !c.is_alphanumeric()) {
        if token.is_empty() {
            continue;
        }
        let token = token.to_lowercase();
        for (n, _) in words.iter().enumerate().filter(|(_, word)| **word == token) {
            held |= 1 << n;
        }
    }
    held
}

/// The paths that match the query, each with the file's first passage, or the
/// latest one of a log.
async fn files_by_name(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    partitions: &Partitions,
    query: &str,
) -> anyhow::Result<Vec<(String, DocumentChunk)>> {
    let ledger = Ledger {
        storage,
        ctx,
        files: partitions.files,
    };
    let rows = storage
        .folder_text_search(ctx, partitions.files, query, FILES_BY_NAME)
        .await?;
    let mut found = Vec::new();
    for row in rows {
        let file = ledger::file_row(&row)?;
        let passage = match &file.sealed {
            None => file.passages.first().copied(),
            Some(sealed) => {
                let part = ledger.get(part_id(file.id, sealed.parts)).await?;
                part.and_then(|part| part.passages.last().copied())
            }
        };
        let Some(Placed(id, ..)) = passage else {
            continue;
        };
        let row = storage
            .document_chunk_get(ctx, partitions.passages, id)
            .await?;
        found.extend(row.map(|row| (ledger::path_words(&file.path), row)));
    }
    Ok(found)
}

/// `row` with its place in its file filled in, or `None` when the file does
/// not hold it any more or it was forgotten.
async fn hydrate(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    folder: &FolderRow,
    mut row: DocumentChunk,
) -> anyhow::Result<Option<DocumentChunk>> {
    let partitions = Partitions::of(ctx.tenant_id, folder.id);
    let ledger = Ledger {
        storage,
        ctx,
        files: partitions.files,
    };
    let (text, forgotten) = tokio::try_join!(
        ledger.get(row.document_id),
        suppress::is_forgotten(storage, ctx, &partitions, row.chunk_id)
    )?;
    let Some(text) = text.filter(|text| text.state == FileState::Stored && !forgotten) else {
        return Ok(None);
    };
    let Some(at) = text.passages.iter().position(|p| p.0 == row.chunk_id) else {
        return Ok(None);
    };
    let path = match text.part_of {
        None => text.path.clone(),
        Some((log, _)) => match ledger.get(log).await? {
            Some(log) if log.state == FileState::Stored => log.path,
            _ => return Ok(None),
        },
    };
    let Placed(_, first, last) = text.passages[at];
    row.prev_chunk_id = match at.checked_sub(1) {
        Some(before) => Some(text.passages[before].0),
        None => beside(&ledger, &text, false).await?,
    };
    row.next_chunk_id = match text.passages.get(at + 1) {
        Some(after) => Some(after.0),
        None => beside(&ledger, &text, true).await?,
    };
    row.ordinal = i32::try_from(first).unwrap_or(i32::MAX);
    row.source_doc_id = format!("{}/{path}", folder.path);
    row.metadata = json!({
        "folder": folder.label,
        "file": path,
        "path": row.source_doc_id,
        "lines": format!("{first}-{last}"),
    });
    row.title = path;
    Ok(Some(row))
}

/// The passage of a log that follows the part `text`, or is before it.
async fn beside<S: Storage + ?Sized>(
    ledger: &Ledger<'_, S>,
    text: &FileRow,
    after: bool,
) -> anyhow::Result<Option<Uuid>> {
    let neighbour = text.part_of.and_then(|(log, number)| {
        let number = if after {
            number.checked_add(1)
        } else {
            number.checked_sub(1)
        };
        number.map(|number| part_id(log, number))
    });
    let Some(neighbour) = neighbour else {
        return Ok(None);
    };
    let passages = ledger.get(neighbour).await?.map(|part| part.passages);
    let passage = passages.and_then(|p| {
        if after {
            p.first().copied()
        } else {
            p.last().copied()
        }
    });
    Ok(passage.map(|p| p.0))
}

/// A document passage by id. For a passage of a monitored folder its place in
/// the file is filled in, and `None` means it is not in memory any more.
///
/// # Errors
///
/// The database could not be read.
pub async fn read_passage(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
    partition: Uuid,
    id: Uuid,
) -> anyhow::Result<Option<DocumentChunk>> {
    let Some(row) = storage.document_chunk_get(ctx, partition, id).await? else {
        return Ok(None);
    };
    let Some(meta) = ledger::passage_meta(&row) else {
        return Ok(Some(row));
    };
    match ledger::get_folder(storage, ctx, meta.folder).await? {
        Some(folder) if folder.state != FolderState::Removing => {
            hydrate(storage, ctx, &folder, row).await
        }
        _ => Ok(None),
    }
}

/// How many rows of `document_chunks` only keep track of folders and hold no
/// text, so that counts of what is in memory can leave them out.
///
/// # Errors
///
/// The database could not be read.
pub async fn bookkeeping_rows(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
) -> anyhow::Result<usize> {
    let folders = ledger::list_folders(storage, ctx).await?;
    let mut rows = folders.len();
    for folder in folders {
        let partitions = Partitions::of(ctx.tenant_id, folder.id);
        for partition in [partitions.files, partitions.forgotten] {
            rows += storage.document_chunk_count(ctx, Some(partition)).await?;
        }
    }
    Ok(rows)
}

/// The tenant's folders as the `folders` tool and `fmem monitor list` show
/// them.
///
/// # Errors
///
/// The database could not be read.
pub async fn describe_folders(
    storage: &(impl Storage + ?Sized),
    ctx: &TenantContext,
) -> anyhow::Result<Value> {
    let folders = ledger::list_folders(storage, ctx).await?;
    let described: Vec<Value> = folders.iter().map(describe).collect();
    Ok(json!({ "folders": described }))
}

fn describe(folder: &FolderRow) -> Value {
    let skipped: serde_json::Map<String, Value> = folder
        .skipped
        .iter()
        .map(|(reason, count)| (reason.describe().to_owned(), json!(count)))
        .collect();
    let examples: Vec<Value> = folder
        .skipped_examples
        .iter()
        .map(|(path, reason)| json!({"path": path, "reason": reason.describe()}))
        .collect();
    json!({
        "id": folder.id,
        "name": folder.label,
        "path": folder.path,
        "only_files": folder.files_pattern,
        "state": folder.state,
        "files": folder.files,
        "passages": folder.passages,
        "files_waiting_for_vectors": folder.waiting_for_vectors,
        "secrets_removed": folder.redacted,
        "skipped": skipped,
        "skipped_examples": examples,
        "problem": folder.problem,
        "vector_problem": folder.vector_problem,
        "checked_regularly_only": folder.polled,
        "last_check": folder.last_check,
        "last_change": folder.last_change,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(n: u128, score: f64) -> SearchResult {
        SearchResult {
            id: Uuid::from_u128(n),
            source: String::new(),
            memory_kind: String::new(),
            content: String::new(),
            score,
            result_type: String::new(),
            document_id: None,
            prev_chunk_id: None,
            next_chunk_id: None,
            hint: None,
            expanded_context: Vec::new(),
            fetch_id: None,
        }
    }

    #[test]
    fn folders_fill_half_a_page_or_what_others_leave() {
        let folder = || (100..120).map(|n| result(n, 9.0)).collect::<Vec<_>>();
        let from_folders = |others: u128| {
            let mut page: Vec<_> = (0..others).map(|n| result(n, 1.0)).collect();
            merge(&mut page, folder(), 10);
            assert_eq!(page.len(), 10);
            page.iter().filter(|r| r.score > 5.0).count()
        };
        assert_eq!(from_folders(10), 5);
        assert_eq!(from_folders(2), 8);
        assert_eq!(from_folders(0), 10);
    }

    #[test]
    fn a_passage_with_every_word_beats_one_with_a_common_word() {
        let words: Vec<String> = ["deploy", "rollback", "steps"].map(String::from).into();
        let score = |text: &str, text_rank, vector_rank| {
            let row = ledger::blank(Uuid::nil(), Uuid::nil(), "", &()).unwrap();
            let ranked = Ranked {
                row,
                words: words_in(&words, text),
                text_rank,
                vector_rank,
            };
            let query = FolderQuery {
                text: "",
                vector: None,
                limit: 10,
                text_weight: 2.5,
                vector_weight: 1.5,
            };
            ranked.score(words.len(), &query).score
        };
        let full = score("Rollback: deploy steps, deploy again", Some(3), None);
        assert!(full > score("the steps", Some(0), None));
        assert!(full > score("", None, Some(0)));
        assert!(score("", None, Some(0)) > 0.0);
    }
}

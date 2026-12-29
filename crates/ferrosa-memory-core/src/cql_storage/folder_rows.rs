//! Rows of monitored folders in `document_chunks` (see
//! [`crate::folder_monitor`]).
//!
//! Every partition here belongs to one folder and is named in full, so each
//! statement touches one `(tenant_id, session_id)` partition. The two searches
//! run at `LOCAL_ONE`: with the whole partition key given, the engine then
//! ranks inside the partition instead of ranking the whole table and dropping
//! the rows of other partitions afterwards.
//!
//! Unlike [`Storage::document_chunk_put`] no per-word rows are written. Folder
//! text is searched through the full-text and vector indexes only.

use scylla::statement::{Consistency, query::Query};

use super::*;

/// Every column but the vector, which no folder reader needs back.
const COLUMNS: &str = "tenant_id, session_id, document_id, chunk_id, ordinal, source_doc_id, \
     title, section_path, semantic_kind, content, bm25_text, token_count, content_hash, metadata, \
     created_at, updated_at";

/// Longest OR query sent to the engine. The rest of a long prompt adds terms
/// that match everything and time.
const MAX_QUERY_TERMS: usize = 24;

/// The words of `query` worth searching for, as the full-text index has them.
pub(crate) fn telling_words(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for word in query.split(|c: char| !c.is_alphanumeric()) {
        let term = word.to_lowercase();
        if term.chars().count() < 2
            || is_context_stopword(&term)
            || is_fts_analyzer_stopword(&term)
            || matches!(
                term.as_str(),
                "an" | "as"
                    | "at"
                    | "be"
                    | "by"
                    | "he"
                    | "in"
                    | "is"
                    | "it"
                    | "of"
                    | "on"
                    | "or"
                    | "to"
                    | "do"
                    | "me"
                    | "my"
                    | "we"
                    | "if"
                    | "so"
                    | "am"
            )
            || terms.contains(&term)
        {
            continue;
        }
        terms.push(term);
        if terms.len() == MAX_QUERY_TERMS {
            break;
        }
    }
    terms
}

/// An OR of the query's telling words, or `None` when it has none.
fn any_word_query(query: &str) -> Option<String> {
    let words = telling_words(query);
    (!words.is_empty()).then(|| words.join(" OR "))
}

impl CqlStorage {
    pub(super) async fn put_folder_row(
        &self,
        ctx: &TenantContext,
        row: &DocumentChunk,
        locatable: bool,
    ) -> anyhow::Result<()> {
        if locatable {
            self.item_locator_put(ctx, row.chunk_id, row.session_id, ItemKind::DocumentChunk)
                .await?;
        }
        let (column, value) = match &row.chunk_embedding {
            Some(vector) => (
                ", chunk_embedding",
                format!(", {}", render_vector_literal(vector)),
            ),
            None => ("", String::new()),
        };
        let q = format!(
            "INSERT INTO {ks}.document_chunks ({COLUMNS}{column}) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?{value})",
            ks = self.keyspace
        );
        // The driver binds at most 16 values in one tuple, which is every
        // column here.
        self.session
            .query_unpaged(
                q,
                (
                    ctx.tenant_id,
                    row.session_id,
                    row.document_id,
                    row.chunk_id,
                    row.ordinal,
                    row.source_doc_id.as_str(),
                    row.title.as_str(),
                    row.section_path.as_str(),
                    row.semantic_kind.as_str(),
                    row.content.as_str(),
                    row.bm25_text.as_str(),
                    row.token_count,
                    row.content_hash.as_str(),
                    row.metadata.to_string(),
                    CqlTimestamp(row.created_at.as_millisecond()),
                    cql_ts_value(row.updated_at),
                ),
            )
            .await
            .context("writing a folder row")?;
        Ok(())
    }

    pub(super) async fn delete_folder_row(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        row_id: Uuid,
        locatable: bool,
    ) -> anyhow::Result<()> {
        let q = format!(
            "DELETE FROM {ks}.document_chunks \
             WHERE tenant_id = ? AND session_id = ? AND chunk_id = ?",
            ks = self.keyspace
        );
        self.session
            .query_unpaged(q, (ctx.tenant_id, session_id, row_id))
            .await
            .context("deleting a folder row")?;
        if locatable {
            // After the row, so a row that exists always has its locator.
            self.item_locator_delete(ctx, row_id, session_id, ItemKind::DocumentChunk)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn page_folder_rows(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        cursor: Option<PageCursor>,
    ) -> anyhow::Result<Page<DocumentChunk>> {
        let q = format!(
            "SELECT {COLUMNS} FROM {ks}.document_chunks WHERE tenant_id = ? AND session_id = ?",
            ks = self.keyspace
        );
        let (page, next) = self
            .query_one_page(q, (ctx.tenant_id, session_id), cursor)
            .await
            .context("reading folder rows")?;
        Ok(Page {
            rows: folder_rows(ctx, page)?,
            next,
        })
    }

    pub(super) async fn search_folder_text(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        query: &str,
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        let Some(any_word) = any_word_query(query).filter(|_| k > 0) else {
            return Ok(Vec::new());
        };
        self.search_folder(
            ctx,
            session_id,
            format!(
                "SELECT {COLUMNS} FROM {ks}.document_chunks \
                 WHERE tenant_id = ? AND session_id = ? AND bm25_text = fts_match({words}) \
                 LIMIT {k}",
                ks = self.keyspace,
                words = cql_string_literal(&any_word),
            ),
        )
        .await
    }

    pub(super) async fn search_folder_vectors(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        embedding: &[f32],
        k: usize,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        if k == 0 {
            return Ok(Vec::new());
        }
        self.search_folder(
            ctx,
            session_id,
            format!(
                "SELECT {COLUMNS} FROM {ks}.document_chunks \
                 WHERE tenant_id = ? AND session_id = ? \
                 ORDER BY chunk_embedding ANN OF {vector} LIMIT {k}",
                ks = self.keyspace,
                vector = render_vector_literal(embedding),
            ),
        )
        .await
    }

    async fn search_folder(
        &self,
        ctx: &TenantContext,
        session_id: Uuid,
        cql: String,
    ) -> anyhow::Result<Vec<DocumentChunk>> {
        let mut query = Query::new(cql);
        query.set_consistency(Consistency::LocalOne);
        let result = self
            .session
            .query_unpaged(query, (ctx.tenant_id, session_id))
            .await
            .context("searching a folder")?;
        folder_rows(ctx, result)
    }
}

fn folder_rows(
    ctx: &TenantContext,
    result: scylla::LegacyQueryResult,
) -> anyhow::Result<Vec<DocumentChunk>> {
    let col_map = build_col_map(result.col_specs());
    result
        .rows_or_empty()
        .iter()
        .map(|row| document_chunk_from_row(ctx, row, &col_map))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_becomes_an_or_of_its_telling_words() {
        assert_eq!(
            any_word_query("How is the retry_limit set, and what's the Retry default?").as_deref(),
            Some("retry OR limit OR set OR default")
        );
        assert_eq!(any_word_query("what is it?"), None);
        assert_eq!(any_word_query(""), None);
    }

    #[test]
    fn a_long_prompt_is_cut_to_a_bounded_query() {
        let prompt: String = (0..500).map(|n| format!("word{n} ")).collect();
        let query = any_word_query(&prompt).unwrap();
        assert_eq!(query.split(" OR ").count(), MAX_QUERY_TERMS);
    }
}

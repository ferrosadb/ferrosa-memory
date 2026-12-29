//! Reordering by the rerank server. Scores never become claims or confidence.
pub(super) mod combined;
use crate::models::{ModelError, RerankerClient};

/// Positions of `ids`, best first. Every id is ranked in one request.
async fn rank(
    client: &RerankerClient,
    query: &str,
    docs: &[String],
    ids: &[usize],
) -> Result<Vec<usize>, ModelError> {
    let group: Vec<_> = ids.iter().map(|&i| docs[i].clone()).collect();
    let scores = client.scores(query, &group).await?;
    let mut order: Vec<_> = ids.iter().copied().zip(scores).collect();
    order.sort_by(|a, b| b.1.total_cmp(&a.1));
    Ok(order.into_iter().map(|(i, _)| i).collect())
}

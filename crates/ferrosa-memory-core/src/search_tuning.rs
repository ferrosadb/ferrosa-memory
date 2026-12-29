//! Shared, persistent search settings for every client of one memory server.
//! Correctness: validate the entire patch and persist before publishing it; bad
//! values and failed writes leave the running configuration unchanged.
//! Last revised: 2026-10-20
//! Last changed: Added CLI-accessible skill and fusion tuning.

use crate::{config::SearchConfig, dispatch::SessionState, settings::SearchOptions};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

/// Apply a strict partial update. Null fusion weights restore the profile default.
pub fn patched(current: &SearchConfig, patch: &Value) -> Result<SearchConfig> {
    let changes = patch.as_object().context("search must be an object")?;
    let mut value = serde_json::to_value(current)?;
    for (key, item) in changes {
        ensure!(
            !SearchOptions::is_key(key),
            "{key} is read at startup: set it in the [search] section of the config file"
        );
        ensure!(value.get(key).is_some(), "unknown search setting: {key}");
        if key == "fusion" {
            let weights = item.as_object().context("fusion must be an object")?;
            for (name, weight) in weights {
                ensure!(
                    value["fusion"].get(name).is_some(),
                    "unknown fusion weight: {name}"
                );
                if !weight.is_null() {
                    let number = weight
                        .as_f64()
                        .context("fusion weights must be numbers or null")?;
                    ensure!(
                        number.is_finite() && (0.0..=10.0).contains(&number),
                        "fusion weights must be between 0 and 10"
                    );
                }
                value["fusion"][name] = weight.clone();
            }
        } else {
            value[key] = item.clone();
        }
    }
    let next: SearchConfig = serde_json::from_value(value)?;
    ensure!(
        next.skill_min_relevance.is_finite() && (0.0..=1.0).contains(&next.skill_min_relevance),
        "skill_min_relevance must be between 0 and 1"
    );
    ensure!(
        next.skill_limit <= 20,
        "skill_limit must be between 0 and 20"
    );
    ensure!(
        (1..=50).contains(&next.rerank_min_candidates)
            && (next.rerank_min_candidates..=50).contains(&next.rerank_max_candidates),
        "rerank candidate range must be within 1..50"
    );
    ensure!(
        (1..=50).contains(&next.rerank_batch_size)
            && (1..=50).contains(&next.rerank_min_score_coverage),
        "rerank batch size and score coverage must be within 1..50"
    );
    Ok(next)
}

/// Serialize search edits, write the existing managed config block, then publish.
/// With persistence requested, an unconfigured server refuses rather than losing
/// settings on restart. The current search mutex also serializes concurrent edits.
pub async fn update(session: &SessionState, patch: &Value, persist: bool) -> Result<SearchConfig> {
    let _edit = session.config_edits.lock().await;
    let judge = session.judge_config.lock().await.clone();
    let forget = session.forget.lock().await.clone();
    let retrieval = crate::config::RetrievalConfig {
        default_limit: session
            .retrieval_default_limit
            .load(std::sync::atomic::Ordering::Relaxed),
    };
    let mut guard = session.search.lock().await;
    let next = patched(&guard, patch)?;
    if persist {
        let Some(path) = session.config_path.clone() else {
            bail!("server has no config path; persistent tuning requires a server config file");
        };
        let saved = next.clone();
        tokio::task::spawn_blocking(move || {
            crate::config::write_managed_config_block(&path, &judge, &saved, &retrieval, &forget)
        })
        .await??;
    }
    *guard = next.clone();
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_the_whole_patch_and_preserves_unspecified_settings() {
        let current = SearchConfig::default();
        let next = patched(&current, &json!({"skill_min_relevance":0.8,"skill_limit":3,"fusion":{"document_bm25_weight":4.0}})).unwrap();
        assert_eq!(next.skill_limit, 3);
        assert_eq!(next.skill_min_relevance, 0.8);
        assert_eq!(next.fusion.document_bm25_weight, Some(4.0));
        assert_eq!(next.rerank_batch_size, current.rerank_batch_size);
        for invalid in [
            json!({"skill_limit":21}),
            json!({"skill_min_relevance":1.1}),
            json!({"skill_min_relevance":-0.1}),
            json!({"skill_limit":1.2}),
            json!({"typo":3}),
            json!({"keep_snapshot":true}),
            json!({"wordnet_dir":"/tmp/wordnet"}),
            json!({"fusion":{"typo":1}}),
            json!({"fusion":{"workspace_weight":11}}),
        ] {
            assert!(patched(&current, &invalid).is_err(), "{invalid}");
        }
        assert_eq!(current.skill_limit, 1);
    }
}

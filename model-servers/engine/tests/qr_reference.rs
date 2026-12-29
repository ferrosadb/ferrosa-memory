//! QRRanker's scores against a recorded run on Apple Silicon. `QRRANKER_DIR`
//! names the model's directory. The requests are synthetic.
//!
//! The same GPU gives the same scores to the last bit. Another one may round
//! differently, so the test allows a small difference.
use anyhow::{Context, Result, ensure};
use model_engine::{
    Error,
    qr::{QrRanker, Style},
};
use serde_json::Value;
use std::path::PathBuf;

const TOLERANCE: f32 = 0.05;

#[test]
fn scores_follow_the_reference() -> Result<()> {
    let dir = PathBuf::from(std::env::var_os("QRRANKER_DIR").context("set QRRANKER_DIR")?);
    let ranker = QrRanker::load(&dir)?;
    let (mut worst, mut same, mut count) = (0_f32, 0, 0);
    for line in include_str!("qr_reference.jsonl").lines() {
        let case: Value = serde_json::from_str(line)?;
        let query = case["query"].as_str().context("query")?;
        let documents = strings(&case["documents"])?;
        let style = match case["style"].as_str() {
            Some("titled") => Style::Titled,
            Some("untitled") => Style::Untitled,
            other => anyhow::bail!("unknown style {other:?}"),
        };
        let expected = case["scores"].as_array().context("scores")?;
        let expected: Vec<f32> = expected
            .iter()
            .map(|x| Ok(x.as_f64().context("a score")? as f32))
            .collect::<Result<_>>()?;
        let ranking = ranker.rank(query, &documents, style)?;
        assert_eq!(ranking.input_tokens as u64, case["tokens"], "{query}");
        assert_eq!(ranking.scores.len(), expected.len(), "{query}");
        for (actual, target) in ranking.scores.iter().zip(&expected) {
            worst = worst.max((actual - target).abs());
            same += usize::from(actual == target);
            count += 1;
        }
        assert_order(&ranking.scores, &expected, query);
    }
    ensure!(count > 0, "the fixture is empty");
    eprintln!(
        "{}: {same} of {count} scores identical, largest difference {worst}",
        QrRanker::BACKEND
    );
    assert!(worst < TOLERANCE);
    limits(&ranker)
}

fn strings(value: &Value) -> Result<Vec<&str>> {
    let items = value.as_array().context("a list")?;
    items
        .iter()
        .map(|item| item.as_str().context("a string"))
        .collect()
}

/// Documents that the recording clearly separates keep their order.
fn assert_order(actual: &[f32], expected: &[f32], query: &str) {
    for (i, a) in expected.iter().enumerate() {
        for (j, b) in expected.iter().enumerate() {
            if a - b > 2. * TOLERANCE {
                assert!(actual[i] > actual[j], "{query}: {i} and {j}");
            }
        }
    }
}

/// Impossible requests are refused, and nothing is cut to make them fit.
fn limits(ranker: &QrRanker) -> Result<()> {
    let style = Style::default();
    for (query, documents) in [("", &["text"][..]), ("query", &[])] {
        let result = ranker.rank(query, documents, style);
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    let huge = "x".repeat(QrRanker::MAX_BYTES);
    let result = ranker.rank("query", &[&huge], style);
    assert!(matches!(result, Err(Error::Invalid(_))));
    let long = "rain ".repeat(QrRanker::MAX_TOKENS);
    match ranker.rank("query", &[&long], style) {
        Err(Error::TooLong { tokens, limit, .. }) => assert!(tokens > limit),
        other => anyhow::bail!("a long document gave {other:?}"),
    }
    Ok(())
}

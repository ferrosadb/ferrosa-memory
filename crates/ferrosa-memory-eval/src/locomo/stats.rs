//! Paired bootstrap confidence intervals between two runs.
//!
//! Pairs are matched by question id, so the interval is on the per-question
//! difference (`candidate - baseline`), not on two independent means. The
//! resampler is a seeded SplitMix64: the same rows and seed give the same
//! interval on every machine, which comparing runs needs.
//!
//! Resampling is per question. Questions about one conversation are not
//! independent, so the interval is somewhat narrower than a per-conversation
//! one would be; with four to six conversations per split, a per-conversation
//! bootstrap has too few units to be informative. The per-conversation table
//! in the summary is the check on that.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::scoring::{QuestionRow, category_key};

pub const DEFAULT_RESAMPLES: usize = 10_000;
pub const DEFAULT_SEED: u64 = 0x10C0_0D8E_A3E5;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform index below `n` (Lemire's multiply-shift; bias is far below
    /// what a 10k-resample interval can show).
    fn below(&mut self, n: usize) -> usize {
        ((u128::from(self.next()) * n as u128) >> 64) as usize
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedInterval {
    pub pairs: usize,
    pub baseline_mean: f64,
    pub candidate_mean: f64,
    pub mean_difference: f64,
    pub ci_low: f64,
    pub ci_high: f64,
    pub confidence: f64,
    pub resamples: usize,
    pub seed: u64,
    /// Fraction of resamples where the difference was <= 0.
    pub p_not_better: f64,
}

/// Paired bootstrap over `(baseline, candidate)` pairs.
pub fn paired_bootstrap(
    pairs: &[(f64, f64)],
    resamples: usize,
    seed: u64,
    confidence: f64,
) -> Result<PairedInterval> {
    ensure!(
        !pairs.is_empty(),
        "paired bootstrap needs at least one pair"
    );
    ensure!(
        resamples >= 100,
        "paired bootstrap needs at least 100 resamples"
    );
    ensure!(
        confidence > 0.0 && confidence < 1.0,
        "confidence must be in (0, 1)"
    );
    let n = pairs.len();
    let differences: Vec<f64> = pairs.iter().map(|(base, cand)| cand - base).collect();
    let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
    let mut rng = SplitMix64(seed);
    let mut means = Vec::with_capacity(resamples);
    let mut not_better = 0usize;
    for _ in 0..resamples {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += differences[rng.below(n)];
        }
        let resampled = sum / n as f64;
        if resampled <= 0.0 {
            not_better += 1;
        }
        means.push(resampled);
    }
    means.sort_by(f64::total_cmp);
    let tail = (1.0 - confidence) / 2.0;
    let index = |q: f64| ((q * resamples as f64).floor() as usize).min(resamples - 1);
    Ok(PairedInterval {
        pairs: n,
        baseline_mean: mean(&pairs.iter().map(|p| p.0).collect::<Vec<_>>()),
        candidate_mean: mean(&pairs.iter().map(|p| p.1).collect::<Vec<_>>()),
        mean_difference: mean(&differences),
        ci_low: means[index(tail)],
        ci_high: means[index(1.0 - tail)],
        confidence,
        resamples,
        seed,
        p_not_better: not_better as f64 / resamples as f64,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comparison {
    pub overall: PairedInterval,
    pub by_category: BTreeMap<String, PairedInterval>,
    /// Question ids scored in one run and not the other. A comparison over
    /// mismatched sets is refused unless this is empty.
    pub unmatched: Vec<String>,
}

/// Compare two runs' rows question by question.
pub fn compare(
    baseline: &[QuestionRow],
    candidate: &[QuestionRow],
    resamples: usize,
    seed: u64,
) -> Result<Comparison> {
    let base: HashMap<&str, &QuestionRow> = baseline.iter().map(|r| (r.id.as_str(), r)).collect();
    let cand: HashMap<&str, &QuestionRow> = candidate.iter().map(|r| (r.id.as_str(), r)).collect();
    ensure!(
        base.len() == baseline.len(),
        "baseline has duplicate question ids"
    );
    ensure!(
        cand.len() == candidate.len(),
        "candidate has duplicate question ids"
    );
    let mut unmatched: Vec<String> = base
        .keys()
        .filter(|id| !cand.contains_key(*id))
        .chain(cand.keys().filter(|id| !base.contains_key(*id)))
        .map(|id| id.to_string())
        .collect();
    unmatched.sort();
    ensure!(
        unmatched.is_empty(),
        "runs scored different questions ({} unmatched, first {:?}); compare like with like",
        unmatched.len(),
        unmatched.first()
    );
    let mut all = Vec::new();
    let mut per_category: BTreeMap<String, Vec<(f64, f64)>> = BTreeMap::new();
    for row in baseline {
        let other = cand[row.id.as_str()];
        ensure!(
            row.category == other.category,
            "{}: category differs between runs",
            row.id
        );
        let (Some(b), Some(c)) = (row.recall, other.recall) else {
            ensure!(
                row.recall.is_none() && other.recall.is_none(),
                "{}: scored in one run only",
                row.id
            );
            continue;
        };
        all.push((b, c));
        per_category
            .entry(category_key(row.category))
            .or_default()
            .push((b, c));
    }
    Ok(Comparison {
        overall: paired_bootstrap(&all, resamples, seed, 0.95)?,
        by_category: per_category
            .into_iter()
            .map(|(key, pairs)| Ok((key, paired_bootstrap(&pairs, resamples, seed, 0.95)?)))
            .collect::<Result<_>>()?,
        unmatched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_runs_give_a_zero_width_interval_at_zero() {
        let pairs = vec![(0.5, 0.5); 50];
        let interval = paired_bootstrap(&pairs, 1000, 7, 0.95).unwrap();
        assert_eq!((interval.ci_low, interval.ci_high), (0.0, 0.0));
        assert_eq!(interval.p_not_better, 1.0);
    }

    #[test]
    fn a_uniform_gain_is_bracketed_and_significant() {
        let pairs: Vec<(f64, f64)> = (0..200)
            .map(|i| {
                let base = (i % 10) as f64 / 10.0;
                (base, (base + 0.1).min(1.0))
            })
            .collect();
        let interval = paired_bootstrap(&pairs, 2000, 1, 0.95).unwrap();
        assert!(interval.ci_low > 0.0, "{interval:?}");
        assert!(interval.ci_low <= interval.mean_difference);
        assert!(interval.mean_difference <= interval.ci_high);
        assert_eq!(interval.p_not_better, 0.0);
    }

    #[test]
    fn same_seed_same_interval() {
        let pairs: Vec<(f64, f64)> = (0..40).map(|i| (0.0, f64::from(i % 3) / 2.0)).collect();
        let a = paired_bootstrap(&pairs, 500, 42, 0.9).unwrap();
        let b = paired_bootstrap(&pairs, 500, 42, 0.9).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn empty_or_degenerate_input_is_refused() {
        assert!(paired_bootstrap(&[], 1000, 1, 0.95).is_err());
        assert!(paired_bootstrap(&[(0.0, 1.0)], 10, 1, 0.95).is_err());
        assert!(paired_bootstrap(&[(0.0, 1.0)], 1000, 1, 1.0).is_err());
    }

    fn row(id: &str, category: u8, recall: Option<f64>) -> QuestionRow {
        QuestionRow {
            id: id.into(),
            history_id: "c".into(),
            category,
            evidence: vec![],
            retrieved: vec![],
            hits: 0,
            chunk_hits: 0,
            unattributed_hits: 0,
            recall,
            latency_seconds: 0.0,
            reader_notes: Default::default(),
            activity: Default::default(),
        }
    }

    #[test]
    fn runs_over_different_questions_are_not_compared() {
        let error =
            compare(&[row("a", 1, Some(1.0))], &[row("b", 1, Some(1.0))], 100, 1).unwrap_err();
        assert!(error.to_string().contains("unmatched"), "{error}");
    }

    #[test]
    fn comparison_reports_each_category() {
        let base = [
            row("a", 1, Some(0.0)),
            row("b", 2, Some(1.0)),
            row("c", 2, None),
        ];
        let cand = [
            row("a", 1, Some(1.0)),
            row("b", 2, Some(1.0)),
            row("c", 2, None),
        ];
        let comparison = compare(&base, &cand, 200, 3).unwrap();
        assert_eq!(comparison.overall.pairs, 2);
        assert_eq!(comparison.by_category["1 multi-hop"].mean_difference, 1.0);
        assert_eq!(comparison.by_category["2 temporal"].mean_difference, 0.0);
    }
}

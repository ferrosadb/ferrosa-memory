//! Per-category recall floors for a gate.
//!
//! A floor is a minimum mean recall@k. The gate fails on any floor missed and
//! on any floored category the run did not score at all: a category that
//! silently vanished from a run is a regression, not a pass.

use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use super::scoring::Summary;

pub const FLOORS_SCHEMA: &str = "ferrosa-locomo-floors/v1";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitFloors {
    pub k: usize,
    pub overall: f64,
    /// Keyed like [`Summary::by_category`], e.g. `"2 temporal"`.
    pub by_category: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Floors {
    pub schema: String,
    /// The run the floors were derived from, and how.
    pub provenance: String,
    /// Keyed by `"<split>/<arm>"`, e.g. `"dev/dream"`.
    pub floors: BTreeMap<String, SplitFloors>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Breach {
    pub scope: String,
    pub floor: f64,
    pub actual: Option<f64>,
}

impl Floors {
    pub fn parse(text: &str) -> Result<Self> {
        let floors: Self = serde_json::from_str(text).context("floors file is not valid JSON")?;
        ensure!(
            floors.schema == FLOORS_SCHEMA,
            "unknown floors schema {}",
            floors.schema
        );
        for (key, split) in &floors.floors {
            for (scope, value) in std::iter::once(("overall", &split.overall))
                .chain(split.by_category.iter().map(|(k, v)| (k.as_str(), v)))
            {
                ensure!(
                    (0.0..=1.0).contains(value),
                    "{key} {scope}: floor {value} is not a recall"
                );
            }
        }
        Ok(floors)
    }

    /// Every floor the run misses. Empty means the gate passes.
    pub fn check(&self, key: &str, k: usize, summary: &Summary) -> Result<Vec<Breach>> {
        let split = self
            .floors
            .get(key)
            .with_context(|| format!("no floors for {key}; refusing to pass an ungated run"))?;
        ensure!(
            split.k == k,
            "floors for {key} are for k={}, the run used k={k}",
            split.k
        );
        let mut breaches = Vec::new();
        let mut check = |scope: String, floor: f64, actual: Option<f64>| {
            if actual.is_none_or(|actual| actual < floor) {
                breaches.push(Breach {
                    scope,
                    floor,
                    actual,
                });
            }
        };
        check("overall".into(), split.overall, summary.overall.mean_recall);
        for (category, floor) in &split.by_category {
            let actual = summary
                .by_category
                .get(category)
                .and_then(|aggregate| aggregate.mean_recall);
            check(category.clone(), *floor, actual);
        }
        Ok(breaches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::locomo::scoring::Aggregate;

    fn summary(overall: f64, temporal: Option<f64>) -> Summary {
        let mut summary = Summary::default();
        summary.overall.mean_recall = Some(overall);
        if let Some(value) = temporal {
            summary.by_category.insert(
                "2 temporal".into(),
                Aggregate {
                    mean_recall: Some(value),
                    ..Default::default()
                },
            );
        }
        summary
    }

    fn floors() -> Floors {
        Floors::parse(
            r#"{"schema":"ferrosa-locomo-floors/v1","provenance":"t",
                "floors":{"dev/dream":{"k":20,"overall":0.4,"by_category":{"2 temporal":0.5}}}}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_run_at_or_above_every_floor_passes() {
        assert!(
            floors()
                .check("dev/dream", 20, &summary(0.4, Some(0.6)))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_category_below_its_floor_fails() {
        let breaches = floors()
            .check("dev/dream", 20, &summary(0.5, Some(0.49)))
            .unwrap();
        assert_eq!(breaches.len(), 1);
        assert_eq!(breaches[0].scope, "2 temporal");
    }

    #[test]
    fn a_missing_category_fails_rather_than_passing() {
        let breaches = floors()
            .check("dev/dream", 20, &summary(0.5, None))
            .unwrap();
        assert_eq!(breaches[0].actual, None);
    }

    #[test]
    fn an_ungated_split_or_a_different_k_is_an_error() {
        assert!(
            floors()
                .check("holdout/dream", 20, &summary(1.0, Some(1.0)))
                .is_err()
        );
        assert!(
            floors()
                .check("dev/dream", 10, &summary(1.0, Some(1.0)))
                .is_err()
        );
    }

    #[test]
    fn floors_outside_zero_to_one_are_refused() {
        let text = r#"{"schema":"ferrosa-locomo-floors/v1","provenance":"t",
            "floors":{"dev/dream":{"k":20,"overall":1.5,"by_category":{}}}}"#;
        assert!(Floors::parse(text).is_err());
    }
}

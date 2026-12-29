//! Settings that are read once, at startup, and shared by the whole process.
//!
//! The operator sets them in the config file. [`Settings::from_config`] checks
//! them against each other, so a setting that cannot work stops the server
//! instead of doing nothing.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// One way search picks or explains conversation turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnFeature {
    /// Keep the turns of one event together, with the dates they give.
    Events,
    /// Add turns that share a rare term with a selected turn.
    Bridge,
    /// Let Dream's vectors for groups of six consecutive turns vote.
    Windows,
    /// Count a match on the speaker as one vote instead of ranking it first.
    WeightedSpeaker,
    /// Add the turn that a reply refers to.
    References,
    /// For list questions, add statements from more conversations.
    Aggregate,
    /// Show the caption of an image that the question asks about.
    Visual,
    /// Label a plan with its proposed date.
    Scheduled,
    /// For questions about habits, add a second mention.
    Recurrence,
}

impl TurnFeature {
    const ALL: [Self; 9] = [
        Self::Events,
        Self::Bridge,
        Self::Windows,
        Self::WeightedSpeaker,
        Self::References,
        Self::Aggregate,
        Self::Visual,
        Self::Scheduled,
        Self::Recurrence,
    ];

    /// These extend the page that [`TurnFeature::Events`] builds.
    fn needs_events(self) -> bool {
        matches!(
            self,
            Self::Bridge | Self::References | Self::Aggregate | Self::Recurrence
        )
    }
}

/// The `[search]` settings that are read at startup. `fmem tune` changes the
/// others while the server runs.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct SearchOptions {
    /// Directory holding the WordNet 3.0 `index.*` and `data.*` files. Search
    /// then also looks for synonyms and antonyms of the question's words.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wordnet_dir: Option<PathBuf>,
    /// Read the name, text, vector and document indexes at the same time.
    pub parallel_reads: bool,
    /// Keep the last searched session's turns in memory for up to a minute.
    /// Each search checks the session's revision and reads a changed one again.
    pub keep_snapshot: bool,
    /// Ask the text index for matches in the searched session only.
    pub scoped_text: bool,
    /// How search picks and explains conversation turns.
    pub turn_features: Vec<TurnFeature>,
    /// Add the date a turn's own words resolve to ("next Friday") to each
    /// source of a grounded search.
    pub source_dates: bool,
    /// When a question names a speaker, let up to three of their direct replies
    /// to reranked turns take the last places of the page.
    pub rerank_replies: bool,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            wordnet_dir: None,
            parallel_reads: false,
            keep_snapshot: false,
            scoped_text: false,
            turn_features: TurnFeature::ALL.to_vec(),
            source_dates: true,
            rerank_replies: true,
        }
    }
}

impl SearchOptions {
    /// Whether `feature` is listed in `turn_features`.
    pub(crate) fn has(&self, feature: TurnFeature) -> bool {
        self.turn_features.contains(&feature)
    }

    /// Whether `key` names one of these settings.
    pub(crate) fn is_key(key: &str) -> bool {
        matches!(
            key,
            "wordnet_dir"
                | "parallel_reads"
                | "keep_snapshot"
                | "scoped_text"
                | "turn_features"
                | "source_dates"
                | "rerank_replies"
        )
    }

    fn validate(&self) -> Result<()> {
        let name = |feature: &TurnFeature| serde_json::to_string(feature);
        for (i, feature) in self.turn_features.iter().enumerate() {
            ensure!(
                !self.turn_features[..i].contains(feature),
                "[search] turn_features lists {} twice",
                name(feature)?
            );
            ensure!(
                !feature.needs_events() || self.has(TurnFeature::Events),
                "[search] turn_features: {} needs \"events\"",
                name(feature)?
            );
        }
        self.wordnet_dir.as_deref().map_or(Ok(()), check_wordnet)
    }
}

fn check_wordnet(dir: &Path) -> Result<()> {
    for part in ["noun", "verb", "adj", "adv"] {
        for kind in ["index", "data"] {
            let path = dir.join(format!("{kind}.{part}"));
            let file = std::fs::File::open(&path)
                .with_context(|| format!("[search] wordnet_dir: cannot read {}", path.display()))?;
            ensure!(
                file.metadata()?.is_file(),
                "[search] wordnet_dir: {} is not a file",
                path.display()
            );
        }
    }
    Ok(())
}

/// The startup settings of this process.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// The startup part of `[search]`.
    pub search: SearchOptions,
}

impl Settings {
    /// Read the startup settings of `config`.
    ///
    /// # Errors
    ///
    /// WordNet files that cannot be read, or turn features that do not fit
    /// together.
    pub fn from_config(config: &crate::config::Config) -> Result<Self> {
        config.search.options.validate()?;
        // Such keys were always accepted, so a file with one still starts.
        for key in config.search.unknown.keys() {
            tracing::warn!(key, "[search] has no such setting; it is ignored");
        }
        Ok(Self {
            search: config.search.options.clone(),
        })
    }
}

static INSTALLED: OnceLock<Arc<Settings>> = OnceLock::new();

/// Make `settings` those of this process. Called once, at startup.
///
/// # Errors
///
/// Settings were already installed.
pub fn install(settings: Settings) -> Result<()> {
    ensure!(
        INSTALLED.set(Arc::new(settings)).is_ok(),
        "startup settings are already installed"
    );
    Ok(())
}

#[cfg(test)]
tokio::task_local! {
    static SCOPED: Arc<Settings>;
}

/// Run `work` with `settings` in place of the installed ones.
#[cfg(test)]
pub(crate) async fn scoped<F: Future>(settings: Settings, work: F) -> F::Output {
    SCOPED.scope(Arc::new(settings), work).await
}

/// Run `work` with these `[search]` options in place of the installed ones.
#[cfg(test)]
pub(crate) fn with_search<T>(search: SearchOptions, work: impl FnOnce() -> T) -> T {
    let settings = Settings { search };
    SCOPED.sync_scope(Arc::new(settings), work)
}

/// The settings of this process: the defaults until [`install`].
pub fn current() -> Arc<Settings> {
    #[cfg(test)]
    if let Ok(settings) = SCOPED.try_with(Arc::clone) {
        return settings;
    }
    INSTALLED.get().cloned().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn load(text: &str) -> Result<Settings> {
        let config: Config = toml::from_str(&format!(
            "[ferrosa]\ncontact_points = [\"127.0.0.1:1\"]\n{text}"
        ))?;
        Settings::from_config(&config)
    }

    #[test]
    fn an_empty_config_gives_the_defaults() {
        assert_eq!(load("").unwrap(), Settings::default());
        assert_eq!(
            load("[search]\nskill_limit = 2").unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn every_search_option_is_read() {
        let settings = load(
            r#"[search]
               parallel_reads = true
               keep_snapshot = true
               scoped_text = true
               turn_features = ["events", "weighted_speaker"]
               source_dates = false
               rerank_replies = false"#,
        )
        .unwrap();
        let expected = SearchOptions {
            wordnet_dir: None,
            parallel_reads: true,
            keep_snapshot: true,
            scoped_text: true,
            turn_features: vec![TurnFeature::Events, TurnFeature::WeightedSpeaker],
            source_dates: false,
            rerank_replies: false,
        };
        assert_eq!(settings.search, expected);
        assert!(!expected.has(TurnFeature::Bridge));
    }

    #[test]
    fn turn_features_that_do_not_fit_are_refused() {
        for (list, reason) in [
            (r#"["evnets"]"#, "unknown variant"),
            (r#"["events", "events"]"#, "twice"),
            (r#"["bridge"]"#, "needs"),
            (r#"["windows", "recurrence"]"#, "needs"),
        ] {
            let error = load(&format!("[search]\nturn_features = {list}")).unwrap_err();
            assert!(format!("{error:#}").contains(reason), "{list}: {error:#}");
        }
        assert!(load("[search]\nturn_features = []").is_ok());
        assert!(load("[search]\nturn_features = [\"visual\", \"windows\"]").is_ok());
    }

    #[test]
    fn wordnet_files_are_checked_before_the_first_search() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("[search]\nwordnet_dir = {:?}", dir.path());
        let error = load(&text).unwrap_err();
        assert!(format!("{error:#}").contains("index.noun"), "{error:#}");
        for part in ["noun", "verb", "adj", "adv"] {
            for kind in ["index", "data"] {
                std::fs::write(dir.path().join(format!("{kind}.{part}")), "").unwrap();
            }
        }
        assert_eq!(
            load(&text).unwrap().search.wordnet_dir.as_deref(),
            Some(dir.path())
        );
    }

    #[test]
    fn a_misspelled_search_key_is_kept_for_the_log() {
        let config: Config = toml::from_str(
            "[ferrosa]\ncontact_points = [\"h:1\"]\n[search]\nparalel_reads = true\nskill_limit = 2",
        )
        .unwrap();
        assert_eq!(
            config.search.unknown.keys().collect::<Vec<_>>(),
            ["paralel_reads"]
        );
    }

    /// Every config block of the guide loads. Only its WordNet path is made up.
    #[test]
    fn the_documented_configurations_start() {
        let guide = include_str!("../../../docs/dream.md");
        let blocks: Vec<_> = guide
            .split("```toml\n")
            .skip(1)
            .map(|rest| rest.split("```").next().unwrap())
            .collect();
        for block in &blocks {
            toml::from_str::<Config>(&format!("[ferrosa]\ncontact_points = [\"h:1\"]\n{block}"))
                .unwrap_or_else(|e| panic!("{e}\n{block}"));
        }
        let words = tempfile::tempdir().unwrap();
        for part in ["noun", "verb", "adj", "adv"] {
            for kind in ["index", "data"] {
                std::fs::write(words.path().join(format!("{kind}.{part}")), "").unwrap();
            }
        }
        let block = blocks.iter().find(|b| b.contains("wordnet_dir")).unwrap();
        let dir = words.path().to_str().unwrap();
        let settings = load(&block.replace("/usr/share/wordnet", dir)).unwrap();
        assert_eq!(
            settings.search,
            SearchOptions {
                wordnet_dir: Some(dir.into()),
                parallel_reads: true,
                keep_snapshot: true,
                scoped_text: true,
                ..SearchOptions::default()
            }
        );
    }

    #[test]
    fn every_option_is_known_by_name() {
        let options = SearchOptions {
            wordnet_dir: Some("w".into()),
            ..SearchOptions::default()
        };
        let value = serde_json::to_value(options).unwrap();
        for key in value.as_object().unwrap().keys() {
            assert!(SearchOptions::is_key(key), "{key}");
        }
    }
}

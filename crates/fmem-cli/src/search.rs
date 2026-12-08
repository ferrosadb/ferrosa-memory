//! The `fmem search` leg selection: which retrieval sources a query is allowed to use.
//!
//! ## Why a leg flag zeroes the other legs
//!
//! The server fuses many sources and reports, per query, how many candidates each
//! contributed. To learn what one source does you have to be able to run it
//! *alone* — otherwise the number you are reading is a blend and the conclusion you
//! draw is about the blend, not the leg.
//!
//! So selecting `--bm25` does not mean "also use bm25"; it means "only bm25". Every
//! other weight is set to zero. Selection is exclusion.
//!
//! ## Why nothing selected sends nothing
//!
//! When the operator names no leg the CLI sends no weights at all, so the server's
//! own configured defaults apply. The alternative — sending a full weight set that
//! happens to match today's defaults — would freeze the CLI's guess over the
//! operator's `[search.fusion]` configuration and quietly stop honouring it.
//!
//! Correctness: Correct when a leg selection names exactly that leg's weights, sends
//! nothing when nothing is selected, and refuses locally anything the server would
//! reject on the wire.

use std::fmt;

/// The weight at which a selected leg is turned on.
///
/// Uniform, so two legs selected together are comparable. A per-leg default would
/// make a two-leg comparison a comparison of the defaults.
pub const SELECTED_WEIGHT: f64 = 1.0;

/// The range the server accepts, mirrored here so a bad value fails before the wire.
pub const MIN_WEIGHT: f64 = 0.0;
pub const MAX_WEIGHT: f64 = 10.0;

/// One retrieval source the operator can isolate.
#[derive(Debug, Clone, Copy)]
pub struct Leg {
    /// The flag the operator types, without dashes.
    pub flag: &'static str,
    /// The server's `fusion_weights` keys this leg turns on.
    pub weight_keys: &'static [&'static str],
    /// One line of help.
    pub summary: &'static str,
}

/// The legs, in the order they are shown in help.
pub const LEGS: &[Leg] = &[
    Leg {
        flag: "bm25",
        weight_keys: &["document_bm25_weight", "context_bm25_weight"],
        summary: "lexical BM25 only",
    },
    Leg {
        flag: "fts",
        weight_keys: &["entity_content_fts_weight"],
        summary: "the entity full-text index only",
    },
    Leg {
        flag: "vec",
        weight_keys: &["ann_weight", "context_ann_weight", "document_ann_weight"],
        summary: "the vector (ANN) legs only",
    },
    Leg {
        flag: "dl",
        weight_keys: &["datalog_frontier_weight"],
        // Not "the datalog frontier only": the frontier is not a source. It expands
        // the graph from the entity results another leg produced, so it cannot run
        // alone, and calling it a leg invites reading its empty output as a finding.
        summary: "expand the graph from another leg's entity results (needs a seed leg)",
    },
    Leg {
        flag: "phonetic",
        weight_keys: &["phonetic_weight", "document_phonetic_weight"],
        summary: "the phonetic legs only",
    },
    Leg {
        flag: "fold",
        weight_keys: &["fold_weight"],
        summary: "the fold (summary) leg only",
    },
];

/// Every weight key the server's fusion configuration accepts.
///
/// Mirrored from the server so a mistyped `--weight` is refused here, with the real
/// names, rather than as an opaque 400 after a round trip. A guard test fails if a leg
/// names a key absent from this list.
pub const WEIGHT_KEYS: &[&str] = &[
    "ann_weight",
    "context_ann_weight",
    "context_bm25_weight",
    "datalog_frontier_weight",
    "document_ann_weight",
    "document_bm25_weight",
    "document_phonetic_weight",
    "entity_content_fts_weight",
    "fold_weight",
    "pagerank_weight",
    "phonetic_weight",
    "reputation_weight",
    "warmth_weight",
    "workspace_weight",
];

/// Why a selection could not be built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionError {
    /// A leg flag that names no leg.
    UnknownLeg { flag: String },
    /// A weight key the server has no field for.
    UnknownWeightKey { key: String },
    /// A weight outside the accepted range.
    WeightOutOfRange { key: String, value: String },
    /// A `key=value` override that is not a number, or has no key or value.
    MalformedOverride { raw: String },
    /// A named profile together with leg flags or overrides.
    ProfileAndWeights { profile: String },
    /// The datalog frontier with nothing to seed it.
    FrontierWithoutSeed,
}

impl fmt::Display for SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownLeg { flag } => write!(
                f,
                "unknown search leg `--{flag}`; the legs are {}",
                LEGS.iter()
                    .map(|leg| format!("--{}", leg.flag))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::UnknownWeightKey { key } => write!(
                f,
                "unknown fusion weight `{key}`; the weights are: {}",
                WEIGHT_KEYS.join(", ")
            ),
            Self::WeightOutOfRange { key, value } => write!(
                f,
                "weight for `{key}` is {value}, outside the accepted range {MIN_WEIGHT}..={MAX_WEIGHT}"
            ),
            Self::MalformedOverride { raw } => write!(
                f,
                "`{raw}` is not a weight override; write it as name=value, for example \
                 document_bm25_weight=2.0"
            ),
            Self::ProfileAndWeights { profile } => write!(
                f,
                "profile `{profile}` was given together with explicit weights or legs, which \
                 are two ways to say the same thing; pass one or the other"
            ),
            Self::FrontierWithoutSeed => write!(
                f,
                "`--dl` cannot run alone. The datalog frontier is not a retrieval source: it \
                 expands the graph from the entity results another leg found, so with no \
                 seed it returns nothing and an empty result reads as \"the frontier found \
                 nothing\" rather than \"the frontier was never given anything\". Pass it \
                 with a leg that can seed it, such as `--fts`, `--vec` or `--bm25`."
            ),
        }
    }
}

impl std::error::Error for SelectionError {}

/// A fusion configuration to send with a search request.
///
/// `weights` empty means "send nothing", which is not the same as "send zeros": the
/// server's configured defaults then apply.
#[derive(Debug, Clone, PartialEq)]
pub struct FusionSelection {
    /// The `(key, weight)` pairs to send, ordered as the operator gave them.
    pub weights: Vec<(String, f64)>,
    /// A named server-side profile, when one was asked for.
    pub profile: Option<String>,
}

impl FusionSelection {
    /// The object to send as `fusion_weights`, or `None` when nothing was selected.
    pub fn weights_json(&self) -> Option<serde_json::Value> {
        if self.weights.is_empty() {
            return None;
        }
        let mut object = serde_json::Map::new();
        for (key, weight) in &self.weights {
            object.insert(key.clone(), serde_json::json!(weight));
        }
        Some(serde_json::Value::Object(object))
    }
}

/// Read one `name=value` override.
pub fn parse_weight_override(raw: &str) -> Result<(String, f64), SelectionError> {
    let malformed = || SelectionError::MalformedOverride {
        raw: raw.to_owned(),
    };
    let (key, value) = raw.split_once('=').ok_or_else(malformed)?;
    let key = key.trim();
    if key.is_empty() {
        return Err(malformed());
    }
    let weight: f64 = value.trim().parse().map_err(|_| malformed())?;
    if !weight.is_finite() {
        return Err(malformed());
    }
    Ok((key.to_owned(), weight))
}

/// Build the fusion selection from leg flags and explicit overrides.
///
/// `legs` are flag names without dashes. `overrides` are `(key, value)` pairs, already
/// parsed. `profile` is a named server-side profile.
///
/// Returns a selection that sends nothing when neither legs nor overrides are given.
pub fn build_fusion_selection(
    legs: &[&str],
    overrides: &[(String, f64)],
    profile: Option<&str>,
) -> Result<FusionSelection, SelectionError> {
    // A profile and explicit weights are two answers to one question. Refused rather
    // than merged: whichever we applied last would silently win, and the operator
    // would not know which definition they measured.
    if let Some(profile) = profile
        && (!legs.is_empty() || !overrides.is_empty())
    {
        return Err(SelectionError::ProfileAndWeights {
            profile: profile.to_owned(),
        });
    }

    let mut weights: Vec<(String, f64)> = Vec::new();

    // A leg is EXCLUSIVE: selecting one turns every other leg off. Accumulated into a
    // single map, so two legs union their weights and nothing else is on.
    if !legs.is_empty() || !overrides.is_empty() {
        let mut selected: std::collections::BTreeMap<String, f64> =
            std::collections::BTreeMap::new();

        for flag in legs {
            let Some(leg) = LEGS.iter().find(|leg| leg.flag == *flag) else {
                return Err(SelectionError::UnknownLeg {
                    flag: (*flag).to_owned(),
                });
            };
            for key in leg.weight_keys {
                selected.insert((*key).to_owned(), SELECTED_WEIGHT);
            }
        }

        for (key, value) in overrides {
            if !WEIGHT_KEYS.contains(&key.as_str()) {
                return Err(SelectionError::UnknownWeightKey { key: key.clone() });
            }
            if !(MIN_WEIGHT..=MAX_WEIGHT).contains(value) {
                return Err(SelectionError::WeightOutOfRange {
                    key: key.clone(),
                    value: value.to_string(),
                });
            }
            // An explicit zero is the operator excluding a leg, so it must not turn the
            // leg on; the entry is kept at zero so the exclusion is sent explicitly and
            // does not depend on the leg having been off by default.
            selected.insert(key.clone(), *value);
        }

        // The frontier is derived, not a source: it seeds from the entity results another
        // leg produced. Asking for it with nothing to seed it is a query that cannot
        // return anything, so it is refused here rather than run and reported as empty.
        let wants_frontier = selected.contains_key("datalog_frontier_weight");
        let has_seed = [
            "entity_content_fts_weight",
            "ann_weight",
            "document_ann_weight",
            "context_ann_weight",
            "document_bm25_weight",
            "context_bm25_weight",
            "phonetic_weight",
            "document_phonetic_weight",
            "fold_weight",
        ]
        .iter()
        .any(|key| selected.get(*key).is_some_and(|weight| *weight > 0.0));
        if wants_frontier && !has_seed {
            return Err(SelectionError::FrontierWithoutSeed);
        }

        // EVERY other key is sent EXPLICITLY OFF. Omitting the keys the operator did not
        // name does not leave them unused -- it leaves the server's own default in
        // place, and a default is a leg the operator did not ask for. Sending only the
        // selected keys is how `--fts` came back reporting ANN and phonetic candidates
        // in its fanout, which is a blend wearing a leg's name.
        for key in WEIGHT_KEYS {
            selected.entry((*key).to_owned()).or_insert(MIN_WEIGHT);
        }

        weights = selected.into_iter().collect();
    }

    Ok(FusionSelection {
        weights,
        profile: profile.map(str::to_owned),
    })
}

// ─── Running a search ────────────────────────────────────────────────────────────

/// Run a search, returning the parsed response and the payload as sent.
pub async fn run_search(
    client: &crate::mcp::McpClient,
    query: &str,
    limit: usize,
    selection: &FusionSelection,
) -> Result<SearchResponse, crate::mcp::McpError> {
    let mut arguments = serde_json::json!({ "query": query, "limit": limit });
    if let Some(weights) = selection.weights_json()
        && let Some(object) = arguments.as_object_mut()
    {
        object.insert("fusion_weights".to_owned(), weights);
    }
    if let Some(profile) = &selection.profile
        && let Some(object) = arguments.as_object_mut()
    {
        object.insert(
            "fusion_profile".to_owned(),
            serde_json::Value::String(profile.clone()),
        );
    }

    let payload = client.call_tool("search", arguments).await?;
    SearchResponse::from_payload(&payload)
}

// ─── The client ─────────────────────────────────────────────────────────────────

/// One search hit, as the server reported it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHit {
    /// The id `fmem get` takes.
    pub id: String,
    pub result_type: String,
    pub score: f64,
    pub content: String,
}

fn protocol(detail: String) -> crate::mcp::McpError {
    crate::mcp::McpError::Protocol { detail }
}

impl SearchHit {
    /// Parse one result. Every field is required: a hit with no id cannot be
    /// fetched, and a defaulted type or score would misreport what the server
    /// ranked, so a missing field is the server speaking a different shape.
    fn from_json(hit: &serde_json::Value) -> Result<Self, crate::mcp::McpError> {
        let text = |field: &str| {
            hit.get(field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| protocol(format!("a search result has no `{field}`: {hit}")))
        };
        // `fetch_id`, when present, is the id `get` takes (board tasks); the
        // `id` beside it is then a fusion key `get` cannot resolve.
        let id = match hit.get("fetch_id").and_then(serde_json::Value::as_str) {
            Some(fetch_id) => fetch_id.to_owned(),
            None => text("id")?,
        };
        Ok(Self {
            id,
            result_type: text("result_type")?,
            score: hit
                .get("score")
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| protocol(format!("a search result has no `score`: {hit}")))?,
            content: text("content")?,
        })
    }
}

/// One retrieval source's contribution to a query.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceFanout {
    pub source: String,
    pub candidates: u64,
    pub weight: f64,
}

/// A parsed search response, including what each leg contributed.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchResponse {
    pub total: u64,
    pub hits: Vec<SearchHit>,
    /// Per-source candidate counts, empty when the server reported none.
    pub sources: Vec<SourceFanout>,
    /// The raw payload, so `--json` can print what the server actually sent rather
    /// than a re-encoding that might have dropped a field the operator wanted.
    pub raw: serde_json::Value,
}

impl SearchResponse {
    /// The number of results the server said it returned.
    pub fn count(&self) -> u64 {
        self.total
    }

    /// Parse the JSON the server put inside the MCP `content[0].text` envelope.
    pub fn from_mcp_text(text: &str) -> Result<Self, crate::mcp::McpError> {
        Self::from_payload(&serde_json::from_str(text).map_err(|error| {
            crate::mcp::McpError::Protocol {
                detail: format!("the server's result text was not JSON: {error}"),
            }
        })?)
    }

    /// Parse the tool payload itself.
    pub fn from_payload(value: &serde_json::Value) -> Result<Self, crate::mcp::McpError> {
        let hits: Vec<SearchHit> = match value.get("results") {
            None => Vec::new(),
            Some(results) => results
                .as_array()
                .ok_or_else(|| protocol(format!("`results` is not a list: {results}")))?
                .iter()
                .map(SearchHit::from_json)
                .collect::<Result<_, _>>()?,
        };

        let sources = value
            .get("candidate_fanout")
            .and_then(|fanout| fanout.get("sources"))
            .and_then(|sources| sources.as_array())
            .map(|sources| {
                sources
                    .iter()
                    .map(|source| SourceFanout {
                        source: source
                            .get("source")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("unknown")
                            .to_owned(),
                        candidates: source
                            .get("candidates")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0),
                        weight: source
                            .get("weight")
                            .and_then(serde_json::Value::as_f64)
                            .unwrap_or(0.0),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let total = value
            .get("count")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(hits.len() as u64);

        Ok(Self {
            total,
            hits,
            sources,
            raw: value.clone(),
        })
    }
}

/// Render a response for a terminal, showing what each leg contributed.
pub fn render_text(response: &SearchResponse) -> String {
    let mut out = String::new();

    if response.sources.is_empty() {
        out.push_str("leg fanout: not reported by the server\n");
    } else {
        out.push_str("leg fanout (candidates per source):\n");
        let width = response
            .sources
            .iter()
            .map(|source| source.source.len())
            .max()
            .unwrap_or(0);
        for source in &response.sources {
            out.push_str(&format!(
                "  {:width$}  {:>6}  weight {}\n",
                source.source, source.candidates, source.weight
            ));
        }
    }

    out.push_str(&format!("\n{} result(s):\n", response.count()));
    for (index, hit) in response.hits.iter().enumerate() {
        let content = hit.content.replace('\n', " ");
        let snippet: String = content.chars().take(160).collect();
        out.push_str(&format!(
            "  {:>2}. [{:<8}] {:.3}  {}\n      {}\n",
            index + 1,
            hit.result_type,
            hit.score,
            hit.id,
            snippet
        ));
    }
    if !response.hits.is_empty() {
        out.push_str("\nfmem get <id> prints an item in full.\n");
    }

    out
}

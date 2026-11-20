//! Interactive search review and server-wide, restart-persistent tuning.
//! Correctness: feedback names its search snapshot; an EOF or quit never saves
//! unsubmitted ratings. Tuning takes effect for all clients of the same server.
//! Last revised: 2026-10-20
//! Last changed: Added review, rerun, inspect, and persistent tune commands.

use crate::{
    mcp::McpClient,
    search::{FusionSelection, SearchResponse},
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};

/// One search's parameters. Omitted skill overrides inherit the server defaults.
#[derive(Clone)]
pub struct ReviewSearch {
    pub query: String,
    pub limit: usize,
    pub selection: FusionSelection,
    pub skill_min_relevance: Option<f64>,
    pub skill_limit: Option<usize>,
    pub cwd: String,
}

impl ReviewSearch {
    /// Execute using the same MCP search path as attached agents.
    pub async fn fetch(&self, client: &McpClient) -> Result<SearchResponse> {
        let mut args = serde_json::Map::new();
        args.insert("query".into(), json!(self.query));
        args.insert("limit".into(), json!(self.limit));
        args.insert("cwd".into(), json!(self.cwd));
        if let Some(weights) = self.selection.weights_json() {
            args.insert("fusion_weights".into(), weights);
        }
        if let Some(profile) = &self.selection.profile {
            args.insert("fusion_profile".into(), json!(profile));
        }
        if let Some(value) = self.skill_min_relevance {
            args.insert("skill_min_relevance".into(), json!(value));
        }
        if let Some(value) = self.skill_limit {
            args.insert("skill_limit".into(), json!(value));
        }
        Ok(SearchResponse::from_payload(
            &client.call_tool("search", Value::Object(args)).await?,
        )?)
    }
}

/// Parse fractions or explicit percentages; bare 60 is refused rather than guessed.
pub fn parse_relevance(raw: &str) -> Result<f64, String> {
    let value = if let Some(percent) = raw.strip_suffix('%') {
        percent.parse::<f64>().map(|n| n / 100.0)
    } else {
        raw.parse::<f64>()
    }
    .map_err(|_| "use a fraction (0.6) or percentage (60%)".to_string())?;
    if value.is_finite() && (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err("skill relevance must be within 0..1, or 0%..100%".into())
    }
}

/// Build a strict search patch; the server validates names and ranges together.
pub fn tuning_patch(values: &[String]) -> Result<Value> {
    ensure!(!values.is_empty(), "provide NAME=VALUE settings");
    let mut patch = serde_json::Map::new();
    let mut fusion = serde_json::Map::new();
    for item in values {
        let (name, raw) = item.split_once('=').context("use NAME=VALUE")?;
        ensure!(
            name != "fusion" && !name.is_empty(),
            "name individual fusion weights as fusion.NAME=VALUE"
        );
        let value = if name == "skill_min_relevance" {
            json!(parse_relevance(raw).map_err(anyhow::Error::msg)?)
        } else {
            serde_json::from_str::<Value>(raw)
                .context("setting values must be JSON numbers or null")?
        };
        if let Some(weight) = name.strip_prefix("fusion.") {
            fusion.insert(weight.into(), value);
        } else {
            patch.insert(name.into(), value);
        }
    }
    if !fusion.is_empty() {
        patch.insert("fusion".into(), Value::Object(fusion));
    }

    Ok(Value::Object(patch))
}

/// Persist and publish a server update. Older servers must fail loudly if they
/// silently ignore the new config fields, rather than claiming the edit worked.
pub async fn tune(client: &McpClient, values: &[String]) -> Result<Value> {
    let patch = tuning_patch(values)?;
    let result = client
        .call_tool("config", json!({"search":patch,"persist":true}))
        .await?;
    ensure!(
        result.get("persisted").and_then(Value::as_bool) == Some(true)
            && result.get("search").is_some_and(Value::is_object),
        "server did not persist search tuning; update the local MCP server"
    );
    Ok(result)
}

enum Action {
    Rate(Vec<usize>, i64),
    Inspect(usize),
    Tune(Vec<String>),
    Apply,
    Rerun,
    Quit,
    Help,
}

fn rank(raw: &str, count: usize) -> Result<usize> {
    let number = raw
        .parse::<usize>()
        .context("result numbers must be integers")?;
    ensure!(
        (1..=count).contains(&number),
        "result number must be within 1..{count}"
    );
    Ok(number - 1)
}

fn action(line: &str, count: usize) -> Result<Action> {
    let mut parts = line.split_whitespace();
    let verb = parts.next().unwrap_or("help");
    let rest: Vec<_> = parts.collect();
    match verb {
        "+" | "-" | "0" => {
            ensure!(!rest.is_empty(), "provide result numbers, e.g. + 1 3");
            let score = match verb {
                "+" => 1,
                "-" => -1,
                _ => 0,
            };
            Ok(Action::Rate(
                rest.into_iter()
                    .map(|n| rank(n, count))
                    .collect::<Result<_>>()?,
                score,
            ))
        }
        "show" if rest.len() == 1 => Ok(Action::Inspect(rank(
            rest.first().copied().unwrap_or_default(),
            count,
        )?)),
        "tune" => Ok(Action::Tune(rest.into_iter().map(str::to_owned).collect())),
        "apply" | "save" if rest.is_empty() => Ok(Action::Apply),
        "r" | "rerun" if rest.is_empty() => Ok(Action::Rerun),
        "q" | "quit" if rest.is_empty() => Ok(Action::Quit),
        "?" | "help" if rest.is_empty() => Ok(Action::Help),
        _ => bail!("unknown review command; type help"),
    }
}

const HELP: &str = "Review: + N [N...] useful; - N irrelevant; 0 N neutral; show N details\napply saves ratings and reruns; rerun discards pending ratings; q exits without saving\ntune NAME=VALUE [...] persists settings for ALL attached agents, then reruns\nExample: tune skill_min_relevance=60% skill_limit=2\nFusion example: tune fusion.document_bm25_weight=4\n";

async fn submit(
    client: &McpClient,
    response: &SearchResponse,
    scores: &[Option<i64>],
    cwd: &str,
) -> Result<()> {
    ensure!(scores.iter().any(Option::is_some), "no ratings to apply");
    let query_id = response
        .raw
        .get("query_id")
        .unwrap_or(&Value::Null)
        .as_str()
        .context("server supplied no query_id; update the MCP server before reviewing")?;
    let result = client.call_tool("feedback", json!({"query_id":query_id,"scores":scores,"judge":"human","cwd":cwd,"reason":"interactive CLI search review"})).await?;
    ensure!(
        result.get("recorded").and_then(Value::as_bool) == Some(true)
            && result.get("query_id").and_then(Value::as_str) == Some(query_id),
        "server did not confirm feedback for this search"
    );
    Ok(())
}

/// Review through bounded line input. Network and input errors surface without
/// automatically recording feedback or attaching it to a newer search.
pub async fn run(
    client: &McpClient,
    request: &ReviewSearch,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    let mut request = request.clone();
    let response = request.fetch(client).await?;
    let mut state = ReviewState {
        scores: vec![None; response.hits.len()],
        response,
    };
    write!(
        output,
        "{}{}",
        crate::search::render_text(&state.response),
        HELP
    )?;
    loop {
        write!(output, "review> ")?;
        output.flush()?;
        let mut line = String::new();
        if input.by_ref().take(4097).read_line(&mut line)? == 0 {
            return Ok(());
        }
        ensure!(line.len() <= 4096, "review command exceeds 4096 bytes");
        let result = match action(&line, state.response.hits.len()) {
            Ok(action) => state.execute(action, client, &mut request, output).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(error) => writeln!(output, "Command failed: {error:#}")?,
        }
    }
}

struct ReviewState {
    response: SearchResponse,
    scores: Vec<Option<i64>>,
}

impl ReviewState {
    async fn refresh(
        &mut self,
        client: &McpClient,
        request: &ReviewSearch,
        output: &mut impl Write,
    ) -> Result<()> {
        self.response = request.fetch(client).await?;
        self.scores = vec![None; self.response.hits.len()];
        write!(output, "{}", crate::search::render_text(&self.response))?;
        Ok(())
    }

    /// Each action completes before the next prompt; failed network writes keep
    /// staged ratings for correction, while successful actions clear them.
    async fn execute(
        &mut self,
        command: Action,
        client: &McpClient,
        request: &mut ReviewSearch,
        output: &mut impl Write,
    ) -> Result<bool> {
        match command {
            Action::Quit => return Ok(false),
            Action::Help => write!(output, "{HELP}")?,
            Action::Rate(ranks, score) => {
                for index in ranks {
                    *self
                        .scores
                        .get_mut(index)
                        .context("result number no longer exists")? = Some(score);
                }
                writeln!(output, "Ratings staged; apply to save and rerun.")?;
            }
            Action::Inspect(index) => writeln!(
                output,
                "{}",
                serde_json::to_string_pretty(
                    self.response
                        .raw
                        .get("results")
                        .and_then(Value::as_array)
                        .and_then(|hits| hits.get(index))
                        .context("result no longer exists")?
                )?
            )?,
            Action::Tune(values) => {
                let result = tune(client, &values).await?;
                writeln!(
                    output,
                    "Saved server settings: {}",
                    result.get("search").unwrap_or(&Value::Null)
                )?;
                for value in values {
                    match value.split_once('=').map(|(name, _)| name) {
                        Some("skill_limit") => request.skill_limit = None,
                        Some("skill_min_relevance") => request.skill_min_relevance = None,
                        _ => {}
                    }
                }
                self.refresh(client, request, output).await?;
            }
            Action::Apply => {
                submit(client, &self.response, &self.scores, &request.cwd).await?;
                self.scores.fill(None);
                writeln!(output, "Feedback saved.")?;
                self.refresh(client, request, output).await?;
            }
            Action::Rerun => self.refresh(client, request, output).await?,
        }
        Ok(true)
    }
}

#[cfg(test)]
#[path = "review/test_review.rs"]
mod behavior_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percentages_are_explicit_and_bounded() {
        assert_eq!(parse_relevance("60%").unwrap(), 0.6);
        assert_eq!(parse_relevance("0.6").unwrap(), 0.6);
        for bad in ["60", "NaN", "inf", "-1", "101%"] {
            assert!(parse_relevance(bad).is_err());
        }
        assert!(action("+ 0", 3).is_err());
        assert!(action("+ 4", 3).is_err());
        assert!(action("+ 1 nonsense", 3).is_err());
    }
}

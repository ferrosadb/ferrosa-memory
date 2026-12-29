//! LoCoMo retrieval harness against a disposable memory server.
//!
//! ```text
//! locomo-eval fetch     --cache DIR
//! locomo-eval seal      --cache DIR --partition split.json --out FILE   (one-time)
//! locomo-eval prepare   --cache DIR --state STATE --split dev --run-label L --out DIR
//! locomo-eval retrieval --cache DIR --state STATE --prepared DIR --arm NAME --out DIR
//! locomo-eval compare   --baseline DIR --candidate DIR --out FILE
//! locomo-eval gate      --run DIR --floors FILE
//! ```
//!
//! Retrieval sees only the question text. Gold evidence is read after the
//! search, for scoring. The server under test comes from a cleanroom state
//! file written by `scripts/locomo/cleanroom.py`; it must never be a live
//! cluster.
//! Correctness: distinguish requested reranking from observed application without changing recall.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use ferrosa_memory_eval::locomo::dataset::{Dataset, fetch_pinned, sha256_hex};
use ferrosa_memory_eval::locomo::gate::Floors;
use ferrosa_memory_eval::locomo::scoring::{QuestionRow, Summary, score_question, summarize};
use ferrosa_memory_eval::locomo::server::{self, SearchConfig};
use ferrosa_memory_eval::locomo::split::{COMMITTED_SEAL, Split, SplitSeal};
use ferrosa_memory_eval::locomo::stats::{DEFAULT_RESAMPLES, DEFAULT_SEED, compare};
use ferrosa_memory_eval::locomo::{
    CleanroomState, MANIFEST_SCHEMA, RunManifest, connect, load_state,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(name = "locomo-eval", about = "LoCoMo retrieval harness")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Download and verify the pinned LoCoMo source.
    Fetch(CacheArgs),
    /// Write a split seal for an explicit partition (one-time).
    Seal(SealArgs),
    /// Ingest one split's conversations into fresh namespaces.
    Prepare(PrepareArgs),
    /// Score recall@k for every question of the prepared split.
    Retrieval(RetrievalArgs),
    /// Paired bootstrap between two retrieval runs.
    Compare(CompareArgs),
    /// Fail unless a run meets its per-category floors.
    Gate(GateArgs),
}

#[derive(Args, Debug)]
struct CacheArgs {
    #[arg(long)]
    cache: PathBuf,
}

#[derive(Args, Debug)]
struct SealArgs {
    #[arg(long)]
    cache: PathBuf,
    /// JSON object with `dev` and `holdout` arrays of conversation ids.
    #[arg(long)]
    partition: PathBuf,
    #[arg(long)]
    provenance: String,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args, Debug)]
struct PrepareArgs {
    #[arg(long)]
    cache: PathBuf,
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    split: Split,
    /// Include source BLIP captions as labeled evidence. This changes the input.
    #[arg(long)]
    image_captions: bool,
    /// Distinguishes this run's namespaces from any earlier run's.
    #[arg(long)]
    run_label: String,
    #[arg(long)]
    out: PathBuf,
}

#[derive(Args, Debug)]
struct RetrievalArgs {
    #[arg(long)]
    cache: PathBuf,
    #[arg(long)]
    state: PathBuf,
    #[arg(long)]
    prepared: PathBuf,
    /// The first question per conversation and category. Never gated.
    #[arg(long)]
    pilot: bool,
    /// Label for this arm, e.g. `baseline` or `dream`.
    #[arg(long)]
    arm: String,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = 20)]
    k: usize,
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    datalog_frontier: bool,
    /// Live judge reranking; recorded in the manifest's search_args.
    #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
    rerank: bool,
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Commit of the harness itself, recorded in the manifest.
    #[arg(long)]
    harness_sha: String,
}

#[derive(Args, Debug)]
struct CompareArgs {
    #[arg(long)]
    baseline: PathBuf,
    #[arg(long)]
    candidate: PathBuf,
    #[arg(long)]
    out: PathBuf,
    #[arg(long, default_value_t = DEFAULT_RESAMPLES)]
    resamples: usize,
    #[arg(long, default_value_t = DEFAULT_SEED)]
    seed: u64,
}

#[derive(Args, Debug)]
struct GateArgs {
    #[arg(long)]
    run: PathBuf,
    #[arg(long)]
    floors: PathBuf,
}

/// Written by `prepare`, read by `retrieval`. The dream fields stay empty here;
/// they keep the file readable by harness builds that record a dream pass.
#[derive(Debug, Serialize, Deserialize)]
struct Prepared {
    split: Split,
    run_label: String,
    tenant_id: Uuid,
    namespaces: BTreeMap<String, Uuid>,
    /// When each namespace's dream was requested, as the server recorded it.
    #[serde(default)]
    dream_requested_at: BTreeMap<String, jiff::Timestamp>,
    dream_checkpoints: BTreeMap<String, Value>,
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let text = serde_json::to_string_pretty(value)? + "\n";
    std::fs::write(path, text).with_context(|| format!("write {}", path.display()))
}

/// The pinned source, normalized and checked against the committed seal.
async fn sealed_dataset(cache: &Path) -> Result<(Dataset, SplitSeal)> {
    let (_, bytes) = fetch_pinned(cache).await?;
    let dataset = Dataset::from_locomo_json(&bytes)?;
    let seal = SplitSeal::committed()?;
    seal.verify(&dataset)?;
    Ok((dataset, seal))
}

async fn run_fetch(args: CacheArgs) -> Result<()> {
    let (path, bytes) = fetch_pinned(&args.cache).await?;
    let dataset = Dataset::from_locomo_json(&bytes)?;
    SplitSeal::committed()?.verify(&dataset)?;
    println!("LoCoMo is licensed CC BY-NC 4.0: credit its authors, no commercial use.");
    println!(
        "{} verified: {} conversations, {} evidence ids that name no turn",
        path.display(),
        dataset.conversations.len(),
        dataset.evidence_anomalies().len()
    );
    Ok(())
}

async fn run_seal(args: SealArgs) -> Result<()> {
    let (_, bytes) = fetch_pinned(&args.cache).await?;
    let dataset = Dataset::from_locomo_json(&bytes)?;
    let raw: Value = read_json(&args.partition)?;
    let mut partition = BTreeMap::new();
    for split in [Split::Dev, Split::Holdout] {
        let ids = raw
            .get(split.as_str())
            .and_then(Value::as_array)
            .with_context(|| format!("partition has no {} array", split.as_str()))?;
        for id in ids {
            let id = id.as_str().context("conversation ids must be strings")?;
            ensure!(
                partition.insert(id.to_string(), split).is_none(),
                "{id} is in both splits"
            );
        }
    }
    let seal = SplitSeal::create(&dataset, &partition, &args.provenance)?;
    write_json(&args.out, &seal)
}

async fn run_prepare(mut args: PrepareArgs) -> Result<()> {
    let (mut dataset, seal) = sealed_dataset(&args.cache).await?;
    if args.image_captions {
        let (_, bytes) = fetch_pinned(&args.cache).await?;
        dataset = Dataset::with_image_captions(&bytes, true)?;
        args.run_label.push_str("-image-captions");
    }
    let state = load_state(&args.state)?;
    std::fs::create_dir_all(&args.out)?;
    let mut client = connect(&state).await?;
    let mut namespaces = BTreeMap::new();
    for id in seal.conversations_in(args.split) {
        let history = dataset.conversations[&id]
            .history
            .as_ref()
            .with_context(|| format!("{id} has no history"))?;
        let namespace = server::conversation_namespace(state.tenant_id, &args.run_label, &id);
        server::ingest_history(&mut client, state.tenant_id, history, namespace).await?;
        eprintln!(
            "{id}: {} turns ingested into {namespace}",
            history.messages.len()
        );
        namespaces.insert(id, namespace);
    }
    let prepared = Prepared {
        split: args.split,
        run_label: args.run_label,
        tenant_id: state.tenant_id,
        namespaces,
        dream_requested_at: BTreeMap::new(),
        dream_checkpoints: BTreeMap::new(),
    };
    write_json(&args.out.join("prepared.json"), &prepared)
}

struct Job {
    question_id: String,
    history_id: String,
    category: u8,
    question: String,
    evidence: Vec<String>,
    namespace: Uuid,
}

fn retrieval_jobs(dataset: &Dataset, prepared: &Prepared) -> Result<Vec<Job>> {
    let mut jobs = Vec::new();
    for (id, namespace) in &prepared.namespaces {
        let conversation = dataset
            .conversations
            .get(id)
            .with_context(|| format!("prepared conversation {id} is not in the dataset"))?;
        for (question, gold) in conversation.questions.iter().zip(&conversation.gold) {
            ensure!(
                question.id == gold.id,
                "{}: question and gold out of step",
                question.id
            );
            jobs.push(Job {
                question_id: question.id.clone(),
                history_id: id.clone(),
                category: question.category,
                question: question.question.clone(),
                evidence: gold.evidence_message_ids.clone(),
                namespace: *namespace,
            });
        }
    }
    Ok(jobs)
}

fn select_pilot(jobs: &mut Vec<Job>) {
    // Source order. Never inspect gold or scores.
    let mut seen = std::collections::BTreeSet::new();
    jobs.retain(|job| seen.insert((job.history_id.clone(), job.category)));
}

async fn run_shard(
    state: CleanroomState,
    config: SearchConfig,
    jobs: Vec<Job>,
    maps: HashMap<String, HashMap<String, String>>,
) -> Result<(Vec<QuestionRow>, Vec<String>)> {
    let mut client = connect(&state).await?;
    let history = &jobs.first().context("empty retrieval shard")?.history_id;
    let sources: std::collections::HashSet<_> = maps[history].values().collect();
    let mut rows = Vec::with_capacity(jobs.len());
    let mut errors = Vec::new();
    for job in jobs {
        match server::search_with_report(&mut client, job.namespace, &job.question, &config).await {
            Ok((hits, latency, activity)) => {
                let (retrieved, chunk_hits, unattributed_hits, recall) =
                    score_question(&job.evidence, &hits, config.k, &maps[&job.history_id]);
                ensure!(
                    retrieved.iter().all(|id| sources.contains(id)),
                    "retrieved a source outside the expected conversation for {}",
                    job.question_id
                );
                let reader_notes =
                    ferrosa_memory_eval::locomo::judged::reader_notes(&hits, config.k);
                ensure!(
                    reader_notes.keys().all(|id| retrieved.contains(id)),
                    "unattributed reader note"
                );
                rows.push(QuestionRow {
                    reader_notes,
                    id: job.question_id,
                    history_id: job.history_id,
                    category: job.category,
                    evidence: job.evidence,
                    retrieved,
                    hits: hits.len().min(config.k),
                    chunk_hits,
                    unattributed_hits,
                    recall,
                    latency_seconds: latency,
                    activity,
                });
            }
            Err(error) => {
                eprintln!("{}: search failed: {error:#}", job.question_id);
                errors.push(job.question_id);
            }
        }
    }
    Ok((rows, errors))
}

fn entity_maps(
    dataset: &Dataset,
    prepared: &Prepared,
) -> Result<HashMap<String, HashMap<String, String>>> {
    prepared
        .namespaces
        .iter()
        .map(|(id, namespace)| {
            let history = dataset.conversations[id]
                .history
                .as_ref()
                .with_context(|| format!("{id} has no history"))?;
            Ok((id.clone(), server::entity_to_message(*namespace, history)))
        })
        .collect()
}

async fn run_retrieval(args: RetrievalArgs) -> Result<()> {
    ensure!(
        args.concurrency >= 1 && args.concurrency <= 16,
        "concurrency must be 1..=16"
    );
    let (dataset, _) = sealed_dataset(&args.cache).await?;
    let state = load_state(&args.state)?;
    let prepared: Prepared = read_json(&args.prepared.join("prepared.json"))?;
    ensure!(
        prepared.tenant_id == state.tenant_id,
        "prepared data belongs to another tenant"
    );
    if state.dream_enabled {
        ensure!(
            prepared.dream_checkpoints.len() == prepared.namespaces.len(),
            "the state file says dream is enabled, but this harness cannot run or wait for one"
        );
    }
    std::fs::create_dir_all(&args.out)?;
    let config = SearchConfig {
        k: args.k,
        datalog_frontier: args.datalog_frontier,
        rerank: args.rerank,
    };
    let mut jobs = retrieval_jobs(&dataset, &prepared)?;
    if args.pilot {
        ensure!(prepared.split == Split::Holdout, "pilots use holdout only");
        select_pilot(&mut jobs);
    }
    let total = jobs.len();
    let maps = entity_maps(&dataset, &prepared)?;
    let mut rows = Vec::with_capacity(total);
    let mut errors = Vec::new();
    // Session activation must not overlap a different conversation, even
    // when concurrent workers progress through their jobs at different rates.
    let mut groups = BTreeMap::new();
    for job in jobs {
        groups
            .entry(job.history_id.clone())
            .or_insert_with(Vec::new)
            .push(job);
    }
    for jobs in groups.into_values() {
        let mut shards: Vec<Vec<Job>> = (0..args.concurrency).map(|_| Vec::new()).collect();
        for (index, job) in jobs.into_iter().enumerate() {
            shards[index % args.concurrency].push(job);
        }
        let handles: Vec<_> = shards
            .into_iter()
            .filter(|shard| !shard.is_empty())
            .map(|shard| {
                tokio::spawn(run_shard(
                    state.clone(),
                    config.clone(),
                    shard,
                    maps.clone(),
                ))
            })
            .collect();
        for handle in handles {
            let (shard_rows, shard_errors) = handle.await.context("retrieval shard panicked")??;
            rows.extend(shard_rows);
            errors.extend(shard_errors);
        }
    }
    rows.sort_by(|a, b| a.id.cmp(&b.id));
    write_run(
        &args,
        &dataset,
        &state,
        &prepared,
        &config,
        &rows,
        errors.len(),
    )?;
    ensure!(
        errors.is_empty(),
        "{} of {total} searches failed: {:?}",
        errors.len(),
        errors
    );
    Ok(())
}

fn write_run(
    args: &RetrievalArgs,
    dataset: &Dataset,
    state: &CleanroomState,
    prepared: &Prepared,
    config: &SearchConfig,
    rows: &[QuestionRow],
    errors: usize,
) -> Result<()> {
    let mut file = std::fs::File::create(args.out.join("rows.jsonl"))?;
    for row in rows {
        writeln!(file, "{}", serde_json::to_string(row)?)?;
    }
    let summary = summarize(rows);
    write_json(&args.out.join("summary.json"), &summary)?;
    let manifest = RunManifest {
        schema: MANIFEST_SCHEMA.to_string(),
        created_at: jiff::Timestamp::now().to_string(),
        harness_git_sha: args.harness_sha.clone(),
        source_sha256: ferrosa_memory_eval::locomo::dataset::LOCOMO10
            .sha256
            .to_string(),
        seal_sha256: sha256_hex(COMMITTED_SEAL.as_bytes()),
        split: if args.pilot {
            "holdout-pilot".to_string()
        } else {
            prepared.split.as_str().to_string()
        },
        arm: args.arm.clone(),
        k: config.k,
        concurrency: args.concurrency,
        server: state.memory.clone(),
        ferrosa: state.ferrosa.clone(),
        embedding: state.embedding.clone(),
        dream_enabled_on_server: state.dream_enabled,
        search_args: config.args(),
        dream_checkpoints: prepared.dream_checkpoints.clone(),
        namespaces: prepared.namespaces.clone(),
        evidence_anomalies: dataset.evidence_anomalies().len(),
        questions: rows.len(),
        errors,
    };
    write_json(&args.out.join("manifest.json"), &manifest)?;
    print_summary(&manifest, &summary);
    Ok(())
}

fn print_summary(manifest: &RunManifest, summary: &Summary) {
    let fmt = |value: Option<f64>| value.map_or("-".to_string(), |v| format!("{v:.4}"));
    println!("{}/{} recall@{}", manifest.split, manifest.arm, manifest.k);
    println!("| Scope | Questions | Recall | Msgs retrieved | Chunk hits |");
    println!("|---|---:|---:|---:|---:|");
    let line = |scope: &str, a: &ferrosa_memory_eval::locomo::scoring::Aggregate| {
        println!(
            "| {scope} | {} | {} | {:.1} | {:.0}% |",
            a.questions,
            fmt(a.mean_recall),
            a.mean_retrieved,
            a.chunk_hit_share * 100.0
        );
    };
    line("all", &summary.overall);
    for (scope, aggregate) in summary.by_category.iter().chain(&summary.by_conversation) {
        line(scope, aggregate);
    }
}

fn read_rows(dir: &Path) -> Result<Vec<QuestionRow>> {
    let path = dir.join("rows.jsonl");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).with_context(|| format!("parse {}", path.display())))
        .collect()
}

fn run_compare(args: CompareArgs) -> Result<()> {
    let base: RunManifest = read_json(&args.baseline.join("manifest.json"))?;
    let cand: RunManifest = read_json(&args.candidate.join("manifest.json"))?;
    ensure!(base.split == cand.split, "runs are on different splits");
    ensure!(base.k == cand.k, "runs use different k");
    ensure!(
        base.seal_sha256 == cand.seal_sha256,
        "runs used different seals"
    );
    ensure!(
        base.embedding == cand.embedding,
        "runs used different embedding models"
    );
    let comparison = compare(
        &read_rows(&args.baseline)?,
        &read_rows(&args.candidate)?,
        args.resamples,
        args.seed,
    )?;
    let report = json!({
        "baseline": {"arm": base.arm, "server": base.server, "search_args": base.search_args},
        "candidate": {"arm": cand.arm, "server": cand.server, "search_args": cand.search_args},
        "split": base.split,
        "k": base.k,
        "comparison": comparison,
    });
    write_json(&args.out, &report)?;
    println!(
        "| Scope | Pairs | {} | {} | Diff | 95% CI |",
        base.arm, cand.arm
    );
    println!("|---|---:|---:|---:|---:|---|");
    for (scope, interval) in std::iter::once(("all".to_string(), &comparison.overall))
        .chain(comparison.by_category.iter().map(|(k, v)| (k.clone(), v)))
    {
        println!(
            "| {scope} | {} | {:.4} | {:.4} | {:+.4} | [{:+.4}, {:+.4}] |",
            interval.pairs,
            interval.baseline_mean,
            interval.candidate_mean,
            interval.mean_difference,
            interval.ci_low,
            interval.ci_high
        );
    }
    Ok(())
}

fn run_gate(args: GateArgs) -> Result<()> {
    let manifest: RunManifest = read_json(&args.run.join("manifest.json"))?;
    let summary: Summary = read_json(&args.run.join("summary.json"))?;
    let floors = Floors::parse(&std::fs::read_to_string(&args.floors)?)?;
    ensure!(
        manifest.errors == 0,
        "the run had {} failed searches",
        manifest.errors
    );
    let key = format!("{}/{}", manifest.split, manifest.arm);
    let breaches = floors.check(&key, manifest.k, &summary)?;
    if breaches.is_empty() {
        println!("{key}: every floor met");
        return Ok(());
    }
    for breach in &breaches {
        eprintln!(
            "{key} {}: recall {} below floor {:.4}",
            breach.scope,
            breach
                .actual
                .map_or("missing".to_string(), |v| format!("{v:.4}")),
            breach.floor
        );
    }
    bail!("{key}: {} floor(s) missed", breaches.len())
}

#[tokio::main]
async fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Fetch(args) => run_fetch(args).await,
        Command::Seal(args) => run_seal(args).await,
        Command::Prepare(args) => run_prepare(args).await,
        Command::Retrieval(args) => run_retrieval(args).await,
        Command::Compare(args) => run_compare(args),
        Command::Gate(args) => run_gate(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pilot_takes_the_first_question_of_each_group() {
        let job = |history: &str, category, question: &str| Job {
            question_id: question.into(),
            history_id: history.into(),
            category,
            question: question.into(),
            evidence: vec![],
            namespace: Uuid::nil(),
        };
        let mut jobs = vec![
            job("a", 1, "Who called?"),
            job("a", 1, "What would you recommend?"),
            job("a", 1, "Is it still open?"),
            job("a", 2, "First direct question"),
            job("a", 2, "Second direct question"),
            job("b", 1, "What would help?"),
        ];
        select_pilot(&mut jobs);
        assert_eq!(jobs.len(), 3);
        assert_eq!(jobs[0].question, "Who called?");
        assert_eq!(jobs[1].question, "First direct question");
        assert_eq!(jobs[2].history_id, "b");
    }
}

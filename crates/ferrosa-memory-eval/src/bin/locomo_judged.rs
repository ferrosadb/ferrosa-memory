//! Replay LoCoMo retrieval through Cognee's pinned answer and grading protocol.
//! Context consists only of retrieved source messages, in dialogue order.
use anyhow::{Context, Result, ensure};
use clap::Parser;
use ferrosa_memory_eval::llm::{LlmClient, LlmConfig};
use ferrosa_memory_eval::locomo::{
    cognee::{self, Protocol},
    dataset::{self, Dataset, sha256_hex},
    judged::{JudgedQuestion, answer_and_judge},
    scoring::QuestionRow,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::PathBuf,
};

#[derive(Parser)]
struct Args {
    #[arg(long)]
    cache: PathBuf,
    /// A completed full holdout retrieval directory.
    #[arg(long)]
    run: PathBuf,
    /// Restrict a paired diagnostic to rows where the answer prompt changes.
    /// This subset cannot estimate full-holdout accuracy.
    #[arg(long, conflicts_with_all = ["pilot", "answers"])]
    changed_against: Option<PathBuf>,
    #[arg(long)]
    out: PathBuf,
    #[arg(long)]
    model: String,
    #[arg(long, default_value_t = 1234)]
    port: u16,
    #[arg(long, requires = "judge_port")]
    judge_model: Option<String>,
    #[arg(long, requires = "judge_model")]
    judge_port: Option<u16>,
    /// Replay saved answers keyed by LoCoMo question id with the same judge.
    #[arg(long)]
    answers: Option<PathBuf>,
    /// Omit to grade the full intersection with Cognee's scope.
    #[arg(long)]
    pilot: Option<usize>,
    #[arg(long)]
    dry_run: bool,
    /// Replay server-rendered annotations from selected source turns only.
    #[arg(long, conflicts_with = "answers")]
    reader_notes: bool,
    /// Add the image captions of the pinned source, for a run prepared with them.
    #[arg(long, conflicts_with = "answers")]
    image_captions: bool,
}

fn dialogue(
    raw: &Value,
    ids: &[String],
    notes: Option<&std::collections::BTreeMap<String, String>>,
    captions: bool,
) -> Result<String> {
    let wanted: HashSet<_> = ids.iter().map(String::as_str).collect();
    ensure!(wanted.len() == ids.len(), "duplicate source messages");
    let mut lines = Vec::new();
    for i in 1.. {
        let Some(turns) = raw[format!("session_{i}")].as_array() else {
            break;
        };
        let day = raw[format!("session_{i}_date_time")]
            .as_str()
            .context("missing date")?;
        for turn in turns {
            if wanted.contains(turn["dia_id"].as_str().context("missing id")?) {
                let text = turn["text"].as_str().context("missing text")?;
                let speaker = turn["speaker"].as_str().context("missing speaker")?;
                let mut line = format!("[{day}] {speaker}: {text}");
                let extra = notes
                    .and_then(|n| n.get(turn["dia_id"].as_str()?))
                    .map(String::as_str)
                    .unwrap_or("");
                if captions
                    && !extra.contains("[Automatic image caption:")
                    && let Some(label) = turn["blip_caption"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    line.push_str(&format!(" [Automatic image caption: {label}]"));
                }
                line.push_str(extra);
                lines.push(line);
            }
        }
    }
    ensure!(lines.len() == ids.len(), "unresolved retrieved message");
    Ok(lines.join("\n"))
}

fn read_rows(
    run: &std::path::Path,
    sha: &str,
    ds: &Dataset,
) -> Result<HashMap<String, QuestionRow>> {
    let manifest: Value = serde_json::from_slice(&std::fs::read(run.join("manifest.json"))?)?;
    ensure!(
        manifest["source_sha256"] == sha
            && manifest["split"] == "holdout"
            && manifest["errors"] == 0
            && manifest["k"] == 20,
        "expected a complete pinned holdout at k=20"
    );
    let mut rows = HashMap::new();
    for line in std::fs::read_to_string(run.join("rows.jsonl"))?.lines() {
        let row: QuestionRow = serde_json::from_str(line)?;
        ensure!(
            rows.insert(row.id.clone(), row).is_none(),
            "duplicate question"
        );
    }
    use ferrosa_memory_eval::locomo::split::{Split, SplitSeal};
    let seal = SplitSeal::committed()?;
    seal.verify(ds)?;
    let mut n = 0;
    for id in seal.conversations_in(Split::Holdout) {
        let conv = &ds.conversations[&id];
        for q in &conv.questions {
            let row = rows.get(&q.id).context("incomplete holdout")?;
            ensure!(
                row.history_id == q.history_id && row.category == q.category,
                "row mismatch"
            );
            n += 1;
        }
    }
    ensure!(
        rows.len() == n && manifest["questions"] == n,
        "unexpected question count"
    );
    Ok(rows)
}

fn scalar(v: &Value) -> String {
    v.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| v.to_string())
}

fn changed_context(left: &[String], right: &[String]) -> bool {
    left.iter().collect::<HashSet<_>>() != right.iter().collect::<HashSet<_>>()
}

struct Replay {
    data: Dataset,
    protocol: Protocol,
    scope: Vec<cognee::ScopedQuestion>,
    contexts: Vec<String>,
    rows: HashMap<String, QuestionRow>,
}

async fn prepare(args: &Args) -> Result<Replay> {
    let (_, bytes) = dataset::fetch_pinned(&args.cache).await?;
    let data = Dataset::from_locomo_json(&bytes)?;
    let raw: Vec<Value> = serde_json::from_slice(&bytes)?;
    let rows = read_rows(&args.run, &sha256_hex(&bytes), &data)?;
    ensure!(
        !args.reader_notes || rows.values().any(|row| !row.reader_notes.is_empty()),
        "--reader-notes: this run recorded none; the server did not render any"
    );
    let protocol = Protocol::fetch(&args.cache).await?;
    let mut scope = cognee::scope(&data, &cognee::source_order(&bytes)?, &protocol.exclusions)?;
    scope.retain(|q| rows.contains_key(&q.id));
    ensure!(
        scope.len() == 1028,
        "unexpected holdout overlap: {}",
        scope.len()
    );
    scope.sort_by_cached_key(|q| sha256_hex(format!("locomo-judged-v1/{}", q.id).as_bytes()));
    if let Some(count) = args.pilot {
        ensure!(count > 0 && count <= scope.len(), "invalid pilot size");
        scope.truncate(count);
    }
    if let Some(other) = &args.changed_against {
        let reference = read_rows(other, &sha256_hex(&bytes), &data)?;
        // The answerer receives the set of turns in dialogue order. Ranking
        // permutations alone are invisible to it. Never select on verdicts.
        scope.retain(|item| {
            changed_context(&rows[&item.id].retrieved, &reference[&item.id].retrieved)
                || (args.reader_notes
                    && rows[&item.id].reader_notes != reference[&item.id].reader_notes)
        });
    }
    let contexts = scope
        .iter()
        .map(|q| {
            dialogue(
                &raw[q.conversation_index]["conversation"],
                &rows[&q.id].retrieved,
                args.reader_notes.then_some(&rows[&q.id].reader_notes),
                args.image_captions,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Replay {
        data,
        protocol,
        scope,
        contexts,
        rows,
    })
}

fn clients(args: &Args) -> Result<(LlmClient, Option<LlmClient>)> {
    let model = LlmClient::new(LlmConfig {
        provider: "lmstudio".into(),
        model: args.model.clone(),
        base_url: format!("http://127.0.0.1:{}", args.port),
        token: None,
        timeout_seconds: 180,
        temperature: 0.,
    })?;
    let judge = match (&args.judge_model, args.judge_port) {
        (Some(name), Some(port)) => Some(LlmClient::new(LlmConfig {
            model: name.clone(),
            base_url: format!("http://127.0.0.1:{port}"),
            ..model.config().clone()
        })?),
        _ => None,
    };
    Ok((model, judge))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let Replay {
        data,
        protocol,
        scope,
        contexts,
        rows,
    } = prepare(&args).await?;

    let answers = args
        .answers
        .as_ref()
        .map(std::fs::read)
        .transpose()?
        .map(|bytes| serde_json::from_slice::<Value>(&bytes))
        .transpose()?;
    if let Some(saved) = &answers {
        for item in &scope {
            ensure!(
                saved[&item.id]["answer"].is_string(),
                "missing saved answer for {}",
                item.id
            );
        }
    }
    println!(
        "{} eligible questions selected, max context {} bytes",
        scope.len(),
        contexts.iter().map(String::len).max().unwrap_or_default()
    );
    if args.dry_run {
        return Ok(());
    }
    ensure!(!scope.is_empty(), "no changed answer contexts to judge");
    let (model, judge) = clients(&args)?;
    let judge = judge.as_ref().unwrap_or(&model);
    std::fs::create_dir(&args.out)?;
    let mut out = std::fs::File::create(args.out.join("graded.jsonl"))?;
    let mut correct = 0;
    for (s, context) in scope.iter().zip(contexts) {
        let conv = &data.conversations[&rows[&s.id].history_id];
        let q = &conv.questions[s.question_idx];
        let gold = &conv.gold[s.question_idx];
        ensure!(gold.id == q.id, "misaligned reference");
        let distractor = gold.adversarial_answer.as_ref().map(scalar);
        let question = JudgedQuestion {
            id: &s.id,
            category: s.category,
            question: &q.question,
            gold: &scalar(&gold.reference),
            adversarial_answer: distractor.as_deref(),
        };
        let grade = if let Some(saved) = &answers {
            let answer = saved[&s.id]["answer"]
                .as_str()
                .context("missing saved answer")?;
            ferrosa_memory_eval::locomo::judged::grade_answer(
                &protocol, judge, &question, answer, 0.,
            )
            .await?
        } else {
            answer_and_judge(&protocol, &model, judge, &question, &context).await?
        };
        correct += usize::from(grade.correct);
        writeln!(out, "{}", serde_json::to_string(&grade)?)?;
    }
    let summary = json!({
        "correct":correct,
        "questions":scope.len(),
        "accuracy":correct as f64/scope.len() as f64,
        "model":args.model,
        "judge_model":judge.config().model,
        "saved_answers":args.answers,
        "protocol":cognee::COGNEE_COMMIT,
        "pilot":args.pilot,
        "reader_notes":args.reader_notes,"image_captions":args.image_captions,
        "run":args.run,
        "changed_against":args.changed_against,
        "context":if answers.is_some() {"external answers"} else {"retrieved source turns in conversation order"}
    });
    std::fs::write(
        args.out.join("summary.json"),
        serde_json::to_vec_pretty(&summary)?,
    )?;
    println!("{summary}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_change_ignores_rank_only_differences() {
        let a = vec!["a".to_owned(), "b".to_owned()];
        let b = vec!["b".to_owned(), "a".to_owned()];
        assert!(!changed_context(&a, &b));
        assert!(changed_context(&a, &b[..1]));
        assert!(changed_context(&b[..1], &a));
    }

    #[test]
    fn only_retrieved_turns_in_date_order() {
        let c = json!({"session_1_date_time":"May","session_1":[
            {"dia_id":"D1:1","speaker":"A","text":"first"},
            {"dia_id":"D1:2","speaker":"B","text":"hidden"}
        ],"session_2_date_time":"June","session_2":[
            {"dia_id":"D2:1","speaker":"B","text":"last"}
        ]});
        let result = dialogue(&c, &["D2:1".into(), "D1:1".into()], None, false).unwrap();
        assert_eq!(result, "[May] A: first\n[June] B: last");
        assert!(dialogue(&c, &["D3:1".into()], None, false).is_err());
        assert!(dialogue(&c, &["D1:1".into(), "D1:1".into()], None, false).is_err());
        assert_eq!(dialogue(&c, &[], None, false).unwrap(), "");
    }

    #[test]
    fn captions_and_notes_are_added_once_and_only_when_asked() {
        let c = json!({"session_1_date_time":"May","session_1":[
            {"dia_id":"D1:1","speaker":"A","text":"look","blip_caption":"a red boat"},
            {"dia_id":"D1:2","speaker":"B","text":"nice","blip_caption":" "}]});
        let ids = ["D1:1".to_string(), "D1:2".to_string()];
        assert_eq!(
            dialogue(&c, &ids, None, false).unwrap(),
            "[May] A: look\n[May] B: nice"
        );
        assert_eq!(
            dialogue(&c, &ids, None, true).unwrap(),
            "[May] A: look [Automatic image caption: a red boat]\n[May] B: nice"
        );
        let notes = [(
            "D1:1".to_string(),
            " [Automatic image caption: a boat]".to_string(),
        )]
        .into();
        assert_eq!(
            dialogue(&c, &ids, Some(&notes), true).unwrap(),
            "[May] A: look [Automatic image caption: a boat]\n[May] B: nice"
        );
    }
}

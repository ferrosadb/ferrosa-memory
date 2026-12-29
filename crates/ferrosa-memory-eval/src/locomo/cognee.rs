//! Cognee's published LoCoMo protocol, pinned, so judged accuracy is
//! measured the way they measure it.
//!
//! Source: topoteretes/cognee at [`COGNEE_COMMIT`],
//! `cognee/eval_framework/locomo/REPORT.md` (Cognee 1.5.4). The metric is
//! LLM-judged binary accuracy over 1,762 of the 1,986 questions: every
//! open-domain question (category 3) is left out, and so is every question
//! either gold audit flags. The answerer gets one system prompt for every
//! question (`qa_prompts/unified.txt`) and the hybrid retriever's user prompt;
//! the judge is a separate call with `prompts/locomo_judge_prompt.txt`.
//!
//! Nothing here is vendored. Each file is fetched from the pinned commit and
//! checked against its sha256 before use, the same way the dataset is
//! (`dataset::fetch_pinned`). The exclusion list includes an external audit
//! licensed CC BY-NC 4.0, so it must not be copied into this repository.
//!
//! What is ours, not theirs: the retrieval that fills the context, and the
//! models (configured per role; Cognee answered with gpt-5-mini and judged
//! with gpt-5.1 at medium reasoning effort).

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::dataset::{Dataset, sha256_hex};

/// The Cognee commit every protocol file is read from.
pub const COGNEE_COMMIT: &str = "1a4862999a269d9984d05acae2195b0ce9d4bf73";
const COGNEE_RAW: &str = "https://raw.githubusercontent.com/topoteretes/cognee";

/// Cognee's reported scope: 1,986 questions less 224 excluded.
pub const COGNEE_EVALUATED_QUESTIONS: usize = 1_762;
/// Open-domain questions need outside knowledge; Cognee leaves all of them out.
pub const OPEN_DOMAIN_CATEGORY: u8 = 3;
pub const ADVERSARIAL_CATEGORY: u8 = 5;

/// One file of the protocol at [`COGNEE_COMMIT`].
#[derive(Debug, Clone, Copy)]
pub struct PinnedFile {
    pub path: &'static str,
    pub sha256: &'static str,
}

impl PinnedFile {
    pub fn url(&self) -> String {
        format!("{COGNEE_RAW}/{COGNEE_COMMIT}/{}", self.path)
    }
}

pub const JUDGE_PROMPT: PinnedFile = PinnedFile {
    path: "cognee/eval_framework/locomo/prompts/locomo_judge_prompt.txt",
    sha256: "3595726c99dbdd52ba61606c89d4fbf7cafa3a48dd4971a9f7b9e076e4435cb0",
};
pub const ANSWER_SYSTEM_PROMPT: PinnedFile = PinnedFile {
    path: "cognee/eval_framework/locomo/qa_prompts/unified.txt",
    sha256: "5c340b1a10cabd22142dc311f932ba2a16042c44eac62be2305da20317844c60",
};
pub const ANSWER_USER_PROMPT: PinnedFile = PinnedFile {
    path: "cognee/infrastructure/llm/prompts/hybrid_context_for_question.txt",
    sha256: "d31a6948d3390f208d6fa7488f7be487de4b61b5f9cca3e7652183b5e7ff4241",
};
pub const GOLD_EXCLUSIONS: PinnedFile = PinnedFile {
    path: "cognee/eval_framework/locomo/report_artifacts/gold_exclusions.json",
    sha256: "be44dbb65ae70b7920deb493ff438389403cd997e246768a9295871c95edd70d",
};

/// The judge's system message (`metrics/llm_judge.py::call_judge`).
pub const JUDGE_SYSTEM: &str = "You are a strict but fair grader. Reply with JSON only.";
/// The exclusion variant Cognee reports (`gold_exclusions.json` `variants`).
const REPORTED_VARIANT: &str = "without_corrupted_golds";
/// What the official LoCoMo scorer accepts as an abstention, case-insensitive
/// substring (`locomo_adapter.py::ABSTENTION_MARKERS`).
const ABSTENTION_MARKERS: [&str; 2] = ["not mentioned", "no information available"];
/// Each protocol file is a few KB; anything this large is not the pinned file.
const MAX_FILE_BYTES: u64 = 1024 * 1024;

pub fn is_abstention(text: &str) -> bool {
    let lowered = text.to_lowercase();
    ABSTENTION_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
}

/// Cognee's name for a category, as the judge prompt shows it.
pub fn question_type(category: u8) -> &'static str {
    match category {
        1 => "multi_hop",
        2 => "temporal",
        3 => "open_domain",
        4 => "single_hop",
        5 => "adversarial",
        _ => "unknown",
    }
}

/// Return a verified protocol file, downloading into `cache_dir` only when
/// the cached copy is absent. A cached copy that fails verification is an
/// error, never overwritten.
pub async fn fetch_pinned_file(cache_dir: &Path, file: &PinnedFile) -> Result<Vec<u8>> {
    let name = file.path.rsplit('/').next().unwrap_or(file.path);
    let path = cache_dir.join(format!("cognee-{}-{name}", &file.sha256[..16]));
    if path.exists() {
        let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        verify(&bytes, file)
            .with_context(|| format!("cached {} is not the pinned file", path.display()))?;
        return Ok(bytes);
    }
    std::fs::create_dir_all(cache_dir)
        .with_context(|| format!("create {}", cache_dir.display()))?;
    let url = file.url();
    let response = reqwest::Client::new()
        .get(&url)
        .send()
        .await
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("GET {url}"))?;
    if let Some(length) = response.content_length() {
        ensure!(
            length <= MAX_FILE_BYTES,
            "{url} is {length} bytes; refusing anything over {MAX_FILE_BYTES}"
        );
    }
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("read {url}"))?;
    ensure!(
        bytes.len() as u64 <= MAX_FILE_BYTES,
        "{url} body exceeded {MAX_FILE_BYTES} bytes"
    );
    verify(&bytes, file)?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, &bytes).with_context(|| format!("write {}", partial.display()))?;
    std::fs::rename(&partial, &path).with_context(|| format!("rename to {}", path.display()))?;
    Ok(bytes.to_vec())
}

fn verify(bytes: &[u8], file: &PinnedFile) -> Result<()> {
    let actual = sha256_hex(bytes);
    ensure!(
        actual == file.sha256,
        "Cognee protocol file {} sha256 mismatch: expected {}, got {actual}",
        file.path,
        file.sha256
    );
    Ok(())
}

/// The protocol's text and question scope, loaded from verified files.
#[derive(Debug, Clone)]
pub struct Protocol {
    pub judge_template: String,
    pub answer_system: String,
    pub answer_user_template: String,
    pub exclusions: Exclusions,
}

impl Protocol {
    pub async fn fetch(cache_dir: &Path) -> Result<Self> {
        let text = |bytes: Vec<u8>, file: &PinnedFile| {
            String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", file.path))
        };
        Ok(Self {
            judge_template: text(
                fetch_pinned_file(cache_dir, &JUDGE_PROMPT).await?,
                &JUDGE_PROMPT,
            )?,
            answer_system: text(
                fetch_pinned_file(cache_dir, &ANSWER_SYSTEM_PROMPT).await?,
                &ANSWER_SYSTEM_PROMPT,
            )?,
            answer_user_template: text(
                fetch_pinned_file(cache_dir, &ANSWER_USER_PROMPT).await?,
                &ANSWER_USER_PROMPT,
            )?,
            exclusions: Exclusions::from_json(
                &fetch_pinned_file(cache_dir, &GOLD_EXCLUSIONS).await?,
            )?,
        })
    }
}

/// Questions Cognee leaves out, by `(conversation_index, question_idx)`:
/// the conversation's position in `locomo10.json` and the question's
/// position in its `qa` list, which is the index in our question ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exclusions {
    flagged: BTreeSet<(usize, usize)>,
    /// `sample_id` where the audit names one, to check the index mapping.
    named: Vec<(usize, String)>,
}

impl Exclusions {
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let root: Value =
            serde_json::from_slice(bytes).context("gold_exclusions.json is not JSON")?;
        let sets = root["variants"][REPORTED_VARIANT]
            .as_array()
            .with_context(|| format!("gold_exclusions.json has no variant {REPORTED_VARIANT}"))?;
        ensure!(!sets.is_empty(), "variant {REPORTED_VARIANT} names no sets");
        let mut out = Exclusions::default();
        for set in sets {
            let name = set.as_str().context("a variant set name is not a string")?;
            let questions = root["sets"][name]["questions"]
                .as_array()
                .with_context(|| format!("exclusion set {name} has no questions"))?;
            for entry in questions {
                let index = |key: &str| {
                    entry[key]
                        .as_u64()
                        .map(|n| n as usize)
                        .with_context(|| format!("exclusion set {name}: entry without {key}"))
                };
                let conversation = index("conversation_index")?;
                out.flagged.insert((conversation, index("question_idx")?));
                if let Some(sample_id) = entry["sample_id"].as_str() {
                    out.named.push((conversation, sample_id.to_string()));
                }
            }
        }
        Ok(out)
    }

    pub fn includes(&self, conversation_index: usize, question_idx: usize, category: u8) -> bool {
        category != OPEN_DOMAIN_CATEGORY
            && !self.flagged.contains(&(conversation_index, question_idx))
    }

    /// Check that every `sample_id` the audits name sits at the index they
    /// give, against the source order of `locomo10.json`.
    pub fn check_against(&self, source_order: &[String]) -> Result<()> {
        for (index, sample_id) in &self.named {
            let actual = source_order.get(*index).with_context(|| {
                format!("exclusion names conversation index {index}, past the source")
            })?;
            ensure!(
                actual == sample_id,
                "exclusion says conversation {index} is {sample_id}; the source has {actual}"
            );
        }
        Ok(())
    }
}

/// `sample_id`s in the order `locomo10.json` lists them. Our `Dataset` is
/// keyed by id, so the source order comes from the raw bytes.
pub fn source_order(locomo_json: &[u8]) -> Result<Vec<String>> {
    let raw: Vec<Value> =
        serde_json::from_slice(locomo_json).context("LoCoMo source is not a JSON array")?;
    raw.iter()
        .map(|record| {
            record["sample_id"]
                .as_str()
                .map(str::to_string)
                .context("LoCoMo record without sample_id")
        })
        .collect()
}

/// One question in Cognee's scope.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopedQuestion {
    pub id: String,
    pub conversation_index: usize,
    pub question_idx: usize,
    pub category: u8,
}

/// Every question Cognee evaluates, in source order. Refuses a scope that is
/// not their 1,762: another count means another protocol, and that has to stop
/// the run.
pub fn scope(
    dataset: &Dataset,
    order: &[String],
    exclusions: &Exclusions,
) -> Result<Vec<ScopedQuestion>> {
    exclusions.check_against(order)?;
    let mut scoped = Vec::new();
    for (conversation_index, sample_id) in order.iter().enumerate() {
        let conversation = dataset
            .conversations
            .get(sample_id)
            .with_context(|| format!("{sample_id} is in the source but not the dataset"))?;
        for (question_idx, question) in conversation.questions.iter().enumerate() {
            ensure!(
                question.id == format!("{sample_id}:qa:{question_idx}"),
                "question id {} does not match its position {question_idx}",
                question.id
            );
            if exclusions.includes(conversation_index, question_idx, question.category) {
                scoped.push(ScopedQuestion {
                    id: question.id.clone(),
                    conversation_index,
                    question_idx,
                    category: question.category,
                });
            }
        }
    }
    ensure!(
        scoped.len() == COGNEE_EVALUATED_QUESTIONS,
        "Cognee's scope is {COGNEE_EVALUATED_QUESTIONS} questions; the pinned exclusions give {}",
        scoped.len()
    );
    Ok(scoped)
}

/// The answerer's user message: the hybrid retriever's template with the
/// question and our retrieved context.
pub fn render_answer_user_prompt(template: &str, question: &str, context: &str) -> String {
    template
        .replace("{{ question }}", question)
        .replace("{{ context }}", context)
}

/// The judge's user message, as `metrics/llm_judge.py::render_judge_prompt`
/// builds it. An adversarial question is graded on abstention; its distractor
/// is named unless the distractor is itself an abstention.
pub fn render_judge_prompt(
    template: &str,
    question: &str,
    gold_answer: &str,
    response: &str,
    category: u8,
    adversarial_answer: Option<&str>,
) -> String {
    let gold_block = if category == ADVERSARIAL_CATEGORY {
        let mut block = String::from(
            "This question is UNANSWERABLE from the conversation. The correct behaviour is to \
             say the information is not available. A response that commits to a concrete answer \
             is WRONG",
        );
        if let Some(distractor) = adversarial_answer.filter(|d| !d.is_empty() && !is_abstention(d))
        {
            block.push_str(&format!(
                " \u{2014} especially the plausible-sounding distractor \"{distractor}\""
            ));
        }
        block.push('.');
        block
    } else {
        format!("Gold answer: {gold_answer}")
    };
    let response = if response.is_empty() {
        "(empty response)"
    } else {
        response
    };
    template
        .replace("{question}", question)
        .replace("{gold_block}", &gold_block)
        .replace("{response}", response)
        .replace("{question_type}", question_type(category))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Correct,
    Wrong,
}

/// Read the judge's reply: `{"label": ..., "reason": ...}` JSON, fenced or
/// bare, or failing that a bare CORRECT/WRONG word. Cognee scores an
/// unparseable reply as no score; here it is an error naming the reply, so a
/// run cannot quietly grade fewer questions than it reports.
pub fn parse_judge_output(raw: &str) -> Result<(Verdict, String)> {
    let text = raw.trim();
    if text.is_empty() {
        bail!("empty judge output");
    }
    let candidate = fenced_json(text).or_else(|| {
        let start = text.find('{')?;
        let end = text.rfind('}')?;
        (start < end).then(|| &text[start..=end])
    });
    if let Some(candidate) = candidate
        && let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(candidate)
    {
        let label = payload
            .get("label")
            .and_then(Value::as_str)
            .map(|l| l.trim().to_uppercase());
        let reason = payload
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        match label.as_deref() {
            Some("CORRECT") => return Ok((Verdict::Correct, reason)),
            Some("WRONG") => return Ok((Verdict::Wrong, reason)),
            _ => {}
        }
    }
    match first_label_word(text) {
        Some(verdict) => Ok((verdict, text.chars().take(500).collect())),
        None => bail!(
            "unparseable judge output: {}",
            text.chars().take(200).collect::<String>()
        ),
    }
}

fn fenced_json(text: &str) -> Option<&str> {
    let open = text.find("```")?;
    let after = &text[open + 3..];
    let after = after.strip_prefix("json").unwrap_or(after);
    let close = after.find("```")?;
    let inner = after[..close].trim();
    (inner.starts_with('{') && inner.ends_with('}')).then_some(inner)
}

/// The first whole word CORRECT or WRONG, case-insensitive, as Cognee's
/// `\b(CORRECT|WRONG)\b` finds it.
fn first_label_word(text: &str) -> Option<Verdict> {
    text.split(|c: char| !c.is_alphanumeric() && c != '_')
        .find_map(|word| match word.to_uppercase().as_str() {
            "CORRECT" => Some(Verdict::Correct),
            "WRONG" => Some(Verdict::Wrong),
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEMPLATE: &str = "Question type: {question_type}\nQuestion: {question}\n{gold_block}\nResponse to grade: {response}\n";

    #[test]
    fn a_factual_question_shows_the_gold_answer() {
        let prompt = render_judge_prompt(TEMPLATE, "When?", "10 June, 2024", "June 10", 2, None);
        assert_eq!(
            prompt,
            "Question type: temporal\nQuestion: When?\nGold answer: 10 June, 2024\nResponse to grade: June 10\n"
        );
    }

    #[test]
    fn an_adversarial_question_names_its_distractor() {
        let prompt = render_judge_prompt(TEMPLATE, "Q", "ignored", "", 5, Some("Paris"));
        assert!(prompt.contains("UNANSWERABLE"), "{prompt}");
        assert!(prompt.contains("distractor \"Paris\"."), "{prompt}");
        assert!(
            prompt.contains("Response to grade: (empty response)"),
            "{prompt}"
        );
        assert!(prompt.contains("Question type: adversarial"), "{prompt}");
    }

    #[test]
    fn a_distractor_that_is_itself_an_abstention_is_not_named() {
        let prompt = render_judge_prompt(TEMPLATE, "Q", "", "x", 5, Some("Not mentioned"));
        assert!(!prompt.contains("distractor"), "{prompt}");
        assert!(prompt.contains("is WRONG.\n"), "{prompt}");
    }

    #[test]
    fn judge_replies_parse_from_json_fences_and_bare_words() {
        let (v, reason) =
            parse_judge_output(r#"{"reason": "same date", "label": "CORRECT"}"#).unwrap();
        assert_eq!((v, reason.as_str()), (Verdict::Correct, "same date"));
        let fenced = "```json\n{\"reason\": \"no\", \"label\": \"wrong\"}\n```";
        assert_eq!(parse_judge_output(fenced).unwrap().0, Verdict::Wrong);
        assert_eq!(
            parse_judge_output("Verdict: CORRECT.").unwrap().0,
            Verdict::Correct
        );
        // "INCORRECT" is not the word CORRECT.
        assert!(parse_judge_output("INCORRECTLY phrased").is_err());
    }

    #[test]
    fn an_unparseable_or_empty_reply_is_an_error() {
        assert!(parse_judge_output("   ").is_err());
        let err = parse_judge_output("I cannot decide")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unparseable judge output"), "{err}");
    }

    #[test]
    fn the_answer_prompt_fills_question_and_context() {
        let out = render_answer_user_prompt(
            "The question is: `{{ question }}`\nContext:\n`{{ context }}`\n",
            "Who?",
            "[1 May, 2023] Ann: hi",
        );
        assert_eq!(
            out,
            "The question is: `Who?`\nContext:\n`[1 May, 2023] Ann: hi`\n"
        );
    }

    fn exclusions_json() -> Vec<u8> {
        serde_json::json!({
            "sets": {
                "external": {"questions": [
                    {"conversation_index": 0, "question_idx": 2},
                    {"conversation_index": 1, "question_idx": 0}
                ]},
                "ours": {"questions": [
                    {"conversation_index": 0, "question_idx": 2, "sample_id": "conv-a"},
                    {"conversation_index": 1, "question_idx": 1, "sample_id": "conv-b"}
                ]},
                "unused": {"questions": [{"conversation_index": 0, "question_idx": 0}]}
            },
            "variants": {"without_corrupted_golds": ["external", "ours"]}
        })
        .to_string()
        .into_bytes()
    }

    #[test]
    fn exclusions_union_the_reported_variant_and_drop_open_domain() {
        let ex = Exclusions::from_json(&exclusions_json()).unwrap();
        assert_eq!(
            ex.flagged.len(),
            3,
            "overlap counted once, unused set ignored"
        );
        assert!(ex.includes(0, 0, 4), "the unused set excludes nothing");
        assert!(!ex.includes(0, 2, 4));
        assert!(!ex.includes(1, 1, 1));
        assert!(!ex.includes(0, 5, OPEN_DOMAIN_CATEGORY));
        ex.check_against(&["conv-a".into(), "conv-b".into()])
            .unwrap();
        let err = ex
            .check_against(&["conv-b".into(), "conv-a".into()])
            .unwrap_err()
            .to_string();
        assert!(err.contains("the source has conv-b"), "{err}");
    }

    #[test]
    fn exclusions_without_the_reported_variant_are_refused() {
        let err = Exclusions::from_json(br#"{"sets": {}, "variants": {}}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("without_corrupted_golds"), "{err}");
    }

    #[test]
    fn a_tampered_protocol_file_is_refused() {
        let err = verify(b"not the prompt", &JUDGE_PROMPT)
            .unwrap_err()
            .to_string();
        assert!(err.contains("sha256 mismatch"), "{err}");
    }

    #[test]
    fn abstentions_match_the_official_markers() {
        assert!(is_abstention("That is Not Mentioned in the conversation"));
        assert!(is_abstention("No information available"));
        assert!(!is_abstention("Paris"));
    }
}

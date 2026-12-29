//! Judged-accuracy track: answer one question from retrieved context, then
//! grade the answer in a separate call, both with Cognee's prompts
//! ([`super::cognee`]).
//!
//! The answerer and the judge are separate clients with their own config, so
//! the model that answers never grades itself. A model that cannot be reached
//! is an error naming the role; there is no fallback model and no default
//! verdict.

use std::time::Instant;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cognee::{
    JUDGE_SYSTEM, Protocol, Verdict, parse_judge_output, render_answer_user_prompt,
    render_judge_prompt,
};
use crate::llm::LlmClient;

/// One question to answer and grade.
#[derive(Debug, Clone)]
pub struct JudgedQuestion<'a> {
    pub id: &'a str,
    pub category: u8,
    pub question: &'a str,
    /// The gold answer; ignored for adversarial questions, which are graded
    /// on abstention.
    pub gold: &'a str,
    pub adversarial_answer: Option<&'a str>,
}

/// One graded answer, written one per line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgedRow {
    pub id: String,
    pub category: u8,
    pub answer: String,
    pub correct: bool,
    pub judge_reason: String,
    pub answer_seconds: f64,
    pub judge_seconds: f64,
}

/// Keep only the additional evidence on a source turn, identified by its dialogue ID.
pub fn reader_notes(hits: &[Value], k: usize) -> std::collections::BTreeMap<String, String> {
    hits.iter()
        .take(k)
        .filter_map(|h| {
            let v: Value = serde_json::from_str(h["content"].as_str()?).ok()?;
            let id = v["id"].as_str()?;
            let hint: Value = serde_json::from_str(h["hint"].as_str()?).ok()?;
            let rendered = hint["reader_line"].as_str()?;
            let prefix = format!(
                "[{}] {}: {}",
                v["timestamp"].as_str()?,
                v["speaker"].as_str()?,
                v["content"].as_str()?
            );
            let extra = rendered.strip_prefix(&prefix)?;
            if !extra.starts_with(" [") {
                return None;
            }
            Some((id.to_string(), extra.to_owned()))
        })
        .collect()
}

/// Answer `question` from `context` and grade the answer.
pub async fn answer_and_judge(
    protocol: &Protocol,
    answerer: &LlmClient,
    judge: &LlmClient,
    question: &JudgedQuestion<'_>,
    context: &str,
) -> Result<JudgedRow> {
    let user =
        render_answer_user_prompt(&protocol.answer_user_template, question.question, context);
    let started = Instant::now();
    let answer = answerer
        .generate(&protocol.answer_system, &user)
        .await
        .with_context(|| {
            format!(
                "{}: answer model {} unavailable",
                question.id,
                answerer.config().model
            )
        })?;
    let answer_seconds = started.elapsed().as_secs_f64();
    grade_answer(protocol, judge, question, &answer, answer_seconds).await
}

/// Grade an existing answer without providing its original verdict to the judge.
pub async fn grade_answer(
    protocol: &Protocol,
    judge: &LlmClient,
    question: &JudgedQuestion<'_>,
    answer: &str,
    answer_seconds: f64,
) -> Result<JudgedRow> {
    let prompt = render_judge_prompt(
        &protocol.judge_template,
        question.question,
        question.gold,
        answer.trim(),
        question.category,
        question.adversarial_answer,
    );
    let started = Instant::now();
    let raw = judge
        .generate(JUDGE_SYSTEM, &prompt)
        .await
        .with_context(|| {
            format!(
                "{}: judge model {} unavailable",
                question.id,
                judge.config().model
            )
        })?;
    let judge_seconds = started.elapsed().as_secs_f64();
    let (verdict, judge_reason) =
        parse_judge_output(&raw).with_context(|| format!("{}: judge reply", question.id))?;
    Ok(JudgedRow {
        id: question.id.to_string(),
        category: question.category,
        answer: answer.trim().to_string(),
        correct: verdict == Verdict::Correct,
        judge_reason,
        answer_seconds,
        judge_seconds,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::LlmConfig;
    use crate::locomo::cognee::Exclusions;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;

    fn protocol() -> Protocol {
        Protocol {
            judge_template: "Q: {question}\n{gold_block}\nR: {response}\nT: {question_type}".into(),
            answer_system: "ANSWER SYSTEM".into(),
            answer_user_template: "The question is: `{{ question }}`\nContext:\n`{{ context }}`\n"
                .into(),
            exclusions: Exclusions::default(),
        }
    }

    /// An OpenAI-compatible fixture that answers each request in turn and
    /// records what it was sent.
    fn fixture(replies: Vec<String>) -> (String, Arc<Mutex<Vec<String>>>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 65536];
                let n = stream.read(&mut buf).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let body =
                    serde_json::json!({"choices": [{"message": {"content": reply}}]}).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        (format!("http://{addr}"), seen, handle)
    }

    fn client(base_url: String, model: &str) -> LlmClient {
        LlmClient::new(LlmConfig {
            provider: "openai_compatible".into(),
            base_url,
            model: model.into(),
            ..LlmConfig::default()
        })
        .unwrap()
    }

    #[tokio::test]
    async fn the_answer_is_graded_by_a_separate_judge_call() {
        let (answer_url, answer_seen, a) = fixture(vec!["10 June, 2024".into()]);
        let (judge_url, judge_seen, j) =
            fixture(vec![r#"{"reason": "same day", "label": "CORRECT"}"#.into()]);
        let question = JudgedQuestion {
            id: "conv-x:qa:0",
            category: 2,
            question: "When did Adelaide go?",
            gold: "10 June 2024",
            adversarial_answer: None,
        };
        let row = answer_and_judge(
            &protocol(),
            &client(answer_url, "answerer"),
            &client(judge_url, "judge"),
            &question,
            "[2:05 pm on 11 June, 2024] Adelaide: I went yesterday",
        )
        .await
        .unwrap();
        a.join().unwrap();
        j.join().unwrap();

        assert!(row.correct);
        assert_eq!(row.answer, "10 June, 2024");
        assert_eq!(row.judge_reason, "same day");
        let answer_request = &answer_seen.lock().unwrap()[0];
        assert!(answer_request.contains("ANSWER SYSTEM"), "{answer_request}");
        assert!(
            answer_request.contains("Adelaide: I went yesterday"),
            "{answer_request}"
        );
        let judge_request = &judge_seen.lock().unwrap()[0];
        assert!(
            judge_request.contains("strict but fair grader"),
            "{judge_request}"
        );
        assert!(
            judge_request.contains("Gold answer: 10 June 2024"),
            "{judge_request}"
        );
        assert!(
            judge_request.contains("R: 10 June, 2024"),
            "{judge_request}"
        );
    }

    #[tokio::test]
    async fn an_unreachable_judge_is_an_error_naming_the_role() {
        let (answer_url, _, a) = fixture(vec!["Paris".into()]);
        // Nothing listens here once the listener is dropped.
        let dead = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let question = JudgedQuestion {
            id: "conv-x:qa:9",
            category: 5,
            question: "Where?",
            gold: "",
            adversarial_answer: Some("Paris"),
        };
        let err = answer_and_judge(
            &protocol(),
            &client(answer_url, "answerer"),
            &client(dead, "a-judge"),
            &question,
            "",
        )
        .await
        .unwrap_err();
        a.join().unwrap();
        let message = format!("{err:#}");
        assert!(
            message.contains("judge model a-judge unavailable"),
            "{message}"
        );
    }

    #[test]
    fn reader_notes_require_matching_source_and_cutoff() {
        use serde_json::json;
        let hit = json!({"content":json!({"id":"d:1","speaker":"A","timestamp":"May","content":"Hello"}).to_string(),"hint":json!({"reader_line":"[May] A: Hello [Automatic image caption: cat]"}).to_string()});
        assert_eq!(
            reader_notes(std::slice::from_ref(&hit), 1)["d:1"],
            " [Automatic image caption: cat]"
        );
        assert!(reader_notes(std::slice::from_ref(&hit), 0).is_empty());
        let mut bad = hit;
        bad["hint"] = json!(json!({"reader_line":"[May] B: Hello [false]"}).to_string());
        assert!(reader_notes(&[bad], 1).is_empty());
    }
}

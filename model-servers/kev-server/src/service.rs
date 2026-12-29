//! `POST /v1/systemone`: requests, limits and replies.
use anyhow::Result;
use model_engine::Error;
use model_engine::kev::{Kev, Options};
use model_http::{Failure, Identity, Loaded, Service};
use serde::de::{Error as _, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Instant;

/// More than fits the model in most languages. The engine counts the tokens.
const STATE_BYTES: usize = 128 << 10;
const INSTRUCTIONS_BYTES: usize = 8 << 10;
const KEY_BYTES: usize = 256;

/// A field this server does not know is an error: ignoring an option would
/// answer a different question than the one asked.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    model: Option<String>,
    /// A string goes to the model as it is. Other JSON is written out as text.
    state: Value,
    #[serde(deserialize_with = "distinct")]
    questions: BTreeMap<String, Question>,
}

/// `noul` is Kev's name for a yes/no question.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Question {
    Noul { instructions: String },
}

/// Read the questions and refuse a key that is there twice. By default the last
/// one wins, and the other question would get no answer.
fn distinct<'de, D>(questions: D) -> Result<BTreeMap<String, Question>, D::Error>
where
    D: Deserializer<'de>,
{
    struct Distinct;

    impl<'de> Visitor<'de> for Distinct {
        type Value = BTreeMap<String, Question>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object with questions")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut questions = BTreeMap::new();
            while let Some((key, question)) = map.next_entry::<String, _>()? {
                if questions.contains_key(&key) {
                    return Err(A::Error::custom(format!("questions holds {key:?} twice")));
                }
                questions.insert(key, question);
            }
            Ok(questions)
        }
    }

    questions.deserialize_map(Distinct)
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Answer {
    /// The probability of "yes".
    Noul { noul: f64 },
}

#[derive(Debug, Serialize)]
struct Usage {
    input_tokens: usize,
}

/// One answer for each question, under the question's key.
#[derive(Debug, Serialize)]
pub struct Reply {
    model: String,
    answers: BTreeMap<String, Answer>,
    usage: Usage,
    latency_ms: u64,
}

/// The decision service for one export.
pub struct Decider {
    name: String,
    dir: PathBuf,
    options: Options,
}

impl Decider {
    /// `name` is what callers send as `model`.
    pub fn new(name: String, dir: PathBuf, options: Options) -> Self {
        Self { name, dir, options }
    }
}

impl Service for Decider {
    const PATH: &'static str = "/v1/systemone";
    // The longest state with every character escaped, and usual questions.
    const BODY_BYTES: usize = 1 << 20;
    type Request = Request;
    type Reply = Reply;
    type Model = Kev;

    fn name(&self) -> &str {
        &self.name
    }

    fn load(&self) -> Result<Loaded<Kev>> {
        let model = Kev::load(&self.dir, self.options)?;
        let identity = Identity {
            backend: model.backend().into(),
            revision: format!("sha256:{}", Kev::revision()),
        };
        Ok(Loaded { model, identity })
    }

    fn requested(request: &Request) -> Option<&str> {
        request.model.as_deref()
    }

    fn check(&self, request: &Request) -> Result<(), Failure> {
        check(request)
    }

    fn infer(&self, kev: &mut Kev, request: Request) -> Result<Reply, Failure> {
        let start = Instant::now();
        let (keys, questions): (Vec<_>, Vec<_>) = request
            .questions
            .into_iter()
            .map(|(key, Question::Noul { instructions })| (key, Value::from(instructions)))
            .unzip();
        let asked: Vec<_> = questions.iter().collect();
        let decisions = kev.decide(&request.state, &asked).map_err(failure)?;
        Ok(Reply {
            model: self.name.clone(),
            answers: answers(keys, &decisions.probabilities)?,
            usage: Usage {
                input_tokens: decisions.input_tokens,
            },
            latency_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
        })
    }
}

fn failure(error: Error) -> Failure {
    match error {
        Error::Invalid(message) => Failure::invalid(message),
        Error::TooLong { .. } => Failure::too_large(error.to_string()),
        Error::Model(detail) => Failure::model("Kev failed", format!("{detail:#}")),
    }
}

/// A score outside 0 to 1 is a failure of the model and not an answer.
fn answers(keys: Vec<String>, scores: &[f64]) -> Result<BTreeMap<String, Answer>, Failure> {
    if keys.len() != scores.len() || !scores.iter().all(|p| (0.0..=1.0).contains(p)) {
        let detail = "a question has no probability";
        return Err(Failure::model("Kev gave no usable score", detail));
    }
    let noul = |&noul: &f64| Answer::Noul { noul };
    Ok(keys.into_iter().zip(scores.iter().map(noul)).collect())
}

fn check(request: &Request) -> Result<(), Failure> {
    let state = match &request.state {
        Value::Null => 0,
        Value::String(text) if text.trim().is_empty() => 0,
        Value::String(text) => text.len(),
        json => json.to_string().len(),
    };
    if state == 0 {
        return Err(Failure::invalid("state is empty"));
    }
    limit("state", state, STATE_BYTES)?;
    if request.questions.is_empty() {
        return Err(Failure::invalid("questions is empty"));
    }
    let count = request.questions.len();
    if count > Kev::MAX_QUESTIONS {
        let limit = Kev::MAX_QUESTIONS;
        let message = format!("{count} questions and the limit is {limit}");
        return Err(Failure::too_large(message));
    }
    for (key, Question::Noul { instructions }) in &request.questions {
        limit("a question's key", key.len(), KEY_BYTES)?;
        if instructions.trim().is_empty() {
            return Err(Failure::invalid(format!("{key:?} has empty instructions")));
        }
        limit("instructions", instructions.len(), INSTRUCTIONS_BYTES)?;
    }
    Ok(())
}

fn limit(what: &str, bytes: usize, limit: usize) -> Result<(), Failure> {
    if bytes > limit {
        let message = format!("{what} is {bytes} bytes and the limit is {limit}");
        return Err(Failure::too_large(message));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(body: Value) -> u16 {
        let request: Request = serde_json::from_value(body).unwrap();
        check(&request).map_or_else(|failure| failure.status().as_u16(), |()| 200)
    }

    fn ask(state: Value, instructions: &str) -> Value {
        json!({"state": state, "questions": {"q": {"type": "noul", "instructions": instructions}}})
    }

    #[test]
    fn text_and_json_states_pass() {
        assert_eq!(status(ask(json!("It rains."), "Rain?")), 200);
        assert_eq!(status(ask(json!({"passage": "It rains."}), "Rain?")), 200);
    }

    #[test]
    fn requests_that_cannot_be_answered_are_invalid() {
        for body in [
            ask(Value::Null, "Rain?"),
            ask(json!(" \n"), "Rain?"),
            ask(json!("It rains."), " "),
            json!({"state": "It rains.", "questions": {}}),
        ] {
            assert_eq!(status(body.clone()), 400, "{body}");
        }
    }

    #[test]
    fn requests_over_a_limit_are_too_large() {
        let question = json!({"type": "noul", "instructions": "Rain?"});
        let many: BTreeMap<_, _> = (0..=Kev::MAX_QUESTIONS)
            .map(|i| (i.to_string(), &question))
            .collect();
        for body in [
            ask(json!("x".repeat(STATE_BYTES + 1)), "Rain?"),
            ask(json!({"x": "x".repeat(STATE_BYTES)}), "Rain?"),
            ask(json!("x"), &"x".repeat(INSTRUCTIONS_BYTES + 1)),
            json!({"state": "x", "questions": many}),
            json!({"state": "x", "questions": {"k".repeat(KEY_BYTES + 1): question}}),
        ] {
            assert_eq!(status(body), 413);
        }
    }

    #[test]
    fn other_question_types_and_unknown_fields_are_refused() {
        for body in [
            json!({"state": "x", "questions": {"q": {"type": "choice", "instructions": "x"}}}),
            json!({"state": "x", "questions": {"q": {"type": "noul", "criteria": ["x"]}}}),
            json!({"state": "x", "questions": {"q": {"instructions": "x"}}}),
            json!({"questions": {"q": {"type": "noul", "instructions": "x"}}}),
            json!({"state": "x", "truncate": true, "questions": {}}),
        ] {
            assert!(serde_json::from_value::<Request>(body).is_err());
        }
    }

    #[test]
    fn a_question_key_that_is_there_twice_is_refused() {
        let question = r#"{"type": "noul", "instructions": "Rain?"}"#;
        let body = |a, b| {
            format!(r#"{{"state": "x", "questions": {{"{a}": {question}, "{b}": {question}}}}}"#)
        };
        let two: Request = serde_json::from_str(&body("a", "b")).unwrap();
        assert_eq!(two.questions.len(), 2);
        let error = serde_json::from_str::<Request>(&body("a", "a")).unwrap_err();
        assert!(error.to_string().contains(r#""a" twice"#), "{error}");
    }

    #[test]
    fn answers_carry_the_question_type() {
        let answers = answers(vec!["a".into(), "b".into()], &[0.25, 1.0]).unwrap();
        let expected =
            json!({"a": {"type": "noul", "noul": 0.25}, "b": {"type": "noul", "noul": 1.0}});
        assert_eq!(serde_json::to_value(answers).unwrap(), expected);
    }

    #[test]
    fn a_missing_or_impossible_score_is_an_error() {
        for scores in [&[][..], &[f64::NAN], &[1.5]] {
            let failure = answers(vec!["q".into()], scores).unwrap_err();
            assert_eq!(failure.status(), 500);
        }
    }

    #[test]
    fn engine_errors_keep_their_meaning() {
        let long = Error::TooLong {
            what: "the state",
            tokens: 9,
            limit: 8,
        };
        assert_eq!(failure(long).status(), 413);
        assert_eq!(failure(Error::Invalid("no".into())).status(), 400);
        assert_eq!(failure(anyhow::anyhow!("no device").into()).status(), 500);
    }
}

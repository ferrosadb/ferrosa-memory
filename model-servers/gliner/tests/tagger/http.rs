//! `POST /v1/ner` with a scripted model in place of GLiNER.
use crate::lexicon;
use anyhow::Result;
use gliner_server::engine::{Found, Model};
use gliner_server::extract::{Mention, Range, Relation};
use gliner_server::files::Export;
use gliner_server::service::Extractor;
use gliner_server::tagger::{ACTION, Tagger};
use model_http::{Config, Failure, Server};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Finds "Kim owns bike" whenever `owns` is asked for. It leaves out what
/// follows "unread: ".
struct Scripted;

impl Model for Scripted {
    fn mentions(
        &mut self,
        text: &str,
        _: &[String],
        relations: &[Relation],
    ) -> Result<Found, Failure> {
        let end = text.len();
        let skipped = text.find("unread: ").map(|start| Range { start, end });
        let unread: Vec<_> = skipped.into_iter().collect();
        if !unread.is_empty() || !relations.iter().any(|r| r.name == "owns") {
            let mentions = Vec::new();
            return Ok(Found { mentions, unread });
        }
        let mention = |role: &str, word: &str| {
            let start = text.find(word)?;
            Some(Mention {
                task: "owns".into(),
                field: role.into(),
                slot: 0,
                text: word.into(),
                score: 0.75,
                start,
                end: start + word.len(),
            })
        };
        let found = [mention("head", "Kim"), mention("tail", "bike")];
        let mentions = found.into_iter().flatten().collect();
        Ok(Found { mentions, unread })
    }
}

/// Files that stand in for an export. Only their checksums are looked at.
fn export(dir: &Path) -> Export {
    let mut list = String::new();
    for name in [
        "encoder_fp16.onnx",
        "classifier_fp16.onnx",
        "count_lstm_fixed_fp16.onnx",
        "count_pred_argmax_fp16.onnx",
        "schema_gather_fp16.onnx",
        "scorer_fp16.onnx",
        "span_rep_fp16.onnx",
        "token_gather_fp16.onnx",
        "tokenizer.json",
    ] {
        std::fs::write(dir.join(name), name).unwrap();
        let sum = Sha256::digest(name);
        let sum: String = sum.iter().map(|byte| format!("{byte:02x}")).collect();
        list += &format!("{sum}  {name}\n");
    }
    let sums = dir.join("SHA256SUMS");
    std::fs::write(&sums, list).unwrap();
    Export::find(dir, Some(&sums)).unwrap()
}

struct Running {
    url: String,
    stop: oneshot::Sender<()>,
    server: JoinHandle<Result<()>>,
    _files: tempfile::TempDir,
}

impl Running {
    async fn start(tagger: Option<Tagger>) -> Self {
        let files = tempfile::tempdir().unwrap();
        let service = Extractor::new(Some("test".into()), export(files.path()), |_| Ok(Scripted));
        let server = Server::bind(Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            token: None,
            queue: 1,
        })
        .await
        .unwrap();
        let url = format!("http://{}", server.address());
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(server.serve(service.with_tagger(tagger), async {
            stopped.await.expect("the test stops the server");
        }));
        let running = Self {
            url,
            stop,
            server,
            _files: files,
        };
        while running.health().await["status"] != "ready" {
            assert!(!running.server.is_finished(), "the model did not load");
        }
        running
    }

    async fn health(&self) -> Value {
        let reply = reqwest::get(format!("{}/healthz", self.url)).await;
        reply.unwrap().json().await.unwrap()
    }

    async fn relations(&self, text: &str, relations: Value) -> Vec<Value> {
        let body = json!({"model": "test", "text": text, "relations": relations});
        let request = reqwest::Client::new().post(format!("{}/v1/ner", self.url));
        let reply = request.json(&body).send().await.unwrap();
        assert_eq!(reply.status(), 200);
        let reply: Value = reply.json().await.unwrap();
        reply["relations"].as_array().unwrap().clone()
    }

    async fn stop(self) {
        self.stop.send(()).unwrap();
        self.server.await.unwrap().unwrap();
    }
}

fn summary(relations: &[Value]) -> Vec<Value> {
    relations
        .iter()
        .map(|r| {
            json!([
                r["name"],
                r["slot"],
                r["role"],
                r["text"],
                r["score"],
                r["source"]
            ])
        })
        .collect()
}

#[tokio::test]
async fn both_sources_answer_one_request() {
    let (file, sha256) = lexicon::file(&lexicon::weights());
    let tagger = Tagger::open(file.path(), &sha256).unwrap();
    let server = Running::start(Some(tagger)).await;
    let revision = server.health().await["revision"].clone();
    assert!(
        revision.as_str().unwrap().ends_with(&format!("+{sha256}")),
        "{revision}"
    );

    let text = "Kim owns the old bike. Zoë owns a boat.";
    let asked = json!([
        {"name": "owns", "roles": ["head", "tail"]},
        {"name": "action", "roles": ACTION},
    ]);
    let found = server.relations(text, asked).await;
    // GLiNER keeps its slot. "boat" is not a word the tagger knows.
    let expected = [
        json!(["owns", 0, "head", "Kim", 0.75, "gliner"]),
        json!(["owns", 0, "tail", "bike", 0.75, "gliner"]),
        json!(["owns", 1, "head", "Kim", 1.0, "tagger"]),
        json!(["owns", 1, "tail", "the old bike", 1.0, "tagger"]),
        json!(["action", 0, ACTION[0], "Kim", 1.0, "tagger"]),
        json!(["action", 0, ACTION[1], "owns", 1.0, "tagger"]),
        json!(["action", 0, ACTION[2], "the old bike", 1.0, "tagger"]),
    ];
    assert_eq!(summary(&found), expected);
    for span in &found {
        let at = |name: &str| usize::try_from(span[name].as_u64().unwrap()).unwrap();
        assert_eq!(text.get(at("start")..at("end")), span["text"].as_str());
    }
    server.stop().await;
}

#[tokio::test]
async fn nothing_is_said_about_text_the_reply_calls_unread() {
    let (file, sha256) = lexicon::file(&lexicon::weights());
    let tagger = Tagger::open(file.path(), &sha256).unwrap();
    let server = Running::start(Some(tagger)).await;
    let asked = json!([{"name": "action", "roles": ACTION}]);
    let read = server
        .relations("note: Kim owns the old bike.", asked.clone())
        .await;
    assert_eq!(read.len(), 3);
    let unread = server.relations("unread: Kim owns the old bike.", asked);
    assert!(unread.await.is_empty());
    server.stop().await;
}

#[tokio::test]
async fn without_weights_only_gliner_answers() {
    let server = Running::start(None).await;
    let revision = server.health().await["revision"].clone();
    assert!(!revision.as_str().unwrap().contains('+'), "{revision}");
    let asked = json!([
        {"name": "owns", "roles": ["head", "tail"]},
        {"name": "action", "roles": ACTION},
    ]);
    let found = server.relations("Kim owns the old bike.", asked).await;
    assert_eq!(found.len(), 2);
    assert!(found.iter().all(|filler| filler["source"] == "gliner"));
    server.stop().await;
}

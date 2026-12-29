//! A fake model whose behavior the request text chooses, and a server for it.
use model_http::{Config, Failure, Identity, Loaded, Server, Service, Token};
use reqwest::{RequestBuilder, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

#[derive(Deserialize)]
pub struct Ask {
    model: Option<String>,
    text: String,
}

/// `load` and a request for `wait` report on `started` and then block until
/// the test sends on their gate.
pub struct Fake {
    started: mpsc::UnboundedSender<&'static str>,
    loading: Mutex<Receiver<anyhow::Result<()>>>,
    waiting: Mutex<Receiver<()>>,
}

fn pass<T>(gate: &Mutex<Receiver<T>>) -> T {
    let gate = gate.lock().expect("one inference thread");
    gate.recv().expect("the test holds the gate")
}

impl Service for Fake {
    const PATH: &'static str = "/v1/fake";
    const BODY_BYTES: usize = 256;
    type Request = Ask;
    type Reply = Value;
    type Model = u32;

    fn name(&self) -> &str {
        "fake"
    }

    fn load(&self) -> anyhow::Result<Loaded<u32>> {
        self.started.send("load").expect("the test is listening");
        pass(&self.loading)?;
        let identity = Identity {
            backend: "cpu".into(),
            revision: "abc".into(),
        };
        Ok(Loaded { model: 0, identity })
    }

    fn requested(request: &Ask) -> Option<&str> {
        request.model.as_deref()
    }

    fn check(&self, request: &Ask) -> Result<(), Failure> {
        if request.text.len() > 100 {
            return Err(Failure::too_large("text is over 100 bytes"));
        }
        Ok(())
    }

    fn infer(&self, calls: &mut u32, request: Ask) -> Result<Value, Failure> {
        *calls += 1;
        let text = request.text.as_str();
        match text.split(' ').next() {
            Some("wait") => {
                self.started.send("wait").expect("the test is listening");
                pass(&self.waiting);
            }
            Some("fail") => return Err(Failure::model("fake outage", text)),
            Some("panic") => panic!("cannot read {text}"),
            Some("invalid") => return Err(Failure::invalid("not that")),
            _ => {}
        }
        Ok(json!({"text": text, "calls": calls}))
    }
}

/// A running server and the gates of its model.
pub struct Running {
    pub url: String,
    pub client: reqwest::Client,
    pub started: mpsc::UnboundedReceiver<&'static str>,
    pub load: Sender<anyhow::Result<()>>,
    pub wait: Sender<()>,
    pub stop: Option<oneshot::Sender<()>>,
    pub server: JoinHandle<anyhow::Result<()>>,
}

impl Running {
    /// Start with the model still loading.
    pub async fn loading(queue: usize, token_file: Option<&Path>) -> Self {
        let (started_tx, started) = mpsc::unbounded_channel();
        let (load, loading) = channel();
        let (wait, waiting) = channel();
        let (stop, stopped) = oneshot::channel();
        let fake = Fake {
            started: started_tx,
            loading: Mutex::new(loading),
            waiting: Mutex::new(waiting),
        };
        let server = Server::bind(Config {
            listen: "127.0.0.1:0".parse().unwrap(),
            token: token_file.map(|path| Token::from_file(path).unwrap()),
            queue,
        })
        .await
        .unwrap();
        let url = format!("http://{}", server.address());
        let server = tokio::spawn(server.serve(fake, async {
            stopped.await.expect("the test stops the server");
        }));
        let mut running = Self {
            url,
            client: reqwest::Client::new(),
            started,
            load,
            wait,
            stop: Some(stop),
            server,
        };
        assert_eq!(running.started.recv().await, Some("load"));
        running
    }

    /// Start and let the model load.
    pub async fn ready(queue: usize, token_file: Option<&Path>) -> Self {
        let running = Self::loading(queue, token_file).await;
        running.finish_loading().await;
        running
    }

    pub async fn finish_loading(&self) {
        self.load.send(Ok(())).unwrap();
        self.until("ready").await;
    }

    /// Ask for the health until it is `status`. Each round is a request, so
    /// this waits on the server and not on a clock.
    pub async fn until(&self, status: &str) {
        for _ in 0..100_000 {
            let Ok(health) = self.client.get(self.path("/healthz")).send().await else {
                assert_eq!(status, "stopping", "the server is gone");
                return;
            };
            if health.json::<Value>().await.unwrap()["status"] == status {
                return;
            }
        }
        panic!("the server never became {status}");
    }

    pub fn path(&self, path: &str) -> String {
        format!("{}{path}", self.url)
    }

    pub fn post(&self, body: Value) -> RequestBuilder {
        self.client.post(self.path("/v1/fake")).json(&body)
    }

    pub async fn ask(&self, text: &str) -> Response {
        self.post(json!({"model": "fake", "text": text}))
            .send()
            .await
            .unwrap()
    }

    /// A request on its own task.
    pub fn spawn(&self, text: &str) -> JoinHandle<Response> {
        let request = self.post(json!({"text": text}));
        tokio::spawn(async { request.send().await.unwrap() })
    }

    pub async fn stop(mut self) -> anyhow::Result<()> {
        self.stop.take().unwrap().send(()).unwrap();
        self.server.await.unwrap()
    }
}

/// Check that a reply is an error with this status and code, never an answer.
pub async fn refused(response: Response, status: u16, code: &str) -> String {
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(
        status == 503,
        response.headers().contains_key("retry-after")
    );
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], code, "{body}");
    assert_eq!(body.as_object().unwrap().len(), 1, "{body}");
    body["error"]["message"].as_str().unwrap().to_owned()
}

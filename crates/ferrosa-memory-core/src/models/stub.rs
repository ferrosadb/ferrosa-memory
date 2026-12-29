//! A loopback HTTP server owned by one test.
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// What the server received.
#[derive(Debug, Clone)]
pub(crate) struct Received {
    pub path: String,
    pub authorization: Option<String>,
    pub bytes: usize,
    pub body: Value,
}

/// How the server answers one request.
pub(crate) enum Answer {
    Json(Value),
    Raw(u16, String),
    /// Keep the connection open and never answer.
    Hang,
}

/// The server stops when this is dropped.
pub(crate) struct Stub {
    pub url: String,
    seen: Arc<Mutex<Vec<Received>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Stub {
    pub async fn start(answer: impl Fn(&Received) -> Answer + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
        let url = format!("http://{}", listener.local_addr().expect("stub address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let answer = Arc::new(answer);
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            while let Ok((socket, _)) = listener.accept().await {
                connections.spawn(serve(socket, answer.clone(), log.clone()));
            }
        });
        Self { url, seen, task }
    }

    /// A server that gives every request the same JSON.
    pub async fn json(reply: Value) -> Self {
        Self::start(move |_| Answer::Json(reply.clone())).await
    }

    /// An address nothing listens on.
    pub async fn closed_port() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        format!("http://{}", listener.local_addr().expect("address"))
    }

    pub fn seen(&self) -> Vec<Received> {
        self.seen.lock().expect("stub log").clone()
    }
}

async fn serve<F: Fn(&Received) -> Answer>(
    mut socket: TcpStream,
    answer: Arc<F>,
    log: Arc<Mutex<Vec<Received>>>,
) {
    let received = read(&mut socket).await.expect("a complete request");
    let reply = answer(&received);
    log.lock().expect("stub log").push(received);
    let (status, body) = match reply {
        Answer::Json(value) => (200, value.to_string()),
        Answer::Raw(status, body) => (status, body),
        Answer::Hang => {
            tokio::time::sleep(Duration::from_secs(600)).await;
            return;
        }
    };
    let head = format!(
        "HTTP/1.1 {status} Stub\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let reply = [head.as_bytes(), body.as_bytes()].concat();
    // A client that stopped reading (size limit, deadline) closes first.
    if let Err(error) = socket.write_all(&reply).await {
        eprintln!("stub client left early: {error}");
    }
}

async fn read(socket: &mut TcpStream) -> std::io::Result<Received> {
    let mut raw = Vec::new();
    let mut buffer = vec![0_u8; 64 << 10];
    loop {
        let count = socket.read(&mut buffer).await?;
        if count == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        raw.extend_from_slice(&buffer[..count]);
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..end]).into_owned();
        let header = |name: &str| {
            head.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
        };
        let length: usize = header("content-length").map_or(0, |v| v.parse().expect("length"));
        if raw.len() < end + 4 + length {
            continue;
        }
        return Ok(Received {
            path: head.split(' ').nth(1).unwrap_or_default().to_owned(),
            authorization: header("authorization"),
            bytes: length,
            body: serde_json::from_slice(&raw[end + 4..end + 4 + length]).unwrap_or_default(),
        });
    }
}

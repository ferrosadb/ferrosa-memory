//! Accepting connections and closing them.
//!
//! A connection carries one request. Everything the caller does for it has a time
//! limit, so one that sends slowly or never reads cannot keep a connection or hold
//! up a stop. One that opens new connections all the time can still take the
//! places of others.
use axum::Router;
use axum::body::Body;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use std::future::Future;
use std::io::{self, ErrorKind};
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tower_service::Service;

/// How long to wait after the system has no room for another connection.
const NO_ROOM: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Connections that may be open. A further one is closed at once.
    pub open: usize,
    /// How long a request line with its headers may take.
    pub header: Duration,
    /// How long a caller may take to receive its reply.
    pub reply: Duration,
    /// How long callers have after a stop to receive a finished reply.
    pub linger: Duration,
}

/// Serve connections until `stop` completes. Then take no more, and return when
/// every request that has arrived has its reply.
pub(crate) async fn serve(
    listener: TcpListener,
    router: Router,
    limits: Limits,
    stop: impl Future<Output = ()>,
) {
    let stopping = Arc::new(watch::Sender::new(false));
    let mut open = JoinSet::new();
    let mut refusing = Refusing::default();
    let mut stop = pin!(stop);
    loop {
        // In this order, so that a closed connection makes room for a new one.
        let accepted = tokio::select! {
            biased;
            () = &mut stop => break,
            Some(ended) = open.join_next() => {
                report(ended);
                refusing.closed(open.len(), limits.open);
                continue;
            }
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok(_) if open.len() >= limits.open => refusing.refuse("too many are open"),
            Ok((stream, _)) => {
                refusing.accepted();
                let stopping = stopping.subscribe();
                open.spawn(connection(stream, router.clone(), limits, stopping));
            }
            Err(error) if is_callers(&error) => {} // It hung up before it was accepted.
            Err(error) => {
                refusing.refuse(&error.to_string());
                tokio::time::sleep(NO_ROOM).await;
            }
        }
    }
    drop(listener);
    stopping.send_replace(true);
    while let Some(ended) = open.join_next().await {
        report(ended);
    }
}

fn is_callers(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::ConnectionRefused | ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset
    )
}

fn report(ended: Result<(), tokio::task::JoinError>) {
    if ended.is_err() {
        tracing::error!("a connection ended in a panic");
    }
}

/// Logs when connections start being refused and when that is over, not every
/// refusal.
#[derive(Default)]
struct Refusing {
    /// Since the first one that was logged.
    refused: u64,
    /// The next one that is accepted ends it.
    ending: bool,
}

impl Refusing {
    fn refuse(&mut self, reason: &str) {
        if self.refused == 0 {
            tracing::warn!(reason, "refusing connections");
        }
        self.refused += 1;
        self.ending = false;
    }

    /// Half of the connections have to close, or one that comes and goes at the
    /// limit would log two lines each time.
    fn closed(&mut self, open: usize, limit: usize) {
        self.ending = open <= limit / 2;
    }

    fn accepted(&mut self) {
        if self.refused > 0 && self.ending {
            tracing::info!(refused = self.refused, "accepting connections again");
            *self = Self::default();
        }
    }
}

/// How far the one request of a connection is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
    Arriving,
    Running,
    Answered,
}

async fn connection(
    stream: TcpStream,
    router: Router,
    limits: Limits,
    mut stopping: watch::Receiver<bool>,
) {
    let progress = &watch::Sender::new(Progress::Arriving);
    let service = service_fn(|request: hyper::Request<_>| {
        progress.send_replace(Progress::Running);
        let answer = router.clone().call(request.map(Body::new));
        async move {
            let answer = answer.await;
            progress.send_replace(Progress::Answered);
            answer
        }
    });
    let mut http = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(limits.header)
            .keep_alive(false)
            .serve_connection(TokioIo::new(stream), service)
    );
    let (mut now, mut then) = (progress.subscribe(), progress.subscribe());
    let not_read = async {
        until(&mut now, |now| *now == Progress::Answered).await;
        tokio::time::sleep(limits.reply).await;
    };
    let ended = tokio::select! {
        ended = &mut http => ended,
        () = not_read => {
            tracing::debug!("a caller did not take its reply in time");
            Ok(())
        }
        () = until(&mut stopping, |stop| *stop) => {
            // This closes a connection that has sent nothing. One that has sent
            // half a request would stay open without the second limit.
            http.as_mut().graceful_shutdown();
            let done = async {
                until(&mut then, |now| *now != Progress::Running).await;
                tokio::time::sleep(limits.linger).await;
            };
            tokio::select! {
                ended = &mut http => ended,
                () = done => Ok(()),
            }
        }
    };
    if let Err(error) = ended {
        // The caller went away, was too slow or did not speak HTTP.
        tracing::debug!(%error, "a connection ended early");
    }
}

/// Wait for a value. A sender that is gone counts as having sent it.
async fn until<T>(value: &mut watch::Receiver<T>, wanted: impl FnMut(&T) -> bool) {
    if value.wait_for(wanted).await.is_err() {
        tracing::debug!("the other side is gone");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::routing::get;
    use std::io::Write;
    use std::net::SocketAddr;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Notify, oneshot};
    use tokio::task::JoinHandle;

    /// Long enough that a test which waits for it fails.
    const NEVER: Duration = Duration::from_secs(3600);
    /// Shorter than the 30 s that hyper allows for a header when it is not told.
    const TEST_ENDS: Duration = Duration::from_secs(20);
    const LIMITS: Limits = Limits {
        open: 4,
        header: NEVER,
        reply: NEVER,
        linger: Duration::from_millis(10),
    };

    struct Running {
        address: SocketAddr,
        stop: oneshot::Sender<()>,
        server: JoinHandle<()>,
        /// `/slow` reports on the first and waits for the second.
        slow: Arc<(Notify, Notify)>,
        /// `/big` sends more than the system buffers, and reports here when the
        /// server has let go of it.
        dropped: Arc<Notify>,
    }

    struct Big(Vec<u8>, Arc<Notify>);

    impl AsRef<[u8]> for Big {
        fn as_ref(&self) -> &[u8] {
            &self.0
        }
    }

    impl Drop for Big {
        fn drop(&mut self) {
            self.1.notify_one();
        }
    }

    impl Running {
        async fn start(limits: Limits) -> Self {
            let slow = Arc::new((Notify::new(), Notify::new()));
            let gates = slow.clone();
            let answer = || async move {
                gates.0.notify_one();
                gates.1.notified().await;
                "slow"
            };
            let dropped = Arc::new(Notify::new());
            let reports = dropped.clone();
            let big = || async { Bytes::from_owner(Big(vec![b'x'; 64 << 20], reports)) };
            let router = Router::new()
                .route("/", get(|| async { "fast" }))
                .route("/big", get(big))
                .route("/slow", get(answer));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let (stop, stopped) = oneshot::channel();
            let stopped = async { stopped.await.expect("the test stops the server") };
            let server = tokio::spawn(serve(listener, router, limits, stopped));
            Self {
                address,
                stop,
                server,
                slow,
                dropped,
            }
        }

        async fn send(&self, bytes: &str) -> TcpStream {
            let mut stream = TcpStream::connect(self.address).await.unwrap();
            stream.write_all(bytes.as_bytes()).await.unwrap();
            stream
        }

        async fn stop(self) {
            self.stop.send(()).unwrap();
            let ended = tokio::time::timeout(TEST_ENDS, self.server).await;
            ended.expect("the server stops").unwrap();
        }
    }

    /// What the server sends until it closes the connection.
    async fn rest(mut stream: TcpStream) -> String {
        let mut text = Vec::new();
        let read = tokio::time::timeout(TEST_ENDS, stream.read_to_end(&mut text)).await;
        match read.expect("the server closes the connection") {
            Ok(_) => String::from_utf8(text).unwrap(),
            Err(error) if error.kind() == ErrorKind::ConnectionReset => String::new(),
            Err(error) => panic!("{error}"),
        }
    }

    #[tokio::test]
    async fn half_a_header_and_silence_end_a_connection() {
        let header = Duration::from_millis(50);
        let server = Running::start(Limits { header, ..LIMITS }).await;
        for sent in ["", "GET / HTTP/1.1\r\nhost: a"] {
            assert_eq!(rest(server.send(sent).await).await, "");
        }
        let answered = rest(server.send("GET / HTTP/1.1\r\n\r\n").await).await;
        assert!(answered.ends_with("fast"), "{answered}");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_reply_that_nobody_reads_ends_a_connection() {
        let reply = Duration::from_millis(50);
        let server = Running::start(Limits { reply, ..LIMITS }).await;
        let deaf = server.send("GET /big HTTP/1.1\r\n\r\n").await;
        let dropped = tokio::time::timeout(TEST_ENDS, server.dropped.notified()).await;
        dropped.expect("the server gives up");
        drop(deaf);
        server.stop().await;
    }

    #[tokio::test]
    async fn a_connection_carries_one_request() {
        let server = Running::start(LIMITS).await;
        let two = "GET / HTTP/1.1\r\n\r\n".repeat(2);
        let answered = rest(server.send(&two).await).await;
        assert_eq!(answered.matches("fast").count(), 1, "{answered}");
        assert!(answered.contains("connection: close"), "{answered}");
        server.stop().await;
    }

    #[tokio::test]
    async fn a_stop_waits_for_requests_and_not_for_halves() {
        let server = Running::start(LIMITS).await;
        let half = server.send("GET / HTTP/1.1\r\nhost: a").await;
        let silent = server.send("").await;
        let slow = server.send("GET /slow HTTP/1.1\r\n\r\n").await;
        server.slow.0.notified().await;
        let gates = server.slow.clone();
        let stopped = tokio::spawn(server.stop());
        assert_eq!(rest(half).await, "");
        assert_eq!(rest(silent).await, "");
        assert!(!stopped.is_finished(), "a request is running");
        gates.1.notify_one();
        let answered = rest(slow).await;
        assert!(answered.ends_with("slow"), "{answered}");
        stopped.await.unwrap();
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn connections_over_the_limit_are_closed_and_logged_once() {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        let _here = tracing::subscriber::set_default(subscriber);

        let server = Running::start(Limits { open: 2, ..LIMITS }).await;
        let mut held = Vec::new();
        for _ in 0..2 {
            held.push(
                server
                    .send("GET /slow HTTP/1.1\r\nconnection: close\r\n\r\n")
                    .await,
            );
            server.slow.0.notified().await;
        }
        for _ in 0..3 {
            assert_eq!(rest(server.send("").await).await, "");
        }
        for stream in held {
            server.slow.1.notify_one();
            assert!(rest(stream).await.ends_with("slow"));
        }
        let close = "GET / HTTP/1.1\r\nconnection: close\r\n\r\n";
        assert!(rest(server.send(close).await).await.ends_with("fast"));
        server.stop().await;

        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("refusing connections").count(), 1, "{log}");
        assert_eq!(
            log.matches("accepting connections again refused=3").count(),
            1,
            "{log}"
        );
    }
}

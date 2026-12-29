//! What the log holds after requests that fail in every way. One test, because
//! the log and the panic hook belong to the whole process.
mod support;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use support::{Running, refused};

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(bytes)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn request_text_and_the_token_are_never_logged() {
    let log = Log::default();
    let writer = log.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .init();
    model_http::report_panics_without_text();
    let token = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(token.path(), "tokentokentoken1").unwrap();
    let private = std::fs::Permissions::from_mode(0o600);
    std::fs::set_permissions(token.path(), private).unwrap();

    let mut server = Running::ready(4, Some(token.path())).await;
    server.client = reqwest::Client::builder()
        .default_headers(
            [(
                reqwest::header::AUTHORIZATION,
                "Bearer tokentokentoken1".parse().unwrap(),
            )]
            .into_iter()
            .collect(),
        )
        .build()
        .unwrap();
    refused(server.ask("fail private").await, 500, "model_error").await;
    refused(server.ask("fail private").await, 500, "model_error").await;
    let slow = server.spawn("wait private");
    assert_eq!(server.started.recv().await, Some("wait"));
    server.wait.send(()).unwrap();
    assert_eq!(slow.await.unwrap().status(), 200);
    refused(server.ask("panic private").await, 500, "panic").await;
    server.finish_loading().await;
    server.stop().await.unwrap();

    // The usual hook, so a failed assertion below says what it compared.
    drop(std::panic::take_hook());
    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    let count = |text: &str| log.matches(text).count();
    assert_eq!(count("inference started failing"), 1, "{log}");
    assert_eq!(count("fake outage"), 1, "{log}");
    assert_eq!(count("inference is working again"), 1, "{log}");
    assert_eq!(count("support/mod.rs"), 1, "where it panicked: {log}");
    assert_eq!(count("private"), 0, "{log}");
    assert_eq!(count("tokentoken"), 0, "{log}");
}

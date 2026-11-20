//! The registrant's half: bind a socket, answer each broker's hello with a
//! signed registration, then answer the calls memory has decided to make.
//!
//! A provider does not re-decide a call. It checks only what keeps the
//! protocol honest: the peer is this user, call ids only increase, and no
//! more than [`MAX_IN_FLIGHT`] calls run at once on one connection.
//!
//! Registration outcomes are reported on their EDGES: one ERROR line when a
//! broker starts refusing this provider (or refuses it for a new reason), one
//! INFO line when one accepts it again. Every harness session opens its own
//! connection, so a line per connection would bury the one that mattered.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::{Semaphore, mpsc};

use crate::socket::{bind_provider, effective_uid, peer_uid};
use crate::wire::{
    CallerInfo, Message, Outcome, PROTOCOL_VERSION, Registration, ToolDescriptor, b64_decode,
    b64_encode, check_descriptor, read_message, signed_bytes, valid_provider_id, write_message,
};

/// Calls one connection runs at once; the next is answered "busy".
pub const MAX_IN_FLIGHT: usize = 32;

/// How long a connecting broker has to say hello.
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// Replies queued for one connection's writer.
const WRITER_QUEUE: usize = 64;

/// What a handler returns: the tool's value, or why it failed.
pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;

/// Answers one call: `(tool, arguments, caller)`.
pub type Handler = Arc<dyn Fn(String, Value, CallerInfo) -> HandlerFuture + Send + Sync>;

/// Everything a provider is.
pub struct ProviderSpec {
    /// The id it registers as and the socket's file stem.
    pub id: String,
    /// The key enrolled for this id in the broker policy.
    pub key: SigningKey,
    /// What it offers.
    pub tools: Vec<ToolDescriptor>,
    /// What answers the calls.
    pub handler: Handler,
}

impl ProviderSpec {
    /// Refuse a spec no broker could admit, at startup rather than at the
    /// first connection.
    fn validate(&self) -> io::Result<()> {
        let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidInput, why);
        if !valid_provider_id(&self.id) {
            return Err(invalid(format!(
                "provider id {:?} is not [a-z][a-z0-9]{{0,23}}",
                self.id
            )));
        }
        for tool in &self.tools {
            check_descriptor(tool).map_err(invalid)?;
        }
        Ok(())
    }
}

/// The last registration outcome, so refusals are logged on their edges.
#[derive(Default)]
struct Standing {
    refused: ArcSwapOption<String>,
}

impl Standing {
    fn accepted(&self, provider: &str) {
        if self.refused.swap(None).is_some() {
            tracing::info!(
                provider,
                "Ferrosa Memory accepts this provider's registration again"
            );
        }
    }

    fn refused(&self, provider: &str, reason: &str) {
        let reason = Arc::new(reason.to_owned());
        let previous = self.refused.swap(Some(Arc::clone(&reason)));
        if previous.as_deref() != Some(&reason) {
            tracing::error!(
                provider,
                %reason,
                "Ferrosa Memory refused this provider's registration; its tools are not available to any harness"
            );
        }
    }
}

/// A provider being served. Dropping it stops accepting and removes the
/// socket.
pub struct Serving {
    path: PathBuf,
    accept: tokio::task::JoinHandle<()>,
    standing: Arc<Standing>,
}

impl Serving {
    /// The socket brokers connect to.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The reason the most recent broker refused this provider, if the most
    /// recent outcome was a refusal.
    #[must_use]
    pub fn refusal(&self) -> Option<String> {
        self.standing
            .refused
            .load_full()
            .map(|reason| (*reason).clone())
    }
}

impl Drop for Serving {
    fn drop(&mut self) {
        self.accept.abort();
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(socket = %self.path.display(), %error, "could not remove the provider socket")
            }
        }
    }
}

/// Bind `<dir>/<id>.sock` and serve brokers until the returned value drops.
///
/// Fails at once on a spec no broker could admit, a directory another user
/// can reach, or a live provider already holding the id.
pub async fn serve(dir: &Path, spec: ProviderSpec) -> io::Result<Serving> {
    spec.validate()?;
    let (listener, path) = bind_provider(dir, &spec.id).await?;
    let spec = Arc::new(spec);
    let standing = Arc::new(Standing::default());
    let serving_standing = Arc::clone(&standing);
    let accept = tokio::spawn(async move {
        // Owned here, so aborting this task (dropping `Serving`) ends every
        // connection too: a stopped provider must not go on answering.
        let mut connections = tokio::task::JoinSet::new();
        // The provider's main loop: runs until the `Serving` drops.
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => {
                        let spec = Arc::clone(&spec);
                        let standing = Arc::clone(&serving_standing);
                        connections.spawn(async move {
                            if let Err(error) = serve_connection(stream, &spec, &standing).await {
                                tracing::warn!(provider = %spec.id, %error, "a broker connection ended with an error");
                            }
                        });
                    }
                    Err(error) => {
                        tracing::warn!(provider = %spec.id, %error, "accepting a broker connection failed");
                    }
                },
                Some(ended) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = ended {
                        tracing::error!(provider = %spec.id, %error, "a broker connection task panicked");
                    }
                }
            }
        }
    });
    Ok(Serving {
        path,
        accept,
        standing,
    })
}

/// One broker connection: handshake, then calls until it closes.
async fn serve_connection(
    mut stream: UnixStream,
    spec: &Arc<ProviderSpec>,
    standing: &Standing,
) -> io::Result<()> {
    let peer = peer_uid(&stream)?;
    if peer != effective_uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "a broker of uid {peer} connected; this provider serves only uid {}",
                effective_uid()
            ),
        ));
    }
    if !register(&mut stream, spec, standing).await? {
        return Ok(());
    }
    let (mut reader, writer) = stream.into_split();
    let (replies, queue) = mpsc::channel(WRITER_QUEUE);
    let writing = tokio::spawn(write_replies(writer, queue));
    let outcome = answer_calls(&mut reader, spec, &replies).await;
    drop(replies);
    if let Err(error) = writing.await {
        tracing::warn!(provider = %spec.id, %error, "the reply writer task failed");
    }
    outcome
}

/// Answer hello with a signed registration. `Ok(false)` when refused.
async fn register(
    stream: &mut UnixStream,
    spec: &ProviderSpec,
    standing: &Standing,
) -> io::Result<bool> {
    let challenge = match tokio::time::timeout(HELLO_TIMEOUT, read_message(stream)).await {
        Err(_) => {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the broker never said hello",
            ));
        }
        Ok(Ok(Message::Hello {
            protocol,
            challenge,
        })) if protocol == PROTOCOL_VERSION => challenge,
        // Refused before any handshake: the broker did not accept this peer.
        Ok(Ok(Message::Refused { reason })) => {
            standing.refused(&spec.id, &reason);
            return Ok(false);
        }
        Ok(Ok(Message::Hello { protocol, .. })) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the broker speaks protocol {protocol}; this provider speaks {PROTOCOL_VERSION}"
                ),
            ));
        }
        Ok(Ok(other)) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("expected hello, got {other:?}"),
            ));
        }
        Ok(Err(error)) => return Err(error),
    };
    let challenge =
        b64_decode(&challenge).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let registration = serde_json::to_string(&Registration {
        provider: spec.id.clone(),
        tools: spec.tools.clone(),
    })
    .map_err(io::Error::other)?;
    let signature = spec.key.sign(&signed_bytes(&challenge, &registration));
    let message = Message::Register {
        protocol: PROTOCOL_VERSION,
        provider: spec.id.clone(),
        registration,
        signature: b64_encode(&signature.to_bytes()),
    };
    write_message(stream, &message).await?;
    match read_message(stream).await? {
        Message::Accepted { .. } => {
            standing.accepted(&spec.id);
            Ok(true)
        }
        Message::Refused { reason } => {
            standing.refused(&spec.id, &reason);
            Ok(false)
        }
        other => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("expected accepted or refused, got {other:?}"),
        )),
    }
}

/// Read calls until the broker closes, running each on its own task.
async fn answer_calls(
    reader: &mut tokio::net::unix::OwnedReadHalf,
    spec: &Arc<ProviderSpec>,
    replies: &mpsc::Sender<Message>,
) -> io::Result<()> {
    let slots = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    let mut last_id = 0u64;
    // Bounded by the connection: ends on EOF or the first protocol violation.
    loop {
        let (id, tool, arguments, caller) = match read_message(reader).await {
            Ok(Message::Call {
                id,
                tool,
                arguments,
                caller,
            }) => (id, tool, arguments, caller),
            Ok(other) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected a call, got {other:?}"),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        if id <= last_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "call id {id} does not exceed the last ({last_id}): a replayed or duplicated call"
                ),
            ));
        }
        last_id = id;
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            let busy = Outcome::Failed {
                reason: format!("{} is running {MAX_IN_FLIGHT} calls already", spec.id),
            };
            send_reply(replies, id, busy).await?;
            continue;
        };
        let handler = Arc::clone(&spec.handler);
        let replies = replies.clone();
        tokio::spawn(async move {
            let outcome = match handler(tool, arguments, caller).await {
                Ok(value) => Outcome::Ok { value },
                Err(reason) => Outcome::Failed { reason },
            };
            if let Err(error) = send_reply(&replies, id, outcome).await {
                tracing::debug!(id, %error, "the broker left before a reply could be sent");
            }
            drop(permit);
        });
    }
}

async fn send_reply(replies: &mpsc::Sender<Message>, id: u64, outcome: Outcome) -> io::Result<()> {
    replies
        .send(Message::Result { id, outcome })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the reply writer stopped"))
}

async fn write_replies(mut writer: OwnedWriteHalf, mut queue: mpsc::Receiver<Message>) {
    while let Some(message) = queue.recv().await {
        if let Err(error) = write_message(&mut writer, &message).await {
            tracing::warn!(%error, "writing a reply to the broker failed; closing");
            return;
        }
    }
}

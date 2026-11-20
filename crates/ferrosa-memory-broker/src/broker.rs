//! The broker: find providers, admit them, list what a caller may call, and
//! forward only the calls the policy permits.
//!
//! # Shared state, and the one lock
//!
//! Live links and the policy are published through `ArcSwap`, so listing and
//! calling read them without blocking. Each link's pending-call table has
//! exactly one owner, its actor task; callers reach it through a bounded
//! channel. The only lock is `discovery`, an async mutex held while
//! connecting: it serialises connection ESTABLISHMENT (so two concurrent
//! `tools/list` cannot open two links to one provider), never a read of
//! shared state, and it owns the reconnect throttle and the refusal edges.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use arc_swap::ArcSwap;
use ed25519_dalek::VerifyingKey;
use rand::RngCore;
use serde_json::Value;
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Semaphore, mpsc, oneshot};

use crate::policy::{Caller, Policy, PolicyError};
use crate::socket::{check_private_dir, effective_uid, peer_uid, policy_path, providers_dir};
use crate::wire::{
    CHALLENGE_BYTES, MAX_ARGUMENT_BYTES, Message, Outcome, PROTOCOL_VERSION, ToolDescriptor,
    b64_encode, exposed_name, read_message, split_exposed, valid_provider_id, write_message,
};

/// Calls in flight on one provider connection; the next is refused at once.
pub const MAX_IN_FLIGHT: usize = 32;

/// Providers one broker connects to; further sockets are skipped and logged.
pub const MAX_PROVIDERS: usize = 16;

/// Late results a link remembers for calls that timed out. A provider that
/// stops answering this many calls is retired.
const MAX_ABANDONED: usize = 1024;

/// Commands queued for one link's actor.
const ACTOR_QUEUE: usize = 64;

/// Where the broker looks and what it trusts.
#[derive(Debug, Clone)]
pub struct BrokerConfig {
    /// The providers' directory (`<prefix>/run/providers`).
    pub dir: PathBuf,
    /// The policy file (`<prefix>/config/broker.toml`).
    pub policy: PathBuf,
    /// The uid that must own the directory and the policy file.
    pub owner_uid: u32,
    /// The uid a provider's process must run as. Equal to `owner_uid` in
    /// production; separate only so the conformance suite can drive the peer
    /// check, since CI cannot start another user's process.
    pub peer_uid: u32,
    /// How long `connect` may take.
    pub connect_timeout: Duration,
    /// How long a provider has to answer hello.
    pub handshake_timeout: Duration,
    /// Least time between two connection attempts to one provider.
    pub reconnect_interval: Duration,
}

impl BrokerConfig {
    /// The production configuration under the Ferrosa prefix.
    #[must_use]
    pub fn for_prefix(prefix: &Path) -> Self {
        let uid = effective_uid();
        Self {
            dir: providers_dir(prefix),
            policy: policy_path(prefix),
            owner_uid: uid,
            peer_uid: uid,
            connect_timeout: Duration::from_secs(1),
            handshake_timeout: Duration::from_secs(5),
            reconnect_interval: Duration::from_secs(1),
        }
    }
}

/// Why a brokered call did not produce the tool's value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrokerError {
    /// The policy refused it; nothing reached the provider.
    #[error("refused: {0}")]
    Refused(String),
    /// The provider could not be reached, left, was too busy, or was silent.
    #[error("{0}")]
    Unavailable(String),
    /// The arguments are not acceptable; nothing reached the provider.
    #[error("{0}")]
    InvalidArguments(String),
    /// The provider ran the tool and it failed.
    #[error("{0}")]
    ToolFailed(String),
}

/// A tool as memory lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct BrokeredTool {
    /// The exposed MCP name, `<provider>_<tool>`.
    pub name: String,
    /// From the descriptor.
    pub description: String,
    /// From the descriptor.
    pub input_schema: Value,
}

impl BrokeredTool {
    /// The MCP `tools/list` entry.
    #[must_use]
    pub fn to_mcp(&self) -> Value {
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

/// The policy in force, and the file state it was read from.
struct PolicyState {
    policy: Arc<Policy>,
    stamp: Option<(Option<SystemTime>, u64, u64)>,
}

/// Connection establishment state; owned by the `discovery` lock.
#[derive(Default)]
struct Discovery {
    last_attempt: HashMap<String, Instant>,
    /// The current refusal per provider (or `"dir"`, `"policy"`), so each is
    /// logged when it starts or changes, and once when it clears.
    conditions: HashMap<String, String>,
}

/// How loudly a condition is reported when it starts.
#[derive(Clone, Copy)]
enum Loudness {
    /// Expected on a machine with nothing installed.
    Info,
    /// Something is refused or broken.
    Warn,
}

impl Discovery {
    fn report(&mut self, key: &str, condition: Option<(Loudness, String)>) {
        match condition {
            Some((loudness, reason)) => {
                if self.conditions.get(key) != Some(&reason) {
                    match loudness {
                        Loudness::Info => {
                            tracing::info!(subject = key, %reason, "capability broker")
                        }
                        Loudness::Warn => {
                            tracing::warn!(subject = key, %reason, "capability broker degraded")
                        }
                    }
                    self.conditions.insert(key.to_owned(), reason);
                }
            }
            None => {
                if self.conditions.remove(key).is_some() {
                    tracing::info!(subject = key, "capability broker recovered");
                }
            }
        }
    }
}

/// The broker for one MCP endpoint.
pub struct Broker {
    config: BrokerConfig,
    policy: ArcSwap<PolicyState>,
    links: ArcSwap<BTreeMap<String, Arc<Link>>>,
    discovery: tokio::sync::Mutex<Discovery>,
    generation: AtomicU64,
}

impl Broker {
    /// A broker that has connected to nothing yet. The first `tools` call
    /// discovers providers.
    #[must_use]
    pub fn new(config: BrokerConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            policy: ArcSwap::from_pointee(PolicyState {
                policy: Arc::new(Policy::default()),
                stamp: None,
            }),
            links: ArcSwap::from_pointee(BTreeMap::new()),
            discovery: tokio::sync::Mutex::new(Discovery::default()),
            generation: AtomicU64::new(0),
        })
    }

    /// Every tool `caller` may call, after discovering providers.
    pub async fn tools(self: &Arc<Self>, caller: &Caller) -> Vec<BrokeredTool> {
        let policy = self.current_policy().await;
        self.discover().await;
        let links = self.links.load();
        let mut tools = Vec::new();
        for link in links.values() {
            for tool in link.tools.values() {
                if let Err(reason) = policy.still_admits(&link.provider, &link.key, tool) {
                    self.retire_if_unenrolled(&policy, link, &reason);
                    continue;
                }
                if policy.authorize(caller, tool).is_ok() {
                    tools.push(BrokeredTool {
                        name: exposed_name(&link.provider, &tool.name),
                        description: tool.description.clone(),
                        input_schema: tool.input_schema.clone(),
                    });
                }
            }
        }
        tools
    }

    /// Call `name` for `caller`. `None` when `name` is not a brokered tool,
    /// so the endpoint's own tools answer it.
    pub async fn call(
        self: &Arc<Self>,
        caller: &Caller,
        name: &str,
        arguments: Value,
    ) -> Option<Result<Value, BrokerError>> {
        let (provider, tool) = split_exposed(name)?;
        let link = match self.link_for(provider).await? {
            Ok(link) => link,
            Err(reason) => return Some(Err(BrokerError::Unavailable(reason))),
        };
        let Some(descriptor) = link.tools.get(tool) else {
            return Some(Err(BrokerError::Unavailable(format!(
                "provider {provider} does not offer {tool}"
            ))));
        };
        let policy = self.current_policy().await;
        if let Err(reason) = policy.still_admits(provider, &link.key, descriptor) {
            tracing::warn!(tool = name, %reason, "refused a call to a provider the policy no longer admits");
            self.retire_if_unenrolled(&policy, &link, &reason);
            return Some(Err(BrokerError::Refused(reason)));
        }
        if let Err(reason) = policy.authorize(caller, descriptor) {
            tracing::info!(tool = name, %reason, "refused a brokered call");
            return Some(Err(BrokerError::Refused(reason)));
        }
        let size = serde_json::to_vec(&arguments).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_ARGUMENT_BYTES {
            return Some(Err(BrokerError::InvalidArguments(format!(
                "{name}: arguments of {size} bytes exceed {MAX_ARGUMENT_BYTES}"
            ))));
        }
        Some(
            link.call(tool, arguments, caller, descriptor.timeout())
                .await,
        )
    }

    /// The live link for `provider`, connecting if it has a socket. `None`
    /// when no such provider exists here at all.
    async fn link_for(self: &Arc<Self>, provider: &str) -> Option<Result<Arc<Link>, String>> {
        if let Some(link) = self.links.load().get(provider) {
            return Some(Ok(Arc::clone(link)));
        }
        let path = self.config.dir.join(format!("{provider}.sock"));
        if !path.exists() {
            return None;
        }
        self.current_policy().await;
        let mut discovery = self.discovery.lock().await;
        if let Some(link) = self.links.load().get(provider) {
            return Some(Ok(Arc::clone(link)));
        }
        if let Err(error) = check_private_dir(&self.config.dir, self.config.owner_uid) {
            return Some(Err(error.to_string()));
        }
        Some(self.attempt(&mut discovery, provider, &path).await)
    }

    /// Re-read the policy if its file changed; return the one in force.
    ///
    /// The stamp is (mtime, length, inode). A file that cannot be stat'ed has
    /// no stamp and is re-read on every call, where `Policy::load` reports why.
    async fn current_policy(&self) -> Arc<Policy> {
        let stamp = std::fs::metadata(&self.config.policy)
            .ok()
            .map(|meta| (meta.modified().ok(), meta.len(), meta.ino()));
        let state = self.policy.load();
        if stamp.is_some() && state.stamp == stamp {
            return Arc::clone(&state.policy);
        }
        // Every failure is the empty policy: nothing registers or is called.
        let (policy, condition) = match Policy::load(&self.config.policy, self.config.owner_uid) {
            Ok(policy) => (policy, None),
            Err(error @ PolicyError::Missing(_)) => {
                (Policy::default(), Some((Loudness::Info, error.to_string())))
            }
            Err(error) => (Policy::default(), Some((Loudness::Warn, error.to_string()))),
        };
        self.discovery.lock().await.report("policy", condition);
        let policy = Arc::new(policy);
        self.policy.store(Arc::new(PolicyState {
            policy: Arc::clone(&policy),
            stamp,
        }));
        policy
    }

    /// Connect to every provider socket that has no live link.
    async fn discover(self: &Arc<Self>) {
        let mut discovery = self.discovery.lock().await;
        let sockets = match self.scan() {
            Ok(sockets) => {
                discovery.report("providers directory", None);
                sockets
            }
            Err(condition) => {
                discovery.report("providers directory", Some(condition));
                return;
            }
        };
        for (provider, path) in sockets {
            if self.links.load().contains_key(&provider) {
                continue;
            }
            if let Err(reason) = self.attempt(&mut discovery, &provider, &path).await {
                tracing::debug!(%provider, %reason, "provider not connected");
            }
        }
    }

    /// The provider sockets in the directory, at most [`MAX_PROVIDERS`].
    fn scan(&self) -> Result<Vec<(String, PathBuf)>, (Loudness, String)> {
        let dir = &self.config.dir;
        let broken = |error: io::Error| (Loudness::Warn, format!("{}: {error}", dir.display()));
        match std::fs::symlink_metadata(dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let reason = format!("{} does not exist; no provider has started", dir.display());
                return Err((Loudness::Info, reason));
            }
            Err(error) => return Err(broken(error)),
            Ok(_) => {}
        }
        check_private_dir(dir, self.config.owner_uid)
            .map_err(|error| (Loudness::Warn, format!("{error}; brokering nothing")))?;
        let entries = std::fs::read_dir(dir).map_err(broken)?;
        let mut sockets = Vec::new();
        for entry in entries {
            let entry = entry.map_err(broken)?;
            let path = entry.path();
            let Some(stem) = path
                .extension()
                .filter(|ext| *ext == "sock")
                .and_then(|_| path.file_stem())
                .and_then(|stem| stem.to_str())
                .filter(|stem| valid_provider_id(stem))
            else {
                continue;
            };
            if sockets.len() == MAX_PROVIDERS {
                tracing::warn!(skipped = %path.display(), "more than {MAX_PROVIDERS} provider sockets; skipping the rest");
                break;
            }
            sockets.push((stem.to_owned(), path));
        }
        sockets.sort();
        Ok(sockets)
    }

    /// One throttled connection attempt; reports its outcome on the edge.
    async fn attempt(
        self: &Arc<Self>,
        discovery: &mut Discovery,
        provider: &str,
        path: &Path,
    ) -> Result<Arc<Link>, String> {
        let now = Instant::now();
        if let Some(last) = discovery.last_attempt.get(provider)
            && now.duration_since(*last) < self.config.reconnect_interval
        {
            let why = discovery
                .conditions
                .get(provider)
                .map_or_else(|| "it is reconnecting".to_owned(), Clone::clone);
            return Err(format!("provider {provider} is not connected: {why}"));
        }
        discovery.last_attempt.insert(provider.to_owned(), now);
        match self.connect(provider, path).await {
            Ok(link) => {
                discovery.report(provider, None);
                Ok(link)
            }
            Err(reason) => {
                let reason = format!("provider {provider}: {reason}");
                discovery.report(provider, Some((Loudness::Warn, reason.clone())));
                Err(reason)
            }
        }
    }

    /// Connect, check the peer, run the handshake, and publish the link.
    async fn connect(self: &Arc<Self>, provider: &str, path: &Path) -> Result<Arc<Link>, String> {
        let mut stream =
            tokio::time::timeout(self.config.connect_timeout, UnixStream::connect(path))
                .await
                .map_err(|_| {
                    format!(
                        "connecting timed out after {:?}",
                        self.config.connect_timeout
                    )
                })?
                .map_err(|error| format!("connecting: {error}"))?;
        let peer = peer_uid(&stream).map_err(|error| format!("reading the peer uid: {error}"))?;
        if peer != self.config.peer_uid {
            let reason = format!(
                "its process runs as uid {peer}, not {}",
                self.config.peer_uid
            );
            return Err(refuse(&mut stream, reason).await);
        }
        let (tools, key) = self.handshake(&mut stream, provider).await?;
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let link = Link::spawn(
            Arc::clone(self),
            provider.to_owned(),
            generation,
            (tools, key),
            stream,
        );
        self.links.rcu(|links| {
            let mut links = (**links).clone();
            links.insert(provider.to_owned(), Arc::clone(&link));
            links
        });
        tracing::info!(
            provider,
            generation,
            tools = link.tools.len(),
            "capability provider registered"
        );
        Ok(link)
    }

    /// Hello, register, decide, answer. The admitted tools and the key they
    /// were admitted under, or why not.
    async fn handshake(&self, stream: &mut UnixStream, provider: &str) -> Result<Admitted, String> {
        let mut challenge = [0u8; CHALLENGE_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut challenge);
        let hello = Message::Hello {
            protocol: PROTOCOL_VERSION,
            challenge: b64_encode(&challenge),
        };
        write_message(stream, &hello)
            .await
            .map_err(|error| format!("sending hello: {error}"))?;
        let answer = tokio::time::timeout(self.config.handshake_timeout, read_message(stream))
            .await
            .map_err(|_| {
                format!(
                    "it did not register within {:?}",
                    self.config.handshake_timeout
                )
            })?
            .map_err(|error| format!("reading its registration: {error}"))?;
        let Message::Register {
            protocol,
            provider: claimed,
            registration,
            signature,
        } = answer
        else {
            return Err(refuse(stream, format!("expected register, got {answer:?}")).await);
        };
        if protocol != PROTOCOL_VERSION {
            let reason =
                format!("it speaks protocol {protocol}; this broker speaks {PROTOCOL_VERSION}");
            return Err(refuse(stream, reason).await);
        }
        let policy = Arc::clone(&self.policy.load().policy);
        let admitted = match policy.admit(provider, &claimed, &challenge, &registration, &signature)
        {
            Ok(admitted) => admitted,
            Err(reason) => return Err(refuse(stream, reason).await),
        };
        // Admission verified the signature against this very key.
        let Some(key) = policy.enrolled_key(provider) else {
            return Err(refuse(stream, format!("provider {provider} is not enrolled")).await);
        };
        let tools: BTreeMap<_, _> = admitted
            .tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
        let names = tools
            .keys()
            .map(|tool| exposed_name(provider, tool))
            .collect();
        write_message(stream, &Message::Accepted { tools: names })
            .await
            .map_err(|error| format!("sending accepted: {error}"))?;
        Ok((tools, key))
    }

    /// Drop a link whose provider is no longer enrolled under the key it
    /// registered with, so the next use reconnects through a fresh handshake
    /// (which the current policy then decides). A narrowed offer leaves the
    /// link up: its other tools may still be admitted.
    fn retire_if_unenrolled(&self, policy: &Policy, link: &Link, why: &str) {
        if !policy.is_enrolled(&link.provider, &link.key) {
            self.retire(&link.provider, link.generation, why);
        }
    }

    /// Forget a link that has ended, if it is still the published one.
    fn retire(&self, provider: &str, generation: u64, why: &str) {
        let previous = self.links.rcu(|links| {
            let mut links = (**links).clone();
            if links
                .get(provider)
                .is_some_and(|link| link.generation == generation)
            {
                links.remove(provider);
            }
            links
        });
        if previous
            .get(provider)
            .is_some_and(|link| link.generation == generation)
        {
            tracing::warn!(provider, generation, %why, "capability provider disconnected; its tools are unavailable until it reconnects");
        }
    }
}

/// Tell the provider why, then return the reason. A provider that has
/// already gone cannot be told, and that is logged rather than hidden.
async fn refuse(stream: &mut UnixStream, reason: String) -> String {
    let message = Message::Refused {
        reason: reason.clone(),
    };
    if let Err(error) = write_message(stream, &message).await {
        tracing::debug!(%error, %reason, "could not tell the provider it was refused");
    }
    reason
}

type Reply = Result<Outcome, String>;

enum Command {
    Call {
        tool: String,
        arguments: Value,
        caller: crate::wire::CallerInfo,
        reply: oneshot::Sender<Reply>,
        id: oneshot::Sender<u64>,
    },
    Abandon {
        id: u64,
    },
}

enum Event {
    Frame(Message),
    Closed(String),
}

/// What a handshake admitted: the tools by name, and the key admitting them.
type Admitted = (BTreeMap<String, ToolDescriptor>, VerifyingKey);

/// One admitted provider connection.
struct Link {
    provider: String,
    generation: u64,
    tools: BTreeMap<String, ToolDescriptor>,
    /// The enrolled key this connection was admitted under; every call
    /// re-checks that the policy still enrols the provider under it.
    key: VerifyingKey,
    commands: mpsc::Sender<Command>,
    slots: Arc<Semaphore>,
}

impl Link {
    fn spawn(
        broker: Arc<Broker>,
        provider: String,
        generation: u64,
        (tools, key): Admitted,
        stream: UnixStream,
    ) -> Arc<Self> {
        let (reader, writer) = stream.into_split();
        let (commands, queue) = mpsc::channel(ACTOR_QUEUE);
        let (events, incoming) = mpsc::channel(ACTOR_QUEUE);
        tokio::spawn(read_frames(reader, events));
        let retiring = provider.clone();
        tokio::spawn(async move {
            let why = run_actor(writer, queue, incoming).await;
            broker.retire(&retiring, generation, &why);
        });
        Arc::new(Self {
            provider,
            generation,
            tools,
            key,
            commands,
            slots: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
        })
    }

    async fn call(
        &self,
        tool: &str,
        arguments: Value,
        caller: &Caller,
        timeout: Duration,
    ) -> Result<Value, BrokerError> {
        let provider = &self.provider;
        let Ok(_permit) = Arc::clone(&self.slots).try_acquire_owned() else {
            return Err(BrokerError::Unavailable(format!(
                "provider {provider} is not keeping up: {MAX_IN_FLIGHT} calls are in flight"
            )));
        };
        let (reply, outcome) = oneshot::channel();
        let (id_tx, id_rx) = oneshot::channel();
        let command = Command::Call {
            tool: tool.to_owned(),
            arguments,
            caller: caller.info(),
            reply,
            id: id_tx,
        };
        if self.commands.try_send(command).is_err() {
            return Err(BrokerError::Unavailable(format!(
                "provider {provider} disconnected or is not keeping up"
            )));
        }
        let gone = || {
            BrokerError::Unavailable(format!(
                "provider {provider} disconnected during the call; whether it took effect is unknown"
            ))
        };
        match tokio::time::timeout(timeout, outcome).await {
            Ok(Ok(Ok(Outcome::Ok { value }))) => Ok(value),
            Ok(Ok(Ok(Outcome::Failed { reason }))) => Err(BrokerError::ToolFailed(reason)),
            Ok(Ok(Err(why))) => Err(BrokerError::Unavailable(format!(
                "provider {provider}: {why}; whether the call took effect is unknown"
            ))),
            Ok(Err(_)) => Err(gone()),
            Err(_) => {
                // Not awaited: a call the actor has not numbered yet is still
                // queued, and its late result is dropped when it arrives.
                let mut id_rx = id_rx;
                if let Ok(id) = id_rx.try_recv()
                    && self.commands.try_send(Command::Abandon { id }).is_err()
                {
                    tracing::debug!(
                        id,
                        "could not abandon a timed-out call; the link is closing"
                    );
                }
                Err(BrokerError::Unavailable(format!(
                    "provider {provider} did not answer {tool} within {}s",
                    timeout.as_secs_f64()
                )))
            }
        }
    }
}

/// Read frames until the connection ends, handing each to the actor.
async fn read_frames(mut reader: OwnedReadHalf, events: mpsc::Sender<Event>) {
    // Bounded by the connection: ends on EOF, an error, or an actor that is gone.
    let why = loop {
        match read_message(&mut reader).await {
            Ok(message) => {
                if events.send(Event::Frame(message)).await.is_err() {
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                break "the provider closed the connection".to_owned();
            }
            Err(error) => break format!("reading from the provider: {error}"),
        }
    };
    // The actor may already have ended, having reported its own reason.
    if events.send(Event::Closed(why)).await.is_err() {
        tracing::debug!("the link actor ended before the reader");
    }
}

/// Own the write half and the pending table until the connection ends.
/// Returns why it ended. Dropping the table fails every waiting call at once.
async fn run_actor(
    mut writer: OwnedWriteHalf,
    mut commands: mpsc::Receiver<Command>,
    mut events: mpsc::Receiver<Event>,
) -> String {
    let mut pending: HashMap<u64, oneshot::Sender<Reply>> = HashMap::new();
    let mut abandoned: HashSet<u64> = HashSet::new();
    let mut next_id = 1u64;
    let why = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Call { tool, arguments, caller, reply, id }) => {
                    let call_id = next_id;
                    next_id += 1;
                    let message = Message::Call { id: call_id, tool, arguments, caller };
                    if let Err(error) = write_message(&mut writer, &message).await {
                        break format!("writing to the provider: {error}");
                    }
                    pending.insert(call_id, reply);
                    // The caller may have given up already; then it never abandons.
                    if id.send(call_id).is_err() {
                        tracing::debug!(call_id, "caller left before its call was numbered");
                    }
                }
                Some(Command::Abandon { id }) => {
                    if pending.remove(&id).is_some() {
                        abandoned.insert(id);
                    }
                    if abandoned.len() > MAX_ABANDONED {
                        break format!("{MAX_ABANDONED} calls went unanswered");
                    }
                }
                None => break "the broker dropped the link".to_owned(),
            },
            event = events.recv() => match event {
                Some(Event::Frame(Message::Result { id, outcome })) => {
                    if let Err(violation) = deliver(&mut pending, &mut abandoned, id, outcome) {
                        break violation;
                    }
                }
                Some(Event::Frame(other)) => break format!("unexpected message from the provider: {other:?}"),
                Some(Event::Closed(why)) => break why,
                None => break "the reader stopped".to_owned(),
            },
        }
    };
    for (_, reply) in pending.drain() {
        // A caller that already timed out has dropped its end.
        if reply
            .send(Err(format!("disconnected during the call ({why})")))
            .is_err()
        {
            tracing::debug!("a pending caller had already left");
        }
    }
    why
}

/// Hand a result to its caller. A result for an id never issued, or already
/// answered, is a protocol violation.
fn deliver(
    pending: &mut HashMap<u64, oneshot::Sender<Reply>>,
    abandoned: &mut HashSet<u64>,
    id: u64,
    outcome: Outcome,
) -> Result<(), String> {
    if let Some(reply) = pending.remove(&id) {
        if reply.send(Ok(outcome)).is_err() {
            tracing::debug!(id, "the caller left before its result arrived");
        }
        return Ok(());
    }
    if abandoned.remove(&id) {
        tracing::debug!(id, "dropping the late result of a timed-out call");
        return Ok(());
    }
    Err(format!(
        "the provider answered call {id}, which was never issued or was already answered (replayed or duplicated result)"
    ))
}

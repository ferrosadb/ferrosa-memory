//! Module: `fmem doctor` -- why memory is not reaching an installed harness.
//!
//! ## The question this answers
//!
//! "Memory is not working with my harness" is six different faults on one
//! machine, and they are indistinguishable from the outside: the agent simply
//! does not remember. A report that says "memory is not working" is worth
//! nothing to the person reading it, so this walks the CHAIN each harness
//! depends on and names the first link that is broken:
//!
//! 1. **server**   -- the memory server this host should reach answers at all
//! 2. **config**   -- the harness has a `ferrosa-memory` entry, and it points
//!    at something that answers
//! 3. **paths**    -- what the entry names exists and is executable
//! 4. **hooks**    -- the lifecycle hooks are registered AND their wrappers run
//! 5. **skills**   -- the bundled skill set is whole
//! 6. **versions** -- the config's build and the server's build agree
//! 7. **process**  -- the listener is not still running a binary replaced under it
//!
//! These are the six faults seen on real machines (a config never written; a
//! registered hook whose wrapper was never shipped; a skills directory holding
//! one of seven; an entry naming a dead port; a config written by a build newer
//! than the server, so calls fail as `unknown tool`; and a listener started on
//! the 16th whose binary was replaced on the 19th and never restarted).
//!
//! ## Three answers, never two
//!
//! Each link is `ok`, `broken` or `cannot-tell`. Collapsing "cannot tell" into
//! either neighbour is how a doctor becomes a liar: a YAML config this build
//! cannot parse is not a broken config, and a server we were not allowed to
//! read is not a server that is down. The chain STOPS at the first break and the
//! links after it are `cannot-tell` -- "not reached" -- because a fault later in
//! the chain has not been observed and reporting it as failed would send the
//! operator to fix something that may be fine.
//!
//! ## The contract the desktop reads
//!
//! `--format json` writes schema 1 of the desktop-onboarding contract
//! (ferrosa-suite `specs/desktop-onboarding/README.md`): one finding per check,
//! each with a stable dotted id and the fix that would make it pass. That
//! module is [`contract`]; the macOS host checks (launch agents, menu bar,
//! memory server, listener, enrollment, streamer) are [`host_link`]. The
//! per-harness chain is still in the body as `harnesses`, unchanged, for the
//! readers that predate the contract.
//!
//! Exit code: 0 nothing fails and nothing is unknown, 1 something fails or
//! could not be determined, 2 the doctor itself could not run (no usable home).
//! (Before the contract, 2 meant "unknown"; the menu bar's transport treats 2
//! as "no report", so unknown is now 1 and still never 0.)
//!
//! ## Read-only unless asked
//!
//! Without `--fix`, nothing here writes, repairs or restarts anything: every
//! probe opens a socket, reads a file, or asks `launchctl`/`ps`/`lsof`. A
//! diagnosis that changes the patient cannot be run twice to confirm itself.
//! `--fix safe` applies the fixes that restore an intended state; `--fix all`
//! also the ones that rewrite config or delete an identity. Both re-probe and
//! report what each fix actually achieved.
//!
//! ## Where the harness list comes from
//!
//! Not from this module. `ferrosa-coordinator harness plan --format json` is the
//! same engine `fmem harness setup`, the desktop app and the control plane's
//! `harness_plan` already use; it names the harnesses, their config files, their
//! hook settings and their skills directory. A second list here would be the
//! drift this area keeps producing, so there is none: when the coordinator is
//! missing or too old to know `harness`, that is itself reported (and it is why
//! every harness then reads `cannot-tell` rather than `broken`).
//!
//! Correctness: Correct when each finding names the exact path, address, version
//! or process fact that failed, and no link is reported broken on evidence that
//! was never read.
//! Last revised: 2026-11-06
//! Last changed: Schema-1 contract output, the macOS host link, and `--fix
//! safe|all`, every probe and repair through [`Host`].

pub mod contract;
pub mod host_link;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::mcp::{self, McpError};
use crate::servers;

/// The plan's name for the memory MCP servers.
const MEMORY_SERVICE: &str = "ferrosa_memory";

/// The plan's name for the lifecycle hooks.
const HOOKS_SERVICE: &str = "hooks";

/// The plan's name for the skill bundle.
const SKILLS_SERVICE: &str = "skills";

/// The MCP server key every harness entry must carry.
const ENTRY_KEY: &str = "ferrosa-memory";

/// The bundled skills, by directory name.
///
/// This is the product's own bundle (`skills/` in the source tree), not a second
/// copy of `ferrosa-coordinator`'s harness knowledge: these are the directories
/// a `cp -R skills/*` from a checkout places.
/// `bundled_skills_match_the_source_tree` fails if the two drift.
pub const BUNDLED_SKILLS: &[&str] = &[
    "consolidate-wrapup",
    "defer",
    "forge",
    "memory-session-start",
    "roadmap",
    "set-foresight",
    "whats-next",
];

/// What one link of the chain came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Observed working.
    Ok,
    /// Observed failing. The report names what.
    Broken,
    /// Not observed either way. Never counted as working or as failing.
    CannotTell,
}

impl Verdict {
    /// The word an operator sees.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Broken => "BROKEN",
            Self::CannotTell => "cannot tell",
        }
    }
}

/// The links of the chain, in the order they are walked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Link {
    /// The memory server answers.
    Server,
    /// The harness has an entry, and it points at something that answers.
    Config,
    /// What the entry names exists and is executable.
    Paths,
    /// The lifecycle hooks are registered and runnable.
    Hooks,
    /// The bundled skills are present.
    Skills,
    /// The config's build and the server's build agree.
    Versions,
    /// The listener is not running a binary replaced under it.
    Process,
    /// This machine's Ferrosa services. Not part of any harness's chain.
    Host,
}

impl Link {
    /// Every link, in the order a broken one makes the later ones unknowable.
    pub const CHAIN: [Self; 7] = [
        Self::Server,
        Self::Config,
        Self::Paths,
        Self::Hooks,
        Self::Skills,
        Self::Versions,
        Self::Process,
    ];

    /// The name an operator sees.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Server => "server",
            Self::Config => "config",
            Self::Paths => "paths",
            Self::Hooks => "hooks",
            Self::Skills => "skills",
            Self::Versions => "versions",
            Self::Process => "process",
            Self::Host => "host",
        }
    }

    /// Where this link sits in the chain.
    #[must_use]
    fn index(self) -> usize {
        Self::CHAIN
            .iter()
            .position(|link| *link == self)
            .unwrap_or(0)
    }
}

/// One link, as observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Which link.
    pub link: Link,
    /// What came of it.
    pub verdict: Verdict,
    /// The specific fact: a path, an address, two versions, a process.
    pub detail: String,
}

/// Everything observed for one harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The coordinator's id, e.g. `claude-code`.
    pub id: String,
    /// The name an operator knows it by.
    pub display: String,
    /// Broken if any link is broken; cannot-tell if none is and one is unknown.
    pub verdict: Verdict,
    /// One entry per link, in chain order.
    pub links: Vec<Finding>,
}

/// What answered at an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reach {
    /// A memory server answered. The version is what it reported, if any.
    Answers {
        /// `serverInfo.version`, when the server sent one.
        version: Option<String>,
    },
    /// Nothing answered: refused, reset, or timed out.
    Down {
        /// What the transport said.
        detail: String,
    },
    /// Something answered, but not as a memory server: the wrong address.
    NotMemory {
        /// What answered instead.
        detail: String,
    },
}

/// A process serving a port, as the operating system describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// Its pid, for the message.
    pub pid: u32,
    /// When it started.
    pub started: SystemTime,
    /// The binary it was started from. May no longer exist.
    pub binary: PathBuf,
}

/// Which operating system the host checks run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    /// macOS: the only one with host checks so far.
    MacOs,
    /// Linux.
    Linux,
    /// Anything else, by `std::env::consts::OS`.
    Other(&'static str),
}

impl HostOs {
    /// The machine this binary runs on.
    #[must_use]
    pub fn current() -> Self {
        match std::env::consts::OS {
            "macos" => Self::MacOs,
            "linux" => Self::Linux,
            other => Self::Other(other),
        }
    }

    /// Its name in a sentence.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::MacOs => "macOS",
            Self::Linux => "Linux",
            Self::Other(name) => name,
        }
    }
}

/// What launchd says about one job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// launchd has no job under this label.
    NotLoaded,
    /// Loaded; `pid` is `None` when no process is running for it.
    Loaded {
        /// The running process, if any.
        pid: Option<u32>,
    },
    /// launchctl failed in a way that says nothing about the job.
    Unknown(String),
}

/// Ask a memory gateway whether it still accepts this device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayProbe {
    /// The device key to sign with.
    pub key: PathBuf,
    /// The enrollment's recorded memory gateway.
    pub gateway: String,
    /// The device id the gateway assigned.
    pub device_id: String,
}

/// What the gateway said about the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceStanding {
    /// Listed, not revoked, signed requests accepted.
    Accepted,
    /// Revoked, or the key is refused as unknown. Says which.
    Revoked(String),
    /// Unreachable, pending approval, or an answer that settles nothing.
    Unknown(String),
}

/// The host facts and actions this module cannot fake its way out of.
///
/// Every probe that needs the machine (sockets, launchd, processes, the
/// coordinator, the gateway) and EVERY repair goes through here, so the
/// fixtures run with no launchd, no network and no real home. Reading files
/// under the home is not here: the fixtures build real trees for those.
pub trait Host {
    /// Ask the address whether it is a memory server, and which build it is.
    fn reach(&mut self, url: &str) -> impl std::future::Future<Output = Reach> + Send;

    /// Which process serves this port, when it started, and from what binary.
    fn running(&mut self, port: u16) -> Option<Running>;

    /// The operating system the host checks are for.
    fn os(&self) -> HostOs;

    /// The user's uid, for `gui/<uid>` launchd targets.
    fn uid(&self) -> u32;

    /// The directory `/Library` is read under: `/` on the real machine.
    fn system_root(&self) -> PathBuf;

    /// The coordinator's harness plan for this home.
    fn plan(
        &mut self,
        home: &Path,
        harnesses: &[String],
    ) -> impl std::future::Future<Output = Result<Plan, String>> + Send;

    /// What launchd says about `gui/<uid>/<label>`.
    fn job(&mut self, label: &str) -> Job;

    /// When `pid` started and from what binary.
    fn process(&mut self, pid: u32) -> Option<Running>;

    /// The fingerprint of the device key at `key`.
    ///
    /// # Errors
    ///
    /// The key cannot be read or parsed.
    fn fingerprint(&mut self, key: &Path) -> Result<String, String>;

    /// Whether the gateway still accepts this device.
    fn standing(
        &mut self,
        probe: &GatewayProbe,
    ) -> impl std::future::Future<Output = DeviceStanding> + Send;

    /// Perform one repair step, saying what it did.
    ///
    /// # Errors
    ///
    /// The step failed; the text says how.
    fn apply(&mut self, step: &contract::Step) -> Result<String, String>;

    /// Wait before re-probing a repaired service.
    fn pause(&mut self, duration: Duration);

    /// How long this doctor run has taken, for the transport's deadline.
    fn elapsed(&self) -> Duration;
}

/// The real machine.
pub struct LocalHost {
    /// Where `/Library` is read from: `/` unless `--system-root` says otherwise.
    pub system_root: PathBuf,
    /// The uid owning the home under inspection: its `gui/<uid>` domain is the
    /// one its launch agents live in.
    pub uid: u32,
    /// When this run started: the menu bar's deadline counts from its exec.
    pub started: std::time::Instant,
}

/// One run's view of a host: each URL is probed once, however many checks ask.
///
/// Harnesses on one Mac share a memory server, and the host link asks about it
/// too. A server that hangs costs a full probe timeout per question, and the
/// menu bar stops a probe at 25 s, so asking once is what keeps the run inside
/// it. Built fresh for every [`examine`]: a re-probe after a fix must ask
/// again. Bounded by the number of distinct URLs the plan names.
struct OncePerUrl<'h, H> {
    host: &'h mut H,
    seen: BTreeMap<String, Reach>,
}

impl<H: Host + Send> Host for OncePerUrl<'_, H> {
    async fn reach(&mut self, url: &str) -> Reach {
        if let Some(seen) = self.seen.get(url) {
            return seen.clone();
        }
        let reach = self.host.reach(url).await;
        self.seen.insert(url.to_owned(), reach.clone());
        reach
    }

    fn running(&mut self, port: u16) -> Option<Running> {
        self.host.running(port)
    }

    fn os(&self) -> HostOs {
        self.host.os()
    }

    fn uid(&self) -> u32 {
        self.host.uid()
    }

    fn system_root(&self) -> PathBuf {
        self.host.system_root()
    }

    async fn plan(&mut self, home: &Path, harnesses: &[String]) -> Result<Plan, String> {
        self.host.plan(home, harnesses).await
    }

    fn job(&mut self, label: &str) -> Job {
        self.host.job(label)
    }

    fn process(&mut self, pid: u32) -> Option<Running> {
        self.host.process(pid)
    }

    fn fingerprint(&mut self, key: &Path) -> Result<String, String> {
        self.host.fingerprint(key)
    }

    async fn standing(&mut self, probe: &GatewayProbe) -> DeviceStanding {
        self.host.standing(probe).await
    }

    fn apply(&mut self, step: &contract::Step) -> Result<String, String> {
        self.host.apply(step)
    }

    fn pause(&mut self, duration: Duration) {
        self.host.pause(duration);
    }

    fn elapsed(&self) -> Duration {
        self.host.elapsed()
    }
}

impl Host for LocalHost {
    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn os(&self) -> HostOs {
        HostOs::current()
    }

    fn uid(&self) -> u32 {
        self.uid
    }

    fn system_root(&self) -> PathBuf {
        self.system_root.clone()
    }

    async fn plan(&mut self, home: &Path, harnesses: &[String]) -> Result<Plan, String> {
        read_plan(home, harnesses).await
    }

    fn job(&mut self, label: &str) -> Job {
        launchd_job(self.uid, label)
    }

    fn process(&mut self, pid: u32) -> Option<Running> {
        Some(Running {
            pid,
            started: process_started(pid)?,
            binary: process_binary(pid)?,
        })
    }

    fn fingerprint(&mut self, key: &Path) -> Result<String, String> {
        let identity = ferrosa_memory_core::device_key::load_identity(key)
            .map_err(|error| error.to_string())?;
        Ok(identity.public_identity().public_key_fingerprint.0)
    }

    async fn standing(&mut self, probe: &GatewayProbe) -> DeviceStanding {
        gateway_standing(probe).await
    }

    fn apply(&mut self, step: &contract::Step) -> Result<String, String> {
        apply_locally(self.uid, step)
    }

    fn pause(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
    async fn reach(&mut self, url: &str) -> Reach {
        // A doctor must answer while the operator is looking at it; a hung
        // socket is a "does not answer", not a reason to wait a minute.
        let Ok(client) = crate::http_client().timeout(Duration::from_secs(4)).build() else {
            return Reach::Down {
                detail: "could not build an HTTP client".to_owned(),
            };
        };
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "fmem-doctor", "version": env!("CARGO_PKG_VERSION") },
            },
        });
        let response = match client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Reach::Down {
                    detail: "timed out".to_owned(),
                };
            }
            Err(error) if error.is_connect() => {
                return Reach::Down {
                    detail: "connection refused".to_owned(),
                };
            }
            Err(error) => {
                return Reach::Down {
                    detail: error.to_string(),
                };
            }
        };

        // The endpoint is there and is asking for credentials. That is a memory
        // server -- the credentials, not the wiring, are what is missing.
        if matches!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return Reach::Answers { version: None };
        }
        if !response.status().is_success() {
            return Reach::NotMemory {
                detail: format!("HTTP {}", response.status()),
            };
        }
        let Ok(body) = response.text().await else {
            return Reach::NotMemory {
                detail: "the body could not be read".to_owned(),
            };
        };
        let envelope = match mcp::parse_rpc_body(body.as_bytes()) {
            Ok(envelope) => envelope,
            Err(McpError::Protocol { detail }) => return Reach::NotMemory { detail },
            Err(error) => {
                return Reach::NotMemory {
                    detail: error.to_string(),
                };
            }
        };
        let Some(result) = envelope.get("result") else {
            return Reach::NotMemory {
                detail: "answered, but not with a JSON-RPC result".to_owned(),
            };
        };
        Reach::Answers {
            version: result
                .get("serverInfo")
                .and_then(|info| info.get("version"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
        }
    }

    fn running(&mut self, port: u16) -> Option<Running> {
        let pid = listener_pid(port)?;
        let started = process_started(pid)?;
        let binary = process_binary(pid)?;
        Some(Running {
            pid,
            started,
            binary,
        })
    }
}

/// The pid listening on `port`, if one is.
fn listener_pid(port: u16) -> Option<u32> {
    let output = Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"])
        .output()
        .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()?
        .trim()
        .parse()
        .ok()
}

/// When `pid` started, from `ps`.
fn process_started(pid: u32) -> Option<SystemTime> {
    let output = Command::new("ps")
        .args(["-o", "lstart=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let civil = jiff::civil::DateTime::strptime("%a %b %e %T %Y", &text).ok()?;
    // `lstart` is a local wall-clock time. Take the earlier instant of a
    // fall-back hour, as `chrono`'s `.earliest()` did; a spring-forward gap has
    // no instant and yields `None`.
    let local = jiff::tz::TimeZone::system()
        .to_ambiguous_zoned_datetime(civil)
        .earlier()
        .ok()?;
    SystemTime::try_from(local).ok()
}

/// The binary `pid` was started from, from `lsof`'s `txt` entry.
fn process_binary(pid: u32) -> Option<PathBuf> {
    let output = Command::new("lsof")
        .args(["-p", &pid.to_string(), "-Fn"])
        .output()
        .ok()?;
    let mut in_txt = false;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(kind) = line.strip_prefix('f') {
            in_txt = kind == "txt";
            continue;
        }
        if in_txt
            && let Some(path) = line.strip_prefix('n')
            && path.starts_with('/')
        {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// What `launchctl print gui/<uid>/<label>` says about a job.
///
/// Exit 113, or launchctl's "Could not find service" text, means not loaded.
/// Any OTHER failure is `Unknown`: reading it as "not loaded" would bootstrap
/// a job on evidence that says nothing about it (the installer's
/// `probe_loaded` makes the same distinction).
fn launchd_job(uid: u32, label: &str) -> Job {
    let target = format!("gui/{uid}/{label}");
    let output = match Command::new("/bin/launchctl")
        .args(["print", &target])
        .output()
    {
        Ok(output) => output,
        Err(error) => return Job::Unknown(format!("could not run launchctl: {error}")),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        return Job::Loaded {
            pid: pid_in_print(&stdout),
        };
    }
    let not_found = output.status.code() == Some(113)
        || stderr.contains("Could not find service")
        || stdout.contains("Could not find service");
    if not_found {
        return Job::NotLoaded;
    }
    Job::Unknown(format!(
        "launchctl print {target} exited {}: {}",
        output
            .status
            .code()
            .map_or_else(|| "on a signal".to_owned(), |code| code.to_string()),
        stderr.lines().next().unwrap_or("").trim()
    ))
}

/// The `pid = N` line of `launchctl print` output, if the job has a process.
fn pid_in_print(text: &str) -> Option<u32> {
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("pid = "))
        .and_then(|pid| pid.trim().parse().ok())
}

/// Ask the enrollment's gateway about this device, signing with its own key:
/// `GET /v1/devices`, the same roster `fmem devices` and the menu bar's
/// approval check read.
async fn gateway_standing(probe: &GatewayProbe) -> DeviceStanding {
    let identity = match ferrosa_memory_core::device_key::load_identity(&probe.key) {
        Ok(identity) => identity,
        Err(error) => {
            return DeviceStanding::Unknown(format!(
                "cannot read {} to sign with: {error}",
                probe.key.display()
            ));
        }
    };
    let path = "/v1/devices";
    let Ok(now) = SystemTime::now().duration_since(std::time::UNIX_EPOCH) else {
        return DeviceStanding::Unknown("the system clock is before 1970".to_owned());
    };
    let Ok(timestamp) = i64::try_from(now.as_secs()) else {
        return DeviceStanding::Unknown("the system clock is out of range".to_owned());
    };
    let nonce = uuid::Uuid::new_v4().to_string();
    let signed = ferrosa_memory_core::device_request::sign_request(
        &identity, "GET", path, b"", timestamp, &nonce,
    );
    let client = match crate::http_client().timeout(Duration::from_secs(5)).build() {
        Ok(client) => client,
        Err(error) => return DeviceStanding::Unknown(format!("no HTTP client: {error}")),
    };
    let url = format!("{}{path}", probe.gateway.trim_end_matches('/'));
    let request = signed
        .pairs()
        .into_iter()
        .fold(client.get(&url), |request, (name, value)| {
            request.header(name, value)
        });
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return DeviceStanding::Unknown(format!("GET {url}: {error}")),
    };
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return DeviceStanding::Revoked(format!(
            "{url} refuses this device key ({status}): it is unknown to the gateway or revoked"
        ));
    }
    if !status.is_success() {
        // 403 is also how a device still awaiting approval is answered, which
        // is not a revocation.
        return DeviceStanding::Unknown(format!("{url} answered {status}"));
    }
    match response.json::<Vec<serde_json::Value>>().await {
        Ok(devices) => standing_in(&devices, &probe.device_id, &url),
        Err(error) => DeviceStanding::Unknown(format!("{url} sent no device list: {error}")),
    }
}

/// This device's standing in a gateway's device roster.
fn standing_in(devices: &[serde_json::Value], device_id: &str, url: &str) -> DeviceStanding {
    let own = devices.iter().find(|device| {
        device
            .get("device_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| id.eq_ignore_ascii_case(device_id))
    });
    let Some(own) = own else {
        return DeviceStanding::Unknown(format!("{url} does not list device {device_id}"));
    };
    match own.get("revoked_at") {
        Some(serde_json::Value::Null) => DeviceStanding::Accepted,
        Some(when) => DeviceStanding::Revoked(format!(
            "{url} lists device {device_id} as revoked at {when}"
        )),
        None => DeviceStanding::Unknown(format!(
            "{url} lists device {device_id} without revoked_at, so whether it is revoked is not reported"
        )),
    }
}

/// Run one repair step on the real machine.
fn apply_locally(uid: u32, step: &contract::Step) -> Result<String, String> {
    use contract::Step;
    match step {
        Step::Bootstrap { plist } => run_checked(
            Command::new("/bin/launchctl")
                .arg("bootstrap")
                .arg(format!("gui/{uid}"))
                .arg(plist),
            &format!("loaded {}", plist.display()),
        ),
        Step::Kickstart { label, restart } => {
            let mut command = Command::new("/bin/launchctl");
            command.arg("kickstart");
            if *restart {
                command.arg("-k");
            }
            command.arg(format!("gui/{uid}/{label}"));
            let verb = if *restart { "restarted" } else { "started" };
            run_checked(&mut command, &format!("{verb} {label}"))
        }
        Step::InstallAgents { menubar } => run_checked(
            Command::new(menubar).arg("--install-agents"),
            "reinstalled and reloaded the Ferrosa launch agents",
        ),
        Step::HarnessSetup { harness, home } => {
            let fmem = std::env::current_exe()
                .map_err(|error| format!("cannot find this fmem binary to run setup: {error}"))?;
            run_checked(
                Command::new(fmem)
                    .args(["harness", "setup", "--harness", harness, "--home"])
                    .arg(home)
                    .arg("--yes"),
                &format!("ran fmem harness setup for {harness}"),
            )
        }
        Step::InstallSkills { .. } | Step::ForgetEnrollment { .. } | Step::RemoveKey { .. } => {
            apply_file_step(step)
        }
    }
}

/// Run a command; success is its exit status, never assumed.
fn run_checked(command: &mut Command, done: &str) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("could not run {command:?}: {error}"))?;
    if output.status.success() {
        return Ok(done.to_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let said = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    Err(format!(
        "{command:?} exited {}: {}",
        output
            .status
            .code()
            .map_or_else(|| "on a signal".to_owned(), |code| code.to_string()),
        said.lines().next().unwrap_or("it said nothing").trim()
    ))
}

/// The repair steps that only touch files. Shared by every [`Host`], so the
/// fixtures exercise the same code the real machine runs.
pub(crate) fn apply_file_step(step: &contract::Step) -> Result<String, String> {
    use contract::Step;
    match step {
        Step::InstallSkills { source, dir } => install_skills(source, dir),
        Step::ForgetEnrollment { port, record } => {
            let system = crate::system::MemorySystem {
                port: *port,
                config_path: None,
            };
            let root = record
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .ok_or_else(|| {
                    format!("{} is not under <root>/config/devices", record.display())
                })?;
            crate::enrollment::remove(root, &system, record).map_err(|error| error.to_string())?;
            Ok(format!("forgot the enrollment record {}", record.display()))
        }
        Step::RemoveKey { key } => match std::fs::remove_file(key) {
            Ok(()) => Ok(format!("removed the device key {}", key.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(format!("{} was already gone", key.display()))
            }
            Err(error) => Err(format!("could not remove {}: {error}", key.display())),
        },
        other => Err(format!("{other:?} is not a file step")),
    }
}

/// Copy each bundled skill missing from `dir` out of `source`. Never touches a
/// skill already in `dir`, so running it twice changes nothing.
fn install_skills(source: &Path, dir: &Path) -> Result<String, String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("creating {}: {error}", dir.display()))?;
    let mut installed = Vec::new();
    for skill in BUNDLED_SKILLS {
        let to = dir.join(skill);
        if to.is_dir() {
            continue;
        }
        let from = source.join(skill);
        if !from.is_dir() {
            return Err(format!(
                "the skill bundle has no {skill} ({} does not exist)",
                from.display()
            ));
        }
        // Staged and renamed: a copy that fails half way must not leave a
        // directory the skills link (and the next run) reads as installed.
        let staging = dir.join(format!(".{skill}.partial"));
        if staging.exists() {
            std::fs::remove_dir_all(&staging)
                .map_err(|error| format!("clearing {}: {error}", staging.display()))?;
        }
        copy_tree(&from, &staging)?;
        std::fs::rename(&staging, &to).map_err(|error| {
            format!("moving {} to {}: {error}", staging.display(), to.display())
        })?;
        installed.push(*skill);
    }
    if installed.is_empty() {
        return Ok(format!(
            "every bundled skill was already in {}",
            dir.display()
        ));
    }
    Ok(format!(
        "installed {} into {}",
        installed.join(", "),
        dir.display()
    ))
}

/// Copy a directory tree, refusing symlinks rather than following them out of
/// the bundle. Bounded by the bundle's own depth.
fn copy_tree(from: &Path, to: &Path) -> Result<(), String> {
    const MAX_DEPTH: usize = 16;
    let mut stack = vec![(from.to_path_buf(), to.to_path_buf(), 0usize)];
    while let Some((source, dest, depth)) = stack.pop() {
        if depth > MAX_DEPTH {
            return Err(format!(
                "{} nests deeper than {MAX_DEPTH}",
                source.display()
            ));
        }
        std::fs::create_dir_all(&dest)
            .map_err(|error| format!("creating {}: {error}", dest.display()))?;
        let entries = std::fs::read_dir(&source)
            .map_err(|error| format!("reading {}: {error}", source.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("reading {}: {error}", source.display()))?;
            let kind = entry
                .file_type()
                .map_err(|error| format!("reading {}: {error}", entry.path().display()))?;
            let target = dest.join(entry.file_name());
            if kind.is_dir() {
                stack.push((entry.path(), target, depth + 1));
            } else if kind.is_file() {
                std::fs::copy(entry.path(), &target).map_err(|error| {
                    format!(
                        "copying {} to {}: {error}",
                        entry.path().display(),
                        target.display()
                    )
                })?;
            } else {
                return Err(format!(
                    "{} is not a plain file or directory",
                    entry.path().display()
                ));
            }
        }
    }
    Ok(())
}

// ─── The coordinator's plan: harnesses, their files, their services ──────────

/// The part of `ferrosa.harness-plan/1` this reads.
///
/// Only what the diagnosis acts on is named; an additive change on the
/// coordinator's side does not break the doctor.
#[derive(Debug, Default, Clone, Deserialize)]
pub struct Plan {
    /// Every harness the coordinator found or was asked for.
    #[serde(default)]
    pub agents: Vec<Agent>,
}

/// One harness, as the coordinator describes it.
#[derive(Debug, Clone, Deserialize)]
pub struct Agent {
    /// The coordinator's id, e.g. `claude-code`.
    pub id: String,
    /// What to call it on screen.
    #[serde(default)]
    pub display_name: String,
    /// Its services, by the plan's names.
    #[serde(default)]
    pub services: BTreeMap<String, Service>,
}

impl Agent {
    /// What to call this harness on screen.
    #[must_use]
    pub fn display(&self) -> &str {
        if self.display_name.is_empty() {
            &self.id
        } else {
            &self.display_name
        }
    }
}

/// One service, as the plan found it.
#[derive(Debug, Clone, Deserialize)]
pub struct Service {
    /// `on`, `off` or `unsupported`.
    #[serde(default)]
    pub current: String,
    /// The file or directory it lives in, when the plan names one.
    #[serde(default)]
    pub path: Option<String>,
}

/// How long the coordinator may take to plan. It answers in well under a
/// second; the bound keeps a hung one inside the menu bar's 25 s probe
/// deadline beside the memory (4 s) and gateway (5 s) probes.
const PLAN_TIMEOUT: Duration = Duration::from_secs(8);

/// Read the coordinator's plan for these harnesses under this home.
///
/// # Errors
///
/// The coordinator is missing, or too old to know `harness`, or refused.
pub async fn read_plan(home: &Path, harnesses: &[String]) -> Result<Plan, String> {
    let coordinator = find_coordinator(home)?;
    let mut command = tokio::process::Command::new(&coordinator);
    command
        .arg("harness")
        .arg("plan")
        .arg("--format")
        .arg("json");
    for harness in harnesses {
        command.arg("--harness").arg(harness);
    }
    command
        .arg("--home")
        .arg(home)
        .stdin(std::process::Stdio::null())
        // A timed-out plan drops the future; this kills the coordinator with it.
        .kill_on_drop(true);
    let output = match tokio::time::timeout(PLAN_TIMEOUT, command.output()).await {
        Ok(output) => {
            output.map_err(|error| format!("could not run {}: {error}", coordinator.display()))?
        }
        Err(_) => {
            return Err(format!(
                "{} did not answer within {} s, so it was stopped and the harnesses were not \
                 checked",
                coordinator.display(),
                PLAN_TIMEOUT.as_secs()
            ));
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let said = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        // Only the first line: a coordinator that does not know `harness` answers
        // with its whole usage page, and a diagnosis should read as a sentence.
        let first = said.lines().next().unwrap_or("it said nothing");
        let older = first.contains("unrecognised argument")
            || first.contains("unrecognized argument")
            || first.contains("unknown subcommand");
        let hint = if older {
            " -- that coordinator is older than this build of fmem, and upgrading it is what \
             makes its harness list readable"
        } else {
            ""
        };
        return Err(format!(
            "{} could not plan: {first}{hint}",
            coordinator.display()
        ));
    }
    let body = String::from_utf8_lossy(&output.stdout);
    if body.trim().is_empty() {
        return Ok(Plan::default());
    }
    serde_json::from_str(&body).map_err(|error| {
        format!(
            "{} did not print a harness plan: {error}",
            coordinator.display()
        )
    })
}

/// The coordinator: on `PATH`, else where the product installs it.
fn find_coordinator(home: &Path) -> Result<PathBuf, String> {
    const NAME: &str = "ferrosa-coordinator";
    if let Some(found) = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .and_then(|dirs| {
            dirs.into_iter()
                .map(|dir| dir.join(NAME))
                .find(|candidate| candidate.is_file())
        })
    {
        return Ok(found);
    }
    let installed = home.join(".ferrosa").join("bin").join(NAME);
    if installed.is_file() {
        return Ok(installed);
    }
    Err(format!(
        "{NAME} is not installed: looked on PATH and at {}. It is what knows which \
         harnesses this home has; without it there is nothing to diagnose.",
        installed.display()
    ))
}

// ─── The diagnosis ───────────────────────────────────────────────────────────

/// The address a harness entry names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Address {
    /// An HTTP endpoint, for a harness that reaches the server over HTTP.
    url: Option<String>,
    /// A program to run, for a harness that spawns the server over stdio.
    program: Option<PathBuf>,
    /// Its arguments, for the message.
    args: Vec<String>,
}

/// What the harness's own configuration holds.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Entry {
    /// No entry, and why: the file is absent, or it holds no `ferrosa-memory`.
    Missing {
        /// Where it was looked for.
        file: PathBuf,
        /// Which of the two it was.
        why: String,
    },
    /// An entry, with the address it names.
    Found {
        /// The file it came from.
        file: PathBuf,
        /// What it names.
        address: Address,
    },
    /// A file this build cannot read.
    Unreadable {
        /// The file.
        file: PathBuf,
        /// Why not.
        detail: String,
    },
}

/// Walk every harness in the plan and report.
///
/// Generic over the host facts so a fixture can pin them; the CLI instantiates
/// it with [`LocalHost`].
pub async fn diagnose<H: Host>(plan: &Plan, home: &Path, host: &mut H) -> Vec<Report> {
    let mut reports = Vec::new();
    for agent in &plan.agents {
        reports.push(diagnose_one(agent, home, host).await);
    }
    reports
}

/// Walk one harness's chain, stopping at the first break.
async fn diagnose_one<H: Host>(agent: &Agent, home: &Path, host: &mut H) -> Report {
    let entry = read_entry(agent, home);
    let host_endpoint = host_endpoint(home);
    let mut findings: Vec<Finding> = Vec::new();
    // What the server link actually probed, so the config link can reuse the
    // answer instead of opening a second socket to the same address.
    let mut probed: Option<(String, Reach)> = None;

    for link in Link::CHAIN {
        let finding = match link {
            Link::Server => {
                let (finding, seen) = server_link(&entry, host_endpoint.as_deref(), host).await;
                probed = seen;
                finding
            }
            Link::Config => config_link(&entry, probed.as_ref(), &agent.id, host).await,
            Link::Paths => paths_link(&entry),
            Link::Hooks => hooks_link(agent, home),
            Link::Skills => skills_link(agent, home),
            Link::Versions => versions_link(&entry, home, probed.as_ref()),
            Link::Process => process_link(probed.as_ref(), host),
            // Not in CHAIN: the host link is walked once per machine, not per
            // harness. Reaching it here would be a CHAIN edit, said loudly.
            Link::Host => Finding {
                link,
                verdict: Verdict::CannotTell,
                detail: "the host link is not part of a harness's chain".to_owned(),
            },
        };
        let broken = finding.verdict == Verdict::Broken;
        findings.push(finding);
        if broken {
            for later in Link::CHAIN
                .iter()
                .filter(|later| later.index() > link.index())
            {
                findings.push(Finding {
                    link: *later,
                    verdict: Verdict::CannotTell,
                    detail: format!("not reached: the {} link is broken", link.label()),
                });
            }
            break;
        }
    }

    let verdict = overall(&findings);
    Report {
        id: agent.id.clone(),
        display: agent.display().to_owned(),
        verdict,
        links: findings,
    }
}

/// A harness is broken if any link is; unknown if none is and one is unknown.
fn overall(findings: &[Finding]) -> Verdict {
    if findings.iter().any(|f| f.verdict == Verdict::Broken) {
        return Verdict::Broken;
    }
    if findings.iter().any(|f| f.verdict == Verdict::CannotTell) {
        return Verdict::CannotTell;
    }
    Verdict::Ok
}

/// Link 1: the memory server this host should reach answers at all.
async fn server_link<H: Host>(
    entry: &Entry,
    host_endpoint: Option<&str>,
    host: &mut H,
) -> (Finding, Option<(String, Reach)>) {
    // A harness entry that names a URL is the address to test: it is the one
    // that harness will actually call. With no entry, the address this host's
    // hooks use is what memory *should* be reaching.
    let address = match entry {
        Entry::Found { address, .. } => address.url.clone(),
        _ => None,
    }
    .or_else(|| host_endpoint.map(str::to_owned));

    let Some(url) = address else {
        return (
            Finding {
                link: Link::Server,
                verdict: Verdict::CannotTell,
                detail: format!(
                    "cannot tell which memory server this host should use: the harness has no \
                     entry and neither {} nor a local system names one",
                    mcp::ENV_URL
                ),
            },
            None,
        );
    };

    let reach = host.reach(&url).await;
    let finding = match &reach {
        Reach::Answers { version } => Finding {
            link: Link::Server,
            verdict: Verdict::Ok,
            detail: match version {
                Some(version) => format!("{url} answered (build {version})"),
                None => format!("{url} answered"),
            },
        },
        Reach::Down { detail } => Finding {
            link: Link::Server,
            verdict: Verdict::Broken,
            detail: format!(
                "{url} does not answer ({detail}); memory calls from this harness will fail"
            ),
        },
        Reach::NotMemory { detail } => Finding {
            link: Link::Server,
            verdict: Verdict::Broken,
            detail: format!("{url} answers, but not as a memory server ({detail})"),
        },
    };
    let seen = matches!(reach, Reach::Answers { .. }).then(|| (url.clone(), reach.clone()));
    (finding, seen.or(Some((url, reach))))
}

/// Link 2: the harness has an entry, and it points at something that answers.
async fn config_link<H: Host>(
    entry: &Entry,
    probed: Option<&(String, Reach)>,
    harness: &str,
    host: &mut H,
) -> Finding {
    match entry {
        Entry::Missing { file, why } => Finding {
            link: Link::Config,
            verdict: Verdict::Broken,
            detail: format!(
                "no `{ENTRY_KEY}` entry in {}: {why}. The server is fine; nothing tells this \
                 harness about it. Run `fmem harness setup --harness {harness}`",
                file.display()
            ),
        },
        Entry::Unreadable { file, detail } => Finding {
            link: Link::Config,
            verdict: Verdict::CannotTell,
            detail: format!("cannot read {}: {detail}", file.display()),
        },
        Entry::Found { file, address } => match &address.url {
            None => {
                let program = address.program.as_ref().map_or_else(
                    || "(no program named)".to_owned(),
                    |program| program.display().to_string(),
                );
                let args = if address.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", address.args.join(" "))
                };
                Finding {
                    link: Link::Config,
                    verdict: Verdict::Ok,
                    detail: format!(
                        "`{ENTRY_KEY}` runs {program}{args} through stdio in {}",
                        file.display()
                    ),
                }
            }
            Some(url) => {
                let reach = match probed.filter(|(seen, _)| seen == url) {
                    Some((_, reach)) => reach.clone(),
                    None => host.reach(url).await,
                };
                match reach {
                    Reach::Answers { .. } => Finding {
                        link: Link::Config,
                        verdict: Verdict::Ok,
                        detail: format!("`{ENTRY_KEY}` in {} points at {url}", file.display()),
                    },
                    Reach::Down { detail } => Finding {
                        link: Link::Config,
                        verdict: Verdict::Broken,
                        detail: format!(
                            "`{ENTRY_KEY}` in {} points at {url}, which does not answer \
                             ({detail}) -- the entry names a dead address",
                            file.display()
                        ),
                    },
                    Reach::NotMemory { detail } => Finding {
                        link: Link::Config,
                        verdict: Verdict::Broken,
                        detail: format!(
                            "`{ENTRY_KEY}` in {} points at {url}, which answers ({detail}) but is \
                             not a memory server -- the entry names the wrong address",
                            file.display()
                        ),
                    },
                }
            }
        },
    }
}

/// Link 3: what the entry names exists and is executable.
fn paths_link(entry: &Entry) -> Finding {
    let Entry::Found { address, .. } = entry else {
        // The config link has already stopped the walk when there is no entry.
        return Finding {
            link: Link::Paths,
            verdict: Verdict::CannotTell,
            detail: "no entry to check paths against".to_owned(),
        };
    };
    let Some(program) = &address.program else {
        return Finding {
            link: Link::Paths,
            verdict: Verdict::Ok,
            detail: "the entry is an HTTP endpoint: there is no local program to run".to_owned(),
        };
    };
    if !program.is_file() {
        return Finding {
            link: Link::Paths,
            verdict: Verdict::Broken,
            detail: format!(
                "the entry runs {}, which does not exist. Reinstall the memory binary, then \
                 re-run `fmem harness setup` for this harness",
                program.display()
            ),
        };
    }
    if !is_executable(program) {
        return Finding {
            link: Link::Paths,
            verdict: Verdict::Broken,
            detail: format!(
                "the entry runs {}, which exists but is not executable",
                program.display()
            ),
        };
    }
    Finding {
        link: Link::Paths,
        verdict: Verdict::Ok,
        detail: format!("{} exists and is executable", program.display()),
    }
}

/// Whether this path may be run.
fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Link 4: the lifecycle hooks are registered and their wrappers run.
fn hooks_link(agent: &Agent, home: &Path) -> Finding {
    let Some(service) = agent.services.get(HOOKS_SERVICE) else {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::CannotTell,
            detail: "the plan does not report hooks for this harness".to_owned(),
        };
    };
    if service.current == "unsupported" {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::Ok,
            detail: "this harness has no lifecycle hooks: memory works through MCP alone"
                .to_owned(),
        };
    }
    let Some(path) = service.path.as_deref() else {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::CannotTell,
            detail: "the plan names no hook settings file for this harness".to_owned(),
        };
    };
    let file = expand(path, home);
    let Ok(body) = std::fs::read_to_string(&file) else {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::Broken,
            detail: format!(
                "{} does not exist, so no hook was ever registered: the hook installer never \
                 ran for this harness. Run `fmem harness setup --harness {}`",
                file.display(),
                agent.id
            ),
        };
    };

    let commands = match settings_commands(&file, &body) {
        Ok(commands) => commands,
        Err(detail) => {
            return Finding {
                link: Link::Hooks,
                verdict: Verdict::CannotTell,
                detail: format!("cannot read {}: {detail}", file.display()),
            };
        }
    };
    let wrappers: Vec<String> = commands
        .iter()
        .flat_map(|command| hook_wrappers(command))
        .collect();
    if wrappers.is_empty() {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::Broken,
            detail: format!(
                "{} holds no Ferrosa hook: the file exists but nothing in it runs memory",
                file.display()
            ),
        };
    }

    let mut missing: Vec<String> = Vec::new();
    for wrapper in &wrappers {
        let path = expand(wrapper, home);
        if !is_executable(&path) {
            missing.push(path.display().to_string());
        }
    }
    if !missing.is_empty() {
        return Finding {
            link: Link::Hooks,
            verdict: Verdict::Broken,
            detail: format!(
                "{} hook wrapper(s) registered in {} cannot run: {}",
                missing.len(),
                file.display(),
                missing.join(", ")
            ),
        };
    }
    Finding {
        link: Link::Hooks,
        verdict: Verdict::Ok,
        detail: format!(
            "{} Ferrosa hook wrapper(s) registered in {}, all present and executable",
            wrappers.len(),
            file.display()
        ),
    }
}

/// Every command string in a settings file, by its format.
fn settings_commands(file: &Path, body: &str) -> Result<Vec<String>, String> {
    let mut commands = Vec::new();
    match file.extension().and_then(|ext| ext.to_str()) {
        Some("json") => {
            let value: serde_json::Value =
                serde_json::from_str(body).map_err(|error| format!("not valid JSON: {error}"))?;
            collect_commands(&value, &mut commands);
        }
        Some("toml") => {
            let value: toml::Value =
                toml::from_str(body).map_err(|error| format!("not valid TOML: {error}"))?;
            let as_json = serde_json::to_value(&value)
                .map_err(|error| format!("could not read it: {error}"))?;
            collect_commands(&as_json, &mut commands);
        }
        // Hermes keeps this in YAML, and this build has no YAML parser. A
        // hand-rolled scan would find no hook in a file full of them and report
        // the harness as unwired.
        _ => return Err("this build has no parser for its format".to_owned()),
    }
    Ok(commands)
}

/// Every `command` string anywhere in a settings tree.
fn collect_commands(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                if key == "command"
                    && let Some(command) = item.as_str()
                {
                    out.push(command.to_owned());
                }
                collect_commands(item, out);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_commands(item, out);
            }
        }
        _ => {}
    }
}

/// The Ferrosa wrapper paths a hook command names.
fn hook_wrappers(command: &str) -> Vec<String> {
    command
        .split_whitespace()
        .filter(|token| token.starts_with('/') || token.starts_with('~'))
        .filter(|token| {
            token.contains("ferrosa")
                || token.ends_with("-session-start.sh")
                || token.ends_with("-recall.sh")
                || token.ends_with("-ingest-turn.sh")
        })
        .map(|token| (*token).to_owned())
        .collect()
}

/// Link 5: the bundled skill set is whole.
fn skills_link(agent: &Agent, home: &Path) -> Finding {
    let Some(service) = agent.services.get(SKILLS_SERVICE) else {
        return Finding {
            link: Link::Skills,
            verdict: Verdict::CannotTell,
            detail: "the plan does not report skills for this harness".to_owned(),
        };
    };
    if service.current == "unsupported" {
        return Finding {
            link: Link::Skills,
            verdict: Verdict::Ok,
            detail: "this harness has no skill directory".to_owned(),
        };
    }
    let Some(path) = service.path.as_deref() else {
        return Finding {
            link: Link::Skills,
            verdict: Verdict::CannotTell,
            detail: "the plan names no skill directory for this harness".to_owned(),
        };
    };
    let dir = skills_root(&expand(path, home));
    let missing: Vec<&str> = BUNDLED_SKILLS
        .iter()
        .copied()
        .filter(|skill| !dir.join(skill).is_dir())
        .collect();
    if missing.is_empty() {
        return Finding {
            link: Link::Skills,
            verdict: Verdict::Ok,
            detail: format!(
                "all {} bundled skills are in {}",
                BUNDLED_SKILLS.len(),
                dir.display()
            ),
        };
    }
    let remedy = if dir.is_dir() {
        format!(
            "from a ferrosa-memory checkout, run `cp -R skills/* {}/`",
            dir.display()
        )
    } else {
        format!(
            "{} does not exist; from a ferrosa-memory checkout, run `mkdir -p {} && cp -R skills/* {}/`",
            dir.display(),
            dir.display(),
            dir.display()
        )
    };
    Finding {
        link: Link::Skills,
        verdict: Verdict::Broken,
        detail: format!(
            "{} of {} bundled skills are missing from {}: {}. {remedy}",
            missing.len(),
            BUNDLED_SKILLS.len(),
            dir.display(),
            missing.join(", ")
        ),
    }
}

/// The skills directory the plan names for this harness, if it has one.
fn skills_dir(agent: &Agent, home: &Path) -> Option<PathBuf> {
    let service = agent.services.get(SKILLS_SERVICE)?;
    if service.current == "unsupported" {
        return None;
    }
    Some(skills_root(&expand(service.path.as_deref()?, home)))
}

/// The directory the bundled skills sit in.
///
/// The coordinator's plan names the marker skill's own directory
/// (`~/.claude/skills/memory-session-start/`), because that is the one whose
/// presence says "skills on". The set is its siblings, so a path whose last
/// component is a bundled skill is read as its parent.
fn skills_root(dir: &Path) -> PathBuf {
    let names_a_skill = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| BUNDLED_SKILLS.contains(&name));
    match dir.parent() {
        Some(parent) if names_a_skill => parent.to_path_buf(),
        _ => dir.to_path_buf(),
    }
}

/// Link 6: the config's build and the server's build agree.
fn versions_link(entry: &Entry, home: &Path, probed: Option<&(String, Reach)>) -> Finding {
    let server = match probed {
        Some((
            _,
            Reach::Answers {
                version: Some(version),
            },
        )) => version.clone(),
        _ => {
            return Finding {
                link: Link::Versions,
                verdict: Verdict::CannotTell,
                detail: "the server did not report a build, so there is nothing to compare"
                    .to_owned(),
            };
        }
    };

    let config_build = match entry {
        Entry::Found { address, .. } => address
            .program
            .as_ref()
            .and_then(|program| version_of(program)),
        _ => None,
    }
    .or_else(|| {
        // An HTTP entry names no binary of its own, so the build it was written
        // against is the installed one.
        ["ferrosa-memory-mcp", "ferrosa-memory"]
            .iter()
            .find_map(|name| version_of(&home.join(".ferrosa").join("bin").join(name)))
    });

    let Some(config_build) = config_build else {
        return Finding {
            link: Link::Versions,
            verdict: Verdict::CannotTell,
            detail: format!(
                "the server reports {server}, but the build the config was written against \
                 could not be read"
            ),
        };
    };

    let (Some(config_numbers), Some(server_numbers)) =
        (version_numbers(&config_build), version_numbers(&server))
    else {
        return Finding {
            link: Link::Versions,
            verdict: Verdict::CannotTell,
            detail: format!(
                "cannot compare builds: the config names {config_build} and the server reports \
                 {server}"
            ),
        };
    };

    if config_numbers == server_numbers {
        return Finding {
            link: Link::Versions,
            verdict: Verdict::Ok,
            detail: format!(
                "the config's build ({config_build}) and the server's ({server}) agree"
            ),
        };
    }
    let older = if server_numbers < config_numbers {
        format!("the server ({server}) is older than the build the config names ({config_build})")
    } else {
        format!("the build the config names ({config_build}) is older than the server ({server})")
    };
    Finding {
        link: Link::Versions,
        verdict: Verdict::Broken,
        detail: format!(
            "{older}: tools added since then are answered with `unknown tool`. Upgrade the older \
             side so both agree"
        ),
    }
}

/// The version a program prints for `--version`.
fn version_of(program: &Path) -> Option<String> {
    let output = Command::new(program).arg("--version").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text.split_whitespace().find(|token| {
        token
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_digit())
    })?;
    Some(version.trim_start_matches('v').to_owned())
}

/// The leading numeric components of a version, for comparison.
fn version_numbers(version: &str) -> Option<Vec<u64>> {
    let core: String = version
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let numbers: Vec<u64> = core
        .split('.')
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect();
    (!numbers.is_empty()).then_some(numbers)
}

/// Link 7: the listener is not running a binary replaced under it.
fn process_link<H: Host>(probed: Option<&(String, Reach)>, host: &mut H) -> Finding {
    let Some(port) = probed.and_then(|(url, _)| port_of(url)) else {
        return Finding {
            link: Link::Process,
            verdict: Verdict::CannotTell,
            detail: "cannot tell which port to look for a listener on".to_owned(),
        };
    };
    let Some(running) = host.running(port) else {
        return Finding {
            link: Link::Process,
            verdict: Verdict::CannotTell,
            detail: format!("cannot see which process serves port {port}"),
        };
    };
    let started = format_time(running.started);
    if !running.binary.exists() {
        return Finding {
            link: Link::Process,
            verdict: Verdict::Broken,
            detail: format!(
                "the listener on port {port} (pid {}) started {started} from {}, which is gone \
                 from disk: the binary was replaced and the service was never restarted",
                running.pid,
                running.binary.display()
            ),
        };
    }
    let replaced = std::fs::metadata(&running.binary)
        .and_then(|metadata| metadata.modified())
        .ok();
    match replaced {
        Some(replaced) if replaced > running.started => Finding {
            link: Link::Process,
            verdict: Verdict::Broken,
            detail: format!(
                "the listener on port {port} (pid {}) started {started} but {} was replaced at \
                 {}: the running process is the old build. Restart the memory service so it \
                 loads the new one",
                running.pid,
                running.binary.display(),
                format_time(replaced)
            ),
        },
        Some(replaced) => Finding {
            link: Link::Process,
            verdict: Verdict::Ok,
            detail: format!(
                "the listener on port {port} (pid {}) started {started}; {} was last written {}",
                running.pid,
                running.binary.display(),
                format_time(replaced)
            ),
        },
        None => Finding {
            link: Link::Process,
            verdict: Verdict::CannotTell,
            detail: format!(
                "cannot read the modification time of {}",
                running.binary.display()
            ),
        },
    }
}

/// The port an endpoint URL names.
fn port_of(url: &str) -> Option<u16> {
    reqwest::Url::parse(url).ok()?.port_or_known_default()
}

/// A home-relative path, expanded.
fn expand(path: &str, home: &Path) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The time an operator can compare with the upgrade they remember.
fn format_time(time: SystemTime) -> String {
    jiff::ZonedDateTime::try_from(time).map_or_else(
        |_| "an unreadable time".to_owned(),
        |local| local.strftime("%Y-%m-%d %H:%M:%S").to_string(),
    )
}

/// The endpoint this host's hooks use, or the one local system it runs.
fn host_endpoint(home: &Path) -> Option<String> {
    let env_path = home.join(mcp::HOOK_ENV_RELATIVE);
    if let Ok(body) = std::fs::read_to_string(&env_path)
        && let Some(url) = mcp::parse_env_file(&body).get(mcp::ENV_URL)
        && !url.trim().is_empty()
    {
        return Some(url.clone());
    }
    let systems = servers::known_systems(&home.join(".ferrosa")).ok()?;
    let port = systems.first()?.port;
    Some(mcp::resolve_endpoint(None, None, port))
}

/// Read the harness's entry: what it names, or why there is none.
fn read_entry(agent: &Agent, home: &Path) -> Entry {
    let Some(service) = agent.services.get(MEMORY_SERVICE) else {
        return Entry::Unreadable {
            file: home.to_path_buf(),
            detail: "the plan does not name this harness's MCP config file".to_owned(),
        };
    };
    let Some(path) = service.path.as_deref() else {
        return Entry::Unreadable {
            file: home.to_path_buf(),
            detail: "the plan names no MCP config file for this harness".to_owned(),
        };
    };
    let file = expand(path, home);
    let body = match std::fs::read_to_string(&file) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Entry::Missing {
                file,
                why: "the file itself does not exist".to_owned(),
            };
        }
        Err(error) => {
            return Entry::Unreadable {
                file,
                detail: error.to_string(),
            };
        }
    };

    let entry = match file.extension().and_then(|ext| ext.to_str()) {
        Some("json") => {
            let value: serde_json::Value = match serde_json::from_str(&body) {
                Ok(value) => value,
                Err(error) => {
                    return Entry::Unreadable {
                        file,
                        detail: format!("not valid JSON: {error}"),
                    };
                }
            };
            value
                .get("mcpServers")
                .or_else(|| value.get("context_servers"))
                .and_then(|servers| servers.get(ENTRY_KEY))
                .cloned()
        }
        Some("toml") => match toml::from_str::<toml::Value>(&body) {
            Ok(value) => value
                .get("mcp_servers")
                .and_then(|servers| servers.get(ENTRY_KEY))
                .and_then(|entry| serde_json::to_value(entry).ok()),
            Err(error) => {
                return Entry::Unreadable {
                    file,
                    detail: format!("not valid TOML: {error}"),
                };
            }
        },
        _ => {
            return Entry::Unreadable {
                file,
                detail: "this build has no parser for its format".to_owned(),
            };
        }
    };

    let Some(entry) = entry else {
        return Entry::Missing {
            file,
            why: format!("it has no `{ENTRY_KEY}` server"),
        };
    };
    match address_of(&entry) {
        Some(address) => Entry::Found { file, address },
        None => Entry::Unreadable {
            file,
            detail: format!("the `{ENTRY_KEY}` entry names neither a `url` nor a `command`"),
        },
    }
}

/// The address an MCP server entry names.
fn address_of(entry: &serde_json::Value) -> Option<Address> {
    let url = entry
        .get("url")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    // Zed nests the program under `command.path`; every other shape puts it
    // directly in `command`.
    let (program, nested_args) = match entry.get("command") {
        Some(serde_json::Value::String(command)) => (Some(PathBuf::from(command)), Vec::new()),
        Some(serde_json::Value::Object(command)) => (
            command
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from),
            strings_of(command.get("args")),
        ),
        _ => (None, Vec::new()),
    };
    let args = {
        let top = strings_of(entry.get("args"));
        if top.is_empty() { nested_args } else { top }
    };
    if url.is_none() && program.is_none() {
        return None;
    }
    Some(Address { url, program, args })
}

/// The strings of a JSON array value.
fn strings_of(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

// ─── Running it ──────────────────────────────────────────────────────────────

/// What `fmem doctor` was asked for.
#[derive(Debug)]
pub struct Options {
    /// The home to inspect; `None` means this account's own.
    pub home: Option<PathBuf>,
    /// Harnesses to inspect; empty means every one the coordinator finds.
    pub harnesses: Vec<String>,
    /// Print JSON (contract schema 1) instead of the grouped report.
    pub json: bool,
    /// Apply fixes of this class, then re-probe. `None` writes nothing.
    pub fix: Option<contract::FixMode>,
    /// Where `/Library` is read from: `/` on a real machine.
    pub system_root: PathBuf,
}

/// Everything one run observed.
#[derive(Debug)]
pub struct Outcome {
    /// Every check, host first.
    pub findings: Vec<contract::Finding>,
    /// The per-harness chain, as before the contract.
    pub reports: Vec<Report>,
    /// Why there are no harness reports, when there are none.
    pub note: Option<String>,
}

impl Outcome {
    /// The contract body. `harnesses` and `note` are the pre-contract fields,
    /// kept for readers that predate schema 1.
    #[must_use]
    pub fn body(&self) -> serde_json::Value {
        let mut body = serde_json::Map::new();
        body.insert("schema".into(), serde_json::json!(contract::SCHEMA));
        body.insert(
            "verdict".into(),
            serde_json::json!(contract::overall(&self.findings)),
        );
        body.insert("findings".into(), serde_json::json!(self.findings));
        body.insert("harnesses".into(), serde_json::json!(self.reports));
        if let Some(note) = &self.note {
            body.insert("note".into(), serde_json::Value::String(note.clone()));
        }
        serde_json::Value::Object(body)
    }

    /// `0` nothing fails and nothing is unknown, `1` otherwise.
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        contract::exit_code(&self.findings)
    }
}

/// How often, and how long apart, a repaired run is re-probed while a fix
/// that ran still reads as failing: a restarted service takes a moment to
/// answer. Bounded, and every wait is said on stderr.
const SETTLE_TRIES: usize = 5;
const SETTLE_PAUSE: Duration = Duration::from_secs(2);

/// How long a `--fix` run may take. The menu bar stops fmem at 115 s and then
/// has no report to show (contract, "Transport: the lifecycle socket"); a run
/// that stops re-probing at 100 s still reports which fixes did not take.
const FIX_BUDGET: Duration = Duration::from_secs(100);

/// Probe everything once, asking each URL once (`OncePerUrl`).
pub async fn examine<H: Host + Send>(home: &Path, harnesses: &[String], host: &mut H) -> Outcome {
    let mut host = OncePerUrl {
        host,
        seen: BTreeMap::new(),
    };
    let host = &mut host;
    let mut findings = host_link::findings(home, host).await;
    let context = fix_context(home, host);
    let (reports, note) = match host.plan(home, harnesses).await {
        Err(detail) => {
            findings.push(contract::Finding {
                id: "harness.plan".to_owned(),
                link: Link::Config,
                verdict: contract::Check::CannotTell,
                summary: "Cannot tell which agent harnesses are installed".to_owned(),
                detail: detail.clone(),
                fix: None,
                applied: None,
            });
            (
                Vec::new(),
                Some(format!("cannot tell what is configured: {detail}")),
            )
        }
        Ok(plan) if plan.agents.is_empty() => (
            Vec::new(),
            Some(format!(
                "no agent harness is installed under {}",
                home.display()
            )),
        ),
        Ok(plan) => {
            let reports = diagnose(&plan, home, host).await;
            findings.extend(contract::harness_findings(&plan, &reports, &context));
            (reports, None)
        }
    };
    Outcome {
        findings,
        reports,
        note,
    }
}

/// What the harness fixes may use on this host.
fn fix_context<H: Host>(home: &Path, host: &H) -> contract::FixContext {
    let layout = host_link::Layout::new(home, &host.system_root());
    let memory_plist = layout.agent_plist(contract::MEMORY_LABEL);
    contract::FixContext {
        home: home.to_path_buf(),
        uid: host.uid(),
        memory_plist: (host.os() == HostOs::MacOs && memory_plist.is_file())
            .then_some(memory_plist),
        skills_source: Some(layout.skills_source()).filter(|dir| dir.is_dir()),
    }
}

/// Probe, and with a fix mode apply the eligible fixes and re-probe.
///
/// Re-probing stops after `SETTLE_TRIES`, or sooner when another pause and
/// probe would pass `FIX_BUDGET` (100 s); a fix still failing then reports
/// `applied.ok=false`, and the stop is said on stderr.
pub async fn examine_and_fix<H: Host + Send>(
    home: &Path,
    harnesses: &[String],
    mode: Option<contract::FixMode>,
    host: &mut H,
) -> Outcome {
    let before = examine(home, harnesses, host).await;
    let Some(mode) = mode else {
        return before;
    };
    let attempted =
        contract::Attempts::default().run(&before.findings, mode, |step| host.apply(step));
    if attempted.is_empty() {
        return before;
    }
    let mut probe_started = host.elapsed();
    let mut after = examine(home, harnesses, host).await;
    let mut probe_cost = host.elapsed().saturating_sub(probe_started);
    for _ in 0..SETTLE_TRIES {
        let unsettled = still_failing(&after.findings, &attempted);
        if unsettled.is_empty() {
            break;
        }
        if host.elapsed() + SETTLE_PAUSE + probe_cost > FIX_BUDGET {
            eprintln!(
                "fmem doctor: stopped re-probing after {} s: another probe (the last took {} s) \
                 would pass the {} s budget; still failing after its fix ran: {}",
                host.elapsed().as_secs(),
                probe_cost.as_secs(),
                FIX_BUDGET.as_secs(),
                unsettled.join(", ")
            );
            break;
        }
        eprintln!(
            "fmem doctor: re-probing in {} s; still failing after its fix ran: {}",
            SETTLE_PAUSE.as_secs(),
            unsettled.join(", ")
        );
        host.pause(SETTLE_PAUSE);
        probe_started = host.elapsed();
        after = examine(home, harnesses, host).await;
        probe_cost = host.elapsed().saturating_sub(probe_started);
    }
    contract::attach_applied(&mut after.findings, attempted);
    after
}

/// The ids whose fix ran without error but whose re-probe still fails.
fn still_failing(
    findings: &[contract::Finding],
    attempted: &[(String, Result<String, String>)],
) -> Vec<String> {
    attempted
        .iter()
        .filter(|(_, outcome)| outcome.is_ok())
        .filter(|(id, _)| {
            findings
                .iter()
                .any(|f| &f.id == id && f.verdict == contract::Check::Fail)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Print the diagnosis and return the exit code.
///
/// 0 nothing fails or is unknown, 1 something does, 2 the doctor could not run.
///
/// # Errors
///
/// The report could not be written to stdout.
pub async fn run(options: &Options) -> Result<i32> {
    let home = match resolve_home(options.home.as_deref()) {
        Ok(home) => home,
        Err(why) => {
            eprintln!("fmem doctor: {why}");
            return Ok(2);
        }
    };
    let mut host = LocalHost {
        system_root: options.system_root.clone(),
        uid: owner_uid(&home),
        // Only argument parsing and resolving the home precede this.
        started: std::time::Instant::now(),
    };
    let outcome = examine_and_fix(&home, &options.harnesses, options.fix, &mut host).await;
    if options.json {
        println!("{}", outcome.body());
    } else {
        print!("{}", render_outcome(&home, &outcome));
    }
    // `process::exit` in the caller would otherwise drop a piped stdout buffer.
    std::io::stdout().flush().context("flushing the report")?;
    Ok(outcome.exit_code())
}

/// The home to inspect, or why there is none to inspect.
fn resolve_home(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let home = match explicit {
        Some(dir) => dir.to_path_buf(),
        None => std::env::var("HOME")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                "cannot tell whose machine to inspect: HOME is unset. Name the home with --home <dir>."
                    .to_owned()
            })?,
    };
    if !home.is_dir() {
        return Err(format!(
            "{} is not a directory, so there is nothing to inspect",
            home.display()
        ));
    }
    Ok(home)
}

/// The uid that owns `home`: its `gui/<uid>` launchd domain holds its agents.
#[cfg(unix)]
fn owner_uid(home: &Path) -> u32 {
    use std::os::unix::fs::MetadataExt as _;
    // `resolve_home` has just checked it is a directory; a race that removes
    // it reads as uid 0, whose domain holds none of this user's agents, so
    // every job then reads as not loaded -- visible, never fixed silently.
    std::fs::metadata(home).map_or(0, |metadata| metadata.uid())
}

/// No launchd here: host checks are `cannot-tell` off macOS anyway.
#[cfg(not(unix))]
fn owner_uid(_home: &Path) -> u32 {
    0
}

/// The human report: host checks, the per-harness chain, and what was applied.
fn render_outcome(home: &Path, outcome: &Outcome) -> String {
    let mut out = if outcome.reports.is_empty() {
        let note = outcome
            .note
            .clone()
            .unwrap_or_else(|| "no harness was inspected".to_owned());
        format!("Memory doctor for {}\n\n{note}.\n", home.display())
    } else {
        render(home, &outcome.reports)
    };
    out.push_str("\nThis machine:\n");
    for finding in outcome.findings.iter().filter(|f| f.link == Link::Host) {
        out.push_str(&format!(
            "  {:<38} {:<12} {}\n",
            finding.id,
            finding.verdict.label(),
            finding.detail
        ));
        if let Some(fix) = finding
            .fix
            .as_ref()
            .filter(|_| finding.verdict == contract::Check::Fail)
        {
            let safety = match fix.safety {
                contract::Safety::Safe => "safe",
                contract::Safety::Consent => "needs consent",
                contract::Safety::Manual => "manual",
            };
            out.push_str(&format!("      fix ({safety}): {}\n", fix.describe));
        }
    }
    let applied: Vec<&contract::Finding> = outcome
        .findings
        .iter()
        .filter(|f| f.applied.is_some())
        .collect();
    if !applied.is_empty() {
        out.push_str("\nFixes applied:\n");
        for finding in applied {
            if let Some(result) = &finding.applied {
                let word = if result.ok { "ok" } else { "FAILED" };
                out.push_str(&format!(
                    "  {:<38} {word:<6} {}\n",
                    finding.id, result.detail
                ));
            }
        }
    }
    out
}

/// The grouped, per-harness report.
fn render(home: &Path, reports: &[Report]) -> String {
    let mut out = String::new();
    out.push_str(&format!("Memory doctor for {}\n", home.display()));
    for report in reports {
        out.push('\n');
        out.push_str(&format!(
            "{} ({}): {}\n",
            report.display,
            report.id,
            report.verdict.label().to_uppercase()
        ));
        for finding in &report.links {
            out.push_str(&format!(
                "  {:<9} {:<12} {}\n",
                finding.link.label(),
                finding.verdict.label(),
                finding.detail
            ));
        }
    }
    let broken = reports
        .iter()
        .filter(|report| report.verdict == Verdict::Broken)
        .count();
    let unknown = reports
        .iter()
        .filter(|report| report.verdict == Verdict::CannotTell)
        .count();
    let ok = reports.len() - broken - unknown;
    out.push('\n');
    out.push_str(&format!(
        "{ok} ok, {broken} broken, {unknown} could not be determined.\n"
    ));
    if broken > 0 || unknown > 0 {
        out.push_str("Run `fmem doctor --format json` for machine output.\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    const URL: &str = "http://127.0.0.1:39471/mcp";

    /// A harness plan as the coordinator prints one.
    fn agent(id: &str, files: &AgentFiles) -> Agent {
        let mut services = BTreeMap::new();
        services.insert(
            MEMORY_SERVICE.to_owned(),
            Service {
                current: files.memory_current.to_owned(),
                path: Some(files.config.display().to_string()),
            },
        );
        services.insert(
            HOOKS_SERVICE.to_owned(),
            Service {
                current: "on".to_owned(),
                path: Some(files.hooks.display().to_string()),
            },
        );
        services.insert(
            SKILLS_SERVICE.to_owned(),
            Service {
                current: "on".to_owned(),
                path: Some(files.skills.display().to_string()),
            },
        );
        Agent {
            id: id.to_owned(),
            display_name: id.to_owned(),
            services,
        }
    }

    struct AgentFiles {
        config: PathBuf,
        hooks: PathBuf,
        skills: PathBuf,
        memory_current: &'static str,
    }

    /// A home with a complete, working harness in it.
    struct Fixture {
        home: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().expect("a temporary home");
            let root = home.path();
            for skill in BUNDLED_SKILLS {
                std::fs::create_dir_all(root.join(".claude").join("skills").join(skill))
                    .expect("skills dir");
            }
            std::fs::create_dir_all(root.join(".config").join("ferrosa-memory").join("hooks"))
                .expect("hooks dir");
            for wrapper in [
                "claude-session-start.sh",
                "claude-recall.sh",
                "claude-ingest-turn.sh",
            ] {
                let path = root
                    .join(".config")
                    .join("ferrosa-memory")
                    .join("hooks")
                    .join(wrapper);
                std::fs::write(&path, "#!/bin/sh\n").expect("wrapper");
                make_executable(&path);
            }
            std::fs::write(
                root.join(".claude").join("settings.json"),
                serde_json::json!({
                    "hooks": {
                        "SessionStart": [{ "hooks": [{ "type": "command", "command": format!(
                            "{}",
                            root.join(".config/ferrosa-memory/hooks/claude-session-start.sh").display()
                        )}]}],
                        "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": format!(
                            "{}",
                            root.join(".config/ferrosa-memory/hooks/claude-recall.sh").display()
                        )}]}],
                    }
                })
                .to_string(),
            )
            .expect("settings");
            // A binary the entry points at, reporting the same build as the
            // server the fixture host answers with.
            let binary = root.join(".ferrosa").join("bin").join("ferrosa-memory-mcp");
            std::fs::create_dir_all(binary.parent().expect("bin dir")).expect("bin");
            std::fs::write(&binary, "#!/bin/sh\necho 'ferrosa-memory-mcp 0.35.1'\n")
                .expect("binary");
            make_executable(&binary);
            std::fs::write(
                root.join(".claude.json"),
                serde_json::json!({
                    "mcpServers": { ENTRY_KEY: { "command": binary.display().to_string(), "args": ["--config", "x"] } }
                })
                .to_string(),
            )
            .expect("config");
            Self { home }
        }

        fn root(&self) -> &Path {
            self.home.path()
        }

        fn files(&self) -> AgentFiles {
            AgentFiles {
                config: self.root().join(".claude.json"),
                hooks: self.root().join(".claude").join("settings.json"),
                skills: self.root().join(".claude").join("skills"),
                memory_current: "on",
            }
        }
    }

    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = std::fs::metadata(path).expect("metadata").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).expect("chmod");
        }
    }

    /// A host that answers what the test tells it to, and nothing else.
    ///
    /// Launchd steps change its job table the way launchd would; file steps run
    /// the real [`apply_file_step`] against the fixture's temporary tree.
    pub(crate) struct FakeHost {
        pub(crate) answers: BTreeMap<String, Reach>,
        pub(crate) running: Option<Running>,
        pub(crate) os: HostOs,
        pub(crate) system_root: PathBuf,
        pub(crate) plan: Result<Plan, String>,
        pub(crate) jobs: BTreeMap<String, Job>,
        pub(crate) processes: BTreeMap<u32, Running>,
        pub(crate) fingerprints: BTreeMap<PathBuf, String>,
        pub(crate) standings: BTreeMap<String, DeviceStanding>,
        /// Where the memory server answers once its job is started.
        pub(crate) memory_url: Option<String>,
        /// Plists `--install-agents` writes (and loads).
        pub(crate) install_agents_writes: Vec<PathBuf>,
        /// Steps that fail, with the error they fail with.
        pub(crate) failing: Vec<(contract::Step, String)>,
        /// Every step applied, in order.
        pub(crate) applied: Vec<contract::Step>,
        /// Every URL probed, in order.
        pub(crate) reached: Vec<String>,
        /// A fake clock: pauses advance it, and so does each probe by
        /// `reach_cost` (a server that hangs until the probe times out).
        pub(crate) clock: Duration,
        pub(crate) reach_cost: Duration,
        next_pid: u32,
    }

    impl FakeHost {
        pub(crate) fn answering(version: &str) -> Self {
            let mut answers = BTreeMap::new();
            answers.insert(
                URL.to_owned(),
                Reach::Answers {
                    version: Some(version.to_owned()),
                },
            );
            Self {
                answers,
                running: None,
                os: HostOs::MacOs,
                system_root: PathBuf::from("/nonexistent-system-root"),
                plan: Ok(Plan::default()),
                jobs: BTreeMap::new(),
                processes: BTreeMap::new(),
                fingerprints: BTreeMap::new(),
                standings: BTreeMap::new(),
                memory_url: None,
                install_agents_writes: Vec::new(),
                failing: Vec::new(),
                applied: Vec::new(),
                reached: Vec::new(),
                clock: Duration::ZERO,
                reach_cost: Duration::ZERO,
                next_pid: 9000,
            }
        }

        fn start(&mut self, label: &str) {
            self.next_pid += 1;
            self.jobs.insert(
                label.to_owned(),
                Job::Loaded {
                    pid: Some(self.next_pid),
                },
            );
            if label == contract::MEMORY_LABEL
                && let Some(url) = self.memory_url.clone()
            {
                self.answers.insert(url, Reach::Answers { version: None });
            }
        }
    }

    impl Host for FakeHost {
        async fn reach(&mut self, url: &str) -> Reach {
            self.reached.push(url.to_owned());
            self.clock += self.reach_cost;
            self.answers.get(url).cloned().unwrap_or(Reach::Down {
                detail: "connection refused".to_owned(),
            })
        }

        fn running(&mut self, _port: u16) -> Option<Running> {
            self.running.clone()
        }

        fn os(&self) -> HostOs {
            self.os
        }

        fn uid(&self) -> u32 {
            501
        }

        fn system_root(&self) -> PathBuf {
            self.system_root.clone()
        }

        async fn plan(&mut self, _home: &Path, _harnesses: &[String]) -> Result<Plan, String> {
            self.plan.clone()
        }

        fn job(&mut self, label: &str) -> Job {
            self.jobs.get(label).cloned().unwrap_or(Job::NotLoaded)
        }

        fn process(&mut self, pid: u32) -> Option<Running> {
            self.processes.get(&pid).cloned()
        }

        fn fingerprint(&mut self, key: &Path) -> Result<String, String> {
            self.fingerprints
                .get(key)
                .cloned()
                .ok_or_else(|| format!("no fingerprint pinned for {}", key.display()))
        }

        async fn standing(&mut self, probe: &GatewayProbe) -> DeviceStanding {
            self.standings
                .get(&probe.device_id)
                .cloned()
                .unwrap_or_else(|| DeviceStanding::Unknown("not pinned".to_owned()))
        }

        fn apply(&mut self, step: &contract::Step) -> Result<String, String> {
            use contract::Step;
            self.applied.push(step.clone());
            if let Some((_, error)) = self.failing.iter().find(|(failing, _)| failing == step) {
                return Err(error.clone());
            }
            match step {
                Step::Bootstrap { plist } => {
                    let label = plist
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or_default()
                        .to_owned();
                    self.start(&label);
                    Ok(format!("loaded {}", plist.display()))
                }
                Step::Kickstart { label, .. } => {
                    self.start(label);
                    Ok(format!("started {label}"))
                }
                Step::InstallAgents { .. } => {
                    for plist in self.install_agents_writes.clone() {
                        std::fs::create_dir_all(plist.parent().expect("dir")).expect("dir");
                        std::fs::write(&plist, "<plist/>").expect("plist");
                        let label = plist
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default()
                            .to_owned();
                        self.start(&label);
                    }
                    Ok("reinstalled the agents".to_owned())
                }
                Step::HarnessSetup { harness, .. } => Ok(format!("ran setup for {harness}")),
                Step::InstallSkills { .. }
                | Step::ForgetEnrollment { .. }
                | Step::RemoveKey { .. } => apply_file_step(step),
            }
        }

        fn pause(&mut self, duration: Duration) {
            self.clock += duration;
        }

        fn elapsed(&self) -> Duration {
            self.clock
        }
    }

    async fn report_for(fixture: &Fixture, agent: &Agent, host: &mut FakeHost) -> Report {
        let plan = Plan {
            agents: vec![agent.clone()],
        };
        let reports = diagnose(&plan, fixture.root(), host).await;
        reports.into_iter().next().expect("one report")
    }

    fn finding(report: &Report, link: Link) -> &Finding {
        report
            .links
            .iter()
            .find(|finding| finding.link == link)
            .expect("the link is reported")
    }

    fn hook_env(fixture: &Fixture) {
        let dir = fixture.root().join(".config").join("ferrosa-memory");
        std::fs::create_dir_all(dir.join("hooks")).expect("hook dir");
        std::fs::write(
            dir.join("hooks").join("env"),
            format!("export FERROSA_MEMORY_MCP_URL={URL}\n"),
        )
        .expect("hook env");
    }

    // ── 1. the config was never written ─────────────────────────────────

    #[tokio::test]
    async fn a_harness_with_no_entry_is_broken_at_the_config_link() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        std::fs::write(fixture.root().join(".claude.json"), r#"{"mcpServers":{}}"#)
            .expect("config");
        let files = AgentFiles {
            memory_current: "off",
            ..fixture.files()
        };
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        assert_eq!(finding(&report, Link::Server).verdict, Verdict::Ok);
        let config = finding(&report, Link::Config);
        assert_eq!(config.verdict, Verdict::Broken);
        assert!(
            config.detail.contains("no `ferrosa-memory` entry"),
            "{}",
            config.detail
        );
        assert!(
            config
                .detail
                .contains("fmem harness setup --harness claude-code"),
            "{}",
            config.detail
        );
        // Everything after the break is unknown, not failed: a later fault has
        // not been observed.
        for link in [
            Link::Paths,
            Link::Hooks,
            Link::Skills,
            Link::Versions,
            Link::Process,
        ] {
            let later = finding(&report, link);
            assert_eq!(later.verdict, Verdict::CannotTell, "{}", later.detail);
            assert!(later.detail.contains("not reached"), "{}", later.detail);
        }
        assert_eq!(overall(&report.links), Verdict::Broken);
    }

    // ── 2. wiring calls something absent ────────────────────────────────

    #[tokio::test]
    async fn a_registered_hook_whose_wrapper_is_missing_is_named() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let files = fixture.files();
        let missing = fixture
            .root()
            .join(".config/ferrosa-memory/hooks/claude-session-start.sh");
        std::fs::remove_file(&missing).expect("remove the wrapper");
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let hooks = finding(&report, Link::Hooks);
        assert_eq!(hooks.verdict, Verdict::Broken);
        assert!(
            hooks.detail.contains(&missing.display().to_string()),
            "the finding must name the wrapper that cannot run: {}",
            hooks.detail
        );
        assert_eq!(finding(&report, Link::Skills).verdict, Verdict::CannotTell);
    }

    #[tokio::test]
    async fn a_hook_settings_file_that_was_never_written_is_named() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let files = fixture.files();
        std::fs::remove_file(&files.hooks).expect("remove settings");
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let hooks = finding(&report, Link::Hooks);
        assert_eq!(hooks.verdict, Verdict::Broken);
        assert!(
            hooks.detail.contains(&files.hooks.display().to_string()),
            "{}",
            hooks.detail
        );
        assert!(hooks.detail.contains("never ran"), "{}", hooks.detail);
    }

    // ── 3. skills incomplete ────────────────────────────────────────────

    #[tokio::test]
    async fn incomplete_skills_name_which_are_missing() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let skills = fixture.root().join(".claude").join("skills");
        for skill in BUNDLED_SKILLS {
            if *skill != "memory-session-start" {
                std::fs::remove_dir_all(skills.join(skill)).expect("remove a skill");
            }
        }
        let agent = agent("claude-code", &fixture.files());
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let skills = finding(&report, Link::Skills);
        assert_eq!(skills.verdict, Verdict::Broken);
        assert!(skills.detail.contains("6 of 7"), "{}", skills.detail);
        for missing in ["consolidate-wrapup", "roadmap", "set-foresight"] {
            assert!(
                skills.detail.contains(missing),
                "{missing} is not named: {}",
                skills.detail
            );
        }
        assert!(
            !skills.detail.contains("memory-session-start,"),
            "a skill that is present must not be reported missing: {}",
            skills.detail
        );
    }

    /// What `ferrosa-coordinator harness plan` actually prints for the skills
    /// service: the marker skill's own directory,
    /// `~/.claude/skills/memory-session-start/`, not the skills directory. Read
    /// as the root, a complete install was reported "7 of 7 missing".
    #[tokio::test]
    async fn a_plan_naming_the_marker_skill_is_read_as_its_skills_directory() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let mut files = fixture.files();
        files.skills = PathBuf::from(format!(
            "{}/",
            files.skills.join("memory-session-start").display()
        ));
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let skills = finding(&report, Link::Skills);
        assert_eq!(skills.verdict, Verdict::Ok, "{}", skills.detail);
    }

    // ── 4. pointed at nothing ───────────────────────────────────────────

    #[tokio::test]
    async fn an_entry_naming_a_dead_address_says_it_does_not_answer() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let files = fixture.files();
        std::fs::write(
            &files.config,
            serde_json::json!({
                "mcpServers": { ENTRY_KEY: { "url": "http://127.0.0.1:1/mcp" } }
            })
            .to_string(),
        )
        .expect("config");
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let server = finding(&report, Link::Server);
        assert_eq!(server.verdict, Verdict::Broken);
        assert!(
            server.detail.contains("http://127.0.0.1:1/mcp"),
            "{}",
            server.detail
        );
        assert!(
            server.detail.contains("does not answer"),
            "{}",
            server.detail
        );
        assert!(
            server.detail.contains("connection refused"),
            "refused must read as refused: {}",
            server.detail
        );
    }

    #[tokio::test]
    async fn an_entry_naming_something_that_is_not_a_memory_server_says_wrong_address() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let files = fixture.files();
        std::fs::write(
            &files.config,
            serde_json::json!({
                "mcpServers": { ENTRY_KEY: { "url": "http://127.0.0.1:8080/mcp" } }
            })
            .to_string(),
        )
        .expect("config");
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.35.1");
        host.answers.insert(
            "http://127.0.0.1:8080/mcp".to_owned(),
            Reach::NotMemory {
                detail: "HTTP 404".to_owned(),
            },
        );

        let report = report_for(&fixture, &agent, &mut host).await;

        let server = finding(&report, Link::Server);
        assert_eq!(server.verdict, Verdict::Broken);
        assert!(
            server.detail.contains("not as a memory server"),
            "wrong address must not read as down: {}",
            server.detail
        );
        assert!(server.detail.contains("HTTP 404"), "{}", server.detail);
    }

    // ── 5. version skew ─────────────────────────────────────────────────

    #[tokio::test]
    async fn a_config_newer_than_the_server_names_the_older_side() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let files = fixture.files();
        // The entry's build is 0.36.0; the server the fixture host answers as
        // is 0.34.1 -- the config was written by a newer build than the server.
        std::fs::write(
            fixture
                .root()
                .join(".ferrosa")
                .join("bin")
                .join("ferrosa-memory-mcp"),
            "#!/bin/sh\necho 'ferrosa-memory-mcp 0.36.0'\n",
        )
        .expect("newer binary");
        let agent = agent("claude-code", &files);
        let mut host = FakeHost::answering("0.34.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        let versions = finding(&report, Link::Versions);
        assert_eq!(versions.verdict, Verdict::Broken, "{}", versions.detail);
        assert!(versions.detail.contains("0.36.0"), "{}", versions.detail);
        assert!(versions.detail.contains("0.34.1"), "{}", versions.detail);
        assert!(
            versions.detail.contains("server (0.34.1) is older"),
            "which side is older must be named: {}",
            versions.detail
        );
        assert!(
            versions.detail.contains("unknown tool"),
            "{}",
            versions.detail
        );
    }

    // ── 6. a stale process ──────────────────────────────────────────────

    #[tokio::test]
    async fn a_listener_older_than_its_binary_is_reported_stale() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let agent = agent("claude-code", &fixture.files());
        let mut host = FakeHost::answering("0.35.1");
        let binary = fixture
            .root()
            .join(".ferrosa")
            .join("bin")
            .join("ferrosa-memory-mcp");
        // The binary was written just now; the listener has been up three days,
        // which is the observed shape: started on the 16th, replaced on the 19th.
        let started = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        host.running = Some(Running {
            pid: 4242,
            started,
            binary: binary.clone(),
        });

        let report = report_for(&fixture, &agent, &mut host).await;

        let process = finding(&report, Link::Process);
        assert_eq!(process.verdict, Verdict::Broken, "{}", process.detail);
        assert!(
            process.detail.contains(&format_time(started)),
            "the start time must be named: {}",
            process.detail
        );
        assert!(
            process.detail.contains(&binary.display().to_string()),
            "{}",
            process.detail
        );
        assert!(process.detail.contains("replaced"), "{}", process.detail);
        assert!(process.detail.contains("Restart"), "{}", process.detail);
        assert_eq!(report.verdict, Verdict::Broken);
    }

    // ── the whole chain, and the third answer ───────────────────────────

    #[tokio::test]
    async fn a_wired_harness_reports_every_link_ok() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let agent = agent("claude-code", &fixture.files());
        let mut host = FakeHost::answering("0.35.1");
        host.running = Some(Running {
            pid: 4242,
            started: SystemTime::now() + Duration::from_secs(60),
            binary: fixture
                .root()
                .join(".ferrosa")
                .join("bin")
                .join("ferrosa-memory-mcp"),
        });

        let report = report_for(&fixture, &agent, &mut host).await;

        assert_eq!(report.verdict, Verdict::Ok, "{:?}", report.links);
        assert_eq!(report.links.len(), Link::CHAIN.len());
        assert!(report.links.iter().all(|f| f.verdict == Verdict::Ok));
    }

    #[tokio::test]
    async fn a_format_this_build_cannot_read_is_unknown_not_broken() {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let mut files = fixture.files();
        files.config = fixture.root().join(".hermes").join("config.yaml");
        std::fs::create_dir_all(files.config.parent().expect("dir")).expect("dir");
        std::fs::write(
            &files.config,
            "mcp_servers:\n  ferrosa-memory:\n    url: x\n",
        )
        .expect("yaml");
        let agent = agent("hermes", &files);
        let mut host = FakeHost::answering("0.35.1");

        let report = report_for(&fixture, &agent, &mut host).await;

        // The entry cannot be read, so the config link is unknown -- and the
        // harness is unknown, never "broken" and never "ok".
        assert_eq!(finding(&report, Link::Config).verdict, Verdict::CannotTell);
        assert_eq!(report.verdict, Verdict::CannotTell);
        // Unknown is never exit 0 under the contract, and is not "broken".
        let plan = Plan {
            agents: vec![agent.clone()],
        };
        let findings = contract::harness_findings(
            &plan,
            std::slice::from_ref(&report),
            &contract::FixContext {
                home: fixture.root().to_path_buf(),
                uid: 501,
                memory_plist: None,
                skills_source: None,
            },
        );
        assert_eq!(contract::overall(&findings), contract::Overall::CannotTell);
        assert_eq!(contract::exit_code(&findings), 1);
    }

    #[test]
    fn bundled_skills_match_the_source_tree() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills");
        let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
            .expect("the skills directory")
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.path().is_dir())
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        on_disk.sort();
        let mut bundled: Vec<String> = BUNDLED_SKILLS.iter().map(|s| (*s).to_owned()).collect();
        bundled.sort();
        assert_eq!(
            bundled, on_disk,
            "the bundled skill list drifted from skills/"
        );
    }

    /// The contract's exit code: an unknown is never an all-clear, and 2 is
    /// reserved for "the doctor could not run" (see `contract::exit_code`).
    #[test]
    fn the_exit_code_never_reads_unknown_as_ok() {
        let report = |verdict: Verdict| Report {
            id: "x".to_owned(),
            display: "x".to_owned(),
            verdict,
            links: vec![Finding {
                link: Link::Server,
                verdict,
                detail: String::new(),
            }],
        };
        let context = contract::FixContext {
            home: PathBuf::from("/h"),
            uid: 501,
            memory_plist: None,
            skills_source: None,
        };
        let code = |reports: &[Report]| {
            contract::exit_code(&contract::harness_findings(
                &Plan::default(),
                reports,
                &context,
            ))
        };
        assert_eq!(code(&[report(Verdict::Ok)]), 0);
        assert_eq!(code(&[report(Verdict::Broken)]), 1);
        assert_eq!(code(&[report(Verdict::Ok), report(Verdict::CannotTell)]), 1);
    }

    // ── the contract: fixes, re-probe, idempotency ──────────────────────

    /// A home whose memory server is down and whose skills are incomplete, on
    /// a host with the services package's skill bundle.
    fn broken_home() -> (Fixture, FakeHost, tempfile::TempDir) {
        let fixture = Fixture::new();
        hook_env(&fixture);
        let skills = fixture.root().join(".claude").join("skills");
        for skill in ["roadmap", "defer"] {
            std::fs::remove_dir_all(skills.join(skill)).expect("remove a skill");
        }
        let system = tempfile::tempdir().expect("system root");
        let bundle = system
            .path()
            .join("Library/Application Support/FerrosaAI/skills");
        for skill in BUNDLED_SKILLS {
            std::fs::create_dir_all(bundle.join(skill)).expect("bundle skill");
            std::fs::write(bundle.join(skill).join("SKILL.md"), "# skill\n").expect("skill");
        }
        let mut host = FakeHost::answering("0.35.1");
        host.system_root = system.path().to_path_buf();
        host.os = HostOs::Linux;
        host.plan = Ok(Plan {
            agents: vec![agent("claude-code", &fixture.files())],
        });
        (fixture, host, system)
    }

    #[tokio::test]
    async fn fix_safe_installs_missing_skills_and_reports_it_applied() {
        let (fixture, mut host, _system) = broken_home();

        let outcome = examine_and_fix(
            fixture.root(),
            &[],
            Some(contract::FixMode::Safe),
            &mut host,
        )
        .await;

        let skills = outcome
            .findings
            .iter()
            .find(|f| f.id == "harness.claude-code.skills")
            .expect("skills check");
        assert_eq!(skills.verdict, contract::Check::Ok, "{skills:?}");
        let applied = skills.applied.as_ref().expect("the fix is reported");
        assert!(applied.ok, "{applied:?}");
        assert!(applied.detail.contains("roadmap"), "{}", applied.detail);
        assert!(
            fixture
                .root()
                .join(".claude/skills/defer/SKILL.md")
                .is_file()
        );
    }

    #[tokio::test]
    async fn fix_safe_twice_is_a_no_op_the_second_time() {
        let (fixture, mut host, _system) = broken_home();
        let mode = Some(contract::FixMode::Safe);
        let _ = examine_and_fix(fixture.root(), &[], mode, &mut host).await;
        let first = host.applied.len();
        assert!(first > 0, "the first run fixed something");

        let second = examine_and_fix(fixture.root(), &[], mode, &mut host).await;

        assert_eq!(
            host.applied.len(),
            first,
            "no step ran again: {:?}",
            host.applied
        );
        assert!(
            second.findings.iter().all(|f| f.applied.is_none()),
            "nothing is reported applied when nothing ran"
        );
    }

    #[tokio::test]
    async fn without_fix_nothing_is_applied_even_when_fixable() {
        let (fixture, mut host, _system) = broken_home();

        let outcome = examine_and_fix(fixture.root(), &[], None, &mut host).await;

        assert!(host.applied.is_empty(), "{:?}", host.applied);
        let skills = outcome
            .findings
            .iter()
            .find(|f| f.id == "harness.claude-code.skills")
            .expect("skills check");
        assert_eq!(skills.verdict, contract::Check::Fail);
        assert_eq!(
            skills.fix.as_ref().map(|f| f.safety),
            Some(contract::Safety::Safe),
            "installing skills is safe"
        );
    }

    #[tokio::test]
    async fn a_fix_that_fails_keeps_the_finding_failing_with_the_reason() {
        let (fixture, mut host, system) = broken_home();
        host.failing.push((
            contract::Step::InstallSkills {
                source: system
                    .path()
                    .join("Library/Application Support/FerrosaAI/skills"),
                dir: fixture.root().join(".claude/skills"),
            },
            "disk full".to_owned(),
        ));

        let outcome = examine_and_fix(
            fixture.root(),
            &[],
            Some(contract::FixMode::Safe),
            &mut host,
        )
        .await;

        let skills = outcome
            .findings
            .iter()
            .find(|f| f.id == "harness.claude-code.skills")
            .expect("skills check");
        assert_eq!(skills.verdict, contract::Check::Fail);
        let applied = skills.applied.as_ref().expect("the attempt is reported");
        assert!(!applied.ok);
        assert_eq!(applied.detail, "disk full");
        assert_eq!(outcome.exit_code(), 1);
    }

    #[tokio::test]
    async fn linux_reports_every_host_check_as_cannot_tell() {
        let (fixture, mut host, _system) = broken_home();

        let outcome = examine(fixture.root(), &[], &mut host).await;

        let host_checks: Vec<_> = outcome
            .findings
            .iter()
            .filter(|f| f.link == Link::Host)
            .collect();
        assert_eq!(host_checks.len(), host_link::IDS.len());
        for check in host_checks {
            assert_eq!(check.verdict, contract::Check::CannotTell, "{check:?}");
            assert!(
                check.detail.contains("not implemented on Linux"),
                "{}",
                check.detail
            );
        }
    }

    /// The menu bar stops a probe at 25 s. Harnesses on one Mac share one
    /// memory server, and a server that hangs costs a full probe timeout every
    /// time it is asked, so one run asks each URL once.
    #[tokio::test]
    async fn a_run_probes_each_memory_url_once_however_many_harnesses_use_it() {
        let (fixture, mut host, _system) = broken_home();
        host.plan = Ok(Plan {
            agents: vec![
                agent("claude-code", &fixture.files()),
                agent("codex", &fixture.files()),
                agent("cursor", &fixture.files()),
            ],
        });

        let outcome = examine(fixture.root(), &[], &mut host).await;

        assert_eq!(outcome.reports.len(), 3, "{:?}", outcome.reports);
        assert_eq!(host.reached, vec![URL.to_owned()], "{:?}", host.reached);
    }
}

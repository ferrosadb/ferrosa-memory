//! Module: `fmem doctor`, which says why memory is not reaching a coding agent.
//!
//! From inside an agent every fault looks the same: it does not remember. So this
//! follows what the agent depends on, in order, and names the first thing that is
//! broken:
//!
//! 1. **config** -- the agent has a `ferrosa-memory` entry
//! 2. **program** -- what the entry starts exists and can run
//! 3. **server** -- memory answers, and its database answers it
//! 4. **hooks** -- hooks that are registered can run (hooks are optional)
//! 5. **skills** -- which bundled skills are installed (skills are optional)
//! 6. **versions** -- the server and this `fmem` come from one release
//! 7. **process** -- a long-running server is not older than its own binary
//!
//! An entry that starts a server is tested by starting it, the way the agent
//! does, and reading from it. That is the only check that would notice a server
//! that exits because it finds no config, or one that runs with no database.
//!
//! ## Verdicts
//!
//! `ok`, `note`, `broken` and `cannot tell`. A note is worth saying and needs no
//! action: an optional part that is absent, or an agent this machine has but does
//! not use with memory. `cannot tell` is never folded into `ok`. After the first
//! break the later links are left out, because they were not looked at.
//!
//! Exit code: 0 when memory reaches every agent that uses it, 1 when something is
//! broken or could not be determined, 2 when the doctor could not run.
//!
//! The doctor writes nothing itself. A server it starts behaves as it does for the
//! agent, so its very first start saves that memory's tenant id.
//!
//! Correctness: Correct when `ok` for the server link means a read reached the
//! database, and every broken link names the path, address or error that failed.

use std::collections::VecDeque;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};

use crate::agents::{self, Agent, CONFIG_VARIABLE, ENTRY_KEY, Entry, Launch, Target};
use crate::mcp;

/// The skills in this repository's `skills/`.
/// `bundled_skills_match_the_source_tree` fails if the two drift.
const BUNDLED_SKILLS: &[&str] = &[
    "consolidate-wrapup",
    "defer",
    "forge",
    "memory-session-start",
    "roadmap",
    "set-foresight",
    "whats-next",
];

/// How long a started server gets to answer a read. A first start creates the
/// database schema, which takes most of it.
const START_LIMIT: Duration = Duration::from_secs(45);

/// How long a running server gets to answer one request.
const CALL_LIMIT: Duration = Duration::from_secs(5);

/// How long apart a starting server is asked whether its database answers yet.
const ASK_AGAIN: Duration = Duration::from_millis(500);

/// How long a server gets to stop after its input closes, before it is killed.
const STOP_LIMIT: Duration = Duration::from_secs(5);

/// JSON-RPC's code for a failure inside the server: here, no database yet.
const INTERNAL_ERROR: i64 = -32603;

/// JSON-RPC's code for a request that was understood and refused.
const INVALID_PARAMS: i64 = -32602;

/// What one link came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Verdict {
    /// Observed working.
    Ok,
    /// Worth saying; nothing to fix.
    Note,
    /// Observed failing.
    Broken,
    /// Not observed either way.
    CannotTell,
}

impl Verdict {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Note => "note",
            Self::Broken => "BROKEN",
            Self::CannotTell => "cannot tell",
        }
    }
}

/// One link, as observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Which link, as the module docs name it.
    pub link: &'static str,
    pub verdict: Verdict,
    /// The specific fact: a path, an address, an error.
    pub detail: String,
}

fn finding(link: &'static str, verdict: Verdict, detail: impl Into<String>) -> Finding {
    Finding {
        link,
        verdict,
        detail: detail.into(),
    }
}

/// Everything observed for one agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    pub id: String,
    pub display: String,
    pub verdict: Verdict,
    /// The links looked at, in order, ending at the first broken one.
    pub links: Vec<Finding>,
}

impl Report {
    fn new(id: &str, display: &str, links: Vec<Finding>) -> Self {
        Self {
            id: id.to_owned(),
            display: display.to_owned(),
            verdict: worst(links.iter().map(|link| link.verdict)),
            links,
        }
    }
}

/// Broken if anything is, else unknown if anything is, else ok. Notes are ok,
/// unless a note is all there is.
fn worst(verdicts: impl Iterator<Item = Verdict> + Clone) -> Verdict {
    let any = |wanted| verdicts.clone().any(|verdict| verdict == wanted);
    if any(Verdict::Broken) {
        Verdict::Broken
    } else if any(Verdict::CannotTell) {
        Verdict::CannotTell
    } else if any(Verdict::Note) && !any(Verdict::Ok) {
        Verdict::Note
    } else {
        Verdict::Ok
    }
}

/// What a memory server said when it was asked for something.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    /// It answered a read, so its database answers too.
    Ready { version: Option<String> },
    /// It is up and wants credentials this command does not have.
    Guarded,
    /// It is up and cannot serve reads.
    NotReady { why: String },
    /// Nothing usable answered.
    Failed { why: String },
}

// ─── Asking a server the agent starts ────────────────────────────────────────

/// Start the server as the agent would, read from it, and stop it.
async fn ask_started(launch: &Launch, limit: Duration) -> Answer {
    match tokio::time::timeout(limit, start_and_read(launch)).await {
        Ok(Ok(version)) => Answer::Ready { version },
        Ok(Err(why)) => Answer::Failed { why },
        Err(_) => Answer::NotReady {
            why: format!(
                "it started, but could not read from its database within {} s. Check that the \
                 database is running and that contact_points in {} names it",
                limit.as_secs(),
                launch
                    .env
                    .get(CONFIG_VARIABLE)
                    .map_or("the server's config", String::as_str)
            ),
        },
    }
}

async fn start_and_read(launch: &Launch) -> Result<Option<String>, String> {
    // Its own folder: a server writes its log under the folder it starts in.
    let folder = tempfile::tempdir().map_err(|error| format!("no temporary folder: {error}"))?;
    let mut child = tokio::process::Command::new(&launch.program)
        .args(&launch.args)
        .envs(&launch.env)
        .current_dir(folder.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Reached when the time limit drops this function.
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("it could not be started: {error}"))?;
    let (Some(input), Some(output), Some(errors)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("it was started without pipes to talk over".to_owned());
    };
    let last_words = tokio::spawn(last_lines(errors));
    let mut session = Session {
        input,
        output: BufReader::new(output).lines(),
        next_id: 0,
    };
    let result = session.read_memory().await;
    // Closing its input is how an agent ends a server.
    drop(session);
    if tokio::time::timeout(STOP_LIMIT, child.wait())
        .await
        .is_err()
    {
        child
            .kill()
            .await
            .map_err(|error| format!("it did not stop and could not be killed: {error}"))?;
    }
    match result {
        Ok(version) => Ok(version),
        Err(why) => {
            let said = last_words
                .await
                .map_err(|error| format!("{why}; reading its errors failed: {error}"))?;
            Err(if said.is_empty() {
                why
            } else {
                format!("{why}. It said: {said}")
            })
        }
    }
}

/// The last few lines of a stream, read to its end so the writer never blocks.
async fn last_lines(stream: impl tokio::io::AsyncRead + Unpin) -> String {
    const KEEP: usize = 3;
    // Bounded: a server that floods one endless line cannot fill memory.
    const LIMIT: u64 = 1024 * 1024;
    let mut lines = BufReader::new(stream.take(LIMIT)).lines();
    let mut kept: VecDeque<String> = VecDeque::with_capacity(KEEP + 1);
    loop {
        match lines.next_line().await {
            Ok(Some(line)) if line.trim().is_empty() => {}
            Ok(Some(line)) => {
                kept.push_back(line);
                if kept.len() > KEEP {
                    kept.pop_front();
                }
            }
            Ok(None) => break,
            Err(error) => {
                kept.push_back(format!("(its errors could not be read: {error})"));
                break;
            }
        }
    }
    Vec::from(kept).join(" / ")
}

/// One MCP conversation over a server's own input and output.
struct Session {
    input: tokio::process::ChildStdin,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
}

impl Session {
    /// Introduce ourselves, then ask for an item that does not exist until the
    /// server says so: only its database can tell it that. The caller limits how
    /// long this may take.
    async fn read_memory(&mut self) -> Result<Option<String>, String> {
        let hello = self.call("initialize", initialize_params()).await?;
        let Some(result) = hello.get("result") else {
            return Err(format!("it refused to start a session: {hello}"));
        };
        let version = server_version(result);
        loop {
            let nothing = json!({"name": "get", "arguments": {"id": uuid::Uuid::nil()}});
            let reply = self.call("tools/call", nothing).await?;
            match reply.pointer("/error/code").and_then(Value::as_i64) {
                None | Some(INVALID_PARAMS) => return Ok(version),
                Some(INTERNAL_ERROR) => tokio::time::sleep(ASK_AGAIN).await,
                Some(_) => return Err(format!("it refused a read: {reply}")),
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, String> {
        self.next_id += 1;
        let request =
            json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        self.input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .map_err(|error| format!("it stopped before answering ({error})"))?;
        loop {
            let line = self
                .output
                .next_line()
                .await
                .map_err(|error| format!("its answer could not be read: {error}"))?
                .ok_or("it stopped before answering")?;
            let reply: Value = serde_json::from_str(&line)
                .map_err(|_| format!("it did not answer as an MCP server: {line:.120}"))?;
            // Anything else is a notification.
            if reply.get("id").and_then(Value::as_u64) == Some(self.next_id) {
                return Ok(reply);
            }
        }
    }
}

fn initialize_params() -> Value {
    json!({
        "protocolVersion": "2025-06-18",
        "capabilities": {},
        "clientInfo": {"name": "fmem-doctor", "version": env!("CARGO_PKG_VERSION")},
    })
}

fn server_version(initialized: &Value) -> Option<String> {
    let version = initialized.pointer("/serverInfo/version")?.as_str()?;
    Some(version.to_owned())
}

// ─── Asking a server that is already running ─────────────────────────────────

/// Ask the server at `url`, and then whether its database answers it.
async fn ask_running(url: &str) -> Answer {
    match introduce(url).await {
        Ok(None) => Answer::Guarded,
        Ok(Some(result)) => match unmet_condition(url).await {
            Ok(None) => Answer::Ready {
                version: server_version(&result),
            },
            Ok(Some(why)) | Err(why) => Answer::NotReady { why },
        },
        Err(why) => Answer::Failed { why },
    }
}

/// Its `initialize` result, or `None` when it asks for credentials.
async fn introduce(url: &str) -> Result<Option<Value>, String> {
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": initialize_params()});
    let response = client()?
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .json(&request)
        .send()
        .await
        .map_err(|error| explain(&error))?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("it is not a memory server: it answered {status}"));
    }
    let body = response.bytes().await.map_err(|error| explain(&error))?;
    let reply = mcp::parse_rpc_body(&body)
        .map_err(|error| format!("it is not a memory server: {error}"))?;
    match reply.get("result") {
        Some(result) => Ok(Some(result.clone())),
        None => Err(format!("it refused to start a session: {reply}")),
    }
}

/// What the server says it is still waiting for, or `None` when it is ready.
async fn unmet_condition(url: &str) -> Result<Option<String>, String> {
    let mut ready = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    ready.set_path("/healthz/ready");
    ready.set_query(None);
    let response = client()?
        .get(ready.clone())
        .send()
        .await
        .map_err(|error| format!("{ready}: {}", explain(&error)))?;
    let status = response.status();
    if status.is_success() {
        return Ok(None);
    }
    let body = response.text().await.map_err(|error| explain(&error))?;
    let phase = serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|report| report.get("phase")?.as_str().map(str::to_owned))
        .unwrap_or(body);
    Ok(Some(format!(
        "it is up but not ready ({ready} answered {status}: {phase})"
    )))
}

fn client() -> Result<reqwest::Client, String> {
    crate::http_client()
        .timeout(CALL_LIMIT)
        .build()
        .map_err(|error| format!("could not build an HTTP client: {error}"))
}

fn explain(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        format!("it did not answer within {} s", CALL_LIMIT.as_secs())
    } else if error.is_connect() {
        "nothing answers there".to_owned()
    } else {
        error.to_string()
    }
}

// ─── The links ───────────────────────────────────────────────────────────────

/// Why `program` cannot be run, or `None` when it can.
#[must_use]
pub fn program_problem(program: &Path) -> Option<String> {
    let shown = program.display();
    if program.components().count() == 1 {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path).any(|dir| can_run(&dir.join(program)));
        return (!found).then(|| format!("{shown} is not on PATH"));
    }
    if !program.exists() {
        return Some(format!("{shown} does not exist"));
    }
    (!can_run(program)).then(|| format!("{shown} is not an executable file"))
}

fn can_run(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = true;
    metadata.is_file() && executable
}

fn server_finding(answer: &Answer, target: &Target) -> Finding {
    let (verdict, said) = match answer {
        Answer::Ready { .. } => (Verdict::Ok, "it answers, and so does its database"),
        Answer::Guarded => (
            Verdict::Ok,
            "it answers and asks for credentials, so its database was not checked",
        ),
        Answer::NotReady { why } | Answer::Failed { why } => (Verdict::Broken, why.as_str()),
    };
    let detail = match target {
        Target::Call(url) => format!("{url}: {said}"),
        Target::Start(_) => format!("started it: {said}"),
    };
    finding("server", verdict, detail)
}

/// Hooks are optional; a registered hook that cannot run is a fault.
fn hooks_finding(file: &Path, home: &Path) -> Finding {
    let shown = file.display();
    let absent = || finding("hooks", Verdict::Note, "not installed (optional)");
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return absent(),
        Err(error) => {
            let why = format!("cannot read {shown}: {error}");
            return finding("hooks", Verdict::CannotTell, why);
        }
    };
    let settings: Value = match serde_json::from_str(&text) {
        Ok(settings) => settings,
        Err(error) => {
            let why = format!("{shown} is not valid JSON: {error}");
            return finding("hooks", Verdict::CannotTell, why);
        }
    };
    let mut scripts = Vec::new();
    collect_hook_scripts(&settings, home, &mut scripts);
    if scripts.is_empty() {
        return absent();
    }
    let broken: Vec<String> = scripts
        .iter()
        .filter_map(|script| program_problem(script))
        .collect();
    if broken.is_empty() {
        let detail = format!("{} registered in {shown}, all can run", scripts.len());
        return finding("hooks", Verdict::Ok, detail);
    }
    let detail = format!("registered in {shown}, but {}", broken.join(", "));
    finding("hooks", Verdict::Broken, detail)
}

/// Every memory hook script named by a `command` anywhere in the settings.
fn collect_hook_scripts(value: &Value, home: &Path, out: &mut Vec<PathBuf>) {
    match value {
        Value::Object(map) => {
            if let Some(command) = map.get("command").and_then(Value::as_str) {
                out.extend(hook_script(command, home));
            }
            for item in map.values() {
                collect_hook_scripts(item, home, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_hook_scripts(item, home, out);
            }
        }
        _ => {}
    }
}

/// The path in a hook command, when it is one of ours. The hook installer writes
/// `"$HOME/.config/ferrosa-memory/hooks/<name>.sh"`, quoted so a home with spaces
/// works.
fn hook_script(command: &str, home: &Path) -> Option<PathBuf> {
    let command = command.trim();
    let word = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next()?,
        None => command.split_whitespace().next()?,
    };
    if !word.contains("ferrosa-memory/hooks/") {
        return None;
    }
    let in_home = ["$HOME/", "${HOME}/", "~/"]
        .iter()
        .find_map(|prefix| word.strip_prefix(prefix));
    Some(in_home.map_or_else(|| PathBuf::from(word), |rest| home.join(rest)))
}

/// Skills are optional, and so is each one of them.
fn skills_finding(dir: &Path) -> Finding {
    let missing: Vec<&str> = BUNDLED_SKILLS
        .iter()
        .copied()
        .filter(|skill| !dir.join(skill).is_dir())
        .collect();
    let shown = dir.display();
    if missing.is_empty() {
        return finding("skills", Verdict::Ok, format!("all installed in {shown}"));
    }
    if missing.len() == BUNDLED_SKILLS.len() {
        return finding("skills", Verdict::Note, "not installed (optional)");
    }
    let detail = format!("in {shown}; not installed: {}", missing.join(", "));
    finding("skills", Verdict::Note, detail)
}

fn versions_finding(server: &str) -> Finding {
    let own = env!("CARGO_PKG_VERSION");
    if server == own {
        return finding("versions", Verdict::Ok, format!("both are {own}"));
    }
    let detail = format!("the server is {server} and this fmem is {own}; upgrade the older one");
    finding("versions", Verdict::Note, detail)
}

/// Whether a server on this machine still runs a binary that was replaced.
fn process_finding(url: &str) -> Finding {
    let parsed = reqwest::Url::parse(url).ok();
    let host = parsed.as_ref().and_then(reqwest::Url::host_str);
    if !matches!(host, Some("localhost" | "127.0.0.1" | "[::1]")) {
        return finding("process", Verdict::Note, "it runs on another machine");
    }
    let running = parsed
        .and_then(|url| url.port_or_known_default())
        .and_then(running_on);
    stale_finding(running.as_ref())
}

/// A process, as the operating system describes it.
#[derive(Debug)]
struct Running {
    pid: u32,
    started: SystemTime,
    binary: PathBuf,
}

fn stale_finding(running: Option<&Running>) -> Finding {
    let Some(running) = running else {
        let why = "could not see which process serves it, so its age was not checked";
        return finding("process", Verdict::Note, why);
    };
    let (pid, binary) = (running.pid, running.binary.display());
    match std::fs::metadata(&running.binary).and_then(|metadata| metadata.modified()) {
        Ok(written) if written <= running.started => {
            finding("process", Verdict::Ok, format!("pid {pid} runs {binary}"))
        }
        Ok(_) => finding(
            "process",
            Verdict::Broken,
            format!(
                "pid {pid} started before {binary} was replaced; restart it to run the new one"
            ),
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => finding(
            "process",
            Verdict::Broken,
            format!("pid {pid} runs {binary}, which is gone; restart it to run the new one"),
        ),
        Err(error) => {
            let why = format!("cannot read when {binary} was written: {error}");
            finding("process", Verdict::CannotTell, why)
        }
    }
}

fn running_on(port: u16) -> Option<Running> {
    let listening = stdout_of(
        "lsof",
        &["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-t"],
    )?;
    let pid: u32 = listening.lines().next()?.trim().parse().ok()?;
    let started = stdout_of("ps", &["-o", "lstart=", "-p", &pid.to_string()])?;
    let civil = jiff::civil::DateTime::strptime("%a %b %e %T %Y", started.trim()).ok()?;
    let local = jiff::tz::TimeZone::system()
        .to_ambiguous_zoned_datetime(civil)
        .earlier()
        .ok()?;
    let files = stdout_of("lsof", &["-p", &pid.to_string(), "-a", "-d", "txt", "-Fn"])?;
    let binary = files.lines().find_map(|line| line.strip_prefix("n/"))?;
    Some(Running {
        pid,
        started: SystemTime::try_from(local).ok()?,
        binary: Path::new("/").join(binary),
    })
}

/// What a system tool printed, or `None` when it is missing or failed: the caller
/// then says the check was not made.
fn stdout_of(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    (output.status.success() && !text.trim().is_empty()).then_some(text)
}

// ─── Running it ──────────────────────────────────────────────────────────────

/// What `fmem doctor` was asked for.
#[derive(Debug)]
pub struct Options {
    /// The home to inspect; `None` means this account's own.
    pub home: Option<PathBuf>,
    /// Agents to inspect; empty means every one used under the home.
    pub harnesses: Vec<String>,
    /// Print JSON instead of text.
    pub json: bool,
}

/// Everything one run observed.
#[derive(Debug, Serialize)]
struct Outcome {
    verdict: Verdict,
    harnesses: Vec<Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

/// Servers already asked in this run. Agents usually share one, and starting it
/// again would only repeat the answer.
#[derive(Default)]
struct Asked(Vec<(Target, Answer)>);

impl Asked {
    async fn ask(&mut self, target: &Target) -> Answer {
        if let Some((_, answer)) = self.0.iter().find(|(asked, _)| asked == target) {
            return answer.clone();
        }
        let answer = match target {
            Target::Start(launch) => ask_started(launch, START_LIMIT).await,
            Target::Call(url) => ask_running(url).await,
        };
        self.0.push((target.clone(), answer.clone()));
        answer
    }

    /// The links from the program to its server, stopping at a break.
    async fn follow(&mut self, target: &Target) -> (Vec<Finding>, Option<Answer>) {
        let mut links = Vec::new();
        if let Target::Start(launch) = target {
            let problem = program_problem(&launch.program);
            let broken = problem.is_some();
            let detail = problem.unwrap_or_else(|| launch.program.display().to_string());
            let verdict = if broken { Verdict::Broken } else { Verdict::Ok };
            links.push(finding("program", verdict, detail));
            if broken {
                return (links, None);
            }
        }
        let answer = self.ask(target).await;
        links.push(server_finding(&answer, target));
        (links, Some(answer))
    }
}

/// Check every selected agent, or the installed server when no agent is used here.
async fn examine(home: &Path, folder: &Path, ids: &[String]) -> Result<Outcome, String> {
    let selected = agents::select(home, ids)?;
    let mut asked = Asked::default();
    if selected.is_empty() {
        let known: Vec<&str> = agents::AGENTS.iter().map(|agent| agent.name).collect();
        let report = installed_server(&mut asked).await;
        return Ok(Outcome {
            verdict: report.verdict,
            harnesses: vec![report],
            note: Some(format!(
                "Neither {} is used under {}, so this checked the installed server itself",
                known.join(" nor "),
                home.display()
            )),
        });
    }
    let entries: Vec<(&Agent, Entry)> = selected
        .into_iter()
        .map(|agent| (agent, agent.entry(home, folder)))
        .collect();
    // One connected agent is a working setup; the others are a choice. With none
    // connected, or when an agent was asked about by name, it is the fault.
    let connected = entries
        .iter()
        .any(|(_, entry)| matches!(entry, Entry::Found { .. }));
    let missing = if connected && ids.is_empty() {
        Verdict::Note
    } else {
        Verdict::Broken
    };
    let mut reports = Vec::new();
    for (agent, entry) in &entries {
        let links = agent_links(agent, entry, missing, home, &mut asked).await;
        reports.push(Report::new(agent.id, agent.name, links));
    }
    Ok(Outcome {
        verdict: worst(reports.iter().map(|report| report.verdict)),
        harnesses: reports,
        note: None,
    })
}

async fn agent_links(
    agent: &Agent,
    entry: &Entry,
    missing: Verdict,
    home: &Path,
    asked: &mut Asked,
) -> Vec<Finding> {
    let (file, target) = match entry {
        Entry::Missing { file } => {
            let detail = format!(
                "no `{ENTRY_KEY}` entry in {}. To connect it, run `fmem harness setup --harness {}`",
                file.display(),
                agent.id
            );
            return vec![finding("config", missing, detail)];
        }
        Entry::Unreadable { file, why } => {
            let detail = format!("cannot read {}: {why}", file.display());
            return vec![finding("config", Verdict::CannotTell, detail)];
        }
        Entry::Found { file, target } => (file, target),
    };
    let entry_detail = format!("`{ENTRY_KEY}` in {}", file.display());
    let mut links = vec![finding("config", Verdict::Ok, entry_detail)];
    let (followed, answer) = asked.follow(target).await;
    links.extend(followed);
    if links.iter().any(|link| link.verdict == Verdict::Broken) {
        return links;
    }
    links.push(hooks_finding(&agent.hooks_file(home), home));
    links.push(skills_finding(&agent.skills_dir(home)));
    if let Some(Answer::Ready {
        version: Some(version),
    }) = &answer
    {
        links.push(versions_finding(version));
    }
    if let Target::Call(url) = target {
        links.push(process_finding(url));
    }
    links
}

/// The server beside this `fmem`, checked without any agent.
async fn installed_server(asked: &mut Asked) -> Report {
    let links = match Launch::installed() {
        Err(why) => vec![finding("program", Verdict::Broken, why)],
        Ok(launch) => asked.follow(&Target::Start(launch)).await.0,
    };
    Report::new("server", "Memory server", links)
}

/// Print the diagnosis and return the exit code.
///
/// # Errors
///
/// The report could not be written.
pub async fn run(options: &Options) -> Result<i32> {
    let examined = async {
        let home = resolve_home(options.home.as_deref())?;
        let folder = std::env::current_dir()
            .map_err(|error| format!("cannot tell which folder this is: {error}"))?;
        eprintln!(
            "Checking memory. This starts the server as your agent would, which can take up to \
             {} s.",
            START_LIMIT.as_secs()
        );
        examine(&home, &folder, &options.harnesses).await
    };
    let outcome = match examined.await {
        Ok(outcome) => outcome,
        Err(why) => {
            eprintln!("fmem doctor: {why}");
            return Ok(2);
        }
    };
    let text = if options.json {
        format!("{}\n", serde_json::to_string(&outcome)?)
    } else {
        render(&outcome)
    };
    // The caller exits the process, which would drop a buffered report.
    let mut stdout = std::io::stdout().lock();
    stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .context("writing the report")?;
    Ok(i32::from(matches!(
        outcome.verdict,
        Verdict::Broken | Verdict::CannotTell
    )))
}

/// The home to act on, or why there is none.
///
/// # Errors
///
/// `HOME` is unset and none was given, or it is not a directory.
pub fn resolve_home(explicit: Option<&Path>) -> Result<PathBuf, String> {
    let home = match explicit {
        Some(dir) => dir.to_path_buf(),
        None => std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or("HOME is not set; name the home with --home <dir>")?,
    };
    if !home.is_dir() {
        return Err(format!("{} is not a directory", home.display()));
    }
    Ok(home)
}

fn render(outcome: &Outcome) -> String {
    let mut out = String::new();
    if let Some(note) = &outcome.note {
        out.push_str(&format!("{note}.\n\n"));
    }
    for report in &outcome.harnesses {
        out.push_str(&format!("{}: {}\n", report.display, report.verdict.label()));
        for link in &report.links {
            out.push_str(&format!(
                "  {:<9} {:<12} {}\n",
                link.link,
                link.verdict.label(),
                link.detail
            ));
        }
        out.push('\n');
    }
    out.push_str(match outcome.verdict {
        Verdict::Ok | Verdict::Note => "Memory is working.\n",
        Verdict::Broken => "Memory is not working. Fix the BROKEN line, then run this again.\n",
        Verdict::CannotTell => "Something above could not be determined.\n",
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_broken_are_never_hidden_by_what_works() {
        use Verdict::{Broken, CannotTell, Note, Ok};
        let of = |verdicts: &[Verdict]| worst(verdicts.iter().copied());
        assert_eq!(of(&[Ok, Note]), Ok);
        assert_eq!(of(&[Note]), Note);
        assert_eq!(of(&[Ok, CannotTell, Note]), CannotTell);
        assert_eq!(of(&[CannotTell, Broken, Ok]), Broken);
    }

    /// The exact form the hook installer writes, and one that is not ours.
    #[test]
    fn a_registered_hook_is_recognised_and_must_be_able_to_run() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("settings.json");
        let script = home
            .path()
            .join(".config/ferrosa-memory/hooks/claude-recall.sh");
        assert_eq!(hooks_finding(&file, home.path()).verdict, Verdict::Note);
        let settings = json!({"hooks": {"UserPromptSubmit": [{"hooks": [
            {"type": "command", "command": "\"$HOME/.config/ferrosa-memory/hooks/claude-recall.sh\""},
            {"type": "command", "command": "/not/ours.sh"},
        ]}]}});
        std::fs::write(&file, settings.to_string()).unwrap();
        let broken = hooks_finding(&file, home.path());
        assert_eq!(broken.verdict, Verdict::Broken);
        assert!(broken.detail.contains(script.to_str().unwrap()));
        assert!(!broken.detail.contains("ours.sh"));
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        // Any executable will do.
        std::fs::hard_link(std::env::current_exe().unwrap(), &script)
            .or_else(|_| std::fs::copy("/bin/sh", &script).map(|_| ()))
            .unwrap();
        assert_eq!(hooks_finding(&file, home.path()).verdict, Verdict::Ok);
        std::fs::write(&file, "{").unwrap();
        let unread = hooks_finding(&file, home.path());
        assert_eq!(unread.verdict, Verdict::CannotTell);
    }

    /// A server with no database never stops trying, so the doctor must.
    #[tokio::test]
    async fn a_server_that_never_reaches_its_database_is_broken_in_bounded_time() {
        let script = r#"n=0; while read -r l; do n=$((n+1)); if [ $n = 1 ]
            then echo '{"id":1,"result":{}}'
            else echo "{\"id\":$n,\"error\":{\"code\":-32603,\"message\":\"no database\"}}"; fi; done"#;
        let launch = Launch {
            program: PathBuf::from("/bin/sh"),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: [(CONFIG_VARIABLE.to_owned(), "/my/config.toml".to_owned())].into(),
        };
        let answer = ask_started(&launch, Duration::from_secs(2)).await;
        let Answer::NotReady { why } = &answer else {
            panic!("{answer:?}");
        };
        assert!(why.contains("/my/config.toml"), "{why}");
    }

    #[test]
    fn missing_skills_are_named_and_are_not_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let none = skills_finding(dir.path());
        assert_eq!(none.verdict, Verdict::Note);
        std::fs::create_dir(dir.path().join("roadmap")).unwrap();
        let some = skills_finding(dir.path());
        assert_eq!(some.verdict, Verdict::Note);
        assert!(some.detail.contains("defer") && !some.detail.contains("roadmap"));
    }

    #[test]
    fn a_server_older_than_its_binary_is_broken() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("server");
        std::fs::write(&binary, "").unwrap();
        let hour = Duration::from_secs(3600);
        let mut running = Running {
            pid: 1,
            started: SystemTime::now() + hour,
            binary,
        };
        assert_eq!(stale_finding(Some(&running)).verdict, Verdict::Ok);
        running.started -= hour * 2;
        assert_eq!(stale_finding(Some(&running)).verdict, Verdict::Broken);
        std::fs::remove_file(&running.binary).unwrap();
        assert!(stale_finding(Some(&running)).detail.contains("gone"));
        assert_eq!(stale_finding(None).verdict, Verdict::Note);
    }

    #[test]
    fn bundled_skills_match_the_source_tree() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills");
        let mut on_disk: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().is_dir())
            .map(|entry| entry.file_name().into_string().unwrap())
            .collect();
        on_disk.sort();
        assert_eq!(BUNDLED_SKILLS, on_disk);
    }
}

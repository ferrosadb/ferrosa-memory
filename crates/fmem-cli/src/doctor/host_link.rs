//! Module: the `host` link -- is this Mac's Ferrosa Desktop install whole?
//!
//! ## The checks
//!
//! The ids and safety classes are the contract's "Host findings required in the
//! first cut" (ferrosa-suite `specs/desktop-onboarding/README.md`). Every check
//! is ALWAYS reported, so a shell can key on its id:
//!
//! | id | what is probed |
//! |---|---|
//! | `host.agents.not_loaded` | every Ferrosa plist in `~/Library/LaunchAgents` is loaded, and the three always-installed jobs have plists |
//! | `host.menubar.not_running` | `com.ferrosa.menubar` (from `/Library/LaunchAgents`) has a pid |
//! | `host.memory.not_serving` | the local memory system answers MCP `initialize` |
//! | `host.listener.not_running` | each installed `ai.ferrosa.listener.<channel>` job has a pid |
//! | `host.listener.stale_binary` | the listener job started after its `memory-sync` was last written |
//! | `host.listener.local_network_denied` | the live supervisor's `state/local-network/<label>.json` (the plist's `--network-state`) |
//! | `host.enrollment.memory_unregistered` | a usable enrollment record sits beside the device key |
//! | `host.enrollment.revoked_leftover` | the gateway still accepts that key (signed `GET /v1/devices`) |
//! | `host.streamer.screen_recording` | `state/screen-capture.json`'s `screen_recording_access` |
//!
//! ## Where the names come from
//!
//! Not invented here: the labels, plist locations and binaries are the ones the
//! installer writes (ferrosa-installer `crates/fmem-menubar/src/services.rs`
//! `ServiceId::label`, `scripts/build-services-pkg.sh` for the menu bar job and
//! the payload under `/Library/Application Support/FerrosaAI`). If the installer
//! renames one, this list must follow, and the fixture tests name every one.
//!
//! ## Never ok for something not probed
//!
//! Off macOS, every check is `cannot-tell` ("host checks are not implemented on
//! `<os>`"). On a Mac without the services package, likewise. An absent state file
//! is "not reported", which is `cannot-tell`, never `ok`.
//!
//! Every probe and every repair goes through [`Host`], so the fixtures run with
//! no launchd, no network, and no real home directory.
//!
//! Correctness: Correct when each check reports exactly what its probe saw, with
//! the path, label, pid or response it saw it in, and a check whose evidence was
//! never read is `cannot-tell`.
//! Last revised: 2026-11-06
//! Last changed: Local Network reads the supervisor's schema-1 state file
//! (ferrosa-installer 57e67b3), trusting only a live supervisor's word.

use std::io::Read as _;
use std::path::{Path, PathBuf};

use super::contract::{Check, Finding, Fix, MEMORY_LABEL, Safety, Step};
use super::{DeviceStanding, GatewayProbe, Host, HostOs, Job, Reach};
use crate::enrollment::{self, EnrollmentError, Located};
use crate::system::MemorySystem;

/// The ids, in report order.
pub const IDS: [&str; 9] = [
    AGENTS,
    MENUBAR,
    MEMORY,
    LISTENER_RUNNING,
    LISTENER_STALE,
    LISTENER_NETWORK,
    UNREGISTERED,
    REVOKED,
    SCREEN,
];

const AGENTS: &str = "host.agents.not_loaded";
const MENUBAR: &str = "host.menubar.not_running";
const MEMORY: &str = "host.memory.not_serving";
const LISTENER_RUNNING: &str = "host.listener.not_running";
const LISTENER_STALE: &str = "host.listener.stale_binary";
const LISTENER_NETWORK: &str = "host.listener.local_network_denied";
const UNREGISTERED: &str = "host.enrollment.memory_unregistered";
const REVOKED: &str = "host.enrollment.revoked_leftover";
const SCREEN: &str = "host.streamer.screen_recording";

/// The menu bar's launchd label (`build-services-pkg.sh`).
pub const MENUBAR_LABEL: &str = "com.ferrosa.menubar";

/// Jobs every services-package install has, enrolled or not.
const ALWAYS_INSTALLED: [&str; 3] = [
    MEMORY_LABEL,
    "com.ferrosa.coordinator",
    "com.ferrosa.fmux-daemon",
];

/// Jobs installed only in some states: the bundled database (not with an
/// external cluster), embeddings (once the model is downloaded), the
/// listeners and the screen-capture provider (once enrolled).
const SOMETIMES_INSTALLED: [&str; 5] = [
    "com.ferrosa.ferrosa",
    "com.ferrosa.embeddings",
    "ai.ferrosa.listener.dev",
    "ai.ferrosa.listener.prod",
    "com.ferrosa.screen-capture",
];

/// Every control-listener label, current then legacy (`LEGACY_LISTENER_LABELS`).
const LISTENER_LABELS: [&str; 4] = [
    "ai.ferrosa.listener.dev",
    "ai.ferrosa.listener.prod",
    "com.ferrosa.control-listener",
    "com.ferrosa.control-listener.prod",
];

/// Where macOS shows the Local Network switch for the listener's app.
const LOCAL_NETWORK_SETTING: &str = "Open System Settings \u{203a} Privacy & Security \u{203a} \
    Local Network and turn on FerrosaMenuBarLink";

/// The largest plist or state file read. These are a few hundred bytes; a
/// larger one is not one of ours and is refused rather than read whole.
const SMALL_FILE_CAP: u64 = 1024 * 1024;

/// Where everything lives, resolved once.
pub struct Layout {
    /// The home under inspection.
    pub home: PathBuf,
    /// `~/.ferrosa`.
    pub root: PathBuf,
    /// `~/Library/LaunchAgents`.
    pub agents: PathBuf,
    /// `/Library/Application Support/FerrosaAI` (under the host's system root).
    pub payload: PathBuf,
    /// `/Library/LaunchAgents/com.ferrosa.menubar.plist`.
    pub menubar_plist: PathBuf,
}

impl Layout {
    /// Resolve under a home and the host's system root.
    #[must_use]
    pub fn new(home: &Path, system_root: &Path) -> Self {
        let library = system_root.join("Library");
        Self {
            home: home.to_path_buf(),
            root: home.join(".ferrosa"),
            agents: home.join("Library").join("LaunchAgents"),
            payload: library.join("Application Support").join("FerrosaAI"),
            menubar_plist: library
                .join("LaunchAgents")
                .join(format!("{MENUBAR_LABEL}.plist")),
        }
    }

    /// The services package's menu bar binary: its presence is what says the
    /// package is installed.
    #[must_use]
    pub fn payload_menubar(&self) -> PathBuf {
        self.payload.join("bin").join("ferrosa-menubar")
    }

    /// The menu bar binary `--install-agents` is run from: the user copy the
    /// postinstall runs, else the payload's.
    #[must_use]
    pub fn menubar_for_install(&self) -> PathBuf {
        let user = self.root.join("bin").join("ferrosa-menubar");
        if user.is_file() {
            user
        } else {
            self.payload_menubar()
        }
    }

    /// The skill bundle the services package ships.
    #[must_use]
    pub fn skills_source(&self) -> PathBuf {
        self.payload.join("skills")
    }

    /// A user launch agent's plist.
    #[must_use]
    pub fn agent_plist(&self, label: &str) -> PathBuf {
        self.agents.join(format!("{label}.plist"))
    }
}

/// Every host check, in [`IDS`] order.
pub async fn findings<H: Host>(home: &Path, host: &mut H) -> Vec<Finding> {
    let os = host.os();
    if os != HostOs::MacOs {
        return all_cannot_tell(&format!(
            "host checks are not implemented on {}: only macOS has them so far, so nothing \
             about this machine's services was probed",
            os.name()
        ));
    }
    let layout = Layout::new(home, &host.system_root());
    if !layout.payload_menubar().is_file() {
        return all_cannot_tell(&format!(
            "the Ferrosa Desktop services package is not installed ({} does not exist), so \
             there are no Ferrosa services on this Mac to check",
            layout.payload_menubar().display()
        ));
    }
    let uid = host.uid();
    let identity = Identity::read(&layout, host);
    let listeners = installed_listeners(&layout);
    vec![
        agents(&layout, host, uid),
        menubar(&layout, host, uid),
        memory(&layout, host, uid).await,
        listener_running(&layout, &listeners, identity.usable(), host, uid),
        listener_stale(&layout, &listeners, host, uid),
        listener_network(&layout, &listeners, host),
        unregistered(&identity),
        revoked(&identity, host, uid).await,
        screen_recording(&layout),
    ]
}

/// Every check, unknown for the same reason.
fn all_cannot_tell(why: &str) -> Vec<Finding> {
    IDS.iter()
        .map(|id| Finding::host(id, Check::CannotTell, summary_unknown(id), why, None))
        .collect()
}

/// What a check is about, for an unknown verdict's summary.
fn summary_unknown(id: &str) -> String {
    let what = match id {
        AGENTS => "launch agents",
        MENUBAR => "the menu bar",
        MEMORY => "the memory server",
        LISTENER_RUNNING => "the control listener",
        LISTENER_STALE => "the control listener's build",
        LISTENER_NETWORK => "Local Network access",
        UNREGISTERED => "this Mac's memory registration",
        REVOKED => "this Mac's device identity",
        _ => "Screen Recording",
    };
    format!("Cannot tell the state of {what}")
}

// ─── launch agents ───────────────────────────────────────────────────────────

/// `host.agents.not_loaded`.
fn agents<H: Host>(layout: &Layout, host: &mut H, uid: u32) -> Finding {
    let missing: Vec<&str> = ALWAYS_INSTALLED
        .iter()
        .copied()
        .filter(|label| !layout.agent_plist(label).is_file())
        .collect();
    let mut not_loaded: Vec<PathBuf> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut loaded = 0usize;
    for label in ALWAYS_INSTALLED.iter().chain(SOMETIMES_INSTALLED.iter()) {
        let plist = layout.agent_plist(label);
        if !plist.is_file() {
            continue;
        }
        match host.job(label) {
            Job::Loaded { .. } => loaded += 1,
            Job::NotLoaded => not_loaded.push(plist),
            Job::Unknown(why) => unknown.push(format!("{label}: {why}")),
        }
    }
    if !missing.is_empty() {
        let fix = Fix::runnable(
            Safety::Safe,
            "Reinstall and reload the Ferrosa launch agents",
            vec![Step::InstallAgents {
                menubar: layout.menubar_for_install(),
            }],
            uid,
        );
        return Finding::host(
            AGENTS,
            Check::Fail,
            "Ferrosa launch agents are missing",
            format!(
                "no plist in {} for {} (an Unload, or an upgrade that stopped part way, removes \
                 them){}",
                layout.agents.display(),
                missing.join(", "),
                unloaded_suffix(&not_loaded)
            ),
            Some(fix),
        );
    }
    if !not_loaded.is_empty() {
        let fix = Fix::runnable(
            Safety::Safe,
            "Reload the Ferrosa launch agents",
            not_loaded
                .iter()
                .map(|plist| Step::Bootstrap {
                    plist: plist.clone(),
                })
                .collect(),
            uid,
        );
        return Finding::host(
            AGENTS,
            Check::Fail,
            "Ferrosa launch agents are not loaded",
            format!("launchd has no job for {}", list_paths(&not_loaded)),
            Some(fix),
        );
    }
    if !unknown.is_empty() {
        return Finding::host(
            AGENTS,
            Check::CannotTell,
            summary_unknown(AGENTS),
            format!("launchctl could not say: {}", unknown.join("; ")),
            None,
        );
    }
    Finding::host(
        AGENTS,
        Check::Ok,
        "Ferrosa launch agents are loaded",
        format!(
            "{loaded} Ferrosa job(s) in {} are loaded",
            layout.agents.display()
        ),
        None,
    )
}

fn unloaded_suffix(not_loaded: &[PathBuf]) -> String {
    if not_loaded.is_empty() {
        String::new()
    } else {
        format!("; also not loaded: {}", list_paths(not_loaded))
    }
}

fn list_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The fix that brings one job up: bootstrap if launchd lacks it, else start it.
fn bring_up(label: &str, plist: &Path, job: &Job, restart: bool, describe: &str, uid: u32) -> Fix {
    let step = match job {
        Job::NotLoaded => Step::Bootstrap {
            plist: plist.to_path_buf(),
        },
        Job::Loaded { .. } | Job::Unknown(_) => Step::Kickstart {
            label: label.to_owned(),
            restart,
        },
    };
    Fix::runnable(Safety::Safe, describe, vec![step], uid)
}

// ─── menu bar ────────────────────────────────────────────────────────────────

/// `host.menubar.not_running`.
fn menubar<H: Host>(layout: &Layout, host: &mut H, uid: u32) -> Finding {
    let plist = &layout.menubar_plist;
    if !plist.is_file() {
        return Finding::host(
            MENUBAR,
            Check::Fail,
            "The menu bar is not installed",
            format!("{} does not exist", plist.display()),
            Some(Fix::manual(
                "Reinstall the Ferrosa Desktop services package: its menu bar job is missing",
            )),
        );
    }
    let job = host.job(MENUBAR_LABEL);
    match &job {
        Job::Loaded { pid: Some(pid) } => Finding::host(
            MENUBAR,
            Check::Ok,
            "The menu bar is running",
            format!("{MENUBAR_LABEL} is running as pid {pid}"),
            None,
        ),
        Job::Unknown(why) => Finding::host(
            MENUBAR,
            Check::CannotTell,
            summary_unknown(MENUBAR),
            format!("launchctl could not say whether {MENUBAR_LABEL} runs: {why}"),
            None,
        ),
        Job::Loaded { pid: None } | Job::NotLoaded => Finding::host(
            MENUBAR,
            Check::Fail,
            "The menu bar is not running",
            match job {
                Job::NotLoaded => {
                    format!("launchd has no {MENUBAR_LABEL} job ({})", plist.display())
                }
                _ => format!("{MENUBAR_LABEL} is loaded but has no process"),
            },
            Some(bring_up(
                MENUBAR_LABEL,
                plist,
                &job,
                false,
                "Relaunch the menu bar",
                uid,
            )),
        ),
    }
}

// ─── memory server ───────────────────────────────────────────────────────────

/// `host.memory.not_serving`.
async fn memory<H: Host>(layout: &Layout, host: &mut H, uid: u32) -> Finding {
    let Some(url) = super::host_endpoint(&layout.home) else {
        return Finding::host(
            MEMORY,
            Check::CannotTell,
            summary_unknown(MEMORY),
            format!(
                "no memory system is configured under {}: no config names a [server] http_port",
                layout.root.display()
            ),
            None,
        );
    };
    let plist = layout.agent_plist(MEMORY_LABEL);
    match host.reach(&url).await {
        Reach::Answers { version } => Finding::host(
            MEMORY,
            Check::Ok,
            "The memory server is serving",
            match version {
                Some(version) => format!("{url} answered (build {version})"),
                None => format!("{url} answered"),
            },
            None,
        ),
        Reach::NotMemory { detail } => Finding::host(
            MEMORY,
            Check::Fail,
            "Something other than the memory server holds its port",
            format!("{url} answers, but not as a memory server ({detail})"),
            Some(Fix::manual(format!(
                "Stop the program answering at {url}: restarting the memory server cannot take \
                 a port another program holds"
            ))),
        ),
        Reach::Down { detail } => {
            let fix = if plist.is_file() {
                let job = host.job(MEMORY_LABEL);
                bring_up(
                    MEMORY_LABEL,
                    &plist,
                    &job,
                    true,
                    "Restart the memory server",
                    uid,
                )
            } else {
                Fix::runnable(
                    Safety::Safe,
                    "Reinstall and reload the Ferrosa launch agents",
                    vec![Step::InstallAgents {
                        menubar: layout.menubar_for_install(),
                    }],
                    uid,
                )
            };
            Finding::host(
                MEMORY,
                Check::Fail,
                "The memory server is not serving",
                format!("{url} does not answer ({detail})"),
                Some(fix),
            )
        }
    }
}

// ─── control listener ────────────────────────────────────────────────────────

/// The listener labels with a plist installed.
fn installed_listeners(layout: &Layout) -> Vec<&'static str> {
    LISTENER_LABELS
        .iter()
        .copied()
        .filter(|label| layout.agent_plist(label).is_file())
        .collect()
}

/// `host.listener.not_running`.
fn listener_running<H: Host>(
    layout: &Layout,
    listeners: &[&'static str],
    enrolled: bool,
    host: &mut H,
    uid: u32,
) -> Finding {
    if listeners.is_empty() {
        if enrolled {
            return Finding::host(
                LISTENER_RUNNING,
                Check::Fail,
                "The control listener is not installed",
                format!(
                    "this Mac is enrolled but {} holds no ai.ferrosa.listener.<channel> plist",
                    layout.agents.display()
                ),
                Some(Fix::runnable(
                    Safety::Safe,
                    "Reinstall and reload the Ferrosa launch agents",
                    vec![Step::InstallAgents {
                        menubar: layout.menubar_for_install(),
                    }],
                    uid,
                )),
            );
        }
        return Finding::host(
            LISTENER_RUNNING,
            Check::Ok,
            "No control listener is expected yet",
            "no listener is installed because this Mac has not enrolled; see \
             host.enrollment.memory_unregistered",
            None,
        );
    }
    let mut steps = Vec::new();
    let mut down = Vec::new();
    let mut up = Vec::new();
    let mut unknown = Vec::new();
    for label in listeners {
        match host.job(label) {
            Job::Loaded { pid: Some(pid) } => up.push(format!("{label} (pid {pid})")),
            Job::Loaded { pid: None } => {
                down.push(format!("{label} is loaded but has no process"));
                steps.push(Step::Kickstart {
                    label: (*label).to_owned(),
                    restart: false,
                });
            }
            Job::NotLoaded => {
                down.push(format!("launchd has no {label} job"));
                steps.push(Step::Bootstrap {
                    plist: layout.agent_plist(label),
                });
            }
            Job::Unknown(why) => unknown.push(format!("{label}: {why}")),
        }
    }
    if !steps.is_empty() {
        return Finding::host(
            LISTENER_RUNNING,
            Check::Fail,
            "The control listener is not running",
            down.join("; "),
            Some(Fix::runnable(
                Safety::Safe,
                "Restart the control listener",
                steps,
                uid,
            )),
        );
    }
    if !unknown.is_empty() {
        return Finding::host(
            LISTENER_RUNNING,
            Check::CannotTell,
            summary_unknown(LISTENER_RUNNING),
            format!("launchctl could not say: {}", unknown.join("; ")),
            None,
        );
    }
    Finding::host(
        LISTENER_RUNNING,
        Check::Ok,
        "The control listener is running",
        up.join(", "),
        None,
    )
}

/// `host.listener.stale_binary`.
///
/// The job's pid is the `ferrosa-menubar --run-service` supervisor, which
/// starts the listener when it starts, so its start time is compared with the
/// `memory-sync` its plist names after `--`.
fn listener_stale<H: Host>(
    layout: &Layout,
    listeners: &[&'static str],
    host: &mut H,
    uid: u32,
) -> Finding {
    if listeners.is_empty() {
        return Finding::host(
            LISTENER_STALE,
            Check::Ok,
            "No control listener is installed",
            "no listener is installed, so none can be running an old build",
            None,
        );
    }
    let mut stale = Vec::new();
    let mut fresh = Vec::new();
    let mut unknown = Vec::new();
    for label in listeners {
        match listener_build(layout, label, host) {
            Build::Stale(detail) => stale.push((*label, detail)),
            Build::Fresh(detail) => fresh.push(detail),
            Build::Unknown(detail) => unknown.push(detail),
        }
    }
    if !stale.is_empty() {
        let steps = stale
            .iter()
            .map(|(label, _)| Step::Kickstart {
                label: (*label).to_owned(),
                restart: true,
            })
            .collect();
        let detail = stale
            .iter()
            .map(|(_, detail)| detail.as_str())
            .collect::<Vec<_>>()
            .join("; ");
        return Finding::host(
            LISTENER_STALE,
            Check::Fail,
            "The control listener runs a replaced build",
            detail,
            Some(Fix::runnable(
                Safety::Safe,
                "Restart the control listener so it runs the new build",
                steps,
                uid,
            )),
        );
    }
    if !unknown.is_empty() {
        return Finding::host(
            LISTENER_STALE,
            Check::CannotTell,
            summary_unknown(LISTENER_STALE),
            unknown.join("; "),
            None,
        );
    }
    Finding::host(
        LISTENER_STALE,
        Check::Ok,
        "The control listener runs the installed build",
        fresh.join("; "),
        None,
    )
}

enum Build {
    Stale(String),
    Fresh(String),
    Unknown(String),
}

fn listener_build<H: Host>(layout: &Layout, label: &str, host: &mut H) -> Build {
    let plist = layout.agent_plist(label);
    let Some(program) = read_small(&plist)
        .ok()
        .and_then(|xml| supervised_program(&xml))
    else {
        return Build::Unknown(format!("cannot read the program {} runs", plist.display()));
    };
    let pid = match host.job(label) {
        Job::Loaded { pid: Some(pid) } => pid,
        Job::Loaded { pid: None } | Job::NotLoaded => {
            return Build::Unknown(format!(
                "{label} is not running, so there is no running build to compare (see {LISTENER_RUNNING})"
            ));
        }
        Job::Unknown(why) => return Build::Unknown(format!("{label}: {why}")),
    };
    let Some(running) = host.process(pid) else {
        return Build::Unknown(format!("cannot see when {label} (pid {pid}) started"));
    };
    let started = super::format_time(running.started);
    let Ok(written) = std::fs::metadata(&program).and_then(|m| m.modified()) else {
        return Build::Stale(format!(
            "{label} (pid {pid}) started {started} from {}, which is gone from disk",
            program.display()
        ));
    };
    if written > running.started {
        return Build::Stale(format!(
            "{label} (pid {pid}) started {started}, but {} was replaced at {}",
            program.display(),
            super::format_time(written)
        ));
    }
    Build::Fresh(format!(
        "{label} (pid {pid}) started {started}; {} was last written {}",
        program.display(),
        super::format_time(written)
    ))
}

/// `host.listener.local_network_denied`.
///
/// Read from the supervisor's state file, schema 1 (ferrosa-installer
/// 57e67b3): `~/.ferrosa/state/local-network/<label>.json`, at the path the
/// plist passes as `--network-state`. The supervisor writes `denied:false` when
/// it starts, `denied:true` on the first refusal of an outage, `denied:false`
/// again after 120 s without one, and removes the file when the service stops.
///
/// Only a live supervisor's word counts. Absent, unparsable, another schema,
/// or written by a supervisor that is not the job's running pid (a SIGKILLed
/// one leaves its file behind) is `cannot-tell`.
fn listener_network<H: Host>(layout: &Layout, listeners: &[&'static str], host: &mut H) -> Finding {
    if listeners.is_empty() {
        return Finding::host(
            LISTENER_NETWORK,
            Check::Ok,
            "No control listener is installed",
            "no listener is installed, so none can be refused the local network",
            None,
        );
    }
    let mut denied = Vec::new();
    let mut allowed = Vec::new();
    let mut unknown = Vec::new();
    for label in listeners {
        match network_report(layout, label, host) {
            Network::Denied(detail) => denied.push(detail),
            Network::Allowed(detail) => allowed.push(detail),
            Network::Unknown(detail) => unknown.push(detail),
        }
    }
    if !denied.is_empty() {
        return Finding::host(
            LISTENER_NETWORK,
            Check::Fail,
            "macOS is blocking the control listener's local network access",
            format!("sends fail with No route to host: {}", denied.join("; ")),
            Some(Fix::manual(LOCAL_NETWORK_SETTING)),
        );
    }
    if !unknown.is_empty() {
        return Finding::host(
            LISTENER_NETWORK,
            Check::CannotTell,
            summary_unknown(LISTENER_NETWORK),
            unknown.join("; "),
            None,
        );
    }
    Finding::host(
        LISTENER_NETWORK,
        Check::Ok,
        "The control listener can reach the local network",
        allowed.join("; "),
        None,
    )
}

enum Network {
    Denied(String),
    Allowed(String),
    Unknown(String),
}

/// One listener's Local Network state, from its live supervisor only.
fn network_report<H: Host>(layout: &Layout, label: &str, host: &mut H) -> Network {
    let plist = layout.agent_plist(label);
    let Some(arguments) = read_small(&plist)
        .ok()
        .and_then(|xml| program_arguments(&xml))
    else {
        return Network::Unknown(format!(
            "cannot read the arguments {} runs",
            plist.display()
        ));
    };
    let Some(state) = network_state_argument(&arguments) else {
        return Network::Unknown(format!(
            "{label}'s supervisor is not started with --network-state ({}), so it does not \
             report Local Network state: the installed menu bar predates ferrosa-installer \
             57e67b3",
            plist.display()
        ));
    };
    let shown = state.display();
    let text = match read_small(&state) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Network::Unknown(format!(
                "no Local Network state at {shown}: the supervisor writes it when it starts and \
                 removes it when the service stops, so {label} has not reported"
            ));
        }
        Err(error) => return Network::Unknown(format!("cannot read {shown}: {error}")),
    };
    let doc = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(doc) => doc,
        Err(error) => return Network::Unknown(format!("{shown} is not JSON ({error})")),
    };
    let field = |name: &str| doc.get(name).and_then(serde_json::Value::as_u64);
    match field("schema") {
        Some(1) => {}
        Some(other) => {
            return Network::Unknown(format!(
                "{shown} is schema {other}; this doctor reads schema 1"
            ));
        }
        None => return Network::Unknown(format!("{shown} names no schema")),
    }
    let Some(denied) = doc.get("denied").and_then(serde_json::Value::as_bool) else {
        return Network::Unknown(format!("{shown} has no boolean `denied`"));
    };
    let Some(supervisor) = field("supervisorPid").and_then(|pid| u32::try_from(pid).ok()) else {
        return Network::Unknown(format!("{shown} names no supervisorPid"));
    };
    if let Some(stale) = stale_supervisor(label, supervisor, host) {
        return Network::Unknown(format!("{shown} is stale: {stale}"));
    }
    if !denied {
        return Network::Allowed(format!(
            "{label}'s supervisor (pid {supervisor}) reports no refusal in {shown}"
        ));
    }
    let since = field("since").map_or_else(
        || "an unreported time".to_owned(),
        |secs| super::format_time(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs)),
    );
    let refused = field("refused").unwrap_or(0);
    Network::Denied(format!(
        "{label} has been refused since {since}, {refused} refused so far ({shown})"
    ))
}

/// Why a state file's writer is not the job's live supervisor, if it is not.
/// The job's pid is the supervisor (`ferrosa-menubar --run-service`).
fn stale_supervisor<H: Host>(label: &str, supervisor: u32, host: &mut H) -> Option<String> {
    match host.job(label) {
        Job::Loaded { pid: Some(pid) } if pid == supervisor => None,
        Job::Loaded { pid: Some(pid) } => Some(format!(
            "written by supervisor pid {supervisor}, but {label} now runs as pid {pid}"
        )),
        _ if host.process(supervisor).is_some() => None,
        _ => Some(format!(
            "written by supervisor pid {supervisor}, which is not running; a supervisor killed \
             without cleaning up leaves its last state behind"
        )),
    }
}

// ─── enrollment ──────────────────────────────────────────────────────────────

/// This Mac's memory identity, as read once.
enum Identity {
    /// Could not even tell which memory system is This Mac's.
    Unknown(String),
    /// The system, its key, and every enrollment record beside it.
    Read {
        system: MemorySystem,
        key: PathBuf,
        key_present: bool,
        located: Vec<Located>,
        /// Where the primary record would be, for the message when there is none.
        expected_record: PathBuf,
    },
}

impl Identity {
    fn read<H: Host>(layout: &Layout, host: &mut H) -> Self {
        let systems = match crate::servers::known_systems(&layout.root) {
            Ok(systems) => systems,
            Err(error) => return Self::Unknown(format!("cannot list memory systems: {error}")),
        };
        let Some(system) = systems.into_iter().next() else {
            return Self::Unknown(format!(
                "no memory system is configured under {}",
                layout.root.display()
            ));
        };
        let key = system.key_path(&layout.root);
        let key_present = key.is_file();
        let fingerprint = if key_present {
            match host.fingerprint(&key) {
                Ok(fingerprint) => Some(fingerprint),
                Err(error) => {
                    return Self::Unknown(format!("cannot read {}: {error}", key.display()));
                }
            }
        } else {
            None
        };
        match enrollment::load_all(&layout.root, &system, fingerprint.as_deref()) {
            Ok(located) => Self::Read {
                expected_record: system.enrollment_path(&layout.root),
                system,
                key,
                key_present,
                located,
            },
            Err(error) => Self::Unknown(error.to_string()),
        }
    }

    fn usable(&self) -> bool {
        matches!(self, Self::Read { located, .. } if located.iter().any(|l| l.usable().is_some()))
    }
}

/// `host.enrollment.memory_unregistered`.
fn unregistered(identity: &Identity) -> Finding {
    let sign_in = || Fix::manual("Sign in from the Ferrosa AI app");
    match identity {
        Identity::Unknown(why) => Finding::host(
            UNREGISTERED,
            Check::CannotTell,
            summary_unknown(UNREGISTERED),
            why.clone(),
            None,
        ),
        Identity::Read {
            system,
            located,
            expected_record,
            ..
        } => {
            if let Some(record) = located.iter().find_map(Located::usable) {
                return Finding::host(
                    UNREGISTERED,
                    Check::Ok,
                    "This Mac's memory is registered",
                    format!(
                        "memory system {} is enrolled with {} as device {}",
                        system.port, record.enrollment.console_url, record.enrollment.device_id
                    ),
                    None,
                );
            }
            let detail = if located.is_empty() {
                format!(
                    "memory system {} has no enrollment record ({})",
                    system.port,
                    expected_record.display()
                )
            } else {
                format!(
                    "memory system {} has no usable enrollment: {}",
                    system.port,
                    problems(located)
                )
            };
            Finding::host(
                UNREGISTERED,
                Check::Fail,
                "This Mac's memory is not registered with your account",
                detail,
                Some(sign_in()),
            )
        }
    }
}

fn problems(located: &[Located]) -> String {
    located
        .iter()
        .map(|l| match &l.problem {
            Some(problem) => problem.to_string(),
            None => format!("{} is usable", l.path.display()),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// `host.enrollment.revoked_leftover`.
async fn revoked<H: Host>(identity: &Identity, host: &mut H, uid: u32) -> Finding {
    let (system, key, key_present, located) = match identity {
        Identity::Unknown(why) => {
            return Finding::host(
                REVOKED,
                Check::CannotTell,
                summary_unknown(REVOKED),
                why.clone(),
                None,
            );
        }
        Identity::Read {
            system,
            key,
            key_present,
            located,
            ..
        } => (system, key, key_present, located),
    };
    if located.is_empty() {
        return Finding::host(
            REVOKED,
            Check::Ok,
            "No device identity is left over",
            format!("memory system {} has no enrollment record", system.port),
            None,
        );
    }
    let mut leftovers: Vec<String> = Vec::new();
    let mut steps: Vec<Step> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    let mut accepted: Vec<String> = Vec::new();
    for found in located {
        match (&found.problem, found.usable()) {
            (Some(problem), _) => {
                // A record that does not match the key beside it -- or has no
                // key -- can never sign anything. Only the RECORD is stale; a
                // key that exists may belong to a newer enrollment.
                leftovers.push(problem.to_string());
                if !matches!(problem, EnrollmentError::Io { .. }) {
                    steps.push(Step::ForgetEnrollment {
                        port: system.port,
                        record: found.path.clone(),
                    });
                }
            }
            (None, Some(record)) => {
                let Some(gateway) = record.gateway_url.clone() else {
                    unknown.push(format!(
                        "{} records no memory gateway, so whether it is still accepted cannot be asked",
                        found.path.display()
                    ));
                    continue;
                };
                let probe = GatewayProbe {
                    key: key.clone(),
                    gateway,
                    device_id: record.enrollment.device_id.clone(),
                };
                match host.standing(&probe).await {
                    DeviceStanding::Accepted => accepted.push(format!(
                        "{} accepts device {}",
                        probe.gateway, probe.device_id
                    )),
                    DeviceStanding::Unknown(why) => unknown.push(why),
                    DeviceStanding::Revoked(why) => {
                        leftovers.push(format!("device {}: {why}", probe.device_id));
                        steps.push(Step::ForgetEnrollment {
                            port: system.port,
                            record: found.path.clone(),
                        });
                        if *key_present {
                            steps.push(Step::RemoveKey { key: key.clone() });
                        }
                    }
                }
            }
            (None, None) => unknown.push(format!("{} is empty", found.path.display())),
        }
    }
    if !leftovers.is_empty() {
        let fix = if steps.is_empty() {
            Fix::manual("Remove the unreadable enrollment record by hand")
        } else {
            dedup_steps(&mut steps);
            Fix::runnable(
                Safety::Consent,
                "Clear the revoked device identity from this Mac",
                steps,
                uid,
            )
        };
        return Finding::host(
            REVOKED,
            Check::Fail,
            "A revoked or broken device identity is left on this Mac",
            leftovers.join("; "),
            Some(fix),
        );
    }
    if !unknown.is_empty() {
        return Finding::host(
            REVOKED,
            Check::CannotTell,
            summary_unknown(REVOKED),
            unknown.join("; "),
            None,
        );
    }
    Finding::host(
        REVOKED,
        Check::Ok,
        "This Mac's device identity is accepted",
        accepted.join("; "),
        None,
    )
}

fn dedup_steps(steps: &mut Vec<Step>) {
    let mut seen: Vec<Step> = Vec::new();
    steps.retain(|step| {
        if seen.contains(step) {
            return false;
        }
        seen.push(step.clone());
        true
    });
}

// ─── streamer ────────────────────────────────────────────────────────────────

/// `host.streamer.screen_recording`. No fix in any state: macOS asks when a
/// screen share starts, and the contract makes `denied` a warning only.
fn screen_recording(layout: &Layout) -> Finding {
    let status = layout.root.join("state").join("screen-capture.json");
    let text = match read_small(&status) {
        Ok(text) => text,
        Err(error) => {
            return Finding::host(
                SCREEN,
                Check::CannotTell,
                summary_unknown(SCREEN),
                format!(
                    "{} could not be read ({error}): the screen-capture app has not reported",
                    status.display()
                ),
                None,
            );
        }
    };
    let access = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|doc| {
            doc.get("screen_recording_access")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    match access.as_deref() {
        Some("granted") => Finding::host(
            SCREEN,
            Check::Ok,
            "Screen Recording is allowed",
            format!("{}: screen_recording_access = granted", status.display()),
            None,
        ),
        Some("not_requested") => Finding::host(
            SCREEN,
            Check::Ok,
            "Screen Recording has not been requested yet",
            format!(
                "{}: screen_recording_access = not_requested. macOS asks the first time a \
                 screen share starts",
                status.display()
            ),
            None,
        ),
        Some("denied") => Finding::host(
            SCREEN,
            Check::Warn,
            "Screen Recording is denied",
            format!(
                "{}: screen_recording_access = denied. Screen sharing to your devices will not \
                 work until it is allowed in System Settings \u{203a} Privacy & Security \u{203a} \
                 Screen & System Audio Recording",
                status.display()
            ),
            None,
        ),
        Some(other) => Finding::host(
            SCREEN,
            Check::CannotTell,
            summary_unknown(SCREEN),
            format!(
                "{}: unrecognised screen_recording_access {other:?}",
                status.display()
            ),
            None,
        ),
        None => Finding::host(
            SCREEN,
            Check::CannotTell,
            summary_unknown(SCREEN),
            format!(
                "{} does not report screen_recording_access: the installed screen-capture app \
                 predates it (ferrosa-streamer DT-88)",
                status.display()
            ),
            None,
        ),
    }
}

// ─── small readers ───────────────────────────────────────────────────────────

/// Read a small file, refusing one larger than [`SMALL_FILE_CAP`].
fn read_small(path: &Path) -> std::io::Result<String> {
    let file = std::fs::File::open(path)?;
    let mut text = String::new();
    file.take(SMALL_FILE_CAP + 1).read_to_string(&mut text)?;
    if text.len() as u64 > SMALL_FILE_CAP {
        return Err(std::io::Error::other(format!(
            "larger than {SMALL_FILE_CAP} bytes, so not a Ferrosa file"
        )));
    }
    Ok(text)
}

/// A generated plist's `ProgramArguments`, unescaped. The plist is capped by
/// [`read_small`], so the list is bounded.
fn program_arguments(xml: &str) -> Option<Vec<String>> {
    let after_key = xml.split("<key>ProgramArguments</key>").nth(1)?;
    let array = after_key.split("</array>").next()?;
    Some(
        array
            .split("<string>")
            .skip(1)
            .filter_map(|chunk| chunk.split("</string>").next())
            .map(|s| {
                s.replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&amp;", "&")
            })
            .collect(),
    )
}

/// The program a generated plist supervises: the argument after `--`, or the
/// first argument when there is no supervisor.
fn supervised_program(xml: &str) -> Option<PathBuf> {
    let strings = program_arguments(xml)?;
    let program = match strings.iter().position(|s| s == "--") {
        Some(at) => strings.get(at + 1)?,
        None => strings.first()?,
    };
    Some(PathBuf::from(program))
}

/// The `--network-state <path>` the supervisor was started with: inside the
/// `--run-service` envelope, so before `--`. Absent on an install that
/// predates ferrosa-installer 57e67b3.
fn network_state_argument(arguments: &[String]) -> Option<PathBuf> {
    let envelope = arguments
        .iter()
        .position(|s| s == "--")
        .map_or(arguments, |end| arguments.get(..end).unwrap_or(arguments));
    let at = envelope.iter().position(|s| s == "--network-state")?;
    envelope.get(at + 1).map(PathBuf::from)
}

#[cfg(test)]
mod tests;

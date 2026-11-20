//! The host link against pinned host facts: one healthy Mac, then each fault.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::*;
use crate::doctor::contract::{self, Check, FixMode, Safety};
use crate::doctor::tests::FakeHost;
use crate::doctor::{DeviceStanding, HostOs, Job, Running, examine_and_fix};

const PORT: u16 = 43971;
const DEVICE: &str = "3f2a9c1e-0000-4000-8000-000000000001";
const FINGERPRINT: &str = "ab12cd34";
const GATEWAY: &str = "https://api.dev.fmem.ai";

/// A Mac with the services package installed, enrolled, and every job up.
struct Mac {
    home: tempfile::TempDir,
    _system: tempfile::TempDir,
    host: FakeHost,
}

impl Mac {
    fn healthy() -> Self {
        let home = tempfile::tempdir().expect("home");
        let system = tempfile::tempdir().expect("system root");
        let layout = Layout::new(home.path(), system.path());
        write(&layout.payload_menubar(), "#!/bin/sh\n");
        write(&layout.menubar_plist, "<plist/>");
        write(
            &layout.root.join("config").join("ferrosa-memory.toml"),
            &format!("[server]\nhttp_port = {PORT}\n"),
        );
        let mut host = FakeHost::answering("0.54.8");
        host.os = HostOs::MacOs;
        host.system_root = system.path().to_path_buf();
        let url = crate::mcp::resolve_endpoint(None, None, PORT);
        host.answers
            .insert(url.clone(), crate::doctor::Reach::Answers { version: None });
        host.memory_url = Some(url);
        host.jobs
            .insert(MENUBAR_LABEL.to_owned(), Job::Loaded { pid: Some(100) });
        let mut pid = 200;
        for label in ALWAYS_INSTALLED {
            write(&layout.agent_plist(label), "<plist/>");
            pid += 1;
            host.jobs
                .insert(label.to_owned(), Job::Loaded { pid: Some(pid) });
        }
        let mut mac = Self {
            home,
            _system: system,
            host,
        };
        mac.enroll();
        mac.install_listener("ai.ferrosa.listener.dev", 4242);
        mac.report_network("ai.ferrosa.listener.dev", false);
        write(
            &mac.layout().root.join("state").join("screen-capture.json"),
            r#"{"screen_recording":"granted","screen_recording_access":"granted"}"#,
        );
        mac
    }

    fn layout(&self) -> Layout {
        Layout::new(self.home.path(), &self.host.system_root)
    }

    fn key(&self) -> PathBuf {
        self.layout()
            .root
            .join("config")
            .join("devices")
            .join(format!("{PORT}.json"))
    }

    fn record(&self) -> PathBuf {
        self.layout()
            .root
            .join("config")
            .join("devices")
            .join(format!("{PORT}.enrollment.json"))
    }

    fn enroll(&mut self) {
        write(&self.key(), "{\"key\":\"pinned by the fake host\"}");
        write(
            &self.record(),
            &serde_json::json!({
                "contract": crate::enrollment::CONTRACT,
                "system_port": PORT,
                "device_id": DEVICE,
                "fingerprint": FINGERPRINT,
                "kind": "memory",
                "label": "mac:43971",
                "email": "ben@example.com",
                "console_url": "https://console.dev.fmem.ai",
                "gateway_url": GATEWAY,
            })
            .to_string(),
        );
        self.host
            .fingerprints
            .insert(self.key(), FINGERPRINT.to_owned());
        self.host
            .standings
            .insert(DEVICE.to_owned(), DeviceStanding::Accepted);
    }

    /// A listener job whose supervisor started a minute after its binary was written.
    fn install_listener(&mut self, label: &str, pid: u32) {
        let layout = self.layout();
        let program = layout.root.join("bin").join("memory-sync");
        write(&program, "#!/bin/sh\n");
        // The argv ferrosa-installer 57e67b3 writes: `--network-state` inside
        // the --run-service envelope says the supervisor reports the state.
        write(
            &layout.agent_plist(label),
            &format!(
                "<plist><dict><key>Label</key><string>{label}</string>\
                 <key>ProgramArguments</key><array>\
                 <string>{}</string><string>--run-service</string>\
                 <string>--stderr</string><string>x</string>\
                 <string>--network-state</string><string>{}</string><string>--</string>\
                 <string>{}</string><string>control-listen</string></array></dict></plist>",
                layout.root.join("bin/ferrosa-menubar").display(),
                network_state(&layout, label).display(),
                program.display()
            ),
        );
        self.host
            .jobs
            .insert(label.to_owned(), Job::Loaded { pid: Some(pid) });
        self.host.processes.insert(
            pid,
            Running {
                pid,
                started: SystemTime::now() + Duration::from_secs(60),
                binary: layout.root.join("bin/ferrosa-menubar"),
            },
        );
    }

    /// The supervisor's state file, as ferrosa-installer 57e67b3 writes it,
    /// from the job's own supervisor.
    fn report_network(&self, label: &str, denied: bool) {
        let pid = match self.host.jobs.get(label) {
            Some(Job::Loaded { pid: Some(pid) }) => *pid,
            _ => 4242,
        };
        self.write_network(label, denied, pid);
    }

    fn write_network(&self, label: &str, denied: bool, supervisor: u32) {
        let (since, refused) = if denied {
            ("1762300800", 7)
        } else {
            ("null", 0)
        };
        write(
            &network_state(&self.layout(), label),
            &format!(
                "{{\"schema\":1,\"service\":\"{label}\",\"denied\":{denied},\"since\":{since},\
                 \"refused\":{refused},\"updatedAt\":1762300860,\"supervisorPid\":{supervisor}}}\n"
            ),
        );
    }

    async fn findings(&mut self) -> Vec<Finding> {
        findings(self.home.path(), &mut self.host).await
    }
}

/// `~/.ferrosa/state/local-network/<label>.json`.
fn network_state(layout: &Layout, label: &str) -> PathBuf {
    layout
        .root
        .join("state")
        .join("local-network")
        .join(format!("{label}.json"))
}

fn write(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, body).expect("write");
}

fn check<'a>(findings: &'a [Finding], id: &str) -> &'a Finding {
    findings
        .iter()
        .find(|f| f.id == id)
        .unwrap_or_else(|| panic!("{id} is reported: {findings:#?}"))
}

#[tokio::test]
async fn a_healthy_mac_reports_every_host_check_ok() {
    let mut mac = Mac::healthy();

    let findings = mac.findings().await;

    assert_eq!(
        findings.iter().map(|f| f.id.as_str()).collect::<Vec<_>>(),
        IDS.to_vec(),
        "every check, in order"
    );
    for finding in &findings {
        assert_eq!(finding.verdict, Check::Ok, "{finding:#?}");
        assert_eq!(finding.link, crate::doctor::Link::Host);
    }
}

#[tokio::test]
async fn an_unloaded_stack_is_not_loaded_with_a_safe_install_agents_fix() {
    let mut mac = Mac::healthy();
    let layout = mac.layout();
    for label in ALWAYS_INSTALLED {
        std::fs::remove_file(layout.agent_plist(label)).expect("unload removes plists");
        mac.host.jobs.remove(label);
    }

    let findings = mac.findings().await;

    let agents = check(&findings, AGENTS);
    assert_eq!(agents.verdict, Check::Fail, "{agents:#?}");
    assert!(agents.detail.contains(MEMORY_LABEL), "{}", agents.detail);
    let fix = agents.fix.as_ref().expect("a fix");
    assert_eq!(fix.safety, Safety::Safe);
    assert_eq!(
        fix.command.as_deref(),
        // Quoted: "Application Support" has a space, and the command is printed
        // for a terminal user to paste.
        Some(format!("'{}' --install-agents", layout.payload_menubar().display()).as_str())
    );
}

#[tokio::test]
async fn a_present_plist_launchd_does_not_have_is_reloaded_by_bootstrap() {
    let mut mac = Mac::healthy();
    mac.host
        .jobs
        .insert("com.ferrosa.coordinator".to_owned(), Job::NotLoaded);

    let findings = mac.findings().await;

    let agents = check(&findings, AGENTS);
    assert_eq!(agents.verdict, Check::Fail);
    let command = agents
        .fix
        .as_ref()
        .and_then(|f| f.command.clone())
        .expect("command");
    assert!(
        command.starts_with("launchctl bootstrap gui/501 ")
            && command.ends_with("com.ferrosa.coordinator.plist"),
        "{command}"
    );
}

#[tokio::test]
async fn a_quit_menu_bar_is_relaunched_by_kickstart() {
    let mut mac = Mac::healthy();
    mac.host
        .jobs
        .insert(MENUBAR_LABEL.to_owned(), Job::Loaded { pid: None });

    let findings = mac.findings().await;

    let menubar = check(&findings, MENUBAR);
    assert_eq!(menubar.verdict, Check::Fail);
    let fix = menubar.fix.as_ref().expect("fix");
    assert_eq!(fix.safety, Safety::Safe);
    assert_eq!(
        fix.command.as_deref(),
        Some("launchctl kickstart gui/501/com.ferrosa.menubar")
    );
}

#[tokio::test]
async fn a_memory_server_that_does_not_answer_is_not_serving_and_kickstarted() {
    let mut mac = Mac::healthy();
    let url = mac.host.memory_url.clone().expect("url");
    mac.host.answers.remove(&url);

    let findings = mac.findings().await;

    let memory = check(&findings, MEMORY);
    assert_eq!(memory.verdict, Check::Fail);
    assert!(memory.detail.contains(&url), "{}", memory.detail);
    assert_eq!(
        memory.fix.as_ref().and_then(|f| f.command.as_deref()),
        Some("launchctl kickstart -k gui/501/com.ferrosa.memory")
    );
    assert_eq!(contract::overall(&findings), contract::Overall::Broken);
}

#[tokio::test]
async fn a_listener_job_with_no_process_is_not_running() {
    let mut mac = Mac::healthy();
    mac.host.jobs.insert(
        "ai.ferrosa.listener.dev".to_owned(),
        Job::Loaded { pid: None },
    );

    let findings = mac.findings().await;

    let listener = check(&findings, LISTENER_RUNNING);
    assert_eq!(listener.verdict, Check::Fail);
    assert_eq!(
        listener.fix.as_ref().and_then(|f| f.command.as_deref()),
        Some("launchctl kickstart gui/501/ai.ferrosa.listener.dev")
    );
}

#[tokio::test]
async fn a_listener_older_than_its_memory_sync_is_stale() {
    let mut mac = Mac::healthy();
    let started = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
    if let Some(running) = mac.host.processes.get_mut(&4242) {
        running.started = started;
    }

    let findings = mac.findings().await;

    let stale = check(&findings, LISTENER_STALE);
    assert_eq!(stale.verdict, Check::Fail, "{stale:#?}");
    assert!(stale.detail.contains("memory-sync"), "{}", stale.detail);
    assert!(stale.detail.contains("replaced"), "{}", stale.detail);
    assert_eq!(
        stale.fix.as_ref().and_then(|f| f.command.as_deref()),
        Some("launchctl kickstart -k gui/501/ai.ferrosa.listener.dev")
    );
}

#[tokio::test]
async fn a_denied_local_network_is_a_manual_system_settings_fix() {
    let mut mac = Mac::healthy();
    mac.report_network("ai.ferrosa.listener.dev", true);

    let findings = mac.findings().await;

    let network = check(&findings, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::Fail);
    let fix = network.fix.as_ref().expect("fix");
    assert_eq!(fix.safety, Safety::Manual);
    assert!(fix.command.is_none());
    assert!(fix.describe.contains("Local Network"), "{}", fix.describe);
    assert!(
        fix.describe.contains("FerrosaMenuBarLink"),
        "{}",
        fix.describe
    );
    assert!(
        network.detail.contains("7 refused"),
        "the outage's size is reported: {}",
        network.detail
    );
}

#[tokio::test]
async fn no_local_network_report_is_cannot_tell_never_ok() {
    let mut mac = Mac::healthy();
    let state = network_state(&mac.layout(), "ai.ferrosa.listener.dev");
    std::fs::remove_file(&state).expect("remove the report");

    let findings = mac.findings().await;

    let network = check(&findings, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::CannotTell, "{network:#?}");
    assert!(
        network.detail.contains(&state.display().to_string()),
        "names the file it looked for: {}",
        network.detail
    );
}

#[tokio::test]
async fn a_supervisor_that_predates_network_reporting_is_cannot_tell_and_says_so() {
    let mut mac = Mac::healthy();
    let layout = mac.layout();
    let label = "ai.ferrosa.listener.dev";
    std::fs::remove_file(network_state(&layout, label)).expect("remove the report");
    write(
        &layout.agent_plist(label),
        &format!(
            "<plist><key>ProgramArguments</key>\
             <array><string>/x/ferrosa-menubar</string><string>--run-service</string>\
             <string>--</string><string>{}</string></array></plist>",
            layout.root.join("bin/memory-sync").display()
        ),
    );

    let findings = mac.findings().await;

    let network = check(&findings, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::CannotTell, "{network:#?}");
    assert!(
        network.detail.contains("--network-state"),
        "says the installed supervisor does not report it: {}",
        network.detail
    );
}

#[tokio::test]
async fn a_state_file_a_dead_supervisor_left_is_stale_not_evidence() {
    let mut mac = Mac::healthy();
    // A SIGKILLed supervisor leaves its last word behind, even a refusal.
    mac.write_network("ai.ferrosa.listener.dev", true, 9999);

    let findings = mac.findings().await;

    let network = check(&findings, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::CannotTell, "{network:#?}");
    assert!(network.detail.contains("9999"), "{}", network.detail);
    assert!(network.detail.contains("stale"), "{}", network.detail);
}

#[tokio::test]
async fn a_state_file_of_another_schema_or_no_json_is_cannot_tell() {
    let mut mac = Mac::healthy();
    let state = network_state(&mac.layout(), "ai.ferrosa.listener.dev");
    write(
        &state,
        r#"{"schema":2,"denied":false,"supervisorPid":4242}"#,
    );
    let other = mac.findings().await;
    let network = check(&other, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::CannotTell, "{network:#?}");
    assert!(network.detail.contains("schema 2"), "{}", network.detail);

    write(&state, "{\"schema\":1,\"denied\":");
    let torn = mac.findings().await;
    let network = check(&torn, LISTENER_NETWORK);
    assert_eq!(network.verdict, Check::CannotTell, "{network:#?}");
    assert!(network.detail.contains("not JSON"), "{}", network.detail);
}

#[tokio::test]
async fn the_retired_err_log_report_is_not_read() {
    let mut mac = Mac::healthy();
    // ferrosa-installer 57e67b3 no longer writes this file; one left from an
    // older build must not override the live state.
    write(
        &mac.layout()
            .root
            .join("logs/ai.ferrosa.listener.dev.err.log.local-network.json"),
        r#"{"denied":true,"since":1762300800}"#,
    );

    let findings = mac.findings().await;

    assert_eq!(check(&findings, LISTENER_NETWORK).verdict, Check::Ok);
}

#[tokio::test]
async fn a_mac_with_no_enrollment_is_unregistered_with_the_sign_in_instruction() {
    let mut mac = Mac::healthy();
    std::fs::remove_file(mac.record()).expect("remove the record");

    let findings = mac.findings().await;

    let unregistered = check(&findings, UNREGISTERED);
    assert_eq!(unregistered.verdict, Check::Fail);
    let fix = unregistered.fix.as_ref().expect("fix");
    assert_eq!(fix.safety, Safety::Manual);
    assert_eq!(fix.describe, "Sign in from the Ferrosa AI app");
    // An enrolled listener with no enrollment is still a listener problem the
    // menu bar retires; the revoked check has nothing to clear.
    assert_eq!(check(&findings, REVOKED).verdict, Check::Ok);
}

#[tokio::test]
async fn a_device_the_gateway_revoked_is_a_consent_fix_that_clears_record_and_key() {
    let mut mac = Mac::healthy();
    mac.host.standings.insert(
        DEVICE.to_owned(),
        DeviceStanding::Revoked("revoked at 2026-11-02".to_owned()),
    );

    let findings = mac.findings().await;

    let revoked = check(&findings, REVOKED);
    assert_eq!(revoked.verdict, Check::Fail);
    let fix = revoked.fix.as_ref().expect("fix");
    assert_eq!(fix.safety, Safety::Consent);
    let command = fix.command.clone().expect("command");
    assert!(
        command.contains(&mac.record().display().to_string()),
        "{command}"
    );
    assert!(
        command.contains(&mac.key().display().to_string()),
        "{command}"
    );
}

#[tokio::test]
async fn fix_all_clears_a_revoked_identity_and_fix_safe_does_not() {
    let mut mac = Mac::healthy();
    mac.host.standings.insert(
        DEVICE.to_owned(),
        DeviceStanding::Revoked("revoked".to_owned()),
    );
    let home = mac.home.path().to_path_buf();

    let safe = examine_and_fix(&home, &[], Some(FixMode::Safe), &mut mac.host).await;
    assert!(mac.record().is_file(), "consent waits for --fix all");
    assert!(check(&safe.findings, REVOKED).applied.is_none());

    let all = examine_and_fix(&home, &[], Some(FixMode::All), &mut mac.host).await;

    assert!(!mac.record().exists(), "the revoked record is gone");
    assert!(!mac.key().exists(), "the revoked key is gone");
    let revoked = check(&all.findings, REVOKED);
    assert_eq!(revoked.verdict, Check::Ok, "{revoked:#?}");
    assert!(
        revoked.applied.as_ref().is_some_and(|a| a.ok),
        "{revoked:#?}"
    );
    // Now honestly unregistered: the next step is signing in again.
    assert_eq!(check(&all.findings, UNREGISTERED).verdict, Check::Fail);
}

#[tokio::test]
async fn an_unreachable_gateway_is_cannot_tell() {
    let mut mac = Mac::healthy();
    mac.host.standings.insert(
        DEVICE.to_owned(),
        DeviceStanding::Unknown("GET https://api.dev.fmem.ai/v1/devices: timed out".to_owned()),
    );

    let findings = mac.findings().await;

    assert_eq!(check(&findings, REVOKED).verdict, Check::CannotTell);
}

#[tokio::test]
async fn screen_recording_denied_warns_with_no_fix_and_absent_is_not_ok() {
    let mut mac = Mac::healthy();
    let status = mac.layout().root.join("state").join("screen-capture.json");
    write(&status, r#"{"screen_recording_access":"denied"}"#);
    let denied = mac.findings().await;
    let screen = check(&denied, SCREEN);
    assert_eq!(screen.verdict, Check::Warn);
    assert!(
        screen.fix.is_none(),
        "the contract gives screen recording no fix"
    );
    assert_eq!(contract::exit_code(&denied), 0, "a warning alone is exit 0");

    write(&status, r#"{"screen_recording_access":"not_requested"}"#);
    let not_requested = mac.findings().await;
    let screen = check(&not_requested, SCREEN);
    assert_eq!(screen.verdict, Check::Ok);
    assert!(screen.detail.contains("not_requested"), "{}", screen.detail);

    write(&status, r#"{"screen_recording":"granted"}"#);
    let older = mac.findings().await;
    assert_eq!(
        check(&older, SCREEN).verdict,
        Check::CannotTell,
        "an absent field is not reported, never ok"
    );
}

#[tokio::test]
async fn fix_safe_brings_a_stopped_mac_back_and_is_a_no_op_the_second_time() {
    let mut mac = Mac::healthy();
    let url = mac.host.memory_url.clone().expect("url");
    mac.host.answers.remove(&url);
    mac.host
        .jobs
        .insert(MEMORY_LABEL.to_owned(), Job::Loaded { pid: None });
    mac.host
        .jobs
        .insert(MENUBAR_LABEL.to_owned(), Job::NotLoaded);
    let home = mac.home.path().to_path_buf();

    let first = examine_and_fix(&home, &[], Some(FixMode::Safe), &mut mac.host).await;

    for id in [MEMORY, MENUBAR] {
        let finding = check(&first.findings, id);
        assert_eq!(finding.verdict, Check::Ok, "{finding:#?}");
        assert!(
            finding.applied.as_ref().is_some_and(|a| a.ok),
            "{finding:#?}"
        );
    }
    let ran = mac.host.applied.len();

    let second = examine_and_fix(&home, &[], Some(FixMode::Safe), &mut mac.host).await;

    assert_eq!(
        mac.host.applied.len(),
        ran,
        "nothing ran again: {:?}",
        mac.host.applied
    );
    assert!(second.findings.iter().all(|f| f.applied.is_none()));
}

/// The menu bar stops `--fix` at 115 s and then reports no findings at all, so
/// a fix whose service never comes back must stop re-probing in time to
/// report that it did not work.
#[tokio::test]
async fn fix_stops_re_probing_inside_the_transport_deadline_and_says_it_did_not_work() {
    let mut mac = Mac::healthy();
    let url = mac.host.memory_url.take().expect("url");
    mac.host.answers.remove(&url);
    mac.host
        .jobs
        .insert(MEMORY_LABEL.to_owned(), Job::Loaded { pid: None });
    // Every probe of the hung server costs a full timeout.
    mac.host.reach_cost = Duration::from_secs(20);
    let home = mac.home.path().to_path_buf();

    let outcome = examine_and_fix(&home, &[], Some(FixMode::Safe), &mut mac.host).await;

    assert!(
        mac.host.clock <= Duration::from_secs(100),
        "the run took {:?} of the menu bar's 115 s",
        mac.host.clock
    );
    let memory = check(&outcome.findings, MEMORY);
    assert_eq!(memory.verdict, Check::Fail, "{memory:#?}");
    let applied = memory.applied.as_ref().expect("the attempt is reported");
    assert!(!applied.ok, "{applied:?}");
}

/// The lifecycle socket's frame holds 61,440 bytes of report; past that the
/// menu bar answers doctor_failed ("report is N bytes") and the user sees no
/// findings at all. A regression guard, not a red: on 2026-11-05 this fixture
/// measured 40,600 bytes probing and 43,602 after `--fix all` (121 findings),
/// about 2.5 KiB per harness, half of it the legacy `harnesses` array. Worst case: every host check failing, more harnesses than the
/// coordinator knows, every harness link failing on a long path, and a
/// `--fix all` run that attaches `applied` to everything it touched.
#[tokio::test]
async fn the_worst_case_report_fits_the_menu_bars_frame() {
    const FRAME: usize = 61_440;
    let mut mac = Mac::healthy();
    let layout = mac.layout();
    // Every host check failing or unknown.
    mac.host.memory_url = None;
    let url = crate::mcp::resolve_endpoint(None, None, PORT);
    mac.host.answers.remove(&url);
    mac.host
        .jobs
        .insert(MENUBAR_LABEL.to_owned(), Job::NotLoaded);
    for label in ALWAYS_INSTALLED {
        mac.host.jobs.insert(label.to_owned(), Job::NotLoaded);
    }
    mac.report_network("ai.ferrosa.listener.dev", true);
    write(
        &layout.root.join("state").join("screen-capture.json"),
        r#"{"screen_recording_access":"denied"}"#,
    );
    // Sixteen harnesses whose files sit on long paths that do not exist.
    let deep = mac
        .home
        .path()
        .join("a-very-long-directory-name-that-a-real-user-might-have-".repeat(4));
    let service = |file: &str, current: &str| crate::doctor::Service {
        current: current.to_owned(),
        path: Some(deep.join(file).display().to_string()),
    };
    let agents = (0..16)
        .map(|n| {
            let mut services = std::collections::BTreeMap::new();
            services.insert(
                crate::doctor::MEMORY_SERVICE.to_owned(),
                service(&format!("harness-{n}.json"), "off"),
            );
            services.insert(
                crate::doctor::HOOKS_SERVICE.to_owned(),
                service(&format!("harness-{n}-settings.json"), "off"),
            );
            services.insert(
                crate::doctor::SKILLS_SERVICE.to_owned(),
                service(&format!("harness-{n}-skills"), "off"),
            );
            crate::doctor::Agent {
                id: format!("harness-number-{n}"),
                display_name: format!("Harness Number {n}"),
                services,
            }
        })
        .collect();
    mac.host.plan = Ok(crate::doctor::Plan { agents });
    let home = mac.home.path().to_path_buf();

    let probe = examine_and_fix(&home, &[], None, &mut mac.host).await;
    let fixed = examine_and_fix(&home, &[], Some(FixMode::All), &mut mac.host).await;

    assert!(
        probe.findings.iter().any(|f| f.verdict == Check::Fail),
        "the fixture is broken"
    );
    assert!(
        fixed.findings.iter().any(|f| f.applied.is_some()),
        "the fix run attached results"
    );
    for (what, outcome) in [("probe", &probe), ("--fix all", &fixed)] {
        let size = outcome.body().to_string().len();
        assert!(
            size < FRAME,
            "the {what} report is {size} bytes; the menu bar's frame holds {FRAME}"
        );
    }
}

#[tokio::test]
async fn a_mac_without_the_services_package_is_cannot_tell_everywhere() {
    let mut mac = Mac::healthy();
    std::fs::remove_file(mac.layout().payload_menubar()).expect("remove");

    let findings = mac.findings().await;

    assert!(
        findings.iter().all(|f| f.verdict == Check::CannotTell),
        "{findings:#?}"
    );
    assert!(check(&findings, AGENTS).detail.contains("not installed"));
}

#[test]
fn the_supervised_program_is_the_one_after_the_double_dash() {
    let xml = "<key>ProgramArguments</key><array><string>/a/ferrosa-menubar</string>\
               <string>--run-service</string><string>--</string>\
               <string>/b/memory-sync</string><string>control-listen</string></array>";
    assert_eq!(
        supervised_program(xml),
        Some(PathBuf::from("/b/memory-sync"))
    );
    let bare = "<key>ProgramArguments</key><array><string>/b/memory-sync</string></array>";
    assert_eq!(
        supervised_program(bare),
        Some(PathBuf::from("/b/memory-sync"))
    );
}

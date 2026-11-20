//! `fmem login` against more than one console, and where the gateway URL comes from.
//!
//! What these pin:
//!
//! - A second `fmem login --console <other>` for the same memory system ADDS an
//!   enrollment. The first one stays, in the file external readers (the
//!   coordinator, the installer) already read, and the device key is reused.
//! - Logging in again to a console the system is already enrolled with is
//!   reported, not redone: a second device row for one system is the failure.
//! - The gateway URL is what the CONSOLE reports, recorded on the enrollment.
//!   `--console` is never used as the gateway, and when the console reports
//!   none the CLI says so loudly and invents nothing.
//!
//! Correctness: Correct when every enrollment a system has is kept, each one
//! carries the gateway its console named (or visibly none), and no command
//! reaches a gateway nobody configured.
//! Last revised: 2026-10-15
//! Last changed: Created (t_982b7c43).

mod support;

use support::{
    configure_system, devices_dir, fake_console, fake_console_with_config, fmem, host_of, make_key,
    ok, read_json, refused, stderr, stub, v1_record, write_record,
};
use tempfile::TempDir;

const PORT: u16 = 43971;

fn login(home: &TempDir, console: &str, extra: &[&str]) -> std::process::Output {
    let mut args = vec!["--console", console, "login", "--controller-events"];
    args.extend_from_slice(extra);
    fmem(home, &args)
}

/// Requirement 1: the second console is added; the first is kept.
#[test]
fn a_second_console_login_adds_an_enrollment_and_keeps_the_first() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let key_before = std::fs::read(devices_dir(&home).join(format!("{PORT}.json"))).expect("key");

    // Stub gateways, because `fmem list` asks the default enrollment's gateway
    // for the account catalog.
    let (gateway_a, _) = stub(|_, _| (200, "[]".to_string()));
    let (gateway_b, _) = stub(|_, _| (200, "[]".to_string()));
    let (console_a, seen_a) = fake_console(&fingerprint, Some(&gateway_a));
    let (console_b, seen_b) = fake_console(&fingerprint, Some(&gateway_b));

    ok(&login(&home, &console_a, &[]));
    let second = ok(&login(&home, &console_b, &[]));
    assert!(
        !second.contains("Already enrolled"),
        "a different console is not 'already enrolled':\n{second}"
    );
    assert!(
        second.contains("enrolled with 2 consoles"),
        "the login must say the system now has two enrollments:\n{second}"
    );
    assert_eq!(seen_b.count("POST /v1/device-auth/start"), 1);

    // The first enrollment is still the primary record, unchanged in place.
    let primary = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert_eq!(primary["console_url"], console_a.as_str());
    assert_eq!(primary["contract"], "ferrosa-memory.enrollment.v1");

    // The second lives beside it, where a reader of `*.enrollment.json` in the
    // devices directory does not count it as a second host enrollment.
    let additional = devices_dir(&home)
        .join(format!("{PORT}.enrollments"))
        .join(format!(
            "{}.enrollment.json",
            host_of(&console_b).replace(':', "_")
        ));
    let additional = read_json(&additional);
    assert_eq!(additional["console_url"], console_b.as_str());
    assert_eq!(additional["fingerprint"], fingerprint.as_str());

    // The same key enrolled with both.
    let key_after = std::fs::read(devices_dir(&home).join(format!("{PORT}.json"))).expect("key");
    assert_eq!(
        key_before, key_after,
        "the device key must be reused, never regenerated"
    );

    // Logging in to A again is reported, and A is not asked for a second grant.
    let again = ok(&login(&home, &console_a, &[]));
    assert!(again.contains("Already enrolled"), "{again}");
    assert_eq!(seen_a.count("POST /v1/device-auth/start"), 1);

    // Both appear in list and status.
    let listing = ok(&fmem(&home, &["list"]));
    for console in [&console_a, &console_b] {
        let id = format!("{}@{PORT}", host_of(console));
        assert!(listing.contains(&id), "list is missing {id}:\n{listing}");
    }
    let status = ok(&fmem(&home, &["status"]));
    assert!(
        status.contains(&console_a) && status.contains(&console_b),
        "status must show every enrollment:\n{status}"
    );
}

/// The first login with no default set makes that enrollment the default, and says so.
#[test]
fn the_first_enrollment_becomes_the_default_when_none_is_set() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (console, _) = fake_console(&fingerprint, Some("http://gateway.invalid"));

    let out = ok(&login(&home, &console, &[]));
    let id = format!("{}@{PORT}", host_of(&console));
    assert!(out.contains("default"), "{out}");
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(got.contains(&id), "{got}");
}

/// Requirement 4: the gateway is the one the console names, recorded on the
/// enrollment, and `fmem devices` talks to it rather than to the console.
#[test]
fn the_gateway_url_is_taken_from_the_console_and_recorded() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, gateway_seen) = stub(|_, _| (200, "[]".to_string()));
    let (console, console_seen) = fake_console(&fingerprint, Some(&gateway));

    let out = ok(&login(&home, &console, &[]));
    assert!(
        out.contains(&gateway),
        "the login must show the gateway it recorded:\n{out}"
    );

    let record = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert_eq!(record["gateway_url"], gateway.as_str());
    assert_eq!(record["gateway_source"], "console");

    let devices = ok(&fmem(&home, &["devices"]));
    assert!(devices.contains("No devices"), "{devices}");
    assert_eq!(gateway_seen.count("GET /v1/devices"), 1);
    assert_eq!(
        console_seen.count("GET /v1/devices"),
        0,
        "the console origin must never be used as the gateway"
    );
}

/// A console that names no gateway: the login still records the enrollment
/// (the device IS enrolled server-side), says loudly that there is no gateway,
/// and nothing later falls back to a built-in host.
#[test]
fn a_console_that_returns_no_gateway_is_reported_loudly_and_nothing_is_invented() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (console, console_seen) = fake_console(&fingerprint, None);

    let out = login(&home, &console, &[]);
    let printed = ok(&out) + &stderr(&out);
    assert!(
        printed.contains("WARNING") && printed.contains("did not report a memory gateway"),
        "a missing gateway must be said loudly:\n{printed}"
    );

    let record = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert!(
        record
            .get("gateway_url")
            .is_none_or(serde_json::Value::is_null),
        "{record}"
    );

    let refusal = refused(&fmem(&home, &["devices"]));
    assert!(
        refusal.contains("fmem set gateway"),
        "the fix must be named:\n{refusal}"
    );
    assert!(
        !refusal.contains("fly.dev"),
        "no built-in gateway may appear:\n{refusal}"
    );
    assert_eq!(console_seen.count("GET /v1/devices"), 0);
}

/// `--gateway` is the explicit fallback when the console names none, and the
/// record says where the value came from.
#[test]
fn an_explicit_gateway_flag_is_recorded_when_the_console_gives_none() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (console, _) = fake_console(&fingerprint, None);

    let out = ok(&login(
        &home,
        &console,
        &["--gateway", "http://gw.example.invalid/"],
    ));
    assert!(
        out.contains("--gateway"),
        "the source must be shown:\n{out}"
    );
    let record = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert_eq!(record["gateway_url"], "http://gw.example.invalid");
    assert_eq!(record["gateway_source"], "flag");
}

/// The console's answer wins over the flag, and the disagreement is printed.
#[test]
fn the_console_gateway_wins_over_a_disagreeing_flag_and_says_so() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (console, _) = fake_console(&fingerprint, Some("http://console-says.invalid"));

    let out = login(&home, &console, &["--gateway", "http://flag-says.invalid"]);
    let printed = ok(&out) + &stderr(&out);
    assert!(printed.contains("WARNING"), "{printed}");
    let record = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert_eq!(record["gateway_url"], "http://console-says.invalid");
    assert_eq!(record["gateway_source"], "console");
}

/// An enrollment with no gateway (every pre-existing one) is repaired with
/// `fmem set gateway`, and the record says an operator set it.
#[test]
fn set_gateway_records_an_operator_supplied_gateway() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let path = write_record(
        &home,
        &format!("{PORT}.enrollment.json"),
        &v1_record(
            "ferrosa-memory.enrollment.v1",
            PORT,
            &fingerprint,
            "https://console.fmem.ai",
        ),
    );

    let id = format!("console.fmem.ai@{PORT}");
    ok(&fmem(
        &home,
        &["set", "gateway", &id, "https://gateway.example.invalid"],
    ));
    let record = read_json(&path);
    assert_eq!(record["gateway_url"], "https://gateway.example.invalid");
    assert_eq!(record["gateway_source"], "operator");
    // Everything else in the record is preserved.
    assert_eq!(record["console_url"], "https://console.fmem.ai");
    assert_eq!(record["contract"], "ferrosa-memory.enrollment.v1");
}

/// Logout with several enrollments refuses to guess; with `--console` it
/// removes that one, and a remaining enrollment is promoted into the primary
/// file so readers of `<port>.enrollment.json` still find the host enrolled.
#[test]
fn logout_needs_a_console_when_there_are_several_and_promotes_the_survivor() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, _) = stub(|_, _| (200, "[]".to_string()));
    let (console_a, _) = fake_console(&fingerprint, Some(&gateway));
    let (console_b, _) = fake_console(&fingerprint, Some(&gateway));
    ok(&login(&home, &console_a, &[]));
    ok(&login(&home, &console_b, &[]));

    let refusal = refused(&fmem(&home, &["logout"]));
    assert!(refusal.contains("--console"), "{refusal}");

    let out = ok(&fmem(&home, &["--console", &console_a, "logout"]));
    assert!(out.contains("STILL enrolled"), "{out}");
    let primary = read_json(&devices_dir(&home).join(format!("{PORT}.enrollment.json")));
    assert_eq!(
        primary["console_url"],
        console_b.as_str(),
        "the survivor is promoted"
    );
    let listing = ok(&fmem(&home, &["list"]));
    assert!(
        !listing.contains(&format!("{}@{PORT}", host_of(&console_a))),
        "{listing}"
    );
    assert!(
        listing.contains(&format!("{}@{PORT}", host_of(&console_b))),
        "{listing}"
    );
}

/// A pre-existing enrollment record (no gateway) pointed at `console`.
fn legacy_enrollment(home: &TempDir, console: &str) -> std::path::PathBuf {
    configure_system(home, PORT);
    let fingerprint = make_key(home, PORT);
    write_record(
        home,
        &format!("{PORT}.enrollment.json"),
        &v1_record("ferrosa-memory.enrollment.v1", PORT, &fingerprint, console),
    )
}

/// Existing enrollments keep `fmem devices`: the missing gateway is asked of
/// the record's own console, recorded as console-reported, said in one line,
/// and not asked again.
#[test]
fn a_missing_gateway_is_backfilled_from_the_console_and_recorded() {
    let home = TempDir::new().expect("home");
    let (gateway, gateway_seen) = stub(|_, _| (200, "[]".to_string()));
    let (console, console_seen) = fake_console_with_config("unused", None, Some(&gateway));
    let path = legacy_enrollment(&home, &console);

    let out = fmem(&home, &["devices"]);
    ok(&out);
    let err = stderr(&out);
    assert!(
        err.contains("recorded memory gateway") && err.contains(&gateway),
        "the backfill must say what it did:\n{err}"
    );
    assert_eq!(err.matches("recorded memory gateway").count(), 1, "{err}");
    assert_eq!(gateway_seen.count("GET /v1/devices"), 1);

    let record = read_json(&path);
    assert_eq!(record["gateway_url"], gateway.as_str());
    assert_eq!(record["gateway_source"], "console");
    // Nothing else in the record changed.
    assert_eq!(record["console_url"], console.as_str());
    assert_eq!(record["contract"], "ferrosa-memory.enrollment.v1");

    ok(&fmem(&home, &["devices"]));
    assert_eq!(
        console_seen.count("GET /v1/device-auth/config"),
        1,
        "a recorded gateway is not asked for again"
    );
    assert_eq!(gateway_seen.count("GET /v1/devices"), 2);
}

/// An older console (no /v1/device-auth/config): today's refusal, with the
/// fix, and the record is left exactly as it was.
#[test]
fn an_older_console_without_config_keeps_the_refusal_and_the_record() {
    let home = TempDir::new().expect("home");
    let (console, console_seen) = fake_console("unused", None);
    let path = legacy_enrollment(&home, &console);
    let before = std::fs::read(&path).expect("record");

    let refusal = refused(&fmem(&home, &["devices"]));
    assert!(refusal.contains("fmem set gateway"), "{refusal}");
    assert!(!refusal.contains("fly.dev"), "{refusal}");
    assert_eq!(console_seen.count("GET /v1/device-auth/config"), 1);
    assert_eq!(std::fs::read(&path).expect("record"), before);
}

/// `fmem login --console <same>` on an enrolled system refreshes a missing
/// gateway instead of only printing "Already enrolled" — and starts no grant.
#[test]
fn logging_in_again_to_the_same_console_refreshes_a_missing_gateway() {
    let home = TempDir::new().expect("home");
    let (console, console_seen) =
        fake_console_with_config("unused", None, Some("http://refreshed.invalid"));
    let path = legacy_enrollment(&home, &console);

    let out = login(&home, &console, &[]);
    let printed = ok(&out);
    assert!(printed.contains("Already enrolled"), "{printed}");
    assert!(printed.contains("http://refreshed.invalid"), "{printed}");
    assert!(
        stderr(&out).contains("recorded memory gateway"),
        "{}",
        stderr(&out)
    );
    assert_eq!(console_seen.count("POST /v1/device-auth/start"), 0);

    let record = read_json(&path);
    assert_eq!(record["gateway_url"], "http://refreshed.invalid");
    assert_eq!(record["gateway_source"], "console");
}

/// The same, against an older console: still "Already enrolled", a loud
/// warning with the fix, success, and the record unchanged.
#[test]
fn logging_in_again_to_an_older_console_warns_and_changes_nothing() {
    let home = TempDir::new().expect("home");
    let (console, _) = fake_console("unused", None);
    let path = legacy_enrollment(&home, &console);
    let before = std::fs::read(&path).expect("record");

    let out = login(&home, &console, &[]);
    assert!(ok(&out).contains("Already enrolled"));
    let err = stderr(&out);
    assert!(
        err.contains("WARNING") && err.contains("fmem set gateway"),
        "{err}"
    );
    assert_eq!(std::fs::read(&path).expect("record"), before);
}

/// `fmem login list`: every console the system is logged in with, its gateway
/// and where that came from (or clearly none), account, short device id,
/// label, and which one is the default. Bare `fmem login` still logs in.
#[test]
fn login_list_shows_every_console_with_its_gateway_and_the_default() {
    let home = TempDir::new().expect("home");
    configure_system(&home, PORT);
    let fingerprint = make_key(&home, PORT);
    let (gateway, _) = stub(|_, _| (200, "[]".to_string()));
    let (console_a, _) = fake_console(&fingerprint, Some(&gateway));
    let (console_b, _) = fake_console(&fingerprint, None);
    ok(&login(&home, &console_a, &[]));
    ok(&login(&home, &console_b, &[]));

    let listing = ok(&fmem(&home, &["login", "list"]));
    let id_a = format!("{}@{PORT}", host_of(&console_a));
    let id_b = format!("{}@{PORT}", host_of(&console_b));
    let line_a = listing
        .lines()
        .find(|l| l.contains(&id_a) && !l.contains("Default"))
        .expect("A listed");
    assert!(
        line_a.starts_with('*') && line_a.contains("[default]"),
        "the first login became the default and is marked:\n{listing}"
    );
    let line_b = listing
        .lines()
        .find(|l| l.contains(&id_b))
        .expect("B listed");
    assert!(!line_b.contains("[default]"), "{listing}");

    for expected in [
        console_a.as_str(),
        console_b.as_str(),
        gateway.as_str(),
        "reported by the console",
        "NO GATEWAY YET",
        "ben@example.test",
        // The default label is `<hostname>:<port>`.
        &format!(":{PORT}"),
        "label",
        "device",
    ] {
        assert!(
            listing.contains(expected),
            "missing {expected:?}:\n{listing}"
        );
    }
    // B's section, and only B's, says it has no gateway.
    let b_section = listing.split(&id_b).nth(1).expect("B section");
    assert!(b_section.contains("NO GATEWAY YET"), "{listing}");
    let a_section = listing
        .split(&id_a)
        .last()
        .expect("A section")
        .split(&id_b)
        .next()
        .expect("A only");
    assert!(!a_section.contains("NO GATEWAY YET"), "{listing}");

    // --system narrows it; an unknown port says it is not logged in.
    let other = ok(&fmem(&home, &["--system", "40000", "login", "list"]));
    assert!(other.contains("not logged in"), "{other}");
    assert!(!other.contains("MCP port 43971"), "{other}");
}

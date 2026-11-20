//! The one set of memory servers `fmem` knows, its default, and its names.
//!
//! Local systems (by MCP port), console enrollments and HTTP remotes are listed
//! together, logged in or not, with the default first. Any of them can be the
//! default, and any of them can carry a human-readable name that selects it.
//!
//! The migration test here is the one the on-disk rule demands: a host laid out
//! the way fmem 0.30 left it (single-console enrollment records, one of them
//! under the pre-rename spelling, and a `remotes.toml` with a default) must come
//! through with nothing dropped.
//!
//! Correctness: Correct when every server on disk is listed, selection by id or
//! name is exact or refused, and migration preserves every byte it replaces.
//! Last revised: 2026-10-20
//! Last changed: Isolated registry tests from production console discovery.

mod support;

use support::{
    configure_system, devices_dir, fmem, make_key, ok, refused, stderr, v1_record, write_record,
};
use tempfile::TempDir;

/// The server lines of `fmem list`: every line that names a server id.
fn server_lines(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter(|l| {
            let t = l.trim_start_matches(['*', ' ']);
            t.starts_with("local:") || t.starts_with("remote:") || t.contains('@')
        })
        .map(str::to_string)
        .collect()
}

const LEGACY_REMOTES: &str = "default = \"gpu\"\n\n[[servers]]\nname = \"gpu\"\nurl = \"http://gpu-memory.local:8080/\"\n\n[[servers]]\nname = \"mac-memory.example\"\nurl = \"https://mac-memory.example/\"\n";

/// THE migration test. The user's real layout: two systems enrolled against two
/// consoles (one under the legacy spelling), plus HTTP remotes with a default.
#[test]
fn migrating_a_legacy_host_keeps_every_enrollment_remote_and_the_default() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    configure_system(&home, 43972);
    let fp1 = make_key(&home, 43971);
    let fp2 = make_key(&home, 43972);
    let prod = write_record(
        &home,
        "43971.enrollment.json",
        &v1_record(
            "ferrosa-memory.enrollment.v1",
            43971,
            &fp1,
            "https://console.fmem.ai",
        ),
    );
    let dev = write_record(
        &home,
        "43972.enrolment.json",
        &v1_record(
            "ferrosa-memory.enrolment.v1",
            43972,
            &fp2,
            "https://console.dev.fmem.ai",
        ),
    );
    let prod_bytes = std::fs::read(&prod).expect("prod");
    let dev_bytes = std::fs::read(&dev).expect("dev");
    let remotes = home.path().join("config").join("remotes.toml");
    std::fs::write(&remotes, LEGACY_REMOTES).expect("remotes");

    let out = fmem(&home, &["list"]);
    let listing = ok(&out);
    assert!(
        stderr(&out).contains("migrated"),
        "the migration must announce itself"
    );

    for id in [
        "local:43971",
        "local:43972",
        "console.fmem.ai@43971",
        "console.dev.fmem.ai@43972",
        "remote:gpu-memory.local:8080",
        "remote:mac-memory.example",
    ] {
        assert!(listing.contains(id), "migration lost {id}:\n{listing}");
    }
    // The default survives, and is listed first, with its old alias as its name.
    let lines = server_lines(&listing);
    assert!(
        lines
            .first()
            .is_some_and(|l| l.contains("remote:gpu-memory.local:8080") && l.contains("gpu")),
        "the default must be the first server listed:\n{listing}"
    );

    // The registry is versioned, and carries the default and the alias.
    let registry: toml::Value = toml::from_str(
        &std::fs::read_to_string(home.path().join("config/servers.toml")).expect("servers.toml"),
    )
    .expect("parse servers.toml");
    assert_eq!(registry["schema_version"].as_integer(), Some(2));
    assert_eq!(
        registry["default"]["server"].as_str(),
        Some("remote:gpu-memory.local:8080")
    );
    assert!(
        registry["default"].get("tenant").is_none(),
        "no tenant was chosen"
    );
    assert_eq!(
        registry["names"]["remote:gpu-memory.local:8080"].as_str(),
        Some("gpu")
    );

    // The replaced file is kept byte for byte, not deleted.
    assert!(
        !remotes.exists(),
        "remotes.toml must no longer be read as live config"
    );
    let kept = std::fs::read_to_string(home.path().join("config/remotes.toml.v1-migrated"))
        .expect("the legacy registry is preserved");
    assert_eq!(kept, LEGACY_REMOTES);

    // Enrollment records are not rewritten: other tools read them as-is.
    assert_eq!(std::fs::read(&prod).expect("prod"), prod_bytes);
    assert_eq!(std::fs::read(&dev).expect("dev"), dev_bytes);

    // Idempotent: a second run migrates nothing.
    let again = fmem(&home, &["list"]);
    ok(&again);
    assert!(!stderr(&again).contains("migrated"), "{}", stderr(&again));

    // And a migrated enrollment can now be the default.
    ok(&fmem(
        &home,
        &["set", "default", "console.dev.fmem.ai@43972"],
    ));
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(got.contains("console.dev.fmem.ai@43972"), "{got}");
}

/// A host with only enrollment records and no remotes.toml also comes through.
#[test]
fn a_host_with_no_remote_registry_lists_its_enrollments() {
    // Registry listing tests use a local console with no discovery route.
    // A real console may start advertising a live gateway at any time.
    let (console, _) = support::stub(|_, _| (404, String::new()));
    let console_id = fmem_cli::enrollment::server_id(&console, 43971);
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    let fp = make_key(&home, 43971);
    write_record(
        &home,
        "43971.enrollment.json",
        &v1_record("ferrosa-memory.enrollment.v1", 43971, &fp, &console),
    );
    let listing = ok(&fmem(&home, &["list"]));
    assert!(listing.contains(&console_id), "{listing}");
    assert!(listing.contains("logged in"), "{listing}");
}

/// Requirement 2 and the naming requirement: default by id or by name, for a
/// console enrollment, a local system, or a remote.
#[test]
fn set_default_and_name_accept_an_id_or_a_name_for_every_kind() {
    // Registry listing tests use a local console with no discovery route.
    // A real console may start advertising a live gateway at any time.
    let (console, _) = support::stub(|_, _| (404, String::new()));
    let console_id = fmem_cli::enrollment::server_id(&console, 43971);
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    let fp = make_key(&home, 43971);
    write_record(
        &home,
        "43971.enrollment.json",
        &v1_record("ferrosa-memory.enrollment.v1", 43971, &fp, &console),
    );
    ok(&fmem(
        &home,
        &["remote", "add", "http://gpu-memory.local:8080"],
    ));

    ok(&fmem(&home, &["set", "name", &console_id, "Studio prod"]));
    ok(&fmem(&home, &["set", "default", "Studio prod"]));
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(
        got.contains(&console_id) && got.contains("Studio prod"),
        "{got}"
    );

    let listing = ok(&fmem(&home, &["list"]));
    let lines = server_lines(&listing);
    assert!(
        lines
            .first()
            .is_some_and(|l| l.contains(&console_id) && l.contains("Studio prod")),
        "the default is listed first, with its name:\n{listing}"
    );

    // A local system, by id.
    ok(&fmem(&home, &["set", "default", "local:43971"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains("local:43971"));

    // A remote, named and then selected by that name.
    ok(&fmem(
        &home,
        &["set", "name", "remote:gpu-memory.local:8080", "GPU box"],
    ));
    ok(&fmem(&home, &["set", "default", "gpu box"]));
    assert!(
        ok(&fmem(&home, &["config", "get", "default"])).contains("remote:gpu-memory.local:8080")
    );

    // The old spelling still works and lands on the same model.
    ok(&fmem(&home, &["remote", "set", "Studio prod", "default"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains(&console_id));

    // Names are labels; ids stay stable. Renaming does not move the default.
    ok(&fmem(&home, &["set", "name", &console_id, "Studio"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains(&console_id));
}

/// No default is an answer that fails loudly and says how to set one.
#[test]
fn get_default_with_none_set_fails_and_says_how() {
    let home = TempDir::new().expect("home");
    let refusal = refused(&fmem(&home, &["config", "get", "default"]));
    assert!(refusal.contains("fmem set default"), "{refusal}");
}

/// A name two servers share selects neither: it is refused, naming both.
#[test]
fn an_ambiguous_name_is_refused_loudly() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    ok(&fmem(
        &home,
        &["remote", "add", "http://gpu-memory.local:8080"],
    ));
    // Written by hand: `fmem set name` itself refuses to create the clash.
    std::fs::write(
        home.path().join("config/servers.toml"),
        "schema_version = 2\n\n[names]\n\"local:43971\" = \"studio\"\n\"remote:gpu-memory.local:8080\" = \"Studio\"\n\n[[remotes]]\nid = \"remote:gpu-memory.local:8080\"\nurl = \"http://gpu-memory.local:8080/\"\n",
    )
    .expect("write registry");

    let refusal = refused(&fmem(&home, &["set", "default", "studio"]));
    assert!(refusal.contains("ambiguous"), "{refusal}");
    assert!(
        refusal.contains("local:43971") && refusal.contains("remote:gpu-memory.local:8080"),
        "the refusal must name every match:\n{refusal}"
    );
}

/// `fmem set name` will not create a clash, and will not shadow another id.
#[test]
fn set_name_refuses_a_name_another_server_has_or_is() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    configure_system(&home, 43972);
    ok(&fmem(&home, &["set", "name", "local:43971", "studio"]));
    let clash = refused(&fmem(&home, &["set", "name", "local:43972", "Studio"]));
    assert!(clash.contains("local:43971"), "{clash}");
    let shadow = refused(&fmem(&home, &["set", "name", "local:43972", "local:43971"]));
    assert!(shadow.contains("local:43971"), "{shadow}");
}

/// An unknown selector is refused, and the known ids are listed.
#[test]
fn an_unknown_server_is_refused_and_the_known_ones_are_named() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    let refusal = refused(&fmem(&home, &["set", "default", "nope"]));
    assert!(refusal.contains("local:43971"), "{refusal}");
}

/// Requirement 3: servers that are not logged in are listed, and say so.
#[test]
fn list_shows_servers_that_are_not_logged_in() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43973);
    ok(&fmem(&home, &["remote", "add", "mac-memory.example"]));

    let listing = ok(&fmem(&home, &["list"]));
    let lines = server_lines(&listing);
    let local = lines
        .iter()
        .find(|l| l.contains("local:43973"))
        .expect("local listed");
    assert!(local.contains("not logged in"), "{listing}");
    let remote = lines
        .iter()
        .find(|l| l.contains("remote:mac-memory.example"))
        .expect("remote listed");
    assert!(remote.contains("not logged in"), "{listing}");
}

/// A record that does not match its key is listed as a PROBLEM, not hidden.
#[test]
fn a_broken_enrollment_is_listed_as_a_problem_not_dropped() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    make_key(&home, 43971);
    write_record(
        &home,
        "43971.enrollment.json",
        &v1_record(
            "ferrosa-memory.enrollment.v1",
            43971,
            "ffff",
            "https://console.fmem.ai",
        ),
    );
    let listing = ok(&fmem(&home, &["list"]));
    assert!(listing.contains("PROBLEM"), "{listing}");
    assert!(devices_dir(&home).join("43971.enrollment.json").exists());
}

/// The default carries an optional tenant on that server. It is stored and
/// shown as given; it is validated against the server once tenant listing
/// exists, and the output says it has not been.
#[test]
fn a_default_tenant_is_stored_shown_and_cleared_with_the_server() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    ok(&fmem(
        &home,
        &["set", "default", "local:43971", "--tenant", "acme"],
    ));

    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(
        got.contains("local:43971") && got.contains("tenant acme"),
        "{got}"
    );
    assert!(
        got.contains("not validated"),
        "an unchecked tenant must say so:\n{got}"
    );
    let listing = ok(&fmem(&home, &["list"]));
    assert!(listing.contains("tenant acme"), "{listing}");

    let registry: toml::Value = toml::from_str(
        &std::fs::read_to_string(home.path().join("config/servers.toml")).expect("servers.toml"),
    )
    .expect("parse");
    assert_eq!(registry["default"]["tenant"].as_str(), Some("acme"));

    // Choosing a default again without --tenant does not carry a tenant meant
    // for a different server.
    ok(&fmem(&home, &["set", "default", "local:43971"]));
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(!got.contains("tenant"), "{got}");
}

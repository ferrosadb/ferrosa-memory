//! The one set of memory servers `fmem` knows, its default, and its names.
//!
//! Local systems (by MCP port) and HTTP remotes are listed together, with the
//! default first. Either can be the default, and either can carry a
//! human-readable name that selects it.
//!
//! The migration test here is the one the on-disk rule demands: a host laid out
//! the way an older fmem left it (a `remotes.toml` with a default, and files this
//! version does not use) must come through with nothing dropped.
//!
//! Correctness: Correct when every server on disk is listed, selection by id or
//! name is exact or refused, and migration preserves every byte it replaces.

mod support;

use support::{configure_system, fmem, ok, refused, stderr};
use tempfile::TempDir;

/// The server lines of `fmem list`: every line that names a server id.
fn server_lines(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter(|l| {
            let t = l.trim_start_matches(['*', ' ']);
            t.starts_with("local:") || t.starts_with("remote:")
        })
        .map(str::to_string)
        .collect()
}

const LEGACY_REMOTES: &str = "default = \"gpu\"\n\n[[servers]]\nname = \"gpu\"\nurl = \"http://gpu-memory.local:8080/\"\n\n[[servers]]\nname = \"mac-memory.example\"\nurl = \"https://mac-memory.example/\"\n";

/// THE migration test: two local systems, HTTP remotes with a default, and the
/// files an older fmem kept that this one does not use.
#[test]
fn migrating_a_legacy_host_keeps_every_server_and_the_default() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    configure_system(&home, 43972);
    let config = home.path().join("config");
    std::fs::create_dir_all(config.join("devices")).expect("devices");
    let unused = [
        (config.join("devices").join("43971.json"), "{}"),
        // Not even valid TOML: an ignored file must never be parsed.
        (config.join("credentials.toml"), "not [ toml"),
        (config.join("fmem.toml"), "url = \"https://old.example\"\n"),
    ];
    for (path, body) in &unused {
        std::fs::write(path, body).expect("write an unused file");
    }
    let remotes = home.path().join("config").join("remotes.toml");
    std::fs::write(&remotes, LEGACY_REMOTES).expect("remotes");

    let out = fmem(&home, &["list"]);
    let listing = ok(&out);
    assert!(
        stderr(&out).contains("migrated"),
        "the migration must announce itself"
    );
    for name in ["devices", "credentials.toml", "fmem.toml"] {
        let path = config.join(name);
        assert!(
            stderr(&out).contains(&format!("ignoring {}", path.display())),
            "{} is ignored without a word: {}",
            path.display(),
            stderr(&out)
        );
    }

    for id in [
        "local:43971",
        "local:43972",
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

    // The unused files are left exactly as they were.
    for (path, body) in &unused {
        assert_eq!(&std::fs::read_to_string(path).expect("kept"), body);
    }

    // Idempotent: a second run migrates nothing.
    let again = fmem(&home, &["list"]);
    ok(&again);
    assert!(!stderr(&again).contains("migrated"), "{}", stderr(&again));

    // And another server can now be the default.
    ok(&fmem(&home, &["set", "default", "local:43972"]));
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(got.contains("local:43972"), "{got}");
}

/// `fmem status` shows each configured system and its config, and `--system`
/// narrows it. Files an older fmem left are named, not silently skipped.
#[test]
fn status_shows_the_configured_systems() {
    let home = TempDir::new().expect("home");
    let empty = ok(&fmem(&home, &["status"]));
    assert!(empty.contains("No memory system is configured"), "{empty}");

    configure_system(&home, 43971);
    configure_system(&home, 43972);
    std::fs::create_dir_all(home.path().join("config/devices")).expect("devices");
    let out = fmem(&home, &["status"]);
    let shown = ok(&out);
    assert!(
        shown.contains("local:43971") && shown.contains("local:43972"),
        "{shown}"
    );
    assert!(stderr(&out).contains("ignoring "), "{}", stderr(&out));

    let one = ok(&fmem(&home, &["status", "--system", "43972"]));
    assert!(
        one.contains("local:43972") && !one.contains("local:43971"),
        "{one}"
    );
    let none = ok(&fmem(&home, &["status", "--system", "43999"]));
    assert!(none.contains("with MCP port 43999"), "{none}");
}

/// The default by id or by name, for a local system or a remote.
#[test]
fn set_default_and_name_accept_an_id_or_a_name_for_every_kind() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43971);
    ok(&fmem(
        &home,
        &["remote", "add", "http://gpu-memory.local:8080"],
    ));

    ok(&fmem(&home, &["set", "name", "local:43971", "Studio prod"]));
    ok(&fmem(&home, &["set", "default", "Studio prod"]));
    let got = ok(&fmem(&home, &["config", "get", "default"]));
    assert!(
        got.contains("local:43971") && got.contains("Studio prod"),
        "{got}"
    );

    let listing = ok(&fmem(&home, &["list"]));
    let lines = server_lines(&listing);
    assert!(
        lines
            .first()
            .is_some_and(|l| l.contains("local:43971") && l.contains("Studio prod")),
        "the default is listed first, with its name:\n{listing}"
    );

    // A remote, by id.
    let remote = "remote:gpu-memory.local:8080";
    ok(&fmem(&home, &["set", "default", remote]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains(remote));

    // The old spelling still works and lands on the same model.
    ok(&fmem(&home, &["remote", "set", "Studio prod", "default"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains("local:43971"));

    // A remote, named and then selected by that name.
    ok(&fmem(&home, &["set", "name", remote, "GPU box"]));
    ok(&fmem(&home, &["set", "default", "gpu box"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains(remote));

    // Names are labels; ids stay stable. Renaming does not move the default.
    ok(&fmem(&home, &["set", "name", remote, "GPU"]));
    assert!(ok(&fmem(&home, &["config", "get", "default"])).contains(remote));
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

/// A remote says whether a credential is stored for it.
#[test]
fn list_shows_whether_a_remote_has_a_credential() {
    let home = TempDir::new().expect("home");
    configure_system(&home, 43973);
    ok(&fmem(&home, &["remote", "add", "mac-memory.example"]));
    let remote_line = |listing: &str| {
        server_lines(listing)
            .into_iter()
            .find(|l| l.contains("remote:mac-memory.example"))
            .expect("remote listed")
    };

    let listing = ok(&fmem(&home, &["list"]));
    assert!(listing.contains("local:43973"), "{listing}");
    assert!(
        remote_line(&listing).contains("no credential stored"),
        "{listing}"
    );

    fmem_cli::remote_credential::write(
        home.path(),
        "remote:mac-memory.example",
        &fmem_cli::remote_credential::RemoteCredential {
            username: "eval".into(),
            password: "pw".into(),
        },
    )
    .expect("store");
    let listing = ok(&fmem(&home, &["list"]));
    let line = remote_line(&listing);
    assert!(
        line.contains("credential stored") && !line.contains("no credential"),
        "{listing}"
    );
}

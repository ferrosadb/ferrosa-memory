//! Every file under `ddl/` is free of role credentials (t_81699c8f).
//!
//! `ddl/100_roles.cql` once sent `CREATE ROLE IF NOT EXISTS ferrosa_admin ...
//! WITH PASSWORD = '<literal>'` (and the same for `ferrosa_user`) on every
//! start. On a clustered Ferrosa that ignored `IF NOT EXISTS`, the literal's
//! hash overwrote the managed credential and nodes crash-looped on restart;
//! on any cluster where the role did not yet exist it created a superuser with
//! a published password. Ferrosa's own bootstrap creates both roles and owns
//! their passwords (`FERROSA_SEED_ADMIN_PASSWORD`, or a generated one).
//!
//! The unit test `roles_ddl_sets_no_password` covers `100_roles.cql` only. This
//! test walks the whole `ddl/` directory, so a future versioned migration or a
//! new grants template cannot reintroduce a credential either. Failure messages
//! name the file and statement index, never the statement text, so a failing
//! run cannot print the literal it found.

use std::path::{Path, PathBuf};

use ferrosa_memory_core::migration::split_cql;

/// Roles that Ferrosa's bootstrap owns. The DDL must never create, alter or
/// drop them, with or without a password.
const ENGINE_OWNED_ROLES: &[&str] = &["FERROSA_ADMIN", "FERROSA_USER"];

/// One finding: which rule a statement broke. Carries no statement text.
#[derive(Debug, PartialEq, Eq)]
enum Violation {
    SetsPassword,
    ManagesEngineRole(&'static str),
}

fn violations_in(statement: &str) -> Vec<Violation> {
    let upper = statement.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    let mut found = Vec::new();
    if upper.contains("PASSWORD") {
        found.push(Violation::SetsPassword);
    }
    let manages_role = matches!(words.as_slice(), [verb, "ROLE" | "USER", ..]
        if matches!(*verb, "CREATE" | "ALTER" | "DROP"));
    if manages_role {
        for role in ENGINE_OWNED_ROLES {
            if words
                .iter()
                .any(|w| w.trim_matches(|c| c == '"' || c == ';') == *role)
            {
                found.push(Violation::ManagesEngineRole(role));
            }
        }
    }
    found
}

fn ddl_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ddl")
}

fn ddl_files() -> Vec<PathBuf> {
    let dir = ddl_dir();
    let entries =
        std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("read ddl dir {}: {e}", dir.display()));
    let mut files: Vec<PathBuf> = entries
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("list ddl dir {}: {e}", dir.display()))
                .path()
        })
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    files
}

#[test]
fn no_ddl_file_sets_a_password_or_manages_an_engine_owned_role() {
    let files = ddl_files();
    // Guard against a vacuous pass: the directory moved, or the walk broke.
    assert!(
        files.len() >= 50,
        "expected the full ddl/ set, found {} files under {}",
        files.len(),
        ddl_dir().display()
    );
    assert!(
        files.iter().any(|p| p.ends_with("100_roles.cql")),
        "ddl/100_roles.cql must be among the scanned files"
    );

    let mut failures = Vec::new();
    for path in &files {
        let text = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        for (i, stmt) in split_cql(&text).iter().enumerate() {
            for v in violations_in(stmt) {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                failures.push(format!("{} statement {i}: {v:?}", name.unwrap_or_default()));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "DDL must not carry role credentials; Ferrosa's bootstrap owns \
         ferrosa_admin/ferrosa_user. Offending statements: {failures:#?}"
    );
}

/// The detector itself: the exact shape that shipped before the fix is caught,
/// and the grant-only shape that replaced it is not.
#[test]
fn detector_catches_the_shipped_shape_and_passes_grants() {
    let shipped = "CREATE ROLE IF NOT EXISTS ferrosa_admin \
                   WITH PASSWORD = 'test-only-literal' AND SUPERUSER = true AND LOGIN = true";
    assert_eq!(
        violations_in(shipped),
        vec![
            Violation::SetsPassword,
            Violation::ManagesEngineRole("FERROSA_ADMIN")
        ]
    );

    let no_password = "create role if not exists \"ferrosa_user\" with login = true;";
    assert_eq!(
        violations_in(no_password),
        vec![Violation::ManagesEngineRole("FERROSA_USER")]
    );

    let alter = "ALTER ROLE ferrosa_user WITH PASSWORD = 'x'";
    assert_eq!(violations_in(alter).len(), 2);

    for allowed in [
        "GRANT MODIFY ON agent_memory.entity_store TO ferrosa_user",
        "GRANT SELECT ON KEYSPACE agent_memory TO ferrosa_user",
        "CREATE ROLE IF NOT EXISTS memory_grant_reader WITH LOGIN = false",
    ] {
        assert!(violations_in(allowed).is_empty(), "{allowed}");
    }
}

//! What `doctor` can decide without a database, and how it reads a refusal.
//!
//! Split out of the CLI so the two halves that carry the judgement — "which
//! tables must exist" and "what does this CQL error mean" — are testable with no
//! cluster, no config and no network. The live probe stays thin and only
//! supplies the inputs.
//!
//! Last revised: 2026-10-21
//! Last changed: added the schema and privilege checks a fresh install needs.

use std::collections::BTreeSet;

/// Tables the serving path needs before it can answer anything.
///
/// Defined beside the repair engine, which is what creates them; re-exported here
/// so the doctor's own call sites read unchanged.
pub use ferrosa_memory_core::repair::REQUIRED_TABLES;

/// What the node's own config says about CQL auth, and how to change it.
///
/// One parser, in the core, so `doctor` and `repair` cannot disagree about what a
/// file says.
#[allow(unused_imports)]
pub use ferrosa_memory_core::node_auth::{CqlAuthPosture, cql_auth_posture, disable_cql_auth};

/// The single sentence that says what to do about a CQL refusal.
///
/// The strings are the engine's own, captured from a real fresh install rather
/// than guessed: an auth-enabled node answers the bootstrap with
/// `unauthorized: ferrosa_user lacks CREATE on ALL KEYSPACES`, and the same
/// install's runtime session answers
/// `unauthorized: ferrosa_user lacks SELECT on agent_memory.consolidation_requests`.
/// Anything unrecognised returns `None` and is reported verbatim — a doctor that
/// invents a cause for an error it has never seen is worse than a silent one.
pub fn access_remediation(message: &str) -> Option<&'static str> {
    if message.contains("lacks CREATE") {
        Some(
            "the node enforces CQL auth and the memory role cannot create its schema: set \
             [ferrosa] admin_username / admin_password in ferrosa-memory.toml, or run this \
             single-user node with [cql] auth_enabled = false",
        )
    } else if message.contains("lacks SELECT")
        || message.contains("lacks MODIFY")
        || message.contains("lacks ALTER")
    {
        Some(
            "the role authenticated but holds no privilege on the memory keyspace: grant it \
             SELECT / MODIFY (and ALTER for index repair) on that keyspace, or bootstrap as the \
             admin role",
        )
    } else {
        None
    }
}

/// Schema findings, by table NAME.
///
/// A count is the wrong instrument: "4 of 6 present" does not say which two, and
/// the two that are missing are the two a person has to create or wait for.
pub fn schema_findings(present: &BTreeSet<String>) -> Vec<String> {
    let missing: Vec<&str> = REQUIRED_TABLES
        .iter()
        .copied()
        .filter(|table| !present.contains(*table))
        .collect();
    if missing.is_empty() {
        return Vec::new();
    }
    let mut findings = vec![format!(
        "schema bootstrap incomplete: {} of {} required tables absent ({})",
        missing.len(),
        REQUIRED_TABLES.len(),
        missing.join(", ")
    )];
    findings.push(
        "restart the memory daemon and let the first-run bootstrap run uninterrupted; if it is \
         refused, the line above says which credential is missing"
            .to_string(),
    );
    findings
}

/// Ask, on a terminal, whether to apply the fix.
///
/// Never prompts on a pipe: the postinstall, CI and a scripted `fmem doctor` all
/// run without a tty, and a blocked read there is worse than an unapplied fix.
/// Those callers get the exact line to set instead.
pub fn confirm_cql_auth_fix(node_config: &std::path::Path) -> bool {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        println!(
            "     To fix: set `[cql] auth_enabled = false` in {}",
            node_config.display()
        );
        return false;
    }
    print!(
        "     Disable CQL auth in {} and restart the node and memory services? [y/N] ",
        node_config.display()
    );
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if std::io::stdin().lock().read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim(), "y" | "Y" | "yes" | "YES")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    #[test]
    fn a_complete_schema_has_no_findings() {
        assert!(schema_findings(&tables(REQUIRED_TABLES)).is_empty());
    }

    #[test]
    fn a_missing_table_is_named_not_counted() {
        // The measured fresh-install state: the bootstrap created the keyspace and
        // died before the tables. "1 of 6 absent" would not tell anyone to look at
        // memo_cache.
        let findings = schema_findings(&tables(&[
            "entity_store",
            "entity_types",
            "context_segments",
            "consolidation_requests",
            "feedback_outcomes",
        ]));
        assert_eq!(
            findings.len(),
            2,
            "one finding plus the repair: {findings:?}"
        );
        assert!(
            findings[0].contains("memo_cache"),
            "must name the absent table: {findings:?}"
        );
        assert!(findings[0].contains("1 of 6"), "{findings:?}");
    }

    #[test]
    fn an_empty_keyspace_reports_every_table_by_name() {
        let findings = schema_findings(&tables(&[]));
        for table in REQUIRED_TABLES {
            assert!(
                findings[0].contains(table),
                "{table} unmentioned in {findings:?}"
            );
        }
    }

    #[test]
    fn the_measured_create_refusal_names_the_auth_fix() {
        let measured = "Database returned an error: The logged user doesn't have the right to \
                        perform the query, Error message: unauthorized: ferrosa_user lacks CREATE \
                        on ALL KEYSPACES";
        let remediation = access_remediation(measured).expect("the CREATE refusal must be known");
        assert!(remediation.contains("admin_username"), "{remediation}");
        assert!(
            remediation.contains("auth_enabled = false"),
            "{remediation}"
        );
    }

    #[test]
    fn the_measured_runtime_refusal_names_the_grant_fix() {
        let measured = "unauthorized: ferrosa_user lacks SELECT on table \
                        agent_memory.consolidation_requests";
        let remediation = access_remediation(measured).expect("the SELECT refusal must be known");
        assert!(remediation.contains("grant"), "{remediation}");
    }

    #[test]
    fn an_unrecognised_error_gets_no_invented_cause() {
        // Reported verbatim instead. A guessed remedy sends the reader to the
        // wrong file, which is the failure mode a doctor must not have.
        assert!(access_remediation("Connection refused (os error 61)").is_none());
    }
}

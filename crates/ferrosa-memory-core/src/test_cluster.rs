//! Helper for integration tests that target the isolated test cluster
//! (started via `scripts/start-test-cluster.sh`).
//!
//! Tests that need the cluster live in a module named `needs_cluster`, which
//! the nextest `needs_cluster` profile selects and the default profile
//! excludes. They read connection details with
//! [`TestClusterConfig::from_env_or_panic`], which FAILS naming the missing
//! variable: a cluster test with no cluster is a setup error, never a pass.

/// The one keyspace that live tests needing only "a migrated schema" share,
/// across every test binary.
///
/// Migrating a fresh keyspace through every registered migration takes
/// minutes, and the `migration-drift` group (max-threads = 1) would repeat it
/// back to back for every binary with a keyspace of its own. Sharing one pays
/// for the migration once: the first test to run migrates it, and every later
/// `run_migrations` finds it current.
///
/// Rules for a test that uses it:
/// - its binary is in nextest's `migration-drift` group, so no two processes
///   migrate it at once (`every_migration_running_binary_is_serialized_by_the_nextest_group`
///   enforces this for every binary that calls `run_migrations`);
/// - it isolates its rows by fresh tenant, account, session or run ids, and
///   never asserts on rows it did not write;
/// - it never drops, truncates or rewinds the keyspace.
///
/// A test whose subject IS a migration upgrade, a drift repair or a
/// keyspace-wide backfill must not share rows or schema with anyone: it builds
/// a keyspace of its own.
pub const SHARED_MIGRATED_KEYSPACE: &str = "fmem_live_shared";

/// Connection details for the isolated test Ferrosa cluster.
///
/// Defaults target the `docker-compose.test.yml` topology at
/// <http://localhost:17974> (graph) and `localhost:19542` (CQL).
#[derive(Debug, Clone)]
pub struct TestClusterConfig {
    pub cql_host: String,
    pub cql_port: u16,
    pub graph_url: String,
    pub keyspace: String,
    pub s3_endpoint: String,
}

/// Why the test cluster's environment could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestClusterEnvError {
    /// `FERROSA_TEST_CQL_PORT` is not set.
    PortUnset,
    /// `FERROSA_TEST_CQL_PORT` is set but is not a port number.
    PortInvalid(String),
}

impl std::fmt::Display for TestClusterEnvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PortUnset => write!(
                f,
                "FERROSA_TEST_CQL_PORT is not set. This test needs the isolated test \
                 cluster: run it under `cargo nextest run --profile needs_cluster` with \
                 FERROSA_TEST_CQL_PORT (and FERROSA_TEST_CQL_HOST) pointing at the cluster \
                 that scripts/start-test-cluster.sh starts"
            ),
            Self::PortInvalid(raw) => write!(
                f,
                "FERROSA_TEST_CQL_PORT={raw:?} is not a port number; it must name the \
                 isolated test cluster's CQL port"
            ),
        }
    }
}

impl TestClusterConfig {
    /// Construct from `FERROSA_TEST_*` env vars, reporting which required
    /// variable (currently just `FERROSA_TEST_CQL_PORT`) is missing or bad.
    pub fn try_from_env() -> Result<Self, TestClusterEnvError> {
        let raw =
            std::env::var("FERROSA_TEST_CQL_PORT").map_err(|_| TestClusterEnvError::PortUnset)?;
        let port: u16 = raw
            .parse()
            .map_err(|_| TestClusterEnvError::PortInvalid(raw.clone()))?;
        Ok(Self {
            cql_host: std::env::var("FERROSA_TEST_CQL_HOST").unwrap_or_else(|_| "localhost".into()),
            cql_port: port,
            graph_url: std::env::var("FERROSA_TEST_GRAPH_URL")
                .unwrap_or_else(|_| "http://localhost:17974".into()),
            keyspace: std::env::var("FERROSA_TEST_KEYSPACE")
                .unwrap_or_else(|_| "agent_memory_test".into()),
            s3_endpoint: std::env::var("FERROSA_TEST_S3_ENDPOINT")
                .unwrap_or_else(|_| "http://localhost:19500".into()),
        })
    }

    /// The test cluster's connection details, or a panic naming the missing
    /// variable. Call from the top of every `needs_cluster` test body.
    pub fn from_env_or_panic() -> Self {
        match Self::try_from_env() {
            Ok(cfg) => cfg,
            Err(error) => panic!("{error}"),
        }
    }

    /// Contact-point string suitable for cdrs-tokio.
    pub fn contact_point(&self) -> String {
        format!("{}:{}", self.cql_host, self.cql_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_point_formats_correctly() {
        let c = TestClusterConfig {
            cql_host: "localhost".into(),
            cql_port: 19542,
            graph_url: "http://localhost:17974".into(),
            keyspace: "agent_memory_test".into(),
            s3_endpoint: "http://localhost:19500".into(),
        };
        assert_eq!(c.contact_point(), "localhost:19542");
    }

    #[test]
    fn missing_and_invalid_port_are_named_errors() {
        // SAFETY: This test explicitly mutates a scoped env var with no
        // other threads reading it. nextest runs each test in its own process;
        // under libtest no other test in this binary reads this variable.
        let prev = std::env::var("FERROSA_TEST_CQL_PORT").ok();
        unsafe {
            std::env::remove_var("FERROSA_TEST_CQL_PORT");
        }
        let unset = TestClusterConfig::try_from_env().map(|_| ());
        unsafe {
            std::env::set_var("FERROSA_TEST_CQL_PORT", "not-a-port");
        }
        let invalid = TestClusterConfig::try_from_env().map(|_| ());
        let panicked = std::panic::catch_unwind(TestClusterConfig::from_env_or_panic);
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FERROSA_TEST_CQL_PORT", p),
                None => std::env::remove_var("FERROSA_TEST_CQL_PORT"),
            }
        }
        assert_eq!(unset, Err(TestClusterEnvError::PortUnset));
        assert!(
            TestClusterEnvError::PortUnset
                .to_string()
                .contains("FERROSA_TEST_CQL_PORT"),
            "the unset error must name the variable"
        );
        assert_eq!(
            invalid,
            Err(TestClusterEnvError::PortInvalid("not-a-port".into()))
        );
        let message = panicked
            .expect_err("from_env_or_panic must panic on an invalid port")
            .downcast::<String>()
            .expect("the panic carries a formatted message");
        assert!(message.contains("FERROSA_TEST_CQL_PORT"), "{message}");
    }
}

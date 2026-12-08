//! Retrying transient CQL failures while a process starts.
//!
//! On 2026-10-10 the control listener crash-looped 91 times: its startup read
//! of the mobile-control migration ledger failed with
//! `read timeout: CL=LOCAL_QUORUM, received=1, required=2` while one of three
//! nodes was down, and the `?` on that read exited the process. Each relaunch
//! hit the same window. A read timeout, an unavailable replica set or a broken
//! connection says the cluster is not ready YET; it says nothing about whether
//! this process is configured correctly. Exiting on it turns a transient
//! cluster condition into an outage of every session the listener serves.
//!
//! [`retry_transient`] runs one startup step in a bounded backoff loop. Only
//! errors [`is_transient_startup_error`] recognises are retried; anything else
//! (bad credentials, a missing table, a malformed query, an absent migration)
//! is returned on the first attempt, exactly as before. When the attempts run
//! out the last error is returned with the attempt count attached, so the
//! process still fails loud — it only stops failing on the first blip.
//!
//! This is correct client behaviour, not a workaround for a Ferrosa bug. The
//! server-side quorum defect seen in the same outage (F11) is fixed in Ferrosa;
//! a client must still tolerate a read timeout during a real node outage.
//!
//! Last revised: 2026-11-02
//! Last changed: Preserve typed authentication refusal inside connection-pool wrappers.

use std::future::Future;
use std::time::Duration;

use scylla::transport::errors::{
    ConnectionError, ConnectionPoolError, ConnectionSetupRequestErrorKind, DbError,
    NewSessionError, QueryError,
};

/// How long startup keeps trying a step that fails transiently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupRetry {
    /// Attempts in total, including the first. At least 1.
    pub max_attempts: u32,
    /// Sleep after the first failed attempt; doubled after each later one.
    pub initial_backoff: jiff::SignedDuration,
    /// Ceiling on any single sleep.
    pub max_backoff: jiff::SignedDuration,
}

impl Default for StartupRetry {
    /// Twelve attempts, 1 s doubling to a 30 s ceiling: about three and a half
    /// minutes in total. Long enough to ride out a node restart or a leader
    /// election; short enough that a cluster that is really gone still ends
    /// the process with its error, where launchd and the logs can see it.
    fn default() -> Self {
        Self {
            max_attempts: 12,
            initial_backoff: jiff::SignedDuration::from_secs(1),
            max_backoff: jiff::SignedDuration::from_secs(30),
        }
    }
}

impl StartupRetry {
    /// Exactly one attempt: for a step whose caller runs its own retry loop.
    pub fn single_attempt() -> Self {
        Self {
            max_attempts: 1,
            ..Self::default()
        }
    }

    /// The sleep after failed attempt number `attempt` (1-based).
    pub fn backoff_after(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(16);
        self.initial_backoff
            .saturating_mul(1_u32 << doublings)
            .min(self.max_backoff)
    }
}

/// A CQL session build that did not complete within its deadline.
///
/// Typed, rather than an `anyhow!` string, so startup can tell "the cluster
/// did not answer in time" (retry) from "the configuration is wrong" (exit).
#[derive(Debug, Clone, thiserror::Error)]
#[error("CQL session build timed out ({seconds}s) — is Ferrosa running{hint}?")]
pub struct SessionBuildTimeout {
    pub seconds: u64,
    pub hint: &'static str,
}

/// True when `error` (or anything in its cause chain) is a failure a healthy
/// cluster recovers from on its own: a coordinator read/write timeout, too few
/// live replicas, an overloaded or bootstrapping coordinator, a client-side
/// timeout, or a connection that broke or was never established.
///
/// Everything else is permanent for the purposes of startup and is NOT retried.
pub fn is_transient_startup_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(query) = cause.downcast_ref::<QueryError>() {
            return query_error_is_transient(query);
        }
        if let Some(session) = cause.downcast_ref::<NewSessionError>() {
            return new_session_error_is_transient(session);
        }
        cause.downcast_ref::<SessionBuildTimeout>().is_some()
    })
}

fn db_error_is_transient(error: &DbError) -> bool {
    matches!(
        error,
        DbError::ReadTimeout { .. }
            | DbError::WriteTimeout { .. }
            | DbError::Unavailable { .. }
            | DbError::Overloaded
            | DbError::IsBootstrapping
    )
}

fn query_error_is_transient(error: &QueryError) -> bool {
    match error {
        QueryError::DbError(db, _) => db_error_is_transient(db),
        QueryError::ConnectionPoolError(pool) => pool_error_is_transient(pool),
        QueryError::TimeoutError
        | QueryError::RequestTimeout(_)
        | QueryError::BrokenConnection(_)
        | QueryError::UnableToAllocStreamId => true,
        _ => false,
    }
}

fn new_session_error_is_transient(error: &NewSessionError) -> bool {
    match error {
        NewSessionError::DbError(db, _) => db_error_is_transient(db),
        NewSessionError::ConnectionPoolError(pool) => pool_error_is_transient(pool),
        NewSessionError::TimeoutError
        | NewSessionError::RequestTimeout(_)
        | NewSessionError::BrokenConnection(_)
        | NewSessionError::UnableToAllocStreamId => true,
        _ => false,
    }
}

/// A broken pool is a wrapper, not a failure class. Its last connection can
/// have been refused by authentication just as it can have timed out. These
/// nested fields are not all exposed through Error::source in the pinned
/// driver, so inspect the typed cause rather than parsing a human message.
fn pool_error_is_transient(error: &ConnectionPoolError) -> bool {
    match error {
        ConnectionPoolError::Broken {
            last_connection_error: ConnectionError::ConnectionSetupRequestError(setup),
        } => match &setup.error {
            ConnectionSetupRequestErrorKind::DbError(db, _) => db_error_is_transient(db),
            ConnectionSetupRequestErrorKind::MissingAuthentication
            | ConnectionSetupRequestErrorKind::StartAuthSessionError(_)
            | ConnectionSetupRequestErrorKind::AuthChallengeEvaluationError(_)
            | ConnectionSetupRequestErrorKind::AuthFinishError(_) => false,
            _ => true,
        },
        ConnectionPoolError::NodeDisabledByHostFilter => false,
        _ => true,
    }
}

/// Run one startup step, retrying it while it fails transiently.
///
/// `what` names the step in every log line and in the final error. Each
/// retried failure is logged once with its attempt number and error (at most
/// `max_attempts - 1` lines), and a recovery is logged once, so an outage
/// reads as a start, a bounded run of attempts, and an end.
pub async fn retry_transient<T, F, Fut>(
    what: &str,
    policy: &StartupRetry,
    mut op: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<T>>,
{
    if policy.max_attempts == 0 {
        anyhow::bail!("{what}: startup retry policy allows zero attempts");
    }
    let mut last_error = None;
    for attempt in 1..=policy.max_attempts {
        let error = match op().await {
            Ok(value) => {
                if attempt > 1 {
                    tracing::info!(
                        step = what,
                        attempts = attempt,
                        "startup step recovered after transient failures"
                    );
                }
                return Ok(value);
            }
            Err(error) if !is_transient_startup_error(&error) => return Err(error),
            Err(error) => error,
        };
        if attempt < policy.max_attempts {
            let delay = policy.backoff_after(attempt);
            tracing::warn!(
                step = what,
                attempt,
                max_attempts = policy.max_attempts,
                retry_in_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                error = %format!("{error:#}"),
                "transient failure during startup; retrying"
            );
            tokio::time::sleep(delay).await;
        }
        last_error = Some(error);
    }
    let attempts = policy.max_attempts;
    Err(last_error
        .unwrap_or_else(|| anyhow::anyhow!("{what}: no attempt recorded"))
        .context(format!(
            "{what}: still failing transiently after {attempts} attempts"
        )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::statement::Consistency;

    fn read_timeout() -> QueryError {
        QueryError::DbError(
            DbError::ReadTimeout {
                consistency: Consistency::LocalQuorum,
                received: 1,
                required: 2,
                data_present: false,
            },
            "read timeout: CL=LOCAL_QUORUM, received=1, required=2, data_present=false".to_string(),
        )
    }

    #[test]
    fn a_quorum_read_timeout_under_context_is_transient() {
        let error = anyhow::Error::from(read_timeout())
            .context("reading mobile-control schema migration ledger");
        assert!(is_transient_startup_error(&error));
    }

    #[test]
    fn unavailable_and_connection_failures_are_transient() {
        let unavailable = QueryError::DbError(
            DbError::Unavailable {
                consistency: Consistency::LocalQuorum,
                required: 2,
                alive: 1,
            },
            "unavailable".into(),
        );
        assert!(is_transient_startup_error(&unavailable.into()));
        assert!(is_transient_startup_error(
            &QueryError::RequestTimeout("x".into()).into()
        ));
        assert!(is_transient_startup_error(
            &NewSessionError::TimeoutError.into()
        ));
        let timeout = SessionBuildTimeout {
            seconds: 10,
            hint: "",
        };
        assert!(is_transient_startup_error(&timeout.into()));
    }

    #[test]
    fn configuration_and_schema_errors_are_not_transient() {
        let denied = QueryError::DbError(DbError::Unauthorized, "no grant".into());
        assert!(!is_transient_startup_error(&denied.into()));
        let bad_credentials =
            NewSessionError::DbError(DbError::AuthenticationError, "bad credentials".into());
        assert!(!is_transient_startup_error(&bad_credentials.into()));
        let missing_table = QueryError::DbError(DbError::Invalid, "unknown table".into());
        assert!(!is_transient_startup_error(&missing_table.into()));
        assert!(!is_transient_startup_error(&anyhow::anyhow!(
            "existing schema is not current: migration 70 is absent"
        )));
    }

    #[test]
    fn transport_pool_failures_remain_transient_but_disabled_nodes_do_not() {
        let timeout = ConnectionPoolError::Broken {
            last_connection_error: ConnectionError::ConnectTimeout,
        };
        assert!(is_transient_startup_error(
            &NewSessionError::ConnectionPoolError(timeout.clone()).into()
        ));
        assert!(is_transient_startup_error(
            &QueryError::ConnectionPoolError(timeout).into()
        ));
        assert!(is_transient_startup_error(
            &NewSessionError::ConnectionPoolError(ConnectionPoolError::Initializing).into()
        ));
        assert!(!is_transient_startup_error(
            &NewSessionError::ConnectionPoolError(ConnectionPoolError::NodeDisabledByHostFilter)
                .into()
        ));
    }

    #[test]
    fn backoff_doubles_up_to_its_ceiling() {
        let policy = StartupRetry {
            max_attempts: 10,
            initial_backoff: jiff::SignedDuration::from_millis(100),
            max_backoff: jiff::SignedDuration::from_millis(500),
        };
        let sleeps: Vec<_> = (1..=5)
            .map(|attempt| policy.backoff_after(attempt))
            .collect();
        assert_eq!(
            sleeps,
            [100, 200, 400, 500, 500]
                .map(Duration::from_millis)
                .to_vec()
        );
    }
}

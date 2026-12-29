//! What each request goes through before and after the queue.
use crate::worker::{Job, Phase};
use crate::{Failure, Service, Token};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http_body_util::LengthLimitError;
use serde_json::json;
use std::error::Error;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

/// How long a caller may take to send its body.
const BODY_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) struct Shared<S: Service> {
    pub service: Arc<S>,
    pub token: Option<Token>,
    pub phase: watch::Receiver<Phase>,
    pub queue: mpsc::Sender<Job<S>>,
}

pub(crate) fn router<S: Service>(shared: Shared<S>) -> Router {
    Router::new()
        .route(S::PATH, post(answer::<S>))
        .route("/healthz", get(health::<S>))
        .fallback(|| async { Failure::no_route(StatusCode::NOT_FOUND, S::PATH) })
        .method_not_allowed_fallback(|| async {
            Failure::no_route(StatusCode::METHOD_NOT_ALLOWED, S::PATH)
        })
        .with_state(Arc::new(shared))
}

async fn health<S: Service>(
    State(shared): State<Arc<Shared<S>>>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    allowed_name(&shared, &headers)?;
    let phase = shared.phase.borrow().clone();
    let (code, status, identity) = match phase {
        Phase::Ready(identity) => (StatusCode::OK, "ready", Some(identity)),
        Phase::Loading => (StatusCode::SERVICE_UNAVAILABLE, "loading", None),
        Phase::Stopping => (StatusCode::SERVICE_UNAVAILABLE, "stopping", None),
    };
    let body = json!({
        "status": status,
        "model": shared.service.name(),
        "backend": identity.as_ref().map(|i| &i.backend),
        "revision": identity.as_ref().map(|i| &i.revision),
    });
    Ok(reply(code, body.to_string().into()))
}

fn reply(status: StatusCode, body: Bytes) -> Response {
    let json = [(header::CONTENT_TYPE, "application/json")];
    (status, json, body).into_response()
}

async fn answer<S: Service>(
    State(shared): State<Arc<Shared<S>>>,
    request: Request,
) -> Result<Response, Failure> {
    let (parts, body) = request.into_parts();
    allowed_name(&shared, &parts.headers)?;
    if let Some(token) = &shared.token
        && !token.authorizes(&parts.headers)
    {
        return Err(Failure::unauthorized());
    }
    ready(&shared.phase.borrow())?;
    if !is_json(&parts.headers) {
        return Err(Failure::not_json());
    }
    let body = tokio::select! {
        body = arrived(body, S::BODY_BYTES) => body?,
        failure = stopping(shared.phase.clone()) => return Err(failure),
    };
    let request: S::Request = serde_json::from_slice(&body)
        .map_err(|error| Failure::invalid(format!("the body is not a request: {error}")))?;
    let name = shared.service.name();
    if S::requested(&request).is_some_and(|asked| asked != name) {
        return Err(Failure::unknown_model(name));
    }
    shared.service.check(&request)?;
    let answer = infer(&shared, request).await?;
    let body = serde_json::to_vec(&answer)
        .map_err(|error| Failure::model("the reply is not valid JSON", error))?;
    Ok(reply(StatusCode::OK, body.into()))
}

fn ready(phase: &Phase) -> Result<(), Failure> {
    match phase {
        Phase::Ready(_) => Ok(()),
        Phase::Loading => Err(Failure::unavailable("loading", "the model is loading")),
        Phase::Stopping => Err(shutting_down()),
    }
}

fn shutting_down() -> Failure {
    Failure::unavailable("stopping", "the server is shutting down")
}

/// Completes when the server stops, or is gone.
async fn stopping(mut phase: watch::Receiver<Phase>) -> Failure {
    match phase.wait_for(|now| *now == Phase::Stopping).await {
        Ok(_) => shutting_down(),
        Err(_) => Failure::unavailable("stopping", "the server is gone"),
    }
}

async fn arrived(body: Body, limit: usize) -> Result<Bytes, Failure> {
    tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, limit))
        .await
        .map_err(|_| Failure::slow_body(BODY_TIMEOUT.as_secs()))?
        .map_err(|error| unreadable(&error, limit))
}

fn unreadable(error: &axum::Error, limit: usize) -> Failure {
    if error
        .source()
        .is_some_and(|cause| cause.is::<LengthLimitError>())
    {
        Failure::too_large(format!("the body is over {limit} bytes"))
    } else {
        Failure::invalid("the body is cut off or not encoded as its headers say")
    }
}

/// Without a token, only requests for this machine's own names are answered.
fn allowed_name<S: Service>(shared: &Shared<S>, headers: &HeaderMap) -> Result<(), Failure> {
    if shared.token.is_none() && !names_this_machine(headers) {
        return Err(Failure::other_host());
    }
    Ok(())
}

/// Whether the caller asked for this machine and not for some other name that
/// leads to it. Browsers always say what they asked for.
fn names_this_machine(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST) else {
        return true;
    };
    let Ok(host) = Authority::try_from(host.as_bytes()) else {
        return false;
    };
    let host = host.host();
    let address = host.trim_start_matches('[').trim_end_matches(']').parse();
    host.eq_ignore_ascii_case("localhost") || address.is_ok_and(|ip: IpAddr| ip.is_loopback())
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
}

/// Queue the request and wait. When the caller hangs up this future is
/// dropped, which closes the reply channel and lets the worker skip the job.
async fn infer<S: Service>(shared: &Shared<S>, request: S::Request) -> Result<S::Reply, Failure> {
    let (reply, answer) = oneshot::channel();
    shared
        .queue
        .try_send(Job { request, reply })
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                Failure::unavailable("queue_full", "too many requests are waiting")
            }
            mpsc::error::TrySendError::Closed(_) => {
                Failure::unavailable("stopping", "the inference thread has ended")
            }
        })?;
    answer.await.unwrap_or_else(|_| {
        Err(Failure::unavailable(
            "stopping",
            "the inference thread ended before it answered",
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_of_this_machine_pass() {
        let named = |host: &str| {
            let host = host.parse().unwrap();
            names_this_machine(&[(header::HOST, host)].into_iter().collect())
        };
        for host in [
            "127.0.0.1:8791",
            "localhost",
            "LocalHost:1",
            "[::1]:8791",
            "127.1.2.3",
        ] {
            assert!(named(host), "{host}");
        }
        for host in [
            "example.com",
            "127.0.0.1.example.com:8791",
            "10.0.0.1",
            "",
            "a b",
        ] {
            assert!(!named(host), "{host}");
        }
        assert!(names_this_machine(&HeaderMap::new()));
    }
}

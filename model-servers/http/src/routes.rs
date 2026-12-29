//! What each request goes through before and after the queue.
use crate::worker::{Job, Phase};
use crate::{Failure, Service, Token};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::json;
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

async fn health<S: Service>(State(shared): State<Arc<Shared<S>>>) -> Response {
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
    reply(code, body.to_string().into())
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
    if let Some(token) = &shared.token
        && !token.authorizes(&parts.headers)
    {
        return Err(Failure::unauthorized());
    }
    ready(&shared.phase.borrow())?;
    if !is_json(&parts.headers) {
        return Err(Failure::not_json());
    }
    let body = tokio::time::timeout(BODY_TIMEOUT, axum::body::to_bytes(body, S::BODY_BYTES))
        .await
        .map_err(|_| Failure::slow_body(BODY_TIMEOUT.as_secs()))?
        .map_err(|_| {
            let limit = S::BODY_BYTES;
            Failure::too_large(format!("the body is cut off or over {limit} bytes"))
        })?;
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
        Phase::Stopping => Err(Failure::unavailable(
            "stopping",
            "the server is shutting down",
        )),
    }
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

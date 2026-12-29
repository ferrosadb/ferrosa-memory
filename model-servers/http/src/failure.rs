//! Errors as callers see them: a status, a stable code and a message.
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::json;
use std::fmt::Display;

/// Seconds a caller is told to wait when the queue is full or the model loads.
const RETRY_AFTER: HeaderValue = HeaderValue::from_static("1");

/// Why a request got no answer.
///
/// `message` goes to the caller and may quote the request. Only `code` and
/// `reason`, which are fixed strings, are ever logged.
#[derive(Debug)]
pub struct Failure {
    status: StatusCode,
    code: &'static str,
    reason: &'static str,
    message: String,
}

impl Failure {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            reason: code,
            message: message.into(),
        }
    }

    /// 400: the request is malformed or asks for something impossible.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    /// 413: the request is over a limit. Nothing was truncated.
    pub fn too_large(message: impl Into<String>) -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message)
    }

    /// 500: the model failed. `reason` is logged, `detail` is not.
    pub fn model(reason: &'static str, detail: impl Display) -> Self {
        let message = format!("{reason}: {detail}");
        Self {
            reason,
            ..Self::new(StatusCode::INTERNAL_SERVER_ERROR, "model_error", message)
        }
    }

    pub(crate) fn panicked() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "panic",
            "the model panicked on this request; it is being loaded again",
        )
    }

    pub(crate) fn unauthorized() -> Self {
        let message = "send this server's token as `Authorization: Bearer <token>`";
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub(crate) fn other_host() -> Self {
        let message = "without --token-file the Host header has to be localhost or 127.0.0.1";
        Self::new(StatusCode::FORBIDDEN, "host_not_allowed", message)
    }

    pub(crate) fn not_json() -> Self {
        let message = "the content type must be application/json";
        Self::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            message,
        )
    }

    pub(crate) fn slow_body(seconds: u64) -> Self {
        let message = format!("the request body did not arrive within {seconds} s");
        Self::new(StatusCode::REQUEST_TIMEOUT, "request_timeout", message)
    }

    pub(crate) fn unknown_model(served: &str) -> Self {
        let message = format!("this server runs the model {served:?}");
        Self::new(StatusCode::NOT_FOUND, "model_not_found", message)
    }

    pub(crate) fn no_route(status: StatusCode, path: &str) -> Self {
        let code = match status {
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            _ => "not_found",
        };
        Self::new(
            status,
            code,
            format!("this server answers POST {path} and GET /healthz"),
        )
    }

    pub(crate) fn unavailable(code: &'static str, message: &str) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, code, message)
    }

    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    /// The part that is safe to log.
    pub(crate) fn reason(&self) -> &'static str {
        self.reason
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let body = json!({"error": {"code": self.code, "message": self.message}});
        let mut response = (
            self.status,
            [(header::CONTENT_TYPE, "application/json")],
            body.to_string(),
        )
            .into_response();
        let headers = response.headers_mut();
        if self.status == StatusCode::SERVICE_UNAVAILABLE {
            headers.insert(header::RETRY_AFTER, RETRY_AFTER);
        }
        if self.status == StatusCode::UNAUTHORIZED {
            headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

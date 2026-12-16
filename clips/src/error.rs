//! nginx records the public error code per request. Only the worker logs
//! internal causes (including paths, subprocess output and provider errors).
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use std::{fmt::Display, io};

pub type Result<T> = std::result::Result<T, Failure>;

#[derive(Clone, Debug)]
pub struct Failure {
    pub status: StatusCode,
    pub code: &'static str,
    detail: String,
}

impl Failure {
    pub fn new(status: StatusCode, code: &'static str) -> Self {
        Self {
            status,
            code,
            detail: String::new(),
        }
    }

    pub fn detail(mut self, cause: impl Display) -> Self {
        self.detail = cause.to_string();
        self
    }

    pub fn log(&self, path: &str) {
        // nginx already records the code and path for every request.
        if self.detail.is_empty() {
            return;
        }
        eprintln!(
            "{}",
            json!({
                "event": "clip_error", "path": path, "status": self.status.as_u16(),
                "code": self.code, "detail": self.detail,
            })
        );
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.status, [("X-Clip-Error", self.code)], self.code).into_response()
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "cache_io").detail(error)
    }
}

impl From<tokio::task::JoinError> for Failure {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "worker_failed").detail(error)
    }
}

impl From<reqwest::Error> for Failure {
    fn from(error: reqwest::Error) -> Self {
        use StatusCode as Http;
        match error.status() {
            Some(Http::NOT_FOUND | Http::GONE) => Self::new(Http::NOT_FOUND, "recording_not_found"),
            Some(Http::GATEWAY_TIMEOUT) => Self::new(Http::GATEWAY_TIMEOUT, "provider_timeout"),
            _ if error.is_timeout() => Self::new(Http::GATEWAY_TIMEOUT, "provider_timeout"),
            _ => Self::new(Http::BAD_GATEWAY, "provider_request"),
        }
        .detail(error)
    }
}

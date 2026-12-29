//! The web UI, its JSON API, and Prometheus metrics. No login, so it must
//! listen on a loopback address. The one write, POST /api/limits, takes JSON
//! only (a cross-site form cannot send it) and refuses a request whose Host or
//! Origin is not this loopback address (DNS rebinding).

use axum::{
    Json, Router,
    extract::{Path, State as Extract},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};

use crate::limits::{self, Limits};
use tokio::net::TcpListener;

use crate::Shared;

const PAGE: &str = include_str!("ui.html");
/// The tail of a runner log the UI shows.
const LOG_TAIL: usize = 64 * 1024;

pub async fn serve(listener: TcpListener, state: Shared) {
    let app = Router::new()
        .route("/", get(|| async { Html(PAGE) }))
        .route("/api/state", get(api_state))
        .route("/api/runs/{name}/log", get(run_log))
        .route("/api/limits", get(get_limits).post(set_limits))
        .route("/metrics", get(metrics))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state);
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("web: {e}");
    }
}

async fn api_state(Extract(state): Extract<Shared>) -> Response {
    let s = state.lock().unwrap().clone();
    Json(s).into_response()
}

async fn metrics(Extract(state): Extract<Shared>) -> Response {
    let text = state.lock().unwrap().metrics();
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], text).into_response()
}

/// The last part of the log of a runner, by container name.
async fn run_log(Extract(state): Extract<Shared>, Path(name): Path<String>) -> Response {
    let safe = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if !safe || name.starts_with('.') {
        return (StatusCode::BAD_REQUEST, "bad name").into_response();
    }
    let path = state
        .lock()
        .unwrap()
        .config
        .runs_dir()
        .join(format!("{name}.log"));
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let tail = &bytes[bytes.len().saturating_sub(LOG_TAIL)..];
            (
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                String::from_utf8_lossy(tail).into_owned(),
            )
                .into_response()
        }
        Err(_) => (StatusCode::NOT_FOUND, "no log").into_response(),
    }
}

async fn get_limits(Extract(state): Extract<Shared>) -> Response {
    Json(Limits::of(&state.lock().unwrap().config)).into_response()
}

/// True when Host (and Origin, if sent) name a loopback address.
fn local(headers: &HeaderMap) -> bool {
    let loopback = |h: &str| {
        let host = h.rsplit_once(':').map_or(h, |(h, _)| h);
        matches!(host, "127.0.0.1" | "localhost" | "[::1]")
    };
    let host_ok = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .is_some_and(loopback);
    let origin_ok = match headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()) {
        None => true,
        Some(o) => o.strip_prefix("http://").is_some_and(loopback),
    };
    host_ok && origin_ok
}

async fn set_limits(
    Extract(state): Extract<Shared>,
    headers: HeaderMap,
    Json(change): Json<Limits>,
) -> Response {
    if !local(&headers) {
        return (StatusCode::FORBIDDEN, "only from this machine").into_response();
    }
    let from = headers
        .get("x-dispatcher-client")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("API")
        .to_string();
    let mut s = state.lock().unwrap();
    let mut cfg = s.config.clone();
    match change.apply(&mut cfg) {
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
        Ok(changes) => {
            if !changes.is_empty() {
                if let Err(e) = limits::save(&s.config_path, &cfg) {
                    s.log(true, format!("limits not saved: {e}"));
                    return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response();
                }
                s.config = cfg;
                s.log(
                    false,
                    format!("limits: {} (from {from})", changes.join(", ")),
                );
            }
            Json(Limits::of(&s.config)).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(host: &str, origin: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, host.parse().unwrap());
        if let Some(o) = origin {
            h.insert(header::ORIGIN, o.parse().unwrap());
        }
        h
    }

    #[test]
    fn only_loopback_requests_may_change_limits() {
        assert!(local(&headers("127.0.0.1:8787", None)));
        assert!(local(&headers(
            "localhost:8787",
            Some("http://127.0.0.1:8787")
        )));
        assert!(!local(&headers("evil.example:8787", None)));
        assert!(!local(&headers(
            "127.0.0.1:8787",
            Some("http://evil.example")
        )));
        assert!(!local(&headers("127.0.0.1:8787", Some("null"))));
    }
}

//! The web UI, its JSON API, and Prometheus metrics. Read-only; no login, so
//! it must listen on a loopback address.

use axum::{
    Json, Router,
    extract::{Path, State as Extract},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
};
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

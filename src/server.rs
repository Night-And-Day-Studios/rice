use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;

use crate::sync::{ConnectRequest, ReadyRequest, SnapshotChunk, StudioBatch, SyncEngine};

#[derive(Clone)]
struct AppState {
    engine: Arc<SyncEngine>,
    token: Arc<str>,
}

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn unauthorized() -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            message: "missing or invalid bearer token".to_owned(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response<Body> {
        (self.status, Json(json!({ "error": self.message }))).into_response()
    }
}

#[derive(Deserialize)]
struct PollQuery {
    session_id: String,
    #[serde(default)]
    cursor: u64,
}

pub async fn serve(engine: Arc<SyncEngine>, port: u16, token: String) -> Result<()> {
    let address = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding Rice server to {address}"))?;

    let state = AppState {
        engine,
        token: Arc::from(token),
    };
    let app = Router::new()
        .route("/health", get(health))
        .route("/api/v1/connect", post(connect))
        .route("/api/v1/snapshot", post(snapshot))
        .route("/api/v1/ready", post(ready))
        .route("/api/v1/studio/changes", post(studio_changes))
        .route("/api/v1/poll", get(poll))
        .layer(DefaultBodyLimit::max(16 * 1024 * 1024))
        .with_state(state);

    tracing::info!("Rice HTTP server listening on http://{address}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            if let Err(error) = tokio::signal::ctrl_c().await {
                tracing::error!("failed to listen for Ctrl-C: {error}");
            }
        })
        .await
        .context("running Rice HTTP server")
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({ "status": "ok" }))
}

async fn connect(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ConnectRequest>,
) -> Result<Json<crate::sync::ConnectResponse>, ApiError> {
    authorize(&state, &headers)?;
    state
        .engine
        .begin_connect(request)
        .await
        .map(Json)
        .map_err(engine_error)
}

async fn snapshot(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<SnapshotChunk>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &headers)?;
    state
        .engine
        .add_snapshot_chunk(request)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(engine_error)
}

async fn ready(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<ReadyRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    authorize(&state, &headers)?;
    let cursor = state
        .engine
        .finish_snapshot(request)
        .await
        .map_err(engine_error)?;
    Ok(Json(json!({ "cursor": cursor, "ready": true })))
}

async fn studio_changes(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<StudioBatch>,
) -> Result<StatusCode, ApiError> {
    authorize(&state, &headers)?;
    state
        .engine
        .apply_studio_batch(request)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(engine_error)
}

async fn poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PollQuery>,
) -> Result<Json<crate::sync::PollResponse>, ApiError> {
    authorize(&state, &headers)?;
    state
        .engine
        .poll(&query.session_id, query.cursor)
        .await
        .map(Json)
        .map_err(engine_error)
}

fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let expected = format!("Bearer {}", state.token);
    let actual = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    if actual == Some(expected.as_str()) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}

fn engine_error(error: anyhow::Error) -> ApiError {
    tracing::error!("sync request failed: {error:#}");
    ApiError::bad_request(error.to_string())
}

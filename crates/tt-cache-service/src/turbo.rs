//! Turborepo's remote cache protocol, version 8: <https://turborepo.com/docs/openapi>.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tokio::time::Instant;
use tt_cache_model::{ObjectName, TurboHash};

use crate::{
    Shared,
    door::{self, authorized, failed, json, missing, object},
};

pub(crate) fn door(shared: Arc<Shared>) -> Router {
    let token = shared.settings.turbo_token.clone();
    Router::new()
        .route("/v8/artifacts/status", get(async || json(StatusCode::OK, r#"{"status":"enabled"}"#)))
        .route("/v8/artifacts/events", post(async || json(StatusCode::OK, "{}")))
        .route("/v8/artifacts/{hash}", get(download).head(exists).put(upload))
        .fallback(async || json(StatusCode::NOT_FOUND, "{}"))
        .layer(middleware::from_fn_with_state(token, authorized))
        .with_state(shared)
}

async fn download(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    let (Ok(hash), started) = (TurboHash::parse(&hash), Instant::now()) else { return missing() };
    let name = ObjectName::turbo(&hash);
    match shared.settings.patience.for_answer(shared.get(&name)).await {
        Some(Ok(Some(found))) => door::passed_on(shared, name, found, Some(started)),
        Some(Ok(None)) => missing(),
        Some(Err(_)) => failed(),
        // Turborepo handles a miss quickly and an error slowly
        None => {
            shared.gave_up(&name);
            missing()
        }
    }
}

async fn exists(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    let Ok(hash) = TurboHash::parse(&hash) else { return StatusCode::NOT_FOUND.into_response() };
    let name = ObjectName::turbo(&hash);
    match shared.settings.patience.for_answer(shared.exists(&name)).await {
        Some(Ok(Some(size))) => object(size, Body::empty()),
        Some(Ok(None)) => StatusCode::NOT_FOUND.into_response(),
        Some(Err(_)) => failed(),
        None => {
            shared.gave_up(&name);
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

async fn upload(State(shared): State<Arc<Shared>>, Path(hash): Path<String>, body: Body) -> Response {
    let Ok(hash) = TurboHash::parse(&hash) else { return missing() };
    match door::upload(&shared, &ObjectName::turbo(&hash), body).await {
        StatusCode::OK => json(StatusCode::OK, r#"{"urls":[]}"#),
        refused => json(refused, "{}"),
    }
}

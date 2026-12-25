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
use tt_cache_model::{ObjectName, TurboHash};
use tt_cache_storage::StorageError;

use crate::{
    Shared,
    door::{self, authorized, failed, json, missing, object},
    spool::{SpoolError, Spooled},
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
    match TurboHash::parse(&hash) {
        Ok(hash) => door::download(shared, ObjectName::turbo(&hash)).await,
        Err(_) => missing(),
    }
}

async fn exists(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    let Ok(hash) = TurboHash::parse(&hash) else { return StatusCode::NOT_FOUND.into_response() };
    match shared.exists(&ObjectName::turbo(&hash)).await {
        Ok(Some(size)) => object(size, Body::empty()),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(_) => failed(),
    }
}

async fn upload(State(shared): State<Arc<Shared>>, Path(hash): Path<String>, body: Body) -> Response {
    let Some(writer) = shared.settings.writer else { return json(StatusCode::FORBIDDEN, "{}") };
    let Ok(hash) = TurboHash::parse(&hash) else { return missing() };
    let name = ObjectName::turbo(&hash);
    if shared.storage_is_down() {
        return json(StatusCode::SERVICE_UNAVAILABLE, "{}");
    }
    let upload = match Spooled::receive(&shared.settings.spool_dir, shared.settings.max_upload, body.into_data_stream()).await {
        Ok(upload) => upload,
        Err(SpoolError::TooLarge) => return json(StatusCode::PAYLOAD_TOO_LARGE, "{}"),
        Err(SpoolError::Incomplete) => return json(StatusCode::BAD_REQUEST, "{}"),
        Err(SpoolError::Disk(error)) => {
            shared.broke(&name, StorageError::File(error.kind()));
            return json(StatusCode::INSUFFICIENT_STORAGE, "{}");
        }
    };
    match shared.put(&writer, &name, &upload).await {
        Ok(()) => json(StatusCode::OK, r#"{"urls":[]}"#),
        Err(_) => failed(),
    }
}

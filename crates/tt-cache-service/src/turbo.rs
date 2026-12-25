//! Turborepo's remote cache protocol, version 8: <https://turborepo.com/docs/openapi>.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State},
    http::{
        StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use tt_cache_model::{ObjectName, TurboHash};
use tt_cache_storage::StorageError;

use crate::{
    Shared,
    checked::checked,
    spool::{SpoolError, Spooled},
};

pub(crate) fn door(shared: Arc<Shared>) -> Router {
    Router::new()
        .route("/v8/artifacts/status", get(async || json(StatusCode::OK, r#"{"status":"enabled"}"#)))
        .route("/v8/artifacts/events", post(async || json(StatusCode::OK, "{}")))
        .route("/v8/artifacts/{hash}", get(download).head(exists).put(upload))
        .fallback(async || json(StatusCode::NOT_FOUND, "{}"))
        .layer(middleware::from_fn_with_state(shared.clone(), authorized))
        .with_state(shared)
}

async fn authorized(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    let shown = request.headers().get(AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if shown.is_some_and(|token| shared.settings.token.matches(token)) { next.run(request).await } else { json(StatusCode::UNAUTHORIZED, "{}") }
}

async fn download(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    let Ok(hash) = TurboHash::parse(&hash) else { return json(StatusCode::NOT_FOUND, "{}") };
    let name = ObjectName::turbo(&hash);
    match shared.get(&name).await {
        Ok(Some(found)) => {
            let size = found.stored.size;
            artifact(size, Body::from_stream(checked(shared, name, found)))
        }
        Ok(None) => json(StatusCode::NOT_FOUND, "{}"),
        Err(error) => failed(&error),
    }
}

async fn exists(State(shared): State<Arc<Shared>>, Path(hash): Path<String>) -> Response {
    let Ok(hash) = TurboHash::parse(&hash) else { return StatusCode::NOT_FOUND.into_response() };
    match shared.exists(&ObjectName::turbo(&hash)).await {
        Ok(Some(size)) => artifact(size, Body::empty()),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(error) => failed(&error),
    }
}

async fn upload(State(shared): State<Arc<Shared>>, Path(hash): Path<String>, body: Body) -> Response {
    let Some(writer) = shared.settings.writer else { return json(StatusCode::FORBIDDEN, "{}") };
    let Ok(hash) = TurboHash::parse(&hash) else { return json(StatusCode::NOT_FOUND, "{}") };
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
        Err(error) => failed(&error),
    }
}

fn artifact(size: u64, body: Body) -> Response {
    ([(CONTENT_TYPE, "application/octet-stream".to_owned()), (CONTENT_LENGTH, size.to_string())], body).into_response()
}

fn failed(_: &StorageError) -> Response {
    json(StatusCode::BAD_GATEWAY, "{}")
}

fn json(status: StatusCode, body: &'static str) -> Response {
    (status, [(CONTENT_TYPE, "application/json")], body).into_response()
}

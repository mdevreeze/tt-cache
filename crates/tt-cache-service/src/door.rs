//! What the doors have in common: who gets in, and how an object leaves or arrives.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Request, State},
    http::{
        StatusCode,
        header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use tokio::time::Instant;
use tt_cache_model::{ObjectName, Secret};
use tt_cache_storage::{Found, StorageError};

use crate::{
    Shared,
    checked::checked,
    spool::{SpoolError, Spooled},
};

/// Middleware: only a caller that shows `token` gets in.
pub(crate) async fn authorized(State(token): State<Secret>, request: Request, next: Next) -> Response {
    let shown = request.headers().get(AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if shown.is_some_and(|shown| token.matches(shown)) { next.run(request).await } else { json(StatusCode::UNAUTHORIZED, "{}") }
}

pub(crate) async fn download(shared: Arc<Shared>, name: ObjectName) -> Response {
    match shared.get(&name).await {
        Ok(Some(found)) => passed_on(shared, name, found, None),
        Ok(None) => missing(),
        Err(_) => failed(),
    }
}

/// `limited` has the time when the request came, for a download with a time limit.
pub(crate) fn passed_on(shared: Arc<Shared>, name: ObjectName, found: Found, limited: Option<Instant>) -> Response {
    object(found.stored.size, Body::from_stream(checked(shared, name, found, limited)))
}

/// OK only when the storage has all of it.
pub(crate) async fn upload(shared: &Shared, name: &ObjectName, body: Body) -> StatusCode {
    let Some(writer) = shared.settings.writer else { return StatusCode::FORBIDDEN };
    if shared.storage_is_down() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let upload = match Spooled::receive(&shared.settings.spool_dir, shared.settings.max_upload, body.into_data_stream()).await {
        Ok(upload) => upload,
        Err(SpoolError::TooLarge) => return StatusCode::PAYLOAD_TOO_LARGE,
        Err(SpoolError::Incomplete) => return StatusCode::BAD_REQUEST,
        Err(SpoolError::Disk(error)) => {
            shared.broke(name, StorageError::File(error.kind()));
            return StatusCode::INSUFFICIENT_STORAGE;
        }
    };
    shared.put(&writer, name, &upload).await.map_or(StatusCode::BAD_GATEWAY, |()| StatusCode::OK)
}

pub(crate) fn object(size: u64, body: Body) -> Response {
    ([(CONTENT_TYPE, "application/octet-stream".to_owned()), (CONTENT_LENGTH, size.to_string())], body).into_response()
}

pub(crate) fn missing() -> Response {
    json(StatusCode::NOT_FOUND, "{}")
}

pub(crate) fn failed() -> Response {
    json(StatusCode::BAD_GATEWAY, "{}")
}

pub(crate) fn json(status: StatusCode, body: &'static str) -> Response {
    (status, [(CONTENT_TYPE, "application/json")], body).into_response()
}

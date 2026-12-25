//! What the doors have in common: who gets in, and how an object leaves.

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
use tt_cache_model::{ObjectName, Secret};

use crate::{Shared, checked::checked};

/// Middleware: only a caller that shows `token` gets in.
pub(crate) async fn authorized(State(token): State<Secret>, request: Request, next: Next) -> Response {
    let shown = request.headers().get(AUTHORIZATION).and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if shown.is_some_and(|shown| token.matches(shown)) { next.run(request).await } else { json(StatusCode::UNAUTHORIZED, "{}") }
}

pub(crate) async fn download(shared: Arc<Shared>, name: ObjectName) -> Response {
    match shared.get(&name).await {
        Ok(Some(found)) => {
            let size = found.stored.size;
            object(size, Body::from_stream(checked(shared, name, found)))
        }
        Ok(None) => missing(),
        Err(_) => failed(),
    }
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

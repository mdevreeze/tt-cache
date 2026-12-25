//! sccache's Rust compiles, in the part of WebDAV that sccache 0.21 speaks: `GET` and `PUT` of `/sccache/a/b/c/<key>`, where `abc` starts the key.
//!
//! The token is for the sccache server of this run. It is never in the environment of a build, whose code could otherwise write what others use.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::Response,
    routing::{get, put},
};
use tt_cache_model::{Digest, ObjectName};

use crate::{
    Shared,
    door::{self, authorized, json, missing},
};

/// sccache writes this once when it starts, to see whether it may.
const MAY_I_WRITE: &str = "/.sccache_check";

pub(crate) fn door(shared: Arc<Shared>) -> Router {
    let token = shared.settings.sccache_token.clone();
    Router::new()
        .route("/{a}/{b}/{c}/{key}", get(download).put(upload))
        .route(MAY_I_WRITE, put(may_write).get(async || missing()))
        .fallback(async || json(StatusCode::NOT_FOUND, "{}"))
        .layer(middleware::from_fn_with_state(token, authorized))
        .with_state(shared)
}

type Place = (String, String, String, String);

fn name((a, b, c, key): &Place) -> Option<ObjectName> {
    let digest = Digest::parse(key)?;
    key.starts_with(&format!("{a}{b}{c}")).then(|| ObjectName::sccache(&digest))
}

async fn download(State(shared): State<Arc<Shared>>, Path(place): Path<Place>) -> Response {
    match name(&place) {
        Some(name) => door::download(shared, name).await,
        None => missing(),
    }
}

async fn upload(State(shared): State<Arc<Shared>>, Path(place): Path<Place>, body: Body) -> Response {
    match name(&place) {
        Some(name) => json(door::upload(&shared, &name, body).await, "{}"),
        None => missing(),
    }
}

async fn may_write(State(shared): State<Arc<Shared>>) -> Response {
    json(if shared.settings.writer.is_some() { StatusCode::OK } else { StatusCode::FORBIDDEN }, "{}")
}

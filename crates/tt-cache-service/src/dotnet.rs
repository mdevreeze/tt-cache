//! The .NET compile cache: `GET /dotnet/<key>`, for the MSBuild task in `tt-dotnet`.
//!
//! It only reads. Build processes run the code of the projects they build, so none of them may write what other builds use: `tt-cache dotnet
//! save` uploads the new entries after the build.

use std::sync::Arc;

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    routing::get,
};
use tt_cache_model::{Digest, ObjectName};

use crate::{
    Shared,
    door::{authorized, download, json, missing},
};

pub(crate) fn door(shared: Arc<Shared>) -> Router {
    let token = shared.settings.dotnet_token.clone();
    let entry = async |State(shared): State<Arc<Shared>>, Path(key): Path<String>| match Digest::parse(&key) {
        Some(key) => download(shared, ObjectName::dotnet(&key)).await,
        None => missing(),
    };
    Router::new()
        .route("/{key}", get(entry))
        .fallback(async || json(StatusCode::NOT_FOUND, "{}"))
        .layer(middleware::from_fn_with_state(token, authorized))
        .with_state(shared)
}

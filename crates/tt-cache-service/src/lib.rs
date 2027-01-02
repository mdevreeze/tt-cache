//! The cache service of one run: the only holder of the storage key, with one door per tool.
//!
//! A door speaks its tool's protocol and nothing else. What all doors need lives in [`Shared`]: who may write, whether the bytes are the ones
//! that were stored, and when the storage counts as down.

mod checked;
mod door;
mod dotnet;
mod patience;
mod sccache;
mod shared;
mod spool;
mod turbo;

use std::{future::Future, io, sync::Arc};

use tokio::net::TcpListener;

pub use patience::Patience;
pub use shared::{Counts, Event, Settings, Shared};

/// Serves every door on `listener` until `stop` completes. Requests that are under way are finished first.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>, stop: impl Future<Output = ()> + Send + 'static) -> io::Result<()> {
    let doors = turbo::door(shared.clone()).nest("/dotnet", dotnet::door(shared.clone())).nest("/sccache", sccache::door(shared));
    axum::serve(listener, doors).with_graceful_shutdown(stop).await
}

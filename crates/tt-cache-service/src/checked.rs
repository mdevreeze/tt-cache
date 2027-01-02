use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use tt_cache_model::{Digest, ObjectName};
use tt_cache_storage::Found;

use crate::Shared;

/// The transfer ends short of its length, so the tool drops what it got.
#[derive(Debug)]
pub(crate) struct Cut;

impl std::fmt::Display for Cut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the stored object is damaged or did not arrive whole")
    }
}

impl std::error::Error for Cut {}

struct State {
    found: Found,
    held: Option<Bytes>,
    seen: u64,
    hash: Sha256,
    done: bool,
    /// When it started, for a download with a time limit.
    limited: Option<Instant>,
}

/// Passes an object on while it arrives, one part behind: the last part leaves only when size and checksum are right. So a tool never has a
/// whole object that is not the stored one, and nothing waits for the full download.
pub(crate) fn checked(
    shared: Arc<Shared>,
    name: ObjectName,
    found: Found,
    limited: Option<Instant>,
) -> impl Stream<Item = Result<Bytes, Cut>> + Send {
    let state = State { found, held: None, seen: 0, hash: Sha256::new(), done: false, limited };
    stream::unfold((state, shared, name), |(mut state, shared, name)| async move {
        while !state.done {
            let next = match state.limited {
                Some(started) => shared.deadline(state.found.stored.size, started).wait(state.found.body.next()).await,
                None => Some(state.found.body.next().await),
            };
            let Some(next) = next else {
                state.done = true;
                shared.gave_up(&name);
                return Some((Err(Cut), (state, shared, name)));
            };
            match next {
                Some(Ok(part)) if part.is_empty() => {}
                Some(Ok(part)) => {
                    state.seen += part.len() as u64;
                    state.hash.update(&part);
                    if let Some(ready) = state.held.replace(part) {
                        return Some((Ok(ready), (state, shared, name)));
                    }
                }
                Some(Err(error)) => {
                    state.done = true;
                    shared.broke(&name, error);
                    return Some((Err(Cut), (state, shared, name)));
                }
                None => {
                    state.done = true;
                    let digest = Digest::from_bytes(std::mem::take(&mut state.hash).finalize().into());
                    let stored = &state.found.stored;
                    if state.seen != stored.size || stored.digest.as_ref().is_some_and(|expected| *expected != digest) {
                        shared.corrupt(&name);
                        return Some((Err(Cut), (state, shared, name)));
                    }
                    if let Some(last) = state.held.take() {
                        return Some((Ok(last), (state, shared, name)));
                    }
                }
            }
        }
        None
    })
}

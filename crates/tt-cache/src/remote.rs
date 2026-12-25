use std::time::Duration;

use time::OffsetDateTime;
use tt_cache_storage::{Limits, Split, Storage, StorageError, Writer};

use crate::{access, env::Env, job::Job};

/// Why a command goes on without the shared cache.
#[derive(Debug)]
pub enum NoStorage {
    Access(String),
    Down,
    Client(StorageError),
}

impl std::fmt::Display for NoStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Access(why) => f.write_str(why),
            Self::Down => f.write_str("circuit breaker open (remote failed earlier in this job)"),
            Self::Client(error) => error.fmt(f),
        }
    }
}

/// The shared storage for one command, and the right to upload or why there is none.
pub fn open(env: &Env, job: &Job) -> Result<(Storage, Result<Writer, String>), NoStorage> {
    let (target, credential, writer) = access::for_one_command(env, OffsetDateTime::now_utc()).map_err(NoStorage::Access)?;
    if job.storage_is_down() {
        return Err(NoStorage::Down);
    }
    let seconds = |name, default: u64| Duration::from_secs(env.number(name, default).max(1));
    let (idle, split) = (seconds("TT_CACHE_SPEED_TIME", 8), Split::default());
    let limits = Limits {
        connect: seconds("TT_CACHE_CONNECT_TIMEOUT", 5),
        idle,
        least: env.number("TT_CACHE_SPEED_LIMIT", 100 << 10) * idle.as_secs(),
        split: Split {
            from_bytes: env.number("TT_CACHE_PAR_THRESHOLD", split.from_bytes),
            connections: env.number("TT_CACHE_PAR_PARTS", split.connections),
        },
        ..Limits::default()
    };
    Ok((Storage::remote(target, credential, limits).map_err(NoStorage::Client)?, writer))
}

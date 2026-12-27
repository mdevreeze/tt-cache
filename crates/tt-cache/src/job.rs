//! The private folder that the caches of one job share, and the outage marker in it. The scripts read and write the same marker.

use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::env::Env;

pub struct Job {
    pub dir: PathBuf,
    ttl: u64,
}

impl Job {
    /// `None` when there is no such folder of this user's own: `/tmp` is shared.
    pub fn open(env: &Env) -> Option<Self> {
        let user = rustix::process::geteuid().as_raw();
        let dir = env
            .path("TT_CACHE_JOB_DIR")
            .or_else(|| Some(env.path("RUNNER_TEMP")?.join("tt-cache")))
            .unwrap_or_else(|| env.path("TMPDIR").unwrap_or_else(|| "/tmp".into()).join(format!("tt-cache-{user}")));
        if !dir.is_dir() {
            DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
        }
        (fs::metadata(&dir).ok()?.uid() == user).then(|| Self { dir, ttl: env.number("TT_CACHE_BREAKER_TTL", 600) })
    }

    pub fn storage_is_down(&self) -> bool {
        let since = fs::read_to_string(self.marker()).ok().and_then(|text| text.trim().parse::<u64>().ok());
        since.is_some_and(|since| now().saturating_sub(since) < self.ttl)
    }

    pub fn mark_storage_down(&self) {
        let _ = fs::write(self.marker(), format!("{}\n", now()));
    }

    fn marker(&self) -> PathBuf {
        self.dir.join("remote-down")
    }
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_marker_expires() {
        let dir = tempfile::tempdir().unwrap();
        let job = Job::open(&Env::of(&[("TT_CACHE_JOB_DIR", dir.path().join("job").to_str().unwrap())])).unwrap();
        assert!(!job.storage_is_down());
        job.mark_storage_down();
        assert!(job.storage_is_down());
        fs::write(job.marker(), format!("{}\n", now() - 601)).unwrap();
        assert!(!job.storage_is_down());
        fs::write(job.marker(), "junk").unwrap();
        assert!(!job.storage_is_down());
    }
}

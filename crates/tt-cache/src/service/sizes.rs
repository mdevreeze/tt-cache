//! Turborepo has one time limit for all downloads of a run and one for all uploads. A short one is right for a lookup and wrong for an
//! artifact of 600 MB, so both follow from the largest artifact that this run will fetch.

use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{StreamExt, stream};
use reqwest::{Client, StatusCode, header::CONTENT_LENGTH};
use tt_cache_model::TurboHash;

use super::say;
use crate::env::Env;

/// Seconds, plus the time the largest artifact takes at the slowest speed that is still worth it.
pub struct TimeLimits {
    bytes_per_second: u64,
    max: u64,
    upload_hint: u64,
    fixed_download: Option<String>,
    fixed_upload: Option<String>,
}

impl TimeLimits {
    pub fn new(env: &Env) -> Self {
        Self {
            bytes_per_second: env.number("TT_CACHE_REMOTE_MIN_BPS", 4 << 20).max(1),
            max: env.number("TT_CACHE_REMOTE_MAX_TIMEOUT", 600),
            upload_hint: env.number("TT_CACHE_REMOTE_UPLOAD_SIZE_HINT", 1 << 30),
            fixed_download: env.owned("TT_CACHE_REMOTE_CACHE_TIMEOUT"),
            fixed_upload: env.owned("TT_CACHE_REMOTE_CACHE_UPLOAD_TIMEOUT"),
        }
    }

    pub fn download(&self, largest: u64) -> String {
        self.fixed_download.clone().unwrap_or_else(|| self.transfer(3, largest))
    }

    /// What will be uploaded is not known yet: at least the size that the settings expect.
    pub fn upload(&self, largest: u64) -> String {
        self.fixed_upload.clone().unwrap_or_else(|| self.transfer(15, largest.max(self.upload_hint)))
    }

    fn transfer(&self, base: u64, bytes: u64) -> String {
        (base + bytes / self.bytes_per_second).min(self.max).max(base).to_string()
    }
}

/// Looks up every planned task in the running service, all within one deadline. Whatever goes wrong, the limits from `start` stay.
pub async fn sizes(env: &Env, file: &Path) {
    let (Some(api), Some(token), Ok(list)) = (env.get("TURBO_API"), env.get("TURBO_TOKEN"), fs::read_to_string(file)) else { return };
    let hashes: Vec<_> = list.lines().filter_map(|line| TurboHash::parse(line.trim()).ok()).collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let budget = Duration::from_secs(env.number("TT_CACHE_SIZE_BUDGET", 5));
    let left = env
        .get("TT_CACHE_SIZE_DEADLINE_MS")
        .and_then(|end| end.parse().ok())
        .map_or(budget, |end| Duration::from_millis(end).saturating_sub(now));

    let Ok(client) = Client::builder().no_proxy().build() else { return };
    let size = async |hash: &TurboHash| {
        let answer = client.head(format!("{api}/v8/artifacts/{hash}")).bearer_auth(token).send().await.ok()?;
        (answer.status() == StatusCode::OK).then(|| answer.headers().get(CONTENT_LENGTH)?.to_str().ok()?.parse::<u64>().ok())?
    };
    let lookups = stream::iter(&hashes).map(size).buffer_unordered(16).filter_map(async |size| size).collect::<Vec<_>>();
    let Ok(found) = tokio::time::timeout(left, lookups).await else {
        say("sizes: deadline reached, the default time limits stay");
        return;
    };
    let largest = found.iter().copied().max().unwrap_or(0);
    let limits = TimeLimits::new(env);
    println!("export TURBO_REMOTE_CACHE_TIMEOUT={}", limits.download(largest));
    println!("export TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT={}", limits.upload(largest));
    say(&format!("sizes: {} planned, {} remote hits, largest {largest} bytes", hashes.len(), found.len()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_follow_the_largest_artifact() {
        let limits = TimeLimits::new(&Env::of(&[]));
        assert_eq!((limits.download(0), limits.download(670 << 20)), ("3".into(), "170".into()));
        assert_eq!((limits.upload(0), limits.upload(2 << 30)), ("271".into(), "527".into()));
        assert_eq!(limits.download(u64::MAX), "600");
        let fixed = TimeLimits::new(&Env::of(&[("TT_CACHE_REMOTE_CACHE_TIMEOUT", "9"), ("TT_CACHE_REMOTE_MIN_BPS", "0")]));
        assert_eq!(fixed.download(1 << 30), "9");
    }
}

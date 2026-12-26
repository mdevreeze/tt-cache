//! Turborepo has one time limit for all downloads of a run and one for all uploads. A short one is right for a lookup and wrong for an
//! artifact of 600 MB, so both follow from the largest artifact that this run will fetch.

use std::time::Duration;

use futures_util::{StreamExt, stream};
use reqwest::{Client, StatusCode, header::CONTENT_LENGTH};
use tt_cache_model::TurboHash;

use tt_cache_run::Change;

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

/// New limits. Whatever goes wrong, there are none, and those from `start` stay.
#[derive(Default)]
pub struct Sizes {
    pub said: String,
    pub changes: Vec<Change>,
}

/// Looks up every planned task in the running service, all together for at most `limit`.
pub async fn sizes(env: &Env, hashes: &[String], limit: Duration) -> Sizes {
    let (Some(api), Some(token)) = (env.get("TURBO_API"), env.get("TURBO_TOKEN")) else {
        return Sizes::default();
    };
    let hashes: Vec<_> = hashes.iter().filter_map(|hash| TurboHash::parse(hash.trim()).ok()).collect();
    let Ok(client) = Client::builder().no_proxy().build() else { return Sizes::default() };
    let size = async |hash: &TurboHash| {
        let answer = client.head(format!("{api}/v8/artifacts/{hash}")).bearer_auth(token).send().await.ok()?;
        (answer.status() == StatusCode::OK).then(|| answer.headers().get(CONTENT_LENGTH)?.to_str().ok()?.parse::<u64>().ok())?
    };
    let lookups = stream::iter(&hashes).map(size).buffer_unordered(16).filter_map(async |size| size).collect::<Vec<_>>();
    let Ok(found) = tokio::time::timeout(limit, lookups).await else {
        return Sizes { said: "sizes: deadline reached, the default time limits stay".to_owned(), changes: Vec::new() };
    };
    let largest = found.iter().copied().max().unwrap_or(0);
    let limits = TimeLimits::new(env);
    Sizes {
        said: format!("sizes: {} planned, {} remote hits, largest {largest} bytes", hashes.len(), found.len()),
        changes: vec![
            Change::set("TURBO_REMOTE_CACHE_TIMEOUT", limits.download(largest)),
            Change::set("TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT", limits.upload(largest)),
        ],
    }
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

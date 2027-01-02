use std::{
    future::Future,
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Duration,
};

use tokio::time::{Instant, timeout};

/// How long the service waits for an answer or a download of the storage that Turborepo asked for. Turborepo itself has one time limit for all downloads of a run,
/// and a short one is right for a lookup and wrong for an artifact of 600 MB. So that limit is long, and the short one is here, where the sizes are known.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    /// For an answer, and for what a download takes besides its bytes.
    pub answer: Duration,
    /// The slowest speed that is still worth it.
    pub bytes_per_second: u64,
    /// However large the artifact is.
    pub most: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        Self { answer: Duration::from_secs(3), bytes_per_second: 4 << 20, most: Duration::from_secs(600) }
    }
}

impl Patience {
    pub fn for_bytes(&self, bytes: u64) -> Duration {
        (self.answer + Duration::from_secs(bytes / self.bytes_per_second.max(1))).min(self.most).max(self.answer)
    }

    /// `None` when it takes too long.
    pub(crate) async fn for_answer<T>(&self, answer: impl Future<Output = T>) -> Option<T> {
        timeout(self.answer, answer).await.ok()
    }
}

/// The time limit of one download. It follows the largest artifact that arrived so far, because downloads share the connection: a small one next to a large one is
/// slow too.
pub(crate) struct Deadline<'a> {
    pub patience: &'a Patience,
    pub largest: &'a AtomicU64,
    pub started: Instant,
}

impl Deadline<'_> {
    /// `None` when it takes too long.
    pub async fn wait<T>(&self, next: impl Future<Output = T>) -> Option<T> {
        let mut next = std::pin::pin!(next);
        loop {
            let left = self.patience.for_bytes(self.largest.load(Relaxed)).saturating_sub(self.started.elapsed());
            if left.is_zero() {
                return None;
            }
            // a larger one can have come since
            if let Ok(done) = timeout(left, &mut next).await {
                return Some(done);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_follow_the_size() {
        let patience = Patience::default();
        let seconds = |bytes| patience.for_bytes(bytes).as_secs();
        assert_eq!((seconds(0), seconds(670 << 20), seconds(u64::MAX)), (3, 170, 600));
        assert_eq!(Patience { bytes_per_second: 0, most: Duration::ZERO, ..patience }.for_bytes(9).as_secs(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn a_larger_download_gives_the_others_more_time() {
        let (patience, largest) = (Patience::default(), AtomicU64::new(0));
        let wait = async |seconds| {
            let started = Instant::now();
            let deadline = Deadline { patience: &patience, largest: &largest, started };
            deadline.wait(tokio::time::sleep(Duration::from_secs(seconds))).await.is_some()
        };
        assert!(wait(2).await && !wait(4).await);
        largest.store(40 << 20, Relaxed);
        assert!(wait(12).await);
    }
}

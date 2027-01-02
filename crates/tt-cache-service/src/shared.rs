use std::{
    path::PathBuf,
    sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    time::Duration,
};

use tokio::time::Instant;
use tt_cache_model::{ObjectName, Secret};
use tt_cache_storage::{Found, Storage, StorageError, Writer};

use crate::{
    patience::{Deadline, Patience},
    spool::Spooled,
};

/// After this many failures in a row the storage counts as down for the rest of the run.
const FAILURES_UNTIL_DOWN: u32 = 2;

pub struct Settings {
    /// What a tool must show at its door. Each has its own, so that a compiler plugin cannot use what Turborepo may do.
    pub turbo_token: Secret,
    pub dotnet_token: Secret,
    pub sccache_token: Secret,
    /// `None`: every upload is refused.
    pub writer: Option<Writer>,
    /// Uploads wait here, private to this user, until they are complete.
    pub spool_dir: PathBuf,
    /// The largest upload that is accepted.
    pub max_upload: u64,
    /// Of Turborepo. The other tools have time limits of their own.
    pub patience: Patience,
}

/// Something worth a line in the log. Never holds a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Failed {
        name: String,
        error: StorageError,
    },
    /// The bytes were not the ones that were stored: the tool got a cut answer and does the work itself.
    Corrupt {
        name: String,
    },
    /// The tool does the work itself.
    TooSlow {
        name: String,
    },
    /// No more requests go to the storage in this run.
    StorageDown,
}

type Report = Box<dyn Fn(Event) + Send + Sync>;

/// What the doors share.
pub struct Shared {
    pub(crate) settings: Settings,
    storage: Storage,
    report: Report,
    failures: AtomicU32,
    counts: [AtomicU64; 4],
    /// Of the artifacts that Turborepo downloads.
    largest: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub hits: u64,
    pub misses: u64,
    pub uploads: u64,
    pub failures: u64,
}

impl Shared {
    pub fn new(settings: Settings, storage: Storage, report: impl Fn(Event) + Send + Sync + 'static) -> Self {
        Self { settings, storage, report: Box::new(report), failures: AtomicU32::new(0), counts: Default::default(), largest: AtomicU64::new(0) }
    }

    pub fn counts(&self) -> Counts {
        let [hits, misses, uploads, failures] = self.counts.each_ref().map(|c| c.load(Relaxed));
        Counts { hits, misses, uploads, failures }
    }

    pub fn storage_is_down(&self) -> bool {
        self.failures.load(Relaxed) >= FAILURES_UNTIL_DOWN
    }

    /// Asks the storage for a sign of life every `interval`, until it is down. A tool may give up on a slow request before the storage does,
    /// and then nobody notices the failure.
    pub async fn watch(&self, interval: Duration) {
        let mut failed = 0;
        while !self.storage_is_down() {
            tokio::time::sleep(interval).await;
            failed = if self.storage.probe().await.is_err() { failed + 1 } else { 0 };
            if failed == FAILURES_UNTIL_DOWN && self.failures.swap(FAILURES_UNTIL_DOWN, Relaxed) < FAILURES_UNTIL_DOWN {
                (self.report)(Event::StorageDown);
            }
        }
    }

    /// `None` is a miss. A storage that is down has nothing: tools handle a miss quickly and an error slowly.
    pub(crate) async fn get(&self, name: &ObjectName) -> Result<Option<Found>, StorageError> {
        if self.storage_is_down() {
            return Ok(None);
        }
        let found = self.noted(name, self.storage.get(name).await)?;
        self.counts[usize::from(found.is_none())].fetch_add(1, Relaxed);
        Ok(found)
    }

    pub(crate) async fn exists(&self, name: &ObjectName) -> Result<Option<u64>, StorageError> {
        if self.storage_is_down() {
            return Ok(None);
        }
        Ok(self.noted(name, self.storage.head(name).await)?.map(|stored| stored.size))
    }

    pub(crate) async fn put(&self, writer: &Writer, name: &ObjectName, upload: &Spooled) -> Result<(), StorageError> {
        self.noted(name, self.storage.put(writer, name, upload.path(), upload.stored()).await)?;
        self.counts[2].fetch_add(1, Relaxed);
        Ok(())
    }

    /// The time limit for a download of Turborepo that starts now.
    pub(crate) fn deadline(&self, size: u64, started: Instant) -> Deadline<'_> {
        self.largest.fetch_max(size, Relaxed);
        Deadline { patience: &self.settings.patience, largest: &self.largest, started }
    }

    /// Too slow for Turborepo. That alone does not make the storage count as down: the probes do.
    pub(crate) fn gave_up(&self, name: &ObjectName) {
        self.counts[3].fetch_add(1, Relaxed);
        (self.report)(Event::TooSlow { name: name.to_string() });
    }

    pub(crate) fn corrupt(&self, name: &ObjectName) {
        self.counts[3].fetch_add(1, Relaxed);
        (self.report)(Event::Corrupt { name: name.to_string() });
    }

    /// A transfer that broke after a good start: `get` could not see it.
    pub(crate) fn broke(&self, name: &ObjectName, error: StorageError) {
        let _ = self.noted::<()>(name, Err(error));
    }

    fn noted<T>(&self, name: &ObjectName, result: Result<T, StorageError>) -> Result<T, StorageError> {
        match &result {
            Ok(_) if !self.storage_is_down() => self.failures.store(0, Relaxed),
            Ok(_) => {}
            Err(error) => {
                self.counts[3].fetch_add(1, Relaxed);
                (self.report)(Event::Failed { name: name.to_string(), error: error.clone() });
                if error.is_outage() && self.failures.fetch_add(1, Relaxed) + 1 == FAILURES_UNTIL_DOWN {
                    (self.report)(Event::StorageDown);
                }
            }
        }
        result
    }
}

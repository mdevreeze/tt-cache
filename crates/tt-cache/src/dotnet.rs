//! `tt-cache dotnet save`: uploads the entries of the .NET compile cache that this run made.
//!
//! The build leaves the names of the new entries in `<run folder>/spool`. The result is written to `<run folder>/upload.json`, for the summary.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use futures_util::{StreamExt, stream};
use serde_json::json;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, ObjectName};
use tt_cache_storage::{Created, Storage, StorageError, Stored, Writer};

use crate::{env::Env, job::Job, remote, stop::stop_after};

/// Entries are small.
const AT_ONCE: usize = 8;

#[derive(Default)]
struct Counts {
    uploaded: u32,
    existed: u32,
    failed: u32,
    /// Refused by the secret scan.
    flagged: usize,
}

struct Entry {
    key: Digest,
    file: PathBuf,
}

pub async fn save(env: &Env, run: &Path, entries: &Path) {
    let spool = run.join("spool");
    if !spool.is_dir() {
        return;
    }
    match upload(env, &spool, entries).await {
        Ok(Counts { uploaded, existed, failed, flagged }) => {
            say(&format!("uploaded {uploaded}, already there {existed}, failed {failed}, refused by the secret scan {flagged}"));
            let report = json!({ "uploaded": uploaded, "existed": existed, "failed": failed, "flagged": flagged });
            let _ = fs::write(run.join("upload.json"), format!("{report}\n"));
        }
        Err(why) => say(&format!("{why}: nothing uploaded")),
    }
}

fn new_entries(spool: &Path, entries: &Path) -> Vec<Entry> {
    let names = fs::read_dir(spool).into_iter().flatten().flatten();
    let keys = names.filter_map(|name| Digest::parse(name.file_name().to_str()?));
    keys.map(|key| Entry { file: entries.join(&key.as_str()[..2]).join(format!("{key}.zip")), key }).filter(|entry| entry.file.is_file()).collect()
}

/// `Err` is why this run uploads nothing at all.
async fn upload(env: &Env, spool: &Path, entries: &Path) -> Result<Counts, String> {
    let job = Job::open(env).ok_or("no private job folder")?;
    let (storage, writer) = remote::open(env, &job).map_err(|why| why.to_string())?;
    let writer = writer.map_err(|why| format!("not a writer ({why})"))?;
    let stop = stop_after(env.number("TT_CACHE_BACKGROUND_SAVE_BUDGET", 30));

    let mut counts = Counts::default();
    let new = new_entries(spool, entries);
    if new.is_empty() {
        return Ok(counts);
    }
    let Some(clean) = stop.run_until_cancelled(scanned(env, &new)).await.flatten() else {
        say("the output secret scan did not complete");
        return Ok(Counts { flagged: new.len(), ..counts });
    };
    let (send, refused): (Vec<_>, Vec<_>) = new.into_iter().partition(|entry| clean.contains(&entry.file));
    for entry in &refused {
        say(&format!("{} holds a file that the output secret scan refuses", entry.key));
    }
    counts.flagged = refused.len();

    let mut results = stream::iter(&send).map(|entry| upload_one(&storage, &writer, &job, entry, &stop)).buffer_unordered(AT_ONCE);
    while let Some(result) = results.next().await {
        match result {
            Ok(Created::New) => counts.uploaded += 1,
            Ok(Created::AlreadyThere) => counts.existed += 1,
            Err(error) => {
                counts.failed += 1;
                say(&format!("upload failed: {error}"));
                // 429: another job is storing the same entry
                if error.is_outage() && error != StorageError::Status(429) {
                    job.mark_storage_down();
                }
            }
        }
    }
    Ok(counts)
}

async fn upload_one(storage: &Storage, writer: &Writer, job: &Job, entry: &Entry, stop: &CancellationToken) -> Result<Created, StorageError> {
    if stop.is_cancelled() || job.storage_is_down() {
        return Err(StorageError::Stopped);
    }
    let stored = Stored::of(&entry.file, stop)?;
    storage.create(writer, &ObjectName::dotnet(&entry.key), &entry.file, &stored, stop).await
}

/// The files that the secret scan of tt-gen vouches for. `None` unless it looked at every one: a scan that broke off vouches for nothing.
async fn scanned(env: &Env, new: &[Entry]) -> Option<HashSet<PathBuf>> {
    let mut scan = Command::new("python3");
    scan.arg("-I").arg(env.path("TT_CACHE_HOME")?.join("tt-gen/dncache.py")).arg("scan").args(new.iter().map(|entry| &entry.file));
    let output = scan.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output().await.ok()?;
    vouched_for(&String::from_utf8(output.stdout).ok()?, new.len())
}

fn vouched_for(answer: &str, asked: usize) -> Option<HashSet<PathBuf>> {
    let mut lines: Vec<&str> = answer.lines().collect();
    (lines.pop()? == format!("done\t{asked}")).then(|| lines.iter().filter_map(|line| Some(line.strip_prefix("ok\t")?.into())).collect())
}

fn say(text: &str) {
    eprintln!("[tt-cache] .NET compile cache: {text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scan_that_broke_off_vouches_for_nothing() {
        assert_eq!(vouched_for("ok\t/a\ndone\t2\n", 2), Some(HashSet::from(["/a".into()])));
        for broken in ["", "ok\t/a\n", "ok\t/a\ndone\t1\n", "done\t2\nok\t/a\n"] {
            assert_eq!(vouched_for(broken, 2), None, "{broken}");
        }
    }

    #[test]
    fn only_entries_that_this_run_names() {
        let dir = tempfile::tempdir().unwrap();
        let (spool, entries) = (dir.path().join("spool"), dir.path().join("entries"));
        let (named, unnamed) = ("ab".repeat(32), "cd".repeat(32));
        fs::create_dir_all(&spool).unwrap();
        for key in [&named, &unnamed] {
            fs::create_dir_all(entries.join(&key[..2])).unwrap();
            fs::write(entries.join(&key[..2]).join(format!("{key}.zip")), "x").unwrap();
        }
        for name in [named.as_str(), "../x", "README", &"ef".repeat(32)] {
            let _ = fs::write(spool.join(name), "");
        }
        let found: Vec<_> = new_entries(&spool, &entries).into_iter().map(|entry| entry.key.to_string()).collect();
        assert_eq!(found, [named]);
    }
}

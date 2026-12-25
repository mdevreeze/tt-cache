//! `tt-cache layers`: restores and saves the layer cache of a Docker build.
//!
//! BuildKit can keep its cache in Azure or S3 itself, but not with a key that ends (a SAS) on Azure, and not under the rules here for who may
//! write. So it reads and writes a folder (`type=local`), and this command moves that folder.

use std::{path::Path, process::Stdio, time::Duration};

use tokio::{process::Command, time::timeout};
use tt_cache_layers::{NotRestored, NotSaved, Room, cache_name, restore, save};
use tt_cache_model::LayersName;
use tt_cache_storage::StorageError;

use crate::{env::Env, job::Job, remote, stop::stop_after};

/// False when the command line is wrong.
pub async fn run(action: &str, args: &[String]) -> bool {
    let env = Env::read();
    match (action, args) {
        ("key", [image, base, words @ ..]) => {
            // a script takes no output for "no cache"
            match key(&env, image, base, words).await {
                Ok(name) => println!("{name}"),
                Err(why) => say(&format!("{why}: no cache")),
            }
            true
        }
        ("restore" | "save", [name, layout]) => {
            match LayersName::parse(name) {
                Ok(name) => {
                    let result =
                        if action == "restore" { restored(&env, &name, layout.as_ref()).await } else { saved(&env, &name, layout.as_ref()).await };
                    say(&format!("{action} {name}: {}", result.unwrap_or_else(|why| why)));
                }
                Err(why) => say(&format!("{action}: {why}")),
            }
            true
        }
        _ => false,
    }
}

async fn key(env: &Env, image: &str, base: &str, words: &[String]) -> Result<LayersName, String> {
    let mut inspect = Command::new("docker");
    inspect.args(["buildx", "imagetools", "inspect", base, "--format", "{{json .Image}}"]).stderr(Stdio::null()).kill_on_drop(true);
    let answer = timeout(Duration::from_secs(60), inspect.output()).await.ok().and_then(Result::ok).filter(|answer| answer.status.success());
    let answer = answer.ok_or("cannot inspect the base image")?;
    let salt = env.get("TT_CACHE_SALT").unwrap_or_default();
    cache_name(image, &String::from_utf8_lossy(&answer.stdout), words, salt)
        .ok_or_else(|| "bad image name, or a base image without layers".to_owned())
}

async fn restored(env: &Env, name: &LayersName, layout: &Path) -> Result<String, String> {
    let job = Job::open(env).ok_or("no private job folder: skipped")?;
    let (storage, _) = remote::open(env, &job).map_err(|why| format!("{why}: skipped"))?;
    let room = Room { max_bytes: max_bytes(env), reserve: env.number("TT_CACHE_BUILDKIT_DISK_RESERVE", 8 << 30) };
    let stop = stop_after(env.number("TT_CACHE_BUILDKIT_RESTORE_BUDGET", 300));
    match restore(&storage, name, layout, room, &stop).await {
        Ok(done) => Ok(format!("hit: {} blobs, {} MiB", done.blobs, mib(done.bytes))),
        Err(why) => {
            if let NotRestored::Download(error) = &why {
                note_outage(&job, error);
            }
            Err(why.to_string())
        }
    }
}

async fn saved(env: &Env, name: &LayersName, layout: &Path) -> Result<String, String> {
    let job = Job::open(env).ok_or("no private job folder: skipped")?;
    let (storage, writer) = remote::open(env, &job).map_err(|why| format!("{why}: skipped"))?;
    let writer = writer.map_err(|why| format!("not a writer ({why}): skipped"))?;
    let stop = stop_after(env.number("TT_CACHE_BUILDKIT_SAVE_BUDGET", 600));
    match save(&storage, &writer, name, layout, max_bytes(env), &stop).await {
        Ok(done) => {
            Ok(format!("saved: {}/{} blobs uploaded ({} of {} MiB)", done.uploaded_blobs, done.blobs, mib(done.uploaded_bytes), mib(done.bytes)))
        }
        Err(why) => {
            if let NotSaved::Upload(error) = &why {
                note_outage(&job, error);
            }
            Err(why.to_string())
        }
    }
}

fn max_bytes(env: &Env) -> u64 {
    env.number("TT_CACHE_BUILDKIT_MAX_BYTES", 20 << 30)
}

fn note_outage(job: &Job, error: &StorageError) {
    // 429: another job is storing the same layer
    if error.is_outage() && *error != StorageError::Status(429) {
        job.mark_storage_down();
    }
}

fn mib(bytes: u64) -> u64 {
    bytes >> 20
}

fn say(text: &str) {
    eprintln!("[tt-cache] layers {text}");
}

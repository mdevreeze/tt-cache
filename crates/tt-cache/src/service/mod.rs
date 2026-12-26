//! The cache service as a process of its own, which outlives the command that starts it.
//!
//! `start` has the settings for the tools. [`storage_is_down`] says, before each Turborepo run, whether the storage went down since. `sizes`
//! fits Turborepo's time limits to what this run will download. `stop` ends the service.

mod process;
mod serve;
mod sizes;

use std::{
    io::Write,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, Stdio},
};

pub use serve::serve;
pub use sizes::sizes;
use tt_cache_run::Change;

use crate::{env::Env, job::Job};
use process::Service;

/// What the service process tells the one that started it, one per line: `say <text>`, and once it runs `ready <name>=<value>`.
const SAY: &str = "say ";
const READY: &str = "ready ";

/// The only variables the service process gets the usual way. Its settings and credentials arrive on its standard input.
const NETWORK: [&str; 10] =
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR"];

/// Without `changes` the service did not start, and `said` has the reason.
#[derive(Default)]
pub struct Started {
    pub said: Vec<String>,
    pub changes: Vec<Change>,
}

/// Blocks until the service answers or gives up.
pub fn start(env: &Env) -> Started {
    let mut started = try_start(env).unwrap_or_else(|why| Started { said: vec![format!("{why}; remote cache disabled")], changes: Vec::new() });
    started.said.iter_mut().for_each(|text| text.insert_str(0, "tt-cache service: "));
    started
}

fn try_start(env: &Env) -> Result<Started, String> {
    let program = std::env::current_exe().map_err(|e| e.to_string())?;
    // a lock or a pipe of the caller must not stay open for as long as the service lives
    close_fds::set_fds_cloexec(3, &[]);
    let mut child = Command::new(program)
        .args(["service", "serve"])
        .env_clear()
        .envs(NETWORK.iter().filter_map(|name| Some((name, std::env::var_os(name)?))))
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start: {}", e.kind()))?;
    child.stdin.take().ok_or("no pipe")?.write_all(env.to_json().as_bytes()).map_err(|e| format!("cannot start: {}", e.kind()))?;
    let output = std::io::read_to_string(child.stdout.take().ok_or("no pipe")?).map_err(|e| format!("cannot start: {}", e.kind()))?;
    let mut started = Started::default();
    for line in output.lines() {
        if let Some(text) = line.strip_prefix(SAY) {
            started.said.push(text.to_owned());
        } else if let Some((name, value)) = line.strip_prefix(READY).and_then(|export| export.split_once('=')) {
            started.changes.push(Change::set(name, value));
        }
    }
    if !started.changes.is_empty() {
        started.changes.push(Change::set("TT_CACHE_TURBO_NAME", Service::of(child.id())));
    }
    Ok(started)
}

/// Turborepo's settings are fixed when it starts, so ask before every start.
pub fn storage_is_down(env: &Env) -> bool {
    Job::open(env).is_some_and(|job| job.storage_is_down())
}

/// Returns what it did.
pub fn stop(env: &Env) -> String {
    let Some(service) = env.get("TT_CACHE_TURBO_NAME").and_then(Service::parse) else {
        return "nothing to stop".to_owned();
    };
    service.stop();
    if let Some(job) = Job::open(env) {
        let log = service.log(&job);
        if let Some(copy) = env.get("TT_CACHE_SIDECAR_LOG") {
            let _ = std::fs::copy(&log, Path::new(copy));
        }
        let _ = std::fs::remove_file(log);
    }
    format!("stopped {service}")
}

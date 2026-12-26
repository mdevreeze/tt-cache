//! The cache service as a process of its own, which outlives the command that starts it.
//!
//! `start` prints shell exports for the tools. `env` says, before each Turborepo run, whether the storage went down since. `sizes` fits
//! Turborepo's time limits to what this run will download. `stop` ends the service.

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

use crate::{env::Env, job::Job, shell::quoted};
use process::Service;

/// What the service process tells the one that started it, one per line: `say <text>`, and once it runs `ready <name>=<value>`.
const SAY: &str = "say ";
const READY: &str = "ready ";

/// The only variables the service process gets the usual way. Its settings and credentials arrive on its standard input.
const NETWORK: [&str; 10] =
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR"];

fn say(text: &str) {
    eprintln!("tt-cache service: {text}");
}

pub fn start(env: &Env) {
    if let Err(why) = try_start(env) {
        say(&format!("{why}; remote cache disabled"));
    }
}

fn try_start(env: &Env) -> Result<(), String> {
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
    let mut is_ready = false;
    for line in output.lines() {
        if let Some(text) = line.strip_prefix(SAY) {
            say(text);
        } else if let Some((name, value)) = line.strip_prefix(READY).and_then(|export| export.split_once('=')) {
            println!("export {name}={}", quoted(value));
            is_ready = true;
        }
    }
    if is_ready {
        println!("export TT_CACHE_TURBO_NAME={}", Service::of(child.id()));
    }
    Ok(())
}

/// Turborepo's settings are fixed when it starts, so this runs before every start.
pub fn env(env: &Env) {
    if Job::open(env).is_some_and(|job| job.storage_is_down()) {
        println!("export TURBO_CACHE=local:rw");
    }
}

pub fn stop(env: &Env) {
    let Some(service) = env.get("TT_CACHE_TURBO_NAME").and_then(Service::parse) else {
        println!("tt-cache service: nothing to stop");
        return;
    };
    service.stop();
    if let Some(job) = Job::open(env) {
        let log = service.log(&job);
        if let Some(copy) = env.get("TT_CACHE_SIDECAR_LOG") {
            let _ = std::fs::copy(&log, Path::new(copy));
        }
        let _ = std::fs::remove_file(log);
    }
    println!("tt-cache service: stopped {service}");
}

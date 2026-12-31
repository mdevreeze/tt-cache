//! The sccache server of one run, for Rust compiles.
//!
//! Only the server gets the address and the token of the cache service: a build asks the server through a socket and
//! cannot upload what it likes. A server that somebody else started is never used or stopped.

use std::{
    ffi::OsStr,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use tokio::{process::Command, time::timeout};

use tt_cache_run::Change;

use crate::{env::Env, job::now};

const VERSION: &str = "0.21.0";
const SOCKET_DIR: &str = "tt-sccache.";

/// The user's own settings that count for our server. Others name a storage or a server of their own.
const KEPT: [&str; 6] = ["SCCACHE_DIR", "SCCACHE_CACHE_SIZE", "SCCACHE_CONF", "SCCACHE_DIRECT", "SCCACHE_LOG", "SCCACHE_ERROR_LOG"];
/// The service is on this computer.
const PROXIES: [&str; 6] = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "HTTPS_PROXY", "https_proxy"];
/// A client that finds its server gone starts one without the shared cache, so ours outlives the longest build. It ends by itself only when
/// the run was killed.
const IDLE_SECONDS: &str = "7200";

/// Returns what the build must have in its environment, and takes the settings of the service out of it.
pub async fn start(env: &Env) -> Vec<Change> {
    stop(env).await;
    let started = try_start(env).await.unwrap_or_else(|why| {
        say(&format!("{why} -> not using sccache"));
        let wrapper = (env.get("RUSTC_WRAPPER") == Some("sccache")).then_some("RUSTC_WRAPPER");
        ["TT_CACHE_SCCACHE_DIR", "SCCACHE_SERVER_UDS"].into_iter().chain(wrapper).map(Change::unset).collect()
    });
    ["TT_CACHE_SCCACHE_REMOTE", "TT_CACHE_SCCACHE_TOKEN", "TT_CACHE_SCCACHE_WRITER"].map(Change::unset).into_iter().chain(started).collect()
}

/// Waits for uploads that are under way.
pub async fn stop(env: &Env) {
    if let Some(server) = running(env) {
        let _ = succeeds(server.command(None).arg("--stop-server"), Duration::from_secs(12)).await;
    }
    if let Some(dir) = env.path("TT_CACHE_SCCACHE_DIR").filter(|dir| is_ours(dir)) {
        let _ = fs::remove_dir_all(dir);
    }
}

/// What the server of this run did, as JSON. `None` when it does not answer.
pub async fn stats(env: &Env) -> Option<String> {
    output(running(env)?.command(None).args(["--show-stats", "--stats-format=json"]), Duration::from_secs(5)).await
}

/// The server that an earlier `start` of this user left in the environment.
fn running(env: &Env) -> Option<Server> {
    let dir = env.path("TT_CACHE_SCCACHE_DIR").filter(|dir| is_ours(dir))?;
    Some(Server { program: env.path("TT_CACHE_SCCACHE_BIN")?, socket: dir.join("s") })
}

fn say(text: &str) {
    eprintln!("sccache: {text}");
}

/// Made by an earlier `start` of this user, and not a link to something else.
fn is_ours(dir: &Path) -> bool {
    let named = dir.file_name().and_then(OsStr::to_str).is_some_and(|name| name.starts_with(SOCKET_DIR));
    named && fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw())
}

/// The caches of a run share one deadline for their start.
struct Budget(Option<u64>);

impl Budget {
    fn at_most(&self, seconds: u64) -> Duration {
        Duration::from_secs(self.0.map_or(seconds, |end| end.saturating_sub(now()).clamp(1, seconds)))
    }

    fn is_spent(&self) -> bool {
        self.0.is_some_and(|end| end <= now())
    }
}

/// The door of the cache service.
struct Remote<'a> {
    url: &'a str,
    token: &'a str,
    writes: bool,
}

struct Server {
    program: PathBuf,
    socket: PathBuf,
}

impl Server {
    fn command(&self, remote: Option<&Remote<'_>>) -> Command {
        let mut command = Command::new(&self.program);
        for (name, _) in std::env::vars_os() {
            let Some(name) = name.to_str() else { continue };
            let foreign = name.starts_with("SCCACHE_") && !KEPT.contains(&name);
            if foreign || name.starts_with("TT_CACHE_STORAGE_") || name == "TT_CACHE_SCCACHE_TOKEN" {
                command.env_remove(name);
            }
        }
        command.env("SCCACHE_SERVER_UDS", &self.socket);
        if let Some(remote) = remote {
            PROXIES.iter().for_each(|name| {
                command.env_remove(name);
            });
            command
                .env("SCCACHE_WEBDAV_ENDPOINT", remote.url)
                .env("SCCACHE_WEBDAV_TOKEN", remote.token)
                .env("SCCACHE_WEBDAV_RW_MODE", if remote.writes { "READ_WRITE" } else { "READ_ONLY" })
                .env("SCCACHE_WEBDAV_DISABLE_CREATE_DIR", "true")
                .env("SCCACHE_IDLE_TIMEOUT", IDLE_SECONDS);
        }
        command
    }

    async fn start(&self, remote: Option<&Remote<'_>>, budget: &Budget) -> bool {
        succeeds(self.command(remote).arg("--start-server"), budget.at_most(20)).await
    }

    /// sccache starts without a storage that it cannot use, and does not say so.
    async fn has_remote(&self, budget: &Budget) -> bool {
        output(self.command(None).arg("--show-stats"), budget.at_most(10)).await.is_some_and(|text| text.to_lowercase().contains("webdav"))
    }
}

/// `Err` says why there is no server.
async fn try_start(env: &Env) -> Result<Vec<Change>, String> {
    let budget = Budget(env.get("TT_CACHE_DEADLINE").and_then(|end| end.parse().ok()));
    if budget.is_spent() {
        return Err("no time left to start".to_owned());
    }
    let home = env.path("TT_CACHE_HOME").ok_or("TT_CACHE_HOME is not set, call it as bin/tt-cache")?;
    let wrapper = home.join("tt-cache/sccache-wrap");
    let path = env.get("PATH").unwrap_or_default();
    let path: Vec<PathBuf> = std::env::split_paths(path).filter(|dir| *dir != wrapper).collect();
    let program = program(env, &path, &home, &budget).await?;

    // a lock or a pipe of the caller must not stay open for as long as the server lives
    close_fds::set_fds_cloexec(3, &[]);
    // not in the job folder: the path of a socket has at most 107 bytes
    let temp = env.path("TMPDIR").unwrap_or_else(|| "/tmp".into());
    let dir = tempfile::Builder::new().prefix(SOCKET_DIR).tempdir_in(temp).map_err(|e| format!("no private folder: {}", e.kind()))?;
    let server = Server { program, socket: dir.path().join("s") };

    let remote = env.get("TT_CACHE_SCCACHE_REMOTE").zip(env.get("TT_CACHE_SCCACHE_TOKEN"));
    let remote = remote.map(|(url, token)| Remote { url, token, writes: env.get("TT_CACHE_SCCACHE_WRITER") == Some("1") });
    let shared = match &remote {
        Some(remote) => server.start(Some(remote), &budget).await && server.has_remote(&budget).await,
        None => false,
    };
    if shared {
        say(if remote.is_some_and(|remote| remote.writes) { "shared cache (read-write)" } else { "shared cache (read-only)" });
    } else {
        if remote.is_some() {
            say("the shared cache did not start");
            succeeds(server.command(None).arg("--stop-server"), budget.at_most(10)).await;
        }
        say("local disk cache only");
        if !server.start(None, &budget).await {
            return Err("the server does not start".to_owned());
        }
    }

    let mut changes = vec![Change::unset("SCCACHE_SERVER_PORT")];
    let mut export = |name: &str, value: &str| changes.push(Change::set(name, value));
    export("SCCACHE_SERVER_UDS", &server.socket.to_string_lossy());
    export("TT_CACHE_SCCACHE_BIN", &server.program.to_string_lossy());
    // cargo runs sccache through the wrapper, which decides what a build in another folder may use
    export("PATH", &std::env::join_paths(std::iter::once(&wrapper).chain(&path)).map_err(|e| e.to_string())?.to_string_lossy());
    if on(&path, "cargo").is_some() {
        export("RUSTC_WRAPPER", "sccache");
        export("CARGO_INCREMENTAL", "0");
    }
    export("TT_CACHE_SCCACHE_DIR", &dir.keep().to_string_lossy());
    Ok(changes)
}

/// The pinned sccache: from the tools folder, from the install package, from `PATH` when it is that very version, or a verified download when the settings allow one.
async fn program(env: &Env, path: &[PathBuf], home: &Path, budget: &Budget) -> Result<PathBuf, String> {
    let cache = || env.path("XDG_CACHE_HOME").unwrap_or_else(|| env.path("HOME").unwrap_or_default().join(".cache"));
    let tools = env.path("TT_CACHE_TOOLS_DIR").map_or_else(|| vec![cache().join("tt-cache/bin"), home.join("libexec")], |dir| vec![dir]);
    let mut found = None;
    if let Some(program) = on(&tools, "sccache").or_else(|| on(path, "sccache")) {
        let version = output(Command::new(&program).arg("--version"), budget.at_most(5)).await;
        found = Some(version.as_deref().and_then(|text| text.split_whitespace().nth(1)).unwrap_or("one that does not answer").to_owned());
        if found.as_deref() == Some(VERSION) {
            return Ok(program);
        }
    }
    if env.get("TT_CACHE_SCCACHE_AUTO_INSTALL") == Some("1") {
        let dir = output(Command::new("bash").arg(home.join("tt-cache/install-sccache.sh")), budget.at_most(120)).await;
        if let Some(program) = dir.and_then(|dir| on(&[dir.trim_end().into()], "sccache")) {
            return Ok(program);
        }
    }
    let found = found.map(|version| format!("found {version}, ")).unwrap_or_default();
    Err(format!("{found}need exactly {VERSION} (run tt-cache/install-sccache.sh or set TT_CACHE_SCCACHE_AUTO_INSTALL=1)"))
}

fn on(path: &[PathBuf], name: &str) -> Option<PathBuf> {
    let runs = |file: &PathBuf| fs::metadata(file).is_ok_and(|meta| meta.is_file() && meta.mode() & 0o111 != 0);
    path.iter().map(|dir| dir.join(name)).find(runs)
}

async fn succeeds(command: &mut Command, limit: Duration) -> bool {
    let status = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).status();
    timeout(limit, status).await.is_ok_and(|status| status.as_ref().is_ok_and(ExitStatus::success))
}

async fn output(command: &mut Command, limit: Duration) -> Option<String> {
    let output = command.stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output();
    let output = timeout(limit, output).await.ok()?.ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_of_ours_is_removed() {
        let temp = tempfile::tempdir().unwrap();
        let (ours, other, link) = (temp.path().join("tt-sccache.a"), temp.path().join("other"), temp.path().join("tt-sccache.b"));
        fs::create_dir(&ours).unwrap();
        fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&other, &link).unwrap();
        assert!(is_ours(&ours));
        assert!(!is_ours(&other) && !is_ours(&link) && !is_ours(&temp.path().join("tt-sccache.gone")));
    }

    #[test]
    fn a_spent_budget_still_ends_what_was_started() {
        assert_eq!(Budget(None).at_most(20), Duration::from_secs(20));
        assert_eq!(Budget(Some(now() - 5)).at_most(20), Duration::from_secs(1));
        assert!(Budget(Some(now() - 5)).is_spent() && !Budget(None).is_spent() && !Budget(Some(now() + 60)).is_spent());
    }
}

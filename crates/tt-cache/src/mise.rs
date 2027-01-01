//! `tt-cache mise install`: `mise install`, with each tool that mise would compile from the shared cache when it has it. A run does the same for the
//! tools of the repository that are missing, and then uses them.
//!
//! mise takes a tool as installed when its folder is there. So the folders are put in place first, and mise then installs the rest and makes its
//! links and shims. Trusted CI uploads what mise installed in this run: a folder that was there before can hold anything.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use tokio::{process::Command, time::sleep};
use tokio_util::sync::{CancellationToken, DropGuard};
use tt_cache_mise::{Identity, Machine, RECORD, Tool};
use tt_cache_model::{ObjectName, WritesFrom};
use tt_cache_run::Change;
use tt_cache_storage::{Storage, StorageError, Writer};
use tt_cache_stores::{NotRestored, NotSaved, Restored, Saved, has_inside, pack_whole, restore, save};

use crate::{env::Env, job::Job, remote, run::ended};

/// A tool that is not installed yet, and its name in the cache.
struct Wanted {
    tool: Tool,
    identity: Identity,
}

struct Cache {
    storage: Storage,
    writer: Result<Writer, String>,
    job: Job,
}

/// Returns the exit code of mise. The cache never changes it.
pub async fn install() -> u8 {
    let env = Env::read();
    tokio::select! {
        biased;
        code = ended() => code,
        code = with_cache(&env, listed().await.ok(), &[]) => code,
    }
}

/// For a command that builds the checkout, when that has a `mise.lock`: installs the tools of its configuration that are missing, and returns what the
/// build needs to find them. mise must know the folder and be there. Otherwise the build has the tools in the `PATH`.
pub async fn for_checkout(checkout: &Path) -> Result<Vec<Change>, String> {
    let env = Env::read();
    if env.get("TT_CACHE_MISE") == Some("0") || !checkout.join("mise.lock").is_file() {
        return Ok(Vec::new());
    }
    let listed = match listed().await {
        Ok(tools) => tools,
        Err(why) => {
            say(&format!("the tools of mise.toml are not used, only those in the PATH: {why}"));
            return Ok(Vec::new());
        }
    };
    // not those of the user's own configuration, which are in no lockfile
    let is_own = |tool: &Tool| tool.source.canonicalize().ok().zip(checkout.canonicalize().ok()).is_some_and(|(file, root)| file.starts_with(root));
    let missing: Vec<_> = listed.iter().filter(|tool| !tool.is_installed && is_own(tool) && !tool.is_lazy()).map(Tool::to_string).collect();
    if !missing.is_empty() {
        say(&format!("installing {}", missing.join(", ")));
        if with_cache(&env, Some(listed), &missing).await != 0 {
            return Err("mise could not install the tools of mise.toml. With TT_CACHE_MISE=0, a run uses the tools in the PATH".to_owned());
        }
    }
    let vars = output(mise().args(["env", "--json"])).await?;
    let vars: BTreeMap<String, String> = serde_json::from_str(&vars).map_err(|error| format!("cannot read what `mise env` prints: {error}"))?;
    // the settings of this run stay as they are
    let is_set = |name: &str| name.starts_with("TT_CACHE_") && env.get(name).is_some();
    Ok(vars.into_iter().filter(|(name, _)| !is_set(name)).map(|(name, value)| Change::Set(name, value)).collect())
}

/// Installs `names`, such as `node@24.12.0`, or all tools when there are none.
async fn with_cache(env: &Env, tools: Option<Vec<Tool>>, names: &[String]) -> u8 {
    let cache = open(env);
    let mut missing = Vec::new();
    if let (Some(tools), Some(_)) = (&tools, &cache) {
        let machine = machine(env).await;
        let is_wanted = |tool: &Tool| !tool.is_installed && !tool.path.exists() && (names.is_empty() || names.contains(&tool.to_string()));
        for tool in tools.iter().filter(|tool| is_wanted(tool)) {
            match machine.identify(tool, tools) {
                Ok(Some(identity)) => missing.push(Wanted { tool: tool.clone(), identity }),
                Ok(None) => {}
                Err(why) => say(&format!("{tool}: not cached: {why}")),
            }
        }
    }
    if let Some(cache) = &cache {
        let (stop, _guard) = stop_in(env.number("TT_CACHE_RESTORE_BUDGET", 30));
        let has = join_all(missing.iter().map(|wanted| cache.fetch(wanted, &stop))).await;
        // only what the cache does not have is worth an upload
        let mut has = has.into_iter();
        missing.retain(|_| has.next() == Some(false));
    }

    let mut mise = mise();
    mise.arg("install");
    if has_lockfile() {
        mise.arg("--locked");
    }
    mise.args(names);
    let code = match mise.status().await {
        Ok(status) => status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1),
        Err(error) => {
            say(&format!("cannot start mise ({error}). See https://mise.jdx.dev/installing-mise.html"));
            return 127;
        }
    };

    if let Some(cache) = cache.filter(|_| !missing.is_empty()) {
        match &cache.writer {
            Ok(writer) => {
                let installed = listed().await.unwrap_or_default();
                missing.retain(|wanted| installed.iter().any(|tool| tool.is_installed && tool.path == wanted.tool.path));
                let (stop, _guard) = stop_in(env.number("TT_CACHE_SAVE_BUDGET", 120));
                let level = env.number("TT_CACHE_ZSTD_LEVEL", 3);
                join_all(missing.iter().map(|wanted| cache.store(writer, wanted, level, &stop))).await;
            }
            Err(why) if WritesFrom::parse(env.get("TT_CACHE_WRITE")).is_some() => say(&format!("nothing uploaded: {why}")),
            Err(_) => {}
        }
    }
    code
}

impl Cache {
    /// Puts the tool in place. `false` when the cache does not have it.
    async fn fetch(&self, wanted: &Wanted, stop: &CancellationToken) -> bool {
        let Wanted { tool, identity } = wanted;
        let start = Instant::now();
        let mut result = Err(NotRestored::Miss);
        for name in [&identity.anywhere, &identity.here] {
            result = restore(&self.storage, name, &tool.path, stop).await;
            if !matches!(result, Err(NotRestored::Miss)) {
                break;
            }
        }
        match result {
            Ok(Restored { bytes, .. }) => {
                if !can_start(&tool.path).await {
                    say(&format!("{tool}: this computer misses a library that the cached one needs"));
                    if let Err(error) = fs::remove_dir_all(&tool.path) {
                        say(&format!("{tool}: cannot remove {} ({error}). Remove it, and install again", tool.path.display()));
                    }
                    return true;
                }
                // not over one of mise's own
                let _ = File::create_new(tool.path.with_file_name(RECORD)).and_then(|mut file| file.write_all(identity.record.as_bytes()));
                say(&format!("{tool}: from the cache, {} in {:.1} s", megabytes(bytes), start.elapsed().as_secs_f64()));
            }
            Err(NotRestored::Miss) => {
                say(&format!("{tool}: not in the cache yet"));
                return false;
            }
            Err(why) => {
                if let NotRestored::Download(error) = &why {
                    self.note_outage(error);
                }
                say(&format!("{tool}: {why}"));
            }
        }
        true
    }

    async fn store(&self, writer: &Writer, wanted: &Wanted, level: i32, stop: &CancellationToken) {
        match self.try_store(writer, wanted, level, stop).await {
            Ok((bytes, Saved::New)) => say(&format!("{}: uploaded, {}", wanted.tool, megabytes(bytes))),
            Ok((_, Saved::AlreadyThere)) => say(&format!("{}: another job was first to upload it", wanted.tool)),
            Err(why) => {
                if let NotSaved::Upload(error) = &why {
                    self.note_outage(error);
                }
                say(&format!("{}: not uploaded: {why}", wanted.tool));
            }
        }
    }

    async fn try_store(&self, writer: &Writer, wanted: &Wanted, level: i32, stop: &CancellationToken) -> Result<(u64, Saved), NotSaved> {
        let Wanted { tool, identity } = wanted;
        // also a link to another tool, or to a link such as `latest`, is one to the folder with all tools
        let has_path = has_inside(&tool.path, &installs(&tool.path), stop).await?;
        let name: &ObjectName = if has_path { &identity.here } else { &identity.anywhere };
        let packed = pack_whole(&tool.path, level, stop).await?;
        Ok((packed.stored.size, save(&self.storage, writer, name, &packed, stop).await?))
    }

    fn note_outage(&self, error: &StorageError) {
        if error.is_outage() {
            self.job.mark_storage_down();
        }
    }
}

fn open(env: &Env) -> Option<Cache> {
    if env.get("TT_CACHE_OFF") == Some("1") {
        return None;
    }
    let job = Job::open(env)?;
    match remote::open(env, &job) {
        Ok((storage, writer)) => Some(Cache { storage, writer, job }),
        Err(why) => {
            say(&format!("no shared cache: {why}"));
            None
        }
    }
}

/// An install runs code from the packages, which gets no key to the storage.
fn mise() -> Command {
    let mut mise = Command::new("mise");
    for (name, _) in std::env::vars_os() {
        if name.to_str().is_some_and(|name| name.starts_with("TT_CACHE_STORAGE_")) {
            mise.env_remove(name);
        }
    }
    mise.kill_on_drop(true);
    mise
}

/// The error is for the user.
async fn output(command: &mut Command) -> Result<String, String> {
    let output = command.stdin(Stdio::null()).output().await.map_err(|error| format!("cannot start mise ({error})"))?;
    if output.status.success() {
        return String::from_utf8(output.stdout).map_err(|_| "mise prints no text".to_owned());
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    // the last lines are the version of mise, and how to see more
    Err(errors.lines().filter(|line| !line.contains("ERROR Version:") && !line.contains("ERROR Run with")).collect::<Vec<_>>().join("\n"))
}

async fn listed() -> Result<Vec<Tool>, String> {
    let printed = output(mise().args(["ls", "--current", "--json"])).await?;
    Tool::all(&printed).ok_or_else(|| "`mise ls` prints something else than expected".to_owned())
}

async fn machine(env: &Env) -> Machine {
    let settings = output(mise().args(["settings", "--json"])).await.ok().and_then(|text| serde_json::from_str(&text).ok());
    let system = rustix::system::uname();
    Machine {
        system: std::env::consts::OS.to_owned(),
        processor: system.machine().to_string_lossy().into_owned(),
        is_musl: fs::read_dir("/lib").is_ok_and(|lib| lib.flatten().any(|file| file.file_name().to_string_lossy().starts_with("ld-musl-"))),
        distribution: match tt_cache_plan::macos().await {
            None => distribution(&fs::read_to_string("/etc/os-release").unwrap_or_default()),
            macos => macos,
        },
        home: env.path("HOME").unwrap_or_default(),
        settings: settings.unwrap_or_default(),
        vars: std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?))).collect(),
    }
}

/// `ubuntu 24.04`, from the text of `/etc/os-release`.
fn distribution(text: &str) -> Option<String> {
    let value = |name: &str| text.lines().find_map(|line| Some(line.strip_prefix(name)?.strip_prefix('=')?.trim_matches('"')));
    Some(format!("{} {}", value("ID")?, value("VERSION_ID")?))
}

/// Like mise's own GitHub Action: with a lockfile, only what it has is installed.
fn has_lockfile() -> bool {
    std::env::current_dir().is_ok_and(|dir| dir.ancestors().any(|dir| dir.join("mise.lock").is_file()))
}

/// Whether this computer has the libraries of the programs in `bin`.
async fn can_start(tool: &Path) -> bool {
    let programs = fs::read_dir(tool.join("bin")).into_iter().flatten().flatten().map(|file| file.path()).filter(|file| is_program(file));
    let checks = programs.map(async |program| {
        let mut tool = if cfg!(target_os = "macos") { Command::new("otool") } else { Command::new("ldd") };
        if cfg!(target_os = "macos") {
            tool.arg("-L");
        }
        let output = tool.arg(&program).stdin(Stdio::null()).output().await;
        output.is_ok_and(|output| {
            if cfg!(target_os = "macos") {
                return output.status.success() && has_libraries(&String::from_utf8_lossy(&output.stdout), |file| file.exists());
            }
            let text = [output.stdout, output.stderr].concat();
            let text = String::from_utf8_lossy(&text);
            !text.contains("not found")
                && (output.status.success() || text.contains("not a dynamic executable") || text.contains("statically linked"))
        })
    });
    join_all(checks).await.into_iter().all(|can_start| can_start)
}

/// From what `otool -L` prints on macOS: a line for the program, and one for each library. The system's own libraries are in no file, and a path that
/// starts with `@` is inside the tool.
fn has_libraries(printed: &str, exists: impl Fn(&Path) -> bool) -> bool {
    let libraries = printed.lines().filter_map(|line| Some(line.strip_prefix('\t')?.rsplit_once(" (compatibility")?.0));
    let is_fine = |path: &str| ["@", "/usr/lib/", "/System/"].iter().any(|start| path.starts_with(start)) || exists(Path::new(path));
    libraries.into_iter().all(is_fine)
}

fn is_program(file: &Path) -> bool {
    // a program of Linux, and those of macOS for one processor and for several
    const STARTS: [&[u8; 4]; 3] = [b"\x7fELF", b"\xcf\xfa\xed\xfe", b"\xca\xfe\xba\xbe"];
    let mut start = [0; 4];
    let is_program = File::open(file).and_then(|mut file| file.read_exact(&mut start)).is_ok() && STARTS.contains(&&start);
    is_program && fs::metadata(file).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

/// The folder with all tools: `…/installs` for `…/installs/node/24.12.0`.
fn installs(tool: &Path) -> String {
    let parent: PathBuf = tool.ancestors().nth(2).unwrap_or(tool).into();
    parent.to_string_lossy().into_owned()
}

fn stop_in(seconds: u64) -> (CancellationToken, DropGuard) {
    let stop = CancellationToken::new();
    let told = stop.clone();
    tokio::spawn(async move {
        tokio::select! {
            () = sleep(Duration::from_secs(seconds)) => told.cancel(),
            () = told.cancelled() => {}
        }
    });
    (stop.clone(), stop.drop_guard())
}

fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn say(text: &str) {
    eprintln!("tt-cache mise: {text}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_distribution() {
        assert_eq!(distribution("NAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\nID_LIKE=debian\n").as_deref(), Some("ubuntu 24.04"));
        assert_eq!(distribution("ID=arch\n"), None);
    }

    #[test]
    fn libraries_on_macos() {
        let printed = |path: &str| format!("/x/bin/ruby:\n\t{path} (compatibility version 1.0.0, current version 1.2.3)\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)\n");
        let has = |path: &str| has_libraries(&printed(path), |file| file == Path::new("/opt/homebrew/lib/libyaml.dylib"));
        assert!(has("/opt/homebrew/lib/libyaml.dylib") && has("@rpath/libruby.dylib"));
        assert!(!has("/opt/homebrew/lib/libgone.dylib"));
    }
}

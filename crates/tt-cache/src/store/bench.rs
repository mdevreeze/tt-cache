//! Measures whether restoring a store is faster than a fresh install, in a copy of the repository, and writes it to a file that the repository
//! keeps. That file decides whether the store is used ([`JobStore::bench_file`]).

use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use serde_json::json;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{ObjectName, PackageTool};
use tt_cache_stores::{Toolchain, exported_as, restore};

use super::job_store::JobStore;
use crate::job::Job;

/// Made by a build or an install, so not part of a fresh checkout.
const NOT_COPIED: [&str; 7] = ["node_modules", "target", "bin", "obj", ".venv", ".git", ".tt-cache"];

pub async fn run(store: &JobStore<'_>, budget: Duration) {
    if let Err(why) = measure(store, budget).await {
        store.log.say(&format!("bench: {why}"));
    }
}

async fn measure(store: &JobStore<'_>, budget: Duration) -> Result<(), String> {
    let job = Job::open(store.env).ok_or("no job temp dir")?;
    let Some((storage, _)) = store.open("bench", &job) else { return Ok(()) };
    let stop = CancellationToken::new();
    let Some(key) = store.key(&stop).await else { return Ok(()) };
    let work = tempfile::Builder::new().prefix("tt-bench.").tempdir().map_err(text)?;
    let folder = Toolchain { dir: store.dir() }.store_folder(store.tool).await;
    let (restored, fresh) = (work.path().join("restored").join(&folder), work.path().join("fresh").join(&folder));

    let name = ObjectName::store(store.tool, &key);
    let timer = tokio::spawn({
        let stop = stop.clone();
        async move {
            tokio::time::sleep(budget).await;
            stop.cancel();
        }
    });
    let start = Instant::now();
    let done = restore(&storage, &name, &restored, &stop).await.map_err(|why| format!("no cache hit ({why}); save this store first"))?;
    let restore_ms = ms(start);
    timer.abort();

    let repository = store.repository();
    let copy = work.path().join("src");
    copy_sources(&repository, &copy).map_err(text)?;
    let lockfile = store.lockfiles[0].canonicalize().map_err(text)?;
    let project = copy.join(lockfile.parent().and_then(|dir| dir.strip_prefix(&repository).ok()).ok_or("the lockfile is outside the repository")?);
    let install = Install { store, copy: &copy, project: &project, work: work.path() };
    let after_restore_ms = install.run(&restored, true)?;
    let fresh_ms = install.run(&fresh, false)?;

    let with_cache_ms = restore_ms + after_restore_ms;
    store.log.say(&format!(
        "bench: restore={restore_ms}ms + install-from-restored={after_restore_ms}ms = {with_cache_ms}ms  vs  fresh-install={fresh_ms}ms  ({:.2}x speedup)",
        fresh_ms as f64 / with_cache_ms.max(1) as f64
    ));
    let file = store.bench_file();
    let mut bench: serde_json::Value = fs::read_to_string(&file).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_else(|| json!({}));
    bench[store.tool.name()] = json!({
        "restore_ms": restore_ms,
        "install_after_restore_ms": after_restore_ms,
        "with_cache_ms": with_cache_ms,
        "fresh_install_ms": fresh_ms,
        "bytes": done.bytes,
    });
    let written = fs::create_dir_all(file.parent().unwrap_or(Path::new("."))).and_then(|()| fs::write(&file, format!("{bench:#}\n")));
    written.map_err(|e| format!("could not update {} ({e})", file.display()))?;
    store.log.say(&format!("bench: recorded in {} (commit it)", file.display()));
    Ok(())
}

struct Install<'a> {
    store: &'a JobStore<'a>,
    copy: &'a Path,
    /// The folder of the lockfile, in the copy.
    project: &'a Path,
    work: &'a Path,
}

impl Install<'_> {
    /// Returns how long it took. After a restore, uv and NuGet get no other source, which proves that the store is whole.
    fn run(&self, packages: &Path, restored: bool) -> Result<u64, String> {
        let exported = exported_as(self.store.tool, packages);
        let mut command;
        match self.store.tool {
            PackageTool::Pnpm => {
                remove_all(self.copy, "node_modules");
                command = Command::new("pnpm");
                command.args(["install", "--frozen-lockfile", "--ignore-scripts", "--store-dir"]).arg(exported);
                // a cache of its own for each install, as in a fresh CI job. Not `--offline`: pnpm then wants what only that cache has
                command.arg(format!("--config.cache-dir={}", self.work.join(if restored { "pnpm-cache1" } else { "pnpm-cache2" }).display()));
                command.args(restored.then_some("--prefer-offline"));
            }
            PackageTool::Uv => {
                command = Command::new("uv");
                command.args(["sync", "--frozen", "--cache-dir"]).arg(exported).args(restored.then_some("--offline"));
                command.env("UV_PROJECT_ENVIRONMENT", self.work.join(if restored { "venv1" } else { "venv2" }));
            }
            PackageTool::Nuget => {
                remove_all(self.copy, "obj");
                command = Command::new("dotnet");
                command.args(["restore", "--locked-mode", "--no-http-cache"]).env("NUGET_PACKAGES", exported);
                if restored {
                    command.arg("--source").arg(exported);
                }
                command.arg(self.dotnet_project().ok_or("no unambiguous project or solution for the lockfile(s); set TT_CACHE_BENCH_PROJECT")?);
            }
        }
        let start = Instant::now();
        let output = command.current_dir(self.project).stdin(Stdio::null()).output().map_err(text)?;
        let took = ms(start);
        if output.status.success() {
            return Ok(took);
        }
        // a failed install must not look fast
        let said = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let last: Vec<_> = said.lines().rev().take(3).collect();
        Err(format!("INVALID, the install failed: {}", last.into_iter().rev().collect::<Vec<_>>().join(" ")))
    }

    /// The setting, the only project next to the only lockfile, or the nearest folder upwards with one solution.
    fn dotnet_project(&self) -> Option<PathBuf> {
        if let Some(project) = self.store.env.get("TT_CACHE_BENCH_PROJECT") {
            return Some(self.copy.join(project)).filter(|p| p.exists());
        }
        let only = |dir: &Path, extension: &str| {
            let mut files = fs::read_dir(dir).ok()?.filter_map(|f| Some(f.ok()?.path())).filter(|f| f.extension().is_some_and(|e| e == extension));
            files.next().filter(|_| files.next().is_none())
        };
        let project = (self.store.lockfiles.len() == 1).then(|| only(self.project, "csproj")).flatten();
        project.or_else(|| {
            self.project.ancestors().take_while(|dir| dir.starts_with(self.copy)).find_map(|dir| only(dir, "sln").or_else(|| only(dir, "slnx")))
        })
    }
}

fn copy_sources(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for child in fs::read_dir(from)? {
        let child = child?;
        if NOT_COPIED.iter().any(|name| child.file_name() == *name) {
            continue;
        }
        let (kind, to) = (child.file_type()?, to.join(child.file_name()));
        if kind.is_dir() {
            copy_sources(&child.path(), &to)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(child.path())?, to)?;
        } else if kind.is_file() {
            fs::copy(child.path(), to)?;
        }
    }
    Ok(())
}

/// Removes every folder with this name.
fn remove_all(dir: &Path, name: &str) {
    for child in fs::read_dir(dir).into_iter().flatten().flatten().filter(|c| c.file_type().is_ok_and(|t| t.is_dir())) {
        if child.file_name() == name {
            let _ = fs::remove_dir_all(child.path());
        } else {
            remove_all(&child.path(), name);
        }
    }
}

fn ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

fn text(error: io::Error) -> String {
    error.to_string()
}

use std::{
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use serde_json::json;
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use tt_cache_model::{ObjectName, PackageTool, StoreKey};
use tt_cache_storage::{Limits, Split, Storage, StorageError, Writer};
use tt_cache_stores::{Manifest, NotRestored, NotSaved, Private, Saved, StoreDir, Toolchain, pack, restore, save};

use crate::{access, env::Env, job::Job};

/// Settings that change what a package manager puts in its store.
const SETTINGS: [&str; 6] =
    ["TT_CACHE_SALT", "UV_PYTHON_PREFERENCE", "UV_COMPILE_BYTECODE", "npm_config_node_linker", "pnpm_config_node_linker", "PNPM_NODE_LINKER"];

/// One package store in this job.
pub struct JobStore<'a> {
    pub env: &'a Env,
    pub tool: PackageTool,
    pub lockfiles: Vec<PathBuf>,
    pub log: Log,
}

pub struct Log {
    tool: PackageTool,
    file: Option<File>,
}

impl Log {
    pub fn to_stderr(tool: PackageTool) -> Self {
        Self { tool, file: None }
    }

    pub fn to_file(tool: PackageTool, path: &Path) -> Self {
        Self { tool, file: File::options().create(true).append(true).open(path).ok() }
    }

    pub fn say(&self, text: &str) {
        let line = format!("[tt-cache] {}: {text}\n", self.tool);
        let _ = match &self.file {
            Some(file) => (&*file).write_all(line.as_bytes()),
            None => std::io::stderr().write_all(line.as_bytes()),
        };
    }
}

/// What a restore or save did, for the summary of the run.
struct Report<'a> {
    action: &'static str,
    status: &'a str,
    key: Option<&'a StoreKey>,
    download: Duration,
    /// Or packing.
    unpack: Duration,
    bytes: u64,
    usual_place: Option<bool>,
}

impl<'a> Report<'a> {
    fn new(action: &'static str, status: &'a str) -> Self {
        Self { action, status, key: None, download: Duration::ZERO, unpack: Duration::ZERO, bytes: 0, usual_place: None }
    }
}

impl JobStore<'_> {
    /// Returns the shell exports for the package manager. `None` leaves it with its own store.
    pub async fn restore(&self, stop: &CancellationToken) -> Option<String> {
        if !self.lockfiles_exist() || !self.enabled() {
            return None;
        }
        let Some(job) = Job::open(self.env) else {
            self.log.say("no job temp dir; cannot track where a store is from; skipping");
            return None;
        };
        let (storage, _) = self.open("restore", &job)?;
        let key = self.key(stop).await?;
        let store = match self.env.path("TT_CACHE_STORE_DIR") {
            Some(chosen) => StoreDir::chosen(chosen),
            None => {
                let folder = Toolchain { dir: self.dir() }.store_folder(self.tool).await;
                StoreDir::make(&job.dir, self.tool, &folder).map_err(|e| self.log.say(&format!("cannot create a private store dir ({e}); skipping"))).ok()?
            }
        };
        let place = (self.tool == PackageTool::Nuget && !store.is_chosen()).then_some(store.usual_place);
        if place == Some(false) {
            self.log.say(&format!(
                "stable store dir {}/store-nuget already exists (earlier run in this job dir or a concurrent job); left untouched, using a private \
                 random dir - .NET compile keys that name the NuGet folder will not match other jobs",
                job.dir.display()
            ));
        }

        let name = ObjectName::store(self.tool, &key);
        let start = Instant::now();
        let result = restore(&storage, &name, &store.dir, stop).await;
        let mut report = Report { key: Some(&key), usual_place: place, ..Report::new("restore", "hit") };
        match &result {
            Ok(done) => {
                let (download, unpack, dir) = (done.download.as_millis(), done.unpack.as_millis(), store.dir.display());
                self.log.say(&format!("HIT {name} {}B download={download}ms verify+extract={unpack}ms -> {dir}", done.bytes));
                report = Report { download: done.download, unpack: done.unpack, bytes: done.bytes, ..report };
            }
            Err(NotRestored::NotEmpty) => {
                self.log.say(&format!("store {} already populated (warm); restore skipped, will not be saved", store.dir.display()));
                self.report(&Report { status: "skipped-warm", ..report });
                return None;
            }
            Err(why) => {
                self.log.say(&format!("{why} ({name}) after {}ms", start.elapsed().as_millis()));
                report = Report { status: status(why), download: start.elapsed(), ..report };
                if let NotRestored::Download(error) = why {
                    self.note_outage(&job, error);
                }
            }
        }
        self.report(&report);
        store.forget(&job.dir, self.tool, &key);
        match store.record(&job.dir, self.tool, &key) {
            Ok(exported) => {
                let value = quoted(&exported);
                let export = format!("export {}={value}", self.variable());
                // pnpm reads its settings from `pnpm_config_*` since version 11, and from `npm_config_*` before
                Some(if self.tool == PackageTool::Pnpm { format!("{export}\nexport pnpm_config_store_dir={value}") } else { export })
            }
            Err(error) => {
                self.log.say(&format!("cannot write the restore marker ({error}); store not exported"));
                None
            }
        }
    }

    pub async fn save(&self, stop: &CancellationToken) {
        if let Err((status, why)) = self.try_save(stop).await {
            self.log.say(&why);
            if let Some(status) = status {
                self.report(&Report::new("save", status));
            }
        }
    }

    /// `Err` is why nothing was saved, and how the summary calls it.
    async fn try_save(&self, stop: &CancellationToken) -> Result<(), (Option<&'static str>, String)> {
        if !self.lockfiles_exist() || !self.enabled() {
            return Ok(());
        }
        let no = |why: &str| (None, why.to_owned());
        let refused = |why: &str| (Some("no-marker"), format!("save refused: {why}"));
        let job = Job::open(self.env).ok_or_else(|| no("no job temp dir; save refused"))?;
        let Some((storage, writer)) = self.open("save", &job) else { return Ok(()) };
        let writer = writer.map_err(|why| no(&format!("save skipped: {why}; nothing packed")))?;

        let variable = self.variable();
        let exported = self.env.get(variable).filter(|value| !value.contains('\n')).ok_or_else(|| {
            let why = format!(
                "save refused: {variable} is not set in this environment, so the store this caller restored is unknown (eval the restore output in \
                 the shell that saves) - only the caller's own restored store is published"
            );
            (Some("no-env"), why)
        })?;
        let Some(key) = self.key(stop).await else { return Ok(()) };
        let dir = StoreDir::of_caller(&job.dir, self.tool, &key, exported).map_err(|why| refused(&why.to_string()))?;
        if self.is_broad(&dir) {
            return Err(refused(&format!("{} is or contains the home folder, the repository or the current folder", dir.display())));
        }

        let name = ObjectName::store(self.tool, &key);
        let exists = async || match stop.run_until_cancelled(storage.head(&name)).await {
            Some(Ok(found)) => Ok(found.is_some()),
            Some(Err(error)) => {
                self.note_outage(&job, &error);
                Err((Some("error"), format!("cannot look for {name} ({error}); skipping save")))
            }
            None => Err((Some("budget"), NotSaved::Stopped.to_string())),
        };
        if exists().await? {
            self.report(&Report { key: Some(&key), ..Report::new("save", "exists") });
            self.log.say(&format!("key exists, skip save ({name})"));
            return Ok(());
        }
        let packed = pack(&dir, self.tool, self.env.number("TT_CACHE_ZSTD_LEVEL", 3), stop).await.map_err(|why| self.failed(&job, &why))?;
        let (bytes, packing) = (packed.stored.size, packed.took.as_millis());
        if self.env.get("TT_CACHE_DRY_RUN").is_some() {
            self.log.say(&format!("DRY RUN packed {bytes}B in {packing}ms (not uploaded)"));
            if let Some(copy) = self.env.path("TT_CACHE_KEEP_ARCHIVE") {
                fs::copy(packed.file(), copy).map_err(|e| no(&format!("cannot keep the archive ({e})")))?;
            }
            return Ok(());
        }
        if bytes > self.env.number("TT_CACHE_MAX_UPLOAD_BYTES", 4_000_000_000) {
            return Err(no(&format!("archive {bytes}B > limit; skipping save")));
        }
        if exists().await? {
            return Err(no("key appeared during pack; skip upload"));
        }
        let start = Instant::now();
        match save(&storage, &writer, &name, &packed, stop).await.map_err(|why| self.failed(&job, &why))? {
            Saved::New => {
                let upload = start.elapsed();
                self.log.say(&format!("SAVED {name} {bytes}B pack={packing}ms upload={}ms", upload.as_millis()));
                self.report(&Report { key: Some(&key), download: upload, unpack: packed.took, bytes, ..Report::new("save", "saved") });
                Ok(())
            }
            Saved::AlreadyThere => Err(no(&format!("key appeared concurrently; ok (wasted upload {bytes}B)"))),
        }
    }

    fn failed(&self, job: &Job, why: &NotSaved) -> (Option<&'static str>, String) {
        match why {
            NotSaved::Upload(StorageError::Status(429)) => {
                let why = "storage refused the upload as too frequent (429; R2: another job is writing this key); continuing";
                return (Some("error"), why.to_owned());
            }
            NotSaved::Upload(StorageError::Status(403)) => return (Some("refused"), "save refused (403); continuing".to_owned()),
            NotSaved::Upload(error) => self.note_outage(job, error),
            NotSaved::Empty => return (None, why.to_string()),
            NotSaved::Pack(_) | NotSaved::Stopped => {}
        }
        (Some(if matches!(why, NotSaved::Stopped) { "budget" } else { "error" }), why.to_string())
    }

    /// `None` when this run has no shared cache, or the storage failed earlier in this job.
    pub fn open(&self, action: &'static str, job: &Job) -> Option<(Storage, Result<Writer, String>)> {
        let without = |status, why: &str| {
            self.log.say(&format!("{why}; skipping {action}"));
            self.report(&Report::new(action, status));
        };
        let (target, credential, writer) = access::for_one_command(self.env, OffsetDateTime::now_utc()).map_err(|why| without("no-sas", &why)).ok()?;
        if job.storage_is_down() {
            without("breaker", "circuit breaker open (remote failed earlier in this job)");
            return None;
        }
        let seconds = |name, default: u64| Duration::from_secs(self.env.number(name, default).max(1));
        let (idle, split) = (seconds("TT_CACHE_SPEED_TIME", 8), Split::default());
        let limits = Limits {
            connect: seconds("TT_CACHE_CONNECT_TIMEOUT", 5),
            idle,
            least: self.env.number("TT_CACHE_SPEED_LIMIT", 100 << 10) * idle.as_secs(),
            split: Split {
                from_bytes: self.env.number("TT_CACHE_PAR_THRESHOLD", split.from_bytes),
                connections: self.env.number("TT_CACHE_PAR_PARTS", split.connections),
            },
            ..Limits::default()
        };
        let storage = Storage::remote(target, credential, limits).map_err(|e| without("error", &e.to_string())).ok()?;
        Some((storage, writer))
    }

    pub async fn key(&self, stop: &CancellationToken) -> Option<StoreKey> {
        let say = |why: &str| self.log.say(&format!("{why}; no cache (skip)"));
        let root = self.repository();
        let lockfiles = self.lockfiles.iter().map(|file| Manifest::lockfile(file, &root)).collect::<Option<_>>();
        let Some(runtimes) = stop.run_until_cancelled(Toolchain { dir: self.dir() }.runtimes(self.tool)).await else {
            say("restore budget spent before the key was known");
            return None;
        };
        let system = rustix::system::uname();
        let manifest = Manifest {
            tool: self.tool,
            lockfiles: lockfiles.or_else(|| {
                say("a lockfile is unreadable or outside the repository");
                None
            })?,
            runtimes: runtimes.or_else(|| {
                say("required runtime missing or unreadable");
                None
            })?,
            system: system.sysname().to_string_lossy().to_lowercase(),
            processor: system.machine().to_string_lossy().into_owned(),
            settings: SETTINGS.iter().filter_map(|name| Some((*name, self.env.owned(name)?))).collect(),
        };
        let private = Private { home: self.env.owned("HOME").unwrap_or_default(), user: line_of(Command::new("id").arg("-un")).unwrap_or_default() };
        if self.env.get("TT_CACHE_DEBUG").is_some() {
            self.log.say("manifest:");
            manifest.text(&private).unwrap_or_default().lines().for_each(|line| eprintln!("[tt-cache]   {line}"));
        }
        let key = manifest.key(&private);
        if key.is_none() {
            say("the key would name this computer or its user");
        }
        key
    }

    fn lockfiles_exist(&self) -> bool {
        let missing = self.lockfiles.iter().find(|file| !file.is_file());
        if let Some(file) = missing {
            self.log.say(&format!("lockfile missing: {} - skipping", file.display()));
        }
        missing.is_none()
    }

    /// `auto` needs a measurement in the repository that shows that the restore is worth it: for a small store a fresh install is faster.
    fn enabled(&self) -> bool {
        let switch = format!("TT_CACHE_STORE_{}", self.tool.name().to_uppercase());
        match self.env.get(&switch).unwrap_or("auto") {
            "on" => return true,
            "off" => self.log.say(&format!("store cache OFF ({switch}=off)")),
            "auto" => {
                let (file, margin) = (self.bench_file(), self.env.number("TT_CACHE_STORE_MARGIN_PCT", 10.0));
                if fs::read_to_string(&file).is_ok_and(|text| is_worth_it(&text, self.tool, margin)) {
                    return true;
                }
                self.log.say(&format!(
                    "store cache OFF (auto: no bench record in {} showing >{margin}% win; run 'tt-cache store bench' and commit it, or {switch}=on)",
                    file.display()
                ));
            }
            other => self.log.say(&format!("store cache OFF (bad {switch}='{other}', want auto|on|off)")),
        }
        false
    }

    pub fn bench_file(&self) -> PathBuf {
        self.env.path("TT_CACHE_BENCH_FILE").unwrap_or_else(|| self.repository().join(".tt-cache/bench.json"))
    }

    /// The folder of the first lockfile.
    pub fn dir(&self) -> &Path {
        self.lockfiles[0].parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."))
    }

    pub fn repository(&self) -> PathBuf {
        let root = line_of(Command::new("git").arg("-C").arg(self.dir()).args(["rev-parse", "--show-toplevel"]));
        root.map_or_else(|| Path::new(".").canonicalize().unwrap_or_default(), PathBuf::from)
    }

    /// A second look at a folder that is about to be published.
    fn is_broad(&self, dir: &Path) -> bool {
        let Ok(dir) = dir.canonicalize() else { return true };
        let kept = [Some(self.repository()), self.env.path("HOME"), std::env::current_dir().ok()];
        kept.into_iter().flatten().any(|kept| kept.canonicalize().is_ok_and(|kept| kept.starts_with(&dir)))
    }

    /// Where the package manager looks for its store.
    fn variable(&self) -> &'static str {
        match self.tool {
            PackageTool::Pnpm => "npm_config_store_dir",
            PackageTool::Uv => "UV_CACHE_DIR",
            PackageTool::Nuget => "NUGET_PACKAGES",
        }
    }

    fn note_outage(&self, job: &Job, error: &StorageError) {
        if error.is_outage() && !job.storage_is_down() {
            job.mark_storage_down();
            self.log.say(&format!("{error}: circuit breaker OPEN - skipping remote cache for the rest of the job"));
        }
    }

    fn report(&self, report: &Report<'_>) {
        let dir = self.env.path("TT_CACHE_TIMINGS_DIR").unwrap_or_else(|| ".tt-cache/timings".into());
        let mut text = json!({
            "tool": self.tool.name(),
            "op": report.action,
            "status": report.status,
            "hit": matches!(report.status, "hit" | "exists"),
            "key": report.key.map_or("", StoreKey::as_str),
            "download_ms": report.download.as_millis() as u64,
            "extract_ms": report.unpack.as_millis() as u64,
            "bytes": report.bytes,
        });
        if let Some(usual) = report.usual_place {
            text["path"] = if usual { "stable" } else { "private" }.into();
        }
        let file = if report.action == "save" { format!("{}.save.json", self.tool) } else { format!("{}.json", self.tool) };
        let _ = fs::create_dir_all(&dir).and_then(|()| fs::write(dir.join(file), format!("{text}\n")));
    }
}

fn status(why: &NotRestored) -> &'static str {
    match why {
        NotRestored::Miss => "miss",
        NotRestored::NotEmpty => "skipped-warm",
        NotRestored::Download(StorageError::Unusable(_)) => "unverifiable",
        NotRestored::Download(_) => "download-error",
        NotRestored::Damaged => "corrupt",
        NotRestored::Unpack(_) => "rejected",
        NotRestored::Local(_) => "error",
        NotRestored::Stopped => "budget",
    }
}

fn is_worth_it(bench: &str, tool: PackageTool, margin: f64) -> bool {
    let bench: serde_json::Value = serde_json::from_str(bench).unwrap_or_default();
    let ms = |name| bench[tool.name()][name].as_f64();
    matches!((ms("with_cache_ms"), ms("fresh_install_ms")), (Some(cached), Some(fresh)) if cached * 100.0 < fresh * (100.0 - margin))
}

/// The first line that a command prints.
fn line_of(command: &mut Command) -> Option<String> {
    let output = command.stderr(std::process::Stdio::null()).output().ok()?;
    let line = String::from_utf8(output.stdout).ok()?.lines().next()?.to_owned();
    (output.status.success() && !line.is_empty()).then_some(line)
}

/// For a shell that evaluates it.
fn quoted(value: &str) -> String {
    let plain = value.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-+:@%,=".contains(&b));
    if plain { value.to_owned() } else { format!("'{}'", value.replace('\'', r"'\''")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_needs_a_clear_win() {
        let worth = |cached: u32| is_worth_it(&format!(r#"{{"uv":{{"with_cache_ms":{cached},"fresh_install_ms":1500}}}}"#), PackageTool::Uv, 10.0);
        assert_eq!((worth(1000), worth(1349), worth(1350), worth(3400)), (true, true, false, false));
        for bad in ["", "{}", r#"{"uv":{"with_cache_ms":1}}"#, r#"{"uv":{"with_cache_ms":null,"fresh_install_ms":9}}"#] {
            assert!(!is_worth_it(bad, PackageTool::Uv, 10.0), "{bad}");
        }
    }

    #[test]
    fn exports_survive_a_shell() {
        assert_eq!(quoted("/tmp/job-1/store"), "/tmp/job-1/store");
        assert_eq!(quoted("/tmp/it's $HOME"), r"'/tmp/it'\''s $HOME'");
    }
}

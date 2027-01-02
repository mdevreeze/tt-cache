//! `tt-cache run`: installs the tools of mise, starts the caches, restores the package stores, runs Turborepo, checks the outputs and prints the summary.
//!
//! The order matters. Nothing may be read from or written to a cache before the last install step has run and the checks after it have decided
//! which tasks are cached and whether this run may write. Only a service that cannot write starts earlier, to save time. The install is left out when the
//! cache has every task: then nothing is built, and nothing written.

use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant, SystemTime},
};

use futures_util::{StreamExt, stream};
use tokio::{
    process::{Child, Command},
    signal::unix::{SignalKind, signal},
    task::JoinHandle,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use tt_cache_generate::Generator;
use tt_cache_model::{ObjectName, TurboHash, WritesFrom};
use tt_cache_plan::{Decisions, Early, JavaScript, Manifest, PackageManager, can_be_edited};
use tt_cache_run::{Folder, Turbo, Vars};
use tt_cache_stage::{Checkout, Error};
use tt_cache_storage::{Storage, StorageError, Writer};

use crate::{
    checked_lockfile::Note,
    env::Env,
    job::{Job, now},
    mise, remote, sccache,
    service::{self, Started},
    stage,
    stop::within,
    store, summary,
};

/// Only the service of this run sets these.
const OF_THE_SERVICE: [&str; 7] = [
    "TT_CACHE_DNCACHE_REMOTE",
    "TT_CACHE_DNCACHE_TOKEN_FILE",
    "TT_CACHE_DNCACHE_DIR",
    "TT_CACHE_DNCACHE_WRITER",
    "TT_CACHE_SCCACHE_REMOTE",
    "TT_CACHE_SCCACHE_TOKEN",
    "TT_CACHE_SCCACHE_WRITER",
];
/// The exit code of the output check when `invalid.txt` lists tasks to build again, one per line, what others need first.
const INVALID: u8 = 3;
/// For each step of finding out whether the install can be left out.
const SPARE_LIMIT: Duration = Duration::from_secs(8);
/// For a plan of all tasks, when nothing else limits it.
const PLAN_LIMIT: Duration = Duration::from_secs(120);
/// For pnpm's note about the lockfile, which saves a few seconds at most.
const NOTE_LIMIT: Duration = Duration::from_secs(3);

type Fingerprints = JoinHandle<Result<Vec<String>, String>>;

/// The JavaScript packages that a run needs.
enum Packages {
    Nothing,
    /// Those of these folders of the workspace, and what they need. `""` is the root.
    Of(Vec<String>),
    All,
}

/// Also in the folders below it: a new store has a folder for the version of pnpm.
fn has_files(folder: &Path) -> bool {
    let mut entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries.any(|entry| entry.file_type().is_ok_and(|kind| !kind.is_dir() || has_files(&entry.path())))
}

/// Why the run ends early: the exit code, and what the user must know.
struct Failed(u8, String);

/// Returns the exit code. `args` are those after `tt-cache run`.
pub async fn run(home: &Path, folder: &Folder, args: &[String]) -> u8 {
    let (publish, args) = match args {
        [first, rest @ ..] if first == "--materialize" => (true, rest),
        _ => (false, args),
    };
    let Some((tasks, args)) = args.split_first() else {
        eprintln!("usage: tt-cache run [--materialize] <task> [turbo args]");
        return 2;
    };
    let tasks: Vec<_> = if tasks == "all" { "build,test,bundle" } else { tasks }.split(',').map(str::to_owned).collect();

    let mut run = Run {
        folder,
        home,
        turbo: Turbo { home, folder, tasks, args: args.to_vec() },
        publish,
        vars: Vars::inherited(),
        local_only: std::env::var("TT_CACHE_OFF").is_ok_and(|off| off == "1"),
        started: Instant::now(),
        installing: Duration::ZERO,
        service: Service::Off,
        has_sccache: false,
        has_some_packages: false,
        checked_lockfile: None,
        early: None,
        fingerprints: None,
        decided: None,
    };
    let code = tokio::select! {
        result = run.everything() => result.unwrap_or_else(|Failed(code, why)| {
            eprintln!("tt-cache run: {why}");
            code
        }),
        code = ended() => code,
    };
    run.stop_caches().await;
    code
}

/// Completes when somebody ends this process.
pub async fn ended() -> u8 {
    let wait = async |kind: SignalKind| match signal(kind) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(_) => std::future::pending().await,
    };
    let kind = tokio::select! {
        () = wait(SignalKind::terminate()) => SignalKind::terminate(),
        () = wait(SignalKind::interrupt()) => SignalKind::interrupt(),
        () = wait(SignalKind::hangup()) => SignalKind::hangup(),
    };
    u8::try_from(128 + kind.as_raw_value()).unwrap_or(1)
}

enum Service {
    Off,
    /// It has until this time, in seconds since 1970. The other caches share that limit.
    Starting(JoinHandle<Started>, u64),
    On,
}

struct Run<'a> {
    folder: &'a Folder,
    /// Where tt-cache is installed.
    home: &'a Path,
    turbo: Turbo<'a>,
    /// Copy the outputs to their real places.
    publish: bool,
    /// For every program that this run starts.
    vars: Vars,
    local_only: bool,
    started: Instant,
    /// Spent on tools, package stores and packages so far. The rest of the time before the build is what the keys cost.
    installing: Duration,
    service: Service,
    has_sccache: bool,
    /// Only the JavaScript packages that the tasks need are installed.
    has_some_packages: bool,
    /// What pnpm noted about the lockfile, when the shared cache does not have it.
    checked_lockfile: Option<(Note, String)>,
    /// Finds the versions of the tools while other things go on. Its result is what changed, for the user.
    fingerprints: Option<Fingerprints>,
    /// Asks the slowest tools, from the start of the run.
    early: Option<JoinHandle<Option<Early>>>,
    /// What the run may cache was decided before the install, and nothing was installed since. It has the messages.
    decided: Option<Vec<String>>,
}

impl Run<'_> {
    async fn everything(&mut self) -> Result<u8, Failed> {
        self.prepare().await?;
        self.install().await?;
        self.decide().await?;
        self.start_caches().await;
        self.fingerprints_are_ready().await?;
        self.recall_refusals().await?;
        self.fit_time_limits().await;
        let code = self.build().await?;
        Ok(self.finish(code).await)
    }

    fn env(&self) -> Env {
        Env::from_vars(self.vars.iter())
    }

    async fn prepare(&mut self) -> Result<(), Failed> {
        self.folder.start_run().map_err(|why| Failed(2, why))?;
        for (name, value) in [("TURBO_TELEMETRY_DISABLED", "1"), ("DO_NOT_TRACK", "1"), ("TURBO_NO_UPDATE_NOTIFIER", "1")] {
            self.vars.set(name, value);
        }
        self.vars.set("TURBO_CACHE_DIR", self.folder.local().join("turbo-cache"));
        self.vars.set("TT_CACHE_TIMINGS_DIR", self.folder.timings());
        // in the key of the Rust tasks. sccache cannot cache incremental builds anyway
        self.vars.set("CARGO_INCREMENTAL", "0");
        // elsewhere an editor or a language server opens files too
        if cfg!(target_os = "linux") && self.vars.get(tt_cache_stage::WATCH).is_none() && !can_be_edited(&self.vars) {
            self.vars.set(tt_cache_stage::WATCH, "1");
        }
        OF_THE_SERVICE.iter().for_each(|name| self.vars.unset(name));
        // the generator already asks them about the projects
        self.folder.mark("tt-cache: tools of mise");
        let start = Instant::now();
        self.vars.apply(mise::for_checkout(self.folder.checkout()).await.map_err(|why| Failed(1, why))?);
        self.installing += start.elapsed();
        let (folder, vars) = (Folder::of(self.folder.checkout()), self.vars.clone());
        self.early = Some(tokio::spawn(async move { Early::ask(&folder, vars).await }));
        self.folder.mark("tt-cache: graph check");
        let env = self.env();
        let settings = env.path("TT_CACHE_STORAGE_FILE").unwrap_or_else(|| env.config_file("storage"));
        if env.get("TT_CACHE_STORAGE_URL").is_none() && File::open(settings).is_err() {
            eprintln!("tt-cache run: no TT_CACHE_STORAGE_URL -> local caches only");
        }
        let generator = Generator { home: self.home, folder: self.folder, vars: &self.vars };
        generator.bring_up_to_date().await.map_err(|why| Failed(2, why))?;
        self.folder.prune_dotnet_entries();
        if WritesFrom::parse(env.get("TT_CACHE_WRITE")).is_none() {
            self.start_service();
        }
        Ok(())
    }

    /// Turborepo, the package stores, and the JavaScript packages of the repository.
    async fn install(&mut self) -> Result<(), Failed> {
        self.folder.mark("tt-cache: turbo install check, package store restores");
        let start = Instant::now();
        let early = self.early.take();
        let (installed, restored) = tokio::join!(self.install_turbo(), self.restore_stores(early));
        self.installing += start.elapsed();
        (self.vars, self.fingerprints) = (restored.0, Some(restored.1));
        installed?;

        let Some(js) = self.javascript()? else {
            return Ok(());
        };
        self.folder.mark("tt-cache: is the js install needed");
        let packages = self.needed_packages(&js).await?;
        if matches!(packages, Packages::Nothing) {
            eprintln!("tt-cache: the cache has every task: {} install left out (TT_CACHE_INSTALL=always installs anyway)", js.manager);
            // nothing is built, so there is nothing to write
            self.vars.set("TT_CACHE_WRITE", "0");
            return self.folder.set_not_installed(true).map_err(|e| Failed(1, format!("cannot write the state of the run: {e}")));
        }
        self.folder.mark("tt-cache: js install");
        self.install_packages(&js, &packages).await
    }

    /// What installs the JavaScript packages. `None` when there is no lockfile.
    fn javascript(&self) -> Result<Option<JavaScript>, Failed> {
        let manifest = Manifest::read(self.folder).map_err(|why| Failed(2, why))?;
        let Some(js) = manifest.js.filter(|js| js.lockfile.is_some()) else {
            return Ok(None);
        };
        // the package.json of a repository in another language can be for its tools alone
        let is_needed = manifest.projects.values().any(|project| project.lang == "js" && !project.tasks.is_empty());
        let mut folders = std::env::split_paths(self.vars.get("PATH").unwrap_or_default());
        if !is_needed && !folders.any(|folder| folder.join(js.manager.name()).is_file()) {
            eprintln!("tt-cache: {} is not there: JavaScript packages not installed (no project of this repository is in JavaScript)", js.manager);
            return Ok(None);
        }
        Ok(Some(js))
    }

    async fn install_turbo(&self) -> Result<(), Failed> {
        if self.turbo.is_installed() {
            return Ok(());
        }
        eprintln!("tt-cache: installing Turborepo next to tt-cache ...");
        if self.turbo.install(&self.vars).await { Ok(()) } else { Err(Failed(1, "cannot install Turborepo".to_owned())) }
    }

    /// Returns the variables with the restored stores, and the search for the versions of the tools.
    async fn restore_stores(&self, early: Option<JoinHandle<Option<Early>>>) -> (Vars, Fingerprints) {
        let (env, mut vars) = (self.env(), self.vars.clone());
        if let Some(budget) = store::budget_for_all(&env).filter(|_| !self.local_only) {
            let (manifest, logs) = (self.folder.path().join("manifest.json"), self.folder.state());
            let restores = within(budget, |stop| async move { store::restore_all(&env, &manifest, &logs, &stop).await }).await;
            vars.apply(restores.unwrap_or_default());
        }
        // while other things go on, but not before the stores: a toolchain is looked up as the build will see it
        let (home, folder, seen) = (self.home.to_owned(), Folder::of(self.folder.checkout()), vars.clone());
        let fingerprints = tokio::spawn(async move {
            let early = match early {
                Some(early) => early.await.ok().flatten(),
                None => None,
            };
            tt_cache_plan::write_fingerprints(&home, &folder, &seen, early).await
        });
        (vars, fingerprints)
    }

    /// In CI, a run installs only what it needs: nothing when all of its tasks are in the shared cache, else the packages of the projects that it builds.
    async fn needed_packages(&mut self, js: &JavaScript) -> Result<Packages, Failed> {
        if !Decisions::of(self.folder.checkout(), self.vars.clone()).may_spare_install() {
            return Ok(Packages::All);
        }
        if self.has_every_task().await? {
            return Ok(Packages::Nothing);
        }
        // a build sees all packages, so its result would depend on which ones are there
        if !js.manager.is_strict() {
            return Ok(Packages::All);
        }
        // what a run puts in an empty store is saved for all runs with this lockfile
        if self.vars.get("pnpm_config_store_dir").is_some_and(|store| !has_files(Path::new(store))) {
            return Ok(Packages::All);
        }
        // Turborepo has made its plan by now, if it looked for the tasks
        if !self.turbo.has_plan() && !self.turbo.plan(&self.vars, SPARE_LIMIT).await {
            return Ok(Packages::All);
        }
        let plan = self.turbo.plan_file();
        let folders = self.plan(move |decisions| Ok(decisions.folders_to_install(&plan))).await;
        Ok(folders.ok().flatten().map_or(Packages::All, Packages::Of))
    }

    /// Whether the shared cache has all tasks of the run. This only looks which entries there are, and what is decided here is decided again later.
    async fn has_every_task(&mut self) -> Result<bool, Failed> {
        let env = self.env();
        let storage = if self.local_only { None } else { Job::open(&env).and_then(|job| remote::open(&env, &job).ok()) };
        let Some((storage, _)) = storage else { return Ok(false) };
        // next to the fingerprints: both take a while, and the install waits for them
        // as a run that installs nothing decides: it writes nothing either
        let mut vars = self.vars.clone();
        vars.set("TT_CACHE_WRITE", "0");
        let decisions = Decisions::of(self.folder.checkout(), vars).quietly();
        let decided = tokio::task::spawn_blocking(move || decisions.find_uncached().and_then(|()| decisions.may_write()).map(|_| decisions.unsaid()));
        self.fingerprints_are_ready().await?;
        let Ok(Ok(messages)) = decided.await else { return Ok(false) };
        if !self.turbo.plan(&self.vars, SPARE_LIMIT).await {
            return Ok(false);
        }
        let plan = self.turbo.plan_file();
        let found = match self.plan(move |decisions| Ok(decisions.hashes_that_spare_install(&plan))).await.and_then(|hashes| hashes) {
            Ok(hashes) => timeout(SPARE_LIMIT, has_all(&storage, &hashes)).await == Ok(true),
            Err(why) => {
                eprintln!("tt-cache: the JavaScript packages are needed: {why}");
                false
            }
        };
        self.decided = found.then_some(messages);
        Ok(found)
    }

    /// The cache did not have every task after all: an entry can be damaged, or gone since. Nothing was built yet.
    async fn install_after_all(&mut self) -> Result<(), Failed> {
        eprintln!("tt-cache: not every task came from the cache: installing the JavaScript packages now");
        self.folder.set_not_installed(false).map_err(|e| Failed(1, format!("cannot write the state of the run: {e}")))?;
        if let Some(js) = self.javascript()? {
            self.install_packages(&js, &Packages::All).await?;
        }
        self.decide().await
    }

    /// Never changes the lockfile.
    async fn install_packages(&mut self, js: &JavaScript, packages: &Packages) -> Result<(), Failed> {
        self.has_some_packages = matches!(packages, Packages::Of(_));
        let start = Instant::now();
        let missing_note = if js.manager == PackageManager::Pnpm { self.fetch_checked_lockfile().await? } else { None };
        let log = self.folder.state().join("js-install.log");
        let note = async |step: fn(&Checkout) -> Result<(), Error>| {
            if self.staging(move |checkout| step(checkout).map(|()| 0)).await != 0 {
                eprintln!("tt-cache: cannot tell what the install of the JavaScript packages built");
            }
        };
        let is_npm = js.manager == PackageManager::Npm;
        if is_npm && self.plan(|decisions| Ok(decisions.has_npm_packages())).await.map_err(|why| Failed(2, why))? {
            return Ok(());
        }
        note(tt_cache_stage::before_install).await;
        self.plan(Decisions::before_install).await.map_err(|why| Failed(2, why))?;
        self.plan(Decisions::forget_npm_packages).await.map_err(|why| Failed(2, why))?;
        let mut install = self.vars.command(js.manager.name(), self.folder.checkout());
        install.args(js.install(self.folder.checkout()));
        if let Packages::Of(folders) = packages {
            eprintln!("tt-cache: pnpm installs what {} package(s) of the workspace need (TT_CACHE_INSTALL=always installs all)", folders.len());
            // the dots: with the packages of the workspace that it needs
            install.args(folders.iter().map(
                |folder| {
                    if folder.is_empty() { "--filter={.}".to_owned() } else { format!("--filter={{{folder}}}...") }
                },
            ));
        }
        let status = match File::create(&log).and_then(|output| Ok((output.try_clone()?, output))) {
            Ok((out, err)) => install.stdout(out).stderr(err).status().await,
            Err(error) => Err(error),
        };
        if let Err(error) = &status {
            eprintln!("tt-cache: cannot start {}: {error}", js.manager);
        }
        if !status.is_ok_and(|status| status.success()) {
            show(&log);
            return Err(Failed(1, format!("{} install failed", js.manager)));
        }
        let checked_lockfile = missing_note.and_then(|note| note.read().map(|text| (note, text)));
        note(tt_cache_stage::after_install).await;
        self.plan(Decisions::after_install).await.map_err(|why| Failed(2, why))?;
        if is_npm {
            self.plan(Decisions::remember_npm_packages).await.map_err(|why| Failed(2, why))?;
        }
        // what the install scripts made is in the keys
        let _ = fs::remove_file(self.turbo.plan_file());
        let _ = fs::write(self.folder.state().join("js-install.sec"), format!("{:.2}", start.elapsed().as_secs_f64()));
        self.installing += start.elapsed();
        self.checked_lockfile = checked_lockfile;
        Ok(())
    }

    /// In CI, gets pnpm's note that it checked this lockfile. Returns the note when the cache does not have it.
    async fn fetch_checked_lockfile(&mut self) -> Result<Option<Note>, Failed> {
        if self.local_only || can_be_edited(&self.vars) {
            return Ok(None);
        }
        // these have the version of pnpm
        self.fingerprints_are_ready().await?;
        self.folder.mark("tt-cache: js install");
        let versions = tt_cache_run::files(&self.folder.path().join("state/fp"), ".json");
        let pnpm = versions.iter().find_map(|file| tt_cache_run::json(file)["tools"]["pnpm"].as_str().map(str::to_owned));
        let env = self.env();
        let salt = env.get("TT_CACHE_SALT").unwrap_or_default();
        let Some(note) = pnpm.and_then(|pnpm| Note::missing(self.folder.checkout(), &env.caches(), &pnpm, salt)) else { return Ok(None) };
        match with_storage(&env, async |storage, _, stop| note.fetch(&storage, &stop).await).await {
            Some(Ok(false)) => return Ok(Some(note)),
            Some(Ok(true)) => eprintln!("tt-cache: pnpm checked this lockfile in an earlier run"),
            Some(Err(why)) => eprintln!("tt-cache: pnpm's note of an earlier check of the lockfile is not used: {why}"),
            None => {}
        }
        Ok(None)
    }

    /// After [`Self::decide`]. Only trusted CI has a writer.
    async fn save_checked_lockfile(&self) {
        let Some((note, text)) = &self.checked_lockfile else { return };
        if self.local_only || WritesFrom::parse(self.vars.get("TT_CACHE_WRITE")).is_none() {
            return;
        }
        let saved = with_storage(&self.env(), async |storage, writer, stop| match writer {
            Some(writer) => note.store(&storage, &writer, text, &stop).await.map(|_| ()),
            None => Ok(()),
        })
        .await;
        if let Some(Err(why)) = saved {
            eprintln!("tt-cache: pnpm's note that it checked the lockfile was not uploaded: {why}");
        }
    }

    /// After the installs, because an install script can leave files that no task may read or that make the checkout unclean.
    async fn decide(&mut self) -> Result<(), Failed> {
        self.folder.mark("tt-cache: taint + clean-checkout checks");
        if let Some(messages) = self.decided.take() {
            messages.iter().for_each(|message| eprintln!("{message}"));
            return Ok(());
        }
        let may_write = self.plan(|decisions| decisions.find_uncached().and_then(|()| decisions.may_write())).await;
        if !may_write.map_err(|why| Failed(2, why))? {
            self.vars.set("TT_CACHE_WRITE", "0");
        }
        Ok(())
    }

    /// In the background, at most once.
    fn start_service(&mut self) {
        if self.local_only || !matches!(self.service, Service::Off) {
            return;
        }
        let env = self.env();
        let deadline = now() + env.number("TT_CACHE_BUDGET", 10);
        let env = env.with("TT_CACHE_OWNER_PID", std::process::id()).with("TT_CACHE_DEADLINE", deadline);
        self.service = Service::Starting(tokio::task::spawn_blocking(move || service::start(&env)), deadline);
    }

    /// Waits for the service. Returns the time limit that the other caches share with it.
    async fn service_is_ready(&mut self) -> Option<u64> {
        let Service::Starting(starting, deadline) = &mut self.service else { return None };
        let (started, deadline) = (starting.await.unwrap_or_default(), *deadline);
        let _ = fs::write(self.service_log(), started.said.iter().map(|line| format!("{line}\n")).collect::<String>());
        self.service = if started.changes.is_empty() { Service::Off } else { Service::On };
        self.vars.apply(started.changes);
        Some(deadline)
    }

    fn service_log(&self) -> PathBuf {
        self.folder.state().join("turbo-server.log")
    }

    async fn start_caches(&mut self) {
        self.folder.mark("tt-cache: cache start-up");
        if self.local_only {
            self.vars.set("TURBO_CACHE", "local:rw");
            return;
        }
        self.start_service();
        let deadline = self.service_is_ready().await.unwrap_or_else(now);
        self.leave_failed_storage();
        // what the Rust tasks replace in their paths
        self.vars.set("TT_CACHE_CHECKOUT", self.folder.checkout());
        self.has_sccache = true;
        let changes = sccache::start(&self.env().with("TT_CACHE_DEADLINE", deadline)).await;
        self.vars.apply(changes);
    }

    fn leave_failed_storage(&mut self) {
        if service::storage_is_down(&self.env()) {
            self.vars.set("TURBO_CACHE", "local:rw");
        }
    }

    async fn fingerprints_are_ready(&mut self) -> Result<(), Failed> {
        self.folder.mark("tt-cache: fingerprint wait");
        let Some(fingerprints) = self.fingerprints.take() else { return Ok(()) };
        let changes = fingerprints.await.unwrap_or_else(|error| Err(error.to_string()));
        changes.map_err(|why| Failed(1, format!("fingerprinting failed: {why}")))?.iter().for_each(|change| eprintln!("tt-cache: {change}"));
        Ok(())
    }

    /// A task whose outputs were refused before, with the same inputs, runs uncached from the start. That saves a second pass.
    async fn recall_refusals(&self) -> Result<(), Failed> {
        self.folder.mark("tt-cache: dry runs (refusals, remote sizes)");
        let known = fs::read_to_string(self.folder.state().join("refusals.json")).unwrap_or_default();
        if matches!(known.trim(), "" | "{}") {
            return Ok(());
        }
        if !self.turbo.plan(&self.vars, PLAN_LIMIT).await {
            eprintln!("tt-cache: turbo --dry failed: remembered refusals not applied (a refusal costs a retry)");
            return Ok(());
        }
        let plan = self.turbo.plan_file();
        self.plan(move |decisions| decisions.recall_refusals(&plan)).await.map_err(refusal_check_failed)
    }

    /// Turborepo has one time limit for all its downloads. It follows from the largest one that this run needs.
    async fn fit_time_limits(&mut self) {
        if !matches!(self.service, Service::On) || self.vars.get("TURBO_CACHE") == Some("local:rw") {
            return;
        }
        let (start, env) = (Instant::now(), self.env());
        let limit = Duration::from_secs(Some(env.number("TT_CACHE_SIZE_BUDGET", 8)).filter(|seconds| *seconds > 0).unwrap_or(8));
        if self.turbo.has_plan() || self.turbo.plan(&self.vars, limit).await {
            let sizes = service::sizes(&env, &self.turbo.planned_hashes(), limit.saturating_sub(start.elapsed())).await;
            append(&self.service_log(), &format!("tt-cache service: {}\n", sizes.said));
            self.vars.apply(sizes.changes);
        }
        let limit_of = |name| self.vars.get(name).unwrap_or("?");
        eprintln!(
            "tt-cache: remote request timeout {}s, upload {}s (sized in {:.1}s)",
            limit_of("TURBO_REMOTE_CACHE_TIMEOUT"),
            limit_of("TURBO_REMOTE_CACHE_UPLOAD_TIMEOUT"),
            start.elapsed().as_secs_f64()
        );
    }

    async fn build(&mut self) -> Result<u8, Failed> {
        self.folder.clear_reports().map_err(|e| Failed(1, format!("cannot clear the reports of Turborepo: {e}")))?;
        self.note_cache_mode("cache-mode-start");
        self.folder.mark("tt-cache: turbo run");
        let (before, start) = (self.started.elapsed().saturating_sub(self.installing), SystemTime::now());
        let (mut code, mut refused) = self.pass().await?;
        self.note_checksum_time(before, start);
        if code != 0 && self.folder.is_not_installed() {
            self.install_after_all().await?;
            (code, refused) = self.pass().await?;
        }
        self.folder.mark("tt-cache: artifact check");
        if refused && self.turbo.plan(&self.vars, PLAN_LIMIT).await {
            let plan = self.turbo.plan_file();
            if let Err(why) = self.plan(move |decisions| decisions.remember_refusals(&plan)).await {
                eprintln!("tt-cache: could not record the refusals: {why}");
            }
        }
        let mut check = self.check_outputs().await;
        if check == INVALID {
            if self.folder.is_not_installed() {
                self.install_after_all().await?;
            }
            eprintln!("tt-cache: rebuilding invalid artifact(s) once with --force (prerequisites first)");
            for id in fs::read_to_string(self.folder.state().join("invalid.txt")).unwrap_or_default().lines() {
                self.note_sources().await?;
                self.turbo.rebuild(&self.vars, id).await;
            }
            if fs::read_dir(self.folder.state().join("refused")).is_ok_and(|mut refused| refused.next().is_some()) {
                self.plan(Decisions::find_uncached).await.map_err(refusal_check_failed)?;
            }
            code = self.pass().await?.0;
            check = self.check_outputs().await;
        }
        if check != 0 {
            eprintln!("tt-cache: artifact check failed (rc={check}): the run is NOT successful");
        }
        if code != 0 && self.has_some_packages {
            eprintln!(
                "tt-cache: only the packages that these projects declare were installed. If a build misses one, declare it, or set TT_CACHE_INSTALL=always"
            );
        }
        Ok(if code == 0 { check.min(1) } else { code })
    }

    /// Runs the tasks. When the outputs of some may not be stored, a second time without the cache for these and what depends on them: nothing
    /// was handed to those. Returns the exit code, and whether that happened.
    async fn pass(&self) -> Result<(u8, bool), Failed> {
        self.note_sources().await?;
        let code = self.turbo.run(&self.vars).await;
        if !self.plan(|decisions| Ok(decisions.has_new_refusals())).await.map_err(refusal_check_failed)? {
            return Ok((code, false));
        }
        eprintln!("tt-cache: re-running refused tasks uncached");
        self.plan(Decisions::find_uncached).await.map_err(refusal_check_failed)?;
        self.note_sources().await?;
        Ok((self.turbo.run(&self.vars).await, true))
    }

    /// Turborepo makes the keys now. A task whose inputs are edited later must not be stored under its key.
    async fn note_sources(&self) -> Result<(), Failed> {
        if !can_be_edited(&self.vars) {
            return Ok(());
        }
        match self.staging(|checkout| tt_cache_stage::note_sources(checkout).map(|()| 0)).await {
            0 => Ok(()),
            code => Err(Failed(code, "cannot note the state of the sources".to_owned())),
        }
    }

    async fn check_outputs(&self) -> u8 {
        let Some(report) = self.folder.reports().pop() else {
            eprintln!("tt-cache: no turbo run summary: outputs not checked");
            return 1;
        };
        let publish = self.publish;
        self.staging(move |checkout| tt_cache_stage::check_report(checkout, &report, publish).map(|fine| if fine { 0 } else { INVALID })).await
    }

    /// A step that decides what this run may cache. It reads many files.
    async fn plan<T: Send + 'static>(&self, step: impl FnOnce(&Decisions) -> Result<T, String> + Send + 'static) -> Result<T, String> {
        let decisions = Decisions::of(self.folder.checkout(), self.vars.clone());
        tokio::task::spawn_blocking(move || step(&decisions)).await.unwrap_or_else(|error| Err(error.to_string()))
    }

    /// A step that works on the files of the checkout. Returns the exit code.
    async fn staging(&self, step: impl FnOnce(&Checkout) -> Result<u8, Error> + Send + 'static) -> u8 {
        let (folder, vars) = (self.folder.path().to_owned(), self.vars.clone());
        let step = tokio::task::spawn_blocking(move || {
            stage::exit_code(stage::open(&folder, &vars).map_err(Error::Fatal).and_then(|checkout| step(&checkout)))
        });
        step.await.unwrap_or(1)
    }

    /// The summary, and the uploads next to it. They never change the exit code.
    async fn finish(&mut self, code: u8) -> u8 {
        let stats = if self.has_sccache { sccache::stats(&self.env()).await } else { None };
        if let Some(stats) = stats {
            let _ = fs::write(self.folder.state().join("sccache-stats.json"), stats);
        }
        self.folder.mark("tt-cache: saves (start)");
        let saves = self.start_saves();
        let wall = self.started.elapsed().as_secs_f64();
        self.leave_failed_storage();
        self.note_cache_mode("cache-mode");
        self.staging(|checkout| tt_cache_stage::find_missed(checkout).map(|()| 0)).await;
        self.folder.mark("tt-cache: summary");
        let env = self.env();
        summary::print(&env, self.folder, Some(wall));
        if !saves.is_empty() {
            eprintln!("tt-cache: waiting (<= {}s) for the background saves ...", env.number("TT_CACHE_BACKGROUND_SAVE_BUDGET", 30));
        }
        let saves = async {
            for mut save in saves {
                let _ = save.wait().await;
            }
        };
        tokio::join!(saves, self.save_checked_lockfile());
        code
    }

    /// Processes of their own, which end themselves in time.
    fn start_saves(&self) -> Vec<Child> {
        if self.local_only || WritesFrom::parse(self.vars.get("TT_CACHE_WRITE")).is_none() {
            return Vec::new();
        }
        let (Ok(program), state) = (std::env::current_exe(), self.folder.state()) else {
            return Vec::new();
        };
        let own = |action: [&str; 2]| {
            let mut command = self.vars.command(&program, self.folder.checkout());
            command.args(action).stdin(Stdio::null());
            command
        };
        let mut stores = own(["store", "save-all"]);
        stores.arg(self.folder.checkout()).arg(self.folder.path().join("manifest.json")).arg(&state);
        let mut saves = vec![stores];
        // the new entries of the .NET compile cache. Only a solution build that is cached lists some
        let has_entries = fs::read_dir(state.join("dncache/spool")).is_ok_and(|mut entries| entries.next().is_some());
        if let Some(entries) = self.vars.get("TT_CACHE_DNCACHE_DIR").filter(|_| has_entries && self.vars.get("TT_CACHE_DNCACHE_WRITER") == Some("1"))
        {
            let mut dotnet = own(["dotnet", "save"]);
            dotnet.arg(state.join("dncache")).arg(entries);
            log_to(&mut dotnet, &state.join("dncache-save.log"));
            saves.push(dotnet);
        }
        saves.into_iter().filter_map(|mut save| save.spawn().ok()).collect()
    }

    /// How long it took until all keys were known, without the installs: `before` Turborepo started, and its own part. For the summary and the benchmark.
    fn note_checksum_time(&self, before: Duration, start: SystemTime) {
        if let Some(own) = self.folder.first_task_start().and_then(|first| first.duration_since(start).ok()) {
            let _ = fs::write(self.folder.state().join("checksums.sec"), format!("{:.2}", (before + own).as_secs_f64()));
        }
    }

    /// What Turborepo really uses, for the summary.
    fn note_cache_mode(&self, name: &str) {
        let mode = if self.local_only { "off" } else { self.vars.get("TURBO_CACHE").unwrap_or("local:rw") };
        let _ = fs::write(self.folder.state().join(name), format!("{mode}\n"));
    }

    async fn stop_caches(&mut self) {
        self.service_is_ready().await;
        // before the service, which its uploads need
        if self.has_sccache {
            sccache::stop(&self.env()).await;
        }
        if matches!(self.service, Service::On) {
            service::stop(&self.env().with("TT_CACHE_SIDECAR_LOG", self.folder.state().join("turbo-server-errors.log").display()));
        }
    }
}

/// For a small request. `None` without a shared cache, or when there was no answer in time.
async fn with_storage<T>(
    env: &Env,
    work: impl AsyncFnOnce(Storage, Option<Writer>, CancellationToken) -> Result<T, StorageError>,
) -> Option<Result<T, StorageError>> {
    let job = Job::open(env)?;
    let (storage, writer) = remote::open(env, &job).ok()?;
    let done = timeout(NOTE_LIMIT, work(storage, writer.ok(), CancellationToken::new())).await.ok()?;
    if done.as_ref().is_err_and(StorageError::is_outage) {
        job.mark_storage_down();
    }
    Some(done)
}

/// Stops at the first one that is not there.
async fn has_all(storage: &Storage, hashes: &[String]) -> bool {
    let has = async |hash: &String| match TurboHash::parse(hash) {
        Ok(hash) => matches!(storage.head(&ObjectName::turbo(&hash)).await, Ok(Some(_))),
        Err(_) => false,
    };
    stream::iter(hashes).map(has).buffer_unordered(16).all(async |found| found).await
}

fn refusal_check_failed(why: String) -> Failed {
    Failed(1, format!("refusal check failed: {why}"))
}

fn show(log: &Path) {
    if let Ok(mut file) = File::open(log) {
        let _ = io::copy(&mut file, &mut io::stderr());
    }
}

fn append(log: &Path, text: &str) {
    let _ = File::options().create(true).append(true).open(log).and_then(|mut file| io::Write::write_all(&mut file, text.as_bytes()));
}

fn log_to(command: &mut Command, log: &Path) {
    let file = File::options().create(true).append(true).open(log).and_then(|file| Ok((file.try_clone()?, file)));
    if let Ok((out, err)) = file {
        command.stdout(out).stderr(err);
    }
}

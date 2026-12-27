use std::{
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::Value;
use tt_cache_run::{Folder, Vars, json};

use crate::{
    VERSION,
    core_compile::CoreCompile,
    entries,
    files::{make_old, private_copy, short, write, write_named},
    git::{Tracked, owned},
    hooks::{Hook, compile},
    native::{Sources, not_used},
    plain, say,
    sdk::Sdk,
    task::Assembly,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cache {
    /// By the settings of the repository.
    Off,
    On,
    /// Also skips whole projects.
    WithProjects,
}

/// One solution build.
pub struct Build<'a> {
    /// The installation of tt-cache.
    pub home: &'a Path,
    /// This program.
    pub program: &'a Path,
    pub folder: Folder,
    /// The project of the task, as in the manifest.
    pub project: &'a str,
    pub vars: &'a Vars,
}

/// How the user turned the cache off, if at all.
struct Switch {
    off: Option<&'static str>,
    /// `TT_CACHE_OFF=1` must give the bytes of a cached build, for `tt-cache verify`. So the paths are still mapped, but nothing is looked up or saved.
    maps_paths: bool,
}

impl Switch {
    fn of(cache: Cache, vars: &Vars) -> Self {
        let (all, this) = (vars.get("TT_CACHE_OFF") == Some("1"), vars.get("TT_CACHE_DNCACHE") == Some("0"));
        let off = match cache {
            Cache::Off => Some("compile_cache = false"),
            _ => (all || this).then_some("TT_CACHE_OFF / TT_CACHE_DNCACHE=0"),
        };
        Self { off, maps_paths: cache != Cache::Off && all && !this }
    }
}

impl Build<'_> {
    /// The place for the files of this run.
    fn state(&self) -> PathBuf {
        self.folder.state().join("dncache")
    }

    fn entries(&self) -> PathBuf {
        self.vars.get("TT_CACHE_DNCACHE_DIR").map_or_else(|| self.folder.path().join(".dncache"), PathBuf::from)
    }

    /// Writes the files that add the cache to a build in the folder `at`. Returns the late one, `<name>.targets`. The early one is next to it, as
    /// `<name>.before.targets`. `None` when the build needs neither, and then this said why.
    pub async fn prepare(&self, at: &Path, cache: Cache) -> Option<PathBuf> {
        self.folder.mark(format!("{}#build: dncache prepare", self.project));
        let mut hook = self.cached(at, cache).await.unwrap_or_else(|why| {
            say(&format!("{why}: off"));
            None
        });
        // a local run: `tt-cache run` leaves this note
        if hook.is_none() && self.is_protected() {
            hook = self.guarded(at).await.map(Some).unwrap_or_else(|why| {
                say(&format!("git-tracked files are NOT protected from the compiler in this run ({why})"));
                None
            });
        }
        self.folder.mark(format!("{}#build: dotnet build", self.project));
        hook
    }

    /// After the build, also after one that failed: what it compiled is good.
    pub fn write_entries(&self) {
        self.folder.mark(format!("{}#build: dncache flush (entries)", self.project));
        if let Err(why) = entries::write_all(&self.state(), &self.entries()) {
            say(&format!("the new entries are not saved: {why}"));
        }
    }

    fn is_protected(&self) -> bool {
        self.folder.state().join("protect-tracked").is_file()
    }

    /// This build works on top of an earlier one.
    fn keeps_outputs(&self) -> bool {
        json(&self.folder.state().join("dev.json")).get(self.project).is_some()
    }

    /// Why the task of this build is not cached in this run.
    fn uncached(&self) -> Option<String> {
        let text = |value: &Value| value.as_str().filter(|why| !why.is_empty()).map(str::to_owned);
        let in_run = json(&self.folder.state().join("uncached.json"));
        text(&in_run[format!("@tt-cache/{}#build", self.project)])
            .or_else(|| text(&self.folder.manifest()["projects"][self.project]["uncached"]["build"]))
    }

    fn inherited(&self) -> Option<&str> {
        self.vars.get("CustomBeforeMicrosoftCommonTargets")
    }

    async fn cached(&self, at: &Path, cache: Cache) -> Result<Option<PathBuf>, String> {
        let switch = Switch::of(cache, self.vars);
        if let Some(why) = switch.off {
            say(&format!("off ({why})"));
            if !self.is_protected() && !switch.maps_paths {
                return Ok(None);
            }
        }
        if !cfg!(target_os = "linux") {
            return Err("Linux only".to_owned());
        }
        let sdk = Sdk::of(self.vars, at).await.ok_or("SDK not found")?;
        let core = CoreCompile::read(sdk.core_targets())?;
        let state = self.state();
        let failed = |e: io::Error| format!("cannot write to {}: {e}", state.display());
        fs::create_dir_all(&state).map_err(failed)?;
        let task = self.private(Assembly::CompileCache, &sdk).await?;
        let sources = Sources::of(self.home).map_err(|e| format!("cannot read the sources of the native library: {e}"))?;
        let native = if switch.off.is_none() { self.native(&sources).await } else { None };

        let (uncached, keeps_outputs) = (self.uncached(), self.keeps_outputs());
        let is_local = uncached.is_some() || keeps_outputs;
        if switch.off.is_none() {
            if keeps_outputs {
                say("developer mode: asked only where MSBuild would compile; local saves only, no uploads");
            } else if let Some(why) = &uncached {
                say(&format!("local saves only, no uploads: {}#build runs uncached ({why})", self.project));
            }
        }
        let token_file = self.vars.get("TT_CACHE_DNCACHE_TOKEN_FILE").unwrap_or_default();
        // without a token the service does not answer
        let remote = self.vars.get("TT_CACHE_DNCACHE_REMOTE").filter(|_| !token_file.is_empty()).unwrap_or_default();
        let text = |path: &Path| path.to_string_lossy().into_owned();
        // its name has the place of the SDK, so it is not in the key. What it does is: `_TtDncCode` and the targets of the SDK are
        let compile = write_named(&state, "compile-cache.corecompile", &compile(&core)).map_err(failed)?;
        let mut properties = vec![
            ("_TtDncCode", self.code(&sources).map_err(|e| format!("cannot read the sources of the task: {e}"))?),
            ("_TtDncRoot", format!("{}/", text(self.folder.checkout()).trim_end_matches('/'))),
            ("_TtDncLocal", text(&self.entries())),
            ("_TtDncReplace", if keeps_outputs { self.owned().await } else { String::new() }),
            ("_TtDncState", if switch.off.is_some() { String::new() } else { text(&state) }),
            ("_TtDncSpool", if is_local { String::new() } else { text(&state.join("spool")) }),
            ("_TtDncRemote", remote.to_owned()),
            ("_TtDncTokenFile", token_file.to_owned()),
            ("_TtDncDigests", text(&self.digests(cache).map_err(failed)?)),
            ("_TtDncDotnet", text(sdk.dotnet_root())),
            ("_TtDncMapOnly", switch.maps_paths.to_string()),
            ("_TtDncNative", native.as_deref().map(text).unwrap_or_default()),
            ("_TtDncCompile", text(&compile)),
            // also when it is empty: then nothing in the environment can set it
            ("_TtDncOff", switch.off.unwrap_or_default().to_owned()),
        ];
        if self.is_protected() {
            let Some(tracked) = Tracked::read(self.vars, self.folder.checkout()).await else {
                return self.guarded(at).await.map(Some);
            };
            let list = tracked.write(&state).map_err(failed)?;
            properties.extend([("_TtDncTracked", text(&list)), ("_TtDncTop", text(&tracked.top))]);
        }
        let is_whole = cache == Cache::WithProjects && switch.off.is_none() && !is_local && sdk.is_version_10();
        let plugin = if is_whole {
            self.private(Assembly::ProjectCache, &sdk).await.inspect_err(|why| say(&format!("no project cache: {why}"))).ok()
        } else {
            None
        };
        let hook = Hook { core: &core, task: &task, plugin: plugin.as_deref(), properties: &properties };
        let (late, early) = (hook.late(), hook.early(&compile, self.inherited()));
        let file = state.join(format!("compile-cache.{}.targets", short(format!("{late}{early}").as_bytes(), 12)));
        write_pair(&file, &late, &early).map_err(failed)?;
        if keeps_outputs || self.is_protected() {
            for file in [&compile, &file, &early_of(&file)] {
                make_old(file).map_err(failed)?;
            }
        }
        if switch.off.is_none() {
            let (remote, native) = (if remote.is_empty() { "" } else { "+ remote " }, if native.is_some() { "; native code" } else { "" });
            say(&format!("on ({}; local {remote}entries{native})", sdk.version()));
        }
        Ok(Some(file))
    }

    /// The hooks without our MSBuild task: nothing is cached, and the tracked files are still protected.
    async fn guarded(&self, at: &Path) -> Result<PathBuf, String> {
        let state = self.state();
        let failed = |e: io::Error| format!("cannot write to {}: {e}", state.display());
        fs::create_dir_all(&state).map_err(failed)?;
        // of a build that was interrupted
        for file in fs::read_dir(&state).into_iter().flatten().flatten() {
            if file.file_name().to_string_lossy().starts_with("writes.") {
                let _ = fs::remove_file(file.path());
            }
        }
        let tracked = Tracked::read(self.vars, self.folder.checkout()).await;
        let list = tracked.as_ref().map(|tracked| tracked.write(&state)).transpose().map_err(failed)?;
        let check = plain::check(self.program, &state, list.as_deref().zip(tracked.as_ref().map(|tracked| &*tracked.top)));
        // of an SDK that we do not understand, every CoreCompile is checked in front of it
        let core = Sdk::of(self.vars, at).await.and_then(|sdk| CoreCompile::read(sdk.core_targets()).ok());
        let copy = core.as_ref().map(|core| Ok((core, write_named(&state, "protect-tracked.corecompile", &plain::compile(core, &check))?)));
        let copy = copy.transpose().map_err(failed)?;
        let late = plain::late(&check);
        let early = plain::early(copy.as_ref().map(|(core, file)| (*core, &**file)), self.inherited());
        let file = state.join(format!("protect-tracked.{}.targets", short(format!("{late}{early}").as_bytes(), 12)));
        write_pair(&file, &late, &early).map_err(failed)?;
        for file in copy.iter().map(|(_, file)| file).chain([&file, &early_of(&file)]) {
            make_old(file).map_err(failed)?;
        }
        Ok(file)
    }

    /// A copy of the assembly for this run.
    async fn private(&self, assembly: Assembly, sdk: &Sdk) -> Result<PathBuf, String> {
        let (file, checksum) = assembly.build(self.home, sdk, self.vars).await?;
        let copy = private_copy(&file, &self.state(), &checksum).map_err(|e| format!("could not copy the MSBuild task: {e}"))?;
        copy.ok_or_else(|| "the MSBuild task changed after it was checked".to_owned())
    }

    /// A copy of the native library for this run.
    async fn native(&self, sources: &Sources) -> Option<PathBuf> {
        let (file, checksum) = sources.library(self.home, self.vars).await?;
        let copy = private_copy(&file, &self.state(), &checksum);
        let why = match copy {
            Ok(Some(copy)) => return Some(copy),
            Ok(None) => "it changed after it was checked".to_owned(),
            Err(error) => error.to_string(),
        };
        not_used(file.display(), &why);
        None
    }

    /// The code that decides what is in a key. An entry of other code must never match.
    fn code(&self, sources: &Sources) -> io::Result<String> {
        let mut code = format!("{VERSION}{}", sources.checksum()).into_bytes();
        for source in Assembly::CompileCache.sources(self.home) {
            code.extend(fs::read(source)?);
        }
        Ok(short(&code, 16))
    }

    /// The file with the names of the files that belong to the user: the task may replace outputs of an earlier build, but never one of these. Empty when Git
    /// cannot tell, and then the task replaces nothing.
    async fn owned(&self) -> String {
        let file = self.state().join("owned");
        let list = owned(self.vars, self.folder.checkout()).await;
        list.filter(|list| fs::write(&file, list).is_ok()).map(|_| file.to_string_lossy().into_owned()).unwrap_or_default()
    }

    /// Where the processes of one build share checksums. With the project cache one state folder can have several builds, so each gets its own.
    fn digests(&self, cache: Cache) -> io::Result<PathBuf> {
        let all = self.state().join("digests");
        if cache != Cache::WithProjects {
            return Ok(all);
        }
        fs::create_dir_all(&all)?;
        Ok(tempfile::Builder::new().prefix("").rand_bytes(16).tempdir_in(all)?.keep())
    }
}

fn early_of(late: &Path) -> PathBuf {
    late.with_extension("before.targets")
}

/// The step that imports them looks for the late one, so that comes last.
fn write_pair(file: &Path, late: &str, early: &str) -> io::Result<()> {
    write(&early_of(file), early.as_bytes())?;
    write(file, late.as_bytes())
}

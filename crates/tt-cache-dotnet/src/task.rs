//! The assemblies with our MSBuild tasks. The compiler of the SDK makes them once for each SDK, without packages and without a restore.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    time::Duration,
};

use tt_cache_run::Vars;

use crate::{
    files::{checksum, short, write},
    say,
    sdk::{Sdk, output},
};

/// Changes when the way to compile them does.
const VERSION: &str = "1";

#[derive(Clone, Copy)]
pub enum Assembly {
    CompileCache,
    ProjectCache,
}

impl Assembly {
    fn name(self) -> &'static str {
        match self {
            Self::CompileCache => "TtCompileCache",
            Self::ProjectCache => "TtProjectCache",
        }
    }

    /// `home` is the installation of tt-cache.
    pub fn sources(self, home: &Path) -> [PathBuf; 2] {
        let own = match self {
            Self::CompileCache => "TtCompileCache.cs",
            Self::ProjectCache => "ProjectCache.cs",
        };
        [own, "Native.cs"].map(|file| home.join("tt-dotnet").join(file))
    }

    /// The assembly in the cache of this user, and its checksum.
    pub async fn build(self, home: &Path, sdk: &Sdk, vars: &Vars) -> Result<(PathBuf, String), String> {
        let sources = self.sources(home);
        let mut key = format!("{VERSION}\0{}", sdk.folder().display()).into_bytes();
        for source in &sources {
            key.push(0);
            key.extend(fs::read(source).map_err(|e| format!("cannot read {}: {e}", source.display()))?);
        }
        let folder = user_cache(vars)?.join("dncache").join(short(&key, 24));
        let file = folder.join(format!("{}.dll", self.name()));
        if let Some(checksum) = intact(&file) {
            return Ok((file, checksum));
        }
        let failed = |e: std::io::Error| format!("cannot write to {}: {e}", folder.display());
        fs::create_dir_all(&folder).map_err(failed)?;
        let lock = File::create(folder.join(".lock")).map_err(failed)?;
        lock.lock().map_err(failed)?;
        // another build made it while we waited
        if let Some(checksum) = intact(&file) {
            return Ok((file, checksum));
        }
        if file.exists() {
            say("the cached MSBuild task is damaged: rebuilding it");
        }
        self.compile(&sources, &file, sdk, vars).await?;
        intact(&file).map(|checksum| (file, checksum)).ok_or_else(|| "the MSBuild task is damaged".to_owned())
    }

    async fn compile(self, sources: &[PathBuf], file: &Path, sdk: &Sdk, vars: &Vars) -> Result<(), String> {
        let compiler = sdk.folder().join("Roslyn/bincore/csc.dll");
        let mut msbuild = vec!["Microsoft.Build.Framework.dll", "Microsoft.Build.Utilities.Core.dll"];
        if matches!(self, Self::ProjectCache) {
            msbuild.push("Microsoft.Build.dll");
        }
        let msbuild: Vec<_> = msbuild.into_iter().map(|name| sdk.folder().join(name)).collect();
        let references = sdk.references();
        if references.is_empty() || !msbuild.iter().chain([&compiler]).all(|file| file.is_file()) {
            return Err(format!("SDK layout not recognised ({})", sdk.folder().display()));
        }
        let failed = |e: std::io::Error| format!("cannot write {}: {e}", file.display());
        // The file has its final name from the start. The name of the module is a part of the assembly's identity, and that is in every key.
        let folder = file.parent().unwrap_or(file);
        let new = tempfile::Builder::new().prefix("build.").tempdir_in(folder).map_err(failed)?;
        let made = new.path().join(file.file_name().unwrap_or_default());
        let with = |name: &str, value: &Path| {
            let mut option = std::ffi::OsString::from(name);
            option.push(value);
            option
        };
        let mut command = vars.command("dotnet", folder);
        command.arg("exec").arg(compiler);
        command.args([
            "-nologo",
            "-noconfig",
            "-target:library",
            "-optimize+",
            "-deterministic",
            "-langversion:latest",
            "-nullable:enable",
            "-nostdlib+",
        ]);
        command.arg(with("-out:", &made)).args(references.iter().chain(&msbuild).map(|file| with("-r:", file))).args(sources);
        if output(&mut command, Duration::from_secs(180)).await.is_none() || !made.is_file() {
            return Err("could not compile the MSBuild task".to_owned());
        }
        // the checksum never stands next to another assembly
        let _ = fs::remove_file(stamp(file));
        let checksum = checksum(&made).map_err(failed)?;
        fs::rename(made, file).map_err(failed)?;
        write(&stamp(file), format!("{checksum}\n").as_bytes()).map_err(failed)
    }
}

fn stamp(assembly: &Path) -> PathBuf {
    assembly.with_extension("dll.sha256")
}

/// The checksum of an assembly that is what the compiler wrote. MSBuild fails the whole build when it cannot load a task, so a damaged one is never used.
fn intact(assembly: &Path) -> Option<String> {
    let expected = fs::read_to_string(stamp(assembly)).ok()?;
    checksum(assembly).ok().filter(|found| found == expected.trim())
}

pub fn user_cache(vars: &Vars) -> Result<PathBuf, String> {
    let folder = vars.get("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| Some(Path::new(vars.get("HOME")?).join(".cache")));
    Ok(folder.ok_or("neither HOME nor XDG_CACHE_HOME is set")?.join("turboturbo"))
}

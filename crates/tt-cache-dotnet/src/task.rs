//! The assemblies with our MSBuild tasks. The compiler of the SDK makes them once for each SDK, without packages and without a restore. That takes more than a
//! second on a fresh machine, so the install package has the one of the compile cache, made with the oldest SDK that it is for. .NET loads it in newer ones too.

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

/// In an installation of tt-cache.
const BUNDLED: &str = "tt-dotnet/prebuilt/msbuild";
/// The oldest SDK that a bundled assembly can be for.
const OLDEST: u32 = 9;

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
        if let Some(bundled) = self.bundled(home, sdk)? {
            return Ok(bundled);
        }
        let folder = user_cache(vars)?.join("dncache").join(self.key(home, &sdk.folder().display().to_string())?);
        self.build_in(&folder, home, sdk, vars).await
    }

    /// Of these sources, made with this SDK or an older one.
    fn bundled(self, home: &Path, sdk: &Sdk) -> Result<Option<(PathBuf, String)>, String> {
        let Ok(newest) = sdk.major().parse::<u32>() else { return Ok(None) };
        for major in (OLDEST..=newest).rev() {
            let file = home.join(BUNDLED).join(self.key(home, &major.to_string())?).join(self.file());
            if let Some(checksum) = intact(&file) {
                return Ok(Some((file, checksum)));
            }
        }
        Ok(None)
    }

    /// For the install package, into the installation at `home`.
    pub async fn bundle(self, home: &Path, sdk: &Sdk, vars: &Vars) -> Result<PathBuf, String> {
        let folder = home.join(BUNDLED).join(self.key(home, &sdk.major())?);
        self.build_in(&folder, home, sdk, vars).await.map(|(file, _)| file)
    }

    fn file(self) -> String {
        format!("{}.dll", self.name())
    }

    fn key(self, home: &Path, sdk: &str) -> Result<String, String> {
        let mut key = format!("{VERSION}\0{sdk}").into_bytes();
        for source in self.sources(home) {
            key.push(0);
            key.extend(fs::read(&source).map_err(|e| format!("cannot read {}: {e}", source.display()))?);
        }
        Ok(short(&key, 24))
    }

    async fn build_in(self, folder: &Path, home: &Path, sdk: &Sdk, vars: &Vars) -> Result<(PathBuf, String), String> {
        let sources = self.sources(home);
        let file = folder.join(self.file());
        if let Some(checksum) = intact(&file) {
            return Ok((file, checksum));
        }
        let failed = |e: std::io::Error| format!("cannot write to {}: {e}", folder.display());
        fs::create_dir_all(folder).map_err(failed)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundled_assembly_is_for_its_sdk_and_newer_ones() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        fs::create_dir(home.join("tt-dotnet")).unwrap();
        Assembly::CompileCache.sources(home).iter().for_each(|source| fs::write(source, "code").unwrap());
        let found = |version: &str| Assembly::CompileCache.bundled(home, &Sdk::at(home.join("sdk").join(version))).unwrap().map(|(file, _)| file);
        let file = home.join(BUNDLED).join(Assembly::CompileCache.key(home, "10").unwrap()).join("TtCompileCache.dll");
        assert_eq!(found("10.0.100"), None);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        write(&file, b"assembly").unwrap();
        assert_eq!(found("10.0.100"), None, "nobody checked it");
        write(&stamp(&file), checksum(&file).unwrap().as_bytes()).unwrap();
        assert_eq!(["9.0.300", "10.0.100", "11.0.100-rc.1", "odd"].map(found), [None, Some(file.clone()), Some(file.clone()), None]);
        fs::write(&file, "damaged").unwrap();
        assert_eq!(found("10.0.100"), None);
        write(&stamp(&file), checksum(&file).unwrap().as_bytes()).unwrap();
        fs::write(home.join("tt-dotnet/Native.cs"), "other code").unwrap();
        assert_eq!(found("10.0.100"), None);
    }
}

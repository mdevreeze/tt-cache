use std::{
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use tokio::{process::Command, time::timeout};
use tt_cache_run::Vars;

/// An installed .NET SDK.
pub struct Sdk {
    folder: PathBuf,
}

/// `None` when the program fails, or takes too long.
pub async fn output(command: &mut Command, limit: Duration) -> Option<Output> {
    let output = command.stdin(Stdio::null()).kill_on_drop(true).output();
    timeout(limit, output).await.ok()?.ok().filter(|output| output.status.success())
}

impl Sdk {
    /// The one that `dotnet build` uses in this folder: a `global.json` can choose it.
    pub async fn of(vars: &Vars, folder: &Path) -> Option<Self> {
        let ask = async |question| {
            let answer = output(vars.command("dotnet", folder).arg(question), Duration::from_secs(120)).await?;
            Some(String::from_utf8_lossy(&answer.stdout).into_owned())
        };
        let (version, all) = (ask("--version").await?, ask("--list-sdks").await?);
        // `10.0.401 [/usr/share/dotnet/sdk]`
        let place = all.lines().find_map(|line| line.trim().strip_prefix(version.trim())?.trim_start().strip_prefix('[')?.strip_suffix(']'))?;
        Some(Self::at(Path::new(place).join(version.trim()))).filter(|sdk| sdk.folder.is_dir())
    }

    pub fn at(folder: PathBuf) -> Self {
        Self { folder }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn version(&self) -> String {
        self.folder.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }

    pub fn major(&self) -> String {
        self.version().split('.').next().unwrap_or_default().to_owned()
    }

    pub fn is_version_10(&self) -> bool {
        self.major() == "10"
    }

    pub fn dotnet_root(&self) -> &Path {
        self.folder.ancestors().nth(2).unwrap_or(&self.folder)
    }

    pub fn core_targets(&self) -> PathBuf {
        self.folder.join("Roslyn/Microsoft.CSharp.Core.targets")
    }

    /// The assemblies to compile against for the runtime of this SDK. It has them itself, so nothing is downloaded.
    pub fn references(&self) -> Vec<PathBuf> {
        let (major, packs) = (self.major(), self.dotnet_root().join("packs/Microsoft.NETCore.App.Ref"));
        let of_version = |pack: PathBuf| {
            let name = pack.file_name()?.to_str()?.to_owned();
            let numbers: Vec<u32> = name.split(['.', '-']).take(3).map(|part| part.parse().unwrap_or(0)).collect();
            let folder = pack.join(format!("ref/net{major}.0"));
            (name.split('.').next() == Some(&major) && folder.is_dir()).then_some((numbers, name, folder))
        };
        let newest = fs::read_dir(packs).into_iter().flatten().flatten().filter_map(|pack| of_version(pack.path())).max();
        let files = newest.and_then(|(_, _, folder)| fs::read_dir(folder).ok()).into_iter().flatten().flatten().map(|file| file.path());
        let mut assemblies: Vec<_> = files.filter(|file| file.extension().is_some_and(|end| end == "dll")).collect();
        assemblies.sort();
        assemblies
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn the_sdk_that_dotnet_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("with space");
        for pack in ["10.0.2", "10.0.10", "9.0.99", "10.0.11-broken"] {
            let folder = root.join(format!("packs/Microsoft.NETCore.App.Ref/{pack}"));
            fs::create_dir_all(&folder).unwrap();
            if !pack.ends_with("broken") {
                let folder = folder.join(format!("ref/net{}.0", pack.split('.').next().unwrap()));
                fs::create_dir_all(&folder).unwrap();
                ["b.dll", "a.dll", "a.xml"].iter().for_each(|file| fs::write(folder.join(file), "").unwrap());
            }
        }
        fs::create_dir_all(root.join("sdk/10.0.401")).unwrap();
        let program = root.join("dotnet");
        let answers =
            format!("#!/bin/sh\n[ $1 = --version ] && echo 10.0.401 || printf '9.0.1 [/x]\\n10.0.40 [/y]\\n10.0.401 [{}/sdk]\\n'\n", root.display());
        fs::write(&program, answers).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let mut vars = Vars::inherited();
        vars.set("PATH", format!("{}:/usr/bin:/bin", root.display()));
        let sdk = Sdk::of(&vars, dir.path()).await.unwrap();
        assert_eq!((sdk.folder(), sdk.dotnet_root(), sdk.version()), (&*root.join("sdk/10.0.401"), &*root, "10.0.401".to_owned()));
        assert!(sdk.is_version_10());
        let references = root.join("packs/Microsoft.NETCore.App.Ref/10.0.10/ref/net10.0");
        assert_eq!(sdk.references(), [references.join("a.dll"), references.join("b.dll")]);
        vars.set("PATH", "/nonexistent");
        assert!(Sdk::of(&vars, dir.path()).await.is_none());
    }
}

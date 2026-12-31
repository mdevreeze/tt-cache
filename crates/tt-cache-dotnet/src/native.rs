//! The native library of the MSBuild task. It is optional: without it the task does the same work in C#.

use std::{
    env::consts::{ARCH, OS},
    fmt::Display,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::timeout;
use tt_cache_run::{Vars, json as read_json};

use crate::{
    files::{checksum, write},
    say,
    task::user_cache,
};

const LIBRARY: &str = if cfg!(target_os = "macos") { "libtt_dncache_native.dylib" } else { "libtt_dncache_native.so" };
const STAMP: &str = "tt-dncache-native.json";
/// Also in `Native.cs` and in `lib.rs` of the library.
const ABI: u32 = 4;

/// The sources of the library, in an installation of tt-cache. Their checksum is in every key, with and without the library, so that all machines agree.
pub struct Sources {
    folder: PathBuf,
    checksum: String,
}

impl Sources {
    pub fn of(home: &Path) -> io::Result<Self> {
        let folder = home.join("tt-dotnet/native");
        let mut modules: Vec<_> = fs::read_dir(folder.join("src"))?.flatten().map(|file| file.path()).collect();
        modules.retain(|file| file.extension().is_some_and(|end| end == "rs"));
        modules.sort();
        let mut hash = Sha256::new();
        for file in [folder.join("Cargo.toml"), folder.join("Cargo.lock")].into_iter().chain(modules) {
            let data = fs::read(&file)?;
            hash.update(format!("{}\0{}\0", file.strip_prefix(&folder).unwrap_or(&file).display(), data.len()));
            hash.update(data);
        }
        Ok(Self { folder, checksum: hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect() })
    }

    pub fn checksum(&self) -> &str {
        &self.checksum
    }

    fn stamp(&self) -> [(&'static str, Value); 3] {
        [("abi", json!(ABI)), ("source", json!(self.checksum)), ("target", json!(format!("{ARCH}-{OS}")))]
    }

    /// The checksum of a library that was built from these sources for this machine. `Err` is why it was not.
    pub fn check(&self, folder: &Path) -> Result<String, String> {
        let stamp = read_json(&folder.join(STAMP));
        if !stamp.is_object() {
            return Err("no readable stamped library".to_owned());
        }
        let start = |value: &Value| value.as_str().map_or(value.to_string(), |text| text.chars().take(16).collect());
        for (name, expected) in self.stamp() {
            if stamp[name] != expected {
                return Err(format!("its {name} is {}, this tt-cache needs {}", start(&stamp[name]), start(&expected)));
            }
        }
        let found = checksum(&folder.join(LIBRARY)).map_err(|e| format!("no readable stamped library: {e}"))?;
        if stamp["sha256"] == found { Ok(found) } else { Err("the library does not match its stamp".to_owned()) }
    }

    /// Builds a library with its stamp. Returns its checksum.
    pub async fn build(&self, to: &Path, vars: &Vars) -> Result<String, String> {
        let failed = |e: io::Error| format!("cannot write to {}: {e}", to.display());
        fs::create_dir_all(to).map_err(failed)?;
        let lock = File::create(to.join(".lock")).map_err(failed)?;
        lock.lock().map_err(failed)?;
        // always the same place, which nobody else uses under the lock: on macOS the library depends on it. An interrupted build leaves it
        let _ = fs::remove_dir_all(to.join("build"));
        let new = tempfile::Builder::new().prefix("build").rand_bytes(0).tempdir_in(to).map_err(failed)?;
        let mut cargo = vars.command("cargo", &self.folder);
        cargo.env_remove("CARGO_BUILD_TARGET").env_remove("CARGO_TARGET_DIR").kill_on_drop(true);
        cargo.args(["build", "--release", "--locked", "--target-dir"]).arg(new.path());
        let output = match timeout(Duration::from_secs(600), cargo.output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => return Err("no cargo".to_owned()),
            Ok(Err(e)) => return Err(format!("cargo did not start: {e}")),
            Err(_) => return Err("cargo took too long".to_owned()),
        };
        let library = new.path().join("release").join(LIBRARY);
        if !output.status.success() || !library.is_file() {
            let said = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let last: Vec<_> = said.lines().rev().take(3).collect();
            return Err(format!("cargo build failed: {}", last.into_iter().rev().collect::<Vec<_>>().join(" | ")));
        }
        let sum = checksum(&library).map_err(failed)?;
        let stamp = Value::Object(self.stamp().into_iter().chain([("sha256", json!(sum))]).map(|(name, value)| (name.to_owned(), value)).collect());
        // the stamp never stands next to another library
        let _ = fs::remove_file(to.join(STAMP));
        fs::rename(library, to.join(LIBRARY)).map_err(failed)?;
        write(&to.join(STAMP), format!("{stamp}\n").as_bytes()).map_err(failed)?;
        self.check(to)
    }

    /// The library that this run may load, and the checksum of what was checked: somebody can replace the file at any time.
    pub async fn library(&self, home: &Path, vars: &Vars) -> Option<(PathBuf, String)> {
        let mode = vars.get("TT_CACHE_DNCACHE_NATIVE");
        if mode == Some("0") {
            return None;
        }
        let found = |folder: &Path, checked: Result<String, String>| match checked {
            Ok(checksum) => Some((folder.join(LIBRARY), checksum)),
            Err(why) => {
                not_used(folder.display(), &why);
                None
            }
        };
        if let Some(given) = vars.get("TT_CACHE_DNCACHE_NATIVE_DIR") {
            return found(given.as_ref(), self.check(given.as_ref()));
        }
        // the one of the install package
        let bundled = home.join(format!("tt-dotnet/prebuilt/{ARCH}-{OS}"));
        if bundled.is_dir()
            && let Some(library) = found(&bundled, self.check(&bundled))
        {
            return Some(library);
        }
        let own = user_cache(vars).ok()?.join("dnnative").join(format!("{}-{ARCH}", &self.checksum[..24]));
        let checked = match self.check(&own) {
            Err(_) if mode == Some("build") => self.build(&own, vars).await,
            // nobody built one here: nothing to say
            Err(_) if !own.join(STAMP).exists() => return None,
            checked => checked,
        };
        found(&own, checked)
    }
}

pub fn not_used(library: impl Display, why: &str) {
    say(&format!("native code not used ({library}: {why})"));
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Sample {
        dir: tempfile::TempDir,
        sources: Sources,
        vars: Vars,
    }

    fn repository() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    impl Sample {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut vars = Vars::inherited();
            vars.set("XDG_CACHE_HOME", dir.path().join("user"));
            for name in ["TT_CACHE_DNCACHE_NATIVE", "TT_CACHE_DNCACHE_NATIVE_DIR"] {
                vars.unset(name);
            }
            Self { dir, sources: Sources::of(&repository()).unwrap(), vars }
        }

        fn artifact(&self, folder: &str, change: &[(&str, Value)]) -> PathBuf {
            let folder = self.dir.path().join(folder);
            fs::create_dir_all(&folder).unwrap();
            fs::write(folder.join(LIBRARY), "no library").unwrap();
            let mut stamp = json!({ "sha256": checksum(&folder.join(LIBRARY)).unwrap() });
            for (name, value) in self.sources.stamp().iter().chain(change) {
                stamp[*name] = value.clone();
            }
            fs::write(folder.join(STAMP), stamp.to_string()).unwrap();
            folder
        }

        async fn found(&self, set: &[(&str, &Path)]) -> Option<PathBuf> {
            let mut vars = self.vars.clone();
            set.iter().for_each(|(name, value)| vars.set(name, value));
            Some(self.sources.library(self.dir.path(), &vars).await?.0.parent()?.to_owned())
        }
    }

    #[test]
    fn only_a_library_of_these_sources() {
        let sample = Sample::new();
        let good = sample.artifact("good", &[]);
        assert_eq!(sample.sources.check(&good), Ok(checksum(&good.join(LIBRARY)).unwrap()));
        for (name, value, why) in [
            ("source", json!("0".repeat(64)), "its source is 0000000000000000, "),
            ("abi", json!(0), "its abi is 0, "),
            ("target", json!("riscv64-linux"), "its target"),
            ("sha256", json!("0"), "does not match"),
        ] {
            let result = sample.sources.check(&sample.artifact(name, &[(name, value)]));
            assert!(result.as_ref().unwrap_err().contains(why), "{result:?}");
        }
        fs::remove_file(good.join(STAMP)).unwrap();
        assert!(sample.sources.check(&good).is_err(), "nobody checked it");
    }

    #[tokio::test]
    async fn which_library_a_run_uses() {
        let sample = Sample::new();
        assert_eq!(sample.found(&[]).await, None);
        let own = sample.artifact(&format!("user/turboturbo/dnnative/{}-{ARCH}", &sample.sources.checksum[..24]), &[]);
        assert_eq!(sample.found(&[]).await, Some(own.clone()));
        let bundled = sample.artifact(&format!("tt-dotnet/prebuilt/{ARCH}-{OS}"), &[]);
        assert_eq!(sample.found(&[]).await, Some(bundled.clone()));
        let given = sample.artifact("given", &[]);
        assert_eq!(sample.found(&[("TT_CACHE_DNCACHE_NATIVE_DIR", &given)]).await, Some(given));
        assert_eq!(sample.found(&[("TT_CACHE_DNCACHE_NATIVE_DIR", Path::new("/nonexistent"))]).await, None, "and no other one");
        assert_eq!(sample.found(&[("TT_CACHE_DNCACHE_NATIVE", Path::new("0"))]).await, None);
        fs::write(bundled.join(LIBRARY), "damaged").unwrap();
        assert_eq!(sample.found(&[]).await, Some(own.clone()));
        fs::remove_dir_all(own).unwrap();
        let without_cargo = [("TT_CACHE_DNCACHE_NATIVE", Path::new("build")), ("PATH", Path::new("/nonexistent"))];
        assert_eq!(sample.found(&without_cargo).await, None);
    }

    #[test]
    fn the_checksum_covers_the_whole_library() {
        let sample = Sample::new();
        let (from, to) = (repository().join("tt-dotnet/native"), sample.dir.path().join("tt-dotnet/native"));
        fs::create_dir_all(to.join("src")).unwrap();
        for file in ["Cargo.toml", "Cargo.lock"] {
            fs::copy(from.join(file), to.join(file)).unwrap();
        }
        for file in fs::read_dir(from.join("src")).unwrap().flatten() {
            fs::copy(file.path(), to.join("src").join(file.file_name())).unwrap();
        }
        let sum = || Sources::of(sample.dir.path()).unwrap().checksum;
        let mut before = sum();
        assert_eq!(before, sample.sources.checksum);
        for file in ["src/hash.rs", "Cargo.lock"] {
            fs::write(to.join(file), fs::read_to_string(to.join(file)).unwrap() + "\n").unwrap();
            assert_ne!(before, sum(), "{file}");
            before = sum();
        }
    }

    #[test]
    fn everybody_has_the_same_abi() {
        let has = |file: &str, line: String| assert!(fs::read_to_string(repository().join(file)).unwrap().contains(&line), "{file}");
        has("tt-dotnet/native/src/lib.rs", format!("pub const ABI: u32 = {ABI};"));
        has("tt-dotnet/Native.cs", format!("public const int Abi = {ABI};"));
    }
}

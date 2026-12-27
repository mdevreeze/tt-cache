use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::LazyLock,
    time::Duration,
};

use futures_util::{StreamExt, stream};
use regex::Regex;
use rustix::system::uname;
use tokio::{sync::Mutex, time::timeout};
use tt_cache_run::Vars;

/// What a tool says about itself, by name.
pub type Versions = BTreeMap<String, String>;
/// A language, and the folder where the build runs. Settings there and above it choose the version: `rust-toolchain.toml`, `global.json` and others.
pub type Place = (String, PathBuf);

const ABSENT: &str = "absent";
const LIMIT: Duration = Duration::from_secs(30);
const SIDE_BY_SIDE: usize = 8;

static WORKLOAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9-]+ \S+/\S+").expect("a constant"));
static REVISION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Pkg\.Revision\s*=\s*(\S+)").expect("a constant"));
static JAVA_VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"JAVA_VERSION="([^"]+)""#).expect("a constant"));

/// The tools as the builds will find them, with the variables of this run.
pub struct Tools<'a> {
    vars: &'a Vars,
    /// Several pnpm processes at once can break its cache.
    pnpm: Mutex<()>,
}

impl<'a> Tools<'a> {
    pub fn of(vars: &'a Vars) -> Self {
        Self { vars, pnpm: Mutex::new(()) }
    }

    pub async fn versions(&self, places: BTreeSet<Place>) -> BTreeMap<Place, Versions> {
        let asked = stream::iter(places).map(async |place| (self.versions_in(&place.0, &place.1).await, place)).buffer_unordered(SIDE_BY_SIDE);
        let mut found: BTreeMap<_, _> = asked.map(|(versions, place)| (place, versions)).collect().await;
        self.add_dotnet_extras(&mut found).await;
        found
    }

    async fn versions_in(&self, language: &str, folder: &Path) -> Versions {
        let ask = async |command: &[&str]| self.ask(command, folder).await;
        let first = async |command: &[&str]| first_line(&ask(command).await);
        let versions = match language {
            "js" => {
                let _alone = self.pnpm.lock().await;
                vec![("node", first(&["node", "--version"]).await), ("pnpm", first(&["pnpm", "--version"]).await)]
            }
            "rust" => vec![("rustc", in_one_line(&ask(&["rustc", "-vV"]).await)), ("cargo", first(&["cargo", "--version"]).await)],
            "dotnet" => vec![("dotnet-sdk", first(&["dotnet", "--version"]).await)],
            "py" => {
                let found = first(&["uv", "python", "find"]).await;
                let python = if found == ABSENT { "python3" } else { &found };
                let version = ask(&[python, "-c", "import sys;print(sys.implementation.name, sys.version)"]).await;
                vec![("uv", first(&["uv", "--version"]).await), ("python", in_one_line(&version))]
            }
            _ => Vec::new(),
        };
        versions.into_iter().map(|(tool, version)| (tool.to_owned(), version)).collect()
    }

    /// The installed workloads decide what a build for Android or iOS makes. They belong to an SDK, not to a folder, and the question is slow.
    async fn add_dotnet_extras(&self, found: &mut BTreeMap<Place, Versions>) {
        let (mut of_sdk, android) = (BTreeMap::new(), android_sdk(self.vars));
        for ((_, folder), versions) in found.iter_mut().filter(|((language, _), _)| language == "dotnet") {
            let sdk = versions["dotnet-sdk"].clone();
            if !of_sdk.contains_key(&sdk) {
                of_sdk.insert(sdk.clone(), workloads(&self.ask(&["dotnet", "workload", "list"], folder).await));
            }
            versions.insert("workloads".to_owned(), of_sdk[&sdk].clone());
            versions.insert("android-sdk".to_owned(), android.clone());
        }
    }

    async fn ask(&self, command: &[&str], folder: &Path) -> String {
        let mut asked = self.vars.command(command[0], folder);
        asked.args(&command[1..]).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        let answer = match timeout(LIMIT, asked.output()).await {
            Ok(Ok(output)) if output.status.success() => String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            _ => String::new(),
        };
        if answer.is_empty() { ABSENT.to_owned() } else { answer }
    }

    /// The system that the outputs are for. Native code is linked with its C library.
    pub async fn platform(&self) -> Versions {
        let system = uname();
        let libc = in_one_line(&self.ask(&["getconf", "GNU_LIBC_VERSION"], Path::new("/")).await);
        let text = |name: &std::ffi::CStr| name.to_string_lossy().into_owned();
        [("system", text(system.sysname())), ("machine", text(system.machine())), ("libc", libc)].map(|(name, value)| (name.to_owned(), value)).into()
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}

fn in_one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The rows with a version, from a table for people.
fn workloads(table: &str) -> String {
    let rows = table.lines().map(in_one_line).filter(|row| row.to_lowercase().starts_with("workload version") || WORKLOAD.is_match(row));
    let rows: Vec<_> = rows.collect();
    if rows.is_empty() { "none".to_owned() } else { rows.join("; ") }
}

/// The packages that a .NET build for Android finds, not where they are: two machines with the same packages agree.
fn android_sdk(vars: &Vars) -> String {
    let folder = ["AndroidSdkDirectory", "ANDROID_HOME", "ANDROID_SDK_ROOT"].into_iter().find_map(|name| vars.get(name)).map(Path::new);
    let Some(folder) = folder.filter(|folder| folder.is_dir()) else { return ABSENT.to_owned() };
    let packages = |kind: &str| {
        let Ok(entries) = fs::read_dir(folder.join(kind)) else { return "none".to_owned() };
        let mut names: Vec<_> = entries.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        names.sort_unstable();
        names.join(",")
    };
    let version = |file: Option<PathBuf>, pattern: &Regex| match file.and_then(|file| fs::read_to_string(file).ok()) {
        Some(text) => pattern.captures(&text).map_or("?".to_owned(), |found| found[1].to_owned()),
        None => "none".to_owned(),
    };
    format!(
        "platforms={}; build-tools={}; platform-tools={}; jdk={}",
        packages("platforms"),
        packages("build-tools"),
        version(Some(folder.join("platform-tools/source.properties")), &REVISION),
        version(vars.get("JAVA_HOME").map(|java| Path::new(java).join("release")), &JAVA_VERSION)
    )
}

#[cfg(test)]
pub mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// Tools that say where they run, and count how often they are asked in `log`.
    pub fn fake(folder: &Path) -> Vars {
        for tool in ["node", "pnpm", "rustc", "cargo", "dotnet", "uv"] {
            let script = match tool {
                "dotnet" => {
                    "[ $1 = workload ] && printf 'Workload version: 10.0.1\\n\\nInstalled Workload Id   Manifest\\n-----\\nmaui-android   36.1/10.0.100\\nUse `dotnet workload search`\\n' || echo 10.0.405"
                }
                "uv" => "[ $1 = python ] && echo python-of-uv || echo 'uv 1'",
                _ => "echo \"$(basename $0) in $(basename $PWD)\"; echo more",
            };
            write_tool(folder, tool, &format!("echo \"$(basename $0) $*\" >> {}/log\n{script}", folder.display()));
        }
        write_tool(folder, "python-of-uv", "echo 'cpython 3.12\n[GCC]'");
        let mut vars = Vars::inherited();
        ["AndroidSdkDirectory", "ANDROID_HOME", "ANDROID_SDK_ROOT", "JAVA_HOME"].iter().for_each(|name| vars.unset(name));
        vars.set("PATH", format!("{}:/usr/bin:/bin", folder.display()));
        vars
    }

    pub fn write_tool(folder: &Path, name: &str, script: &str) {
        fs::write(folder.join(name), format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(folder.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[tokio::test]
    async fn versions_in_each_folder() {
        let (tools, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let vars = fake(tools.path());
        let place = |language: &str, folder: &str| {
            fs::create_dir_all(checkout.path().join(folder)).unwrap();
            (language.to_owned(), checkout.path().join(folder))
        };
        let places = [place("js", "web"), place("rust", "core"), place("py", "tool"), place("dotnet", "a"), place("dotnet", "b"), place("go", "x")];
        let found = Tools::of(&vars).versions(places.clone().into()).await;
        let versions = |at: usize| found[&places[at]].iter().map(|(tool, version)| format!("{tool}={version}")).collect::<Vec<_>>();
        assert_eq!(versions(0), ["node=node in web", "pnpm=pnpm in web"]);
        assert_eq!(versions(1), ["cargo=cargo in core", "rustc=rustc in core more"]);
        assert_eq!(versions(2), ["python=cpython 3.12 [GCC]", "uv=uv 1"]);
        assert_eq!(versions(3), ["android-sdk=absent", "dotnet-sdk=10.0.405", "workloads=Workload version: 10.0.1; maui-android 36.1/10.0.100"]);
        assert_eq!((versions(4), versions(5)), (versions(3), vec![]));
        let log = fs::read_to_string(tools.path().join("log")).unwrap();
        assert_eq!(log.matches("dotnet workload list").count(), 1, "once for each SDK");
    }

    #[tokio::test]
    async fn a_tool_that_is_missing_or_fails() {
        let tools = tempfile::tempdir().unwrap();
        let mut vars = Vars::inherited();
        vars.set("PATH", tools.path());
        write_tool(tools.path(), "node", "echo v1; exit 1");
        let place = ("js".to_owned(), tools.path().to_owned());
        let found = Tools::of(&vars).versions([place.clone()].into()).await;
        assert_eq!(found[&place].values().collect::<Vec<_>>(), [ABSENT, ABSENT]);
    }

    #[test]
    fn packages_for_android() {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["sdk/platforms/android-36", "sdk/platforms/android-35", "sdk/build-tools/36.0.0", "jdk"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        fs::write(dir.path().join("jdk/release"), "JAVA_VERSION=\"21.0.11\"\n").unwrap();
        let mut vars = fake(dir.path());
        vars.set("ANDROID_HOME", dir.path().join("sdk"));
        assert_eq!(android_sdk(&vars), "platforms=android-35,android-36; build-tools=36.0.0; platform-tools=none; jdk=none");
        vars.set("JAVA_HOME", dir.path().join("jdk"));
        assert!(android_sdk(&vars).ends_with("jdk=21.0.11"));
    }
}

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
use serde_json::Value;
use tokio::{process::Command, sync::Mutex, time::timeout};
use tt_cache_run::{Folder, Vars};

use crate::{javascript::PackageManager, manifest::Manifest};

/// What a tool says about itself, by name.
pub type Versions = BTreeMap<String, String>;
/// A language, and the folder where the build runs. Settings there and above it choose the version: `rust-toolchain.toml`, `global.json` and others.
pub type Place = (String, PathBuf);

const ABSENT: &str = "absent";
const LIMIT: Duration = Duration::from_secs(30);
const SIDE_BY_SIDE: usize = 8;

/// With these in a folder, node and the package manager can be other versions there and below it. The files are those of pnpm, Yarn, Bun, nvm, fnm, asdf, mise, proto and direnv.
const CHOOSES: [&str; 17] = [
    "pnpm-workspace.yaml",
    ".yarnrc.yml",
    ".yarnrc",
    ".bun-version",
    ".npmrc",
    ".nvmrc",
    ".node-version",
    ".tool-versions",
    ".mise.toml",
    ".mise.local.toml",
    "mise.toml",
    "mise.local.toml",
    ".mise",
    "mise",
    ".config/mise",
    ".prototools",
    ".envrc",
];
/// The same, in `package.json`. The last one is Volta's.
const CHOOSES_IN_PACKAGE: [&str; 4] = ["packageManager", "devEngines", "engines", "volta"];

static WORKLOAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9-]+ \S+/\S+").expect("a constant"));
static REVISION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Pkg\.Revision\s*=\s*(\S+)").expect("a constant"));
static JAVA_VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"JAVA_VERSION="([^"]+)""#).expect("a constant"));

/// Several processes of pnpm at once can break its cache.
pub static ALONE: Mutex<()> = Mutex::const_new(());

/// Where a run has its package stores. These change no version.
const STORES: [&str; 4] = ["npm_config_store_dir", "pnpm_config_store_dir", "UV_CACHE_DIR", "NUGET_PACKAGES"];

/// The versions of node and the package manager, asked at the start of a run: pnpm takes longer to answer than all files take to read.
pub struct Early {
    vars: Vars,
    manager: PackageManager,
    answers: Answers,
}

/// By the program, and the folder that chooses its version.
type Answers = BTreeMap<(&'static str, Option<PathBuf>), String>;

impl Early {
    /// For the projects that an earlier `tt-cache gen` found. `None` when there are none.
    pub async fn ask(folder: &Folder, vars: Vars) -> Option<Self> {
        let manifest = Manifest::read(folder).ok()?;
        let manager = manifest.js.as_ref()?.manager;
        let folders = manifest.projects.values().filter(|project| project.lang == "js").map(|project| folder.checkout().join(&project.dir));
        let places = folders.map(|folder| ("js".to_owned(), folder)).collect();
        let tools = Tools::of(&vars, manager, None);
        tools.versions(places).await;
        let answers = tools.answers.into_inner();
        Some(Self { vars, manager, answers })
    }

    /// Whether the tools would say the same with these variables.
    fn is_for(&self, vars: &Vars, manager: PackageManager) -> bool {
        let others = |vars: &Vars| vars.iter().filter(|(name, _)| !STORES.iter().any(|store| name == store)).collect::<Vec<_>>();
        self.manager == manager && others(&self.vars) == others(vars)
    }
}

/// The tools as the builds will find them, with the variables of this run.
pub struct Tools<'a> {
    vars: &'a Vars,
    manager: PackageManager,
    /// Of node and the package manager.
    answers: Mutex<Answers>,
}

impl<'a> Tools<'a> {
    pub fn of(vars: &'a Vars, manager: PackageManager, early: Option<Early>) -> Self {
        let answers = early.filter(|early| early.is_for(vars, manager)).map(|early| early.answers);
        Self { vars, manager, answers: Mutex::new(answers.unwrap_or_default()) }
    }

    pub async fn versions(&self, places: BTreeSet<Place>) -> BTreeMap<Place, Versions> {
        // starting a package manager takes a while, and a workspace can have a hundred packages
        let mut alike = BTreeMap::<_, Vec<_>>::new();
        for (language, folder) in places {
            let chosen_in = if language == "js" { chosen_in(&folder, "node") } else { Some(folder.clone()) };
            alike.entry((language, chosen_in)).or_default().push(folder);
        }
        let ask = async |((language, _), folders): ((String, _), Vec<PathBuf>)| (self.versions_in(&language, &folders[0]).await, language, folders);
        let asked: Vec<_> = stream::iter(alike).map(ask).buffer_unordered(SIDE_BY_SIDE).collect().await;
        let each = asked
            .into_iter()
            .flat_map(|(versions, language, folders)| folders.into_iter().map(move |folder| ((language.clone(), folder), versions.clone())));
        let mut found: BTreeMap<_, _> = each.collect();
        self.add_dotnet_extras(&mut found).await;
        found
    }

    async fn versions_in(&self, language: &str, folder: &Path) -> Versions {
        let ask = async |command: &[&str]| self.ask(command, folder).await;
        let first = async |command: &[&str]| first_line(&ask(command).await);
        let versions = match language {
            "js" => {
                let (node, manager) = tokio::join!(self.version_of("node", folder), self.version_of(self.manager.name(), folder));
                vec![("node", node), (self.manager.name(), manager)]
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

    /// Of node or the package manager: asked once for all folders with the same version.
    async fn version_of(&self, program: &'static str, folder: &Path) -> String {
        let key = (program, chosen_in(folder, program));
        let _alone = if program == "node" { None } else { Some(ALONE.lock().await) };
        if let Some(version) = self.answers.lock().await.get(&key) {
            return version.clone();
        }
        let version = first_line(&self.ask(&[program, "--version"], folder).await);
        self.answers.lock().await.insert(key, version.clone());
        version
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
        let libc = match macos().await {
            None => in_one_line(&self.ask(&["getconf", "GNU_LIBC_VERSION"], Path::new("/")).await),
            Some(macos) => macos,
        };
        let text = |name: &std::ffi::CStr| name.to_string_lossy().into_owned();
        [("system", text(system.sysname())), ("machine", text(system.machine())), ("libc", libc)].map(|(name, value)| (name.to_owned(), value)).into()
    }
}

/// `macos 15`, or `None` on another system. Its C library comes with it, and a program that is built on one version may not run on an older one.
pub async fn macos() -> Option<String> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let asked = Command::new("/usr/bin/sw_vers").arg("-productVersion").stdin(Stdio::null()).output().await.ok()?;
    let version = String::from_utf8(asked.stdout).ok()?;
    Some(format!("macos {}", version.trim().split('.').next().filter(|major| !major.is_empty())?))
}

/// The nearest folder, from this one upwards, that can choose the version of node or the package manager. Folders with the same one have the same version. The
/// `engines` of many packages name only node, and that chooses no package manager.
fn chosen_in(folder: &Path, program: &str) -> Option<PathBuf> {
    let counts = |package: &Value, name: &str| match &package[name] {
        Value::Object(engines) if name == "engines" && program != "node" => engines.keys().any(|engine| engine != "node"),
        value => !value.is_null(),
    };
    let chooses = |folder: &&Path| {
        let package = match fs::read_to_string(folder.join("package.json")) {
            // one that cannot be read may say anything
            Ok(text) => serde_json::from_str(text.trim_start_matches('\u{feff}'))
                .map_or(true, |package: Value| CHOOSES_IN_PACKAGE.iter().any(|name| counts(&package, name))),
            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
        };
        package || CHOOSES.iter().any(|name| folder.join(name).exists())
    };
    folder.ancestors().find(chooses).map(Path::to_owned)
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

    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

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
        let found = Tools::of(&vars, PackageManager::Pnpm, None).versions(places.clone().into()).await;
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
    async fn packages_that_cannot_differ_are_asked_once() {
        let (tools, checkout) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let vars = fake(tools.path());
        let write = |path: &str, text: &str| {
            let file = checkout.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        };
        write("package.json", r#"{"packageManager": "pnpm@10.1.0"}"#);
        ["a", "b", "own/x", "own/y", "volta", "broken"].iter().for_each(|folder| write(&format!("{folder}/package.json"), r#"{"name": "x"}"#));
        write("own/.nvmrc", "20");
        write("volta/package.json", r#"{"volta": {"node": "20.0.0"}}"#);
        write("broken/package.json", "{");
        write("engines/package.json", r#"{"engines": {"node": ">=20"}}"#);
        let folders = ["", "a", "b", "own/x", "own/y", "volta", "broken", "engines"].map(|folder| ("js".to_owned(), checkout.path().join(folder)));
        let found = Tools::of(&vars, PackageManager::Pnpm, None).versions(folders.clone().into()).await;
        let nodes = folders.clone().map(|place| found[&place]["node"].clone());
        let root = format!("node in {}", checkout.path().file_name().unwrap().to_string_lossy());
        assert_eq!(nodes, [&*root, &*root, &*root, "node in x", "node in x", "node in volta", "node in broken", "node in engines"]);
        assert_eq!(found[&folders[7]]["pnpm"], root.replace("node", "pnpm"), "`engines` with node alone chooses no pnpm");
        assert_eq!(fs::read_to_string(tools.path().join("log")).unwrap().matches("pnpm --version").count(), 4);
    }

    #[tokio::test]
    async fn versions_that_were_asked_early() {
        let sample = Sample::new(json!({ "web": { "lang": "js", "dir": "web" }, "core": { "lang": "rust", "dir": "core" } }));
        sample.write("web/package.json", "{}");
        let (tools, folder) = (tempfile::tempdir().unwrap(), &sample.decisions.folder);
        let (vars, place) = (fake(tools.path()), ("js".to_owned(), sample.dir.path().join("web")));
        assert!(Early::ask(folder, vars.clone()).await.is_none(), "without a package manager");
        let mut manifest = folder.manifest();
        manifest["js"] = json!({ "manager": "pnpm" });
        sample.write(".turboturbo/manifest.json", &manifest.to_string());
        let count = || fs::read_to_string(tools.path().join("log")).unwrap_or_default().matches("pnpm --version").count();
        for (name, manager, asked) in [
            ("pnpm_config_store_dir", PackageManager::Pnpm, 1),
            ("NODE_OPTIONS", PackageManager::Pnpm, 2),
            ("pnpm_config_store_dir", PackageManager::Bun, 1),
        ] {
            let early = Early::ask(folder, vars.clone()).await;
            let (before, mut vars) = (count() - 1, vars.clone());
            vars.set(name, "x");
            let found = Tools::of(&vars, manager, early).versions([place.clone()].into()).await;
            assert_eq!((found[&place]["node"].as_str(), count() - before), ("node in web", asked), "{name}");
        }
    }

    #[tokio::test]
    async fn a_tool_that_is_missing_or_fails() {
        let tools = tempfile::tempdir().unwrap();
        let mut vars = Vars::inherited();
        vars.set("PATH", tools.path());
        write_tool(tools.path(), "node", "echo v1; exit 1");
        let place = ("js".to_owned(), tools.path().to_owned());
        let found = Tools::of(&vars, PackageManager::Pnpm, None).versions([place.clone()].into()).await;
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

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tt_cache_model::{Digest, ObjectName, StoreKey};

use crate::{
    Tool,
    backend::{Origin, default_packages, origin, section},
    lock,
};

/// What an install on this computer depends on, apart from the lockfile.
pub struct Machine {
    /// `linux`
    pub system: String,
    /// `x86_64`
    pub processor: String,
    pub is_musl: bool,
    /// The distribution and its version, such as `ubuntu 24.04`. A tool that is built here is linked with its libraries.
    pub distribution: Option<String>,
    pub home: PathBuf,
    /// `mise settings --json`: what the configuration files set.
    pub settings: Value,
    /// The environment: mise reads settings from it, and compilers too.
    pub vars: Vec<(String, String)>,
}

/// Names the content of one tool's folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// For a folder that works at any path.
    pub anywhere: ObjectName,
    /// For one that has its own path in it. It only works at that path.
    pub here: ObjectName,
    /// It was made on a computer, and not only unpacked. So it needs the libraries of that one, and can have something private in it.
    pub is_built: bool,
    /// The file that mise keeps next to the versions of a tool, by its name. Outside the project, mise only knows from it what the folder is, and
    /// `mise prune` leaves alone what it does not know.
    pub record: String,
}

/// The name of [`Identity::record`].
pub const RECORD: &str = ".mise.backend.toml";

/// Settings of mise for all tools.
const SETTINGS: [&str; 4] = ["all_compile", "arch", "libc", "os"];
/// Settings of the compilers.
const COMPILERS: [&str; 7] = ["RUSTFLAGS", "CARGO_BUILD_TARGET", "CFLAGS", "CXXFLAGS", "LDFLAGS", "CGO_ENABLED", "GOFLAGS"];

impl Machine {
    /// `Err` says why mise must install the tool. `all` are the tools of the same configuration.
    pub fn identify(&self, tool: &Tool, all: &[Tool]) -> Result<Identity, String> {
        let file = lock::lockfile(&tool.source).ok_or("there is no mise.lock, run `mise lock`")?;
        let locked = lock::read(&file).ok_or("mise.lock is not readable")?;
        let entry = lock::entry(&locked, tool)?;
        let backend = entry.get("backend").and_then(Value::as_str).ok_or("mise.lock does not say where it is from")?;
        let origin = origin(backend)?;
        if let Some(file) = default_packages(backend).iter().find(|file| self.home.join(file).exists()) {
            return Err(format!("~/{file} adds packages to it"));
        }

        let platforms = self.platforms(entry)?;
        let (mut with, mut distribution) = (Value::Null, None);
        match origin {
            Origin::Download => {
                let is_checked = |platform: &Value| platform["checksum"].is_string() && platform["install"] != "source";
                if platforms.is_empty() || !platforms.values().all(is_checked) {
                    return Err("mise.lock has no download with a checksum for this computer".to_owned());
                }
            }
            Origin::Build { with: other } => {
                distribution = Some(self.distribution.as_ref().ok_or("this Linux distribution has no name and version")?);
                if let Some(other) = other {
                    let mut versions = all.iter().filter(|tool| tool.name == other);
                    let (Some(tool), None) = (versions.next(), versions.next()) else {
                        return Err(format!("it depends on {other}, and mise.toml does not have one version of that"));
                    };
                    with = json!([other, tool.version]);
                }
            }
        }

        let what = json!({
            "format": "tt-cache-mise-v1",
            "tool": tool.name,
            "version": tool.version,
            "backend": backend,
            "lock_options": entry.get("options"),
            "dependencies": [entry.get("aube").map(|graph| &graph["digest"]), entry.get("uv").map(|graph| &graph["digest"])],
            "platforms": platforms,
            "options": options(tool)?,
            "with": with,
            "distribution": distribution,
            "musl": self.is_musl,
            "settings": self.settings_of(section(backend)),
            "vars": self.vars_of(section(backend), matches!(origin, Origin::Build { .. })),
        });
        Ok(Identity {
            anywhere: self.name(&what)?,
            here: self.name(&json!([what, tool.path.to_str().ok_or("its path is not text")?]))?,
            is_built: matches!(origin, Origin::Build { .. }),
            // a JSON string is one in TOML, too
            record: format!("short = {}\nfull = {}\nexplicit_backend = true", json!(tool.name), json!(backend)),
        })
    }

    /// The entries for this system and processor. More than one when there are variants, such as `linux-x64-musl`.
    fn platforms(&self, entry: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let processor = match self.processor.as_str() {
            "x86_64" => "x64",
            "aarch64" => "arm64",
            other => return Err(format!("processor {other} is not supported")),
        };
        let own = format!("platforms.{}-{processor}", self.system);
        let is_own = |key: &str| key.strip_prefix(&own).is_some_and(|rest| rest.is_empty() || rest.starts_with('-'));
        Ok(entry.iter().filter(|(key, _)| is_own(key)).map(|(key, value)| (key.clone(), value.clone())).collect())
    }

    fn settings_of(&self, section: &str) -> Map<String, Value> {
        let settings = self.settings.as_object().into_iter().flatten();
        let counts =
            |name: &str| SETTINGS.contains(&name) || name == section || name.strip_prefix(section).is_some_and(|rest| rest.starts_with(['.', '_']));
        settings.filter(|(name, _)| counts(name)).map(|(name, value)| (name.clone(), value.clone())).collect()
    }

    fn vars_of(&self, section: &str, is_built: bool) -> Vec<&(String, String)> {
        let own = format!("MISE_{}_", section.to_uppercase());
        let is_setting = |name: &str| SETTINGS.iter().any(|setting| name == format!("MISE_{}", setting.to_uppercase()));
        let counts =
            |name: &str| (name.starts_with(&own) && !name.ends_with("_TOKEN")) || is_setting(name) || (is_built && COMPILERS.contains(&name));
        let mut vars: Vec<_> = self.vars.iter().filter(|(name, _)| counts(name)).collect();
        vars.sort();
        vars
    }

    fn name(&self, what: &Value) -> Result<ObjectName, String> {
        let inputs = Digest::from_bytes(Sha256::digest(what.to_string()).into());
        let key = StoreKey::new(&inputs, &self.system, &self.processor).map_err(|error| error.to_string())?;
        Ok(ObjectName::mise(&key))
    }
}

/// What the configuration says about the tool, apart from its version.
fn options(tool: &Tool) -> Result<Value, String> {
    if tool.source.extension() != Some("toml".as_ref()) {
        return Ok(Value::Null); // `.tool-versions` and the like have only versions
    }
    let config = lock::read(&tool.source).ok_or_else(|| format!("{} is not readable", file_name(&tool.source)))?;
    let mut options = match &config["tools"][&tool.name] {
        Value::Object(options) => options.clone(),
        Value::String(_) => return Ok(Value::Null),
        _ => {
            return Err(format!("{} has it in a form that tt-cache does not read", file_name(&tool.source)));
        }
    };
    options.remove("version");
    if options.contains_key("postinstall") {
        return Err("its `postinstall` can do anything".to_owned());
    }
    if options.is_empty() {
        return Ok(Value::Null);
    }
    let options = Value::Object(options);
    let text = options.to_string();
    if text.contains("{{") || text.contains("{%") {
        return Err("its options have a template".to_owned());
    }
    Ok(options)
}

fn file_name(path: &Path) -> std::borrow::Cow<'_, str> {
    path.file_name().unwrap_or_default().to_string_lossy()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCK: &str = r#"
        [[tools.node]]
        version = "24.1.0"
        backend = "core:node"
        specifiers = ["24"]
        [tools.node."platforms.linux-x64"]
        checksum = "sha256:aa"
        url = "https://nodejs.org/x.tar.gz"
        [tools.node."platforms.macos-arm64"]
        checksum = "sha256:bb"

        [[tools.jq]]
        version = "1.7"
        backend = "aqua:jqlang/jq"
        [tools.jq."platforms.linux-x64"]
        url = "https://github.com/x"

        [[tools."npm:prettier"]]
        version = "3.7.4"
        aube = { path = ".mise/locks/npm-prettier/3.7.4", digest = "sha256:cc" }
        backend = "npm:prettier"

        [[tools."cargo:just"]]
        version = "1.45.0"
        backend = "cargo:just"

        [[tools."pipx:black"]]
        version = "25.1.0"
        backend = "pipx:black"
    "#;
    const CONFIG: &str = r#"
        [tools]
        node = "24"
        jq = "1.7"
        "npm:prettier" = "3"
        "cargo:just" = "1"
        "pipx:black" = "25"
    "#;

    struct Case {
        dir: tempfile::TempDir,
        machine: Machine,
        root: &'static str,
    }

    impl Case {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let machine = Machine {
                system: "linux".into(),
                processor: "x86_64".into(),
                is_musl: false,
                distribution: Some("ubuntu 24.04".into()),
                home: dir.path().join("home"),
                settings: json!({}),
                vars: Vec::new(),
            };
            let case = Self { dir, machine, root: "/data" };
            case.write("mise.toml", CONFIG);
            case.write("mise.lock", LOCK);
            case
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::create_dir_all(self.dir.path().join(name).parent().unwrap()).unwrap();
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }

        fn of(&self, name: &str) -> Result<Identity, String> {
            let versions = [("node", "24.1.0"), ("jq", "1.7"), ("npm:prettier", "3.7.4"), ("cargo:just", "1.45.0"), ("pipx:black", "25.1.0")];
            let tools = versions.map(|(name, version)| Tool {
                name: name.into(),
                version: version.into(),
                path: format!("{}/installs/{}/{version}", self.root, name.replace(':', "-")).into(),
                source: self.dir.path().join("mise.toml"),
                is_installed: false,
            });
            self.machine.identify(tools.iter().find(|tool| tool.name == name).unwrap(), &tools)
        }

        fn why_not(&self, name: &str) -> String {
            self.of(name).unwrap_err()
        }
    }

    #[test]
    fn a_download_is_the_same_everywhere() {
        let mut case = Case::new();
        let node = case.of("node").unwrap();
        assert_eq!(node.record, "short = \"node\"\nfull = \"core:node\"\nexplicit_backend = true");
        assert!(node.anywhere.as_str().starts_with("mise/") && !node.is_built && node.anywhere != node.here);
        case.root = "/other";
        case.machine.distribution = None;
        case.machine.settings = json!({"lockfile": true, "cargo.binstall": false});
        case.machine.vars = vec![("MISE_JOBS".into(), "1".into()), ("MISE_NODE_AUTH_TOKEN".into(), "x".into()), ("RUSTFLAGS".into(), "-g".into())];
        case.write("mise.toml", &CONFIG.replace("node = \"24\"", "node = { version = \"24.1.0\" }"));
        case.write("mise.lock", &LOCK.replace("sha256:bb", "sha256:dd").replace("[\"24\"]", "[\"24.1\"]"));
        let other = case.of("node").unwrap();
        assert_eq!(other.anywhere, node.anywhere);
        assert_ne!(other.here, node.here);
    }

    #[test]
    fn what_changes_a_tool_changes_its_name() {
        let before = Case::new();
        let change = |change: &dyn Fn(&mut Case)| {
            let mut case = Case::new();
            change(&mut case);
            case
        };
        let node = |case: &Case| case.of("node").unwrap().anywhere;
        let just = |case: &Case| case.of("cargo:just").unwrap().anywhere;
        let prettier = |case: &Case| case.of("npm:prettier").unwrap().anywhere;
        for case in [
            change(&|case| case.write("mise.lock", &LOCK.replace("sha256:aa", "sha256:ab"))),
            change(&|case| case.write("mise.toml", &CONFIG.replace("node = \"24\"", "node = { version = \"24\", x = 1 }"))),
            change(&|case| case.machine.is_musl = true),
            change(&|case| case.machine.processor = "aarch64".into()).with_arm(),
            change(&|case| case.machine.settings = json!({"node": {"npm_shim": false}})),
            change(&|case| case.machine.settings = json!({"node.npm_shim": false})),
            change(&|case| case.machine.vars = vec![("MISE_NODE_NPM_SHIM".into(), "0".into())]),
            change(&|case| case.machine.vars = vec![("MISE_ALL_COMPILE".into(), "1".into())]),
        ] {
            assert_ne!(node(&case), node(&before));
        }
        for case in [
            change(&|case| case.machine.distribution = Some("debian 12".into())),
            change(&|case| case.machine.vars = vec![("RUSTFLAGS".into(), "-g".into())]),
        ] {
            assert_ne!(just(&case), just(&before));
        }
        assert_ne!(prettier(&change(&|case| case.write("mise.lock", &LOCK.replace("sha256:cc", "sha256:cd")))), prettier(&before));
    }

    impl Case {
        fn with_arm(self) -> Self {
            self.write("mise.lock", &LOCK.replace("macos-arm64", "linux-arm64"));
            self
        }
    }

    #[test]
    fn what_nobody_can_know_is_left_to_mise() {
        let case = Case::new();
        assert!(case.why_not("jq").contains("checksum"));
        assert!(case.why_not("pipx:black").contains("Python"));
        case.write("mise.lock", &LOCK.replace("24.1.0", "24.2.0"));
        assert!(case.why_not("node").contains("run `mise lock`"));
        case.write("mise.lock", &format!("{LOCK}\n[[tools.node]]\nversion = \"24.1.0\"\nbackend = \"core:node\"\noptions = {{ a = 1 }}"));
        assert!(case.why_not("node").contains("more than once"));
        case.write("mise.lock", &LOCK.replace("url = \"https://nodejs.org/x.tar.gz\"", "install = \"source\""));
        assert!(case.why_not("node").contains("checksum"));
        case.write("mise.lock", &LOCK.replace("cargo:just\"\n\n", "cargo:https://github.com/casey/just\"\n\n"));
        assert!(case.why_not("cargo:just").contains("Git"));
        case.write("mise.lock", &LOCK.replace("aqua:jqlang/jq", "asdf:x/y"));
        assert!(case.why_not("jq").contains("does not know"));

        case.write("mise.lock", LOCK);
        case.write("mise.toml", &CONFIG.replace("node = \"24\"", "node = { version = \"24\", postinstall = \"make\" }"));
        assert!(case.why_not("node").contains("postinstall"));
        case.write("mise.toml", &CONFIG.replace("node = \"24\"", "node = { version = \"24\", a = \"{{ env.X }}\" }"));
        assert!(case.why_not("node").contains("template"));
        case.write("mise.toml", &CONFIG.replace("node = \"24\"", "node = [\"24\", \"22\"]"));
        assert!(case.why_not("node").contains("form"));
        case.write("mise.toml", CONFIG);
        case.write("home/.default-npm-packages", "");
        assert!(case.why_not("node").contains(".default-npm-packages"));
        std::fs::remove_file(case.dir.path().join("mise.lock")).unwrap();
        assert!(case.why_not("jq").contains("no mise.lock"));
    }
}

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tt_cache_model::{Digest, ObjectName, StoreKey};

use crate::{
    Tool,
    backend::{Origin, origin, section},
    lock,
};

/// What an install on this computer depends on, apart from the lockfile.
pub struct Machine {
    /// `linux` or `macos`, as in the lockfile
    pub system: String,
    /// `x86_64`, `aarch64` or `arm64`, as the system says it
    pub processor: String,
    pub is_musl: bool,
    /// The distribution and its version, such as `ubuntu 24.04`, or `macos 15`. Tools are linked with its libraries.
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
    /// The file that mise keeps next to the versions of a tool, by its name. Outside the project, mise only knows from it what the folder is, and
    /// `mise prune` leaves alone what it does not know.
    pub record: String,
}

/// The name of [`Identity::record`].
pub const RECORD: &str = ".mise.backend.toml";

/// Settings of mise for all tools.
const SETTINGS: [&str; 4] = ["all_compile", "arch", "libc", "os"];
/// A file in the home folder with gems that mise adds to every new Ruby.
const DEFAULT_GEMS: &str = ".default-gems";
/// Settings of the compilers.
const COMPILERS: [&str; 7] = ["RUSTFLAGS", "CARGO_BUILD_TARGET", "CFLAGS", "CXXFLAGS", "LDFLAGS", "CGO_ENABLED", "GOFLAGS"];

impl Machine {
    /// `None` for a tool that mise only downloads. `Err` says why the cache cannot have the tool. `all` are the tools of the same configuration.
    pub fn identify(&self, tool: &Tool, all: &[Tool]) -> Result<Option<Identity>, String> {
        let file = lock::lockfile(&tool.source).ok_or("there is no mise.lock, run `mise lock`")?;
        let locked = lock::read(&file).ok_or("mise.lock is not readable")?;
        let entry = lock::entry(&locked, tool)?;
        let backend = entry.get("backend").and_then(Value::as_str).ok_or("mise.lock does not say where it is from")?;
        let platforms = self.platforms(entry)?;
        let Origin::Build { with: other } = origin(backend, &tool.version, &platforms)? else { return Ok(None) };
        if backend == "core:ruby" && self.home.join(DEFAULT_GEMS).exists() {
            return Err(format!("~/{DEFAULT_GEMS} adds packages to it"));
        }
        let distribution = self.distribution.as_ref().ok_or("this system has no name and version")?;
        let mut with = Value::Null;
        if let Some(other) = other {
            let mut versions = all.iter().filter(|tool| tool.name == other);
            let (Some(tool), None) = (versions.next(), versions.next()) else {
                return Err(format!("it depends on {other}, and mise.toml does not have one version of that"));
            };
            with = json!([other, tool.version]);
        }

        let what = json!({
            "format": "tt-cache-mise-v2",
            "tool": tool.name,
            "version": tool.version,
            "backend": backend,
            "lock_options": entry.get("options"),
            "platforms": platforms,
            "options": options(tool)?,
            "with": with,
            "distribution": distribution,
            "musl": self.is_musl,
            "settings": self.settings_of(section(backend)),
            "vars": self.vars_of(section(backend)),
        });
        Ok(Some(Identity {
            anywhere: self.name(&what)?,
            here: self.name(&json!([what, tool.path.to_str().ok_or("its path is not text")?]))?,
            // a JSON string is one in TOML, too
            record: format!("short = {}\nfull = {}\nexplicit_backend = true", json!(tool.name), json!(backend)),
        }))
    }

    /// The entries for this system and processor. More than one when there are variants, such as `linux-x64-musl`.
    fn platforms(&self, entry: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let processor = match self.processor.as_str() {
            "x86_64" => "x64",
            "aarch64" | "arm64" => "arm64",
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

    fn vars_of(&self, section: &str) -> Vec<&(String, String)> {
        let own = format!("MISE_{}_", section.to_uppercase());
        let is_setting = |name: &str| SETTINGS.iter().any(|setting| name == format!("MISE_{}", setting.to_uppercase()));
        let counts = |name: &str| (name.starts_with(&own) && !name.ends_with("_TOKEN")) || is_setting(name) || COMPILERS.contains(&name);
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
        [tools.node."platforms.linux-x64"]
        checksum = "sha256:aa"
        url = "https://nodejs.org/x.tar.gz"

        [[tools.ruby]]
        version = "3.4.1"
        backend = "core:ruby"
        specifiers = ["3.4"]
        [tools.ruby."platforms.linux-x64"]
        checksum = "sha256:aa"
        url = "https://cache.ruby-lang.org/pub/ruby/3.4/ruby-3.4.1.tar.gz"
        [tools.ruby."platforms.macos-arm64"]
        checksum = "sha256:bb"

        [[tools."gem:rake"]]
        version = "13.3.0"
        backend = "gem:rake"

        [[tools."cargo:just"]]
        version = "1.45.0"
        backend = "cargo:just"
    "#;
    const CONFIG: &str = r#"
        [tools]
        node = "24"
        ruby = "3.4"
        "gem:rake" = "13"
        "cargo:just" = "1"
    "#;

    type Change<'a> = &'a dyn Fn(&mut Case);

    struct Case {
        dir: tempfile::TempDir,
        machine: Machine,
        root: &'static str,
        ruby: &'static str,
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
            let case = Self { dir, machine, root: "/data", ruby: "3.4.1" };
            case.write("mise.toml", CONFIG);
            case.write("mise.lock", LOCK);
            case
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::create_dir_all(self.dir.path().join(name).parent().unwrap()).unwrap();
            std::fs::write(self.dir.path().join(name), text).unwrap();
        }

        fn identify(&self, name: &str) -> Result<Option<Identity>, String> {
            let versions = [("node", "24.1.0"), ("ruby", self.ruby), ("gem:rake", "13.3.0"), ("cargo:just", "1.45.0")];
            let tools = versions.map(|(name, version)| Tool {
                name: name.into(),
                version: version.into(),
                path: format!("{}/installs/{}/{version}", self.root, name.replace(':', "-")).into(),
                source: self.dir.path().join("mise.toml"),
                is_installed: false,
            });
            self.machine.identify(tools.iter().find(|tool| tool.name == name).unwrap(), &tools)
        }

        fn of(&self, name: &str) -> Identity {
            self.identify(name).unwrap().unwrap()
        }

        fn why_not(&self, name: &str) -> String {
            self.identify(name).unwrap_err()
        }
    }

    #[test]
    fn a_download_is_left_to_mise() {
        let case = Case::new();
        assert_eq!(case.identify("node"), Ok(None));
        for backend in ["npm:x", "pipx:x", "aqua:a/b", "github:a/b", "core:rust"] {
            case.write("mise.lock", &LOCK.replace("backend = \"cargo:just\"", &format!("backend = \"{backend}\"")));
            assert_eq!(case.identify("cargo:just"), Ok(None), "{backend}");
        }
        assert!(case.identify("ruby").unwrap().is_some());
        case.write(
            "mise.lock",
            &LOCK.replace("cache.ruby-lang.org/pub/ruby/3.4/ruby-3.4.1.tar.gz", "github.com/jdx/ruby/ruby-3.4.1.x86_64_linux.tar.gz"),
        );
        assert_eq!(case.identify("ruby"), Ok(None));
    }

    #[test]
    fn what_does_not_count() {
        let mut case = Case::new();
        let before = case.of("ruby");
        assert_eq!(before.record, "short = \"ruby\"\nfull = \"core:ruby\"\nexplicit_backend = true");
        assert!(before.anywhere.as_str().starts_with("mise/") && before.anywhere != before.here);
        case.root = "/other";
        case.machine.settings = json!({"lockfile": true, "cargo.binstall": false});
        case.machine.vars = vec![("MISE_JOBS".into(), "1".into()), ("MISE_RUBY_AUTH_TOKEN".into(), "x".into())];
        case.write("mise.toml", &CONFIG.replace("ruby = \"3.4\"", "ruby = { version = \"3.4.1\" }"));
        case.write("mise.lock", &LOCK.replace("sha256:bb", "sha256:dd").replace("[\"3.4\"]", "[\"3\"]"));
        let other = case.of("ruby");
        assert_eq!(other.anywhere, before.anywhere);
        assert_ne!(other.here, before.here);
    }

    #[test]
    fn what_changes_a_tool_changes_its_name() {
        let before = Case::new();
        let changes: [(&str, Change); 10] = [
            ("ruby", &|case| case.write("mise.lock", &LOCK.replace("sha256:aa", "sha256:ab"))),
            ("ruby", &|case| case.write("mise.toml", &CONFIG.replace("ruby = \"3.4\"", "ruby = { version = \"3.4\", x = 1 }"))),
            ("ruby", &|case| case.machine.is_musl = true),
            ("ruby", &|case| case.machine.processor = "aarch64".into()),
            ("ruby", &|case| case.machine.settings = json!({"ruby": {"ruby_install": true}})),
            ("ruby", &|case| case.machine.settings = json!({"ruby.ruby_install": true})),
            ("ruby", &|case| case.machine.vars = vec![("MISE_RUBY_INSTALL_OPTS".into(), "x".into())]),
            ("cargo:just", &|case| case.machine.distribution = Some("debian 12".into())),
            ("cargo:just", &|case| case.machine.vars = vec![("RUSTFLAGS".into(), "-g".into())]),
            ("gem:rake", &|case| case.ruby = "3.4.2"),
        ];
        for (index, (name, change)) in changes.into_iter().enumerate() {
            let mut case = Case::new();
            change(&mut case);
            assert_ne!(case.of(name).anywhere, before.of(name).anywhere, "{index}");
        }
    }

    #[test]
    fn what_nobody_can_know_is_not_cached() {
        let case = Case::new();
        case.write("mise.lock", &LOCK.replace("1.45.0", "1.46.0"));
        assert!(case.why_not("cargo:just").contains("run `mise lock`"));
        case.write("mise.lock", &format!("{LOCK}\n[[tools.\"cargo:just\"]]\nversion = \"1.45.0\"\nbackend = \"cargo:just\"\noptions = {{ a = 1 }}"));
        assert!(case.why_not("cargo:just").contains("more than once"));
        case.write("mise.lock", &LOCK.replace("backend = \"cargo:just\"", "backend = \"cargo:https://github.com/casey/just\""));
        assert!(case.why_not("cargo:just").contains("Git"));
        case.write("mise.lock", &LOCK.replace("backend = \"cargo:just\"", "backend = \"asdf:x/y\""));
        assert!(case.why_not("cargo:just").contains("does not know"));

        case.write("mise.lock", LOCK);
        for (config, why) in [
            ("{ version = \"1\", postinstall = \"make\" }", "postinstall"),
            ("{ version = \"1\", a = \"{{ env.X }}\" }", "template"),
            ("[\"1\", \"2\"]", "form"),
        ] {
            case.write("mise.toml", &CONFIG.replace("\"cargo:just\" = \"1\"", &format!("\"cargo:just\" = {config}")));
            assert!(case.why_not("cargo:just").contains(why));
        }
        case.write("mise.toml", CONFIG);
        case.write("home/.default-gems", "");
        assert!(case.why_not("ruby").contains(".default-gems"));
        std::fs::remove_file(case.dir.path().join("mise.lock")).unwrap();
        assert!(case.why_not("node").contains("no mise.lock"));
    }
}

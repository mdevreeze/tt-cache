use std::{collections::BTreeMap, ffi::OsString, path::PathBuf, str::FromStr};

/// The settings of this run, read once. An empty value counts as unset. Holds credentials, so it has no `Debug`.
#[derive(Default)]
pub struct Env(BTreeMap<String, String>);

/// What the caches need to know. Everything else in the environment stays behind.
const PREFIXES: [&str; 4] = ["TT_CACHE_", "GITHUB_", "SYSTEM_PULLREQUEST_", "TURBO_"];
const NAMES: [&str; 16] = [
    "TF_BUILD",
    "BUILD_REASON",
    "HOME",
    "RUNNER_TEMP",
    "TMPDIR",
    // where sccache and cargo are
    "PATH",
    "XDG_CACHE_HOME",
    "RUSTC_WRAPPER",
    // where the package managers keep their stores, and what changes the content of one
    "npm_config_store_dir",
    "UV_CACHE_DIR",
    "NUGET_PACKAGES",
    "UV_PYTHON_PREFERENCE",
    "UV_COMPILE_BYTECODE",
    "npm_config_node_linker",
    "pnpm_config_node_linker",
    "PNPM_NODE_LINKER",
];

impl Env {
    pub fn read() -> Self {
        Self::from_vars(std::env::vars_os())
    }

    pub fn from_vars(vars: impl Iterator<Item = (OsString, OsString)>) -> Self {
        let wanted = |name: &str| NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p));
        let pairs = vars.filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
        Self(pairs.filter(|(name, value)| wanted(name) && !value.is_empty()).collect())
    }

    pub fn with(mut self, name: &str, value: impl ToString) -> Self {
        self.0.insert(name.to_owned(), value.to_string());
        self
    }

    #[cfg(test)]
    pub fn of(pairs: &[(&str, &str)]) -> Self {
        Self(pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect())
    }

    /// A file with a `NAME=value` per line.
    pub fn from_lines(text: &str) -> Self {
        Self(text.lines().filter_map(|line| line.split_once('=')).map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned())).collect())
    }

    /// For the service process: its credentials arrive through a pipe, not through its environment.
    pub fn to_json(&self) -> String {
        serde_json::json!(self.0).to_string()
    }

    pub fn from_json(text: &str) -> Option<Self> {
        let map: BTreeMap<String, String> = serde_json::from_str::<serde_json::Map<_, _>>(text)
            .ok()?
            .into_iter()
            .filter_map(|(name, value)| Some((name, value.as_str()?.to_owned())))
            .collect();
        Some(Self(map))
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    pub fn owned(&self, name: &str) -> Option<String> {
        self.get(name).map(str::to_owned)
    }

    pub fn path(&self, name: &str) -> Option<PathBuf> {
        self.get(name).map(PathBuf::from)
    }

    /// `default` also stands in for a value that is no number.
    pub fn number<T: FromStr>(&self, name: &str, default: T) -> T {
        self.get(name).and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    /// A file of the user's own settings.
    pub fn config_file(&self, name: &str) -> PathBuf {
        self.path("HOME").unwrap_or_default().join(".config/turboturbo").join(name)
    }

    /// Where the programs of this user keep their caches.
    pub fn caches(&self) -> PathBuf {
        let usual = if cfg!(target_os = "macos") { "Library/Caches" } else { ".cache" };
        self.path("XDG_CACHE_HOME").unwrap_or_else(|| self.path("HOME").unwrap_or_default().join(usual))
    }
}

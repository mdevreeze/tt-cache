use std::{collections::BTreeMap, path::PathBuf, str::FromStr};

use crate::storage_names;

/// The settings of this run, read once. An empty value counts as unset. Holds credentials, so it has no `Debug`.
#[derive(Clone)]
pub struct Env(BTreeMap<String, String>);

/// What the cache service needs to know. Everything else in the environment stays behind.
const PREFIXES: [&str; 5] = ["TT_CACHE_", "AWS_", "GITHUB_", "SYSTEM_PULLREQUEST_", "TURBO_"];
const NAMES: [&str; 5] = ["TF_BUILD", "BUILD_REASON", "HOME", "RUNNER_TEMP", "TMPDIR"];

impl Env {
    pub fn read() -> Self {
        let wanted = |name: &str| NAMES.contains(&name) || PREFIXES.iter().any(|p| name.starts_with(p));
        let pairs = std::env::vars_os().filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
        storage_names::translate(Self(pairs.filter(|(name, value)| wanted(name) && !value.is_empty()).collect()))
    }

    #[cfg(test)]
    pub fn of(pairs: &[(&str, &str)]) -> Self {
        storage_names::translate(Self(pairs.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()))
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

    /// An empty value unsets it.
    pub fn set(&mut self, name: &str, value: &str) {
        if value.is_empty() {
            self.0.remove(name);
        } else {
            self.0.insert(name.to_owned(), value.to_owned());
        }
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
}

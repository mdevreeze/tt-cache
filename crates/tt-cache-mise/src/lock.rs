use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::Tool;

/// The lockfile for a configuration file: `mise.ci.lock` for `mise.ci.toml` when it is there, else `mise.lock` in the same folder.
pub(crate) fn lockfile(config: &Path) -> Option<PathBuf> {
    let name = config.file_name()?.to_str()?.trim_start_matches('.');
    let own = name.strip_suffix(".toml").map(|name| config.with_file_name(format!("{name}.lock")));
    own.into_iter().chain([config.with_file_name("mise.lock")]).find(|file| file.is_file())
}

pub(crate) fn read(file: &Path) -> Option<Value> {
    toml::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

/// The entry of exactly this version. The error is for the user.
pub(crate) fn entry<'a>(lock: &'a Value, tool: &Tool) -> Result<&'a Map<String, Value>, &'static str> {
    let entries = lock["tools"][&tool.name].as_array().into_iter().flatten();
    let mut same: Vec<_> =
        entries.filter_map(Value::as_object).filter(|entry| entry.get("version").and_then(Value::as_str) == Some(&tool.version)).collect();
    match (same.pop(), same.is_empty()) {
        (Some(entry), true) => Ok(entry),
        (Some(_), false) => Err("mise.lock has this version more than once, with other options"),
        (None, _) => Err("mise.lock does not have this version, run `mise lock`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_configuration_has_its_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name);
        assert_eq!(lockfile(&path("mise.toml")), None);
        for name in ["mise.lock", "mise.ci.lock"] {
            std::fs::write(path(name), "").unwrap();
        }
        for (config, lock) in [
            ("mise.toml", "mise.lock"),
            (".mise.toml", "mise.lock"),
            (".tool-versions", "mise.lock"),
            ("mise.ci.toml", "mise.ci.lock"),
            ("mise.dev.toml", "mise.lock"),
        ] {
            assert_eq!(lockfile(&path(config)), Some(path(lock)), "{config}");
        }
    }
}

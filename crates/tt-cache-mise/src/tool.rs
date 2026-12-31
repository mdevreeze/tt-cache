use std::path::PathBuf;

use serde_json::Value;

use crate::lock;

/// One version of a tool that the configuration asks for, as `mise ls --current --json` has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    /// As in the configuration: `node`, `npm:prettier`
    pub name: String,
    pub version: String,
    /// The folder that mise installs it in. With a lockfile, mise knows it before the install.
    pub path: PathBuf,
    /// The configuration file that asks for it.
    pub source: PathBuf,
    pub is_installed: bool,
}

impl Tool {
    /// What mise printed. Leaves out what does not have all of the above, such as a tool that an environment variable asks for.
    pub fn all(listed: &str) -> Option<Vec<Self>> {
        let listed: Value = serde_json::from_str(listed).ok()?;
        let tools = listed.as_object()?.iter().flat_map(|(name, versions)| {
            versions.as_array().into_iter().flatten().filter_map(|tool| {
                let text = |value: &Value| value.as_str().map(str::to_owned);
                Some(Self {
                    name: name.clone(),
                    version: text(&tool["version"])?,
                    path: text(&tool["install_path"])?.into(),
                    source: text(&tool["source"]["path"])?.into(),
                    is_installed: tool["installed"].as_bool()?,
                })
            })
        });
        Some(tools.collect())
    }

    /// mise installs it when it is first used, and not before.
    pub fn is_lazy(&self) -> bool {
        lock::read(&self.source).is_some_and(|config| !matches!(config["tools"][&self.name]["lazy"], Value::Null | Value::Bool(false)))
    }
}

impl std::fmt::Display for Tool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.name, self.version)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_mise_prints() {
        let printed = r#"{"node": [{"version": "24.12.0", "requested_version": "24", "install_path": "/d/installs/node/24.12.0",
            "source": {"type": "mise.toml", "path": "/r/mise.toml"}, "installed": false, "active": false}, {"version": "22.0.0"}]}"#;
        let tools = Tool::all(printed).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!((tools[0].to_string().as_str(), tools[0].is_installed), ("node@24.12.0", false));
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("mise.toml");
        std::fs::write(&source, "[tools]\nnode = { version = \"24\", lazy = true }\ngo = \"1\"\n").unwrap();
        let is_lazy = |name: &str| Tool { name: name.into(), source: source.clone(), ..tools[0].clone() }.is_lazy();
        assert_eq!((is_lazy("node"), is_lazy("go")), (true, false));
        assert_eq!((Tool::all("{}"), Tool::all("mise ERROR")), (Some(vec![]), None));
    }
}

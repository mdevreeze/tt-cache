use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::Path,
};

use tokio::process::Command;

/// What a cache wants to change in the environment of the tools.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Set(String, String),
    Unset(String),
}

impl Change {
    pub fn set(name: &str, value: impl ToString) -> Self {
        Self::Set(name.to_owned(), value.to_string())
    }

    pub fn unset(name: &str) -> Self {
        Self::Unset(name.to_owned())
    }
}

/// The environment that the programs of this run get. It changes during the run, unlike the environment of this process.
#[derive(Clone)]
pub struct Vars(BTreeMap<OsString, OsString>);

impl Vars {
    pub fn inherited() -> Self {
        Self(std::env::vars_os().collect())
    }

    pub fn iter(&self) -> impl Iterator<Item = (OsString, OsString)> {
        self.0.iter().map(|(name, value)| (name.clone(), value.clone()))
    }

    /// An empty value counts as unset.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(OsStr::new(name))?.to_str().filter(|value| !value.is_empty())
    }

    pub fn set(&mut self, name: &str, value: impl AsRef<OsStr>) {
        self.0.insert(name.into(), value.as_ref().to_owned());
    }

    pub fn unset(&mut self, name: &str) {
        self.0.remove(OsStr::new(name));
    }

    pub fn apply(&mut self, changes: impl IntoIterator<Item = Change>) {
        for change in changes {
            match change {
                Change::Set(name, value) => self.set(&name, value),
                Change::Unset(name) => self.unset(&name),
            }
        }
    }

    /// A program of this run in a folder. It is looked up in the `PATH` of this environment.
    pub fn command(&self, program: impl AsRef<OsStr>, folder: &Path) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(&self.0).env("PWD", folder).current_dir(folder);
        command
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_program_gets_these_variables_only() {
        let mut vars = Vars(BTreeMap::new());
        vars.set("PATH", "/usr/bin:/bin");
        vars.set("OLD", "1");
        vars.apply([Change::set("NEW", 2), Change::unset("OLD"), Change::set("EMPTY", "")]);
        assert_eq!((vars.get("NEW"), vars.get("OLD"), vars.get("EMPTY")), (Some("2"), None, None));
        let output = vars.command("env", Path::new("/")).output().await.unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "EMPTY=\nNEW=2\nPATH=/usr/bin:/bin\nPWD=/\n");
    }
}

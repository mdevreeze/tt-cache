//! What installs the JavaScript packages of a repository, and runs their scripts.

use std::{fmt, fs, path::Path, sync::LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What an install of Yarn leaves in the root. The lockfile and the settings decide what is in these, and they are in the keys.
pub const MADE_BY_YARN: [&str; 6] =
    [".pnp.cjs", ".pnp.loader.mjs", ".yarn/cache/**", ".yarn/unplugged/**", ".yarn/install-state.gz", ".yarn/build-state.yml"];

/// A variable in the settings of Yarn that has no value for when it is missing.
static VARIABLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").expect("a constant"));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Pnpm,
    Bun,
    Yarn,
    Npm,
}

impl PackageManager {
    /// The first one whose lockfile is there is used, when nothing names one.
    const ALL: [Self; 4] = [Self::Pnpm, Self::Bun, Self::Yarn, Self::Npm];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Bun => "bun",
            Self::Yarn => "yarn",
            Self::Npm => "npm",
        }
    }

    /// The first one that is there counts.
    fn lockfiles(self) -> &'static [&'static str] {
        match self {
            Self::Pnpm => &["pnpm-lock.yaml"],
            Self::Bun => &["bun.lock", "bun.lockb"],
            Self::Yarn => &["yarn.lock"],
            Self::Npm => &["npm-shrinkwrap.json", "package-lock.json"],
        }
    }

    /// Whether a package finds only the packages that it declares. The other package managers can put all of them in one folder at the root. There TypeScript, for
    /// example, reads the `@types` of every package in the workspace. So what one package gets depends on the whole lockfile, and on a whole install.
    pub fn is_strict(self) -> bool {
        self == Self::Pnpm
    }
}

impl fmt::Display for PackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How a repository installs its JavaScript packages.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JavaScript {
    pub manager: PackageManager,
    /// In the root. Without one nothing is installed.
    pub lockfile: Option<String>,
}

impl JavaScript {
    /// `None` when there is nothing to install. What `package.json` names counts before the lockfiles.
    pub fn find(root: &Path) -> Option<Self> {
        let package = fs::read_to_string(root.join("package.json")).ok();
        let lockfiles = lockfiles(root);
        if package.is_none() && lockfiles.is_empty() {
            return None;
        }
        let package = package.and_then(|text| serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()).unwrap_or_default();
        let first = lockfiles.first().map(|(manager, _)| *manager);
        let usual = if root.join("pnpm-workspace.yaml").is_file() { PackageManager::Pnpm } else { PackageManager::Npm };
        let manager = named(&package).or(first).unwrap_or(usual);
        let lockfile = lockfiles.into_iter().find(|(of, _)| *of == manager).map(|(_, name)| name.to_owned());
        Some(Self { manager, lockfile })
    }

    /// What the user should know: a lockfile that is missing, or one that is not used.
    pub fn warning(&self, root: &Path) -> Option<String> {
        let others: Vec<_> = lockfiles(root).into_iter().filter(|(manager, _)| *manager != self.manager).map(|(_, name)| name).collect();
        match &self.lockfile {
            None => Some(format!("{}: tt-cache never creates one in your checkout; js tasks refuse to run", self.missing())),
            Some(used) if !others.is_empty() => Some(format!(
                "{used} is used, and {} not: delete what is old, or name the package manager in `packageManager` of package.json",
                others.join(", ")
            )),
            Some(_) => None,
        }
    }

    /// `no yarn.lock`
    pub fn missing(&self) -> String {
        format!("no {}", self.manager.lockfiles().last().unwrap_or(&"lockfile"))
    }

    /// The command for a script of a package, for a shell. Yarn stops when a variable in its settings is missing. That is often the token of a registry,
    /// which no script needs, so the task gets an empty one.
    pub fn script(&self, name: &str, root: &Path) -> String {
        let settings =
            if self.manager == PackageManager::Yarn { fs::read_to_string(root.join(".yarnrc.yml")).unwrap_or_default() } else { String::new() };
        let mut names: Vec<_> = VARIABLE.captures_iter(&settings).map(|found| found[1].to_owned()).collect();
        names.sort_unstable();
        names.dedup();
        let empty: String = names.iter().map(|name| format!("{name}= ")).collect();
        format!("{empty}{} run {name}", self.manager)
    }

    /// The arguments of an install that never changes the lockfile.
    pub fn install(&self, root: &Path) -> &'static [&'static str] {
        match self.manager {
            PackageManager::Pnpm | PackageManager::Bun => &["install", "--frozen-lockfile"],
            PackageManager::Npm => &["ci", "--no-audit", "--no-fund"],
            PackageManager::Yarn if self.is_first_yarn(root) => &["install", "--frozen-lockfile", "--non-interactive"],
            PackageManager::Yarn => &["install", "--immutable"],
        }
    }

    /// The question where the downloaded packages are.
    pub fn store(&self, root: &Path) -> &'static [&'static str] {
        match self.manager {
            PackageManager::Pnpm => &["store", "path"],
            PackageManager::Npm => &["config", "get", "cache"],
            PackageManager::Yarn if self.is_first_yarn(root) => &["cache", "dir"],
            PackageManager::Yarn => &["config", "get", "cacheFolder"],
            PackageManager::Bun => &["pm", "cache"],
        }
    }

    /// Yarn 1 has other commands than the versions after it, and its own lockfile.
    fn is_first_yarn(&self, root: &Path) -> bool {
        let lockfile = self.lockfile.as_ref().and_then(|name| fs::read_to_string(root.join(name)).ok()).unwrap_or_default();
        !lockfile.lines().any(|line| line.starts_with("__metadata:"))
    }
}

/// Those in the root, one for each package manager.
fn lockfiles(root: &Path) -> Vec<(PackageManager, &'static str)> {
    let first = |manager: PackageManager| Some((manager, *manager.lockfiles().iter().find(|name| root.join(name).is_file())?));
    PackageManager::ALL.into_iter().filter_map(first).collect()
}

/// The one that `package.json` names.
fn named(package: &Value) -> Option<PackageManager> {
    let name = package["packageManager"].as_str().or(package["devEngines"]["packageManager"]["name"].as_str())?;
    let name = name.split('@').next()?;
    PackageManager::ALL.into_iter().find(|manager| manager.name() == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        files.iter().for_each(|(name, text)| fs::write(dir.path().join(name), text).unwrap());
        dir
    }

    #[test]
    fn which_one_a_repository_uses() {
        let found = |files: &[(&str, &str)]| {
            let root = root(files);
            let found = JavaScript::find(root.path())?;
            let warns = found.warning(root.path()).is_some();
            Some((found.manager.name(), found.lockfile, warns))
        };
        let expected = |name, lockfile: &str, warns| Some((name, Some(lockfile.to_owned()).filter(|name| !name.is_empty()), warns));
        assert_eq!(found(&[]), None);
        for (lockfile, name) in
            [("pnpm-lock.yaml", "pnpm"), ("bun.lock", "bun"), ("bun.lockb", "bun"), ("yarn.lock", "yarn"), ("package-lock.json", "npm")]
        {
            assert_eq!(found(&[(lockfile, ""), ("package.json", "{}")]), expected(name, lockfile, false));
        }
        let both = [("yarn.lock", ""), ("package-lock.json", "")];
        assert_eq!(found(&both), expected("yarn", "yarn.lock", true));
        for package in [r#"{ "packageManager": "npm@11.0.0" }"#, r#"{ "devEngines": { "packageManager": { "name": "npm" } } }"#] {
            assert_eq!(found(&[&both[..], &[("package.json", package)]].concat()), expected("npm", "package-lock.json", true));
        }
        assert_eq!(found(&[("yarn.lock", ""), ("package.json", r#"{ "packageManager": "bun@1.3.0" }"#)]), expected("bun", "", true));
        assert_eq!(found(&[("package.json", "{}")]), expected("npm", "", true));
        assert_eq!(found(&[("package.json", "{}"), ("pnpm-workspace.yaml", "")]), expected("pnpm", "", true));
    }

    #[test]
    fn commands_of_yarn() {
        for (lockfile, install) in [("# yarn lockfile v1\n", "--frozen-lockfile"), ("__metadata:\n  version: 8\n", "--immutable")] {
            let root = root(&[("yarn.lock", lockfile), (".yarnrc.yml", "a: \"${B}\"\nb: ${A} ${B}\nc: ${C:-x} ${D-}\n")]);
            let yarn = JavaScript::find(root.path()).unwrap();
            assert!(yarn.install(root.path()).contains(&install));
            assert_eq!(yarn.script("build", root.path()), "A= B= yarn run build");
        }
    }
}

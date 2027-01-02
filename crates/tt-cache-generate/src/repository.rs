use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::OnceLock,
    time::Duration,
};

use tokio::time::timeout;
use tt_cache_plan::{Decisions, JavaScript, files};
use tt_cache_run::Vars;

use crate::{
    dotnet::{Entry, Known},
    settings::Settings,
};

/// Most questions to a tool take a second. One that takes this long never ends.
const LIMIT: Duration = Duration::from_secs(120);

/// The checkout, as the generator looks at it.
pub struct Repository {
    /// Where tt-cache is installed.
    pub home: PathBuf,
    pub root: PathBuf,
    pub vars: Vars,
    pub settings: Settings,
    /// `Release`, or what `TT_CACHE_DOTNET_CONFIGURATION` says.
    pub configuration: String,
    pub javascript: Option<JavaScript>,
    /// The check before a run often needs none of what Git knows.
    git: Decisions,
    tracked: OnceLock<BTreeSet<String>>,
    known: OnceLock<BTreeSet<String>>,
    /// All files in folders that can hold sources, except those that `exclude` names. In order.
    pub sources: Vec<String>,
    /// What MSBuild said in earlier runs. Empty when everything has to be found out again.
    pub examined: Known,
}

/// What the generator has to say, next to the files.
#[derive(Debug, Default)]
pub struct Findings {
    /// With one of these, nothing is written.
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    /// What does not come from the metadata alone.
    pub notes: Vec<String>,
    /// Guesses that nothing was made from.
    pub suggestions: Vec<String>,
    /// What MSBuild said, by project file, for later runs.
    pub examined: BTreeMap<String, Entry>,
}

impl Repository {
    pub fn open(home: &Path, root: &Path, vars: &Vars) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|e| format!("{}: {e}", root.display()))?;
        let settings = Settings::read(&root)?;
        let git = Decisions::of(&root, vars.clone());
        let mut sources = Vec::new();
        files::walk(&root, "", &mut |entry| {
            if !entry.is_folder {
                sources.push(entry.path.clone());
            }
            can_have_sources(&entry.name) && !settings.excludes(&entry.path)
        });
        sources.sort_unstable();
        let configuration = vars.get("TT_CACHE_DOTNET_CONFIGURATION").unwrap_or("Release").to_owned();
        let javascript = JavaScript::find(&root);
        let (home, tracked, known) = (home.to_owned(), OnceLock::new(), OnceLock::new());
        Ok(Self { home, javascript, vars: vars.clone(), root, settings, configuration, git, tracked, known, sources, examined: Known::default() })
    }

    /// The files in Git.
    pub fn tracked(&self) -> &BTreeSet<String> {
        let list = || self.git.git(&["ls-files", "-z"]).unwrap_or_default();
        self.tracked.get_or_init(|| list().split_terminator('\0').map(str::to_owned).collect())
    }

    /// These, and new files that Git does not ignore.
    pub fn known(&self) -> &BTreeSet<String> {
        self.known.get_or_init(|| self.git.known_files())
    }

    pub fn path(&self, path: &str) -> PathBuf {
        if path.is_empty() { self.root.clone() } else { self.root.join(path) }
    }

    pub fn has(&self, path: &str) -> bool {
        self.path(path).is_file()
    }

    /// The path in the checkout, behind all links. `None` when it is outside.
    pub fn relative(&self, path: &Path) -> Option<String> {
        let path = real_path(path);
        path.strip_prefix(&self.root).ok()?.to_str().map(str::to_owned)
    }

    /// The sources with this name.
    pub fn named(&self, name: &str) -> impl Iterator<Item = &String> {
        self.sources.iter().filter(move |path| split(path).1 == name)
    }

    /// Whether Git has this file, or files in this folder.
    pub fn is_tracked(&self, path: &str) -> bool {
        self.tracked().contains(path) || self.tracked_in(path).next().is_some()
    }

    pub fn tracked_in(&self, folder: &str) -> impl Iterator<Item = &String> {
        below(self.tracked(), folder)
    }

    /// Whether the user has files in this folder.
    pub fn is_known_folder(&self, folder: &str) -> bool {
        below(self.known(), folder).next().is_some()
    }

    /// The files with one of these names in the folder and in all folders around it, the closest first.
    pub fn upwards(&self, folder: &str, names: &[&str]) -> Vec<String> {
        let folders = std::iter::successors(Some(folder), |folder| (!folder.is_empty()).then(|| split(folder).0));
        folders.flat_map(|folder| names.iter().map(move |name| files::join(folder, name))).filter(|path| self.has(path)).collect()
    }

    /// What a tool prints. `None` when it fails or is not there.
    pub async fn ask(&self, folder: &Path, program: &str, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Option<String> {
        let output = self.start(folder, program, args, &[]).await.ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub async fn start(
        &self,
        folder: &Path,
        program: &str,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
        vars: &[(&str, &str)],
    ) -> Result<Output, String> {
        let mut command = self.vars.command(program, folder);
        command.args(args).envs(vars.iter().copied()).stdin(Stdio::null()).kill_on_drop(true);
        let output = timeout(LIMIT, command.output()).await.map_err(|_| format!("{program} took more than {} seconds", LIMIT.as_secs()))?;
        output.map_err(|e| format!("cannot start {program}: {e}"))
    }

    pub fn has_program(&self, name: &str) -> bool {
        std::env::split_paths(self.vars.get("PATH").unwrap_or_default()).any(|folder| folder.join(name).is_file())
    }
}

pub fn can_have_sources(folder: &str) -> bool {
    !folder.starts_with('.') && !files::is_no_source(folder)
}

fn below<'a>(files: &'a BTreeSet<String>, folder: &str) -> impl Iterator<Item = &'a String> {
    let start = if folder.is_empty() { String::new() } else { format!("{folder}/") };
    files.range(start.clone()..).take_while(move |path| path.starts_with(&start))
}

/// The folder, and the name in it.
pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// The ending in small letters, with its dot. Empty when there is none.
pub fn ending(path: &str) -> String {
    let name = split(path).1;
    name.rfind('.').filter(|at| *at > 0).map_or_else(String::new, |at| name[at..].to_lowercase())
}

/// Without links, `.` and `..`. The end of the path does not have to exist.
fn real_path(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => drop(plain.pop()),
            part => plain.push(part),
        }
    }
    let there = plain.ancestors().find_map(|start| Some((start, start.canonicalize().ok()?)));
    match there {
        Some((start, real)) => {
            plain.strip_prefix(start).map_or(real.clone(), |rest| if rest.as_os_str().is_empty() { real } else { real.join(rest) })
        }
        None => plain,
    }
}

/// `None` when it is missing or broken.
pub fn read_toml(file: &Path) -> Option<toml::Table> {
    fs::read_to_string(file).ok()?.trim_start_matches('\u{feff}').parse().ok()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::tests::Sample;

    #[test]
    fn places() {
        let sample = Sample::new(&[("a/b/Cargo.toml", ""), ("a/x.txt", ""), ("x.txt", ""), ("bin/Cargo.toml", ""), (".hidden/Cargo.toml", "")]);
        symlink("a", sample.path("link")).unwrap();
        let repository = sample.repository();
        let relative = |path: &str| repository.relative(&repository.root.join(path));
        assert_eq!(relative("link/../a/./b"), Some("a/b".to_owned()));
        assert_eq!(relative("link/gone/x"), Some("a/gone/x".to_owned()));
        assert_eq!(relative("../x"), None);
        assert_eq!(relative("."), Some(String::new()));
        assert_eq!(repository.upwards("a/b", &["x.txt"]), ["a/x.txt", "x.txt"]);
        assert_eq!(repository.named("Cargo.toml").collect::<Vec<_>>(), ["a/b/Cargo.toml"]);
        assert!(repository.is_tracked("a/b") && repository.is_tracked("") && !repository.is_tracked("a/bc") && !repository.is_tracked("gone"));
        assert_eq!((ending("a.b/x.CS").as_str(), ending("a.b/x").as_str(), ending(".env").as_str()), (".cs", "", ""));
    }
}

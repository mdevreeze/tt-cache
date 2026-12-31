use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fmt, fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde::Deserialize;
use serde_json::Value;
use tt_cache_run::{Folder, Vars, json};

use crate::{
    archive::Limits,
    dir::Dir,
    error::{Result, stop},
    glob::Glob,
};

/// A checkout with a generated `.turboturbo/`.
pub struct Checkout {
    root: PathBuf,
    pub folder: Folder,
    /// For the programs that are started here.
    pub env: BTreeMap<OsString, OsString>,
    pub settings: Settings,
}

pub struct Settings {
    /// This program, for a step that is a process of its own.
    pub program: PathBuf,
    pub limits: Limits,
    /// How long processes of a build may go on after the build has returned.
    pub grace: Duration,
}

/// `project#task`, as Turborepo writes it without `@tt-cache/`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Task {
    pub project: String,
    pub name: String,
}

impl Task {
    pub fn new(project: &str, name: &str) -> Result<Self> {
        for part in [project, name] {
            let fits = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"._-".contains(&byte);
            if !part.bytes().all(fits) || !part.starts_with(|first: char| first.is_ascii_alphanumeric()) {
                stop!(Fatal, "bad slug {part:?}");
            }
        }
        Ok(Self { project: project.to_owned(), name: name.to_owned() })
    }

    /// The name of a file about it.
    pub fn file_name(&self) -> String {
        format!("{}.{}", self.project, self.name)
    }

    pub fn from_file_name(name: &str) -> Option<Self> {
        let (project, name) = name.rsplit_once('.')?;
        Self::new(project, name).ok()
    }

    /// Its name for Turborepo.
    pub fn id(&self) -> String {
        format!("@tt-cache/{self}")
    }

    /// Tasks of a project depend on each other in this order.
    pub fn order(&self) -> usize {
        ["build", "bundle", "test", "lint"].iter().position(|name| *name == self.name).unwrap_or(9)
    }
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.project, self.name)
    }
}

/// What the generator wrote about a project. Every map has the task as its key.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Project {
    pub lang: String,
    /// Relative to the checkout.
    pub dir: String,
    outputs: BTreeMap<String, Vec<Glob>>,
    /// Outputs that a correct build can leave out.
    optional: BTreeMap<String, Vec<String>>,
    modes: BTreeMap<String, Mode>,
    pub cwd: BTreeMap<String, String>,
    pub steps: BTreeMap<String, Vec<String>>,
    /// The name of a build folder that several tasks use, one at a time.
    pub shared: BTreeMap<String, String>,
    restores: BTreeMap<String, Vec<Restore>>,
    uncached: BTreeMap<String, Value>,
    /// Secret files that the user lets the build read.
    secret_sources: BTreeMap<String, Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The build writes to a folder of tt-cache.
    Redirect,
    /// The build writes in the project, as it does without tt-cache.
    #[serde(rename = "inplace")]
    InPlace,
}

/// The outputs of another task that a task reads: all of them, or those that match.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum Restore {
    All(String, String),
    Some(String, String, Vec<Glob>),
}

impl Restore {
    pub fn task(&self) -> Result<Task> {
        let (Self::All(project, name) | Self::Some(project, name, _)) = self;
        Task::new(project, name)
    }

    pub fn wants(&self, path: &str) -> bool {
        match self {
            Self::All(..) => true,
            Self::Some(_, _, globs) => globs.iter().any(|glob| glob.matches(path)),
        }
    }

    pub fn is_partial(&self) -> bool {
        matches!(self, Self::Some(..))
    }
}

impl Project {
    pub fn outputs(&self, task: &str) -> &[Glob] {
        self.outputs.get(task).map_or(&[], Vec::as_slice)
    }

    pub fn tasks_with_outputs(&self) -> impl Iterator<Item = &str> {
        self.outputs.iter().filter(|(_, globs)| !globs.is_empty()).map(|(task, _)| task.as_str())
    }

    pub fn is_optional(&self, task: &str, glob: &Glob) -> bool {
        self.optional.get(task).is_some_and(|optional| optional.contains(&glob.text))
    }

    /// Whether a copy for the other tasks of this run can miss declared outputs. The tasks that read a JavaScript package also find what it wrote elsewhere,
    /// because they read its real folder.
    pub fn is_read_in_place(&self, task: &str) -> bool {
        self.lang == "js" && self.is_in_place(task)
    }

    /// Whether a correct build has at least one output.
    pub fn must_have_outputs(&self, task: &str) -> bool {
        self.outputs(task).iter().any(|glob| !self.is_optional(task, glob))
    }

    pub fn is_in_place(&self, task: &str) -> bool {
        self.modes.get(task) == Some(&Mode::InPlace)
    }

    pub fn restores(&self, task: &str) -> &[Restore] {
        self.restores.get(task).map_or(&[], Vec::as_slice)
    }

    pub fn secret_sources(&self, task: &str) -> &[String] {
        self.secret_sources.get(task).map_or(&[], Vec::as_slice)
    }
}

impl Checkout {
    /// `path` is its `.turboturbo`.
    pub fn open(path: &Path, vars: &Vars, settings: Settings) -> io::Result<Self> {
        let path = path.canonicalize()?;
        let root = path.parent().filter(|_| path.ends_with(crate::FOLDER));
        let root = root.ok_or_else(|| io::Error::other(format!("{} is no {}", path.display(), crate::FOLDER)))?.to_owned();
        Ok(Self { folder: Folder::of(&root), root, env: vars.iter().collect(), settings })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// As text, for what is written down.
    pub fn root_text(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    pub fn open_root(&self) -> Result<Dir> {
        Ok(Dir::open(&self.root)?)
    }

    /// A folder in `.turboturbo`.
    pub fn generated(&self, path: &str) -> Result<Option<Dir>> {
        self.open_root()?.below(&format!("{}/{path}", crate::FOLDER))
    }

    /// The generated folder of a project.
    pub fn project_dir(&self, project: &str) -> Result<Dir> {
        match self.generated(&format!("pkgs/{project}"))? {
            Some(dir) => Ok(dir),
            None => stop!(Fatal, "no wrapper config for {project}"),
        }
    }

    /// A folder for what is not committed and in no key.
    pub fn local(&self, path: &str) -> Result<Dir> {
        let local = self.folder.local();
        let local = local.strip_prefix(&self.root).unwrap_or(&local).to_string_lossy();
        self.open_root()?.below_or_new(&format!("{local}/{path}"), 0o755)
    }

    pub fn state(&self, name: &str) -> PathBuf {
        self.folder.state().join(name)
    }

    pub fn project(&self, name: &str) -> Result<Project> {
        #[derive(Deserialize)]
        struct Package {
            tt: Project,
        }
        let read = || -> Option<Project> {
            let text = self.project_dir(name).ok()?.read("package.json").ok()?;
            Some(serde_json::from_slice::<Package>(&text).ok()?.tt)
        };
        match read() {
            Some(project) => Ok(project),
            None => stop!(Fatal, "no wrapper config for {name}"),
        }
    }

    pub fn project_names(&self) -> Vec<String> {
        let entries = fs::read_dir(self.folder.path().join("pkgs")).into_iter().flatten().flatten();
        let mut names: Vec<_> =
            entries.filter_map(|entry| entry.file_name().into_string().ok()).filter(|name| Task::new(name, "build").is_ok()).collect();
        names.sort_unstable();
        names
    }

    /// Not cached at all, or not in this run: it could read a secret, or its outputs were refused.
    pub fn is_uncached(&self, project: &Project, task: &Task) -> bool {
        project.uncached.get(&task.name).is_some_and(is_true) || self.is_uncached_in_this_run(task)
    }

    fn is_uncached_in_this_run(&self, task: &Task) -> bool {
        is_true(&json(&self.state("uncached.json"))[task.id()])
    }

    /// A build of a developer on top of the outputs that are there. Only when it is uncached: such outputs must never be stored.
    pub fn developer_build(&self, task: &Task) -> Option<Value> {
        let build = json(&self.state("dev.json"))[&task.project].take();
        (task.name == "build" && build.is_object() && self.is_uncached_in_this_run(task)).then_some(build)
    }

    /// Whether the outputs of this task were refused in this run.
    pub fn was_refused(&self, task: &Task) -> bool {
        self.state("refused").join(task.file_name()).is_file()
    }

    /// Whether nobody needs a copy of the outputs: the task is not cached, and whoever reads them does so where the build wrote them. That is a test
    /// task of a solution, which runs in the same folders. A copy of a large solution would cost gigabytes.
    pub fn needs_no_copy(&self, project: &Project, task: &Task) -> bool {
        project.is_in_place(&task.name) && self.is_uncached(project, task) && self.readers(task).all(|(in_place, partial)| in_place && partial)
    }

    /// For every task that reads the outputs of `task`: whether it runs in place, and whether it reads only some.
    fn readers(&self, task: &Task) -> impl Iterator<Item = (bool, bool)> {
        let projects = self.project_names().into_iter().filter_map(|name| self.project(&name).ok());
        projects.flat_map(|project| {
            let restores = project.restores.iter().flat_map(|(name, restores)| restores.iter().map(|restore| (project.is_in_place(name), restore)));
            let ours = restores.filter(|(_, restore)| restore.task().is_ok_and(|other| other == *task));
            ours.map(|(in_place, restore)| (in_place, restore.is_partial())).collect::<Vec<_>>()
        })
    }

    pub fn is_ci(&self) -> bool {
        let ci = self.env.get(OsStr::new("CI")).and_then(|value| value.to_str()).unwrap_or_default();
        !matches!(&*ci.trim().to_lowercase(), "" | "0" | "false")
    }

    pub fn command(&self, program: impl AsRef<OsStr>, folder: &Path) -> Command {
        let mut command = Command::new(program);
        command.env_clear().envs(&self.env).current_dir(folder);
        command
    }
}

fn is_true(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false)) && value != ""
}

#[cfg(test)]
pub mod tests {
    use std::process::Stdio;

    use serde_json::json;

    use super::*;

    /// A small checkout of its own.
    pub struct Sample {
        pub checkout: Checkout,
        dir: tempfile::TempDir,
    }

    impl Sample {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join(".turboturbo/pkgs")).unwrap();
            fs::create_dir_all(dir.path().join(".turboturbo/local/node_modules/state")).unwrap();
            let settings = Settings { program: "/bin/false".into(), limits: Limits::default(), grace: Duration::from_secs(1) };
            let checkout = Checkout::open(&dir.path().join(".turboturbo"), &Vars::inherited(), settings).unwrap();
            let sample = Self { checkout, dir };
            sample.git(&["init", "-q"]);
            sample.write(".gitignore", ".turboturbo/\ndist/\n");
            sample
        }

        pub fn path(&self, path: &str) -> PathBuf {
            self.dir.path().join(path)
        }

        pub fn write(&self, path: &str, text: &str) {
            fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
            fs::write(self.path(path), text).unwrap();
        }

        pub fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.path(path)).ok()
        }

        pub fn git(&self, args: &[&str]) {
            assert!(Command::new("git").arg("-C").arg(self.dir.path()).args(args).stdout(Stdio::null()).status().unwrap().success());
        }

        pub fn project(&self, name: &str, tt: &Value) {
            self.write(&format!(".turboturbo/pkgs/{name}/package.json"), &json!({ "tt": tt }).to_string());
        }

        /// What this run decided about its tasks.
        pub fn state(&self, name: &str, value: &Value) {
            fs::write(self.checkout.state(name), value.to_string()).unwrap();
        }
    }

    pub fn task(id: &str) -> Task {
        let (project, name) = id.split_once('#').unwrap();
        Task::new(project, name).unwrap()
    }

    #[test]
    fn names_of_tasks() {
        for bad in ["", "../x", "a/b", "-x", ".x", "A", "a b"] {
            assert!(Task::new(bad, "build").is_err() && Task::new("a", bad).is_err(), "{bad}");
        }
        let task = Task::new("dotnet-my.app", "build").unwrap();
        assert_eq!(Task::from_file_name(&task.file_name()), Some(task));
    }

    #[test]
    fn what_a_test_reads_in_place_needs_no_copy() {
        let sample = Sample::new();
        sample.project("s", &json!({ "outputs": { "build": ["bin/**"] }, "modes": { "build": "inplace" } }));
        let needs_no_copy = || sample.checkout.needs_no_copy(&sample.checkout.project("s").unwrap(), &task("s#build"));
        assert!(!needs_no_copy(), "it is cached");
        sample.state("uncached.json", &json!({ "@tt-cache/s#build": "a reason" }));
        assert!(needs_no_copy(), "nobody reads it");
        let reader = |mode: &str, restore: Value| {
            sample.project("c", &json!({ "modes": { "test": mode }, "restores": { "test": [restore] } }));
            needs_no_copy()
        };
        assert!(reader("inplace", json!(["s", "build", ["bin/**"]])));
        assert!(!reader("inplace", json!(["s", "build"])));
        assert!(!reader("redirect", json!(["s", "build", ["bin/**"]])));
        assert!(reader("redirect", json!(["other", "build"])));
    }

    #[test]
    fn a_developer_build_must_be_uncached() {
        let sample = Sample::new();
        sample.state("dev.json", &json!({ "s": { "stamped": true } }));
        assert!(sample.checkout.developer_build(&task("s#build")).is_none());
        sample.state("uncached.json", &json!({ "@tt-cache/s#build": "developer mode" }));
        assert_eq!(sample.checkout.developer_build(&task("s#build")).unwrap()["stamped"], true);
        assert!(sample.checkout.developer_build(&task("s#test")).is_none());
    }
}

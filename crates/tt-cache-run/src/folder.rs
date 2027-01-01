use std::{
    fmt::Display,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;

/// `.turboturbo` of a checkout: the generated files, and what the runs leave there.
pub struct Folder {
    checkout: PathBuf,
    path: PathBuf,
}

/// What one run leaves for its own later steps and for the summary. A later run must not see it.
const OF_ONE_RUN: [&str; 16] = [
    "refused",
    "recalled.json",
    "clean.json",
    "dev.json",
    "cache-mode-start",
    "uncached.json",
    "run.turbo.json",
    "sources.json",
    "opened",
    "missed.json",
    "sccache-stats.json",
    "dncache",
    "dry.json",
    "js-install.sec",
    "checksums.sec",
    NOT_INSTALLED,
];
/// There while the JavaScript packages are not installed, because the cache has every task.
pub const NOT_INSTALLED: &str = "not-installed";

impl Folder {
    pub fn of(checkout: &Path) -> Self {
        Self { checkout: checkout.to_owned(), path: checkout.join(".turboturbo") }
    }

    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Not committed, and in no cache key. Prettier, ESLint, TypeScript and most other tools skip a folder that is called `node_modules`, and few of them read
    /// our `.gitignore`. It stays in the checkout: a sandbox can write there, and `git clean` removes it.
    /// `.turboturbo/state` has only what Turborepo hashes, because that leaves out every `node_modules`.
    pub fn local(&self) -> PathBuf {
        self.path.join("local/node_modules")
    }

    pub fn state(&self) -> PathBuf {
        self.local().join("state")
    }

    pub fn timings(&self) -> PathBuf {
        self.state().join("timings")
    }

    /// No task may run now: the JavaScript packages are not installed.
    pub fn is_not_installed(&self) -> bool {
        self.state().join(NOT_INSTALLED).is_file()
    }

    pub fn set_not_installed(&self, missing: bool) -> io::Result<()> {
        let file = self.state().join(NOT_INSTALLED);
        if missing { fs::write(file, "") } else { remove(&file) }
    }

    /// Removes what an earlier run left. `Err` names a folder that is a link: the files behind it are not ours to remove.
    pub fn start_run(&self) -> Result<(), String> {
        let state = self.state();
        let ours = [&self.path, &self.path.join("state"), &self.path.join("local"), &self.local(), &state, &self.timings(), &state.join("refused")];
        if let Some(link) = ours.into_iter().find(|folder| folder.is_symlink()) {
            return Err(format!("{} is a symlink: refusing to clean up through it", link.display()));
        }
        fs::create_dir_all(self.timings()).map_err(|e| format!("cannot create {}: {e}", self.timings().display()))?;
        let old = files(&self.timings(), ".json").into_iter().chain([state.join("profile.tsv")]).chain(OF_ONE_RUN.map(|name| state.join(name)));
        old.for_each(|path| {
            let _ = remove(&path);
        });
        Ok(())
    }

    /// Entries of the .NET compile cache that no build has used for two weeks.
    pub fn prune_dotnet_entries(&self) {
        let oldest = SystemTime::now() - Duration::from_secs(14 * 24 * 3600);
        for folder in fs::read_dir(self.path.join(".dncache")).into_iter().flatten().flatten() {
            for entry in files(&folder.path(), ".zip") {
                if fs::symlink_metadata(&entry).and_then(|meta| meta.modified()).is_ok_and(|used| used < oldest) {
                    let _ = fs::remove_file(entry);
                }
            }
        }
    }

    /// Turborepo writes its reports to `.turbo/runs`. A link takes them to the other local files.
    pub fn clear_reports(&self) -> io::Result<()> {
        let (reports, real) = (self.path.join(".turbo/runs"), self.local().join("runs"));
        remove(&reports)?;
        remove(&real)?;
        fs::create_dir_all(self.path.join(".turbo"))?;
        fs::create_dir_all(real)?;
        symlink("../local/node_modules/runs", reports)
    }

    /// Notes when a phase starts, for the profile in the summary.
    pub fn mark(&self, phase: impl Display) {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64();
        let file = File::options().create(true).append(true).open(self.state().join("profile.tsv"));
        let _ = file.and_then(|mut file| writeln!(file, "{phase}\t{now:.3}"));
    }

    pub fn manifest(&self) -> Value {
        json(&self.path.join("manifest.json"))
    }

    /// What Turborepo reported about each of its passes in this run, oldest first.
    pub fn reports(&self) -> Vec<PathBuf> {
        let mut files: Vec<_> =
            files(&self.path.join(".turbo/runs"), ".json").into_iter().map(|f| (f.metadata().and_then(|m| m.modified()).ok(), f)).collect();
        files.sort();
        files.into_iter().map(|(_, file)| file).collect()
    }

    /// When the first pass of this run started its first task. Turborepo reads all files for the keys before that.
    pub fn first_task_start(&self) -> Option<SystemTime> {
        let report = json(self.reports().first()?);
        let start = report["tasks"].as_array()?.iter().filter_map(|task| task["execution"]["startTime"].as_u64()).min()?;
        Some(UNIX_EPOCH + Duration::from_millis(start))
    }

    /// The manifest that is stored next to the outputs of a task.
    pub fn output_manifest(&self, project: &str, task: &str) -> Value {
        json(&self.path.join("pkgs").join(project).join("out").join(task).join("MANIFEST"))
    }
}

/// Missing is fine. A link goes, not what is behind it.
fn remove(path: &Path) -> io::Result<()> {
    let removed = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) => Err(error),
    };
    removed.or_else(|error| if error.kind() == io::ErrorKind::NotFound { Ok(()) } else { Err(error) })
}

/// `Null` when the file is missing or broken. Every look into it then gives `Null` too, so a reader needs no other check.
pub fn json(file: &Path) -> Value {
    fs::read(file).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

/// The files of a folder whose names end like this, by name.
pub fn files(folder: &Path, end: &str) -> Vec<PathBuf> {
    let visible = |name: &str| name.ends_with(end) && !name.starts_with('.');
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut files: Vec<_> = entries.filter(|f| f.file_name().to_str().is_some_and(visible)).map(|f| f.path()).collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_starts_without_the_state_of_the_last_one() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        let state = folder.state();
        fs::create_dir_all(state.join("dncache/events")).unwrap();
        fs::create_dir_all(folder.timings()).unwrap();
        for name in ["dev.json", "sccache-stats.json", "timings/uv.json", "refusals.json"] {
            fs::write(state.join(name), "{}").unwrap();
        }
        folder.start_run().unwrap();
        folder.mark("a phase");
        assert_eq!(files(&state, ""), ["profile.tsv", "refusals.json", "timings"].map(|name| state.join(name)), "refusals are for later runs");
        assert!(files(&folder.timings(), "").is_empty());
    }

    #[test]
    fn a_link_is_refused_and_not_followed() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let folder = Folder::of(dir.path());
        fs::write(other.path().join("dev.json"), "mine").unwrap();
        fs::create_dir_all(folder.local()).unwrap();
        symlink(other.path(), folder.state()).unwrap();
        assert!(folder.start_run().unwrap_err().contains("is a symlink"));
        assert!(other.path().join("dev.json").exists());
    }

    #[test]
    fn reports_of_one_run() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        fs::create_dir_all(folder.local()).unwrap();
        for _ in 0..2 {
            folder.clear_reports().unwrap();
            assert!(folder.reports().is_empty());
            fs::write(folder.path().join(".turbo/runs/b.json"), "{}").unwrap();
        }
        assert!(folder.local().join("runs/b.json").exists());
    }

    #[test]
    fn the_first_task_of_the_first_pass() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        fs::create_dir_all(folder.local()).unwrap();
        folder.clear_reports().unwrap();
        assert_eq!(folder.first_task_start(), None);
        let (first, second) = (r#"{"tasks": [{}, {"execution": {"startTime": 2500}}, {"execution": {"startTime": 1500}}]}"#, r#"{"tasks": []}"#);
        for (name, age, report) in [("b.json", 10, first), ("a.json", 5, second)] {
            let path = folder.path().join(".turbo/runs").join(name);
            fs::write(&path, report).unwrap();
            File::options().write(true).open(path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(age)).unwrap();
        }
        assert_eq!(folder.first_task_start(), Some(UNIX_EPOCH + Duration::from_millis(1500)));
    }

    #[test]
    fn unused_entries_go() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        let entries = folder.path().join(".dncache/ab");
        fs::create_dir_all(&entries).unwrap();
        for (name, days) in [("old.zip", 15), ("new.zip", 13), ("old.txt", 15)] {
            let file = File::create(entries.join(name)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(days * 24 * 3600)).unwrap();
        }
        folder.prune_dotnet_entries();
        assert_eq!(files(&entries, ""), ["new.zip", "old.txt"].map(|name| entries.join(name)));
    }
}

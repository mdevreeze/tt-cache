use std::{
    collections::{BTreeMap, BTreeSet, hash_map::RandomState},
    fmt,
    hash::{BuildHasher, Hasher},
};

use tt_cache_plan::Manifest;
use tt_cache_run::{Folder, json};
use tt_cache_stage::hash;

use crate::Options;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Task {
    pub name: String,
    pub project: String,
    pub package: String,
}

impl fmt::Display for Task {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}#{}", self.project, self.name)
    }
}

/// The path of each output, with its checksum.
pub type Outputs = BTreeMap<String, String>;

impl Task {
    /// As Turborepo calls it.
    pub fn id(&self) -> String {
        format!("{}#{}", self.package, self.name)
    }

    /// What the last run stored or restored. `None` when there is nothing.
    pub fn outputs(&self, folder: &Folder) -> Option<Outputs> {
        let manifest = folder.output_manifest(&self.project, &self.name);
        let files = manifest["files"].as_object()?.iter();
        files.map(|(path, entry)| Some((path.clone(), entry["sha256"].as_str()?.to_owned()))).collect()
    }
}

/// The tasks that can be compared: those with outputs, and with a place in the cache.
pub fn candidates(manifest: &Manifest, options: &Options) -> Vec<Task> {
    let mut found = Vec::new();
    for (name, project) in manifest.projects.iter().filter(|(_, project)| !options.without.contains(&project.package)) {
        let is_wanted = |task: &&String| {
            (options.tasks.is_empty() || options.tasks.contains(*task))
                && project.outputs.get(*task).is_some_and(|outputs| !outputs.is_empty())
                && !project.uncached.contains_key(*task)
        };
        let tasks = project.tasks.iter().filter(is_wanted);
        found.extend(tasks.map(|task| Task { name: task.clone(), project: name.clone(), package: project.package.clone() }));
    }
    found
}

pub fn random_seed() -> u64 {
    RandomState::new().build_hasher().finish() >> 32
}

/// Picks tasks as if at random. The same seed gives the same ones.
pub fn pick(mut tasks: Vec<Task>, seed: u64, most: usize) -> Vec<Task> {
    tasks.sort_by_cached_key(|task| hash::of_bytes(format!("{seed} {task}").as_bytes()).to_string());
    tasks.truncate(most);
    tasks.sort();
    tasks
}

/// The tasks that the last run took from the cache. A later report of the same run wins.
pub fn hits(folder: &Folder) -> BTreeSet<String> {
    let mut hits = BTreeSet::new();
    for report in folder.reports() {
        for task in json(&report)["tasks"].as_array().into_iter().flatten() {
            let Some(id) = task["taskId"].as_str() else { continue };
            if task["cache"]["status"] == "HIT" {
                hits.insert(id.to_owned())
            } else {
                hits.remove(id)
            };
        }
    }
    hits
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    #[test]
    fn a_sample() {
        let project =
            |name: &str, tasks: serde_json::Value| json!({ "package": format!("@tt-cache/{name}"), "tasks": ["build", "test"], "outputs": tasks });
        let mut never = project("never", json!({ "build": ["x/**"] }));
        never["uncached"] = json!({ "build": "no lockfile" });
        let manifest = json!({ "projects": {
            "a": project("a", json!({ "build": ["a/dist/**"], "test": [] })),
            "b": project("b", json!({ "build": ["b/dist/**"], "test": ["b/report/**"] })),
            "never": never,
        } });
        let manifest: Manifest = serde_json::from_value(manifest).unwrap();
        let names = |args: &[&str]| {
            let options = Options::parse(&args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>()).unwrap();
            candidates(&manifest, &options).iter().map(Task::to_string).collect::<Vec<_>>()
        };
        assert_eq!(names(&[]), ["a#build", "b#build", "b#test"]);
        assert_eq!(names(&["--task", "test"]), ["b#test"]);
        assert_eq!(names(&["--filter=!@tt-cache/b"]), ["a#build"]);

        let all = candidates(&manifest, &Options::parse(&[]).unwrap());
        assert_eq!(pick(all.clone(), 7, 2), pick(all.iter().rev().cloned().collect(), 7, 2));
        assert_eq!(pick(all.clone(), 7, 99).len(), 3);
        let different: BTreeSet<_> = (0..50).map(|seed| pick(all.clone(), seed, 1)).collect();
        assert_eq!(different.len(), 3);
    }

    #[test]
    fn a_later_report_wins() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        let reports = folder.path().join(".turbo/runs");
        fs::create_dir_all(&reports).unwrap();
        let write = |name: &str, a: &str, b: &str| {
            let task = |id: &str, status: &str| json!({ "taskId": id, "cache": { "status": status } });
            fs::write(reports.join(name), json!({ "tasks": [task("a#build", a), task("b#build", b)] }).to_string()).unwrap();
        };
        write("1.json", "HIT", "HIT");
        write("2.json", "HIT", "MISS");
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(9);
        fs::File::options().write(true).open(reports.join("1.json")).unwrap().set_modified(old).unwrap();
        assert_eq!(hits(&folder), ["a#build".to_owned()].into());
    }
}

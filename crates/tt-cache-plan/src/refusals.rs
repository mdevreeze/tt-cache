//! Outputs that may not be stored, because of something that nobody could see before the build. The task is run again uncached, with what depends on it.
//! It is remembered by the task's own inputs, not by those of its dependencies, so that the next run with these inputs needs one pass only.

use std::{collections::BTreeMap, fs, path::Path};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tt_cache_run::{Folder, json};
use tt_cache_stage::{CHANGED, hash};

use crate::{files::write_json, manifest::Manifest};

/// Of earlier runs, by task.
const KNOWN: &str = "refusals.json";
/// Those that count in this run: project and reason.
const RECALLED: &str = "recalled.json";

pub struct Refusal {
    pub project: String,
    pub task: String,
    pub why: String,
}

impl Refusal {
    fn id(&self) -> String {
        format!("@tt-cache/{}#{}", self.project, self.task)
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Known {
    inputs: String,
    why: String,
}

/// A task in the plan of Turborepo.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Planned {
    task_id: String,
    #[serde(default)]
    inputs: Value,
    #[serde(default)]
    hash_of_external_dependencies: String,
}

/// The refusals of this run so far. The staging code leaves a file for each.
pub fn of_this_run(folder: &Folder) -> Vec<Refusal> {
    let files = fs::read_dir(folder.state().join("refused")).into_iter().flatten().flatten();
    let refusals = files.filter_map(|file| {
        let name = file.file_name().into_string().ok()?;
        let (project, task) = name.rsplit_once('.')?;
        let why = String::from_utf8_lossy(&fs::read(file.path()).ok()?).trim().to_owned();
        Some(Refusal { project: project.to_owned(), task: task.to_owned(), why })
    });
    let mut refusals: Vec<_> = refusals.collect();
    refusals.sort_by_key(Refusal::id);
    refusals
}

/// The refusals of tasks that did not run uncached already. An uncached task hands its outputs over without storing them.
pub fn unexpected(folder: &Folder) -> Vec<Refusal> {
    let (uncached, projects) = (json(&folder.state().join("uncached.json")), Manifest::read(folder).unwrap_or_default().projects);
    let is_never_cached = |refusal: &Refusal| projects.get(&refusal.project).is_some_and(|project| project.uncached.contains_key(&refusal.task));
    of_this_run(folder).into_iter().filter(|refusal| uncached[refusal.id()].is_null() && !is_never_cached(refusal)).collect()
}

pub fn remember(folder: &Folder, plan: &Path) -> Result<(), String> {
    let (mut known, inputs) = (known(folder), inputs_of_tasks(plan));
    // an edit during that run is no reason against the next one
    for refusal in of_this_run(folder).into_iter().filter(|refusal| !refusal.why.starts_with(CHANGED)) {
        if let Some(inputs) = inputs.get(&refusal.id()) {
            known.insert(refusal.id(), Known { inputs: inputs.clone(), why: refusal.why });
        }
    }
    write_json(folder.state().join(KNOWN), &known)
}

/// Finds the refusals of earlier runs that count in this one.
pub fn recall(folder: &Folder, plan: &Path) -> Result<(), String> {
    let inputs = inputs_of_tasks(plan);
    let same = known(folder).into_iter().filter(|(id, known)| inputs.get(id) == Some(&known.inputs));
    let recalled: BTreeMap<_, _> =
        same.filter_map(|(id, known)| Some((id.strip_prefix("@tt-cache/")?.split_once('#')?.0.to_owned(), known.why))).collect();
    for (project, why) in &recalled {
        eprintln!("tt-cache: remembered refusal, runs uncached up front: {project}: {why}");
    }
    write_json(folder.state().join(RECALLED), &recalled)
}

pub fn recalled(folder: &Folder) -> BTreeMap<String, String> {
    serde_json::from_value(json(&folder.state().join(RECALLED))).unwrap_or_default()
}

fn known(folder: &Folder) -> BTreeMap<String, Known> {
    serde_json::from_value(json(&folder.state().join(KNOWN))).unwrap_or_default()
}

/// A checksum for each task in the plan.
fn inputs_of_tasks(plan: &Path) -> BTreeMap<String, String> {
    let tasks: Vec<Planned> = serde_json::from_value(json(plan)["tasks"].take()).unwrap_or_default();
    let digest = |task: &Planned| hash::of_bytes(format!("{}\0{}", task.hash_of_external_dependencies, task.inputs).as_bytes()).to_string();
    tasks.into_iter().map(|task| (task.task_id.clone(), digest(&task))).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tt_cache_stage::CHANGED;

    use crate::tests::Sample;

    #[test]
    fn a_refusal_counts_until_the_inputs_change() {
        let sample = Sample::new(json!({ "a": {}, "b": { "closure": ["a"], "tasks": ["build", "test", "lint"] } }));
        let plan = sample.dir.path().join("dry.json");
        let write_plan = |hash: &str| {
            let task = |id: &str, inputs| json!({ "taskId": id, "inputs": inputs, "hashOfExternalDependencies": "e", "other": hash });
            let tasks = [task("@tt-cache/a#build", json!({ "a/x.cs": hash })), task("@tt-cache/b#build", json!({ "b/x.cs": "1" }))];
            sample.write("dry.json", &json!({ "tasks": tasks }).to_string());
        };
        write_plan("1");
        sample.write_state("refused/a.build", "a/bin/app.json holds a key\n");
        sample.write_state("refused/b.build", &format!("{CHANGED}: b/x.cs"));
        sample.write_state("refused/gone.build", "not in the plan");
        assert!(sample.decisions.has_new_refusals());
        sample.decisions.remember_refusals(&plan).unwrap();
        std::fs::remove_dir_all(sample.decisions.state("refused")).unwrap();

        sample.decisions.recall_refusals(&plan).unwrap();
        let uncached = sample.state("uncached.json");
        assert_eq!(uncached["@tt-cache/a#build"], "its outputs were refused in an earlier run with the same inputs: a/bin/app.json holds a key");
        assert!(uncached["@tt-cache/b#test"].is_string() && uncached["@tt-cache/b#lint"].is_null() && uncached.as_object().unwrap().len() == 3);

        write_plan("2");
        sample.decisions.recall_refusals(&plan).unwrap();
        assert!(sample.state("uncached.json").is_null());
        assert_eq!(sample.state("refusals.json").as_object().unwrap().len(), 1);
    }

    #[test]
    fn a_task_that_runs_uncached_anyway_needs_no_second_pass() {
        let sample = Sample::new(json!({ "s": { "uncached": { "build": "no lockfile" } }, "c": {}, "r": {} }));
        sample.write_state("uncached.json", &json!({ "@tt-cache/r#build": "a reason" }).to_string());
        for name in ["s.build", "r.build"] {
            sample.write_state(&format!("refused/{name}"), "why");
        }
        assert!(!sample.decisions.has_new_refusals());
        sample.write_state("refused/c.build", "why");
        assert!(sample.decisions.has_new_refusals());
        assert!(sample.uncached()["@tt-cache/c#build"].as_str().unwrap().contains("its outputs were refused: why"));
    }
}

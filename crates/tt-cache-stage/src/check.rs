//! After Turborepo: checks what the run stored or restored.

use std::fs;

use serde_json::Value;
use tt_cache_run::json;

use crate::{
    artifact::{self, Artifact},
    checkout::{Checkout, Task},
    error::{Error, Result},
    log,
    place::publish,
};

/// A task that succeeded in this run.
struct Done {
    task: Task,
    from_cache: bool,
}

fn succeeded(report: &Value) -> Vec<Done> {
    let done = |task: &Value| {
        let from_cache = task["cache"]["status"] == "HIT";
        let (package, name) = task["taskId"].as_str()?.split_once('#')?;
        let task_name = Task::new(package.strip_prefix("@tt-cache/")?, name).ok()?;
        (from_cache || task["execution"]["exitCode"] == 0).then_some(Done { task: task_name, from_cache })
    };
    let mut tasks: Vec<_> = report["tasks"].as_array().into_iter().flatten().filter_map(done).collect();
    tasks.sort_unstable_by_key(|done| (done.task.order(), done.task.project.clone()));
    tasks
}

/// `report` is what Turborepo wrote about the run. Returns whether every stored output is fine. The tasks to build again are in `invalid.txt`.
/// With `materialize`, the outputs are also copied to their real places.
pub fn check(checkout: &Checkout, report: &Value, materialize: bool) -> Result<bool> {
    let (mut good, mut bad) = (Vec::new(), Vec::new());
    for Done { task, from_cache } in succeeded(report) {
        let has_no_copy = || checkout.project(&task.project).is_ok_and(|project| checkout.needs_no_copy(&project, &task));
        if checkout.was_refused(&task) || !from_cache && has_no_copy() {
            continue;
        }
        let checked = Artifact::open(checkout, &task).and_then(|artifact| {
            // what this run stored has been read then
            let files = artifact.load(from_cache)?;
            artifact.prune(&files)
        });
        match checked {
            Ok(()) => good.push(task),
            Err(Error::Invalid(why)) => {
                log(&format!("INVALID {task}: {why}"));
                bad.push(task);
            }
            Err(error) => return Err(error),
        }
    }
    let list: String = in_order(checkout, &bad).iter().map(|task| task.id() + "\n").collect();
    checkout.local("state")?.replace("invalid.txt", list.as_bytes())?;
    if materialize && bad.is_empty() {
        good.retain(|task| checkout.project(&task.project).is_ok_and(|project| !project.outputs(&task.name).is_empty()));
        let result = publish(checkout, &good)?;
        let (written, same, collisions) = (result.written, result.same, result.collisions.len());
        log(&format!("materialize: {written} written, {same} already identical, {collisions} collision(s)"));
        result.collisions.iter().for_each(|(path, why)| log(&format!("  COLLISION {path}: {why} (left untouched)")));
    }
    remove_private_copies(checkout)?;
    Ok(bad.is_empty())
}

/// What others need comes first: a task reads the outputs of these.
fn in_order(checkout: &Checkout, bad: &[Task]) -> Vec<Task> {
    fn visit(checkout: &Checkout, task: &Task, seen: &mut Vec<Task>) {
        if seen.contains(task) {
            return;
        }
        let project = checkout.project(&task.project);
        let needed = project.iter().flat_map(|project| project.restores(&task.name)).filter_map(|restore| restore.task().ok());
        // before its own needs, so that a circle ends
        let place = seen.len();
        seen.push(task.clone());
        needed.for_each(|needed| visit(checkout, &needed, seen));
        seen[place..].rotate_left(1);
    }
    let mut seen = Vec::new();
    bad.iter().for_each(|task| visit(checkout, task, &mut seen));
    seen.retain(|task| bad.contains(task));
    seen
}

/// A task that is not cached keeps its outputs only for the other tasks of this run.
fn remove_private_copies(checkout: &Checkout) -> Result<()> {
    for name in checkout.project_names() {
        let Ok(project) = checkout.project(&name) else { continue };
        let folder = checkout.project_dir(&name)?;
        for entry in fs::read_dir(checkout.folder.path().join("pkgs").join(&name).join("out")).into_iter().flatten().flatten() {
            let task = entry.file_name().to_str().and_then(|task| Task::new(&name, task).ok());
            if let Some(task) = task.filter(|task| checkout.is_uncached(&project, task)) {
                artifact::remove(&folder, &task.name)?;
            }
        }
    }
    Ok(())
}

/// The same with the file that Turborepo wrote.
pub fn check_report(checkout: &Checkout, report: &std::path::Path, materialize: bool) -> Result<bool> {
    check(checkout, &json(report), materialize)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checkout::tests::{Sample, task};

    #[test]
    fn what_others_need_is_built_first() {
        let sample = Sample::new();
        let project = |name: &str, needs: &[&str]| {
            let restores: Vec<_> = needs.iter().map(|need| json!([need, "build"])).collect();
            sample.project(name, &json!({ "restores": { "build": restores } }));
        };
        project("aaa", &["mid"]);
        project("mid", &["zzz"]);
        project("zzz", &["aaa"]);
        let tasks = |names: &[&str]| names.iter().map(|name| task(&format!("{name}#build"))).collect::<Vec<_>>();
        assert_eq!(in_order(&sample.checkout, &tasks(&["aaa", "mid", "zzz"])), tasks(&["zzz", "mid", "aaa"]));
        assert_eq!(in_order(&sample.checkout, &tasks(&["aaa", "zzz"])), tasks(&["zzz", "aaa"]), "through one that is fine");
    }

    #[test]
    fn tasks_of_a_report() {
        let report = json!({ "tasks": [
            { "taskId": "@tt-cache/b#test", "cache": { "status": "MISS" }, "execution": { "exitCode": 0 } },
            { "taskId": "@tt-cache/b#build", "cache": { "status": "HIT" } },
            { "taskId": "@tt-cache/a#build", "cache": { "status": "MISS" }, "execution": { "exitCode": 1 } },
            { "taskId": "@tt-cache/../x#build", "cache": { "status": "HIT" } },
            { "taskId": "other#build", "cache": { "status": "HIT" } },
        ] });
        let tasks: Vec<_> = succeeded(&report).into_iter().map(|done| (done.task.to_string(), done.from_cache)).collect();
        assert_eq!(tasks, [("b#build".to_owned(), true), ("b#test".to_owned(), false)]);
    }
}

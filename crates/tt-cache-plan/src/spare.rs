//! How much of the install of the JavaScript packages a run needs. Nothing when the cache has every task, because then nothing is built. This decides from
//! the plan of Turborepo which tasks the cache must have. The caller looks for them. Otherwise the packages of the projects that the run builds.

use std::{collections::BTreeSet, fs, path::Path};

use serde::Deserialize;
use serde_json::Value;
use tt_cache_run::json;

use crate::{
    Decisions, developer,
    files::join,
    manifest::{Manifest, Project},
};

/// The scripts of a package in the workspace that an install runs, with one of the package managers.
const SCRIPTS: [&str; 9] =
    ["pnpm:devPreinstall", "dependencies", "preinstall", "install", "postinstall", "prepublish", "preprepare", "prepare", "postprepare"];
/// These only write hooks for Git, which no build reads.
const HOOKS: [&str; 5] = ["husky", "husky install", "simple-git-hooks", "lefthook install", "true"];

/// A task in the plan of Turborepo.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Planned {
    task_id: String,
    package: String,
    hash: String,
    #[serde(default)]
    command: String,
    #[serde(default)]
    resolved_task_definition: Value,
}

/// Only in CI: a developer wants the packages in the checkout, also when nothing is built.
pub fn is_possible(decisions: &Decisions) -> bool {
    developer::is_ci(&decisions.vars) && decisions.vars.get("TT_CACHE_INSTALL") != Some("always")
}

fn planned(plan: &Path) -> Result<Vec<Planned>, String> {
    let plan = fs::read(plan).map_err(|e| e.to_string())?;
    let mut plan: Value = serde_json::from_slice(&plan).map_err(|e| e.to_string())?;
    let mut planned: Vec<Planned> = serde_json::from_value(plan["tasks"].take()).map_err(|e| e.to_string())?;
    // Turborepo also lists the packages that have no such task
    planned.retain(|task| task.command != "<NONEXISTENT>");
    if planned.is_empty() { Err("no task is planned".to_owned()) } else { Ok(planned) }
}

/// The hashes that the cache must have. `Err` says why the install is needed whatever the cache has.
pub fn hashes(decisions: &Decisions, plan: &Path) -> Result<Vec<String>, String> {
    let (manifest, planned) = (Manifest::read(&decisions.folder)?, planned(plan)?);
    let uncached = json(&decisions.state("uncached.json"));
    if let Some(task) = planned.iter().find(|task| !uncached[&task.task_id].is_null() || task.resolved_task_definition["cache"] == false) {
        return Err(format!("{} is not cached", task.task_id));
    }
    // What such a script writes in a project is in the key of the project, and nobody knows it before the script has run
    for folder in folders(&manifest, &planned) {
        if let Some(why) = why_always(decisions, folder) {
            return Err(why);
        }
    }
    Ok(planned.into_iter().map(|task| task.hash).collect())
}

/// The folders whose packages the run needs. `None` is all of them: when it is not known, and when something else than JavaScript is built, because a build in
/// another language can run a script in any folder.
pub fn needed(decisions: &Decisions, plan: &Path) -> Option<Vec<String>> {
    let (manifest, planned) = (Manifest::read(&decisions.folder).ok()?, planned(plan).ok()?);
    let is_script = |task: &Planned| manifest.projects.values().any(|project| project.package == task.package && project.lang == "js");
    planned.iter().all(is_script).then(|| folders(&manifest, &planned).into_iter().map(str::to_owned).collect())
}

/// The root, the projects of the tasks, and all that these need.
fn folders<'a>(manifest: &'a Manifest, planned: &[Planned]) -> BTreeSet<&'a str> {
    let packages: BTreeSet<_> = planned.iter().map(|task| task.package.as_str()).collect();
    let projects = manifest.projects.values().filter(|project| packages.contains(project.package.as_str()));
    let needed = |project: &'a Project| project.closure.iter().filter_map(|name| manifest.projects.get(name)).chain([project]);
    projects.flat_map(needed).flat_map(Project::folders).map(String::as_str).chain([""]).collect()
}

/// The install runs a script of this folder, and nobody knows what that makes.
pub fn why_always(decisions: &Decisions, folder: &str) -> Option<String> {
    install_script(decisions, folder).map(|script| format!("{} has the install script `{script}`", join(folder, "package.json")))
}

pub fn install_script(decisions: &Decisions, folder: &str) -> Option<String> {
    let text = fs::read_to_string(decisions.root().join(folder).join("package.json")).ok()?;
    let package: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let only_hooks = |script: &str| script.split("&&").flat_map(|part| part.split("||")).all(|command| HOOKS.contains(&command.trim()));
    SCRIPTS.into_iter().find(|name| package["scripts"][name].as_str().is_some_and(|script| !only_hooks(script))).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

    fn sample() -> Sample {
        Sample::new(json!({ "app": { "dir": "app", "closure": ["lib"] }, "lib": { "dir": "lib" }, "docs": { "dir": "docs" } }))
    }

    fn hashes_of(sample: &Sample, tasks: Value) -> Result<Vec<String>, String> {
        sample.write_state("dry.json", &json!({ "tasks": tasks }).to_string());
        hashes(&sample.decisions, &sample.decisions.state("dry.json"))
    }

    fn task(project: &str) -> Value {
        json!({ "taskId": format!("@tt-cache/{project}#build"), "package": format!("@tt-cache/{project}"), "hash": format!("{project}1"),
                "command": "x", "resolvedTaskDefinition": { "cache": true } })
    }

    #[test]
    fn every_task_with_a_command() {
        let mut none = task("docs");
        none["command"] = json!("<NONEXISTENT>");
        assert_eq!(hashes_of(&sample(), json!([task("app"), task("lib"), none.clone()])).unwrap(), ["app1", "lib1"]);
        assert_eq!(hashes_of(&sample(), json!([none])).unwrap_err(), "no task is planned");
        assert!(hashes_of(&sample(), Value::Null).is_err());
    }

    #[test]
    fn a_task_that_is_not_cached() {
        let mut never = task("app");
        never["resolvedTaskDefinition"]["cache"] = json!(false);
        assert_eq!(hashes_of(&sample(), json!([never])).unwrap_err(), "@tt-cache/app#build is not cached");
        let sample = sample();
        sample.write_state("uncached.json", r#"{"@tt-cache/lib#build": "a secret"}"#);
        assert_eq!(hashes_of(&sample, json!([task("app"), task("lib")])).unwrap_err(), "@tt-cache/lib#build is not cached");
    }

    #[test]
    fn install_scripts_of_what_the_tasks_need() {
        let sample = sample();
        let with = |folder: &str, scripts: Value| sample.write(&join(folder, "package.json"), &json!({ "scripts": scripts }).to_string());
        let result = || hashes_of(&sample, json!([task("app")]));
        with("docs", json!({ "postinstall": "codegen" }));
        with("app", json!({ "build": "tsc", "prepack": "x" }));
        with("", json!({ "prepare": "husky || true", "postinstall": "simple-git-hooks" }));
        assert!(result().is_ok(), "another project, and hooks of Git");
        with("lib", json!({ "postinstall": "codegen" }));
        assert_eq!(result().unwrap_err(), "lib/package.json has the install script `postinstall`");
        with("lib", json!({}));
        with("", json!({ "prepare": "husky && codegen" }));
        assert_eq!(result().unwrap_err(), "package.json has the install script `prepare`");
    }

    #[test]
    fn the_packages_that_a_run_needs() {
        let projects = json!({ "app": { "lang": "js", "dir": "app", "closure": ["lib"] }, "lib": { "lang": "js", "dir": "lib" },
                               "docs": { "lang": "js", "dir": "docs" }, "api": { "lang": "dotnet", "dir": "api" } });
        let sample = Sample::new(projects);
        let needed_by = |tasks: Value| {
            sample.write_state("dry.json", &json!({ "tasks": tasks }).to_string());
            needed(&sample.decisions, &sample.decisions.state("dry.json"))
        };
        assert_eq!(needed_by(json!([task("app")])).unwrap(), ["", "app", "lib"]);
        assert_eq!(needed_by(json!([task("app"), task("api")])), None, "it can run a script anywhere");
        assert_eq!(needed_by(json!([])), None);
        assert_eq!(needed(&sample.decisions, Path::new("missing")), None);
    }

    #[test]
    fn only_in_ci() {
        let mut sample = sample();
        assert!(!is_possible(&sample.decisions));
        sample.decisions.vars.set("GITHUB_ACTIONS", "true");
        assert!(is_possible(&sample.decisions));
        sample.decisions.vars.set("TT_CACHE_INSTALL", "always");
        assert!(!is_possible(&sample.decisions));
    }
}

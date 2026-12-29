use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};
use tt_cache_run::json;
use tt_cache_stage::parallel;

use crate::{
    Decisions, developer,
    files::{remove, write_json},
    includes,
    manifest::{Manifest, Project},
    refusals, secrets, unread,
};

/// Project and reason.
type Reasons = BTreeMap<String, String>;

pub fn find(decisions: &Decisions) -> Result<(), String> {
    let manifest = Manifest::read(&decisions.folder)?;
    let kept = developer::kept_builds(decisions, &manifest)?;
    developer::protect_tracked_files(decisions)?;
    unread::find(decisions, &manifest)?;

    let mut direct = reasons(decisions, &manifest)?;
    let native: BTreeSet<_> = with_consumers(&manifest, direct.clone()).into_keys().collect();
    for name in kept.into_keys() {
        direct.entry(name).and_modify(|why| *why = format!("{why}; {}", developer::WHY)).or_insert_with(|| developer::WHY.to_owned());
    }
    // lint reads no outputs of other projects
    let is_uncached = |name: &str, task: &str| direct.contains_key(name) || task != "lint";
    let all = with_consumers(&manifest, direct.clone());

    say_what_is_never_cached(decisions, &manifest);
    let mut uncached = BTreeMap::new();
    for (name, why) in &all {
        let project = &manifest.projects[name];
        let mut tasks: Vec<_> = project.tasks.iter().map(String::as_str).filter(|task| is_uncached(name, task)).collect();
        tasks.sort_unstable();
        uncached.extend(tasks.iter().map(|task| (project.id(task), why)));
        let native = if native.contains(name) { ", runs natively" } else { "" };
        decisions.say(&format!("UNCACHED: {name} ({}){native}: {why}", tasks.join(", ")));
    }

    let (list, settings) = (decisions.state("uncached.json"), decisions.state("run.turbo.json"));
    if uncached.is_empty() {
        remove(&list)?;
        return remove(&settings);
    }
    let mut turbo = json(&decisions.folder.path().join("turbo.json"));
    let Some(tasks) = turbo["tasks"].as_object_mut() else { return Err("cannot read .turboturbo/turbo.json".to_owned()) };
    for (name, project) in &manifest.projects {
        for task in project.tasks.iter().map(|task| project.id(task)).filter(|id| uncached.contains_key(id)) {
            let Some(task) = tasks.get_mut(&task).and_then(Value::as_object_mut) else { continue };
            task.insert("cache".to_owned(), json!(false));
            // On top of an earlier build the variables stay those of a cached run: one that reaches MSBuild in one run and not in the next makes outputs
            // out of date
            if native.contains(name) {
                task.insert("passThroughEnv".to_owned(), json!(["*"]));
            }
        }
    }
    write_json(list, &uncached)?;
    write_json(settings, &turbo)
}

/// The generator already knew these.
fn say_what_is_never_cached(decisions: &Decisions, manifest: &Manifest) {
    for (name, project) in &manifest.projects {
        let mut tasks_of = BTreeMap::<_, Vec<_>>::new();
        for (task, why) in &project.uncached {
            tasks_of.entry(why).or_default().push(task.as_str());
        }
        for (why, tasks) in tasks_of {
            decisions.say(&format!("UNCACHED: {name} ({}): {why}", tasks.join(", ")));
        }
    }
}

/// Without the developer builds.
fn reasons(decisions: &Decisions, manifest: &Manifest) -> Result<Reasons, String> {
    let (refused, recalled) = (refusals::of_this_run(&decisions.folder), refusals::recalled(&decisions.folder));
    let refused: Reasons = refused.into_iter().map(|refusal| (refusal.project, refusal.why)).collect();
    // checked again: somebody can have added a credential since
    let public = manifest.public_env.iter().filter(|path| secrets::is_public_env(decisions.root(), path));
    let allowed: BTreeSet<_> = manifest.secret_files.iter().chain(public).map(String::as_str).collect();
    let is_about_include = |(name, why): (&String, &String)| why.contains("<include>").then(|| name.clone());
    let mut includes = includes::find(decisions, manifest, &refused.iter().chain(&recalled).filter_map(is_about_include).collect())?;

    let projects: Vec<_> = manifest.projects.iter().filter(|(_, project)| !project.tasks.is_empty()).collect();
    let Ok(secrets) = parallel::each(&projects, |(_, project)| Ok::<_, std::convert::Infallible>(secrets_of(decisions, project, &allowed)));
    let mut reasons = Reasons::new();
    for ((name, _), secrets) in projects.into_iter().zip(secrets) {
        let mut why = Vec::new();
        if !secrets.is_empty() {
            let (first, more) = (secrets.iter().take(3).cloned().collect::<Vec<_>>().join(", "), if secrets.len() > 3 { " ..." } else { "" });
            why.push(format!(
                "local config / secret-policy file(s) in its input tree ({first}{more}): the build may read and bake them into its outputs, the key can \
                 neither hash nor track them"
            ));
        }
        why.extend(includes.remove(name));
        if let Some(refused) = refused.get(name) {
            why.push(format!("its outputs were refused: {refused}"));
        } else if let Some(recalled) = recalled.get(name) {
            why.push(format!("its outputs were refused in an earlier run with the same inputs: {recalled}"));
        }
        if !why.is_empty() {
            reasons.insert(name.clone(), why.join("; "));
        }
    }
    Ok(reasons)
}

/// Everywhere the build can look: the folder, the folders above it, the shared files, and what the project files name.
fn secrets_of(decisions: &Decisions, project: &Project, allowed: &BTreeSet<&str>) -> BTreeSet<String> {
    let root = decisions.root();
    let mut found = Vec::new();
    for folder in project.folders() {
        found.extend(secrets::in_project(root, folder, &project.excludes));
        // tools look for a file such as .env in every folder up to the root
        let mut above = folder.trim_start_matches("./");
        while !matches!(above, "" | ".") {
            above = above.rsplit_once('/').map_or("", |(above, _)| above);
            found.extend(secrets::in_folder(root, above));
        }
    }
    for folder in project.shared_folders() {
        found.extend(secrets::in_tree(root, folder));
    }
    let shared = project.shared_inputs.iter().filter(|path| !path.ends_with("/**") && root.join(path).is_file() && secrets::is_secret(root, path));
    found.extend(shared.cloned());
    found.extend(project.declared.iter().flat_map(|pattern| secrets::declared(root, pattern)));
    if project.unresolved_include {
        found.extend(secrets::in_tree(root, ""));
    }
    found.into_iter().filter(|path| !allowed.contains(&**path)).collect()
}

/// Turborepo runs an uncached task again, but its hash stays the same. What depends on it would come from the cache, made from older outputs.
fn with_consumers(manifest: &Manifest, mut reasons: Reasons) -> Reasons {
    loop {
        let before = reasons.len();
        for (name, project) in &manifest.projects {
            let source = project.closure.iter().chain(&project.links).find(|needed| reasons.contains_key(*needed));
            if let Some(source) = source.filter(|_| !reasons.contains_key(name)) {
                reasons.insert(name.clone(), format!("depends on {source}, which is uncached (its hash would not change when it reruns)"));
            }
        }
        if reasons.len() == before {
            return reasons;
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::tests::Sample;

    #[test]
    fn a_secret_and_everything_that_depends_on_it() {
        let sample = Sample::new(json!({
            "lib": { "dir": "src/lib", "tasks": ["build", "lint"] },
            "app": { "dir": "app", "closure": ["lib"], "tasks": ["build", "lint"] },
            "web": { "dir": "web", "links": ["app"] },
            "other": { "dir": "other" },
        }));
        assert!(sample.uncached().is_null());
        assert!(!sample.decisions.state("run.turbo.json").exists());
        sample.write("src/.env", "A=1");
        let (uncached, settings) = (sample.uncached(), sample.state("run.turbo.json"));
        let ids: Vec<_> = uncached.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(ids, ["@tt-cache/app#build", "@tt-cache/lib#build", "@tt-cache/lib#lint", "@tt-cache/web#build"]);
        assert!(uncached["@tt-cache/lib#lint"].as_str().unwrap().contains("(src/.env)"));
        assert_eq!(uncached["@tt-cache/web#build"], "depends on app, which is uncached (its hash would not change when it reruns)");
        assert_eq!(settings["tasks"]["@tt-cache/web#build"], json!({ "cache": false, "passThroughEnv": ["*"] }));
        assert_eq!(settings["tasks"]["@tt-cache/app#lint"], json!({}));
        std::fs::remove_file(sample.dir.path().join("src/.env")).unwrap();
        assert!(sample.uncached().is_null() && !sample.decisions.state("run.turbo.json").exists());
    }

    #[test]
    fn where_a_project_can_find_a_secret() {
        let project = json!({ "dir": "p", "sharedInputs": ["shared/**", "one/server.key"], "declared": ["more/**/*.pfx"] });
        let sample = Sample::new(json!({ "p": project, "wide": { "dir": "wide", "unresolvedInclude": true } }));
        for (path, tasks) in
            [("shared/deep/.env", 2), ("one/server.key", 2), ("more/a/b.pfx", 2), ("elsewhere/x.pem", 1), ("p/.aws/config", 2), (".env.local", 2)]
        {
            sample.write(path, "");
            assert_eq!(sample.uncached().as_object().map_or(0, |all| all.len()), tasks, "{path}");
            std::fs::remove_file(sample.dir.path().join(path)).unwrap();
            let _ = std::fs::remove_dir(sample.dir.path().join(path).parent().unwrap());
        }
        sample.write("p/node_modules/.env", "");
        assert!(sample.uncached().is_null());
    }

    #[test]
    fn files_that_the_user_declared() {
        let sample = Sample::new(json!({ "p": { "dir": "p" } }));
        let mut manifest = sample.decisions.folder.manifest();
        manifest["publicEnv"] = json!([".env"]);
        manifest["secretFiles"] = json!(["p/server.key"]);
        sample.write(".turboturbo/manifest.json", &manifest.to_string());
        sample.write(".env", "A=1");
        sample.write("p/server.key", "");
        assert!(sample.uncached().is_null());
        sample.write(".env", "A=1\nAPI_KEY=x");
        assert!(sample.uncached().is_object(), "a credential came later");
    }
}

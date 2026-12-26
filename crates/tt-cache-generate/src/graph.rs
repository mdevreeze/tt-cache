use std::collections::{BTreeMap, BTreeSet};

use tt_cache_plan::files::{is_below, join};
use tt_cache_stage::{Glob, policy::Policy};

use crate::{
    project::{Lang, Project, Restore},
    repository::{Findings, Repository},
};

/// All projects that this one is built with, by slug.
pub fn closure<'a>(project: &Project, projects: &'a [Project]) -> Vec<&'a Project> {
    let by_key: BTreeMap<_, _> = projects.iter().map(|project| (project.key(), project)).collect();
    let (own, mut todo) = (project.key(), project.deps.iter().collect::<Vec<_>>());
    let mut found = BTreeMap::new();
    while let Some(key) = todo.pop() {
        if let Some(other) = by_key.get(key).filter(|_| *key != own)
            && found.insert(key, *other).is_none()
        {
            todo.extend(&other.deps);
        }
    }
    let mut found: Vec<_> = found.into_values().collect();
    found.sort_by(|a, b| a.slug.cmp(&b.slug));
    found
}

/// Another task that has to run before.
struct Need<'a> {
    project: &'a Project,
    task: &'a str,
    /// It only has to be up to date.
    is_for_order: bool,
    is_declared: bool,
}

fn needs<'a>(project: &'a Project, task: &str, projects: &'a [Project]) -> Vec<Need<'a>> {
    let build = |project| Need { project, task: "build", is_for_order: false, is_declared: false };
    let mut needs = Vec::new();
    if task != "lint" {
        needs.extend(closure(project, projects).into_iter().map(build));
    }
    if matches!(task, "bundle" | "test") {
        needs.push(build(project));
    }
    for link in project.links.get(task).into_iter().flatten() {
        let linked = projects.iter().filter(|other| other.key() == link.project);
        needs.extend(linked.map(|project| Need { project, task: &link.task, is_for_order: !link.reads, is_declared: link.reads }));
    }
    needs.retain(|need| need.project.tasks.contains_key(need.task));
    needs
}

/// Turborepo runs an uncached task each time, but its hash stays the same. So a task that needs it would take an old result, and has to be uncached too.
pub fn spread_uncached(projects: &mut [Project], findings: &mut Findings) {
    loop {
        let mut found = Vec::new();
        for (at, project) in projects.iter().enumerate() {
            for name in project.tasks.iter().filter(|(_, task)| task.uncached.is_none()).map(|(name, _)| name) {
                let needs = needs(project, name, projects);
                if let Some(need) = needs.iter().find(|need| need.project.tasks[need.task].uncached.is_some()) {
                    let why = format!("depends on uncached {} (its hash would not change when it reruns)", need.project.id(need.task));
                    findings.warnings.push(format!("{}: uncached: {why}", project.id(name)));
                    found.push((at, name.clone(), why));
                }
            }
        }
        if found.is_empty() {
            return;
        }
        for (at, name, why) in found {
            if let Some(task) = projects[at].tasks.get_mut(&name) {
                task.uncached = Some(why);
            }
        }
    }
}

/// Finds the tasks whose outputs each task reads at their real places. JavaScript packages read each other there. The other languages build what they need from the
/// sources, except the tests of a solution: these read the outputs of their own project.
pub fn find_restores(projects: &mut [Project]) {
    let restores: Vec<BTreeMap<_, _>> =
        projects.iter().map(|project| project.tasks.keys().map(|name| (name.clone(), restores(project, name, projects))).collect()).collect();
    for (project, mut restores) in projects.iter_mut().zip(restores) {
        for (name, task) in &mut project.tasks {
            task.restores = restores.remove(name).unwrap_or_default();
        }
    }
}

fn restores(project: &Project, task: &str, projects: &[Project]) -> Vec<Restore> {
    let restore = |need: &Need, globs| Restore { slug: need.project.slug.clone(), task: need.task.to_owned(), globs };
    let needs = needs(project, task, projects);
    let solution = needs.iter().find(|need| need.project.dotnet.as_ref().is_some_and(|dotnet| dotnet.is_solution()));
    if let Some((solution, dotnet)) = solution.zip(project.dotnet.as_ref()).filter(|_| !project.tasks.contains_key("build")) {
        return vec![restore(solution, dotnet.outputs.iter().cloned().collect())];
    }
    let mut found = Vec::new();
    for need in needs.iter().filter(|need| !need.is_for_order && !need.project.tasks[need.task].outputs.is_empty()) {
        let both_js = project.lang == Lang::JavaScript && need.project.lang == Lang::JavaScript;
        let restore = restore(need, Vec::new());
        if (need.is_declared || both_js) && !found.contains(&restore) {
            found.push(restore);
        }
    }
    found
}

/// An output must be a plain path without a secret, must not be a file of the user, and must have only one owner.
pub fn check_outputs(repository: &Repository, projects: &[Project], findings: &mut Findings) {
    let mut places = Vec::new();
    for project in projects {
        for (name, task) in &project.tasks {
            for text in &task.outputs {
                let (glob, id) = (Glob::from(text.clone()), project.id(name));
                let is_secret = [text, &format!("{}/x", glob.root())].iter().any(|path| Policy::get().is_secret(path));
                let owned = repository.tracked_in(glob.root()).chain(repository.tracked.get(glob.root())).find(|path| glob.matches(path));
                if join("", text) != *text || text.starts_with("..") {
                    findings.errors.push(format!("{id}: output {text:?} is not a clean repo-relative path"));
                } else if is_secret {
                    findings.errors.push(format!("{id}: output {text:?} matches the secret policy - refusing to cache it"));
                } else if let Some(path) = owned {
                    findings.errors.push(format!("{id}: output {text:?} matches git-tracked (owned) file {path}"));
                }
                places.push((project, id, glob));
            }
        }
    }
    let mut seen = BTreeSet::new();
    for (at, (one, id, glob)) in places.iter().enumerate() {
        // tasks of one project can share a folder
        for (other, other_id, other_glob) in places[at + 1..].iter().filter(|(other, _, _)| other.slug != one.slug) {
            let (a, b) = (glob.root(), other_glob.root());
            if (a == b || is_below(a, b) || is_below(b, a)) && seen.insert(((&one.slug, a), (&other.slug, b))) {
                findings.errors.push(format!(
                    "ambiguous output ownership: {id} ({}) and {other_id} ({}) write to the same directory; give each project its own output path \
                     (OutputPath/BaseIntermediateOutputPath, outDir, ...) - tt-cache will not stage two projects into one place",
                    glob.text, other_glob.text
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Link, Task};

    fn project(name: &str, deps: &[&str], tasks: &[&str]) -> Project {
        let mut project = Project::new(Lang::JavaScript, name, name, name, name);
        project.deps = deps.iter().map(|dep| (Lang::JavaScript, (*dep).to_owned())).collect();
        let outputs = |task: &str| if task == "build" { vec![format!("{name}/dist/**")] } else { Vec::new() };
        project.tasks = tasks.iter().map(|task| ((*task).to_owned(), Task { outputs: outputs(task), ..Task::default() })).collect();
        project
    }

    #[test]
    fn one_uncached_task_reaches_all_that_need_it() {
        let mut projects = [project("a", &[], &["build", "lint"]), project("b", &["a"], &["build", "lint", "test"]), project("c", &["b"], &["test"])];
        projects[0].tasks.get_mut("build").unwrap().uncached = Some("no lockfile".to_owned());
        let mut findings = Findings::default();
        spread_uncached(&mut projects, &mut findings);
        let uncached =
            |project: &Project| project.tasks.iter().filter(|(_, task)| task.uncached.is_some()).map(|(name, _)| name.clone()).collect::<Vec<_>>();
        assert_eq!(projects.iter().map(uncached).collect::<Vec<_>>(), [vec!["build"], vec!["build", "test"], vec!["test"]]);
        assert_eq!(findings.warnings.len(), 3);
        assert_eq!(projects[1].tasks["build"].uncached.as_deref(), Some("depends on uncached js-a#build (its hash would not change when it reruns)"));
    }

    #[test]
    fn what_a_task_reads() {
        let mut projects = [project("a", &[], &["build"]), project("b", &["a"], &["build", "test"]), project("c", &["b"], &["bundle"])];
        let link = |name: &str, reads| Link { project: (Lang::JavaScript, name.to_owned()), task: "build".to_owned(), reads };
        projects[0].lang = Lang::Rust;
        projects[2].links.insert("bundle".to_owned(), vec![Link { project: (Lang::Rust, "a".to_owned()), ..link("a", true) }, link("b", false)]);
        projects[1].deps = BTreeSet::from([(Lang::Rust, "a".to_owned())]);
        find_restores(&mut projects);
        let read = |at: usize, task: &str| projects[at].tasks[task].restores.iter().map(|one| one.slug.clone()).collect::<Vec<_>>();
        assert_eq!(read(1, "test"), ["js-b"], "it does not read a crate");
        assert_eq!(read(2, "bundle"), ["js-b", "js-a"], "but a link does");
    }

    #[test]
    fn outputs() {
        let sample = crate::tests::Sample::new(&[("a/x.js", ""), ("b/dist/owned.js", "")]);
        let errors = |outputs: &[(&str, &str)]| {
            let projects: Vec<_> = outputs
                .iter()
                .map(|(name, output)| {
                    let mut project = project(name, &[], &["build"]);
                    project.tasks.get_mut("build").unwrap().outputs = vec![(*output).to_owned()];
                    project
                })
                .collect();
            let mut findings = Findings::default();
            check_outputs(&sample.repository(), &projects, &mut findings);
            findings.errors.join("\n")
        };
        assert_eq!(errors(&[("a", "a/dist/**"), ("b", "b/out/**")]), "");
        for (output, why) in [
            ("../x/**", "not a clean"),
            ("a/./x", "not a clean"),
            ("/x", "not a clean"),
            ("a/.env", "secret policy"),
            ("a/.aws/**", "secret policy"),
            ("b/dist/**", "owned) file b/dist/owned.js"),
            ("a/x.js", "owned) file a/x.js"),
        ] {
            assert!(errors(&[("a", output)]).contains(why), "{output}: {}", errors(&[("a", output)]));
        }
        assert!(errors(&[("a", "out/**"), ("b", "out/b/**")]).contains("ambiguous output ownership: js-a#build (out/**) and js-b#build (out/b/**)"));
    }
}

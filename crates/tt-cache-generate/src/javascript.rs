mod entries;
mod typescript;
mod workspace;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use tt_cache_plan::{JavaScript, files::join, from_registry};
use tt_cache_stage::Glob;

use crate::{
    project::{Key, Lang, Mode, Project, Task, shown},
    repository::{Findings, Repository},
};

/// Files in the root that every package can read.
const SHARED: [&str; 9] = [
    "pnpm-workspace.yaml",
    ".yarnrc.yml",
    ".yarnrc",
    "bunfig.toml",
    "package.json",
    "tsconfig.base.json",
    "tsconfig.json",
    ".nvmrc",
    ".node-version",
];
const SCRIPTS: [&str; 4] = ["build", "bundle", "test", "lint"];

/// What `npm init` writes when there are no tests.
static NO_TEST: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^\s*echo\s+["']?Error: no test specified["']?\s*&&\s*exit\s+1\s*$"#).expect("a constant"));
static COMMANDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&&|\|\||[;|&\n]").expect("a constant"));
static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w:.-]+").expect("a constant"));

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Manifest {
    name: Option<String>,
    scripts: BTreeMap<String, Value>,
    workspaces: Value,
    dependencies: BTreeMap<String, Value>,
    dev_dependencies: BTreeMap<String, Value>,
    peer_dependencies: BTreeMap<String, Value>,
    optional_dependencies: BTreeMap<String, Value>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Manifest {
    fn read(repository: &Repository, dir: &str) -> Result<Self, String> {
        let path = join(dir, "package.json");
        let text = std::fs::read_to_string(repository.path(&path)).map_err(|e| format!("cannot read {path}: {e}"))?;
        serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("cannot read {path}: {e}"))
    }

    fn script(&self, name: &str) -> Option<&str> {
        self.scripts.get(name)?.as_str()
    }

    /// The script, and the scripts of the package that it names.
    fn script_with_others(&self, name: &str) -> String {
        let (mut seen, mut todo, mut text) = (BTreeSet::new(), vec![name], String::new());
        while let Some(name) = todo.pop() {
            let Some(script) = self.script(name).filter(|_| seen.insert(name)) else { continue };
            text.push_str(script);
            text.push('\n');
            todo.extend(WORD.find_iter(script).map(|word| word.as_str()).filter(|word| self.scripts.contains_key(*word)));
        }
        text
    }

    /// What it needs also without a development install.
    fn needs(&self) -> impl Iterator<Item = &String> {
        self.dependencies.keys().chain(self.peer_dependencies.keys()).chain(self.optional_dependencies.keys())
    }
}

pub async fn find(repository: &Repository, findings: &mut Findings) -> Result<Vec<Project>, String> {
    let Some(js) = &repository.javascript else { return Ok(Vec::new()) };
    let dirs = workspace::packages(repository, js, findings).await?;
    let packages = dirs.into_iter().map(|dir| Ok((Manifest::read(repository, &dir)?, dir))).collect::<Result<Vec<_>, String>>()?;
    if let Some(warning) = js.warning(&repository.root).filter(|_| !packages.is_empty()) {
        findings.warnings.push(format!("js: {warning}"));
    }
    // the lockfile is not one of them: each package has its own part of it in the key
    let mut shared: Vec<_> = SHARED.iter().filter(|name| repository.has(name)).map(|name| (*name).to_owned()).collect();
    // of patch-package and Bun. Unlike the lockfile of pnpm, theirs do not say what is in a patch. Also when there is none yet: a first patch does not
    // change the graph
    if !js.manager.is_strict() {
        shared.push("patches/**".to_owned());
    }
    let mut projects = Vec::new();
    for (manifest, dir) in &packages {
        let folder = repository.path(dir);
        let name = manifest.name.clone().unwrap_or_else(|| folder.file_name().unwrap_or_default().to_string_lossy().into_owned());
        let mut project = Project::new(Lang::JavaScript, &name, dir, dir, &name.replace('@', "").replace('/', "-"));
        if !dir.is_empty() {
            project.shared_inputs.clone_from(&shared);
        }
        let outputs = outputs(repository, dir, manifest);
        if let Err(why) = &outputs {
            findings.warnings.push(format!("{}: {why}", project.slug));
        }
        for script in SCRIPTS {
            if let Some(text) = manifest.script(script).filter(|text| !NO_TEST.is_match(text)) {
                project.tasks.insert(script.to_owned(), task(script, text, dir, &outputs, js, &repository.root));
            }
        }
        projects.push(project);
    }
    let names: BTreeMap<_, _> = projects.iter().map(|project| (project.name.clone(), project.key())).collect();
    // the other package managers are not asked: a build then waits for a package that it may not use
    let lockfile = js.lockfile.as_ref().filter(|_| js.manager.is_strict()).and_then(|name| std::fs::read_to_string(repository.path(name)).ok());
    let released = lockfile.and_then(|text| from_registry(&text)).unwrap_or_default();
    for (project, (manifest, _)) in projects.iter_mut().zip(&packages) {
        let key = project.key();
        let needed = manifest.needs().chain(manifest.dev_dependencies.keys()).filter_map(|name| names.get(name));
        project.deps = needed.filter(|other| **other != key).cloned().collect();
        // the root has every other package in its folder, so its sources are no plain input
        let released = released.get(if project.dir.is_empty() { "." } else { &project.dir }).into_iter().flatten();
        let released = released.filter_map(|name| names.get(name)).filter(|other| project.deps.contains(*other) && !other.1.is_empty());
        project.released = released.cloned().collect();
    }
    let manifests: Vec<_> = packages.iter().map(|(manifest, _)| manifest).collect();
    cut_loops(&mut projects, &manifests, &names, findings);
    Ok(projects)
}

/// What the build of a package writes: where its entries are, and the `outDir` when it runs the TypeScript compiler or when no entry says more. What is
/// still missing, the task finds out when it runs. An error is a build that tt-cache does not start, because it would write over files of the user.
fn outputs(repository: &Repository, dir: &str, manifest: &Manifest) -> Result<Vec<String>, String> {
    let mut found = entries::outputs(repository, dir, &manifest.other);
    let scripts = ["build", "bundle"];
    let config = typescript::Config::read(&repository.path(&join(dir, "tsconfig.json")));
    let flag = scripts.iter().find_map(|name| typescript::flag(manifest.script(name)?));
    let out = flag.as_ref().map(|flag| repository.path(dir).join(flag)).or(config.out);
    let runs_compiler = || scripts.iter().any(|name| typescript::is_compiler(&manifest.script_with_others(name)));
    if let Some(out) = out.filter(|_| !config.makes_nothing && (flag.is_some() || found.is_empty() || runs_compiler())) {
        let path = repository.relative(&out);
        let own = path.as_ref().filter(|path| tt_cache_plan::files::is_below(path, dir) && !path.is_empty() && *path != dir);
        let Some(own) = own else {
            let place = path.map_or_else(|| out.display().to_string(), |path| shown(&path).to_owned());
            return Err(format!(
                "the effective tsconfig outDir ({place}) is not a dedicated directory inside {}: tt-cache will not run a build that writes there in place",
                shown(dir)
            ));
        };
        found.push(format!("{own}/**"));
    }
    let mut found = entries::without_nested(found);
    if found.is_empty() {
        found.push(format!("{}/**", join(dir, "dist")));
    }
    match found.iter().map(|glob| Glob::from(glob.clone())).find(|glob| repository.is_tracked(glob.root())) {
        Some(owned) => Err(format!(
            "output dir {} (tsconfig outDir / package.json) contains git-tracked files: tt-cache will not run a build that writes there in place (point \
             outDir at a dedicated, ignored directory)",
            owned.root()
        )),
        None => Ok(found),
    }
}

/// The script runs in the package: it finds the other packages of the workspace at their real places.
fn task(name: &str, script: &str, dir: &str, outputs: &Result<Vec<String>, String>, js: &JavaScript, root: &Path) -> Task {
    let native = format!("{} run {name}", js.manager);
    let mut task = Task { cwd: dir.to_owned(), steps: vec![js.script(name, root)], native, mode: Mode::InPlace, ..Task::default() };
    let refuse = |task: &mut Task, message: &str, why: &str| {
        task.steps = vec![format!("echo {} >&2", quoted(message)), "false".to_owned()];
        task.uncached = Some(why.to_owned());
    };
    if js.lockfile.is_none() {
        let missing = js.missing();
        refuse(&mut task, &format!("tt-cache: {missing}: tt-cache never creates one in your checkout"), &missing);
    }
    if !matches!(name, "build" | "bundle") {
        return task;
    }
    match outputs {
        Err(why) => refuse(&mut task, &format!("tt-cache: refused: {why}"), why),
        Ok(outputs) => {
            let commands: Vec<_> = COMMANDS.split(script).filter(|command| !command.trim().is_empty()).collect();
            let checks = commands.iter().filter(|command| command.contains("--noEmit")).count();
            if checks < commands.len() {
                task.outputs.clone_from(outputs);
                // only the first one is sure: an entry can come from another script, and `tsc --noEmit && ...` may make nothing
                task.optional = outputs[usize::from(checks == 0)..].to_vec();
            }
        }
    }
    task
}

/// For a shell.
fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r#"'"'"'"#))
}

/// Turborepo refuses a graph with a loop, and package managers allow one. A dev-dependency in a loop is left out. The build can still read that package, and
/// no key would show it, so the project runs uncached.
fn cut_loops(projects: &mut [Project], manifests: &[&Manifest], names: &BTreeMap<String, Key>, findings: &mut Findings) {
    let graph = |projects: &[Project]| projects.iter().map(|project| (project.key(), project.deps.clone())).collect::<BTreeMap<_, _>>();
    let before = graph(projects);
    for (project, manifest) in projects.iter_mut().zip(manifests) {
        let (key, hard) = (project.key(), manifest.needs().collect::<BTreeSet<_>>());
        let is_loop = |other: &&Key| **other != key && reaches(&before, other, &key);
        let soft = manifest.dev_dependencies.keys().filter(|name| !hard.contains(name));
        let cut: Vec<_> = soft.filter_map(|name| names.get(name).filter(is_loop).map(|key| (name.as_str(), key))).collect();
        if cut.is_empty() {
            continue;
        }
        let others = cut.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
        let why = format!("dev-dependency cycle with {others}: not built first, and not in this project's key");
        findings.warnings.push(format!("{}: {why}", project.slug));
        project.deps.retain(|dep| !cut.iter().any(|(_, key)| *key == dep));
        project.released.retain(|dep| project.deps.contains(dep));
        for task in project.tasks.values_mut() {
            task.uncached.get_or_insert_with(|| why.clone());
        }
    }
    let after = graph(projects);
    for project in projects.iter().filter(|project| project.deps.iter().any(|other| reaches(&after, other, &project.key()))) {
        findings.warnings.push(format!("{}: is in a dependency cycle that is not only dev-dependencies: turbo refuses to run it", project.slug));
    }
}

fn reaches(graph: &BTreeMap<Key, BTreeSet<Key>>, from: &Key, to: &Key) -> bool {
    let (mut seen, mut todo) = (BTreeSet::from([from]), vec![from]);
    while let Some(key) = todo.pop() {
        if key == to {
            return true;
        }
        todo.extend(graph.get(key).into_iter().flatten().filter(|next| seen.insert(*next)));
    }
    false
}

#[cfg(test)]
mod tests;

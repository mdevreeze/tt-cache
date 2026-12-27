//! `[dotnet] solution = "X.sln"`: one task builds everything in the solution, in place, as `dotnet build` does.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde_json::json;
use tt_cache_plan::files::join;

use super::{
    Dotnet, new_project,
    solution_file::Members,
    stem,
    steps::{self, Commands, CompileCache},
};
use crate::{
    project::{Key, Lang, Mode, Project, Task},
    repository::{Findings, Repository, split},
    settings::{FILE, Solution},
};

/// A solution for the `dotnet` command, without the projects that it cannot build. The name in `.turboturbo`, and the text.
pub type Filter = (String, String);

/// Puts one project in the place of all those that the solution builds. Each test project keeps its tests, which run on that build.
pub fn build_as_one(
    repository: &Repository,
    settings: &Solution,
    projects: Vec<Project>,
    findings: &mut Findings,
) -> Result<(Vec<Project>, Option<Filter>), String> {
    let file = join("", &settings.solution);
    if !repository.has(&file) || file.starts_with("..") || !(file.ends_with(".sln") || file.ends_with(".slnx")) {
        return Err(format!("{FILE} [dotnet]: solution {file:?} is not a .sln/.slnx file in the repo"));
    }
    let members = Members::read(&repository.path(&file), &repository.configuration)?;
    let in_checkout = |paths: &[String]| paths.iter().map(|path| join(split(&file).0, path)).collect::<Vec<_>>();
    let (built, left_out) = (in_checkout(&members.built), in_checkout(&members.left_out));
    if !left_out.is_empty() {
        findings.notes.push(format!(
            "solution mode: {file}: {} not built in configuration {} (the solution's configuration mapping): no task and no outputs expected, unless a \
             project that is built references it",
            left_out.join(", "),
            repository.configuration
        ));
    }
    if built.is_empty() {
        return Ok((projects, None));
    }
    let by_key: BTreeMap<_, _> = projects.iter().map(|project| (project.key(), project)).collect();
    if let Some(unknown) = built.iter().find(|path| !by_key.contains_key(&(Lang::Dotnet, (*path).clone()))) {
        return Err(format!("{file}: project {unknown} was not discovered (msbuild evaluation failed?)"));
    }
    let absorbed = with_references(&built, &by_key);
    let find = |name: &String| {
        let found: Vec<_> = absorbed.iter().filter(|project| project.is_named(name)).collect();
        if let [project] = found[..] {
            Ok(project.key())
        } else {
            Err(format!("{FILE} [dotnet] test_projects: {name:?} names no project built by {file}"))
        }
    };
    let tests = settings.test_projects.iter().map(find).collect::<Result<BTreeSet<_>, _>>()?;
    let asks: Vec<_> =
        absorbed.iter().filter_map(|project| project.dotnet.as_ref()).filter(|dotnet| dotnet.wants_lockfile && !dotnet.has_lockfile).collect();
    if !asks.is_empty() {
        let files = asks.iter().map(|dotnet| &*dotnet.file).collect::<Vec<_>>().join(", ");
        return Err(format!("{file}: {files} ask(s) for a lockfile but have none: a solution restore would create it"));
    }

    // the outputs name the folder of the checkout, so it is part of the key. It cannot be mapped away: tests find their sources by it
    let filter = (!members.unsupported.is_empty()).then(|| filter(&file, &built));
    let target = filter.as_ref().map_or_else(|| split(&file).1.to_owned(), |(name, _)| up_to(split(&file).0, &format!(".turboturbo/{name}")));
    if let Some((name, _)) = &filter {
        let skipped = members.unsupported.join(", ");
        findings.notes.push(format!(
            "solution mode: {file}: {skipped} cannot be built by the dotnet CLI: building .turboturbo/{name} (the solution minus those)"
        ));
    }
    let solution = solution_project(repository, settings, &file, &target, &absorbed);
    let test_projects: Vec<_> =
        absorbed.iter().filter(|project| tests.contains(&project.key()) || project.dotnet.as_ref().is_some_and(|dotnet| dotnet.is_test)).collect();
    findings.notes.push(format!(
        "solution mode: {file} builds {} projects in one task ({}); {} test project(s) run --no-build on it",
        absorbed.len(),
        solution.id("build"),
        test_projects.len()
    ));
    if settings.compile_cache {
        findings.notes.push(format!(
            "solution mode: {file}: per-project compile cache on (C# CoreCompile outputs; [dotnet] compile_cache = false turns it off)"
        ));
    }
    if settings.project_cache {
        findings.notes.push("solution mode: experimental local MSBuild project cache enabled for clean builds".to_owned());
    }

    let (key, configuration) = (solution.key(), &*repository.configuration);
    let test_projects: Vec<_> = test_projects.into_iter().map(|project| tests_on(project, &key, configuration)).collect();
    let gone: BTreeSet<_> = absorbed.iter().map(|project| project.key()).collect();
    let mut others: Vec<_> = projects.iter().filter(|project| !gone.contains(&project.key())).cloned().collect();
    // what the solution does not build in this configuration, tt-cache does not build either
    let needed: BTreeSet<_> = others.iter().flat_map(|project| project.deps.clone()).collect();
    others.retain(|project| project.lang != Lang::Dotnet || !left_out.contains(&project.ident) || needed.contains(&project.key()));
    for project in &mut others {
        project.deps = std::mem::take(&mut project.deps).into_iter().map(|dep| if gone.contains(&dep) { key.clone() } else { dep }).collect();
    }
    others.push(solution);
    others.extend(test_projects);
    Ok((others, filter))
}

/// MSBuild also builds what the projects reference. By folder.
fn with_references<'a>(files: &[String], projects: &BTreeMap<Key, &'a Project>) -> Vec<&'a Project> {
    let mut todo: Vec<_> = files.iter().map(|file| (Lang::Dotnet, file.clone())).collect();
    let mut found = BTreeMap::new();
    while let Some(key) = todo.pop() {
        if let Some(project) = projects.get(&key).filter(|project| project.lang == Lang::Dotnet)
            && found.insert(key, *project).is_none()
        {
            todo.extend(project.deps.iter().cloned());
        }
    }
    let mut found: Vec<_> = found.into_values().collect();
    found.sort_by(|a, b| (&a.dir, &a.ident).cmp(&(&b.dir, &b.ident)));
    found
}

fn solution_project(repository: &Repository, settings: &Solution, file: &str, target: &str, absorbed: &[&Project]) -> Project {
    let name = stem(file);
    let mut project = new_project(&name, file, &format!("sln-{name}"));
    let mut all = Dotnet { file: file.to_owned(), ..Dotnet::default() };
    let mut shared = BTreeSet::from([file.to_owned()]);
    for one in absorbed {
        let Some(dotnet) = &one.dotnet else { continue };
        project.dirs.push(one.dir.clone());
        all.members.push(dotnet.file.clone());
        all.nuget.extend(dotnet.nuget.iter().cloned());
        all.lock_paths.extend(dotnet.lock_paths.iter().cloned());
        all.assemblies.extend(dotnet.assemblies.clone());
        all.source_suffixes.extend(dotnet.source_suffixes.iter().cloned());
        all.declared.extend(dotnet.declared.iter().cloned());
        all.intermediates.extend(dotnet.intermediates.iter().cloned());
        all.outputs.extend(dotnet.outputs.iter().cloned());
        all.is_open |= dotnet.is_open;
        for (folder, ends) in &dotnet.watched {
            all.watched.entry(folder.clone()).or_default().extend(ends.iter().cloned());
        }
        if let Some(why) = &dotnet.uncached {
            all.uncached.get_or_insert_with(|| format!("{}: {why}", one.slug));
        }
        shared.extend(one.shared_inputs.iter().cloned());
        project.secret_files.extend(one.secret_files.iter().cloned());
    }
    let is_in_tree = |path: &String| project.dirs.iter().any(|dir| path == dir || tt_cache_plan::files::is_below(path, dir));
    project.shared_inputs = shared.into_iter().filter(|path| path == file || !is_in_tree(path)).collect();
    let cache = match (settings.compile_cache, settings.project_cache) {
        (false, _) => CompileCache::Off,
        (true, false) => CompileCache::On,
        (true, true) => CompileCache::WithProjects,
    };
    let steps = steps::solution(target, &repository.configuration, cache);
    let build = Task {
        cwd: project.dir.clone(),
        in_place: steps.clone(),
        steps,
        outputs: all.outputs.iter().cloned().collect(),
        uncached: all.uncached.clone(),
        mode: Mode::InPlace,
        native: format!("dotnet build {target} -c {}", repository.configuration),
        ..Task::default()
    };
    project.tasks.insert("build".to_owned(), build);
    project.dotnet = Some(all);
    project
}

/// Only the tests of a project. They need nothing but the build of the solution.
fn tests_on(project: &Project, solution: &Key, configuration: &str) -> Project {
    let mut project = project.clone();
    project.deps = BTreeSet::from([solution.clone()]);
    if let Some(dotnet) = &project.dotnet {
        let steps = Commands { file: dotnet.file_name(), locked: dotnet.locked(), configuration }.test_built();
        let test = Task {
            cwd: project.dir.clone(),
            in_place: steps.clone(),
            steps,
            uncached: dotnet.uncached.clone(),
            mode: Mode::InPlace,
            native: format!("dotnet test {} --no-build -c {configuration}", dotnet.file_name()),
            ..Task::default()
        };
        project.tasks = BTreeMap::from([("test".to_owned(), test)]);
    }
    project
}

fn filter(solution: &str, projects: &[String]) -> Filter {
    let dir = split(solution).0;
    let paths: Vec<_> = projects.iter().map(|path| up_to(dir, path).replace('/', "\\")).collect();
    let text = json!({ "solution": { "path": up_to(".turboturbo", solution), "projects": paths } });
    (format!("{}.slnf", stem(solution)), crate::render::pretty(&text))
}

/// The path to a file as seen from a folder.
fn up_to(folder: &str, path: &str) -> String {
    let (from, to): (Vec<_>, Vec<_>) = (Path::new(folder).iter().collect(), Path::new(path).iter().collect());
    let same = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let names = std::iter::repeat_n("..".as_ref(), from.len() - same).chain(to[same..].iter().copied());
    names.collect::<std::path::PathBuf>().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_from_a_folder() {
        for (folder, path, expected) in [("", "a/b", "a/b"), ("a", "a/b", "b"), ("a/c", "a/b/x", "../b/x"), (".turboturbo", "s/X.sln", "../s/X.sln")]
        {
            assert_eq!(up_to(folder, path), expected);
        }
        let (name, text) = filter("src/X.sln", &["src/a/A.csproj".to_owned(), "lib/B.csproj".to_owned()]);
        assert_eq!(name, "X.slnf");
        assert!(text.contains(r#""path": "../src/X.sln""#) && text.contains(r#""a\\A.csproj""#) && text.contains(r#""..\\lib\\B.csproj""#), "{text}");
    }
}

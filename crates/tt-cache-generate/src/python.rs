use std::{collections::BTreeMap, sync::LazyLock};

use regex::Regex;
use toml::{Table, Value};
use tt_cache_plan::files::join;

use crate::{
    project::{Key, Lang, Project, Task},
    repository::{Findings, Repository, read_toml, split},
};

/// The name at the start of `name>=1.2; extra`.
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+").expect("a constant"));
static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[-_.]+").expect("a constant"));

pub fn find(repository: &Repository, findings: &mut Findings) -> Vec<Project> {
    let mut found = Vec::new();
    for path in repository.named("pyproject.toml") {
        let Some(manifest) = read_toml(&repository.path(path)) else { continue };
        let Some(name) = manifest.get("project").and_then(|project| project.get("name")).and_then(Value::as_str) else {
            continue;
        };
        let dir = split(path).0;
        found.push((Project::new(Lang::Python, name, dir, dir, name), manifest));
    }
    let names: BTreeMap<_, _> = found.iter().map(|(project, _)| (plain(&project.name), project.key())).collect();
    let dirs: BTreeMap<_, _> = found.iter().map(|(project, _)| (project.dir.clone(), project.key())).collect();
    let finish = |(mut project, manifest): (Project, Table)| {
        project.deps = dependencies(repository, &project, &manifest, &names, &dirs);
        project.uv_lock = repository.upwards(&project.dir, &["uv.lock"]).into_iter().next();
        project.shared_inputs = project.uv_lock.iter().cloned().chain(repository.upwards(&project.dir, &[".python-version"])).collect();
        add_tasks(repository, &mut project, &manifest);
        if project.uv_lock.is_none() {
            findings.warnings.push(format!("{}: {NO_LOCK}", project.slug));
        }
        project
    };
    found.into_iter().map(finish).collect()
}

const NO_LOCK: &str = "no uv.lock: tt-cache never creates one in your checkout (uv --locked refuses to run)";

/// Names that differ only in this are the same package.
fn plain(name: &str) -> String {
    SEPARATORS.replace_all(name, "-").to_lowercase()
}

fn groups(manifest: &Table) -> impl Iterator<Item = &str> {
    let groups = manifest.get("dependency-groups").and_then(Value::as_table).into_iter().flat_map(Table::values);
    groups.filter_map(Value::as_array).flatten().filter_map(Value::as_str)
}

fn dependencies(
    repository: &Repository,
    project: &Project,
    manifest: &Table,
    names: &BTreeMap<String, Key>,
    dirs: &BTreeMap<String, Key>,
) -> std::collections::BTreeSet<Key> {
    let at = |path: &[&str]| {
        path.iter().try_fold(None::<&Value>, |value, name| {
            let next = match value {
                Some(value) => value.get(*name),
                None => manifest.get(*name),
            };
            next.map(Some)
        })
    };
    let sources = at(&["tool", "uv", "sources"]).flatten().and_then(Value::as_table).into_iter().flatten();
    let by_source = sources.filter_map(|(name, source)| match source.get("path").and_then(Value::as_str) {
        Some(path) => dirs.get(&repository.relative(&repository.path(&project.dir).join(path))?),
        None => source.get("workspace")?.as_bool()?.then(|| names.get(&plain(name)))?,
    });
    let declared = at(&["project", "dependencies"]).flatten().and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str);
    let by_name = declared.chain(groups(manifest)).filter_map(|text| names.get(&plain(NAME.find(text)?.as_str())));
    by_source.chain(by_name).filter(|key| **key != project.key()).cloned().collect()
}

fn add_tasks(repository: &Repository, project: &mut Project, manifest: &Table) {
    let extras = manifest.get("project").and_then(|project| project.get("optional-dependencies"));
    let extras = extras.and_then(Value::as_table).into_iter().flat_map(Table::values).filter_map(Value::as_array).flatten().filter_map(Value::as_str);
    let has_tests = groups(manifest).chain(extras).any(|text| text.to_lowercase().contains("pytest"));
    let uncached = project.uv_lock.is_none().then(|| NO_LOCK.to_owned());
    let dist = join(&project.dir, "dist");
    let (venv, check) = (r#"export UV_PROJECT_ENVIRONMENT="$W/venv""#.to_owned(), "uv lock --check".to_owned());
    let build = Task {
        cwd: project.dir.clone(),
        steps: vec![venv.clone(), check.clone(), format!(r#"uv build --out-dir "$W/{dist}""#)],
        in_place: vec![venv.clone(), check, "uv build".to_owned()],
        outputs: vec![format!("{dist}/**")],
        uncached: uncached.clone(),
        native: "uv sync --locked && uv build".to_owned(),
        ..Task::default()
    };
    project.tasks.insert("build".to_owned(), build);
    if has_tests || repository.path(&join(&project.dir, "tests")).is_dir() {
        let run = "uv run --locked pytest -q -p no:cacheprovider".to_owned();
        // not next to the sources. Without any, every Python process that a test starts would compile all that it imports
        let cache = r#"export PYTHONPYCACHEPREFIX="$W/pycache""#.to_owned();
        let test = Task {
            cwd: project.dir.clone(),
            steps: vec![venv, cache, run],
            uncached,
            native: "uv run --locked pytest -q".to_owned(),
            ..Task::default()
        };
        project.tasks.insert("test".to_owned(), test);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Sample;

    #[test]
    fn projects() {
        let sample = Sample::new(&[
            ("uv.lock", ""),
            (
                "a/pyproject.toml",
                "[project]\nname = \"My.App\"\ndependencies = [\"my_lib>=1\", \"requests\"]\n[dependency-groups]\ndev = [\"pytest>=8\"]",
            ),
            ("b/pyproject.toml", "[project]\nname = \"my-lib\"\n[tool.uv.sources]\nother = { path = \"../c\" }"),
            ("c/pyproject.toml", "[project]\nname = \"other\""),
            ("tool/pyproject.toml", "[tool.ruff]\nline-length = 100"),
            ("c/tests/test_x.py", ""),
        ]);
        let mut findings = Findings::default();
        let projects = find(&sample.repository(), &mut findings);
        let shown =
            |project: &Project| (project.slug.clone(), project.deps.iter().map(|(_, dir)| dir.clone()).collect::<Vec<_>>(), project.tasks.len());
        assert_eq!(
            projects.iter().map(shown).collect::<Vec<_>>(),
            [
                ("py-my.app".to_owned(), vec!["b".to_owned()], 2),
                ("py-my-lib".to_owned(), vec!["c".to_owned()], 1),
                ("py-other".to_owned(), vec![], 2),
            ]
        );
        assert_eq!(projects[0].tasks["build"].outputs, ["a/dist/**"]);
        assert!(findings.warnings.is_empty() && projects[0].tasks["build"].uncached.is_none());
        std::fs::remove_file(sample.path("uv.lock")).unwrap();
        let projects = find(&sample.repository(), &mut findings);
        assert_eq!(projects[1].tasks["build"].uncached.as_deref(), Some(NO_LOCK));
        assert_eq!(findings.warnings.len(), 3);
    }
}

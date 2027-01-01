//! What `turboturbo.toml` says about the projects.

use std::{collections::BTreeSet, sync::LazyLock};

use regex::Regex;
use tt_cache_plan::{
    files::{is_below, join},
    has_secret, is_secret, why_not_public,
};
use tt_cache_stage::{Glob, policy::Policy};

use crate::{
    project::{Key, Lang, Link, Mode, Project, shown},
    repository::{Findings, Repository, split},
    settings::{self, FILE},
};

/// Files that are nothing but a secret. A key can only say that they are there.
const KEY_FILES: [&str; 4] = [".pem", ".key", ".pfx", ".p12"];
const BUILDS: [&str; 2] = ["build", "bundle"];

/// A path in a script that starts with `./` or `../`.
static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"["'`]((?:\.\.?/)+[A-Za-z0-9_@./-]+)["'`]"#).expect("a constant"));

impl Project {
    /// By its folder or its project file.
    pub fn is_named(&self, name: &str) -> bool {
        let name = join("", name);
        self.dir == name || self.dotnet.as_ref().is_some_and(|dotnet| dotnet.file == name || dotnet.members.contains(&name))
    }
}

/// `None` when no project or more than one has the name.
fn find(projects: &[Project], name: &str) -> Option<usize> {
    let mut found = projects.iter().enumerate().filter(|(_, project)| project.is_named(name)).map(|(at, _)| at);
    found.next().filter(|_| found.next().is_none())
}

/// Connects the producers and consumers of `[[link]]`.
pub fn connect(repository: &Repository, projects: &mut [Project], findings: &mut Findings) {
    for link in &repository.settings.links {
        if let Err(why) = connect_one(repository, link, projects, findings) {
            findings.errors.push(format!("{FILE}: {why}"));
        }
    }
}

fn connect_one(repository: &Repository, link: &settings::Link, projects: &mut [Project], findings: &mut Findings) -> Result<(), String> {
    let (from, to) = (find(projects, &link.producer), find(projects, &link.consumer));
    let Some((from, to)) = from.zip(to).filter(|(from, to)| from != to) else {
        return Err(format!("producer {:?} / consumer {:?} do not name two distinct, unambiguous projects", link.producer, link.consumer));
    };
    let (producer, name) = (&projects[from], &link.producer_task);
    if !producer.tasks.contains_key(name) {
        return Err(format!("{} has no task {name:?}", producer.slug));
    }
    let consumer = &projects[to];
    let tasks: Vec<_> = if link.consumer_tasks.is_empty() { consumer.tasks.keys().cloned().collect() } else { link.consumer_tasks.clone() };
    if let Some(unknown) = tasks.iter().find(|task| !consumer.tasks.contains_key(*task)) {
        return Err(format!("{} has no task {unknown:?}", consumer.slug));
    }
    for path in link.artifacts() {
        if join("", path) != *path || !is_below(path, &producer.dir) {
            return Err(format!("artifact {path:?} must be a repo-relative path inside {}", shown(&producer.dir)));
        }
        if repository.is_tracked(path) {
            return Err(format!("artifact {path:?} is git-tracked (owned): it cannot be a task output"));
        }
        if Policy::get().is_secret(path) {
            return Err(format!("artifact {path:?} matches the secret policy"));
        }
    }
    let (key, producer_id, consumer_slug) = (producer.key(), producer.slug.clone(), consumer.slug.clone());
    if let Some(task) = projects[from].tasks.get_mut(name) {
        task.outputs.extend_from_slice(link.artifacts());
        if let Some(command) = &link.command {
            // it writes in the project, so the whole task does
            if !task.in_place.is_empty() {
                task.steps.clone_from(&task.in_place);
            } else if task.mode == Mode::Redirect {
                task.steps = vec![task.native.clone()];
            }
            task.steps.push(command.clone());
            task.native = format!("{} && {command}", task.native);
            (task.mode, task.shared) = (Mode::InPlace, None);
        } else {
            findings.warnings.push(format!("link {producer_id} -> {consumer_slug}: no `command`; the artifact must be produced by {name} itself"));
        }
    }
    for task in &tasks {
        let link = Link { project: key.clone(), task: name.clone() };
        projects[to].links.entry(task.clone()).or_default().push(link);
    }
    let (tasks, files) = (tasks.join(","), link.artifacts().join(", "));
    findings.notes.push(format!("link {consumer_slug}[{tasks}] <- {producer_id}#{name}: declared in {FILE} (artifact {files})"));
    Ok(())
}

pub fn apply_overrides(repository: &Repository, projects: &mut [Project], findings: &mut Findings) {
    for one in &repository.settings.overrides {
        let Some(at) = find(projects, &one.project) else {
            let known: BTreeSet<_> = projects.iter().map(|project| shown(&project.ident)).collect();
            let known = known.into_iter().collect::<Vec<_>>().join(", ");
            findings.errors.push(format!("{FILE} override: {:?} names no (unique) project; known: {known}", one.project));
            continue;
        };
        let project = &mut projects[at];
        if !one.outputs.is_empty() && project.lang != Lang::JavaScript {
            findings.errors.push(format!("{FILE} override: outputs is for JavaScript packages, and {:?} is {}", one.project, project.lang.id()));
        } else if !one.outputs.is_empty() {
            let outputs: Vec<_> = one.outputs.iter().map(|glob| join(&project.dir, glob)).collect();
            for (_, task) in project.tasks.iter_mut().filter(|(name, _)| BUILDS.contains(&name.as_str())) {
                task.outputs.clone_from(&outputs);
                task.optional.clear();
            }
        }
        if !one.unread.is_empty() {
            project.unread = one.unread.iter().map(|glob| join(&project.dir, glob)).collect();
            findings.notes.push(format!("OVERRIDE: {} never reads {} {}", project.slug, project.unread.join(", "), one.reason).trim_end().to_owned());
        }
        for pattern in &one.inputs {
            let glob = Glob::from(join(&project.dir, pattern));
            let mut files = repository.tracked().iter().filter(|path| glob.matches(path)).peekable();
            if files.peek().is_none() {
                findings
                    .errors
                    .push(format!("{FILE} override: inputs has {pattern:?}, which is no file in Git (paths start at the folder of the project)"));
            } else if let Some(secret) = files.find(|path| is_secret(&repository.root, path)) {
                findings.errors.push(format!("{FILE} override: inputs has {pattern:?}, but no key may have a secret: {secret}"));
            } else {
                project.inputs.push(glob.text);
            }
        }
        if one.secrets.is_some() {
            exclude_secrets(repository, project, &one.reason, findings);
        }
    }
}

fn exclude_secrets(repository: &Repository, project: &mut Project, reason: &str, findings: &mut Findings) {
    let is_source = |path: &&String| split(path).0.split('/').all(|name| name.is_empty() || !tt_cache_plan::files::is_no_source(name));
    // only what Git has: the files of one developer must not change the graph
    let tracked: BTreeSet<_> = project.folders().iter().flat_map(|dir| repository.tracked_in(dir)).collect();
    let secrets =
        tracked.into_iter().filter(is_source).filter(|path| is_secret(&repository.root, path) || has_secret(&repository.root, path));
    let (files, others): (Vec<_>, Vec<_>) = secrets.cloned().partition(|path| is_key_file(path));
    if !others.is_empty() {
        findings.warnings.push(format!(
            "override {} secrets: {} hold(s) a secret but is no pure key file ({}): not excluded, the project and its consumers run uncached",
            project.slug,
            others.join(", "),
            KEY_FILES.join(" ")
        ));
    }
    let list = if files.is_empty() { "none found".to_owned() } else { files.join(", ") };
    if files.is_empty() {
        findings.warnings.push(format!("override {} secrets: no tracked key file in {}: nothing to exclude", project.slug, shown(&project.dir)));
    }
    findings.notes.push(format!("OVERRIDE: {} secrets=exclude ({list}) {reason}", project.slug).trim_end().to_owned());
    project.secret_files.extend(files);
}

fn is_key_file(path: &str) -> bool {
    KEY_FILES.contains(&&*crate::repository::ending(path)) || KEY_FILES.contains(&&*split(path).1.to_lowercase())
}

/// An excluded file is out of every project whose inputs would have it. A copy of it may be in the outputs of the project and of those that build it.
pub fn spread_secrets(projects: &mut [Project]) -> Vec<String> {
    let all: BTreeSet<_> = projects.iter().flat_map(|project| project.secret_files.clone()).collect();
    for project in projects.iter_mut() {
        let shared = project.shared_inputs.iter().filter_map(|input| input.strip_suffix("/**"));
        let roots: Vec<_> = project.folders().iter().map(String::as_str).chain(shared).collect();
        let covered: Vec<_> = all.iter().filter(|file| roots.iter().any(|root| is_below(file, root))).cloned().collect();
        project.secret_files.extend(covered);
    }
    let sources: Vec<BTreeSet<_>> = projects
        .iter()
        .map(|project| crate::graph::closure(project, projects).into_iter().chain([project]).flat_map(|one| one.secret_files.clone()).collect())
        .collect();
    projects.iter_mut().zip(sources).for_each(|(project, sources)| project.secret_sources = sources);
    all.into_iter().collect()
}

/// The `.env` files that the user declared to have only settings. Others that look like it are a suggestion.
pub fn public_env(repository: &Repository, findings: &mut Findings) -> Vec<String> {
    let mut files = BTreeSet::new();
    for one in &repository.settings.public_env {
        let path = join("", &one.file);
        let why = if !is_env_file(&path) {
            "is not a .env file".to_owned()
        } else if !repository.tracked().contains(&path) || repository.path(&path).is_symlink() {
            "is not a git-tracked regular file: a local .env is never an input".to_owned()
        } else if let Some(why) = why_not_public(&repository.root, &path) {
            format!("{why}: it stays out of the cache")
        } else {
            findings.notes.push(format!("PUBLIC ENV: {path} is an input of every project ({})", one.reason.trim()));
            files.insert(path);
            continue;
        };
        findings.errors.push(format!("{FILE} public_env: {path:?} {why}"));
    }
    let is_new = |path: &&String| !files.contains(*path) && is_env_file(path) && Policy::get().is_secret(path) && !repository.settings.excludes(path);
    let looks_public = |path: &&String| !repository.path(path).is_symlink() && why_not_public(&repository.root, path).is_none();
    for path in repository.tracked().iter().filter(is_new).filter(looks_public) {
        findings.suggestions.push(format!(
            "{path} is tracked, and projects that may read it run uncached. If it holds no secret, add to {FILE}: [[public_env]] file = \"{path}\", reason \
             = \"...\""
        ));
    }
    files.into_iter().collect()
}

/// Not one in a folder that has only secrets.
fn is_env_file(path: &str) -> bool {
    let path = path.to_lowercase();
    let (folder, name) = split(&path);
    (name == ".env" || name.starts_with(".env.") && name.len() > 5) && !Policy::get().is_secret(&format!("{folder}/x"))
}

/// The members of a workspace that `exclude` names: its own tool lists them too.
pub fn drop_excluded(repository: &Repository, projects: Vec<Project>, findings: &mut Findings) -> Vec<Project> {
    let (gone, kept): (Vec<_>, Vec<_>) = projects.into_iter().partition(|project| repository.settings.excludes(&project.dir));
    let gone: BTreeSet<Key> = gone.iter().map(Project::key).collect();
    for project in &kept {
        if let Some((_, needed)) = project.deps.intersection(&gone).next() {
            findings.errors.push(format!("{FILE}: exclude has {needed}, but {} depends on it", shown(&project.dir)));
        }
    }
    kept
}

/// Guesses only: a script next to a project that names a path in another project.
pub fn suggest(repository: &Repository, projects: &[Project], findings: &mut Findings) {
    let is_script =
        |path: &&String| [".mjs", ".js", ".cjs", ".ts", ".sh", ".py"].iter().any(|end| path.ends_with(end)) && !split(path).1.contains(".test.");
    for path in repository.sources.iter().filter(is_script) {
        let dir = split(path).0;
        let users: Vec<_> = projects.iter().filter(|project| project.dir == dir).collect();
        let is_small = || repository.path(path).metadata().is_ok_and(|meta| meta.len() < 200_000);
        if users.is_empty() || !is_small() {
            continue;
        }
        let text = String::from_utf8_lossy(&std::fs::read(repository.path(path)).unwrap_or_default()).into_owned();
        for used in PATH.captures_iter(&text).map(|found| join(dir, &found[1])) {
            for user in &users {
                let is_linked = |owner: &Project| user.links.values().flatten().any(|link| link.project == owner.key());
                let is_other = |owner: &&Project| {
                    !owner.dir.is_empty() && (used == owner.dir || is_below(&used, &owner.dir)) && dir != owner.dir && !is_below(dir, &owner.dir)
                };
                for owner in projects.iter().filter(is_other).filter(|owner| !is_below(&owner.dir, dir) && !is_linked(owner)) {
                    findings.suggestions.push(format!(
                        "{} reads {used} ({path}): looks like a dependency on {}; declare it in {FILE} as [[link]] producer=\"{}\" consumer=\"{}\" \
                         artifact=\"{used}\" command=\"...\" (NOT applied)",
                        shown(dir),
                        owner.dir,
                        owner.dir,
                        shown(dir)
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Sample;

    fn errors(settings: &str, files: &[(&str, &str)]) -> (Vec<String>, String, usize) {
        let sample = Sample::new(&[files, &[("turboturbo.toml", settings), ("server.key", "")]].concat());
        sample.write("local/.env", "A=1");
        let mut findings = Findings::default();
        let files = public_env(&sample.repository(), &mut findings);
        (files, findings.errors.join("\n"), findings.suggestions.len())
    }

    #[test]
    fn public_settings() {
        let of = |file: &str| format!("[[public_env]]\nfile = {file:?}\nreason = \"paths\"");
        for text in ["# paths\nPYTHONPATH=$PYTHONPATH:src\n", "API_TOKEN=\n"] {
            assert_eq!(errors(&of(".env"), &[(".env", text)]), (vec![".env".to_owned()], String::new(), 0), "{text}");
        }
        assert_eq!(errors("", &[(".env", "A=1")]).2, 1, "one that could be public is a suggestion");
        for text in ["API_TOKEN=hunter2\n", "export DB_PASSWORD='hunter2'\n", "#OLD_SECRET=hunter2\n", "URL=postgres://me:hunter2@db/x\n"] {
            let (files, why, suggestions) = errors(&of(".env"), &[(".env", &format!("A=1\n{text}"))]);
            assert!(files.is_empty() && why.contains("looks like a credential") && suggestions == 0, "{why}");
            assert!(!why.contains("hunter2"), "the value is never shown");
        }
        assert!(errors(&of("local/.env"), &[]).1.contains("not a git-tracked"));
        assert!(errors(&of("server.key"), &[]).1.contains("not a .env file"));
    }

    #[test]
    fn inputs_of_the_user() {
        let of = |inputs: &str| {
            let settings = format!("[[override]]\nproject = \"p\"\ninputs = {inputs}");
            let sample = Sample::new(&[("turboturbo.toml", settings.as_str()), ("shared/a", ""), ("p/x", ""), ("server.key", "")]);
            let (mut projects, mut findings) = ([Project::new(Lang::Rust, "p", "p", "p", "p")], Findings::default());
            apply_overrides(&sample.repository(), &mut projects, &mut findings);
            (projects[0].inputs.clone(), findings.errors.join("\n"))
        };
        assert_eq!(of(r#"["../shared/**", "x"]"#), (vec!["shared/**".to_owned(), "p/x".to_owned()], String::new()));
        for (inputs, why) in [(r#"["a"]"#, "no file in Git"), (r#"["../*.key"]"#, "may have a secret: server.key")] {
            let (inputs, errors) = of(inputs);
            assert!(inputs.is_empty() && errors.contains(why), "{errors}");
        }
    }

    #[test]
    fn key_files() {
        assert!(["a/x.pem", "a/localhost.KEY", "x.pfx", "a/x.p12"].iter().all(|path| is_key_file(path)));
        assert!(!["a/server.crt", "a/appsettings.json", "a/.env"].iter().any(|path| is_key_file(path)));
    }
}

mod evaluate;
mod examined;
mod includes;
mod msbuild;
mod solution;
mod solution_file;
mod steps;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use futures_util::{StreamExt, stream};
use regex::Regex;
use tt_cache_plan::files::join;

use crate::{
    project::{Key, Lang, Mode, Project, Task},
    repository::{Findings, Repository, split},
};
use evaluate::{Evaluated, evaluate};
use examined::Examined;
pub use examined::{Entry, Known};
use msbuild::Msbuild;
pub use solution::build_as_one;
use solution_file::Members;
use steps::Commands;

const TEMPLATE: &str = ".template.config/template.json";

static WANTED_SDK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"Requested SDK version: *(\S+)").expect("a constant"));

/// What only .NET projects have, or a solution with all of its projects.
#[derive(Clone, Debug, Default)]
pub struct Dotnet {
    /// The project file or the solution.
    pub file: String,
    /// The settings of NuGet that apply. They can have credentials, so only a cleaned copy goes into the key.
    pub nuget: BTreeSet<String>,
    /// Every lockfile that a restore could write.
    pub lock_paths: BTreeSet<String>,
    /// The project file of each assembly.
    pub assemblies: BTreeMap<String, String>,
    /// Endings of compiled sources that are not the usual ones.
    pub source_suffixes: BTreeSet<String>,
    /// Patterns outside the folder that the project files name.
    pub declared: BTreeSet<String>,
    /// Folders outside the project where a new file can become a source, with the endings that count.
    pub watched: BTreeMap<String, BTreeSet<String>>,
    /// Something can name any file in the checkout.
    pub is_open: bool,
    /// Only for a solution: the files of its projects.
    pub members: Vec<String>,
    /// Where it compiles before it writes the outputs.
    pub intermediates: BTreeSet<String>,
    pub outputs: BTreeSet<String>,
    pub uncached: Option<String>,
    pub has_lockfile: bool,
    pub wants_lockfile: bool,
    pub is_test: bool,
    /// No file of the user sets the folder of the outputs.
    pub can_redirect: bool,
}

impl Dotnet {
    pub fn is_solution(&self) -> bool {
        !self.members.is_empty()
    }

    fn file_name(&self) -> &str {
        split(&self.file).1
    }

    /// The flags of a restore. Without a lockfile this only turns off what the project asks for: for all projects it would also reach a reference that has a
    /// lockfile, and NuGet refuses that.
    fn locked(&self) -> &'static str {
        match (self.has_lockfile, self.wants_lockfile) {
            (true, _) => " --locked-mode",
            (false, true) => " -p:RestorePackagesWithLockFile=false",
            (false, false) => "",
        }
    }
}

pub async fn find(repository: &Repository, findings: &mut Findings) -> Result<Vec<Project>, String> {
    let is_project = |path: &&String| [".csproj", ".fsproj", ".vbproj"].iter().any(|end| path.ends_with(end));
    let files: Vec<_> = repository.sources.iter().filter(is_project).cloned().collect();
    if files.is_empty() {
        return Ok(Vec::new());
    }
    if !repository.has_program("dotnet") {
        return Err(format!("dotnet is not on PATH: {} .NET project(s) cannot be evaluated (install the .NET SDK)", files.len()));
    }
    let files = with_sdk(repository, files, findings).await;
    let mut found = evaluate_all(repository, files, findings).await?;

    let keys: BTreeMap<_, _> = found.projects.iter().map(|one| (one.project.ident.clone(), one.project.key())).collect();
    let mut projects = Vec::new();
    for Evaluated { mut project, references, entry, .. } in std::mem::take(&mut found.projects) {
        findings.examined.extend(entry.map(|entry| (project.ident.clone(), entry)));
        let dotnet = project.dotnet.get_or_insert_default();
        if let Some(failed) = references.iter().find(|file| found.failed.contains(*file)) {
            dotnet.uncached.get_or_insert_with(|| format!("references {failed}, whose MSBuild evaluation failed: its sources are in no key"));
        }
        project.deps = references.iter().filter_map(|file| keys.get(file)).cloned().collect::<BTreeSet<Key>>();
        add_tasks(repository, &mut project, findings);
        projects.push(project);
    }
    Ok(projects)
}

/// Leaves out the projects that no installed SDK can evaluate, because of a `global.json`. A graph without the .NET projects must not look complete, so that is
/// an error when the pin is for the whole checkout or when nothing is left. A pin deeper down, as in test data, is a warning.
///
/// Returns the others, each with the version of its SDK. That is empty when `dotnet` does not say.
async fn with_sdk(repository: &Repository, files: Vec<String>, findings: &mut Findings) -> BTreeMap<String, String> {
    let mut groups: BTreeMap<Option<PathBuf>, Vec<String>> = BTreeMap::new();
    for file in &files {
        let pin = repository.path(file).ancestors().skip(1).map(|folder| folder.join("global.json")).find(|pin| pin.is_file());
        groups.entry(pin).or_default().push(file.clone());
    }
    let mut found: BTreeMap<_, _> = files.iter().map(|file| (file.clone(), String::new())).collect();
    let mut missing = Vec::new();
    for (pin, group) in groups {
        let folder = repository.path(split(&group[0]).0);
        let Ok(output) = repository.start(&folder, "dotnet", ["--version"], &[]).await else {
            continue;
        };
        if output.status.success() {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            found.extend(group.into_iter().map(|file| (file, version.clone())));
        } else {
            let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
            missing.push((pin, group, WANTED_SDK.captures(&text).map(|found| found[1].to_owned())));
        }
    }
    let lost: BTreeSet<String> = missing.iter().flat_map(|(_, group, _)| group.clone()).collect();
    for (pin, group, version) in &missing {
        let is_for_all = pin.as_ref().and_then(|pin| pin.parent()).is_none_or(|folder| repository.root.starts_with(folder));
        let what = pin.as_ref().map_or("no .NET SDK is installed".to_owned(), |pin| {
            let file = repository.relative(pin).unwrap_or_else(|| pin.display().to_string());
            format!("{file} asks for .NET SDK {}, which is not installed", version.as_deref().unwrap_or("(unknown version)"))
        });
        let message = format!("{what}: {} .NET project(s) cannot be evaluated (install it, see `dotnet --list-sdks`)", group.len());
        (if is_for_all || lost.len() == files.len() { &mut findings.errors } else { &mut findings.warnings }).push(message);
    }
    found.retain(|file, _| !lost.contains(file));
    found
}

#[derive(Default)]
struct Found {
    projects: Vec<Evaluated>,
    failed: BTreeSet<String>,
}

/// A project in a template for `dotnet new` has placeholders, so it is left out: unless the solution or a project that is built needs it.
async fn evaluate_all(repository: &Repository, files: BTreeMap<String, String>, findings: &mut Findings) -> Result<Found, String> {
    let mut in_solution = BTreeSet::new();
    if let Some(settings) = &repository.settings.dotnet
        && repository.has(&settings.solution)
    {
        let members = Members::read(&repository.path(&settings.solution), &repository.configuration)?;
        in_solution.extend(members.built.iter().map(|file| join(split(&settings.solution).0, file)));
    }
    let template = |file: &String| repository.upwards(split(file).0, &[TEMPLATE]).into_iter().next();
    let (mut templates, mut todo) = (BTreeMap::new(), Vec::new());
    for file in files.keys().cloned() {
        match template(&file).filter(|_| !in_solution.contains(&file)) {
            Some(template) => drop(templates.insert(file, template)),
            None => todo.push(file),
        }
    }
    let (msbuild, examined) = (Msbuild::new(repository)?, Examined::new(repository));
    let at_once = std::thread::available_parallelism().map_or(1, usize::from).min(12);
    let mut found = Found::default();
    while !todo.is_empty() {
        let evaluations =
            stream::iter(&todo).map(|file| evaluate(repository, &msbuild, &examined, file, &files[file])).buffered(at_once).collect::<Vec<_>>().await;
        for (file, evaluation) in todo.iter().zip(evaluations) {
            match evaluation {
                Ok(one) => found.projects.push(one),
                Err(why) => {
                    findings.warnings.push(why);
                    found.failed.insert(file.clone());
                }
            }
        }
        let references: BTreeSet<_> =
            found.projects.iter().flat_map(|one| &one.references).filter(|file| templates.contains_key(*file)).cloned().collect();
        todo = references.into_iter().collect();
        for file in &todo {
            let template = templates.remove(file).unwrap_or_default();
            findings.notes.push(format!(
                "kept: {file} is below a `dotnet new` template ({template}) but a discovered project references it: it is evaluated and built as a project"
            ));
        }
    }
    let known = found.projects.iter().filter(|one| one.is_known).count();
    if known > 0 {
        let all = found.projects.len() + found.failed.len();
        eprintln!("tt-cache: {} of {all} .NET project(s) examined again, nothing changed for the others", all - known);
    }
    for (file, template) in templates {
        findings.notes.push(format!(
            "left out: {file} is the source of a `dotnet new` template ({template}): its placeholders only become a project when the template is \
             instantiated, so it gets no task"
        ));
    }
    Ok(found)
}

fn add_tasks(repository: &Repository, project: &mut Project, findings: &mut Findings) {
    let Some(dotnet) = &project.dotnet else {
        return;
    };
    let (configuration, file) = (&*repository.configuration, dotnet.file_name());
    let commands = Commands { file, locked: dotnet.locked(), configuration };
    let bin = join(&project.dir, "bin");
    let safe = |letter: char| {
        if letter.is_ascii_alphanumeric() || matches!(letter, '.' | '-') { letter } else { '-' }
    };
    let shared = format!("dotnet-{}", configuration.chars().map(safe).collect::<String>());
    let task = |verb: &str, outputs: Vec<String>| {
        let in_place = commands.in_place(verb);
        Task {
            cwd: project.dir.clone(),
            steps: if dotnet.can_redirect { commands.redirected(verb, &bin) } else { in_place.clone() },
            in_place,
            outputs,
            uncached: dotnet.uncached.clone(),
            mode: if dotnet.can_redirect { Mode::Redirect } else { Mode::InPlace },
            native: format!("dotnet {verb} {file} -c {configuration}"),
            shared: dotnet.can_redirect.then(|| shared.clone()),
            ..Task::default()
        }
    };
    let mut tasks = BTreeMap::from([("build".to_owned(), task("build", dotnet.outputs.iter().cloned().collect()))]);
    if dotnet.is_test {
        tasks.insert("test".to_owned(), task("test", Vec::new()));
    }
    if let Some(why) = &dotnet.uncached {
        findings.warnings.push(format!("{}: build is uncached: {why}", project.slug));
    }
    if !dotnet.can_redirect {
        findings.warnings.push(format!("{}: its output path is set by an owned file: builds in place (outputs cached from there)", project.slug));
    }
    project.tasks = tasks;
}

/// The name of a project is that of its file.
fn stem(file: &str) -> String {
    Path::new(file).file_stem().unwrap_or_default().to_string_lossy().into_owned()
}

fn new_project(name: &str, file: &str, hint: &str) -> Project {
    Project::new(Lang::Dotnet, name, split(file).0, file, hint)
}

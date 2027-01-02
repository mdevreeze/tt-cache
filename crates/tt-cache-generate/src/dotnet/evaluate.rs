use std::{collections::BTreeSet, path::PathBuf};

use tt_cache_plan::{
    SOURCES,
    files::{is_below, join},
};
use tt_cache_stage::policy::Policy;

use super::{
    Dotnet,
    examined::{Answers, Entry, Examined, Framework},
    includes::{self, Includes, Resolved, Values},
    msbuild::{Evaluation, Msbuild},
    new_project, stem,
};
use crate::{
    project::Project,
    repository::{Repository, ending, split},
};

pub const PROPERTIES: [&str; 11] = [
    "MSBuildAllProjects",
    "OutDir",
    "IntermediateOutputPath",
    "IsTestProject",
    "RestorePackagesWithLockFile",
    "NuGetPackageRoot",
    "TargetFramework",
    "TargetFrameworks",
    "NuGetLockFilePath",
    "MSBuildProjectName",
    "AssemblyName",
];
/// Items that the compiler reads.
const COMPILED: [&str; 3] = ["Compile", "EmbeddedResource", "AdditionalFiles"];
const COPIED: [&str; 2] = ["Content", "None"];
const REFERENCE: &str = "ProjectReference";

/// Files that count for all projects in the folders below.
const FROM_ABOVE: [&str; 6] =
    ["Directory.Packages.props", "Directory.Build.props", "Directory.Build.targets", "global.json", "Directory.Build.rsp", "packages.lock.json"];

pub struct Evaluated {
    pub project: Project,
    /// The project files that it needs.
    pub references: BTreeSet<String>,
    /// For a later run, when nothing else can change what MSBuild said.
    pub entry: Option<Entry>,
    /// MSBuild was not asked.
    pub is_known: bool,
}

/// `file` is relative to the checkout, and `sdk` is the version of the SDK that evaluates it. Only MSBuild's answers can come from an earlier run. What
/// follows from them is always found out again.
pub async fn evaluate(repository: &Repository, msbuild: &Msbuild<'_>, examined: &Examined<'_>, file: &str, sdk: &str) -> Result<Evaluated, String> {
    let known = examined.find(file, sdk);
    let is_known = known.is_some();
    let mut answers = match known {
        Some(answers) => answers,
        None => ask(repository, msbuild, file).await?,
    };
    let frameworks = &answers.frameworks;
    let first = &frameworks[0].evaluation;
    let (dir, name) = (split(file).0, stem(file));
    let mut project = new_project(&name, file, &name);
    let mut dotnet = Dotnet { file: file.to_owned(), can_redirect: true, ..Dotnet::default() };
    let mut reader = Reader { repository, dir, file, shared: BTreeSet::new(), outside: BTreeSet::new(), references: BTreeSet::new() };
    let mut knows_imports = true;
    for Framework { name: framework, evaluation, imports, is_redirected } in frameworks {
        knows_imports &= imports.is_some();
        let named = || evaluation.get("MSBuildAllProjects").split([';', '\n']).map(|path| PathBuf::from(path.trim())).collect();
        reader.add_imports(&imports.clone().unwrap_or_else(named));
        reader.add_items(evaluation, &mut dotnet);
        reader.add_references(evaluation);
        reader.add_places(evaluation, framework.as_deref().unwrap_or(evaluation.get("TargetFramework")), &mut dotnet);
        let assembly = Some(evaluation.get("AssemblyName")).filter(|name| !name.is_empty()).unwrap_or(&name);
        dotnet.assemblies.insert(assembly.to_owned(), file.to_owned());
        dotnet.can_redirect &= is_redirected;
    }
    reader.shared.extend(repository.upwards(dir, &FROM_ABOVE));
    dotnet.nuget = settings_of_nuget(repository, dir);

    let (named, values) = resolve_includes(&reader, msbuild, frameworks, answers.values.as_ref()).await;
    let outside: BTreeSet<_> = named.outside.iter().chain(&reader.outside).cloned().collect();
    dotnet.is_open = named.is_open || !knows_imports;
    dotnet.watched = includes::watched(&Resolved { is_open: dotnet.is_open, paths: named.paths.clone(), ..Resolved::default() }, dir);
    for path in reader.shared.iter().filter(|path| !is_below(path, dir)) {
        let end = ending(path);
        if [".cs", ".fs", ".vb", ".resx", ".json", ".xml"].contains(&&*end) {
            dotnet.watched.entry(split(path).0.to_owned()).or_default().insert(end);
        }
    }
    dotnet.declared = named.paths.iter().filter(|path| !is_below(path, dir)).cloned().collect();
    // by name alone: what somebody has in the checkout must not change the generated files
    let is_input = |path: &&String| !is_below(path, dir) && !Policy::get().is_secret(path) && !Policy::get().is_never_input(path);
    project.shared_inputs = reader.shared.iter().filter(is_input).cloned().collect();
    add_lockfile(repository, dir, first, &mut dotnet);

    let first_few = |paths: &BTreeSet<String>| paths.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    if !outside.is_empty() {
        let paths = first_few(&outside);
        dotnet.uncached.get_or_insert_with(|| format!("MSBuild items reach outside the repository ({paths}): those files cannot be part of any key"));
    }
    if !named.uncertain.is_empty() {
        let paths = first_few(&named.uncertain);
        dotnet.uncached.get_or_insert_with(|| {
            format!(
                "an Include inside a <Target> uses a property whose value when the target runs is unknown ({paths}): it may read files outside the \
                 repository, which no key covers"
            )
        });
    }
    if let Some(why) = why_not_locked(repository, dir, first, &dotnet) {
        dotnet.uncached.get_or_insert(why);
    }
    let references = reader.references;
    answers.values = values;
    let entry = examined.entry(file, sdk, answers, &dotnet.watched);
    project.dotnet = Some(dotnet);
    Ok(Evaluated { project, references, entry, is_known })
}

/// Several processes of MSBuild, one after the other. Each takes most of a second.
async fn ask(repository: &Repository, msbuild: &Msbuild<'_>, file: &str) -> Result<Answers, String> {
    let dir = split(file).0;
    let mut all = Vec::new();
    for (name, mut evaluation) in frameworks(msbuild, file).await? {
        let imports = msbuild.imports(file, name.as_deref()).await;
        let is_redirected = msbuild.is_redirected(file, dir, name.as_deref()).await;
        // the files in its own folder are found without MSBuild. Only a new ending says something
        let mut endings = BTreeSet::new();
        for kind in COMPILED.iter().chain(&COPIED) {
            evaluation.keep(kind, |path| {
                let end = ending(&path.to_string_lossy());
                !repository.relative(path).is_some_and(|path| is_below(&path, dir))
                    || *kind == "Compile" && !SOURCES.contains(&&*end) && endings.insert(end)
            });
        }
        ["OutDir", "IntermediateOutputPath"].iter().for_each(|property| evaluation.normalize(property));
        if imports.is_some() {
            evaluation.forget("MSBuildAllProjects");
        }
        all.push(Framework { name, evaluation, imports, is_redirected });
    }
    Ok(Answers { frameworks: all, values: None })
}

/// A project for several frameworks has a build of its own for each, with other items and folders. The name is missing when the project has only one.
async fn frameworks(msbuild: &Msbuild<'_>, file: &str) -> Result<Vec<(Option<String>, Evaluation)>, String> {
    let items = [&COMPILED[..], &COPIED, &[REFERENCE]].concat();
    let first = msbuild.evaluate(file, None, &PROPERTIES, &items).await.ok_or_else(|| format!("msbuild evaluation failed for {file}"))?;
    let names: Vec<_> = first.get("TargetFrameworks").split(';').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect();
    if !first.get("TargetFramework").is_empty() || names.is_empty() {
        return Ok(vec![(None, first)]);
    }
    let mut all = Vec::new();
    for name in names {
        let evaluation = msbuild.evaluate(file, Some(&name), &PROPERTIES, &items).await;
        let evaluation = evaluation.ok_or_else(|| format!("msbuild evaluation failed for {file} (TargetFramework={name})"))?;
        all.push((Some(name), evaluation));
    }
    // the first one of them can stand for the project: the properties that are asked of it do not depend on the framework
    Ok(all)
}

struct Reader<'a> {
    repository: &'a Repository,
    dir: &'a str,
    file: &'a str,
    /// Files in the checkout that the project reads.
    shared: BTreeSet<String>,
    /// Sources that no key can cover.
    outside: BTreeSet<String>,
    references: BTreeSet<String>,
}

impl Reader<'_> {
    fn add_imports(&mut self, files: &[PathBuf]) {
        let files = files.iter().filter(|path| path.is_file()).filter_map(|path| self.repository.relative(path));
        self.shared.extend(files.filter(|path| path != self.file));
    }

    fn add_items(&mut self, evaluation: &Evaluation, dotnet: &mut Dotnet) {
        for kind in COMPILED.iter().chain(&COPIED) {
            for path in evaluation.paths(kind) {
                let end = ending(&path.to_string_lossy());
                if *kind == "Compile" && !SOURCES.contains(&&*end) {
                    dotnet.source_suffixes.insert(end);
                }
                match self.repository.relative(path) {
                    Some(path) if is_below(&path, self.dir) => {}
                    Some(path) => drop(self.shared.insert(path)),
                    None if COMPILED.contains(kind) => drop(self.outside.insert(path.display().to_string())),
                    None => {}
                }
            }
        }
    }

    fn add_references(&mut self, evaluation: &Evaluation) {
        self.references.extend(evaluation.paths(REFERENCE).filter_map(|path| self.repository.relative(path)));
    }

    /// Where a build writes.
    fn add_places(&self, evaluation: &Evaluation, framework: &str, dotnet: &mut Dotnet) {
        let place = |property: &str| evaluation.path(property).map(|path| self.repository.relative(&self.repository.path(self.dir).join(path)));
        match place("OutDir") {
            Some(Some(folder)) => drop(dotnet.outputs.insert(format!("{folder}/**"))),
            Some(None) => {
                dotnet.uncached = Some(format!(
                    "OutDir={} (TargetFramework {}) resolves outside the repo: it cannot be redirected or captured without editing the project",
                    evaluation.get("OutDir"),
                    if framework.is_empty() { "-" } else { framework }
                ));
            }
            None => {}
        }
        dotnet.intermediates.extend(place("IntermediateOutputPath").flatten().filter(|folder| !folder.is_empty()));
    }
}

/// What the project file and its imports name. The properties in them get their values from MSBuild, unless `known` has them. Also returns these values.
async fn resolve_includes(
    reader: &Reader<'_>,
    msbuild: &Msbuild<'_>,
    frameworks: &[Framework],
    known: Option<&Values>,
) -> (Resolved, Option<Values>) {
    let is_msbuild_file =
        |path: &&String| [".csproj", ".fsproj", ".vbproj", ".props", ".targets", ".proj"].iter().any(|end| path.to_lowercase().ends_with(end));
    let files: Vec<_> = [reader.file].into_iter().chain(reader.shared.iter().filter(is_msbuild_file).map(String::as_str)).collect();
    let includes = Includes::read(&files.into_iter().map(|path| reader.repository.path(path)).collect::<Vec<_>>());
    let mut found = includes.resolve(reader.repository, reader.dir, None);
    let mut values = known.cloned();
    if found.is_open && !found.needed.is_empty() {
        let names: Vec<_> = found.needed.iter().map(String::as_str).chain(["MSBuildProjectName"]).collect();
        if values.as_ref().is_none_or(|values| names.iter().any(|name| !values.contains_key(&name.to_lowercase()))) {
            values = values_of(msbuild, reader.file, frameworks, &names).await;
        }
        if let Some(values) = &values {
            found = includes.resolve(reader.repository, reader.dir, Some(values));
        }
    }
    if let Some(packages) = frameworks[0].evaluation.path("NuGetPackageRoot") {
        found.outside.retain(|path| !PathBuf::from(path).starts_with(&packages));
    }
    (found, values)
}

async fn values_of(msbuild: &Msbuild<'_>, file: &str, frameworks: &[Framework], names: &[&str]) -> Option<Values> {
    let mut values = Values::new();
    for framework in frameworks {
        for (name, value) in msbuild.evaluate(file, framework.name.as_deref(), names, &[]).await?.into_properties() {
            let values = values.entry(name.to_lowercase()).or_default();
            if !values.contains(&value) {
                values.push(value);
            }
        }
    }
    Some(values)
}

/// NuGet finds these in any case.
fn settings_of_nuget(repository: &Repository, dir: &str) -> BTreeSet<String> {
    let folders = std::iter::successors(Some(dir), |dir| (!dir.is_empty()).then(|| split(dir).0));
    let names = folders.flat_map(|dir| {
        let entries = std::fs::read_dir(repository.path(dir)).into_iter().flatten().flatten();
        entries.filter_map(move |entry| Some(join(dir, entry.file_name().to_str()?)))
    });
    names.filter(|path| split(path).1.eq_ignore_ascii_case("nuget.config") && repository.has(path)).collect()
}

fn add_lockfile(repository: &Repository, dir: &str, evaluation: &Evaluation, dotnet: &mut Dotnet) {
    dotnet.lock_paths = BTreeSet::from([standard_lockfile(dir), named_lockfile(dir, evaluation)]);
    dotnet.has_lockfile = dotnet.lock_paths.iter().any(|path| repository.has(path));
    dotnet.wants_lockfile = evaluation.is_on("RestorePackagesWithLockFile");
    dotnet.is_test = evaluation.is_on("IsTestProject");
}

fn standard_lockfile(dir: &str) -> String {
    join(dir, "packages.lock.json")
}

/// NuGet also takes this one.
fn named_lockfile(dir: &str, evaluation: &Evaluation) -> String {
    join(dir, &format!("packages.{}.lock.json", evaluation.get("MSBuildProjectName")))
}

/// Only the standard lockfile counts. tt-cache does not repeat how NuGet looks for another one.
fn why_not_locked(repository: &Repository, dir: &str, evaluation: &Evaluation, dotnet: &Dotnet) -> Option<String> {
    let (standard, named) = (standard_lockfile(dir), named_lockfile(dir, evaluation));
    let custom = evaluation.get("NuGetLockFilePath");
    let other = if custom.is_empty() { repository.has(&named).then_some(named) } else { Some(format!("NuGetLockFilePath={custom}")) };
    if let Some(other) = other {
        return Some(format!("non-standard lockfile ({other}): only a tracked packages.lock.json next to the project is keyed"));
    }
    if !dotnet.has_lockfile {
        return Some("no packages.lock.json: package resolution is not part of any key".to_owned());
    }
    let is_new = !repository.tracked().is_empty() && !repository.tracked().contains(&standard);
    is_new.then(|| format!("{standard} is not tracked by git: the key only covers what a clean checkout has"))
}

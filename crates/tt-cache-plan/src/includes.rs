//! `/// <include file="../docs/api.xml" path="..."/>` makes the .NET compiler read a file that no project file names. Which files these are depends on the
//! sources. So their checksums go to `state/docs/<project>.json`, an input of the task, in every run. When one of them cannot be in a key, the task runs
//! uncached.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use serde::Serialize;
use tt_cache_stage::{
    hash,
    include::{GENERATES_SOURCES, Place, files_of, why_generated_counts},
    parallel,
    policy::Policy,
};

use crate::{
    Decisions,
    files::{is_below, join, remove, write_json},
    manifest::{Manifest, Project},
    secrets,
};

const SOURCES: [&str; 7] = [".cs", ".vb", ".fs", ".fsi", ".razor", ".cshtml", ".tt"];

/// What the key of a project gets. The staging code also takes the sources from it: those are no result of a generator.
#[derive(Clone, Default, Serialize)]
struct Covered {
    /// The files that comments name, with their checksums.
    files: BTreeMap<String, String>,
    /// The sources with such comments.
    sources: BTreeMap<String, String>,
}

/// What the compilation of one project reads. Others that need the project get it too, because a build of one project compiles these as well.
#[derive(Default)]
struct Found {
    covered: Covered,
    /// The `obj/` folders whose documentation can be out of date without MSBuild knowing.
    objects: BTreeSet<String>,
    /// Comments that name what no key covers, in the order in which they were found.
    problems: Vec<String>,
}

/// A source that counts.
struct Source {
    digest: String,
    /// Empty when only its encoding is a problem: nothing else to do, but a build can put this source into the pdb.
    names: Vec<Option<String>>,
}

/// Writes the state of every .NET project. Returns why projects cannot be cached. The build of `generated` was refused before, for a comment in a source
/// that did not exist yet.
pub fn find(decisions: &Decisions, manifest: &Manifest, generated: &BTreeSet<String>) -> Result<BTreeMap<String, String>, String> {
    let projects: BTreeMap<_, _> = manifest.projects.iter().filter(|(_, project)| project.is_dotnet()).collect();
    let mut found = BTreeMap::new();
    if !projects.is_empty() {
        let mut files = Files { decisions, known: decisions.known_files(), read: BTreeMap::new() };
        let sources = sources(&files, projects.values().copied());
        for (name, project) in &projects {
            found.insert(name.as_str(), scan(&mut files, &sources, project, generated.contains(*name)));
        }
    }

    let (folder, mut objects) = (decisions.folder.path().join("state/docs"), BTreeMap::new());
    for (name, project) in &projects {
        let parts = || [*name].into_iter().chain(&project.closure).filter_map(|name| found.get(name.as_str()));
        let mut covered = Covered::default();
        for part in parts() {
            covered.files.extend(part.covered.files.clone());
            covered.sources.extend(part.covered.sources.clone());
        }
        write_json(folder.join(format!("{name}.json")), &covered)?;
        objects.insert(name, parts().flat_map(|part| &part.objects).collect::<BTreeSet<_>>());
    }
    write_json(decisions.state("docobj.json"), &objects)?;
    for file in fs::read_dir(folder).into_iter().flatten().flatten() {
        if !file.path().file_stem().and_then(|name| name.to_str()).is_some_and(|name| found.contains_key(name)) {
            remove(&file.path())?;
        }
    }
    let with_problems = found.iter().filter(|(_, found)| !found.problems.is_empty());
    Ok(with_problems.map(|(name, found)| ((*name).to_owned(), why(&found.problems))).collect())
}

fn why(problems: &[String]) -> String {
    let more = if problems.len() > 3 { "; ..." } else { "" };
    let first = problems[..problems.len().min(3)].join("; ");
    format!("<include> documentation comment(s) in {first}{more}: the compiler may read files that no key covers")
}

/// Every file that the compiler could get, when it has such a comment or an encoding that can hide one.
fn sources<'a>(files: &Files, projects: impl Iterator<Item = &'a Project>) -> BTreeMap<String, Source> {
    let own: BTreeSet<_> = projects.flat_map(|project| &project.source_suffixes).map(String::as_str).collect();
    let is_source = |path: &&String| {
        let (path, name) = (path.to_lowercase(), path.rsplit('/').next().unwrap_or_default());
        SOURCES.iter().chain(own.iter().filter(|end| !end.is_empty())).any(|end| path.ends_with(end)) || own.contains("") && !name.contains('.')
    };
    let candidates: Vec<_> = files.known.iter().filter(is_source).collect();
    let read = |path: &&String| {
        let data = fs::read(files.decisions.root().join(path)).ok();
        Ok::<_, std::convert::Infallible>(data.and_then(|data| {
            let names = files_of(&data, Place::Source);
            let counts = !names.is_empty() || why_generated_counts(&data).is_some();
            counts.then(|| ((*path).clone(), Source { digest: hash::of_bytes(&data).to_string(), names }))
        }))
    };
    let Ok(found) = parallel::each(&candidates, read);
    found.into_iter().flatten().collect()
}

fn scan(files: &mut Files, sources: &BTreeMap<String, Source>, project: &Project, has_generated: bool) -> Found {
    let folders = project.folders();
    let is_input = |path: &str| {
        let is_in_tree = || folders.iter().map(String::as_str).chain(project.shared_folders()).any(|folder| is_below(path, folder));
        project.unresolved_include || project.shared_inputs.iter().any(|shared| shared == path) || is_in_tree()
    };
    let mut found = Found::default();
    let mut compiled: BTreeSet<&String> = if has_generated { folders.iter().collect() } else { BTreeSet::new() };
    for (path, source) in sources.iter().filter(|(path, _)| is_input(path)) {
        found.covered.sources.insert(path.clone(), source.digest.clone());
        if source.names.is_empty() {
            continue;
        }
        // any project can compile a source that is in none of the folders
        let homes: Vec<_> = folders.iter().filter(|folder| is_below(path, folder)).collect();
        let homes = if homes.is_empty() { folders.iter().collect() } else { homes };
        compiled.extend(&homes);
        if GENERATES_SOURCES.iter().any(|end| path.to_lowercase().ends_with(end)) {
            found.add_problem(format!("{path} (the compiler reads a source generated from it)"));
        } else {
            files.follow(path, &source.names, &homes, folders, &mut found);
        }
    }
    if !compiled.is_empty() {
        let is_of = |path: &str, folder: &str| is_below(path, folder);
        let intermediates = project
            .intermediates
            .iter()
            .filter(|path| compiled.iter().any(|folder| is_of(path, folder)) || !folders.iter().any(|folder| is_of(path, folder)));
        found.objects = compiled.iter().map(|folder| join(folder, "obj")).chain(intermediates.cloned()).collect();
    }
    found
}

impl Found {
    fn add_problem(&mut self, problem: String) {
        if !self.problems.contains(&problem) {
            self.problems.push(problem);
        }
    }
}

struct Files<'a> {
    decisions: &'a Decisions,
    /// Those that a key can cover.
    known: BTreeSet<String>,
    /// Included files: the checksum, and the names in the file, which the compiler follows too.
    read: BTreeMap<String, (String, Vec<Option<String>>)>,
}

impl Files<'_> {
    /// Finds all files that the comments of a source lead to. The compiler looks next to the file with the comment, then in the folder of the project:
    /// one of `homes`. The other folders of a solution count when a file is there, because a project can compile a source of another one.
    fn follow(&mut self, source: &str, names: &[Option<String>], homes: &[&String], folders: &[String], found: &mut Found) {
        let root = self.decisions.root();
        let (mut open, mut seen) = (vec![(source.to_owned(), names.to_vec())], BTreeSet::new());
        while let Some((from, names)) = open.pop() {
            for name in names {
                let Some(name) = name else {
                    found.add_problem(format!("{from} (its file name cannot be read from the text)"));
                    continue;
                };
                if name.starts_with('/') {
                    found.add_problem(format!("{from} (reads {name}, an absolute path)"));
                    continue;
                }
                let beside = join(from.rsplit_once('/').map_or("", |(folder, _)| folder), &name);
                let in_folders = |folders: &mut dyn Iterator<Item = &String>| folders.map(|folder| join(folder, &name)).collect::<Vec<_>>();
                let (required, possible) = match root.join(&beside).is_file() {
                    true => (vec![beside], Vec::new()),
                    false => (in_folders(&mut homes.iter().copied()), in_folders(&mut folders.iter())),
                };
                for place in required.iter().chain(&possible) {
                    let problem = if root.join(place).is_file() {
                        if place.starts_with("../") { Some("which is outside the checkout") } else { self.why_not_in_key(place) }
                    } else if required.contains(place) {
                        Some("which does not exist before the build")
                    } else {
                        continue;
                    };
                    if let Some(problem) = problem {
                        found.add_problem(format!("{from} (reads {name}, {problem})"));
                    } else if seen.insert(place.clone()) {
                        let (digest, names) = self.read[place].clone();
                        found.covered.files.insert(place.clone(), digest);
                        open.push((place.clone(), names));
                    }
                }
            }
        }
    }

    /// `None` when the file is in `read` now.
    fn why_not_in_key(&mut self, path: &str) -> Option<&'static str> {
        if self.read.contains_key(path) {
            return None;
        }
        let (root, file) = (self.decisions.root(), self.decisions.root().join(path));
        let real = file.canonicalize().ok().and_then(|file| Some(file.strip_prefix(root.canonicalize().ok()?).ok()?.to_str()?.to_owned()));
        let Some(real) = real.filter(|real| self.known.contains(real) && self.known.contains(path)) else {
            return Some("which git does not track");
        };
        let policy = Policy::get();
        if secrets::is_secret(root, path) || policy.is_secret(&real) || secrets::has_secret(root, path) || policy.is_never_input(path) {
            return Some("which matches the secret policy");
        }
        let Ok(data) = fs::read(&file) else { return Some("which cannot be read") };
        self.read.insert(path.to_owned(), (hash::of_bytes(&data).to_string(), files_of(&data, Place::Xml)));
        None
    }
}

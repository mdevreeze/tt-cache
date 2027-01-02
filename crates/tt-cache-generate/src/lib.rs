//! `tt-cache gen`: reads the metadata of the projects, and writes `.turboturbo/`, with which Turborepo can build them.
//!
//! The projects stay as they are. Everything is in that one folder, which is a workspace of its own. It has a package for each project, whose tasks run the
//! commands of the project in its real folder. Patterns that lead out of the workspace make the real files the inputs.

mod cargo;
mod changes;
mod dotnet;
mod generated;
mod graph;
mod inputs;
mod javascript;
mod links;
mod project;
mod python;
mod render;
mod repository;
mod settings;

use std::path::Path;

use serde_json::{Value, json};
use tt_cache_run::{Folder, Vars, json as read_json};

use generated::Generated;
use render::{Facts, Files, render};
use repository::{Findings, Repository};

const MANIFEST: &str = "manifest.json";
/// The states of the sources for which somebody found the generated files right.
const VERIFIED: &str = "graph-verified.json";
/// What MSBuild said when the generated files stayed as they were. The manifest has the older answers.
const EXAMINED: &str = "graph-examined.json";

/// Another version can read the same sources in another way, so its files do not count.
fn version() -> String {
    project::short_hash(&format!("{} {}", env!("TT_CACHE_SOURCES"), tt_cache_stage::VERSION), 16)
}

/// `home` is where tt-cache is installed.
pub struct Generator<'a> {
    pub home: &'a Path,
    pub folder: &'a Folder,
    pub vars: &'a Vars,
}

/// Why the files that are there cannot be used.
struct Problem {
    why: String,
    /// The right ones, when finding out has made them.
    files: Option<Files>,
}

impl From<String> for Problem {
    fn from(why: String) -> Self {
        Self { why, files: None }
    }
}

impl Generator<'_> {
    /// Writes the files. An error is one that the user has to solve first: then nothing changes.
    pub async fn write(&self) -> Result<(), String> {
        let files = self.files().await?;
        let manifest = manifest(&files);
        let (written, old) = self.replace(&files)?;
        println!("tt-cache gen: {}; {written} file(s) written to .turboturbo/", projects(&manifest));
        list(&manifest, "warnings").into_iter().chain(old.surprises()).for_each(|line| eprintln!("  warning: {line}"));
        list(&manifest, "notes").iter().for_each(|line| println!("  not derivable from metadata: {line}"));
        list(&manifest, "suggestions").iter().for_each(|line| println!("  suggestion: {line}"));
        Ok(())
    }

    /// Before a run: keys of an old graph are wrong, so the files are written when they are missing or do not fit the sources. An error is one that the
    /// user has to solve first.
    pub async fn bring_up_to_date(&self) -> Result<(), String> {
        let is_first = self.folder.manifest().is_null();
        let files = match self.find_problem().await {
            Ok(()) => return Ok(()),
            Err(_) if is_first => self.files().await?,
            Err(Problem { why, files }) => {
                eprintln!("tt-cache: {why}");
                match files {
                    Some(files) => files,
                    None => self.files().await?,
                }
            }
        };
        let (written, old) = self.replace(&files)?;
        // Turborepo reads them, so the graph is another one than ours
        let surprises: Vec<_> = old.surprises().collect();
        if !surprises.is_empty() {
            return Err(format!("files in .turboturbo/ that change the graph:\n  {}", surprises.join("\n  ")));
        }
        let manifest = manifest(&files);
        let what = if is_first { "set up this repository:" } else { "brought .turboturbo/ up to date:" };
        eprintln!("tt-cache: {what} {}; {written} file(s) written", projects(&manifest));
        list(&manifest, "warnings").iter().for_each(|line| eprintln!("  warning: {line}"));
        if is_first {
            let suggestions = list(&manifest, "suggestions").len();
            if suggestions > 0 {
                eprintln!("  {suggestions} suggestion(s) for turboturbo.toml: `tt-cache gen` shows them");
            }
            eprintln!("  commit .turboturbo/ to spare every fresh checkout this step, or add it to .gitignore");
        }
        Ok(())
    }

    /// Asks the tools about everything, whatever earlier runs found out.
    async fn files(&self) -> Result<Files, String> {
        self.generate(dotnet::Known::default()).await.map_err(|why| format!("refusing to generate:\n  {why}"))
    }

    /// Returns how many files changed, and what was there before.
    fn replace(&self, files: &Files) -> Result<(usize, Generated), String> {
        let old = Generated::read(self.folder, files);
        old.mention_others();
        let mut kept = files.clone();
        let manifest = old.same_manifest(files).map(str::to_owned);
        kept.extend(manifest.map(|manifest| (MANIFEST.to_owned(), manifest)));
        let written = old.replace(self.folder, &kept)?;
        for name in [VERIFIED, EXAMINED] {
            tt_cache_plan::files::remove(&self.folder.state().join(name))?;
        }
        if kept[MANIFEST] != files[MANIFEST] {
            self.keep_answers(files)?;
        }
        Ok((written, old))
    }

    /// For the next run on this machine.
    fn keep_answers(&self, files: &Files) -> Result<(), String> {
        tt_cache_plan::files::write_json(
            self.folder.state().join(EXAMINED),
            &json!({ "ttVersion": version(), "examined": manifest(files)["examined"] }),
        )
    }

    /// Whether the files are what [`Self::write`] would make. It says what differs.
    pub async fn check(&self) -> Result<bool, String> {
        let files = self.files().await?;
        let old = Generated::read(self.folder, &files);
        old.mention_others();
        let differences = old.differences(&files);
        if differences.is_empty() {
            println!("tt-cache gen --check: .turboturbo/ is up to date ({} files)", files.len());
        } else {
            eprintln!("tt-cache gen --check: generated files are out of date (run `tt-cache gen`):\n{}", differences.join("\n"));
        }
        Ok(differences.is_empty())
    }

    /// Usually it only has to look at the checksums of the sources. Says why it is not.
    pub async fn is_current(&self) -> bool {
        match self.find_problem().await {
            Ok(()) => true,
            Err(problem) => {
                eprintln!("tt-cache: {}", problem.why);
                false
            }
        }
    }

    async fn find_problem(&self) -> Result<(), Problem> {
        let (manifest, version) = (self.folder.manifest(), version());
        if manifest.is_null() {
            return Err(format!(".turboturbo/{MANIFEST} missing").into());
        }
        let by = manifest["ttVersion"].as_str().unwrap_or("unversioned");
        if by != version {
            return Err(format!(".turboturbo/ was generated by another tt-cache version ({by}, this tt-cache is {version})").into());
        }
        let repository = Repository::open(self.home, self.folder.checkout(), self.vars)?;
        let watched = serde_json::from_value(manifest["watched"].clone()).unwrap_or_default();
        let sources = json!(changes::sources(&repository, &watched));
        if sources == manifest["graph"] {
            return Ok(());
        }
        let verified = self.folder.state().join(VERIFIED);
        let mut seen: Vec<String> = serde_json::from_value(read_json(&verified)).unwrap_or_default();
        let checksum = render::checksum(&sources.to_string());
        if seen.contains(&checksum) {
            return Ok(());
        }
        eprintln!("tt-cache: graph inputs changed since `tt-cache gen` ({}); re-deriving to compare ...", changed(&manifest["graph"], &sources));
        let examined = self.folder.state().join(EXAMINED);
        let known = dotnet::Known::read([read_json(&examined), json!({ "ttVersion": by, "examined": manifest["examined"] })], &version);
        let files = self.generate(known).await.map_err(|why| format!("refusing to generate:\n  {why}"))?;
        let old = Generated::read(self.folder, &files);
        old.mention_others();
        let differences = old.differences(&files);
        if !differences.is_empty() {
            let why = format!("generated files are STALE for the current sources:\n{}", differences.join("\n"));
            return Err(Problem { why, files: Some(files) });
        }
        self.keep_answers(&files)?;
        seen.push(checksum);
        tt_cache_plan::files::write_json(verified, &&seen[seen.len().saturating_sub(20)..])?;
        eprintln!("tt-cache: graph re-verified: generated files still match the sources");
        Ok(())
    }

    async fn generate(&self, examined: dotnet::Known) -> Result<Files, String> {
        let mut repository = Repository::open(self.home, self.folder.checkout(), self.vars)?;
        repository.examined = examined;
        let mut findings = Findings::default();
        let files = generate(&repository, &mut findings).await?;
        if !findings.errors.is_empty() {
            return Err(findings.errors.join("\n  "));
        }
        Ok(files)
    }
}

fn manifest(files: &Files) -> Value {
    serde_json::from_str(&files[MANIFEST]).unwrap_or_default()
}

fn list(manifest: &Value, name: &str) -> Vec<String> {
    manifest[name].as_array().into_iter().flatten().filter_map(|line| line.as_str().map(str::to_owned)).collect()
}

/// `3 projects (js, rust)`
fn projects(manifest: &Value) -> String {
    let count = manifest["projects"].as_object().map_or(0, |projects| projects.len());
    format!("{count} projects ({})", list(manifest, "langs").join(", "))
}

/// The first few sources that differ.
fn changed(before: &Value, after: &Value) -> String {
    let names = |value: &Value| value.as_object().into_iter().flatten().map(|(name, _)| name.clone()).collect::<std::collections::BTreeSet<_>>();
    let all = &names(before) | &names(after);
    let changed: Vec<_> = all.into_iter().filter(|name| before[name] != after[name]).collect();
    format!("{}{}", changed[..changed.len().min(6)].join(", "), if changed.len() > 6 { " ..." } else { "" })
}

async fn generate(repository: &Repository, findings: &mut Findings) -> Result<Files, String> {
    let mut projects = javascript::find(repository, findings).await?;
    projects.extend(cargo::find(repository, findings).await?);
    projects.extend(dotnet::find(repository, findings).await?);
    projects.extend(python::find(repository, findings));
    let mut projects = links::drop_excluded(repository, projects, findings);
    project::make_slugs_unique(&mut projects);
    let public_env = links::public_env(repository, findings);
    links::apply_overrides(repository, &mut projects, findings);
    let mut filters = Files::new();
    if let Some(solution) = repository.settings.dotnet.as_ref().filter(|_| findings.errors.is_empty()) {
        let (all, filter) = dotnet::build_as_one(repository, solution, projects, findings)?;
        projects = all;
        filters.extend(filter);
        project::make_slugs_unique(&mut projects);
    }
    projects.sort_by(|a, b| a.slug.cmp(&b.slug));
    links::connect(repository, &mut projects, findings);
    let secret_files = links::spread_secrets(&mut projects);
    links::suggest(repository, &projects, findings);
    graph::check_outputs(repository, &projects, findings);
    graph::spread_uncached(&mut projects, findings);
    graph::find_restores(&mut projects);
    Ok(render(repository, &projects, &Facts { secret_files, public_env, filters }, findings))
}

#[cfg(test)]
mod tests;

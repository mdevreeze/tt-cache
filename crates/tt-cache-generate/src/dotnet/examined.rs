//! What MSBuild said about a project, kept in the manifest. MSBuild starts several times for each project, and that takes most of the time to update the graph.
//!
//! An answer is used again only when nothing changed that the evaluation can depend on: the project file and every file of the checkout that it imports, which
//! projects and MSBuild files there are, the files in the folders where a new one becomes a source, and the SDK. Where that is not certain, nothing is kept.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tt_cache_plan::files::is_below;
use tt_cache_stage::hash;

use super::{
    evaluate::PROPERTIES,
    includes::{Values, properties_in},
    msbuild::Evaluation,
};
use crate::{
    changes::{Watched, is_made, names_in},
    project::short_hash,
    repository::{Repository, ending, split},
};

/// Stands for the folder of the checkout, which can be another one next time.
const CHECKOUT: &str = "{checkout}";
/// A new file with such an ending can be imported by any project, or a project can name it with a pattern.
const MSBUILD_FILES: [&str; 9] = [".csproj", ".fsproj", ".vbproj", ".proj", ".projitems", ".props", ".targets", ".user", ".rsp"];
/// A project that uses these can read files and settings that nobody sees here.
const UNSEEN: [&str; 3] = ["system.io.file", "system.io.directory", "system.environment"];
/// The SDK reads these too. Every variable of the environment is a property.
const OF_THE_SDK: [&str; 9] = [
    "Configuration",
    "Platform",
    "RuntimeIdentifier",
    "OutputPath",
    "BaseOutputPath",
    "BaseIntermediateOutputPath",
    "ArtifactsPath",
    "UseArtifactsOutput",
    "MSBuildSDKsPath",
];

/// One target framework. The name is missing when the project has only one.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Framework {
    pub name: Option<String>,
    pub evaluation: Evaluation,
    /// Every file that the project imports. `None` when MSBuild did not say.
    pub imports: Option<Vec<PathBuf>>,
    pub is_redirected: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Answers {
    /// At least one.
    pub frameworks: Vec<Framework>,
    /// Of the properties in the items, when they were needed.
    pub values: Option<Values>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Entry {
    /// Of everything that the answers depend on.
    key: String,
    /// Folders where a new file can become a source of this project.
    watched: Watched,
    /// [`Answers`] as JSON, without the place of the checkout. One line of text, because the manifest is committed.
    answers: String,
}

/// The entries of earlier runs, by project file. Several can be for one file, each for another state of the sources.
#[derive(Debug, Default)]
pub struct Known(BTreeMap<String, Vec<Entry>>);

impl Known {
    /// Those of another version of tt-cache do not count.
    pub fn read(files: impl IntoIterator<Item = Value>, version: &str) -> Self {
        let mut known = Self::default();
        for mut file in files.into_iter().filter(|file| file["ttVersion"] == version) {
            let entries: BTreeMap<String, Entry> = serde_json::from_value(file["examined"].take()).unwrap_or_default();
            entries.into_iter().for_each(|(file, entry)| known.0.entry(file).or_default().push(entry));
        }
        known
    }
}

pub struct Examined<'a> {
    repository: &'a Repository,
    /// What counts for all projects. `None` when it cannot be read.
    common: Option<String>,
    /// The names of the variables in the environment, in small letters.
    variables: BTreeSet<String>,
}

impl<'a> Examined<'a> {
    pub fn new(repository: &'a Repository) -> Self {
        let digest = |path: PathBuf| Some(hash::of_bytes(&fs::read(path).ok()?).as_str().to_owned());
        let is_read = |path: &&String| MSBUILD_FILES.contains(&&*ending(path)) || split(path).1 == "global.json";
        // the two that apply to projects without an import
        let is_for_all = |path: &str| path.ends_with(".rsp") || split(path).1 == "global.json";
        let state = |path: &String| Some(format!("{path} {}", if is_for_all(path) { digest(repository.path(path))? } else { String::new() }));
        let files: Option<Vec<_>> = repository.sources.iter().filter(is_read).map(state).collect();
        let redirect = digest(repository.home.join("tt-gen/redirect.props"));
        let common = files.zip(redirect).map(|(files, redirect)| format!("{}\n{redirect}\n{}", repository.configuration, files.join("\n")));
        let variables = repository.vars.iter().map(|(name, _)| name.to_string_lossy().to_lowercase()).collect();
        Self { repository, common, variables }
    }

    /// What MSBuild would say now about this project.
    pub fn find(&self, file: &str, sdk: &str) -> Option<Answers> {
        self.repository.examined.0.get(file)?.iter().find_map(|entry| {
            let answers = with_texts(&serde_json::from_str(&entry.answers).ok()?, &|text| Some(self.with_checkout(text)))?;
            let answers: Answers = serde_json::from_value(answers).ok()?;
            let is_same = !answers.frameworks.is_empty() && self.key(file, sdk, &answers, &entry.watched)? == entry.key;
            is_same.then_some(answers)
        })
    }

    /// `None` when something else can change the answers, so that the next run has to ask again.
    pub fn entry(&self, file: &str, sdk: &str, mut answers: Answers, watched: &Watched) -> Option<Entry> {
        for framework in &mut answers.frameworks {
            let imports = framework.imports.as_mut()?;
            // the version of the SDK stands for its own files
            let marker = format!("/sdk/{sdk}/");
            let sdk = imports.iter().find_map(|path| Some(PathBuf::from(path.to_str()?.split_once(&marker)?.0)));
            let is_inside = |path: &PathBuf| self.repository.relative(path).is_some();
            if !imports.iter().all(|path| is_inside(path) || sdk.as_ref().is_some_and(|sdk| path.starts_with(sdk))) {
                return None;
            }
            imports.retain(is_inside);
            imports.sort();
            imports.dedup();
            framework.evaluation.forget_empty();
        }
        let key = self.key(file, sdk, &answers, watched)?;
        let answers = with_texts(&serde_json::to_value(answers).ok()?, &|text| self.without_checkout(text))?;
        Some(Entry { key, watched: watched.clone(), answers: answers.to_string() })
    }

    fn key(&self, file: &str, sdk: &str, answers: &Answers, watched: &Watched) -> Option<String> {
        let common = self.common.as_ref().filter(|_| !sdk.is_empty())?;
        let mut parts = vec![common.clone(), sdk.to_owned()];
        let imports = answers.frameworks.iter().filter_map(|framework| framework.imports.as_ref()).flatten();
        let files: Option<BTreeSet<_>> = imports.map(|path| self.repository.relative(path)).chain([Some(file.to_owned())]).collect();
        for path in files? {
            let data = fs::read(self.repository.path(&path)).ok()?;
            if !self.sees_all(&String::from_utf8_lossy(&data)) {
                return None;
            }
            parts.push(format!("{path} {}", hash::of_bytes(&data).as_str()));
        }
        parts.extend(watched.iter().map(|(folder, ends)| format!("files in {folder}: {}", names_in(self.repository, folder, ends))));
        // a first source with an unusual ending
        let dir = split(file).0;
        let ends: BTreeSet<_> =
            self.repository.known().iter().filter(|path| is_below(path, dir) && !is_made(path)).map(|path| ending(path)).collect();
        parts.extend(ends);
        Some(short_hash(&parts.join("\n"), 16))
    }

    /// Whether the files and the SDK are all that decides what this text means.
    fn sees_all(&self, text: &str) -> bool {
        let is_set = |name: &str| self.variables.contains(&name.to_lowercase());
        let small = text.to_lowercase();
        !UNSEEN.iter().any(|name| small.contains(name))
            && !PROPERTIES.iter().chain(&OF_THE_SDK).any(|name| is_set(name))
            && !properties_in(text).iter().any(|name| is_set(name))
    }

    fn with_checkout(&self, text: &str) -> String {
        text.replace(CHECKOUT, &self.repository.root.to_string_lossy())
    }

    /// `None` when it has another path of this machine.
    fn without_checkout(&self, text: &str) -> Option<String> {
        let root = self.repository.root.to_str()?;
        let (mut plain, mut rest, mut before) = (String::new(), text, None);
        while let Some(next) = rest.chars().next() {
            // in the middle of a path it is another folder: a checkout in `/src` can have a `src` too
            let is_start = before.is_none_or(|before: char| before.is_whitespace() || ";,=|\"'(".contains(before));
            if next == '/' && is_start {
                rest = rest.strip_prefix(root)?;
                // `/src` is also the start of `/src2`
                if rest.starts_with(|next: char| next != '/' && !next.is_whitespace() && !";,|\"')".contains(next)) {
                    return None;
                }
                plain.push_str(CHECKOUT);
                before = Some('}');
            } else {
                plain.push(next);
                rest = &rest[next.len_utf8()..];
                before = Some(next);
            }
        }
        Some(plain)
    }
}

/// Changes every text in it, except the names of fields.
fn with_texts(value: &Value, change: &impl Fn(&str) -> Option<String>) -> Option<Value> {
    Some(match value {
        Value::String(text) => Value::String(change(text)?),
        Value::Array(all) => Value::Array(all.iter().map(|one| with_texts(one, change)).collect::<Option<_>>()?),
        Value::Object(all) => Value::Object(all.iter().map(|(name, one)| Some((name.clone(), with_texts(one, change)?))).collect::<Option<_>>()?),
        other => other.clone(),
    })
}

#[cfg(test)]
mod tests;

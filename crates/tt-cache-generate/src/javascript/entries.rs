//! Where the files are that `package.json` promises. A build makes them, unless they are sources.

use std::path::Path;

use serde_json::{Map, Value};
use tt_cache_plan::files::{is_below, join};
use tt_cache_stage::{Glob, policy::Policy};

use crate::repository::Repository;

const FIELDS: [&str; 11] = ["main", "module", "browser", "types", "typings", "exports", "bin", "unpkg", "jsdelivr", "react-native", "typesVersions"];

/// For each entry the highest folder in which the user has no file, or the entry itself. The one of `main` comes first.
pub fn outputs(repository: &Repository, dir: &str, manifest: &Map<String, Value>) -> Vec<String> {
    let is_free = |path: &str| !repository.known().contains(path) && !repository.is_known_folder(path);
    let output = |entry: &str| {
        let path = join("", entry);
        let names: Vec<_> = path.split('/').collect();
        if matches!(names[0], "" | "..") || names.contains(&"node_modules") || Path::new(entry).is_absolute() {
            return None;
        }
        let fixed = names.iter().position(|name| name.contains(['*', '?', '[', ']', '{', '}', '!'])).unwrap_or(names.len());
        let is_folder = fixed < names.len() || !names[fixed - 1].contains('.');
        let start = |count: usize| join(dir, &names[..count].join("/"));
        let folder = (1..=if is_folder { fixed } else { fixed - 1 }).map(start).find(|path| is_free(path));
        let file = || Some(start(fixed)).filter(|path| fixed == names.len() && is_free(path));
        let found = folder.map(|path| format!("{path}/**")).or_else(file)?;
        let glob = Glob::from(found.clone());
        let is_secret = Policy::get().is_secret(&found) || Policy::get().is_secret(&format!("{}/x", glob.root()));
        (!is_secret).then_some(found)
    };
    without_nested(entries(manifest).into_iter().filter_map(output).collect())
}

fn entries(manifest: &Map<String, Value>) -> Vec<&str> {
    // pnpm puts these fields of `publishConfig` in the package that it publishes
    let places = [Some(manifest), manifest.get("publishConfig").and_then(Value::as_object)];
    let mut entries: Vec<_> =
        places.into_iter().flatten().flat_map(|place| FIELDS.iter().filter_map(|field| place.get(*field))).flat_map(texts).collect();
    // `files` can have more than a build makes. A name such as LICENSE is no folder
    let has_small_letter = |entry: &&str| entry.contains(|c: char| c.is_ascii_lowercase());
    entries.extend(manifest.get("files").into_iter().flat_map(texts).filter(has_small_letter));
    entries
}

fn texts(value: &Value) -> Vec<&str> {
    match value {
        Value::String(text) => vec![text],
        Value::Array(values) => values.iter().flat_map(texts).collect(),
        Value::Object(values) => values.values().flat_map(texts).collect(),
        _ => Vec::new(),
    }
}

/// Each one once, and without those in the folder of another one.
pub fn without_nested(globs: Vec<String>) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for glob in &globs {
        let is_in = |other: &String| other != glob && other.strip_suffix("/**").is_some_and(|folder| is_below(glob, folder));
        if !kept.contains(glob) && !globs.iter().any(is_in) {
            kept.push(glob.clone());
        }
    }
    kept
}

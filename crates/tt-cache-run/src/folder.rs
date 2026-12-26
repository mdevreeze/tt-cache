use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

/// `.turboturbo` of a checkout: the generated files, and what the runs leave there. `tt-gen/layout.py` has the same places.
pub struct Folder(PathBuf);

impl Folder {
    pub fn of(checkout: &Path) -> Self {
        Self(checkout.join(".turboturbo"))
    }

    /// Not committed, and in no cache key.
    pub fn state(&self) -> PathBuf {
        self.0.join("local/node_modules/state")
    }

    pub fn manifest(&self) -> Value {
        json(&self.0.join("manifest.json"))
    }

    /// What Turborepo reported about each of its passes in this run, oldest first.
    pub fn passes(&self) -> Vec<Value> {
        let mut files: Vec<_> =
            files(&self.0.join(".turbo/runs"), ".json").into_iter().map(|f| (f.metadata().and_then(|m| m.modified()).ok(), f)).collect();
        files.sort();
        files.iter().map(|(_, file)| json(file)).collect()
    }

    /// The manifest that is stored next to the outputs of a task.
    pub fn output_manifest(&self, project: &str, task: &str) -> Value {
        json(&self.0.join("pkgs").join(project).join("out").join(task).join("MANIFEST"))
    }
}

/// `Null` when the file is missing or broken. Every look into it then gives `Null` too, so a reader needs no other check.
pub fn json(file: &Path) -> Value {
    fs::read(file).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

/// The files of a folder whose names end like this, by name.
pub fn files(folder: &Path, end: &str) -> Vec<PathBuf> {
    let visible = |name: &str| name.ends_with(end) && !name.starts_with('.');
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let mut files: Vec<_> = entries.filter(|f| f.file_name().to_str().is_some_and(visible)).map(|f| f.path()).collect();
    files.sort();
    files
}

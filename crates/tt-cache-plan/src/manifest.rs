use std::collections::BTreeMap;

use serde::Deserialize;
use tt_cache_run::Folder;

use crate::javascript::JavaScript;

/// What the generator found out about the projects: `.turboturbo/manifest.json`. Paths are relative to the checkout, `.` or nothing is the checkout.
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Manifest {
    pub projects: BTreeMap<String, Project>,
    /// Files that the user declared to be out of the cache.
    pub secret_files: Vec<String>,
    /// `.env` files that the user declared to have no secrets. They are in every key.
    pub public_env: Vec<String>,
    /// How the JavaScript packages are installed.
    pub js: Option<JavaScript>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Project {
    pub lang: String,
    pub package: String,
    pub dir: String,
    /// The folders with its sources, when that is not the whole folder: of the projects in a solution or a Cargo workspace.
    pub dirs: Vec<String>,
    pub tasks: Vec<String>,
    /// All projects that this one needs.
    pub closure: Vec<String>,
    /// Projects of another language that this one needs.
    pub links: Vec<String>,
    /// Files outside the folder, or `folder/**`.
    pub shared_inputs: Vec<String>,
    /// Names in the folder that are no input.
    pub excludes: Vec<String>,
    /// Patterns of files that no task reads, as the user declared.
    pub unread: Vec<String>,
    /// Patterns of files anywhere in the checkout that its tasks read, as the user declared.
    pub inputs: Vec<String>,
    /// Patterns that a project file names.
    pub declared: Vec<String>,
    /// A project file names something that the generator could not resolve.
    pub unresolved_include: bool,
    /// Where .NET compiles before it writes the outputs.
    pub intermediates: Vec<String>,
    /// Endings of compiled sources that are not the usual ones.
    pub source_suffixes: Vec<String>,
    /// The settings of NuGet that apply.
    pub nuget: Vec<String>,
    /// The outputs name the folder of the checkout.
    pub path_keyed: bool,
    /// Files with secrets that the user declared to be out of the cache.
    pub secret_files: Vec<String>,
    pub modes: BTreeMap<String, String>,
    pub outputs: BTreeMap<String, Vec<String>>,
    /// Tasks that are never cached, and why.
    pub uncached: BTreeMap<String, String>,
}

impl Manifest {
    pub fn read(folder: &Folder) -> Result<Self, String> {
        serde_json::from_value(folder.manifest()).map_err(|e| format!("cannot read {}: {e}", folder.path().join("manifest.json").display()))
    }
}

impl Project {
    pub fn is_dotnet(&self) -> bool {
        self.lang == "dotnet"
    }

    pub fn folders(&self) -> &[String] {
        if self.dirs.is_empty() { std::slice::from_ref(&self.dir) } else { &self.dirs }
    }

    /// The folders of `folder/**`.
    pub fn shared_folders(&self) -> impl Iterator<Item = &str> {
        self.shared_inputs.iter().filter_map(|input| input.strip_suffix("/**"))
    }

    pub fn id(&self, task: &str) -> String {
        format!("{}#{task}", self.package)
    }
}

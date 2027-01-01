use std::collections::{BTreeMap, BTreeSet};

use tt_cache_stage::hash;

use crate::dotnet::Dotnet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Lang {
    JavaScript,
    Rust,
    Dotnet,
    Python,
}

impl Lang {
    pub fn id(self) -> &'static str {
        match self {
            Self::JavaScript => "js",
            Self::Rust => "rust",
            Self::Dotnet => "dotnet",
            Self::Python => "py",
        }
    }

    /// Folders in a project that tools make.
    fn excludes(self) -> &'static [&'static str] {
        match self {
            Self::JavaScript => &["node_modules", ".turbo", "coverage"],
            Self::Rust => &[],
            Self::Dotnet => &["bin", "obj", "node_modules"],
            Self::Python => &[".venv", "__pycache__", ".pytest_cache", "*.egg-info", ".mypy_cache", ".ruff_cache", "dist"],
        }
    }
}

/// Names a project in the graph, also while its slug can still change.
pub type Key = (Lang, String);

/// Paths are relative to the checkout. The checkout itself is an empty path.
#[derive(Clone, Debug)]
pub struct Project {
    pub lang: Lang,
    pub name: String,
    pub dir: String,
    /// The folder, or the project file for .NET: several can be in one folder.
    pub ident: String,
    /// The name of its folder in `.turboturbo/pkgs`.
    pub slug: String,
    /// The projects that its own tool builds it with.
    pub deps: BTreeSet<Key>,
    /// Those of `deps` of which it uses a released version, not the one in the checkout. Its build does not wait for them.
    pub released: BTreeSet<Key>,
    pub tasks: BTreeMap<String, Task>,
    /// For each task the tasks of other projects whose outputs it also reads.
    pub links: BTreeMap<String, Vec<Link>>,
    /// Files outside the folder, or `folder/**`.
    pub shared_inputs: Vec<String>,
    pub excludes: Vec<String>,
    /// Patterns of files that no task reads, from an override.
    pub unread: Vec<String>,
    /// Patterns of files anywhere in the checkout that its tasks read, from an override.
    pub inputs: Vec<String>,
    /// The folders with its sources, when that is not the whole folder: of the projects in a solution or a Cargo workspace.
    pub dirs: Vec<String>,
    pub uv_lock: Option<String>,
    pub dotnet: Option<Dotnet>,
    /// Files that an override takes out of the cache, and those that can be in the outputs as they are.
    pub secret_files: BTreeSet<String>,
    pub secret_sources: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub project: Key,
    pub task: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// The tool writes to a folder of tt-cache.
    #[default]
    Redirect,
    /// The tool writes in the project, as it does without tt-cache.
    InPlace,
}

/// The outputs of another task: its slug, its name, and which ones when it is not all.
#[derive(Clone, Debug, PartialEq)]
pub struct Restore {
    pub slug: String,
    pub task: String,
    pub globs: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Task {
    /// Where the steps run.
    pub cwd: String,
    /// For a POSIX shell. Each one runs when the one before it succeeded.
    pub steps: Vec<String>,
    pub outputs: Vec<String>,
    /// The outputs that a correct build can leave out.
    pub optional: Vec<String>,
    /// Why it is never cached.
    pub uncached: Option<String>,
    pub mode: Mode,
    /// What somebody without tt-cache would type.
    pub native: String,
    /// A build folder that several tasks use, one at a time.
    pub shared: Option<String>,
    /// The steps that write in the project, for a task that redirects its outputs.
    pub in_place: Vec<String>,
    /// The outputs of other tasks that it reads.
    pub restores: Vec<Restore>,
}

impl Project {
    pub fn new(lang: Lang, name: &str, dir: &str, ident: &str, hint: &str) -> Self {
        Self {
            lang,
            name: name.to_owned(),
            dir: dir.to_owned(),
            ident: ident.to_owned(),
            slug: slug(&format!("{}-{hint}", lang.id())),
            deps: BTreeSet::new(),
            released: BTreeSet::new(),
            tasks: BTreeMap::new(),
            links: BTreeMap::new(),
            shared_inputs: Vec::new(),
            excludes: lang.excludes().iter().chain(&[".tt-cache"]).map(|name| (*name).to_owned()).collect(),
            unread: Vec::new(),
            inputs: Vec::new(),
            dirs: Vec::new(),
            uv_lock: None,
            dotnet: None,
            secret_files: BTreeSet::new(),
            secret_sources: BTreeSet::new(),
        }
    }

    pub fn key(&self) -> Key {
        (self.lang, self.ident.clone())
    }

    /// The folders with its sources.
    pub fn folders(&self) -> &[String] {
        if self.dirs.is_empty() { std::slice::from_ref(&self.dir) } else { &self.dirs }
    }

    pub fn package(&self) -> String {
        format!("@tt-cache/{}", self.slug)
    }

    /// The name of one of its tasks, for a message.
    pub fn id(&self, task: &str) -> String {
        format!("{}#{task}", self.slug)
    }
}

fn slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.trim_matches('-').to_owned()
}

/// Gives projects with the same slug different ones.
pub fn make_slugs_unique(projects: &mut [Project]) {
    let mut order: Vec<_> = projects.iter_mut().collect();
    order.sort_by(|a, b| (&a.slug, &a.ident).cmp(&(&b.slug, &b.ident)));
    let mut seen = BTreeSet::new();
    for project in order {
        if !seen.insert(project.slug.clone()) {
            project.slug = format!("{}-{}", project.slug, short_hash(&project.ident, 6));
        }
    }
}

pub fn short_hash(text: &str, length: usize) -> String {
    hash::of_bytes(text.as_bytes()).as_str()[..length].to_owned()
}

/// The path for a person, or for a file that others read.
pub fn shown(dir: &str) -> &str {
    if dir.is_empty() { "." } else { dir }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("js-Scope/My  App_1.x"), "js-scope-my-app_1.x");
        let make = |ident: &str| Project::new(Lang::Dotnet, "App", "src", ident, "App");
        let mut projects = [make("src/App.fsproj"), make("src/App.csproj")];
        make_slugs_unique(&mut projects);
        assert_eq!(projects[1].slug, "dotnet-app");
        assert_eq!(projects[0].slug, format!("dotnet-app-{}", short_hash("src/App.fsproj", 6)));
    }
}

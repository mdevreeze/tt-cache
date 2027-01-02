//! Which files the graph comes from. As long as these are the same, nobody has to ask the tools again.

use std::collections::{BTreeMap, BTreeSet};

use tt_cache_plan::{
    files::{is_below, join},
    from_registry, nuget_checksum,
};
use tt_cache_stage::hash;

use crate::{
    project::{Project, short_hash, shown},
    repository::{Repository, ending, split},
};

/// Their content decides.
const READ: [&str; 16] = [
    ".yarnrc.yml",
    "Cargo.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
    "pyproject.toml",
    "package.json",
    "pnpm-workspace.yaml",
    "global.json",
    "Directory.Build.props",
    "Directory.Build.targets",
    "Directory.Packages.props",
    "Directory.Build.rsp",
    "turboturbo.toml",
    ".python-version",
    ".nvmrc",
    ".node-version",
];
/// A solution too: a new project in it changes no other file.
const READ_ENDS: [&str; 8] = [".csproj", ".fsproj", ".vbproj", ".props", ".targets", ".sln", ".slnx", ".slnf"];
/// It only matters whether these are there. A key has the content.
const LOCKFILES: [&str; 9] = [
    "Cargo.lock",
    "uv.lock",
    "packages.lock.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];

/// For each folder the endings that count.
pub type Watched = BTreeMap<String, BTreeSet<String>>;

/// The folders of all projects. One inside another is part of that one.
pub fn watched(projects: &[Project]) -> Watched {
    let mut all = Watched::new();
    for (folder, ends) in projects.iter().filter_map(|project| project.dotnet.as_ref()).flat_map(|dotnet| &dotnet.watched) {
        all.entry(folder.clone()).or_default().extend(ends.iter().cloned());
    }
    let tops: Vec<_> = all.keys().filter(|folder| !all.keys().any(|other| other != *folder && is_below(folder, other))).cloned().collect();
    let mut watched = Watched::new();
    for (folder, ends) in all {
        let top = tops.iter().find(|top| **top == folder || is_below(&folder, top)).cloned().unwrap_or(folder);
        watched.entry(shown(&top).to_owned()).or_default().extend(ends);
    }
    watched
}

/// A checksum for everything that decides what the generator makes.
pub fn sources(repository: &Repository, watched: &Watched) -> BTreeMap<String, String> {
    let checksum = |path: &str| {
        let digest = std::fs::File::open(repository.path(path)).and_then(|mut file| hash::of(&mut file));
        digest.map_or("unreadable".to_owned(), |digest| digest.as_str()[..16].to_owned())
    };
    let mut found = BTreeMap::new();
    let mut folders = BTreeSet::from([""]);
    for path in &repository.sources {
        let (folder, name) = split(path);
        folders.extend(std::iter::successors(Some(folder), |folder| (!folder.is_empty()).then(|| split(folder).0)));
        let is_read =
            READ.contains(&name) || READ_ENDS.iter().any(|end| name.ends_with(end)) || name.starts_with("tsconfig") && name.ends_with(".json");
        let state = if name.eq_ignore_ascii_case("nuget.config") {
            nuget_checksum(&repository.root, std::slice::from_ref(path))[..16].to_owned()
        } else if is_read {
            checksum(path)
        } else if path == "pnpm-lock.yaml" {
            // which packages of the workspace are used in a released version. An update of versions alone changes no graph
            let released = std::fs::read_to_string(repository.path(path)).ok().and_then(|text| from_registry(&text));
            released.map_or_else(|| "present".to_owned(), |released| short_hash(&format!("{released:?}"), 16))
        } else if LOCKFILES.contains(&name) {
            "present".to_owned()
        } else {
            continue;
        };
        found.insert(path.clone(), state);
    }
    let configs = folders.iter().flat_map(|folder| [".cargo/config.toml", ".cargo/config"].map(|name| join(folder, name)));
    found.extend(configs.filter(|path| repository.has(path)).map(|path| (path.clone(), checksum(&path))));
    // sources in the folder that Cargo builds in are inputs
    let targets = repository.named("Cargo.toml").map(|path| join(split(path).0, "target"));
    found.extend(targets.filter(|path| repository.is_tracked(path)).map(|path| (path, "tracked".to_owned())));
    found.extend(watched.iter().map(|(folder, ends)| (format!("files in {folder}"), names_in(repository, folder, ends))));
    found
}

/// Whether a tool made it, by the names of its folders.
pub fn is_made(path: &str) -> bool {
    let made = ["node_modules", ".git", "obj", "bin", ".turboturbo", ".turbo", ".venv", "target", "__pycache__"];
    split(path).0.split('/').any(|name| made.contains(&name))
}

/// A new file in such a folder becomes a source, and changes no project file.
pub fn names_in(repository: &Repository, folder: &str, ends: &BTreeSet<String>) -> String {
    let counts = |path: &&String| is_below(path, folder) && (ends.contains("*") || ends.contains(&ending(path))) && !is_made(path);
    let there = repository.known().iter().filter(counts).filter(|path| repository.path(path).symlink_metadata().is_ok());
    short_hash(&there.map(String::as_str).collect::<Vec<_>>().join("\n"), 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Sample;

    #[test]
    fn what_changes_the_graph() {
        let sample = Sample::new(&[
            ("a/A.csproj", "<Project/>"),
            ("a/x.cs", ""),
            ("shared/s.cs", ""),
            (
                "NuGet.config",
                r#"<configuration><packageSourceCredentials><x><add key="p" value="1"/></x></packageSourceCredentials></configuration>"#,
            ),
            ("b/Cargo.toml", ""),
            ("Cargo.lock", ""),
            (".gitignore", "*.gen.cs"),
        ]);
        let watched = Watched::from([("shared".to_owned(), BTreeSet::from([".cs".to_owned()]))]);
        let changed = |path: &str, text: &str| {
            let before = sources(&sample.repository(), &watched);
            sample.write(path, text);
            let after = sources(&sample.repository(), &watched);
            after.iter().filter(|(path, state)| before.get(*path) != Some(state)).map(|(path, _)| path.clone()).collect::<Vec<_>>()
        };
        for (path, text) in [
            ("a/x.cs", "changed"),
            ("a/new.cs", ""),
            ("shared/s.cs", "changed"),
            ("shared/new.gen.cs", ""),
            ("shared/new.txt", ""),
            ("Cargo.lock", "changed"),
            (
                "NuGet.config",
                r#"<configuration><packageSourceCredentials><x><add key="p" value="2"/></x></packageSourceCredentials></configuration>"#,
            ),
        ] {
            assert!(changed(path, text).is_empty(), "{path}");
        }
        assert_eq!(changed("a/A.csproj", "<Project></Project>"), ["a/A.csproj"]);
        assert_eq!(changed("shared/deep/new.cs", ""), ["files in shared"]);
        assert_eq!(changed(".cargo/config.toml", ""), [".cargo/config.toml"]);
        sample.write("b/target/x.rs", "");
        sample.git(&["add", "-f", "b/target/x.rs"]);
        assert_eq!(sources(&sample.repository(), &watched).get("b/target").map(String::as_str), Some("tracked"));
    }

    #[test]
    fn folders_in_each_other() {
        let project = |folders: &[(&str, &str)]| {
            let mut project = Project::new(crate::project::Lang::Dotnet, "a", "a", "a", "a");
            let watched = folders.iter().map(|(folder, end)| ((*folder).to_owned(), BTreeSet::from([(*end).to_owned()]))).collect();
            project.dotnet = Some(crate::dotnet::Dotnet { watched, ..Default::default() });
            project
        };
        let watched = watched(&[project(&[("s/a", ".cs"), ("t", "*")]), project(&[("s", ".resx"), ("st", ".cs")])]);
        let shown: Vec<_> = watched.iter().map(|(folder, ends)| format!("{folder}:{}", ends.iter().cloned().collect::<Vec<_>>().join(","))).collect();
        assert_eq!(shown, ["s:.cs,.resx", "st:.cs", "t:*"]);
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    slice,
};

use futures_util::{StreamExt, stream};
use serde::Deserialize;
use toml::{Table, Value};
use tt_cache_plan::files::{is_below, join};

use crate::{
    project::{Lang, Project, Task, short_hash, shown},
    repository::{Findings, Repository, read_toml, split},
};

const CONFIGS: [&str; 2] = [".cargo/config.toml", ".cargo/config"];
const TOOLCHAINS: [&str; 2] = ["rust-toolchain", "rust-toolchain.toml"];

/// The part of `cargo metadata` that is used here.
#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: BTreeSet<String>,
    workspace_root: PathBuf,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    manifest_path: PathBuf,
    targets: Vec<Target>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Target {
    name: String,
    kind: Vec<String>,
    /// Cargo builds it only when these are on. Nobody predicts that here: the build asks Cargo which programs it made.
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

#[derive(Deserialize)]
struct Dependency {
    path: Option<PathBuf>,
}

/// A crate without `[workspace]` is a workspace of its own.
struct Workspace {
    /// Where Cargo runs.
    dir: String,
    /// The members to build, by their folder.
    members: BTreeMap<String, Package>,
    /// The members that `exclude` in the settings names.
    excluded: BTreeMap<String, Package>,
}

pub async fn find(repository: &Repository, findings: &mut Findings) -> Result<Vec<Project>, String> {
    let manifests: BTreeMap<_, _> = repository.named("Cargo.toml").map(|path| (split(path).0, read_toml(&repository.path(path)))).collect();
    if manifests.is_empty() {
        return Ok(Vec::new());
    }
    if !repository.has_program("cargo") {
        return Err(format!("cargo is not on PATH: {} Rust project(s) cannot be read (install Rust, or `exclude` their folders)", manifests.len()));
    }
    let is_workspace = |manifest: &Option<Table>| manifest.as_ref().is_some_and(|manifest| manifest.contains_key("workspace"));
    let workspaces: Vec<_> = manifests.iter().filter(|(_, manifest)| is_workspace(manifest)).map(|(dir, _)| *dir).collect();
    let is_in_one = |dir: &str| workspaces.iter().any(|workspace| dir == *workspace || is_below(dir, workspace));
    let alone = manifests.keys().filter(|dir| !is_in_one(dir));
    let roots: Vec<_> = workspaces.iter().chain(alone).copied().collect();

    let read = async |dir: &str| {
        let printed = repository.ask(&repository.path(dir), "cargo", ["metadata", "--format-version", "1", "--no-deps"]).await?;
        serde_json::from_str::<Metadata>(&printed).ok()
    };
    let all: Vec<_> = stream::iter(&roots).map(|dir| read(dir)).buffered(8).collect().await;
    let mut found = BTreeMap::new();
    for (dir, metadata) in roots.iter().zip(all) {
        let Some(metadata) = metadata else {
            findings.warnings.push(format!("cargo metadata failed in {}", shown(dir)));
            continue;
        };
        let Some(root) = repository.relative(&metadata.workspace_root) else { continue };
        let members = metadata.packages.into_iter().filter(|package| metadata.workspace_members.contains(&package.id));
        let in_checkout = |package: Package| Some((repository.relative(package.manifest_path.parent()?)?, package));
        let (excluded, members) = members.filter_map(in_checkout).partition(|(dir, _)| repository.settings.excludes(dir));
        found.insert(root.clone(), Workspace { dir: root, members, excluded });
    }
    Ok(found.values().filter(|workspace| !workspace.members.is_empty()).map(|workspace| workspace.project(repository, findings)).collect())
}

impl Workspace {
    /// One project for the whole workspace. Cargo then builds each crate once, with the features that all members need together. With a build for each member
    /// it makes many versions of the same crate.
    fn project(&self, repository: &Repository, findings: &mut Findings) -> Project {
        let name = self.name();
        let mut project = Project::new(Lang::Rust, name, &self.dir, &self.dir, name);
        let configs = repository.upwards(&self.dir, &CONFIGS);
        let path_crates = self.path_crates(repository, &configs);
        let of_workspace = ["Cargo.toml", "Cargo.lock"].iter().map(|name| join(&self.dir, name)).filter(|path| repository.has(path));
        let mut shared: BTreeSet<_> = of_workspace.chain(repository.upwards(&self.dir, &TOOLCHAINS)).chain(configs.iter().cloned()).collect();
        shared.extend(path_crates.iter().flatten().cloned());
        // Cargo reads the manifest of every member
        shared.extend(self.excluded.keys().map(|dir| join(dir, "Cargo.toml")));
        project.shared_inputs = shared.into_iter().collect();
        let sources = self.sources(repository);
        if !sources.contains(&self.dir) {
            project.dirs = sources.into_iter().collect();
        }

        let why = if repository.has(&join(&self.dir, "Cargo.lock")) {
            path_crates.err()
        } else {
            Some("no Cargo.lock: tt-cache never creates one in your checkout (cargo --locked refuses to build)".to_owned())
        };
        let unknown_outputs = self.unknown_outputs(repository, &configs);
        let build_why = why.clone().or(unknown_outputs.clone());
        match (&why, &build_why) {
            (Some(why), _) => findings.warnings.push(format!("{}: {why}", project.slug)),
            (None, Some(why)) => findings.warnings.push(format!("{}#build: uncached: {why}", project.slug)),
            _ => {}
        }
        // without known outputs the build still runs, and nothing is copied
        let programs: Vec<_> = if unknown_outputs.is_some() { Vec::new() } else { self.programs().collect() };
        project.tasks.insert("build".to_owned(), self.task("build", &programs, build_why));
        project.tasks.insert("test".to_owned(), self.task("test", &[], why));
        project
    }

    /// Of the crate in its folder or its only crate, else of the folder.
    fn name(&self) -> &str {
        let only = self.members.values().next().filter(|_| self.members.len() + self.excluded.len() == 1);
        match (self.members.get(&self.dir).or(only), split(&self.dir).1) {
            (Some(package), _) => &package.name,
            (None, "") => "workspace",
            (None, folder) => folder,
        }
    }

    /// The folders of the members, and of the excluded ones that they need.
    fn sources(&self, repository: &Repository) -> BTreeSet<String> {
        let mut sources: BTreeSet<_> = self.members.keys().cloned().collect();
        let mut todo: Vec<_> = self.members.values().collect();
        while let Some(package) = todo.pop() {
            for dir in package.dependencies.iter().filter_map(|dependency| repository.relative(dependency.path.as_ref()?)) {
                if let Some(needed) = self.excluded.get(&dir).filter(|_| !sources.contains(&dir)) {
                    sources.insert(dir);
                    todo.push(needed);
                }
            }
        }
        sources
    }

    fn programs(&self) -> impl Iterator<Item = &Target> {
        self.members.values().flat_map(|package| &package.targets).filter(|target| target.kind.iter().any(|kind| kind == "bin"))
    }

    fn unknown_outputs(&self, repository: &Repository, configs: &[String]) -> Option<String> {
        let has_platform =
            |path: &&String| read_toml(&repository.path(path)).is_some_and(|c| c.get("build").is_some_and(|b| b.get("target").is_some()));
        if let Some(config) = configs.iter().find(has_platform) {
            return Some(format!("{config} sets build.target: cargo writes to a per-target directory that tt-cache does not declare"));
        }
        let mut seen = BTreeSet::new();
        let twice: BTreeSet<_> = self.programs().map(|target| &*target.name).filter(|name| !seen.insert(*name)).collect();
        let names = twice.into_iter().collect::<Vec<_>>().join(", ");
        (!names.is_empty()).then(|| format!("more than one crate of the workspace has the bin(s) {names}, and cargo keeps only one of each"))
    }

    fn task(&self, verb: &str, programs: &[&Target], uncached: Option<String>) -> Task {
        let output = |target: &&Target| join(&self.dir, &format!("target/debug/{}", target.name));
        // no output depends on where the checkout and the home of Cargo are. That one comes last, because rustc takes the last match and it can be in the
        // checkout
        let paths = r#"printf 'build.rustflags = ["--remap-path-prefix=%s=/tt", "--remap-path-prefix=%s=/cargo"]\n' "$R" "${CARGO_HOME:-$HOME/.cargo}" > "$W/remap.toml""#;
        let excluded: String = self.excluded.values().map(|package| format!(" --exclude {}", package.name)).collect();
        let native = format!("cargo {verb} --workspace{excluded} --locked");
        let mut cargo = format!(r#"{native} --config "$W/remap.toml""#);
        if !programs.is_empty() {
            // errors still go to the log
            cargo.push_str(r#" --message-format=json-render-diagnostics > "$W/cargo.json""#);
        }
        let mut steps = vec![r#"export CARGO_TARGET_DIR="$S""#.to_owned(), paths.to_owned(), with_sccache(&cargo)];
        if !programs.is_empty() {
            steps.push(r#""$TT_CACHE_HOME/bin/tt-cache" stage "$R/.turboturbo" programs "$W" "$S""#.to_owned());
        }
        Task {
            cwd: self.dir.clone(),
            steps,
            optional: programs.iter().filter(|target| !target.required_features.is_empty()).map(output).collect(),
            outputs: programs.iter().map(output).collect(),
            uncached,
            native,
            shared: Some(format!("cargo-{}-debug", short_hash(shown(&self.dir), 8))),
            ..Task::default()
        }
    }

    /// The crates in the checkout that a workspace builds although they are not its members: from `[patch]`, `[replace]` and dependencies with a path, and what
    /// those need. A crate can take settings from a manifest above it.
    fn path_crates(&self, repository: &Repository, configs: &[String]) -> Result<Vec<String>, String> {
        for config in configs {
            let table = read_toml(&repository.path(config)).unwrap_or_default();
            if table.contains_key("paths") || table.contains_key("patch") {
                return Err(format!("{config} overrides crates by path (`paths`/`patch`): tt-cache does not key those sources"));
            }
        }
        let is_member = |dir: &str| self.members.contains_key(dir) || self.excluded.contains_key(dir);
        let manifest = read_toml(&repository.path(&join(&self.dir, "Cargo.toml"))).unwrap_or_default();
        let of_workspace = manifest.get("patch").and_then(Value::as_table).into_iter().flat_map(Table::values).map(Some);
        let of_workspace = of_workspace.chain([manifest.get("replace"), manifest.get("workspace").and_then(|table| table.get("dependencies"))]);
        // each with the folder of the manifest that names it
        let mut todo: Vec<_> = of_workspace.flat_map(paths).map(|path| (repository.path(&self.dir).join(path), self.dir.clone())).collect();
        for member in self.members.keys().chain(self.excluded.keys()) {
            let manifest = read_toml(&repository.path(&join(member, "Cargo.toml"))).unwrap_or_default();
            todo.extend(dependency_paths(&manifest).into_iter().map(|path| (repository.path(member).join(path), member.clone())));
        }
        let mut found = BTreeSet::new();
        while let Some((path, by)) = todo.pop() {
            let by_file = join(&by, "Cargo.toml");
            let outside = || format!("path crate {} (named in {by_file}) lies outside the repository: its sources cannot be keyed", path.display());
            let name = repository.relative(&path).ok_or_else(outside)?;
            if is_member(&name) {
                continue;
            }
            if name.is_empty() {
                return Err(outside());
            }
            if !found.insert(name.clone()) {
                continue;
            }
            let manifest = read_toml(&path.join("Cargo.toml"));
            let manifest = manifest.ok_or_else(|| format!("path crate {name} (named in {by_file}) has no readable Cargo.toml"))?;
            todo.extend(dependency_paths(&manifest).into_iter().map(|next| (path.join(next), name.clone())));
        }
        let manifests = found.iter().flat_map(|dir| repository.upwards(split(dir).0, &["Cargo.toml"]));
        Ok(found.iter().map(|dir| format!("{dir}/**")).chain(manifests).collect())
    }
}

/// The folders that the dependencies in a table name.
fn paths(table: Option<&Value>) -> impl Iterator<Item = &str> {
    table.and_then(Value::as_table).into_iter().flat_map(Table::values).filter_map(|dependency| dependency.get("path")?.as_str())
}

fn dependency_paths(manifest: &Table) -> Vec<&str> {
    const TABLES: [&str; 5] = ["dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies", "build_dependencies"];
    let platforms = manifest.get("target").and_then(Value::as_table).into_iter().flat_map(Table::values).filter_map(Value::as_table);
    slice::from_ref(manifest).iter().chain(platforms).flat_map(|tables| TABLES.iter().flat_map(|name| paths(tables.get(*name)))).collect()
}

/// When sccache is gone, and only then, it tries again without it. macOS has no `timeout`.
fn with_sccache(cargo: &str) -> String {
    format!(
        "{cargo} || {{ rc=$?; [ \"${{RUSTC_WRAPPER:-}}\" = sccache ] && ! $(command -v timeout >/dev/null && echo timeout 5) sccache --show-stats >/dev/null 2>&1 || exit $rc; \
         echo 'tt-cache: sccache unavailable, retrying without it' >&2; env -u RUSTC_WRAPPER {cargo}; }}"
    )
}

#[cfg(test)]
mod tests;

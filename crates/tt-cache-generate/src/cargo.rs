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
    project::{Lang, Link, Project, Task, short_hash, shown},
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
    edition: String,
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
    kind: Option<String>,
}

/// What the crates of a workspace have in common.
struct Workspace {
    /// Where Cargo runs.
    dir: String,
    /// Before 2, a dev-dependency can switch on features in a plain build.
    has_old_resolver: bool,
    has_lockfile: bool,
    /// Sources outside the workspace, or why no key can cover them.
    path_crates: Result<Vec<String>, String>,
    /// The file that makes Cargo build for a named platform, in a folder that is not known here.
    platform_config: Option<String>,
}

struct Crate {
    package: Package,
    dir: String,
    workspace: usize,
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
    let (mut found, mut crates) = (Vec::new(), Vec::new());
    for (dir, metadata) in roots.iter().zip(all) {
        let Some(metadata) = metadata else {
            findings.warnings.push(format!("cargo metadata failed in {}", shown(dir)));
            continue;
        };
        let Some(root) = repository.relative(&metadata.workspace_root) else { continue };
        let members = metadata.packages.into_iter().filter(|package| metadata.workspace_members.contains(&package.id));
        let in_checkout = |package: Package| Some((repository.relative(package.manifest_path.parent()?)?, package));
        let members: Vec<_> = members.filter_map(in_checkout).collect();
        found.push(Workspace::read(repository, root, &members));
        crates.extend(members.into_iter().map(|(dir, package)| Crate { package, dir, workspace: found.len() - 1 }));
    }
    Ok(projects(repository, &found, &crates, findings))
}

impl Workspace {
    fn read(repository: &Repository, dir: String, members: &[(String, Package)]) -> Self {
        let manifest = read_toml(&repository.path(&join(&dir, "Cargo.toml"))).unwrap_or_default();
        let member_dirs: BTreeSet<_> = members.iter().map(|(dir, _)| dir.as_str()).collect();
        let edition = members.iter().find(|(member, _)| *member == dir).map_or("", |(_, package)| &package.edition);
        let resolver = ["workspace", "package"].iter().find_map(|table| manifest.get(*table)?.get("resolver")?.as_str());
        let configs = repository.upwards(&dir, &CONFIGS);
        let has_platform =
            |path: &&String| read_toml(&repository.path(path)).is_some_and(|c| c.get("build").is_some_and(|b| b.get("target").is_some()));
        Self {
            has_old_resolver: resolver.map_or(!matches!(edition, "2021" | "2024"), |resolver| resolver == "1"),
            has_lockfile: repository.has(&join(&dir, "Cargo.lock")),
            path_crates: path_crates(repository, &dir, &manifest, &member_dirs, &configs),
            platform_config: configs.iter().find(has_platform).cloned(),
            dir,
        }
    }

    fn target(&self) -> String {
        join(&self.dir, "target")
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

/// The crates in the checkout that a workspace builds although they are not its members: from `[patch]`, `[replace]` and dependencies with a path, and what
/// those need. Their sources go into the key of each member.
fn path_crates(repository: &Repository, dir: &str, manifest: &Table, members: &BTreeSet<&str>, configs: &[String]) -> Result<Vec<String>, String> {
    for config in configs {
        let table = read_toml(&repository.path(config)).unwrap_or_default();
        if table.contains_key("paths") || table.contains_key("patch") {
            return Err(format!("{config} overrides crates by path (`paths`/`patch`): tt-cache does not key those sources"));
        }
    }
    let of_workspace = manifest.get("patch").and_then(Value::as_table).into_iter().flat_map(Table::values).map(Some);
    let of_workspace = of_workspace.chain([manifest.get("replace"), manifest.get("workspace").and_then(|table| table.get("dependencies"))]);
    // each with the folder of the manifest that names it
    let mut todo: Vec<_> = of_workspace.flat_map(paths).map(|path| (repository.path(dir).join(path), dir.to_owned())).collect();
    for member in members {
        let manifest = read_toml(&repository.path(&join(member, "Cargo.toml"))).unwrap_or_default();
        todo.extend(dependency_paths(&manifest).into_iter().map(|path| (repository.path(member).join(path), (*member).to_owned())));
    }
    let mut found = BTreeSet::new();
    while let Some((path, by)) = todo.pop() {
        let by_file = join(&by, "Cargo.toml");
        let outside = || format!("path crate {} (named in {by_file}) lies outside the repository: its sources cannot be keyed", path.display());
        let name = repository.relative(&path).ok_or_else(outside)?;
        if members.contains(name.as_str()) {
            if found.contains(&by) {
                // that member can switch on features in this build without being in the key
                return Err(format!("path crate {by}, not a workspace member, depends on the member {name}: tt-cache does not key such a loop"));
            }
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
    Ok(found.into_iter().map(|dir| format!("{dir}/**")).collect())
}

fn projects(repository: &Repository, workspaces: &[Workspace], crates: &[Crate], findings: &mut Findings) -> Vec<Project> {
    let dirs: BTreeSet<_> = crates.iter().map(|one| one.dir.as_str()).collect();
    let mut owners: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for one in crates {
        for target in one.programs() {
            owners.entry((one.workspace, &target.name)).or_default().insert(&one.dir);
        }
    }
    let mut projects = Vec::new();
    for one in crates {
        let (workspace, name) = (&workspaces[one.workspace], &one.package.name);
        let mut project = Project::new(Lang::Rust, name, &one.dir, &one.dir, name);
        project.cwd = Some(workspace.dir.clone());
        let of_workspace = ["Cargo.toml", "Cargo.lock"].iter().map(|name| join(&workspace.dir, name)).filter(|path| repository.has(path));
        let mut shared: BTreeSet<_> = of_workspace.chain(repository.upwards(&workspace.dir, &TOOLCHAINS)).collect();
        shared.extend(repository.upwards(&one.dir, &CONFIGS));
        shared.extend(workspace.path_crates.iter().flatten().cloned());
        project.shared_inputs = shared.into_iter().collect();

        // tests alone need a dev-dependency. As a dependency of the project it would make a loop when it needs this crate itself
        let mut for_tests = BTreeSet::new();
        for dependency in &one.package.dependencies {
            let dir = dependency.path.as_ref().and_then(|path| repository.relative(path));
            let Some(dir) = dir.filter(|dir| *dir != one.dir && dirs.contains(dir.as_str())) else { continue };
            let is_for_tests = dependency.kind.as_deref() == Some("dev");
            (if is_for_tests { &mut for_tests } else { &mut project.deps }).insert((Lang::Rust, dir));
        }
        for_tests.retain(|key| !project.deps.contains(key));

        let why = if workspace.has_lockfile {
            workspace.path_crates.as_ref().err().cloned()
        } else {
            Some("no Cargo.lock: tt-cache never creates one in your checkout (cargo --locked refuses to build)".to_owned())
        };
        let twice: Vec<_> =
            one.programs().map(|target| &*target.name).filter(|name| owners[&(one.workspace, &(*name).to_owned())].len() > 1).collect();
        let unknown_outputs = if let Some(config) = &workspace.platform_config {
            Some(format!("{config} sets build.target: cargo writes to a per-target directory that tt-cache does not declare"))
        } else if !twice.is_empty() && one.programs().any(Target::is_optional) {
            let names = twice.join(", ");
            Some(format!("bin(s) {names} also exist in another crate of the workspace, and tt-cache cannot tell which crate builds them"))
        } else {
            None
        };
        let features = (workspace.has_old_resolver && !for_tests.is_empty()).then(|| {
            let names: Vec<_> = for_tests.iter().map(|(lang, dir)| format!("{}:{}", lang.id(), shown(dir))).collect();
            format!(
                "dev-depends on {} and the workspace uses cargo resolver 1, where a dev-dependency outside this build's key can switch features on",
                names.join(", ")
            )
        });
        let build_why = why.clone().or(unknown_outputs.clone()).or(features);
        match (&why, &build_why) {
            (Some(why), _) => findings.warnings.push(format!("{}: {why}", project.slug)),
            (None, Some(why)) => findings.warnings.push(format!("{}#build: uncached: {why}", project.slug)),
            _ => {}
        }
        // without known outputs the build still runs, and nothing is copied
        let programs: Vec<_> = if unknown_outputs.is_some() { Vec::new() } else { one.programs().collect() };
        project.tasks.insert("build".to_owned(), task("build", workspace, name, &programs, build_why));
        project.tasks.insert("test".to_owned(), task("test", workspace, name, &[], why));
        if !for_tests.is_empty() {
            let links = for_tests.into_iter().map(|key| Link { project: key, task: "build".to_owned(), reads: false }).collect();
            project.links.insert("test".to_owned(), links);
        }
        projects.push(project);
    }
    projects
}

impl Crate {
    fn programs(&self) -> impl Iterator<Item = &Target> {
        self.package.targets.iter().filter(|target| target.kind.iter().any(|kind| kind == "bin"))
    }
}

impl Target {
    fn is_optional(&self) -> bool {
        !self.required_features.is_empty()
    }
}

fn task(verb: &str, workspace: &Workspace, package: &str, programs: &[&Target], uncached: Option<String>) -> Task {
    let output = |target: &&Target| format!("{}/debug/{}", workspace.target(), target.name);
    let outputs: Vec<_> = programs.iter().map(output).collect();
    // no output depends on where the checkout and the home of Cargo are. That one comes last, because rustc takes the last match and it can be in the checkout
    let paths = r#"printf 'build.rustflags = ["--remap-path-prefix=%s=/tt", "--remap-path-prefix=%s=/cargo"]\n' "$R" "${CARGO_HOME:-$HOME/.cargo}" > "$W/remap.toml""#;
    let mut flags = r#"--locked --config "$W/remap.toml""#.to_owned();
    if !programs.is_empty() {
        // errors still go to the log
        flags.push_str(r#" --message-format=json-render-diagnostics > "$W/cargo.json""#);
    }
    let mut steps = vec![r#"export CARGO_TARGET_DIR="$S""#.to_owned(), paths.to_owned(), command(verb, package, &flags)];
    if !programs.is_empty() {
        steps.push(r#""$TT_CACHE_HOME/bin/tt-cache" stage "$R/.turboturbo" programs "$W" "$S""#.to_owned());
    }
    Task {
        cwd: workspace.dir.clone(),
        steps,
        optional: programs.iter().filter(|target| target.is_optional()).map(output).collect(),
        outputs,
        uncached,
        native: format!("cargo {verb} -p {package} --locked"),
        shared: Some(format!("cargo-{}-debug", short_hash(shown(&workspace.dir), 8))),
        ..Task::default()
    }
}

/// When sccache is gone, and only then, it tries again without it.
fn command(verb: &str, package: &str, flags: &str) -> String {
    let cargo = format!("cargo {verb} -p {package} {flags}");
    format!(
        "{cargo} || {{ rc=$?; [ \"${{RUSTC_WRAPPER:-}}\" = sccache ] && ! timeout 5 sccache --show-stats >/dev/null 2>&1 || exit $rc; \
         echo 'tt-cache: sccache unavailable, retrying without it' >&2; env -u RUSTC_WRAPPER {cargo}; }}"
    )
}

#[cfg(test)]
mod tests;

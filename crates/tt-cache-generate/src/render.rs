//! The files of `.turboturbo/`: a workspace of its own, with one package for each project. Its scripts call `tt-cache stage`, and the `tt` section says what that
//! does.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};
use tt_cache_plan::{PackageManager, unread_state};

use crate::{
    changes, graph, inputs,
    project::{Lang, Mode, Project, Restore, shown},
    repository::{Findings, Repository},
};

/// Fixed, because the keys depend on patterns that lead out of its root. Newer versions can read these in another way.
pub const TURBO: &str = "2.11.13";

/// Turborepo wants a package manager, and finds the packages through its files. No real one ever works here: `tt-gen/start/pnpm` starts the tasks.
const PACKAGE_MANAGER: &str = "pnpm@10.0.0";
const WORKSPACE: &str = "packages:\n  - \"pkgs/*\"\n";
/// Without one Turborepo warns in every run. It has nothing to say: the projects have their own lockfiles.
const LOCKFILE: &str = "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n";

/// By the path in `.turboturbo`.
pub type Files = BTreeMap<String, String>;

/// What the user said, and what the generator found out, next to the projects.
pub struct Facts {
    pub secret_files: Vec<String>,
    pub public_env: Vec<String>,
    /// The solutions that the generator made.
    pub filters: Files,
}

pub fn render(repository: &Repository, projects: &[Project], facts: &Facts, findings: &mut Findings) -> Files {
    let mut files = Files::from(
        [
            ("pnpm-workspace.yaml", WORKSPACE),
            ("pnpm-lock.yaml", LOCKFILE),
            (".gitignore", "node_modules/\n.turbo/\nstate/\nout/\nwork/\nshared/\n.dncache/\n"),
            (".gitattributes", "* linguist-generated=true\n"),
        ]
        .map(|(name, text)| (name.to_owned(), text.to_owned())),
    );
    files.extend(facts.filters.clone());
    let root = json!({
        "name": "turboturbo-root",
        "private": true,
        "packageManager": PACKAGE_MANAGER,
    });
    files.insert("package.json".to_owned(), pretty(&root));
    let packages: BTreeMap<_, _> = projects.iter().map(|project| (project.key(), project)).collect();
    let mut tasks: Map<_, _> = ["build", "bundle", "test", "lint"]
        .iter()
        .map(|task| ((*task).to_owned(), json!({ "dependsOn": graph::usually_before(task), "outputs": [] })))
        .collect();
    for project in projects {
        files.insert(format!("pkgs/{}/package.json", project.slug), pretty(&wrapper(project, &packages)));
        let mut inputs = inputs::of(project, repository, findings);
        inputs.extend(own_state(project));
        for (name, task) in &project.tasks {
            let links = project.links.get(name).into_iter().flatten();
            let links = links.filter_map(|link| Some(format!("{}#{}", packages.get(&link.project)?.package(), link.task)));
            // a build does not wait for a project of which it uses a released version, but it could read that: the key has the sources instead
            let waits_less = !project.released.is_empty() && graph::waits_less(name);
            let mut inputs = inputs.clone();
            inputs.extend(inputs::seldom_read(project, name));
            inputs.push(state(project, unread_state(project.lang.id(), name)));
            if waits_less {
                let first: BTreeSet<_> = graph::built_before(project, name, projects).into_iter().map(Project::key).collect();
                let others = graph::closure(project, projects).into_iter().filter(|other| !first.contains(&other.key()));
                inputs.extend(others.flat_map(inputs::sources));
            }
            let before = graph::before(project, name).iter().flat_map(|task| match task.strip_prefix('^') {
                Some(task) if waits_less => {
                    let direct = project.deps.difference(&project.released).filter_map(|key| packages.get(key));
                    direct.map(|other| format!("{}#{task}", other.package())).collect()
                }
                _ => vec![(*task).to_owned()],
            });
            let mut entry = json!({
                "dependsOn": before.chain(links).collect::<Vec<_>>(),
                "inputs": inputs,
                "outputs": [format!("out/{name}/**")],
                "env": variables(project.lang),
            });
            if task.uncached.is_some() {
                entry["cache"] = json!(false);
            }
            tasks.insert(format!("{}#{name}", project.package()), entry);
        }
    }
    let turbo = json!({
        "$schema": "https://turborepo.com/schema.json",
        "envMode": "strict",
        "ui": "stream",
        "globalEnv": ["TT_CACHE_SALT", "CI_TARGET_PLATFORM"],
        "globalPassThroughEnv": PASSED_ON[..],
        "tasks": tasks,
    });
    files.insert("turbo.json".to_owned(), pretty(&turbo));
    files.insert(crate::MANIFEST.to_owned(), pretty(&manifest(repository, projects, &packages, facts, findings)));
    files
}

/// The key also covers how the task runs, and what `tt-cache run` finds out just before.
fn own_state(project: &Project) -> Vec<String> {
    let mut paths = vec!["package.json".to_owned()];
    let mut add = |path: &str| paths.push(state(project, path));
    add("fp/*.json");
    add("installed/*.json");
    match project.lang {
        Lang::JavaScript => add("locks/*.slice"),
        Lang::Dotnet => add("docs/*.json"),
        _ => {}
    }
    paths
}

fn state(project: &Project, path: &str) -> String {
    format!("$TURBO_ROOT$/state/{}", path.replace('*', &project.slug))
}

type Packages<'a> = BTreeMap<crate::project::Key, &'a Project>;

fn wrapper(project: &Project, packages: &Packages) -> Value {
    let command = |task: &str| format!(r#""${{TT_CACHE_HOME:?run through bin/tt-cache}}/bin/tt-cache" stage ../.. run {} {task}"#, project.slug);
    let needed = project.deps.iter().filter_map(|key| packages.get(key)).map(|other| (other.package(), json!("workspace:*")));
    json!({
        "name": project.package(),
        "version": "0.0.0",
        "private": true,
        "description": format!("generated wrapper for {} project {}", project.lang.id(), shown(&project.ident)),
        "dependencies": needed.collect::<Map<_, _>>(),
        "scripts": project.tasks.keys().map(|task| (task.clone(), json!(command(task)))).collect::<Map<_, _>>(),
        "tt": without_empty(json!({
            "lang": project.lang.id(),
            "dir": shown(&project.dir),
            "outputs": of_tasks(project, |task| json!(task.outputs)),
            "optional": of_tasks(project, |task| json!(task.optional)),
            "modes": modes(project),
            "cwd": of_tasks(project, |task| json!(shown(&task.cwd))),
            "steps": of_tasks(project, |task| json!(task.steps)),
            "shared": of_tasks(project, |task| json!(task.shared)),
            "restores": restores(project),
            "native": of_tasks(project, |task| json!(task.native)),
            "uncached": of_tasks(project, |task| json!(task.uncached)),
            "secretSources": of_tasks(project, |task| if task.outputs.is_empty() { Value::Null } else { json!(project.secret_sources) }),
        })),
    })
}

/// A map from the task, without those that have nothing.
fn of_tasks(project: &Project, value: impl Fn(&crate::project::Task) -> Value) -> Value {
    without_empty(project.tasks.iter().map(|(name, task)| (name.clone(), value(task))).collect::<Map<_, _>>().into())
}

fn modes(project: &Project) -> Value {
    of_tasks(project, |task| json!(if task.mode == Mode::InPlace { "inplace" } else { "redirect" }))
}

fn restores(project: &Project) -> Value {
    let restore = |one: &Restore| {
        if one.globs.is_empty() { json!([one.slug, one.task]) } else { json!([one.slug, one.task, one.globs]) }
    };
    of_tasks(project, |task| task.restores.iter().map(restore).collect())
}

/// What the other parts of tt-cache need to know about the projects, and what `tt-cache gen` had to say.
fn manifest(repository: &Repository, projects: &[Project], packages: &Packages, facts: &Facts, findings: &Findings) -> Value {
    let slugs = |keys: &mut dyn Iterator<Item = &crate::project::Key>| -> BTreeSet<String> {
        keys.filter_map(|key| packages.get(key)).map(|project| project.slug.clone()).collect()
    };
    let entry = |project: &Project| {
        let dotnet = project.dotnet.as_ref();
        let of_solution = dotnet.filter(|dotnet| dotnet.is_solution());
        without_empty(json!({
            "lang": project.lang.id(),
            "dir": shown(&project.dir),
            "file": dotnet.map(|dotnet| &dotnet.file),
            "package": project.package(),
            "deps": slugs(&mut project.deps.iter()),
            "links": slugs(&mut project.links.values().flatten().map(|link| &link.project)),
            "tasks": project.tasks.keys().collect::<Vec<_>>(),
            "closure": graph::closure(project, projects).iter().map(|other| &other.slug).collect::<Vec<_>>(),
            "sharedInputs": project.shared_inputs,
            "excludes": project.excludes,
            "unread": project.unread,
            "inputs": project.inputs,
            "modes": modes(project),
            "uncached": of_tasks(project, |task| json!(task.uncached)),
            "outputs": of_tasks(project, |task| json!(task.outputs)),
            "restores": restores(project),
            "secretFiles": project.secret_files,
            "dirs": project.dirs.iter().map(|dir| shown(dir)).collect::<Vec<_>>(),
            "intermediates": of_solution.map(|dotnet| &dotnet.intermediates),
            "pathKeyed": of_solution.map(|_| true),
            "nuget": dotnet.map(|dotnet| &dotnet.nuget),
            "declared": dotnet.filter(|_| !project.dir.is_empty() || of_solution.is_some()).map(|dotnet| &dotnet.declared),
            "unresolvedInclude": dotnet.filter(|dotnet| dotnet.is_open).map(|_| true),
            "lockPaths": dotnet.map(|dotnet| &dotnet.lock_paths),
            "assemblies": dotnet.map(|dotnet| &dotnet.assemblies),
            "sourceSuffixes": dotnet.map(|dotnet| &dotnet.source_suffixes),
        }))
    };
    let watched = changes::watched(projects);
    let filters: BTreeMap<_, _> = facts.filters.iter().map(|(name, text)| (name, checksum(text))).collect();
    let once = |lines: &[String]| lines.iter().cloned().collect::<BTreeSet<_>>();
    without_empty(json!({
        "ttVersion": crate::version(),
        "turbo": TURBO,
        "projects": projects.iter().map(|project| (project.slug.clone(), entry(project))).collect::<Map<_, _>>(),
        "secretFiles": facts.secret_files,
        "publicEnv": facts.public_env,
        "solutionFilters": filters,
        "locks": {
            "pnpm": repository.javascript.as_ref().filter(|js| js.manager == PackageManager::Pnpm).and_then(|js| js.lockfile.as_ref()).map(|name| [name]),
            "uv": projects.iter().filter_map(|project| project.uv_lock.as_ref()).collect::<BTreeSet<_>>(),
            "nuget": repository.named("packages.lock.json").collect::<Vec<_>>(),
        },
        "js": repository.javascript,
        "langs": projects.iter().map(|project| project.lang.id()).collect::<BTreeSet<_>>(),
        "watched": watched,
        "graph": changes::sources(repository, &watched),
        "examined": findings.examined,
        "notes": once(&findings.notes),
        "suggestions": once(&findings.suggestions),
        "warnings": once(&findings.warnings),
    }))
}

pub fn checksum(text: &str) -> String {
    tt_cache_stage::hash::of_bytes(text.as_bytes()).to_string()
}

fn without_empty(value: Value) -> Value {
    let is_empty = |value: &Value| match value {
        Value::Null => true,
        Value::Array(values) => values.is_empty(),
        Value::Object(values) => values.is_empty(),
        _ => false,
    };
    match value {
        Value::Object(values) => values.into_iter().filter(|(_, value)| !is_empty(value)).collect::<Map<_, _>>().into(),
        other => other,
    }
}

pub fn pretty(value: &Value) -> String {
    format!("{value:#}\n")
}

/// Turborepo gives a task only the variables that it knows. These change what a build makes, so they are in its key.
fn variables(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::Rust => &[
            "RUSTFLAGS",
            "CARGO_ENCODED_RUSTFLAGS",
            "RUSTDOCFLAGS",
            "RUSTC_BOOTSTRAP",
            "RUSTC_WORKSPACE_WRAPPER",
            "RUSTUP_TOOLCHAIN",
            "CARGO_INCREMENTAL",
            "CARGO_BUILD_*",
            "CARGO_PROFILE_*",
            "CARGO_TARGET_*",
            "CARGO_CFG_*",
            "CARGO_ENCODED_*",
            "CFLAGS",
            "CXXFLAGS",
            "CPPFLAGS",
            "LDFLAGS",
            "CC",
            "CXX",
            "AR",
            "LD",
            "CC_*",
            "CXX_*",
            "PKG_CONFIG*",
            "SOURCE_DATE_EPOCH",
            "MACOSX_DEPLOYMENT_TARGET",
        ],
        Lang::Dotnet => &[
            "Configuration",
            "Platform",
            "TargetFramework*",
            "RuntimeIdentifier",
            "SelfContained",
            "Version*",
            "ContinuousIntegrationBuild",
            "Deterministic",
            "MSBUILD*",
            "DOTNET_*",
            "!DOTNET_ROOT",
            "!DOTNET_ROOT_*",
            "!DOTNET_CLI_HOME",
            "!DOTNET_NOLOGO",
            "!DOTNET_CLI_TELEMETRY_OPTOUT",
            "!DOTNET_SKIP_FIRST_TIME_EXPERIENCE",
            "!DOTNET_MULTILEVEL_LOOKUP",
            "!DOTNET_GENERATE_ASPNET_CERTIFICATE",
            "!DOTNET_CLI_UI_LANGUAGE",
            "!DOTNET_HOST_PATH",
            "SOURCE_DATE_EPOCH",
            "UseSharedCompilation",
            "UseRazorBuildServer",
        ],
        Lang::Python => &[
            "UV_PYTHON",
            "UV_PYTHON_PREFERENCE",
            "UV_PYTHON_DOWNLOADS",
            "UV_COMPILE_BYTECODE",
            "UV_NO_BINARY*",
            "UV_NO_BUILD*",
            "UV_CONSTRAINT",
            "UV_OVERRIDE",
            "UV_BUILD_CONSTRAINT",
            "PYTHONHASHSEED",
            "PYTHONOPTIMIZE",
            "PYTHONPATH",
            "SOURCE_DATE_EPOCH",
            "SETUPTOOLS_*",
            "HATCH_*",
            "CFLAGS",
            "CXXFLAGS",
            "LDFLAGS",
            "CC",
            "CXX",
        ],
        Lang::JavaScript => &[
            "NODE_ENV",
            "NODE_OPTIONS",
            "NODE_PATH",
            "BABEL_ENV",
            "PNPM_NODE_LINKER",
            "npm_config_node_linker",
            "YARN_NODE_LINKER",
            "TSC_*",
            "ESBUILD_*",
            "VITE_*",
            "VITEST_*",
            "SOURCE_DATE_EPOCH",
        ],
    }
}

/// These only say where things are, or are for tt-cache itself. A task gets them, and no key has them.
const PASSED_ON: [&str; 59] = [
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "LANG",
    "LANGUAGE",
    "LC_*",
    "TERM",
    "NO_COLOR",
    "FORCE_COLOR",
    "XDG_*",
    "CI",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTC_WRAPPER",
    "SCCACHE_*",
    "DOTNET_ROOT",
    "DOTNET_ROOT_*",
    "DOTNET_CLI_HOME",
    "DOTNET_NOLOGO",
    "DOTNET_CLI_TELEMETRY_OPTOUT",
    "DOTNET_SKIP_FIRST_TIME_EXPERIENCE",
    "DOTNET_MULTILEVEL_LOOKUP",
    "DOTNET_GENERATE_ASPNET_CERTIFICATE",
    "DOTNET_CLI_UI_LANGUAGE",
    "NUGET_*",
    "UV_CACHE_DIR",
    "UV_PYTHON_INSTALL_DIR",
    "UV_LINK_MODE",
    "UV_NO_PROGRESS",
    "UV_INDEX*",
    "UV_DEFAULT_INDEX",
    "UV_EXTRA_INDEX_URL",
    "PNPM_HOME",
    "npm_config_store_dir",
    "npm_config_cache",
    "npm_config_registry",
    "YARN_CACHE_FOLDER",
    "YARN_GLOBAL_FOLDER",
    "YARN_ENABLE_GLOBAL_CACHE",
    "BUN_INSTALL",
    "BUN_INSTALL_CACHE_DIR",
    "COREPACK_*",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "LD_LIBRARY_PATH",
    "TT_CACHE_*",
    // .NET for Android: what is installed there is in the state of the tools
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "AndroidSdkDirectory",
    "JAVA_HOME",
];

//! The keys cover the files that Git knows. So a run may write to the shared cache only when the checkout has nothing else, apart from what tt-cache and
//! the declared builds make.

use std::collections::HashMap;

use serde::Serialize;
use tt_cache_run::json;
use tt_cache_stage::Glob;

use crate::{
    Decisions,
    files::{is_below, join, write_json},
    installed,
    javascript::{JavaScript, MADE_BY_YARN, PackageManager},
    manifest::{Manifest, Project},
};

const SHOWN: usize = 10;
/// What a restore in the checkout leaves in `obj/`.
const OF_A_RESTORE: [&str; 5] = ["project.assets.json", "project.nuget.cache", "*.nuget.dgspec.json", "*.nuget.g.props", "*.nuget.g.targets"];

/// For the summary: `clean.json`.
#[derive(Serialize)]
struct Report<'a> {
    clean: bool,
    count: usize,
    paths: &'a [String],
    wanted: bool,
    writes: bool,
}

/// `list` is from [`list`].
pub fn check(decisions: &Decisions, list: Option<Vec<String>>) -> Result<bool, String> {
    let manifest = Manifest::read(&decisions.folder)?;
    let mut others = list.map(|list| without_expected(decisions, &manifest, list));
    let installed = installed::unchanged(decisions, others.as_deref().unwrap_or_default());
    installed::write_inputs(decisions, &manifest, &installed)?;
    if let Some(files) = &mut others {
        files.retain(|path| !installed.contains_key(path));
    }
    let (files, wanted) = (others.as_deref().unwrap_or_default(), decisions.is_writer());
    let clean = others.is_some() && files.is_empty();
    let paths = &files[..files.len().min(SHOWN)];
    write_json(decisions.state("clean.json"), &Report { clean, count: files.len(), paths, wanted, writes: wanted && clean })?;
    if clean {
        return Ok(true);
    }
    let more = if files.len() > SHOWN { " ..." } else { "" };
    let what = match others {
        None => "git could not list the tree".to_owned(),
        Some(_) => format!("{} untracked / git-ignored file(s) outside the declared outputs: {}{more}", files.len(), paths.join(", ")),
    };
    if wanted {
        decisions.say(&format!(
            "tt-cache: cache WRITES DISABLED for this run (reads stay on): the checkout is not clean: {what}. Keys only cover git-visible files, so only a \
             clean checkout may write the shared cache."
        ));
    } else {
        decisions.say(&format!(
            "tt-cache: warning: the checkout is not clean ({what}); a build that reads such a file may differ from what its key says. CI would not write \
             the cache from this tree."
        ));
    }
    Ok(!wanted)
}

/// Patterns of files that builds and installs of tt-cache make.
fn expected(decisions: &Decisions, manifest: &Manifest) -> Patterns {
    let mut patterns = Patterns::default();
    for project in manifest.projects.values() {
        project.outputs.values().flatten().filter(|output| !output.starts_with('!')).for_each(|output| patterns.add(output.clone()));
        for folder in project.folders().iter().filter(|_| project.is_dotnet()) {
            OF_A_RESTORE.iter().for_each(|name| patterns.add(join(folder, &format!("obj/{name}"))));
        }
    }
    if manifest.js.as_ref().is_some_and(|js| js.manager == PackageManager::Yarn) {
        MADE_BY_YARN.iter().for_each(|made| patterns.add((*made).to_owned()));
    }
    if let Some(hooks) = hooks_folder(decisions) {
        patterns.add(format!("{hooks}/**"));
    }
    if !decisions.is_writer() {
        // a developer keeps these on purpose
        let kept = json(&decisions.state("dev.json"));
        let kept =
            manifest.projects.iter().filter(|(name, _)| !kept[name.as_str()].is_null()).flat_map(|(_, Project { intermediates, .. })| intermediates);
        kept.for_each(|folder| patterns.add(format!("{folder}/**")));
    }
    patterns
}

/// The patterns by their folder, so that a path is compared only with those of the folders above it: a solution has hundreds, and thousands of files.
#[derive(Default)]
struct Patterns(HashMap<String, Vec<Glob>>);

impl Patterns {
    fn add(&mut self, pattern: String) {
        let glob = Glob::from(pattern);
        self.0.entry(glob.folder.clone()).or_default().push(glob);
    }

    fn matches(&self, path: &str) -> bool {
        let above = path.match_indices('/').map(|(at, _)| &path[..at]);
        [""].into_iter().chain(above).filter_map(|folder| self.0.get(folder)).flatten().any(|glob| glob.matches(path))
    }
}

/// The files that Git does not track, also ignored ones, apart from the expected. `None` when Git cannot tell.
pub fn other_files(decisions: &Decisions, manifest: &Manifest) -> Option<Vec<String>> {
    Some(without_expected(decisions, manifest, list(decisions)?))
}

/// The files that Git does not track, also ignored ones, without the packages and the files of tt-cache. `None` when Git cannot tell.
pub fn list(decisions: &Decisions) -> Option<Vec<String>> {
    let not_ours = [".", ":(exclude).turboturbo", ":(exclude,glob)**/node_modules/**", ":(exclude,glob)**/.turbo/**"];
    let args = ["status", "--porcelain=v1", "-z", "--ignored=traditional", "--untracked-files=all", "--"];
    let list = decisions.git(&[&args[..], &not_ours].concat())?;
    // these paths start at the root of the repository, which can be above this checkout
    let above = decisions.git(&["rev-parse", "--show-prefix"])?;
    let above = above.trim_end_matches('\n');
    let paths = list.split('\0').filter_map(|entry| entry.strip_prefix("?? ").or(entry.strip_prefix("!! ")));
    Some(paths.map(|path| path.strip_prefix(above).unwrap_or(path).to_owned()).collect())
}

fn without_expected(decisions: &Decisions, manifest: &Manifest, mut files: Vec<String>) -> Vec<String> {
    let expected = expected(decisions, manifest);
    files.retain(|path| !expected.matches(path));
    // a package manager takes half a second to say where its store is, and most checkouts have nothing left that can be in one
    if manifest.projects.values().any(|project| project.lang == "js")
        && let Some(js) = manifest.js.as_ref().filter(|js| files.iter().any(|path| can_be_in_store(js.manager, path)))
        && let Some(store) = package_store(decisions, js)
    {
        files.retain(|path| !is_below(path, &store));
    }
    files.sort_unstable();
    files
}

/// The folder of Git's hooks, when it is in the checkout: husky and others write it in every install. No build reads it.
fn hooks_folder(decisions: &Decisions) -> Option<String> {
    let hooks = decisions.git(&["config", "core.hooksPath"])?;
    let (hooks, above) = (hooks.trim(), decisions.git(&["rev-parse", "--show-prefix"])?);
    let root = decisions.root().canonicalize().ok()?;
    // a relative one starts at the root of the repository
    let inside = if hooks.starts_with('/') {
        hooks.strip_prefix(root.to_str()?)?.strip_prefix('/')?.to_owned()
    } else {
        join("", hooks).strip_prefix(above.trim_end_matches('\n'))?.to_owned()
    };
    Some(join("", &inside)).filter(|path| !path.is_empty() && !path.starts_with(".."))
}

/// The store of pnpm is in a folder for its version, such as `v10`.
fn can_be_in_store(manager: PackageManager, path: &str) -> bool {
    let is_version = |name: &str| name.strip_prefix('v').is_some_and(|number| !number.is_empty() && number.bytes().all(|c| c.is_ascii_digit()));
    manager != PackageManager::Pnpm || path.rsplit_once('/').is_some_and(|(folder, _)| folder.split('/').any(is_version))
}

/// Where the package manager keeps its downloads, when a setting puts that into the checkout.
fn package_store(decisions: &Decisions, js: &JavaScript) -> Option<String> {
    let mut question = decisions.vars.command(js.manager.name(), decisions.root()).into_std();
    let output = question.args(js.store(decisions.root())).output().ok()?;
    let path = String::from_utf8(output.stdout).ok().filter(|_| output.status.success())?;
    // before the first install it does not exist
    let store = path.lines().last()?.trim();
    let root = decisions.root().canonicalize().ok()?;
    let inside = [root.as_path(), decisions.root()].into_iter().find_map(|root| store.strip_prefix(root.to_str()?)?.strip_prefix('/'))?;
    Some(join("", inside)).filter(|path| !path.is_empty() && !path.starts_with(".."))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

    fn may_write(sample: &mut Sample) -> bool {
        sample.decisions.vars.set("TT_CACHE_WRITE", "1");
        let may_write = sample.decisions.may_write().unwrap();
        sample.decisions.vars.unset("TT_CACHE_WRITE");
        assert!(sample.decisions.may_write().unwrap(), "only a warning");
        may_write
    }

    #[test]
    fn a_file_that_git_does_not_track() {
        let mut sample = Sample::new(json!({ "a": { "dir": "src", "outputs": { "build": ["src/bin/Release/**", "!src/bin/Release/x"] } } }));
        for ours in ["src/bin/Release/net10.0/a.dll", "src/node_modules/x/i.js", "src/.turbo/x"] {
            sample.write(ours, "");
        }
        assert!(may_write(&mut sample));
        for path in ["src/new.cs", "src/dist/gen.js", "bin/Release/a.dll"] {
            sample.write(path, "");
            assert!(!may_write(&mut sample), "{path}");
            assert_eq!(sample.state("clean.json"), json!({ "clean": false, "count": 1, "paths": [path], "wanted": false, "writes": false }));
            fs::remove_file(sample.dir.path().join(path)).unwrap();
        }
        fs::remove_dir_all(sample.dir.path().join(".git")).unwrap();
        assert!(!may_write(&mut sample), "Git cannot tell");
    }

    #[test]
    fn the_hooks_of_git() {
        let mut sample = Sample::new(json!({}));
        sample.write(".husky/_/pre-commit", "");
        assert!(!may_write(&mut sample));
        for folder in [".husky/_", "./.husky/_/", &format!("{}/.husky/_", sample.dir.path().canonicalize().unwrap().display())] {
            sample.git(&["config", "core.hooksPath", folder]);
            assert!(may_write(&mut sample), "{folder}");
        }
        for folder in [".", "..", "/elsewhere"] {
            sample.git(&["config", "core.hooksPath", folder]);
            assert!(!may_write(&mut sample), "{folder}");
        }
    }

    #[test]
    fn a_checkout_below_the_root_of_the_repository() {
        let sample = Sample::new(json!({}));
        let app =
            Sample { decisions: Decisions::of(&sample.dir.path().join("app"), sample.decisions.vars.clone()), dir: tempfile::tempdir().unwrap() };
        sample.write("app/.turboturbo/manifest.json", &json!({ "projects": { "a": { "outputs": { "build": ["dist/**"] } } } }).to_string());
        sample.write("app/dist/a.js", "");
        sample.write("beside.js", "");
        assert_eq!(app.decisions.may_write(), Ok(true));
        assert_eq!(app.state("clean.json")["clean"], true);
        sample.write("app/src/new.js", "");
        app.decisions.may_write().unwrap();
        assert_eq!(app.state("clean.json")["paths"], json!(["src/new.js"]));
    }

    #[test]
    fn patterns_by_their_folder() {
        let mut patterns = Patterns::default();
        for pattern in ["src/a/bin/**", "src/a/obj/x.json", "**/dist/**", "x/*/out/**", "top.txt", "a/**/b.c"] {
            patterns.add(pattern.to_owned());
        }
        for path in ["src/a/bin/x/a.dll", "src/a/obj/x.json", "q/dist/z.js", "dist/a", "x/y/out/f", "top.txt", "a/b.c", "a/q/r/b.c"] {
            assert!(patterns.matches(path), "{path}");
        }
        for path in ["src/a/obj/y.json", "src/b/bin/a.dll", "x/out/f", "top.txtx", "sub/top.txt", "src/a/bin"] {
            assert!(!patterns.matches(path), "{path}");
        }
    }

    #[test]
    fn what_a_restore_leaves() {
        let mut sample = Sample::new(json!({ "all": { "lang": "dotnet", "dirs": ["A", "."], "intermediates": ["A/obj/Release"] } }));
        for path in ["A/obj/project.assets.json", "A/obj/A.csproj.nuget.g.props", "obj/project.nuget.cache"] {
            sample.write(path, "");
        }
        assert!(may_write(&mut sample));
        sample.write("A/obj/Release/A.cs", "");
        assert!(!may_write(&mut sample));
        assert_eq!(sample.state("clean.json")["count"], 1);
        sample.write_state("dev.json", &json!({ "all": { "stamped": false } }).to_string());
        assert!(!may_write(&mut sample), "a writer needs clean outputs");
        assert_eq!(sample.state("clean.json")["clean"], true, "a developer does not");
    }

    #[test]
    fn a_pnpm_store_in_the_checkout() {
        let mut sample = Sample::new(json!({ "web": { "lang": "js" } }));
        set_manager(&sample, "pnpm");
        let tools = tempfile::tempdir().unwrap();
        let (pnpm, store) = (tools.path().join("pnpm"), sample.dir.path().join(".pnpm-store/v10"));
        fs::write(&pnpm, format!("#!/bin/sh\necho a warning\necho '{}'\n", store.display())).unwrap();
        fs::set_permissions(&pnpm, fs::Permissions::from_mode(0o755)).unwrap();
        let path = format!("{}:{}", tools.path().display(), sample.decisions.vars.get("PATH").unwrap());
        sample.decisions.vars.set("PATH", path);
        sample.write(".pnpm-store/v10/files/00/a", "");
        assert!(may_write(&mut sample));
        sample.write(".pnpm-store/other", "");
        assert!(!may_write(&mut sample));
        fs::remove_file(sample.dir.path().join(".pnpm-store/other")).unwrap();
        fs::remove_dir_all(sample.dir.path().join(".pnpm-store/v10")).unwrap();
        fs::write(&pnpm, format!("#!/bin/sh\ntouch {}/asked\n", tools.path().display())).unwrap();
        for path in ["a.tsbuildinfo", "src/v1", "vx/a", "v/a"] {
            sample.write(path, "");
        }
        assert!(!may_write(&mut sample) && !tools.path().join("asked").exists(), "no store is there");
    }

    fn set_manager(sample: &Sample, manager: &str) {
        let mut manifest = sample.decisions.folder.manifest();
        manifest["js"] = json!({ "manager": manager });
        sample.write(".turboturbo/manifest.json", &manifest.to_string());
    }

    #[test]
    fn what_an_install_of_yarn_leaves() {
        let mut sample = Sample::new(json!({ "web": { "lang": "js" } }));
        for path in [".pnp.cjs", ".yarn/install-state.gz", ".yarn/unplugged/x/a.js"] {
            sample.write(path, "");
        }
        assert!(!may_write(&mut sample));
        set_manager(&sample, "yarn");
        assert!(may_write(&mut sample));
        sample.write(".yarn/other", "");
        assert!(!may_write(&mut sample));
    }
}

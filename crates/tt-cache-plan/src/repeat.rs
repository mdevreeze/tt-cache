//! `npm ci` removes all packages and installs them again, also when nothing changed. On the machine of a developer that would be in every run. So a run leaves it out
//! when the packages are still those of the last one.

use std::{fs, path::Path};

use tt_cache_stage::hash;

use crate::{
    Decisions,
    files::{join, remove},
    javascript::JavaScript,
    manifest::Manifest,
    spare,
};

const STAMP: &str = "npm-installed";
/// npm writes here what it installed, and any later install changes it.
const INSTALLED: &str = "node_modules/.package-lock.json";

/// Whether the last install of a run can stay. Not when the repository has an install script: what that reads is not known.
pub fn is_current(decisions: &Decisions) -> bool {
    let stamp = fs::read_to_string(decisions.state(STAMP)).ok();
    stamp.is_some() && stamp == checksum(decisions)
}

/// Before an install: one that fails leaves nothing to keep.
pub fn forget(decisions: &Decisions) -> Result<(), String> {
    remove(&decisions.state(STAMP))
}

pub fn remember(decisions: &Decisions) -> Result<(), String> {
    let Some(checksum) = checksum(decisions) else {
        return Ok(());
    };
    let file = decisions.state(STAMP);
    fs::write(&file, checksum).map_err(|e| format!("cannot write {}: {e}", file.display()))
}

fn checksum(decisions: &Decisions) -> Option<String> {
    let (root, manifest) = (decisions.root(), Manifest::read(&decisions.folder).ok()?);
    let projects = manifest.projects.values().filter(|project| project.lang == "js").map(|project| project.dir.as_str());
    let folders: Vec<_> = projects.chain([""]).collect();
    if folders.iter().any(|folder| spare::install_script(decisions, folder).is_some()) {
        return None;
    }
    let JavaScript { lockfile: Some(lockfile), .. } = manifest.js? else {
        return None;
    };
    let packages = folders.iter().map(|folder| join(folder, "package.json"));
    let paths = [lockfile, INSTALLED.to_owned(), ".npmrc".to_owned()].into_iter().chain(packages);
    let lines: Option<Vec<_>> = paths.map(|path| Some(format!("{path} {}", digest(&root.join(&path))?))).collect();
    Some(hash::of_bytes(lines?.join("\n").as_bytes()).to_string())
}

/// `None` when it cannot be read. One that is missing is fine, except for what npm installed.
fn digest(file: &Path) -> Option<String> {
    if !file.exists() && !file.ends_with(INSTALLED) {
        return Some("none".to_owned());
    }
    Some(hash::of(&mut fs::File::open(file).ok()?).ok()?.to_string())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

    #[test]
    fn until_something_changes() {
        let sample = Sample::new(json!({ "a": { "lang": "js", "dir": "a" } }));
        let mut manifest = sample.decisions.folder.manifest();
        manifest["js"] = json!({ "manager": "npm", "lockfile": "package-lock.json" });
        sample.write(".turboturbo/manifest.json", &manifest.to_string());
        let files = [("package-lock.json", "1"), ("package.json", "{}"), ("a/package.json", "{}"), (INSTALLED, "1")];
        files.iter().for_each(|(path, text)| sample.write(path, text));
        sample.write_state("created.json", "{}");
        let decisions = &sample.decisions;
        assert!(!is_current(decisions), "never installed");
        for path in ["package-lock.json", "a/package.json", INSTALLED, ".npmrc"] {
            remember(decisions).unwrap();
            assert!(is_current(decisions));
            sample.write(path, "{ }");
            assert!(!is_current(decisions), "{path}");
        }
        remember(decisions).unwrap();
        fs::remove_dir_all(sample.dir.path().join("node_modules")).unwrap();
        assert!(!is_current(decisions), "somebody removed the packages");
        sample.write(INSTALLED, "1");
        sample.write("a/package.json", r#"{ "scripts": { "postinstall": "patch-package" } }"#);
        remember(decisions).unwrap();
        assert!(!is_current(decisions), "it reads files that nobody knows");
        sample.write("a/package.json", "{}");
        remember(decisions).unwrap();
        forget(decisions).unwrap();
        assert!(!is_current(decisions));
    }
}

//! Files that the install scripts of the repository make, such as those of a code generator. They come from an install in a clean checkout, not from
//! somebody's machine, so they do not keep a run from writing. But a build can read them. So their checksums go to `state/installed/<project>.json`, an input
//! of every task: for the project that they are in, or for every project.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use serde::{Deserialize, Serialize};
use tt_cache_run::json;
use tt_cache_stage::hash;

use crate::{
    Decisions, clean,
    files::{is_below, remove, write_json},
    manifest::Manifest,
    secrets, unread,
};

/// By path, with a checksum.
pub type Files = BTreeMap<String, String>;

const MADE: &str = "installed.json";
const INSTALLING: &str = "installing.json";

/// What Git did not know before the install.
#[derive(Default, Serialize, Deserialize)]
struct Before {
    files: BTreeSet<String>,
    /// Those that an earlier install made, and that nobody changed since.
    made: BTreeSet<String>,
}

pub fn before_install(decisions: &Decisions) -> Result<(), String> {
    let manifest = Manifest::read(&decisions.folder)?;
    remove(&decisions.state(INSTALLING))?;
    // without this note, everything new makes the checkout unclean
    let Some(files) = clean::other_files(decisions, &manifest) else { return Ok(()) };
    let made = unchanged(decisions, &files).into_keys().collect();
    write_json(decisions.state(INSTALLING), &Before { files: files.into_iter().collect(), made })
}

pub fn after_install(decisions: &Decisions) -> Result<(), String> {
    let manifest = Manifest::read(&decisions.folder)?;
    let note = fs::read(decisions.state(INSTALLING)).ok().and_then(|text| serde_json::from_slice::<Before>(&text).ok());
    let now = note.as_ref().and_then(|_| clean::other_files(decisions, &manifest)).unwrap_or_default();
    let before = note.unwrap_or_default();
    // no key may have the checksum of a secret
    let is_secret = |path: &str| secrets::is_secret(decisions.root(), path) || secrets::has_secret(decisions.root(), path);
    let made = now.into_iter().filter(|path| (!before.files.contains(path) || before.made.contains(path)) && !is_secret(path));
    let made: Files = made.filter_map(|path| Some((path.clone(), digest(decisions, &path)?))).collect();
    write_json(decisions.state(MADE), &made)?;
    remove(&decisions.state(INSTALLING))
}

/// The files of these that an install script made, when they are still the same.
pub fn unchanged(decisions: &Decisions, files: &[String]) -> Files {
    let made: Files = serde_json::from_value(json(&decisions.state(MADE))).unwrap_or_default();
    let files: BTreeSet<_> = files.iter().collect();
    made.into_iter().filter(|(path, known)| files.contains(path) && digest(decisions, path).as_ref() == Some(known)).collect()
}

fn digest(decisions: &Decisions, path: &str) -> Option<String> {
    let path = decisions.root().join(path);
    match fs::read_link(&path) {
        Ok(target) => Some(format!("link {}", target.display())),
        Err(_) => Some(hash::of(&mut fs::File::open(path).ok()?).ok()?.to_string()),
    }
}

/// Puts them into the keys. A file belongs to the projects with the deepest folder around it.
pub fn write_inputs(decisions: &Decisions, manifest: &Manifest, files: &Files) -> Result<(), String> {
    let mut inputs: BTreeMap<&str, BTreeMap<&str, &str>> = BTreeMap::new();
    // as for the files of Git: no build reads these, or the state of `unread` has them
    let folders = || manifest.projects.values().flat_map(|project| project.folders()).map(String::as_str);
    for (path, digest) in files.iter().filter(|(path, _)| !unread::is_setting(path, folders())) {
        let depth = |folders: &[String]| {
            folders.iter().filter(|folder| is_below(path, folder)).map(|folder| if folder == "." { 0 } else { folder.len() }).max()
        };
        let depths: Vec<_> = manifest.projects.iter().map(|(name, project)| (name, depth(project.folders()))).collect();
        let deepest = depths.iter().map(|(_, depth)| *depth).max().flatten();
        for (name, _) in depths.iter().filter(|(_, depth)| *depth == deepest) {
            inputs.entry(name).or_default().insert(path, digest);
        }
    }
    let folder = decisions.folder.path().join("state/installed");
    for (name, files) in &inputs {
        write_json(folder.join(format!("{name}.json")), files)?;
    }
    for file in fs::read_dir(folder).into_iter().flatten().flatten() {
        if !file.path().file_stem().and_then(|name| name.to_str()).is_some_and(|name| inputs.contains_key(name)) {
            remove(&file.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::tests::Sample;

    fn sample() -> Sample {
        let mut sample = Sample::new(json!({ "all": { "dir": "." }, "a": { "dir": "a" }, "inner": { "dir": "a/inner" } }));
        sample.decisions.vars.set("TT_CACHE_WRITE", "1");
        sample
    }

    fn install(sample: &Sample, files: &[(&str, &str)]) -> bool {
        before_install(&sample.decisions).unwrap();
        files.iter().for_each(|(path, text)| sample.write(path, text));
        after_install(&sample.decisions).unwrap();
        sample.decisions.may_write().unwrap()
    }

    fn input(sample: &Sample, project: &str) -> Value {
        let files = json(&sample.dir.path().join(format!(".turboturbo/state/installed/{project}.json")));
        files.as_object().map_or(Value::Null, |files| files.keys().cloned().collect())
    }

    #[test]
    fn files_of_an_install_script_are_in_the_key() {
        let sample = sample();
        assert!(install(&sample, &[("a/dist/gen.js", "1"), ("a/inner/new.js", "1"), ("top.js", "1")]));
        let inputs = ["all", "a", "inner"].map(|project| input(&sample, project));
        assert_eq!(inputs, [json!(["top.js"]), json!(["a/dist/gen.js"]), json!(["a/inner/new.js"])]);
        let text = || sample.dir.path().join(".turboturbo/state/installed/a.json");
        let first = fs::read(text()).unwrap();
        assert!(install(&sample, &[("a/dist/gen.js", "2")]), "the next run, where the script writes something else");
        assert_ne!(fs::read(text()).unwrap(), first);
        sample.write("a/dist/gen.js", "edited");
        assert!(!sample.decisions.may_write().unwrap());
        assert_eq!((input(&sample, "a"), input(&sample, "all")), (Value::Null, json!(["top.js"])));
    }

    #[test]
    fn settings_of_other_tools_are_in_no_key() {
        let sample = sample();
        assert!(install(&sample, &[(".agents/skills/x/SKILL.md", "1"), ("a/.claude/skills/x.md", "1"), ("a/claude/x.js", "1")]));
        assert_eq!(["all", "a"].map(|project| input(&sample, project)), [Value::Null, json!(["a/claude/x.js"])]);
    }

    #[test]
    fn a_file_in_no_project_counts_for_all() {
        let mut sample = Sample::new(json!({ "a": { "dir": "a" }, "b": { "dir": "b" } }));
        sample.decisions.vars.set("TT_CACHE_WRITE", "1");
        assert!(install(&sample, &[("top.js", "1")]));
        assert_eq!([input(&sample, "a"), input(&sample, "b")], [json!(["top.js"]), json!(["top.js"])]);
    }

    #[test]
    fn other_files_still_keep_a_run_from_writing() {
        let sample = sample();
        sample.write("a/dist/mine.js", "x");
        assert!(!install(&sample, &[("a/dist/mine.js", "changed by the install")]));
        fs::remove_file(sample.dir.path().join("a/dist/mine.js")).unwrap();
        assert!(!install(&sample, &[("a/.env", "A=1")]), "it can hold a secret");
        assert_eq!(input(&sample, "a"), Value::Null);
    }
}

//! Which inputs changed after the run started. Turborepo makes the keys before the first task, and stores a result under its key whatever happened in between.
//! So after an edit during a build, the key of the old sources would give the output of the new ones.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use tt_cache_run::json;

use crate::{
    Checkout,
    checkout::Task,
    error::{Error, Result, stop},
    git, hash, parallel,
};

/// The start of the reason for such a refusal. It says nothing about the next run with these inputs.
pub const CHANGED: &str = "an input changed after the run started";

/// See `Folder::start_run`.
const STATE: &str = "sources.json";
/// How the generator writes the checkout in `turbo.json`.
const CHECKOUT: &str = "$TURBO_ROOT$/../";
const NAMED: &str = "$TURBO_ROOT$/state/named/";
const NOT_OURS: [&str; 2] = [":(exclude).turboturbo", ":(exclude,glob)**/node_modules/**"];
/// Above this, the size and the time of a file stand for its content.
const LARGE: u64 = 16 << 20;
const SHOWN: usize = 5;

/// The sources just before Turborepo looks at them.
#[derive(Default, Serialize, Deserialize)]
struct Sources {
    /// `None` when Git could not tell.
    commit: Option<String>,
    /// The files that differ from the commit, and the new ones. `None` is a file that is gone.
    others: BTreeMap<String, Option<String>>,
}

/// Before every call of Turborepo that runs tasks, where somebody can edit the checkout meanwhile. Without this, [`check`] refuses nothing.
pub fn note_sources(checkout: &Checkout) -> Result<()> {
    let sources = Sources::now(checkout).unwrap_or_default();
    let text = serde_json::to_vec(&sources).map_err(io::Error::from)?;
    Ok(checkout.local("state")?.replace(STATE, &text)?)
}

impl Sources {
    fn now(checkout: &Checkout) -> Result<Self> {
        let commit = git::commit(checkout)?;
        let mut paths = git::changed_since(checkout, &commit, &NOT_OURS)?;
        paths.extend(git::list(checkout, &[&["-o", "--exclude-standard", "--"][..], &NOT_OURS].concat())?);
        let paths: Vec<_> = paths.into_iter().collect();
        let contents = parallel::each(&paths, |path| Ok::<_, Error>(content(checkout, path)))?;
        Ok(Self { commit: Some(commit), others: paths.into_iter().zip(contents).collect() })
    }
}

fn content(checkout: &Checkout, path: &str) -> Option<String> {
    let path = checkout.root().join(path);
    let meta = fs::symlink_metadata(&path).ok()?;
    Some(if meta.is_symlink() {
        format!("link {}", hash::of_bytes(fs::read_link(&path).ok()?.as_os_str().as_bytes()))
    } else if !meta.is_file() {
        "no file".to_owned()
    } else if meta.len() > LARGE {
        format!("{} {}.{}", meta.len(), meta.mtime(), meta.mtime_nsec())
    } else {
        hash::of(&mut fs::File::open(&path).ok()?).ok()?.to_string()
    })
}

/// Refuses the result of a task when one of its inputs is not what it was. A new file does not count: tasks write some themselves, and Git does not know whose
/// they are. Neither does a file that is as it was again.
pub fn check(checkout: &Checkout, task: &Task) -> Result<()> {
    let file = checkout.state(STATE);
    if !file.is_file() {
        return Ok(());
    }
    let sources: Sources = serde_json::from_value(json(&file)).unwrap_or_default();
    let Some(commit) = &sources.commit else { stop!(Refused, "Git cannot tell whether its inputs changed during the run") };
    let inputs = Inputs::of(checkout, task)?;
    let folders = inputs.folders();
    let mut paths = git::changed_since(checkout, commit, &folders.iter().map(String::as_str).chain(NOT_OURS).collect::<Vec<_>>())?;
    paths.extend(sources.others.keys().cloned());
    if paths.is_empty() {
        return Ok(());
    }
    let is_input = inputs.matcher()?;
    let is_changed = |path: &String| is_input(path) && sources.others.get(path).is_none_or(|before| *before != content(checkout, path));
    let changed: Vec<_> = paths.into_iter().filter(is_changed).collect();
    if changed.is_empty() {
        return Ok(());
    }
    let more = if changed.len() > SHOWN { format!(" and {} more", changed.len() - SHOWN) } else { String::new() };
    stop!(Refused, "{CHANGED}, so the result may not belong to its key: {}{more}", changed[..changed.len().min(SHOWN)].join(", "))
}

/// The files of the checkout in the key of a task.
struct Inputs {
    with: Vec<String>,
    without: Vec<String>,
    /// Documentation that the code can read. The patterns leave it out, and a file of state has it.
    named: BTreeSet<String>,
}

impl Inputs {
    fn of(checkout: &Checkout, task: &Task) -> Result<Self> {
        let tasks = json(&checkout.folder.path().join("turbo.json"))["tasks"].take();
        let Some(patterns) = tasks[task.id()]["inputs"].as_array() else { stop!(Fatal, "{task} has no inputs in turbo.json") };
        let mut inputs = Self { with: Vec::new(), without: Vec::new(), named: BTreeSet::new() };
        for pattern in patterns.iter().filter_map(|pattern| pattern.as_str()) {
            if let Some(name) = pattern.strip_prefix(NAMED) {
                let state = json(&checkout.folder.path().join("state/named").join(name));
                inputs.named.extend(state.as_object().into_iter().flatten().map(|(path, _)| path.clone()));
            } else if let Some(pattern) = pattern.strip_prefix('!') {
                inputs.without.extend(pattern.strip_prefix(CHECKOUT).map(str::to_owned));
            } else {
                inputs.with.extend(pattern.strip_prefix(CHECKOUT).map(str::to_owned));
            }
        }
        Ok(inputs)
    }

    /// Where Git has to look. Nothing is everywhere.
    fn folders(&self) -> BTreeSet<String> {
        let start = |pattern: &String| {
            let names: Vec<_> = pattern.split('/').take_while(|name| !name.contains(['*', '?', '[', '{', '\\'])).collect();
            names.join("/")
        };
        let folders: BTreeSet<_> = self.with.iter().map(start).chain(self.named.iter().cloned()).collect();
        if folders.contains("") { BTreeSet::new() } else { folders.into_iter().map(|folder| format!(":(literal){folder}")).collect() }
    }

    fn matcher(&self) -> Result<impl Fn(&str) -> bool> {
        let (with, without) = (set(&self.with)?, set(&self.without)?);
        Ok(move |path: &str| self.named.contains(path) || (with.is_match(path) && !without.is_match(path)))
    }
}

fn set(patterns: &[String]) -> Result<GlobSet> {
    let bad = |error: globset::Error| Error::Fatal(format!("an input in turbo.json: {error}"));
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(GlobBuilder::new(pattern).literal_separator(true).build().map_err(bad)?);
    }
    set.build().map_err(bad)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checkout::tests::{Sample, task};

    /// A checkout with a commit, an edit that is not committed and a new file, at the start of a run.
    fn sample() -> Sample {
        let sample = Sample::new();
        for path in ["a/x.js", "a/y.js", "a/gen/x.js", "a/.env.local", "a/README.md", "a/NOTES.md", "b/x.js", "l/x.js", "a/[id].js"] {
            sample.write(path, "1");
        }
        sample.git(&["add", "-A"]);
        commit(&sample);
        sample.write("a/y.js", "edited");
        sample.write("a/new.js", "1");
        let inputs = ["a/**", "l/x.js", "!a/**/{.env.[!e]*,.env.[e][!x]*}", "!a/*.md", "!a/gen/**"];
        let inputs = inputs.map(|input| input.strip_prefix('!').map_or(format!("{CHECKOUT}{input}"), |input| format!("!{CHECKOUT}{input}")));
        let inputs: Vec<_> = inputs.into_iter().chain(["package.json".to_owned(), format!("{NAMED}a.json")]).collect();
        sample.write(".turboturbo/turbo.json", &json!({ "tasks": { "@tt-cache/a#build": { "inputs": inputs } } }).to_string());
        sample.write(".turboturbo/state/named/a.json", r#"{"a/README.md": "checksum"}"#);
        note_sources(&sample.checkout).unwrap();
        sample
    }

    fn commit(sample: &Sample) {
        sample.git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-qam", "x"]);
    }

    fn found(sample: &Sample) -> String {
        match check(&sample.checkout, &task("a#build")) {
            Ok(()) => String::new(),
            Err(Error::Refused(why)) => why.rsplit(": ").next().unwrap().to_owned(),
            Err(error) => panic!("{error}"),
        }
    }

    #[test]
    fn an_edit_during_the_run() {
        for path in ["a/x.js", "a/y.js", "a/new.js", "a/README.md", "l/x.js", "a/[id].js"] {
            let sample = sample();
            assert_eq!(found(&sample), "");
            sample.write(path, "2");
            assert_eq!(found(&sample), path);
            fs::remove_file(sample.path(path)).unwrap();
            assert_eq!(found(&sample), path, "removed");
        }
    }

    #[test]
    fn files_that_are_no_inputs() {
        let sample = sample();
        for path in ["a/gen/x.js", "a/.env.local", "a/NOTES.md", "b/x.js", "a/written-by-the-build.js", "dist/x.js"] {
            sample.write(path, "2");
        }
        assert_eq!(found(&sample), "");
    }

    #[test]
    fn the_same_content_again() {
        let sample = sample();
        for (path, text) in [("a/x.js", "1"), ("a/y.js", "edited"), ("a/new.js", "1")] {
            sample.write(path, "2");
            sample.write(path, text);
        }
        assert_eq!(found(&sample), "");
    }

    #[test]
    fn a_commit_during_the_run_changes_no_file() {
        let sample = sample();
        sample.git(&["add", "-A"]);
        commit(&sample);
        assert_eq!(found(&sample), "");
        sample.write("a/x.js", "2");
        commit(&sample);
        assert_eq!(found(&sample), "a/x.js", "clean for Git, but not what it was");
        sample.git(&["checkout", "-q", "HEAD~2"]);
        assert_eq!(found(&sample), "a/new.js, a/y.js", "another commit");
    }

    #[test]
    fn without_a_commit_or_git() {
        let sample = Sample::new();
        sample.write("a/x.js", "1");
        sample.write(".turboturbo/turbo.json", &json!({ "tasks": { "@tt-cache/a#build": { "inputs": [format!("{CHECKOUT}**")] } } }).to_string());
        assert_eq!(found(&sample), "", "not in a run");
        sample.git(&["add", "-A"]);
        note_sources(&sample.checkout).unwrap();
        assert_eq!(found(&sample), "");
        sample.write("a/x.js", "2");
        assert_eq!(found(&sample), "a/x.js");
        fs::remove_dir_all(sample.path(".git")).unwrap();
        note_sources(&sample.checkout).unwrap();
        assert!(found(&sample).contains("Git cannot tell"));
    }
}

//! Which files of the checkout are in the key of a task, from the generated `turbo.json`.

use std::collections::{BTreeMap, BTreeSet};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde_json::Value;
use tt_cache_run::json;

use crate::{
    Checkout,
    checkout::Task,
    error::{Error, Result, stop},
};

/// How the generator writes the checkout in `turbo.json`.
pub const CHECKOUT: &str = "$TURBO_ROOT$/../";
pub const NAMED: &str = "$TURBO_ROOT$/state/named/";
/// The rest of a pattern matches letters in any case.
pub const ANY_CASE: &str = "(?i)";
const PACKAGE: &str = "@tt-cache/";

/// The keys of all tasks.
pub struct Keys<'a> {
    checkout: &'a Checkout,
    tasks: Value,
}

impl<'a> Keys<'a> {
    pub fn of(checkout: &'a Checkout) -> Self {
        Self { checkout, tasks: json(&checkout.folder.path().join("turbo.json"))["tasks"].take() }
    }

    /// The files in the key of a task itself.
    pub fn inputs(&self, task: &Task) -> Result<Inputs> {
        let Some(patterns) = self.tasks[task.id()]["inputs"].as_array() else { stop!(Fatal, "{task} has no inputs in turbo.json") };
        let mut inputs = Inputs::default();
        for pattern in patterns.iter().filter_map(|pattern| pattern.as_str()) {
            if let Some(name) = pattern.strip_prefix(NAMED) {
                let state = json(&self.checkout.folder.path().join("state/named").join(name));
                inputs.named.extend(state.as_object().into_iter().flatten().map(|(path, _)| path.clone()));
            } else if let Some(pattern) = pattern.strip_prefix('!') {
                inputs.without.extend(pattern.strip_prefix(CHECKOUT).map(str::to_owned));
            } else {
                inputs.with.extend(pattern.strip_prefix(CHECKOUT).map(str::to_owned));
            }
        }
        Ok(inputs)
    }

    /// Whether a change in a file changes the key of a task. A key has the keys of the tasks that run before it.
    pub fn covers(&self, task: &Task) -> Result<impl Fn(&str) -> bool + use<>> {
        let (mut named, mut sets) = (BTreeSet::new(), BTreeMap::new());
        for task in self.with_earlier(task) {
            if self.tasks[task.id()].is_object() {
                let inputs = self.inputs(&task)?;
                named.extend(inputs.named);
                // most tasks of a project have the same ones
                sets.insert((inputs.with, inputs.without), ());
            }
        }
        let sets = sets.into_keys().map(|(with, without)| {
            let folders: Vec<_> = with.iter().map(|pattern| start(pattern)).collect();
            Ok((folders, set(&with)?, set(&without)?))
        });
        let sets = sets.collect::<Result<Vec<_>>>()?;
        let is_at = |path: &str, folder: &String| {
            folder.is_empty() || path.strip_prefix(&**folder).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        Ok(move |path: &str| {
            // the first look is much faster than the patterns
            let has = |(folders, with, without): &(Vec<String>, GlobSet, GlobSet)| {
                folders.iter().any(|folder| is_at(path, folder)) && with.is_match(path) && !without.is_match(path)
            };
            named.contains(path) || sets.iter().any(has)
        })
    }

    /// The task, and all that Turborepo runs before it.
    fn with_earlier(&self, task: &Task) -> BTreeSet<Task> {
        let (mut found, mut next) = (BTreeSet::new(), vec![task.clone()]);
        while let Some(task) = next.pop() {
            if !found.insert(task.clone()) {
                continue;
            }
            let own = &self.tasks[task.id()];
            let settings = if own.is_object() { own } else { &self.tasks[&task.name] };
            for before in settings["dependsOn"].as_array().into_iter().flatten().filter_map(|before| before.as_str()) {
                if let Some(name) = before.strip_prefix('^') {
                    next.extend(self.packages_of(&task.project).iter().filter_map(|project| Task::new(project, name).ok()));
                } else if let Some((project, name)) = before.strip_prefix(PACKAGE).and_then(|before| before.split_once('#')) {
                    next.extend(Task::new(project, name));
                } else {
                    next.extend(Task::new(&task.project, before));
                }
            }
        }
        found
    }

    fn packages_of(&self, project: &str) -> Vec<String> {
        let package = json(&self.checkout.folder.path().join("pkgs").join(project).join("package.json"));
        let names = package["dependencies"].as_object().into_iter().flatten();
        names.filter_map(|(name, _)| name.strip_prefix(PACKAGE).map(str::to_owned)).collect()
    }
}

/// The files of the checkout in the key of a task.
#[derive(Default)]
pub struct Inputs {
    with: Vec<String>,
    without: Vec<String>,
    /// Documentation that the code can read, and what the user declared. The patterns leave it out, and a file of state has it.
    named: BTreeSet<String>,
}

impl Inputs {
    /// Where Git has to look. Nothing is everywhere.
    pub fn folders(&self) -> BTreeSet<String> {
        let folders: BTreeSet<_> = self.with.iter().map(|pattern| start(pattern)).chain(self.named.iter().cloned()).collect();
        if folders.contains("") { BTreeSet::new() } else { folders.into_iter().map(|folder| format!(":(literal){folder}")).collect() }
    }

    pub fn matcher(&self) -> Result<impl Fn(&str) -> bool> {
        let (with, without) = (set(&self.with)?, set(&self.without)?);
        Ok(move |path: &str| self.named.contains(path) || (with.is_match(path) && !without.is_match(path)))
    }
}

/// The path before the first name with a wildcard.
fn start(pattern: &str) -> String {
    let names: Vec<_> = pattern.split('/').take_while(|name| !name.contains(['*', '?', '[', '{', '\\'])).collect();
    names.join("/")
}

/// The library knows no [`ANY_CASE`], so each letter after it becomes a class.
fn in_any_case(pattern: &str) -> String {
    let Some((start, rest)) = pattern.split_once(ANY_CASE) else { return pattern.to_owned() };
    let (mut all, mut is_in_class) = (start.to_owned(), false);
    for c in rest.chars() {
        is_in_class = c == '[' || is_in_class && c != ']';
        match (c.is_ascii_alphabetic(), is_in_class) {
            (false, _) => all.push(c),
            (true, true) => all.extend([c.to_ascii_lowercase(), c.to_ascii_uppercase()]),
            (true, false) => all.extend(['[', c.to_ascii_lowercase(), c.to_ascii_uppercase(), ']']),
        }
    }
    all
}

fn set(patterns: &[String]) -> Result<GlobSet> {
    let bad = |error: globset::Error| Error::Fatal(format!("an input in turbo.json: {error}"));
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        set.add(GlobBuilder::new(&in_any_case(pattern)).literal_separator(true).build().map_err(bad)?);
    }
    set.build().map_err(bad)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checkout::tests::{Sample, task};

    #[test]
    fn letters_in_any_case() {
        let set = set(&["Lib/**/(?i){.env.[!e]*,*.pem}".to_owned(), "Lib/**/(?i){.aws,.ssh}/**".to_owned()]).unwrap();
        for path in ["Lib/.env.x", "Lib/a/.ENV.X", "Lib/a.Pem", "Lib/.AWS/a/b", "Lib/x/.ssh/a"] {
            assert!(set.is_match(path), "{path}");
        }
        for path in ["lib/a.pem", "Lib/.env.e", "Lib/.ENV.EX", "Lib/.awsx/a", "Lib/a.pem.txt"] {
            assert!(!set.is_match(path), "{path}");
        }
    }

    #[test]
    fn a_key_has_what_the_earlier_tasks_read() {
        let sample = Sample::new();
        let inputs = |folder: &str| json!([format!("{CHECKOUT}{folder}/**"), format!("!{CHECKOUT}{folder}/*.md"), format!("{NAMED}{folder}.json")]);
        let tasks = json!({
            "build": { "dependsOn": ["^build"] },
            "@tt-cache/app#build": { "dependsOn": ["^build"], "inputs": inputs("app") },
            "@tt-cache/app#test": { "dependsOn": ["build", "@tt-cache/tool#build"], "inputs": inputs("app") },
            "@tt-cache/base#build": { "dependsOn": ["^build"], "inputs": inputs("base") },
            "@tt-cache/tool#build": { "inputs": inputs("tool") },
        });
        sample.write(".turboturbo/turbo.json", &json!({ "tasks": tasks }).to_string());
        // `between` has no build of its own
        for (name, needs) in [("app", json!({ "@tt-cache/between": "workspace:*" })), ("between", json!({ "@tt-cache/base": "workspace:*" }))] {
            sample.write(&format!(".turboturbo/pkgs/{name}/package.json"), &json!({ "dependencies": needs }).to_string());
        }
        sample.write(".turboturbo/state/named/base.json", r#"{"base/READ.md": "checksum"}"#);
        let keys = Keys::of(&sample.checkout);
        let (build, test) = (keys.covers(&task("app#build")).unwrap(), keys.covers(&task("app#test")).unwrap());
        for path in ["app/x", "base/deep/x", "base/READ.md"] {
            assert!(build(path) && test(path), "{path}");
        }
        for path in ["app/x.md", "base/x.md", "between/x", "apple/x", "x"] {
            assert!(!build(path) && !test(path), "{path}");
        }
        assert!(!build("tool/x") && test("tool/x"));
    }
}

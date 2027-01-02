//! Which files the items of a project name. This looks at the patterns, not at the files that match them today: a first file in an empty folder has to count,
//! and so does a secret that is not there yet.
//!
//! What cannot be resolved makes the whole checkout an input. So this goes a long way: properties with the values that MSBuild gives them, and items that
//! are made of other items.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::{Captures, Regex};
use roxmltree::{Document, Node, ParsingOptions};
use tt_cache_plan::files::is_below;
use tt_cache_stage::include::text_of;

use crate::repository::{Repository, ending, split};

/// The items whose files a build reads.
const KINDS: [&str; 5] = ["compile", "embeddedresource", "additionalfiles", "content", "none"];

static PROPERTY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\$\(\s*([A-Za-z_][A-Za-z0-9_.-]*)\s*\)").expect("a constant"));
/// `@(Name)`, also with a transformation that only changes how the path is written.
static ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@\(\s*([A-Za-z_][A-Za-z0-9_.-]*)\s*(?:->\s*'%\((?:FullPath|Identity)\)'\s*)?\)$").expect("a constant"));
static NOT_IN_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new("[^a-z0-9_]").expect("a constant"));

/// The values of each property, by its name in small letters: one for each target framework.
pub type Values = BTreeMap<String, Vec<String>>;

struct Item {
    include: String,
    /// Of the file that has it.
    folder: PathBuf,
    /// It counts only when the target runs, with the values of that moment.
    in_target: bool,
}

/// What the files of a project declare. All names are in small letters.
#[derive(Default)]
pub struct Includes {
    items: BTreeMap<String, Vec<Item>>,
    made_by_tasks: BTreeSet<String>,
    /// Properties with the folder of a package.
    package_folders: BTreeSet<String>,
    set_at_start: BTreeSet<String>,
    /// For each property that a target sets: the texts, with the folder of the file.
    set_in_targets: BTreeMap<String, Vec<(String, PathBuf)>>,
    /// Properties that a task sets. Nobody knows the value here.
    set_by_tasks: BTreeSet<String>,
    has_broken_file: bool,
}

#[derive(Debug, Default, PartialEq)]
pub struct Resolved {
    /// Paths and patterns in the checkout.
    pub paths: BTreeSet<String>,
    /// Those outside, as they are written.
    pub outside: BTreeSet<String>,
    /// Those that could be outside.
    pub uncertain: BTreeSet<String>,
    /// Properties without a value.
    pub needed: BTreeSet<String>,
    /// Something can name any file in the checkout.
    pub is_open: bool,
}

impl Includes {
    pub fn read(files: &[PathBuf]) -> Self {
        let mut includes = Self::default();
        for file in files {
            let text = fs::read(file).ok().and_then(|data| text_of(&data));
            let options = ParsingOptions { allow_dtd: true, ..ParsingOptions::default() };
            let document = text.as_deref().and_then(|text| Document::parse_with_options(text.trim_start_matches('\u{feff}'), options).ok());
            match document {
                Some(document) => includes.add(document.root_element(), file.parent().unwrap_or(file), false),
                None => includes.has_broken_file = true,
            }
        }
        includes
    }

    fn add(&mut self, element: Node, folder: &Path, in_target: bool) {
        let name = |node: Node| node.tag_name().name().to_lowercase();
        let attribute = |name: &str| element.attribute(name).map(|value| value.trim().to_lowercase());
        match element.tag_name().name() {
            "PackageReference" if attribute("GeneratePathProperty").as_deref() == Some("true") => {
                self.package_folders.insert(format!("pkg{}", NOT_IN_NAME.replace_all(&attribute("Include").unwrap_or_default(), "_")));
            }
            "PropertyGroup" if in_target => element.children().filter(Node::is_element).for_each(|property| {
                self.set_in_targets.entry(name(property)).or_default().push((property.text().unwrap_or_default().to_owned(), folder.to_owned()));
            }),
            "PropertyGroup" => self.set_at_start.extend(element.children().filter(Node::is_element).map(name)),
            "Output" => {
                self.set_by_tasks.extend(attribute("PropertyName"));
                self.made_by_tasks.extend(attribute("ItemName"));
            }
            _ => {}
        }
        if let Some(include) = element.attribute("Include") {
            let item = Item { include: include.to_owned(), folder: folder.to_owned(), in_target };
            self.items.entry(name(element)).or_default().push(item);
        }
        let in_target = in_target || element.tag_name().name() == "Target";
        element.children().filter(Node::is_element).for_each(|child| self.add(child, folder, in_target));
    }

    /// The items of the project in `dir`. Without `values` no property has one.
    pub fn resolve(&self, repository: &Repository, dir: &str, values: Option<&Values>) -> Resolved {
        let mut resolver = Resolver { includes: self, repository, folder: repository.path(dir), values, found: Resolved::default() };
        resolver.found.is_open = self.has_broken_file;
        for item in KINDS.iter().filter_map(|kind| self.items.get(*kind)).flatten() {
            for part in item.include.split(';') {
                let paths = resolver.expand(part, item, &[]);
                resolver.add(paths);
            }
        }
        resolver.found
    }

    fn is_set_in_target(&self, property: &str) -> bool {
        self.set_in_targets.contains_key(property) || self.set_by_tasks.contains(property)
    }
}

struct Resolver<'a> {
    includes: &'a Includes,
    repository: &'a Repository,
    folder: PathBuf,
    values: Option<&'a Values>,
    found: Resolved,
}

impl Resolver<'_> {
    fn add(&mut self, paths: Option<Vec<String>>) {
        let Some(paths) = paths else {
            self.found.is_open = true;
            return;
        };
        for path in paths {
            match self.repository.relative(&self.folder.join(&path)) {
                Some(path) => self.found.paths.insert(path),
                None => self.found.outside.insert(path),
            };
        }
    }

    /// The values of a property, or a note that it needs some.
    fn values_of(&mut self, property: &str) -> Option<Vec<String>> {
        let values = self.values.and_then(|values| values.get(property)).cloned();
        if values.is_none() {
            self.found.needed.insert(property.to_owned());
        }
        values.map(|values| if values.is_empty() { vec![String::new()] } else { values })
    }

    /// With `/` between the names, and with the two folders that every file knows.
    fn normalize(&self, text: &str, folder: &Path) -> String {
        let text = text.trim().replace('\\', "/");
        let text = text.replace("$(MSBuildProjectDirectory)", &self.folder.to_string_lossy());
        text.replace("$(MSBuildThisFileDirectory)", &format!("{}/", folder.display()))
    }

    /// The paths of one part of an `Include`. `None` when it can be anything. `seen` are the items that this is a part of.
    fn expand(&mut self, part: &str, item: &Item, seen: &[&str]) -> Option<Vec<String>> {
        let text = self.normalize(part, &item.folder);
        if text.is_empty() {
            return Some(Vec::new());
        }
        if let Some(name) = ITEM.captures(&text).map(|found| found[1].to_lowercase()) {
            return self.expand_item(&name, seen);
        }
        if text.contains("@(") || text.contains("%(") {
            return None;
        }
        let names = properties_in(&text);
        if self.is_in_package(&text, &names) {
            return Some(Vec::new());
        }
        if names.is_empty() {
            return (!text.contains("$(")).then(|| vec![text]);
        }
        // a value that MSBuild gives is right only when a file sets it at the start, and no target changes it
        let can_change = |name: &String| self.includes.is_set_in_target(name) || !self.includes.set_at_start.contains(name);
        if item.in_target && names.iter().any(can_change) {
            self.check_all_values(&text, &names);
            return None;
        }
        let values: Vec<_> = names.iter().map(|name| self.values_of(name)).collect();
        let mut texts = vec![text];
        for (name, values) in names.iter().zip(values.into_iter().collect::<Option<Vec<_>>>()?) {
            texts = with_values(&texts, name, &values);
        }
        let mut paths = Vec::new();
        // a value can have several paths. One that cannot be resolved must not hide the others
        for part in texts.iter().flat_map(|text| text.split(';')) {
            let found = if part.contains("$(") { None } else { self.expand(part, item, seen) };
            self.found.is_open |= found.is_none();
            paths.extend(found.into_iter().flatten());
        }
        Some(paths)
    }

    fn expand_item(&mut self, name: &str, seen: &[&str]) -> Option<Vec<String>> {
        let includes = self.includes;
        self.found.is_open |= includes.made_by_tasks.contains(name);
        if KINDS.contains(&name) {
            // these are looked at by themselves
            return Some(Vec::new());
        }
        let items = includes.items.get(name).filter(|_| !seen.contains(&name))?;
        let (mut paths, seen) = (Vec::new(), [seen, &[name]].concat());
        for item in items {
            for part in item.include.split(';') {
                let found = self.expand(part, item, &seen);
                self.found.is_open |= found.is_none();
                paths.extend(found.into_iter().flatten());
            }
        }
        Some(paths)
    }

    /// The lockfile pins the files of a package. The name of the property alone proves nothing, because a project can set it.
    fn is_in_package(&self, text: &str, names: &[String]) -> bool {
        let [name] = names else { return false };
        let is_set = self.includes.set_at_start.contains(name) || self.includes.set_in_targets.contains_key(name);
        let rest = PROPERTY.find(text).filter(|found| found.start() == 0).map(|found| &text[found.end()..]);
        self.includes.package_folders.contains(name)
            && !is_set
            && rest.is_some_and(|rest| rest.starts_with('/') && !rest.split('/').any(|name| name == ".."))
    }

    /// For something in a target whose properties can change. It is an open pattern in any case, but that covers only files in the checkout. So this looks
    /// at every value that the properties can have for a path outside.
    fn check_all_values(&mut self, text: &str, names: &[String]) {
        let mut texts = Some(vec![text.to_owned()]);
        for name in names {
            let values = self.values_in_target(name, &[]);
            texts = texts.zip(values).map(|(texts, values)| with_values(&texts, name, &values));
        }
        for part in texts.iter().flatten().flat_map(|text| text.split(';')).map(str::trim).filter(|part| !part.is_empty()) {
            let part = part.replace('\\', "/");
            if part.contains("$(") || part.contains("@(") || part.contains("%(") {
                self.found.uncertain.insert(text.to_owned());
            } else if self.repository.relative(&self.folder.join(&part)).is_none() {
                self.found.outside.insert(part);
            }
        }
        if texts.is_none() {
            self.found.uncertain.insert(text.to_owned());
        }
    }

    /// Every value that a property can have when a target runs: that of the start, and those that the targets give it. `None` when one is not known.
    fn values_in_target(&mut self, name: &str, seen: &[&str]) -> Option<Vec<String>> {
        if seen.contains(&name) {
            return None;
        }
        let includes = self.includes;
        let at_start = self.values_of(name);
        let mut is_known = at_start.is_some() && !includes.set_by_tasks.contains(name);
        let (mut values, seen) = (at_start.unwrap_or_default(), [seen, &[name]].concat());
        for (text, folder) in includes.set_in_targets.get(name).into_iter().flatten() {
            let text = self.normalize(text, folder);
            is_known &= !text.contains("@(") && !text.contains("%(");
            let names = properties_in(&text);
            let mut texts = vec![text];
            for other in names {
                // goes on also when one is not known: `needed` has to have all names
                let found = if other == name { Some(values.clone()) } else { self.values_in_target(&other, &seen) };
                match found {
                    Some(found) => texts = with_values(&texts, &other, &found),
                    None => is_known = false,
                }
            }
            values.extend(texts);
        }
        is_known.then_some(values)
    }
}

/// Each name once.
pub fn properties_in(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for found in PROPERTY.captures_iter(text) {
        let name = found[1].to_lowercase();
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Each text with each value of the property.
fn with_values(texts: &[String], property: &str, values: &[String]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for text in texts {
        for value in values {
            let replace = |found: &Captures| {
                if found[1].eq_ignore_ascii_case(property) { value.clone() } else { found[0].to_owned() }
            };
            let text = PROPERTY.replace_all(text, replace).into_owned();
            if !all.contains(&text) {
                all.push(text);
            }
        }
    }
    all
}

/// The folders outside the project where a new file can become a source, with the endings that count there. `*` is every ending.
pub fn watched(found: &Resolved, dir: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut watched: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    if found.is_open {
        watched.entry(String::new()).or_default().insert("*".to_owned());
    }
    for path in &found.paths {
        let fixed: Vec<_> = split(path).0.split('/').take_while(|name| !name.contains(['*', '?'])).collect();
        let folder = fixed.join("/");
        if folder != dir && !is_below(&folder, dir) {
            let end = ending(path);
            let end = if end.is_empty() || end.contains(['*', '?']) { "*".to_owned() } else { end };
            watched.entry(folder).or_default().insert(end);
        }
    }
    watched
}

#[cfg(test)]
mod tests;

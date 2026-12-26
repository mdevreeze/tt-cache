//! The files at the declared outputs of a task.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
};

use crate::{
    checkout::{Checkout, Project},
    dir::{Dir, Identity, Kind, Meta, split},
    error::{Error, Result, stop},
    glob::Glob,
    log,
};

/// Every entry below a folder that is no folder itself, by name. Nothing when the folder does not exist.
pub fn walk(root: &Dir, base: &str, each: &mut dyn FnMut(String, Meta)) -> Result<()> {
    fn inside(dir: &Dir, base: &str, each: &mut dyn FnMut(String, Meta)) -> Result<()> {
        for (name, meta) in dir.entries()? {
            let Some(name) = name.to_str() else { stop!(Refused, "{base}/{} has a name that is not UTF-8", name.display()) };
            let path = if base.is_empty() { name.to_owned() } else { format!("{base}/{name}") };
            if meta.kind != Kind::Folder {
                each(path, meta);
            } else if let Some(folder) = dir.child(name)? {
                inside(&folder, &path, each)?;
            }
        }
        Ok(())
    }
    let start = root.below(base).map_err(|e| Error::Refused(format!("output root {base}: {e}")))?;
    start.map_or(Ok(()), |start| inside(&start, base, each))
}

/// The entries that match one glob. A link on the way refuses the outputs.
pub fn matching(root: &Dir, glob: &Glob) -> Result<Vec<(String, Meta)>> {
    let mut found = Vec::new();
    if glob.is_wild {
        walk(root, &glob.folder, &mut |path, meta| {
            if glob.matches(&path) {
                found.push((path, meta));
            }
        })?;
    } else if let Some(folder) = root.below(&glob.folder).map_err(|e| Error::Refused(format!("output {}: {e}", glob.text)))? {
        found.extend(folder.meta(split(&glob.text).1)?.map(|meta| (glob.text.clone(), meta)));
    }
    Ok(found)
}

/// Everything at the outputs now. Nothing when that cannot be read.
pub fn all(root: &Dir, globs: &[Glob]) -> Result<BTreeMap<String, Meta>> {
    let mut found = BTreeMap::new();
    for glob in globs {
        match matching(root, glob) {
            Ok(files) => found.extend(files),
            Err(Error::Refused(_)) => return Ok(BTreeMap::new()),
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

/// The place that a relative link names, when the link and that place are inside the same of these roots. `""` is the checkout.
pub fn target_inside(text: &str, link: &str, roots: &[impl AsRef<str>]) -> Option<String> {
    if text.is_empty() || text.starts_with('/') {
        return None;
    }
    let mut target: Vec<&str> = Vec::new();
    for part in Path::new(split(link).0).components().chain(Path::new(text).components()) {
        match part {
            Component::Normal(name) => target.push(name.to_str()?),
            Component::ParentDir => {
                target.pop()?;
            }
            _ => {}
        }
    }
    let target = target.join("/");
    let is_inside = |path: &str, root: &str| root.is_empty() || path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'));
    roots.iter().map(AsRef::as_ref).any(|root| is_inside(link, root) && is_inside(&target, root) && target != root).then_some(target)
}

pub fn link_text(root: &Dir, path: &str) -> Option<String> {
    let (folder, name) = split(path);
    root.below(folder).ok()??.link_text(name)
}

/// A file that a task produced.
pub struct Output {
    /// Relative to the root of the outputs.
    pub path: String,
    pub meta: Meta,
    /// Where its content is, when it is a link in the checkout.
    pub target: Option<String>,
}

impl Output {
    pub fn source(&self) -> &str {
        self.target.as_deref().unwrap_or(&self.path)
    }
}

/// What a task produced, by name.
pub struct Produced<'a> {
    pub root: &'a Dir,
    /// What was at its outputs before it ran. A file that it did not touch is not its own.
    pub before: &'a BTreeMap<String, Identity>,
    /// Files that other tasks put there.
    pub foreign: &'a BTreeSet<String>,
    /// Take a link to a regular file in the checkout as that file. Only for a copy that is never stored.
    pub follow_links: bool,
}

impl Produced<'_> {
    /// Every output that is not optional must match something. A link refuses the outputs.
    pub fn files(&self, project: &Project, task: &str) -> Result<Vec<Output>> {
        let mut found = BTreeMap::new();
        for glob in project.outputs(task) {
            let files = matching(self.root, glob)?;
            let can_miss = project.is_optional(task, glob) || self.follow_links && project.is_read_in_place(task);
            if files.is_empty() && !can_miss {
                stop!(Fatal, "declared output '{}' matched no files (the task did not produce what it declares)", glob.text);
            }
            for (path, meta) in files {
                match meta.kind {
                    Kind::File => found.insert(path.clone(), Output { path, meta, target: None }),
                    Kind::Link if self.follow_links => {
                        let Some(target) = link_text(self.root, &path).and_then(|text| target_inside(&text, &path, &[""])) else {
                            stop!(Refused, "symlink in outputs: {path}");
                        };
                        let Some(meta) = self.regular_file(&target) else {
                            log(&format!("{path} is a link to a directory or to nothing: a task that reads a copy of these outputs does not get it"));
                            continue;
                        };
                        found.insert(path.clone(), Output { path, meta, target: Some(target) })
                    }
                    Kind::Link => stop!(Refused, "symlink in outputs: {path}"),
                    Kind::Folder | Kind::Other => stop!(Fatal, "not a regular file: {path}"),
                };
            }
        }
        let was_there = |output: &Output| self.before.get(&output.path).is_some_and(|before| output.meta.id.is_untouched(before));
        let is_new = |output: &Output| !was_there(output) && !self.foreign.contains(&output.path);
        Ok(found.into_values().filter(is_new).collect())
    }

    fn regular_file(&self, path: &str) -> Option<Meta> {
        let (folder, name) = split(path);
        self.root.below(folder).ok()??.meta(name).ok()?.filter(Meta::is_file)
    }
}

/// Refuses a link among the folders of a path, and below it. `ours` are links that the build of the same task made, and that its readers only read.
pub fn refuse_links(checkout: &Checkout, path: &str, ours: &BTreeSet<String>) -> Result<()> {
    let root = checkout.open_root()?;
    let refuse = |path: &str| Error::Fatal(format!("{path} is a symlink: tt-cache never builds or restores through one"));
    let mut here = root.below("")?.expect("the root itself");
    let mut done = String::new();
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        done = if done.is_empty() { name.to_owned() } else { format!("{done}/{name}") };
        match here.meta(name)?.map(|meta| meta.kind) {
            None => return Ok(()),
            Some(Kind::Link) => return Err(refuse(&done)),
            Some(Kind::Folder) => {
                let Some(next) = here.child(name)? else { return Ok(()) };
                here = next;
            }
            Some(_) if names.peek().is_none() => return Ok(()),
            Some(_) => stop!(Fatal, "{done} is not a directory"),
        }
    }
    let mut links = Vec::new();
    walk(&root, path, &mut |file, meta| {
        if meta.is_link() && !ours.contains(&file) {
            links.push(file);
        }
    })
    .map_err(|e| Error::Fatal(e.to_string()))?;
    let outside = |link: &&String| link_text(&root, link).and_then(|text| target_inside(&text, link, &[path])).is_none();
    links.iter().find(outside).map_or(Ok(()), |link| Err(refuse(link)))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::json;

    use super::*;
    use crate::checkout::tests::Sample;

    #[test]
    fn where_links_lead() {
        for (text, link, roots, want) in [
            ("x.js", "a/dist/y.js", &["a/dist"][..], Some("a/dist/x.js")),
            ("../x.js", "a/dist/b/y.js", &["a/dist"], Some("a/dist/x.js")),
            ("../x.js", "a/dist/y.js", &["a/dist"], None),
            ("../x.js", "a/dist/y.js", &[""], Some("a/x.js")),
            ("../../../x.js", "a/dist/y.js", &[""], None),
            ("/etc/x", "a/dist/y.js", &[""], None),
            ("../dist", "a/dist/y.js", &["a/dist"], None),
            ("", "a/dist/y.js", &[""], None),
        ] {
            assert_eq!(target_inside(text, link, roots).as_deref(), want, "{text}");
        }
    }

    #[test]
    fn only_what_the_task_made() {
        let sample = Sample::new();
        sample.project("a", &json!({ "outputs": { "build": ["a/dist/**", "a/x.txt"] }, "optional": { "build": ["a/x.txt"] } }));
        let project = sample.checkout.project("a").unwrap();
        ["a/dist/old.js", "a/dist/theirs.js", "a/dist/b/new.js"].iter().for_each(|path| sample.write(path, "1"));
        let root = sample.checkout.open_root().unwrap();
        let before = all(&root, project.outputs("build")).unwrap();
        assert_eq!(before.keys().collect::<Vec<_>>(), ["a/dist/b/new.js", "a/dist/old.js", "a/dist/theirs.js"]);
        sample.write("a/dist/b/new.js", "22");
        let before = before.into_iter().map(|(path, meta)| (path, meta.id)).collect();
        let foreign = ["a/dist/theirs.js".to_owned()].into();
        let names = |follow_links| {
            let files = Produced { root: &root, before: &before, foreign: &foreign, follow_links }.files(&project, "build");
            files.map(|files| files.iter().map(|file| format!("{}={}", file.path, file.source())).collect::<Vec<_>>())
        };
        assert_eq!(names(false).unwrap(), ["a/dist/b/new.js=a/dist/b/new.js"]);
        symlink("b/new.js", sample.path("a/dist/link.js")).unwrap();
        symlink("b", sample.path("a/dist/folder")).unwrap();
        assert!(matches!(names(false), Err(Error::Refused(_))));
        assert_eq!(names(true).unwrap(), ["a/dist/b/new.js=a/dist/b/new.js", "a/dist/link.js=a/dist/b/new.js"]);
        symlink("/etc/passwd", sample.path("a/dist/z")).unwrap();
        assert!(matches!(names(true), Err(Error::Refused(_))));
    }

    #[test]
    fn a_link_in_the_way() {
        let sample = Sample::new();
        sample.write("a/dist/x.js", "1");
        symlink("x.js", sample.path("a/dist/inside.js")).unwrap();
        let refused = |ours: &[&str]| {
            refuse_links(&sample.checkout, "a/dist", &ours.iter().map(|&link| link.to_owned()).collect()).err().map(|e| e.to_string())
        };
        assert_eq!(refused(&[]), None);
        symlink("../..", sample.path("a/dist/out")).unwrap();
        assert!(refused(&[]).unwrap().contains("a/dist/out is a symlink"));
        assert_eq!(refused(&["a/dist/out"]), None);
        symlink("a", sample.path("b")).unwrap();
        assert!(refuse_links(&sample.checkout, "b/dist", &BTreeSet::new()).unwrap_err().to_string().contains("b is a symlink"));
        refuse_links(&sample.checkout, "a/none/x", &BTreeSet::new()).unwrap();
        assert!(refuse_links(&sample.checkout, "a/dist/x.js/y", &BTreeSet::new()).unwrap_err().to_string().contains("not a directory"));
    }
}

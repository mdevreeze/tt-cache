use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use serde::Serialize;

/// Folders that hold no source: what tools install, build or remember.
const NO_SOURCES: [&str; 15] = [
    "node_modules",
    ".git",
    "target",
    "bin",
    "obj",
    ".venv",
    "dist",
    "__pycache__",
    ".turboturbo",
    ".tt-cache",
    ".turbo",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    "venv",
];

pub fn is_no_source(folder: &str) -> bool {
    NO_SOURCES.contains(&folder)
}

/// Something in a folder of the checkout.
pub struct Entry {
    /// Relative to the checkout.
    pub path: String,
    pub name: String,
    pub is_folder: bool,
}

/// Shows everything below a folder, in no order. `visit` says whether to go into a folder. A link to a folder counts as one that is not entered. What
/// cannot be read is left out: a build of this user cannot read it either.
pub fn walk(root: &Path, start: &str, visit: &mut dyn FnMut(&Entry) -> bool) {
    walk_folder(&root.join(start), start, visit);
}

fn walk_folder(folder: &Path, path: &str, visit: &mut dyn FnMut(&Entry) -> bool) {
    for found in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(kind) = found.file_type() else { continue };
        let name = found.file_name().to_string_lossy().into_owned();
        let is_folder = kind.is_dir() || kind.is_symlink() && found.path().is_dir();
        let entry = Entry { path: join(path, &name), name, is_folder };
        if visit(&entry) && kind.is_dir() {
            walk_folder(&found.path(), &entry.path, visit);
        }
    }
}

/// The path without `.` and `..`, except for a `..` that leads out of the checkout. The checkout itself is an empty path.
pub fn join(folder: &str, path: &str) -> String {
    let mut names: Vec<&str> = Vec::new();
    for name in folder.split('/').chain(path.split('/')) {
        match name {
            "" | "." => {}
            ".." if names.last().is_some_and(|last| *last != "..") => drop(names.pop()),
            name => names.push(name),
        }
    }
    names.join("/")
}

pub fn is_below(path: &str, folder: &str) -> bool {
    matches!(folder, "" | ".") || path.strip_prefix(folder).is_some_and(|rest| rest.starts_with('/'))
}

/// At most the first `most` bytes.
pub fn read_start(file: &Path, most: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    File::open(file)?.take(most).read_to_end(&mut data)?;
    Ok(data)
}

pub fn write_json(file: PathBuf, value: &impl Serialize) -> Result<(), String> {
    let write = || {
        fs::create_dir_all(file.parent().unwrap_or(&file))?;
        fs::write(&file, serde_json::to_vec(value)?)
    };
    write().map_err(|e: io::Error| format!("cannot write {}: {e}", file.display()))
}

/// Removes what an earlier run left in a folder for projects that are gone. `names` are the files that stay.
pub fn keep_only(folder: &Path, names: &BTreeSet<String>) -> Result<(), String> {
    for file in fs::read_dir(folder).into_iter().flatten().flatten() {
        if !file.file_name().to_str().is_some_and(|name| names.contains(name)) {
            remove(&file.path())?;
        }
    }
    Ok(())
}

/// Missing is fine.
pub fn remove(file: &Path) -> Result<(), String> {
    match fs::remove_file(file) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(format!("cannot remove {}: {error}", file.display())),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn paths() {
        for (folder, path, joined) in [
            ("a/b", "../c.xml", "a/c.xml"),
            (".", "./x", "x"),
            ("a", "../../b", "../b"),
            ("", "../../b", "../../b"),
            ("a", "..", ""),
            ("a//b", "c", "a/b/c"),
        ] {
            assert_eq!(join(folder, path), joined);
        }
        assert!(is_below("a/b", "a") && is_below("a", "") && is_below("a", ".") && !is_below("ab/c", "a") && !is_below("a", "a"));
    }

    #[test]
    fn a_link_to_a_folder_is_shown_but_not_entered() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("a/skip")).unwrap();
        for file in ["a/x", "a/skip/y"] {
            fs::write(dir.path().join(file), "").unwrap();
        }
        symlink("a", dir.path().join("link")).unwrap();
        symlink("gone", dir.path().join("broken")).unwrap();
        let mut seen = Vec::new();
        walk(dir.path(), "", &mut |entry| {
            seen.push((entry.path.clone(), entry.is_folder));
            entry.name != "skip"
        });
        seen.sort();
        let expected = [("a", true), ("a/skip", true), ("a/x", false), ("broken", false), ("link", true)];
        assert_eq!(seen, expected.map(|(path, is_folder)| (path.to_owned(), is_folder)));
    }
}

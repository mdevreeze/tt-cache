use std::{
    ffi::{OsStr, OsString},
    fs,
    path::{Component, Path, PathBuf},
};

/// The absolute path without `.` and `..`, by its text alone.
pub fn normal(base: &Path, path: impl AsRef<OsStr>) -> PathBuf {
    let mut out = PathBuf::new();
    for part in base.join(path.as_ref()).components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => drop(out.pop()),
            part => out.push(part),
        }
    }
    out
}

/// More links than this are a circle, as in the kernel.
const MOST_LINKS: usize = 40;

/// Where an absolute path leads, through all links. The end of the path need not exist.
pub fn real(path: &Path) -> PathBuf {
    let parts = |path: &Path| path.components().rev().map(|part| part.as_os_str().to_owned()).collect::<Vec<OsString>>();
    let (mut todo, mut at, mut links) = (parts(path), PathBuf::from("/"), 0);
    while let Some(part) = todo.pop() {
        if part == ".." {
            at.pop();
            continue;
        }
        let next = at.join(&part);
        match fs::read_link(&next) {
            Ok(to) if links < MOST_LINKS => {
                links += 1;
                todo.extend(parts(&to));
            }
            _ if part == "." => {}
            _ => at = next,
        }
    }
    at
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn paths_by_their_text() {
        for (path, expected) in [("a/../b/./c", "/x/b/c"), ("/y//z/", "/y/z"), ("../../../q", "/q"), (".", "/x")] {
            assert_eq!(normal(Path::new("/x"), path), Path::new(expected), "{path}");
        }
    }

    #[test]
    fn paths_through_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("real/deep")).unwrap();
        symlink("real/deep", root.join("in")).unwrap();
        symlink(root.join("in"), root.join("twice")).unwrap();
        symlink("self", root.join("self")).unwrap();
        for (path, expected) in [("twice/gone/x", "real/deep/gone/x"), ("in/../y", "real/y"), ("nowhere/z", "nowhere/z"), ("self/x", "self/x")] {
            assert_eq!(real(&root.join(path)), root.join(expected), "{path}");
        }
    }
}

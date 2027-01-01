//! Generated sources go to `<folder>/<assembly of the generator>/<its type>/<file>`. Nobody knows the names before the compiler runs. So any tracked file at such a
//! place counts.

use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    path::{Path, PathBuf},
};

use super::{Unclear, path::real};

/// Entries that we look at outside the checkout.
const MOST_OUTSIDE: usize = 20_000;

/// The folders between the output folder and a generated file.
const DEPTH: usize = 2;

struct Folder {
    path: PathBuf,
    /// How far it is below the output folder, at most [`DEPTH`].
    depth: usize,
    /// The path to it has a link that we did not follow yet.
    is_new_place: bool,
}

/// The first tracked file that the compiler could write. It follows links below the folder, also out of the checkout and back into it.
pub fn tracked_file(files: &BTreeSet<PathBuf>, path: &Path, top: &Path) -> Result<Option<PathBuf>, Unclear> {
    let below = |folder: &Path, depth: usize| {
        // every tracked file is in the checkout
        if !folder.starts_with(top) && !top.starts_with(folder) {
            return None;
        }
        let inside = files.range(folder.to_owned()..).skip_while(|file| *file == folder).take_while(|file| file.starts_with(folder));
        let is_deep_enough = |file: &&PathBuf| file.strip_prefix(folder).is_ok_and(|rest| rest.components().count() - 1 + depth >= DEPTH);
        inside.into_iter().find(is_deep_enough).cloned()
    };
    if let Some(file) = below(path, 0) {
        return Ok(Some(file));
    }
    // each real folder once for each depth, which ends every circle
    let mut seen: HashMap<PathBuf, usize> = HashMap::new();
    let mut todo = vec![Folder { path: real(path), depth: 0, is_new_place: true }];
    let mut outside = 0;
    while let Some(Folder { path: folder, depth, is_new_place }) = todo.pop() {
        if seen.get(&folder).is_some_and(|before| *before >= depth) {
            continue;
        }
        seen.insert(folder.clone(), depth);
        if let Some(file) = is_new_place.then(|| below(&folder, depth)).flatten() {
            return Ok(Some(file));
        }
        let is_outside = !folder.starts_with(top);
        let entries = match fs::read_dir(&folder).and_then(Iterator::collect::<io::Result<Vec<_>>>) {
            Ok(entries) => entries,
            // when we cannot even go into it, the compiler cannot write there either
            Err(error) if folder.join(".").is_dir() => return Err(format!("{} cannot be read ({error}).", folder.display())),
            Err(_) => continue,
        };
        for entry in entries {
            outside += usize::from(is_outside);
            if outside > MOST_OUTSIDE {
                return Err(format!(
                    "it leads to {}, outside the checkout, and there are more than {MOST_OUTSIDE} entries to check. Write the generated files to an \
                     ignored directory in the checkout, such as obj/.",
                    folder.display()
                ));
            }
            let Ok(kind) = entry.file_type() else { continue };
            let next = (depth + 1).min(DEPTH);
            if kind.is_symlink() {
                let to = real(&entry.path());
                if depth >= DEPTH && files.contains(&to) {
                    return Ok(Some(to));
                }
                todo.push(Folder { path: to, depth: next, is_new_place: true });
            } else if kind.is_dir() && entry.file_name() != ".git" {
                todo.push(Folder { path: entry.path(), depth: next, is_new_place: false });
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn links_out_of_the_checkout_and_back() {
        let (checkout, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (root, outside) = (checkout.path().canonicalize().unwrap(), other.path().canonicalize().unwrap());
        fs::create_dir_all(root.join("src/Gen/T")).unwrap();
        let tracked = root.join("src/Gen/T/a.cs");
        fs::write(&tracked, "").unwrap();
        for folder in ["deep", "plain/T", "loop"] {
            fs::create_dir_all(outside.join(folder)).unwrap();
        }
        fs::write(outside.join("plain/T/a.cs"), "").unwrap();
        for (link, to) in
            [("deep/T", root.join("src/Gen/T")), ("loop/up", "../loop".into()), ("loop/out", outside.join("plain")), ("loop/self", "self".into())]
        {
            symlink(to, outside.join(link)).unwrap();
        }
        let files = BTreeSet::from([tracked.clone(), root.join("src/x.cs")]);
        let at = |name: &str| outside.join(name).to_str().unwrap().to_owned();
        let (all, deep, plain, circle) = (at(""), at("deep/T"), at("plain"), at("loop"));
        let cases: [(&[(&str, &str)], bool); 12] = [
            (&[("Gen", "../src/Gen")], true),
            (&[("Gen/T", "../../src/Gen/T")], true),
            (&[("Gen/T/a.cs", "../../../src/Gen/T/a.cs")], true),
            (&[("Gen", "../hop"), ("../hop", "src/Gen")], true),
            // no place for a generated file
            (&[("a.cs", "../src/x.cs")], false),
            (&[("Gen", "../src/Gen/T")], false),
            (&[("Gen/up", ".."), ("self", "self"), ("a", "b/b"), ("b", "a/a"), ("gone", "nowhere")], false),
            (&[("Gen", &all)], true),
            (&[("Gen/T", &deep)], true),
            (&[("Gen", &plain)], false),
            (&[("Gen", &circle)], false),
            (&[], false),
        ];
        for (links, is_hit) in cases {
            for (link, to) in links {
                let link = super::super::path::normal(&root.join("fresh"), link);
                fs::create_dir_all(link.parent().unwrap()).unwrap();
                symlink(to, link).unwrap();
            }
            let found = tracked_file(&files, &root.join("fresh"), &root).unwrap();
            assert_eq!(found, is_hit.then(|| tracked.clone()), "{links:?}");
            let _ = fs::remove_dir_all(root.join("fresh"));
            let _ = fs::remove_file(root.join("hop"));
        }
        assert_eq!(tracked_file(&files, &root.join("src"), &root), Ok(Some(tracked)));
        assert_eq!(tracked_file(&files, &root.join("src/Gen"), &root), Ok(None));
    }

    #[test]
    fn a_limit_outside_the_checkout() {
        let (checkout, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir(other.path().join("T")).unwrap();
        for i in 1..MOST_OUTSIDE {
            fs::write(other.path().join(format!("T/{i}")), "").unwrap();
        }
        symlink(other.path(), checkout.path().join("Gen")).unwrap();
        let root = checkout.path().canonicalize().unwrap();
        let check = || tracked_file(&BTreeSet::new(), &root, &root);
        assert_eq!(check(), Ok(None));
        fs::write(other.path().join("T/more"), "").unwrap();
        assert!(check().unwrap_err().contains("more than 20000 entries"));
    }
}

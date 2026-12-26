use std::{collections::BTreeSet, path::Path};

use crate::{
    Decisions,
    files::{is_no_source, join, walk},
};

impl Decisions {
    /// What Git prints for the checkout. `None` when it fails.
    pub fn git(&self, args: &[&str]) -> Option<String> {
        self.git_in(self.root(), args)
    }

    fn git_in(&self, folder: &Path, args: &[&str]) -> Option<String> {
        let mut git = self.vars.command("git", folder).into_std();
        for (name, _) in self.vars.iter().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_")) {
            git.env_remove(name);
        }
        let output = git.args(args).output().ok().filter(|output| output.status.success())?;
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// The files that a key can cover: tracked, or neither tracked nor ignored, also in submodules. Without Git these are all files.
    pub fn known_files(&self) -> BTreeSet<String> {
        let mut files = BTreeSet::new();
        self.add_known_files("", &mut files);
        files
    }

    fn add_known_files(&self, folder: &str, files: &mut BTreeSet<String>) {
        let path = self.root().join(folder);
        let Some(list) = self.git_in(&path, &["ls-files", "-z", "-c", "-o", "--exclude-standard"]) else {
            walk(self.root(), folder, &mut |entry| {
                if !entry.is_folder {
                    files.insert(entry.path.clone());
                }
                !is_no_source(&entry.name)
            });
            return;
        };
        files.extend(list.split_terminator('\0').map(|file| join(folder, file)));
        let entries = self.git_in(&path, &["ls-files", "-z", "-s"]).unwrap_or_default();
        for submodule in entries.split('\0').filter_map(|entry| entry.strip_prefix("160000 ")?.split_once('\t')) {
            let submodule = join(folder, submodule.1);
            if self.root().join(&submodule).join(".git").exists() {
                self.add_known_files(&submodule, files);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use crate::tests::Sample;

    #[test]
    fn files_that_a_key_can_cover() {
        let sample = Sample::new(json!({}));
        for path in ["tracked.cs", "new.cs", "bin/a.dll", "ext/inside.cs", "ext/obj/x"] {
            sample.write(path, "");
        }
        sample.git(&["add", "tracked.cs"]);
        sample.git(&["-C", "ext", "init", "-q"]);
        sample.git(&["-C", "ext", "add", "inside.cs"]);
        // a submodule, without a place to clone it from
        sample.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{},ext", "1".repeat(40))]);
        let known = |sample: &Sample| sample.decisions.known_files().into_iter().filter(|path| path != ".gitignore").collect::<Vec<_>>();
        assert_eq!(known(&sample), ["ext", "ext/inside.cs", "ext/obj/x", "new.cs", "tracked.cs"]);
        fs::remove_dir_all(sample.dir.path().join(".git")).unwrap();
        assert_eq!(known(&sample), ["ext/inside.cs", "new.cs", "tracked.cs"], "without Git, what looks like a source");
    }
}

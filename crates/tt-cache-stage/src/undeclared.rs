//! What a build of a JavaScript package wrote outside its declared outputs. The generator infers these from metadata and can be wrong. A cache hit would then
//! report success without the files, so such a build is not stored.

use std::collections::BTreeSet;

use crate::{
    checkout::{Checkout, Project},
    dir::{Dir, Identity, Kind},
    error::{Result, stop},
    git,
    inplace::Files,
};

/// Caches of tools, installed packages, and what `svelte-package` works in. No other task needs them.
const SCRATCH: [&str; 9] = ["node_modules", ".git", ".turbo", ".turboturbo", ".cache", ".pnpm-store", ".eslintcache", "coverage", "__package__"];

const SHOWN: usize = 5;

pub struct Around {
    /// The folder of the package.
    base: String,
    /// The folders of other projects in it.
    others: BTreeSet<String>,
    before: Files,
}

impl Around {
    /// Before the build. Nothing for a task whose outputs are known.
    pub fn note(checkout: &Checkout, project: &Project, task: &str) -> Result<Option<Self>> {
        if project.lang != "js" || !project.is_in_place(task) || !["build", "bundle"].contains(&task) {
            return Ok(None);
        }
        let base = if project.dir == "." { String::new() } else { project.dir.clone() };
        let is_inside = |dir: &String| *dir != project.dir && (base.is_empty() || dir.starts_with(&format!("{base}/")));
        let dirs = checkout.project_names().into_iter().filter_map(|name| checkout.project(&name).ok()).map(|other| other.dir);
        let mut around = Self { others: dirs.filter(is_inside).collect(), base, before: Files::new() };
        around.before = around.files(checkout)?;
        Ok(Some(around))
    }

    /// After it.
    pub fn check(&self, checkout: &Checkout, project: &Project, task: &str) -> Result<()> {
        let globs = project.outputs(task);
        let is_new = |(path, id): &(String, Identity)| {
            self.before.get(path).is_none_or(|old| !id.is_untouched(old)) && !globs.iter().any(|glob| glob.matches(path))
        };
        let new: Vec<_> = self.files(checkout)?.into_iter().filter(is_new).map(|(path, _)| path).collect();
        // a file that git tracks is an input
        let tracked = git::tracked(checkout, &new)?;
        let new: Vec<_> = new.iter().filter(|path| !tracked.contains(*path)).map(String::as_str).collect();
        if new.is_empty() {
            return Ok(());
        }
        let more = if new.len() > SHOWN { format!(" and {} more", new.len() - SHOWN) } else { String::new() };
        stop!(
            Refused,
            "the build wrote files that are no declared outputs, so a cache hit would leave them out: {}{more} (list everything that it writes in \
             `outputs` of an [[override]] in turboturbo.toml)",
            new[..new.len().min(SHOWN)].join(", ")
        )
    }

    fn files(&self, checkout: &Checkout) -> Result<Files> {
        let mut found = Files::new();
        if let Some(dir) = checkout.open_root()?.below(&self.base)? {
            self.inside(&dir, &self.base, &mut found)?;
        }
        Ok(found)
    }

    fn inside(&self, dir: &Dir, base: &str, found: &mut Files) -> Result<()> {
        for (name, meta) in dir.entries()? {
            let name = name.to_string_lossy();
            if SCRATCH.contains(&&*name) || name.ends_with(".tsbuildinfo") {
                continue;
            }
            let path = if base.is_empty() { name.clone().into_owned() } else { format!("{base}/{name}") };
            if meta.kind != Kind::Folder {
                found.insert(path, meta.id);
            } else if !self.others.contains(&path)
                && let Some(folder) = dir.child(&*name)?
            {
                self.inside(&folder, &path, found)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checkout::tests::Sample;

    fn build(dir: &str, writes: &[&str]) -> String {
        let sample = Sample::new();
        let glob = if dir == "." { "dist/**".to_owned() } else { format!("{dir}/dist/**") };
        sample.project("a", &json!({ "lang": "js", "dir": dir, "outputs": { "build": [glob] }, "modes": { "build": "inplace" } }));
        sample.project("b", &json!({ "lang": "js", "dir": "p/a/inner" }));
        for path in ["p/a/lib/old.js", "p/a/lib/tracked.js"] {
            sample.write(path, "1");
        }
        sample.git(&["add", "p/a/lib/tracked.js"]);
        let project = sample.checkout.project("a").unwrap();
        let around = Around::note(&sample.checkout, &project, "build").unwrap().unwrap();
        writes.iter().for_each(|path| sample.write(path, "22"));
        around.check(&sample.checkout, &project, "build").err().map(|why| why.to_string()).unwrap_or_default()
    }

    #[test]
    fn files_that_a_hit_would_leave_out() {
        for path in ["p/a/dist/x.js", "p/a/lib/tracked.js", "p/a/node_modules/.vite/x", "p/a/a.tsbuildinfo", "p/a/inner/x.js", "p/b/x.js"] {
            assert_eq!(build("p/a", &[path]), "", "{path}");
        }
        for path in ["p/a/types/x.d.ts", "p/a/lib/new.js", "p/a/lib/old.js", "p/a/.next/x", "p/a/index.js"] {
            assert!(build("p/a", &[path]).contains(&format!("leave them out: {path} (")), "{path}");
        }
        assert!(build("p/a", &["p/a/1", "p/a/2", "p/a/3", "p/a/4", "p/a/5", "p/a/6"]).contains("p/a/5 and 1 more"));
    }

    #[test]
    fn a_package_at_the_root() {
        assert_eq!(build(".", &["dist/x.js", "p/a/inner/x.js"]), "");
        assert!(build(".", &["esm/x.js"]).contains("esm/x.js"));
    }
}

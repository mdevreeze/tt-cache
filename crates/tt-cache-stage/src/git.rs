//! Which files are the user's. When Git cannot tell, nothing goes on.

use std::collections::BTreeSet;

use crate::{
    Checkout,
    error::{Error, Result, stop},
    parallel,
};

/// Paths in one call. Each call reads the index, but they run side by side.
const BATCH: usize = 200;

/// The paths that `git ls-files` prints.
pub fn list(checkout: &Checkout, args: &[&str]) -> Result<BTreeSet<String>> {
    paths(checkout, &[&["ls-files", "-z"], args].concat())
}

/// The commit that is checked out, or the empty tree when there is none yet.
pub fn commit(checkout: &Checkout) -> Result<String> {
    let line = |args: &[&str]| Ok::<_, Error>(String::from_utf8_lossy(&output(checkout, args)?).trim().to_owned());
    line(&["rev-parse", "--verify", "HEAD"]).or_else(|_| line(&["hash-object", "-t", "tree", "/dev/null"]))
}

/// The files that have another content in the checkout than in this commit, whatever was staged or committed since. New files are not among them.
pub fn changed_since(checkout: &Checkout, commit: &str, below: &[&str]) -> Result<BTreeSet<String>> {
    let diff = ["diff", "-z", "--name-only", "--relative", "--no-renames", "--no-ext-diff", "--ignore-submodules=all", commit, "--"];
    paths(checkout, &[&diff, below].concat())
}

fn paths(checkout: &Checkout, args: &[&str]) -> Result<BTreeSet<String>> {
    // a name that is no UTF-8 is still there, only not under its own name
    Ok(String::from_utf8_lossy(&output(checkout, args)?).split('\0').filter(|path| !path.is_empty()).map(str::to_owned).collect())
}

fn output(checkout: &Checkout, args: &[&str]) -> Result<Vec<u8>> {
    let mut git = checkout.command("git", checkout.root());
    for (name, _) in checkout.env.iter().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_")) {
        git.env_remove(name);
    }
    let refuse = |why: &str| Error::Fatal(format!("cannot check git ownership ({why}): refusing (fail closed)"));
    // tasks run side by side, and none may keep the user's Git from the index
    let output = git.env("GIT_OPTIONAL_LOCKS", "0").args(args).output().map_err(|e| refuse(&e.to_string()))?;
    if !output.status.success() {
        return Err(refuse(&format!("git {}: {}", args[0], String::from_utf8_lossy(&output.stderr).trim().chars().take(120).collect::<String>())));
    }
    Ok(output.stdout)
}

fn list_below<S: AsRef<str>>(checkout: &Checkout, args: &[&str], paths: &[S]) -> Result<BTreeSet<String>> {
    let paths: BTreeSet<_> = paths.iter().map(|path| format!(":(literal){}", path.as_ref())).collect();
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let batches: Vec<_> = paths.chunks(BATCH).collect();
    let lists = parallel::each(&batches, |batch| list(checkout, &[args, &["--"], batch].concat()))?;
    Ok(lists.into_iter().flatten().collect())
}

pub fn tracked<S: AsRef<str>>(checkout: &Checkout, paths: &[S]) -> Result<BTreeSet<String>> {
    list_below(checkout, &[], paths)
}

/// The user's files at these paths and below: tracked, or neither tracked nor ignored.
pub fn owned<S: AsRef<str>>(checkout: &Checkout, paths: &[S]) -> Result<BTreeSet<String>> {
    list_below(checkout, &["-c", "-o", "--exclude-standard"], paths)
}

/// An in-place task writes only products of the build.
pub fn refuse_owned(checkout: &Checkout, roots: &[String]) -> Result<()> {
    if let Some(file) = owned(checkout, roots)?.first() {
        stop!(
            Fatal,
            "{file} is a user-owned file (git-tracked or not ignored) inside a declared output: tt-cache will not let a build write there (declare a \
             dedicated, ignored output directory)"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::checkout::tests::Sample;

    #[test]
    fn every_owned_file_of_more_than_one_batch() {
        let sample = Sample::new();
        let paths: Vec<_> = (0..1001).map(|n| format!("d{}/f{n:04}", n % 7)).collect();
        paths.iter().for_each(|path| sample.write(path, path));
        sample.write(".gitignore", "d*/\n.turboturbo/\n");
        let owned: BTreeSet<_> = [0, 199, 200, 1000].map(|n| paths[n].clone()).into();
        sample.git(&["add", "-f", "--"].into_iter().chain(owned.iter().map(String::as_str)).collect::<Vec<_>>());
        sample.write("new.txt", "not ignored");
        assert_eq!(super::owned(&sample.checkout, &paths).unwrap(), owned);
        assert_eq!(
            super::owned(&sample.checkout, &["new.txt", "d1"]).unwrap(),
            ["d1/f0001".to_owned(), "new.txt".to_owned()].into_iter().filter(|p| owned.contains(p) || p == "new.txt").collect()
        );
        assert_eq!(tracked(&sample.checkout, &["new.txt", &paths[0]]).unwrap(), [paths[0].clone()].into());
        fs::remove_dir_all(sample.path(".git")).unwrap();
        assert!(matches!(super::owned(&sample.checkout, &paths), Err(Error::Fatal(_))));
    }
}

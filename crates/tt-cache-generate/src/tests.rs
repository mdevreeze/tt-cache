use std::{fs, path::PathBuf, process::Command};

use super::*;

/// A checkout with these files in Git.
pub struct Sample {
    dir: tempfile::TempDir,
}

impl Sample {
    pub fn new(files: &[(&str, &str)]) -> Self {
        let sample = Self { dir: tempfile::tempdir().unwrap() };
        files.iter().for_each(|(path, text)| sample.write(path, text));
        sample.git(&["init", "-q"]);
        sample.git(&["add", "-A", "-f"]);
        sample
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    pub fn write(&self, path: &str, text: &str) {
        fs::create_dir_all(self.path(path).parent().unwrap()).unwrap();
        fs::write(self.path(path), text).unwrap();
    }

    pub fn git(&self, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(self.dir.path()).args(args).status().unwrap().success());
    }

    pub fn repository(&self) -> Repository {
        self.try_repository().unwrap()
    }

    pub fn try_repository(&self) -> Result<Repository, String> {
        let home = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
        Repository::open(&home, self.dir.path(), &Vars::inherited())
    }
}

#[test]
fn the_turborepo_that_comes_with_tt_cache_is_the_pinned_one() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tt-cache/install-turbo.sh");
    assert!(fs::read_to_string(script).unwrap().lines().any(|line| line.split_whitespace().next() == Some(&format!("VERSION={}", crate::render::TURBO))));
}

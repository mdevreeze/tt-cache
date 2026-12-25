use std::path::Path;

use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest as _, Sha256};
use tt_cache_model::{Digest, PackageTool, StoreKey};

/// Everything that decides what is in a store. Its text is the input of the cache key, so any change to the text makes every stored store
/// useless.
pub struct Manifest {
    pub tool: PackageTool,
    /// Path in the repository, and checksum.
    pub lockfiles: Vec<(String, Digest)>,
    /// Name and version of what fills the store.
    pub runtimes: Vec<(&'static str, String)>,
    /// `linux`
    pub system: String,
    /// `x86_64`
    pub processor: String,
    /// Settings that change the layout of the store.
    pub settings: Vec<(&'static str, String)>,
}

/// Whose computer this is. A key that depends on it would never match anywhere else, and would tell others about it.
pub struct Private {
    pub home: String,
    pub user: String,
}

impl Private {
    fn is_in(&self, value: &str) -> bool {
        (self.home.len() > 1 && value.contains(&self.home)) || (self.user.len() >= 3 && value.contains(&self.user))
    }
}

impl Manifest {
    pub fn lockfile(path: &Path, repository: &Path) -> Option<(String, Digest)> {
        let whole = path.canonicalize().ok()?;
        let name = whole.strip_prefix(repository).ok()?.to_str()?.to_owned();
        Some((name, Digest::from_bytes(Sha256::digest(std::fs::read(whole).ok()?).into())))
    }

    /// One fact per line: a word, and values in Base64, so that no value can look like another line. `None` when a value is private.
    pub fn text(&self, private: &Private) -> Option<String> {
        let line = |kind: &str, values: &[&str]| {
            let values: Vec<_> = values.iter().map(|v| (!private.is_in(v)).then(|| STANDARD.encode(v))).collect::<Option<_>>()?;
            Some(format!("{kind} {}\n", values.join(" ")))
        };
        let mut lockfiles: Vec<_> = self.lockfiles.iter().map(|(path, digest)| line("lock", &[path, digest.as_str()])).collect::<Option<_>>()?;
        lockfiles.sort();
        let mut text = "tt-cache-manifest-v3\n".to_owned();
        text += &line("tool", &[self.tool.name()])?;
        text.extend(lockfiles);
        for (name, version) in &self.runtimes {
            text += &line("rt", &[name, version])?;
        }
        text += &line("os", &[&self.system])?;
        text += &line("arch", &[&self.processor])?;
        for (name, value) in &self.settings {
            text += &line("env", &[name, value])?;
        }
        Some(text)
    }

    pub fn key(&self, private: &Private) -> Option<StoreKey> {
        let inputs = Digest::from_bytes(Sha256::digest(self.text(private)?).into());
        StoreKey::new(&inputs, &self.system, &self.processor).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest() -> Manifest {
        Manifest {
            tool: PackageTool::Pnpm,
            lockfiles: vec![("b/pnpm-lock.yaml".into(), Digest::from_bytes([1; 32])), ("a.yaml".into(), Digest::from_bytes([2; 32]))],
            runtimes: vec![("node", "v24.1.0".into()), ("pnpm", "11.2.0".into())],
            system: "linux".into(),
            processor: "x86_64".into(),
            settings: vec![("TT_CACHE_SALT", "x y".into())],
        }
    }

    fn private(home: &str, user: &str) -> Private {
        Private { home: home.into(), user: user.into() }
    }

    /// Expected value: `sha256sum` of the lines that the script it replaces would have made.
    #[test]
    fn the_key_stays_what_it_was() {
        let nobody = private("/home/someone", "someone");
        let text = manifest().text(&nobody).unwrap();
        assert!(text.starts_with("tt-cache-manifest-v3\ntool cG5wbQ==\nlock YS55YW1s MDIw"), "{text}");
        assert!(text.ends_with("rt bm9kZQ== djI0LjEuMA==\nrt cG5wbQ== MTEuMi4w\nos bGludXg=\narch eDg2XzY0\nenv VFRfQ0FDSEVfU0FMVA== eCB5\n"), "{text}");
        assert_eq!(manifest().key(&nobody).unwrap().as_str(), "19cf91d064f918696a24f54f4c43764b-linux-x86_64");
    }

    #[test]
    fn nothing_private_gets_into_a_key() {
        assert!(manifest().key(&private("/", "ab")).is_some());
        let mut leaks = manifest();
        leaks.settings[0].1 = "/home/dana/x".into();
        assert!(leaks.key(&private("/home/dana", "")).is_none());
        assert!(leaks.key(&private("/root", "dana")).is_none());
    }

    #[test]
    fn a_lockfile_is_in_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("repo")).unwrap();
        for file in ["repo/a.lock", "b.lock"] {
            std::fs::write(root.join(file), "").unwrap();
        }
        assert_eq!(Manifest::lockfile(&root.join("repo/../repo/a.lock"), &root.join("repo")).unwrap().0, "a.lock");
        assert!(Manifest::lockfile(&root.join("b.lock"), &root.join("repo")).is_none());
    }
}

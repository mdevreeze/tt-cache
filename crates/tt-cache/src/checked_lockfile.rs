//! pnpm checks every package of a lockfile against the registry, and notes in its cache folder which lockfile passed, and under which rules. An install
//! of some packages waits for that check. A new machine has no such note, so trusted CI keeps it in the shared cache, for runs with the same lockfile.
//!
//! The check stays on. The name of the note has the exact content of the lockfile, and pnpm compares the lockfile and its rules with the note again.

use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tt_cache_model::ObjectName;
use tt_cache_stage::hash;
use tt_cache_storage::{Created, Storage, StorageError, Stored, Writer};

const LOCKFILE: &str = "pnpm-lock.yaml";
/// Those of large repositories have 1 KB.
const LARGEST: u64 = 64 << 10;

/// The note about the lockfile of this checkout.
#[derive(Clone)]
pub struct Note {
    name: ObjectName,
    /// Where pnpm looks for it, with a line for each lockfile.
    file: PathBuf,
    lockfile_size: u64,
}

impl Note {
    /// `None` when there is no lockfile, or when this machine has a note about it. `pnpm` is its version.
    pub fn missing(checkout: &Path, caches: &Path, pnpm: &str, salt: &str) -> Option<Self> {
        let lockfile = fs::read(checkout.join(LOCKFILE)).ok()?;
        // these have pnpm's rules, and the registries
        let settings = ["pnpm-workspace.yaml", ".npmrc"].map(|name| fs::read(checkout.join(name)).ok().map(|text| hash::of_bytes(&text).to_string()));
        let inputs = json!([salt, pnpm, hash::of_bytes(&lockfile).to_string(), settings]);
        let name = ObjectName::checked_lockfile(&hash::of_bytes(inputs.to_string().as_bytes()));
        let note = Self { name, file: caches.join("pnpm/lockfile-verified.jsonl"), lockfile_size: lockfile.len() as u64 };
        note.read().is_none().then_some(note)
    }

    /// Puts it in place for pnpm. `false` when the cache does not have it.
    pub async fn fetch(&self, storage: &Storage, stop: &CancellationToken) -> Result<bool, StorageError> {
        let Some(stored) = storage.head(&self.name).await? else {
            return Ok(false);
        };
        if stored.size > LARGEST {
            return Err(StorageError::Damaged);
        }
        let work = tempfile::tempdir().map_err(unusable)?;
        let download = work.path().join("note");
        if !storage.download_known(&self.name, &download, &stored, stop).await? {
            return Ok(false);
        }
        let note = self.only_this(&fs::read_to_string(download).map_err(unusable)?).ok_or(StorageError::Damaged)?;
        self.put(&note).map_err(unusable)?;
        Ok(true)
    }

    /// The file can be there: pnpm also notes the lockfile of its own version, when it installs that.
    fn put(&self, note: &str) -> io::Result<()> {
        fs::create_dir_all(self.file.parent().unwrap_or(Path::new(".")))?;
        File::options().create(true).append(true).open(&self.file)?.write_all(note.as_bytes())
    }

    /// What pnpm noted on this machine. `None` when it did not check the lockfile.
    pub fn read(&self) -> Option<String> {
        self.only_this(&fs::read_to_string(&self.file).ok()?)
    }

    pub async fn store(&self, storage: &Storage, writer: &Writer, note: &str, stop: &CancellationToken) -> Result<Created, StorageError> {
        let work = tempfile::tempdir().map_err(unusable)?;
        let file = work.path().join("note");
        fs::write(&file, note).map_err(unusable)?;
        let stored = Stored { size: note.len() as u64, digest: Some(hash::of_bytes(note.as_bytes())) };
        storage.create(writer, &self.name, &file, &stored, stop).await
    }

    /// The line about this lockfile, without what is different on every machine. pnpm then compares the content of the lockfile, and not its time.
    fn only_this(&self, notes: &str) -> Option<String> {
        notes.lines().rev().find_map(|line| {
            let mut note: Value = serde_json::from_str(line).ok()?;
            let lockfile = note.get_mut("lockfile")?.as_object_mut()?;
            let path = Path::new(lockfile.get("path")?.as_str()?);
            // pnpm also has a lockfile of its own, for its version
            let is_this = path.ends_with(LOCKFILE) && lockfile.get("size")?.as_u64() == Some(self.lockfile_size);
            if !is_this {
                return None;
            }
            for (name, value) in lockfile.iter_mut() {
                match name.as_str() {
                    // pnpm 12.4 passes over a note without an absolute path
                    "path" => *value = "/pnpm-lock.yaml".into(),
                    "mtimeNs" | "ctimeNs" | "inode" => *value = "0".into(),
                    _ => {}
                }
            }
            Some(format!("{note}\n")).filter(|line| line.len() as u64 <= LARGEST)
        })
    }
}

fn unusable(error: io::Error) -> StorageError {
    StorageError::File(error.kind())
}

#[cfg(test)]
mod tests {
    use tt_cache_model::WritesFrom;
    use tt_cache_storage::{CiRun, Credential, Sas};

    use super::*;

    struct Sample {
        checkout: tempfile::TempDir,
        caches: tempfile::TempDir,
    }

    impl Sample {
        fn new(lockfile: &str) -> Self {
            let sample = Self { checkout: tempfile::tempdir().unwrap(), caches: tempfile::tempdir().unwrap() };
            sample.write(LOCKFILE, lockfile);
            sample
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.checkout.path().join(name), text).unwrap();
        }

        fn missing(&self) -> Option<Note> {
            Note::missing(self.checkout.path(), self.caches.path(), "11.23.0", "")
        }

        fn note(&self) -> Note {
            self.missing().unwrap()
        }

        fn file(&self) -> PathBuf {
            self.caches.path().join("pnpm/lockfile-verified.jsonl")
        }

        /// As pnpm does.
        fn check(&self, lines: &[String]) {
            fs::create_dir_all(self.caches.path().join("pnpm")).unwrap();
            fs::write(self.file(), lines.concat()).unwrap();
        }
    }

    fn line(path: &str, size: usize) -> String {
        let lockfile = json!({ "hash": "abc=", "path": path, "size": size, "mtimeNs": "17", "ctimeNs": "18", "inode": "19" });
        format!("{}\n", json!({ "lockfile": lockfile, "verifiedAt": "2027-01-02T09:04:55.806Z", "policy": { "minimumReleaseAge": 1440 } }))
    }

    fn writer() -> Writer {
        let ci = CiRun { azure_pipelines: Some("True".to_owned()), ..CiRun::default() };
        Writer::for_trusted_ci(Some(WritesFrom::AnyBranch), &ci, &Credential::Sas(Sas::parse("sp=racwl&sig=x").unwrap())).unwrap()
    }

    #[tokio::test]
    async fn another_machine_gets_the_note() {
        let (storage, stop, first) = (Storage::in_memory(), CancellationToken::new(), Sample::new("one"));
        let note = first.note();
        assert_eq!(note.fetch(&storage, &stop).await, Ok(false));
        assert!(note.read().is_none() && !first.file().exists());
        first.check(&[line("/a/pnpm-lock.yaml", 99), line("/a/pnpm-lock.yaml", 3), line("/engine/lock.yaml", 3)]);
        let text = note.read().unwrap();
        assert_eq!(note.store(&storage, &writer(), &text, &stop).await, Ok(Created::New));
        assert!(first.missing().is_none(), "this machine has a note about it");

        // where pnpm has noted something else
        let (second, other) = (Sample::new("one"), line("/pnpm-engine/pnpm-lock.yaml", 99));
        second.check(std::slice::from_ref(&other));
        assert_eq!(second.note().fetch(&storage, &stop).await, Ok(true));
        let got = fs::read_to_string(second.file()).unwrap();
        assert_eq!(got, other + &text);
        let got: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(got["lockfile"], json!({ "hash": "abc=", "path": "/pnpm-lock.yaml", "size": 3, "mtimeNs": "0", "ctimeNs": "0", "inode": "0" }));
        assert_eq!(got["policy"]["minimumReleaseAge"], 1440);
    }

    #[tokio::test]
    async fn a_change_gets_no_note() {
        let (storage, stop, first) = (Storage::in_memory(), CancellationToken::new(), Sample::new("one"));
        first.note().store(&storage, &writer(), &line("/pnpm-lock.yaml", 3), &stop).await.unwrap();
        for (name, text) in [(LOCKFILE, "two"), ("pnpm-workspace.yaml", "minimumReleaseAge: 9"), (".npmrc", "registry=https://example.invalid")] {
            let changed = Sample::new("one");
            changed.write(name, text);
            assert_eq!(changed.note().fetch(&storage, &stop).await, Ok(false), "{name}");
            assert!(!changed.file().exists());
        }
        for (pnpm, salt) in [("12.29.0", ""), ("11.23.0", "x")] {
            assert_ne!(Note::missing(first.checkout.path(), first.caches.path(), pnpm, salt).unwrap().name, first.note().name);
        }
    }

    #[tokio::test]
    async fn an_unusable_note_is_not_put_in_place() {
        let (stop, sample) = (CancellationToken::new(), Sample::new("one"));
        for text in ["not json\n".to_owned(), line("/pnpm-lock.yaml", 4), " ".repeat(LARGEST as usize + 1)] {
            let storage = Storage::in_memory();
            sample.note().store(&storage, &writer(), &text, &stop).await.unwrap();
            assert_eq!(sample.note().fetch(&storage, &stop).await, Err(StorageError::Damaged));
            assert!(!sample.file().exists());
        }
    }
}

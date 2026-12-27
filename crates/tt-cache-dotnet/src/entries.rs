//! After the build: makes cache entries from the outputs that the MSBuild task put aside.
//!
//! The task only copies the outputs of a compile to `pending/<key>/`, because the build waits for it. The slow part happens here: checksums, compression and
//! the write. An entry is a zip with the outputs and `manifest.json`, which has the key and the checksum of each output. The readers are `Entry.Read` in
//! `TtCompileCache.cs` and `entry.rs` of the native library. The other writers are `Entry.Write` and `save.rs`: change the format in all of them.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    fs::{self, File},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde::Deserialize;
use serde_json::json;
use tempfile::NamedTempFile;
use tt_cache_stage::{hash, parallel};
use zip::{CompressionMethod, DateTime, ZipWriter, write::SimpleFileOptions};

/// `manifest.json` in a folder that the task left.
#[derive(Deserialize)]
struct Pending {
    key: String,
    /// The project, for the summary.
    node: String,
    /// The entry may be uploaded.
    spool: bool,
    /// `true`, or nothing when the compiler did not write that output.
    files: BTreeMap<String, Option<bool>>,
    /// The file names, for people.
    #[serde(default)]
    names: BTreeMap<String, String>,
}

static MEMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\d+-[A-Za-z_]+$").unwrap());

impl Pending {
    fn read(folder: &Path) -> Option<Self> {
        let pending: Self = serde_json::from_slice(&fs::read(folder.join("manifest.json")).ok()?).ok()?;
        let is_key = pending.key.len() == 64 && pending.key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let is_good = is_key
            && folder.file_name().is_some_and(|name| name == &*pending.key)
            && !pending.node.contains(['\r', '\n', '\t'])
            && pending.files.iter().all(|(name, is_there)| MEMBER.is_match(name) && *is_there != Some(false));
        is_good.then_some(pending)
    }

    /// The entry is there as a whole, or not at all.
    fn write_entry(&self, folder: &Path, entry: &Path) -> io::Result<()> {
        let to = entry.parent().unwrap_or(entry);
        fs::create_dir_all(to)?;
        let mut zip = ZipWriter::new(BufWriter::new(NamedTempFile::new_in(to)?));
        // the same outputs give the same bytes
        let dated = SimpleFileOptions::default().last_modified_time(DateTime::default());
        let mut checksums = BTreeMap::new();
        for (name, is_there) in &self.files {
            let checksum = if is_there.is_some() {
                let mut output = File::open(folder.join(name))?;
                zip.start_file(name, dated.compression_method(CompressionMethod::Deflated).compression_level(Some(1)))?;
                Some(hash::copy(&mut output, &mut zip)?.0.to_string())
            } else {
                None
            };
            checksums.insert(name, checksum);
        }
        let names: BTreeMap<_, _> = self.names.iter().filter(|(name, _)| self.files.get(*name).is_some_and(Option::is_some)).collect();
        zip.start_file("manifest.json", dated.compression_method(CompressionMethod::Stored))?;
        zip.write_all(json!({ "files": checksums, "key": self.key, "names": names }).to_string().as_bytes())?;
        zip.finish()?.into_inner().map_err(io::IntoInnerError::into_error)?.persist(entry)?;
        Ok(())
    }
}

/// `run` is the folder of this run, and `entries` the local cache. A problem costs one entry. It goes to the events of the run, for the summary.
pub fn write_all(run: &Path, entries: &Path) -> io::Result<()> {
    let (pending, events, spool) = (run.join("pending"), run.join("events"), run.join("spool"));
    if !pending.is_dir() {
        return Ok(());
    }
    // without a manifest the task did not finish
    let is_whole = |folder: &PathBuf| !folder.is_symlink() && folder.join("manifest.json").is_file();
    let mut folders: Vec<_> = fs::read_dir(&pending)?.flatten().map(|entry| entry.path()).filter(is_whole).collect();
    folders.sort();

    let write = |folder: &PathBuf| -> Result<String, String> {
        let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let failed = |why: &str| format!("flush\tsave-error\t{} {why}\n", name.chars().take(16).collect::<String>());
        let Some(saved) = Pending::read(folder) else { return Err(failed("bad manifest")) };
        let key = &saved.key;
        let write = || {
            saved.write_entry(folder, &entries.join(&key[..2]).join(format!("{key}.zip")))?;
            if saved.spool {
                fs::create_dir_all(&spool)?;
                fs::write(spool.join(key), format!("{}\n", saved.node))?;
            }
            Ok(())
        };
        // the kind only: a message can have a path
        write().map(|()| format!("{}\tsaved\t{key}\n", saved.node)).map_err(|e: io::Error| failed(&format!("{:?}", e.kind())))
    };
    let lines = parallel::each(&folders, |folder| Ok::<_, Infallible>(write(folder).unwrap_or_else(|problem| problem)));
    let Ok(lines) = lines;
    fs::remove_dir_all(&pending)?;
    fs::create_dir_all(&events)?;
    let mut log = File::options().create(true).append(true).open(events.join("saved.log"))?;
    log.write_all(lines.concat().as_bytes())
}

#[cfg(test)]
mod tests {
    use std::{io::Read, os::unix::fs::PermissionsExt};

    use serde_json::Value;
    use zip::ZipArchive;

    use super::*;

    struct Sample(tempfile::TempDir);

    impl Sample {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn put_aside(&self, key: &str, spool: bool, files: &[(&str, Option<&[u8]>)]) -> PathBuf {
            let folder = self.0.path().join("run/pending").join(key);
            fs::create_dir_all(&folder).unwrap();
            let there: BTreeMap<_, _> = files.iter().map(|(name, data)| (name, data.map(|_| true))).collect();
            let names: BTreeMap<_, _> = files.iter().map(|(name, _)| (name, format!("{name} é.dll"))).collect();
            for (name, data) in files {
                if let Some(data) = data {
                    fs::write(folder.join(name), data).unwrap();
                }
            }
            let manifest = json!({ "key": key, "node": "App é|net10.0|", "spool": spool, "files": there, "names": names });
            fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
            folder
        }

        /// The events.
        fn write(&self) -> String {
            write_all(&self.0.path().join("run"), &self.0.path().join("entries")).unwrap();
            assert!(!self.0.path().join("run/pending").exists());
            fs::read_to_string(self.0.path().join("run/events/saved.log")).unwrap()
        }

        fn entry(&self, key: &str) -> PathBuf {
            self.0.path().join("entries").join(&key[..2]).join(format!("{key}.zip"))
        }

        fn spool(&self) -> Vec<String> {
            let files = fs::read_dir(self.0.path().join("run/spool")).into_iter().flatten().flatten();
            files.map(|file| file.file_name().into_string().unwrap()).collect()
        }
    }

    #[test]
    fn an_entry_has_the_outputs_and_their_checksums() {
        let sample = Sample::new();
        let (key, other) = ("a".repeat(64), "b".repeat(64));
        let big: Vec<u8> = (0..200_000_u32).flat_map(|i| (i % 7919).to_le_bytes()).collect();
        let files: [(&str, Option<&[u8]>); 4] =
            [("0-OutputAssembly", Some(&big)), ("1-OutputRefAssembly", Some(b"ref")), ("2-DocumentationFile", None), ("3-PdbFile", Some(b""))];
        sample.put_aside(&key, true, &files);
        sample.put_aside(&other, false, &[("0-OutputAssembly", Some(b"x"))]);
        fs::create_dir_all(sample.0.path().join("run/pending").join("c".repeat(64))).unwrap();
        fs::create_dir_all(sample.entry(&other).parent().unwrap()).unwrap();
        fs::write(sample.entry(&other), "damaged").unwrap();

        assert_eq!(sample.write(), format!("App é|net10.0|\tsaved\t{key}\nApp é|net10.0|\tsaved\t{other}\n"));
        assert_eq!(sample.spool(), [&*key], "only what may be uploaded");
        let first = fs::read(sample.entry(&key)).unwrap();
        assert_eq!(fs::metadata(sample.entry(&key)).unwrap().permissions().mode() & 0o777, 0o600);
        let mut zip = ZipArchive::new(io::Cursor::new(&first)).unwrap();
        assert_eq!(
            zip.file_names().map(|name| name.unwrap().into_owned()).collect::<Vec<_>>(),
            ["0-OutputAssembly", "1-OutputRefAssembly", "3-PdbFile", "manifest.json"]
        );
        let mut read = |name: &str| {
            let mut data = Vec::new();
            zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
            data
        };
        assert_eq!(read("0-OutputAssembly"), big);
        let manifest: Value = serde_json::from_slice(&read("manifest.json")).unwrap();
        let sum = |data: &[u8]| hash::of_bytes(data).to_string();
        let sums = json!({ "0-OutputAssembly": sum(&big), "1-OutputRefAssembly": sum(b"ref"), "2-DocumentationFile": null, "3-PdbFile": sum(b"") });
        assert_eq!((&manifest["key"], &manifest["files"]), (&json!(key), &sums));
        assert_eq!(manifest["names"].as_object().unwrap().len(), 3, "a file that is not there has no name");
        assert!(ZipArchive::new(File::open(sample.entry(&other)).unwrap()).is_ok(), "a new one replaces a damaged one");

        sample.put_aside(&key, true, &files);
        sample.write();
        assert_eq!(fs::read(sample.entry(&key)).unwrap(), first, "the same outputs give the same bytes");
    }

    #[test]
    fn a_problem_costs_one_entry() {
        let sample = Sample::new();
        let (gone, bad, good) = ("c".repeat(64), "d".repeat(64), "e".repeat(64));
        fs::remove_file(sample.put_aside(&gone, true, &[("0-X", Some(b"x")), ("1-Y", Some(b"y"))]).join("1-Y")).unwrap();
        let folder = sample.put_aside(&bad, true, &[]);
        let manifest = json!({ "key": bad, "node": "n", "spool": true, "files": { "../x": true } });
        fs::write(folder.join("manifest.json"), manifest.to_string()).unwrap();
        sample.put_aside(&good, true, &[("0-X", Some(b"x"))]);
        let events = sample.write();
        let (gone_line, bad_line) =
            (format!("flush\tsave-error\t{} NotFound\n", &gone[..16]), format!("flush\tsave-error\t{} bad manifest\n", &bad[..16]));
        assert_eq!(events, format!("{gone_line}{bad_line}App é|net10.0|\tsaved\t{good}\n"));
        assert!(!sample.entry(&gone).exists() && sample.entry(&good).exists());
        assert_eq!(fs::read_dir(sample.entry(&gone).parent().unwrap()).unwrap().count(), 0, "no temporary file");
        assert_eq!(sample.spool(), [good]);
    }
}

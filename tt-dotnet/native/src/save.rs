//! Saving a compile: the snapshot of its outputs right after Csc, and the entry made from files.
//!
//! Both requests end in the members: u32 count, per member: name (`<i>-<Csc parameter>`), source path (empty: the compiler wrote
//! no such output) and the output's file name (empty: none).  The caller decides what is present; a source it names that
//! cannot be read is an error, never an absent output.
//!
//! `snapshot`: u32 abi, pending directory, key, node, u8 spool, members.
//! `write_entry`: u32 abi, u32 file mode, destination, key, members.
//!
//! Each leaves either the whole result under its final name, by rename, or nothing.

use crate::entry::{lower_hex, temporary, MAX_BYTES, MAX_OUTPUTS};
use crate::hash::{finish, open_shared};
use crate::wire::Reader;
use crate::{BAD_REQUEST, IO, NOT_ACCEPTED};
use ring::digest::{Context, SHA256};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipWriter};

struct Member<'a> {
    name: &'a str,
    source: Option<&'a Path>,
    file_name: &'a str,
}

/// every name is one plain file name, none twice and none `manifest.json`: nothing lands outside the directory or the zip root
fn members<'a>(r: &mut Reader<'a>) -> Result<Vec<Member<'a>>, i32> {
    let count = r.u32()? as usize;
    if count > MAX_OUTPUTS {
        return Err(BAD_REQUEST);
    }
    let mut members: Vec<Member<'a>> = Vec::with_capacity(count);
    for _ in 0..count {
        let name = r.text()?;
        let source = r.bytes()?;
        let file_name = r.text()?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || members.iter().any(|m| m.name == name)
        {
            return Err(BAD_REQUEST);
        }
        let source = match source.first() {
            None => None,
            Some(b'/') if !source.contains(&0) => Some(Path::new(std::ffi::OsStr::from_bytes(source))),
            Some(_) => return Err(BAD_REQUEST),
        };
        members.push(Member { name, source, file_name });
    }
    if !r.is_empty() {
        return Err(BAD_REQUEST);
    }
    Ok(members)
}

/// removes the temporary file or directory unless it was renamed to its final name: also on a panic
struct Temporary {
    path: PathBuf,
    kept: bool,
}

impl Drop for Temporary {
    fn drop(&mut self) {
        if !self.kept {
            let _ = std::fs::remove_dir_all(&self.path).or_else(|_| std::fs::remove_file(&self.path));
        }
    }
}

fn names<'a>(members: &[Member<'a>]) -> BTreeMap<&'a str, &'a str> {
    members.iter().filter(|m| m.source.is_some() && !m.file_name.is_empty()).map(|m| (m.name, m.file_name)).collect()
}

/// one file per present output, named like its entry member, and `manifest.json`: copied now (a reflink or an in-kernel copy
/// where the file system has one), so that later targets may rewrite the outputs
pub(crate) fn snapshot(request: &[u8]) -> Result<(), i32> {
    let mut r = Reader::new(request)?;
    let dir = r.path()?;
    let (key, node) = (r.text()?, r.text()?);
    let spool = match r.u8()? {
        0 => false,
        1 => true,
        _ => return Err(BAD_REQUEST),
    };
    let members = members(&mut r)?;
    // `manifest.json` of a pending directory: what `tt-cache dotnet save-local` reads.  serde_json writes an object's names in order
    let files: BTreeMap<&str, Option<bool>> = members.iter().map(|m| (m.name, m.source.map(|_| true))).collect();
    let manifest = json!({"files": files, "key": key, "names": names(&members), "node": node, "spool": spool});
    let manifest = serde_json::to_vec(&manifest).map_err(|_| BAD_REQUEST)?;
    copy_all(dir, &members, &manifest).map_err(|_| IO)
}

fn copy_all(dir: &Path, members: &[Member<'_>], manifest: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let (tmp, ()) = temporary(dir, |tmp| std::fs::create_dir(tmp))?;
    let mut tmp = Temporary { path: tmp.into(), kept: false };
    for m in members {
        if let Some(source) = m.source {
            std::fs::copy(source, tmp.path.join(m.name))?;
        }
    }
    std::fs::write(tmp.path.join("manifest.json"), manifest)?;
    match std::fs::rename(&tmp.path, dir) {
        Ok(()) => tmp.kept = true,
        // the same key twice in one build: the first snapshot stays
        Err(_) if dir.join("manifest.json").is_file() => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn io(_: impl std::fmt::Debug) -> i32 {
    IO
}

/// the zip of `tt-cache dotnet save-local`: deflated members in the order given, then the stored manifest, all dated 1980-01-01.  Each
/// source is read once, in chunks: its digest is of exactly the bytes that went in
pub(crate) fn write_entry(request: &[u8]) -> Result<(), i32> {
    let mut r = Reader::new(request)?;
    let mode = r.u32()?;
    let destination = r.path()?;
    let key = r.text()?;
    let members = members(&mut r)?;
    if let Some(dir) = destination.parent() {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let (tmp, file) =
        temporary(destination, |tmp| OpenOptions::new().write(true).create_new(true).mode(mode & 0o666).open(tmp)).map_err(io)?;
    let mut tmp = Temporary { path: tmp.into(), kept: false };

    let dated = SimpleFileOptions::default().last_modified_time(DateTime::default());
    // level 2: in zlib-rs the size of level 1 of the zlib-ng that .NET and Python deflate with (its level 1 is a fifth larger)
    let deflated = dated.compression_method(CompressionMethod::Deflated).compression_level(Some(2));
    let mut zip = ZipWriter::new(BufWriter::new(file));
    let mut files = BTreeMap::new();
    let mut buffer = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    for m in &members {
        let Some(source) = m.source else {
            files.insert(m.name, None);
            continue;
        };
        let mut input = open_shared(source).map_err(io)?;
        zip.start_file(m.name, deflated).map_err(io)?;
        let mut hash = Context::new(&SHA256);
        loop {
            let n = match input.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Err(IO),
            };
            total = total.saturating_add(n);
            if total > MAX_BYTES {
                return Err(NOT_ACCEPTED);
            }
            hash.update(&buffer[..n]);
            zip.write_all(&buffer[..n]).map_err(io)?;
        }
        files.insert(m.name, Some(lower_hex(&finish(hash).map_err(io)?)));
    }
    // what `Entry.Read` and [`crate::entry`] verify
    let manifest = json!({"files": files, "key": key, "names": names(&members)});
    let manifest = serde_json::to_vec(&manifest).map_err(|_| BAD_REQUEST)?;
    zip.start_file("manifest.json", dated.compression_method(CompressionMethod::Stored)).map_err(io)?;
    zip.write_all(&manifest).map_err(io)?;
    // into_inner, not drop: a write that fails at the last flush must not be renamed into place
    zip.finish().map_err(io)?.into_inner().map_err(io)?;
    std::fs::rename(&tmp.path, destination).map_err(io)?;
    tmp.kept = true;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{entry, ABI};

    fn put(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
    }

    fn put_members(q: &mut Vec<u8>, members: &[(&str, Option<&Path>)]) {
        q.extend((members.len() as u32).to_le_bytes());
        for (name, source) in members {
            put(q, name.as_bytes());
            put(q, source.map_or(b"".as_slice(), |p| p.as_os_str().as_bytes()));
            put(q, source.map_or(b"".as_slice(), |_| b"a.dll"));
        }
    }

    fn entry_request(destination: &Path, members: &[(&str, Option<&Path>)]) -> Vec<u8> {
        let mut q = ABI.to_le_bytes().to_vec();
        q.extend(0o600u32.to_le_bytes());
        put(&mut q, destination.as_os_str().as_bytes());
        put(&mut q, b"k");
        put_members(&mut q, members);
        q
    }

    fn snapshot_request(dir: &Path, members: &[(&str, Option<&Path>)]) -> Vec<u8> {
        let mut q = ABI.to_le_bytes().to_vec();
        put(&mut q, dir.as_os_str().as_bytes());
        put(&mut q, b"k");
        put(&mut q, "node é".as_bytes());
        q.push(1);
        put_members(&mut q, members);
        q
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ttdn-save-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// restore, by this library's own reader, to `out/<member>`
    fn restore(zip: &[u8], out: &Path, members: &[&str]) -> Result<(), i32> {
        let mut q = ABI.to_le_bytes().to_vec();
        put(&mut q, b"k");
        put(&mut q, out.join("kept.zip").as_os_str().as_bytes());
        q.extend((members.len() as u32).to_le_bytes());
        for m in members {
            put(&mut q, m.as_bytes());
            put(&mut q, out.join(m).as_os_str().as_bytes());
        }
        entry::restore(&q, zip)
    }

    #[test]
    fn an_entry_is_read_back_and_is_the_same_bytes_every_time() {
        let dir = scratch("entry");
        let (dll, empty, to) = (dir.join("a.dll"), dir.join("empty"), dir.join("local/ab/k.zip"));
        let content: Vec<u8> = (0..300_000u32).flat_map(|i| (i % 7919).to_le_bytes()).collect();
        std::fs::write(&dll, &content).unwrap();
        std::fs::write(&empty, b"").unwrap();
        let members: [(&str, Option<&Path>); 3] = [("0-a", Some(&dll)), ("1-b", None), ("2-c", Some(&empty))];
        write_entry(&entry_request(&to, &members)).unwrap();
        let first = std::fs::read(&to).unwrap();
        write_entry(&entry_request(&to, &members)).unwrap();
        assert_eq!(first, std::fs::read(&to).unwrap());
        assert_eq!(names_in(&dir.join("local/ab")), ["k.zip"], "no temporary file left");
        restore(&first, &dir.join("out"), &["0-a", "1-b", "2-c"]).unwrap();
        assert_eq!(std::fs::read(dir.join("out/0-a")).unwrap(), content);
        assert_eq!(std::fs::read(dir.join("out/2-c")).unwrap(), b"");
        assert!(!dir.join("out/1-b").exists());

        // a source that cannot be read: the earlier entry stays and nothing else does
        std::fs::remove_file(&dll).unwrap();
        assert_eq!(write_entry(&entry_request(&to, &members)), Err(IO));
        assert_eq!(std::fs::read(&to).unwrap(), first);
        assert_eq!(names_in(&dir.join("local/ab")), ["k.zip"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_snapshot_is_whole_or_absent_and_stays_as_taken() {
        let dir = scratch("snapshot");
        let (dll, gone, pending) = (dir.join("a.dll"), dir.join("gone"), dir.join("pending/k"));
        std::fs::write(&dll, b"as compiled").unwrap();
        assert_eq!(snapshot(&snapshot_request(&pending, &[("0-a", Some(&dll)), ("1-b", Some(&gone))])), Err(IO));
        assert!(names_in(&dir.join("pending")).is_empty(), "nothing of a snapshot that failed");

        snapshot(&snapshot_request(&pending, &[("0-a", Some(&dll)), ("1-b", None)])).unwrap();
        std::fs::write(&dll, b"rewritten by a later target").unwrap();
        assert_eq!(std::fs::read(pending.join("0-a")).unwrap(), b"as compiled");
        assert_eq!(names_in(&pending), ["0-a", "manifest.json"]);
        assert_eq!(
            std::fs::read_to_string(pending.join("manifest.json")).unwrap(),
            r#"{"files":{"0-a":true,"1-b":null},"key":"k","names":{"0-a":"a.dll"},"node":"node é","spool":true}"#
        );
        // the same key again: the first stays
        snapshot(&snapshot_request(&pending, &[("0-a", Some(&dll))])).unwrap();
        assert_eq!(std::fs::read(pending.join("0-a")).unwrap(), b"as compiled");
        assert_eq!(names_in(&dir.join("pending")), ["k"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn member_names_cannot_leave_the_directory() {
        let dir = scratch("names");
        let source = dir.join("a");
        std::fs::write(&source, b"x").unwrap();
        for bad in ["", "..", "../a", "a/b", "manifest.json", "0-a\0"] {
            let members: [(&str, Option<&Path>); 1] = [(bad, Some(&source))];
            assert_eq!(snapshot(&snapshot_request(&dir.join("pending/k"), &members)), Err(BAD_REQUEST), "{bad:?}");
            assert_eq!(write_entry(&entry_request(&dir.join("k.zip"), &members)), Err(BAD_REQUEST), "{bad:?}");
        }
        assert_eq!(write_entry(&entry_request(&dir.join("k.zip"), &[("a", None), ("a", None)])), Err(BAD_REQUEST));
        let good = entry_request(&dir.join("k.zip"), &[("0-a", Some(&source))]);
        for cut in 0..good.len() {
            assert!(write_entry(&good[..cut]).is_err());
        }
        assert_eq!(names_in(&dir), ["a"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

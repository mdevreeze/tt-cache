//! Verifying a cache entry and writing its outputs: every member is checked before the first file is written.
//!
//! Request: u32 abi, key, entry path, u32 outputs, per output: member name, destination path.  The entry is the zip that
//! [`crate::save`], `dncache.py` or `Entry.Write` made: manifest.json {key, files: {member: sha256|null}} and one member per
//! present output.
//!
//! `restore_file`: the entry is the file at the entry path (the local cache).
//! `restore`: the entry is the caller's bytes (a download); once the outputs are written, a copy is kept at the entry path.
//!
//! This reads only the plain zip those write and accepts nothing that `Entry.Read` (TtCompileCache.cs) would not; anything
//! else is NOT_ACCEPTED, and the caller's reader decides whether the entry is corrupt.

use crate::hash::open_shared;
use crate::wire::Reader;
use crate::{ABSENT, BAD_REQUEST, IO, NOT_ACCEPTED};
use flate2::read::DeflateDecoder;
use ring::digest::{digest, SHA256};
use serde::de::{Deserialize, Deserializer, Error, MapAccess, Visitor};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// `Shared.MaxEntryBytes`
pub(crate) const MAX_BYTES: usize = 512 * 1024 * 1024;
pub(crate) const MAX_OUTPUTS: usize = 64;

struct Member<'a> {
    method: usize,
    size: usize,
    data: &'a [u8],
}

fn u16_at(b: &[u8], at: usize) -> Result<usize, i32> {
    let s = b.get(at..at + 2).ok_or(NOT_ACCEPTED)?;
    Ok(usize::from(u16::from_le_bytes([s[0], s[1]])))
}

fn u32_at(b: &[u8], at: usize) -> Result<usize, i32> {
    let s = b.get(at..at + 4).ok_or(NOT_ACCEPTED)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
}

/// the members by name, from the central directory: one disk, no zip64, no encryption, no comment, no name twice
fn members(zip: &[u8]) -> Result<HashMap<&[u8], Member<'_>>, i32> {
    let end = zip.len().checked_sub(22).ok_or(NOT_ACCEPTED)?;
    let count = u16_at(zip, end + 10)?;
    let (size, start) = (u32_at(zip, end + 12)?, u32_at(zip, end + 16)?);
    if u32_at(zip, end)? != 0x0605_4b50
        || u32_at(zip, end + 4)? != 0
        || u16_at(zip, end + 8)? != count
        || u16_at(zip, end + 20)? != 0
        || count > MAX_OUTPUTS + 1
        || start.checked_add(size) != Some(end)
    {
        return Err(NOT_ACCEPTED);
    }
    let mut found = HashMap::new();
    let mut at = start;
    for _ in 0..count {
        let (flags, method) = (u16_at(zip, at + 8)?, u16_at(zip, at + 10)?);
        let (packed, size) = (u32_at(zip, at + 20)?, u32_at(zip, at + 24)?);
        let (name_len, extra, comment) = (u16_at(zip, at + 28)?, u16_at(zip, at + 30)?, u16_at(zip, at + 32)?);
        let local = u32_at(zip, at + 42)?;
        let name = zip.get(at + 46..at + 46 + name_len).ok_or(NOT_ACCEPTED)?;
        // a member that starts on another disk: ZipArchive refuses to open it
        if u32_at(zip, at)? != 0x0201_4b50
            || flags & 1 != 0
            || !(method == 0 || method == 8)
            || size > MAX_BYTES
            || u16_at(zip, at + 34)? != 0
        {
            return Err(NOT_ACCEPTED);
        }
        // the data follows the local header, which has its own name and extra lengths
        let data_at = local + 30 + u16_at(zip, local + 26)? + u16_at(zip, local + 28)?;
        if u32_at(zip, local)? != 0x0403_4b50
            || u16_at(zip, local + 8)? != method
            || zip.get(local + 30..local + 30 + u16_at(zip, local + 26)?) != Some(name)
            || data_at.checked_add(packed).is_none_or(|e| e > start)
        {
            return Err(NOT_ACCEPTED);
        }
        let member = Member { method, size, data: &zip[data_at..data_at + packed] };
        if found.insert(name, member).is_some() {
            return Err(NOT_ACCEPTED);
        }
        at += 46 + name_len + extra + comment;
    }
    if at != end {
        return Err(NOT_ACCEPTED);
    }
    Ok(found)
}

/// exactly the size the directory says, neither shorter nor longer
fn unpack(m: &Member<'_>) -> Result<Vec<u8>, i32> {
    if m.method == 0 {
        return if m.data.len() == m.size { Ok(m.data.to_vec()) } else { Err(NOT_ACCEPTED) };
    }
    // the size is only a claim until the data is there: nothing like it is allocated up front
    let mut out = Vec::with_capacity(m.size.min(m.data.len().saturating_mul(8)));
    DeflateDecoder::new(m.data).take(m.size as u64 + 1).read_to_end(&mut out).map_err(|_| NOT_ACCEPTED)?;
    if out.len() != m.size {
        return Err(NOT_ACCEPTED);
    }
    Ok(out)
}

/// a JSON object in which no name comes twice
struct Unique<T>(HashMap<String, T>);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Unique<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = Unique<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = HashMap::new();
                while let Some((k, v)) = map.next_entry::<String, T>()? {
                    if out.insert(k, v).is_some() {
                        return Err(A::Error::custom("a name twice"));
                    }
                }
                Ok(Unique(out))
            }
        }
        d.deserialize_map(V(std::marker::PhantomData))
    }
}

struct Manifest {
    key: String,
    files: HashMap<String, Option<String>>,
}

impl<'de> Deserialize<'de> for Manifest {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Manifest;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a manifest")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut key, mut files, mut names) = (None, None, None::<Unique<String>>);
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "key" if key.is_none() => key = Some(map.next_value::<String>()?),
                        "files" if files.is_none() => files = Some(map.next_value::<Unique<Option<String>>>()?.0),
                        // the file names, for people and `dncache.py`: read only to know it is well-formed
                        "names" if names.is_none() => names = Some(map.next_value()?),
                        _ => return Err(A::Error::custom("a name twice, or one neither writer writes")),
                    }
                }
                Ok(Manifest {
                    key: key.ok_or_else(|| A::Error::missing_field("key"))?,
                    files: files.ok_or_else(|| A::Error::missing_field("files"))?,
                })
            }
        }
        d.deserialize_map(V)
    }
}

pub(crate) fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// per output its bytes, None where the compiler wrote nothing
fn verify(zip: &[u8], key: &str, outputs: &[&str]) -> Result<Vec<Option<Vec<u8>>>, i32> {
    let found = members(zip)?;
    let manifest = unpack(found.get(b"manifest.json".as_slice()).ok_or(NOT_ACCEPTED)?)?;
    let manifest: Manifest = serde_json::from_slice(&manifest).map_err(|_| NOT_ACCEPTED)?;
    if manifest.key != key || manifest.files.len() != outputs.len() {
        return Err(NOT_ACCEPTED);
    }
    outputs
        .iter()
        .map(|name| match manifest.files.get(*name).ok_or(NOT_ACCEPTED)? {
            None => Ok(None),
            Some(want) => {
                let data = unpack(found.get(name.as_bytes()).ok_or(NOT_ACCEPTED)?)?;
                if lower_hex(digest(&SHA256, &data).as_ref()) != *want {
                    return Err(NOT_ACCEPTED);
                }
                Ok(Some(data))
            }
        })
        .collect()
}

/// a name next to `path` that nothing else has, made by `create` (which fails with `AlreadyExists` if something does)
pub(crate) fn temporary<T>(path: &Path, create: impl Fn(&OsStr) -> std::io::Result<T>) -> std::io::Result<(OsString, T)> {
    let mut unique = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    loop {
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(format!(".{}.{unique:x}.tmp", std::process::id()));
        match create(&tmp) {
            Ok(made) => return Ok((tmp, made)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => unique += 1,
            Err(e) => return Err(e),
        }
    }
}

/// `Shared.AtomicWrite`: a new file next to the destination, renamed over it
fn write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let (tmp, mut file) = temporary(path, |tmp| OpenOptions::new().write(true).create_new(true).open(tmp))?;
    let done = file.write_all(data);
    drop(file);
    let done = done.and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

struct Request<'a> {
    key: &'a str,
    entry: &'a Path,
    names: Vec<&'a str>,
    paths: Vec<&'a Path>,
}

fn parse(request: &[u8]) -> Result<Request<'_>, i32> {
    let mut r = Reader::new(request)?;
    let (key, entry) = (r.text()?, r.path()?);
    let count = r.u32()? as usize;
    if count > MAX_OUTPUTS {
        return Err(BAD_REQUEST);
    }
    let (mut names, mut paths) = (Vec::with_capacity(count), Vec::with_capacity(count));
    for _ in 0..count {
        names.push(r.text()?);
        paths.push(r.path()?);
    }
    if !r.is_empty() {
        return Err(BAD_REQUEST);
    }
    Ok(Request { key, entry, names, paths })
}

fn apply(request: &Request<'_>, zip: &[u8]) -> Result<(), i32> {
    let files = verify(zip, request.key, &request.names)?;
    for (path, data) in request.paths.iter().zip(&files) {
        if let Some(data) = data {
            write(path, data).map_err(|_| IO)?;
        }
    }
    Ok(())
}

/// the local entry, at most [`MAX_BYTES`] of it.  Its time becomes now, also if it is not accepted: the local cache is pruned by
/// age.  [`ABSENT`] only if nothing is there
fn read(path: &Path) -> Result<Vec<u8>, i32> {
    let found = std::fs::symlink_metadata(path).map_err(|e| if e.kind() == ErrorKind::NotFound { ABSENT } else { IO })?;
    // The managed reader touches the link itself. File::set_modified would touch the target and leave the link eligible for pruning.
    if found.file_type().is_symlink() {
        return Err(NOT_ACCEPTED);
    }
    // never open what is no file: a pipe would block
    if !found.is_file() {
        return Err(IO);
    }
    let size = usize::try_from(found.len()).ok().filter(|n| *n <= MAX_BYTES).ok_or(NOT_ACCEPTED)?;
    let file = open_shared(path).map_err(|_| IO)?;
    let mut data = Vec::new();
    // an allocation that fails is a status, not the end of MSBuild
    data.try_reserve_exact(size + 1).map_err(|_| IO)?;
    (&file).take(MAX_BYTES as u64 + 1).read_to_end(&mut data).map_err(|_| IO)?;
    if data.len() > MAX_BYTES {
        return Err(NOT_ACCEPTED);
    }
    file.set_modified(SystemTime::now()).map_err(|_| IO)?;
    Ok(data)
}

pub(crate) fn restore(request: &[u8], zip: &[u8]) -> Result<(), i32> {
    let request = parse(request)?;
    apply(&request, zip)?;
    // only a copy for the next build: the outputs are there, so a failure here is no failure
    let _ = write(request.entry, zip);
    Ok(())
}

pub(crate) fn restore_file(request: &[u8]) -> Result<(), i32> {
    let request = parse(request)?;
    apply(&request, &read(request.entry)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ABI;
    use std::os::unix::ffi::OsStrExt;

    /// a stored zip as small as the format allows
    fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut dir) = (Vec::new(), Vec::new());
        for (name, data) in files {
            let at = out.len() as u32;
            let size = (data.len() as u32).to_le_bytes();
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend([0u8; 14]); // version, flags, method, time, date, crc
            out.extend(size);
            out.extend(size);
            out.extend((name.len() as u16).to_le_bytes());
            out.extend([0u8; 2]);
            out.extend(name.as_bytes());
            out.extend(*data);
            dir.extend(0x0201_4b50u32.to_le_bytes());
            dir.extend([0u8; 16]); // versions, flags, method, time, date, crc
            dir.extend(size);
            dir.extend(size);
            dir.extend((name.len() as u16).to_le_bytes());
            dir.extend([0u8; 12]); // extra, comment, disk, attributes
            dir.extend(at.to_le_bytes());
            dir.extend(name.as_bytes());
        }
        let (start, size) = (out.len() as u32, dir.len() as u32);
        out.extend(dir);
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend([0u8; 4]);
        out.extend((files.len() as u16).to_le_bytes());
        out.extend((files.len() as u16).to_le_bytes());
        out.extend(size.to_le_bytes());
        out.extend(start.to_le_bytes());
        out.extend([0u8; 2]);
        out
    }

    fn manifest(key: &str, dll: &[u8]) -> String {
        format!(
            r#"{{"key":"{key}","files":{{"0-a":"{}","1-b":null}},"names":{{"0-a":"a.dll"}}}}"#,
            lower_hex(digest(&SHA256, dll).as_ref())
        )
    }

    #[test]
    fn accepts_the_entry_and_nothing_with_wrong_content() {
        let m = manifest("k", b"the dll");
        let good = zip(&[("0-a", b"the dll"), ("manifest.json", m.as_bytes())]);
        assert_eq!(verify(&good, "k", &["0-a", "1-b"]).unwrap(), [Some(b"the dll".to_vec()), None]);
        assert_eq!(verify(&good, "other", &["0-a", "1-b"]), Err(NOT_ACCEPTED));
        assert_eq!(verify(&good, "k", &["0-a"]), Err(NOT_ACCEPTED));
        assert_eq!(verify(&good, "k", &["0-a", "1-c"]), Err(NOT_ACCEPTED));
        let bad = zip(&[("0-a", b"the DLL"), ("manifest.json", m.as_bytes())]);
        assert_eq!(verify(&bad, "k", &["0-a", "1-b"]), Err(NOT_ACCEPTED));
        let twice = m.replace(r#""1-b":null"#, r#""1-b":null,"1-b":null"#);
        assert_eq!(verify(&zip(&[("0-a", b"the dll"), ("manifest.json", twice.as_bytes())]), "k", &["0-a", "1-b"]), Err(NOT_ACCEPTED));
        let more = m.replace(r#""names""#, r#""other":1,"names""#);
        assert_eq!(verify(&zip(&[("0-a", b"the dll"), ("manifest.json", more.as_bytes())]), "k", &["0-a", "1-b"]), Err(NOT_ACCEPTED));
        // every truncation and every single damaged byte: refused, or the same content, never a panic
        for cut in 0..good.len() {
            assert_eq!(verify(&good[..cut], "k", &["0-a", "1-b"]), Err(NOT_ACCEPTED));
        }
        for at in 0..good.len() {
            for bits in [1u8, 0x80, 0xff] {
                let mut damaged = good.clone();
                damaged[at] ^= bits;
                if let Ok(files) = verify(&damaged, "k", &["0-a", "1-b"]) {
                    assert_eq!(files, [Some(b"the dll".to_vec()), None], "byte {at} ^ {bits}");
                }
            }
        }
    }

    #[test]
    fn writes_nothing_unless_every_member_is_right() {
        let dir = std::env::temp_dir().join(format!("ttdn-entry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let request = |key: &str| request(&dir, key, "local/ab/k.zip");
        let good = zip(&[("0-a", b"the dll"), ("manifest.json", manifest("k", b"the dll").as_bytes())]);
        assert_eq!(restore(&request("x"), &good), Err(NOT_ACCEPTED));
        assert!(!dir.exists());
        restore(&request("k"), &good).unwrap();
        assert_eq!(std::fs::read(dir.join("sub/a.dll")).unwrap(), b"the dll");
        assert_eq!(std::fs::read_dir(dir.join("sub")).unwrap().count(), 1, "no temporary file left");
        assert!(!dir.join("b.xml").exists());
        assert_eq!(std::fs::read(dir.join("local/ab/k.zip")).unwrap(), good, "the accepted bytes are kept");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn request(dir: &Path, key: &str, entry: &str) -> Vec<u8> {
        let mut q = ABI.to_le_bytes().to_vec();
        let put = |q: &mut Vec<u8>, b: &[u8]| {
            q.extend((b.len() as u32).to_le_bytes());
            q.extend(b);
        };
        put(&mut q, key.as_bytes());
        put(&mut q, dir.join(entry).as_os_str().as_bytes());
        q.extend(2u32.to_le_bytes());
        for (member, file) in [("0-a", "sub/a.dll"), ("1-b", "b.xml")] {
            put(&mut q, member.as_bytes());
            put(&mut q, dir.join(file).as_os_str().as_bytes());
        }
        q
    }

    #[test]
    fn a_local_entry_is_absent_refused_or_restored_and_counts_as_used() {
        let dir = std::env::temp_dir().join(format!("ttdn-local-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let zipped = dir.join("k.zip");
        let q = request(&dir, "k", "k.zip");
        assert_eq!(restore_file(&q), Err(ABSENT), "no folder");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(restore_file(&q), Err(ABSENT));
        std::os::unix::fs::symlink("nowhere", &zipped).unwrap();
        assert_eq!(restore_file(&q), Err(NOT_ACCEPTED), "a broken link falls back to the managed reader");
        std::fs::remove_file(&zipped).unwrap();
        std::fs::create_dir(&zipped).unwrap();
        assert_eq!(restore_file(&q), Err(IO), "a folder");
        std::fs::remove_dir(&zipped).unwrap();

        let old = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let age = || std::fs::File::options().write(true).open(&zipped).unwrap().set_modified(old).unwrap();
        let used = || std::fs::metadata(&zipped).unwrap().modified().unwrap() > old;
        std::fs::write(&zipped, b"garbage").unwrap();
        age();
        assert_eq!(restore_file(&q), Err(NOT_ACCEPTED));
        assert!(used() && !dir.join("sub").exists());

        let good = zip(&[("0-a", b"the dll"), ("manifest.json", manifest("k", b"the dll").as_bytes())]);
        let target = dir.join("target.zip");
        std::fs::remove_file(&zipped).unwrap();
        std::fs::write(&target, &good).unwrap();
        std::os::unix::fs::symlink("target.zip", &zipped).unwrap();
        age();
        assert_eq!(restore_file(&q), Err(NOT_ACCEPTED), "a symlink falls back to the managed reader");
        assert!(!used() && !dir.join("sub").exists());
        std::fs::remove_file(&zipped).unwrap();
        std::fs::write(&zipped, &good).unwrap();
        age();
        restore_file(&q).unwrap();
        assert!(used());
        assert_eq!(std::fs::read(dir.join("sub/a.dll")).unwrap(), b"the dll");
        assert_eq!(std::fs::read(&zipped).unwrap(), good);
        // a store that cannot be made is no failure of the hit
        std::fs::remove_dir_all(dir.join("sub")).unwrap();
        restore(&request(&dir, "k", "k.zip/below/k.zip"), &good).unwrap();
        assert_eq!(std::fs::read(dir.join("sub/a.dll")).unwrap(), b"the dll");

        // over the bound: refused by its size (a sparse file), never read
        std::fs::File::options().write(true).open(&zipped).unwrap().set_len(MAX_BYTES as u64 + 1).unwrap();
        assert_eq!(restore_file(&q), Err(NOT_ACCEPTED));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

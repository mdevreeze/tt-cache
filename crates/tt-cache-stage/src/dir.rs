use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsFd, BorrowedFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
    sync::atomic::{AtomicU32, Ordering},
};

use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RawMode, Stat},
    io::Errno,
};
use serde::{Deserialize, Serialize};
use tt_cache_model::Digest;

use crate::{
    error::{Error, Result, stop},
    hash,
};

const FOLDER: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);
const FILE: OFlags = OFlags::RDONLY.union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

/// A folder, held open. Everything below it is reached one name at a time and never through a link, so nobody can lead us to another place,
/// also not while we work.
pub struct Dir(OwnedFd);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Folder,
    Link,
    /// A socket, a pipe or a device.
    Other,
}

/// The kernel's own record of a file. It changes with every write, change of mode or rename, and a file that was replaced is another inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
}

impl Identity {
    /// Nobody wrote to it since. A second hard link or another mode does not count.
    pub fn is_untouched(&self, before: &Self) -> bool {
        (self.ino, self.mtime_ns, self.size) == (before.ino, before.mtime_ns, before.size)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub kind: Kind,
    pub id: Identity,
}

impl Meta {
    // the types of these fields differ between processors
    #[allow(clippy::unnecessary_cast)]
    fn new(stat: &Stat) -> Self {
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => Kind::File,
            FileType::Directory => Kind::Folder,
            FileType::Symlink => Kind::Link,
            _ => Kind::Other,
        };
        let nanoseconds = |seconds: i64, rest: i64| seconds * 1_000_000_000 + rest;
        let id = Identity {
            dev: stat.st_dev as u64,
            ino: stat.st_ino as u64,
            mode: stat.st_mode as u32 & 0o7777,
            size: stat.st_size as u64,
            mtime_ns: nanoseconds(stat.st_mtime as i64, stat.st_mtime_nsec as i64),
            ctime_ns: nanoseconds(stat.st_ctime as i64, stat.st_ctime_nsec as i64),
        };
        Self { kind, id }
    }

    pub fn of(file: impl AsFd) -> io::Result<Self> {
        Ok(Self::new(&fs::fstat(file)?))
    }

    pub fn is_file(&self) -> bool {
        self.kind == Kind::File
    }

    pub fn is_link(&self) -> bool {
        self.kind == Kind::Link
    }

    pub fn is_program(&self) -> bool {
        self.id.mode & 0o111 != 0
    }
}

/// The type of a mode differs between systems.
#[allow(clippy::unnecessary_cast, clippy::cast_possible_truncation)]
fn permissions(mode: u32) -> Mode {
    Mode::from_raw_mode((mode & 0o7777) as RawMode)
}

/// The folder and the name of a path. The folder of a name alone is `""`.
pub fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

impl Dir {
    pub fn open(path: &Path) -> io::Result<Self> {
        Ok(Self(fs::open(path, FOLDER, Mode::empty())?))
    }

    /// `None` when it does not exist. A link or a file in its place is fatal.
    pub fn child(&self, name: impl AsRef<OsStr>) -> Result<Option<Self>> {
        let name = name.as_ref();
        match fs::openat(&self.0, name.as_bytes(), FOLDER, Mode::empty()) {
            Ok(fd) => Ok(Some(Self(fd))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => stop!(Fatal, "symlink or non-directory in path, refusing: {} ({})", name.display(), io::Error::from(error)),
        }
    }

    pub fn child_or_new(&self, name: &str, mode: u32) -> Result<Self> {
        if let Some(child) = self.child(name)? {
            return Ok(child);
        }
        match fs::mkdirat(&self.0, name, permissions(mode)) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => stop!(Fatal, "cannot create {name}: {}", io::Error::from(error)),
        }
        self.child(name)?.ok_or_else(|| Error::Fatal(format!("{name} disappeared")))
    }

    fn again(&self) -> Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// The folder at a path below this one. `""` is this one.
    pub fn below(&self, path: &str) -> Result<Option<Self>> {
        let mut here = self.again()?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            let Some(next) = here.child(name)? else { return Ok(None) };
            here = next;
        }
        Ok(Some(here))
    }

    pub fn below_or_new(&self, path: &str, mode: u32) -> Result<Self> {
        let mut here = self.again()?;
        for name in path.split('/').filter(|name| !name.is_empty()) {
            here = here.child_or_new(name, mode)?;
        }
        Ok(here)
    }

    /// An empty folder in place of whatever has this name.
    pub fn fresh(&self, name: &str, mode: u32) -> Result<Self> {
        self.remove(name)?;
        self.child_or_new(name, mode)
    }

    /// About the entry itself, not about what a link names.
    pub fn meta(&self, name: impl AsRef<OsStr>) -> io::Result<Option<Meta>> {
        match fs::statat(&self.0, name.as_ref().as_bytes(), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(Meta::new(&stat))),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// What a link says. `None` for everything else, and for a text that is no UTF-8.
    pub fn link_text(&self, name: &str) -> Option<String> {
        fs::readlinkat(&self.0, name, Vec::new()).ok()?.into_string().ok()
    }

    /// By name.
    pub fn entries(&self) -> io::Result<Vec<(OsString, Meta)>> {
        let mut entries = Vec::new();
        for entry in fs::Dir::read_from(&self.0)? {
            let name = OsStr::from_bytes(entry?.file_name().to_bytes()).to_owned();
            if name != "."
                && name != ".."
                && let Some(meta) = self.meta(&name)?
            {
                entries.push((name, meta));
            }
        }
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    }

    /// Does not wait for a pipe. Whether it is a regular file is for the caller to check.
    pub fn file(&self, name: &str) -> io::Result<File> {
        Ok(fs::openat(&self.0, name, FILE | OFlags::NONBLOCK, Mode::empty())?.into())
    }

    /// A small regular file, such as a list that we wrote ourselves.
    pub fn read(&self, name: &str) -> Result<Vec<u8>> {
        const MOST: u64 = 64 << 20;
        let invalid = |why: &dyn std::fmt::Display| Error::Invalid(format!("{name}: {why}"));
        let file = self.file(name).map_err(|e| invalid(&e))?;
        if !Meta::of(&file)?.is_file() {
            return Err(invalid(&"not a regular file"));
        }
        let mut data = Vec::new();
        file.take(MOST + 1).read_to_end(&mut data).map_err(|e| invalid(&e))?;
        if data.len() as u64 > MOST { Err(invalid(&"too large")) } else { Ok(data) }
    }

    pub fn checksum(&self, name: &str) -> io::Result<Digest> {
        hash::of(&mut self.file(name)?)
    }

    /// Fills a new file, and returns its checksum and size. It is never one that exists, and it goes again when this fails.
    pub fn write_new(&self, name: &str, data: &mut dyn Read, mode: u32) -> io::Result<(Digest, u64)> {
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(fs::openat(&self.0, name, flags, Mode::from_raw_mode(0o600))?);
        let written = hash::copy(data, &mut file).and_then(|written| {
            fs::fchmod(&file, permissions(mode))?;
            Ok(written)
        });
        if written.is_err() {
            let _ = self.unlink(name);
        }
        written
    }

    /// Replaces a file of our own at once: a reader sees the old or the new text.
    pub fn replace(&self, name: &str, text: &[u8]) -> io::Result<()> {
        let new = temporary(name);
        self.write_new(&new, &mut &*text, 0o600)?;
        self.rename(&new, name)
    }

    pub fn rename(&self, from: &str, to: &str) -> io::Result<()> {
        Ok(fs::renameat(&self.0, from, &self.0, to)?)
    }

    /// Gives a file a second name. Fails when that name exists.
    pub fn link(&self, from: &str, to: &str) -> io::Result<()> {
        Ok(fs::linkat(&self.0, from, &self.0, to, AtFlags::empty())?)
    }

    /// Removes a file or a link.
    pub fn unlink(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        Ok(fs::unlinkat(&self.0, name.as_ref().as_bytes(), AtFlags::empty())?)
    }

    /// Fails when it is not empty.
    pub fn remove_empty(&self, name: impl AsRef<OsStr>) -> io::Result<()> {
        Ok(fs::unlinkat(&self.0, name.as_ref().as_bytes(), AtFlags::REMOVEDIR)?)
    }

    /// Removes whatever has this name. Of a link only the link goes.
    pub fn remove(&self, name: impl AsRef<OsStr>) -> Result<()> {
        let name = name.as_ref();
        let Some(meta) = self.meta(name)? else { return Ok(()) };
        if meta.kind != Kind::Folder {
            return Ok(self.unlink(name)?);
        }
        if let Some(folder) = self.child(name)? {
            for (inside, _) in folder.entries()? {
                folder.remove(inside)?;
            }
        }
        Ok(self.remove_empty(name)?)
    }
}

impl AsFd for Dir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// A name for a file that takes its real name when it is complete.
pub fn temporary(name: &str) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    format!(".{name}.tt-tmp-{}-{now:x}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn nothing_is_reached_through_a_link() {
        let (tmp, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(other.path().join("theirs"), "x").unwrap();
        fs::create_dir(tmp.path().join("a")).unwrap();
        symlink(other.path(), tmp.path().join("a/link")).unwrap();
        symlink(other.path().join("theirs"), tmp.path().join("a/file")).unwrap();
        let dir = Dir::open(tmp.path()).unwrap();
        assert!(matches!(dir.below("a/link"), Err(Error::Fatal(_))));
        assert!(matches!(dir.below_or_new("a/link/new", 0o755), Err(Error::Fatal(_))));
        assert!(dir.below("a/missing/b").unwrap().is_none());
        let a = dir.below("a").unwrap().unwrap();
        assert!(a.file("file").is_err());
        assert!(a.meta("file").unwrap().unwrap().is_link());
        dir.remove("a").unwrap();
        assert!(!tmp.path().join("a").exists());
        assert_eq!(fs::read_to_string(other.path().join("theirs")).unwrap(), "x");
    }

    #[test]
    fn a_new_file_is_never_an_old_one() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open(tmp.path()).unwrap();
        let (digest, _) = dir.write_new("a", &mut &b"abc"[..], 0o640).unwrap();
        assert_eq!(digest, dir.checksum("a").unwrap());
        assert_eq!(dir.meta("a").unwrap().unwrap().id.mode, 0o640);
        assert!(dir.write_new("a", &mut &b"new"[..], 0o640).is_err());
        assert_eq!(dir.read("a").unwrap(), b"abc");
        dir.replace("a", b"new").unwrap();
        assert_eq!((dir.read("a").unwrap(), dir.entries().unwrap().len()), (b"new".to_vec(), 1));
    }
}

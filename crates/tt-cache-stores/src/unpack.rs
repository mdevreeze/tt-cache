use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
    fs::{self, DirBuilder, File},
    io::{self, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, OpenOptionsExt, symlink},
    },
    path::{Component, Path, PathBuf},
    time::{Duration, UNIX_EPOCH},
};

use tar::{Archive, EntryType};
use tokio_util::sync::CancellationToken;

#[derive(Debug, thiserror::Error)]
pub enum UnpackError {
    /// The archive could write outside its folder, or is not one that a store gives.
    #[error("the archive has {0}")]
    Unsafe(&'static str),
    #[error("cannot unpack ({0})")]
    Io(#[from] io::Error),
    #[error("stopped")]
    Stopped,
}

/// A chain of links that is longer than this goes around in circles.
const MAX_LINKS: u32 = 40;

/// Unpacks into the empty folder `into`, which nobody else may use yet: after an error it holds a part.
///
/// Links are made last, when all of them are known to stay inside. So nothing can be written through one.
pub(crate) fn unpack(archive: &Path, into: &Path, stop: &CancellationToken) -> Result<(), UnpackError> {
    let mut archive = Archive::new(zstd::Decoder::new(File::open(archive)?)?);
    let (mut links, mut dirs) = (BTreeMap::new(), HashSet::new());
    let mut buffer = vec![0; 256 << 10];
    for entry in archive.entries()? {
        let mut entry = entry?;
        if stop.is_cancelled() {
            return Err(UnpackError::Stopped);
        }
        let name = inside(Path::new(OsStr::from_bytes(&entry.path_bytes())))?;
        let header = entry.header();
        let mode = header.mode()? & 0o777;
        match header.entry_type() {
            EntryType::Directory => make_dirs(into, &name, &mut dirs, mode)?,
            EntryType::Symlink => {
                let target = entry.link_name_bytes().ok_or(UnpackError::Unsafe("a link to nothing"))?;
                links.insert(name, PathBuf::from(OsStr::from_bytes(&target)));
            }
            EntryType::Regular | EntryType::Continuous => {
                let modified = UNIX_EPOCH + Duration::from_secs(header.mtime()?);
                make_dirs(into, name.parent().unwrap_or(Path::new("")), &mut dirs, 0o777)?;
                let mut file = File::options().write(true).create_new(true).mode(mode).open(into.join(&name))?;
                loop {
                    let size = entry.read(&mut buffer)?;
                    if size == 0 {
                        break;
                    }
                    if stop.is_cancelled() {
                        return Err(UnpackError::Stopped);
                    }
                    file.write_all(&buffer[..size])?;
                }
                file.set_modified(modified)?;
            }
            _ => return Err(UnpackError::Unsafe("something else than files, folders and links")),
        }
    }
    for (name, target) in &links {
        let start = name.parent().unwrap_or(Path::new(""));
        if !stays_inside(start, target, &links, MAX_LINKS) {
            return Err(UnpackError::Unsafe("a link that leads outside"));
        }
    }
    for (name, target) in &links {
        make_dirs(into, name.parent().unwrap_or(Path::new("")), &mut dirs, 0o777)?;
        // fails when there is a file or folder of that name, so nothing in the archive is below a link
        symlink(target, into.join(name))?;
    }
    Ok(())
}

/// The name without `./`. An error when it could lead out of the folder.
fn inside(name: &Path) -> Result<PathBuf, UnpackError> {
    let mut clean = PathBuf::new();
    for part in name.components() {
        match part {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            _ => return Err(UnpackError::Unsafe("a path that leads outside")),
        }
    }
    Ok(clean)
}

fn make_dirs(root: &Path, dir: &Path, made: &mut HashSet<PathBuf>, mode: u32) -> io::Result<()> {
    if dir.as_os_str().is_empty() || made.contains(dir) {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        make_dirs(root, parent, made, 0o777)?;
    }
    // writable for us in any case: the files come later
    DirBuilder::new().mode(mode | 0o700).create(root.join(dir))?;
    made.insert(dir.to_owned());
    Ok(())
}

/// Follows `target` from the folder `start`, through the other links of the archive. What is not there is allowed, as long as it would be
/// inside.
fn stays_inside(start: &Path, target: &Path, links: &BTreeMap<PathBuf, PathBuf>, left: u32) -> bool {
    follow(start.to_owned(), target, links, &mut { left }).is_some()
}

fn follow(mut at: PathBuf, target: &Path, links: &BTreeMap<PathBuf, PathBuf>, left: &mut u32) -> Option<PathBuf> {
    *left = left.checked_sub(1)?;
    for part in target.components() {
        match part {
            Component::Normal(part) => {
                at.push(part);
                if let Some(next) = links.get(&at) {
                    at.pop();
                    at = follow(at, next, links, left)?;
                }
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !at.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(at)
}

/// Whether there is something in `dir`. A folder that is not there is empty.
pub(crate) fn is_empty(dir: &Path) -> io::Result<bool> {
    match fs::read_dir(dir) {
        Ok(mut children) => Ok(children.next().is_none()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

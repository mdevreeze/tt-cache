//! Checksums of many files.
//!
//! The outputs of a solution build are mostly copies: MSBuild clones each dll into every `bin/` that needs it. On a file system with clones (btrfs,
//! XFS) these share their place on the disk, and to read them all takes seconds for each gigabyte. Files with the same size and the same places on
//! the disk hold the same bytes, so one of them is read. What the kernel cannot describe exactly is read itself.

use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
};

use tt_cache_model::Digest;

use crate::{
    dir::{Dir, Identity, Meta, split},
    hash, parallel,
};

/// More pieces than this: reading it is not slower.
#[cfg(target_os = "linux")]
const MOST_EXTENTS: usize = 1024;

/// The place in the file, the place on the disk, the length and the flags of each piece.
type Extents = Vec<(u64, u64, u64, u32)>;

/// `sync` first writes back what is only in memory. A change through a memory map then moves the changed part to a new place, so a changed file never
/// counts as its unchanged clone.
#[cfg(target_os = "linux")]
fn extents(file: &std::fs::File, sync: bool) -> Option<Extents> {
    use fiemap::{Fiemap, FiemapExtentFlags, FiemapFlags};
    let inexact = FiemapExtentFlags::UNKNOWN
        | FiemapExtentFlags::DELALLOC
        | FiemapExtentFlags::DATA_ENCRYPTED
        | FiemapExtentFlags::NOT_ALIGNED
        | FiemapExtentFlags::DATA_INLINE
        | FiemapExtentFlags::DATA_TAIL;
    let mut extents = Vec::new();
    for extent in Fiemap::with_flags(file, if sync { FiemapFlags::SYNC } else { FiemapFlags::empty() }) {
        let extent = extent.ok()?;
        let flags = extent.fe_flags;
        if flags.intersects(inexact) || extents.len() == MOST_EXTENTS {
            return None;
        }
        extents.push((extent.fe_logical, extent.fe_physical, extent.fe_length, (flags - FiemapExtentFlags::LAST).bits()));
        if flags.contains(FiemapExtentFlags::LAST) {
            return Some(extents);
        }
    }
    None
}

/// Other systems do not say this for a file with several pieces.
#[cfg(not(target_os = "linux"))]
fn extents(_: &std::fs::File, _: bool) -> Option<Extents> {
    None
}

/// Does the work for every path, side by side. It gets the open folder, or `None` when that is missing or behind a link, and the name. Every folder is
/// opened once: a solution build has thousands of outputs in some hundred folders.
pub fn each_file<R: Send>(root: &Dir, paths: &[&str], work: impl Fn(&str, Option<&Dir>, &str) -> R + Sync) -> Vec<R> {
    let mut folders = HashMap::new();
    for path in paths {
        let (folder, _) = split(path);
        folders.entry(folder).or_insert_with(|| root.below(folder).ok().flatten());
    }
    let result = parallel::each(paths, |path| {
        let (folder, name) = split(path);
        Ok::<_, Infallible>(work(path, folders[folder].as_ref(), name))
    });
    result.unwrap_or_else(|never| match never {})
}

/// The identity and the checksum of every path that is a regular file.
pub fn of_files(root: &Dir, paths: &[&str], sync: bool) -> BTreeMap<String, (Identity, Digest)> {
    enum Found {
        Read(Identity, Digest),
        Places(Identity, Extents),
    }
    let look = |_: &str, folder: Option<&Dir>, name: &str| {
        let mut file = folder?.file(name).ok()?;
        let meta = Meta::of(&file).ok().filter(Meta::is_file)?;
        match extents(&file, sync) {
            Some(extents) => Some(Found::Places(meta.id, extents)),
            None => Some(Found::Read(meta.id, hash::of(&mut file).ok()?)),
        }
    };
    let found = each_file(root, paths, look);
    let mut first: HashMap<(u64, &Extents), &str> = HashMap::new();
    for (path, found) in paths.iter().zip(&found) {
        if let Some(Found::Places(id, extents)) = found {
            first.entry((id.size, extents)).or_insert(path);
        }
    }
    let read: Vec<_> = first.values().copied().collect();
    let digests: HashMap<_, _> = read.iter().copied().zip(each_file(root, &read, |_, folder, name| folder?.checksum(name).ok())).collect();
    let digest = |found: &Option<Found>| match found.as_ref()? {
        Found::Read(id, digest) => Some((*id, digest.clone())),
        Found::Places(id, extents) => Some((*id, digests[first[&(id.size, extents)]].clone()?)),
    };
    paths.iter().zip(&found).filter_map(|(path, found)| Some(((*path).to_owned(), digest(found)?))).collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, os::unix::fs::symlink, process::Command};

    use super::*;

    /// `TT_CACHE_TEST_REFLINK_DIR` can name a folder on a file system with clones. On another one the copies are plain files.
    #[test]
    fn clones_and_plain_files() {
        let tmp = std::env::var_os("TT_CACHE_TEST_REFLINK_DIR").map_or_else(tempfile::tempdir, tempfile::tempdir_in).unwrap();
        let path = |name: &str| tmp.path().join(name);
        let data: Vec<u8> = (0..300_000u32).flat_map(u32::to_le_bytes).collect();
        fs::write(path("a.dll"), &data).unwrap();
        rustix::fs::sync();
        for name in ["b.dll", "c.dll"] {
            let clone = if cfg!(target_os = "linux") { "--reflink=auto" } else { "-c" };
            assert!(Command::new("cp").arg(clone).args([path("a.dll"), path(name)]).status().unwrap().success());
        }
        fs::write(path("small.txt"), "x").unwrap();
        fs::write(path("empty"), "").unwrap();
        symlink("a.dll", path("link")).unwrap();
        let root = Dir::open(tmp.path()).unwrap();
        let digests = |sync| -> BTreeMap<_, _> {
            let paths = ["a.dll", "b.dll", "c.dll", "small.txt", "empty", "link", "missing", "none/x"];
            of_files(&root, &paths, sync).into_iter().map(|(path, (_, digest))| (path, digest)).collect()
        };
        let mut want = BTreeMap::from(["a.dll", "b.dll", "c.dll"].map(|name| (name.to_owned(), hash::of_bytes(&data))));
        want.extend([("small.txt".to_owned(), hash::of_bytes(b"x")), ("empty".to_owned(), hash::of_bytes(b""))]);
        assert_eq!(digests(false), want);
        let mut changed = data;
        changed[..5].copy_from_slice(b"MINE!");
        std::os::unix::fs::FileExt::write_at(&fs::File::options().write(true).open(path("b.dll")).unwrap(), b"MINE!", 0).unwrap();
        want.insert("b.dll".to_owned(), hash::of_bytes(&changed));
        assert_eq!(digests(true), want);
    }
}

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, BufWriter, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    thread::available_parallelism,
};

use memchr::memmem;
use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, PackageTool};
use tt_cache_storage::Stored;

use crate::private::{has_private_key, is_private_name};

/// Writes the parts of `store` that others can use to the new file `archive`. `None` when there are none.
pub(crate) fn write(store: &Path, tool: PackageTool, archive: &Path, level: i32, stop: &CancellationToken) -> io::Result<Option<Stored>> {
    archive_of(archive, level, |encoder| {
        let mut packer = Packer { tar: Builder::new(encoder), stop, files: 0, whole: None };
        for (name, metadata) in children(store, false)? {
            if belongs_to_store(tool, &name) {
                packer.add(&store.join(&name), Path::new(&name), &metadata)?;
            }
        }
        Ok(packer)
    })
}

/// Writes all of the folder `dir` to the new file `archive`. An error when a part of it may not go in.
pub(crate) fn write_whole(dir: &Path, whole: &Whole, archive: &Path, level: i32, stop: &CancellationToken) -> io::Result<Option<Stored>> {
    archive_of(archive, level, |encoder| {
        let mut packer = Packer { tar: Builder::new(encoder), stop, files: 0, whole: Some(whole) };
        for (name, metadata) in children(dir, true)? {
            packer.add(&dir.join(&name), Path::new(&name), &metadata)?;
        }
        Ok(packer)
    })
}

/// A folder that is useless when something is left out.
#[derive(Clone, Copy, Debug)]
pub struct Whole {
    /// All of it is from a public download, so what looks private is not: Node brings an `.npmrc`, and Go keys for its tests.
    pub is_public: bool,
}

type Encoder = zstd::Encoder<'static, Hashing<BufWriter<File>>>;

fn archive_of<'a>(archive: &Path, level: i32, fill: impl FnOnce(Encoder) -> io::Result<Packer<'a, Encoder>>) -> io::Result<Option<Stored>> {
    let output = Hashing { inner: BufWriter::with_capacity(1 << 20, File::create_new(archive)?), hash: Sha256::new(), size: 0 };
    let mut encoder = zstd::Encoder::new(output, level)?;
    encoder.include_checksum(true)?;
    encoder.multithread(available_parallelism().map_or(1, |n| n.get() as u32))?;
    let packer = fill(encoder)?;
    let files = packer.files;
    let mut output = packer.tar.into_inner()?.finish()?;
    output.inner.flush()?;
    let digest = Digest::from_bytes(output.hash.finalize().into());
    Ok((files > 0).then_some(Stored { size: output.size, digest: Some(digest) }))
}

/// The folders at the top of a store that hold packages. The others are for one computer, or for one run.
fn belongs_to_store(tool: PackageTool, name: &str) -> bool {
    match tool {
        PackageTool::Pnpm => ["files", "index", "index.db", "links"].contains(&name),
        PackageTool::Uv => ["archive-v", "wheels-v", "simple-v", "built-wheels-v"].iter().any(|start| name.starts_with(start)),
        PackageTool::Nuget => !name.starts_with('.'),
    }
}

/// Whether a file or link in `dir` has `text` in it, such as the path of the folder itself.
pub(crate) fn mentions(dir: &Path, text: &[u8], stop: &CancellationToken) -> io::Result<bool> {
    let mut found = false;
    for child in fs::read_dir(dir)? {
        if stop.is_cancelled() {
            return Err(io::Error::other("stopped"));
        }
        let child = child?;
        let (path, kind) = (child.path(), child.file_type()?);
        found = if kind.is_dir() {
            mentions(&path, text, stop)?
        } else if kind.is_symlink() {
            memmem::find(fs::read_link(&path)?.as_os_str().as_bytes(), text).is_some()
        } else {
            kind.is_file() && memmem::find(&fs::read(&path)?, text).is_some()
        };
        if found {
            break;
        }
    }
    Ok(found)
}

/// Sorted, so that the same store always gives the same archive. A name that is not text or has a line break is left out,
/// or an error when `all` are needed.
fn children(dir: &Path, all: bool) -> io::Result<Vec<(String, Metadata)>> {
    let mut children = Vec::new();
    for child in fs::read_dir(dir)? {
        let child = child?;
        if let Some(name) = child.file_name().to_str().filter(|name| !name.contains('\n')) {
            children.push((name.to_owned(), child.metadata()?)); // of the link itself, when it is one
        } else if all {
            return Err(io::Error::other(format!("{} has a name that is no text", child.path().display())));
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
}

struct Packer<'a, W: Write> {
    tar: Builder<W>,
    stop: &'a CancellationToken,
    files: u64,
    /// `None` leaves out what may not go in.
    whole: Option<&'a Whole>,
}

impl<W: Write> Packer<'_, W> {
    fn add(&mut self, from: &Path, name: &Path, metadata: &Metadata) -> io::Result<()> {
        if self.stop.is_cancelled() {
            return Err(io::Error::other("stopped"));
        }
        let own_name = name.file_name().and_then(OsStr::to_str).unwrap_or_default();
        let is_public = self.whole.is_some_and(|whole| whole.is_public);
        if !is_public && is_private_name(own_name) {
            return self.leave_out(name, "looks private");
        }
        let kind = metadata.file_type();
        let mut header = Header::new_gnu();
        header.set_mode(metadata.mode() & 0o777);
        header.set_mtime(metadata.mtime().try_into().unwrap_or(0));
        header.set_size(0);
        if kind.is_dir() {
            header.set_entry_type(EntryType::Directory);
            self.tar.append_data(&mut header, name, io::empty())?;
            for (child, metadata) in children(from, self.whole.is_some())? {
                self.add(&from.join(&child), &name.join(&child), &metadata)?;
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(from)?;
            if !target.is_relative() {
                return self.leave_out(name, "is a link to another folder");
            }
            header.set_entry_type(EntryType::Symlink);
            self.tar.append_link(&mut header, name, target)?;
            self.files += 1;
        } else if kind.is_file() {
            if !is_public && has_private_key(from, own_name) {
                return self.leave_out(name, "has a private key");
            }
            header.set_size(metadata.len());
            let mut file = Exactly { file: File::open(from)?, left: metadata.len(), stop: self.stop };
            self.tar.append_data(&mut header, name, &mut file)?;
            self.files += 1;
        } else {
            return self.leave_out(name, "is no file, folder or link");
        }
        Ok(())
    }

    fn leave_out(&self, name: &Path, why: &str) -> io::Result<()> {
        if self.whole.is_some() { Err(io::Error::other(format!("{} {why}", name.display()))) } else { Ok(()) }
    }
}

/// The size is in the archive before the bytes are, so a file that changes meanwhile must not be archived.
struct Exactly<'a> {
    file: File,
    left: u64,
    stop: &'a CancellationToken,
}

impl Read for Exactly<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.stop.is_cancelled() {
            // not `Interrupted`: copying would try again
            return Err(io::Error::other("stopped"));
        }
        if self.left == 0 {
            return Ok(0);
        }
        let size = (&self.file).take(self.left).read(buffer)?;
        if size == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= size as u64;
        Ok(size)
    }
}

struct Hashing<W> {
    inner: W,
    hash: Sha256,
    size: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let size = self.inner.write(bytes)?;
        self.hash.update(&bytes[..size]);
        self.size += size as u64;
        Ok(size)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

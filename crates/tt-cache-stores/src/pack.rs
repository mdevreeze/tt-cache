use std::{
    ffi::OsStr,
    fs::{self, File, Metadata},
    io::{self, BufWriter, Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    thread::available_parallelism,
};

use sha2::{Digest as _, Sha256};
use tar::{Builder, EntryType, Header};
use tokio_util::sync::CancellationToken;
use tt_cache_model::{Digest, PackageTool};
use tt_cache_storage::Stored;

use crate::private::{has_private_key, is_private_name};

/// Writes the parts of `store` that others can use to the new file `archive`. `None` when there are none.
pub(crate) fn write(store: &Path, tool: PackageTool, archive: &Path, level: i32, stop: &CancellationToken) -> io::Result<Option<Stored>> {
    let output = Hashing { inner: BufWriter::with_capacity(1 << 20, File::create_new(archive)?), hash: Sha256::new(), size: 0 };
    let mut encoder = zstd::Encoder::new(output, level)?;
    encoder.include_checksum(true)?;
    encoder.multithread(available_parallelism().map_or(1, |n| n.get() as u32))?;
    let mut packer = Packer { tar: Builder::new(encoder), stop, files: 0 };
    for (name, metadata) in children(store)? {
        if belongs_to_store(tool, &name) {
            packer.add(&store.join(&name), Path::new(&name), &metadata)?;
        }
    }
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

/// Sorted, so that the same store always gives the same archive. A name that is not text or has a line break is left out.
fn children(dir: &Path) -> io::Result<Vec<(String, Metadata)>> {
    let mut children = Vec::new();
    for child in fs::read_dir(dir)? {
        let child = child?;
        if let Some(name) = child.file_name().to_str().filter(|name| !name.contains('\n')) {
            children.push((name.to_owned(), child.metadata()?)); // of the link itself, when it is one
        }
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(children)
}

struct Packer<'a, W: Write> {
    tar: Builder<W>,
    stop: &'a CancellationToken,
    files: u64,
}

impl<W: Write> Packer<'_, W> {
    fn add(&mut self, from: &Path, name: &Path, metadata: &Metadata) -> io::Result<()> {
        if self.stop.is_cancelled() {
            return Err(io::Error::other("stopped"));
        }
        let own_name = name.file_name().and_then(OsStr::to_str).unwrap_or_default();
        if is_private_name(own_name) {
            return Ok(());
        }
        let kind = metadata.file_type();
        let mut header = Header::new_gnu();
        header.set_mode(metadata.mode() & 0o777);
        header.set_mtime(metadata.mtime().try_into().unwrap_or(0));
        header.set_size(0);
        if kind.is_dir() {
            header.set_entry_type(EntryType::Directory);
            self.tar.append_data(&mut header, name, io::empty())?;
            for (child, metadata) in children(from)? {
                self.add(&from.join(&child), &name.join(&child), &metadata)?;
            }
        } else if kind.is_symlink() {
            let target = fs::read_link(from)?;
            if target.is_relative() {
                header.set_entry_type(EntryType::Symlink);
                self.tar.append_link(&mut header, name, target)?;
                self.files += 1;
            }
        } else if kind.is_file() && !has_private_key(from, own_name) {
            header.set_size(metadata.len());
            let mut file = Exactly { file: File::open(from)?, left: metadata.len(), stop: self.stop };
            self.tar.append_data(&mut header, name, &mut file)?;
            self.files += 1;
        }
        Ok(())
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

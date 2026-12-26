//! Archives are opened, so that a secret in a package is found as well: the names in it, their content, and archives in archives. One that cannot be
//! looked into cannot be called safe.

use std::{
    collections::BTreeMap,
    fmt::Display,
    fs::File,
    io::{self, BufReader, Read, Seek},
};

use rawzip::{CompressionMethod, FileReader, RECOMMENDED_BUFFER_SIZE, ReaderAt};

use crate::leaks::{Leaks, Seen};

#[derive(Clone, Copy)]
pub struct Limits {
    /// Archives in archives.
    pub depth: u32,
    /// Bytes that are unpacked for one output.
    pub bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { depth: 4, bytes: 512 << 20 }
    }
}

/// A larger one is not kept in memory, unless it is an archive itself.
const SMALL: u64 = 64 << 20;

/// Packages of Android, Java, .NET, Windows, browsers and offices.
const ZIP: [&str; 32] = [
    ".whl",
    ".zip",
    ".nupkg",
    ".jar",
    ".egg",
    ".war",
    ".snupkg",
    ".apk",
    ".aab",
    ".aar",
    ".apks",
    ".xapk",
    ".xap",
    ".ear",
    ".appx",
    ".appxbundle",
    ".msix",
    ".msixbundle",
    ".vsix",
    ".ipa",
    ".xpi",
    ".crx",
    ".docx",
    ".xlsx",
    ".pptx",
    ".odt",
    ".epub",
    ".sar",
    ".kar",
    ".nar",
    ".hpi",
    ".jpi",
];
const TAR: [&str; 7] = [".tar.gz", ".tgz", ".tar", ".tar.bz2", ".tbz2", ".tar.xz", ".txz"];
const OPAQUE: [&str; 25] = [
    ".7z",
    ".rar",
    ".cab",
    ".msi",
    ".msm",
    ".dmg",
    ".pkg",
    ".rpm",
    ".deb",
    ".zst",
    ".tzst",
    ".br",
    ".lz4",
    ".lz",
    ".lzma",
    ".z",
    ".arj",
    ".sit",
    ".sitx",
    ".wim",
    ".iso",
    ".squashfs",
    ".snap",
    ".flatpak",
    ".appimage",
];
const GZIP_START: &[u8] = b"\x1f\x8b";
const BZIP2_START: &[u8] = b"BZh";
const XZ_START: &[u8] = b"\xfd7zXZ\0";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Zip,
    Tar,
    /// One compressed file.
    Compressed(Method),
    /// We cannot open it.
    Opaque,
}

#[derive(Clone, Copy, PartialEq)]
enum Method {
    Gzip,
    Bzip2,
    Xz,
}

/// By the name, or else by the first bytes.
fn kind_of(name: &str, start: &[u8]) -> Option<Kind> {
    let name = name.to_lowercase();
    let ends = |list: &[&str]| list.iter().any(|end| name.ends_with(end));
    if ends(&ZIP) {
        Some(Kind::Zip)
    } else if ends(&TAR) {
        Some(Kind::Tar)
    } else if ends(&OPAQUE) {
        Some(Kind::Opaque)
    } else if ends(&[".gz"]) {
        Some(Kind::Compressed(Method::Gzip))
    } else if ends(&[".bz2"]) {
        Some(Kind::Compressed(Method::Bzip2))
    } else if ends(&[".xz"]) {
        Some(Kind::Compressed(Method::Xz))
    } else if start.starts_with(b"PK\x03\x04") || start.starts_with(b"PK\x05\x06") {
        Some(Kind::Zip)
    } else if start.starts_with(GZIP_START) {
        Some(Kind::Compressed(Method::Gzip))
    } else {
        None
    }
}

fn unpacked<'a>(method: Method, data: impl Read + 'a) -> Box<dyn Read + 'a> {
    match method {
        Method::Gzip => Box::new(flate2::read::MultiGzDecoder::new(data)),
        Method::Bzip2 => Box::new(bzip2::read::MultiBzDecoder::new(data)),
        Method::Xz => Box::new(liblzma::read::XzDecoder::new_multi_decoder(data)),
    }
}

enum Bad {
    /// Why it must not be stored.
    Leak(String),
    TooBig(String),
    Broken,
}

impl From<io::Error> for Bad {
    fn from(_: io::Error) -> Self {
        Self::Broken
    }
}

impl From<rawzip::Error> for Bad {
    fn from(_: rawzip::Error) -> Self {
        Self::Broken
    }
}

/// Does nothing for a file that is no archive.
pub fn check(leaks: &Leaks, path: &str, file: &mut File, seen: &mut Seen) -> Result<(), String> {
    let mut look = Look { leaks, output: path, left: leaks.limits.bytes, seen };
    look.output(file).map_err(|bad| match bad {
        Bad::Leak(why) => why,
        Bad::TooBig(why) => format!("{path} cannot be inspected within the caps ({why}): not cached"),
        Bad::Broken => format!("{path} is an archive that cannot be inspected"),
    })
}

/// Every file in a zip, by name. `None` when it is broken, when a name is there twice, or when it holds more than `most` bytes.
pub fn members(file: File, most: u64) -> Option<BTreeMap<String, Vec<u8>>> {
    let (mut left, mut members) = (most, BTreeMap::new());
    let end = file.metadata().ok()?.len();
    each_entry(FileReader::from(file), end, &mut |name, size, data| {
        left = left.checked_sub(size).ok_or(Bad::Broken)?;
        let mut all = Vec::new();
        data.take(size.saturating_add(1)).read_to_end(&mut all)?;
        if members.insert(name.to_owned(), all).is_some() { Err(Bad::Broken) } else { Ok(()) }
    })
    .ok()?;
    Some(members)
}

/// What to do with a file in a zip: its name, its size and its content.
type OnEntry<'a> = &'a mut dyn FnMut(&str, u64, &mut dyn Read) -> Result<(), Bad>;

/// `end` is the size of the zip.
fn each_entry(data: impl ReaderAt, end: u64, on_entry: OnEntry) -> Result<(), Bad> {
    let mut buffer = vec![0; RECOMMENDED_BUFFER_SIZE];
    let archive = rawzip::ZipLocator::new().locate_in_reader(data, &mut buffer, end).map_err(|(_, error)| error)?;
    let (mut entries, mut found, mut header) = (archive.entries(&mut buffer), 0, vec![0; 128 << 10]);
    while let Some(entry) = entries.next_entry()? {
        found += 1;
        let (name, size, local) = (entry.file_path(), entry.uncompressed_size_hint(), archive.get_entry(entry.wayfinder())?);
        // some programs believe the name in the list, some the one at the file
        if local.local_header(&mut header)?.file_path().as_bytes() != name.as_bytes() || entry.flags().is_encrypted() {
            return Err(Bad::Broken);
        }
        if entry.is_dir() && size == 0 {
            continue;
        }
        let packed = BufReader::new(local.reader());
        let data: Box<dyn Read> = match entry.compression_method() {
            CompressionMethod::STORE => Box::new(packed),
            CompressionMethod::DEFLATE => Box::new(flate2::bufread::DeflateDecoder::new(packed)),
            CompressionMethod::BZIP2 => Box::new(bzip2::bufread::BzDecoder::new(packed)),
            _ => return Err(Bad::Broken),
        };
        // a name that is no UTF-8 cannot hide a secret name: these are ASCII
        let name = String::from_utf8_lossy(name.as_bytes()).replace('\\', "/");
        on_entry(&name, size, &mut local.verifying_reader(data))?;
    }
    if found == archive.entries_hint() { Ok(()) } else { Err(Bad::Broken) }
}

struct Look<'a> {
    leaks: &'a Leaks,
    output: &'a str,
    /// Bytes that may still be unpacked.
    left: u64,
    seen: &'a mut Seen,
}

impl Look<'_> {
    fn output(&mut self, file: &mut File) -> Result<(), Bad> {
        let mut start = Vec::new();
        file.rewind()?;
        file.take(4).read_to_end(&mut start)?;
        file.rewind()?;
        let path = self.output;
        match kind_of(path, &start) {
            None => Ok(()),
            Some(Kind::Opaque) if self.leaks.allows_opaque(path, file, self.seen)? => Ok(()),
            Some(Kind::Opaque) => leak(format!("{path} is a package tt-cache cannot open: it may hold an excluded input (not cached)")),
            Some(Kind::Zip) => {
                let end = file.metadata()?.len();
                self.zip(path, FileReader::from(file.try_clone()?), end, 1)
            }
            Some(Kind::Tar) => self.tar(path, file, 1),
            Some(Kind::Compressed(method)) => self.compressed(path, method, file, 1),
        }
    }

    fn data(&mut self, kind: Kind, place: &str, data: Vec<u8>, depth: u32) -> Result<(), Bad> {
        match kind {
            Kind::Zip => {
                let end = data.len() as u64;
                self.zip(place, data, end, depth)
            }
            Kind::Tar => self.tar(place, &mut &*data, depth),
            Kind::Compressed(method) => self.compressed(place, method, &mut &*data, depth),
            Kind::Opaque => leak(format!("{} compresses a package tt-cache cannot open: it may hold an excluded input", self.output)),
        }
    }

    fn enter(&self, depth: u32) -> Result<(), Bad> {
        let most = self.leaks.limits.depth;
        if depth > most { Err(Bad::TooBig(format!("archives nested deeper than {most}"))) } else { Ok(()) }
    }

    fn spend(&mut self, bytes: u64) -> Result<(), Bad> {
        let most = self.leaks.limits.bytes >> 20;
        self.left = self.left.checked_sub(bytes).ok_or_else(|| Bad::TooBig(format!("more than {most} MiB uncompressed")))?;
        Ok(())
    }

    fn zip(&mut self, place: &str, data: impl ReaderAt, end: u64, depth: u32) -> Result<(), Bad> {
        self.enter(depth)?;
        each_entry(data, end, &mut |name, size, data| self.member(place, name, size, data, depth))
    }

    fn tar(&mut self, place: &str, data: &mut dyn Read, depth: u32) -> Result<(), Bad> {
        self.enter(depth)?;
        let mut data = BufReader::new(data);
        let start = io::BufRead::fill_buf(&mut data)?;
        let method =
            [(GZIP_START, Method::Gzip), (BZIP2_START, Method::Bzip2), (XZ_START, Method::Xz)].iter().find(|(mark, _)| start.starts_with(mark));
        let mut archive = tar::Archive::new(match method {
            Some((_, method)) => unpacked(*method, data),
            None => Box::new(data),
        });
        for entry in archive.entries()? {
            let mut entry = entry?;
            let kind = entry.header().entry_type();
            if !(kind.is_dir()
                || kind.is_symlink()
                || kind.is_hard_link()
                || kind.is_fifo()
                || kind.is_block_special()
                || kind.is_character_special())
            {
                let (name, size) = (String::from_utf8_lossy(&entry.path_bytes()).into_owned(), entry.size());
                self.member(place, &name, size, &mut entry, depth)?;
            }
        }
        Ok(())
    }

    /// A file in an archive.
    fn member(&mut self, place: &str, name: &str, size: u64, data: &mut dyn Read, depth: u32) -> Result<(), Bad> {
        self.spend(size)?;
        let (output, place) = (self.output, format!("{place}!{name}"));
        let read_all = |data: &mut dyn Read| {
            let mut all = Vec::new();
            data.take(size.saturating_add(1)).read_to_end(&mut all)?;
            if all.len() as u64 > size { Err(Bad::TooBig("a member is larger than it declares".to_owned())) } else { Ok(all) }
        };
        let small = if size < SMALL { Some(read_all(data)?) } else { None };
        if self.leaks.policy.is_secret(name) && !small.as_deref().map_or(Ok(false), |small| self.leaks.is_public(small))? {
            return leak(format!("{output} packs {place}, which matches the secret name policy"));
        }
        let kind = kind_of(name, small.as_deref().unwrap_or_default());
        let rule = self.leaks.policy.content_rule(name);
        let has_secret = || leak(format!("{output} packs {place}, which matches the secret name or content policy"));
        let Some(kind) = kind else {
            let found = match &small {
                Some(small) => self.leaks.has_secret(&mut &**small, rule, self.seen)?,
                None => self.leaks.has_secret(data, rule, self.seen)?,
            };
            return if found { has_secret() } else { Ok(()) };
        };
        let all = match small {
            Some(small) => small,
            None => read_all(data)?,
        };
        if kind == Kind::Opaque {
            let allowed = self.leaks.allows_opaque(&place, &mut &*all, self.seen)?;
            return if allowed {
                Ok(())
            } else {
                leak(format!("{output} packs {place}, a package tt-cache cannot open: it may hold an excluded input"))
            };
        }
        if self.leaks.has_secret(&mut &*all, rule, self.seen)? { has_secret() } else { self.data(kind, &place, all, depth + 1) }
    }

    /// One compressed file: its own content, and what that holds. `server.key.gz` holds `server.key`.
    fn compressed(&mut self, place: &str, method: Method, data: &mut dyn Read, depth: u32) -> Result<(), Bad> {
        self.enter(depth)?;
        let output = self.output;
        let mut packed = BufReader::with_capacity(64 << 10, data);
        if method == Method::Gzip
            && let Some(name) = gzip_name(io::BufRead::fill_buf(&mut packed)?)
            && self.leaks.policy.is_secret(&name)
        {
            return leak(format!("{output} compresses {name} (gzip header name), which matches the secret name policy"));
        }
        let mut data = Vec::new();
        unpacked(method, packed).take(self.left + 1).read_to_end(&mut data)?;
        self.spend(data.len() as u64)?;

        let (folder, name) = place.rsplit_once(['/', '!']).unwrap_or(("", place));
        let inner = name.rsplit_once('.').map_or(name, |(inner, _)| inner);
        if self.leaks.policy.is_secret(&format!("{folder}/{inner}")) {
            return leak(format!("{output} compresses {inner}, which matches the secret name policy"));
        }
        if self.leaks.has_secret(&mut &*data, self.leaks.policy.content_rule(inner), self.seen)? {
            return leak(format!("{output} compresses content that matches the secret content policy"));
        }
        let is_tar = data.get(257..262) == Some(b"ustar");
        match kind_of(inner, &data).or(is_tar.then_some(Kind::Tar)) {
            Some(kind) => self.data(kind, place, data, depth + 1),
            None => Ok(()),
        }
    }
}

fn leak(why: impl Display) -> Result<(), Bad> {
    Err(Bad::Leak(why.to_string()))
}

/// The name that the packed file had, from the header (RFC 1952).
fn gzip_name(header: &[u8]) -> Option<String> {
    let flags = *header.get(3).filter(|_| header.starts_with(GZIP_START))?;
    if flags & 0x08 == 0 {
        return None;
    }
    let extra = if flags & 0x04 == 0 { 0 } else { 2 + usize::from(u16::from_le_bytes([*header.get(10)?, *header.get(11)?])) };
    let name = header.get(10 + extra..)?.split(|byte| *byte == 0).next()?;
    let name = String::from_utf8_lossy(name).replace('\\', "/");
    Some(name.rsplit('/').next()?.to_owned()).filter(|name| !name.is_empty())
}

#[cfg(test)]
pub mod tests;

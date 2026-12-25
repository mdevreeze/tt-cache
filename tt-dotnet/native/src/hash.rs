//! The hash program: SHA-256 streams over literal fields and the digests of files.
//!
//! Request: u32 abi, u32 files, u32 streams; per file: path, u8 known [i64 length, i64 ticks, 32 bytes digest]; then ops to the
//! end, each u8 kind, u32 stream and
//!   FIELD:  bytes            -> i32 length, bytes
//!   DIGEST: u32 file         -> the file's 32 digest bytes
//!   HEX:    u32 file         -> the digest as a field of 64 upper-case hex digits
//! Response: per file i64 length, i64 ticks, 32 bytes digest; then per stream 32 bytes.

use crate::wire::Reader;
use crate::{BAD_REQUEST, IO};
use ring::digest::{Context, SHA256};
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const FIELD: u8 = 1;
const DIGEST: u8 = 2;
const HEX: u8 = 3;
const FILE_RESPONSE: usize = 8 + 8 + 32;
const MAX_STREAMS: usize = 4096;
/// .NET ticks (100 ns since 0001-01-01) at the Unix epoch
const UNIX_TICKS: i64 = 621_355_968_000_000_000;

struct Entry {
    length: i64,
    ticks: i64,
    digest: [u8; 32],
}

/// what `FileInfo.Length` and `LastWriteTimeUtc.Ticks` say: of a symlink itself, not of what it points to
pub(crate) fn identity(path: &Path) -> std::io::Result<(i64, i64)> {
    let m = std::fs::symlink_metadata(path)?;
    let ticks = m.mtime().checked_mul(10_000_000).and_then(|t| t.checked_add(UNIX_TICKS + m.mtime_nsec() / 100));
    Ok((m.len() as i64, ticks.ok_or(ErrorKind::InvalidData)?))
}

/// as `File.OpenRead`: not a file that another .NET process holds for writing (an advisory lock)
pub(crate) fn open_shared(path: &Path) -> std::io::Result<File> {
    let file = File::open(path)?;
    if let Err(TryLockError::WouldBlock) = file.try_lock_shared() {
        return Err(ErrorKind::WouldBlock.into());
    }
    Ok(file)
}

fn digest(path: &Path, buffer: &mut [u8]) -> std::io::Result<[u8; 32]> {
    let mut file = open_shared(path)?;
    let mut hash = Context::new(&SHA256);
    loop {
        match file.read(buffer) {
            Ok(0) => break,
            Ok(n) => hash.update(&buffer[..n]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    finish(hash)
}

pub(crate) fn finish(hash: Context) -> std::io::Result<[u8; 32]> {
    hash.finish().as_ref().try_into().map_err(|_| ErrorKind::InvalidData.into())
}

fn field(hash: &mut Context, bytes: &[u8]) -> Result<(), i32> {
    hash.update(&i32::try_from(bytes.len()).map_err(|_| BAD_REQUEST)?.to_le_bytes());
    hash.update(bytes);
    Ok(())
}

fn hex(digest: &[u8; 32]) -> [u8; 64] {
    const D: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = [0u8; 64];
    for (pair, b) in out.as_chunks_mut::<2>().0.iter_mut().zip(digest) {
        pair[0] = D[usize::from(b >> 4)];
        pair[1] = D[usize::from(b & 15)];
    }
    out
}

pub(crate) fn batch(request: &[u8], response: &mut [u8]) -> Result<(), i32> {
    let mut r = Reader::new(request)?;
    let (files, streams) = (r.u32()? as usize, r.u32()? as usize);
    if files > r.remaining() / 5 || streams > MAX_STREAMS || response.len() != files * FILE_RESPONSE + streams * 32 {
        return Err(BAD_REQUEST);
    }
    let mut buffer = vec![0u8; 64 * 1024];
    let mut table = Vec::with_capacity(files);
    for _ in 0..files {
        let path = r.path()?;
        let known = match r.u8()? {
            0 => None,
            1 => Some(Entry { length: r.i64()?, ticks: r.i64()?, digest: r.array()? }),
            _ => return Err(BAD_REQUEST),
        };
        let (length, ticks) = identity(path).map_err(|_| IO)?;
        let digest = match known {
            Some(k) if k.length == length && k.ticks == ticks => k.digest,
            _ => digest(path, &mut buffer).map_err(|_| IO)?,
        };
        table.push(Entry { length, ticks, digest });
    }
    let mut hashes: Vec<Context> = (0..streams).map(|_| Context::new(&SHA256)).collect();
    while !r.is_empty() {
        let (kind, stream) = (r.u8()?, r.u32()? as usize);
        let hash = hashes.get_mut(stream).ok_or(BAD_REQUEST)?;
        match kind {
            FIELD => field(hash, r.bytes()?)?,
            DIGEST | HEX => {
                let file = table.get(r.u32()? as usize).ok_or(BAD_REQUEST)?;
                if kind == DIGEST {
                    hash.update(&file.digest);
                } else {
                    field(hash, &hex(&file.digest))?;
                }
            }
            _ => return Err(BAD_REQUEST),
        }
    }
    let (heads, tails) = response.split_at_mut(files * FILE_RESPONSE);
    for (out, file) in heads.as_chunks_mut::<FILE_RESPONSE>().0.iter_mut().zip(&table) {
        out[..8].copy_from_slice(&file.length.to_le_bytes());
        out[8..16].copy_from_slice(&file.ticks.to_le_bytes());
        out[16..].copy_from_slice(&file.digest);
    }
    for (out, hash) in tails.as_chunks_mut::<32>().0.iter_mut().zip(hashes) {
        out.copy_from_slice(&finish(hash).map_err(|_| IO)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ABI, ABI_MISMATCH};
    use std::os::unix::ffi::OsStrExt;

    fn put(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
    }

    fn sha(bytes: &[u8]) -> [u8; 32] {
        let mut h = Context::new(&SHA256);
        h.update(bytes);
        finish(h).unwrap()
    }

    fn request(path: &Path, known: Option<(i64, i64, [u8; 32])>) -> Vec<u8> {
        let mut q = Vec::new();
        for n in [ABI, 1, 2] {
            q.extend(n.to_le_bytes());
        }
        put(&mut q, path.as_os_str().as_bytes());
        match known {
            None => q.push(0),
            Some((length, ticks, digest)) => {
                q.push(1);
                q.extend(length.to_le_bytes());
                q.extend(ticks.to_le_bytes());
                q.extend(digest);
            }
        }
        for (kind, stream) in [(FIELD, 0u32), (DIGEST, 0), (HEX, 1)] {
            q.push(kind);
            q.extend(stream.to_le_bytes());
            if kind == FIELD {
                put(&mut q, "naam é".as_bytes());
            } else {
                q.extend(0u32.to_le_bytes());
            }
        }
        q
    }

    fn file(content: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("ttdn-hash-{}-{:p}", std::process::id(), content));
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn frames_fields_and_digests_and_reuses_a_known_digest_only_for_the_same_file() {
        let content = vec![7u8; 200_000];
        let path = file(&content);
        let (length, ticks) = identity(&path).unwrap();
        let mut response = [0u8; FILE_RESPONSE + 64];
        batch(&request(&path, None), &mut response).unwrap();
        assert_eq!(&response[..8], &200_000i64.to_le_bytes());
        assert_eq!(&response[16..48], &sha(&content));
        let mut first = Vec::new();
        put(&mut first, "naam é".as_bytes());
        first.extend(sha(&content));
        assert_eq!(&response[48..80], &sha(&first));
        let mut second = Vec::new();
        put(&mut second, &hex(&sha(&content)));
        assert_eq!(&response[80..], &sha(&second));

        batch(&request(&path, Some((length, ticks, [1; 32]))), &mut response).unwrap();
        assert_eq!(&response[16..48], &[1; 32], "same length and time: not read");
        batch(&request(&path, Some((length, ticks + 1, [1; 32]))), &mut response).unwrap();
        assert_eq!(&response[16..48], &sha(&content), "another time: read");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn refuses_what_it_cannot_do_without_panicking() {
        let path = file(b"short");
        let good = request(&path, None);
        let mut response = [0u8; FILE_RESPONSE + 64];
        for cut in 0..good.len() {
            // a cut between two ops is a shorter program, anything else is refused: never a panic or an overrun
            let _ = batch(&good[..cut], &mut response);
        }
        assert_eq!(batch(&good[..good.len() - 1], &mut response), Err(BAD_REQUEST));
        assert_eq!(batch(&good, &mut response[1..]), Err(BAD_REQUEST));
        let mut other = good.clone();
        other[0] = 9;
        assert_eq!(batch(&other, &mut response), Err(ABI_MISMATCH));
        let mut huge = good.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(batch(&huge, &mut response), Err(BAD_REQUEST));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(batch(&good, &mut response), Err(IO), "a file that is gone");
    }
}

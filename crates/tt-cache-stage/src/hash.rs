use std::io::{self, Read, Write};

use sha2::{Digest as _, Sha256};
use tt_cache_model::Digest;

/// Copies everything. Returns its checksum and its size.
pub fn copy(from: &mut dyn Read, to: &mut dyn Write) -> io::Result<(Digest, u64)> {
    let (mut hash, mut size, mut part) = (Sha256::new(), 0, vec![0; 128 << 10]);
    loop {
        let n = match from.read(&mut part) {
            Ok(0) => return Ok((Digest::from_bytes(hash.finalize().into()), size)),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hash.update(&part[..n]);
        to.write_all(&part[..n])?;
        size += n as u64;
    }
}

pub fn of(from: &mut dyn Read) -> io::Result<Digest> {
    Ok(copy(from, &mut io::sink())?.0)
}

pub fn of_bytes(data: &[u8]) -> Digest {
    Digest::from_bytes(Sha256::digest(data).into())
}

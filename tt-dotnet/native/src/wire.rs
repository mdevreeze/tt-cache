//! Reading a request: every length is checked against what is left.

use crate::{ABI, ABI_MISMATCH, BAD_REQUEST};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub(crate) struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    /// past the ABI version that starts every request
    pub fn new(request: &'a [u8]) -> Result<Self, i32> {
        let mut r = Reader(request);
        if r.u32()? != ABI {
            return Err(ABI_MISMATCH);
        }
        Ok(r)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn remaining(&self) -> usize {
        self.0.len()
    }

    pub fn take(&mut self, n: usize) -> Result<&'a [u8], i32> {
        if n > self.0.len() {
            return Err(BAD_REQUEST);
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }

    pub fn array<const N: usize>(&mut self) -> Result<[u8; N], i32> {
        self.take(N)?.try_into().map_err(|_| BAD_REQUEST)
    }

    pub fn u8(&mut self) -> Result<u8, i32> {
        Ok(self.array::<1>()?[0])
    }

    pub fn u32(&mut self) -> Result<u32, i32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub fn i64(&mut self) -> Result<i64, i32> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    /// a u32 length and that many bytes
    pub fn bytes(&mut self) -> Result<&'a [u8], i32> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    pub fn text(&mut self) -> Result<&'a str, i32> {
        std::str::from_utf8(self.bytes()?).map_err(|_| BAD_REQUEST)
    }

    pub fn path(&mut self) -> Result<&'a Path, i32> {
        let b = self.bytes()?;
        if b.first() != Some(&b'/') || b.contains(&0) {
            return Err(BAD_REQUEST);
        }
        Ok(Path::new(OsStr::from_bytes(b)))
    }
}

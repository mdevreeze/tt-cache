//! The native half of tt-cache's .NET compile cache.  Its callers, `tt-dotnet/Native.cs` and `tt-gen/dncache.py flush` (the entry
//! writer), do the same work themselves when this library is missing or returns anything but [`OK`].
//!
//! ABI (version [`ABI`]): little endian, one request buffer per call, buffers owned by the caller for the duration of the call
//! only.  Nothing is allocated for the caller and nothing is kept between calls: no handles, no statics.

mod entry;
mod hash;
mod save;
mod scan;
mod wire;

use std::panic::{catch_unwind, AssertUnwindSafe};

pub const ABI: u32 = 4;

pub const OK: i32 = 0;
pub const BAD_REQUEST: i32 = 1;
pub const ABI_MISMATCH: i32 = 2;
/// a file could not be read or written
pub const IO: i32 = 3;
pub const PANIC: i32 = 4;
/// the cache entry is not one this code accepts (the caller decides whether it is corrupt) or too large to write
pub const NOT_ACCEPTED: i32 = 5;
/// no local cache entry
pub const ABSENT: i32 = 6;

#[no_mangle]
pub extern "C" fn ttdn_abi_version() -> u32 {
    ABI
}

/// Run one hash program (see [`hash::batch`]).
///
/// # Safety
/// `request` is `request_len` readable bytes and `response` is `response_len` writable bytes, not overlapping.
#[no_mangle]
pub unsafe extern "C" fn ttdn_hash_batch(request: *const u8, request_len: usize, response: *mut u8, response_len: usize) -> i32 {
    if request.is_null() || response.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let (request, response) =
        unsafe { (std::slice::from_raw_parts(request, request_len), std::slice::from_raw_parts_mut(response, response_len)) };
    status(|| hash::batch(request, response))
}

/// Verify a downloaded cache entry, write the compiler outputs it holds and keep it (see [`entry::restore`]).
///
/// # Safety
/// `request` is `request_len` readable bytes and `entry` is `entry_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ttdn_restore_entry(request: *const u8, request_len: usize, entry: *const u8, entry_len: usize) -> i32 {
    if request.is_null() || entry.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let (request, entry) = unsafe { (std::slice::from_raw_parts(request, request_len), std::slice::from_raw_parts(entry, entry_len)) };
    status(|| entry::restore(request, entry))
}

/// Restore from a local cache entry (see [`entry::restore_file`]).
///
/// # Safety
/// `request` is `request_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ttdn_restore_file(request: *const u8, request_len: usize) -> i32 {
    if request.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let request = unsafe { std::slice::from_raw_parts(request, request_len) };
    status(|| entry::restore_file(request))
}

/// Copy a compile's outputs into a new pending directory (see [`save::snapshot`]).
///
/// # Safety
/// `request` is `request_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ttdn_snapshot(request: *const u8, request_len: usize) -> i32 {
    if request.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let request = unsafe { std::slice::from_raw_parts(request, request_len) };
    status(|| save::snapshot(request))
}

/// Write one cache entry from output files (see [`save::write_entry`]).
///
/// # Safety
/// `request` is `request_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn ttdn_write_entry(request: *const u8, request_len: usize) -> i32 {
    if request.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let request = unsafe { std::slice::from_raw_parts(request, request_len) };
    status(|| save::write_entry(request))
}

/// Say what `PathPlan` asks of a batch of files (see [`scan::scan`]).
///
/// # Safety
/// `request` is `request_len` readable bytes and `response` is `response_len` writable bytes, not overlapping.
#[no_mangle]
pub unsafe extern "C" fn ttdn_scan(request: *const u8, request_len: usize, response: *mut u8, response_len: usize) -> i32 {
    if request.is_null() || response.is_null() {
        return BAD_REQUEST;
    }
    // SAFETY: the caller's contract above
    let (request, response) =
        unsafe { (std::slice::from_raw_parts(request, request_len), std::slice::from_raw_parts_mut(response, response_len)) };
    status(|| scan::scan(request, response))
}

fn status(work: impl FnOnce() -> Result<(), i32>) -> i32 {
    match catch_unwind(AssertUnwindSafe(work)) {
        Ok(Ok(())) => OK,
        Ok(Err(code)) => code,
        Err(_) => PANIC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_pointers_and_panics_are_status_codes() {
        let mut out = [0u8; 1];
        // SAFETY: null is what is being tested, and it is refused before any use
        assert_eq!(unsafe { ttdn_hash_batch(std::ptr::null(), 0, out.as_mut_ptr(), 1) }, BAD_REQUEST);
        // SAFETY: as above
        assert_eq!(unsafe { ttdn_restore_entry(std::ptr::null(), 0, out.as_ptr(), 1) }, BAD_REQUEST);
        // SAFETY: as above
        assert_eq!(unsafe { ttdn_restore_file(std::ptr::null(), 0) }, BAD_REQUEST);
        // SAFETY: as above
        assert_eq!(unsafe { ttdn_scan(std::ptr::null(), 0, out.as_mut_ptr(), 1) }, BAD_REQUEST);
        // SAFETY: as above
        assert_eq!(unsafe { ttdn_snapshot(std::ptr::null(), 0) }, BAD_REQUEST);
        // SAFETY: as above
        assert_eq!(unsafe { ttdn_write_entry(std::ptr::null(), 0) }, BAD_REQUEST);
        assert_eq!(status(|| panic!("test")), PANIC);
    }
}

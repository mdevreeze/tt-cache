//! The sources in a portable pdb: ECMA-335 II.24 and the format of the Portable PDB.

use std::io::Read;

use flate2::read::DeflateDecoder;
use memchr::memmem;

const START: &[u8] = b"BSJB";
/// 0E8A571B-6926-466E-B4AD-8AB04611F5FE: a source in the pdb.
const EMBEDDED_SOURCE: [u8; 16] = [0x1b, 0x57, 0x8a, 0x0e, 0x26, 0x69, 0x6e, 0x46, 0xb4, 0xad, 0x8a, 0xb0, 0x46, 0x11, 0xf5, 0xfe];
const DOCUMENT: usize = 0x30;
const CUSTOM_DEBUG_INFORMATION: usize = 0x37;

/// The pdb that a file is, or those that an assembly has inside.
pub fn find(data: &[u8]) -> Vec<Vec<u8>> {
    if data.starts_with(START) {
        return vec![data.to_vec()];
    }
    if !data.starts_with(b"MZ") {
        return Vec::new();
    }
    let pdb = |at: usize| {
        let size = usize::try_from(number(data, at + 4, 4)?).ok().filter(|size| *size < 1 << 30)?;
        inflate(&data[at + 8..], size).filter(|pdb| pdb.starts_with(START))
    };
    memmem::find_iter(data, b"MPDB").filter_map(pdb).collect()
}

fn inflate(data: &[u8], size: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    DeflateDecoder::new(data).take(size as u64 + 1).read_to_end(&mut out).ok()?;
    (out.len() == size).then_some(out)
}

fn number(data: &[u8], at: usize, size: usize) -> Option<u64> {
    let bytes = data.get(at..at.checked_add(size)?)?;
    Some(bytes.iter().rev().fold(0, |sum, byte| sum << 8 | u64::from(*byte)))
}

fn index(data: &[u8], at: usize, size: usize) -> Option<usize> {
    usize::try_from(number(data, at, size)?).ok()
}

/// A compressed number, and where the next one starts.
fn compressed(data: &[u8], at: usize) -> Option<(usize, usize)> {
    let first = usize::from(*data.get(at)?);
    let next = |n: usize| data.get(at + n).map(|byte| usize::from(*byte));
    Some(match first {
        0..0x80 => (first, at + 1),
        0x80..0xc0 => ((first & 0x3f) << 8 | next(1)?, at + 2),
        _ => ((first & 0x1f) << 24 | next(1)? << 16 | next(2)? << 8 | next(3)?, at + 4),
    })
}

/// An entry of the heap `#Blob`: its length, then the bytes.
fn blob(heap: &[u8], at: usize) -> Option<&[u8]> {
    let (length, start) = compressed(heap, at)?;
    heap.get(start..start.checked_add(length)?)
}

/// Every source in the pdb, with the path that the compiler noted for it. The compiler always puts generated sources there. `None` when the file cannot be
/// understood.
pub fn sources(data: &[u8]) -> Option<Vec<(Option<String>, Vec<u8>)>> {
    let (mut heaps, mut at) = (Vec::new(), 16 + index(data, 12, 4)?);
    let count = index(data, at + 2, 2)?;
    at += 4;
    for _ in 0..count {
        let (start, size) = (index(data, at, 4)?, index(data, at + 4, 4)?);
        let name = data.get(at + 8..)?.split(|byte| *byte == 0).next()?;
        heaps.push((name, data.get(start..start.checked_add(size)?)?));
        at += 8 + (name.len() / 4 + 1) * 4;
    }
    let heap = |name: &[u8]| heaps.iter().rev().find(|(other, _)| *other == name).map(|(_, heap)| *heap);
    let tables = Tables::read(heap(b"#~")?, heap(b"#Pdb")?, heap(b"#Blob")?)?;
    let guids = heap(b"#GUID")?;

    let mut sources = Vec::new();
    for row in 0..tables.rows[CUSTOM_DEBUG_INFORMATION] {
        let [owner, kind, value] = tables.information(row)?;
        // counted from 1
        if kind.checked_sub(1).and_then(|kind| guids.get(16 * kind..16 * kind + 16)) != Some(&EMBEDDED_SOURCE) {
            continue;
        }
        let value = blob(tables.blobs, value)?;
        let size = number(value, 0, 4)? as u32 as i32;
        let text = if size > 0 { inflate(&value[4..], size as usize)? } else { value[4..].to_vec() };
        // the last 5 bits say what the owner is, and 22 is a document
        let path = if owner & 0x1f == 22 { tables.document(owner >> 5)? } else { None };
        sources.push((path, text));
    }
    Some(sources)
}

struct Tables<'a> {
    data: &'a [u8],
    blobs: &'a [u8],
    /// The number of rows of each table in this file.
    rows: [usize; 64],
    /// Where the two tables that matter start, and the size of their rows.
    documents: (usize, usize),
    information: (usize, usize),
    /// The sizes of an index into `#Blob`, `#GUID` and the owners of custom information.
    blob: usize,
    guid: usize,
    owner: usize,
}

impl<'a> Tables<'a> {
    fn read(data: &'a [u8], info: &[u8], blobs: &'a [u8]) -> Option<Self> {
        // a bit for each table that is there, and later its number of rows
        let counts = |heap: &[u8], mask: usize, mut at: usize| {
            let (mask, mut rows) = (number(heap, mask, 8)?, [0; 64]);
            for table in (0..64).filter(|table| mask >> table & 1 == 1) {
                rows[table] = index(heap, at, 4)?;
                at += 4;
            }
            Some((rows, at))
        };
        let (of_the_assembly, _) = counts(info, 24, 32)?;
        let (rows, start) = counts(data, 8, 24)?;
        let sizes = *data.get(6)?;
        let heap_index = |bit: u8| if sizes & bit == 0 { 2 } else { 4 };
        let (string, guid, blob) = (heap_index(1), heap_index(2), heap_index(4));
        let table_index = |tables: &[usize], bits: u32| {
            let most = tables.iter().map(|table| if rows[*table] > 0 { rows[*table] } else { of_the_assembly[*table] }).max().unwrap_or(0);
            if most >= 1 << (16 - bits) { 4 } else { 2 }
        };
        let (method, imports) = (table_index(&[0x06], 0), table_index(&[0x35], 0));
        let owners = [
            0x06, 0x04, 0x01, 0x02, 0x08, 0x09, 0x0a, 0x00, 0x0e, 0x17, 0x14, 0x11, 0x1a, 0x1b, 0x20, 0x23, 0x26, 0x27, 0x28, 0x2a, 0x2c, 0x2b, 0x30,
            0x32, 0x33, 0x34, 0x35,
        ];
        let owner = table_index(&owners, 5);
        let width = |table: usize| {
            Some(match table {
                DOCUMENT => 2 * blob + 2 * guid,
                0x31 => table_index(&[DOCUMENT], 0) + blob,
                0x32 => method + imports + table_index(&[0x33], 0) + table_index(&[0x34], 0) + 8,
                0x33 => 4 + string,
                0x34 => string + blob,
                0x35 => imports + blob,
                0x36 => 2 * method,
                CUSTOM_DEBUG_INFORMATION => owner + guid + blob,
                _ => return None,
            })
        };
        let (mut at, mut places) = (start, [(0, 0); 64]);
        for table in (0..64).filter(|table| rows[*table] > 0) {
            places[table] = (at, width(table)?);
            at = rows[table].checked_mul(places[table].1)?.checked_add(at)?;
        }
        let (documents, information) = (places[DOCUMENT], places[CUSTOM_DEBUG_INFORMATION]);
        Some(Self { data, blobs, rows, documents, information, blob, guid, owner })
    }

    /// The owner, the kind and the value.
    fn information(&self, row: usize) -> Option<[usize; 3]> {
        let at = self.information.0 + row * self.information.1;
        let kind = at + self.owner;
        Some([index(self.data, at, self.owner)?, index(self.data, kind, self.guid)?, index(self.data, kind + self.guid, self.blob)?])
    }

    /// The path of a document, counted from 1: a separator, then the places of its parts. `Some(None)` when there is no such document.
    fn document(&self, row: usize) -> Option<Option<String>> {
        if row == 0 || row > self.rows[DOCUMENT] {
            return Some(None);
        }
        let name = blob(self.blobs, index(self.data, self.documents.0 + (row - 1) * self.documents.1, self.blob)?)?;
        let separator = name.first().filter(|byte| **byte != 0).map(|byte| char::from(*byte).to_string()).unwrap_or_default();
        let (mut parts, mut at) = (Vec::new(), 1);
        while at < name.len() {
            let (part, next) = compressed(name, at)?;
            parts.push(if part == 0 { String::new() } else { String::from_utf8_lossy(blob(self.blobs, part)?).into_owned() });
            at = next;
        }
        Some(Some(parts.join(&separator)))
    }
}

//! What `PathPlan` (TtCompileCache.cs) asks of the files of a project, in one batch: it reads each once and says what is in it.
//! Every decision stays in C#, which has the same function for each answer and uses it for any file that is not [`SCANNED`].
//!
//! Request: u32 abi, u32 folders, each bytes (UTF-8), u32 words, each bytes, u32 files, per file: u8 asked, path.
//! Response: per file a record of u32 flags, i64 length, i64 ticks, 32 bytes SHA-256 (with [`DIGEST`]), u32 names_len and one
//! bit per word; then the names of the files in order, each i32 length (-1: a directive without a readable path) and bytes.
//! The names take what the caller's buffer has left: a file whose names do not fit is not scanned.

use crate::hash::{finish, identity, open_shared};
use crate::wire::Reader;
use crate::{BAD_REQUEST, IO};
use memchr::memmem::{find, Finder};
use memchr::{memchr, memchr_iter, memrchr2};
use ring::digest::{Context, SHA256};
use std::io::Read;
use std::path::Path;

// asked of a file (`FileScan` in Native.cs)
const SOURCE: u8 = 1; // include comments, directives, words
const CONFIG: u8 = 2; // folders also with every backslash removed
const ASSEMBLY: u8 = 4; // the markers of `PathPlan.Read`, and nothing else
const DIGEST: u8 = 8;

// found
const SCANNED: u32 = 1;
const INCLUDE: u32 = 2;
const UTF8: u32 = 4;
const FOLDER: u32 = 8;
const FOLDER_UNESCAPED: u32 = 16;
/// the identifiers, as the compiler compares them, are not the text: the caller rewrites them
const REWRITE: u32 = 32;
const CALLER: u32 = 64;
const FRAME: u32 = 128;
const PLUGIN: u32 = 256;

const RECORD: usize = 4 + 8 + 8 + 32 + 4;
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// every character that .NET has in `UnicodeCategory.Format`.  More would only rewrite more files; NativeHarness looks at every
/// code point, so a runtime with a longer list fails the tests
fn format_char(c: char) -> bool {
    matches!(c, '\u{ad}' | '\u{600}'..='\u{605}' | '\u{61c}' | '\u{6dd}' | '\u{70f}' | '\u{890}'..='\u{891}' | '\u{8e2}' | '\u{180e}'
        | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{feff}'
        | '\u{fff9}'..='\u{fffb}' | '\u{110bd}' | '\u{110cd}' | '\u{13430}'..='\u{1343f}' | '\u{1bca0}'..='\u{1bca3}'
        | '\u{1d173}'..='\u{1d17a}' | '\u{e0001}' | '\u{e0020}'..='\u{e007f}')
}

/// `Identifiers(text) is null`, or what it makes of the text contains nothing that the text does not: no escapes, and no format
/// characters but byte order marks in front of everything
fn rewrite(text: &str) -> bool {
    let rest = text.trim_start_matches('\u{feff}');
    find(rest.as_bytes(), b"\\u").is_some() || find(rest.as_bytes(), b"\\U").is_some() || !rest.is_ascii() && rest.chars().any(format_char)
}

/// `PathPlan.Include`
fn include(text: &[u8]) -> bool {
    let block = find(text, b"/**");
    memchr_iter(b'<', text).any(|open| {
        let name = &text[open + 1..];
        let named = name.len() >= 7
            && name[..7].eq_ignore_ascii_case(b"include")
            && !name.get(7).is_some_and(|&c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':'));
        named && {
            let before = &text[..open];
            let line = memrchr2(b'\n', b'\r', before).map_or(0, |i| i + 1);
            find(&before[line..], b"///").is_some() || block.is_some_and(|at| at + 3 <= open)
        }
    })
}

/// `PathPlan.Named`: appends what it finds to `out`
fn named(text: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while let Some(next) = text.get(i..).and_then(|rest| memchr(b'#', rest)) {
        i += next + 1;
        let mut word = i;
        while text.get(word).is_some_and(|&c| !matches!(c, b'\n' | b'\r' | b'"' | b'#') && !c.is_ascii_alphanumeric()) {
            word += 1;
        }
        let mut line = &text[word..];
        let checksum = line.starts_with(b"pragma");
        if !checksum && !line.starts_with(b"line") {
            continue;
        }
        if let Some(end) = memchr::memchr2(b'\n', b'\r', line) {
            line = &line[..end];
        }
        let Some(open) = memchr(b'"', line) else { continue };
        if checksum && find(&line[..open], b"checksum").is_none() {
            continue;
        }
        line = &line[open + 1..];
        match memchr(b'"', line) {
            None => out.extend((-1i32).to_le_bytes()),
            Some(close) => {
                out.extend((close as i32).to_le_bytes());
                out.extend(&line[..close]);
            }
        }
    }
}

struct Needles<'a> {
    /// each folder as UTF-8 and as UTF-16
    utf8: Vec<Finder<'a>>,
    utf16: Vec<Finder<'static>>,
    words: Vec<Finder<'a>>,
}

struct Found {
    flags: u32,
    digest: [u8; 32],
}

/// None: not for this code to say
fn examine(asked: u8, data: &[u8], needles: &Needles, words: &mut [u8], names: &mut Vec<u8>) -> Option<Found> {
    let has = |word: &[u8]| find(data, word).is_some();
    let mut found = Found { flags: SCANNED, digest: [0; 32] };
    let mut set = |yes: bool, flag: u32| {
        if yes {
            found.flags |= flag;
        }
    };
    if asked & ASSEMBLY != 0 {
        set(has(b"CallerFilePathAttribute"), CALLER);
        set(has(b"StackFrame") && has(b"GetFileName"), FRAME);
        set(has(b"GeneratorAttribute") || has(b"DiagnosticAnalyzerAttribute"), PLUGIN);
        return Some(found);
    }
    // UTF-16 and UTF-32 are decoded in C# first
    if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) || data.starts_with(&[0, 0, 0xfe, 0xff]) {
        return None;
    }
    let text = std::str::from_utf8(data).ok();
    set(text.is_some(), UTF8);
    set(text.is_none_or(rewrite), REWRITE);
    set(needles.utf8.iter().chain(&needles.utf16).any(|n| n.find(data).is_some()), FOLDER);
    if asked & CONFIG != 0 {
        // without valid UTF-8, removing bytes and decoding do not commute
        text?;
        let plain: Vec<u8> = data.iter().copied().filter(|&b| b != b'\\').collect();
        set(needles.utf8.iter().any(|n| n.find(&plain).is_some()), FOLDER_UNESCAPED);
    }
    if asked & SOURCE != 0 {
        set(include(data), INCLUDE);
        named(data, names);
        for (i, word) in needles.words.iter().enumerate() {
            if word.find(data).is_some() {
                words[i / 8] |= 1 << (i % 8);
            }
        }
    }
    if asked & DIGEST != 0 {
        let mut hash = Context::new(&SHA256);
        hash.update(data);
        found.digest = finish(hash).ok()?;
    }
    Some(found)
}

/// the whole of a regular file of a reasonable size
fn read(path: &Path, into: &mut Vec<u8>) -> bool {
    into.clear();
    // before the open: opening a pipe waits for its writer
    std::fs::metadata(path).is_ok_and(|m| m.is_file())
        && open_shared(path).is_ok_and(|file| file.take(MAX_FILE + 1).read_to_end(into).is_ok_and(|n| n as u64 <= MAX_FILE))
}

fn list<'a>(r: &mut Reader<'a>) -> Result<Vec<&'a [u8]>, i32> {
    let count = r.u32()? as usize;
    if count > r.remaining() / 4 {
        return Err(BAD_REQUEST);
    }
    (0..count).map(|_| r.bytes()).collect()
}

pub(crate) fn scan(request: &[u8], response: &mut [u8]) -> Result<(), i32> {
    let mut r = Reader::new(request)?;
    let (folders, words) = (list(&mut r)?, list(&mut r)?);
    let needles = Needles {
        utf8: folders.iter().map(|f| Finder::new(*f)).collect(),
        utf16: folders
            .iter()
            .map(|f| {
                let wide: Vec<u8> = std::str::from_utf8(f).map_err(|_| BAD_REQUEST)?.encode_utf16().flat_map(u16::to_le_bytes).collect();
                Ok(Finder::new(&wide).into_owned())
            })
            .collect::<Result<_, i32>>()?,
        words: words.iter().map(|w| Finder::new(*w)).collect(),
    };
    let files = r.u32()? as usize;
    let size = RECORD + words.len().div_ceil(8);
    if files > r.remaining() / 5 || files.checked_mul(size).is_none_or(|n| n > response.len()) {
        return Err(BAD_REQUEST);
    }
    let (records, mut space) = response.split_at_mut(files * size);
    let (mut data, mut names) = (Vec::new(), Vec::new());
    for record in records.chunks_exact_mut(size) {
        record.fill(0);
        let asked = r.u8()?;
        let path = r.path()?;
        names.clear();
        // the identity first, as FileInfo before the read: a file changed in between does not keep its old identity
        let Ok((length, ticks)) = identity(path) else { continue };
        if !read(path, &mut data) {
            continue;
        }
        let (head, bits) = record.split_at_mut(RECORD);
        let Some(found) = examine(asked, &data, &needles, bits, &mut names) else { continue };
        if names.len() > space.len() {
            bits.fill(0);
            continue;
        }
        let (used, rest) = std::mem::take(&mut space).split_at_mut(names.len());
        used.copy_from_slice(&names);
        space = rest;
        head[..4].copy_from_slice(&found.flags.to_le_bytes());
        head[4..12].copy_from_slice(&length.to_le_bytes());
        head[12..20].copy_from_slice(&ticks.to_le_bytes());
        head[20..52].copy_from_slice(&found.digest);
        head[52..].copy_from_slice(&u32::try_from(names.len()).map_err(|_| IO)?.to_le_bytes());
    }
    if r.is_empty() {
        Ok(())
    } else {
        Err(BAD_REQUEST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ABI;
    use std::os::unix::ffi::OsStrExt;

    fn put(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend((bytes.len() as u32).to_le_bytes());
        out.extend(bytes);
    }

    fn request(files: &[(u8, &Path)]) -> Vec<u8> {
        let mut q = ABI.to_le_bytes().to_vec();
        for list in [&[&b"/work/repo"[..]][..], &[b"GetFrame", b"Absent"]] {
            q.extend((list.len() as u32).to_le_bytes());
            list.iter().for_each(|x| put(&mut q, x));
        }
        q.extend((files.len() as u32).to_le_bytes());
        for (asked, path) in files {
            q.push(*asked);
            put(&mut q, path.as_os_str().as_bytes());
        }
        q
    }

    fn u32_at(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn answers_per_file_and_leaves_what_it_cannot_read_or_fit() {
        let dir = std::env::temp_dir().join(format!("ttdn-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, content: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, content).unwrap();
            p
        };
        let source = file("a.cs", b"\xef\xbb\xbf/// <include file=\"x\"/>\n#line 1 \"b.cs\"\n#line 2 \"open\n GetFrame /work/repo");
        let wide = file("w.cs", &[0xff, 0xfe, b'a', 0]);
        let config = file("c", b"a = /work\\/repo");
        let gone = dir.join("gone");
        let q = request(&[(SOURCE, &source), (SOURCE, &wide), (CONFIG, &config), (SOURCE, &gone), (SOURCE, &dir)]);
        let size = RECORD + 1;
        let mut out = vec![0xaau8; 5 * size + 64];
        scan(&q, &mut out).unwrap();
        assert_eq!(u32_at(&out, 0), SCANNED | INCLUDE | UTF8 | FOLDER);
        assert_eq!(u32_at(&out, 52), 4 + 4 + 4, "one name and one unreadable");
        assert_eq!(out[RECORD], 1, "the first word only");
        assert_eq!(&out[5 * size..5 * size + 12], b"\x04\0\0\0b.cs\xff\xff\xff\xff");
        assert_eq!(u32_at(&out, size), 0, "UTF-16");
        assert_eq!(u32_at(&out, 2 * size), SCANNED | UTF8 | FOLDER_UNESCAPED);
        assert_eq!((u32_at(&out, 3 * size), u32_at(&out, 4 * size)), (0, 0), "gone, and a directory");

        let mut small = vec![0u8; 5 * size + 3];
        scan(&q, &mut small).unwrap();
        assert_eq!(u32_at(&small, 0), 0, "its names do not fit");
        assert_eq!(small[RECORD], 0);
        assert_eq!(scan(&q, &mut small[..5 * size - 1]), Err(BAD_REQUEST));
        for cut in 0..q.len() {
            assert!(scan(&q[..cut], &mut out).is_err(), "{cut}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rewrites_only_where_identifiers_differ_from_the_text() {
        for (text, want) in [("plain", false), ("\u{feff}\u{feff}é ©", false), ("a\u{feff}", true), ("a\\u0041", true), ("\u{ad}", true)]
        {
            assert_eq!(rewrite(text), want, "{text:?}");
        }
    }
}

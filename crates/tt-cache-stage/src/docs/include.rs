use std::{borrow::Cow, sync::LazyLock};

use regex::{Regex, bytes};

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)<include").expect("a constant"));
/// The rest of a tag, up to its end.
static ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^(?:[^"'>]|"[^"]*"|'[^']*')*"#).expect("a constant"));
static FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\bfile\s*=(?:\s*(?:"([^"]*)"|'([^']*)'))?"#).expect("a constant"));
static TAG_IN_BYTES: LazyLock<bytes::Regex> = LazyLock::new(|| bytes::Regex::new("(?i-u)<include").expect("a constant"));
static DECLARED_ENCODING: LazyLock<bytes::Regex> =
    LazyLock::new(|| bytes::Regex::new(r#"(?i-u)\A\s*<\?xml[^>]*?\sencoding\s*=\s*["']([^"']*)"#).expect("a constant"));
static ASSEMBLY: LazyLock<bytes::Regex> = LazyLock::new(|| bytes::Regex::new(r"(?-u)<doc>\s*<assembly>\s*<name>([^<]+)</name>").expect("a constant"));

/// Where the compiler starts to look: in the comments of a source, or in a file that a comment names.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Place {
    Source,
    Xml,
}

/// Sources that a tool compiles to C# first. The compiler sees the result, at a path that only that tool knows.
pub const GENERATES_SOURCES: [&str; 3] = [".razor", ".cshtml", ".tt"];

/// The files that the compiler reads for the `<include>` tags in a file. The name is literal: no properties, no wildcards, and a backslash separates
/// nothing. `None` is a name that cannot be read from the text: code that puts a comment together, or characters whose encoding is uncertain.
///
/// Any import, a target during the build or a variable can set a code page for the sources. So a name with more than plain ASCII is certain only after a
/// byte order mark, which comes first. That costs hits, and a name read in the wrong way would be the name of another file.
pub fn files_of(data: &[u8], place: Place) -> Vec<Option<String>> {
    let has_nul = data.contains(&0);
    let without_nul = if has_nul { Cow::Owned(data.iter().copied().filter(|byte| *byte != 0).collect()) } else { Cow::Borrowed(data) };
    if !TAG_IN_BYTES.is_match(&without_nul) {
        // a code page that shares nothing with ASCII, such as EBCDIC
        let is_foreign = !data.is_empty() && !data.iter().any(|byte| matches!(byte, 0 | b'<' | b' ')) && str::from_utf8(data).is_err();
        return if is_foreign { vec![None] } else { Vec::new() };
    }
    let has_code_page = match place {
        Place::Source => true,
        Place::Xml => DECLARED_ENCODING
            .captures(data)
            .is_some_and(|encoding| !["utf-8", "utf8", "us-ascii", "ascii"].contains(&&*String::from_utf8_lossy(&encoding[1]).to_lowercase())),
    };
    let (text, doubt) = read(data, &without_nul, has_code_page);
    let mut names = Vec::new();
    for tag in tags(&text, place) {
        for file in FILE.captures_iter(tag) {
            let name = file.get(1).or(file.get(2)).map_or("", |name| name.as_str());
            let name = if doubt.covers(name) { None } else { unescape(name) };
            let name = name.filter(|name| !name.is_empty() && !name.contains('\0') && !(place == Place::Source && name.ends_with('\\')));
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// Which characters of a text can be wrong.
enum Doubt {
    Nothing,
    BeyondAscii,
    /// Also ASCII that starts something else in UTF-7, HZ or ISO-2022.
    Escapes,
    Everything,
}

impl Doubt {
    fn covers(&self, name: &str) -> bool {
        match self {
            Self::Nothing => false,
            Self::BeyondAscii => !name.is_ascii(),
            Self::Escapes => name.contains(|c: char| !c.is_ascii() || "+~\x1b\x0e\x0f".contains(c)),
            Self::Everything => true,
        }
    }
}

fn read(data: &[u8], without_nul: &[u8], has_code_page: bool) -> (String, Doubt) {
    let latin1 = |data: &[u8]| data.iter().copied().map(char::from).collect();
    if let Some(text) = text_of(data).filter(|text| text.starts_with('\u{feff}')) {
        return (text, Doubt::Nothing);
    }
    if data.contains(&0) {
        let wide = [utf32(data, false), utf32(data, true), utf16(data, false), utf16(data, true)];
        return match wide.into_iter().flatten().find(|text| TAG.is_match(text)) {
            Some(text) => (text, Doubt::Nothing),
            None => (latin1(without_nul), Doubt::Everything),
        };
    }
    let (text, doubt) = match str::from_utf8(data) {
        Ok(text) => (text.to_owned(), Doubt::Nothing),
        Err(_) => (latin1(data), Doubt::BeyondAscii),
    };
    (text, if has_code_page { Doubt::Escapes } else { doubt })
}

/// `None` for what no XML file can have.
fn unescape(text: &str) -> Option<String> {
    let mut parts = text.split('&');
    let mut plain = parts.next()?.to_owned();
    for part in parts {
        let (entity, rest) = part.split_once(';')?;
        plain.push(match entity {
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "amp" => '&',
            _ => {
                let number = entity.strip_prefix('#')?;
                let number = number.strip_prefix(['x', 'X']).map_or_else(|| number.parse(), |hex| u32::from_str_radix(hex, 16));
                char::from_u32(number.ok()?)?
            }
        });
        plain.push_str(rest);
    }
    Some(plain)
}

/// The name of the assembly at the start of a documentation file that the compiler wrote.
pub fn assembly_of(start: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(&ASSEMBLY.captures(start)?[1]).into_owned();
    // Visual Basic writes it on a line of its own
    Some(unescape(&name).unwrap_or(name).trim().to_owned())
}

/// Why a source that a generator made can read a file, if it can. Its generator picks the encoding, and the pdb does not say which: a byte order mark,
/// or plain UTF-8. Anything else can hide a comment. `Readable` in `TtCompileCache.cs` has the same rule.
pub fn why_generated_counts(data: &[u8]) -> Option<&'static str> {
    match text_of(data).filter(|text| !text.chars().any(is_control) && !looks_like_utf7(text)) {
        None => Some("is in an encoding that tt-cache cannot establish: it can have an <include> documentation comment"),
        Some(text) => has_include(&text).then_some("has an <include> documentation comment"),
    }
}

fn is_control(c: char) -> bool {
    matches!(c, '\0'..='\x08' | '\x0e'..='\x1f')
}

/// UTF-7 has `+ADw-` for `<`.
fn looks_like_utf7(text: &str) -> bool {
    let is_base64 = |c: char| c.is_ascii_alphanumeric() || c == '+' || c == '/';
    let lower = text.to_ascii_lowercase();
    lower.match_indices("-include").any(|(at, _)| {
        let before = &text[..at];
        let run = &before[before.trim_end_matches(is_base64).len()..];
        run.len() > 1 && run[..run.len() - 1].contains('+')
    })
}

/// UTF-8, or what the byte order mark says.
pub fn text_of(data: &[u8]) -> Option<String> {
    match data {
        [0xff, 0xfe, 0, 0, ..] => utf32(data, false),
        [0, 0, 0xfe, 0xff, ..] => utf32(data, true),
        [0xff, 0xfe, ..] => utf16(data, false),
        [0xfe, 0xff, ..] => utf16(data, true),
        _ => String::from_utf8(data.to_vec()).ok(),
    }
}

fn utf16(data: &[u8], big: bool) -> Option<String> {
    let (units, rest) = data.as_chunks();
    let units = units.iter().map(|unit| if big { u16::from_be_bytes(*unit) } else { u16::from_le_bytes(*unit) });
    char::decode_utf16(units).collect::<Result<_, _>>().ok().filter(|_| rest.is_empty())
}

fn utf32(data: &[u8], big: bool) -> Option<String> {
    let (units, rest) = data.as_chunks();
    let units = units.iter().map(|unit| if big { u32::from_be_bytes(*unit) } else { u32::from_le_bytes(*unit) });
    units.map(char::from_u32).collect::<Option<_>>().filter(|_| rest.is_empty())
}

/// The attributes of each `<include>` tag that the compiler can see. Only the text is looked at, so a string with such a comment counts too. That only
/// costs hits.
fn tags(text: &str, place: Place) -> impl Iterator<Item = &str> {
    TAG.find_iter(text).filter_map(move |tag| {
        let (before, rest) = (&text[..tag.start()], &text[tag.end()..]);
        let is_longer_name = rest.starts_with(|c: char| c.is_alphanumeric() || "_.:-".contains(c));
        let line = &before[before.rfind(['\n', '\r']).map_or(0, |at| at + 1)..];
        let is_read = place == Place::Xml || line.contains("///") || line.contains("'''") || before.contains("/**");
        if is_longer_name || !is_read { None } else { Some(ATTRIBUTES.find(rest)?.as_str()) }
    })
}

/// Without a file the compiler reads nothing.
fn has_include(text: &str) -> bool {
    tags(text, Place::Source).any(|tag| FILE.is_match(tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sources() {
        for (text, counts) in [
            ("/// <include file=\"a.xml\" path=\"x\"/>\nclass A {}", true),
            ("''' <INCLUDE path='x' FILE = 'a.xml'/>", true),
            ("/**\n * <include file='a.xml' path='x'/>\n */", true),
            ("///<include\n file='a.xml'/>", true),
            ("/// <include path='x'/>", false),
            ("/// <includes file='x'/>", false),
            ("// <include file='a.xml'/>", false),
            ("/// text\nvar x = \"<include file='a'/>\";", false),
            ("class A {}", false),
        ] {
            assert_eq!(why_generated_counts(text.as_bytes()), counts.then_some("has an <include> documentation comment"), "{text}");
        }
    }

    #[test]
    fn encodings() {
        let text = "\u{feff}/// <include file='a.xml'/>";
        let utf16 = |to: fn(u16) -> [u8; 2]| text.encode_utf16().flat_map(to).collect::<Vec<_>>();
        let utf32 = |to: fn(u32) -> [u8; 4]| text.chars().flat_map(|c| to(c as u32)).collect::<Vec<_>>();
        for data in [text.as_bytes().to_vec(), utf16(u16::to_le_bytes), utf16(u16::to_be_bytes), utf32(u32::to_le_bytes), utf32(u32::to_be_bytes)] {
            assert_eq!(why_generated_counts(&data), Some("has an <include> documentation comment"));
        }
        let no_mark = &utf16(u16::to_le_bytes)[2..];
        for data in [no_mark, b"// caf\xe9", b"/// +ADw-include file+AD0-'a.xml'", b"// \x1b$B", b"\xff\xfea"] {
            assert!(why_generated_counts(data).unwrap().contains("encoding"), "{}", data.escape_ascii());
        }
        assert!(why_generated_counts("// café - a+b-include".as_bytes()).is_some(), "it could be UTF-7");
        assert_eq!(why_generated_counts("// café, non-include\r\n\t".as_bytes()), None);
    }

    #[test]
    fn assemblies() {
        let file = |name: &str| format!("<?xml version=\"1.0\"?>\n<doc>\n    <assembly>\n        <name>{name}</name>\n    </assembly>");
        assert_eq!(assembly_of(file("My.Lib").as_bytes()).as_deref(), Some("My.Lib"));
        assert_eq!(assembly_of(file("\nA&amp;B\n").as_bytes()).as_deref(), Some("A&B"));
        assert_eq!(assembly_of(b"<doc/>"), None);
    }

    fn in_source(data: impl AsRef<[u8]>) -> Vec<Option<String>> {
        files_of(data.as_ref(), Place::Source)
    }

    fn in_xml(data: impl AsRef<[u8]>) -> Vec<Option<String>> {
        files_of(data.as_ref(), Place::Xml)
    }

    fn name(name: &str) -> Vec<Option<String>> {
        vec![Some(name.to_owned())]
    }

    /// UTF-16 and UTF-32, in both orders.
    fn wide(text: &str) -> [Vec<u8>; 4] {
        [
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            text.chars().flat_map(|c| u32::from(c).to_le_bytes()).collect(),
            text.chars().flat_map(|c| u32::from(c).to_be_bytes()).collect(),
        ]
    }

    #[test]
    fn the_names_that_the_compiler_sees() {
        assert_eq!(in_source("/** x\n * <INCLUDE\n * path='a[b>1]' file = 'a&amp;b&#46;x&#x6D;l'/> */"), name("a&b.xml"));
        assert_eq!(in_source("/// <include path='x'/>\n// <include file='x'/>\n/// <includes file='x'/>"), []);
        assert_eq!(in_source("/// <include file='a'/>\n/// <include file='b'/>\n/// <include file='a'/>"), [name("a"), name("b")].concat());
        assert_eq!(in_xml("<d><include file='x.xml'/></d>"), name("x.xml"));
        for unreadable in ["\\\" + name + \\\"", "", "a&unknown;", "a&b", "a&#0;"] {
            assert_eq!(in_source(format!("/// <include file=\"{unreadable}\"/>")), [None], "{unreadable}");
        }
        assert_eq!(in_source(b"\x61\x61\x61\x40\x4c\x89\x95"), [None], "EBCDIC");
        assert_eq!(in_source(""), []);
    }

    #[test]
    fn a_name_in_an_uncertain_encoding_is_not_guessed() {
        let line = |name: &str| format!("/// <include file='{name}'/>");
        assert_eq!(in_source(b"/// <include file='caf\xe9.xml'/>"), [None], "no UTF-8 and no mark");
        assert_eq!(in_source(b"// \xe9\n/// <include file='caf&#233;.xml'/>"), name("café.xml"), "ASCII is the same in each");
        assert_eq!(in_source(line("café.xml")), [None], "UTF-8, but there can be a code page");
        assert_eq!(in_source(line("d+e.xml")), [None], "+ starts an escape in UTF-7");
        assert_eq!(in_source(b"\xef\xbb\xbf/// <include file='caf\xe9.xml'/>"), [None], "damaged");
        assert_eq!(in_source(format!("\u{feff}{}", line("café.xml"))), name("café.xml"), "a mark comes before the code page");
        for data in wide(&format!("\u{feff}{}", line("café.xml"))) {
            assert_eq!(in_source(data), name("café.xml"));
        }
        for data in wide(&line("\u{6361}.xml")) {
            assert_eq!(in_source(data), name("\u{6361}.xml"), "its bytes are `ac`");
        }
        let odd = [&wide(&line("d.xml"))[0][..], b"x"].concat();
        assert_eq!(in_source(odd), [None], "damaged");
        let xml = |encoding: &str, name: &str| format!("<?xml version=\"1.0\" encoding=\"{encoding}\"?><d><include file='{name}'/></d>");
        assert_eq!(in_xml(xml("windows-1252", "café.xml")), [None]);
        assert_eq!(in_xml(xml("windows-1252", "d.xml")), name("d.xml"));
        assert_eq!(in_xml(xml("UTF-8", "café.xml")), name("café.xml"));
        assert_eq!(in_xml(xml("UTF-8", "caf\u{fffd}.xml")), name("caf\u{fffd}.xml"), "a file can have that name");
    }
}

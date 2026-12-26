use std::sync::LazyLock;

use regex::{Regex, bytes};

static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new("(?i)<include").expect("a constant"));
/// The rest of a tag, up to its end.
static ATTRIBUTES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^(?:[^"'>]|"[^"]*"|'[^']*')*"#).expect("a constant"));
static FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bfile\s*=").expect("a constant"));
static ASSEMBLY: LazyLock<bytes::Regex> = LazyLock::new(|| bytes::Regex::new(r"(?-u)<doc>\s*<assembly>\s*<name>([^<]+)</name>").expect("a constant"));

/// The name of the assembly at the start of a documentation file that the compiler wrote.
pub fn assembly_of(start: &[u8]) -> Option<String> {
    let name = String::from_utf8_lossy(&ASSEMBLY.captures(start)?[1]).into_owned();
    let name = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'"), ("&amp;", "&")]
        .iter()
        .fold(name, |name, (from, to)| name.replace(from, to));
    // Visual Basic writes it on a line of its own
    Some(name.trim().to_owned())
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

fn text_of(data: &[u8]) -> Option<String> {
    let units = |size: usize, big: bool| {
        let whole = data.len().is_multiple_of(size);
        whole.then(|| {
            data.chunks_exact(size).map(move |unit| {
                let add = |sum: u32, byte: &u8| sum << 8 | u32::from(*byte);
                if big { unit.iter().fold(0, add) } else { unit.iter().rev().fold(0, add) }
            })
        })
    };
    let utf16 = |big| char::decode_utf16(units(2, big)?.map(|unit| unit as u16)).collect::<Result<String, _>>().ok();
    let utf32 = |big| units(4, big)?.map(char::from_u32).collect::<Option<String>>();
    match data {
        [0xff, 0xfe, 0, 0, ..] => utf32(false),
        [0, 0, 0xfe, 0xff, ..] => utf32(true),
        [0xff, 0xfe, ..] => utf16(false),
        [0xfe, 0xff, ..] => utf16(true),
        _ => String::from_utf8(data.to_vec()).ok(),
    }
}

/// Only the text is looked at, so a string with such a comment counts too. That only costs hits.
fn has_include(text: &str) -> bool {
    TAG.find_iter(text).any(|tag| {
        let (before, rest) = (&text[..tag.start()], &text[tag.end()..]);
        let is_longer_name = rest.starts_with(|c: char| c.is_alphanumeric() || "_.:-".contains(c));
        let line = &before[before.rfind(['\n', '\r']).map_or(0, |at| at + 1)..];
        let is_documentation = line.contains("///") || line.contains("'''") || before.contains("/**");
        // without a file the compiler reads nothing
        !is_longer_name && is_documentation && ATTRIBUTES.find(rest).is_some_and(|attributes| FILE.is_match(attributes.as_str()))
    })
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
}

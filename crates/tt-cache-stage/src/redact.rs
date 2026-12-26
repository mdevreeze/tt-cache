//! What a build prints ends up in the cache, as the log of the task. Secrets in it are replaced.

use std::{borrow::Cow, sync::LazyLock};

use regex::bytes::{Captures, Regex, RegexBuilder};

use crate::{leaks::has_mark, policy::Policy};

const REPLACEMENT: &[u8] = b"[secret redacted by tt-cache]";
const NAME: &str = r"[A-Za-z0-9_.:/@-]*(?:_authToken|_auth|_password|password|passwd|token|secret|api[_-]?key)";
/// One of these is in every such name.
const MARKS: [&[u8]; 5] = [b"auth", b"pass", b"token", b"secret", b"key"];

struct Patterns {
    key_begins: Regex,
    /// `name = value`, `name: value` and `"name": "value"`, with the value in quotes or not. The name and the quotes stay.
    values: [Regex; 2],
    /// A YAML name at the start of a line. Its value can go on below it.
    yaml: Regex,
    /// `|` or `>`: the value is all below.
    yaml_block: Regex,
    /// A mapping or a list.
    yaml_node: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let regex = |text: &str| RegexBuilder::new(text).unicode(false).build().expect("a constant");
    Patterns {
        key_begins: regex(r"-----BEGIN [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----"),
        values: [
            regex(&format!(r#"(?i)({NAME}["']?[ \t]*[:=][ \t]*)("(?:\\.|[^"\\\n])+"|'[^'\n]+')"#)),
            regex(&format!(r#"(?i)({NAME}["']?[ \t]*[:=][ \t]*)([^\s"',;}}{{\]\[]+)"#)),
        ],
        yaml: regex(&format!(r#"(?i)^([ \t]*(?:-[ \t]+)*)["']?{NAME}["']?[ \t]*:(?:[ \t]+(.*))?$"#)),
        yaml_block: regex(r"^(?:[!&]\S+[ \t]+)*[|>][-+0-9]*(?:[ \t]+#.*)?$"),
        yaml_node: regex(r#"^[ \t]*(?:-(?:[ \t]|$)|["']?[A-Za-z0-9_.@/-]+["']?[ \t]*:(?:[ \t]|$))"#),
    }
});

/// What the lines below a YAML name are, as far as they are indented more.
#[derive(Clone, Copy, PartialEq)]
enum Below {
    /// Its value, or a mapping or a list that is no secret.
    Unknown,
    Value,
    /// Up to this quote.
    Quoted(u8),
}

/// Remembers from line to line whether it is in a value.
#[derive(Default)]
pub struct Redactor {
    in_key: bool,
    below: Option<(usize, Below)>,
}

fn quote_of(value: &[u8]) -> Option<u8> {
    value.first().copied().filter(|first| matches!(first, b'"' | b'\''))
}

fn without_value(found: &Captures) -> Vec<u8> {
    let (name, value) = (&found[1], &found[2]);
    if value.starts_with(b"[secret") {
        return found[0].to_vec();
    }
    let quote: Vec<u8> = quote_of(value).into_iter().collect();
    [name, &quote, REPLACEMENT, &quote].concat()
}

impl Redactor {
    /// `line` can end with a line break.
    pub fn line<'a>(&mut self, line: &'a [u8]) -> Cow<'a, [u8]> {
        let has_break = line.ends_with(b"\n");
        let with_break = |mut text: Vec<u8>| {
            text.extend(has_break.then_some(b'\n'));
            Cow::Owned(text)
        };
        if self.in_key {
            self.in_key = memchr::memmem::find(line, b"-----END").is_none();
            return with_break(REPLACEMENT.to_vec());
        }
        if line.trim_ascii().is_empty() {
            return line.into();
        }
        if self.is_value_below(line) {
            return with_break(REPLACEMENT.to_vec());
        }
        let patterns = &*PATTERNS;
        let mut text = Cow::Borrowed(line);
        if has_mark(&text) {
            if patterns.key_begins.is_match(&text) {
                self.in_key = memchr::memmem::find(&text, b"-----END").is_none();
                return with_break(REPLACEMENT.to_vec());
            }
            for pattern in &Policy::get().output_content {
                text = pattern.0.replace_all(&text, regex::bytes::NoExpand(REPLACEMENT)).into_owned().into();
            }
        }
        let small = text.to_ascii_lowercase();
        if !MARKS.iter().any(|mark| memchr::memmem::find(&small, mark).is_some()) {
            return text;
        }
        if let Some(found) = patterns.yaml.captures(text.trim_ascii_end()) {
            let indent = found[1].len();
            let value = found.get(2).map_or(&b""[..], |value| value.as_bytes()).trim_ascii();
            let below = match quote_of(value) {
                _ if value.is_empty() || value.starts_with(b"#") => Some(Below::Unknown),
                _ if patterns.yaml_block.is_match(value) => Some(Below::Value),
                Some(quote) if !value[1..].contains(&quote) => Some(Below::Quoted(quote)),
                _ => None,
            };
            if let Some(below) = below {
                self.below = Some((indent, below));
                let Below::Quoted(_) = below else { return text };
                let before = found.get(2).map_or(0, |value| value.start());
                return with_break([&text[..before], REPLACEMENT].concat());
            }
        }
        for pattern in &patterns.values {
            text = pattern.replace_all(&text, without_value).into_owned().into();
        }
        text
    }

    fn is_value_below(&mut self, line: &[u8]) -> bool {
        let Some((indent, below)) = self.below else { return false };
        let indented = line.iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count();
        if indented <= indent || below == Below::Unknown && PATTERNS.yaml_node.is_match(line.trim_ascii_end()) {
            self.below = None;
            return false;
        }
        self.below = match below {
            Below::Quoted(quote) if line.contains(&quote) => None,
            // its first line was no mapping and no list: the rest is the value too
            Below::Unknown => Some((indent, Below::Value)),
            below => Some((indent, below)),
        };
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redacted(text: &str) -> String {
        let mut redactor = Redactor::default();
        let lines = text.as_bytes().split_inclusive(|byte| *byte == b'\n').map(|line| redactor.line(line).into_owned());
        String::from_utf8(lines.collect::<Vec<_>>().concat()).unwrap()
    }

    #[test]
    fn a_value_on_one_line() {
        for (line, secret) in [
            ("//r/:_authToken=\"q1w2e3r4t5\"\n", "q1w2e3r4t5"),
            ("\"_authToken\": \"abcd1234\",\n", "abcd1234"),
            ("_password='zz99zz'\n", "zz99zz"),
            ("password: hunter2xyz\n", "hunter2xyz"),
            ("token=tok123tok\n", "tok123tok"),
            ("{\"token\":\"t0k3n\"}\n", "t0k3n"),
            ("  npmAuthToken: 'abc'\n", "abc'"),
            ("npm_a1B2c3D4e5F6a1B2c3D4e5F6a1B2c3D4e5F6 in a text", "npm_"),
        ] {
            let text = redacted(line);
            assert!(!text.contains(secret) && text.contains("[secret redacted by tt-cache]"), "{text}");
            assert_eq!(text.ends_with('\n'), line.ends_with('\n'));
        }
        assert_eq!(redacted("{\"token\": \"x\", \"user\": \"joe\"}"), "{\"token\": \"[secret redacted by tt-cache]\", \"user\": \"joe\"}");
        for fine in ["tokens: 5 compiled\n", "a plain line\n", "\n", "monkey business"] {
            assert_eq!(redacted(fine), fine);
        }
    }

    #[test]
    fn a_private_key() {
        let text = redacted("a\n-----BEGIN RSA PRIVATE KEY-----\nMIIB\n\nxyz\n-----END RSA PRIVATE KEY-----\nb\n");
        assert_eq!(text.lines().filter(|line| *line == "[secret redacted by tt-cache]").count(), 5, "{text}");
        assert!(text.starts_with("a\n") && text.ends_with("\nb\n"));
    }

    #[test]
    fn a_yaml_value_that_goes_on_below() {
        for text in [
            "password: >\n  s3cr3t one\n\n  s3cr3t two\nuser: joe\n",
            "a:\n  - token: |-   # note\n      s3cr3t\n    user: joe\n",
            "secret: !!str >2\n   s3cr3t\nuser: joe\n",
            "api_key:\n  s3cr3t one\n  s3cr3t: two\nuser: joe\n",
            "password: \"s3cr3t one\n  s3cr3t two\"\nuser: joe\n",
            "\"_authToken\": >\r\n  s3cr3t\r\nuser: joe\r\n",
        ] {
            let result = redacted(text);
            assert!(!result.contains("s3cr3t") && result.contains("user: joe"), "{result}");
            assert_eq!(result.lines().count(), text.lines().count());
        }
        let fine = "token:\n  count: 5\n  kind: plain\nerror: bad token\n    at run (a.js:1)\n";
        assert_eq!(redacted(fine), fine, "a mapping and a stack trace");
    }
}

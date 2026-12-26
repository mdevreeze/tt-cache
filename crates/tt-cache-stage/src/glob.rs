use regex::Regex;
use serde::Deserialize;

use crate::error::{Result, stop};

/// The pattern of an output, relative to the checkout. `**/` is any number of folders, `**` the rest of the path, `*` and `?` stay in one name.
#[derive(Clone, Debug, Deserialize)]
#[serde(from = "String")]
pub struct Glob {
    pub text: String,
    /// The folder up to the first name with a wildcard.
    pub folder: String,
    pub is_wild: bool,
    regex: Regex,
}

impl From<String> for Glob {
    fn from(text: String) -> Self {
        let is_wild = text.contains(['*', '?']);
        let plain: Vec<_> = text.split('/').take_while(|name| !name.contains(['*', '?'])).collect();
        let folder = plain[..plain.len() - usize::from(!is_wild)].join("/");
        let (mut pattern, mut rest) = (r"\A".to_owned(), &*text);
        while let Some(next) = rest.chars().next() {
            let (length, part) = match next {
                '*' if rest.starts_with("**/") => (3, "(?:[^/]+/)*".to_owned()),
                '*' if rest.starts_with("**") => (2, ".+".to_owned()),
                '*' => (1, "[^/]*".to_owned()),
                '?' => (1, "[^/]".to_owned()),
                plain => (plain.len_utf8(), regex::escape(plain.encode_utf8(&mut [0; 4]))),
            };
            pattern.push_str(&part);
            rest = &rest[length..];
        }
        let regex = Regex::new(&(pattern + r"\z")).expect("every other character is escaped");
        Self { folder, is_wild, regex, text }
    }
}

impl Glob {
    pub fn matches(&self, path: &str) -> bool {
        self.regex.is_match(path)
    }

    /// The folder that a task writes, or the one file.
    pub fn root(&self) -> &str {
        if self.is_wild { &self.folder } else { &self.text }
    }
}

/// The places that a task writes, by name.
pub fn roots(globs: &[Glob]) -> Vec<String> {
    let mut roots: Vec<_> = globs.iter().map(|glob| glob.root().to_owned()).filter(|root| !root.is_empty()).collect();
    roots.sort_unstable();
    roots.dedup();
    roots
}

/// A path from a cache entry must stay in the checkout, and out of the places of Git and of tt-cache.
pub fn check_path(path: &str) -> Result<()> {
    let bad_name = |name: &str| matches!(name, "" | "." | ".." | ".git");
    if path.contains(['\0', '\\']) || path.len() > 1024 || path.split('/').any(bad_name) || path.split('/').next() == Some(crate::FOLDER) {
        stop!(Invalid, "unsafe path {path:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns() {
        for (glob, yes, no) in [
            ("a/dist/**", "a/dist/x/y.js", "a/dist"),
            ("a/**/b.js", "a/b.js", "a/xb.js"),
            ("a/**/b.js", "a/x/y/b.js", "a/x/y/c.js"),
            ("a/*.js", "a/b.js", "a/b/c.js"),
            ("a/?.(js)", "a/b.(js)", "a/bc.(js)"),
            ("a/b.js", "a/b.js", "a/bxjs"),
        ] {
            let glob = Glob::from(glob.to_owned());
            assert!(glob.matches(yes) && !glob.matches(no), "{}", glob.text);
        }
    }

    #[test]
    fn places() {
        let globs = ["a/dist/**", "b/x.js", "a/dist/**/*.js", "c/*/x", "**"].map(|glob| Glob::from(glob.to_owned()));
        assert_eq!(roots(&globs), ["a/dist", "b/x.js", "c"]);
        assert_eq!((globs[1].folder.as_str(), globs[1].is_wild), ("b", false));
    }

    #[test]
    fn paths_of_a_cache_entry() {
        check_path("a/b.js").unwrap();
        for bad in ["", "/etc/x", "../x", "a/../x", "a//b", "a/.git/hooks", ".git/x", ".turboturbo/x", "a\\b", "a\0b", "./a"] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
    }
}

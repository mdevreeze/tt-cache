use std::{collections::BTreeMap, sync::LazyLock};

use regex::bytes::{Regex, RegexBuilder};
use serde::Deserialize;
use tt_cache_model::Digest;

/// What counts as a secret: the same rules for the inputs (the generator reads the same file), the outputs and what comes from the cache.
#[derive(Deserialize)]
pub struct Policy {
    pub dirs: Vec<String>,
    pub names: Vec<String>,
    pub allow: Vec<String>,
    pub exts: Vec<String>,
    /// File names that are a secret only when the content matches.
    content_checked: BTreeMap<String, Pattern>,
    /// What no output may contain.
    pub output_content: Vec<Pattern>,
    /// Packages that nobody can open here, but that somebody has looked at: the checksum, and what it is.
    opaque_allow: BTreeMap<String, String>,
    /// Names of files that are never in a cache key.
    pub never_input: Vec<String>,
    /// For `tt-cache verify`.
    pub verify_noise: Vec<Noise>,
}

/// Outputs that no build makes twice with the same bytes.
#[derive(Deserialize)]
pub struct Noise {
    /// For the whole path.
    pub pattern: String,
    pub reason: String,
}

/// For text in any encoding that has the ASCII characters.
#[derive(Deserialize)]
#[serde(try_from = "String")]
pub struct Pattern(pub Regex);

impl TryFrom<String> for Pattern {
    type Error = regex::Error;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        RegexBuilder::new(&text).unicode(false).build().map(Self)
    }
}

impl Policy {
    pub fn get() -> &'static Self {
        static POLICY: LazyLock<Policy> =
            LazyLock::new(|| serde_json::from_str(include_str!("../../../tt-gen/policy.json")).expect("a test reads it"));
        &POLICY
    }

    /// By the name alone, in any case.
    pub fn is_secret(&self, path: &str) -> bool {
        let path = path.to_lowercase();
        let (folders, name) = crate::dir::split(&path);
        let matches = |pattern: &String| match pattern.split_once('*') {
            Some((start, end)) => name.len() >= start.len() + end.len() && name.starts_with(start) && name.ends_with(end),
            None => name == pattern,
        };
        folders.split('/').any(|folder| self.dirs.iter().any(|dir| dir == folder))
            || !self.allow.iter().any(|allowed| allowed == name)
                && (self.names.iter().any(matches) || self.exts.iter().any(|ext| name.ends_with(ext)))
    }

    /// For a name such as `.npmrc`: what makes the file a secret.
    pub fn content_rule(&self, path: &str) -> Option<&Regex> {
        self.content_checked.get(&crate::dir::split(path).1.to_lowercase()).map(|pattern| &pattern.0)
    }

    pub fn is_never_input(&self, path: &str) -> bool {
        let name = crate::dir::split(path).1.to_lowercase();
        self.never_input.contains(&name)
    }

    pub fn allows_opaque(&self, digest: &Digest) -> bool {
        self.opaque_allow.contains_key(digest.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names() {
        let policy = Policy::get();
        for secret in [".env", "a/.ENV.local", "a/server.Key", "x.pfx", "home/.aws/config", ".SSH/known_hosts", "credentials", "a/.netrc"] {
            assert!(policy.is_secret(secret), "{secret}");
        }
        for fine in ["env", ".env.example", "a/.env.sample", "keys", "x.key.txt", "aws/config", "credentials.md", ".npmrc", ".environment"] {
            assert!(!policy.is_secret(fine), "{fine}");
        }
        assert!(policy.is_secret(".aws/.env.example"), "the folder decides");
    }

    #[test]
    fn an_npmrc_is_judged_by_its_content() {
        let rule = Policy::get().content_rule("a/.NPMRC").unwrap();
        for secret in ["//r.example/:_authToken=x", "registry=x\n  _password = y", "username=me"] {
            assert!(rule.is_match(secret.as_bytes()), "{secret}");
        }
        assert!(!rule.is_match(b"registry=https://r.example/\nauto-install-peers=true"));
        assert!(Policy::get().content_rule("npmrc").is_none());
    }
}

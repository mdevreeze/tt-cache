//! The key can neither have a secret in it nor know whether the build read one.

use std::{path::Path, sync::LazyLock};

use regex::Regex;
use tt_cache_stage::{Glob, policy::Policy};

use crate::files::{is_no_source, join, read_start, walk};

/// Files that a build often copies to its outputs as they are. With a key or a token inside, the outputs would be refused in every run.
const COPIED: [&str; 11] = [".json", ".yml", ".yaml", ".xml", ".config", ".ini", ".toml", ".properties", ".conf", ".txt", ".settings"];
const LARGEST: u64 = 1 << 20;

static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)secret|token|passw|pwd|credential|api_?key|private_?key|access_?key|connection_?string|_auth\b|dsn\b").expect("a constant")
});
static LOGIN_IN_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"://[^/\s@]*:[^/\s@]+@").expect("a constant"));

/// By the name, or by the content for a name such as `.npmrc`. One that cannot be read counts.
pub fn is_secret(root: &Path, path: &str) -> bool {
    let policy = Policy::get();
    let has_secret = |rule: &regex::bytes::Regex| read_start(&root.join(path), LARGEST).map_or(true, |data| rule.is_match(&data));
    policy.is_secret(path) || policy.content_rule(path).is_some_and(has_secret)
}

/// Whether a file that a build can copy has a private key or a token in it.
pub fn has_secret(root: &Path, path: &str) -> bool {
    let name = path.to_lowercase();
    COPIED.iter().any(|end| name.ends_with(end))
        && read_start(&root.join(path), LARGEST + 1).is_ok_and(|data| data.len() as u64 <= LARGEST && holds_secret(&data))
}

fn holds_secret(data: &[u8]) -> bool {
    Policy::get().output_content.iter().any(|pattern| pattern.0.is_match(data))
}

/// The secrets in the tree of a project. `skip` has names that belong to the build.
pub fn in_project(root: &Path, folder: &str, skip: &[String]) -> Vec<String> {
    find(root, folder, true, |name| skip.iter().any(|skip| skip == name), has_secret)
}

pub fn in_tree(root: &Path, folder: &str) -> Vec<String> {
    find(root, folder, true, |_| false, |_, _| false)
}

/// Not in the folders in it.
pub fn in_folder(root: &Path, folder: &str) -> Vec<String> {
    find(root, folder, false, |_| false, |_, _| false)
}

fn find(root: &Path, folder: &str, is_deep: bool, skips: impl Fn(&str) -> bool, counts_too: impl Fn(&Path, &str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    walk(root, &join("", folder), &mut |entry| {
        if entry.is_folder {
            let name = format!("{}/", entry.name);
            if Policy::get().is_secret(&name) {
                found.push(format!("{}/", entry.path));
                return false;
            }
            return is_deep && !is_no_source(&entry.name) && !skips(&entry.name);
        }
        if is_secret(root, &entry.path) || counts_too(root, &entry.path) {
            found.push(entry.path.clone());
        }
        false
    });
    found
}

/// The secrets that a pattern in a project file names. It can lead to places that hold no sources otherwise.
pub fn declared(root: &Path, pattern: &str) -> Vec<String> {
    let glob = Glob::from(pattern.to_owned());
    if !glob.is_wild {
        let is_there = root.join(pattern).is_file() && is_secret(root, pattern);
        return if is_there { vec![pattern.to_owned()] } else { Vec::new() };
    }
    let mut found = Vec::new();
    walk(root, &glob.folder, &mut |entry| {
        if !entry.is_folder && glob.matches(&entry.path) && is_secret(root, &entry.path) {
            found.push(entry.path.clone());
        }
        !matches!(&*entry.name, ".git" | "node_modules" | ".turboturbo")
    });
    found
}

/// Whether a `.env` file still has only settings, as the user declared.
pub fn is_public_env(root: &Path, path: &str) -> bool {
    why_not_public(root, path).is_none()
}

/// What makes a `.env` file more than settings. Only the name of a variable, never its value.
pub fn why_not_public(root: &Path, path: &str) -> Option<String> {
    let file = root.join(path);
    let Some(data) = std::fs::read(&file).ok().filter(|_| !file.is_symlink()) else {
        return Some("is not a regular file that can be read".to_owned());
    };
    if holds_secret(&data) {
        return Some("holds a private key or token".to_owned());
    }
    let name = String::from_utf8_lossy(&data).lines().find_map(credential);
    name.map(|name| format!("has {name}, which looks like a credential"))
}

/// The variable that a line sets, also in a comment.
fn credential(line: &str) -> Option<String> {
    let line = line.trim().trim_start_matches('#').trim();
    let (name, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
    let is_set = !value.trim().trim_matches(['\'', '"']).is_empty();
    (is_set && (SECRET_NAME.is_match(name) || LOGIN_IN_URL.is_match(value))).then(|| name.trim().chars().take(60).collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

    #[test]
    fn places_of_secrets() {
        let sample = Sample::new(json!({}));
        let key = "-----BEGIN RSA PRIVATE KEY-----";
        for (path, text) in [
            ("a/.env", ""),
            ("a/b/server.PFX", ""),
            ("a/.aws/config", ""),
            ("a/.npmrc", "//r.example/:_authToken=x"),
            ("a/b/app.json", key),
            ("a/b/notes.cs", key),
            ("a/.env.example", ""),
            ("a/b/.npmrc", "registry=https://r.example/"),
            ("a/bin/.env", ""),
            ("a/coverage/.env", ""),
            (".env", ""),
        ] {
            sample.write(path, text);
        }
        let root = sample.dir.path();
        let sorted = |mut found: Vec<String>| {
            found.sort();
            found
        };
        assert_eq!(sorted(in_project(root, "a", &["coverage".to_owned()])), ["a/.aws/", "a/.env", "a/.npmrc", "a/b/app.json", "a/b/server.PFX"]);
        assert_eq!(sorted(in_tree(root, "a/b")), ["a/b/server.PFX"]);
        assert_eq!(in_folder(root, "."), [".env"]);
        assert_eq!(sorted(declared(root, "a/**/*")), ["a/.aws/config", "a/.env", "a/.npmrc", "a/b/server.PFX", "a/bin/.env", "a/coverage/.env"]);
        assert_eq!((declared(root, "a/.env"), declared(root, "a/b/app.json")), (vec!["a/.env".to_owned()], vec![]));
    }

    #[test]
    fn a_large_file_is_not_searched() {
        let sample = Sample::new(json!({}));
        for (size, counts) in [(LARGEST - 40, true), (LARGEST, false)] {
            sample.write("a.json", &format!("{}\n-----BEGIN PRIVATE KEY-----", " ".repeat(usize::try_from(size).unwrap())));
            assert_eq!(has_secret(sample.dir.path(), "a.json"), counts, "{size}");
        }
    }

    #[test]
    fn a_public_env() {
        let sample = Sample::new(json!({}));
        for (text, is_public) in [
            ("# paths\nPYTHONPATH=$PYTHONPATH:src\nAPI_TOKEN=\nDSN=''\n", true),
            ("API_TOKEN=x", false),
            ("export DB_PASSWORD='x'", false),
            ("#OLD_SECRET=x", false),
            ("URL=postgres://me:x@db/x", false),
            ("A=-----BEGIN PRIVATE KEY-----", false),
        ] {
            sample.write(".env", text);
            assert_eq!(is_public_env(sample.dir.path(), ".env"), is_public, "{text}");
        }
        assert!(!is_public_env(sample.dir.path(), "gone"));
    }
}

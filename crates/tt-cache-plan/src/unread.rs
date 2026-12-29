//! Markdown files and the settings of a code host or an editor, directly in the folder of a crate, change often, and most builds never read them. But Rust code
//! can: `include_str!("../README.md")`, or a test that opens a workflow. So the generator leaves these files out of the inputs of a Rust project, and in every
//! run the checksums of those that its code can name go to `state/named/<project>.json`, which is an input.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    sync::LazyLock,
};

use regex::Regex;
use tt_cache_stage::{Glob, hash, parallel, policy::Policy};

use crate::{
    Decisions,
    files::{is_below, join, keep_only, walk, write_json},
    manifest::{Manifest, Project},
};

const FOLDERS: [&str; 5] = [".github", ".gitlab", ".circleci", ".vscode", ".idea"];
/// The files of a project in this many folders at most: Turborepo has a limit for the patterns of a task.
const MOST_FOLDERS: usize = 64;

/// Code that finds Markdown files without a full name: `"*.md"`, `"{name}.md"`, `with_extension("md")`. The text is in small letters.
static ANY_MARKDOWN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[^\w-])\.md\b|"md"|cargo_pkg_readme"#).expect("a constant"));
/// Code that takes the whole folder of the crate.
static ANY_FILE: LazyLock<Regex> = LazyLock::new(|| {
    let takes = r"(?:\bfolder\s*=|\binclude_dir!\s*\(|\bread_dir\s*\(|\bwalk\w*::new\s*\()";
    Regex::new(&format!(r#"{takes}\s*&?(?:"(?:\./?|\$cargo_manifest_dir/?)"|env!\s*\(\s*"cargo_manifest_dir"\s*\)\s*\))"#)).expect("a constant")
});

/// What the generator leaves out of the inputs of a Rust project with these folders.
pub fn patterns(folders: &[String]) -> impl Iterator<Item = String> {
    let of = |folder: &String| {
        let settings = FOLDERS.iter().map(|name| join(folder, name) + "/**");
        [join(folder, "*.md")].into_iter().chain(settings).collect::<Vec<_>>()
    };
    folders.iter().take(MOST_FOLDERS).flat_map(of)
}

/// Writes the state of every Rust project.
pub fn find(decisions: &Decisions, manifest: &Manifest) -> Result<(), String> {
    let projects: Vec<_> = manifest.projects.iter().filter(|(_, project)| project.lang == "rust").collect();
    let folder = decisions.folder.path().join("state/named");
    for (name, project) in &projects {
        write_json(folder.join(format!("{name}.json")), &named(decisions, project))?;
    }
    keep_only(&folder, &projects.iter().map(|(name, _)| format!("{name}.json")).collect())
}

/// The files that the generator left out and that the code can read, with their checksums.
fn named(decisions: &Decisions, project: &Project) -> BTreeMap<String, String> {
    let candidates = candidates(decisions, project);
    if candidates.is_empty() {
        return BTreeMap::new();
    }
    let names: BTreeSet<_> = candidates.values().map(String::as_str).collect();
    let (code, links) = code_and_links(decisions, project);
    let used = used(&code, &names);
    let is_linked = |path: &str| links.iter().any(|target| target == path || is_below(path, target));
    let digest = |path: &String| fs::File::open(decisions.root().join(path)).ok().and_then(|mut file| hash::of(&mut file).ok());
    let state = |path: &String| digest(path).map_or_else(|| "unreadable".to_owned(), |digest| digest.to_string());
    let is_named = |(path, name): &(&String, &String)| used.contains(name.as_str()) || is_linked(path);
    candidates.iter().filter(is_named).map(|(path, _)| (path.clone(), state(path))).collect()
}

/// By path, with the name that code would use: of the file, or of the folder with the settings.
fn candidates(decisions: &Decisions, project: &Project) -> BTreeMap<String, String> {
    let declared: Vec<_> = project.unread.iter().map(|pattern| Glob::from(pattern.clone())).collect();
    let policy = Policy::get();
    let mut found = BTreeMap::new();
    let mut add = |path: &str, name: &str| {
        // no key may have the checksum of a secret
        if !policy.is_secret(path) && !policy.is_never_input(path) && !declared.iter().any(|glob| glob.matches(path)) {
            found.insert(path.to_owned(), name.to_lowercase());
        }
    };
    for folder in project.folders() {
        walk(decisions.root(), &join("", folder), &mut |entry| {
            if !entry.is_folder && entry.name.ends_with(".md") {
                add(&entry.path, &entry.name);
            }
            false
        });
        for name in FOLDERS {
            walk(decisions.root(), &join(folder, name), &mut |entry| {
                if !entry.is_folder {
                    add(&entry.path, name);
                }
                true
            });
        }
    }
    found
}

/// All Rust code that the project builds, in small letters. And where its links lead: code can use the name of the link.
fn code_and_links(decisions: &Decisions, project: &Project) -> (Vec<String>, BTreeSet<String>) {
    let root = decisions.root();
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let (mut files, mut links) = (BTreeSet::new(), BTreeSet::new());
    for folder in project.folders().iter().map(String::as_str).chain(project.shared_folders()) {
        walk(root, &join("", folder), &mut |entry| {
            let path = root.join(&entry.path);
            if let Ok(target) = fs::read_link(&path) {
                links.insert(join(entry.path.rsplit_once('/').map_or("", |(folder, _)| folder), &target.to_string_lossy()));
                // the end of a chain, or of an absolute path
                let end = path.canonicalize().ok();
                links.extend(end.and_then(|end| Some(end.strip_prefix(&real_root).ok()?.to_str()?.to_owned())));
            }
            if !entry.is_folder && entry.name.ends_with(".rs") {
                files.insert(entry.path.clone());
            }
            // Cargo marks the folder that it builds in
            entry.is_folder
                && ![".git", "node_modules", ".turboturbo"].contains(&&*entry.name)
                && !path.join("CACHEDIR.TAG").exists()
        });
    }
    let files: Vec<_> = files.into_iter().collect();
    let read = |path: &String| Ok::<_, std::convert::Infallible>(fs::read(root.join(path)).map(|data| without_comments(&data)).unwrap_or_default());
    let Ok(code) = parallel::each(&files, read);
    (code, links)
}

/// Only lines that are nothing but a comment. Documentation stays, because its examples are tests.
fn without_comments(source: &[u8]) -> String {
    let source = String::from_utf8_lossy(source).to_lowercase();
    let is_comment = |line: &str| line.starts_with("//") && !line.starts_with("///") && !line.starts_with("//!");
    source.lines().filter(|line| !is_comment(line.trim_start())).fold(String::with_capacity(source.len()), |text, line| text + line + "\n")
}

/// When in doubt, a file is used: a name in the data of a test counts too.
fn used<'a>(code: &[String], names: &BTreeSet<&'a str>) -> BTreeSet<&'a str> {
    if code.iter().any(|text| ANY_FILE.is_match(text)) {
        return names.clone();
    }
    let any_markdown = code.iter().any(|text| ANY_MARKDOWN.is_match(text));
    let is_used = |name: &&&str| match name.ends_with(".md") {
        true => any_markdown || code.iter().any(|text| text.contains(**name)),
        false => code.iter().any(|text| has_folder(text, name)),
    };
    names.iter().filter(is_used).copied().collect()
}

/// `.github` is also in `api.github.com`.
fn has_folder(text: &str, name: &str) -> bool {
    let goes_on = |rest: &str| rest.starts_with(|next: char| next.is_alphanumeric() || matches!(next, '_' | '-' | '.' | '='));
    text.match_indices(name).any(|(at, _)| !goes_on(&text[at + name.len()..]))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::{Value, json};
    use tt_cache_run::json;

    use super::*;
    use crate::tests::Sample;

    const FILES: [&str; 4] = ["README.md", "CHANGELOG.md", ".github/workflows/ci.yml", "a/README.md"];

    fn sample(project: Value) -> Sample {
        let sample = Sample::new(json!({ "all": project }));
        FILES.iter().chain(&["docs/guide.md", ".github/.env"]).for_each(|path| sample.write(path, "1"));
        sample
    }

    fn state(sample: &Sample) -> Value {
        sample.uncached();
        json(&sample.dir.path().join(".turboturbo/state/named/all.json"))
    }

    fn names(sample: &Sample) -> Vec<String> {
        state(sample).as_object().unwrap().keys().cloned().collect()
    }

    #[test]
    fn only_what_the_code_can_name() {
        let whole = json!({ "lang": "rust", "dir": "." });
        for (code, expected) in [
            ("fn main() {}", &[][..]),
            ("  // see README.md and .github/workflows\nlet url = \"https://api.github.com\";", &[]),
            ("let all = [\"*.github=0\", \"application/vnd.github.v3+json\"];", &[]),
            ("#![doc = include_str!(\"../README.md\")]", &["README.md"]),
            ("/// ```\n/// open(\"CHANGELOG.md\");\n/// ```", &["CHANGELOG.md"]),
            ("File::open(\"readme.MD\")", &["README.md"]),
            ("glob(\"*.md\")", &["CHANGELOG.md", "README.md"]),
            ("format!(\"{name}.md\")", &["CHANGELOG.md", "README.md"]),
            ("path.with_extension(\"md\")", &["CHANGELOG.md", "README.md"]),
            ("env!(\"CARGO_PKG_README\")", &["CHANGELOG.md", "README.md"]),
            ("write(\"日本語.md\")", &[]),
            ("root.join(\".github\").join(\"workflows\")", &[".github/workflows/ci.yml"]),
            ("File::open(\".github/workflows/ci.yml\")", &[".github/workflows/ci.yml"]),
            ("WalkDir::new(\".\")", &[".github/workflows/ci.yml", "CHANGELOG.md", "README.md"]),
            ("fs::read_dir(env!(\"CARGO_MANIFEST_DIR\"))", &[".github/workflows/ci.yml", "CHANGELOG.md", "README.md"]),
            ("#[derive(RustEmbed)]\n#[folder = \"./\"]", &[".github/workflows/ci.yml", "CHANGELOG.md", "README.md"]),
            ("WalkDir::new(\"src\")", &[]),
        ] {
            let sample = sample(whole.clone());
            sample.write("src/bin/x.rs", code);
            assert_eq!(names(&sample), expected, "{code}");
        }
    }

    #[test]
    fn the_key_has_the_content() {
        let sample = sample(json!({ "lang": "rust", "dir": "." }));
        sample.write("src/lib.rs", "include_str!(\"../README.md\")");
        let first = state(&sample);
        sample.write("CHANGELOG.md", "2");
        assert_eq!(state(&sample), first);
        sample.write("README.md", "2");
        assert_ne!(state(&sample), first);
        sample.write("target/CACHEDIR.TAG", "");
        sample.write("target/made.rs", "\"CHANGELOG.md\"");
        assert_eq!(names(&sample), ["README.md"]);
    }

    #[test]
    fn a_link_to_a_file_names_it() {
        let sample = sample(json!({ "lang": "rust", "dir": "." }));
        sample.write("src/lib.rs", "include_str!(\"text\")");
        let link = |target: &str, name: &str| symlink(target, sample.dir.path().join("src").join(name)).unwrap();
        link("../CHANGELOG.md", "text");
        assert_eq!(names(&sample), ["CHANGELOG.md"], "and no other file");
        link("../.github", "settings");
        link("text", "more");
        assert_eq!(names(&sample), [".github/workflows/ci.yml", "CHANGELOG.md"]);
    }

    #[test]
    fn the_folders_of_a_workspace() {
        let sample = sample(json!({ "lang": "rust", "dir": ".", "dirs": ["a", "b"], "sharedInputs": ["shared/**"], "unread": ["b/**"] }));
        sample.write("b/README.md", "1");
        sample.write("b/lib.rs", "");
        assert_eq!(names(&sample), [""; 0]);
        sample.write("shared/lib.rs", "\"README.md\"");
        assert_eq!(names(&sample), ["a/README.md"], "without the one that the user declared");
    }

    #[test]
    fn the_generator_leaves_out_what_is_looked_up_here() {
        let folders = ["", "a"].map(str::to_owned);
        let globs: Vec<_> = patterns(&folders).map(Glob::from).collect();
        let sample = sample(json!({ "lang": "rust", "dir": ".", "dirs": [".", "a"] }));
        sample.write("lib.rs", "WalkDir::new(\".\")");
        assert_eq!(names(&sample).len(), FILES.len());
        assert!(FILES.iter().all(|path| globs.iter().any(|glob| glob.matches(path))));
        assert!(!["docs/guide.md", "src/x.rs", "Cargo.toml", "a/b/README.md"].iter().any(|path| globs.iter().any(|glob| glob.matches(path))));
    }
}

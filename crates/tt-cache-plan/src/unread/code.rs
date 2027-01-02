//! What the code of a project can read, by the names in it. When in doubt, a file counts: a name in the data of a test does too.

use std::{collections::{BTreeMap, BTreeSet}, fs, path::Path, sync::LazyLock};

use regex::Regex;
use tt_cache_stage::{Glob, parallel};

use super::{
    DOCUMENTATION, ENDS,
    rust::{RunsInBuild, while_compiling},
};
use crate::{
    files::{is_below, join, walk},
    manifest::Project,
};

/// What code would use to find a file. All in small letters.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Name {
    /// The name of a file with documentation, and its ending.
    Text(String, &'static str),
    /// A folder with documentation, from the folder of the project.
    Folder(String),
    /// A file or folder with settings. It starts with a dot.
    Settings(String),
}

pub struct Code {
    lang: String,
    /// By path, without the lines that are nothing but a comment.
    texts: BTreeMap<String, String>,
    /// The links in the project and where they lead: code can use the name of the link.
    pub links: BTreeSet<(String, String)>,
    /// The crates of a Rust workspace.
    manifests: BTreeMap<String, toml::Table>,
    takes_everything: bool,
    takes_readme: bool,
    /// It finds files with these endings without their full names.
    takes_endings: Vec<&'static str>,
}

/// What takes files of the project without a name for them, in one language.
struct Patterns {
    /// Code without one of these words does not match `any_file`. Looking for plain text first is many times as fast, above all in a file with other
    /// letters than those of English.
    words: &'static [&'static str],
    /// The whole folder of the project.
    any_file: Regex,
    /// The readme, as the package has it in its metadata.
    any_readme: Regex,
}

impl Patterns {
    fn of(lang: &str) -> &'static Self {
        static RUST: LazyLock<Patterns> = LazyLock::new(|| {
            let takes = r"(?:\bfolder\s*=|\binclude_dir!\s*\(|\bread_dir\s*\(|\bwalk\w*::new\s*\()";
            let whole = r#"(?:"(?:\./?|\$cargo_manifest_dir/?)"|env!\s*\(\s*"cargo_manifest_dir"\s*\)\s*\))"#;
            Patterns::new(&["folder", "include_dir!", "read_dir", "walk"], &format!(r"{takes}\s*&?{whole}"), "cargo_pkg_readme")
        });
        static PYTHON: LazyLock<Patterns> = LazyLock::new(|| {
            let os = r#"\bos\.(?:walk|listdir|scandir)\(\s*(?:["']\./?["']|os\.getcwd\(\))?\s*\)"#;
            let here = r#"\bpath(?:\(\s*(?:["']\.?["'])?\s*\)|\.cwd\(\))\.(?:rglob|glob|iterdir|walk)\("#;
            let file = r"\b__file__\b.*\b(?:rglob|glob|iterdir|walk|listdir|scandir)\(";
            Patterns::new(&["os.", "path", "__file__"], &[os, here, file].join("|"), r#"\bmetadata\(\s*["'_a-z]"#)
        });
        static JAVASCRIPT: LazyLock<Patterns> = LazyLock::new(|| {
            let list = r#"\breaddir(?:sync)?\(\s*(?:["'`]\./?["'`]|process\.cwd\(\)|__dirname\b|import\.meta\.dirname\b)\s*[,)]"#;
            Patterns::new(&["readdir", "**/"], &format!(r#"{list}|["'`](?:\./)?\*\*/\*(?:\.\*)?["'`]"#), NEVER)
        });
        static DOTNET: LazyLock<Patterns> =
            LazyLock::new(|| Patterns::new(&["include"], r#"\binclude\s*=\s*"(?:\$\(msbuild\w+\)[\\/]?)?\*\*?(?:[\\/]\*)?(?:\.\*)?[;"]"#, NEVER));
        match lang {
            "rust" => &RUST,
            "py" => &PYTHON,
            "js" => &JAVASCRIPT,
            _ => &DOTNET,
        }
    }

    fn new(words: &'static [&'static str], any_file: &str, any_readme: &str) -> Self {
        let regex = |text| Regex::new(text).expect("a constant");
        Self { words, any_file: regex(any_file), any_readme: regex(any_readme) }
    }

    fn takes_any_file(&self, text: &str) -> bool {
        self.words.iter().any(|word| text.contains(word)) && self.any_file.is_match(text)
    }
}

const NEVER: &str = r"[^\s\S]";

/// Tools of JavaScript that read the documentation in a folder without a name for it: they make a site from it, or look for class names in every file.
static SITE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"docusaurus|vitepress|eleventy|markdown|\bmdx\b|\bremark\b|tailwind").expect("a constant"));

impl Code {
    pub fn of(root: &Path, project: &Project) -> Self {
        let (files, links) = find(root, project);
        let read = |path: &String| Ok::<_, std::convert::Infallible>(fs::read(root.join(path)).map(|data| relevant(path, &data)).unwrap_or_default());
        let Ok(texts) = parallel::each(&files, read);
        let crates = project.folders().iter().map(|folder| join("", folder)).filter(|_| project.lang == "rust");
        let manifest = |folder: String| Some((folder.clone(), fs::read_to_string(root.join(&folder).join("Cargo.toml")).ok()?.parse().ok()?));
        let manifests = crates.filter_map(manifest).collect();
        let is_site = |path: &String, text: &String| path.ends_with("package.json") && !project.shared_inputs.contains(path) && SITE.is_match(text);
        let has_site = files.iter().zip(&texts).any(|(path, text)| is_site(path, text));
        Self::with(&project.lang, files.into_iter().zip(texts).collect(), links, manifests, has_site)
    }

    fn with(
        lang: &str,
        texts: BTreeMap<String, String>,
        links: BTreeSet<(String, String)>,
        manifests: BTreeMap<String, toml::Table>,
        has_site: bool,
    ) -> Self {
        let patterns = Patterns::of(lang);
        // most of the time goes here, and one project can have most of the code
        let all: Vec<_> = texts.values().collect();
        let look = |text: &&String| {
            let endings = ENDS.map(|end| has_ending(text, end));
            Ok::<_, std::convert::Infallible>((patterns.takes_any_file(text), patterns.any_readme.is_match(text), endings))
        };
        let Ok(found) = parallel::each(&all, look);
        let takes_everything = has_site || found.iter().any(|(any_file, ..)| *any_file);
        let takes_readme = found.iter().any(|(_, any_readme, _)| *any_readme);
        let takes_endings =
            ENDS.into_iter().enumerate().filter(|(at, _)| found.iter().any(|(.., endings)| endings[*at])).map(|(_, end)| end).collect();
        Self { lang: lang.to_owned(), texts, links, manifests, takes_everything, takes_readme, takes_endings }
    }

    /// What a build of Rust code can read, without what only its tests do.
    pub fn of_build(&self) -> Self {
        let runs = RunsInBuild::of(&self.manifests);
        let part = |(path, text): (&String, &String)| (path.clone(), if runs.has(path) { text.clone() } else { while_compiling(text) });
        // `cargo build` does not compile these
        let others: Vec<_> = self.manifests.keys().flat_map(|folder| ["tests", "benches", "examples"].map(|name| join(folder, name))).collect();
        let texts = self.texts.iter().filter(|(path, _)| !others.iter().any(|folder| is_below(path, folder)));
        Self::with(&self.lang, texts.map(part).collect(), self.links.clone(), self.manifests.clone(), false)
    }

    pub fn can_name(&self, name: &Name) -> bool {
        let any = |test: &dyn Fn(&str) -> bool| self.takes_everything || self.texts.values().any(|text| test(text));
        match name {
            Name::Text(name, _) if self.takes_readme && name.starts_with("readme") => true,
            Name::Text(name, end) => self.takes_endings.contains(end) || any(&|text| text.contains(name.as_str())),
            Name::Folder(name) => any(&|text| has_path(text, name)),
            Name::Settings(name) => any(&|text| has_settings(text, name)),
        }
    }
}

/// The files with the code of a project, and its links.
fn find(root: &Path, project: &Project) -> (Vec<String>, BTreeSet<(String, String)>) {
    let (mut files, mut links) = (BTreeSet::new(), BTreeSet::new());
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let outputs: Vec<_> = project.outputs.values().flatten().map(|output| Glob::from(output.clone())).collect();
    let is_ours = |name: &str| [".git", "node_modules", ".turboturbo"].contains(&name) || project.excludes.iter().any(|exclude| exclude == name);
    for folder in project.folders().iter().map(String::as_str).chain(project.shared_folders()) {
        let folder = join("", folder);
        // the program that builds the documentation has its names
        let documentation = DOCUMENTATION.map(|name| join(&folder, name));
        walk(root, &folder, &mut |entry| {
            let path = root.join(&entry.path);
            if let Ok(target) = fs::read_link(&path) {
                let mut add = |target: String| links.insert((entry.path.clone(), target));
                add(join(entry.path.rsplit_once('/').map_or("", |(folder, _)| folder), &target.to_string_lossy()));
                // the end of a chain, or of an absolute path
                let end = path.canonicalize().ok();
                end.and_then(|end| Some(add(end.strip_prefix(&real_root).ok()?.to_str()?.to_owned())));
            }
            if !entry.is_folder {
                if is_code(&project.lang, &entry.name) && !outputs.iter().any(|glob| glob.matches(&entry.path)) {
                    files.insert(entry.path.clone());
                }
                return false;
            }
            let builds_documentation = project.lang != "rust" && documentation.contains(&entry.path);
            // Cargo marks the folder that it builds in
            !is_ours(&entry.name) && !builds_documentation && !path.join("CACHEDIR.TAG").exists()
        });
    }
    let shared = project.shared_inputs.iter().filter(|path| is_code(&project.lang, path.rsplit('/').next().unwrap_or_default()));
    files.extend(shared.cloned());
    (files.into_iter().collect(), links)
}

fn is_code(lang: &str, name: &str) -> bool {
    let ends: &[&str] = match lang {
        "rust" => &["rs"],
        // not the programs that run the tools of the project
        "py" if name == "noxfile.py" => &[],
        "py" => &["py", "pyi", "pyx", "toml", "cfg", "ini"],
        "js" => &[
            "js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "vue", "svelte", "astro", "json", "css", "scss", "sass", "less", "html", "sh", "yml",
            "yaml",
        ],
        _ => &["cs", "vb", "fs", "csproj", "vbproj", "fsproj", "props", "targets", "proj", "razor", "cshtml", "xaml", "axaml", "resx", "tt"],
    };
    name.rsplit_once('.').is_some_and(|(_, end)| ends.contains(&end))
}

/// The text in small letters, without what no build or test reads.
fn relevant(path: &str, data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let text = match path.rsplit('/').next().unwrap_or_default() {
        "pyproject.toml" => python_settings(&text).unwrap_or_else(|| text.into_owned()).to_lowercase(),
        // the settings of tox, unless pytest has its own there
        "tox.ini" if !text.contains("[pytest]") => String::new(),
        "package.json" => package(&text).unwrap_or_else(|| text.into_owned()).to_lowercase(),
        name => without_comments(name, &text.to_lowercase()),
    };
    // of a path on Windows, or in a project file of .NET
    if path.ends_with(".rs") { text } else { text.replace("\\\\", "/").replace('\\', "/") }
}

/// Documentation in Rust code stays, because its examples are tests.
fn without_comments(name: &str, text: &str) -> String {
    let is_comment = |line: &str| match name.rsplit_once('.') {
        Some((_, "py" | "pyi" | "pyx" | "toml" | "cfg" | "ini" | "sh" | "yml" | "yaml")) => line.starts_with('#'),
        Some((_, "rs")) => line.starts_with("//") && !line.starts_with("///") && !line.starts_with("//!"),
        _ => line.starts_with("//"),
    };
    text.lines().filter(|line| !is_comment(line.trim_start())).fold(String::with_capacity(text.len()), |text, line| text + line + "\n")
}

/// Without the metadata of the package, the source archive, and the tools that neither install the project nor run its tests.
fn python_settings(text: &str) -> Option<String> {
    fn without_sources(table: &mut toml::Table) {
        table.remove("sdist");
        table.iter_mut().filter_map(|(_, value)| value.as_table_mut()).for_each(without_sources);
    }
    let mut settings: toml::Table = text.parse().ok()?;
    ["project", "dependency-groups"].iter().for_each(|name| _ = settings.remove(*name));
    if let Some(tools) = settings.get_mut("tool").and_then(toml::Value::as_table_mut) {
        ["tox", "ruff", "mypy", "pyright", "coverage"].iter().for_each(|name| _ = tools.remove(*name));
        if let Some(uv) = tools.get_mut("uv").and_then(toml::Value::as_table_mut) {
            uv.retain(|name, _| name == "build-backend");
        }
        without_sources(tools);
    }
    Some(settings.to_string())
}

/// Without what only counts when the package is published, and without the scripts that `build` and `test` do not name.
fn package(text: &str) -> Option<String> {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w:.-]+").expect("a constant"));
    let mut manifest: serde_json::Map<_, _> = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    ["files", "description", "keywords", "homepage", "repository", "bugs", "lint-staged"].iter().for_each(|name| _ = manifest.remove(*name));
    let scripts = manifest.get("scripts").and_then(|scripts| scripts.as_object()).cloned().unwrap_or_default();
    let is_run = |name: &str| ["build", "bundle", "test"].iter().any(|task| [name, name.trim_start_matches("pre"), name.trim_start_matches("post")].contains(task));
    let mut todo: Vec<&str> = scripts.keys().map(String::as_str).filter(|name| is_run(name)).collect();
    let mut run = BTreeSet::new();
    while let Some(name) = todo.pop() {
        if run.insert(name) {
            let words = WORD.find_iter(scripts[name].as_str().unwrap_or_default()).map(|word| word.as_str());
            todo.extend(words.filter(|word| scripts.contains_key(*word)));
        }
    }
    let run: serde_json::Map<_, _> = run.into_iter().map(|name| (name.to_owned(), scripts[name].clone())).collect();
    manifest.insert("scripts".to_owned(), run.into());
    serde_json::to_string(&manifest).ok()
}

/// Code that finds such files without a full name: `"*.md"`, `"{name}.md"`, `with_extension("md")`.
fn has_ending(text: &str, end: &str) -> bool {
    static MARKDOWN: LazyLock<Regex> = LazyLock::new(|| ending("md"));
    static RESTRUCTURED: LazyLock<Regex> = LazyLock::new(|| ending("rst"));
    // plain text first, as in `Patterns`
    let can_match = text.match_indices(end).any(|(at, _)| text[..at].ends_with(['.', '"', '\'', '`']));
    can_match && if end == "md" { &MARKDOWN } else { &RESTRUCTURED }.is_match(text)
}

fn ending(end: &str) -> Regex {
    Regex::new(&format!(r#"(?:^|[^\w-])\.{end}\b|["'`]{end}["'`]"#)).expect("a constant")
}

/// `"docs"`, `../docs/` or `docs/*`, but not a longer path, a word in a sentence or a part of an address.
fn has_path(text: &str, folder: &str) -> bool {
    let is_edge = |c: Option<char>| c.is_some_and(|c| matches!(c, '"' | '\'' | '`' | '/' | '\\'));
    let is_end = |c: Option<char>| is_edge(c) || c.is_none_or(|c| c.is_whitespace() || matches!(c, ',' | ';' | ')'));
    text.match_indices(folder).any(|(at, _)| {
        let (before, after) = (&text[..at], &text[at + folder.len()..]);
        let (previous, next) = (before.chars().next_back(), after.chars().next());
        let goes_on = after.starts_with('/') && after.trim_start_matches('/').starts_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'));
        let word = before.rfind(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '(')).map_or(before, |start| &before[start..]);
        is_end(previous) && is_end(next) && (is_edge(previous) || is_edge(next)) && !goes_on && !word.contains("://")
    })
}

/// `.github` is also in `api.github.com`.
fn has_settings(text: &str, name: &str) -> bool {
    let goes_on = |rest: &str| rest.starts_with(|next: char| next.is_alphanumeric() || matches!(next, '_' | '-' | '.' | '='));
    text.match_indices(name).any(|(at, _)| !goes_on(&text[at + name.len()..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_of_a_folder() {
        for text in ["\"docs\"", "'../docs/*.x'", "root / \"docs\" / name", "vitepress build docs\"", "`${root}/docs`", "`docs/${name}`"] {
            assert!(has_path(text, "docs"), "{text}");
        }
        for text in ["see the docs for more", "https://example.com/docs/x", "\"https://docs.rs/docs\"", ":docs:", "\"docs/web/x\"", "mydocs/x", "\"docs_url\""] {
            assert!(!has_path(text, "docs"), "{text}");
        }
    }

    #[test]
    fn settings_of_python() {
        let text = "[project]\nname = \"a\"\nreadme = \"README.md\"\n[dependency-groups]\ndev = [{ include-group = \"docs\" }]\n[tool.flit.sdist]\n\
                    include = [\"docs/\"]\n[tool.hatch.build.targets.sdist]\ninclude = [\"docs/\"]\n[tool.tox.env.docs]\ncommands = [\"docs\"]\n\
                    [tool.uv]\ndefault-groups = [\"docs\"]\n\
                    [tool.pytest.ini_options]\ntestpaths = [\"tests\"]";
        let left = relevant("a/pyproject.toml", text.as_bytes());
        assert!(!left.contains("docs") && !left.contains("readme") && left.contains("testpaths"), "{left}");
        assert!(relevant("pyproject.toml", b"[tool.hatch.build.targets.wheel.force-include]\n\"docs/x\" = \"x\"").contains("docs/x"));
        assert_eq!(relevant("tox.ini", b"[testenv:docs]\ncommands = sphinx-build docs"), "");
        assert!(relevant("tox.ini", b"[pytest]\naddopts = docs").contains("docs"));
    }

    #[test]
    fn a_package() {
        let text = r#"{ "files": ["README.md"], "scripts": { "prebuild": "node x.md", "build": "pnpm run site", "site": "vitepress build docs", "lint": "prettier **/*.md" } }"#;
        let left = package(text).unwrap();
        assert!(left.contains("x.md") && left.contains("vitepress") && !left.contains("prettier") && !left.contains("README"), "{left}");
    }
}

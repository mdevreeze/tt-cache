//! Documentation, and the settings of a code host or an editor, change often, and most builds and tests never read them. But code can:
//! `include_str!("../README.md")`, or a test that opens a workflow. So the generator leaves these files out of the inputs, and in every run the checksums of
//! those that the code of a project can name go to `state/named/<project>.json`, which is an input. For a build of Rust code that is
//! `<project>.build.json`: it can read less than the tests. The files that the user declared as `inputs` are in both.

mod code;
mod rust;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use tt_cache_stage::{Glob, hash, parallel, policy::Policy};

use crate::{
    Decisions,
    files::{is_below, join, keep_only, walk, write_json},
    manifest::{Manifest, Project},
    secrets::is_secret,
};
use code::{Code, Name};

/// Endings of documentation: directly in the folder of a project, and anywhere in one of these folders there.
const ENDS: [&str; 2] = ["md", "rst"];
const DOCUMENTATION: [&str; 2] = ["docs", "doc"];
const SETTINGS: [&str; 8] = [".github", ".gitlab", ".circleci", ".vscode", ".idea", ".devcontainer", ".agents", ".claude"];
const SETTINGS_FILES: [&str; 2] = [".pre-commit-config.yaml", ".readthedocs.yaml"];
/// The files of a project in this many folders at most: Turborepo has a limit for the patterns of a task.
const MOST_FOLDERS: usize = 64;

/// Whether the task can do without these files. A linter reads all that it finds, and a Python build packs the sources with their documentation.
pub fn applies(lang: &str, task: &str) -> bool {
    task != "lint" && (lang, task) != ("py", "build")
}

/// Whether a file is in a folder with settings, directly in one of these folders or in that of the repository.
pub fn is_setting<'a>(path: &str, folders: impl IntoIterator<Item = &'a str>) -> bool {
    folders.into_iter().chain([""]).any(|folder| SETTINGS.iter().any(|name| is_below(path, &join(folder, name))))
}

/// What the generator leaves out of the inputs of a project with these folders.
pub fn patterns(folders: &[String]) -> impl Iterator<Item = String> {
    let documentation = ENDS.iter().flat_map(|end| {
        let below = DOCUMENTATION.iter().map(move |folder| format!("{folder}/**/*.{end}"));
        [format!("*.{end}")].into_iter().chain(below)
    });
    let settings = SETTINGS.iter().map(|folder| format!("{folder}/**")).chain(SETTINGS_FILES.map(str::to_owned));
    let patterns: Vec<_> = documentation.chain(settings).collect();
    folders.iter().take(MOST_FOLDERS).flat_map(move |folder| patterns.iter().map(|pattern| join(folder, pattern)).collect::<Vec<_>>())
}

/// The state that is an input of a task, for the project `*`.
pub fn state(lang: &str, task: &str) -> &'static str {
    if lang == "rust" && task != "test" { "named/*.build.json" } else { "named/*.json" }
}

/// Writes the state of every project.
pub fn find(decisions: &Decisions, manifest: &Manifest) -> Result<(), String> {
    let folder = decisions.folder.path().join("state");
    let has_inputs = manifest.projects.values().any(|project| !project.inputs.is_empty());
    let known = if has_inputs { decisions.known_files() } else { BTreeSet::new() };
    let projects: Vec<_> = manifest.projects.iter().collect();
    let candidates = parallel::each(&projects, |(_, project)| Ok::<_, String>(candidates(decisions, project)))?;

    // what a project uses runs in its tasks too
    let parts = |name: &String, project: &Project| -> Vec<String> {
        [name].into_iter().chain(&project.closure).filter(|name| manifest.projects.contains_key(*name)).cloned().collect()
    };
    let with_candidates = projects.iter().zip(&candidates).filter(|(_, candidates)| !candidates.is_empty());
    let needed: BTreeSet<_> = with_candidates.flat_map(|((name, project), _)| parts(name, project)).collect();
    let needed: Vec<_> = needed.into_iter().collect();
    let codes = parallel::each(&needed, |name| Ok::<_, String>((name.clone(), Code::of(decisions.root(), &manifest.projects[name]))))?;
    let codes: BTreeMap<_, _> = codes.into_iter().collect();

    let projects: Vec<_> = projects.into_iter().zip(candidates).collect();
    let names = parallel::each(&projects, |((name, project), candidates)| {
        let declared = declared(decisions, &known, project);
        let write = |task: &str, code: &[&Code]| {
            let file = state(&project.lang, task).replace('*', name);
            let mut files = named(decisions, candidates, code);
            files.extend(declared.clone());
            write_json(folder.join(&file), &files)?;
            Ok::<_, String>(file.trim_start_matches("named/").to_owned())
        };
        let code: Vec<_> = if candidates.is_empty() { Vec::new() } else { parts(name, project).iter().map(|name| &codes[name]).collect() };
        let mut names = vec![write("test", &code)?];
        if project.lang == "rust" {
            let code: Vec<_> = code.into_iter().map(Code::of_build).collect();
            names.push(write("build", &code.iter().collect::<Vec<_>>())?);
        }
        Ok::<_, String>(names)
    })?;
    keep_only(&folder.join("named"), &names.into_iter().flatten().collect())
}

/// The files that the generator left out and that the code can read, with their checksums.
fn named(decisions: &Decisions, candidates: &BTreeMap<String, Vec<Name>>, code: &[&Code]) -> BTreeMap<String, String> {
    let names: BTreeSet<_> = candidates.values().flatten().collect();
    let used: BTreeSet<_> = names.into_iter().filter(|name| code.iter().any(|code| code.can_name(name))).collect();
    // for a link that is a candidate itself, its state has the content
    let links = code.iter().flat_map(|code| &code.links).filter(|(link, _)| !candidates.contains_key(link));
    let targets: BTreeSet<_> = links.map(|(_, target)| target).collect();
    let is_linked = |path: &str| targets.iter().any(|target| *target == path || is_below(path, target));
    let is_named = |(path, names): &(&String, &Vec<Name>)| names.iter().any(|name| used.contains(name)) || is_linked(path);
    candidates.iter().filter(is_named).map(|(path, _)| (path.clone(), checksum(decisions, path))).collect()
}

fn checksum(decisions: &Decisions, path: &str) -> String {
    let digest = fs::File::open(decisions.root().join(path)).ok().and_then(|mut file| hash::of(&mut file).ok());
    digest.map_or_else(|| "unreadable".to_owned(), |digest| digest.to_string())
}

/// The `inputs` of the user, with their checksums.
fn declared(decisions: &Decisions, known: &BTreeSet<String>, project: &Project) -> BTreeMap<String, String> {
    let globs: Vec<_> = project.inputs.iter().map(|pattern| Glob::from(pattern.clone())).collect();
    let is_input = |path: &&String| globs.iter().any(|glob| glob.matches(path)) && !is_secret(decisions.root(), path);
    known.iter().filter(is_input).map(|path| (path.clone(), checksum(decisions, path))).collect()
}

/// By path, with the names that code could use. They are in small letters.
fn candidates(decisions: &Decisions, project: &Project) -> BTreeMap<String, Vec<Name>> {
    let declared: Vec<_> = project.unread.iter().map(|pattern| Glob::from(pattern.clone())).collect();
    let policy = Policy::get();
    let mut found = BTreeMap::new();
    let mut add = |path: &str, names: Vec<Name>| {
        // no key may have the checksum of a secret
        if !policy.is_secret(path) && !policy.is_never_input(path) && !declared.iter().any(|glob| glob.matches(path)) {
            found.insert(path.to_owned(), names);
        }
    };
    let text = |name: &str| {
        let end = ENDS.into_iter().find(|end| name.strip_suffix(end).is_some_and(|rest| rest.ends_with('.')))?;
        Some(Name::Text(name.to_lowercase(), end))
    };
    for folder in project.folders() {
        walk(decisions.root(), &join("", folder), &mut |entry| {
            if !entry.is_folder && SETTINGS_FILES.contains(&&*entry.name) {
                add(&entry.path, vec![Name::Settings(entry.name.clone())]);
            } else if let Some(text) = text(&entry.name).filter(|_| !entry.is_folder) {
                add(&entry.path, vec![text]);
            }
            false
        });
        for name in SETTINGS {
            walk(decisions.root(), &join(folder, name), &mut |entry| {
                if !entry.is_folder {
                    add(&entry.path, vec![Name::Settings(name.to_owned())]);
                }
                true
            });
        }
        for name in DOCUMENTATION {
            walk(decisions.root(), &join(folder, name), &mut |entry| {
                if let Some(text) = text(&entry.name).filter(|_| !entry.is_folder) {
                    let path = entry.path.strip_prefix(&join("", folder)).unwrap_or(&entry.path).trim_start_matches('/').to_lowercase();
                    let around = path.match_indices('/').map(|(end, _)| Name::Folder(path[..end].to_owned()));
                    add(&entry.path, around.chain([text]).collect());
                }
                true
            });
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use serde_json::{Value, json};
    use tt_cache_run::json;

    use super::*;
    use crate::tests::Sample;

    const FILES: [&str; 5] = ["README.md", "CHANGELOG.md", ".github/workflows/ci.yml", "a/README.md", "a/docs/x/y.md"];

    /// Of a project in another language, in the order of the state.
    const ALL: [&str; 6] = [".github/workflows/ci.yml", ".pre-commit-config.yaml", "CHANGES.rst", "README.md", "docs/a/b.rst", "docs/guide.md"];

    fn sample(project: Value) -> Sample {
        let sample = Sample::new(json!({ "all": project }));
        FILES.iter().chain(&["notes/guide.md", ".github/.env"]).for_each(|path| sample.write(path, "1"));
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
            ("env!(\"CARGO_PKG_README\")", &["README.md"]),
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
    fn a_build_reads_less_than_the_tests() {
        let sample = sample(json!({ "lang": "rust", "dir": "." }));
        sample.write("src/lib.rs", "#![doc = include_str!(\"../CHANGELOG.md\")]\nfn test() { read(\"README.md\"); walkdir::new(\".\"); }");
        sample.write("Cargo.toml", "[package]\nname = \"a\"");
        sample.write("tests/a.rs", "include_str!(\"../README.md\")");
        assert_eq!(names(&sample).len(), 3);
        let build = json(&sample.dir.path().join(".turboturbo/state/named/all.build.json"));
        assert_eq!(build.as_object().unwrap().keys().collect::<Vec<_>>(), ["CHANGELOG.md"]);
        assert_eq!((super::state("rust", "build"), super::state("js", "build")), ("named/*.build.json", "named/*.json"));
    }

    #[test]
    fn what_the_user_declared() {
        let sample = sample(json!({ "lang": "rust", "dir": "a", "inputs": ["shared/**", "a/README.md", ".github/.env"], "unread": ["a/README.md"] }));
        ["shared/x/y", "other", "shared/dist/x"].iter().for_each(|path| sample.write(path, "1"));
        let first = state(&sample);
        assert_eq!(names(&sample), ["a/README.md", "shared/x/y"], "no secrets, and nothing that Git ignores");
        assert_eq!(json(&sample.dir.path().join(".turboturbo/state/named/all.build.json")), first);
        sample.write("shared/x/y", "2");
        assert_ne!(state(&sample), first);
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
        sample.write("docs/x.md", "1");
        symlink("../README.md", sample.dir.path().join("docs/more.md")).unwrap();
        assert_eq!(names(&sample), [".github/workflows/ci.yml", "CHANGELOG.md"]);
    }

    #[test]
    fn every_language() {
        for (lang, file, code, expected) in [
            ("py", "a/x.py", "# README.md\n\"\"\"See the docs: https://x.org/docs/ \"\"\"", &[][..]),
            ("py", "a/x.py", "open('CHANGES.rst')", &["CHANGES.rst"]),
            ("py", "a/x.py", "Path('docs').rglob('*.txt')", &["docs/a/b.rst", "docs/guide.md"]),
            ("py", "a/x.py", "Path('docs/a')", &["docs/a/b.rst"]),
            ("py", "a/x.py", "glob('*.rst')", &["CHANGES.rst", "docs/a/b.rst"]),
            ("py", "a/x.py", "Path(__file__).parent.rglob('*')", &ALL),
            ("py", "a/x.py", "tmp_path.rglob('**/*'); {'**': 1}; version('x')", &[]),
            ("py", "a/x.py", "metadata('x')['description']", &["README.md"]),
            ("py", "docs/conf.py", "'README.md'", &[]),
            ("py", "a/x.py", "open('.pre-commit-config.yaml')", &[".pre-commit-config.yaml"]),
            ("js", "a/x.ts", "import text from '../README.md?raw'", &["README.md"]),
            ("js", "a/x.ts", "fs.readdirSync(process.cwd())", &ALL),
            ("js", "dist/x.js", "'README.md'", &[]),
            ("js", "package.json", "{ \"files\": [\"README.md\"], \"devDependencies\": { \"prettier\": \"3\" } }", &[]),
            ("js", "package.json", "{ \"dependencies\": { \"@docusaurus/core\": \"3\" } }", &ALL),
            ("dotnet", "a.csproj", "<PackageReadmeFile>README.md</PackageReadmeFile>", &["README.md"]),
            ("dotnet", "a.csproj", "<EmbeddedResource Include=\"**\\*\" />", &ALL),
            ("dotnet", "a.csproj", "<Compile Include=\"..\\x\\**\\*.cs\" />", &[]),
        ] {
            let sample = Sample::new(json!({ "all": { "lang": lang, "dir": ".", "outputs": { "build": ["dist/**"] } } }));
            ALL.iter().for_each(|path| sample.write(path, "1"));
            sample.write(file, code);
            assert_eq!(names(&sample), expected, "{code}");
        }
    }

    #[test]
    fn what_a_package_uses_can_read_it_too() {
        let projects = json!({ "all": { "lang": "js", "dir": "a", "closure": ["lib"] }, "lib": { "lang": "js", "dir": "lib" } });
        let sample = Sample::new(projects);
        sample.write("a/README.md", "1");
        sample.write("lib/x.js", "read('README.md')");
        assert_eq!(names(&sample), ["a/README.md"]);
    }

    #[test]
    fn the_folders_of_a_workspace() {
        let sample = sample(json!({ "lang": "rust", "dir": ".", "dirs": ["a", "b"], "sharedInputs": ["shared/**"], "unread": ["b/**"] }));
        sample.write("b/README.md", "1");
        sample.write("b/lib.rs", "");
        assert_eq!(names(&sample), [""; 0]);
        sample.write("shared/lib.rs", "\"README.md\"");
        assert_eq!(names(&sample), ["a/README.md"], "without those that the user declared");
    }

    #[test]
    fn the_generator_leaves_out_what_is_looked_up_here() {
        let folders = ["", "a"].map(str::to_owned);
        let globs: Vec<_> = patterns(&folders).map(Glob::from).collect();
        let sample = sample(json!({ "lang": "rust", "dir": ".", "dirs": [".", "a"] }));
        sample.write("lib.rs", "WalkDir::new(\".\")");
        assert_eq!(names(&sample).len(), FILES.len());
        assert!(FILES.iter().all(|path| globs.iter().any(|glob| glob.matches(path))));
        assert!(!["notes/guide.md", "docs/x.toml", "src/x.rs", "Cargo.toml", "a/b/README.md"].iter().any(|path| globs.iter().any(|glob| glob.matches(path))));
    }
}

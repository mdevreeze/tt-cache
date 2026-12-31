//! The inputs of a task as patterns for Turborepo. It resolves them outside its own root, so `$TURBO_ROOT$/../` is the checkout.

use std::{collections::BTreeSet, sync::LazyLock};

use tt_cache_plan::{
    MADE_BY_YARN,
    files::{is_below, join},
    leaves_out_unread, unread_patterns,
};
use tt_cache_stage::policy::Policy;

use crate::{
    project::{Lang, Project},
    repository::{Findings, Repository, split},
};

/// Turborepo makes one program of all patterns that a task leaves out, and that has a largest size. So a solution or a Cargo workspace gets at most this many trees, and the
/// secrets once for the whole checkout.
const MOST_TREES: usize = 64;

/// Names that hold no sources in a folder that several projects share.
const NOT_SHARED: [&str; 8] = ["node_modules", ".git", "target", "bin", "obj", ".venv", "dist", ".turbo"];

/// When the checkout itself is a project: what tt-cache and Git keep there. Yarn has more.
const OURS: [&str; 7] =
    [".turboturbo/.dncache/**", ".git/**", "**/.turbo/**", "**/node_modules/**", ".turboturbo/pkgs/*/out/**", ".turboturbo/*", ".turboturbo/state/*"];

/// The inputs of every task of a project, except what depends on the state of tt-cache.
pub fn of(project: &Project, repository: &Repository, findings: &mut Findings) -> Vec<String> {
    let outputs: Vec<_> = project.tasks.values().flat_map(|task| &task.outputs).map(String::as_str).collect();
    let excludes: Vec<_> = project.excludes.iter().map(String::as_str).collect();
    let top = |dir: &str| crate_target(project.lang, dir, repository);
    let mut inputs =
        if project.dirs.is_empty() { tree(&project.dir, &excludes, top(&project.dir), &outputs) } else { trees(&project.dirs, &excludes, top, &outputs) };
    inputs.extend(project.secret_files.iter().map(|file| without(file)));
    for shared in &project.shared_inputs {
        if let Some(folder) = shared.strip_suffix("/**") {
            // a crate can include any file, so only the folder of Cargo is left out
            let excludes: &[&str] = if project.lang == Lang::Rust { &[".git", ".turbo"] } else { &NOT_SHARED };
            inputs.extend(tree(folder, excludes, crate_target(project.lang, folder, repository), &[]));
        } else if Policy::get().is_secret(shared) {
            findings.warnings.push(format!("shared input {shared} matches the secret policy: NOT hashed (and so not part of any cache key)"));
        } else {
            inputs.push(reference(shared));
        }
    }
    inputs.extend(project.unread.iter().map(|pattern| without(pattern)));
    inputs
}

/// The files that a task leaves out, unless `tt-cache run` finds that the code can read them.
pub fn seldom_read(project: &Project, task: &str) -> impl Iterator<Item = String> {
    let folders = if leaves_out_unread(project.lang.id(), task) { project.folders() } else { &[] };
    unread_patterns(folders).map(|pattern| without(&pattern))
}

/// The sources of a project alone, for the key of another one.
pub fn sources(project: &Project) -> Vec<String> {
    let outputs: Vec<_> = project.tasks.values().flat_map(|task| &task.outputs).map(String::as_str).collect();
    let excludes: Vec<_> = project.excludes.iter().map(String::as_str).collect();
    let mut inputs = tree(&project.dir, &excludes, None, &outputs);
    inputs.extend(project.secret_files.iter().map(|file| without(file)));
    inputs
}

pub fn reference(path: &str) -> String {
    if path.is_empty() { "$TURBO_ROOT$/..".to_owned() } else { format!("$TURBO_ROOT$/../{path}") }
}

fn without(path: &str) -> String {
    format!("!{}", reference(path))
}

/// The folder that Cargo builds in, unless Git has files in it: then those are sources.
fn crate_target(lang: Lang, dir: &str, repository: &Repository) -> Option<&'static str> {
    (lang == Lang::Rust && !repository.is_tracked(&join(dir, "target"))).then_some("target")
}

/// `excludes` count at any depth, `top` only directly in the folder.
fn tree(dir: &str, excludes: &[&str], top: Option<&str>, outputs: &[&str]) -> Vec<String> {
    let base = reference(dir);
    let mut inputs = vec![format!("{base}/**")];
    inputs.extend(excludes.iter().map(|name| format!("!{base}/**/{name}/**")));
    inputs.extend(top.map(|name| format!("!{base}/{name}/**")));
    inputs.extend(without_secrets(&base));
    if dir.is_empty() {
        inputs.extend(OURS.iter().chain(&MADE_BY_YARN).map(|path| without(path)));
    }
    inputs.extend(outputs.iter().map(|path| without(path)));
    inputs
}

/// Of a project with sources in many folders.
fn trees<'a>(dirs: &[String], excludes: &[&str], top: impl Fn(&str) -> Option<&'a str>, outputs: &[&str]) -> Vec<String> {
    let trees = few_trees(dirs, MOST_TREES);
    let mut inputs = Vec::new();
    for dir in &trees {
        let base = reference(dir);
        inputs.push(format!("{base}/**"));
        inputs.extend(excludes.iter().map(|name| format!("!{base}/**/{name}/**")));
        inputs.extend(top(dir).map(|name| format!("!{base}/{name}/**")));
    }
    inputs.extend(without_secrets(&reference("")));
    if trees.contains("") {
        inputs.extend(OURS.iter().chain(&MADE_BY_YARN).map(|path| without(path)));
    }
    let is_new = |path: &&&str| !split(path).0.split('/').any(|name| excludes.contains(&name));
    inputs.extend(outputs.iter().filter(is_new).map(|path| without(path)));
    inputs
}

/// The fewest folders with all of `dirs` in them. When these are too many, the deepest ones make place for the folders around them: that only adds files.
fn few_trees(dirs: &[String], most: usize) -> BTreeSet<String> {
    let top = |dirs: BTreeSet<String>| -> BTreeSet<String> {
        let is_in_another = |dir: &str| dirs.iter().any(|other| other != dir && is_below(dir, other));
        dirs.iter().filter(|dir| !is_in_another(dir)).cloned().collect()
    };
    let depth = |dir: &str| if dir.is_empty() { 0 } else { dir.split('/').count() };
    let mut trees = top(dirs.iter().cloned().collect());
    while trees.len() > most {
        let deepest = trees.iter().map(|dir| depth(dir)).max().unwrap_or_default();
        trees = top(trees.into_iter().map(|dir| if depth(&dir) == deepest { split(&dir).0.to_owned() } else { dir }).collect());
    }
    trees
}

/// Turborepo looks at the case of letters, and the names of secrets do not depend on it. So each letter becomes a class.
fn any_case(pattern: &str) -> String {
    pattern.chars().map(|c| if c.is_alphabetic() { format!("[{}{}]", c.to_lowercase(), c.to_uppercase()) } else { c.to_string() }).collect()
}

fn without_secrets(base: &str) -> impl Iterator<Item = String> {
    static PATTERNS: LazyLock<Vec<String>> = LazyLock::new(|| {
        let policy = Policy::get();
        let names = policy.names.iter().map(|pattern| secret_name(pattern, &policy.allow));
        let ends = policy.exts.iter().map(|end| format!("*{}", any_case(end)));
        let never = policy.never_input.iter().map(|name| any_case(name));
        names.chain(ends).chain(never).chain(policy.dirs.iter().map(|dir| format!("{}/**", any_case(dir)))).collect()
    });
    PATTERNS.iter().map(move |pattern| format!("!{base}/**/{pattern}"))
}

/// `.env.*` is a secret, and `.env.example` is not.
fn secret_name(pattern: &str, allowed: &[String]) -> String {
    let start = pattern.strip_suffix('*');
    let words: Vec<_> = start.map_or_else(Vec::new, |start| allowed.iter().filter_map(|name| name.strip_prefix(start)).collect());
    match start {
        Some(start) if !words.is_empty() => format!("{{{}}}", all_but(start, &words).join(",")),
        _ => any_case(pattern),
    }
}

/// Every name that begins with `start`, except when exactly one of `words` follows. Turborepo cannot leave out part of an alternative, so this goes letter by
/// letter: for each beginning of a word, the names that go on in another way or stop there.
fn all_but(start: &str, words: &[&str]) -> Vec<String> {
    let beginnings: BTreeSet<&str> = words.iter().flat_map(|word| (0..=word.len()).filter_map(|end| word.get(..end))).collect();
    let mut patterns = Vec::new();
    for beginning in beginnings {
        let next: BTreeSet<char> = words.iter().filter_map(|word| word.strip_prefix(beginning)?.chars().next()).collect();
        let head = any_case(&format!("{start}{beginning}"));
        if next.is_empty() {
            patterns.push(format!("{head}?*"));
        } else {
            let class: String = next.iter().flat_map(|c| if c.is_alphabetic() { vec![*c, c.to_ascii_uppercase()] } else { vec![*c] }).collect();
            patterns.push(format!("{head}[!{class}]*"));
        }
        if !beginning.is_empty() && !words.contains(&beginning) {
            patterns.push(head);
        }
    }
    patterns
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Sample;

    #[test]
    fn secrets_in_any_case() {
        assert_eq!(any_case(".pem"), ".[pP][eE][mM]");
        assert_eq!(secret_name(".netrc", &[]), any_case(".netrc"));
        // `.e.ab` stays an input. `.e.x`, `.e.a`, `.e.ax` and `.e.abc` do not
        let patterns = all_but(".e.", &["ab"]);
        assert_eq!(patterns, [".[eE].[!aA]*", ".[eE].[aA][!bB]*", ".[eE].[aA]", ".[eE].[aA][bB]?*"]);
    }

    #[test]
    fn trees_of_a_solution() {
        let trees =
            |dirs: &[&str], most| few_trees(&dirs.iter().map(|dir| (*dir).to_owned()).collect::<Vec<_>>(), most).into_iter().collect::<Vec<_>>();
        assert_eq!(trees(&["src/a", "src/a/b", "src/ab", "test"], 9), ["src/a", "src/ab", "test"]);
        assert_eq!(trees(&["src/a/x", "src/a/y", "src/b", "test"], 3), ["src/a", "src/b", "test"]);
        assert_eq!(trees(&["src/a/x", "src/a/y", "src/b", "test"], 2), ["src", "test"]);
        assert_eq!(trees(&["a", "b"], 1), [""]);
        assert_eq!(trees(&["", "b"], 9), [""]);
        let inputs = super::trees(&["src/a".to_owned()], &["bin"], |_| None, &["src/a/bin/x/**", "out/**"]);
        assert!(inputs.contains(&"!$TURBO_ROOT$/../out/**".to_owned()) && !inputs.iter().any(|input| input.contains("bin/x")));
    }

    #[test]
    fn a_folder_that_others_share() {
        let sample = Sample::new(&[("a", "")]);
        let mut project = Project::new(Lang::JavaScript, "p", "p", "p", "p");
        project.shared_inputs = vec!["libs/x/**".to_owned(), ".env".to_owned(), "a".to_owned()];
        let mut findings = Findings::default();
        let inputs = of(&project, &sample.repository(), &mut findings);
        for end in
            ["", "/**/dist/**", "/**/target/**", "/**/*.[pP][eE][mM]", "/**/.[aA][wW][sS]/**", "/**/[nN][uU][gG][eE][tT].[cC][oO][nN][fF][iI][gG]"]
        {
            let expected = if end.is_empty() { "$TURBO_ROOT$/../libs/x/**".to_owned() } else { format!("!$TURBO_ROOT$/../libs/x{end}") };
            assert!(inputs.contains(&expected), "{expected}");
        }
        assert!(!inputs.contains(&"!$TURBO_ROOT$/../libs/x/**/.[eE][nN][vV].*".to_owned()), "`.env.example` is an input");
        assert!(inputs.contains(&"$TURBO_ROOT$/../a".to_owned()) && !inputs.iter().any(|input| input.ends_with("../.env")));
        assert_eq!(findings.warnings.len(), 1);
    }

    #[test]
    fn many_projects_in_a_solution() {
        let in_groups: Vec<_> = (0..300).map(|at| format!("src/Group{:02}/Mod{at:04}", at % 12)).collect();
        let alone: Vec<_> = (0..1000).map(|at| format!("Mod{at:04}")).collect();
        for (dirs, trees) in [(in_groups, 12), (alone, 1)] {
            let inputs = super::trees(&dirs, &["bin", "obj"], |_| None, &["artifacts/x/**"]);
            let (without, with): (Vec<_>, Vec<_>) = inputs.iter().partition(|input| input.starts_with('!'));
            assert_eq!(with.len(), trees);
            assert!(without.len() < 400, "Turborepo has a limit for these");
            let is_in = |dir: &String| with.iter().any(|tree| format!("{}/", reference(dir)).starts_with(tree.trim_end_matches("**")));
            assert!(dirs.iter().all(is_in));
            assert!(inputs.contains(&"!$TURBO_ROOT$/../artifacts/x/**".to_owned()));
            assert_eq!(inputs.contains(&"!$TURBO_ROOT$/../.git/**".to_owned()), trees == 1);
        }
    }
}

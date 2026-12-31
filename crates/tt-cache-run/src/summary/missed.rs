//! The files that tasks opened and that no key has, with what the user can do about it.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

use crate::folder::{Folder, json};

const SHOWN: usize = 5;

pub fn lines(folder: &Folder) -> Vec<String> {
    let (found, manifest) = (json(&folder.state().join("missed.json")), folder.manifest());
    let (mut lines, mut to_declare, mut is_unclear) = (Vec::new(), BTreeMap::<_, BTreeSet<_>>::new(), false);
    for one in found["missed"].as_array().into_iter().flatten() {
        let (tasks, files) = (texts(&one["tasks"]), texts(&one["files"]));
        let more = if files.len() > SHOWN { format!(" and {} more", files.len() - SHOWN) } else { String::new() };
        lines.push(format!("  NOT IN THE KEY: {} opened {}{more}", tasks.join(" or "), files[..files.len().min(SHOWN)].join(", ")));
        let names: BTreeSet<_> = tasks.iter().filter_map(|task| name(&manifest["projects"], task)).collect();
        match names.first() {
            Some(name) if names.len() == 1 => to_declare.entry(*name).or_default().extend(files),
            _ => is_unclear = true,
        }
    }
    if !lines.is_empty() {
        lines.push(
            "       A change in such a file can give an old result from the cache. Declare it in turboturbo.toml, with `unread` instead of `inputs` if it does \
             not matter:"
                .to_owned(),
        );
    }
    for ((name, folder), files) in to_declare {
        let files: Vec<_> = patterns(&files).iter().map(|path| relative(folder, path)).collect();
        lines.extend(["[[override]]".to_owned(), format!("project = {name:?}"), format!("inputs = {files:?}")].map(|line| format!("       {line}")));
    }
    if is_unclear {
        lines.push(
            "       Tasks with `or` ran at the same time. To see which one it was: TT_CACHE_WATCH=1 tt-cache run <tasks> --force --concurrency=1"
                .to_owned(),
        );
    }
    let incomplete = found["incomplete"].as_object().into_iter().flatten();
    lines.extend(incomplete.map(|(task, why)| format!("  {task} may have opened more files that no key has: {}", why.as_str().unwrap_or_default())));
    lines
}

fn texts(value: &Value) -> Vec<&str> {
    value.as_array().into_iter().flatten().filter_map(|text| text.as_str()).collect()
}

/// How `turboturbo.toml` names the project of a task, and its folder.
fn name<'a>(projects: &'a Value, task: &str) -> Option<(&'a str, &'a str)> {
    let project = &projects[task.split_once('#')?.0];
    let folder = project["dir"].as_str()?;
    Some((project["file"].as_str().unwrap_or(folder), folder))
}

/// The path as seen from a folder. Both start at the checkout.
fn relative(folder: &str, path: &str) -> String {
    let mut from: Vec<_> = folder.split('/').filter(|name| !matches!(*name, "" | ".")).collect();
    let mut to: Vec<_> = path.split('/').collect();
    let same = from.iter().zip(&to).take_while(|(from, to)| from == to).count();
    from.drain(..same);
    to.drain(..same);
    from.iter().map(|_| "..").chain(to).collect::<Vec<_>>().join("/")
}

/// The files, or the folders that they are in when these are many.
fn patterns(files: &BTreeSet<&str>) -> Vec<String> {
    let deepest = files.iter().map(|file| file.matches('/').count()).max().unwrap_or_default();
    let mut patterns: BTreeSet<String> = files.iter().map(|file| (*file).to_owned()).collect();
    for depth in (1..=deepest).rev() {
        if patterns.len() <= SHOWN {
            break;
        }
        let short =
            |file: &&str| file.match_indices('/').nth(depth - 1).map_or_else(|| (*file).to_owned(), |(end, _)| format!("{}/**", &file[..end]));
        patterns = files.iter().map(short).collect();
    }
    patterns.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;

    #[test]
    fn what_to_declare() {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        assert!(lines(&folder).is_empty());
        fs::create_dir_all(folder.state()).unwrap();
        let projects = json!({ "rust-a": { "dir": "a" }, "dotnet-b": { "dir": ".", "file": "b.csproj" } });
        fs::write(folder.path().join("manifest.json"), json!({ "projects": projects }).to_string()).unwrap();
        let missed = json!([
            { "tasks": ["rust-a#build"], "files": ["x/y.txt"] },
            { "tasks": ["rust-a#build", "rust-a#test"], "files": ["x/z.txt"] },
            { "tasks": ["dotnet-b#build", "rust-a#test"], "files": ["1", "2", "3", "4", "5", "6"] },
        ]);
        let write = |found: Value| fs::write(folder.state().join("missed.json"), found.to_string()).unwrap();
        write(json!({ "missed": missed, "incomplete": { "rust-a#build": "why" } }));
        let found = lines(&folder);
        assert_eq!(found[0], "  NOT IN THE KEY: rust-a#build opened x/y.txt");
        assert_eq!(found[1], "  NOT IN THE KEY: rust-a#build or rust-a#test opened x/z.txt");
        assert_eq!(found[2], "  NOT IN THE KEY: dotnet-b#build or rust-a#test opened 1, 2, 3, 4, 5 and 1 more");
        assert_eq!(found[4..7], ["       [[override]]", r#"       project = "a""#, r#"       inputs = ["../x/y.txt", "../x/z.txt"]"#]);
        assert!(found[7].contains("--concurrency=1") && found[8].ends_with("no key has: why") && found.len() == 9);
        assert_eq!(name(&projects, "dotnet-b#build"), Some(("b.csproj", ".")));
        assert_eq!(relative("a/b", "a/c/d"), "../c/d");
        assert_eq!(relative(".", "a/c"), "a/c");
        write(json!({ "missed": [], "incomplete": {} }));
        assert!(lines(&folder).is_empty());
    }

    #[test]
    fn many_files() {
        let patterns = |files: &[&str]| patterns(&files.iter().copied().collect());
        assert_eq!(patterns(&["a/1", "b"]), ["a/1", "b"]);
        assert_eq!(patterns(&["a/b/1", "a/b/2", "a/b/3", "a/c/4", "a/5", "d"]), ["a/5", "a/b/**", "a/c/**", "d"]);
        assert_eq!(patterns(&["a/1", "a/2", "a/3", "b/4", "b/5", "b/6"]), ["a/**", "b/**"]);
        assert_eq!(patterns(&["1", "2", "3", "4", "5", "6"]).len(), 6);
    }
}

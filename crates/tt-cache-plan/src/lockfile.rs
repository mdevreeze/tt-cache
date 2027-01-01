//! The part of `pnpm-lock.yaml` that a package can reach, so that an update for one package leaves the keys of the others alone.
//!
//! This reads the layout that pnpm writes, line by line. Whenever something looks different, the whole lockfile goes into the key.

use std::collections::{BTreeMap, BTreeSet};

use crate::files::join;

type Blocks<'a> = BTreeMap<&'a str, Vec<&'a str>>;

const GROUPS: [&str; 4] = ["dependencies", "devDependencies", "optionalDependencies", "configDependencies"];

/// A lockfile that is read once, for the parts of many packages.
pub struct Lockfile<'a> {
    text: &'a str,
    /// `None` when the layout is not the one that is known.
    documents: Option<Vec<Document<'a>>>,
}

impl<'a> Lockfile<'a> {
    pub fn parse(text: &'a str) -> Self {
        let documents = documents(text).and_then(|all| all.iter().map(|lines| Document::parse(lines)).collect());
        Self { text, documents }
    }

    /// `folders` has the package and those of the workspace that it needs.
    pub fn part_for(&self, folders: &BTreeSet<&str>) -> String {
        self.slice(folders).unwrap_or_else(|| self.text.to_owned())
    }

    fn slice(&self, folders: &BTreeSet<&str>) -> Option<String> {
        let (mut parts, mut found) = (Vec::new(), BTreeSet::new());
        // pnpm 10 can write a document with its own tools before the real one
        for document in self.documents.as_ref()? {
            let (part, importers) = document.slice(folders)?;
            parts.push(part);
            found.extend(importers);
        }
        let has_all = folders.iter().all(|folder| found.contains(*folder));
        (has_all && !parts.is_empty()).then(|| parts.join("---\n"))
    }
}

/// For each folder of the workspace the packages that it got from a registry, and not from another folder. A package of the workspace can have the same name:
/// then the lockfile alone says which one is used. `None` when the layout is not the one that is known.
pub fn from_registry(lockfile: &str) -> Option<BTreeMap<String, BTreeSet<String>>> {
    let mut found = BTreeMap::<_, BTreeSet<_>>::new();
    for document in documents(lockfile)? {
        for (folder, lines) in Document::parse(&document)?.importers {
            let versions = dependencies_of_importer(&lines)?;
            let is_from_registry = |version: &str| !["link:", "file:", "workspace:", "catalog:"].iter().any(|start| version.starts_with(start));
            let names = versions.into_iter().filter(|(_, version)| is_from_registry(version)).map(|(name, _)| name.to_owned());
            found.entry(folder.to_owned()).or_default().extend(names);
        }
    }
    Some(found)
}

fn documents(lockfile: &str) -> Option<Vec<Vec<&str>>> {
    let mut documents = vec![Vec::new()];
    for line in lockfile.lines() {
        let after = line.strip_prefix("---");
        if after.is_some_and(|rest| rest.trim().is_empty() || rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#')) {
            documents.push(Vec::new());
        } else if after.is_some() || line.starts_with(['%', '\t']) || line.starts_with("...") {
            return None;
        } else {
            documents.last_mut()?.push(line);
        }
    }
    documents.retain(|lines| lines.iter().any(|line| !line.trim().is_empty()));
    Some(documents)
}

struct Document<'a> {
    /// Settings that count for every package.
    head: Vec<&'a str>,
    /// The packages of the workspace, by folder.
    importers: Blocks<'a>,
    packages: Blocks<'a>,
    /// The packages again, with what each of them got for its dependencies.
    snapshots: Blocks<'a>,
}

impl<'a> Document<'a> {
    fn parse(lines: &[&'a str]) -> Option<Self> {
        let (mut head, mut sections) = (Vec::new(), BTreeMap::<&str, Blocks>::new());
        // the section and the key where a line belongs
        let (mut section, mut key) = (None, None);
        for line in lines {
            if !line.is_empty() && !line.starts_with([' ', '#']) {
                let name = line.split(':').next()?;
                key = None;
                section = ["importers", "packages", "snapshots"].into_iter().find(|section| *section == name);
                match section {
                    Some(name) if sections.insert(name, Blocks::new()).is_some() => return None,
                    Some(_) => {}
                    None => head.push(*line),
                }
                continue;
            }
            let Some(blocks) = section.and_then(|section| sections.get_mut(section)) else {
                if !line.trim().is_empty() {
                    head.push(line);
                }
                continue;
            };
            if line.trim().is_empty() {
                continue;
            }
            if let Some(next) = key_of(line) {
                if blocks.insert(next, vec![line]).is_some() {
                    return None;
                }
                key = Some(next);
            } else {
                blocks.get_mut(key?)?.push(line);
            }
        }
        // before version 9 there were no snapshots
        let snapshots = sections.remove("snapshots").filter(|snapshots| !snapshots.is_empty())?;
        Some(Self { head, importers: sections.remove("importers")?, packages: sections.remove("packages").unwrap_or_default(), snapshots })
    }

    fn slice(&self, folders: &BTreeSet<&str>) -> Option<(String, BTreeSet<String>)> {
        // the tools of the root run in every package
        let mut open: Vec<_> =
            folders.iter().chain(&["."]).filter(|folder| self.importers.contains_key(*folder)).map(|&folder| folder.to_owned()).collect();
        let (mut importers, mut needed) = (BTreeSet::new(), Vec::new());
        while let Some(folder) = open.pop() {
            if !importers.insert(folder.clone()) {
                continue;
            }
            for (name, version) in dependencies_of_importer(&self.importers[&*folder])? {
                if let Some(link) = version.strip_prefix("link:") {
                    let linked = Some(join(&folder, link)).filter(|linked| !linked.is_empty()).unwrap_or_else(|| ".".to_owned());
                    if !self.importers.contains_key(&*linked) {
                        return None;
                    }
                    open.push(linked);
                } else if ["file:", "workspace:", "catalog:"].iter().any(|start| version.starts_with(start)) {
                    return None;
                } else {
                    needed.push(id(name, version));
                }
            }
        }
        let mut reached = BTreeSet::new();
        while let Some(mut package) = needed.pop() {
            // `1.0.0+sha512-...` for the tools of pnpm itself
            if !self.snapshots.contains_key(&*package)
                && let Some((plain, _)) = package.split_once('+').filter(|(plain, _)| self.snapshots.contains_key(plain))
            {
                package = plain.to_owned();
            }
            if reached.contains(&package) {
                continue;
            }
            let snapshot = self.snapshots.get(&*package).filter(|_| self.packages.contains_key(without_peers(&package)))?;
            for (name, version) in dependencies_of_snapshot(snapshot) {
                if version.starts_with("link:") || version.starts_with("file:") {
                    return None;
                }
                needed.push(id(name, version));
            }
            reached.insert(package);
        }

        let mut lines = self.head.clone();
        lines.push("importers:");
        lines.extend(importers.iter().flat_map(|folder| &self.importers[&**folder]));
        lines.push("packages:");
        lines.extend(reached.iter().flat_map(|package| &self.packages[without_peers(package)]));
        lines.push("snapshots:");
        lines.extend(reached.iter().flat_map(|package| &self.snapshots[&**package]));
        Some((lines.join("\n") + "\n", importers))
    }
}

/// `react-dom@18.3.1(react@18.3.1)` is one of the snapshots of `react-dom@18.3.1`.
fn without_peers(package: &str) -> &str {
    package.split('(').next().unwrap_or_default()
}

/// The key of a block, on a line with two spaces before it.
fn key_of(line: &str) -> Option<&str> {
    let text = line.strip_prefix("  ").filter(|text| !text.starts_with(' '))?;
    if let Some(quote) = text.chars().next().filter(|c| matches!(c, '\'' | '"')) {
        let (key, rest) = text[1..].split_once(quote)?;
        return (!key.is_empty() && rest.starts_with(':')).then_some(key);
    }
    let (key, _) = text.split_once(':')?;
    (!key.is_empty() && !key.contains(char::is_whitespace)).then_some(key)
}

/// Name and version, or `None` when a line is not understood.
fn dependencies_of_importer<'a>(lines: &[&'a str]) -> Option<Vec<(&'a str, &'a str)>> {
    let (mut found, mut group, mut name) = (Vec::new(), "", None);
    for line in &lines[1..] {
        let text = line.trim();
        let is_config = group == "configDependencies";
        match line.len() - line.trim_start_matches(' ').len() {
            4 => (group, name) = (text.strip_suffix(':').unwrap_or_default(), None),
            6 if GROUPS.contains(&group) => match (text.strip_suffix(':'), text.split_once(": ")) {
                (Some(next), _) => name = Some(unquoted(next)),
                (None, Some((next, version))) if is_config => {
                    found.push((unquoted(next), unquoted(version)));
                    name = None;
                }
                _ => return None,
            },
            8 if name.is_some() && text.starts_with("version:") => found.push((name?, unquoted(&text["version:".len()..]))),
            8 if is_config && !text.starts_with("specifier:") && !text.starts_with('#') => return None,
            deep if deep > 8 && is_config => return None,
            _ => {}
        }
    }
    Some(found)
}

fn dependencies_of_snapshot<'a>(lines: &[&'a str]) -> Vec<(&'a str, &'a str)> {
    let (mut found, mut is_dependency) = (Vec::new(), false);
    for line in &lines[1..] {
        let text = line.trim();
        match line.len() - line.trim_start_matches(' ').len() {
            4 => is_dependency = matches!(text, "dependencies:" | "optionalDependencies:"),
            6 if is_dependency => found.extend(text.split_once(": ").map(|(name, version)| (unquoted(name), unquoted(version)))),
            _ => {}
        }
    }
    found
}

/// The key of a package. An alias has the real name in its version.
fn id(name: &str, version: &str) -> String {
    if version.contains('@') && !version.starts_with(|c: char| c.is_ascii_digit()) { version.to_owned() } else { format!("{name}@{version}") }
}

fn unquoted(text: &str) -> &str {
    let text = text.trim();
    ['\'', '"'].into_iter().find_map(|quote| text.strip_prefix(quote)?.strip_suffix(quote)).unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part_for(lockfile: &str, folders: &BTreeSet<&str>) -> String {
        Lockfile::parse(lockfile).part_for(folders)
    }

    const MAIN: &str = "lockfileVersion: '9.0'

settings:
  autoInstallPeers: true

importers:

  .:
    devDependencies:
      left:
        specifier: ^1.0.0
        version: 1.0.0

  pkgs/a:
    dependencies:
      '@s/b':
        specifier: workspace:*
        version: link:../b

  pkgs/b:
    dependencies:
      alias:
        specifier: npm:other@2
        version: other@2.0.0(dep@1.0.0)

  pkgs/c:
    dependencies:
      unrelated:
        specifier: ^3.0.0
        version: 3.0.0

packages:

  '@s/deep@1.0.0':
    resolution: {integrity: sha512-deep}

  dep@1.0.0:
    resolution: {integrity: sha512-dep}

  left@1.0.0:
    resolution: {integrity: sha512-lll}

  other@2.0.0:
    resolution: {integrity: sha512-ooo}

  unrelated@3.0.0:
    resolution: {integrity: sha512-uuu}

snapshots:

  '@s/deep@1.0.0': {}

  dep@1.0.0:
    optionalDependencies:
      '@s/deep': 1.0.0

  left@1.0.0: {}

  other@2.0.0(dep@1.0.0):
    dependencies:
      dep: 1.0.0

  unrelated@3.0.0: {}
";
    const TOOLS: &str = "lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      cfg:
        specifier: 1.0.0
        version: 1.0.0+sha512-ccc

packages:

  cfg@1.0.0:
    resolution: {integrity: sha512-ccc}

snapshots:

  cfg@1.0.0: {}
";

    fn part(lockfile: &str) -> String {
        part_for(lockfile, &["pkgs/a"].into())
    }

    #[test]
    fn what_a_package_reaches() {
        let found = part(MAIN);
        for reached in ["autoInstallPeers", "  .:", "pkgs/a:", "pkgs/b:", "sha512-lll", "sha512-ooo", "sha512-dep", "sha512-deep"] {
            assert!(found.contains(reached), "{reached}");
        }
        assert!(!found.contains("unrelated") && !found.contains("pkgs/c"));
        assert_eq!(part(&MAIN.replace("sha512-uuu", "sha512-new")), found);
        assert_ne!(part(&MAIN.replace("sha512-deep", "sha512-new")), found);
        assert!(part_for(MAIN, &["pkgs/c"].into()).contains("sha512-uuu"));
        assert_eq!(part(&found), found);
    }

    #[test]
    fn where_packages_come_from() {
        let found = from_registry(&format!("{TOOLS}---\n{MAIN}")).unwrap();
        let names = |folder: &str| found[folder].iter().map(String::as_str).collect::<Vec<_>>();
        assert_eq!([".", "pkgs/a", "pkgs/b", "pkgs/c"].map(names), [vec!["cfg", "left"], vec![], vec!["alias"], vec!["unrelated"]]);
        assert_eq!(from_registry("lockfileVersion: '9.0'\n"), None);
    }

    #[test]
    fn documents_stay_apart() {
        for separator in ["---\n", "--- # tools\n", "---   #c\n"] {
            let lockfile = format!("{TOOLS}{separator}{MAIN}");
            let found = part(&lockfile);
            assert_eq!(found.matches("\n---\n").count(), 1);
            assert!(found.contains("sha512-ccc") && found.contains("sha512-lll") && !found.contains("unrelated"), "{found}");
            assert_ne!(part(&lockfile.replace("sha512-ccc", "sha512-new")), found);
        }
        assert_eq!(part(&format!("---\n{MAIN}")), part(MAIN));
    }

    #[test]
    fn the_whole_lockfile_when_in_doubt() {
        let both = format!("{TOOLS}---\n{MAIN}");
        for lockfile in [
            "lockfileVersion: '9.0'\n".to_owned(),
            MAIN.replace("link:../b", "link:../missing"),
            MAIN.replace("version: 1.0.0", "version: file:../x"),
            MAIN.replace("  dep@1.0.0:\n    optional", "  gone@1.0.0:\n    optional"),
            MAIN.replace("snapshots:", "others:"),
            both.replace("  cfg@1.0.0: {}\n", ""),
            both.replace("        specifier: 1.0.0\n", "        unknown: 1.0.0\n"),
            format!("{MAIN}importers:\n\n  .: {{}}\n"),
            format!("{MAIN}\n  left@1.0.0: {{}}\n"),
            format!("{TOOLS}--- !tag\n{MAIN}"),
            format!("{TOOLS}...\n{MAIN}"),
            format!("%YAML 1.2\n---\n{MAIN}"),
        ] {
            assert_eq!(part(&lockfile), lockfile);
        }
        assert_eq!(part_for(&both, &["pkgs/zzz"].into()), both);
    }
}

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde_json::{Value, json};

use super::{first, ranked};
use crate::folder::files;

/// What happened to one project of a solution build.
#[derive(Default)]
struct Project {
    /// `hit`, `miss`, `uncached` or `uptodate`, and the detail with it.
    result: Option<(String, String)>,
    compiled: usize,
    saved: usize,
    /// Why its entry works in this folder only.
    path_bound: Option<String>,
}

#[derive(Default)]
struct Events {
    projects: BTreeMap<String, Project>,
    problems: Vec<String>,
}

impl Events {
    /// A line is `project <tab> event <tab> detail`. Every build process writes a file of its own.
    fn read(folder: &Path) -> Self {
        let mut events = Self::default();
        for file in files(folder, ".log") {
            let text = fs::read(file).unwrap_or_default();
            for line in String::from_utf8_lossy(&text).lines() {
                let mut parts = line.split('\t');
                if let (Some(project), Some(event)) = (parts.next(), parts.next()) {
                    events.add(project, event, parts.next().unwrap_or(""));
                }
            }
        }
        events
    }

    fn add(&mut self, name: &str, event: &str, detail: &str) {
        let problem = format!("{event} {detail}").trim().to_owned();
        if matches!(name, "flush" | "native") {
            self.problems.push(problem); // no project
            return;
        }
        let project = self.projects.entry(name.to_owned()).or_default();
        match event {
            "hit" | "miss" | "uncached" | "uptodate" => project.result = Some((event.to_owned(), detail.to_owned())),
            "compiled" => project.compiled += 1,
            "compiled-after-hit" => {
                project.compiled += 1;
                self.problems.push(format!("{name}: compiled after a hit"));
            }
            "saved" => project.saved += 1,
            "path-bound" => project.path_bound = Some(detail.to_owned()).filter(|why| !why.is_empty()),
            "remote-error" | "invalid" | "save-error" => self.problems.push(problem),
            _ => {}
        }
    }

    fn results<'a>(&'a self, wanted: &'a str) -> impl Iterator<Item = &'a str> {
        self.projects.values().filter_map(|p| p.result.as_ref()).filter(move |(result, _)| result == wanted).map(|(_, detail)| detail.as_str())
    }
}

/// The compile cache of the .NET solution builds in this run. Nothing when there was none.
pub fn lines(folder: &Path) -> Vec<String> {
    let events = Events::read(&folder.join("events"));
    if events.projects.is_empty() {
        return Vec::new();
    }
    let count = |result: &str| events.results(result).count();
    let some = |n: usize, text: String| if n > 0 { text } else { String::new() };
    let from_remote = events.results("hit").filter(|from| *from == "remote").count();
    let up_to_date = count("uptodate");
    let saved: usize = events.projects.values().map(|p| p.saved).sum();
    let waiting = fs::read_dir(folder.join("spool")).is_ok_and(|mut entries| entries.next().is_some());
    let kept = match (waiting, saved) {
        (true, _) => " (kept locally; only a trusted CI writer uploads)",
        (false, 0) => "",
        (false, _) => " (local only)",
    };
    let mut lines = vec![format!(
        "  dotnet compile cache: {} project builds: {} hit{} / {} miss / {} uncached{}; {} compiled; {saved} new {}{kept}",
        events.projects.len(),
        count("hit"),
        some(from_remote, format!(" ({from_remote} from remote)")),
        count("miss"),
        count("uncached"),
        some(up_to_date, format!(" / {up_to_date} up to date (skipped by MSBuild)")),
        events.projects.values().map(|p| p.compiled).sum::<usize>(),
        if saved == 1 { "entry" } else { "entries" },
    )];

    let uncached = tally(events.results("uncached").map(without_message));
    if !uncached.is_empty() {
        lines.push(format!("    uncached: {}", reasons(&uncached, usize::MAX)));
    }
    let bound = tally(events.projects.values().filter_map(|p| p.path_bound.as_deref()));
    if !bound.is_empty() {
        lines.push(format!("    reusable only at this checkout path: {}: {}", bound.values().sum::<usize>(), reasons(&bound, 6)));
    }
    if !events.problems.is_empty() {
        let different: BTreeSet<_> = events.problems.iter().collect();
        lines.push(format!("    problems ({}, the builds compiled instead): {}", events.problems.len(), first(different, 4, "; ", " ...")));
    }
    lines
}

/// The same numbers for a program, such as our tests.
pub fn counts(folder: &Path) -> Value {
    let events = Events::read(&folder.join("events"));
    let sum = |of: fn(&Project) -> usize| events.projects.values().map(of).sum::<usize>();
    let bound = tally(events.projects.values().filter_map(|p| p.path_bound.as_deref()));
    json!({
        "nodes": events.projects.len(),
        "hits": events.results("hit").count(),
        "remote_hits": events.results("hit").filter(|from| *from == "remote").count(),
        "misses": events.results("miss").count(),
        "uncached": events.results("uncached").count(),
        "uptodate": events.results("uptodate").count(),
        "compiles": sum(|p| p.compiled),
        "saved": sum(|p| p.saved),
        "reasons": tally(events.results("uncached").map(without_message)),
        "path_bound": bound.values().sum::<usize>(),
        "path_reasons": bound,
        "errors": events.problems,
        "queued": fs::read_dir(folder.join("spool")).map_or(0, Iterator::count),
    })
}

/// `cache error: IOException: <a message with paths>` is one reason, not one per path.
fn without_message(reason: &str) -> &str {
    let Some(error) = reason.strip_prefix("cache error: ") else { return reason };
    let name = error.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(error.len());
    &reason[..reason.len() - error.len() + name]
}

fn tally<'a>(reasons: impl Iterator<Item = &'a str>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    reasons.for_each(|reason| *counts.entry(reason.to_owned()).or_default() += 1);
    counts
}

fn reasons(counts: &BTreeMap<String, usize>, most: usize) -> String {
    first(ranked(counts).into_iter().map(|(reason, n)| format!("{reason} ({n})")), most, "; ", " ...")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines_of(files: &[&str], spool: bool) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("events")).unwrap();
        for (i, text) in files.iter().enumerate() {
            fs::write(dir.path().join(format!("events/{i}.log")), text).unwrap();
        }
        if spool {
            fs::create_dir(dir.path().join("spool")).unwrap();
            fs::write(dir.path().join("spool/key"), "c\n").unwrap();
        }
        lines(dir.path())
    }

    #[test]
    fn counts_over_all_build_processes() {
        let first = "a|net9.0|\thit\tlocal\nb|net9.0|\thit\tremote\nc|net9.0|\tmiss\tk\nc|net9.0|\tcompiled\nc|net9.0|\tsaved\tk\ng|x|\tuptodate\n";
        let second = "d|x|\tuncached\tlanguage F#\nd|x|\tcompiled\ne|x|\tuncached\tlanguage F#\nh|x|\tuncached\tcache error: IOException: /tmp/x\n\
                      f|x|\tremote-error\thttp 503\nf|x|\tpath-bound\tRazor files\nf|x|\tmiss\tz\nf|x|\tcompiled-after-hit\nnative\tnative-error\tno library\n";
        let expected = [
            "  dotnet compile cache: 8 project builds: 2 hit (1 from remote) / 2 miss / 3 uncached / 1 up to date (skipped by MSBuild); 3 compiled; \
             1 new entry (kept locally; only a trusted CI writer uploads)",
            "    uncached: language F# (2); cache error: IOException (1)",
            "    reusable only at this checkout path: 1: Razor files (1)",
            "    problems (3, the builds compiled instead): f|x|: compiled after a hit; native-error no library; remote-error http 503",
        ];
        assert_eq!(lines_of(&[first, second], true), expected);
    }

    #[test]
    fn entries_that_nobody_uploads() {
        let lines = lines_of(&["a\tmiss\na\tcompiled\na\tsaved\nb\tsaved\n"], false);
        assert!(lines[0].ends_with("1 compiled; 2 new entries (local only)"), "{lines:?}");
    }

    #[test]
    fn nothing_without_a_solution_build() {
        assert!(lines_of(&[], false).is_empty());
        assert!(lines_of(&["garbage\n"], false).is_empty());
    }
}

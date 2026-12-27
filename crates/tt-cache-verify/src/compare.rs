use std::collections::BTreeSet;

use regex::Regex;
use tt_cache_plan::Manifest;
use tt_cache_stage::{Glob, policy::Policy};

use crate::sample::{Outputs, Task};

const SHOWN: usize = 10;

/// A task, with its outputs from the cache and those of the build without it. `None` when there were none.
pub struct Pair {
    pub task: Task,
    pub cached: Option<Outputs>,
    pub rebuilt: Option<Outputs>,
    /// The first ones really came from the cache.
    pub is_hit: bool,
}

/// What nobody can build twice with the same bytes, such as a file with the time of the build. Somebody has looked at each kind.
pub struct Noise(Vec<(Regex, &'static str)>);

impl Noise {
    pub fn known() -> Self {
        let rules = Policy::get().verify_noise.iter();
        Self(rules.map(|rule| (Regex::new(&format!(r"\A(?:{})\z", rule.pattern)).expect("a test reads it"), rule.reason.as_str())).collect())
    }

    /// Why this file may differ. It has to be directly in one of `folders`, which the task declared as outputs.
    fn reason(&self, path: &str, folders: &BTreeSet<&str>) -> Option<&'static str> {
        let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
        self.0.iter().find(|(pattern, _)| folders.contains(folder) && pattern.is_match(path)).map(|(_, reason)| *reason)
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct Verdict {
    /// Lines for the user.
    pub report: Vec<String>,
    pub mismatches: usize,
    pub verified_hits: usize,
    /// Equal, but the cache had nothing to compare with.
    pub misses: usize,
    pub noise: usize,
}

pub fn compare(pairs: &[Pair], manifest: &Manifest, noise: &Noise) -> Verdict {
    let (mut verdict, mut quiet) = (Verdict::default(), Vec::new());
    for Pair { task, cached, rebuilt, is_hit } in pairs {
        let (Some(cached), Some(rebuilt)) = (cached, rebuilt) else {
            let place = if cached.is_none() { "checkout" } else { "rebuild" };
            verdict.report.push(format!("  ?    {task}: no captured outputs ({place})"));
            verdict.mismatches += 1;
            continue;
        };
        let globs = manifest.projects.get(&task.project).and_then(|project| project.outputs.get(&task.name));
        let folders = globs.into_iter().flatten().filter_map(|glob| glob.strip_suffix("/**"));
        let folders = folders.filter(|folder| !Glob::from((*folder).to_owned()).is_wild).collect();
        let (mut differences, mut quiet_here) = (Vec::new(), 0);
        for path in cached.keys().chain(rebuilt.keys()).collect::<BTreeSet<_>>() {
            let what = match (cached.get(path), rebuilt.get(path)) {
                (cached, rebuilt) if cached == rebuilt => continue,
                (Some(cached), Some(rebuilt)) => {
                    if let Some(reason) = noise.reason(path, &folders) {
                        quiet.push(format!("  noise {task}: {path}: {reason}"));
                        quiet_here += 1;
                        continue;
                    }
                    format!("{} (cached) != {} (rebuilt)", short(cached), short(rebuilt))
                }
                (Some(_), None) => "only in the cached result".to_owned(),
                (None, _) => "only in the rebuild".to_owned(),
            };
            differences.push(format!("           {path}: {what}"));
        }
        let same = cached.len() - quiet_here;
        if !differences.is_empty() {
            verdict.mismatches += 1;
            let count = differences.len();
            verdict.report.push(format!("  MISMATCH {task}: {count} file(s) differ from a from-scratch build - undeclared input suspected:"));
            differences.truncate(SHOWN);
            verdict.report.extend(differences);
        } else if *is_hit {
            verdict.verified_hits += 1;
            verdict.report.push(format!(
                "  ok   {task}: {same} file(s) identical, {quiet_here} known-noise file(s) present on both sides (cache hit verified against a \
                 from-scratch build)"
            ));
        } else {
            verdict.misses += 1;
            verdict.report.push(format!(
                "  fresh {task}: {same} file(s) identical, {quiet_here} known-noise, but the baseline was a cache MISS: fresh-vs-fresh only, the cache \
                 was not verified"
            ));
        }
    }
    verdict.noise = quiet.len();
    if !quiet.is_empty() {
        let count = quiet.len();
        verdict.report.push(format!(
            "tt-cache verify: {count} known-noise file(s) differ and were not byte-compared (policy.json verify_noise; present on both sides):"
        ));
        verdict.report.extend(quiet);
    }
    verdict
}

fn short(checksum: &str) -> &str {
    checksum.get(..12).unwrap_or(checksum)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn outputs(files: &[(&str, &str)]) -> Option<Outputs> {
        Some(files.iter().map(|(path, checksum)| ((*path).to_owned(), (*checksum).to_owned())).collect())
    }

    fn verdict(cached: Option<Outputs>, rebuilt: Option<Outputs>, is_hit: bool) -> Verdict {
        let project =
            json!({ "outputs": { "build": ["App/bin/Release/net10.0-android/**", "App/bin/Release/net10.0-android-backup/**", "App/x*/**"] } });
        let manifest = serde_json::from_value(json!({ "projects": { "s": project } })).unwrap();
        let task = Task { name: "build".to_owned(), project: "s".to_owned(), package: "@tt-cache/s".to_owned() };
        compare(&[Pair { task, cached, rebuilt, is_hit }], &manifest, &Noise::known())
    }

    #[test]
    fn the_same_outputs() {
        let same = || outputs(&[("a", "1"), ("b", "2")]);
        let hit = verdict(same(), same(), true);
        assert_eq!((hit.verified_hits, hit.misses, hit.mismatches), (1, 0, 0));
        assert!(hit.report[0].contains("ok   s#build: 2 file(s) identical"));
        let miss = verdict(same(), same(), false);
        assert_eq!((miss.verified_hits, miss.misses, miss.mismatches), (0, 1, 0));
        assert!(miss.report[0].contains("the cache was not verified"));
    }

    #[test]
    fn a_difference() {
        let found = verdict(outputs(&[("a", "1"), ("b", "2"), ("c", "3")]), outputs(&[("a", "1"), ("b", "9"), ("d", "4")]), true);
        assert_eq!(found.mismatches, 1);
        assert_eq!(
            found.report[1..].iter().map(|line| line.trim()).collect::<Vec<_>>(),
            ["b: 2 (cached) != 9 (rebuilt)", "c: only in the cached result", "d: only in the rebuild",]
        );
        assert_eq!(verdict(None, outputs(&[]), true).report, ["  ?    s#build: no captured outputs (checkout)"]);
        assert_eq!(verdict(outputs(&[]), None, true).mismatches, 1);
    }

    #[test]
    fn a_difference_that_is_known() {
        let folder = "App/bin/Release/net10.0-android";
        let differ = |path: &str| verdict(outputs(&[(path, "1")]), outputs(&[(path, "2")]), true);
        for known in ["App.dll", "App.pdb", "com.app-Signed.apk"] {
            let found = differ(&format!("{folder}/{known}"));
            assert_eq!((found.noise, found.verified_hits), (1, 1), "{known}");
            assert!(found.report.last().unwrap().contains("reviewed"));
        }
        for unknown in [
            format!("{folder}/App.json"),
            format!("{folder}/deep/App.dll"),
            format!("{folder}-backup/App.dll"),
            "App/bin/Release/net10.0/App.dll".to_owned(),
        ] {
            assert_eq!(differ(&unknown).mismatches, 1, "{unknown}");
        }
        let gone = verdict(outputs(&[(&format!("{folder}/App.dll"), "1")]), outputs(&[]), true);
        assert_eq!(gone.mismatches, 1, "it still has to be there");
    }
}

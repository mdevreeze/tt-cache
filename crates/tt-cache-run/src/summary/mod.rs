//! What the caches did in a run, from the files that the run left. A file that is missing or broken only costs its own lines.

mod cache_mode;
mod dotnet;
mod missed;
mod profile;
mod sccache;
mod stores;
mod tasks;

use std::{
    collections::BTreeMap,
    fmt::{Display, Write},
    fs,
    path::PathBuf,
};

use serde_json::Value;

use crate::folder::{Folder, json};
pub use missed::lines as missed;
use tasks::{Status, Task};

pub struct Options {
    /// The measured times of the package stores.
    pub bench_file: PathBuf,
    /// How long the run took, in seconds, when that is known.
    pub wall: Option<String>,
    /// Also print the time of each phase.
    pub profile: bool,
}

/// What the .NET compile cache did in a run, as numbers.
pub fn compile_counts(folder: &Folder) -> Value {
    dotnet::counts(&folder.state().join("dncache"))
}

/// `None` when there was no run.
pub fn summary(folder: &Folder, options: &Options) -> Option<String> {
    let passes: Vec<_> = folder.reports().iter().map(|file| json(file)).collect();
    if passes.is_empty() {
        return None;
    }
    let (tasks, state, manifest) = (tasks::merge(&passes), folder.state(), folder.manifest());
    let projects = &manifest["projects"];
    let mut out = vec![String::new(), "== tt-cache summary ==".to_owned()];

    let mut total = Total::default();
    let refused = json(&state.join("uncached.json"));
    for (id, task) in &tasks {
        out.extend(total.add(folder, projects, &refused, id, task));
    }
    if tasks.iter().any(|(id, task)| task.status != Status::Hit && projects[split(id).0]["lang"] == "rust") {
        out.extend(sccache::lines(&json(&state.join("sccache-stats.json"))));
    }
    out.extend(dotnet::lines(&state.join("dncache")));
    out.extend(stores::lines(&state.join("timings"), &json(&options.bench_file)));
    let manager = manifest["js"]["manager"].as_str().unwrap_or("js");
    if let Ok(seconds) = fs::read_to_string(state.join("js-install.sec")) {
        out.push(format!("  {manager} install (workspace) {seconds}s"));
    }
    if let Ok(seconds) = fs::read_to_string(state.join("checksums.sec")) {
        out.push(format!("  checksums {seconds}s (until all keys were known, without installs)"));
    }
    if folder.is_not_installed() {
        out.push(format!("  {manager} install left out: the cache has every task (TT_CACHE_INSTALL=always installs anyway)"));
    }
    // the exceptions of `turboturbo.toml`: the builds read these, and no key has them
    let excluded: Vec<_> = manifest["secretFiles"].as_array().into_iter().flatten().filter_map(|file| file.as_str()).collect();
    if !excluded.is_empty() {
        out.push(format!("  OUT OF THE CACHE: {}", excluded.join(", ")));
    }
    if projects.as_object().is_some_and(|all| all.values().any(|p| p["lang"] == "dotnet" && p["tasks"].as_array().is_some_and(|t| !t.is_empty()))) {
        out.push(
            "  DIFFERS FROM NATIVE: .NET builds run with -p:EnableSourceControlManagerQueries=false -p:IncludeSourceRevisionInInformationalVersion=false: \
             no commit SHA in InformationalVersion, no SourceLink in the pdbs (a cached assembly must not carry the commit it was first built at)"
                .to_owned(),
        );
    }
    out.extend(missed(folder));
    out.extend(cache_mode::line(&state));
    if options.profile {
        out.extend(profile::lines(&state.join("profile.tsv")));
    }
    out.push(total.line(tasks.len(), options.wall.as_deref().unwrap_or("?")));
    Some(out.join("\n") + "\n")
}

#[derive(Default)]
struct Total {
    hits: usize,
    misses: usize,
    failed: usize,
    saved_ms: f64,
    ran_ms: f64,
}

impl Total {
    fn add(&mut self, folder: &Folder, projects: &Value, refused: &Value, id: &str, task: &Task) -> Vec<String> {
        let (project, name) = split(id);
        let label = short(id);
        if task.status == Status::Hit {
            // a remote artifact carries no duration. The outputs in it do
            let saved = if task.saved_ms > 0.0 { task.saved_ms } else { number(&folder.output_manifest(project, name)["ms"]) };
            self.hits += 1;
            self.saved_ms += saved;
            return vec![format!("  HIT  {label:<30} {:<6} saved {}", task.source, duration(saved))];
        }
        self.ran_ms += task.ran_ms;
        let word = if task.status == Status::Failed {
            self.failed += 1;
            "FAIL"
        } else {
            self.misses += 1;
            "MISS"
        };
        let again = if task.passes > 1 { format!(" in {} passes", task.passes) } else { String::new() };
        let why = refused[id].as_str().or_else(|| projects[project]["uncached"][name].as_str()).filter(|why| !why.is_empty());
        let mut lines = vec![format!("  {word} {label:<30} ran {}{again}", duration(task.ran_ms))];
        lines.extend(why.map(|why| format!("       UNCACHED: {why}")));
        lines
    }

    fn line(&self, tasks: usize, wall: &str) -> String {
        let failed = if self.failed > 0 { format!(" / {} FAILED", self.failed) } else { String::new() };
        format!(
            "  TOTAL {} hit / {} miss{failed} of {tasks} tasks; time saved by cache {}; executed {}; wall {wall}s",
            self.hits,
            self.misses,
            duration(self.saved_ms),
            duration(self.ran_ms)
        )
    }
}

fn short(id: &str) -> &str {
    id.strip_prefix("@tt-cache/").unwrap_or(id)
}

/// The project and the task in Turborepo's name for them.
fn split(id: &str) -> (&str, &str) {
    short(id).split_once('#').unwrap_or((short(id), ""))
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(0.0)
}

fn duration(ms: f64) -> String {
    if ms >= 100.0 { format!("{:.1}s", ms / 1000.0) } else { format!("{ms:.0}ms") }
}

/// `reason (count); ...`, the most frequent first.
fn ranked<N: Copy + Ord + Display>(counts: &BTreeMap<String, N>) -> Vec<(&str, N)> {
    let mut ranked: Vec<_> = counts.iter().map(|(name, count)| (name.as_str(), *count)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    ranked
}

/// The first `most` items, and dots when there are more.
fn first<T: Display>(items: impl IntoIterator<Item = T>, most: usize, separator: &str, dots: &str) -> String {
    let mut text = String::new();
    for (i, item) in items.into_iter().enumerate() {
        if i == most {
            text.push_str(dots);
            break;
        }
        let _ = write!(text, "{}{item}", if i > 0 { separator } else { "" });
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn checkout(files: &[(&str, Value)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let file = dir.path().join(".turboturbo").join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, content.as_str().map_or_else(|| content.to_string(), str::to_owned)).unwrap();
        }
        dir
    }

    fn summary_of(files: &[(&str, Value)]) -> Option<String> {
        let dir = checkout(files);
        summary(&Folder::of(dir.path()), &Options { bench_file: dir.path().join("bench.json"), wall: Some("12.50".into()), profile: false })
    }

    #[test]
    fn a_whole_run() {
        let text = summary_of(&[
            (
                ".turbo/runs/1.json",
                json!({"tasks": [
                    {"taskId": "@tt-cache/web#build", "cache": {"status": "HIT", "source": "REMOTE", "timeSaved": 0}},
                    {"taskId": "@tt-cache/api#build", "cache": {"status": "HIT", "source": "LOCAL", "timeSaved": 99}},
                    {"taskId": "@tt-cache/lib#test", "cache": {"status": "MISS"}, "execution": {"startTime": 1000, "endTime": 3500, "exitCode": 0}},
                    {"taskId": "@tt-cache/lib#lint", "cache": {"status": "MISS"}, "execution": {"startTime": 0, "endTime": 40, "exitCode": 1}},
                ]}),
            ),
            ("pkgs/web/out/build/MANIFEST", json!({"ms": 4200})),
            ("local/node_modules/state/uncached.json", json!({"@tt-cache/lib#lint": "holds a key"})),
            ("local/node_modules/state/js-install.sec", json!("1.25")),
            ("local/node_modules/state/checksums.sec", json!("0.31")),
            (
                "manifest.json",
                json!({"projects": {
                    "lib": {"lang": "dotnet", "tasks": ["test"], "uncached": {"test": "reads the network"}},
                    "web": {"lang": "js", "tasks": ["build"]},
                    "all": {"lang": "js", "tasks": ["build"]},
                }, "js": {"manager": "pnpm"}, "secretFiles": ["a.pem", "b/c.key"]}),
            ),
        ])
        .unwrap();
        let expected = "
== tt-cache summary ==
  HIT  api#build                      local  saved 99ms
  FAIL lib#lint                       ran 40ms
       UNCACHED: holds a key
  MISS lib#test                       ran 2.5s
       UNCACHED: reads the network
  HIT  web#build                      remote saved 4.2s
  pnpm install (workspace) 1.25s
  checksums 0.31s (until all keys were known, without installs)
  OUT OF THE CACHE: a.pem, b/c.key
  DIFFERS FROM NATIVE: .NET builds run with -p:EnableSourceControlManagerQueries=false -p:IncludeSourceRevisionInInformationalVersion=false: no commit SHA in InformationalVersion, no SourceLink in the pdbs (a cached assembly must not carry the commit it was first built at)
  TOTAL 2 hit / 1 miss / 1 FAILED of 4 tasks; time saved by cache 4.3s; executed 2.5s; wall 12.50s
";
        assert_eq!(text, expected);
    }

    #[test]
    fn nothing_ran() {
        assert_eq!(summary_of(&[]), None);
    }

    #[test]
    fn a_broken_file_only_costs_its_own_lines() {
        for broken in ["{", "[]", "1", "{\"projects\": [], \"tasks\": 1}"] {
            let state = |name: &str| format!("local/node_modules/state/{name}");
            let names = ["uncached.json", "sccache-stats.json", "timings/pnpm.json", "clean.json", "dncache/events/1.log"].map(state);
            let mut files = vec![(".turbo/runs/1.json", json!(broken)), ("manifest.json", json!(broken))];
            files.extend(names.iter().map(|name| (name.as_str(), json!(broken))));
            assert!(summary_of(&files).unwrap().contains("TOTAL 0 hit / 0 miss of 0 tasks"), "{broken}");
        }
    }
}

//! On the machine of a developer, a .NET solution keeps the `bin/` and `obj/` that are there. MSBuild then skips what is up to date. Such a build depends
//! on files that no key covers, so nothing of it is ever cached. Without an earlier build it runs as in CI.

use std::{collections::BTreeMap, fs, os::unix::fs::MetadataExt, sync::LazyLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use tt_cache_run::{Vars, json};
use tt_cache_stage::Glob;

use crate::{
    Decisions,
    files::{remove, walk, write_json},
    manifest::{Manifest, Project},
};

pub const CI: [&str; 5] = ["CI", "TF_BUILD", "GITHUB_ACTIONS", "JENKINS_URL", "TEAMCITY_VERSION"];
pub const WHY: &str = "developer mode: existing bin/ and obj/ are kept and MSBuild builds incrementally, so the result is never cached \
                       (TT_CACHE_DEV=0: build from clean outputs, as CI does)";

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"AssemblyInformationalVersion(?:Attribute)?\("[^"]*\+([0-9a-f]{40})"\)"#).expect("a constant"));

/// A solution that is built on top of an earlier build.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Kept {
    /// A plain `dotnet build` made it at the current commit, and wrote that into the assemblies.
    pub stamped: bool,
}

pub fn is_ci(vars: &Vars) -> bool {
    CI.iter().any(|name| vars.get(name).is_some_and(|value| !matches!(&*value.trim().to_lowercase(), "" | "0" | "false")))
}

/// Whether somebody can edit the checkout while a run goes on. In CI, and in the copy of `tt-cache verify`, only the tasks change files. What a task changes itself
/// follows from its inputs, so its result still belongs to its key.
pub fn can_be_edited(vars: &Vars) -> bool {
    !is_ci(vars) && vars.get("TT_CACHE_VERIFY_COPY") != Some("1")
}

fn may_keep_builds(vars: &Vars) -> bool {
    vars.get("TT_CACHE_DEV") != Some("0") && vars.get("TT_CACHE_OFF") != Some("1") && !is_ci(vars)
}

/// The solutions with an earlier build. This is decided once in a run: a second pass must not take the outputs of the first one for an earlier build.
pub fn kept_builds(decisions: &Decisions, manifest: &Manifest) -> Result<BTreeMap<String, Kept>, String> {
    let file = decisions.state("dev.json");
    if file.is_file() {
        return Ok(serde_json::from_value(json(&file)).unwrap_or_default());
    }
    let mut kept = BTreeMap::new();
    if may_keep_builds(&decisions.vars) {
        let created = json(&decisions.state("created.json"));
        for (name, project) in &manifest.projects {
            let is_solution = project.is_dotnet() && !project.dirs.is_empty() && project.tasks.iter().any(|task| task == "build");
            if is_solution && project.modes.get("build").is_some_and(|mode| mode == "inplace") && has_build(decisions, project, &created) {
                kept.insert(name.clone(), Kept { stamped: is_stamped(decisions, project) });
            }
        }
    }
    write_json(file, &kept)?;
    Ok(kept)
}

/// A restore alone writes only to `obj/` itself. Outputs that tt-cache copied from its own cache are no build.
fn has_build(decisions: &Decisions, project: &Project, created: &serde_json::Value) -> bool {
    let has_file = |folder: &str, counts: &dyn Fn(&str) -> bool| {
        let mut found = false;
        walk(decisions.root(), folder, &mut |entry| {
            found = found || !entry.is_folder && counts(&entry.path);
            !found
        });
        found
    };
    let is_foreign = |path: &str| {
        let Ok(meta) = fs::symlink_metadata(decisions.root().join(path)) else { return false };
        let (now, then) = ((meta.ino(), meta.size(), meta.mtime() * 1_000_000_000 + meta.mtime_nsec()), &created[path]);
        now.0 != then["ino"] || now.1 != then["size"] || now.2 != then["mtime_ns"]
    };
    project.intermediates.iter().any(|folder| has_file(folder, &|_| true))
        || project.outputs.get("build").into_iter().flatten().any(|output| has_file(Glob::from(output.clone()).root(), &is_foreign))
}

/// Whether most assemblies of the build have the current commit in their version.
fn is_stamped(decisions: &Decisions, project: &Project) -> bool {
    let Some(head) = decisions.git(&["rev-parse", "HEAD"]) else { return false };
    let (mut with_head, mut without) = (0, 0);
    for folder in &project.intermediates {
        for file in fs::read_dir(decisions.root().join(folder)).into_iter().flatten().flatten() {
            if !file.file_name().to_string_lossy().contains(".AssemblyInfo.") {
                continue;
            }
            let text = String::from_utf8_lossy(&fs::read(file.path()).unwrap_or_default()).into_owned();
            match VERSION.captures(&text) {
                Some(version) if version[1] == *head.trim() => with_head += 1,
                Some(_) => without += 1,
                None if text.contains("AssemblyInformationalVersion") => without += 1,
                None => {}
            }
        }
    }
    with_head > without
}

/// Leaves a note for the .NET builds of a local run: the compiler must not write a file that Git tracks. The checkout of CI is thrown away, and in the
/// copy that `tt-cache verify` builds every file is in a new index.
pub fn protect_tracked_files(decisions: &Decisions) -> Result<(), String> {
    let note = decisions.state("protect-tracked");
    if is_ci(&decisions.vars) || decisions.vars.get("TT_CACHE_VERIFY_COPY") == Some("1") { remove(&note) } else { write_json(note, &true) }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::tests::Sample;

    fn solution() -> Sample {
        let solution = json!({
            "lang": "dotnet", "dirs": ["A"], "modes": { "build": "inplace" }, "intermediates": ["A/obj/Release/net10.0"],
            "outputs": { "build": ["A/bin/Release/net10.0/**"] },
        });
        Sample::new(json!({ "all": solution, "tests": { "closure": ["all"], "tasks": ["test"] } }))
    }

    fn keeps_builds(sample: &Sample) -> bool {
        let _ = fs::remove_file(sample.decisions.state("dev.json"));
        !sample.uncached().is_null()
    }

    #[test]
    fn never_in_ci_and_not_when_switched_off() {
        let vars = |set: &[(&str, &str)]| {
            let mut vars = solution().decisions.vars.clone();
            set.iter().for_each(|(name, value)| vars.set(name, value));
            vars
        };
        for set in [&[][..], &[("CI", "false"), ("TT_CACHE_WRITE", "1"), ("TT_CACHE_DEV", "1")]] {
            assert!(may_keep_builds(&vars(set)), "{set:?}");
        }
        for (name, value) in
            [("CI", "true"), ("CI", "1"), ("TF_BUILD", "True"), ("JENKINS_URL", "http://j"), ("TT_CACHE_OFF", "1"), ("TT_CACHE_DEV", "0")]
        {
            assert!(!may_keep_builds(&vars(&[(name, value)])), "{name}={value}");
        }
        assert!(can_be_edited(&vars(&[("TT_CACHE_DEV", "0")])) && can_be_edited(&vars(&[("TT_CACHE_OFF", "1")])));
        assert!(!can_be_edited(&vars(&[("TF_BUILD", "True")])) && !can_be_edited(&vars(&[("TT_CACHE_VERIFY_COPY", "1")])));
    }

    #[test]
    fn what_counts_as_an_earlier_build() {
        let sample = solution();
        assert!(!keeps_builds(&sample));
        sample.write("A/obj/project.assets.json", "");
        sample.write("A/obj/Debug/net10.0/A.dll", "");
        assert!(!keeps_builds(&sample), "a restore, or another configuration");
        let output = "A/bin/Release/net10.0/A.dll";
        sample.write(output, "x");
        assert!(keeps_builds(&sample), "obj/ was removed");
        let meta = fs::metadata(sample.dir.path().join(output)).unwrap();
        let nanoseconds = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
        let created = json!({ output: { "ino": meta.ino(), "size": meta.size(), "mtime_ns": nanoseconds } });
        sample.write_state("created.json", &created.to_string());
        assert!(!keeps_builds(&sample), "from the cache");
        sample.write("A/obj/Release/net10.0/A.dll", "");
        assert!(keeps_builds(&sample));
        let (uncached, settings) = (sample.uncached(), sample.state("run.turbo.json"));
        assert_eq!((&uncached["@tt-cache/all#build"], &settings["tasks"]["@tt-cache/all#build"]), (&json!(WHY), &json!({ "cache": false })));
        assert!(uncached["@tt-cache/tests#test"].is_string());
    }

    #[test]
    fn the_decision_holds_for_the_whole_run() {
        let sample = solution();
        assert!(sample.uncached().is_null());
        sample.write("A/obj/Release/net10.0/A.dll", "");
        assert!(sample.uncached().is_null());
    }

    #[test]
    fn a_build_of_the_current_commit() {
        let sample = solution();
        sample.git(&["commit", "-qm", "x"]);
        let head = sample.git(&["rev-parse", "HEAD"]);
        let write = |name: &str, commit: &str| {
            let line = format!("[assembly: System.Reflection.AssemblyInformationalVersionAttribute(\"1.0.0{commit}\")]");
            sample.write(&format!("A/obj/Release/net10.0/{name}.AssemblyInfo.cs"), &line);
        };
        for (commit, stamped) in [(format!("+{head}"), true), (format!("+{}", "0".repeat(40)), false), (String::new(), false)] {
            write("A", &commit);
            assert!(keeps_builds(&sample));
            assert_eq!(sample.state("dev.json"), json!({ "all": { "stamped": stamped } }), "{commit}");
        }
        write("B", &format!("+{head}"));
        assert!(keeps_builds(&sample));
        assert_eq!(sample.state("dev.json")["all"]["stamped"], false, "only half of them");
    }

    #[test]
    fn tracked_files_are_protected_in_every_local_run() {
        let mut sample = solution();
        let note = sample.decisions.state("protect-tracked");
        for (name, value, is_protected) in [
            ("TT_CACHE_OFF", "1", true),
            ("TT_CACHE_DEV", "0", true),
            ("TT_CACHE_WRITE", "1", true),
            ("TT_CACHE_VERIFY_COPY", "1", false),
            ("CI", "true", false),
        ] {
            let mut vars = sample.decisions.vars.clone();
            vars.set(name, value);
            let before = std::mem::replace(&mut sample.decisions.vars, vars);
            sample.uncached();
            assert_eq!(note.is_file(), is_protected, "{name}");
            sample.decisions.vars = before;
        }
    }
}

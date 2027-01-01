//! `tt-cache verify`: do the keys cover everything that the builds read? It takes some tasks from the cache, builds them again from scratch in a copy of
//! the checkout, and compares every output. A difference means that the cached result was made from something that no key knows: a file outside the
//! project, a variable, or an old file in the folder of the outputs. It also names the files that the tasks opened and that no key has.

mod compare;
mod copy;
mod options;
mod sample;

use std::{collections::BTreeSet, path::Path, time::Duration};

use compare::{Noise, Pair};
pub use options::Options;
use sample::Task;
use tokio::{process::Command, time::timeout};
use tt_cache_plan::{Decisions, Manifest};
use tt_cache_run::{Folder, Vars, json, summary::missed};

/// For one run of all tasks.
const LIMIT: Duration = Duration::from_secs(3600);

/// Returns whether all outputs were the same. An error is something that kept it from finding out. `home` is the installation of tt-cache.
pub async fn verify(home: &Path, folder: &Folder, vars: &Vars, options: &Options) -> Result<bool, String> {
    let (root, manifest) = (folder.checkout(), Manifest::read(folder)?);
    let scratch = tempfile::Builder::new().prefix("tt-verify-").tempdir().map_err(|e| format!("cannot make a folder for the copy: {e}"))?;
    let place = scratch.path().canonicalize().map_err(|e| e.to_string())?;
    if root.canonicalize().is_ok_and(|root| place.starts_with(root)) {
        return Err(format!("the folder for the copy, {}, is inside the checkout: set TMPDIR to another one", place.display()));
    }
    let verification = Verification { program: home.join("bin/tt-cache"), folder, manifest, vars, options };
    let result = verification.run(&place).await;
    if options.keep {
        println!("tt-cache verify: scratch copy kept at {}", scratch.keep().display());
    }
    result
}

struct Verification<'a> {
    program: std::path::PathBuf,
    folder: &'a Folder,
    manifest: Manifest,
    vars: &'a Vars,
    options: &'a Options,
}

impl Verification<'_> {
    async fn run(&self, scratch: &Path) -> Result<bool, String> {
        let root = self.folder.checkout();
        let candidates = sample::candidates(&self.manifest, self.options);
        if candidates.is_empty() {
            return Err("no cacheable task declares outputs".to_owned());
        }
        let (seed, all) = (self.options.seed.unwrap_or_else(sample::random_seed), candidates.len());
        let mut tasks = sample::pick(candidates, seed, self.options.sample);
        println!("tt-cache verify: seed {seed}; {} of {all} cacheable task(s): {}", tasks.len(), list(&tasks));

        // what everybody gets from the cache. A build on top of an earlier one is never cached
        let mut vars = self.vars.clone();
        vars.set("TT_CACHE_DEV", "0");
        self.build(vars.command(&self.program, root), &tasks, &[]).await.map_err(|why| format!("the run in the checkout failed: {why}"))?;
        let mut skipped = leave_out_uncached(&mut tasks, self.folder);
        if tasks.is_empty() {
            return Err("every sampled task ran uncached: nothing verified (pick another --seed)".to_owned());
        }
        let cached: Vec<_> = tasks.iter().map(|task| task.outputs(self.folder)).collect();
        let hits = sample::hits(self.folder);

        let copy = scratch.join(root.file_name().unwrap_or("checkout".as_ref()));
        std::fs::create_dir(&copy).map_err(|e| format!("cannot make {}: {e}", copy.display()))?;
        let files = copy::copy(&Decisions::of(root, self.vars.clone()), &self.manifest, root, &copy)?;
        copy::make_repository(&copy, self.vars).await?;
        self.rebuild(&copy, &tasks, files, seed).await?;

        let copy = Folder::of(&copy);
        let rebuilt: Vec<_> = tasks.iter().map(|task| task.outputs(&copy)).collect();
        let (picked, missed) = (tasks.len(), missed(&copy));
        let pairs = tasks.iter().cloned().zip(cached).zip(rebuilt);
        let mut pairs: Vec<_> = pairs.map(|((task, cached), rebuilt)| Pair { is_hit: hits.contains(&task.id()), task, cached, rebuilt }).collect();
        // the copy can have a reason of its own
        skipped += leave_out_uncached(&mut tasks, &copy);
        pairs.retain(|pair| tasks.contains(&pair.task));
        if pairs.is_empty() {
            return Err("every sampled task ran uncached in the copy: nothing verified (pick another --seed)".to_owned());
        }

        let verdict = compare::compare(&pairs, &self.manifest, &Noise::known());
        verdict.report.iter().for_each(|line| println!("{line}"));
        missed.iter().for_each(|line| println!("{line}"));
        println!(
            "tt-cache verify: {} ({}/{picked} cache hits verified identical, {} baseline miss(es) compared fresh-vs-fresh only, {} mismatch(es), \
             {skipped} task(s) skipped as uncached at run time, {} known-noise file(s) not byte-compared; seed {seed})",
            if verdict.mismatches == 0 { "passed" } else { "FAILED" },
            verdict.verified_hits,
            verdict.misses,
            verdict.mismatches,
            verdict.noise
        );
        Ok(verdict.mismatches == 0)
    }

    /// Without any cache.
    async fn rebuild(&self, copy: &Path, tasks: &[Task], files: usize, seed: u64) -> Result<(), String> {
        let (root, mut vars) = (self.folder.checkout(), self.vars.clone());
        ["RUSTC_WRAPPER", "TURBO_API", "TURBO_TOKEN", "TURBO_TEAM", tt_cache_stage::LOCKED].iter().for_each(|name| vars.unset(name));
        vars.set("TT_CACHE_VERIFY_COPY", "1");
        vars.set("TT_CACHE_OFF", "1");
        vars.set("TT_CACHE_STORE_RESTORE_BUDGET", "0");
        vars.set("TT_CACHE_SALT", format!("verify-{seed}-{}", std::process::id()));
        // a compiler server that already runs would see the files of the real checkout
        vars.set("UseSharedCompilation", "false");
        vars.set("UseRazorBuildServer", "false");

        let has_path = |task: &&Task| self.manifest.projects.get(&task.project).is_some_and(|project| project.path_keyed);
        let with_path: Vec<_> = tasks.iter().filter(has_path).cloned().collect();
        let command = if copy::can_be_at_the_checkout(copy, root, &vars).await {
            println!(
                "tt-cache verify: rebuilding from scratch at {} (private mount of the copy) ({files} files copied, cache disabled)",
                root.display()
            );
            copy::at_the_checkout(copy, root, &vars, &self.program)
        } else if with_path.is_empty() {
            println!("tt-cache verify: rebuilding from scratch in {} ({files} files copied, cache disabled)", copy.display());
            vars.command(&self.program, copy)
        } else {
            return Err(format!(
                "{} must be rebuilt at {}, because the outputs name that folder, but mounting the copy there failed",
                list(&with_path),
                root.display()
            ));
        };
        // one task at a time: then it is clear which one opened a file
        self.build(command, tasks, &["--force", "--concurrency=1"]).await.map_err(|why| format!("the from-scratch rebuild failed: {why}"))
    }

    /// All tasks in one run, so that what several of them need is built once.
    async fn build(&self, mut command: Command, tasks: &[Task], more: &[&str]) -> Result<(), String> {
        let names: BTreeSet<_> = tasks.iter().map(|task| task.name.as_str()).collect();
        command.arg("run").arg(names.into_iter().collect::<Vec<_>>().join(","));
        command.args(tasks.iter().map(|task| format!("--filter={}", task.package)).collect::<BTreeSet<_>>());
        command.args(self.options.without.iter().map(|package| format!("--filter=!{package}"))).args(more).kill_on_drop(true);
        let output = timeout(LIMIT, command.output()).await.map_err(|_| "it took more than an hour")?.map_err(|e| e.to_string())?;
        if output.status.success() {
            return Ok(());
        }
        let end = |text: &[u8]| String::from_utf8_lossy(&text[text.len().saturating_sub(3000)..]).into_owned();
        eprintln!("{}{}", end(&output.stdout), end(&output.stderr));
        Err(output.status.to_string())
    }
}

/// Such a task has nothing in the cache to compare with. Returns how many there were.
fn leave_out_uncached(tasks: &mut Vec<Task>, folder: &Folder) -> usize {
    let (before, uncached) = (tasks.len(), json(&folder.state().join("uncached.json")));
    tasks.retain(|task| {
        let why = uncached[task.id()].as_str();
        if let Some(why) = why {
            println!("  skip {task}: uncached at `tt-cache run` time, nothing cached to verify: {why}");
        }
        why.is_none()
    });
    before - tasks.len()
}

fn list(tasks: &[Task]) -> String {
    tasks.iter().map(Task::to_string).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests;

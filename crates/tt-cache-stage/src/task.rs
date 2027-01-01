//! Runs one task: Turborepo calls this for every task that is not in the cache.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs, io,
    path::PathBuf,
    process::Stdio,
    time::Instant,
};

use serde_json::Value;
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::{
    artifact::{self, Artifact, Capture, note_refusal},
    changed,
    checkout::{Checkout, Project, Restore, Task},
    dir::Dir,
    docs,
    error::{Error, Result, stop},
    inplace::{self, Files},
    ledger::{Ledger, lock},
    log, opened,
    outputs::Produced,
    place::place,
    processes,
    signals::Signals,
    steps,
    undeclared::Around,
};

/// Set for a developer only. The generated steps read them.
const OF_A_DEVELOPER: [&str; 3] = ["TT_CACHE_DOTNET_COMMIT_FLAGS", "TT_CACHE_MSBUILD_SERVER", "TT_CACHE_MSBUILD_REUSE"];

type Env = BTreeMap<OsString, OsString>;

struct Run<'a> {
    checkout: &'a Checkout,
    task: &'a Task,
    project: Project,
    signals: Signals,
    started: Instant,
    in_place: bool,
    /// A build of a developer, on top of what is there.
    developer: Option<Value>,
    /// `$W` of the steps. A build that is not in place writes here.
    work: PathBuf,
    /// What was at the outputs before the steps.
    before: Files,
    /// What was around them, when the build can write there.
    around: Option<Around>,
}

/// Returns the exit code. Turborepo stores the outputs only when it is 0.
pub fn run(checkout: &Checkout, task: &Task) -> Result<u8> {
    let project = checkout.project(&task.project)?;
    if !checkout.folder.path().join("state/fp").join(format!("{}.json", task.project)).is_file() {
        stop!(Fatal, "toolchain fingerprint state/fp/{}.json missing: run through `tt-cache run` (the key would not be honest)", task.project);
    }
    let in_place = project.is_in_place(&task.name);
    let mut run = Run {
        checkout,
        task,
        signals: Signals::listen(&[SIGINT, SIGTERM])?,
        started: Instant::now(),
        in_place,
        developer: checkout.developer_build(task).filter(|_| in_place),
        work: checkout.folder.local().join("pkgs").join(&task.project).join("work").join(&task.name),
        before: Files::new(),
        around: None,
        project,
    };
    processes::adopt_orphans();
    run.mark("stage prepare");
    if in_place {
        inplace::prepare(checkout, &run.project, task)?;
        if run.developer.is_some() {
            log(&format!("{task}: developer mode: existing bin/ and obj/ are kept, MSBuild decides what to build"));
        } else {
            inplace::clean(checkout, task)?;
        }
    }
    artifact::remove(&checkout.project_dir(&task.project)?, &task.name)?;
    let folder = checkout.local(&format!("pkgs/{}/work", task.project))?;
    folder.fresh(&task.name, 0o700)?;
    let code = run.build();
    // for example a Python environment. In CI nobody runs the task again here, so nobody waits for that; `fresh` does it otherwise
    if !checkout.is_ci() {
        folder.remove(&task.name)?;
    }
    run.mark("done");
    code
}

impl Run<'_> {
    fn mark(&self, phase: &str) {
        self.checkout.folder.mark(format_args!("{}: {phase}", self.task));
    }

    fn build(&mut self) -> Result<u8> {
        let (checkout, task) = (self.checkout, self.task);
        let mut env = self.env()?;
        let mut restores = Vec::new();
        for restore in self.project.restores(&task.name) {
            let producer = restore.task()?;
            let is_there = self.in_place
                && restore.is_partial()
                && !checkout.was_refused(&producer)
                && checkout.project(&producer.project).is_ok_and(|project| checkout.needs_no_copy(&project, &producer));
            if is_there {
                log(&format!("{task}: {producer} is uncached and built in place in this run: its outputs are read where it built them"));
            } else {
                env.insert(format!("TT_CACHE_DEP_{}", variable(&producer)).into(), self.copy_for_reading(&producer, restore)?.into());
                restores.push(restore.clone());
            }
        }

        let placed = place(checkout, &restores)?;
        if self.developer.is_some() {
            self.before = inplace::files_at(checkout, &self.project, &task.name)?;
        } else if self.in_place {
            inplace::refuse_collisions(checkout, &self.project, task, &placed)?;
            // what was placed is there now, and is no output of this task
            self.before = inplace::everything_at(checkout, &self.project, &task.name)?;
            inplace::note_start(checkout, task, &self.before)?;
            if !checkout.was_refused(task) {
                self.around = Around::note(checkout, &self.project, &task.name)?;
            }
        }

        self.mark("steps");
        let Some(shared) = self.project.shared.get(&task.name) else {
            if self.developer.is_none() {
                docs::make_old(checkout, &task.project, None)?;
            }
            let code = self.steps(&env)?;
            return self.after_steps(code);
        };
        // one task at a time, also when it stores its outputs
        let folder = checkout.local("shared")?;
        folder.child_or_new(shared, 0o755)?;
        let path = checkout.folder.local().join("shared").join(shared);
        env.insert("S".into(), path.clone().into());
        let _lock = lock(&folder, &format!("{shared}.lock"))?;
        docs::make_old(checkout, &task.project, Some(&path))?;
        let code = self.steps(&env)?;
        self.after_steps(code)
    }

    fn folder(&self) -> PathBuf {
        self.checkout.root().join(self.project.cwd.get(&self.task.name).map_or(".", String::as_str))
    }

    fn steps(&self, env: &Env) -> Result<u8> {
        let steps = self.project.steps.get(&self.task.name).map_or(&[][..], Vec::as_slice);
        opened::note(self.checkout, &self.project, self.task, || steps::run(self.checkout, &self.folder(), steps, env, &self.signals))
    }

    fn env(&self) -> Result<Env> {
        let mut env = self.checkout.env.clone();
        for name in OF_A_DEVELOPER {
            env.remove(&OsString::from(name));
        }
        env.insert("W".into(), self.work.clone().into());
        env.insert("R".into(), self.checkout.root().into());
        if let Some(developer) = &self.developer {
            if developer["stamped"] == true {
                env.insert(OF_A_DEVELOPER[0].into(), "".into());
            }
            let server = env.get(&OsString::from("DOTNET_CLI_USE_MSBUILD_SERVER")).cloned().unwrap_or_default();
            if self.finds_msbuild_again(&server) {
                env.insert(OF_A_DEVELOPER[1].into(), server);
                env.insert(OF_A_DEVELOPER[2].into(), "".into());
            }
        }
        Ok(env)
    }

    /// Whether a later build can use the MSBuild processes that this one leaves. Otherwise every run would leave some that nobody uses. The server, when the
    /// developer has turned it on, is found from anywhere.
    fn finds_msbuild_again(&self, server: &OsString) -> bool {
        let is_on = server.to_str().is_some_and(|server| ["1", "true", "yes"].contains(&&*server.to_lowercase()));
        let version = || self.checkout.command("dotnet", &self.folder()).arg("--version").stdin(Stdio::null()).stderr(Stdio::null()).output();
        is_on || version().is_ok_and(|output| output.status.success() && finds_nodes_of_other_sessions(&String::from_utf8_lossy(&output.stdout)))
    }

    /// The outputs of another task, checked, in a folder of this one: for a step that is not in place.
    fn copy_for_reading(&self, producer: &Task, restore: &Restore) -> Result<PathBuf> {
        let view = self.work.join("deps").join(producer.file_name());
        let artifact = Artifact::open(self.checkout, producer)?;
        for path in artifact.load(true)?.keys().filter(|path| restore.wants(path)) {
            let to = view.join(path);
            fs::create_dir_all(to.parent().unwrap_or(&view))?;
            io::copy(&mut artifact.file(path)?, &mut fs::File::create_new(&to)?)?;
        }
        Ok(view)
    }

    fn after_steps(&self, code: u8) -> Result<u8> {
        let (checkout, project, task) = (self.checkout, &self.project, self.task);
        // also after a failed build: what it wrote is ours
        if self.developer.is_some() {
            self.mark("ledger (outputs this build changed)");
            inplace::note_changed(checkout, project, task, &self.before)?;
        } else if self.in_place {
            self.mark("ledger (outputs this build created)");
            inplace::note_created(checkout, project, task, &self.before)?;
        }
        if code != 0 {
            return Ok(code);
        }
        self.mark("capture");
        let is_handoff = checkout.was_refused(task);
        if !is_handoff && checkout.needs_no_copy(project, task) {
            log(&format!("{task}: uncached with no artifact consumers: outputs left in place, nothing captured"));
            return Ok(0);
        }
        match self.store(is_handoff) {
            Ok(()) if is_handoff => log(&format!(
                "UNCACHED: {task}: outputs refused earlier in this run: handed to this run's consumers only (private, never cached, deleted when the run ends)"
            )),
            Err(Error::Refused(why)) if is_handoff => self.say_not_handed_over(&why),
            Err(Error::Refused(why)) => {
                note_refusal(checkout, task, &why)?;
                if !checkout.is_uncached(project, task) {
                    return Ok(1);
                }
                // it does not run again, so its readers get their copy now
                match self.store(true) {
                    Err(Error::Refused(why)) => self.say_not_handed_over(&why),
                    result => result?,
                }
            }
            result => result?,
        }
        Ok(0)
    }

    fn say_not_handed_over(&self, why: &str) {
        let task = self.task;
        log(&format!("UNCACHED: {task}: built, but no run-local handoff either ({why}): nothing captured, its consumers cannot read it in this run"));
    }

    fn store(&self, is_handoff: bool) -> Result<()> {
        let (checkout, task) = (self.checkout, self.task);
        if !is_handoff && !checkout.is_uncached(&self.project, task) {
            changed::check(checkout, task)?;
        }
        if let Some(around) = self.around.as_ref().filter(|_| !is_handoff) {
            around.check(checkout, &self.project, &task.name)?;
        }
        let root = Dir::open(if self.in_place { checkout.root() } else { &self.work })?;
        let foreign = if self.in_place { Ledger::open(checkout, |ledger| Ok(ledger.foreign(task)))? } else { BTreeSet::new() };
        // everything there is the build of a developer
        let (nothing, developer) = (Files::new(), self.developer.is_some());
        let before = if developer { &nothing } else { &self.before };
        let produced = Produced { root: &root, before, foreign: &foreign, follow_links: is_handoff };
        let milliseconds = self.started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
        Capture { checkout, project: &self.project, task, produced, milliseconds, is_handoff, signals: &self.signals }.store()
    }
}

/// `my-lib#build` is `MY_LIB_BUILD`.
fn variable(task: &Task) -> String {
    task.file_name().to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

/// Whether this .NET SDK uses MSBuild processes of another login session. Every build here has a session of its own. Measured: 9 and 10.0.116 do not,
/// 10.0.405 and 11.0.101 do. 10.0.200 to 10.0.399 were not measured, so no: that costs time, but leaves nothing behind.
fn finds_nodes_of_other_sessions(version: &str) -> bool {
    let mut parts = version.trim().splitn(3, '.');
    let mut next = || {
        let part = parts.next()?;
        part[..part.find(|c: char| !c.is_ascii_digit()).unwrap_or(part.len())].parse::<u32>().ok()
    };
    matches!((next(), next(), next()), (Some(major), Some(minor), Some(patch)) if (major, minor, patch) >= (10, 0, 400))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdks_that_find_the_nodes_of_other_sessions() {
        for version in ["10.0.405", "11.0.101\n", "11.0.100-rc.1", "10.1.100"] {
            assert!(finds_nodes_of_other_sessions(version), "{version}");
        }
        for version in ["9.0.317", "10.0.116", "10.0.301", "", "x", "10.0"] {
            assert!(!finds_nodes_of_other_sessions(version), "{version}");
        }
    }

    #[test]
    fn names_of_variables() {
        assert_eq!(variable(&Task::new("dotnet-my.lib", "build").unwrap()), "DOTNET_MY_LIB_BUILD");
    }
}

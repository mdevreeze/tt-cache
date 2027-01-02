//! What the generated files cannot say, because it depends on this machine and on the moment when a run starts.
//!
//! First, what a run may cache. A key can only cover what Git knows about the checkout. So a task whose build could read something else runs uncached, with
//! everything that depends on it, and a checkout with such files does not write to the shared cache.
//!
//! It also decides how much of the install a run needs (`spare.rs`).
//!
//! Second, what the keys need to know about the tools: their versions, and the parts of lockfiles and settings that a task uses.

mod clean;
mod developer;
pub mod files;
mod fingerprints;
mod git;
mod includes;
mod installed;
mod javascript;
mod lockfile;
mod manifest;
mod nuget;
mod refusals;
mod repeat;
mod secrets;
mod spare;
mod toolchains;
mod uncached;
mod unread;

use std::{
    path::{Path, PathBuf},
    sync::Mutex,
};

pub use developer::can_be_edited;
pub use fingerprints::write as write_fingerprints;
pub use includes::SOURCES;
pub use javascript::{JavaScript, MADE_BY_YARN, PackageManager};
pub use lockfile::from_registry;
pub use manifest::{Manifest, Project};
pub use nuget::checksum as nuget_checksum;
pub use secrets::{has_secret, is_secret, why_not_public};
pub use toolchains::{ALONE as ONE_PACKAGE_MANAGER, Early, macos};
use tt_cache_model::WritesFrom;
use tt_cache_run::{Folder, Vars};
pub use unread::{applies as leaves_out_unread, patterns as unread_patterns, state as unread_state};

/// The steps take what an earlier one left in the state folder. An error is a message for the user.
pub struct Decisions {
    folder: Folder,
    vars: Vars,
    /// What was not said, for decisions that count later in the run.
    unsaid: Option<Mutex<Vec<String>>>,
}

impl Decisions {
    pub fn of(checkout: &Path, vars: Vars) -> Self {
        Self { folder: Folder::of(checkout), vars, unsaid: None }
    }

    /// For decisions that may not count: [`Self::unsaid`] has the messages.
    pub fn quietly(self) -> Self {
        Self { unsaid: Some(Mutex::default()), ..self }
    }

    pub fn unsaid(self) -> Vec<String> {
        self.unsaid.and_then(|unsaid| unsaid.into_inner().ok()).unwrap_or_default()
    }

    fn say(&self, text: &str) {
        match self.unsaid.as_ref().map(Mutex::lock) {
            Some(Ok(mut unsaid)) => unsaid.push(text.to_owned()),
            _ => eprintln!("{text}"),
        }
    }

    /// Decides which tasks run uncached, says so, and writes the settings that Turborepo gets for this run.
    pub fn find_uncached(&self) -> Result<(), String> {
        uncached::find(self)
    }

    /// Around the install of the JavaScript packages: which files its scripts make.
    pub fn before_install(&self) -> Result<(), String> {
        installed::before_install(self)
    }

    pub fn after_install(&self) -> Result<(), String> {
        installed::after_install(self)
    }

    /// Whether this run may install less than all JavaScript packages.
    pub fn may_spare_install(&self) -> bool {
        spare::is_possible(self)
    }

    /// Why a run needs the install whatever the cache has, when that is known without a plan.
    pub fn always_installs(&self) -> Option<String> {
        spare::why_always(self, "")
    }

    /// Which hashes the cache must have to install nothing. `Err` says why the install is needed anyway. `plan` is the report of Turborepo's dry run.
    pub fn hashes_that_spare_install(&self, plan: &Path) -> Result<Vec<String>, String> {
        spare::hashes(self, plan)
    }

    /// The folders whose JavaScript packages the run needs when it does build. `None` is all of them.
    pub fn folders_to_install(&self, plan: &Path) -> Option<Vec<String>> {
        spare::needed(self, plan)
    }

    /// Whether an install with npm would make the packages that are there.
    pub fn has_npm_packages(&self) -> bool {
        repeat::is_current(self)
    }

    pub fn forget_npm_packages(&self) -> Result<(), String> {
        repeat::forget(self)
    }

    pub fn remember_npm_packages(&self) -> Result<(), String> {
        repeat::remember(self)
    }

    /// Whether this run may write: not when the checkout has files that Git does not know.
    #[cfg(test)]
    fn may_write(&self) -> Result<bool, String> {
        clean::check(self, clean::list(self))
    }

    /// [`Self::find_uncached`] and then [`Self::may_write`], with the slow part of both at the same time.
    pub fn decide(&self) -> Result<bool, String> {
        let list = std::thread::scope(|scope| {
            let list = scope.spawn(|| clean::list(self));
            self.find_uncached().map(|()| list.join().unwrap_or_default())
        })?;
        clean::check(self, list)
    }

    /// Whether a task made outputs that may not be stored, and nobody knew that before.
    pub fn has_new_refusals(&self) -> bool {
        !refusals::unexpected(&self.folder).is_empty()
    }

    /// Remembers the refusals of this run by the inputs of each task, which `plan` has: the report of Turborepo's dry run.
    pub fn remember_refusals(&self, plan: &Path) -> Result<(), String> {
        refusals::remember(&self.folder, plan)
    }

    /// Like [`Self::find_uncached`], with the refusals of earlier runs that had the same inputs.
    pub fn recall_refusals(&self, plan: &Path) -> Result<(), String> {
        refusals::recall(&self.folder, plan)?;
        self.find_uncached()
    }

    fn root(&self) -> &Path {
        self.folder.checkout()
    }

    fn state(&self, name: &str) -> PathBuf {
        self.folder.state().join(name)
    }

    fn is_writer(&self) -> bool {
        WritesFrom::parse(self.vars.get("TT_CACHE_WRITE")).is_some()
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use serde_json::{Value, json};
    use tt_cache_run::json;

    use super::*;

    /// A checkout of its own, with a manifest.
    pub struct Sample {
        pub decisions: Decisions,
        pub dir: tempfile::TempDir,
    }

    impl Sample {
        /// Each project gets a package name and the tasks of `outputs`, or `build`.
        pub fn new(mut projects: Value) -> Self {
            let mut tasks = json!({});
            for (name, project) in projects.as_object_mut().unwrap() {
                project["package"] = json!(format!("@tt-cache/{name}"));
                if project["tasks"].is_null() {
                    project["tasks"] = json!(["build"]);
                }
                for task in project["tasks"].as_array().unwrap() {
                    tasks[format!("@tt-cache/{name}#{}", task.as_str().unwrap())] = json!({});
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let mut vars = Vars::inherited();
            developer::CI.iter().chain(&["TT_CACHE_WRITE", "TT_CACHE_DEV", "TT_CACHE_OFF"]).for_each(|name| vars.unset(name));
            let sample = Self { decisions: Decisions::of(dir.path(), vars), dir };
            sample.git(&["init", "-q"]);
            sample.write(".gitignore", "dist/\nbin/\nobj/\n.turboturbo/\nnode_modules/\n");
            sample.git(&["add", ".gitignore"]);
            sample.write(".turboturbo/manifest.json", &json!({ "projects": projects }).to_string());
            sample.write(".turboturbo/turbo.json", &json!({ "tasks": tasks }).to_string());
            sample
        }

        pub fn write(&self, path: &str, text: &str) {
            let file = self.dir.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, text).unwrap();
        }

        pub fn git(&self, args: &[&str]) -> String {
            let who = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
            let output = Command::new("git").arg("-C").arg(self.dir.path()).args(who).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        pub fn state(&self, name: &str) -> Value {
            json(&self.decisions.state(name))
        }

        pub fn write_state(&self, name: &str, text: &str) {
            self.write(&format!(".turboturbo/local/node_modules/state/{name}"), text);
        }

        pub fn uncached(&self) -> Value {
            self.decisions.find_uncached().unwrap();
            self.state("uncached.json")
        }
    }
}

use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
};

use tokio::process::{Child, Command};

use crate::{Vars, folder::Folder};

/// The steps that are still in Python: the generator (`gen.py`) and the staging code (`stage.py`).
pub struct Scripts<'a> {
    /// Where tt-cache is installed.
    pub home: PathBuf,
    pub folder: &'a Folder,
}

impl Scripts<'_> {
    fn python(&self, vars: &Vars, script: &str) -> Command {
        let mut command = vars.command("python3", self.folder.checkout());
        command.arg("-I").arg(self.home.join("tt-gen").join(script));
        command
    }

    fn generator(&self, vars: &Vars, step: &str) -> Command {
        let mut command = self.python(vars, "gen.py");
        command.arg("--root").arg(self.folder.checkout()).arg(step);
        command
    }

    fn staging(&self, vars: &Vars, step: &str) -> Command {
        let mut command = self.python(vars, "stage.py");
        command.arg("--gen").arg(self.folder.path()).arg(step);
        command
    }

    /// The generated files must fit the sources and this version of tt-cache: keys of an old graph are wrong.
    pub async fn check_graph(&self, vars: &Vars) -> bool {
        succeeds(self.generator(vars, "prerun").status().await)
    }

    /// The checksums of toolchains and lockfile parts that the tasks have as inputs.
    pub fn fingerprint(&self, vars: &Vars, log: &Path) -> io::Result<Child> {
        self.generator(vars, "fingerprint").stderr(File::create(log)?).spawn()
    }

    /// Decides which tasks must not be cached in this run, such as those that could read a secret.
    pub async fn find_uncached(&self, vars: &Vars) -> bool {
        succeeds(self.generator(vars, "taint").status().await)
    }

    /// Whether this run may write: not when the checkout has files that Git does not know. `None` when it cannot tell.
    pub async fn checkout_may_write(&self, vars: &Vars) -> Option<bool> {
        match self.generator(vars, "clean-check").status().await.ok()?.code()? {
            0 => Some(true),
            10 => Some(false),
            _ => None,
        }
    }

    /// Tasks that built outputs which may not be stored, and that this run did not expect.
    pub async fn has_new_refusals(&self, vars: &Vars) -> bool {
        let output = self.generator(vars, "new-refusals").stderr(Stdio::inherit()).output().await;
        output.is_ok_and(|output| !output.stdout.trim_ascii().is_empty())
    }

    /// Remembers the refusals of this run by the inputs of each task, from the plan of Turborepo.
    pub async fn remember_refusals(&self, vars: &Vars, plan: &Path) -> bool {
        succeeds(self.generator(vars, "memorize").arg(plan).status().await)
    }

    /// Like [`Self::find_uncached`], with the refusals of earlier runs that had the same inputs.
    pub async fn recall_refusals(&self, vars: &Vars, plan: &Path) -> bool {
        succeeds(self.generator(vars, "recall").arg(plan).status().await)
    }

    /// Around `pnpm install`: what it builds is no file of the user.
    pub async fn note_installed(&self, vars: &Vars, when: &str) -> bool {
        succeeds(self.staging(vars, "installed").arg(when).status().await)
    }

    /// Checks the outputs of the tasks that succeeded, and copies them to their real places when `publish` is set.
    pub async fn check_outputs(&self, vars: &Vars, report: &Path, publish: bool) -> io::Result<ExitStatus> {
        self.staging(vars, "check").arg("--run").arg(report).args(publish.then_some("--materialize")).status().await
    }
}

fn succeeds(status: io::Result<ExitStatus>) -> bool {
    status.is_ok_and(|status| status.success())
}

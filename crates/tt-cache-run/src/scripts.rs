use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use tokio::process::{Child, Command};

use crate::{Vars, folder::Folder};

/// The steps of the generator, which is still in Python.
pub struct Scripts<'a> {
    /// Where tt-cache is installed.
    pub home: PathBuf,
    pub folder: &'a Folder,
}

impl Scripts<'_> {
    fn generator(&self, vars: &Vars, step: &str) -> Command {
        let mut command = vars.command("python3", self.folder.checkout());
        command.arg("-I").arg(self.home.join("tt-gen/gen.py")).arg("--root").arg(self.folder.checkout()).arg(step);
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
}

fn succeeds(status: io::Result<ExitStatus>) -> bool {
    status.is_ok_and(|status| status.success())
}

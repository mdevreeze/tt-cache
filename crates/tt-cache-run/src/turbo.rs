use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use tokio::process::Command;

use crate::{
    Vars,
    folder::{Folder, json},
    process::{exit_code, within},
};

/// Turborepo in `.turboturbo/`, for the tasks of this run.
pub struct Turbo<'a> {
    /// Where tt-cache is installed.
    pub home: &'a Path,
    pub folder: &'a Folder,
    pub tasks: Vec<String>,
    /// The user's own arguments.
    pub args: Vec<String>,
}

impl Turbo<'_> {
    /// It comes with tt-cache, in the version that the generated files are for.
    fn program(&self) -> PathBuf {
        let manifest = self.folder.manifest();
        self.home.join(format!("libexec/turbo-{}", manifest["turbo"].as_str().unwrap_or_default()))
    }

    fn command(&self, vars: &Vars) -> Command {
        let mut command = vars.command(self.program(), self.folder.path());
        // it starts the tasks with our own `pnpm`
        let mut path = self.home.join("tt-gen/start").into_os_string();
        if let Some(rest) = vars.get("PATH") {
            path.push(":");
            path.push(rest);
        }
        // else it would start a Turborepo that it finds in a `node_modules`
        command.env("PATH", path).args(["--skip-infer", "run"]);
        command
    }

    pub fn is_installed(&self) -> bool {
        self.program().is_file()
    }

    /// For a tt-cache that was built from its sources: the install package has it.
    pub async fn install(&self, vars: &Vars) -> bool {
        let mut script = vars.command(self.home.join("tt-cache/install-turbo.sh"), self.home);
        script.stdout(io::stderr());
        matches!(within(Duration::from_secs(300), &mut script).await, Ok(Some(status)) if status.success()) && self.is_installed()
    }

    /// Runs the tasks, and returns the exit code.
    pub async fn run(&self, vars: &Vars) -> u8 {
        let mut turbo = self.command(vars);
        turbo.args(&self.tasks).arg("--continue=dependencies-successful").args(self.reports()).args(&self.args);
        turbo.status().await.map_or(127, exit_code)
    }

    /// Runs one task (`package#task`) again, whatever the cache has.
    pub async fn rebuild(&self, vars: &Vars, id: &str) {
        let Some((package, task)) = id.split_once('#') else { return };
        let mut turbo = self.command(vars);
        turbo.arg(task).arg(format!("--filter={package}")).args(["--only", "--force"]).args(self.reports());
        let _ = turbo.stdout(io::stderr()).status().await;
    }

    fn reports(&self) -> Vec<&'static str> {
        // a changed configuration for this run, with the tasks that must not be cached
        let changed = self.folder.state().join("run.turbo.json").is_file();
        let own = ["--root-turbo-json", "local/node_modules/state/run.turbo.json"];
        own.into_iter().filter(|_| changed).chain(["--summarize", "--output-logs=new-only"]).collect()
    }

    pub fn plan_file(&self) -> PathBuf {
        self.folder.state().join("dry.json")
    }

    /// Asks Turborepo for the hash and the inputs of every task, and keeps the answer in [`Self::plan_file`]. Without a complete one there is no file.
    pub async fn plan(&self, vars: &Vars, limit: Duration) -> bool {
        let file = self.plan_file();
        let mut turbo = self.command(vars);
        turbo.args(&self.tasks).arg("--dry=json").args(&self.args).stderr(Stdio::null());
        let planned = match File::create(&file) {
            Ok(output) => matches!(within(limit, turbo.stdout(output)).await, Ok(Some(status)) if status.success()),
            Err(_) => false,
        };
        if !planned {
            let _ = fs::remove_file(file);
        }
        planned
    }

    pub fn has_plan(&self) -> bool {
        self.plan_file().is_file()
    }

    /// The names of the artifacts that the planned tasks have in the cache.
    pub fn planned_hashes(&self) -> Vec<String> {
        let plan = json(&self.plan_file());
        plan["tasks"].as_array().into_iter().flatten().filter_map(|task| Some(task["hash"].as_str()?.to_owned())).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::PermissionsExt, time::Instant};

    use super::*;

    /// A checkout with a generated folder. It is also the home of a tt-cache that has a stand-in for Turborepo.
    fn with_turbo(script: &str) -> (tempfile::TempDir, Folder) {
        let dir = tempfile::tempdir().unwrap();
        let folder = Folder::of(dir.path());
        let program = dir.path().join("libexec/turbo-1.2.3");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::create_dir_all(folder.state()).unwrap();
        fs::write(folder.path().join("manifest.json"), r#"{"turbo": "1.2.3"}"#).unwrap();
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        (dir, folder)
    }

    fn turbo(folder: &Folder) -> Turbo<'_> {
        Turbo { home: folder.checkout(), folder, tasks: vec!["build".into(), "test".into()], args: vec!["--filter=x".into(), "--".into(), "-v".into()] }
    }

    #[tokio::test]
    async fn the_users_arguments_come_last() {
        let (_dir, folder) = with_turbo("echo \"$@\" >> calls; exit 3");
        let vars = Vars::inherited();
        assert_eq!(turbo(&folder).run(&vars).await, 3);
        fs::write(folder.state().join("run.turbo.json"), "{}").unwrap();
        turbo(&folder).rebuild(&vars, "@tt-cache/a#build").await;
        let expected = "--skip-infer run build test --continue=dependencies-successful --summarize --output-logs=new-only --filter=x -- -v\n\
                        --skip-infer run build --filter=@tt-cache/a --only --force --root-turbo-json local/node_modules/state/run.turbo.json --summarize --output-logs=new-only\n";
        assert_eq!(fs::read_to_string(folder.path().join("calls")).unwrap(), expected);
    }

    #[tokio::test]
    async fn the_version_of_the_generated_files_with_our_own_pnpm() {
        let (dir, folder) = with_turbo("echo \"$PATH\" > path");
        let mut vars = Vars::inherited();
        vars.set("PATH", "/usr/bin:/bin");
        assert!(turbo(&folder).is_installed());
        assert_eq!(turbo(&folder).run(&vars).await, 0);
        let path = fs::read_to_string(folder.path().join("path")).unwrap();
        assert_eq!(path, format!("{}/tt-gen/start:/usr/bin:/bin\n", dir.path().display()));
        fs::write(folder.path().join("manifest.json"), r#"{"turbo": "1.2.4"}"#).unwrap();
        assert!(!turbo(&folder).is_installed());
    }

    #[tokio::test]
    async fn a_plan() {
        let (_dir, folder) = with_turbo(r#"echo '{"tasks": [{"hash": "a1"}, {"hash": "b2"}, {}]}'"#);
        assert!(turbo(&folder).plan(&Vars::inherited(), Duration::from_secs(10)).await);
        assert_eq!(turbo(&folder).planned_hashes(), ["a1", "b2"]);
    }

    #[tokio::test]
    async fn a_plan_that_fails_or_takes_too_long_is_none() {
        for script in ["echo '{\"tasks\": []}'; exit 1", "echo '{'; sleep 60"] {
            let (_dir, folder) = with_turbo(script);
            let start = Instant::now();
            assert!(!turbo(&folder).plan(&Vars::inherited(), Duration::from_millis(500)).await);
            assert!(!turbo(&folder).has_plan() && start.elapsed() < Duration::from_secs(5), "{script}");
        }
    }
}

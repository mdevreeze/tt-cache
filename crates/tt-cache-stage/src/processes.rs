//! Every process of a build has to end before its outputs are stored, or before the next build starts: what still runs can still write.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
    thread,
    time::{Duration, Instant},
};

use regex::Regex;
use rustix::process::{Pid, Signal, WaitOptions, getpid, kill_process, wait};
use tt_cache_run::Processes;

use crate::log;

/// Servers that a build leaves behind on purpose. They write nothing once the build that used them has returned.
static IDLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"VBCSCompiler|MSBuild(?:\.dll)? .*/nodemode:|turbo(?:\.exe)? .*daemon").expect("a constant"));

/// From now on this process is the parent of every process below it whose own parent ends. So none can hide, also not in a session of its own.
///
/// macOS has nothing like this. There the orphans are found by their session or group, so one that made a session of its own can hide.
pub fn adopt_orphans() {
    #[cfg(target_os = "linux")]
    let _ = rustix::process::set_child_subreaper(Some(getpid()));
}

/// A file with the session of a task as its name, for as long as something of it can run. After a run that was interrupted, only this says which orphans
/// are of the run. See [`adopt_orphans`].
pub struct Session {
    leader: u32,
    file: PathBuf,
}

/// The folder of these files, in the state of the checkout.
pub const SESSIONS: &str = "sessions";

impl Session {
    pub fn note(sessions: &Path, leader: u32) -> Self {
        let file = sessions.join(leader.to_string());
        if !cfg!(target_os = "linux") && fs::create_dir_all(sessions).and_then(|()| fs::write(&file, "")).is_err() {
            log("cannot note the processes of this task: after an interrupted run some may go on");
        }
        Self { leader, file }
    }

    pub fn ids(&self) -> HashSet<i32> {
        i32::try_from(self.leader).into_iter().collect()
    }

    pub fn has_ended(self) {
        let _ = fs::remove_file(self.file);
    }
}

/// sccache starts its server as itself without arguments. `sccache rustc ...` is a compile, and the word can be in any path.
fn is_idle_server(command: &[impl AsRef<str>]) -> bool {
    let command: Vec<_> = command.iter().map(AsRef::as_ref).collect();
    let is_sccache = command.first().is_some_and(|program| program.rsplit('/').next() == Some("sccache"));
    is_sccache && matches!(command[1..], [] | ["--start-server"]) || IDLE.is_match(&command.join(" "))
}

/// The names of the files in a folder that are process ids.
pub fn ids(folder: &Path) -> HashSet<i32> {
    fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|file| file.file_name().to_str()?.parse().ok()).collect()
}

/// The processes of this one that could still write, without the idle servers and what these started. On Linux one that has ended counts until
/// [`wait_for_all`] has taken its exit code: otherwise what looks at this process can still see it.
fn still_running(idle: &Path, sessions: &HashSet<i32>) -> Vec<i32> {
    // these said themselves that they write nothing
    let (idle, processes, mut found) = (ids(idle), Processes::now(), Vec::new());
    let mut look = processes.children(getpid().as_raw_nonzero().get());
    look.extend(processes.orphans(sessions));
    while let Some(pid) = look.pop() {
        if !idle.contains(&pid) && !is_idle_server(&Processes::command(pid)) {
            found.push(pid);
            look.extend(processes.children(pid));
        }
    }
    found
}

/// Waits until every process that this one started has ended, but for idle servers. After `grace` it ends them. No other part of this program
/// may wait for a child meanwhile. `sessions` are the ids of the sessions and groups that it made, for [`Processes::orphans`].
pub fn wait_for_all(idle: &Path, sessions: &HashSet<i32>, grace: Duration) {
    let (mut deadline, mut kills) = (Instant::now() + grace, 0);
    loop {
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        let running = still_running(idle, sessions);
        if running.is_empty() {
            return;
        }
        if Instant::now() > deadline {
            log(&format!("killing {} build process(es) still running after the build returned", running.len()));
            for pid in running.into_iter().filter_map(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
            kills += 1;
            if kills == 3 {
                return;
            }
            deadline = Instant::now() + Duration::from_secs(5);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_servers() {
        let sdk = "/x/sdk/10.0.405/";
        let (dll, program) = (format!("{sdk}MSBuild.dll"), format!("{sdk}MSBuild"));
        for command in [
            &["/x/bin/sccache"][..],
            &["sccache", "--start-server"],
            &["/x/turbo", "--skip-infer", "daemon"],
            &["/x/dotnet", &dll, "/noautoresponse", "/nologo", "/nodemode:1", "/nodeReuse:true"],
            &[&program, "/nologo", "/nodemode:8"],
            &["/x/dotnet", "exec", "/x/VBCSCompiler.dll"],
        ] {
            assert!(is_idle_server(command), "{command:?}");
        }
        for command in [
            &["sccache", "rustc", "a.rs"][..],
            &["cat", "/x/sccache/log"],
            &["bash", "/x/sccache-wrap/sccache", "rustc"],
            &["/x/sccache-dist"],
            &[""],
            &["/x/dotnet", &dll, "-restore", "A.csproj"],
            &[&program, "A.csproj"],
            &["/x/MyMSBuilder", "/a"],
        ] {
            assert!(!is_idle_server(command), "{command:?}");
        }
    }
}

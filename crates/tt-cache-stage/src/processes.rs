//! Every process of a build has to end before its outputs are stored, or before the next build starts: what still runs can still write.

use std::{
    collections::HashSet,
    fs,
    path::Path,
    sync::LazyLock,
    thread,
    time::{Duration, Instant},
};

use regex::Regex;
use rustix::process::{Pid, Signal, WaitOptions, getpid, kill_process, set_child_subreaper, wait};

use crate::log;

/// Servers that a build leaves behind on purpose. They write nothing once the build that used them has returned.
static IDLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"VBCSCompiler|MSBuild(?:\.dll)? .*/nodemode:|turbo(?:\.exe)? .*daemon").expect("a constant"));

/// From now on this process is the parent of every process below it whose own parent ends. So none can hide, also not in a session of its own.
pub fn adopt_orphans() {
    let _ = set_child_subreaper(Some(getpid()));
}

fn children(pid: i32) -> Vec<i32> {
    let threads = fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
    let lists = threads.filter_map(|thread| fs::read_to_string(thread.path().join("children")).ok());
    lists.flat_map(|list| list.split_whitespace().filter_map(|pid| pid.parse().ok()).collect::<Vec<_>>()).collect()
}

/// sccache starts its server as itself without arguments. `sccache rustc ...` is a compile, and the word can be in any path.
fn is_idle_server(command: &[&str]) -> bool {
    let is_sccache = command.first().is_some_and(|program| program.rsplit('/').next() == Some("sccache"));
    is_sccache && matches!(command[1..], [] | ["--start-server"]) || IDLE.is_match(&command.join(" "))
}

/// Processes that said themselves that they write nothing. Each is a file with its id as the name.
fn registered(idle: &Path) -> HashSet<i32> {
    fs::read_dir(idle).into_iter().flatten().flatten().filter_map(|file| file.file_name().to_str()?.parse().ok()).collect()
}

/// The processes below this one that could still write, without the idle servers and what these started. One that has ended counts until
/// [`wait_for_all`] has taken its exit code: otherwise what looks at this process can still see it.
fn still_running(idle: &Path) -> Vec<i32> {
    let (registered, mut found, mut look) = (registered(idle), Vec::new(), children(getpid().as_raw_nonzero().get()));
    while let Some(pid) = look.pop() {
        let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        let command = String::from_utf8_lossy(&command);
        if !registered.contains(&pid) && !is_idle_server(&command.trim_end_matches('\0').split('\0').collect::<Vec<_>>()) {
            found.push(pid);
            look.extend(children(pid));
        }
    }
    found
}

/// Waits until every process that this one started has ended, but for idle servers. After `grace` it ends them. No other part of this program
/// may wait for a child meanwhile.
pub fn wait_for_all(idle: &Path, grace: Duration) {
    let (mut deadline, mut kills) = (Instant::now() + grace, 0);
    loop {
        while matches!(wait(WaitOptions::NOHANG), Ok(Some(_))) {}
        let running = still_running(idle);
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

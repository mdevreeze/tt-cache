//! What the system knows about processes.

use std::collections::HashSet;

pub use system::Processes;

/// Also true when it belongs to someone else, or has ended and nobody asked how.
pub fn exists(pid: u32) -> bool {
    use rustix::{io::Errno, process};
    let pid = i32::try_from(pid).ok().and_then(process::Pid::from_raw);
    pid.is_some_and(|pid| !matches!(process::test_kill_process(pid), Err(Errno::SRCH)))
}

#[cfg(target_os = "linux")]
mod system {
    use std::fs;

    use super::HashSet;

    pub struct Processes;

    impl Processes {
        pub fn now() -> Self {
            Self
        }

        /// The processes that this one started and that still belong to it.
        pub fn children(&self, pid: i32) -> Vec<i32> {
            let threads = fs::read_dir(format!("/proc/{pid}/task")).into_iter().flatten().flatten();
            let lists = threads.filter_map(|thread| fs::read_to_string(thread.path().join("children")).ok());
            lists.flat_map(|list| list.split_whitespace().filter_map(|pid| pid.parse().ok()).collect::<Vec<_>>()).collect()
        }

        /// Nobody: on Linux a process can ask to become the parent of these, and tt-cache does.
        pub fn orphans(&self, _sessions: &HashSet<i32>) -> Vec<i32> {
            Vec::new()
        }

        /// The program and its arguments. Nothing when it has ended.
        pub fn command(pid: i32) -> Vec<String> {
            let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let command = String::from_utf8_lossy(&command);
            command.strip_suffix('\0').map(|command| command.split('\0').map(str::to_owned).collect()).unwrap_or_default()
        }
    }
}

#[cfg(target_os = "macos")]
mod system {
    use rustix::process;
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    use super::HashSet;

    /// All of them, with their parents, at one moment.
    pub struct Processes(Vec<(i32, i32)>);

    impl Processes {
        pub fn now() -> Self {
            let mut system = System::new();
            system.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing());
            let number = |pid: Pid| i32::try_from(pid.as_u32()).ok();
            let with_parent = system.processes().iter().filter_map(|(pid, process)| Some((number(*pid)?, number(process.parent()?)?)));
            Self(with_parent.collect())
        }

        /// The processes that this one started and that still belong to it.
        pub fn children(&self, pid: i32) -> Vec<i32> {
            self.0.iter().filter(|(_, parent)| *parent == pid).map(|(child, _)| *child).collect()
        }

        /// Those of these sessions or groups whose own parent has ended.
        pub fn orphans(&self, sessions: &HashSet<i32>) -> Vec<i32> {
            let is_in = |pid: i32| {
                let pid = process::Pid::from_raw(pid);
                let of = [process::getsid(pid), process::getpgid(pid)];
                of.into_iter().flatten().any(|leader| sessions.contains(&leader.as_raw_nonzero().get()))
            };
            self.children(1).into_iter().filter(|pid| is_in(*pid)).collect()
        }

        /// The program and its arguments. Nothing when it has ended.
        pub fn command(pid: i32) -> Vec<String> {
            let Ok(pid) = u32::try_from(pid).map(Pid::from_u32) else {
                return Vec::new();
            };
            let mut system = System::new();
            system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always));
            let command = system.process(pid).map(|process| process.cmd()).unwrap_or_default();
            command.iter().map(|part| part.to_string_lossy().into_owned()).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        process::{Command, id},
        thread::sleep,
        time::Duration,
    };

    use super::*;

    #[test]
    fn a_child_and_its_command() {
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let pid = i32::try_from(child.id()).unwrap();
        for _ in 0..100 {
            // until then it is a copy of this program
            if Processes::command(pid) == ["sleep", "60"] {
                break;
            }
            sleep(Duration::from_millis(20));
        }
        assert_eq!(Processes::command(pid), ["sleep", "60"]);
        assert!(Processes::now().children(i32::try_from(id()).unwrap()).contains(&pid));
        assert!(exists(child.id()) && exists(1), "also one of another user");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!exists(child.id()) && Processes::command(pid).is_empty());
        assert!(!exists(0) && !exists(u32::MAX));
    }

    /// On Linux they come to a process that asked for them.
    #[test]
    #[cfg(target_os = "macos")]
    fn whose_parent_has_ended() {
        use std::{os::unix::process::CommandExt, process::Stdio};
        let script = ["-c", "sleep 60 >/dev/null & echo $!"];
        let child = Command::new("sh").args(script).process_group(0).stdout(Stdio::piped()).spawn().unwrap();
        let group = i32::try_from(child.id()).unwrap();
        let orphan: i32 = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap().trim().parse().unwrap();
        assert_eq!(Processes::now().orphans(&HashSet::from([group])), [orphan]);
        assert!(Processes::now().orphans(&HashSet::new()).is_empty());
        Command::new("kill").arg(orphan.to_string()).status().unwrap();
    }
}

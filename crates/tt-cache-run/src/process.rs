use std::{io, os::unix::process::ExitStatusExt, process::ExitStatus, time::Duration};

use rustix::process::{Pid, Signal, kill_process_group};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

/// As a shell reports it.
pub fn exit_code(status: ExitStatus) -> u8 {
    let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    u8::try_from(code).unwrap_or(1)
}

/// Runs a program for at most `limit`, and ends it with everything that it started. `None` when it took longer.
pub async fn within(limit: Duration, command: &mut Command) -> io::Result<Option<ExitStatus>> {
    let mut child = command.process_group(0).spawn()?;
    let mut group = Group(child.id().and_then(|id| Pid::from_raw(i32::try_from(id).ok()?)));
    if let Ok(status) = timeout(limit, child.wait()).await {
        group.0 = None;
        return status.map(Some);
    }
    group.end(Signal::TERM);
    if timeout(Duration::from_secs(1), child.wait()).await.is_err() {
        group.end(Signal::KILL);
        sleep(Duration::from_millis(10)).await;
    }
    group.0 = None;
    Ok(None)
}

/// Also ends when nobody waits for it any more.
struct Group(Option<Pid>);

impl Group {
    fn end(&self, signal: Signal) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, signal);
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.end(Signal::TERM);
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Instant};

    use super::*;

    #[tokio::test]
    async fn a_program_that_hangs_ends_with_its_children() {
        let dir = tempfile::tempdir().unwrap();
        let start = Instant::now();
        let hangs =
            within(Duration::from_millis(300), Command::new("sh").current_dir(dir.path()).args(["-c", "sleep 60 & echo $! > pid; wait"])).await;
        assert!(hangs.unwrap().is_none() && start.elapsed() < Duration::from_secs(5));
        let child = fs::read_to_string(dir.path().join("pid")).unwrap();
        // nobody may have collected it yet
        let ended = || fs::read_to_string(format!("/proc/{}/stat", child.trim())).map_or(true, |stat| stat.contains(") Z "));
        for _ in 0..50 {
            if ended() {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
        panic!("the child still runs");
    }

    #[tokio::test]
    async fn exit_codes() {
        for (script, code) in [("exit 7", 7), ("kill -TERM $$", 143)] {
            let status = within(Duration::from_secs(5), Command::new("sh").args(["-c", script])).await.unwrap().unwrap();
            assert_eq!(exit_code(status), code);
        }
    }
}

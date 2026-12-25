use std::{
    fmt, fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use rustix::process::{Pid, Signal, kill_process};

use crate::job::Job;

/// A running service, known by its process id.
pub struct Service(u32);

impl Service {
    pub fn of(pid: u32) -> Self {
        Self(pid)
    }

    pub fn parse(name: &str) -> Option<Self> {
        name.strip_prefix("tt-service-")?.parse().ok().filter(|&pid| pid > 1).map(Self)
    }

    pub fn log(&self, job: &Job) -> PathBuf {
        job.dir.join(format!("{self}.log"))
    }

    /// Waits a moment for it: its log is complete only when it is gone.
    pub fn stop(&self) {
        let pid = i32::try_from(self.0).ok().and_then(Pid::from_raw);
        let Some(pid) = pid.filter(|_| self.is_running()) else { return };
        let _ = kill_process(pid, Signal::TERM);
        let end = Instant::now() + Duration::from_secs(3);
        while self.is_running() && Instant::now() < end {
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// And still our service: a process id can be used again.
    fn is_running(&self) -> bool {
        fs::read(format!("/proc/{}/cmdline", self.0)).is_ok_and(|line| line.ends_with(b"\0service\0serve\0"))
    }
}

impl fmt::Display for Service {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tt-service-{}", self.0)
    }
}

/// True also when it belongs to someone else.
pub fn exists(pid: u32) -> bool {
    PathBuf::from(format!("/proc/{pid}")).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(Service::parse(&Service::of(42).to_string()).unwrap().0, 42);
        for bad in ["", "tt-service-", "tt-service-1", "tt-service--5", "tt-service-0", "tt-turbo-ab"] {
            assert!(Service::parse(bad).is_none(), "{bad}");
        }
        assert!(!Service::of(std::process::id()).is_running(), "this test is no service");
    }
}

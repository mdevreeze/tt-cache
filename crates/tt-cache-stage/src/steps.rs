use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{self, PipeReader, Read, Write},
    path::Path,
    process::Stdio,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    process::Pid,
};
use tt_cache_run::exit_code;

use crate::{
    Checkout,
    error::Result,
    processes::{self, SESSIONS, Session},
    redact::Redactor,
    signals::Signals,
};

/// A longer line is cut.
const LONGEST_LINE: usize = 1 << 20;
/// For what is still in the pipe after a build. An idle server could go on forever.
const REST: Duration = Duration::from_secs(10);

/// Runs the steps of a task in a session of their own, and waits for every process that they start. Returns the exit code. What they print goes to
/// our output without its secrets, because Turborepo keeps it as the log of the task.
pub fn run(checkout: &Checkout, folder: &Path, steps: &[String], env: &BTreeMap<OsString, OsString>, signals: &Signals) -> Result<u8> {
    signals.check()?;
    let (output, to) = io::pipe()?;
    let mut shell = checkout.command(&checkout.settings.program, folder);
    shell.env_clear().envs(env).args(["stage", "session", "sh", "-c"]).arg(steps.join(" && "));
    let mut child = shell.stdin(Stdio::null()).stdout(to.try_clone()?).stderr(to).spawn()?;
    let session = Session::note(&checkout.state(SESSIONS), child.id());
    // it holds the other end of the pipe
    drop(shell);
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| copy_without_secrets(output, &done));
        signals.pass_to(i32::try_from(child.id()).ok().and_then(Pid::from_raw));
        let status = child.wait();
        processes::wait_for_all(&checkout.state("idle"), &session.ids(), checkout.settings.grace);
        session.has_ended();
        signals.pass_to(None);
        done.store(true, Ordering::Relaxed);
        Ok(exit_code(status?))
    })
}

/// Ends with the output, or once the build is `done` and nothing more comes: an idle server can keep the pipe open.
fn copy_without_secrets(mut output: PipeReader, done: &AtomicBool) {
    let (mut redactor, mut rest, mut part) = (Redactor::default(), Vec::new(), vec![0; 64 << 10]);
    let mut print = |lines: &[u8]| {
        let mut to = io::stdout().lock();
        for line in lines.split_inclusive(|byte| *byte == b'\n') {
            let _ = to.write_all(&redactor.line(line));
        }
        let _ = to.flush();
    };
    let mut ends: Option<Instant> = None;
    loop {
        let was_done = done.load(Ordering::Relaxed);
        if was_done && *ends.get_or_insert_with(|| Instant::now() + REST) < Instant::now() {
            break;
        }
        let wait = Timespec::try_from(Duration::from_millis(100)).ok();
        let ready = poll(&mut [PollFd::new(&output, PollFlags::IN)], wait.as_ref());
        if ready.is_err() || ready == Ok(0) {
            if was_done {
                break;
            }
            continue;
        }
        match output.read(&mut part) {
            Ok(0) => break,
            Ok(n) => rest.extend(&part[..n]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
        let mut end = rest.iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
        if rest.len() - end > LONGEST_LINE {
            rest.push(b'\n');
            end = rest.len();
        }
        print(&rest[..end]);
        rest.drain(..end);
    }
    print(&rest);
}

//! One lock for each checkout: everything that writes `.turboturbo/` holds it. The lock is on the folder itself, which nobody removes.

use std::{fs, io, os::unix::process::CommandExt, path::Path, process::Command};

use nix::sys::signal::{SigSet, Signal as NixSignal};
use rustix::{
    fs::{FlockOperation, flock},
    process::{Pid, getpgrp},
    termios::{isatty, tcgetpgrp, tcsetpgrp},
};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use tt_cache_run::exit_code;

use crate::{
    Checkout,
    dir::Dir,
    error::Result,
    inplace,
    processes::{self, SESSIONS},
    signals::Signals,
};

/// The program that runs under the lock has the path of the folder in this variable.
pub const LOCKED: &str = "TT_CACHE_LOCKED";

/// Runs a program under the lock of the checkout, and returns its exit code. The program and everything that it starts are a group of processes, which gets
/// the signals of this one. The lock goes when all of them have ended, so an interrupted run leaves nothing that writes while the next one works.
pub fn run(checkout: &Checkout, mut command: Command) -> Result<u8> {
    let folder = Dir::open(checkout.folder.path())?;
    if flock(&folder, FlockOperation::NonBlockingLockExclusive).is_err() {
        eprintln!("tt-cache: another tt-cache run holds {}: waiting ...", checkout.folder.path().display());
        rustix::io::retry_on_intr(|| flock(&folder, FlockOperation::LockExclusive))?;
    }
    inplace::set_killed_aside(checkout)?;
    let (idle, sessions) = (checkout.state("idle"), checkout.state(SESSIONS));
    forget_ids(&idle)?;
    forget_ids(&sessions)?;

    let signals = Signals::listen(&[SIGTERM, SIGINT, SIGHUP])?;
    processes::adopt_orphans();
    let terminal = Terminal::ours();
    let mut child = command.env(LOCKED, checkout.folder.path()).env("TT_CACHE_IDLE_DIR", &idle).process_group(0).spawn()?;
    let group = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
    if let (Some(terminal), Some(group)) = (&terminal, group) {
        // Ctrl-C reaches it directly
        terminal.give_to(group);
    }
    signals.pass_to(group);
    let status = child.wait();
    let mut sessions = processes::ids(&sessions);
    sessions.extend(group.map(|group| group.as_raw_nonzero().get()));
    processes::wait_for_all(&idle, &sessions, checkout.settings.grace);
    inplace::adopt_interrupted(checkout);
    drop(terminal);
    Ok(exit_code(status?))
}

/// The process ids of an earlier run mean nothing now.
fn forget_ids(folder: &Path) -> io::Result<()> {
    if folder.is_symlink() {
        return Ok(());
    }
    let files = fs::read_dir(folder).into_iter().flatten().flatten();
    files.filter(|file| file.file_name().to_str().is_some_and(|name| name.parse::<u32>().is_ok())).try_for_each(|file| fs::remove_file(file.path()))
}

/// The terminal of this process, when it is the one in front. It comes back at the end.
struct Terminal(Pid);

impl Terminal {
    fn ours() -> Option<Self> {
        let stdin = io::stdin();
        (isatty(&stdin) && tcgetpgrp(&stdin).is_ok_and(|front| front == getpgrp())).then(|| Self(getpgrp()))
    }

    fn give_to(&self, group: Pid) {
        // otherwise the kernel stops a process that is not in front and asks for the terminal
        let _ = SigSet::from(NixSignal::SIGTTOU).thread_block();
        let _ = tcsetpgrp(io::stdin(), group);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.give_to(self.0);
    }
}

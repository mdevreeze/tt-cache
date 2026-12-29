//! `tt-cache stage`: the steps of [`tt_cache_stage`]. The generated tasks call these, and nobody else needs to.

use std::{
    ffi::OsStr,
    fs,
    os::unix::process::CommandExt,
    path::Path,
    process::{Command, ExitCode},
    time::Duration,
};

use tt_cache_run::{Folder, Vars};
use tt_cache_stage::{Checkout, Error, LOCKED, Limits, Settings, Task};

use crate::env::Env;

pub fn limits(env: &Env) -> Limits {
    let usual = Limits::default();
    Limits { depth: env.number("TT_CACHE_ARCHIVE_DEPTH", usual.depth), bytes: env.number("TT_CACHE_ARCHIVE_BUDGET", usual.bytes) }
}

/// `folder` is the `.turboturbo` of the checkout.
pub fn open(folder: &Path, vars: &Vars) -> Result<Checkout, String> {
    let env = Env::from_vars(vars.iter());
    let settings = Settings {
        program: std::env::current_exe().map_err(|e| e.to_string())?,
        limits: limits(&env),
        grace: Duration::try_from_secs_f64(env.number("TT_CACHE_PG_WAIT", 60.0)).unwrap_or_default(),
    };
    Checkout::open(folder, vars, settings).map_err(|e| format!("{}: {e}", folder.display()))
}

/// Says what went wrong. 3 is an artifact that has to be built again.
pub fn exit_code(result: Result<u8, Error>) -> u8 {
    let (code, kind, why) = match result {
        Ok(code) => return code,
        Err(Error::Stopped(signal)) => return u8::try_from(128 + signal).unwrap_or(1),
        Err(Error::Invalid(why)) => (3, "INVALID", why),
        Err(Error::Fatal(why) | Error::Refused(why)) => (1, "FATAL", why),
    };
    eprintln!("tt-stage: {kind}: {why}");
    code
}

/// `None` when it was called the wrong way.
pub fn run(args: &[&str]) -> Option<ExitCode> {
    let (folder, step) = match args {
        ["version"] => {
            println!("{}", tt_cache_stage::VERSION);
            return Some(ExitCode::SUCCESS);
        }
        ["session", program, args @ ..] => {
            // MSBuild and others look at the session, and Ctrl-C must not reach a build past the program that started it
            let _ = rustix::process::setsid();
            eprintln!("tt-stage: cannot start {program}: {}", Command::new(program).args(args).exec());
            return Some(ExitCode::from(127));
        }
        [folder, step @ ..] => (Path::new(folder), step),
        [] => return None,
    };
    let checkout = match open(folder, &Vars::inherited()) {
        Ok(checkout) => checkout,
        Err(why) => return Some(exit_code(Err(Error::Fatal(why))).into()),
    };
    let done = |result: Result<(), Error>| result.map(|()| 0);
    let result = match step {
        // it would fail, or worse: make something else and store it
        ["run", project, task] if checkout.folder.is_not_installed() => {
            Err(Error::Fatal(format!("{project} {task}: not in the cache after all, and the JavaScript packages are not installed")))
        }
        ["run", project, task] => Task::new(project, task).and_then(|task| tt_cache_stage::run_task(&checkout, &task)),
        ["programs", work, shared] => done(tt_cache_stage::take_programs(&checkout, work.as_ref(), shared.as_ref())),
        ["lockfiles", "save", work] => done(tt_cache_stage::save_lockfiles(&checkout, work.as_ref())),
        ["lockfiles", "check", work] => done(tt_cache_stage::check_lockfiles(&checkout, work.as_ref())),
        ["installed", "before"] => done(tt_cache_stage::before_install(&checkout)),
        ["installed", "after"] => done(tt_cache_stage::after_install(&checkout)),
        ["check", report, rest @ ..] => {
            tt_cache_stage::check_report(&checkout, report.as_ref(), rest.contains(&"--materialize")).map(|fine| if fine { 0 } else { 3 })
        }
        ["hold", program, args @ ..] => {
            let mut command = Command::new(program);
            command.args(args);
            tt_cache_stage::hold(&checkout, command)
        }
        _ => return None,
    };
    Some(exit_code(result).into())
}

/// `gen`, `run` and `verify` write in `.turboturbo/`, so one of them works at a time. `None` when this process runs under the lock. Otherwise this program
/// ran again under it, and this is its exit code.
pub fn under_lock(folder: &Folder, args: &[String]) -> Result<Option<u8>, String> {
    if std::env::var_os(LOCKED).is_some_and(|held| held == OsStr::new(folder.path())) {
        return Ok(None);
    }
    // before the first `gen` it is not there
    fs::create_dir_all(folder.path()).map_err(|e| format!("cannot create {}: {e}", folder.path().display()))?;
    let checkout = open(folder.path(), &Vars::inherited())?;
    let mut command = Command::new(&checkout.settings.program);
    command.args(args);
    Ok(Some(exit_code(tt_cache_stage::hold(&checkout, command))))
}

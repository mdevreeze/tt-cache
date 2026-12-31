use std::{
    fs, io,
    path::Path,
    process::{Command, Stdio},
};

use serde::Deserialize;

use crate::{
    Checkout,
    checkout::Task,
    error::{Result, stop},
    log,
};

/// What `cargo build --message-format=json` prints about something that it built, or that was up to date.
#[derive(Deserialize)]
struct Message {
    reason: String,
    executable: Option<String>,
    target: Target,
}

#[derive(Deserialize)]
struct Target {
    kind: Vec<String>,
}

/// A step of a cargo build. Copies the programs that this build made from the shared build folder to the folder of the
/// task. Cargo names them in `cargo.json`, so an old program of another build is not taken. One that is no declared output is an error: it would be missing
/// in the cache.
pub fn take_programs(checkout: &Checkout, work: &Path, shared: &Path) -> Result<()> {
    let work = work.canonicalize()?;
    let below = work.strip_prefix(checkout.folder.local().join("pkgs")).ok();
    let Some(name) = below.and_then(|path| path.iter().next()?.to_str()) else { stop!(Fatal, "{} is no work folder", work.display()) };
    let task = Task::new(name, "build")?;
    let project = checkout.project(name)?;
    let outputs: Vec<_> = project.outputs(&task.name).iter().map(|glob| glob.text.as_str()).collect();
    let shared = shared.canonicalize()?;
    let file_name = |path: &str| path.rsplit('/').next().unwrap_or(path).to_owned();

    let mut made = Vec::new();
    let messages = fs::read(work.join("cargo.json"))?;
    // a macro can print to the same place
    for message in messages.split(|byte| *byte == b'\n').filter_map(|line| serde_json::from_slice::<Message>(line).ok()) {
        let Some(program) = message.executable else { continue };
        if message.reason != "compiler-artifact" || message.target.kind != ["bin"] {
            continue;
        }
        let name = file_name(&program);
        let output = outputs.iter().find(|output| file_name(output) == name);
        // debug/, or <target>/debug/ when the build names a target
        let folder = Path::new(&program).canonicalize()?;
        let folder = folder.parent().and_then(|folder| folder.strip_prefix(&shared).ok());
        let is_expected = folder.is_some_and(|folder| folder.ends_with("debug") && folder.iter().count() <= 2);
        let Some(output) = output.filter(|_| is_expected) else { stop!(Fatal, "{name}: cargo produced {program}, which is not a declared output") };
        let to = work.join(output);
        fs::create_dir_all(to.parent().unwrap_or(&work))?;
        copy_with_times(Path::new(&program), &to)?;
        made.push(name);
    }
    made.sort_unstable();
    let mut missing: Vec<_> = outputs.iter().map(|output| file_name(output)).filter(|name| !made.contains(name)).collect();
    missing.sort_unstable();
    let missing = if missing.is_empty() { String::new() } else { format!(" (not built, required-features: {})", missing.join(", ")) };
    let made = if made.is_empty() { "no binaries".to_owned() } else { made.join(", ") };
    log(&format!("{}: cargo produced {made}{missing}", task.project));
    Ok(())
}

/// On macOS a program has no debug information, but a list of the object files that do, by their full paths. Nobody can map these, and a program that names
/// its folder is not used in another one. The program in the shared build folder keeps the list.
fn without_debug_map(program: &Path) {
    // it also signs the program again, without which macOS does not start it
    let output = Command::new("/usr/bin/strip").arg("-S").arg(program).stdin(Stdio::null()).output();
    if !output.is_ok_and(|output| output.status.success()) {
        log(&format!("cannot strip {}: it is not used in other folders", program.display()));
    }
}

fn copy_with_times(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    if cfg!(target_os = "macos") {
        without_debug_map(to);
    }
    let meta = fs::metadata(from)?;
    fs::File::open(to)?.set_times(fs::FileTimes::new().set_accessed(meta.accessed()?).set_modified(meta.modified()?))
}

//! The check of a compile's output files when our MSBuild task could not be built: a compile in a local run must not write a file that Git tracks.
//! `Protect` in `TtCompileCache.cs` decides the same with the task.

mod generated;
mod path;
mod response;

use std::{
    collections::BTreeSet,
    env,
    ffi::OsString,
    fs,
    os::unix::ffi::OsStringExt,
    path::{Path, PathBuf},
};

use path::{normal, real};

/// We cannot tell what the compiler would write. The text says why, and what to do.
type Unclear = String;

/// One thing that the compiler writes.
struct Write {
    /// The parameter or the option that says so.
    named_by: String,
    /// A folder that gets generated sources, and not a file.
    is_folder: bool,
    path: PathBuf,
}

const TELL: &str = "tt-cache cannot tell whether the compiler would overwrite a file git tracks";
const NOT_COMPILED: &str = "tt-cache did not compile this project";

/// Why this compile must not run. `writes` has a line `<parameter>|<path>` for each output, and `tracked` is the list of [`crate::git::Tracked`].
pub fn check(writes: &Path, tracked: &Path, top: &Path) -> Option<String> {
    let read = |file: &Path| fs::read(file).map_err(|e| format!("{TELL} ({}: {e}): not compiled", file.display()));
    let lists = read(writes).and_then(|writes| Ok((writes, read(tracked)?)));
    let _ = fs::remove_file(writes);
    let (writes, tracked) = match lists {
        Ok(lists) => lists,
        Err(why) => return Some(why),
    };
    let files = tracked.split(|byte| *byte == 0).filter(|name| !name.is_empty());
    let files: BTreeSet<_> = files.map(|name| PathBuf::from(OsString::from_vec(name.to_vec()))).collect();
    let text = String::from_utf8_lossy(&writes);
    let lines: Vec<_> = text.trim_start_matches('\u{feff}').lines().filter_map(|line| line.split_once('|')).collect();
    refusal(&lines, &files, top).err()
}

fn refusal(lines: &[(&str, &str)], files: &BTreeSet<PathBuf>, top: &Path) -> Result<(), String> {
    let project = lines.iter().find(|(name, folder)| *name == "ProjectDirectory" && !folder.is_empty()).map(|(_, folder)| PathBuf::from(folder));
    let project = project.or_else(|| env::current_dir().ok()).unwrap_or_default();
    let (mut writes, mut assembly) = (Vec::new(), None);
    for (name, value) in lines {
        // `<file>[,version=...]`
        let value = if *name == "ErrorLog" { value.split([',', ';']).next().unwrap_or_default() } else { value }.trim();
        if value.is_empty() || matches!(*name, "ProjectDirectory" | "ResponseFiles") {
            continue;
        }
        let path = normal(&project, value);
        if *name == "OutputAssembly" {
            assembly = Some(path.clone());
        }
        writes.push(Write { named_by: format!("Csc {name}"), is_folder: *name == "GeneratedFilesOutputPath", path });
    }
    let responses = lines.iter().filter(|(name, file)| *name == "ResponseFiles" && !file.trim().is_empty()).map(|(_, file)| *file);
    writes.extend(response::writes(responses, &project, assembly).map_err(|why| format!("{TELL}: {why} {NOT_COMPILED}."))?);

    for Write { named_by, is_folder, path } in writes {
        let hit = if is_folder {
            generated::tracked_file(files, &path, top).map_err(|why| format!("{TELL} ({named_by}, {}): {why} {NOT_COMPILED}.", path.display()))?
        } else {
            let real = real(&path);
            [path, real].into_iter().find(|path| files.contains(path))
        };
        if let Some(file) = hit {
            return Err(format!(
                "tt-cache: the compiler would overwrite {}, which git tracks ({named_by}). {NOT_COMPILED} and left the file unchanged. Either write it to an \
                 ignored path, such as obj/, or stop tracking it (git rm --cached, and ignore it). To update the committed file on purpose, run a plain \
                 `dotnet build` with the same configuration.",
                file.display()
            ));
        }
    }
    Ok(())
}

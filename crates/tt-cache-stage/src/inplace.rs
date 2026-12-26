//! A task that builds in the project itself. Its outputs of last time go before it runs, and files of the user in their place stop it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use crate::{
    checkout::{Checkout, Project, Task},
    digests,
    dir::{Dir, Identity, Meta, split},
    error::{Result, stop},
    git, glob,
    ledger::Ledger,
    log,
    outputs::{all, link_text, matching, refuse_links, target_inside},
};

pub type Files = BTreeMap<String, Identity>;

/// The files at the outputs of a task now. Links do not count.
pub fn files_at(checkout: &Checkout, project: &Project, task: &str) -> Result<Files> {
    let found = all(&checkout.open_root()?, project.outputs(task))?;
    Ok(found.into_iter().filter(|(_, meta)| meta.is_file()).map(|(path, meta)| (path, meta.id)).collect())
}

/// The same, with the links.
pub fn everything_at(checkout: &Checkout, project: &Project, task: &str) -> Result<Files> {
    Ok(all(&checkout.open_root()?, project.outputs(task))?.into_iter().map(|(path, meta)| (path, meta.id)).collect())
}

/// Before the build: removes what the last one left, and refuses links and files of the user.
pub fn prepare(checkout: &Checkout, project: &Project, task: &Task) -> Result<()> {
    remove_links(checkout, task)?;
    let roots = glob::roots(project.outputs(&task.name));
    roots.iter().try_for_each(|root| refuse_links(checkout, root, &BTreeSet::new()))?;
    git::refuse_owned(checkout, &roots)
}

/// First of all, because the task would be refused for the links that it made itself.
fn remove_links(checkout: &Checkout, task: &Task) -> Result<()> {
    let root = checkout.open_root()?;
    Ledger::open(checkout, |ledger| {
        let links: Vec<_> = ledger.links_of(task, &root).into_iter().collect();
        let owned = git::owned(checkout, &links)?;
        for link in links.iter().filter(|link| !owned.contains(*link)) {
            let (folder, name) = split(link);
            if let Some(dir) = root.below(folder)? {
                dir.unlink(name)?;
            }
            ledger.forget(link);
        }
        Ok(())
    })
}

/// Removes the files that tt-cache made for this task last time, so that it starts like a build in a clean checkout. A file that somebody changed since
/// stays.
pub fn clean(checkout: &Checkout, task: &Task) -> Result<()> {
    let root = checkout.open_root()?;
    Ledger::open(checkout, |ledger| {
        let ours = ledger.paths_of(task);
        let owned = git::owned(checkout, &ours)?;
        for path in &owned {
            log(&format!("{path}: created by tt-cache, but now git-tracked (or not ignored): it is yours, left alone and forgotten"));
        }
        // the identity first, because the bytes take longer, and again right before the file goes
        let same = |path: &str, dir: Option<&Dir>, name: &str| {
            let meta = dir?.meta(name).ok()??;
            (meta.is_file() && ledger.is_same(path, &meta.id)).then_some(())
        };
        let left: Vec<_> = ours.iter().map(String::as_str).filter(|path| !owned.contains(*path)).collect();
        let found = digests::each_file(&root, &left, same);
        let left: Vec<_> = left.into_iter().zip(found).filter_map(|(path, found)| found.map(|()| path)).collect();
        let found = digests::of_files(&root, &left, true);
        let is_ours = |path: &&str| found.get(*path).is_some_and(|(id, digest)| ledger.is_same(path, id) && ledger.has_digest(path, digest));
        let remove: Vec<_> = left.into_iter().filter(is_ours).collect();
        let removed = digests::each_file(&root, &remove, |path, dir, name| match dir {
            Some(dir) if same(path, Some(dir), name).is_some() => dir.unlink(name),
            _ => Ok(()),
        });
        removed.into_iter().collect::<io::Result<()>>()?;
        ours.iter().for_each(|path| ledger.forget(path));
        Ok(())
    })
}

/// Files at the outputs that nobody but the user can have made. The build would write over them, and a copy to put back would be lost when the run
/// is killed. So the task does not run.
pub fn refuse_collisions(checkout: &Checkout, project: &Project, task: &Task, placed: &BTreeSet<String>) -> Result<()> {
    let root = checkout.open_root()?;
    let globs = project.outputs(&task.name);
    let roots = glob::roots(globs);
    let found = all(&root, globs)?;
    let foreign = Ledger::open(checkout, |ledger| Ok(ledger.foreign(task)))?;
    // links inside the outputs are products of a build
    let is_product = |path: &str, meta: &Meta| meta.is_link() && link_text(&root, path).and_then(|text| target_inside(&text, path, &roots)).is_some();
    let is_theirs = |(path, meta): &(&String, &Meta)| !foreign.contains(*path) && !placed.contains(*path) && !is_product(path, meta);
    let hits: Vec<_> = found.iter().filter(is_theirs).map(|(path, _)| path).collect();
    let Some(first) = hits.first() else { return Ok(()) };

    let more = if hits.len() > 1 { format!(" and {} more", hits.len() - 1) } else { String::new() };
    let killed = if killed(checkout, task).exists() { " A run that was killed may have left them." } else { "" };
    let is_hit = |root: &&String| hits.iter().any(|hit| hit.strip_prefix(root.as_str()).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')));
    let roots: Vec<_> = roots.iter().filter(is_hit).map(|root| shell_word(root)).collect();
    let cut = if roots.len() > 5 { " ..." } else { "" };
    stop!(
        Fatal,
        "COLLISION {first}{more}: already in the output folder of {task}, and tt-cache did not create it.{killed} Nothing was built or changed. If this \
         is old build output, delete it and run again: rm -r -- {}{cut}",
        roots[..roots.len().min(5)].join(" ")
    )
}

fn shell_word(text: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c);
    if text.chars().all(is_plain) { text.to_owned() } else { format!("'{}'", text.replace('\'', r#"'"'"'"#)) }
}

/// There while the steps of a task run: the paths at its outputs that are not its own.
fn building(checkout: &Checkout, task: &Task) -> PathBuf {
    checkout.state("building").join(task.file_name())
}

/// The same, of a run that did not live to note what its task wrote.
fn killed(checkout: &Checkout, task: &Task) -> PathBuf {
    checkout.state("killed").join(task.file_name())
}

pub fn note_start(checkout: &Checkout, task: &Task, before: &Files) -> Result<()> {
    let text = serde_json::to_vec(&before.keys().collect::<Vec<_>>()).map_err(io::Error::from)?;
    checkout.local("state/building")?.replace(&task.file_name(), &text)?;
    let _ = fs::remove_file(killed(checkout, task));
    Ok(())
}

/// After the build, also a failed one: what is at its outputs and was not there before is ours. Otherwise the next run would take it for the user's.
pub fn note_created<T>(checkout: &Checkout, project: &Project, task: &Task, before: &BTreeMap<String, T>) -> Result<()> {
    let root = checkout.open_root()?;
    Ledger::open(checkout, |ledger| {
        let (mut files, mut links) = (Vec::new(), BTreeSet::new());
        for glob in project.outputs(&task.name) {
            match matching(&root, glob) {
                Ok(found) => {
                    let new = found.into_iter().filter(|(path, _)| !before.contains_key(path) && !ledger.is_foreign(path, task));
                    for (path, meta) in new {
                        if meta.is_link() {
                            links.insert(path);
                        } else {
                            files.push(path);
                        }
                    }
                }
                // the output folder itself can be a link
                Err(_) => links.extend(Some(glob.root()).filter(|path| link_text(&root, path).is_some()).map(str::to_owned)),
            }
        }
        add_unchanged(ledger, &root, task, &files.iter().map(String::as_str).collect::<Vec<_>>());
        links.iter().try_for_each(|link| ledger.add_link(link, task, &root))
    })?;
    let _ = fs::remove_file(building(checkout, task));
    Ok(())
}

/// Notes the files as ours, but none that changed while it was read.
fn add_unchanged(ledger: &mut Ledger, root: &Dir, task: &Task, files: &[&str]) {
    let read = digests::of_files(root, files, false);
    let paths: Vec<_> = read.keys().map(String::as_str).collect();
    let now = digests::each_file(root, &paths, |_, dir, name| dir?.meta(name).ok()?);
    for ((path, (id, digest)), now) in read.iter().zip(now) {
        if now.is_some_and(|now| now.id == *id) {
            ledger.add(path, task, *id, digest);
        }
    }
}

/// After the build of a developer, on top of what was there. New files are ours, and so are those that were ours and that it wrote again. Only these are
/// read: a build that had nothing to do costs nothing here.
pub fn note_changed(checkout: &Checkout, project: &Project, task: &Task, before: &Files) -> Result<()> {
    let after = files_at(checkout, project, &task.name)?;
    let root = checkout.open_root()?;
    Ledger::open(checkout, |ledger| {
        let is_ours = |path: &str| before.get(path).is_none_or(|old| ledger.is_same(path, old)) && !ledger.is_foreign(path, task);
        let changed: Vec<_> =
            after.iter().filter(|(path, id)| before.get(*path) != Some(id) && is_ours(path)).map(|(path, _)| path.as_str()).collect();
        add_unchanged(ledger, &root, task, &changed);
        Ok(())
    })
}

/// At the start of a run. A task that an earlier run left unfinished may have written its outputs, but the user can have added files since. Nothing is
/// taken for ours, only the message about them says what may have happened.
pub fn set_killed_aside(checkout: &Checkout) -> Result<()> {
    let old: Vec<_> = fs::read_dir(checkout.state("building")).into_iter().flatten().flatten().collect();
    if !old.is_empty() {
        checkout.local("state/killed")?;
    }
    for file in old {
        fs::rename(file.path(), checkout.state("killed").join(file.file_name()))?;
    }
    Ok(())
}

/// At the end of a run, when every process is gone: what an interrupted task wrote is ours.
pub fn adopt_interrupted(checkout: &Checkout) {
    let files = fs::read_dir(checkout.state("building")).into_iter().flatten().flatten();
    for (task, file) in files.filter_map(|file| Some((Task::from_file_name(file.file_name().to_str()?)?, file.path()))) {
        let note = || {
            let before: Vec<String> = serde_json::from_slice(&fs::read(&file)?).map_err(io::Error::from)?;
            let before: BTreeMap<_, _> = before.into_iter().map(|path| (path, ())).collect();
            note_created(checkout, &checkout.project(&task.project)?, &task, &before)
        };
        if let Err(error) = note() {
            log(&format!("{task}: cannot record what the interrupted build wrote ({error})"));
        }
    }
}

/// What was at the outputs of a task before `pnpm install`.
#[derive(Serialize, Deserialize)]
struct Installing {
    project: String,
    task: String,
    before: Files,
}

const INSTALLING: &str = "install.json";

/// Around `pnpm install`: a `prepare` script can build into the outputs of a task. What it makes is ours, as if the task had made it.
pub fn before_install(checkout: &Checkout) -> Result<()> {
    let mut tasks = Vec::new();
    for name in checkout.project_names() {
        let Ok(project) = checkout.project(&name) else { continue };
        for task in project.tasks_with_outputs().filter(|task| project.lang == "js" && project.is_in_place(task)) {
            tasks.push(Installing { project: name.clone(), task: task.to_owned(), before: files_at(checkout, &project, task)? });
        }
    }
    let text = serde_json::to_vec(&tasks).map_err(io::Error::from)?;
    Ok(checkout.local("state")?.replace(INSTALLING, &text)?)
}

pub fn after_install(checkout: &Checkout) -> Result<()> {
    let state = checkout.local("state")?;
    let tasks: Vec<Installing> = serde_json::from_slice(&state.read(INSTALLING)?).map_err(io::Error::from)?;
    for Installing { project, task, before } in tasks {
        note_changed(checkout, &checkout.project(&project)?, &Task::new(&project, &task)?, &before)?;
    }
    Ok(state.unlink(INSTALLING)?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt, symlink};

    use serde_json::json;

    use super::*;
    use crate::checkout::tests::{Sample, task};

    fn sample() -> (Sample, Project, Task) {
        let sample = Sample::new();
        sample.project("a", &json!({ "lang": "js", "outputs": { "build": ["a/dist/**"] }, "modes": { "build": "inplace" } }));
        let project = sample.checkout.project("a").unwrap();
        (sample, project, task("a#build"))
    }

    #[test]
    fn the_next_build_starts_clean_but_keeps_what_the_user_changed() {
        let (sample, project, task) = sample();
        sample.write("a/dist/theirs.js", "1");
        let before = files_at(&sample.checkout, &project, "build").unwrap();
        for name in ["same.js", "edited.js", "replaced.js", "tracked.js"] {
            sample.write(&format!("a/dist/{name}"), "built");
        }
        symlink("same.js", sample.path("a/dist/link.js")).unwrap();
        note_created(&sample.checkout, &project, &task, &before).unwrap();
        sample.write("a/dist/edited.js", "mine!");
        fs::remove_file(sample.path("a/dist/replaced.js")).unwrap();
        sample.write("a/dist/replaced.js", "built");
        sample.git(&["add", "-f", "a/dist/tracked.js"]);
        assert!(prepare(&sample.checkout, &project, &task).unwrap_err().to_string().contains("a/dist/tracked.js is a user-owned file"));
        assert!(!sample.path("a/dist/link.js").is_symlink());
        clean(&sample.checkout, &task).unwrap();
        let left: Vec<_> = files_at(&sample.checkout, &project, "build").unwrap().into_keys().collect();
        assert_eq!(left, ["edited.js", "replaced.js", "theirs.js", "tracked.js"].map(|name| format!("a/dist/{name}")));
        clean(&sample.checkout, &task).unwrap();
        assert!(sample.path("a/dist/edited.js").exists(), "forgotten, so it is the user's for good");
    }

    #[test]
    fn files_of_the_user_stop_the_task() {
        let (sample, project, task) = sample();
        let refused = |placed: &[&str]| {
            let placed = placed.iter().map(|&path| path.to_owned()).collect();
            refuse_collisions(&sample.checkout, &project, &task, &placed).err().map(|e| e.to_string()).unwrap_or_default()
        };
        assert_eq!(refused(&[]), "");
        sample.write("a/dist/x.js", "1");
        assert!(refused(&[]).contains("COLLISION a/dist/x.js: already"));
        assert!(refused(&[]).ends_with("rm -r -- a/dist"));
        assert_eq!(refused(&["a/dist/x.js"]), "");
        sample.write("a/dist/y.js", "1");
        note_start(&sample.checkout, &task, &Files::new()).unwrap();
        set_killed_aside(&sample.checkout).unwrap();
        assert!(refused(&[]).contains("x.js and 1 more") && refused(&[]).contains("A run that was killed"));
    }

    #[test]
    fn an_interrupted_build() {
        let (sample, project, task) = sample();
        sample.write("a/dist/theirs.js", "1");
        note_start(&sample.checkout, &task, &files_at(&sample.checkout, &project, "build").unwrap()).unwrap();
        sample.write("a/dist/half.js", "1");
        adopt_interrupted(&sample.checkout);
        clean(&sample.checkout, &task).unwrap();
        assert!(sample.path("a/dist/theirs.js").exists() && !sample.path("a/dist/half.js").exists());
    }

    #[test]
    fn what_an_install_script_builds() {
        let (sample, project, task) = sample();
        sample.write("a/dist/theirs.js", "1");
        before_install(&sample.checkout).unwrap();
        sample.write("a/dist/theirs.js", "22");
        sample.write("a/dist/new.js", "1");
        after_install(&sample.checkout).unwrap();
        let ino = |name: &str| fs::metadata(sample.path(name)).map(|meta| meta.ino()).ok();
        assert!(ino("a/dist/new.js").is_some());
        clean(&sample.checkout, &task).unwrap();
        assert_eq!(files_at(&sample.checkout, &project, "build").unwrap().into_keys().collect::<Vec<_>>(), ["a/dist/theirs.js"]);
    }

    #[test]
    fn words_for_a_shell() {
        assert_eq!(["a/b-c.d", "a b", "it's", "$x"].map(shell_word), ["a/b-c.d", "'a b'", r#"'it'"'"'s'"#, "'$x'"]);
    }
}

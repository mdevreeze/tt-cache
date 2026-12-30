//! Puts files from artifacts at their real places in the checkout. It never replaces a file that tt-cache did not create.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    convert::Infallible,
};

use crate::{
    artifact::{Artifact, Entry},
    checkout::{Checkout, Restore, Task},
    dir::{Dir, Identity, Meta, split, temporary},
    error::{Error, Result, stop},
    git, glob,
    ledger::Ledger,
    outputs::refuse_links,
    parallel,
};

/// Whether the file at this place is the one of the artifact already.
fn is_there(dir: &Dir, name: &str, meta: &Meta, entry: &Entry) -> bool {
    meta.is_file() && meta.id.size == entry.size && dir.checksum(name).is_ok_and(|digest| digest == entry.digest)
}

/// Copies a file to its place. Returns what the ledger has to know, or nothing when somebody else made a file there meanwhile. `is_new` says that nothing
/// was there. Otherwise the old file is ours.
fn put(artifact: &Artifact, path: &str, entry: &Entry, dir: &Dir, is_new: bool) -> Result<Option<Identity>> {
    let (name, new) = (split(path).1, temporary(split(path).1));
    let (digest, _) = dir.write_new(&new, &mut artifact.file(path)?, entry.mode)?;
    let placed = if digest != entry.digest {
        Err(Error::Invalid(format!("{}: {path} changed while placing it", artifact.task)))
    } else if !is_new {
        dir.rename(&new, name).map(|()| true).map_err(Error::from)
    } else {
        // unlike a rename, this never replaces a file
        match dir.link(&new, name) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.into()),
        }
    };
    let _ = dir.unlink(&new);
    if !placed? {
        return Ok(None);
    }
    match dir.meta(name)?.filter(Meta::is_file) {
        Some(meta) => Ok(Some(meta.id)),
        None => stop!(Fatal, "{path} disappeared while placing it"),
    }
}

/// Gives an in-place task the outputs that it reads, where it reads them. Returns these paths: they are not outputs of that task.
pub fn place(checkout: &Checkout, restores: &[Restore]) -> Result<BTreeSet<String>> {
    let (root, mut placed) = (checkout.open_root()?, BTreeSet::new());
    if restores.is_empty() {
        return Ok(placed);
    }
    Ledger::open(checkout, |ledger| {
        for restore in restores {
            let task = restore.task()?;
            let artifact = Artifact::open(checkout, &task)?;
            let files: BTreeMap<_, _> = artifact.load(true)?.into_iter().filter(|(path, _)| restore.wants(path)).collect();
            // the producer built in place: its links are there, and the copies of them are for others
            let links = ledger.links_of(&task, &root);
            let roots = glob::roots(checkout.project(&task.project)?.outputs(&task.name));
            roots.iter().try_for_each(|path| refuse_links(checkout, path, &links))?;
            git::refuse_owned(checkout, &roots)?;
            placed.extend(files.keys().cloned());
            let owned = git::owned(checkout, &files.keys().collect::<Vec<_>>())?;
            let mut folders = HashMap::new();
            for (path, entry) in files.iter().filter(|(path, _)| !links.contains(*path)) {
                let (folder, name) = split(path);
                if !folders.contains_key(folder) {
                    folders.insert(folder, root.below_or_new(folder, 0o755)?);
                }
                let dir = &folders[folder];
                let old = dir.meta(name)?;
                if old.is_some_and(|old| is_there(dir, name, &old, entry)) {
                    continue;
                }
                if old.is_some_and(|old| owned.contains(path) || !ledger.is_ours(path, dir, &old)) {
                    stop!(
                        Fatal,
                        "COLLISION {path}: exists with different content and tt-cache did not create it: left untouched (remove it, or let {task} \
                         rebuild it)"
                    );
                }
                let Some(id) = put(&artifact, path, entry, dir, old.is_none())? else {
                    stop!(Fatal, "COLLISION {path}: appeared while placing it: left untouched");
                };
                ledger.add(path, &task, id, &entry.digest);
            }
        }
        Ok(placed)
    })
}

#[derive(Default)]
pub struct Published {
    pub written: usize,
    pub same: usize,
    /// The path, and why it was left alone.
    pub collisions: Vec<(String, String)>,
}

enum Outcome {
    Written(Identity),
    Same,
    Collision(String),
}

/// Copies the outputs of these tasks to their real places, as far as that takes nothing from the user.
pub fn publish(checkout: &Checkout, tasks: &[Task]) -> Result<Published> {
    let (root, mut result) = (checkout.open_root()?, Published::default());
    Ledger::open(checkout, |ledger| {
        for task in tasks {
            let artifact = Artifact::open(checkout, task)?;
            // the content was checked before, and `put` compares what it writes with the list
            let files = artifact.load(false)?;
            let tracked = git::tracked(checkout, &files.keys().collect::<Vec<_>>())?;
            let mut folders = HashMap::new();
            for path in files.keys().filter(|path| !tracked.contains(*path)) {
                let folder = split(path).0;
                folders.entry(folder).or_insert_with(|| root.below_or_new(folder, 0o755).map_err(|error| error.to_string()));
            }
            let files: Vec<_> = files.iter().collect();
            // a failure is a result too: the files that were written before it have to be in the ledger
            let outcomes = parallel::each(&files, |(path, entry)| {
                Ok::<_, Infallible>(if tracked.contains(*path) {
                    Ok(Outcome::Collision("git-tracked (owned) file".to_owned()))
                } else {
                    match &folders[split(path).0] {
                        Ok(dir) => publish_file(&artifact, path, entry, dir, ledger),
                        Err(why) => Ok(Outcome::Collision(why.clone())),
                    }
                })
            });
            let mut failure = None;
            for ((path, entry), outcome) in files.into_iter().zip(outcomes.unwrap_or_else(|never| match never {})) {
                match outcome {
                    Ok(Outcome::Written(id)) => {
                        ledger.add(path, task, id, &entry.digest);
                        result.written += 1;
                    }
                    Ok(Outcome::Same) => result.same += 1,
                    Ok(Outcome::Collision(why)) => result.collisions.push((path.clone(), why)),
                    Err(error) => failure = failure.or(Some(error)),
                }
            }
            failure.map_or(Ok(()), Err)?;
        }
        Ok(())
    })?;
    Ok(result)
}

fn publish_file(artifact: &Artifact, path: &str, entry: &Entry, dir: &Dir, ledger: &Ledger) -> Result<Outcome> {
    let name = split(path).1;
    let old = dir.meta(name)?;
    if old.is_some_and(|old| is_there(dir, name, &old, entry)) {
        return Ok(Outcome::Same);
    }
    if old.is_some_and(|old| !ledger.is_ours(path, dir, &old)) {
        return Ok(Outcome::Collision("exists with different content (or is not a plain file)".to_owned()));
    }
    let written = put(artifact, path, entry, dir, old.is_none())?;
    Ok(written.map_or_else(|| Outcome::Collision("appeared while materializing".to_owned()), Outcome::Written))
}

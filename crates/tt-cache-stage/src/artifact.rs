//! The stored outputs of a task: `pkgs/<project>/out/<task>/`, with a list and the files. It is all that Turborepo keeps of a task.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::File,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use tt_cache_model::Digest;

use crate::{
    checkout::{Checkout, Project, Task},
    digests,
    dir::{Dir, Kind, Meta, split},
    error::{Error, Result, stop},
    glob::check_path,
    hash,
    leaks::{Leaks, Opaque, RootMarks, Seen},
    log,
    outputs::{Output, Produced},
    parallel,
    policy::Policy,
    signals::Signals,
};

/// The stored files end in this, so that ESLint, Prettier and editors do not take them for sources.
const END: &str = ".tt-blob";
const VERSION: u32 = 4;
const LIST: &str = "MANIFEST";

#[derive(Serialize, Deserialize)]
struct Manifest {
    v: u32,
    slug: String,
    task: String,
    /// How long the task took.
    ms: u64,
    files: BTreeMap<String, Stored>,
    /// Only for the other tasks of the run that made it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    handoff: bool,
    /// The checkout that built it, when an output names that folder, and the first such output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    named: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Stored {
    sha256: String,
    size: u64,
    mode: u32,
    /// The secret file of the checkout that this is a copy of. Its content is not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    /// The output with the same name and content that is stored for both. A solution build puts a library in the folder of each project that uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    same_as: Option<String>,
    /// Packages that nobody could open, and that the policy allows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    opaque: Vec<Opaque>,
}

/// A checked output of an artifact.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub digest: Digest,
    pub size: u64,
    pub mode: u32,
    /// Where the content is, when it is not stored for this output.
    elsewhere: Option<Elsewhere>,
}

#[derive(Clone, Debug, PartialEq)]
enum Elsewhere {
    Checkout(String),
    Output(String),
}

fn mode_of(is_program: bool) -> u32 {
    if is_program { 0o755 } else { 0o644 }
}

fn leaks(checkout: &Checkout, marks: Option<RootMarks>) -> Result<Leaks> {
    let (root, mut public) = (checkout.open_root()?, Vec::new());
    for path in tt_cache_run::json(&checkout.folder.path().join("manifest.json"))["publicEnv"].as_array().into_iter().flatten() {
        if let Ok(mut file) = open_output(&root, path.as_str().unwrap_or_default()) {
            let (digest, size) = hash::copy(&mut file, &mut std::io::sink())?;
            public.push((size, digest));
        }
    }
    Ok(Leaks { policy: Policy::get(), limits: checkout.settings.limits, public, root: marks })
}

/// The size and the checksum of the secret files that the user lets this task read.
fn secret_sources(checkout: &Checkout, project: &Project, task: &str) -> Result<BTreeMap<String, (u64, Digest)>> {
    let (root, mut sources) = (checkout.open_root()?, BTreeMap::new());
    for path in project.secret_sources(task) {
        if let Ok(mut file) = open_output(&root, path) {
            let (digest, size) = hash::copy(&mut file, &mut std::io::sink())?;
            sources.insert(path.clone(), (size, digest));
        }
    }
    Ok(sources)
}

/// Never through a link.
fn open_output(root: &Dir, path: &str) -> Result<File> {
    let (folder, name) = split(path);
    let open = || -> Result<Option<File>> { root.below(folder)?.map(|dir| Ok(dir.file(name)?)).transpose() };
    match open() {
        Ok(Some(file)) if Meta::of(&file)?.is_file() => Ok(file),
        Ok(Some(_)) => stop!(Fatal, "not a regular file: {path}"),
        Ok(None) => stop!(Refused, "cannot read output {path} without following a link"),
        Err(error) => stop!(Refused, "cannot read output {path} without following a link ({error})"),
    }
}

/// For each output that is a copy of another one: its checksum, and which one that is. Only of the same name, because the search for secrets goes by name
/// too. The first of them is no copy.
fn copies(root: &Dir, files: &[Output]) -> HashMap<String, (Digest, String)> {
    fn alike(file: &Output) -> (&str, u64) {
        (split(&file.path).1, file.meta.id.size)
    }
    let mut count = HashMap::new();
    files.iter().for_each(|file| *count.entry(alike(file)).or_insert(0) += 1);
    let files: Vec<_> = files.iter().filter(|file| count[&alike(file)] > 1).collect();
    let digests = digests::of_files(root, &files.iter().map(|file| file.source()).collect::<Vec<_>>(), false);
    let (mut first, mut copies) = (HashMap::new(), HashMap::new());
    for file in files {
        let Some((_, digest)) = digests.get(file.source()) else { continue };
        let first = *first.entry((split(&file.path).1, digest)).or_insert(&file.path);
        if *first != file.path {
            copies.insert(file.path.clone(), (digest.clone(), first.clone()));
        }
    }
    copies
}

/// What to store, and for whom.
pub struct Capture<'a> {
    pub checkout: &'a Checkout,
    pub project: &'a Project,
    pub task: &'a Task,
    pub produced: Produced<'a>,
    pub milliseconds: u64,
    /// A copy of refused outputs, for the other tasks of this run. It is private, nobody stores it, and it goes at the end of the run.
    pub is_handoff: bool,
    pub signals: &'a Signals,
}

impl Capture<'_> {
    /// Copies the outputs of the task. `Refused` when they hold a secret or a link.
    pub fn store(&self) -> Result<()> {
        let dir = self.checkout.project_dir(&self.task.project)?;
        remove(&dir, &self.task.name)?;
        let stored = self.store_in(&dir);
        if stored.is_err() {
            remove(&dir, &self.task.name)?;
        }
        stored
    }

    fn store_in(&self, dir: &Dir) -> Result<()> {
        let (name, root) = (&self.task.name, self.produced.root);
        let files = self.produced.files(self.project, name)?;
        if files.is_empty() && self.project.must_have_outputs(name) && !(self.is_handoff && self.project.is_read_in_place(name)) {
            let why = "the declared outputs hold nothing this task produced".to_owned();
            return Err(if self.is_handoff { Error::Refused(why) } else { Error::Fatal(why) });
        }
        let is_private = self.is_handoff || self.checkout.is_uncached(self.project, self.task);
        if !is_private {
            let paths: BTreeSet<_> = files.iter().map(|file| file.path.as_str()).collect();
            crate::docs::check(self.checkout, &self.task.project, root, &paths)?;
        }

        let sources = if self.is_handoff { BTreeMap::new() } else { secret_sources(self.checkout, self.project, name)? };
        let (mut stored, mut own) = (BTreeMap::new(), Vec::new());
        for file in files {
            let same_size: Vec<_> = sources.iter().filter(|(_, (size, _))| *size == file.meta.id.size).collect();
            let digest = if same_size.is_empty() { None } else { Some(hash::of(&mut open_output(root, file.source())?)?) };
            match same_size.into_iter().find(|(_, (_, source))| Some(source) == digest.as_ref()) {
                Some((source, (size, digest))) => {
                    let mode = mode_of(file.meta.is_program());
                    let entry =
                        Stored { sha256: digest.to_string(), size: *size, mode, from: Some(source.clone()), same_as: None, opaque: Vec::new() };
                    stored.insert(file.path, entry);
                }
                None => own.push(file),
            }
        }
        let secret: Vec<_> = own.iter().map(|file| file.path.as_str()).filter(|path| !self.is_handoff && Policy::get().is_secret(path)).collect();
        if !secret.is_empty() {
            let more = if secret.len() > 5 { " ..." } else { "" };
            stop!(Refused, "outputs match the secret policy: {}{more}", secret[..secret.len().min(5)].join(", "));
        }

        let copies = copies(root, &own);
        let (own, same): (Vec<_>, Vec<_>) = own.into_iter().partition(|file| !copies.contains_key(&file.path));

        let (folder_mode, private_bits) = if is_private { (0o700, 0o700) } else { (0o755, 0o777) };
        let out = dir.child_or_new("out", 0o755)?.fresh(name, folder_mode)?;
        let to = out.child_or_new("files", folder_mode)?;
        let mut folders = BTreeMap::new();
        for file in &own {
            let (folder, _) = split(&file.path);
            if !folders.contains_key(folder) {
                folders.insert(folder, to.below_or_new(folder, folder_mode)?);
            }
        }
        let leaks = leaks(self.checkout, Some(RootMarks::of(&self.checkout.root_text())))?;
        let naming = Mutex::new(BTreeSet::new());
        let copied = parallel::each(&own, |file| {
            self.signals.check()?;
            let (folder, name) = split(&file.path);
            let (dir, name) = (&folders[folder], format!("{name}{END}"));
            let mut from = open_output(root, file.source())?;
            let meta = Meta::of(&from)?;
            let mode = mode_of(meta.is_program());
            let (digest, size) = dir.write_new(&name, &mut from, mode & private_bits)?;
            let mut seen = Seen::default();
            if !self.is_handoff {
                // the copy, and not the file that a leftover process could still change
                leaks.check(&file.path, &mut dir.file(&name)?, &mut seen).map_err(Error::Refused)?;
            }
            if seen.names_root {
                naming.lock().unwrap().insert(file.path.clone());
            }
            Ok::<_, Error>((file.path.clone(), Stored { sha256: digest.to_string(), size, mode, from: None, same_as: None, opaque: seen.opaque }))
        })?;
        stored.extend(copied);
        for file in same {
            let (digest, first) = &copies[&file.path];
            let (sha256, size) = (digest.to_string(), file.meta.id.size);
            if stored.get(first).is_none_or(|first| (&first.sha256, first.size) != (&sha256, size)) {
                stop!(Refused, "{first} changed while it was stored");
            }
            let mode = mode_of(file.meta.is_program());
            stored.insert(file.path, Stored { sha256, size, mode, from: None, same_as: Some(first.clone()), opaque: Vec::new() });
        }
        let named = naming.into_inner().unwrap().pop_first();
        let manifest = Manifest {
            v: VERSION,
            slug: self.task.project.clone(),
            task: name.clone(),
            ms: self.milliseconds,
            files: stored,
            handoff: self.is_handoff,
            at: named.is_some().then(|| self.checkout.root_text()),
            named,
        };
        let text = serde_json::to_vec(&manifest).map_err(std::io::Error::from)?;
        out.write_new(LIST, &mut &*text, 0o644 & private_bits)?;
        Ok(())
    }
}

/// Removes the stored outputs of a task.
pub fn remove(project: &Dir, task: &str) -> Result<()> {
    project.child("out")?.map_or(Ok(()), |out| out.remove(task))
}

/// Stored outputs, which can come from the cache: nothing in them is trusted. Whatever is wrong with them is `Invalid`.
pub struct Artifact<'a> {
    pub task: Task,
    checkout: &'a Checkout,
    dir: Dir,
    files: Option<Dir>,
    /// Outputs whose content is not stored for themselves.
    elsewhere: Mutex<BTreeMap<String, Elsewhere>>,
}

impl<'a> Artifact<'a> {
    pub fn open(checkout: &'a Checkout, task: &Task) -> Result<Self> {
        let dir = match checkout.generated(&format!("pkgs/{}/out/{}", task.project, task.name)) {
            Ok(Some(dir)) => dir,
            Ok(None) => stop!(Invalid, "{task}: artifact missing"),
            Err(_) => stop!(Invalid, "{task}: symlink or non-directory in the artifact path"),
        };
        let files = dir.child("files").ok().flatten();
        Ok(Self { task: task.clone(), checkout, dir, files, elsewhere: Mutex::default() })
    }

    /// Reads and checks the list. `deep` also reads every file.
    pub fn load(&self, deep: bool) -> Result<BTreeMap<String, Entry>> {
        let (task, checkout) = (&self.task, self.checkout);
        let manifest = self.dir.read(LIST).ok().and_then(|text| serde_json::from_slice::<Manifest>(&text).ok());
        let Some(manifest) = manifest.filter(|list| list.v == VERSION && list.slug == task.project && list.task == task.name) else {
            stop!(Invalid, "{task}: unreadable MANIFEST");
        };
        if manifest.handoff && !checkout.was_refused(task) {
            stop!(Invalid, "{task}: a run-local handoff outside the run that made it");
        }
        if let Some(at) = manifest.at.filter(|at| *at != checkout.root_text()) {
            stop!(Invalid, "{task}: built in {at}, and {} names that folder: rebuilt here", manifest.named.unwrap_or_default());
        }
        let project = checkout.project(&task.project)?;
        let globs = project.outputs(&task.name);
        let can_miss = manifest.handoff && project.is_read_in_place(&task.name);
        if manifest.files.is_empty() && project.must_have_outputs(&task.name) && !can_miss {
            stop!(Invalid, "{task}: empty manifest but outputs are declared");
        }
        let has_sources = manifest.files.values().any(|stored| stored.from.is_some());
        let sources = if has_sources { secret_sources(checkout, &project, &task.name)? } else { BTreeMap::new() };
        let mut entries = BTreeMap::new();
        for (path, stored) in &manifest.files {
            check_path(path)?;
            if !globs.iter().any(|glob| glob.matches(path)) {
                stop!(Invalid, "{task}: {path} is not a declared output");
            }
            let (Some(digest), 0o644 | 0o755) = (Digest::parse(&stored.sha256), stored.mode) else {
                stop!(Invalid, "{task}: malformed entry for {path}");
            };
            let mut entry = Entry { digest, size: stored.size, mode: stored.mode, elsewhere: None };
            if let Some(from) = &stored.from {
                // the file as it is now: a changed value of a secret is in no key
                let Some((size, digest)) = sources.get(from) else {
                    stop!(Invalid, "{task}: {path} comes from {from:?}, which is no secret source of this task (or is missing from the checkout)");
                };
                (entry.size, entry.digest) = (*size, digest.clone());
                entry.elsewhere = Some(Elsewhere::Checkout(from.clone()));
            } else if !manifest.handoff && Policy::get().is_secret(path) {
                stop!(Invalid, "{task}: {path} matches the secret policy");
            }
            if let Some(first) = &stored.same_as {
                let is_same = |first: &Stored| {
                    (&first.sha256, first.size, &first.from, &first.same_as) == (&stored.sha256, stored.size, &stored.from, &None)
                };
                if stored.from.is_some() || split(first).1 != split(path).1 || !manifest.files.get(first).is_some_and(is_same) {
                    stop!(Invalid, "{task}: {path} is no copy of {first:?}");
                }
                entry.elsewhere = Some(Elsewhere::Output(first.clone()));
            }
            if let Some(elsewhere) = &entry.elsewhere {
                self.elsewhere.lock().unwrap().insert(path.clone(), elsewhere.clone());
            }
            entries.insert(path.clone(), entry);
        }
        for glob in globs.iter().filter(|glob| !can_miss && !project.is_optional(&task.name, glob)) {
            if !entries.keys().any(|path| glob.matches(path)) {
                stop!(Invalid, "{task}: declared output '{}' is not represented in the manifest (partial artifact)", glob.text);
            }
        }
        let leaks = leaks(checkout, None)?;
        let stored: Vec<_> = entries.iter().filter(|(_, entry)| entry.elsewhere.is_none()).collect();
        parallel::each(&stored, |(path, entry)| {
            let mut file = self.file(path)?;
            if Meta::of(&file)?.id.size != entry.size {
                stop!(Invalid, "{task}: {path} has the wrong size");
            }
            if deep {
                if hash::of(&mut file)? != entry.digest {
                    stop!(Invalid, "{task}: {path} is corrupt (sha256 mismatch)");
                }
                if !manifest.handoff {
                    leaks.check(path, &mut file, &mut Seen::default()).map_err(|why| Error::Invalid(format!("{task}: {why}")))?;
                }
            }
            Ok(())
        })?;
        Ok(entries)
    }

    /// The content of an output that [`Self::load`] returned.
    pub fn file(&self, path: &str) -> Result<File> {
        let task = &self.task;
        let elsewhere = self.elsewhere.lock().unwrap().get(path).cloned();
        let path = match &elsewhere {
            Some(Elsewhere::Checkout(from)) => {
                return open_output(&self.checkout.open_root()?, from).map_err(|e| Error::Invalid(format!("{task}: {path}: {e}")));
            }
            Some(Elsewhere::Output(first)) => first,
            None => path,
        };
        let Some(files) = &self.files else { stop!(Invalid, "{task}: files directory missing or a symlink") };
        open_output(files, &format!("{path}{END}")).map_err(|_| Error::Invalid(format!("{task}: {path} missing (or behind a symlink)")))
    }

    /// Removes files that an earlier restore left and that are not in the list.
    pub fn prune(&self, entries: &BTreeMap<String, Entry>) -> Result<()> {
        fn inside(dir: &Dir, base: &str, keep: &HashSet<String>) -> Result<()> {
            for (name, meta) in dir.entries()? {
                let path = format!("{base}{}", name.to_string_lossy());
                if meta.kind != Kind::Folder {
                    if !keep.contains(&path) {
                        dir.unlink(&name)?;
                    }
                } else if let Some(folder) = dir.child(&name)? {
                    inside(&folder, &format!("{path}/"), keep)?;
                    let _ = dir.remove_empty(&name);
                }
            }
            Ok(())
        }
        let stored = entries.iter().filter(|(_, entry)| entry.elsewhere.is_none());
        let keep = stored.map(|(path, _)| format!("{path}{END}")).collect();
        self.files.as_ref().map_or(Ok(()), |files| inside(files, "", &keep))
    }
}

/// Notes for `tt-cache run` that this task has to run again, uncached.
pub fn note_refusal(checkout: &Checkout, task: &Task, why: &str) -> Result<()> {
    checkout.local("state/refused")?.replace(&task.file_name(), format!("{why}\n").as_bytes())?;
    log(&format!("UNCACHED: {task}: {why}; nothing is cached, the task is re-run uncached"));
    Ok(())
}

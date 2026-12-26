//! `<include file="..." path="..."/>` in a documentation comment of .NET: the compiler copies XML from a file that is no input of the project.
//!
//! `tt-cache-plan` reads the sources in the checkout and puts these files into the key. A source that a generator makes during the build is only in the
//! pdb, so the outputs are checked after the build. Only a project with a documentation file counts: without one the compiler reads no such file.

pub mod include;
mod pdb;

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File, FileTimes},
    io::Read,
    path::Path,
    time::{Duration, SystemTime},
};

use serde::Deserialize;
use tt_cache_model::Digest;
use tt_cache_run::json;

use crate::{
    checkout::Checkout,
    dir::{Dir, split},
    error::{Result, stop},
    hash,
};

/// The part of `manifest.json` that says which project makes which assembly.
#[derive(Deserialize)]
struct Projects {
    projects: BTreeMap<String, DotnetProject>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct DotnetProject {
    lang: String,
    /// The projects that this one needs.
    closure: Vec<String>,
    /// The project file of each assembly.
    assemblies: BTreeMap<String, String>,
}

/// An assembly, or its pdb.
const BINARIES: [&str; 3] = [".pdb", ".dll", ".exe"];

/// Refuses outputs that depend on a file that no key covers. When there is no pdb to look into, only the compile cache of this run can tell.
pub fn check(checkout: &Checkout, project: &str, root: &Dir, files: &BTreeSet<&str>) -> Result<()> {
    let Ok(Projects { projects }) = serde_json::from_value(checkout.folder.manifest()) else {
        return Ok(());
    };
    let Some(this) = projects.get(project).filter(|project| project.lang == "dotnet") else {
        return Ok(());
    };
    let documentation: Vec<_> = files.iter().filter(|path| path.to_lowercase().ends_with(".xml")).collect();
    if documentation.is_empty() {
        return Ok(());
    }

    let mut folders: HashMap<&str, BTreeSet<&str>> = HashMap::new();
    for path in files.iter().filter(|path| BINARIES.iter().any(|end| path.ends_with(end))) {
        let (folder, name) = split(path);
        folders.entry(name).or_default().insert(folder);
    }
    let (sources, mut seen) = (sources_of_the_checkout(checkout), HashSet::new());
    for path in documentation {
        let Some(assembly) = include::assembly_of(&read(root, path, 4096)?) else { continue };
        let mut places: BTreeSet<&str> = BINARIES.iter().filter_map(|end| folders.get(&*format!("{assembly}{end}"))).flatten().copied().collect();
        // the documentation can be in a folder of its own
        let here = split(path).0;
        if places.contains(here) {
            places = [here].into();
        }
        let mut is_blind = places.is_empty();
        for folder in places {
            let start = if folder.is_empty() { assembly.clone() } else { format!("{folder}/{assembly}") };
            let mut found = false;
            for binary in BINARIES.map(|end| format!("{start}{end}")).into_iter().filter(|path| files.contains(&**path)) {
                let data = read(root, &binary, u64::MAX)?;
                // the same assembly is in the folder of every project that uses it
                let digest = hash::of_bytes(&data);
                if seen.contains(&digest) {
                    found = true;
                    break;
                }
                let pdbs = pdb::find(&data);
                if !pdbs.is_empty() {
                    found = true;
                    seen.insert(digest);
                    pdbs.iter().try_for_each(|pdb| check_pdb(&binary, pdb, &sources))?;
                    break;
                }
            }
            is_blind |= !found;
        }
        if is_blind {
            let made: Vec<_> =
                projects.values().filter(|project| project.lang == "dotnet").filter_map(|project| project.assemblies.get(&assembly)).collect();
            let needed = [project].into_iter().chain(this.closure.iter().map(String::as_str)).filter_map(|name| projects.get(name));
            let candidates: BTreeSet<_> = match made.last() {
                Some(made) => [*made].into(),
                None => needed.flat_map(|project| project.assemblies.values()).collect(),
            };
            if candidates.into_iter().any(|file| !compile_cache_knows(checkout, file)) {
                stop!(
                    Refused,
                    "{path}: without a portable pdb tt-cache cannot tell whether a generated source has an <include> documentation comment"
                );
            }
        }
    }
    Ok(())
}

fn read(root: &Dir, path: &str, most: u64) -> Result<Vec<u8>> {
    let (folder, name) = split(path);
    let mut data = Vec::new();
    match root.below(folder)?.map(|dir| dir.file(name)?.take(most).read_to_end(&mut data)) {
        Some(Ok(_)) => Ok(data),
        _ => stop!(Refused, "cannot read output {path} without following a link"),
    }
}

/// A project can put its own sources into the pdb too. Those are in the key.
fn check_pdb(binary: &str, pdb: &[u8], known: &HashMap<Digest, HashSet<String>>) -> Result<()> {
    let Some(sources) = pdb::sources(pdb) else {
        stop!(Refused, "{binary}: cannot tell whether a generated source has an <include> documentation comment");
    };
    for (path, text) in sources {
        // the same text is not enough: a generator can copy a source, and the compiler then looks for its files elsewhere
        let is_known = path.is_some_and(|path| known.get(&hash::of_bytes(&text)).is_some_and(|paths| paths.contains(&path.replace('\\', "/"))));
        if let Some(why) = include::why_generated_counts(&text).filter(|_| !is_known) {
            stop!(Refused, "{binary}: a generated source {why}, and no key covers the files it reads");
        }
    }
    Ok(())
}

/// The checksums of the sources that the generator has read, with the paths that the compiler can have noted for each.
fn sources_of_the_checkout(checkout: &Checkout) -> HashMap<Digest, HashSet<String>> {
    let (mut known, root) = (HashMap::<_, HashSet<_>>::new(), checkout.root_text());
    for file in fs::read_dir(checkout.folder.path().join("state/docs")).into_iter().flatten().flatten() {
        let list = json(&file.path());
        for (path, digest) in list["sources"].as_object().into_iter().flatten() {
            if let Some(digest) = digest.as_str().and_then(Digest::parse) {
                known.entry(digest).or_default().extend([format!("{root}/{path}"), format!("/_/{path}")]);
            }
        }
    }
    known
}

/// Whether the compile cache of this run found no generated source to worry about in a project. It knows the generators, and stores nothing when it
/// cannot tell (`TtCompileCache.cs`).
fn compile_cache_knows(checkout: &Checkout, project: &str) -> bool {
    let start = format!("{}|", checkout.root().join(project).display());
    let mut kinds = HashSet::new();
    for file in fs::read_dir(checkout.state("dncache/events")).into_iter().flatten().flatten() {
        let text = fs::read(file.path()).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        kinds.extend(text.lines().filter(|line| line.starts_with(&start)).filter_map(|line| Some(line.split('\t').nth(1)?.to_owned())));
    }
    let has = |some: &[&str]| some.iter().any(|kind| kinds.contains(*kind));
    has(&["hit", "compiled"]) && !has(&["uncached", "compiled-after-hit", "save-error"])
}

/// MSBuild does not know the files that these comments read, so on top of an earlier `obj/` it would keep the old documentation. An output that is
/// older than its inputs makes it compile again, so the documentation gets an old date.
pub fn make_old(checkout: &Checkout, project: &str, shared: Option<&Path>) -> Result<()> {
    let folders = json(&checkout.state("docobj.json"));
    for folder in folders[project].as_array().into_iter().flatten().filter_map(|folder| folder.as_str()) {
        make_old_below(&shared.unwrap_or(checkout.root()).join(folder))?;
    }
    Ok(())
}

fn make_old_below(folder: &Path) -> Result<()> {
    if folder.is_symlink() {
        return Ok(());
    }
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let (kind, path) = (entry.file_type()?, entry.path());
        if kind.is_dir() {
            make_old_below(&path)?;
        } else if kind.is_file() && path.extension().is_some_and(|end| end.eq_ignore_ascii_case("xml")) {
            let (mut file, mut start) = (File::open(&path)?, Vec::new());
            file.by_ref().take(4096).read_to_end(&mut start)?;
            if include::assembly_of(&start).is_some() {
                let old = SystemTime::UNIX_EPOCH + Duration::from_secs(946_684_800);
                file.set_times(FileTimes::new().set_accessed(old).set_modified(old))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;

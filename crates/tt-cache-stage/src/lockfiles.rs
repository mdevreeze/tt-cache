//! `packages.lock.json` of NuGet. A restore in the checkout can write one, and a failed run must leave the files of the user as they were.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, FileTimes, Permissions},
    io,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize};

use crate::{
    Checkout,
    dir::Meta,
    error::{Result, stop},
    git,
    glob::check_path,
    log,
};

const LIST: &str = "index.json";

/// A lockfile as it was: where its copy is, its time and its mode.
#[derive(Serialize, Deserialize)]
struct Saved {
    copy: String,
    mtime_ns: i64,
    mode: u32,
}

/// Those that Git sees, and those that NuGet can use for a project here, also when they do not exist.
fn lockfiles(checkout: &Checkout) -> Result<BTreeSet<String>> {
    let mut found = git::list(checkout, &["-c", "-o", "--exclude-standard", "--", "*packages.lock.json", "*packages.*.lock.json"])?;
    let manifest = checkout.folder.manifest();
    for project in manifest["projects"].as_object().into_iter().flat_map(|projects| projects.values()) {
        let paths = project["lockPaths"].as_array().into_iter().flatten().filter_map(|path| path.as_str());
        found.extend(paths.filter(|path| check_path(path).is_ok()).map(str::to_owned));
    }
    Ok(found)
}

fn is_file(path: &Path) -> bool {
    path.is_file() && !path.is_symlink()
}

/// Before the restore: copies every lockfile to the work folder of the task.
pub fn save(checkout: &Checkout, work: &Path) -> Result<()> {
    let folder = work.join("locks");
    match fs::remove_dir_all(&folder) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => fs::create_dir_all(&folder)?,
    }
    let mut saved = BTreeMap::new();
    for (n, path) in lockfiles(checkout)?.into_iter().enumerate() {
        let file = checkout.root().join(&path);
        if is_file(&file) {
            let id = Meta::of(File::open(&file)?)?.id;
            fs::write(folder.join(n.to_string()), fs::read(&file)?)?;
            saved.insert(path, Saved { copy: n.to_string(), mtime_ns: id.mtime_ns, mode: id.mode });
        }
    }
    Ok(fs::write(folder.join(LIST), serde_json::to_vec(&saved).map_err(io::Error::from)?)?)
}

/// After the restore, also a failed one: puts back exactly what it changed, and fails when that was anything.
pub fn check(checkout: &Checkout, work: &Path) -> Result<()> {
    let folder = work.join("locks");
    let saved: BTreeMap<String, Saved> = serde_json::from_slice(&fs::read(folder.join(LIST))?).map_err(io::Error::from)?;
    let mut changed = Vec::new();
    for path in lockfiles(checkout)?.into_iter().filter(|path| !saved.contains_key(path)) {
        let file = checkout.root().join(&path);
        if is_file(&file) {
            fs::remove_file(file)?;
            changed.push(format!("created {path} (removed)"));
        }
    }
    for (path, Saved { copy, mtime_ns, mode }) in saved {
        let (file, old) = (checkout.root().join(&path), fs::read(folder.join(copy))?);
        if file.is_symlink() {
            stop!(Fatal, "{path} became a symlink during the restore: not written through");
        }
        if fs::read(&file).is_ok_and(|now| now == old) {
            continue;
        }
        fs::write(&file, old)?;
        fs::set_permissions(&file, Permissions::from_mode(mode))?;
        let time = SystemTime::UNIX_EPOCH + Duration::from_nanos(mtime_ns.try_into().unwrap_or(0));
        File::open(&file)?.set_times(FileTimes::new().set_accessed(time).set_modified(time))?;
        changed.push(format!("changed {path} (put back)"));
    }
    if changed.is_empty() {
        return Ok(());
    }
    let more = if changed.len() > 5 { " ..." } else { "" };
    log(&format!(
        "the restore created or changed packages.lock.json file(s) in your checkout, now put back as they were: {}{more}",
        changed[..changed.len().min(5)].join("; ")
    ));
    stop!(Fatal, "the task fails, because its restore would change the checkout")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::checkout::tests::Sample;

    #[test]
    fn what_a_restore_changes_is_put_back() {
        let sample = Sample::new();
        sample.write("a/packages.lock.json", "old");
        sample.write("b/packages.b.lock.json", "old");
        sample.write("c/packages.lock.json", "same");
        sample.write(".turboturbo/manifest.json", &json!({ "projects": { "x": { "lockPaths": ["dist/packages.lock.json", "../x"] } } }).to_string());
        let work = sample.path(".turboturbo/work");
        save(&sample.checkout, &work).unwrap();
        check(&sample.checkout, &work).unwrap();
        let time = |path: &str| fs::metadata(sample.path(path)).unwrap().modified().unwrap();
        let before = time("a/packages.lock.json");
        sample.write("a/packages.lock.json", "new");
        fs::remove_file(sample.path("b/packages.b.lock.json")).unwrap();
        sample.write("new/packages.lock.json", "new");
        sample.write("dist/packages.lock.json", "ignored by Git, but NuGet uses it");
        assert!(check(&sample.checkout, &work).is_err());
        assert_eq!((sample.read("a/packages.lock.json").unwrap(), time("a/packages.lock.json")), ("old".to_owned(), before));
        assert_eq!(sample.read("b/packages.b.lock.json").as_deref(), Some("old"));
        assert_eq!((sample.read("new/packages.lock.json"), sample.read("dist/packages.lock.json")), (None, None));
        check(&sample.checkout, &work).unwrap();
    }
}

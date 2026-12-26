//! A second checkout for the build without the cache. It has only what a key can cover, so a build that needs more fails or gives other outputs.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    os::unix::fs::symlink,
    path::Path,
    time::Duration,
};

use tokio::process::Command;
use tt_cache_plan::{Decisions, Manifest, files::join, is_secret};
use tt_cache_run::{Vars, within};

/// Copies the files that Git knows. A secret is not copied, unless the user declared it: then the build needs it, and the key knows that it is there.
/// Returns the number of files.
pub fn copy(decisions: &Decisions, manifest: &Manifest, root: &Path, copy: &Path) -> Result<usize, String> {
    let tracked = decisions.git(&["ls-files", "-z", "-c"]).ok_or("git cannot list the files of the checkout")?;
    let tracked: BTreeSet<_> = tracked.split_terminator('\0').collect();
    let is_declared =
        |path: &String| tracked.contains(path.as_str()) && manifest.secret_files.iter().chain(&manifest.public_env).any(|file| file == path);
    let mut copied = 0;
    for path in decisions.known_files() {
        let from = root.join(&path);
        let Ok(kind) = fs::symlink_metadata(&from).map(|meta| meta.file_type()) else { continue };
        if !kind.is_file() && !kind.is_symlink() || is_secret(root, &path) && !(kind.is_file() && is_declared(&path)) {
            continue;
        }
        let to = copy.join(&path);
        let done = fs::create_dir_all(to.parent().unwrap_or(copy))
            .and_then(|()| if kind.is_symlink() { copy_link(&path, &from, &to) } else { copy_file(&from, &to).map(|()| true) });
        copied += usize::from(done.map_err(|e| format!("cannot copy {path}: {e}"))?);
    }
    Ok(copied)
}

fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    let modified = fs::metadata(from)?.modified()?;
    fs::copy(from, to)?;
    File::open(to)?.set_modified(modified)
}

/// A link that leaves the copy is left out: a build could write through it.
fn copy_link(path: &str, from: &Path, to: &Path) -> io::Result<bool> {
    let target = fs::read_link(from)?;
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    let leaves = target.is_absolute() || target.to_str().is_none_or(|target| join(folder, target).split('/').next() == Some(".."));
    if leaves {
        eprintln!("tt-cache verify: not copying symlink {path} -> {}: it points outside the copy", target.display());
        return Ok(false);
    }
    symlink(target, to).map(|()| true)
}

/// tt-cache asks Git which files are the user's, so the copy needs a repository. The settings of this user must not change what is in it.
pub async fn make_repository(copy: &Path, vars: &Vars) -> Result<(), String> {
    for args in [&["init", "-q"][..], &["add", "-A"]] {
        let mut git = vars.command("git", copy);
        for (name, _) in vars.iter().filter(|(name, _)| name.as_encoded_bytes().starts_with(b"GIT_")) {
            git.env_remove(name);
        }
        let output = git.args(args).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null").output().await;
        if !output.is_ok_and(|output| output.status.success()) {
            return Err(format!("git {} failed in the copy", args.join(" ")));
        }
    }
    Ok(())
}

/// Shows the copy at the place of the checkout, for one program only. Outputs can then name the folder that they were built in, and the program cannot
/// reach the real checkout.
const AT_THE_CHECKOUT: &str = r#"mount --bind "$1" "$2" && [ "$(stat -c %d:%i "$2")" = "$(stat -c %d:%i "$1")" ] && cd "$2" && shift 2 && exec "$@""#;

pub fn at_the_checkout(copy: &Path, root: &Path, vars: &Vars, program: &Path) -> Command {
    let mut command = vars.command("unshare", root);
    command.args(["--user", "--map-root-user", "--mount", "--propagation", "private", "sh", "-c", AT_THE_CHECKOUT, "sh"]);
    command.arg(copy).arg(root).arg(program);
    command
}

/// Some systems do not allow it.
pub async fn can_be_at_the_checkout(copy: &Path, root: &Path, vars: &Vars) -> bool {
    let mut probe = at_the_checkout(copy, root, vars, Path::new("true"));
    probe.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    matches!(within(Duration::from_secs(30), &mut probe).await, Ok(Some(status)) if status.success())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    fn git(folder: &Path, args: &[&str]) {
        assert!(Command::new("git").arg("-C").arg(folder).args(args).output().unwrap().status.success());
    }

    #[tokio::test]
    async fn what_is_copied() {
        let (dir, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = dir.path();
        fs::create_dir(root.join("p")).unwrap();
        for (path, text) in [(".gitignore", "dist"), ("p/a.ts", "a"), ("p/declared.key", ""), ("p/other.key", ""), (".env", "A=1"), ("dist", "")] {
            fs::write(root.join(path), text).unwrap();
        }
        for (link, to) in [("p/in", "../p/a.ts"), ("p/out", "../../x"), ("absolute", "/etc"), ("p/server.pem", "a.ts")] {
            symlink(to, root.join(link)).unwrap();
        }
        git(root, &["init", "-q"]);
        git(root, &["add", "-A"]);
        for (path, text) in [("p/new.ts", ""), ("p/untracked.key", "")] {
            fs::write(root.join(path), text).unwrap();
        }
        let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        File::options().write(true).open(root.join("p/a.ts")).unwrap().set_modified(old).unwrap();
        let text = r#"{ "secretFiles": ["p/declared.key", "p/untracked.key"], "publicEnv": [".env"] }"#;
        let (manifest, vars) = (serde_json::from_str(text).unwrap(), Vars::inherited());

        let count = copy(&Decisions::of(root, vars.clone()), &manifest, root, target.path()).unwrap();
        make_repository(target.path(), &vars).await.unwrap();
        let copied = Decisions::of(target.path(), vars).known_files();
        assert_eq!(copied.iter().map(String::as_str).collect::<Vec<_>>(), [".env", ".gitignore", "p/a.ts", "p/declared.key", "p/in", "p/new.ts"]);
        assert_eq!(count, 6);
        assert!(target.path().join("p/in").is_symlink());
        assert_eq!(fs::metadata(target.path().join("p/a.ts")).unwrap().modified().unwrap(), old);
    }

    #[tokio::test]
    async fn the_copy_at_the_place_of_the_checkout() {
        let (copy, root) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(copy.path().join("which"), "copy").unwrap();
        fs::write(root.path().join("which"), "checkout").unwrap();
        let mut vars = Vars::inherited();
        if !can_be_at_the_checkout(copy.path(), root.path(), &vars).await {
            eprintln!("skipped: this system does not allow it");
            return;
        }
        let output = at_the_checkout(copy.path(), root.path(), &vars, Path::new("sh")).args(["-c", "pwd; cat which; echo x > made"]).output().await;
        assert_eq!(String::from_utf8(output.unwrap().stdout).unwrap(), format!("{}\ncopy", root.path().display()));
        assert!(copy.path().join("made").exists() && !root.path().join("made").exists());
        vars.set("PATH", "/nowhere");
        assert!(!can_be_at_the_checkout(copy.path(), root.path(), &vars).await);
    }
}

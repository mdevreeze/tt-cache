//! `.turboturbo/pnpm-lock.yaml`. pnpm itself makes it, in a folder of its own.

use std::fs;

use crate::{
    MANIFEST,
    generated::write,
    javascript,
    render::{Files, NOT_FOR_LOCKFILE},
    repository::{Findings, Repository},
};

pub const FILE: &str = "pnpm-lock.yaml";

/// The generated workspace always uses pnpm, also when the packages of the user do not.
pub async fn package_manager(repository: &Repository, findings: &mut Findings) -> String {
    match javascript::package_manager(repository) {
        Some(name) if name.starts_with("pnpm@") => return name,
        Some(name) => findings.notes.push(format!("root packageManager is {name}: the generated root (turbo only) uses pnpm")),
        None => {}
    }
    let version = match repository.vars.get("TT_CACHE_PNPM_VERSION") {
        Some(version) => version.to_owned(),
        None => repository.ask(&repository.root, "pnpm", ["--version"]).await.unwrap_or("10.0.0".to_owned()),
    };
    let name = format!("pnpm@{}", version.trim());
    findings.notes.push(format!(
        "no root packageManager field; generated root pins {name} (TT_CACHE_PNPM_VERSION or the local pnpm: machine dependent - add `packageManager` to the \
         root package.json to make it a project decision)"
    ));
    name
}

/// `start` is the lockfile to begin with.
pub async fn resolve(repository: &Repository, files: &Files, start: Option<&[u8]>) -> Result<String, String> {
    let failed = |why: &str| format!("could not resolve .turboturbo/{FILE} with pnpm: {}", why.trim().chars().take(300).collect::<String>());
    let dir = tempfile::Builder::new().prefix("tt-gen-").tempdir().map_err(|e| failed(&e.to_string()))?;
    let prepare = || {
        let read = files.iter().filter(|(path, _)| ![MANIFEST, "turbo.json", FILE].contains(&path.as_str()));
        read.into_iter().try_for_each(|(path, text)| write(&dir.path().join(path), &text.replace(NOT_FOR_LOCKFILE, "")))?;
        start.map_or(Ok(()), |text| fs::write(dir.path().join(FILE), text))
    };
    prepare().map_err(|e| failed(&e.to_string()))?;
    let args = ["install", "--lockfile-only", "--no-frozen-lockfile", "--ignore-scripts", "--prefer-offline"];
    let output = repository.start(dir.path(), "pnpm", args, &[("CI", "")]).await.map_err(|why| failed(&why))?;
    if !output.status.success() {
        // pnpm writes most errors to the standard output
        return Err(failed(&String::from_utf8_lossy(&[output.stderr, output.stdout].concat())));
    }
    fs::read_to_string(dir.path().join(FILE)).map_err(|e| failed(&e.to_string()))
}

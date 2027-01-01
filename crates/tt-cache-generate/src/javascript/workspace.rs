use std::collections::BTreeSet;

use serde::Deserialize;
use tt_cache_plan::{JavaScript, PackageManager, files::join};
use tt_cache_stage::Glob;

use super::Manifest;
use crate::repository::{Findings, Repository, can_have_sources, split};

/// The folders of the JavaScript packages. pnpm lists its own workspace. `workspaces` in `package.json` is for the other package managers.
pub async fn packages(repository: &Repository, js: &JavaScript, findings: &mut Findings) -> Result<BTreeSet<String>, String> {
    if js.manager == PackageManager::Pnpm && repository.has("pnpm-workspace.yaml") {
        return listed_by_pnpm(repository).await;
    }
    if !repository.has("package.json") {
        return Ok(BTreeSet::new());
    }
    let workspaces = Manifest::read(repository, "")?.workspaces;
    let patterns = workspaces.get("packages").unwrap_or(&workspaces).as_array().cloned().unwrap_or_default();
    let patterns: Vec<_> = patterns.iter().filter_map(|pattern| pattern.as_str()).flat_map(alternatives).collect();
    if patterns.is_empty() {
        return Ok(BTreeSet::from([String::new()]));
    }
    if let Some(bad) = patterns.iter().find(|pattern| pattern.contains(['{', '}', '[', ']', '(', ')', '\\']) || matches!(pattern.trim(), "" | "!")) {
        return Err(format!("package.json workspaces: pattern {bad:?} uses syntax that tt-cache cannot read"));
    }
    let globs = |is_wanted: bool| -> Vec<Glob> {
        let patterns = patterns.iter().filter(|pattern| pattern.starts_with('!') != is_wanted);
        patterns.map(|pattern| Glob::from(join("", pattern.trim_start_matches('!')))).collect()
    };
    let (wanted, unwanted) = (globs(true), globs(false));
    if wanted.iter().any(|glob| glob.matches(".turboturbo/pkgs/x")) && !unwanted.iter().any(|glob| glob.matches(".turboturbo/pkgs/x")) {
        findings.warnings.push(format!(
            "workspace patterns {patterns:?} would match the generated .turboturbo/pkgs/*: exclude it with a '!.turboturbo/**' pattern (tt-cache itself \
             ignores it)"
        ));
    }
    // also those that `exclude` names: another package can still need one, and that is an error
    let packages = repository.known().iter().map(|path| split(path)).filter(|(dir, name)| *name == "package.json" && !dir.is_empty());
    let dirs = packages.map(|(dir, _)| dir).filter(|dir| dir.split('/').all(can_have_sources) && repository.has(&join(dir, "package.json")));
    let is_member = |dir: &&str| wanted.iter().any(|glob| glob.matches(dir)) && !unwanted.iter().any(|glob| glob.matches(dir));
    Ok(dirs.filter(is_member).map(str::to_owned).collect())
}

/// `a/{b,c}` is `a/b` and `a/c`. Turns the last braces with a comma into patterns, and then those before them.
fn alternatives(pattern: &str) -> Vec<String> {
    let found = pattern.rfind('{').and_then(|open| Some((open, open + pattern[open..].find('}')?)));
    match found {
        Some((open, close)) if pattern[open..close].contains(',') => {
            let each = pattern[open + 1..close].split(',');
            each.flat_map(|one| alternatives(&format!("{}{one}{}", &pattern[..open], &pattern[close + 1..]))).collect()
        }
        _ => vec![pattern.to_owned()],
    }
}

#[derive(Deserialize)]
struct Listed {
    path: std::path::PathBuf,
}

async fn listed_by_pnpm(repository: &Repository) -> Result<BTreeSet<String>, String> {
    let args = ["ls", "-r", "--depth", "-1", "--json"];
    let _alone = tt_cache_plan::ONE_PACKAGE_MANAGER.lock().await;
    let output = repository.start(&repository.root, "pnpm", args, &[("CI", "")]).await?;
    let failed = |why: &str| format!("pnpm cannot list the packages of pnpm-workspace.yaml: {}", why.chars().take(500).collect::<String>().trim());
    if !output.status.success() {
        let both = [output.stderr, output.stdout].concat();
        return Err(failed(&String::from_utf8_lossy(&both)));
    }
    let listed: Vec<Listed> = serde_json::from_slice(&output.stdout).map_err(|e| failed(&e.to_string()))?;
    let dirs = listed.iter().filter_map(|package| repository.relative(&package.path)).filter(|dir| repository.has(&join(dir, "package.json")));
    let mut dirs: BTreeSet<_> = dirs.filter(|dir| !dir.split('/').any(|name| matches!(name, ".turboturbo" | "node_modules"))).collect();
    // the root is always in the list. It counts only when it is the whole workspace
    if dirs.len() > 1 {
        dirs.remove("");
    }
    Ok(dirs)
}

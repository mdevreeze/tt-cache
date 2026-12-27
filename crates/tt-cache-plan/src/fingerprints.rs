//! `state/fp/<project>.json` and `state/locks/<project>.slice` are inputs of the generated tasks: the tools and settings that are no files of the project.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde_json::{Value, json};
use tt_cache_run::{Folder, Vars, json};
use tt_cache_stage::{VERSION, hash};

use crate::{
    files::{keep_only, write_json},
    lockfile,
    manifest::{Manifest, Project},
    nuget,
    toolchains::{Place, Tools},
};

/// The files of the installation that a .NET build gets.
const OF_TT_CACHE: [&str; 2] = ["tt-gen/redirect.props", "tt-gen/no-new-lock.targets"];

/// Writes them for every project. `home` is the installation of tt-cache. Returns what changed since the last run, for the user.
pub async fn write(home: &Path, folder: &Folder, vars: &Vars) -> Result<Vec<String>, String> {
    let (manifest, root) = (Manifest::read(folder)?, folder.checkout());
    let place = |project: &Project| -> Place { (project.lang.clone(), root.join(project.cwd.as_ref().unwrap_or(&project.dir))) };
    let tools = Tools::of(vars);
    let (platform, versions) = (tools.platform().await, tools.versions(manifest.projects.values().map(place).collect()).await);
    let code = version(home)?;
    let public_env: BTreeMap<_, _> = manifest.public_env.iter().map(|path| (path, checksum(&root.join(path)))).collect();

    let (state, mut changes) = (folder.path().join("state"), Vec::new());
    for (name, project) in &manifest.projects {
        let mut fingerprint = json!({ "platform": platform, "tools": versions[&place(project)], "stage": code });
        if project.is_dotnet() {
            fingerprint["nuget-sanitized"] = json!(nuget::checksum(root, &project.nuget));
        }
        if project.path_keyed {
            fingerprint["checkout"] = json!(root);
        }
        if !project.secret_files.is_empty() {
            // the content must not get into a key
            let is_there = |path: &String| if root.join(path).is_file() { "present" } else { "absent" };
            fingerprint["secret-files"] = project.secret_files.iter().map(|path| (path.clone(), json!(is_there(path)))).collect();
        }
        if !public_env.is_empty() {
            fingerprint["public-env"] = json!(public_env);
        }
        let file = state.join("fp").join(format!("{name}.json"));
        changes.extend(changes_of(name, &json(&file), &fingerprint));
        write_json(file, &fingerprint)?;
    }
    write_lockfile_parts(&manifest, root, &state)?;
    keep_only(&state.join("fp"), &manifest.projects.keys().map(|name| format!("{name}.json")).collect())?;
    Ok(changes)
}

fn write_lockfile_parts(manifest: &Manifest, root: &Path, state: &Path) -> Result<(), String> {
    let (folder, mut names) = (state.join("locks"), BTreeSet::new());
    let lockfile = root.join("pnpm-lock.yaml");
    // one that is there but cannot be read must not look like none
    let lockfile = match fs::read_to_string(&lockfile) {
        Err(error) if lockfile.exists() => return Err(format!("cannot read {}: {error}", lockfile.display())),
        lockfile => lockfile.ok(),
    };
    for (name, project) in manifest.projects.iter().filter(|(_, project)| project.lang == "js") {
        let needed = project.closure.iter().filter_map(|name| manifest.projects.get(name)).filter(|project| project.lang == "js");
        let folders = needed.chain([project]).map(|project| project.dir.as_str()).collect();
        let part = lockfile.as_deref().map_or_else(|| "no pnpm-lock.yaml\n".to_owned(), |lockfile| lockfile::part_for(lockfile, &folders));
        let file = folder.join(format!("{name}.slice"));
        fs::create_dir_all(&folder).and_then(|()| fs::write(&file, part)).map_err(|e| format!("cannot write {}: {e}", file.display()))?;
        names.insert(format!("{name}.slice"));
    }
    keep_only(&folder, &names)
}

/// Of the code of tt-cache that decides what a task stores.
fn version(home: &Path) -> Result<String, String> {
    let mut parts = vec![VERSION.to_owned()];
    for file in OF_TT_CACHE {
        parts.push(fs::read_to_string(home.join(file)).map_err(|e| format!("cannot read {file} of tt-cache: {e}"))?);
    }
    Ok(hash::of_bytes(parts.join("\0").as_bytes()).to_string())
}

fn checksum(file: &Path) -> Option<String> {
    Some(hash::of_bytes(&fs::read(file).ok()?).to_string())
}

fn changes_of(project: &str, before: &Value, now: &Value) -> Vec<String> {
    if before.is_null() {
        return Vec::new();
    }
    let tools = now["tools"].as_object().into_iter().flatten().filter(|(tool, version)| before["tools"][tool.as_str()] != **version);
    let mut changes: Vec<_> = tools
        .map(|(tool, version)| {
            format!("toolchain changed for {project}: {tool}: {} -> {version} (its tasks will miss)", before["tools"][tool.as_str()])
        })
        .collect();
    if before["stage"] != now["stage"] {
        changes.push(format!("staging code changed for {project} (its tasks will miss)"));
    }
    if before["nuget-sanitized"] != now["nuget-sanitized"] {
        changes.push(format!("NuGet.config (sanitized) changed for {project}"));
    }
    changes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        tests::Sample,
        toolchains::tests::{fake, write_tool},
    };

    #[tokio::test]
    async fn the_state_of_every_project() {
        let sample = Sample::new(json!({
            "core": { "lang": "rust", "dir": "rust/core", "cwd": "rust" },
            "web": { "lang": "js", "dir": "web", "closure": ["core", "ui"] },
            "ui": { "lang": "js", "dir": "ui" },
            "all": { "lang": "dotnet", "dir": "a", "nuget": ["NuGet.config"], "pathKeyed": true, "secretFiles": ["a/x.key", "gone.key"] },
        }));
        let (root, folder) = (sample.dir.path(), &sample.decisions.folder);
        for path in ["rust/core/x", "web/x", "ui/x", "a/x.key", "home/tt-gen/redirect.props", "home/tt-gen/no-new-lock.targets"] {
            sample.write(path, "secret-content");
        }
        for gone in ["fp/gone.json", "locks/gone.slice"] {
            sample.write(&format!(".turboturbo/state/{gone}"), "{}");
        }
        let tools = tempfile::tempdir().unwrap();
        let (vars, home) = (fake(tools.path()), root.join("home"));
        let run = async || write(&home, folder, &vars).await.unwrap();
        let read = |name: &str| json(&folder.path().join(format!("state/fp/{name}.json")));

        assert!(run().await.is_empty(), "nothing to compare with");
        assert_eq!(read("core")["tools"]["cargo"], "cargo in rust", "where the build runs");
        let solution = read("all");
        assert_eq!((&solution["checkout"], &solution["secret-files"]), (&json!(root), &json!({ "a/x.key": "present", "gone.key": "absent" })));
        assert!(read("web")["checkout"].is_null() && read("web")["platform"]["machine"].is_string());
        assert_eq!(fs::read_to_string(folder.path().join("state/locks/web.slice")).unwrap(), "no pnpm-lock.yaml\n");
        assert!(read("gone").is_null() && !folder.path().join("state/locks/gone.slice").exists());
        assert!(run().await.is_empty());

        write_tool(tools.path(), "cargo", "echo cargo 2");
        assert_eq!(run().await, ["toolchain changed for core: cargo: \"cargo in rust\" -> \"cargo 2\" (its tasks will miss)"]);
        sample.write("NuGet.config", "<configuration/>");
        assert_eq!(run().await, ["NuGet.config (sanitized) changed for all"]);
        sample.write("home/tt-gen/redirect.props", "new");
        assert_eq!(run().await.len(), 4);
    }

    #[tokio::test]
    async fn settings_of_the_user() {
        let sample = Sample::new(json!({ "a": { "dir": "." } }));
        let mut manifest = sample.decisions.folder.manifest();
        manifest["publicEnv"] = json!([".env"]);
        sample.write(".turboturbo/manifest.json", &manifest.to_string());
        for file in OF_TT_CACHE {
            sample.write(&format!("home/{file}"), "");
        }
        let mut seen = BTreeSet::new();
        for text in ["A=1", "A=2"] {
            sample.write(".env", text);
            write(&sample.dir.path().join("home"), &sample.decisions.folder, &sample.decisions.vars).await.unwrap();
            seen.insert(json(&sample.decisions.folder.path().join("state/fp/a.json"))["public-env"][".env"].to_string());
        }
        assert_eq!(seen.len(), 2);
        assert!(write(Path::new("/gone"), &sample.decisions.folder, &sample.decisions.vars).await.unwrap_err().contains("redirect.props"));
    }
}

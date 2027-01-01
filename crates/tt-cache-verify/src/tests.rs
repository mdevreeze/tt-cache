use std::{fs, os::unix::fs::PermissionsExt};

use serde_json::json;

use super::*;

/// A checkout with two projects, and a stand-in for `tt-cache run`. It notes its arguments and variables in `calls`, and copies `made` to the outputs.
struct Sample {
    dir: tempfile::TempDir,
    folder: Folder,
}

const RUN: &str = r#"#!/bin/sh
echo "$PWD $* dev=$TT_CACHE_DEV off=$TT_CACHE_OFF copy=$TT_CACHE_VERIFY_COPY locked=$TT_CACHE_LOCKED" >> CALLS
for p in a b; do
    mkdir -p .turboturbo/pkgs/$p/out/build .turboturbo/.turbo/runs .turboturbo/local/node_modules/state
    echo "{\"files\": {\"$p/x\": {\"sha256\": \"$(cat $p/input)\"}}}" > .turboturbo/pkgs/$p/out/build/MANIFEST
done
echo '{"tasks": [{"taskId": "@tt-cache/a#build", "cache": {"status": "HIT"}}]}' > .turboturbo/.turbo/runs/1.json
"#;

impl Sample {
    fn new(more: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let folder = Folder::of(&root);
        for path in ["home/bin", "repo/a", "repo/b", "repo/.turboturbo"] {
            fs::create_dir_all(dir.path().join(path)).unwrap();
        }
        let project = |name: &str| json!({ "package": format!("@tt-cache/{name}"), "tasks": ["build"], "outputs": { "build": [format!("{name}/**")] }, "pathKeyed": name == "b" });
        fs::write(folder.path().join("manifest.json"), json!({ "projects": { "a": project("a"), "b": project("b") } }).to_string()).unwrap();
        fs::write(root.join(".gitignore"), "local/\npkgs/\n.turbo/\n").unwrap();
        ["a", "b"].iter().for_each(|name| fs::write(root.join(name).join("input"), "same").unwrap());
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&root).status().unwrap().success());
        let program = dir.path().join("home/bin/tt-cache");
        fs::write(&program, RUN.replace("CALLS", dir.path().join("calls").to_str().unwrap()) + more).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir, folder }
    }

    async fn verify(&self, vars: &Vars, args: &str) -> Result<bool, String> {
        let options = Options::parse(&args.split_whitespace().map(str::to_owned).collect::<Vec<_>>()).unwrap();
        verify(&self.dir.path().join("home"), &self.folder, vars, &options).await
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("calls")).unwrap_or_default().lines().map(str::to_owned).collect()
    }
}

/// `unshare` that allows nothing.
fn without_mounts(sample: &Sample) -> Vars {
    let tools = sample.dir.path().join("tools");
    fs::create_dir(&tools).unwrap();
    fs::write(tools.join("unshare"), "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(tools.join("unshare"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut vars = Vars::inherited();
    vars.set("PATH", format!("{}:{}", tools.display(), vars.get("PATH").unwrap()));
    vars.set(tt_cache_stage::LOCKED, "x");
    ["TT_CACHE_OFF", "TT_CACHE_DEV"].iter().for_each(|name| vars.unset(name));
    vars
}

#[tokio::test]
async fn both_builds() {
    let sample = Sample::new("");
    let vars = without_mounts(&sample);
    assert_eq!(sample.verify(&vars, "--filter=!@tt-cache/b").await, Ok(true));
    let calls = sample.calls();
    let args = "run build --filter=@tt-cache/a --filter=!@tt-cache/b";
    assert_eq!(calls[0], format!("{} {args} dev=0 off= copy= locked=x", sample.folder.checkout().display()));
    assert!(calls[1].ends_with(&format!("/repo {args} --force --concurrency=1 dev= off=1 copy=1 locked=")), "{}", calls[1]);
    let copy = calls[1].split(' ').next().unwrap();
    assert!(!Path::new(copy).exists() && copy != sample.folder.checkout().to_str().unwrap());
}

#[tokio::test]
async fn an_input_that_nobody_declared() {
    let sample = Sample::new("[ -n \"$TT_CACHE_VERIFY_COPY\" ] && sed -i.old s/same/other/ .turboturbo/pkgs/a/out/build/MANIFEST || true");
    let vars = without_mounts(&sample);
    assert_eq!(sample.verify(&vars, "--filter=!@tt-cache/b").await, Ok(false));
}

#[tokio::test]
async fn what_cannot_be_verified() {
    let sample = Sample::new("");
    let vars = without_mounts(&sample);
    let why = sample.verify(&vars, "").await.unwrap_err();
    assert!(why.starts_with("b#build must be rebuilt at"), "its outputs name the folder: {why}");
    assert_eq!(sample.calls().len(), 1, "not built elsewhere");
    assert_eq!(sample.verify(&vars, "--task lint").await, Err("no cacheable task declares outputs".to_owned()));

    let sample = Sample::new("echo broken >&2; exit 5");
    assert!(sample.verify(&vars, "").await.unwrap_err().contains("the run in the checkout failed: exit status: 5"));

    let uncached = r#"echo '{"@tt-cache/a#build": "a secret"}' > .turboturbo/local/node_modules/state/uncached.json"#;
    let sample = Sample::new(uncached);
    assert!(sample.verify(&vars, "--filter=!@tt-cache/b").await.unwrap_err().contains("every sampled task ran uncached"));
}

#[tokio::test]
async fn a_task_that_ran_uncached_is_not_built_again() {
    let uncached =
        r#"[ -n "$TT_CACHE_VERIFY_COPY" ] || echo '{"@tt-cache/b#build": "a secret"}' > .turboturbo/local/node_modules/state/uncached.json"#;
    let sample = Sample::new(uncached);
    assert_eq!(sample.verify(&without_mounts(&sample), "").await, Ok(true));
    let calls = sample.calls();
    assert!(calls[0].contains("--filter=@tt-cache/a --filter=@tt-cache/b") && !calls[1].contains("tt-cache/b"));
}

use std::process::{Command, Output, Stdio};

use super::*;
use crate::{inputs, tests::Sample};

/// A workspace with these crates, each with the rest of its manifest. `root` goes into the manifest of the workspace.
fn sample(members: &[(&str, &str)], root: &str, others: &[(&str, &str)]) -> Sample {
    let names = members.iter().map(|(dir, _)| format!("{dir:?}")).collect::<Vec<_>>().join(", ");
    let sample =
        Sample::new(&[("Cargo.toml", &format!("[workspace]\nresolver = \"2\"\nmembers = [{names}]\n{root}")), ("Cargo.lock", "version = 4")]);
    for (dir, rest) in [members, others].concat() {
        let name = split(dir).1;
        sample.write(&format!("{dir}/Cargo.toml"), &format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}"));
        sample.write(&format!("{dir}/src/lib.rs"), "");
    }
    sample.git(&["add", "-A"]);
    sample
}

async fn projects(sample: &Sample) -> BTreeMap<String, Project> {
    let mut findings = Findings::default();
    let projects = find(&sample.repository(), &mut findings).await.unwrap();
    assert!(!projects.is_empty(), "{:?}", findings.warnings);
    projects.into_iter().map(|project| (project.dir.clone(), project)).collect()
}

fn why(project: &Project, task: &str) -> String {
    project.tasks[task].uncached.clone().unwrap_or_default()
}

#[tokio::test]
async fn crates_that_are_no_members_are_inputs() {
    let sample = sample(
        &[("crates/a", "[dependencies]\nlocal = { path = \"../../local\" }"), ("crates/b", "")],
        "exclude = [\"local\", \"vendor\"]\n[patch.crates-io]\npatched = { path = \"vendor/patched\" }",
        &[("local", ""), ("vendor/inner", ""), ("vendor/patched", "[dependencies]\ninner = { path = \"../inner\" }")],
    );
    let projects = projects(&sample).await;
    for dir in ["crates/a", "crates/b"] {
        for shared in ["local/**", "vendor/inner/**", "vendor/patched/**"] {
            assert!(projects[dir].shared_inputs.contains(&shared.to_owned()), "{dir} {shared}");
        }
        assert_eq!(why(&projects[dir], "build"), "");
    }
    // a crate can include any file in Git, so only the folder of Cargo is left out
    let inputs = inputs::of(&projects["crates/a"], &sample.repository(), &mut Findings::default());
    assert!(inputs.contains(&"$TURBO_ROOT$/../local/**".to_owned()) && inputs.contains(&"!$TURBO_ROOT$/../local/target/**".to_owned()));
    assert!(!inputs.iter().any(|input| ["/dist/", "/bin/", "/**/target/"].iter().any(|folder| input.contains(folder))), "{inputs:?}");
}

#[tokio::test]
async fn what_no_key_can_cover_is_not_cached() {
    let back = [("v", "[dependencies]\nh = { path = \"../h\" }")];
    let sample_with_loop = sample(&[("x", "[dependencies]\nv = { path = \"../v\" }"), ("h", "")], "exclude = [\"v\"]", &back);
    assert!(why(&projects(&sample_with_loop).await["x"], "build").contains("depends on the member h"));

    let outside = sample(&[("other", "")], "", &[]);
    let path = outside.path("other");
    let inside = sample(&[("a", &format!("[dependencies]\nother = {{ path = {path:?} }}"))], "", &[]);
    assert!(why(&projects(&inside).await["a"], "build").contains("outside the repository"));

    let sample = sample(&[("a", ""), ("b", "[[bin]]\nname = \"b\"\npath = \"src/lib.rs\"")], "", &[]);
    sample.write(".cargo/config.toml", "paths = [\"../x\"]");
    assert!(why(&projects(&sample).await["a"], "test").contains("overrides crates by path"));
    sample.write(".cargo/config.toml", "[build]\ntarget = \"x86_64-unknown-linux-gnu\"");
    let project = &projects(&sample).await["b"];
    assert!(why(project, "build").contains("build.target") && why(project, "test").is_empty());
    assert!(project.tasks["build"].outputs.is_empty());
    std::fs::remove_file(sample.path("Cargo.lock")).unwrap();
    assert!(why(&projects(&sample).await["a"], "build").contains("never creates one"));
    assert!(!sample.path("Cargo.lock").exists());
}

#[tokio::test]
async fn files_of_the_user_in_target_are_inputs() {
    let sample = sample(&[("x", ""), ("y", "")], "", &[]);
    sample.write("x/src/target/a.txt", "");
    sample.write("y/target/a.txt", "");
    sample.git(&["add", "-A", "-f"]);
    let (projects, repository) = (projects(&sample).await, sample.repository());
    let leaves_out =
        |dir: &str| inputs::of(&projects[dir], &repository, &mut Findings::default()).contains(&format!("!$TURBO_ROOT$/../{dir}/target/**"));
    assert!(leaves_out("x") && !leaves_out("y"));
}

#[tokio::test]
async fn a_dev_dependency_is_only_for_the_tests() {
    let members = [("a", "[dev-dependencies]\nfake = { path = \"../fake\" }"), ("fake", "[dependencies]\na = { path = \"../a\" }")];
    let found = projects(&sample(&members, "", &[])).await;
    let (a, fake) = (&found["a"], &found["fake"]);
    assert!(a.deps.is_empty() && fake.deps == BTreeSet::from([a.key()]));
    assert_eq!(a.links, BTreeMap::from([("test".to_owned(), vec![Link { project: fake.key(), task: "build".to_owned(), reads: false }])]));
    assert_eq!((why(a, "build"), why(a, "test")), (String::new(), String::new()));
}

/// Runs the command with programs that write down their call. Returns whether it succeeded, and what `cargo` got as `RUSTC_WRAPPER`.
fn run(sccache_works: bool, builds_alone: bool) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let put = |name: &str, text: String| {
        let path = dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        assert!(Command::new("chmod").arg("+x").arg(path).status().unwrap().success());
    };
    let log = dir.path().join("log");
    put("cargo", format!("echo ${{RUSTC_WRAPPER:-none}} >> {}; [ -z \"$RUSTC_WRAPPER\" ] && {builds_alone}", log.display()));
    put("sccache", sccache_works.to_string());
    let path = std::env::join_paths([dir.path().to_owned()].into_iter().chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let Output { status, .. } = Command::new("sh")
        .args(["-c", &command("build", "x", "--locked")])
        .envs([("PATH", &*path), ("RUSTC_WRAPPER", "sccache".as_ref())])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (status.success(), std::fs::read_to_string(log).unwrap().replace('\n', " "))
}

#[test]
fn only_a_broken_sccache_is_left_out() {
    assert_eq!(run(false, true), (true, "sccache none ".to_owned()));
    assert_eq!(run(true, true), (false, "sccache ".to_owned()));
    assert_eq!(run(false, false), (false, "sccache none ".to_owned()));
}

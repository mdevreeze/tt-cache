use std::process::{Command, Output, Stdio};

use super::*;
use crate::{inputs, tests::Sample};

/// A workspace with these crates, each with the rest of its manifest. `root` goes into the manifest of the workspace.
fn sample(members: &[(&str, &str)], root: &str, others: &[(&str, &str)]) -> Sample {
    let names = members.iter().map(|(dir, _)| format!("{dir:?}")).collect::<Vec<_>>().join(", ");
    let sample =
        Sample::new(&[("Cargo.toml", &format!("[workspace]\nresolver = \"2\"\nmembers = [{names}]\n{root}")), ("Cargo.lock", "version = 4")]);
    for (dir, rest) in [members, others].concat() {
        write_crate(&sample, dir, rest);
    }
    sample.git(&["add", "-A"]);
    sample
}

fn write_crate(sample: &Sample, dir: &str, rest: &str) {
    let name = split(dir).1;
    sample.write(&format!("{dir}/Cargo.toml"), &format!("[package]\nname = {name:?}\nversion = \"0.1.0\"\nedition = \"2021\"\n{rest}"));
    sample.write(&format!("{dir}/src/lib.rs"), "");
}

/// By their names.
async fn projects(sample: &Sample) -> BTreeMap<String, Project> {
    let mut findings = Findings::default();
    let projects = find(&sample.repository(), &mut findings).await.unwrap();
    assert!(!projects.is_empty(), "{:?}", findings.warnings);
    projects.into_iter().map(|project| (project.slug.clone(), project)).collect()
}

async fn workspace(sample: &Sample) -> Project {
    projects(sample).await.remove("rust-workspace").unwrap()
}

fn why(project: &Project, task: &str) -> String {
    project.tasks[task].uncached.clone().unwrap_or_default()
}

fn inputs_of(project: &Project, sample: &Sample) -> Vec<String> {
    inputs::of(project, &sample.repository(), &mut Findings::default())
}

const PROGRAM: &str = "[[bin]]\nname = \"tool\"\npath = \"src/lib.rs\"\n";

#[tokio::test]
async fn one_project_for_each_workspace() {
    let gated = "[features]\nserver = []\n[[bin]]\nname = \"gated\"\npath = \"src/lib.rs\"\nrequired-features = [\"server\"]";
    // `a` and `fake` need each other
    let members =
        [("crates/a", "[dev-dependencies]\nfake = { path = \"../fake\" }"), ("crates/fake", "[dependencies]\na = { path = \"../a\" }"), ("b", gated)];
    let sample = sample(&members, "exclude = [\"alone\", \"rooted\", \"more\"]", &[("alone", &format!("{PROGRAM}[workspace]"))]);
    write_crate(&sample, "rooted", "[workspace]\nmembers = [\"in\"]");
    write_crate(&sample, "rooted/in", "");
    sample.write("more/Cargo.toml", "[workspace]\nmembers = [\"x\", \"y\"]");
    write_crate(&sample, "more/x", PROGRAM);
    write_crate(&sample, "more/y", "");
    let projects = projects(&sample).await;
    assert_eq!(projects.keys().collect::<Vec<_>>(), ["rust-alone", "rust-more", "rust-rooted", "rust-workspace"]);

    let all = &projects["rust-workspace"];
    assert_eq!((all.dir.as_str(), &*all.dirs), ("", &["b", "crates/a", "crates/fake"].map(str::to_owned)[..]));
    let build = &all.tasks["build"];
    assert_eq!((&build.outputs, &build.optional), (&vec!["target/debug/gated".to_owned()], &build.outputs));
    assert_eq!((&*build.native, &*all.tasks["test"].native), ("cargo build --workspace --locked", "cargo test --workspace --locked"));
    assert_eq!((why(all, "build"), why(all, "test"), all.deps.len()), (String::new(), String::new(), 0));
    assert_eq!(projects["rust-more"].tasks["build"].outputs, ["more/target/debug/tool"]);
    assert!(projects["rust-rooted"].dirs.is_empty(), "the crate in its folder can use every file there");

    let inputs = inputs_of(all, &sample);
    let has = |path: &str| inputs.contains(&format!("$TURBO_ROOT$/../{path}"));
    assert!(["b/**", "crates/a/**", "crates/fake/**", "Cargo.toml", "Cargo.lock"].into_iter().all(has), "{inputs:?}");
    assert!(!["**", "alone/**", "crates/**"].into_iter().any(has), "a file of another project: {inputs:?}");
}

#[tokio::test]
async fn members_that_are_left_out() {
    let members = [
        ("a", "[dependencies]\nneeded = { path = \"../ex/needed\" }"),
        ("ex/needed", "[dependencies]\ndeep = { path = \"../deep\" }"),
        ("ex/deep", ""),
    ];
    let sample = sample(&[&members[..], &[("ex/gone", PROGRAM)]].concat(), "", &[]);
    sample.write("turboturbo.toml", "exclude = [\"ex\"]");
    let all = &workspace(&sample).await;
    assert_eq!(all.tasks["build"].native, "cargo build --workspace --exclude deep --exclude gone --exclude needed --locked");
    assert_eq!(all.dirs, ["a", "ex/deep", "ex/needed"]);
    assert!(all.shared_inputs.contains(&"ex/gone/Cargo.toml".to_owned()) && all.tasks["build"].outputs.is_empty());

    sample.write("turboturbo.toml", "exclude = [\"ex\", \"a\"]");
    assert!(find(&sample.repository(), &mut Findings::default()).await.unwrap().is_empty());
}

#[tokio::test]
async fn crates_that_are_no_members_are_inputs() {
    let sample = sample(
        &[("crates/a", "[dependencies]\nlocal = { path = \"../../local\" }\nother = { path = \"../../more/other\" }"), ("crates/b", "")],
        "exclude = [\"local\", \"vendor\", \"more\"]\n[patch.crates-io]\npatched = { path = \"vendor/patched\" }",
        &[("local", ""), ("vendor/inner", ""), ("vendor/patched", "[dependencies]\ninner = { path = \"../inner\" }"), ("more/other", "")],
    );
    sample.write("more/Cargo.toml", "[workspace]\nmembers = [\"other\"]");
    let all = workspace(&sample).await;
    for shared in ["local/**", "vendor/inner/**", "vendor/patched/**", "more/other/**", "more/Cargo.toml"] {
        assert!(all.shared_inputs.contains(&shared.to_owned()), "{shared}");
    }
    assert_eq!(why(&all, "build"), "");
    // a crate can include any file in Git, so only the folder of Cargo is left out
    let inputs = inputs_of(&all, &sample);
    assert!(inputs.contains(&"$TURBO_ROOT$/../local/**".to_owned()) && inputs.contains(&"!$TURBO_ROOT$/../local/target/**".to_owned()));
    assert!(!inputs.iter().any(|input| ["/dist/", "/bin/", "/**/target/"].iter().any(|folder| input.contains(folder))), "{inputs:?}");
}

#[tokio::test]
async fn what_no_key_can_cover_is_not_cached() {
    let back = [("v", "[dependencies]\nh = { path = \"../h\" }")];
    let sample_with_loop = sample(&[("x", "[dependencies]\nv = { path = \"../v\" }"), ("h", "")], "exclude = [\"v\"]", &back);
    assert_eq!(why(&workspace(&sample_with_loop).await, "build"), "", "the member is in the key");

    let outside = sample(&[("other", "")], "", &[]);
    let path = outside.path("other");
    let inside = sample(&[("a", &format!("[dependencies]\nother = {{ path = {path:?} }}")), ("b", "")], "", &[]);
    assert!(why(&workspace(&inside).await, "build").contains("outside the repository"));

    let sample = sample(&[("a", ""), ("b", PROGRAM)], "", &[]);
    sample.write(".cargo/config.toml", "paths = [\"../x\"]");
    assert!(why(&workspace(&sample).await, "test").contains("overrides crates by path"));
    sample.write(".cargo/config.toml", "[build]\ntarget = \"x86_64-unknown-linux-gnu\"");
    let all = workspace(&sample).await;
    assert!(why(&all, "build").contains("build.target") && why(&all, "test").is_empty());
    assert!(all.tasks["build"].outputs.is_empty());
    std::fs::remove_file(sample.path(".cargo/config.toml")).unwrap();
    write_crate(&sample, "a", PROGRAM);
    let all = workspace(&sample).await;
    assert!(why(&all, "build").contains("the bin(s) tool") && all.tasks["build"].outputs.is_empty());
    std::fs::remove_file(sample.path("Cargo.lock")).unwrap();
    assert!(why(&workspace(&sample).await, "build").contains("never creates one"));
    assert!(!sample.path("Cargo.lock").exists());
}

#[tokio::test]
async fn files_that_builds_seldom_read() {
    let sample = sample(&[("x", ""), ("y", "")], "", &[]);
    sample.write("turboturbo.toml", "[[override]]\nproject = \".\"\nunread = [\"x/notes/**\"]");
    let (mut all, mut findings) = ([workspace(&sample).await], Findings::default());
    crate::links::apply_overrides(&sample.repository(), &mut all, &mut findings);
    let mut inputs = inputs_of(&all[0], &sample);
    inputs.extend(inputs::seldom_read(&all[0], "test"));
    for path in ["x/*.md", "y/docs/**/*.md", "y/.github/**", "x/notes/**"] {
        assert!(inputs.contains(&format!("!$TURBO_ROOT$/../{path}")), "{path}: {inputs:?}");
    }
    assert_eq!(inputs::seldom_read(&all[0], "lint").count(), 0, "a linter reads all that it finds");
    assert!(findings.errors.is_empty() && findings.notes[0].contains("never reads x/notes/**"), "{findings:?}");
}

#[tokio::test]
async fn files_of_the_user_in_target_are_inputs() {
    let sample = sample(&[("x", ""), ("y", "")], "", &[]);
    sample.write("x/src/target/a.txt", "");
    sample.write("y/target/a.txt", "");
    sample.git(&["add", "-A", "-f"]);
    let inputs = inputs_of(&workspace(&sample).await, &sample);
    let leaves_out = |dir: &str| inputs.contains(&format!("!$TURBO_ROOT$/../{dir}/target/**"));
    assert!(leaves_out("x") && !leaves_out("y"));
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
        .args(["-c", &with_sccache("cargo build --locked")])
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

use serde_json::json;

use super::*;
use crate::{links, tests::Sample};

/// A workspace of these packages, and other files.
fn sample(packages: &[(&str, Value)], files: &[(&str, &str)]) -> Sample {
    let root = [("package.json", r#"{ "workspaces": ["p/*"] }"#), ("pnpm-lock.yaml", "")];
    let sample = Sample::new(&[&root, files].concat());
    for (dir, package) in packages {
        sample.write(&format!("{dir}/package.json"), &package.to_string());
    }
    sample.git(&["add", "-A"]);
    sample
}

async fn projects(sample: &Sample) -> (Vec<Project>, Findings) {
    let mut findings = Findings::default();
    let projects = find(&sample.repository(), &mut findings).await.unwrap();
    (projects, findings)
}

async fn build(package: Value, files: &[(&str, &str)]) -> Task {
    projects(&sample(&[("p/a", package)], files)).await.0[0].tasks["build"].clone()
}

#[tokio::test]
async fn outputs_are_where_the_entries_are() {
    let with_types = json!({ "build": "npm run types && tsup", "types": "tsc -p ." });
    for (mut package, file, expected) in [
        (json!({ "main": "dist/cjs/i.js", "types": "./dist/i.d.ts" }), None, &["dist/**"][..]),
        (json!({ "main": "build/old/i.cjs", "exports": { ".": { "import": { "types": "./build/new/i.d.ts" } } } }), None, &["build/**"]),
        (json!({ "main": "build/i.js", "scripts": with_types }), None, &["build/**", "out/**"]),
        (json!({ "main": "lib/out/i.js" }), Some("lib/a.ts"), &["lib/out/**"]),
        (json!({ "main": "src/i.ts", "publishConfig": { "main": "esm/i.js" } }), Some("src/i.ts"), &["esm/**"]),
        (json!({ "main": "index.js", "exports": { "./*": "./types/*.d.ts" } }), None, &["index.js", "types/**"]),
        (json!({ "main": "dist/i.js", "files": ["dist", "!dist/x", "src", "more", "LICENSE", "*.d.ts"] }), Some("src/i.ts"), &["dist/**", "more/**"]),
        (json!({ "main": "../x/i.js", "bin": { "a": "src/i.ts" } }), Some("src/i.ts"), &["out/**"]),
        (json!({}), None, &["out/**"]),
    ] {
        if package.get("scripts").is_none() {
            package["scripts"] = json!({ "build": "tsup" });
        }
        let file = file.map(|file| format!("p/a/{file}"));
        let mut files = vec![("p/a/tsconfig.json", r#"{ "compilerOptions": { "outDir": "out" } }"#)];
        files.extend(file.as_deref().map(|file| (file, "")));
        let task = build(package.clone(), &files).await;
        assert_eq!(task.outputs, expected.iter().map(|path| format!("p/a/{path}")).collect::<Vec<_>>(), "{package}");
        assert_eq!(task.optional, task.outputs[1..], "{package}");
    }
}

#[tokio::test]
async fn a_type_check_makes_no_outputs() {
    assert!(build(json!({ "scripts": { "build": "tsc --noEmit" } }), &[]).await.outputs.is_empty());
    let task = build(json!({ "scripts": { "build": "tsc --noEmit && vite build" } }), &[]).await;
    assert_eq!((&task.outputs, &task.optional), (&vec!["p/a/dist/**".to_owned()], &vec!["p/a/dist/**".to_owned()]));
}

#[tokio::test]
async fn a_build_that_writes_somewhere_else_does_not_start() {
    let package = |arguments: &str| json!({ "scripts": { "build": format!("tsc -p tsconfig.json {arguments}") } });
    for (arguments, config, base) in [
        ("", r#"{ "compilerOptions": { "outDir": "../shared" } }"#, "{}"),
        ("", r#"{ "extends": "../../base.json" }"#, r#"{ "compilerOptions": { "outDir": "./shared" } }"#),
        ("", r#"{ "compilerOptions": { "outDir": "src" } }"#, "{}"),
        ("", r#"{ "compilerOptions": { "outDir": "." } }"#, "{}"),
        ("--outDir ../x", r#"{ "compilerOptions": { "outDir": "out" } }"#, "{}"),
    ] {
        let task = build(package(arguments), &[("p/a/tsconfig.json", config), ("base.json", base), ("p/a/src/i.ts", "")]).await;
        assert_eq!(task.steps.last().unwrap(), "false", "{arguments} {config}");
        assert!(task.outputs.is_empty() && task.uncached.is_some(), "{arguments} {config}");
    }
    for arguments in ["--outDir \"shared out\"", "--outDir='shared out'", "--outDir shared\\ out", "--outDir shared\" \"out"] {
        assert_eq!(build(package(arguments), &[]).await.outputs, ["p/a/shared out/**"], "{arguments}");
    }
}

#[tokio::test]
async fn a_loop_of_dev_dependencies_is_cut() {
    let package = |name: &str, field: &str, needs: &[&str]| {
        let needs: Map<_, _> = needs.iter().map(|name| ((*name).to_owned(), json!("workspace:*"))).collect();
        json!({ "name": name, "scripts": { "build": "x" }, field: needs })
    };
    let (projects, findings) = projects(&sample(
        &[("p/a", package("a", "devDependencies", &["b", "c"])), ("p/b", package("b", "dependencies", &["a"])), ("p/c", package("c", "x", &[]))],
        &[],
    ))
    .await;
    let needs = |at: usize| projects[at].deps.iter().map(|(_, dir)| dir.as_str()).collect::<Vec<_>>();
    assert_eq!((needs(0), needs(1)), (vec!["p/c"], vec!["p/a"]));
    assert!(projects[0].tasks["build"].uncached.as_ref().unwrap().contains("cycle with b"));
    assert!(projects[1].tasks["build"].uncached.is_none());
    assert_eq!(findings.warnings.len(), 1);

    let hard = sample(&[("p/a", package("a", "dependencies", &["b"])), ("p/b", package("b", "peerDependencies", &["a"]))], &[]);
    let (projects, findings) = self::projects(&hard).await;
    assert!(projects.iter().all(|project| project.deps.len() == 1 && project.tasks["build"].uncached.is_none()));
    assert!(findings.warnings.len() == 2 && findings.warnings[0].contains("not only dev-dependencies"));
}

#[tokio::test]
async fn which_folders_are_packages() {
    let folders = async |files: &[(&str, &str)]| {
        let mut findings = Findings::default();
        let sample = Sample::new(files);
        let repository = sample.repository();
        let Some(js) = &repository.javascript else { return Ok((BTreeSet::new(), 0)) };
        workspace::packages(&repository, js, &mut findings).await.map(|found| (found, findings.warnings.len()))
    };
    let all = |patterns: &'static str| {
        let others = ["packages/ok", "packages/old/z", "node_modules/x", "packages/ok/node_modules/y", "packages/ok/dist/z"];
        let mut files = vec![("package.json".to_owned(), patterns)];
        files.extend(others.map(|dir| (format!("{dir}/package.json"), "{}")));
        files
    };
    let find = async |patterns| {
        let files = all(patterns);
        folders(&files.iter().map(|(path, text)| (path.as_str(), *text)).collect::<Vec<_>>()).await
    };
    let set = |dirs: &[&str]| dirs.iter().map(|dir| (*dir).to_owned()).collect::<BTreeSet<_>>();
    let patterns = r#"{ "workspaces": ["**/*", "!**/old/**", "!packages/ok/dist/**"] }"#;
    assert_eq!(find(patterns).await, Ok((set(&["packages/ok"]), 1)), "it would match .turboturbo/pkgs/*, too");
    assert_eq!(find(r#"{ "workspaces": { "packages": ["packages/*"] } }"#).await, Ok((set(&["packages/ok"]), 0)));
    assert_eq!(find("{}").await, Ok((set(&[""]), 0)));
    assert_eq!(find(r#"{ "workspaces": ["{apps,packages}/{o,a}k", "{x,packages/old}/*"] }"#).await, Ok((set(&["packages/ok", "packages/old/z"]), 0)));
    assert!(find(r#"{ "workspaces": ["packages/{1..3}"] }"#).await.is_err());
    assert_eq!(folders(&[]).await, Ok((set(&[]), 0)));
}

#[tokio::test]
async fn settings_of_the_user() {
    let package = json!({ "name": "a", "main": "x/i.js", "scripts": { "build": "x" } });
    let user = json!({ "name": "b", "dependencies": { "a": "workspace:*" } });
    let with = async |settings: &str| {
        let sample = sample(&[("p/a", package.clone()), ("p/b", user.clone())], &[("turboturbo.toml", settings), ("samples/x/Cargo.toml", "")]);
        let repository = sample.repository();
        let mut findings = Findings::default();
        let mut projects = links::drop_excluded(&repository, find(&repository, &mut findings).await.unwrap(), &mut findings);
        links::apply_overrides(&repository, &mut projects, &mut findings);
        (projects, repository.named("Cargo.toml").count(), findings.errors)
    };
    let (projects, _, errors) = with("[[override]]\nproject = \"p/a\"\noutputs = [\"b/**\", \"c.js\"]").await;
    assert_eq!(projects[0].tasks["build"].outputs, ["p/a/b/**", "p/a/c.js"]);
    assert!(errors.is_empty(), "{errors:?}");
    let (projects, crates, errors) = with("exclude = [\"samples\", \"p/b\"]").await;
    assert_eq!((projects.len(), crates, errors), (1, 0, vec![]));
    assert!(with("exclude = [\"p/a\"]").await.2[0].contains("p/b depends on it"));
    assert!(with("[[override]]\nproject = \"p/c\"\nsecrets = \"exclude\"").await.2[0].contains("names no (unique) project"));
}

#[tokio::test]
async fn a_byte_order_mark() {
    let sample = Sample::new(&[("package.json", "\u{feff}{ \"name\": \"a\", \"scripts\": { \"build\": \"x\", \"test\": \"x\" } }")]);
    let (projects, findings) = projects(&sample).await;
    assert_eq!(projects[0].tasks.len(), 2);
    assert!(projects[0].tasks.values().all(|task| task.steps.last().unwrap() == "false"), "no lockfile");
    assert_eq!(findings.warnings.len(), 1);
}

#[tokio::test]
async fn a_released_version_of_a_package_in_the_workspace() {
    let lockfile = |version: &str| {
        format!(
            "lockfileVersion: '9.0'\n\nimporters:\n\n  p/a: {{}}\n\n  p/b:\n    devDependencies:\n      a:\n        specifier: ^1.0.0\n        \
             version: {version}\n\npackages:\n\n  a@1.0.0: {{}}\n\nsnapshots:\n\n  a@1.0.0: {{}}\n"
        )
    };
    let package = |name: &str, needs: Value| json!({ "name": name, "scripts": { "build": "x", "test": "x" }, "devDependencies": needs });
    let sample = sample(&[("p/a", package("a", json!({}))), ("p/b", package("b", json!({ "a": "^1.0.0" })))], &[]);
    let rendered = async |version: &str| {
        sample.write("pnpm-lock.yaml", &lockfile(version));
        let (repository, (mut projects, mut findings)) = (sample.repository(), projects(&sample).await);
        crate::graph::find_restores(&mut projects);
        let facts = crate::render::Facts {
            secret_files: Vec::new(),
            public_env: Vec::new(),
            filters: BTreeMap::new(),
        };
        let files = crate::render::render(&repository, &projects, &facts, &mut findings);
        let read = |name: &str| serde_json::from_str::<Value>(&files[name]).unwrap();
        (read("turbo.json")["tasks"].clone(), read("manifest.json"))
    };
    let reads_a = |task: &Value| task["inputs"].as_array().unwrap().contains(&json!("$TURBO_ROOT$/../p/a/**"));
    let (linked, with_link) = rendered("link:../a").await;
    let (released, with_release) = rendered("1.0.0").await;
    let [build, test] = ["@tt-cache/js-b#build", "@tt-cache/js-b#test"];
    assert_eq!((&linked[build]["dependsOn"], reads_a(&linked[build])), (&json!(["^build"]), false));
    assert_eq!((&released[build]["dependsOn"], reads_a(&released[build])), (&json!([]), true));
    assert_eq!(released[test], linked[test], "a test can read the sources of the other package");
    let restores = |manifest: &Value| manifest["projects"]["js-b"]["restores"].clone();
    assert_eq!((&restores(&with_link)["build"], &restores(&with_release)["build"]), (&json!([["js-a", "build"]]), &Value::Null));
    assert_ne!(with_link["graph"]["pnpm-lock.yaml"], with_release["graph"]["pnpm-lock.yaml"], "the graph is out of date");
}

#[tokio::test]
async fn the_other_package_managers() {
    let package = json!({ "name": "a", "main": "dist/a.js", "scripts": { "build": "x" } });
    let settings = "npmAuthToken: \"${NPM_TOKEN}\"\n";
    for (lockfile, step) in [("package-lock.json", "npm run build"), ("bun.lock", "bun run build"), ("yarn.lock", "NPM_TOKEN= yarn run build")] {
        let files = [("package.json", r#"{ "workspaces": ["p/*"] }"#), (lockfile, ""), (".yarnrc.yml", settings)];
        let sample = Sample::new(&files);
        sample.write("p/a/package.json", &package.to_string());
        sample.git(&["add", "-A"]);
        let (projects, findings) = projects(&sample).await;
        let build = &projects[0].tasks["build"];
        assert_eq!((&build.steps, &build.uncached), (&vec![step.to_owned()], &None));
        assert_eq!(projects[0].shared_inputs, [".yarnrc.yml", "package.json", "patches/**"], "their lockfiles do not say what is in a patch");
        assert!(findings.warnings.is_empty(), "{:?}", findings.warnings);
    }
}

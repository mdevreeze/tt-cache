use std::{os::unix::fs::PermissionsExt, path::Path};

use tt_cache_run::Vars;

use super::*;
use crate::{dotnet::find, project::Project, repository::Findings, tests::Sample};

/// Notes which project it was asked about. A project imports what it names in `Import`, and its items are those of the real MSBuild for this sample.
const DOTNET: &str = r#"#!/bin/sh
here=$(dirname "$0")
[ "$1" != --version ] || { cat "$here/version"; exit; }
file=$2
echo "$file" >> "$here/calls"
for last; do :; done
case $last in
  -preprocess:*)
    line=$(printf '=%.0s' $(seq 140))
    for path in "$file" "$here/sdk/$(cat "$here/version")/Sdk.props" $(sed -n "s|.*Import Project=\"\([^\"]*\)\".*|$(dirname "$file")/\1|p" "$file"); do
      printf '<!--\n%s\n%s\n%s\n-->\n' "$line" "$path" "$line"
    done > "${last#-preprocess:}" ;;
  -getProperty:OutDir,IntermediateOutputPath) echo '{"Properties": {"OutDir": "/tt-probe-w/x", "IntermediateOutputPath": ""}}' ;;
  *) echo "{\"Properties\": {\"TargetFramework\": \"net9.0\", \"OutDir\": \"$(dirname "$file")/bin/\", \"AssemblyName\": \"A\"},
       \"Items\": {\"Compile\": [{\"FullPath\": \"$(dirname "$file")/x.cs\"}, {\"FullPath\": \"$(dirname "$(dirname "$file")")/shared/s.cs\"}]}}" ;;
esac
"#;

struct Case {
    sample: Sample,
    tools: tempfile::TempDir,
    vars: Vars,
    entries: BTreeMap<String, Entry>,
}

impl Case {
    fn new() -> Self {
        let sample = Sample::new(&[
            ("a/a.csproj", "<Project>\n<Import Project=\"../own.props\" />\n</Project>"),
            ("a/x.cs", ""),
            ("b/b.csproj", "<Project/>"),
            ("own.props", "<Project/>"),
            ("shared/s.cs", ""),
        ]);
        let tools = tempfile::tempdir().unwrap();
        fs::write(tools.path().join("dotnet"), DOTNET).unwrap();
        fs::set_permissions(tools.path().join("dotnet"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(tools.path().join("version"), "10.0.100\n").unwrap();
        fs::create_dir_all(tools.path().join("sdk/10.0.100")).unwrap();
        fs::write(tools.path().join("sdk/10.0.100/Sdk.props"), "").unwrap();
        let mut vars = Vars::inherited();
        vars.set("PATH", format!("{}:{}", tools.path().display(), vars.get("PATH").unwrap()));
        Self { sample, tools, vars, entries: BTreeMap::new() }
    }

    /// The projects, and the folders of those that MSBuild was asked about.
    async fn find_in(&mut self, sample: &Sample) -> (Vec<Project>, String) {
        let mut repository = sample.repository();
        repository.vars = self.vars.clone();
        let file = serde_json::json!({ "ttVersion": "1", "examined": self.entries });
        repository.examined = Known::read([file], "1");
        let calls = self.tools.path().join("calls");
        let _ = fs::remove_file(&calls);
        let mut findings = Findings::default();
        let projects = find(&repository, &mut findings).await.unwrap();
        self.entries = findings.examined;
        let asked = fs::read_to_string(calls).unwrap_or_default();
        let folders: BTreeSet<_> = asked.lines().filter_map(|line| Path::new(line).parent()?.file_name()?.to_str()).collect();
        (projects, folders.into_iter().collect::<Vec<_>>().join(" "))
    }

    async fn asked(&mut self) -> String {
        let sample = std::mem::replace(&mut self.sample, Sample::new(&[]));
        let (known, asked) = self.find_in(&sample).await;
        // the same as without the entries
        let entries = std::mem::take(&mut self.entries);
        let (fresh, _) = self.find_in(&sample).await;
        assert_eq!(format!("{known:?}"), format!("{fresh:?}"));
        self.entries = entries;
        self.sample = sample;
        asked
    }
}

#[tokio::test]
async fn only_what_a_change_can_reach() {
    let mut case = Case::new();
    assert_eq!(case.asked().await, "a b");
    assert_eq!(case.asked().await, "");
    for (path, text, expected) in [
        ("a/x.cs", "changed", ""),
        ("b/b.csproj", "<Project></Project>", "b"),
        ("own.props", "<Project></Project>", "a"),
        ("shared/new.cs", "", "a b"),
        ("a/first.odd", "", "a"),
        ("a/obj/made.other", "", ""),
        ("c/new.props", "<Project/>", "a b"),
        ("c/new.props", "<Project></Project>", ""),
        ("global.json", "{}", "a b"),
        ("global.json", "{ }", "a b"),
    ] {
        case.sample.write(path, text);
        assert_eq!(case.asked().await, expected, "{path}");
        assert_eq!(case.asked().await, "", "{path}");
    }
    fs::write(case.tools.path().join("version"), "10.0.101").unwrap();
    fs::create_dir_all(case.tools.path().join("sdk/10.0.101")).unwrap();
    fs::write(case.tools.path().join("sdk/10.0.101/Sdk.props"), "").unwrap();
    assert_eq!(case.asked().await, "a b", "another SDK");
}

#[tokio::test]
async fn what_is_not_kept() {
    let mut case = Case::new();
    case.asked().await;
    case.sample.write("own.props", "<Project><X>$([System.IO.File]::ReadAllText('v.txt'))</X></Project>");
    assert_eq!(case.asked().await, "a");
    assert_eq!(case.asked().await, "a", "it can read any file");
    case.sample.write("own.props", "<Project><X>$(Some_Name)</X></Project>");
    assert_eq!((case.asked().await, case.asked().await), ("a".to_owned(), String::new()));
    case.vars.set("SOME_NAME", "1");
    assert_eq!(case.asked().await, "a", "a variable of the environment is a property");
    assert_eq!(case.asked().await, "a");
    case.vars.set("Configuration", "Debug");
    assert_eq!(case.asked().await, "a b");
}

#[tokio::test]
async fn in_another_checkout() {
    let (mut case, other) = (Case::new(), Case::new());
    let sample = std::mem::replace(&mut case.sample, other.sample);
    let (before, _) = case.find_in(&sample).await;
    let text = serde_json::to_string(&case.entries).unwrap();
    assert!(!text.contains(sample.path("").to_str().unwrap().trim_end_matches('/')) && text.contains(CHECKOUT), "{text}");
    let sample = std::mem::replace(&mut case.sample, Sample::new(&[]));
    let (after, asked) = case.find_in(&sample).await;
    assert_eq!((asked.as_str(), format!("{after:?}")), ("", format!("{before:?}")));
}

#[test]
fn the_place_of_the_checkout() {
    let sample = Sample::new(&[]);
    let repository = sample.repository();
    let (examined, root) = (Examined::new(&repository), repository.root.to_str().unwrap());
    for (text, plain) in [
        ("bin/Release; x", Some("bin/Release; x")),
        (root, Some("{checkout}")),
        (&*format!("{root}/a;{root}/b"), Some("{checkout}/a;{checkout}/b")),
        // the checkout can have a folder with its own name
        (&*format!("{root}{root}/a"), Some(&*format!("{{checkout}}{root}/a"))),
        (&*format!("{root}2/a"), None),
        ("/usr/lib/a", None),
        ("a;/usr/lib/b", None),
        ("https://example.com/a", Some("https://example.com/a")),
    ] {
        assert_eq!(examined.without_checkout(text).as_deref(), plain, "{text}");
        assert!(plain.is_none_or(|plain| examined.with_checkout(plain) == text), "{text}");
    }
}

#[test]
fn another_version_of_tt_cache() {
    let file = || serde_json::json!({ "ttVersion": "1", "examined": { "a": { "key": "k", "watched": {}, "answers": "" } } });
    assert_eq!((Known::read([file()], "1").0.len(), Known::read([file(), Value::Null], "2").0.len()), (1, 0));
}

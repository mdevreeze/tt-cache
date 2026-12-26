use serde_json::json;

use super::*;
use crate::{Error, checkout::tests::Sample};

fn documentation(assembly: &str) -> String {
    format!("<?xml version=\"1.0\"?>\n<doc>\n    <assembly>\n        <name>{assembly}</name>\n    </assembly>\n</doc>\n")
}

/// Without a pdb to look into, only the compile cache can tell. Whether the same file is in a package or in the checkout proves nothing: a target can give
/// the assembly of a build that name.
#[test]
fn every_documentation_file_counts() {
    for (what, files, counts) in [
        ("an unknown assembly", vec![("New.xml", documentation("New")), ("New.dll", "MZ new".into())], true),
        ("no documentation of an assembly", vec![("x.xml", "<doc/>".into())], false),
        ("the layout of Visual Basic", vec![("Lib.xml", documentation("\nLib\n")), ("Lib.dll", "MZ lib".into())], true),
        ("a folder of its own", vec![("doc/Lib.xml", documentation("Lib")), ("Lib.dll", "MZ lib".into())], true),
        ("no assembly", vec![("Lib.xml", documentation("Lib"))], true),
        ("no documentation", vec![("Lib.dll", "MZ lib".into())], false),
    ] {
        for seen in ["", "compiled", "uncached"] {
            let sample = Sample::new();
            let projects = json!({
                "lib": { "lang": "dotnet", "assemblies": { "Lib": "Lib/Lib.csproj" } },
                "other": { "lang": "dotnet", "assemblies": { "O": "O/O.csproj" } },
                "web": { "lang": "js" },
            });
            sample.write(".turboturbo/manifest.json", &json!({ "projects": projects }).to_string());
            let files: Vec<_> = files.iter().map(|(name, text)| (format!("Lib/bin/{name}"), text)).collect();
            files.iter().for_each(|(path, text)| sample.write(path, text));
            if !seen.is_empty() {
                // the events of another project do not count
                let root = sample.checkout.root_text();
                let events = format!("{root}/Lib/Lib.csproj|net9.0|\t{seen}\t\n{root}/O/O.csproj|net9.0|\tuncached\tx\n");
                sample.write(".turboturbo/local/node_modules/state/dncache/events/1.log", &events);
            }
            let (root, paths) = (sample.checkout.open_root().unwrap(), files.iter().map(|(path, _)| path.as_str()).collect());
            let result = check(&sample.checkout, "lib", &root, &paths);
            assert_eq!(matches!(result, Err(Error::Refused(_))), counts && seen != "compiled", "{what}, {seen}: {result:?}");
            check(&sample.checkout, "web", &root, &paths).unwrap();
        }
    }
}

#[test]
fn only_documentation_gets_an_old_date() {
    let sample = Sample::new();
    sample.write("Lib/obj/Release/Lib.xml", &documentation("Lib"));
    sample.write("Lib/obj/other.xml", "<doc/>");
    sample.state("docobj.json", &json!({ "lib": ["Lib/obj", "missing"] }));
    make_old(&sample.checkout, "lib", None).unwrap();
    let is_old = |path: &str| fs::metadata(sample.path(path)).unwrap().modified().unwrap() < SystemTime::now() - Duration::from_secs(86400);
    assert!(is_old("Lib/obj/Release/Lib.xml") && !is_old("Lib/obj/other.xml"));
}

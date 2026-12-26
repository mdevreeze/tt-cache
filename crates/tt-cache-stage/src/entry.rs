use std::{collections::BTreeMap, fs::File, io::Write, path::Path};

use serde::Deserialize;

use crate::{
    Limits,
    archive::members,
    leaks::{Leaks, Seen},
    policy::Policy,
};

/// `manifest.json` in an entry of the .NET compile cache.
#[derive(Deserialize)]
struct Manifest {
    /// The checksum of each member, or nothing when the compiler did not write that output.
    files: BTreeMap<String, serde_json::Value>,
    /// The real names. A member is judged by that: `generated.pem` is a key.
    names: BTreeMap<String, String>,
}

/// Whether an entry of the .NET compile cache may be uploaded: it holds exactly what it lists, and nothing that looks like a secret.
pub fn is_clean_entry(path: &Path, limits: Limits) -> bool {
    let check = || -> Option<()> {
        let mut members = members(File::open(path).ok()?, limits.bytes)?;
        let manifest: Manifest = serde_json::from_slice(&members.remove("manifest.json")?).ok()?;
        let listed = manifest.files.iter().filter(|(_, digest)| !digest.is_null()).map(|(member, _)| member);
        listed.eq(members.keys()).then_some(())?;
        let leaks = Leaks { policy: Policy::get(), limits, public: Vec::new(), root: None };
        for (member, data) in &members {
            let name = manifest.names.get(member).filter(|name| !name.is_empty() && !name.contains('/') && *name != "." && *name != "..")?;
            let mut file = tempfile::tempfile().ok()?;
            file.write_all(data).ok()?;
            leaks.check(name, &mut file, &mut Seen::default()).ok()?;
        }
        Some(())
    };
    check().is_some()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::json;

    use super::*;
    use crate::archive::tests::{PEM, zip};

    #[test]
    fn exactly_what_the_list_says_and_no_secret() {
        let dir = tempfile::tempdir().unwrap();
        let clean = |list: serde_json::Value, members: &[(&str, &str)]| {
            let manifest = list.to_string();
            let members: Vec<_> =
                [("manifest.json", manifest.as_bytes())].into_iter().chain(members.iter().map(|(name, data)| (*name, data.as_bytes()))).collect();
            let file = dir.path().join("entry.zip");
            fs::write(&file, zip(&members)).unwrap();
            is_clean_entry(&file, Limits::default())
        };
        let list = |name: &str| json!({ "files": { "0-OutputAssembly": "sum", "2-DocumentationFile": null }, "names": { "0-OutputAssembly": name } });
        let assembly = [("0-OutputAssembly", "MZ")];
        assert!(clean(list("App.dll"), &assembly));
        assert!(!clean(list("generated.pem"), &assembly), "judged by the real name");
        assert!(!clean(list("../App.dll"), &assembly) && !clean(list(""), &assembly));
        assert!(!clean(json!({ "files": { "0-OutputAssembly": "sum" }, "names": {} }), &assembly), "no name");
        assert!(!clean(list("App.dll"), &[("0-OutputAssembly", "MZ"), ("9-Unlisted", "?")]));
        assert!(!clean(list("App.dll"), &[]) && !clean(json!([]), &assembly));
        assert!(!clean(list("App.dll"), &[("0-OutputAssembly", PEM)]));
        assert!(!is_clean_entry(&dir.path().join("missing"), Limits::default()));
    }
}

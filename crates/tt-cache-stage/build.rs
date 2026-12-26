use std::{
    fs,
    path::{Path, PathBuf},
};

use sha2::{Digest, Sha256};

/// Puts a checksum of the sources into the program.
fn main() {
    println!("cargo::rerun-if-changed=src");
    println!("cargo::rerun-if-changed=../../tt-gen/policy.json");
    let mut files = vec![PathBuf::from("../../tt-gen/policy.json")];
    collect(Path::new("src"), &mut files);
    files.sort();
    let mut hash = Sha256::new();
    for file in files {
        let text = fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()));
        // a test changes nothing that is stored
        let code = text.split("\n#[cfg(test)]\n").next().unwrap_or_default();
        hash.update(format!("{}\n{}\n{code}", file.display(), code.len()));
    }
    let version: String = hash.finalize()[..8].iter().map(|byte| format!("{byte:02x}")).collect();
    println!("cargo::rustc-env=TT_CACHE_STAGE_VERSION={version}");
}

fn collect(folder: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(folder).expect("the sources").map(|entry| entry.expect("the sources").path()) {
        if entry.is_dir() {
            collect(&entry, files);
        } else if !entry.ends_with("tests.rs") {
            files.push(entry);
        }
    }
}

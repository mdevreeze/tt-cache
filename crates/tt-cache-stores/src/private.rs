//! What never goes into an archive: everybody who can read the cache can read it. A second line of defence, because only a store that was
//! filled from the lockfiles is archived at all.

use std::{fs, path::Path};

const NAMES: [&str; 18] = [
    ".env",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnpmrc",
    "nuget.config",
    ".netrc",
    "_netrc",
    ".pypirc",
    "pip.conf",
    ".git-credentials",
    "credentials",
    ".dockercfg",
    ".htpasswd",
    ".aws",
    ".azure",
    ".ssh",
    ".gnupg",
];
const STARTS: [&str; 6] = [".env.", "credentials.", "id_rsa", "id_ed25519", "id_ecdsa", "secrets."];
const ENDS: [&str; 8] = [".env", ".credentials", ".p12", ".pfx", ".jks", ".keystore", ".secret", ".secrets"];

/// Judges the name of a file or folder. Capitals make no difference.
pub(crate) fn is_private_name(name: &str) -> bool {
    let name = name.to_lowercase();
    NAMES.contains(&name.as_str()) || STARTS.iter().any(|s| name.starts_with(s)) || ENDS.iter().any(|e| name.ends_with(e))
}

/// Certificates stay, such as the bundle in Python's certifi. A file that cannot be read counts as a key.
pub(crate) fn has_private_key(file: &Path, name: &str) -> bool {
    let name = name.to_lowercase();
    let marker = b"PRIVATE KEY-----";
    (name.ends_with(".pem") || name.ends_with(".key")) && fs::read(file).map_or(true, |text| text.windows(marker.len()).any(|w| w == marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for private in [".env", ".env.local", "prod.env", ".npmrc", "NuGet.Config", "id_rsa.pub", "a.PFX", "secrets.json", ".ssh", "credentials.json", "x.secret"] {
            assert!(is_private_name(private), "{private}");
        }
        for fine in ["environment.js", "credentials-provider", "secret", "secrets", "env", "keystore", "config", "a.pem", "npmrc"] {
            assert!(!is_private_name(fine), "{fine}");
        }
    }

    #[test]
    fn keys_but_not_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x");
        fs::write(&file, "-----BEGIN CERTIFICATE-----").unwrap();
        assert!(!has_private_key(&file, "cacert.pem"));
        fs::write(&file, "-----BEGIN RSA PRIVATE KEY-----").unwrap();
        assert!(has_private_key(&file, "server.KEY") && !has_private_key(&file, "docs.md"));
        assert!(has_private_key(&dir.path().join("missing"), "a.key"));
    }
}

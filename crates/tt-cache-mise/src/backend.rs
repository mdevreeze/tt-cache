use serde_json::{Map, Value};

/// How mise gets a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Unpacked from downloads. mise does that about as fast as a cache can.
    Download,
    /// Compiled on this computer: with its libraries, and by this other tool.
    Build { with: Option<&'static str> },
}

/// `backend` is as in the lockfile: `core:node`. `platforms` is what that has for this computer. The error is for the user.
pub(crate) fn origin(backend: &str, version: &str, platforms: &Map<String, Value>) -> Result<Origin, String> {
    let (kind, package) = backend.split_once(':').unwrap_or((backend, ""));
    match (kind, package) {
        ("aqua" | "github" | "gitlab" | "forgejo" | "http" | "npm" | "pipx", _) => Ok(Origin::Download),
        ("core", "ruby") if !is_compiled_ruby(version, platforms) => Ok(Origin::Download),
        ("core", "ruby") => Ok(Origin::Build { with: None }),
        ("core", _) => Ok(Origin::Download),
        ("cargo", package) if package.contains('/') => Err("a crate from Git can change without a new version".to_owned()),
        ("cargo" | "go", _) => Ok(Origin::Build { with: None }),
        ("gem", _) => Ok(Origin::Build { with: Some("ruby") }),
        _ => Err(format!("tt-cache does not know what an install by `{backend}` depends on")),
    }
}

/// mise downloads a compiled Ruby when there is one for this computer. Otherwise the lockfile has the sources.
fn is_compiled_ruby(version: &str, platforms: &Map<String, Value>) -> bool {
    let sources = format!("/ruby-{version}.tar.gz");
    platforms.values().all(|platform| platform["url"].as_str().is_none_or(|url| url.ends_with(&sources)))
}

/// The part of mise's settings that is for this backend: `ruby` for `core:ruby`, `cargo` for `cargo:just`.
pub(crate) fn section(backend: &str) -> &str {
    backend.strip_prefix("core:").unwrap_or_else(|| backend.split(':').next().unwrap_or(backend))
}

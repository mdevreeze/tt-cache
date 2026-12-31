/// How mise gets a tool, which decides what the content of its folder depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Unpacked from a download whose checksum is in the lockfile.
    Download,
    /// Made on this computer: with its libraries, and by this other tool.
    Build { with: Option<&'static str> },
}

/// `backend` is as in the lockfile: `core:node`. The error is for the user.
pub(crate) fn origin(backend: &str) -> Result<Origin, String> {
    let (kind, package) = backend.split_once(':').unwrap_or((backend, ""));
    match (kind, package) {
        ("aqua" | "github" | "gitlab" | "forgejo" | "http", _) | ("core", "node" | "go" | "python" | "java" | "bun" | "deno" | "zig") => {
            Ok(Origin::Download)
        }
        ("core", "ruby") => Ok(Origin::Build { with: None }),
        ("cargo", package) if package.contains('/') => Err("a crate from Git can change without a new version".to_owned()),
        ("cargo" | "go", _) => Ok(Origin::Build { with: None }),
        ("npm", _) => Ok(Origin::Build { with: Some("node") }),
        ("gem", _) => Ok(Origin::Build { with: Some("ruby") }),
        ("pipx", _) => Err("its folder has links to the Python of this computer".to_owned()),
        ("core", "rust" | "dotnet") => Err(format!("mise keeps {package} in a folder outside its own")),
        _ => Err(format!("tt-cache does not know what an install by `{backend}` depends on")),
    }
}

/// The part of mise's settings that is for this backend: `node` for `core:node`, `cargo` for `cargo:just`.
pub(crate) fn section(backend: &str) -> &str {
    backend.strip_prefix("core:").unwrap_or_else(|| backend.split(':').next().unwrap_or(backend))
}

/// Files in the home folder with packages that mise adds to every new install of the tool.
pub(crate) fn default_packages(backend: &str) -> &'static [&'static str] {
    match backend {
        "core:node" => &[".default-npm-packages", ".default-nodejs-packages", ".default-node-packages"],
        "core:python" => &[".default-python-packages"],
        "core:ruby" => &[".default-gems"],
        "core:go" => &[".default-go-packages"],
        _ => &[],
    }
}

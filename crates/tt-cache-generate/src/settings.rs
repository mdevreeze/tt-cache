//! `turboturbo.toml` in the root of the checkout: what the metadata of the projects cannot say.

use std::{fs, io::ErrorKind, path::Path};

use serde::Deserialize;
use tt_cache_plan::files::{is_below, join};

pub const FILE: &str = "turboturbo.toml";

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// Folders with projects that are not part of the build, such as samples and test data.
    exclude: Vec<String>,
    #[serde(rename = "link")]
    pub links: Vec<Link>,
    #[serde(rename = "override")]
    pub overrides: Vec<Override>,
    #[serde(rename = "public_env")]
    pub public_env: Vec<PublicEnv>,
    pub dotnet: Option<Solution>,
}

/// A project that reads a file which a project of another language makes.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Link {
    /// Each is the folder of a project, or a .NET project file.
    pub producer: String,
    pub consumer: String,
    #[serde(default = "build")]
    pub producer_task: String,
    /// Makes the file. It runs in the folder of the producer, after its build.
    pub command: Option<String>,
    /// All when empty.
    #[serde(default)]
    pub consumer_tasks: Vec<String>,
    artifact: OneOrMore,
}

fn build() -> String {
    "build".to_owned()
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum OneOrMore {
    One(String),
    More(Vec<String>),
}

impl Link {
    pub fn artifacts(&self) -> &[String] {
        match &self.artifact {
            OneOrMore::One(path) => std::slice::from_ref(path),
            OneOrMore::More(paths) => paths,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    pub project: String,
    #[serde(default)]
    pub reason: String,
    /// Takes the key files in the tree of the project out of the cache. Without it the project runs uncached.
    pub secrets: Option<Exclude>,
    /// What the build script of a JavaScript package writes, relative to the package, instead of what tt-cache finds.
    #[serde(default)]
    pub outputs: Vec<String>,
    /// Files of a project that none of its tasks read, relative to its folder.
    #[serde(default)]
    pub unread: Vec<String>,
    /// Files that the tasks read and that tt-cache does not know about, relative to its folder. They can be anywhere in the checkout.
    #[serde(default)]
    pub inputs: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Exclude {
    Exclude,
}

/// A `.env` file in Git that has only settings. It becomes an input of every project, because tt-cache cannot know who reads it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicEnv {
    pub file: String,
    pub reason: String,
}

/// Builds all .NET projects of a solution in one task.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Solution {
    pub solution: String,
    /// Test projects that say so only after a restore.
    #[serde(default)]
    pub test_projects: Vec<String>,
    /// Caches the compiler outputs of each project.
    #[serde(default = "yes")]
    pub compile_cache: bool,
    /// An experiment: skips whole projects.
    #[serde(default)]
    pub project_cache: bool,
}

fn yes() -> bool {
    true
}

impl Settings {
    pub fn read(root: &Path) -> Result<Self, String> {
        let text = match fs::read_to_string(root.join(FILE)) {
            Ok(text) => text,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(format!("cannot read {FILE}: {error}")),
        };
        let settings = Self::parse(&text)?;
        match settings.exclude.iter().find(|folder| !root.join(folder).is_dir()) {
            Some(folder) => Err(format!("{FILE}: exclude names {folder:?}, which is no folder")),
            None => Ok(settings),
        }
    }

    fn parse(text: &str) -> Result<Self, String> {
        let mut settings: Self = toml::from_str(text).map_err(|e| format!("{FILE}: {}", e.to_string().trim_end()))?;
        for folder in &mut settings.exclude {
            let path = join("", folder);
            if path.is_empty() || path.starts_with("..") || folder.starts_with('/') || path.contains(['*', '?']) {
                return Err(format!("{FILE}: exclude must be a list of folders in the repository, such as [\"examples\"], not {folder:?}"));
            }
            *folder = path;
        }
        for one in &settings.overrides {
            let mut patterns = one.outputs.iter().chain(&one.unread).chain(&one.inputs).peekable();
            if one.secrets.is_none() && patterns.peek().is_none() || patterns.any(String::is_empty) {
                return Err(format!(
                    "{FILE}: the override of {:?} needs `secrets = \"exclude\"` or a list of `outputs`, `inputs` or `unread` files",
                    one.project
                ));
            }
        }
        if let Some(env) = settings.public_env.iter().find(|env| env.reason.trim().is_empty()) {
            return Err(format!("{FILE}: public_env needs a reason for {:?}", env.file));
        }
        if settings.dotnet.as_ref().is_some_and(|dotnet| dotnet.project_cache && !dotnet.compile_cache) {
            return Err(format!("{FILE}: project_cache needs compile_cache"));
        }
        Ok(settings)
    }

    /// Whether this folder, or the project in it, is not part of the build.
    pub fn excludes(&self, path: &str) -> bool {
        self.exclude.iter().any(|folder| path == folder || is_below(path, folder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_settings() {
        let settings = Settings::parse(
            r#"
            exclude = ["./fuzz/"]
            [[link]]
            producer = "py/a"
            consumer = "web"
            artifact = "py/a/x.json"
            [[override]]
            project = "web"
            outputs = ["build/**"]
            [[public_env]]
            file = ".env"
            reason = "paths"
            [dotnet]
            solution = "A.sln"
            "#,
        );
        let settings = settings.unwrap();
        assert!(settings.excludes("fuzz") && settings.excludes("fuzz/a") && !settings.excludes("fuzzy"));
        assert_eq!((settings.links[0].producer_task.as_str(), settings.links[0].artifacts()), ("build", &["py/a/x.json".to_owned()][..]));
        assert!(settings.dotnet.unwrap().compile_cache);
    }

    #[test]
    fn mistakes() {
        for (text, why) in [
            ("exclude = [\"*\"]", "a list of folders"),
            ("exclude = [\"../x\"]", "a list of folders"),
            ("exclude = \"x\"", "expected a sequence"),
            ("sulution = 1", "unknown field `sulution`"),
            ("[[link]]\nproducer = \"a\"", "missing field `consumer`"),
            ("[[override]]\nproject = \"a\"", "needs `secrets"),
            ("[[override]]\nproject = \"a\"\nunread = [\"\"]", "`unread` files"),
            ("[[override]]\nproject = \"a\"\nsecrets = \"keep\"", "unknown variant `keep`"),
            ("[[override]]\nproject = \"a\"\nunlocked = \"cache\"", "unknown field `unlocked`"),
            ("[[public_env]]\nfile = \".env\"\nreason = \" \"", "needs a reason"),
            ("[dotnet]\ncompile_cache = false", "missing field `solution`"),
            ("[dotnet]\nsolution = \"a.sln\"\ncompile_cache = false\nproject_cache = true", "project_cache needs"),
            ("a = ", "turboturbo.toml: "),
        ] {
            let error = Settings::parse(text).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
        assert!(Settings::read(tempfile::tempdir().unwrap().path()).is_ok(), "it does not have to be there");
    }
}

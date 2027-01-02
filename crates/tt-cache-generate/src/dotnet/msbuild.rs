use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::repository::Repository;

/// Where [`Msbuild::is_redirected`] sends the outputs. Nothing is written there.
const PROBE: &str = "/tt-probe-w";

/// The header that `-preprocess` writes before each file: a comment with the import, when there is one, and the path on the last line.
static HEADER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)<!--\s*?\n={30,}\n(.*?)\n={30,}\n\s*-->").expect("a constant"));

/// Evaluates project files. The same sources must give the same graph on every machine, so it does not see what an earlier restore left in `obj/`.
pub struct Msbuild<'a> {
    repository: &'a Repository,
    empty: tempfile::TempDir,
}

/// What a project file says, for one target framework.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, rename_all = "PascalCase")]
pub struct Evaluation {
    properties: BTreeMap<String, String>,
    items: BTreeMap<String, Vec<Item>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    full_path: Option<PathBuf>,
}

impl Evaluation {
    /// Empty when it is not set.
    pub fn get(&self, property: &str) -> &str {
        self.properties.get(property).map_or("", |value| value.trim())
    }

    pub fn is_on(&self, property: &str) -> bool {
        self.get(property).eq_ignore_ascii_case("true")
    }

    pub fn path(&self, property: &str) -> Option<PathBuf> {
        Some(self.get(property)).filter(|path| !path.is_empty()).map(|path| path.replace('\\', "/").into())
    }

    pub fn paths(&self, item: &str) -> impl Iterator<Item = &Path> {
        self.items.get(item).into_iter().flatten().filter_map(|item| item.full_path.as_deref())
    }

    /// Leaves out the other items of this kind.
    pub fn keep(&mut self, item: &str, mut is_kept: impl FnMut(&Path) -> bool) {
        if let Some(items) = self.items.get_mut(item) {
            items.retain(|item| item.full_path.as_deref().is_some_and(&mut is_kept));
        }
    }

    /// A property that nobody reads any more.
    pub fn forget(&mut self, property: &str) {
        self.properties.remove(property);
    }

    /// MSBuild writes `obj\Release` while there is no folder `obj`, and `obj/Release` after that.
    pub fn normalize(&mut self, property: &str) {
        if let Some(value) = self.properties.get_mut(property) {
            *value = value.replace('\\', "/");
        }
    }

    /// What is not there counts as empty anyway.
    pub fn forget_empty(&mut self) {
        self.properties.retain(|_, value| !value.is_empty());
        self.items.retain(|_, items| !items.is_empty());
    }

    pub fn into_properties(self) -> BTreeMap<String, String> {
        self.properties
    }
}

impl<'a> Msbuild<'a> {
    pub fn new(repository: &'a Repository) -> Result<Self, String> {
        let empty = tempfile::Builder::new().prefix("tt-noobj-").tempdir().map_err(|e| format!("cannot make a temporary folder: {e}"))?;
        Ok(Self { repository, empty })
    }

    async fn run(&self, file: &str, framework: Option<&str>, args: Vec<String>) -> Option<String> {
        let path = self.repository.path(file);
        let mut all = vec!["msbuild".to_owned(), path.display().to_string(), format!("-p:Configuration={}", self.repository.configuration)];
        all.push(format!("-p:MSBuildProjectExtensionsPath={}/", self.empty.path().display()));
        all.extend(framework.map(|name| format!("-p:TargetFramework={name}")));
        all.extend(args);
        // several clients that reach one MSBuild server together can fail
        let output = self.repository.start(path.parent()?, "dotnet", all, &[("DOTNET_CLI_USE_MSBUILD_SERVER", "0")]).await.ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// `properties` has at least two names: for one, MSBuild prints no JSON.
    pub async fn evaluate(&self, file: &str, framework: Option<&str>, properties: &[&str], items: &[&str]) -> Option<Evaluation> {
        self.evaluate_with(file, framework, properties, items, Vec::new()).await
    }

    async fn evaluate_with(
        &self,
        file: &str,
        framework: Option<&str>,
        properties: &[&str],
        items: &[&str],
        mut args: Vec<String>,
    ) -> Option<Evaluation> {
        args.push(format!("-getProperty:{}", properties.join(",")));
        if !items.is_empty() {
            args.push(format!("-getItem:{}", items.join(",")));
        }
        serde_json::from_str(&self.run(file, framework, args).await?).ok()
    }

    /// Whether the outputs of a project in `dir` go where tt-cache wants them. A path that a file of the user sets wins.
    pub async fn is_redirected(&self, file: &str, dir: &str, framework: Option<&str>) -> bool {
        let args = vec![
            format!("-p:CustomBeforeDirectoryBuildProps={}", self.repository.home.join("tt-gen/redirect.props").display()),
            format!("-p:TtRoot={}/", self.repository.root.display()),
            format!("-p:TtShared={PROBE}"),
        ];
        let found = self.evaluate_with(file, framework, &["OutDir", "IntermediateOutputPath"], &[], args).await;
        let goes_to = |property: &str, folder: &str| {
            let expected = Path::new(PROBE).join(dir).join(folder);
            found.as_ref().and_then(|found| found.path(property)).is_some_and(|path| path.starts_with(expected))
        };
        goes_to("OutDir", "bin") && goes_to("IntermediateOutputPath", "obj")
    }

    /// Every file that the project imports, also one of the SDK.
    pub async fn imports(&self, file: &str, framework: Option<&str>) -> Option<Vec<PathBuf>> {
        let dir = tempfile::Builder::new().prefix("tt-pp-").tempdir().ok()?;
        let printed = dir.path().join("all.xml");
        self.run(file, framework, vec![format!("-preprocess:{}", printed.display())]).await?;
        let text = String::from_utf8_lossy(&std::fs::read(printed).ok()?).replace("\r\n", "\n");
        Some(imports_in(&text).into_iter().filter(|path| path.is_file()).collect())
    }
}

fn imports_in(text: &str) -> Vec<PathBuf> {
    let last_lines = HEADER.captures_iter(text).filter_map(|header| Some(PathBuf::from(header.get(1)?.as_str().trim().lines().last()?.trim())));
    last_lines.filter(|path| path.is_absolute()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preprocessed_files() {
        let line = "=".repeat(140);
        let header = |text: &str| format!("<!--\n{line}\n{text}\n{line}\n-->\n<X/>\n");
        let text = header("/r/A.csproj")
            + &header("  <Import Project=\"b.props\"\n   Condition=\"'x'\">\n\n/r/b.props")
            + &header("  </Import>\n")
            + "<!-- /r/no -->";
        assert_eq!(imports_in(&text), [PathBuf::from("/r/A.csproj"), PathBuf::from("/r/b.props")]);
    }
}

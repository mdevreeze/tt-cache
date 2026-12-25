use std::path::Path;

use tokio::process::Command;
use tt_cache_model::PackageTool;

/// Asks the package managers themselves, in the folder of the lockfile: `global.json`, `.python-version` and the like count there.
pub struct Toolchain<'a> {
    pub dir: &'a Path,
}

impl Toolchain<'_> {
    /// `None` when something that fills the store is missing.
    pub async fn runtimes(&self, tool: PackageTool) -> Option<Vec<(&'static str, String)>> {
        match tool {
            PackageTool::Pnpm => {
                let (node, pnpm) = tokio::join!(self.first_line("node", &["-v"]), self.first_line("pnpm", &["--version"]));
                Some(vec![("node", node?), ("pnpm", pnpm?)])
            }
            PackageTool::Uv => {
                let (uv, python) = tokio::join!(self.first_line("uv", &["--version"]), self.first_line("uv", &["python", "find"]));
                let ask = "import platform;print(platform.python_implementation()+platform.python_version())";
                let python = self.first_line(&python?, &["-c", ask]).await?;
                Some(vec![("uv", uv?.split_whitespace().nth(1)?.to_owned()), ("python", python)])
            }
            PackageTool::Nuget => Some(vec![("dotnet-sdk", self.first_line("dotnet", &["--version"]).await?)]),
        }
    }

    /// pnpm puts a folder with the version of its format in the folder that it is told to use, such as `v11`. That folder is the store.
    pub async fn store_folder(&self, tool: PackageTool) -> String {
        if tool != PackageTool::Pnpm {
            return "store".to_owned();
        }
        let path = self.first_line("pnpm", &["store", "path"]).await;
        path.and_then(|p| Some(Path::new(&p).file_name()?.to_str()?.to_owned())).unwrap_or_else(|| "store".to_owned())
    }

    async fn first_line(&self, program: &str, args: &[&str]) -> Option<String> {
        let output = Command::new(program).args(args).current_dir(self.dir).kill_on_drop(true).output().await.ok()?;
        let line = String::from_utf8(output.stdout).ok()?.lines().next()?.trim_end().to_owned();
        (output.status.success() && !line.is_empty()).then_some(line)
    }
}

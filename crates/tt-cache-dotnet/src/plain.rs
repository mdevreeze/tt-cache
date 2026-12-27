//! The hooks for a build without our MSBuild task. They cache nothing. They only keep the compiler from writing files that Git tracks.
//!
//! The check is `tt-cache dotnet guard`. It runs right before the compiler, in a copy of `CoreCompile`, so MSBuild itself decides whether there is anything to
//! check. Any other `CoreCompile` is checked in front of it, because only it knows when it compiles.

use std::path::Path;

use crate::{
    core_compile::CoreCompile,
    hooks::{COMPILING, WRITES, before_common, is_sdk, path, writes},
    xml::{fill, in_tag, literal},
};

/// `tracked` is the list of the tracked files and the folder of the repository. Without it Git failed, and every compile is refused.
pub fn check(program: &Path, folder: &Path, tracked: Option<(&Path, &Path)>) -> String {
    let Some((list, top)) = tracked else {
        return fill(include_str!("targets/refuse.xml"), &[("compiling", COMPILING)]);
    };
    let quoted = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"));
    let command = format!("{} dotnet guard {} {}", quoted(program), quoted(list), quoted(top));
    let folder = literal(&folder.to_string_lossy());
    fill(include_str!("targets/check.xml"), &[("state", &folder), ("command", &literal(&command)), ("compiling", COMPILING)])
}

pub fn late(check: &str) -> String {
    fill(include_str!("targets/guard.targets"), &[("compiling", COMPILING), ("writes", WRITES), ("check", check)])
}

/// `copy` is the SDK's `CoreCompile` and the file with our copy of it.
pub fn early(copy: Option<(&CoreCompile, &Path)>, inherited: Option<&str>) -> String {
    let import = |(core, file): (&CoreCompile, &Path)| format!("  <Import Project=\"{}\" Condition=\"{}\" />", path(file), is_sdk(&core.file));
    let load = copy.map(import).unwrap_or_default();
    fill(include_str!("targets/guard-early.targets"), &[("inherited", &before_common(inherited)), ("load", &load)])
}

/// A target that the copy depends on says that it is the one that runs.
pub fn compile(core: &CoreCompile, check: &str) -> String {
    let mut attributes = core.attributes.clone();
    match attributes.iter_mut().find(|(name, _)| name == "DependsOnTargets") {
        Some((_, targets)) => targets.push_str(";_TtPlainCopy"),
        None => attributes.push(("DependsOnTargets".to_owned(), "_TtPlainCopy".to_owned())),
    }
    let mut steps: String = core.before.iter().map(|step| format!("    {step}\n")).collect();
    steps.push_str(&format!("    <ItemGroup>\n{}    </ItemGroup>\n{check}", writes(core)));
    for step in [&core.csc].into_iter().chain(&core.after) {
        steps.push_str(&format!("    {step}\n"));
    }
    fill(include_str!("targets/guard-compile.targets"), &[("target", &in_tag(&attributes)), ("steps", &steps)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core_compile::tests::sample;

    #[test]
    fn the_check_runs_right_before_the_compiler() {
        let core = sample(r#" Sources="@(Compile)" ErrorLog="$(ErrorLog)""#);
        let check = check(Path::new("/a b/tt'cache"), Path::new("/s;1"), Some((Path::new("/s/tracked"), Path::new("/r"))));
        assert!(
            check.contains(r#"Command="%27/a b/tt%27\%27%27cache%27 dotnet guard %27/s/tracked%27 %27/r%27 &quot;$TT_CACHE_WRITE_LIST&quot;""#),
            "{check}"
        );
        assert!(check.contains("<_TtWriteList>/s%3B1/writes."), "{check}");
        let text = compile(&core, &check);
        roxmltree::Document::parse(&text).unwrap();
        let place = |part: &str| text.find(part).unwrap_or_else(|| panic!("{part} in {text}"));
        assert!(place("<PropertyGroup><NoWarn>") < place("TtParam=\"ErrorLog\"") && place("TtParam=\"ErrorLog\"") < place("<Exec "));
        assert!(place("<Exec ") < place("<Csc ") && place("<Csc ") < place("<CallTarget "));
        assert!(text.contains(r#"DependsOnTargets="$(CoreCompileDependsOn);_TtPlainCopy""#));
        for text in [late(&check), early(Some((&core, Path::new("/s/copy"))), None), early(None, Some("/ci"))] {
            roxmltree::Document::parse(&text).unwrap();
        }
        assert!(!early(None, None).contains("Language"), "no SDK: no copy");
        let refused = late(&super::check(Path::new("x"), Path::new("x"), None));
        assert!(refused.contains("cannot list the files git tracks") && !refused.contains("<Exec"));
    }
}

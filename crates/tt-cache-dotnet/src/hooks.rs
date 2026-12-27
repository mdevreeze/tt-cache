//! The files that a cached build imports. Their texts are in `targets/`.
//!
//! MSBuild uses the last definition of a target. The early file comes right after `CoreCompile` of the SDK, before anything of the repository, its packages or
//! the CI: it puts our copy in the place of that target, and every later definition still wins. The late file comes after everything. It defines no
//! `CoreCompile`, and reports each project that does not compile with our copy.

use std::{path::Path, sync::LazyLock};

use regex::Regex;

use crate::{
    core_compile::CoreCompile,
    parameters::{is_known, is_output, is_volatile, is_written},
    xml::{escape, fill, in_tag},
};

/// The compiler really runs: this is no question of an editor.
pub const COMPILING: &str = "'$(SkipCompilerExecution)' != 'true' and '$(ProvideCommandLineArgs)' != 'true' and '$(DesignTimeBuild)' != 'true'";

/// What any `CoreCompile` writes: that of F#, of VB or of the project itself.
pub const WRITES: &str = include_str!("targets/writes.xml");

/// What the SDK imports when nobody sets another file.
const SDK_DEFAULT: &str = r"$(MSBuildExtensionsPath)\v$(MSBuildToolsVersion)\Custom.Before.Microsoft.Common.targets";

/// `@(A);@(B)`
static ITEMS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*@\(\w+\)\s*(;\s*@\(\w+\)\s*)*$").unwrap());
static ITEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@\(\w+\)").unwrap());

pub fn path(path: &Path) -> String {
    escape(&path.to_string_lossy())
}

/// Our copy of `CoreCompile`. Right before the compiler it looks the key up, with exactly the values that the compiler gets. A hit writes the outputs,
/// and the compiler runs only without one. Right after it, the outputs are copied for the cache.
pub fn compile(core: &CoreCompile) -> String {
    let unknown: Vec<_> = core.parameters().map(|(name, _)| name).filter(|name| !is_known(name)).collect();
    let unknown = if unknown.is_empty() { String::new() } else { format!("SDK passes unknown Csc parameter(s) {}", unknown.join(", ")) };
    // else we cannot hide the folder of the checkout, and every key has it
    let maps_paths = core.parameter("PathMap") == Some("$(PathMap)");
    let keep_paths = "$([MSBuild]::ValueOrDefault('$(TtPathMap)', '').Equals('false', StringComparison.OrdinalIgnoreCase))";
    let mut csc = core.csc.clone();
    let miss = "'$(_TtHit)' != 'true'";
    csc.set("Condition", core.csc.get("Condition").map_or(miss.to_owned(), |condition| format!("({condition}) and {miss}")));
    if maps_paths {
        csc.set("PathMap", "$(_TtPathMap)");
    }
    let lines = |steps: &[crate::xml::Element]| steps.iter().map(|step| format!("    {step}\n")).collect::<String>();
    fill(
        include_str!("targets/compile.targets"),
        &[
            ("target", &in_tag(&core.attributes)),
            ("before", &lines(&core.before)),
            ("csc", &lines(&[csc])),
            ("after", &lines(&core.after)),
            ("compiling", COMPILING),
            ("unknown", &escape(&unknown)),
            ("roslyn", &path(core.file.parent().unwrap_or(&core.file))),
            ("core", &path(&core.file)),
            ("passed", &passed(core)),
            ("writes", &writes(core)),
            ("keep_paths", if maps_paths { keep_paths } else { "true" }),
        ],
    )
}

/// What the compiler gets, as items for the lookup.
fn passed(core: &CoreCompile) -> String {
    let (mut arguments, mut items, mut outputs) = (String::new(), String::new(), String::new());
    for (name, expression) in core.parameters().filter(|(name, _)| !is_volatile(name)) {
        let value = escape(expression);
        if ITEMS.is_match(expression) {
            for item in ITEM.find_iter(expression) {
                let (to, kind) = if is_output(name) { (&mut outputs, "_TtOut") } else { (&mut items, "_TtItem") };
                to.push_str(&format!("      <{kind} Include=\"{}\" TtParam=\"{name}\" />\n", item.as_str()));
            }
        } else if is_output(name) {
            let is_set = escape(&format!("'{expression}' != ''"));
            outputs.push_str(&format!("      <_TtOut Include=\"{value}\" TtParam=\"{name}\" Condition=\"{is_set}\" />\n"));
        }
        arguments.push_str(&format!("      <_TtArg Include=\"{name}\" Value=\"{value}\" TtOutput=\"{}\" />\n", is_written(name)));
    }
    arguments + &items + &outputs
}

/// The files that this call of the compiler can write. A response file can name more.
pub fn writes(core: &CoreCompile) -> String {
    let mut lines = "      <_TtWrite Remove=\"@(_TtWrite)\" />\n".to_owned();
    for (name, expression) in core.parameters().filter(|(name, _)| is_written(name) || *name == "ResponseFiles") {
        lines.push_str(&format!("      <_TtWrite Include=\"{}\" TtParam=\"{name}\" />\n", escape(expression)));
    }
    lines + "      <_TtWrite Include=\"@(_DebugSymbolsIntermediatePath)\" TtParam=\"PdbFile\" />\n"
}

/// The early and the late file.
pub struct Hook<'a> {
    pub core: &'a CoreCompile,
    /// The assembly with our MSBuild tasks.
    pub task: &'a Path,
    /// The assembly of the project cache.
    pub plugin: Option<&'a Path>,
    pub properties: &'a [(&'a str, String)],
}

impl Hook<'_> {
    pub fn late(&self) -> String {
        self.file("")
    }

    /// `compile` is the file with our copy. `inherited` is the file that the environment asks for: it still gets imported.
    pub fn early(&self, compile: &Path, inherited: Option<&str>) -> String {
        self.file(&fill(
            include_str!("targets/early.xml"),
            &[("inherited", &before_common(inherited)), ("compile", &path(compile)), ("is_sdk", &is_sdk(&self.core.file))],
        ))
    }

    fn file(&self, early: &str) -> String {
        let properties: String = self.properties.iter().map(|(name, value)| format!("    <{name}>{}</{name}>\n", escape(value))).collect();
        let plugin = self.plugin.map(|assembly| fill(include_str!("targets/plugin.xml"), &[("assembly", &path(assembly))])).unwrap_or_default();
        let (core, task) = (path(&self.core.file), path(self.task));
        let values = [
            ("core", &*core),
            ("properties", &properties),
            ("early", early),
            ("task", &task),
            ("compiling", COMPILING),
            ("writes", WRITES),
            ("plugin", &plugin),
        ];
        fill(include_str!("targets/hook.targets"), &values)
    }
}

/// `CustomBeforeMicrosoftCommonTargets` as it is without us.
pub fn before_common(inherited: Option<&str>) -> String {
    escape(inherited.unwrap_or(SDK_DEFAULT))
}

/// A C# project whose `CoreCompile` is certainly the one of this SDK at the place of the early file. MSBuild can import other files in between. If one of
/// them is there, it is not certain.
pub fn is_sdk(core: &Path) -> String {
    let full = |name: &str, file: &Path| format!("'$({name})' != '' and '$([System.IO.Path]::GetFullPath($({name})))' == '{}'", path(file));
    let sdk = core.parent().and_then(Path::parent).unwrap_or(core);
    let no_import = |folder: &str| format!(r"!Exists('$({folder})\$(MSBuildToolsVersion)\Microsoft.Common.targets\ImportBefore')");
    [
        "'$(Language)' == 'C#'".to_owned(),
        full("CSharpCoreTargetsPath", core),
        full("CSharpTargetsPath", &sdk.join("Microsoft.CSharp.CurrentVersion.targets")),
        "!Exists('$(CSharpDesignTimeTargetsPath)')".to_owned(),
        "!Exists('$(MSBuildProjectFullPath).user')".to_owned(),
        no_import("MSBuildUserExtensionsPath"),
        no_import("MSBuildExtensionsPath"),
    ]
    .join(" and ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use roxmltree::{Document, Node};

    use super::*;
    use crate::core_compile::tests::sample;

    fn find<'a>(document: &'a Document, name: &str) -> Node<'a, 'a> {
        document.descendants().find(|node| node.tag_name().name() == name).unwrap_or_else(|| panic!("no {name}"))
    }

    fn target<'a>(document: &'a Document, name: &str) -> Node<'a, 'a> {
        document.descendants().find(|node| node.attribute("Name") == Some(name)).unwrap_or_else(|| panic!("no {name}"))
    }

    fn steps(document: &Document) -> Vec<String> {
        target(document, "CoreCompile").children().filter(Node::is_element).map(|step| step.tag_name().name().to_owned()).collect()
    }

    #[test]
    fn the_lookup_gets_what_the_compiler_gets() {
        let core = sample(
            r#" Sources="@(Compile)" Resources="@(_CoreCompileResourceInputs);@(CompiledLicenseFile)" OutputAssembly="@(IntermediateAssembly)"
                PdbFile="$(PdbFile)" DefineConstants="$(DefineConstants)" SharedCompilationId="$(SharedCompilationId)" ErrorLog="$(ErrorLog)""#,
        );
        let text = compile(&core);
        for part in [
            r#"<_TtItem Include="@(Compile)" TtParam="Sources" />"#,
            // taken before CoreCompile removes them
            r#"<_TtItem Include="@(_CoreCompileResourceInputs)" TtParam="Resources" />"#,
            r#"<_TtItem Include="@(CompiledLicenseFile)" TtParam="Resources" />"#,
            r#"<_TtOut Include="@(IntermediateAssembly)" TtParam="OutputAssembly" />"#,
            r#"<_TtOut Include="$(PdbFile)" TtParam="PdbFile" Condition="&apos;$(PdbFile)&apos; != &apos;&apos;" />"#,
            r#"<_TtArg Include="DefineConstants" Value="$(DefineConstants)" TtOutput="false" />"#,
            // the compiler writes it, so its content is not in the key
            r#"<_TtArg Include="ErrorLog" Value="$(ErrorLog)" TtOutput="true" />"#,
            r#"<_TtWrite Include="$(ErrorLog)" TtParam="ErrorLog" />"#,
            "<_TtWhy></_TtWhy>",
        ] {
            assert!(text.contains(part), "{part} in {text}");
        }
        let document = Document::parse(&text).unwrap();
        let compiles = target(&document, "CoreCompile");
        assert_eq!((compiles.attribute("Inputs"), compiles.attribute("DependsOnTargets")), (Some("@(Compile)"), Some("$(CoreCompileDependsOn)")));
        let ours = ["PropertyGroup", "ItemGroup", "ItemGroup", "Protect", "Restore", "Csc", "Save"];
        let expected: Vec<_> = ["PropertyGroup"].into_iter().chain(ours).chain(["ItemGroup", "CallTarget"]).collect();
        assert_eq!(steps(&document).iter().map(|step| step.trim_start_matches("TtCompileCache.")).collect::<Vec<_>>(), expected);
        let csc = find(&document, "Csc");
        assert_eq!(csc.attribute("Condition"), Some("('%(_CoreCompileResourceInputs.WithCulture)' != 'true') and '$(_TtHit)' != 'true'"));
        assert_eq!(find(&document, "TtCompileCache.Restore").attribute("KeepPaths"), Some("true"), "the compiler gets no PathMap");
        // what differs in every build is not in the key
        assert!(!text.contains(r#"Include="SharedCompilationId""#));
    }

    #[test]
    fn only_the_compiler_gets_our_path_map() {
        let text = compile(&sample(r#" Sources="@(Compile)" PathMap="$(PathMap)""#));
        let document = Document::parse(&text).unwrap();
        assert_eq!(find(&document, "Csc").attribute("PathMap"), Some("$(_TtPathMap)"));
        assert_eq!(find(&document, "_TtPathMap").text(), Some("$(PathMap)"), "unless the lookup finds another one");
        assert!(!text.contains("<PathMap>"), "other targets see the value of the project");
        assert!(find(&document, "TtCompileCache.Restore").attribute("KeepPaths").unwrap().contains("$(TtPathMap)"));
    }

    #[test]
    fn a_new_parameter_turns_the_cache_off() {
        let text = compile(&sample(r#" Sources="@(Compile)" NewOutput="$(X)""#));
        assert!(text.contains("<_TtWhy>SDK passes unknown Csc parameter(s) NewOutput</_TtWhy>"), "{text}");
    }

    #[test]
    fn the_early_file_replaces_and_the_late_one_reports() {
        let core = sample(r#" Sources="@(Compile)""#);
        let hook = Hook { core: &core, task: Path::new("/x/T&T.dll"), plugin: None, properties: &[("_TtDncLocal", "/l&".to_owned())] };
        let late = hook.late();
        let document = Document::parse(&late).unwrap();
        assert_eq!(find(&document, "_TtDncLocal").text(), Some("/l&"));
        assert_eq!(find(&document, "UsingTask").attribute("AssemblyFile"), Some("/x/T&T.dll"));
        assert!(!document.descendants().any(|node| matches!(node.tag_name().name(), "Import" | "ProjectCachePlugin")));
        let targets: BTreeSet<_> =
            document.descendants().filter(|node| node.has_tag_name("Target")).filter_map(|node| node.attribute("Name")).collect();
        assert_eq!(targets, ["_TtCompileNotCached", "_TtCompileReplaced", "_TtCoverletSources", "_TtProtectTracked"].into());

        for (inherited, expected) in [(None, SDK_DEFAULT), (Some("/ci/a&b.targets"), "/ci/a&b.targets")] {
            let early = hook.early(Path::new("/s/cc.targets"), inherited);
            let document = Document::parse(&early).unwrap();
            assert_eq!(find(&document, "CustomBeforeMicrosoftCommonTargets").text(), Some(expected));
            let imports: Vec<_> = document.descendants().filter(|node| node.has_tag_name("Import")).collect();
            let projects: Vec<_> = imports.iter().filter_map(|node| node.attribute("Project")).collect();
            assert_eq!(projects, ["/s/cc.targets", "$(CustomBeforeMicrosoftCommonTargets)"]);
            let condition = imports[0].attribute("Condition").unwrap();
            for part in ["== '/sdk/10.0.1/Roslyn/Microsoft.CSharp.Core.targets'", "== '/sdk/10.0.1/Microsoft.CSharp.CurrentVersion.targets'"] {
                assert!(condition.contains(part), "{condition}");
            }
        }
        let late = Hook { plugin: Some(Path::new("/x/P.dll")), ..hook }.late();
        assert_eq!(find(&Document::parse(&late).unwrap(), "ProjectCachePlugin").attribute("Include"), Some("/x/P.dll"));
    }
}

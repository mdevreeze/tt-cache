//! The target of the SDK that runs the C# compiler.

use std::{
    fs,
    path::{Path, PathBuf},
};

use roxmltree::{Document, Node};

use crate::xml::{Element, attributes};

/// `CoreCompile` of an SDK. We put a copy of it in its place that does the same, with our steps around the compiler. So this has only a target whose steps
/// we understand.
pub struct CoreCompile {
    /// `Microsoft.CSharp.Core.targets`.
    pub file: PathBuf,
    pub attributes: Vec<(String, String)>,
    pub before: Vec<Element>,
    pub csc: Element,
    pub after: Vec<Element>,
}

impl CoreCompile {
    pub fn read(file: PathBuf) -> Result<Self, String> {
        let result = fs::read_to_string(&file).map_err(|e| e.to_string()).and_then(|text| Self::parse(&file, &text));
        result.map_err(|why| format!("cannot use {}: {why}", file.display()))
    }

    pub fn parse(file: &Path, text: &str) -> Result<Self, String> {
        let document = Document::parse(text.trim_start_matches('\u{feff}')).map_err(|e| e.to_string())?;
        let is_target = |node: &Node| node.tag_name().name() == "Target" && node.attribute("Name") == Some("CoreCompile");
        let target = document.descendants().find(is_target).ok_or("it has no CoreCompile")?;
        let (mut before, mut csc, mut after) = (Vec::new(), None, Vec::new());
        for step in target.children().filter(Node::is_element) {
            match step.tag_name().name() {
                "Csc" if csc.is_none() => csc = Some(Element::of(step)),
                "Csc" => return Err("CoreCompile runs the compiler twice".to_owned()),
                "PropertyGroup" | "ItemGroup" | "CallTarget" => if csc.is_none() { &mut before } else { &mut after }.push(Element::of(step)),
                other => return Err(format!("CoreCompile runs {other}")),
            }
        }
        let csc = csc.ok_or("CoreCompile does not run the compiler")?;
        Ok(Self { file: file.to_owned(), attributes: attributes(target), before, csc, after })
    }

    /// Each parameter of the compiler with its MSBuild expression.
    pub fn parameters(&self) -> impl Iterator<Item = (&str, &str)> {
        self.csc.attributes.iter().filter(|(name, _)| name != "Condition").map(|(name, value)| (name.as_str(), value.as_str()))
    }

    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters().find(|(known, _)| *known == name).map(|(_, value)| value)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const BODY: &str = r#"<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Target Name="CoreCompile" Inputs="@(Compile)" Outputs="@(IntermediateAssembly)" DependsOnTargets="$(CoreCompileDependsOn)">
    <!-- a note -->
    <PropertyGroup><NoWarn>$(NoWarn);1701</NoWarn></PropertyGroup>
    <Csc Condition="'%(_CoreCompileResourceInputs.WithCulture)' != 'true'" Sources="@(Compile)" DisabledWarnings="$(NoWarn)" />
    <ItemGroup><_CoreCompileResourceInputs Remove="@(_CoreCompileResourceInputs)" /></ItemGroup>
    <CallTarget Targets="$(TargetsTriggeredByCompilation)" />
  </Target>
</Project>"#;

    pub fn sample(parameters: &str) -> CoreCompile {
        let text = BODY.replace(r#" Sources="@(Compile)" DisabledWarnings="$(NoWarn)""#, parameters);
        CoreCompile::parse(Path::new("/sdk/10.0.1/Roslyn/Microsoft.CSharp.Core.targets"), &text).unwrap()
    }

    #[test]
    fn only_a_target_that_we_understand() {
        let core = CoreCompile::parse(Path::new("x"), BODY).unwrap();
        assert_eq!(core.parameters().collect::<Vec<_>>(), [("Sources", "@(Compile)"), ("DisabledWarnings", "$(NoWarn)")]);
        assert_eq!((core.before.len(), core.after.len()), (1, 2));
        for (from, to, why) in [
            ("<CallTarget", "<Exec Command='x' /><CallTarget", "runs Exec"),
            ("<CallTarget", "<Csc /><CallTarget", "twice"),
            ("<Csc", "<Csd", "runs Csd"),
            ("\"CoreCompile\"", "\"Other\"", "no CoreCompile"),
            ("</Project>", "", ""),
        ] {
            assert!(CoreCompile::parse(Path::new("x"), &BODY.replace(from, to)).err().unwrap().contains(why), "{to}");
        }
    }
}

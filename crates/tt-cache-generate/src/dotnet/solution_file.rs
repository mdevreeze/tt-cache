//! Which projects `dotnet build X.sln -c <configuration>` builds.

use std::{collections::BTreeMap, path::Path, sync::LazyLock};

use regex::Regex;
use roxmltree::{Document, Node};
use tt_cache_stage::include::text_of;

const ANY_CPU: &str = "Any CPU";
const MIXED: &str = "Mixed Platforms";
const FOLDER: &str = "2150E333-8FDC-42A3-9474-1A3956D46DE8";

fn regex(pattern: &str) -> Regex {
    Regex::new(&format!("(?m){pattern}")).expect("a constant")
}

/// The kind, the path and the id.
static MEMBER: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"^Project\("\{([0-9A-Fa-f-]+)\}"\)\s*=\s*"[^"]*",\s*"([^"]+)"(?:\s*,\s*"\{([0-9A-Fa-f-]+)\}")?"#));
static CONFIGURATIONS: LazyLock<Regex> = LazyLock::new(|| regex(r"(?s)GlobalSection\(SolutionConfigurationPlatforms\)[^\n]*\n(.*?)EndGlobalSection"));
static MAPPING: LazyLock<Regex> = LazyLock::new(|| regex(r"^\s*\{([0-9A-Fa-f-]+)\}\.([^.\n]+\|[^.\n]+)\.(ActiveCfg|Build\.0)\s*="));

/// Paths relative to the solution.
#[derive(Debug, Default, PartialEq)]
pub struct Members {
    pub built: Vec<String>,
    /// The solution does not build these in this configuration.
    pub left_out: Vec<String>,
    /// Projects that need Visual Studio, such as a database.
    pub unsupported: Vec<String>,
}

impl Members {
    pub fn read(file: &Path, configuration: &str) -> Result<Self, String> {
        let text = std::fs::read(file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let text = text_of(&text).ok_or_else(|| format!("{} is no text", file.display()))?;
        let text = text.trim_start_matches('\u{feff}');
        if file.extension().is_some_and(|end| end == "slnx") {
            return Self::of_xml(text, configuration).map_err(|e| format!("{} is no solution: {e}", file.display()));
        }
        Ok(Self::of_text(text, configuration))
    }

    fn add(&mut self, path: &str, is_built: bool) {
        let list = match (is_project(path), is_built) {
            (true, true) => &mut self.built,
            (true, false) => &mut self.left_out,
            (false, true) => &mut self.unsupported,
            (false, false) => return,
        };
        list.push(path.replace('\\', "/"));
    }

    fn of_text(text: &str, configuration: &str) -> Self {
        let mapping = text.contains("ProjectConfigurationPlatforms").then(|| {
            let wanted = format!("{configuration}|{}", platform_of_text(text, configuration)).to_lowercase();
            let mut mapping: BTreeMap<String, bool> = BTreeMap::new();
            for line in MAPPING.captures_iter(text) {
                *mapping.entry(line[1].to_uppercase()).or_default() |= &line[3] == "Build.0" && line[2].trim().to_lowercase() == wanted;
            }
            mapping
        });
        let mut members = Self::default();
        for member in MEMBER.captures_iter(text).filter(|member| !member[1].eq_ignore_ascii_case(FOLDER)) {
            let id = member.get(3).map_or_else(String::new, |id| id.as_str().to_uppercase());
            // one without any line is built
            let is_built = mapping.as_ref().is_none_or(|mapping| *mapping.get(&id).unwrap_or(&true));
            members.add(&member[2], is_built || !is_project(&member[2]));
        }
        members
    }

    fn of_xml(text: &str, configuration: &str) -> Result<Self, roxmltree::Error> {
        let document = Document::parse(text)?;
        let platform = platform_of_xml(&document);
        let mut members = Self::default();
        for project in document.descendants().filter(|node| node.has_tag_name("Project")) {
            let Some(path) = project.attribute("Path") else { continue };
            let applies = |rule: &Node| rule.attribute("Solution").is_none_or(|filter| fits(filter, configuration, platform));
            let mut rules = project.descendants().filter(|node| node.has_tag_name("Build")).filter(applies);
            let is_off = rules.next_back().and_then(|rule| rule.attribute("Project")).is_some_and(|value| value.eq_ignore_ascii_case("false"));
            members.add(path, !is_off);
        }
        Ok(members)
    }
}

/// What the `dotnet` command can build.
fn is_project(path: &str) -> bool {
    [".csproj", ".fsproj", ".vbproj"].iter().any(|end| path.ends_with(end))
}

fn same_platform(one: &str, other: &str) -> bool {
    one.replace(' ', "").eq_ignore_ascii_case(&other.replace(' ', ""))
}

/// MSBuild takes the first of these that the solution has: Any CPU, Mixed Platforms, the first in the list.
fn platform_of_text<'a>(text: &'a str, configuration: &str) -> &'a str {
    let lines = CONFIGURATIONS.captures(text).and_then(|section| section.get(1)).map_or("", |section| section.as_str()).lines();
    let pairs = lines.filter_map(|line| line.split_once('=')?.0.trim().split_once('|'));
    let platforms: Vec<_> = pairs.filter(|(name, _)| name.eq_ignore_ascii_case(configuration)).map(|(_, platform)| platform).collect();
    [ANY_CPU, MIXED].into_iter().find(|name| platforms.contains(name)).or(platforms.first().copied()).unwrap_or(ANY_CPU)
}

/// The same, but the SDK sorts the list of a `.slnx`. Measured with SDK 10.0.400.
fn platform_of_xml<'a>(document: &'a Document) -> &'a str {
    let lists = document.descendants().filter(|node| node.has_tag_name("Configurations"));
    let names = lists.flat_map(|list| list.descendants().filter(|node| node.has_tag_name("Platform"))).filter_map(|node| node.attribute("Name"));
    let mut platforms: Vec<_> = names.map(str::trim).filter(|name| !name.is_empty()).collect();
    platforms.sort_by_key(|name| name.to_uppercase());
    [ANY_CPU, MIXED]
        .into_iter()
        .find(|name| platforms.iter().any(|platform| same_platform(platform, name)))
        .or(platforms.first().copied())
        .unwrap_or(ANY_CPU)
}

/// `Release|*`. Each part can be `*`, and the platform can be missing.
fn fits(filter: &str, configuration: &str, platform: &str) -> bool {
    let (name, on) = filter.split_once('|').unwrap_or((filter, ""));
    let is_any = |part: &str| matches!(part.trim(), "" | "*");
    (is_any(name) || name.trim().eq_ignore_ascii_case(configuration)) && (is_any(on) || same_platform(on.trim(), platform))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CS: &str = "FAE04EC0-301F-11D3-BF4B-00C04F79EFBC";

    fn solution(members: &[(&str, &str)], platforms: &[&str], mapping: &[&str]) -> String {
        let members: String =
            members.iter().map(|(path, id)| format!("Project(\"{{{CS}}}\") = \"x\", \"{path}\", \"{{{id}}}\"\nEndProject\n")).collect();
        let platforms: String = platforms.iter().map(|name| format!("\t\t{name} = {name}\n")).collect();
        let mapping: String = mapping.iter().map(|line| format!("\t\t{line} = x\n")).collect();
        format!(
            "Microsoft Visual Studio Solution File\n{members}Project(\"{{{FOLDER}}}\") = \"src\", \"src\", \"{{F}}\"\nEndProject\nGlobal\n\
             \tGlobalSection(SolutionConfigurationPlatforms) = preSolution\n{platforms}\tEndGlobalSection\n\
             \tGlobalSection(ProjectConfigurationPlatforms) = postSolution\n{mapping}\tEndGlobalSection\nEndGlobal\n"
        )
    }

    #[test]
    fn the_mapping_decides() {
        let text = solution(
            &[("a\\A.csproj", "A1"), ("B.fsproj", "B1"), ("c/C.vbproj", "C1"), ("Db.sqlproj", "D1")],
            &["Debug|Any CPU", "Release|Any CPU", "Release|x64"],
            &["{a1}.Release|Any CPU.ActiveCfg", "{A1}.Release|Any CPU.Build.0", "{B1}.Release|Any CPU.ActiveCfg", "{B1}.Release|x64.Build.0"],
        );
        let list = |paths: &[&str]| paths.iter().map(|path| (*path).to_owned()).collect::<Vec<_>>();
        let expected = Members { built: list(&["a/A.csproj", "c/C.vbproj"]), left_out: list(&["B.fsproj"]), unsupported: list(&["Db.sqlproj"]) };
        assert_eq!(Members::of_text(&text, "Release"), expected);
        assert_eq!(Members::of_text(&text, "Debug").built, ["c/C.vbproj"]);
        let without = format!("Project(\"{{{CS}}}\") = \"x\", \"A.csproj\", \"{{A1}}\"\n");
        assert_eq!(Members::of_text(&without, "Release").built, ["A.csproj"], "without a mapping everything is built");
    }

    #[test]
    fn platforms() {
        let of = |platforms: &[&str]| platform_of_text(&solution(&[], platforms, &[]), "Release").to_owned();
        assert_eq!(of(&["Debug|Any CPU", "Release|x86", "Release|x64"]), "x86");
        assert_eq!(of(&["Release|x64", "Release|Mixed Platforms"]), MIXED);
        assert_eq!(of(&[]), ANY_CPU);
        for (names, expected) in
            [(&["x64"][..], "x64"), (&["x64", "x86"], "x64"), (&["x86", "ARM64"], "ARM64"), (&["x64", "AnyCPU"], ANY_CPU), (&[], ANY_CPU)]
        {
            let names: String = names.iter().map(|name| format!("<Platform Name=\"{name}\" />")).collect();
            let text = format!("<Solution><Configurations>{names}</Configurations></Solution>");
            assert_eq!(platform_of_xml(&Document::parse(&text).unwrap()), expected);
        }
    }

    #[test]
    fn an_xml_solution() {
        let text = r#"<Solution>
            <Folder Name="/src/"><Project Path="a\A.csproj" /></Folder>
            <Project Path="never.csproj"><Build Project="false" /></Project>
            <Project Path="debug.csproj"><Build Solution="Release|*" Project="false" /></Project>
            <Project Path="arm.csproj"><Build Solution="*|ARM64" Project="false" /></Project>
            <Project Path="last.csproj"><Build Project="false" /><Build Solution="Release" Project="true" /></Project>
            <Project Path="Db.sqlproj" />
        </Solution>"#;
        let members = Members::of_xml(text, "Release").unwrap();
        assert_eq!(members.built, ["a/A.csproj", "arm.csproj", "last.csproj"]);
        assert_eq!(members.left_out, ["never.csproj", "debug.csproj"]);
        assert_eq!(members.unsupported, ["Db.sqlproj"]);
        assert_eq!(Members::of_xml(text, "Debug").unwrap().left_out, ["never.csproj", "last.csproj"]);
    }
}

use super::*;
use crate::tests::Sample;

struct Found {
    /// Without any value.
    first: Resolved,
    /// With the values.
    last: Resolved,
}

fn values(values: &[(&str, &[&str])]) -> Values {
    values.iter().map(|(name, values)| ((*name).to_owned(), values.iter().map(|value| (*value).to_owned()).collect())).collect()
}

/// `App/App.csproj` with this text.
fn resolve(project: &str, given: &[(&str, &[&str])]) -> Found {
    let sample = Sample::new(&[("App/App.csproj", &format!("<Project>{project}</Project>"))]);
    let includes = Includes::read(&[sample.path("App/App.csproj")]);
    let repository = sample.repository();
    Found { first: includes.resolve(&repository, "App", None), last: includes.resolve(&repository, "App", Some(&values(given))) }
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn items(items: &str) -> String {
    format!("<ItemGroup>{items}</ItemGroup>")
}

fn target(content: &str) -> String {
    format!("<Target Name=\"T\">{content}</Target>")
}

const OUTSIDE: &str = "/opt/runner\\MSBuild";
const STAMP: &str = r#"<Compile Include="$(Outside)/Stamp.cs" />"#;

#[test]
fn properties_have_the_values_of_msbuild() {
    let text = items(r#"<Content Include="$(S)" /><None Include="$(Shared)/cfg/*.json" />"#);
    let found = resolve(&text, &[("s", &["a.json", "b.json"]), ("shared", &["../Common"])]);
    assert!(found.first.is_open);
    assert_eq!(found.first.needed, set(&["s", "shared"]));
    let paths = set(&["App/a.json", "App/b.json", "Common/cfg/*.json"]);
    assert_eq!(found.last, Resolved { paths, ..Resolved::default() });
    let found = resolve(&items(r#"<None Include="$(Several)" />"#), &[("several", &["first.txt;../web/.env"])]);
    assert_eq!(found.last.paths, set(&["App/first.txt", "web/.env"]), "one path must not hide another one");
}

#[test]
fn items_made_of_items() {
    let text =
        r#"<_C Include="**\*.cshtml" /><_F Include="@(_C->'%(FullPath)')" /><AdditionalFiles Include="@(_F)" /><Content Include="@(Content)" />"#;
    assert_eq!(resolve(&items(text), &[]).last, Resolved { paths: set(&["App/**/*.cshtml"]), ..Resolved::default() });
}

#[test]
fn what_can_be_anything() {
    let by_task = r#"<X><Output TaskParameter="Y" ItemName="Made" /></X>"#;
    for text in [
        items(r#"<Content Include="@(Made)" />"#) + &target(by_task),
        items(r#"<Content Include="@(Nowhere)" />"#),
        items(r#"<Content Include="@(_C->'%(RootDir)x/%(Filename).env')" /><_C Include="a.txt" />"#),
        items(r#"<Content Include="%(Foo.Identity)" />"#),
        items(r#"<_A Include="@(_B)" /><_B Include="@(_A)" /><Content Include="@(_A)" />"#),
        items(r#"<Content Include="$(Again)" />"#),
        "<broken".to_owned(),
    ] {
        assert!(resolve(&text, &[("again", &["$(B)/x"])]).last.is_open, "{text}");
    }
}

#[test]
fn files_of_a_package() {
    let package = r#"<PackageReference Include="Some.Tool" GeneratePathProperty="true" />"#;
    let text = |path: &str| items(&format!("{package}<None Include=\"$(PkgSome_Tool)\\{path}\" />"));
    assert_eq!(resolve(&text("tasks\\**"), &[]).first, Resolved::default());
    assert!(resolve(&text("..\\x"), &[]).first.is_open);
    assert!(resolve(&items(r#"<None Include="$(PkgConfig)" />"#), &[]).first.is_open, "the name alone proves nothing");
}

#[test]
fn a_target_that_sets_the_property() {
    let start = "<PropertyGroup><Cfg>settings.txt</Cfg><S>schema.json</S></PropertyGroup>";
    let given: &[(&str, &[&str])] = &[("cfg", &["settings.txt"]), ("s", &["schema.json"]), ("obj", &["obj/"])];
    let set_in = |items: &str| target(&format!("<PropertyGroup><Cfg>../web/.env</Cfg></PropertyGroup><ItemGroup>{items}</ItemGroup>"));
    let by_task = target(r#"<X><Output TaskParameter="Value" PropertyName="Cfg" /></X>"#);
    for text in [
        set_in(r#"<None Include="$(Cfg)" />"#),
        set_in(r#"<_X Include="$(Cfg)" /><None Include="@(_X)" />"#),
        by_task + &target(&items(r#"<None Include="$(Cfg)" />"#)),
        // nothing here sets it, so it comes from the SDK, and a target there can change it
        target(&items(r#"<None Include="$(Obj)x.json" />"#)),
    ] {
        let found = resolve(&format!("{start}{text}"), given).last;
        assert!(found.is_open && found.outside.is_empty(), "{text}");
    }
    let found = resolve(&format!("{start}{}{}", items(r#"<None Include="$(Cfg)" />"#), set_in("")), given).last;
    assert_eq!(found, Resolved { paths: set(&["App/settings.txt"]), ..Resolved::default() }, "it has its value before any target");
    let found = resolve(&format!("{start}{}", set_in(r#"<None Include="$(S)" />"#)), given).last;
    assert_eq!(found, Resolved { paths: set(&["App/schema.json"]), ..Resolved::default() }, "no target changes this one");
}

#[test]
fn files_outside_when_a_target_runs() {
    let given: &[(&str, &[&str])] = &[("outside", &[OUTSIDE]), ("cfg", &["settings.txt"]), ("up", &["../../.."])];
    let set_in =
        |value: &str| target(&format!("<PropertyGroup><Cfg>{value}</Cfg></PropertyGroup><ItemGroup><Compile Include=\"$(Cfg)\" /></ItemGroup>"));
    let two =
        |first: &str, second: &str| target(&items(&format!("<_S Include=\"{first}\" /><_S Include=\"{second}\" /><Compile Include=\"@(_S)\" />")));
    let (inside, stamp) = ("$(Cfg)", "/opt/runner/MSBuild/Stamp.cs");
    for (text, expected) in [
        (target(&items(STAMP)), stamp),
        (target(&items(r#"<Compile Include="$(Up)/x.cs" />"#)), "../../../x.cs"),
        (two(inside, "$(Outside)/Stamp.cs"), stamp),
        (two("$(Outside)/Stamp.cs", inside), stamp),
        (two(inside, stamp), stamp),
        (two(stamp, inside), stamp),
        (set_in(stamp), stamp),
        (set_in("$(Outside)/Stamp.cs"), stamp),
        (set_in("$(Cfg);/opt/b.cs"), "/opt/b.cs"),
    ] {
        let found = resolve(&text, given);
        assert!(found.last.is_open, "{text}");
        assert_eq!((found.last.outside, found.last.uncertain), (set(&[expected]), set(&[])), "{text}");
        assert!(!text.contains("$(Outside)") || found.first.needed.contains("outside"), "{text}");
    }
}

#[test]
fn values_that_nobody_knows() {
    let by_task = r#"<X><Output TaskParameter="Value" PropertyName="Ext" /></X>"#;
    let set_to = |value: &str| format!("<PropertyGroup><Cfg>{value}</Cfg></PropertyGroup>{}", items(r#"<Compile Include="$(Cfg)" />"#));
    let given: &[(&str, &[&str])] = &[("ext", &[""]), ("a", &["$(B)/x.cs"]), ("cfg", &[""])];
    for text in [
        format!("{by_task}{}", items(r#"<Compile Include="$(Ext)/a.cs" />"#)),
        items(r#"<Compile Include="$(A)" />"#),
        format!("{by_task}{}", set_to("$(Ext)/a.cs")),
        set_to("@(X->'%(FullPath)')"),
        items(STAMP),
    ] {
        let found = resolve(&target(&text), given).last;
        assert!(found.is_open && !found.uncertain.is_empty(), "{text}");
    }
}

#[test]
fn folders_where_a_new_file_counts() {
    let folders = |include: &str| {
        let found = resolve(&items(&format!("<Compile Include=\"{include}\" />")), &[]).last;
        watched(&found, "App").into_iter().map(|(folder, ends)| format!("{folder}:{}", ends.into_iter().collect::<String>())).collect::<Vec<_>>()
    };
    assert_eq!(folders("..\\Shared\\**\\*.cs"), ["Shared:.cs"], "the folder does not have to be there");
    assert_eq!(folders("../Lib/*.cs;../Other/X.cs;Own/**/*.cs"), ["Lib:.cs", "Other:.cs"]);
    assert_eq!(folders("$(Foo)/**/*.cs"), [":*"]);
    assert_eq!(folders("../Shared/**"), ["Shared:*"]);

    let import = r#"<Project><ItemGroup><Compile Include="$(MSBuildThisFileDirectory)Common/**/*.cs" /></ItemGroup></Project>"#;
    let sample = Sample::new(&[("Directory.Build.props", import)]);
    let found = Includes::read(&[sample.path("Directory.Build.props")]).resolve(&sample.repository(), "App", None);
    assert_eq!(watched(&found, "App"), BTreeMap::from([("Common".to_owned(), set(&[".cs"]))]), "relative to the file that has it");
}

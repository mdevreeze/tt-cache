//! What a build of Rust code can read. Tests open files while they run, but a build only reads a file besides its sources in a build script or a macro.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::LazyLock,
};

use regex::Regex;
use toml::{Table, Value};

use crate::files::is_below;

/// Macros that read no file. Another one inside them still counts.
const NO_READER: [&str; 35] = [
    "anyhow", "assert", "assert_eq", "assert_ne", "bail", "concat", "dbg", "debug", "debug_assert", "debug_assert_eq", "debug_assert_ne", "ensure",
    "env", "eprint", "eprintln", "error", "format", "format_args", "info", "json", "log", "matches", "option_env", "panic", "print", "println",
    "todo", "toml", "trace", "unimplemented", "unreachable", "vec", "warn", "write", "writeln",
];

/// The arguments of attributes and macros, from code in small letters. When a macro has no end that can be found, all that follows counts.
pub fn while_compiling(text: &str) -> String {
    static START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#!?\[|\b(\w+)!\s*[(\[{]").expect("a constant"));
    let (mut found, mut at) = (String::new(), 0);
    while let Some(start) = START.captures_at(text, at) {
        let (whole, name) = (start.get(0).expect("a match"), start.get(1));
        at = whole.end();
        if name.is_none_or(|name| !NO_READER.contains(&name.as_str())) {
            at += length(&text[at..]);
            found.push_str(&text[whole.start()..at]);
            found.push('\n');
        }
    }
    found
}

/// Up to and with the bracket that closes the one before the text.
fn length(text: &str) -> usize {
    static PART: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r##"(?s)//[^\n]*|/\*.*?\*/|\bb?r#+"|\bb?r"[^"]*"|"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)'|[(\[{]|[)\]}]"##).expect("a constant"));
    let (mut open, mut at) = (1, 0);
    while let Some(part) = PART.find_at(text, at) {
        at = part.end();
        match part.as_str() {
            "(" | "[" | "{" => open += 1,
            ")" | "]" | "}" => open -= 1,
            raw if raw.ends_with("#\"") && raw.starts_with(['b', 'r']) => {
                let end = format!("\"{}", "#".repeat(raw.matches('#').count()));
                let Some(length) = text[at..].find(&end) else { return text.len() };
                at += length + end.len();
            }
            _ => {}
        }
        if open == 0 {
            return at;
        }
    }
    text.len()
}

/// Which code runs while something is built: build scripts, macros of the workspace, and the crates that these use.
pub struct RunsInBuild {
    folders: BTreeSet<String>,
    scripts: BTreeSet<String>,
}

impl RunsInBuild {
    /// `manifests` are the crates, by their folders.
    pub fn of(manifests: &BTreeMap<String, Table>) -> Self {
        let get = |manifest: &Table, table: &str, name: &str| manifest.get(table)?.get(name).cloned();
        let names: BTreeMap<_, _> = manifests
            .iter()
            .filter_map(|(folder, manifest)| Some((get(manifest, "package", "name")?.as_str()?.to_owned(), folder.as_str())))
            .collect();
        let needs = |manifest: &Table, kind: &str| -> Vec<&str> {
            let targets = manifest.get("target").and_then(Value::as_table).into_iter().flat_map(Table::values).filter_map(Value::as_table);
            let tables = [manifest].into_iter().chain(targets).filter_map(|table| table.get(kind)?.as_table()).flatten();
            let name = |(name, one): (&String, &Value)| one.get("package").and_then(Value::as_str).unwrap_or(name).to_owned();
            tables.filter_map(|one| names.get(&name(one)).copied()).collect()
        };
        let is_macro = |manifest: &Table| ["proc-macro", "proc_macro"].iter().any(|name| get(manifest, "lib", name) == Some(Value::Boolean(true)));
        let macros = manifests.iter().filter(|(_, manifest)| is_macro(manifest)).map(|(folder, _)| folder.as_str());
        let mut todo: Vec<_> = manifests.values().flat_map(|manifest| needs(manifest, "build-dependencies")).chain(macros).collect();
        let mut folders = BTreeSet::new();
        while let Some(folder) = todo.pop() {
            if folders.insert(folder.to_owned()) {
                todo.extend(needs(&manifests[folder], "dependencies"));
            }
        }
        let script = |(folder, manifest): (&String, &Table)| {
            let script = get(manifest, "package", "build")?;
            Some(crate::files::join(folder, script.as_str()?))
        };
        Self { folders, scripts: manifests.iter().filter_map(script).collect() }
    }

    /// Whether this file can be part of it. The modules of a build script are often in a folder `build`.
    pub fn has(&self, path: &str) -> bool {
        let is_script = Path::new(path).iter().any(|name| name == "build.rs" || name == "build");
        is_script || self.scripts.contains(path) || self.folders.iter().any(|folder| is_below(path, folder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_of_macros() {
        for (text, is_read) in [
            ("#![doc = include_str!(\"../a.md\")]", true),
            ("let x = include_str!(concat!(env!(\"dir\"), \"/a.md\"));", true),
            ("#[template(path = \"a.md\")]\nstruct x;", true),
            ("assert_eq!(x, include_bytes!(\"a.md\"))", true),
            ("custom! { x => [')', \"}\", r#\"\"}\"#], a.md }", true),
            ("custom!(x); open(\"a.md\")", false),
            ("custom!(')', \"\\\")\", r\")\"); open(\"a.md\")", false),
            ("custom!(x, // don't \"\n br#\")\"#, /* ( */ y); open(\"a.md\")", false),
            ("assert_eq!(name, \"a.md\"); format!(\"a.md\")", false),
            ("/// open(\"a.md\")\nfn x() {}", false),
            ("custom!(x; open(\"a.md\")", true),
        ] {
            assert_eq!(while_compiling(text).contains("a.md"), is_read, "{text}");
        }
    }

    #[test]
    fn code_that_runs_in_a_build() {
        let manifests = [
            ("", "[package]\nname = \"all\"\nbuild = \"tools/make.rs\"\n[build-dependencies]\nhelp = { package = \"helper\", path = \"help\" }"),
            ("help", "[package]\nname = \"helper\"\n[dependencies]\nbase.workspace = true"),
            ("base", "[package]\nname = \"base\""),
            ("derive", "[package]\nname = \"derive\"\n[lib]\nproc-macro = true"),
            ("cli", "[package]\nname = \"cli\"\n[dependencies]\nbase = \"1\""),
        ];
        let runs = RunsInBuild::of(&manifests.iter().map(|(folder, text)| ((*folder).to_owned(), text.parse().unwrap())).collect());
        for (path, is_part) in [
            ("tools/make.rs", true),
            ("help/src/lib.rs", true),
            ("base/src/lib.rs", true),
            ("derive/src/lib.rs", true),
            ("cli/build.rs", true),
            ("cli/build/more.rs", true),
            ("cli/src/lib.rs", false),
            ("src/lib.rs", false),
        ] {
            assert_eq!(runs.has(path), is_part, "{path}");
        }
    }
}

//! `outDir` of a `tsconfig.json` as the compiler sees it. It does not have to be installed for this.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::{Captures, Regex};
use serde_json::Value;

static OUT_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"--outDir[ =]+((?:"(?:\\.|[^"\\])*"|'[^']*'|\\.|[^\s;&|"'\\])+)"#).expect("a constant"));
static COMPILER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|[^\w-])(?:vue-)?tsc(?:$|[^\w-])").expect("a constant"));
static COMMENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?s)("(?:\\.|[^"\\\n])*")|//[^\n]*|/\*.*?\*/"#).expect("a constant"));
static LAST_COMMA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"("(?:\\.|[^"\\\n])*")|,(\s*[}\]])"#).expect("a constant"));

/// With everything that it `extends`.
#[derive(Default)]
pub struct Config {
    /// `noEmit`: the compiler only checks.
    pub makes_nothing: bool,
    /// Relative to the file that sets it.
    pub out: Option<PathBuf>,
}

impl Config {
    /// Empty when there is no such file.
    pub fn read(file: &Path) -> Self {
        let mut config = Self::default();
        config.add(file, &mut BTreeSet::new());
        config
    }

    fn add(&mut self, file: &Path, seen: &mut BTreeSet<PathBuf>) {
        let Ok(file) = file.canonicalize() else { return };
        let (Some(folder), Ok(text)) = (file.parent(), fs::read_to_string(&file)) else { return };
        if !seen.insert(file.clone()) {
            return;
        }
        let json = parse(&text);
        let bases = json["extends"].as_array().map_or_else(|| vec![&json["extends"]], |bases| bases.iter().collect());
        for base in bases.into_iter().filter_map(Value::as_str) {
            if let Some(base) = find(folder, base) {
                self.add(&base, seen);
            }
        }
        let options = &json["compilerOptions"];
        if let Some(value) = options["noEmit"].as_bool() {
            self.makes_nothing = value;
        }
        if let Some(out) = options["outDir"].as_str().filter(|out| !out.is_empty()) {
            self.out = Some(folder.join(out));
        }
    }
}

/// `extends` names a file, or something in a package.
fn find(folder: &Path, base: &str) -> Option<PathBuf> {
    let with_end = |path: &Path| PathBuf::from(format!("{}.json", path.display()));
    let candidates: Vec<_> = if base.starts_with(['.', '/']) {
        vec![folder.join(base), with_end(&folder.join(base))]
    } else {
        let places = folder.ancestors().map(|folder| folder.join("node_modules").join(base));
        places.flat_map(|path| [with_end(&path), path.join("tsconfig.json"), path]).collect()
    };
    candidates.into_iter().find(|path| path.is_file())
}

/// JSON with comments, and with a comma after the last value.
fn parse(text: &str) -> Value {
    let keep = |found: &Captures| found.get(1).map_or_else(String::new, |text| text.as_str().to_owned());
    let text = COMMENT.replace_all(text.trim_start_matches('\u{feff}'), keep);
    let text = LAST_COMMA.replace_all(&text, |found: &Captures| found.get(1).or(found.get(2)).map_or("", |text| text.as_str()).to_owned());
    serde_json::from_str(&text).unwrap_or_default()
}

/// The `--outDir` of a script, as the shell gives it to the compiler.
pub fn flag(script: &str) -> Option<String> {
    let (mut value, mut quote) = (String::new(), None);
    let text = OUT_DIR.captures(script)?.get(1)?.as_str();
    let mut letters = text.chars().peekable();
    while let Some(letter) = letters.next() {
        match (letter, quote) {
            ('\'' | '"', None) => quote = Some(letter),
            (_, Some(open)) if open == letter => quote = None,
            // in double quotes a backslash stays, except before these
            ('\\', Some('"')) if !matches!(letters.peek(), Some('"' | '\\')) => value.push('\\'),
            ('\\', None | Some('"')) => value.extend(letters.next()),
            _ => value.push(letter),
        }
    }
    Some(value)
}

pub fn is_compiler(script: &str) -> bool {
    COMPILER.is_match(script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags() {
        for (script, value) in [
            ("tsc --outDir out", Some("out")),
            ("tsc --outDir=\"my out\" && x", Some("my out")),
            ("tsc --outDir 'a b'/c;x", Some("a b/c")),
            (r"tsc --outDir a\ b", Some("a b")),
            (r#"tsc --outDir "a\"b\c""#, Some(r#"a"b\c"#)),
            ("tsc -p .", None),
        ] {
            assert_eq!(flag(script).as_deref(), value, "{script}");
        }
    }

    #[test]
    fn compilers() {
        assert!(["tsc", "vue-tsc --build", "x && tsc -p ."].iter().all(|script| is_compiler(script)));
        assert!(!["tsc-watch", "my-tsc", "etsc", "vite build"].iter().any(|script| is_compiler(script)));
    }

    #[test]
    fn a_chain_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (path, text) in [
            ("a/tsconfig.json", "{\"extends\": [\"../base\", \"@x/config\"], // a comment\n \"compilerOptions\": {\"strict\": true,}}"),
            ("base.json", r#"{"extends": "./a/tsconfig.json", "compilerOptions": {"outDir": "../x/* no */dist, ]", "noEmit": true}}"#),
            ("node_modules/@x/config/tsconfig.json", r#"{"compilerOptions": {"noEmit": false}}"#),
            ("b/tsconfig.json", "\u{feff}{\"extends\": \"../a/tsconfig\", \"compilerOptions\": {\"outDir\": \"./out\"}}"),
        ] {
            fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
            fs::write(root.join(path), text).unwrap();
        }
        let config = Config::read(&root.join("a/tsconfig.json"));
        assert_eq!((config.out, config.makes_nothing), (Some(root.join("../x/* no */dist, ]")), false));
        assert_eq!(Config::read(&root.join("b/tsconfig.json")).out, Some(root.join("b/./out")));
        assert!(Config::read(&root.join("gone.json")).out.is_none());
    }
}

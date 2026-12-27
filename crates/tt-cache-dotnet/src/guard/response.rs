//! Response files: files with more options for the compiler.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use super::{Unclear, Write, path::normal};

/// What the options in these files, and in the files that they name with `@`, make the compiler of C# or VB write. The last option wins, but here every one
/// counts. All paths are relative to the project.
pub fn writes<'a>(files: impl Iterator<Item = &'a str>, project: &Path, assembly: Option<PathBuf>) -> Result<Vec<Write>, Unclear> {
    let mut reader =
        Reader { project, writes: Vec::new(), done: HashSet::new(), assemblies: assembly.into_iter().collect(), debug: None, docs: None };
    for file in files {
        reader.read(file, &mut Vec::new())?;
    }
    // named after the assembly
    for (named_by, end) in [(reader.debug, "pdb"), (reader.docs, "xml")] {
        let Some(named_by) = named_by else { continue };
        reader.writes.extend(reader.assemblies.iter().map(|file| Write { named_by: named_by.clone(), is_folder: false, path: with_end(file, end) }));
    }
    Ok(reader.writes)
}

struct Reader<'a> {
    project: &'a Path,
    writes: Vec<Write>,
    done: HashSet<PathBuf>,
    /// All paths that the assembly could get.
    assemblies: Vec<PathBuf>,
    /// The options that ask for a file next to the assembly.
    debug: Option<String>,
    docs: Option<String>,
}

impl Reader<'_> {
    /// `inside` are the files that led to this one.
    fn read(&mut self, name: &str, inside: &mut Vec<PathBuf>) -> Result<(), Unclear> {
        let file = normal(self.project, name.trim_end());
        if inside.contains(&file) {
            let last = inside.last().unwrap_or(&file).display();
            return Err(format!("the compiler response file {} includes itself, through {last}. Remove that @ line.", file.display()));
        }
        if !self.done.insert(file.clone()) {
            return Ok(());
        }
        let data = match fs::read(&file) {
            Ok(data) => data,
            // the compiler reports it, and writes nothing
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(()),
            Err(error) => return Err(format!("the compiler response file {} cannot be read ({error}).", file.display())),
        };
        inside.push(file.clone());
        for argument in text(&data).split(['\r', '\n']).flat_map(arguments) {
            if let Some(name) = argument.strip_prefix('@') {
                self.read(&unquoted(name, &format!("an @file in {}", file.display()))?, inside)?;
            } else if let Some(option) = argument.strip_prefix(['/', '-']) {
                self.option(option, &file)?;
            }
        }
        inside.pop();
        Ok(())
    }

    fn option(&mut self, option: &str, file: &Path) -> Result<(), Unclear> {
        let (name, value) = option.split_once(':').unwrap_or((option, ""));
        let name = name.to_lowercase();
        let named_by = format!("/{name} in {}", file.display());
        if name.starts_with("debug") {
            self.debug = Some(named_by.clone());
        }
        if !matches!(&*name, "out" | "pdb" | "doc" | "doc+" | "refout" | "errorlog" | "generatedfilesout" | "touchedfiles") {
            return Ok(());
        }
        let mut value = unquoted(value, &named_by)?;
        if name == "errorlog" {
            // `<file>[,version=...]`
            value = value.split([',', ';']).find(|part| !part.is_empty()).unwrap_or_default().to_owned();
        }
        if value.trim().is_empty() {
            if name.starts_with("doc") {
                self.docs = Some(named_by);
            }
            return Ok(());
        }
        // the compiler drops blanks at the end of a path, and dots at the end of some
        let full = normal(self.project, &value).to_string_lossy().into_owned();
        let mut paths = [&*full, full.trim_end(), full.trim_end_matches([' ', '.'])].map(PathBuf::from).to_vec();
        paths.dedup();
        match &*name {
            "out" => {
                // VB adds the end for the kind of the assembly
                let with_ends = |path: &PathBuf| [".dll", ".exe", ".netmodule", ".winmdobj"].map(|end| added(path, end));
                paths.extend(paths.iter().flat_map(with_ends).collect::<Vec<_>>());
                self.assemblies.extend(paths.iter().cloned());
                self.debug.get_or_insert(named_by.clone());
            }
            // whatever end it has
            "pdb" => paths.iter_mut().for_each(|path| *path = with_end(path, "pdb")),
            "touchedfiles" => {
                let with_ends = |path: &PathBuf| [".read", ".write", "/.read", "/.write"].map(|end| added(path, end));
                paths = paths.iter().flat_map(with_ends).collect();
            }
            _ => {}
        }
        let is_folder = name == "generatedfilesout";
        self.writes.extend(paths.into_iter().map(|path| Write { named_by: named_by.clone(), is_folder, path }));
        Ok(())
    }
}

fn added(path: &Path, end: &str) -> PathBuf {
    let mut path = path.as_os_str().to_owned();
    path.push(end);
    path.into()
}

/// Unlike `with_extension`, it takes `.x` for an end only.
fn with_end(path: &Path, end: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!("{}.{end}", name.rsplit_once('.').map_or(&*name, |(start, _)| start)))
}

fn text(data: &[u8]) -> String {
    let wide = |data: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<_> = data.as_chunks().0.iter().map(|pair| unit(*pair)).collect();
        String::from_utf16_lossy(&units)
    };
    let full = |data: &[u8], unit: fn([u8; 4]) -> u32| {
        data.as_chunks().0.iter().map(|four| char::from_u32(unit(*four)).unwrap_or(char::REPLACEMENT_CHARACTER)).collect::<String>()
    };
    // the mark of UTF-32 starts with the one of UTF-16
    match data {
        [0xff, 0xfe, 0, 0, rest @ ..] => full(rest, u32::from_le_bytes),
        [0, 0, 0xfe, 0xff, rest @ ..] => full(rest, u32::from_be_bytes),
        [0xff, 0xfe, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(data).into_owned(),
    }
}

/// The arguments of a line, as Roslyn splits it (`SplitCommandLineIntoArguments`). Quotes group. They stay in the argument, except around all of it. `\"`
/// is a quote as text, and `#` starts a comment only where an argument can start.
fn arguments(line: &str) -> Vec<String> {
    let mut arguments = Vec::new();
    let mut rest = line.chars().peekable();
    loop {
        while rest.next_if(|c| c.is_whitespace()).is_some() {}
        if matches!(rest.peek(), None | Some('#')) {
            return arguments;
        }
        let (mut argument, mut quotes) = (String::new(), 0);
        while let Some(c) = rest.next_if(|c| quotes % 2 == 1 || !c.is_whitespace()) {
            if c == '\\' {
                let mut slashes = 1;
                while rest.next_if_eq(&'\\').is_some() {
                    slashes += 1;
                }
                argument.push_str(&"\\".repeat(slashes));
                if rest.next_if_eq(&'"').is_some() {
                    quotes += usize::from(slashes % 2 == 0);
                    argument.push('"');
                }
                continue;
            }
            quotes += usize::from(c == '"');
            // the compiler drops these
            if !matches!(c, '\u{1}'..='\u{1f}' | '|') {
                argument.push(c);
            }
        }
        let inside = argument.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')).filter(|_| quotes == 2);
        let argument = inside.map_or(argument.clone(), str::to_owned);
        if !argument.is_empty() {
            arguments.push(argument);
        }
    }
}

fn unquoted(path: &str, named_by: &str) -> Result<String, Unclear> {
    // the rules of the compiler differ for each option
    if path.contains("\\\"") {
        return Err(format!("{named_by} has a backslash in front of a quote. Write that path without one."));
    }
    Ok(path.replace('"', ""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_as_the_compiler_splits_them() {
        for (line, expected) in [
            (r#"/a  /b:"x y"/z # tail"#, vec!["/a", r#"/b:"x y"/z"#]),
            (r#""/doc:a b" /c#d"#, vec!["/doc:a b", "/c#d"]),
            (r#"/a:"x\"y z" w"#, vec![r#"/a:"x\"y z""#, "w"]),
            (r#"/a:"x\\" w"#, vec![r#"/a:"x\\""#, "w"]),
            ("a|b\u{1}c\u{a0}d", vec!["abc", "d"]),
            (r#""" #x"#, vec![]),
        ] {
            assert_eq!(arguments(line), expected, "{line}");
        }
    }

    #[test]
    fn names_next_to_the_assembly() {
        for (path, expected) in [("/a/b.c.dll", "/a/b.c.pdb"), ("/a.b/c", "/a.b/c.pdb"), ("/a/.x", "/a/.pdb")] {
            assert_eq!(with_end(Path::new(path), "pdb"), Path::new(expected));
        }
    }

    fn paths(options: &str) -> Result<Vec<String>, Unclear> {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rsp"), options).unwrap();
        let written = writes(["a.rsp"].into_iter(), dir.path(), Some(dir.path().join("obj/x.dll")))?;
        Ok(written.iter().map(|write| write.path.strip_prefix(dir.path()).unwrap().to_str().unwrap().to_owned()).collect())
    }

    #[test]
    fn what_the_options_write() {
        assert_eq!(paths("/doc /DEBUG:full\r\n/optimize"), Ok(vec!["obj/x.pdb".into(), "obj/x.xml".into()]));
        assert_eq!(paths("-PDB:a.map /touchedfiles:t"), Ok(["a.pdb", "t.read", "t.write", "t/.read", "t/.write"].map(str::to_owned).to_vec()));
        assert_eq!(paths("\"/doc:d.xml. \""), Ok(vec!["d.xml. ".into(), "d.xml.".into(), "d.xml".into()]));
        let out = paths("/out:o").unwrap();
        for file in ["o", "o.exe", "o.pdb", "obj/x.pdb"] {
            assert!(out.iter().any(|path| path == file), "{file} in {out:?}");
        }
        for (options, why) in [("@a.rsp", "includes itself"), ("@.", "cannot be read"), (r#"/doc:"obj\""#, "backslash")] {
            assert!(paths(options).unwrap_err().contains(why), "{options}");
        }
    }
}

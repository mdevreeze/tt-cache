use std::collections::BTreeSet;

#[derive(Debug, PartialEq)]
pub struct Options {
    /// How many tasks to build again.
    pub sample: usize,
    /// The same seed picks the same tasks. Without one, each call picks others.
    pub seed: Option<u64>,
    /// Pick only from these tasks, such as `build`. All when empty.
    pub tasks: BTreeSet<String>,
    /// Keep the copy, to look into it.
    pub keep: bool,
    /// Packages to leave out, given as `--filter=!@tt-cache/x`, as for `tt-cache run`.
    pub without: BTreeSet<String>,
}

impl Options {
    pub fn parse(args: &[String]) -> Result<Self, String> {
        let mut options = Self { sample: 3, seed: None, tasks: BTreeSet::new(), keep: false, without: BTreeSet::new() };
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if let Some(package) = arg.strip_prefix("--filter=!").filter(|package| !package.is_empty()) {
                options.without.insert(package.to_owned());
                continue;
            }
            let (name, value) = arg.split_once('=').map_or((arg.as_str(), None), |(name, value)| (name, Some(value.to_owned())));
            let mut value = || value.clone().or_else(|| args.next().cloned()).ok_or(format!("{name} needs a value"));
            let number = |text: String| text.parse::<u64>().map_err(|_| format!("{name} needs a number, not {text:?}"));
            match name {
                "--keep" => options.keep = true,
                "--sample" | "-n" => options.sample = usize::try_from(number(value()?)?).unwrap_or(usize::MAX),
                "--seed" => options.seed = Some(number(value()?)?),
                "--task" => options.tasks = value()?.split(',').filter(|task| !task.is_empty()).map(str::to_owned).collect(),
                _ => return Err(format!("unknown argument {arg} (only --filter=!<package> goes on to Turborepo)")),
            }
        }
        if options.sample == 0 { Err("--sample must be at least 1".to_owned()) } else { Ok(options) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Options, String> {
        Options::parse(&line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
    }

    #[test]
    fn arguments() {
        assert_eq!(parse("").unwrap().sample, 3);
        let set = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect();
        let all = Options { sample: 9, seed: Some(7), tasks: set(&["build", "bundle"]), keep: true, without: set(&["@tt-cache/a"]) };
        assert_eq!(parse("--sample 9 --seed=7 --task build,bundle --keep --filter=!@tt-cache/a"), Ok(all));
        for (line, why) in [
            ("--sample 0", "at least 1"),
            ("--sample", "needs a value"),
            ("--seed x", "needs a number"),
            ("--bogus", "unknown argument --bogus"),
            ("--filter=@tt-cache/a", "unknown argument"),
            ("--filter=!", "unknown argument"),
        ] {
            assert!(parse(line).unwrap_err().contains(why), "{line}");
        }
    }
}

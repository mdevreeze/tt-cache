//! Which files a task opened that its key does not have. A change in such a file would give an old result from the cache, so the user has to know.
//!
//! Linux tells who asks which files in a folder were opened (inotify), also by programs that a tracer or a library in the process would miss, and it costs the build
//! next to nothing. It does not tell which process it was. So a run looks only where nobody but the tasks opens files, and a file that a task running at the same
//! time has in its key is not reported.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    io,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use tt_cache_run::json;

use crate::{
    Checkout,
    checkout::{Project, Task},
    error::Result,
    glob::Glob,
    inputs::Keys,
    log,
};

/// `1` watches the tasks.
pub const WATCH: &str = "TT_CACHE_WATCH";

const FOLDER: &str = "opened";
const MISSED: &str = "missed.json";

/// Files whose meaning is in the keys in another way: the versions of the tools, or the part of a lockfile that a project uses. Or that only say what Git and
/// others leave out.
const KNOWN: [&str; 13] = [
    "rust-toolchain",
    "rust-toolchain.toml",
    "global.json",
    ".nvmrc",
    ".node-version",
    ".python-version",
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    "mise.lock",
    ".gitignore",
    ".gitattributes",
    ".ignore",
];

/// The package manager opens these of every project in a workspace, whatever it runs. Those that a task depends on are in its key.
fn is_of_the_package_manager(lang: &str, path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or_default();
    match lang {
        // the last ones are Yarn itself, and what it makes from its lockfile
        "js" => matches!(name, "package.json" | ".npmrc") || path.starts_with(".yarn/releases/") || path.starts_with(".pnp."),
        "py" => name == "pyproject.toml",
        "rust" => name == "Cargo.toml",
        _ => false,
    }
}

/// What one task opened.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Record {
    /// In milliseconds since 1970.
    start: u64,
    end: u64,
    /// Nobody stores its result, so it may read anything.
    uncached: bool,
    /// The files that its key does not have.
    opened: BTreeSet<String>,
    /// Why there can be more.
    incomplete: Option<String>,
}

/// Runs the steps of a task, and notes what they open.
pub fn note(checkout: &Checkout, project: &Project, task: &Task, steps: impl FnOnce() -> Result<u8>) -> Result<u8> {
    if checkout.env.get(OsStr::new(WATCH)).is_none_or(|watch| watch != "1") {
        return steps();
    }
    let watch = files(checkout, project, task).and_then(|files| Ok(watch::Watch::start(checkout.root(), files)?));
    let watch = match watch {
        Ok(watch) => watch,
        Err(why) => {
            log(&format!("{task}: cannot see which files it opens: {why}"));
            return steps();
        }
    };
    let start = now();
    let (code, opened, incomplete) = watch.during(steps);
    let record = Record { start, end: now(), uncached: checkout.is_uncached(project, task), opened, incomplete };
    let text = serde_json::to_vec(&record).map_err(io::Error::from)?;
    checkout.local(&format!("state/{FOLDER}"))?.replace(&format!("{}.json", task.file_name()), &text)?;
    code
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().try_into().unwrap_or(u64::MAX)
}

/// The files in Git that this task should not open.
fn files(checkout: &Checkout, project: &Project, task: &Task) -> Result<BTreeSet<String>> {
    let manifest = checkout.folder.manifest();
    let paths = |value: &serde_json::Value| -> Vec<String> { serde_json::from_value(value.clone()).unwrap_or_default() };
    let own = &manifest["projects"][&task.project];
    // the keys have the content of the first, and whether the second are there
    let mut known: BTreeSet<_> = [&manifest["publicEnv"], &manifest["secretFiles"], &own["nuget"]].into_iter().flat_map(paths).collect();
    known.extend(manifest["js"]["lockfile"].as_str().map(str::to_owned));
    known.extend(project.secret_sources(&task.name).iter().cloned());
    let unread: Vec<_> = paths(&own["unread"]).into_iter().map(Glob::from).collect();
    let keys = Keys::of(checkout);
    let covers = keys.covers(task)?;
    let is_missing = |path: &String| {
        let name = path.rsplit('/').next().unwrap_or_default();
        !KNOWN.contains(&name)
            && !is_of_the_package_manager(&project.lang, path)
            && !path.starts_with(".turboturbo/")
            && !known.contains(path)
            && !covers(path)
            && !unread.iter().any(|glob| glob.matches(path))
    };
    Ok(crate::git::list(checkout, &["-c"])?.into_iter().filter(is_missing).collect())
}

/// Files that no key of a task has.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Missed {
    /// More than one when they ran at the same time: then it was one of them.
    tasks: Vec<String>,
    files: Vec<String>,
}

/// After a run: writes for the summary what the tasks opened and their keys do not have.
pub fn find_missed(checkout: &Checkout) -> Result<()> {
    let folder = checkout.state(FOLDER);
    if !folder.is_dir() {
        return Ok(());
    }
    let mut records = BTreeMap::new();
    for file in tt_cache_run::files(&folder, ".json") {
        if let Some(task) = file.file_stem().and_then(OsStr::to_str).and_then(Task::from_file_name) {
            records.insert(task, serde_json::from_value::<Record>(json(&file)).unwrap_or_default());
        }
    }
    let (missed, incomplete) =
        (missed(checkout, &records)?, records.iter().filter_map(|(task, one)| Some((task.to_string(), one.incomplete.clone()?))));
    let found = serde_json::json!({ "missed": missed, "incomplete": incomplete.collect::<BTreeMap<_, _>>() });
    Ok(checkout.local("state")?.replace(MISSED, found.to_string().as_bytes())?)
}

fn missed(checkout: &Checkout, records: &BTreeMap<Task, Record>) -> Result<Vec<Missed>> {
    let (keys, mut covers, mut found) = (Keys::of(checkout), BTreeMap::new(), BTreeMap::<BTreeSet<&Task>, BTreeSet<&String>>::new());
    for (task, record) in records.iter().filter(|(_, record)| !record.uncached) {
        let others: Vec<_> = records.iter().filter(|(other, one)| *other != task && one.start <= record.end && record.start <= one.end).collect();
        'files: for file in &record.opened {
            let mut tasks = BTreeSet::from([task]);
            for (other, one) in &others {
                if one.opened.contains(file) {
                    if one.uncached {
                        continue 'files;
                    }
                    tasks.insert(other);
                } else {
                    if !covers.contains_key(other) {
                        covers.insert(*other, keys.covers(other)?);
                    }
                    if covers[other](file) {
                        continue 'files;
                    }
                }
            }
            found.entry(tasks).or_default().insert(file);
        }
    }
    let text = |(tasks, files): (BTreeSet<&Task>, BTreeSet<&String>)| Missed {
        tasks: tasks.into_iter().map(Task::to_string).collect(),
        files: files.into_iter().cloned().collect(),
    };
    Ok(found.into_iter().map(text).collect())
}

#[cfg(target_os = "linux")]
mod watch {
    use std::{
        collections::{BTreeSet, HashMap},
        fs,
        io::{self, PipeReader},
        mem::MaybeUninit,
        os::fd::OwnedFd,
        path::Path,
        thread,
        time::{Duration, Instant},
    };

    use rustix::{
        event::{PollFd, PollFlags, poll},
        fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
        io::Errno,
    };

    /// For its own summary, Turborepo runs `git diff` next to the first tasks. That opens every file that is not as in the last commit.
    fn after_git_of_turborepo() -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(10);
        let mut times_without = 0;
        // twice, because it can start a second one after the first
        while times_without < 2 {
            if Instant::now() > end {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "the Git that Turborepo started does not end"));
            }
            times_without = if runs_git(&processes()) { 0 } else { times_without + 1 };
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// The name and the parent of every process.
    fn processes() -> HashMap<u32, (String, u32)> {
        let stat = |entry: fs::DirEntry| {
            let pid = entry.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(entry.path().join("stat")).ok()?;
            // the name is in brackets, and can have brackets and spaces
            let (name, rest) = stat.split_once('(')?.1.rsplit_once(')')?;
            let mut rest = rest.split_ascii_whitespace();
            let (state, parent) = (rest.next()?, rest.next()?.parse().ok()?);
            (state != "Z").then(|| (pid, (name.to_owned(), parent)))
        };
        fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(stat).collect()
    }

    /// Whether the Turborepo that started this process also has a Git.
    pub(super) fn runs_git(processes: &HashMap<u32, (String, u32)>) -> bool {
        let mut pid = std::process::id();
        while let Some((name, parent)) = processes.get(&pid) {
            if name.starts_with("turbo") {
                return processes.values().any(|(name, parent)| name == "git" && *parent == pid);
            }
            pid = *parent;
        }
        false
    }

    pub struct Watch {
        files: BTreeSet<String>,
        /// By the number of the watch.
        folders: HashMap<i32, String>,
        events: OwnedFd,
        incomplete: Option<String>,
    }

    impl Watch {
        /// Watches the folders of these files.
        pub fn start(root: &Path, files: BTreeSet<String>) -> io::Result<Self> {
            after_git_of_turborepo()?;
            let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
            let (mut folders, mut incomplete) = (HashMap::new(), None);
            let names: BTreeSet<_> = files.iter().map(|file| file.rsplit_once('/').map_or("", |(folder, _)| folder)).collect();
            for folder in names {
                // only a file that was not open for writing: a task may write what it does not read
                match inotify::add_watch(&events, root.join(folder), WatchFlags::CLOSE_NOWRITE | WatchFlags::ONLYDIR) {
                    Ok(number) => drop(folders.insert(number, folder.to_owned())),
                    Err(Errno::NOSPC) => {
                        incomplete = Some("the limit fs.inotify.max_user_watches is too low for this repository".to_owned());
                        break;
                    }
                    // Git knows files that are not there
                    Err(Errno::NOENT | Errno::NOTDIR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(Self { files, folders, events, incomplete })
        }

        /// What was opened while `work` ran, and why there can be more.
        pub fn during<T>(mut self, work: impl FnOnce() -> T) -> (T, BTreeSet<String>, Option<String>) {
            let Ok((ends, end)) = io::pipe() else {
                return (work(), BTreeSet::new(), Some("no pipe".to_owned()));
            };
            thread::scope(|scope| {
                let reader = scope.spawn(move || {
                    let opened = self.read(&ends);
                    (opened, self.incomplete)
                });
                let result = work();
                drop(end);
                let (opened, incomplete) = reader.join().unwrap_or_else(|_| (BTreeSet::new(), Some("the reader stopped".to_owned())));
                (result, opened, incomplete)
            })
        }

        /// Until the other side of `ends` is closed. The kernel has every event by then.
        fn read(&mut self, ends: &PipeReader) -> BTreeSet<String> {
            let (mut opened, mut space) = (BTreeSet::new(), [MaybeUninit::uninit(); 64 << 10]);
            loop {
                let mut ready = [PollFd::new(&self.events, PollFlags::IN), PollFd::new(ends, PollFlags::IN)];
                let is_done = match poll(&mut ready, None) {
                    Ok(_) => !ready[1].revents().is_empty(),
                    Err(Errno::INTR) => continue,
                    Err(_) => true,
                };
                let mut reader = inotify::Reader::new(&self.events, &mut space);
                while let Ok(event) = reader.next() {
                    if event.events().contains(ReadFlags::QUEUE_OVERFLOW) {
                        self.incomplete = Some("it opened files faster than tt-cache could note them".to_owned());
                    }
                    let Some((folder, name)) = self.folders.get(&event.wd()).zip(event.file_name()) else {
                        continue;
                    };
                    let name = name.to_string_lossy();
                    let path = if folder.is_empty() { name.into_owned() } else { format!("{folder}/{name}") };
                    if self.files.contains(&path) {
                        opened.insert(path);
                    }
                }
                if is_done {
                    return opened;
                }
            }
        }
    }
}

/// Only Linux can tell.
#[cfg(not(target_os = "linux"))]
mod watch {
    use std::{collections::BTreeSet, io, path::Path};

    pub struct Watch;

    impl Watch {
        pub fn start(_: &Path, _: BTreeSet<String>) -> io::Result<Self> {
            Err(io::Error::new(io::ErrorKind::Unsupported, "this works on Linux only"))
        }

        pub fn during<T>(self, work: impl FnOnce() -> T) -> (T, BTreeSet<String>, Option<String>) {
            (work(), BTreeSet::new(), None)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use serde_json::{Value, json};

    use super::*;
    use crate::{
        checkout::tests::{Sample, task},
        inputs::{CHECKOUT, NAMED},
    };

    /// Two projects, `a` and `b`.
    fn sample() -> Sample {
        let mut sample = Sample::new();
        sample.checkout.env.insert(WATCH.into(), "1".into());
        for path in [
            "a/x",
            "a/README.md",
            "a/NOTES.md",
            "b/Cargo.toml",
            "b/x",
            "shared/deep/x",
            "shared/y",
            "top",
            ".nvmrc",
            "public.env",
            "b/package.json",
            "b/Cargo.toml",
        ] {
            sample.write(path, "1");
        }
        sample.git(&["add", "-A"]);
        sample.write("a/dist/x", "1");
        let inputs = |name: &str| json!([format!("{CHECKOUT}{name}/**"), format!("!{CHECKOUT}{name}/*.md"), format!("{NAMED}{name}.json")]);
        let tasks: BTreeMap<_, _> = ["a", "b"].map(|name| (format!("@tt-cache/{name}#build"), json!({ "inputs": inputs(name) }))).into();
        sample.write(".turboturbo/turbo.json", &json!({ "tasks": tasks }).to_string());
        sample.write(".turboturbo/state/named/a.json", r#"{"a/README.md": "checksum"}"#);
        let projects = json!({ "a": { "unread": ["shared/y"] } });
        sample.write(
            ".turboturbo/manifest.json",
            &json!({ "projects": projects, "publicEnv": ["public.env"], "js": { "lockfile": "yarn.lock" } }).to_string(),
        );
        for name in ["a", "b"] {
            sample.project(name, &json!({ "lang": "js", "dir": name }));
        }
        sample
    }

    fn run(sample: &Sample, name: &str, script: &str) {
        let task = task(name);
        let project = sample.checkout.project(&task.project).unwrap();
        let shell = || Ok(u8::from(!Command::new("sh").args(["-c", script]).current_dir(sample.checkout.root()).status()?.success()));
        assert_eq!(note(&sample.checkout, &project, &task, shell).unwrap(), 0);
    }

    fn found(sample: &Sample) -> Value {
        find_missed(&sample.checkout).unwrap();
        json(&sample.checkout.state(MISSED))["missed"].take()
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn what_no_key_has() {
        let sample = sample();
        run(
            &sample,
            "a#build",
            "cat a/x a/README.md a/dist/x .nvmrc public.env shared/y b/package.json yarn.lock .yarn/releases/yarn.cjs; ls -lR; test -e top; echo 2 > top",
        );
        assert_eq!(found(&sample), json!([]));
        run(&sample, "a#build", "cat b/x b/Cargo.toml a/NOTES.md < shared/deep/x; cat top");
        assert_eq!(found(&sample), json!([{ "tasks": ["a#build"], "files": ["a/NOTES.md", "b/Cargo.toml", "b/x", "shared/deep/x", "top"] }]));
    }

    #[test]
    fn not_without_the_setting() {
        let mut sample = sample();
        sample.checkout.env.remove(OsStr::new(WATCH));
        run(&sample, "a#build", "cat top");
        assert!(!sample.checkout.state(FOLDER).exists());
        assert_eq!(found(&sample), Value::Null);
    }

    #[test]
    fn tasks_at_the_same_time() {
        let sample = sample();
        let record = |start, end, uncached, opened: &[&str]| Record {
            start,
            end,
            uncached,
            opened: opened.iter().map(|path| (*path).to_owned()).collect(),
            incomplete: None,
        };
        let both = |a: Record, b: Record| {
            let found = missed(&sample.checkout, &[(task("a#build"), a), (task("b#build"), b)].into()).unwrap();
            found.into_iter().map(|one| format!("{}: {}", one.tasks.join("|"), one.files.join(" "))).collect::<Vec<_>>()
        };
        assert_eq!(both(record(0, 9, false, &["b/x", "top"]), record(10, 20, false, &["top"])), ["a#build: b/x top", "b#build: top"]);
        assert_eq!(both(record(0, 15, false, &["b/x", "top"]), record(10, 20, false, &["top"])), ["a#build|b#build: top"], "`b` may read b/x");
        assert!(both(record(0, 15, false, &["top"]), record(10, 20, true, &["top"])).is_empty(), "an uncached task may read all");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn only_git_of_turborepo_counts() {
        let me = std::process::id();
        let runs_git = |turborepo: &str, parent_of_git: u32| {
            let processes = [(me, ("tt-cache", 3)), (3, ("sh", 2)), (2, (turborepo, 1)), (1, ("git", 0)), (4, ("git", parent_of_git))];
            watch::runs_git(&processes.map(|(pid, (name, parent))| (pid, (name.to_owned(), parent))).into())
        };
        assert!(runs_git("turbo-2.11.13", 2));
        assert!(!runs_git("turbo-2.11.13", 1) && !runs_git("turbo-2.11.13", me), "of others, or of the task");
        assert!(!runs_git("bash", 2), "no Turborepo");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn many_files() {
        let sample = sample();
        let files: BTreeSet<_> = (0..3000).map(|at| format!("many/{}/{at}", at % 50)).collect();
        files.iter().for_each(|file| sample.write(file, ""));
        let watch = watch::Watch::start(sample.checkout.root(), files.clone()).unwrap();
        let read = || files.iter().for_each(|file| drop(fs::read(sample.path(file)).unwrap()));
        let ((), opened, incomplete) = watch.during(read);
        assert!(opened == files && incomplete.is_none());
    }
}

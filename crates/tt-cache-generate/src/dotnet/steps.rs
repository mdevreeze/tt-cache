//! The commands of the .NET tasks, for a POSIX shell. `$R` is the checkout, `$W` a folder for the task alone, and `$S` the build folder that all projects
//! use, one task at a time.

/// Build servers would outlive the task.
pub const NO_SERVER: &str = "export DOTNET_CLI_USE_MSBUILD_SERVER=0";

/// The SDK writes the commit into the version of each assembly. A cached one would then name an older commit, so nothing is written.
const NO_COMMIT: &str = "-p:EnableSourceControlManagerQueries=false -p:IncludeSourceRevisionInInformationalVersion=false";

/// The outputs do not name the place of the checkout.
const PLAIN: &str = r#" -p:PathMap="$R=/_/" -nodeReuse:false"#;

/// Folders for the outputs that are not in the project.
const REDIRECT: &str = r#" -p:CustomBeforeDirectoryBuildProps="$TT_CACHE_HOME/tt-gen/redirect.props" -p:TtRoot="$R/" -p:TtShared="$S""#;

const HOOKS: &str = r#"python3 -I "${TT_CACHE_HOME:?run through bin/tt-cache}/tt-gen/dncache.py""#;

/// One project. `locked` are the flags for its lockfile.
pub struct Commands<'a> {
    pub file: &'a str,
    pub locked: &'a str,
    pub configuration: &'a str,
}

impl Commands<'_> {
    /// `verb` is `build` or `test`.
    pub fn in_place(&self, verb: &str) -> Vec<String> {
        let restore = guarded(&format!("dotnet restore {}{}{PLAIN}", self.file, self.locked));
        vec![NO_SERVER.to_owned(), restore, format!("{} {NO_COMMIT}{}", self.after_restore(verb, PLAIN), results(verb))]
    }

    /// `bin` is the folder of the outputs, relative to the checkout.
    pub fn redirected(&self, verb: &str, bin: &str) -> Vec<String> {
        let flags = format!("{REDIRECT}{PLAIN}");
        let restore = format!("dotnet restore {}{}{flags}", self.file, self.locked);
        let mut steps = vec![NO_SERVER.to_owned(), format!("{restore} && {} {NO_COMMIT}{}", self.after_restore(verb, &flags), results(verb))];
        if verb == "build" {
            steps.extend([format!(r#"mkdir -p "$W/{bin}""#), format!(r#"cp -Rp "$S/{bin}/." "$W/{bin}/""#)]);
        }
        steps
    }

    fn after_restore(&self, verb: &str, flags: &str) -> String {
        format!("dotnet {verb} {} --no-restore -c {}{flags}", self.file, self.configuration)
    }

    /// The tests of a project that a solution has built.
    pub fn test_built(&self) -> Vec<String> {
        let restore = guarded(&format!("dotnet restore {}{} -nodeReuse:false", self.file, self.locked));
        let test = format!("dotnet test {} --no-build --no-restore -c {} -nodeReuse:false{}", self.file, self.configuration, results("test"));
        vec![NO_SERVER.to_owned(), restore, test]
    }
}

fn results(verb: &str) -> &'static str {
    if verb == "test" { r#" --results-directory "$W/TestResults""# } else { "" }
}

/// A restore can write a lockfile. This puts every lockfile back as it was, also when the restore fails, and then the task fails.
fn guarded(command: &str) -> String {
    let lockfiles = r#""${TT_CACHE_HOME:?run through bin/tt-cache}/bin/tt-cache" stage "$R/.turboturbo" lockfiles"#;
    format!(r#"{lockfiles} save "$W" && {{ {command}; rc=$?; {lockfiles} check "$W" || exit 1; [ "$rc" = 0 ]; }}"#)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CompileCache {
    /// The hook still keeps the compiler from writing files that Git has, in a run of a developer.
    Off,
    On,
    /// Also skips whole projects.
    WithProjects,
}

/// One build of all projects in a solution. It restores in the same process, because a second one costs another evaluation of every project.
///
/// The variables with a default are for a build of a developer, on top of an earlier one. `tt-cache stage` then sets them to what a plain `dotnet build` does:
/// it keeps its MSBuild processes, and it writes the commit.
pub fn solution(file: &str, configuration: &str, cache: CompileCache) -> Vec<String> {
    let flags = format!("${{TT_CACHE_MSBUILD_REUSE--nodeReuse:false}} ${{TT_CACHE_DOTNET_COMMIT_FLAGS-{NO_COMMIT}}}");
    let server = r#"export DOTNET_CLI_USE_MSBUILD_SERVER="${TT_CACHE_MSBUILD_SERVER-0}""#;
    // processes that live for one build do not win back the time to instrument their code. Measured: a fifth of a build with a full cache
    let jit = r#"{ [ -n "${TT_CACHE_MSBUILD_REUSE+set}" ] || export DOTNET_TieredPGO="${DOTNET_TieredPGO-0}"; }"#;
    let mut build = format!("dotnet build {file} -c {configuration} -p:RestoreLockedMode=true {flags}");
    let option = match cache {
        CompileCache::Off => " --cache off",
        CompileCache::On => "",
        CompileCache::WithProjects => " --project-cache on",
    };
    if cache == CompileCache::WithProjects {
        let restore = format!("dotnet restore {file} -p:Configuration={configuration} -p:RestoreLockedMode=true {flags}");
        let graph = format!("dotnet msbuild {file} -graph -p:TtProjectGraph=true -p:Configuration={configuration} {flags}");
        build = format!(r#"if [ -n "$DNC" ] && grep -q "<ProjectCachePlugin " "$DNC"; then {restore} && {graph}; else {build}; fi"#);
    }
    if cache != CompileCache::Off {
        // also after a failed build: what it compiled is good
        let flush = format!(r#"{{ [ -z "$DNC" ] || {HOOKS} flush --gen "$R/.turboturbo" --work "$W" || :; }}"#);
        build = format!(r#"{build}; b=$?; {flush}; [ "$b" = 0 ]"#);
    }
    vec![format!("{server} && {jit}"), prepare(option), IMPORT_HOOKS.to_owned(), guarded(&build)]
}

/// Prints the file with the hooks for this SDK, or nothing and why.
fn prepare(option: &str) -> String {
    format!(r#"{{ DNC=$({HOOKS} prepare --gen "$R/.turboturbo" --work "$W" --cwd .{option}) || DNC=; }}"#)
}

/// As variables, which every project can overrule. The first file comes right after `CoreCompile` of the SDK, so a later one still wins. The second one comes last,
/// and reports the projects that do not use ours. Values that the environment has already stay in effect.
const IMPORT_HOOKS: &str = concat!(
    r#"if [ -n "$DNC" ]; then export CustomBeforeMicrosoftCommonTargets="${DNC%.targets}.before.targets" "#,
    r#"AfterMicrosoftNETSdkTargets="$DNC${AfterMicrosoftNETSdkTargets:+;$AfterMicrosoftNETSdkTargets}"; fi"#
);

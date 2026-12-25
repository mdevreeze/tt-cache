#!/usr/bin/env python3
"""tt-cache's per-project CoreCompile cache for a .NET solution build (solution mode).  stdlib only.

  dncache.py prepare --gen <.turboturbo> --work <$W: .turboturbo/local/node_modules/pkgs/<slug>/work/build> [--cwd <dir>] [--cache off]
      called by the generated solution build step right before `dotnet build`.  Prints the path of a .targets file <hook>.targets
      (nothing when the cache is off, reason on stderr).  The step exports two ENVIRONMENT properties, the lowest precedence MSBuild
      has (a project's own value always wins): CustomBeforeMicrosoftCommonTargets = <hook>.before.targets, imported right after the
      SDK's CoreCompile, puts tt-cache's copy in its place, so every CoreCompile the repo, a package or the CI defines later still wins;
      AfterMicrosoftNETSdkTargets = <hook>.targets reports the projects where that was not possible.  Never fails.
        * builds tt-dotnet/TtCompileCache.cs once per SDK with the SDK's own csc (no packages, no restore) into
          ${XDG_CACHE_HOME:-~/.cache}/turboturbo/dncache/<hash>/
        * reads the SDK's Microsoft.CSharp.Core.targets and writes tt-cache's CoreCompile: the SDK's own target, copied exactly, with the
          lookup right before Csc (handing the task EVERY parameter CoreCompile passes to Csc, with their final values) and the
          save right after it; a parameter tt-cache does not know (a newer SDK) turns the cache off for every project, with the reason.
          The hook it prints imports that copy only for C# projects that use this SDK's own CoreCompile
        * in a local `tt-cache run` (state/protect-tracked, written by gen.py taint) the hook also fails a project whose compiler would
          write a git-tracked file.  Then there is a hook with the cache off as well: it caches nothing and only protects
  dncache.py flush --gen <.turboturbo> --work <$W>
      called by the build step right after `dotnet build`: writes the entries of this build's compiles into the local dir
      (hashing, compression and writes off MSBuild's critical path, in parallel; in the native library when the run has one, else
      here).  Never fails.
  dncache.py guard --list <file> --tracked <file> --top <git checkout>
      the check of a compile's output files when tt-cache's MSBuild task could not be built (see render_plain).  Prints the reason and
      exits 1 when the compiler would write a git-tracked file
  dncache.py stats --gen <.turboturbo>          the per-run counts as JSON (also used by summary.py)
  dncache.py native-build --out <dir>
      builds tt-dotnet/native with cargo (--locked) into <dir>, stamped: an artifact to review and hand to runners
      (TT_CACHE_DNCACHE_NATIVE_DIR).  Needs a Rust toolchain; nothing else here does
  dncache.py scan <zip>...                      prints `ok <zip>` per entry the output secret scan passes, then `done <n>`

Env (set by bin/tt-cache via tt-cache/dncache.env.sh; all optional): TT_CACHE_DNCACHE=0 (off), TT_CACHE_OFF=1 (off), TT_CACHE_DNCACHE_DIR (local
entries; default <gen>/.dncache), TT_CACHE_DNCACHE_REMOTE (<endpoint>/<container>/dotnet), TT_CACHE_DNCACHE_SAS_FILE (read-only SAS, private
file), TT_CACHE_DNCACHE_JOB_DIR (the job's circuit-breaker dir).

Native code (optional: without it the MSBuild task and flush do the same work themselves, with the same keys and entry format):
prepare and flush use the
library in TT_CACHE_DNCACHE_NATIVE_DIR, in tt-dotnet/prebuilt for this platform, or one it built earlier
for these sources (${XDG_CACHE_HOME:-~/.cache}/turboturbo/dnnative/),
and only with TT_CACHE_DNCACHE_NATIVE=build does prepare run cargo itself; TT_CACHE_DNCACHE_NATIVE=0 turns it off."""
import ctypes
import fcntl
import functools
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path
from xml.sax.saxutils import quoteattr

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from layout import LOCAL  # noqa: E402
SRC = HERE.parent / "tt-dotnet" / "TtCompileCache.cs"
SOURCES = (SRC, SRC.with_name("Native.cs"))              # the MSBuild task
NATIVE = SRC.with_name("native")                        # its optional native library (a Rust crate)
NATIVE_BUNDLED = SRC.with_name("prebuilt")
NATIVE_LIB = "libtt_dncache_native.so"
NATIVE_STAMP = "tt-dncache-native.json"                 # {abi, source, target, sha256}
NATIVE_ABI = 4                                          # Native.Abi and lib.rs ABI
VERSION = "1"
# every parameter CoreCompile passes to Csc in SDK 9.0.3xx / 10.0.4xx / 11.0.1xx.  Anything else -> the cache is off (a new
# parameter may be a new input or a new output tt-cache would not restore)
KNOWN = {
    "AddModules", "AdditionalFiles", "AdditionalLibPaths", "AllowUnsafeBlocks", "AnalyzerConfigFiles", "Analyzers",
    "ApplicationConfiguration", "BaseAddress", "CheckForOverflowUnderflow", "ChecksumAlgorithm", "CodeAnalysisRuleSet", "CodePage",
    "DebugType", "DefineConstants", "DelaySign", "Deterministic", "DisableSdkPath", "DisabledWarnings", "DocumentationFile",
    "EmbedAllSources", "EmbeddedFiles", "EmitDebugInformation", "EnvironmentVariables", "ErrorEndLocation", "ErrorLog",
    "ErrorReport", "Features", "FileAlignment", "GenerateFullPaths", "GeneratedFilesOutputPath", "HighEntropyVA", "Instrument",
    "InterceptorsNamespaces", "InterceptorsPreviewNamespaces", "KeyContainer", "KeyFile", "LangVersion", "LinkResources",
    "MainEntryPoint", "ModuleAssemblyName", "NoConfig", "NoLogo", "NoStandardLib", "NoWin32Manifest", "Nullable", "Optimize",
    "OutputAssembly", "OutputRefAssembly", "PathMap", "PdbFile", "Platform", "Prefer32Bit", "PreferredUILang", "ProjectName",
    "ProvideCommandLineArgs", "PublicSign", "RefOnly", "References", "ReportAnalyzer", "ReportIVTs", "Resources", "ResponseFiles",
    "RuntimeMetadataVersion", "SharedCompilationId", "SkipAnalyzers", "SkipCompilerExecution", "SourceLink", "Sources",
    "SubsystemVersion", "TargetFramework", "TargetType", "ToolExe", "ToolPath", "TreatWarningsAsErrors",
    "UseHostCompilerIfAvailable", "UseSharedCompilation", "Utf8Output", "VsSessionGuid", "WarningLevel", "WarningsAsErrors",
    "WarningsNotAsErrors", "Win32Icon", "Win32Manifest", "Win32Resource"}
OUTPUTS = {"OutputAssembly", "OutputRefAssembly", "PdbFile", "DocumentationFile"}     # restored on a hit
NOT_FILES = OUTPUTS | {"ErrorLog", "GeneratedFilesOutputPath"}                       # never content-hashed (they are written)
VOLATILE = {"SharedCompilationId", "VsSessionGuid"}                                  # no effect on the output, differ per session
ITEMS_RE = re.compile(r"^\s*@\(\w+\)\s*(;\s*@\(\w+\)\s*)*$")


def mark(gen, phase: str):
    """a phase boundary for the run profile (stage.py mark)"""
    import time
    try:
        with open(os.path.join(gen, LOCAL, "state", "profile.tsv"), "a", encoding="utf-8") as f:
            f.write(f"{phase}\t{time.time():.3f}\n")
    except (OSError, TypeError):
        pass


def say(msg: str):
    print(f"tt-cache compile cache: {msg}", file=sys.stderr)


def run(cmd, cwd=None, timeout=120):
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return r if r.returncode == 0 else None


@functools.lru_cache
def sdk_dir(cwd: str) -> Path | None:
    """the SDK `dotnet build` uses in cwd (global.json applies)"""
    v = run(["dotnet", "--version"], cwd)
    ls = run(["dotnet", "--list-sdks"], cwd)
    if not v or not ls:
        return None
    ver = v.stdout.strip()
    for ln in ls.stdout.splitlines():
        m = re.match(r"(\S+)\s+\[(.+)\]$", ln.strip())
        if m and m.group(1) == ver:
            p = Path(m.group(2)) / ver
            return p if p.is_dir() else None
    return None


def csc_params(targets: Path) -> list[tuple[str, str]]:
    """(name, expression) of every attribute of the Csc task in CoreCompile, in file order"""
    root = ET.parse(targets).getroot()
    for t in root.iter():
        if t.tag.split("}")[-1] == "Target" and t.get("Name") == "CoreCompile":
            for c in t.iter():
                if c.tag.split("}")[-1] == "Csc":
                    return [(k, v) for k, v in c.attrib.items() if k != "Condition"]
    raise ValueError("no Csc task in CoreCompile")


def core_compile(targets: Path) -> tuple[dict[str, str], list]:
    """the SDK's CoreCompile target: (its attributes, its child elements, namespace-free).  tt-cache's hook redefines CoreCompile as an exact
    copy of it plus the cache steps right before and after Csc.  Anything but PropertyGroup / ItemGroup / one Csc / CallTarget ->
    ValueError (cache off): tt-cache only copies a target whose steps it understands"""
    import copy
    root = ET.parse(targets).getroot()
    for t in root.iter():
        if t.tag.split("}")[-1] == "Target" and t.get("Name") == "CoreCompile":
            kids, cscs = [], 0
            for c in t:
                if not isinstance(c.tag, str):
                    continue
                tag = c.tag.split("}")[-1]
                if tag == "Csc":
                    cscs += 1
                elif tag not in ("PropertyGroup", "ItemGroup", "CallTarget"):
                    raise ValueError(f"CoreCompile runs {tag}")
                e = copy.deepcopy(c)
                for x in e.iter():
                    if isinstance(x.tag, str):
                        x.tag = x.tag.split("}")[-1]
                e.tail = None
                kids.append(e)
            if cscs != 1:
                raise ValueError(f"CoreCompile runs Csc {cscs} times")
            return dict(t.attrib), kids
    raise ValueError("no CoreCompile target")


def ref_pack(sdk: Path) -> list[Path]:
    """the SDK's own targeting pack for the runtime it runs on (ships with the SDK)"""
    major = sdk.name.split(".")[0]
    packs = sdk.parent.parent / "packs" / "Microsoft.NETCore.App.Ref"
    best = None
    for d in packs.iterdir() if packs.is_dir() else []:
        if d.name.split(".")[0] == major and (d / "ref" / f"net{major}.0").is_dir():
            key = [int(x) if x.isdigit() else 0 for x in re.split(r"[.-]", d.name)[:3]]
            if best is None or key > best[0]:
                best = (key, d / "ref" / f"net{major}.0")
    return sorted(best[1].glob("*.dll")) if best else []


def _sha(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def _intact(dll: Path) -> bool:
    """the cached task assembly is exactly what csc wrote (its digest stamp matches): a truncated or damaged copy would make MSBuild
    fail the build with MSB4062 (ContinueOnError does not cover a task that cannot be loaded), so it is never used"""
    try:
        return dll.stat().st_size > 0 and (dll.parent / (dll.name + ".sha256")).read_text().strip() == _sha(dll)
    except OSError:
        return False


def task_dll(sdk: Path, *, plugin=False) -> Path | None:
    sources = (SRC.with_name("ProjectCache.cs"), SRC.with_name("Native.cs")) if plugin else SOURCES
    src = b"\0".join(s.read_bytes() for s in sources)
    h = hashlib.sha256(b"\0".join([VERSION.encode(), src, str(sdk).encode(), b"stamped"])).hexdigest()[:24]
    base = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "turboturbo" / "dncache" / h
    dll = base / ("TtProjectCache.dll" if plugin else "TtCompileCache.dll")
    if _intact(dll):
        return dll
    base.mkdir(parents=True, exist_ok=True)
    with open(base / ".lock", "w") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        if _intact(dll):
            return dll
        if dll.exists():
            say("the cached MSBuild task is damaged: rebuilding it")
        refs = ref_pack(sdk)
        csc = sdk / "Roslyn" / "bincore" / "csc.dll"
        msb = [sdk / "Microsoft.Build.Framework.dll", sdk / "Microsoft.Build.Utilities.Core.dll"]
        if plugin:
            msb.append(sdk / "Microsoft.Build.dll")
        if not refs or not csc.is_file() or not all(m.is_file() for m in msb):
            say(f"SDK layout not recognised ({sdk}): cache off")
            return None
        # the output keeps its final file name: csc's deterministic MVID covers the module name, and the MVID is part of every key,
        # so a per-process temp name gave every agent different keys
        tmpd = Path(tempfile.mkdtemp(dir=base, prefix="build."))
        try:
            tmp = tmpd / dll.name
            cmd = ["dotnet", "exec", str(csc), "-nologo", "-noconfig", "-target:library", "-optimize+", "-deterministic",
                   "-langversion:latest", "-nullable:enable", "-nostdlib+", f"-out:{tmp}", *(f"-r:{r}" for r in refs + msb), *map(str, sources)]
            r = run(cmd, timeout=180)
            if not r or not tmp.is_file():
                say("could not compile the MSBuild task: cache off")
                return None
            stamp = tmpd / "stamp"
            stamp.write_text(_sha(tmp) + "\n")
            (base / (dll.name + ".sha256")).unlink(missing_ok=True)    # never a valid stamp next to a half-replaced dll
            os.replace(tmp, dll)
            os.replace(stamp, base / (dll.name + ".sha256"))
        finally:
            shutil.rmtree(tmpd, ignore_errors=True)
    return dll if _intact(dll) else None


def native_source() -> str:
    """the identity of the native code's sources: part of every key (with or without the library, so both runners agree) and of
    every library's stamp"""
    files = [NATIVE / "Cargo.toml", NATIVE / "Cargo.lock", *sorted((NATIVE / "src").glob("*.rs"))]
    h = hashlib.sha256()
    for f in files:
        if f.is_file():
            data = f.read_bytes()
            h.update(f"{f.relative_to(NATIVE).as_posix()}\0{len(data)}\0".encode() + data)
    return h.hexdigest()


def native_check(d: Path) -> tuple[str | None, str]:
    """(why <d> does not hold a library of exactly these sources for this machine, "") or (None, the SHA-256 that was checked)"""
    try:
        m = json.loads((d / NATIVE_STAMP).read_text())
        want = {"abi": NATIVE_ABI, "source": native_source(), "target": f"{platform.machine()}-linux"}
        for k, v in want.items():
            if m[k] != v:
                return f"its {k} is {str(m[k])[:16]}, this tt-cache needs {str(v)[:16]}", ""
        digest = _sha(d / NATIVE_LIB)
        return (None, digest) if digest == m["sha256"] else ("the library does not match its stamp", "")
    except (OSError, ValueError, KeyError, TypeError) as e:
        return f"no readable stamped library ({type(e).__name__})", ""


def native_build(out: Path) -> str | None:
    """cargo builds the library from tt-cache's own sources and Cargo.lock into <out>, stamped; why not, or None"""
    cargo = shutil.which("cargo")
    if not cargo:
        return "no cargo"
    out.mkdir(parents=True, exist_ok=True)
    with open(out / ".lock", "w") as lk:
        fcntl.flock(lk, fcntl.LOCK_EX)
        tmpd = Path(tempfile.mkdtemp(dir=out, prefix="build."))
        try:
            source = native_source()
            env = {k: v for k, v in os.environ.items() if k not in ("CARGO_BUILD_TARGET", "CARGO_TARGET_DIR")}
            try:
                r = subprocess.run([cargo, "build", "--release", "--locked", "--target-dir", str(tmpd)], cwd=NATIVE, env=env,
                                   capture_output=True, text=True, timeout=600)
            except (OSError, subprocess.TimeoutExpired) as e:
                return f"cargo did not finish ({type(e).__name__})"
            lib = tmpd / "release" / NATIVE_LIB
            if r.returncode != 0 or not lib.is_file():
                return "cargo build failed: " + " | ".join(r.stderr.strip().splitlines()[-3:])
            stamp = tmpd / NATIVE_STAMP
            stamp.write_text(json.dumps({"abi": NATIVE_ABI, "source": source, "target": f"{platform.machine()}-linux",
                                         "sha256": _sha(lib)}) + "\n")
            (out / NATIVE_STAMP).unlink(missing_ok=True)        # never a stamp next to another library
            os.replace(lib, out / NATIVE_LIB)
            os.replace(stamp, out / NATIVE_STAMP)
        finally:
            shutil.rmtree(tmpd, ignore_errors=True)
    return native_check(out)[0]


def native_lib(build: bool = True) -> tuple[Path, str] | None:
    """(the stamped library this run may load, the SHA-256 it was checked with), or None (the task then does the work in managed
    code).  The file can be replaced at any time: whoever loads it checks its copy against that digest (run_copy)"""
    mode = os.environ.get("TT_CACHE_DNCACHE_NATIVE", "")
    if mode == "0":
        return None
    given = os.environ.get("TT_CACHE_DNCACHE_NATIVE_DIR", "")
    if given:
        d = Path(given).resolve()
        why, digest = native_check(d)
    else:
        bundled = NATIVE_BUNDLED / f"{platform.machine()}-linux"
        if bundled.is_dir():
            why, digest = native_check(bundled)
            if not why:
                return bundled / NATIVE_LIB, digest
            say(f"bundled native code not used ({bundled}: {why})")
        base = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "turboturbo" / "dnnative"
        d = base.resolve() / f"{native_source()[:24]}-{platform.machine()}"
        why, digest = native_check(d)
        if why and mode == "build" and build:
            why = native_build(d)
            if not why:
                why, digest = native_check(d)
        elif why and not (d / NATIVE_STAMP).exists():
            return None                                          # never built here: nothing to say
    if why:
        say(f"native code not used ({d}: {why})")
        return None
    return d / NATIVE_LIB, digest


def run_copy(dll: Path, state: Path, digest: str | None = None) -> Path | None:
    """the build loads a private, verified copy in this run's state dir: whatever happens to the shared per-user copy during the
    build (another tt-cache rebuilding it, a damaged disk), the assembly or library the hook names is the one checked here.  With the
    `digest` an earlier check saw, only those bytes are accepted: None if the file has changed since"""
    digest = digest or _sha(dll)
    out = state / f"{dll.stem}.{digest[:16]}{dll.suffix}"
    if out.is_file() and _sha(out) == digest:
        return out
    fd, tmp = tempfile.mkstemp(dir=state, suffix=f"{dll.suffix}.tmp")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(dll.read_bytes())
        if _sha(Path(tmp)) != digest:
            return None
        os.replace(tmp, out)
        return out
    finally:
        Path(tmp).unlink(missing_ok=True)


def task_uncached(gen: Path, slug: str) -> str | None:
    def load(p):
        try:
            return json.loads(p.read_text())
        except (OSError, ValueError):
            return {}
    why = (load(gen / LOCAL / "state" / "uncached.json") or {}).get(f"@tt-cache/{slug}#build")
    return why or (((load(gen / "manifest.json") or {}).get("projects", {}).get(slug) or {}).get("uncached") or {}).get("build")


def xml_text(s: str) -> str:
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;").replace('"', "&quot;").replace("'", "&apos;")


GUARD = "'$(SkipCompilerExecution)' != 'true' and '$(ProvideCommandLineArgs)' != 'true' and '$(DesignTimeBuild)' != 'true'"


def write_items(params: list[tuple[str, str]]) -> str:
    """the files this Csc call can write, as _TtWrite items; a response file can name more of them"""
    rows = "\n".join(f'      <_TtWrite Include={quoteattr(expr)} TtParam="{name}" />' for name, expr in params if name in NOT_FILES or name == "ResponseFiles")
    return f"""      <_TtWrite Remove="@(_TtWrite)" />
{rows}
      <_TtWrite Include="@(_DebugSymbolsIntermediatePath)" TtParam="PdbFile" />"""


def render_compile(params: list[tuple[str, str]], core_targets: Path) -> str:
    """the CoreCompile tt-cache's hook uses: the SDK's own target, attribute for attribute and step for step, plus three tt-cache steps.  Right
    before Csc (after every BeforeTargets="CoreCompile" target and CoreCompile's own property/item steps, so with exactly the values
    Csc gets) the lookup takes the key and, on a hit, writes the compiler's outputs; Csc then runs only on a miss; right after it
    the outputs are snapshotted for the cache.  Imported only for C# projects compiled with this SDK's compiler (see render_hook)"""
    unknown = sorted({n for n, _ in params} - KNOWN)
    maps = dict(params).get("PathMap") == "$(PathMap)"             # else tt-cache cannot hide the checkout's path: every key keeps it
    attrs, kids = core_compile(core_targets)
    args, items, outs = [], [], []
    for name, expr in params:
        if name in VOLATILE:
            continue
        o = "true" if name in NOT_FILES else "false"
        if ITEMS_RE.match(expr):
            for it in re.findall(r"@\((\w+)\)", expr):
                if name in OUTPUTS:
                    outs.append(f'      <_TtOut Include="@({it})" TtParam="{name}" />')
                else:
                    items.append(f'      <_TtItem Include="@({it})" TtParam="{name}" />')
        elif name in OUTPUTS:
            condition = quoteattr(f"'{expr}' != ''")
            outs.append(f'      <_TtOut Include={quoteattr(expr)} TtParam="{name}" Condition={condition} />')
        args.append(f"      <_TtArg Include={quoteattr(name)} Value={quoteattr(expr)} TtOutput=\"{o}\" />")
    roslyn = xml_text(str(core_targets.parent))
    why_unknown = f"SDK passes unknown Csc parameter(s) {', '.join(unknown)}" if unknown else ""
    lookup = f"""    <!-- tt-cache: the cache lookup, with the values Csc is called with -->
    <PropertyGroup>
      <_TtInside>true</_TtInside>
      <_TtOn>false</_TtOn>
      <_TtOn Condition="{xml_text(GUARD)}">true</_TtOn>
      <_TtHit></_TtHit>
      <_TtKey></_TtKey>
      <_TtFp></_TtFp>
      <_TtRan></_TtRan>
      <_TtAnyKey></_TtAnyKey>
      <_TtPathMap>$(PathMap)</_TtPathMap>
      <_TtNode>$(MSBuildProjectFullPath)|$(TargetFramework)|$(RuntimeIdentifier)</_TtNode>
      <_TtWhy>{xml_text(why_unknown)}</_TtWhy>
      <_TtOther>$(TargetsTriggeredByCompilation.Replace(';', '').Trim())</_TtOther>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(_TtDncMapOnly)' != 'true'">$(_TtDncOff)</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(TtCompileCache)' == 'false'">TtCompileCache=false</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(RoslynTasksAssembly)' != '' and '$([System.IO.Path]::GetFullPath($(RoslynTasksAssembly)))' != '{roslyn}/Microsoft.Build.Tasks.CodeAnalysis.dll'">compiler task from $(RoslynTasksAssembly), not the SDK's</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(RoslynTargetsPath)' != '' and '$([System.IO.Path]::GetFullPath($(RoslynTargetsPath)/Microsoft.CSharp.Core.targets))' != '{xml_text(str(core_targets))}'">compiler from $(RoslynTargetsPath), not the SDK's</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(Deterministic)' != 'true'">Deterministic is not true</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(ErrorLog)' != ''">ErrorLog is set (a compiler output tt-cache does not restore)</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '$(_TtOther)' != ''">targets run inside CoreCompile after Csc ($(TargetsTriggeredByCompilation))</_TtWhy>
      <_TtWhy Condition="'$(_TtWhy)' == '' and '@(CustomAdditionalCompileOutputs)' != ''">CustomAdditionalCompileOutputs is set</_TtWhy>
      <!-- never stored, but compiled with the path map: as a generator of the repository its dll is in the key of every project that uses it -->
      <_TtNoStore></_TtNoStore>
      <_TtNoStore Condition="'$(EmitCompilerGeneratedFiles)' == 'true'">EmitCompilerGeneratedFiles (generated sources are compiler outputs tt-cache does not restore)</_TtNoStore>
    </PropertyGroup>
    <ItemGroup Condition="'$(_TtOn)' == 'true' and '$(_TtWhy)' == ''">
      <_TtOut Remove="@(_TtOut)" />
      <_TtImport Remove="@(_TtImport)" />
      <_TtArg Remove="@(_TtArg)" />
      <_TtItem Remove="@(_TtItem)" />
{chr(10).join(args + items + outs)}
      <_TtOut Include="@(_DebugSymbolsIntermediatePath)" TtParam="DebugSymbols" />
      <!-- MSBuild puts the newest file the project imports first: which one that is depends on timestamps, so the task leaves it out -->
      <_TtImport Include="$(MSBuildAllProjects)" TtAllProjects="true" />
      <_TtImport Include="$(MSBuildProjectFullPath);$(ProjectAssetsFile);$(NuGetLockFilePath)" />
      <_TtImport Include="$(MSBuildProjectDirectory)/packages.lock.json" />
      <!-- MSBuildAllProjects may name only the newest NuGet import: both generated files, always -->
      <_TtImport Include="$(MSBuildProjectExtensionsPath)$(MSBuildProjectFile).nuget.g.props;$(MSBuildProjectExtensionsPath)$(MSBuildProjectFile).nuget.g.targets" />
      <_TtImport Include="$(CSharpCoreTargetsPath);$(RoslynTargetsPath)/bincore/csc.dll;$(RoslynTargetsPath)/bincore/Microsoft.CodeAnalysis.dll;$(RoslynTargetsPath)/bincore/Microsoft.CodeAnalysis.CSharp.dll" />
    </ItemGroup>
    <ItemGroup Condition="'$(_TtDncTracked)' != ''">
{write_items(params)}
    </ItemGroup>
    <TtCompileCache.Protect ProjectDirectory="$(MSBuildProjectDirectory)" Tracked="$(_TtDncTracked)" Top="$(_TtDncTop)" Outputs="@(_TtWrite)"
        Condition="'$(_TtDncTracked)' != '' and '$(_TtOn)' == 'true'" />
    <TtCompileCache.Restore Node="$(_TtNode)" ProjectDirectory="$(MSBuildProjectDirectory)" RepoRoot="$(_TtDncRoot)"
        Local="$(_TtDncLocal)" State="$(_TtDncState)" Replace="$(_TtDncReplace)" Remote="$(_TtDncRemote)" SasFile="$(_TtDncSasFile)" JobDir="$(_TtDncJobDir)"
        Uncached="$(_TtWhy)" NoStore="$(_TtNoStore)" Hook="$(_TtDncHook);$(_TtDncCompile)" NuGetRoot="$(NuGetPackageRoot)" DotnetRoot="$(_TtDncDotnet)"
        KeepPaths="{"$([MSBuild]::ValueOrDefault('$(TtPathMap)', '').Equals('false', StringComparison.OrdinalIgnoreCase))" if maps else "true"}" MapOnly="$(_TtDncMapOnly)" DigestDir="$(_TtDncDigests)"
        NativeLibrary="$(_TtDncNative)"
        SdkTask="{roslyn}/Microsoft.Build.Tasks.CodeAnalysis.dll"
        Flavor="$(_TtDncCode)|$(NETCoreSdkVersion)|$(MSBuildVersion)|$(Configuration)|$(Platform)|$(TargetFramework)|$(RuntimeIdentifier)|$(Language)|$(CSharpCoreTargetsPath)|$(RoslynTargetsPath)|$(CscToolPath)|$(CscToolExe)|$(DOTNET_HOST_PATH)"
        Args="@(_TtArg)" Items="@(_TtItem)" Imports="@(_TtImport)" Outputs="@(_TtOut)" Condition="'$(_TtOn)' == 'true'">
      <Output TaskParameter="Key" PropertyName="_TtKey" />
      <Output TaskParameter="PortableKey" PropertyName="_TtAnyKey" />
      <Output TaskParameter="PathMap" PropertyName="_TtPathMap" />
      <Output TaskParameter="Hit" PropertyName="_TtHit" />
      <Output TaskParameter="Fingerprint" PropertyName="_TtFp" />
      <Output TaskParameter="Ran" PropertyName="_TtRan" />
    </TtCompileCache.Restore>"""
    save = """    <!-- tt-cache: Csc succeeded: its pure outputs are snapshotted for the cache, before anything else can touch them -->
    <TtCompileCache.Save Node="$(_TtNode)" ProjectDirectory="$(MSBuildProjectDirectory)" Local="$(_TtDncLocal)"
        State="$(_TtDncState)" Spool="$(_TtDncSpool)" Key="$(_TtKey)" PortableKey="$(_TtAnyKey)" Outputs="@(_TtOut)" Fingerprint="$(_TtFp)" Args="@(_TtArg)"
        Items="@(_TtItem)" NativeLibrary="$(_TtDncNative)" Condition="'$(_TtOn)' == 'true' and '$(_TtHit)' != 'true'" />"""
    steps = []
    for e in kids:
        if e.tag == "Csc":
            steps.append(lookup)
            cond = e.get("Condition")
            e.set("Condition", f"({cond}) and '$(_TtHit)' != 'true'" if cond else "'$(_TtHit)' != 'true'")
            if maps:
                e.set("PathMap", "$(_TtPathMap)")                  # the project's own, or the one that hides where the checkout is
            steps.append("    " + ET.tostring(e, encoding="unicode").strip())
            steps.append(save)
        else:
            steps.append("    " + ET.tostring(e, encoding="unicode").strip())
    head = " ".join(f"{k}={quoteattr(v)}" for k, v in attrs.items())
    return f"""<Project>
  <!-- generated by tt-cache (tt-gen/dncache.py): CoreCompile of {xml_text(str(core_targets))} with tt-cache's compile cache.  Do not edit -->
  <PropertyGroup>
    <_TtCoreCompile>true</_TtCoreCompile>
  </PropertyGroup>
  <Target {head}>
{chr(10).join(steps)}
  </Target>

  <!-- MSBuild skipped CoreCompile (up to date: it evaluates the target's properties but runs no task): counted for the summary -->
  <Target Name="_TtCompileUpToDate" AfterTargets="CoreCompile" Condition="'$(_TtInside)' == 'true' and '$(_TtOn)' == 'true' and '$(_TtRan)' != 'true'">
    <TtCompileCache.Restore Node="$(_TtNode)" ProjectDirectory="$(MSBuildProjectDirectory)" RepoRoot="$(_TtDncRoot)"
        Local="$(_TtDncLocal)" State="$(_TtDncState)" UpToDate="true" />
  </Target>
</Project>
"""


# what any CoreCompile (F#, VB, a project's own) writes, for the check in front of one that is not tt-cache's copy
WRITES = """    <ItemGroup>
      <_TtWrite Remove="@(_TtWrite)" />
      <_TtWrite Include="@(IntermediateAssembly)" TtParam="OutputAssembly" />
      <_TtWrite Include="@(IntermediateRefAssembly)" TtParam="OutputRefAssembly" />
      <_TtWrite Include="$(PdbFile);@(_DebugSymbolsIntermediatePath)" TtParam="PdbFile" />
      <_TtWrite Include="@(DocFileItem);$(DocumentationFile)" TtParam="DocumentationFile" />
      <_TtWrite Include="$(ErrorLog)" TtParam="ErrorLog" />
      <_TtWrite Include="$(CompilerGeneratedFilesOutputPath)" TtParam="GeneratedFilesOutputPath" Condition="'$(EmitCompilerGeneratedFiles)' == 'true'" />
      <_TtWrite Include="$(CompilerResponseFile)" TtParam="ResponseFiles" Condition="'$(Language)' != 'F#'" />
    </ItemGroup>"""


def msb_text(s: str) -> str:
    """a literal in an MSBuild file: neither XML nor MSBuild syntax"""
    return xml_text(re.sub(r"[%$@;*?()']", lambda m: f"%{ord(m.group()):02X}", s))


def render_plain(core: Path | None, state: Path, tracked: Path | None, top: str) -> tuple[str, str]:
    """(hook, CoreCompile copy) for a build without tt-cache's MSBuild task: nothing is cached, the git-tracked files are still protected.
    The check is `dncache.py guard`, so it follows symlinks exactly as the task does.  It runs right before Csc in a copy of the SDK's
    CoreCompile, so MSBuild's own up-to-date check decides whether there is anything to check.  The copy says that it is the one that
    runs through a target it depends on (those run before BeforeTargets ones); any other CoreCompile is checked in front of it, because
    only it knows when it compiles.  tracked None: git failed, every compile is refused.  core None: no copy ("")"""
    on = xml_text(GUARD)
    if tracked is None:
        check = f"""    <Error Condition="{on}" Code="TT1001" Text="tt-cache cannot list the files git tracks, so it cannot tell whether the compiler would overwrite one: not compiled" />"""
    else:
        cmd = shlex.join([sys.executable, "-I", "-B", str(Path(__file__).resolve()), "guard", "--tracked", str(tracked), "--top", top, "--list"])
        check = f"""    <ItemGroup>
      <_TtWrite Include="$(MSBuildProjectDirectory)" TtParam="ProjectDirectory" />
    </ItemGroup>
    <PropertyGroup>
      <_TtWriteList>{msb_text(str(state))}/writes.$([System.Guid]::NewGuid())</_TtWriteList>
      <_TtRefusal></_TtRefusal>
      <_TtRefused></_TtRefused>
    </PropertyGroup>
    <WriteLinesToFile File="$(_TtWriteList)" Lines="@(_TtWrite->'%(TtParam)|%(FullPath)')" Overwrite="true" Condition="{on}" />
    <Exec Condition="{on}" Command="{msb_text(cmd)} &quot;$TT_CACHE_WRITE_LIST&quot;" EnvironmentVariables="TT_CACHE_WRITE_LIST=$(_TtWriteList)" EchoOff="true" ConsoleToMSBuild="true"
          IgnoreExitCode="true" IgnoreStandardErrorWarningFormat="true" StandardOutputImportance="low" StandardErrorImportance="low">
      <Output TaskParameter="ConsoleOutput" PropertyName="_TtRefusal" />
      <Output TaskParameter="ExitCode" PropertyName="_TtRefused" />
    </Exec>
    <PropertyGroup Condition="'$(_TtRefused)' != '0' and '$(_TtRefusal)' == ''">
      <_TtRefusal>tt-cache cannot check whether the compiler would overwrite a file git tracks (exit $(_TtRefused)): not compiled</_TtRefusal>
    </PropertyGroup>
    <Error Code="TT1001" Text="$(_TtRefusal)" Condition="'$(_TtRefused)' != '0' and {on}" />"""
    hook = f"""<Project>
  <!-- generated by tt-cache (tt-gen/dncache.py): do not edit -->
  <Target Name="_TtProtectTracked" BeforeTargets="CoreCompile" Condition="'$(_TtPlainCopy)' != 'true' and {on}">
{WRITES}
{check}
  </Target>
</Project>
"""
    if core is None:
        return hook, ""
    attrs, kids = core_compile(core)
    attrs["DependsOnTargets"] = f"{attrs.get('DependsOnTargets', '')};_TtPlainCopy".lstrip(";")
    head = " ".join(f"{k}={quoteattr(v)}" for k, v in attrs.items())
    steps = []
    for e in kids:
        if e.tag == "Csc":
            steps.append(f"    <ItemGroup>\n{write_items(csc_params(core))}\n    </ItemGroup>\n" + check)
        steps.append("    " + ET.tostring(e, encoding="unicode").strip())
    return hook, f"""<Project>
  <!-- generated by tt-cache (tt-gen/dncache.py): CoreCompile of {xml_text(str(core))} with a check in front of Csc.  Do not edit -->
  <Target Name="_TtPlainCopy">
    <PropertyGroup>
      <_TtPlainCopy>true</_TtPlainCopy>
    </PropertyGroup>
  </Target>
  <Target {head}>
{chr(10).join(steps)}
  </Target>
</Project>
"""


class Unverifiable(Exception):
    """tt-cache cannot tell what the compiler would write: the project is not compiled.  The message says why and what to do"""


OUTSIDE_MAX = 20_000                                  # directory entries outside the checkout per generated-output path


def guard(lst: Path, tracked: Path, top: str) -> str | None:
    """why this compile must not run: the first of its outputs (`<Csc parameter>|<path>` lines) that is git-tracked, also through
    symlinks and when a response file names it.  The same decision as the MSBuild task's (TtCompileCache.cs Protect)"""
    files = set(os.fsdecode(tracked.read_bytes()).split("\0")) - {""}
    lines = [ln.partition("|")[::2] for ln in lst.read_text("utf-8-sig", "surrogateescape").splitlines()]
    base = next((v for p, v in lines if p == "ProjectDirectory"), None) or os.getcwd()
    writes, assembly = [], None                         # (what names it, a directory of generated files?, path)
    for param, value in lines:
        if param == "ErrorLog":                          # <file>[,version=...]
            value = re.split("[,;]", value)[0]
        if not value.strip() or param in ("ProjectDirectory", "ResponseFiles"):
            continue
        path = os.path.normpath(os.path.join(base, value.strip()))
        if param == "OutputAssembly":
            assembly = path
        writes.append((f"Csc {param}", param == "GeneratedFilesOutputPath", path))
    tell = "tt-cache cannot tell whether the compiler would overwrite a file git tracks"
    try:
        writes += response_writes([v for p, v in lines if p == "ResponseFiles" and v.strip()], base, assembly)
    except Unverifiable as e:
        return f"{tell}: {e} tt-cache did not compile this project."
    for what, generated, path in writes:
        real = os.path.realpath(path)
        try:
            hit = _generated(files, path, real, top) if generated else path if path in files else real if real in files else None
        except Unverifiable as e:
            return f"{tell} ({what}, {path}): {e} tt-cache did not compile this project."
        if hit is not None:
            return (f"tt-cache: the compiler would overwrite {hit}, which git tracks ({what}). tt-cache did not compile this project and left the file "
                    "unchanged. Either write it to an ignored path, such as obj/, or stop tracking it (git rm --cached, and ignore it). To update "
                    "the committed file on purpose, run a plain `dotnet build` with the same configuration.")
    return None


def _blank(c: str) -> bool:
    """char.IsWhiteSpace"""
    return c.isspace() and not "\x1c" <= c <= "\x1f"


def _response_args(line: str) -> list[str]:
    """one line of a response file as the compiler splits it (Roslyn's SplitCommandLineIntoArguments): quotes group and stay in the
    argument unless they surround all of it, \\" is a literal quote, # starts a comment only where an argument could start"""
    out, i, n = [], 0, len(line)
    while True:
        while i < n and _blank(line[i]):
            i += 1
        if i == n or line[i] == "#":
            return out
        arg, quotes = "", 0
        while i < n and (quotes % 2 or not _blank(line[i])):
            c = line[i]
            if c == "\\":
                j = i
                while i < n and line[i] == "\\":
                    i += 1
                arg += line[j:i]
                if i < n and line[i] == '"':
                    quotes += (i - j) % 2 == 0
                    arg += '"'
                    i += 1
                continue
            quotes += c == '"'
            if not ("\x01" <= c <= "\x1f" or c == "|"):     # the compiler drops these
                arg += c
            i += 1
        if quotes == 2 and len(arg) > 1 and arg[0] == arg[-1] == '"':
            arg = arg[1:-1]
        if arg:
            out.append(arg)


def _unquote(s: str, where: str) -> str:
    """a path in a response file without its quotes"""
    if '\\"' in s:                                       # the compiler's rules for these differ per option
        raise Unverifiable(f"{where} has a backslash in front of a quote. Write that path without one.")
    return s.replace('"', "")


def _change_ext(path: str, ext: str) -> str:
    d, name = os.path.split(path)
    return os.path.join(d, (name.rpartition(".")[0] if "." in name else name) + ext)


def response_writes(responses: list[str], base: str, assembly: str | None) -> list[tuple[str, bool, str]]:
    """the files that the options in these response files, and in the ones nested in them (@file), make the C# or VB compiler write.
    Options are applied after MSBuild's own and the last one wins; every one counts here, so an overridden one can refuse too.  All
    paths, nested response files too, are relative to the project directory.  A file that is not there is the compiler's to report
    (CS2011: it writes nothing)"""
    writes, done, asm = [], set(), [assembly] if assembly else []
    debug = docs = None

    def read(name: str, inside: tuple):
        path = os.path.normpath(os.path.join(base, name.rstrip()))
        if path in inside:
            raise Unverifiable(f"the compiler response file {path} includes itself, through {inside[-1]}. Remove that @ line.")
        if path in done:
            return
        done.add(path)
        try:
            data = Path(path).read_bytes()
        except (FileNotFoundError, NotADirectoryError):
            return
        except OSError as e:
            raise Unverifiable(f"the compiler response file {path} cannot be read ({e.strerror}).") from None
        # (a UTF-32 mark starts with the UTF-16 one)
        enc = "utf-32" if data[:4] in (b"\xff\xfe\0\0", b"\0\0\xfe\xff") else "utf-16" if data[:2] in (b"\xff\xfe", b"\xfe\xff") else "utf-8-sig"
        for line in re.split("\r\n|\r|\n", data.decode(enc, "replace")):
            for arg in _response_args(line):
                if arg[0] == "@":
                    read(_unquote(arg[1:], f"an @file in {path}"), (*inside, path))
                elif arg[0] in "/-":
                    option(arg, path)

    def option(arg: str, rsp: str):
        nonlocal debug, docs
        name, colon, value = arg[1:].partition(":")
        name = name.lower()
        what = f"/{name} in {rsp}"
        if name.startswith("debug"):
            debug = what
        if name not in ("out", "pdb", "doc", "doc+", "refout", "errorlog", "generatedfilesout", "touchedfiles"):
            return
        value = _unquote(value, what)
        if name == "errorlog":                           # <file>[,version=...], quoted as a whole or not
            value = next((v for v in re.split("[,;]", value) if v), "")
        if name in ("doc", "doc+") and not value.strip():
            docs = what                                  # VB: next to the assembly
        if not value.strip():
            return
        path = os.path.normpath(os.path.join(base, value))
        # the compiler drops blanks at the end of a path, and dots at the end of some
        paths = list(dict.fromkeys([path, path.rstrip(), path.rstrip(" .")]))
        if name == "out":
            # VB adds the extension of the target
            paths += [p + e for p in paths for e in (".dll", ".exe", ".netmodule", ".winmdobj")]
            asm.extend(paths)
            debug = debug or what
        elif name == "pdb":
            paths = [_change_ext(p, ".pdb") for p in paths]         # whatever extension it names
        elif name == "touchedfiles":
            paths = [p + e for p in paths for e in (".read", ".write", "/.read", "/.write")]
        writes.extend((what, name == "generatedfilesout", p) for p in paths)

    for r in responses:
        read(r, ())
    for what, ext in ((debug, ".pdb"), (docs, ".xml")):   # named after the assembly
        if what:
            writes.extend((what, False, _change_ext(p, ext)) for p in asm)
    return writes


def _generated(files: set[str], path: str, real: str, top: str) -> str | None:
    """the first tracked file among the generated sources, <path>/<generator assembly>/<generator type>/<file>.  Links below <path> are
    followed, also out of the checkout and back: each real directory once per depth.  Outside the checkout at most OUTSIDE_MAX entries"""
    top = top.rstrip("/")

    def below(d: str, depth: int) -> str | None:
        root = d.rstrip("/") + "/"
        if not root.startswith(top + "/") and not top.startswith(root):
            return None                                  # every tracked file is in the checkout
        return min((f for f in files if f.startswith(root) and f.count("/", len(root)) + depth >= 2), default=None)
    if (hit := below(path, 0)) is not None:
        return hit
    seen: dict[str, int] = {}
    todo = [(real, 0, True)]
    read = 0
    while todo:
        d, depth, link = todo.pop()
        if seen.get(d, -1) >= depth:
            continue
        seen[d] = depth
        if link and (hit := below(d, depth)) is not None:
            return hit
        outside = d != top and not d.startswith(top + "/")
        try:
            with os.scandir(d) as entries:
                for e in entries:
                    if outside and (read := read + 1) > OUTSIDE_MAX:
                        raise Unverifiable(f"it leads to {d}, outside the checkout, and there are more than {OUTSIDE_MAX} entries to check. Write "
                                           "the generated files to an ignored directory in the checkout, such as obj/.")
                    if e.is_symlink():
                        to = os.path.realpath(e.path)
                        if depth >= 2 and to in files:
                            return to
                        todo.append((to, min(depth + 1, 2), True))
                    elif e.is_dir(follow_symlinks=False) and e.name != ".git":
                        todo.append((e.path, min(depth + 1, 2), False))
        except (FileNotFoundError, NotADirectoryError):
            continue
        except OSError as e:
            # a link to itself, or a directory this user cannot enter: the compiler cannot write there either
            if os.path.isdir(d + "/."):
                raise Unverifiable(f"{d} cannot be read ({e.strerror}).") from None
    return None


def render_hook(core_targets: Path, dll: Path, props: dict[str, str]) -> str:
    """the file the build imports as AfterMicrosoftNETSdkTargets, after everything the project imports.  It defines no CoreCompile:
    it only reports, with the reason, every project that does not compile with tt-cache's copy"""
    p = "\n".join(f"    <{k}>{v}</{k}>" for k, v in props.items())
    core = xml_text(str(core_targets))
    restore = ('<TtCompileCache.Restore Node="$(MSBuildProjectFullPath)|$(TargetFramework)|$(RuntimeIdentifier)" '
               'ProjectDirectory="$(MSBuildProjectDirectory)" RepoRoot="$(_TtDncRoot)" Local="$(_TtDncLocal)" State="$(_TtDncState)" '
               'Uncached="$(_TtWhy)" />')
    other_core = f"'$(CSharpCoreTargetsPath)' == '' or '$([System.IO.Path]::GetFullPath($(CSharpCoreTargetsPath)))' != '{core}'"
    return f"""<Project>
  <!-- generated by tt-cache (tt-gen/dncache.py) for {core}: do not edit -->
  <PropertyGroup>
{p}
    <!-- tt-cache's hook files name this agent's cache dirs: left out of the key -->
    <_TtDncHook>$(_TtDncHook);$(MSBuildThisFileFullPath)</_TtDncHook>
  </PropertyGroup>
  <UsingTask TaskName="TtCompileCache.Restore" AssemblyFile={quoteattr(str(dll))} />
  <UsingTask TaskName="TtCompileCache.Save" AssemblyFile={quoteattr(str(dll))} />
  <UsingTask TaskName="TtCompileCache.Protect" AssemblyFile={quoteattr(str(dll))} />

  <!-- local runs: the compiler never writes a git-tracked file.  tt-cache's CoreCompile checks that itself, right before Csc -->
  <Target Name="_TtProtectTracked" BeforeTargets="CoreCompile" Condition="'$(_TtDncTracked)' != '' and {xml_text(GUARD)}">
{WRITES}
    <TtCompileCache.Protect ProjectDirectory="$(MSBuildProjectDirectory)" Tracked="$(_TtDncTracked)" Top="$(_TtDncTop)" Own="$(_TtDncCompile)" Outputs="@(_TtWrite)" />
  </Target>

  <!-- coverlet leaves out an assembly whose sources it cannot find: its targets write a file that says where a mapped path really is
       (ReferencedPathMaps, from the SourceRoot items).  This adds the folder that tt-cache's PathMap calls /_/ -->
  <Target Name="_TtCoverletSources" BeforeTargets="ReferencedPathMaps" Condition="'$(_TtDncOff)' == '' or '$(_TtDncMapOnly)' == 'true'">
    <ItemGroup>
      <_mapping Include="$(MSBuildProjectFullPath)|$(_TtDncRoot)=/_/" />
    </ItemGroup>
  </Target>

  <Target Name="_TtCompileNotCached" BeforeTargets="CoreCompile" Condition="'$(_TtCoreCompile)' != 'true' and {xml_text(GUARD)}">
    <PropertyGroup>
      <_TtWhy>the SDK's CoreCompile cannot be established (a .user file, ImportBefore, CSharpTargetsPath or CSharpDesignTimeTargetsPath can redefine it)</_TtWhy>
      <_TtWhy Condition="'$(_TtDncBefore)' != 'true'">the project sets CustomBeforeMicrosoftCommonTargets: its CoreCompile is left alone</_TtWhy>
      <_TtWhy Condition="{other_core}">compiler from $(CSharpCoreTargetsPath), not the SDK's</_TtWhy>
      <_TtWhy Condition="'$(TtCompileCache)' == 'false'">TtCompileCache=false</_TtWhy>
      <_TtWhy Condition="'$(Language)' != 'C#'">language $(Language)</_TtWhy>
    </PropertyGroup>
    {restore}
  </Target>

  <!-- a CoreCompile declared after the SDK's (by the project or anything it imports) replaced tt-cache's copy of it: it ran as is -->
  <Target Name="_TtCompileReplaced" AfterTargets="CoreCompile" Condition="'$(_TtCoreCompile)' == 'true' and '$(_TtInside)' != 'true' and {xml_text(GUARD)}">
    <PropertyGroup>
      <_TtWhy>CoreCompile is not the SDK's (redefined by the project or an import)</_TtWhy>
    </PropertyGroup>
    {restore}
  </Target>
</Project>
"""


DEFAULT_BEFORE = r"$(MSBuildExtensionsPath)\v$(MSBuildToolsVersion)\Custom.Before.Microsoft.Common.targets"


def sdk_core_condition(core_targets: Path) -> str:
    """a C# project whose CoreCompile is certain to be this SDK's where CustomBeforeMicrosoftCommonTargets is imported"""
    core, sdk = xml_text(str(core_targets)), xml_text(str(core_targets.parent.parent))
    # what MSBuild can import between the SDK's CoreCompile and that file: if any of it is there, the SDK's target is not certain
    wild = r"$(%s)\$(MSBuildToolsVersion)\Microsoft.Common.targets\ImportBefore"
    full = "$([System.IO.Path]::GetFullPath($(%s)))"
    return (f"'$(Language)' == 'C#' and '$(CSharpCoreTargetsPath)' != '' and '{full % 'CSharpCoreTargetsPath'}' == '{core}' and "
            f"'$(CSharpTargetsPath)' != '' and '{full % 'CSharpTargetsPath'}' == '{sdk}/Microsoft.CSharp.CurrentVersion.targets' and "
            "!Exists('$(CSharpDesignTimeTargetsPath)') and !Exists('$(MSBuildProjectFullPath).user') and "
            f"!Exists('{wild % 'MSBuildUserExtensionsPath'}') and !Exists('{wild % 'MSBuildExtensionsPath'}')")


def render_before(core_targets: Path, hook: str, compile_file: Path, inherited: str) -> str:
    """the file the build imports as CustomBeforeMicrosoftCommonTargets: the first hook point after the SDK's CoreCompile
    (Microsoft.CSharp.Core.targets), before anything of the repo, its packages or the CI that could define another one.  MSBuild uses
    the last definition, so tt-cache's copy (render_compile) replaces the SDK's and nothing else.  It is imported only for a C# project
    whose CoreCompile is certain to be the SDK's here; `inherited`, a value the CI environment exports, is imported after it"""
    own = xml_text(inherited) or DEFAULT_BEFORE
    return hook.replace("  <UsingTask", f"""  <PropertyGroup>
    <_TtDncBefore>true</_TtDncBefore>
    <!-- as without tt-cache: the CI environment's value, or the SDK's default -->
    <CustomBeforeMicrosoftCommonTargets>{own}</CustomBeforeMicrosoftCommonTargets>
  </PropertyGroup>
  <Import Project={quoteattr(str(compile_file))}
          Condition="'$(TtCompileCache)' != 'false' and {sdk_core_condition(core_targets)}" />
  <Import Project="$(CustomBeforeMicrosoftCommonTargets)" Condition="Exists('$(CustomBeforeMicrosoftCommonTargets)')" />
  <UsingTask""", 1)


def write_atomic(out: Path, text: str):
    fd, tmp = tempfile.mkstemp(dir=out.parent, suffix=".tmp")
    with os.fdopen(fd, "w") as f:
        f.write(text)
    os.replace(tmp, out)


# tt-cache's hook files are rewritten for every run, and MSBuildAllProjects - an input of CoreCompile - names the newest file a project
# imports: with their real mtime they would make every project out of date in every run.  They say nothing about the compile, so in
# developer mode they are older than anything a build could have produced.
OLD = 946684800                                                                      # 2000-01-01


def owned_list(gen: Path, state: Path) -> str:
    """developer mode: the files the user owns (git-tracked, or untracked and not ignored), NUL-separated, for the Restore task: it may
    replace an earlier build's compiler output, never one of these.  "" when git cannot tell: then nothing is replaced"""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    try:
        r = subprocess.run(["git", "-C", str(gen.parent), "ls-files", "-z", "-c", "-o", "--exclude-standard"], capture_output=True,
                           timeout=60, env=env)
    except (OSError, subprocess.TimeoutExpired):
        return ""
    if r.returncode != 0:
        return ""
    out = state / "owned"
    out.write_bytes(r.stdout)
    return str(out)


def tracked_files(gen: Path) -> tuple[str, list[str]] | None:
    """(the git checkout, absolute paths of the files git tracks in it: the whole repository, submodules included); None when git fails"""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    try:
        top = subprocess.run(["git", "-C", str(gen.parent), "rev-parse", "--show-toplevel"], capture_output=True, timeout=60, env=env)
        if top.returncode != 0:
            return None
        root = os.fsdecode(top.stdout).removesuffix("\n")
        r = subprocess.run(["git", "-C", root, "ls-files", "-z", "-c", "--recurse-submodules"], capture_output=True, timeout=60, env=env)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return (root, [f"{root}/{f}" for f in os.fsdecode(r.stdout).split("\0") if f]) if r.returncode == 0 else None


def write_tracked(state: Path, files: list[str]) -> Path:
    """the list as the checks read it: NUL-separated"""
    data = os.fsencode("\0".join(files))
    out = state / f"tracked.{hashlib.sha256(data).hexdigest()[:12]}"
    out.write_bytes(data)
    return out


def protects(gen: Path) -> bool:
    """a local `tt-cache run` (decided by gen.py taint): the compiler must not write a git-tracked file.  CI's checkout is disposable"""
    return (gen / LOCAL / "state" / "protect-tracked").is_file()


def plain_guard(gen: Path, cwd: str) -> str:
    """the hook when tt-cache's task is not available: no cache, the tracked files are still protected"""
    state = gen.resolve() / LOCAL / "state" / "dncache"
    state.mkdir(parents=True, exist_ok=True)
    for f in state.glob("writes.*"):                      # of an interrupted build
        f.unlink(missing_ok=True)
    git = tracked_files(gen)
    top, lst = (git[0], write_tracked(state, git[1])) if git else ("", None)
    sdk = sdk_dir(cwd)
    core = sdk / "Roslyn" / "Microsoft.CSharp.Core.targets" if sdk else None
    try:
        text, copy = render_plain(core, state, lst, top)
    except (OSError, ValueError, ET.ParseError):          # an SDK whose CoreCompile tt-cache does not understand: checked in front of it
        text, copy = render_plain(None, state, lst, top)
    out = write_hashed(state, "protect-tracked", text)
    load = ""
    if copy:
        compile_file = write_hashed(state, "protect-tracked.corecompile", copy)
        os.utime(compile_file, (OLD, OLD))
        load = f'\n  <Import Project={quoteattr(str(compile_file))} Condition="{sdk_core_condition(core)}" />'
    own = xml_text(os.environ.get("CustomBeforeMicrosoftCommonTargets", "") or DEFAULT_BEFORE)
    before = out.with_suffix(".before.targets")          # the step exports both names; this one passes the CI's own file on
    write_atomic(before, f"""<Project>
  <PropertyGroup>
    <CustomBeforeMicrosoftCommonTargets>{own}</CustomBeforeMicrosoftCommonTargets>
  </PropertyGroup>{load}
  <Import Project="$(CustomBeforeMicrosoftCommonTargets)" Condition="Exists('$(CustomBeforeMicrosoftCommonTargets)')" />
</Project>
""")
    for f in (out, before):
        os.utime(f, (OLD, OLD))
    return str(out)


def is_dev(gen: Path, slug: str) -> bool:
    """this build keeps the existing bin/ and obj/ (decided by `tt-cache run`: gen.py dev_builds)"""
    try:
        return slug in json.loads((gen / LOCAL / "state" / "dev.json").read_text())
    except (OSError, ValueError, TypeError):
        return False


def write_hashed(state: Path, stem: str, text: str) -> Path:
    out = state / f"{stem}.{hashlib.sha256(text.encode()).hexdigest()[:12]}.targets"
    write_atomic(out, text)
    return out


def prepare(gen: Path, slug: str, cwd: str, cache: bool = True, project_cache: bool = False) -> str:
    protect = protects(gen)
    off = "compile_cache = false" if not cache else \
        "TT_CACHE_OFF / TT_CACHE_DNCACHE=0" if os.environ.get("TT_CACHE_OFF") == "1" or os.environ.get("TT_CACHE_DNCACHE", "1") == "0" else ""
    # TT_CACHE_OFF=1 (tt-cache verify's rebuild) must give the bytes of a cached run: same PathMap, no lookup and no save
    map_only = cache and os.environ.get("TT_CACHE_OFF") == "1" and os.environ.get("TT_CACHE_DNCACHE", "1") != "0"
    if off:
        say(f"off ({off})")
        if not protect and not map_only:
            return ""
    if not sys.platform.startswith("linux"):
        say("Linux only: off")
        return ""
    sdk = sdk_dir(cwd)
    if sdk is None:
        say("SDK not found: off")
        return ""
    core = sdk / "Roslyn" / "Microsoft.CSharp.Core.targets"
    try:
        params = csc_params(core)
        compile_text = render_compile(params, core)
    except (OSError, ValueError, ET.ParseError) as e:
        say(f"cannot read {core} ({e}): off")
        return ""
    dll = task_dll(sdk)
    if dll is None:
        return ""
    gen = gen.resolve()
    state = gen / LOCAL / "state" / "dncache"
    state.mkdir(parents=True, exist_ok=True)
    dll = run_copy(dll, state)
    if dll is None:
        say("could not copy the MSBuild task: cache off")
        return ""
    native = None
    try:
        lib = None if off else native_lib()
        if lib:
            native = run_copy(lib[0], state, lib[1])
            if native is None:
                say(f"native code not used ({lib[0]} changed after it was checked)")
    except Exception as e:                                # noqa: BLE001 - the cache works without it
        say(f"native code not used ({type(e).__name__}: {e})")
    why = task_uncached(gen, slug)
    dev = is_dev(gen, slug)
    if off:
        pass
    elif dev:
        say("developer mode: asked only where MSBuild would compile; local saves only, no uploads")
    elif why:
        say(f"local saves only, no uploads: {slug}#build runs uncached ({why})")
    # the cache code itself is part of every key: a change to what the template hashes must never meet an older entry
    code = hashlib.sha256(Path(__file__).resolve().read_bytes() + b"".join(s.read_bytes() for s in SOURCES)
                          + native_source().encode()).hexdigest()[:16]
    props = {"_TtDncCode": code, "_TtDncRoot": str(gen.parent) + "/", "_TtDncLocal": os.environ.get("TT_CACHE_DNCACHE_DIR") or str(gen / ".dncache"),
             "_TtDncReplace": owned_list(gen, state) if dev else "",
             "_TtDncState": "" if off else str(state), "_TtDncSpool": "" if why or dev else str(state / "spool"),
             "_TtDncRemote": os.environ.get("TT_CACHE_DNCACHE_REMOTE", ""), "_TtDncSasFile": os.environ.get("TT_CACHE_DNCACHE_SAS_FILE", ""),
             "_TtDncJobDir": os.environ.get("TT_CACHE_DNCACHE_JOB_DIR", ""), "_TtDncDigests": str(state / "digests"),
             "_TtDncDotnet": str(sdk.parent.parent), "_TtDncMapOnly": "true" if map_only else "false",
             "_TtDncNative": str(native or "")}
    if project_cache:
        # Worker and graph processes share one invocation, even when prepare reuses a state directory.
        props["_TtDncDigests"] = str(state / "digests" / os.urandom(16).hex())
    if not props["_TtDncSasFile"]:
        props["_TtDncRemote"] = ""
    # names the SDK's path, so it is left out of the key: what it does is _TtDncCode and the SDK's own targets file, which are in it
    compile_file = write_hashed(state, "compile-cache.corecompile", compile_text)
    props["_TtDncCompile"] = str(compile_file)
    if protect:
        git = tracked_files(gen)
        if git is None:
            return plain_guard(gen, cwd)                  # it refuses: git cannot tell
        props.update(_TtDncTracked=str(write_tracked(state, git[1])), _TtDncTop=git[0])
    props["_TtDncOff"] = off                              # also when empty: nothing from the environment may set it
    props = {k: xml_text(v) for k, v in props.items()}
    hook = render_hook(core, dll, props)
    if project_cache and not (off or dev or why) and sdk.name.startswith("10."):
        try:
            plugin = task_dll(sdk, plugin=True)
            assembly = run_copy(plugin, state) if plugin else None
            if assembly:
                registration = f"""  <ItemGroup Condition="'$(TtProjectGraph)' == 'true' and '@(ProjectCachePlugin)' == ''">
    <ProjectCachePlugin Include="{xml_text(str(assembly))}" />
  </ItemGroup>
"""
                hook = hook.replace("</Project>", registration + "</Project>")
        except OSError as error:
            say(f"project cache unavailable: {error}")
    before = render_before(core, hook, compile_file, os.environ.get("CustomBeforeMicrosoftCommonTargets", ""))
    # <hook>.before.targets sits next to the printed <hook>.targets (the step derives its name): written first
    out = state / f"compile-cache.{hashlib.sha256((hook + before).encode()).hexdigest()[:12]}.targets"
    write_atomic(out.with_suffix(".before.targets"), before)
    write_atomic(out, hook)
    if dev or protect:
        for f in (compile_file, out, out.with_suffix(".before.targets")):
            os.utime(f, (OLD, OLD))
    if off:
        return str(out)
    say(f"on ({sdk.name}; local {'+ remote ' if props['_TtDncRemote'] else ''}entries{'; native code' if native else ''})")
    return str(out)


def stats(gen: Path) -> dict:
    """per-run counts from the events the MSBuild task appended (one file per build process)"""
    ev = gen / LOCAL / "state" / "dncache" / "events"
    nodes: dict[str, dict] = {}
    errors: list[str] = []
    for f in sorted(ev.glob("*.log")) if ev.is_dir() else []:
        try:
            lines = f.read_text("utf-8", "replace").splitlines()
        except OSError:
            continue
        for ln in lines:
            parts = ln.split("\t")
            if len(parts) < 2:
                continue
            node, status, detail = parts[0], parts[1], parts[2] if len(parts) > 2 else ""
            if node in ("flush", "native"):              # not a project build
                errors.append(f"{status} {detail}".strip())
                continue
            n = nodes.setdefault(node, {"status": None, "compiled": 0, "saved": 0})
            if status in ("hit", "miss", "uncached", "uptodate"):
                n["status"], n["detail"] = status, detail
            elif status in ("compiled", "compiled-after-hit"):
                n["compiled"] += 1
                if status == "compiled-after-hit":
                    errors.append(f"{node}: compiled after a hit")
            elif status == "saved":
                n["saved"] += 1
            elif status == "path-bound":
                n["bound"] = detail
            elif status in ("remote-error", "invalid", "save-error"):
                errors.append(f"{status} {detail}".strip())
    s = {"nodes": len(nodes), "hits": 0, "remote_hits": 0, "misses": 0, "uncached": 0, "uptodate": 0, "compiles": 0, "saved": 0, "reasons": {}, "path_bound": 0, "path_reasons": {},
         "errors": errors}
    for n in nodes.values():
        s["compiles"] += n["compiled"]
        s["saved"] += n["saved"]
        if n.get("bound"):
            s["path_bound"] += 1
            s["path_reasons"][n["bound"]] = s["path_reasons"].get(n["bound"], 0) + 1
        if n["status"] == "hit":
            s["hits"] += 1
            s["remote_hits"] += n.get("detail") == "remote"
        elif n["status"] == "miss":
            s["misses"] += 1
        elif n["status"] == "uptodate":
            s["uptodate"] += 1
        elif n["status"] == "uncached":
            s["uncached"] += 1
            r = re.sub(r"^cache error: (\w+).*", r"cache error \1", n.get("detail", ""))
            s["reasons"][r] = s["reasons"].get(r, 0) + 1
    spool = gen / LOCAL / "state" / "dncache" / "spool"
    s["queued"] = len(list(spool.iterdir())) if spool.is_dir() else 0
    return s


def entry_writer(state: Path):
    """(write(destination, key, {member: source file or None}, names) from the native library this run may use, or None; why it
    could not be loaded).  The same checked copy as the build's: nothing is built here"""
    try:
        lib = native_lib(build=False)
        copy = run_copy(lib[0], state, lib[1]) if lib else None
        if copy is None:
            return None, f"{lib[0]} changed after it was checked" if lib else ""
        dll = ctypes.CDLL(str(copy))
        if dll.ttdn_abi_version() != NATIVE_ABI:
            return None, "cannot load: another ABI"
        function = dll.ttdn_write_entry
        function.argtypes, function.restype = [ctypes.c_char_p, ctypes.c_size_t], ctypes.c_int32
    except Exception as e:                                # noqa: BLE001 - flush works without it
        return None, f"cannot load: {type(e).__name__}"

    def write(destination: Path, key: str, members: dict[str, Path | None], names: dict[str, str]) -> int:
        def blob(b: bytes) -> bytes:
            return struct.pack("<I", len(b)) + b
        request = [struct.pack("<II", NATIVE_ABI, 0o600),             # 0600: as mkstemp's
                   blob(os.fsencode(destination.absolute())), blob(key.encode()), struct.pack("<I", len(members))]
        for name, source in members.items():
            request += [blob(name.encode()), blob(os.fsencode(source.absolute()) if source else b""),
                        blob(names.get(name, "").encode() if source else b"")]
        request = b"".join(request)
        return function(request, len(request))                        # ctypes releases the GIL: entries are written in parallel

    return write, ""


def write_entry(dst: Path, key: str, members: dict[str, Path | None], names: dict[str, str]):
    """the managed writer: the entry format Entry.Read verifies (members `<i>-<param>`, manifest.json {key, files: {member:
    sha256|null}, names}), moved to <dst> by rename"""
    fd, tmp = tempfile.mkstemp(dir=dst.parent, prefix=f"{key}.", suffix=".tmp")
    try:
        digests = {}
        with os.fdopen(fd, "wb") as f, zipfile.ZipFile(f, "w") as z:
            for name, source in members.items():
                if source is None:
                    digests[name] = None
                    continue
                data = source.read_bytes()
                digests[name] = hashlib.sha256(data).hexdigest()
                zi = zipfile.ZipInfo(name, (1980, 1, 1, 0, 0, 0))
                zi.compress_type = zipfile.ZIP_DEFLATED
                z.writestr(zi, data, compresslevel=1)
            z.writestr(zipfile.ZipInfo("manifest.json", (1980, 1, 1, 0, 0, 0)),
                       json.dumps({"key": key, "files": digests,
                                   "names": {n: names[n] for n in digests if digests[n] is not None and n in names}},
                                  sort_keys=True))
        os.replace(tmp, dst)
        tmp = None
    finally:
        if tmp:
            os.unlink(tmp)


def flush(gen: Path) -> list[str]:
    """write this build's new local entries: the C# Save task only left a snapshot of each compile's outputs in
    state/dncache/pending/<key>/ (no hashing or compression on the build's critical path); here every entry is hashed, zipped and
    moved into the local dir by rename, in parallel: by the native library (ttdn_write_entry), else, or for what it does not do,
    here (write_entry).  A recompile repairs a corrupt local entry.  Never fails: a problem is a save-error in the stats."""
    from concurrent.futures import ThreadPoolExecutor
    state = gen / LOCAL / "state" / "dncache"
    pend = state / "pending"
    local = Path(os.environ.get("TT_CACHE_DNCACHE_DIR") or gen / ".dncache")
    if not pend.is_dir():
        return []
    events = state / "events"
    events.mkdir(parents=True, exist_ok=True)
    dirs = sorted(d for d in pend.iterdir() if d.is_dir() and not d.is_symlink() and (d / "manifest.json").is_file())
    native, why = entry_writer(state) if dirs else (None, "")
    left = [why] if why else []                              # what native code did not do (appended by the threads)

    def one(d: Path) -> str | None:
        try:
            m = json.loads((d / "manifest.json").read_text("utf-8"))
            key, files, node = m["key"], m["files"], m["node"]
            names = m.get("names") or {}
            if not (isinstance(key, str) and re.fullmatch(r"[0-9a-f]{64}", key) and key == d.name and isinstance(files, dict)
                    and isinstance(node, str) and not re.search(r"[\r\n\t]", node) and isinstance(m["spool"], bool)
                    and all(re.fullmatch(r"\d+-[A-Za-z_]+", n) and (v is True or v is None) for n, v in files.items())
                    and isinstance(names, dict) and all(isinstance(v, str) for v in names.values())):
                return f"save-error pending {d.name[:16]}: bad manifest"
            dst = local / key[:2] / f"{key}.zip"
            dst.parent.mkdir(parents=True, exist_ok=True)
            members = {name: None if files[name] is None else d / name for name in sorted(files)}
            wrote = "managed"
            if native:
                try:
                    status = native(dst, key, members, names)
                except Exception as e:                       # noqa: BLE001 - the managed writer does it
                    status = type(e).__name__
                if status == 0:
                    wrote = "native"
                else:
                    left.append(f"flush {key[:16]} status {status}: left to managed code")
            if wrote == "managed":
                write_entry(dst, key, members, names)
            if m["spool"]:
                (state / "spool").mkdir(exist_ok=True)
                (state / "spool" / key).write_text(node + "\n")
            with (events / "saved.log").open("a") as log:
                log.write(f"{node}\tsaved\t{key}\t{wrote}\n")
            return None
        except Exception as e:                           # noqa: BLE001 - a cache entry never fails the build
            return f"save-error {d.name[:16]} {type(e).__name__}"
        finally:
            shutil.rmtree(d, ignore_errors=True)

    with ThreadPoolExecutor(max_workers=max(1, min(8, os.cpu_count() or 1))) as ex:
        errs = [e for e in ex.map(one, dirs) if e]
    shutil.rmtree(pend, ignore_errors=True)
    notes = errs + [f"native-error {why}" for why in left]
    if notes:
        try:
            with open(events / "flush.log", "a") as f:
                f.writelines(f"flush\t{e.split(' ', 1)[0]}\t{e.split(' ', 1)[1]}\n" for e in notes)
        except OSError:
            pass
    return errs


def scan_entry(path: str) -> bool:
    """True only if every member of the entry passes the solution-output leak check of tt-gen/stage.py (every byte, archives opened)
    under the output's REAL file name (manifest `names`: a `generated.pem` is judged as a .pem), and the entry is exactly what the
    manifest lists.  Anything unexpected is False."""
    import io
    sys.path.insert(0, str(HERE))
    import stage
    with zipfile.ZipFile(path) as z:
        m = json.loads(z.read("manifest.json"))
        files, names = m["files"], m["names"]
        if not isinstance(files, dict) or not isinstance(names, dict):
            return False
        present = {n for n, v in files.items() if v is not None}
        if {i.filename for i in z.infolist()} != present | {"manifest.json"}:
            return False
        for member in sorted(present):
            name = names.get(member)
            if not isinstance(name, str) or not name or "/" in name or name in (".", ".."):
                return False
            if stage.leak(name, io.BytesIO(z.read(member))) is not None:
                return False
    return True


def scan(paths: list[str]) -> int:
    """the upload backstop: prints `ok<TAB><path>` for each entry that passed, then `done<TAB><count>`.  The uploader sends only
    entries listed as ok, and nothing at all unless the `done` line is there (a scanner that crashed or was cut short uploads
    nothing).  Exit 1 if any entry was refused."""
    bad = 0
    for p in paths:
        try:
            good = scan_entry(p)
        except Exception:                       # noqa: BLE001 - an entry that cannot be checked is not uploaded
            good = False
        if good:
            print(f"ok\t{p}")
        else:
            bad = 1
    print(f"done\t{len(paths)}")
    return bad


def main(argv: list[str]) -> int:
    if not argv:
        print(__doc__, file=sys.stderr)
        return 2
    cmd, rest = argv[0], argv[1:]
    opts = {}
    while rest and rest[0].startswith("--") and len(rest) > 1:
        opts[rest[0][2:]] = rest[1]
        rest = rest[2:]
    if cmd == "prepare":
        try:
            w = Path(opts.get("work", ""))
            slug = w.parent.parent.name if w.parent.name == "work" else ""
            mark(opts.get("gen"), f"{slug}#build: dncache prepare")
            hook = prepare(Path(opts["gen"]), slug, opts.get("cwd", "."), opts.get("cache") != "off", opts.get("project-cache") == "on")
        except Exception as e:                          # never fails the build: compile normally
            say(f"prepare failed ({type(e).__name__}: {e}): off")
            hook = ""
        try:
            if not hook and protects(Path(opts["gen"])):
                hook = plain_guard(Path(opts["gen"]), opts.get("cwd", "."))
        except Exception as e:                          # noqa: BLE001
            say(f"git-tracked files are NOT protected from the compiler in this run ({type(e).__name__}: {e})")
        print(hook)
        mark(opts.get("gen"), f"{slug}#build: dotnet build")
        return 0
    if cmd == "flush":
        try:
            w = Path(opts.get("work", ""))
            slug = w.parent.parent.name if w.parent.name == "work" else ""
            mark(opts.get("gen"), f"{slug}#build: dncache flush (entries)")
            flush(Path(opts["gen"]))
        except Exception as e:                          # noqa: BLE001 - never fails the build
            say(f"flush failed ({type(e).__name__}: {e})")
        return 0
    if cmd == "guard":
        lst = Path(opts.get("list", ""))
        try:
            why = guard(lst, Path(opts["tracked"]), opts["top"])
        except Exception as e:                          # noqa: BLE001 - it cannot tell: not compiled
            why = f"tt-cache cannot tell whether the compiler would overwrite a file git tracks ({type(e).__name__}: {e}): not compiled"
        finally:
            lst.unlink(missing_ok=True)
        if why:
            print(why)
        return 1 if why else 0
    if cmd == "stats":
        print(json.dumps(stats(Path(opts["gen"]))))
        return 0
    if cmd == "scan":
        return scan(rest)
    if cmd == "native-build":
        if "out" not in opts:
            print(__doc__, file=sys.stderr)
            return 2
        out = Path(opts["out"]).resolve()
        why = native_build(out)
        if why:
            say(f"native build failed: {why}")
            return 1
        print((out / NATIVE_STAMP).read_text(), end="")
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

#!/usr/bin/env python3
"""e2e for the .NET per-project compile cache (tt-gen/dncache.py + tt-dotnet/TtCompileCache.cs), stdlib only.

  dncache_e2e.py --work <dir> [--sdk 10] [--only <part>] [--endpoint http://127.0.0.1:<mock-blob port> --ro <file> --rw <file>]   (TT_CACHE_STORAGE_FILEs with the read-only key, and with both)

A small solution (Core <- Mid <- App, a source generator Gen reading Mid's AdditionalFiles, a non-deterministic Odd project) is built
the way tt-cache's solution step builds it: a clean checkout at ONE fixed path (bin/ obj/ deleted, like a fresh CI agent), restore, then
`dotnet build` with the generated hook.  Every scenario counts the REAL Csc invocations (from the build log, independent of the
cache's own events) and compares every file in bin/ and every dll/pdb/xml in obj/ byte for byte with a control build of the same
sources with the cache off and the same PathMap (MAPPED: tt-cache compiles with one, see "Other checkout folders" in
docs/reference.md).  The parts roots-* use two checkouts at different paths.  With --endpoint: entries go to the mock Azure Blob through `tt-cache dotnet save` (writer only) and a
fresh agent (empty local dir) reads them back with the read-only SAS.  Prints `ok`/`FAIL` lines; exit 1 on any failure.

The builds use managed code unless TT_CACHE_DNCACHE_NATIVE_DIR names a stamped native library (`dncache.py native-build`): then every
part runs with it, and any work it leaves to the managed code is a failure.  The part `native` builds its own and needs cargo."""
import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import time
import zipfile
from pathlib import Path

TT = Path(__file__).resolve().parents[2]
FAILS = 0
NATIVE = os.environ.get("TT_CACHE_DNCACHE_NATIVE_DIR", "")
SERVICE = os.environ.get("TT_CACHE_E2E_SERVICE") or str(TT / "crates/target/release/tt-cache")
LOADED = "tt-cache compile cache: native code loaded"
NATIVE_BUILDS = 0                 # builds that loaded the library


def check(desc, cond, extra=""):
    global FAILS
    if cond:
        print(f"  ok   {desc}")
    else:
        FAILS += 1
        print(f"  FAIL {desc} {extra}")


def files(sdk: str) -> dict[str, str]:
    tfm = f"net{sdk}.0"
    return {
        "Directory.Build.props": "<Project><PropertyGroup><Nullable>enable</Nullable><DefineConstants>$(DefineConstants);FIXTURE"
                                 "</DefineConstants><PathMap Condition=\"$([System.String]::new(';$(TT_CACHE_E2E_MAP);').Contains(';$(MSBuildProjectName);'))\">"
                                 "$(MSBuildThisFileDirectory)=/_/</PathMap></PropertyGroup></Project>\n",
        "Core/Core.csproj": f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework>'
                            '</PropertyGroup></Project>\n',
        "Core/Calc.cs": "namespace Core;\npublic static class Calc\n{\n    public static int Base() => 40;\n}\n",
        "Gen/Gen.csproj": '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>netstandard2.0</TargetFramework>'
                          '<EnforceExtendedAnalyzerRules>true</EnforceExtendedAnalyzerRules><IsRoslynComponent>true</IsRoslynComponent>'
                          '<LangVersion>latest</LangVersion><Nullable>disable</Nullable></PropertyGroup><ItemGroup>'
                          '<PackageReference Include="Microsoft.CodeAnalysis.CSharp" Version="4.0.0" PrivateAssets="all" />'
                          '</ItemGroup></Project>\n',
        "Gen/NamesGenerator.cs": """using System.Linq;
using System.Text;
using Microsoft.CodeAnalysis;

namespace Gen
{
    [Generator]
    public sealed class NamesGenerator : ISourceGenerator
    {
        public void Initialize(GeneratorInitializationContext context) { }

        public void Execute(GeneratorExecutionContext context)
        {
            var sb = new StringBuilder("namespace Generated { public static class Names { public static string All => \\"");
            foreach (var f in context.AdditionalFiles.Where(f => f.Path.EndsWith("names.txt")))
                sb.Append(f.GetText()?.ToString().Trim().Replace("\\n", ",").Replace("\\r", ""));
            sb.Append("\\"; } }");
            context.AddSource("Names.g.cs", sb.ToString());
        }
    }
}
""",
        "Mid/Mid.csproj": f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework>'
                          '<GenerateDocumentationFile>true</GenerateDocumentationFile><NoWarn>$(NoWarn);CS1591</NoWarn></PropertyGroup>'
                          '<ItemGroup><ProjectReference Include="../Core/Core.csproj" />'
                          '<ProjectReference Include="../Gen/Gen.csproj" OutputItemType="Analyzer" ReferenceOutputAssembly="false" />'
                          '<AdditionalFiles Include="names.txt" /></ItemGroup></Project>\n',
        "Mid/names.txt": "alpha\nbeta\n",
        "Mid/Mid.cs": "namespace Mid;\n/// <summary>m</summary>\npublic static class Mid\n{\n    public static int Value() => Core.Calc.Base() + 2;\n"
                      "    public static string Names() => Generated.Names.All;\n}\n",
        "App/App.csproj": f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>{tfm}'
                          '</TargetFramework></PropertyGroup><ItemGroup><ProjectReference Include="../Mid/Mid.csproj" /></ItemGroup>'
                          '</Project>\n',
        "App/Program.cs": 'System.Console.WriteLine($"{Mid.Mid.Value()} {Mid.Mid.Names()} {App.Local.Tag()}");\n'
                          "namespace App { static class Local { public static string Tag() => \"v1\"; } }\n",
        "Odd/Odd.csproj": f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework>'
                          '<Deterministic>false</Deterministic></PropertyGroup></Project>\n',
        "Odd/Odd.cs": "namespace Odd;\npublic static class O { public static int V() => 1; }\n",
    }


PROJECTS = ["Core", "Gen", "Mid", "App", "Odd"]
# the projects whose outputs do not depend on the checkout's path: tt-cache compiles them with a PathMap.  A control build has the same flag, set by
# the fixture itself (Directory.Build.props), not by tt-cache.  Odd is uncached: as without tt-cache
# (Mid uses the repo's own generator, and Gen the analyzers that come with Microsoft.CodeAnalysis.CSharp: those see every real path, so both
# compile as without tt-cache and their entries are for this path and this NuGet folder only)
MAPPED = "Core;App"


class Fx:
    def __init__(self, work: Path, sdk: str, env: dict):
        self.work, self.sdk, self.env = work, sdk, env
        self.co = work / "checkout"                  # ONE path, like a CI agent's checkout dir
        self.gen = self.co / ".turboturbo"
        self.mapped, self.projects, self.tool = MAPPED, PROJECTS, ["mise", "exec", f"dotnet@{sdk}", "--"]
        self.xdg = work / "xdg"                      # this test's own copy of the compiled MSBuild task (never the user's)
        self.native = False                          # whether the last build with the cache loaded the native library
        self.reuse = ["-nodeReuse:false"]            # [] = MSBuild processes stay for the next build

    def dotnet(self, *a, check_rc=True, env=None):
        r = subprocess.run([*self.tool, "dotnet", *a], cwd=self.co, capture_output=True, text=True,
                           env=env or self.env, timeout=900)
        if check_rc and r.returncode != 0:
            raise RuntimeError(f"dotnet {' '.join(a)} failed:\n{r.stdout[-3000:]}\n{r.stderr[-2000:]}")
        return r

    def sdk_path(self) -> Path:
        ver = self.dotnet("--version").stdout.strip()
        return next(Path(m.group(1)) / ver for m in re.finditer(r"^(?:\S+) \[(.+)\]$", self.dotnet("--list-sdks").stdout, re.M)
                    if m.group(0).startswith(ver + " "))

    def write(self, rel: str, text: str):
        p = self.co / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def edit(self, rel: str, old: str, new: str):
        p = self.co / rel
        t = p.read_text()
        assert old in t, (rel, old)
        p.write_text(t.replace(old, new))

    def init(self):
        if self.co.exists():
            shutil.rmtree(self.co)
        self.co.mkdir(parents=True)
        for k, v in files(self.sdk).items():
            self.write(k, v)
        self.dotnet("new", "sln", "-n", "All", "--format", "sln")
        self.dotnet("sln", "All.sln", "add", *[f"{p}/{p}.csproj" for p in self.projects])

    def clean(self):
        for p in self.projects:
            for d in ("bin", "obj"):
                shutil.rmtree(self.co / p / d, ignore_errors=True)
        shutil.rmtree(self.gen / "local/node_modules/state", ignore_errors=True)

    def build(self, cache=True, local=None, extra_env=None):
        """a fresh agent's solution build: clean, restore, prepare, build.  -> (rc, real Csc count, stats, seconds)"""
        self.clean()
        env = dict(self.env, **(extra_env or {}))
        env["TT_CACHE_DNCACHE_DIR"] = str(local or self.work / "local")
        if not cache:
            env["TT_CACHE_DNCACHE"] = "0"
            env["TT_CACHE_E2E_MAP"] = self.mapped
        t0 = time.time()
        self.dotnet("restore", "All.sln", "-nodeReuse:false", env=env)
        (self.gen / "local/node_modules/pkgs/sln-All/work/build").mkdir(parents=True, exist_ok=True)
        hook = subprocess.run([*self.tool, sys.executable, "-I", str(TT / "tt-gen/dncache.py"), "prepare", "--gen", str(self.gen), "--work",
                               str(self.gen / "local/node_modules/pkgs/sln-All/work/build"), "--cwd", str(self.co)],
                              capture_output=True, text=True, env=dict(env, XDG_CACHE_HOME=str(self.xdg))).stdout.strip()
        if cache and not hook:
            raise RuntimeError("prepare printed no hook")
        # exactly what the generated build step does with it (gen.py COMPILE_CACHE): inherited values kept, nothing changed without a hook
        sys.path.insert(0, str(TT / "tt-gen"))
        import gen
        out = subprocess.run(["sh", "-c", gen.COMPILE_CACHE[1] + " && env -0"], env=dict(env, DNC=hook), capture_output=True, text=True,
                             check=True).stdout
        env.update(kv.split("=", 1) for kv in out.split("\0") if kv.startswith(("AfterMicrosoftNETSdkTargets=", "CustomBeforeMicrosoft")))
        r = self.dotnet("build", "All.sln", "--no-restore", *self.reuse, "-v:n", check_rc=False, env=env)
        if hook:
            subprocess.run([sys.executable, "-I", str(TT / "tt-gen/dncache.py"), "flush", "--gen", str(self.gen),
                            "--work", str(self.gen / "local/node_modules/pkgs/sln-All/work/build")], env=env, check=True)
        sec = time.time() - t0
        (self.work / "last-build.log").write_text(r.stdout)
        # (SDK 10 and later also name the tool in a message when there is no compiler server: that is no second run)
        csc = len(re.findall(r"^(?!.*CompilerServer: ).*/Roslyn/bincore/csc(?:\.dll)?[\"' ]", r.stdout, re.M))
        sys.path.insert(0, str(TT / "tt-gen"))
        import dncache
        st = dncache.stats(self.gen)
        if cache:
            global NATIVE_BUILDS
            self.native = LOADED in r.stdout
            NATIVE_BUILDS += self.native
            left = [e for e in st["errors"] if e.startswith("native-error")]
            if NATIVE and env.get("TT_CACHE_DNCACHE_NATIVE_DIR") == NATIVE and env.get("TT_CACHE_DNCACHE_NATIVE") != "0" and left:
                check("native code did all its work", False, json.dumps(left))
        return r.returncode, csc, st, sec

    def nodes(self) -> set[int]:
        """the live MSBuild processes (worker nodes, servers) that builds of THIS test started: they carry its handshake salt"""
        salt, found = f"MSBUILDNODEHANDSHAKESALT={self.env['MSBUILDNODEHANDSHAKESALT']}".encode(), set()
        for p in Path("/proc").iterdir():
            try:
                if p.name.isdigit() and b"/nodemode:" in (p / "cmdline").read_bytes() and salt in (p / "environ").read_bytes().split(b"\0"):
                    found.add(int(p.name))
            except OSError:
                pass
        return found

    def stop_nodes(self):
        for pid in self.nodes():
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass

    def outputs(self) -> dict[str, str]:
        out = {}
        for p in self.projects:
            for f in sorted((self.co / p).rglob("*")):
                rel = str(f.relative_to(self.co))
                if not f.is_file() or p == "Odd":
                    continue
                if "/bin/" in f"/{rel}" or ("/obj/" in f"/{rel}" and f.suffix in (".dll", ".pdb", ".xml")):
                    out[rel] = hashlib.sha256(f.read_bytes()).hexdigest()
        return out

    def run_app(self) -> str:
        dll = next((self.co / "App/bin").rglob("App.dll"))
        return subprocess.run([*self.tool, "dotnet", str(dll)], capture_output=True, text=True,
                              env=self.env).stdout.strip()


def scenario(fx: Fx, name: str, want_csc: int, mutate=None, mapped=MAPPED, **kw):
    fx.mapped = mapped
    if mutate:
        mutate()
    rc, csc, st, sec = fx.build(**kw)
    got, app = fx.outputs(), fx.run_app()
    rc2, csc2, _, sec2 = fx.build(cache=False, extra_env=kw.get("extra_env"))
    want, app2 = fx.outputs(), fx.run_app()
    odd = 1                                                       # Odd (Deterministic=false) always compiles: uncached
    wants = want_csc if isinstance(want_csc, tuple) else (want_csc,)
    check(f"{name}: build ok, {csc} Csc (want {' or '.join(map(str, wants))} + {odd} uncached) [{sec:.1f}s, control {sec2:.1f}s "
          f"with {csc2} Csc]", rc == 0 and rc2 == 0 and csc - odd in wants, json.dumps(st))
    check(f"{name}:   cache events agree (compiled {st['compiles']}, hits {st['hits']}, misses {st['misses']})",
          st["compiles"] == csc and st["hits"] + st["misses"] + st["uncached"] == st["nodes"])
    diff = sorted(k for k in set(got) | set(want) if got.get(k) != want.get(k))
    check(f"{name}:   {len(got)} output files byte-identical to a clean build, app prints {app!r}",
          not diff and len(got) > 20 and app == app2, f"differ: {diff[:5]}")
    return st, app


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", required=True)
    ap.add_argument("--sdk", default="10")
    ap.add_argument("--endpoint")
    ap.add_argument("--backend", default="azure", choices=["azure", "s3"])
    ap.add_argument("--ro")
    ap.add_argument("--rw")
    ap.add_argument("--only", choices=["base", "remote", *PARTS], help="run one part (they are independent; default: all)")
    a = ap.parse_args()
    work = Path(a.work).resolve()
    work.mkdir(parents=True, exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("TT_CACHE_DNCACHE", "TT_CACHE_STORAGE_", "CustomAfter", "CustomBefore")) or k.startswith("TT_CACHE_DNCACHE_NATIVE")}
    # the salt keeps MSBuild processes that outlive a build (developer mode reuses them) apart from everyone else's on this machine
    env["TT_CACHE_STORAGE_FILE"] = "/nonexistent"        # never the real one of whoever runs this
    env.update(DOTNET_CLI_USE_MSBUILD_SERVER="0", MSBUILDNODEHANDSHAKESALT=f"tt-e2e-{os.getpid()}", DOTNET_NOLOGO="1", DOTNET_CLI_TELEMETRY_OPTOUT="1", NuGetAudit="false")
    fx = Fx(work, a.sdk, env)
    print(f"== dotnet compile cache (SDK {a.sdk})")
    try:
        fx.init()
        shutil.rmtree(work / "local", ignore_errors=True)
        for name in [a.only] if a.only else ["base", *PARTS, "remote"]:
            if name == "base":
                base(fx)
            elif name != "remote":
                PARTS[name](fx)
            elif a.endpoint:
                remote(fx, a)
        if NATIVE and a.only in (None, "base"):
            check(f"the native library was loaded ({NATIVE_BUILDS} builds)", NATIVE_BUILDS > 0)
    finally:
        fx.stop_nodes()
    print(f"dotnet compile cache e2e: {'PASS' if not FAILS else f'{FAILS} FAILED'}")
    return 1 if FAILS else 0


def base(fx: Fx):
    work = fx.work
    st, _ = scenario(fx, "empty cache", 4)
    check("  uncached project is reported with its reason", st["reasons"].get("Deterministic is not true") == 1, json.dumps(st))
    check("  4 new entries spooled", st["queued"] == 4, json.dumps(st))
    scenario(fx, "no change", 0)
    scenario(fx, "App method body", 1, lambda: fx.edit("App/Program.cs", '"v1"', '"v2"'))
    scenario(fx, "Core method body (ref assembly unchanged)", 1, lambda: fx.edit("Core/Calc.cs", "=> 40", "=> 41"))
    scenario(fx, "Core public API (cascades to Mid, App)", 3,
             lambda: fx.edit("Core/Calc.cs", "    public static int Base()", "    public static int Extra() => 1;\n    public static int Base()"))
    scenario(fx, "generator input (Mid/names.txt)", 1, lambda: fx.edit("Mid/names.txt", "beta", "gamma"))
    scenario(fx, "generator implementation", 2, lambda: fx.edit("Gen/NamesGenerator.cs", 'Replace("\\n", ",")', 'Replace("\\n", ";")'))
    scenario(fx, "shared Directory.Build.props define", 4, lambda: fx.edit("Directory.Build.props", ";FIXTURE", ";FIXTURE;MORE"))
    scenario(fx, "revert everything (entries from the first build)", 0, fx.init)

    # another user on another machine, same checkout and NuGet folder: project.assets.json names the NuGet.Config of that home directory
    home = Path(os.environ.get("HOME") or Path.home())
    (work / "home-other").mkdir(exist_ok=True)
    other = dict(HOME=str(work / "home-other"), NUGET_PACKAGES=os.environ.get("NUGET_PACKAGES") or f"{home}/.nuget/packages/",
                 MISE_DATA_DIR=os.environ.get("MISE_DATA_DIR") or f"{home}/.local/share/mise")
    scenario(fx, "another home directory", 0, extra_env=other)

    # tt-cache restores the NuGet store into a fresh per-job dir: another package folder must still hit, with identical outputs
    pk = work / "packages-other-job"
    shutil.rmtree(pk, ignore_errors=True)
    shutil.copytree(Path(os.environ.get("NUGET_PACKAGES") or Path.home() / ".nuget/packages") / "microsoft.codeanalysis.csharp",
                    pk / "microsoft.codeanalysis.csharp", symlinks=True)
    shutil.copytree(Path(os.environ.get("NUGET_PACKAGES") or Path.home() / ".nuget/packages") / "microsoft.codeanalysis.common",
                    pk / "microsoft.codeanalysis.common", symlinks=True)
    for n in ("microsoft.codeanalysis.analyzers", "netstandard.library", "microsoft.netcore.platforms", "system.collections.immutable",
              "system.memory", "system.reflection.metadata", "system.runtime.compilerservices.unsafe", "system.text.encoding.codepages",
              "system.buffers", "system.numerics.vectors", "system.threading.tasks.extensions"):
        src = Path(os.environ.get("NUGET_PACKAGES") or Path.home() / ".nuget/packages") / n
        if src.is_dir() and not (pk / n).exists():
            shutil.copytree(src, pk / n, symlinks=True)
    fx.env["NUGET_PACKAGES"] = str(pk) + "/"                        # the form the default folder has
    scenario(fx, "another job's NuGet package folder (Gen, Mid: analyzers that can see it)", 2)
    del fx.env["NUGET_PACKAGES"]

    # a corrupt local entry is a miss and a compile, never a failure
    for z in (work / "local").rglob("*.zip"):
        z.write_bytes(b"garbage")
    st, _ = scenario(fx, "every local entry corrupt", 4)
    check("  corrupt entries reported", any("invalid" in e for e in st["errors"]), json.dumps(st))

    late_and_rsp(fx)

    # a truncated copy of tt-cache's MSBuild task used to fail the build (MSB4062): prepare detects it, rebuilds it, and the build hits
    for d in fx.xdg.glob("turboturbo/dncache/*/TtCompileCache.dll"):
        d.write_bytes(d.read_bytes()[:2000])
    scenario(fx, "truncated MSBuild task assembly (rebuilt by prepare, same keys)", 0)

    # a compile error: the build fails, nothing is stored
    fx.edit("App/Program.cs", '"v1"', '"v1" +')
    rc, csc, st, _ = fx.build()
    check("compile error: build fails, no entry saved for it", rc != 0 and st["saved"] == 0 and st["queued"] == 0, json.dumps(st))
    fx.edit("App/Program.cs", '"v1" +', '"v1"')

    # a project that sets AfterMicrosoftNETSdkTargets itself keeps it (the hook is an environment property); tt-cache's CoreCompile does not
    # depend on it, so the project is still cached
    fx.write("Core/after.targets", '<Project><Target Name="Mine" AfterTargets="Build"><Message Importance="high" Text="MINE-RAN" />'
                                   '</Target></Project>\n')
    fx.edit("Core/Core.csproj", "</PropertyGroup>", "<AfterMicrosoftNETSdkTargets>$(MSBuildThisFileDirectory)after.targets"
                                                    "</AfterMicrosoftNETSdkTargets></PropertyGroup>")
    rc, csc, st, _ = fx.build()
    log = (work / "last-build.log").read_text()
    check("a project's own AfterMicrosoftNETSdkTargets wins: its target runs, the project is still cached",
          rc == 0 and "MINE-RAN" in log and any("Core.csproj" in n for n in _nodes(fx)), json.dumps(st))
    fx.init()


def late_and_rsp(fx: Fx):
    """compiler inputs the key cannot see when it is taken: a target that runs after the lookup, and response files"""
    late = {"TT_CACHE_E2E_LATE": "1"}
    hook = ("<Target Name=\"LateDefine\" BeforeTargets=\"CoreCompile\" Condition=\"'$(TT_CACHE_E2E_LATE)' == '1'\"><PropertyGroup>"
            "<DefineConstants>$(DefineConstants);LATE</DefineConstants></PropertyGroup></Target>")
    fx.edit("App/Program.cs", 'Tag() => "v1"', 'Tag() =>\n#if LATE\n"two"\n#else\n"one"\n#endif\n')
    st, app = scenario(fx, "late-define fixture", 1)
    check("  app prints 'one'", app.endswith(" one"), app)
    # tt-cache's hook is imported at the end of Microsoft.NET.Sdk.targets: a BeforeTargets="CoreCompile" target in Directory.Build.targets
    # runs BEFORE the lookup, so its define is in the key (a plain miss, stored normally)
    fx.write("Directory.Build.targets", f"<Project>{hook}</Project>\n")
    # (a new import may or may not change the other projects' keys: MSBuildAllProjects can name only the newest import)
    st, app = scenario(fx, "define added by a Directory.Build.targets target: in the key", (1, 4), extra_env=late)
    check("  app prints 'two', stored normally", app.endswith(" two") and st["saved"] >= 1 and not any(
        "after the cache lookup" in r for r in st["reasons"]), json.dumps(st))
    fx.write("Directory.Build.targets", "<Project />\n")
    # a target declared after the SDK's targets (explicit Sdk.targets import) runs AFTER the lookup
    fx.write("App/App.csproj", fx.co.joinpath("App/App.csproj").read_text()
             .replace('<Project Sdk="Microsoft.NET.Sdk">', '<Project><Import Project="Sdk.props" Sdk="Microsoft.NET.Sdk" />')
             .replace("</Project>", f'<Import Project="Sdk.targets" Sdk="Microsoft.NET.Sdk" />{hook}</Project>'))
    st, app = scenario(fx, "late target present but off: an entry for App", 1)
    check("  app prints 'one'", app.endswith(" one"), app)
    # the lookup runs inside CoreCompile, after that target: its define is in App's key (a hit used to print 'one')
    st, app = scenario(fx, "late target adds a define (after the SDK's targets): App misses and compiles", 1, extra_env=late)
    check("  app prints 'two', App a plain miss", app.endswith(" two") and st["hits"] == 3 and st["misses"] == 1, json.dumps(st))
    # its entry is stored under the key with the define ...
    st, app = scenario(fx, "late define, new source: compiled and stored", 1, lambda: fx.edit("App/Program.cs", '"one"', '"uno"'),
                       extra_env=late)
    check("  stored", st["queued"] >= 1, json.dumps(st))
    # ... so the same sources without the define do not restore it, and with it they do
    st, app = scenario(fx, "same sources without the late define: compiled", 1)
    check("  app prints 'uno'", app.endswith(" uno"), app)
    st, app = scenario(fx, "same sources with the late define again: a hit", 0, extra_env=late)
    check("  app prints 'two'", app.endswith(" two"), app)

    # a response file (and the @file nested in it) can name any input: the project is uncached, edits always compile
    fx.write("App/extra.rsp", "@nested.rsp\n")
    fx.write("App/nested.rsp", "-define:RSPA\n")
    fx.edit("App/App.csproj", "</PropertyGroup>", "<CompilerResponseFile>extra.rsp</CompilerResponseFile></PropertyGroup>")
    fx.edit("App/Program.cs", "#if LATE", "#if RSPA\n\"rsp-a\"\n#elif LATE")
    st, app = scenario(fx, "compiler response file: App uncached", 1, mapped="Core")
    check("  app prints 'rsp-a', reason shown", app.endswith(" rsp-a")
          and any("response file" in r for r in st["reasons"]), json.dumps(st))
    st, app = scenario(fx, "nested response file edited", 1, lambda: fx.write("App/nested.rsp", "-define:RSPB\n"), mapped="Core")
    check("  app no longer prints 'rsp-a'", not app.endswith(" rsp-a"), app)
    fx.init()


LATE_APP = """<Project>
  <Import Project="Sdk.props" Sdk="Microsoft.NET.Sdk" />
  <PropertyGroup><OutputType>Exe</OutputType><TargetFramework>{tfm}</TargetFramework>
    <NoWarn>$(NoWarn);CS1030</NoWarn><TreatWarningsAsErrors>true</TreatWarningsAsErrors></PropertyGroup>
  <ItemGroup><ProjectReference Include="../Mid/Mid.csproj" /><EmbeddedResource Include="One.txt" LogicalName="One" /></ItemGroup>
  <Import Project="Sdk.targets" Sdk="Microsoft.NET.Sdk" />
  <!-- declared after the SDK's targets (and after tt-cache's hook): they run after every earlier BeforeTargets="CoreCompile" target -->
  <Target Name="LateRes" BeforeTargets="CoreCompile" Condition="'$(TT_CACHE_E2E_RES)' == '1'">
    <ItemGroup><_CoreCompileResourceInputs Include="Two.txt" LogicalName="Two" WithCulture="false" Type="Non-Resx" /></ItemGroup>
  </Target>
  <Target Name="LateDefine" BeforeTargets="CoreCompile" Condition="'$(TT_CACHE_E2E_LATE)' == '1'">
    <PropertyGroup><DefineConstants>$(DefineConstants);LATE</DefineConstants></PropertyGroup>
  </Target>
  <Target Name="LateNoWarn" BeforeTargets="CoreCompile" Condition="'$(TT_CACHE_E2E_NOWARN)' == '1'">
    <PropertyGroup><NoWarn>$(NoWarn.Replace('CS1030', ''))</NoWarn></PropertyGroup>
  </Target>
  <Target Name="LateAppConfig" BeforeTargets="CoreCompile" Condition="'$(TT_CACHE_E2E_APPCFG)' == '1'">
    <PropertyGroup><AppConfigForCompiler>$(MSBuildProjectDirectory)/bad.config</AppConfigForCompiler></PropertyGroup>
  </Target>
  <Target Name="LatePdb" BeforeTargets="CoreCompile" Condition="'$(TT_CACHE_E2E_PDB)' == '1'">
    <PropertyGroup><PdbFile>$(IntermediateOutputPath)renamed.pdb</PdbFile></PropertyGroup>
  </Target>
</Project>
"""


def late_inputs(fx: Fx):
    """compiler inputs that targets declared after tt-cache's hook change: resources (CoreCompile removes them), NoWarn (CoreCompile
    appends to it), AppConfigForCompiler and PdbFile (CoreCompile sets them when empty), defines.  Every build must behave exactly like
    the same build without the cache, whichever variant warmed the cache first (reviewer reproductions on 7ac428c)"""
    print("== late compiler inputs (targets declared after the SDK's targets)")
    fx.init()
    fx.write("App/App.csproj", LATE_APP.replace("{tfm}", f"net{fx.sdk}.0"))
    fx.write("App/One.txt", "one\n")
    fx.write("App/Two.txt", "two\n")
    fx.write("App/bad.config", "<configuration><runtime><this is not xml\n")
    fx.write("App/Warn.cs", "#warning tt-e2e\nnamespace App { static class W { } }\n")
    fx.write("App/Program.cs", 'System.Console.WriteLine(string.Join(",", System.Linq.Enumerable.OrderBy('
                               'typeof(App.Local).Assembly.GetManifestResourceNames(), n => n)) + " " + App.Local.Tag());\n'
                               'namespace App { static class Local { public static string Tag() =>\n#if LATE\n"late"\n#else\n"plain"'
                               '\n#endif\n; } }\n')

    def env(*names):
        return {f"TT_CACHE_E2E_{n}": "1" for n in names}

    def same(desc, local, extra, want_app=None, want_error=None):
        """one cached build (sharing `local` with the earlier steps of its order) against a control build without the cache"""
        rc, csc, st, _ = fx.build(local=local, extra_env=extra)
        log = (fx.work / "last-build.log").read_text()
        got = fx.outputs() if rc == 0 else {}
        app = fx.run_app() if rc == 0 else ""
        rc2, _, _, _ = fx.build(cache=False, extra_env=extra)
        log2 = (fx.work / "last-build.log").read_text()
        want = fx.outputs() if rc2 == 0 else {}
        app2 = fx.run_app() if rc2 == 0 else ""
        diff = sorted(k for k in set(got) | set(want) if got.get(k) != want.get(k))
        info = f"[{csc} Csc, hits {st['hits']}]"
        if want_error:
            check(f"{desc}: fails with {want_error} like the build without the cache {info}",
                  rc != 0 and rc2 != 0 and want_error in log and want_error in log2, f"rc {rc}/{rc2} {json.dumps(st)}")
        else:
            check(f"{desc}: app prints {app!r} like the build without the cache, outputs byte-identical {info}",
                  rc == 0 and rc2 == 0 and app == app2 and (want_app is None or app == want_app) and not diff,
                  f"rc {rc}/{rc2} control {app2!r} differ {diff[:4]} {json.dumps(st)}")
        return st

    def order(name, steps):
        local = fx.work / f"late-local-{name}"
        shutil.rmtree(local, ignore_errors=True)
        return [same(f"{name} #{i + 1} {desc}", local, extra, **kw) for i, (desc, extra, kw) in enumerate(steps)]

    plain, res, late = "One plain", "One,Two plain", "One,Two late"
    # (1) a late target adds a resource: in the key (the reviewer's builds printed One,Two for One and vice versa)
    order("resource-on-first", [("late resource", env("RES"), {"want_app": res}), ("no late resource", {}, {"want_app": plain})])
    order("resource-off-first", [("no late resource", {}, {"want_app": plain}), ("late resource", env("RES"), {"want_app": res})])
    # (2) a late define together with a late resource: compiled with both (the reviewer's repair kept only One)
    order("define-and-resource", [("plain", {}, {"want_app": plain}), ("late define + resource", env("LATE", "RES"),
                                                                       {"want_app": late}),
                                  ("late resource only", env("RES"), {"want_app": res})])
    # (3) late NoWarn removal and a late malformed AppConfigForCompiler must fail as without the cache; a late PdbFile is written
    order("nowarn", [("CS1030 suppressed", {}, {"want_app": plain}), ("late NoWarn removal", env("NOWARN"), {"want_error": "CS1030"})])
    order("appconfig", [("no app config", {}, {"want_app": plain}),
                        ("late malformed AppConfigForCompiler", env("APPCFG"), {"want_error": "CS7093"})])
    pdb = order("pdb-default-first", [("default pdb", {}, {"want_app": plain}), ("late PdbFile", env("PDB"), {"want_app": plain})])
    renamed = list((fx.co / "App/obj").rglob("renamed.pdb"))
    order("pdb-renamed-first", [("late PdbFile", env("PDB"), {"want_app": plain}), ("default pdb", {}, {"want_app": plain})])
    check("  a late PdbFile is where the build put it (obj/.../renamed.pdb, compared with the control above)", bool(renamed))
    # normal caching still works with late targets present: the same variant again restores App instead of compiling it
    sts = order("repeat", [("late resource", env("RES"), {"want_app": res}), ("late resource again", env("RES"), {"want_app": res}),
                           ("late PdbFile", env("PDB"), {"want_app": plain}), ("late PdbFile again", env("PDB"), {"want_app": plain})])
    check("  a repeated build hits every project (App included) and compiles only the uncached one",
          all(s["hits"] == 4 and s["compiles"] == 1 for s in (sts[1], sts[3])), json.dumps([sts[1], sts[3]]))
    fx.init()


def inherited_hook(fx: Fx):
    """an AfterMicrosoftNETSdkTargets or CustomBeforeMicrosoftCommonTargets the CI environment already exports stays in effect, with the cache and without it (reviewer of
    7ac428c: without a hook from prepare the step set it to "" and a build that needs the CI hook failed)"""
    print("== inherited AfterMicrosoftNETSdkTargets and CustomBeforeMicrosoftCommonTargets")
    fx.init()
    ci = fx.work / "ci-hook.targets"
    ci.write_text('<Project><PropertyGroup><DefineConstants>$(DefineConstants);CIHOOK</DefineConstants></PropertyGroup>'
                  '<Target Name="CiHook" AfterTargets="Build"><Message Importance="high" Text="CI-HOOK-RAN" /></Target></Project>\n')
    fx.write("Core/CiCheck.cs", "#if !CIHOOK || !CIBEFORE\n#error the CI hook is missing\n#endif\n")
    fx.env["AfterMicrosoftNETSdkTargets"] = str(ci)
    before = fx.work / "ci-before.targets"
    before.write_text("<Project><PropertyGroup><DefineConstants>$(DefineConstants);CIBEFORE</DefineConstants></PropertyGroup></Project>\n")
    fx.env["CustomBeforeMicrosoftCommonTargets"] = str(before)
    local = fx.work / "local-inherited"
    shutil.rmtree(local, ignore_errors=True)
    try:
        st, _ = scenario(fx, "inherited CI hook, empty cache (control: cache off, no tt-cache hook)", 4, local=local)
        check("  the CI hook ran", "CI-HOOK-RAN" in (fx.work / "last-build.log").read_text())
        st, _ = scenario(fx, "inherited CI hook, warm cache", 0, local=local)
        check("  every cacheable project hit", st["hits"] == 4, json.dumps(st))
    finally:
        del fx.env["AfterMicrosoftNETSdkTargets"], fx.env["CustomBeforeMicrosoftCommonTargets"]
    fx.init()


CUSTOM_CORE = """<Project>
  <Target Name="CoreCompile" DependsOnTargets="$(CoreCompileDependsOn)"
          Inputs="@(Compile);@(ReferencePathWithRefAssemblies)" Outputs="@(IntermediateAssembly)">
    <Csc Sources="@(Compile)" References="@(ReferencePathWithRefAssemblies)" DefineConstants="$(DefineConstants);CUSTOM_CORE"
         OutputAssembly="@(IntermediateAssembly)" OutputRefAssembly="@(IntermediateRefAssembly)" PdbFile="$(PdbFile)"
         EmitDebugInformation="$(DebugSymbols)" DebugType="$(DebugType)" Deterministic="true" NoConfig="true" NoStandardLib="true"
         Nullable="$(Nullable)" LangVersion="$(LangVersion)" TargetType="$(OutputType)" UseSharedCompilation="false"
         ToolExe="$(CscToolExe)" ToolPath="$(CscToolPath)" />
  </Target>
</Project>
"""


def custom_core_compile(fx: Fx):
    """a project's own CoreCompile, from wherever it is imported, must run as without tt-cache (reviewer of 4e889fa: tt-cache's copy of the SDK's
    target replaced one from CustomAfterMicrosoftCSharpTargets and the build failed with CS1029) and be reported uncached"""
    print("== custom CoreCompile targets")
    fx.mapped = "App"                                           # an uncached project compiles as without tt-cache
    prop = lambda k: lambda: fx.edit("Core/Core.csproj", "</PropertyGroup>",
                                     f"<{k}>$(MSBuildProjectDirectory)/../eng/custom.targets</{k}></PropertyGroup>")
    imp = ('<Project><Import Project="$(MSBuildProjectDirectory)/../eng/custom.targets" Condition="\'$(MSBuildProjectName)\' == \'Core\'" />'
           '</Project>\n')

    def explicit():
        fx.edit("Core/Core.csproj", '<Project Sdk="Microsoft.NET.Sdk">', '<Project><Import Project="Sdk.props" Sdk="Microsoft.NET.Sdk" />')
        fx.edit("Core/Core.csproj", "</Project>", '<Import Project="Sdk.targets" Sdk="Microsoft.NET.Sdk" />'
                                                  '<Import Project="../eng/custom.targets" /></Project>')
    ways = [("CustomAfterMicrosoftCSharpTargets", prop("CustomAfterMicrosoftCSharpTargets"), "redefined"),
            ("CustomAfterMicrosoftCommonTargets", prop("CustomAfterMicrosoftCommonTargets"), "redefined"),
            ("CustomBeforeMicrosoftCommonTargets", prop("CustomBeforeMicrosoftCommonTargets"), "CustomBeforeMicrosoftCommonTargets"),
            ("AfterMicrosoftNETSdkTargets", prop("AfterMicrosoftNETSdkTargets"), None),
            ("CSharpDesignTimeTargetsPath", prop("CSharpDesignTimeTargetsPath"), "cannot be established"),
            ("Directory.Build.targets", lambda: fx.write("Directory.Build.targets", imp), "redefined"),
            ("an import after Sdk.targets", explicit, "redefined"),
            ("Core.csproj.user", lambda: fx.write("Core/Core.csproj.user", '<Project><Import Project="../eng/custom.targets" /></Project>\n'),
             "cannot be established"),
            ("the CI environment", lambda: (fx.write("eng/ci.targets", imp), fx.env.update(
                CustomBeforeMicrosoftCommonTargets=str(fx.co / "eng/ci.targets"))), "redefined")]
    for i, (name, setup, why) in enumerate(ways):
        fx.init()
        fx.write("eng/custom.targets", CUSTOM_CORE)
        fx.write("Core/Check.cs", "#if !CUSTOM_CORE\n#error the custom CoreCompile was replaced\n#endif\n")
        local = fx.work / f"local-custom-{i}"
        shutil.rmtree(local, ignore_errors=True)
        try:
            setup()
            rc0, _, _, _ = fx.build(local=local)
            rc, _, st, _ = fx.build(local=local)
            got = fx.outputs()
            rc2, _, _, _ = fx.build(cache=False)
            want = fx.outputs()
        finally:
            fx.env.pop("CustomBeforeMicrosoftCommonTargets", None)
        check(f"custom CoreCompile from {name}: runs with the cache as without it, outputs byte-identical",
              (rc0, rc, rc2) == (0, 0, 0) and got == want, f"rc {rc0}/{rc}/{rc2}")
        # (AfterMicrosoftNETSdkTargets set by the project leaves no late hook: the report comes from the early one)
        check("  reported uncached with the reason, the other projects hit", st["hits"] == 3 and st["uncached"] == 2
              and any((why or "redefined") in r for r in st["reasons"]), json.dumps(st))
    fx.init()


def custom_tool(fx: Fx):
    """a compiler wrapper can read anything: its project is uncached (reviewer of 4e889fa: with CscToolPath/CscToolExe naming a tracked
    script, an edit of the script restored the dll built by the old one)"""
    print("== custom compiler tools (CscToolPath / CscToolExe)")
    fx.mapped = "Core"
    csc = fx.sdk_path() / "Roslyn/bincore/csc.dll"
    props = ("<CscToolPath>$(MSBuildProjectDirectory)/tools</CscToolPath><CscToolExe>custom-csc</CscToolExe>"
             "<UseSharedCompilation>false</UseSharedCompilation>")
    late = f'<Target Name="LateTool" BeforeTargets="CoreCompile"><PropertyGroup>{props}</PropertyGroup></Target>'

    def wrapper(args):
        fx.write("App/tools/custom-csc", f'#!/bin/sh\nexec dotnet exec "{csc}" "$@"{args}\n')
        (fx.co / "App/tools/custom-csc").chmod(0o755)
    for i, (name, old, new) in enumerate([("project properties", "</PropertyGroup>", props + "</PropertyGroup>"),
                                          ("a late target", "</Project>", late + "</Project>")]):
        fx.init()
        fx.edit("App/Program.cs", 'Tag() => "v1"', 'Tag() =>\n#if CUSTOM\n"custom"\n#else\n"default"\n#endif\n')
        fx.edit("App/App.csproj", old, new)
        local = fx.work / f"local-tool-{i}"
        shutil.rmtree(local, ignore_errors=True)
        wrapper(" /define:CUSTOM")
        rc, _, _, _ = fx.build(local=local)
        check(f"custom compiler from {name}: the wrapper's define is used", rc == 0 and fx.run_app().endswith(" custom"))
        wrapper("")
        rc, _, st, _ = fx.build(local=local)
        got, app = fx.outputs(), fx.run_app()
        rc2, _, _, _ = fx.build(cache=False)
        check("  the wrapper changed: its new output, byte-identical to a build without the cache",
              rc == 0 and rc2 == 0 and app.endswith(" default") and got == fx.outputs(), f"{app!r} {json.dumps(st)}")
        check("  App uncached with the reason, the other projects hit", st["hits"] == 3
              and any("custom compiler tool (CscToolExe, CscToolPath)" in r for r in st["reasons"]), json.dumps(st))
    fx.init()


TASK_CS = """extern alias sdk;
namespace Microsoft.CodeAnalysis.BuildTasks
{
    public sealed class Csc : sdk::Microsoft.CodeAnalysis.BuildTasks.Csc
    {
        public override bool Execute() { %s return base.Execute(); }
    }
}
"""


def custom_task(fx: Fx, part: range):
    """a UsingTask can replace the Csc task itself: the project is uncached (reviewer of 3a330c9: an edit of only the tracked task
    assembly restored the dll built by the old one), however the replacement is registered; a UsingTask that names the SDK's own
    task, or whose condition is false, changes nothing"""
    print("== custom compiler tasks (UsingTask Csc)")
    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    sdk = fx.sdk_path()
    roslyn = sdk / "Roslyn"
    dlls = {}
    for custom in (True, False):                                  # the two revisions of the tracked task assembly
        d = fx.work / f"task-{custom}"
        d.mkdir(exist_ok=True)
        (d / "Csc.cs").write_text(TASK_CS % ('DefineConstants += ";CUSTOM";' if custom else ""))
        fx.dotnet("exec", str(roslyn / "bincore/csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic",
                  f"-out:{d / 'Replacement.dll'}", *(f"-r:{r}" for r in dncache.ref_pack(sdk)), f"-r:{sdk / 'Microsoft.Build.Framework.dll'}",
                  f"-r:{sdk / 'Microsoft.Build.Utilities.Core.dll'}", f"-r:sdk={roslyn / 'Microsoft.Build.Tasks.CodeAnalysis.dll'}",
                  str(d / "Csc.cs"))
        dlls[custom] = (d / "Replacement.dll").read_bytes()

    def using(name="Csc", attrs=' Override="true"', dll="$(MSBuildProjectDirectory)/../eng/tools/Replacement.dll"):
        return f'<UsingTask TaskName="{name}" AssemblyFile="{dll}"{attrs} />'
    app = " Condition=\"'$(MSBuildProjectName)' == 'App'\""
    full = "Microsoft.CodeAnalysis.BuildTasks.Csc"
    own = "$(MSBuildToolsPath)/Roslyn/Microsoft.Build.Tasks.CodeAnalysis.dll"

    def project(u):
        return lambda: fx.edit("App/App.csproj", "</Project>", u + "</Project>")

    def ci():
        fx.write("eng/ci.targets", f"<Project>{using(attrs=app + ' Override=' + chr(34) + 'true' + chr(34))}</Project>\n")
        fx.env["CustomBeforeMicrosoftCommonTargets"] = str(fx.co / "eng/ci.targets")

    def nested():
        fx.write("eng/task.targets", f"<Project>{using(full)}</Project>\n")
        fx.write("Directory.Build.targets", f'<Project><Import Project="eng/task.targets"{app} /></Project>\n')
    ways = [("the project file", project(using()), True),
            ("the project file, without Override", project(using(attrs="")), True),
            ("a nested import, qualified name", nested, True),
            ("Directory.Build.props, qualified name, without Override (registered before the SDK's)",
             lambda: fx.edit("Directory.Build.props", "</Project>", using(full, app) + "</Project>"), True),
            ("the CI environment", ci, True),
            ("a UsingTask of the SDK's own task", project(using(dll=own) + using(full, dll=own)), False),
            ("a UsingTask whose condition is false", project(using(attrs=" Condition=\"'$(TT_CACHE_E2E_NO)' == '1'\" Override=\"true\"")), False)]
    for i, (name, setup, replaced) in enumerate(ways):
        if i not in part:
            continue
        fx.mapped = "Core" if replaced else MAPPED
        fx.init()
        fx.edit("App/Program.cs", 'Tag() => "v1"', 'Tag() =>\n#if CUSTOM\n"custom"\n#else\n"default"\n#endif\n')
        tools = fx.co / "eng/tools"
        tools.mkdir(parents=True)
        for f in roslyn.glob("*.dll"):
            shutil.copyfile(f, tools / f.name)
        (tools / "bincore").symlink_to(roslyn / "bincore", target_is_directory=True)
        try:
            setup()
            for first in (True, False) if i in (0, 2) else (True,):      # both directions: only the task assembly changes
                local = fx.work / f"local-task-{i}-{first}"
                shutil.rmtree(local, ignore_errors=True)
                for n, custom in enumerate((first, not first)):
                    (tools / "Replacement.dll").write_bytes(dlls[custom])
                    rc, _, st, _ = fx.build(local=local)
                    got, out = fx.outputs(), fx.run_app()
                    rc2, _, _, _ = fx.build(cache=False)
                    check(f"Csc task from {name}: revision {n + 1} ({'CUSTOM' if custom else 'plain'}) prints {out.split()[-1:]}, "
                          "byte-identical to a build without the cache",
                          rc == 0 and rc2 == 0 and out == fx.run_app() and got == fx.outputs(), json.dumps(st))
                if replaced:
                    check("  App uncached with the reason, the other projects hit", st["hits"] == 3 and st["uncached"] == 2
                          and any("custom compiler task" in r for r in st["reasons"]), json.dumps(st))
                else:
                    check("  still cached: every cacheable project hits", st["hits"] == 4 and st["uncached"] == 1, json.dumps(st))
        finally:
            fx.env.pop("CustomBeforeMicrosoftCommonTargets", None)
    fx.init()
    if 6 in part:
        # tt-cache's task in another process cannot see MSBuild's task registry: nothing is cached, visibly, and the build works
        local = fx.work / "local-task-unverified"
        shutil.rmtree(local, ignore_errors=True)
        for _ in range(2):
            rc, _, st, _ = fx.build(local=local, extra_env={"MSBUILDFORCEALLTASKSOUTOFPROC": "1"})
        check("the Csc task cannot be verified: build ok, every project uncached with the reason", rc == 0 and st["hits"] == 0
              and st["uncached"] == 5 and st["queued"] == 0
              and any("cannot verify the compiler task" in r for r in st["reasons"]), json.dumps(st))


def _nodes(fx: Fx) -> list[str]:
    ev = fx.gen / "local/node_modules/state/dncache/events"
    return [ln.split("\t")[0] for f in ev.glob("*.log") for ln in f.read_text().splitlines()] if ev.is_dir() else []


def service_env(fx: Fx, env: dict) -> dict:
    """what a run gets from its cache service, which ends with this test"""
    script = 'eval "$("$1" service start)"; env | grep "^TT_CACHE_DNCACHE"'
    out = subprocess.run(["bash", "-c", script, "_", SERVICE], capture_output=True, text=True, env={**env, "TT_CACHE_OWNER_PID": str(os.getpid())}).stdout
    return {"TT_CACHE_DNCACHE_DIR": str(fx.gen / ".dncache"), **dict(ln.split("=", 1) for ln in out.splitlines() if "=" in ln)}


def upload(fx: Fx, env: dict, home: Path = TT) -> str:
    """what bin/tt-cache does with the new entries after a build"""
    r = subprocess.run([SERVICE, "dotnet", "save", str(fx.gen / "local/node_modules/state/dncache"), env["TT_CACHE_DNCACHE_DIR"]], capture_output=True,
                       text=True, env={**env, "TT_CACHE_HOME": str(home)})
    return r.stdout + r.stderr


def remote(fx: Fx, a):
    """CI writer uploads (mock blob), a developer/fork reads only, a fresh agent hits from the remote"""
    work = fx.work
    job = work / "job"
    shutil.rmtree(job, ignore_errors=True)
    job.mkdir(mode=0o700)
    base = {"TT_CACHE_JOB_DIR": str(job), "TT_CACHE_STORAGE_PROVIDER": a.backend, "TT_CACHE_STORAGE_URL": f"{a.endpoint}/cache", "TT_CACHE_STORAGE_FILE": a.ro}
    both_keys = {"TT_CACHE_STORAGE_FILE": a.rw}

    def env_sh(extra: dict) -> dict:
        return service_env(fx, {**fx.env, **base, **extra})

    def save(extra: dict, home: Path = TT) -> str:
        return upload(fx, {**fx.env, **base, **extra}, home)

    def blobs() -> list[str]:
        import urllib.request
        return [b for b in json.loads(urllib.request.urlopen(a.endpoint + "/__stat").read()) if b.startswith("dotnet/")]

    print("== dotnet compile cache: remote (mock blob)")
    writer = env_sh({**both_keys, "TT_CACHE_WRITE": "1", "TF_BUILD": "True"})
    token = Path(writer.get("TT_CACHE_DNCACHE_TOKEN_FILE", "/x"))
    check("CI writer: private empty local dir, writer flag, and MSBuild gets a token for the service instead of a storage key",
          writer.get("TT_CACHE_DNCACHE_WRITER") == "1" and str(job) in writer["TT_CACHE_DNCACHE_DIR"] and not os.listdir(writer["TT_CACHE_DNCACHE_DIR"])
          and re.fullmatch("[0-9a-f]{32}", token.read_text()) and oct(token.parent.stat().st_mode & 0o777) == "0o700", json.dumps(writer))
    rc, csc, st, _ = fx.build(local=Path(writer["TT_CACHE_DNCACHE_DIR"]), extra_env=writer)
    check(f"CI writer build: {csc} Csc, {st['queued']} entries spooled", rc == 0 and st["queued"] == 4, json.dumps(st))
    dev = env_sh({**both_keys, "TT_CACHE_WRITE": "1"})                 # a developer shell holding a write SAS
    check("developer with a write SAS + TT_CACHE_WRITE=1: no writer flag, shared local dir", "TT_CACHE_DNCACHE_WRITER" not in dev
          and dev.get("TT_CACHE_DNCACHE_DIR") == str(fx.gen / ".dncache"), json.dumps(dev))
    out = save(dict(dev, **both_keys, TT_CACHE_WRITE="1"))
    check("  its upload is refused (not a trusted CI run), nothing PUT", not blobs() and "not a writer" in out, out)
    out = save(dict(writer, **both_keys, TT_CACHE_WRITE="1", TF_BUILD="True", SYSTEM_PULLREQUEST_ISFORK="True"))
    check("fork PR: upload refused", not blobs(), out)
    # an entry whose output has a name that no cache may hold
    report = fx.gen / "local/node_modules/state/dncache/upload.json"
    refused = "f" * 64
    (fx.gen / f"local/node_modules/state/dncache/spool/{refused}").write_text("n\n")
    entry = Path(writer["TT_CACHE_DNCACHE_DIR"]) / refused[:2] / f"{refused}.zip"
    entry.parent.mkdir(exist_ok=True)
    with zipfile.ZipFile(entry, "w") as z:
        z.writestr("manifest.json", json.dumps({"key": refused, "files": {"0-OutputAssembly": "x"}, "names": {"0-OutputAssembly": "generated.pem"}}))
        z.writestr("0-OutputAssembly", b"MZ")
    out = save(dict(writer, **both_keys, TT_CACHE_WRITE="1", TF_BUILD="True"), home=work)
    check("no secret scan (it cannot run): nothing PUT", not blobs() and '"flagged":5' in report.read_text(), out)
    out = save(dict(writer, **both_keys, TT_CACHE_WRITE="1", TF_BUILD="True"))
    check("trusted CI writer uploads the 4 new entries under dotnet/, and not the one that the secret scan refuses",
          len(blobs()) == 4 and f"dotnet/{refused}.zip" not in blobs() and '"flagged":1' in report.read_text(), out)
    out = save(dict(writer, **both_keys, TT_CACHE_WRITE="1", TF_BUILD="True"))
    check("  a second upload replaces nothing (If-None-Match)", '"existed":4' in report.read_text(), out)

    fresh = work / "fresh-agent"
    shutil.rmtree(fresh, ignore_errors=True)
    reader = env_sh({})
    rc, csc, st, _ = fx.build(local=fresh, extra_env=dict(reader, TT_CACHE_DNCACHE_DIR=str(fresh)))
    check(f"fresh agent, empty local dir: {st['remote_hits']} hits from the remote, {csc} Csc (the uncached one)",
          rc == 0 and st["remote_hits"] == 4 and csc == 1, json.dumps(st))
    shutil.rmtree(fresh, ignore_errors=True)
    subprocess.run(["curl", "-s", a.endpoint + "/__ctl?slow=8"], capture_output=True)
    for f in job.glob("remote-down"):
        f.unlink()
    rc, csc, st, sec = fx.build(local=fresh, extra_env=dict(reader, TT_CACHE_DNCACHE_DIR=str(fresh), TT_CACHE_DNCACHE_TIMEOUT="3"))
    subprocess.run(["curl", "-s", a.endpoint + "/__ctl?slow=0"], capture_output=True)
    check(f"remote stalls: the first lookup times out, everything compiles ({sec:.0f}s)",
          rc == 0 and csc == 5 and st["remote_hits"] == 0 and "remote-error timeout" in st["errors"], json.dumps(st))
    (job / "remote-down").unlink(missing_ok=True)
    reader = env_sh({})                            # a new service: the first one may have noticed the stall too, and answers with misses from then on

    # the remote sends the headers and half an entry, then stalls: the whole download has one deadline (default 5 s), so the
    # first lookup gives up within it and every project compiles instead of waiting for the body
    shutil.rmtree(fresh, ignore_errors=True)
    subprocess.run(["curl", "-s", a.endpoint + "/__ctl?stall_body=60"], capture_output=True)
    rc, csc, st, sec = fx.build(local=fresh, extra_env=dict(reader, TT_CACHE_DNCACHE_DIR=str(fresh)))
    subprocess.run(["curl", "-s", a.endpoint + "/__ctl?stall_body=0"], capture_output=True)
    check(f"remote stalls mid-body: the lookup gives up within its deadline, everything compiles ({sec:.0f}s)",
          rc == 0 and csc == 5 and st["remote_hits"] == 0 and sec < 50
          and any(e == "remote-error timeout" for e in st["errors"]), json.dumps(st))
    (job / "remote-down").unlink(missing_ok=True)


NO_COMMIT = ("-p:EnableSourceControlManagerQueries=false", "-p:IncludeSourceRevisionInInformationalVersion=false")       # as tt-cache builds


class Dev:
    """a developer's checkout (a git repo with lock files) driven through the real `tt-cache gen` / `tt-cache run build` and plain `dotnet build`"""

    def __init__(self, fx: Fx):
        self.fx, self.co, self.log = fx, fx.co, fx.work / "msbuild.log"
        drop = ("CI", "TF_BUILD", "GITHUB_ACTIONS", "JENKINS_URL", "TEAMCITY_VERSION", "TT_CACHE_WRITE", "TT_CACHE_OFF", "TT_CACHE_DEV",
                "NuGetAudit")
        self.env = {k: v for k, v in fx.env.items() if k not in drop}
        self.env.update(TT_CACHE_STORAGE_PROVIDER="azure", TT_CACHE_STORAGE_URL="http://127.0.0.1:9/cache",
                        TT_CACHE_JOB_DIR=str(fx.work / "devjob"), GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1",
                        TT_CACHE_STORE_RESTORE_BUDGET="0")
        fx.init()
        shutil.rmtree(fx.work / "devjob", ignore_errors=True)
        (fx.work / "devjob").mkdir(mode=0o700)
        fx.write(".gitignore", "bin/\nobj/\n.turboturbo/\n")
        fx.write("package.json", '{"name":"root","private":true}')
        fx.write("turboturbo.toml", '[dotnet]\nsolution = "All.sln"\n')
        # every build, plain or tt-cache's, logs its real Csc calls here
        fx.write("Directory.Build.rsp", f'-flp:logfile="{self.log}";verbosity=normal\n')
        fx.edit("Directory.Build.props", "<Nullable>", "<RestorePackagesWithLockFile>true</RestorePackagesWithLockFile><Nullable>")
        fx.dotnet("restore", "All.sln", env=self.env)
        self.wipe()
        self.git("init", "-q", "-b", "main")
        self.commit("one")
        r = self.run([str(TT / "bin/tt-cache"), "gen"])
        if r.returncode:
            raise RuntimeError(r.stdout + r.stderr)

    def git(self, *a):
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *a], cwd=self.co, check=True, env=self.env,
                              capture_output=True, text=True).stdout

    def commit(self, msg):
        self.git("add", "-A")
        self.git("commit", "-q", "-m", msg)

    def run(self, cmd, **env):
        return subprocess.run([*self.fx.tool, *cmd], cwd=self.co, env=dict(self.env, **env),
                              capture_output=True, text=True, timeout=900)

    def wipe(self):
        for p in PROJECTS:
            for d in ("bin", "obj"):
                shutil.rmtree(self.co / p / d, ignore_errors=True)

    def csc(self) -> int:
        return len(re.findall(r"/Roslyn/bincore/csc(?:\.dll)?[\"' ]", self.log.read_text())) if self.log.exists() else 0

    def plain(self, *a, **env) -> int:
        self.log.unlink(missing_ok=True)
        r = self.run(["dotnet", "build", "All.sln", "-c", "Release", "-nodeReuse:false", *a], **env)
        if r.returncode:
            raise RuntimeError(r.stdout[-3000:])
        return self.csc()

    def tt(self, **env):
        """`tt-cache run build` -> (rc, real Csc count, compile-cache stats, developer mode?, output)"""
        self.log.unlink(missing_ok=True)
        r = self.run([str(TT / "bin/tt-cache"), "run", "build"], **env)
        sys.path.insert(0, str(TT / "tt-gen"))
        import dncache
        dev = json.loads((self.fx.gen / "local/node_modules/state/dev.json").read_text())
        return r.returncode, self.csc(), dncache.stats(self.fx.gen), bool(dev), r.stdout + r.stderr

    def turbo_entries(self) -> list[str]:
        d = self.fx.gen / "local/node_modules/turbo-cache"
        return sorted(p.name for p in d.iterdir()) if d.is_dir() else []

    def stamps(self) -> dict:
        """(inode, mtime) of every assembly in bin/ (deps.json and the like are rewritten when a restore with other options ran)"""
        return {str(f): (f.stat().st_ino, f.stat().st_mtime_ns) for p in PROJECTS for f in (self.co / p / "bin").rglob("*.dll")}

    def same_as_clean(self, name: str, native: str = ""):
        """every output equals a clean build of the same sources without any cache (the existing bin/obj are set aside meanwhile).
        native: the project that something other than tt-cache's task compiled last, so without its PathMap"""
        got, app = self.fx.outputs(), self.fx.run_app()
        aside = self.fx.work / "aside"
        shutil.rmtree(aside, ignore_errors=True)
        for p in PROJECTS:
            for d in ("bin", "obj"):
                if (self.co / p / d).exists():
                    (aside / p).mkdir(parents=True, exist_ok=True)
                    (self.co / p / d).rename(aside / p / d)
        self.plain(*NO_COMMIT, TT_CACHE_E2E_MAP=";".join(p for p in self.fx.mapped.split(";") if p != native))
        want, app2 = self.fx.outputs(), self.fx.run_app()
        self.wipe()
        for p in PROJECTS:
            for d in ("bin", "obj"):
                if (aside / p / d).exists():
                    (aside / p / d).rename(self.co / p / d)
        diff = sorted(k for k in set(got) | set(want) if got.get(k) != want.get(k))
        check(f"{name}:   {len(got)} output files byte-identical to a clean uncached build, app prints {app!r}",
              not diff and len(got) > 20 and app == app2, f"differ: {diff[:5]}")


def counts(st):
    return st["uptodate"], st["hits"], st["misses"], st["uncached"]


def dev_edits(fx: Fx):
    """local developer mode: existing bin/obj are kept, MSBuild skips, hits replace stale compiler outputs"""
    print("== dotnet compile cache: developer mode, edits")
    d = Dev(fx)
    rc, csc, st, dev, out = d.tt()
    check(f"first run on a clean tree runs as in CI: {csc} Csc, the solution task is saved", rc == 0 and csc == 5 and not dev
          and "UNCACHED" not in out and len(d.turbo_entries()) > 0, out[-1500:])
    saved = d.turbo_entries()

    before = d.stamps()
    rc, csc, st, dev, out = d.tt()
    check(f"second run, nothing changed: {csc} Csc, {st['uptodate']} skipped by MSBuild, no output rewritten",
          rc == 0 and dev and csc == 0 and counts(st) == (5, 0, 0, 0) and d.stamps() == before, json.dumps(st) + out[-1500:])
    check("  the reason is visible", "developer mode" in out and "5 up to date" in out, out[-1500:])

    fx.edit("Core/Calc.cs", "=> 40", "=> 41")
    rc, csc, st, dev, out = d.tt()
    check(f"edit of Core's method body: {csc} Csc, the others skipped", rc == 0 and csc == 1 and counts(st) == (4, 0, 1, 0), json.dumps(st))
    d.same_as_clean("edit")
    fx.edit("Core/Calc.cs", "=> 41", "=> 40")
    rc, csc, st, dev, out = d.tt()
    check(f"edit undone: {csc} Csc, Core's stale outputs replaced from the cache", rc == 0 and csc == 0 and counts(st) == (4, 1, 0, 0),
          json.dumps(st))
    d.same_as_clean("edit undone")

    dev_outputs_of_others(fx, d)
    # nothing behind a symlink is replaced either
    d.git("reset", "-q", "--hard")
    d.tt()
    (fx.co / "App/obj").rename(fx.work / "elsewhere")
    (fx.co / "App/obj").symlink_to(fx.work / "elsewhere")
    fx.edit("App/Program.cs", '"v1"', '"v5"')
    rc, csc, st, dev, out = d.tt()
    check("obj/ is a symlink: that project is left to MSBuild, with the reason", rc == 0 and csc == 1 and st["hits"] == 0
          and any("behind a symlink" in r for r in st["reasons"]) and fx.run_app().endswith("v5"), json.dumps(st) + out[-800:])
    (fx.co / "App/obj").unlink()
    (fx.work / "elsewhere").rename(fx.co / "App/obj")
    check("no developer-mode run saved a solution task", d.turbo_entries() == saved, str(d.turbo_entries()))
    d.git("reset", "-q", "--hard")
    d.wipe()
    rc, csc, st, dev, out = d.tt()
    check("bin/ and obj/ deleted: the solution task of the first run is a hit", rc == 0 and not dev and "HIT  dotnet-sln-all" in out, out[-1500:])


def dev_branches(fx: Fx):
    print("== dotnet compile cache: developer mode, branches and partial trees")
    d = Dev(fx)
    rc, csc, st, dev, out = d.tt()
    check(f"first run: {csc} Csc", rc == 0 and csc == 5 and not dev, out[-1500:])
    # branches: a public API change with a use of it, a new file, a deleted file
    d.git("switch", "-q", "-c", "feature")
    fx.edit("Core/Calc.cs", "    public static int Base()", "    public static int Extra() => 1;\n    public static int Base()")
    fx.edit("Mid/Mid.cs", "Core.Calc.Base() + 2", "Core.Calc.Base() + Core.Calc.Extra()")
    fx.write("App/More.cs", "namespace App { static class More { } }\n")
    d.commit("two")
    rc, csc, st, dev, out = d.tt()
    check(f"switch to a feature branch (new commit): {csc} Csc, 2 skipped", rc == 0 and csc == 3 and counts(st) == (2, 0, 3, 0), json.dumps(st))
    d.same_as_clean("feature branch")
    d.git("switch", "-q", "main")
    rc, csc, st, dev, out = d.tt()
    check(f"switch back: {csc} Csc, {st['hits']} hits", rc == 0 and csc == 0 and counts(st) == (2, 3, 0, 0), json.dumps(st))
    d.same_as_clean("switch back")
    d.git("switch", "-q", "feature")
    fx.edit("App/Program.cs", '"v1"', '"v2"')
    rc, csc, st, dev, out = d.tt()
    check(f"feature again plus an uncommitted edit: skipped, hit and compiled in one build {counts(st)}",
          rc == 0 and csc == 1 and counts(st) == (2, 2, 1, 0), json.dumps(st))
    d.same_as_clean("mixed")
    d.git("checkout", "-q", "--", ".")
    d.git("switch", "-q", "main")
    rc, csc, st, dev, out = d.tt()
    check("back on main", rc == 0 and csc == 0, json.dumps(st))

    # an import every project shares, changed and changed back: which import is the newest must not matter
    fx.edit("Directory.Build.props", ";FIXTURE", ";FIXTURE;MORE")
    rc, csc, st, dev, out = d.tt()
    check(f"shared Directory.Build.props define: {csc} Csc", rc == 0 and csc == 5, json.dumps(st))
    fx.edit("Directory.Build.props", ";FIXTURE;MORE", ";FIXTURE")
    rc, csc, st, dev, out = d.tt()
    check(f"  changed back: {st['hits']} hits, {csc} Csc (the uncached project)", rc == 0 and csc == 1 and st["hits"] == 4, json.dumps(st))

    # partial and damaged trees
    obj = next((fx.co / "Mid/obj/Release").iterdir())
    (obj / "Mid.dll").unlink()
    core = next((fx.co / "Core/obj/Release").iterdir())
    (core / "Core.dll").write_bytes(b"MZ")
    os.utime(core / "Core.dll", (10 ** 9, 10 ** 9))
    shutil.rmtree(fx.co / "App/bin")
    shutil.rmtree(fx.co / "Gen/obj/Release")
    rc, csc, st, dev, out = d.tt()
    check(f"missing dll, damaged stale dll, missing bin/, missing obj/Release: repaired with {csc} Csc {counts(st)}",
          rc == 0 and dev and csc == 0 and st["hits"] == 3, json.dumps(st) + out[-1000:])
    d.same_as_clean("partial tree")

    # a failed compile: the old outputs stay, the fix is a hit
    fx.edit("App/Program.cs", '"v1"', '"v1" +')
    before = d.stamps()
    rc, csc, st, dev, out = d.tt()
    check("compile error: the run fails, nothing saved, bin/ untouched", rc != 0 and st["saved"] == 0 and d.stamps() == before, json.dumps(st))
    fx.edit("App/Program.cs", '"v1" +', '"v1"')
    rc, csc, st, dev, out = d.tt()
    check(f"error fixed: {csc} Csc", rc == 0 and csc == 0 and st["hits"] == 1, json.dumps(st))


def dev_outputs_of_others(fx: Fx, d: Dev):
    # an earlier compile's pdb is not part of an embedded-pdb compile's entry
    proj = (fx.co / "App/App.csproj").read_text()
    fx.edit("App/App.csproj", "<OutputType>", "<DebugType>embedded</DebugType><OutputType>")
    rc, csc, st, dev, out = d.tt()
    entries = [z for z in (fx.gen / ".dncache").rglob("*.zip")]
    import zipfile
    newest = json.loads(zipfile.ZipFile(max(entries, key=lambda z: z.stat().st_mtime_ns)).read("manifest.json"))
    check("DebugType=embedded: the old .pdb is not stored in the new entry", rc == 0 and csc == 1 and "App.dll" in newest["names"].values()
          and "App.pdb" not in newest["names"].values(), json.dumps(newest))
    (fx.co / "App/App.csproj").write_text(proj)

    # a compiler output that is neither tracked nor ignored is never replaced by tt-cache (a tracked one: dev_tracked)
    fx.edit("Mid/Mid.csproj", "<GenerateDocumentationFile>true</GenerateDocumentationFile>", "<DocumentationFile>Mid.xml</DocumentationFile>")
    rc, csc, st, dev, out = d.tt()
    fx.edit("Mid/Mid.cs", "<summary>m<", "<summary>n<")
    d.tt()
    fx.edit("Mid/Mid.cs", "<summary>n<", "<summary>m<")
    rc, csc, st, dev, out = d.tt()
    check("an untracked, not ignored compiler output: that project is left to MSBuild, with the reason", rc == 0 and csc == 1 and st["hits"] == 0
          and any("is yours" in r and "Mid.xml" in r for r in st["reasons"]), json.dumps(st))
    (fx.co / "Mid/Mid.xml").unlink()


def dev_tracked(fx: Fx, part: int):
    """a git-tracked compiler output is never written by a local `tt-cache run`, on any path; CI's disposable checkout is as before"""
    print(f"== dotnet compile cache: developer mode, git-tracked compiler outputs ({part})")
    fx.env["XDG_CACHE_HOME"] = str(fx.xdg)
    d = Dev(fx)
    doc = fx.co / "Mid/Tracked.xml"

    def source(text):
        (fx.co / "Mid/Mid.cs").write_text(re.sub("<summary>.*?<", f"<summary>{text}<", (fx.co / "Mid/Mid.cs").read_text()))

    def state(f=doc):
        return f.read_bytes(), f.stat().st_ino, f.stat().st_mtime_ns

    def refused(name, file=doc, param="DocumentationFile", **env):
        before = state(file)
        rc, csc, st, dev, out = d.tt(**env)
        rel = str(file.relative_to(fx.co))
        check(f"{name}: refused before Csc, {rel} is unchanged", rc != 0 and state(file) == before and not d.git("status", "--porcelain", "--", rel),
              f"rc={rc} " + d.git("diff", "--", rel)[-600:] + out[-1500:])
        check("  the error names the file, the compiler parameter and the ways out", "TT1001" in out and str(file) in out and param in out
              and "git rm --cached" in out and "dotnet build" in out, out[-1500:])

    fx.edit("Mid/Mid.csproj", "<GenerateDocumentationFile>true</GenerateDocumentationFile>", "<DocumentationFile>Tracked.xml</DocumentationFile>")
    source("one")
    rc, csc, st, dev, out = d.tt()
    check("the first build writes Mid/Tracked.xml, outside bin/ and obj/", rc == 0 and b"one" in doc.read_bytes(), out[-1500:])
    d.commit("generated docs")
    rc, csc, st, dev, out = d.tt()
    check("tracked now, nothing to compile: no refusal", rc == 0 and dev and csc == 0, out[-1500:])
    if part == 1:
        source("two")
        refused("developer mode, cache miss")
        source("one")
        refused("developer mode, the cache has the entry")
        source("two")
        refused("TT_CACHE_DNCACHE=0", TT_CACHE_DNCACHE="0")
        refused("TT_CACHE_OFF=1", TT_CACHE_OFF="1")
    if part == 2:
        source("two")
        refused("TT_CACHE_DEV=0", TT_CACHE_DEV="0")
        refused("the MSBuild task cannot be built", XDG_CACHE_HOME="/dev/null")
        d.wipe()
        refused("clean tree (no earlier build)")

        # the way out for a file that is meant to be committed: a plain build, then tt-cache finds the project up to date
        d.plain()
        check("a plain build updates the file", b"two" in doc.read_bytes())
        for name, env in [("", {}), (" with TT_CACHE_DNCACHE=0", {"TT_CACHE_DNCACHE": "0"})]:
            rc, csc, st, dev, out = d.tt(**env)
            check(f"  then tt-cache{name}: nothing to compile, no refusal", rc == 0 and dev and csc == 0, out[-1500:])
        d.commit("docs updated")

    proj = (fx.co / "Mid/Mid.csproj").read_text()
    source("three")
    if part == 3:
        # CoreCompile that is not tt-cache's copy
        fx.edit("Mid/Mid.csproj", "<DocumentationFile>", "<TtCompileCache>false</TtCompileCache><DocumentationFile>")
        refused("TtCompileCache=false in the project")
        sdk = fx.sdk_path() / "Roslyn/Microsoft.CSharp.Core.targets"
        body = re.search(r'<Target Name="CoreCompile".*?</Target>', sdk.read_text(), re.S).group(0)
        (fx.co / "Mid/Own.targets").write_text(f'<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">{body}</Project>')
        (fx.co / "Mid/Mid.csproj").write_text(proj.replace("<DocumentationFile>", "<CustomAfterMicrosoftCommonTargets>$(MSBuildProjectDirectory)/Own.targets"
                                                           "</CustomAfterMicrosoftCommonTargets><DocumentationFile>"))
        refused("a CoreCompile of the project's own")
        (fx.co / "Mid/Own.targets").unlink()
        (fx.co / "Mid/Mid.csproj").write_text(proj.replace("Tracked.xml", "obj/Mid.xml"))
        # another language: no tt-cache CoreCompile at all
        fx.write("Vb/Vb.vbproj", f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net{fx.sdk}.0</TargetFramework>'
                                 '<DocumentationFile>Vb.xml</DocumentationFile></PropertyGroup></Project>\n')
        fx.write("Vb/V.vb", "Public Class V\nEnd Class\n")
        fx.write("Vb/Vb.xml", "<mine/>\n")
        fx.dotnet("sln", "All.sln", "add", "Vb/Vb.vbproj", env=d.env)
        fx.dotnet("restore", "All.sln", env=d.env)
        d.commit("a Visual Basic project")
        d.run([str(TT / "bin/tt-cache"), "gen"])
        refused("a Visual Basic project", fx.co / "Vb/Vb.xml")

    if part == 4:
        toml = (fx.co / "turboturbo.toml").read_text()
        fx.write("turboturbo.toml", toml + "compile_cache = false\n")
        d.run([str(TT / "bin/tt-cache"), "gen"])
        refused("compile_cache = false")
        fx.write("turboturbo.toml", toml)
        d.run([str(TT / "bin/tt-cache"), "gen"])

        # reached through a symlink
        (fx.co / "Mid/link").symlink_to(".")
        (fx.co / "Mid/Mid.csproj").write_text(proj.replace("Tracked.xml", "link/Tracked.xml"))
        refused("through a symlinked directory")
        (fx.co / "Mid/link").unlink()

        # the other files Csc can write
        (fx.co / "Mid/Mid.csproj").write_text(proj.replace("<DocumentationFile>Tracked.xml</DocumentationFile>",
                                                           "<ErrorLog>log.sarif,version=2.1</ErrorLog>"))
        fx.write("Mid/log.sarif", "{}\n")
        d.commit("sarif")
        refused("ErrorLog", fx.co / "Mid/log.sarif", "ErrorLog")
        (fx.co / "Mid/Mid.csproj").write_text(proj.replace(
            "<DocumentationFile>Tracked.xml</DocumentationFile>",
            "<EmitCompilerGeneratedFiles>true</EmitCompilerGeneratedFiles><CompilerGeneratedFilesOutputPath>Generated</CompilerGeneratedFilesOutputPath>")
            .replace("<ItemGroup>", '<ItemGroup><Compile Remove="Generated/**" />', 1))
        fx.write("Mid/Generated/Gen/Gen.NamesGenerator/Names.g.cs", "// committed\n")
        d.commit("generated sources")
        refused("EmitCompilerGeneratedFiles", fx.co / "Mid/Generated/Gen/Gen.NamesGenerator/Names.g.cs", "GeneratedFilesOutputPath")
        d.git("rm", "-q", "-r", "--cached", "Mid/Generated")
        fx.write("Mid/Generated/.gitignore", "*\n!.gitignore\n")
        d.commit("ignored, with a tracked .gitignore in the directory")
        rc, csc, st, dev, out = d.tt()
        check("a tracked .gitignore in the generated-files directory is no compiler output", rc == 0 and "TT1001" not in out, out[-1500:])
        (fx.co / "Mid/Mid.csproj").write_text(proj)
    if part == 5:
        # CI and fork jobs: a disposable checkout, unchanged
        d.commit("back")
        for name, ci in [("CI=true", {"CI": "true"}), ("a fork pull request", {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"})]:
            d.git("checkout", "-q", "--", ".")
            d.wipe()
            shutil.rmtree(fx.gen / "local/node_modules/turbo-cache", ignore_errors=True)
            rc, csc, st, dev, out = d.tt(**ci)
            check(f"{name}: builds as before", rc == 0 and not dev and "TT1001" not in out and b"three" in doc.read_bytes(), out[-1500:])

        # no longer tracked: an ordinary ignored output again, compiled and restored incrementally
        d.git("rm", "-q", "--cached", "Mid/Tracked.xml")
        fx.write(".gitignore", "bin/\nobj/\n.turboturbo/\nTracked.xml\n")
        d.commit("docs ignored")
        source("four")
        rc, csc, st, dev, out = d.tt()
        check("ignored: Csc writes it", rc == 0 and dev and csc == 1 and b"four" in doc.read_bytes(), out[-1500:])
        source("five")
        d.tt()
        source("four")
        rc, csc, st, dev, out = d.tt()
        check("ignored: a hit replaces it", rc == 0 and csc == 0 and st["hits"] >= 1 and b"four" in doc.read_bytes(), json.dumps(st) + out[-1500:])

        # With PdbFile unset Csc derives the debug symbols path from the assembly.
        pdb = fx.co / f"Mid/obj/Release/net{fx.sdk}.0/Mid.pdb"
        pdb.write_bytes(b"owned pdb")
        d.git("add", "-f", str(pdb))
        d.commit("track default PDB")
        for label, env in [("with task", {}), ("without task", NO_TASK)]:
            pdb.write_bytes(b"owned pdb")
            source(label)
            refused(f"default PDB {label}", pdb, "PdbFile", **env)


    if part in (6, 7):
        nested_links(fx, d, proj, refused, *[("", {}), (", without tt-cache's task", NO_TASK)][part - 6])
    if part == 8:
        without_the_task(fx, d, proj, doc, source, state, refused)
    if part == 9:
        without_the_task_other_paths(fx, d, proj, doc, refused)
    if part in (10, 11):
        response_files(fx, d, proj, refused, *[("", {}), (", without tt-cache's task", NO_TASK)][part - 10])


NO_TASK = {"XDG_CACHE_HOME": "/dev/null"}                         # tt-cache's MSBuild task cannot be built: no cache, only the check


def nested_links(fx: Fx, d: Dev, proj: str, refused, how: str, env: dict):
    """CompilerGeneratedFilesOutputPath itself is ignored and no link; something below it leads to committed sources"""
    (fx.co / "Mid/Mid.csproj").write_text(proj.replace(
        "<DocumentationFile>Tracked.xml</DocumentationFile>",
        "<EmitCompilerGeneratedFiles>true</EmitCompilerGeneratedFiles><CompilerGeneratedFilesOutputPath>Fresh</CompilerGeneratedFilesOutputPath>")
        .replace("<ItemGroup>", '<ItemGroup><Compile Remove="Fresh/**" />', 1))
    fx.write(".gitignore", "bin/\nobj/\n.turboturbo/\nFresh/\n")
    fx.write("Committed/Gen.NamesGenerator/Names.g.cs", "// committed\n")
    d.commit("generated sources somewhere else")
    target, fresh = fx.co / "Committed/Gen.NamesGenerator/Names.g.cs", fx.co / "Mid/Fresh"

    def clean():
        d.wipe()
        for p in (fx.co / "Mid/Fresh", fx.gen / "local/node_modules/turbo-cache", fx.gen / ".dncache"):
            shutil.rmtree(p, ignore_errors=True)
    for name, link, to in [("<assembly> is a link", "Gen", fx.co / "Committed"),
                           ("<assembly>/<generator> is a link to a link", "Gen/Gen.NamesGenerator", fx.co / "Mid/obj/hop"),
                           ("the file is a link", "Gen/Gen.NamesGenerator/Names.g.cs", target)]:
        clean()
        (fresh / link).parent.mkdir(parents=True)
        (fresh / link).symlink_to(to)
        (fx.co / "Mid/obj").mkdir()
        (fx.co / "Mid/obj/hop").symlink_to("../../Committed/Gen.NamesGenerator")
        refused(f"clean tree, generated files: {name}{how}", target, "GeneratedFilesOutputPath", **env)

    # out of the checkout and back
    outside = fx.work / "outside"
    shutil.rmtree(outside, ignore_errors=True)
    outside.mkdir()
    clean()
    fresh.mkdir()
    (fresh / "Gen").symlink_to(outside)
    (outside / "Gen.NamesGenerator").symlink_to(target.parent)
    refused(f"clean tree, generated files: <assembly> leads out of the checkout, <generator> back into it{how}", target, "GeneratedFilesOutputPath", **env)
    (outside / "Gen.NamesGenerator").unlink()
    (outside / "many").mkdir()
    for i in range(20_001):
        (outside / f"many/{i}").touch()
    rc, csc, st, dev, out = d.tt(**env)
    check(f"too many files outside the checkout to check{how}: refused, says what to do", rc != 0 and "TT1001" in out
          and "more than 20000 entries" in out and "such as obj/" in out and not (outside / "Gen.NamesGenerator").exists(), out[-1500:])
    shutil.rmtree(outside / "many")

    # links that lead to no committed file: cycles, links to themselves, a directory outside the repository
    (outside / "unreadable").mkdir(mode=0)
    clean()
    # (in obj/: turbo itself cannot hash a tree with a link to itself)
    fx.edit("Mid/Mid.csproj", "OutputPath>Fresh<", "OutputPath>obj/Fresh<")
    fresh = fx.co / "Mid/obj/Fresh"
    (fresh / "Gen/Gen.NamesGenerator").mkdir(parents=True)
    for link, to in [("Gen/up", ".."), ("Gen/Gen.NamesGenerator/top", "../.."), ("self", "self"), ("a", "b/b"), ("b", "a/a"),
                     ("out", outside), ("dangling", "nowhere")]:
        (fresh / link).symlink_to(to)
    rc, csc, st, dev, out = d.tt(**env)
    check(f"cycles and links out of the repository{how}: builds", rc == 0 and csc == 5 and "TT1001" not in out
          and "namespace Generated" in (fresh / "Gen/Gen.NamesGenerator/Names.g.cs").read_text(), out[-1500:])
    (outside / "unreadable").chmod(0o700)


def response_files(fx: Fx, d: Dev, proj: str, refused, how: str, env: dict):
    """CompilerResponseFile: the compiler options in it can name outputs, which win over MSBuild's own"""
    (fx.co / "Mid/Mid.csproj").write_text(proj.replace("<DocumentationFile>Tracked.xml</DocumentationFile>",
                                                       "<CompilerResponseFile>Options.rsp</CompilerResponseFile>"))
    api, mine = fx.co / "Mid/Api.xml", fx.co / "Mid/My Api.xml"
    for f in (api, mine):
        f.write_text("<committed/>\n")
    fx.write("Mid/Options.rsp", "/doc:Api.xml\n")
    d.commit("a response file")
    refused(f"/doc in a response file{how}", api, "/doc in ", **env)
    # nested ones are relative to the project directory too, not to the file that names them
    fx.write("Mid/Options.rsp", '# our options\n-define:RSP @"rsp/more options.rsp"\n')
    fx.write("Mid/rsp/more options.rsp", '/nowarn:CS1591 "-DOC:../Mid/My Api.xml" # quoted\n')
    refused(f"a quoted /doc in a nested response file{how}", mine, "/doc in ", **env)
    fx.write("Mid/rsp/more options.rsp", "@Options.rsp\n")
    rc, csc, st, dev, out = d.tt(**env)
    check(f"a response file that includes itself{how}: refused with the reason", rc != 0 and "TT1001" in out and "includes itself" in out, out[-1500:])

    fx.write("Mid/rsp/more options.rsp", '/nowarn:CS1591 /doc:"obj/My Api.xml"\n')
    rc, csc, st, dev, out = d.tt(**env)
    check(f"a response file with an ignored output{how}: builds, Csc writes it", rc == 0 and "TT1001" not in out and csc >= 1
          and b"<member" in (fx.co / "Mid/obj/My Api.xml").read_bytes(), out[-1500:])
    rc, csc, st, dev, out = d.tt(**env)
    check("  then nothing to compile", rc == 0 and csc == 0, out[-1500:])
    check("  the committed files are unchanged", not d.git("status", "--porcelain", "--", "Mid/Api.xml", "Mid/My Api.xml"))

    fx.write("Mid/Options.rsp", "/doc:Api.xml\n")
    for name, ci in [("CI=true", {"CI": "true"}), ("a fork pull request", {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"})]:
        d.wipe()
        api.write_text("<committed/>\n")
        shutil.rmtree(fx.gen / "local/node_modules/turbo-cache", ignore_errors=True)
        rc, csc, st, dev, out = d.tt(**ci, **env)
        check(f"{name}{how}: the response file works as before", rc == 0 and not dev and "TT1001" not in out and b"<member" in api.read_bytes(), out[-1500:])


def without_the_task(fx: Fx, d: Dev, proj: str, doc: Path, source, state, refused):
    """no cache and no task: MSBuild still decides what is up to date, and the check is as strict as the task's"""
    source("one")
    d.plain(*NO_COMMIT)                                           # (`source` touched the file; the committed docs do not change)
    check("the committed docs are those of the sources", not d.git("status", "--porcelain"))
    for name, env in [("", NO_TASK), (" with tt-cache's task again", {}), (", and without it once more", NO_TASK)]:
        before, stamps = state(), d.stamps()
        rc, csc, st, dev, out = d.tt(**env)
        check(f"up to date, without tt-cache's task{name}: no refusal, nothing written", rc == 0 and dev and csc == 0 and "TT1001" not in out
              and state() == before and d.stamps() == stamps, out[-1500:])
    source("two")
    refused("without tt-cache's task, the sources changed", **NO_TASK)
    (fx.co / "Mid/link").symlink_to(".")
    (fx.co / "Mid/Mid.csproj").write_text(proj.replace("Tracked.xml", "link/Tracked.xml"))
    refused("without tt-cache's task, through a symlinked directory", **NO_TASK)
    (fx.co / "Mid/link").unlink()

    # an ignored output: compiled once, then up to date, whether tt-cache's task is there or not
    (fx.co / "Mid/Mid.csproj").write_text(proj.replace("Tracked.xml", "obj/Mid.xml"))
    rc, csc, st, dev, out = d.tt(**NO_TASK)
    check("without tt-cache's task, an ignored output: Csc writes it", rc == 0 and csc == 1 and b"two" in (fx.co / "Mid/obj/Mid.xml").read_bytes(), out[-1500:])
    for name, env in [("without tt-cache's task", NO_TASK), ("with it", {})]:
        rc, csc, st, dev, out = d.tt(**env)
        check(f"  then {name}: up to date", rc == 0 and csc == 0, out[-1500:])
    d.same_as_clean("without tt-cache's task", native="Mid")


def without_the_task_other_paths(fx: Fx, d: Dev, proj: str, doc: Path, refused):
    # a CoreCompile of the project's own can write when the SDK's would be up to date: it is always checked
    sdk = fx.sdk_path() / "Roslyn/Microsoft.CSharp.Core.targets"
    body = re.search(r'<Target Name="CoreCompile".*?</Target>', sdk.read_text(), re.S).group(0)
    (fx.co / "Mid/Own.targets").write_text(f'<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">{body}</Project>')
    (fx.co / "Mid/Mid.csproj").write_text(proj.replace("<DocumentationFile>", "<CustomAfterMicrosoftCommonTargets>$(MSBuildProjectDirectory)/Own.targets"
                                                       "</CustomAfterMicrosoftCommonTargets><DocumentationFile>"))
    refused("without tt-cache's task, a CoreCompile of the project's own", **NO_TASK)
    (fx.co / "Mid/Own.targets").unlink()
    (fx.co / "Mid/Mid.csproj").write_text(proj)
    d.commit("back")
    for name, ci in [("CI=true", {"CI": "true"}), ("a fork pull request", {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"})]:
        d.git("checkout", "-q", "--", ".")
        d.wipe()
        shutil.rmtree(fx.gen / "local/node_modules/turbo-cache", ignore_errors=True)
        rc, csc, st, dev, out = d.tt(**ci, **NO_TASK)
        check(f"{name} without tt-cache's task: builds as before", rc == 0 and not dev and csc == 5 and "TT1001" not in out and b"three" in doc.read_bytes(),
              out[-1500:])


def dev_controls(fx: Fx):
    print("== dotnet compile cache: developer mode, plain builds and CI")
    d = Dev(fx)
    rc, csc, st, dev, out = d.tt()
    check(f"first run: {csc} Csc", rc == 0 and csc == 5 and not dev, out[-1500:])
    # a clean run after developer runs: tt-cache's own outputs are still tt-cache's (no collision), and CI never uses developer mode
    fx.edit("Core/Calc.cs", "=> 40", "=> 42")
    sas = "sv=2023-11-03&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=dummyrw"
    rc, csc, st, dev, out = d.tt(TT_CACHE_WRITE="1", TT_CACHE_STORAGE_KEY_SECRET=sas, TT_CACHE_BUDGET="1")
    check("a developer shell with a write SAS and TT_CACHE_WRITE=1: developer mode, entries kept locally, no upload queued",
          rc == 0 and dev and st["saved"] == 1 and st["queued"] == 0 and not (fx.gen / "local/node_modules/state/dncache/upload.json").exists(),
          json.dumps(st) + out[-1500:])
    fx.edit("Core/Calc.cs", "=> 42", "=> 43")
    rc, csc, st, dev, out = d.tt(TT_CACHE_DEV="0")
    check("TT_CACHE_DEV=0: a clean build, no collision with the outputs of developer runs", rc == 0 and not dev and "COLLISION" not in out,
          out[-1500:])
    for name, ci in [("CI=true", {"CI": "true"}), ("a fork pull request", {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"}),
                     ("GitHub Actions", {"GITHUB_ACTIONS": "true", "GITHUB_EVENT_NAME": "pull_request"})]:
        rc, csc, st, dev, out = d.tt(**ci)
        check(f"{name}: never developer mode", rc == 0 and not dev and "developer mode" not in out, out[-800:])
    d.git("reset", "-q", "--hard")

    # a tree that only a plain `dotnet build` made
    d.wipe()
    n = d.plain()
    before = d.stamps()
    rc, csc, st, dev, out = d.tt()
    check(f"after a plain build ({n} Csc) at this commit: {csc} Csc, nothing rewritten", rc == 0 and dev and csc == 0
          and counts(st) == (5, 0, 0, 0) and d.stamps() == before, json.dumps(st) + out[-1500:])
    fx.edit("App/Program.cs", '"v1"', '"v3"')
    rc, csc, st, dev, out = d.tt()
    check(f"  an edit on top of it: {csc} Csc", rc == 0 and csc == 1 and st["uptodate"] == 4 and fx.run_app().endswith("v3"), json.dumps(st))
    check(f"  a plain build after that: {(n := d.plain())} Csc", n == 0)
    d.commit("three")
    rc, csc, st, dev, out = d.tt()
    rc2, csc2, st2, _, _ = d.tt()
    check(f"  a new commit: {csc} Csc once, then {csc2}", rc == 0 and rc2 == 0 and csc2 == 0 and st2["uptodate"] == 5, json.dumps(st))
    d.same_as_clean("after a plain build")


def dev_reuse(fx: Fx, how: str, part: int):
    """developer mode runs in MSBuild processes that outlive the build.  server: one process (the MSBuild server, one processor) builds
    every project in every run, so anything the cache task remembered from an earlier build would show.  worker: the reused worker
    nodes of `dotnet build` without the server, next to a new main process per run (SDK 9 and 10.0.1xx: none, each run starts and ends its own)"""
    print(f"== dotnet compile cache: developer mode, reused MSBuild processes ({how}, part {part})")
    server = how == "server"
    fx.env.update(DOTNET_CLI_USE_MSBUILD_SERVER="1" if server else "0", DOTNET_PROCESSOR_COUNT="1" if server else "4",
                  MSBUILDNODELIMITOFFSET="1000")   # or a node retires when the machine runs more `dotnet` processes than processors
    d = Dev(fx)
    sys.path.insert(0, str(TT / "tt-gen"))
    import stage
    stays = server or stage.nodes_cross_sessions(fx.dotnet("--version").stdout.strip())   # else only from the same login session
    ext = fx.work / "ext"                                         # a file outside the repo: digests of those are remembered during a build
    shutil.rmtree(ext, ignore_errors=True)
    ext.mkdir()
    (ext / "data.txt").write_text("DATA-1")
    fx.edit("App/App.csproj", "</Project>", f'<ItemGroup><EmbeddedResource Include="{ext}/data.txt" LogicalName="data" /></ItemGroup></Project>')
    d.commit("ext")

    def pids():
        return {f.stem for f in (fx.gen / "local/node_modules/state/dncache/events").glob("*.log") if f.stem.isdigit()}

    shared = []                                                   # per run: did it use a process that was there before?

    def tt(tool=None, co=None, **env):
        home = d.co
        d.co, fx.co, fx.gen = co or home, co or home, (co or home) / ".turboturbo"
        try:
            if tool and (g := d.run([str(tool), "gen"])).returncode:
                raise RuntimeError(g.stdout + g.stderr)
            d.log.unlink(missing_ok=True)
            before = {str(p) for p in fx.nodes()}
            r = d.run([str(tool or TT / "bin/tt-cache"), "run", "build"], **env)
            sys.path.insert(0, str(TT / "tt-gen"))
            import dncache
            shared.append(bool(pids() & before))
            if r.returncode:                                      # most runs below check it; a setup run that failed explains what follows
                why = next((ln.strip()[:300] for ln in r.stdout.splitlines() if "error" in ln.lower()), r.stdout[-1500:])
                print(f"  (tt-cache run: exit {r.returncode}: {why})")
            return r.returncode, d.csc(), dncache.stats(fx.gen), pids(), r.stdout + r.stderr, fx.run_app()
        finally:
            d.co, fx.co, fx.gen = home, home, home / ".turboturbo"

    d.run([str(TT / "bin/tt-cache"), "gen"])
    fx.stop_nodes()
    rc, csc, st, first, out, app = tt()
    check(f"first run, clean tree: {csc} Csc, no MSBuild process is left", rc == 0 and csc == 5 and not fx.nodes(), out[-1500:])
    rc, csc, st, one, out, app = tt()
    one &= {str(p) for p in fx.nodes()}
    check(f"second run: nothing compiles, {len(one)} MSBuild process(es) stay and tt-cache does not wait for them", rc == 0 and csc == 0
          and (len(one) == 1 if server else bool(one) == stays) and "killing" not in out, f"{one} {fx.nodes()} {out[-1500:]}")

    def reused(r):
        # on a busy machine MSBuild can give up on a node and start another: one run may reuse none, which is checked over all runs
        return r[3] == one if server else stays or not {int(p) for p in r[3]} & fx.nodes()

    def same(name, r, ok):
        check(f"{name} ({'reused' if shared[-1] else 'not reused'})", r[0] == 0 and reused(r) and ok, f"pids {r[3]}, was {one}; {r[1]} Csc; {json.dumps(r[2])} {r[4][-1200:]}")

    (dev_reuse_edits if part == 1 else dev_reuse_others)(fx, d, tt, same, one, ext)
    n = sum(shared)
    check(f"{n} of {len(shared)} runs used an MSBuild process of an earlier one", n >= 3 if stays else n == 0, str(shared))


def dev_reuse_edits(fx: Fx, d: Dev, tt, same, one, ext):
    fx.edit("Core/Calc.cs", "=> 40", "=> 41")
    r = tt()
    same(f"edit: {r[1]} Csc", r, r[1] == 1)
    d.same_as_clean("edit")
    fx.edit("Core/Calc.cs", "=> 41", "=> 40")
    r = tt()
    same(f"undo: {r[1]} Csc, {r[2]['hits']} hit", r, r[1] == 0 and r[2]["hits"] == 1)
    d.same_as_clean("undo")

    # the same size and time, other content: only a digest from an earlier build would call it the same file
    prog, t = fx.co / "App/Program.cs", (ext / "data.txt").stat()
    prog.touch()
    tt()
    (ext / "data.txt").write_text("DATA-2")
    os.utime(ext / "data.txt", ns=(t.st_atime_ns, t.st_mtime_ns))
    prog.touch()
    r = tt()
    dll = next((fx.co / "App/bin").rglob("App.dll")).read_bytes()
    same(f"a file outside the repo changed behind its timestamp: {r[1]} Csc, the new content is in", r, r[1] == 1 and b"DATA-2" in dll)

    # a broken compile, then the fix
    fx.edit("App/Program.cs", '"v1"', '"v1')
    r = tt()
    check("a compile error fails the run", r[0] != 0, r[4][-800:])
    d.git("checkout", "-q", "App/Program.cs")
    fx.edit("App/Program.cs", '"v1"', '"v7"')
    r = tt()
    same(f"and the fix builds: {r[1]} Csc", r, r[1] == 1 and r[5].endswith("v7"))
    d.git("checkout", "-q", "App/Program.cs")
    tt()

    # whose file it is can change between builds
    ignore = (fx.co / ".gitignore").read_text()
    fx.write(".gitignore", ignore + "Mid/Mid.xml\n")
    fx.edit("Mid/Mid.csproj", "<GenerateDocumentationFile>true</GenerateDocumentationFile>", "<DocumentationFile>Mid.xml</DocumentationFile>")
    tt()
    fx.edit("Mid/Mid.cs", "<summary>m<", "<summary>n<")
    tt()
    fx.edit("Mid/Mid.cs", "<summary>n<", "<summary>m<")
    r = tt()
    same("an ignored output is restored", r, r[1] == 0 and r[2]["hits"] == 1)
    fx.write(".gitignore", ignore)
    fx.edit("Mid/Mid.cs", "<summary>m<", "<summary>n<")
    r = tt()
    same("no longer ignored, so the user's: left to MSBuild", r, r[2]["hits"] == 0 and any("is yours" in x for x in r[2]["reasons"]))
    d.git("add", "Mid/Mid.xml")
    was = (fx.co / "Mid/Mid.xml").read_bytes()
    fx.edit("Mid/Mid.cs", "<summary>n<", "<summary>m<")
    r = tt()
    check("now git-tracked: refused before it is written", r[0] != 0 and "TT1001" in r[4] and (fx.co / "Mid/Mid.xml").read_bytes() == was,
          r[4][-1200:])


def dev_reuse_others(fx: Fx, d: Dev, tt, same, one, ext):
    # a remote that fails twice counts as down for one run, not for the life of the process
    from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
    import threading
    asked = []

    class Failing(BaseHTTPRequestHandler):
        def do_GET(self):
            dotnet = "/dotnet/" in self.path
            if dotnet:
                asked.append(self.path.split("?")[0])
            self.send_response(500 if dotnet else 200 if "comp=list" in self.path else 404)      # the storage is up when the run starts
            self.send_header("Content-Length", "0")
            self.end_headers()
        do_HEAD = do_GET

        def log_message(self, *a):
            pass
    srv = ThreadingHTTPServer(("127.0.0.1", 0), Failing)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    sas = "sv=2023-11-03&sp=rl&se=2999-01-01T00%3A00%3A00Z&sig=dummyro"
    for n in (1, 2):
        job = fx.work / f"job{n}"
        shutil.rmtree(job, ignore_errors=True)
        job.mkdir(mode=0o700)
        fx.edit("Core/Calc.cs", "=> 40" if n == 1 else "=> 51", f"=> {50 + n}")
        asked.clear()
        r = tt(TT_CACHE_STORAGE_READ_KEY_SECRET=sas, TT_CACHE_JOB_DIR=str(job), TT_CACHE_STORAGE_URL=f"http://127.0.0.1:{srv.server_port}/cache")
        same(f"failing remote, run {n}: asked for both keys of the project, then compiled", r, r[1] == 1 and len(asked) == 2)
    srv.shutdown()
    d.git("reset", "-q", "--hard")
    tt()

    # another checkout, then this one again
    two = fx.work / "checkout2"
    shutil.rmtree(two, ignore_errors=True)
    shutil.copytree(fx.co, two, symlinks=True)
    prog2 = two / "App/Program.cs"
    prog2.write_text(prog2.read_text().replace('"v1"', '"w2"'))
    r = tt(co=two)
    same("another checkout", r, r[5].endswith("w2"))
    r = tt()
    same(f"this one again: {r[1]} Csc", r, r[1] == 0 and r[2]["uptodate"] == 5 and r[5].endswith("v1"))

    # another tt-cache version: its own task is loaded, next to the old one
    tool = fx.work / "tt2"
    shutil.rmtree(tool, ignore_errors=True)
    for x in ("bin", "tt-cache", "tt-gen", "tt-dotnet"):
        shutil.copytree(TT / x, tool / x, ignore=shutil.ignore_patterns("test", "__pycache__"))
    (tool / "libexec").mkdir()
    (tool / "libexec/tt-cache").symlink_to(SERVICE)
    src = tool / "tt-dotnet/TtCompileCache.cs"
    text = src.read_text()
    assert text.count('"compiled-after-hit" : "compiled")') == 1
    src.write_text(text.replace('"compiled-after-hit" : "compiled")', '"compiled-after-hit" : "compiled", "tool2")'))

    def tools():
        return ["tool2" in ln for f in (fx.gen / "local/node_modules/state/dncache/events").glob("*.log") for ln in f.read_text().splitlines() if "\tcompiled\t" in ln]
    fx.edit("Core/Calc.cs", "=> 40", "=> 44")
    r = tt(tool=tool / "bin/tt-cache")
    same("another tt-cache version: its own task runs, no entry of the old one is used", r, r[1] == 1 and tools() == [True])
    fx.edit("Core/Calc.cs", "=> 44", "=> 45")
    r = tt(tool=TT / "bin/tt-cache")
    same("and back", r, r[1] == 1 and tools() == [False])
    d.git("reset", "-q", "--hard")
    tt()

    # a plain build in between, in the same process
    fx.edit("Core/Calc.cs", "=> 40", "=> 46")
    p = d.run(["dotnet", "build", "All.sln", "-c", "Release", *NO_COMMIT])
    r = tt()
    same(f"after a plain build: {r[1]} Csc", r, p.returncode == 0 and r[1] == 0)
    d.same_as_clean("after a plain build", native="Core")

    # CI and a clean local build never use or leave such a process
    alive = fx.nodes()
    d.wipe()
    for name, env in (("CI", {"CI": "true"}), ("TT_CACHE_DEV=0", {"TT_CACHE_DEV": "0"}), ("node reuse switched off by the user", {"MSBUILDDISABLENODEREUSE": "1", "DOTNET_CLI_USE_MSBUILD_SERVER": "0"})):
        fx.edit("Core/Calc.cs", "public static int Base() =>", "public static int Base() =>  ")
        r = tt(**env)
        for _ in range(50):                                       # they exit by themselves right after the build
            if fx.nodes() <= alive:
                break
            time.sleep(0.1)
        check(f"{name}: MSBuild processes of its own, gone afterwards", r[0] == 0 and r[3] and not r[3] & one and fx.nodes() <= alive,
              f"rc {r[0]} {r[3]} {one} {fx.nodes() - alive} {r[4][-800:]}")


class Mock:
    """tt-cache/test/mock-blob.py on a free local port, with its own dummy tokens"""

    def __init__(self, work: Path):
        import socket
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port = s.getsockname()[1]
        self.url, self.log = f"http://127.0.0.1:{port}", work / "mock.log"
        self.ro, self.rw = work / "ro.settings", work / "rw.settings"
        ro = "TT_CACHE_STORAGE_READ_KEY_SECRET=sv=2023-11-03&sp=rl&se=2999-01-01T00%3A00%3A00Z&sig=dummyro\n"
        self.ro.write_text(ro)
        self.rw.write_text(ro + "TT_CACHE_STORAGE_KEY_SECRET=sv=2023-11-03&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=dummyrw\n")
        self.proc = subprocess.Popen([sys.executable, str(TT / "tt-cache/test/mock-blob.py"), str(port), str(self.log)])
        for _ in range(100):
            try:
                self.blobs()
                break
            except OSError:
                time.sleep(0.05)

    def blobs(self) -> list[str]:
        import urllib.request
        return [b for b in json.loads(urllib.request.urlopen(self.url + "/__stat").read()) if b.startswith("dotnet/")]

    def storage(self, writer: bool) -> dict:
        return {"TT_CACHE_STORAGE_PROVIDER": "azure", "TT_CACHE_STORAGE_URL": f"{self.url}/cache", "TT_CACHE_STORAGE_FILE": str(self.rw if writer else self.ro)}

    def ci(self, fx: Fx, job: str, writer: bool) -> dict:
        """the settings of this run, with those from its cache service"""
        d = fx.work / job
        shutil.rmtree(d, ignore_errors=True)
        d.mkdir(mode=0o700)
        e = {**self.storage(writer), "TT_CACHE_JOB_DIR": str(d), **({"TT_CACHE_WRITE": "1", "TF_BUILD": "True"} if writer else {})}
        return {**e, **service_env(fx, {**fx.env, **e})}

    def save(self, fx: Fx, env: dict) -> str:
        return upload(fx, {**fx.env, **env})


WHERE = "[System.Runtime.CompilerServices.CallerFilePath] string p = \"\""
NET = '<Project Sdk="{sdk}"><PropertyGroup><TargetFramework>{tfm}</TargetFramework><ImplicitUsings>enable</ImplicitUsings>{props}</PropertyGroup>{items}</Project>\n'


# name -> (SDK, properties, items, sources, why tt-cache ties it to the checkout's path: "" = it does not)
def kinds(sdk: str) -> dict:
    ref = lambda *n: "<ItemGroup>" + "".join(f'<ProjectReference Include="../{x}/{x}.csproj" />' for x in n) + "</ItemGroup>"
    web, lib = "Microsoft.NET.Sdk.Web", "Microsoft.NET.Sdk"
    exe = "<OutputType>Exe</OutputType>"
    return {
        "Plain": (lib, "<GenerateDocumentationFile>true</GenerateDocumentationFile><NoWarn>$(NoWarn);CS1591</NoWarn>", "",
                  {"P.cs": "namespace Plain; /// <summary>p</summary>\npublic static class P { public static int V() => 1; }\n"}, ""),
        "Content": (lib, "", '<ItemGroup><PackageReference Include="TtSource" Version="1.0.0" /></ItemGroup>',
                    {"C.cs": "namespace Content; public static class C { public static int V() => TtSource.S.V(); }\n"}, ""),
        "SdkGen": (lib, "<AllowUnsafeBlocks>true</AllowUnsafeBlocks><EnableConfigurationBindingGenerator>true</EnableConfigurationBindingGenerator>"
                   "<InterceptorsNamespaces>$(InterceptorsNamespaces);Microsoft.Extensions.Configuration.Binder.SourceGeneration</InterceptorsNamespaces>",
                   '<ItemGroup><FrameworkReference Include="Microsoft.AspNetCore.App" /></ItemGroup>',
                   {"G.cs": """using System.Runtime.InteropServices; using System.Text.Json.Serialization; using System.Text.RegularExpressions;
using Microsoft.Extensions.Configuration; using Microsoft.Extensions.Logging; using Microsoft.Extensions.Options;
namespace SdkGen;
public class Opt { [System.ComponentModel.DataAnnotations.Required] public string? Name { get; set; } }
[JsonSerializable(typeof(Opt))] public partial class Ctx : JsonSerializerContext { }
[OptionsValidator] public partial class OptValidator : IValidateOptions<Opt> { }
public static partial class G
{
    [GeneratedRegex("a+b")] public static partial Regex R();
    [LoggerMessage(1, LogLevel.Information, "hi {n}")] public static partial void Hi(ILogger l, int n);
    [LibraryImport("libc")] internal static partial int getpid();
    public static Opt? Bind(IConfiguration c) => c.Get<Opt>();
}
"""}, ""),
        "Web": (web, "<EnableRequestDelegateGenerator>true</EnableRequestDelegateGenerator>", "",
                {"W.cs": 'var a = WebApplication.CreateBuilder(args).Build(); a.MapGet("/x/{q}", (int q) => q + 1); a.Run();\n'}, ""),
        "Views": (web, "", "", {"V.cs": "var b = WebApplication.CreateBuilder(args); b.Services.AddRazorPages(); b.Build().Run();\n",
                                "Pages/Index.cshtml": "@page\n@{ var t = 1; }\n<p>@t</p>\n"}, "Razor files"),
        "Own": (lib, "", '<ItemGroup><ProjectReference Include="../Gen/Gen.csproj" OutputItemType="Analyzer" ReferenceOutputAssembly="false" />'
                         '<AdditionalFiles Include="names.txt" /></ItemGroup>',
                {"O.cs": "namespace Own; public static class O { public static string V() => Generated.Names.All; }\n", "names.txt": "alpha\n"},
                "Gen.dll is an analyzer or source generator"),
        "PkgIdle": (lib, "", '<ItemGroup><PackageReference Include="TtGen" Version="1.0.0" /></ItemGroup>', {"J.cs": "public static class J { }\n"},
                    "TtGen.dll is an analyzer or source generator"),
        "PkgUsed": (lib, "", '<ItemGroup><PackageReference Include="TtGen" Version="1.0.0" /><AdditionalFiles Include="names.txt" /></ItemGroup>',
                    {"H.cs": "namespace PkgUsed; public static class H { public static string V() => Pkg.Hash.Text; }\n", "names.txt": "x\n"},
                    "TtGen.dll is an analyzer or source generator"),
        "PkgNoPdb": (lib, "<DebugType>none</DebugType>", '<ItemGroup><PackageReference Include="TtGen" Version="1.0.0" /></ItemGroup>',
                     {"B.cs": "public static class B { }\n"}, "TtGen.dll is an analyzer or source generator"),
        "Caller": (lib, "", "", {"C.cs": "namespace Caller; public static class C { public static string Here(" + WHERE + ") => p; }\n"},
                   "[CallerFilePath] in C.cs"),
        "CallerUser": (lib, "", ref("Caller"), {"U.cs": "namespace CallerUser; public static class U { public static string V() => Caller.C.Here(); }\n"},
                       "uses Here"),
        "CallerIdle": (lib, "", ref("Caller"), {"I.cs": "namespace CallerIdle; public static class I { public static int V() => 3; }\n"}, ""),
        "Frames": (lib, "", "", {"F.cs": "using System.Diagnostics; namespace Frames; public static class F { [System.Runtime.CompilerServices.MethodImpl("
                                         "System.Runtime.CompilerServices.MethodImplOptions.NoInlining)] public static string? Of(int n) => "
                                         "new StackTrace(true).GetFrame(n)!.GetFileName(); }\n"}, "a source reads paths from stack frames"),
        "FramesUser": (lib, "", ref("Frames"), {"X.cs": "namespace FramesUser; public static class X { [System.Runtime.CompilerServices.MethodImpl("
                                                        "System.Runtime.CompilerServices.MethodImplOptions.NoInlining)] public static string? V() => Frames.F.Of(1); }\n"},
                       "Frames.dll reads source paths"),
        "Embedded": (lib, "<DebugType>embedded</DebugType>", "", {"E.cs": "public static class E { public static int V() => 4; }\n"}, ""),
        "EmbedAll": (lib, "<EmbedAllSources>true</EmbedAllSources>", "", {"A.cs": "public static class A { public static int V() => 5; }\n"}, ""),
        "UserMap": (lib, "<PathMap>$(MSBuildThisFileDirectory)../=/mine/</PathMap>".replace("$(MSBuildThisFileDirectory)../", "$(FixtureRoot)"), "",
                    {"M.cs": "namespace UserMap; public static class M { static string W(" + WHERE + ") => p; public static string V() => W(); }\n"}, ""),
        "UserPart": (lib, "<PathMap>$(MSBuildProjectDirectory)/=/part/</PathMap>", "", {"Q.cs": "public static class Q { }\n"},
                     "own PathMap does not cover"),
        "Det": (lib, "<DeterministicSourcePaths>true</DeterministicSourcePaths>", '<ItemGroup><SourceRoot Include="$(FixtureRoot)" /></ItemGroup>',
                {"D.cs": "public static class D { }\n"}, ""),
        "Link": (lib, "", '<Target Name="L" BeforeTargets="CoreCompile"><WriteLinesToFile File="$(IntermediateOutputPath)l.json" Overwrite="true" '
                          "Lines=\"{&quot;documents&quot;:{&quot;$(FixtureRoot)*&quot;:&quot;https://example.invalid/*&quot;}}\" /><PropertyGroup>"
                          "<SourceLink>$(MSBuildProjectDirectory)/$(IntermediateOutputPath)l.json</SourceLink></PropertyGroup></Target>",
                 {"K.cs": "public static class K { }\n"}, "the SourceLink file"),
        "Line": (lib, "", "", {"N.cs": "public static class N {\n#line 1 \"@A@/grammar.y\"\n public static int V() => 6; }\n"}, "N.cs names the path"),
        "LineUp": (lib, "", "", {"B.cs": "public static class B {\n#line 1 \"../../up.y\"\n public static int V() => 6; }\n"}, "a path that can leave the checkout"),
        # identifiers as C# lets one write them: escapes, and invisible characters that do not count
        "Escape": (lib, "", "", {"E.cs": "public static class E { public static string V(" + WHERE.replace("CallerF", "Caller\\u0046") + ") => p; }\n"},
                   "[CallerFilePath] in E.cs"),
        "EscapeLong": (lib, "", "", {"E.cs": "public static class E { public static string V(" + WHERE.replace("CallerF", "Caller\\U00000046") + ") => p; }\n"},
                       "[CallerFilePath] in E.cs"),
        "Invisible": (lib, "", "", {"E.cs": "public static class E { public static string V(" + WHERE.replace("CallerF", "Caller\u200dF") + ") => p; }\n"},
                      "[CallerFilePath] in E.cs"),
        "EscapeUser": (lib, "", ref("Caller"), {"U.cs": "public static class U { public static string V() => Caller.C.H\\u0065re(); }\n"}, "uses Here"),
        "EscapeFrames": (lib, "", "", {"F.cs": "public static class F { public static string? V() => new System.Diagnostics.StackTrace(true)"
                                               ".GetFr\\u0061me(0)!.GetFile\\u004eame(); }\n"}, "a source reads paths from stack frames"),
        "Unicode": (lib, "", "", {"N.cs": "public static class N { public static string V() => \"h\\u0065llo \u00e9\"; }\n"}, ""),
        "GenEmit": (lib, "<EmitCompilerGeneratedFiles>true</EmitCompilerGeneratedFiles>",
                    '<ItemGroup><PackageReference Include="Microsoft.CodeAnalysis.CSharp" Version="4.0.0" PrivateAssets="all" /></ItemGroup>',
                    {"R.cs": "using Microsoft.CodeAnalysis; [Generator] public sealed class R : ISourceGenerator { public void Initialize("
                             "GeneratorInitializationContext c) { } public void Execute(GeneratorExecutionContext c) { } }\n"}, ""),
        "EmitUser": (lib, "", '<ItemGroup><ProjectReference Include="../GenEmit/GenEmit.csproj" OutputItemType="Analyzer" ReferenceOutputAssembly="false" />'
                              "</ItemGroup>", {"Y.cs": "public static class Y { }\n"}, "GenEmit.dll is an analyzer or source generator"),
        "OptOut": (lib, "<TtPathMap>false</TtPathMap>", "", {"T.cs": "public static class T { }\n"}, "TtPathMap=false"),
        "Outside": (lib, "", '<ItemGroup><Compile Include="$(FixtureRoot)../$(OutsideDir)/z.cs" Link="z.cs" /></ItemGroup>', {}, ""),
        "Show": (lib, exe, ref("CallerUser", "CallerIdle", "FramesUser", "UserMap", "Content"),
                 {"S.cs": "Console.WriteLine(string.Join(\"|\", CallerUser.U.V(), FramesUser.X.V(), UserMap.M.V(), CallerIdle.I.V(), Content.C.V()));\n"},
                 "Frames.dll reads source paths"),
    }


# adds source only when there is a names.txt, and then a digest of its full path: nothing in the outputs names the checkout, and they differ
PKG_GEN = """using System.Linq; using Microsoft.CodeAnalysis;
[Generator] public sealed class PathGenerator : ISourceGenerator
{
    public void Initialize(GeneratorInitializationContext context) { }
    public void Execute(GeneratorExecutionContext context)
    {
        foreach (var f in context.AdditionalFiles.Where(f => f.Path.EndsWith("names.txt")))
            context.AddSource("Hash.g.cs", "namespace Pkg { static class Hash { public const string Text = \\"" + f.Path.Aggregate(7, (h, c) => h * 31 + c) + "\\"; } }");
    }
}
"""


def roots_kinds(fx: Fx):
    """a CI writer at one path, a developer at another, each with its own NuGet folder: what is shared is byte for byte what a plain
    build at the reader's path makes with the same flags, and a project that can tell where it is built is compiled there"""
    print("== dotnet compile cache: one entry for every checkout path, by kind of project")
    import zipfile
    work, K = fx.work, kinds(fx.sdk)
    mock = Mock(work)
    feed = work / "feed"
    feed.mkdir(exist_ok=True)
    with zipfile.ZipFile(feed / "TtSource.1.0.0.nupkg", "w") as z:
        z.writestr("TtSource.nuspec", '<?xml version="1.0"?><package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd"><metadata><id>TtSource'
                                      '</id><version>1.0.0</version><authors>t</authors><description>t</description><contentFiles><files include="cs/any/S.cs" '
                                      'buildAction="Compile" /></contentFiles></metadata></package>')
        z.writestr("contentFiles/cs/any/S.cs", "namespace TtSource; internal static class S { public static int V() => 7; }\n")

    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    fx.co.mkdir(exist_ok=True)
    sdk_dir = fx.sdk_path()
    (work / "PathGenerator.cs").write_text(PKG_GEN)
    roslyn = sdk_dir / "Roslyn/bincore"
    fx.dotnet("exec", str(roslyn / "csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic", f"-out:{work / 'TtGen.dll'}",
              *(f"-r:{r}" for r in dncache.ref_pack(sdk_dir)), f"-r:{roslyn / 'Microsoft.CodeAnalysis.dll'}", str(work / "PathGenerator.cs"))
    with zipfile.ZipFile(feed / "TtGen.1.0.0.nupkg", "w") as z:
        z.writestr("TtGen.nuspec", '<?xml version="1.0"?><package xmlns="http://schemas.microsoft.com/packaging/2013/05/nuspec.xsd"><metadata><id>TtGen</id>'
                                   '<version>1.0.0</version><authors>t</authors><description>t</description></metadata></package>')
        z.write(work / "TtGen.dll", "analyzers/dotnet/cs/TtGen.dll")

    def make(co: str, nuget: str, tool=None) -> Fx:
        f = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / nuget) + "/", OutsideDir="outside-" + co))
        f.co, f.gen, f.projects = work / co, work / co / ".turboturbo", [*K, "Gen"]
        f.tool = tool or f.tool
        shutil.rmtree(f.co, ignore_errors=True)
        base = files(fx.sdk)
        for rel in ("Gen/Gen.csproj", "Gen/NamesGenerator.cs"):
            f.write(rel, base[rel])
        f.write("../outside-" + co + "/z.cs", "public static class Z { }\n")
        f.write("nuget.config", f'<configuration><packageSources><add key="t" value="{feed}" /></packageSources></configuration>\n')
        f.write("Directory.Build.props", "<Project><PropertyGroup><FixtureRoot>$(MSBuildThisFileDirectory)</FixtureRoot></PropertyGroup></Project>\n")
        f.write("Directory.Build.targets", "<Project><PropertyGroup Condition=\"$([System.String]::new(';$(TT_CACHE_E2E_MAP);').Contains(';$(MSBuildProjectName);'))\">"
                                           "<PathMap>$(NuGetPackageRoot)=/_1/,$(FixtureRoot)=/_/</PathMap></PropertyGroup></Project>\n")
        for name, (sdk, props, items, sources, _) in K.items():
            f.write(f"{name}/{name}.csproj", NET.format(sdk=sdk, tfm=f"net{fx.sdk}.0", props=props, items=items))
            for rel, text in sources.items():
                f.write(f"{name}/{rel}", text.replace("@A@", str(work / "checkout")))
        f.dotnet("new", "sln", "-n", "All", "--format", "sln")
        f.dotnet("sln", "All.sln", "add", *[f"{p}/{p}.csproj" for p in f.projects])
        # (the SDK writes the files' times into its static web asset lists: they differ between any two builds)
        f.outputs = lambda: {k: v for k, v in Fx.outputs(f).items() if ".staticwebassets." not in k}
        return f

    def show(f: Fx) -> list[str]:
        dll = next((f.co / "Show/bin").rglob("Show.dll"))
        return subprocess.run([*f.tool, "dotnet", str(dll)], capture_output=True, text=True, env=f.env).stdout.strip().split("|")

    def reasons() -> dict:
        return {Path(ln.split("\t")[0].split("|")[0]).stem: ln.split("\t")[2] for p in (b.gen / "local/node_modules/state/dncache/events").glob("*.log")
                for ln in p.read_text().splitlines() if ln.split("\t")[1] == "path-bound"}

    def status(f: Fx) -> dict:
        return {Path(ln.split("\t")[0].split("|")[0]).stem: ln.split("\t")[1] for p in (f.gen / "local/node_modules/state/dncache/events").glob("*.log")
                for ln in p.read_text().splitlines() if ln.split("\t")[1] in ("hit", "miss", "uncached")}

    # `checkout-2`: its path starts with the writer's, which must not count as the same folder
    a, b = make("checkout", "nuget-a"), make("checkout-2", "dev/packages")
    try:
        own_map = {"UserMap", "Det"}
        never = {"GenEmit"}                                              # uncached (and not mapped: it has the analyzers of CodeAnalysis.CSharp)
        free = {n for n, k in K.items() if not k[4]}
        ci = mock.ci(a, "job-a", True)
        rc, csc, st, sec = a.build(local=Path(ci["TT_CACHE_DNCACHE_DIR"]), extra_env=ci)
        check(f"CI writer at {a.co.name}: {csc} Csc, {st['saved']} entries [{sec:.1f}s]",
              rc == 0 and csc == len(K) + 1 and st["queued"] == st["saved"] == csc - len(never), json.dumps(st))
        out_a, shown = a.outputs(), show(a)
        mock.save(a, ci)
        check("  uploaded", len(mock.blobs()) == csc - len(never), str(len(mock.blobs())))
        mapped = free - own_map - never
        a.mapped = ";".join(mapped)
        a.build(cache=False)
        diff = sorted(k for k, v in a.outputs().items() if out_a.get(k) != v)
        check(f"  {len(out_a)} output files byte-identical to a plain build there with the same PathMap", not diff and show(a) == shown, str(diff[:8]))

        # Line names the writer's checkout: here its path is only absolute.  Outside's source has another path here
        fresh = work / "local-b"
        shutil.rmtree(fresh, ignore_errors=True)
        dev = mock.ci(b, "job-b", False)
        mock.log.write_text("")
        rc, csc, st, sec = b.build(local=fresh, extra_env=dev)
        got, shown_b, stat = b.outputs(), show(b), status(b)
        hits = {n for n, s in stat.items() if s == "hit"}
        check(f"developer at {b.co.name}, other NuGet folder: {st['remote_hits']} hits from CI's entries, {csc} Csc [{sec:.1f}s]",
              rc == 0 and hits == free - {"Outside"} - never and st["remote_hits"] == len(hits) and csc == len(K) + 1 - len(hits),
              f"hits {sorted(hits)}\nwant {sorted(free - {'Outside'} - never)}\n{json.dumps(st)}")
        why = reasons()
        for n, k in K.items():
            if n != "Line":
                check(f"  {n}: {'for any path' if not k[4] else 'tied to its path: ' + why.get(n, '-')}", (k[4] in why.get(n, "-")) if k[4] else n not in why, why.get(n, "-"))
        check("  it wrote nothing to the remote", "PUT" not in mock.log.read_text() and "not a writer" in mock.save(b, dict(dev, TT_CACHE_WRITE="1")))
        b.mapped = ";".join(mapped)
        b.build(cache=False)
        want = b.outputs()
        diff = sorted(k for k in set(got) | set(want) if got.get(k) != want.get(k))
        check(f"  {len(got)} output files byte-identical to a plain build at this path with the same PathMap", not diff and len(got) > 80, str(diff[:8]))
        check(f"  the program prints this checkout's paths: {shown_b}", shown_b == show(b) and shown_b[:3] == [
            f"{b.co}/CallerUser/U.cs", f"{b.co}/FramesUser/X.cs", "/mine/UserMap/M.cs"] and shown_b[3:] == ["3", "7"])
        rc, csc, st, _ = b.build(local=fresh, extra_env=dev)
        check(f"  again: every project that can hits ({csc} Csc), outputs the same", rc == 0 and csc == len(never) and b.outputs() == got, json.dumps(st))
        out = [k for k, v in got.items() if k.split("/")[0] in hits and k.endswith(".dll") and f"/{k.split('/')[0]}.dll" in k and out_a.get(k) != v]
        check("  the assemblies of both checkouts are the same files", not out, str(out[:5]))

        # TT_CACHE_OFF=1 (tt-cache verify's rebuild) has the PathMap of a cached run
        rc, csc, _, _ = b.build(local=fresh, extra_env={"TT_CACHE_OFF": "1"})
        diff = sorted(k for k, v in b.outputs().items() if got.get(k) != v)
        check(f"  TT_CACHE_OFF=1: {csc} Csc, the same bytes", rc == 0 and csc == len(K) + 1 and not diff, str(diff[:8]))
    finally:
        mock.proc.kill()


UP = "../../writer/generated.y"


# name -> (what stands above the one statement of the source, properties, what another checkout gets: "bound", "hit", "miss" = its inputs differ)
def line_kinds(work: Path) -> dict:
    embed = "<EmbedAllSources>true</EmbedAllSources>"
    return {
        "Up": (f'#line 10 "{UP}"', "", "bound"),
        "UpSpan": (f'#line (1, 2) - (3, 4) 5 "{UP}"', "", "bound"),
        "UpSpanShort": (f'#line (1, 2) - (3, 4) "{UP}"', "", "bound"),
        "UpSpaces": (f'\t #  line   10\t"{UP}"  // c\r', "", "bound"),
        "UpUnicodeSpace": (f'\u00a0#\u2003line\u00a010 "{UP}"', "", "bound"),
        "UpUnicodeNewline": (f'// c\u2028#line 10 "{UP}"', "", "bound"),
        "UpUtf16": (f'#line 10 "{UP}"', "", "bound"),
        "UpChecksum": (f'#pragma checksum "{UP}" "{{406EA660-64CF-4C82-B6F0-42D48172A799}}" "ab"', "", "bound"),
        "UpLater": (f'#line 10 "sub/a.y"\n_ = 1;\n#line 10 "sub/../../../writer/generated.y"', "", "bound"),
        "UpNoPdb": (f'#line 10 "{UP}"', "<DebugType>none</DebugType>", "bound"),        # no output can tell a check of the result anything
        "UpEmbeddedPdb": (f'#line 10 "{UP}"', "<DebugType>embedded</DebugType>", "bound"),
        "Absolute": (f'#line 10 "{work}/./writer//generated.y"', "", "bound"),            # not the checkout's path as tt-cache knows it
        "Backslash": ('#line 10 "..\\a.y"', "", "bound"),
        "OwnMap": (f'#line 10 "{UP}"', "<PathMap>$(FixtureRoot)=/mine/</PathMap>", "bound"),
        "PackageMap": ('#line 10 "../../writer/pk/a.y"', "<PathMap>$(NuGetPackageRoot)=/_1/,$(FixtureRoot)=/_/</PathMap>", "bound"),
        "Inside": ('#line 10 "../shared/a.y"', "", "hit"),
        "InsideSpan": ('#line (1, 2) - (3, 4) 5 "./sub/../a.y"', "", "hit"),
        "InsideChecksum": ('#pragma checksum "a.y" "{406EA660-64CF-4C82-B6F0-42D48172A799}" "ab"\n#line 10 "a.y"', "", "hit"),
        "NoPath": ('#line 10\n_ = 1;\n#line hidden\n_ = 2;\n#line default', "", "hit"),
        "InsideMap": ('#line 10 "../shared/a.y"', "<PathMap>$(FixtureRoot)=/mine/</PathMap>", "hit"),
        "PackageFolder": ('#line 10 "../pk/a.y"', "", "miss"),                             # only the checkout `writer` has its NuGet folder there
        "EmbedSame": ('#line 10 "../shared/same.y"', embed, "hit"),
        "EmbedOther": ('#line 10 "../shared/other.y"', embed, "miss"),                     # the compiler puts the named file into the pdb
    }


def roots_line(fx: Fx, first: str, half: int):
    """the same #line text can be inside one checkout and outside its sibling: whichever is built first, the other gets its own bytes"""
    second = {"writer": "reader", "reader": "writer"}[first]
    print(f"== dotnet compile cache: #line paths, CI builds {first}, then {second} reads")
    work, K = fx.work, dict(list(line_kinds(fx.work).items())[half::2])
    mock = Mock(work)

    def make(co: str) -> Fx:
        f = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / "writer/pk" if co == "writer" else work / "pk-reader") + "/"))
        f.co, f.gen, f.projects = work / co, work / co / ".turboturbo", list(K)
        f.mapped = ";".join(n for n, (_, props, kind) in K.items() if kind != "bound" and "PathMap" not in props)
        shutil.rmtree(f.co, ignore_errors=True)
        f.write("nuget.config", "<configuration><packageSources><clear /></packageSources></configuration>\n")
        f.write("Directory.Build.props", "<Project><PropertyGroup><FixtureRoot>$(MSBuildThisFileDirectory)</FixtureRoot></PropertyGroup></Project>\n")
        f.write("Directory.Build.targets", "<Project><PropertyGroup Condition=\"$([System.String]::new(';$(TT_CACHE_E2E_MAP);').Contains(';$(MSBuildProjectName);'))\">"
                                           "<PathMap>$(NuGetPackageRoot)=/_1/,$(FixtureRoot)=/_/</PathMap></PropertyGroup></Project>\n")
        f.write("shared/same.y", "the same\n")
        f.write("shared/other.y", f"text of {co}\n")
        for name, (above, props, _) in K.items():
            f.write(f"{name}/{name}.csproj", NET.format(sdk="Microsoft.NET.Sdk", tfm=f"net{fx.sdk}.0", props=props, items=""))
            text = f"public static class C {{ public static int V() {{\n{above}\nreturn 1; }} }}\n"
            (f.co / name / "C.cs").write_bytes(text.encode("utf-16" if name == "UpUtf16" else "utf-8"))
        f.dotnet("new", "sln", "-n", "All", "--format", "sln")
        f.dotnet("sln", "All.sln", "add", *[f"{p}/{p}.csproj" for p in f.projects])
        return f

    def events(f: Fx, *kinds) -> dict:
        return {Path(ln.split("\t")[0].split("|")[0]).stem: ln.split("\t")[-1] for p in (f.gen / "local/node_modules/state/dncache/events").glob("*.log")
                for ln in p.read_text().splitlines() if ln.split("\t")[1] in kinds}

    def native(name: str, f: Fx, got: dict):
        rc, _, _, _ = f.build(cache=False)
        want = f.outputs()
        bad = sorted({k.split("/")[0] for k in set(got) | set(want) if got.get(k) != want.get(k)})
        check(f"  {name}: {len(got)} output files byte-identical to a plain build there", rc == 0 and not bad and len(got) > 3 * len(K), str(bad))

    a, b = make(first), make(second)
    bound, hit = ({n for n, k in K.items() if k[2] == what} for what in ("bound", "hit"))
    try:
        ci = mock.ci(a, "job-a", True)
        rc, csc, st, sec = a.build(local=Path(ci["TT_CACHE_DNCACHE_DIR"]), extra_env=ci)
        made, why = a.outputs(), events(a, "path-bound")
        check(f"CI at {first}: {csc} Csc, {st['saved']} entries [{sec:.1f}s]", rc == 0 and csc == st["saved"] == len(K), json.dumps(st))
        check(f"  {len(why)} projects tied to the path before they are compiled", set(why) == bound and all("has a #line or #pragma checksum" in w for w in why.values()),
              json.dumps(why))
        mock.save(a, ci)
        check("  uploaded", len(mock.blobs()) == len(K), str(len(mock.blobs())))
        native(first, a, made)

        local, dev = work / "local-b", mock.ci(b, "job-b", False)
        shutil.rmtree(local, ignore_errors=True)
        rc, csc, st, sec = b.build(local=local, extra_env=dev)
        got, hits = b.outputs(), set(events(b, "hit"))
        check(f"{second}: {len(hits)} hits, {csc} Csc [{sec:.1f}s]", rc == 0 and hits == hit and csc == len(K) - len(hit),
              f"wrong hits {sorted(hits - hit)}, missing {sorted(hit - hits)}")
        native(second, b, got)
        rc, csc, st, _ = b.build(local=local, extra_env=dev)
        check(f"  again: {csc} Csc, {st['hits']} hits, the same files", rc == 0 and csc == 0 and b.outputs() == got, json.dumps(st))

        # the same checkout: a named file whose text is embedded changes, and the NuGet folder moves, so that a project's own PathMap names
        # another folder.  Nothing else is in the key of a project that can be shared
        b.write("shared/other.y", "edited\n")
        b.env = dict(b.env, NUGET_PACKAGES=str(work / "pk-moved") + "/")
        rc, csc, st, _ = b.build(local=local)
        miss, free = set(events(b, "miss")), {n for n in K if n not in bound}
        check(f"  an embedded file that only #line names is edited, the NuGet folder moves: {csc} Csc", rc == 0 and csc == len(miss)
              and miss & free <= {"EmbedOther", "PackageFolder"} and {"EmbedOther", "PackageMap"} & set(K) <= miss, str(sorted(miss)))
        native("after both", b, b.outputs())
    finally:
        mock.proc.kill()


# adds the text of every *.gen file as a source
COPY_GEN = """using System.Linq; using Microsoft.CodeAnalysis;
[Generator] public sealed class CopyGenerator : ISourceGenerator {
  public void Initialize(GeneratorInitializationContext c) {}
  public void Execute(GeneratorExecutionContext c) {
    foreach (var f in c.AdditionalFiles.Where(f => f.Path.EndsWith(".gen"))) c.AddSource("Copy.g.cs", f.GetText()!.ToString()); } }
"""


# Copy.cs with the encoding and the byte order mark that the second line of a.gen names ("// utf-16 False"): a generator picks both, and the
# pdb has the bytes without a word about the encoding
COPY_GEN_ENC = COPY_GEN.replace("f.GetText()!.ToString()", "Encoded(f.GetText()!.ToString())").rstrip()[:-1] + """
  static Microsoft.CodeAnalysis.Text.SourceText Encoded(string t) {
    bool mark = t.Contains("mark:yes");
    System.Text.Encoding e = t.Contains("enc:16le") ? new System.Text.UnicodeEncoding(false, mark) : t.Contains("enc:16be") ? new System.Text.UnicodeEncoding(true, mark)
        : t.Contains("enc:32") ? new System.Text.UTF32Encoding(false, mark)
#pragma warning disable SYSLIB0001
        : t.Contains("enc:7") ? new System.Text.UTF7Encoding() : t.Contains("enc:latin") ? System.Text.Encoding.Latin1 : new System.Text.UTF8Encoding(mark);
    return Microsoft.CodeAnalysis.Text.SourceText.From(t, e); } }
"""


def xml_include(fx: Fx, kind: str):
    """<include file="..."> in a documentation comment: the compiler reads XML files that are no Csc input.  Same checkout and another one, every
    output and every warning compared with a plain build after edits of nothing but those files"""
    print(f"== dotnet compile cache: <include> documentation comments ({kind})")
    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    work, mock = fx.work, Mock(fx.work)
    fx.co.mkdir(exist_ok=True)
    roslyn = fx.sdk_path() / "Roslyn/bincore"
    (work / "Copy.cs").write_text(COPY_GEN_ENC if kind == "encoding" else COPY_GEN)
    fx.dotnet("exec", str(roslyn / "csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic", "-langversion:latest", f"-out:{work}/Copy.dll",
              *(f"-r:{r}" for r in dncache.ref_pack(fx.sdk_path())), f"-r:{roslyn / 'Microsoft.CodeAnalysis.dll'}", str(work / "Copy.cs"))
    inc = lambda f: f'<include file="{f}" path="d/m/*"/>'
    xml = lambda t: f"<d><m><summary>{t}</summary></m></d>\n"
    nest = lambda f: f"<d><m>{inc(f)}</m></d>\n"
    cls = lambda c, name="C": f"{c}\npublic class {name} {{ }}\n"
    copy = f'<ItemGroup><Analyzer Include="{work}/Copy.dll" /><AdditionalFiles Include="a.gen" /></ItemGroup>'
    doc, none = "<GenerateDocumentationFile>true</GenerateDocumentationFile>", "<DebugType>none</DebugType>"
    # name -> (properties, items, sources, the XML files, the same after the edit (None: deleted), "" = it is shared, or why it is not cached)
    src, gen, nopdb = "has an <include> documentation comment", "a generated source has an <include>", "without a portable pdb"
    K = {
        "Plain": (doc, "", {"P.cs": '/// <summary>an <c>includes</c></summary><includes/>\npublic class C { }\n// see <include file="x.xml" />\n'}, {}, {}, ""),
        "NoDocs": ("", "", {"N.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, ""),
        "GenPlain": (doc, copy, {"a.gen": cls("/// <summary>s</summary>")}, {}, {}, "path"),
    }
    if kind == "encoding":
        enc, emb = "a generated source is in an encoding that tt-cache cannot establish", "<DebugType>embedded</DebugType>"
        one = ({"d.xml": xml("one")}, {"d.xml": xml("two")})
        said = lambda e, c: {"a.gen": cls(f"// enc:{e}\n/// {c}")}
        K |= {f"G{n}{t}": (doc + d, copy, said(e, inc("d.xml")), *one, why) for t, d in (("", ""), ("Embedded", emb)) for n, e, why in
              (("Wide", "16le", enc), ("WideBig", "16be", enc), ("Wide32", "32", enc), ("Seven", "7", enc), ("WideMark", "16le mark:yes", gen), ("Utf8Mark", "8 mark:yes", gen))}
        # ordinary generators keep their hits, with and without a mark; an unreadable encoding costs them also without an include
        K |= {f"S{n}{t}": (doc + d, copy, said(e, "<summary>caf\u00e9</summary>"), {}, {}, why) for t, d in (("", ""), ("Embedded", emb)) for n, e, why in
              (("Utf8", "8", "path"), ("Utf8Mark", "8 mark:yes", "path"), ("WideMark", "16le mark:yes", "path"), ("Latin", "latin", enc))}
        # the project's own source in a code page, next to a generator: read with CodePage, so it is no generated source
        # (no compiler server: its CodePage 1252 fails now and then on SDK 9, also in a plain build - see embed_encoding)
        K["OwnPage"] = (doc + "<EmbedAllSources>true</EmbedAllSources><CodePage>1252</CodePage><UseSharedCompilation>false</UseSharedCompilation>", copy, {"W.cs": cls("/// <summary>caf\u00e9</summary>", "W"), **said("8", "<summary>s</summary>")}, {}, {}, "path")
    elif kind == "source":
        K |= {
            "Near": (doc, "", {"N.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, src),
            "Shared": (doc, "", {"sub/S.cs": cls("/// " + inc("../../shared/s.xml"))}, {"../shared/s.xml": xml("one")}, {"../shared/s.xml": xml("two")}, src),
            "Nested": (doc, "", {"N.cs": cls("/// " + inc("x/outer.xml"))}, {"x/outer.xml": nest("deep/in.xml"), "x/deep/in.xml": xml("one")}, {"x/deep/in.xml": xml("two")}, src),
            # found in the project directory, until there is one next to the source
            "Shadow": (doc, "", {"sub/S.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"sub/d.xml": xml("two")}, src),
            "Absent": (doc, "", {"A.cs": cls("/// " + inc("d.xml"))}, {}, {"d.xml": xml("two")}, src),
            "Deleted": (doc, "", {"D.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": None}, src),
            "Broken": (doc, "", {"B.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": "<d><m><summary>two</m></d>\n"}, src),
        }
    else:
        K |= {
            "Block": (doc, "", {"B.cs": cls("/** <summary/>\n  * " + inc("d.xml") + " */")}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, src),
            "Upper": (doc, "", {"U.cs": cls("/// " + inc("d.xml").replace("include ", "INCLUDE\n/// "))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, src),
            "Utf16": (doc, "", {"U.cs": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, src),
            "Gen": (doc, copy, {"a.gen": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, gen),
            "GenEmbedded": (doc + "<DebugType>embedded</DebugType>", copy, {"a.gen": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, gen),
            "GenNoPdb": (doc + none, copy, {"a.gen": cls("/// " + inc("d.xml"))}, {"d.xml": xml("one")}, {"d.xml": xml("two")}, nopdb),
            "Razor": (doc + "<OutputType>Library</OutputType><RequiresAspNetWebAssets>false</RequiresAspNetWebAssets>", "", {"R.razor": "<p>x</p>\n@code {\n" + "/// " + inc("d.xml") + "\npublic int V;\n}\n"},
                      {"d.xml": xml("one")}, {"d.xml": xml("two")}, gen),
        }

    def make(co: str) -> Fx:
        f = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / "pk") + "/"))
        f.co, f.gen, f.projects, f.mapped = work / co, work / co / ".turboturbo", list(K), "Plain;NoDocs"
        shutil.rmtree(f.co, ignore_errors=True)
        f.write("nuget.config", "<configuration><packageSources><clear /></packageSources></configuration>\n")
        f.write("Directory.Build.props", "<Project><PropertyGroup><FixtureRoot>$(MSBuildThisFileDirectory)</FixtureRoot></PropertyGroup></Project>\n")
        f.write("Directory.Build.targets", "<Project><PropertyGroup Condition=\"$([System.String]::new(';$(TT_CACHE_E2E_MAP);').Contains(';$(MSBuildProjectName);'))\">"
                                           "<PathMap>$(NuGetPackageRoot)=/_1/,$(FixtureRoot)=/_/</PathMap></PropertyGroup></Project>\n")
        for name, (props, items, sources, before, _, _) in K.items():
            f.write(f"{name}/{name}.csproj", NET.format(sdk="Microsoft.NET.Sdk" + ".Web" * (name == "Razor"), tfm=f"net{fx.sdk}.0", props=props, items=items))
            for rel, text in {**sources, **before}.items():
                f.write(f"{name}/{rel}", text)
                if name == "Utf16" and rel in sources or rel == "W.cs":
                    (f.co / name / rel).write_bytes(text.encode("cp1252" if rel == "W.cs" else "utf-16"))
        f.dotnet("new", "sln", "-n", "All", "--format", "sln")
        f.dotnet("sln", "All.sln", "add", *[f"{p}/{p}.csproj" for p in f.projects])
        f.outputs = lambda: {k: v for k, v in Fx.outputs(f).items() if ".staticwebassets." not in k}        # the SDK writes the files' times there
        return f

    def edit(f: Fx):
        for name, (_, _, _, _, after, _) in K.items():
            for rel, text in after.items():
                (f.co / name / rel).unlink() if text is None else f.write(f"{name}/{rel}", text)

    def events(f: Fx, *kinds) -> dict:
        return {Path(ln.split("\t")[0].split("|")[0]).stem: ln.split("\t")[-1] for p in (f.gen / "local/node_modules/state/dncache/events").glob("*.log")
                for ln in p.read_text().splitlines() if ln.split("\t")[1] in kinds}

    def warnings() -> set:
        return set(re.findall(r"(?:[^\s:>]+: )?warning CS\d+: .*", (work / "last-build.log").read_text()))

    def native(name: str, f: Fx, got: dict, said: set) -> dict:
        rc, _, _, _ = f.build(cache=False)
        want = f.outputs()
        bad = sorted({k.split("/")[0] for k in set(got) | set(want) if got.get(k) != want.get(k)})
        check(f"  {name}: {len(got)} output files byte-identical to a plain build there", rc == 0 and not bad and len(got) > 3 * len(K), str(bad))
        check(f"  {name}: the same {len(said)} compiler warnings", said == warnings(), str(sorted(said ^ warnings()))[:1500])
        return want

    free, tied = ({n for n, k in K.items() if k[5] == what} for what in ("", "path"))
    never = set(K) - free - tied
    a, b = make("writer"), make("reader")
    try:
        ci = mock.ci(a, "job-a", True)
        rc, csc, st, sec = a.build(local=Path(ci["TT_CACHE_DNCACHE_DIR"]), extra_env=ci)
        made, said, why = a.outputs(), warnings(), events(a, "uncached")
        check(f"CI writer: {csc} Csc, {st['saved']} entries [{sec:.1f}s]", rc == 0 and csc == len(K) and st["saved"] == len(K) - len(never), json.dumps(st))
        for n in sorted(never):
            check(f"  {n}: {why.get(n, '-')}", K[n][5] in why.get(n, "-"))
        check("  nothing else is uncached", set(why) == never, json.dumps(why))
        mock.save(a, ci)
        check("  uploaded", len(mock.blobs()) == len(K) - len(never), str(len(mock.blobs())))
        first = native("writer", a, made, said)

        for name, f, hits in (("the same checkout", a, free | tied), ("another checkout", b, free)):
            edit(f)
            dev = mock.ci(f, "job-reader", False)
            rc, csc, st, sec = f.build(local=Path(dev["TT_CACHE_DNCACHE_DIR"]), extra_env=dev)
            got, said, seen = f.outputs(), warnings(), set(events(f, "hit"))
            check(f"{name}, only XML files edited: {len(seen)} hits, {csc} Csc [{sec:.1f}s]", rc == 0 and seen == hits and csc == len(K) - len(hits),
                  f"wrong hits {sorted(seen - hits)}, missing {sorted(hits - seen)}")
            want = native(name, f, got, said)
            if f is a:
                changed = {k.split("/")[0] for k in want if want[k] != first.get(k)}
                edited = {n for n in K if K[n][4]} - {"NoDocs"}
                check(f"  the edit changes what a plain build writes in {len(changed)} projects", changed == edited, str(sorted(changed ^ edited)))
    finally:
        mock.proc.kill()


def embed_encoding(fx: Fx):
    """EmbedAllSources puts the files that #line names into the pdb.  Which file that is depends on how the source is decoded: a CI writer, then
    readers of the same checkout and of another one, in a clean git tree, after a commit that edits only the named files"""
    print("== dotnet compile cache: #line files in sources of every encoding")
    work, mock = fx.work, Mock(fx.work)
    embed, doc = "<EmbedAllSources>true</EmbedAllSources>", "<GenerateDocumentationFile>true</GenerateDocumentationFile><NoWarn>$(NoWarn);CS1591</NoWarn>"
    page = "<CodePage>{}</CodePage>".format
    line = '#line 10 "{}"'.format
    # without the sources that the SDK writes: they are UTF-8 without a mark
    wide = page(1200) + "<ImplicitUsings>disable</ImplicitUsings><GenerateAssemblyInfo>false</GenerateAssemblyInfo><GenerateTargetFrameworkAttribute>false</GenerateTargetFrameworkAttribute>"
    # name -> (properties, items, what stands above the statement, encoding, the named file on disk,
    #          "any"/"path" = cached and the file is in the key, "free" = cached and the file is no input, or why it is not cached)
    K = {
        "Utf8": (embed, "", line("caf\u00e9.txt"), "utf-8", "caf\u00e9.txt", "any"),
        "Utf8Page": (embed + page(65001), "", line("caf\u00e9.txt"), "utf-8", "caf\u00e9.txt", "any"),
        "Utf16Mark": (embed, "", line("caf\u00e9.txt"), "utf-16", "caf\u00e9.txt", "any"),
        "Windows": (embed + page(1252), "", line("caf\u00e9.txt"), "cp1252", "caf\u00e9.txt", "path"),
        "WindowsItem": (page(1252), '<ItemGroup><EmbeddedFiles Include="C.cs" /></ItemGroup>', line("caf\u00e9.txt"), "cp1252", "caf\u00e9.txt", "path"),
        "WindowsMark": (embed + page(1252), "", line("caf\u00e9.txt"), "utf-8-sig", "caf\u00e9.txt", "path"),          # the mark wins
        "WindowsPlain": (page(1252), "", line("caf\u00e9.txt"), "cp1252", "caf\u00e9.txt", "free"),
        "ShiftJis": (embed + page(932), "", line("\u8868.txt"), "cp932", "\u8868.txt", "path"),                       # its second byte is a backslash
        "Utf16Page": (embed + wide, "", line("caf\u00e9.txt"), "utf-16-le", "caf\u00e9.txt", "path"),           # no byte order mark
        "Invalid": (embed, "", line("caf\u00e9.txt"), "cp1252", "caf\ufffd.txt", "C.cs is not UTF-8 and has a #line path"),
        "Comment": (embed, "", '// #line 10 "none.txt"', "utf-8", "none-of-these.txt", "with a file that tt-cache cannot find"),
        "Docs": (doc + wide, "", '/** <include file="d.xml" path="d/*"/> */', "utf-16-le", "d.xml", "has an <include> documentation comment"),
    }

    def make(co: str) -> Fx:
        f = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / "pk") + "/"))
        f.co, f.gen, f.projects = work / co, work / co / ".turboturbo", list(K)
        f.mapped = ";".join(n for n, k in K.items() if k[5] == "any")
        shutil.rmtree(f.co, ignore_errors=True)
        f.write("nuget.config", "<configuration><packageSources><clear /></packageSources></configuration>\n")
        f.write(".gitignore", "bin/\nobj/\n.turboturbo/\n")
        # no commit stamp: the commit changes nothing but the named files
        # no compiler server: on SDK 9 one that just started can fail with "CS2016: Code page '1252' is invalid", without tt-cache too.
        # MSBuild then logs every compile twice, so Csc is counted by tt-cache's events here
        f.write("Directory.Build.props", "<Project><PropertyGroup><FixtureRoot>$(MSBuildThisFileDirectory)</FixtureRoot><EnableSourceControlManagerQueries>false"
                                         "</EnableSourceControlManagerQueries><UseSharedCompilation>false</UseSharedCompilation></PropertyGroup></Project>\n")
        f.write("Directory.Build.targets", "<Project><PropertyGroup Condition=\"$([System.String]::new(';$(TT_CACHE_E2E_MAP);').Contains(';$(MSBuildProjectName);'))\">"
                                           "<PathMap>$(NuGetPackageRoot)=/_1/,$(FixtureRoot)=/_/</PathMap></PropertyGroup></Project>\n")
        for name, (props, items, above, enc, file, _) in K.items():
            f.write(f"{name}/{name}.csproj", NET.format(sdk="Microsoft.NET.Sdk", tfm=f"net{fx.sdk}.0", props=props, items=items))
            doc_, line_ = (above, "") if name == "Docs" else ("", above)
            (f.co / name / "C.cs").write_bytes(f"{doc_}\npublic static class C {{ public static int V() {{\n{line_}\nreturn 1; }} }}\n".encode(enc))
            f.write(f"{name}/{file}", "<d><summary>one</summary></d>\n")
        f.dotnet("new", "sln", "-n", "All", "--format", "sln")
        f.dotnet("sln", "All.sln", "add", *[f"{p}/{p}.csproj" for p in f.projects])
        git(f, "init", "-q")
        commit(f, "one")
        return f

    def git(f: Fx, *a) -> str:
        return subprocess.run(["git", "-c", "user.name=tt", "-c", "user.email=tt@example.invalid", *a], cwd=f.co, capture_output=True, text=True, check=True).stdout

    def commit(f: Fx, msg: str):
        git(f, "add", "-A")
        git(f, "commit", "-qm", msg)

    def events(f: Fx, *kinds) -> dict:
        return {Path(ln.split("\t")[0].split("|")[0]).stem: ln.split("\t")[-1] for p in (f.gen / "local/node_modules/state/dncache/events").glob("*.log")
                for ln in p.read_text().splitlines() if ln.split("\t")[1] in kinds}

    def native(name: str, f: Fx, got: dict) -> dict:
        rc, _, _, _ = f.build(cache=False)
        want = f.outputs()
        bad = sorted({k.split("/")[0] for k in set(got) | set(want) if got.get(k) != want.get(k)})
        check(f"  {name}: {len(got)} output files byte-identical to a plain build there", rc == 0 and not bad and len(got) > 3 * len(K), str(bad))
        return want

    def read(name: str, f: Fx, hits: set) -> dict:
        dev = mock.ci(f, "job-reader", False)
        rc, _, st, sec = f.build(local=Path(dev["TT_CACHE_DNCACHE_DIR"]), extra_env=dev)
        got, seen, csc = f.outputs(), set(events(f, "hit")), st["compiles"]
        check(f"{name}: {len(seen)} hits, {csc} Csc [{sec:.1f}s]", rc == 0 and seen == hits and csc == len(K) - len(hits),
              f"wrong hits {sorted(seen - hits)}, missing {sorted(hits - seen)}")
        return native(name, f, got)

    anywhere, path, free = ({n for n, k in K.items() if k[5] == what} for what in ("any", "path", "free"))
    cached = anywhere | path | free
    a, b = make("writer"), make("reader")
    try:
        ci = mock.ci(a, "job-a", True)
        rc, _, st, sec = a.build(local=Path(ci["TT_CACHE_DNCACHE_DIR"]), extra_env=ci)
        made, why, csc = a.outputs(), events(a, "uncached"), st["compiles"]
        check(f"CI writer: {csc} Csc, {st['saved']} entries [{sec:.1f}s]", rc == 0 and csc == len(K) and st["saved"] == len(cached), json.dumps(st))
        for n in sorted(set(K) - cached):
            check(f"  {n}: {why.get(n, '-')}", K[n][5] in why.get(n, "-"))
        check("  nothing else is uncached", set(why) == set(K) - cached, json.dumps(why))
        mock.save(a, ci)
        check("  uploaded, the tree is clean", len(mock.blobs()) == len(cached) and git(a, "status", "--porcelain") == "", str(len(mock.blobs())))
        first = native("writer", a, made)
        read("the same checkout, no change", a, cached)
        read("another checkout", b, anywhere)
        for name, k in K.items():
            a.write(f"{name}/{k[4]}", "<d><summary>two</summary></d>\n")
        commit(a, "two")
        want = read("the same checkout, a commit with only the named files", a, free)
        changed = {k.split("/")[0] for k in want if want[k] != first.get(k)}
        check(f"  it changes what a plain build writes in {len(changed)} projects", changed == set(K) - free - {"Comment"}, str(sorted(changed)))
    finally:
        mock.proc.kill()


# fails the build when a path has "fail" in it; nothing in any output shows that it looked
DIAG = """using System.Collections.Immutable; using System.Linq; using Microsoft.CodeAnalysis; using Microsoft.CodeAnalysis.Diagnostics;
static class R { public static readonly DiagnosticDescriptor D = new("TEST001", "Bad path", "Build rejected here", "Build", DiagnosticSeverity.Error, true); }
#if GENERATOR
[Generator] public sealed class A : ISourceGenerator {
  public void Initialize(GeneratorInitializationContext c) {}
  public void Execute(GeneratorExecutionContext c) {
    if (c.AdditionalFiles.Any(f => f.Path.Contains("/fail/"))) c.ReportDiagnostic(Diagnostic.Create(R.D, Location.None)); } }
#else
[DiagnosticAnalyzer(LanguageNames.CSharp)] public sealed class A : DiagnosticAnalyzer {
  public override ImmutableArray<DiagnosticDescriptor> SupportedDiagnostics => ImmutableArray.Create(R.D);
  public override void Initialize(AnalysisContext c) { c.ConfigureGeneratedCodeAnalysis(GeneratedCodeAnalysisFlags.None); c.EnableConcurrentExecution();
    c.RegisterCompilationAction(x => { if (x.Compilation.SyntaxTrees.Any(t => t.FilePath.Contains("/fail/"))) x.ReportDiagnostic(Diagnostic.Create(R.D, Location.None)); }); } }
#endif
"""
# the path of a reference, as a number: no output names it
DISPLAY = """using System.Linq; using Microsoft.CodeAnalysis;
[Generator] public sealed class G : ISourceGenerator {
  public void Initialize(GeneratorInitializationContext c) {}
  public void Execute(GeneratorExecutionContext c) => c.AddSource("V.g.cs", "static class Value { public const int K = "
    + c.Compilation.References.First(r => r.Display!.EndsWith("Dep.dll")).Display!.Aggregate(17, (h, x) => unchecked(h * 31 + x)) + "; }"); }
"""


def roots_native(fx: Fx, part: int):
    """what a reader gets must be what a plain build does at its path: also the diagnostics of analyzers, also with another NuGet folder at
    the same checkout path, also for an attribute written with an escape"""
    print("== dotnet compile cache: a reader at another path gets what a plain build does there")
    import zipfile
    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    work, mock = fx.work, Mock(fx.work)
    fx.co.mkdir(exist_ok=True)
    roslyn, feed = fx.sdk_path() / "Roslyn/bincore", work / "feed"
    feed.mkdir(exist_ok=True)

    def lib(name: str, text: str, *flags) -> Path:
        (work / f"{name}.cs").write_text(text)
        fx.dotnet("exec", str(roslyn / "csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic", "-langversion:latest",
                  f"-out:{work / name}.dll", *flags, *(f"-r:{r}" for r in dncache.ref_pack(fx.sdk_path())), f"-r:{roslyn / 'Microsoft.CodeAnalysis.dll'}",
                  str(work / f"{name}.cs"))
        return work / f"{name}.dll"
    with zipfile.ZipFile(feed / "Dep.1.0.0.nupkg", "w") as z:
        z.writestr("Dep.nuspec", "<package><metadata><id>Dep</id><version>1.0.0</version><authors>t</authors><description>t</description></metadata></package>")
        z.write(lib("Dep", "public class Dep { }"), f"lib/net{fx.sdk}.0/Dep.dll")
    with zipfile.ZipFile(feed / "Src.1.0.0.nupkg", "w") as z:
        z.writestr("Src.nuspec", '<package><metadata><id>Src</id><version>1.0.0</version><authors>t</authors><description>t</description><contentFiles>'
                                 '<files include="cs/any/S.cs" buildAction="Compile" /></contentFiles></metadata></package>')
        z.writestr("contentFiles/cs/any/S.cs", "#warning here\ninternal static class S { }\n")
    add = lambda dll: f'<ItemGroup><Analyzer Include="{dll}" /><AdditionalFiles Include="input.txt" /></ItemGroup>'
    pkg = '<ItemGroup><PackageReference Include="Dep" Version="1.0.0" /></ItemGroup>'
    here = "static string P(" + WHERE + ") => p;\n"
    say = "System.Console.WriteLine({});\n"
    # name -> (analyzer, items, Program.cs, reader's checkout, reader's NuGet folder, .editorconfig above the checkouts, fails there, hits)
    cases = {
        "generator": (lib("G1", DIAG, "-d:GENERATOR"), "", say.format(1), "fail/co", "pk-a", "", True, False),
        "analyzer": (lib("A1", DIAG), "", say.format(1), "fail/co", "pk-a", "", True, False),
        "reference path, same checkout": (lib("G2", DISPLAY), pkg, say.format("Value.K"), "ok/co", "pk-b", "", False, False),
        "escaped [CallerFilePath]": (None, "", say.format("P()") + here.replace("CallerF", "Caller\\u0046"), "b/co", "pk-a", "", False, False),
        "options above the checkout": (None, "", "#warning here\n" + say.format(1), "fail/co", "pk-a",
                                       "[fail/**.cs]\ndotnet_diagnostic.CS1030.severity = error\n", True, False),
        # the checkout's own options apply to a package's source only where the NuGet folder is inside the checkout
        "NuGet folder inside the checkout": (None, pkg.replace("Dep", "Src"), say.format(1), "b/co", "c5/b/co/pk",
                                             "[**.cs]\ndotnet_diagnostic.CS1030.severity = error\n", True, False),
        # the safe ones still hit: nothing that could tell, and a project tied to its checkout path whose NuGet folder moves
        "nothing": (None, pkg, say.format(1), "b/co", "pk-b", "", False, True),
        "[CallerFilePath], same checkout": (None, pkg, say.format("P()") + here, "ok/co", "pk-b", "", False, True),
    }
    try:
        for n, (name, (dll, items, program, there, nuget, above, fails, hits)) in enumerate(cases.items()):
            if n % 4 != part:
                continue
            def make(co: str, packages: str) -> Fx:
                f = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / packages) + "/"))
                f.co, f.projects, f.mapped = work / f"c{n}" / co, ["App"], ""
                f.gen = f.co / ".turboturbo"
                f.write("nuget.config", f'<configuration><packageSources><clear /><add key="t" value="{feed}" /></packageSources></configuration>\n')
                f.write("App/App.csproj", NET.format(sdk="Microsoft.NET.Sdk", tfm=f"net{fx.sdk}.0", props="<OutputType>Exe</OutputType>",
                                                     items=items + (add(f"{dll.name}") if dll else "")))
                f.write("App/Program.cs", program)
                f.write("App/input.txt", "x")
                if dll:
                    shutil.copy(dll, f.co / "App" / dll.name)
                if above:
                    (f.co if above.startswith("[**") else work / f"c{n}").joinpath(".editorconfig").write_text(above)
                if not (f.co / "All.sln").exists():
                    f.dotnet("new", "sln", "-n", "All", "--format", "sln")
                    f.dotnet("sln", "All.sln", "add", "App/App.csproj")
                return f
            a = make("ok/co", "pk-a")
            ci = mock.ci(a, f"job-{n}a", True)
            before = len(mock.blobs())
            rc, csc, st, _ = a.build(local=Path(ci["TT_CACHE_DNCACHE_DIR"]), extra_env=ci)
            mock.save(a, ci)
            check(f"{name}: CI writer builds and uploads", rc == 0 and csc == 1 and len(mock.blobs()) == before + 1, json.dumps(st))
            b = make(there, nuget)
            dev = mock.ci(b, f"job-{n}b", False)
            local = work / f"local-{n}"
            shutil.rmtree(local, ignore_errors=True)
            rc, csc, st, _ = b.build(local=local, extra_env=dev)
            log = (work / "last-build.log").read_text()
            got = None if rc else b.run_app()
            rc2, _, _, _ = b.build(cache=False)
            want = None if rc2 else b.run_app()
            check(f"  a plain build at the reader's path: {'fails' if rc2 else want}", bool(rc2) == fails)
            check(f"  the reader: {'fails too' if rc else got}, {csc} Csc, {st['remote_hits']} remote hit", bool(rc) == fails and got == want
                  and (csc, st["remote_hits"]) == ((0, 1) if hits else (1, 0)) and (not fails or "error TEST001" in log or "error CS1030" in log), json.dumps(st))
            if not fails:
                rc, csc, st, _ = b.build(local=local, extra_env=dev)
                check(f"  again: {csc} Csc, {st['hits']} hit", rc == 0 and csc == 0 and st["hits"] == 1 and b.run_app() == want, json.dumps(st))
    finally:
        mock.proc.kill()


def roots_coverage(fx: Fx):
    """coverage tools find sources through the paths in the pdb: a library compiled with tt-cache's PathMap has the coverage of a plain build"""
    print("== dotnet compile cache: code coverage of a library with mapped paths")
    import xml.etree.ElementTree as ET
    fx.init()
    tfm = f"net{fx.sdk}.0"
    fx.write("App/App.csproj", f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework><IsTestProject>true</IsTestProject>'
                               '</PropertyGroup><ItemGroup><ProjectReference Include="../Core/Core.csproj" />'
                               '<PackageReference Include="Microsoft.NET.Test.Sdk" Version="17.10.0" /><PackageReference Include="xunit" Version="2.9.2" />'
                               '<PackageReference Include="xunit.runner.visualstudio" Version="2.8.2" /><PackageReference Include="coverlet.collector" Version="6.0.4" />'
                               '</ItemGroup></Project>\n')
    fx.write("App/Program.cs", "public class T { [Xunit.Fact] public void Covers() => Xunit.Assert.Equal(40, Core.Calc.Base()); }\n")

    def coverage() -> dict:
        res = fx.work / "coverage"
        shutil.rmtree(res, ignore_errors=True)
        r = fx.dotnet("test", "App/App.csproj", "--no-build", "--collect", "XPlat Code Coverage", "--results-directory", str(res), check_rc=False)
        found = list(res.rglob("coverage.cobertura.xml"))
        if r.returncode or not found:
            return {"failed": r.stdout[-1500:] + r.stderr[-500:]}
        root = ET.parse(found[0]).getroot()
        src = [s.text for s in root.iter("source")]
        return {os.path.join(src[0] if src else "", c.get("filename")): [(ln.get("number"), ln.get("hits")) for ln in c.iter("line")] for c in root.iter("class")}
    shutil.rmtree(fx.work / "local-cov", ignore_errors=True)
    fx.mapped = ""                                                  # a plain build, nothing mapped
    rc, _, _, _ = fx.build(cache=False)
    want = coverage()
    check(f"a plain build covers Core: {list(want)}", rc == 0 and str(fx.co / "Core/Calc.cs") in want, json.dumps(want))
    for what in ("compiled", "from the cache"):
        rc, csc, st, _ = fx.build(local=fx.work / "local-cov")
        got = coverage()
        check(f"  tt-cache, Core {what} ({st['hits']} hits): the same lines of the same file", rc == 0 and got == want, json.dumps([got, want]))
    pdb = next((fx.co / "Core/obj").rglob("Core.pdb")).read_bytes()
    check("  (Core is mapped)", str(fx.co).encode() not in pdb and b"/_/" in next((fx.co / "Core/obj").rglob("Core.dll")).read_bytes())


def roots_dev(fx: Fx):
    """the real `tt-cache run build`: CI at one path writes, a developer at another path, with another .NET installation and an existing
    build, reads; edits and reverts on both sides"""
    print("== dotnet compile cache: CI and a developer at different checkout paths (tt-cache run)")
    work, mock = fx.work, Mock(fx.work)
    sdk = fx.sdk_path().parent.parent
    other = work / "dotnet-dev"
    if not other.exists():
        (other / "packs").mkdir(parents=True)
        for d in ("dotnet", "host", "shared", "sdk", "sdk-manifests", "templates", *(f"packs/{p.name}" for p in (sdk / "packs").glob("Microsoft.*App.Ref")),
                  *(f"packs/{p.name}" for p in (sdk / "packs").glob("Microsoft.NETCore.App.Host.*"))):
            if (sdk / d).exists():
                subprocess.run(["cp", "-r", "--reflink=auto", str(sdk / d), str(other / d)], check=True)
    remote = {**mock.storage(writer=False), "TT_CACHE_STORE_RESTORE_BUDGET": "0"}
    try:
        ci = Dev(fx)
        (work / "agent-job").mkdir(mode=0o700, exist_ok=True)
        ci.env.update({**remote, **mock.storage(writer=True)}, TF_BUILD="True", TT_CACHE_WRITE="1", TT_CACHE_JOB_DIR=str(work / "agent-job"))

        def agent():
            """a fresh CI job: nothing left of earlier ones"""
            ci.wipe()
            for d in (fx.gen / "local/node_modules/turbo-cache", fx.gen / ".dncache"):
                shutil.rmtree(d, ignore_errors=True)
            for f in (work / "agent-job").iterdir():
                f.unlink() if f.is_file() else shutil.rmtree(f)
            return ci.tt()

        dx = Fx(work, fx.sdk, dict(fx.env, NUGET_PACKAGES=str(work / "dev-home/packages") + "/"))
        dx.co, dx.gen = work / "src/my checkout", work / "src/my checkout/.turboturbo"
        dx.tool = ["env", f"DOTNET_ROOT={other}", f"DOTNET_HOST_PATH={other}/dotnet", f"PATH={other}:{os.environ['PATH']}"]
        dev = Dev(dx)
        dev.log = work / "dev.log"
        dx.write("Directory.Build.rsp", f'-flp:logfile="{dev.log}";verbosity=normal\n')
        dev.git("update-index", "--assume-unchanged", "Directory.Build.rsp")
        dev.env.update(remote)

        rc, csc, st, _, out = agent()
        check(f"CI: {csc} Csc, uploads {len(mock.blobs())} entries", rc == 0 and csc == 5 and len(mock.blobs()) == 4, json.dumps(st) + out[-1500:])
        rc, csc, st, is_dev, out = dev.tt()
        check(f"the developer's first build, clean tree: {st['remote_hits']} from CI, {csc} Csc (Gen, Mid: analyzers; Odd: uncached)",
              rc == 0 and not is_dev and csc == 3 and st["remote_hits"] == 2 and "reusable only at this checkout path: 2: " in out
              and "Gen.dll is an analyzer or source generator that can use real paths" in out,
              json.dumps(st) + out[-1500:])
        dev.same_as_clean("the developer's checkout")
        dx.edit("Core/Calc.cs", "=> 40", "=> 41")
        dev.commit("two")
        fx.edit("Core/Calc.cs", "=> 40", "=> 41")
        ci.commit("two")
        rc, csc, st, _, out = agent()
        check(f"CI builds an edit: {csc} Csc, the rest from the remote", rc == 0 and csc == 2 and st["remote_hits"] == 3 and len(mock.blobs()) == 5, json.dumps(st) + out[-1500:])
        rc, csc, st, is_dev, out = dev.tt()
        check(f"the developer pulls that edit: {csc} Csc, Core from CI's entry, the others skipped",
              rc == 0 and is_dev and csc == 0 and counts(st) == (4, 1, 0, 0) and st["remote_hits"] == 1, json.dumps(st) + out[-1500:])
        check(f"  the app runs it: {dx.run_app()!r}", dx.run_app().startswith("43 "))
        dx.edit("Core/Calc.cs", "=> 41", "=> 99")
        rc, csc, st, _, out = dev.tt()
        check(f"an edit CI has not seen: {csc} Csc, nothing uploaded", rc == 0 and csc == 1 and counts(st) == (4, 0, 1, 0) and len(mock.blobs()) == 5
              and dx.run_app().startswith("101 "), json.dumps(st))
        for text, value in (("41", "43 "), ("40", "42 ")):
            dx.edit("Core/Calc.cs", "=> " + ("99" if text == "41" else "41"), "=> " + text)
            rc, csc, st, _, out = dev.tt()
            check(f"  back to {text}: {csc} Csc, {st['hits']} hit", rc == 0 and csc == 0 and counts(st) == (4, 1, 0, 0) and dx.run_app().startswith(value), json.dumps(st))
        # a tree that only a plain build made, then a new commit: from there on the assembly info is what CI compiles
        dx.edit("Core/Calc.cs", "=> 40", "=> 41")
        dev.wipe()
        shutil.rmtree(dx.gen / ".dncache")
        n = dev.plain()
        dev.git("commit", "-q", "--allow-empty", "-m", "three")
        rc, csc, st, is_dev, out = dev.tt()
        check(f"a plain build ({n} Csc), then a new commit: {st['remote_hits']} from CI, {csc} Csc", rc == 0 and is_dev and csc == 3 and st["remote_hits"] == 2,
              json.dumps(st) + out[-1500:])
        dev.same_as_clean("after the plain build")
        check("the developer's checkout is unchanged", dev.git("status", "--porcelain").split() == [])
    finally:
        mock.proc.kill()


def native_library(fx: Fx):
    """the native library against the managed code in real builds: the same keys, each reads what the other wrote, and a
    library that cannot be used leaves the build working"""
    if not shutil.which("cargo"):
        print("  skip (no cargo)")
        return
    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    art, broken = fx.work / "artifact", fx.work / "broken"
    why = dncache.native_build(art)
    check("native library built from tt-cache's sources and stamped", why is None, str(why))
    on, off = {"TT_CACHE_DNCACHE_NATIVE_DIR": str(art)}, {"TT_CACHE_DNCACHE_NATIVE": "0"}

    def used(name, st, want):
        left = [e for e in st["errors"] if e.startswith("native-error")]
        check(f"{name}:   native code {'did the work' if want else 'not loaded'}", fx.native == want and not left, json.dumps(st))

    def wrote(name, who):
        """who packed the entries of the last build with the cache (flush's saved.log; the scenario's control build left it)"""
        lines = [ln.split("\t") for ln in (fx.gen / "local/node_modules/state/dncache/events/saved.log").read_text().splitlines()]
        check(f"{name}:   {len(lines)} entries written by {who} code", lines and {ln[3] for ln in lines} == {who}, str(lines))

    def built(env):
        rc, _, st, _ = fx.build(local=fx.work / "local-writer", extra_env=env)
        return rc, st

    for who, env in (("managed", off), ("native", on)):
        shutil.rmtree(fx.work / "local-writer", ignore_errors=True)
        rc, st = built(env)
        check(f"{who}: compiles and saves", rc == 0 and st["saved"] == 4 and not st["errors"], json.dumps(st))
        wrote(who, who)

    st, _ = scenario(fx, "managed code writes", 4, extra_env=off)
    used("managed code writes", st, False)
    st, _ = scenario(fx, "native code reads the managed entries", 0, extra_env=on)
    used("native code reads the managed entries", st, True)
    shutil.rmtree(fx.work / "local")
    st, _ = scenario(fx, "native code writes", 4, extra_env=on)
    used("native code writes", st, True)
    st, _ = scenario(fx, "managed code reads its entries", 0, extra_env=off)
    used("managed code reads its entries", st, False)

    # every framed input of every key, line for line
    dumps = []
    for name, env in (("managed", off), ("native", on)):
        d = fx.work / f"keys-{name}"
        shutil.rmtree(d, ignore_errors=True)
        rc, _, _, _ = fx.build(extra_env={**env, "TT_CACHE_DNCACHE_DEBUG": str(d)})
        dumps.append({f.name: f.read_text() for f in d.glob("*.txt")})
    check(f"the framed inputs of all {len(dumps[0])} keys are the same from both", rc == 0 and len(dumps[0]) >= 4 and dumps[0] == dumps[1],
          str(sorted(set(dumps[0]) ^ set(dumps[1]))[:4]))

    # damage that no reader may accept: a whole zip whose dll is not the one in the manifest, or a cut one
    for n, z in enumerate(sorted((fx.work / "local").rglob("*.zip"))):
        if n % 2:
            data = z.read_bytes()
            z.write_bytes(data[:len(data) // 2])
            continue
        with zipfile.ZipFile(z) as f:
            members = {i: f.read(i) for i in f.namelist()}
        with zipfile.ZipFile(z, "w", zipfile.ZIP_DEFLATED) as f:
            for name, data in members.items():
                f.writestr(name, data[:-1] + bytes([data[-1] ^ 1]) if name.startswith("0-") else data)
    st, _ = scenario(fx, "every entry damaged, native code", 4, extra_env=on)
    used("every entry damaged, native code", st, True)
    check("  damaged entries reported", sum("invalid" in e for e in st["errors"]) >= 4, json.dumps(st))

    # a stamp that matches a file that is no library: it passes prepare and fails to load
    shutil.copytree(art, broken, dirs_exist_ok=True)
    (broken / dncache.NATIVE_LIB).write_bytes(b"not a library")
    stamp = json.loads((broken / dncache.NATIVE_STAMP).read_text())
    stamp["sha256"] = hashlib.sha256(b"not a library").hexdigest()
    (broken / dncache.NATIVE_STAMP).write_text(json.dumps(stamp))
    st, _ = scenario(fx, "a library that does not load", 0, extra_env={"TT_CACHE_DNCACHE_NATIVE_DIR": str(broken)})
    check("  reported, and the managed code did the work", not fx.native and any(e.startswith("native-error cannot load") for e in st["errors"]),
          json.dumps(st))
    (broken / dncache.NATIVE_LIB).write_bytes(b"not what was stamped")
    st, _ = scenario(fx, "a library that does not match its stamp", 0, extra_env={"TT_CACHE_DNCACHE_NATIVE_DIR": str(broken)})
    used("a library that does not match its stamp", st, False)


def native_reuse(fx: Fx):
    """one MSBuild server builds again and again while the library is installed anew, at another path, between the runs: every
    run loads its own, and none stays loaded"""
    print("== dotnet compile cache: the native library in a reused MSBuild process")
    if not shutil.which("cargo"):
        print("  skip (no cargo)")
        return
    sys.path.insert(0, str(TT / "tt-gen"))
    import dncache
    arts = [fx.work / n for n in ("artifact-1", "artifact-2", "artifact-3")]
    why = dncache.native_build(arts[0])
    check("native library built from tt-cache's sources and stamped", why is None, str(why))
    for n, art in enumerate(arts[1:], 2):                  # other bytes, so another copy in the state dir: still a good library
        shutil.copytree(arts[0], art, dirs_exist_ok=True)
        data = (art / dncache.NATIVE_LIB).read_bytes() + bytes([n])
        (art / dncache.NATIVE_LIB).write_bytes(data)
        stamp = json.loads((art / dncache.NATIVE_STAMP).read_text())
        stamp["sha256"] = hashlib.sha256(data).hexdigest()
        (art / dncache.NATIVE_STAMP).write_text(json.dumps(stamp))
    fx.env.update(DOTNET_CLI_USE_MSBUILD_SERVER="1", DOTNET_PROCESSOR_COUNT="1", MSBUILDNODELIMITOFFSET="1000")
    fx.reuse = []
    fx.stop_nodes()
    stayed, reused = set(), 0
    for n, art in enumerate(arts):
        shutil.rmtree(fx.work / "local", ignore_errors=True)        # lookups, compiles and saves every time
        rc, csc, st, _ = fx.build(extra_env={"TT_CACHE_DNCACHE_NATIVE_DIR": str(art)})
        check(f"run {n + 1}: built, the library loaded", rc == 0 and fx.native and st["compiles"] == csc, json.dumps(st))
        live = fx.nodes()
        reused += bool(live & stayed)
        stayed = live
        kept = {pid: sorted({ln.split()[-1] for ln in Path(f"/proc/{pid}/maps").read_text().splitlines() if "libtt_dncache_native" in ln})
                for pid in live}
        check(f"run {n + 1}: {len(live)} MSBuild process(es) stay and none has a library loaded", live and not any(kept.values()),
              str(kept))
    check(f"{reused} of {len(arts) - 1} later runs used the process of an earlier one", reused == len(arts) - 1)


PARTS = {"native": native_library, "native-reuse": native_reuse, "roots-kinds": roots_kinds, **{f"roots-native-{n + 1}": lambda fx, n=n: roots_native(fx, n) for n in range(4)}, **{f"roots-line-{n + 1}": lambda fx, n=n: roots_line(fx, ("writer", "reader")[n // 2], n % 2) for n in range(4)},
         **{f"xml-include-{kind}": lambda fx, kind=kind: xml_include(fx, kind) for kind in ("source", "other", "encoding")},
         "embed-encoding": embed_encoding, "roots-dev": roots_dev, "roots-coverage": roots_coverage,
         **{f"dev-reuse-{how}-{n}": lambda fx, how=how, n=n: dev_reuse(fx, how, n) for how in ("server", "worker") for n in (1, 2)},
         "dev-edits": dev_edits, "dev-branches": dev_branches, "dev-controls": dev_controls,
         **{f"dev-tracked-{n}": lambda fx, n=n: dev_tracked(fx, n) for n in range(1, 12)},
         "late": late_inputs, "inherited": inherited_hook, "custom-core": custom_core_compile, "custom-tool": custom_tool,
         # three parts only so that they can run side by side
         "custom-task-1": lambda fx: custom_task(fx, range(0, 2)), "custom-task-2": lambda fx: custom_task(fx, range(2, 4)),
         "custom-task-3": lambda fx: custom_task(fx, range(4, 7))}

if __name__ == "__main__":
    sys.exit(main())

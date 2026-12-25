#!/usr/bin/env python3
"""Change scenarios for the generated spike solution, plus a plain-MSBuild baseline bench.

  scenarios.py list
  scenarios.py init  DIR [--domains N --files N]   generate + git init + commit
  scenarios.py apply DIR SCENARIO                  apply one change (sources only)
  scenarios.py reset DIR                           undo source changes, keep bin/obj
  scenarios.py bench DIR [SCENARIO...]             for each scenario: warm build, apply,
        time the incremental build, list projects whose CoreCompile ran, run tests,
        then time a cold build of the same tree (what a clean CI checkout pays today)

Edits target Domain.01 / Services.01 / Services.00, so use --domains >= 2.
"""
import argparse, os, re, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))

def edit(path, old, new):
    def f(d):
        p = os.path.join(d, path); s = open(p).read()
        assert old in s, f"{old!r} not in {path}"
        open(p, "w").write(s.replace(old, new, 1))
    return f

def append(path, text):
    def f(d):
        with open(os.path.join(d, path), "a") as fh: fh.write(text)
    return f

def write(path, text):
    def f(d):
        p = os.path.join(d, path); os.makedirs(os.path.dirname(p), exist_ok=True)
        open(p, "w").write(text)
    return f

def delete(path):
    return lambda d: os.remove(os.path.join(d, path))

def combo(*fs):
    def f(d):
        for g in fs: g(d)
    return f

# name -> (description, expected effect, change)
SCENARIOS = {
    "noop": ("nothing changed", "0 compiles",
        lambda d: None),
    "leaf-internal": ("method body in a leaf service", "Services.01 compiles; dependents skip compile (ref asm same)",
        edit("Services.01/Service.cs", '=> "";', '=> "!";')),
    "core-internal": ("private method body at the bottom of the graph", "Core.Common only; ~all dependents just copy",
        edit("Core.Common/Text.cs", "s.Trim().ToLowerInvariant()", "s.Trim().ToLowerInvariant().Replace('_', ' ')")),
    "core-comment": ("comment-only edit in Core.Common", "Core.Common compiles, output identical",
        append("Core.Common/Calc0.cs", "// spike comment\n")),
    "core-public-api": ("new public method in Core.Common", "Common + every Domain/Infra/Service/Test/App",
        edit("Core.Common/Text.cs", "    public static string Normalize", "    public static string Shout(string s) => s.ToUpperInvariant();\n\n    public static string Normalize")),
    "abstractions-public-api": ("new public interface in multi-targeted Core.Abstractions", "everything (both TFMs of the root)",
        append("Core.Abstractions/IClock.cs", "public interface ISpikeMarker { }\n")),
    "mid-public-api": ("new public method in Domain.01", "Domain.01, Infra.01, Services.01, Tests.01, Apps",
        edit("Domain.01/Entity.cs", "public static class Api\n{", "public static class Api\n{\n    public static int Spike() => 1;\n")),
    "add-file": ("new source file in Domain.01", "like mid-public-api (adds a public type)",
        write("Domain.01/Added.cs", "namespace Domain.D01;\n\npublic sealed class Added { public int X => 42; }\n")),
    "delete-file": ("delete a source file in Domain.01", "like mid-public-api (removes a public type)",
        delete("Domain.01/Model1.cs")),
    "embedded-resource": ("edit an embedded resource in Services.00", "Services.00 rebuilds; ref asm same",
        append("Services.00/Templates/welcome.txt", "Second line.\n")),
    "generator-input": ("edit AdditionalFiles input of the source generator", "Domain.01 only (generated type is internal)",
        append("Domain.01/Rules.txt", "domain 01 rule c\n")),
    "generator-code": ("change the source generator itself", "Core.Generators + every Domain (analyzer changed)",
        edit("Core.Generators/RulesGenerator.cs", 'AppendLine("}");', 'AppendLine("  public const string Version = \\"2\\";").AppendLine("}");')),
    "csproj-edit": ("add a property to Infra.01.csproj", "Infra.01 re-evaluates; compile if options change",
        edit("Infra.01/Infra.01.csproj", "<PropertyGroup>", "<PropertyGroup>\n    <NoWarn>$(NoWarn);CS1591</NoWarn>")),
    "shared-props": ("edit Directory.Build.props", "every project",
        edit("Directory.Build.props", "<WarningLevel>4</WarningLevel>", "<WarningLevel>3</WarningLevel>")),
    "package-bump": ("bump Newtonsoft.Json in Directory.Packages.props", "restore + every Infra and dependents",
        edit("Directory.Packages.props", 'Version="13.0.3"', 'Version="13.0.4"')),
    "multi-target-public": ("public change in multi-targeted Shared.Contracts", "Shared.Contracts (2 TFMs) + App.Api",
        edit("Shared.Contracts/Dto.cs", "decimal Amount)", "decimal Amount, string? Note = null)")),
    "branch-switch": ("several unrelated edits at once (typical PR)", "union of leaf-internal, generator-input, multi-target-public",
        lambda d: [SCENARIOS[n][2](d) for n in ("leaf-internal", "generator-input", "multi-target-public")]),
}

def sh(cmd, cwd, check=True, **kw):
    return subprocess.run(cmd, cwd=cwd, check=check, text=True, capture_output=True, **kw)

def reset(d):
    sh(["git", "checkout", "--", "."], d)
    sh(["git", "clean", "-fdq", "-e", "bin", "-e", "obj"], d)

def sln(d):
    return "Spike.slnx" if os.path.exists(os.path.join(d, "Spike.slnx")) else "Spike.sln"

def tfm(d):
    return re.search(r"<TargetFramework>(.*?)</", open(os.path.join(d, "Directory.Build.props")).read()).group(1)

def build(d):
    t = time.monotonic()
    r = sh(["dotnet", "build", sln(d), "-nologo", "-v:q", "-m"], d, check=False)
    dt = time.monotonic() - t
    if r.returncode:
        sys.exit("build failed:\n" + "\n".join(l for l in r.stdout.splitlines() if "error" in l)[:3000])
    return dt

def obj_dlls(d):
    """intermediate assembly per project+TFM: obj/Debug/<tfm>/<Project>.dll; mtime changes iff CoreCompile ran"""
    out = {}
    for proj in os.listdir(d):
        od = os.path.join(d, proj, "obj", "Debug")
        if not os.path.isdir(od): continue
        for tfm in os.listdir(od):
            p = os.path.join(od, tfm, proj + ".dll")
            if os.path.exists(p): out[f"{proj}[{tfm}]"] = os.stat(p).st_mtime_ns
    return out

def run_tests(d):
    bad = []
    for proj in sorted(os.listdir(d)):
        if proj.startswith("Tests."):
            r = sh(["dotnet", f"{proj}/bin/Debug/{tfm(d)}/{proj}.dll"], d, check=False)
            if r.returncode: bad.append(proj)
    return bad

def cold(d):
    for proj in os.listdir(d):
        for sub in ("bin", "obj"):
            p = os.path.join(d, proj, sub)
            if os.path.isdir(p): sh(["rm", "-rf", p], d)
    sh(["dotnet", "build-server", "shutdown"], d, check=False)  # fresh CI agent: no warm compiler server
    return build(d)

def bench(d, names, skip_cold):
    rows = []
    for n in names:
        reset(d); build(d)                       # warm, matches HEAD
        before = obj_dlls(d)
        SCENARIOS[n][2](d)
        inc = build(d)
        after = obj_dlls(d)
        compiled = sorted(k for k in after if before.get(k) != after[k])
        bad = run_tests(d)
        c = None if skip_cold else cold(d)
        rows.append((n, inc, c, compiled, bad))
        print(f"{n:24} incr {inc:6.1f}s  cold {'-' if c is None else f'{c:6.1f}s'}  compiled {len(compiled):3}/{len(after)}  tests {'OK' if not bad else 'FAIL ' + ','.join(bad)}", flush=True)
    reset(d); build(d)
    v = sh(["dotnet", "--version"], d).stdout.strip(); total = len(obj_dlls(d))
    print(f"\nSDK {v}, {tfm(d)}, {sln(d)}, {total} project-TFM builds, {os.cpu_count()} cores")
    print("\n| scenario | expected | incremental | cold | compiled (project[tfm]) |\n|---|---|---|---|---|")
    for n, inc, c, compiled, bad in rows:
        shown = ", ".join(compiled) if len(compiled) <= 6 else f"{len(compiled)} projects"
        print(f"| {n} | {SCENARIOS[n][1]} | {inc:.1f}s | {'-' if c is None else f'{c:.1f}s'} | {shown or '-'}{' **TESTS FAIL**' if bad else ''} |")

def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sp = ap.add_subparsers(dest="cmd", required=True)
    sp.add_parser("list")
    i = sp.add_parser("init"); i.add_argument("dir"); i.add_argument("--domains", default="12"); i.add_argument("--files", default="6")
    i.add_argument("--methods", default="40"); i.add_argument("--tfm", default="net9.0"); i.add_argument("--solution", default="sln")
    a = sp.add_parser("apply"); a.add_argument("dir"); a.add_argument("scenario", choices=SCENARIOS)
    r = sp.add_parser("reset"); r.add_argument("dir")
    b = sp.add_parser("bench"); b.add_argument("dir"); b.add_argument("scenarios", nargs="*"); b.add_argument("--skip-cold", action="store_true")
    x = ap.parse_args()
    if x.cmd == "list":
        for n, (desc, exp, _) in SCENARIOS.items(): print(f"{n:24} {desc}\n{'':24} expect: {exp}")
    elif x.cmd == "init":
        subprocess.run([sys.executable, os.path.join(HERE, "gen.py"), x.dir, "--domains", x.domains, "--files", x.files,
                        "--methods", x.methods, "--tfm", x.tfm, "--solution", x.solution], check=True)
        sh(["git", "init", "-q"], x.dir); sh(["git", "add", "-A"], x.dir)
        sh(["git", "-c", "user.name=spike", "-c", "user.email=spike@localhost", "commit", "-qm", "generated"], x.dir)
    elif x.cmd == "apply": SCENARIOS[x.scenario][2](x.dir)
    elif x.cmd == "reset": reset(x.dir)
    elif x.cmd == "bench": bench(x.dir, x.scenarios or list(SCENARIOS), x.skip_cold)

if __name__ == "__main__":
    main()

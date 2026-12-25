#!/usr/bin/env python3
"""Generate a layered .NET solution for the per-project cache spike.

Layout (D = number of domains):
  Core.Abstractions          public interfaces used by everything
  Core.Common     -> Abstractions
  Core.Generators            netstandard2.0 source generator (analyzer ref)
  Domain.NN       -> Common (+ generator, reads Rules.txt as AdditionalFiles)
  Infra.NN        -> Domain.NN           (Newtonsoft.Json via central versions)
  Services.NN     -> Infra.NN, Domain.NN (Services.00 has an embedded resource)
  Shared.Contracts -> Abstractions      multi-targeted net8.0;net9.0
  App.Api         -> every Services.NN, Shared.Contracts
  App.Worker      -> even Services.NN
  Tests.NN        -> Services.NN         (plain console test runner, no packages)

Usage: gen.py OUT_DIR [--domains N] [--files N] [--methods N] [--tfm net9.0] [--solution sln|slnx]
The SDK is whatever `dotnet` is on PATH (e.g. `mise exec dotnet@10 -- ...`).
--tfm is the main target; multi-targeted projects use the previous major too.
"""
import argparse, os, subprocess, textwrap

def w(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(textwrap.dedent(text).lstrip())

def csproj(refs=(), extra="", sdk="Microsoft.NET.Sdk", exe=False):
    items = "\n".join(f'    <ProjectReference Include="..\\{r}\\{r}.csproj" />' for r in refs)
    out = "\n    <OutputType>Exe</OutputType>" if exe else ""
    return f"""<Project Sdk="{sdk}">
  <PropertyGroup>{out}
  </PropertyGroup>
  <ItemGroup>
{items}
  </ItemGroup>
{extra}</Project>
"""

TFMS = "net8.0;net9.0"

def MULTI(text):
    return text.replace("<PropertyGroup>", f"<PropertyGroup>\n    <TargetFrameworks>{TFMS}</TargetFrameworks>\n    <TargetFramework></TargetFramework>", 1)

def body_class(ns, name, n_methods=40, uses=()):
    usings = "".join(f"using {u};\n" for u in uses)
    methods = []
    for i in range(n_methods):
        methods.append(f"""
    public IReadOnlyList<int> Compute{i}(IEnumerable<int> xs) =>
        xs.Where(x => x % {i + 2} != 0).Select(x => x * {i + 3} + Helper{i}(x)).OrderBy(x => x).ToList();

    private static int Helper{i}(int x)
    {{
        var acc = 0;
        for (var k = 0; k < {i % 5 + 1}; k++) acc += (x ^ k) % {i + 7};
        return acc;
    }}

    public Dictionary<string, List<(int Key, string Value)>> Group{i}(IEnumerable<(int Key, string Value)> rows) =>
        rows.GroupBy(r => r.Value.Length % {i + 3} == 0 ? "even" : $"odd{{r.Key % {i + 2}}}")
            .ToDictionary(g => g.Key, g => g.OrderByDescending(r => r.Key).ThenBy(r => r.Value).ToList());

    public async Task<string> Describe{i}Async(int x, CancellationToken ct = default)
    {{
        await Task.Yield();
        return x switch
        {{
            < 0 => "neg",
            0 => "zero",
            > {i * 10 + 5} and < {i * 10 + 50} => $"mid{{x}}",
            _ => string.Concat(Enumerable.Repeat(x.ToString(), {i % 3 + 1}))
        }};
    }}""")
    return f"""{usings}namespace {ns};

public sealed class {name}
{{{''.join(methods)}
}}
"""

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--domains", type=int, default=12)
    ap.add_argument("--files", type=int, default=6)
    ap.add_argument("--methods", type=int, default=40, help="methods per generated class (compile cost)")
    ap.add_argument("--tfm", default="net9.0")
    ap.add_argument("--solution", choices=["sln", "slnx"], default="sln")
    a = ap.parse_args()
    o, D, F, M = a.out, a.domains, a.files, a.methods
    global TFMS
    major = int(a.tfm[3:].split(".")[0])
    TFMS = f"net{major - 1}.0;{a.tfm}"
    projects = []

    w(f"{o}/Directory.Build.props", """
        <Project>
          <PropertyGroup>
            <TargetFramework>{TFM}</TargetFramework>
            <Nullable>enable</Nullable>
            <ImplicitUsings>enable</ImplicitUsings>
            <Deterministic>true</Deterministic>
            <ContinuousIntegrationBuild>true</ContinuousIntegrationBuild>
            <ProduceReferenceAssembly>true</ProduceReferenceAssembly>
            <EnableSourceControlManagerQueries>false</EnableSourceControlManagerQueries>
            <ManagePackageVersionsCentrally>true</ManagePackageVersionsCentrally>
            <RestorePackagesWithLockFile>true</RestorePackagesWithLockFile>
            <!-- SPIKE-KNOB: flipped by the shared-props scenario -->
            <WarningLevel>4</WarningLevel>
          </PropertyGroup>
        </Project>
        """.replace("{TFM}", a.tfm))
    w(f"{o}/Directory.Packages.props", """
        <Project>
          <ItemGroup>
            <PackageVersion Include="Newtonsoft.Json" Version="13.0.3" />
            <PackageVersion Include="Microsoft.CodeAnalysis.CSharp" Version="4.0.0" />
          </ItemGroup>
        </Project>
        """)
    w(f"{o}/.gitignore", "bin/\nobj/\n*.binlog\n")

    # Core.Abstractions
    p = "Core.Abstractions"; projects.append(p)
    w(f"{o}/{p}/{p}.csproj", MULTI(csproj()))
    w(f"{o}/{p}/IClock.cs", """
        namespace Core.Abstractions;

        public interface IClock { DateTimeOffset Now { get; } }
        public interface IRepository<T> { T? Find(int id); IReadOnlyList<T> All(); }
        """)
    # Core.Common
    p = "Core.Common"; projects.append(p)
    w(f"{o}/{p}/{p}.csproj", csproj(["Core.Abstractions"]))
    w(f"{o}/{p}/Text.cs", """
        namespace Core.Common;

        public static class Text
        {
            public static string Normalize(string s) => Impl(s);

            // SPIKE: internal-edit target (body changes leave the public API untouched)
            private static string Impl(string s) => s.Trim().ToLowerInvariant();
        }
        """)
    for f in range(F):
        w(f"{o}/{p}/Calc{f}.cs", body_class("Core.Common", f"Calc{f}", M))
    # Source generator
    p = "Core.Generators"; projects.append(p)
    w(f"{o}/{p}/{p}.csproj", """
        <Project Sdk="Microsoft.NET.Sdk">
          <PropertyGroup>
            <TargetFramework>netstandard2.0</TargetFramework>
            <ImplicitUsings>disable</ImplicitUsings>
            <LangVersion>latest</LangVersion>
            <EnforceExtendedAnalyzerRules>true</EnforceExtendedAnalyzerRules>
            <IsRoslynComponent>true</IsRoslynComponent>
          </PropertyGroup>
          <ItemGroup>
            <PackageReference Include="Microsoft.CodeAnalysis.CSharp" PrivateAssets="all" />
          </ItemGroup>
        </Project>
        """)
    w(f"{o}/{p}/RulesGenerator.cs", """
        using System.Linq;
        using System.Text;
        using Microsoft.CodeAnalysis;

        namespace Core.Generators;

        [Generator]
        public sealed class RulesGenerator : IIncrementalGenerator
        {
            public void Initialize(IncrementalGeneratorInitializationContext ctx)
            {
                var rules = ctx.AdditionalTextsProvider
                    .Where(t => t.Path.EndsWith("Rules.txt"))
                    .Select((t, ct) => t.GetText(ct)?.ToString() ?? "");
                ctx.RegisterSourceOutput(rules.Collect(), (spc, texts) =>
                {
                    var sb = new StringBuilder();
                    sb.AppendLine("internal static class GeneratedRules {");
                    var i = 0;
                    foreach (var line in texts.SelectMany(t => t.Split('\\n')).Select(l => l.Trim()).Where(l => l.Length > 0))
                        sb.Append("  public const string Rule").Append(i++).Append(" = \\"").Append(line.Replace("\\"", "")).AppendLine("\\";");
                    sb.Append("  public const int Count = ").Append(i).AppendLine(";");
                    sb.AppendLine("}");
                    spc.AddSource("GeneratedRules.g.cs", sb.ToString());
                });
            }
        }
        """)
    gen_ref = """  <ItemGroup>
    <ProjectReference Include="..\\Core.Generators\\Core.Generators.csproj" OutputItemType="Analyzer" ReferenceOutputAssembly="false" />
    <AdditionalFiles Include="Rules.txt" />
  </ItemGroup>
"""
    # Shared.Contracts multi-target
    p = "Shared.Contracts"; projects.append(p)
    w(f"{o}/{p}/{p}.csproj", MULTI(csproj(["Core.Abstractions"])))
    w(f"{o}/{p}/Dto.cs", """
        namespace Shared.Contracts;

        public sealed record OrderDto(int Id, string Name, decimal Amount);
        """)

    for d in range(D):
        nn = f"{d:02d}"
        dom, inf, svc, tst = f"Domain.{nn}", f"Infra.{nn}", f"Services.{nn}", f"Tests.{nn}"
        projects += [dom, inf, svc, tst]
        w(f"{o}/{dom}/{dom}.csproj", csproj(["Core.Common"], gen_ref))
        w(f"{o}/{dom}/Rules.txt", f"domain {nn} rule a\ndomain {nn} rule b\n")
        w(f"{o}/{dom}/Entity.cs", f"""
            namespace Domain.D{nn};

            public sealed record Entity(int Id, string Name);

            public static class Api
            {{
                public static string Describe(Entity e) => $"{{e.Id}}:{{Core.Common.Text.Normalize(e.Name)}}:{{GeneratedRules.Count}}";
            }}
            """)
        for f in range(F):
            w(f"{o}/{dom}/Model{f}.cs", body_class(f"Domain.D{nn}", f"Model{f}", M))
        w(f"{o}/{inf}/{inf}.csproj", csproj([dom], '  <ItemGroup>\n    <PackageReference Include="Newtonsoft.Json" />\n  </ItemGroup>\n'))
        w(f"{o}/{inf}/Store.cs", f"""
            using Newtonsoft.Json;
            using Domain.D{nn};

            namespace Infra.I{nn};

            public sealed class Store : Core.Abstractions.IRepository<Entity>
            {{
                private readonly List<Entity> _items = new() {{ new Entity(1, "One"), new Entity(2, "Two") }};
                public Entity? Find(int id) => _items.FirstOrDefault(e => e.Id == id);
                public IReadOnlyList<Entity> All() => _items;
                public string Dump() => JsonConvert.SerializeObject(_items);
            }}
            """)
        for f in range(F // 2):
            w(f"{o}/{inf}/Adapter{f}.cs", body_class(f"Infra.I{nn}", f"Adapter{f}", M))
        extra = ""
        if d == 0:
            extra = '  <ItemGroup>\n    <EmbeddedResource Include="Templates\\welcome.txt" />\n  </ItemGroup>\n'
            w(f"{o}/{svc}/Templates/welcome.txt", "Welcome to the spike.\n")
        w(f"{o}/{svc}/{svc}.csproj", csproj([inf, dom], extra))
        w(f"{o}/{svc}/Service.cs", f"""
            namespace Services.S{nn};

            public static class Service
            {{
                public static string Run()
                {{
                    var s = new Infra.I{nn}.Store();
                    return string.Join(",", s.All().Select(Domain.D{nn}.Api.Describe)) + Local();
                }}

                // SPIKE: leaf internal-edit target
                private static string Local() => "";
            }}
            """)
        for f in range(F // 2):
            w(f"{o}/{svc}/Flow{f}.cs", body_class(f"Services.S{nn}", f"Flow{f}", M))
        w(f"{o}/{tst}/{tst}.csproj", csproj([svc], exe=True))
        w(f"{o}/{tst}/Program.cs", f"""
            var r = Services.S{nn}.Service.Run();
            if (string.IsNullOrEmpty(r)) {{ Console.Error.WriteLine("FAIL"); return 1; }}
            Console.WriteLine("ok {nn}");
            return 0;
            """)

    svcs = [f"Services.{d:02d}" for d in range(D)]
    projects += ["App.Api", "App.Worker"]
    w(f"{o}/App.Api/App.Api.csproj", csproj(svcs + ["Shared.Contracts"], exe=True))
    w(f"{o}/App.Api/Program.cs", "".join(f"Console.WriteLine(Services.S{d:02d}.Service.Run());\n" for d in range(D)))
    w(f"{o}/App.Worker/App.Worker.csproj", csproj(svcs[::2], exe=True))
    w(f"{o}/App.Worker/Program.cs", "".join(f"Console.WriteLine(Services.S{d:02d}.Service.Run());\n" for d in range(0, D, 2)))

    # .slnx needs SDK 9.0.2xx+
    slnx = "<Solution>\n" + "".join(f'  <Project Path="{p}/{p}.csproj" />\n' for p in projects) + "</Solution>\n"
    if a.solution == "slnx":
        w(f"{o}/Spike.slnx", slnx)
    # classic .sln: what SDK 9.0.1xx and most real repos use
    if a.solution == "slnx":
        print(f"{len(projects)} projects in {o} ({a.tfm}, slnx)")
        return
    # SDK 10+ defaults `new sln` to .slnx and knows --format; SDK 9 does not
    if subprocess.run(["dotnet", "new", "sln", "-n", "Spike", "--format", "sln", "--force"], cwd=o, capture_output=True).returncode:
        subprocess.run(["dotnet", "new", "sln", "-n", "Spike", "--force"], cwd=o, check=True, capture_output=True)
    subprocess.run(["dotnet", "sln", "Spike.sln", "add", *[f"{p}/{p}.csproj" for p in projects]],
                   cwd=o, check=True, capture_output=True)
    print(f"{len(projects)} projects in {o}")

if __name__ == "__main__":
    main()

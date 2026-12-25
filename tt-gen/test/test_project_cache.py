"""Clean graph builds with a cached producer and a consumer that still runs MSBuild."""
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile

TOOL = Path(__file__).resolve().parents[1] / "dncache.py"


@unittest.skipUnless(sys.platform == "linux" and shutil.which("dotnet"), "needs Linux and SDK 10")
class ProjectCache(unittest.TestCase):
    def test_graph_replay(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}

            def run(*args, **extra):
                result = subprocess.run(args, cwd=root, env={**env, **extra}, stdout=subprocess.PIPE,
                                        stderr=subprocess.STDOUT, text=True, timeout=120)
                self.assertEqual(result.returncode, 0, result.stdout)
                return result.stdout.strip()

            if not run("dotnet", "--version").startswith("10."):
                self.skipTest("requires SDK 10")
            lib, app = root / "Lib", root / "App"
            lib.mkdir()
            app.mkdir()
            project = ('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework>'
                       '</PropertyGroup>{}</Project>')
            (lib / "Lib.csproj").write_text(project.format(""))
            (lib / "Foo.cs").write_text("public class Foo {}")
            (app / "App.csproj").write_text(project.format(
                '<ItemGroup><ProjectReference Include="../Lib/Lib.csproj"/></ItemGroup>'))
            (app / "Bar.cs").write_text("public class Bar : Foo {}")
            (root / "All.slnx").write_text('<Solution><Project Path="Lib/Lib.csproj"/><Project Path="App/App.csproj"/></Solution>')
            gen = root / ".turboturbo"
            work = gen / "local/node_modules/pkgs/sln-all/work/build"
            work.mkdir(parents=True)

            def build(*, remove_native=False, keep_state=False):
                for folder in (lib, app):
                    for name in ("bin", "obj"):
                        shutil.rmtree(folder / name, ignore_errors=True)
                if not keep_state:
                    shutil.rmtree(gen / "local/node_modules/state", ignore_errors=True)
                run("dotnet", "restore", "All.slnx", "-p:NuGetAudit=false", "-nr:false")
                hook = run(sys.executable, "-I", TOOL, "prepare", "--gen", gen, "--work", work,
                           "--project-cache", "on").splitlines()[-1]
                self.assertTrue(hook.endswith(".targets"), hook)
                if remove_native:
                    library, = (gen / "local/node_modules/state").rglob("*.so")
                    library.unlink()
                return run("dotnet", "msbuild", "All.slnx", "-graph", "-v:normal", "-p:Configuration=Release",
                           "-p:TtProjectGraph=true", "-nr:false", AfterMicrosoftNETSdkTargets=hook,
                           CustomBeforeMicrosoftCommonTargets=hook.removesuffix(".targets") + ".before.targets")

            env["TT_CACHE_DNCACHE_NATIVE"] = "0"
            self.assertIn("tt-cache project cache: saved", build())
            if native_dir := os.environ.get("TT_CACHE_DNCACHE_NATIVE_DIR"):
                del env["TT_CACHE_DNCACHE_NATIVE"]
                env["TT_CACHE_DNCACHE_NATIVE_DIR"] = native_dir
                replay = build()
                self.assertEqual(replay.count("tt-cache project cache: native hashed"), 2, replay)
                self.assertEqual(replay.count("tt-cache project cache: hit"), 2, replay)
                fallback = build(remove_native=True)
                self.assertIn("tt-cache project cache: using managed hashing", fallback)
                self.assertEqual(fallback.count("tt-cache project cache: hit"), 2, fallback)
            dll = app / "bin/Release/net10.0/Lib.dll"
            original = dll.read_bytes()
            (app / "Bar.cs").write_text("public class Changed : Foo {}")
            self.assertIn("tt-cache project cache: hit", build())
            self.assertEqual(dll.read_bytes(), original)
            self.assertEqual(build().count("tt-cache project cache: hit"), 2)
            for entry in (gen / ".dncache/projects").glob("*.gz"):
                entry.write_bytes(b"broken")
            self.assertIn("tt-cache project cache: saved", build())
            self.assertIn("tt-cache project cache: hit", build())
            (lib / "Foo.cs").write_text("public class Foo { public int N => 1; }")
            self.assertEqual(build().count("tt-cache project cache: miss"), 2)
            self.assertNotEqual(dll.read_bytes(), original)
            # A replayed item's OriginalItemSpec must still identify the producer project.
            (app / "App.csproj").write_text(project.format(
                '<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>'
                '<Target Name="RecordReference" AfterTargets="ResolveProjectReferences">'
                '<WriteLinesToFile File="reference.txt" Overwrite="true" '
                'Lines="@(_ResolvedProjectReferencePaths-&gt;&apos;%(OriginalItemSpec)&apos;)" /></Target>'))
            self.assertIn("tt-cache project cache: hit", build())
            self.assertIn("Lib.csproj", (app / "reference.txt").read_text())

            (lib / "Lib.csproj").write_text(project.format(
                '<ItemGroup><Content Include="*.txt" CopyToOutputDirectory="Always"/></ItemGroup>'))
            for value in ("one", "two"):
                (lib / "note.txt").write_text(value)
                self.assertNotIn("tt-cache project cache: hit", build())
                self.assertEqual((dll.parent / "note.txt").read_text(), value)

            (lib / "Lib.csproj").write_text(project.format("").replace(
                "<TargetFramework>net10.0</TargetFramework>",
                "<TargetFrameworks>net10.0;netstandard2.1</TargetFrameworks>"))
            props = root / "Directory.Build.props"
            props.write_text("<Project><PropertyGroup><DefineConstants>ONE</DefineConstants></PropertyGroup></Project>")
            (lib / "Foo.cs").write_text("public class Foo {\n#if ONE\npublic int N => 1;\n#endif\n}")
            build()
            self.assertEqual(build().count("tt-cache project cache: hit"), 2)
            prior = dll.read_bytes()
            props.write_text(props.read_text().replace("ONE", "TWO"))
            self.assertNotIn("tt-cache project cache: hit", build())
            self.assertNotEqual(dll.read_bytes(), prior)

            # Package the fixture assembly into a private feed. Restore and mutate only this test's NuGet store.
            feed = root / "feed"
            feed.mkdir()
            packages = tempfile.TemporaryDirectory()
            self.addCleanup(packages.cleanup)
            env["NUGET_PACKAGES"] = packages.name
            (root / "NuGet.Config").write_text(
                '<configuration><packageSources><clear/><add key="local" value="feed"/></packageSources></configuration>')
            # Equalize PE overlay lengths across SDK versions without changing assembly metadata.
            size = max(len(original), len(prior))
            original, prior = original.ljust(size, b"\0"), prior.ljust(size, b"\0")
            with zipfile.ZipFile(feed / "Fixture.1.0.0.nupkg", "w") as package:
                package.writestr("Fixture.nuspec", "<package><metadata><id>Fixture</id><version>1.0.0</version>"
                                 "<authors>tt</authors><description>Test</description></metadata></package>")
                package.writestr("lib/net10.0/Lib.dll", original)
            (app / "App.csproj").write_text(project.format(
                '<ItemGroup><PackageReference Include="Fixture" Version="1.0.0"/></ItemGroup>'))
            (root / "All.slnx").write_text('<Solution><Project Path="App/App.csproj"/></Solution>')
            self.assertIn("tt-cache project cache: saved", build())
            self.assertIn("tt-cache project cache: hit", build())
            assembly = Path(packages.name) / "fixture/1.0.0/lib/net10.0/Lib.dll"
            batches = list((gen / "local/node_modules/state/dncache/digests").rglob("*.tsv"))
            self.assertTrue(any(str(assembly) in f.read_text() for f in batches))
            # A second prepare must ignore the prior build's memo even with identical size and mtime.
            stamp = assembly.stat()
            self.assertEqual(len(prior), stamp.st_size)
            assembly.write_bytes(prior)
            os.utime(assembly, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
            self.assertIn("tt-cache project cache: miss", build(keep_state=True))

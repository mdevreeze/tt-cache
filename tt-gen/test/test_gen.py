#!/usr/bin/env python3
"""Regression tests for tt-cache gen / stage.py (stdlib unittest).   tt-gen/test/run.sh  or  python3 -m unittest -v tt-gen/test/test_gen.py

Blockers 1-4 each have their own class; the rest cover findings 5-12.  Tests that need the fixture copy it (without build
products) into a temp dir, so nothing in the repo is touched."""
import codecs
import contextlib
import hashlib
import importlib.util
import io
import json
import os
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
import zipfile
from unittest import mock
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
FIX = REPO / "fixtures" / "mock-monorepo"
spec = importlib.util.spec_from_file_location("gen", REPO / "tt-gen" / "gen.py")
gen = importlib.util.module_from_spec(spec)
sys.modules["gen"] = gen
spec.loader.exec_module(gen)


def run(*cmd, cwd=None, env=None, input=None):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, env=env, input=input, timeout=300)


class Tree:
    """a throw-away repo: <root>/.turboturbo/{pkgs/<slug>/package.json,state/fp/*} + owned files, in a git repo"""

    def __init__(self, cfgs, sub=""):
        """sub: the tt-cache root is <git top>/<sub> (a nested root inside a bigger repo)"""
        self.td = tempfile.TemporaryDirectory(prefix="tt-test-")
        self.top = Path(self.td.name).resolve()
        self.root = (self.top / sub) if sub else self.top
        self.root.mkdir(parents=True, exist_ok=True)
        self.gen = self.root / ".turboturbo"
        (self.gen / "state" / "fp").mkdir(parents=True)
        (self.gen / "local/node_modules/state").mkdir(parents=True)
        for slug, tt in cfgs.items():
            d = self.gen / "pkgs" / slug
            d.mkdir(parents=True)
            (d / "package.json").write_text(json.dumps({"name": f"@tt-cache/{slug}", "tt": tt}))
            (self.gen / "state" / "fp" / f"{slug}.json").write_text("{}")
        (self.root / "owned.txt").write_text("OWNED\n")
        run("git", "init", "-q", cwd=self.top)
        run("git", "add", "owned.txt", cwd=self.root)

    def set(self, slug, **kw):
        """update the `tt` section of a wrapper (modes / cwd / steps / outputs / restores ...)"""
        f = self.gen / "pkgs" / slug / "package.json"
        pj = json.loads(f.read_text())
        pj["tt"].update(kw)
        f.write_text(json.dumps(pj))

    def task(self, slug, task, steps, mode="redirect", cwd=".", **kw):
        """configure one task (fields are per task) the way tt-cache gen writes it"""
        pj = json.loads((self.gen / "pkgs" / slug / "package.json").read_text())["tt"]
        upd = {k: dict(pj.get(k, {}), **{task: v}) for k, v in
               dict(modes=mode, cwd=cwd, steps=steps if isinstance(steps, list) else [steps], **kw).items()}
        self.set(slug, **upd)

    def run_task(self, slug, task, env=None):
        return self.stage("run", slug, task, env=env)

    def stage(self, *a, env=None):
        return run(sys.executable, "-I", str(REPO / "tt-gen" / "stage.py"), "--gen", str(self.gen), *a, cwd=self.root, env=env)

    def w(self, rel, text="x"):
        p = self.root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)
        return p

    def summary(self, tasks):
        p = self.gen / "sum.json"
        p.write_text(json.dumps({"tasks": [{"taskId": f"@tt-cache/{s}#{t}", "cache": {"status": st}, "execution": {"exitCode": rc}}
                                           for s, t, st, rc in tasks]}))
        return str(p)

    def manifest(self, slug, task, files):
        """a tool-owned artifact in the round-4 layout: out/<task>/{MANIFEST, files/<rel>}"""
        import hashlib
        d = self.gen / "pkgs" / slug / "out" / task
        meta = {}
        for rel, content in files.items():
            p = d / "files" / (rel + ".tt-blob")
            if os.path.normpath(str(p)).startswith(str(d / "files") + os.sep):   # a hostile path is only ever a manifest entry
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text(content)
            meta[rel] = {"sha256": hashlib.sha256(content.encode()).hexdigest(), "size": len(content.encode()), "mode": 0o644}
        d.mkdir(parents=True, exist_ok=True)
        (d / "MANIFEST").write_text(json.dumps({"v": 3, "slug": slug, "task": task, "files": meta, "ms": 1}))

    def close(self):
        self.td.cleanup()


CFG = {"a": {"lang": "js", "dir": "a", "outputs": {"build": ["out/a/**"], "bundle": ["out/b/**"], "test": []},
             "restores": {"build": [], "bundle": [["a", "build"]], "test": [["a", "build"]]}},
       "b": {"lang": "js", "dir": "b", "outputs": {"build": ["out/bb/**"]}, "restores": {"build": [["a", "build"]]}}}


class T(unittest.TestCase):
    def setUp(self):
        self.t = Tree(CFG)
        self.addCleanup(self.t.close)


def stage_tracked(root, rels):
    """stage.py's git ownership check, called in-process for a root"""
    sspec = importlib.util.spec_from_file_location("stage_mod", REPO / "tt-gen" / "stage.py")
    sm = importlib.util.module_from_spec(sspec)
    sspec.loader.exec_module(sm)
    sm.ROOT = str(root)
    return sm.tracked(rels)


def fixture_copy():
    td = tempfile.TemporaryDirectory(prefix="tt-fix-")
    dst = Path(td.name) / "repo"
    shutil.copytree(FIX, dst, ignore=shutil.ignore_patterns("node_modules", "bin", "obj", "target", ".venv", ".turbo", "state",
                                                            ".out", "out", "work", "dist", "__pycache__", "schema", ".tt-cache"))
    return td, dst


def gen_cli(root, *a, env=None):
    return run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(root), *a, env=env)


class Findings4to12(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.td, cls.root = fixture_copy()

    @classmethod
    def tearDownClass(cls):
        cls.td.cleanup()

    def fresh(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        return root

    def test_4_key_covers_stage_code_strict_env_and_per_task_fingerprint(self):
        tj = json.loads((self.root / ".turboturbo/turbo.json").read_text())
        self.assertEqual(tj["envMode"], "strict")
        self.assertNotIn("globalDependencies", tj)
        for tid, t in tj["tasks"].items():
            if "#" not in tid:
                continue
            slug = tid.split("#")[0].replace("@tt-cache/", "")
            self.assertNotIn("$TURBO_ROOT$/stage.py", t["inputs"], tid)      # the staging code is keyed through state/fp
            self.assertIn("package.json", t["inputs"], tid)
            self.assertIn(f"$TURBO_ROOT$/state/fp/{slug}.json", t["inputs"], tid)
        rust = tj["tasks"]["@tt-cache/rust-mock-core#build"]["env"]
        for v in ("RUSTFLAGS", "CFLAGS", "CARGO_BUILD_*", "CARGO_INCREMENTAL"):
            self.assertIn(v, rust)
        self.assertIn("DOTNET_*", tj["tasks"]["@tt-cache/dotnet-lib#build"]["env"])
        self.assertIn("SCCACHE_*", tj["globalPassThroughEnv"])

    def test_4_toolchain_probed_per_project_dir(self):
        py = self.root / "py" / "analytics"
        (py / ".python-version").write_text("3.12\n")
        self.addCleanup(lambda: (py / ".python-version").unlink())
        gen._probe_memo.clear()
        a = gen.probe("py", py)
        b = gen.probe("py", self.root / "rust")
        self.assertIn("python", a)
        self.assertEqual(set(a), {"uv", "python"})
        self.assertTrue(any(k[1] == str(py) for k in gen._probe_memo), "probe must run with the project dir as cwd")
        del b

    def test_5_new_parent_msbuild_file_is_noticed_before_cache_lookup(self):
        root = self.fresh()
        self.assertEqual(gen_cli(root, "verify").returncode, 0)
        (root / "Directory.Packages.props").write_text("<Project><PropertyGroup><X>1</X></PropertyGroup></Project>\n")
        (root / "dotnet" / "Directory.Build.props").write_text(
            (root / "dotnet" / "Directory.Build.props").read_text().replace("</Project>", "<Import Project=\"../Directory.Packages.props\"/></Project>"))
        r = gen_cli(root, "verify")
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("STALE", r.stderr)
        self.assertEqual(gen_cli(root).returncode, 0)                                 # tt-cache gen
        self.assertEqual(gen_cli(root, "verify").returncode, 0)

    def test_5_harmless_edit_is_reverified_not_refused(self):
        root = self.fresh()
        p = root / "dotnet" / "Directory.Build.props"
        p.write_text(p.read_text().replace("<Nullable>", "<!-- note --><Nullable>"))
        r = gen_cli(root, "verify")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("re-verified", r.stderr)

    def test_6_link_is_explicit_heuristic_only_suggests(self):
        m = json.loads((self.root / ".turboturbo/manifest.json").read_text())
        self.assertEqual(m["projects"]["js-mock-web"]["links"], ["py-analytics"])
        root = self.fresh()
        (root / "turboturbo.toml").unlink()
        r = gen_cli(root)
        self.assertEqual(r.returncode, 0, r.stderr)
        m = json.loads((root / ".turboturbo/manifest.json").read_text())
        self.assertEqual(m["projects"]["js-mock-web"]["links"], [])
        self.assertNotIn("py/analytics/schema/report.schema.json", m["projects"]["py-analytics"]["outputs"]["build"])
        self.assertIn("suggestion: apps/web reads py/analytics/schema/report.schema.json", r.stdout)
        self.assertIn("NOT applied", r.stdout)

    def test_6_link_config_rejects_tracked_artifact_and_unknown_keys(self):
        root = self.fresh()
        (root / "turboturbo.toml").write_text('[[link]]\nproducer="py/analytics"\nconsumer="apps/web"\nbogus=1\n'
                                              'artifact="py/analytics/pyproject.toml"\n')
        r = gen_cli(root)
        self.assertEqual(r.returncode, 2)

    def test_7_dotnet_outputs_per_tfm_and_outside_repo(self):
        td = tempfile.TemporaryDirectory(prefix="tt-dn-")
        self.addCleanup(td.cleanup)
        root = Path(td.name) / "r"
        (root / "multi").mkdir(parents=True)
        (root / "multi" / "M.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup>'
                                                 '<TargetFrameworks>net8.0;net9.0</TargetFrameworks></PropertyGroup></Project>')
        (root / "abs").mkdir()
        (root / "abs" / "A.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0'
                                               f'</TargetFramework><OutDir>{td.name}/elsewhere/</OutDir></PropertyGroup></Project>')
        (root / "shared").mkdir()
        for n in ("S1", "S2"):
            (root / "shared" / f"{n}.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup>'
                                                         '<TargetFramework>net9.0</TargetFramework></PropertyGroup></Project>')
        ctx = gen.Ctx(root)
        ps = {p.meta["file"]: p for p in gen.discover_dotnet(ctx)}
        self.assertEqual(set(ps), {"multi/M.csproj", "abs/A.csproj", "shared/S1.csproj", "shared/S2.csproj"})
        self.assertEqual(sorted(ps["multi/M.csproj"].tasks["build"]["outputs"]),
                         sorted(f"multi/bin/Release/{t}/**" for t in ("net8.0", "net9.0")),
                         "obj/ intermediates must never be part of the cached outputs")
        self.assertIn("outside the repo", ps["abs/A.csproj"].tasks["build"]["uncached"])
        self.assertEqual(len({p.key for p in ps.values()}), 4)
        gen.uniq_slugs(list(ps.values()))
        gen.check_outputs(ctx, list(ps.values()))
        self.assertTrue(any("ambiguous output ownership" in e and "dotnet-s1" in e and "dotnet-s2" in e for e in ctx.errors), ctx.errors)

    def test_8_rust_retries_without_sccache_only_when_the_wrapper_is_the_problem(self):
        td = tempfile.TemporaryDirectory(prefix="tt-sc-")
        self.addCleanup(td.cleanup)
        bin_ = Path(td.name)
        (bin_ / "cargo").write_text('#!/bin/sh\necho "cargo wrapper=${RUSTC_WRAPPER:-none}" >> "$LOG"\n'
                                    '[ -z "${RUSTC_WRAPPER:-}" ] && [ -z "$REAL_FAIL" ] && exit 0; exit 1\n')
        (bin_ / "sccache").write_text('#!/bin/sh\nexit $SCCACHE_RC\n')
        for f in ("cargo", "sccache"):
            os.chmod(bin_ / f, 0o755)
        cmd = gen.cargo_cmd("build", "x", " --locked")

        def go(sc_rc, real_fail=""):
            log = Path(td.name) / "log"
            log.write_text("")
            env = dict(os.environ, PATH=f"{bin_}:{os.environ['PATH']}", RUSTC_WRAPPER="sccache", SCCACHE_RC=str(sc_rc),
                       LOG=str(log), REAL_FAIL=real_fail)
            r = subprocess.run(["sh", "-c", cmd], env=env, capture_output=True, text=True)
            return r.returncode, log.read_text().split("\n")[:-1]
        self.assertEqual(go(1), (0, ["cargo wrapper=sccache", "cargo wrapper=none"]))           # sccache gone: retried, passes
        rc, calls = go(0)                                                                         # sccache fine: real failure, no retry
        self.assertEqual((rc, calls), (1, ["cargo wrapper=sccache"]))
        self.assertEqual(go(1, "1")[0], 1)                                                        # retry fails too: build fails

    def test_9_workspace_negation_ancestry_and_synthetic_root(self):
        td = tempfile.TemporaryDirectory(prefix="tt-ws-")
        self.addCleanup(td.cleanup)
        r = Path(td.name)
        for d in ("packages/ok", "packages/legacy/z", "node_modules/x", ".turboturbo/pkgs/a", "packages/ok/node_modules/y",
                  "packages/ok/dist/nested"):
            (r / d).mkdir(parents=True)
            (r / d / "package.json").write_text("{}")
        (r / "pnpm-workspace.yaml").write_text('packages:\n  - "**/*"\n  - "!**/legacy/**"\n  - "!packages/ok/dist/**"\n')
        ctx = gen.Ctx(r)
        got = sorted(ctx.rel(p) for p in gen.workspace_dirs(ctx, gen.parse_workspace_globs(ctx)))
        self.assertEqual(got, ["packages/ok"])
        self.assertTrue(any(".turboturbo" in w for w in ctx.warnings))

    @unittest.skipUnless(shutil.which("cargo") and shutil.which("uv"), "needs cargo + uv")
    def test_10_lockless_rust_and_python_refuse_and_never_write_a_lockfile(self):
        td = tempfile.TemporaryDirectory(prefix="tt-lk-")
        self.addCleanup(td.cleanup)
        r = Path(td.name)
        (r / "src").mkdir()
        (r / "Cargo.toml").write_text('[package]\nname="solo"\nversion="0.1.0"\nedition="2021"\n[dependencies]\nitoa="1"\n')
        (r / "src" / "main.rs").write_text("fn main(){}\n")
        (r / "py").mkdir()
        (r / "py" / "pyproject.toml").write_text('[project]\nname="lp"\nversion="0.1"\n[dependency-groups]\ndev=["pytest"]\n')
        ps = gen.discover_rust(gen.Ctx(r)) + gen.discover_python(gen.Ctx(r))
        self.assertEqual(len(ps), 2)
        env = dict(os.environ, W=str(r / "w"), S=str(r / "s"), R=str(r))
        (r / "w").mkdir()
        for p in ps:
            for t, v in p.tasks.items():
                with self.subTest(f"{p.slug}#{t}"):
                    self.assertIn("never creates one", v["uncached"])
                    rc = subprocess.run(["sh", "-c", " && ".join(v["steps"])], cwd=r / (v["cwd"] or "."), env=env,
                                        capture_output=True).returncode
                    self.assertNotEqual(rc, 0, "--locked / --check refuse without a lockfile")
        self.assertFalse((r / "Cargo.lock").exists())
        self.assertFalse((r / "py" / "uv.lock").exists())
        # the real fixture is locked everywhere
        m = json.loads((self.root / ".turboturbo/manifest.json").read_text())
        self.assertTrue(all(not p["uncached"] for p in m["projects"].values()))
        for slug in ("rust-mock-core", "py-analytics", "dotnet-lib"):
            steps = " ".join(json.loads((self.root / f".turboturbo/pkgs/{slug}/package.json").read_text())["tt"]["steps"]["build"])
            self.assertRegex(steps, r"--locked|--check")

    def test_11_check_covers_generated_pnpm_lock(self):
        root = self.fresh()
        self.assertEqual(gen_cli(root, "--check").returncode, 0)
        lock = root / ".turboturbo/pnpm-lock.yaml"
        keep = lock.read_text()
        lock.unlink()
        r = gen_cli(root, "--check")
        self.assertEqual(r.returncode, 1)
        self.assertIn("pnpm-lock.yaml", r.stderr)
        lock.write_text(keep.replace("link:../js-mock-utils", "link:../js-mock-nothing", 1))
        r = gen_cli(root, "--check")
        self.assertEqual(r.returncode, 1)
        self.assertIn("pnpm-lock.yaml", r.stderr)
        self.assertEqual(json.loads((root / ".turboturbo/package.json").read_text())["packageManager"].split("@")[0], "pnpm")

    def test_12_js_key_uses_only_reachable_lock_entries(self):
        text = (FIX / "pnpm-lock.yaml").read_text()
        utils = gen.slice_pnpm_lock(text, ["packages/utils"])
        web = gen.slice_pnpm_lock(text, ["apps/web", "packages/ui-lib", "packages/utils"])
        self.assertLess(len(utils), len(web))
        self.assertLess(len(utils), len(text))
        self.assertIn("esbuild", web)
        self.assertNotIn("esbuild@0.24", utils.replace("\n", " ").split("snapshots:")[0] if "esbuild" not in utils else "")
        # a version bump of something only web reaches does not change utils' slice, but changes web's
        import re
        bumped = re.sub(r"(react-dom@18\.\d+\.\d+)", lambda m: m.group(1) + "-x", text, count=1)
        if bumped != text and "react-dom" not in utils:
            self.assertEqual(gen.slice_pnpm_lock(bumped, ["packages/utils"]), utils)
        self.assertEqual(gen.slice_pnpm_lock("lockfileVersion: '9.0'\n", ["x"]), "lockfileVersion: '9.0'\n")   # unknown layout -> whole file

    def test_12_fingerprints_are_per_language(self):
        root = self.fresh()
        gen.write_fingerprints(root)
        fp = lambda s: json.loads((root / f".turboturbo/state/fp/{s}.json").read_text())["tools"]
        self.assertEqual(set(fp("rust-mock-core")), {"rustc", "cargo"})
        self.assertEqual(set(fp("js-mock-utils")), {"node", "pnpm"})
        self.assertEqual(set(fp("dotnet-lib")), {"dotnet-sdk", "workloads", "android-sdk"})   # workloads + Android SDK decide android builds
        self.assertTrue((root / ".turboturbo/state/locks/js-mock-web.slice").is_file())


# ====================================================================================================== review round 2
def sha(text):
    import hashlib
    return hashlib.sha256(text.encode()).hexdigest()


def load_stage():
    sp = importlib.util.spec_from_file_location("ttstage", REPO / "tt-gen" / "stage.py")
    m = importlib.util.module_from_spec(sp)
    sp.loader.exec_module(m)
    return m


class R5_ProbeCwd(unittest.TestCase):
    def test_rust_probe_runs_in_the_workspace_root_like_the_build(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        m = json.loads((root / ".turboturbo/manifest.json").read_text())
        self.assertEqual(m["projects"]["rust-mock-core"]["dir"], "rust/core")
        self.assertEqual(m["projects"]["rust-mock-core"]["cwd"], "rust")
        self.assertEqual(m["projects"]["py-analytics"]["cwd"], "py/analytics")
        gen._probe_memo.clear()
        gen.write_fingerprints(root)
        rust = [k for k in gen._probe_memo if k[0][0] in ("rustc", "cargo")]
        self.assertTrue(rust)
        self.assertEqual({k[1] for k in rust}, {str(root / "rust")})
        cfg = json.loads((root / ".turboturbo/pkgs/rust-mock-core/package.json").read_text())["tt"]
        self.assertEqual(cfg["cwd"]["build"], "rust")                 # the build's cwd == the probe's cwd


class R6_ExternalGlobMembership(unittest.TestCase):
    def test_new_file_under_an_external_compile_glob_changes_the_graph_hash(self):
        td = tempfile.TemporaryDirectory(prefix="tt-ext-")
        self.addCleanup(td.cleanup)
        r = Path(td.name)
        (r / "Shared").mkdir()
        (r / "Shared/a.cs").write_text("class A{}")
        (r / "App").mkdir()
        (r / "App/App.csproj").write_text("<Project/>")
        ext = {"Shared": [".cs"]}
        before = gen.graph_files(r, ext)
        self.assertEqual(before, gen.graph_files(r, ext))
        (r / "Shared/b.cs").write_text("class B{}")
        after = gen.graph_files(r, ext)
        self.assertNotEqual(before, after)
        (r / "Shared/notes.txt").write_text("x")                       # an unrelated suffix is not membership
        self.assertEqual(after, gen.graph_files(r, ext))
        self.assertNotEqual(gen.sha256_text(json.dumps(before, sort_keys=True)), gen.sha256_text(json.dumps(after, sort_keys=True)))

    def test_end_to_end_verify_notices_the_new_shared_source(self):
        if not shutil.which("dotnet"):
            self.skipTest("no dotnet")
        td = tempfile.TemporaryDirectory(prefix="tt-ext2-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        (r / "Shared").mkdir()
        (r / "Shared/a.cs").write_text("namespace S { public class A {} }")
        (r / "App").mkdir()
        (r / "App/App.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework>'
                                          '</PropertyGroup><ItemGroup><Compile Include="../Shared/**/*.cs" /></ItemGroup></Project>')
        run("git", "init", "-q", cwd=r)
        ctx = gen.Ctx(r)
        files = gen.generate(ctx, with_lock=False)
        if ctx.errors:
            self.skipTest(f"dotnet evaluation unavailable: {ctx.errors}")
        man = json.loads(files["manifest.json"])
        self.assertEqual(man["ext"], {"Shared": [".cs"]})
        self.assertIn("Shared/a.cs", man["projects"]["dotnet-app"]["sharedInputs"])
        for rp, c in files.items():
            (r / ".turboturbo" / rp).parent.mkdir(parents=True, exist_ok=True)
            (r / ".turboturbo" / rp).write_text(c)
        self.assertEqual(gen_cli(r, "verify").returncode, 0)
        (r / "Shared/b.cs").write_text("namespace S { public class B {} }")
        res = gen_cli(r, "verify")                                    # graphSha differs -> re-derived -> real difference
        self.assertEqual(res.returncode, 1, res.stderr)
        self.assertIn("ext:Shared", res.stderr)
        self.assertIn("STALE", res.stderr)


class R7_DotnetRefsAndCollisions(unittest.TestCase):
    def test_tfm_specific_project_references_are_unioned(self):
        if not shutil.which("dotnet"):
            self.skipTest("no dotnet")
        td = tempfile.TemporaryDirectory(prefix="tt-ref-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        for n in ("A", "B"):
            (r / n).mkdir()
        (r / "B/B.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework>'
                                      '</PropertyGroup></Project>')
        (r / "A/A.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFrameworks>net8.0;net9.0</TargetFrameworks>'
                                      '</PropertyGroup><ItemGroup><ProjectReference Include="../B/B.csproj" '
                                      'Condition="\'$(TargetFramework)\'==\'net9.0\'" /></ItemGroup></Project>')
        ps = {p.meta["file"]: p for p in gen.discover_dotnet(gen.Ctx(r))}
        self.assertEqual(ps["A/A.csproj"].deps, {ps["B/B.csproj"].key})

    def test_projects_sharing_output_paths_are_rejected_with_a_clear_error(self):
        ctx = gen.Ctx(Path(tempfile.gettempdir()))
        a, b = gen.Project("dotnet", "S1", "shared", ident="shared/S1.csproj"), gen.Project("dotnet", "S2", "shared", ident="shared/S2.csproj")
        for p in (a, b):
            p.tasks["build"] = gen.task("shared", ["x"], ["shared/bin/Release/net9.0/**", "shared/obj/Release/net9.0/**"])
        gen.check_outputs(ctx, [a, b])
        self.assertEqual(len(ctx.errors), 2, ctx.errors)               # one per overlapping directory pair
        self.assertIn("ambiguous output ownership", ctx.errors[0])


class R8_StoresAndRepairOrder(unittest.TestCase):
    def test_store_restores_share_one_deadline_and_run_in_parallel(self):
        td = tempfile.TemporaryDirectory(prefix="tt-st-")
        self.addCleanup(td.cleanup)
        d = Path(td.name)
        gen_dir = d / ".turboturbo"
        (gen_dir / "local/node_modules/state").mkdir(parents=True)
        (gen_dir / "manifest.json").write_text(json.dumps({"locks": {"pnpm": ["a.lock"], "uv": ["b.lock"], "nuget": ["c.lock"]}}))
        fake = d / "store.sh"
        fake.write_text('#!/bin/sh\n[ "$2" = uv ] && { echo "export FAST_$2=1"; exit 0; }\nsleep 60\necho "export SLOW_$2=1"\n')
        os.chmod(fake, 0o755)
        env = dict(os.environ, TT_CACHE_STORE_SH=str(fake), TT_CACHE_STORE_RESTORE_BUDGET="2", TMPDIR=td.name)
        t0 = time.time()
        r = run("bash", str(REPO / "tt-cache/restore-stores.sh"), str(d), str(gen_dir), env=env)
        el = time.time() - t0
        self.assertLess(el, 6, f"three 60 s stores must cost one 2 s budget, took {el:.1f}s")
        self.assertEqual(r.stdout.strip(), "export FAST_uv=1", "only restores that succeeded export their env")
        env["TT_CACHE_STORE_RESTORE_BUDGET"] = "900"                         # the hard cap is 30 s (checked via the script text)
        self.assertIn('[ "$B" -gt 30 ] && B=30', (REPO / "tt-cache/restore-stores.sh").read_text())

    def test_bin_tt_uses_the_shared_restore_and_never_serial_per_tool_timeouts(self):
        text = (REPO / "bin/tt-cache").read_text()
        self.assertIn("restore-stores.sh", text)
        self.assertNotIn('store.sh" restore', text)

    def test_invalid_artifacts_are_listed_prerequisites_first(self):
        # consumer "aaa" sorts BEFORE its producer "zzz": name order would repair the consumer first and fail on the corrupt producer
        cfgs = {"aaa": {"lang": "js", "dir": "aaa", "outputs": {"build": ["out/aaa/**"]}, "restores": {"build": [["mid", "build"]]}},
                "mid": {"lang": "js", "dir": "mid", "outputs": {"build": ["out/mid/**"]}, "restores": {"build": [["zzz", "build"]]}},
                "zzz": {"lang": "js", "dir": "zzz", "outputs": {"build": ["out/zzz/**"]}, "restores": {"build": []}}}
        t = Tree(cfgs)
        self.addCleanup(t.close)
        for slug in cfgs:                                             # every artifact present but corrupt
            t.manifest(slug, "build", {f"out/{slug}/f.txt": "ok"})
            (t.gen / f"pkgs/{slug}/out/build/files/out/{slug}/f.txt.tt-blob").write_text("EVIL")
        r = t.stage("check", "--run", t.summary([(s, "build", "HIT", None) for s in cfgs]))
        self.assertEqual(r.returncode, 3)
        self.assertEqual((t.gen / "local/node_modules/state/invalid.txt").read_text().split(), ["@tt-cache/zzz#build", "@tt-cache/mid#build", "@tt-cache/aaa#build"])


class R9_PnpmWorkspaces(unittest.TestCase):
    def mk(self, yaml_text):
        td = tempfile.TemporaryDirectory(prefix="tt-pw-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        (r / "package.json").write_text('{"name":"root","private":true}')
        for n in ("a", "b", "legacy"):
            (r / "packages" / n).mkdir(parents=True)
            (r / "packages" / n / "package.json").write_text(json.dumps({"name": f"@t/{n}", "version": "1.0.0"}))
        (r / "pnpm-workspace.yaml").write_text(yaml_text)
        return r

    def test_unparseable_syntax_is_rejected_not_dropped(self):
        for text in ('packages: ["packages/*", "!packages/legacy"]\n', "packages:\n  - 'packages/{a,b}'\n",
                     "packages:\n  - packages/a\n  - *anchor\n", "packages:\n  - packages/a\n  -\n    - x\n"):
            with self.subTest(text=text):
                r = self.mk(text)
                ctx = gen.Ctx(r)
                self.assertEqual(gen.parse_workspace_globs(ctx), [])
                self.assertTrue(ctx.errors, "must be an error, not a silent drop")

    def test_pnpm_enumeration_handles_inline_arrays_and_negation(self):
        if not shutil.which("pnpm"):
            self.skipTest("no pnpm")
        r = self.mk('packages: ["packages/*", "!packages/legacy"]\n')
        ctx = gen.Ctx(r)
        dirs = gen.pnpm_projects(ctx)
        self.assertEqual(sorted(ctx.rel(d) for d in dirs), ["packages/a", "packages/b"])
        ps = gen.discover_js(ctx)
        self.assertEqual(sorted(p.dir for p in ps), ["packages/a", "packages/b"])
        self.assertEqual(ctx.errors, [])

    def test_block_lists_still_parse(self):
        r = self.mk("packages:\n  - 'packages/*'   # all\n  - \"!packages/legacy\"\n")
        ctx = gen.Ctx(r)
        self.assertEqual(gen.parse_workspace_globs(ctx), ["packages/*", "!packages/legacy"])
        self.assertEqual(ctx.errors, [])

    def graph(self, **pkgs):
        """discover_js on packages a, b and legacy with these package.json fields -> (name -> project, warnings)"""
        r = self.mk("packages:\n  - packages/*\n")
        (r / "pnpm-lock.yaml").write_text("lockfileVersion: '9.0'\n")
        for n, fields in pkgs.items():
            (r / "packages" / n / "package.json").write_text(json.dumps(
                {"name": f"@t/{n}", "version": "1.0.0", "scripts": {"build": "true"}, **fields}))
        ctx = gen.Ctx(r)
        with mock.patch.object(gen, "pnpm_projects", lambda c: [r / "packages" / n for n in ("a", "b", "legacy")]):
            ps = {p.meta["name"][3:]: p for p in gen.discover_js(ctx)}
        return ps, [w for w in ctx.warnings if "cycle" in w]

    def test_a_dev_dependency_that_closes_a_cycle_is_left_out_and_uncached(self):
        w = "workspace:*"
        ps, warned = self.graph(a={"devDependencies": {"@t/b": w, "@t/legacy": w}}, b={"dependencies": {"@t/a": w}}, legacy={})
        self.assertEqual(ps["a"].deps, {ps["legacy"].key}, "the dev-dependency outside the cycle stays")
        self.assertEqual(ps["b"].deps, {ps["a"].key})
        self.assertIn("cycle with @t/b", ps["a"].tasks["build"]["uncached"])
        self.assertIsNone(ps["b"].tasks["build"]["uncached"], "its own key is complete; propagate_uncached covers consumers")
        self.assertEqual(len(warned), 1)

    def test_dev_dependencies_without_a_cycle_are_kept_and_cached(self):
        ps, warned = self.graph(a={"devDependencies": {"@t/b": "workspace:*"}}, b={})
        self.assertEqual(ps["a"].deps, {ps["b"].key})
        self.assertIsNone(ps["a"].tasks["build"]["uncached"])
        self.assertEqual(warned, [])

    def test_a_cycle_of_real_dependencies_is_reported_not_cut(self):
        w = "workspace:*"
        ps, warned = self.graph(a={"dependencies": {"@t/b": w}, "devDependencies": {"@t/b": w}}, b={"dependencies": {"@t/a": w}})
        self.assertEqual((ps["a"].deps, ps["b"].deps), ({ps["b"].key}, {ps["a"].key}))
        self.assertEqual(len(warned), 2)
        self.assertIn("not only dev-dependencies", warned[0])


LOCK_MAIN = """lockfileVersion: '9.0'

importers:

  .:
    dependencies:
      left:
        specifier: ^1
        version: 1.0.0

  pkgs/a:
    dependencies:
      dep:
        specifier: ^1
        version: 1.0.0
      sib:
        specifier: workspace:*
        version: link:../b

  pkgs/b:
    dependencies:
      other:
        specifier: ^2
        version: 2.0.0

packages:

  dep@1.0.0:
    resolution: {integrity: sha512-aaa}

  left@1.0.0:
    resolution: {integrity: sha512-lll}

  other@2.0.0:
    resolution: {integrity: sha512-ooo}

  unrelated@3.0.0:
    resolution: {integrity: sha512-uuu}

snapshots:

  dep@1.0.0: {}

  left@1.0.0: {}

  other@2.0.0: {}

  unrelated@3.0.0: {}
"""
LOCK_ENV = """lockfileVersion: '9.0'

importers:

  .:
    configDependencies:
      cfgdep:
        specifier: 1.0.0
        version: 1.0.0

packages:

  cfgdep@1.0.0:
    resolution: {integrity: sha512-ccc}

snapshots:

  cfgdep@1.0.0: {}
"""


class R10_PnpmLockCheckAndSlicing(unittest.TestCase):
    def test_check_fails_when_the_independent_resolution_fails(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        fake = Path(td.name) / "bin"
        fake.mkdir()
        real = shutil.which("pnpm")
        # resolution (`install --lockfile-only`) fails; everything else (ls -r ...) is the real pnpm
        (fake / "pnpm").write_text('#!/bin/sh\ncase "$*" in *--lockfile-only*) if [ ! -f pnpm-lock.yaml ]; then echo "ERR_PNPM_FETCH_404 offline" >&2; exit 1; fi;; esac\n'
                                   f'exec {real} "$@"\n')
        os.chmod(fake / "pnpm", 0o755)
        env = dict(os.environ, PATH=f"{fake}:{os.environ['PATH']}")
        r = run(sys.executable, "-I", str(REPO / "tt-gen/gen.py"), "--root", str(root), "--check", env=env)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr)
        self.assertIn("FAILED", r.stderr)
        self.assertNotIn("is up to date", r.stdout)

    def test_multi_document_lock_is_sliced_per_document(self):
        text = "---\n" + LOCK_ENV + "---\n" + LOCK_MAIN
        sl = gen.slice_pnpm_lock(text, ["pkgs/a"])
        docs = gen.split_docs(sl)
        self.assertEqual(len(docs), 2, "documents must stay documents")
        self.assertIn("cfgdep", docs[0])                                  # config dependencies kept, root importer not overwritten
        self.assertNotIn("left", docs[0])
        self.assertIn("  .:", docs[1])
        self.assertIn("left@1.0.0", docs[1])                              # the MAIN root importer is intact
        self.assertIn("pkgs/b:", docs[1])                                 # workspace link followed
        self.assertIn("other@2.0.0", docs[1])
        self.assertNotIn("unrelated", sl)
        self.assertLess(len(sl), len(text))
        # a change only b reaches does not move a's slice of... but does move the slice that includes b
        bumped = text.replace("sha512-uuu", "sha512-uuX")
        self.assertEqual(gen.slice_pnpm_lock(bumped, ["pkgs/a"]), sl)

    def test_incomplete_traversal_falls_back_to_the_whole_lockfile(self):
        broken_link = LOCK_MAIN.replace("link:../b", "link:../missing")
        self.assertEqual(gen.slice_pnpm_lock(broken_link, ["pkgs/a"]), broken_link)
        dangling = LOCK_MAIN.replace("  dep@1.0.0: {}\n", "")
        self.assertEqual(gen.slice_pnpm_lock(dangling, ["pkgs/a"]), dangling)
        no_importer = "---\n" + LOCK_ENV + "---\n" + LOCK_MAIN
        self.assertEqual(gen.slice_pnpm_lock(no_importer, ["pkgs/zzz"]), no_importer)      # requested importer in no document
        weird = "lockfileVersion: '9.0'\n" + "importers:\n  .:\n    dependencies:\n      x:\n        version: file:../x\n"
        self.assertEqual(gen.slice_pnpm_lock(weird, ["."]), weird)


class R11_NoExecutableGeneratedSource(unittest.TestCase):
    def test_generated_root_has_no_python_and_wrappers_use_the_tt_install(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        gen_dir = root / ".turboturbo"
        self.assertEqual([p for p in gen_dir.rglob("*") if p.suffix in (".py", ".sh", ".pyc") and "node_modules" not in p.parts], [])
        run("git", "init", "-q", cwd=root)
        run("git", "add", "-A", cwd=root)
        r = run("git", "ls-files", "*.py", cwd=root)
        self.assertNotIn(".turboturbo", r.stdout)                       # `git ls-files '*.py'` linters see nothing generated
        for slug in ("js-mock-utils", "rust-mock-core", "py-analytics", "dotnet-lib"):
            sc = json.loads((gen_dir / f"pkgs/{slug}/package.json").read_text())["scripts"]
            for v in sc.values():
                self.assertIn('${TT_CACHE_HOME:?', v)
                self.assertIn("/tt-gen/stage.py", v)
                self.assertNotIn("../../stage.py", v)

    def test_stage_code_version_is_part_of_every_key(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        gen.write_fingerprints(root)
        fp = json.loads((root / ".turboturbo/state/fp/js-mock-utils.json").read_text())
        self.assertEqual(fp["stage"], gen.stage_version())
        tj = json.loads((root / ".turboturbo/turbo.json").read_text())
        for tid, t in tj["tasks"].items():
            if "#" in tid:
                self.assertIn(f"$TURBO_ROOT$/state/fp/{tid.split('#')[0].removeprefix('@tt-cache/')}.json", t["inputs"])
        v0 = gen.stage_version()
        orig = gen.STAGE_FILE
        try:
            tmp = Path(td.name) / "stage.py"
            tmp.write_text(orig.read_text() + "\n# changed\n")
            gen.STAGE_FILE = tmp
            self.assertNotEqual(gen.stage_version(), v0)
        finally:
            gen.STAGE_FILE = orig


class Finding8_Budget(unittest.TestCase):
    def test_sccache_env_respects_shared_deadline_and_probe_timeout(self):
        td = tempfile.TemporaryDirectory(prefix="tt-bud-")
        self.addCleanup(td.cleanup)
        d = Path(td.name)
        (d / "sccache").write_text("#!/bin/sh\nsleep 30\n")
        os.chmod(d / "sccache", 0o755)
        env = dict(os.environ, PATH=f"{d}:{os.environ['PATH']}", RUSTC_WRAPPER="sccache", TT_CACHE_TOOLS_DIR=str(d / "none"),
                   TT_CACHE_DEADLINE=str(int(time.time()) + 2), TT_CACHE_AZURE_SAS="", TT_CACHE_AZURE_SAS_FILE="/nonexistent", HOME=td.name)
        t0 = time.time()
        r = run("bash", "-c", f". {REPO}/tt-cache/sccache.env.sh; echo wrapper=${{RUSTC_WRAPPER:-none}}", env=env)
        self.assertLess(time.time() - t0, 8, "a hanging `sccache --version` must be cut by the budget")
        self.assertIn("wrapper=none", r.stdout)
        env["TT_CACHE_DEADLINE"] = str(int(time.time()) - 5)                           # budget already spent: sccache is skipped at once
        t0 = time.time()
        r = run("bash", "-c", f". {REPO}/tt-cache/sccache.env.sh; echo wrapper=${{RUSTC_WRAPPER:-none}}", env=env)
        self.assertLess(time.time() - t0, 2)
        self.assertIn("wrapper=none", r.stdout)


def write_tree(root, files):
    for rel, text in files.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text)


def temp_repo(case, files, prefix="tt-r4-"):
    td = tempfile.TemporaryDirectory(prefix=prefix)
    case.addCleanup(td.cleanup)
    r = Path(td.name).resolve()
    write_tree(r, files)
    run("git", "init", "-q", cwd=r)
    run("git", "add", "-A", cwd=r)
    return r


def gen_into(case, r):
    ctx = gen.Ctx(r)
    files = gen.generate(ctx, with_lock=False)
    case.assertEqual(ctx.errors, [])
    write_tree(r / ".turboturbo", files)
    return files


LIB = ('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework></PropertyGroup>'
       '<Import Project="../build/custom.props" /></Project>')


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class B1_CustomImportGlobs(unittest.TestCase):
    """the first file under an empty glob that only a CUSTOM imported .props declares, in a hidden Shared/.generated dir"""

    def test_custom_import_is_discovered_and_its_first_file_noticed(self):
        r = temp_repo(self, {"App/App.csproj": LIB, "App/C.cs": "class C{}", "build/custom.props":
                             '<Project><ItemGroup><Compile Include="$(MSBuildThisFileDirectory)../Shared/**/*.cs" /></ItemGroup></Project>'})
        imports = gen.msbuild_imports(r / "App/App.csproj")
        self.assertIn(r / "build/custom.props", imports)
        man = json.loads(gen_into(self, r)["manifest.json"])
        self.assertEqual(man["ext"], {"Shared": [".cs"]})
        self.assertEqual(gen_cli(r, "verify").returncode, 0)
        write_tree(r, {"Shared/.generated/First.cs": "class First{}"})
        res = gen_cli(r, "verify")
        self.assertEqual(res.returncode, 1, res.stderr)
        self.assertIn("ext:Shared", res.stderr)


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class B2_PolicyAtRunTime(unittest.TestCase):
    def test_files_added_after_gen_taint_consumers_without_changing_generated_files(self):
        proj = '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework></PropertyGroup>%s</Project>'
        r = temp_repo(self, {
            "Lib/Lib.csproj": proj % '<ItemGroup><AdditionalFiles Include="../config/**/*" /><Content Include="../extra/server.pfx" /></ItemGroup>',
            "Lib/C.cs": "class C{}", "config/a.txt": "a",
            "App/App.csproj": proj % '<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>', "App/D.cs": "class D{}"})
        before = gen_into(self, r)
        taint = lambda: (self.assertEqual(gen_cli(r, "taint").returncode, 0),
                         json.loads((r / ".turboturbo/local/node_modules/state/uncached.json").read_text())
                         if (r / ".turboturbo/local/node_modules/state/uncached.json").exists() else {})[1]
        write_tree(r, {".env.example": "A=", "Lib/credentials.ts": "x", "config/.npmrc": "registry=https://r.example/\n"})
        self.assertEqual(taint(), {}, "templates, similarly named sources and token-less .npmrc are ordinary inputs")
        for rel, text in {"config/.env.local": "T=1", "extra/server.pfx": "k", "config/credentials": "k", "Lib/.aws/config": "k",
                          "config/.npmrc": "//r.example/:_authToken=zzz\n"}.items():
            with self.subTest(rel):
                write_tree(r, {rel: text})
                unc = taint()
                self.assertIn("@tt-cache/dotnet-lib#build", unc)
                self.assertIn("@tt-cache/dotnet-app#build", unc, "uncached propagates to consumers")
                tj = json.loads((r / ".turboturbo/local/node_modules/state/run.turbo.json").read_text())
                self.assertIs(tj["tasks"]["@tt-cache/dotnet-app#build"]["cache"], False)
                ctx = gen.Ctx(r)
                self.assertEqual(gen._lenient(gen.generate(ctx, with_lock=False))["turbo.json"], before["turbo.json"],
                                 "what is on this machine never changes the generated files")
                (r / rel).unlink()
                if "/.aws/" in rel:
                    (r / rel).parent.rmdir()
        self.assertEqual(taint(), {})

    def test_an_outside_content_file_is_an_input_of_the_key(self):
        r = temp_repo(self, {"App/App.csproj": '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework>'
                             '</PropertyGroup><ItemGroup><Content Include="../assets/data.txt" CopyToOutputDirectory="Always" />'
                             '</ItemGroup></Project>', "App/C.cs": "class C{}", "assets/data.txt": "d"})
        tj = json.loads(gen_into(self, r)["turbo.json"])
        self.assertIn("$TURBO_ROOT$/../assets/data.txt", tj["tasks"]["@tt-cache/dotnet-app#build"]["inputs"])


class B4_RootPackage(unittest.TestCase):
    def test_gen_accepts_dot_slash_dist_and_keeps_tt_scratch_out_of_the_key(self):
        r = temp_repo(self, {"package.json": '{"name":"solo","private":true,"main":"./dist/index.js","scripts":{"build":"node b.js"}}',
                             "pnpm-workspace.yaml": "packages: []\n", "b.js": "",
                             "pnpm-lock.yaml": "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n"})
        res = gen_cli(r)
        self.assertEqual(res.returncode, 0, res.stderr)
        man = json.loads((r / ".turboturbo/manifest.json").read_text())
        self.assertEqual(man["projects"]["js-solo"]["outputs"]["build"], ["dist/**"])
        inputs = json.loads((r / ".turboturbo/turbo.json").read_text())["tasks"]["@tt-cache/js-solo#build"]["inputs"]
        for x in (".git/**", ".turboturbo/*", ".turboturbo/state/*", ".turboturbo/pkgs/*/out/**", "dist/**"):
            self.assertIn(f"!$TURBO_ROOT$/../{x}", inputs)
        self.assertIn("$TURBO_ROOT$/state/fp/js-solo.json", inputs)


class B5_NuGetEncodingsAndFields(unittest.TestCase):
    def test_utf16_proxy_credentials_and_apikeys_are_scrubbed(self):
        td = tempfile.TemporaryDirectory(prefix="tt-nu16-")
        self.addCleanup(td.cleanup)
        f = Path(td.name) / "NuGet.Config"
        xml = ('<?xml version="1.0" encoding="utf-16"?><configuration><config><add key="http_proxy" value="http://proxy.example:8080"/>'
               '<add key="http_proxy.user" value="LEAKUSER"/><add key="http_proxy.password" value="LEAKPASS"/></config>'
               '<apikeys><add key="https://push.example" value="LEAKKEY"/></apikeys>'
               '<packageSources><add key="corp" value="https://pkgs.example/index.json"/></packageSources></configuration>')
        for enc in ("utf-16", "utf-16-le", "utf-16-be"):
            with self.subTest(enc):
                bom = {"utf-16-le": b"\xff\xfe", "utf-16-be": b"\xfe\xff"}.get(enc, b"")
                f.write_bytes(bom + xml.encode(enc))
                out = gen.sanitized_nuget(f)
                self.assertFalse(out.startswith("unparseable"), out)
                for leak in ("LEAKUSER", "LEAKPASS", "LEAKKEY"):
                    self.assertNotIn(leak, out)
                self.assertIn("pkgs.example", out)
                self.assertIn("proxy.example", out)


class B8_PolicyParityAndNestedRoot(unittest.TestCase):
    def test_gen_and_stage_agree_in_any_case_and_negations_are_case_insensitive(self):
        sp = importlib.util.spec_from_file_location("stage_parity", REPO / "tt-gen" / "stage.py")
        sm = importlib.util.module_from_spec(sp)
        sp.loader.exec_module(sm)
        for rel, want in {"a/.ENV": True, "a/.Env.Production.LOCAL": True, "a/Server.KEY": True, "a/.AWS/config": True,
                          "a/Credentials": True, "a/.env.example": False, "a/credentials.ts": False}.items():
            self.assertEqual((gen.is_secret(rel), sm.secret(rel)), (want, want), rel)
        neg = gen.secret_negations("B")
        self.assertIn("!B/**/*.[kK][eE][yY]", neg)
        self.assertIn("!B/**/[nN][uU][gG][eE][tT].[cC][oO][nN][fF][iI][gG]", neg)

    def test_materialize_in_a_nested_root_leaves_tracked_files_alone(self):
        t = Tree({"a": {"lang": "js", "dir": "a", "outputs": {"build": ["a/dist/**"]}, "restores": {"build": []}}}, sub="app")
        self.addCleanup(t.close)
        t.w("a/dist/tracked.js", "OWNED")
        run("git", "add", "-f", "a/dist/tracked.js", cwd=t.root)
        (t.root / "a/dist/tracked.js").unlink()                       # tracked but absent: still the user's path
        t.manifest("a", "build", {"a/dist/tracked.js": "BUILT", "a/dist/new.js": "N"})
        r = t.stage("check", "--run", t.summary([("a", "build", "HIT", 0)]), "--materialize")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((t.root / "a/dist/tracked.js").exists())
        self.assertEqual((t.root / "a/dist/new.js").read_text(), "N")


class B7_BenchWithoutRemote(unittest.TestCase):
    def test_the_remote_only_scenario_is_relabelled(self):
        sp = importlib.util.spec_from_file_location("bench", HERE / "bench.py")
        b = importlib.util.module_from_spec(sp)
        sp.loader.exec_module(b)
        self.assertNotIn("remote", b.restore_label(False))
        self.assertIn("remote", b.restore_label(True))



# ================================================================================= round 5: refuse rather than handle
CSPROJ = ('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework>%s</PropertyGroup>%s</Project>')
BIN = REPO / "bin" / "tt-cache"


def uncached_after_taint(case, r):
    res = gen_cli(r, "taint")
    case.assertEqual(res.returncode, 0, res.stderr)
    f = r / ".turboturbo/local/node_modules/state/uncached.json"
    return (json.loads(f.read_text()) if f.exists() else {}), res.stderr


def js_repo(case, tsconfig_options, extra=None):
    opts = dict({"outDir": "dist", "rootDir": "src"}, **tsconfig_options)
    files = {"package.json": '{"name":"root","private":true}', "pnpm-workspace.yaml": 'packages:\n  - "p/*"\n',
             "pnpm-lock.yaml": "lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n\n  p/lib: {}\n\n  p/app: {}\n",
             "p/lib/package.json": '{"name":"lib","scripts":{"build":"tsc -p tsconfig.json"}}',
             "p/lib/tsconfig.json": json.dumps({"compilerOptions": opts, "include": ["src/**/*"]}),
             "p/lib/src/i.ts": "export const a = 1;\n",
             "p/app/package.json": '{"name":"app","scripts":{"build":"node b.js"},"dependencies":{"lib":"workspace:*"}}',
             "p/app/b.js": ""}
    files.update(extra or {})
    return temp_repo(case, files)


class R5_4_SecretPolicyAndOutputContent(unittest.TestCase):
    TOKEN = "//registry.example/:_authToken=abcdef0123456789\n"
    KEY = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n"

    def setUp(self):
        self.t = Tree(CFG)
        self.addCleanup(self.t.close)

    def capture(self, name, data):
        src = self.t.root / "payload.bin"
        src.write_bytes(data)
        self.t.task("a", "build", f'mkdir -p "$W/out/a" && cp "{src}" "$W/out/a/{name}"')
        shutil.rmtree(self.t.gen / "local/node_modules/state/refused", ignore_errors=True)
        return self.t.run_task("a", "build")

    def test_captured_content_with_a_token_or_private_key_is_refused_archives_included(self):
        import io, tarfile, zipfile
        z, tz = io.BytesIO(), io.BytesIO()
        with zipfile.ZipFile(z, "w", zipfile.ZIP_DEFLATED) as a:
            a.writestr("pkg/c.js", "x=1\n" + self.KEY)
        with tarfile.open(fileobj=tz, mode="w:gz") as a:
            i = tarfile.TarInfo("pkg-1/.env.production")
            i.size = 3
            a.addfile(i, io.BytesIO(b"A=1"))
        n = io.BytesIO()
        with zipfile.ZipFile(n, "w") as a:
            a.writestr("pkg/.npmrc", "registry=https://r.example/\n_password=c2VjcmV0\n")
        for name, data in (("b.js", ("x\n" + self.TOKEN).encode()), ("k.txt", self.KEY.encode()), ("p.whl", z.getvalue()),
                           ("s.tar.gz", tz.getvalue()), ("broken.whl", b"not a zip"), ("n.whl", n.getvalue()),
                           (".npmrc", b"registry=https://r.example/\n//r.example/:username=me\n")):
            with self.subTest(name):
                r = self.capture(name, data)
                self.assertEqual(r.returncode, 1, r.stderr)
                self.assertIn("UNCACHED: a#build:", r.stderr)
                self.assertFalse((self.t.gen / "pkgs/a/out/build").exists(), "nothing is left to be cached")
                self.assertTrue((self.t.gen / "local/node_modules/state/refused/a.build").is_file())
        r = self.capture("ok.js", b"const _auth = false; // -----BEGIN CERTIFICATE-----\n")
        self.assertEqual(r.returncode, 0, r.stderr)
        r = self.capture(".npmrc", b"registry=https://r.example/\n")
        self.assertEqual(r.returncode, 0, "an .npmrc without credentials is an ordinary output")

    def test_restore_validation_checks_content_too(self):
        self.t.manifest("a", "build", {"out/a/x.txt": self.KEY})
        r = self.t.stage("check", "--run", self.t.summary([("a", "build", "HIT", 0)]))
        self.assertEqual(r.returncode, 3, r.stderr)
        self.assertIn("private key", r.stderr)
        shutil.rmtree(self.t.gen / "pkgs/a/out")
        self.t.manifest("a", "build", {"out/a/.npmrc": "always-auth=true\n_password=c2VjcmV0\n"})
        r = self.t.stage("check", "--run", self.t.summary([("a", "build", "HIT", 0)]))
        self.assertEqual(r.returncode, 3, "a restored .npmrc login is refused too")

    def test_a_refused_capture_is_decided_uncached_for_the_rerun(self):
        r = temp_repo(self, {".turboturbo/manifest.json": json.dumps({"projects": {
            "a": {"lang": "py", "dir": "a", "package": "@tt-cache/a", "tasks": ["build"], "closure": [], "links": [], "sharedInputs": []},
            "b": {"lang": "py", "dir": "b", "package": "@tt-cache/b", "tasks": ["build"], "closure": ["a"], "links": [], "sharedInputs": []}}}),
            ".turboturbo/turbo.json": '{"tasks":{"@tt-cache/a#build":{},"@tt-cache/b#build":{}}}', ".turboturbo/local/node_modules/state/refused/a.build": "key inside\n"})
        unc, _ = uncached_after_taint(self, r)
        self.assertEqual(sorted(unc), ["@tt-cache/a#build", "@tt-cache/b#build"])
        self.assertIn("key inside", unc["@tt-cache/a#build"])


class P6_OutputsThatNameTheCheckout(unittest.TestCase):
    """an output that names the folder it was built in is not restored in another one (stage.py ROOT_MARKS, "at" in the MANIFEST)"""

    def setUp(self):
        self.t = Tree(CFG)
        self.addCleanup(self.t.close)

    def capture(self, data):
        src = self.t.top / "payload.bin"
        src.write_bytes(data)
        self.t.task("a", "build", f'mkdir -p "$W/out/a" && cp "{src}" "$W/out/a/x.bin"')
        r = self.t.run_task("a", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        return json.loads((self.t.gen / "pkgs/a/out/build/MANIFEST").read_text())

    def test_the_manifest_notes_the_folder_in_every_form_looked_for(self):
        import base64, io, zipfile
        root = str(self.t.root)
        z = io.BytesIO()
        with zipfile.ZipFile(z, "w", zipfile.ZIP_DEFLATED) as a:
            a.writestr("pkg/a.js", f"// {root}/a.ts")
        named = {"text": f"see {root}/a/x.ts".encode(), "at the end": root.encode(), "utf-16": f"x{root}/a".encode("utf-16-le"),
                 "zip": z.getvalue(), "across a read": b"x" * ((1 << 20) - 5) + root.encode() + b"/a",
                 **{f"base64 {i}": base64.b64encode(b"." * i + f"{root}/a/x.ts".encode()) for i in range(3)}}
        for name, data in named.items():
            with self.subTest(name):
                m = self.capture(data)
                self.assertEqual((m.get("at"), m.get("named")), (root, "out/a/x.bin"))
        for name, data in {"nothing": b"x", "a longer name": f"{root}2/a {root}.old/b {root}-c".encode()}.items():
            with self.subTest(name):
                self.assertNotIn("at", self.capture(data))

    def test_such_an_artifact_is_valid_in_its_own_folder_only(self):
        self.t.manifest("a", "build", {"out/a/x.js": "x"})
        f, hit = self.t.gen / "pkgs/a/out/build/MANIFEST", self.t.summary([("a", "build", "HIT", 0)])
        for at, rc in ((str(self.t.root), 0), ("/home/runner/work/app/app", 3)):
            f.write_text(json.dumps(dict(json.loads(f.read_text()), at=at, named="out/a/x.js")))
            r = self.t.stage("check", "--run", hit)
            self.assertEqual(r.returncode, rc, r.stderr)
        self.assertIn("names that folder: rebuilt here", r.stderr)


class P6_SameKeysInAnotherFolder(unittest.TestCase):
    def test_turbo_does_not_run_through_the_pnpm_shim(self):
        """.bin/turbo exports a NODE_PATH with the checkout's path, and NODE_PATH is part of every JS task's key"""
        text = (REPO / "bin/tt-cache").read_text()
        self.assertNotIn(".bin/turbo", text)
        self.assertIn("node_modules/turbo/bin/turbo", text)


class R5_9_BenchAndE2E(unittest.TestCase):
    def test_bench_snapshots_tracked_files_only_and_keeps_symlinks(self):
        sp = importlib.util.spec_from_file_location("bench_mod", REPO / "tt-gen" / "test" / "bench.py")
        bm = importlib.util.module_from_spec(sp)
        sp.loader.exec_module(bm)
        r = temp_repo(self, {"fix/a.txt": "a", "secret.txt": "S"})
        os.symlink("../secret.txt", r / "fix/link")
        run("git", "add", "-A", cwd=r)
        (r / "fix/.env.local").write_text("TOKEN")
        dst = r / "copy"
        bm.snapshot(r / "fix", dst)
        self.assertEqual(sorted(x.name for x in dst.iterdir()), ["a.txt", "link"])
        self.assertTrue((dst / "link").is_symlink())


# ------------------------------------------------------------------------------------------------ review round 3
def roots(ctx, pdir, files):
    specs, unres = gen.declared_specs(ctx, pdir, files)
    return gen.spec_roots(specs, unres, ctx.rel(pdir))


def ext_roots(ctx, pdir, files):
    specs, unresolved = gen.declared_specs(ctx, pdir, files)
    return gen.spec_roots(specs, unresolved, ctx.rel(pdir))


class F3_DeclaredGlobRoots(unittest.TestCase):
    """finding 3: external Compile watches come from the DECLARED globs, so the first file under an (empty) glob root is noticed"""

    def mk(self, include, shared_files=()):
        td = tempfile.TemporaryDirectory(prefix="tt-roots-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        (r / "App").mkdir()
        (r / "App/App.csproj").write_text(f'<Project Sdk="Microsoft.NET.Sdk"><ItemGroup><Compile Include="{include}" /></ItemGroup></Project>')
        for f in shared_files:
            (r / f).parent.mkdir(parents=True, exist_ok=True)
            (r / f).write_text("x")
        return r

    def test_roots_of_an_empty_or_missing_glob_directory_are_watched(self):
        r = self.mk("..\\Shared\\**\\*.cs")                          # Shared/ does not even exist yet
        found = ext_roots(gen.Ctx(r), r / "App", [r / "App/App.csproj"])
        self.assertEqual(found, {"Shared": {".cs"}})
        before = gen.graph_files(r, {"Shared": [".cs"]})
        (r / "Shared").mkdir()
        (r / "Shared/New.cs").write_text("class N{}")
        self.assertNotEqual(before, gen.graph_files(r, {"Shared": [".cs"]}), "the FIRST file under the glob must change the hash")

    def test_variants(self):
        ctx = lambda r: gen.Ctx(r)
        r = self.mk("../Lib/*.cs;../Other/X.cs;Own/**/*.cs")
        self.assertEqual(ext_roots(ctx(r), r / "App", [r / "App/App.csproj"]), {"Lib": {".cs"}, "Other": {".cs"}})
        r = self.mk("$(Foo)/**/*.cs")
        self.assertEqual(ext_roots(ctx(r), r / "App", [r / "App/App.csproj"]), {".": {"*"}}, "unknown property: watch the repo")
        r = self.mk("../Shared/**")
        self.assertEqual(ext_roots(ctx(r), r / "App", [r / "App/App.csproj"]), {"Shared": {"*"}})
        (r / "App/Broken.props").write_text("<Project")
        self.assertEqual(ext_roots(ctx(r), r / "App", [r / "App/Broken.props"]), {".": {"*"}}, "unparseable import: watch the repo")

    def test_glob_in_an_imported_props_file_is_watched_relative_to_that_file(self):
        r = self.mk("x.cs")
        (r / "Directory.Build.props").write_text('<Project><ItemGroup><Compile Include="$(MSBuildThisFileDirectory)Common/**/*.cs" /></ItemGroup></Project>')
        found = ext_roots(gen.Ctx(r), r / "App", [r / "App/App.csproj", r / "Directory.Build.props"])
        self.assertEqual(found.get("Common"), {".cs"})

    def test_end_to_end_the_first_file_under_an_empty_glob_makes_verify_refuse(self):
        if not shutil.which("dotnet"):
            self.skipTest("no dotnet")
        td = tempfile.TemporaryDirectory(prefix="tt-ext3-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        (r / "Shared").mkdir()
        (r / "Shared/readme.txt").write_text("not a source")
        (r / "App").mkdir()
        (r / "App/Program.cs").write_text("class P{static void Main(){}}")
        (r / "App/App.csproj").write_text('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType><TargetFramework>net9.0</TargetFramework>'
                                          '</PropertyGroup><ItemGroup><Compile Include="../Shared/**/*.cs" /></ItemGroup></Project>')
        run("git", "init", "-q", cwd=r)
        ctx = gen.Ctx(r)
        files = gen.generate(ctx, with_lock=False)
        if ctx.errors:
            self.skipTest(f"dotnet evaluation unavailable: {ctx.errors}")
        man = json.loads(files["manifest.json"])
        self.assertEqual(man["ext"], {"Shared": [".cs"]}, "the declared root is watched although no file matches yet")
        for rp, c in files.items():
            (r / ".turboturbo" / rp).parent.mkdir(parents=True, exist_ok=True)
            (r / ".turboturbo" / rp).write_text(c)
        self.assertEqual(gen_cli(r, "verify").returncode, 0)
        (r / "Shared/New.cs").write_text("namespace S { public class N {} }")
        res = gen_cli(r, "verify")
        self.assertEqual(res.returncode, 1, res.stderr)
        self.assertIn("ext:Shared", res.stderr)
        self.assertIn("STALE", res.stderr)


class F7_LockSlices(unittest.TestCase):
    DOC = """lockfileVersion: '9.0'

settings:
  autoInstallPeers: true

importers:

  .:
    configDependencies:
      cfg-pkg:
        specifier: 1.0.0
        version: 1.0.0+sha512-%(integ)s

  pkg/a:
    dependencies:
      left-pad:
        specifier: ^1.0.0
        version: 1.3.0

packages:

  cfg-pkg@1.0.0:
    resolution: {integrity: sha512-%(integ)s}

  left-pad@1.3.0:
    resolution: {integrity: sha512-LP}

snapshots:

  cfg-pkg@1.0.0: {}

  left-pad@1.3.0: {}
"""

    def test_a_reachable_config_dependency_integrity_changes_the_slice(self):
        a = gen.slice_pnpm_lock(self.DOC % {"integ": "AAAA"}, ["pkg/a"])
        b = gen.slice_pnpm_lock(self.DOC % {"integ": "BBBB"}, ["pkg/a"])
        self.assertNotEqual(a, b)
        self.assertIn("cfg-pkg@1.0.0", a)
        self.assertNotIn("# tt-cache lock slice", a.replace("# tt-cache lock slice v2", ""))

    def test_a_dangling_config_dependency_falls_back_to_the_whole_lockfile(self):
        doc = (self.DOC % {"integ": "AAAA"}).replace("  cfg-pkg@1.0.0: {}\n\n", "")
        self.assertEqual(gen.slice_pnpm_lock(doc, ["pkg/a"]), doc)

    def test_documents_split_on_separator_with_comment_and_never_merge(self):
        env = ("lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    configDependencies:\n      cfg-pkg:\n        specifier: 1.0.0\n"
               "        version: 1.0.0+sha512-%(i)s\n\npackages:\n\n  cfg-pkg@1.0.0:\n    resolution: {integrity: sha512-%(i)s}\n\n"
               "snapshots:\n\n  cfg-pkg@1.0.0: {}\n")
        main = ("lockfileVersion: '9.0'\n\nimporters:\n\n  .:\n    dependencies:\n      left-pad:\n        specifier: ^1.0.0\n"
                "        version: 1.3.0\n\n  pkg/a:\n    dependencies:\n      left-pad:\n        specifier: ^1.0.0\n        version: 1.3.0\n\n"
                "packages:\n\n  left-pad@1.3.0:\n    resolution: {integrity: sha512-LP}\n\nsnapshots:\n\n  left-pad@1.3.0: {}\n")
        for sep in ("---\n", "--- # env document\n", "---   #c\n"):
            with self.subTest(sep=sep):
                docs = gen.split_docs(env % {"i": "AAAA"} + sep + main)
                self.assertEqual(len(docs), 2, docs)
                a = gen.slice_pnpm_lock(env % {"i": "AAAA"} + sep + main, ["pkg/a"])
                b = gen.slice_pnpm_lock(env % {"i": "BBBB"} + sep + main, ["pkg/a"])
                self.assertNotEqual(a, b, "the env document's integrity must stay in the slice (not overwritten by the next document)")
                self.assertIn("left-pad@1.3.0", a)
                self.assertIn("cfg-pkg@1.0.0", a)

    def test_unexpected_separators_or_duplicate_sections_use_the_whole_lockfile(self):
        env = "lockfileVersion: '9.0'\nimporters:\n  .: {}\npackages: {}\nsnapshots: {}\n"
        for bad in ("--- !tag\n", "---  lockfileVersion: x\n", "...\n", "%YAML 1.2\n"):
            text = env + bad + (self.DOC % {"integ": "A"})
            self.assertIsNone(gen.split_docs(text), bad)
            self.assertEqual(gen.slice_pnpm_lock(text, ["pkg/a"]), text)
        dup = (self.DOC % {"integ": "A"}) + "importers:\n\n  .:\n    dependencies: {}\n"
        self.assertEqual(gen.slice_pnpm_lock(dup, ["pkg/a"]), dup)


class F8_RootPackageWithEmptyWorkspace(unittest.TestCase):
    def test_empty_packages_list_keeps_the_root_package_and_its_scripts(self):
        if not shutil.which("pnpm"):
            self.skipTest("no pnpm")
        td = tempfile.TemporaryDirectory(prefix="tt-root-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        (r / "package.json").write_text('{"name":"solo","private":true,"scripts":{"lint":"true","build":"true"}}')
        (r / "pnpm-workspace.yaml").write_text("packages: []\n")
        (r / "pnpm-lock.yaml").write_text("lockfileVersion: '9.0'\n\nimporters:\n\n  .: {}\n")
        ps = gen.discover_js(gen.Ctx(r))
        self.assertEqual([p.dir for p in ps], ["."])
        self.assertIn("lint", ps[0].tasks)
        self.assertIn("build", ps[0].tasks)

    def test_a_real_workspace_still_excludes_the_root(self):
        if not shutil.which("pnpm"):
            self.skipTest("no pnpm")
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        self.assertNotIn(".", [p.dir for p in gen.discover_js(gen.Ctx(root))])


class F9_StoreBudget(unittest.TestCase):
    def setup(self, body):
        td = tempfile.TemporaryDirectory(prefix="tt-st0-")
        self.addCleanup(td.cleanup)
        d = Path(td.name)
        gen_dir = d / ".turboturbo"
        (gen_dir / "local/node_modules/state").mkdir(parents=True)
        (gen_dir / "manifest.json").write_text(json.dumps({"locks": {"pnpm": ["a.lock"], "uv": ["b.lock"], "nuget": ["c.lock"]}}))
        fake = d / "store.sh"
        fake.write_text(body)
        os.chmod(fake, 0o755)
        return d, gen_dir, fake

    def test_budget_zero_skips_the_restores_instead_of_disabling_the_timeout(self):
        d, gen_dir, fake = self.setup(f'#!/bin/sh\ntouch "{{}}/ran-$2"\nsleep 60\necho "export X_$2=1"\n'.replace("{}", "__D__"))
        fake.write_text(fake.read_text().replace("__D__", str(d)))
        for b in ("0", "00"):
            env = dict(os.environ, TT_CACHE_STORE_SH=str(fake), TT_CACHE_STORE_RESTORE_BUDGET=b, TMPDIR=str(d))
            t0 = time.time()
            r = run("bash", str(REPO / "tt-cache/restore-stores.sh"), str(d), str(gen_dir), env=env)
            self.assertLess(time.time() - t0, 5)
            self.assertEqual((r.returncode, r.stdout), (0, ""))
            self.assertEqual(list(d.glob("ran-*")), [], "no store may be started with budget 0")

    def test_one_group_deadline_even_when_a_store_ignores_sigterm(self):
        d, gen_dir, fake = self.setup('#!/bin/bash\ntrap "" TERM\nwhile :; do sleep 1; done\n')
        env = dict(os.environ, TT_CACHE_STORE_SH=str(fake), TT_CACHE_STORE_RESTORE_BUDGET="1", TMPDIR=str(d))
        t0 = time.time()
        r = run("bash", str(REPO / "tt-cache/restore-stores.sh"), str(d), str(gen_dir), env=env)
        el = time.time() - t0
        self.assertLess(el, 5, f"three stuck stores must cost the one 1 s budget, took {el:.1f}s")
        self.assertEqual(r.stdout, "")


class Tester_NuGetSecretsNeverReachTheKey(unittest.TestCase):
    """tester defect: a mixed-case NuGet.Config with credentials; a secret-only change must leave fingerprint and hashes identical"""

    def cfg(self, secret, token, user="svc"):
        return f"""<?xml version="1.0" encoding="utf-8"?>
<Configuration>
  <PackageSources><add key="corp" value="https://{user}:{secret}@pkgs.example/v3/index.json?sig={token}&amp;sv=2024" /></PackageSources>
  <PackageSourceCredentials>
    <corp><add key="Username" value="{user}" /><add key="ClearTextPassword" value="{secret}" /><add key="Password" value="{secret}" /></corp>
  </PackageSourceCredentials>
  <ApiKeys><add key="https://pkgs.example/push" value="{token}" /></ApiKeys>
  <packageSourceCredentials><other Username="{user}" ClearTextPassword="{secret}" Password="{secret}" Token="{token}" /></packageSourceCredentials>
  <config><add key="http_proxy.password" value="{secret}" /><add key="globalPackagesFolder" value="%NUGET_{secret}%/pk" /></config>
  <Foo><ClearTextPassword>{secret}</ClearTextPassword><Auth password="{secret}" user="{user}">{token}</Auth></Foo>
</Configuration>"""

    def test_secret_only_change_gives_identical_fingerprint_and_graph_hash(self):
        td = tempfile.TemporaryDirectory(prefix="tt-nuget-")
        self.addCleanup(td.cleanup)
        r = Path(td.name)
        (r / "App").mkdir()
        f = r / "App/NuGet.Config"
        f.write_text(self.cfg("hunter2", "tok-111"))
        fp1, g1, text1 = gen.nuget_fp(r, ["App/NuGet.Config"]), gen.graph_files(r), gen.sanitized_nuget(f)
        f.write_text(self.cfg("correct-horse", "tok-222", user="someone-else"))
        fp2, g2, text2 = gen.nuget_fp(r, ["App/NuGet.Config"]), gen.graph_files(r), gen.sanitized_nuget(f)
        self.assertEqual(fp1, fp2)
        self.assertEqual(g1, g2, "the graph hash may not move with credentials either")
        self.assertEqual(text1, text2)
        for leak in ("hunter2", "correct-horse", "tok-111", "tok-222", "someone-else", "svc"):
            self.assertNotIn(leak, text1 + text2)
        self.assertIn("pkgs.example", text1)
        f.write_text(self.cfg("hunter2", "tok-111").replace("https://svc:hunter2@pkgs.example", "https://svc:hunter2@evil.example"))
        self.assertNotEqual(fp1, gen.nuget_fp(r, ["App/NuGet.Config"]), "a real change (another feed) still changes the key")

    def test_write_fingerprints_reports_no_change_for_a_secret_only_edit(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        (root / "dotnet/NuGet.Config").write_text(self.cfg("a", "t1"))
        man = json.loads((root / ".turboturbo/manifest.json").read_text())
        for pr in man["projects"].values():
            if pr["lang"] == "dotnet":
                pr["nuget"] = ["dotnet/NuGet.Config"]
        (root / ".turboturbo/manifest.json").write_text(json.dumps(man))
        gen.write_fingerprints(root)
        (root / "dotnet/NuGet.Config").write_text(self.cfg("b", "t2", user="u2"))
        msgs = gen.write_fingerprints(root)
        self.assertEqual([m for m in msgs if "NuGet" in m], [])


# ================================================================================================================ round 4
# Tool-owned outputs: build in a wiped tool-owned dir, capture into out/<task>, never write/delete anything the user owns.
def sha_file(p):
    import hashlib
    return hashlib.sha256(Path(p).read_bytes()).hexdigest()


class S1_ToolOwnedOutputs(T):
    def test_run_captures_only_declared_outputs_into_the_tool_owned_out_dir(self):
        self.t.task("a", "build", ['mkdir -p "$W/out/a/sub" "$W/obj"', 'echo X > "$W/out/a/x.txt"', 'echo Y > "$W/out/a/sub/y.txt"',
                                   'echo junk > "$W/obj/cache"', 'echo o > "$W/other.txt"'])
        r = self.t.run_task("a", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        files = self.t.gen / "pkgs/a/out/build/files"
        self.assertEqual(sorted(str(p.relative_to(files)) for p in files.rglob("*") if p.is_file()), ["out/a/sub/y.txt.tt-blob", "out/a/x.txt.tt-blob"])
        m = json.loads((self.t.gen / "pkgs/a/out/build/MANIFEST").read_text())
        self.assertEqual(m["files"]["out/a/x.txt"]["sha256"], sha("X\n"))
        self.assertFalse((self.t.gen / "local/node_modules/pkgs/a/work/build").exists(), "the redirected work dir is scratch space")
        self.assertFalse((self.t.root / "out").exists(), "a redirected build writes nothing at the real output path")
        self.assertEqual((self.t.root / "owned.txt").read_text(), "OWNED\n")

    def test_a_user_file_at_a_recorded_output_path_survives_a_redirected_run(self):
        self.t.w("out/a/x.txt", "MINE")
        self.t.w("out/a/keep/z.txt", "ALSO MINE")
        self.t.manifest("a", "build", {"out/a/x.txt": "OLD"})
        self.t.task("a", "build", ['mkdir -p "$W/out/a"', 'echo NEW > "$W/out/a/x.txt"'])
        self.assertEqual(self.t.run_task("a", "build").returncode, 0)
        self.assertEqual((self.t.gen / "pkgs/a/out/build/files/out/a/x.txt.tt-blob").read_text(), "NEW\n")
        self.assertEqual((self.t.root / "out/a/x.txt").read_text(), "MINE")
        self.assertEqual((self.t.root / "out/a/keep/z.txt").read_text(), "ALSO MINE")

    def test_capture_refuses_secrets_and_symlinks_and_fails_on_missing_outputs(self):
        for name, steps, refused in [("secret", ['echo T=1 > "$W/out/a/.env.local"'], True),
                                     ("pem", ['echo k > "$W/out/a/x.PEM"'], True),
                                     ("aws dir", ['mkdir -p "$W/out/a/.AWS"', 'echo k > "$W/out/a/.AWS/c"'], True),
                                     ("file link", ['ln -s /etc/hostname "$W/out/a/ln"'], True),
                                     ("dir link", ['ln -s /etc "$W/out/a/dl"'], True),
                                     ("missing", ['rm -rf "$W/out"'], False)]:
            with self.subTest(name):
                shutil.rmtree(self.t.gen / "local/node_modules/state/refused", ignore_errors=True)
                self.t.task("a", "build", ['mkdir -p "$W/out/a"', 'echo 1 > "$W/out/a/ok.txt"'] + steps)
                r = self.t.run_task("a", "build")
                self.assertEqual(r.returncode, 1, r.stderr)
                self.assertFalse((self.t.gen / "pkgs/a/out/build/MANIFEST").exists())
                self.assertEqual((self.t.gen / "local/node_modules/state/refused/a.build").is_file(), refused, r.stderr)

    def test_a_symlink_at_the_output_glob_root_is_a_capture_refusal_then_an_uncached_run(self):
        """finding: stage.py:379 - was FATAL; now refused at capture, re-run uncached (nothing captured), never followed"""
        victim = Path(tempfile.mkdtemp(prefix="tt-victim-"))
        self.addCleanup(shutil.rmtree, victim, True)
        (victim / "x.txt").write_text("V")
        self.t.task("a", "build", ['mkdir -p "$W/out"', f'ln -s "{victim}" "$W/out/a"'])
        r = self.t.run_task("a", "build")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("UNCACHED: a#build", r.stderr)
        self.assertTrue((self.t.gen / "local/node_modules/state/refused/a.build").is_file(), "refused, not fatal: tt-cache run re-runs it uncached")
        self.assertFalse((self.t.gen / "pkgs/a/out/build").exists())
        r = self.t.run_task("a", "build")                                # the uncached re-run of this tt-cache run
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((self.t.gen / "pkgs/a/out/build").exists(), "nothing captured")
        self.assertEqual(sorted(p.name for p in victim.iterdir()), ["x.txt"])

    def test_policy_names_are_exact_not_substrings(self):
        for rel in [".env", ".ENV", ".env.local", "x/.env.production.local", ".env.production", ".env.examples", ".netrc", "credentials", "k/Server.KEY", "a.pem", "b.pfx",
                    "c.p12", ".aws/config", "a/.AWS/x"]:
            self.assertTrue(gen.is_secret(rel), rel)
        for rel in [".env.example", ".ENV.Sample", "a/.env.template", "credentials.ts", "src/credentials.json", "secret-santa.json", "id_rsa.pub.md",
                    "keyboard.ts", "monkey.json", ".npmrc", "NuGet.config", "pemfile.txt"]:
            self.assertFalse(gen.is_secret(rel), rel)
        sm = load_stage()
        for rel in [".env", ".env.local", "a/.env.x.local", ".netrc", "credentials", "k.KEY", "a.p12", ".aws/c"]:
            self.assertTrue(sm.secret(rel), rel)
        for rel in [".env.example", "credentials.ts", "secret-santa.json"]:
            self.assertFalse(sm.secret(rel), rel)

    def test_npmrc_is_a_secret_only_with_credentials(self):
        a = self.t.w("a/.npmrc", "registry=https://registry.example/\n")
        b = self.t.w("b/.npmrc", "//registry.example/:_authToken=abc123\n")
        c = self.t.w("c/.npmrc", "username=me\n_password=c2VjcmV0\n")
        self.assertFalse(gen.is_secret_file("a/.npmrc", a))
        self.assertTrue(gen.is_secret_file("b/.npmrc", b))
        self.assertTrue(gen.is_secret_file("c/.npmrc", c))
        sm = load_stage()
        for p, want in ((a, None), (b, True), (c, True)):
            with open(p, "rb") as f:
                self.assertEqual(bool(sm.leak(".npmrc", f)), bool(want), p)

    def test_shared_inputs_get_the_same_policy(self):
        ctx = gen.Ctx(self.t.root)
        inp = gen.shared_ref("libs/shared/**", ctx)
        for want in ("!$TURBO_ROOT$/../libs/shared/**/.[eE][nN][vV]", next(x for x in inp if "/**/{.[eE][nN][vV].[!eEsStT]*," in x),
                     "!$TURBO_ROOT$/../libs/shared/**/*.[pP][eE][mM]", "!$TURBO_ROOT$/../libs/shared/**/.[aA][wW][sS]/**",
                     "!$TURBO_ROOT$/../libs/shared/**/[nN][uU][gG][eE][tT].[cC][oO][nN][fF][iI][gG]",
                     "!$TURBO_ROOT$/../libs/shared/**/target/**"):
            self.assertIn(want, inp)
        self.assertNotIn("!$TURBO_ROOT$/../libs/shared/**/.[eE][nN][vV].*", inp, "templates like .env.example are ordinary inputs")
        self.assertEqual(gen.shared_ref(".env", ctx), [])
        self.assertTrue(ctx.warnings)

    def test_gen_refuses_secret_or_owned_output_globs(self):
        ctx = gen.Ctx(self.t.root)
        p = gen.Project("js", "p", "p")
        p.tasks["build"] = gen.task("p", ["true"], ["p/dist/.aws/**", "owned.txt"])
        gen.check_outputs(ctx, [p])
        self.assertEqual(len(ctx.errors), 2, ctx.errors)


class S2_CheckAndMaterialize(T):
    def hit(self, *pairs):
        return self.t.summary([(s, t, "HIT", None) for s, t in pairs])

    def test_a_cache_hit_never_overwrites_anything_without_materialize(self):
        self.t.w("out/a/x.txt", "MINE")
        self.t.manifest("a", "build", {"out/a/x.txt": "CACHED", "out/a/new.txt": "N"})
        r = self.t.stage("check", "--run", self.hit(("a", "build")))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.t.root / "out/a/x.txt").read_text(), "MINE")
        self.assertFalse((self.t.root / "out/a/new.txt").exists())

    def test_materialize_creates_missing_accepts_identical_and_reports_collisions_without_overwriting(self):
        self.t.w("out/a/same.txt", "S")
        self.t.w("out/a/mine.txt", "MINE")
        (self.t.root / "out/a/dl").symlink_to("/etc/hostname")
        self.t.manifest("a", "build", {"out/a/same.txt": "S", "out/a/mine.txt": "CACHED", "out/a/new.txt": "N", "out/a/dl": "L",
                                       "out/a/deep/er/f.txt": "D"})
        r = self.t.stage("check", "--run", self.hit(("a", "build")), "--materialize")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("2 written, 1 already identical, 2 collision(s)", r.stderr)
        self.assertIn("COLLISION out/a/mine.txt", r.stderr)
        self.assertEqual((self.t.root / "out/a/mine.txt").read_text(), "MINE")
        self.assertEqual((self.t.root / "out/a/new.txt").read_text(), "N")
        self.assertEqual((self.t.root / "out/a/deep/er/f.txt").read_text(), "D")
        self.assertTrue((self.t.root / "out/a/dl").is_symlink(), "a symlink at the destination is a collision, never followed")
        self.assertNotEqual(Path("/etc/hostname").read_text(), "L")
        self.assertEqual([p for p in (self.t.root / "out/a").rglob(".*tt-tmp*")], [], "no temp files left behind")

    def test_materialize_never_writes_through_a_symlinked_parent_or_over_a_tracked_file(self):
        victim = Path(tempfile.mkdtemp(prefix="tt-victim-"))
        self.addCleanup(shutil.rmtree, victim, True)
        (self.t.root / "out").mkdir()
        (self.t.root / "out/a").symlink_to(victim)
        self.t.manifest("a", "build", {"out/a/x.txt": "X", "owned.txt": "NOT YOURS"})
        self.t.gen.joinpath("pkgs/a/package.json").write_text(json.dumps({"name": "@tt-cache/a", "tt": dict(CFG["a"], outputs={"build": ["out/a/**", "owned.txt"]})}))
        r = self.t.stage("check", "--run", self.hit(("a", "build")), "--materialize")
        self.assertEqual(list(victim.iterdir()), [])
        self.assertEqual((self.t.root / "owned.txt").read_text(), "OWNED\n")
        self.assertIn("COLLISION", r.stderr)

    def test_manifest_paths_are_validated_nothing_written(self):
        for bad in ["/etc/tt-evil", "../owned.txt", "out/a/../../owned.txt", ".git/hooks/x", ".turboturbo/stage.py", "out\\a\\x", "owned.txt"]:
            with self.subTest(bad=bad):
                shutil.rmtree(self.t.gen / "pkgs/a/out", ignore_errors=True)
                self.t.manifest("a", "build", {bad: "EVIL", "out/a/ok.txt": "ok"})
                r = self.t.stage("check", "--run", self.hit(("a", "build")), "--materialize")
                self.assertEqual(r.returncode, 3, r.stderr)
                self.assertEqual((self.t.root / "owned.txt").read_text(), "OWNED\n")
                self.assertFalse((self.t.root / "out/a/ok.txt").exists(), "an invalid artifact publishes nothing")

    def test_corrupt_partial_empty_and_secret_artifacts_are_invalid(self):
        self.t.manifest("a", "build", {"out/a/x.txt": "ok"})
        (self.t.gen / "pkgs/a/out/build/files/out/a/x.txt.tt-blob").write_text("EVIL")
        self.assertEqual(self.t.stage("check", "--run", self.hit(("a", "build"))).returncode, 3)
        shutil.rmtree(self.t.gen / "pkgs/a/out")
        self.t.manifest("a", "build", {})
        self.assertEqual(self.t.stage("check", "--run", self.hit(("a", "build"))).returncode, 3, "empty manifest, outputs declared")
        shutil.rmtree(self.t.gen / "pkgs/a/out")
        self.t.manifest("a", "build", {"out/a/service.pem": "k"})
        self.assertEqual(self.t.stage("check", "--run", self.hit(("a", "build"))).returncode, 3, "secret entry")
        shutil.rmtree(self.t.gen / "pkgs/a/out")
        self.assertEqual(self.t.stage("check", "--run", self.hit(("a", "build"))).returncode, 3, "missing")

    def test_only_tasks_that_succeeded_in_this_run_are_checked_and_extras_are_pruned_from_the_tool_owned_dir(self):
        self.t.manifest("a", "build", {"out/a/x.txt": "ok"})
        stale = self.t.gen / "pkgs/a/out/build/files/out/a/left-over-from-another-version.txt.tt-blob"
        stale.write_text("old")
        self.t.manifest("a", "bundle", {"out/b/z.txt": "z"})
        (self.t.gen / "pkgs/a/out/bundle/files/out/b/z.txt.tt-blob").write_text("CORRUPT")      # failed in this run: not looked at
        r = self.t.stage("check", "--run", self.t.summary([("a", "build", "HIT", None), ("a", "bundle", "MISS", 1)]))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(stale.exists())
        self.assertTrue((self.t.gen / "pkgs/a/out/build/files/out/a/x.txt.tt-blob").exists())

    def test_symlinked_out_dirs_are_invalid_and_never_written_through(self):
        evil = Path(tempfile.mkdtemp(prefix="tt-evil-"))
        self.addCleanup(shutil.rmtree, evil, True)
        (evil / "MANIFEST").write_text("{}")
        (self.t.gen / "pkgs/a/out").mkdir(parents=True)
        (self.t.gen / "pkgs/a/out/build").symlink_to(evil)
        self.assertEqual(self.t.stage("check", "--run", self.hit(("a", "build"))).returncode, 3)
        self.t.task("a", "build", ['mkdir -p "$W/out/a"', 'echo x > "$W/out/a/f.txt"'])
        r = self.t.run_task("a", "build")                             # run replaces the LINK, not what it points to
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(sorted(p.name for p in evil.iterdir()), ["MANIFEST"])
        shutil.rmtree(self.t.gen / "pkgs/a/out")
        (self.t.gen / "pkgs/a/out").symlink_to(evil)                  # the whole out/ dir is a link
        self.assertEqual(self.t.run_task("a", "build").returncode, 1)
        self.assertEqual(sorted(p.name for p in evil.iterdir()), ["MANIFEST"])

    def test_git_ownership_check_fails_closed(self):
        self.t.manifest("a", "build", {"out/a/x.txt": "x"})
        env = dict(os.environ, PATH="/nonexistent")
        r = subprocess.run(["/usr/bin/python3" if os.path.exists("/usr/bin/python3") else sys.executable, "-I", str(REPO / "tt-gen/stage.py"),
                            "--gen", str(self.t.gen), "check", "--run", self.hit(("a", "build")), "--materialize"],
                           capture_output=True, text=True, env=env, cwd=self.t.root)
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertFalse((self.t.root / "out/a/x.txt").exists())

    def test_uncached_handoff_is_private_and_deleted_after_the_run(self):
        cfgs = {"u": {"lang": "js", "dir": "u", "outputs": {"build": ["out/u/**"]}, "restores": {"build": []}, "uncached": {"build": "no lock"}}}
        t = Tree(cfgs)
        self.addCleanup(t.close)
        t.task("u", "build", ['mkdir -p "$W/out/u"', 'echo baked > "$W/out/u/f.txt"'])
        self.assertEqual(t.run_task("u", "build").returncode, 0)
        f = t.gen / "pkgs/u/out/build/files/out/u/f.txt.tt-blob"
        self.assertEqual(stat.S_IMODE(f.stat().st_mode) & 0o077, 0)
        self.assertEqual(stat.S_IMODE((t.gen / "pkgs/u/out/build").stat().st_mode) & 0o077, 0)
        r = t.stage("check", "--run", t.summary([("u", "build", "MISS", 0)]))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((t.gen / "pkgs/u/out/build").exists(), "no copy of an uncached build lingers")

    def test_run_time_uncached_decision_also_makes_the_handoff_private(self):
        (self.t.gen / "local/node_modules/state/uncached.json").write_text(json.dumps({"@tt-cache/a#build": "a .env.local is present"}))
        self.t.task("a", "build", ['mkdir -p "$W/out/a"', 'echo x > "$W/out/a/f.txt"'])
        self.assertEqual(self.t.run_task("a", "build").returncode, 0)
        self.assertEqual(stat.S_IMODE((self.t.gen / "pkgs/a/out/build/files/out/a/f.txt.tt-blob").stat().st_mode) & 0o077, 0)

    def test_invalid_producers_are_listed_before_their_consumers(self):
        self.t.manifest("a", "build", {"out/a/x.txt": "ok"})
        (self.t.gen / "pkgs/a/out/build/files/out/a/x.txt.tt-blob").write_text("EVIL")
        self.t.manifest("b", "build", {"out/bb/y.txt": "ok"})
        (self.t.gen / "pkgs/b/out/build/files/out/bb/y.txt.tt-blob").write_text("EVIL")
        r = self.t.stage("check", "--run", self.hit(("b", "build"), ("a", "build")))
        self.assertEqual(r.returncode, 3)
        self.assertEqual((self.t.gen / "local/node_modules/state/invalid.txt").read_text().split(), ["@tt-cache/a#build", "@tt-cache/b#build"])


# ============================================================================ round 6: Turborepo standard + verification
INPLACE = {"p": {"lang": "js", "dir": "p", "outputs": {"build": ["p/dist/**"]}, "restores": {"build": []}},
           "c": {"lang": "js", "dir": "c", "outputs": {"build": []}, "restores": {"build": [["p", "build"]]}}}


class R6_InPlaceGuards(unittest.TestCase):
    """in-place tasks write only their declared, ignored outputs; never through a symlink, never over a user-owned file"""

    def setUp(self):
        self.t = Tree(INPLACE)
        self.addCleanup(self.t.close)
        self.t.w(".gitignore", "dist/\n")
        self.t.w("p/src.ts", "S")
        run("git", "add", "-A", cwd=self.t.root)
        self.t.task("p", "build", "mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        self.victim = Path(tempfile.mkdtemp(prefix="tt-victim-"))
        self.addCleanup(shutil.rmtree, self.victim, True)
        (self.victim / "p.js").write_text("VICTIM")

    def test_an_inplace_build_writes_its_declared_output_and_caches_it(self):
        self.assertEqual(self.t.run_task("p", "build").returncode, 0)
        self.t.w("p/dist/user-note.txt", "ignored, untouched")             # not at a path the build writes: no collision
        self.t.set("p", outputs={"build": ["p/dist/p.js"]})
        r = self.t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.t.root / "p/dist/p.js").read_text(), "built\n")
        self.assertEqual((self.t.gen / "pkgs/p/out/build/files/p/dist/p.js.tt-blob").read_text(), "built\n")
        self.assertEqual((self.t.root / "p/dist/user-note.txt").read_text(), "ignored, untouched")

    def test_a_rerun_starts_clean_but_only_files_tt_produced_are_removed(self):
        self.t.task("p", "build", "mkdir -p dist && test ! -e dist/p.js && echo built > dist/p.js", mode="inplace", cwd="p")
        self.assertEqual(self.t.run_task("p", "build").returncode, 0)
        self.assertEqual(self.t.run_task("p", "build").returncode, 0, "the previous output was removed first")
        (self.t.root / "p/dist/p.js").write_text("EDITED BY THE USER")
        r = self.t.run_task("p", "build")
        self.assertEqual(r.returncode, 1, "a changed file is not tt-cache's to remove")
        self.assertEqual((self.t.root / "p/dist/p.js").read_text(), "EDITED BY THE USER")

    def test_a_symlinked_output_dir_or_file_is_never_written_through(self):
        """finding: native writes could go through a symlinked dist/"""
        for name, make in (("dir", lambda: os.symlink(self.victim, self.t.root / "p/dist")),
                           ("file inside", lambda: ((self.t.root / "p/dist").mkdir(), os.symlink(self.victim / "p.js", self.t.root / "p/dist/p.js"))),
                           ("parent", lambda: (shutil.move(str(self.t.root / "p"), str(self.victim / "p")), os.symlink(self.victim / "p", self.t.root / "p")))):
            with self.subTest(name):
                make()
                r = self.t.run_task("p", "build")
                self.assertEqual(r.returncode, 1, r.stderr)
                self.assertIn("symlink", r.stderr)
                self.assertEqual((self.victim / "p.js").read_text(), "VICTIM")
                self.assertEqual(sorted(x.name for x in self.victim.iterdir() if x.name != "p"), ["p.js"])
                if (self.t.root / "p").is_symlink():
                    (self.t.root / "p").unlink()
                    shutil.move(str(self.victim / "p"), str(self.t.root / "p"))
                elif (self.t.root / "p/dist").is_symlink():
                    (self.t.root / "p/dist").unlink()
                else:
                    shutil.rmtree(self.t.root / "p/dist")

    def test_a_user_owned_file_in_an_output_dir_refuses_the_task(self):
        self.t.set("p", outputs={"build": ["p/gen/**"]})
        self.t.task("p", "build", "mkdir -p gen && echo built > gen/p.js", mode="inplace", cwd="p")
        self.t.w("p/gen/mine.txt", "MINE")                            # not ignored: the user's
        r = self.t.run_task("p", "build")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("user-owned", r.stderr)
        self.assertFalse((self.t.root / "p/gen/p.js").exists(), "nothing ran")
        run("git", "add", "-A", cwd=self.t.root)                      # tracked: the same
        self.assertEqual(self.t.run_task("p", "build").returncode, 1)
        self.assertEqual((self.t.root / "p/gen/mine.txt").read_text(), "MINE")

    def test_placement_of_producer_outputs_is_validated_and_guarded(self):
        self.t.task("c", "build", "cat ../p/dist/p.js > /dev/null", mode="inplace", cwd="c")
        self.t.w("c/x", "c")
        self.t.manifest("p", "build", {"p/dist/p.js": "FROM CACHE"})
        r = self.t.run_task("c", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.t.root / "p/dist/p.js").read_text(), "FROM CACHE")
        self.t.manifest("p", "build", {"p/dist/p.js": "NEW BUILD"})   # a file tt-cache placed and nobody touched: replaced atomically
        self.assertEqual(self.t.run_task("c", "build").returncode, 0)
        self.assertEqual((self.t.root / "p/dist/p.js").read_text(), "NEW BUILD")
        self.t.w("p/dist/p.js", "stale build product")               # no longer what tt-cache created: a collision, left untouched
        r = self.t.run_task("c", "build")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("COLLISION p/dist/p.js", r.stderr)
        self.assertEqual((self.t.root / "p/dist/p.js").read_text(), "stale build product")
        self.t.manifest("p", "build", {"p/dist/p.js": "FROM CACHE"})
        shutil.rmtree(self.t.root / "p/dist")
        os.symlink(self.victim, self.t.root / "p/dist")
        r = self.t.run_task("c", "build")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertEqual((self.victim / "p.js").read_text(), "VICTIM")
        (self.t.root / "p/dist").unlink()
        (self.t.gen / "pkgs/p/out/build/files/p/dist/p.js.tt-blob").write_text("TAMPERED!!")
        self.assertEqual(self.t.run_task("c", "build").returncode, 3, "an invalid producer artifact is never placed")
        self.assertFalse((self.t.root / "p/dist/p.js").exists())

    def test_fixture_modes(self):
        m = json.loads((FIX / ".turboturbo/manifest.json").read_text())["projects"]
        modes = {f"{s}#{t}": mode for s, p in m.items() for t, mode in p["modes"].items()}
        self.assertEqual(set(modes.values()), {"redirect", "inplace"})
        self.assertEqual(sorted(k for k, v in modes.items() if v == "inplace"),
                         ["js-mock-ui-lib#build", "js-mock-ui-lib#test", "js-mock-utils#build", "js-mock-utils#test",
                          "js-mock-web#build", "js-mock-web#bundle", "js-mock-web#test", "py-analytics#build"])
        self.assertTrue(all(not p["uncached"] for p in m.values()))
        pj = json.loads((FIX / ".turboturbo/pkgs/js-mock-web/package.json").read_text())
        self.assertEqual(pj["scripts"]["bundle"], 'python3 -I "${TT_CACHE_HOME:?run through bin/tt-cache}/tt-gen/stage.py" --gen ../.. run js-mock-web bundle')
        self.assertEqual(pj["tt"]["restores"]["bundle"], [["js-mock-ui-lib", "build"], ["js-mock-utils", "build"], ["py-analytics", "build"]])


class R6_Locks(unittest.TestCase):
    """finding: concurrent runs could delete each other's shared dirs and locks"""

    def test_hold_serializes_runs_on_the_never_deleted_gen_inode_and_lingering_children_are_reaped_before_release(self):
        t = Tree(CFG)
        self.addCleanup(t.close)
        ino = (t.gen).stat().st_ino
        log = t.root / "log"
        cmd = lambda tag: [sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "hold", "--", "sh", "-c",
                           f'echo {tag}-start >> "{log}"; sleep 0.6; echo {tag}-end >> "{log}"; (sleep 30 </dev/null >/dev/null 2>&1 &) ; exit 0']
        env = {k: v for k, v in os.environ.items() if k != "TT_CACHE_LOCKED"}
        env["TT_CACHE_PG_WAIT"] = "1"                                        # a lingering child is a writer: killed after 1 s, then released
        a = subprocess.Popen(cmd("a"), env=env)
        time.sleep(0.2)
        b = subprocess.Popen(cmd("b"), env=env, stderr=subprocess.PIPE, text=True)
        a.wait()
        _, err = b.communicate(timeout=20)
        self.assertEqual(log.read_text().split(), ["a-start", "a-end", "b-start", "b-end"])
        self.assertIn("waiting", err)
        t0 = time.time()                                              # the `sleep 30`s were reaped: the lock is free
        self.assertEqual(subprocess.run(cmd("c")[:-1] + ["true"], env=env, timeout=10).returncode, 0)
        self.assertLess(time.time() - t0, 5)
        self.assertEqual(t.gen.stat().st_ino, ino)

    def test_bin_tt_takes_the_lock_for_gen_run_and_verify_and_never_wipes_shared_dirs(self):
        text = (REPO / "bin/tt-cache").read_text()
        for c in ("gen)", "verify)", "run)"):
            self.assertRegex(text, rf"\n  {re.escape(c)} .*locked ")
        self.assertNotIn("shared-wipe", text)
        self.assertNotRegex(text, r"rm -rf [^\n]*/shared")

    def test_a_shared_build_dir_is_handed_on_only_after_every_writer_of_the_last_task_exited(self):
        t = Tree({"x": {"lang": "rust", "dir": "x", "outputs": {"build": []}, "restores": {"build": []}},
                  "y": {"lang": "rust", "dir": "y", "outputs": {"build": []}, "restores": {"build": []}}})
        self.addCleanup(t.close)
        t.task("x", "build", '(sleep 1; echo late > "$S/late") & echo x > "$S/x"', shared="ws")
        t.task("y", "build", 'test -f "$S/late" && test -f "$S/x"', shared="ws")
        env = dict(os.environ, TT_CACHE_PG_WAIT="20")
        a = subprocess.Popen([sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "run", "x", "build"], env=env)
        time.sleep(0.3)
        r = t.run_task("y", "build", env=env)
        self.assertEqual(a.wait(), 0)
        self.assertEqual(r.returncode, 0, "y ran only after x's background writer finished: " + r.stderr)
        self.assertTrue((t.gen / "local/node_modules/shared/ws.lock").is_file(), "the lock file is never deleted")


class R6_Verify(unittest.TestCase):
    @unittest.skipUnless(all(shutil.which(x) for x in ("cargo", "dotnet", "uv", "pnpm")), "needs the fixture toolchains")
    def test_verify_passes_on_the_fixture_and_catches_an_undeclared_include_str(self):
        td = tempfile.TemporaryDirectory(prefix="tt-verify-test-")
        self.addCleanup(td.cleanup)
        root = Path(td.name) / "repo"
        bm = importlib.util.spec_from_file_location("bench_v", REPO / "tt-gen/test/bench.py")
        b = importlib.util.module_from_spec(bm)
        bm.loader.exec_module(b)
        b.snapshot(FIX, root)
        main = root / "rust/cli/src/main.rs"
        main.write_text(main.read_text().replace("    let a = Args::parse();",
                                                 '    eprintln!("{}", include_str!("../../assets/banner.txt"));\n    let a = Args::parse();'))
        (root / "rust/assets").mkdir()
        (root / "rust/assets/banner.txt").write_text("v1 banner\n")
        run("git", "init", "-q", cwd=root)
        run("git", "add", "-A", cwd=root)
        env = dict(os.environ, TT_CACHE_OFF="1", TT_CACHE_SALT=f"vt{time.time()}")
        env.pop("TT_CACHE_LOCKED", None)
        self.assertEqual(run(str(BIN), "gen", cwd=root, env=env).returncode, 0)
        r = run(str(BIN), "run", "all", cwd=root, env=env)
        self.assertEqual(r.returncode, 0, r.stdout[-2000:] + r.stderr[-2000:])
        r = subprocess.run([str(BIN), "verify", "--sample", "99", "--seed", "7"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr[-3000:])
        self.assertIn("passed (7/7 cache hits verified identical, 0 baseline miss(es)", r.stdout)
        (root / "rust/assets/banner.txt").write_text("v2 banner - nobody declared me\n")    # not an input of any key
        r = run(str(BIN), "run", "build", "--filter=@tt-cache/rust-mock-cli", cwd=root, env=env)
        self.assertIn("HIT", r.stdout)
        r = subprocess.run([str(BIN), "verify", "--sample", "99", "--seed", "7", "--task", "build"], cwd=root, env=env,
                           capture_output=True, text=True, timeout=900)
        self.assertEqual(r.returncode, 1, r.stdout + r.stderr[-3000:])
        self.assertIn("MISMATCH rust-mock-cli#build", r.stdout)
        self.assertIn("rust/target/debug/mock-cli", r.stdout)
        self.assertNotIn("MISMATCH dotnet", r.stdout)



SHARED = {"p": {"lang": "js", "dir": "p", "outputs": {"build": ["d/p.js"]}, "restores": {"build": []}},
          "c": {"lang": "js", "dir": "c", "outputs": {"build": ["d/**"]}, "restores": {"build": [["p", "build"]]}}}
TOKEN = "npm_" + "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8"


def zbytes(members):
    import io as _io, zipfile as _zf
    b = _io.BytesIO()
    with _zf.ZipFile(b, "w") as z:
        for n, d in members.items():
            z.writestr(n, d)
    return b.getvalue()


def load_stage():
    sspec = importlib.util.spec_from_file_location("stage_r7", REPO / "tt-gen" / "stage.py")
    sm = importlib.util.module_from_spec(sspec)
    sspec.loader.exec_module(sm)
    return sm


class R7_Fixes(unittest.TestCase):
    """round 7 review findings, one regression test each"""

    def tree(self, cfg, ignore="dist/\nd/\n"):
        t = Tree(cfg)
        self.addCleanup(t.close)
        t.w(".gitignore", ignore)
        run("git", "add", "-A", cwd=t.root)
        return t

    # 1. stage.py:642 - only files tt-cache created are deleted or replaced
    def test_1_a_preexisting_ignored_file_matching_the_manifest_is_never_deleted_and_a_different_one_is_a_collision(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        t.task("c", "build", "true", mode="inplace", cwd="c")
        t.w("c/x", "c")
        t.w("p/dist/p.js", "built\n")                                   # the user's, byte-identical to what the build writes
        t.manifest("p", "build", {"p/dist/p.js": "built\n"})            # a manifest that "authorizes" it
        self.assertEqual(t.run_task("p", "build").returncode, 1, "what the build would write is not known before it runs")
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "built\n")
        led = t.gen / "local/node_modules/state/created.json"
        self.assertNotIn("p/dist/p.js", json.loads(led.read_text()) if led.exists() else {}, "not created by tt-cache")
        self.assertEqual(t.run_task("p", "build").returncode, 1)
        t.manifest("p", "build", {"p/dist/p.js": "built\n"})
        self.assertTrue((t.root / "p/dist/p.js").exists(), "clean_previous never deletes a file tt-cache did not create")
        t.w("p/dist/p.js", "MINE, different")
        r = t.run_task("c", "build")                                    # placement of p's artifact over it
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("COLLISION p/dist/p.js", r.stderr)
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "MINE, different")

    def test_1_the_ledger_records_identity_mode_and_digest(self):
        t = self.tree(INPLACE)
        t.w("p/src.ts", "S")
        t.task("p", "build", "mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        e = json.loads((t.gen / "local/node_modules/state/created.json").read_text())["p/dist/p.js"]
        self.assertEqual(set(e), {"owner", "dev", "ino", "mode", "size", "mtime_ns", "ctime_ns", "sha256"})
        self.assertEqual(e["sha256"], hashlib.sha256(b"built\n").hexdigest())
        self.assertEqual(e["owner"], "p#build")
        os.chmod(t.root / "p/dist/p.js", 0o600)                         # same bytes, different mode: no longer tt-cache's
        t.task("p", "build", "mkdir -p dist && test ! -e dist/p.js && echo built > dist/p.js", mode="inplace", cwd="p")
        self.assertEqual(t.run_task("p", "build").returncode, 1)
        self.assertTrue((t.root / "p/dist/p.js").exists())

    # 2. stage.py:753 - snapshot after placement; placed files stay the producer's
    def test_2_a_producer_artifact_placed_into_a_shared_dir_is_never_captured_by_the_consumer(self):
        t = self.tree(SHARED)
        t.task("c", "build", "mkdir -p d && echo c > d/c.js", mode="inplace", cwd=".")
        t.manifest("p", "build", {"d/p.js": "FROM P"})
        r = t.run_task("c", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((t.root / "d/p.js").read_text(), "FROM P")
        m = json.loads((t.gen / "pkgs/c/out/build/MANIFEST").read_text())
        self.assertEqual(sorted(m["files"]), ["d/c.js"])
        self.assertEqual(json.loads((t.gen / "local/node_modules/state/created.json").read_text())["d/p.js"]["owner"], "p#build")

    # 3. gen.py:628 / 4. gen.py:1175 - generator
    def gen_fixture(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        return root

    def test_3_a_dotnet_link_command_keeps_the_guarded_restore_and_no_restore_build(self):
        root = self.gen_fixture()
        with open(root / "turboturbo.toml", "a") as f:
            f.write('\n[[link]]\nproducer = "dotnet/Lib"\nproducer_task = "build"\ncommand = "true"\nconsumer = "dotnet/App"\n'
                    'consumer_tasks = ["build"]\nartifact = "dotnet/Lib/gen/x.txt"\n')
        r = gen_cli(root)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        tk = json.loads((root / ".turboturbo/pkgs/dotnet-lib/package.json").read_text())["tt"]
        self.assertEqual(tk["modes"]["build"], "inplace")
        steps = " && ".join(tk["steps"]["build"])
        self.assertIn("dotnet restore Lib.csproj --locked-mode", steps)
        self.assertIn("dotnet build Lib.csproj --no-restore", steps)
        self.assertNotRegex(steps, r"dotnet build Lib\.csproj -c")
        self.assertTrue(steps.endswith("&& true"))

    def test_4_a_tsconfig_outdir_with_tracked_files_refuses_the_in_place_build(self):
        root = self.gen_fixture()
        (root / "packages/utils/dist").mkdir(exist_ok=True)
        (root / "packages/utils/dist/KEEP.md").write_text("owned\n")
        run("git", "init", "-q", cwd=root)
        run("git", "add", "-A", cwd=root)
        run("git", "add", "-f", "packages/utils/dist/KEEP.md", cwd=root)
        r = gen_cli(root)
        self.assertIn("contains git-tracked files", r.stdout + r.stderr)
        tk = json.loads((root / ".turboturbo/pkgs/js-mock-utils/package.json").read_text())["tt"]
        self.assertEqual(tk["steps"]["build"][-1], "false", "refused: never runs tsc into a dir holding owned files")
        self.assertNotIn("dist", json.dumps(tk["outputs"].get("build", [])))

    # 5. secrets: nested archives, task logs
    def test_5_nested_archives_are_inspected_recursively_with_caps(self):
        sm = load_stage()
        import io as _io
        inner = zbytes({"pkg/.env": "X=1"})
        outer = zbytes({"lib/inner.zip": inner})
        self.assertIn("inner.zip!pkg/.env", sm.leak("out/a.whl", _io.BytesIO(outer)) or "")
        tok = zbytes({"a/b.txt": TOKEN})
        self.assertIsNotNone(sm.leak("x.nupkg", _io.BytesIO(zbytes({"n.zip": zbytes({"m.jar": tok})}))))
        deep = zbytes({"ok.txt": "fine"})
        for i in range(sm.ARCHIVE_DEPTH + 1):
            deep = zbytes({f"l{i}.zip": deep})
        self.assertIn("deeper", sm.leak("d.zip", _io.BytesIO(deep)) or "")
        sm.ARCHIVE_BUDGET = 10
        self.assertIn("MiB", sm.leak("b.zip", _io.BytesIO(zbytes({"big.txt": "y" * 100}))) or "")
        sm.ARCHIVE_BUDGET = 1 << 20
        self.assertIsNone(sm.leak("fine.zip", _io.BytesIO(zbytes({"z.zip": zbytes({"a.txt": "hello"})}))))

    def test_5_a_token_printed_by_a_build_never_reaches_the_task_log(self):
        t = self.tree(CFG)
        t.task("a", "build", ['mkdir -p "$W/out/a"', 'echo ok > "$W/out/a/f.txt"', f'echo "token={TOKEN}"',
                              f'echo "//r/:_authToken=abcdefgh12345" >&2',
                              'printf -- "-----BEGIN RSA PRIVATE KEY-----\\nMIIsecret\\n-----END RSA PRIVATE KEY-----\\nafter\\n"'])
        r = t.run_task("a", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn(TOKEN, r.stdout + r.stderr)
        self.assertNotIn("abcdefgh12345", r.stdout + r.stderr)
        self.assertNotIn("MIIsecret", r.stdout + r.stderr)
        self.assertIn("token=[secret redacted by tt-cache]", r.stdout)
        self.assertIn("after", r.stdout)

    # 6. stage.py:794 - a refused producer hands its outputs to this run's consumers only
    def test_6_a_refused_capture_is_handed_off_run_locally_and_the_consumer_builds(self):
        t = self.tree(CFG)
        t.task("a", "build", ['mkdir -p "$W/out/a"', f'echo "{TOKEN}" > "$W/out/a/f.txt"'])
        t.task("b", "build", ['mkdir -p "$W/out/bb"', 'cat "$TT_CACHE_DEP_A_BUILD/out/a/f.txt" > /dev/null', 'echo b > "$W/out/bb/g"'])
        self.assertEqual(t.run_task("a", "build").returncode, 1)
        self.assertTrue((t.gen / "local/node_modules/state/refused/a.build").is_file())
        (t.gen / "local/node_modules/state/uncached.json").write_text(json.dumps({"@tt-cache/a#build": "refused", "@tt-cache/b#build": "depends on a"}))
        r = t.run_task("a", "build")                                     # the uncached re-run
        self.assertEqual(r.returncode, 0, r.stderr)
        art = t.gen / "pkgs/a/out/build"
        self.assertTrue(json.loads((art / "MANIFEST").read_text()).get("handoff"))
        self.assertEqual(stat.S_IMODE((art / "files/out/a/f.txt.tt-blob").stat().st_mode) & 0o077, 0, "private")
        r = t.run_task("b", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        r = t.stage("check", "--run", t.summary([("a", "build", "MISS", 0), ("b", "build", "MISS", 0)]))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse(art.exists(), "the handoff is deleted when the run ends")
        (t.gen / "local/node_modules/state/refused/a.build").unlink()
        t.manifest("a", "build", {"out/a/f.txt": "x"})
        m = json.loads((art / "MANIFEST").read_text()); m["handoff"] = True; (art / "MANIFEST").write_text(json.dumps(m))
        self.assertEqual(t.run_task("b", "build").returncode, 3, "a handoff outside its run is invalid")

    # 7. stage.py:1105 - SIGTERM to the lock holder
    def test_7_sigterm_to_the_lock_holder_reaches_the_group_and_the_lock_waits_for_background_writers(self):
        t = Tree(CFG)
        self.addCleanup(t.close)
        log = t.root / "log"
        env = {k: v for k, v in os.environ.items() if k != "TT_CACHE_LOCKED"}
        env["TT_CACHE_PG_WAIT"] = "20"
        body = (f'( trap "" TERM; sleep 1.5; echo bg-end >> "{log}" ) & '
                f'trap "echo fg-term >> {log}; exit 143" TERM; echo fg-start >> "{log}"; sleep 30 & wait')
        a = subprocess.Popen([sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "hold", "--", "sh", "-c", body],
                             env=env, start_new_session=True)
        for _ in range(100):
            if log.exists():
                break
            time.sleep(0.05)
        a.send_signal(signal.SIGTERM)
        b = subprocess.run([sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "hold", "--", "sh", "-c",
                            f'echo next >> "{log}"'], env=env, timeout=30)
        a.wait(10)
        self.assertEqual(b.returncode, 0)
        self.assertEqual(log.read_text().split(), ["fg-start", "fg-term", "bg-end", "next"])

    # 8. verify.py:101
    def test_8_verify_sample_zero_is_an_error_and_hits_are_told_apart_from_misses(self):
        r = run(sys.executable, "-I", str(REPO / "tt-gen/verify.py"), "--sample", "0")
        self.assertEqual(r.returncode, 2, r.stderr)
        self.assertIn("--sample must be at least 1", r.stderr)
        vspec = importlib.util.spec_from_file_location("verify_r7", REPO / "tt-gen" / "verify.py")
        vm = importlib.util.module_from_spec(vspec)
        vspec.loader.exec_module(vm)
        with tempfile.TemporaryDirectory() as d:
            runs = Path(d) / ".turbo/runs"
            runs.mkdir(parents=True)
            (runs / "1.json").write_text(json.dumps({"tasks": [{"taskId": "@tt-cache/a#build", "cache": {"status": "HIT"}},
                                                               {"taskId": "@tt-cache/b#build", "cache": {"status": "MISS"}}]}))
            self.assertEqual(vm.hits(Path(d)), {("a", "build")})
        self.assertIn("baseline was a cache MISS", (REPO / "tt-gen/verify.py").read_text())

    # 9. optional hardening
    def test_9_verify_copy_skips_escaping_symlinks_and_bin_tt_refuses_a_symlinked_state(self):
        t = self.tree(CFG)
        os.symlink("/etc", t.root / "abs")
        os.symlink("../../outside", t.root / "a_esc")
        (t.root / "sub").mkdir()
        os.symlink("../owned.txt", t.root / "sub/in")
        vspec = importlib.util.spec_from_file_location("verify_r7b", REPO / "tt-gen" / "verify.py")
        vm = importlib.util.module_from_spec(vspec)
        vspec.loader.exec_module(vm)
        with tempfile.TemporaryDirectory() as d:
            vm.copy_checkout(t.root, Path(d))
            self.assertFalse(os.path.lexists(Path(d) / "abs"))
            self.assertFalse(os.path.lexists(Path(d) / "a_esc"))
            self.assertTrue((Path(d) / "sub/in").is_symlink())
        self.assertIn('[ ! -L "$d" ]', (REPO / "bin/tt-cache").read_text())


def fixture_repo(case, prefix="tt-r8-"):
    """the fixture as a committed git checkout (tracked files only, like bench.py) and a clean env for bin/tt-cache"""
    td = tempfile.TemporaryDirectory(prefix=prefix)
    case.addCleanup(td.cleanup)
    root = Path(td.name) / "repo"
    bm = importlib.util.spec_from_file_location("bench_r8", REPO / "tt-gen/test/bench.py")
    b = importlib.util.module_from_spec(bm)
    bm.loader.exec_module(b)
    b.snapshot(FIX, root)
    return root


def git_commit(root):
    run("git", "init", "-q", cwd=root)
    run("git", "add", "-A", cwd=root)
    run("git", "-c", "user.email=t@t", "-c", "user.name=t", "commit", "-qm", "x", cwd=root)


def tt_env():
    env = dict(os.environ, TT_CACHE_OFF="1", TT_CACHE_SALT=f"r8{time.time()}")
    env.pop("TT_CACHE_LOCKED", None)
    return env


class R8_Fixes(unittest.TestCase):
    """round 8 tester / review findings, one regression test each"""

    def tree(self, cfg, ignore="dist/\nout/\n"):
        t = Tree(cfg)
        self.addCleanup(t.close)
        t.w(".gitignore", ignore)
        t.w("p/src.ts", "S")
        run("git", "add", "-A", cwd=t.root)
        return t

    # 1. stage.py:989 - the tester's exact repro: an ignored user file at an in-place output path
    def test_1_tester_repro_an_ignored_user_file_at_an_output_path_survives_run_and_materialize(self):
        root = fixture_repo(self)
        git_commit(root)
        mine = root / "packages/utils/dist/index.js"
        mine.parent.mkdir(parents=True)
        mine.write_text("user file\n")
        env = tt_env()
        self.assertEqual(run(str(BIN), "gen", cwd=root, env=env).returncode, 0)
        for flags in ([], ["--materialize"]):
            r = subprocess.run([str(BIN), "run", *flags, "build", "--filter=@tt-cache/js-*"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
            out = r.stdout + r.stderr
            self.assertNotEqual(r.returncode, 0, out[-3000:])
            self.assertEqual(mine.read_text(), "user file\n", out[-3000:])
            self.assertIn("COLLISION packages/utils/dist/index.js", out)
            self.assertIn("rm -r -- packages/utils/dist", out)
            self.assertEqual(os.listdir(mine.parent), ["index.js"], "refused before the build")
        shutil.rmtree(mine.parent)
        r = subprocess.run([str(BIN), "run", "build", "--filter=@tt-cache/js-*"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        self.assertEqual(run("git", "status", "--porcelain", cwd=root).stdout, "", "no owned file changed")

    def test_1_a_collision_is_refused_before_the_build(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "touch ran && mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        t.w("p/dist/p.js", "USER\n")
        before = (t.root / "p/dist/p.js").stat()
        for _ in range(2):
            r = t.run_task("p", "build")
            self.assertEqual(r.returncode, 1)
            self.assertIn("COLLISION p/dist/p.js: already in the output folder of p#build", r.stderr)
            self.assertNotIn("killed", r.stderr)
            self.assertFalse((t.root / "p/ran").exists(), "no step ran")
            self.assertEqual((t.root / "p/dist/p.js").stat(), before, "not touched at all")
            self.assertFalse((t.gen / "pkgs/p/out/build").exists(), "nothing captured")
            self.assertFalse((t.gen / "local/node_modules/pkgs/p/work/build").exists(), "no scratch folder stays")
        (t.root / "p/dist/p.js").unlink()
        self.assertEqual(t.run_task("p", "build").returncode, 0)

    def test_1_a_backup_left_by_a_killed_run_of_an_older_tt_cache_is_restored(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo built > dist/q.js", mode="inplace", cwd="p")
        t.w("p/dist/p.js", "clobbered by a build that was SIGKILLed\n")
        d = ".turboturbo/state/protect/p.build/"
        t.w(d + "0", "USER\n")
        t.w(d + "index.json", json.dumps({"p/dist/p.js": {"blob": "0", "sha256": hashlib.sha256(b"USER\n").hexdigest(), "mode": 0o644}}))
        self.assertEqual(t.stage("hold", "--", "true").returncode, 0, "moves the files of an older tt-cache")
        r = t.run_task("p", "build")
        self.assertIn("your version is restored", r.stderr)
        self.assertEqual(r.returncode, 1)
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "USER\n")

    def test_1_what_a_failed_build_wrote_is_no_collision_in_the_next_run(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo half > dist/p.js && ln -s ../src.ts dist/l && false", mode="inplace", cwd="p")
        self.assertEqual(t.run_task("p", "build").returncode, 1)
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "half\n", "left there to look at, as a native build does")
        t.task("p", "build", "test -z \"$(ls -A dist)\" && echo built > dist/p.js", mode="inplace", cwd="p")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)

    def killed_run(self, sig_hold):
        """p#build is killed with SIGKILL in the middle; with `sig_hold` the process that holds the lock too"""
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo half > dist/p.js && touch started && sleep 3", mode="inplace", cwd="p")
        st = [sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen)]
        env = {k: v for k, v in os.environ.items() if k != "TT_CACHE_LOCKED"}
        p = subprocess.Popen([*st, "hold", "--", "sh", "-c", 'echo $$ > "$0"; exec "$@"', str(t.root / "pid"), *st, "run", "p", "build"],
                             env=dict(env, TT_CACHE_PG_WAIT="0"), stderr=subprocess.DEVNULL, start_new_session=True)
        for _ in range(200):
            if (t.root / "p/started").exists():
                break
            time.sleep(0.05)
        if sig_hold:
            p.kill()
        os.kill(int((t.root / "pid").read_text()), signal.SIGKILL)
        p.wait(20)
        t.task("p", "build", "mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        return t

    def test_1_what_a_killed_build_wrote_is_no_collision_in_the_next_run(self):
        t = self.killed_run(False)
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "built\n")

    def test_1_when_everything_was_killed_the_message_says_so(self):
        t = self.killed_run(True)
        st = [sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen)]
        for _ in range(2):                                               # and no later run takes them for tt-cache's
            r = t.stage("hold", "--", *st, "run", "p", "build")
            self.assertEqual(r.returncode, 1)
            self.assertIn("COLLISION p/dist/p.js", r.stderr)
            self.assertIn("A run that was killed may have left them", r.stderr)

    def test_1_what_pnpm_install_builds_is_tt_caches(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "test ! -e dist/p.js && mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        self.assertEqual(t.stage("installed", "before").returncode, 0)
        t.w("p/dist/p.js", "made by a prepare script\n")
        self.assertEqual(t.stage("installed", "after").returncode, 0)
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        t.w("p/dist/mine.js", "USER\n")                                 # there before the install: stays the user's
        t.stage("installed", "before")
        t.w("p/dist/mine.js", "rewritten by the install\n")
        t.stage("installed", "after")
        self.assertIn("COLLISION p/dist/mine.js", t.run_task("p", "build").stderr)

    def test_2_files_of_an_older_tt_cache_move_out_of_sight_of_other_tools(self):
        t = self.tree(INPLACE)
        for f in ("state/created.json", "state/fp/p.json", "state/store-pnpm.log", ".turbo/cache/a.tar.zst", "shared/x/y.json", "pkgs/p/work/build/a.js"):
            t.w(".turboturbo/" + f, "{}")
        self.assertEqual(t.stage("hold", "--", "true").returncode, 0)
        left = sorted(str(p.relative_to(t.gen)) for p in t.gen.rglob("*") if p.is_file() and p.name != "package.json")
        self.assertEqual(left, ["local/node_modules/state/created.json", "local/node_modules/turbo-cache/a.tar.zst", "state/fp/c.json",
                                "state/fp/p.json", "state/store-pnpm.log"])

    # 2. stage.py:820 - a tt-created file the user later adds to git is theirs
    def test_2_a_created_file_later_tracked_survives_cleanup_after_the_output_dir_changes(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo built > dist/p.js", mode="inplace", cwd="p")
        self.assertEqual(t.run_task("p", "build").returncode, 0)
        self.assertIn("p/dist/p.js", json.loads((t.gen / "local/node_modules/state/created.json").read_text()))
        run("git", "add", "-f", "p/dist/p.js", cwd=t.root)
        t.set("p", outputs={"build": ["p/out/**"]})
        t.task("p", "build", "mkdir -p out && echo built > out/p.js", mode="inplace", cwd="p")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((t.root / "p/dist/p.js").read_text(), "built\n", "tracked now: never deleted")
        self.assertNotIn("p/dist/p.js", json.loads((t.gen / "local/node_modules/state/created.json").read_text()), "and forgotten")

    def test_7_a_link_into_the_repository_does_not_block_the_uncached_retry(self):
        t = self.tree(INPLACE)
        t.w("p/assets/a.txt", "A")
        run("git", "add", "-A", cwd=t.root)
        t.task("p", "build", "mkdir -p dist && echo x > dist/a.js && ln -s ../src.ts dist/s.ts && ln -s ../assets dist/assets", mode="inplace", cwd="p")
        t.task("c", "build", 'cat "$TT_CACHE_DEP_P_BUILD/p/dist/s.ts" ../p/dist/s.ts ../p/dist/assets/a.txt', mode="inplace", cwd="c")
        t.w("c/x", "c")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 1)
        self.assertIn("UNCACHED: p#build: symlink in outputs", r.stderr)
        for _ in range(2):
            r = t.run_task("p", "build")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(sorted(json.loads((t.gen / "pkgs/p/out/build/MANIFEST").read_text())["files"]), ["p/dist/a.js", "p/dist/s.ts"])
        r = t.run_task("c", "build")
        self.assertEqual((r.returncode, r.stdout), (0, "SSA"), r.stderr)
        self.assertEqual((t.root / "p/src.ts").read_text(), "S")
        (t.root / "p/dist/s.ts").unlink()
        os.symlink("../assets/a.txt", t.root / "p/dist/s.ts")             # the user's own link: never removed, never built through
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 1)
        self.assertIn("p/dist/s.ts is a symlink", r.stderr)

    def test_9_materialize_replaces_its_own_file_and_not_a_changed_one(self):
        t = self.tree(INPLACE)
        done = lambda: t.stage("check", "--run", t.summary([("p", "build", "HIT", 0)]), "--materialize").stderr
        for text in ("one", "two"):
            t.manifest("p", "build", {"p/dist/p.whl.txt": text})
            self.assertIn("1 written, 0 already identical, 0 collision", done())
            self.assertEqual((t.root / "p/dist/p.whl.txt").read_text(), text)
        t.w("p/dist/p.whl.txt", "USER")
        t.manifest("p", "build", {"p/dist/p.whl.txt": "three"})
        self.assertIn("COLLISION p/dist/p.whl.txt", done())
        self.assertEqual((t.root / "p/dist/p.whl.txt").read_text(), "USER")

    # 3. gen.py:629 - a linked dotnet test keeps the guarded restore and --no-restore
    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_3_a_linked_dotnet_test_never_falls_back_to_bare_dotnet_test(self):
        td, root = fixture_copy()
        self.addCleanup(td.cleanup)
        f = root / "dotnet/Lib/Lib.csproj"
        f.write_text(f.read_text().replace("<ItemGroup>", "<PropertyGroup><IsTestProject>true</IsTestProject></PropertyGroup><ItemGroup>", 1))
        with open(root / "turboturbo.toml", "a") as fh:
            fh.write('\n[[link]]\nproducer = "dotnet/Lib"\nproducer_task = "test"\ncommand = "true"\nconsumer = "dotnet/App"\n'
                     'consumer_tasks = ["build"]\nartifact = "dotnet/Lib/gen/x.txt"\n')
        r = gen_cli(root)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        tk = json.loads((root / ".turboturbo/pkgs/dotnet-lib/package.json").read_text())["tt"]
        self.assertEqual(tk["modes"]["test"], "inplace")
        steps = " && ".join(tk["steps"]["test"])
        self.assertIn("dotnet restore Lib.csproj --locked-mode", steps)
        self.assertIn("dotnet test Lib.csproj --no-restore", steps)
        self.assertNotRegex(steps, r"dotnet test Lib\.csproj -c")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_5_a_restore_never_creates_the_missing_lockfile_of_a_referenced_project(self):
        tfm = f"net{run('dotnet', '--version').stdout.split('.')[0]}.0"
        proj = lambda ref: (f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>{tfm}</TargetFramework><RestorePackagesWithLockFile>true'
                            f'</RestorePackagesWithLockFile></PropertyGroup><ItemGroup>{ref}</ItemGroup></Project>')
        r = temp_repo(self, {"A/A.csproj": proj('<ProjectReference Include="../B/B.csproj" />'), "A/A.cs": "public class A : B {}", "B/B.csproj": proj(""),
                             "B/B.cs": "public class B {}", ".gitignore": "bin/\nobj/\n"})
        self.assertEqual(run("dotnet", "restore", cwd=r / "A").returncode, 0)
        (r / "B/packages.lock.json").unlink()
        git_commit(r)
        env = tt_env()
        self.assertEqual(run(str(BIN), "gen", cwd=r, env=env).returncode, 0)
        res = run(str(BIN), "run", "build", cwd=r, env=env)
        self.assertEqual(res.returncode, 0, res.stdout[-3000:] + res.stderr[-3000:])
        self.assertFalse((r / "B/packages.lock.json").exists())
        self.assertEqual(run("git", "status", "--porcelain", "--", "A", "B", cwd=r).stdout, "")

    # 4. gen.py:1167 - the effective outDir (extends chain, ../ paths, --outDir) is checked before anything runs
    def test_4_an_inherited_or_escaping_outdir_is_refused(self):
        cases = {
            "extends-escape": ({"outDir": None}, {"tsconfig.base.json": json.dumps({"compilerOptions": {"outDir": "./shared-out"}})},
                               {"extends": "../../tsconfig.base.json"}),
            "dotdot": ({"outDir": "../shared-out"}, {}, {}),
            "extends-tracked": ({"outDir": None}, {"p/lib/base.json": json.dumps({"compilerOptions": {"outDir": "./src"}})},
                                {"extends": "./base.json"}),
        }
        for name, (opts, extra, top) in cases.items():
            with self.subTest(name):
                o = {k: v for k, v in dict({"rootDir": "src"}, **opts).items() if v is not None}
                extra = dict(extra)
                extra["p/lib/tsconfig.json"] = json.dumps(dict({"compilerOptions": o, "include": ["src/**/*"]}, **top))
                r = js_repo(self, {}, extra)
                ctx = gen.Ctx(r)
                lib = next(p for p in gen.discover_js(ctx) if p.meta["name"] == "lib")
                self.assertEqual(lib.tasks["build"]["steps"][-1], "false", ctx.warnings)
                self.assertEqual(lib.tasks["build"]["outputs"], [])
        r = js_repo(self, {}, {"p/lib/package.json": '{"name":"lib","scripts":{"build":"tsc -p tsconfig.json --outDir ../x"}}'})
        lib = next(p for p in gen.discover_js(gen.Ctx(r)) if p.meta["name"] == "lib")
        self.assertEqual(lib.tasks["build"]["steps"][-1], "false", "an --outDir in the script counts too")
        for arg in ('--outDir "shared out"', "--outDir='shared out'", "--outDir shared\\ out", '--outDir shared" "out'):
            r = js_repo(self, {}, {"p/lib/package.json": json.dumps({"name": "lib", "scripts": {"build": f"tsc -p tsconfig.json {arg} && echo ok"}})})
            lib = next(p for p in gen.discover_js(gen.Ctx(r)) if p.meta["name"] == "lib")
            self.assertEqual(lib.tasks["build"]["outputs"], ["p/lib/shared out/**"], arg)
        r = js_repo(self, {"outDir": None}, {"p/lib/b.json": json.dumps({"compilerOptions": {"outDir": "./lib"}}),
                                             "p/lib/tsconfig.json": json.dumps({"extends": "./b.json", "compilerOptions": {"rootDir": "src"}})})
        lib = next(p for p in gen.discover_js(gen.Ctx(r)) if p.meta["name"] == "lib")
        self.assertEqual(lib.tasks["build"]["outputs"], ["p/lib/lib/**"], "an inherited outDir inside the project is used")

    # 5. stage.py:209 - quoted / unquoted credential assignments in task logs
    def test_5_credential_assignments_are_redacted_in_every_form(self):
        sm = load_stage()
        red = sm.Redactor()
        for line, secret_ in ((b'//r/:_authToken="q1w2e3r4t5"\n', b"q1w2e3r4t5"), (b'"_authToken": "abcd1234",\n', b"abcd1234"),
                              (b"_password='zz99zz'\n", b"zz99zz"), (b"password: hunter2xyz\n", b"hunter2xyz"),
                              (b"token=tok123tok\n", b"tok123tok"), (b'{"token":"t0k3n"}\n', b"t0k3n"),
                              (b"  npmAuthToken: 'abc'\n", b"abc'")):
            out = red.line(line)
            self.assertNotIn(secret_, out, line)
            self.assertIn(b"[secret redacted by tt-cache]", out)
        self.assertEqual(red.line(b"tokens: 5 compiled\n"), b"tokens: 5 compiled\n")

    def test_5_yaml_values_that_go_on_below_the_key_are_redacted(self):
        sm = load_stage()
        for text in ("password: >\n  s3cr3t one\n\n  s3cr3t two\nuser: joe\n", "a:\n  - token: |-   # note\n      s3cr3t\n    user: joe\n",
                     "secret: !!str >2\n   s3cr3t\nuser: joe\n", "api_key:\n  s3cr3t one\n  s3cr3t: two\nuser: joe\n",
                     'password: "s3cr3t one\n  s3cr3t two"\nuser: joe\n', '"_authToken": >\r\n  s3cr3t\r\nuser: joe\r\n'):
            red = sm.Redactor()
            out = b"".join(red.line(x) for x in text.encode().splitlines(True)).decode()
            self.assertNotIn("s3cr3t", out, text)
            self.assertIn("user: joe", out, "the value ends with its indentation")
            self.assertEqual(out.count("\n"), text.count("\n"))
        red = sm.Redactor()
        text = b"token:\n  count: 5\n  kind: plain\nerror: bad token\n    at run (a.js:1)\n"
        self.assertEqual(b"".join(red.line(x) for x in text.splitlines(True)), text, "a mapping and a stack trace are no secret")

    def test_5_a_quoted_auth_token_in_json_is_refused(self):
        sm = load_stage()
        for text, bad in (('{"_authToken": "abcd12345"}', True), ('{"//r.io/:_authToken":"abcd12345"}', True), ('{"_auth": "dXNlcjpwYXNz"}', True),
                          (r'{\"_authToken\":\"abcd12345\"}', True), ('//r/:_authToken="abcd12345"', True),
                          ('{"_authToken": "${NPM_TOKEN}"}', False), ('if (k === "_authToken") use(k)', False), ('{"my_authToken": "abcd12345"}', False)):
            self.assertEqual(bool(sm.leak("a.json", io.BytesIO(text.encode()))), bad, text)

    def test_5_and_7_turbo_log_archives_are_redacted_and_staged_payloads_are_invisible_to_source_tools(self):
        root = fixture_repo(self)
        (root / "packages/utils/leak.sh").write_text(
            "printf '%s\\n' '\"_authToken\": \"s3cr3tQUOTED\"' \"//r/:_authToken='s3cr3tSINGLE'\" 'password: s3cr3tYAML' "
            "'token=s3cr3tPLAIN'\n")
        pj = root / "packages/utils/package.json"
        pj.write_text(pj.read_text().replace('"build": "tsc -p tsconfig.json"', '"build": "sh leak.sh && tsc -p tsconfig.json"'))
        env = tt_env()
        self.assertEqual(run(str(BIN), "gen", cwd=root, env=env).returncode, 0)
        git_commit(root)
        r = subprocess.run([str(BIN), "run", "build"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        archives = list((root / ".turboturbo/local/node_modules/turbo-cache").glob("*.tar.zst"))
        self.assertTrue(archives)
        logs = b""
        for a in archives:
            logs += subprocess.run(f"zstd -dc '{a}' | tar -xOf - --wildcards '*turbo-build.log'", shell=True,
                                   capture_output=True).stdout
        self.assertIn(b"[secret redacted by tt-cache]", logs)
        for s in (b"s3cr3tQUOTED", b"s3cr3tSINGLE", b"s3cr3tYAML", b"s3cr3tPLAIN"):
            self.assertNotIn(s, logs)
        # 7: no staged payload looks like source to eslint / tsc / prettier, and nothing new shows up for git
        src_ext = re.compile(r"\.(?:[cm]?[jt]sx?|json|vue|svelte|css|scss|md|ya?ml|html)$")
        staged = [str(p) for p in (root / ".turboturbo/pkgs").rglob("*") if p.is_file() and "node_modules" not in p.parts
                  and src_ext.search(p.name) and p.name != "package.json"]
        self.assertEqual(staged, [])
        # everything else that is not committed lies below a node_modules, which those tools skip, but for the few files turbo hashes
        loose = [p.relative_to(root / ".turboturbo") for p in (root / ".turboturbo").rglob("*") if p.is_file() and "node_modules" not in p.parts and src_ext.search(p.name)]
        self.assertEqual({p.parts[:2] for p in loose if run("git", "check-ignore", "-q", f".turboturbo/{p}", cwd=root).returncode == 0} - {("state", "fp"), ("state", "docs")}, set())
        self.assertTrue(list((root / ".turboturbo/pkgs").rglob("*.js.tt-blob")), "the payloads are there, under a neutral name")
        self.assertEqual(run("git", "status", "--porcelain", cwd=root).stdout, "")
        tsc = root / "packages/utils/node_modules/.bin/tsc"
        if tsc.exists():
            r = run(str(tsc), "-p", "packages/utils", "--listFilesOnly", cwd=root)
            self.assertNotIn(".turboturbo", r.stdout)
        for tool, args in (("TT_CACHE_TEST_ESLINT", ["--no-config-lookup", "-f", "json", "."]), ("TT_CACHE_TEST_PRETTIER", ["--list-different", "."])):
            if os.environ.get(tool):
                r = run(os.environ[tool], *args, cwd=root)
                seen = set(re.findall(r"\.turboturbo/[^\s\"\\]+", r.stdout + r.stderr))
                self.assertLessEqual(seen, set(run("git", "ls-files", ".turboturbo", cwd=root).stdout.split()), f"{tool}: only committed files")

    # 6. stage.py:905 - helpers that leave the process group are waited for by PID before the lock is released
    def test_6_the_lock_waits_for_helpers_that_left_the_process_group(self):
        t = Tree(CFG)
        self.addCleanup(t.close)
        log = t.root / "log"
        env = {k: v for k, v in os.environ.items() if k != "TT_CACHE_LOCKED"}
        env["TT_CACHE_PG_WAIT"] = "20"
        body = (f'setsid sh -c \'trap "" TERM; sleep 1.5; echo helper-end >> "{log}"\' & '
                f'( ( trap "" TERM; sleep 1; echo daemon-end >> "{log}" ) & ) ; '
                f'trap "echo fg-term >> {log}; exit 143" TERM; echo fg-start >> "{log}"; sleep 30 & wait')
        a = subprocess.Popen([sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "hold", "--", "sh", "-c", body],
                             env=env, start_new_session=True)
        for _ in range(100):
            if log.exists():
                break
            time.sleep(0.05)
        time.sleep(0.3)                                                  # the helpers have trapped TERM / left the group
        a.send_signal(signal.SIGTERM)
        b = subprocess.run([sys.executable, "-I", str(REPO / "tt-gen/stage.py"), "--gen", str(t.gen), "hold", "--", "sh", "-c",
                            f'echo next >> "{log}"'], env=env, timeout=30)
        a.wait(10)
        self.assertEqual(b.returncode, 0)
        lines = log.read_text().split()
        self.assertEqual(lines[-1], "next", lines)
        self.assertEqual(sorted(lines[:-1]), ["daemon-end", "fg-start", "fg-term", "helper-end"])

    def test_6_only_sccaches_own_idle_server_is_not_waited_for(self):
        sm = load_stage()
        for argv, idle in ((["/x/bin/sccache"], True), (["sccache", "--start-server"], True), (["sccache", "rustc", "a.rs"], False),
                           (["cat", "/x/sccache/log"], False), (["bash", "/x/sccache-wrap/sccache", "rustc"], False), (["/x/sccache-dist"], False),
                           ([""], False), (["/x/turbo", "--skip-infer", "daemon"], True)):
            self.assertEqual(sm.idle_command(argv), idle, argv)
        t = self.tree(INPLACE)                                           # a leftover that writes an output, with the word in its command line
        t.task("p", "build", "mkdir -p dist && echo a > dist/a && (sh -c 'sleep 1; echo late > dist/late' sccache &)", mode="inplace", cwd="p")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("p/dist/late", json.loads((t.gen / "pkgs/p/out/build/MANIFEST").read_text())["files"])

    # 8. stage.py:989 - an internal relative link in the build's own output reaches the uncached handoff
    def test_8_an_internal_relative_link_is_let_through_the_handoff_and_never_blocks_preflight(self):
        t = self.tree(INPLACE)
        t.task("p", "build", "mkdir -p dist && echo x > dist/a.js && ln -sf a.js dist/b.js", mode="inplace", cwd="p")
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 1)
        self.assertIn("UNCACHED: p#build", r.stderr)
        r = t.run_task("p", "build")                                     # the uncached re-run: not blocked by preflight
        self.assertEqual(r.returncode, 0, r.stderr)
        m = json.loads((t.gen / "pkgs/p/out/build/MANIFEST").read_text())
        self.assertTrue(m.get("handoff"))
        self.assertEqual(sorted(m["files"]), ["p/dist/a.js", "p/dist/b.js"])
        self.assertTrue((t.root / "p/dist/b.js").is_symlink())
        shutil.rmtree(t.gen / "local/node_modules/state/refused")                           # the next tt-cache run: refused again, never FATAL
        r = t.run_task("p", "build")
        self.assertEqual(r.returncode, 1)
        self.assertIn("UNCACHED: p#build", r.stderr)
        self.assertNotIn("FATAL", r.stderr)
        os.symlink("/etc/hostname", t.root / "p/dist/abs.js")             # an absolute link is still never let through
        r = t.run_task("p", "build")
        self.assertIn("is a symlink", r.stderr)
        self.assertEqual(r.returncode, 1)

if __name__ == "__main__":
    unittest.main()


# ------------------------------------------------------------------------------------------------ staging regression tests
def load_summary():
    sp = importlib.util.spec_from_file_location("summary_p3", REPO / "tt-gen" / "summary.py")
    m = importlib.util.module_from_spec(sp)
    sp.loader.exec_module(m)
    return m


class P3_RefusalMemoryAndSummary(unittest.TestCase):
    MAN = {"projects": {
        "a": {"lang": "dotnet", "dir": "a", "package": "@tt-cache/a", "tasks": ["build"], "closure": [], "links": [], "sharedInputs": []},
        "b": {"lang": "dotnet", "dir": "b", "package": "@tt-cache/b", "tasks": ["build", "test"], "closure": ["a"], "links": [],
              "sharedInputs": []}}}
    TJ = '{"tasks":{"@tt-cache/a#build":{},"@tt-cache/b#build":{},"@tt-cache/b#test":{}}}'

    def test_preflight_a_tracked_config_file_with_a_private_key_is_uncached_up_front(self):
        """A tracked appsettings.json holds a PEM key and is copied into bin, so each capture is refused."""
        r = temp_repo(self, {".turboturbo/manifest.json": json.dumps(self.MAN), ".turboturbo/turbo.json": self.TJ,
                             "a/appsettings.json": '{"Pem": "-----BEGIN RSA PRIVATE KEY-----\\nMII\\n"}', "b/x.cs": ""})
        unc, _ = uncached_after_taint(self, r)
        self.assertEqual(sorted(unc), ["@tt-cache/a#build", "@tt-cache/b#build", "@tt-cache/b#test"])
        self.assertIn("a/appsettings.json", unc["@tt-cache/a#build"])
        (r / "a/appsettings.json").write_text('{"Pem": "none"}')
        (r / "a/notes.cs").write_text('// -----BEGIN RSA PRIVATE KEY----- in source is not a copied config file')
        unc, _ = uncached_after_taint(self, r)
        self.assertEqual(unc, {})

    def test_a_refusal_is_remembered_by_the_tasks_own_input_hash(self):
        r = temp_repo(self, {".turboturbo/manifest.json": json.dumps(self.MAN), ".turboturbo/turbo.json": self.TJ, "a/x.cs": ""})
        st = r / ".turboturbo/local/node_modules/state"
        dry = r / "dry.json"

        def write_dry(a_inputs):
            dry.write_text(json.dumps({"tasks": [
                {"taskId": "@tt-cache/a#build", "inputs": a_inputs, "hashOfExternalDependencies": "e"},
                {"taskId": "@tt-cache/b#build", "inputs": {"b/x.cs": "1"}, "hashOfExternalDependencies": "e"}]}))
        write_dry({"a/x.cs": "1"})
        (st / "refused").mkdir(parents=True)
        (st / "refused/a.build").write_text("a/bin/appsettings.json contains credentials\n")
        self.assertEqual(gen_cli(r, "memorize", str(dry)).returncode, 0)
        shutil.rmtree(st / "refused")                                  # the next tt-cache run starts without this run's refusals
        res = gen_cli(r, "recall", str(dry))
        self.assertEqual(res.returncode, 0, res.stderr)
        unc = json.loads((st / "uncached.json").read_text())
        self.assertEqual(sorted(unc), ["@tt-cache/a#build", "@tt-cache/b#build", "@tt-cache/b#test"], "known before Turbo, consumers included")
        self.assertIn("earlier run with the same inputs", unc["@tt-cache/a#build"])
        write_dry({"a/x.cs": "2"})                                     # its own inputs changed: forgotten (maybe fixed)
        gen_cli(r, "recall", str(dry))
        self.assertFalse((st / "uncached.json").exists())

    def test_summary_reports_the_real_final_status_over_all_passes(self):
        sm = load_summary()

        def t(tid, status, code=0, ms=1000):
            return {"taskId": tid, "cache": {"status": status, "source": "LOCAL", "timeSaved": 5},
                    "execution": {"startTime": 0, "endTime": ms, "exitCode": code}}
        p1 = {"tasks": [t("@tt-cache/domain#build", "MISS"), t("@tt-cache/svc#build", "MISS", 1), t("@tt-cache/common#build", "HIT")]}
        p2 = {"tasks": [t("@tt-cache/domain#build", "HIT"), t("@tt-cache/svc#build", "MISS", 0, 2000), t("@tt-cache/common#build", "HIT"),
                        t("@tt-cache/svc.tests#build", "MISS")]}
        got = {x["taskId"]: (x["status"], x["passes"], x["ran"]) for x in sm.merge([p1, p2])}
        self.assertEqual(got["@tt-cache/domain#build"], ("MISS", 1, 1000), "a first-pass miss is never reported as the retry's HIT")
        self.assertEqual(got["@tt-cache/svc#build"], ("MISS", 2, 3000))
        self.assertEqual(got["@tt-cache/common#build"][0], "HIT")
        self.assertEqual(got["@tt-cache/svc.tests#build"], ("MISS", 1, 1000))
        p3 = {"tasks": [t("@tt-cache/x#build", "MISS", 0), ]}
        p4 = {"tasks": [t("@tt-cache/x#build", "MISS", 2)]}
        self.assertEqual(sm.merge([p3, p4])[0]["status"], "FAIL")

    def test_e2e_a_new_refusal_retries_once_then_is_remembered_and_runs_in_one_pass(self):
        root = fixture_repo(self, prefix="tt-p3-")
        idx = root / "packages/utils/src/index.ts"
        idx.write_text(idx.read_text() + '\nexport const pem = "-----BEGIN RSA PRIVATE KEY-----";\n')
        git_commit(root)
        env = tt_env()
        self.assertEqual(run(str(BIN), "gen", cwd=root, env=env).returncode, 0)
        r1 = subprocess.run([str(BIN), "run", "build"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
        out1 = r1.stdout + r1.stderr
        self.assertEqual(r1.returncode, 0, out1[-4000:])
        self.assertIn("re-running refused tasks uncached", out1)
        self.assertNotRegex(r1.stdout, r"\n  HIT ", "cold: every task executed in some pass, none is a HIT")
        self.assertTrue((root / ".turboturbo/local/node_modules/state/refusals.json").is_file())
        r2 = subprocess.run([str(BIN), "run", "build"], cwd=root, env=env, capture_output=True, text=True, timeout=900)
        out2 = r2.stdout + r2.stderr
        self.assertEqual(r2.returncode, 0, out2[-4000:])
        self.assertIn("remembered refusal, runs uncached up front: js-mock-utils", out2)
        self.assertNotIn("re-running refused tasks uncached", out2, "one turbo pass")
        self.assertEqual(len(list((root / ".turboturbo/.turbo/runs").glob("*.json"))), 1)
        self.assertRegex(r2.stdout, r"MISS mock-utils#build|MISS js-mock-utils#build")
        self.assertRegex(r2.stdout, r"HIT  rust-")
        self.assertEqual(run("git", "status", "--porcelain", cwd=root).stdout, "", "no owned file changed")

    def test_a_vendored_tt_under_turboturbo_vendor_is_not_drift_and_never_removed(self):
        r = temp_repo(self, {".turboturbo/vendor/tt/bin/tt-cache": "#!/bin/sh\n", ".turboturbo/vendor/tt/VERSION": "x\n",
                             ".turboturbo/pkgs/vendor/package.json": "{}"})
        self.assertEqual(gen.existing(gen.Ctx(r), {}), ({}, ["pkgs/vendor/package.json"]), "only the top-level vendor/ is exempt")


# ------------------------------------------------------------------------------------------- phase 3b: overrides, solution mode
PEM = "-----BEGIN RSA PRIVATE KEY-----\nMIIsecretvalue\n-----END RSA PRIVATE KEY-----"


class P3_FromSourceCapture(unittest.TestCase):
    """secrets = "exclude": a verbatim copy of an overridden secret file is a path-only manifest entry, re-copied from the checkout"""

    def setUp(self):
        self.t = Tree(CFG)
        self.addCleanup(self.t.close)
        self.src = self.t.w("cfg/appsettings.json", '{"Pem": "%s"}\n' % PEM.replace("\n", "\\n"))
        self.t.task("a", "build", 'mkdir -p "$W/out/a" && cp "$R/cfg/appsettings.json" "$W/out/a/appsettings.json" && '
                                  'echo hi > "$W/out/a/x.txt"')

    def test_without_the_override_the_copy_is_refused(self):
        r = self.t.run_task("a", "build")
        self.assertNotEqual(r.returncode, 0)
        self.assertIn("credentials", r.stderr)

    def test_the_copy_is_never_stored_and_comes_back_from_the_checkout(self):
        self.t.set("a", secretSources={"build": ["cfg/appsettings.json"]})
        r = self.t.run_task("a", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        out = self.t.gen / "pkgs/a/out/build"
        m = json.loads((out / "MANIFEST").read_text())["files"]
        self.assertEqual(m["out/a/appsettings.json"]["from"], "cfg/appsettings.json")
        self.assertNotIn("from", m["out/a/x.txt"])
        self.assertFalse((out / "files/out/a/appsettings.json.tt-blob").exists())
        blobs = b"".join(p.read_bytes() for p in out.rglob("*") if p.is_file())
        self.assertNotIn(b"MIIsecretvalue", blobs)
        r = self.t.stage("check", "--run", self.t.summary([("a", "build", "HIT", 0)]), "--materialize")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual((self.t.root / "out/a/appsettings.json").read_text(), self.src.read_text())

    def test_a_from_entry_naming_no_secret_source_is_invalid(self):
        self.t.set("a", secretSources={"build": ["cfg/appsettings.json"]})
        self.assertEqual(self.t.run_task("a", "build").returncode, 0)
        mf = self.t.gen / "pkgs/a/out/build/MANIFEST"
        m = json.loads(mf.read_text())
        m["files"]["out/a/appsettings.json"]["from"] = "owned.txt"
        mf.write_text(json.dumps(m))
        r = self.t.stage("check", "--run", self.t.summary([("a", "build", "HIT", 0)]))
        self.assertEqual(r.returncode, 3, r.stderr)
        self.assertIn("no secret source", r.stderr)


class P3_PartialPlacement(unittest.TestCase):
    def test_a_restore_with_globs_reads_only_those_files(self):
        sm = load_stage()
        files = {"a/bin/x.dll": 1, "b/bin/y.dll": 2}
        self.assertEqual(sm.only(files, ["s", "build", ["a/bin/**"]]), {"a/bin/x.dll": 1})
        self.assertEqual(sm.only(files, ["s", "build"]), files)

    def test_a_consumer_places_only_its_own_bin_from_the_solution_artifact(self):
        t = Tree({"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": ["a/bin/**", "b/bin/**"]}},
                  "a": {"lang": "dotnet", "dir": "a", "outputs": {"test": []},
                        "restores": {"test": [["s", "build", ["a/bin/**"]]]}}})
        self.addCleanup(t.close)
        t.manifest("s", "build", {"a/bin/x.dll": "X", "b/bin/y.dll": "Y"})
        t.task("a", "test", 'test -f "$R/a/bin/x.dll" && test ! -e "$R/b/bin/y.dll"', mode="inplace", cwd="a")
        r = t.run_task("a", "test")
        self.assertEqual(r.returncode, 0, r.stderr)


class P3_OverrideConfig(unittest.TestCase):
    def errs(self, toml_text, files=None):
        r = temp_repo(self, dict({"package.json": '{"name":"root","private":true}', "turboturbo.toml": toml_text}, **(files or {})))
        ctx = gen.Ctx(r)
        gen.generate(ctx, with_lock=False)
        return "\n".join(ctx.errors)

    def test_names_kinds_and_values_are_validated(self):
        self.assertIn("unknown top-level key", self.errs('[overrides]\nx = 1\n'))
        self.assertIn("needs `project`", self.errs('[[override]]\nproject = "a"\nsecret = "exclude"\n'))
        self.assertIn('secrets must be "exclude"', self.errs('[[override]]\nproject = "a"\nsecrets = "include"\n'))
        self.assertIn('unlocked = "cache" was removed', self.errs('[[override]]\nproject = "a"\nunlocked = "cache"\n'))
        self.assertIn("names no (unique) project", self.errs('[[override]]\nproject = "nope"\nsecrets = "exclude"\n'))


class PublicEnv(unittest.TestCase):
    """[[public_env]]: a tracked .env with settings only is an input of every project instead of making them uncached"""
    OPT = '[[public_env]]\nfile = ".env"\nreason = "editor paths"\n'

    def repo(self, env, toml=OPT, track=True):
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}', "pnpm-workspace.yaml": "packages:\n  - packages/*\n",
                             "pnpm-lock.yaml": "lockfileVersion: '9.0'\n", "turboturbo.toml": toml,
                             "packages/a/package.json": '{"name":"@t/a","version":"1.0.0","scripts":{"build":"true"}}',
                             **({".env": env} if track else {})})
        write_tree(r, {".env": env})
        return r

    def errs(self, *a, **kw):
        ctx = gen.Ctx(self.repo(*a, **kw))
        res = gen.load_public_env(ctx)
        self.assertEqual(bool(res), not ctx.errors)
        return "\n".join(ctx.errors)

    def test_only_a_tracked_env_file_without_credentials_and_with_a_reason_is_accepted(self):
        self.assertEqual(self.errs("# paths\nPYTHONPATH=$PYTHONPATH:src/python\n"), "")
        self.assertIn("not a git-tracked", self.errs("A=1\n", track=False))
        self.assertIn("needs exactly", self.errs("A=1\n", toml='[[public_env]]\nfile = ".env"\n'))
        self.assertIn("not a .env file", self.errs("A=1\n", toml=self.OPT.replace('".env"', '"server.key"')))
        for bad in ("API_TOKEN=hunter2\n", "export DB_PASSWORD='hunter2'\n", "#OLD_SECRET=hunter2\n", "URL=postgres://me:hunter2@db/x\n"):
            with self.subTest(bad):
                got = self.errs("A=1\n" + bad)
                self.assertIn("looks like a credential", got)
                self.assertNotIn("hunter2", got, "the value is never shown")
        self.assertEqual(self.errs("API_TOKEN=\n"), "", "an empty placeholder is no credential")

    @unittest.skipUnless(shutil.which("pnpm"), "no pnpm")
    def test_it_is_cached_and_keyed_by_content_and_a_credential_added_later_makes_it_uncached(self):
        def taint(r):
            self.assertEqual(gen_cli(r, "taint").returncode, 0)
            f = r / ".turboturbo/local/node_modules/state/uncached.json"
            return json.loads(f.read_text()) if f.exists() else {}

        def fp(r):
            gen.write_fingerprints(r)
            return (r / ".turboturbo/state/fp/js-t-a.json").read_text()
        r = self.repo("A=1\n", toml="")
        gen_into(self, r)
        self.assertIn(".env", taint(r)["@tt-cache/js-t-a#build"], "the default stays")
        r = self.repo("A=1\n")
        gen_into(self, r)
        self.assertEqual(taint(r), {})
        one = fp(r)
        write_tree(r, {".env": "A=2\n"})
        self.assertNotEqual(fp(r), one, "its content is in the key")
        self.assertEqual(taint(r), {})
        write_tree(r, {".env": "A=2\nAPI_KEY=x\n"})
        self.assertIn(".env", taint(r)["@tt-cache/js-t-a#build"])


class MissingDotnetSdk(unittest.TestCase):
    """without the SDK a repo's .NET projects would silently be left out of the graph"""
    PROJ = '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0</TargetFramework></PropertyGroup></Project>'

    def ctx(self, files):
        ctx = gen.Ctx(temp_repo(self, {"A/A.csproj": self.PROJ, "A/A.cs": "class A{}", **files}))
        return ctx, gen.discover_dotnet(ctx)

    def test_no_dotnet_on_path_is_an_error_only_with_dotnet_projects(self):
        with mock.patch.object(gen.shutil, "which", lambda n: None):
            ctx, ps = self.ctx({})
            self.assertEqual((ps, len(ctx.errors)), ([], 1))
            self.assertIn("dotnet is not on PATH: 1 .NET project(s)", ctx.errors[0])
            ctx = gen.Ctx(temp_repo(self, {"x.txt": ""}))
            self.assertEqual((gen.discover_dotnet(ctx), ctx.errors), ([], []))

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_a_pinned_sdk_that_is_not_installed(self):
        pin = '{"sdk":{"version":"99.0.100","rollForward":"disable"}}'
        ctx, ps = self.ctx({"global.json": pin, "B/B.csproj": self.PROJ})
        self.assertEqual((ps, len(ctx.errors), ctx.warnings), ([], 1, []), "one message, not one for each project")
        self.assertIn("asks for .NET SDK 99.0.100, which is not installed: 2 .NET project(s)", ctx.errors[0])
        ctx, ps = self.ctx({"samples/global.json": pin, "samples/B/B.csproj": self.PROJ})
        self.assertEqual(([p.name for p in ps], ctx.errors), (["A"], []), "a nested pin does not stop the others")
        self.assertTrue(any("99.0.100" in w for w in ctx.warnings))


class MSBuildNodeSessions(unittest.TestCase):
    def test_only_sdks_known_to_find_nodes_of_another_session_reuse_them(self):
        stage = load_stage()
        got = {v: stage.nodes_cross_sessions(v) for v in ("9.0.317", "10.0.116", "10.0.301", "10.0.405", "11.0.101", "11.0.100-rc.1", "", "x")}
        self.assertEqual([v for v, ok in got.items() if ok], ["10.0.405", "11.0.101", "11.0.100-rc.1"])

NETLIB = '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net9.0</TargetFramework>%s</PropertyGroup>%s</Project>'
EMPTY_LOCK = '{"version": 1, "dependencies": {"net9.0": {}}}'
SLN = ('Microsoft Visual Studio Solution File, Format Version 12.00\n'
       'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Svc", "Svc\\Svc.csproj", "{11111111-1111-1111-1111-111111111111}"\nEndProject\n'
       'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Svc.Tests", "Svc.Tests\\Svc.Tests.csproj", "{22222222-2222-2222-2222-222222222222}"\nEndProject\n'
       'Project("{00D1A9C2-B5F0-4AF3-8072-F6C62B433612}") = "Db", "Db\\Db.sqlproj", "{33333333-3333-3333-3333-333333333333}"\nEndProject\n'
       'Project("{2150E333-8FDC-42A3-9474-1A3956D46DE8}") = "Folder", "Folder", "{44444444-4444-4444-4444-444444444444}"\nEndProject\n')


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class P3_DotnetOverridesAndSolution(unittest.TestCase):
    def repo(self, toml_text, lock=True, settings_secret=False):
        files = {"package.json": '{"name":"root","private":true}', "turboturbo.toml": toml_text, "All.sln": SLN,
                 "Db/Db.sqlproj": "<Project />",
                 "Svc/Svc.csproj": NETLIB % ("", '<ItemGroup><None Update="appsettings.json" CopyToOutputDirectory="PreserveNewest" />'
                                                 '</ItemGroup>'),
                 "Svc/appsettings.json": '{"Pem": "%s"}' % PEM.replace("\n", "\\n") if settings_secret else '{"Level": "Info"}',
                 "Svc/server.key": PEM, "Svc/C.cs": "class C{}",
                 "Svc.Tests/Svc.Tests.csproj": NETLIB % ("<IsTestProject>true</IsTestProject>",
                                                         '<ItemGroup><ProjectReference Include="../Svc/Svc.csproj" /></ItemGroup>'),
                 "Svc.Tests/T.cs": "class T{}"}
        if lock:
            files.update({"Svc/packages.lock.json": EMPTY_LOCK, "Svc.Tests/packages.lock.json": EMPTY_LOCK})
        return temp_repo(self, files)

    def test_secrets_exclude_keeps_the_project_cached_and_the_key_file_out_of_the_key(self):
        r = self.repo('[[override]]\nproject = "Svc"\nsecrets = "exclude"\n')
        files = gen_into(self, r)
        man = json.loads(files["manifest.json"])
        self.assertEqual(man["secretFiles"], ["Svc/server.key"])
        self.assertEqual(man["projects"]["dotnet-svc"]["secretFiles"], ["Svc/server.key"])
        self.assertFalse(man["projects"]["dotnet-svc"].get("uncached"))
        tj = json.loads(files["turbo.json"])
        self.assertIn("!$TURBO_ROOT$/../Svc/server.key", tj["tasks"]["@tt-cache/dotnet-svc#build"]["inputs"])
        pj = json.loads(files["pkgs/dotnet-svc.tests/package.json"])["tt"]
        self.assertEqual(pj["secretSources"]["build"], ["Svc/server.key"], "a consumer may copy it too")
        unc, _ = uncached_after_taint(self, r)
        self.assertNotIn("@tt-cache/dotnet-svc#build", unc, "an overridden key file is allowed")
        self.assertTrue(any("OVERRIDE: dotnet-svc secrets=exclude" in x for x in gen_report(r)))

    def test_a_secret_in_settings_or_env_makes_the_project_and_its_consumers_uncached(self):
        # redesign: no JSON sanitizer; only pure key files can be excluded
        for extra in ({}, {"Svc/.env": "VITE_FEATURE_ENABLED=true\nAPI_TOKEN=x\n"}):
            with self.subTest(extra=sorted(extra)):
                r = self.repo('[[override]]\nproject = "Svc"\nsecrets = "exclude"\n', settings_secret=not extra)
                if extra:
                    write_tree(r, extra)
                    run("git", "add", "Svc/.env", cwd=r)
                ctx = gen.Ctx(r)
                files = gen.generate(ctx, with_lock=False)
                bad = "Svc/.env" if extra else "Svc/appsettings.json"
                self.assertNotIn(bad, json.loads(files["manifest.json"])["secretFiles"], "never excluded, never keyed")
                self.assertTrue(any(bad in w and "no pure key file" in w for w in ctx.warnings), ctx.warnings)
                gen_into(self, r)
                unc, err = uncached_after_taint(self, r)
                self.assertIn(bad, unc.get("@tt-cache/dotnet-svc#build", ""), "visible reason")
                self.assertIn("@tt-cache/dotnet-svc.tests#build", unc, "its consumers follow")
        self.assertTrue(gen.is_key_file("a/localhost.key") and gen.is_key_file("a/x.p12"))
        self.assertFalse(gen.is_key_file("a/appsettings.json") or gen.is_key_file("a/.env"))

    def test_unlocked_override_was_removed(self):
        r = self.repo('[[override]]\nproject = "Svc"\nunlocked = "cache"\n', lock=False)
        ctx = gen.Ctx(r)
        gen.generate(ctx, with_lock=False)
        self.assertIn('unlocked = "cache" was removed', "\n".join(ctx.errors))

    def test_solution_mode_one_build_tests_no_build_and_a_filter_for_unbuildable_members(self):
        r = self.repo('[dotnet]\nsolution = "All.sln"\n\n[[override]]\nproject = "Svc"\nsecrets = "exclude"\n')
        files = gen_into(self, r)
        self.assertEqual(json.loads(files["All.slnf"])["solution"]["path"], "../All.sln")
        self.assertNotIn("Db", files["All.slnf"])
        # the manifest is the proof that tt-cache wrote it: gone from the graph, it is stale and is cleaned up; a hand-made copy never is
        (r / ".turboturbo/Copy.slnf").write_text(files["All.slnf"])
        cur, other = gen.existing(gen.Ctx(r), {k: v for k, v in files.items() if k != "All.slnf"})
        self.assertEqual((cur.get("All.slnf"), other), (files["All.slnf"], ["Copy.slnf"]))
        (r / ".turboturbo/Copy.slnf").unlink()
        sln = json.loads(files["pkgs/dotnet-sln-all/package.json"])["tt"]
        steps = " && ".join(sln["steps"]["build"])
        self.assertIn("dotnet build .turboturbo/All.slnf -c Release -p:RestoreLockedMode=true", steps)
        self.assertNotIn("PathMap", steps, "tests find their sources through [CallerFilePath]")
        self.assertEqual(sorted(sln["outputs"]["build"]), sorted(["Svc/bin/Release/net9.0/**", "Svc.Tests/bin/Release/net9.0/**"]))
        self.assertEqual(sln["secretSources"]["build"], ["Svc/server.key"])
        tst = json.loads(files["pkgs/dotnet-svc.tests/package.json"])["tt"]
        self.assertIn("--no-build", " ".join(tst["steps"]["test"]))
        self.assertEqual(tst["restores"]["test"], [["dotnet-sln-all", "build", ["Svc.Tests/bin/Release/net9.0/**"]]])
        man = json.loads(files["manifest.json"])
        self.assertTrue(man["projects"]["dotnet-sln-all"]["pathKeyed"])
        self.assertNotIn("dotnet-svc", man["projects"], "absorbed into the solution build")
        tj = json.loads(files["turbo.json"])
        ins = tj["tasks"]["@tt-cache/dotnet-sln-all#build"]["inputs"]
        self.assertIn("$TURBO_ROOT$/../Svc/**", ins)
        self.assertIn("$TURBO_ROOT$/../Svc.Tests/**", ins)
        self.assertIn("!$TURBO_ROOT$/../Svc/server.key", ins)
        gen.write_fingerprints(r)
        fp = json.loads((r / ".turboturbo/state/fp/dotnet-sln-all.json").read_text())
        self.assertEqual(fp["checkout"], str(r))
        self.assertEqual(fp["secret-files"], {"Svc/server.key": "present"}, "path-only")


def gen_report(r):
    ctx = gen.Ctx(r)
    gen.generate(ctx, with_lock=False)
    return ctx.report


class P3_TtRunSeveralTasks(unittest.TestCase):
    def test_comma_separated_tasks_are_one_turbo_run(self):
        src = (REPO / "bin" / "tt-cache").read_text()
        self.assertIn('IFS=, read -ra tasks <<< "$task"', src)


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class EvaluationsSkipTheMSBuildServer(unittest.TestCase):
    """evaluations run side by side, and clients that reach one MSBuild server together can fail: neither kind may use it"""

    def test_a_developers_server_setting_does_not_reach_them(self):
        seen = []

        def fake(cmd, cwd=None, timeout=120, env=None):
            seen.append((os.environ if env is None else env).get("DOTNET_CLI_USE_MSBUILD_SERVER"))

        with mock.patch.dict(os.environ, {"DOTNET_CLI_USE_MSBUILD_SERVER": "1"}), mock.patch.object(gen, "sh", fake):
            gen.msbuild(Path("/nowhere/A.csproj"), ["TargetFramework"])
            gen.msbuild_imports(Path("/nowhere/A.csproj"))
        self.assertEqual(seen, ["0", "0"])


class P3_GenIgnoresRestoreState(unittest.TestCase):
    def test_a_previous_restore_in_obj_does_not_change_the_graph(self):
        files = {"package.json": '{"name":"root","private":true}', "Svc/Svc.csproj": NETLIB % ("", ""),
                 "Svc/packages.lock.json": EMPTY_LOCK, "Svc/C.cs": "class C{}"}
        r = temp_repo(self, files)
        clean = gen_into(self, r)
        write_tree(r, {"Svc/obj/Svc.csproj.nuget.g.props":
                       '<Project><PropertyGroup><IsTestProject>true</IsTestProject></PropertyGroup></Project>'})
        ctx = gen.Ctx(r)
        dirty = gen.generate(ctx, with_lock=False)
        self.assertEqual(gen._lenient(dirty)["manifest.json"], gen._lenient(clean)["manifest.json"])
        self.assertNotIn("test", json.loads(dirty["manifest.json"])["projects"]["dotnet-svc"]["tasks"])


class P3_AndroidEnv(unittest.TestCase):
    def test_android_sdk_and_jdk_reach_the_build_and_their_content_is_fingerprinted(self):
        for v in ("ANDROID_HOME", "ANDROID_SDK_ROOT", "AndroidSdkDirectory", "JAVA_HOME"):
            self.assertIn(v, gen.PASS_THROUGH)
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / "sdk/platforms/android-36").mkdir(parents=True)
            (Path(td) / "sdk/build-tools/36.0.0").mkdir(parents=True)
            (Path(td) / "jdk").mkdir()
            (Path(td) / "jdk/release").write_text('JAVA_VERSION="21.0.11"\n')
            env = {k: os.environ.pop(k) for k in ("AndroidSdkDirectory", "ANDROID_HOME", "ANDROID_SDK_ROOT", "JAVA_HOME") if k in os.environ}
            try:
                os.environ.update(ANDROID_HOME=f"{td}/sdk", JAVA_HOME=f"{td}/jdk")
                self.assertEqual(gen.android_sdk(), "platforms=android-36; build-tools=36.0.0; platform-tools=none; jdk=21.0.11")
            finally:
                for k in ("ANDROID_HOME", "JAVA_HOME"):
                    os.environ.pop(k, None)
                os.environ.update(env)


# ------------------------------------------------------------------------------------------ round 4 pilot review (findings 1-9)
APP_ON_SVC = NETLIB % ("", '<ItemGroup><ProjectReference Include="../Svc/Svc.csproj" /></ItemGroup>')


EMPTY_7Z = Path(os.environ.get("NUGET_PACKAGES") or Path.home() / ".nuget/packages") / "emptyfiles/4.4.0/EmptyFiles/archive/empty.7z"


class F3_ZipBasedPackages(unittest.TestCase):
    def test_apk_aab_and_any_zip_under_another_name_are_inspected(self):
        sm = load_stage()
        sm.init(tempfile.gettempdir() + "/x/.turboturbo")
        def dz(members):                        # deflated, as an APK/AAB is: the raw bytes never show the PEM
            import zipfile as _zf
            b = io.BytesIO()
            with _zf.ZipFile(b, "w", _zf.ZIP_DEFLATED) as z:
                for n, d in members.items():
                    z.writestr(n, d)
            return b.getvalue()
        bad = dz({"assets/appsettings.json": '{"k": "%s"}' % (PEM.replace("\n", "\\n") + " pad" * 200)})
        self.assertNotIn(b"PRIVATE KEY", bad)
        good = dz({"classes.dex": "dex", "res/a.xml": "<a/>"})
        for name in ("app.apk", "app.aab", "lib.aar", "x.nupkg", "x.jar", "x.xap", "x.msix", "blob.bin"):
            self.assertIsNotNone(sm.leak(name, io.BytesIO(bad)), name)
            self.assertIsNone(sm.leak(name, io.BytesIO(good)), name)
        self.assertIsNotNone(sm.leak("outer.zip", io.BytesIO(dz({"inner.apk": bad}))), "nested, any name")
        self.assertIsNotNone(sm.leak("inner.data", io.BytesIO(dz({"inner.data2": bad}))), "nested, sniffed")

    def test_compressed_streams_are_opened_and_opaque_packages_refused(self):
        import gzip
        sm = load_stage()
        sm.init(tempfile.gettempdir() + "/x/.turboturbo")
        self.assertIsNotNone(sm.leak("a.json.gz", io.BytesIO(gzip.compress(PEM.encode()))))
        self.assertIsNone(sm.leak("a.js.gz", io.BytesIO(gzip.compress(b"console.log(1)"))))
        self.assertIsNotNone(sm.leak("a.bin", io.BytesIO(gzip.compress(PEM.encode()))), "gzip sniffed by magic")
        for n in ("x.7z", "x.msi", "x.rar", "x.br"):
            self.assertIn("cannot open", sm.leak(n, io.BytesIO(b"\0" * 64)) or "", n)
        self.assertIn("cannot open", sm.leak("o.zip", io.BytesIO(zbytes({"pkg.7z": "x"}))) or "")

    def test_a_package_store_copy_is_not_enough_only_reviewed_digests_are(self):
        # review #3: any same-name same-digest file in the (mutable) NuGet store qualified
        data = b"7z\xbc\xaf'\x1c not reviewed"
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / "emptyfiles/8.0.0/files/archive").mkdir(parents=True)
            (Path(td) / "emptyfiles/8.0.0/files/archive/empty.7z").write_bytes(data)
            with mock.patch.dict(os.environ, {"NUGET_PACKAGES": td}):
                sm = load_stage()
                sm.init(tempfile.gettempdir() + "/x/.turboturbo")
                self.assertIn("cannot open", sm.leak("bin/EmptyFiles/archive/empty.7z", io.BytesIO(data)) or "")
                d = hashlib.sha256(data).hexdigest()
                sm.OPAQUE_ALLOW[d] = "test"
                acc = []
                self.assertEqual(sm.PKG_COPY, sm.leak("bin/x.7z", io.BytesIO(data), acc))
                self.assertEqual([{"path": "bin/x.7z", "sha256": d}], acc)
        self.assertIn("5bc3a0638e7c9286a5b28dd5f32cd096bf5dd9c56e2c45afbd5e27d5353ce4ba", load_stage().OPAQUE_ALLOW,
                      "the reviewed EmptyFiles empty.7z")

    def test_name_policy_applies_before_the_opaque_exception_at_every_level(self):
        # review #3: an APK with an allowlisted member under .ssh/ was accepted
        sm = load_stage()
        sm.init(tempfile.gettempdir() + "/x/.turboturbo")
        data = b"7z\xbc\xaf'\x1c reviewed"
        sm.OPAQUE_ALLOW[hashlib.sha256(data).hexdigest()] = "test"
        self.assertIsNotNone(sm.leak("app.apk", io.BytesIO(zbytes({".ssh/id_rsa.7z": data}))))
        self.assertIsNotNone(sm.leak("o.zip", io.BytesIO(zbytes({"in.zip": zbytes({".aws/x.7z": data})}))), "nested")
        self.assertIsNotNone(sm.leak(".ssh/a.7z", io.BytesIO(data)), "top level")
        acc = []
        self.assertEqual(sm.PKG_COPY, sm.leak("o.zip", io.BytesIO(zbytes({"in.zip": zbytes({"lib/a.7z": data})})), acc))
        self.assertEqual(["o.zip!in.zip!lib/a.7z"], [a["path"] for a in acc], "nested exceptions are recorded")

    def test_a_compressed_stream_inner_name_follows_the_name_policy(self):
        # review #3: server.key.gz with key material but no text marker passed
        import gzip
        sm = load_stage()
        sm.init(tempfile.gettempdir() + "/x/.turboturbo")
        raw = gzip.compress(os.urandom(64))
        self.assertIsNotNone(sm.leak("out/server.key.gz", io.BytesIO(raw)))
        self.assertIsNotNone(sm.leak("o.zip", io.BytesIO(zbytes({"certs/server.pem.xz": __import__("lzma").compress(b"x")}))))
        self.assertIsNone(sm.leak("out/app.js.gz", io.BytesIO(raw)))

    @unittest.skipUnless(EMPTY_7Z.is_file(), "no EmptyFiles 4.4.0 in the NuGet store")
    def test_a_restored_allowlisted_package_validates_and_the_manifest_records_it(self):
        data = EMPTY_7Z.read_bytes()
        dig = hashlib.sha256(data).hexdigest()
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / "empty.7z").write_bytes(data)
            t = Tree({"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": ["bin/**"]}}})
            self.addCleanup(t.close)
            t.w(".gitignore", "bin/\n")
            run("git", "add", ".gitignore", cwd=t.root)
            t.task("s", "build", "mkdir -p bin && cp \"$P/empty.7z\" bin/empty.7z", mode="inplace")
            r = t.run_task("s", "build", env=dict(os.environ, P=td, NUGET_PACKAGES=td))
            self.assertEqual(r.returncode, 0, r.stderr)
            man = json.loads((t.gen / "pkgs/s/out/build/MANIFEST").read_text())
            self.assertEqual([{"path": "bin/empty.7z", "sha256": dig}], man["files"]["bin/empty.7z"]["opaque"])
        with tempfile.TemporaryDirectory() as empty:          # warm hit: no package store at all
            r = t.stage("check", "--run", t.summary([("s", "build", "HIT", 0)]), env=dict(os.environ, NUGET_PACKAGES=empty))
            self.assertEqual(r.returncode, 0, r.stderr)


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class F4_SolutionIsAGraphInput(unittest.TestCase):
    def test_a_project_added_to_the_sln_makes_the_generated_files_stale(self):
        sln = ('Microsoft Visual Studio Solution File, Format Version 12.00\n'
               'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Svc", "Svc\\Svc.csproj", "{11111111-1111-1111-1111-111111111111}"\nEndProject\n')
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}', "turboturbo.toml": '[dotnet]\nsolution = "All.sln"\n',
                             "All.sln": sln, "Svc/Svc.csproj": NETLIB % ("", ""), "Svc/packages.lock.json": EMPTY_LOCK,
                             "Svc/C.cs": "class C{}", "Extra/Extra.csproj": NETLIB % ("", ""),
                             "Extra/packages.lock.json": EMPTY_LOCK, "Extra/E.cs": "class E{}"})
        gen_into(self, r)
        self.assertEqual(gen.verify(r), 0)
        self.assertIn("All.sln", json.loads((r / ".turboturbo/manifest.json").read_text())["graph"])
        (r / "All.sln").write_text(sln + 'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Extra", "Extra\\Extra.csproj", '
                                         '"{55555555-5555-5555-5555-555555555555}"\nEndProject\n')
        self.assertEqual(gen.verify(r), 1, "the solution build would miss Extra: refuse before any cache lookup")


VMOD = importlib.util.spec_from_file_location("verify_mod", REPO / "tt-gen" / "verify.py")
verify_mod = importlib.util.module_from_spec(VMOD)
VMOD.loader.exec_module(verify_mod)


class F5_VerifySamePathAndInputs(unittest.TestCase):
    def test_the_copy_holds_the_tracked_files_an_exclude_override_names(self):
        r = temp_repo(self, {"p/localhost.key": "KEY", "p/vite.config.ts": "x", ".turboturbo/manifest.json":
                             json.dumps({"secretFiles": ["p/localhost.key", "p/untracked.key"], "projects": {}})})
        (r / "p/untracked.key").write_text("U")
        (r / "p/other.pem").write_text("P")
        run("git", "add", "p/other.pem", cwd=r)
        with tempfile.TemporaryDirectory() as td:
            verify_mod.copy_checkout(r, Path(td) / "c")
            self.assertEqual((Path(td) / "c/p/localhost.key").read_text(), "KEY")
            self.assertFalse((Path(td) / "c/p/untracked.key").exists(), "only tracked files")
            self.assertFalse((Path(td) / "c/p/other.pem").exists(), "other secret files are still never copied")

    def test_filters_and_path_keyed_tasks_shape_the_sample(self):
        with tempfile.TemporaryDirectory() as td:
            g = Path(td)
            (g / "manifest.json").write_text(json.dumps({"projects": {
                "sln": {"package": "@tt-cache/sln", "tasks": ["build"], "outputs": {"build": ["x/**"]}, "pathKeyed": True},
                "a": {"package": "@tt-cache/a", "tasks": ["build"], "outputs": {"build": ["a/**"]}},
                "b": {"package": "@tt-cache/b", "tasks": ["build"], "outputs": {"build": ["b/**"]}}}}))
            self.assertEqual([c[0] for c in verify_mod.candidates(g, set(), {"@tt-cache/b"})], ["a", "sln"])
            self.assertEqual([c[0] for c in verify_mod.candidates(g, set(), set())], ["a", "b", "sln"], "path-keyed: still sampled")
        self.assertEqual(verify_mod.main(["--root", "/nonexistent", "--bogus"]), 2)

    def test_a_failed_bind_over_the_checkout_is_a_setup_error_not_a_scratch_rebuild_or_a_pass(self):
        # review #5 / redesign: without the bind a sampled path-keyed task cannot be rebuilt: exit 2, never a silent pass
        r = temp_repo(self, {".turboturbo/manifest.json": json.dumps({"projects": {
            "sln": {"package": "@tt-cache/sln", "tasks": ["build"], "outputs": {"build": ["x/**"]}, "pathKeyed": True}}})})
        calls, runs = [], []
        def prefix(copy, root):
            calls.append((copy, root))
            return None                                           # the bind over the real checkout fails
        def tt_run(root, *a, **kw):
            runs.append(root)
            return subprocess.CompletedProcess([], 0, "", "")
        with mock.patch.object(verify_mod, "same_path_prefix", prefix), mock.patch.object(verify_mod, "tt_run", tt_run), \
                mock.patch.object(verify_mod, "copy_checkout", lambda root, dst: 0), \
                mock.patch.object(verify_mod, "can_same_path", lambda: True):
            self.assertEqual(verify_mod.main(["--root", str(r), "--seed", "1"]), 2)
        self.assertTrue(calls and all(root == r.resolve() for _, root in calls), "the probe binds over the real checkout")
        self.assertEqual(len(runs), 1, "only the checkout run; no rebuild at the scratch path")

    @unittest.skipUnless(getattr(verify_mod, "can_same_path", lambda: True)(), "no unprivileged user+mount namespaces here")
    def test_the_rebuild_runs_at_the_checkout_path_and_never_sees_the_checkout(self):
        with tempfile.TemporaryDirectory() as td:
            root, copy = Path(td, "repo"), Path(td, "scratch", "repo")
            root.mkdir()
            copy.mkdir(parents=True)
            (root / "who").write_text("checkout")
            (copy / "who").write_text("copy")
            pre = verify_mod.same_path_prefix(copy, root)
            r = subprocess.run(pre + ["sh", "-c", 'pwd; cat who; echo built > out'], cwd=root, capture_output=True, text=True)
            self.assertEqual(r.stdout.split(), [str(root), "copy"], r.stderr)
            self.assertEqual((copy / "out").read_text(), "built\n")
            self.assertFalse((root / "out").exists(), "nothing reaches the real checkout")


class V1_VerifyKnownNoise(unittest.TestCase):
    """round 5: reviewed known non-reproducible outputs (policy.json verify_noise) and tasks uncached at run time"""
    APK = "src/App/bin/Release/net10.0-android/com.x.app-Signed.apk"
    DLL = "src/App/bin/Release/net10.0-android/App.dll"
    EP = "src/Web/bin/Release/net10.0/Web.staticwebassets.endpoints.json"
    PICK = [("sln", "@tt-cache/sln", "build")]

    ROOTS = ["src/App/bin/Release/net10.0-android", "src/Web/bin/Release/net10.0", "src/App/bin/Release/net10.0-android-backup",
             "src/App/bin/Release/net10.0-android35.0"]

    def cmp(self, old, new, hit=True, unc=None, roots=ROOTS):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            res = verify_mod.compare(self.PICK, {("sln", "build"): old}, {("sln", "build"): new},
                                     {("sln", "build")} if hit else set(), verify_mod.noise_rules(), unc,
                                     {("sln", "build"): roots})
        return res, out.getvalue()

    def test_a_listed_file_that_differs_passes_and_is_printed_with_its_reason(self):
        old = {self.APK: "a" * 64, self.DLL: "b" * 64, self.EP: "c" * 64, "src/Lib/bin/Release/net10.0/Lib.dll": "d" * 64}
        new = {**old, self.APK: "1" * 64, self.DLL: "2" * 64, self.EP: "3" * 64}
        (bad, ver, _, _, quiet), out = self.cmp(old, new)
        self.assertEqual((bad, ver, quiet), (0, 1, 3), out)
        for f in (self.APK, self.DLL, self.EP):
            self.assertIn(f"noise sln#build: {f}: ", out)
        self.assertIn("MVID", out)
        self.assertIn("3 known-noise file(s) differ", out)

    def test_an_unlisted_differing_file_fails(self):
        lib = "src/Lib/bin/Release/net10.0/Lib.dll"                  # not an android dir: never noise
        apk_elsewhere = "src/App/obj/Release/net10.0-android/x.apk"  # android package outside bin/<cfg>/<tfm>/: not on the list
        backup = "src/App/bin/Release/net10.0-android-backup/Helper.dll"   # not a valid Android TFM: never noise
        old = {lib: "a" * 64, apk_elsewhere: "b" * 64, "x/endpoints.json": "c" * 64, backup: "d" * 64}
        for f in old:
            (bad, _, _, _, quiet), out = self.cmp(old, {**old, f: "9" * 64})
            self.assertEqual((bad, quiet), (1, 0), f)
            self.assertIn(f"MISMATCH sln#build", out)

    def test_noise_needs_a_valid_android_tfm_and_a_declared_output_dir(self):
        ver = "src/App/bin/Release/net10.0-android35.0/App.dll"              # optional numeric platform version: valid
        (bad, _, _, _, quiet), out = self.cmp({ver: "a" * 64}, {ver: "b" * 64})
        self.assertEqual((bad, quiet), (0, 1), out)
        (bad, _, _, _, quiet), out = self.cmp({self.DLL: "a" * 64}, {self.DLL: "b" * 64}, roots=["src/Other/bin/Release/net10.0"])
        self.assertEqual((bad, quiet), (1, 0), "outside the task's declared output dirs: compared")
        sub = "src/App/bin/Release/net10.0-android/sub/App.dll"
        (bad, _, _, _, quiet), out = self.cmp({sub: "a" * 64}, {sub: "b" * 64})
        self.assertEqual((bad, quiet), (1, 0), "only files directly in the output dir")

    def test_a_listed_file_missing_on_one_side_fails(self):
        old = {self.APK: "a" * 64, "keep": "k" * 64}
        (bad, _, _, _, _), out = self.cmp(old, {"keep": "k" * 64})
        self.assertEqual(bad, 1)
        self.assertIn("only in the cached result", out)
        (bad, _, _, _, _), out = self.cmp({"keep": "k" * 64}, old)
        self.assertEqual(bad, 1)
        self.assertIn("only in the rebuild", out)

    def test_a_task_uncached_at_run_time_is_skipped_with_its_reason_not_a_mismatch(self):
        (bad, ver, _, skipped, _), out = self.cmp(None, None, hit=False, unc={"@tt-cache/sln#build": "secret file foo.env"})
        self.assertEqual((bad, ver, skipped), (0, 0, ["sln#build"]), out)
        self.assertIn("skip sln#build: uncached at `tt-cache run` time", out)
        self.assertIn("secret file foo.env", out)
        (bad, *_), _ = self.cmp(None, None, hit=False)           # without that reason, missing outputs are still a failure
        self.assertEqual(bad, 1)

    def test_a_task_uncached_in_the_checkout_run_is_dropped_before_the_rebuild(self):
        r = temp_repo(self, {".turboturbo/manifest.json": json.dumps({"projects": {
            "sln": {"package": "@tt-cache/sln", "tasks": ["build"], "outputs": {"build": ["x/**"]}},
            "a": {"package": "@tt-cache/a", "tasks": ["build"], "outputs": {"build": ["a/**"]}}}})})
        runs = []
        def tt_run(root, tasks, pkgs, env, **kw):
            runs.append(sorted(pkgs))
            if len(runs) == 1:
                (Path(root) / ".turboturbo/local/node_modules/state").mkdir(parents=True, exist_ok=True)
                (Path(root) / ".turboturbo/local/node_modules/state/uncached.json").write_text(json.dumps({"@tt-cache/sln#build": "secret in settings"}))
            return subprocess.CompletedProcess([], 0, "", "")
        out = io.StringIO()
        with mock.patch.object(verify_mod, "tt_run", tt_run), mock.patch.object(verify_mod, "same_path_prefix", lambda c, r: None), \
                mock.patch.object(verify_mod, "outputs", lambda g, s, t: {"f": "a" * 64}), \
                mock.patch.object(verify_mod, "copy_checkout", lambda root, dst: 0), contextlib.redirect_stdout(out):
            self.assertEqual(verify_mod.main(["--root", str(r), "--seed", "1", "--sample", "2"]), 0, out.getvalue())
        self.assertEqual(runs, [["@tt-cache/a", "@tt-cache/sln"], ["@tt-cache/a"]], "the uncached task is not rebuilt")
        self.assertIn("skip sln#build: uncached at `tt-cache run` time", out.getvalue())
        self.assertIn("secret in settings", out.getvalue())
        self.assertIn("1 task(s) skipped as uncached at run time", out.getvalue())


class F6_LockfileGuard(unittest.TestCase):
    def test_a_failed_restore_that_rewrites_lockfiles_leaves_the_checkout_as_it_was(self):
        t = Tree({"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": []}}})
        self.addCleanup(t.close)
        a = t.w("A/packages.lock.json", "ORIGINAL")
        os.utime(a, ns=(1_000_000_000, 1_000_000_000))
        run("git", "add", "A/packages.lock.json", cwd=t.root)
        fake = t.root.parent / f"{t.root.name}-bin"
        fake.mkdir()
        (fake / "dotnet").write_text('#!/bin/sh\necho NEW > "$R/A/packages.lock.json"; mkdir -p "$R/B"; echo NEW > "$R/B/packages.lock.json"; exit 1\n')
        (fake / "dotnet").chmod(0o755)
        self.addCleanup(shutil.rmtree, fake, True)
        t.task("s", "build", [gen.guarded_restore("dotnet restore x.sln --locked-mode")], mode="inplace")
        env = dict(os.environ, TT_CACHE_HOME=str(REPO), PATH=f"{fake}:{os.environ['PATH']}")
        r = t.run_task("s", "build", env=env)
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(a.read_text(), "ORIGINAL")
        self.assertEqual(a.stat().st_mtime_ns, 1_000_000_000)
        self.assertFalse((t.root / "B/packages.lock.json").exists())
        self.assertIn("put back", r.stderr + r.stdout)
        (fake / "dotnet").write_text("#!/bin/sh\nexit 0\n")              # a clean restore passes the guard
        self.assertEqual(t.run_task("s", "build", env=env).returncode, 0)

    def test_ignored_and_project_named_lockfiles_are_guarded_too(self):
        # review #6: only git-visible packages.lock.json were snapshotted
        t = Tree({"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": []}}})
        self.addCleanup(t.close)
        t.w(".gitignore", "A/\n")
        run("git", "add", ".gitignore", cwd=t.root)
        a = t.w("A/packages.lock.json", "ORIGINAL")
        (t.gen / "manifest.json").write_text(json.dumps({"projects": {"s": {"lockPaths": [
            "A/packages.lock.json", "B/packages.B.lock.json"]}}}))
        fake = t.root.parent / f"{t.root.name}-bin"
        fake.mkdir()
        (fake / "dotnet").write_text('#!/bin/sh\necho NEW > "$R/A/packages.lock.json"; mkdir -p "$R/B"; '
                                     'echo NEW > "$R/B/packages.B.lock.json"; mkdir -p "$R/C"; echo NEW > "$R/C/packages.C.lock.json"\n')
        (fake / "dotnet").chmod(0o755)
        self.addCleanup(shutil.rmtree, fake, True)
        t.task("s", "build", [gen.guarded_restore("dotnet restore x.sln --locked-mode")], mode="inplace")
        r = t.run_task("s", "build", env=dict(os.environ, TT_CACHE_HOME=str(REPO), PATH=f"{fake}:{os.environ['PATH']}"))
        self.assertNotEqual(r.returncode, 0)
        self.assertEqual(a.read_text(), "ORIGINAL")
        self.assertFalse((t.root / "B/packages.B.lock.json").exists())
        self.assertFalse((t.root / "C/packages.C.lock.json").exists(), "a visible project-named lockfile")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_only_a_tracked_standard_lockfile_is_cacheable(self):
        # redesign: tt-cache does not imitate NuGet's lockfile lookup; anything but a tracked packages.lock.json is uncached
        files = {"package.json": '{"name":"root","private":true}', "App/A.cs": "class A{}",
                 "App/App.csproj": NETLIB % ("<NuGetLockFilePath>../locks/app.json</NuGetLockFilePath>", "")}
        why = lambda r: json.loads(gen_into(self, r)["manifest.json"])["projects"]["dotnet-app"].get("uncached", {}).get("build", "")
        self.assertIn("non-standard lockfile (NuGetLockFilePath", why(temp_repo(self, files)))
        plain = {**files, "App/App.csproj": NETLIB % ("", "")}
        r = temp_repo(self, {**plain, "App/packages.App.lock.json": EMPTY_LOCK})
        self.assertIn("non-standard lockfile (App/packages.App.lock.json)", why(r))
        self.assertIn("App/packages.App.lock.json", json.loads(gen_into(self, r)["manifest.json"])["projects"]["dotnet-app"]["lockPaths"],
                      "still guarded around restores")
        r = temp_repo(self, {**plain, ".gitignore": "packages.lock.json\n"})
        write_tree(r, {"App/packages.lock.json": EMPTY_LOCK})
        self.assertIn("not tracked by git", why(r), "git-ignored lockfile")
        r = temp_repo(self, plain)
        write_tree(r, {"App/packages.lock.json": EMPTY_LOCK})
        self.assertIn("not tracked by git", why(r), "untracked lockfile")
        self.assertEqual(why(temp_repo(self, {**plain, "App/packages.lock.json": EMPTY_LOCK})), "", "tracked standard lockfile")
        self.assertIn("no packages.lock.json", why(temp_repo(self, plain)))

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_solution_and_no_build_test_restores_are_guarded(self):
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}', "turboturbo.toml": '[dotnet]\nsolution = "All.sln"\n',
                             "All.sln": SLN, "Db/Db.sqlproj": "<Project />",
                             "Svc/Svc.csproj": NETLIB % ("", ""), "Svc/C.cs": "class C{}", "Svc/packages.lock.json": EMPTY_LOCK,
                             "Svc.Tests/Svc.Tests.csproj": NETLIB % ("<IsTestProject>true</IsTestProject>",
                                                                     '<ItemGroup><ProjectReference Include="../Svc/Svc.csproj" /></ItemGroup>'),
                             "Svc.Tests/T.cs": "class T{}", "Svc.Tests/packages.lock.json": EMPTY_LOCK})
        files = gen_into(self, r)
        for slug, t, verb in (("dotnet-sln-all", "build", "dotnet build"), ("dotnet-svc.tests", "test", "dotnet restore")):
            steps = json.loads(files[f"pkgs/{slug}/package.json"])["tt"]["steps"][t]
            restore = next(s for s in steps if verb in s)
            self.assertIn("locks save", restore.split(verb)[0])
            self.assertIn("locks check", restore.split(verb)[1])
            if verb == "dotnet build":
                self.assertIn("-p:RestoreLockedMode=true", restore, "the build's own restore is locked")
                self.assertNotIn("--no-restore", restore)
            self.assertNotIn("git -C", " ".join(steps))


class F7_SizingDeadline(unittest.TestCase):
    def test_bin_tt_bounds_the_whole_sizing_step(self):
        src = BIN.read_text()
        sz = src[src.index("size-aware remote timeouts"):src.index("# 4. turbo")]
        self.assertIn("TT_CACHE_SIZE_DEADLINE_MS", sz)
        self.assertIn('timeout "$SB"', sz, "the sizing dry run shares the deadline (was 120 s)")
        self.assertNotIn("dry_run \"$@\"", sz)


class T10_DotnetBuildsDoNotEmbedTheCommit(unittest.TestCase):
    def test_every_dotnet_build_turns_source_control_queries_off(self):
        # tester: assemblies carried the commit SHA (InformationalVersion / SourceLink): a hit returned an older commit's stamp
        self.assertIn("-p:EnableSourceControlManagerQueries=false", gen.DOTNET_NO_COMMIT)
        self.assertIn("-p:IncludeSourceRevisionInInformationalVersion=false", gen.DOTNET_NO_COMMIT)
        src = (REPO / "tt-gen/gen.py").read_text()
        self.assertEqual(src.count("{DOTNET_NO_COMMIT}"), 2, "in-place and redirect project builds")
        self.assertEqual(src.count("{DOTNET_COMMIT_FLAGS}"), 3, "solution build, and the restore and graph build of the project cache")
        self.assertIn(gen.DOTNET_NO_COMMIT.strip(), gen.DOTNET_COMMIT_FLAGS)
        self.assertIn("DIFFERS FROM NATIVE", (REPO / "tt-gen/summary.py").read_text())


class F8_WritesNeedTrustedCI(unittest.TestCase):
    def trusted(self, **env):
        e = {k: v for k, v in os.environ.items() if k not in ("TF_BUILD", "SYSTEM_PULLREQUEST_ISFORK", "GITHUB_ACTIONS", "GITHUB_EVENT_NAME",
                                                        "GITHUB_EVENT_PATH", "BUILD_REASON", "SYSTEM_PULLREQUEST_PULLREQUESTID")}
        e.update(env, TT_CACHE_WRITE="1", TT_CACHE_AZURE_SAS="sv=1&sp=racwl&sig=x")
        return run("bash", "-c", f'. "{REPO}/tt-cache/lib.sh"; tt_load_sas; tt_writer', env=e).returncode == 0

    def test_a_developer_shell_with_a_write_sas_is_no_writer(self):
        self.assertFalse(self.trusted())
        self.assertTrue(self.trusted(TF_BUILD="True"))
        self.assertFalse(self.trusted(TF_BUILD="True", SYSTEM_PULLREQUEST_ISFORK="True"))
        self.assertTrue(self.trusted(TF_BUILD="True", SYSTEM_PULLREQUEST_ISFORK="False"))
        self.assertTrue(self.trusted(GITHUB_ACTIONS="true", GITHUB_EVENT_NAME="push"))
        self.assertFalse(self.trusted(GITHUB_ACTIONS="true", GITHUB_EVENT_NAME="pull_request_target"))

    def test_fork_prs_and_missing_pr_metadata_cannot_write(self):
        # review #8: a GitHub pull_request from a fork wrote
        def ev(head, base, fork):
            p = Path(tempfile.mkstemp(suffix=".json")[1])
            self.addCleanup(p.unlink)
            p.write_text(json.dumps({"pull_request": {"head": {"repo": {"full_name": head, "fork": fork}},
                                                      "base": {"repo": {"full_name": base}}}}))
            return str(p)
        gh = dict(GITHUB_ACTIONS="true", GITHUB_EVENT_NAME="pull_request")
        self.assertFalse(self.trusted(**gh, GITHUB_EVENT_PATH=ev("evil/r", "o/r", True)))
        self.assertFalse(self.trusted(**gh, GITHUB_EVENT_PATH=ev("o/r", "o/r", None)), "ambiguous fork flag")
        self.assertFalse(self.trusted(**gh), "no payload")
        self.assertFalse(self.trusted(**gh, GITHUB_EVENT_PATH="/nonexistent"))
        self.assertFalse(self.trusted(GITHUB_ACTIONS="true"), "no event name")
        self.assertTrue(self.trusted(**gh, GITHUB_EVENT_PATH=ev("o/r", "o/r", False)))
        self.assertFalse(self.trusted(TF_BUILD="True", BUILD_REASON="PullRequest"), "ADO PR without the fork flag")
        self.assertTrue(self.trusted(TF_BUILD="True", BUILD_REASON="PullRequest", SYSTEM_PULLREQUEST_ISFORK="False"))
        self.assertNotIn('"${TT_CACHE_WRITE:-0}" = 1 ] && tt_sas_can_write', (REPO / "tt-cache/sccache.env.sh").read_text())
        self.assertIn("tt_trusted_ci", (REPO / "tt-cache/store.sh").read_text())


class S3_CredentialsKeepTheTrustModel(unittest.TestCase):
    """tt-cache/lib.sh with TT_CACHE_BACKEND=s3: an access key does not show its permissions, so what is not declared is not trusted"""
    KEY = "AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY=s/k+=\n"
    CI = dict(GITHUB_ACTIONS="true", GITHUB_EVENT_NAME="push")

    def lib(self, code, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "TF_", "GITHUB_", "SYSTEM_", "BUILD_", "AWS_"))}
        e.update(dict(TT_CACHE_BACKEND="s3", TT_CACHE_S3_BUCKET="bucket", TT_CACHE_S3_DEV_FILE="/nonexistent"), **env)
        r = run("bash", "-uc", f'. "{REPO}/tt-cache/lib.sh"; tt_load_sas; {code}', env=e)
        return r.stdout.strip()

    def writer(self, access, **env):
        return self.lib("tt_writer && echo yes", TT_CACHE_WRITE="1", TT_CACHE_S3_CREDENTIALS=self.KEY + access, **env) == "yes"

    def test_only_trusted_ci_writes(self):
        self.assertTrue(self.writer("TT_CACHE_S3_ACCESS=rw", **self.CI))
        self.assertFalse(self.writer("TT_CACHE_S3_ACCESS=rw"), "a developer shell")
        self.assertFalse(self.writer("TT_CACHE_S3_ACCESS=ro", **self.CI), "a read-only key")
        self.assertFalse(self.writer("TT_CACHE_S3_ACCESS=rw", GITHUB_ACTIONS="true", GITHUB_EVENT_NAME="pull_request"), "no proof of the same repo")

    def test_undeclared_access_counts_as_write_capable(self):
        for access, ro in (("TT_CACHE_S3_ACCESS=ro", "ro"), ("TT_CACHE_S3_ACCESS=rw", ""), ("", ""), ("TT_CACHE_S3_ACCESS=read", "")):
            self.assertEqual(self.lib("tt_sas_readonly && echo ro", TT_CACHE_S3_CREDENTIALS=self.KEY + access), ro, access)

    def test_ambient_aws_keys_count_only_in_ci(self):
        aws = dict(AWS_ACCESS_KEY_ID="AMBIENT", AWS_SECRET_ACCESS_KEY="s")
        self.assertEqual(self.lib("tt_sas_field ak", **aws), "")
        self.assertEqual(self.lib("tt_sas_field ak", **aws, **self.CI), "AMBIENT")
        self.assertEqual(self.lib("tt_sas_field ak", **aws, **self.CI, TT_CACHE_S3_CREDENTIALS=self.KEY), "AK", "tt's own setting wins")

    def test_bad_settings_never_reach_a_remote(self):
        azure = dict(TT_CACHE_AZURE_SAS="sv=1&sp=rl&sig=x")
        for bad in (dict(TT_CACHE_S3_BUCKET=""), dict(TT_CACHE_S3_BUCKET="a/b"), dict(TT_CACHE_S3_ENDPOINT="ftp://x"), dict(TT_CACHE_BACKEND="gcs")):
            self.assertEqual(self.lib('echo "[$TT_CACHE_SAS$TT_CACHE_ENDPOINT]"', TT_CACHE_S3_CREDENTIALS=self.KEY, **azure, **bad), "[]", bad)
        self.assertEqual(self.lib('echo "[$TT_CACHE_SAS]"', TT_CACHE_S3_CREDENTIALS="AWS_ACCESS_KEY_ID=a&sp=rl\nAWS_SECRET_ACCESS_KEY=x"), "[]", "field injection")

    def test_r2_endpoint_as_the_dashboard_shows_it(self):
        show = 'echo "$TT_CACHE_ENDPOINT $TT_CACHE_REGION $TT_CACHE_S3_KIND"'
        host = "https://0a1b.eu.r2.cloudflarestorage.com"
        for given in (host, host + "/", host + "/bucket", host + "/bucket/"):
            self.assertEqual(self.lib(show, TT_CACHE_S3_ENDPOINT=given, AWS_REGION="eu-west-1"), f"{host} auto r2", given)
        self.assertEqual(self.lib(show, TT_CACHE_S3_ENDPOINT=host + "/other").split()[:-1], ["us-east-1"], "no endpoint: another bucket's URL is refused")
        self.assertEqual(self.lib(show, AWS_REGION="eu-west-1"), "https://s3.eu-west-1.amazonaws.com eu-west-1 aws")
        self.assertEqual(self.lib(show, TT_CACHE_S3_ENDPOINT="http://minio:9000"), "http://minio:9000 us-east-1 other")

    def test_only_a_post_is_signed_in_headers(self):
        out = self.lib('tt_blob_url k POST uploads=; tt_blob_url k PUT', TT_CACHE_S3_CREDENTIALS=self.KEY).splitlines()
        self.assertIn("\tAuthorization: AWS4-HMAC-SHA256 ", out[0])
        self.assertNotIn("X-Amz-", out[0])
        self.assertIn("X-Amz-Signature=", out[1])
        self.assertNotIn("\t", out[1])

    def test_an_expired_session_key_is_not_used(self):
        for when, ok in (("2001-01-01T00:00:00+00:00", ""), ("2999-01-01T00:00:00Z", "ok")):
            self.assertEqual(self.lib("tt_sas_usable x && echo ok", TT_CACHE_S3_CREDENTIALS=self.KEY + f"AWS_CREDENTIAL_EXPIRATION={when}"), ok)

    def test_signature_matches_the_example_in_the_s3_documentation(self):
        spec = importlib.util.spec_from_file_location("s3sign", REPO / "tt-cache/s3sign.py")
        m = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(m)
        url = m.presign("GET", "https://examplebucket.s3.amazonaws.com/test.txt", now=1369353600, expires=86400,
                        cred=dict(ak="AKIAIOSFODNN7EXAMPLE", sk="wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY", rg="us-east-1"))
        self.assertTrue(url.endswith("X-Amz-Signature=aeeed9bbccd4d02ee5c0109b86d86835f995330da4c265957d157751f604d404"), url)


class R_StorageNames(unittest.TestCase):
    """TT_CACHE_STORAGE_*: one set of names for every provider, turned into the names of the provider that the URL shows"""
    URL = "https://abc.r2.cloudflarestorage.com/cache"

    def lib(self, code, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "AWS_"))}
        r = run("bash", "-uc", f'. "{REPO}/tt-cache/lib.sh"; tt_load_sas; {code}', env={**e, "TT_CACHE_S3_DEV_FILE": "/nonexistent", **env})
        return r.stdout.strip()

    def test_the_url_shows_the_provider(self):
        where = 'echo "$TT_CACHE_ACTIVE_BACKEND $TT_CACHE_ENDPOINT $TT_CACHE_CONTAINER_NAME ${TT_CACHE_REGION:-}"'
        self.assertEqual(self.lib(where, TT_CACHE_STORAGE_URL=self.URL + "/"), "s3 https://abc.r2.cloudflarestorage.com cache auto")
        self.assertEqual(self.lib(where, TT_CACHE_STORAGE_URL="https://s3.eu-west-1.amazonaws.com/cache", TT_CACHE_STORAGE_REGION="eu-west-1"),
                         "s3 https://s3.eu-west-1.amazonaws.com cache eu-west-1")
        self.assertEqual(self.lib(where, TT_CACHE_STORAGE_URL="https://acc.blob.core.windows.net/cache"), "azure https://acc.blob.core.windows.net cache")
        self.assertEqual(self.lib(where, TT_CACHE_STORAGE_URL="http://127.0.0.1:1/acc/cache", TT_CACHE_BACKEND="azure"), "azure http://127.0.0.1:1/acc cache")
        self.assertEqual(self.lib(where, TT_CACHE_STORAGE_URL="https://abc.r2.cloudflarestorage.com").split()[0], "none", "no bucket in the URL")

    def test_the_keys(self):
        key = dict(TT_CACHE_STORAGE_URL=self.URL, TT_CACHE_STORAGE_KEY_ID="AK", TT_CACHE_STORAGE_KEY_SECRET="SK\n")
        read = dict(TT_CACHE_STORAGE_READ_KEY_ID="RK", TT_CACHE_STORAGE_READ_KEY_SECRET="RS")
        show = 'tt_sas_readonly && echo ro; tt_sas_field ak; echo; tt_sas_field sk'
        self.assertEqual(self.lib(show, **key).split(), ["AK", "SK"])
        self.assertEqual(self.lib("tt_load_sas_ro; " + show, **key, **read).split(), ["ro", "RK", "RS"])
        self.assertEqual(self.lib(show, TT_CACHE_STORAGE_URL=self.URL, **read).split(), ["ro", "RK", "RS"], "a reader has only the read key")
        forged = {**key, "TT_CACHE_STORAGE_KEY_SECRET": "SK\nTT_CACHE_S3_ACCESS=ro"}
        self.assertNotIn("ro", self.lib(show, **forged).split(), "a value cannot say what the key may do")
        self.assertEqual(self.lib('echo "$TT_CACHE_SAS"', TT_CACHE_STORAGE_URL="https://acc.blob.core.windows.net/cache",
                                  TT_CACHE_STORAGE_KEY_SECRET="?sp=racwl&sig=x"), "sp=racwl&sig=x")

    def test_no_second_name_reaches_the_environment_or_a_trace(self):
        e = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
        r = run("bash", "-xc", f'. "{REPO}/tt-cache/storage-names.sh"; env', env={**e, "TT_CACHE_STORAGE_URL": self.URL, "TT_CACHE_STORAGE_KEY_ID": "AK",
                                                                                 "TT_CACHE_STORAGE_KEY_SECRET": "hush"})
        self.assertEqual(r.stdout.count("hush"), 1)
        self.assertNotIn("hush", r.stderr)


class R_OldNames(unittest.TestCase):
    """the command was `tt` and its settings TT_*: a CI that still sets those keeps its cache, and hears about it"""
    def lib(self, code, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
        r = run("bash", "-c", f'. "{REPO}/tt-cache/lib.sh"; {code}', env={**e, **env})
        return r.stdout.strip(), r.stderr

    def test_an_old_setting_counts_and_is_named_without_its_value(self):
        out, err = self.lib('echo "$TT_CACHE_ACTIVE_BACKEND $TT_CACHE_CONTAINER_NAME $TT_CACHE_OFF $TT_CACHE_BACKGROUND_SAVE_BUDGET"', TT_CACHE_BACKEND="s3",
                            TT_S3_BUCKET="old-bucket", TT_NO_CACHE="1", TT_SAVE_BUDGET="7", TT_AZURE_SAS="sig=hush")
        self.assertEqual(out, "s3 old-bucket 1 7")
        self.assertIn("TT_S3_BUCKET->TT_CACHE_S3_BUCKET", err)
        self.assertIn("TT_NO_CACHE->TT_CACHE_OFF", err)
        self.assertNotIn("hush", err)

    def test_the_new_name_wins_and_other_tools_variables_are_left_alone(self):
        out, err = self.lib('env | grep -c "^TT_CACHE_METAL_HOME="; echo "$TT_CACHE_S3_BUCKET"', TT_CACHE_BACKEND="s3", TT_S3_BUCKET="old-bucket",
                            TT_CACHE_S3_BUCKET="new-bucket", TT_METAL_HOME="/x")
        self.assertEqual(out.split(), ["0", "new-bucket"])
        self.assertNotIn("old setting names", err)

    def test_the_warning_comes_once_and_a_trace_shows_no_value(self):
        code = f'bash -c \'. "{REPO}/tt-cache/lib.sh"\''
        self.assertEqual(self.lib(code, TT_S3_BUCKET="b")[1].count("old setting names"), 1)
        e = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
        r = run("bash", "-xc", f'. "{REPO}/tt-cache/old-names.sh"', env={**e, "TT_AZURE_SAS": "sig=hush"})
        self.assertNotIn("hush", r.stderr)

    def test_a_key_file_written_with_the_old_name_is_still_read_only(self):
        out, _ = self.lib("tt_load_sas; tt_sas_readonly && echo ro", TT_CACHE_BACKEND="s3", TT_CACHE_S3_BUCKET="bucket",
                          TT_CACHE_S3_CREDENTIALS="AWS_ACCESS_KEY_ID=AK\nAWS_SECRET_ACCESS_KEY=SK\nTT_S3_ACCESS=ro")
        self.assertEqual(out, "ro")

    def test_a_wrapper_of_the_old_command_is_recognised_as_generated(self):
        for name, ours in (("@tt/js-gone", True), ("@tt-cache/js-gone", True), ("@acme/js-gone", False)):
            data = json.dumps({"name": name, "tt": {"lang": "js"}}).encode()
            self.assertEqual(gen.written_by_tt("pkgs/js-gone/package.json", data, {}), ours, name)


class F9_StaticUncachedNeedsNoRetry(unittest.TestCase):
    def test_a_refusal_of_a_statically_uncached_task_is_no_new_refusal(self):
        with tempfile.TemporaryDirectory() as td:
            g = Path(td)
            (g / "local/node_modules/state" / "refused").mkdir(parents=True)
            (g / "manifest.json").write_text(json.dumps({"projects": {
                "s": {"package": "@tt-cache/s", "uncached": {"build": "no packages.lock.json"}}, "c": {"package": "@tt-cache/c"},
                "r": {"package": "@tt-cache/r"}}}))
            (g / "local/node_modules/state" / "uncached.json").write_text(json.dumps({"@tt-cache/r#build": "tainted"}))
            for n in ("s.build", "c.build", "r.build"):
                (g / "local/node_modules/state" / "refused" / n).write_text("why")
            self.assertEqual(gen.new_refusals(g), ["c.build"])
        self.assertIn('gen.py" --root "$ROOT" new-refusals', BIN.read_text())


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class F5_OutOfTreeCompileItems(unittest.TestCase):
    def repo(self, include):
        return temp_repo(self, {"package.json": '{"name":"root","private":true}',
                                "App/App.csproj": NETLIB % ("", f'<ItemGroup><Compile Include="{include}" /></ItemGroup>'),
                                "App/packages.lock.json": EMPTY_LOCK, "App/A.cs": "class A{}", "Shared/S.cs": "class S{}"})

    def test_a_compile_item_outside_the_repository_is_statically_uncached(self):
        with tempfile.TemporaryDirectory() as out:
            Path(out, "O.cs").write_text("class O{}")
            r = self.repo(f"{out}/*.cs")
            man = json.loads(gen_into(self, r)["manifest.json"])
            self.assertIn("outside the repository", man["projects"]["dotnet-app"]["uncached"]["build"])


class G_ExtMembershipIgnoresIgnoredFiles(unittest.TestCase):
    def test_a_local_build_output_under_an_external_glob_does_not_change_the_graph(self):
        # A real CI case: .turboturbo generated next to an ignored local wwwroot/dist made every CI run re-derive the graph (52 s)
        r = temp_repo(self, {".gitignore": "dist/\n", "Shared/a.cs": "x"})
        h = gen.ext_membership(r, {"Shared": [".cs", ".json"]})
        write_tree(r, {"Shared/dist/x.json": "{}"})
        self.assertEqual(gen.ext_membership(r, {"Shared": [".cs", ".json"]}), h)
        write_tree(r, {"Shared/b.cs": "y"})                                  # a new untracked source still counts
        self.assertNotEqual(gen.ext_membership(r, {"Shared": [".cs", ".json"]}), h)


# ------------------------------------------------------------------------------------------ redesign: clean-CI write boundary
class D1_CleanCheckoutWriteBoundary(unittest.TestCase):
    def repo(self):
        r = temp_repo(self, {".gitignore": "dist/\nbin/\nnode_modules/\n", "src/a.cs": "x", ".turboturbo/manifest.json": json.dumps(
            {"projects": {"a": {"package": "@tt-cache/a", "tasks": ["build"], "outputs": {"build": ["src/bin/Release/net10.0/**"]}}}})})
        run("git", "rm", "-q", "--cached", ".turboturbo/manifest.json", cwd=r)
        write_tree(r, {"src/bin/Release/net10.0/a.dll": "out", "src/node_modules/x/i.js": "", ".turboturbo/local/node_modules/state/x": ""})
        return r

    def check(self, r, write):
        env = {k: v for k, v in os.environ.items() if k != "TT_CACHE_WRITE"}
        if write:
            env["TT_CACHE_WRITE"] = "1"
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check", env=env)
        return res, json.loads((r / ".turboturbo/local/node_modules/state/clean.json").read_text())

    def test_a_clean_tree_keeps_writes_on(self):
        res, cl = self.check(self.repo(), True)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual((cl["clean"], cl["writes"]), (True, True), "declared outputs, node_modules and .turboturbo are tt-cache's")

    def test_an_untracked_or_ignored_input_file_disables_ci_writes(self):
        for f in ("src/new.cs", "src/dist/gen.js"):                       # untracked / git-ignored
            with self.subTest(f=f):
                r = self.repo()
                write_tree(r, {f: "x"})
                res, cl = self.check(r, True)
                self.assertEqual(res.returncode, 10, res.stderr)
                self.assertEqual((cl["clean"], cl["writes"], cl["paths"]), (False, False, [f]))
                self.assertIn("cache WRITES DISABLED", res.stderr)
                self.assertIn(f, res.stderr)

    def test_locally_it_only_warns(self):
        r = self.repo()
        write_tree(r, {"src/dist/gen.js": "x"})
        res, cl = self.check(r, False)
        self.assertEqual(res.returncode, 0)
        self.assertIn("warning: the checkout is not clean", res.stderr)
        self.assertFalse(cl["writes"])

    def test_bin_tt_turns_writes_off_before_any_writer_starts_and_the_summary_says_so(self):
        src = BIN.read_text()
        i = src.index('gen.py" --root "$ROOT" clean-check')
        self.assertIn("10) export TT_CACHE_WRITE=0", src[i:i + 200])
        self.assertIn('[ "${TT_CACHE_WRITE:-0}" != 1 ]; then\n  sidecar_start', src[:i])
        self.assertLess(i, src.index('[ -n "$SIDECAR_PID" ] || sidecar_start'))
        self.assertIn("CACHE WRITES", (REPO / "tt-gen" / "summary.py").read_text())


class D2_GzipHeaderName(unittest.TestCase):
    def test_the_original_name_in_a_gzip_header_is_held_to_the_name_policy(self):
        import gzip
        sm = load_stage()
        sm.init(tempfile.gettempdir() + "/x/.turboturbo")
        def gz(name, data=b"opaque bytes"):
            b = io.BytesIO()
            with gzip.GzipFile(filename=name, mode="wb", fileobj=b) as g:
                g.write(data)
            return b.getvalue()
        self.assertIn("gzip header name", sm.leak("backup.gz", io.BytesIO(gz("server.key"))) or "")
        self.assertIn("gzip header name", sm.leak("blob.bin", io.BytesIO(gz("C:\\keys\\.env"))) or "", "sniffed, path stripped")
        self.assertIsNone(sm.leak("app.js.gz", io.BytesIO(gz("app.js", b"console.log(1)"))))


# ------------------------------------------------------------------------------------------ review round 6 (2026-12-10)
def load_summary():
    sp = importlib.util.spec_from_file_location("summary_mod", REPO / "tt-gen" / "summary.py")
    m = importlib.util.module_from_spec(sp)
    sp.loader.exec_module(m)
    return m


class R6_1_ManifestFromAnotherTt(unittest.TestCase):
    def test_a_manifest_from_another_tt_is_refused_before_the_graph_fast_path(self):
        # an upgraded tt-cache must not keep an old manifest's overrides (old appsettings.json exclusion, old unlocked="cache")
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}', "Svc/Svc.csproj": NETLIB % ("", ""),
                             "Svc/packages.lock.json": EMPTY_LOCK, "Svc/C.cs": "class C{}"})
        gen_into(self, r)
        mp = r / ".turboturbo/manifest.json"
        man = json.loads(mp.read_text())
        self.assertEqual(man["ttVersion"], gen.tt_version())
        self.assertEqual(gen.verify(r), 0)
        for old in ("0123456789abcdef", None):
            with self.subTest(old=old):
                m = dict(man)
                if old:
                    m["ttVersion"] = old
                else:
                    m.pop("ttVersion")
                mp.write_text(json.dumps(m))                       # graphSha unchanged: the fast path alone would accept it
                err = io.StringIO()
                with contextlib.redirect_stderr(err):
                    self.assertEqual(gen.verify(r), 1)
                self.assertIn("another tt-cache version", err.getvalue())
                res = gen_cli(r, "prerun")
                self.assertEqual(res.returncode, 2, res.stderr)


class R6_2_ChecksAfterTheWorkspaceInstall(unittest.TestCase):
    def test_secret_and_clean_checks_run_after_pnpm_install_and_before_cache_use(self):
        src = BIN.read_text()
        inst = src.index('pnpm install --frozen-lockfile >"$STATE/pnpm-install.log"')
        taint = src.index('gen.py" --root "$ROOT" taint || exit 2')
        clean = src.index('gen.py" --root "$ROOT" clean-check')
        for later in ('[ -n "$SIDECAR_PID" ] || sidecar_start', '  sidecar_collect\n  export TT_CACHE_DEADLINE', 'sccache.env.sh"', "--dry=json", "run_all \"$@\""):
            self.assertLess(max(taint, clean), src.index(later), later)
        self.assertLess(inst, taint)
        self.assertLess(inst, clean)
        self.assertNotIn("taint", src[:inst].split("# 1. turbo itself")[-1], "no secret check before the install")

    def test_a_postinstall_dotenv_disables_writes_and_uncaches(self):
        r = temp_repo(self, {".gitignore": ".env.production\n", "src/a.cs": "x", ".turboturbo/manifest.json": json.dumps(
            {"projects": {"a": {"package": "@tt-cache/a", "lang": "js", "dir": "src", "tasks": ["build"], "sharedInputs": [],
                                "outputs": {"build": []}}}}), ".turboturbo/turbo.json": json.dumps({"tasks": {"@tt-cache/a#build": {}}})})
        write_tree(r, {"src/.env.production": "API=1"})                  # what a postinstall script might drop
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check",
                  env=dict(os.environ, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 10, res.stderr)
        self.assertEqual(gen_cli(r, "taint").returncode, 0)
        self.assertIn("@tt-cache/a#build", json.loads((r / ".turboturbo/local/node_modules/state/uncached.json").read_text()))


class R6_3_NestedRootCleanCheck(unittest.TestCase):
    def test_paths_are_relative_to_the_tt_root(self):
        top = temp_repo(self, {".gitignore": "dist/\n", "app/src/a.js": "x", "app/.turboturbo/manifest.json": json.dumps(
            {"projects": {"a": {"package": "@tt-cache/a", "tasks": ["build"], "outputs": {"build": ["dist/**"]}}}})})
        r = top / "app"
        write_tree(r, {"dist/output.js": "out"})
        self.assertEqual(gen.unclean_paths(r, ["dist/**"]), [])
        write_tree(r, {"src/new.js": "x"})
        self.assertEqual(gen.unclean_paths(r, ["dist/**"]), ["src/new.js"])


class R6_4_SecondRunKeepsWrites(unittest.TestCase):
    def test_restore_intermediates_of_tts_own_restore_do_not_make_the_tree_unclean(self):
        r = temp_repo(self, {".gitignore": "obj/\nbin/\n", "Svc/C.cs": "x", ".turboturbo/manifest.json": json.dumps(
            {"projects": {"svc": {"package": "@tt-cache/svc", "lang": "dotnet", "dir": "Svc", "tasks": ["build"],
                                  "outputs": {"build": ["Svc/bin/Release/**"]}}}})})
        write_tree(r, {f"Svc/obj/{n}": "{}" for n in ("project.assets.json", "project.nuget.cache", "Svc.csproj.nuget.dgspec.json",
                                                     "Svc.csproj.nuget.g.props", "Svc.csproj.nuget.g.targets")})
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check",
                  env=dict(os.environ, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 0, res.stderr)
        write_tree(r, {"Svc/obj/Release/Other.cs": "x"})                # anything else in obj/ still counts
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check",
                  env=dict(os.environ, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 10, res.stderr)
        self.assertIn("Svc/obj/Release/Other.cs", res.stderr)


class R6_5_EffectiveCacheMode(unittest.TestCase):
    def line(self, mode, **cl):
        with tempfile.TemporaryDirectory() as td:
            g = Path(td)
            (g / "local/node_modules/state").mkdir(parents=True)
            if mode is not None:
                (g / "local/node_modules/state" / "cache-mode").write_text(mode + "\n")
            return load_summary().cache_mode_line(g, cl)

    def test_the_summary_reports_what_the_run_really_did(self):
        self.assertIn("CACHE WRITES off, remote reads off (TT_CACHE_OFF=1", self.line("off", wanted=True, clean=True, writes=True))
        self.assertIn("CACHE WRITES enabled, remote reads on", self.line("remote:rw,local:rw", wanted=True, clean=True))
        self.assertIn("DISABLED (checkout not clean), remote reads on", self.line("remote:r,local:rw", wanted=True, clean=False))
        self.assertIn("not a writer", self.line("remote:r,local:rw", wanted=True, clean=True))
        self.assertIn("remote reads OFF", self.line("local:rw", wanted=True, clean=False))
        self.assertIn('> "$STATE/cache-mode"', BIN.read_text())


class R7_ReviewShouldFixes(unittest.TestCase):
    def test_a_mid_run_breaker_trip_does_not_rewrite_the_mode_the_run_started_with(self):
        with tempfile.TemporaryDirectory() as td:
            g = Path(td); (g / "local/node_modules/state").mkdir(parents=True)
            (g / "local/node_modules/state" / "cache-mode-start").write_text("remote:rw,local:rw\n")
            (g / "local/node_modules/state" / "cache-mode").write_text("local:rw\n")
            line = load_summary().cache_mode_line(g, {"wanted": True, "clean": True})
        self.assertIn("CACHE WRITES enabled, remote reads on", line)
        self.assertIn("remote dropped MID-RUN", line)
        self.assertIn('> "$STATE/cache-mode-start"', BIN.read_text())

    def test_a_repo_local_pnpm_store_is_exempt_but_other_ignored_files_are_not(self):
        r = temp_repo(self, {".gitignore": ".pnpm-store/\nscratch/\n", "pnpm-workspace.yaml": "packages: ['web']\nstoreDir: .pnpm-store\n",
                             "web/package.json": '{"name":"web"}', ".turboturbo/manifest.json": json.dumps(
            {"projects": {"web": {"package": "@tt-cache/web", "lang": "js", "dir": "web", "tasks": ["build"],
                                  "outputs": {"build": ["web/dist/**"]}}}})})
        store = run("pnpm", "store", "path", cwd=r).stdout.strip()
        self.assertTrue(store.startswith(str(r)), store)
        write_tree(r, {str(Path(store).relative_to(r) / "files/00/abc"): "x"})
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check",
                  env=dict(os.environ, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 0, res.stderr)
        write_tree(r, {"scratch/note.txt": "x"})
        res = run(sys.executable, "-I", str(REPO / "tt-gen" / "gen.py"), "--root", str(r), "clean-check",
                  env=dict(os.environ, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 10, res.stderr)
        self.assertIn("scratch/note.txt", res.stderr)


class R6_6_KeyFileAllowlist(unittest.TestCase):
    def test_exactly_pem_key_pfx_p12(self):
        self.assertEqual(gen.KEY_MATERIAL_EXTS, (".pem", ".key", ".pfx", ".p12"))
        self.assertFalse(gen.is_key_file("a/server.crt"))


class R6_7_FinalizeSignature(unittest.TestCase):
    def test_finalize_takes_only_the_projects(self):
        import inspect
        self.assertEqual(list(inspect.signature(gen.finalize).parameters), ["projects"])


class R6_8_ExactDotnetSdkInTheKey(unittest.TestCase):
    def test_the_full_sdk_version_is_fingerprinted(self):
        gen._probe_memo.clear()
        with mock.patch.object(gen, "sh", side_effect=lambda cmd, **k: "10.0.405\n" if cmd[:2] == ["dotnet", "--version"] else ""):
            self.assertEqual(gen.probe("dotnet", Path("."))["dotnet-sdk"], "10.0.405")
        gen._probe_memo.clear()


# ------------------------------------------------------------------------------------------------ Phase 4 (rollout) regressions
def _cargo_ws(r: Path, members: dict, root_extra: str = ""):
    """a cargo workspace in r: members = {dir: Cargo.toml body after [package]}; every crate gets src/lib.rs"""
    (r / "Cargo.toml").write_text('[workspace]\nresolver = "2"\nmembers = [%s]\n%s' % (", ".join(f'"{d}"' for d in members), root_extra))
    for d, body in members.items():
        (r / d / "src").mkdir(parents=True, exist_ok=True)
        (r / d / "src" / "lib.rs").write_text("")
        (r / d / "Cargo.toml").write_text(f'[package]\nname = "{Path(d).name}"\nversion = "0.1.0"\nedition = "2021"\n{body}')
    (r / "Cargo.lock").write_text("version = 4\n")
    run("git", "init", "-q", cwd=r)
    run("git", "add", "-A", cwd=r)


@unittest.skipUnless(shutil.which("cargo"), "needs cargo")
class P4_1_RustPathCratesAreInputs(unittest.TestCase):
    """A local `[patch.crates-io]` override: the vendored crate's sources were in no
    key, so editing it left every cached binary in place"""

    def setUp(self):
        self.td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(self.td.cleanup)
        self.r = Path(self.td.name).resolve()

    def by(self):
        return {p.dir: p for p in gen.discover_rust(gen.Ctx(self.r))}

    def test_patch_and_non_member_path_deps_are_hashed_transitively(self):
        (self.r / "vendor" / "inner" / "src").mkdir(parents=True)
        (self.r / "vendor" / "inner" / "Cargo.toml").write_text('[package]\nname="inner"\nversion="0.1.0"\nedition="2021"\n')
        (self.r / "vendor" / "inner" / "src" / "lib.rs").write_text("")
        (self.r / "vendor" / "patched" / "src").mkdir(parents=True)
        (self.r / "vendor" / "patched" / "Cargo.toml").write_text(
            '[package]\nname="patched"\nversion="0.1.0"\nedition="2021"\n[dependencies]\ninner={path="../inner"}\n')
        (self.r / "vendor" / "patched" / "src" / "lib.rs").write_text("")
        (self.r / "local" / "src").mkdir(parents=True)
        (self.r / "local" / "Cargo.toml").write_text('[package]\nname="local"\nversion="0.1.0"\nedition="2021"\n')
        (self.r / "local" / "src" / "lib.rs").write_text("")
        _cargo_ws(self.r, {"crates/a": '[dependencies]\nlocal = { path = "../../local" }\n', "crates/b": ""},
                  'exclude = ["local", "vendor"]\n[patch.crates-io]\npatched = { path = "vendor/patched" }\n')
        ps = self.by()
        for d in ("crates/a", "crates/b"):
            self.assertIn("vendor/patched/**", ps[d].shared_inputs, d)       # a patch reaches every member
            self.assertIn("vendor/inner/**", ps[d].shared_inputs, d)         # and the patched crate's own path deps
            self.assertIn("local/**", ps[d].shared_inputs, d)
            self.assertIsNone(ps[d].tasks["build"]["uncached"])
        # and they become turbo inputs
        self.assertTrue(any("vendor/patched" in x for x in gen.shared_ref("vendor/patched/**", gen.Ctx(self.r))))

    def test_path_crate_that_leads_back_to_a_member_is_uncached(self):
        """re-review: x -> v (excluded path crate) -> h (member): h/Cargo.toml switches features on in x's build, outside x's key"""
        for d, body in (("v", '[dependencies]\nh = { path = "../h" }\n'),):
            (self.r / d / "src").mkdir(parents=True)
            (self.r / d / "Cargo.toml").write_text(f'[package]\nname="{d}"\nversion="0.1.0"\nedition="2021"\n{body}')
            (self.r / d / "src" / "lib.rs").write_text("")
        _cargo_ws(self.r, {"x": '[dependencies]\nv = { path = "../v" }\n', "h": ""}, 'exclude = ["v"]\n')
        self.assertIn("depends on the member h", self.by()["x"].tasks["build"]["uncached"] or "")

    def test_tracked_files_in_dirs_named_target_are_inputs(self):
        """re-review: a tracked x/src/target/data.txt or x/target/data.txt embedded with include_str! changed no key"""
        _cargo_ws(self.r, {"x": "", "y": ""})
        write_tree(self.r, {"x/src/target/d.txt": "1", "y/target/d.txt": "1"})
        run("git", "add", "-Af", cwd=self.r)
        ctx = gen.Ctx(self.r)
        for p in gen.discover_rust(ctx):
            neg = [gen.glob_re(i[1:]) for i in gen.dir_inputs(p, [], ctx) if i.startswith("!")]
            hashed = lambda f: not any(n.fullmatch(f"{gen.ref(p.dir)}/{f}") for n in neg)
            self.assertTrue(hashed("src/target/d.txt"), p.dir)
            self.assertEqual(hashed("target/d.txt"), p.dir == "y")       # x's untracked target/ is cargo's own output

    def test_the_first_tracked_file_under_target_makes_the_graph_stale(self):
        """re-review: the exclusion depends on what git tracks, so `tt-cache gen --check` / `tt-cache run` must notice a change of that"""
        _cargo_ws(self.r, {"x": "", "bin/y": ""})                            # bin/: a directory the graph walk prunes
        for d in ("x", "bin/y"):
            before = gen.graph_files(self.r)
            write_tree(self.r, {f"{d}/target/d.txt": "1"})
            self.assertEqual(gen.graph_files(self.r), before)                # cargo's own output: no change
            run("git", "add", "-Af", cwd=self.r)
            self.assertEqual(gen.graph_files(self.r), {**before, f"{d}/target": "tracked"})

    def test_path_crate_outside_the_repo_is_uncached(self):
        out = tempfile.TemporaryDirectory(prefix="tt-p4-out-")
        self.addCleanup(out.cleanup)
        o = Path(out.name)
        (o / "src").mkdir()
        (o / "Cargo.toml").write_text('[package]\nname="outside"\nversion="0.1.0"\nedition="2021"\n')
        (o / "src" / "lib.rs").write_text("")
        _cargo_ws(self.r, {"crates/a": f'[dependencies]\noutside = {{ path = "{o}" }}\n'})
        why = self.by()["crates/a"].tasks["build"]["uncached"]
        self.assertIn("outside the repository", why or "")

    def test_cargo_config_path_override_is_uncached(self):
        _cargo_ws(self.r, {"crates/a": ""})
        (self.r / ".cargo").mkdir()
        (self.r / ".cargo" / "config.toml").write_text('paths = ["../somewhere"]\n')
        why = self.by()["crates/a"].tasks["test"]["uncached"]
        self.assertIn("overrides crates by path", why or "")


@unittest.skipUnless(shutil.which("cargo"), "needs cargo")
class P4_2_RustDevDependencyIsNoPackageEdge(unittest.TestCase):
    """A crate dev-depends on a crate that depends on it, forming a package cycle Turbo refuses"""

    def test_dev_dep_orders_the_test_only(self):
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        _cargo_ws(r, {"ado": '[dev-dependencies]\nfake = { path = "../fake" }\n', "fake": '[dependencies]\nado = { path = "../ado" }\n'})
        ps = {p.dir: p for p in gen.discover_rust(gen.Ctx(r))}
        ado, fake = ps["ado"], ps["fake"]
        self.assertEqual(ado.deps, set())                         # no package edge: no cycle
        self.assertEqual(fake.deps, {ado.key})
        self.assertEqual(ado.task_links.get("test"), [(fake.key, "build")])
        self.assertNotIn("build", ado.task_links)
        gen.finalize(list(ps.values()))
        self.assertEqual(ado.tasks["test"]["restores"], [])      # cargo builds the dev-dep from source: nothing is placed


@unittest.skipUnless(shutil.which("cargo"), "needs cargo")
class P4_3_RustRequiredFeatures(unittest.TestCase):
    """`[[bin]] required-features = ["server"]` - a plain `cargo build -p` never builds it.  Predicting the binaries from the
    manifest stored a wrong set (a bin gated on `default` or `helper/extra` was built but missing from the cache entry); now the list
    comes from cargo itself, so the crate is cacheable and the entry holds exactly what the build produced"""

    def ws(self, x, extra=None, resolver="2"):
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        _cargo_ws(r, {"x": x, **(extra or {})})
        (r / "Cargo.toml").write_text((r / "Cargo.toml").read_text().replace('resolver = "2"\n', f'resolver = "{resolver}"\n' if resolver else ""))
        for b in ("gated", "bydefault", "bydep", "plain"):
            (r / "x" / "src" / f"{b}.rs").write_text("fn main(){ let unused = 1; }\n")
        run("cargo", "generate-lockfile", "--offline", cwd=r)
        self.assertEqual(gen_cli(r).returncode, 0)
        fp = r / ".turboturbo/state/fp"
        fp.mkdir(parents=True, exist_ok=True)
        (fp / "rust-x.json").write_text("{}")
        return r

    def build(self, r, task="build"):
        env = {k: v for k, v in os.environ.items() if k not in ("RUSTC_WRAPPER", "CARGO_TARGET_DIR")}
        return run(sys.executable, "-I", str(REPO / "tt-gen" / "stage.py"), "--gen", str(r / ".turboturbo"), "run", "rust-x", task,
                   cwd=r, env=dict(env, TT_CACHE_HOME=str(REPO)))

    def stored(self, r):
        return sorted(json.loads((r / ".turboturbo/pkgs/rust-x/out/build/MANIFEST").read_text())["files"])

    BINS = "".join(f'[[bin]]\nname = "{n}"\npath = "src/{n}.rs"\n{q}' for n, q in
                   (("gated", 'required-features = ["server"]\n'), ("bydefault", 'required-features = ["default"]\n'),
                    ("bydep", 'required-features = ["helper/extra"]\n'), ("plain", "")))

    def test_the_entry_holds_exactly_what_cargo_produced_and_no_stale_binary(self):
        r = self.ws('[dependencies]\nhelper = { path = "../helper", features = ["extra"] }\n[features]\ndefault = []\nserver = []\n' + self.BINS,
                    {"helper": "[features]\nextra = []\n"})
        self.assertNotIn("build", json.loads((r / ".turboturbo/manifest.json").read_text())["projects"]["rust-x"]["uncached"])
        # a leftover of another build in the shared target dir
        shared = next(iter({t["shared"]["build"] for t in [json.loads((r / ".turboturbo/pkgs/rust-x/package.json").read_text())["tt"]]}))
        old = r / ".turboturbo/local/node_modules/shared" / shared / "debug" / "gated"
        old.parent.mkdir(parents=True)
        old.write_text("STALE")
        old.chmod(0o755)
        want = ["target/debug/bydefault", "target/debug/bydep", "target/debug/plain"]
        for what in ("fresh build", "nothing to rebuild"):       # cargo reports up-to-date binaries too
            res = self.build(r)
            self.assertEqual(res.returncode, 0, (what, res.stdout + res.stderr))
            self.assertEqual(self.stored(r), want, what)
            self.assertIn("unused variable", res.stdout, what)   # cargo's own diagnostics are in the log, not JSON
            self.assertNotIn('"reason"', res.stdout)
            self.assertIn("not built, required-features: gated", res.stdout)
        # a restored entry without the optional binary is valid; one without a binary that is always built is not
        st = self.mod(r)
        self.assertEqual(sorted(st.load_artifact("rust-x", "build")), want)
        mf = r / ".turboturbo/pkgs/rust-x/out/build/MANIFEST"
        m = json.loads(mf.read_text())
        del m["files"]["target/debug/plain"]
        mf.write_text(json.dumps(m))
        with self.assertRaises(st.Invalid):
            st.load_artifact("rust-x", "build")

    def mod(self, r):
        sp = importlib.util.spec_from_file_location("stage_p4_3", REPO / "tt-gen" / "stage.py")
        st = importlib.util.module_from_spec(sp)
        sp.loader.exec_module(st)
        st.init(str(r / ".turboturbo"))
        return st

    def test_only_gated_bins_none_built_is_an_empty_valid_entry(self):
        """A plain build skips a binary gated on an inactive feature"""
        r = self.ws('[features]\nserver = []\n[[bin]]\nname = "gated"\npath = "src/gated.rs"\nrequired-features = ["server"]\n'
                    '[[test]]\nname = "box"\npath = "src/plain.rs"\nrequired-features = ["server"]\n')
        tasks = json.loads((r / ".turboturbo/turbo.json").read_text())["tasks"]
        self.assertTrue(tasks["@tt-cache/rust-x#build"].get("cache", True))
        res = self.build(r)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.stored(r), [])
        self.assertEqual(self.mod(r).load_artifact("rust-x", "build"), {})

    def test_cargos_exit_code_and_errors_survive(self):
        r = self.ws("[features]\nserver = []\n" + self.BINS.split("[[bin]]\nname = \"bydefault")[0])
        (r / "x/src/lib.rs").write_text("pub fn f() -> u8 { \"no\" }\n")
        res = self.build(r)
        self.assertEqual(res.returncode, 101, res.stdout + res.stderr)
        self.assertIn("mismatched types", res.stdout)
        self.assertFalse((r / ".turboturbo/pkgs/rust-x/out/build").exists())

    def test_resolver_1_dev_dependency_also_without_gated_bins(self):
        """re-review: an ordinary bin printing cfg!(feature = "server") changed with y/Cargo.toml and kept its key"""
        x = '[features]\nserver = []\n[dev-dependencies]\ny = { path = "../y" }\n[[bin]]\nname = "plain"\npath = "src/plain.rs"\n'
        r = self.ws(x, {"y": '[dependencies]\nx = { path = "../x" }\n'}, "1")
        pr = self.man(r)
        self.assertIn("resolver 1", pr["rust-x"]["uncached"]["build"])
        r = self.ws('[[bin]]\nname = "plain"\npath = "src/plain.rs"\n', None, "1")      # nothing outside the key: stays cacheable
        self.assertNotIn("build", self.man(r)["rust-x"]["uncached"])

    def man(self, r):
        return json.loads((r / ".turboturbo/manifest.json").read_text())["projects"]

    def test_same_bin_name_in_another_crate_builds_uncached(self):
        """re-review: `tt-cache gen` refused the workspace (ambiguous output ownership) for a gated bin that is normally not even built"""
        r = self.ws('[features]\nserver = []\n[[bin]]\nname = "plain"\npath = "src/gated.rs"\nrequired-features = ["server"]\n',
                    {"y": '[[bin]]\nname = "plain"\npath = "src/lib.rs"\n'})
        self.assertIn("another crate", self.man(r)["rust-x"]["uncached"]["build"])
        self.assertNotIn("build", self.man(r)["rust-y"]["uncached"])
        res = self.build(r)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

    def test_configured_target_triple(self):
        """re-review: cargo reports target/<triple>/debug/x: the capture failed a build that cargo had finished"""
        host = re.search(r"host: (\S+)", run("rustc", "-vV").stdout).group(1)
        r = self.ws("[features]\ndefault = []\nserver = []\n" + self.BINS.replace('"helper/extra"', '"default"'))
        only_plain = self.ws('[[bin]]\nname = "plain"\npath = "src/plain.rs"\n')
        for ws, triple in ((r, host), (r, "host-tuple"), (only_plain, host), (only_plain, "host-tuple")):
            with self.subTest(triple=triple), mock.patch.dict(os.environ, CARGO_BUILD_TARGET=triple):   # it is in the key: cacheable
                res = self.build(ws)
                self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
                self.assertIn("target/debug/plain", self.stored(ws))
        (r / ".cargo").mkdir()
        (r / ".cargo/config.toml").write_text(f'[build]\ntarget = "{host}"\n')
        self.assertEqual(gen_cli(r).returncode, 0)
        self.assertIn("build.target", self.man(r)["rust-x"]["uncached"]["build"])
        res = self.build(r)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

    def test_a_proc_macro_printing_braces_does_not_break_the_capture(self):
        r = self.ws("[dependencies]\nm = { path = \"../m\" }\n[features]\ndefault = []\n"
                    '[[bin]]\nname = "bydefault"\npath = "src/bydefault.rs"\nrequired-features = ["default"]\n',
                    {"m": "[lib]\nproc-macro = true\n"})
        (r / "m/src/lib.rs").write_text('#[proc_macro]\npub fn say(_: proc_macro::TokenStream) -> proc_macro::TokenStream '
                                        '{ println!("{{building}}\\n{{}}\\n{{\\"reason\\":\\"compiler-artifact\\",\\"executable\\":\\"tool\\"}}"); Default::default() }\n')
        (r / "x/src/bydefault.rs").write_text("m::say!();\nfn main(){}\n")
        res = self.build(r)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertEqual(self.stored(r), ["target/debug/bydefault"])

    def test_resolver_1_stays_uncached(self):
        """resolver 1 unifies dev-dependency features into a plain build: y/Cargo.toml, in no input of x's build, decides whether `gated`
        exists (checked here with cargo itself), so one key could stand for two sets of binaries"""
        gated = '[[bin]]\nname = "gated"\npath = "src/gated.rs"\nrequired-features = ["server"]\n'
        x = '[features]\nserver = []\n[dev-dependencies]\ny = { path = "../y" }\n' + gated
        for res_, y_feat, built in (("1", ', features = ["server"]', True), ("1", "", False), ("2", ', features = ["server"]', False)):
            with self.subTest(resolver=res_, y=y_feat):
                r = self.ws(x, {"y": f'[dependencies]\nx = {{ path = "../x"{y_feat} }}\n'}, res_)
                run("cargo", "build", "--offline", "-q", "-p", "x", cwd=r)
                self.assertEqual((r / "target/debug/gated").exists(), built)
                unc = json.loads((r / ".turboturbo/manifest.json").read_text())["projects"]["rust-x"]["uncached"]
                (self.assertIn("resolver 1", unc.get("build", "")) if res_ == "1" else self.assertNotIn("build", unc))
        r = self.ws(x, {"y": '[dependencies]\nx = { path = "../x" }\n'}, None)      # a virtual workspace without `resolver` = 1
        self.assertIn("resolver 1", json.loads((r / ".turboturbo/manifest.json").read_text())["projects"]["rust-x"]["uncached"]["build"])


class P4_6_SccacheStatsInTheSummary(unittest.TestCase):
    """Include the sccache hit rate in the summary"""
    STATS = {"stats": {"compile_requests": 150, "requests_not_cacheable": 40, "cache_errors": {"counts": {"Rust": 2}},
                       "cache_hits": {"counts": {"Rust": 90, "C/C++": 10}}, "cache_misses": {"counts": {"Rust": 10}}, "cache_timeouts": 3,
                       "cache_read_errors": 1, "cache_write_errors": 0, "cache_writes": 10, "cache_write_duration": {"secs": 2, "nanos": 0},
                       "cache_read_hit_duration": {"secs": 15, "nanos": 0},
                       "not_cached": {"crate-type": 30, "-": 4, "missing input": 3, "a": 2, "b": 1}},
             "cache_location": "azblob, name: cache, prefix: /sccache/ ?sv=1&sig=SECRET"}

    def repo(self, stats, status="MISS", lang="rust"):
        r = temp_repo(self, {".turboturbo/.turbo/runs/1.json": json.dumps(
            {"tasks": [{"taskId": "@tt-cache/rust-a#build", "cache": {"status": status}, "execution": {"exitCode": 0}}]}),
            ".turboturbo/manifest.json": json.dumps({"projects": {"rust-a": {"lang": lang}}})})
        if stats is not None:
            write_tree(r, {".turboturbo/local/node_modules/state/sccache-stats.json": stats if isinstance(stats, str) else json.dumps(stats)})
        return run("bash", str(REPO / "bin/tt-cache"), "summary", cwd=r)

    def test_lines(self):
        out = self.repo(self.STATS).stdout
        self.assertIn("sccache (azblob, name: cache, prefix: /sccache/): Rust 90 hit / 10 miss (90% hit rate); C/C++ 10 hit / 0 miss", out)
        self.assertIn("not cacheable: 40 calls (crate-type 30, reads stdin 4, missing input 3, a 2, ...)", out)
        self.assertIn("errors 2, read errors 1, write errors 0, timeouts 3, avg read 150ms, avg write 200ms", out)
        self.assertNotIn("SECRET", out)

    @unittest.skipUnless(shutil.which("cargo"), "needs cargo")
    def test_tt_run_records_this_runs_stats_and_never_an_earlier_runs(self):
        """the real bin/tt-cache with a stand-in turbo and sccache: a good answer, then a hanging one over the previous run's file"""
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve() / "repo"
        tools = r.parent / "tools"
        r.mkdir()
        _cargo_ws(r, {"a": ""})
        run("cargo", "generate-lockfile", "--offline", cwd=r)
        self.assertEqual(gen_cli(r).returncode, 0)
        run_json = json.dumps({"tasks": [{"taskId": "@tt-cache/rust-a#build", "cache": {"status": "MISS"}, "execution": {"exitCode": 7}}]})
        turbo = r / ".turboturbo/node_modules/turbo/bin/turbo"
        write_tree(r, {".turboturbo/node_modules/turbo/bin/turbo": f"#!/bin/sh\nmkdir -p .turbo/runs; echo '{run_json}' > .turbo/runs/1.json; exit 7\n"})
        write_tree(r.parent, {"tools/stats.json": json.dumps(self.STATS), "tools/sccache":
                   '#!/bin/sh\ncase "$*" in --version) echo "sccache 0.21.0";; *json*) [ -z "$SC_HANG" ] || exec sleep 60; '
                   'cat "$(dirname "$0")/stats.json";; esac\n'})
        for f in (turbo, tools / "sccache"):
            f.chmod(0o755)
        no = str(r.parent / "no.sas")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "SCCACHE_", "TURBO_")) and k != "RUSTC_WRAPPER"}
        env.update(TT_CACHE_TOOLS_DIR=str(tools), TT_CACHE_AZURE_SAS_FILE=no, TT_CACHE_DEV_SAS_FILE=no, TT_CACHE_SAS_RO_FILE=no)
        res = run("bash", str(BIN), "run", "build", cwd=r, env=env)
        self.assertEqual(res.returncode, 7, res.stderr)
        self.assertIn("Rust 90 hit / 10 miss", res.stdout, res.stderr)
        self.assertIn("Rust 90 hit / 10 miss", run("bash", str(BIN), "summary", cwd=r).stdout)      # a later CI step
        t0 = time.time()
        res = run("bash", str(BIN), "run", "build", cwd=r, env=dict(env, SC_HANG="1"))
        self.assertLess(time.time() - t0, 40)
        self.assertEqual(res.returncode, 7, res.stderr)
        self.assertNotIn("Rust 90", res.stdout)
        self.assertNotIn("Rust 90", run("bash", str(BIN), "summary", cwd=r).stdout)

    def test_nothing_without_sccache_or_a_rust_task_and_never_a_failure(self):
        idle = {"stats": {"compile_requests": 0}, "cache_location": "x"}
        for a in ((None,), (self.STATS, "HIT"), (self.STATS, "MISS", "js"), (idle,), ("{broken",), ("[]",), ({"stats": []},)):
            res = self.repo(*a)
            self.assertNotIn("sccache", res.stdout, a)
            self.assertEqual(res.returncode, 0, a)
            self.assertIn("TOTAL", res.stdout)


@unittest.skipUnless(shutil.which("cargo"), "needs cargo")
class P4_5_RustPathCrateTrackedDirsAreInputs(unittest.TestCase):
    """review: a tracked vendor/ui-assets/dist/index.html embedded with include_str! was excluded (dist/, bin/ ...): changing it kept
    the key and restored a stale binary.  Every tracked file under a Rust path crate is an input; only target/ is left out"""

    def test_dist_and_bin_of_a_path_crate_are_hashed(self):
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        ui = r / "vendor" / "ui-assets"
        (ui / "src").mkdir(parents=True)
        (ui / "dist").mkdir()
        (ui / "bin").mkdir()
        (ui / "Cargo.toml").write_text('[package]\nname="ui-assets"\nversion="0.1.0"\nedition="2021"\n')
        (ui / "src" / "lib.rs").write_text('pub const H: &str = include_str!("../dist/index.html");\n')
        (ui / "dist" / "index.html").write_text("<p>v1</p>\n")
        (ui / "bin" / "data.txt").write_text("x\n")
        _cargo_ws(r, {"app": '[dependencies]\nui-assets = { path = "../vendor/ui-assets" }\n'}, 'exclude = ["vendor"]\n')
        p = [q for q in gen.discover_rust(gen.Ctx(r)) if q.dir == "app"][0]
        self.assertIn("vendor/ui-assets/**", p.shared_inputs)
        inp = gen.shared_ref("vendor/ui-assets/**", gen.Ctx(r), "rust")
        for d in ("dist", "bin"):
            self.assertFalse(any(x.startswith("!") and f"/{d}/" in x for x in inp), (d, inp))
        self.assertTrue(any(x.startswith("!") and "/target/" in x for x in inp))
        # other languages' shared trees keep their build-product excludes
        self.assertTrue(any("/dist/" in x for x in gen.shared_ref("vendor/ui-assets/**", gen.Ctx(r))))

    def test_only_the_crate_roots_target_is_excluded_not_a_nested_source_dir_named_target(self):
        """re-review: `!**/target/**` dropped a tracked ui/src/target/mod.rs, so editing it kept the key"""
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        inp = gen.shared_ref("ui/**", gen.Ctx(r), "rust")
        neg = [x[1:] for x in inp if x.startswith("!")]
        self.assertTrue(any(x.endswith("ui/target/**") and "**/target" not in x for x in neg), neg)
        self.assertFalse(any("**/target/**" in x for x in neg), neg)
        rx = [gen.glob_re(x) for x in neg]
        base = next(x for x in inp if not x.startswith("!"))[:-3]          # the tree root as Turbo sees it
        self.assertFalse(any(r_.fullmatch(f"{base}/src/target/mod.rs") for r_ in rx))
        self.assertTrue(any(r_.fullmatch(f"{base}/target/debug/ui") for r_ in rx))

    def test_manifest_inputs_of_the_member_include_the_dist(self):
        """end to end through the generated turbo.json: the member's build inputs do not negate the path crate's dist/"""
        td = tempfile.TemporaryDirectory(prefix="tt-p4-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        ui = r / "ui"
        (ui / "src").mkdir(parents=True)
        (ui / "dist").mkdir()
        (ui / "Cargo.toml").write_text('[package]\nname="ui"\nversion="0.1.0"\nedition="2021"\n')
        (ui / "src" / "lib.rs").write_text("")
        (ui / "dist" / "index.html").write_text("v1\n")
        _cargo_ws(r, {"app": '[dependencies]\nui = { path = "../ui" }\n'}, 'exclude = ["ui"]\n')
        res = gen_cli(r)
        self.assertEqual(res.returncode, 0, res.stderr)
        tasks = json.loads((r / ".turboturbo/turbo.json").read_text())["tasks"]
        inputs = next(v["inputs"] for k, v in tasks.items() if k.endswith("rust-app#build"))
        self.assertIn("$TURBO_ROOT$/../ui/**", inputs)
        self.assertFalse([x for x in inputs if x.startswith("!$TURBO_ROOT$/../ui/") and "dist" in x], inputs)


# ------------------------------------------------------------------------------------------- phase 5: .NET per-project compile cache
def load_dncache():
    spec = importlib.util.spec_from_file_location("dncache", REPO / "tt-gen" / "dncache.py")
    m = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(m)
    return m


def installed_sdks() -> list[Path]:
    """the SDKs on PATH and those mise installed (the e2e uses SDK 9, 10 and 11 through mise), each once"""
    out = run("dotnet", "--list-sdks").stdout if shutil.which("dotnet") else ""
    found = [Path(m.group(2)) / m.group(1) for m in re.finditer(r"^(\S+) \[(.+)\]$", out, re.M)]
    found += sorted(Path(os.environ.get("MISE_DATA_DIR") or Path.home() / ".local/share/mise").glob("installs/dotnet/*/sdk/*"))
    seen, res = set(), []
    for d in found:
        r = d.resolve()
        if r not in seen and (d / "Roslyn").is_dir():
            seen.add(r)
            res.append(d)
    return res


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class P5_CompileCacheGen(P3_DotnetOverridesAndSolution):
    """tt-cache gen wires the per-project compile cache into the solution build only, as an environment property, never into the key"""

    def steps(self, toml_text):
        files = gen_into(self, self.repo(toml_text))
        sln = json.loads(files["pkgs/dotnet-sln-all/package.json"])["tt"]
        return sln["steps"]["build"], sln["native"]["build"] if isinstance(sln.get("native"), dict) else None

    def test_the_solution_build_runs_prepare_then_dotnet_build_with_the_hook(self):
        steps, _ = self.steps('[dotnet]\nsolution = "All.sln"\n')
        i = next(i for i, s in enumerate(steps) if "dncache.py" in s)
        self.assertIn('prepare --gen "$R/.turboturbo" --work "$W"', steps[i])
        self.assertIn("|| DNC=; }", steps[i], "prepare can never fail the build")
        self.assertIn('export CustomBeforeMicrosoftCommonTargets="${DNC%.targets}.before.targets" '
                      'AfterMicrosoftNETSdkTargets="$DNC${AfterMicrosoftNETSdkTargets:+;', steps[i + 1])
        self.assertIn("{ dotnet build ", steps[i + 2])
        self.assertIn("locks save", steps[i + 2].split("dotnet build")[0], "the build restores: the lockfile guard wraps it")
        self.assertFalse([s for s in steps if "dotnet restore" in s], "one dotnet process restores and builds")

    def test_an_inherited_hook_is_kept_with_and_without_the_cache(self):
        """reviewer (7ac428c): with no hook from prepare the step assigned AfterMicrosoftNETSdkTargets="" and so dropped a hook the
        CI environment exports; with a hook it replaced it.  The generated step runs in sh with a stub prepare and a stub dotnet"""
        steps, _ = self.steps('[dotnet]\nsolution = "All.sln"\n')
        td = Path(tempfile.mkdtemp(prefix="tt-p5h-"))
        self.addCleanup(shutil.rmtree, td, True)
        (td / "tt-gen").mkdir()
        (td / "bin").mkdir()
        (td / "tt-gen/dncache.py").write_text("import os, sys\nif sys.argv[1] == 'prepare': print(os.environ.get('FAKE_HOOK', ''))\n")
        (td / "tt-gen/stage.py").write_text("")
        (td / "bin/dotnet").write_text('#!/bin/sh\nprintf "%s|%s" "${AfterMicrosoftNETSdkTargets-unset}" '
                                       '"${CustomBeforeMicrosoftCommonTargets-unset}" > "$OUT"\n')
        (td / "bin/dotnet").chmod(0o755)
        for inherited, hook, want in [("/ci/ci.targets", "", "/ci/ci.targets|/ci/ci.targets"),
                                      # (<hook>.before.targets imports the inherited file itself: test_the_early_hook_...)
                                      ("/ci/ci.targets", "/h/hook.targets", "/h/hook.targets;/ci/ci.targets|/h/hook.before.targets"),
                                      (None, "", "unset|unset"), (None, "/h/hook.targets", "/h/hook.targets|/h/hook.before.targets")]:
            with self.subTest(inherited=inherited, hook=hook):
                env = {k: v for k, v in os.environ.items() if k not in ("AfterMicrosoftNETSdkTargets", "CustomBeforeMicrosoftCommonTargets")}
                env.update(TT_CACHE_HOME=str(td), R=str(td), W=str(td / "w"), FAKE_HOOK=hook, OUT=str(td / "out"),
                           PATH=f"{td / 'bin'}:{env['PATH']}")
                if inherited:
                    env["AfterMicrosoftNETSdkTargets"] = env["CustomBeforeMicrosoftCommonTargets"] = inherited
                r = subprocess.run(["sh", "-c", " && ".join(steps)], cwd=td, env=env, capture_output=True, text=True)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual((td / "out").read_text(), want)

    def test_opt_in_project_cache(self):
        config = '[dotnet]\nsolution = "All.sln"\n'
        steps, _ = self.steps(config + "project_cache = true\n")
        self.assertIn("--project-cache on", " ".join(steps))
        self.assertIn("-graph -p:TtProjectGraph=true", " ".join(steps))
        self.assertNotIn("-graph", " ".join(self.steps(config)[0]))
        for options in ('project_cache = "yes"', 'project_cache = true\ncompile_cache = false'):
            ctx = gen.Ctx(self.repo(config + options))
            gen.generate(ctx, with_lock=False)
            self.assertTrue(any("project_cache" in error for error in ctx.errors))

    def test_compile_cache_false_turns_it_off_and_a_non_boolean_is_an_error(self):
        steps, _ = self.steps('[dotnet]\nsolution = "All.sln"\ncompile_cache = false\n')
        hook = [s for s in steps if "dncache" in s]
        self.assertEqual(len(hook), 1, "no flush")
        self.assertIn("--cache off", hook[0], "only the protection of git-tracked files in a local run: P6_TrackedCompilerOutputs")
        ctx = gen.Ctx(self.repo('[dotnet]\nsolution = "All.sln"\ncompile_cache = "no"\n'))
        gen.generate(ctx, with_lock=False)
        self.assertTrue(any("[dotnet]" in e for e in ctx.errors), ctx.errors)

    def test_the_hook_is_not_a_task_input_and_per_project_builds_do_not_get_it(self):
        r = self.repo('[dotnet]\nsolution = "All.sln"\n')
        files = gen_into(self, r)
        tj = json.loads(files["turbo.json"])
        self.assertIn("TT_CACHE_*", tj["globalPassThroughEnv"], "TT_CACHE_DNCACHE_* reach the step without being hashed")
        self.assertFalse([v for v in tj["globalEnv"] if "DNCACHE" in v or "CustomAfter" in v])
        r2 = self.repo("")
        files2 = gen_into(self, r2)
        self.assertNotIn("dncache", json.dumps(json.loads(files2["pkgs/dotnet-svc/package.json"])["tt"]["steps"]))


class P5_CompileCacheTargets(unittest.TestCase):
    """the hook hands the task EVERY Csc parameter of the SDK in use; one tt-cache does not know turns the cache off, with the reason"""

    def setUp(self):
        self.dn = load_dncache()

    @unittest.skipUnless(installed_sdks(), "no dotnet SDK")
    def test_every_installed_sdks_csc_parameters_are_known(self):
        for sdk in installed_sdks():
            core = sdk / "Roslyn" / "Microsoft.CSharp.Core.targets"
            if core.is_file():
                with self.subTest(sdk=sdk.name):
                    names = {n for n, _ in self.dn.csc_params(core)}
                    self.assertFalse(names - self.dn.KNOWN, f"{sdk.name}: new Csc parameters")
                    self.assertTrue({"Sources", "References", "Analyzers", "AdditionalFiles", "OutputAssembly"} <= names)

    @unittest.skipUnless(installed_sdks(), "no dotnet SDK")
    def test_every_installed_sdks_core_compile_is_copied_exactly_with_the_cache_steps_around_csc(self):
        ET = __import__("xml.etree.ElementTree", fromlist=["x"])
        for sdk in installed_sdks():
            core = sdk / "Roslyn" / "Microsoft.CSharp.Core.targets"
            if core.is_file():
                with self.subTest(sdk=sdk.name):
                    orig = next(t for t in ET.parse(core).getroot().iter() if t.tag.endswith("Target") and t.get("Name") == "CoreCompile")
                    mine = ET.fromstring(self.dn.render_compile(self.dn.csc_params(core), core)).find("Target")
                    self.assertEqual(dict(orig.attrib), dict(mine.attrib), "Inputs, Outputs, DependsOnTargets, Returns as the SDK's")
                    kids = [c for c in orig if isinstance(c.tag, str)]
                    tt = [c for c in mine if c.tag.startswith("TtCompileCache.") or any(x.tag.startswith("_Tt") for x in c)]
                    rest = [c for c in mine if c not in tt]
                    self.assertEqual(len(kids), len(rest))
                    for o, m in zip(kids, rest):
                        self.assertEqual(o.tag.split("}")[-1], m.tag)
                        if m.tag == "Csc":
                            self.assertEqual(m.get("Condition"), f"({o.get('Condition')}) and '$(_TtHit)' != 'true'")
                            self.assertEqual((o.get("PathMap"), m.get("PathMap")), ("$(PathMap)", "$(_TtPathMap)"))
                            own = ("Condition", "PathMap")
                            self.assertEqual({k: v for k, v in o.attrib.items() if k not in own}, {k: v for k, v in m.attrib.items() if k not in own})
                        else:
                            self.assertEqual(ET.tostring(o).replace(b"ns0:", b"").count(b"<"), ET.tostring(m).count(b"<"))
                    names = [c.tag for c in mine]
                    i = names.index("Csc")
                    self.assertEqual(names[i - 1], "TtCompileCache.Restore", "the lookup right before Csc ...")
                    self.assertEqual(names[i + 1], "TtCompileCache.Save", "... the snapshot right after it")
                    self.assertEqual(names[i - 2], "TtCompileCache.Protect", "before anything is written, also on a hit")
                    self.assertTrue(all(n in ("PropertyGroup", "ItemGroup") for n in names[:i - 2]), "after CoreCompile's own steps")

    BODY = """<Project xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Target Name="CoreCompile" Inputs="@(Compile)" Outputs="@(IntermediateAssembly)" DependsOnTargets="$(CoreCompileDependsOn)">
    <PropertyGroup><NoWarn>$(NoWarn);1701</NoWarn></PropertyGroup>
    <Csc Condition="'%(_CoreCompileResourceInputs.WithCulture)' != 'true'" Sources="@(Compile)" DisabledWarnings="$(NoWarn)" />
    <ItemGroup><_CoreCompileResourceInputs Remove="@(_CoreCompileResourceInputs)" /></ItemGroup>
    <CallTarget Targets="$(TargetsTriggeredByCompilation)" />
  </Target>
</Project>
"""

    def render(self, params, body=BODY):
        td = tempfile.TemporaryDirectory(prefix="tt-p5t-")
        self.addCleanup(td.cleanup)
        core = Path(td.name) / "Microsoft.CSharp.Core.targets"
        core.write_text(body)
        return self.dn.render_compile(params, core)

    def test_items_args_and_outputs(self):
        t = self.render([("Sources", "@(Compile)"), ("Resources", "@(_CoreCompileResourceInputs);@(CompiledLicenseFile)"),
                         ("OutputAssembly", "@(IntermediateAssembly)"), ("PdbFile", "$(PdbFile)"), ("DefineConstants", "$(DefineConstants)"),
                         ("SharedCompilationId", "$(SharedCompilationId)"), ("ErrorLog", "$(ErrorLog)"),
                         ("DisabledWarnings", "$(NoWarn)")])
        self.assertIn('<_TtItem Include="@(Compile)" TtParam="Sources" />', t)
        self.assertIn('<_TtItem Include="@(_CoreCompileResourceInputs)" TtParam="Resources" />', t,
                      "taken before CoreCompile removes them: in the key")
        self.assertIn('<_TtOut Include="@(IntermediateAssembly)" TtParam="OutputAssembly" />', t)
        self.assertIn('<_TtOut Include="$(PdbFile)" TtParam="PdbFile"', t)
        self.assertIn('<_TtOut Include="@(_DebugSymbolsIntermediatePath)"', t)
        self.assertIn('<_TtArg Include="DefineConstants" Value="$(DefineConstants)" TtOutput="false" />', t)
        self.assertIn('<_TtArg Include="DisabledWarnings" Value="$(NoWarn)" TtOutput="false" />', t)
        self.assertIn('<_TtArg Include="ErrorLog" Value="$(ErrorLog)" TtOutput="true" />', t, "written by csc: never content-hashed")
        self.assertNotIn("SharedCompilationId", t, "differs per session, no effect on the output")
        self.assertNotIn("TtLate", t)
        self.assertIn("<_TtWhy></_TtWhy>", t)
        for why in ("Deterministic is not true", "ErrorLog is set", "EmitCompilerGeneratedFiles", "TtCompileCache=false",
                    "targets run inside CoreCompile after Csc", "CustomAdditionalCompileOutputs"):
            self.assertIn(why, t)
        ET = __import__("xml.etree.ElementTree", fromlist=["x"])
        root = ET.fromstring(t)
        self.assertEqual([x.get("Name") for x in root.iter("Target")], ["CoreCompile", "_TtCompileUpToDate"], "no repair or verify target")
        cc = root.find("Target")
        self.assertEqual(cc.get("Inputs"), "@(Compile)")
        self.assertEqual([c.tag for c in cc], ["PropertyGroup", "PropertyGroup", "ItemGroup", "ItemGroup", "TtCompileCache.Protect",
                                               "TtCompileCache.Restore", "Csc",
                                               "TtCompileCache.Save", "ItemGroup", "CallTarget"])
        self.assertEqual(cc.find("Csc").get("Condition"), "('%(_CoreCompileResourceInputs.WithCulture)' != 'true') and '$(_TtHit)' != 'true'")
        self.assertEqual(root.find("PropertyGroup/_TtCoreCompile").text, "true")
        self.assertTrue(cc.find("TtCompileCache.Restore").get("SdkTask").endswith("/Microsoft.Build.Tasks.CodeAnalysis.dll"),
                        "the lookup checks that <Csc> is the SDK's own task")
        self.assertEqual(cc.find("TtCompileCache.Restore").get("Hook"), "$(_TtDncHook);$(_TtDncCompile)",
                         "tt's files name this agent's dirs and the SDK's path: left out of the key")
        self.assertEqual(cc.find("TtCompileCache.Restore").get("KeepPaths"), "true", "a Csc without PathMap: every key keeps the real paths")

    def test_the_path_map_goes_to_csc_only_and_a_project_can_refuse_it(self):
        body = self.BODY.replace('DisabledWarnings=', 'PathMap="$(PathMap)" DisabledWarnings=')
        t = self.render([("Sources", "@(Compile)"), ("PathMap", "$(PathMap)")], body)
        cc = __import__("xml.etree.ElementTree", fromlist=["x"]).fromstring(t).find("Target")
        self.assertEqual(cc.find("Csc").get("PathMap"), "$(_TtPathMap)")
        self.assertEqual(cc.find("PropertyGroup/_TtPathMap").text, "$(PathMap)", "unless the lookup decides otherwise")
        self.assertNotIn("<PathMap>", t, "other targets keep seeing the project's own value")
        lookup = cc.find("TtCompileCache.Restore")
        self.assertIn("$(TtPathMap)", lookup.get("KeepPaths"))
        self.assertIn(("PathMap", "_TtPathMap"), [(o.get("TaskParameter"), o.get("PropertyName")) for o in lookup])

    @unittest.skipUnless(installed_sdks(), "no dotnet SDK")
    def test_no_framework_assembly_takes_a_caller_path(self):
        """the task does not look into the SDK's reference assemblies for [CallerFilePath] parameters: only the attribute's own
        definition and the facades that forward to it may name it"""
        for sdk in installed_sdks():
            for pack in (sdk.parent.parent / "packs").glob("Microsoft.*NETCore.App.Ref/*"):
                named = {f.stem for f in pack.glob("ref/*/*.dll") if b"CallerFilePathAttribute" in f.read_bytes()}
                with self.subTest(pack=str(pack)):
                    self.assertLessEqual(named, {"System.Runtime", "mscorlib", "netstandard"})
            for pack in (sdk.parent.parent / "packs").glob("Microsoft.AspNetCore.App.Ref/*"):
                with self.subTest(pack=str(pack)):
                    self.assertEqual([f.name for f in pack.glob("ref/*/*.dll") if b"CallerFilePathAttribute" in f.read_bytes()], [])

    def test_the_early_hook_imports_it_only_where_the_sdks_target_is_certain_and_the_rest_is_reported(self):
        td = tempfile.TemporaryDirectory(prefix="tt-p5t-")
        self.addCleanup(td.cleanup)
        core = Path(td.name) / "Microsoft.CSharp.Core.targets"
        t = self.dn.render_hook(core, Path("/x/T.dll"), {"_TtDncLocal": "/l"})
        ET = __import__("xml.etree.ElementTree", fromlist=["x"])
        root = ET.fromstring(t)
        self.assertEqual(root.find("PropertyGroup/_TtDncHook").text, "$(_TtDncHook);$(MSBuildThisFileFullPath)")
        self.assertIsNone(root.find("Import"), "the late hook only reports: it would replace a CoreCompile the project imported")
        for inherited in ("", "/ci/a&b.targets"):
            early = ET.fromstring(self.dn.render_before(core, t, Path("/s/cc.targets"), inherited))
            imp, own = early.findall("Import")
            self.assertEqual(imp.get("Project"), "/s/cc.targets")
            for want in ("'$(Language)' == 'C#'", "'$(TtCompileCache)' != 'false'", f"== '{core}'", "Microsoft.CSharp.CurrentVersion.targets'",
                         "!Exists('$(CSharpDesignTimeTargetsPath)')", "!Exists('$(MSBuildProjectFullPath).user')"):
                self.assertIn(want, imp.get("Condition"))
            self.assertEqual(own.get("Project"), "$(CustomBeforeMicrosoftCommonTargets)", "the CI's own file after tt-cache's, as without tt-cache")
            value = early.find("PropertyGroup/CustomBeforeMicrosoftCommonTargets").text
            self.assertEqual(value, inherited or r"$(MSBuildExtensionsPath)\v$(MSBuildToolsVersion)\Custom.Before.Microsoft.Common.targets")
        tg = {x.get("Name"): x for x in root.iter("Target")}
        self.assertEqual(set(tg), {"_TtCompileNotCached", "_TtCompileReplaced", "_TtProtectTracked", "_TtCoverletSources"})
        self.assertEqual(tg["_TtCompileNotCached"].get("BeforeTargets"), "CoreCompile")
        self.assertIn("'$(_TtCoreCompile)' != 'true'", tg["_TtCompileNotCached"].get("Condition"))
        self.assertEqual(tg["_TtCompileReplaced"].get("AfterTargets"), "CoreCompile")
        self.assertIn("'$(_TtInside)' != 'true'", tg["_TtCompileReplaced"].get("Condition"))
        for why in ("language $(Language)", "not the SDK's", "redefined by the project or an import", "cannot be established",
                    "the project sets CustomBeforeMicrosoftCommonTargets"):
            self.assertIn(why, t)
        self.assertNotIn("TargetsTriggeredByCompilation", t, "nothing is added to it any more")

    def test_an_unknown_parameter_makes_every_project_uncached_with_the_reason(self):
        t = self.render([("Sources", "@(Compile)"), ("NewOutputThing", "$(X)")])
        self.assertIn("<_TtWhy>SDK passes unknown Csc parameter(s) NewOutputThing</_TtWhy>", t)

    def test_a_core_compile_tt_cannot_copy_turns_the_cache_off(self):
        with self.assertRaises(ValueError):
            self.render([("Sources", "@(Compile)")], self.BODY.replace("<CallTarget", "<Exec Command='x' /><CallTarget"))


class P5_CompileCachePrepare(unittest.TestCase):
    def setUp(self):
        self.dn = load_dncache()
        td = tempfile.TemporaryDirectory(prefix="tt-p5-")
        self.addCleanup(td.cleanup)
        self.gen = Path(td.name) / ".turboturbo"
        (self.gen / "local/node_modules/pkgs/sln-a/work/build").mkdir(parents=True)

    def prepare(self, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
        e.update(env)
        return subprocess.run([sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "prepare", "--gen", str(self.gen),
                               "--work", str(self.gen / "local/node_modules/pkgs/sln-a/work/build")], capture_output=True, text=True, env=e,
                              cwd=self.gen.parent)

    def test_off_without_a_cache(self):
        for env in ({"TT_CACHE_DNCACHE": "0"}, {"TT_CACHE_DNCACHE": "0", "TT_CACHE_OFF": "1"}):
            r = self.prepare(**env)
            self.assertEqual((r.returncode, r.stdout.strip()), (0, ""), env)
            self.assertIn("off", r.stderr)

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_tt_no_cache_keeps_the_path_map_of_a_cached_run_and_nothing_else(self):
        """tt-cache verify compares a cached run with a TT_CACHE_OFF=1 rebuild byte for byte"""
        r = self.prepare(TT_CACHE_OFF="1", TT_CACHE_DNCACHE_REMOTE="https://x/cache/dotnet", TT_CACHE_DNCACHE_SAS_FILE="/tmp/sas")
        self.assertIn("off (TT_CACHE_OFF", r.stderr)
        t = Path(r.stdout.strip()).read_text()
        self.assertIn("<_TtDncMapOnly>true</_TtDncMapOnly>", t)
        self.assertIn("<_TtDncState></_TtDncState>", t)
        self.assertRegex(t, "<_TtDncOff>.+</_TtDncOff>")
        self.assertIn("<_TtDncMapOnly>false</_TtDncMapOnly>", Path(self.prepare().stdout.strip()).read_text())

    def test_never_fails(self):
        r = self.prepare(PATH="/nonexistent")
        self.assertEqual((r.returncode, r.stdout.strip()), (0, ""))
        self.assertIn("off", r.stderr)

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_a_damaged_task_assembly_is_rebuilt_and_the_build_loads_a_verified_copy(self):
        """a truncated TtCompileCache.dll made MSBuild fail the build (MSB4062): it is detected by its digest stamp and rebuilt"""
        xdg = self.gen.parent / "xdg"
        r = self.prepare(XDG_CACHE_HOME=str(xdg))
        self.assertEqual(r.returncode, 0, r.stderr)
        (dll,) = xdg.glob("turboturbo/dncache/*/TtCompileCache.dll")
        good = dll.read_bytes()
        self.assertEqual((dll.parent / "TtCompileCache.dll.sha256").read_text().strip(), hashlib.sha256(good).hexdigest())

        def loaded(out):
            m = re.search(r'TaskName="TtCompileCache.Restore" AssemblyFile="([^"]+)"', Path(out.strip()).read_text())
            return Path(m.group(1))
        first = loaded(r.stdout)
        self.assertTrue(str(first).startswith(str(self.gen.resolve() / "local/node_modules/state/dncache/")), "a run-local copy")
        self.assertEqual(first.read_bytes(), good)
        dll.write_bytes(good[:1000])                                     # truncated
        r = self.prepare(XDG_CACHE_HOME=str(xdg))
        self.assertIn("damaged: rebuilding", r.stderr)
        self.assertEqual(dll.read_bytes(), good, "rebuilt deterministically")
        self.assertEqual(loaded(r.stdout).read_bytes(), good)
        (dll.parent / "TtCompileCache.dll.sha256").unlink()              # no stamp (an older tt-cache): not trusted either
        dll.write_bytes(b"MZ")
        r = self.prepare(XDG_CACHE_HOME=str(xdg))
        self.assertEqual(loaded(r.stdout).read_bytes(), good)
        r = self.prepare(XDG_CACHE_HOME=str(self.gen.parent / "another-agent"))
        self.assertEqual(loaded(r.stdout).read_bytes(), good, "byte-identical on another agent: same MVID, so the same keys")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_an_uncached_solution_build_reads_but_spools_nothing_and_no_sas_means_no_remote(self):
        r = self.prepare(TT_CACHE_DNCACHE_REMOTE="https://x/cache/dotnet")
        self.assertEqual(r.returncode, 0, r.stderr)
        t = Path(r.stdout.strip()).read_text()
        self.assertIn(f"<_TtDncSpool>{self.gen.resolve()}/local/node_modules/state/dncache/spool</_TtDncSpool>", t)
        self.assertIn("<_TtDncRemote></_TtDncRemote>", t, "a remote without a read SAS file is not used")
        self.assertIn(f"<_TtDncLocal>{self.gen.resolve()}/.dncache</_TtDncLocal>", t)
        (self.gen / "manifest.json").write_text(json.dumps({"projects": {"sln-a": {"uncached": {"build": "secret in x"}}}}))
        r = self.prepare(TT_CACHE_DNCACHE_REMOTE="https://x/cache/dotnet", TT_CACHE_DNCACHE_SAS_FILE="/tmp/sas")
        t = Path(r.stdout.strip()).read_text()
        self.assertIn("<_TtDncSpool></_TtDncSpool>", t)
        self.assertIn("<_TtDncRemote>https://x/cache/dotnet</_TtDncRemote>", t)
        self.assertIn("runs uncached (secret in x)", r.stderr)


def sdk10():
    """an SDK 10 to compile and run the harness of the task's own code; None if there is none"""
    found = [d for d in installed_sdks() if d.name.startswith("10.")]
    return max(found, key=lambda d: [int(x) for x in re.findall(r"\d+", d.name)]) if found else None


class P5_NativeCompileCache(unittest.TestCase):
    """the optional native library (tt-dotnet/native): how a run finds it, and that it does what the managed code does"""

    def setUp(self):
        self.dn = load_dncache()
        td = tempfile.TemporaryDirectory(prefix="tt-p5n-")
        self.addCleanup(td.cleanup)
        self.r = Path(td.name)

    def artifact(self, name="artifact", **stamp):
        d = self.r / name
        d.mkdir()
        lib = b"not really a library"
        (d / self.dn.NATIVE_LIB).write_bytes(lib)
        (d / self.dn.NATIVE_STAMP).write_text(json.dumps({"abi": self.dn.NATIVE_ABI, "source": self.dn.native_source(),
                                                          "target": f"{os.uname().machine}-linux",
                                                          "sha256": hashlib.sha256(lib).hexdigest(), **stamp}))
        return d

    def found(self, **env):
        clean = {k: v for k, v in os.environ.items() if not k.startswith("TT_CACHE_DNCACHE")}
        with mock.patch.dict(os.environ, {**clean, "XDG_CACHE_HOME": str(self.r / "xdg"), **env}, clear=True), \
                mock.patch("sys.stderr", new_callable=io.StringIO) as err:
            return self.dn.native_lib(), err.getvalue()

    def test_only_a_library_stamped_for_these_sources_is_loaded(self):
        d = self.artifact()
        digest = hashlib.sha256((d / self.dn.NATIVE_LIB).read_bytes()).hexdigest()
        self.assertEqual(self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(d)), ((d / self.dn.NATIVE_LIB, digest), ""))
        self.assertEqual(self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(d), TT_CACHE_DNCACHE_NATIVE="0"), (None, ""))
        for name, stamp, why in (("old", {"source": "0" * 64}, "its source"), ("abi", {"abi": 0}, "its abi"),
                                 ("arch", {"target": "riscv64-linux"}, "its target"), ("sum", {"sha256": "0" * 64}, "does not match")):
            lib, said = self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(self.artifact(name, **stamp)))
            self.assertIsNone(lib, name)
            self.assertIn(why, said, name)
        (d / self.dn.NATIVE_STAMP).unlink()                           # an unchecked binary
        self.assertIsNone(self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(d))[0])

    def test_selects_bundled_artifact_before_user_cache(self):
        arch = os.uname().machine
        bundled = self.artifact(f"{arch}-linux")
        explicit = self.artifact("explicit")
        cache = self.r / "xdg" / "turboturbo" / "dnnative" / f"{self.dn.native_source()[:24]}-{arch}"
        cache.parent.mkdir(parents=True)
        shutil.copytree(bundled, cache)
        with mock.patch.object(self.dn, "NATIVE_BUNDLED", self.r):
            self.assertEqual(self.found()[0][0], bundled / self.dn.NATIVE_LIB)
            self.assertEqual(self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(explicit))[0][0], explicit / self.dn.NATIVE_LIB)
            self.assertEqual(self.found(TT_CACHE_DNCACHE_NATIVE="0")[0], None)
            (bundled / self.dn.NATIVE_LIB).write_bytes(b"damaged")
            found, said = self.found()
            self.assertEqual(found[0], cache / self.dn.NATIVE_LIB)
            self.assertIn("bundled native code not used", said)

    def test_only_the_bytes_that_were_checked_are_copied(self):
        """an artifact replaced between the check and the copy (a routine update) is not what the build loads"""
        d = self.artifact()
        (lib, digest), _ = self.found(TT_CACHE_DNCACHE_NATIVE_DIR=str(d))
        state = self.r / "state"
        state.mkdir()
        lib.write_bytes(b"another build of the library")
        self.assertIsNone(self.dn.run_copy(lib, state, digest))
        self.assertEqual(list(state.iterdir()), [], "nothing left behind")
        lib.write_bytes(b"not really a library")
        copy = self.dn.run_copy(lib, state, digest)
        self.assertEqual(hashlib.sha256(copy.read_bytes()).hexdigest(), digest)
        lib.write_bytes(b"another build of the library")
        self.assertEqual(self.dn.run_copy(lib, state, digest), copy, "the copy that matches is still good")
        copy.write_bytes(b"damaged")
        self.assertIsNone(self.dn.run_copy(lib, state, digest))
        lib.unlink()
        with self.assertRaises(FileNotFoundError):
            self.dn.run_copy(lib, state, digest)
        self.assertEqual(list(state.iterdir()), [copy], "no temporary file survives a failed read")

    @unittest.skipUnless(sdk10(), "no .NET 10 SDK")
    def test_prepare_leaves_a_library_that_changed_after_its_check_to_managed_code(self):
        d = self.artifact()
        check = self.dn.native_check

        def replaced_after(path):
            result = check(path)
            (d / self.dn.NATIVE_LIB).write_bytes(b"installed while prepare ran")
            return result

        clean = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
        gen_dir = self.r / ".turboturbo"
        gen_dir.mkdir()
        sdk = sdk10()
        with mock.patch.dict(os.environ, {**clean, "XDG_CACHE_HOME": str(self.r / "xdg"), "TT_CACHE_DNCACHE_NATIVE_DIR": str(d),
                                          "DOTNET_ROOT": str(sdk.parent.parent)}, clear=True), \
                mock.patch.object(self.dn, "sdk_dir", return_value=sdk), mock.patch.object(self.dn, "protects", return_value=False), \
                mock.patch.object(self.dn, "native_check", replaced_after), mock.patch.object(self.dn, "run", self.on_sdk(sdk)), \
                mock.patch("sys.stderr", new_callable=io.StringIO) as err:
            hook = self.dn.prepare(gen_dir, "sln-all", str(self.r))
        self.assertTrue(hook, err.getvalue())
        self.assertIn("<_TtDncNative></_TtDncNative>", Path(hook).read_text())
        self.assertIn("changed after it was checked", err.getvalue())
        self.assertNotIn("native code)", err.getvalue())
        self.assertEqual(list((gen_dir / "local/node_modules/state/dncache").glob("libtt*")), [])

    def on_sdk(self, sdk):
        """dn.run, with `dotnet` as this SDK's own"""
        run_ = self.dn.run
        return lambda cmd, **kw: run_([str(sdk.parent.parent / "dotnet"), *cmd[1:]] if cmd[0] == "dotnet" else cmd, **kw)

    def test_nothing_is_built_unless_asked_for_and_a_failed_build_is_only_a_message(self):
        with mock.patch.object(self.dn, "native_build", side_effect=AssertionError("built")):
            self.assertEqual(self.found(), (None, ""))
        with mock.patch.object(self.dn.shutil, "which", return_value=None):
            lib, said = self.found(TT_CACHE_DNCACHE_NATIVE="build")
        self.assertIsNone(lib)
        self.assertIn("no cargo", said)

    def test_the_sources_identity_covers_the_crate(self):
        copy = self.r / "native"
        shutil.copytree(self.dn.NATIVE, copy, ignore=shutil.ignore_patterns("target"))
        with mock.patch.object(self.dn, "NATIVE", copy):
            before = self.dn.native_source()
            self.assertEqual(before, load_dncache().native_source())
            for f in ("src/hash.rs", "Cargo.lock"):
                (copy / f).write_text((copy / f).read_text() + "\n")
                self.assertNotEqual(self.dn.native_source(), before, f)
                before = self.dn.native_source()

    def test_a_native_problem_is_listed_and_is_no_project_build(self):
        ev = self.r / ".turboturbo/local/node_modules/state/dncache/events"
        ev.mkdir(parents=True)
        (ev / "1.log").write_text("native\tnative-error\tcannot load: BadImageFormatException\np\thit\tlocal\n")
        s = self.dn.stats(self.r / ".turboturbo")
        self.assertEqual((s["nodes"], s["hits"], s["errors"]), (1, 1, ["native-error cannot load: BadImageFormatException"]))

    def pending(self, gen_dir, key, files, spool=True, gone=()):
        """what Save leaves for flush.  files: member -> bytes or None; `gone`: listed as present but missing"""
        d = gen_dir / "local/node_modules/state/dncache/pending" / key
        d.mkdir(parents=True)
        for n, data in files.items():
            if data is not None and n not in gone:
                (d / n).write_bytes(data)
        (d / "manifest.json").write_text(json.dumps({"key": key, "node": "node é", "spool": spool,
                                                     "names": {n: f"{n} é.dll" for n, v in files.items() if v is not None},
                                                     "files": {n: None if v is None else True for n, v in files.items()}}))

    def flushed(self, name, files, gone=(), **env):
        """flush of one pending dir per key in its own tree -> (that tree, errors, {key: entry}, {key: writer}, flush.log)"""
        gen_dir = self.r / name / ".turboturbo"
        for key, members in files.items():
            self.pending(gen_dir, key, members, gone=gone)
        clean = {k: v for k, v in os.environ.items() if not k.startswith("TT_CACHE_DNCACHE")}
        with mock.patch.dict(os.environ, {**clean, "XDG_CACHE_HOME": str(self.r / "xdg"), **env}, clear=True), \
                mock.patch("sys.stderr", new_callable=io.StringIO):
            errs = self.dn.flush(gen_dir)
        entries = {p.stem: p for p in (gen_dir / ".dncache").rglob("*.zip")}
        def lines(n):
            p = gen_dir / "local/node_modules/state/dncache/events" / n
            return p.read_text().splitlines() if p.is_file() else []
        self.assertFalse((gen_dir / "local/node_modules/state/dncache/pending").exists())
        self.assertEqual([p.name for p in (gen_dir / ".dncache").rglob("*") if p.is_file() and p.suffix != ".zip"], [], "temporary files")
        spool = gen_dir / "local/node_modules/state/dncache/spool"
        self.assertEqual(sorted(p.name for p in spool.iterdir()) if spool.is_dir() else [], sorted(entries), "only complete entries are queued")
        return gen_dir, errs, entries, {ln.split("\t")[2]: ln.split("\t")[3] for ln in lines("saved.log")}, lines("flush.log")

    @staticmethod
    def content(entry):
        with zipfile.ZipFile(entry) as z:
            return (entry.stat().st_mode & 0o777, [(i.filename, i.date_time, i.compress_type, z.read(i)) for i in z.infolist()
                                                   if i.filename != "manifest.json"], json.loads(z.read("manifest.json")))

    @unittest.skipUnless(shutil.which("cargo"), "needs cargo")
    def test_flush_writes_the_same_entries_natively_and_falls_back_when_it_cannot(self):
        lib_dir = self.r / "lib"
        self.assertIsNone(self.dn.native_build(lib_dir))
        files = {"a" * 64: {"0-OutputAssembly": os.urandom(300_000), "1-OutputRefAssembly": b"ref" * 50_000, "2-DocumentationFile": None,
                            "3-PdbFile": b""}, "b" * 64: {f"{n}-OutputAssembly": bytes([n]) * 1000 for n in range(12)}}
        native = {"TT_CACHE_DNCACHE_NATIVE_DIR": str(lib_dir)}

        _, errs, managed, by, log = self.flushed("managed", files, TT_CACHE_DNCACHE_NATIVE="0")
        self.assertEqual((errs, set(by.values()), log), ([], {"managed"}, []))
        _, errs, made, by, log = self.flushed("native", files, **native)
        self.assertEqual((errs, by, log), ([], dict.fromkeys(files, "native"), []))
        for key in files:
            self.assertEqual(self.content(made[key]), self.content(managed[key]), key[0])
            self.assertTrue(self.dn.scan_entry(str(made[key])), "the upload scan reads a native entry")
        _, _, again, _, _ = self.flushed("again", files, **native)
        self.assertEqual({k: p.read_bytes() for k, p in again.items()}, {k: p.read_bytes() for k, p in made.items()})

        # an incomplete snapshot: no entry from either writer, nothing queued for upload, the whole one is still written
        for name, env in (("gone-managed", {"TT_CACHE_DNCACHE_NATIVE": "0"}), ("gone-native", native)):
            _, errs, got, _, _ = self.flushed(name, {"c" * 64: files["a" * 64], "d" * 64: {"0-X": b"x"}},
                                              gone=("1-OutputRefAssembly",), **env)
            self.assertEqual((errs, list(got)), ([f"save-error {'c' * 16} FileNotFoundError"], ["d" * 64]), name)

        # a library that does not load, and one whose writer fails: the managed writer does it, and it is reported
        broken = self.artifact("broken")
        _, errs, got, by, log = self.flushed("broken", files, TT_CACHE_DNCACHE_NATIVE_DIR=str(broken))
        self.assertEqual((errs, set(by.values()), log), ([], {"managed"}, ["flush\tnative-error\tcannot load: OSError"]))
        self.assertEqual(self.content(got["a" * 64]), self.content(managed["a" * 64]))
        for name, failing in (("status", lambda *a: 3), ("raises", mock.Mock(side_effect=ValueError))):
            with mock.patch.object(self.dn, "entry_writer", return_value=(failing, "")):
                _, errs, got, by, log = self.flushed(name, files, **native)
            self.assertEqual((errs, set(by.values()), len(log)), ([], {"managed"}, 2), name)
            self.assertTrue(all(ln.startswith("flush\tnative-error\tflush ") for ln in log), log)
            self.assertEqual(self.content(got["b" * 64]), self.content(managed["b" * 64]))

    def marked(self, sdk, refs):
        """libraries with what PathPlan looks for in a reference or an analyzer: [CallerFilePath], a generator, stack frame paths"""
        sources = {
            "Callers": """
                using System.Runtime.CompilerServices;
                [assembly: InternalsVisibleTo("App")]
                public static class Tracing {
                    public static void Trac\u00e9([CallerFilePath] string p = "") {}
                    public static void Log([CallerFilePath] string p = "") {}
                    internal static void Here([CallerFilePath] string p = "") {}
                }""",
            "Analyzer": "public class GeneratorAttribute : System.Attribute {} [Generator] public class Made {}",
            "Frames": "public static class Where { public static string At() => new System.Diagnostics.StackFrame(true).GetFileName(); }",
        }
        made = []
        for name, source in sources.items():
            (self.r / f"{name}.cs").write_text(source)
            made.append(self.r / f"{name}.dll")
            r = subprocess.run([str(sdk.parent.parent / "dotnet"), "exec", str(sdk / "Roslyn/bincore/csc.dll"), "-nologo", "-noconfig",
                                "-target:library", "-nostdlib+", f"-out:{made[-1]}", *(f"-r:{x}" for x in refs), str(self.r / f"{name}.cs")],
                               capture_output=True, text=True, timeout=300)
            self.assertEqual(r.returncode, 0, r.stdout[-3000:])
        return made

    @unittest.skipUnless(sdk10() and shutil.which("cargo"), "needs cargo and a .NET 10 SDK")
    def test_native_and_managed_code_agree(self):
        """digests, framing, failures, snapshots, entry writing and verification, with entries of both writers, good and damaged; the
        facts PathPlan takes from files and assemblies, and what it decides with them"""
        lib_dir = self.r / "native"
        self.assertIsNone(self.dn.native_build(lib_dir))
        sdk = sdk10()
        refs = self.dn.ref_pack(sdk) + [sdk / "Microsoft.Build.Framework.dll", sdk / "Microsoft.Build.Utilities.Core.dll"]
        out = self.r / "bin"
        out.mkdir()
        r = subprocess.run([str(sdk.parent.parent / "dotnet"), "exec", str(sdk / "Roslyn/bincore/csc.dll"), "-nologo", "-noconfig",
                            "-target:exe", "-optimize+", "-langversion:latest", "-nullable:enable", "-nostdlib+",
                            f"-out:{out / 'NativeHarness.dll'}", *(f"-r:{x}" for x in refs), *map(str, self.dn.SOURCES),
                            str(REPO / "tt-dotnet/test/NativeHarness.cs")], capture_output=True, text=True, timeout=300)
        self.assertEqual(r.returncode, 0, r.stdout[-3000:])
        major = sdk.name.split(".")[0]
        (out / "NativeHarness.runtimeconfig.json").write_text(json.dumps({"runtimeOptions": {
            "tfm": f"net{major}.0", "framework": {"name": "Microsoft.NETCore.App", "version": f"{major}.0.0"}}}))
        for x in ("Microsoft.Build.Framework.dll", "Microsoft.Build.Utilities.Core.dll"):
            shutil.copy(sdk / x, out / x)

        gen_dir = self.r / ".turboturbo"
        entries = []
        for key, files in (("a" * 64, {"0-OutputAssembly": os.urandom(300_000), "1-OutputRefAssembly": b"ref" * 50_000,
                                       "2-DocumentationFile": None}),
                           ("b" * 64, {"0-OutputAssembly": b""})):
            d = gen_dir / "local/node_modules/state/dncache/pending" / key
            d.mkdir(parents=True)
            for n, data in files.items():
                if data is not None:
                    (d / n).write_bytes(data)
            (d / "manifest.json").write_text(json.dumps({"key": key, "node": "p", "spool": False, "names": {},
                                                         "files": {n: None if v is None else True for n, v in files.items()}}))
            entries.append(gen_dir / ".dncache" / key[:2] / f"{key}.zip")
        with mock.patch.dict(os.environ, {"TT_CACHE_DNCACHE_DIR": str(gen_dir / ".dncache")}):
            self.assertEqual(self.dn.flush(gen_dir), [])
        work = self.r / "work"
        work.mkdir()
        refused = []
        for name, source in (("other_abi", "#[no_mangle]\npub extern \"C\" fn ttdn_abi_version() -> u32 { 999 }\n"),
                             ("no_functions", "#[no_mangle]\npub extern \"C\" fn something_else() {}\n")):
            (self.r / f"{name}.rs").write_text(source)
            refused.append(self.r / f"lib{name}.so")
            subprocess.run(["rustc", "--edition", "2021", "--crate-type", "cdylib", "-o", str(refused[-1]), str(self.r / f"{name}.rs")],
                           check=True, capture_output=True, timeout=120)
        r = subprocess.run([str(sdk.parent.parent / "dotnet"), str(out / "NativeHarness.dll"), str(lib_dir / self.dn.NATIVE_LIB), str(work),
                            *map(str, entries)], capture_output=True, text=True, timeout=600,
                           env=dict(os.environ, DOTNET_ROOT=str(sdk.parent.parent), TT_CACHE_HARNESS_REFUSED=";".join(map(str, refused)),
                                    TT_CACHE_HARNESS_ASSEMBLIES=";".join(map(str, self.marked(sdk, refs))),
                                    TT_CACHE_HARNESS_REFS=str(self.dn.ref_pack(sdk)[0].parent)))
        self.assertEqual(r.returncode, 0, r.stdout[-3000:] + r.stderr[-3000:])
        self.assertEqual(r.stdout.count("refused and unloaded"), 2, r.stdout)
        self.assertTrue(r.stdout.rstrip().endswith("\nok"), r.stdout)


class P5_CompileCacheStatsAndScan(unittest.TestCase):
    def setUp(self):
        self.dn = load_dncache()
        td = tempfile.TemporaryDirectory(prefix="tt-p5-")
        self.addCleanup(td.cleanup)
        self.r = Path(td.name)
        self.gen = self.r / ".turboturbo"

    def events(self, *lines, pid=1):
        d = self.gen / "local/node_modules/state/dncache/events"
        d.mkdir(parents=True, exist_ok=True)
        with open(d / f"{pid}.log", "a") as f:
            f.write("".join("\t".join(x) + "\n" for x in lines))

    def test_counts(self):
        self.events(("a|net9.0|", "hit", "local"), ("b|net9.0|", "hit", "remote"), ("c|net9.0|", "miss", "k"),
                    ("c|net9.0|", "compiled"), ("c|net9.0|", "saved", "k"))
        self.events(("d|net9.0|", "uncached", "language F#"), ("d|net9.0|", "compiled"), ("e|x|", "uncached", "language F#"),
                    ("f|x|", "remote-error", "http 503"), ("f|x|", "path-bound", "Razor files"), ("f|x|", "miss", "z"), ("f|x|", "compiled"), pid=2)
        (self.gen / "local/node_modules/state/dncache/spool").mkdir()
        (self.gen / "local/node_modules/state/dncache/spool" / ("a" * 64)).write_text("c\n")
        s = self.dn.stats(self.gen)
        self.assertEqual({k: s[k] for k in ("nodes", "hits", "remote_hits", "misses", "uncached", "compiles", "saved", "queued")},
                         {"nodes": 6, "hits": 2, "remote_hits": 1, "misses": 2, "uncached": 2, "compiles": 3, "saved": 1, "queued": 1})
        self.assertEqual(s["reasons"], {"language F#": 2})
        self.assertEqual(s["errors"], ["remote-error http 503"])
        write_tree(self.r, {".turboturbo/.turbo/runs/1.json": json.dumps(
            {"tasks": [{"taskId": "@tt-cache/dotnet-sln-a#build", "cache": {"status": "MISS"}, "execution": {"exitCode": 0}}]}),
            ".turboturbo/manifest.json": json.dumps({"projects": {"dotnet-sln-a": {"lang": "dotnet"}}})})
        out = run("bash", str(REPO / "bin/tt-cache"), "summary", cwd=self.r).stdout
        self.assertIn("dotnet compile cache: 6 project builds: 2 hit (1 from remote) / 2 miss / 2 uncached; 3 compiled; "
                      "1 new entry (kept locally; only a trusted CI writer uploads)", out)
        self.assertIn("uncached: language F# (2)", out)
        self.assertEqual((s["path_bound"], s["path_reasons"]), (1, {"Razor files": 1}))
        self.assertIn("reusable only at this checkout path: 1: Razor files (1)", out)
        self.assertIn("problems (1, the builds compiled instead): remote-error http 503", out)

    def test_no_line_without_events_and_never_a_failure(self):
        write_tree(self.r, {".turboturbo/.turbo/runs/1.json": json.dumps({"tasks": []})})
        self.assertNotIn("compile cache", run("bash", str(REPO / "bin/tt-cache"), "summary", cwd=self.r).stdout)
        self.events(("garbage",))
        res = run("bash", str(REPO / "bin/tt-cache"), "summary", cwd=self.r)
        self.assertEqual(res.returncode, 0)
        self.assertNotIn("compile cache", res.stdout)

    def entry(self, name, members, names=None):
        import zipfile
        p = self.r / name
        with zipfile.ZipFile(p, "w") as z:
            z.writestr("manifest.json", json.dumps({"key": "k", "files": {m: "x" for m in members},
                                                    "names": names if names is not None else {m: f"App{i}.dll" for i, m in
                                                                                              enumerate(members)}}))
            for m, data in members.items():
                z.writestr(m, data)
        return p

    def test_scan_flags_an_entry_with_a_secret(self):
        good = self.entry("good.zip", {"0-OutputAssembly": b"MZ\x00", "2-DocumentationFile": "<doc/>"})
        bad = self.entry("bad.zip", {"2-DocumentationFile": f"<doc>{PEM}</doc>"})
        r = run(sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "scan", str(good), str(bad))
        self.assertEqual((r.returncode, r.stdout.splitlines()), (1, [f"ok\t{good}", "done\t2"]))

    def test_scan_judges_a_member_by_its_real_file_name(self):
        """an output named generated.pem was scanned as `0-OutputAssembly` and uploaded: the real name is what the policy sees"""
        pem = self.entry("pem.zip", {"0-OutputAssembly": b"MZ\x00"}, {"0-OutputAssembly": "generated.pem"})
        noname = self.entry("noname.zip", {"0-OutputAssembly": b"MZ\x00"}, {})
        extra = self.entry("extra.zip", {"0-OutputAssembly": b"MZ\x00"})
        import zipfile
        with zipfile.ZipFile(extra, "a") as z:
            z.writestr("9-Unlisted", b"?")
        ok = self.entry("ok.zip", {"0-OutputAssembly": b"MZ\x00"}, {"0-OutputAssembly": "generated.dll"})
        r = run(sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "scan", str(pem), str(noname), str(extra), str(ok))
        self.assertEqual(r.stdout.splitlines(), [f"ok\t{ok}", "done\t4"])

    def save_sh(self, scanner_python):
        """dncache-save.sh as a CI writer against a fake curl: which entries does it PUT?"""
        import zipfile
        d = self.r / "save"
        (d / "bin").mkdir(parents=True)
        local = d / "local"
        spool = self.gen / "local/node_modules/state/dncache/spool"
        spool.mkdir(parents=True)
        keys = []
        for name, data in (("App.dll", b"MZ\x00"), ("generated.pem", b"MZ\x00")):
            k = hashlib.sha256(name.encode()).hexdigest()
            (local / k[:2]).mkdir(parents=True, exist_ok=True)
            with zipfile.ZipFile(local / k[:2] / f"{k}.zip", "w") as z:
                z.writestr("manifest.json", json.dumps({"key": k, "files": {"0-OutputAssembly": "x"},
                                                        "names": {"0-OutputAssembly": name}}))
                z.writestr("0-OutputAssembly", data)
            (spool / k).write_text("n\n")
            keys.append(k)
        (d / "bin/curl").write_text(f'#!/bin/sh\necho "$@" >> {d}/puts\nprintf 201\n')
        (d / "bin/python3").write_text(f"#!/bin/sh\n{scanner_python} \"$@\"\n")
        for f in ("curl", "python3"):
            os.chmod(d / "bin" / f, 0o755)
        (d / "rw.sas").write_text("sv=1&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=rw")
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "TF_", "GITHUB_", "SYSTEM_", "BUILD_"))}
        e.update(PATH=f"{d}/bin:{e['PATH']}", TT_CACHE_JOB_DIR=str(d / "job"), TT_CACHE_AZURE_SAS_FILE=str(d / "rw.sas"),
                 TT_CACHE_DEV_SAS_FILE=str(d / "none"), TT_CACHE_AZURE_BLOB_ENDPOINT="https://acct", TT_CACHE_WRITE="1", GITHUB_ACTIONS="true",
                 GITHUB_EVENT_NAME="push")
        r = run("bash", str(REPO / "tt-cache/dncache-save.sh"), str(self.gen), str(local), env=e)
        puts = (d / "puts").read_text() if (d / "puts").exists() else ""
        return r, keys, puts, json.loads((self.gen / "local/node_modules/state/dncache/upload.json").read_text())

    def test_upload_sends_only_entries_the_scan_vouched_for(self):
        r, (dll, pem), puts, rep = self.save_sh(sys.executable)
        self.assertIn(f"/{dll}.zip", puts, r.stdout + r.stderr)
        self.assertNotIn(f"/{pem}.zip", puts, "generated.pem is refused by name")
        self.assertEqual((rep["uploaded"], rep["flagged"]), (1, 1))

    def test_upload_nothing_when_the_scanner_fails(self):
        r, (dll, pem), puts, rep = self.save_sh("exit 1; :")
        self.assertEqual(puts, "", r.stdout + r.stderr)
        self.assertEqual((rep["uploaded"], rep["flagged"]), (0, 2))
        self.assertIn("did not complete", r.stdout + r.stderr)


class P5_CompileCacheWiring(unittest.TestCase):
    """bin/tt-cache: the cache env is set up only after the decisive checks; uploads are a writer's, off the critical path"""

    def test_bin_tt(self):
        t = (REPO / "bin/tt-cache").read_text()
        self.assertLess(t.index("clean-check"), t.index("dncache.env.sh"), "writes are decided before the writer flag")
        self.assertIn('"$STATE/dncache"', t.split("prerun")[0], "a run never reports an earlier run's events")
        up = t[t.index("dncache-save.sh") - 300:t.index("dncache-save.sh")]
        self.assertIn('"${TT_CACHE_DNCACHE_WRITER:-0}" = 1', up)
        self.assertIn('TT_CACHE_WRITE:-0}" = 1', t[t.index("# 5. saves"):t.index("dncache-save.sh")])
        self.assertIn('rm -f -- "$TT_CACHE_DNCACHE_SAS_FILE"', t)

    def env_sh(self, **env):
        td = tempfile.TemporaryDirectory(prefix="tt-p5-")
        self.addCleanup(td.cleanup)
        d = Path(td.name)
        (d / "rw.sas").write_text("sv=1&sp=racwl&se=2999-01-01T00%3A00%3A00Z&sig=rw")
        (d / "ro.sas").write_text("sv=1&sp=rl&se=2999-01-01T00%3A00%3A00Z&sig=ro")
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "TF_", "GITHUB_", "SYSTEM_", "BUILD_"))}
        e.update(TT_CACHE_JOB_DIR=str(d / "job"), TT_CACHE_GEN=str(d / "gen"), TT_CACHE_AZURE_SAS_FILE=str(d / "rw.sas"),
                 TT_CACHE_SAS_RO_FILE=str(d / "ro.sas"), TT_CACHE_DEV_SAS_FILE=str(d / "none"), TT_CACHE_AZURE_BLOB_ENDPOINT="https://acct")
        e.update(env)
        out = run("bash", "-c", f'. "{REPO}/tt-cache/dncache.env.sh"; env | grep ^TT_CACHE_DNCACHE; '
                                'cat "$TT_CACHE_DNCACHE_SAS_FILE"; echo; stat -c %a "$TT_CACHE_DNCACHE_SAS_FILE"', env=e).stdout
        return out, d

    def test_env_sh(self):
        out, d = self.env_sh(TT_CACHE_WRITE="1")
        self.assertNotIn("TT_CACHE_DNCACHE_WRITER", out, "a developer shell with a write SAS stays a reader")
        self.assertIn(f"TT_CACHE_DNCACHE_DIR={d}/gen/.dncache", out)
        self.assertIn("TT_CACHE_DNCACHE_REMOTE=https://acct/cache/dotnet", out)
        self.assertIn("sig=ro\n600", out, "MSBuild gets the READ-ONLY SAS, in a private file")
        self.assertNotIn("sig=rw", out)
        out, d = self.env_sh(TT_CACHE_WRITE="1", TF_BUILD="True")
        self.assertIn("TT_CACHE_DNCACHE_WRITER=1", out)
        self.assertIn(f"TT_CACHE_DNCACHE_DIR={d}/job/dncache.", out, "a writer starts from an empty private dir")
        self.assertIn("sig=ro\n600", out)
        out, _ = self.env_sh(TT_CACHE_WRITE="1", TF_BUILD="True", SYSTEM_PULLREQUEST_ISFORK="True")
        self.assertNotIn("TT_CACHE_DNCACHE_WRITER", out, "fork PR")


def find_turbo():
    """a turbo binary of the pinned version (TT_CACHE_TEST_TURBO, or one tt-cache installed into some .turboturbo/ before)"""
    if os.environ.get("TT_CACHE_TEST_TURBO"):
        return os.environ["TT_CACHE_TEST_TURBO"]
    pat = f"turbo@{gen.TURBO_VERSION}/node_modules/turbo/bin/turbo"
    for base in (REPO / "fixtures", Path.home() / ".cache", Path.home() / "Projects"):
        for depth in ("", "*/", "*/*/", "*/*/*/"):
            hit = sorted(base.glob(f"{depth}.turboturbo/node_modules/.pnpm/{pat}"))
            if hit:
                return str(hit[0])
    return None


class P5_SolutionInputsStayBounded(unittest.TestCase):
    """a solution task over hundreds of projects: Turbo compiles all negations of a task into one glob program with a size limit
    ("oversized program" at ~55 projects with per-tree negations).  The declarations must not grow with the project count."""

    def render(self, root, n, nested=True):
        dirs = [f"src/Group{i % 12:02d}/Mod{i:04d}" if nested else f"Mod{i:04d}" for i in range(n)]
        S = gen.Project("dotnet", "Big", ".", slug_hint="sln-big", ident="Big.sln")
        S.meta = {"file": "Big.sln", "solution": True, "dirs": dirs}
        outs = [f"{d}/bin/Release/net10.0/**" for d in dirs] + ["artifacts/custom/**"]
        S.tasks["build"] = gen.task(".", ["true"], outs, None, mode="inplace", native="dotnet build Big.sln")
        S.shared_inputs = ["Big.sln", "Directory.Build.props"]
        for d in dirs:
            write_tree(root, {f"{d}/{d.rsplit('/', 1)[-1]}.csproj": "<Project />", f"{d}/C.cs": "class C{}"})
        write_tree(root, {"Big.sln": "", "Directory.Build.props": "<Project />", "README.md": "x"})
        ctx = gen.Ctx(root)
        with mock.patch.dict(os.environ, {"TT_CACHE_PNPM_VERSION": "10.0.0"}):
            files = gen.render(ctx, [S])
        return dirs, json.loads(files["turbo.json"])["tasks"]["@tt-cache/dotnet-sln-big#build"]["inputs"], files

    def test_bounded_and_still_covering(self):
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            d300, i300, _ = self.render(Path(a), 300)
            d1k, i1k, _ = self.render(Path(b), 1000, nested=False)
        for dirs, inp in ((d300, i300), (d1k, i1k)):
            neg = [x for x in inp if x.startswith("!")]
            pos = [x for x in inp if not x.startswith("!")]
            self.assertLess(len(neg), 400, "negations bounded")
            self.assertLessEqual(len([x for x in pos if x.endswith("/**")]), gen.SOLUTION_MAX_ROOTS)
            roots = [x[len("$TURBO_ROOT$/.."):-3].strip("/") for x in pos if x.endswith("/**")]
            for d in dirs:                                   # every project tree is still covered (coarser = more files, never fewer)
                self.assertTrue(any(r == "" or (d + "/").startswith(r + "/") for r in roots), d)
            for r in roots:                                  # build products of every root are never inputs
                base = gen.ref(r or ".")
                for e in ("bin", "obj", "node_modules"):
                    self.assertIn(f"!{base}/**/{e}/**", inp)
            self.assertIn("!$TURBO_ROOT$/../**/*.[pP][eE][mM]", inp, "the secret policy, once for the whole repo")
            self.assertIn("!$TURBO_ROOT$/../**/.[sS][sS][hH]/**", inp)
            self.assertIn("!$TURBO_ROOT$/../artifacts/custom/**", inp, "an output outside bin/obj is still excluded")
            self.assertIn("$TURBO_ROOT$/../Directory.Build.props", inp)
        self.assertEqual(i300[0], "$TURBO_ROOT$/../src/Group00/**", "12 group trees: nested project dirs fold into them")
        self.assertIn("$TURBO_ROOT$/..", [x[:-3] for x in i1k if x.endswith("/**")], "1000 top-level dirs coarsen to the root")
        self.assertIn("!$TURBO_ROOT$/../.git/**", i1k, "the repo root as a tree: tt-cache's and git's own files are left out")

    def test_small_solutions_keep_exact_trees(self):
        self.assertEqual(gen.bounded_roots(["Svc", "Svc.Tests", "Svc/Inner", "a/b/c"]), ["Svc", "Svc.Tests", "a/b/c"])
        self.assertEqual(gen.bounded_roots(["a/x/1", "a/x/2", "a/y/1", "b"], cap=2), ["a", "b"])
        self.assertEqual(gen.bounded_roots(["."] + [f"d{i}" for i in range(200)]), ["."])

    @unittest.skipUnless(find_turbo(), "no turbo binary of the pinned version found (set TT_CACHE_TEST_TURBO)")
    def test_turbo_accepts_300_and_1000_projects(self):
        for n, nested in ((300, True), (1000, False)):
            with tempfile.TemporaryDirectory(prefix="tt-big-") as td:
                root = Path(td).resolve()
                _, inp, files = self.render(root, n, nested)
                write_tree(root / ".turboturbo", {k: v for k, v in files.items() if k != "manifest.json"})
                write_tree(root / ".turboturbo", {"state/fp/dotnet-sln-big.json": "{}"})
                run("git", "init", "-q", cwd=root)
                run("git", "add", "-A", cwd=root)
                r = run(find_turbo(), "run", "build", "--dry=json", cwd=root / ".turboturbo")
                self.assertEqual(r.returncode, 0, r.stderr[-2000:])
                t = json.loads(r.stdout)["tasks"][0]
                self.assertIn("src/Group00/Mod0000/C.cs" if nested else "Mod0000/C.cs",
                              [re.sub(r"^(\.\./)+", "", k) for k in t["inputs"]], "the project sources are hashed")
                self.assertFalse([k for k in t["inputs"] if "/bin/" in k or "/obj/" in k])


class P5_UncachedInPlaceNoHandoff(unittest.TestCase):
    """an uncached in-place build that no task reads (OrchardCore: no lockfiles, 2.6 GB of bin/) captures nothing; with a consumer
    it still hands its outputs over, run-locally"""

    def tree(self, consumer):
        cfg = {"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": ["bin/**"]}, "restores": {"build": []},
                     "uncached": {"build": "no packages.lock.json"}}}
        if consumer:
            cfg["c"] = {"lang": "dotnet", "dir": "c", "outputs": {"test": []}, "restores": {"test": [["s", "build"]]}}
        t = Tree(cfg)
        self.addCleanup(t.close)
        t.task("s", "build", ["mkdir -p bin", "echo built > bin/a.dll"], mode="inplace")
        return t

    def test_no_consumer_no_capture(self):
        t = self.tree(False)
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("nothing captured", r.stderr)
        self.assertEqual((t.root / "bin/a.dll").read_text(), "built\n", "the outputs stay where the build put them")
        self.assertFalse((t.gen / "pkgs/s/out/build").exists())
        r = t.stage("check", "--run", t.summary([("s", "build", "MISS", 0)]))
        self.assertEqual(r.returncode, 0, r.stderr)

    def test_a_consumer_still_gets_the_handoff(self):
        t = self.tree(True)
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((t.gen / "pkgs/s/out/build/MANIFEST").is_file())

    def test_in_place_solution_tests_read_it_where_it_was_built(self):
        """Umbraco (uncached: a tracked .env is a Content item): its two test tasks run --no-build in the same tree right after the
        build, so copying and scanning ~1 GB of bin/ for them cost ~11 s for nothing"""
        cfg = {"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": ["bin/**"]}, "restores": {"build": []},
                     "uncached": {"build": "local config"}},
               "c": {"lang": "dotnet", "dir": "c", "outputs": {"test": []}, "restores": {"test": [["s", "build", ["bin/**"]]]}}}
        t = Tree(cfg)
        self.addCleanup(t.close)
        (t.root / "c").mkdir()
        t.task("s", "build", ["mkdir -p bin", "echo built > bin/a.dll"], mode="inplace")
        t.task("c", "test", ['test "$(cat "$R/bin/a.dll")" = built'], mode="inplace", cwd="c",
               restores=[["s", "build", ["bin/**"]]])
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("nothing captured", r.stderr)
        self.assertFalse((t.gen / "pkgs/s/out/build").exists())
        r = t.run_task("c", "test")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertIn("read where it built them", r.stderr)
        r = t.stage("check", "--run", t.summary([("s", "build", "MISS", 0), ("c", "test", "MISS", 0)]))
        self.assertEqual(r.returncode, 0, r.stderr)
        # a consumer that is not in place (it reads a copy) still gets the handoff
        t.task("c", "test", ["true"], mode="redirect", restores=[["s", "build", ["bin/**"]]])
        shutil.rmtree(t.root / "bin")
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertTrue((t.gen / "pkgs/s/out/build/MANIFEST").is_file())


class P5_LocalCompileCacheIsNotGenerated(unittest.TestCase):
    def test_gen_ignores_the_local_compile_cache_dir(self):
        """found on fx62: after a `tt-cache run`, `tt-cache gen` / `--check` read .turboturbo/.dncache/<k>/<key>.zip as a generated file and crashed"""
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}'})
        (r / ".turboturbo/.dncache/ab").mkdir(parents=True)
        (r / ".turboturbo/.dncache/ab/ab12.zip").write_bytes(b"PK\x03\x04\x8c\xff")
        self.assertEqual(gen.existing(gen.Ctx(r), {}), ({}, []))
        self.assertIn(f"!$TURBO_ROOT$/../{gen.GEN_DIR}/.dncache/**", gen.tree_inputs(".", [], []))


@unittest.skipUnless(shutil.which("pnpm"), "no pnpm")
class P6_UnknownFilesInTheGeneratedDir(unittest.TestCase):
    """a stray binary or a renamed cache dir under .turboturbo/ crashed `tt-cache gen` and `tt-cache run` with a UnicodeDecodeError; a stray text
    file was deleted"""

    @classmethod
    def setUpClass(cls):
        cls.td, root = fixture_copy()
        cls.addClassCleanup(cls.td.cleanup)
        r = gen_cli(root)
        assert r.returncode == 0, r.stderr
        cls.base = root

    def setUp(self):
        td = tempfile.TemporaryDirectory(prefix="tt-p6u-")
        self.addCleanup(td.cleanup)
        self.r = Path(td.name) / "r"
        shutil.copytree(self.base, self.r, symlinks=True)
        self.g = self.r / ".turboturbo"

    STRAY = {"stray.bin": b"\x00\xff\xfe\x8c", ".dncache-old/ab/ab12.zip": b"PK\x03\x04\x8c\xff", ".dncache-old/cd/cd34.zip": b"PK\xff",
             "notes.txt": b"mine\r\n", "mine.slnf": b'{"solution": {"path": "x.sln"}}', "pkgs/py-analytics/blob": b"\xff\xfe",
             # solution filters somebody made by hand: with a note, and exactly as tt-cache itself would write one
             "Notes.slnf": gen.jdump({"solution": {"path": "../All.sln", "projects": []}, "notes": "mine"}).encode(),
             "My.slnf": gen.jdump({"solution": {"path": "../All.sln", "projects": ["a\\a.csproj"]}}).encode()}

    def add(self, files):
        for f, b in files.items():
            (self.g / f).parent.mkdir(parents=True, exist_ok=True)
            (self.g / f).write_bytes(b)

    def same(self, files):
        self.assertEqual({f: (self.g / f).read_bytes() for f in files}, files)

    def test_unknown_files_are_reported_and_kept_byte_for_byte(self):
        self.add(self.STRAY)
        os.symlink("nowhere", self.g / "dangling")
        for a in (["--check"], [], ["--check"]):
            r = gen_cli(self.r, *a)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertIn("left alone", r.stderr)
            self.assertIn(".dncache-old/ (2 files)", r.stderr)
            self.same(self.STRAY)
            self.assertTrue((self.g / "dangling").is_symlink())
        man = json.loads((self.g / "manifest.json").read_text())       # `tt-cache run` re-derives after a graph input changed
        man["graphSha"] = "x"
        (self.g / "manifest.json").write_text(gen.jdump(man))
        r = gen_cli(self.r, "verify")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.same(self.STRAY)

    def test_generated_drift_is_still_found_next_to_unknown_files(self):
        self.add(self.STRAY)
        wrapper = self.g / "pkgs/py-analytics/package.json"
        good = wrapper.read_bytes()
        gone = json.loads(good)
        gone["name"] = "@tt-cache/py-gone"
        self.add({"pkgs/py-gone/package.json": gen.jdump(gone).encode(), "Old.slnf": (old := gen.jdump({"solution": {"path": "../Old.sln", "projects": []}}).encode())})
        self.record({"Old.slnf": old})
        wrapper.write_bytes(b"\xff\xfe damaged")
        (self.g / "pnpm-workspace.yaml").unlink()
        r = gen_cli(self.r, "--check")
        self.assertEqual(r.returncode, 1, r.stderr)
        for want in ("changed: pkgs/py-analytics/package.json", "missing: pnpm-workspace.yaml", "stale:   pkgs/py-gone/package.json", "stale:   Old.slnf"):
            self.assertIn(want, r.stderr)
        r = gen_cli(self.r)
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(wrapper.read_bytes(), good)
        self.assertFalse((self.g / "pkgs/py-gone").exists())
        self.assertFalse((self.g / "Old.slnf").exists())
        self.same(self.STRAY)
        self.assertEqual(gen_cli(self.r, "--check").returncode, 0)

    def record(self, filters):
        """the manifest of the earlier `tt-cache gen` that wrote these filters"""
        man = json.loads((self.g / "manifest.json").read_text())
        man["solutionFilters"] = {f: hashlib.sha256(b).hexdigest() for f, b in filters.items()}
        (self.g / "manifest.json").write_text(gen.jdump(man))

    def test_a_filter_is_deleted_only_if_the_manifest_records_exactly_that_file(self):
        mine = {f: b for f, b in self.STRAY.items() if f.endswith(".slnf")}
        edited = mine["My.slnf"].replace(b"a.csproj", b"b.csproj")
        self.add({**mine, "Edited.slnf": edited})
        self.record({"Edited.slnf": mine["My.slnf"]})                   # tt-cache wrote it, then somebody changed it
        for damage in (False, True):
            if damage:
                (self.g / "manifest.json").write_bytes(b"\xff{")        # no evidence at all
            r = gen_cli(self.r)
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertNotIn("stale:", r.stderr)
            self.same({**mine, "Edited.slnf": edited})
        self.assertEqual(gen_cli(self.r, "--check").returncode, 0)

    def test_a_damaged_manifest_is_drift(self):
        (self.g / "manifest.json").write_bytes(b"\xff{")
        r = gen_cli(self.r, "--check")
        self.assertEqual(r.returncode, 1, r.stderr)
        self.assertIn("changed: manifest.json", r.stderr)

    def test_an_unknown_file_that_pnpm_or_turbo_reads_fails_the_check_and_is_kept(self):
        mine = {"pkgs/mine/package.json": b'{"name": "mine"}', "pkgs/broken/package.json": b"\xff", ".npmrc": b"x=1\n"}
        self.add(mine)
        self.assertEqual(gen_cli(self.r).returncode, 0)
        self.same(mine)
        r = gen_cli(self.r, "--check")
        self.assertEqual(r.returncode, 1, r.stderr)
        for f in mine:
            self.assertIn(f"unexpected: {f} ", r.stderr)
        self.same(mine)


class P5_LedgerIdentity(unittest.TestCase):
    """the ledger identifies a file tt-cache created by the kernel's inode record AND its digest: any change makes it the user's"""

    def setUp(self):
        self.t = Tree(INPLACE)
        self.addCleanup(self.t.close)
        self.t.w(".gitignore", "dist/\n")
        self.t.w("p/src.ts", "S")
        run("git", "add", "-A", cwd=self.t.root)

    def run_p(self):
        self.t.task("p", "build", "mkdir -p dist && test ! -e dist/p.js && echo built > dist/p.js", mode="inplace", cwd="p")
        return self.t.run_task("p", "build")

    def test_rewritten_with_the_same_bytes_is_no_longer_tts(self):
        self.assertEqual(self.run_p().returncode, 0)
        time.sleep(0.01)
        (self.t.root / "p/dist/p.js").write_text("built\n")              # same bytes, written by the user: ctime moved
        r = self.run_p()
        self.assertEqual(r.returncode, 1, "kept (not deleted), so the build's `test ! -e` fails")
        self.assertTrue((self.t.root / "p/dist/p.js").exists())

    def test_untouched_is_removed_and_an_old_digest_entry_still_works(self):
        self.assertEqual(self.run_p().returncode, 0)
        self.assertEqual(self.run_p().returncode, 0, "untouched: removed by clean_previous, rebuilt")
        led = self.t.gen / "local/node_modules/state/created.json"
        d = json.loads(led.read_text())
        st = os.stat(self.t.root / "p/dist/p.js")
        d["p/dist/p.js"] = {"owner": "p#build", "dev": st.st_dev, "ino": st.st_ino, "mode": stat.S_IMODE(st.st_mode),
                            "size": st.st_size, "sha256": hashlib.sha256(b"built\n").hexdigest()}   # an older tt-cache's entry
        led.write_text(json.dumps(d))
        self.assertEqual(self.run_p().returncode, 0, "the digest still identifies it")


    def test_same_identity_different_bytes_is_kept(self):
        """a write through an already-writable shared memory map changes the bytes without moving size, mtime, ctime or inode:
        the identity matches, only the digest tells - such a file is the user's and is never deleted"""
        self.assertEqual(self.run_p().returncode, 0)
        f = self.t.root / "p/dist/p.js"
        import mmap
        with open(f, "r+b") as fh, mmap.mmap(fh.fileno(), 0) as m:
            m[0:5] = b"MINE!"
            m.flush()
        led = self.t.gen / "local/node_modules/state/created.json"
        d = json.loads(led.read_text())
        st = os.stat(f)
        d["p/dist/p.js"].update(dev=st.st_dev, ino=st.st_ino, mode=stat.S_IMODE(st.st_mode), size=st.st_size,
                                mtime_ns=st.st_mtime_ns, ctime_ns=st.st_ctime_ns)   # the identity did not move
        led.write_text(json.dumps(d))
        r = self.run_p()
        self.assertEqual(r.returncode, 1, "kept (not deleted), so the build's `test ! -e` fails")
        self.assertEqual(f.read_bytes(), b"MINE!\n")

    def test_an_entry_without_a_digest_is_not_tts(self):
        self.assertEqual(self.run_p().returncode, 0)
        led = self.t.gen / "local/node_modules/state/created.json"
        d = json.loads(led.read_text())
        del d["p/dist/p.js"]["sha256"]                                   # the identity-only entry of the previous tt-cache
        led.write_text(json.dumps(d))
        self.assertEqual(self.run_p().returncode, 1, "kept: without a digest tt-cache cannot prove it is still its file")
        self.assertTrue((self.t.root / "p/dist/p.js").exists())


class P5_ContentDigests(unittest.TestCase):
    """the ledger's digests: reflinked copies (copy-local on btrfs / XFS) are hashed once per identical extent map, and a copy whose
    bytes changed - even only in the page cache, through a shared memory map - never shares its twin's digest when synced"""

    def setUp(self):
        base = Path(os.environ.get("TT_CACHE_TEST_REFLINK_DIR") or Path.home() / ".cache")
        td = tempfile.TemporaryDirectory(prefix="tt-reflink-", dir=base if base.is_dir() else None)
        self.addCleanup(td.cleanup)
        self.d = Path(td.name)
        self.sm = load_stage()

    def digests(self, rels, sync):
        fd = os.open(self.d, os.O_RDONLY | os.O_DIRECTORY)
        try:
            return self.sm.content_digests(fd, rels, sync=sync)
        finally:
            os.close(fd)

    def test_reflinked_copies(self):
        data = os.urandom(300_000)
        (self.d / "a.dll").write_bytes(data)
        os.sync()
        for n in ("b.dll", "c.dll"):
            if run("cp", "--reflink=always", str(self.d / "a.dll"), str(self.d / n)).returncode != 0:
                self.skipTest("no reflinks on this filesystem")
        (self.d / "small.txt").write_text("x")
        (self.d / "link").symlink_to("a.dll")
        want = hashlib.sha256(data).hexdigest()
        got = self.digests(["a.dll", "b.dll", "c.dll", "small.txt", "link", "missing"], sync=False)
        self.assertEqual({r: d for r, (_, d) in got.items()},
                         {"a.dll": want, "b.dll": want, "c.dll": want, "small.txt": hashlib.sha256(b"x").hexdigest()})
        fd = os.open(self.d, os.O_RDONLY | os.O_DIRECTORY)
        try:
            maps = {n: self.sm.extent_map(os.open(n, os.O_RDONLY, dir_fd=fd), False) for n in ("a.dll", "b.dll")}
        finally:
            os.close(fd)
        if maps["a.dll"] is None or maps["a.dll"] != maps["b.dll"]:
            self.skipTest("the filesystem reports no shared extents")
        import mmap
        with open(self.d / "b.dll", "r+b") as fh, mmap.mmap(fh.fileno(), 0) as m:
            m[0:5] = b"MINE!"                                            # dirty in the page cache only: no msync, no write-back
            got = self.digests(["a.dll", "b.dll", "c.dll"], sync=True)
        self.assertEqual(got["a.dll"][1], want)
        self.assertEqual(got["c.dll"][1], want)
        self.assertEqual(got["b.dll"][1], hashlib.sha256(b"MINE!" + data[5:]).hexdigest())


class P5_GlobMatcher(unittest.TestCase):
    def test_same_answers_as_matching_every_glob(self):
        globs = ["src/A/bin/Release/net10.0/**", "src/A/obj/project.assets.json", "**/dist/**", "x/*/out/**", "top.txt", "a/**/b.c"]
        m = gen.glob_matcher(globs)
        for rel in ["src/A/bin/Release/net10.0/A.dll", "src/A/bin/Release/net9.0/A.dll", "src/A/obj/project.assets.json",
                    "src/A/obj/x.json", "q/dist/z.js", "dist/a", "x/y/out/f", "x/out/f", "top.txt", "top.txtx", "a/b.c", "a/q/r/b.c",
                    "src/B/bin/Release/net10.0/B.dll"]:
            self.assertEqual(m(rel), any(gen.glob_re(g).fullmatch(rel) for g in globs), rel)


# ------------------------------------------------------------------------------------------------ phase 5: Umbraco findings
CFG_SLN = SLN + (
    'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Tool", "Tool\\Tool.csproj", "{55555555-5555-5555-5555-555555555555}"\nEndProject\n'
    'Global\n'
    '\tGlobalSection(SolutionConfigurationPlatforms) = preSolution\n'
    '\t\tDebug|Any CPU = Debug|Any CPU\n\t\tRelease|Any CPU = Release|Any CPU\n\t\tRelease|x64 = Release|x64\n'
    '\tEndGlobalSection\n'
    '\tGlobalSection(ProjectConfigurationPlatforms) = postSolution\n'
    + "".join(f'\t\t{{{g}}}.{c}.ActiveCfg = Release|Any CPU\n\t\t{{{g}}}.{c}.Build.0 = Release|Any CPU\n'
              for g in ("11111111-1111-1111-1111-111111111111", "22222222-2222-2222-2222-222222222222")
              for c in ("Debug|Any CPU", "Release|Any CPU", "Release|x64"))
    # Tool: built in Debug and for x64 only, NOT in Release|Any CPU (what `dotnet build -c Release` uses)
    + '\t\t{55555555-5555-5555-5555-555555555555}.Debug|Any CPU.ActiveCfg = Debug|Any CPU\n'
      '\t\t{55555555-5555-5555-5555-555555555555}.Debug|Any CPU.Build.0 = Debug|Any CPU\n'
      '\t\t{55555555-5555-5555-5555-555555555555}.Release|Any CPU.ActiveCfg = Release|Any CPU\n'
      '\t\t{55555555-5555-5555-5555-555555555555}.Release|x64.ActiveCfg = Release|Any CPU\n'
      '\t\t{55555555-5555-5555-5555-555555555555}.Release|x64.Build.0 = Release|Any CPU\n'
    '\tEndGlobalSection\nEndGlobal\n')


class P5_SolutionConfigurationMapping(unittest.TestCase):
    """finding 1 (Umbraco): a member the solution's configuration mapping does not build in Release is not built by
    `dotnet build -c Release`, so the solution task must not expect its outputs (nor give it a task of its own)"""

    def test_sln_build_lines_decide_membership(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "All.sln"
            p.write_text(CFG_SLN)
            self.assertEqual(gen.sln_projects(p), ["Svc/Svc.csproj", "Svc.Tests/Svc.Tests.csproj"])
            self.assertEqual(gen.sln_excluded(p), ["Tool/Tool.csproj"])
            self.assertIn("Tool/Tool.csproj", gen.sln_projects(p, "Debug"))
            p.write_text(SLN)                                    # no mapping at all: MSBuild builds every member
            self.assertEqual(gen.sln_projects(p), ["Svc/Svc.csproj", "Svc.Tests/Svc.Tests.csproj"])
            self.assertEqual(gen.sln_excluded(p), [])

    def test_default_platform_is_any_cpu_then_mixed_then_first(self):
        sec = "GlobalSection(SolutionConfigurationPlatforms) = preSolution\n%sEndGlobalSection\n"
        self.assertEqual(gen.sln_platform(sec % "Release|x64 = Release|x64\nRelease|Any CPU = Release|Any CPU\n", "Release")[0], "Any CPU")
        self.assertEqual(gen.sln_platform(sec % "Release|x64 = R\nRelease|Mixed Platforms = R\n", "Release")[0], "Mixed Platforms")
        self.assertEqual(gen.sln_platform(sec % "Release|x64 = R\nRelease|x86 = R\n", "Release")[0], "x64")

    def test_slnx_build_filters(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "All.slnx"
            p.write_text('<Solution>'
                         '<Project Path="A/A.csproj" />'
                         '<Project Path="B/B.csproj"><Build Solution="Release|*" Project="false" /></Project>'
                         '<Project Path="C/C.csproj"><Build Solution="Debug|*" Project="false" /></Project>'
                         '<Project Path="D/D.csproj"><Build Project="false" /></Project>'
                         '<Project Path="E/E.csproj"><Build Solution="*|x64" Project="false" /></Project>'
                         '</Solution>')
            self.assertEqual(gen.sln_projects(p), ["A/A.csproj", "C/C.csproj", "E/E.csproj"])
            self.assertEqual(gen.sln_excluded(p), ["B/B.csproj", "D/D.csproj"])
            self.assertEqual(gen.sln_projects(p, "Debug"), ["A/A.csproj", "B/B.csproj", "E/E.csproj"])

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_an_excluded_member_gets_no_task_and_no_expected_outputs(self):
        files = {"package.json": '{"name":"root","private":true}', "turboturbo.toml": '[dotnet]\nsolution = "All.sln"\n',
                 "All.sln": CFG_SLN, "Db/Db.sqlproj": "<Project />",
                 "Svc/Svc.csproj": NETLIB % ("", ""), "Svc/C.cs": "class C{}", "Svc/packages.lock.json": EMPTY_LOCK,
                 "Svc.Tests/Svc.Tests.csproj": NETLIB % ("<IsTestProject>true</IsTestProject>",
                                                         '<ItemGroup><ProjectReference Include="../Svc/Svc.csproj" /></ItemGroup>'),
                 "Svc.Tests/T.cs": "class T{}", "Svc.Tests/packages.lock.json": EMPTY_LOCK,
                 "Tool/Tool.csproj": NETLIB % ("", ""), "Tool/T.cs": "class T{}", "Tool/packages.lock.json": EMPTY_LOCK}
        r = temp_repo(self, files)
        ctx = gen.Ctx(r)
        out = gen.generate(ctx, with_lock=False)
        self.assertEqual(ctx.errors, [])
        man = json.loads(out["manifest.json"])
        self.assertNotIn("dotnet-tool", man["projects"], "not built in Release: no task of its own")
        sln = man["projects"]["dotnet-sln-all"]
        self.assertFalse([o for o in sln["outputs"]["build"] if o.startswith("Tool/")], sln["outputs"])
        self.assertNotIn("Tool", sln["dirs"])
        self.assertNotIn("Tool", out["All.slnf"])
        self.assertTrue(any("Tool/Tool.csproj not built in configuration Release" in x for x in ctx.report), ctx.report)
        # referenced by a built project: MSBuild builds it anyway, so it is absorbed and its outputs ARE expected
        files["Svc/Svc.csproj"] = NETLIB % ("", '<ItemGroup><ProjectReference Include="../Tool/Tool.csproj" /></ItemGroup>')
        r = temp_repo(self, files)
        ctx = gen.Ctx(r)
        man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertIn("Tool", man["projects"]["dotnet-sln-all"]["dirs"])
        self.assertTrue([o for o in man["projects"]["dotnet-sln-all"]["outputs"]["build"] if o.startswith("Tool/")])


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class P5_TemplateSourcesAreLeftOut(unittest.TestCase):
    """finding 2 (Umbraco): a `dotnet new` template's source project (placeholders, unrestorable) gets no task, with a reason"""

    TMPL = ('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>DOTNET_VERSION_FROM_TEMPLATE</TargetFramework>'
            '</PropertyGroup></Project>')

    def test_a_template_source_outside_the_solution_gets_no_task(self):
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}',
                             "App/App.csproj": NETLIB % ("", ""), "App/packages.lock.json": EMPTY_LOCK, "App/A.cs": "class A{}",
                             "templates/MyApp/MyApp.csproj": self.TMPL,
                             "templates/MyApp/.template.config/template.json": '{"identity": "x"}',
                             "templates/Nested/.template.config/template.json": '{"identity": "y"}',
                             "templates/Nested/src/Inner/Inner.csproj": self.TMPL})
        ctx = gen.Ctx(r)
        man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertEqual(ctx.errors, [])
        self.assertEqual(sorted(k for k in man["projects"] if k.startswith("dotnet-")), ["dotnet-app"])
        rep = "\n".join(ctx.report)
        self.assertIn("left out: templates/MyApp/MyApp.csproj is the source of a `dotnet new` template "
                      "(templates/MyApp/.template.config/template.json)", rep)
        self.assertIn("templates/Nested/src/Inner/Inner.csproj", rep)
        self.assertIsNone(gen.template_source(ctx, r / "App" / "App.csproj"))

    def test_a_template_source_the_solution_builds_is_kept(self):
        sln = ('Microsoft Visual Studio Solution File, Format Version 12.00\n'
               'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "T", "tpl\\T.csproj", "{11111111-1111-1111-1111-111111111111}"\nEndProject\n')
        r = temp_repo(self, {"package.json": '{"name":"root","private":true}', "turboturbo.toml": '[dotnet]\nsolution = "All.sln"\n',
                             "All.sln": sln, "tpl/T.csproj": NETLIB % ("", ""), "tpl/packages.lock.json": EMPTY_LOCK,
                             "tpl/.template.config/template.json": "{}", "tpl/T.cs": "class T{}"})
        ctx = gen.Ctx(r)
        man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertEqual(ctx.errors, [])
        self.assertIn("tpl", man["projects"]["dotnet-sln-all"]["dirs"])


class P5_IncludeResolution(unittest.TestCase):
    """finding 3 (Umbraco): an Include of `$(Prop)` / `@(Item)` used to make the WHOLE repo an input, so any tracked .env in a
    frontend dir refused the solution.  Resolved Includes scope the secret rule to what the project really takes."""

    def mk(self, proj, extra=None):
        td = tempfile.TemporaryDirectory(prefix="tt-inc-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        write_tree(r, {"App/App.csproj": proj, **(extra or {})})
        return gen.Ctx(r), r / "App", [r / "App" / "App.csproj"] + [r / k for k in (extra or {}) if k.endswith((".props", ".targets"))]

    def test_property_includes_resolve_with_evaluated_values(self):
        ctx, pdir, files = self.mk('<Project><PropertyGroup><S>schema.json</S></PropertyGroup>'
                                   '<ItemGroup><Content Include="$(S)" /><None Include="$(Shared)/cfg/*.json" /></ItemGroup></Project>')
        need = set()
        specs, unres = gen.declared_specs(ctx, pdir, files, None, None, need)
        self.assertTrue(unres)
        self.assertEqual(need, {"s", "shared"})
        specs, unres = gen.declared_specs(ctx, pdir, files, None, {"s": ["schema.json"], "shared": ["../Common"]})
        self.assertFalse(unres)
        self.assertEqual(specs, ["App/schema.json", "Common/cfg/*.json"])
        # two inner builds with different values: both are inputs
        specs, _ = gen.declared_specs(ctx, pdir, files, None, {"s": ["a.json", "b.json"], "shared": ["../Common"]})
        self.assertIn("App/a.json", specs)
        self.assertIn("App/b.json", specs)

    def test_item_references_follow_their_declarations(self):
        ctx, pdir, files = self.mk('<Project><ItemGroup><_C Include="**\\*.cshtml" /><_F Include="@(_C->\'%(FullPath)\')" />'
                                   '<AdditionalFiles Include="@(_F)" /><Content Include="@(Content)" /></ItemGroup></Project>')
        specs, unres = gen.declared_specs(ctx, pdir, files)
        self.assertFalse(unres)
        self.assertEqual(specs, ["App/**/*.cshtml"])

    def test_what_cannot_be_followed_stays_unresolved(self):
        cases = ['<Content Include="@(Made)" /></ItemGroup><Target Name="T"><X><Output TaskParameter="Y" ItemName="Made" /></X>'
                 '</Target><ItemGroup>',                                              # created by a task
                 '<Content Include="@(Nowhere)" />',                                   # declared elsewhere (SDK, a target file)
                 '<Content Include="@(_C->\'%(RootDir)x/%(Filename).env\')" /><_C Include="a.txt" />',   # a path transform
                 '<Content Include="%(Foo.Identity)" />',
                 '<_A Include="@(_B)" /><_B Include="@(_A)" /><Content Include="@(_A)" />']   # a cycle
        for c in cases:
            with self.subTest(c=c):
                ctx, pdir, files = self.mk(f'<Project><ItemGroup>{c}</ItemGroup></Project>')
                self.assertTrue(gen.declared_specs(ctx, pdir, files, None, {})[1])
        ctx, pdir, files = self.mk('<Project><ItemGroup><Content Include="$(A)" /></ItemGroup></Project>')
        self.assertTrue(gen.declared_specs(ctx, pdir, files, None, {"a": ["$(B)/x"]})[1], "a value naming a property again")

    def test_nuget_path_properties_are_package_content(self):
        ctx, pdir, files = self.mk('<Project><ItemGroup><PackageReference Include="Some.Tool" GeneratePathProperty="true" />'
                                   '<None Include="$(PkgSome_Tool)\\tasks\\**" /></ItemGroup></Project>')
        out = []
        specs, unres = gen.declared_specs(ctx, pdir, files, out)
        self.assertEqual((specs, unres, out), ([], False, []))

    def test_pkg_prefix_and_multiple_paths_do_not_hide_secrets(self):
        ctx, pdir, files = self.mk('<Project><ItemGroup><None Include="$(PkgConfig)" /></ItemGroup></Project>')
        self.assertTrue(gen.declared_specs(ctx, pdir, files)[1])
        self.assertEqual(gen.declared_specs(ctx, pdir, files, None, {"pkgconfig": ["first.txt;../web/.env"]}),
                         (["App/first.txt", "web/.env"], False))

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_a_frontend_env_beside_a_resolved_project_no_longer_refuses_it_but_an_included_one_does(self):
        proj = NETLIB % ("<S>schema.json</S>", '<ItemGroup><Content Include="$(S)" /><None Include="$(Cfg)" /></ItemGroup>')
        files = {"package.json": '{"name":"root","private":true}', "App/App.csproj": proj.replace("<S>", "<Cfg>../web/settings.txt</Cfg><S>"),
                 "App/A.cs": "class A{}", "App/schema.json": "{}", "App/packages.lock.json": EMPTY_LOCK,
                 "web/.env": "API_TOKEN=x\n", "web/settings.txt": "x"}
        r = temp_repo(self, files)
        gen_into(self, r)
        man = json.loads((r / ".turboturbo/manifest.json").read_text())
        self.assertFalse(man["projects"]["dotnet-app"]["unresolvedInclude"])
        unc, _ = uncached_after_taint(self, r)
        self.assertNotIn("@tt-cache/dotnet-app#build", unc, "web/.env is no input of App")
        # the project DOES include it: still refused
        files["App/App.csproj"] = proj.replace("<S>", "<Cfg>../web/.env</Cfg><S>")
        r = temp_repo(self, files)
        gen_into(self, r)
        unc, _ = uncached_after_taint(self, r)
        self.assertIn("web/.env", unc.get("@tt-cache/dotnet-app#build", ""))



def slnx_dotnet():
    """a dotnet that builds .slnx (SDK 10+): the one on PATH, else a mise install; None if there is none"""
    cands = []
    if shutil.which("dotnet"):
        cands.append(shutil.which("dotnet"))
    mise = Path.home() / ".local/share/mise/installs/dotnet"
    if mise.is_dir():
        cands += sorted(str(d / "dotnet") for d in mise.iterdir() if re.fullmatch(r"1\d\.\d+\.\d+", d.name))
    for c in cands:
        r = run(c, "--version")
        if r.returncode == 0 and int(r.stdout.strip().split(".")[0]) >= 10:
            return c
    return None


SLNX_PLAT = ('<Solution><Configurations>%s</Configurations>'
             '<Project Path="A/A.csproj" />'
             '<Project Path="B/B.csproj"><Build Solution="*|x64" Project="false" /></Project>'
             '<Project Path="C/C.csproj"><Build Solution="Debug|*" Project="false" /></Project>'
             '<Project Path="D/D.csproj"><Build Solution="*|ARM64" Project="false" /></Project>'
             '</Solution>')


class P5b_SlnxPlatform(unittest.TestCase):
    """blocker 1: an .slnx whose only platform is x64 builds Release|x64, so `<Build Solution="*|x64" Project="false" />` leaves
    the member out; tt-cache assumed Any CPU and expected its outputs.  The platform the SDK selects: the listed platforms sorted
    (ordinal, ignoring case), then Any CPU, else Mixed Platforms, else the first (measured with SDK 10.0.400)"""

    CASES = {"": ["A", "B", "C", "D"],                                                    # none listed: Any CPU
             '<Platform Name="x64" />': ["A", "C", "D"],
             '<BuildType Name="Release" /><Platform Name="x86" /><Platform Name="x64" />': ["A", "C", "D"],   # sorted: x64 first
             '<Platform Name="x86" /><Platform Name="ARM64" />': ["A", "B", "C"],               # ARM64 sorts first
             '<Platform Name="x64" /><Platform Name="Any CPU" />': ["A", "B", "C", "D"]}

    def test_selected_platform_decides_membership(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "All.slnx"
            for confs, built in self.CASES.items():
                with self.subTest(confs=confs):
                    p.write_text(SLNX_PLAT % confs)
                    self.assertEqual(gen.sln_projects(p), [f"{x}/{x}.csproj" for x in built])
                    self.assertEqual(gen.sln_excluded(p), [f"{x}/{x}.csproj" for x in "ABCD" if x not in built])
            p.write_text(SLNX_PLAT % '<Platform Name="x64" />')
            self.assertEqual(gen.sln_projects(p, "Debug"), ["A/A.csproj", "D/D.csproj"], "Debug-only exclusion applies in Debug")

    def test_matches_msbuild(self):
        dn = slnx_dotnet()
        if not dn:
            self.skipTest("no SDK 10+ dotnet")
        with tempfile.TemporaryDirectory(prefix="tt-slnx-") as td:
            r = Path(td)
            for x in "ABCD":
                write_tree(r, {f"{x}/{x}.csproj": '<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>net10.0'
                                                  '</TargetFramework></PropertyGroup><Target Name="Say" AfterTargets="Build">'
                                                  f'<Message Importance="high" Text="BUILT-{x}" /></Target></Project>',
                               f"{x}/{x}.cs": f"class {x}{{}}"})
            env = dict(os.environ, DOTNET_CLI_TELEMETRY_OPTOUT="1", DOTNET_NOLOGO="1", DOTNET_ROOT=str(Path(dn).parent),
                       PATH=f"{Path(dn).parent}:{os.environ.get('PATH', '')}")
            for i, (confs, built) in enumerate(self.CASES.items()):
                with self.subTest(confs=confs):
                    (r / f"S{i}.slnx").write_text(SLNX_PLAT % confs)
                    res = run(dn, "build", f"S{i}.slnx", "-c", "Release", "-nodeReuse:false", cwd=r, env=env)
                    self.assertEqual(res.returncode, 0, res.stdout[-2000:])
                    self.assertEqual(sorted(set(re.findall(r"BUILT-([A-D])", res.stdout))), built)
                    self.assertEqual(gen.sln_projects(r / f"S{i}.slnx"), [f"{x}/{x}.csproj" for x in built])


class P5b_TargetTimeProperties(unittest.TestCase):
    """blocker 2: `Cfg=settings.txt` at evaluation, set to ../web/.env inside a target before that target's `Include="$(Cfg)"`:
    the evaluated value proves nothing for an Include evaluated when the target runs"""

    def specs(self, body, props):
        td = tempfile.TemporaryDirectory(prefix="tt-inc-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        write_tree(r, {"App/App.csproj": f"<Project>{body}</Project>"})
        return gen.declared_specs(gen.Ctx(r), r / "App", [r / "App" / "App.csproj"], None, props)

    EVAL = "<PropertyGroup><Cfg>settings.txt</Cfg><S>schema.json</S></PropertyGroup>"
    RESET = '<Target Name="Pick" BeforeTargets="Build"><PropertyGroup><Cfg>../web/.env</Cfg></PropertyGroup>%s</Target>'
    PROPS = {"cfg": ["settings.txt"], "s": ["schema.json"], "outdir": ["bin/"]}

    def test_an_include_in_a_target_after_the_property_changes_is_unresolved(self):
        self.assertEqual(self.specs(self.EVAL + self.RESET % '<ItemGroup><None Include="$(Cfg)" /></ItemGroup>', self.PROPS)[1], True)
        # set by a task output, or in another target
        self.assertTrue(self.specs(self.EVAL + '<Target Name="A"><CreateProperty Value="../web/.env"><Output TaskParameter="Value" '
                                   'PropertyName="Cfg" /></CreateProperty></Target><Target Name="B"><ItemGroup>'
                                   '<None Include="$(Cfg)" /></ItemGroup></Target>', self.PROPS)[1])
        # an item reference into a target-scope item
        self.assertTrue(self.specs(self.EVAL + self.RESET % '<ItemGroup><_X Include="$(Cfg)" /><None Include="@(_X)" /></ItemGroup>',
                                   self.PROPS)[1])
        # a name no scanned file sets at evaluation (SDK-defined: a target may change it too)
        self.assertTrue(self.specs(self.EVAL + '<Target Name="T"><ItemGroup><None Include="$(OutDir)x.json" /></ItemGroup></Target>',
                                   self.PROPS)[1])

    def test_what_a_target_cannot_change_still_resolves(self):
        # an evaluation-time Include took its value before any target ran
        self.assertEqual(self.specs(self.EVAL + '<ItemGroup><None Include="$(Cfg)" /></ItemGroup>' + self.RESET % "", self.PROPS),
                         (["App/settings.txt"], False))
        # in a target, a property no target changes
        self.assertEqual(self.specs(self.EVAL + self.RESET % '<ItemGroup><Content Include="$(S)" /></ItemGroup>', self.PROPS),
                         (["App/schema.json"], False))

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_the_frontend_env_set_in_a_target_refuses_the_project_and_an_unrelated_one_does_not(self):
        proj = NETLIB % ("<Cfg>settings.txt</Cfg><S>schema.json</S>", '<ItemGroup><Content Include="$(S)" /></ItemGroup>%s')
        files = {"package.json": '{"name":"root","private":true}', "App/A.cs": "class A{}", "App/schema.json": "{}",
                 "App/settings.txt": "x", "App/packages.lock.json": EMPTY_LOCK, "web/.env": "API_TOKEN=x\n",
                 "App/App.csproj": proj % (self.RESET % '<ItemGroup><None Include="$(Cfg)" /></ItemGroup>')}
        r = temp_repo(self, files)
        gen_into(self, r)
        man = json.loads((r / ".turboturbo/manifest.json").read_text())
        self.assertTrue(man["projects"]["dotnet-app"]["unresolvedInclude"])
        unc, _ = uncached_after_taint(self, r)
        self.assertIn("web/.env", unc.get("@tt-cache/dotnet-app#build", ""))
        # the target only uses a property it does not change: web/.env is no input
        files["App/App.csproj"] = proj % (self.RESET % '<ItemGroup><None Include="$(S)" /></ItemGroup>')
        r = temp_repo(self, files)
        gen_into(self, r)
        man = json.loads((r / ".turboturbo/manifest.json").read_text())
        self.assertFalse(man["projects"]["dotnet-app"]["unresolvedInclude"])
        unc, _ = uncached_after_taint(self, r)
        self.assertNotIn("@tt-cache/dotnet-app#build", unc)


STAMP_TARGET = ('<Target Name="RunnerBuildStamp" BeforeTargets="CoreCompile"><ItemGroup>'
                '<Compile Include="$(MSBuildUserExtensionsPath)/BuildStamp.cs" /></ItemGroup></Target>')


class P5c_TargetTimeExternalInputs(unittest.TestCase):
    """blocker (5f701ad): a target-time `<Compile Include="$(MSBuildUserExtensionsPath)/BuildStamp.cs" />` became an unresolved
    Include, so the project fell back to the checkout-wide secret scan and stayed cacheable.  That fallback only covers files inside
    the checkout: BuildStamp.cs lives outside it and changes App.dll.  Every value such a property can have at target time is
    checked; an outside one, or one that cannot be known, makes the project (and a solution building it) uncached"""

    UE = "/home/runner/.local/share/Microsoft\\MSBuild"           # MSBuild's own default mixes separators

    def specs(self, body, props, extra=None):
        td = tempfile.TemporaryDirectory(prefix="tt-inc-")
        self.addCleanup(td.cleanup)
        r = Path(td.name).resolve()
        write_tree(r, {"App/App.csproj": f"<Project>{body}</Project>", **(extra or {})})
        out, unc, need = [], [], set()
        gen.declared_specs(gen.Ctx(r), r / "App", [r / "App" / "App.csproj"], None, None, need)
        specs, unres = gen.declared_specs(gen.Ctx(r), r / "App", [r / "App" / "App.csproj"], out, props, None, unc)
        return specs, unres, out, unc, need

    def test_a_known_outside_value_is_reported_outside(self):
        specs, unres, out, unc, need = self.specs(STAMP_TARGET, {"msbuilduserextensionspath": [self.UE]})
        self.assertIn("msbuilduserextensionspath", need, "the first pass asks for the target-time name's evaluated value")
        self.assertTrue(unres)
        self.assertEqual(out, ["/home/runner/.local/share/Microsoft/MSBuild/BuildStamp.cs"])
        self.assertEqual(unc, [])
        # through a target-scope item, and via ../ out of the repository
        _, _, out, _, _ = self.specs('<Target Name="T"><ItemGroup><_S Include="$(MSBuildUserExtensionsPath)/x.cs" />'
                                     '<Compile Include="@(_S)" /></ItemGroup></Target>', {"msbuilduserextensionspath": [self.UE]})
        self.assertEqual(out, ["/home/runner/.local/share/Microsoft/MSBuild/x.cs"])
        _, _, out, _, _ = self.specs('<Target Name="T"><ItemGroup><Compile Include="$(Up)/x.cs" /></ItemGroup></Target>',
                                     {"up": ["../../.."]})
        self.assertEqual(len(out), 1)

    def test_mixed_alias_checks_every_declaration_in_either_order(self):
        local = "$(IntermediateOutputPath)Optional.cs"
        props = {"intermediateoutputpath": ["obj/"], "msbuilduserextensionspath": ["/opt/runner"]}
        for external in ("$(MSBuildUserExtensionsPath)/BuildStamp.cs", "/opt/runner/BuildStamp.cs"):
            for first, second in ((local, external), (external, local)):
                with self.subTest(first=first, second=second):
                    body = (f'<Target Name="T"><ItemGroup><_Stamp Include="{first}" /><_Stamp Include="{second}" />'
                            '<Compile Include="@(_Stamp)" /></ItemGroup></Target>')
                    _, unresolved, outside, _, need = self.specs(body, props)
                    self.assertTrue(unresolved)
                    self.assertIn("/opt/runner/BuildStamp.cs", outside)
                    if "$(" in external:
                        self.assertIn("msbuilduserextensionspath", need)

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_mixed_alias_disables_project_and_solution_cache(self):
        stamp = ('<Target Name="RunnerBuildStamp" BeforeTargets="CoreCompile"><ItemGroup>'
                 '<_Stamp Include="$(IntermediateOutputPath)Optional.cs" Condition="Exists(&apos;$(IntermediateOutputPath)Optional.cs&apos;)" />'
                 '<_Stamp Include="$(MSBuildUserExtensionsPath)/BuildStamp.cs" />'
                 '<Compile Include="@(_Stamp)" /></ItemGroup></Target>')
        with tempfile.TemporaryDirectory(prefix="tt-ext-") as td:
            for solution, name in ((False, "dotnet-app"), (True, "dotnet-sln-all")):
                with self.subTest(solution=solution):
                    man, _ = self.repo(Path(td).resolve(), solution, stamp)
                    self.assertIn("BuildStamp.cs", man["projects"][name]["uncached"].get("build", ""))

    def test_values_a_target_assigns_are_checked_too(self):
        ev = "<PropertyGroup><Cfg>settings.txt</Cfg></PropertyGroup>"
        tgt = '<Target Name="T"><PropertyGroup><Cfg>%s</Cfg></PropertyGroup><ItemGroup><Compile Include="$(Cfg)" /></ItemGroup></Target>'
        _, unres, out, unc, _ = self.specs(ev + tgt % "/opt/ext/Stamp.cs", {"cfg": ["settings.txt"]})
        self.assertEqual((unres, out, unc), (True, ["/opt/ext/Stamp.cs"], []))
        # the assigned value names another property, evaluated outside
        _, _, out, unc, need = self.specs(ev + tgt % "$(MSBuildUserExtensionsPath)/Stamp.cs",
                                          {"cfg": ["settings.txt"], "msbuilduserextensionspath": [self.UE]})
        self.assertIn("msbuilduserextensionspath", need)
        self.assertEqual((out, unc), (["/home/runner/.local/share/Microsoft/MSBuild/Stamp.cs"], []))
        # a self-reference appends to the earlier value
        _, _, out, _, _ = self.specs(ev + tgt % "$(Cfg);/opt/ext/b.cs", {"cfg": ["settings.txt"]})
        self.assertEqual(out, ["/opt/ext/b.cs"])

    def test_inside_values_keep_the_checkout_wide_fallback(self):
        # the existing target-time .env case: inside the checkout, unresolved (the secret scan covers it), not uncached here
        ev = "<PropertyGroup><Cfg>settings.txt</Cfg></PropertyGroup>"
        _, unres, out, unc, _ = self.specs(ev + P5b_TargetTimeProperties.RESET % '<ItemGroup><None Include="$(Cfg)" /></ItemGroup>',
                                           {"cfg": ["settings.txt"]})
        self.assertEqual((unres, out, unc), (True, [], []))
        # an SDK-defined name whose evaluated value is inside the project
        _, unres, out, unc, _ = self.specs('<Target Name="T"><ItemGroup><Compile Include="$(IntermediateOutputPath)Gen.cs" />'
                                           '</ItemGroup></Target>', {"intermediateoutputpath": ["obj/Release/net9.0/"]})
        self.assertEqual((unres, out, unc), (True, [], []))

    def test_unknown_values_are_uncertain(self):
        cases = {"task output": ('<Target Name="T"><CreateProperty Value="/opt/x"><Output TaskParameter="Value" PropertyName="Ext" />'
                                 '</CreateProperty><ItemGroup><Compile Include="$(Ext)/a.cs" /></ItemGroup></Target>', {"ext": [""]}),
                 "value naming a property again": ('<Target Name="T"><ItemGroup><Compile Include="$(A)" /></ItemGroup></Target>',
                                                   {"a": ["$(B)/x.cs"]}),
                 "target value from a task output": ('<Target Name="T"><CreateProperty Value="/opt"><Output TaskParameter="Value" '
                                                     'PropertyName="Base" /></CreateProperty><PropertyGroup><Cfg>$(Base)/a.cs</Cfg>'
                                                     '</PropertyGroup><ItemGroup><Compile Include="$(Cfg)" /></ItemGroup></Target>',
                                                     {"cfg": [""], "base": [""]}),
                 "item transform in the value": ('<Target Name="T"><PropertyGroup><Cfg>@(X->\'%(FullPath)\')</Cfg></PropertyGroup>'
                                                 '<ItemGroup><Compile Include="$(Cfg)" /></ItemGroup></Target>', {"cfg": [""]}),
                 "no evaluated value": (STAMP_TARGET, None)}
        for name, (body, props) in cases.items():
            with self.subTest(name):
                _, unres, out, unc, _ = self.specs(body, props)
                self.assertTrue(unres)
                self.assertTrue(unc, "a value that cannot be known may lie outside the repository")

    def repo(self, ext, solution, stamp=STAMP_TARGET):
        files = {"package.json": '{"name":"root","private":true}',
                 "App/App.csproj": NETLIB % ("", '<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>' + stamp),
                 "App/A.cs": "class A{}", "App/packages.lock.json": EMPTY_LOCK,
                 "Lib/Lib.csproj": NETLIB % ("", ""), "Lib/L.cs": "class L{}", "Lib/packages.lock.json": EMPTY_LOCK}
        if solution:
            files["All.sln"] = ('Microsoft Visual Studio Solution File, Format Version 12.00\n'
                                'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "App", "App\\App.csproj", '
                                '"{11111111-1111-1111-1111-111111111111}"\nEndProject\n'
                                'Project("{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}") = "Lib", "Lib\\Lib.csproj", '
                                '"{22222222-2222-2222-2222-222222222222}"\nEndProject\n')
            files["turboturbo.toml"] = '[dotnet]\nsolution = "All.sln"\n'
        r = temp_repo(self, files)
        run("git", "-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "x", cwd=r)
        (ext / "BuildStamp.cs").write_text('static class BuildStamp { public const string V = "1"; }\n')
        with mock.patch.dict(os.environ, {"MSBuildUserExtensionsPath": str(ext)}):
            ctx = gen.Ctx(r)
            man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertEqual(ctx.errors, [])
        self.assertEqual(run("git", "status", "--porcelain", cwd=r).stdout, "", "a clean tracked checkout")
        return man, ctx

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_the_runner_build_stamp_makes_the_project_and_the_solution_uncached(self):
        with tempfile.TemporaryDirectory(prefix="tt-ext-") as td:
            ext = Path(td).resolve()
            man, ctx = self.repo(ext, solution=False)
            why = man["projects"]["dotnet-app"]["uncached"].get("build", "")
            self.assertIn(str(ext / "BuildStamp.cs"), why)
            self.assertIn("outside the repository", why)
            self.assertFalse(man["projects"]["dotnet-lib"]["uncached"], "a project without the target stays cacheable")
            self.assertTrue(any("dotnet-app: build is uncached" in w for w in ctx.warnings))
            man, _ = self.repo(ext, solution=True)
            sln = man["projects"]["dotnet-sln-all"]
            self.assertIn("BuildStamp.cs", sln["uncached"].get("build", ""), "the solution build compiles App: uncached as well")
            self.assertTrue(sln["unresolvedInclude"])

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_an_unknowable_target_time_path_is_uncached_with_its_reason(self):
        stamp = ('<Target Name="RunnerBuildStamp" BeforeTargets="CoreCompile"><CreateProperty Value="$(MSBuildUserExtensionsPath)">'
                 '<Output TaskParameter="Value" PropertyName="StampDir" /></CreateProperty><ItemGroup>'
                 '<Compile Include="$(StampDir)/BuildStamp.cs" /></ItemGroup></Target>')
        with tempfile.TemporaryDirectory(prefix="tt-ext-") as td:
            for solution in (False, True):
                with self.subTest(solution=solution):
                    man, _ = self.repo(Path(td).resolve(), solution, stamp)
                    slug = "dotnet-sln-all" if solution else "dotnet-app"
                    why = man["projects"][slug]["uncached"].get("build", "")
                    self.assertIn("$(StampDir)/BuildStamp.cs", why)
                    self.assertIn("value when the target runs is unknown", why)

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_an_inside_target_time_path_stays_cacheable(self):
        stamp = ('<Target Name="Gen" BeforeTargets="CoreCompile"><ItemGroup>'
                 '<Compile Include="$(IntermediateOutputPath)Gen.cs" /></ItemGroup></Target>')
        with tempfile.TemporaryDirectory(prefix="tt-ext-") as td:
            for solution in (False, True):
                with self.subTest(solution=solution):
                    man, _ = self.repo(Path(td).resolve(), solution, stamp)
                    slug = "dotnet-sln-all" if solution else "dotnet-app"
                    self.assertFalse(man["projects"][slug]["uncached"])
                    self.assertTrue(man["projects"][slug]["unresolvedInclude"], "the checkout-wide fallback still applies")


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class P5b_ReferencedTemplateProjects(unittest.TestCase):
    """blocker 3: App references templates/T/Lib/Lib.csproj (buildable, below .template.config/template.json): MSBuild builds Lib
    with App, so Lib (and what it references) must be in the graph; a template nothing references stays out"""

    TMPL = ('<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><TargetFramework>DOTNET_VERSION_FROM_TEMPLATE</TargetFramework>'
            '</PropertyGroup></Project>')

    def files(self, lib_ref="templates/T/Lib/Lib.csproj"):
        ref = '<ItemGroup><ProjectReference Include="../%s" /></ItemGroup>'
        return {"package.json": '{"name":"root","private":true}',
                "App/App.csproj": NETLIB % ("", ref % lib_ref), "App/A.cs": "class A{}", "App/packages.lock.json": EMPTY_LOCK,
                "templates/T/.template.config/template.json": '{"identity": "t"}',
                "templates/T/Lib/Lib.csproj": NETLIB % ("", '<ItemGroup><ProjectReference Include="../Core/Core.csproj" /></ItemGroup>'),
                "templates/T/Lib/L.cs": "class L{}", "templates/T/Lib/packages.lock.json": EMPTY_LOCK,
                "templates/T/Core/Core.csproj": NETLIB % ("", ""), "templates/T/Core/C.cs": "class C{}",
                "templates/T/Core/packages.lock.json": EMPTY_LOCK,
                "templates/T/Orphan/Orphan.csproj": self.TMPL,
                "templates/T/Broken/Broken.csproj": '<Project Sdk="Microsoft.NET.Sdk"><Import Project="nope.props" /></Project>'}

    def test_referenced_template_projects_are_followed_transitively(self):
        r = temp_repo(self, self.files())
        ctx = gen.Ctx(r)
        man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertEqual(ctx.errors, [])
        self.assertEqual(sorted(k for k in man["projects"] if k.startswith("dotnet-")), ["dotnet-app", "dotnet-core", "dotnet-lib"])
        self.assertEqual(man["projects"]["dotnet-app"]["deps"], ["dotnet-lib"])
        self.assertEqual(man["projects"]["dotnet-lib"]["deps"], ["dotnet-core"])
        self.assertIn("dotnet-core", man["projects"]["dotnet-app"]["closure"])
        self.assertFalse(man["projects"]["dotnet-app"]["uncached"])
        rep = "\n".join(ctx.report)
        self.assertIn("kept: templates/T/Lib/Lib.csproj", rep)
        self.assertIn("kept: templates/T/Core/Core.csproj", rep)
        self.assertIn("left out: templates/T/Orphan/Orphan.csproj", rep)
        self.assertIn("left out: templates/T/Broken/Broken.csproj", rep)

    def test_a_referenced_template_that_cannot_be_evaluated_makes_the_consumer_uncached(self):
        r = temp_repo(self, self.files("templates/T/Broken/Broken.csproj"))
        ctx = gen.Ctx(r)
        man = json.loads(gen.generate(ctx, with_lock=False)["manifest.json"])
        self.assertIn("templates/T/Broken/Broken.csproj", man["projects"]["dotnet-app"]["uncached"].get("build", ""))


class P5_FlushAndDigestMemo(unittest.TestCase):
    """the compile-cache entries are written after the build, in parallel (dncache.py flush), from the snapshots the C# Save task
    leaves in state/dncache/pending; digest sharing is scoped to the current build"""

    def setUp(self):
        self.dn = load_dncache()
        td = tempfile.TemporaryDirectory(prefix="tt-p5f-")
        self.addCleanup(td.cleanup)
        self.r = Path(td.name)
        self.gen = self.r / ".turboturbo"

    def pending(self, key, files):
        d = self.gen / "local/node_modules/state/dncache/pending" / key
        d.mkdir(parents=True)
        for n, data in files.items():
            if data is not None:
                (d / n).write_bytes(data)
        (d / "manifest.json").write_text(json.dumps({"key": key, "node": "project", "spool": True,
                                                     "files": {n: (None if v is None else True) for n, v in files.items()},
                                                     "names": {n: f"{n}.dll" for n, v in files.items() if v is not None}}))
        return d

    def test_flush_writes_verifiable_entries_and_repairs_corruption(self):
        import zipfile
        local = self.gen / ".dncache"
        k1, k2 = "a" * 64, "b" * 64
        self.pending(k1, {"0-OutputAssembly": b"dll", "1-OutputRefAssembly": b"ref", "2-DocumentationFile": None})
        (self.gen / "local/node_modules/state/dncache/pending" / ("c" * 64)).mkdir()                 # incomplete (no manifest): ignored
        self.pending(k2, {"0-OutputAssembly": b"x"})
        (local / k2[:2]).mkdir(parents=True)
        (local / k2[:2] / f"{k2}.zip").write_bytes(b"existing")
        self.assertEqual(self.dn.flush(self.gen), [])
        with zipfile.ZipFile(local / k1[:2] / f"{k1}.zip") as z:
            m = json.loads(z.read("manifest.json"))
            self.assertEqual(m["key"], k1)
            self.assertEqual(m["files"], {"0-OutputAssembly": hashlib.sha256(b"dll").hexdigest(),
                                          "1-OutputRefAssembly": hashlib.sha256(b"ref").hexdigest(), "2-DocumentationFile": None})
            self.assertEqual(z.read("0-OutputAssembly"), b"dll")
        with zipfile.ZipFile(local / k2[:2] / f"{k2}.zip") as z:
            self.assertEqual(z.read("0-OutputAssembly"), b"x")
        self.assertEqual(self.dn.stats(self.gen)["saved"], 2)
        self.assertEqual(self.dn.stats(self.gen)["queued"], 2)
        self.assertFalse((self.gen / "local/node_modules/state/dncache/pending").exists(), "snapshots are removed")
        self.assertEqual(self.dn.scan([str(local / k1[:2] / f"{k1}.zip")]), 0, "the upload scan reads the format")

    def test_local_only_entry_is_counted_without_an_upload(self):
        key = "a" * 64
        d = self.pending(key, {"0-OutputAssembly": b"data"})
        m = d / "manifest.json"
        m.write_text(json.dumps({**json.loads(m.read_text()), "spool": False, "local": str(self.r / "untrusted")}))
        self.assertEqual(self.dn.flush(self.gen), [])
        self.assertFalse((self.r / "untrusted").exists())
        self.assertTrue((self.gen / ".dncache" / "aa" / f"{key}.zip").is_file())
        self.assertEqual(self.dn.stats(self.gen)["queued"], 0)
        self.assertEqual(self.dn.stats(self.gen)["saved"], 1)
        write_tree(self.r, {".turboturbo/.turbo/runs/1.json": json.dumps({"tasks": []})})
        self.assertIn("1 new entry (local only)", run("bash", str(REPO / "bin/tt-cache"), "summary", cwd=self.r).stdout)

    def test_a_bad_snapshot_is_a_save_error_not_a_failure(self):
        d = self.pending("d" * 64, {"0-OutputAssembly": b"dll"})
        (d / "0-OutputAssembly").unlink()
        self.pending("e" * 64, {"../x": b"dll"})
        errs = self.dn.flush(self.gen)
        self.assertEqual(len(errs), 2, errs)
        s = self.dn.stats(self.gen)
        self.assertEqual(s["nodes"], 0, "flush is not a project build")
        self.assertEqual(len([e for e in s["errors"] if e.startswith("save-error")]), 2, s["errors"])
        self.assertFalse((self.r / "x").exists())

    def test_the_build_step_flushes_after_dotnet_build_whatever_its_result(self):
        self.assertIn("flush", gen.COMPILE_CACHE_FLUSH)
        self.assertIn('[ -z "$DNC" ] ||', gen.COMPILE_CACHE_FLUSH, "cache off: nothing to flush")
        self.assertTrue(gen.COMPILE_CACHE_FLUSH.endswith('|| :; }'), "never fails the build")

    def test_targets_pass_the_digest_dir(self):
        self.assertIn('str(state / "digests")', (REPO / "tt-gen/dncache.py").read_text())
        self.assertIn('DigestDir="$(_TtDncDigests)"', (REPO / "tt-gen/dncache.py").read_text())
        cs = (REPO / "tt-dotnet/TtCompileCache.cs").read_text()
        self.assertIn("path => InRepo(path) ? null : Known(path)", cs, "only files outside the repo are memoised")
        self.assertRegex(cs, r"if \(InRepo\(path\)\)\s+return program\.File\(path\);", "only files outside the repo are memoised")


class P5_SidecarStartsEarly(unittest.TestCase):
    """Only readers may overlap preflight. A requested writer waits for the decisive clean check."""

    def test_sidecar_lifecycle_with_a_fake_server(self):
        """the early start's exports reach turbo; revocation never even starts a writer"""
        td = tempfile.TemporaryDirectory(prefix="tt-sc-")
        self.addCleanup(td.cleanup)
        d = Path(td.name)
        log = d / "calls"
        fake = d / "libexec/tt-cache"
        fake.parent.mkdir()
        fake.write_text(f'''#!/usr/bin/env bash
echo "$2 ${{TT_CACHE_WRITE:-0}} ${{TT_CACHE_TURBO_NAME:-}}" >> {log}
case $2 in start) w=${{TT_CACHE_WRITE:-0}}; c=remote:r,local:rw; [ "$w" = 1 ] && c=remote:rw,local:rw
  echo "export TURBO_CACHE=$c"; echo "export TT_CACHE_TURBO_NAME=n$w" ;; esac
''')
        fake.chmod(0o755)
        t = (REPO / "bin/tt-cache").read_text()
        a = t.index("STARTED_SERVER=0 SIDECAR_PID=")
        b = t.index("decide() {", a)
        c = t.index('  [ -n "$SIDECAR_PID" ] || sidecar_start', t.index("clean-check;"))
        e = t.index("  export TT_CACHE_DEADLINE=", c)
        body = (t[a:b] + 'echo "CHECK $SIDECAR_PID"\n[ "$REVOKE" = 1 ] && export TT_CACHE_WRITE=0\n'
                + t[c:e] + 'echo "USE $TURBO_CACHE $TT_CACHE_TURBO_NAME"\n')
        (d / "gen/local/node_modules/state").mkdir(parents=True)
        for writer, revoke in (("0", "0"), ("1", "0"), ("1", "1")):
            with self.subTest(writer=writer, revoke=revoke):
                log.write_text("")
                w = "0" if revoke == "1" else writer
                cache = "remote:rw" if w == "1" else "remote:r"
                r = run("bash", "-uc", f"GEN={d}/gen STATE={d}/gen/local/node_modules/state\n" + body,
                        env=dict(os.environ, TT_CACHE_WRITE=writer, REVOKE=revoke, TT_CACHE_HOME=td.name))
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertRegex(r.stdout, r"CHECK [0-9]+\n" if writer == "0" else "CHECK \n")
                self.assertIn(f"USE {cache},local:rw n{w}", r.stdout)
                self.assertEqual(log.read_text().splitlines(), [f"start {w} ", f"stop {w} n{w}"])


class P5_OutputDigest(unittest.TestCase):
    def test_digest_covers_only_project_bins_and_changes_with_their_bytes(self):
        r = temp_repo(self, {"App/App.csproj": "<Project/>", "Other/readme": "x"})
        cmd = [sys.executable, "-I", str(REPO / "tt-gen/test/dotnet_outputs.py")]
        self.assertNotEqual(run(*cmd, cwd=r).returncode, 0)
        write_tree(r, {"App/bin/Z": "1", "App/bin/sub/Y": "2", "App/obj/Z": "3", "Other/bin/X": "4"})
        before = run(*cmd, cwd=r)
        self.assertEqual(before.returncode, 0, before.stderr)
        self.assertEqual(before.stdout.splitlines(), [f"{hashlib.sha256(b'1').hexdigest()}  App/bin/Z",
                                                      f"{hashlib.sha256(b'2').hexdigest()}  App/bin/sub/Y"])
        (r / "App/bin/Z").write_text("2")
        self.assertNotEqual(run(*cmd, cwd=r).stdout, before.stdout)


class P6_TrackedCompilerOutputs(unittest.TestCase):
    """a local `tt-cache run` never lets the compiler write a git-tracked file, with the cache on or off (the builds: dncache_e2e.py
    dev-tracked-*).  CI's checkout is disposable: unchanged"""

    def setUp(self):
        self.dn = load_dncache()
        t = Tree({})
        self.addCleanup(t.close)
        self.t = t
        (t.gen / "local/node_modules/pkgs/sln-a/work/build").mkdir(parents=True)
        t.w("docs/api;1.xml", "x")
        t.w("other.xml", "x")
        run("git", "add", "docs", cwd=t.root)

    def prepare(self, *a, **env):
        e = {k: v for k, v in os.environ.items() if not k.startswith(("TT_", "Custom"))}
        r = run(sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "prepare", "--gen", str(self.t.gen), "--work",
                str(self.t.gen / "local/node_modules/pkgs/sln-a/work/build"), *a, cwd=self.t.root, env=dict(e, **env))
        self.assertEqual(r.returncode, 0, r.stderr)
        return r.stdout.strip()

    def test_marked_for_every_local_run_and_never_in_ci(self):
        f = self.t.gen / "local/node_modules/state/protect-tracked"
        for env in ({}, {"TT_CACHE_DEV": "0"}, {"TT_CACHE_OFF": "1"}, {"TT_CACHE_DNCACHE": "0"}, {"TT_CACHE_WRITE": "1"}):
            gen.mark_protected(self.t.gen, env)
            self.assertTrue(self.dn.protects(self.t.gen), env)
        for env in ({"CI": "true"}, {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"}, {"GITHUB_ACTIONS": "true"}, {"TT_CACHE_VERIFY_COPY": "1"}):
            f.write_text("")
            gen.mark_protected(self.t.gen, env)
            self.assertFalse(self.dn.protects(self.t.gen), env)
        self.assertIn('TT_CACHE_VERIFY_COPY="1"', (REPO / "tt-gen/verify.py").read_text(), "every file of verify's copy is in a new index")

    def test_the_tracked_files_include_the_whole_repository_and_submodules(self):
        sub = self.t.root.parent / f"{self.t.root.name}-sub"
        self.addCleanup(shutil.rmtree, sub, True)
        write_tree(sub, {"Doc.xml": "x"})
        g = ["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "protocol.file.allow=always"]
        for a in (["init", "-q"], ["add", "-A"], ["commit", "-qm", "x"]):
            self.assertEqual(run(*g, *a, cwd=sub).returncode, 0)
        r = run(*g, "submodule", "add", "-q", str(sub), "ext", cwd=self.t.root)
        self.assertEqual(r.returncode, 0, r.stderr)
        root = self.t.root.resolve()
        top, got = self.dn.tracked_files(self.t.gen)
        self.assertEqual(top, str(root))
        self.assertLessEqual({f"{root}/docs/api;1.xml", f"{root}/ext/Doc.xml"}, set(got))
        self.assertNotIn(f"{root}/other.xml", got)
        (root / "below/.turboturbo").mkdir(parents=True)
        self.assertIn(f"{root}/docs/api;1.xml", self.dn.tracked_files(root / "below/.turboturbo")[1], "tt's root is below the git root")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_with_the_cache_off_there_is_a_hook_only_in_a_protected_run(self):
        off = [((), {"TT_CACHE_DNCACHE": "0"}), ((), {"TT_CACHE_OFF": "1"}), (("--cache", "off"), {})]
        for a, env in off:
            t = self.prepare(*a, **env)
            if "TT_CACHE_OFF" in env:                              # the PathMap of a cached run, no check
                self.assertNotIn("<_TtDncTracked>", Path(t).read_text())
            else:
                self.assertEqual(t, "", "CI: as before")
        gen.mark_protected(self.t.gen, {})
        for a, env in off:
            t = Path(self.prepare(*a, **env)).read_text()
            self.assertRegex(t, "<_TtDncOff>.+</_TtDncOff>")
            self.assertIn("<_TtDncState></_TtDncState>", t, "no cache events")
            lst = re.search("<_TtDncTracked>(.+)</_TtDncTracked>", t).group(1)
            self.assertIn(f"{self.t.root.resolve()}/docs/api;1.xml", Path(lst).read_text().split("\0"))
        self.assertIn("<_TtDncOff></_TtDncOff>", Path(self.prepare()).read_text())

    def test_without_the_sdk_the_plain_check_is_used_and_it_refuses_when_git_fails(self):
        gen.mark_protected(self.t.gen, {})
        with tempfile.TemporaryDirectory(prefix="tt-p6-") as td:
            os.symlink(shutil.which("git"), Path(td) / "git")
            hook = Path(self.prepare(PATH=td))
            self.assertIn("dncache.py guard --tracked ", hook.read_text())
            before = hook.with_suffix(".before.targets").read_text()
            self.assertNotIn("protect-tracked.corecompile", before, "no SDK: no copy of its CoreCompile")
            (Path(td) / "git").unlink()
            t = Path(self.prepare(PATH=td)).read_text()
        self.assertIn("cannot list the files git tracks", t)
        self.assertNotIn("<Exec", t, "refused without asking")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_without_the_task_the_check_runs_inside_a_copy_of_the_sdks_core_compile(self):
        gen.mark_protected(self.t.gen, {})
        hook = Path(self.prepare(XDG_CACHE_HOME="/dev/null"))
        self.assertTrue(hook.name.startswith("protect-tracked."), hook)
        before = hook.with_suffix(".before.targets")
        copy = Path(re.search('Project="([^"]+protect-tracked.corecompile[^"]+)"', before.read_text()).group(1))
        t = copy.read_text()
        self.assertLess(t.index("<Exec "), t.index("<Csc "))
        self.assertIn(";_TtPlainCopy\"", t)
        self.assertIn("'$(_TtPlainCopy)' != 'true'", hook.read_text(), "any other CoreCompile is checked in front of it")
        for f in (hook, before, copy):
            self.assertLess(f.stat().st_mtime, 10 ** 9, "never makes CoreCompile out of date")

    def guard(self, *outputs):
        """`dncache.py guard` on a Csc call's output files -> (exit code, what it prints)"""
        r = self.t.root.resolve()
        lst = r / "writes"
        lst.write_text("".join(f"{p}|{v}\n" for p, v in outputs))
        tracked = self.dn.write_tracked(self.t.gen, [f"{r}/docs/api;1.xml", f"{r}/src/Gen/T/a.cs", f"{r}/src/x.cs"])
        res = run(sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "guard", "--tracked", str(tracked), "--top", str(r), "--list", str(lst))
        self.assertEqual(res.stderr, "")
        self.assertFalse(lst.exists(), "the list is removed")
        return res.returncode, res.stdout

    def test_the_check_without_the_task_follows_symlinks(self):
        r = self.t.root.resolve()
        self.t.w("src/Gen/T/a.cs", "x")
        (r / "link").symlink_to("docs")
        for p, v, hit in [("DocumentationFile", f"{r}/docs/api;1.xml", True), ("DocumentationFile", f"{r}/link/api;1.xml", True),
                          ("DocumentationFile", f"{r}/link/../docs/api;1.xml", True), ("PdbFile", f"{r}/docs/other.xml", False),
                          ("PdbFile", "", False), ("ErrorLog", f"{r}/src/x.cs,version=2.1", True),
                          ("GeneratedFilesOutputPath", f"{r}/src", True), ("GeneratedFilesOutputPath", f"{r}/src/Gen", False),
                          ("GeneratedFilesOutputPath", f"{r}/nowhere", False)]:
            rc, out = self.guard(("OutputAssembly", f"{r}/obj/a.dll"), (p, v))
            self.assertEqual((rc, "TT1001" in out, "would overwrite" in out), (int(hit), False, hit), (p, v, out))

    def test_generated_files_below_nested_symlinks(self):
        r = self.t.root.resolve()
        self.t.w("src/Gen/T/a.cs", "x")
        outside = Path(tempfile.mkdtemp(prefix="tt-p6-out-"))
        self.addCleanup(shutil.rmtree, outside, True)
        (outside / "deep").mkdir()
        (outside / "deep/T").symlink_to(r / "src/Gen/T")
        for d in ("plain/T", "loop"):
            (outside / d).mkdir(parents=True)
        (outside / "plain/T/a.cs").write_text("x")
        (outside / "loop/up").symlink_to("../loop")
        (outside / "loop/out").symlink_to(outside / "plain")
        (outside / "loop/self").symlink_to("self")
        cases = [({"Gen": "../src/Gen"}, True), ({"Gen/T": "../../src/Gen/T"}, True), ({"Gen/T/a.cs": "../../../src/Gen/T/a.cs"}, True),
                 ({"Gen": "../hop", "../hop": "src/Gen"}, True),
                 ({"a.cs": "../src/x.cs"}, False),                                # not where a generated file goes
                 ({"Gen": "../src/Gen/T"}, False),                                # <path>/Gen/a.cs: no generator directory
                 ({"Gen/up": "..", "self": "self", "a": "b/b", "b": "a/a", "gone": "nowhere"}, False),
                 ({"Gen": str(outside)}, True), ({"Gen/T": str(outside / "deep/T")}, True),      # out of the checkout and back
                 ({"Gen": str(outside / "plain")}, False), ({"Gen": str(outside / "loop")}, False)]
        for links, hit in cases:
            with self.subTest(links=links):
                for d in ("fresh", "hop"):
                    (r / d).unlink() if (r / d).is_symlink() else shutil.rmtree(r / d, True)
                for at, to in links.items():
                    f = Path(os.path.normpath(r / "fresh" / at))
                    f.parent.mkdir(parents=True, exist_ok=True)
                    f.symlink_to(to)
                rc, out = self.guard(("GeneratedFilesOutputPath", f"{r}/fresh"))
                self.assertEqual((rc, f"{r}/src/Gen/T/a.cs" in out), (int(hit), hit), out)

    def test_generated_files_outside_the_checkout_are_checked_within_a_limit(self):
        r = self.t.root.resolve()
        outside = Path(tempfile.mkdtemp(prefix="tt-p6-out-"))
        self.addCleanup(shutil.rmtree, outside, True)
        (outside / "T").mkdir()
        (r / "fresh").mkdir()
        (r / "fresh/Gen").symlink_to(outside)
        for i in range(self.dn.OUTSIDE_MAX - 1):                           # (T itself is an entry too)
            (outside / f"T/{i}").touch()
        gen_out = ("GeneratedFilesOutputPath", f"{r}/fresh")
        self.assertEqual(self.guard(gen_out), (0, ""))
        (outside / "T/one-more").touch()
        rc, out = self.guard(gen_out)
        self.assertEqual(rc, 1)
        for text in ("cannot tell", str(outside), f"more than {self.dn.OUTSIDE_MAX} entries", "such as obj/"):
            self.assertIn(text, out)
        (outside / "T/one-more").unlink()
        if os.geteuid() != 0:
            self.addCleanup((outside / "T").chmod, 0o700)
            (outside / "T").chmod(0o300)                                  # the compiler could write there, tt-cache cannot look
            rc, out = self.guard(gen_out)
            self.assertEqual((rc, "cannot be read" in out), (1, True), out)
            (outside / "T").chmod(0)                                      # nobody can write there
            self.assertEqual(self.guard(gen_out), (0, ""))

    def test_outputs_named_in_compiler_response_files(self):
        r = self.t.root.resolve()
        for d in ("proj/rsp", "docs"):
            (r / d).mkdir(parents=True, exist_ok=True)
        self.t.w("src/Gen/T/a.cs", "x")
        (r / "link").symlink_to("docs")
        doc, cs = f"{r}/docs/api;1.xml", f"{r}/src/x.cs"
        nested = {"rsp/more opts.rsp": '/doc:"../docs/api;1.xml"\n'}
        for text, extra, hit in [
                ("/doc:../docs/api;1.xml", {}, doc), ('-DOC:"../docs/api;1.xml"', {}, doc), ('"/doc:../docs/api;1.xml"', {}, doc),
                ('/doc:../do"cs/api;1".xml', {}, doc), ("/doc:../link/api;1.xml", {}, doc), (f"/doc:{doc}", {}, doc), ('"/doc:../docs/api;1.xml  "', {}, doc),
                ("# note\r\n/optimize  /doc:../docs/api;1.xml # tail", {}, doc), ("/optimize\r/refout:../src/x.cs", {}, cs),
                ("/out:../src/x.cs", {}, cs), ('/errorlog:"../src/x.cs,version=2"', {}, cs), ("/pdb:../src/x.cs", {}, None),
                ("/generatedfilesout:../src", {}, f"{r}/src/Gen/T/a.cs"),
                ('@"rsp/more opts.rsp"', nested, doc), ('"@rsp/more opts.rsp"', nested, doc),
                ("@rsp/a.rsp @rsp/a.rsp", {"rsp/a.rsp": "@rsp/b.rsp", "rsp/b.rsp": "/doc:../docs/api;1.xml"}, doc),
                # nothing git tracks
                ("/doc:obj/a.xml /define:X", {}, None), ("# /doc:../docs/api;1.xml", {}, None), ('/define:"a /doc:../docs/api;1.xml"', {}, None),
                ("/doc:docs/api;1.xml", {}, None), ("/docs/doc:../docs/api;1.xml", {}, None), ("@rsp/gone.rsp /optimize", {}, None),
                ("@rsp/a.rsp @rsp/a.rsp", {"rsp/a.rsp": "/doc:obj/a.xml"}, None), ("", {}, None)]:
            with self.subTest(text=text):
                for f, body in {"Options.rsp": text, **extra}.items():
                    (r / "proj" / f).write_bytes(body.encode())
                rc, out = self.guard(("ProjectDirectory", f"{r}/proj"), ("OutputAssembly", f"{r}/proj/obj/a.dll"), ("ResponseFiles", f"{r}/proj/Options.rsp"))
                self.assertEqual((rc, f"would overwrite {hit}" in out), (int(hit is not None), hit is not None), out)
                if hit:
                    self.assertIn(f" in {r}/proj/", out, "names the response file")
                    self.assertIn("git rm --cached", out)
        for enc in ("utf-8-sig", "utf-16", "utf-32"):
            (r / "proj/Options.rsp").write_text("/doc:../docs/api;1.xml", encoding=enc)
            self.assertEqual(self.guard(("ProjectDirectory", f"{r}/proj"), ("ResponseFiles", f"{r}/proj/Options.rsp"))[0], 1, enc)

    def test_a_response_file_tt_cannot_follow_is_refused_with_the_reason(self):
        r = self.t.root.resolve()
        (r / "proj").mkdir()
        rsp = r / "proj/Options.rsp"
        for text, why in [("@Options.rsp", "includes itself"), ("@b.rsp", "includes itself"), ("@.", "cannot be read"),
                          ('/doc:"obj\\"', "backslash in front of a quote")]:
            with self.subTest(text=text):
                rsp.write_text(text)
                (r / "proj/b.rsp").write_text("@Options.rsp")
                rc, out = self.guard(("ProjectDirectory", f"{r}/proj"), ("ResponseFiles", str(rsp)))
                self.assertEqual((rc, why in out, "tt-cache did not compile this project" in out), (1, True, True), out)


class P6_DeveloperMode(unittest.TestCase):
    """local .NET solution builds keep the existing bin/obj (decided by `tt-cache run`: state/dev.json); never in CI, never cached"""

    def stage_tree(self, dev=True, uncached=True, consumer=None):
        cfg = {"s": {"lang": "dotnet", "dir": ".", "outputs": {"build": ["bin/**"]}, "restores": {"build": []}}}
        if consumer:
            cfg["c"] = {"lang": "dotnet", "dir": "c", "outputs": {"test": []}, "restores": {"test": [["s", "build"]]}}
        t = Tree(cfg)
        self.addCleanup(t.close)
        t.w(".gitignore", "bin/\nobj/\n.turboturbo/\n")
        run("git", "add", ".gitignore", cwd=t.root)
        if dev:
            (t.gen / "local/node_modules/state/dev.json").write_text(json.dumps({"s": {"stamped": False}}))
        if uncached:
            (t.gen / "local/node_modules/state/uncached.json").write_text(json.dumps({"@tt-cache/s#build": "developer mode"}))
        # an incremental build: a.dll is up to date, b.dll is rewritten
        t.task("s", "build", ['cat bin/a.dll > "$R/../seen-$$" 2>/dev/null; rm -f "$R"/../seen-*', "mkdir -p bin",
                              "[ -e bin/a.dll ] || echo built > bin/a.dll", "echo new > bin/b.dll"], mode="inplace")
        return t

    def ledger(self, t):
        f = t.gen / "local/node_modules/state/created.json"
        return json.loads(f.read_text()) if f.exists() else {}

    def test_existing_outputs_are_kept_and_replaced_without_a_collision(self):
        t = self.stage_tree()
        t.w("bin/a.dll", "plain\n")
        t.w("bin/b.dll", "plain\n")
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("COLLISION", r.stderr)
        self.assertEqual([(t.root / f"bin/{x}.dll").read_text() for x in "ab"], ["plain\n", "new\n"])
        self.assertFalse((t.gen / "pkgs/s/out/build").exists(), "nothing captured")
        self.assertEqual(self.ledger(t), {}, "a plain build's files do not become tt-cache's")

    def test_a_clean_run_after_developer_runs_still_removes_tts_own_files(self):
        t = self.stage_tree(dev=False, uncached=False)
        self.assertEqual(t.run_task("s", "build").returncode, 0)
        self.assertEqual(sorted(self.ledger(t)), ["bin/a.dll", "bin/b.dll"])
        (t.gen / "local/node_modules/state/dev.json").write_text('{"s": {}}')
        (t.gen / "local/node_modules/state/uncached.json").write_text('{"@tt-cache/s#build": "developer mode"}')
        t.task("s", "build", ["echo newer > bin/b.dll", "echo extra > bin/c.dll"], mode="inplace")
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        led = self.ledger(t)
        self.assertEqual(sorted(led), ["bin/a.dll", "bin/b.dll", "bin/c.dll"])
        self.assertEqual(led["bin/b.dll"]["sha256"], hashlib.sha256(b"newer\n").hexdigest())
        for f in ("dev.json", "uncached.json"):
            (t.gen / "local/node_modules/state" / f).unlink()
        t.task("s", "build", ["mkdir -p bin", "test -z \"$(ls -A bin)\"", "echo clean > bin/a.dll"], mode="inplace")
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("COLLISION", r.stderr)

    def test_a_user_owned_file_in_an_output_dir_still_refuses_the_build(self):
        for tracked in (True, False):
            with self.subTest(tracked=tracked):
                t = self.stage_tree()
                t.w("bin/b.dll", "mine\n")
                if tracked:
                    run("git", "add", "-f", "bin/b.dll", cwd=t.root)
                else:
                    t.w(".gitignore", ".turboturbo/\n")
                r = t.run_task("s", "build")
                self.assertNotEqual(r.returncode, 0)
                self.assertIn("user-owned", r.stderr)
                self.assertEqual((t.root / "bin/b.dll").read_text(), "mine\n")

    def test_a_consumer_that_reads_a_copy_gets_the_untouched_files_too(self):
        t = self.stage_tree(consumer=True)
        t.w("bin/a.dll", "plain\n")
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        m = json.loads((t.gen / "pkgs/s/out/build/MANIFEST").read_text())
        self.assertEqual(sorted(m["files"]), ["bin/a.dll", "bin/b.dll"])
        self.assertEqual(stat.S_IMODE((t.gen / "pkgs/s/out/build/MANIFEST").stat().st_mode), 0o600, "private, for this run only")
        r = t.stage("check", "--run", t.summary([("s", "build", "MISS", 0)]))
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertFalse((t.gen / "pkgs/s/out/build").exists(), "deleted when the run ends")

    def test_a_cacheable_build_is_never_incremental(self):
        t = self.stage_tree(uncached=False)                  # dev.json alone is not enough: the task must be uncached in this run
        self.assertEqual(t.run_task("s", "build").returncode, 0)
        r = t.run_task("s", "build")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertNotIn("developer mode", r.stderr)
        self.assertEqual((t.root / "bin/a.dll").read_text(), "built\n")
        self.assertTrue((t.gen / "pkgs/s/out/build/MANIFEST").is_file())

    def test_commit_flags_are_dropped_only_on_a_tree_stamped_with_this_commit(self):
        step = "printf '%s' \"" + gen.DOTNET_COMMIT_FLAGS.strip() + '" > "$R/flags.out"'
        for stamped, dev, want in ((True, True, ""), (False, True, gen.DOTNET_NO_COMMIT.strip()), (True, False, gen.DOTNET_NO_COMMIT.strip())):
            with self.subTest(stamped=stamped, dev=dev):
                t = self.stage_tree(uncached=dev)
                (t.gen / "local/node_modules/state/dev.json").write_text(json.dumps({"s": {"stamped": stamped}}))
                t.task("s", "build", ["mkdir -p bin", "echo x > bin/a.dll", step], mode="inplace")
                r = t.run_task("s", "build", env=dict(os.environ, TT_CACHE_DOTNET_COMMIT_FLAGS="-p:User=1"))
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual((t.root / "flags.out").read_text(), want)

    def test_msbuild_processes_are_reused_only_in_developer_mode(self):
        step = (gen.MSBUILD_SERVER + " && printf '%s|%s' \"$DOTNET_CLI_USE_MSBUILD_SERVER\" \"" + gen.MSBUILD_REUSE.strip() + '" > "$R/flags.out"')
        # tt-cache's own variables never come from the caller; the developer's own server setting counts, and only in developer mode.
        # SDK 9 finds worker nodes only from the same login session: no reuse, except through its server
        own = "0|-nodeReuse:false"
        for dev, sdk, user, want in ((True, "11.0.101", None, "|"), (True, "10.0.405", "1", "1|"), (True, "10.0.405", "0", "0|"),
                                     (True, "9.0.317", None, own), (True, "9.0.317", "0", own), (True, "9.0.317", "true", "true|"),
                                     (True, "9.0.317", "1", "1|"), (True, "9.0.317", "YES", "YES|"),
                                     (True, "9.0.317", "on", own), (True, "9.0.317", " true ", own),
                                     (True, "", None, own), (False, "11.0.101", None, own), (False, "11.0.101", "1", own)):
            with self.subTest(dev=dev, sdk=sdk, user=user):
                t = self.stage_tree(uncached=dev)
                fake = t.w("fake/dotnet", f"#!/bin/sh\n[ -n '{sdk}' ] && echo '{sdk}'\n")
                fake.chmod(0o755)
                (t.gen / "local/node_modules/state/dev.json").write_text(json.dumps({"s": {"stamped": False}}))
                t.task("s", "build", ["mkdir -p bin", "echo x > bin/a.dll", step], mode="inplace")
                env = {k: v for k, v in os.environ.items() if k != "DOTNET_CLI_USE_MSBUILD_SERVER"}
                env.update(PATH=f"{fake.parent}:{os.environ['PATH']}", TT_CACHE_MSBUILD_REUSE="-x", TT_CACHE_MSBUILD_SERVER="7",
                           **({"DOTNET_CLI_USE_MSBUILD_SERVER": user} if user else {}))
                r = t.run_task("s", "build", env=env)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual((t.root / "flags.out").read_text(), want)

    def test_dynamic_pgo_is_off_only_in_processes_that_end_with_the_build(self):
        step = gen.MSBUILD_JIT + " && printf '%s' \"${DOTNET_TieredPGO-unset}\" > \"$R/flags.out\""
        for dev, sdk, user, want in ((False, "10.0.405", None, "0"), (False, "10.0.405", "1", "1"), (True, "9.0.317", None, "0"),
                                     (True, "10.0.405", None, "unset"), (True, "10.0.405", "1", "1")):
            with self.subTest(dev=dev, sdk=sdk, user=user):
                t = self.stage_tree(uncached=dev)
                fake = t.w("fake/dotnet", f"#!/bin/sh\necho '{sdk}'\n")
                fake.chmod(0o755)
                (t.gen / "local/node_modules/state/dev.json").write_text(json.dumps({"s": {"stamped": False}}))
                t.task("s", "build", ["mkdir -p bin", "echo x > bin/a.dll", step], mode="inplace")
                env = {k: v for k, v in os.environ.items() if k not in ("DOTNET_CLI_USE_MSBUILD_SERVER", "DOTNET_TieredPGO")}
                env.update(PATH=f"{fake.parent}:{os.environ['PATH']}", **({"DOTNET_TieredPGO": user} if user else {}))
                r = t.run_task("s", "build", env=env)
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual((t.root / "flags.out").read_text(), want)

    def test_ownership_and_file_batches_cover_every_file(self):
        sys.path.insert(0, str(REPO / "tt-gen"))
        import stage
        with tempfile.TemporaryDirectory() as d:
            root = Path(d)
            rels = [f"d{i % 7}/f{i:04}" for i in range(1001)]            # more than one batch of each kind, the last one not full
            for rel in rels:
                (root / rel).parent.mkdir(exist_ok=True)
                (root / rel).write_text(rel)
            (root / ".gitignore").write_text("d*/\n")
            owned = {rels[0], rels[199], rels[200], rels[1000]}
            subprocess.run(["git", "init", "-q", d], check=True)
            subprocess.run(["git", "-C", d, "add", "-f", "--", *sorted(owned)], check=True)
            with mock.patch.object(stage, "ROOT", d):
                self.assertEqual(stage.owned_under(rels), owned)
                with mock.patch.object(stage, "_git", side_effect=stage.Fatal("git")), self.assertRaises(stage.Fatal):
                    stage.owned_under(rels)
                fd = stage.open_root()
                try:
                    got = stage.per_file_in_dirs(fd, rels + ["none/x"], lambda rel, pfd, name: None if pfd is None else (rel, name))
                finally:
                    os.close(fd)
            self.assertEqual(got, [(r, (r, r.split("/")[1])) for r in rels] + [("none/x", None)])

    def test_the_solution_build_uses_those_switches(self):
        r, man = self.solution()
        step = " ".join(json.loads((r / ".turboturbo/pkgs/dotnet-sln-all/package.json").read_text())["tt"]["steps"]["build"])
        self.assertIn(gen.MSBUILD_SERVER, step)
        self.assertIn(gen.MSBUILD_REUSE, step)
        self.assertIn(gen.MSBUILD_JIT, step)
        self.assertNotIn(" -nodeReuse:false", step)

    def test_idle_msbuild_processes_are_not_waited_for(self):
        sys.path.insert(0, str(REPO / "tt-gen"))
        import stage
        sdk = "/x/sdk/10.0.405/"
        for cmd in (f"/x/dotnet {sdk}MSBuild.dll /noautoresponse /nologo /nodemode:1 /nodeReuse:true /low:false",
                    f"{sdk}MSBuild /noautoresponse /nologo /nodemode:1 /nodeReuse:true /low:false", f"{sdk}MSBuild /nologo /nodemode:8"):
            self.assertTrue(stage.IDLE_SERVERS.search(cmd), cmd)
        for cmd in (f"/x/dotnet {sdk}MSBuild.dll -restore A.csproj", f"{sdk}MSBuild A.csproj", "/x/dotnet build A.csproj", "/x/MyMSBuilder /a"):
            self.assertFalse(stage.IDLE_SERVERS.search(cmd), cmd)

    def test_the_cache_task_keeps_no_mutable_static_state(self):
        # a reused MSBuild process would carry it into the next build, of another checkout even; it belongs in BuildState
        src = (REPO / "tt-dotnet/TtCompileCache.cs").read_text()
        fields = re.findall(r"^\s*(?:(?:public|private|internal)\s+)?static\s+(?!class|extern)[^(=;{]*(?:=[^;>]*)?;", src, re.M)
        table = r"^\s*private static readonly (?:HashSet<string>|Guid) (\w+)"
        self.assertEqual([" ".join(f.split()) for f in fields if not re.match(table, f)],
                         ["private static readonly object EventLock = new();", "private static readonly object Gate = new();"])
        # the tables of PathPlan: constant, so nothing may add to them
        tables = re.findall(table, src, re.M)
        self.assertEqual(tables, ["PathArgs", "KnownGenerators", "Implicit", "EmbeddedSource"])
        self.assertNotRegex(src, r"(?:PathArgs|KnownGenerators|Implicit)\.(?!Contains\()")

    # ---- the decision (gen.py)
    def test_never_in_ci_or_without_the_cache_or_when_switched_off(self):
        self.assertTrue(gen.dev_allowed({}))
        self.assertTrue(gen.dev_allowed({"CI": "false", "TT_CACHE_WRITE": "1", "TT_CACHE_DEV": "1"}), "a developer shell is never the writer")
        for env in ({"CI": "true"}, {"CI": "1"}, {"TF_BUILD": "True"}, {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"},
                    {"GITHUB_ACTIONS": "true", "TT_CACHE_DEV": "1"}, {"JENKINS_URL": "http://j"}, {"TT_CACHE_OFF": "1"}, {"TT_CACHE_DEV": "0"}):
            self.assertFalse(gen.dev_allowed(env), env)

    def test_what_counts_as_an_existing_build(self):
        t = Tree({})
        self.addCleanup(t.close)
        pr = {"intermediates": ["A/obj/Release/net10.0"], "outputs": {"build": ["A/bin/Release/net10.0/**"]}}
        self.assertFalse(gen.existing_build(t.root, pr, {}))
        t.w("A/obj/project.assets.json")
        t.w("A/obj/Debug/net10.0/A.dll")
        self.assertFalse(gen.existing_build(t.root, pr, {}), "a restore or another configuration is no Release build")
        f = t.w("A/bin/Release/net10.0/A.dll")
        st = f.stat()
        mine = {"A/bin/Release/net10.0/A.dll": {"ino": st.st_ino, "size": st.st_size, "mtime_ns": st.st_mtime_ns}}
        self.assertFalse(gen.existing_build(t.root, pr, mine), "outputs tt-cache placed from its artifact are not a build")
        self.assertTrue(gen.existing_build(t.root, pr, {}), "a plain build whose obj/ was deleted")
        f.unlink()
        t.w("A/obj/Release/net10.0/A.dll")
        self.assertTrue(gen.existing_build(t.root, pr, mine))

    def taint(self, r, **env):
        e = {k: v for k, v in os.environ.items() if k not in (*gen.CI_VARS, "TT_CACHE_DEV", "TT_CACHE_OFF", "TT_CACHE_WRITE")}
        (r / ".turboturbo/local/node_modules/state/dev.json").unlink(missing_ok=True)
        res = gen_cli(r, "taint", env=dict(e, **env))
        self.assertEqual(res.returncode, 0, res.stderr)
        s = r / ".turboturbo/local/node_modules/state"
        return gen.load_json(s / "dev.json"), gen.load_json(s / "uncached.json"), gen.load_json(s / "run.turbo.json").get("tasks", {}), res.stderr

    def solution(self):
        r = P3_DotnetOverridesAndSolution.repo(self, '[dotnet]\nsolution = "All.sln"\n\n[[override]]\nproject = "Svc"\nsecrets = "exclude"\n')
        files = gen_into(self, r)
        (r / ".turboturbo/local/node_modules/state").mkdir(parents=True, exist_ok=True)
        return r, json.loads(files["manifest.json"])

    def test_the_solution_and_its_tests_are_uncached_with_the_environment_of_a_cached_run(self):
        r, man = self.solution()
        sln = man["projects"]["dotnet-sln-all"]
        self.assertEqual(sln["intermediates"], ["Svc.Tests/obj/Release/net9.0", "Svc/obj/Release/net9.0"])
        self.assertEqual(self.taint(r)[:2], ({}, {}), "a clean tree runs as in CI")
        write_tree(r, {"Svc/obj/Release/net9.0/Svc.dll": "x"})
        dev, unc, tasks, err = self.taint(r)
        self.assertEqual(dev, {"dotnet-sln-all": {"stamped": False}})
        self.assertIn("developer mode", unc["@tt-cache/dotnet-sln-all#build"])
        self.assertIn("@tt-cache/dotnet-svc.tests#test", unc)
        for tid in unc:
            self.assertIs(tasks[tid]["cache"], False)
            self.assertNotIn("passThroughEnv", tasks[tid])
        for env in ({"CI": "true"}, {"TF_BUILD": "True", "SYSTEM_PULLREQUEST_ISFORK": "True"}, {"TT_CACHE_DEV": "0"}, {"TT_CACHE_OFF": "1"}):
            self.assertEqual(self.taint(r, **env)[:2], ({}, {}), env)
        # uncached for another reason as well: the native environment, as before, and both reasons
        write_tree(r, {"Svc/.env": "API_TOKEN=x\n"})
        dev, unc, tasks, err = self.taint(r)
        self.assertEqual(tasks["@tt-cache/dotnet-sln-all#build"]["passThroughEnv"], ["*"])
        self.assertIn("Svc/.env", unc["@tt-cache/dotnet-sln-all#build"])
        self.assertIn("developer mode", unc["@tt-cache/dotnet-sln-all#build"])

    def test_the_decision_holds_for_the_whole_run(self):
        r, man = self.solution()
        self.assertEqual(self.taint(r)[0], {})
        write_tree(r, {"Svc/obj/Release/net9.0/Svc.dll": "x"})              # this run's own first pass
        self.assertEqual(gen.dev_builds(r, man["projects"]), {})
        src = BIN.read_text()
        self.assertLess(src.index('"$STATE/dev.json"'), src.index(" taint || exit 2"))
        self.assertIn('TT_CACHE_DEV="0"', (REPO / "tt-gen/verify.py").read_text(), "verify needs a cached result")

    def test_a_tree_stamped_by_a_plain_build(self):
        r, man = self.solution()
        run("git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "x", cwd=r)
        head = run("git", "rev-parse", "HEAD", cwd=r).stdout.strip()
        self.assertEqual(len(head), 40)
        line = '[assembly: System.Reflection.AssemblyInformationalVersionAttribute("1.0.0%s")]\n'
        pr = man["projects"]["dotnet-sln-all"]
        for sha, want in ((head, True), ("0" * 40, False), (None, False)):
            write_tree(r, {f"{p}/obj/Release/net9.0/{p}.AssemblyInfo.cs": line % (f"+{sha}" if sha else "") for p in ("Svc", "Svc.Tests")})
            self.assertIs(gen.stamped_with_head(r, pr), want, sha)

    def test_kept_obj_dirs_are_no_unclean_checkout_for_a_reader_and_still_are_for_a_writer(self):
        r, man = self.solution()
        write_tree(r, {".gitignore": "bin/\nobj/\n.turboturbo/\n", "Svc/obj/Release/net9.0/Svc.dll": "x"})
        run("git", "add", ".gitignore", cwd=r)
        env = {k: v for k, v in os.environ.items() if k not in gen.CI_VARS + ("TT_CACHE_WRITE",)}
        self.assertTrue(self.taint(r)[0])
        res = gen_cli(r, "clean-check", env=env)
        self.assertEqual((res.returncode, "not clean" in res.stderr), (0, False), res.stderr)
        res = gen_cli(r, "clean-check", env=dict(env, TT_CACHE_WRITE="1"))
        self.assertEqual(res.returncode, 10, "leftover intermediates disable a writer")

    @unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
    def test_the_hook_of_a_developer_build(self):
        t = Tree({})
        self.addCleanup(t.close)
        t.w("new file.cs")
        (t.gen / "local/node_modules/pkgs/sln-a/work/build").mkdir(parents=True)

        def prepare():
            e = {k: v for k, v in os.environ.items() if not k.startswith("TT_")}
            r = run(sys.executable, "-I", str(REPO / "tt-gen/dncache.py"), "prepare", "--gen", str(t.gen), "--work",
                    str(t.gen / "local/node_modules/pkgs/sln-a/work/build"), cwd=t.root, env=dict(e, XDG_CACHE_HOME=str(t.top / "xdg")))
            hook = Path(r.stdout.strip())
            return hook, hook.read_text()
        hook, txt = prepare()
        self.assertIn("<_TtDncReplace></_TtDncReplace>", txt, "a clean build replaces nothing")
        self.assertGreater(hook.stat().st_mtime, time.time() - 600)
        (t.gen / "local/node_modules/state/dev.json").write_text('{"sln-a": {}}')
        hook, txt = prepare()
        owned = t.gen / "local/node_modules/state/dncache/owned"
        self.assertIn(f"<_TtDncReplace>{owned}</_TtDncReplace>", txt)
        self.assertLessEqual({"owned.txt", "new file.cs"}, set(owned.read_text().split("\0")))
        self.assertIn("<_TtDncSpool></_TtDncSpool>", txt, "never queued for upload")
        for f in hook.parent.glob("compile-cache.*.targets"):
            if f.name.startswith(hook.name.removesuffix(".targets")) or "corecompile" in f.name:
                self.assertLess(f.stat().st_mtime, 10 ** 9, "older than any output: never makes CoreCompile out of date")
        shutil.rmtree(t.root / ".git")
        self.assertIn("<_TtDncReplace></_TtDncReplace>", prepare()[1], "git cannot tell what the user owns: nothing is replaced")


def xinc(f):
    return f'<include file="{f}" path="d/m/*"/>'


def xdoc(text):
    return f"<d><m><summary>{text}</summary></m></d>\n"


class P7_DocIncludeScan(unittest.TestCase):
    """<include> documentation comments read XML files that no project file names: `tt-cache run` puts them into the key or runs uncached"""
    PR = {"lang": "dotnet", "tasks": ["build"], "closure": [], "links": [], "sharedInputs": []}

    def repo(self, files, **extra):
        pr = lambda n, d, **k: dict(self.PR, dir=d, package=f"@tt-cache/{n}", **k)
        man = {"projects": {"lib": pr("lib", "src/Lib", **extra), "app": dict(pr("app", "src/App"), closure=["lib"]), "plain": pr("plain", "Plain")}}
        tj = json.dumps({"tasks": {f"@tt-cache/{n}#build": {} for n in man["projects"]}})
        return temp_repo(self, {".turboturbo/manifest.json": json.dumps(man), ".turboturbo/turbo.json": tj, ".gitignore": "ignored/\nobj/\n",
                                "src/App/B.cs": "class B {}\n", "Plain/P.cs": '/// <summary/><includes file="x"/>\n// <include file="gone.xml"/>\n', **files})

    def scan(self, r):
        unc, err = uncached_after_taint(self, r)
        docs = {n: json.loads((r / f".turboturbo/state/docs/{n}.json").read_text()) for n in ("lib", "app", "plain")}
        self.assertEqual(docs["plain"], {"files": {}, "sources": {}}, "another project is not affected")
        self.assertNotIn("@tt-cache/plain#build", unc)
        return docs["lib"]["files"], unc.get("@tt-cache/lib#build", ""), docs["app"]["files"], unc.get("@tt-cache/app#build", "")

    def test_tracked_files_anywhere_are_in_the_key_nested_ones_too(self):
        r = self.repo({"src/Lib/sub/A.cs": "/// " + xinc("../../../docs/api.xml"), "docs/api.xml": f"<d><m>{xinc('deep/in.xml')}</m></d>",
                       "docs/deep/in.xml": f"<d><m>{xinc('../api.xml')}</m></d>"})
        files, why, app, _ = self.scan(r)
        self.assertEqual((sorted(files), why), (["docs/api.xml", "docs/deep/in.xml"], ""), "a circle ends")
        self.assertEqual(app, files, "a standalone build compiles its references too")
        (r / "docs/deep/in.xml").write_text(xdoc("two"))
        self.assertNotEqual(self.scan(r)[0]["docs/deep/in.xml"], files["docs/deep/in.xml"])

    def test_the_file_next_to_the_source_wins_over_the_project_directory(self):
        r = self.repo({"src/Lib/sub/A.cs": "/// " + xinc("d.xml"), "src/Lib/d.xml": xdoc("project")})
        self.assertEqual(list(self.scan(r)[0]), ["src/Lib/d.xml"])
        (r / "src/Lib/sub/d.xml").write_text(xdoc("near"))                # untracked but not ignored: Turbo hashes such files too
        self.assertEqual(list(self.scan(r)[0]), ["src/Lib/sub/d.xml"])

    def test_what_no_key_can_cover_runs_uncached_with_its_consumers_and_a_reason(self):
        out = tempfile.TemporaryDirectory(prefix="tt-xinc-")
        self.addCleanup(out.cleanup)
        (Path(out.name) / "o.xml").write_text(xdoc("o"))
        cases = {
            "gone.xml": ({}, "does not exist before the build"), f"{out.name}/o.xml": ({}, "an absolute path"),
            "../../../" + Path(out.name).name + "/o.xml": ({}, "outside the checkout"),
            "../../ignored/d.xml": ({"ignored/d.xml": xdoc("i")}, "git does not track"), ".env.xml": ({"src/Lib/.env.xml": xdoc("s")}, "secret policy"),
            "../../DOCS/d.xml": ({"docs/d.xml": xdoc("case")}, "does not exist"), "..\\..\\docs\\d.xml": ({"docs/d.xml": xdoc("slash")}, "does not exist"),
            "nest.xml": ({"src/Lib/nest.xml": xinc("gone.xml")}, "src/Lib/nest.xml (reads gone.xml"), '\\" + name + \\"': ({}, "file name cannot be read")}
        for name, (files, want) in cases.items():
            with self.subTest(name=name):
                r = self.repo({"src/Lib/A.cs": "/// " + xinc(name), **files})
                _, why, _, app = self.scan(r)
                self.assertIn(want, why)
                self.assertIn("src/Lib/", why)
                self.assertIn("depends on lib, which is uncached", app)

    def test_a_link_out_of_the_checkout_and_a_source_compiled_from_razor_are_uncached(self):
        r = self.repo({"src/Lib/A.cs": "/// " + xinc("l.xml")})
        (r / "src/Lib/l.xml").symlink_to("/etc/hostname")
        run("git", "add", "-A", cwd=r)
        self.assertIn("git does not track", self.scan(r)[1])
        r = self.repo({"src/Lib/R.razor": "@code {\n/// " + xinc("d.xml") + "\nint V; }", "src/Lib/d.xml": xdoc("x")})
        self.assertIn("a source generated from it", self.scan(r)[1])

    def test_linked_sources_and_unusual_source_names_are_read(self):
        r = self.repo({"shared/L.cs": "/// " + xinc("l.xml"), "shared/l.xml": xdoc("l")}, sharedInputs=["shared/L.cs"])
        self.assertEqual(list(self.scan(r)[0]), ["shared/l.xml"])
        r = self.repo({"src/Lib/A.cs.in": "/// " + xinc("l.xml"), "src/Lib/l.xml": xdoc("l")}, sourceSuffixes=[".in"])
        self.assertEqual(list(self.scan(r)[0]), ["src/Lib/l.xml"])

    def test_the_names_the_compiler_sees(self):
        n = gen.docinclude.names
        line = "/// " + xinc("d.xml")
        for enc in ("utf-8", "utf-8-sig", "utf-16", "utf-16-le", "utf-16-be", "utf-32", "utf-32-le"):
            self.assertEqual(n(line.encode(enc)), ["d.xml"], enc)
        self.assertEqual(n(b"/** x\n * <INCLUDE\n * path='a[b>1]' file = 'a&amp;b&#46;xml'/> */"), ["a&b.xml"])
        self.assertEqual(n(b"/// <include path='x'/>\n// <include file='x'/>\n/// <includes file='x'/>"), [])
        self.assertEqual(n(line.encode("cp037")), [None], "EBCDIC")
        self.assertEqual(n(b"<d><include file='x.xml'/></d>", source=False), ["x.xml"])

    def test_a_file_name_in_an_uncertain_encoding_is_not_guessed(self):
        n, line = gen.docinclude.names, "/// " + xinc("caf\u00e9.xml")
        self.assertEqual(n(line.encode("cp1252")), [None], "no UTF-8 and no mark")
        self.assertEqual(n(("// \u00e9\n/// " + xinc("caf\u00c3\u00a9.xml")).encode("cp1252")), [None], "the name alone would be valid UTF-8")
        self.assertEqual(n(("// \u00e9\n/// " + xinc("caf&#233;.xml")).encode("cp1252")), ["caf\u00e9.xml"], "ASCII means the same in each")
        self.assertEqual(n(line.encode()), ["caf\u00e9.xml"])
        self.assertEqual(n(line.encode(), page=True), [None], "valid UTF-8, but the project has a CodePage")
        self.assertEqual(n(("/// " + xinc("d+e.xml")).encode(), page=True), [None], "+ starts an escape in UTF-7")
        for enc in ("utf-8-sig", "utf-16", "utf-32"):
            self.assertEqual(n(line.encode(enc), page=True), ["caf\u00e9.xml"], "a mark comes before the CodePage")
        self.assertEqual(n(("/// " + xinc("caf\ufffd.xml")).encode()), ["caf\ufffd.xml"], "a file can have that name")
        self.assertEqual(n(codecs.BOM_UTF8 + line.encode("cp1252")), [None], "damaged")
        for enc in ("utf-16-le", "utf-16-be", "utf-32-le", "utf-32-be"):
            self.assertEqual(n(("/// " + xinc("\u6361.xml")).encode(enc)), ["\u6361.xml"], enc + ": its bytes are `ac`")
        x = lambda enc, name: f'<?xml version="1.0" encoding="{enc}"?><d>{xinc(name)}</d>'
        for enc, name, want in (("windows-1252", "caf\u00e9.xml", None), ("windows-1252", "d.xml", "d.xml"), ("UTF-8", "caf\u00e9.xml", "caf\u00e9.xml")):
            self.assertEqual(n(x(enc, name).encode(), source=False), [want], (enc, name))
        self.assertEqual(n(x("windows-1252", "caf\u00e9.xml").encode("cp1252"), source=False), [None])

    def test_both_possible_files_of_a_name_exist(self):
        both = {"docs/caf\u00e9.xml": xdoc("right"), "docs/caf\ufffd.xml": xdoc("decoy"), "docs/caf\u00c3\u00a9.xml": xdoc("other decoy")}
        src = "/// " + xinc("../../docs/caf\u00e9.xml") + "\n"
        r = self.repo({"src/Lib/A.cs": src, **both})
        for enc in ("utf-8", "cp1252"):                  # also valid UTF-8: any import or target can set a CodePage during the build
            (r / "src/Lib/A.cs").write_bytes(src.encode(enc))
            files, why, _, app = self.scan(r)
            self.assertEqual(files, {}, enc)
            self.assertIn("src/Lib/A.cs (its file name cannot be read from the text)", why)
            self.assertIn("depends on lib, which is uncached", app)
        for enc in ("utf-8", "cp1252", "utf-8-sig"):     # ASCII means the same in every code page; a mark comes before the CodePage
            (r / "src/Lib/A.cs").write_bytes(("// \u00e9\n/// " + xinc("../../docs/caf&#233;.xml") + "\n").encode(enc) if enc != "utf-8-sig" else src.encode(enc))
            self.assertEqual((list(self.scan(r)[0]), self.scan(r)[1]), (["docs/caf\u00e9.xml"], ""), enc)
        r = self.repo({"src/Lib/A.cs": "/// " + xinc("../../docs/api.xml"), "docs/api.xml": "", **both})
        (r / "docs/api.xml").write_bytes(('<?xml version="1.0" encoding="windows-1252"?><d>' + xinc("caf\u00e9.xml") + "</d>").encode("cp1252"))
        self.assertIn("docs/api.xml (its file name cannot be read", self.scan(r)[1], "a nested file")

    def test_a_generated_source_needs_an_encoding_that_can_be_nothing_else(self):
        g, inc, plain = gen.docinclude.generated, "/// " + xinc("d.xml") + "\nclass C { }", "/// <summary>caf\u00e9</summary>\nclass C { }"
        for enc in ("utf-8", "utf-8-sig", "utf-16", "utf-32"):
            self.assertEqual((g(inc.encode(enc)), g(plain.encode(enc))), ("has an <include> documentation comment", None), enc)
        for enc in ("utf-16-le", "utf-16-be", "utf-32-le", "utf-32-be", "cp037"):
            self.assertIn("cannot establish", g(inc.encode(enc)), enc)
        self.assertIn("cannot establish", g(plain.encode("latin-1")))
        self.assertIn("cannot establish", g(b"/// +ADw-include file+AD0AIg-d.xml+ACI-/+AD4-"), "UTF-7")
        self.assertIsNone(g(b"// a+b-c -include x+y"))


@unittest.skipUnless(shutil.which("dotnet"), "no dotnet")
class P7_DocIncludeRuns(unittest.TestCase):
    """the same through real `tt-cache gen` / `tt-cache run` and Turbo cache hits, each result compared with a clean native build"""
    TFM = "net10.0"                                     # SDK 10 only: the tools/Own.dll the tests compile references the SDK's own net10.0 pack
    DOC = "<GenerateDocumentationFile>true</GenerateDocumentationFile><NoWarn>$(NoWarn);CS1589;CS1591</NoWarn>"
    GENERATOR = """using Microsoft.CodeAnalysis;
[Generator] public class Copy : ISourceGenerator { public void Initialize(GeneratorInitializationContext c) { } public void Execute(GeneratorExecutionContext c) {
  foreach (var f in c.AdditionalFiles) { var t = f.GetText()!.ToString(); if (f.Path.EndsWith(".gen"))
    c.AddSource("Copy.g.cs", Microsoft.CodeAnalysis.Text.SourceText.From(t, t.Contains("wide") ? new System.Text.UnicodeEncoding(false, false) : new System.Text.UTF8Encoding(false))); } } }"""

    def repo(self, solution, files=None, props="", items=""):
        guid = "{%s-1111-1111-1111-111111111111}"
        ids = {n: guid % (str(i) * 8) for i, n in enumerate(("Lib", "App", "Plain"), 1)}
        sln = "Microsoft Visual Studio Solution File, Format Version 12.00\n" + "".join(
            f'Project("{{FAE04EC0-301F-11D3-BF4B-00C04F79EFBC}}") = "{n}", "{n}\\{n}.csproj", "{g}"\nEndProject\n' for n, g in ids.items())
        sln += ("Global\n\tGlobalSection(SolutionConfigurationPlatforms) = preSolution\n\t\tRelease|Any CPU = Release|Any CPU\n\tEndGlobalSection\n"
                "\tGlobalSection(ProjectConfigurationPlatforms) = postSolution\n" + "".join(
                    f"\t\t{g}.Release|Any CPU.{k} = Release|Any CPU\n" for g in ids.values() for k in ("ActiveCfg", "Build.0")) + "\tEndGlobalSection\nEndGlobal\n")
        td = tempfile.TemporaryDirectory(prefix="tt-docrun-")
        self.addCleanup(td.cleanup)
        self.r = Path(td.name).resolve() / "repo"
        netlib, lock = NETLIB.replace("net9.0", self.TFM), EMPTY_LOCK.replace("net9.0", self.TFM)
        write_tree(self.r, {
            ".gitignore": "bin/\nobj/\n", "All.sln": sln, "turboturbo.toml": '[dotnet]\nsolution = "All.sln"\n' if solution else "",
            "Directory.Build.props": "<Project />\n", "Lib/Lib.csproj": netlib % (self.DOC + props, items), "Lib/packages.lock.json": lock,
            "Lib/A.cs": "/// " + xinc("../docs/api.xml") + "\npublic class A {}\n", "docs/api.xml": f"<d><m><summary>one</summary>{xinc('deep/in.xml')}</m></d>\n",
            "docs/deep/in.xml": xdoc("deep one"),
            "App/App.csproj": netlib % ("", '<ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup>'), "App/B.cs": "public class B : A {}\n",
            "App/packages.lock.json": '{"version": 1, "dependencies": {"%s": {"lib": {"type": "Project"}}}}' % self.TFM,
            "Plain/Plain.csproj": netlib % (self.DOC, ""), "Plain/P.cs": "/// <summary>p</summary>\npublic class P {}\n", "Plain/packages.lock.json": lock,
            **(files or {})})
        git_commit(self.r)
        self.env = {k: v for k, v in os.environ.items() if k not in ("TT_CACHE_LOCKED", "TT_CACHE_OFF", "TT_CACHE_WRITE", "TT_CACHE_AZURE_SAS", "TT_CACHE_SAS_RO", *gen.CI_VARS)}
        self.env.update(TT_CACHE_AZURE_SAS_FILE="/nonexistent", TT_CACHE_SAS_RO_FILE="/nonexistent", TT_CACHE_STORE_RESTORE_BUDGET="0", TT_CACHE_DEV="0")

    def gen(self):
        res = run(str(BIN), "gen", cwd=self.r, env=self.env)
        self.assertEqual(res.returncode, 0, res.stderr)

    def clean_agent(self):
        """the next CI job: a fresh checkout of the committed state that shares only Turbo's cache"""
        git_commit(self.r)
        g = self.r / ".turboturbo"
        for p in [*self.r.glob("*/bin"), *self.r.glob("*/obj"), *g.glob("local/node_modules/shared/*"), *g.glob("pkgs/*/out"), *g.glob("local/node_modules/state/refusals.json")]:
            shutil.rmtree(p) if p.is_dir() else p.unlink()

    def build(self, native=True, name="Lib"):
        """({slug: HIT / MISS / UNCACHED}, output) of a `tt-cache run build`; every <name>.xml it captured is what a clean native build writes"""
        res = run(str(BIN), "run", "build", cwd=self.r, env=self.env)
        out = res.stdout + res.stderr
        self.assertEqual(res.returncode, 0, out[-4000:])
        g = self.r / ".turboturbo"
        unc = json.loads((g / "local/node_modules/state/uncached.json").read_text()) if (g / "local/node_modules/state/uncached.json").exists() else {}
        tasks = json.loads(max((g / ".turbo/runs").glob("*.json"), key=lambda f: f.stat().st_mtime).read_text())["tasks"]
        got = {t["taskId"][len("@tt-cache/dotnet-"):-len("#build")]: "UNCACHED" if t["taskId"] in unc else t["cache"]["status"] for t in tasks}
        xml = [f.read_text() for f in (g / "pkgs").glob(f"*/out/build/files/*/bin/Release/{self.TFM}/{name}.xml.tt-blob")]
        if not xml:                                     # uncached: nothing stays captured, the outputs are where they were built
            xml = [f.read_text() for d in (self.r, *g.glob("local/node_modules/shared/*")) for f in d.glob(f"*/bin/Release/{self.TFM}/{name}.xml")]
        self.xml = xml[0] if xml else ""
        if native:
            with tempfile.TemporaryDirectory(prefix="tt-docnative-") as td:
                shutil.copytree(self.r, Path(td) / "r", ignore=shutil.ignore_patterns("bin", "obj", ".turboturbo", ".git"))
                b = run("dotnet", "build", "Lib/Lib.csproj", "-c", "Release", "-nodeReuse:false", "-p:UseSharedCompilation=false", cwd=Path(td) / "r", env=self.env)
                self.assertEqual(b.returncode, 0, b.stdout)
                self.assertEqual(set(xml), {(Path(td) / f"r/Lib/bin/Release/{self.TFM}/{name}.xml").read_text()})
        return got, out

    def edits(self, solution):
        self.repo(solution)
        self.gen()
        every = lambda st: {"sln-all": st} if solution else {"lib": st, "app": st, "plain": "HIT"}
        self.assertEqual(set(self.build()[0].values()), {"MISS"})
        self.assertEqual(set(self.build(native=False)[0].values()), {"HIT"}, "unchanged: cached as usual")
        for rel, text in (("docs/api.xml", f"<d><m><summary>two</summary>{xinc('deep/in.xml')}</m></d>\n"), ("docs/deep/in.xml", xdoc("deep two"))):
            (self.r / rel).write_text(text)
            self.assertEqual(self.build()[0], every("MISS"), rel)
        self.assertIn("deep two", self.xml)
        self.assertEqual(set(self.build(native=False)[0].values()), {"HIT"})

    def test_edits_of_outer_and_nested_files_in_a_solution(self):
        self.edits(True)

    def test_edits_of_outer_and_nested_files_in_standalone_tasks(self):
        self.edits(False)

    def added_deleted(self, solution):
        self.repo(solution, {"Lib/sub/S.cs": "/// " + xinc("d.xml") + "\npublic class S {}\n", "Lib/d.xml": xdoc("project")})
        self.gen()
        every = lambda st: {"sln-all": st} if solution else {"lib": st, "app": st, "plain": "HIT"}
        self.build(native=False)
        (self.r / "Lib/sub/d.xml").write_text(xdoc("near"))
        self.assertEqual(self.build()[0], every("MISS"), "a file added where the compiler looks first")
        (self.r / "docs/api.xml").unlink()
        got, out = self.build()
        self.assertEqual(got, every("UNCACHED"))
        self.assertRegex(out, r"UNCACHED: dotnet-(lib|sln-all).*Lib/A.cs \(reads ../docs/api.xml, which does not exist before the build\)")
        run("git", "checkout", "docs/api.xml", cwd=self.r)
        self.assertEqual(self.build()[0], every("HIT"), "restored: the entry of that state")

    def test_added_and_deleted_files_in_a_solution(self):
        self.added_deleted(True)

    def test_added_and_deleted_files_in_standalone_tasks(self):
        self.added_deleted(False)

    def generator_repo(self, solution, files, props, items, copy="a.gen"):
        """repo() whose Lib has GENERATOR as an analyzer, and `copy` as what it copies into the compile"""
        sys.path.insert(0, str(REPO / "tt-gen"))
        import dncache
        self.repo(solution, files, props, f'<ItemGroup><Analyzer Include="../Copy.dll" /><AdditionalFiles Include="{copy}" /></ItemGroup>' + items)
        ver = run("dotnet", "--version", cwd=self.r).stdout.strip()
        sdk = next(Path(m.group(2)) / ver for m in re.finditer(r"^(\S+) \[(.+)\]$", run("dotnet", "--list-sdks", cwd=self.r).stdout, re.M) if m.group(1) == ver)
        (self.r / "Copy.txt").write_text(self.GENERATOR)
        c = run("dotnet", "exec", str(sdk / "Roslyn/bincore/csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic", "-nowarn:CS1701,CS1702",
                "-langversion:latest", "-out:Copy.dll", *(f"-r:{x}" for x in dncache.ref_pack(sdk)), f"-r:{sdk / 'Roslyn/bincore/Microsoft.CodeAnalysis.dll'}", "Copy.txt", cwd=self.r)
        self.assertEqual(c.returncode, 0, c.stdout)

    def modes(self, solution, make, check):
        """make(), gen, a build, an edit of only docs/api.xml or docs/caf\u00e9.xml, a build: a local checkout with TT_CACHE_DEV=0, and two clean CI agents"""
        for ci in (False, True):
            with self.subTest(ci=ci):
                make()
                (self.r / ".gitignore").write_text("bin/\nobj/\n.turboturbo/\n")
                git_commit(self.r)
                self.gen()
                if ci:
                    self.env["TF_BUILD"] = "True"
                check(ci)

    # the target a project uses to name its assembly during the build: `tt-cache gen` evaluates the project and sees only Lib
    RENAME = ('<Target Name="RuntimeName" BeforeTargets="PrepareForBuild"><PropertyGroup><AssemblyName>RuntimeName</AssemblyName><TargetName>RuntimeName</TargetName>'
              '<TargetFileName>RuntimeName.dll</TargetFileName><TargetPath>$(TargetDir)RuntimeName.dll</TargetPath>'
              '<DocumentationFile>$(IntermediateOutputPath)RuntimeName.xml</DocumentationFile></PropertyGroup><ItemGroup>'
              + "".join(f'<{i} Remove="@({i})" /><{i} Include="{v}" />' for i, v in (
                  ("IntermediateAssembly", "$(IntermediateOutputPath)RuntimeName.dll"), ("DocFileItem", "$(DocumentationFile)"),
                  ("FinalDocFile", "$(OutDir)RuntimeName.xml"), ("_DebugSymbolsIntermediatePath", "$(IntermediateOutputPath)RuntimeName.pdb"),
                  ("_DebugSymbolsOutputPath", "$(OutDir)RuntimeName.pdb"))) + '</ItemGroup></Target>')

    def renamed(self, solution):
        def make():
            self.generator_repo(solution, {"Lib/A.cs": "public class A {}\n", "Lib/a.gen": f"// plain\n/// {xinc('../docs/api.xml')}\npublic class G {{}}\n",
                                           "docs/api.xml": xdoc("one")}, "", self.RENAME)

        def check(ci):
            want = {"sln-all": "UNCACHED"} if solution else {"lib": "UNCACHED", "app": "UNCACHED", "plain": "HIT"}
            runs = []
            for text in ("one", "two"):
                (self.r / "docs/api.xml").write_text(xdoc(text))
                if ci:
                    self.clean_agent()
                runs.append(self.build(name="RuntimeName"))
                self.assertIn(f"<summary>{text}</summary>", self.xml)
            for got, out in runs:
                self.assertEqual(got, want, out[-3000:])
                self.assertIn("a generated source has an <include> documentation comment", out)
            (self.r / "Lib/a.gen").write_text("// plain\n/// <summary>s</summary>\npublic class G {}\n")
            if ci:
                self.clean_agent()
            self.build(name="RuntimeName")
            if ci:
                self.clean_agent()
            self.assertEqual(set(self.build(name="RuntimeName")[0].values()), {"HIT"}, "without the include the new name costs no hits")
        self.modes(solution, make, check)

    def test_an_assembly_named_during_the_build_in_a_solution(self):
        self.renamed(True)

    def test_an_assembly_named_during_the_build_in_standalone_tasks(self):
        self.renamed(False)

    def test_every_documentation_file_is_checked_also_one_equal_to_a_copy(self):
        """equal bytes in a package or next to a tracked assembly prove nothing: a target can give the built assembly that name.  Without a
        pdb only the compile cache of this run can tell; VB's layout and a DocumentationFile away from its assembly are found too"""
        sys.path.insert(0, str(REPO / "tt-gen"))
        import stage
        pack = Path(tempfile.mkdtemp(prefix="tt-pack-"))
        self.addCleanup(shutil.rmtree, pack)
        doc = lambda n: f'<?xml version="1.0"?>\n<doc>\n    <assembly>\n        <name>{n}</name>\n    </assembly>\n</doc>\n'
        assets = {"packageFolders": {f"{pack}/": {}}, "libraries": {"Pk/1.0.0": {"type": "package", "path": "pk/1.0.0", "files": ["lib/net9.0/Pk.xml"]}}}
        write_tree(pack, {"pk/1.0.0/lib/net9.0/Pk.xml": doc("Pk")})
        out = "Lib/bin/Release/net9.0/"
        man = {"projects": {"lib": {"lang": "dotnet", "assemblies": {"Lib": "Lib/Lib.csproj"}}, "other": {"lang": "dotnet", "assemblies": {"O": "O/O.csproj"}},
                            "web": {"lang": "js"}}}
        base = {".gitignore": "bin/\nobj/\n.turboturbo/\n", ".turboturbo/manifest.json": json.dumps(man), "Lib/obj/project.assets.json": json.dumps(assets),
                "tools/Own.dll": "MZ tracked", "tools/Own.xml": doc("Own"), "docs/Made.xml": doc("Made")}
        blind = "without a portable pdb"
        for what, files, want in (
                ("equal to a package's", {"Pk.xml": doc("Pk"), "Pk.dll": "MZ pk"}, blind),
                ("next to a copy of a tracked assembly", {"Own.xml": doc("Own"), "Own.dll": "MZ tracked"}, blind),
                ("equal to a tracked XML file", {"Made.xml": doc("Made")}, blind),
                ("unknown", {"New.xml": doc("New"), "New.dll": "MZ new"}, blind),
                ("no documentation of an assembly", {"x.xml": "<doc/>"}, None),
                ("VB's layout", {"Lib.xml": doc("\nLib\n"), "Lib.dll": "MZ lib"}, blind),
                ("in a directory of its own", {"doc/Lib.xml": doc("Lib"), "Lib.dll": "MZ lib"}, blind),
                ("its assembly is nowhere", {"Lib.xml": doc("Lib")}, blind)):
            for seen in ("", "compiled", "uncached"):
                with self.subTest(what=what, seen=seen):
                    r = temp_repo(self, base)
                    write_tree(r, {out + n: t for n, t in files.items()})
                    if seen:                             # the compile cache saw this task's project; another project's events do not count
                        write_tree(r, {".turboturbo/local/node_modules/state/dncache/events/1.log": f"{r}/Lib/Lib.csproj|net9.0|\t{seen}\t\n{r}/O/O.csproj|net9.0|\tuncached\tx\n"})
                    fd = os.open(r, os.O_RDONLY | os.O_DIRECTORY)
                    self.addCleanup(os.close, fd)
                    with mock.patch.object(stage, "ROOT", str(r)), mock.patch.object(stage, "GEN", str(r / ".turboturbo")):
                        why = stage.generated_include("lib", fd, {out + n: None for n in files})
                        self.assertIsNone(stage.generated_include("web", fd, {out + n: None for n in files}), "only .NET tasks")
                    w = None if seen == "compiled" else want
                    self.assertTrue(why is None if w is None else w in (why or ""), why)

    def test_a_referenced_assembly_with_documentation_and_no_pdb(self):
        """a tracked DLL with its XML file, copied to bin/: no pdb tells what the build made, so only the compile cache of a solution build
        can.  Equal bytes in the checkout are no proof (a target can name the built assembly so), so a standalone task runs uncached"""
        for solution in (True, False):
            with self.subTest(solution=solution):
                self.repo(solution, {"Lib/A.cs": "public class A { public int V => Own.V; }\n"}, "",
                          '<ItemGroup><Reference Include="Own"><HintPath>../tools/Own.dll</HintPath></Reference></ItemGroup>')
                ver = run("dotnet", "--version", cwd=self.r).stdout.strip()
                sdk = next(Path(m.group(2)) / ver for m in re.finditer(r"^(\S+) \[(.+)\]$", run("dotnet", "--list-sdks", cwd=self.r).stdout, re.M) if m.group(1) == ver)
                sys.path.insert(0, str(REPO / "tt-gen"))
                import dncache
                (self.r / "tools").mkdir()
                (self.r / "tools/Own.txt").write_text("/// <summary>own</summary>\npublic static class Own { public const int V = 1; }\n")
                c = run("dotnet", "exec", str(sdk / "Roslyn/bincore/csc.dll"), "-nologo", "-noconfig", "-nostdlib+", "-target:library", "-deterministic",
                        "-out:tools/Own.dll", "-doc:tools/Own.xml", *(f"-r:{x}" for x in dncache.ref_pack(sdk)), "tools/Own.txt", cwd=self.r)
                self.assertEqual(c.returncode, 0, c.stdout)
                (self.r / ".gitignore").write_text("bin/\nobj/\n.turboturbo/\n")
                git_commit(self.r)
                self.gen()
                self.env["TF_BUILD"] = "True"
                self.build()
                self.clean_agent()
                got, out = self.build()
                if solution:
                    self.assertEqual(got, {"sln-all": "HIT"}, out[-3000:])
                else:
                    self.assertEqual(got, {"lib": "UNCACHED", "app": "UNCACHED", "plain": "HIT"}, out[-3000:])
                    self.assertIn("Own.xml: without a portable pdb tt-cache cannot tell", out)
                self.doCleanups()

    def copied_source(self, solution):
        """EmbedAllSources: a generator copies a source of the checkout, so the pdb has its bytes twice.  The compiler looks for the include of
        the copy in the project directory, not next to the source, and reads docs/api.xml, which no key has"""
        def make():
            self.generator_repo(solution, {"Lib/A.cs": "public class A {}\n", "Lib/t/T.gen": f"/// {xinc('../docs/api.xml')}\npublic partial class G {{}}\n",
                                           "Lib/docs/api.xml": xdoc("next to the source"), "docs/api.xml": xdoc("one")},
                                "<EmbedAllSources>true</EmbedAllSources>", '<ItemGroup><Compile Include="t/T.gen" /></ItemGroup>', copy="t/T.gen")

        def check(ci):
            want = {"sln-all": "UNCACHED"} if solution else {"lib": "UNCACHED", "app": "UNCACHED"}
            for text in ("one", "two"):
                (self.r / "docs/api.xml").write_text(xdoc(text))
                if ci:
                    self.clean_agent()
                got, out = self.build()
                self.assertIn(f"<summary>{text}</summary>", self.xml)
                self.assertEqual({k: v for k, v in got.items() if k != "plain"}, want, out[-3000:])
                self.assertIn("a generated source has an <include> documentation comment", out)
        self.modes(solution, make, check)

    def test_a_generated_copy_of_a_source_in_a_solution(self):
        self.copied_source(True)

    def test_a_generated_copy_of_a_source_in_standalone_tasks(self):
        self.copied_source(False)

    def external_page(self, solution):
        """an import outside the checkout sets a CodePage in a target: valid UTF-8 bytes are read as Windows-1252, and the compiler reads
        docs/caf\u00c3\u00a9.xml.  No evaluation shows it, so a name beyond ASCII is never taken for certain"""
        def make():
            ext = Path(tempfile.mkdtemp(prefix="tt-ext-"))
            self.addCleanup(shutil.rmtree, ext)
            (ext / "cp.targets").write_text('<Project><Target Name="Page" BeforeTargets="CoreCompile"><PropertyGroup><CodePage>1252</CodePage></PropertyGroup></Target></Project>')
            self.repo(solution, {"docs/caf\u00e9.xml": xdoc("decoy"), "docs/caf\u00c3\u00a9.xml": xdoc("one")},
                      "<UseSharedCompilation>false</UseSharedCompilation>", f'<Import Project="{ext}/cp.targets" />')
            (self.r / "Lib/A.cs").write_bytes(("/// " + xinc("../docs/caf\u00e9.xml") + "\npublic class A {}\n").encode("utf-8"))

        def check(ci):
            want = {"sln-all": "UNCACHED"} if solution else {"lib": "UNCACHED", "app": "UNCACHED"}
            for text in ("one", "two"):
                (self.r / "docs/caf\u00c3\u00a9.xml").write_text(xdoc(text))
                if ci:
                    self.clean_agent()
                got, out = self.build()
                self.assertIn(f"<summary>{text}</summary>", self.xml)
                self.assertEqual({k: v for k, v in got.items() if k != "plain"}, want, out[-3000:])
                self.assertIn("Lib/A.cs (its file name cannot be read from the text)", out)
        self.modes(solution, make, check)

    def test_a_code_page_from_an_outside_target_in_a_solution(self):
        self.external_page(True)

    def test_a_code_page_from_an_outside_target_in_standalone_tasks(self):
        self.external_page(False)

    def paged(self, solution):
        """Windows-1252 bytes read as UTF-8 name caf\ufffd.xml, which exists too: the key had that file instead of caf\u00e9.xml"""
        def make():
            self.repo(solution, {"docs/caf\u00e9.xml": xdoc("one"), "docs/caf\ufffd.xml": xdoc("decoy")},
                      "<CodePage>1252</CodePage><UseSharedCompilation>false</UseSharedCompilation>")
            (self.r / "Lib/A.cs").write_bytes(("/// " + xinc("../docs/caf\u00e9.xml") + "\npublic class A {}\n").encode("cp1252"))

        def check(ci):
            want = {"sln-all": "UNCACHED"} if solution else {"lib": "UNCACHED", "app": "UNCACHED", "plain": "HIT"}
            runs = []
            for text in ("one", "two"):
                (self.r / "docs/caf\u00e9.xml").write_text(xdoc(text))
                if ci:
                    self.clean_agent()
                runs.append(self.build())
                self.assertIn(f"<summary>{text}</summary>", self.xml)
            for (got, out), plain in zip(runs, ("MISS", "HIT")):
                self.assertEqual(got, {**want, **({} if solution else {"plain": plain})}, out[-3000:])
                self.assertIn("Lib/A.cs (its file name cannot be read from the text)", out)
        self.modes(solution, make, check)

    def test_a_file_name_in_a_code_page_in_a_solution(self):
        self.paged(True)

    def test_a_file_name_in_a_code_page_in_standalone_tasks(self):
        self.paged(False)

    def generated(self, solution, props):
        """a generator whose output has an include that no source of the checkout shows, in UTF-16 without a byte order mark"""
        self.generator_repo(solution, {"Lib/A.cs": "public partial class A {}\n", "Lib/a.gen": "// plain\n/// <summary>s</summary>\npublic class G {}\n",
                                       "Lib/d.xml": xdoc("one")}, props, "")
        git_commit(self.r)
        self.gen()
        self.build(native=False)
        self.assertEqual(set(self.build()[0].values()), {"HIT"}, "an ordinary generator keeps its hits")
        (self.r / "Lib/a.gen").write_text(f"// wide\n/// {xinc('d.xml')}\npublic class G {{}}\n")
        got, out = self.build()
        self.assertEqual(got.get("sln-all", got.get("lib")), "UNCACHED", out[-3000:])
        self.assertIn("encoding that tt-cache cannot establish", out)
        (self.r / "Lib/d.xml").write_text(xdoc("two"))
        got, out = self.build()
        self.assertEqual(got.get("sln-all", got.get("lib")), "UNCACHED", out[-3000:])
        self.assertIn("two", self.xml)

    def test_a_generated_include_in_a_solution(self):
        self.generated(True, "")

    def test_a_generated_include_in_standalone_tasks_with_an_embedded_pdb(self):
        self.generated(False, "<DebugType>embedded</DebugType>")

    def test_without_a_pdb_the_compile_cache_tells_and_a_standalone_task_is_uncached(self):
        self.repo(True, props="<DebugType>none</DebugType>", files={"Lib/A.cs": "/// <summary/>\npublic class A {}\n"})
        self.gen()
        self.build(native=False)
        self.assertEqual(self.build(native=False)[0], {"sln-all": "HIT"}, "only generators that come with .NET")
        (self.r / "turboturbo.toml").write_text("")
        self.gen()
        got, out = self.build()
        self.assertEqual(got, {"lib": "UNCACHED", "app": "UNCACHED", "plain": "HIT"}, "the second pass: Plain was stored in the first")
        self.assertIn("without a portable pdb", out)


def load_tests(loader, tests, pattern):
    """TT_CACHE_TEST_PART=<i>/<n> runs every n-th test, from the i-th on, so that a slow class is spread over all n parts and every
    test is in exactly one of them"""
    part = os.environ.get("TT_CACHE_TEST_PART")
    if not part:
        return tests
    i, n = map(int, part.split("/"))
    if not 1 <= i <= n:
        raise ValueError(f"TT_CACHE_TEST_PART={part}: not <i>/<n>")

    def flat(suite):
        for t in suite:
            if isinstance(t, unittest.TestSuite):
                yield from flat(t)
            else:
                yield t
    return unittest.TestSuite(list(flat(tests))[i - 1::n])

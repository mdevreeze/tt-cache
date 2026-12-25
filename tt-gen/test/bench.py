#!/usr/bin/env python3
"""Measured scenarios for `tt-cache run all` on a throw-away copy of fixtures/mock-monorepo (wall time, hit/miss per task, sha256 of the
restored outputs).

  python3 tt-gen/test/bench.py [--no-remote]      (needs ~/.config/turboturbo/{ci,dev}.sas for the real remote; tokens are never printed)
  python3 tt-gen/test/bench.py --native [N]      tt-cache cold (no cache) vs the equivalent parallel native build (native.py), alternating
                                                 on fresh copies, median of N (3)

cold (writer, fresh salt) -> warm -> restore (outputs wiped; with a remote also the local cache) -> sha256 of every captured output
must equal the cold build -> one unique edit each (local cache only, undone afterwards).  User files are planted next to every output
(and at the real path of every output tt-cache does not build in place - in-place outputs are build products, as in any Turborepo setup) and
must survive all of it; owned files must not change; `tt-cache gen --check` must stay clean.
The copy lives in a temp dir that this script creates and removes: nothing in the checkout is touched."""
import fnmatch
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent
FIX = REPO / "fixtures" / "mock-monorepo"
TT = REPO / "bin" / "tt-cache"
CFG = Path.home() / ".config" / "turboturbo"
MINE = b"USER FILE - tt-cache must never touch this\n"
EDITS = [                                                  # (label, file, appended/inserted text or new file, expected misses)
    ("edit packages/utils/src/index.ts", "packages/utils/src/index.ts", "// {}", 7),
    ("edit dotnet/Directory.Build.props", "dotnet/Directory.Build.props", "<!-- {} -->", 2),
    ("edit py/analytics models.py", "py/analytics/src/analytics/models.py", "# {}", 3),
    ("edit rust/core/src/lib.rs", "rust/core/src/lib.rs", "// {}", 4),
    ("new file dotnet/Lib/BenchNew.cs", "dotnet/Lib/BenchNew.cs", "namespace TtBench {{ internal class N {{ }} }} // {}", 2),
]


def median(xs):
    xs = sorted(xs)
    return xs[len(xs) // 2]


def native_compare(n):
    """same tasks, same graph, same parallelism: tt-cache cold without any cache vs native.py, fresh copy each, alternating"""
    nat, tt = [], []
    for i in range(n):
        with tempfile.TemporaryDirectory(prefix="tt-native-") as td:
            root = Path(td).resolve() / "repo"
            Bench(root)
            r = sh([sys.executable, str(Path(__file__).parent / "native.py"), str(root)], root, timeout=900)
            if r.returncode:
                print(r.stderr[-2000:])
                return 1
            nat.append(float(r.stdout.strip()))
        with tempfile.TemporaryDirectory(prefix="tt-native-") as td:
            root = Path(td).resolve() / "repo"
            b = Bench(root)
            t0 = time.time()
            r = sh([str(TT), "run", "all"], root, env=dict(os.environ, TT_CACHE_OFF="1", TT_CACHE_SALT=f"native{time.time()}"),
                   timeout=900)
            tt.append(time.time() - t0)
            if r.returncode:
                print(r.stdout[-2000:], r.stderr[-2000:])
                return 1
            changed = [x for x, h in b.owned.items() if digest(root / x) != h]
            if changed:
                print(f"owned files changed: {changed}")
                return 1
        print(f"| run {i + 1} | native {nat[-1]:.2f} s | tt-cache cold {tt[-1]:.2f} s |", flush=True)
    m_n, m_t = median(nat), median(tt)
    print(f"| median of {n} | native {m_n:.2f} s | tt-cache cold {m_t:.2f} s | tt-cache = {100 * m_t / m_n:.0f} % of native |")
    return 0 if m_t <= 1.15 * m_n else 1


def restore_label(remote):
    """without a remote there is no "remote only" scenario: only the tool-owned outputs are wiped and the LOCAL cache restores"""
    return "restore from remote (local cache + outputs wiped)" if remote else "restore from local cache (outputs wiped)"


def sh(cmd, cwd, **kw):
    return subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=kw.pop("timeout", 120), **kw)


def digest(p):
    return hashlib.sha256(p.read_bytes()).hexdigest()


def snapshot(src, dst):
    """tracked files only (never an untracked file such as a local .env); symlinks stay symlinks, nothing is followed"""
    for rel in filter(None, sh(["git", "ls-files", "-z", "--", "."], src, check=True).stdout.split("\0")):
        s, d = src / rel, dst / rel
        if s.is_symlink() or s.is_file():
            d.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(s, d, follow_symlinks=False)


class Bench:
    def __init__(self, root):
        self.root, self.gen = root, root / ".turboturbo"
        snapshot(FIX, root)
        sh(["git", "init", "-q"], root, check=True)
        sh(["git", "add", "-A"], root, check=True)
        self.owned = {r: digest(root / r) for r in sh(["git", "ls-files", "-z"], root).stdout.split("\0") if r}
        self.planted = set()
        self.failed = []

    def captured(self):
        """{real repo-relative path: sha256} of every output in the tool-owned dirs"""
        out = {}
        for d in self.gen.glob("pkgs/*/out/*/files"):
            for f in d.rglob("*"):
                if f.is_file():
                    out[str(f.relative_to(d)).removesuffix(".tt-blob")] = digest(f)
        return out

    def plant(self, rels):
        for rel in rels:
            p = self.root / rel
            if not p.exists():
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_bytes(MINE)
                self.planted.add(rel)

    def check_planted(self, label):
        bad = [r for r in self.planted if not (self.root / r).is_file() or (self.root / r).read_bytes() != MINE]
        if bad:
            self.failed.append(f"{label}: user files changed: {bad[:3]}")

    def wipe(self, local_cache):
        for d in list(self.gen.glob("pkgs/*/out")) + list(self.gen.glob("local/node_modules/pkgs/*/work")):
            shutil.rmtree(d)
        if local_cache:
            shutil.rmtree(self.gen / "local/node_modules/turbo-cache", ignore_errors=True)

    def tt(self, env_extra, label, expect=None):
        t0 = time.time()
        r = sh([str(TT), "run", "all"], self.root, env=dict(os.environ, **env_extra), timeout=900)
        wall = time.time() - t0
        runs = sorted((self.gen / ".turbo" / "runs").glob("*.json"), key=lambda p: p.stat().st_mtime)
        tasks = json.loads(runs[-1].read_text())["tasks"] if runs else []
        hit = [t for t in tasks if t["cache"]["status"] == "HIT"]
        miss = sorted(t["taskId"].replace("@tt-cache/", "") for t in tasks if t["cache"]["status"] != "HIT")
        src = ",".join(sorted({t["cache"].get("source", "-") for t in hit}))
        print(f"| {label} | {len(hit)} / {len(miss)} | {wall:.1f} s | rc={r.returncode} {src} |", flush=True)
        if miss and label != "cold":
            print(f"|   misses: {', '.join(miss)} | | | |")
        if r.returncode:
            self.failed.append(f"{label}: rc={r.returncode}")
            print(r.stdout[-3000:], r.stderr[-3000:])
        if expect is not None and len(miss) != expect:
            self.failed.append(f"{label}: {len(miss)} misses, expected {expect}")
        self.check_planted(label)


def main():
    if "--native" in sys.argv:
        i = sys.argv.index("--native")
        return native_compare(int(sys.argv[i + 1]) if len(sys.argv) > i + 1 else 3)
    remote = "--no-remote" not in sys.argv
    salt = f"bench{int(time.time())}"
    base = {"TT_CACHE_SALT": salt}
    local = dict(base, TT_CACHE_OFF="1")
    writer = dict(base, TT_CACHE_AZURE_SAS_FILE=str(CFG / "ci.sas"), TT_CACHE_WRITE="1") if remote else local
    reader = dict(base, TT_CACHE_AZURE_SAS_FILE=str(CFG / "dev.sas")) if remote else local
    with tempfile.TemporaryDirectory(prefix="tt-bench-") as td:
        b = Bench(Path(td).resolve() / "repo")
        projs = json.loads((b.gen / "manifest.json").read_text())["projects"].values()
        globs = {g for p in projs for gs in p["outputs"].values() for g in gs}
        inplace = {g for p in projs for t, gs in p["outputs"].items() if p["modes"][t] == "inplace" for g in gs}
        b.plant(g[:-3] + "/tt-user-file.txt" if g.endswith("/**") else g for g in globs if g.endswith("/**") or g not in inplace)
        print("| scenario | hit / miss | wall | notes |\n|---|---|---|---|")
        b.tt(writer, "cold")
        cold = b.captured()
        b.plant(cold)                                      # a user file at every real output path that is not built in place
        b.tt(reader, "warm (no change)", 0)
        b.wipe(local_cache=remote)
        b.tt(reader, restore_label(remote), 0)
        again = b.captured()
        same = cold == again and len(cold) > 0
        print(f"| sha256 of {len(cold)} restored output files vs cold build | {'IDENTICAL' if same else 'DIFFERENT'} | | |")
        if not same:
            b.failed.append(f"outputs differ: {sorted(k for k in set(cold) | set(again) if cold.get(k) != again.get(k))[:5]}")
        tree = hashlib.sha256(json.dumps(cold, sort_keys=True).encode()).hexdigest()
        print(f"| sha256 over (path, sha256) of the cold outputs | {tree[:16]} | | |")
        b.tt(local, "baseline before edits (local cache)")
        for label, rel, text, expect in EDITS:
            f = b.root / rel
            old = f.read_bytes() if f.exists() else None
            line = text.format(f"tt-bench {time.time()}")
            if old is None:
                f.write_text(line + "\n")
            elif rel.endswith(".props"):
                f.write_text(old.decode().replace("</Project>", f"  {line}\n</Project>"))
            else:
                f.write_bytes(old + f"\n{line}\n".encode())
            try:
                b.tt(local, label, expect)
            finally:
                f.unlink() if old is None else f.write_bytes(old)
        # an ignored user file at the EXACT path of an in-place output: never overwritten, reported as a COLLISION
        rx = [re.compile(fnmatch.translate(g)) for g in inplace]
        exact = sorted(r for r in cold if any(x.fullmatch(r) for x in rx))[:1]
        for rel in exact:
            (b.root / rel).unlink(missing_ok=True)
            b.plant([rel])
            r = sh([str(TT), "run", "all"], b.root, env=dict(os.environ, TURBO_FORCE="1", **local), timeout=900)   # the producer runs
            coll = f"COLLISION {rel}" in r.stdout + r.stderr
            print(f"| user file at in-place output {rel} | {'COLLISION reported' if coll else 'NOT REPORTED'} | | rc={r.returncode} |")
            if not coll:
                b.failed.append(f"no COLLISION for a user file at {rel}")
            b.check_planted("exact output path")
            (b.root / rel).unlink()
            b.planted.discard(rel)
        b.tt(local, "after undoing all edits", 0)
        changed = [r for r, h in b.owned.items() if digest(b.root / r) != h]
        chk = sh([str(TT), "gen", "--check"], b.root, timeout=300)
        print(f"\nowned files changed: {changed or 'none'}; user files planted/survived: {len(b.planted)}/"
              f"{len(b.planted) if not any('user files' in x for x in b.failed) else 'NOT ALL'}; tt-cache gen --check rc={chk.returncode}")
        if changed or chk.returncode:
            b.failed.append(f"owned changed {changed} / gen --check: {chk.stderr[-500:]}")
    if b.failed:
        print("FAILED:\n  " + "\n  ".join(b.failed))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

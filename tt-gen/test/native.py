#!/usr/bin/env python3
"""The equivalent native build of a `tt-cache run all`: the SAME tasks (each wrapper's plain native command, `tt-cache.native`), the SAME task graph
(Turbo's dependsOn: build <- ^build, bundle/test <- build + ^build, declared links) and the same parallelism (Turbo's default
concurrency, 10), run in the real project dirs after `pnpm install --frozen-lockfile`.  No caches.

    python3 tt-gen/test/native.py <repo>        prints the wall time in seconds; exit 1 if a command failed
    TT_CACHE_NATIVE_EXCLUDE=<regex on slug#task>      leave matching tasks out (the same set a `tt-cache run --filter=!...` leaves out)"""
import json
import os
import re
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

DEPS = {"build": ["^build"], "bundle": ["^build", "build"], "test": ["build", "^build"], "lint": []}


def graph(root: Path):
    man = json.loads((root / ".turboturbo" / "manifest.json").read_text())["projects"]
    nodes, edges = {}, {}
    skip = re.compile(os.environ["TT_CACHE_NATIVE_EXCLUDE"]) if os.environ.get("TT_CACHE_NATIVE_EXCLUDE") else None  # regex on '<slug>#<task>', mirrors turbo --filter=!
    for slug, pr in man.items():
        c = json.loads((root / ".turboturbo" / "pkgs" / slug / "package.json").read_text())["tt"]
        for t in pr["tasks"]:
            if t not in ("build", "bundle", "test") or (skip and skip.search(f"{slug}#{t}")):
                continue
            nodes[(slug, t)] = (c["cwd"][t], c["native"][t])
    tj = json.loads((root / ".turboturbo" / "turbo.json").read_text())["tasks"]
    for (slug, t) in nodes:
        pr = man[slug]
        deps = set()
        for d in tj.get(f"{pr['package']}#{t}", {}).get("dependsOn", DEPS[t]):
            if d.startswith("^"):
                deps |= {(q, d[1:]) for q in pr["deps"] if (q, d[1:]) in nodes}
            elif "#" in d:
                pkg, dt = d.split("#")
                deps |= {(s, dt) for s, p in man.items() if p["package"] == pkg and (s, dt) in nodes}
            elif (slug, d) in nodes:
                deps.add((slug, d))
        edges[(slug, t)] = deps
    return nodes, edges


def main(root):
    root = Path(root).resolve()
    t0 = time.time()
    if (root / "pnpm-lock.yaml").is_file():
        subprocess.run(["pnpm", "install", "--frozen-lockfile"], cwd=root, check=True, capture_output=True)
    nodes, edges = graph(root)
    done, failed, lock = set(), [], threading.Condition()

    def run(n):
        cwd, cmd = nodes[n]
        a = time.time()
        r = subprocess.run(["sh", "-c", cmd], cwd=root / cwd, capture_output=True, text=True)
        if os.environ.get("TT_CACHE_NATIVE_TRACE"):
            print(f"{n[0]}#{n[1]:8} {a - t0:5.2f} {time.time() - t0:5.2f}", file=sys.stderr)
        with lock:
            if r.returncode:
                failed.append((n, r.stdout[-1500:] + r.stderr[-1500:]))
            done.add(n)
            lock.notify_all()

    started = set()
    with ThreadPoolExecutor(10) as ex:
        with lock:
            while len(done) < len(nodes) and not failed:
                for n in sorted(nodes):
                    if n not in started and edges[n] <= done:
                        started.add(n)
                        ex.submit(run, n)
                lock.wait(0.05)
    wall = time.time() - t0
    for n, out in failed:
        print(f"FAILED {n}: {out}", file=sys.stderr)
    print(f"{wall:.2f}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))

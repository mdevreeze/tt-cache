#!/usr/bin/env python3
"""tt-cache verify - the sampled-rebuild check that "keys come from declared inputs" (run by hand, once, when a repo is onboarded).

    tt-cache verify [--sample N] [--seed S] [--task build,bundle] [--keep] [--filter=!@tt-cache/<slug> ...]

1. pick N random cacheable tasks that declare outputs (seeded: `--seed` reproduces a run; the seed is always printed);
2. bring their outputs up to date the normal way (`tt-cache run`, caches on): what a developer would get restored;
3. rebuild the same tasks FROM SCRATCH, cache disabled (no remote, no sccache, empty local cache, `--force`), in a fresh copy of the
   checkout in a temp dir (tracked + untracked-not-ignored files; secret-policy files never copied, except the tracked files a
   `secrets = "exclude"` override names: the build reads them), mounted AT THE CHECKOUT'S OWN PATH in a private mount namespace
   (`unshare --user --mount`): outputs that embed the path (a .NET solution build without PathMap: [CallerFilePath]) compare
   byte for byte, and the build can never write into the real checkout;
4. compare file by file (sha256 of every captured output).  A mismatch means the cached result was built from something the key does
   not cover - an undeclared input (`include_str!` of a file outside the project, a hard-coded path, a build script reading the
   environment, a stale file in an in-place output dir) - and the exit code is 1.

Without a usable mount namespace (unprivileged user namespaces disabled) the copy is rebuilt at its temp path; a sampled
path-keyed task (manifest `pathKeyed`) then cannot be rebuilt: setup error (exit 2), never a pass.
`--filter=!@tt-cache/<slug>` (the same exclusions `tt-cache run` gets) keeps those packages out of the sample and the runs.
Known noise (policy.json `verify_noise`: a reviewed list of output-path patterns, one reason each): files a build can never
reproduce byte for byte (the .NET Android SDK's fresh-MVID resource designer, Android package timestamps, mtime-based static web
asset headers); a pattern only applies to files directly in one of the task's declared output directories.  Their bytes are not compared, but they must still exist on both sides (missing / extra still fails), and every
run prints each one with its reason and a count.  A differing file not on the list always fails.
A sampled task that the checkout's `tt-cache run` made uncached (state/uncached.json: a secret file, a remembered refusal) has no cached
result to verify: it is dropped before the rebuild and reported as skipped with that reason, never as a mismatch.
Exit codes: 0 all identical, 1 mismatch, 2 usage / setup error."""
import argparse
import hashlib
import json
import os
import random
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import stage  # noqa: E402  (policy, ownership helpers)
from layout import LOCAL  # noqa: E402

TT = HERE.parent / "bin" / "tt-cache"


def candidates(gen: Path, only, exclude=()):
    """(slug, package, task) of cacheable tasks with outputs; `exclude`: package names filtered out of the run"""
    man = json.loads((gen / "manifest.json").read_text("utf-8"))
    out = []
    for slug, pr in sorted(man["projects"].items()):
        if pr["package"] in exclude:
            continue
        for t in pr["tasks"]:
            if only and t not in only:
                continue
            if pr["outputs"].get(t) and t not in pr.get("uncached", {}):
                out.append((slug, pr["package"], t))
    return out


SAME_PATH = ('mount --bind "$1" "$2" && [ "$(stat -c %d:%i "$2")" = "$(stat -c %d:%i "$1")" ] && cd "$2" && shift 2 && exec "$@"')


def same_path_prefix(copy: Path, root: Path) -> list[str] | None:
    """argv prefix that runs a command with `copy` mounted over `root` (and cwd there), in a private user+mount namespace: the
    real checkout is invisible to it.  None if the kernel / policy does not allow it (then nothing path-keyed is compared)."""
    if os.environ.get("TT_CACHE_VERIFY_SAME_PATH", "1") == "0" or not shutil.which("unshare"):
        return None
    pre = ["unshare", "--user", "--map-root-user", "--mount", "--propagation", "private", "sh", "-c", SAME_PATH, "sh",
           str(copy), str(root)]
    try:
        r = subprocess.run(pre + ["true"], capture_output=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return pre if r.returncode == 0 else None


def can_same_path() -> bool:
    """namespaces usable at all (tests); `tt-cache verify` itself probes the real bind over the checkout"""
    with tempfile.TemporaryDirectory(prefix="tt-verify-ns-") as td:
        a, b = Path(td, "a"), Path(td, "b")
        a.mkdir()
        b.mkdir()
        return same_path_prefix(a, b) is not None


def outputs(gen: Path, slug: str, task: str):
    try:
        m = json.loads((gen / "pkgs" / slug / "out" / task / "MANIFEST").read_text("utf-8"))
        return {r: e["sha256"] for r, e in m["files"].items()}
    except (OSError, ValueError, KeyError):
        return None


def copy_checkout(root: Path, dst: Path):
    """tracked + untracked-not-ignored files (no build products, no installed deps, no local caches), secret-policy files never -
    except the TRACKED files a `secrets = "exclude"` override or a [[public_env]] names (manifest secretFiles, publicEnv): the build reads them (Pages' vite
    config reads its localhost.key), the key covers them sanitized, and the copy is private (mkdtemp, 0700);
    symlinks are recreated as symlinks, never followed, and only when they stay inside the copy (an absolute or escaping link is
    skipped and reported: a build in the copy must never write back into the checkout)"""
    stage.init(str(root / ".turboturbo"))
    out = stage._git(["ls-files", "-z", "-c", "-o", "--exclude-standard"], 120)
    tracked = set(filter(None, stage._git(["ls-files", "-z", "-c"], 120).split("\0")))
    try:
        man = json.loads((root / ".turboturbo" / "manifest.json").read_text("utf-8"))
        needed = {*man.get("secretFiles", []), *man.get("publicEnv", [])} & tracked
    except (OSError, ValueError):
        needed = set()
    n = 0
    for rel in sorted(set(filter(None, out.split("\0")))):
        src = root / rel
        if rel in needed and src.is_file() and not src.is_symlink():
            pass
        elif stage.secret(rel) or (stage.content_rule(rel) and src.is_file() and stage._leaks_in(open(src, "rb"), stage.content_rule(rel))):
            continue
        if src.is_symlink():
            tgt = os.readlink(src)
            if os.path.isabs(tgt) or os.path.normpath(os.path.join(os.path.dirname(rel), tgt)).split(os.sep)[0] == "..":
                print(f"tt-cache verify: not copying symlink {rel} -> {tgt}: it points outside the copy", file=sys.stderr)
                continue
        elif not src.is_file():
            continue
        d = dst / rel
        d.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, d, follow_symlinks=False)
        n += 1
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null")
    for cmd in (["init", "-q"], ["add", "-A"]):
        subprocess.run(["git", "-C", str(dst)] + cmd, check=True, capture_output=True, env=env)
    return n


def hits(gen: Path):
    """{(slug, task)} that the newest turbo run summary of `gen` restored from the cache"""
    runs = sorted((gen / ".turbo" / "runs").glob("*.json"), key=lambda f: f.stat().st_mtime)
    out = set()
    for f in runs:                                               # the newest summary decides (retries run after the first)
        try:
            for t in json.loads(f.read_text("utf-8")).get("tasks", []):
                pkg, _, task = t["taskId"].partition("#")
                key = (pkg.removeprefix("@tt-cache/"), task)
                if (t.get("cache") or {}).get("status") == "HIT":
                    out.add(key)
                else:
                    out.discard(key)
        except (OSError, ValueError, KeyError, AttributeError):
            continue
    return out


def noise_rules(policy=None):
    """[(compiled pattern, reason)] from policy.json `verify_noise`; a pattern must match the WHOLE output path"""
    if policy is None:
        policy = json.loads((HERE / "policy.json").read_text("utf-8"))
    return [(re.compile(e["pattern"]), e["reason"]) for e in policy.get("verify_noise", [])]


def output_roots(gen: Path, slug: str, task: str) -> list[str]:
    """the task's declared output directories (`dir/**` globs, repo-relative)"""
    try:
        man = json.loads((gen / "manifest.json").read_text("utf-8"))
        return [g[:-3] for g in man["projects"][slug]["outputs"].get(task, []) if g.endswith("/**") and not any(c in g[:-3] for c in "*?")]
    except (OSError, ValueError, KeyError):
        return []


def noise(rel: str, rules, roots=None):
    """the reason a differing file is known noise, or None: the pattern must match the whole path AND the file must lie directly
    in one of the task's declared output directories (`roots`; None = unscoped, tests only)"""
    if roots is not None and not any(os.path.dirname(rel) == r for r in roots):
        return None
    return next((why for rx, why in rules if rx.fullmatch(rel)), None)


def runtime_uncached(gen: Path) -> dict:
    """{package#task: why} that `tt-cache run` ran uncached this run (gen.py taint_run writes state/uncached.json)"""
    try:
        return json.loads((gen / LOCAL / "state" / "uncached.json").read_text("utf-8"))
    except (OSError, ValueError):
        return {}


def compare(pick, restored, fresh, hit, rules, uncached=None, roots=None):
    """print the per-task verdicts; returns (mismatches, verified hits, fresh-only, skipped tasks, noise files skipped).
    roots: {(slug, task): declared output dirs} that scope the known-noise patterns"""
    uncached = uncached or {}
    bad = ver = fresh_only = 0
    skipped_tasks, noisy = [], []
    for slug, pkg, t in pick:
        why_unc = uncached.get(f"{pkg}#{t}")
        if why_unc:
            skipped_tasks.append(f"{slug}#{t}")
            print(f"  skip {slug}#{t}: uncached at `tt-cache run` time, nothing cached to verify: {why_unc}")
            continue
        old, new = restored[(slug, t)], fresh[(slug, t)]
        if old is None or new is None:
            print(f"  ?    {slug}#{t}: no captured outputs ({'checkout' if old is None else 'rebuild'})")
            bad += 1
            continue
        diff, quiet = [], []
        for r in sorted(set(old) | set(new)):
            if old.get(r) == new.get(r):
                continue
            why = noise(r, rules, None if roots is None else roots.get((slug, t), [])) if r in old and r in new else None
            (quiet if why else diff).append((r, why))
        for r, why in quiet:
            noisy.append((f"{slug}#{t}", r, why))
        if diff:
            bad += 1
            print(f"  MISMATCH {slug}#{t}: {len(diff)} file(s) differ from a from-scratch build - undeclared input suspected:")
            for r, _ in diff[:10]:
                why = "only in the cached result" if r not in new else "only in the rebuild" if r not in old else \
                    f"{old[r][:12]} (cached) != {new[r][:12]} (rebuilt)"
                print(f"           {r}: {why}")
        elif (slug, t) in hit:
            ver += 1
            print(f"  ok   {slug}#{t}: {len(old) - len(quiet)} file(s) identical, {len(quiet)} known-noise file(s) present on both "
                  f"sides (cache hit verified against a from-scratch build)")
        else:
            fresh_only += 1
            print(f"  fresh {slug}#{t}: {len(old) - len(quiet)} file(s) identical, {len(quiet)} known-noise, "
                  f"but the baseline was a cache MISS: fresh-vs-fresh only, the cache was not verified")
    if noisy:
        print(f"tt-cache verify: {len(noisy)} known-noise file(s) differ and were not byte-compared (policy.json verify_noise; "
              f"present on both sides):")
        for task, r, why in noisy:
            print(f"  noise {task}: {r}: {why}")
    else:
        print("tt-cache verify: 0 known-noise file(s) skipped")
    return bad, ver, fresh_only, skipped_tasks, len(noisy)


def tt_run(root: Path, tasks, pkgs, env, force=False, prefix=None, extra=()):
    """ONE turbo invocation for every sampled task: each task (and each producer) runs once.  `prefix`: run it at the checkout's
    path with the copy mounted there (same_path_prefix); `extra`: the caller's --filter=! exclusions"""
    args = [str(TT), "run", ",".join(tasks)] + [f"--filter={p}" for p in sorted(set(pkgs))] + list(extra) + (["--force"] if force else [])
    return subprocess.run((prefix or []) + args, cwd=root, env=env, capture_output=True, text=True, timeout=3600)


def main(argv):
    ap = argparse.ArgumentParser(prog="tt-cache verify")
    ap.add_argument("--root", default=".")
    ap.add_argument("--sample", "-n", type=int, default=int(os.environ.get("TT_CACHE_VERIFY_SAMPLE", "3")))
    ap.add_argument("--seed", type=int, default=None)
    ap.add_argument("--task", default="", help="comma-separated task names to sample from (default: all)")
    ap.add_argument("--keep", action="store_true", help="keep the scratch copy (printed) for inspection")
    a, rest = ap.parse_known_args(argv)
    bad_args = [x for x in rest if not (x.startswith("--filter=!") and len(x) > len("--filter=!"))]
    if bad_args:
        print(f"tt-cache verify: unknown argument(s) {' '.join(bad_args)} (only --filter=!<package> exclusions are passed on)", file=sys.stderr)
        return 2
    if a.sample < 1:
        print("tt-cache verify: --sample must be at least 1", file=sys.stderr)
        return 2
    root = Path(a.root).resolve()
    gen = root / ".turboturbo"
    if not (gen / "manifest.json").is_file():
        print("tt-cache verify: run `tt-cache gen` first", file=sys.stderr)
        return 2
    seed = a.seed if a.seed is not None else random.SystemRandom().randrange(1 << 31)
    base = Path(os.environ.get("TT_CACHE_VERIFY_DIR") or tempfile.gettempdir())
    scratch = Path(tempfile.mkdtemp(prefix="tt-verify-", dir=base))
    try:
        return _verify(a, rest, root, gen, seed, scratch)
    finally:
        if a.keep:
            print(f"tt-cache verify: scratch copy kept at {scratch}")
        else:
            shutil.rmtree(scratch, ignore_errors=True)


def needs_same_path(gen: Path, pick) -> list[str]:
    man = json.loads((gen / "manifest.json").read_text("utf-8"))
    return [f"{s}#{t}" for s, _, t in pick if man["projects"][s].get("pathKeyed")]


def _verify(a, rest, root, gen, seed, scratch):
    if scratch == root or root in scratch.parents:
        print(f"tt-cache verify: scratch dir {scratch} is inside the checkout", file=sys.stderr)
        return 2
    copy = scratch / root.name
    copy.mkdir()
    exclude = {x[len("--filter=!"):] for x in rest}
    pool = candidates(gen, set(filter(None, a.task.split(","))), exclude)
    if not pool:
        print("tt-cache verify: no cacheable task declares outputs", file=sys.stderr)
        return 2
    pick = sorted(random.Random(seed).sample(pool, min(a.sample, len(pool))), key=lambda x: (x[2], x[0]))
    print(f"tt-cache verify: seed {seed}; {len(pick)} of {len(pool)} cacheable task(s): {', '.join(f'{s}#{t}' for s, _, t in pick)}")
    tasks = sorted({t for _, _, t in pick})
    pkgs = [pkg for _, pkg, _ in pick]

    # 2. the outputs a developer gets (cache restore when the key matches)
    # (no developer mode: an incremental build is never cached, so there would be nothing to verify)
    r = tt_run(root, tasks, pkgs, dict(os.environ, TT_CACHE_DEV="0"), extra=rest)
    if r.returncode:
        print(r.stdout[-2000:] + r.stderr[-2000:], file=sys.stderr)
        print(f"tt-cache verify: `tt-cache run {' '.join(tasks)}` failed in the checkout (rc={r.returncode})", file=sys.stderr)
        return 2
    # a sampled task this run made uncached (state/uncached.json) has no cached result: dropped BEFORE the rebuild, with its reason
    unc = runtime_uncached(gen)
    for s, pkg, t in [x for x in pick if f"{x[1]}#{x[2]}" in unc]:
        print(f"  skip {s}#{t}: uncached at `tt-cache run` time, nothing cached to verify (not rebuilt): {unc[f'{pkg}#{t}']}")
    dropped = [f"{s}#{t}" for s, pkg, t in pick if f"{pkg}#{t}" in unc]
    pick = [x for x in pick if f"{x[1]}#{x[2]}" not in unc]
    if not pick:
        print("tt-cache verify: every sampled task ran uncached: nothing verified (pick another --seed)", file=sys.stderr)
        return 2
    tasks = sorted({t for _, _, t in pick})
    pkgs = [pkg for _, pkg, _ in pick]
    restored = {(s, t): outputs(gen, s, t) for s, _, t in pick}
    hit = hits(gen)

    # 3. from scratch, cache off, somewhere else
    n = copy_checkout(root, copy)
    env = {k: v for k, v in os.environ.items() if k not in ("RUSTC_WRAPPER", "TURBO_API", "TURBO_TOKEN", "TURBO_TEAM")}
    env.update(TT_CACHE_VERIFY_COPY="1", TT_CACHE_OFF="1", TT_CACHE_SALT=f"verify-{seed}-{os.getpid()}", TT_CACHE_STORE_RESTORE_BUDGET="0")
    # no shared compiler servers: a Roslyn VBCSCompiler / Razor server already running OUTSIDE the namespace would compile
    # against the real checkout's paths (it does not see the mounted copy), and the copy's obj/ would stay empty
    env.update(UseSharedCompilation="false", UseRazorBuildServer="false")
    env.pop("TT_CACHE_LOCKED", None)
    # the bind that will be used: the scratch copy over the REAL checkout path.  A task whose outputs embed the checkout path
    # cannot be rebuilt anywhere else: without the bind that is a setup error, never a silent pass
    need = needs_same_path(gen, pick)
    prefix = same_path_prefix(copy, root)
    if need and prefix is None:
        print(f"tt-cache verify: setup error: {', '.join(need)} must be rebuilt at {root}, but mounting the copy there failed "
              f"(not rebuilt at the scratch path: the outputs embed the checkout path)", file=sys.stderr)
        return 2
    where = f"at {root} (private mount of the copy)" if prefix else f"in {copy}"
    print(f"tt-cache verify: rebuilding from scratch {where} ({n} files copied, cache disabled)")
    r = tt_run(root if prefix else copy, tasks, pkgs, env, force=True, prefix=prefix, extra=rest)
    if r.returncode:
        print(r.stdout[-3000:] + r.stderr[-3000:], file=sys.stderr)
        print(f"tt-cache verify: the from-scratch rebuild failed (rc={r.returncode})", file=sys.stderr)
        return 2
    fresh = {(s, t): outputs(copy / ".turboturbo", s, t) for s, _, t in pick}

    # 4. compare (a task uncached at run time in either tree has no cached result: skipped, with its reason)
    unc = runtime_uncached(copy / ".turboturbo")
    bad, ver, fresh_only, skipped, quiet = compare(pick, restored, fresh, hit, noise_rules(), unc,
                                                    {(s, t): output_roots(gen, s, t) for s, _, t in pick})
    skipped = dropped + skipped
    tree = hashlib.sha256(json.dumps(sorted((f"{s}#{t}", sorted((restored[(s, t)] or {}).items())) for s, _, t in pick)).encode())
    print(f"tt-cache verify: {'FAILED' if bad else 'passed'} ({ver}/{len(pick)} cache hits verified identical, {fresh_only} baseline "
          f"miss(es) compared fresh-vs-fresh only, {bad} mismatch(es), {len(skipped)} task(s) skipped as uncached at run time, "
          f"{quiet} known-noise file(s) not byte-compared; seed {seed}; outputs {tree.hexdigest()[:12]})")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

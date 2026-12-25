#!/usr/bin/env python3
"""tt-cache run summary: per-task hit/miss + time saved (turbo --summarize JSON), store restores vs fresh (tt-cache timings)."""
import glob
import json
import os
import re
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from layout import LOCAL  # noqa: E402


def load(p):
    try:
        return json.loads(Path(p).read_text())
    except (OSError, ValueError):
        return None


def fmt(ms):
    return f"{ms / 1000:.1f}s" if ms >= 100 else f"{ms:.0f}ms"


def cache_mode_line(gen, cl) -> str:
    """the cache mode this run REALLY had (state/cache-mode: `off` = TT_CACHE_OFF=1, else the TURBO_CACHE turbo ran with)"""
    def rd(n):
        try:
            return (gen / LOCAL / "state" / n).read_text().strip()
        except OSError:
            return None
    end = rd("cache-mode") or "?"
    mode = rd("cache-mode-start") or end           # what turbo started with; a later breaker trip is reported on its own
    trip = ("; remote dropped MID-RUN (circuit breaker tripped: the rest of the run used the local cache only)"
            if "remote:" in mode and "remote:" not in end else "")
    return _mode_line(mode, cl) + trip


def _mode_line(mode, cl) -> str:
    if mode == "off":
        return "CACHE WRITES off, remote reads off (TT_CACHE_OFF=1: local turbo cache only)"
    reads = "remote reads on" if "remote:r" in mode else f"remote reads OFF (no usable read SAS / cache service not up: .turboturbo/{LOCAL}/state/turbo-server.log)"
    if "remote:rw" in mode:
        return f"CACHE WRITES enabled, {reads}"
    if cl.get("wanted") and not cl.get("clean"):
        return f"CACHE WRITES DISABLED (checkout not clean), {reads}"
    if cl.get("wanted"):
        return f"CACHE WRITES off (not a writer: untrusted run, read-only SAS or no remote), {reads}"
    return f"CACHE WRITES off (TT_CACHE_WRITE!=1), {reads}"


def dncache_lines(gen) -> list[str]:
    """the .NET per-project compile cache of this run (tt-gen/dncache.py stats); [] when no solution build ran with it"""
    if not (gen / LOCAL / "state" / "dncache" / "events").is_dir():
        return []
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import dncache
        s = dncache.stats(gen)
    except Exception:                                    # the summary never fails on it
        return []
    if not s["nodes"]:
        return []
    remote = f" ({s['remote_hits']} from remote)" if s["remote_hits"] else ""
    up = f" / {s['uptodate']} up to date (skipped by MSBuild)" if s["uptodate"] else ""
    out = [f"  dotnet compile cache: {s['nodes']} project builds: {s['hits']} hit{remote} / {s['misses']} miss / "
           f"{s['uncached']} uncached{up}; {s['compiles']} compiled; {s['saved']} new entr{'y' if s['saved'] == 1 else 'ies'}"
           + (" (kept locally; only a trusted CI writer uploads)" if s["queued"] else " (local only)" if s["saved"] else "")]
    if s["reasons"]:
        out.append("    uncached: " + "; ".join(f"{r} ({n})" for r, n in sorted(s["reasons"].items(), key=lambda x: (-x[1], x[0]))))
    if s["path_reasons"]:
        why = sorted(s["path_reasons"].items(), key=lambda x: (-x[1], x[0]))
        out.append(f"    reusable only at this checkout path: {s['path_bound']}: " + "; ".join(f"{r} ({n})" for r, n in why[:6]) + (" ..." if len(why) > 6 else ""))
    if s["errors"]:
        uniq = sorted(set(s["errors"]))
        out.append(f"    problems ({len(s['errors'])}, the builds compiled instead): " + "; ".join(uniq[:4]) + (" ..." if len(uniq) > 4 else ""))
    return out


def sccache_lines(d, width=4) -> list[str]:
    """`sccache --show-stats --stats-format=json` of this run's own server -> compact lines; [] when it saw no compile"""
    try:
        st = d["stats"]
        if not st.get("compile_requests"):
            return []

        def counts(k):                                          # per language: rustc, and the C/C++ that build scripts compile
            return (st.get(k) or {}).get("counts", {})

        def avg(k, n):
            t = st.get(k) or {}
            return f"{(t.get('secs', 0) * 1e3 + t.get('nanos', 0) / 1e6) / n:.0f}ms" if n else None
        hits, miss = counts("cache_hits"), counts("cache_misses")
        langs = []
        for lang in sorted(set(hits) | set(miss) | {"Rust"}, key=lambda x: (x != "Rust", x)):
            h, m = hits.get(lang, 0), miss.get(lang, 0)
            langs.append(f"{lang} {h} hit / {m} miss" + (f" ({100 * h / (h + m):.0f}% hit rate)" if h + m else ""))
        # the location names the backend only; anything that could carry a credential is cut all the same
        loc = re.split(r"[?;]|SharedAccessSignature|sig=", str(d.get("cache_location") or "?"))[0].strip()
        out = [f"  sccache ({loc}): {'; '.join(langs)}"]
        why = sorted((st.get("not_cached") or {}).items(), key=lambda x: (-x[1], x[0]))
        n = st.get("requests_not_cacheable", 0)
        if n:
            top = ", ".join(f"{k if k != '-' else 'reads stdin'} {v}" for k, v in why[:width])
            out.append(f"    not cacheable: {n} calls" + (f" ({top}{', ...' if len(why) > width else ''})" if top else ""))
        bad = {"errors": sum(counts("cache_errors").values()), "read errors": st.get("cache_read_errors", 0),
               "write errors": st.get("cache_write_errors", 0), "timeouts": st.get("cache_timeouts", 0)}
        t = [f"{k} {v}" for k, v in bad.items()]
        rd, wr = avg("cache_read_hit_duration", sum(hits.values())), avg("cache_write_duration", st.get("cache_writes", 0))
        t += [f"avg read {rd}"] * bool(rd) + [f"avg write {wr}"] * bool(wr)
        return out + ["    cache " + ", ".join(t)]
    except (KeyError, TypeError, ValueError, AttributeError):
        return []


def merge(runs):
    """ONE final status per task over every turbo pass of this `tt-cache run` (the refusal retry, the --force rebuilds): a task that
    executed in any pass is a MISS (time = all its executions), never the HIT of a later pass that restored what an earlier pass
    built; it is FAIL if its last execution failed.  Only a task that never executed is a HIT."""
    by = {}
    for run in runs:
        for t in run.get("tasks", []):
            c = t.get("cache", {}) or {}
            ex = t.get("execution") or {}
            e = by.setdefault(t["taskId"], {"taskId": t["taskId"], "status": "HIT", "ran": 0, "passes": 0, "saved": 0,
                                             "source": "local"})
            if c.get("status") == "HIT":
                if e["passes"] == 0:
                    e["saved"] = c.get("timeSaved", 0)
                    e["source"] = "local" if c.get("source") == "LOCAL" else "remote"
                continue
            e["passes"] += 1
            e["ran"] += max(0, ex.get("endTime", 0) - ex.get("startTime", 0))
            e["status"] = "MISS" if ex.get("exitCode", 0) == 0 else "FAIL"
    return list(by.values())


def profile_lines(gen: Path) -> list[str]:
    """state/profile.tsv (phase boundaries written by bin/tt-cache, stage.py, dncache.py) as durations, in time order"""
    import time
    try:
        rows = [ln.split("\t") for ln in (gen / LOCAL / "state" / "profile.tsv").read_text("utf-8").splitlines() if "\t" in ln]
        rows = sorted(((float(t), name) for name, t in rows), key=lambda r: r[0])
    except (OSError, ValueError):
        return []
    if not rows:
        return []
    out = ["  profile (TT_CACHE_PROFILE=1):"]
    for (t, name), nxt in zip(rows, rows[1:] + [(time.time(), "")]):
        out.append(f"    {nxt[0] - t:7.2f}s  {name}")
    out.append(f"    {rows[-1][0] - rows[0][0]:7.2f}s  total to the summary")
    return out


def main(root):
    gen = Path(root) / ".turboturbo"
    runs = sorted(glob.glob(str(gen / ".turbo/runs/*.json")), key=os.path.getmtime)
    if not runs:
        print("tt-cache: no turbo run summary found")
        return 1
    tasks = merge([load(r) or {} for r in runs])
    print("\n== tt-cache summary ==")
    refused = load(gen / LOCAL / "state" / "uncached.json") or {}
    manifest = (load(gen / "manifest.json") or {}).get("projects", {})
    hits = miss = failed = 0
    saved = ran = 0
    for t in sorted(tasks, key=lambda t: t["taskId"]):
        name = t["taskId"].replace("@tt-cache/", "")
        slug, _, task = name.partition("#")
        if t["status"] == "HIT":
            hits += 1
            ms = t["saved"]
            if not ms:   # remote artifacts carry no duration: use the one staged inside the cached output
                mf = load(gen / "pkgs" / slug / "out" / task / "MANIFEST") or {}
                ms = mf.get("ms", 0)
            saved += ms
            print(f"  HIT  {name:<30} {t['source']:<6} saved {fmt(ms)}")
            continue
        ran += t["ran"]
        again = f" in {t['passes']} passes" if t["passes"] > 1 else ""
        if t["status"] == "FAIL":
            failed += 1
            print(f"  FAIL {name:<30} ran {fmt(t['ran'])}{again}")
        else:
            miss += 1
            print(f"  MISS {name:<30} ran {fmt(t['ran'])}{again}")
        why = refused.get(t["taskId"]) or manifest.get(slug, {}).get("uncached", {}).get(task)
        if why:
            print(f"       UNCACHED: {why}")
    if any(t["status"] != "HIT" and manifest.get(t["taskId"].replace("@tt-cache/", "").partition("#")[0], {}).get("lang") == "rust"
           for t in tasks):
        print("".join(x + "\n" for x in sccache_lines(load(gen / LOCAL / "state" / "sccache-stats.json"))), end="")
    print("".join(x + "\n" for x in dncache_lines(gen)), end="")
    stores = []
    td = gen / LOCAL / "state/timings"
    gitroot = (subprocess.run(["git", "-C", root, "rev-parse", "--show-toplevel"], capture_output=True, text=True).stdout.strip()
               or root)
    bench = load(os.environ.get("TT_CACHE_BENCH_FILE") or Path(gitroot) / ".tt-cache/bench.json") or {}
    for f in sorted(td.glob("*.json")) if td.is_dir() else []:
        if f.name.endswith((".save.json", ".bench.json")):
            continue
        d = load(f)
        if not d:
            continue
        r = d.get("download_ms", 0) + d.get("extract_ms", 0)
        fresh = (bench.get(d["tool"]) or {}).get("fresh_install_ms")
        inst = (bench.get(d["tool"]) or {}).get("install_after_restore_ms", 0)
        if not d.get("hit"):
            stores.append(f"  store {d['tool']:<6} {d.get('status', 'miss')} (restore not used)")
            continue
        flag = ""
        if fresh is not None and r + inst >= fresh:
            flag = "  <-- SLOWER than fresh install"
        stores.append(f"  store {d['tool']:<6} restore {fmt(r)} (+{fmt(inst)} install) vs fresh {fmt(fresh) if fresh is not None else 'n/a (run tt-cache store bench)'}{flag}")
    if stores:
        print("\n".join(stores))
    pi = gen / LOCAL / "state/pnpm-install.sec"
    if pi.exists():
        print(f"  pnpm install (workspace) {pi.read_text()}s")
    wall = os.environ.get("TT_CACHE_WALL_SEC", "?")
    seen = set()
    for slug, pr in sorted(manifest.items()):                  # turboturbo.toml overrides in effect: what is cached by exception
        for o in pr.get("overrides", []):
            line = f"  OVERRIDE: {o.get('project', slug)} {o['kind']}={o['value']} ({o['detail']})"
            if line not in seen:
                seen.add(line)
                print(line)
    if any(pr.get("lang") == "dotnet" and pr.get("tasks") for pr in manifest.values()):
        print("  DIFFERS FROM NATIVE: .NET builds run with -p:EnableSourceControlManagerQueries=false "
              "-p:IncludeSourceRevisionInInformationalVersion=false: no commit SHA in InformationalVersion, no SourceLink in the pdbs "
              "(a cached assembly must not carry the commit it was first built at)")
    cl = load(gen / LOCAL / "state" / "clean.json")
    if cl is not None:
        print("  " + cache_mode_line(gen, cl) + f": checkout {'clean' if cl.get('clean') else 'NOT clean'}"
              + ("" if cl.get("clean") else f" ({cl.get('count', 0)} untracked/ignored file(s): {', '.join(cl.get('paths', []))}"
                 f"{' ...' if cl.get('count', 0) > len(cl.get('paths', [])) else ''})"))
    if os.environ.get("TT_CACHE_PROFILE") == "1":
        print("\n".join(profile_lines(gen)))
    print(f"  TOTAL {hits} hit / {miss} miss{f' / {failed} FAILED' if failed else ''} of {len(tasks)} tasks; time saved by cache {fmt(saved)}; "
          f"executed {fmt(ran)}; wall {wall}s")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))

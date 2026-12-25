#!/usr/bin/env python3
"""Exercise the fixture's compiler cache from clean checkouts and compare with clean builds."""
import argparse
from contextlib import contextmanager, nullcontext
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import zipfile

from scenarios import SCENARIOS, sln, tfm

HERE = Path(__file__).resolve().parent


def run(cmd, cwd, **overrides):
    env = os.environ | {"TT_CACHE_LOCATION": "", "TT_CACHE_WRITE": ""} | overrides
    result = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
    if result.returncode:
        raise RuntimeError(f"{cmd} in {cwd}\n{result.stdout[-12000:]}\n{result.stderr[-4000:]}")
    return result.stdout.strip()


def build(checkout, workers, cache="", save=False, properties=(), fresh_servers=False):
    scratch = tempfile.TemporaryDirectory(prefix="ttvc-") if fresh_servers else nullcontext()
    with scratch as server_root:
        env = {"TT_CACHE_LOCATION": str(cache), "TT_CACHE_WRITE": "1" if save else ""}
        if server_root:
            env.update(TMPDIR=server_root, TEMP=server_root, TMP=server_root, DOTNET_CLI_USE_MSBUILD_SERVER="0")
        try:
            started = time.monotonic()
            run(["dotnet", "build", sln(checkout), "-nologo", "-v:q", f"-m:{workers}", "-nr:false",
                 "-bl:build.binlog;ProjectImports=None", "-logger:SpikeCache.CompileLog,../tool/SpikeCache.dll;build.events",
                 *properties], checkout, **env)
            elapsed = time.monotonic() - started
        finally:
            if server_root:
                run(["dotnet", "build-server", "shutdown"], checkout, **env)
    compiles, events = [], {}
    for entry in (checkout / "build.events").read_text().splitlines():
        project, result = entry.split(" ", 1)
        if result == "Csc":
            compiles.append(project)
        else:
            _, outcome, *key = result.split()
            events[project] = (outcome, key)
    return {"seconds": round(elapsed, 3), "compiled": sorted(compiles), "cache_events": events}


def fingerprint(checkout):
    paths = [*checkout.glob("*/bin/**/*"), *checkout.glob("*/obj/**/ref/*.dll")]
    return {
        path.relative_to(checkout).as_posix(): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in paths if path.is_file()
    }


def execute_apps(checkout):
    framework = tfm(checkout)
    programs = sorted(checkout.glob("Tests.*")) + sorted(checkout.glob("App.*"))
    return {
        project.name: run(["dotnet", f"{project.name}/bin/Debug/{framework}/{project.name}.dll"], checkout)
        for project in programs
    }


def compare(actual, expected):
    got, want = fingerprint(actual), fingerprint(expected)
    if got != want:
        differences = [name for name in sorted(got.keys() | want.keys()) if got.get(name) != want.get(name)]
        raise AssertionError(f"{actual} differs from {expected}: {differences[:25]}")
    return len(got)


@contextmanager
def remote_cache(directory, latency_ms, megabits):
    """Serve the real cache artifacts over loopback with configured RTT and shared goodput."""
    lock = threading.Lock()
    next_slot = 0.0

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *_):
            pass

        def do_GET(self):
            nonlocal next_slot
            started = time.monotonic()
            filename = directory / self.path.rsplit("/", 1)[-1]
            data = filename.read_bytes() if filename.suffix == ".zip" and filename.is_file() else b""
            with lock:
                slot = max(started + latency_ms / 1000, next_slot)
                next_slot = slot + len(data) * 8 / (megabits * 1_000_000)
                end = next_slot
            time.sleep(max(0, end - time.monotonic()))
            self.send_response(200 if data else 404)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            if data:
                self.wfile.write(data)

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.daemon_threads = True
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def fixture(out, args):
    source = out / "source"
    run([sys.executable, str(HERE / "gen.py"), str(source), "--domains", str(args.domains),
         "--files", str(args.files), "--methods", str(args.methods), "--tfm", args.tfm,
         "--solution", args.solution], out)
    # Use the same logical source path in each checkout. No bin/obj or NuGet restore
    # state crosses checkouts.
    props = source / "Directory.Build.props"
    deterministic = """<Deterministic>true</Deterministic>
    <PathMap>$(MSBuildThisFileDirectory)=/_/</PathMap>
    <RuntimeIdentifier Condition="'$(SpikeRuntimeIdentifier)' != '' and '$(MSBuildProjectName)' != 'Core.Generators'">$(SpikeRuntimeIdentifier)</RuntimeIdentifier>"""
    props.write_text(props.read_text().replace("<Deterministic>true</Deterministic>", deterministic))
    (source / "Directory.Build.targets").write_text(
        '<Project>\n'
        '  <PropertyGroup><SpikeFixtureRoot>$(MSBuildThisFileDirectory)</SpikeFixtureRoot></PropertyGroup>\n'
        '  <Import Project="../tool/SpikeCache.targets" />\n'
        '</Project>\n')
    tool = out / "tool"
    tool.mkdir()
    if args.tool:
        shutil.copy2(args.tool / "SpikeCache.dll", tool)
    else:
        run(["dotnet", "build", str(HERE / "compile-cache"), "-o", str(tool), "-v:q",
             f"-p:SpikeToolFramework={args.tfm}"], out)
    shutil.copy2(HERE / "compile-cache/SpikeCache.targets", tool)
    return source


def verify_case(source, out, scenario, trial, stores, args, expected_total):
    checkouts = {
        mode: prepare(source, out, f"{scenario}-{trial}-{mode}", scenario)
        for mode in ["clean", *stores]
    }
    # Reuse the clean control for each cache mode in a trial and rotate its position.
    ordered = list(checkouts)
    rotation = (trial - 1) % len(ordered)
    builds = {}
    for mode in ordered[rotation:] + ordered[:rotation]:
        builds[mode] = build(checkouts[mode], args.workers, cache=stores.get(mode, ""),
                             fresh_servers=args.fresh_servers)
    cold = builds["clean"]
    assert len(cold["compiled"]) == expected_total, cold
    expected_apps = execute_apps(checkouts["clean"])

    for mode in stores:
        cached = builds[mode]
        assert len(cached["cache_events"]) == expected_total, cached
        for project, (result, _) in cached["cache_events"].items():
            assert (project in cached["compiled"]) == (result == "miss"), (project, result)
        if mode == "empty":
            assert cached["compiled"] == cold["compiled"], cached
        expected_compiles = {
            "noop": [], "leaf-internal": [f"Services.01[{args.tfm}]"],
            "core-internal": [f"Core.Common[{args.tfm}]"], "embedded-resource": [f"Services.00[{args.tfm}]"],
        }
        if mode != "empty" and scenario in expected_compiles:
            assert cached["compiled"] == expected_compiles[scenario], cached

        count = compare(checkouts[mode], checkouts["clean"])
        apps = execute_apps(checkouts[mode])
        assert apps == expected_apps, (checkouts[mode], apps)
        if scenario == "leaf-internal":
            assert apps["App.Api"].splitlines()[1].endswith("!"), apps["App.Api"]
        if scenario == "branch-switch":
            assert apps["App.Api"].splitlines()[1] == "1:one:3,2:two:3!", apps["App.Api"]
        yield {"scenario": scenario, "trial": trial, "mode": mode, "cached": cached, "cold": cold, "outputs": count}

    if not args.keep:
        for directory in checkouts.values():
            for project in directory.iterdir():
                if project.is_dir():
                    for name in ("bin", "obj"):
                        if (product := project / name).is_dir():
                            shutil.rmtree(product)

def prepare(source, out, name, scenario="noop"):
    checkout = out / name
    shutil.copytree(source, checkout, copy_function=shutil.copy)
    SCENARIOS[scenario][2](checkout)
    return checkout


def recovery(source, out, cache, seed, args):
    project = f"Services.01[{args.tfm}]"
    original = cache / f'{seed["cache_events"][project][1][0]}.zip'
    original.rename(backup := original.with_suffix(".backup"))
    try:
        # Valid ZIP with the compiler DLL, truncated at the archive-entry level.
        with zipfile.ZipFile(backup) as good, zipfile.ZipFile(original, "w") as incomplete:
            dll = good.namelist()[0]
            incomplete.writestr(dll, good.read(dll))
        checkout = prepare(source, out, "incomplete-entry")
        recovered = build(checkout, args.workers, cache, save=True)
        assert recovered["compiled"] == [project], recovered
        assert recovered["cache_events"][project][1][-1] == "(InvalidDataException)", recovered
        compare(checkout, out / "seed")
        retried = prepare(source, out, "incomplete-entry-retry")
        result = build(retried, args.workers, cache)
        assert result["compiled"] == [], result
        compare(retried, out / "seed")
        return {"recovered": recovered, "retry": result}
    finally:
        backup.replace(original)


def variants(source, out, cache, args):
    results = {}
    for name, properties in {"release": ("-p:Configuration=Release",),
                              "rid": (f"-p:SpikeRuntimeIdentifier={args.rid}",)}.items():
        seed = prepare(source, out, f"{name}-seed")
        run1 = build(seed, args.workers, cache, save=True, properties=properties)
        project_tfms = args.domains * 4 + 8
        expected = project_tfms - 1 if name == "rid" else project_tfms
        assert len(run1["compiled"]) == expected, run1
        restored = prepare(source, out, f"{name}-restored")
        run2 = build(restored, args.workers, cache, properties=properties)
        assert not run2["compiled"], run2
        compare(restored, seed)
        results[name] = {"seed": run1, "restored": run2}
    return results


def branch_round_trip(source, out, cache, args):
    branch = prepare(source, out, "branch-seed", "branch-switch")
    branch_build = build(branch, args.workers, cache, save=True)
    result = {"branch_build": branch_build}
    for ref, scenario, reference in [("A", "noop", out / "seed"), ("B", "branch-switch", branch),
                                      ("A-again", "noop", out / "seed")]:
        checkout = prepare(source, out, f"switch-{ref}", scenario)
        result[ref] = build(checkout, args.workers, cache)
        assert not result[ref]["compiled"], result[ref]
        compare(checkout, reference)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path, help="new directory for generated checkouts and results")
    parser.add_argument("--tfm", default="net10.0")
    parser.add_argument("--solution", choices=["sln", "slnx"], default="slnx")
    parser.add_argument("--domains", type=int, default=12)
    parser.add_argument("--files", type=int, default=6)
    parser.add_argument("--methods", type=int, default=40)
    parser.add_argument("--workers", type=int, default=6)
    parser.add_argument("--scenarios", choices=SCENARIOS, nargs="+")
    parser.add_argument("--repeats", type=int, default=1)
    parser.add_argument("--modes", choices=["local", "remote", "empty"], nargs="+", default=["local"])
    parser.add_argument("--latency-ms", type=float, default=20)
    parser.add_argument("--megabits", type=float, default=100)
    parser.add_argument("--extras", action="store_true", help="test incomplete entries, branch switches, Release and RID")
    parser.add_argument("--rid", default="linux-x64")
    parser.add_argument("--fresh-servers", action="store_true", help="isolate build servers for each timed build")
    parser.add_argument("--keep", action="store_true", help="keep every built bin/obj directory")
    parser.add_argument("--tool", type=Path, help="reuse a prebuilt tool directory")
    args = parser.parse_args()
    if min(args.domains, args.files) < 2:
        parser.error("scenarios require at least two domains and two files per project")
    if min(args.repeats, args.workers, args.megabits) <= 0 or args.latency_ms < 0:
        parser.error("repeats, workers and megabits must be positive and latency must be nonnegative")
    if args.tool:
        args.tool = args.tool.resolve()
    args.out = args.out.resolve()
    args.out.mkdir(parents=True)
    out = args.out
    source = fixture(out, args)
    cache, empty = out / "cache", out / "empty"
    cache.mkdir()
    empty.mkdir()
    seed_checkout = prepare(source, out, "seed")
    total = args.domains * 4 + 8
    seed = build(seed_checkout, args.workers, cache, save=True)
    assert len(seed["compiled"]) == len(list(cache.glob("*.zip"))) == total, seed
    print(f"Seeded {total} project-TFM entries in {seed['seconds']}s", flush=True)
    report = {
        "sdk": run(["dotnet", "--version"], out),
        "options": vars(args),
        "seed": seed,
        "cache_bytes": sum(entry.stat().st_size for entry in cache.glob("*.zip")),
        "cases": [],
    }
    report["options"]["out"] = str(out)
    report["options"]["tool"] = str(args.tool) if args.tool else None

    def save_report():
        (out / "results.json").write_text(json.dumps(report, indent=2) + "\n")

    save_report()
    server = remote_cache(cache, args.latency_ms, args.megabits) if "remote" in args.modes else nullcontext()
    with server as endpoint:
        endpoints = {"local": cache, "empty": empty, "remote": endpoint}
        stores = {mode: endpoints[mode] for mode in args.modes}
        for iteration in range(1, args.repeats + 1):
            for scenario in args.scenarios or list(SCENARIOS):
                for row in verify_case(source, out, scenario, iteration, stores, args, total):
                    mode = row["mode"]
                    report["cases"].append(row)
                    save_report()
                    cached = row["cached"]
                    print(f"{scenario:25} {mode:6} #{iteration}: {cached['seconds']:6.2f}s cached / "
                          f"{row['cold']['seconds']:6.2f}s clean, {len(cached['compiled']):2}/{total} Csc, "
                          f"{row['outputs']} equal output files", flush=True)
    if args.extras:
        report["extras"] = {
            "incomplete_entry": recovery(source, out, cache, seed, args),
            "branch_round_trip": branch_round_trip(source, out, cache, args),
            "variants": variants(source, out, cache, args),
        }
        print("Incomplete entry, A/B/A branch switch, Release and RID checks passed.", flush=True)
    for mode in args.modes:
        for scenario in args.scenarios or list(SCENARIOS):
            rows = [r for r in report["cases"] if r["mode"] == mode and r["scenario"] == scenario]
            cold = statistics.median(r["cold"]["seconds"] for r in rows)
            cached = statistics.median(r["cached"]["seconds"] for r in rows)
            print(f"{mode:6} {scenario:25} median across {len(rows)}: {cached:.2f}s vs {cold:.2f}s ({cold/cached:.2f}x)")
    save_report()


if __name__ == "__main__":
    main()

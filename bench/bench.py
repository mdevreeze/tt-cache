#!/usr/bin/env python3
"""Builds real open-source projects without and with tt-cache, one build at a time, each in a container of its own.  See README.md.

  bench.py list                      the projects
  bench.py check [selection]         only the normal build, once: is a project usable here?
  bench.py run [selection]           the normal build, tt-cache with an empty cache and a full cache, and tt-cache on the project's next commits
  bench.py report [file]             the table of a results file (default: the newest)
"""
import argparse
import base64
import datetime
import fcntl
import gzip
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tempfile
import time
import tomllib
from collections import Counter
from pathlib import Path

HERE = Path(__file__).resolve().parent
S3_IMAGE = "versity/versitygw@sha256:6c597c8e9f7aa4ea25ebc1c414349949d1b385a08eac84705e1ec2a876bb8158"
SCENARIOS = {"baseline": "normal build", "empty": "tt-cache, empty cache", "full": "tt-cache, full cache", "commit-normal": "normal build, next commits", "commit": "tt-cache, next commits"}
MIN_FREE_GB = 20
LOCK = Path("/tmp/tt-bench.lock")       # one for the machine, whatever --work says
# The targets of docs/kpis.md that a run can check
SAVED, FASTER, SLOWEST, CHECKSUM_SECONDS, CHECKSUM_SHARE = 0.3, 0.9, 1.05, 0.5, 0.02
BUSY = 0.10                             # more than this share of the CPUs in use by something else: the time is not reliable
# the same in every run, so that no tool behaves differently between the two sides; tt-cache writes only in what looks like trusted CI
CI_ENV = {"CI": "true", "GITHUB_ACTIONS": "true", "GITHUB_EVENT_NAME": "push"}
PROXY = [k for k in ("HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy") if os.environ.get(k)]


def docker(*args, **kw):
    return subprocess.run(["docker", *args], check=kw.pop("check", True), text=True, **kw)


def output(*args, cwd=None):
    return subprocess.run(args, check=True, text=True, capture_output=True, cwd=cwd).stdout.strip()


def cpu_in_use(seconds=2):
    """the share of all CPUs that is busy right now, also in other containers. The load average would still show the build before"""
    def ticks():
        t = [int(x) for x in Path("/proc/stat").read_text().split("\n", 1)[0].split()[1:9]]
        return sum(t), t[3] + t[4]                                   # all, idle + waiting for the disk
    (all0, idle0), _, (all1, idle1) = ticks(), time.sleep(seconds), ticks()
    return 1 - (idle1 - idle0) / max(all1 - all0, 1)


def cpu_model():
    """as the machine calls it. A virtual machine can hide the real name"""
    names = re.findall(r"^model name\s*:\s*(.+)$", Path("/proc/cpuinfo").read_text(), re.M)
    return names[0] if names else platform.machine()


def wait_until_quiet(limit=120):
    end = time.monotonic() + limit
    while (busy := cpu_in_use()) > BUSY and time.monotonic() < end:
        time.sleep(3)
    return round(busy, 2)


def load_projects():
    conf = tomllib.loads((HERE / "projects.toml").read_text("utf-8"))
    projects = []
    for p in conf["project"]:
        projects.append({"normal_each": False, "apt": "", "adopt": "true", "tt_args": "", "config": "", **conf["language"][p["language"]], **p})
    names = [p["name"] for p in projects]
    if len(set(names)) != len(names):
        sys.exit("bench: two projects have the same name")
    return projects


def select(projects, args):
    wanted = [p for p in projects if (not args.only or p["name"] in args.only) and (not args.language or p["language"] in args.language)]
    unknown = set(args.only) - {p["name"] for p in projects}
    if unknown or not wanted:
        sys.exit(f"bench: no such project: {', '.join(sorted(unknown)) or 'nothing selected'}")
    return wanted


class Bench:
    def __init__(self, args):
        self.args = args
        self.work = Path(args.work).resolve()
        self.id = secrets.token_hex(4)
        started = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
        self.out = self.work / "results" / f"{started}-{args.command}"
        self.logs = self.out / "logs"
        self.logs.mkdir(parents=True)
        (self.work / "src").mkdir(exist_ok=True)
        # a proxy on this machine's loopback address can only be reached from the host's network
        loopback = any(h in os.environ.get("HTTPS_PROXY", "") for h in ("127.0.0.1", "localhost"))
        self.network = "host" if loopback else f"tt-bench-{self.id}"
        self.s3 = f"tt-bench-s3-{self.id}"
        self.key = secrets.token_hex(16)
        self.port = 7070
        if loopback:
            with socket.socket() as sock:
                sock.bind(("127.0.0.1", 0))
                self.port = sock.getsockname()[1]
        self.tt_commit = None

    # ---------------------------------------------------------------------------------------------- images
    def checkout(self, p):
        """the project at `base` with `commits` on top of it, kept between runs"""
        d = self.work / "src" / p["name"]
        done, key = d / ".git/bench-commits", " ".join([p["base"], *p["commits"]])
        if not done.is_file() or done.read_text() != key:
            shutil.rmtree(d, ignore_errors=True)
            d.mkdir()
            identity = ["-c", "user.name=bench", "-c", "user.email=bench@localhost"]
            for cmd in (["init", "-q"], ["remote", "add", "origin", f"https://github.com/{p['repo']}"],
                        ["fetch", "-q", "--depth", "2", "origin", p["base"], *p["commits"]], ["checkout", "-q", "--detach", p["base"]]):
                subprocess.run(["git", *cmd], cwd=d, check=True)
            for c in p["commits"]:                 # a merge commit counts as what it brought to the main branch
                merge = ["-m", "1"] if " " in output("git", "log", "-1", "--format=%P", c, cwd=d) else []
                subprocess.run(["git", *identity, "cherry-pick", *merge, c], cwd=d, check=True, stdout=subprocess.DEVNULL)
            done.write_text(key)
        return d

    @staticmethod
    def commits(p, d):
        """(id, title) of the next commits, oldest first"""
        return [(c[:7], output("git", "log", "-1", "--format=%s", c, cwd=d)) for c in p["commits"]]

    def build(self, target, log, src=None, project=None):
        """an image from a build context that has only what it needs"""
        with tempfile.TemporaryDirectory(dir=self.work) as tmp:
            ctx = Path(tmp)
            shutil.copy(HERE / "Dockerfile", ctx)
            shutil.copytree(HERE / "container", ctx / "container")
            for d in ("certs", "tt-cache", "src"):
                (ctx / d).mkdir()
            for i, ca in enumerate(self.args.ca):
                shutil.copy(ca, ctx / "certs" / f"{i}.crt")
            (ctx / "turboturbo.toml").write_text(project["config"] if project else "", "utf-8")
            if self.tt_commit:
                archive = subprocess.run(["git", "archive", self.tt_commit], cwd=HERE.parent, check=True, capture_output=True).stdout
                subprocess.run(["tar", "-x", "-C", ctx / "tt-cache"], input=archive, check=True)
                shutil.rmtree(ctx / "tt-cache" / "bench", ignore_errors=True)       # a change here is no other tt-cache
            if src:
                (ctx / "src").rmdir()
                subprocess.run(["cp", "-a", src, ctx / "src"], check=True)
            tag = f"tt-bench-{target}:{project['name'] if project else 'latest'}"
            cmd = ["build", "--progress=plain", "--target", target, "-t", tag, "--network", "host" if self.network == "host" else "default"]
            for k in PROXY:
                cmd += ["--build-arg", k]
            if project:
                cmd += ["--build-arg", f"APT={project['apt']}", "--build-arg", f"SETUP={project['setup']}", "--build-arg", f"COMMITS={len(project['commits'])}"]
                cmd += ["--build-arg", f"ADOPT={project['adopt']}"] if target == "tt" else []
            with open(log, "w") as f:
                r = docker(*cmd, str(ctx), check=False, stdout=f, stderr=subprocess.STDOUT)
        return tag if r.returncode == 0 else None

    # ---------------------------------------------------------------------------------------------- the shared cache
    def start_s3(self):
        if self.args.storage == "env":
            return
        port = ["--port", f"127.0.0.1:{self.port}"] if self.network == "host" else []
        docker("run", "-d", "--name", self.s3, "--network", self.network, "-e", "ROOT_ACCESS_KEY=bench", "-e", f"ROOT_SECRET_KEY={self.key}",
               "--entrypoint", "sh", S3_IMAGE, "-c", f"mkdir -p /data && exec versitygw {' '.join(port)} posix /data", stdout=subprocess.DEVNULL)
        time.sleep(2)
        if docker("exec", self.s3, "true", check=False, capture_output=True).returncode:
            log = docker("logs", self.s3, capture_output=True)
            sys.exit(f"bench: the S3 server does not start: {log.stdout[-500:]}{log.stderr[-500:]}")

    def new_bucket(self, name):
        """an empty shared cache, and the settings that point at it"""
        if self.args.storage == "env":
            # a real bucket is never emptied: another salt makes every key new
            keys = [k for k in os.environ if k.startswith("TT_CACHE_STORAGE_")]
            return {**{k: os.environ[k] for k in keys}, "TT_CACHE_SALT": name}
        docker("exec", self.s3, "sh", "-c", f"rm -rf /data/* && mkdir /data/{name}")
        host = "127.0.0.1" if self.network == "host" else self.s3
        s = {"URL": f"http://{host}:{self.port}/{name}", "PROVIDER": "s3", "REGION": "us-east-1", "KEY_ID": "bench", "KEY_SECRET": self.key,
             "READ_KEY_ID": "bench", "READ_KEY_SECRET": self.key}
        return {f"TT_CACHE_STORAGE_{k}": v for k, v in s.items()}

    # ---------------------------------------------------------------------------------------------- one build
    def measure(self, p, scenario, repeat, image, steps, env, commit=None):
        """commit: (id, title) of a next commit"""
        log = self.logs / f"{p['name']}-{scenario}-{repeat}{f'-{commit[0]}' if commit else ''}.log"
        name = f"tt-bench-{self.id}"
        if os.geteuid() == 0:                      # else a build that comes later finds more of its files in memory
            subprocess.run(["sync"])
            Path("/proc/sys/vm/drop_caches").write_text("3")
        busy = wait_until_quiet()
        cmd = ["run", "--rm", "--init", "--name", name, "--network", self.network]
        # values go through the environment, so that no key is on a command line
        env = {**CI_ENV, "BENCH_OUTPUTS": p["outputs"], **env}
        for k in [*PROXY, *env]:
            cmd += ["-e", k]
        cmd += [image, "/opt/bench/measure.sh", *(f"{k}={v}" for k, v in steps.items())]
        try:
            with open(log, "w") as f:
                r = docker(*cmd, check=False, stdout=f, stderr=subprocess.STDOUT, env={**os.environ, **env}, timeout=self.args.timeout * 60)
            last = [x for x in log.read_text("utf-8", "replace").splitlines() if x.startswith("@@bench ")]
            res = json.loads(last[-1][8:]) if last else {"rc": r.returncode or 1, "ms": {}}
        except subprocess.TimeoutExpired:
            docker("kill", name, check=False, capture_output=True)
            res = {"rc": 124, "ms": {}}
        if scenario == "baseline":
            self.expected = self.outputs(log)
        elif res["rc"] == 0 and self.expected and not commit:       # another commit can have other files
            missing = sorted((self.expected - self.outputs(log)).elements())
            res |= {"outputs": self.expected.total(), "missing": len(missing), "missing_examples": missing[:5]}
        res = {"project": p["name"], "language": p["language"], "base": p["base"], "scenario": scenario, "repeat": repeat, "cpu_in_use_before": busy,
               "seconds": round(sum(res["ms"].values()) / 1000, 1), **({"commit": commit[0], "title": commit[1]} if commit else {}), **res}
        self.record(res)
        hits = f", {res['cached']} of {res['tasks']} tasks from cache" if "tasks" in res else ""
        if res.get("missing"):
            hits += f", {res['missing']} of {res['outputs']} OUTPUT FILES MISSING, such as {res['missing_examples'][0]}"
        if busy > BUSY:
            hits += f", NOISY: something else used {busy:.0%} of the CPUs"
        what = f"  {'normal' if scenario == 'commit-normal' else 'tt-cache'} {commit[0]} {commit[1]}"[:58] if commit else SCENARIOS[scenario]
        print(f"  {what:<60}{res['seconds']:>8.1f} s{hits}{'' if res['rc'] == 0 else f'   FAILED ({res['rc']}), see {log}'}", flush=True)
        return res["rc"] == 0

    @staticmethod
    def outputs(log):
        """the files that a build left, by name. Bundlers put a hash of the content in names (`home-DE7-7vgP.js`), and it differs from build to build"""
        lines = [x for x in log.read_text("utf-8", "replace").splitlines() if x.startswith("@@outputs ")]
        names = gzip.decompress(base64.b64decode(lines[-1][10:])).decode().splitlines() if lines else []
        names = [x for x in names if "/.svelte-kit/__package__/" not in x]     # svelte-package works there
        names = [re.sub(r"[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}", "#", x) for x in names]
        return Counter(re.sub(r"[-.][\w-]{8,10}(?=(\.\w+)+$)", "-#", x) for x in names)

    def record(self, row):
        with open(self.out / "results.jsonl", "a") as f:
            f.write(json.dumps(row) + "\n")

    def project(self, p):
        print(f"{p['name']} ({p['language']}, {p['repo']} at {p['base'][:10]})", flush=True)
        free = shutil.disk_usage(self.work).free / 1e9
        if free < MIN_FREE_GB:
            sys.exit(f"bench: only {free:.0f} GB free, a build may need {MIN_FREE_GB}")
        src = self.checkout(p)
        images = []
        try:
            for target in ["project"] if self.args.command == "check" else ["project", "tt"]:
                log = self.logs / f"{p['name']}-image-{target}.log"
                image = self.build(target, log, src, p)
                if not image:
                    self.record({"project": p["name"], "language": p["language"], "scenario": f"image-{target}", "rc": 1})
                    print(f"  the {target} image FAILED, see {log}", flush=True)
                    return False
                images.append(image)
            native = {"fetch": p["fetch"], "build": p["build"]}
            tt = {"tt-cache": f"/opt/tt-cache/bin/tt-cache run --materialize {p['tt_task']} {p['tt_args']}".strip()}
            ok = True
            for n in range(1, (1 if self.args.command == "check" else self.args.repeat) + 1):
                ok &= self.measure(p, "baseline", n, images[0], native, {})
                if self.args.command == "check" or not ok:
                    break
                storage = self.new_bucket(f"{p['name']}-{self.id}-{n}")
                if not self.measure(p, "empty", n, images[1], tt, {**storage, "TT_CACHE_WRITE": "1"}):
                    return False
                ok &= self.measure(p, "full", n, images[1], tt, {"BENCH_AGAIN": "1", **{k: v for k, v in storage.items() if not k.startswith("TT_CACHE_STORAGE_KEY_")}})     # only the read key
                for i, commit in enumerate(self.commits(p, src), 1):
                    left = len(p["commits"]) - i
                    if p["normal_each"]:
                        ok &= self.measure(p, "commit-normal", n, images[0], native, {"BENCH_COMMIT": f"bench-pin~{left}"}, commit)
                    ok &= self.measure(p, "commit", n, images[1], tt, {**storage, "TT_CACHE_WRITE": "1", "BENCH_COMMIT": f"bench-{left}"}, commit)
            return ok
        finally:
            if images and not self.args.keep_images:
                docker("image", "rm", "-f", *images, check=False, capture_output=True)

    def run(self, projects):
        base = self.build("base", self.logs / "image-base.log")
        if not base:
            sys.exit(f"bench: the base image failed, see {self.logs}/image-base.log")
        if self.args.command == "run":
            self.tt_commit = output("git", "rev-parse", f"{self.args.ref}^{{commit}}", cwd=HERE.parent)
            if not self.build("ttbuild", self.logs / "image-ttbuild.log"):
                sys.exit(f"bench: tt-cache {self.args.ref} does not build, see {self.logs}/image-ttbuild.log")
        self.record({"scenario": "machine", "tt_cache": self.tt_commit, "cpus": os.cpu_count(), "cpu": cpu_model(),
                     "os": platform.freedesktop_os_release().get("PRETTY_NAME"), "disk_gb": round(shutil.disk_usage(self.work).total / 1e9), "kernel": platform.release(),
                     "memory_gb": round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 1e9, 1),
                     "storage": self.args.storage, "page_cache_dropped": os.geteuid() == 0})
        failed = []
        if self.network != "host":
            docker("network", "create", self.network, stdout=subprocess.DEVNULL)
        try:
            if self.args.command == "run":
                self.start_s3()
            for p in projects:
                try:
                    ok = self.project(p)
                except subprocess.CalledProcessError as e:
                    print(f"  FAILED: {e}", flush=True)
                    ok = False
                if not ok:
                    failed.append(p["name"])
        finally:
            docker("rm", "-f", self.s3, f"tt-bench-{self.id}", check=False, capture_output=True)
            if self.network != "host":
                docker("network", "rm", self.network, check=False, capture_output=True)
        text = report(self.out / "results.jsonl")
        (self.out / "report.md").write_text(text, "utf-8")
        print(f"\n{text}\nResults and logs: {self.out}")
        if failed:
            sys.exit(f"bench: failed: {', '.join(failed)}")


def next_commits(rows, name):
    """the mean time of tt-cache on the next commits, and that of the normal builds to compare it with: of the same commits, or else of `base`"""
    def times(scenario):
        return {(r.get("commit"), r["repeat"]): r["seconds"] for r in rows if r.get("project") == name and r["scenario"] == scenario and r["rc"] == 0}
    ours, same, base = times("commit"), times("commit-normal"), times("baseline")
    if any(r.get("project") == name and r["scenario"] == "commit-normal" for r in rows):
        ours = {k: t for k, t in ours.items() if k in same}            # a commit counts when both builds worked
        normal = [same[k] for k in ours]
    else:
        normal = [statistics.median(base.values())] if base else []
    return (statistics.mean(ours.values()), statistics.mean(normal)) if ours and normal else None


def kpis(rows):
    """the KPIs of docs/kpis.md that this run measures, as lines of a table"""
    def times(name, scenario, key="seconds"):
        return [r[key] for r in rows if r.get("project") == name and r["scenario"] == scenario and r["rc"] == 0 and key in r]
    names = dict.fromkeys(r["project"] for r in rows if "project" in r)
    normal = {n: statistics.median(t) for n in names if (t := times(n, "baseline"))}
    commits = {n: t for n in normal if (t := next_commits(rows, n))}
    lines = []
    if commits:
        share = {n: ours / same for n, (ours, same) in commits.items()}
        faster, slowest = sum(s < 1 for s in share.values()), max(share, key=share.get)
        saved = statistics.mean(1 - s for s in share.values())
        seconds = statistics.mean(same - ours for ours, same in commits.values())
        lines += [f"| Average build time saved | {saved:.0%}, {seconds:.1f} s per build | at least {SAVED:.0%} |",
                  f"| Projects that build faster | {faster} of {len(normal)} | at least {FASTER:.0%} |",
                  f"| Slowest project, compared with a normal build | {share[slowest]:.0%} ({slowest}) | at most {SLOWEST:.0%} |"]
    for key, what in (("checksums", "a fresh checkout"), ("checksums_again", "a repeat run")):
        sums = {n: statistics.median(t) for n in normal if (t := times(n, "full", key))}
        if sums:
            good, slowest = sum(s < CHECKSUM_SECONDS and s <= CHECKSUM_SHARE * normal[n] for n, s in sums.items()), max(sums, key=sums.get)
            lines.append(f"| Checksum time, {what} | {good} of {len(sums)} projects reach the target, the slowest takes {sums[slowest]:.2f} s ({slowest}) "
                         f"| under {CHECKSUM_SECONDS} s, and at most {CHECKSUM_SHARE:.0%} of a normal build |")
    table = ["| KPI | This run | Target |", "| --- | --- | --- |", *lines, ""] if lines else []
    each = []
    for n in normal:
        cells = [f"{statistics.median(t):.2f} ({statistics.median(t) / normal[n]:.1%})" if (t := times(n, "full", k)) else "–" for k in ("checksums", "checksums_again")]
        if cells != ["–", "–"]:
            each.append(f"| {n} | {' | '.join(cells)} |")
    return table, ["", "| Project | Checksum time, fresh checkout | Checksum time, repeat run |", "| --- | ---: | ---: |", *each] if each else []


def report(path):
    rows = [json.loads(x) for x in path.read_text("utf-8").splitlines()]
    machine = next(r for r in rows if r["scenario"] == "machine")
    table, checksums = kpis(rows)
    about = [machine.get("cpu"), machine.get("os"), f"{machine['disk_gb']} GB disk" if "disk_gb" in machine else None]
    lines = [f"tt-cache `{(machine['tt_cache'] or 'not used')[:10]}`, {machine['cpus']} CPUs, {machine['memory_gb']} GB, "
             + "".join(f"{x}, " for x in about if x)
             + ("shared cache on the same machine" if machine["storage"] == "local" else "shared cache in a real bucket")
             + ". Seconds, median of the successful builds; the percentage is the time compared with the normal build. "
             "Next commits: the mean of the real commits in the last table, one after the other, and the hits of all of them. It is compared with the normal build of the "
             "same commits where that was timed, and else with the one of the commit before them. Another report only compares when it has the same commits. "
             "Files missing: the normal build leaves them, tt-cache does not, so that time does not count. "
             "Noisy: something else was using the CPUs when the build started.", "", *table,
             "| Project | Language | " + " | ".join(SCENARIOS.values()) + " |", "| --- | --- |" + " ---: |" * len(SCENARIOS)]
    each = []
    for name in dict.fromkeys(r["project"] for r in rows if "project" in r):
        mine = [r for r in rows if r.get("project") == name]
        cells, base = [], None
        for s in SCENARIOS:
            here = [r for r in mine if r["scenario"] == s]
            good = [r["seconds"] for r in here if r["rc"] == 0]
            if not good:
                cells.append("failed" if here else "–")
                continue
            sec = statistics.mean(good) if s.startswith("commit") else statistics.median(good)
            base = sec if s == "baseline" else base
            share = None if s in ("baseline", "commit-normal") else sec / base if s != "commit" else both[0] / both[1] if (both := next_commits(rows, name)) else None
            cell = f"{sec:.1f}" + (f" ({share:.0%})" if share else "")
            hit = here[-1]
            if s == "commit":                      # a commit without numbers failed
                hit = {k: sum(r.get(k, 0) for r in here) for k in ("cached", "tasks")}
            cells.append(cell + (f", {hit['cached']}/{hit['tasks']} hits" if s != "baseline" and "tasks" in hit else "")
                         + (f", {len(here) - len(good)} failed" if len(good) < len(here) else "")
                         + (f", **{hit['missing']}/{hit['outputs']} files missing**" if hit.get("missing") else "")
                         + (f", **{noisy} noisy**" if (noisy := sum(r["cpu_in_use_before"] > BUSY for r in here)) else ""))
        lines.append(f"| {name} | {mine[0]['language']} | " + " | ".join(cells) + " |")
        for c in dict.fromkeys(r["commit"] for r in mine if r["scenario"] == "commit"):
            here = [r for r in mine if r.get("commit") == c]
            ours, same = ([r for r in here if r["scenario"] == s] for s in ("commit", "commit-normal"))
            good, normal = ([r["seconds"] for r in x if r["rc"] == 0] for x in (ours, same))
            title = here[0]["title"].replace("|", "\\|").replace("<", "&lt;")
            to = statistics.median(normal) if normal else None if same else base          # a normal build that failed is nothing to compare with
            time_ = f"{statistics.median(good):.1f}" + (f" ({statistics.median(good) / to:.0%})" if to else "") if good else "failed"
            normal_ = f"{to:.1f}" if normal else "failed" if same else "–"
            each.append(f"| {name} | {c} {title} | {normal_} | {time_} | {ours[-1].get('cached', 0)}/{ours[-1].get('tasks', 0)} |")
    lines += checksums
    if each:
        lines += ["", "| Project | Next commit | Normal build | tt-cache | From cache |", "| --- | --- | ---: | ---: | ---: |", *each]
    return "\n".join(lines) + "\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("command", choices=["list", "check", "run", "report"])
    ap.add_argument("file", nargs="?", help="report: a results.jsonl")
    ap.add_argument("--only", nargs="+", default=[], metavar="PROJECT")
    ap.add_argument("--language", nargs="+", default=[], choices=["js", "dotnet", "rust", "python"])
    ap.add_argument("--repeat", type=int, default=3, help="rounds per project (default 3)")
    ap.add_argument("--ref", default="HEAD", help="the tt-cache commit to measure, committed files only (default HEAD)")
    ap.add_argument("--storage", choices=["local", "env"], default="local",
                    help="local: an S3 server on this machine. env: the bucket in the TT_CACHE_STORAGE_* variables")
    ap.add_argument("--timeout", type=int, default=60, help="minutes per build (default 60)")
    ap.add_argument("--work", default=os.environ.get("TT_BENCH_DIR", str(Path.home() / ".local/share/tt-bench")), help="checkouts, logs and results")
    ap.add_argument("--ca", nargs="+", default=[], help="certificates of a proxy that inspects TLS")
    ap.add_argument("--keep-images", action="store_true", help="do not delete a project's images after its builds")
    args = ap.parse_args()
    if args.command == "report":
        files = [Path(args.file)] if args.file else sorted(Path(args.work).glob("results/*/results.jsonl"))
        if not files:
            sys.exit(f"bench: no results in {args.work}")
        print(report(files[-1]))
        return
    projects = select(load_projects(), args)
    if args.command == "list":
        for p in projects:
            print(f"{p['name']:<18}{p['language']:<9}{p['repo']:<34}{p['base'][:10]}  tt-cache run {p['tt_task']}")
        return
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))        # so that the containers are removed then too
    Path(args.work).mkdir(parents=True, exist_ok=True)
    with open(LOCK, "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("bench: another run is busy; two at a time would measure each other")
        Bench(args).run(projects)


if __name__ == "__main__":
    main()

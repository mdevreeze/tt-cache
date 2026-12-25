#!/usr/bin/env python3
"""Print a sorted SHA-256 manifest of bin/ files beside tracked .csproj files, outside the timed build.

Run from the checkout root after a clean build. Compare the manifests with cmp or diff.
This also covers uncached solutions, where tt-cache intentionally skips artifact capture.
"""
import hashlib
import subprocess
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def digest(path):
    if path.is_symlink():
        raise ValueError(f"unexpected output link: {path}")
    with path.open("rb") as f:
        return f"{hashlib.file_digest(f, 'sha256').hexdigest()}  {path}"


def main():
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", "*.csproj"]).decode().split("\0")
    dirs = {Path(p).parent / "bin" for p in tracked if p}
    files = set()
    for d in dirs:
        if d.resolve() != Path.cwd() / d:
            raise ValueError(f"unexpected output directory link: {d}")
        files.update(p for p in d.rglob("*") if p.is_file())
    if not files:
        raise SystemExit("no .NET bin outputs found")
    with ThreadPoolExecutor(max_workers=5) as pool:
        for line in pool.map(digest, sorted(files)):
            print(line)


if __name__ == "__main__":
    main()

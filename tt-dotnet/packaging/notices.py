#!/usr/bin/env python3
"""notices.py <package root> <Cargo.toml>...

Write the third-party license notices of the native library and the tt-cache program into a package.  build.sh runs it with the
toolchain that built them, so the same commit gives the same bytes.  It copies what upstream ships and judges nothing; see README.md.

  THIRD-PARTY-NOTICES.txt           every crate that a Cargo.lock links into one of them on this platform: license expression,
                                    license and notice files, copyright lines of source file headers
  THIRD-PARTY-LICENSES/rust-std/    the toolchain's notices for the Rust standard library, which is linked in too

It fails, instead of writing an incomplete file, on a new crate without a license file or with a license expression nobody has
looked at yet."""
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

# the expressions of the crates linked today.  A new one stops the build: read it, then list it here and in README.md
REVIEWED = {
    "0BSD OR MIT OR Apache-2.0",
    "Apache-2.0",
    "Apache-2.0 AND ISC",
    "Apache-2.0 OR ISC OR MIT",
    "Apache-2.0 OR MIT",
    "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "BSD-3-Clause AND BSD-2-Clause",
    "CC0-1.0 OR MIT-0 OR Apache-2.0",
    "ISC",
    "ISC AND (Apache-2.0 OR ISC)",
    "ISC AND (Apache-2.0 OR ISC) AND Apache-2.0 AND MIT AND BSD-3-Clause AND (Apache-2.0 OR ISC OR MIT) AND (Apache-2.0 OR ISC OR MIT-0)",
    "MIT",
    "MIT AND BSD-3-Clause",
    "MIT OR Apache-2.0",
    "MIT OR Apache-2.0 OR Zlib",
    "MIT OR Zlib OR Apache-2.0",
    "Unicode-3.0",
    "Unlicense OR MIT",
    "Zlib",
    "Zlib OR Apache-2.0 OR MIT",
    "bzip2-1.0.6",
}
NOTICE = re.compile(r"(un)?licen[cs]e|copying|copyright|notice|authors", re.I)
NOT_NOTICE = {".rs", ".c", ".h", ".py", ".sh"}
SOURCE = {".rs", ".c", ".h", ".s", ".asm", ".inl", ".pl"}
# "// Copyright 2015 ..." and the like, not prose that mentions copyright
HEADER = re.compile(r"^\s*(?:(?://[/!]?|/\*+|\*|#|;|@)\s*)?(?:[^\"']*[.,] )?"
                    r"((?:(?:Portions|Modifications) )?[Cc]opyright\s+(?:\([Cc]\)|©|\d{4}|[A-Z][a-z]).*?)\s*(?:\*/)?\s*$")
# the license of fiat-crypto (in ring and aws-lc-sys) names "the fiat-crypto authors (see the AUTHORS file)", and neither crate holds that file.
# From https://github.com/mit-plv/fiat-crypto/blob/master/AUTHORS
FIAT = "fiat-crypto authors (see the AUTHORS file)"
FIAT_AUTHORS = """\
Andres Erbsen <andreser@mit.edu>
Google Inc.
Jade Philipoom <jadep@mit.edu> <jade.philipoom@gmail.com>
Massachusetts Institute of Technology
Zoe Paraskevopoulou <zoe.paraskevopoulou@gmail.com>
"""
# these name their license in Cargo.toml and in their README, but their published source does not hold its text, nor a copyright line
NO_LICENSE_FILE = {"objc2-core-foundation", "objc2-io-kit"}
MIT = """\
Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files
(the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
"""
ON_MAC = sys.platform == "darwin"
LIBRARY = "libtt_dncache_native.dylib" if ON_MAC else "libtt_dncache_native.so"
# on macOS nothing of a C runtime is linked in: it is a library of the system
RUNTIME = "" if ON_MAC else """\
The C toolchain adds small parts of its own runtime to both.  Those of GCC (libgcc, crtbegin, crtend) are under the GNU GPL version 3
with the GCC Runtime Library Exception 3.1, which lets a compiled program that contains them be distributed under terms of
one's choice.  Those of the GNU C Library (crt1, crti, crtn, libc_nonshared) are under the GNU LGPL with an unlimited permission
to link them into other programs and to distribute those.
"""
STD_TEXTS = ["Apache-2.0", "BSD-2-Clause", "LLVM-exception", "MIT", "Unicode-3.0"]


def die(why: str):
    sys.exit(f"notices.py: {why}")


def run(*cmd: str) -> str:
    return subprocess.run(cmd, check=True, capture_output=True, text=True).stdout


def linked(manifest: Path) -> list[dict]:
    """the packages of the normal (not build, not dev) dependencies for this host, without proc macros and what only they use"""
    host = re.search(r"^host: (\S+)$", run("rustc", "-vV"), re.M).group(1)
    meta = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--offline",
                          "--filter-platform", host, "--manifest-path", str(manifest)))
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    root = meta["resolve"]["root"]
    seen, todo = set(), [root]
    while todo:
        ident = todo.pop()
        if ident in seen or any("proc-macro" in t["kind"] for t in packages[ident]["targets"]):
            continue
        seen.add(ident)
        todo += [d["pkg"] for d in nodes[ident]["deps"] if any(k["kind"] is None for k in d["dep_kinds"])]
    return [packages[i] for i in seen if packages[i]["source"]]         # a crate of this repository has no source: LICENSE covers it


def text(path: Path) -> str:
    return path.read_bytes().decode("utf-8", "replace").replace("\r\n", "\n").rstrip() + "\n"


def crate(p: dict) -> tuple[str, str]:
    """(its line in the list, its section)"""
    label = f'{p["name"]} {p["version"]}'
    expression = (p["license"] or "").replace("/", " OR ")          # the old spelling of OR
    if expression not in REVIEWED:
        die(f"{label}: license {expression or p['license_file']!r} has not been reviewed")
    home = Path(p["manifest_path"]).parent
    files = sorted((f for f in home.rglob("*") if f.is_file()), key=lambda f: f.relative_to(home).as_posix())
    notices = [f for f in files if NOTICE.match(f.name) and f.suffix.lower() not in NOT_NOTICE]
    has_text = any(f.parent == home and f.name.lower() != "authors" for f in notices)
    if not has_text and p["name"] not in NO_LICENSE_FILE:
        die(f"{label}: no license file")
    copyrights = set()
    for f in files:
        if f.suffix.lower() in SOURCE:
            copyrights.update(m.group(1) for line in f.read_bytes().decode("utf-8", "replace").splitlines()
                              if (m := HEADER.match(line)))
    section = [f'{"=" * 100}\n{label}\nLicense: {expression}\nSource: https://crates.io/crates/{p["name"]}/{p["version"]}\n']
    section += [f'\n---- {f.relative_to(home).as_posix()} ----\n\n{text(f)}' for f in notices]
    if not has_text:
        section.append(f'\n---- the MIT license, whose text the crate does not hold. {p["repository"]} ----\n\n{MIT}')
    if any(FIAT in part for part in section):
        section.append(f"\n---- AUTHORS of fiat-crypto, which the crate does not hold ----\n\n{FIAT_AUTHORS}")
    if copyrights:
        section.append("\n---- copyright lines in its source files ----\n\n" + "".join(f"{c}\n" for c in sorted(copyrights)))
    return f"  {label:32} {expression}\n", "".join(section)


def main():
    if len(sys.argv) < 3:
        die("usage: notices.py <package root> <Cargo.toml>...")
    root, manifests = Path(sys.argv[1]), [Path(m) for m in sys.argv[2:]]
    packages = {p["id"]: p for m in manifests for p in linked(m)}.values()
    crates = [crate(p) for p in sorted(packages, key=lambda p: (p["name"], p["version"]))]
    if not crates:
        die("cargo metadata names no linked crate")

    doc = Path(run("rustc", "--print", "sysroot").strip()) / "share" / "doc" / "rust"
    std = root / "THIRD-PARTY-LICENSES" / "rust-std"
    std.mkdir(parents=True)
    for f in [doc / "COPYRIGHT-library.html", *(doc / "licenses" / f"{n}.txt" for n in STD_TEXTS)]:
        if not f.is_file():
            die(f"the toolchain has no {f.relative_to(doc)}")
        shutil.copyfile(f, std / f.name)
    rust = run("rustc", "--version").split()[1]

    head = f"""Third-party notices of {LIBRARY} and libexec/tt-cache

tt-cache itself is under the license in LICENSE.  Both files also contain third-party code: one or both hold
each crate below.  The texts are copies of what each crate's published source holds.  Where a license offers a choice, tt-cache
uses the crate under the MIT license if that is offered, else under Apache-2.0.

The Rust standard library ({rust}) is linked into both as well: see THIRD-PARTY-LICENSES/rust-std/.  That document is
the Rust project's own and covers all targets, so it lists more than they contain.

{RUNTIME}
Crates from the Cargo.lock files ({len(crates)}):
"""
    (root / "THIRD-PARTY-NOTICES.txt").write_text(head + "".join(c[0] for c in crates) + "\n" + "\n".join(c[1] for c in crates))
    print(f"notices.py: {len(crates)} crates and the Rust {rust} standard library", file=sys.stderr)


if __name__ == "__main__":
    main()

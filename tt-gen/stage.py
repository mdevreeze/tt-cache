#!/usr/bin/env python3
"""Task runner + artifact store for the generated Turbo root (.turboturbo/).   Lives in the tt-cache install, NOT in the repo (no executable
generated source in a tracked path).  The wrappers call it as
    python3 -I "$TT_CACHE_HOME/tt-gen/stage.py" --gen ../.. run <slug> <task>

CONTRACT (phase 3, round 6 - "Turborepo standard").  Keys come from declared inputs only (see gen.py); this file makes the run safe:
  * redirect  the task builds in the real project dir with every product sent to a tool-owned dir by the tool's own option
              (CARGO_TARGET_DIR, MSBuild BaseOutputPath, uv --out-dir / UV_PROJECT_ENVIRONMENT).  Nothing is written in the checkout.
  * inplace   where a redirect does not work (js: dependencies are read at their real paths; a declared link command), the native
              command runs in the real project dir and writes its DECLARED outputs there, exactly like a native build / any Turborepo
              setup.  Before it runs: every output root is checked - no symlink on the way or inside, nothing git-tracked or
              untracked-but-not-ignored in it, no ignored file tt-cache did not create - otherwise the task is refused (exit 1)
              and nothing runs.  Producers' outputs it reads are placed at their real paths from VALIDATED artifacts, under the
              same guards.
  * `run` captures exactly the declared output globs into `.turboturbo/pkgs/<slug>/out/<task>/` (`files/<rel>.tt-blob` + `MANIFEST` with
    sha256/size/mode): the only thing Turbo caches and restores.  Secrets (name policy, `.npmrc` with credentials, token / private key
    content, also inside wheel/zip/tar archives) or a symlink in the outputs refuse the capture: the task is re-run uncached.
  * shared build dirs (`.turboturbo/local/node_modules/shared/<name>`, one per cargo workspace / dotnet configuration) are used one task at a time
    (flock on a lock file that is never deleted); the build runs in its own process group and every process of it (idle build
    servers excepted) has exited before the lock is released or the outputs are captured.
  * `--materialize` publishes outputs to real paths and replaces only files that tt-cache created.

  run <slug> <task>                  the wrapper: preflight, placement, steps, capture (exit 1 refused/fatal, 3 invalid dependency)
  check --run <summary.json> [--materialize]
                                     validate the artifacts of tasks that succeeded in this run (cache hits deeply; exit 3 = invalid)
  cargo-bins <W> <S>                 a step of a cargo build whose bins have required-features: $S -> $W, the binaries cargo reported
  hold -- <cmd...>                   run <cmd> holding the checkout-wide lock (flock on the inode of .turboturbo itself; nested
                                     calls with TT_CACHE_LOCKED=1 do not lock again)
"""
import base64
import fcntl
import fnmatch
import hashlib
import io
import json
import os
import re
import secrets as _rnd
import shlex
import shutil
import signal
import stat
import struct
import subprocess
import sys
import tarfile
import threading
import time
import zipfile
from pathlib import Path

TT_CACHE_DIR = os.path.dirname(os.path.realpath(__file__))
sys.path.insert(0, TT_CACHE_DIR)
import docinclude  # noqa: E402
from layout import HASHED, LOCAL  # noqa: E402

with open(os.path.join(TT_CACHE_DIR, "policy.json")) as _f:
    POLICY = json.load(_f)     # ONE secret policy for inputs (gen.py), outputs, restores and materialization
SHA_RE = re.compile(r"[0-9a-f]{64}")
SLUG_RE = re.compile(r"[a-z0-9][a-z0-9._-]*")
TASK_ORDER = {"build": 0, "bundle": 1, "test": 2, "lint": 3}
BLOB = ".tt-blob"          # payload names never end in a source extension: eslint / tsc / prettier / editors never pick them up
DIR_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
ROOT_MARKS = None                                                   # (ROOT, its bytes, the forms to look for), see _names_root
GEN = ROOT = GEN_NAME = None                                       # set by init(): <repo>/.turboturbo, <repo> (real paths)
# idle build servers a build may leave behind in its process group: they write nothing once the build that used them has returned
# (SDK 10 and later also start MSBuild as a program of its own, without `.dll`)
IDLE_SERVERS = re.compile(r"VBCSCompiler|MSBuild(?:\.dll)? .*/nodemode:|turbo(?:\.exe)? .*daemon")
PG_WAIT = float(os.environ.get("TT_CACHE_PG_WAIT", "60"))


class Fatal(Exception):
    """unsafe environment / policy violation: rebuilding cannot help"""


class Refused(Fatal):
    """outputs that must never be cached (secret, symlink): the task is re-run uncached"""


class Invalid(Exception):
    """a cached artifact is unusable (corrupt, poisoned, missing, incomplete): rebuild it"""


def mark(phase):
    """a phase boundary for the run profile (state/profile.tsv: phase, epoch seconds; `tt-cache summary` prints it with TT_CACHE_PROFILE=1)"""
    try:
        with open(os.path.join(GEN, LOCAL, "state", "profile.tsv"), "a", encoding="utf-8") as f:
            f.write(f"{phase}\t{time.time():.3f}\n")
    except (OSError, TypeError):
        pass


def log(msg):
    print(f"tt-stage: {msg}", file=sys.stderr, flush=True)


def init(gen):
    global GEN, ROOT, GEN_NAME
    GEN = os.path.realpath(gen)
    ROOT, GEN_NAME = os.path.split(GEN)


# ------------------------------------------------------------------------------------------------ policy
def secret(rel):
    """name policy (case-insensitive): secret directories, exact names, secret extensions"""
    parts = [p.lower() for p in rel.split("/")]
    if any(p in POLICY["dirs"] for p in parts[:-1]):
        return True
    base = parts[-1]
    if base in POLICY["allow"]:
        return False
    return any(fnmatch.fnmatchcase(base, pat) for pat in POLICY["names"]) or any(base.endswith(e) for e in POLICY["exts"])


def content_rule(rel):
    return POLICY.get("content_checked", {}).get(rel.rsplit("/", 1)[-1].lower())


LEAKS = [re.compile(x.encode()) for x in POLICY["output_content"]]
LEAK_MARKS = (b"_auth", b"npm_", b"PRIVATE KEY")                # every pattern needs one: a fast test before the regexes


# An output can name the folder of the checkout that built it (a source map, a baked-in path).  No key knows that, so such an artifact
# must not be restored into a checkout elsewhere: capture notes it in the MANIFEST ("at"), Art.load refuses it at another path and `tt-cache run`
# rebuilds the task there.  Looked for in the same bytes as the secrets, also inside archives: as UTF-8, UTF-16 and base64 (inline source
# maps; only for a path long enough not to turn up by chance).  A path that is escaped or put together at run time is not found.
_found = threading.local()


def _path_marks(root):
    raw = root.encode("utf-8", "surrogateescape")
    marks = [raw, raw.decode("utf-8", "replace").encode("utf-16-le")]
    if len(raw) >= 9:
        for skip in range(3):                                    # the three ways to fall into groups of 3 bytes: whole groups only
            part = raw[skip:]
            marks.append(base64.b64encode(part[:len(part) // 3 * 3]))
    return raw, marks


def _names_root(data):
    global ROOT_MARKS
    if ROOT_MARKS is None or ROOT_MARKS[0] != ROOT:
        ROOT_MARKS = (ROOT, *_path_marks(ROOT))
    _, raw, marks = ROOT_MARKS
    if not any(m in data for m in marks):
        return False
    # /ci/app is not named by /ci/app2 or /ci/app.old; the other encodings are not looked at that closely
    return re.search(re.escape(raw) + rb"(?![A-Za-z0-9_.-])", data) is not None or any(m in data for m in marks[1:])


def _leaks_in(f, rule=None):
    """True if the stream carries a token / private key, or (rule) matches a content-checked name's credential pattern"""
    tail = b""
    rx = re.compile(rule.encode()) if rule else None
    while True:
        chunk = f.read(1 << 20)
        if not chunk:
            return False
        data = tail + chunk
        if not getattr(_found, "root", True):
            _found.root = _names_root(data)
        if any(m in data for m in LEAK_MARKS) and any(r.search(data) for r in LEAKS):
            return True
        if rx is not None and rx.search(data):
            return True
        tail = data[-4096:]


# zip-based packages (Android, Java, .NET, Windows app, browser extension, office) are opened as ZIP; any other file that STARTS
# like a zip (local file header) is too, whatever its name
ARCHIVE_ZIP = (".whl", ".zip", ".nupkg", ".jar", ".egg", ".war", ".snupkg", ".apk", ".aab", ".aar", ".apks", ".xapk", ".xap",
               ".ear", ".appx", ".appxbundle", ".msix", ".msixbundle", ".vsix", ".ipa", ".xpi", ".crx", ".docx", ".xlsx", ".pptx",
               ".odt", ".epub", ".sar", ".kar", ".nar", ".hpi", ".jpi")
ARCHIVE_TAR = (".tar.gz", ".tgz", ".tar", ".tar.bz2", ".tbz2", ".tar.xz", ".txz")
ARCHIVE_STREAM = {".gz": "gzip", ".bz2": "bz2", ".xz": "lzma"}      # one compressed stream: decompressed and scanned
# packages / compressors tt-cache cannot open with the stdlib: never cached (cannot be proven free of excluded inputs)
ARCHIVE_OPAQUE = (".7z", ".rar", ".cab", ".msi", ".msm", ".dmg", ".pkg", ".rpm", ".deb", ".zst", ".tzst", ".br", ".lz4", ".lz",
                  ".lzma", ".z", ".arj", ".sit", ".sitx", ".wim", ".iso", ".squashfs", ".snap", ".flatpak", ".appimage")
ZIP_MAGIC = (b"PK\x03\x04", b"PK\x05\x06")
ARCHIVE_DEPTH = int(os.environ.get("TT_CACHE_ARCHIVE_DEPTH", "4"))             # archives inside archives, this deep at most
ARCHIVE_BUDGET = int(os.environ.get("TT_CACHE_ARCHIVE_BUDGET", str(512 << 20)))  # uncompressed bytes inspected per output, at most


class _TooBig(Exception):
    pass


def _archive_kind(name, head=b""):
    """zip | tar | gzip/bz2/lzma (one stream) | opaque | None, from the name, else from the first bytes"""
    low = name.lower()
    if low.endswith(ARCHIVE_ZIP):
        return "zip"
    if low.endswith(ARCHIVE_TAR):
        return "tar"
    if low.endswith(ARCHIVE_OPAQUE):
        return "opaque"
    for ext, k in ARCHIVE_STREAM.items():
        if low.endswith(ext):
            return k
    if head.startswith(ZIP_MAGIC):
        return "zip"
    if head.startswith(b"\x1f\x8b"):
        return "gzip"
    return None


# opaque packages tt-cache accepts although it cannot open them: an explicit list of REVIEWED digests (policy.json `opaque_allow`,
# sha256 -> what it is).  Nothing else qualifies - not a same-name same-digest file in the (mutable) package store.  The secret name
# policy is applied before this exception, at every nesting level; capture and restore use the same rule.
OPAQUE_ALLOW = {k.lower(): v for k, v in POLICY.get("opaque_allow", {}).items()}


def _allowed_opaque(data_or_file):
    dig = hashlib.sha256(data_or_file).hexdigest() if isinstance(data_or_file, bytes) else _sha_of(data_or_file)
    return dig if dig in OPAQUE_ALLOW else None


PKG_COPY = ""          # falsy (not refused): an allowlisted opaque package; capture records it in the MANIFEST ("opaque")


def _sha_of(f):
    h = hashlib.sha256()
    f.seek(0)
    for c in iter(lambda: f.read(1 << 20), b""):
        h.update(c)
    f.seek(0)
    return h.hexdigest()


def _head(f, n=4):
    f.seek(0)
    h = f.read(n)
    f.seek(0)
    return h


def _gzip_name(h):
    """the FNAME of a gzip member header (RFC 1952), or None"""
    if len(h) < 10 or h[:2] != b"\x1f\x8b" or not h[3] & 0x08:
        return None
    i = 10
    if h[3] & 0x04:                                              # FEXTRA: 2-byte length, then the field
        i += 2 + int.from_bytes(h[10:12], "little")
    end = h.find(b"\0", i)
    return h[i:end].decode("latin-1").replace("\\", "/").rsplit("/", 1)[-1] if end > i else None


def _scan_archive(rel, path, f, kind, depth, budget, accepted):
    """why archive `f` must never be cached, or None.  Member names -> name policy, member contents -> content patterns, members
    that are archives themselves -> recursively (depth and uncompressed-size capped: over a cap = cannot be proven safe)."""
    if depth > ARCHIVE_DEPTH:
        raise _TooBig(f"archives nested deeper than {ARCHIVE_DEPTH}")

    def member(name, size, opener):
        budget[0] -= max(size, 0)
        if budget[0] < 0:
            raise _TooBig(f"more than {ARCHIVE_BUDGET >> 20} MiB uncompressed")
        where = f"{path}!{name}"
        with opener() as m:
            data = m.read(size + 1) if size < (64 << 20) else None   # small members: sniffed (a zip under any name) from memory
            if data is not None and len(data) > size:
                raise _TooBig("a member is larger than it declares")
            if secret(name):                                    # name policy first, whatever the member is
                return f"{rel} packs {where}, which matches the secret name policy"
            sub = _archive_kind(name, data[:4] if data is not None else b"")
            if sub and data is None:
                data = m.read(size + 1)
                if len(data) > size:
                    raise _TooBig("a member is larger than it declares")
            if sub == "opaque":
                dig = _allowed_opaque(data)
                if not dig:
                    return f"{rel} packs {where}, a package tt-cache cannot open: it may hold an excluded input"
                accepted.append({"path": where, "sha256": dig})
                return None
            if sub:
                if _leaks_in(io.BytesIO(data), content_rule(name)):
                    return f"{rel} packs {where}, which matches the secret name or content policy"
                return _scan_archive(rel, where, io.BytesIO(data), sub, depth + 1, budget, accepted)
            if data is not None:
                m = io.BytesIO(data)
            if _leaks_in(m, content_rule(name)):
                return f"{rel} packs {where}, which matches the secret name or content policy"
        return None

    f.seek(0)
    if kind == "gzip":                                           # the original file name stored in the gzip header (FNAME)
        name = _gzip_name(f.read(64 << 10))
        f.seek(0)
        if name and secret(name):
            return f"{rel} compresses {name} (gzip header name), which matches the secret name policy"
    if kind in ("gzip", "bz2", "lzma"):                          # one compressed stream: its content, then what it holds
        import bz2
        import gzip
        import lzma
        mod = {"gzip": gzip, "bz2": bz2, "lzma": lzma}[kind]
        with mod.open(f) as d:
            data = d.read(max(budget[0], 0) + 1)
        budget[0] -= len(data)
        if budget[0] < 0:
            raise _TooBig(f"more than {ARCHIVE_BUDGET >> 20} MiB uncompressed")
        inner = path.rsplit(".", 1)[0] if "." in path.rsplit("/", 1)[-1] else path
        if secret(inner.rsplit("!", 1)[-1]):                    # server.key.gz holds server.key: the name policy applies to it
            return f"{rel} compresses {inner.rsplit('!', 1)[-1]}, which matches the secret name policy"
        if _leaks_in(io.BytesIO(data), content_rule(inner.rsplit("/", 1)[-1])):
            return f"{rel} compresses content that matches the secret content policy"
        sub = _archive_kind(inner, data[:4])
        if sub == "opaque":
            return f"{rel} compresses a package tt-cache cannot open: it may hold an excluded input"
        if sub == "tar" or (sub is None and len(data) > 262 and data[257:262] == b"ustar"):
            return _scan_archive(rel, path, io.BytesIO(data), "tar", depth + 1, budget, accepted)
        if sub:
            return _scan_archive(rel, path, io.BytesIO(data), sub, depth + 1, budget, accepted)
        return None
    if kind == "zip":
        with zipfile.ZipFile(f) as z:
            for i in z.infolist():
                if not i.is_dir():
                    why = member(i.filename, i.file_size, lambda i=i: z.open(i))
                    if why:
                        return why
    else:
        with tarfile.open(fileobj=f) as t:
            for i in t:
                if i.isfile():
                    why = member(i.name, i.size, lambda i=i: t.extractfile(i))
                    if why:
                        return why
    return None


def leak(rel, f, accepted=None):
    """why output `rel` (open binary file) must never be cached, or None (PKG_COPY when it is or holds an allowlisted opaque package).
    Archives (wheel, sdist, nupkg, jar, apk, and archives inside them, recursively) are opened: member names are held to the name
    policy, member contents to the content patterns (`.npmrc` members to the credential rule too); a compressed stream's inner name
    to the name policy.  An archive nested too deep or too large to inspect is refused.  An opaque package (tt-cache cannot open it) is
    accepted only when its sha256 is in the reviewed allowlist (policy.json `opaque_allow`); `accepted` (a list) collects
    {"path", "sha256"} of every accepted one, nested ones included."""
    accepted = [] if accepted is None else accepted
    if secret(rel):
        return f"{rel} matches the secret name policy"
    if _leaks_in(f, content_rule(rel)):
        return f"{rel} contains credentials (auth token, npm token, private key or an .npmrc login)"
    kind = _archive_kind(rel, _head(f))
    if kind == "opaque":
        dig = _allowed_opaque(f)
        if dig:
            accepted.append({"path": rel, "sha256": dig})
            return PKG_COPY
        return f"{rel} is a package tt-cache cannot open: it may hold an excluded input (not cached)"
    if not kind:
        return None
    try:
        why = _scan_archive(rel, rel, f, kind, 1, [ARCHIVE_BUDGET], accepted)
        return PKG_COPY if why is None and accepted else why
    except _TooBig as e:
        return f"{rel} cannot be inspected within the caps ({e}): not cached"
    except Exception as e:                                       # an archive that cannot be inspected cannot be proven safe
        return f"{rel} is an archive that cannot be inspected ({e.__class__.__name__})"


REDACTED = b"[secret redacted by tt-cache]"
PEM_BEGIN = re.compile(rb"-----BEGIN [A-Z0-9 ]{0,40}PRIVATE KEY(?: BLOCK)?-----")


CRED_KEY = rb"[A-Za-z0-9_.:/@-]*(?:_authToken|_auth|_password|password|passwd|token|secret|api[_-]?key)"
LOG_CREDS = [   # key = value, key: value, "key": "value", key="value" (YAML / JSON / ini / env); the key and quotes are kept
    re.compile(rb"(?i)(" + CRED_KEY + rb"[\"']?[ \t]*[:=][ \t]*)(\"(?:\\.|[^\"\\\n])+\"|'[^'\n]+')"),
    re.compile(rb"(?i)(" + CRED_KEY + rb"[\"']?[ \t]*[:=][ \t]*)([^\s\"',;}{\]\[]+)"),
]
LOG_MARKS = (b"auth", b"pass", b"token", b"secret", b"key")


def _cred_sub(m):
    v = m.group(2)
    q = v[:1] if v[:1] in (b'"', b"'") else b""
    if v.startswith(b"[secret") or len(v) - 2 * len(q) < 1:
        return m.group(0)
    return m.group(1) + q + REDACTED + q


# a YAML key at the start of a line whose value goes on below it: `key: >`, `key: |`, nothing after the colon, or a quote left open
YAML_CRED = re.compile(rb"(?i)^([ \t]*(?:-[ \t]+)*)[\"']?" + CRED_KEY + rb"[\"']?[ \t]*:(?:[ \t]+(.*))?$")
YAML_BLOCK = re.compile(rb"(?:[!&]\S+[ \t]+)*[|>][-+0-9]*(?:[ \t]+#.*)?")
YAML_NODE = re.compile(rb"[ \t]*(?:-(?:[ \t]|$)|[\"']?[A-Za-z0-9_.@/-]+[\"']?[ \t]*:(?:[ \t]|$))")


class Redactor:
    """task output -> what Turbo sees (and caches as the task log): every token / private-key line is replaced"""

    def __init__(self):
        self.in_key = False
        self.below = None                                        # (indentation of the key, kind) while its value goes on

    def line(self, b):
        eol = b"\n" if b.endswith(b"\n") else b""
        if self.in_key:
            if b"-----END" in b:
                self.in_key = False
            return REDACTED + eol
        if self.below:
            depth, kind = self.below
            if not b.strip():
                return b
            if len(b) - len(b.lstrip(b" \t")) > depth and not (kind == b"" and YAML_NODE.match(b)):
                if kind in (b'"', b"'") and kind in b:
                    self.below = None
                elif kind == b"":
                    self.below = (depth, b">")                   # its first line was no mapping or list: the rest is the value too
                return REDACTED + eol
            self.below = None
        if PEM_BEGIN.search(b):
            self.in_key = b"-----END" not in b
            return REDACTED + eol
        if any(m in b for m in LEAK_MARKS):
            for r in LEAKS:
                b = r.sub(REDACTED, b)
        low = b.lower()
        if any(m in low for m in LOG_MARKS):
            if m := YAML_CRED.match(b.rstrip(b"\r\n")):
                value = (m.group(2) or b"").strip()
                q = value[:1] if value[:1] in (b'"', b"'") else b""
                if not value or value.startswith(b"#"):
                    self.below = (len(m.group(1)), b"")
                    return b
                if YAML_BLOCK.fullmatch(value):
                    self.below = (len(m.group(1)), b">")
                    return b
                if q and q not in value[1:]:
                    self.below = (len(m.group(1)), q)
                    return b[:m.start(2)] + REDACTED + eol
            for r in LOG_CREDS:
                b = r.sub(_cred_sub, b)
        return b


def glob_re(g):
    out, i = "", 0
    while i < len(g):
        if g.startswith("**/", i):
            out += "(?:[^/]+/)*"
            i += 3
        elif g.startswith("**", i):
            out += ".+"
            i += 2
        elif g[i] == "*":
            out += "[^/]*"
            i += 1
        elif g[i] == "?":
            out += "[^/]"
            i += 1
        else:
            out += re.escape(g[i])
            i += 1
    return re.compile(out)


def glob_root(g):
    """(literal directory prefix, has_wildcard)"""
    parts = g.split("/")
    lit = []
    for p in parts:
        if any(c in p for c in "*?"):
            return "/".join(lit), True
        lit.append(p)
    return "/".join(lit[:-1]), False


def safe_rel(rel):
    if not isinstance(rel, str) or not rel or "\0" in rel or "\\" in rel or rel.startswith("/") or len(rel) > 1024:
        raise Invalid(f"unsafe path {rel!r}")
    parts = rel.split("/")
    if any(p in ("", ".", "..", ".git") for p in parts) or parts[0] == GEN_NAME:
        raise Invalid(f"unsafe path {rel!r}")
    return rel


# ------------------------------------------------------------------------------------------------ git (ownership)
def _git(args, timeout):
    env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
    try:
        r = subprocess.run(["git", "-C", ROOT] + args, capture_output=True, text=True, timeout=timeout, env=env)
    except (OSError, subprocess.TimeoutExpired) as e:
        raise Fatal(f"cannot check git ownership ({e.__class__.__name__}): refusing (fail closed)")
    if r.returncode != 0:
        raise Fatal(f"cannot check git ownership (git {args[0]} rc={r.returncode}: {r.stderr.strip()[:120]}): refusing (fail closed)")
    return r.stdout


def _ls(flags, rels):
    from concurrent.futures import ThreadPoolExecutor
    rels = sorted(set(rels))
    batches = [rels[i:i + 200] for i in range(0, len(rels), 200)]    # side by side: a solution build has ~90, each reads the index

    def ls(batch):
        return _git(["ls-files", "-z"] + flags + ["--"] + [f":(literal){p}" for p in batch], 30)
    with ThreadPoolExecutor(max_workers=CAPTURE_THREADS) as ex:
        return {f for res in ex.map(ls, batches) for f in res.split("\0") if f}


def tracked(rels):
    """subset of rels that git tracks.  FAILS CLOSED: any git failure is fatal."""
    return _ls([], rels) if rels else set()


def owned_under(rels):
    """files below/at rels that the user owns: git-tracked, or untracked and NOT ignored.  FAILS CLOSED."""
    return _ls(["-c", "-o", "--exclude-standard"], rels) if rels else set()


# ------------------------------------------------------------------------------------------------ fd helpers
def open_root():
    return os.open(ROOT, DIR_FLAGS)


def open_dir(parent, name, create=False, mode=0o755):
    """open child directory `name` of fd `parent` without following a symlink (optionally creating it)"""
    try:
        return os.open(name, DIR_FLAGS, dir_fd=parent)
    except FileNotFoundError:
        if not create:
            raise
        try:
            os.mkdir(name, mode, dir_fd=parent)
        except FileExistsError:
            pass
    except OSError as e:
        raise Fatal(f"symlink or non-directory in path, refusing: {name} ({e.strerror})")
    try:
        return os.open(name, DIR_FLAGS, dir_fd=parent)
    except OSError as e:
        raise Fatal(f"symlink or non-directory in path, refusing: {name} ({e.strerror})")


def open_chain(start_fd, parts, create=False, mode=0o755):
    """fd of the directory reached from start_fd through `parts`; every step O_NOFOLLOW.  FileNotFoundError if absent."""
    fd = os.dup(start_fd)
    try:
        for p in parts:
            nfd = open_dir(fd, p, create, mode)
            os.close(fd)
            fd = nfd
        return fd
    except BaseException:
        os.close(fd)
        raise


def lstat_at(dfd, name):
    try:
        return os.stat(name, dir_fd=dfd, follow_symlinks=False)
    except FileNotFoundError:
        return None


def read_small(dfd, name, limit=64 << 20):
    try:
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=dfd)
    except OSError as e:
        raise Invalid(f"{name}: {e.strerror}")
    with os.fdopen(fd, "rb") as f:
        if not stat.S_ISREG(os.fstat(f.fileno()).st_mode):
            raise Invalid(f"{name}: not a regular file")
        data = f.read(limit + 1)
    if len(data) > limit:
        raise Invalid(f"{name}: too large")
    return data


def write_new(dfd, name, data_iter, mode):
    """create `name` exclusively, fill it; returns its sha256 hex"""
    fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=dfd)
    h = hashlib.sha256()
    try:
        with os.fdopen(fd, "wb") as o:
            for chunk in data_iter:
                h.update(chunk)
                o.write(chunk)
            os.fchmod(o.fileno(), mode)
    except BaseException:
        try:
            os.unlink(name, dir_fd=dfd)
        except OSError:
            pass
        raise
    return h.hexdigest()


def chunks(f):
    return iter(lambda: f.read(1 << 20), b"")


def sha_at(dfd, name):
    fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=dfd)
    with os.fdopen(fd, "rb") as f:
        h = hashlib.sha256()
        for c in chunks(f):
            h.update(c)
        return h.hexdigest()


def tmp_name(base):
    return f".{base}.tt-tmp-{os.getpid()}-{_rnd.token_hex(6)}"


def wipe_child(dfd, name):
    """remove `name` (directory tree, file or link) below dfd without ever following a link"""
    st = lstat_at(dfd, name)
    if st is None:
        return
    if stat.S_ISDIR(st.st_mode):
        shutil.rmtree(name, dir_fd=dfd)
    else:
        os.unlink(name, dir_fd=dfd)


def local_fd(*parts, create=False):
    """a directory below .turboturbo/local/node_modules (layout.py)"""
    return gen_fd(*LOCAL.split("/"), *parts, create=create)


def gen_fd(*parts, create=False):
    root = open_root()
    try:
        return open_chain(root, [GEN_NAME, *parts], create=create)
    finally:
        os.close(root)


# ------------------------------------------------------------------------------------------------ config
def cfg(slug):
    if not SLUG_RE.fullmatch(slug or ""):
        raise Fatal(f"bad slug {slug!r}")
    try:
        d = gen_fd("pkgs", slug)
    except (FileNotFoundError, Fatal):
        raise Fatal(f"no wrapper config for {slug}")
    try:
        return json.loads(read_small(d, "package.json"))["tt"]
    except (Invalid, ValueError, KeyError):
        raise Fatal(f"no wrapper config for {slug}")
    finally:
        os.close(d)


def globs_of(slug, task):
    return cfg(slug)["outputs"].get(task, [])


def optional_of(slug, task):
    """declared outputs a correct build may leave out (a cargo bin with required-features, see cargo_bins)"""
    return set(cfg(slug).get("optional", {}).get(task, []))


def runtime_reason(slug, task):
    try:
        with open(os.path.join(GEN, LOCAL, "state", "uncached.json")) as f:
            return json.load(f).get(f"@tt-cache/{slug}#{task}")
    except (OSError, ValueError, AttributeError):
        return None


def uncached_reason(slug, task):
    """static (tt-cache gen) or decided by `tt-cache run` for this run (local config in the input tree, a refused capture)"""
    return cfg(slug).get("uncached", {}).get(task) or runtime_reason(slug, task)


def dev_build(slug, task):
    """the developer-mode entry of this build (state/dev.json, decided by `tt-cache run`: gen.py dev_builds), else None.  Only a build that
    is uncached in this run counts: an incremental result must never be captured for the cache"""
    try:
        with open(os.path.join(GEN, LOCAL, "state", "dev.json")) as f:
            e = json.load(f).get(slug)
    except (OSError, ValueError, AttributeError):
        return None
    return e if task == "build" and isinstance(e, dict) and runtime_reason(slug, task) else None


def reuses_msbuild(cwd, env):
    """can a later build find the MSBuild processes this one leaves?  SDK 9 and 10.0.1xx match worker nodes by login session, and every
    build here (run_steps) has its own: each run would leave idle processes that nothing uses.  10.0.405 and 11.0.101 do not.  Their
    server, when the developer turned it on, is found from any session and keeps its own nodes.  Unknown SDK: no"""
    if env.get("DOTNET_CLI_USE_MSBUILD_SERVER", "").lower() in ("1", "true", "yes"):
        return True
    try:
        r = subprocess.run(["dotnet", "--version"], cwd=cwd, env=env, capture_output=True, text=True, timeout=20)
    except (OSError, subprocess.TimeoutExpired):
        return False
    return r.returncode == 0 and nodes_cross_sessions(r.stdout.strip())


def nodes_cross_sessions(version):
    """does this SDK find MSBuild worker nodes of another login session?  Measured: not 9 and 10.0.116, but 10.0.405 and 11.0.101.
    10.0.2xx and 10.0.3xx were not measured: no, which costs time and leaves nothing behind"""
    m = re.match(r"(\d+)\.(\d+)\.(\d+)", version)
    return bool(m) and tuple(map(int, m.groups())) >= (10, 0, 400)


def consumers(slug, task):
    """the restore entries ([producer, task] or a solution test's [producer, task, globs]) through which other tasks read
    slug#task's outputs, with the consumer's mode: [(consumer mode, entry)]; None when the graph cannot be read"""
    try:
        names = os.listdir(os.path.join(GEN, "pkgs"))
    except OSError:
        return None
    out = []
    for s in names:
        if not SLUG_RE.fullmatch(s):
            continue
        try:
            c = cfg(s)
        except Fatal:
            continue
        for t, lst in (c.get("restores") or {}).items():
            for r in lst:
                if isinstance(r, list) and r[:2] == [slug, task]:
                    out.append(((c.get("modes") or {}).get(t), r))
    return out


def no_handoff(slug, task):
    """an uncached in-place task whose outputs nobody reads from an artifact: they are already where the build put them and nothing
    is cached, so there is nothing to capture (OrchardCore without lockfiles: 2.6 GB of bin/ copied and scanned for a private copy
    no one reads).  Read only in place counts as unread: a solution's test task ([slug, task, globs], itself in place) runs --no-build
    in the same tree right after this build in the same turbo run (it depends on it), so the files are there already; copying,
    scanning and placing them back cost Umbraco ~11 s per run"""
    try:
        if not (cfg(slug)["modes"].get(task) == "inplace" and bool(uncached_reason(slug, task))):
            return False
    except (Fatal, KeyError, AttributeError):
        return False
    c = consumers(slug, task)
    return c is not None and all(mode == "inplace" and len(r) == 3 for mode, r in c)


def in_place_restore(r):
    """a solution test's restore of an uncached in-place build that captured nothing (no_handoff): read where it was built"""
    return isinstance(r, list) and len(r) == 3 and not refused_now(r[0], r[1]) and no_handoff(r[0], r[1])


def refused_now(slug, task):
    return os.path.isfile(os.path.join(GEN, LOCAL, "state", "refused", f"{slug}.{task}"))


# ------------------------------------------------------------------------------------------------ tree walking
def scan(root_fd, base):
    """walk `base` (dir relative to root_fd) without following links: yields (rel, st) for every non-directory entry.  A symlink on
    the way to `base` is a Refused capture (the task falls back to an uncached run)."""
    try:
        start = open_chain(root_fd, [p for p in base.split("/") if p])
    except FileNotFoundError:
        return
    except Fatal as e:
        raise Refused(f"output root {base}: {e}")

    def rec(dfd, prefix):
        with os.scandir(dfd) as it:
            entries = sorted(it, key=lambda e: e.name)
        for e in entries:
            rel = prefix + e.name
            st = e.stat(follow_symlinks=False)
            if stat.S_ISDIR(st.st_mode):
                sub = open_dir(dfd, e.name)
                try:
                    yield from rec(sub, rel + "/")
                finally:
                    os.close(sub)
            else:
                yield rel, st
    try:
        yield from rec(start, base + "/" if base else "")
    finally:
        os.close(start)


def matching_files(root_fd, globs):
    """{glob: [(rel, stat)]} for every declared glob, nothing followed"""
    res = {}
    for g in globs:
        rx = glob_re(g)
        root, wild = glob_root(g)
        hits = []
        if not wild:
            try:
                parent = open_chain(root_fd, [p for p in root.split("/") if p])
            except FileNotFoundError:
                parent = None
            except Fatal as e:
                raise Refused(f"output {g}: {e}")
            if parent is not None:
                try:
                    st = lstat_at(parent, g.rsplit("/", 1)[-1])
                    if st is not None:
                        hits.append((g, st))
                finally:
                    os.close(parent)
        else:
            hits = [(rel, st) for rel, st in scan(root_fd, root) if rx.fullmatch(rel)]
        res[g] = hits
    return res


# ------------------------------------------------------------------------------------------------ capture
def internal_target(text, rel, roots):
    """repo-relative target of a RELATIVE link at `rel` whose target stays inside the same output root, else None"""
    if not text or os.path.isabs(text):
        return None
    t = os.path.normpath(os.path.join(os.path.dirname(rel), text)).replace(os.sep, "/")
    if t == ".." or t.startswith("../"):
        return None
    for r in roots:
        inside = (lambda x: x == r or x.startswith(r + "/")) if r else (lambda x: True)
        if inside(rel) and inside(t) and t != r:
            return t
    return None


def link_text(root_fd, rel):
    """what the symlink at `rel` says, or None"""
    try:
        pfd, name = _parent(root_fd, rel)
        try:
            return os.readlink(name, dir_fd=pfd)
        finally:
            os.close(pfd)
    except (OSError, Fatal):
        return None


def in_checkout(root_fd, rel):
    """is `rel` a relative symlink that names a place inside the checkout?"""
    return internal_target(link_text(root_fd, rel), rel, [""]) is not None


def link_target(src_fd, rel, roots):
    """an internal link (see internal_target) to a regular file -> (target rel, its stat); else None.  Read, never followed."""
    parts = rel.split("/")
    try:
        pfd = open_chain(src_fd, parts[:-1])
        try:
            text = os.readlink(parts[-1], dir_fd=pfd)
        finally:
            os.close(pfd)
        t = internal_target(text, rel, roots)
        if t is None:
            return None
        tp = t.split("/")
        tfd = open_chain(src_fd, tp[:-1])
        try:
            st = lstat_at(tfd, tp[-1])
        finally:
            os.close(tfd)
        return (t, st) if st is not None and stat.S_ISREG(st.st_mode) else None
    except (OSError, Fatal):
        return None


def collect(src_fd, globs, links=None, optional=()):
    """declared output globs -> {rel: st}.  Every glob not in `optional` must match; a symlink is a Refused capture, a special file is fatal.
    `links` (a dict, the uncached handoff only): a relative link to a regular file of the checkout is let through as {rel: target}; one
    to a directory of the checkout, or to nothing, is left out."""
    found = {}
    for g, hits in matching_files(src_fd, globs).items():
        for rel, st in hits:
            if stat.S_ISLNK(st.st_mode) and links is not None:
                hit = link_target(src_fd, rel, [""])
                if hit:
                    links[rel], found[rel] = hit[0], hit[1]
                    continue
                if in_checkout(src_fd, rel):
                    log(f"{rel} is a link to a directory or to nothing: a task that reads a copy of these outputs does not get it")
                    continue
            if stat.S_ISLNK(st.st_mode):
                raise Refused(f"symlink in outputs: {rel}")
            if not stat.S_ISREG(st.st_mode):
                raise Fatal(f"not a regular file: {rel}")
            found[rel] = st
        if not hits and g not in optional:
            raise Fatal(f"declared output '{g}' matched no files (the task did not produce what it declares)")
    return found


def open_src(src_fd, rel):
    parts = rel.split("/")
    try:
        parent = open_chain(src_fd, parts[:-1])
        try:
            return os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=parent)
        finally:
            os.close(parent)
    except (OSError, Fatal) as e:
        raise Refused(f"cannot read output {rel} without following a link ({e})")


def fresh_dir(pkg_fd, sub, task, mode):
    """(re)create <pkg>/<sub>/<task> empty; every ancestor verified NOFOLLOW; returns its fd"""
    d = open_dir(pkg_fd, sub, create=True, mode=0o755)
    try:
        wipe_child(d, task)
        os.mkdir(task, mode, dir_fd=d)
        return open_dir(d, task)
    finally:
        os.close(d)


def wipe_sub(pkg_fd, sub, task):
    try:
        d = open_dir(pkg_fd, sub)
    except FileNotFoundError:
        return
    try:
        wipe_child(d, task)
    finally:
        os.close(d)


def snapshot(globs):
    """in-place: {rel: (ino, mtime_ns, size)} of what already sits in the output globs before the steps run (after clean_previous
    and AFTER placement, so: files tt-cache did not produce for this task) - a file the steps leave untouched is never captured"""
    root = open_root()
    try:
        return {rel: (st.st_ino, st.st_mtime_ns, st.st_size) for hits in matching_files(root, globs).values() for rel, st in hits}
    except Refused:
        return {}
    finally:
        os.close(root)


def produced(src_fd, globs, pre=None, foreign=(), links=None, optional=()):
    """declared outputs this run produced: in-place, a file present before the steps that they left untouched is not the task's,
    and a file another task created locally (a producer's artifact placed into a shared dir) is never captured by this one"""
    files = collect(src_fd, globs, links, optional)
    if pre:
        files = {r: st for r, st in files.items() if pre.get(r) != (st.st_ino, st.st_mtime_ns, st.st_size)}
    return {r: st for r, st in files.items() if r not in foreign}


CAPTURE_THREADS = max(1, min(8, os.cpu_count() or 1))


def capture(slug, task, src, ms, pre=None, foreign=(), handoff=False):
    """declared outputs of `src` (a directory path) -> out/<task> (files + MANIFEST).  Secrets / symlinks -> Refused.
    `pre` (in-place): files present before the run; those the steps did not touch are left out.  `foreign`: files other tasks
    created locally, never captured.  `handoff`: the re-run of a refused capture - a private, run-local copy for this run's
    consumers (symlinks still refused; the secret checks are what refused it, Turbo never caches it, check deletes it)."""
    globs, optional = globs_of(slug, task), optional_of(slug, task)
    private = handoff or bool(uncached_reason(slug, task))
    fmode = 0o700 if private else 0o755
    src_fd = os.open(src, DIR_FLAGS)
    pkg = gen_fd("pkgs", slug)
    try:
        wipe_sub(pkg, "out", task)                               # whatever happens below, no earlier artifact survives
        links = {} if handoff else None                          # the handoff lets internal relative links through (as copies)
        files = produced(src_fd, globs, pre, foreign, links, optional)
        if not files and set(globs) - optional:
            raise (Refused if handoff else Fatal)("the declared outputs hold nothing this task produced")
        if not private:
            why = generated_include(slug, src_fd, files)
            if why:
                raise Refused(why)
        srcs = {} if handoff else secret_sources(slug, task)
        from_src = {}
        for rel, st in files.items():                            # a verbatim copy of an overridden secret file: path only, no bytes
            cand = [s for s, (sz, _) in srcs.items() if sz == st.st_size]
            if cand:
                with os.fdopen(open_src(src_fd, (links or {}).get(rel, rel)), "rb") as f:
                    h = hashlib.sha256()
                    for c in chunks(f):
                        h.update(c)
                hit = [s for s in cand if srcs[s][1] == h.hexdigest()]
                if hit:
                    from_src[rel] = (hit[0], h.hexdigest(), st.st_size, 0o755 if st.st_mode & 0o111 else 0o644)
        bad = [] if handoff else sorted(r for r in files if secret(r) and r not in from_src)
        if bad:
            raise Refused("outputs match the secret policy: " + ", ".join(bad[:5]) + (" ..." if len(bad) > 5 else ""))
        tfd = fresh_dir(pkg, "out", task, fmode)
        try:
            ffd = open_dir(tfd, "files", create=True, mode=fmode)
            wdirs, meta, named = {}, {}, []
            try:
                todo = []
                for rel in sorted(files):
                    if rel in from_src:
                        src, dig, size, mode = from_src[rel]
                        meta[rel] = {"from": src, "sha256": dig, "size": size, "mode": mode}
                        continue
                    parts = rel.split("/")
                    key = "/".join(parts[:-1])
                    if key not in wdirs:
                        wdirs[key] = open_chain(ffd, parts[:-1], create=True, mode=fmode)
                    todo.append((rel, parts[-1], wdirs[key]))

                def one(job):
                    """copy one file, its sha256 while copying, then the leak check of the CAPTURED bytes: (rel, meta, why)"""
                    rel, name, dfd = job
                    with os.fdopen(open_src(src_fd, (links or {}).get(rel, rel)), "rb") as f:
                        st = os.fstat(f.fileno())
                        if not stat.S_ISREG(st.st_mode):
                            raise Fatal(f"not a regular file: {rel}")
                        exe = bool(st.st_mode & 0o111)
                        mode = (0o700 if exe else 0o600) if private else (0o755 if exe else 0o644)
                        dig = write_new(dfd, name + BLOB, chunks(f), mode)
                    acc, why, _found.root = [], None, False
                    if not handoff:
                        fd = os.open(name + BLOB, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=dfd)
                        with os.fdopen(fd, "rb") as f:               # the CAPTURED bytes are what is checked
                            why = leak(rel, f, acc)
                    m = {"sha256": dig, "size": st.st_size, "mode": 0o755 if exe else 0o644}
                    if _found.root and not handoff:
                        named.append(rel)
                    if acc:
                        m["opaque"] = acc                        # allowlisted opaque packages (nested ones too), for audit
                    return rel, m, why

                # file I/O and sha256 release the GIL: a solution build's thousands of outputs are copied side by side
                # (fx62, 473 MB: 2.4 s -> see docs/phase5).  Results are taken in path order: the first refusal is deterministic.
                from concurrent.futures import ThreadPoolExecutor
                with ThreadPoolExecutor(max_workers=CAPTURE_THREADS) as ex:
                    for rel, m, why in ex.map(one, todo):
                        if why:
                            raise Refused(why)
                        meta[rel] = m
            finally:
                for d in wdirs.values():
                    os.close(d)
                os.close(ffd)
            m = {"v": 3, "slug": slug, "task": task, "files": meta, "ms": ms}
            if handoff:
                m["handoff"] = True
            if named:
                m["at"] = ROOT
                m["named"] = min(named)
            data = json.dumps(m, sort_keys=True).encode()
            write_new(tfd, "MANIFEST", iter([data]), 0o600 if private else 0o644)
        finally:
            os.close(tfd)
    except Refused:
        wipe_sub(pkg, "out", task)
        raise
    finally:
        os.close(pkg)
        os.close(src_fd)


def unseen_generated(project):
    """no portable pdb: did the compile cache of this run find out that `project` has no generated source to worry about?  It knows the
    generators, and stores nothing when it cannot tell (tt-dotnet/TtCompileCache.cs)"""
    d = os.path.join(GEN, LOCAL, "state", "dncache", "events")
    node, kinds = os.path.join(ROOT, project) + "|", set()
    for n in os.listdir(d) if os.path.isdir(d) else []:
        with open(os.path.join(d, n), encoding="utf-8", errors="replace") as f:
            kinds.update(ln.split("\t")[1] for ln in f if ln.startswith(node) and ln.count("\t") > 1)
    return not (kinds & {"hit", "compiled"}) or bool(kinds & {"uncached", "compiled-after-hit", "save-error"})


def generated_include(slug, src_fd, files):
    """why these outputs depend on files no key covers: a source made during the build (by a generator) has an <include> documentation
    comment.  `tt-cache run` read the sources of the checkout before the build (gen.py doc_includes); generated ones are only in the pdb.
    Only an assembly with a documentation file counts: without one the compiler reads no included file.  Every documentation file in the
    outputs is checked, whatever its name: a target can name the assembly during the build, and a file that is equal to one in a package
    or next to a tracked assembly can still be what this build wrote.  Without a pdb to look into, only the compile cache of this run can
    tell (unseen_generated).  None = fine"""
    try:
        with open(os.path.join(GEN, "manifest.json")) as f:
            projects = json.load(f)["projects"]
        if projects[slug]["lang"] != "dotnet":
            return None
        mine = sorted({p for s in [slug, *projects[slug].get("closure", [])] for p in projects.get(s, {}).get("assemblies", {}).values()})
        built = {n: p for pr in projects.values() if pr["lang"] == "dotnet" for n, p in pr.get("assemblies", {}).items()}
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return None                                              # no dotnet project of `tt-cache gen`
    # EmbedAllSources puts the sources of the checkout into the pdb too.  Equal bytes alone do not make one of them: a generator can copy
    # a source, and the compiler then looks for its includes elsewhere.  So the path the compiler recorded must be that source as well
    known: dict[str, set[str]] = {}
    docs = os.path.join(GEN, "state", "docs")
    for n in os.listdir(docs) if os.path.isdir(docs) else []:
        try:
            with open(os.path.join(docs, n)) as f:
                for rel, digest in json.load(f)["sources"].items():
                    known.setdefault(digest, set()).update(f"{top}/{rel}" for top in {ROOT, os.path.realpath(ROOT), "/_"})
        except (OSError, ValueError, KeyError, AttributeError):
            pass

    def read(rel, n=-1):
        with os.fdopen(open_src(src_fd, rel), "rb") as f:
            return f.read(n)
    where = {}                                                   # file name of an assembly or pdb -> the directories that have one
    for rel in files:
        d, _, n = rel.rpartition("/")
        if n.endswith((".pdb", ".dll", ".exe")):
            where.setdefault(n, set()).add(d)
    seen = set()
    for rel in sorted(r for r in files if r.lower().endswith(".xml")):
        name = docinclude.assembly_of(read(rel, 4096))
        if not name:
            continue
        here = os.path.dirname(rel)
        dirs = set().union(*(where.get(name + x, ()) for x in (".pdb", ".dll", ".exe")))
        there = [[c for c in (f"{d}/{name}{x}".lstrip("/") for x in (".pdb", ".dll", ".exe")) if c in files]
                 for d in ([here] if here in dirs else sorted(dirs))]      # DocumentationFile can put it into a directory of its own
        pdbs, blind = [], not there
        for cs in there:
            for c in cs:
                data = read(c)
                key = hashlib.sha256(data).digest()              # the same assembly in the bin/ of every project that uses it
                if key in seen:
                    break
                found = list(docinclude.portable_pdbs(data))
                if found:
                    seen.add(key)
                    pdbs += [(c, x) for x in found]
                    break
            else:
                blind = True
        if blind and any(unseen_generated(p) for p in ([built[name]] if name in built else mine)):
            return f"{rel}: without a portable pdb tt-cache cannot tell whether a generated source has an <include> documentation comment"
        for c, pdb in pdbs:
            try:
                for path, text in docinclude.embedded_sources(pdb):
                    if (path or "").replace("\\", "/") in known.get(hashlib.sha256(text).hexdigest(), ()):
                        continue
                    if why := docinclude.generated(text):
                        return f"{c}: a generated source {why}, and no key covers the files it reads"
            except (ValueError, KeyError, IndexError, struct.error) as e:
                return f"{c}: cannot tell whether a generated source has an <include> documentation comment ({type(e).__name__})"
    return None


def recompile_docs(slug, shared_dir):
    """MSBuild does not know the files an <include> documentation comment reads, so on top of an earlier obj/ it would keep the old
    documentation.  Age that file: an output older than its inputs makes MSBuild compile again.  Nothing is deleted or rewritten"""
    try:
        with open(os.path.join(GEN, LOCAL, "state", "docobj.json")) as f:
            dirs = json.load(f)[slug]
    except (OSError, ValueError, KeyError):
        return
    for d in dirs:
        top = os.path.join(shared_dir or ROOT, d)
        for dp, _, fns in os.walk(top) if not os.path.islink(top) else []:
            for p in (os.path.join(dp, n) for n in fns if n.lower().endswith(".xml")):
                if os.path.islink(p):
                    continue
                with open(p, "rb") as f:
                    ours = docinclude.assembly_of(f.read(4096))
                if ours:
                    os.utime(p, (946684800, 946684800))


def secret_sources(slug, task):
    """{repo rel: (size, sha256)} of the tracked secret files a `secrets = "exclude"` override takes out of this task's cache entry"""
    out = {}
    srcs = cfg(slug).get("secretSources", {}).get(task, [])
    if not srcs:
        return out
    root = open_root()
    try:
        for rel in srcs:
            try:
                with os.fdopen(open_src(root, safe_rel(rel)), "rb") as f:
                    h, n = hashlib.sha256(), 0
                    for c in chunks(f):
                        h.update(c)
                        n += len(c)
                out[rel] = (n, h.hexdigest())
            except (OSError, Fatal, Invalid, Refused):
                pass
    finally:
        os.close(root)
    return out


def record_refusal(slug, task, why):
    """read by `tt-cache run`, which re-runs the task uncached (Turbo `cache: false`, nothing captured)"""
    d = os.path.join(GEN, LOCAL, "state", "refused")
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, f"{slug}.{task}"), "w") as f:
        f.write(why + "\n")
    print(f"UNCACHED: {slug}#{task}: {why}; nothing is cached, the task is re-run uncached", file=sys.stderr, flush=True)


# ------------------------------------------------------------------------------------------------ in-place guards + placement
def out_roots(globs):
    """repo-relative paths an in-place task writes: the literal root dir of every glob, or the literal file itself"""
    res = []
    for g in globs:
        root, wild = glob_root(g)
        res.append(root if wild else g)
    return sorted(set(r for r in res if r))


def no_link_on_the_way(rel, ours=()):
    """refuse a symlink (or non-directory) among the existing components of repo-relative `rel`, and below it if it is a directory.
    `ours`: links the producer's build made, which its consumers only read"""
    root = open_root()
    try:
        parts = rel.split("/")
        fd = os.dup(root)
        try:
            for i, p in enumerate(parts):
                st = lstat_at(fd, p)
                if st is None:
                    return
                if stat.S_ISLNK(st.st_mode):
                    raise Fatal(f"{'/'.join(parts[:i + 1])} is a symlink: tt-cache never builds or restores through one")
                if i == len(parts) - 1:
                    if stat.S_ISDIR(st.st_mode):
                        sub = open_dir(fd, p)
                        os.close(fd)
                        fd = sub
                        for r, s in scan(fd, ""):
                            if stat.S_ISLNK(s.st_mode) and f"{rel}/{r}" not in ours and internal_target(os.readlink(r, dir_fd=fd), f"{rel}/{r}", [rel]) is None:
                                raise Fatal(f"{rel}/{r} is a symlink: tt-cache never builds or restores through one")
                    return
                if not stat.S_ISDIR(st.st_mode):
                    raise Fatal(f"{'/'.join(parts[:i + 1])} is not a directory")
                sub = open_dir(fd, p)
                os.close(fd)
                fd = sub
        finally:
            os.close(fd)
    except Refused as e:                                         # a link inside the tree, reported by scan()
        raise Fatal(str(e))
    finally:
        os.close(root)


def preflight(roots, ours=()):
    """an in-place task writes only build products: refuse symlinks and user-owned files (tracked / not ignored) under its outputs"""
    for r in roots:
        no_link_on_the_way(r, ours)
    own = owned_under(roots)
    if own:
        raise Fatal(f"{sorted(own)[0]} is a user-owned file (git-tracked or not ignored) inside a declared output: tt-cache will not let "
                    f"a build write there (declare a dedicated, ignored output directory)")


# ------------------------------------------------------------------------------------------------ content digests of many files
# A solution build's outputs are mostly copies: MSBuild's copy-local clones each dll into every bin/ that needs it, and on a
# reflink filesystem (btrfs, XFS) the clones share the original's physical extents and are not in the page cache.  Hashing them all
# read OrchardCore's 2.7 GB cold (8 s).  Two regular files whose physical extent maps are identical (same size, same logical ->
# physical layout, every extent a real on-disk one) hold the same bytes, so one member of each such group is hashed.  With
# `sync` the kernel first writes back the file's dirty pages (FIEMAP_FLAG_SYNC): a change still in the page cache - a write through
# a shared memory map - moves the changed range to new extents on a copy-on-write filesystem, or leaves an extent that is not
# shared, so a changed file never joins an unchanged twin.  Anything FIEMAP cannot describe exactly is hashed on its own.
_FS_IOC_FIEMAP = 0xC020660B
_FIEMAP_HDR, _FIEMAP_EXT = "=QQIIII", "=QQQ2QI3I"
_FIEMAP_N = 1024
_FE_LAST, _FE_INEXACT = 0x1, 0x2 | 0x4 | 0x80 | 0x100 | 0x200 | 0x400  # UNKNOWN DELALLOC ENCRYPTED NOT_ALIGNED INLINE TAIL


def extent_map(fd, sync):
    """the file's physical extent map as a tuple, or None (not supported, too fragmented, or an extent without a fixed place)"""
    import struct
    hs, es = struct.calcsize(_FIEMAP_HDR), struct.calcsize(_FIEMAP_EXT)
    buf = bytearray(hs + _FIEMAP_N * es)
    struct.pack_into(_FIEMAP_HDR, buf, 0, 0, 0xFFFFFFFFFFFFFFFF, 1 if sync else 0, 0, _FIEMAP_N, 0)
    try:
        fcntl.ioctl(fd, _FS_IOC_FIEMAP, buf)
    except OSError:
        return None
    mapped = struct.unpack_from(_FIEMAP_HDR, buf, 0)[3]
    out = []
    for i in range(mapped):
        lo, ph, ln, _, _, fl, _, _, _ = struct.unpack_from(_FIEMAP_EXT, buf, hs + i * es)
        if fl & _FE_INEXACT:
            return None
        out.append((lo, ph, ln, fl & ~_FE_LAST))
        if fl & _FE_LAST:
            return tuple(out)
    return None                                                  # no extents (empty / all hole) or more than _FIEMAP_N


def _ident(st):
    return {"dev": st.st_dev, "ino": st.st_ino, "mode": stat.S_IMODE(st.st_mode), "size": st.st_size,
            "mtime_ns": st.st_mtime_ns, "ctime_ns": st.st_ctime_ns}


def content_digests(root, rels, sync=False):
    """{rel: (identity, sha256)} for every rel that is a regular file (no symlink followed); identical extent maps hashed once"""
    from concurrent.futures import ThreadPoolExecutor

    def probe(rel, pfd, name):
        if pfd is None:
            return None
        try:
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC | os.O_NONBLOCK, dir_fd=pfd)
        except OSError:
            return None
        try:
            st = os.fstat(fd)
            if not stat.S_ISREG(st.st_mode):
                return None
            m = extent_map(fd, sync) if st.st_size else None
            if m is None:
                h = hashlib.sha256()
                for c in iter(lambda: os.read(fd, 1 << 20), b""):
                    h.update(c)
                return _ident(st), None, h.hexdigest()
            return _ident(st), m, None
        except OSError:
            return None
        finally:
            os.close(fd)

    probed = {rel: r for rel, r in per_file_in_dirs(root, rels, probe) if r is not None}
    groups = {}
    for rel, (ident, m, _) in probed.items():
        if m is not None:
            groups.setdefault((ident["size"], m), []).append(rel)
    reps = [g[0] for g in groups.values()]

    def digest(rel, pfd, name):
        try:
            return None if pfd is None else sha_at(pfd, name)
        except OSError:
            return None
    got = dict(per_file_in_dirs(root, reps, digest))
    out = {}
    for rel, (ident, m, d) in probed.items():
        if m is not None:
            d = got.get(groups[(ident["size"], m)][0])
        if d is not None:
            out[rel] = (ident, d)
    return out


class Ledger:
    """files tt-cache created in the checkout (in-place outputs its tasks produced, producer artifacts it placed): state/created.json,
    {rel: {owner: "slug#task", dev, ino, mode, size, mtime_ns, ctime_ns, sha256}}, for a symlink `link` (its text) in place of
    sha256, read-modify-write under a lock.  tt-cache deletes or replaces a file in the
    checkout only when it is listed here AND still is that very file (identity, mode and digest): anything else is not tt-cache's."""

    def __init__(self):
        self.sfd = local_fd("state", create=True)
        self.lfd = os.open("created.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=self.sfd)
        self.d, self.dirty = {}, False

    def __enter__(self):
        fcntl.flock(self.lfd, fcntl.LOCK_EX)
        try:
            d = json.loads(read_small(self.sfd, "created.json"))
            self.d = d if isinstance(d, dict) else {}
        except (Invalid, ValueError):
            self.d = {}
        return self

    def __exit__(self, *a):
        try:
            if self.dirty:
                tmp = tmp_name("created.json")
                write_new(self.sfd, tmp, iter([json.dumps(self.d, sort_keys=True).encode()]), 0o600)
                os.rename(tmp, "created.json", src_dir_fd=self.sfd, dst_dir_fd=self.sfd)
        finally:
            os.close(self.lfd)
            os.close(self.sfd)

    # the identity of a file tt-cache created: the kernel's own record of it (a quick test: ctime changes on any write(2), chmod, rename
    # or link count change, and a replaced file is another inode) PLUS its content digest.  The identity alone is not enough: a
    # write through a shared memory map that was already writable changes the bytes without moving mtime/ctime, so tt-cache deleted a file
    # the user had edited.  The digest is computed in parallel (CAPTURE_THREADS) when the file is recorded and checked again right
    # before tt-cache deletes or replaces it.  An entry without a digest (written by the tt-cache of 2026-12-16) is never tt-cache's: kept, not deleted.
    KEYS = ("dev", "ino", "mode", "size", "mtime_ns", "ctime_ns")

    @staticmethod
    def ident(pfd, name):
        st = lstat_at(pfd, name)
        if st is None or not stat.S_ISREG(st.st_mode):
            return None
        return _ident(st)

    @classmethod
    def snapshot(cls, pfd, name, sha=None):
        """identity + digest of the file now, or None if it is not a regular file or changed while it was hashed"""
        cur = cls.ident(pfd, name)
        if cur is None:
            return None
        try:
            digest = sha or sha_at(pfd, name)
        except OSError:
            return None
        if cls.ident(pfd, name) != cur:
            return None
        return dict(cur, sha256=digest)

    def same_ident(self, rel, cur):
        """`rel` is listed with a digest and `cur` (an ident) is still the identity tt-cache recorded"""
        e = self.d.get(rel)
        if not isinstance(e, dict) or not isinstance(e.get("sha256"), str):
            return False
        keys = self.KEYS if "ctime_ns" in e else ("dev", "ino", "mode", "size")      # an entry of an older tt-cache: no timestamps
        return all(cur[k] == e.get(k) for k in keys)

    def ours(self, rel, pfd, name):
        """True if `rel` is listed and the file there is still exactly what tt-cache created: identity first (cheap), then the bytes"""
        cur = self.ident(pfd, name)
        if cur is None or not self.same_ident(rel, cur):
            return False
        try:
            return sha_at(pfd, name) == self.d[rel]["sha256"]
        except OSError:
            return False

    def record(self, rel, owner, pfd, name, sha=None):
        cur = self.snapshot(pfd, name, sha)
        if cur is not None:
            self.d[rel] = dict(cur, owner=owner)
            self.dirty = True

    def record_link(self, rel, owner, pfd, name):
        st = lstat_at(pfd, name)
        if st is not None and stat.S_ISLNK(st.st_mode):
            self.d[rel] = dict(_ident(st), link=os.readlink(name, dir_fd=pfd), owner=owner)
            self.dirty = True

    def links(self, root, owner):
        """the symlinks this task's build made that are still exactly as it made them"""
        out = set()
        for rel in self.owned_by(owner):
            e = self.d[rel]
            if "link" not in e:
                continue
            try:
                pfd, name = _parent(root, rel)
            except (OSError, Fatal):
                continue
            try:
                st = lstat_at(pfd, name)
                if st is not None and stat.S_ISLNK(st.st_mode) and all(_ident(st)[k] == e.get(k) for k in self.KEYS) \
                        and os.readlink(name, dir_fd=pfd) == e["link"]:
                    out.add(rel)
            finally:
                os.close(pfd)
        return out

    def drop(self, rel):
        if self.d.pop(rel, None) is not None:
            self.dirty = True

    def owned_by(self, owner):
        return sorted(r for r, e in self.d.items() if isinstance(e, dict) and e.get("owner") == owner)

    def foreign(self, owner):
        return {r for r, e in self.d.items() if isinstance(e, dict) and e.get("owner") != owner}


def _parent(root, rel, create=False):
    parts = rel.split("/")
    return open_chain(root, parts[:-1], create=create), parts[-1]


def per_file_in_dirs(root, rels, fn):
    """fn(rel, dir_fd, name) for every rel, side by side (CAPTURE_THREADS); each parent directory is opened ONCE (a solution
    build: 18k outputs in ~700 dirs - opening every file's directory chain was 124k open() calls).  A rel whose directory cannot
    be opened safely (missing, symlink) gets dir_fd None.  Returns [(rel, result)] in the order of `rels`."""
    from concurrent.futures import ThreadPoolExecutor
    dirs = {}
    jobs = []
    try:
        for rel in rels:
            d, _, name = rel.rpartition("/")
            if d not in dirs:
                try:
                    dirs[d] = open_chain(root, d.split("/") if d else [])
                except (FileNotFoundError, NotADirectoryError, Fatal):
                    dirs[d] = None
            jobs.append((rel, dirs[d], name))
        batches = [jobs[i:i + 32] for i in range(0, len(jobs), 32)]      # most calls are one stat: a future for each cost more than the work
        with ThreadPoolExecutor(max_workers=CAPTURE_THREADS) as ex:
            return list(zip(rels, (r for batch in ex.map(lambda b: [fn(*j) for j in b], batches) for r in batch)))
    finally:
        for fd in dirs.values():
            if fd is not None:
                os.close(fd)


def only(files, restore):
    """a restore [slug, task, [globs]] reads only those files of the producer (a test project's own bin/ of a solution build)"""
    if len(restore) < 3:
        return files
    rxs = [glob_re(g) for g in restore[2]]
    return {r: v for r, v in files.items() if any(rx.fullmatch(r) for rx in rxs)}


def place(restores):
    """outputs of the producers an in-place task reads at their real paths, from VALIDATED artifacts: missing files are created
    (exclusive), identical ones left alone, different ones replaced atomically ONLY if tt-cache created them (Ledger); a different file tt-cache
    did not create is a collision: reported, left untouched, the task fails.  Never through a symlink.  Placed files stay owned by
    the producer (its next run cleans them; a consumer never captures them).  Returns the paths that are the producers'."""
    root, theirs = open_root(), set()
    try:
        with Ledger() as led:
            for r in restores:
                ds, dt = r[0], r[1]
                a = Art(ds, dt)
                owner = f"{ds}#{dt}"
                try:
                    files = only(a.load(), r)
                    links = led.links(root, owner)
                    preflight(out_roots(globs_of(ds, dt)), links)
                    theirs.update(files)
                    now_owned = owned_under(sorted(files))
                    dirs = {}
                    try:
                        for rel, (sha, size, mode) in sorted(files.items()):
                            parts = rel.split("/")
                            key = "/".join(parts[:-1])
                            if key not in dirs:
                                dirs[key] = open_chain(root, parts[:-1], create=True)
                            pfd, name = dirs[key], parts[-1]
                            st = lstat_at(pfd, name)
                            if rel in links:                     # the producer built in place: its link is there, the copy is for views
                                continue
                            if st is not None and stat.S_ISREG(st.st_mode) and st.st_size == size and sha_at(pfd, name) == sha:
                                continue
                            if st is not None and (rel in now_owned or not led.ours(rel, pfd, name)):
                                raise Fatal(f"COLLISION {rel}: exists with different content and tt-cache did not create it: left untouched "
                                            f"(remove it, or let {ds}#{dt} rebuild it)")
                            tmp = tmp_name(name)
                            with a.open_file(rel) as bf:
                                dig = write_new(pfd, tmp, chunks(bf), mode)
                            try:
                                if dig != sha:
                                    raise Invalid(f"{ds}#{dt}: {rel} changed while placing it")
                                if st is None:
                                    try:
                                        os.link(tmp, name, src_dir_fd=pfd, dst_dir_fd=pfd, follow_symlinks=False)   # never overwrites
                                    except FileExistsError:
                                        raise Fatal(f"COLLISION {rel}: appeared while placing it: left untouched")
                                else:
                                    os.rename(tmp, name, src_dir_fd=pfd, dst_dir_fd=pfd)
                                    tmp = None
                            finally:
                                if tmp:
                                    os.unlink(tmp, dir_fd=pfd)
                            led.record(rel, owner, pfd, name, dig)
                    finally:
                        for d in dirs.values():
                            os.close(d)
                finally:
                    a.close()
    finally:
        os.close(root)
    return theirs


def drop_links(slug, task):
    """remove the symlinks an earlier in-place build of this task made, before preflight looks: the task would be refused for its own
    output, also in the uncached retry that such a link causes"""
    root = open_root()
    try:
        with Ledger() as led:
            mine = led.links(root, f"{slug}#{task}")
            for rel in mine - owned_under(sorted(mine)):
                pfd, name = _parent(root, rel)
                try:
                    os.unlink(name, dir_fd=pfd)
                finally:
                    os.close(pfd)
                led.drop(rel)
    finally:
        os.close(root)


def clean_previous(slug, task):
    """an in-place task starts from what a clean native build would see: the files tt-cache created for it last time (Ledger) are
    removed - only those that still are exactly what tt-cache created (a file the user changed, replaced or added is left alone)"""
    owner = f"{slug}#{task}"
    root = open_root()
    try:
        with Ledger() as led:
            mine = led.owned_by(owner)
            now_owned = owned_under(mine)                        # re-checked right before unlinking: a file tt-cache created that the
            for rel in mine:                                     # user has since added to git (or un-ignored) is theirs now
                if rel in now_owned:
                    log(f"{rel}: created by tt-cache, but now git-tracked (or not ignored): it is yours, left alone and forgotten")
                    led.drop(rel)

            # identity first (cheap), then the bytes (content_digests, extent maps synced: see there), then identity again right
            # before each unlink: a file whose identity or digest differs from what tt-cache recorded is the user's and stays
            same = [rel for rel, cur in per_file_in_dirs(root, [r for r in mine if r not in now_owned],
                                                         lambda rel, pfd, name: None if pfd is None else led.ident(pfd, name))
                    if cur is not None and led.same_ident(rel, cur)]
            dig = content_digests(root, same, sync=True)
            ok = {rel for rel, (cur, d) in dig.items() if led.same_ident(rel, cur) and d == led.d[rel].get("sha256")}

            def one(rel, pfd, name):
                if pfd is not None and rel in ok:
                    cur = led.ident(pfd, name)
                    if cur is not None and led.same_ident(rel, cur):
                        os.unlink(name, dir_fd=pfd)

            per_file_in_dirs(root, sorted(ok), one)              # a solution build: thousands of outputs
            for rel in mine:
                led.drop(rel)
    finally:
        os.close(root)


def record_created(slug, task, pre):
    """after an in-place run, also a failed one: whatever is at the declared outputs and was not there before the steps ran is tt-cache's
    (its build created it).  Without this the next run would take the leftovers of a failed build for the user's files"""
    owner = f"{slug}#{task}"
    root = open_root()
    try:
        with Ledger() as led:
            foreign, files, links = led.foreign(owner), set(), set()
            globs = globs_of(slug, task)
            for g in globs:
                try:
                    for rel, st in matching_files(root, [g])[g]:
                        if rel not in (pre or {}) and rel not in foreign:      # there before: the build may have rewritten it, not tt-cache's
                            (links if stat.S_ISLNK(st.st_mode) else files).add(rel)
                except (Fatal, OSError):
                    links.update(r for r in out_roots([g]) if link_text(root, r) is not None)      # the output folder itself is a link
            dig = content_digests(root, sorted(files))
            for rel, cur in per_file_in_dirs(root, sorted(dig), lambda rel, pfd, name: None if pfd is None
                                              else led.ident(pfd, name)):
                if cur is not None and cur == dig[rel][0]:       # unchanged while it was hashed
                    led.d[rel] = dict(cur, sha256=dig[rel][1], owner=owner)
                    led.dirty = True
            for rel in sorted(links):
                pfd, name = _parent(root, rel)
                try:
                    led.record_link(rel, owner, pfd, name)
                finally:
                    os.close(pfd)
    finally:
        os.close(root)
    building(slug, task).unlink(missing_ok=True)


def building(slug, task, d="building"):
    """there while the steps of an in-place task run: the paths at its outputs that are not its own.  `killed`: of an earlier run that did
    not live to call adopt_interrupted"""
    return Path(GEN, LOCAL, "state", d, f"{slug}.{task}")


def set_killed_aside():
    """the start of a run: a task that an earlier run left unfinished may have written its outputs, but the user can have added files since.
    Nothing is taken for tt-cache's, the refusal only says what may have happened"""
    d = Path(GEN, LOCAL, "state", "building")
    for f in d.iterdir() if d.is_dir() else []:
        (d.parent / "killed").mkdir(exist_ok=True)
        f.replace(d.parent / "killed" / f.name)


def adopt_interrupted():
    """the end of a run, with every process gone and the lock still held: what a killed task wrote is recorded as tt-cache's"""
    d = Path(GEN, LOCAL, "state", "building")
    for f in sorted(d.iterdir()) if d.is_dir() else []:
        slug, _, task = f.name.rpartition(".")
        try:
            record_created(slug, task, dict.fromkeys(json.loads(f.read_text())))
        except (Fatal, OSError, ValueError, TypeError) as e:
            log(f"{slug}#{task}: cannot record what the interrupted build wrote ({e})")


def installed(when):
    """around `pnpm install`: a `prepare` script can build into the declared outputs.  What it made is tt-cache's, like a build's"""
    save = Path(GEN, LOCAL, "state", "install.json")
    if when == "before":
        tasks = []
        for slug in sorted(os.listdir(os.path.join(GEN, "pkgs"))):
            try:
                c = cfg(slug)
                tasks += [(slug, t) for t in sorted(c["outputs"], key=lambda t: TASK_ORDER.get(t, 9))
                          if c["lang"] == "js" and c["outputs"][t] and c["modes"].get(t) == "inplace"]
            except (Fatal, KeyError):
                continue
        save.parent.mkdir(parents=True, exist_ok=True)
        save.write_text(json.dumps([[s, t, dev_outputs(s, t)] for s, t in tasks]))
    else:
        for slug, task, before in json.loads(save.read_text()):
            record_dev(slug, task, before)
        save.unlink()
    return 0


def dev_outputs(slug, task):
    """{rel: identity} of the files at the declared outputs (developer mode: nothing is cleaned or protected, MSBuild decides)"""
    root = open_root()
    try:
        return {rel: _ident(st) for hits in matching_files(root, globs_of(slug, task)).values() for rel, st in hits
                if stat.S_ISREG(st.st_mode)}
    except Refused:
        return {}
    finally:
        os.close(root)


def record_dev(slug, task, before):
    """after a developer-mode build: the ledger keeps following tt-cache's own files, so that a later clean run can still remove them.
    New files are tt-cache's, and so are files that were tt-cache's and that this build rewrote; a file that was there and not tt-cache's (a plain
    build's) stays not tt-cache's.  Only new and changed files are hashed: an up-to-date build hashes nothing"""
    owner = f"{slug}#{task}"
    after = dev_outputs(slug, task)
    root = open_root()
    try:
        with Ledger() as led:
            todo = sorted(rel for rel, cur in after.items() if cur != before.get(rel)
                          and (led.same_ident(rel, before[rel]) if rel in before else True)
                          and led.d.get(rel, {}).get("owner", owner) == owner)
            for rel, (cur, sha) in content_digests(root, todo).items():
                if cur == after[rel]:
                    led.d[rel] = dict(cur, sha256=sha, owner=owner)
                    led.dirty = True
    finally:
        os.close(root)


# ------------------------------------------------------------------------------------------------ running the steps
class Lock:
    """flock on a file that is never deleted (non-inheritable descriptor: no child, let alone a lingering one, can hold it)"""

    def __init__(self, dfd, name):
        self.fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600, dir_fd=dfd)

    def __enter__(self):
        fcntl.flock(self.fd, fcntl.LOCK_EX)
        return self

    def __exit__(self, *a):
        os.close(self.fd)


def subreaper():
    """Linux: every process our children start - also those that double-fork or setsid away from the process group - is re-parented
    to us when its parent exits, so we can find and wait for it by PID (not by command line or process group)"""
    try:
        import ctypes
        ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0)       # PR_SET_CHILD_SUBREAPER
        return True
    except (OSError, AttributeError):
        return False


def _children(pid):
    kids = []
    try:
        for tid in os.listdir(f"/proc/{pid}/task"):
            try:
                with open(f"/proc/{pid}/task/{tid}/children") as f:
                    kids += [int(x) for x in f.read().split()]
            except OSError:
                pass
    except OSError:
        pass
    return kids


def idle_command(argv):
    """is this the command line of an idle build server?  sccache starts its server as itself without arguments; `sccache rustc ...` is
    a compile, and any other process may have the word in a path"""
    if os.path.basename(argv[0]) == "sccache" and argv[1:] in ([], ["--start-server"]):
        return True
    return bool(IDLE_SERVERS.search(" ".join(argv)))


def _idle_server(pid):
    try:
        with open(f"/proc/{pid}/cmdline", "rb") as f:
            return idle_command(f.read().decode("utf-8", "replace").rstrip("\0").split("\0"))
    except OSError:
        return False


def _registered_idle():
    """PIDs that registered themselves as non-writers (the cache watchdog: `echo $BASHPID > "$TT_CACHE_IDLE_DIR/$BASHPID"`)"""
    try:
        return {int(n) for n in os.listdir(os.path.join(GEN, LOCAL, "state", "idle")) if n.isdigit()}
    except (OSError, TypeError):
        return set()


def descendants():
    """PIDs of every live process below us (our subreaper tree), idle build servers and their subtrees left out"""
    out, todo, idle = [], _children(os.getpid()), _registered_idle()
    while todo:
        p = todo.pop()
        if p in idle or _idle_server(p):
            continue
        try:
            with open(f"/proc/{p}/stat") as f:
                if f.read().rsplit(")", 1)[1].split()[0] == "Z":
                    continue                                     # a zombie of ours: reaped below
        except (OSError, IndexError):
            continue
        out.append(p)
        todo += _children(p)
    return out


def wait_group(pgid):
    """every process the build started has exited (idle build servers excepted) before its outputs are captured, the shared dir is
    handed to the next task or the checkout lock is released: tracked by PID through the subreaper tree (helpers that left the
    process group included) and, without /proc, by probing the group; stragglers are killed after TT_CACHE_PG_WAIT seconds"""
    deadline = time.time() + PG_WAIT
    procfs = os.path.isdir(f"/proc/{os.getpid()}/task")
    kills = 0
    while True:
        while True:                                              # reap re-parented orphans
            try:
                if os.waitpid(-1, os.WNOHANG)[0] == 0:
                    break
            except ChildProcessError:
                break
        if procfs:
            left = descendants()
        else:
            try:
                os.killpg(pgid, 0)
                left = [-pgid]
            except (ProcessLookupError, PermissionError):
                left = []
        if not left:
            return
        if time.time() > deadline:
            log(f"killing {len(left)} build process(es) still running after the build returned")
            for p in left:
                try:
                    os.kill(p, signal.SIGKILL)
                except (ProcessLookupError, PermissionError):
                    pass
            kills += 1
            if kills >= 3:
                return
            deadline = time.time() + 5
            continue
        time.sleep(0.05)


def _pump(rfd, stop, out):
    """task output -> our stdout (what Turbo shows and caches as the task log), secrets redacted line by line.  Stops at EOF, or once
    `stop` is set and nothing more is readable (an idle build server may keep the pipe open)."""
    import select
    red, buf = Redactor(), b""
    while True:
        ready, _, _ = select.select([rfd], [], [], 0.1)
        if not ready:
            if stop.is_set():
                break
            continue
        data = os.read(rfd, 1 << 16)
        if not data:
            break
        buf += data
        *lines, buf = buf.split(b"\n")
        if len(buf) > (1 << 20):
            lines.append(buf)
            buf = b""
        if lines:
            out.write(b"".join(red.line(x + b"\n") for x in lines))
            out.flush()
    if buf:
        out.write(red.line(buf))
        out.flush()


def run_steps(cwd, steps, env):
    """sh -c in its own process group; SIGINT/SIGTERM to us is passed on to the whole group.  Its output goes through the redactor:
    Turbo caches task logs, and a secret a build prints must never reach the cache."""
    rfd, wfd = os.pipe()
    try:
        p = subprocess.Popen(["sh", "-c", " && ".join(steps)], cwd=cwd, env=env, start_new_session=True, stdin=subprocess.DEVNULL,
                             stdout=wfd, stderr=wfd)
    finally:
        os.close(wfd)
    stop = threading.Event()
    th = threading.Thread(target=_pump, args=(rfd, stop, sys.stdout.buffer), daemon=True)
    th.start()

    def fwd(sig, _frm):
        try:
            os.killpg(p.pid, sig)
        except ProcessLookupError:
            pass
    old = {s: signal.signal(s, fwd) for s in (signal.SIGINT, signal.SIGTERM)}
    try:
        rc = p.wait()
        wait_group(p.pid)
        return rc
    finally:
        stop.set()
        th.join(10)
        if not th.is_alive():
            os.close(rfd)
        for s, h in old.items():
            signal.signal(s, h)


def cargo_bins(w, s):
    """copy the binaries THIS cargo build produced from the shared target dir $S (debug/, or <triple>/debug/ with CARGO_BUILD_TARGET) to the task's own dir $W: the `executable` of every
    compiler-artifact message of this package in $W/cargo.json (cargo reports up-to-date ones too).  A stale binary another build left in $S
    is in no message; a binary that is not a declared output is an error, never silently left out of the cache entry."""
    slug = os.path.relpath(w, os.path.join(GEN, LOCAL, "pkgs")).split(os.sep)[0]
    outs = {os.path.basename(o): o for o in globs_of(slug, "build")}
    manifest = os.path.realpath(os.path.join(ROOT, cfg(slug)["dir"], "Cargo.toml"))
    top = os.path.realpath(s)
    done = []
    with open(os.path.join(w, "cargo.json"), encoding="utf-8") as f:
        for line in f:
            if not line.startswith("{"):
                continue
            try:
                m = json.loads(line)
                if (m["reason"] != "compiler-artifact" or not m["executable"] or m["target"]["kind"] != ["bin"]
                        or os.path.realpath(m["manifest_path"]) != manifest):
                    continue
                exe = m["executable"]
            except (ValueError, KeyError, TypeError):            # a proc macro's own println! shares cargo's stdout
                continue
            rel = outs.get(os.path.basename(exe))
            if rel is None or not re.fullmatch(r"([^/]+/)?debug", os.path.relpath(os.path.dirname(os.path.realpath(exe)), top)):
                raise Fatal(f"{slug}: cargo produced {exe}, which is not a declared output")
            os.makedirs(os.path.dirname(os.path.join(w, rel)), exist_ok=True)
            shutil.copy2(exe, os.path.join(w, rel))
            done.append(os.path.basename(exe))
    log(f"{slug}: cargo produced {', '.join(sorted(done)) or 'no binaries'}"
        + (f" (not built, required-features: {', '.join(left)})" if (left := sorted(set(outs) - set(done))) else ""))
    return 0


def _term(sig, _frm):
    raise SystemExit(128 + sig)                                  # finally-blocks run: temp files, work dirs, locks are cleaned up


def cmd_run(slug, task):
    c = cfg(slug)
    if not os.path.isfile(os.path.join(GEN, "state", "fp", slug + ".json")):
        raise Fatal(f"toolchain fingerprint state/fp/{slug}.json missing: run through `tt-cache run` (the key would not be honest)")
    mode, globs = c["modes"][task], c["outputs"].get(task, [])
    t0 = time.time_ns()
    mark(f"{slug}#{task}: stage prepare")
    subreaper()
    signal.signal(signal.SIGTERM, _term)
    if mode == "inplace":
        unprotect(slug, task)                                    # a killed run of an older tt-cache: put back what it overwrote
        drop_links(slug, task)
        preflight(out_roots(globs))
    dev = dev_build(slug, task) if mode == "inplace" else None
    if dev is not None:
        log(f"{slug}#{task}: developer mode: existing bin/ and obj/ are kept, MSBuild decides what to build")
    elif mode == "inplace":
        clean_previous(slug, task)
    pkg, scratch = gen_fd("pkgs", slug), local_fd("pkgs", slug, create=True)
    try:
        wipe_sub(pkg, "out", task)
        os.close(fresh_dir(scratch, "work", task, 0o700))
    finally:
        os.close(pkg)
        os.close(scratch)
    w = os.path.join(GEN, LOCAL, "pkgs", slug, "work", task)
    env = dict(os.environ, W=w, R=ROOT)
    for v in ("TT_CACHE_DOTNET_COMMIT_FLAGS", "TT_CACHE_MSBUILD_SERVER", "TT_CACHE_MSBUILD_REUSE"):      # see DOTNET_COMMIT_FLAGS, MSBUILD_SERVER in gen.py
        env.pop(v, None)
    if dev is not None:
        if dev.get("stamped"):
            env["TT_CACHE_DOTNET_COMMIT_FLAGS"] = ""
        if reuses_msbuild(os.path.join(ROOT, c["cwd"][task]), env):
            env["TT_CACHE_MSBUILD_REUSE"] = ""
            env["TT_CACHE_MSBUILD_SERVER"] = env.get("DOTNET_CLI_USE_MSBUILD_SERVER", "")    # "" = the SDK's default
    restores = []
    for r in c.get("restores", {}).get(task, []):
        if mode == "inplace" and in_place_restore(r):
            log(f"{slug}#{task}: {r[0]}#{r[1]} is uncached and built in place in this run: its outputs are read where it built them")
        else:
            restores.append(r)
    for r in restores:                                            # a run-local, validated view of each producer's outputs under
        ds, dt = r[0], r[1]
        view = os.path.join(w, "deps", f"{ds}.{dt}")
        a = Art(ds, dt)
        try:
            for rel in only(a.load(), r):
                os.makedirs(os.path.dirname(os.path.join(view, rel)), exist_ok=True)
                with a.open_file(rel) as f, open(os.path.join(view, rel), "xb") as o:
                    shutil.copyfileobj(f, o)
        finally:
            a.close()
        dep = "DEP_" + re.sub("[^A-Z0-9]", "_", f"{ds}_{dt}".upper())
        env["TT_CACHE_" + dep] = env["TT_" + dep] = view          # TT_DEP_*: the name before the command was renamed
    cwd = os.path.join(ROOT, c["cwd"][task])
    shared = c.get("shared", {}).get(task)
    pre = before = None
    try:
        placed = place(restores) if restores else set()
        if dev is not None:                                      # developer mode: the existing outputs ARE this build's
            before = dev_outputs(slug, task)
        elif mode == "inplace":
            refuse_collisions(slug, task, collisions(slug, task, globs, placed))
            pre = snapshot(globs)                                # after placement: placed files are never this task's outputs
            f = building(slug, task)
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text(json.dumps(sorted(pre)))
            building(slug, task, "killed").unlink(missing_ok=True)
        mark(f"{slug}#{task}: steps")
        if shared:
            sfd = local_fd("shared", create=True)
            try:
                os.close(open_dir(sfd, shared, create=True))
                env["S"] = os.path.join(GEN, LOCAL, "shared", shared)
                with Lock(sfd, shared + ".lock"):
                    recompile_docs(slug, env["S"])
                    rc = run_steps(cwd, c["steps"][task], env)
                    rc = after_build(slug, task, mode, w, t0, pre, rc)
            finally:
                os.close(sfd)
        else:
            if dev is None:
                recompile_docs(slug, None)
            rc = run_steps(cwd, c["steps"][task], env)
            if dev is not None:                                  # also after a failed build: what it did write is tt-cache's
                mark(f"{slug}#{task}: ledger (outputs this build changed)")
                record_dev(slug, task, before)
            rc = after_build(slug, task, mode, w, t0, pre, rc, dev is not None)
    finally:
        scratch = local_fd("pkgs", slug)
        try:
            wipe_sub(scratch, "work", task)
        finally:
            os.close(scratch)
        mark(f"{slug}#{task}: done")
    return rc


def refuse_collisions(slug, task, hit):
    """the user's files are never saved and put back around a build: a killed run would leave them overwritten"""
    if not hit:
        return
    roots = [r for r in out_roots(globs_of(slug, task)) if any(h == r or h.startswith(r + "/") for h in hit)]
    more = f" and {len(hit) - 1} more" if len(hit) > 1 else ""
    left = " A run that was killed may have left them." if building(slug, task, "killed").exists() else ""
    raise Fatal(f"COLLISION {hit[0]}{more}: already in the output folder of {slug}#{task}, and tt-cache did not create it.{left} Nothing was "
                f"built or changed. If this is old build output, delete it and run again: rm -r -- {shlex.join(roots[:5])}"
                + (" ..." if len(roots) > 5 else ""))


def collisions(slug, task, globs, placed=()):
    """in-place, after clean_previous and placement: files already at the declared output paths that tt-cache did not create (the
    ledger lists neither this task nor another one, and no producer `placed` them) - a native build would overwrite them.  Internal relative
    links (build products, never followed) are not counted."""
    roots = out_roots(globs)
    root = open_root()
    try:
        with Ledger() as led:
            theirs = led.foreign(f"{slug}#{task}")
        try:
            hits = matching_files(root, globs)
        except Refused:
            return []
        res = set()
        for rel, st in (x for v in hits.values() for x in v):
            if rel in theirs or rel in placed:
                continue
            if stat.S_ISLNK(st.st_mode):
                parts = rel.split("/")
                try:
                    pfd = open_chain(root, parts[:-1])
                    try:
                        if internal_target(os.readlink(parts[-1], dir_fd=pfd), rel, roots):
                            continue
                    finally:
                        os.close(pfd)
                except (OSError, Fatal):
                    pass
            res.add(rel)
        return sorted(res)
    finally:
        os.close(root)


def _protect_dir(slug, task):
    return local_fd("state", "protect", f"{slug}.{task}")


def unprotect(slug, task):
    """until 2026-12-25 tt-cache saved a user's files at the output paths, let the build overwrite them and put them back.  A backup that a
    killed run left is put back byte for byte (temp file beside it + rename) and reported; returns those paths."""
    try:
        pfd = _protect_dir(slug, task)
    except (FileNotFoundError, Fatal):
        return []
    bad = []
    root = open_root()
    try:
        try:
            idx = json.loads(read_small(pfd, "index.json"))
        except (Invalid, ValueError):
            idx = {}
        for rel, e in sorted(idx.items()):
            parts = rel.split("/")
            try:
                dfd = open_chain(root, parts[:-1], create=True)
            except (Fatal, OSError):
                bad.append(rel)
                continue
            try:
                st = lstat_at(dfd, parts[-1])
                if st is not None and stat.S_ISREG(st.st_mode) and sha_at(dfd, parts[-1]) == e["sha256"]:
                    continue
                bad.append(rel)
                if st is not None and stat.S_ISDIR(st.st_mode):
                    continue                                     # never replaces a directory: reported only
                tmp = tmp_name(parts[-1])
                with os.fdopen(os.open(e["blob"], os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=pfd), "rb") as f:
                    write_new(dfd, tmp, chunks(f), e["mode"])
                os.rename(tmp, parts[-1], src_dir_fd=dfd, dst_dir_fd=dfd)
            finally:
                os.close(dfd)
    finally:
        os.close(root)
        os.close(pfd)
    sfd = local_fd("state", "protect")
    try:
        wipe_child(sfd, f"{slug}.{task}")
    finally:
        os.close(sfd)
    for rel in bad:
        log(f"COLLISION {rel}: an interrupted build wrote over a file tt-cache did not create: your version is restored")
    return bad


def after_build(slug, task, mode, w, t0, pre, rc, dev=False):
    mark(f"{slug}#{task}: capture outputs")
    if rc == 0:
        return finish(slug, task, mode, w, t0, pre, dev)
    if mode == "inplace" and not dev:
        record_created(slug, task, pre)
    return rc


def finish(slug, task, mode, w, t0, pre=None, dev=False):
    handoff = refused_now(slug, task)        # this run's uncached re-run of a refused capture: a private, run-local handoff only
    foreign = set()
    if mode == "inplace":
        if not dev:
            mark(f"{slug}#{task}: ledger (outputs this build created)")
            record_created(slug, task, pre)
        with Ledger() as led:
            foreign = led.foreign(f"{slug}#{task}")
        mark(f"{slug}#{task}: capture")
    if not handoff and no_handoff(slug, task):
        pkg = gen_fd("pkgs", slug)
        try:
            wipe_sub(pkg, "out", task)                           # no earlier artifact survives either
        finally:
            os.close(pkg)
        log(f"{slug}#{task}: uncached with no artifact consumers: outputs left in place, nothing captured")
        return 0
    try:
        capture(slug, task, ROOT if mode == "inplace" else w, int((time.time_ns() - t0) / 1e6), pre, foreign, handoff)
    except Refused as e:
        if handoff:
            log(f"UNCACHED: {slug}#{task}: built, but no run-local handoff either ({e}): nothing captured, its consumers "
                f"cannot read it in this run")
            return 0
        record_refusal(slug, task, str(e))
        if not uncached_reason(slug, task):
            return 1
        # already uncached in this run (its producer was refused, or local config): there is no later uncached re-run to wait for,
        # so hand it off now, run-locally, exactly as that re-run would (for example, a test project copying appsettings.json)
        try:
            capture(slug, task, ROOT if mode == "inplace" else w, int((time.time_ns() - t0) / 1e6), pre, foreign, True)
        except Refused as e2:
            log(f"UNCACHED: {slug}#{task}: built, but no run-local handoff either ({e2}): nothing captured, its consumers "
                f"cannot read it in this run")
        return 0
    if handoff:
        print(f"UNCACHED: {slug}#{task}: outputs refused earlier in this run: handed to this run's consumers only (private, "
              f"never cached, deleted when the run ends)", file=sys.stderr)
    return 0


# ------------------------------------------------------------------------------------------------ artifacts (validated reads)
class Art:
    """one tool-owned artifact (out/<task>), opened through verified directory fds.  Raises Invalid for anything a cache entry could get wrong."""

    def __init__(self, slug, task):
        self.slug, self.task = slug, task
        self.dfd = self.ffd = None
        self.from_src = {}
        try:
            self.dfd = gen_fd("pkgs", slug, "out", task)
        except (FileNotFoundError, NotADirectoryError):
            raise Invalid(f"{slug}#{task}: artifact missing")
        except Fatal:
            raise Invalid(f"{slug}#{task}: symlink or non-directory in the artifact path")
        try:
            self.ffd = open_chain(self.dfd, ["files"])
        except (FileNotFoundError, Fatal):
            self.ffd = None

    def close(self):
        for n in ("dfd", "ffd"):
            if getattr(self, n) is not None:
                os.close(getattr(self, n))
                setattr(self, n, None)

    def load(self, deep=True):
        slug, task = self.slug, self.task
        try:
            m = json.loads(read_small(self.dfd, "MANIFEST"))
            files = m["files"]
            assert m["v"] == 3 and m["slug"] == slug and m["task"] == task and isinstance(files, dict)
        except (Invalid, ValueError, KeyError, AssertionError, TypeError):
            raise Invalid(f"{slug}#{task}: unreadable MANIFEST")
        handoff = m.get("handoff") is True
        if handoff and not refused_now(slug, task):
            raise Invalid(f"{slug}#{task}: a run-local handoff outside the run that made it")
        if "at" in m and m["at"] != ROOT:
            raise Invalid(f"{slug}#{task}: built in {m['at']}, and {m.get('named')} names that folder: rebuilt here")
        globs, optional = globs_of(slug, task), optional_of(slug, task)
        rxs = [glob_re(g) for g in globs]
        if set(globs) - optional and not files:
            raise Invalid(f"{slug}#{task}: empty manifest but outputs are declared")
        out = {}
        srcs = None
        for rel, e in files.items():
            safe_rel(rel)
            if not any(rx.fullmatch(rel) for rx in rxs):
                raise Invalid(f"{slug}#{task}: {rel} is not a declared output")
            if isinstance(e, dict) and "from" in e:              # secrets = "exclude": the bytes come from the checkout, never the cache
                if srcs is None:
                    srcs = secret_sources(slug, task)
                if e["from"] not in srcs:
                    raise Invalid(f"{slug}#{task}: {rel} comes from {e['from']!r}, which is no secret source of this task "
                                  f"(or is missing from the checkout)")
                if e.get("mode") not in (0o644, 0o755):
                    raise Invalid(f"{slug}#{task}: malformed entry for {rel}")
                self.from_src[rel] = e["from"]
                size, sha = srcs[e["from"]]
                out[rel] = (sha, size, e["mode"])               # the CURRENT source (a changed secret value is not in the key)
                continue
            if secret(rel) and not handoff:
                raise Invalid(f"{slug}#{task}: {rel} matches the secret policy")
            try:
                sha, size, mode = e["sha256"], e["size"], e["mode"]
            except (KeyError, TypeError):
                raise Invalid(f"{slug}#{task}: malformed entry for {rel}")
            if not (isinstance(sha, str) and SHA_RE.fullmatch(sha) and isinstance(size, int) and not isinstance(size, bool)
                    and size >= 0 and mode in (0o644, 0o755)):
                raise Invalid(f"{slug}#{task}: malformed entry for {rel}")
            out[rel] = (sha, size, mode)
        for g, rx in zip(globs, rxs):                           # a partial manifest is as bad as a corrupt one
            if g not in optional and not any(rx.fullmatch(r) for r in out):
                raise Invalid(f"{slug}#{task}: declared output '{g}' is not represented in the manifest (partial artifact)")
        if out and self.ffd is None:
            raise Invalid(f"{slug}#{task}: files directory missing or a symlink")
        for rel, (sha, size, mode) in out.items():
            if rel in self.from_src:
                continue
            with self.open_file(rel) as f:
                if os.fstat(f.fileno()).st_size != size:
                    raise Invalid(f"{slug}#{task}: {rel} has the wrong size")
                if deep:
                    h = hashlib.sha256()
                    for c in chunks(f):
                        h.update(c)
                    if h.hexdigest() != sha:
                        raise Invalid(f"{slug}#{task}: {rel} is corrupt (sha256 mismatch)")
                    f.seek(0)
                    why = None if handoff else leak(rel, f)   # same allowlist rule as at capture
                    if why:
                        raise Invalid(f"{slug}#{task}: {why}")
        return out

    def open_file(self, rel):
        if rel in self.from_src:
            root = open_root()
            try:
                return os.fdopen(open_src(root, self.from_src[rel]), "rb")
            except Refused as e:
                raise Invalid(f"{self.slug}#{self.task}: {rel}: {e}")
            finally:
                os.close(root)
        parts = rel.split("/")
        try:
            parent = open_chain(self.ffd, parts[:-1])
        except (FileNotFoundError, NotADirectoryError, Fatal, TypeError):
            raise Invalid(f"{self.slug}#{self.task}: {rel} missing (or behind a symlink)")
        try:
            fd = os.open(parts[-1] + BLOB, os.O_RDONLY | os.O_NOFOLLOW | os.O_CLOEXEC, dir_fd=parent)
        except OSError:
            raise Invalid(f"{self.slug}#{self.task}: {rel} missing (or a symlink)")
        finally:
            os.close(parent)
        f = os.fdopen(fd, "rb")
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            f.close()
            raise Invalid(f"{self.slug}#{self.task}: {rel} is not a regular file")
        return f

    def prune(self, keep):
        """the dir is tool-owned: whatever a restore left there that the manifest does not list is removed (never followed)"""
        if self.ffd is None:
            return

        def rec(dfd, prefix):
            with os.scandir(dfd) as it:
                entries = list(it)
            for e in entries:
                rel = prefix + e.name
                st = e.stat(follow_symlinks=False)
                if stat.S_ISDIR(st.st_mode):
                    sub = open_dir(dfd, e.name)
                    try:
                        rec(sub, rel + "/")
                    finally:
                        os.close(sub)
                    try:
                        os.rmdir(e.name, dir_fd=dfd)
                    except OSError:
                        pass
                elif not (rel.endswith(BLOB) and rel[:-len(BLOB)] in keep):
                    os.unlink(e.name, dir_fd=dfd)
        rec(self.ffd, "")


def load_artifact(slug, task, deep=True):
    a = Art(slug, task)
    try:
        return a.load(deep)
    finally:
        a.close()


# ------------------------------------------------------------------------------------------------ materialize (opt-in)
def materialize(arts):
    """publish validated artifacts to their real paths WITHOUT ever overwriting a user's file: one that does not exist yet is created
    (exclusive, atomic), a byte-identical one is accepted, one that tt-cache created and nobody changed (Ledger) is replaced, anything
    else is a collision that is reported and left alone."""
    root_fd = open_root()
    res = {"written": [], "same": [], "collisions": []}
    dirs = {}
    try:
        with Ledger() as led:
            for slug, task in arts:
                a = Art(slug, task)
                try:
                    files = a.load()
                    own = tracked(files)
                    for rel, (sha, size, mode) in sorted(files.items()):
                        parts = rel.split("/")
                        name = parts[-1]
                        if rel in own:
                            res["collisions"].append((rel, "git-tracked (owned) file"))
                            continue
                        key = "/".join(parts[:-1])
                        try:
                            if key not in dirs:
                                dirs[key] = open_chain(root_fd, parts[:-1])
                            pfd = dirs[key]
                        except FileNotFoundError:
                            try:
                                pfd = dirs[key] = open_chain(root_fd, parts[:-1], create=True)
                            except (Fatal, OSError) as e:
                                res["collisions"].append((rel, f"cannot create its directory ({e})"))
                                continue
                        except (Fatal, NotADirectoryError) as e:
                            res["collisions"].append((rel, f"symlink or non-directory in the path ({e})"))
                            continue
                        st = lstat_at(pfd, name)
                        if st is not None:
                            if stat.S_ISREG(st.st_mode) and st.st_size == size and sha_at(pfd, name) == sha:
                                res["same"].append((rel, ""))
                                continue
                            if not led.ours(rel, pfd, name):
                                res["collisions"].append((rel, "exists with different content (or is not a plain file)"))
                                continue
                        tmp = tmp_name(name)
                        with a.open_file(rel) as bf:
                            dig = write_new(pfd, tmp, chunks(bf), mode)
                        try:
                            if dig != sha:
                                raise Invalid(f"{slug}#{task}: {rel} changed while materializing (sha256 mismatch)")
                            if st is not None:
                                os.rename(tmp, name, src_dir_fd=pfd, dst_dir_fd=pfd)
                                tmp = None
                                res["written"].append((rel, ""))
                            else:
                                try:
                                    os.link(tmp, name, src_dir_fd=pfd, dst_dir_fd=pfd, follow_symlinks=False)   # fails if it exists: no overwrite
                                    res["written"].append((rel, ""))
                                except FileExistsError:
                                    res["collisions"].append((rel, "appeared while materializing"))
                        finally:
                            if tmp:
                                os.unlink(tmp, dir_fd=pfd)
                        if res["written"] and res["written"][-1][0] == rel:
                            led.record(rel, f"{slug}#{task}", pfd, name, dig)
                finally:
                    a.close()
    finally:
        for d in dirs.values():
            os.close(d)
        os.close(root_fd)
    return res


# ------------------------------------------------------------------------------------------------ run reconcile
def selected(summary):
    """[(slug, task, hit)] of tasks that succeeded in this turbo run (cache hit or exit code 0)"""
    with open(summary) as f:
        run = json.load(f)
    sel = []
    for t in run.get("tasks", []):
        c, ex = t.get("cache") or {}, t.get("execution") or {}
        hit = c.get("status") == "HIT"
        if hit or ex.get("exitCode") == 0:
            pkg, _, task = t["taskId"].partition("#")
            if pkg.startswith("@tt-cache/"):
                sel.append((pkg.removeprefix("@tt-cache/"), task, hit))
    return sel


def dep_order(bad):
    """bad artifacts, prerequisites first (a consumer reads its producers: rebuild those before it)"""
    badset, seen, out = set(bad), set(), []

    def visit(a):
        if a in seen:
            return
        seen.add(a)
        try:
            deps = cfg(a[0]).get("restores", {}).get(a[1], [])
        except Fatal:
            deps = []
        for d in deps:
            visit(tuple(d[:2]))
        if a in badset:
            out.append(a)
    for a in sorted(bad, key=lambda a: (TASK_ORDER.get(a[1], 9), a[0])):
        visit(a)
    return out


def cmd_check(summary, do_materialize):
    arts = sorted(selected(summary), key=lambda a: (TASK_ORDER.get(a[1], 9), a[0]))
    good, bad = [], []
    for s, t, hit in arts:
        try:
            if refused_now(s, t) or (not hit and no_handoff(s, t)):
                continue                                        # nothing was captured
        except Fatal:
            pass
        try:
            a = Art(s, t)
        except Invalid as e:
            log(f"INVALID {s}#{t}: {e}")
            bad.append((s, t))
            continue
        try:
            files = a.load(deep=hit)                            # a restored entry is untrusted; one captured just now was checked
            a.prune(set(files))
            good.append((s, t))
        except Invalid as e:
            log(f"INVALID {s}#{t}: {e}")
            bad.append((s, t))
        finally:
            a.close()
    inv = os.path.join(GEN, LOCAL, "state", "invalid.txt")
    os.makedirs(os.path.dirname(inv), exist_ok=True)
    with open(inv, "w") as f:
        f.write("".join(f"@tt-cache/{s}#{t}\n" for s, t in dep_order(bad)))
    if do_materialize and not bad:
        res = materialize([(s, t) for s, t in good if globs_of(s, t)])
        print(f"tt-stage: materialize: {len(res['written'])} written, {len(res['same'])} already identical, "
              f"{len(res['collisions'])} collision(s)", file=sys.stderr)
        for rel, why in res["collisions"]:
            print(f"tt-stage:   COLLISION {rel}: {why} (left untouched)", file=sys.stderr)
    drop_private_handoff()
    return 3 if bad else 0


def drop_private_handoff():
    """uncached tasks keep their outputs only to hand them to this run's consumers; once the run is over they are deleted"""
    try:
        pk = gen_fd("pkgs")
    except (FileNotFoundError, Fatal):
        return
    try:
        for slug in sorted(os.listdir(pk)):
            if not SLUG_RE.fullmatch(slug):
                continue
            try:
                outd = open_chain(pk, [slug, "out"])
            except (Fatal, FileNotFoundError, NotADirectoryError):
                continue
            try:
                for task in sorted(os.listdir(outd)):
                    try:
                        if SLUG_RE.fullmatch(task) and uncached_reason(slug, task):
                            wipe_child(outd, task)
                    except Fatal:
                        continue
            finally:
                os.close(outd)
    finally:
        os.close(pk)


# ------------------------------------------------------------------------------------------------ checkout-wide lock
def move_local_files():
    """a checkout last used by a tt-cache of before 2026-12-25 has these files directly in .turboturbo/ (see layout.py).  The ledger must
    not be lost: without it tt-cache would take its own outputs for the user's.  Build folders are tied to their path: deleted"""
    def plain(p):
        return p.is_dir() and not p.is_symlink()
    gen, local = Path(GEN), Path(GEN, LOCAL)
    if any(p.is_symlink() for p in (local, local.parent, local / "state")):
        raise Fatal(f"{local} is a symlink: refusing to write through it")
    moves = [(p, local / "state" / p.name) for p in ((gen / "state").iterdir() if plain(gen / "state") else [])
             if p.name not in HASHED and not p.name.startswith("store-")]
    if plain(gen / ".turbo") and plain(gen / ".turbo" / "cache"):
        moves.append((gen / ".turbo" / "cache", local / "turbo-cache"))
    for old, new in moves:
        if not os.path.lexists(new):
            new.parent.mkdir(parents=True, exist_ok=True)
            old.rename(new)
    for old in [gen / "shared", *(gen.glob("pkgs/*/work") if plain(gen / "pkgs") else [])]:
        if plain(old):
            shutil.rmtree(old, ignore_errors=True)


def cmd_hold(argv):
    """the whole `tt-cache run` / `tt-cache gen` / `tt-cache verify` holds ONE lock: flock on the inode of .turboturbo itself (a directory tt-cache never
    deletes), through a descriptor no child inherits, so concurrent runs serialize.  The command runs in its OWN process group;
    SIGINT/SIGTERM to us is forwarded to that whole group, and the lock is released only once every process of the group has exited
    (idle build servers excepted; stragglers are killed after TT_CACHE_PG_WAIT): an interrupted run never leaves a writer behind that the
    next run would race with."""
    if os.environ.get("TT_CACHE_LOCKED") == GEN:
        return subprocess.call(argv)
    os.makedirs(GEN, exist_ok=True)
    fd = os.open(GEN, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        print(f"tt-cache: another tt-cache run holds {GEN}: waiting ...", file=sys.stderr, flush=True)
        fcntl.flock(fd, fcntl.LOCK_EX)
    move_local_files()
    set_killed_aside()
    tty = None
    try:
        if os.isatty(0) and os.tcgetpgrp(0) == os.getpgrp():
            tty = 0
    except OSError:
        pass
    got = []

    def fwd(sig, _frm):
        got.append(sig)
        try:
            os.killpg(p.pid, sig)
        except (ProcessLookupError, PermissionError, NameError):
            pass
    signal.signal(signal.SIGTERM, fwd)
    signal.signal(signal.SIGINT, fwd)
    signal.signal(signal.SIGHUP, fwd)
    subreaper()
    idle = os.path.join(GEN, LOCAL, "state", "idle")
    if os.path.isdir(idle) and not os.path.islink(idle):
        for n in os.listdir(idle):                               # PIDs of an earlier run mean nothing now
            if n.isdigit():
                os.unlink(os.path.join(idle, n))
    p = subprocess.Popen(argv, env=dict(os.environ, TT_CACHE_LOCKED=GEN, TT_CACHE_IDLE_DIR=idle), process_group=0)
    if tty is not None:                                          # the group gets the terminal: Ctrl-C reaches it directly
        signal.signal(signal.SIGTTOU, signal.SIG_IGN)
        try:
            os.tcsetpgrp(tty, p.pid)
        except OSError:
            tty = None
    for sig in list(got):                                        # a signal that arrived before the group existed
        fwd(sig, None)
    try:
        while True:
            try:
                rc = p.wait()
                break
            except InterruptedError:
                continue
        wait_group(p.pid)                                        # every writer of the run has exited before the lock goes
        adopt_interrupted()
    finally:
        if tty is not None:
            try:
                os.tcsetpgrp(tty, os.getpgrp())
            except OSError:
                pass
        os.close(fd)
    return rc


# ------------------------------------------------------------------------------------------------ lockfile guard (in-place restore)
LOCK_GLOB = "*packages.lock.json"


def _lockfiles():
    """packages.lock.json files in the checkout that git sees (tracked + untracked, not ignored), plus every lockfile path NuGet may
    use for a generated dotnet project (manifest `lockPaths`: packages.lock.json and packages.<project>.lock.json), git-ignored or
    not, existing or not (a created one is then found too)"""
    out = set(filter(None, _git(["ls-files", "-z", "-c", "-o", "--exclude-standard", "--", LOCK_GLOB, "*packages.*.lock.json"],
                                120).split("\0")))
    try:
        with open(os.path.join(GEN, "manifest.json")) as f:
            man = json.load(f)
        for pr in man.get("projects", {}).values():
            out.update(safe_rel(x) for x in pr.get("lockPaths", []))
    except (OSError, ValueError, Invalid):
        pass
    return sorted(out)


def cmd_locks(op, work):
    """save: snapshot every lockfile (bytes + mtime) into <work>/locks; check: compare, put back exactly what the restore changed
    (a created lockfile is removed, a changed or deleted one rewritten from the snapshot, mtime kept) and fail if anything changed"""
    snap = os.path.join(work, "locks")
    if op == "save":
        shutil.rmtree(snap, ignore_errors=True)
        os.makedirs(snap, mode=0o700)
        idx = {}
        for i, rel in enumerate(_lockfiles()):
            p = os.path.join(ROOT, rel)
            if os.path.islink(p) or not os.path.isfile(p):
                continue
            st = os.stat(p)
            shutil.copyfile(p, os.path.join(snap, str(i)))
            idx[rel] = [str(i), st.st_mtime_ns, st.st_mode & 0o7777]
        with open(os.path.join(snap, "index.json"), "w") as f:
            json.dump(idx, f)
        return 0
    if op != "check":
        raise ValueError(op)
    with open(os.path.join(snap, "index.json")) as f:
        idx = json.load(f)
    changed = []
    for rel in _lockfiles():
        if rel not in idx:
            p = os.path.join(ROOT, rel)
            if os.path.isfile(p) and not os.path.islink(p):
                os.unlink(p)
                changed.append(f"created {rel} (removed)")
    for rel, (n, mtime, mode) in idx.items():
        p = os.path.join(ROOT, rel)
        with open(os.path.join(snap, n), "rb") as f:
            old = f.read()
        try:
            with open(p, "rb") as f:
                same = f.read() == old
        except FileNotFoundError:
            same = False
        if not same:
            if os.path.islink(p):
                raise Fatal(f"{rel} became a symlink during the restore: not written through")
            with open(p, "wb") as f:
                f.write(old)
            os.chmod(p, mode)
            os.utime(p, ns=(mtime, mtime))
            changed.append(f"changed {rel} (put back)")
    if changed:
        log("the restore created or changed packages.lock.json file(s) in your checkout, now put back as they were: "
            + "; ".join(changed[:5]) + (" ..." if len(changed) > 5 else "") + " - failing the task")
        return 1
    return 0


def main(a):
    try:
        if len(a) >= 2 and a[0] == "--gen":
            init(a[1])
            a = a[2:]
        else:
            print(__doc__, file=sys.stderr)
            return 2
        if a[0] == "hold":
            return cmd_hold(a[2:] if a[1:2] == ["--"] else a[1:])
        if not os.path.isdir(os.path.join(GEN, "pkgs")):
            raise Fatal(f"{GEN} is not a generated turbo root")
        if a[0] == "run":
            return cmd_run(a[1], a[2])
        if a[0] == "cargo-bins":
            return cargo_bins(a[1], a[2])
        if a[0] == "installed":
            return installed(a[1])
        if a[0] == "locks":
            return cmd_locks(a[1], a[2])
        if a[0] == "check" and a[1] == "--run":
            return cmd_check(a[2], "--materialize" in a)
        print(__doc__, file=sys.stderr)
        return 2
    except Fatal as e:
        log(f"FATAL: {e}")
        return 1
    except Invalid as e:
        log(f"INVALID: {e}")
        return 3
    except (IndexError, ValueError):
        print(__doc__, file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

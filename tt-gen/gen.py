#!/usr/bin/env python3
"""tt-cache gen: derive Turborepo config + per-project wrappers from project metadata.

Everything generated lives in ONE directory, `<repo>/.turboturbo/`, which is its own pnpm workspace root
(Turbo needs a package-manager workspace root; the repo's own root is never touched).  Wrappers
(`.turboturbo/pkgs/<slug>/package.json`) run the real project's native commands via `cd ../../../<dir>`;
Turbo hashes the REAL project files through root-relative globs (`$TURBO_ROOT$/../<dir>/**`), which Turbo
(2.11.x, verified) resolves outside its root.  Nothing outside `.turboturbo/` is ever created or modified.

Stdlib only (python >= 3.11).  Usage:  gen.py [--root DIR] [--check] | gen.py [--root DIR] fingerprint | verify | taint | prerun
"""
from __future__ import annotations

import concurrent.futures
import fnmatch
import functools
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import xml.etree.ElementTree as ET
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import docinclude  # noqa: E402
from layout import LOCAL  # noqa: E402

GEN_DIR = ".turboturbo"
TURBO_VERSION = "2.11.13"          # pinned: `$TURBO_ROOT$/../` inputs are relied on
DOTNET_CONFIG = os.environ.get("TT_CACHE_DOTNET_CONFIGURATION", "Release")
SKIP_DIRS = {"node_modules", ".git", "target", "bin", "obj", ".venv", "dist", "__pycache__", GEN_DIR, ".tt-cache",
             ".turbo", ".pytest_cache", ".mypy_cache", ".ruff_cache", "venv"}
# ONE secret policy (tt-gen/policy.json, also compiled into crates/tt-cache-stage) for every input path (negated in Turbo inputs, never hashed)
# and every output path (tt-cache-stage refuses to cache a task whose outputs match, restore refuses such manifest entries).
# Matching is CASE-INSENSITIVE everywhere: on lower-cased basename / directory components here and in tt-cache-stage, and in the
# Turbo input negations through per-letter character classes (Turbo globs themselves are case-sensitive).
POLICY_FILE = Path(__file__).resolve().parent / "policy.json"
POLICY = json.loads(POLICY_FILE.read_text("utf-8"))
SECRET_NAMES, SECRET_DIRS, SECRET_EXTS = POLICY["names"], POLICY["dirs"], POLICY["exts"]
SECRET_ALLOW = POLICY["allow"]
CONTENT_CHECKED, NEVER_INPUT = POLICY.get("content_checked", {}), POLICY.get("never_input", [])
OUTPUT_CONTENT = [re.compile(x) for x in POLICY.get("output_content", [])]
# config-like source files a build typically copies into its outputs verbatim (appsettings.json, *.config, ...): one whose CONTENT
# matches the output policy would be refused at capture on every run, so `tt-cache run` knows it before Turbo starts (preflight)
CONTENT_SCAN_EXTS = (".json", ".yml", ".yaml", ".xml", ".config", ".ini", ".toml", ".properties", ".conf", ".txt", ".settings")
CONTENT_SCAN_MAX = 1 << 20
# the staging code (crates/tt-cache-stage) is in the program
TT = Path(__file__).resolve().parents[1] / "bin" / "tt-cache"
DOCINCLUDE_FILE = Path(__file__).resolve().parent / "docinclude.py"
REDIRECT_PROPS = Path(__file__).resolve().parent / "redirect.props"
LOCK_TARGETS = REDIRECT_PROPS.with_name("no-new-lock.targets")
LAYOUT_FILE = REDIRECT_PROPS.with_name("layout.py")
# build products / caches that live inside a project dir and must never be inputs (per language; rust: see RUST_ROOT_EXCLUDES)
EXCLUDES = {"js": ["node_modules", ".turbo", "coverage"], "rust": [], "dotnet": ["bin", "obj", "node_modules"],
            "py": [".venv", "__pycache__", ".pytest_cache", "*.egg-info", ".mypy_cache", ".ruff_cache", "dist"]}
GLOBAL_ENV = ["TT_CACHE_SALT", "CI_TARGET_PLATFORM"]
# STRICT env mode: a task sees only declared (hashed) variables + the pass-through list below (never hashed: paths,
# caches, credentials of the cache itself).  Build-affecting variables of each language are hashed.
ENV_BY_LANG = {
    "rust": ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTDOCFLAGS", "RUSTC_BOOTSTRAP", "RUSTC_WORKSPACE_WRAPPER",
             "RUSTUP_TOOLCHAIN", "CARGO_INCREMENTAL", "CARGO_BUILD_*", "CARGO_PROFILE_*", "CARGO_TARGET_*", "CARGO_CFG_*",
             "CARGO_ENCODED_*", "CFLAGS", "CXXFLAGS", "CPPFLAGS", "LDFLAGS", "CC", "CXX", "AR", "LD", "CC_*", "CXX_*",
             "PKG_CONFIG*", "SOURCE_DATE_EPOCH", "MACOSX_DEPLOYMENT_TARGET"],
    "dotnet": ["Configuration", "Platform", "TargetFramework*", "RuntimeIdentifier", "SelfContained", "Version*",
               "ContinuousIntegrationBuild", "Deterministic", "MSBUILD*", "DOTNET_*", "!DOTNET_ROOT", "!DOTNET_ROOT_*",
               "!DOTNET_CLI_HOME", "!DOTNET_NOLOGO", "!DOTNET_CLI_TELEMETRY_OPTOUT", "!DOTNET_SKIP_FIRST_TIME_EXPERIENCE",
               "!DOTNET_MULTILEVEL_LOOKUP", "!DOTNET_GENERATE_ASPNET_CERTIFICATE", "!DOTNET_CLI_UI_LANGUAGE",
               "!DOTNET_HOST_PATH", "SOURCE_DATE_EPOCH", "UseSharedCompilation", "UseRazorBuildServer"],
    "python": ["UV_PYTHON", "UV_PYTHON_PREFERENCE", "UV_PYTHON_DOWNLOADS", "UV_COMPILE_BYTECODE", "UV_NO_BINARY*",
               "UV_NO_BUILD*", "UV_CONSTRAINT", "UV_OVERRIDE", "UV_BUILD_CONSTRAINT", "PYTHONHASHSEED", "PYTHONOPTIMIZE",
               "PYTHONPATH", "SOURCE_DATE_EPOCH", "SETUPTOOLS_*", "HATCH_*", "CFLAGS", "CXXFLAGS", "LDFLAGS", "CC", "CXX"],
    "js": ["NODE_ENV", "NODE_OPTIONS", "NODE_PATH", "BABEL_ENV", "PNPM_NODE_LINKER", "npm_config_node_linker", "TSC_*",
           "ESBUILD_*", "VITE_*", "VITEST_*", "SOURCE_DATE_EPOCH"],
}
PASS_THROUGH = ["HOME", "USER", "LOGNAME", "TMPDIR", "TMP", "TEMP", "LANG", "LANGUAGE", "LC_*", "TERM", "NO_COLOR",
                "FORCE_COLOR", "XDG_*", "CI", "CARGO_HOME", "RUSTUP_HOME", "RUSTC_WRAPPER", "SCCACHE_*", "DOTNET_ROOT",
                "DOTNET_ROOT_*", "DOTNET_CLI_HOME", "DOTNET_NOLOGO", "DOTNET_CLI_TELEMETRY_OPTOUT",
                "DOTNET_SKIP_FIRST_TIME_EXPERIENCE", "DOTNET_MULTILEVEL_LOOKUP", "DOTNET_GENERATE_ASPNET_CERTIFICATE",
                "DOTNET_CLI_UI_LANGUAGE", "NUGET_*", "UV_CACHE_DIR", "UV_PYTHON_INSTALL_DIR", "UV_LINK_MODE",
                "UV_NO_PROGRESS", "UV_INDEX*", "UV_DEFAULT_INDEX", "UV_EXTRA_INDEX_URL", "PNPM_HOME", "npm_config_store_dir",
                "npm_config_cache", "npm_config_registry", "COREPACK_*", "SSL_CERT_FILE", "SSL_CERT_DIR", "HTTP_PROXY",
                "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy", "LD_LIBRARY_PATH", "TT_CACHE_*",
                # where a .NET Android build finds its SDK and JDK; what is installed there is in the dotnet fingerprint (android_sdk)
                "ANDROID_HOME", "ANDROID_SDK_ROOT", "AndroidSdkDirectory", "JAVA_HOME"]


def sh(cmd, cwd=None, timeout=120, env=None):
    try:
        r = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout, env=env)
    except (OSError, subprocess.TimeoutExpired):
        return None
    return r.stdout if r.returncode == 0 else None


def toml(path: Path):
    try:
        return tomllib.loads(path.read_text("utf-8"))
    except (OSError, tomllib.TOMLDecodeError):
        return None


def jsonc(path: Path):
    try:
        t = path.read_text("utf-8")
    except OSError:
        return None
    t = re.sub(r'("(?:\\.|[^"\\\n])*")|//[^\n]*|/\*.*?\*/', lambda m: m.group(1) or "", t, flags=re.S)   # strings are kept
    t = re.sub(r",(\s*[}\]])", r"\1", t)
    try:
        return json.loads(t)
    except ValueError:
        return {}




# ------------------------------------------------------------------------------------------------ helpers
def glob_re(g: str):
    """same glob dialect as tt-cache-stage: `**/` any dirs, `**` rest, `*` and `?` within one component"""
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


def glob_prefix(g: str) -> str:
    parts, lit = g.split("/"), []
    for p in parts:
        if any(c in p for c in "*?"):
            break
        lit.append(p)
    return "/".join(lit)


def glob_matcher(globs: list[str]):
    """rel -> does any glob match it.  Globs are bucketed by their literal directory prefix, so a path is tried only against the
    globs of its own ancestors (a solution's 460 output globs x 50k ignored files took 4 s one by one)"""
    by: dict[str, list] = {}
    for g in globs:
        by.setdefault(glob_prefix(g), []).append(glob_re(g))

    def match(rel: str) -> bool:
        parts = rel.split("/")
        for k in range(len(parts) + 1):
            for rx in by.get("/".join(parts[:k]), ()):
                if rx.fullmatch(rel):
                    return True
        return False
    return match


def is_secret(rel: str) -> bool:
    """name policy (case-insensitive): secret dirs, exact names, secret extensions"""
    parts = [p.lower() for p in rel.split("/")]
    if any(p in SECRET_DIRS for p in parts[:-1]):
        return True
    base = parts[-1]
    if base in SECRET_ALLOW:
        return False
    return any(fnmatch.fnmatchcase(base, pat) for pat in SECRET_NAMES) or any(base.endswith(e) for e in SECRET_EXTS)


def is_secret_file(rel: str, path: Path | None = None) -> bool:
    """name policy + content-checked names: a `.npmrc` is a secret only when it carries an auth token"""
    if is_secret(rel):
        return True
    rx = CONTENT_CHECKED.get(rel.rsplit("/", 1)[-1].lower())
    if rx and path is not None:
        try:
            return bool(re.search(rx, path.read_bytes()[:1 << 20].decode("utf-8", "replace")))
        except OSError:
            return True
    return False


def rjoin(*parts: str) -> str:
    """repo-relative join that never yields a leading './' (the root project's dir is '.'): ('.', './dist') -> 'dist'"""
    j = os.path.normpath("/".join(x for x in parts if x not in ("", ".")))
    return "" if j == "." else j.replace(os.sep, "/")


def sha256_bytes(path: Path) -> str:
    try:
        return hashlib.sha256(path.read_bytes()).hexdigest()
    except OSError:
        return "absent"


def sha256_text(s: str) -> str:
    return hashlib.sha256(s.encode("utf-8", "replace")).hexdigest()


def sha256_file(p: Path) -> str:
    h = hashlib.sha256()
    with open(p, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


class Ctx:
    def __init__(self, root: Path):
        self.root = root.resolve()
        self.warnings: list[str] = []
        self.errors: list[str] = []
        self.report: list[str] = []      # "not derivable from metadata" evidence
        self.suggest: list[str] = []     # heuristic findings: printed, never wired
        self.tracked: set[str] | None = None
        self.public_env: list[str] = []        # tracked .env files that [[public_env]] makes ordinary inputs
        self.secret_files: list[str] = []      # every file a secrets = "exclude" override takes out of the cache
        self.extra_files: dict[str, str] = {}   # generated files beyond the wrappers (a solution filter)
        self._cfg: dict | None = None

    def rel(self, p) -> str | None:
        try:
            return os.path.relpath(Path(p).resolve(), self.root).replace(os.sep, "/")
        except ValueError:
            return None

    def inside(self, p) -> bool:
        r = self.rel(p)
        return r is not None and not r.startswith("..")

    def walk(self, names: set[str] | None = None, suffixes: tuple[str, ...] = ()):
        for dp, dns, fns in os.walk(self.root):
            dns[:] = sorted(d for d in dns if d not in SKIP_DIRS and not d.startswith("."))
            for f in sorted(fns):
                if (names and f in names) or (suffixes and f.endswith(suffixes)):
                    yield Path(dp) / f

    def is_tracked(self, rel: str) -> bool:
        if self.tracked is None:
            # `git ls-files` run in the root prints paths relative to THAT directory: exactly the namespace of `rel`.  Nothing
            # is stripped (removing the --show-prefix a second time turned `app/dist/x` of a nested root `app/` into `dist/x`).
            out = sh(["git", "ls-files", "-z", "--", "."], cwd=self.root)
            self.tracked = {f for f in (out or "").split("\0") if f}
        return rel in self.tracked

    def tracked_under(self, prefix: str) -> list[str]:
        self.is_tracked("")
        return sorted(t for t in self.tracked or () if t == prefix or t.startswith(prefix.rstrip("/") + "/"))

    def up_find(self, start: Path, names: list[str], fold: bool = False) -> list[Path]:
        """files called any of `names` in start and every parent up to the repo root (fold: case-insensitive names)"""
        out, d = [], start.resolve()
        want = {n.lower() for n in names}
        while True:
            if fold:
                try:
                    out += sorted(x for x in d.iterdir() if x.name.lower() in want and x.is_file())
                except OSError:
                    pass
            else:
                for n in names:
                    if (d / n).is_file():
                        out.append(d / n)
            if d == self.root or self.root not in d.parents:
                break
            d = d.parent
        return out


class Project:
    def __init__(self, lang, name, dir_, slug_hint=None, ident=None):
        self.lang, self.name, self.dir = lang, name, dir_          # dir: repo-relative posix
        self.ident = ident or dir_                                 # dotnet: the project FILE (several may share a dir)
        self.slug = re.sub(r"[^a-z0-9._-]+", "-", f"{lang}-{slug_hint or name}".lower()).strip("-")
        self.pkg = f"@tt-cache/{self.slug}"
        self.deps: set[str] = set()          # project keys (lang:ident) it depends on (native metadata)
        self.tasks: dict[str, dict] = {}     # task -> see task()
        self.task_links: dict[str, list[tuple[str, str]]] = {}   # consumer task -> [(producer key, producer task)]
        self.shared_inputs: list[str] = []   # repo-relative files/globs outside the project dir
        self.excludes: list[str] = list(EXCLUDES[lang]) + [".tt-cache"]
        self.meta: dict = {}

    @property
    def key(self):
        return f"{self.lang}:{self.ident}"


def ref(rel: str) -> str:
    return f"$TURBO_ROOT$/../{rel}".rstrip("/") if rel not in ("", ".") else "$TURBO_ROOT$/.."


def ci(pat: str) -> str:
    """case-insensitive Turbo glob: every letter becomes a [xX] class (`.env.*` -> `.[eE][nN][vV].*`)"""
    return "".join(f"[{c.lower()}{c.upper()}]" if c.isalpha() else c for c in pat)


def all_but(prefix: str, words: list[str]) -> list[str]:
    """globs matching every name that starts with `prefix` except exactly prefix+word (Turbo has no negated alternatives)"""
    out, nodes = [], {""} | {w[:i] for w in words for i in range(1, len(w) + 1)}
    for n in sorted(nodes):
        nxt = sorted({w[len(n)] for w in words if w.startswith(n) and len(w) > len(n)})
        cls = "".join(c + c.upper() if c.isalpha() else c for c in nxt)
        head = ci(prefix + n)
        out.append(f"{head}[!{cls}]*" if nxt else f"{head}?*")
        if n and n not in words:
            out.append(head)
    return out


def name_globs() -> list[str]:
    """the secret NAME patterns as Turbo globs; the allowed templates (.env.example ...) stay ordinary inputs"""
    out = []
    for g in SECRET_NAMES:
        head = g[:-1]
        words = [a[len(head):] for a in SECRET_ALLOW if g.endswith("*") and a.startswith(head)]
        out += ["{" + ",".join(all_but(head, words)) + "}"] if words else [ci(g)]      # one alternation: one glob to match
    return out


def secret_negations(base: str) -> list[str]:
    """Turbo input negations of the policy (every letter a [xX] class: Turbo globs are case-sensitive) + files never hashed raw"""
    return ([f"!{base}/**/{g}" for g in name_globs()] + [f"!{base}/**/*{ci(e)}" for e in SECRET_EXTS]
            + [f"!{base}/**/{ci(n)}" for n in NEVER_INPUT] + [f"!{base}/**/{ci(d)}/**" for d in SECRET_DIRS])


ROOT_SCRATCH = [f"{GEN_DIR}/.dncache/**", ".git/**", "**/.turbo/**", "**/node_modules/**", f"{GEN_DIR}/pkgs/*/out/**", f"{GEN_DIR}/*", f"{GEN_DIR}/state/*"]


NPM_PLACEHOLDER = re.compile(r'^\s*echo\s+["\']?Error: no test specified["\']?\s*&&\s*exit\s+1\s*$')  # `npm init` stub: not a task


def tree_inputs(base_rel: str, excludes: list[str], outputs: list[str], root_excludes: tuple = ()) -> list[str]:
    """a directory tree as Turbo inputs: build products excluded (`excludes` at any depth, `root_excludes` only directly under the
    tree's root), the SAME secret policy applied, own outputs excluded"""
    base = ref(base_rel)
    inp = ([f"{base}/**"] + [f"!{base}/**/{e}/**" for e in excludes] + [f"!{base}/{e}/**" for e in root_excludes]
           + secret_negations(base))
    if base_rel in ("", "."):                    # the repo root as a project: tt-cache's own scratch/state and git's files are not sources
        inp += [f"!{ref(x)}" for x in ROOT_SCRATCH]
    inp += [f"!{ref(o)}" for o in outputs]
    return inp


# a solution task covers every project tree it builds.  Turbo compiles ALL negations of a task into one glob program, which has a
# size limit ("bad pattern exclusion: failed to compile glob: oversized program", ~1,400 negations, i.e. ~55 projects with a
# per-tree policy).  So a solution task gets: at most SOLUTION_MAX_ROOTS trees (nested trees folded into their parent; past the cap
# the deepest trees are replaced by their parents, which only ADDS files to the key: an extra miss, never a missed input), the
# build-product excludes per tree, and the secret policy ONCE for the whole repo (the same files are never hashed anywhere).
SOLUTION_MAX_ROOTS = 64


def bounded_roots(dirs: list[str], cap: int = SOLUTION_MAX_ROOTS) -> list[str]:
    """the fewest trees covering `dirs` (a nested dir is dropped), coarsened to their parents until at most `cap` remain"""
    def parent(d):
        return d.rsplit("/", 1)[0] if "/" in d else "."

    def minimal(ds):
        ds = sorted(set("." if d in ("", ".") else d.strip("/") for d in ds))
        if "." in ds:
            return ["."]
        keep = set(ds)
        return [d for d in ds if not any("/".join(d.split("/")[:i]) in keep for i in range(1, d.count("/") + 1))]

    roots = minimal(dirs)
    while len(roots) > cap:
        deepest = max(r.count("/") for r in roots)
        roots = minimal([parent(r) if r.count("/") == deepest else r for r in roots])
    return roots


def solution_inputs(dirs: list[str], excludes: list[str], outputs: list[str]) -> list[str]:
    """a solution build's own trees as Turbo inputs, bounded in size regardless of the project count (see SOLUTION_MAX_ROOTS)"""
    roots = bounded_roots(dirs)
    inp = []
    for r in roots:
        base = ref(r)
        inp += [f"{base}/**"] + [f"!{base}/**/{e}/**" for e in excludes]
    inp += secret_negations(ref("."))
    if "." in roots:
        inp += [f"!{ref(x)}" for x in ROOT_SCRATCH]
    ex = set(excludes)
    inp += [f"!{ref(o)}" for o in outputs if not ex & set(o.split("/")[:-1])]    # products under bin/ obj/ are excluded already
    return inp


def dir_inputs(p: Project, outputs: list[str], ctx: Ctx) -> list[str]:
    return tree_inputs(p.dir, p.excludes, outputs, rust_root_excludes(p.dir, ctx) if p.lang == "rust" else ())


SHARED_TREE_EXCLUDES = ["node_modules", ".git", "target", "bin", "obj", ".venv", "dist", ".turbo"]
# a Rust path crate (vendored, [patch], path dependency): EVERY tracked file under it can reach the build (include_str!/include_bytes!
# of a tracked `dist/index.html`, build.rs reading `bin/...`), so only cargo's own output dir is left out - and only at the crate
# root: a tracked `src/target/mod.rs` is source
RUST_TREE_EXCLUDES = [".git", ".turbo"]
RUST_ROOT_EXCLUDES = ("target",)


def rust_root_excludes(rel: str, ctx: Ctx) -> tuple:
    """cargo's output dir at a crate's root - unless git tracks files in it: then they are sources (include_str!) like any other"""
    return tuple(d for d in RUST_ROOT_EXCLUDES if not ctx.tracked_under(rjoin(rel, d)))


def shared_ref(rel: str, ctx: Ctx, lang: str = "") -> list[str]:
    """one shared input (file or `dir/**` glob).  Files that match the secret policy are never hashed."""
    if rel.endswith("/**"):
        if lang == "rust":
            return tree_inputs(rel[:-3], RUST_TREE_EXCLUDES, [], rust_root_excludes(rel[:-3], ctx))
        return tree_inputs(rel[:-3], SHARED_TREE_EXCLUDES, [])
    if is_secret(rel):
        ctx.warnings.append(f"shared input {rel} matches the secret policy: NOT hashed (and so not part of any cache key)")
        return []
    return [ref(rel)]


# ------------------------------------------------------------------------------------------- NuGet.config
NUGET_NAMES = ["NuGet.Config", "NuGet.config", "nuget.config", "NUGET.CONFIG"]
_SENSITIVE = re.compile(r"pass|pwd|token|secret|api-?key|user|credential|sas|auth|sig", re.I)
_CRED_TAG = re.compile(r"pass|pwd|token|secret|api-?key|user-?name|credential", re.I)
_CRED_ATTR = re.compile(r"pass|pwd|token|secret|api-?key|user-?(name|id)?$|credential|sig$", re.I)
_CRED_BLOCKS = {"packagesourcecredentials", "packagesourcecredential", "apikeys", "tokencredentials"}
_ENV_TOKEN = re.compile(r"%[^%\s]+%")
_URL_USER = re.compile(r"://[^/@\s]*@")
_URL_SECRET = re.compile(r"([?&;](?:sig|token|access_token|apikey|api_key|key|password|pwd|sv|se|sp|sr|st|spr|skoid|sktid)=)[^&;\s]*", re.I)


def _scrub(v: str) -> str:
    """a text/attribute value minus anything credential-shaped: user:pass@ in URLs, SAS/token query parameters, %ENV% tokens"""
    return _ENV_TOKEN.sub("%ENV%", _URL_SECRET.sub(r"\1", _URL_USER.sub("://", v)))


def _sanitize_tree(parent):
    for ch in list(parent):
        tag = ch.tag.split("}")[-1].lower()
        if tag in _CRED_BLOCKS or _CRED_TAG.search(tag):
            parent.remove(ch)                                  # whole block: values AND the names of the credentials
        elif tag == "add" and _SENSITIVE.search(ch.get("key", "")) and parent.tag.split("}")[-1].lower() != "packagesources":
            parent.remove(ch)
        else:
            _sanitize_tree(ch)
    for k, v in list(parent.attrib.items()):
        parent.set(k, "" if _CRED_ATTR.search(k.split("}")[-1]) else _scrub(v))
    parent.text = parent.tail = None                           # NuGet.config is attribute-based: element text is never configuration


def _decode_loose(data: bytes) -> str:
    if data.startswith((b"\xff\xfe", b"\xfe\xff")):
        return data.decode("utf-16", "replace")
    if data.startswith(b"\xef\xbb\xbf"):
        return data[3:].decode("utf-8", "replace")
    return data.decode("utf-8", "replace")


def sanitized_nuget(path: Path) -> str:
    """NuGet.config minus EVERY credential field: packageSourceCredentials / apikeys / token blocks, Username / Password /
    ClearTextPassword in any case and as element or attribute, `config` entries such as http_proxy.user / http_proxy.password,
    secret-looking add/@key entries, user:pass@ and ?sig= in URLs, %ENV% tokens.  The XML is parsed from BYTES (UTF-8, UTF-16 with a
    BOM, an `encoding=` declaration).  Only this canonical text is ever hashed - a secret-only change gives an identical
    fingerprint - never the raw file."""
    try:
        data = path.read_bytes()
    except OSError:
        return "unreadable"
    try:
        root = ET.fromstring(data)
    except ET.ParseError:
        text = _decode_loose(data)
        return "unparseable:" + sha256_text(re.sub(r"\"[^\"]*\"|'[^']*'|>[^<]+<", "", text))[:16]   # structure only, no values
    _sanitize_tree(root)
    return ET.canonicalize(ET.tostring(root, encoding="unicode"), strip_text=True)


def nuget_fp(root: Path, rels: list[str]) -> str:
    return sha256_text("\n".join(f"{r}\n{sanitized_nuget(root / r)}" for r in sorted(rels)))


# ------------------------------------------------------------------------------------------------ pnpm lock slices
def _unq(s: str) -> str:
    s = s.strip()
    return s[1:-1] if len(s) >= 2 and s[0] == s[-1] and s[0] in "'\"" else s


def parse_pnpm_lock(text: str):
    """-> (head_lines, {section: {key: [raw lines]}}) for importers/packages/snapshots; None if the layout is unexpected"""
    head, secs, cur, key = [], {}, None, None
    for line in text.splitlines():
        if line and not line.startswith((" ", "#")):
            name = line.split(":")[0]
            if name in ("importers", "packages", "snapshots"):
                if name in secs:
                    return None                       # a section twice in one document: not a layout we understand
                cur, key = secs.setdefault(name, {}), None
                continue
            cur, key = None, None
            head.append(line)
            continue
        if cur is None:
            if line.strip():
                head.append(line)
            continue
        if not line.strip():
            continue
        m = re.match(r"^  ('[^']+'|\"[^\"]+\"|[^\s'\":][^\s:]*):(.*)$", line)
        if m and not line.startswith("   "):
            key = _unq(m.group(1))
            if key in cur:
                return None                           # duplicate key: the last one would silently win
            cur[key] = [line]
        elif key is not None:
            cur[key].append(line)
        else:
            return None
    if "importers" not in secs or "snapshots" not in secs and "packages" not in secs:
        return None
    return head, secs


DEP_GROUPS = ("dependencies", "devDependencies", "optionalDependencies", "configDependencies")


def _importer_deps(lines: list[str]):
    """(name, version) of every dependency in an importer block (configDependencies included: their integrity lives in
    packages/snapshots like any other).  ValueError on a shape that is not understood (the caller then keys on the whole lockfile)."""
    out, group, name = [], None, None
    for ln in lines[1:]:
        ind = len(ln) - len(ln.lstrip(" "))
        s = ln.strip()
        if ind == 4 and s.endswith(":"):
            group, name = s[:-1], None
        elif ind == 6 and group in DEP_GROUPS:
            if s.endswith(":"):
                name = _unq(s[:-1])
            elif group == "configDependencies" and ": " in s:          # inline form `name: version`
                n, _, v = s.partition(": ")
                out.append((_unq(n), _unq(v)))
                name = None
            else:
                raise ValueError(f"unexpected importer line {s!r}")
        elif ind == 8 and name and s.startswith("version:"):
            out.append((name, _unq(s[len("version:"):])))
        elif ind == 8 and group == "configDependencies" and not s.startswith(("specifier:", "#")):
            raise ValueError(f"unexpected configDependencies line {s!r}")
        elif ind > 8 and group == "configDependencies":
            raise ValueError(f"unexpected configDependencies line {s!r}")
    return out


def _snapshot_deps(lines: list[str]):
    out, grp = [], False
    for ln in lines[1:]:
        ind = len(ln) - len(ln.lstrip(" "))
        s = ln.strip()
        if ind == 4:
            grp = s in ("dependencies:", "optionalDependencies:")
        elif ind == 6 and grp and ":" in s:
            n, _, v = s.partition(": ")
            out.append((_unq(n), _unq(v)))
    return out


def _dep_key(name: str, ver: str) -> str:
    return ver if ("@" in ver and not ver[0].isdigit()) else f"{name}@{ver}"


def _slice_doc(text: str, importer_dirs: list[str]):
    """slice of ONE yaml document -> (text, importers kept) or None when the layout is not understood or the traversal is
    incomplete (a link/snapshot/package it needs is not in this document)"""
    parsed = parse_pnpm_lock(text)
    if not parsed:
        return None
    head, secs = parsed
    imps = secs["importers"]
    snaps, pkgs = secs.get("snapshots", {}), secs.get("packages", {})
    if not snaps:
        return None                                   # pre-v9 layout (deps live in `packages`): not sliced, whole file
    want, todo, seen, keys = [], [d for d in importer_dirs if d in imps] + (["."] if "." in imps else []), set(), []
    while todo:
        d = todo.pop()
        if d in seen:
            continue
        seen.add(d)
        want.append(d)
        try:
            deps = _importer_deps(imps[d])
        except ValueError:
            return None
        for name, ver in deps:
            if ver.startswith("link:"):
                tgt = os.path.normpath(os.path.join(d, ver[5:])).replace(os.sep, "/")
                if tgt not in imps:
                    return None                       # linked outside this document: traversal incomplete
                todo.append(tgt)
            elif ver.startswith(("file:", "workspace:", "catalog:")):
                return None
            else:
                keys.append(_dep_key(name, ver))
    reach, todo = set(), keys
    while todo:
        k = todo.pop()
        if k in reach:
            continue
        if k not in snaps and "+" in k:
            k = k.split("+")[0] if k.split("+")[0] in snaps else k   # configDependencies: `version: 1.0.0+sha512-...`
        if k not in snaps or k.split("(")[0] not in pkgs:
            return None                               # dangling reference: do not guess, key on the whole lockfile
        reach.add(k)
        for name, ver in _snapshot_deps(snaps[k]):
            if ver.startswith(("link:", "file:")):
                return None
            todo.append(_dep_key(name, ver))
    out = ["# tt-cache lock slice v2"] + head + ["importers:"]
    for d in sorted(want):
        out += imps[d]
    out.append("packages:")
    for k in sorted(reach):
        out += pkgs[k.split("(")[0]]
    out.append("snapshots:")
    for k in sorted(reach):
        out += snaps[k]
    return "\n".join(out) + "\n", set(want)


_SEP = re.compile(r"^---(?:\s*|\s+#.*)$")                 # `---` or `--- # comment`: a plain document separator


def split_docs(text: str):
    """YAML documents of the lockfile, or None when anything but a plain separator is seen (a directive, `...`, `--- content`,
    a tab...): the caller then keys on the whole lockfile.  Never silently merges two documents."""
    docs, cur = [], []
    for line in text.splitlines():
        if _SEP.match(line):
            docs.append(cur)
            cur = []
        elif line.startswith(("---", "...", "%")) or "\t" in line[:1]:
            return None
        else:
            cur.append(line)
    docs.append(cur)
    return ["\n".join(d) + "\n" for d in docs if any(x.strip() for x in d)]


def slice_pnpm_lock(text: str, importer_dirs: list[str]) -> str:
    """the part of pnpm-lock.yaml a package can reach: its importer + workspace-linked importers + the root importer
    + transitive snapshots/packages, per YAML DOCUMENT (pnpm 10 may prepend an env document with configDependencies; documents
    are never merged).  Whenever anything is not understood or the traversal is incomplete: the whole lockfile (coarse, honest)."""
    docs = split_docs(text)
    if not docs:
        return text                                   # also: unexpected separators / directives
    parts, found = [], set()
    for d in docs:
        r = _slice_doc(d, importer_dirs)
        if r is None:
            return text
        parts.append(r[0])
        found |= r[1]
    if not set(importer_dirs) <= found:
        return text                                   # a requested importer is in no document
    return "---\n".join(parts) if len(parts) > 1 else parts[0]


# ------------------------------------------------------------------------------------------------- explicit links
def load_links(ctx: Ctx):
    """turboturbo.toml (repo root, OURS - never an owned project file) declares cross-language data dependencies:
        [[link]]
        producer = "py/analytics"            # project dir (dotnet: the project file)
        producer_task = "build"
        command = "uv run --locked analytics-schema"    # run in the producer dir after its own build
        consumer = "apps/web"
        consumer_tasks = ["bundle"]
        artifact = "py/analytics/schema/report.schema.json"   # repo-relative, untracked; staged as output of producer_task"""
    links = load_config(ctx).get("link", [])
    allowed = {"producer", "producer_task", "command", "consumer", "consumer_tasks", "artifact"}
    for i, l in enumerate(links):
        extra = set(l) - allowed
        miss = {"producer", "consumer", "artifact"} - set(l)
        if extra or miss:
            ctx.errors.append(f"turboturbo.toml link #{i + 1}: unknown keys {sorted(extra)} / missing {sorted(miss)}")
    return [l for l in links if not ({"producer", "consumer", "artifact"} - set(l)) and not (set(l) - allowed)]


def find_project(projects, s):
    s = s.strip("/")
    hit = [p for p in projects if p.dir == s or p.meta.get("file") == s or s in p.meta.get("members", [])]
    return hit[0] if len(hit) == 1 else None


def apply_links(ctx: Ctx, projects: list[Project]):
    for l in load_links(ctx):
        prod, cons = find_project(projects, l["producer"]), find_project(projects, l["consumer"])
        if not prod or not cons or prod is cons:
            ctx.errors.append(f"turboturbo.toml: producer {l['producer']!r} / consumer {l['consumer']!r} do not name two "
                              f"distinct, unambiguous projects")
            continue
        ptask = l.get("producer_task", "build")
        if ptask not in prod.tasks:
            ctx.errors.append(f"turboturbo.toml: {prod.slug} has no task {ptask!r}")
            continue
        arts = [l["artifact"]] if isinstance(l["artifact"], str) else list(l["artifact"])
        ctasks = l.get("consumer_tasks") or sorted(cons.tasks)
        bad = [t for t in ctasks if t not in cons.tasks]
        if bad:
            ctx.errors.append(f"turboturbo.toml: {cons.slug} has no task(s) {bad}")
            continue
        for a in arts:
            if os.path.isabs(a) or ".." in a.split("/") or not a.startswith("" if prod.dir == "." else prod.dir + "/"):
                ctx.errors.append(f"turboturbo.toml: artifact {a!r} must be a repo-relative path inside {prod.dir}")
            elif ctx.is_tracked(a) or ctx.tracked_under(a):
                ctx.errors.append(f"turboturbo.toml: artifact {a!r} is git-tracked (owned): it cannot be a task output")
            elif is_secret(a):
                ctx.errors.append(f"turboturbo.toml: artifact {a!r} matches the secret policy")
            else:
                prod.tasks[ptask]["outputs"].append(a)
        if l.get("command"):
            tk = prod.tasks[ptask]            # the declared command writes its artifact in the project: that task runs in place
            tk["steps"] = list(tk.get("inplace") or [tk["native"]]) + [l["command"]]
            tk["native"] += f" && {l['command']}"
            tk.update(mode="inplace", shared=None)
        else:
            ctx.warnings.append(f"link {prod.slug} -> {cons.slug}: no `command`; the artifact must be produced by {ptask} itself")
        for t in ctasks:
            cons.task_links.setdefault(t, []).append((prod.key, ptask))
        ctx.report.append(f"link {cons.slug}[{','.join(ctasks)}] <- {prod.slug}#{ptask}: declared in turboturbo.toml "
                          f"(artifact {', '.join(arts)})")


# ------------------------------------------------------------------------------------------- turboturbo.toml: config
CONFIG_KEYS = {"link", "override", "dotnet", "public_env"}


def load_config(ctx: Ctx) -> dict:
    """turboturbo.toml (repo root, OURS), parsed once: [[link]]s, [[override]]s, [dotnet] (solution mode)"""
    if getattr(ctx, "_cfg", None) is not None:
        return ctx._cfg
    f, cfg = ctx.root / "turboturbo.toml", {}
    if f.is_file():
        t = toml(f)
        if t is None:
            ctx.errors.append("turboturbo.toml: not valid TOML")
        else:
            extra = set(t) - CONFIG_KEYS
            if extra:
                ctx.errors.append(f"turboturbo.toml: unknown top-level key(s) {sorted(extra)} (known: {sorted(CONFIG_KEYS)})")
            cfg = t
    ctx._cfg = cfg
    return cfg


# ------------------------------------------------------------------------------------------- overrides
# [[override]] project = "<dir or project file>", one of:
#   secrets = "exclude"   tracked PURE KEY FILES in the project tree (.pem .key .pfx .p12) are taken out of the cache instead
#                         of making the project uncached: never a Turbo input (path-only in the toolchain fingerprint), never
#                         stored in a cached output (a byte-identical copy in the outputs is recorded as "from source" and
#                         re-copied from the checkout on a hit), redacted in logs.  Any other tracked file holding a secret (JSON
#                         settings, .env ...) makes the project and its consumers uncached: tt-cache does not split secrets from settings.
OVERRIDE_KINDS = {"secrets": "exclude"}
OVERRIDE_RISK = {
    "secrets": "a build that bakes the key into another output (a compiled resource, a bundle) is still refused at capture; a "
               "changed key does not change the cache key (outputs that copy it verbatim are re-copied from the checkout)"}


def load_overrides(ctx: Ctx) -> list[dict]:
    out = []
    for i, o in enumerate(load_config(ctx).get("override", [])):
        where = f"turboturbo.toml override #{i + 1}"
        if not isinstance(o, dict):
            ctx.errors.append(f"{where}: must be a table")
            continue
        if "unlocked" in o:
            ctx.errors.append(f"{where}: unlocked = \"cache\" was removed: a .NET project is cacheable only with a tracked "
                              f"packages.lock.json (add RestorePackagesWithLockFile=true and commit the lockfile)")
            continue
        extra = set(o) - {"project", "reason", *OVERRIDE_KINDS}
        kinds = [k for k in OVERRIDE_KINDS if k in o]
        if extra or "project" not in o or not kinds:
            ctx.errors.append(f"{where}: unknown keys {sorted(extra)} / needs `project` and one of {sorted(OVERRIDE_KINDS)}")
            continue
        bad = [k for k in kinds if o[k] != OVERRIDE_KINDS[k]]
        if bad:
            ctx.errors.append(f"{where}: " + ", ".join(f'{k} must be "{OVERRIDE_KINDS[k]}"' for k in bad))
            continue
        out.append(o)
    return out


def tracked_secret_files(ctx: Ctx, d: str) -> list[str]:
    """git-tracked files in a project tree that the secret policy refuses by name or whose content carries key material.  Tracked
    only: generated files must be the same on every checkout (a developer's local .env never becomes an exclusion)."""
    res = []
    ctx.is_tracked("")
    for rel in (ctx.tracked_under(d) if d not in ("", ".") else sorted(ctx.tracked or ())):
        parts = rel.split("/")
        if any(x in SKIP_DIRS for x in parts[:-1]) or parts[0] == GEN_DIR:
            continue
        if is_secret_file(rel, ctx.root / rel) or has_output_secret(ctx.root / rel):
            res.append(rel)
    return res


def apply_overrides(ctx: Ctx, projects: list[Project]):
    for o in load_overrides(ctx):
        p = find_project(projects, o["project"])
        if p is None:
            known = sorted(x.meta.get("file") or x.dir for x in projects)
            ctx.errors.append(f"turboturbo.toml override: {o['project']!r} names no (unique) project; known: {', '.join(known)}")
            continue
        for kind in (k for k in OVERRIDE_KINDS if k in o):
            found = tracked_secret_files(ctx, p.dir)
            files = [f for f in found if is_key_file(f)]
            other = [f for f in found if f not in files]
            if other:                  # not excluded: the run-time secret check (taint) makes the project and its consumers uncached
                ctx.warnings.append(f"override {p.slug} secrets: {', '.join(other)} hold(s) a secret but is no pure key file "
                                    f"({' '.join(KEY_MATERIAL_EXTS)}): not excluded, the project and its consumers run uncached")
            if not files:
                ctx.warnings.append(f"override {p.slug} secrets: no tracked key file in {p.dir}: nothing to exclude")
            p.meta["secretFiles"] = sorted(set(p.meta.get("secretFiles", [])) | set(files))
            detail = ", ".join(files) or "none found"
            p.meta.setdefault("overrides", []).append({"kind": kind, "value": o[kind], "detail": detail,
                                                       "reason": o.get("reason", ""), "risk": OVERRIDE_RISK[kind]})
            ctx.report.append(f"OVERRIDE: {p.slug} {kind}={o[kind]} ({detail})")


# [[public_env]] file = "<repo-relative .env file>", reason = "...": a tracked .env that holds settings only (pants: a PYTHONPATH for an
# editor) counts as an ordinary input: its content is in the toolchain fingerprint of EVERY project (dotenv lookups walk upwards, so
# tt-cache does not guess who reads it).  Without it the name alone makes every project that may read the file uncached.
ENV_FILE = re.compile(r"\.env(\..+)?", re.I)
CREDENTIAL_NAME = re.compile(r"secret|token|passw|pwd|credential|api_?key|private_?key|access_?key|connection_?string|_auth\b|dsn\b", re.I)
URL_LOGIN = re.compile(r"://[^/\s@]*:[^/\s@]+@")


def env_credential(path: Path) -> str | None:
    """why the file is not safe as a public one: the variable whose name or value looks like a credential; None: nothing found"""
    try:
        text = path.read_bytes().decode("utf-8", "replace")
    except OSError:
        return "cannot be read"
    if any(rx.search(text) for rx in OUTPUT_CONTENT):
        return "holds a private key or token"
    for ln in text.splitlines():
        name, eq, value = ln.strip().lstrip("#").strip().removeprefix("export ").partition("=")
        if eq and value.strip().strip("'\"") and (CREDENTIAL_NAME.search(name) or URL_LOGIN.search(value)):
            return f"{name.strip()[:60]} looks like a credential"        # the name only: never the value
    return None


def load_public_env(ctx: Ctx) -> list[str]:
    res = []
    for i, o in enumerate(load_config(ctx).get("public_env", [])):
        where = f"turboturbo.toml public_env #{i + 1}"
        if not isinstance(o, dict) or set(o) != {"file", "reason"} or not all(isinstance(v, str) and v.strip() for v in o.values()):
            ctx.errors.append(f"{where}: needs exactly `file` and a `reason`")
            continue
        rel = rjoin(o["file"])
        if not ENV_FILE.fullmatch(rel.rsplit("/", 1)[-1]) or any(d.lower() in SECRET_DIRS for d in rel.split("/")[:-1]):
            ctx.errors.append(f"{where}: {o['file']!r} is not a .env file")
        elif not ctx.is_tracked(rel) or (ctx.root / rel).is_symlink():
            ctx.errors.append(f"{where}: {rel} is not a git-tracked regular file: a local .env is never an input")
        elif why := env_credential(ctx.root / rel):
            ctx.errors.append(f"{where}: {rel}: {why}: it stays out of the cache")
        else:
            res.append(rel)
            ctx.report.append(f"PUBLIC ENV: {rel} is an input of every project ({o['reason'].strip()})")
    return sorted(set(res))


def spread_secret_files(ctx: Ctx, projects: list[Project]):
    """an overridden secret file is out of the cache EVERYWHERE: excluded from (and sanitized into the fingerprint of) every project
    whose input roots cover it (own tree, solution trees, shared `dir/**`), and a verbatim copy of it may be a from-source
    entry in the outputs of the project and of everything that builds it (a dotnet build copies a reference's content files)"""
    allf = sorted({f for p in projects for f in p.meta.get("secretFiles", [])})
    if not allf:
        return
    ctx.secret_files = allf
    by_key = {p.key: p for p in projects}
    for p in projects:
        roots = [*(p.meta.get("dirs") or [p.dir]), *[x[:-3] for x in p.shared_inputs if x.endswith("/**")]]
        mine = {f for f in allf if any(r in ("", ".") or f.startswith(r.rstrip("/") + "/") for r in roots)}
        if mine:
            p.meta["secretFiles"] = sorted(set(p.meta.get("secretFiles", [])) | mine)
    for p in projects:
        src = set(p.meta.get("secretFiles", []))
        for q in closure(p, by_key):
            src |= set(q.meta.get("secretFiles", []))
        if src:
            p.meta["secretSources"] = sorted(src)


# ------------------------------------------------------------------------------------------- dotnet: build per solution
# [dotnet] solution = "X.sln"            one `dotnet build X.sln` task (guarded restore, in place: bin/ exactly where a native build
#          test_projects = ["dir", ...]  puts it) for every project the solution builds (its projects + their references); each test
#                                        project gets a `dotnet test --no-build` task on that build.  test_projects: extra test projects
#                                        that pre-restore evaluation cannot recognise (MSTest/xunit.v3 set IsTestProject in package props)
# a cacheable .NET build must not depend on the commit: SourceLink / the SDK stamp the git commit into InformationalVersion
# (`1.0.0+<sha>`) and the pdbs, so a cache hit would hand out assemblies stamped with an OLDER commit (and `tt-cache verify`'s copy, which has
# no commit, would differ).  tt-cache turns the source-control queries off: a visible difference from a native build (no `+sha` suffix,
# no SourceLink json in the pdbs), reported in the run summary.
DOTNET_NO_COMMIT = " -p:EnableSourceControlManagerQueries=false -p:IncludeSourceRevisionInInformationalVersion=false"
# the same flags as a shell default: tt-cache-stage sets the variable (to nothing) only for a developer-mode build on top of a tree that a plain
# `dotnet build` stamped with the current commit, where they would change every AssemblyInfo and recompile everything.  It is unset otherwise
DOTNET_COMMIT_FLAGS = " ${TT_CACHE_DOTNET_COMMIT_FLAGS-" + DOTNET_NO_COMMIT.strip() + "}"
# a solution build starts its own MSBuild processes and stops them with it.  tt-cache-stage sets both variables only for a developer-mode build:
# the MSBuild processes a plain `dotnet build` would use (node reuse and the server as the SDK and the developer's shell have them)
MSBUILD_SERVER = 'export DOTNET_CLI_USE_MSBUILD_SERVER="${TT_CACHE_MSBUILD_SERVER-0}"'
MSBUILD_REUSE = " ${TT_CACHE_MSBUILD_REUSE--nodeReuse:false}"
# processes that live for one build spend much of it in the JIT, and instrumenting code to optimise it later (dynamic PGO) does not pay
# back: OrchardCore with every compile cached builds a fifth faster without it.  It changes no output.  Left alone where the processes stay
# for the developer's next builds (TT_CACHE_MSBUILD_REUSE is set), and where the environment has a value of its own
MSBUILD_JIT = '{ [ -n "${TT_CACHE_MSBUILD_REUSE+set}" ] || export DOTNET_TieredPGO="${DOTNET_TieredPGO-0}"; }'
SLN_PROJ_RE = re.compile(r'^Project\("[^"]*"\)\s*=\s*"[^"]*",\s*"([^"]+\.(?:cs|fs|vb)proj)"(?:\s*,\s*"\{([0-9A-Fa-f-]+)\}")?', re.M)
SLN_ANY_RE = re.compile(r'^Project\("\{([0-9A-Fa-f-]+)\}"\)\s*=\s*"[^"]*",\s*"([^"]+)"', re.M)
SLN_FOLDER = "2150E333-8FDC-42A3-9474-1A3956D46DE8"


# the per-project compile cache of a solution build (tt-gen/dncache.py): `prepare` prints the hook .targets for this SDK (or nothing:
# cache off, reason on stderr; it never fails).  Both hook files go in as ENVIRONMENT properties, the lowest precedence MSBuild has: a
# project's own value wins.  CustomBeforeMicrosoftCommonTargets is imported right after the SDK's CoreCompile, so tt-cache's copy replaces
# only that one and any CoreCompile declared later (Directory.Build.targets, CustomAfterMicrosoftCSharpTargets, a package, the
# project) still wins; AfterMicrosoftNETSdkTargets, the very end, reports the projects that do not use tt-cache's copy.  The lookup itself
# runs inside CoreCompile right before Csc, so whatever any target changes before that is in its key.  Values the CI environment
# already exports stay in effect: <hook>.before.targets imports the first itself (prepare reads it), the second goes after tt-cache's.  With
# no hook both variables are left exactly as they were.  Not part of any key (it never changes what the compiler produces);
# TT_CACHE_OFF=1 (tt-cache verify) turns it off.
# In a local `tt-cache run` the hook also keeps the compiler from writing git-tracked files; with compile_cache = false (`--cache off`) that
# is all it does, and in CI there is no hook then.
COMPILE_CACHE = ['{ DNC=$(python3 -I "${TT_CACHE_HOME:?run through bin/tt-cache}/tt-gen/dncache.py" prepare --gen "$R/' + GEN_DIR
                 + '" --work "$W" --cwd .) || DNC=; }',
                 'if [ -n "$DNC" ]; then export CustomBeforeMicrosoftCommonTargets="${DNC%.targets}.before.targets" '
                 'AfterMicrosoftNETSdkTargets="$DNC${AfterMicrosoftNETSdkTargets:+;$AfterMicrosoftNETSdkTargets}"; fi']


# after the build (also a failed one): this build's new entries are hashed, zipped and written in parallel (dncache.py flush)
COMPILE_CACHE_FLUSH = ('{ [ -z "$DNC" ] || python3 -I "${TT_CACHE_HOME:?run through bin/tt-cache}/tt-gen/dncache.py" flush --gen "$R/' + GEN_DIR
                       + '" --work "$W" || :; }')


def guarded_restore(cmd: str) -> str:
    """an in-place restore may create or rewrite a packages.lock.json in the checkout (a deleted lockfile is recreated).  The
    lockfiles are snapshotted first (tt-cache stage lockfiles save) and, after the restore - also when it FAILED - any change is put back
    exactly (new ones removed, changed ones rewritten with their old bytes and mtime) before the task fails: a failed run leaves
    the consumer's files as they were"""
    s = f'"${{TT_CACHE_HOME:?run through bin/tt-cache}}/bin/tt-cache" stage "$R/{GEN_DIR}" lockfiles'
    return f'{s} save "$W" && {{ {cmd}; rc=$?; {s} check "$W" || exit 1; [ "$rc" = 0 ]; }}'


def _cfg_match(pattern: str, cfg: str, plat: str) -> bool:
    """an .slnx `Solution="Release|*"` filter: `<configuration>|<platform>`, either part `*`; a bare name is the configuration"""
    c, _, pl = pattern.partition("|")
    return (c.strip() in ("*", "") or c.strip().lower() == cfg.lower()) and \
        (pl.strip() in ("*", "") or pl.strip().replace(" ", "").lower() == plat.replace(" ", "").lower())


def slnx_platform(tree) -> str:
    """the solution platform `dotnet build <x.slnx>` uses: the .slnx's <Configurations><Platform Name=.../> list (none: Any CPU),
    which the SDK sorts (ordinal, ignoring case) before MSBuild's default applies: Any CPU, else Mixed Platforms, else the first.
    Measured with SDK 10.0.400: {x64} -> x64, {x86, x64} -> x64, {x86, ARM64} -> ARM64, {x64, Any CPU} -> Any CPU"""
    plats = [p.get("Name", "").strip() for c in tree.iter("Configurations") for p in c.iter("Platform") if p.get("Name", "").strip()]
    if not plats:
        return "Any CPU"
    for want in ("Any CPU", "Mixed Platforms"):
        if any(p.replace(" ", "").lower() == want.replace(" ", "").lower() for p in plats):
            return want
    return sorted(plats, key=str.upper)[0]


def slnx_members(path: Path, cfg: str | None = None) -> list[tuple[str, bool]]:
    """an XML solution (.slnx): every <Project Path=...> and whether it builds in configuration `cfg` on the platform the dotnet CLI
    selects (slnx_platform).  A <Build Project="false" /> child without `Solution` turns it off everywhere; with
    `Solution="Release|*"` only where that filter matches (the last matching <Build> wins, as in the solution's own mapping)"""
    import xml.etree.ElementTree as ET
    cfg = cfg or DOTNET_CONFIG
    try:
        tree = ET.fromstring(path.read_text("utf-8-sig", errors="replace"))
    except ET.ParseError:
        return []
    plat = slnx_platform(tree)
    out = []
    for e in tree.iter("Project"):
        if not e.get("Path"):
            continue
        builds = True
        for b in e.iter("Build"):
            sol = b.get("Solution")
            if sol is None or _cfg_match(sol, cfg, plat):
                builds = (b.get("Project") or "true").lower() != "false"
        out.append((e.get("Path", "").replace("\\", "/"), builds))
    return out


def sln_platform(text: str, cfg: str) -> tuple[str, set[str]]:
    """the solution platform `dotnet build -c <cfg>` uses (MSBuild's default: Any CPU, else Mixed Platforms, else the first one
    listed) and the solution's configuration|platform pairs"""
    m = re.search(r"GlobalSection\(SolutionConfigurationPlatforms\)[^\n]*\n(.*?)EndGlobalSection", text, re.S)
    pairs = [ln.split("=", 1)[0].strip() for ln in (m.group(1).splitlines() if m else []) if "=" in ln]
    plats = [p.split("|", 1)[1] for p in pairs if "|" in p and p.split("|", 1)[0].lower() == cfg.lower()]
    for want in ("Any CPU", "Mixed Platforms"):
        if want in plats:
            return want, set(pairs)
    return (plats[0] if plats else "Any CPU"), set(pairs)


def sln_built(text: str, cfg: str | None = None) -> dict[str, bool] | None:
    """{project GUID (upper): builds?} from the .sln's ProjectConfigurationPlatforms: a project builds in `cfg` only with a
    `{GUID}.<cfg>|<platform>.Build.0` line.  A project with no line at all is not in the mapping (absent: True, MSBuild builds
    it).  None when the solution has no such section (MSBuild builds every project)"""
    cfg = cfg or DOTNET_CONFIG
    if "ProjectConfigurationPlatforms" not in text:
        return None
    plat, _ = sln_platform(text, cfg)
    key = f"{cfg}|{plat}".lower()
    seen: dict[str, bool] = {}
    for g, sc, kind in re.findall(r"^\s*\{([0-9A-Fa-f-]+)\}\.([^.\n]+\|[^.\n]+)\.(ActiveCfg|Build\.0)\s*=", text, re.M):
        g = g.upper()
        seen.setdefault(g, False)
        if kind == "Build.0" and sc.strip().lower() == key:
            seen[g] = True
    return seen


def sln_projects(path: Path, cfg: str | None = None) -> list[str]:
    """the cs/fs/vb projects `dotnet build <solution> -c <cfg>` builds: members the solution's configuration mapping excludes
    (no `.Build.0` for that configuration, `<Build Project="false">`) are left out"""
    if path.suffix == ".slnx":
        return [p for p, builds in slnx_members(path, cfg) if builds and re.search(r"\.(?:cs|fs|vb)proj$", p)]
    text = path.read_text("utf-8-sig", errors="replace")
    built = sln_built(text, cfg)
    return [m.group(1).replace("\\", "/") for m in SLN_PROJ_RE.finditer(text)
            if built is None or built.get((m.group(2) or "").upper(), True)]


def sln_excluded(path: Path, cfg: str | None = None) -> list[str]:
    """cs/fs/vb members the configuration mapping does not build (reported: their outputs are not expected)"""
    if path.suffix == ".slnx":
        return [p for p, builds in slnx_members(path, cfg) if not builds and re.search(r"\.(?:cs|fs|vb)proj$", p)]
    text = path.read_text("utf-8-sig", errors="replace")
    built = sln_built(text, cfg) or {}
    return [m.group(1).replace("\\", "/") for m in SLN_PROJ_RE.finditer(text) if not built.get((m.group(2) or "").upper(), True)]


def sln_unbuildable(path: Path) -> list[str]:
    """solution members the dotnet CLI cannot build (an SSDT .sqlproj needs Visual Studio's MSBuild): not cs/fs/vb proj, no folder"""
    if path.suffix == ".slnx":
        return [p for p, builds in slnx_members(path) if builds and not re.search(r"\.(?:cs|fs|vb)proj$", p)]
    return [m.group(2).replace("\\", "/") for m in SLN_ANY_RE.finditer(path.read_text("utf-8-sig", errors="replace"))
            if m.group(1).upper() != SLN_FOLDER and not re.search(r"\.(?:cs|fs|vb)proj$", m.group(2))]


def apply_solution(ctx: Ctx, projects: list[Project]) -> list[Project]:
    conf = load_config(ctx).get("dotnet")
    if not conf:
        return projects
    extra = set(conf) - {"solution", "test_projects", "compile_cache", "project_cache"}
    if extra or not isinstance(conf.get("solution"), str) or not isinstance(conf.get("compile_cache", True), bool):
        ctx.errors.append(f"turboturbo.toml [dotnet]: unknown keys {sorted(extra)} / `solution` (a .sln/.slnx path) is required")
        return projects
    if not isinstance(conf.get("project_cache", False), bool) or (conf.get("project_cache") and not conf.get("compile_cache", True)):
        ctx.errors.append("turboturbo.toml [dotnet]: project_cache requires a boolean and compile_cache enabled")
        return projects
    sln = conf["solution"].strip("/")
    sp = ctx.root / sln
    if not sp.is_file() or not ctx.inside(sp) or not sln.endswith((".sln", ".slnx")):
        ctx.errors.append(f"turboturbo.toml [dotnet]: solution {sln!r} is not a .sln/.slnx file in the repo")
        return projects
    sdir = ctx.rel(sp.parent)
    by_file = {p.meta.get("file"): p for p in projects if p.lang == "dotnet"}
    by_key = {p.key: p for p in projects}
    members = []
    off = sln_excluded(sp)
    if off:                       # the configuration mapping leaves them out of `dotnet build -c <cfg>`: no outputs expected
        ctx.report.append(f"solution mode: {sln}: {', '.join(ctx.rel(sp.parent / r) for r in off)} not built in configuration "
                          f"{DOTNET_CONFIG} (the solution's configuration mapping): no task and no outputs expected, unless a "
                          f"project that is built references it")
    for r in sln_projects(sp):
        rel = ctx.rel(sp.parent / r)
        if rel not in by_file:
            ctx.errors.append(f"{sln}: project {rel} was not discovered (msbuild evaluation failed?)")
            continue
        members.append(by_file[rel])
    if not members:
        return projects
    absorbed: dict[str, Project] = {}
    todo = list(members)
    while todo:                                   # MSBuild builds every project reference too: those land in this build
        q = todo.pop()
        if q.key in absorbed:
            continue
        absorbed[q.key] = q
        todo += [by_key[k] for k in q.deps if k in by_key and by_key[k].lang == "dotnet"]
    tests = set()
    for t in conf.get("test_projects", []):
        q = find_project(list(absorbed.values()), t)
        if q is None:
            ctx.errors.append(f"turboturbo.toml [dotnet] test_projects: {t!r} names no project built by {sln}")
        else:
            tests.add(q.key)
    if ctx.errors:
        return projects
    S = Project("dotnet", Path(sln).stem, sdir, slug_hint="sln-" + Path(sln).stem, ident=sln)
    absl = sorted(absorbed.values(), key=lambda x: x.dir)
    S.meta = {"file": sln, "solution": True, "pathKeyed": True, "dirs": [q.dir for q in absl], "members": [q.meta["file"] for q in absl],
              "lockPaths": sorted({x for q in absl for x in q.meta.get("lockPaths", [])}),
              "nuget": sorted({n for q in absl for n in q.meta.get("nuget", [])}),
              "secretFiles": sorted({f for q in absl for f in q.meta.get("secretFiles", [])}),
              "overrides": [dict(o, project=q.slug) for q in absl for o in q.meta.get("overrides", [])],
              "intermediates": sorted({d for q in absl for d in q.meta["dninfo"]["obj"]}),
              "ext": {}, "declared": sorted({d for q in absl for d in q.meta.get("declared", [])}),
              "unresolvedInclude": any(q.meta.get("unresolvedInclude") for q in absl),
              "assemblies": dict(sorted(kv for q in absl for kv in q.meta.get("assemblies", {}).items())),
              "sourceSuffixes": sorted({x for q in absl for x in q.meta.get("sourceSuffixes", [])})}
    for q in absl:
        for d, sfx in (q.meta.get("ext") or {}).items():
            S.meta["ext"][d] = sorted(set(S.meta["ext"].get(d, [])) | set(sfx))
    S.shared_inputs = sorted({x for q in absl for x in q.shared_inputs if not any((x + "/").startswith(d + "/") for d in S.meta["dirs"])}
                             | {sln})
    infos = {q.key: q.meta["dninfo"] for q in absl}
    why = next((f"{q.slug}: {infos[q.key]['why']}" for q in absl if infos[q.key]["why"]), None)
    asks = [q.meta["file"] for q in absl if infos[q.key]["lockless"] and infos[q.key]["wants_lock"]]
    if asks:
        ctx.errors.append(f"{sln}: {', '.join(asks)} ask(s) for a lockfile but have none: a solution restore would create it")
        return projects
    outs = sorted({o for q in absl for o in infos[q.key]["outs"]})
    # no PathMap: tests find their sources through [CallerFilePath] (snapshot files next to the test), which a mapped path breaks
    # The outputs embed the checkout path, so it is part of the key
    # (state/fp: "checkout"): a CI agent always checks out to the same path and hits; another machine/path misses, honestly.
    N = ' -nodeReuse:false'
    name = Path(sln).name
    skip = sln_unbuildable(sp)
    if skip:                     # the dotnet CLI fails the whole solution on them: build a generated filter of the rest instead
        rel_gen = os.path.relpath(ctx.root / GEN_DIR, sp.parent).replace(os.sep, "/")
        slnf = f"{GEN_DIR}/{Path(sln).stem}.slnf"
        ctx.extra_files[f"{Path(sln).stem}.slnf"] = jdump({"solution": {
            "path": os.path.relpath(sp, ctx.root / GEN_DIR).replace(os.sep, "/"),
            "projects": [os.path.relpath(ctx.root / q.meta["file"], sp.parent).replace(os.sep, "\\")
                         for q in members]}})
        name = f"{rel_gen}/{Path(sln).stem}.slnf"
        ctx.report.append(f"solution mode: {sln}: {', '.join(skip)} cannot be built by the dotnet CLI: building {slnf} "
                          f"(the solution minus those)")
    # ONE dotnet process restores (locked mode) and builds: a separate `dotnet restore` costs a second MSBuild start-up and
    # evaluation of every project (fx62: ~0.6 s).  The lockfile guard wraps the whole build.
    build = f"dotnet build {name} -c {DOTNET_CONFIG} -p:RestoreLockedMode=true{MSBUILD_REUSE}{DOTNET_COMMIT_FLAGS}"
    steps = [f"{MSBUILD_SERVER} && {MSBUILD_JIT}", guarded_restore(build)]
    if conf.get("compile_cache", True):
        hooks = COMPILE_CACHE.copy()
        if conf.get("project_cache"):
            hooks[0] = hooks[0].replace(" --cwd .", " --cwd . --project-cache on")
            graph = (f"dotnet restore {name} -p:Configuration={DOTNET_CONFIG} -p:RestoreLockedMode=true{MSBUILD_REUSE}{DOTNET_COMMIT_FLAGS} && "
                     f"dotnet msbuild {name} -graph -p:TtProjectGraph=true -p:Configuration={DOTNET_CONFIG}"
                     f"{MSBUILD_REUSE}{DOTNET_COMMIT_FLAGS}")
            build = ('if [ -n "$DNC" ] && grep -q "<ProjectCachePlugin " "$DNC"; then '
                     f"{graph}; else {build}; fi")
            ctx.report.append("solution mode: experimental local MSBuild project cache enabled for clean builds")
        steps[1:] = hooks + [guarded_restore(f"{build}; b=$?; "
                                                     f"{COMPILE_CACHE_FLUSH}; [ \"$b\" = 0 ]")]
        ctx.report.append(f"solution mode: {sln}: per-project compile cache on (C# CoreCompile outputs; "
                          f"[dotnet] compile_cache = false turns it off)")
    else:
        steps[1:1] = [COMPILE_CACHE[0].replace(" --cwd .", " --cwd . --cache off"), COMPILE_CACHE[1]]
    S.tasks["build"] = task(sdir, steps, outs, why, mode="inplace", native=f"dotnet build {name} -c {DOTNET_CONFIG}")
    S.tasks["build"]["inplace"] = list(steps)
    ctx.report.append(f"solution mode: {sln} builds {len(absl)} projects in one task ({S.slug}#build); "
                      f"{len([q for q in absl if infos[q.key]['test'] or q.key in tests])} test project(s) run --no-build on it")
    keep = []
    for q in absl:
        info = infos[q.key]
        if not (info["test"] or q.key in tests):
            continue                                              # built by the solution task, nothing of its own
        L = info["locked"]
        T = Project("dotnet", q.name, q.dir, ident=q.ident)
        T.slug, T.pkg, T.meta = q.slug, q.pkg, dict(q.meta)
        T.shared_inputs, T.excludes = q.shared_inputs, q.excludes
        T.deps = {S.key}
        st = ["export DOTNET_CLI_USE_MSBUILD_SERVER=0", guarded_restore(f"dotnet restore {info['name']}{L}{N}"),
              f"dotnet test {info['name']} --no-build --no-restore -c {DOTNET_CONFIG}{N} --results-directory \"$W/TestResults\""]
        T.tasks["test"] = task(q.dir, st, [], info["why"], mode="inplace",
                               native=f"dotnet test {info['name']} --no-build -c {DOTNET_CONFIG}")
        T.tasks["test"]["inplace"] = list(st)
        T.tasks["test"]["slnRestore"] = [S.slug, "build", list(info["outs"])]   # its own bin/, placed from the solution artifact
        keep.append(T)
    rest = []
    off_files = {ctx.rel(sp.parent / r) for r in off}
    for p in projects:
        if p.key in absorbed:
            continue
        if p.meta.get("file") in off_files and not any(p.key in q.deps for q in projects if q.key not in absorbed):
            continue                       # the solution does not build it in this configuration: neither does `tt-cache run build`
        p.deps = {S.key if k in absorbed else k for k in p.deps}
        rest.append(p)
    return rest + [S] + keep


PATH_RE = re.compile(r"""["'`]((?:\.\.?/)+[A-Za-z0-9_@./-]+)["'`]""")


def suggest_links(ctx: Ctx, projects: list[Project]):
    """HEURISTIC, SUGGESTIONS ONLY: a relative path literal in a root-level build file that resolves into another project.
    Nothing is wired from this; add a [[link]] to turboturbo.toml to make it real."""
    declared = {(q, c.key) for c in projects for ts in c.task_links.values() for q, _ in ts}
    for p in projects:
        pdir = ctx.root / p.dir
        cands = [f for f in pdir.iterdir() if f.is_file() and f.suffix in (".mjs", ".js", ".cjs", ".ts", ".sh", ".py")
                 and ".test." not in f.name and f.stat().st_size < 200_000] if pdir.is_dir() else []
        for f in cands:
            for m in PATH_RE.finditer(f.read_text("utf-8", errors="ignore")):
                r = ctx.rel((f.parent / m.group(1)).resolve())
                if r is None or r.startswith(".."):
                    continue
                for q in projects:
                    if q is p or q.dir == "." or not (r == q.dir or r.startswith(q.dir + "/")):
                        continue
                    if p.dir.startswith(q.dir + "/") or q.dir.startswith(p.dir + "/") or (q.key, p.key) in declared:
                        continue
                    ctx.suggest.append(f"{p.dir} reads {r} ({ctx.rel(f)}): looks like a dependency on {q.dir}; declare it in "
                                       f"turboturbo.toml as [[link]] producer=\"{q.dir}\" consumer=\"{p.dir}\" artifact=\"{r}\" "
                                       f"command=\"...\" (NOT applied)")


def task(cwd, steps, outputs=None, uncached=None, *, mode="redirect", native=None, shared=None):
    """One task of a project.  cwd: repo-relative dir the steps run in (POSIX shell fragments joined with &&).  Two modes:
      redirect  in the real project dir, every product redirected with the tool's own option into $W (tool-owned) or the shared
                build dir $S (one per cargo workspace / dotnet configuration, used one task at a time)
      inplace   the native command in the real project dir, writing its declared outputs there (js, declared link commands, a
                dotnet project whose output cannot be redirected): tt-cache-stage guards the output roots first
    native: the plain native command (documentation, `bench.py --native`)."""
    return {"cwd": cwd, "steps": list(steps), "outputs": list(outputs or []), "uncached": uncached, "mode": mode,
            "native": native or " && ".join(steps), "shared": shared, "restores": []}


# ----------------------------------------------------------------------------------------------- rust
def cargo_cmd(sub: str, name: str, flag: str) -> str:
    """cargo with the sccache wrapper; if the wrapper is the reason it failed (server gone), retry once without it;
    otherwise cargo's own exit code is the step's"""
    base = f"cargo {sub} -p {name}{flag}"
    return (f"{base} || {{ rc=$?; [ \"${{RUSTC_WRAPPER:-}}\" = sccache ] && ! timeout 5 sccache --show-stats >/dev/null 2>&1 || exit $rc; "
            f"echo 'tt-cache: sccache unavailable, retrying without it' >&2; env -u RUSTC_WRAPPER {base}; }}")


def shared_steps(body: str, copy_out: list[str]) -> list[str]:
    """steps that build in the shared dir $S (tt-cache-stage holds its lock and waits for the build's processes) and copy the products into
    the task's own tool-owned dir $W"""
    return [body, *copy_out]


def _cargo_dep_tables(t: dict) -> list[dict]:
    """every dependency table of a Cargo manifest: [dependencies], [dev-/build-dependencies], [target.<cfg>.*dependencies]"""
    tabs = [t.get(k) for k in ("dependencies", "dev-dependencies", "build-dependencies", "dev_dependencies", "build_dependencies")]
    for tv in (t.get("target") or {}).values():
        if isinstance(tv, dict):
            tabs += [tv.get(k) for k in ("dependencies", "dev-dependencies", "build-dependencies")]
    return [x for x in tabs if isinstance(x, dict)]


def cargo_path_crates(ctx: Ctx, wsroot: Path, members: set[Path]) -> tuple[list[str], str | None]:
    """crates a workspace builds from LOCAL PATHS that are not its members: [patch.*] / [replace] entries of the workspace manifest
    and path dependencies of the members, transitively through those crates' own manifests.  Their sources are inputs of every
    member's key (repo-relative `dir/**`).  (inputs, uncached reason): a path outside the repo, an unreadable manifest or a `paths` /
    `patch` override in .cargo/config cannot be keyed honestly - the workspace is then uncached, with that reason."""
    found: dict[Path, None] = {}
    todo: list[tuple[Path, Path]] = []                       # (crate dir, manifest that names it)
    ws = toml(wsroot / "Cargo.toml") or {}
    for reg in (ws.get("patch") or {}).values():
        for spec in (reg or {}).values():
            if isinstance(spec, dict) and spec.get("path"):
                todo.append(((wsroot / spec["path"]).resolve(), wsroot / "Cargo.toml"))
    for spec in (ws.get("replace") or {}).values():
        if isinstance(spec, dict) and spec.get("path"):
            todo.append(((wsroot / spec["path"]).resolve(), wsroot / "Cargo.toml"))
    wsdeps = ((ws.get("workspace") or {}).get("dependencies") or {})
    for spec in wsdeps.values():
        if isinstance(spec, dict) and spec.get("path"):
            todo.append(((wsroot / spec["path"]).resolve(), wsroot / "Cargo.toml"))
    for m in members:
        for tab in _cargo_dep_tables(toml(m / "Cargo.toml") or {}):
            for spec in tab.values():
                if isinstance(spec, dict) and spec.get("path"):
                    todo.append(((m / spec["path"]).resolve(), m / "Cargo.toml"))
    for up in ctx.up_find(wsroot, [".cargo/config.toml", ".cargo/config"]):
        c = toml(up) or {}
        if c.get("paths") or c.get("patch"):
            return [], f"{ctx.rel(up)} overrides crates by path (`paths`/`patch`): tt-cache does not key those sources"
    while todo:
        d, by = todo.pop()
        if d in members and by.parent in found:
            # that member can switch features on in this build (or be compiled into it) without being in the key
            return [], (f"path crate {ctx.rel(by.parent)}, not a workspace member, depends on the member {ctx.rel(d)}: "
                        "tt-cache does not key such a loop")
        if d in members or d in found:
            continue
        rel = ctx.rel(d)
        if not rel or rel.startswith(".."):
            return [], f"path crate {d} (named in {ctx.rel(by)}) lies outside the repository: its sources cannot be keyed"
        t = toml(d / "Cargo.toml")
        if t is None:
            return [], f"path crate {rel} (named in {ctx.rel(by)}) has no readable Cargo.toml"
        found[d] = None
        for tab in _cargo_dep_tables(t):
            for spec in tab.values():
                if isinstance(spec, dict) and spec.get("path"):
                    todo.append(((d / spec["path"]).resolve(), d / "Cargo.toml"))
    return sorted(f"{ctx.rel(d)}/**" for d in found), None


def cargo_config_target(ctx: Ctx, pdir: Path) -> str | None:
    """the .cargo/config file that sets `build.target`: cargo then writes to target/<triple>/debug, not to the outputs tt-cache declares"""
    for up in ctx.up_find(pdir, [".cargo/config.toml", ".cargo/config"]):
        if ((toml(up) or {}).get("build") or {}).get("target"):
            return ctx.rel(up)
    return None


def cargo_resolver(wsroot: Path, md: dict) -> str:
    """the workspace's feature resolver: `resolver`, else by the root package's edition; a virtual workspace defaults to "1\""""
    t = toml(wsroot / "Cargo.toml") or {}
    root = next((pk for pk in md["packages"] if Path(pk["manifest_path"]).parent == wsroot), {})
    r = (t.get("workspace") or {}).get("resolver") or (t.get("package") or {}).get("resolver")
    return str(r or {"2021": "2", "2024": "3"}.get(root.get("edition"), "1"))


def discover_rust(ctx: Ctx) -> list[Project]:
    if not shutil.which("cargo"):
        return []
    manifests = list(ctx.walk(names={"Cargo.toml"}))
    ws_roots = []
    for m in manifests:
        t = toml(m) or {}
        if "workspace" in t:
            ws_roots.append(m.parent)
    standalone = []
    for m in manifests:
        if any(r == m.parent or r in m.parent.parents for r in ws_roots):
            continue
        standalone.append(m.parent)
    projects: dict[str, Project] = {}
    by_dir: dict[str, Project] = {}
    pending = []
    for root in ws_roots + standalone:
        out = sh(["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=root)
        if not out:
            ctx.warnings.append(f"cargo metadata failed in {ctx.rel(root)}")
            continue
        md = json.loads(out)
        wsroot = Path(md["workspace_root"])
        members = set(md["workspace_members"])
        member_dirs = {Path(pk["manifest_path"]).parent.resolve() for pk in md["packages"] if pk["id"] in members}
        resolver = cargo_resolver(wsroot, md)
        path_inputs, path_why = cargo_path_crates(ctx, wsroot.resolve(), member_dirs)
        for pk in md["packages"]:
            if pk["id"] not in members:
                continue
            pdir = Path(pk["manifest_path"]).parent
            p = Project("rust", pk["name"], ctx.rel(pdir))
            bins = [t["name"] for t in pk["targets"] if "bin" in t["kind"]]
            # a bin with required-features is built only when the resolved features enable it (`default`, `helper/extra`, ...): not
            # predicted here - the build takes the list from cargo itself (tt-cache stage programs), such an output may be absent
            gated = [t["name"] for t in pk["targets"] if "bin" in t["kind"] and t.get("required-features")]
            wsrel = ctx.rel(wsroot)
            # the build's target dir is ALWAYS $W/<ws>/target (CARGO_TARGET_DIR beats .cargo/config and the caller's environment);
            # cacheable outputs: final binaries only (compiles are cached by sccache, see tt-cache/README.md)
            tgt = rjoin(wsrel, "target")
            outs = [rjoin(tgt, "debug", b) for b in bins]
            p.meta = {"wsroot": wsrel, "package": pk["name"], "bins": bins, "gated": gated, "resolver": resolver, "target_dir": tgt}
            shared = []
            for f in ("Cargo.toml", "Cargo.lock", "rust-toolchain", "rust-toolchain.toml"):
                if (wsroot / f).is_file():
                    shared.append(ctx.rel(wsroot / f))
            for up in ctx.up_find(wsroot, ["rust-toolchain", "rust-toolchain.toml"]):
                shared.append(ctx.rel(up))
            for up in ctx.up_find(pdir, [".cargo/config.toml", ".cargo/config"]):
                shared.append(ctx.rel(up))
            p.shared_inputs = sorted(set(s for s in shared if s and not s.startswith("..")) | set(path_inputs))
            p.meta["path_why"] = path_why
            p.meta["cfg_target"] = cargo_config_target(ctx, wsroot)
            p.meta["cwd"] = wsrel                             # the build runs here: so does the toolchain probe
            p.meta["wsabs"] = wsroot
            projects[p.key] = p
            by_dir[str(pdir)] = p
            pending.append((p, pk, pdir))
    bin_owners: dict[str, set[str]] = {}                     # declared binary path -> the crates that have a bin of that name
    for p, _, _ in pending:
        for b in p.meta["bins"]:
            bin_owners.setdefault(rjoin(p.meta["target_dir"], b), set()).add(p.key)
    for p, pk, pdir in pending:
        wsroot, wsrel = p.meta.pop("wsabs"), p.meta["wsroot"]
        dev = []
        for d in pk["dependencies"]:
            q = by_dir.get(d.get("path") or "")
            if q and q is not p:
                # a dev-dependency is needed by the tests only: a package edge would make cycles (a test helper crate that
                # dev-depends back on the crate it fakes); the test task depends on its build instead
                (dev.append(q) if d.get("kind") == "dev" else p.deps.add(q.key))
        for q in dev:
            if q.key not in p.deps:
                p.task_links.setdefault("test", []).append((q.key, "build"))
                p.meta.setdefault("dev_links", set()).add(q.key)     # ordering + key only: cargo builds it from source
        tgt, name = p.meta["target_dir"], p.meta["package"]
        locked = (wsroot / "Cargo.lock").is_file()
        # always --locked: without a Cargo.lock cargo refuses ("cannot create the lock file ... --locked") and writes nothing
        why = None if locked else "no Cargo.lock: tt-cache never creates one in your checkout (cargo --locked refuses to build)"
        path_why = p.meta.pop("path_why", None)
        why = why or path_why
        gated = p.meta["gated"]
        # layouts tt-cache does not declare: the build runs natively, uncached, and nothing is copied out
        cfg_target, plain = p.meta.pop("cfg_target", None), None
        dup = sorted(b for b in p.meta["bins"] if len(bin_owners[rjoin(tgt, b)]) > 1)
        if cfg_target:
            plain = f"{cfg_target} sets build.target: cargo writes to a per-target directory that tt-cache does not declare"
        elif gated and dup:
            plain = f"bin(s) {', '.join(dup)} also exist in another crate of the workspace, and tt-cache cannot tell which crate builds them"
        shared_name = f"cargo-{sha256_text(wsrel or '.')[:8]}-debug"
        for t_ in ("build", "test"):
            bins = p.meta["bins"] if t_ == "build" and not plain else []
            outs = [rjoin(tgt, "debug", b) for b in bins]
            cmd, copy_out = cargo_cmd(t_, name, ' --locked --config "$W/remap.toml"'), []
            if bins:
                # exactly the binaries cargo reports for THIS build, never a leftover in the shared dir.  Diagnostics still go to
                # stderr (the log); only the JSON messages on stdout go to the file, so cargo's exit code is untouched
                cmd = cargo_cmd(t_, name, ' --locked --config "$W/remap.toml" --message-format=json-render-diagnostics > "$W/cargo.json"')
                copy_out = [f'"$TT_CACHE_HOME/bin/tt-cache" stage "$R/{GEN_DIR}" programs "$W" "$S"']
            # outputs do not depend on where the checkout and the cargo home are (tt-cache verify rebuilds elsewhere): both are remapped.
            # The cargo home comes last: rustc takes the last match, and it can be inside the checkout.  sccache-wrap/sccache needs both
            red = ['export CARGO_TARGET_DIR="$S"', 'printf \'build.rustflags = ["--remap-path-prefix=%s=/tt", "--remap-path-prefix=%s=/cargo"]\\n\' '
                   '"$R" "${CARGO_HOME:-$HOME/.cargo}" > "$W/remap.toml"',
                   *shared_steps(cmd, copy_out)]
            unc = why or (plain if t_ == "build" else None)
            dev_links = p.meta.get("dev_links")
            if not unc and t_ == "build" and dev_links and p.meta["resolver"] == "1":
                # resolver 1 unifies the features of dev-dependencies (and of what they enable on this crate) into a plain build: an
                # edit of THEIR manifest, which is not in this key, changes which binaries exist and what is compiled into them
                unc = (f"dev-depends on {', '.join(sorted(dev_links))} and the workspace uses cargo resolver 1, where a "
                       "dev-dependency outside this build's key can switch features on")
            if unc and not why:
                ctx.warnings.append(f"{p.slug}#build: uncached: {unc}")
            p.tasks[t_] = task(wsrel, red, outs, unc, native=f"cargo {t_} -p {name} --locked", shared=shared_name)
            if bins and gated:
                p.tasks[t_]["optional"] = [o for b, o in zip(bins, outs) if b in gated]
        if why:
            ctx.warnings.append(f"{p.slug}: {why}")
    return list(projects.values())


# ---------------------------------------------------------------------------------------------- dotnet
_NO_RESTORE_DIR: str | None = None


def no_restore_state() -> str:
    """-p:MSBuildProjectExtensionsPath=<an empty dir>: evaluation never imports a previous restore's obj/*.nuget.g.props.  Those
    exist on a developer machine and not on a fresh CI checkout (they set IsTestProject for MSTest, add globs ...), and `tt-cache gen`
    must derive the same graph from the same sources everywhere"""
    global _NO_RESTORE_DIR
    if _NO_RESTORE_DIR is None:
        _NO_RESTORE_DIR = tempfile.mkdtemp(prefix="tt-noobj-")
    return f"-p:MSBuildProjectExtensionsPath={_NO_RESTORE_DIR}/"


def eval_env() -> dict:
    """evaluations run side by side, and clients that reach one MSBuild server together can fail (exit 82): none uses it"""
    return dict(os.environ, DOTNET_CLI_USE_MSBUILD_SERVER="0")


def msbuild(f: Path, props: list[str], items: list[str] | None = None, extra: list[str] | None = None):
    cmd = ["dotnet", "msbuild", str(f), f"-p:Configuration={DOTNET_CONFIG}", no_restore_state(), *(extra or []),
           "-getProperty:" + ",".join(props)]
    if items:
        cmd.append("-getItem:" + ",".join(items))
    out = sh(cmd, cwd=f.parent, env=eval_env())
    try:
        return json.loads(out) if out else None
    except ValueError:
        return None


# a -preprocess header: `<!--`, a ==== line, optionally the <Import ...> element (several lines) + a blank line, the imported FILE, ====
_PP_RE = re.compile(r"<!--\s*?\n={30,}\n(.*?)\n={30,}\n\s*-->", re.S)


def msbuild_imports(f: Path, extra: list[str] | None = None) -> list[Path] | None:
    """EVERY file the evaluation imports (`dotnet msbuild -preprocess`: Directory.Build.props, custom <Import>s, conditional
    imports, SDK files...), not just those that happen to register themselves in MSBuildAllProjects.  None = could not tell."""
    with tempfile.TemporaryDirectory(prefix="tt-pp-") as td:
        out = Path(td) / "pp.xml"
        if sh(["dotnet", "msbuild", str(f), f"-p:Configuration={DOTNET_CONFIG}", no_restore_state(), *(extra or []),
               f"-preprocess:{out}"], cwd=f.parent, env=eval_env()) is None \
                or not out.is_file():
            return None
        text = out.read_text("utf-8", errors="replace")
    seen, res = set(), []
    for m in _PP_RE.finditer(text.replace("\r\n", "\n")):
        c = m.group(1).strip().rsplit("\n", 1)[-1].strip()
        if os.path.isabs(c) and c not in seen and Path(c).is_file():
            seen.add(c)
            res.append(Path(c))
    return res


ITEM_KINDS = {"compile", "embeddedresource", "additionalfiles", "content", "none"}
def redirect_probe_args(ctx: Ctx, shared: str) -> list[str]:
    return [f"-p:CustomBeforeDirectoryBuildProps={REDIRECT_PROPS}", f"-p:TtRoot={ctx.root}/", f"-p:TtShared={shared}"]
PROJ_SUFFIXES = (".csproj", ".fsproj", ".vbproj", ".props", ".targets", ".proj")


_PROP_RE = re.compile(r"\$\(\s*([A-Za-z_][A-Za-z0-9_.-]*)\s*\)")
_ITEMREF_RE = re.compile(r"@\(\s*([A-Za-z_][A-Za-z0-9_.-]*)\s*(?:->\s*'%\((?:FullPath|Identity)\)'\s*)?\)")


def declared_specs(ctx: Ctx, pdir: Path, files: list[Path], outside: list[str] | None = None,
                   props: dict[str, list[str]] | None = None, need: set[str] | None = None,
                   uncertain: list[str] | None = None) -> tuple[list[str], bool]:
    """(repo-relative Include globs of Compile / EmbeddedResource / AdditionalFiles / Content / None items declared in the project file
    and every imported MSBuild file, True if one could not be resolved).  Includes are relative to the PROJECT dir, whichever file
    declares them.  DECLARED, not derived from what matches today: the first file under an empty glob must change the graph hash,
    and a secret-policy file such as `Include="..\\config\\.env.local"` must be found whether or not it exists at gen time.

    Resolved as well (an unresolved Include makes the whole repo an input, and every secret-policy file in it a reason to refuse):
    `$(Name)` with the EVALUATED property values in `props` ({lower name: [values, one per TargetFramework]}; the names a spec
    needs are added to `need` when they are not there yet), and `@(Item)` / `@(Item->'%(FullPath)')` when every declaration of that
    item in these files resolves (recursively) and no task creates it (`<Output ItemName=...>`).  Anything else stays unresolved.

    An Include inside a <Target> whose $(Name) a target may change stays unresolved, but every value the name CAN have then (its
    evaluated values and each value a scanned target assigns) is still checked: one outside the repository goes to `outside`, like
    an evaluation-time Include (the checkout-wide fallback cannot cover a file outside the checkout).  When those values cannot be
    known (a task output, an unresolvable value), the Include goes to `uncertain`: it may read a file outside the repository."""
    specs: list[str] = []
    unresolved = False
    elems: list[tuple[str, str, Path, bool]] = []         # (lower tag, Include, declaring file, declared inside a <Target>)
    task_made: set[str] = set()
    package_paths: set[str] = set()
    assigned: set[str] = set()
    eval_assigned: set[str] = set()                       # properties set at evaluation time (a PropertyGroup outside any target)
    target_assigned: set[str] = set()                     # properties a target (re)sets when it runs: <PropertyGroup> / <Output PropertyName>
    target_vals: dict[str, list[tuple[str, Path]]] = {}  # the values a target's <PropertyGroup> assigns: (text, declaring file)
    task_props: set[str] = set()                          # set by a task's <Output PropertyName>: the value is unknown here

    def walk(el, f: Path, in_target: bool):
        tag = el.tag.split("}")[-1] if isinstance(el.tag, str) else ""
        if tag == "PackageReference" and el.get("GeneratePathProperty", "").lower() == "true":
            package_paths.add("pkg" + re.sub(r"[^a-z0-9_]", "_", el.get("Include", "").lower()))
        if tag == "PropertyGroup":
            names = {child.tag.split("}")[-1].lower() for child in el if isinstance(child.tag, str)}
            assigned.update(names)
            (target_assigned if in_target else eval_assigned).update(names)
            if in_target:
                for child in el:
                    if isinstance(child.tag, str):
                        target_vals.setdefault(child.tag.split("}")[-1].lower(), []).append((child.text or "", f))
        if tag == "Output" and el.get("PropertyName"):
            target_assigned.add(el.get("PropertyName").strip().lower())
            task_props.add(el.get("PropertyName").strip().lower())
        if tag == "Output" and el.get("ItemName"):
            task_made.add(el.get("ItemName").strip().lower())
        elif tag and el.get("Include") is not None:
            elems.append((tag.lower(), el.get("Include") or "", f, in_target))
        for child in el:
            walk(child, f, in_target or tag == "Target")

    for f in files:
        try:
            tree = ET.parse(f)
        except (OSError, ET.ParseError):
            unresolved = True
            continue
        walk(tree.getroot(), f, False)
    decl: dict[str, list[tuple[str, Path, bool]]] = {}
    for tag, inc, f, tgt in elems:
        decl.setdefault(tag, []).append((inc, f, tgt))

    def subst(texts: list[str], n: str, vals: list[str]) -> list[str]:
        return list(dict.fromkeys(_PROP_RE.sub(lambda mm, v=v: v if mm.group(1).lower() == n else mm.group(0), t)
                                  for t in texts for v in (vals or [""])))

    def at_target_time(n: str, seen: frozenset) -> list[str] | None:
        """every value $(n) can have when a target runs: its evaluated values plus each value a scanned target assigns (expanded
        the same way; a self-reference takes the earlier values); None if one cannot be known.  Names it needs go to `need`."""
        ok = n not in task_props and n not in seen
        vals: list[str] = []
        if props is None or n not in props:
            if need is not None:
                need.add(n)
            ok = False
        else:
            vals = list(props[n] or [""])
        if n in seen:
            return None
        for text, ff in target_vals.get(n, []):
            t = (text.strip().replace("\\", "/").replace("$(MSBuildThisFileDirectory)", str(ff.parent) + "/")
                 .replace("$(MSBuildProjectDirectory)", str(pdir)))
            if "@(" in t or "%(" in t:
                ok = False
            outs = [t]
            for m in dict.fromkeys(x.lower() for x in _PROP_RE.findall(t)):
                mv = list(vals) if m == n else at_target_time(m, seen | {n})
                if mv is None:
                    ok = False
                elif ok:
                    outs = subst(outs, m, mv)
            vals += outs
        return vals if ok else None

    def probe(spec: str, names: list[str]) -> None:
        """an Include whose $(names) a target may change: check every value they can have for a path outside the repository"""
        combos, known = [spec], True
        for n in dict.fromkeys(names):
            vals = at_target_time(n, frozenset())
            if vals is None:
                known = False
            elif known:
                combos = subst(combos, n, vals)
        if outside is None and uncertain is None:
            return
        if not known:
            if uncertain is not None:
                uncertain.append(spec)
            return
        for c in combos:
            for part in c.split(";"):
                part = part.strip().replace("\\", "/")         # MSBuild's own defaults mix separators (Microsoft\\MSBuild)
                if not part:
                    continue
                if "$(" in part or "@(" in part or "%(" in part:
                    if uncertain is not None:
                        uncertain.append(spec)
                    continue
                rr = ctx.rel(os.path.normpath(part if part.startswith("/") else os.path.join(pdir, part)))
                if (rr is None or rr.startswith("..")) and outside is not None:
                    outside.append(part)

    def expand(spec: str, f: Path, seen: frozenset, in_target: bool = False) -> list[str] | None:
        """in_target: the Include is evaluated when its target RUNS, with the property values of that moment.  The evaluated value is
        only proof for a name the scanned files set at evaluation time and no target in them changes (a target may set
        `Cfg=../web/.env` before the Include): anything else - set by a target, or only by the SDK - stays unresolved, and
        probe() checks the values it can have for a path outside the repository"""
        # Keep resolved siblings for path checks even when another item needs the checkout-wide fallback.
        nonlocal unresolved
        spec = spec.strip().replace("\\", "/")
        if not spec:
            return []
        spec = spec.replace("$(MSBuildProjectDirectory)", str(pdir)).replace("$(MSBuildThisFileDirectory)", str(f.parent) + "/")
        m = _ITEMREF_RE.fullmatch(spec)
        if m:
            name = m.group(1).lower()
            if name in task_made:
                unresolved = True  # Still inspect any explicit declarations of this item.
            if name in ITEM_KINDS:
                return []                                     # its own declarations are scanned as they are
            if name in seen or name not in decl:
                return None
            out: list[str] = []
            for inc, ff, tgt in decl[name]:
                for part in inc.split(";"):
                    r = expand(part, ff, seen | {name}, tgt)
                    if r is None:
                        unresolved = True
                    else:
                        out += r
            return out
        if "@(" in spec or "%(" in spec:
            return None
        names = [n.lower() for n in _PROP_RE.findall(spec)]
        # A Pkg prefix alone proves nothing: a project can define PkgConfig=../web/.env.
        pkg = _PROP_RE.match(spec)
        if (pkg and pkg.group(1).lower() in package_paths - assigned and len(names) == 1
                and spec[pkg.end():].startswith("/") and ".." not in spec.split("/")):
            return []  # NuGet GeneratePathProperty, pinned by the package lock
        if not names:
            return None if "$(" in spec else [spec]
        if in_target and any(n in target_assigned or n not in eval_assigned for n in names):
            probe(spec, names)
            return None
        if props is None or any(n not in props for n in names):
            if need is not None:
                need.update(n for n in names if props is None or n not in props)
            return None
        outs = [spec]
        for n in dict.fromkeys(names):
            outs = [o2 for o in outs for o2 in {_PROP_RE.sub(lambda mm, n=n, v=v: v if mm.group(1).lower() == n else mm.group(0), o)
                                                 for v in (props[n] or [""])}]
        res: list[str] = []
        for o in outs:
            for part in o.split(";"):  # an evaluated property can expand to several includes
                r = expand(part, f, seen, in_target) if "$(" not in part else None
                if r is None:
                    unresolved = True
                else:
                    res += r
        return res

    for tag, inc, f, tgt in elems:
        if tag not in ITEM_KINDS:
            continue
        for part in inc.split(";"):
            r = expand(part, f, frozenset(), tgt)
            if r is None:
                unresolved = True
                continue
            for spec in r:
                spec = spec.replace("\\", "/")
                if not spec:
                    continue
                rr = ctx.rel(os.path.normpath(spec if spec.startswith("/") else os.path.join(pdir, spec)))
                if rr is not None and not rr.startswith(".."):
                    specs.append(rr)
                elif outside is not None:
                    outside.append(spec)
    return sorted(set(specs)), unresolved


def spec_roots(specs: list[str], unresolved: bool, here: str) -> dict[str, set[str]]:
    """{directory: {suffix | '*'}} that those globs can match, outside the project dir (Turbo hashes that one itself); anything
    unresolved watches the whole repo"""
    out: dict[str, set[str]] = {}
    if unresolved:
        out.setdefault(".", set()).add("*")
    for r in specs:
        parts = r.split("/")
        lit, wild = [], False
        for x in parts:
            if any(c in x for c in "*?"):
                wild = True
                break
            lit.append(x)
        if not wild:
            lit = lit[:-1]                                     # a literal file: watch its directory
        d = "/".join(lit) or "."
        if here == "." or d == here or d.startswith(here + "/"):
            continue
        ext_ = os.path.splitext(parts[-1])[1].lower()
        out.setdefault(d, set()).add(ext_ if ext_ and not any(c in ext_ for c in "*?") else "*")
    return out


def template_source(ctx: Ctx, f: Path) -> str | None:
    """the `.template.config/template.json` (repo-relative) that makes this project file part of a `dotnet new` template's source
    (in its dir or a parent dir inside the repo): placeholders such as `<TargetFramework>DOTNET_VERSION_FROM_TEMPLATE</...>` or
    `Version="UMBRACO_VERSION_FROM_TEMPLATE"` are only replaced when the template is instantiated, so restoring it fails"""
    d = f.parent
    while True:
        t = d / ".template.config" / "template.json"
        if t.is_file():
            return ctx.rel(t)
        if d == ctx.root or ctx.root not in d.parents:
            return None
        d = d.parent


def without_sdk(ctx: Ctx, files: list[Path]) -> set[Path]:
    """the project files no installed SDK can evaluate (a global.json that pins another one), after one message for each global.json.
    An error when it is the repo's own pin or leaves nothing: a graph without the .NET projects must not look complete.  A nested
    pin (test data, samples) is a warning"""
    groups: dict[Path | None, list[Path]] = {}
    for f in files:
        groups.setdefault(next((d / "global.json" for d in f.parents if (d / "global.json").is_file()), None), []).append(f)
    bad: dict[Path | None, str] = {}
    for pin, fs in groups.items():
        try:
            r = subprocess.run(["dotnet", "--version"], cwd=fs[0].parent, capture_output=True, text=True, timeout=60)
        except (OSError, subprocess.TimeoutExpired):
            continue                                     # cannot tell: the evaluations report it
        if r.returncode:
            m = re.search(r"Requested SDK version: *(\S+)", r.stdout + r.stderr)
            bad[pin] = m[1] if m else ""
    lost = {f for pin in bad for f in groups[pin]}
    for pin, ver in sorted(bad.items(), key=lambda x: str(x[0])):
        own = pin is None or pin.parent == ctx.root or pin.parent in ctx.root.parents
        what = f"{ctx.rel(pin) if ctx.inside(pin) else pin} asks for .NET SDK {ver or '(unknown version)'}, which is not installed" if pin else "no .NET SDK is installed"
        (ctx.errors if own or len(lost) == len(files) else ctx.warnings).append(
            f"{what}: {len(groups[pin])} .NET project(s) cannot be evaluated (install it, see `dotnet --list-sdks`)")
    return lost


def discover_dotnet(ctx: Ctx) -> list[Project]:
    files = list(ctx.walk(suffixes=(".csproj", ".fsproj", ".vbproj")))
    if not files:
        return []
    if not shutil.which("dotnet"):
        ctx.errors.append(f"dotnet is not on PATH: {len(files)} .NET project(s) cannot be evaluated (install the .NET SDK)")
        return []
    if lost := without_sdk(ctx, files):
        files = [f for f in files if f not in lost]
    projects: dict[str, Project] = {}
    refs: dict[str, list[str]] = {}
    items = ["ProjectReference", "Reference", "Compile", "EmbeddedResource", "AdditionalFiles", "Content", "None"]

    def one(f, force=False):
        tmpl = template_source(ctx, f)
        if tmpl and ctx.rel(f) not in in_sln and not force:
            return ("template", f, tmpl)
        props = ["MSBuildAllProjects", "OutDir", "OutputPath", "IntermediateOutputPath", "BaseOutputPath", "BaseIntermediateOutputPath",
                 "OutputType", "IsTestProject", "RestorePackagesWithLockFile", "MSBuildExtensionsPath", "NuGetPackageRoot", "MSBuildUserExtensionsPath",
                 "RestorePackagesWithLockFile", "TargetFramework", "TargetFrameworks", "NuGetLockFilePath", "MSBuildProjectName", "AssemblyName"]
        ev = msbuild(f, props, items)
        if not ev:
            ctx.warnings.append(f"msbuild evaluation failed for {ctx.rel(f)}")
            return None
        pr, it = ev["Properties"], ev.get("Items", {})
        tfms = [t for t in (pr.get("TargetFrameworks") or "").split(";") if t.strip()]
        if not pr.get("TargetFramework") and tfms:
            evs = []                                    # multi-targeting: evaluate every inner build with the real properties
            for tfm in tfms:
                e = msbuild(f, props, items, [f"-p:TargetFramework={tfm}"])
                if not e:
                    ctx.errors.append(f"{ctx.rel(f)}: msbuild evaluation failed for TargetFramework={tfm}")
                    break
                evs.append((tfm, e))
        else:
            evs = [(pr.get("TargetFramework") or "", ev)]
        pdir = f.parent
        rf = ctx.rel(f)
        p = Project("dotnet", f.stem, ctx.rel(pdir), ident=rf)
        p.meta = {"file": rf, "outputType": pr.get("OutputType"),
                  "assemblies": {n: rf for n in sorted({e["Properties"].get("AssemblyName") or f.stem for _, e in evs})}}
        shared, outs, why, prefs, imports_known = set(), [], None, [], True
        inter = []                                        # obj/<cfg>/<tfm>: where a build leaves its intermediates (developer mode)
        out_items, out_specs, maybe_out = [], [], []
        redirectable = True
        probe_w = "/tt-probe-w"

        for tfm, e in evs:
            ep = e["Properties"]
            extra = [f"-p:TargetFramework={tfm}"] if (tfm and not pr.get("TargetFramework")) else []
            imps = msbuild_imports(f, extra)
            if imps is None:
                imports_known = False
                imps = [Path(x.strip()) for x in re.split(r"[;\n]", ep.get("MSBuildAllProjects", "")) if x.strip()]
            for imp in imps:
                if ctx.inside(imp) and imp.resolve() != f.resolve() and imp.exists():
                    shared.add(ctx.rel(imp))              # every imported Directory.Build.props/targets, custom <Import>s ...
            for k in ("Compile", "EmbeddedResource", "AdditionalFiles", "Content", "None"):
                for i in e.get("Items", {}).get(k, []):
                    fp = i.get("FullPath")
                    if fp and k == "Compile" and (sfx := Path(fp).suffix.lower()) not in docinclude.SUFFIXES:
                        p.meta["sourceSuffixes"] = sorted({*p.meta.get("sourceSuffixes", []), sfx})
                    if fp and ctx.inside(fp) and not (pdir in Path(fp).parents):
                        shared.add(ctx.rel(fp))           # source files living outside the project folder
                    elif fp and not ctx.inside(fp) and k in ("Compile", "EmbeddedResource", "AdditionalFiles"):
                        out_items.append(fp)              # outside the repo: no key can track it
            for i in e.get("Items", {}).get("ProjectReference", []):   # TFM-specific references only exist in the inner builds
                if i.get("FullPath"):
                    prefs.append(ctx.rel(i["FullPath"]))
            v = (ep.get("OutDir") or "").strip()
            if v:
                vp = Path(v.replace("\\", "/"))
                absd = vp if vp.is_absolute() else (pdir / vp)
                r = ctx.rel(absd)
                if r is None or r.startswith(".."):
                    why = f"OutDir={v} (TargetFramework {tfm or '-'}) resolves outside the repo: it cannot be redirected or captured without editing the project"
                else:
                    outs.append(f"{r}/**")                # bin/<cfg>/<tfm>/ only: obj/ intermediates are never products
            v = (ep.get("IntermediateOutputPath") or "").strip().replace("\\", "/")
            r = ctx.rel(Path(v) if Path(v).is_absolute() else pdir / v) if v else None
            if r and r != "." and not r.startswith(".."):
                inter.append(r)
            # does the redirect take effect for this project (a path set in an owned file wins)?
            rp = msbuild(f, ["OutDir", "IntermediateOutputPath"], None, extra + redirect_probe_args(ctx, probe_w))
            want = f"{probe_w}/{'' if p.dir == '.' else p.dir}/"
            if not rp or not all(os.path.normpath(rp["Properties"].get(k, "").replace("\\", "/")).startswith(os.path.normpath(want + d))
                                 for k, d in (("OutDir", "bin"), ("IntermediateOutputPath", "obj"))):
                redirectable = False
        for n in ("Directory.Packages.props", "Directory.Build.props", "Directory.Build.targets", "global.json",
                  "Directory.Build.rsp", "packages.lock.json"):
            for up in ctx.up_find(pdir, [n]):
                shared.add(ctx.rel(up))
        # NuGet.config may carry credentials: it is NEVER hashed raw; a sanitized digest goes into the toolchain fingerprint
        p.meta["nuget"] = sorted({ctx.rel(x) for x in ctx.up_find(pdir, NUGET_NAMES, fold=True)})
        pfiles = [f] + [ctx.root / x for x in sorted(shared) if x.lower().endswith(PROJ_SUFFIXES)]
        need: set[str] = set()
        specs, unres = declared_specs(ctx, pdir, pfiles, None, None, need)
        if unres and need:                               # $(Name) in an Include: its evaluated value, in every inner build
            pv: dict[str, list[str]] | None = {}
            for tfm, _e in evs:
                extra = [f"-p:TargetFramework={tfm}"] if (tfm and not pr.get("TargetFramework")) else []
                ve = msbuild(f, sorted(need) + ["MSBuildProjectName"], None, extra)    # 2+ names: always the JSON form
                if not ve:
                    pv = None
                    break
                for n, v in ve["Properties"].items():
                    pv.setdefault(n.lower(), [])
                    if v not in pv[n.lower()]:
                        pv[n.lower()].append(v)
            if pv is not None:
                specs, unres = declared_specs(ctx, pdir, pfiles, out_specs, pv, None, maybe_out)
            else:
                specs, unres = declared_specs(ctx, pdir, pfiles, out_specs, None, None, maybe_out)
        else:
            specs, unres = declared_specs(ctx, pdir, pfiles, out_specs, None, None, maybe_out)
        pkg_root = (pr.get("NuGetPackageRoot") or "").strip()
        if pkg_root:                                     # a package's files ($(PkgX) paths) are pinned by the lockfile like the
            pkg_root = os.path.normpath(pkg_root) + os.sep   # package itself: not an unkeyed outside input
            out_specs[:] = [x for x in out_specs if not os.path.normpath(x).startswith(pkg_root)]
        unres = unres or not imports_known
        if out_items or out_specs:
            why = why or (f"MSBuild items reach outside the repository ({', '.join(sorted(set(out_specs + out_items))[:3])}): "
                          f"those files cannot be part of any key")
        if maybe_out:                                    # the checkout-wide fallback only covers files inside the checkout
            why = why or (f"an Include inside a <Target> uses a property whose value when the target runs is unknown "
                          f"({', '.join(sorted(set(maybe_out))[:3])}): it may read files outside the repository, which no key covers")
        ext = spec_roots(specs, unres, p.dir)
        for s_ in shared:                                  # outside source files found by the evaluation (items not declared by glob)
            if not (s_ + "/").startswith(p.dir + "/") and Path(s_).suffix.lower() in (".cs", ".fs", ".vb", ".resx", ".json", ".xml"):
                ext.setdefault(os.path.dirname(s_) or ".", set()).add(Path(s_).suffix.lower())
        p.meta["ext"] = {d: sorted(ext[d]) for d in sorted(ext)}          # sorted: ext is filled from a set (--check stability)
        p.meta["declared"] = [s_ for s_ in specs if not (s_ + "/").startswith(p.dir + "/") and p.dir != "."]
        p.meta["unresolvedInclude"] = unres
        # secret-policy and never-hashed files are left out BY NAME: what is in a developer's checkout must not change generated files
        p.shared_inputs = sorted(s for s in shared if not (s + "/").startswith(p.dir + "/") and not is_secret(s)
                                 and s.rsplit("/", 1)[-1].lower() not in NEVER_INPUT)
        # cacheable only with the STANDARD lockfile, tracked: a custom NuGetLockFilePath or a packages.<ProjectName>.lock.json is
        # uncached (tt-cache does not imitate NuGet's lockfile lookup); both paths are still snapshotted around every in-place restore
        named = pdir / f"packages.{pr.get('MSBuildProjectName') or f.stem}.lock.json"
        std = pdir / "packages.lock.json"
        p.meta["lockPaths"] = sorted({ctx.rel(std), ctx.rel(named)})
        custom = (pr.get("NuGetLockFilePath") or "").strip()
        if custom or named.is_file():
            why = why or (f"non-standard lockfile ({f'NuGetLockFilePath={custom}' if custom else ctx.rel(named)}): only a tracked "
                          f"packages.lock.json next to the project is keyed")
        elif std.is_file() and not ctx.is_tracked(ctx.rel(std)) and ctx.tracked:          # outside git: nothing to compare
            why = why or f"{ctx.rel(std)} is not tracked by git: the key only covers what a clean checkout has"
        lockfile = std.is_file() or named.is_file()
        if not lockfile:
            why = why or "no packages.lock.json: package resolution is not part of any key"
        # lockless: only switch lockfile mode off when the project itself asks for one (it would create it). Never as a blanket global
        # property: a global =false also reaches referenced projects that DO have a lockfile, and NuGet fails them with NU1005.
        wants_lock = (pr.get("RestorePackagesWithLockFile") or "").lower() == "true"
        p.meta["dn"] = {"name": f.name, "locked": " --locked-mode" if lockfile else
                        (" -p:RestorePackagesWithLockFile=false" if wants_lock else ""),
                        "outs": sorted(set(outs)), "obj": sorted(set(inter)), "why": why, "redirect": redirectable, "lockless": not lockfile,
                        "wants_lock": wants_lock,
                        "test": (pr.get("IsTestProject") or "").lower() == "true"}
        return p, sorted(set(prefs + [ctx.rel(i["FullPath"]) for i in it.get("ProjectReference", []) if i.get("FullPath")]))

    # the evaluations are independent `dotnet msbuild` processes: run them side by side (OrchardCore: 226 projects, 7 min serially);
    # results are taken in file order, so the generated files do not depend on the scheduling
    from concurrent.futures import ThreadPoolExecutor
    ctx.is_tracked("")                                   # git ls-files and the empty restore dir once, before the threads
    no_restore_state()
    in_sln: set[str] = set()                             # a template source the configured solution builds is built as usual
    sconf = load_config(ctx).get("dotnet")
    if isinstance(sconf, dict) and isinstance(sconf.get("solution"), str):
        sp = ctx.root / sconf["solution"].strip("/")
        if sp.is_file() and sp.name.endswith((".sln", ".slnx")):
            in_sln = {ctx.rel(sp.parent / r) for r in sln_projects(sp)}
    templates: dict[str, tuple[Path, str]] = {}           # rel project file -> (file, template.json): left out unless referenced
    failed: set[str] = set()                              # rel project files whose evaluation failed
    with ThreadPoolExecutor(max_workers=max(1, min(12, os.cpu_count() or 1))) as ex:
        batch, force = files, False
        while batch:
            for f, res in zip(batch, ex.map(lambda f: one(f, force), batch)):
                if res is None:
                    failed.add(ctx.rel(f))
                elif res[0] == "template":
                    templates[ctx.rel(f)] = (f, res[2])
                else:
                    projects[res[0].key] = res[0]
                    refs[res[0].key] = res[1]
            # a template source that a project tt-cache builds references is built by MSBuild with it (a buildable Lib.csproj below
            # .template.config/..): evaluate it as a project, and what it references in turn; an orphan template stays out
            wanted = sorted({r for rs in refs.values() for r in rs if r in templates})
            batch = []
            for r in wanted:
                f, tmpl = templates.pop(r)
                batch.append(f)
                ctx.report.append(f"kept: {r} is below a `dotnet new` template ({tmpl}) but a discovered project references "
                                  f"it: it is evaluated and built as a project")
            force = True
    for rel, (f, tmpl) in sorted(templates.items()):
        ctx.report.append(f"left out: {rel} is the source of a `dotnet new` template ({tmpl}): its "
                          f"placeholders only become a project when the template is instantiated, so it gets no task")
    by_file = {p.meta["file"]: p for p in projects.values()}
    for k, rs in refs.items():
        for r in rs:
            q = by_file.get(r)
            if q:
                projects[k].deps.add(q.key)
            elif r in failed and not projects[k].meta["dn"]["why"]:     # its sources would be in no key: never a cache hit
                projects[k].meta["dn"]["why"] = f"references {r}, whose MSBuild evaluation failed: its sources are in no key"
    shared_name = "dotnet-" + re.sub(r"[^A-Za-z0-9.-]", "-", DOTNET_CONFIG)
    for p in projects.values():
        d = p.meta.pop("dn")
        p.meta["dninfo"] = d                                    # solution mode / overrides re-plan from this
        name, L = d["name"], d["locked"]
        # one tool-owned bin/obj per project below $S (references included), build servers off so nothing outlives the build;
        # PathMap: the outputs do not depend on where the checkout is (tt-cache verify rebuilds elsewhere)
        R = (' -p:CustomBeforeDirectoryBuildProps="$TT_CACHE_HOME/tt-gen/redirect.props" -p:TtRoot="$R/" -p:TtShared="$S"'
             ' -p:PathMap="$R=/_/" -nodeReuse:false')
        N = ' -p:PathMap="$R=/_/" -nodeReuse:false'
        bin_ = rjoin(p.dir, "bin")
        why = d["why"]

        def steps(verb, extra_="", inplace=False):
            if inplace or not d["redirect"]:                       # an owned file decides the output path: build in place, cache the outputs
                return ["export DOTNET_CLI_USE_MSBUILD_SERVER=0", guarded_restore(f"dotnet restore {name}{L}{N}"),
                        f"dotnet {verb} {name} --no-restore -c {DOTNET_CONFIG}{N}{DOTNET_NO_COMMIT}{extra_}"]
            body = f"dotnet restore {name}{L}{R} && dotnet {verb} {name} --no-restore -c {DOTNET_CONFIG}{R}{DOTNET_NO_COMMIT}{extra_}"
            copy_out = [f'mkdir -p "$W/{bin_}"', f'cp -Rp "$S/{bin_}/." "$W/{bin_}/"'] if verb == "build" else []
            return ["export DOTNET_CLI_USE_MSBUILD_SERVER=0", *shared_steps(body, copy_out)]

        mode, shared = ("redirect", shared_name) if d["redirect"] else ("inplace", None)
        p.tasks["build"] = task(p.dir, steps("build"), d["outs"], why, mode=mode, shared=shared,
                                native=f"dotnet build {name} -c {DOTNET_CONFIG}")
        # if a [[link]] command makes it run in place: the same guarded restore (lockfile mode) + --no-restore build, never a bare
        # `dotnet build` (which would restore without the guard and could write packages.lock.json into the checkout)
        p.tasks["build"]["inplace"] = steps("build", inplace=True)
        if d["test"]:
            p.tasks["test"] = task(p.dir, steps("test", ' --results-directory "$W/TestResults"'), [], why, mode=mode, shared=shared,
                                   native=f"dotnet test {name} -c {DOTNET_CONFIG}")
            p.tasks["test"]["inplace"] = steps("test", ' --results-directory "$W/TestResults"', inplace=True)
        if why:
            ctx.warnings.append(f"{p.slug}: build is uncached: {why}")
        if not d["redirect"]:
            ctx.warnings.append(f"{p.slug}: its output path is set by an owned file: builds in place (outputs cached from there)")
    return list(projects.values())


# -------------------------------------------------------------------------------------------------- python
def norm(n: str) -> str:
    return re.sub(r"[-_.]+", "-", n).lower()


def discover_python(ctx: Ctx) -> list[Project]:
    projects, by_dir = [], {}
    for f in ctx.walk(names={"pyproject.toml"}):
        t = toml(f)
        if not t or "project" not in t:
            continue
        pdir = f.parent
        p = Project("py", t["project"]["name"], ctx.rel(pdir))
        p.slug = re.sub(r"[^a-z0-9._-]+", "-", f"py-{t['project']['name']}".lower())
        p.pkg = f"@tt-cache/{p.slug}"
        locks = ctx.up_find(pdir, ["uv.lock"])
        shared = [ctx.rel(x) for x in locks[:1]] + [ctx.rel(x) for x in ctx.up_find(pdir, [".python-version"])]
        p.shared_inputs = shared
        p.meta = {"name": norm(t["project"]["name"]), "toml": t, "uvlock": ctx.rel(locks[0]) if locks else None,
                  "scripts": list((t["project"].get("scripts") or {}).keys())}
        projects.append(p)
        by_dir[str(pdir.resolve())] = p
    names = {p.meta["name"]: p for p in projects}
    for p in projects:
        t = p.meta["toml"]
        src = (t.get("tool", {}).get("uv", {}).get("sources") or {})
        for n, s in src.items():
            if isinstance(s, dict) and s.get("path"):
                q = by_dir.get(str((ctx.root / p.dir / s["path"]).resolve()))
                if q:
                    p.deps.add(q.key)
            elif isinstance(s, dict) and s.get("workspace") and norm(n) in names:
                p.deps.add(names[norm(n)].key)
        decl = list(t["project"].get("dependencies") or [])
        for g in (t.get("dependency-groups") or {}).values():
            decl += [x for x in g if isinstance(x, str)]
        for d in decl:
            m = re.match(r"[A-Za-z0-9_.-]+", d)
            if m and norm(m.group(0)) in names and names[norm(m.group(0))] is not p:
                p.deps.add(names[norm(m.group(0))].key)
        has_pytest = any("pytest" in str(x).lower() for g in (t.get("dependency-groups") or {}).values() for x in g) \
            or "pytest" in str(t.get("project", {}).get("optional-dependencies", "")).lower()
        locked = bool(p.meta["uvlock"])
        # always --locked / --check: without a uv.lock uv refuses and writes nothing
        why = None if locked else "no uv.lock: tt-cache never creates one in your checkout (uv --locked refuses to run)"
        dist = rjoin(p.dir, "dist")
        venv = 'export UV_PROJECT_ENVIRONMENT="$W/venv"'
        p.tasks["build"] = task(p.dir, [venv, "uv lock --check", f'uv build --out-dir "$W/{dist}"'], [f"{dist}/**"], why,
                                native="uv sync --locked && uv build")
        p.tasks["build"]["inplace"] = [venv, "uv lock --check", "uv build"]       # if a link command makes it run in place
        if has_pytest or (Path(ctx.root / p.dir / "tests")).is_dir():
            p.tasks["test"] = task(p.dir, [venv, "export PYTHONDONTWRITEBYTECODE=1", "uv run --locked pytest -q -p no:cacheprovider"],
                                   [], why, native="uv run --locked pytest -q")
        if why:
            ctx.warnings.append(f"{p.slug}: {why}")
    return projects


# ------------------------------------------------------------------------------------------------------ js
def _bad_pattern(g: str) -> bool:
    return any(c in g for c in "{}[]()\\") or g.strip() in ("", "!")


def parse_workspace_globs(ctx: Ctx) -> list[str]:
    """pnpm-workspace.yaml `packages:` as a BLOCK list of plain patterns.  Anything else (flow arrays, brace patterns, anchors,
    multi-line scalars...) is REJECTED with an error instead of silently dropped: use pnpm's own enumeration (pnpm_projects)."""
    globs, f = [], ctx.root / "pnpm-workspace.yaml"
    if f.is_file():
        in_pk = False
        for n, line in enumerate(f.read_text("utf-8").splitlines(), 1):
            m0 = re.match(r"^packages\s*:(.*)$", line)
            if m0:
                rest = m0.group(1).split("#")[0].strip()
                if rest:
                    ctx.errors.append(f"pnpm-workspace.yaml:{n}: `packages:` is not a block list ({rest!r}); cannot parse it here "
                                      f"(install pnpm: its own enumeration is used when available)")
                    return []
                in_pk = True
                continue
            if in_pk:
                m = re.match(r"^\s*-\s+(?:'([^']+)'|\"([^\"]+)\"|([^'\"#\s*&!|>%@`][^#]*?))\s*(#.*)?$", line)
                if m:
                    g = next(x for x in m.groups()[:3] if x)
                    if _bad_pattern(g):
                        ctx.errors.append(f"pnpm-workspace.yaml:{n}: pattern {g!r} uses syntax tt-cache cannot enumerate without pnpm")
                        return []
                    globs.append(g)
                elif line.strip() and not line.strip().startswith("#"):
                    if line.startswith((" ", "\t", "-")):
                        ctx.errors.append(f"pnpm-workspace.yaml:{n}: unparsed line {line.strip()!r} in `packages:`")
                        return []
                    in_pk = False
    elif (ctx.root / "package.json").is_file():
        ws = json.loads((ctx.root / "package.json").read_text("utf-8")).get("workspaces") or []
        globs = ws.get("packages", []) if isinstance(ws, dict) else ws
        for g in globs:
            if _bad_pattern(g):
                ctx.errors.append(f"package.json workspaces: pattern {g!r} uses syntax tt-cache cannot enumerate without pnpm")
                return []
    return globs


def pnpm_projects(ctx: Ctx) -> list[Path] | None:
    """the workspace members as pnpm itself enumerates them (`pnpm ls -r --depth -1 --json`), root excluded; None = pnpm
    unavailable/failed (the caller falls back to the strict own parser)"""
    if not shutil.which("pnpm"):
        return None
    out = sh(["pnpm", "ls", "-r", "--depth", "-1", "--json"], cwd=ctx.root, timeout=90, env=dict(os.environ, CI=""))
    try:
        items = json.loads(out) if out else None
    except ValueError:
        items = None
    if not isinstance(items, list):
        return None
    dirs, root_member = [], False
    for it in items:
        d = Path(it.get("path", "")).resolve()
        r = ctx.rel(d)
        if r == "." and (d / "package.json").is_file():
            root_member = True
            continue
        if r is None or r.startswith("..") or not (d / "package.json").is_file():
            continue
        if GEN_DIR in r.split("/") or "node_modules" in r.split("/"):
            continue
        dirs.append(d)
    if not dirs and root_member:
        return [ctx.root]                                     # `packages: []`: the root package IS the workspace (its scripts count)
    return sorted(set(dirs))


def workspace_dirs(ctx: Ctx, globs: list[str]) -> list[Path]:
    """pnpm semantics: positive patterns select, negative ('!') patterns remove.  The walk prunes by ANCESTRY (any
    directory named in SKIP_DIRS or starting with '.', which covers node_modules and .turboturbo itself)."""
    pos = [glob_re(rjoin(g.rstrip("/"))) for g in globs if not g.startswith("!")]
    neg = [glob_re(rjoin(g[1:].rstrip("/"))) for g in globs if g.startswith("!")]
    out = []
    for dp, dns, fns in os.walk(ctx.root):
        dns[:] = sorted(d for d in dns if d not in SKIP_DIRS and not d.startswith("."))
        rel = os.path.relpath(dp, ctx.root).replace(os.sep, "/")
        if rel != "." and "package.json" in fns and any(r.fullmatch(rel) for r in pos) \
                and not any(r.fullmatch(rel) for r in neg):
            out.append(Path(dp))
    synth = f"{GEN_DIR}/pkgs/x"
    if any(r.fullmatch(synth) or r.fullmatch(GEN_DIR) for r in pos) and not any(r.fullmatch(synth) for r in neg):
        ctx.warnings.append(f"workspace patterns {globs} would match the generated {GEN_DIR}/pkgs/*: exclude it with a "
                            f"'!{GEN_DIR}/**' pattern (tt-cache itself ignores it)")
    return out


def ts_effective(tsconfig: Path) -> tuple[dict, Path | None]:
    """compilerOptions of `tsconfig` with its `extends` chain applied (what `tsc --showConfig` prints, without needing tsc
    installed at gen time) and the absolute outDir it resolves to: an outDir is relative to the config file that sets it"""
    co, out, seen = {}, None, set()

    def load(f: Path, depth: int):
        nonlocal out
        f = f.resolve()
        if depth > 16 or f in seen or not f.is_file():
            return
        seen.add(f)
        j = jsonc(f) or {}
        ext = j.get("extends")
        for e in ([ext] if isinstance(ext, str) else ext if isinstance(ext, list) else []):
            if not isinstance(e, str):
                continue
            if e.startswith(("./", "../", "/")):
                cand = [f.parent / e, f.parent / (e + ".json")]
            else:                                                  # a package: node_modules up the tree
                cand = []
                for d in [f.parent, *f.parent.parents]:
                    b = d / "node_modules" / e
                    cand += [b, Path(str(b) + ".json"), b / "tsconfig.json"]
            hit = next((c for c in cand if c.is_file()), None)
            if hit:
                load(hit, depth + 1)
        o = j.get("compilerOptions") or {}
        if isinstance(o, dict):
            co.update(o)
            if isinstance(o.get("outDir"), str) and o["outDir"]:
                out = (f.parent / o["outDir"]).resolve()
    load(tsconfig, 0)
    return co, out


SCRIPT_OUTDIR = re.compile(r"""--outDir[ =]+((?:"(?:\\.|[^"\\])*"|'[^']*'|\\.|[^\s;&|"'\\])+)""")


def script_outdir(script: str) -> str | None:
    """the --outDir of a package script as the shell passes it on: quotes and backslashes resolved, spaces kept"""
    m = SCRIPT_OUTDIR.search(script)
    return "".join(shlex.split(m.group(1))) if m else None


def discover_js(ctx: Ctx) -> list[Project]:
    dirs = pnpm_projects(ctx) if (ctx.root / "pnpm-workspace.yaml").is_file() else None
    if dirs is None:
        globs = parse_workspace_globs(ctx)
        dirs = workspace_dirs(ctx, globs)
        if not globs and (ctx.root / "package.json").is_file():
            dirs = [ctx.root]
    projects = []
    lockless = not (ctx.root / "pnpm-lock.yaml").is_file()
    if lockless and dirs:
        ctx.warnings.append("js: no pnpm-lock.yaml: tt-cache never creates one in your checkout; js tasks refuse to run")
    # the pnpm lockfile is NOT here: each package is keyed on the lockfile entries it can reach (state/locks/<slug>.slice)
    rootfiles = [f for f in ("pnpm-workspace.yaml", "package.json", "tsconfig.base.json", "tsconfig.json", ".nvmrc",
                             ".node-version") if (ctx.root / f).is_file()]
    for d in dirs:
        pj = json.loads((d / "package.json").read_text("utf-8"))
        name = pj.get("name") or d.name
        p = Project("js", name, ctx.rel(d), slug_hint=name.replace("@", "").replace("/", "-"))
        p.meta = {"pj": pj, "name": name}
        p.shared_inputs = list(rootfiles) if p.dir != "." else []
        co, ts_out = ts_effective(d / "tsconfig.json") if (d / "tsconfig.json").is_file() else ({}, None)
        scripts = pj.get("scripts", {})
        refuse = None
        # the compiler writes where the EFFECTIVE config says (extends chain applied, or an --outDir in the script), not where tt-cache
        # would like: an outDir outside the project or holding tracked (owned) files is refused before anything runs
        flag = next((o for t in ("build", "bundle") if t in scripts for o in [script_outdir(scripts[t])] if o), None)
        if flag:
            ts_out = (d / flag).resolve()
        outdir = None
        if ts_out is not None and not co.get("noEmit"):
            r = os.path.relpath(ts_out, d.resolve()).replace(os.sep, "/")
            if r == "." or r == ".." or r.startswith("../") or os.path.isabs(r):
                refuse = (f"the effective tsconfig outDir ({ctx.rel(ts_out) or ts_out}) is not a dedicated directory inside "
                          f"{p.dir}: tt-cache will not run a build that writes there in place")
                ctx.warnings.append(f"{p.slug}: {refuse}")
            outdir = r
        elif pj.get("main") and "/" in pj["main"]:
            outdir = os.path.dirname(pj["main"])
        outdir = rjoin(outdir) if outdir and not os.path.isabs(outdir) else ""
        if not outdir or outdir == ".." or outdir.startswith("../"):
            outdir = "dist"
        rel_out = rjoin(p.dir, outdir)                        # './dist' of the root project is 'dist', never './dist'
        if not refuse and ctx.tracked_under(rel_out):
            refuse = (f"output dir {rel_out} (tsconfig outDir / package.json main) contains git-tracked files: tt-cache will not run a "
                      f"build that writes there in place (point outDir at a dedicated, ignored directory)")
            ctx.warnings.append(f"{p.slug}: {refuse}")
        for t in ("build", "bundle", "test", "lint"):
            if t in scripts and not NPM_PLACEHOLDER.match(scripts[t]):
                emits = t in ("build", "bundle") and "--noEmit" not in scripts[t]
                outs = [f"{rel_out}/**"] if emits else []
                run = f"pnpm run {t}"
                # js reads its workspace dependencies at their real paths (node_modules links): the native script runs in place
                steps = ["echo 'tt-cache: no pnpm-lock.yaml: tt-cache never creates one in your checkout' >&2", "false"] if lockless else [run]
                why = "no pnpm-lock.yaml" if lockless else None
                if refuse and t in ("build", "bundle"):
                    steps, outs, why = [f"echo {shlex.quote('tt-cache: refused: ' + refuse)} >&2", "false"], [], refuse
                p.tasks[t] = task(p.dir, steps, outs, why, mode="inplace", native=run)
        projects.append(p)
    names = {p.meta["name"]: p for p in projects}
    for p in projects:
        pj = p.meta["pj"]
        for k in ("dependencies", "devDependencies", "peerDependencies", "optionalDependencies"):
            for n, v in (pj.get(k) or {}).items():
                if n in names and names[n] is not p:
                    p.deps.add(names[n].key)
    cut_dev_cycles(ctx, projects, names)
    return projects


def cut_dev_cycles(ctx: Ctx, projects: list[Project], names: dict[str, Project]):
    """turbo refuses a package graph with a cycle, and pnpm workspaces may have them (nx: @nx/js dev-depends on @nx/esbuild, which
    depends on @nx/js).  Only the dev-dependencies that are part of a cycle are left out: others are often build tools.  A build
    may still read a package that was left out, and no key would show it, so the project runs uncached"""
    by_key = {p.key: p for p in projects}

    def reach(start: str) -> set[str]:
        seen, todo = {start}, [start]
        while todo:
            new = {d for d in by_key[todo.pop()].deps if d in by_key} - seen
            seen |= new
            todo += new
        return seen

    reaches = {p.key: reach(p.key) for p in projects}         # of the whole graph, so the result does not depend on the order
    for p in projects:
        pj = p.meta["pj"]
        hard = {n for k in ("dependencies", "peerDependencies", "optionalDependencies") for n in pj.get(k) or {}}
        cut = sorted(n for n in pj.get("devDependencies") or {}
                     if n in names and n not in hard and names[n] is not p and p.key in reaches[names[n].key])
        if not cut:
            continue
        p.deps -= {names[n].key for n in cut}
        why = f"dev-dependency cycle with {', '.join(cut)}: not built first, and not in this project's key"
        ctx.warnings.append(f"{p.slug or p.meta['name']}: {why}")
        for t in p.tasks.values():
            t["uncached"] = t["uncached"] or why
    for p in projects:
        if any(p.key in reach(d) for d in p.deps if d in by_key):
            ctx.warnings.append(f"{p.slug or p.meta['name']}: is in a dependency cycle that is not only dev-dependencies: turbo refuses to run it")


# ------------------------------------------------------------------------------------------------- render
DEP_TASKS = {"build": ["^build"], "bundle": ["^build", "build"], "test": ["build", "^build"], "lint": []}


def uniq_slugs(projects: list[Project]):
    seen: dict[str, int] = {}
    for p in sorted(projects, key=lambda x: (x.slug, x.ident)):
        n = seen.get(p.slug, 0)
        seen[p.slug] = n + 1
        if n:
            p.slug = f"{p.slug}-{sha256_text(p.ident)[:6]}"
            p.pkg = f"@tt-cache/{p.slug}"


def closure(p: Project, by_key) -> list[Project]:
    seen, todo = {}, list(p.deps)
    while todo:
        q = by_key.get(todo.pop())
        if q and q.key not in seen and q is not p:
            seen[q.key] = q
            todo += list(q.deps)
    return sorted(seen.values(), key=lambda x: x.slug)


def check_outputs(ctx: Ctx, projects: list[Project]):
    """output policy at gen time: repo-relative, no secret names, never an owned (tracked) file, no collisions"""
    owners: dict[str, tuple[str, str]] = {}
    for p in projects:
        for t, v in p.tasks.items():
            for g in v["outputs"]:
                if os.path.isabs(g) or ".." in g.split("/") or "." in g.split("/"):
                    ctx.errors.append(f"{p.slug}#{t}: output {g!r} is not a clean repo-relative path")
                    continue
                if is_secret(glob_prefix(g) + "/x") or any(is_secret(c + "/x") for c in g.split("/")[:-1]) \
                        or (not any(c in g for c in "*?") and is_secret(g)):
                    ctx.errors.append(f"{p.slug}#{t}: output {g!r} matches the secret policy - refusing to cache it")
                    continue
                pre = glob_prefix(g)
                hit = ctx.tracked_under(pre) if any(c in g for c in "*?") else ([g] if ctx.is_tracked(g) else [])
                rx = glob_re(g)
                hit = [h for h in hit if rx.fullmatch(h)]
                if hit:
                    ctx.errors.append(f"{p.slug}#{t}: output {g!r} matches git-tracked (owned) file {hit[0]}")
    allg = [(p, t, g) for p in projects for t, v in p.tasks.items() for g in v["outputs"]]
    seen = set()
    for i, (p, t, g) in enumerate(allg):
        a = glob_prefix(g)
        for q, u, h in allg[i + 1:]:
            if q is p:
                continue                                      # tasks of one project may legitimately share a dir (build/bundle)
            b = glob_prefix(h)
            if a == b or a.startswith(b + "/") or b.startswith(a + "/"):
                key = tuple(sorted([(p.slug, a), (q.slug, b)]))
                if key not in seen:
                    seen.add(key)
                    ctx.errors.append(f"ambiguous output ownership: {p.slug}#{t} ({g}) and {q.slug}#{u} ({h}) write to the same "
                                      f"directory; give each project its own output path (OutputPath/BaseIntermediateOutputPath, "
                                      f"outDir, ...) - tt-cache will not stage two projects into one place")


def task_deps(p: Project, t: str, by_key) -> list[tuple[Project, str]]:
    """every task whose products (or presence) task `t` of `p` depends on, transitively through projects"""
    res = []
    if t in ("build", "bundle", "test"):
        res += [(q, "build") for q in closure(p, by_key) if "build" in q.tasks]
    if t in ("bundle", "test") and "build" in p.tasks:
        res.append((p, "build"))
    res += [(by_key[k], pt) for k, pt in p.task_links.get(t, []) if k in by_key and pt in by_key[k].tasks]
    return res


def has_output_secret(path: Path) -> bool:
    """a config-like file (CONTENT_SCAN_EXTS, <= 1 MiB) whose content the capture policy would refuse (private key, token)"""
    if not path.name.lower().endswith(CONTENT_SCAN_EXTS):
        return False
    try:
        if path.stat().st_size > CONTENT_SCAN_MAX:
            return False
        txt = path.read_bytes().decode("utf-8", "replace")
    except OSError:
        return False
    return any(rx.search(txt) for rx in OUTPUT_CONTENT)


def find_secrets(root: Path, rel: str, recursive: bool = True, skip: tuple[str, ...] = (), content: bool = False) -> list[str]:
    """secret-policy files (and secret directories) below `rel` (repo-relative; '' = repo root); build products / caches pruned.
    A `.npmrc` counts only when it carries an auth token; `.env.example` / `credentials.ts` are ordinary inputs.  With `content`,
    also config-like files whose content carries a private key / token (`has_output_secret`): a build copying them is refused."""
    base = root / rel if rel not in ("", ".") else root
    hits: list[str] = []
    if not base.is_dir():
        return hits
    for dp, dns, fns in os.walk(base):
        reld = os.path.relpath(dp, root).replace(os.sep, "/")
        reld = "" if reld == "." else reld
        keep = []
        for d in sorted(dns):
            if d.lower() in SECRET_DIRS:
                hits.append(f"{reld}/{d}/".lstrip("/"))
            elif d not in SKIP_DIRS and d not in skip:
                keep.append(d)
        dns[:] = keep if recursive else []
        for f in sorted(fns):
            r = f"{reld}/{f}".lstrip("/")
            if is_secret_file(r, root / r) or (content and has_output_secret(root / r)):
                hits.append(r)
    return hits


def expand_spec(root: Path, spec: str) -> list[str]:
    """secret-policy files that a DECLARED MSBuild Include (glob, repo-relative) matches on disk right now"""
    pre = glob_prefix(spec)
    if not any(c in spec for c in "*?"):
        return [spec] if (root / spec).is_file() and is_secret_file(spec, root / spec) else []
    rx, hits = glob_re(spec), []
    for dp, dns, fns in os.walk(root / pre if pre else root):
        dns[:] = sorted(d for d in dns if d not in (".git", "node_modules", GEN_DIR))
        for f in sorted(fns):
            r = os.path.relpath(Path(dp) / f, root).replace(os.sep, "/")
            if rx.fullmatch(r) and is_secret_file(r, root / r):
                hits.append(r)
    return hits


def refused_captures(gen: Path) -> dict[str, str]:
    """{slug: reason} for builds of this run whose outputs were refused at capture (tt-cache-stage)"""
    out = {}
    d = gen / LOCAL / "state" / "refused"
    for f in sorted(d.glob("*")) if d.is_dir() else []:
        out[f.name.rsplit(".", 1)[0]] = f.read_text("utf-8").strip()
    return out


# ------------------------------------------------------------------------------------------------ remembered refusals
# A capture refused at run time (a secret in the outputs that no preflight rule foresaw) is remembered in state/refusals.json,
# keyed by the task's OWN input hash (the file hashes Turbo reports for it, without its dependencies' hashes - an edit in a
# dependency does not change what the task copies).  The next `tt-cache run` asks Turbo for those hashes (--dry=json, only when there is
# something remembered), and a task whose inputs are unchanged runs uncached with its consumers in the FIRST pass: no refusal, no
# second turbo pass.  An edit to the task's own inputs forgets it (it may have been fixed) and costs one retry, which re-records it.
REFUSALS = "refusals.json"


def input_digest(t: dict) -> str:
    return sha256_text(json.dumps({"inputs": t.get("inputs", {}), "ext": t.get("hashOfExternalDependencies", "")}, sort_keys=True))


def dry_tasks(dry: Path) -> dict[str, dict]:
    try:
        return {t["taskId"]: t for t in json.loads(dry.read_text("utf-8")).get("tasks", [])}
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        return {}


def slug_of(tid: str) -> tuple[str, str]:
    pkg, _, task = tid.partition("#")
    return pkg.split("/", 1)[-1], task


def recall(root: Path, dry: Path) -> int:
    """state/recalled.json = {slug: why} for remembered refusals whose task inputs are unchanged (read by taint_run)"""
    gen = root / GEN_DIR
    mem = load_json(gen / LOCAL / "state" / REFUSALS)
    tasks = dry_tasks(dry)
    out = {}
    for tid, e in sorted(mem.items()):
        t = tasks.get(tid)
        if t is not None and isinstance(e, dict) and e.get("inputs") == input_digest(t):
            out[slug_of(tid)[0]] = str(e.get("why", "refused"))
    (gen / LOCAL / "state").mkdir(parents=True, exist_ok=True)
    write_if_changed(gen / LOCAL / "state" / "recalled.json", jdump(out))
    for slug, why in out.items():
        print(f"tt-cache: remembered refusal, runs uncached up front: {slug}: {why}", file=sys.stderr)
    return 0


def memorize(root: Path, dry: Path) -> int:
    """record this run's refused captures with their tasks' own input hash (state/refusals.json survives runs)"""
    gen = root / GEN_DIR
    mem = load_json(gen / LOCAL / "state" / REFUSALS)
    tasks = dry_tasks(dry)
    d = gen / LOCAL / "state" / "refused"
    for f in sorted(d.glob("*")) if d.is_dir() else []:
        slug, _, task = f.name.rpartition(".")
        tid = next((k for k in tasks if slug_of(k) == (slug, task)), None)
        if tid is None:
            continue
        mem[tid] = {"inputs": input_digest(tasks[tid]), "why": f.read_text("utf-8").strip()}
    write_if_changed(gen / LOCAL / "state" / REFUSALS, jdump(dict(sorted(mem.items()))))
    return 0


def load_json(p: Path) -> dict:
    try:
        v = json.loads(p.read_text("utf-8"))
        return v if isinstance(v, dict) else {}
    except (OSError, ValueError):
        return {}


def recalled_refusals(gen: Path) -> dict[str, str]:
    return load_json(gen / LOCAL / "state" / "recalled.json")


# ------------------------------------------------------------------------------------------------ local developer mode (.NET solution)
# On a developer machine a solution build keeps the bin/ and obj/ that are there (made by tt-cache or by a plain `dotnet build`): MSBuild
# skips what is up to date, and the compile cache is asked only where MSBuild would run Csc.  Such a build depends on files no key
# covers, so its task (and every consumer) is `cache: false` for the run: never read from, saved to or uploaded to the Turbo cache.
# A tree without an earlier build runs exactly as in CI.  CI (also a read-only fork job), TT_CACHE_OFF=1 (tt-cache verify) and TT_CACHE_DEV=0
# never use it.  Decided ONCE per `tt-cache run` (bin/tt-cache deletes state/dev.json first): the second pass after a refusal must not take the
# first pass's own output for an earlier build.
CI_VARS = ("CI", "TF_BUILD", "GITHUB_ACTIONS", "JENKINS_URL", "TEAMCITY_VERSION")
DEV_WHY = ("developer mode: existing bin/ and obj/ are kept and MSBuild builds incrementally, so the result is never cached "
           "(TT_CACHE_DEV=0: build from clean outputs, as CI does)")
STAMP_RE = re.compile(r"AssemblyInformationalVersion(?:Attribute)?\(\"[^\"]*\+([0-9a-f]{40})\"\)")


def in_ci(env) -> bool:
    return any(env.get(v, "").strip().lower() not in ("", "0", "false") for v in CI_VARS)


def dev_allowed(env) -> bool:
    return env.get("TT_CACHE_DEV") != "0" and env.get("TT_CACHE_OFF") != "1" and not in_ci(env)


def mark_protected(gen: Path, env):
    """state/protect-tracked: a solution build of this run must not let the compiler write a git-tracked file (dncache.py prepare).
    Every local run, with or without the cache and an earlier build.  Not in CI, whose checkout is disposable, and not in the private
    copy `tt-cache verify` rebuilds in, where every file was just added to a new index (TT_CACHE_VERIFY_COPY)"""
    f = gen / LOCAL / "state" / "protect-tracked"
    f.unlink(missing_ok=True)
    if not in_ci(env) and env.get("TT_CACHE_VERIFY_COPY") != "1":
        f.parent.mkdir(parents=True, exist_ok=True)
        f.write_text("")


def existing_build(root: Path, pr: dict, ledger: dict) -> bool:
    """an earlier build of this solution is on disk: anything in a project's obj/<cfg>/<tfm> (a restore alone writes only to obj/
    itself), or an output tt-cache did not put there (outputs tt-cache placed from its own artifact are tt-cache's, and are cleaned as in CI)"""
    def walk(d: str):
        for dp, _, fns in os.walk(root / d):
            for f in fns:
                yield os.path.relpath(os.path.join(dp, f), root).replace(os.sep, "/")
    if any(next(walk(d), None) is not None for d in pr.get("intermediates", [])):
        return True
    for g in (pr.get("outputs") or {}).get("build", []):
        for rel in walk(glob_prefix(g)):
            e = ledger.get(rel)
            try:
                st = os.lstat(root / rel)
            except OSError:
                continue
            if not isinstance(e, dict) or (e.get("ino"), e.get("size"), e.get("mtime_ns")) != (st.st_ino, st.st_size, st.st_mtime_ns):
                return True
    return False


def stamped_with_head(root: Path, pr: dict) -> bool:
    """most AssemblyInfo files of the existing build carry the CURRENT commit: a plain `dotnet build` made it at this commit"""
    head = (sh(["git", "rev-parse", "HEAD"], cwd=root) or "").strip()
    if not head:
        return False
    yes = no = 0
    for d in pr.get("intermediates", []):
        for f in (root / d).glob("*.AssemblyInfo.*"):
            try:
                txt = f.read_text("utf-8", "replace")
            except OSError:
                continue
            if "AssemblyInformationalVersion" in txt:
                m = STAMP_RE.search(txt)
                if m and m.group(1) == head:
                    yes += 1
                else:
                    no += 1
    return yes > no


def dev_builds(root: Path, projs: dict) -> dict[str, dict]:
    """{slug: {"stamped": bool}} of the solution builds that run in developer mode in this `tt-cache run` (state/dev.json)"""
    gen = root / GEN_DIR
    f = gen / LOCAL / "state" / "dev.json"
    if f.is_file():
        return load_json(f)
    out: dict[str, dict] = {}
    if dev_allowed(os.environ):
        ledger = None
        for slug, pr in projs.items():
            if pr.get("dirs") and "build" in pr["tasks"] and (pr.get("modes") or {}).get("build") == "inplace":
                ledger = load_json(gen / LOCAL / "state" / "created.json") if ledger is None else ledger
                if existing_build(root, pr, ledger):
                    out[slug] = {"stamped": stamped_with_head(root, pr)}
    f.parent.mkdir(parents=True, exist_ok=True)
    write_if_changed(f, jdump(out))
    return out


# ------------------------------------------------------------------------------------------------ <include> documentation comments
# `/// <include file="../docs/api.xml" path="..."/>` makes the compiler read a file that no project file names, wherever it is.  Which
# files those are depends on the sources, and an edited source does not make the generated graph stale: so `tt-cache run` looks for them
# before every cache lookup and writes their digests to state/docs/<slug>.json, an input of the task.  A task stays cacheable only if
# every include leads to a git-visible file of the checkout; otherwise it runs uncached, with its consumers, and says why.
def checkout_files(root: Path) -> set[str]:
    """git-visible regular files (submodules included), or every file outside git"""
    vis = git_visible(root)
    if vis is None:
        return {os.path.relpath(os.path.join(dp, f), root).replace(os.sep, "/") for dp, dns, fns in os.walk(root)
                for dns[:] in [[d for d in dns if d not in SKIP_DIRS]] for f in fns}
    links = [x.partition("\t")[2] for x in (sh(["git", "ls-files", "-z", "-s"], cwd=root) or "").split("\0") if x.startswith("160000 ")]
    return vis | {f"{d}/{f}" for d in links if (root / d / ".git").exists() for f in checkout_files(root / d)}


def doc_includes(root: Path, projs: dict, generated: set[str]) -> tuple[dict[str, dict], dict[str, list[str]], dict[str, str]]:
    """({slug: state/docs content}, {slug: the obj/ dirs whose documentation MSBuild cannot see is out of date}, {slug: why it cannot
    be cached}) for the dotnet projects.  generated: those whose build was refused for an include in a generated source"""
    dot = {s: pr for s, pr in projs.items() if pr["lang"] == "dotnet"}
    if not dot:
        return {}, {}, {}
    files = checkout_files(root)
    sfx = tuple({*docinclude.SUFFIXES, *(x for pr in dot.values() for x in pr.get("sourceSuffixes", []) if x)})
    bare = any("" in pr.get("sourceSuffixes", []) for pr in dot.values())
    odd: dict[str, str] = {}
    # source with includes -> (its file names, its sha256).  A name is read as if the source had a CodePage that is not UTF-8: any import,
    # also one outside the checkout, a target during the build, or a property from the environment can set one, and then a name with a
    # character beyond ASCII is another one (names() in docinclude.py).  That costs the hits of such names, never a wrong key
    found: dict[str, tuple[list, str]] = {}
    for f in sorted(files):
        if f.lower().endswith(sfx) or bare and "." not in f.rsplit("/", 1)[-1]:
            try:
                data = (root / f).read_bytes()
            except OSError:
                continue
            if ns := docinclude.names(data, page=True):
                found[f] = (ns, hashlib.sha256(data).hexdigest())
            elif docinclude.generated(data):                      # EmbedAllSources puts it into the pdb: tt-cache-stage must not take it
                odd[f] = hashlib.sha256(data).hexdigest()         # for a generated source whose encoding is unknown
    top = os.path.realpath(root)
    nested: dict[str, list] = {}
    digests: dict[str, str] = {}

    def problem(rel: str) -> str | None:
        """why a file that exists cannot be in the key (None: it is in `digests` now)"""
        if rel in digests:
            return None
        real = os.path.relpath(os.path.realpath(root / rel), top).replace(os.sep, "/")
        if rel not in files or real not in files:
            return "which git does not track"
        if is_secret_file(rel, root / rel) or is_secret_file(real) or has_output_secret(root / rel) \
                or rel.rsplit("/", 1)[-1].lower() in NEVER_INPUT:
            return "which matches the secret policy"
        try:
            data = (root / rel).read_bytes()
        except OSError:
            return "which cannot be read"
        digests[rel], nested[rel] = hashlib.sha256(data).hexdigest(), docinclude.names(data, source=False)
        return None

    def under(f: str, d: str) -> bool:
        return d in ("", ".") or f.startswith(d + "/")

    own: dict[str, dict] = {}
    whys: dict[str, str] = {}
    for slug, pr in dot.items():
        dirs = pr.get("dirs") or [pr["dir"]]
        trees = dirs + [x[:-3] for x in pr["sharedInputs"] if x.endswith("/**")]
        shared = set(pr["sharedInputs"])
        mine = [f for f in [*found, *odd] if pr.get("unresolvedInclude") or f in shared or any(under(f, d) for d in trees)]
        srcs = [f for f in mine if f in found]
        read: dict[str, str] = {}
        bad: dict[str, None] = {}
        built: set[str] = set(dirs if slug in generated else ())
        for src in srcs:
            homes = [d for d in dirs if under(src, d)] or dirs    # the projects that compile it: any of them for a linked source
            built.update(homes)
            if src.lower().endswith(docinclude.GENERATED):
                bad[f"{src} (the compiler reads a source generated from it)"] = None
                continue
            todo, seen = [(src, found[src][0])], set()
            while todo:
                at, ns = todo.pop()
                for n in ns:
                    if n is None:
                        bad[f"{at} (its file name cannot be read from the text)"] = None
                        continue
                    if os.path.isabs(n):
                        bad[f"{at} (reads {n}, an absolute path)"] = None
                        continue
                    def cand(d):
                        return os.path.normpath(os.path.join("" if d == "." else d, n)).replace(os.sep, "/")
                    first = cand(os.path.dirname(at))             # next to the file wins; then the project directory
                    look = [first] if os.path.isfile(root / first) else list(dict.fromkeys(cand(d) for d in [*homes, *dirs]))
                    must = set(look[:1]) if look == [first] else {cand(d) for d in homes}
                    for c in look:
                        if os.path.isfile(root / c):
                            why = "which is outside the checkout" if c.startswith("../") else problem(c)
                        elif c in must:
                            why = "which does not exist before the build"
                        else:
                            continue                              # another project's directory: not where this include looks
                        if why:
                            bad[f"{at} (reads {n}, {why})"] = None
                        elif c not in seen:
                            seen.add(c)
                            read[c] = digests[c]
                            todo.append((c, nested[c]))
        own[slug] = {"files": read, "sources": {f: found[f][1] if f in found else odd[f] for f in mine},
                     "obj": {rjoin(d, "obj") for d in built}
                     | {i for i in pr.get("intermediates", []) if built and (any(under(i, d) for d in built) or not any(under(i, d) for d in dirs))}}
        if bad:
            whys[slug] = (f"<include> documentation comment(s) in {'; '.join(list(bad)[:3])}{'; ...' if len(bad) > 3 else ''}: "
                          f"the compiler may read files that no key covers")
    out, obj = {}, {}
    for slug, pr in dot.items():                                  # a standalone build compiles its project references too
        parts = [own[s] for s in [slug, *pr.get("closure", [])] if s in own]
        out[slug] = {k: dict(sorted(kv for x in parts for kv in x[k].items())) for k in ("files", "sources")}
        obj[slug] = sorted({d for x in parts for d in x["obj"]})
    return out, obj, whys


def write_doc_state(gen: Path, state: dict[str, dict], obj: dict[str, list[str]]):
    d = gen / "state" / "docs"
    write_if_changed(gen / LOCAL / "state" / "docobj.json", jdump(obj))      # no task input: only where crates/tt-cache-stage/src/docs.rs looks
    for slug, v in state.items():
        write_if_changed(d / f"{slug}.json", jdump(v))
    for f in d.glob("*") if d.is_dir() else []:
        if f.stem not in state:
            f.unlink()


def taint_run(root: Path) -> int:
    """SECRETS ARE NEVER CACHED: the local-config policy at `tt-cache run` time, before any cache read or write.

    A build can read a `.env` and bake its VALUE into its outputs; the key can neither hash it (secrets never reach the cache) nor
    know whether the build read it.  So a task whose input tree holds a secret-policy file is run uncached - and every consumer of
    it (closure, links) too.  This is decided from what is on THIS machine when `tt-cache run` starts, never at `tt-cache gen` time: the generated
    files are identical on a dev box with a `.env.local` and on CI without one (`tt-cache gen --check` stays deterministic).
    Covered: files added after `tt-cache gen`; secret files in the project tree / parent dirs / shared input trees; files that a
    project's MSBuild AdditionalFiles/Content/None/Compile/EmbeddedResource items DECLARE (also outside the project dir); a `.npmrc`
    with an auth token.  Writes state/uncached.json and state/run.turbo.json (turbo.json + `cache: false`) - the latter is what
    `tt-cache run` hands to turbo with --root-turbo-json."""
    gen = root / GEN_DIR
    man = json.loads((gen / "manifest.json").read_text("utf-8"))
    projs = man["projects"]
    direct: dict[str, str] = {}
    refused = refused_captures(gen)
    recalled = recalled_refusals(gen)
    dev = dev_builds(root, projs)
    mark_protected(gen, os.environ)
    # as `tt-cache gen` checked them, but with today's content: a credential added since makes the file a secret again
    public = {f for f in man.get("publicEnv", []) if not (root / f).is_symlink() and env_credential(root / f) is None}
    docs, obj, doc_why = doc_includes(root, projs, {s for s, w in [*recalled.items(), *refused.items()] if "<include>" in w})
    write_doc_state(gen, docs, obj)
    for slug, pr in projs.items():
        if not pr["tasks"]:
            continue
        skip = tuple(n for n in pr.get("excludes", []) if not any(c in n for c in "*?"))
        hits = []
        for d in pr.get("dirs") or [pr["dir"]]:                 # a solution build: every project it builds
            hits += find_secrets(root, "" if d == "." else d, True, skip, content=True)
            up = d
            while up not in ("", "."):                          # parents' own files (dotenv-style lookups walk upwards)
                up = os.path.dirname(up) or "."
                hits += find_secrets(root, up, False)
        for sh_ in pr["sharedInputs"]:
            if sh_.endswith("/**"):
                hits += find_secrets(root, sh_[:-3], True)
            elif (root / sh_).is_file() and is_secret_file(sh_, root / sh_):
                hits.append(sh_)
        for spec in pr.get("declared", []):
            hits += expand_spec(root, spec)
        if pr.get("unresolvedInclude"):
            hits += find_secrets(root, "", True)                # an Include we could not resolve may point anywhere
        allowed = set(man.get("secretFiles", [])) | public     # secrets = "exclude" overrides: kept out of the cache instead
        hits = sorted(set(h for h in hits if h not in allowed))
        why = []
        if hits:
            why.append(f"local config / secret-policy file(s) in its input tree ({', '.join(hits[:3])}{' ...' if len(hits) > 3 else ''}): "
                       f"the build may read and bake them into its outputs, the key can neither hash nor track them")
        if slug in doc_why:
            why.append(doc_why[slug])
        if slug in refused:
            why.append(f"its outputs were refused: {refused[slug]}")
        elif slug in recalled:
            why.append(f"its outputs were refused in an earlier run with the same inputs: {recalled[slug]}")
        if why:
            direct[slug] = "; ".join(why)

    def with_consumers(tainted: dict[str, str]) -> dict[str, str]:
        tainted = dict(tainted)
        changed = True
        while changed:
            changed = False
            for slug, pr in projs.items():
                if slug in tainted:
                    continue
                src = next((q for q in list(pr.get("closure", [])) + list(pr.get("links", [])) if q in tainted), None)
                if src:
                    tainted[slug] = f"depends on {src}, which is uncached (its hash would not change when it reruns)"
                    changed = True
        return tainted
    native = with_consumers(direct)
    for slug in dev:
        direct[slug] = f"{direct[slug]}; {DEV_WHY}" if slug in direct else DEV_WHY
    tainted = with_consumers(direct)
    unc: dict[str, str] = {}
    for slug, why in tainted.items():
        for t in projs[slug]["tasks"]:
            if slug in direct or t != "lint":
                unc[f"{projs[slug]['package']}#{t}"] = why
    (gen / LOCAL / "state").mkdir(parents=True, exist_ok=True)
    uj, rj = gen / LOCAL / "state" / "uncached.json", gen / LOCAL / "state" / "run.turbo.json"
    for slug, pr in sorted(projs.items()):                    # what `tt-cache gen` already refused
        for reason, ts in group_by_reason(pr.get("uncached", {})).items():
            print(f"UNCACHED: {slug} ({', '.join(ts)}): {reason}", file=sys.stderr)
    if not unc:
        uj.unlink(missing_ok=True)
        rj.unlink(missing_ok=True)
        return 0
    tj = json.loads((gen / "turbo.json").read_text("utf-8"))
    full_env = {projs[slug]["package"] for slug in native}
    for tid in unc:
        if tid in tj["tasks"]:
            # a task that is uncached only because of developer mode keeps the environment of a cached run: a variable that reaches
            # MSBuild in one run and not in the next would make existing outputs out of date
            tj["tasks"][tid].update(cache=False, **({"passThroughEnv": ["*"]} if tid.partition("#")[0] in full_env else {}))
    write_if_changed(uj, jdump(dict(sorted(unc.items()))))
    write_if_changed(rj, jdump(tj))
    for slug, why in sorted(tainted.items()):
        ts = sorted(t for t in projs[slug]["tasks"] if f"{projs[slug]['package']}#{t}" in unc)
        print(f"UNCACHED: {slug} ({', '.join(ts)}){', runs natively' if slug in native else ''}: {why}", file=sys.stderr)
    return 0


# ------------------------------------------------------------------------------------------------ clean-checkout write boundary
# The correctness boundary is CI's clean checkout: keys cover git-visible files, so a run may only WRITE the shared cache when
# the tree holds nothing else.  Any untracked or git-ignored file outside tt-cache's own dirs (.turboturbo, .turbo, node_modules that
# tt-cache's pnpm install owns) and the build's declared outputs disables cache writes for that run (reads stay on).  Locally: warning.
CLEAN_SHOW = 10
RESTORE_STATE = ("project.assets.json", "project.nuget.cache", "*.nuget.dgspec.json", "*.nuget.g.props", "*.nuget.g.targets")


def unclean_paths(root: Path, outputs: list[str]) -> list[str] | None:
    """untracked + git-ignored paths (git status --ignored, files listed one by one) outside tt-cache's dirs and the declared outputs;
    None when git cannot tell (then the tree is NOT known to be clean)"""
    try:
        r = subprocess.run(["git", "-C", str(root), "status", "--porcelain=v1", "-z", "--ignored=traditional", "--untracked-files=all",
                            "--", ".", f":(exclude){GEN_DIR}", ":(exclude,glob)**/node_modules/**", ":(exclude,glob)**/.turbo/**"],
                           capture_output=True, timeout=120, env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")})
    except (OSError, subprocess.TimeoutExpired):
        return None
    if r.returncode != 0:
        return None
    pre = sh(["git", "rev-parse", "--show-prefix"], cwd=root)   # porcelain paths are relative to the git top, outputs to the tt-cache root
    if pre is None:
        return None
    pre = pre.strip()
    declared = glob_matcher(outputs)
    res = []
    for e in r.stdout.decode("utf-8", "replace").split("\0"):
        if e[:3] not in ("?? ", "!! "):
            continue
        rel = e[3:][len(pre):] if e[3:].startswith(pre) else e[3:]
        if not declared(rel):
            res.append(rel)
    return sorted(res)


def pnpm_store_in(root: Path) -> str | None:
    """the resolved pnpm package store (`pnpm store path`, e.g. <root>/.pnpm-store/v10) when it lies inside the checkout, relative
    to the tt-cache root: the install's own content-addressed state, not a build input. Only that directory is exempt."""
    out = sh(["pnpm", "store", "path"], cwd=root, timeout=30)
    if not out or not out.strip():
        return None
    try:
        rel = Path(out.strip().splitlines()[-1]).resolve().relative_to(root.resolve())
    except ValueError:
        return None
    return rel.as_posix() if rel.parts else None


def clean_check(root: Path) -> int:
    """state/clean.json = {"clean": bool, "paths": [first N], "count": n, "writes": bool}; exit 10 when this run must not write"""
    gen = root / GEN_DIR
    man = load_json(gen / "manifest.json")
    projs = (man.get("projects") or {}).values()
    outs = sorted({g for pr in projs for gs in (pr.get("outputs") or {}).values() for g in gs if not g.startswith("!")}
                  | {rjoin(d, "obj", n) for pr in projs if pr.get("lang") == "dotnet"         # what tt-cache's own in-place restore
                     for d in (pr.get("dirs") or [pr.get("dir", ".")]) for n in RESTORE_STATE})    # leaves (a 2nd tt-cache run)
    store = pnpm_store_in(root) if any(pr.get("lang") == "js" for pr in projs) else None
    if store:
        outs.append(store + "/**")
    wants = os.environ.get("TT_CACHE_WRITE") == "1"
    if not wants:                                               # a developer build keeps obj/ on purpose: nothing to warn about
        dev = load_json(gen / LOCAL / "state" / "dev.json")
        outs += [f"{d}/**" for slug, pr in (man.get("projects") or {}).items() if slug in dev for d in pr.get("intermediates", [])]
    bad = unclean_paths(root, outs)
    clean = bad == []
    (gen / LOCAL / "state").mkdir(parents=True, exist_ok=True)
    write_if_changed(gen / LOCAL / "state" / "clean.json", jdump({"clean": clean, "count": len(bad or []), "paths": (bad or [])[:CLEAN_SHOW],
                                                        "wanted": wants, "writes": wants and clean}))
    if clean:
        return 0
    what = ("git could not list the tree" if bad is None else
            f"{len(bad)} untracked / git-ignored file(s) outside the declared outputs: "
            + ", ".join(bad[:CLEAN_SHOW]) + (" ..." if len(bad) > CLEAN_SHOW else ""))
    if wants:
        print(f"tt-cache: cache WRITES DISABLED for this run (reads stay on): the checkout is not clean: {what}. Keys only cover "
              f"git-visible files, so only a clean checkout may write the shared cache.", file=sys.stderr)
        return 10
    print(f"tt-cache: warning: the checkout is not clean ({what}); a build that reads such a file may differ from what its key says. "
          f"CI would not write the cache from this tree.", file=sys.stderr)
    return 0


def new_refusals(gen: Path) -> list[str]:
    """refusals (state/refused/<slug>.<task>) of tasks that were NOT already uncached in this pass - neither at run time
    (state/uncached.json) nor statically by `tt-cache gen` (manifest `uncached`): only those need a retry, an uncached task hands off
    run-locally"""
    unc = set(load_json(gen / LOCAL / "state" / "uncached.json"))
    man = load_json(gen / "manifest.json")
    for pr in (man.get("projects") or {}).values():
        unc |= {f"{pr['package']}#{t}" for t in (pr.get("uncached") or {})}
    d = gen / LOCAL / "state" / "refused"
    out = []
    for n in sorted(os.listdir(d)) if d.is_dir() else []:
        slug, _, t = n.rpartition(".")
        if f"@tt-cache/{slug}#{t}" not in unc:
            out.append(n)
    return out


def group_by_reason(d: dict[str, str]) -> dict[str, list[str]]:
    out: dict[str, list[str]] = {}
    for t, why in sorted(d.items()):
        out.setdefault(why, []).append(t)
    return out


def propagate_uncached(ctx: Ctx, projects: list[Project]):
    """Turbo reruns a `cache:false` task but keeps its HASH, so a cacheable consumer would restore a stale result.  Every
    transitive consumer of an uncached task is therefore uncached too."""
    by_key = {p.key: p for p in projects}
    changed = True
    while changed:
        changed = False
        for p in projects:
            for t, v in p.tasks.items():
                if v["uncached"]:
                    continue
                for q, qt in task_deps(p, t, by_key):
                    if q.tasks[qt]["uncached"]:
                        v["uncached"] = f"depends on uncached {q.slug}#{qt} (its hash would not change when it reruns)"
                        ctx.warnings.append(f"{p.slug}#{t}: uncached: {v['uncached']}")
                        changed = True
                        break


def restore_list(p: Project, t: str, by_key) -> list[list]:
    """the producers whose OUTPUTS this task reads at their real paths: declared links, and for js the workspace dependencies'
    builds (node_modules links resolve to the real tree).  Other languages build their project references from source.  A dotnet
    test on a solution build reads its own bin/ from that build ([slug, task, [globs]]: only those files are placed)."""
    if p.tasks[t].get("slnRestore"):
        return [p.tasks[t]["slnRestore"]]
    res = []
    for q, qt in task_deps(p, t, by_key):
        if not q.tasks[qt].get("outputs"):
            continue
        if q.key in p.meta.get("dev_links", ()):
            continue
        if (q.key, qt) in p.task_links.get(t, []) or (p.lang == "js" and q.lang == "js"):
            res.append([q.slug, qt])
    return [list(x) for x in dict.fromkeys(tuple(r) for r in res)]


def finalize(projects: list[Project]):
    """the producers whose outputs each task reads at their real paths (placed there from validated artifacts by tt-cache-stage)"""
    by_key = {p.key: p for p in projects}
    for p in projects:
        for t, v in p.tasks.items():
            v["restores"] = restore_list(p, t, by_key)


EXT_SKIP = {"node_modules", ".git", "obj", "bin", GEN_DIR, ".turbo", ".venv", "target", "__pycache__"}


def ext_membership(root: Path, ext: dict[str, list[str]]) -> dict[str, str]:
    """membership of the directories that external MSBuild globs (Compile Include="..\\Shared\\**\\*.cs") pull sources from: a NEW
    file under such a directory changes the project's inputs without touching any graph file, so it is tracked here"""
    out = {}
    visible = git_visible(root) if ext else None
    for d, sfx in sorted(ext.items()):
        names, base = [], root / d
        for dp, dns, fns in os.walk(base):
            dns[:] = sorted(x for x in dns if x not in EXT_SKIP)          # `Shared/.generated` is matched by `Shared/**` too
            names += [os.path.relpath(Path(dp) / f, root).replace(os.sep, "/") for f in fns if "*" in sfx or Path(f).suffix.lower() in sfx]
        if visible is not None:              # git-ignored files (a local build's wwwroot/dist) are no sources, as for Turbo's inputs
            names = [n for n in names if n in visible]
        out[f"ext:{d}"] = sha256_text("\n".join(sorted(names)))[:16]
    return out


def git_visible(root: Path) -> set[str] | None:
    """tracked + untracked-not-ignored files under `root` (relative), or None outside git / on failure (then nothing is filtered)"""
    try:
        r = subprocess.run(["git", "-C", str(root), "ls-files", "-z", "-c", "-o", "--exclude-standard"], capture_output=True,
                           timeout=60, env={k: v for k, v in os.environ.items() if not k.startswith("GIT_")})
    except (OSError, subprocess.TimeoutExpired):
        return None
    return set(filter(None, r.stdout.decode("utf-8", "replace").split("\0"))) if r.returncode == 0 else None


def fold_ext(projects: list[Project]) -> dict[str, list[str]]:
    """external source directories of all projects, descendants folded into the topmost ancestor"""
    raw: dict[str, set[str]] = {}
    for p in projects:
        for d, sfx in (p.meta.get("ext") or {}).items():
            raw.setdefault(d, set()).update(sfx)
    out: dict[str, set[str]] = {}
    for d in sorted(raw, key=lambda x: (x.count("/"), x)):
        top = next((a for a in out if d == a or a == "." or d.startswith(a + "/")), None)
        out.setdefault(top or d, set()).update(raw[d])
    return {d: sorted(v) for d, v in sorted(out.items())}


def graph_files(root: Path, ext: dict[str, list[str]] | None = None) -> dict[str, str]:
    """files whose content (or, for lockfiles, mere presence) decides what `tt-cache gen` derives.  Cheap: stat + hash."""
    content = {"Cargo.toml", "rust-toolchain", "rust-toolchain.toml", "pyproject.toml", "package.json", "pnpm-workspace.yaml",
               "tsconfig.json", "tsconfig.base.json", "global.json", "NuGet.config", "nuget.config", "NuGet.Config",
               "Directory.Build.props", "Directory.Build.targets", "Directory.Packages.props", "Directory.Build.rsp",
               "turboturbo.toml", ".python-version", ".nvmrc", ".node-version"}
    # a solution decides solution mode's members, its .slnf and the test tasks: a project added to the .sln must make the graph
    # stale (it changes no .csproj)
    suffix = (".csproj", ".fsproj", ".vbproj", ".props", ".targets", ".sln", ".slnx", ".slnf")
    nuget = {"nuget.config"}
    present = {"Cargo.lock", "uv.lock", "packages.lock.json", "pnpm-lock.yaml"}
    out: dict[str, str] = {}
    for dp, dns, fns in os.walk(root):
        rel_dp = os.path.relpath(dp, root).replace(os.sep, "/")
        dns[:] = sorted(d for d in dns if d not in SKIP_DIRS and not d.startswith("."))
        cands = [(f, True) for f in fns if f in content or f.endswith(suffix) or f.lower() in nuget
                 or (f.startswith("tsconfig") and f.endswith(".json")) or f in ("pytest.ini", "tox.ini", "setup.cfg")] \
            + [(f, False) for f in fns if f in present or f == "build.rs"]
        for sub in (".cargo/config.toml", ".cargo/config"):
            if os.path.isfile(os.path.join(dp, sub)):
                cands.append((sub, True))
        for f, hashed in cands:
            rel = (f if rel_dp == "." else f"{rel_dp}/{f}")
            if f.lower() in nuget:                            # may carry credentials: only the sanitized form is hashed
                out[rel] = sha256_text(sanitized_nuget(Path(dp) / f))[:16]
            else:
                out[rel] = sha256_file(Path(dp) / f)[:16] if hashed else "present"
    # tracked files under a crate's target/ make it an input (rust_root_excludes); asked from git: the walk above prunes bin/, dist/ ...
    for f in (sh(["git", "ls-files", "-z", "--", ":(glob)**/target/**"], cwd=root) or "").split("\0"):
        parts = f.split("/")
        for i in (i for i, x in enumerate(parts[:-1]) if x == "target"):
            if (root.joinpath(*parts[:i]) / "Cargo.toml").is_file():
                out["/".join(parts[:i + 1])] = "tracked"
    out.update(ext_membership(root, ext or {}))
    return dict(sorted(out.items()))


def render(ctx: Ctx, projects: list[Project]) -> dict[str, str]:
    files: dict[str, str] = {}
    by_key = {p.key: p for p in projects}
    root_pj = {}
    if (ctx.root / "package.json").is_file():
        root_pj = json.loads((ctx.root / "package.json").read_text("utf-8"))
    pm = root_pj.get("packageManager")
    if pm and not str(pm).startswith("pnpm@"):         # the generated root is a pnpm workspace whatever the repo's JS uses (yarn, npm)
        ctx.report.append(f"root packageManager is {pm}: the generated root (turbo only) uses pnpm")
        pm = None
    if not pm:
        v = (os.environ.get("TT_CACHE_PNPM_VERSION") or sh(["pnpm", "--version"], timeout=20) or "10.0.0").strip()
        pm = f"pnpm@{v}"
        ctx.report.append(f"no root packageManager field; generated root pins {pm} (TT_CACHE_PNPM_VERSION or the local pnpm: "
                          f"machine dependent - add `packageManager` to the root package.json to make it a project decision)")
    files["package.json"] = jdump({"name": "turboturbo-root", "private": True, "packageManager": pm,
                                   "devDependencies": {"turbo": TURBO_VERSION}})
    files["pnpm-workspace.yaml"] = 'packages:\n  - "pkgs/*"\n'
    files[".gitignore"] = "node_modules/\n.turbo/\nstate/\nout/\nwork/\nshared/\n.dncache/\n"
    files[".gitattributes"] = "* linguist-generated=true\n"      # data only: no executable source lives in a tracked repo path
    tasks: dict[str, dict] = {"build": {"dependsOn": ["^build"], "outputs": []},
                              "bundle": {"dependsOn": ["^build", "build"], "outputs": []},
                              "test": {"dependsOn": ["build", "^build"], "outputs": []},
                              "lint": {"outputs": []}}
    for p in sorted(projects, key=lambda x: x.slug):
        deps = sorted(by_key[k].pkg for k in p.deps if k in by_key)
        restores = {t: v["restores"] for t, v in p.tasks.items()}
        files[f"pkgs/{p.slug}/package.json"] = jdump({
            "name": p.pkg, "version": "0.0.0", "private": True,
            "description": f"generated wrapper for {p.lang} project {p.ident}",
            "dependencies": {d: "workspace:*" for d in deps},
            "scripts": {t: wrap(p, t, v) for t, v in sorted(p.tasks.items())},
            "tt": {"lang": p.lang, "dir": p.dir, "outputs": {t: list(dict.fromkeys(v["outputs"])) for t, v in sorted(p.tasks.items())},
                   **({"optional": opt} if (opt := {t: v["optional"] for t, v in sorted(p.tasks.items()) if v.get("optional")}) else {}),
                   "modes": {t: v["mode"] for t, v in sorted(p.tasks.items())},
                   "cwd": {t: v["cwd"] or "." for t, v in sorted(p.tasks.items())},
                   "steps": {t: v["steps"] for t, v in sorted(p.tasks.items())},
                   "shared": {t: v["shared"] for t, v in sorted(p.tasks.items()) if v["shared"]},
                   "restores": dict(sorted(restores.items())),
                   "native": {t: v["native"] for t, v in sorted(p.tasks.items())},
                   "uncached": {t: v["uncached"] for t, v in sorted(p.tasks.items()) if v["uncached"]},
                   **({"secretSources": {t: p.meta["secretSources"] for t in sorted(p.tasks) if p.tasks[t]["outputs"]}}
                      if p.meta.get("secretSources") else {})}})
        own = [o for tv in p.tasks.values() for o in tv["outputs"]]    # no task may hash any task's products
        for t, v in p.tasks.items():
            if p.meta.get("dirs"):                                     # a solution build: the union of its projects' trees
                inputs = solution_inputs(p.meta["dirs"], p.excludes, own)
            else:
                inputs = dir_inputs(p, own, ctx)
            # overridden secret files (secrets = "exclude"): never hashed raw; a sanitized digest is in state/fp/<slug>.json
            inputs += [f"!{ref(f)}" for f in p.meta.get("secretFiles", [])]
            for s in p.shared_inputs:
                inputs += shared_ref(s, ctx, p.lang)
            # the key covers the wrapper (commands, outputs, restores) and the per-task toolchain state, which also carries the
            # version (sha256) of the staging code that lives in the tt-cache install
            inputs += ["package.json", f"$TURBO_ROOT$/state/fp/{p.slug}.json"]
            if p.lang == "js":
                inputs.append(f"$TURBO_ROOT$/state/locks/{p.slug}.slice")
            if p.lang == "dotnet":
                inputs.append(f"$TURBO_ROOT$/state/docs/{p.slug}.json")
            extra = [f"{by_key[k].pkg}#{pt}" for k, pt in p.task_links.get(t, [])]
            ent = {"dependsOn": DEP_TASKS[t] + extra, "inputs": inputs, "outputs": [f"out/{t}/**"],
                   "env": ENV_BY_LANG[{"py": "python"}.get(p.lang, p.lang)]}
            if v["uncached"]:
                ent["cache"] = False
            tasks[f"{p.pkg}#{t}"] = ent
    tj = {"$schema": "https://turborepo.com/schema.json", "envMode": "strict", "ui": "stream",
          "globalEnv": GLOBAL_ENV, "globalPassThroughEnv": PASS_THROUGH, "tasks": tasks}
    files["turbo.json"] = jdump(tj)
    man = {"generator": "tt-cache gen", "ttVersion": tt_version(), "turbo": TURBO_VERSION, **({"secretFiles": ctx.secret_files} if ctx.secret_files else {}),
           **({"publicEnv": ctx.public_env} if ctx.public_env else {}),
           # the proof that tt-cache wrote a filter: a later `tt-cache gen` deletes one it no longer needs only if it is still exactly this file
           **({"solutionFilters": {f: sha256_text(t) for f, t in sorted(ctx.extra_files.items())}} if ctx.extra_files else {}),
           "projects": {p.slug: {"lang": p.lang, "dir": p.dir, "cwd": p.meta.get("cwd", p.dir), "file": p.meta.get("file"),
                                 "package": p.pkg,
                                 "deps": sorted(by_key[k].slug for k in p.deps if k in by_key),
                                 "links": sorted({by_key[k].slug for ts in p.task_links.values() for k, _ in ts}),
                                 "tasks": sorted(p.tasks), "closure": [q.slug for q in closure(p, by_key)],
                                 "sharedInputs": p.shared_inputs, "nuget": p.meta.get("nuget", []),
                                 "excludes": p.excludes, "declared": p.meta.get("declared", []),
                                 **({"dirs": p.meta["dirs"]} if p.meta.get("dirs") else {}),
                                 **({"intermediates": p.meta["intermediates"]} if p.meta.get("intermediates") else {}),
                                 **({"lockPaths": p.meta["lockPaths"]} if p.meta.get("lockPaths") else {}),
                                 **({"assemblies": p.meta["assemblies"]} if p.meta.get("assemblies") else {}),
                                 **({"sourceSuffixes": p.meta["sourceSuffixes"]} if p.meta.get("sourceSuffixes") else {}),
                                 **({"pathKeyed": True} if p.meta.get("pathKeyed") else {}),
                                 **({"secretFiles": p.meta["secretFiles"]} if p.meta.get("secretFiles") else {}),
                                 **({"overrides": p.meta["overrides"]} if p.meta.get("overrides") else {}),
                                 "restores": {t: v["restores"] for t, v in sorted(p.tasks.items()) if v["restores"]},
                                 "unresolvedInclude": bool(p.meta.get("unresolvedInclude")),
                                 "modes": {t: v["mode"] for t, v in sorted(p.tasks.items())},
                                 "uncached": {t: v["uncached"] for t, v in sorted(p.tasks.items()) if v["uncached"]},
                                 "outputs": {t: list(dict.fromkeys(v["outputs"])) for t, v in p.tasks.items()}}
                        for p in sorted(projects, key=lambda x: x.slug)},
           "locks": {"pnpm": [f for f in ("pnpm-lock.yaml",) if (ctx.root / f).is_file()],
                     "uv": sorted({p.meta["uvlock"] for p in projects if p.lang == "py" and p.meta.get("uvlock")}),
                     "nuget": sorted(ctx.rel(f) for f in ctx.walk(names={"packages.lock.json"}))},
           "langs": sorted({p.lang for p in projects}),
           "ext": fold_ext(projects),
           "graph": graph_files(ctx.root, fold_ext(projects)),
           "notDerivable": sorted(set(ctx.report)), "suggestions": sorted(set(ctx.suggest)),
           "warnings": sorted(set(ctx.warnings))}
    man["graphSha"] = sha256_text(json.dumps(man["graph"], sort_keys=True))
    files["manifest.json"] = jdump(man)
    return files


def tt_version() -> str:
    """the generator + staging + policy code that wrote the manifest: `tt-cache run` refuses a manifest from another tt-cache (an upgrade
    must regenerate, so an override the new tt-cache treats differently - or rejects - is never silently kept)"""
    return sha256_text("\0".join([stage_version(), *(x.read_text("utf-8") for x in (Path(__file__).resolve(), LAYOUT_FILE))]))[:16]


@functools.lru_cache(maxsize=None)
def stage_version() -> str:
    """the staging code (and the secret policy it embeds) is part of every key through state/fp/<slug>.json"""
    code = subprocess.run([str(TT), "stage", "version"], stdout=subprocess.PIPE, text=True, check=True).stdout
    return sha256_text("\0".join([code, *(x.read_text("utf-8") for x in (DOCINCLUDE_FILE, POLICY_FILE, REDIRECT_PROPS, LOCK_TARGETS))]))[:16]


def wrap(p: Project, t: str, v: dict) -> str:
    """one call into the tt-cache install ($TT_CACHE_HOME, exported by bin/tt-cache; unset = fail closed): preflight, placement, the steps from the
    `tt` section of this file, capture (see crates/tt-cache-stage)"""
    return f'"${{TT_CACHE_HOME:?run through bin/tt-cache}}/bin/tt-cache" stage ../.. run {p.slug} {t}'


def jdump(o) -> str:
    return json.dumps(o, indent=2, sort_keys=False) + "\n"


# ------------------------------------------------------------------------------------------ fingerprints (tt-cache run)
# Written into .turboturbo/state/ by `tt-cache run` immediately before turbo runs (never hand-edited, not generated config, so
# not part of --check) and listed as `inputs` of exactly the tasks they concern:
#   state/fp/<slug>.json      platform + the toolchain AS RESOLVED IN THAT PROJECT'S OWN DIRECTORY (rust-toolchain,
#                             global.json, .python-version, uv's interpreter choice) + sanitized NuGet.config digest
#   state/locks/<slug>.slice  js only: the pnpm-lock.yaml entries that package can reach
#   state/docs/<slug>.json    dotnet only: the XML files its <include> documentation comments read (doc_includes, after the install)
_probe_memo: dict = {}


def _v(cmd, cwd):
    k = (tuple(cmd), str(cwd))
    if k not in _probe_memo:
        out = sh(cmd, cwd=cwd, timeout=30)
        _probe_memo[k] = out.strip() if out and out.strip() else "absent"
    return _probe_memo[k]


_PNPM_LOCK = threading.Lock()


def probe(lang: str, cwd: Path) -> dict:
    first = lambda s: s.splitlines()[0] if s else s
    if lang == "js":
        with _PNPM_LOCK:                               # never several pnpm processes from tt-cache at once (pnpm/corepack caches)
            pnpm = first(_v(["pnpm", "--version"], cwd))
        return {"node": first(_v(["node", "--version"], cwd)), "pnpm": pnpm}
    if lang == "rust":
        return {"rustc": " ".join(_v(["rustc", "-vV"], cwd).split()), "cargo": first(_v(["cargo", "--version"], cwd))}
    if lang == "dotnet":
        sdk = first(_v(["dotnet", "--version"], cwd))
        return {"dotnet-sdk": sdk, "workloads": dotnet_workloads(sdk, str(cwd)), "android-sdk": android_sdk()}
    if lang == "py":
        py = first(_v(["uv", "python", "find"], cwd))
        return {"uv": first(_v(["uv", "--version"], cwd)),
                "python": " ".join(_v([py if py != "absent" else "python3", "-c",
                                      "import sys;print(sys.implementation.name, sys.version)"], cwd).split())}
    return {}


_WL_LOCK = threading.Lock()
_WL: dict[str, str] = {}


def dotnet_workloads(sdk: str, cwd: str) -> str:
    """installed workloads + manifest versions of this SDK (maui-android ...): they decide what a net*-android build produces.
    SDK-global, so probed once per SDK version and not per project"""
    with _WL_LOCK:
        if sdk not in _WL:
            out = _v(["dotnet", "workload", "list"], Path(cwd))
            rows = []
            for ln in out.splitlines():
                ln = " ".join(ln.split())
                if ln.lower().startswith("workload version"):
                    rows.append(ln)
                elif ln and not ln.startswith(("-", "Installed Workload", "Use `dotnet")) and re.match(r"[a-z0-9-]+ \S+/\S+", ln):
                    rows.append(ln)
            _WL[sdk] = "; ".join(rows) or "none"
        return _WL[sdk]


def android_sdk() -> str:
    """the Android SDK a .NET Android build resolves (AndroidSdkDirectory, else ANDROID_HOME / ANDROID_SDK_ROOT): installed platforms,
    build-tools and the platform-tools revision.  Not the path: a CI agent and a workstation with the same packages agree"""
    d = next((os.environ[k] for k in ("AndroidSdkDirectory", "ANDROID_HOME", "ANDROID_SDK_ROOT") if os.environ.get(k)), None)
    if not d or not os.path.isdir(d):
        return "absent"
    part = []
    for sub in ("platforms", "build-tools"):
        try:
            part.append(f"{sub}=" + ",".join(sorted(os.listdir(os.path.join(d, sub)))))
        except OSError:
            part.append(f"{sub}=none")
    try:
        rev = re.search(r"Pkg\.Revision\s*=\s*(\S+)", Path(d, "platform-tools", "source.properties").read_text("utf-8"))
        part.append("platform-tools=" + (rev.group(1) if rev else "?"))
    except OSError:
        part.append("platform-tools=none")
    try:
        jv = re.search(r'JAVA_VERSION="([^"]+)"', Path(os.environ.get("JAVA_HOME", ""), "release").read_text("utf-8"))
        part.append("jdk=" + (jv.group(1) if jv else "?"))
    except OSError:
        part.append("jdk=none")
    return "; ".join(part)


def write_if_changed(path: Path, text: str) -> bool:
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.exists() and path.read_text("utf-8", "surrogateescape") == text:      # (a damaged file is not UTF-8: rewritten)
        return False                                   # keep mtime stable when nothing changed
    path.write_text(text, "utf-8")
    return True


def write_fingerprints(root: Path) -> list[str]:
    gen = root / GEN_DIR
    man = json.loads((gen / "manifest.json").read_text("utf-8"))
    libc = platform.libc_ver()
    plat = {"system": platform.system(), "machine": platform.machine(), "libc": f"{libc[0]}-{libc[1]}"}
    lock = (root / "pnpm-lock.yaml").read_text("utf-8") if (root / "pnpm-lock.yaml").is_file() else None
    msgs, keep = [], set()
    projs = man["projects"]
    public_env = {f: sha256_bytes(root / f) for f in man.get("publicEnv", [])}
    with concurrent.futures.ThreadPoolExecutor(8) as ex:
        # probe where (and with the environment) the build runs: rust builds in the cargo workspace root, not in the member dir
        futs = {slug: ex.submit(probe, pr["lang"], root / pr.get("cwd", pr["dir"])) for slug, pr in projs.items()}
    for slug, pr in projs.items():
        fp = {"platform": plat, "tools": futs[slug].result(), "stage": stage_version()}
        if pr["lang"] == "dotnet":
            fp["nuget-sanitized"] = nuget_fp(root, pr.get("nuget", []))
        if pr.get("pathKeyed"):                                 # outputs embed the absolute checkout path (no PathMap)
            fp["checkout"] = str(root)
        if pr.get("secretFiles"):
            fp["secret-files"] = {f: "present" if (root / f).is_file() else "absent" for f in pr["secretFiles"]}   # path-only
        if public_env:
            fp["public-env"] = public_env
        path = gen / "state" / "fp" / f"{slug}.json"
        old = json.loads(path.read_text("utf-8")) if path.exists() else None
        if write_if_changed(path, jdump(fp)) and old is not None:
            for k, v in fp["tools"].items():
                if old.get("tools", {}).get(k) != v:
                    msgs.append(f"toolchain changed for {slug}: {k}: {old.get('tools', {}).get(k)!r} -> {v!r} "
                                f"(its tasks will miss)")
            if old.get("stage") != fp["stage"]:
                msgs.append(f"staging code changed for {slug} (its tasks will miss)")
            if old.get("nuget-sanitized") != fp.get("nuget-sanitized"):
                msgs.append(f"NuGet.config (sanitized) changed for {slug}")
        keep.add(f"fp/{slug}.json")
        if pr["lang"] == "js":
            dirs = [pr["dir"]] + [projs[c]["dir"] for c in pr["closure"] if projs[c]["lang"] == "js"]
            text = slice_pnpm_lock(lock, dirs) if lock else "no pnpm-lock.yaml\n"
            write_if_changed(gen / "state" / "locks" / f"{slug}.slice", text)
            keep.add(f"locks/{slug}.slice")
    for sub in ("fp", "locks"):
        d = gen / "state" / sub
        for f in d.glob("*") if d.is_dir() else []:
            if f"{sub}/{f.name}" not in keep:
                f.unlink()
    return msgs


KEY_MATERIAL_EXTS = (".pem", ".key", ".pfx", ".p12")   # the whole file is the secret: its presence is all a key may carry


def is_key_file(rel: str) -> bool:
    """secrets = "exclude" takes pure key files only (keyed path-only); anything else holding a secret is uncached"""
    return rel.lower().endswith(KEY_MATERIAL_EXTS)


# ------------------------------------------------------------------------------------------ pnpm lock of the root
def pnpm_lock(ctx: Ctx, files: dict[str, str], seed: bool = True) -> str | None:
    """.turboturbo/pnpm-lock.yaml, resolved by pnpm itself (root `packageManager` pins the version).  Seeded with the
    committed lockfile so an unchanged workspace needs no registry access and reproduces it byte for byte."""
    with tempfile.TemporaryDirectory(prefix="tt-gen-") as td:
        for rp, c in files.items():
            if rp in ("manifest.json", "turbo.json", "pnpm-lock.yaml"):
                continue
            (Path(td) / rp).parent.mkdir(parents=True, exist_ok=True)
            (Path(td) / rp).write_text(c, "utf-8")
        cur = ctx.root / GEN_DIR / "pnpm-lock.yaml"
        if seed and cur.is_file():
            shutil.copy(cur, Path(td) / "pnpm-lock.yaml")
        env = dict(os.environ, CI="")
        r = None
        try:
            r = subprocess.run(["pnpm", "install", "--lockfile-only", "--no-frozen-lockfile", "--ignore-scripts",
                                "--prefer-offline"], cwd=td, capture_output=True, text=True, timeout=120, env=env)
        except (OSError, subprocess.TimeoutExpired):
            pass
        lf = Path(td) / "pnpm-lock.yaml"
        if r is None or r.returncode != 0 or not lf.is_file():
            ctx.errors.append(f"could not resolve {GEN_DIR}/pnpm-lock.yaml with pnpm: "
                              f"{(r.stderr if r else 'timeout').strip()[:300]}")
            return None
        return lf.read_text("utf-8")


# ----------------------------------------------------------------------------------------------- driver
def generate(ctx: Ctx, with_lock: bool = True) -> dict[str, str]:
    projects = discover_js(ctx) + discover_rust(ctx) + discover_dotnet(ctx) + discover_python(ctx)
    uniq_slugs(projects)
    ctx.public_env = load_public_env(ctx)
    apply_overrides(ctx, projects)
    projects = apply_solution(ctx, projects)
    uniq_slugs(projects)
    apply_links(ctx, projects)
    spread_secret_files(ctx, projects)
    suggest_links(ctx, projects)
    check_outputs(ctx, projects)
    propagate_uncached(ctx, projects)
    finalize(projects)
    files = render(ctx, projects)
    files.update(ctx.extra_files)
    if with_lock and not ctx.errors:
        lock = pnpm_lock(ctx, files)
        if lock is not None:
            files["pnpm-lock.yaml"] = lock
    return files


# what pnpm and turbo read in .turboturbo/ and in each wrapper: such a file changes the graph even when tt-cache did not write it
GRAPH_FILES = {"package.json", "turbo.json", "turbo.jsonc", "pnpm-workspace.yaml", "pnpm-lock.yaml", ".npmrc", ".pnpmfile.cjs", ".pnpmfile.mjs"}


def recorded_filters(base: Path) -> dict[str, str]:
    """{solution filter: sha256} the manifest on disk says tt-cache wrote; {} when it cannot tell (damaged, or from an older tt-cache)"""
    try:
        v = json.loads((base / "manifest.json").read_text("utf-8")).get("solutionFilters")
    except (OSError, ValueError, AttributeError):
        return {}
    return v if isinstance(v, dict) else {}


def written_by_tt(rel: str, data: bytes, filters: dict[str, str]) -> bool:
    """a file `tt-cache gen` wrote earlier: the wrapper of a project that is gone (its `tt` section tells), or another solution's filter.  A
    filter looks the same when somebody made it by hand, so only the manifest's record of exactly these bytes counts"""
    if rel.endswith(".slnf"):
        return rel in filters and filters[rel] == hashlib.sha256(data).hexdigest()
    try:
        v = json.loads(data.decode("utf-8"))
    except ValueError:
        return False
    if not isinstance(v, dict):
        return False
    return bool(re.fullmatch(r"pkgs/[^/]+/package\.json", rel)) and isinstance(v.get("tt"), dict) and str(v.get("name", "")).startswith(
        ("@tt-cache/", "@tt/"))         # "@tt/": written before the command was renamed


def existing(ctx: Ctx, files) -> tuple[dict[str, str], list[str]]:
    """(the generated files on disk: those in `files` plus stale ones tt-cache wrote earlier, the paths of all other files).  Other files are
    not tt-cache's: never read as text, never deleted"""
    base = ctx.root / GEN_DIR
    out, other, filters = {}, [], recorded_filters(base)
    if base.is_dir():
        for dp, dns, fns in os.walk(base):
            dns[:] = [d for d in dns if d not in ("node_modules", ".turbo", "state", "out", "work", "shared", ".out", ".dncache")
                      and not (d == "vendor" and Path(dp) == base)]   # .turboturbo/vendor/: a vendored tt-cache, not generated
            for f in fns:
                rp = os.path.relpath(Path(dp) / f, base).replace(os.sep, "/")
                data = None
                if rp in files or rp.endswith((".slnf", "/package.json")):
                    try:
                        data = (Path(dp) / f).read_bytes()
                    except OSError:
                        data = b"" if rp in files else None
                if data is not None and (rp in files or written_by_tt(rp, data, filters)):
                    # damaged content is a difference, not a crash
                    out[rp] = data.decode("utf-8", "surrogateescape").replace("\r\n", "\n").replace("\r", "\n")
                else:
                    other.append(rp)
    return out, sorted(other)


def unexpected(other: list[str]) -> list[str]:
    """prints the files in .turboturbo/ that are not tt-cache's (a stray file, a renamed cache directory); returns a drift line for each one
    that pnpm or turbo reads.  tt-cache leaves them all alone"""
    graph = [f for f in other if f.rsplit("/", 1)[-1] in GRAPH_FILES and re.fullmatch(r"(pkgs/[^/]+/)?[^/]+", f)]
    tops: dict[str, int] = {}
    for f in other:
        if f not in graph:
            k = f if f.count("/") == 0 else "/".join(f.split("/")[:2 if f.startswith("pkgs/") else 1]) + "/"
            tops[k] = tops.get(k, 0) + 1
    if tops:
        names = [k + (f" ({n} files)" if n > 1 else "") for k, n in sorted(tops.items())]
        print(f"tt-cache: not generated by tt-cache, left alone in {GEN_DIR}/: {', '.join(names[:5])}{' ...' if len(names) > 5 else ''}", file=sys.stderr)
    return [f"  unexpected: {f} (not written by tt-cache, but pnpm or turbo reads it: move or delete it yourself)" for f in graph]


def _lenient(files: dict[str, str]) -> dict[str, str]:
    """manifest.json minus the graph-input hashes (they exist for tt-cache run's fast path, not as generated content)"""
    out = dict(files)
    if "manifest.json" in out:
        try:
            m = json.loads(out["manifest.json"])
            assert isinstance(m, dict)
        except (ValueError, AssertionError):
            return out                                              # damaged: differs as it is
        m.pop("graph", None)
        m.pop("graphSha", None)
        out["manifest.json"] = jdump(m)
    return out


def drift(files: dict[str, str], cur: dict[str, str]) -> list[str]:
    files, cur = _lenient(files), _lenient(cur)
    return sorted([f"  changed: {f}" for f in files if f in cur and cur[f] != files[f]]
                  + [f"  missing: {f}" for f in files if f not in cur] + [f"  stale:   {f}" for f in cur if f not in files])


def verify(root: Path) -> int:
    """`tt-cache run` calls this before any cache lookup.  Cheap path: the graph-input fingerprint recorded in manifest.json still
    matches the files.  Otherwise (a new parent Directory.Packages.props, an edited import, a new project...) re-derive for
    real and compare with the committed output: only a real difference refuses the run."""
    mp = root / GEN_DIR / "manifest.json"
    if not mp.is_file():
        print(f"tt-cache: {GEN_DIR}/manifest.json missing: run `tt-cache gen`", file=sys.stderr)
        return 1
    man = json.loads(mp.read_text("utf-8"))
    if man.get("ttVersion") != tt_version():          # BEFORE the fast path: another tt-cache may read the same inputs differently
        print(f"tt-cache: {GEN_DIR}/ was generated by another tt-cache version ({man.get('ttVersion') or 'unversioned'}, this tt-cache is "
              f"{tt_version()}): run `tt-cache gen`", file=sys.stderr)
        return 1
    cur = graph_files(root, man.get("ext") or {})
    sha = sha256_text(json.dumps(cur, sort_keys=True))
    if sha == man.get("graphSha"):
        return 0
    ok = root / GEN_DIR / LOCAL / "state" / "graph-verified.json"
    try:
        seen = json.loads(ok.read_text("utf-8"))
    except (OSError, ValueError):
        seen = []
    if sha in seen:
        return 0
    changed = sorted({k for k in set(cur) | set(man.get("graph", {})) if cur.get(k) != man.get("graph", {}).get(k)})
    print(f"tt-cache: graph inputs changed since `tt-cache gen` ({', '.join(changed[:6])}{' ...' if len(changed) > 6 else ''}); "
          f"re-deriving to compare ...", file=sys.stderr)
    ctx = Ctx(root)
    files = generate(ctx)
    if not ctx.errors:
        cur, other = existing(ctx, files)
        d = drift(files, cur) + unexpected(other)
    if ctx.errors:
        print("tt-cache: generation errors:\n  " + "\n  ".join(ctx.errors), file=sys.stderr)
        return 1
    if d:
        print("tt-cache: generated files are STALE for the current sources (run `tt-cache gen`, or TT_CACHE_AUTO_GEN=1 tt-cache run ...):\n"
              + "\n".join(d), file=sys.stderr)
        return 1
    write_if_changed(ok, json.dumps((seen + [sha])[-20:]) + "\n")
    print("tt-cache: graph re-verified: generated files still match the sources", file=sys.stderr)
    return 0


def main(argv):
    root, check, cmd = Path.cwd(), False, "gen"
    a = list(argv)
    while a:
        x = a.pop(0)
        if x == "--root":
            root = Path(a.pop(0))
        elif x == "--check":
            check = True
        elif x in ("fingerprint", "verify", "taint", "prerun", "new-refusals", "clean-check"):
            cmd = x
        elif x in ("recall", "memorize"):
            cmd = x
            dry = Path(a.pop(0))
        else:
            print(f"tt-cache gen: unknown argument {x}", file=sys.stderr)
            return 2
    if cmd == "fingerprint":
        for m in write_fingerprints(root.resolve()):
            print(f"tt-cache: {m}", file=sys.stderr)
        return 0
    if cmd == "verify":
        return verify(root.resolve())
    if cmd == "taint":
        return taint_run(root.resolve())
    if cmd == "clean-check":
        return clean_check(root.resolve())
    if cmd == "new-refusals":
        for n in new_refusals(root.resolve() / GEN_DIR):
            print(n)
        return 0
    if cmd == "recall":
        recall(root.resolve(), dry)
        return taint_run(root.resolve())
    if cmd == "memorize":
        return memorize(root.resolve(), dry)
    if cmd == "prerun":                                # tt-cache run, before anything else: the graph is up to date
        if verify(root.resolve()):
            if os.environ.get("TT_CACHE_AUTO_GEN") != "1":
                print("tt-cache run: refusing to run on a stale .turboturbo (run `tt-cache gen`, or TT_CACHE_AUTO_GEN=1)", file=sys.stderr)
                return 2
            print("tt-cache run: TT_CACHE_AUTO_GEN=1 -> regenerating the stale .turboturbo (review the diff!)", file=sys.stderr)
            if main(["--root", str(root)]):
                return 2
        return 0
    ctx = Ctx(root)
    files = generate(ctx)
    if ctx.errors:
        print("tt-cache gen: refusing to generate:\n  " + "\n  ".join(ctx.errors), file=sys.stderr)
        return 2
    cur, other = existing(ctx, files)
    extra = unexpected(other)
    if check:
        d = drift(files, cur) + extra
        fresh = pnpm_lock(ctx, files, seed=False)     # a lockfile seeded from the committed one cannot notice tampering
        if ctx.errors or fresh is None:               # a failed independent resolution is NOT "clean": nothing was verified
            print("tt-cache gen --check: the independent lockfile resolution FAILED, so pnpm-lock.yaml is not verified:\n  "
                  + "\n  ".join(ctx.errors or ["no result"]), file=sys.stderr)
            return 1
        if "pnpm-lock.yaml" in cur and fresh != cur["pnpm-lock.yaml"] and not any("pnpm-lock" in x for x in d):
            d.append("  changed: pnpm-lock.yaml (differs from a fresh resolution)")
        if d:
            print("tt-cache gen --check: generated files are out of date (run `tt-cache gen`):\n" + "\n".join(d), file=sys.stderr)
            return 1
        print(f"tt-cache gen --check: {GEN_DIR}/ is up to date ({len(files)} files)")
        return 0
    base = ctx.root / GEN_DIR
    for f in cur:
        if f not in files:
            (base / f).unlink()
            pd = (base / f).parent
            while pd != base and not any(pd.iterdir()):
                pd.rmdir()
                pd = pd.parent
    n = 0
    for f, c in files.items():
        if write_if_changed(base / f, c):
            n += 1
    m = json.loads(files["manifest.json"])
    (base / LOCAL / "state").mkdir(parents=True, exist_ok=True)
    (base / LOCAL / "state" / "graph-verified.json").unlink(missing_ok=True)
    print(f"tt-cache gen: {len(m['projects'])} projects ({', '.join(m['langs'])}); {n} file(s) written to {GEN_DIR}/")
    for w in m["warnings"] + [x.strip() for x in extra]:
        print(f"  warning: {w}", file=sys.stderr)
    for r in m["notDerivable"]:
        print(f"  not derivable from metadata: {r}")
    for s in m["suggestions"]:
        print(f"  suggestion: {s}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))

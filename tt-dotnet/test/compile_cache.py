"""What the tests need of the .NET compile cache: the commands that a generated build step calls, and the SDK's own files.  stdlib only."""
import json
import re
import subprocess
from pathlib import Path

TT = Path(__file__).resolve().parents[2]
PROGRAM = TT / "bin/tt-cache"
SOURCES = (TT / "tt-dotnet/TtCompileCache.cs", TT / "tt-dotnet/Native.cs")
LIBRARY, STAMP = "libtt_dncache_native.so", "tt-dncache-native.json"


def work(checkout: Path, project: str) -> Path:
    """the folder of the build task of a project"""
    return Path(checkout) / ".turboturbo/local/node_modules/pkgs" / project / "work/build"


def state(checkout: Path) -> Path:
    """what the compile cache leaves in a run"""
    return Path(checkout) / ".turboturbo/local/node_modules/state/dncache"


def prepare(checkout: Path, project: str, *options: str) -> list[str]:
    return [str(PROGRAM), "dotnet", "prepare", str(checkout), str(work(checkout, project)), *options]


def save_local(checkout: Path, project: str) -> list[str]:
    return [str(PROGRAM), "dotnet", "save-local", str(checkout), str(work(checkout, project))]


def counts(checkout: Path) -> dict:
    return json.loads(subprocess.run([str(PROGRAM), "dotnet", "counts", str(checkout)], check=True, capture_output=True, text=True).stdout)


def build_library(folder: Path) -> str | None:
    """why the native library was not built, or None"""
    r = subprocess.run([str(PROGRAM), "dotnet", "build-library", str(folder)], capture_output=True, text=True)
    return r.stderr if r.returncode else None


def references(sdk: Path) -> list[Path]:
    """the assemblies of this SDK's own runtime to compile against"""
    major = sdk.name.split(".")[0]
    packs = (sdk.parent.parent / "packs/Microsoft.NETCore.App.Ref").glob(f"{major}.*/ref/net{major}.0")
    return sorted(max(packs, key=lambda d: [int(x) for x in re.findall(r"\d+", d.parents[1].name)[:3]]).glob("*.dll"))

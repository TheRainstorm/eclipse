# Run only after the application's GitHub/tag and archive SHA-256 checks.
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile

archive, prefix, revision = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
root = archive.name.removesuffix(".tar.gz")
if not re.fullmatch(r"eclipse-linux-x86_64-v[0-9]+\.[0-9]+\.[0-9]+", root):
    raise ValueError("Unexpected Linux release filename")
stage = archive.parent / "unpacked"
stage.mkdir(mode=0o700)
seen = set()
total = 0
with tarfile.open(archive, "r:gz") as source:
    for member in source:
        parts = member.name.split("/")
        if (len(seen) >= 256 or not (member.isfile() or member.isdir())
                or parts[0] != root or any(
                    part in ("", ".", "..") or not re.fullmatch(r"[A-Za-z0-9._-]+", part)
                    for part in parts)):
            raise ValueError("Unexpected Linux package entry")
        if member.name in seen:
            raise ValueError("Duplicate Linux package entry")
        seen.add(member.name)
        total += member.size
        if total > 768 * 1024 * 1024:
            raise ValueError("Unpacked Linux package is too large")
        dest = stage.joinpath(*parts)
        if member.isdir():
            dest.mkdir(parents=True, exist_ok=True)
        else:
            dest.parent.mkdir(parents=True, exist_ok=True)
            with source.extractfile(member) as src, dest.open("xb") as dst:
                shutil.copyfileobj(src, dst)
package = stage / root
manifest = package / "version.json"
if manifest.stat().st_size > 64 * 1024:
    raise ValueError("Oversized Linux package manifest")
with manifest.open(encoding="utf-8") as file:
    meta = json.load(file)
if (meta.get("source_commit") != revision or meta.get("format_version") != 4
        or meta.get("target") != "x86_64-unknown-linux-gnu"):
    raise ValueError("Linux package does not match the verified release tag")
subprocess.run(
    [sys.executable, "-I", str(package / "install.py"), "--package", str(package), "--prefix", str(prefix)],
    check=True,
)

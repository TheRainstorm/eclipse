# Verify archive structure, manifest, and every file's SHA-256 before inspecting or installing.
import hashlib
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

mode = sys.argv[1]
archive = Path(sys.argv[2])
prefix = Path(sys.argv[3]) if len(sys.argv) > 3 and sys.argv[3] else None
expected_revision = sys.argv[4] if len(sys.argv) > 4 else ""
expected_version = sys.argv[5] if len(sys.argv) > 5 else ""

if mode not in ("inspect", "install"):
    raise ValueError(f"Unknown update mode: {mode}")

def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(65536):
            digest.update(chunk)
    return digest.hexdigest()

with tempfile.TemporaryDirectory(prefix="eclipse-update-unpack-") as tmp:
    stage = Path(tmp)
    seen = set()
    total = 0
    root = None
    with tarfile.open(archive, "r:gz") as source:
        for member in source:
            parts = member.name.split("/")
            if (len(seen) >= 256 or not (member.isfile() or member.isdir())
                    or any(
                        part in ("", ".", "..") or not re.fullmatch(r"[A-Za-z0-9._+-]+", part)
                        for part in parts)):
                raise ValueError("Unexpected Linux package entry")
            if root is None:
                root = parts[0]
                if not re.fullmatch(r"eclipse-linux-x86_64-[A-Za-z0-9._+-]+", root):
                    raise ValueError("Unexpected Linux package root directory")
            elif parts[0] != root:
                raise ValueError("Linux package must contain a single root directory")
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
    if root is None:
        raise ValueError("Empty Linux package archive")
    package = stage / root
    manifest = package / "version.json"
    if not manifest.is_file():
        raise ValueError("Missing Linux package manifest (version.json)")
    if manifest.stat().st_size > 64 * 1024:
        raise ValueError("Oversized Linux package manifest")
    with manifest.open(encoding="utf-8") as file:
        meta = json.load(file)
    source_commit = meta.get("source_commit", "")
    if (meta.get("format_version") != 4
            or meta.get("target") != "x86_64-unknown-linux-gnu"
            or not isinstance(source_commit, str)
            or not re.fullmatch(r"[0-9a-f]{40}", source_commit)):
        raise ValueError("Incompatible Linux package manifest")
    if expected_revision and source_commit != expected_revision:
        raise ValueError("Linux package commit does not match the verified release")
    client_version = meta.get("client_version") or ""
    if expected_version and client_version != expected_version:
        raise ValueError("Linux package version does not match the expected release")
    checksums = meta.get("sha256")
    if not isinstance(checksums, dict) or not checksums:
        raise ValueError("Missing Linux package file checksums")
    if "install.py" not in checksums or "eclipse" not in checksums:
        raise ValueError("Incomplete Linux package file checksums")
    for rel, want in checksums.items():
        if not isinstance(rel, str) or not isinstance(want, str) or not re.fullmatch(r"[0-9a-f]{64}", want):
            raise ValueError(f"Invalid checksum entry: {rel}")
        rel_parts = rel.split("/")
        if any(part in ("", ".", "..") or not re.fullmatch(r"[A-Za-z0-9._+-]+", part) for part in rel_parts):
            raise ValueError(f"Unsafe checksum path: {rel}")
        file_path = package.joinpath(*rel_parts)
        if not file_path.is_file():
            raise ValueError(f"Missing packaged file: {rel}")
        if sha256_file(file_path) != want:
            raise ValueError(f"Package file checksum mismatch: {rel}")
    if mode == "inspect":
        print(json.dumps({
            "client_version": str(client_version),
            "service_version": str(meta.get("service_version") or ""),
            "source_commit": source_commit,
            "built_at_utc": str(meta.get("built_at_utc") or ""),
            "file_count": len(checksums),
        }))
    else:
        if prefix is None:
            raise ValueError("Missing Linux installation prefix")
        subprocess.run(
            [sys.executable, "-I", str(package / "install.py"), "--package", str(package), "--prefix", str(prefix)],
            check=True,
        )

#!/usr/bin/env python3
"""Build independent controller resources. No desktop host lives here."""
import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "web-client"
OUTPUT = ROOT / "dist/web-client"
TARGET = "wasm32-unknown-unknown"
FILES = ("index.html", "style.css", "app.js", "input.js", "protocol.js")
WASM_VERSION = "0.2.129"


def build(bindgen):
    actual = subprocess.check_output([bindgen, "--version"], text=True).strip()
    if actual != f"wasm-bindgen {WASM_VERSION}":
        raise RuntimeError(f"wasm-bindgen-cli {WASM_VERSION} is required; found {actual}")
    subprocess.run(["cargo", "build", "--locked", "--release", "--target", TARGET,
                    "-p", "uu-web-protocol"], cwd=ROOT, check=True)
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT))
    wasm = Path(metadata["target_directory"]) / TARGET / "release/uu_web_protocol.wasm"
    OUTPUT.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".web-client-", dir=OUTPUT.parent) as temporary:
        stage=Path(temporary)
        generated=stage/"generated"
        subprocess.run([bindgen, "--target", "web", "--no-typescript",
                        "--out-dir", str(generated), str(wasm)], check=True)
        for name in FILES:
            shutil.copy2(SOURCE/name,stage/name)
        for name in ("uu_web_protocol.js","uu_web_protocol_bg.wasm"):
            if not (generated/name).is_file():
                raise RuntimeError("missing browser protocol artifact")
        # A public static package contains no account credentials or host configuration.
        payload=[*FILES,"generated/uu_web_protocol.js","generated/uu_web_protocol_bg.wasm"]
        manifest={name:hashlib.sha256((stage/name).read_bytes()).hexdigest() for name in payload}
        revision=subprocess.check_output(["git","rev-parse","HEAD"],cwd=ROOT,text=True).strip()
        (stage/"version.json").write_text(json.dumps({
            "source_commit":revision,
            "version":tomllib.loads((ROOT/"Cargo.toml").read_text())["workspace"]["package"]["version"],
            "sha256":manifest},indent=2)+"\n")
        if OUTPUT.exists():
            if OUTPUT.is_symlink() or not OUTPUT.is_dir():
                raise RuntimeError("web output is not a regular owned directory")
            # Only replace the files this build owns. Refuse unexpected content.
            known=set(payload)|{"version.json"}
            existing={p.relative_to(OUTPUT).as_posix() for p in OUTPUT.rglob("*") if p.is_file()}
            if not existing<=known:
                raise RuntimeError("web output contains unexpected files")
        OUTPUT.mkdir(exist_ok=True)
        (OUTPUT/"generated").mkdir(exist_ok=True)
        for name in [*payload,"version.json"]:
            shutil.copy2(stage/name, OUTPUT/name)
    print(json.dumps({"directory":str(OUTPUT),"source_commit":revision,"files":len(payload)}))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wasm-bindgen",default=shutil.which("wasm-bindgen"))
    args=parser.parse_args()
    if not args.wasm_bindgen:
        parser.error("install wasm-bindgen-cli "+WASM_VERSION+" or pass its path")
    build(args.wasm_bindgen)


if __name__=="__main__":
    main()

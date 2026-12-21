#!/usr/bin/env python3
"""Build the userspace Tailscale component and collect its Go license texts."""
from pathlib import Path
import os
import subprocess

ROOT = Path(__file__).resolve().parent
ARCH = {"x86_64": "amd64", "aarch64": "arm64"}
# No upload of application-node diagnostics. The installed system client
# keeps its own settings. Use the same build tags to collect linked licenses.
TAGS = "-tags=ts_omit_logtail"


def notices(env):
    def output(*args):
        return subprocess.check_output(["go", *args], cwd=ROOT, env=env, text=True, encoding="utf-8").strip()

    linked = output("list", "-mod=readonly", TAGS, "-deps", "-f",
                    '{{with .Module}}{{.Path}}{{"\\t"}}{{.Version}}{{"\\t"}}{{.Dir}}{{end}}', ".")
    modules = {tuple(line.split("\t")) for line in linked.splitlines() if line}
    modules.add(("Go runtime", output("env", "GOVERSION"), output("env", "GOROOT")))
    result = ["", "Eclipse Tailscale component", "https://github.com/tailscale/tailscale"]
    for module, version, location in sorted(modules):
        if not version:
            continue  # the application module
        files = sorted(p for p in Path(location).iterdir() if p.is_file()
                       and p.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")))
        if not files:
            raise RuntimeError(f"Missing license for {module} {version}")
        result.extend(["", f"{module} {version}"])
        for file in files:
            result.append(file.read_text(encoding="utf-8").strip())
    return "\n".join(result) + "\n"


def build(directory, target):
    arch, _, platform, *_ = target.split("-")
    if platform not in ("linux", "windows") or arch not in ARCH:
        raise ValueError(f"Unsupported Tailscale target {target}")
    name = "eclipse-tailnet.exe" if platform == "windows" else "eclipse-tailnet"
    env = dict(os.environ, GOOS=platform, GOARCH=ARCH[arch], CGO_ENABLED="0",
               GOWORK="off", GOTOOLCHAIN="auto", GOFLAGS="")
    path = directory.resolve() / name
    subprocess.run(["go", "build", "-mod=readonly", TAGS, "-trimpath", "-buildvcs=false",
                    "-ldflags=-s -w -buildid=", "-o", str(path), "."],
                   env=env, cwd=ROOT, check=True)
    with (directory / "THIRD-PARTY-NOTICES.txt").open("a", encoding="utf-8", newline="\n") as output:
        output.write(notices(env))
    return name

#!/usr/bin/env python3
"""Render one generated Eclipse UI fixture for the opt-in development MCP tool."""
import base64
import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile

from input_smoke import owned_display


ROOT = Path(__file__).resolve().parents[2]


def render(options):
    # Each launch gets a blank profile and a distinct X server. The test also
    # verifies the server PID and Xauthority before drawing its first frame.
    with tempfile.TemporaryDirectory(prefix="eclipse-ui-") as directory:
        out = Path(directory)
        with owned_display(out, screen="1440x1000x24") as env:
            for key in list(env):
                if key.startswith(("ECLIPSE_", "UU_")) and key != "UU_INPUT_TEST_SERVER_PID":
                    del env[key]
            theme = options["theme"]
            env.update(
                XDG_CONFIG_HOME=str(out / "config"),
                XDG_CACHE_HOME=str(out / "cache"),
                ECLIPSE_PROFILE_DIR=str(out / "profile"),
                ECLIPSE_MENU_PREVIEW=str(out / "preview.png"),
                ECLIPSE_UI_PREVIEW_LAYOUT=str(out / "layout.json"),
                ECLIPSE_UI_PREVIEW_SURFACE=options["surface"],
                ECLIPSE_UI_PREVIEW_WIDTH=str(options["width"]),
                ECLIPSE_UI_PREVIEW_THEME=theme.removesuffix("_dark"),
                ECLIPSE_UI_PREVIEW_DARK="1" if theme.endswith("_dark") else "0",
                ECLIPSE_UI_PREVIEW_LANGUAGE=options["language"],
                ECLIPSE_UI_PREVIEW_LONG_NAMES="1" if options["long_names"] else "0",
                LIBGL_ALWAYS_SOFTWARE="1",
                RUST_LOG="error",
            )
            # Cargo selects the current test binary and matching SDK libraries.
            # Only the ignored, generated-data preview test is ever executed.
            command = [
                "cargo", "test", "--locked", "--offline", "-p", "uu-gui", "--bin", "eclipse",
                "--", "stream_menu::tests::isolated_menu_preview", "--ignored", "--exact",
                "--test-threads=1",
            ]
            with (out / "cargo.log").open("w+b") as log:
                process = subprocess.Popen(
                    command, cwd=ROOT, env=env, stdin=subprocess.DEVNULL, stdout=log,
                    stderr=subprocess.STDOUT, start_new_session=True,
                )
                try:
                    if process.wait(timeout=180):
                        log.seek(0)
                        detail = next((
                            line.decode("utf-8", "replace").strip()[:300] for line in log
                            if line.startswith((b"error", b"thread '", b"preview "))
                        ), "Check the uu-gui test build and Xvfb.")
                        raise RuntimeError(f"GUI fixture failed. {detail}")
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait()
        layout = json.loads((out / "layout.json").read_text(encoding="utf-8"))
        content = [{"type": "text", "text": json.dumps(layout, ensure_ascii=False)}]
        if options["include_image"]:
            png = (out / "preview.png").read_bytes()
            content.append({
                "type": "image", "mimeType": "image/png",
                "data": base64.b64encode(png).decode("ascii"),
            })
        return content


if __name__ == "__main__":
    os.umask(0o077)
    try:
        print(json.dumps(render(json.loads(sys.argv[1])), ensure_ascii=False))
    except (OSError, RuntimeError, ValueError, subprocess.TimeoutExpired) as error:
        sys.exit(str(error))

#!/usr/bin/env python3
"""Exercise an isolated, authorized browser preview with real Chromium video.

The only TLS pin is for the short-lived fixture certificate in an isolated
Chromium process. This does not modify the desktop trust store or production
configuration. No app password or desktop source is used.
"""
import argparse
import asyncio
import base64
import hashlib
import json
import os
from pathlib import Path
import queue
import select
import shutil
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.request

import websockets


class DevTools:
    def __init__(self, ws):
        self.ws = ws
        self.sequence = 0

    async def call(self, method, **params):
        self.sequence += 1
        ident = self.sequence
        await self.ws.send(json.dumps({"id": ident, "method": method, "params": params}))
        while True:
            message = json.loads(await asyncio.wait_for(self.ws.recv(), timeout=15))
            if message.get("id") != ident:
                continue
            if "error" in message:
                raise RuntimeError(f"Chromium {method} failed: {message['error'].get('message')}")
            return message.get("result", {})

    async def evaluate(self, expression):
        reply = await self.call("Runtime.evaluate", expression=expression,
                                awaitPromise=True, returnByValue=True, userGesture=True)
        if "exceptionDetails" in reply:
            raise RuntimeError("Browser evaluation raised an exception")
        return reply["result"].get("value")

    async def wait(self, expression, timeout=20):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            result = await self.evaluate(expression)
            if result:
                return result
            await asyncio.sleep(0.1)
        raise RuntimeError("Browser state did not become ready")

    async def screenshot(self, path):
        result = await self.call("Page.captureScreenshot", format="png")
        path.write_bytes(base64.b64decode(result["data"]))


def terminate(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=5)


def create_certificate(directory):
    certificate, key = directory / "certificate.pem", directory / "key.pem"
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048",
                    "-nodes", "-keyout", str(key), "-out", str(certificate),
                    "-days", "1", "-subj", "/CN=127.0.0.1",
                    "-addext", "subjectAltName=IP:127.0.0.1"],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    public = subprocess.check_output(["openssl", "x509", "-in", str(certificate), "-pubkey", "-noout"])
    spki = subprocess.check_output(["openssl", "pkey", "-pubin", "-outform", "DER"], input=public)
    return certificate, key, base64.b64encode(hashlib.sha256(spki).digest()).decode("ascii")


def start_preview(executable, certificate, key, display=None):
    args = [str(executable), "browser-preview", "--bind", "127.0.0.1:0",
            "--certificate", str(certificate), "--private-key", str(key)]
    if display is not None:
        args.append("--desktop")
    process = subprocess.Popen(args, env=display.environment if display else None,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                               encoding="utf-8", errors="replace")
    lines = queue.Queue()

    def read():
        for line in process.stdout:
            # Never print the invitation or persist its raw console log.
            if line.startswith(("Browser preview: ", "One-time code: ")):
                lines.put(line.strip())
        lines.put(None)

    threading.Thread(target=read, daemon=True).start()
    try:
        url = code = None
        until = time.monotonic() + 20
        while time.monotonic() < until:
            line = lines.get(timeout=max(0.1, until - time.monotonic()))
            if line is None:
                raise RuntimeError("Preview exited before publishing its local address")
            if line.startswith("Browser preview: "):
                url = line.removeprefix("Browser preview: ")
            if line.startswith("One-time code: "):
                code = line.removeprefix("One-time code: ")
            if url and code:
                if not url.startswith("https://127.0.0.1:") or len(code) != 64:
                    raise RuntimeError("Preview did not return the expected isolated invitation")
                return process, url, code
        raise RuntimeError("Timed out waiting for preview")
    except BaseException:
        terminate(process)
        raise


class FixtureDisplay:
    """A new private Xvfb server; never capture the actual user's desktop."""

    def __init__(self):
        self.process = None
        try:
            reader, writer = os.pipe()
            try:
                self.process = subprocess.Popen(
                    ["Xvfb", "-displayfd", str(writer), "-screen", "0", "1280x720x24",
                     "-nolisten", "tcp", "-noreset", "-ac"], pass_fds=(writer,),
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            finally:
                os.close(writer)
            try:
                if not select.select([reader], [], [], 10)[0]:
                    raise RuntimeError("Xvfb did not choose an isolated display")
                number = os.read(reader, 32).decode().strip()
            finally:
                os.close(reader)
            if not number.isdigit():
                raise RuntimeError("Xvfb did not return a valid display number")
            self.environment = os.environ.copy()
            self.environment["DISPLAY"] = ":" + number
            self.environment["XDG_SESSION_TYPE"] = "x11"
            self.environment.pop("WAYLAND_DISPLAY", None)
            self.environment.pop("XAUTHORITY", None)
            self.color("#cc2222")
        except BaseException:
            if self.process:
                terminate(self.process)
            raise

    def color(self, value):
        subprocess.run(["xsetroot", "-solid", value], env=self.environment,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)

    def close(self):
        if self.process:
            terminate(self.process)


async def run(executable, chrome, output, desktop_fixture=False):
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="eclipse-browser-smoke-") as temporary:
        root = Path(temporary)
        certificate, key, pin = create_certificate(root)
        display = FixtureDisplay() if desktop_fixture else None
        host = browser = None
        try:
            host, url, code = start_preview(executable, certificate, key, display)
            # A different Origin cannot access the authenticated browser path.
            # Python verifies the actual fixture certificate, not all certs.
            context = ssl.create_default_context(cafile=str(certificate))
            endpoint = url.rstrip("/").replace("https://", "wss://", 1) + "/v1/browser"
            try:
                async with websockets.connect(endpoint, ssl=context,
                                              origin="https://unrelated.example.test", open_timeout=4):
                    raise AssertionError("Unrelated Origin upgraded to the browser socket")
            except websockets.exceptions.InvalidHandshake:
                pass

            profile = root / "chromium"
            args = [chrome, "--headless=new", "--no-proxy-server",
                    "--disable-dev-shm-usage", "--password-store=basic", "--remote-debugging-port=0",
                    "--ignore-certificate-errors-spki-list=" + pin,
                    "--user-data-dir=" + str(profile), "about:blank"]
            if hasattr(os, "geteuid") and os.geteuid() == 0:
                # Only ephemeral test browsing when Chromium's root sandbox
                # is unavailable; ordinary interactive users retain sandboxing.
                args.insert(1, "--no-sandbox")
            browser = subprocess.Popen(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            port_file = profile / "DevToolsActivePort"
            for _ in range(150):
                if port_file.exists():
                    break
                if browser.poll() is not None:
                    raise RuntimeError("Chromium exited before DevTools became ready")
                await asyncio.sleep(0.1)
            port = port_file.read_text().splitlines()[0]
            targets = json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list", timeout=5))
            page = next(entry for entry in targets if entry["type"] == "page" and entry["url"] == "about:blank")
            async with websockets.connect(page["webSocketDebuggerUrl"], max_size=20 << 20) as socket:
                cdp = DevTools(socket)
                await cdp.call("Page.enable")
                await cdp.call("Runtime.enable")
                # Reproduce mobile autoplay restrictions in this disposable
                # test page only. The second attempt still plays real video.
                await cdp.call("Page.addScriptToEvaluateOnNewDocument", source="""
                    (()=>{const play=HTMLMediaElement.prototype.play;let denied=false;
                    HTMLMediaElement.prototype.play=function(...args){
                      if(this.id==='remote-video'&&!denied){
                        denied=true;this.pause();
                        return Promise.reject(new DOMException('fixture playback gesture required','NotAllowedError'));}
                      return play.apply(this,args);
                    };})();""")
                await cdp.call("Emulation.setDeviceMetricsOverride", width=390, height=844,
                               deviceScaleFactor=1, mobile=True)
                await cdp.call("Page.navigate", url=url)
                await cdp.wait("document.readyState === 'complete' && !!document.querySelector('#access-code')")
                assert await cdp.evaluate("location.protocol==='https:' && window.isSecureContext")
                assert await cdp.evaluate("document.documentElement.scrollWidth <= innerWidth")
                await cdp.screenshot(output / "connect-mobile.png")
                # A wrong, syntactically valid invitation must fail without
                # consuming the real grant. Then complete the actual UI flow.
                async def connect(value):
                    # A user gesture drives the same form path as the visible button.
                    await cdp.evaluate(
                        "(()=>{const input=document.querySelector('#access-code');"
                        "input.value=" + json.dumps(value) + ";"
                        "input.dispatchEvent(new Event('input',{bubbles:true}));"
                        "document.querySelector('#connect').click();return true;})()")
                await connect("0" * 64)
                await cdp.wait("document.querySelector('#connection-status').dataset.state==='error'")
                assert await cdp.evaluate("document.querySelector('#remote-video').videoWidth===0")
                await connect(code)
                await cdp.wait("document.querySelector('#connection-status').dataset.state==='awaiting-play'", 35)
                await asyncio.sleep(0.8)
                assert await cdp.evaluate("document.querySelector('#remote-video').paused && !document.querySelector('#play').hidden")
                await cdp.evaluate("document.querySelector('#play').click();true")
                await cdp.wait("document.querySelector('#connection-status').dataset.state==='streaming'")
                expected_source = "desktop" if display else "synthetic"
                assert await cdp.evaluate("document.querySelector('#viewer-source').dataset.source===" + json.dumps(expected_source))
                sample = """(()=>{const v=document.querySelector('#remote-video');
                  const c=document.createElement('canvas');c.width=32;c.height=18;
                  const ctx=c.getContext('2d');ctx.drawImage(v,0,0,32,18);
                  const p=ctx.getImageData(0,0,32,18).data;
                  return {width:v.videoWidth,height:v.videoHeight,time:v.currentTime,
                   frames:v.getVideoPlaybackQuality().totalVideoFrames,
                   pixelHash:Array.from(p).reduce((a,b)=>Math.imul(a^b,16777619)>>>0,2166136261),
                   center:Array.from(ctx.getImageData(16,9,1,1).data)}
                 })()"""
                first = await cdp.evaluate(sample)
                if display:
                    assert first["center"][0] > first["center"][2] + 60, first
                    display.color("#2266cc")
                # The original invitation cannot open a second media session,
                # even from the permitted origin.
                async with websockets.connect(endpoint, ssl=context,
                                              origin=url.rstrip("/"), open_timeout=4) as duplicate:
                    await duplicate.send(json.dumps({"v": 1, "type": "authenticate", "code": code}))
                    rejection = json.loads(await asyncio.wait_for(duplicate.recv(), timeout=5))
                    assert rejection.get("type") == "error" and rejection.get("code") == "unauthorized"
                await asyncio.sleep(1.6)
                second = await cdp.evaluate(sample)
                assert first["width"] > 0 and first["height"] > 0
                assert second["frames"] > first["frames"] + 5, (first, second)
                assert second["time"] > first["time"] and first["pixelHash"] != second["pixelHash"], (first, second)
                if display:
                    assert second["center"][2] > second["center"][0] + 60, second
                assert await cdp.evaluate("document.documentElement.scrollWidth <= innerWidth")
                await cdp.screenshot(output / "stream-mobile.png")
                await cdp.call("Emulation.setDeviceMetricsOverride", width=1440, height=930,
                               deviceScaleFactor=1, mobile=False)
                await asyncio.sleep(0.3)
                assert await cdp.evaluate("document.documentElement.scrollWidth <= innerWidth")
                await cdp.screenshot(output / "stream-desktop.png")
                await cdp.evaluate("document.querySelector('#disconnect').click();true")
                await cdp.wait("document.querySelector('#connection-status').dataset.state==='closed'")
                assert await cdp.evaluate("!document.querySelector('#remote-video').srcObject")
                assert await cdp.evaluate("document.querySelector('#viewer-source').dataset.source==='unknown'")
                record = {"authorized_video": "passed", "source": "isolated_xvfb" if display else "synthetic", "wrong_code_rejected": True,
                          "foreign_origin_rejected": True, "replay_rejected": True, "first": first, "second": second,
                          "mobile_and_desktop_layout": "passed", "manual_play_gesture": "passed",
                          "disconnect": "passed"}
            # The single authorized session owns the foreground preview.
            host.wait(timeout=12)
            assert host.returncode == 0, "Preview did not stop cleanly"
            (output / "receipt.json").write_text(json.dumps(record, indent=2) + "\n")
            print(json.dumps(record))
        finally:
            if browser:
                terminate(browser)
            if host:
                terminate(host)
            if display:
                display.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True, help="Eclipse CLI built with browser-preview")
    parser.add_argument("--chrome", default=shutil.which("google-chrome") or shutil.which("chromium"))
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--desktop-fixture", action="store_true",
                        help="Share only a newly created Xvfb test desktop, never the current desktop")
    args = parser.parse_args()
    if not args.chrome:
        parser.error("Specify a local Chromium or Chrome executable")
    asyncio.run(run(args.exe.resolve(), args.chrome, args.output.resolve(), args.desktop_fixture))


if __name__ == "__main__":
    main()

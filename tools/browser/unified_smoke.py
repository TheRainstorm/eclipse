#!/usr/bin/env python3
"""A real Chromium controller from a separate HTTPS origin, normal WSS host.

Only an isolated fixture's temporary certificate is pinned in Chrome. The
host is the normal Eclipse LAN CLI with generated pixels, or a new Xvfb
desktop when requested. No test captures the user's real desktop or audio.
"""
import argparse
import asyncio
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import queue
import secrets
import shutil
import socket
import ssl
import struct
import subprocess
import tempfile
import threading
import time
import urllib.request

import websockets


class DevTools:
    def __init__(self, socket):
        self.socket = socket
        self.sequence = 0
    async def call(self, method, **params):
        self.sequence += 1
        ident = self.sequence
        await self.socket.send(json.dumps({"id": ident, "method": method, "params": params}))
        while True:
            message = json.loads(await asyncio.wait_for(self.socket.recv(), timeout=20))
            if message.get("id") != ident:
                continue
            if "error" in message:
                raise RuntimeError(f"Chromium {method} failed")
            return message.get("result", {})
    async def evaluate(self, expression):
        result = await self.call("Runtime.evaluate", expression=expression,
                                 returnByValue=True, awaitPromise=True, userGesture=True)
        if "exceptionDetails" in result:
            raise RuntimeError("Browser evaluation failed")
        return result["result"].get("value")
    async def wait(self, expression, timeout=30):
        until=time.monotonic()+timeout
        while time.monotonic()<until:
            result=await self.evaluate(expression)
            if result:return result
            await asyncio.sleep(.15)
        detail=await self.evaluate("document.querySelector('#connection-status')?.innerText+' '+(document.querySelector('#notice')?.innerText||'')")
        raise RuntimeError("browser state timeout: "+str(detail))
    async def screenshot(self,path):
        result=await self.call("Page.captureScreenshot",format="png")
        path.write_bytes(base64.b64decode(result["data"]))


def stop(process):
    if process is not None and process.poll() is None:
        process.terminate()
        try:process.wait(timeout=8)
        except subprocess.TimeoutExpired:process.kill();process.wait(timeout=5)


def certificate(tmp):
    cert=tmp/"cert.pem";key=tmp/"key.pem"
    subprocess.run(["openssl","req","-x509","-newkey","rsa:2048","-nodes","-days","1",
                    "-subj","/CN=127.0.0.1","-addext","subjectAltName=IP:127.0.0.1,DNS:localhost",
                    "-out",str(cert),"-keyout",str(key)],check=True,
                   stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    pub=subprocess.check_output(["openssl","x509","-in",str(cert),"-pubkey","-noout"])
    spki=subprocess.check_output(["openssl","pkey","-pubin","-outform","DER"],input=pub)
    return cert,key,base64.b64encode(hashlib.sha256(spki).digest()).decode()


class PageHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self,*args):pass
    def end_headers(self):
        self.send_header("Cache-Control","no-store")
        self.send_header("Referrer-Policy","no-referrer")
        self.send_header("Content-Security-Policy","default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; connect-src 'self' wss: ws:; media-src 'self' blob:; img-src 'self' data:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'")
        super().end_headers()


class Host:
    def __init__(self, executable, tmp, cert, key, origin, desktop=None, lan_ws=False, switch=False, bind="127.0.0.1"):
        profile=tmp/"host"
        dest=profile/"data/native-lan"
        dest.mkdir(parents=True)
        shutil.copy2(cert,dest/"wss-chain.pem")
        shutil.copy2(key,dest/"wss-key.pem")
        (dest/"wss-key.pem").chmod(0o600)
        policy="allowed_origins: ["+json.dumps(origin)+"]\n"
        self.password=None
        if lan_ws:
            policy+="allow_lan_ws: true\n"
            self.password=secrets.token_urlsafe(24)
            salt=secrets.token_bytes(16)
            trust=dest/"device-trust"
            trust.mkdir(mode=0o700)
            record=trust/"pairing-password.json"
            record.touch(mode=0o600)
            record.write_text(json.dumps(dict(version=1,salt=list(salt),
                verifier=list(hashlib.pbkdf2_hmac("sha256",self.password.encode(),salt,600_000)),
                permissions=dict(view=True,control=bool(desktop)))))
        (dest/"wss.yaml").write_text(policy)
        env=os.environ.copy();env["ECLIPSE_PROFILE_DIR"]=str(profile)
        args=[str(executable),"lan","host","--bind",f"{bind}:0","--fps","30","--bitrate-kbps","1500","--encoder","software"]
        if desktop:
            env.update(desktop.env)
            args.extend(["--allow-input"])
            if switch:args.extend(["--monitor","*"])
        else:
            args.extend(["--synthetic","--synthetic-width","640","--synthetic-height","360"])
        self.p=subprocess.Popen(args,env=env,stdin=subprocess.PIPE,stdout=subprocess.PIPE,
                                stderr=subprocess.STDOUT,text=True,encoding="utf-8",errors="replace",bufsize=1)
        self.lines=queue.Queue()
        def reader():
            for line in self.p.stdout:
                # Fixture logs can contain local pair material; only keep
                # lines in memory, never publish them to a diagnostic file.
                self.lines.put(line.strip())
            self.lines.put(None)
        threading.Thread(target=reader,daemon=True).start()
        try:
            line=self.wait_line("LAN server listening on",30)
            self.address=line.split("LAN server listening on ",1)[1]
        except BaseException:
            self.close()
            raise
    def wait_line(self,pattern,timeout=30):
        until=time.monotonic()+timeout
        while time.monotonic()<until:
            try:line=self.lines.get(timeout=max(.1,until-time.monotonic()))
            except queue.Empty:break
            if line is None:raise RuntimeError("host exited before "+pattern)
            if pattern in line:return line
        raise RuntimeError("host timed out: "+pattern)
    def approve(self,pin):
        assert pin.isascii() and pin.isdigit() and len(pin) in (4, 8)
        self.wait_line("Pairing requested",25)
        self.p.stdin.write("code "+pin+"\n");self.p.stdin.flush()
    def close(self):
        if self.p.poll() is None:
            try:self.p.stdin.write("stop\n");self.p.stdin.flush();self.p.wait(timeout=8)
            except Exception:stop(self.p)


class FixtureDisplay:
    def __init__(self, tmp):
        self.p=None
        number=next((n for n in range(200,300) if not Path(f"/tmp/.X{n}-lock").exists()
                     and not Path(f"/tmp/.X11-unix/X{n}").exists()),None)
        if number is None:raise RuntimeError("no free Xvfb display")
        authority=tmp/"Xauthority"
        authority.touch(mode=0o600,exist_ok=False)
        def field(value):return struct.pack(">H",len(value))+value
        authority.write_bytes(struct.pack(">H",256)+field(socket.gethostname().encode())
            +field(str(number).encode())+field(b"MIT-MAGIC-COOKIE-1")+field(secrets.token_bytes(16)))
        self.env={"DISPLAY":f":{number}","XAUTHORITY":str(authority),"XDG_SESSION_TYPE":"x11","WAYLAND_DISPLAY":""}
        try:
            self.p=subprocess.Popen(["Xvfb",self.env["DISPLAY"],"-screen","0","1280x720x24",
                "-nolisten","tcp","-noreset","-auth",str(authority)],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            lock=Path(f"/tmp/.X{number}-lock")
            for _ in range(100):
                if lock.exists() and lock.read_text().strip()==str(self.p.pid) and Path(f"/tmp/.X11-unix/X{number}").exists():break
                if self.p.poll() is not None:raise RuntimeError("fixture Xvfb exited")
                time.sleep(.05)
            else:raise TimeoutError("fixture Xvfb startup timeout")
            self.env["UU_INPUT_TEST_SERVER_PID"]=str(self.p.pid)
            self.color("#cc2222")
        except BaseException:
            self.close();raise
    def color(self,value):
        subprocess.run(["xsetroot","-solid",value],env={**os.environ,**self.env},check=True,
                       stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
    def close(self):stop(self.p)


class FixtureOutputs:
    """Two real Wayland capture outputs on a private compositor."""
    def __init__(self, tmp):
        runtime=tmp/"sway-runtime"
        runtime.mkdir(mode=0o700)
        cfg=runtime/"sway.conf"
        cfg.write_text("output HEADLESS-1 mode 960x540 position 0 0 bg #cf2432 solid_color\n"
                       "output HEADLESS-2 mode 640x360 position 960 0 bg #2851ca solid_color\n")
        self.env={"XDG_RUNTIME_DIR":str(runtime),"XDG_SESSION_TYPE":"wayland","DISPLAY":""}
        env={**os.environ,**self.env,"WLR_BACKENDS":"headless","WLR_RENDERER":"pixman","WLR_HEADLESS_OUTPUTS":"2"}
        env.pop("WAYLAND_DISPLAY",None)
        env.pop("SWAYSOCK",None)
        self.p=subprocess.Popen(["sway","--config",str(cfg)],env=env,
                                stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
        try:
            for _ in range(100):
                socket=next((p for p in runtime.glob("wayland-*") if p.is_socket()),None)
                if socket and any(runtime.glob("sway-ipc.*.sock")):
                    self.env["WAYLAND_DISPLAY"]=socket.name
                    break
                if self.p.poll() is not None:raise RuntimeError("fixture Sway exited")
                time.sleep(.05)
            else:raise TimeoutError("fixture Sway did not create its Wayland socket")
        except BaseException:
            self.close();raise
    def close(self):stop(self.p)


async def run(args):
    args.output.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="eclipse-web-wss-fixture-") as name:
        tmp=Path(name);cert,key,pin=certificate(tmp)
        root=args.page
        server=http.server.ThreadingHTTPServer(("127.0.0.1",0),lambda *a,**kw:PageHandler(*a,directory=root,**kw))
        tls=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);tls.load_cert_chain(cert,key)
        server.socket=tls.wrap_socket(server.socket,server_side=True)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        origin=f"https://127.0.0.1:{server.server_port}"
        desktop=host=browser=None
        try:
            if args.switch_display:desktop=FixtureOutputs(tmp)
            elif args.desktop:desktop=FixtureDisplay(tmp)
            host=Host(args.exe,tmp,cert,key,origin,desktop,args.lan_ws,args.switch_display,
                      args.public_origin_lan_address or "127.0.0.1")
            # Reject a different site before any device/auth/desktop action.
            sslctx=ssl.create_default_context(cafile=str(cert))
            schemes=["ws"] if args.public_origin_lan_address else ["wss", "ws"] if args.lan_ws else ["wss"]
            for scheme in schemes:
                for rejected in (["https://unrelated.example.test", None] if scheme=="ws" else ["https://unrelated.example.test"]):
                    kwargs={"ssl":sslctx} if scheme=="wss" else {}
                    try:
                        async with websockets.connect(f"{scheme}://{host.address}/v1/signal",
                            origin=rejected,open_timeout=5,**kwargs):
                            raise AssertionError("untrusted site upgraded")
                    except websockets.exceptions.InvalidHandshake:pass
            profile=tmp/"chrome"
            chrome=[args.chrome,"--headless=new","--no-proxy-server","--disable-dev-shm-usage",
                "--password-store=basic","--remote-debugging-port=0","--ignore-certificate-errors-spki-list="+pin,
                "--user-data-dir="+str(profile)]
            if args.public_origin_lan_address:
                # Mark the HTTPS page's address space public while keeping all
                # browser permission and mixed-content checks enabled.
                chrome.append(f"--ip-address-space-overrides=127.0.0.1:{server.server_port}=public")
            browser=subprocess.Popen([*chrome,"about:blank"],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            active=profile/"DevToolsActivePort"
            for _ in range(150):
                if active.exists():break
                if browser.poll() is not None:raise RuntimeError("Chromium exited")
                await asyncio.sleep(.1)
            port=active.read_text().splitlines()[0]
            tabs=json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list",timeout=5))
            tab=next(t for t in tabs if t["type"]=="page" and t["url"]=="about:blank")
            async with websockets.connect(tab["webSocketDebuggerUrl"],max_size=20<<20) as socket:
                c=DevTools(socket)
                await c.call("Page.enable");await c.call("Runtime.enable")
                if args.withhold_frame_callback:
                    await c.call("Page.addScriptToEvaluateOnNewDocument", source="""
                      const schedule = HTMLVideoElement.prototype.requestVideoFrameCallback;
                      HTMLVideoElement.prototype.requestVideoFrameCallback = function () {
                        return schedule.call(this, () => {});
                      };
                    """)
                await c.call("Emulation.setDeviceMetricsOverride",width=390,height=844,deviceScaleFactor=1,mobile=True)
                await c.call("Page.navigate",url=origin+"/")
                await c.wait("document.readyState==='complete' && !!document.querySelector('#ip-form')")
                assert await c.evaluate("window.isSecureContext")
                assert await c.evaluate("document.documentElement.scrollWidth<=innerWidth")
                await c.screenshot(args.output/"connect-mobile.png")
                address=host.address if args.lan_ws else "wss://"+host.address
                await c.evaluate("""document.querySelector('[data-route=ip]').click();
                    const address=document.querySelector('#address');address.value="""+json.dumps(address)+""";
                    address.dispatchEvent(new Event('input'));true""")
                if args.lan_ws:
                    await c.wait("!document.querySelector('#lan-options').hidden")
                    if args.public_origin_lan_address:
                        permission={"name":"local-network"}
                        await c.call("Browser.setPermission",permission=permission,setting="denied",origin=origin)
                        await c.evaluate("document.querySelector('#lan-password').value="+json.dumps(host.password)
                            +";document.querySelector('#ip-form').requestSubmit();true")
                        await c.wait("document.querySelector('#notice').textContent.includes('本地网络权限')",18)
                        assert await c.evaluate("!document.querySelector('#remote-video').srcObject")
                        await c.call("Browser.setPermission",permission=permission,setting="granted",origin=origin)
                    await c.evaluate("""document.querySelector('#lan-password').value='incorrect fixture password';
                        document.querySelector('#ip-form').requestSubmit();true""")
                    await c.wait("!document.querySelector('#notice').hidden && !document.querySelector('#ip-form').hidden",35)
                    assert await c.evaluate("!document.querySelector('#remote-video').srcObject")
                    assert await c.evaluate("!Object.keys(localStorage).some(k=>k.startsWith('eclipse.web.lan.v1:'))")
                    await c.evaluate("document.querySelector('#lan-password').value="+json.dumps(host.password)+";true")
                await c.evaluate("document.querySelector('#ip-form').requestSubmit();true")
                if not args.lan_ws:
                    displayed = rf"document.querySelector('#pair-pin').textContent.trim().match(/^\d{{{args.pin_digits}}}$/)?.[0]"
                    pin_code=await c.wait(displayed,50)
                    assert await c.evaluate("document.querySelector('#remote-video').videoWidth===0")
                    host.approve(pin_code)
                    del pin_code
                await c.wait("document.querySelector('#remote-video').videoWidth>0 || !document.querySelector('#play').hidden",55)
                if await c.evaluate("!document.querySelector('#play').hidden"):
                    await c.evaluate("document.querySelector('#play').click();true")
                await c.wait("document.querySelector('#remote-video').getVideoPlaybackQuality().totalVideoFrames>4",35)
                await c.wait("""document.querySelector('#placeholder').hidden &&
                  document.querySelector('#connection-status').dataset.state === 'streaming'""", 5)
                sample="""(()=>{const v=document.querySelector('#remote-video');
                  const canvas=document.createElement('canvas');canvas.width=32;canvas.height=18;
                  const ctx=canvas.getContext('2d');ctx.drawImage(v,0,0,32,18);
                  const p=ctx.getImageData(0,0,32,18).data;
                  return {width:v.videoWidth,height:v.videoHeight,frames:v.getVideoPlaybackQuality().totalVideoFrames,
                   time:v.currentTime,hash:Array.from(p).reduce((a,b)=>Math.imul(a^b,16777619)>>>0,2166136261),
                   center:Array.from(ctx.getImageData(16,9,1,1).data)};})()"""
                first=await c.evaluate(sample)
                if args.switch_display:
                    first_size=[first["width"],first["height"]]
                    assert first_size in ([960,540],[640,360]), first
                    await c.wait("!document.querySelector('#display-select').hidden")
                    await c.evaluate("""const menu=document.querySelector('#display-select');
                        menu.value=[...menu.options].find(o=>o.value!==menu.value).value;
                        menu.dispatchEvent(new Event('change'));true""")
                    await c.wait("""document.querySelector('#connection-status').dataset.state==='streaming' &&
                        document.querySelector('#remote-video').videoWidth!=="""+str(first_size[0]),60)
                elif desktop:
                    assert first["center"][0]>first["center"][2]+50,first
                    desktop.color("#2266cc")
                await asyncio.sleep(1.7)
                second=await c.evaluate(sample)
                if args.switch_display:
                    assert sorted([first["width"],second["width"]])==[640,960],(first,second)
                    assert second["hash"]!=first["hash"],(first,second)
                else:
                    assert second["frames"]>first["frames"]+5 and second["hash"]!=first["hash"],(first,second)
                    if desktop:assert second["center"][2]>second["center"][0]+50,second
                await c.screenshot(args.output/"stream-mobile.png")
                await c.call("Emulation.setDeviceMetricsOverride",width=1440,height=900,deviceScaleFactor=1,mobile=False)
                await asyncio.sleep(.3)
                assert await c.evaluate("document.documentElement.scrollWidth<=innerWidth")
                await c.screenshot(args.output/"stream-desktop.png")
                await c.evaluate("document.querySelector('#disconnect').click();true")
                await c.wait("!document.querySelector('#remote-video').srcObject")
                if args.lan_ws:
                    assert await c.evaluate("Object.keys(localStorage).some(k=>k.startsWith('eclipse.web.lan.v1:'))")
                    assert await c.evaluate("!document.querySelector('#lan-password').value")
                    await c.evaluate("document.querySelector('#ip-form').requestSubmit();true")
                    await c.wait("document.querySelector('#connection-status').dataset.state==='streaming'",35)
                    await c.evaluate("document.querySelector('#disconnect').click();true")
                    await c.wait("!document.querySelector('#remote-video').srcObject")
                    if args.autoplay_first_frame_timeout:
                        await c.evaluate("""const v=document.querySelector('#remote-video');let calls=0;
                            v.autoplay=false;
                            v.play=()=>++calls===1
                              ? Promise.reject(new DOMException('fixture', 'NotAllowedError'))
                              : new Promise(()=>{});
                            document.querySelector('#ip-form').requestSubmit();true""")
                        await c.wait("document.querySelector('#connection-status').dataset.state==='awaiting-play'",20)
                        await c.evaluate("document.querySelector('#play').click();true")
                        await c.wait("document.querySelector('#stage').textContent==='等待视频首帧'")
                        await c.wait("document.querySelector('#notice').textContent.includes('没有收到可播放的视频帧')",35)
                        assert await c.evaluate("!document.querySelector('#remote-video').srcObject")
                    await c.evaluate("""const key=Object.keys(localStorage).find(k=>k.startsWith('eclipse.web.lan.v1:'));
                        localStorage.setItem(key,'00'.repeat(32));document.querySelector('#ip-form').requestSubmit();true""")
                    await c.wait("document.querySelector('#notice').textContent.includes('主机身份已变更')",15)
                    assert await c.evaluate("!document.querySelector('#remote-video').srcObject")
                record={"video":"passed","peer_approval":True,"foreign_origin_rejected":True,
                        "pair_pin_digits":None if args.lan_ws else args.pin_digits,
                        "password_pairing_and_pinned_reconnect":args.lan_ws,
                        "wrong_password_and_changed_pin_rejected":args.lan_ws,
                        "public_origin_local_network_permission":bool(args.public_origin_lan_address),
                        "autoplay_retry_first_frame_timeout":args.autoplay_first_frame_timeout,
                        "source":"isolated_sway" if args.switch_display else "isolated_xvfb" if desktop else "synthetic",
                        "display_switch":args.switch_display,
                        "first":first,"second":second,"disconnect":"passed",
                        "frame_callback_withheld":args.withhold_frame_callback}
                (args.output/"receipt.json").write_text(json.dumps(record,indent=2)+"\n")
                print(json.dumps(record))
            assert host.p.poll() is None,"normal sharing should remain available after the viewer disconnects"
        finally:
            stop(browser)
            if host:host.close()
            if desktop:desktop.close()
            server.shutdown()
            server.server_close()


if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument("--exe",type=lambda x:Path(x).resolve(),required=True)
    p.add_argument("--page",type=lambda x:Path(x).resolve(),default=Path("dist/web-client").resolve())
    p.add_argument("--chrome",default=shutil.which("google-chrome") or shutil.which("chromium"))
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--desktop",action="store_true")
    p.add_argument("--switch-display",action="store_true")
    p.add_argument("--lan-ws",action="store_true")
    p.add_argument("--pin-digits",choices=(4,8),type=int,default=4,help="expect eight digits only when testing a legacy host")
    p.add_argument("--public-origin-lan-address",help="test browser local-network permission using a private IPv4 of this test machine")
    p.add_argument("--withhold-frame-callback",action="store_true")
    p.add_argument("--autoplay-first-frame-timeout",action="store_true")
    args=p.parse_args()
    if args.public_origin_lan_address and not args.lan_ws:
        p.error("--public-origin-lan-address requires --lan-ws")
    if args.autoplay_first_frame_timeout and not args.lan_ws:
        p.error("--autoplay-first-frame-timeout requires --lan-ws")
    asyncio.run(run(args))

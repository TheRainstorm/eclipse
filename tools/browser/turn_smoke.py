#!/usr/bin/env python3
"""End-to-end TURN account and temporary link through the central Web client.

The account server and synthetic host are the explicit Rust test fixture.
Its random credentials/link remain only in a private temporary directory.
"""
import argparse
import asyncio
import base64
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import ssl
import subprocess
import tempfile
import threading
import time
import urllib.parse
import urllib.request

import websockets
from unified_smoke import DevTools, FixtureDisplay, PageHandler, certificate, stop


def cert_pin(path):
    public=subprocess.check_output(["openssl","x509","-in",str(path),"-pubkey","-noout"])
    spki=subprocess.check_output(["openssl","pkey","-pubin","-outform","DER"],input=public)
    return base64.b64encode(hashlib.sha256(spki).digest()).decode()


async def wait_file(path, process, timeout=150):
    until=time.monotonic()+timeout
    while time.monotonic()<until:
        if path.is_file():return
        if process.poll() is not None:raise RuntimeError("Rust account fixture exited early")
        await asyncio.sleep(.15)
    raise RuntimeError("Rust account fixture startup timed out")


async def run(args):
    args.output.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="eclipse-web-account-") as name:
        tmp=Path(name);cert,key,page_pin=certificate(tmp)
        server=http.server.ThreadingHTTPServer(("127.0.0.1",0),lambda *a,**kw:PageHandler(*a,directory=args.page,**kw))
        tls=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER);tls.load_cert_chain(cert,key)
        server.socket=tls.wrap_socket(server.socket,server_side=True)
        threading.Thread(target=server.serve_forever,daemon=True).start()
        origin=f"https://127.0.0.1:{server.server_port}"
        fixture=tmp/"account";fixture.mkdir(mode=0o700)
        env=os.environ.copy();env.update(ECLIPSE_BROWSER_ACCOUNT_FIXTURE=str(fixture),ECLIPSE_BROWSER_WEB_URL=origin+"/")
        desktop=FixtureDisplay(tmp) if args.controlled_link else None
        if desktop:env.update(desktop.env,ECLIPSE_BROWSER_FIXTURE_CONTROL="1")
        if args.fixture_exe:
            command=[str(args.fixture_exe)]
        elif args.test_exe:
            command=[str(args.test_exe),"internet::server::web_tests::browser_account_fixture",
                     "--exact","--ignored","--nocapture","--test-threads=1"]
        else:
            command=["cargo","run","--offline","--release","--locked","-p","uu-core",
                     "--example","browser_account_fixture"]
        host=subprocess.Popen(command,env=env,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
        # Keep fixture stdout in memory only. The fixture is designed not to
        # print secrets, but do not assume that when reporting a failure.
        lines=[]
        threading.Thread(target=lambda:lines.extend(host.stdout),daemon=True).start()
        browser=pointer_observer=None
        try:
            await wait_file(fixture/"ready.json",host)
            ready=json.loads((fixture/"ready.json").read_text())
            assert ready["web_origin"]==origin
            pin=cert_pin(fixture/"ca.pem")
            # A wrong site should not be allowed to upgrade to account WSS.
            sslctx=ssl.create_default_context(cafile=str(fixture/"ca.pem"))
            wss=ready["server"].rstrip("/")+"/v1/signal"
            try:
                async with websockets.connect(wss,origin="https://unrelated.example.test",ssl=sslctx,open_timeout=5):
                    raise AssertionError("untrusted account Origin")
            except websockets.exceptions.InvalidHandshake:pass
            profile=tmp/"chrome"
            browser=subprocess.Popen([args.chrome,"--headless=new","--no-proxy-server","--disable-dev-shm-usage",
                "--password-store=basic","--mute-audio","--remote-debugging-port=0","--ignore-certificate-errors-spki-list="+page_pin+","+pin,
                "--user-data-dir="+str(profile),"about:blank"],stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL)
            active=profile/"DevToolsActivePort"
            await wait_file(active,browser,15)
            port=active.read_text().splitlines()[0]
            targets=json.load(urllib.request.urlopen(f"http://127.0.0.1:{port}/json/list",timeout=5))
            tab=next(t for t in targets if t["type"]=="page" and t["url"]=="about:blank")
            async with websockets.connect(tab["webSocketDebuggerUrl"],max_size=20<<20) as socket:
                c=DevTools(socket)
                await c.call("Page.enable");await c.call("Runtime.enable")
                # Test-only ICE policy and stats tap. Both peers remain real
                # browser WebRTC sessions; the application is unmodified.
                policy="relay" if args.force_relay else "all"
                await c.call("Page.addScriptToEvaluateOnNewDocument",source=f"""
                  (()=>{{const Peer=window.RTCPeerConnection;
                    window.__eclipseFixturePeers=[];
                    window.RTCPeerConnection=class extends Peer {{
                      constructor(config={{}}) {{
                        if ({json.dumps(args.strict_udp_urls)} && config.iceServers?.some(
                          server => [server.urls].flat().some(url => /^turn:/i.test(url) && url.includes("?"))
                        )) throw new DOMException("Invalid TURN URL query string", "SyntaxError");
                        super({{...config,iceTransportPolicy:{json.dumps(policy)}}});
                        window.__eclipseFixturePeers.push(this);
                      }}
                    }};
                  }})()
                """)
                await c.call("Emulation.setDeviceMetricsOverride",width=390,height=844,deviceScaleFactor=1,mobile=True)
                if args.without_webcrypto_ed25519:
                    await c.call("Page.addScriptToEvaluateOnNewDocument",source="""
                      if (crypto.subtle) {
                        const generate = crypto.subtle.generateKey.bind(crypto.subtle);
                        crypto.subtle.generateKey = (algorithm, ...args) => {
                          if (document.body?.dataset.shareView && (algorithm === 'Ed25519' || algorithm?.name === 'Ed25519')) {
                            window.__fixtureEd25519Absent = true;
                            return Promise.reject(new DOMException('fixture', 'NotSupportedError'));
                          }
                          return generate(algorithm, ...args);
                        };
                      }
                    """)
                await c.call("Emulation.setTouchEmulationEnabled",enabled=True,maxTouchPoints=2)
                await c.call("Page.navigate",url=origin+"/")
                await c.wait("document.readyState==='complete'&&!!document.querySelector('#turn-form')")
                await c.evaluate("document.querySelector('[data-route=turn]').click();true")
                # Never log account strings or a link in the receipt.
                for field in ("server","email","password"):
                    await c.evaluate("document.querySelector('#"+field+"').value="+json.dumps(ready[field])+";true")
                await c.evaluate("document.querySelector('#turn-form').requestSubmit();true")
                await c.wait("!document.querySelector('#directory').hidden&&document.querySelectorAll('#devices button').length===1",35)
                await c.evaluate("document.querySelector('#devices button').click();true")
                code=await c.wait("document.querySelector('#pair-pin').textContent.trim().match(/^\\d{4}$/)?.[0]",50)
                target=fixture/"pair-code"
                tmp_code=fixture/"pair-code-writing";tmp_code.write_text(code+"\n");tmp_code.chmod(0o600);tmp_code.replace(target)
                del code
                async def video():
                    await c.wait("document.querySelector('#remote-video').videoWidth>0 || !document.querySelector('#play').hidden",80)
                    if await c.evaluate("!document.querySelector('#play').hidden"):
                        await c.evaluate("document.querySelector('#play').click();true")
                    await c.wait("document.querySelector('#remote-video').getVideoPlaybackQuality().totalVideoFrames>5",35)
                    result="""(()=>{const v=document.querySelector('#remote-video');
                      const can=document.createElement('canvas');can.width=32;can.height=18;
                      const ctx=can.getContext('2d');ctx.drawImage(v,0,0,32,18);
                      return {frames:v.getVideoPlaybackQuality().totalVideoFrames,width:v.videoWidth,height:v.videoHeight,time:v.currentTime,
                        audioTracks:v.srcObject?.getAudioTracks().length||0,
                        hash:Array.from(ctx.getImageData(0,0,32,18).data).reduce((a,b)=>Math.imul(a^b,16777619)>>>0,2166136261)};})()"""
                    first=await c.evaluate(result)
                    if desktop:
                        desktop.blue=not getattr(desktop,"blue",False)
                        desktop.color("#2266cc" if desktop.blue else "#cc2222")
                    await asyncio.sleep(1.4)
                    second=await c.evaluate(result)
                    assert second["frames"]>first["frames"]+5 and second["hash"]!=first["hash"],(first,second)
                    # The Rust fixture transmits only a generated tone, not
                    # desktop audio. Verify real decoded audio, not just a
                    # negotiated track. The test graph has zero output gain.
                    await c.wait("document.querySelector('#remote-video').srcObject?.getAudioTracks().length===1",15)
                    rms=await c.evaluate("""(async()=>{
                      const stream=document.querySelector('#remote-video').srcObject;
                      const context=new AudioContext();
                      const source=context.createMediaStreamSource(stream);
                      const analyser=context.createAnalyser();analyser.fftSize=2048;
                      const gain=context.createGain();gain.gain.value=0;
                      source.connect(analyser);analyser.connect(gain);gain.connect(context.destination);
                      try{await context.resume();let peak=0;
                      const buf=new Float32Array(analyser.fftSize);
                      for(let i=0;i<20;i++){
                        await new Promise(resolve=>setTimeout(resolve,100));
                        analyser.getFloatTimeDomainData(buf);
                        peak=Math.max(peak,Math.sqrt(buf.reduce((a,b)=>a+b*b,0)/buf.length));
                      }return peak;}finally{await context.close();}
                    })()""")
                    assert rms>0.001, "negotiated audio did not decode the fixture tone"
                    routes=await c.evaluate("""(async()=>Promise.all(window.__eclipseFixturePeers
                      .filter(p=>p.connectionState==="connected").map(async p=>{
                        const report=await p.getStats();const routes=[];
                        for(const value of report.values()){
                          if(value.type!=="transport"||!value.selectedCandidatePairId)continue;
                          const pair=report.get(value.selectedCandidatePairId);
                          if(pair)routes.push({local:report.get(pair.localCandidateId)?.candidateType,
                            remote:report.get(pair.remoteCandidateId)?.candidateType});
                        }return routes;})))()""")
                    assert len(routes)==2 and all(routes),routes
                    if args.force_relay:assert all(route["local"]=="relay" for pc in routes for route in pc),routes
                    return {"first":first,"second":second,"decoded_tone_rms":rms,"selected_ice_paths":routes}
                normal=await video()
                await c.screenshot(args.output/"turn-mobile.png")
                await c.evaluate("document.querySelector('#disconnect').click();true")
                await c.wait("!document.querySelector('#remote-video').srcObject")
                await c.evaluate("document.querySelector('#logout').click();true")
                # Full URL is an immutable, short-lived fixture grant; the
                # controller removes the secret fragment on initial parsing.
                link=ready["link"]
                if link.startswith("#"):link=origin+"/"+link
                assert urllib.parse.urlsplit(link).netloc==urllib.parse.urlsplit(origin).netloc
                await c.call("Page.navigate",url="about:blank")
                await c.call("Page.navigate",url=link)
                guest=await video()
                if args.without_webcrypto_ed25519:assert await c.evaluate("window.__fixtureEd25519Absent===true")
                assert await c.evaluate("location.hash==='' && document.querySelector('#display-select').hidden")
                if desktop:
                    assert (guest["second"]["width"],guest["second"]["height"])==(640,360),guest
                    await c.wait("document.querySelector('#enable-input').getAttribute('aria-pressed')==='true'",12)
                    assert await c.evaluate("!document.querySelector('#share-expiry').hidden && document.querySelector('#privacy').hidden")
                    pointer_observer=subprocess.Popen(["stdbuf","-oL","xev","-root","-event","button","-event","keyboard"],
                        env={**os.environ,**desktop.env},stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True)
                    await asyncio.sleep(.2)
                    center=await c.evaluate("""(()=>{const r=document.querySelector('#surface').getBoundingClientRect();
                        return {x:r.x+r.width/2,y:r.y+r.height/2};})()""")
                    def fingers(span):
                        return [{"x":center["x"]+offset,"y":center["y"],"id":i}
                                for i,offset in enumerate((-span,span))]
                    await c.call("Input.dispatchTouchEvent",type="touchStart",touchPoints=fingers(23))
                    await c.call("Input.dispatchTouchEvent",type="touchMove",touchPoints=fingers(59))
                    await c.wait("document.querySelector('#zoom').getAttribute('aria-pressed')==='true'")
                    await c.call("Input.dispatchTouchEvent",type="touchEnd",touchPoints=[])
                    point=await c.evaluate("""(()=>{const screen=document.querySelector('#surface').getBoundingClientRect();
                        return {x:screen.x+screen.width*.74,y:screen.y+screen.height*.50,id:3};})()""")
                    expected=await c.evaluate(f"""(()=>{{const v=document.querySelector('#remote-video');
                        const r=v.getBoundingClientRect();const scale=Math.min(r.width/v.videoWidth,r.height/v.videoHeight);
                        const width=scale*v.videoWidth;const left=r.left+(r.width-width)/2;
                        return ({point['x']}-left)/width;}})()""")
                    await c.call("Input.dispatchTouchEvent",type="touchStart",touchPoints=[point])
                    await asyncio.sleep(.08)
                    await c.call("Input.dispatchTouchEvent",type="touchEnd",touchPoints=[])
                    await c.evaluate("document.querySelector('#keyboard').click();true")
                    await c.wait("document.activeElement===document.querySelector('#typing')")
                    await c.call("Input.insertText",text="a")
                    await asyncio.sleep(.3)
                    await c.evaluate("document.querySelector('#keyboard').click();true")
                    stop(pointer_observer)
                    events=pointer_observer.stdout.read()
                    assert events.count("ButtonPress event")==1 and events.count("ButtonRelease event")==1,"expected one click after the pinch"
                    assert events.count("KeyPress event")==1 and events.count("KeyRelease event")==1 \
                        and events.count("keysym 0x61, a")==2,"expected one soft-keyboard press and release"
                    position=subprocess.check_output(["xdotool","getmouselocation","--shell"],
                        env={**os.environ,**desktop.env},text=True,timeout=5)
                    actual=int(next(line.split("=")[1] for line in position.splitlines() if line.startswith("X=")))
                    assert abs(actual-round(expected*1279))<8,(actual,expected)
                else:
                    assert await c.evaluate("document.querySelector('#enable-input').disabled")
                await c.screenshot(args.output/"link-mobile.png")
                if desktop:
                    await c.evaluate("document.querySelector('#zoom').click();true")
                    assert await c.evaluate("document.querySelector('#zoom').getAttribute('aria-pressed')==='false'")
                for width,height in [(320,640),(844,390)]:
                    await c.call("Emulation.setDeviceMetricsOverride",width=width,height=height,
                                 deviceScaleFactor=1,mobile=True,screenOrientation={
                                     "type":"portraitPrimary" if height>width else "landscapePrimary",
                                     "angle":0 if height>width else 90,
                                 })
                    layout="""(()=>{const v=document.querySelector('#remote-video');
                        const screen=document.querySelector('#surface').getBoundingClientRect();
                        const dock=document.querySelector('#session-controls').getBoundingClientRect();
                        const end=document.querySelector('#disconnect').getBoundingClientRect();
                        return {stage:screen.height,right:end.right,bottom:end.bottom,width:innerWidth,height:innerHeight,
                            dockLeft:dock.left,screenRight:screen.right,
                            pictureHeight:Math.min(screen.height,screen.width*v.videoHeight/v.videoWidth),
                            scrollWidth:document.documentElement.scrollWidth,scrollHeight:document.documentElement.scrollHeight};})()"""
                    landscape="&& m.pictureHeight>=270 && m.dockLeft>=m.screenRight-1" if width>height else ""
                    try:
                        await c.wait(f"""((m)=>m.stage>120 && m.right<=m.width && m.bottom<=m.height &&
                            m.scrollWidth<=m.width && m.scrollHeight<=m.height+1 {landscape})({layout})""",5)
                    except RuntimeError as error:
                        raise AssertionError(await c.evaluate(layout)) from error
                landscape_height=round((await c.evaluate(layout))["pictureHeight"])
                await c.screenshot(args.output/"link-landscape.png")
                await c.evaluate("""document.querySelector('#viewer').requestFullscreen=()=>Promise.reject(new Error('fixture'));
                    document.querySelector('#fullscreen').click();true""")
                await c.wait("document.body.dataset.immersive==='true'")
                await c.evaluate("document.querySelector('#fullscreen').click();true")
                await c.wait("!document.body.dataset.immersive")
                if args.hold_seconds:
                    until=time.monotonic()+args.hold_seconds
                    frames=guest["second"]["frames"]
                    while (remaining:=until-time.monotonic())>0:
                        await asyncio.sleep(min(10,remaining))
                        current=await c.evaluate("""(()=>{const v=document.querySelector('#remote-video');
                            if (document.querySelector('#connection-status').dataset.state!=='streaming') return 0;
                            return v.getVideoPlaybackQuality().totalVideoFrames;})()""")
                        assert current>frames,"the active browser share stopped decoding during the hold"
                        frames=current
                # Revocation must end a live media path, not only prevent
                # subsequent use of the invitation.
                (fixture/"revoke").touch()
                await wait_file(fixture/"revoked",host,20)
                await c.wait("!document.querySelector('#remote-video').srcObject",15)
                await c.call("Page.navigate",url=link)
                await c.wait("document.querySelector('#connection-status').dataset.state==='error'",15)
                assert await c.evaluate("!document.querySelector('#remote-video').srcObject")
                if desktop:
                    (fixture/"expire-link").touch()
                    await wait_file(fixture/"expiring-link",host,15)
                    fresh=(fixture/"expiring-link").read_text()
                    await c.call("Page.navigate",url=fresh)
                    await c.wait("document.querySelector('#connection-status').dataset.state==='streaming'",12)
                    await c.wait("!document.querySelector('#remote-video').srcObject",18)
                    await c.call("Page.navigate",url=fresh)
                    await c.wait("document.querySelector('#connection-status').dataset.state==='error'",15)
                receipt={"account":"passed","link":"passed","guest_view_only":not args.controlled_link,"live_revoke":True,
                         "automatic_link_playback":True,"touch_to_isolated_desktop":args.controlled_link,
                         "pinch_and_transformed_touch":args.controlled_link,
                         "soft_keyboard_hid_fallback":args.controlled_link,
                         "active_link_expiry":args.controlled_link,"layout_320px_and_landscape":True,
                         "landscape_picture_height":landscape_height,
                         "sustained_playback_seconds":args.hold_seconds,
                         "strict_udp_urls":args.strict_udp_urls,
                         "immersive_fallback":True,
                         "without_webcrypto_ed25519":args.without_webcrypto_ed25519,
                         "replay_rejected":True,"foreign_origin_rejected":True,"normal":normal,"guest":guest}
                (args.output/"receipt.json").write_text(json.dumps(receipt,indent=2)+"\n")
                print(json.dumps(receipt))
            (fixture/"stop").touch()
            host.wait(timeout=12)
            assert host.returncode==0,"Rust account fixture did not stop cleanly"
        finally:
            stop(pointer_observer)
            stop(browser)
            if host.poll() is None:
                (fixture/"stop").touch()
                try: host.wait(timeout=8)
                except subprocess.TimeoutExpired:stop(host)
            server.shutdown();server.server_close()
            if desktop:desktop.close()

if __name__=="__main__":
    p=argparse.ArgumentParser(description=__doc__)
    executable=p.add_mutually_exclusive_group()
    executable.add_argument("--test-exe",type=lambda x:Path(x).resolve())
    executable.add_argument("--fixture-exe",type=lambda x:Path(x).resolve())
    p.add_argument("--page",type=lambda x:Path(x).resolve(),default=Path("dist/web-client").resolve())
    p.add_argument("--chrome",default=shutil.which("google-chrome") or shutil.which("chromium"))
    p.add_argument("--output",type=Path,required=True)
    p.add_argument("--force-relay",action="store_true",help="test actual TURN relay without direct ICE fallback")
    p.add_argument("--controlled-link",action="store_true",help="verify scoped touch input and expiry in a private Xvfb desktop")
    p.add_argument("--without-webcrypto-ed25519",action="store_true",help="exercise guest key fallback in the browser")
    p.add_argument("--strict-udp-urls",action="store_true",help="exercise browser builds that reject TURN query strings")
    p.add_argument("--hold-seconds",default=0,type=int,help="check playback progress while holding the guest session, up to 90 seconds")
    args=p.parse_args()
    if not 0<=args.hold_seconds<=90:
        p.error("--hold-seconds must be between 0 and 90")
    asyncio.run(run(args))

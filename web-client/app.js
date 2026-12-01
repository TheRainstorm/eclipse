import { createInput } from "./input.js";

const el = (id) => document.getElementById(id);
const video = el("remote-video"),
  surface = el("surface"),
  viewer = el("viewer");
const routeButtons = [...document.querySelectorAll("[data-route]")];
let route = "turn",
  current = null,
  account = null,
  accountLife = null,
  login = null,
  protocol = null;
let incomingLink = location.hash;
const supported =
  location.protocol === "https:" &&
  window.isSecureContext &&
  "RTCPeerConnection" in window &&
  "MediaStream" in window &&
  "WebSocket" in window;
if (incomingLink && supported)
  history.replaceState(history.state, "", location.pathname + location.search);

function status(state, label) {
  el("connection-status").dataset.state = state;
  el("status-text").textContent = label;
}
function notice(message = "") {
  el("notice").textContent = message;
  el("notice").hidden = !message;
  if (route === "ip" && message.includes("主机身份已变更"))
    el("lan-advanced").open = true;
}
function readable(error) {
  const text = typeof error === "string" ? error : error?.message;
  return (text || "连接未完成，请检查主机、网络及授权。")
    .replace(/#[^\s]*/g, "#…")
    .replace(/(wss?:\/\/)[^\s/@]+@/gi, "$1…@")
    .replace(/((?:secret|key|token|password)=)[^&\s]+/gi, "$1…")
    .replace(/[a-f\d]{64,}/gi, "…")
    .slice(0, 300);
}
async function api() {
  if (!supported)
    throw Error("请使用支持 WebRTC 的浏览器，通过可信 HTTPS 网站打开控制端。");
  try {
    return (protocol ||= await import("./protocol.js"));
  } catch {
    throw Error("无法加载连接模块，请检查网页和配套协议资源是否完整。");
  }
}
function routeUI() {
  const busy = Boolean(current),
    loggingIn = Boolean(login);
  const sharing = document.body.hasAttribute("data-share-view");
  let lan = false;
  try {
    lan = Boolean(protocol?.ipEndpoint(el("address").value).startsWith("ws:"));
  } catch (_) { /* The user is still editing the address. */ }
  el("lan-options").hidden = !lan;
  el("ip-hint").hidden = lan;
  el("connect-panel").hidden = busy || sharing;
  el("return-home").hidden = busy || !sharing;
  el("routes").hidden = busy;
  for (const b of routeButtons)
    b.setAttribute("aria-pressed", String(route === b.dataset.route));
  el("ip-form").hidden = busy || route !== "ip";
  el("turn-form").hidden = busy || route !== "turn" || Boolean(account);
  el("directory").hidden = busy || route !== "turn" || !account;
  el("pair-options").hidden =
    busy || route === "link" || (route === "ip" && lan) || (route === "turn" && !account);
  el("link-form").hidden = busy || route !== "link";
  el("paste-link").hidden = Boolean(incomingLink);
  el("session-actions").hidden = !busy;
  el("disconnect").textContent = current?.handle ? "断开" : "取消";
  el("cancel-login").hidden = !loggingIn;
  el("turn-form").querySelector("[type=submit]").disabled =
    loggingIn || !supported;
  el("session-controls").hidden = !current?.handle;
}
function closeAccount() {
  login?.abort();
  login = null;
  accountLife?.abort();
  accountLife = null;
  account?.close?.();
  account = null;
  el("devices").replaceChildren();
  el("password").value = "";
}
function chooseRoute(next) {
  if (current) return;
  if (next !== "turn") closeAccount();
  if (next !== "link") incomingLink = "";
  el("pair-password").value = "";
  el("lan-password").value = "";
  el("lan-repair").checked = false;
  route = next;
  notice();
  status("ready", "未连接");
  routeUI();
}
for (const b of routeButtons)
  b.addEventListener("click", () => chooseRoute(b.dataset.route));

el("pair-method").addEventListener("change", () => {
  el("pair-password-row").hidden = el("pair-method").value !== "password";
  el("pair-password").value = "";
});
function shareDetails(raw) {
  const params = new URLSearchParams(raw.replace(/^#/, ""));
  let endpoint;
  try {
    endpoint = new URL(params.get("server"));
  } catch {
    throw Error("共享链接中的服务器地址无效。");
  }
  const target = params.get("target"),
    host = params.get("host");
  const required = ["server", "target", "host", "id", "secret", "key"];
  const scoped = params.get("v") === "2";
  if (scoped) required.push("v", "expires");
  if (
    endpoint.protocol !== "wss:" ||
    endpoint.username ||
    endpoint.password ||
    [...params].length !== required.length ||
    !required.every(
      (name) => params.getAll(name).length === 1 && params.get(name),
    ) ||
    (scoped && !/^[1-9]\d{0,11}$/.test(params.get("expires"))) ||
    !/^[a-f0-9]{64}$/.test(target || "") ||
    !/^[a-f0-9]{64}$/.test(host || "")
  ) {
    throw Error("共享链接不完整，请从主机重新获取。");
  }
  const shorten = (id) => id.slice(0, 12) + "…" + id.slice(-4);
  return {
    server: endpoint.host,
    target: shorten(target),
    host: target === host ? null : shorten(host),
    expires: scoped ? Number(params.get("expires")) * 1000 : null,
  };
}
function confirmLink(raw) {
  const { server, target, host } = shareDetails(raw);
  incomingLink = raw;
  if (!current) chooseRoute("link");
  else notice("已收到新的共享链接。结束本次连接后即可查看并确认。");
  el("link-hint").textContent =
    "服务器 " +
    server +
    "，目标设备 " +
    target +
    (host ? "，媒体主机 " + host : "") +
    "。确认后开始连接。";
}
if (incomingLink) {
  try {
    confirmLink(incomingLink);
    if (supported) queueMicrotask(openShare);
  } catch (error) {
    incomingLink = "";
    chooseRoute("link");
    status("error", "链接无效");
    notice(readable(error));
  }
}
window.addEventListener("hashchange", () => {
  const hash = location.hash;
  if (!hash) return;
  if (supported)
    history.replaceState(history.state, "", location.pathname + location.search);
  try {
    confirmLink(hash);
    if (supported && !current) openShare();
  } catch (error) {
    notice(readable(error));
  }
});
function renderDirectory(owner, devices) {
  if (owner !== account) return;
  const list = el("devices");
  list.replaceChildren();
  for (const device of Array.isArray(devices) ? devices : []) {
    if (typeof device.device !== "string") continue;
    const name = device.name || device.device.slice(0, 12);
    const li = document.createElement("li"),
      b = document.createElement("button");
    b.type = "button";
    b.textContent = name;
    b.title = device.device;
    b.addEventListener("click", () => {
      if (account === owner)
        connect(name, (options) => owner.connect(device.device, options));
    });
    li.append(b);
    list.append(li);
  }
  if (!list.children.length) {
    const li = document.createElement("li"),
      p = document.createElement("p");
    p.textContent = "目前没有可连接的在线设备。";
    li.append(p);
    list.append(li);
  }
}
el("turn-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  if (login || current || account) return;
  const pending = new AbortController();
  login = pending;
  const server = el("server").value.trim(),
    email = el("email").value.trim();
  let password = el("password").value;
  el("password").value = "";
  status("connecting", "登录中");
  notice();
  routeUI();
  try {
    const sdk = await api();
    if (pending.signal.aborted) return;
    const result = sdk.loginTurn(server, email, password, {
      signal: pending.signal,
    });
    password = "";
    const owner = await result;
    if (login !== pending) {
      owner.close?.();
      return;
    }
    account = owner;
    accountLife = pending;
    renderDirectory(owner, owner.devices);
    status("ready", "已登录");
  } catch (error) {
    if (login === pending) {
      notice(readable(error));
      status("error", "登录失败");
    }
  } finally {
    password = "";
    if (login === pending) login = null;
    routeUI();
  }
});
el("refresh").addEventListener("click", async () => {
  const owner = account;
  if (!owner) return;
  el("refresh").disabled = true;
  try {
    const devices = await owner.refresh();
    renderDirectory(owner, devices ?? owner.devices);
  } catch (error) {
    if (owner === account) notice(readable(error));
  } finally {
    el("refresh").disabled = false;
  }
});
el("logout").addEventListener("click", () => {
  closeAccount();
  chooseRoute("turn");
});

function send(packet) {
  const s = current;
  if (!s?.handle || s.closing) return;
  try {
    const result = s.handle.sendControl(packet);
    result?.catch?.((error) => {
      if (current === s) stop(s, readable(error));
    });
    return result !== false;
  } catch (error) {
    stop(s, readable(error));
  }
}
const input = createInput({
  surface,
  video,
  typing: el("typing"),
  keyPanel: el("special-keys"),
  send,
  note: (message) => {
    el("key-note").textContent = message || "修饰键作用于下一次按键。";
  },
  zoomChanged: (magnified) => {
    el("zoom").setAttribute("aria-pressed", String(magnified));
    el("zoom").textContent = magnified ? "适屏" : "放大";
  },
});
el("zoom").addEventListener("click", () => input.toggleZoom());
const privacyViews = {
  screen: [
    "blank-screen",
    "screen-state",
    "screen_supported",
    "screen_owned",
    "screen_active",
  ],
  speaker: [
    "mute-host",
    "speaker-state",
    "mute_supported",
    "mute_owned",
    "mute_active",
  ],
};
function controls(s) {
  if (s !== current) return;
  updateDisplays(s);
  const connected = Boolean(s.handle);
  const grant = s.handle?.permissions;
  el("privacy").hidden = Boolean(s.share);
  const keyboard = Boolean(
    grant?.control && (!grant.details || grant.details.keyboard),
  );
  const mouse = Boolean(
    grant?.control && (!grant.details || grant.details.mouse),
  );
  const active = Boolean(
    (keyboard || mouse) &&
      s.playing &&
      !s.switching &&
      s.inputWanted &&
      s.inputState?.available &&
      s.inputState.enabled,
  );
  const canZoom = connected && s.playing && !s.switching;
  input.setViewReady(canZoom);
  el("zoom").disabled = !canZoom;
  input.setTextReady(connected && Boolean(s.handle.textInput));
  input.setEnabled(active, keyboard, mouse);
  el("enable-input").disabled =
    !(keyboard || mouse) || s.switching || !s.inputState?.available || s.inputPending;
  el("enable-input").setAttribute("aria-pressed", String(active));
  el("input-options").hidden = !active || !mouse;
  el("keyboard").disabled = !active || !keyboard;
  if (!active || !keyboard) {
    const wasTyping = !el("key-panel").hidden;
    el("key-panel").hidden = true;
    el("keyboard").setAttribute("aria-expanded", "false");
    if (wasTyping) matchViewport();
  }
  el("control-state").textContent = active
    ? "可控制"
    : s.inputPending
      ? "等待输入授权"
      : !s.handle ? "连接中" : "仅观看";
  el("sound").disabled =
    !connected ||
    !s.stream
      ?.getAudioTracks()
      .some((t) => t.readyState === "live" && !t.muted);
  el("sound").setAttribute("aria-pressed", String(!video.muted));
  el("sound").textContent = video.muted ? "播放声音" : "关闭本地声音";
  for (const [
    kind,
    [button, label, support, ownership, effect],
  ] of Object.entries(privacyViews)) {
    const p = s.privacy,
      owned = Boolean(p?.[ownership]);
    const supported = Boolean(
      p?.[support] && (kind !== "speaker" || p.mute_preserves_stream),
    );
    el(button).setAttribute("aria-pressed", String(owned));
    el(button).disabled =
      !connected ||
      !!s.privacyPending ||
      !(owned || (supported && p.can_change && grant?.control));
    el(label).textContent =
      s.privacyPending?.kind === kind
        ? "等待主机确认"
        : !p
          ? "主机未提供状态"
          : owned
            ? p[effect]
              ? "本次已启用"
              : "主机效果已停止"
            : !supported
              ? kind === "speaker"
                ? "未提供独立外放静音"
                : "主机不支持"
              : !p.can_change || !grant?.control
                ? "当前会话无权限"
                : p[effect]
                  ? "其他会话已启用"
                  : "关闭";
  }
}
const displaySelect = el("display-select");
function updateDisplays(s) {
  const handle = s?.handle;
  const catalog = handle?.catalog;
  displaySelect.hidden = !catalog || catalog.screens.length < 2 ||
    handle.serverManaged || handle.options.sharedLink;
  if (displaySelect.hidden) return;
  const signature = JSON.stringify(catalog.screens);
  if (displaySelect.dataset.catalog !== signature) {
    displaySelect.replaceChildren(...catalog.screens.map((screen) => {
      const option = document.createElement("option");
      option.value = screen.id;
      option.textContent = screen.display_name || `显示器 ${screen.id + 1}`;
      return option;
    }));
    displaySelect.dataset.catalog = signature;
  }
  displaySelect.disabled = Boolean(handle.displayChange);
  displaySelect.value = String(handle.displayChange?.id ?? catalog.current);
}
displaySelect.addEventListener("change", () => {
  if (!current?.handle?.selectDisplay(Number(displaySelect.value)))
    notice("主机当前无法切换到此显示器。");
  updateDisplays(current);
});

function onDisplayChange(s, state) {
  if (s !== current) return;
  if (state === "switching") {
    s.switching = true;
    s.awaitingDisplay = true;
    s.resumeInput = s.inputWanted;
    s.inputWanted = false;
    s.inputPending = false;
    s.inputState = null;
    s.privacy = null;
    s.privacyPending = null;
    s.mediaNotified = false;
    input.resetZoom();
    s.needsTap = false;
    s.hasFrame = false;
    s.playing = false;
    clearFrameWait(s);
    clearTimeout(s.inputTimer);
    clearTimeout(s.privacyTimer);
    if (s.frameCallback != null) video.cancelVideoFrameCallback(s.frameCallback);
    s.frameCallback = null;
    const previous = s.stream;
    s.stream = null;
    video.srcObject = null;
    previous?.getTracks().forEach((track) => track.stop());
    el("resolution").textContent = "";
    el("placeholder").hidden = false;
    el("play").hidden = true;
    el("stage").textContent = "正在切换显示器";
    status("connecting", "正在切换显示器");
  } else if (state === "rejected") {
    notice("主机未能切换显示器。请检查该显示器是否仍在线。");
  } else if (s.switching) {
    s.switching = false;
    if (s.hasFrame) markFrame(s);
    waitForFrame(s);
  }
  controls(s);
}
function onControl(s, packet) {
  if (s !== current) return;
  if (packet.type === "input_status") {
    s.inputState = packet;
    if (
      s.inputPending &&
      (!packet.available || packet.enabled === s.inputWanted)
    ) {
      clearTimeout(s.inputTimer);
      s.inputPending = false;
    }
    if (!packet.available) s.inputWanted = false;
    if (s.resumeInput && packet.available && s.playing && !s.switching) {
      s.resumeInput = false;
      requestInput(s, true);
    }
  } else if (packet.type === "privacy_state" && packet.reply?.status) {
    s.privacy = packet.reply.status;
    if (s.privacyPending?.id === packet.reply.id) {
      if (packet.reply.error) notice(readable(packet.reply.error));
      s.privacyPending = null;
      clearTimeout(s.privacyTimer);
    }
  }
  controls(s);
}
for (const [kind, [button, , , ownership]] of Object.entries(privacyViews)) {
  el(button).addEventListener("click", () => {
    const s = current;
    if (!s?.handle || !s.privacy || el(button).disabled) return;
    try {
      const id = s.handle.setPrivacy(kind, !s.privacy[ownership]);
      if (id == null) {
        notice("主机暂时不能接受这个请求，请稍后再试。");
        return;
      }
      s.privacyPending = { id, kind };
      controls(s);
      s.privacyTimer = setTimeout(() => {
        if (s === current && s.privacyPending?.id === id) {
          s.privacyPending = null;
          controls(s);
          notice("主机未确认这项隐私设置。");
        }
      }, 10000);
    } catch (error) {
      notice(readable(error));
    }
  });
}
function requestInput(s, enabled) {
  if (!s?.handle || !s.inputState?.available || s.inputPending || s.switching) return;
  s.inputWanted = enabled;
  s.inputPending = true;
  controls(s);
  if (!send({ type: "request_input", enabled: s.inputWanted })) {
    s.inputPending = false;
    s.inputWanted = false;
    if (current === s) {
      controls(s);
      notice("输入请求未发送，请检查当前授权和连接。");
    }
    return;
  }
  s.inputTimer = setTimeout(() => {
    if (s !== current || !s.inputPending) return;
    s.inputPending = false;
    s.inputWanted = false;
    controls(s);
    send({ type: "request_input", enabled: false });
    notice("主机未确认输入控制。");
  }, 8000);
}
el("enable-input").addEventListener("click", () => {
  const s = current;
  if (s) requestInput(s, !(s.inputWanted && s.inputState?.enabled));
});
el("keyboard").addEventListener("click", () => {
  const open = el("key-panel").hidden;
  el("key-panel").hidden = !open;
  el("keyboard").setAttribute("aria-expanded", String(open));
  if (open) el("typing").focus();
  else {
    input.release();
    surface.focus();
  }
  matchViewport();
});
function matchViewport() {
  const viewport = window.visualViewport;
  const root = document.documentElement.style;
  if (current && !el("key-panel").hidden && viewport?.scale === 1)
    root.setProperty("--visible-height", Math.round(viewport.height) + "px");
  else
    root.removeProperty("--visible-height");
}
window.visualViewport?.addEventListener("resize", matchViewport);
for (const mode of ["direct", "trackpad"])
  el(mode).addEventListener("click", () => {
    input.setMode(mode);
    for (const value of ["direct", "trackpad"])
      el(value).setAttribute("aria-pressed", String(value === mode));
    el("gesture-hint").textContent = mode === "direct"
      ? "轻点点击，长按右键，双指捏合可放大。"
      : "滑动移动指针，轻点点击，双指滑动滚动。";
  });
el("sound").addEventListener("click", async () => {
  const s = current;
  if (!s?.stream?.getAudioTracks().length) return;
  video.muted = !video.muted;
  try {
    await video.play();
  } catch {
    if (s === current) {
      video.muted = true;
      notice("浏览器未允许声音播放，请重试。");
    }
  }
  if (s === current) controls(s);
});

function fullscreenUI() {
  const active = document.fullscreenElement === viewer || document.body.hasAttribute("data-immersive");
  const button = el("fullscreen");
  button.hidden = !(active || current?.playing);
  button.textContent = active ? "退出全屏" : "全屏";
  button.setAttribute("aria-pressed", String(active));
}
el("fullscreen").addEventListener("click", async () => {
  if (document.fullscreenElement === viewer) {
    await document.exitFullscreen().catch(() => {});
  } else if (document.body.hasAttribute("data-immersive")) {
    delete document.body.dataset.immersive;
  } else if (document.fullscreenEnabled && viewer.requestFullscreen) {
    try { await viewer.requestFullscreen(); }
    catch (_) { if (current) document.body.dataset.immersive = "true"; }
  } else {
    document.body.dataset.immersive = "true";
  }
  fullscreenUI();
});
document.addEventListener("fullscreenchange", fullscreenUI);
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && document.body.hasAttribute("data-immersive")) {
    delete document.body.dataset.immersive;
    fullscreenUI();
  }
});

async function refreshNetwork(s) {
  if (s !== current || !s.playing || s.statsBusy || s.switching) return;
  s.statsBusy = true;
  try {
    const stats = await s.handle.stats();
    if (s !== current || !s.playing || s.switching || !stats.path) return;
    const route = el("net-route");
    route.dataset.path = stats.path;
    route.textContent = stats.path === "relay" ? "中继" : "直连";
    route.hidden = false;
    const fps = stats.fps ? " · " + Math.round(stats.fps) + " fps" : "";
    el("resolution").textContent = video.videoWidth + " × " + video.videoHeight + fps;
  } catch (_) {
    // Stats availability varies by browser and does not affect playback.
  } finally {
    s.statsBusy = false;
  }
}

function clearFrameWait(s) {
  clearTimeout(s.frameTimer);
  s.frameTimer = null;
}
function waitForFrame(s) {
  if (s !== current || !s.handle || s.needsTap || s.playing || s.switching || s.frameTimer != null) return;
  status("connecting", "等待画面");
  el("stage").textContent = s.awaitingDisplay ? "等待新显示器画面" : "等待视频首帧";
  s.frameTimer = setTimeout(() => stop(s, s.awaitingDisplay
    ? "切换后未收到新显示器的画面。"
    : "媒体已连接，但没有收到可播放的视频帧。"), 30000);
}
function markFrame(s) {
  if (s !== current || !s.stream?.getVideoTracks().length || !video.videoWidth || !video.videoHeight) return;
  s.hasFrame = true;
  if (!video.paused && !s.needsTap && !s.switching) {
    s.playing = true;
    s.awaitingDisplay = false;
    clearFrameWait(s);
    el("placeholder").hidden = true;
    el("play").hidden = true;
    el("resolution").textContent = video.videoWidth + " × " + video.videoHeight;
    status("streaming", "正在串流");
    if (s.handle && !s.mediaNotified) {
      s.mediaNotified = true;
      s.handle.mediaReady();
    }
    if (s.resumeInput && s.inputState?.available) {
      s.resumeInput = false;
      requestInput(s, true);
    }
    controls(s);
  }
  fullscreenUI();
}
function waitForPlay(s) {
  if (s !== current) return;
  clearFrameWait(s);
  s.needsTap = true;
  s.playing = false;
  el("placeholder").hidden = false;
  el("play").hidden = false;
  el("stage").textContent = "画面已就绪，点击播放";
  status("awaiting-play", "等待播放");
  controls(s);
}
async function play(s) {
  if (s !== current) return;
  const stream = s.stream;
  s.needsTap = false;
  el("play").hidden = true;
  waitForFrame(s);
  try {
    await video.play();
    if (s !== current || stream !== s.stream) return;
    if (s.hasFrame) markFrame(s);
    else waitForFrame(s);
  } catch (error) {
    if (s !== current || stream !== s.stream) return;
    if (error.name === "NotAllowedError") waitForPlay(s);
    else stop(s, "浏览器未能播放主机发送的视频。");
  }
}
el("play").addEventListener("click", () => {
  if (current) play(current);
});

function onTrack(s, track) {
  if (s !== current || s.life.signal.aborted) return;
  if (
    !["video", "audio"].includes(track?.kind) ||
    s.stream?.getTracks().includes(track)
  )
    return;
  if (!s.stream) {
    s.stream = new MediaStream();
    video.srcObject = s.stream;
  }
  const previous = s.stream.getTracks().find((t) => t.kind === track.kind);
  if (track.kind === "video")
    s.videoFramesAtAttach = video.getVideoPlaybackQuality?.().totalVideoFrames;
  if (previous) s.stream.removeTrack(previous);
  s.stream.addTrack(track);
  if (track.kind === "audio") {
    for (const event of ["mute", "unmute"])
      track.addEventListener(event, () => controls(s), {
        signal: s.life.signal,
      });
  }
  track.addEventListener(
    "ended",
    () => {
      if (s !== current || !s.stream?.getTracks().includes(track)) return;
      if (track.kind === "video") stop(s, "", "主机已结束画面共享");
      else {
        s.stream.removeTrack(track);
        controls(s);
      }
    },
    { signal: s.life.signal },
  );
  if (track.kind === "video") {
    s.hasFrame = false;
    s.playing = false;
    if (s.frameCallback != null)
      video.cancelVideoFrameCallback(s.frameCallback);
    if (video.requestVideoFrameCallback) {
      s.frameCallback = video.requestVideoFrameCallback(() => {
        s.frameCallback = null;
        markFrame(s);
      });
    }
    play(s);
  }
  controls(s);
}
function watchVideo(s) {
  const listen = (event, handler) =>
    video.addEventListener(event, handler, { signal: s.life.signal });
  // Decoded video can be ready before the browser delivers a compositor callback.
  const decodedFrame = () => {
    if (
      s.hasFrame ||
      !s.stream?.getVideoTracks().length ||
      video.readyState < HTMLMediaElement.HAVE_CURRENT_DATA ||
      video.currentTime <= 0
    )
      return;
    const frames = video.getVideoPlaybackQuality?.().totalVideoFrames;
    if (frames === undefined || frames > s.videoFramesAtAttach) markFrame(s);
  };
  listen("loadeddata", decodedFrame);
  listen("playing", decodedFrame);
  listen("timeupdate", decodedFrame);
  listen("resize", () => {
    if (s.hasFrame) markFrame(s);
    else decodedFrame();
  });
  listen("pause", () => {
    if (s.hasFrame && video.paused) waitForPlay(s);
  });
  listen("error", () => stop(s, "远程视频解码失败。"));
}
function stop(s, error = "", message = "已断开") {
  if (!s || current !== s || s.closing) return;
  s.closing = true;
  // A live channel can release immediately. Both peers also retire all input on close.
  if (s.inputWanted && s.inputState?.enabled) {
    try {
      s.handle
        ?.sendControl({ type: "input", event: { type: "release_all" } })
        ?.catch?.(() => {});
    } catch {}
  }
  input.setEnabled(false);
  input.setViewReady(false);
  input.resetZoom();
  input.release();
  current = null;
  s.life.abort();
  clearFrameWait(s);
  clearTimeout(s.inputTimer);
  clearTimeout(s.privacyTimer);
  clearInterval(s.shareClock);
  clearInterval(s.statsLoop);
  el("share-expiry").hidden = true;
  el("net-route").hidden = true;
  if (s.frameCallback != null) video.cancelVideoFrameCallback(s.frameCallback);
  try {
    s.handle?.close()?.catch?.(() => {});
  } catch {}
  video.pause();
  video.muted = true;
  video.srcObject = null;
  s.stream?.getTracks().forEach((t) => t.stop());
  el("peer-name").textContent = "远端画面";
  el("pairing").hidden = true;
  el("pair-pin").textContent = "";
  el("pair-hint").textContent = "";
  el("resolution").textContent = "";
  el("stage").textContent = s.share ? "分享已结束" : "等待设备连接";
  el("control-state").textContent = "未连接";
  el("placeholder").hidden = false;
  el("play").hidden = true;
  el("key-panel").hidden = true;
  el("typing").value = "";
  el("privacy").open = false;
  delete document.body.dataset.session;
  delete document.body.dataset.immersive;
  matchViewport();
  updateDisplays(null);
  if (document.fullscreenElement === viewer)
    document.exitFullscreen().catch(() => {});
  if (incomingLink) chooseRoute("link");
  const expired = s.share?.expires && s.share.expires <= Date.now();
  status(error ? "error" : "closed", expired ? "分享已到期" : error ? "连接失败" : message);
  notice(error);
  routeUI();
  fullscreenUI();
}
el("disconnect").addEventListener("click", () => {
  if (current) stop(current);
});
el("cancel-login").addEventListener("click", () => {
  if (login) {
    closeAccount();
    status("closed", "已取消");
    notice();
    routeUI();
  }
});
const stages = {
  connecting: "连接信令服务",
  authenticating: "验证设备身份",
  pairing: "等待主机批准",
  gathering: "正在收集网络路径",
  negotiating: "协商串流",
  connected: "等待视频首帧",
};
async function connect(name, factory, lan = false, share = null) {
  if (current) return;
  const s = {
    life: new AbortController(),
    inputWanted: false,
    inputPending: false,
    mediaNotified: false,
    needsTap: false,
    hasFrame: false,
    playing: false,
    closing: false,
    share,
  };
  current = s;
  document.body.dataset.session = "active";
  if (share?.expires) {
    const clock = el("share-expiry");
    clock.hidden = false;
    const update = () => {
      const n = Math.max(0, Math.ceil((share.expires - Date.now()) / 1000));
      clock.textContent = `剩余 ${Math.floor(n / 60)}:${String(n % 60).padStart(2, "0")}`;
    };
    update();
    s.shareClock = setInterval(update, 1000);
  }
  notice();
  el("peer-name").textContent = name;
  el("stage").textContent = "连接信令服务";
  el("control-state").textContent = "等待主机";
  el("pairing").hidden = true;
  const pairingMethod = route === "link" ? undefined : el("pair-method").value;
  let pairingPassword = lan
    ? el("lan-password").value
    : pairingMethod === "password" ? el("pair-password").value : undefined;
  const replaceLanPeer = lan && el("lan-repair").checked;
  el("pair-password").value = "";
  el("lan-password").value = "";
  el("lan-repair").checked = false;
  el("link-value").value = "";
  el("password").value = "";
  status("connecting", "连接中");
  routeUI();
  watchVideo(s);
  try {
    const sdk = await api();
    if (current !== s) return;
    const options = {
      pairingMethod,
      pairingPassword,
      replaceLanPeer,
      signal: s.life.signal,
      privacy: { blank_screen: false, mute_speakers: !share },
      onStatus(state, detail) {
        if (current !== s) return;
        if (state === "closed") {
          stop(s, "", "连接已结束");
          return;
        }
        if (state === "error" || state === "failed") {
          stop(s, readable(detail));
          return;
        }
        if (!s.playing && !s.needsTap) {
          el("stage").textContent =
            typeof detail === "string"
              ? readable(detail)
              : stages[state] || "正在建立连接";
        }
      },
      onPairing(request) {
        if (current !== s) return;
        if (!request) {
          el("pairing").hidden = true;
          el("pair-pin").textContent = "";
          el("pair-hint").textContent = "";
          return;
        }
        if (request.kind !== "pin") return;
        el("pairing").hidden = false;
        el("pair-pin").textContent = String(request.pin);
        el("pair-hint").textContent =
          "在 " + (request.deviceName || "被控端") + " 上输入此配对码。";
        status("pairing", "等待配对");
      },
      onTrack: (track) => onTrack(s, track),
      onControl: (packet) => onControl(s, packet),
      onDisplayChange: (state) => onDisplayChange(s, state),
      onError: (error) => stop(s, readable(error)),
    };
    pairingPassword = undefined;
    let handle;
    try {
      handle = await factory(options, sdk);
    } finally {
      options.pairingPassword = undefined;
    }
    if (current !== s) {
      handle.close();
      return;
    }
    s.handle = handle;
    s.statsLoop = setInterval(() => void refreshNetwork(s), 1500);
    if (handle.peer?.name) el("peer-name").textContent = handle.peer.name;
    s.resumeInput = Boolean(share && handle.permissions.control);
    el("pairing").hidden = true;
    el("pair-pin").textContent = "";
    el("pair-hint").textContent = "";
    waitForFrame(s);
    controls(s);
    routeUI();
    if (s.hasFrame) markFrame(s);
  } catch (error) {
    if (current === s) stop(s, readable(error));
  } finally {
    pairingPassword = undefined;
  }
}
el("address").addEventListener("input", async () => {
  el("lan-password").value = "";
  el("lan-repair").checked = false;
  try { await api(); } catch (_) { return; }
  routeUI();
});
el("ip-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const address = el("address").value.trim();
  if (!address) return;
  try {
    const sdk = await api();
    if (route !== "ip" || current || address !== el("address").value.trim()) return;
    const endpoint = new URL(sdk.ipEndpoint(address));
    connect(endpoint.host, (options) => sdk.connectIP(address, options), endpoint.protocol === "ws:");
  } catch (error) {
    notice(error instanceof TypeError ? "请输入有效的主机名或 IP 地址。" : readable(error));
  }
});
function openShare() {
  if (!incomingLink || current || !supported || document.prerendering ||
      document.visibilityState !== "visible") return;
  let fragment = incomingLink;
  incomingLink = "";
  const details = shareDetails(fragment);
  document.body.dataset.shareView = "true";
  connect("临时共享", (options, sdk) => {
    const result = sdk.connectLink(fragment, options);
    fragment = "";
    return result;
  }, false, details);
}
document.addEventListener("visibilitychange", () => {
  if (route === "link") openShare();
});
el("link-form").addEventListener("submit", (e) => {
  e.preventDefault();
  if (incomingLink) {
    openShare();
    return;
  }
  const value = el("link-value").value.trim();
  el("link-value").value = "";
  try {
    const raw = value.startsWith("#") ? value : new URL(value).hash;
    confirmLink(raw);
    openShare();
  } catch (error) {
    notice(readable(error));
  }
});
window.addEventListener("pagehide", () => {
  incomingLink = "";
  if (current) stop(current);
  closeAccount();
});
if (!supported) {
  closeAccount();
  if (incomingLink) {
    document.body.dataset.shareView = "true";
    el("stage").textContent = "请用系统浏览器打开原链接";
  }
  status("error", "无法连接");
  notice(incomingLink
    ? "此浏览器无法播放分享。请在微信消息中将原链接用系统浏览器打开。"
    : "需要支持 WebRTC 的浏览器与可信 HTTPS 网站。");
  for (const button of document.querySelectorAll("form button"))
    button.disabled = true;
}
routeUI();

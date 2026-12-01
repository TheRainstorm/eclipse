const byId = (id) => document.getElementById(id);
const form = byId("authorization");
const codeInput = byId("access-code");
const connectButton = byId("connect");
const disconnectButton = byId("disconnect");
const playButton = byId("play");
const fullscreenButton = byId("fullscreen");
const viewer = byId("viewer");
const video = byId("remote-video");
const placeholder = byId("placeholder");
const status = byId("connection-status");
let current = null;

byId("host").textContent = location.host;

function setStatus(state, label, stageLabel) {
  status.dataset.state = state;
  byId("status-text").textContent = label;
  byId("stage-label").textContent = stageLabel;
}

function notice(message = "") {
  byId("notice").textContent = message;
  byId("notice").hidden = !message;
}

const sourceLabels = {
  unknown: ["视频预览", "主机授权的视频画面"],
  synthetic: ["合成测试图", "主机生成的合成测试画面"],
  desktop: ["实时桌面", "主机共享的实时桌面"],
};
function showSource(kind) {
  const [label, description] = sourceLabels[kind];
  const source = byId("viewer-source");
  source.dataset.source = kind;
  source.textContent = label;
  video.setAttribute("aria-label", description);
}

function checkBrowser() {
  if (location.protocol !== "https:" || !window.isSecureContext) {
    return "请使用主机提供的 HTTPS 地址，并在浏览器中验证服务器证书。";
  }
  if (!window.WebSocket || !window.RTCPeerConnection || !window.MediaStream) {
    return "此浏览器缺少 WebRTC 视频接收能力，请用支持 WebRTC 的浏览器打开。";
  }
  return "";
}

function checkFullscreen() {
  const inFullscreen =
    document.fullscreenElement === viewer || video.webkitDisplayingFullscreen;
  const available =
    (document.fullscreenEnabled && viewer.requestFullscreen) ||
    video.webkitEnterFullscreen;
  fullscreenButton.hidden = !(
    inFullscreen ||
    (available && video.videoWidth > 0 && current)
  );
  byId("fullscreen-label").textContent = inFullscreen ? "退出全屏" : "全屏";
}

fullscreenButton.addEventListener("click", async () => {
  try {
    if (document.fullscreenElement === viewer) await document.exitFullscreen();
    else if (video.webkitDisplayingFullscreen) video.webkitExitFullscreen();
    else if (document.fullscreenEnabled && viewer.requestFullscreen)
      await viewer.requestFullscreen();
    else if (video.webkitEnterFullscreen) video.webkitEnterFullscreen();
  } catch {
    notice("浏览器未允许切换全屏，可在当前窗口继续观看。");
  }
  checkFullscreen();
});
document.addEventListener("fullscreenchange", checkFullscreen);
video.addEventListener("webkitbeginfullscreen", checkFullscreen);
video.addEventListener("webkitendfullscreen", checkFullscreen);

function arm(session, milliseconds, message) {
  clearTimeout(session.timer);
  session.timer = setTimeout(
    () => end(session, "error", message),
    milliseconds,
  );
}

function end(session, state, message = "") {
  if (session !== current) return;
  current = null;
  session.life.abort();
  clearTimeout(session.timer);
  if (session.frameCallback != null)
    video.cancelVideoFrameCallback(session.frameCallback);
  session.pc?.close();
  session.stream?.getTracks().forEach((track) => track.stop());
  if (session.ws && session.ws.readyState < WebSocket.CLOSING)
    session.ws.close();
  video.pause();
  video.srcObject = null;
  showSource("unknown");
  byId("resolution").textContent = "";
  byId("session-info").textContent = "";
  playButton.hidden = true;
  placeholder.hidden = false;
  form.hidden = false;
  byId("active-controls").hidden = true;
  delete document.body.dataset.active;
  codeInput.value = "";
  setStatus(state, state === "error" ? "连接失败" : "已断开", "等待新连接");
  notice(message);
  if (document.fullscreenElement === viewer)
    document.exitFullscreen().catch(() => {});
  checkFullscreen();
}

function listen(session, target, event, handler) {
  target.addEventListener(event, handler, { signal: session.life.signal });
}

// Send one complete offer. Aborting a session removes its listener even if ICE
// gathering never finishes, so a later connection cannot inherit its callback.
function waitForCandidates(pc, signal) {
  return new Promise((resolve, reject) => {
    function finish() {
      pc.removeEventListener("icegatheringstatechange", changed);
      signal.removeEventListener("abort", finish);
      if (signal.aborted) reject(new DOMException("Cancelled", "AbortError"));
      else resolve();
    }
    function changed() {
      if (pc.iceGatheringState === "complete") finish();
    }
    if (signal.aborted) return finish();
    signal.addEventListener("abort", finish, { once: true });
    pc.addEventListener("icegatheringstatechange", changed);
    changed();
  });
}

function firstFrame(session) {
  if (
    session !== current ||
    session.recovering ||
    !video.videoWidth ||
    !video.videoHeight
  )
    return;
  // A paused video may still submit a poster frame to the compositor.
  session.observedFrame = true;
  if (video.paused || session.needsTap) return;
  session.awaitingFrame = false;
  session.hasFrame = true;
  session.needsTap = false;
  clearTimeout(session.timer);
  placeholder.hidden = true;
  playButton.hidden = true;
  byId("resolution").textContent = video.videoWidth + " × " + video.videoHeight;
  byId("session-info").textContent =
    "本次连接仅供观看。重新连接时需要新的授权码。";
  setStatus("streaming", "正在播放", "");
  checkFullscreen();
}

function requirePlayGesture(session) {
  session.needsTap = true;
  session.awaitingFrame = true;
  clearTimeout(session.timer);
  placeholder.hidden = false;
  playButton.hidden = false;
  setStatus("awaiting-play", "等待播放", "点击播放以开始观看");
}

async function play(session) {
  try {
    await video.play();
    if (session !== current) return;
    if (session.needsTap) {
      session.needsTap = false;
      playButton.hidden = true;
      setStatus("connecting", "等待画面", "等待视频首帧");
      arm(session, 20000, "没有收到可播放的视频帧，请检查两端的 UDP 网络。");
    }
    if (session.awaitingFrame) {
      if (session.observedFrame) firstFrame(session);
      else if (session.frameCallback == null) waitForFrame(session);
    }
  } catch (error) {
    if (session !== current) return;
    if (error.name === "NotAllowedError") {
      requirePlayGesture(session);
    } else {
      end(session, "error", "此浏览器未能播放主机发送的 H.264 视频。");
    }
  }
}

function waitForFrame(session) {
  session.awaitingFrame = true;
  session.observedFrame = false;
  if (typeof video.requestVideoFrameCallback !== "function") return;
  if (session.frameCallback != null)
    video.cancelVideoFrameCallback(session.frameCallback);
  session.frameCallback = video.requestVideoFrameCallback(() => {
    session.frameCallback = null;
    firstFrame(session);
  });
}

function attachVideo(session, event) {
  if (session !== current) return;
  if (event.track.kind !== "video" || session.stream) {
    end(session, "error", "主机发送了不符合预览协议的媒体轨道。");
    return;
  }
  session.stream = new MediaStream([event.track]);
  video.srcObject = session.stream;
  listen(session, event.track, "ended", () =>
    end(session, "closed", "主机已结束视频预览。"),
  );
  listen(session, video, "error", () =>
    end(session, "error", "视频解码失败，请检查浏览器的 H.264 支持。"),
  );
  if (typeof video.requestVideoFrameCallback !== "function") {
    const checkFrame = () => {
      if (
        session.awaitingFrame &&
        !video.paused &&
        video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA &&
        video.currentTime > 0
      )
        firstFrame(session);
    };
    listen(session, video, "playing", checkFrame);
    listen(session, video, "timeupdate", checkFrame);
  }
  waitForFrame(session);
  listen(session, video, "pause", () => {
    if (session.hasFrame && video.paused) requirePlayGesture(session);
  });
  listen(session, video, "resize", () => {
    if (session.hasFrame && video.videoWidth > 0) {
      byId("resolution").textContent =
        video.videoWidth + " × " + video.videoHeight;
    }
    checkFullscreen();
  });
  play(session);
}

function transportChanged(session) {
  if (session !== current) return;
  switch (session.pc.connectionState) {
    case "failed":
      end(
        session,
        "error",
        "媒体连接失败，请检查到主机的 UDP 路径后重新获取授权码。",
      );
      break;
    case "disconnected":
      session.recovering = true;
      setStatus("connecting", "连接中断", "正在尝试恢复视频");
      arm(session, 10000, "媒体连接未恢复，请使用新的授权码重连。");
      break;
    case "connected":
      if (session.recovering) {
        session.recovering = false;
        if (session.needsTap) {
          clearTimeout(session.timer);
          setStatus("awaiting-play", "等待播放", "点击播放以开始观看");
        } else {
          setStatus("connecting", "等待画面", "等待视频恢复");
          arm(session, 15000, "连接恢复后未收到视频帧，请重新获取授权码。");
          if (session.stream) waitForFrame(session);
        }
      }
      break;
    case "closed":
      end(session, "closed", "媒体连接已结束。");
      break;
  }
}

async function offer(session) {
  session.phase = "gathering";
  setStatus("connecting", "协商中", "正在准备视频连接");
  arm(session, 20000, "视频协商超时，请检查主机与浏览器能否直接通信。");
  const pc = new RTCPeerConnection({ iceServers: [] });
  session.pc = pc;
  listen(session, pc, "track", (event) => attachVideo(session, event));
  listen(session, pc, "connectionstatechange", () => transportChanged(session));
  const receiver = pc.addTransceiver("video", { direction: "recvonly" });
  const caps = window.RTCRtpReceiver?.getCapabilities?.("video");
  if (caps && receiver.setCodecPreferences) {
    const h264 = caps.codecs.filter(
      (codec) => codec.mimeType.toLowerCase() === "video/h264",
    );
    if (!h264.length) {
      end(session, "error", "当前浏览器没有可用的 H.264 解码器。");
      return;
    }
    receiver.setCodecPreferences(h264);
  }
  const proposal = await pc.createOffer();
  if (session !== current) return;
  await pc.setLocalDescription(proposal);
  await waitForCandidates(pc, session.life.signal);
  if (session !== current) return;
  session.phase = "answer";
  session.ws.send(
    JSON.stringify({ v: 1, type: "offer", sdp: pc.localDescription.toJSON() }),
  );
  arm(session, 20000, "主机未完成视频协商，请重新获取授权码。");
}

const serverErrors = {
  unauthorized: "授权码无效、已用或已过期，请从主机重新获取。",
  invalid_offer:
    "浏览器与主机未能协商出可用的 UDP 视频路径或 H.264 格式，请检查网络和浏览器支持。",
  preview_failed: "主机未能完成这次视频预览，请检查主机提示并重新获取授权码。",
};

async function receive(session, event) {
  if (session !== current) return;
  try {
    if (typeof event.data !== "string" || event.data.length > 256 * 1024)
      throw new Error();
    const msg = JSON.parse(event.data);
    if (msg?.v !== 1) throw new Error();
    if (msg.type === "error") {
      const message = Object.prototype.hasOwnProperty.call(
        serverErrors,
        msg.code,
      )
        ? serverErrors[msg.code]
        : "主机拒绝或结束了本次请求，请检查主机提示。";
      end(session, "error", message);
    } else if (msg.type === "ready" && session.phase === "auth") {
      const kind = msg.source === undefined ? "synthetic" : msg.source;
      if (kind !== "synthetic" && kind !== "desktop") throw new Error();
      showSource(kind);
      await offer(session);
    } else if (
      msg.type === "answer" &&
      session.phase === "answer" &&
      msg.sdp?.type === "answer" &&
      typeof msg.sdp.sdp === "string"
    ) {
      session.phase = "media";
      setStatus("connecting", "等待画面", "等待视频首帧");
      arm(session, 25000, "没有收到可播放的视频帧，请检查两端的 UDP 网络。");
      await session.pc.setRemoteDescription({
        type: "answer",
        sdp: msg.sdp.sdp,
      });
    } else {
      throw new Error();
    }
  } catch {
    end(
      session,
      "error",
      "未能完成视频协议协商，请检查主机版本以及浏览器的 WebRTC 支持。",
    );
  }
}

form.addEventListener("submit", (event) => {
  event.preventDefault();
  if (current || checkBrowser()) return;
  let code = codeInput.value.trim();
  if (!/^[a-f\d]{64}$/i.test(code)) {
    notice("请粘贴完整的 64 个十六进制字符。");
    codeInput.focus();
    return;
  }
  const session = {
    life: new AbortController(),
    phase: "opening",
    hasFrame: false,
    needsTap: false,
  };
  current = session;
  codeInput.value = "";
  notice();
  form.hidden = true;
  byId("active-controls").hidden = false;
  byId("session-info").textContent = "正在使用本次授权建立连接。";
  document.body.dataset.active = "";
  disconnectButton.focus({ preventScroll: true });
  setStatus("connecting", "连接中", "正在连接主机");
  arm(session, 15000, "连接或授权超时，请确认主机预览入口仍在运行。");
  try {
    const url = new URL("/v1/browser", window.location.origin);
    url.protocol = "wss:";
    session.ws = new WebSocket(url);
    listen(session, session.ws, "open", () => {
      session.phase = "auth";
      session.ws.send(
        JSON.stringify({
          v: 1,
          type: "authenticate",
          code: code.toLowerCase(),
        }),
      );
      code = "";
    });
    listen(session, session.ws, "message", (message) =>
      receive(session, message),
    );
    listen(session, session.ws, "error", () =>
      end(
        session,
        "error",
        "无法连接主机的安全信令入口，请检查地址、证书和服务状态。",
      ),
    );
    listen(session, session.ws, "close", () => {
      if (session.hasFrame) end(session, "closed", "主机已结束本次预览。");
      else
        end(session, "error", "主机在画面出现前关闭了连接，请重新获取授权码。");
    });
  } catch {
    end(session, "error", "无法打开主机的安全信令入口。");
  }
});
disconnectButton.addEventListener("click", () => {
  if (current)
    end(current, "closed", "本次连接已关闭。下一次连接需要新的授权码。");
  codeInput.focus({ preventScroll: true });
});
playButton.addEventListener("click", () => {
  if (current) play(current);
});
window.addEventListener("pagehide", () => {
  if (current) end(current, "closed");
});

const problem = checkBrowser();
if (problem) {
  setStatus("error", "不可用", "当前页面无法启动预览");
  notice(problem);
} else {
  connectButton.disabled = false;
}

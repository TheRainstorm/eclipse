// Central client only. The browser owns WebRTC and platform key operations;
// authentication transcripts and SPAKE2 are shared with the native Rust code.
import init, * as auth from "./generated/uu_web_protocol.js";

const MAX_SIGNAL = 256 * 1024;
const MAX_CONTROL = 16 * 1024;
const TEXT_INPUT_ATTRIBUTE = "a=x-eclipse-web-text-v1:74727565";
const encoder = new TextEncoder();
const decoder = new TextDecoder("utf-8", { fatal: true });
const initialized = init();
const hex = (bytes) =>
  Array.from(new Uint8Array(bytes), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
function unhex(value, size) {
  if (
    typeof value !== "string" ||
    value.length !== size * 2 ||
    !/^[0-9a-f]+$/.test(value)
  )
    throw new Error("设备身份或授权格式无效");
  return Uint8Array.from(value.match(/../g), (part) => parseInt(part, 16));
}
function secretBytes(length) {
  return crypto.getRandomValues(new Uint8Array(length));
}
function base64url(value, length) {
  if (typeof value !== "string" || !/^[A-Za-z0-9_-]+$/.test(value))
    throw new Error("无效授权格式");
  const padded =
    value.replace(/-/g, "+").replace(/_/g, "/") +
    "=".repeat((4 - (value.length % 4)) % 4);
  const result = Uint8Array.from(atob(padded), (c) => c.charCodeAt(0));
  if (length !== undefined && result.length !== length)
    throw new Error("无效授权长度");
  return result;
}
function assert(condition, message = "连接协议响应无效") {
  if (!condition) throw new Error(message);
}
function abortError() {
  return new DOMException("连接已取消", "AbortError");
}
function cancelled(signal) {
  if (signal?.aborted) throw abortError();
}
function status(options, state, detail) {
  options.onStatus?.(state, detail);
}
function lanLiteral(host) {
  return (
    (/^(?:\d+\.){3}\d+$/.test(host) &&
      /^(?:10\.|172\.(?:1[6-9]|2[0-9]|3[01])\.|192\.168\.|127\.)/.test(host)) ||
    /^\[(?:f[cd][0-9a-f]{2}:|::1\])/i.test(host)
  );
}

function normalizeAddress(value, fallbackPort = undefined, allowLan = false) {
  let text = String(value).trim();
  assert(text && text.length <= 512, "请输入有效的服务器或设备地址");
  const explicitScheme = text.includes("://");
  if (!explicitScheme) {
    if (!text.startsWith("[") && text.split(":").length > 2)
      text = "[" + text + "]";
    text = "wss://" + text;
  }
  let url = new URL(text);
  const local = allowLan && lanLiteral(url.hostname);
  if (!explicitScheme && local) url = new URL("ws" + text.slice(3));
  assert(
    (url.protocol === "wss:" || (url.protocol === "ws:" && local)) &&
      !url.username &&
      !url.password &&
      !url.hash &&
      !url.search &&
      ["/", "/v1/signal", "/v1/account"].includes(url.pathname),
    allowLan ? "请输入局域网 IP 或可信 WSS 地址" : "请使用可信 WSS 地址",
  );
  // An explicit wss:// URL uses standard HTTPS port semantics; a bare
  // Eclipse host name or IP uses the native shared-listener default.
  const authority = text.slice("wss://".length).split("/")[0];
  if (
    fallbackPort &&
    !explicitScheme &&
    !url.port &&
    !/:[0-9]+$/.test(authority)
  )
    url.port = String(fallbackPort);
  return url.origin;
}
export function ipEndpoint(address) {
  return normalizeAddress(address, 48998, true);
}
function deadline(promise, ms, signal, label = "连接超时") {
  return new Promise((resolve, reject) => {
    if (signal?.aborted) return reject(abortError());
    const stop = () => finish(reject, abortError());
    const timeout =
      ms == null
        ? null
        : setTimeout(() => finish(reject, new Error(label)), ms);
    let done = false;
    const finish = (fn, value) => {
      if (done) return;
      done = true;
      clearTimeout(timeout);
      signal?.removeEventListener("abort", stop);
      fn(value);
    };
    signal?.addEventListener("abort", stop, { once: true });
    promise.then(
      (v) => finish(resolve, v),
      (e) => finish(reject, e),
    );
  });
}
class JsonWire {
  constructor(endpoint, limit = MAX_SIGNAL) {
    this.endpoint = endpoint;
    this.limit = limit;
    this.queue = [];
    this.waiters = [];
    this.closed = false;
    endpoint.binaryType = "arraybuffer";
    endpoint.addEventListener(
      "message",
      (this.message = (event) => {
        try {
          const raw =
            typeof event.data === "string"
              ? event.data
              : decoder.decode(event.data);
          assert(encoder.encode(raw).length <= this.limit, "信令消息超限");
          const value = JSON.parse(raw);
          assert(value && typeof value === "object" && !Array.isArray(value));
          if (this.waiters.length) this.waiters.shift().resolve(value);
          else {
            assert(this.queue.length < 8, "信令消息队列已满");
            this.queue.push(value);
          }
        } catch (e) {
          this.fail(e);
          this.close();
        }
      }),
    );
    endpoint.addEventListener(
      "close",
      (this.closedHandler = () => this.fail(new Error("连接已关闭"))),
    );
    endpoint.addEventListener(
      "error",
      (this.errorHandler = () =>
        this.fail(new Error("无法建立安全连接，请核对地址、证书和服务状态"))),
    );
  }
  fail(error) {
    if (this.closed) return;
    this.closed = true;
    this.error = error;
    for (const waiter of this.waiters.splice(0)) waiter.reject(error);
    this.onFailure?.(error);
  }
  async receive(timeout = 20000, signal) {
    cancelled(signal);
    if (this.queue.length) return this.queue.shift();
    if (this.closed) throw this.error;
    let waiter;
    const promise = new Promise((resolve, reject) => {
      waiter = { resolve, reject };
      this.waiters.push(waiter);
    });
    try {
      return await deadline(promise, timeout, signal, "等待信令超时");
    } finally {
      const i = this.waiters.indexOf(waiter);
      if (i >= 0) this.waiters.splice(i, 1);
    }
  }
  send(message) {
    assert(
      !this.closed &&
        (this.endpoint.readyState === 1 || this.endpoint.readyState === "open"),
      "连接尚未就绪",
    );
    const raw = JSON.stringify(message);
    const bytes = encoder.encode(raw);
    assert(
      bytes.length <= this.limit && this.endpoint.bufferedAmount <= MAX_SIGNAL,
      "信令发送队列已满",
    );
    this.endpoint.send(this.endpoint instanceof WebSocket ? raw : bytes);
  }
  close() {
    this.fail(new Error("连接已关闭"));
    try {
      this.endpoint.close();
    } catch (_) {}
    this.endpoint.removeEventListener("message", this.message);
    this.endpoint.removeEventListener("close", this.closedHandler);
    this.endpoint.removeEventListener("error", this.errorHandler);
  }
}
async function openSocket(url, signal) {
  cancelled(signal);
  const local = url.startsWith("ws:");
  const ws = new WebSocket(url),
    wire = new JsonWire(ws);
  try {
    await deadline(
      new Promise((resolve, reject) => {
        ws.addEventListener("open", resolve, { once: true });
        ws.addEventListener(
          "error",
          () =>
            reject(
              new Error(local
                ? "局域网连接失败。请检查浏览器的本地网络权限，以及主机是否开启局域网 WS 并允许此网页来源。"
                : "WSS 无法连接；检查证书信任和服务器允许的网页来源"),
            ),
          { once: true },
        );
        ws.addEventListener(
          "close",
          () => reject(new Error("信令连接已结束")),
          { once: true },
        );
      }),
      12000,
      signal,
    );
    return wire;
  } catch (e) {
    wire.close();
    throw e;
  }
}
async function expect(wire, type, signal, ms = 20000) {
  const result = await wire.receive(ms, signal);
  if (result.type === "error" && result.code === "invalid_invitation")
    throw new Error("这个分享链接已过期、已使用或已撤销，请向分享者索取新链接。");
  if (result.type === "error")
    throw new Error(
      "服务器拒绝请求：" + String(result.code || "unknown").slice(0, 100),
    );
  if (result.type === "rejected")
    throw new Error(
      "被控端未授权本次设备：" +
        String(result.reason || "rejected").slice(0, 100),
    );
  assert(result.type === type, "连接协议阶段不匹配");
  return result;
}
async function newIdentity(name = "Eclipse Web") {
  assert(
    window.isSecureContext && crypto.subtle,
    "请从可信 HTTPS 打开 Web 客户端",
  );
  const key = await crypto.subtle.generateKey("Ed25519", false, [
    "sign",
    "verify",
  ]);
  const card = {
    name: String(name || "Eclipse Web").slice(0, 64),
    public_key: hex(await crypto.subtle.exportKey("raw", key.publicKey)),
  };
  return { key, card, id: auth.device_id(card.public_key) };
}
async function newShareIdentity(name) {
  try {
    return await newIdentity(name);
  } catch (error) {
    if (error?.name !== "NotSupportedError") throw error;
  }
  // Some embedded browsers can play WebRTC and generate secure random bytes
  // but predate Ed25519 in WebCrypto. The share key stays in memory for this join.
  const seed = secretBytes(32);
  let wasmKey;
  try {
    wasmKey = new auth.EphemeralSigningKey(seed);
    const card = { name: String(name || "Eclipse Web").slice(0, 64), public_key: wasmKey.public_key() };
    return { wasmKey, card, id: auth.device_id(card.public_key) };
  } catch (error) {
    wasmKey?.free();
    throw error;
  } finally {
    seed.fill(0);
  }
}
// Stable device keys, not account passwords or derived bearers. IndexedDB
// structured-clones the non-extractable CryptoKey; if unavailable, this
// browser session uses a new local device identity.
const identities = new Map();
async function identity(scope, name) {
  if (identities.has(scope)) return identities.get(scope);
  let db;
  try {
    db = await new Promise((resolve, reject) => {
      const request = indexedDB.open("eclipse-web-device-v1", 1);
      request.onupgradeneeded = () => request.result.createObjectStore("keys");
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
    let pair = await new Promise((resolve, reject) => {
      const request = db
        .transaction("keys", "readonly")
        .objectStore("keys")
        .get(scope);
      request.onsuccess = () => resolve(request.result);
      request.onerror = () => reject(request.error);
    });
    if (!pair?.privateKey || pair.privateKey.extractable) {
      pair = (await newIdentity(name)).key;
      await new Promise((resolve, reject) => {
        const tx = db.transaction("keys", "readwrite");
        tx.objectStore("keys").put(pair, scope);
        tx.oncomplete = resolve;
        tx.onerror = () => reject(tx.error);
      });
    }
    const card = {
      name: String(name || "Eclipse Web").slice(0, 64),
      public_key: hex(await crypto.subtle.exportKey("raw", pair.publicKey)),
    };
    const result = { key: pair, card, id: auth.device_id(card.public_key) };
    identities.set(scope, result);
    return result;
  } catch (_) {
    const result = await newIdentity(name);
    identities.set(scope, result);
    return result;
  } finally {
    db?.close();
  }
}
async function sign(identity, message) {
  if (identity.wasmKey) return identity.wasmKey.sign(message);
  return hex(
    await crypto.subtle.sign("Ed25519", identity.key.privateKey, message),
  );
}
function cardId(card) {
  assert(
    card &&
      typeof card.name === "string" &&
      card.name.trim() &&
      Array.from(card.name).length <= 64 &&
      !/[\u0000-\u001f\u007f]/.test(card.name) &&
      typeof card.public_key === "string",
    "设备公钥卡无效",
  );
  return auth.device_id(card.public_key);
}
async function verify(card, message, proof) {
  assert(
    auth.verify_device_signature(card.public_key, message, proof),
    "设备身份签名验证失败",
  );
}
function validatePermissions(permission) {
  assert(
    permission?.view === true && typeof permission.control === "boolean",
    "设备未允许观看",
  );
  const d = permission.details;
  if (d !== undefined && d !== null) {
    for (const k of [
      "keyboard",
      "mouse",
      "gamepad",
      "clipboard",
      "manage_server",
    ])
      assert(typeof d[k] === "boolean", "设备权限无效");
    assert(
      permission.control === (d.keyboard || d.mouse || d.gamepad),
      "设备权限不一致",
    );
  }
  return permission;
}
function pairPin(digits) {
  const range = 10 ** digits;
  const ceiling = Math.floor(0x100000000 / range) * range;
  const buf = new Uint32Array(1);
  do {
    crypto.getRandomValues(buf);
  } while (buf[0] >= ceiling);
  return String(buf[0] % range).padStart(digits, "0");
}
async function pairingPassword(password, salt) {
  const bytes = encoder.encode(password);
  try {
    assert(bytes.length >= 8 && bytes.length <= 256, "配对密码须为8–256字节");
    const key = await crypto.subtle.importKey("raw", bytes, "PBKDF2", false, [
      "deriveBits",
    ]);
    return new Uint8Array(
      await crypto.subtle.deriveBits(
        {
          name: "PBKDF2",
          hash: "SHA-256",
          salt: unhex(salt, 16),
          iterations: 600000,
        },
        key,
        256,
      ),
    );
  } finally {
    bytes.fill(0);
  }
}
async function deviceAuth(
  wire,
  local,
  binding,
  expectedMedia,
  options,
  guestKey,
  pinDigits,
) {
  const signal = options.signal,
    a = hex(secretBytes(32));
  wire.send({
    type: "hello",
    version: 2,
    host: false,
    device: local.card,
    nonce: a,
    resumable: false,
  });
  const hello = await expect(wire, "hello", signal);
  const remote = hello.device,
    remoteId = cardId(remote),
    b = hello.nonce;
  assert(
    hello.version === 2 &&
      hello.host === true &&
      typeof hello.resumable === "boolean" &&
      (!expectedMedia || remoteId === expectedMedia) &&
      remoteId !== local.id,
    "目标设备身份校验失败",
  );
  unhex(b, 32);
  if (guestKey) {
    const ctx = auth.device_context(
      binding,
      JSON.stringify(local.card),
      JSON.stringify(remote),
      a,
      b,
      "code",
    );
    wire.send({
      type: "confirm",
      tag: auth.assistance_confirmation(guestKey, ctx, false),
    });
    wire.send({
      type: "proof",
      signature: await sign(local, auth.device_proof(ctx, false)),
    });
    const confirm = await expect(wire, "confirm", signal);
    assert(
      auth.verify_tag(
        auth.assistance_confirmation(guestKey, ctx, true),
        confirm.tag,
      ),
      "临时分享证明不匹配",
    );
    const scoped = options.shareProtocol === 2;
    const proof = await expect(wire, scoped ? "granted" : "proof", signal);
    const permissions = scoped ? validatePermissions(proof.permissions) : { view: true, control: false };
    const details = permissions.details;
    assert(!permissions.control || (details?.mouse && details?.keyboard &&
      !details.gamepad && !details.clipboard && !details.manage_server), "分享链接的控制范围无效");
    await verify(
      remote,
      auth.device_proof(ctx, true, JSON.stringify(permissions)),
      proof.signature,
    );
    return { peer: remote, permissions };
  }
  // The TURN account card can differ from a protected Windows host's
  // actual media identity. Never resume an unknown host media key solely
  // because the broker/host claims a preauthorization.
  const pair = options.forcePairing || !hello.resumable || !expectedMedia;
  const method = pair ? options.pairingMethod || "temporary_code" : "code";
  assert(
    ["code", "temporary_code", "password"].includes(method),
    "未知配对方式",
  );
  if (pair && method !== "code") wire.send({ type: "select_method", method });
  else wire.send({ type: "select", pair });
  let salt;
  if (pair && method !== "code") {
    const ready = await expect(wire, "ready_method", signal);
    assert(ready.method === method, "被控端未接受所选配对方式");
    salt = ready.salt ?? undefined;
  } else {
    const ready = await expect(wire, "ready", signal);
    assert(ready.pair === pair, "被控端未确认配对");
  }
  const ctx = auth.device_context(
    binding,
    JSON.stringify(local.card),
    JSON.stringify(remote),
    a,
    b,
    method,
    salt,
  );
  if (pair) {
    let password;
    if (method === "password") {
      assert(
        typeof options.pairingPassword === "string",
        "请输入被控端设备配对密码（不是TURN账号密码）",
      );
      password = await pairingPassword(options.pairingPassword, salt);
    } else {
      const pin = pairPin(pinDigits);
      options.onPairing?.({ kind: "pin", pin, deviceName: remote.name });
      status(options, "pairing", `请在被控端输入 ${pin.length} 位配对码并批准`);
      password = encoder.encode(pin);
    }
    let pake;
    try {
      pake = new auth.ViewerPake(password, local.id, remoteId);
    } finally {
      password.fill(0);
    }
    try {
      wire.send({ type: "pake", share: pake.share() });
      const other = await expect(wire, "pake", signal, 180000);
      const tags = JSON.parse(pake.finish(other.share, ctx));
      wire.send({ type: "confirm", tag: tags.viewer_tag });
      const received = await expect(wire, "confirm", signal);
      assert(auth.verify_tag(tags.host_tag, received.tag),
        method === "password" ? "主机配对密码不匹配" : "配对码不匹配");
    } finally {
      pake.free();
    }
  }
  wire.send({
    type: "proof",
    signature: await sign(local, auth.device_proof(ctx, false)),
  });
  const granted = await expect(wire, "granted", signal);
  const permissions = validatePermissions(granted.permissions);
  await verify(
    remote,
    auth.device_proof(ctx, true, JSON.stringify(permissions)),
    granted.signature,
  );
  wire.send({ type: "finished" });
  options.onPairing?.(null);
  return { peer: remote, permissions };
}

function iceConfig(session) {
  const servers = [];
  for (const url of session.stun || []) {
    assert(typeof url === "string" && /^stun:/i.test(url), "无效 STUN 配置");
    servers.push({ urls: url });
  }
  for (const server of session.turn || []) {
    const urls = typeof server.urls === "string" ? [server.urls] : server.urls;
    assert(
      Array.isArray(urls) &&
        urls.length > 0 &&
        urls.every((u) => typeof u === "string" && /^turn:/i.test(u)) &&
        typeof server.username === "string" &&
        typeof server.credential === "string",
      "无效 TURN 配置",
    );
    servers.push({
      // The account relay serves UDP. Browsers use the default for a
      // queryless turn: URI, including WebKit builds that reject the
      // otherwise valid explicit transport parameter.
      urls: urls.map((url) => url.replace(/^(turn:[^?#]+)\?transport=udp$/i, "$1")),
      username: server.username,
      credential: server.credential,
    });
  }
  return { iceServers: servers };
}
// Browsers may expose same-LAN candidates as .local names. The explicit
// direct-IP entrance binds those to its actual signaling peer. For an
// internet rendezvous never interpret them as the VPS address; only relay
// and numeric UDP candidates are announced.
function offeredDescription(pc, direct) {
  const local = pc.localDescription;
  assert(
    local?.type === "offer" && typeof local.sdp === "string",
    "浏览器未生成连接描述",
  );
  let count = 0;
  const lines = local.sdp.split(/\r?\n/).filter((line) => {
    if (!line.startsWith("a=candidate:")) return true;
    const f = line.slice("a=candidate:".length).split(/\s+/);
    const numeric = /^[0-9.]+$/.test(f[4]) || f[4]?.includes(":");
    const allowed =
      f.length >= 8 &&
      f[2].toLowerCase() === "udp" &&
      (numeric || (direct && f[4].toLowerCase().endsWith(".local")));
    if (allowed) count++;
    return allowed;
  });
  assert(count > 0, "未取得可用 UDP 候选；检查网络、STUN 或 TURN");
  return { type: "offer", sdp: lines.join("\r\n") };
}
async function gathered(pc, signal) {
  if (pc.iceGatheringState === "complete") return;
  let listener;
  try {
    await deadline(
      new Promise((resolve) => {
        listener = () => {
          if (pc.iceGatheringState === "complete") resolve();
        };
        pc.addEventListener("icegatheringstatechange", listener);
        listener();
      }),
      18000,
      signal,
      "ICE 候选收集超时",
    );
  } finally {
    if (listener) pc.removeEventListener("icegatheringstatechange", listener);
  }
}
async function dataOpen(dc, signal) {
  if (dc.readyState === "open") return;
  await deadline(
    new Promise((resolve, reject) => {
      dc.addEventListener("open", resolve, { once: true });
      dc.addEventListener(
        "close",
        () => reject(new Error("设备认证通道已关闭")),
        { once: true },
      );
      dc.addEventListener(
        "error",
        () => reject(new Error("设备认证通道失败")),
        { once: true },
      );
    }),
    25000,
    signal,
  );
}
async function dataRetired(dc, signal) {
  let retired;
  try {
    await deadline(new Promise((resolve) => {
      retired = () => {
        if (dc.readyState === "closing" || dc.readyState === "closed") resolve();
      };
      dc.addEventListener("closing", retired);
      dc.addEventListener("close", retired);
      retired();
    }), 15000, signal, "被控端未完成显示器切换");
  } finally {
    dc.removeEventListener("closing", retired);
    dc.removeEventListener("close", retired);
  }
}
async function peerConnected(pc, signal) {
  if (pc.connectionState === "connected") return;
  let listener;
  try {
    await deadline(
      new Promise((resolve, reject) => {
        listener = () => {
          if (pc.connectionState === "connected") resolve();
          else if (["failed", "closed"].includes(pc.connectionState))
            reject(new Error("WebRTC 无法建立媒体路径"));
        };
        pc.addEventListener("connectionstatechange", listener);
        listener();
      }),
      35000,
      signal,
      "WebRTC 媒体连接超时",
    );
  } finally {
    if (listener) pc.removeEventListener("connectionstatechange", listener);
  }
}
function videoPreferences(tx) {
  if (!tx.setCodecPreferences || !RTCRtpReceiver.getCapabilities) return;
  const codecs = RTCRtpReceiver.getCapabilities("video")?.codecs || [];
  // Native Eclipse offers H.264 Baseline with packetization mode 1.
  // Do not claim unsupported profile compatibility to the browser.
  const h264 = codecs.filter(
    (c) =>
      c.mimeType.toLowerCase() === "video/h264" &&
      /packetization-mode=1(?:;|$)/i.test(c.sdpFmtpLine || ""),
  );
  const baseline = h264.filter((c) =>
    /profile-level-id=4200[0-9a-f]{2}(?:;|$)/i.test(c.sdpFmtpLine || ""),
  );
  if (baseline.length) tx.setCodecPreferences(baseline);
  else if (h264.length) tx.setCodecPreferences(h264);
}

async function negotiateMedia(config, direct, authWire, options) {
  const signal = options.signal;
  cancelled(signal);
  const pc = new RTCPeerConnection(config);
  let control;
  try {
    const video = pc.addTransceiver("video", { direction: "recvonly" });
    videoPreferences(video);
    pc.addTransceiver("audio", { direction: "recvonly" });
    control = new JsonWire(pc.createDataChannel("eclipse-control-v1", { ordered: true }), MAX_CONTROL);
    pc.addEventListener("track", (event) => options.onTrack?.(event.track));
    await pc.setLocalDescription(await pc.createOffer());
    await gathered(pc, signal);
    const offer = offeredDescription(pc, direct);
    offer.sdp = offer.sdp.replace(/(^|\r\n)m=/, "$1" + TEXT_INPUT_ATTRIBUTE + "\r\nm=");
    authWire.send({ version: 1, sdp: offer });
    const reply = await authWire.receive(130000, signal);
    if (reply.version === 1 && typeof reply.preparation_error === "string")
      throw new Error(reply.preparation_error.slice(0, 512));
    assert(reply.version === 1 && reply.sdp?.type === "answer", "媒体协商响应无效");
    await pc.setRemoteDescription(reply.sdp);
    await peerConnected(pc, signal);
    await dataOpen(control.endpoint, signal);
    const textInput = reply.sdp.sdp.split(/\r?\n/).includes(TEXT_INPUT_ATTRIBUTE);
    return { pc, control, textInput };
  } catch (error) {
    control?.close();
    pc.close();
    throw error;
  }
}
class Session {
  constructor(
    wire,
    bootstrap,
    authWire,
    pc,
    control,
    textInput,
    session,
    identityResult,
    options,
    config,
    direct,
  ) {
    Object.assign(this, {
      wire,
      bootstrap,
      authWire,
      pc,
      control,
      textInput,
      session,
      permissions: identityResult.permissions,
      peer: identityResult.peer,
      options,
      config,
      direct,
    });
    this.closed = false;
    this.sequence = 0;
    this.displayNext = 1;
    this.displayChange = null;
    this.switching = false;
    this.catalog = null;
    this.serverManaged = false;
    this.mediaStarted = false;
    this.privacyStatus = null;
    this.privacyNext = 1;
    this.privacyPending = null;
    this.privacyTimer = null;
    this.privacyOverrides = new Set();
    this.privacyManual = [];
    this.privacy = {
      blank_screen: false,
      mute_speakers: true,
      ...options.privacy,
    };
    this.ping = setInterval(() => this.pingMedia(), 1000);
    this.aborted = () => this.close();
    options.signal?.addEventListener("abort", this.aborted, { once: true });
    this.bootstrap.addEventListener("connectionstatechange", () => {
      if (["failed", "closed"].includes(this.bootstrap.connectionState))
        this.fail(new Error("设备认证通道已结束"));
    });
    this.authWire.onFailure = (error) => this.fail(error);
    this.watch();
    this.watchMedia();
  }
  fail(error) {
    if (this.closed) return;
    try {
      this.options.onError?.(error);
    } finally {
      this.close();
    }
  }
  async watch() {
    try {
      while (!this.closed) {
        const event = await this.wire.receive(null, this.options.signal);
        if (event.type === "ended" || event.type === "error")
          throw new Error("主机或连接服务已结束本次会话");
      }
    } catch (error) {
      this.fail(error);
    }
  }
  pingMedia() {
    if (this.closed || this.switching) return;
    try {
      this.control.send({ type: "ping", sequence: ++this.sequence });
    } catch (error) {
      this.fail(error);
    }
  }
  async watchMedia() {
    const { pc, control } = this;
    const current = () => !this.closed && !this.switching && this.pc === pc;
    const failed = () => {
      if (current() && ["failed", "closed"].includes(pc.connectionState))
        this.fail(new Error("媒体连接已结束"));
    };
    pc.addEventListener("connectionstatechange", failed);
    try {
      while (current()) {
        const packet = await control.receive(10000, this.options.signal);
        if (!current()) return;
        if (packet.type === "privacy_state") this.onPrivacy(packet.reply);
        if (packet.type === "server_managed") this.serverManaged = packet.managed === true;
        if (packet.type === "displays") this.catalog = displayCatalog(packet.catalog);
        if (packet.type === "display_selected") this.displaySelected(packet);
        this.options.onControl?.(packet);
      }
    } catch (error) {
      if (current()) this.fail(error);
    } finally {
      pc.removeEventListener("connectionstatechange", failed);
    }
  }
  selectDisplay(id) {
    if (this.closed || this.displayChange || this.serverManaged || this.options.sharedLink ||
        !this.catalog?.screens.some((screen) => screen.id === id)) return false;
    const request = this.displayNext++;
    this.displayChange = { request, id };
    try {
      this.control.send({ type: "select_display", request, id });
    } catch (error) {
      this.fail(error);
      return false;
    }
    this.displayTimer = setTimeout(() => this.fail(new Error("等待切屏确认超时")), 10000);
    return true;
  }
  displaySelected(packet) {
    const change = this.displayChange;
    if (change?.request !== packet.request) return;
    clearTimeout(this.displayTimer);
    if (packet.accepted === true && packet.restart === true) {
      void this.replaceMedia(change);
      return;
    }
    this.displayChange = null;
    this.options.onDisplayChange?.(packet.accepted ? "ready" : "rejected", change.id);
  }
  async replaceMedia(change) {
    this.switching = true;
    const previous = { pc: this.pc, control: this.control };
    try {
      this.options.onDisplayChange?.("switching", change.id);
      previous.control.send({ type: "input", event: { type: "release_all" } });
      previous.control.send({ type: "apply_display", request: change.request });
      await dataRetired(previous.control.endpoint, this.options.signal);
      previous.control.close();
      previous.pc.close();
      const next = await negotiateMedia(this.config, this.direct, this.authWire, this.options);
      if (this.closed) {
        next.control.close();
        next.pc.close();
        return;
      }
      Object.assign(this, next);
      clearTimeout(this.privacyTimer);
      this.privacyPending = null;
      this.privacyStatus = null;
      this.privacyManual = [];
      this.mediaStarted = false;
      this.switching = false;
      this.displayChange = null;
      this.catalog = null;
      void this.watchMedia();
      this.options.onDisplayChange?.("ready", change.id);
      this.pingMedia();
    } catch (error) {
      this.fail(error);
    }
  }
  sendControl(packet) {
    if (this.closed) return false;
    const permitted = [
      "request_input",
      "input",
      "text_input",
      "privacy_request",
      "session_ending",
      "session_ending_with_lock",
    ];
    assert(permitted.includes(packet?.type), "此网页操作尚未支持");
    if (packet.type === "text_input" && (!this.textInput || !this.permissions.control ||
      (this.permissions.details && !this.permissions.details.keyboard))) return false;
    if (packet.type === "input" && packet.event?.type !== "release_all") {
      const d = this.permissions.details;
      const k = packet.event?.type === "key" ? "keyboard" : "mouse";
      if (!this.permissions.control || (d && !d[k])) return false;
    }
    if (packet.type === "privacy_request" && packet.command?.operation?.Set)
      this.privacyOverrides.add(packet.command.operation.Set[0]);
    try {
      this.control.send(packet);
      return true;
    } catch (_) {
      return false;
    }
  }
  mediaReady() {
    if (this.closed || this.mediaStarted) return;
    this.mediaStarted = true;
    if (!this.options.sharedLink) this.requestPrivacy(this.privacyNext++, "Inspect");
  }
  setPrivacy(kind, enabled) {
    if (
      this.closed ||
      !["screen", "speaker"].includes(kind) ||
      typeof enabled !== "boolean" ||
      !this.privacyStatus
    )
      return null;
    const s = this.privacyStatus;
    const supported =
      kind === "screen"
        ? s.screen_supported
        : s.mute_supported && s.mute_preserves_stream;
    const owned = kind === "screen" ? s.screen_owned : s.mute_owned;
    if (
      !(
        (supported && s.can_change && this.permissions.control) ||
        (!enabled && owned)
      )
    )
      return null;
    if (this.privacyManual.length >= 8) return null;
    this.privacyOverrides.add(kind);
    const id = this.privacyNext++;
    // Bind a queued click to the curtain state the viewer actually saw.
    const screenEpoch = kind === "screen" && enabled ? s.screen_epoch : undefined;
    this.privacyManual.push({ id, kind, enabled, screenEpoch });
    this.pumpPrivacy();
    return id;
  }
  pumpPrivacy() {
    if (
      this.closed ||
      !this.mediaStarted ||
      this.privacyPending !== null ||
      !this.privacyStatus
    )
      return;
    const s = this.privacyStatus;
    const manual = this.privacyManual.shift();
    if (manual) {
      this.requestPrivacy(manual.id, { Set: [manual.kind, manual.enabled] }, manual.screenEpoch);
      return;
    }
    if (!s.can_change || !this.permissions.control) return;
    for (const [kind, desired, supported, owned] of [
      ["screen", this.privacy.blank_screen, s.screen_supported, s.screen_owned],
      [
        "speaker",
        this.privacy.mute_speakers,
        s.mute_supported && s.mute_preserves_stream,
        s.mute_owned,
      ],
    ]) {
      if (desired && !owned && supported && !this.privacyOverrides.has(kind)) {
        this.privacyOverrides.add(kind);
        this.requestPrivacy(this.privacyNext++, { Set: [kind, true] }, kind === "screen" ? s.screen_epoch : undefined);
        return;
      }
    }
  }
  requestPrivacy(id, operation, screenEpoch) {
    this.privacyPending = id;
    try {
      this.control.send({
        type: "privacy_request",
        command: { id, operation, screen_epoch: screenEpoch },
      });
    } catch (_) {
      this.privacyPending = null;
      return;
    }
    // A missing reply must not permanently stall later user requests.
    // Do not retry an unacknowledged effect automatically.
    this.privacyTimer = setTimeout(() => {
      if (this.closed || this.privacyPending !== id) return;
      this.privacyPending = null;
      this.pumpPrivacy();
    }, 8000);
  }
  onPrivacy(reply) {
    if (!reply?.status) return;
    const current = this.privacyStatus;
    if ((current?.screen_epoch ?? 0) > (reply.status.screen_epoch ?? 0)) {
      // An older ack still completes its request, but cannot restore the
      // screen state displaced by the physical user's Escape.
      reply.status = { ...reply.status, screen_owned: current.screen_owned,
        screen_active: current.screen_active, screen_epoch: current.screen_epoch,
        screen_dismissed: current.screen_dismissed };
    }
    this.privacyStatus = reply.status;
    if (reply.status.screen_dismissed) this.privacyOverrides.add("screen");
    if (this.privacyPending === reply.id) {
      clearTimeout(this.privacyTimer);
      this.privacyPending = null;
      this.pumpPrivacy();
    }
  }
  async stats() {
    const result = {};
    const report = await this.pc.getStats();
    report.forEach((item) => {
      if (item.type === "inbound-rtp" && item.kind === "video") {
        result.frames = item.framesDecoded;
        result.fps = item.framesPerSecond;
        result.width = item.frameWidth;
        result.height = item.frameHeight;
      }
      if (item.type === "transport" && item.selectedCandidatePairId) {
        const pair = report.get(item.selectedCandidatePairId);
        const local = pair && report.get(pair.localCandidateId),
          remote = pair && report.get(pair.remoteCandidateId);
        if (local && remote)
          result.path =
            local.candidateType === "relay" || remote.candidateType === "relay"
              ? "relay"
              : "direct";
      }
    });
    return result;
  }
  close() {
    if (this.closed) return;
    this.closed = true;
    clearInterval(this.ping);
    clearTimeout(this.privacyTimer);
    clearTimeout(this.displayTimer);
    this.options.signal?.removeEventListener("abort", this.aborted);
    try {
      this.control.send({ type: "input", event: { type: "release_all" } });
    } catch (_) {}
    try {
      this.control.send({ type: "request_input", enabled: false });
    } catch (_) {}
    try {
      this.wire.send({ type: "leave", session: this.session });
    } catch (_) {}
    this.control.close();
    this.authWire.close();
    this.pc.close();
    this.bootstrap.close();
    this.wire.close();
    status(this.options, "closed", "会话已结束");
  }
}

function displayCatalog(value) {
  if (!Array.isArray(value?.screens) || value.screens.length > 16 || !Number.isInteger(value.current_id))
    return null;
  const screens = value.screens.filter((s) => Number.isInteger(s?.id) &&
    Number.isInteger(s.width) && Number.isInteger(s.height) && typeof s.display_name === "string");
  return { current: value.current_id, screens };
}

async function establish(
  wire,
  session,
  local,
  expectedMedia,
  direct,
  options,
  guestKey,
  rememberPeer,
) {
  const signal = options.signal;
  let bootstrap, authWire, media, control, textInput;
  try {
    cancelled(signal);
    status(options, "signaling", "正在建立设备引导连接");
    assert(
      typeof session.session === "string" && session.session.length <= 128,
      "无效会话",
    );
    const config = iceConfig(session);
    bootstrap = new RTCPeerConnection(config);
    const data = bootstrap.createDataChannel("eclipse-device-auth-v2", {
      ordered: true,
    });
    authWire = new JsonWire(data, 8192);
    await bootstrap.setLocalDescription(await bootstrap.createOffer());
    await gathered(bootstrap, signal);
    const offer = {
      v: 2,
      kind: "device_bootstrap",
      payload: { sdp: offeredDescription(bootstrap, direct) },
    };
    if (direct) offer.payload.direct_only = true;
    wire.send({ type: "signal", session: session.session, body: offer });
    const reply = await expect(wire, "signal", signal, 35000);
    assert(
      reply.session === session.session &&
        reply.body?.v === 2 &&
        reply.body?.kind === "device_bootstrap" &&
        reply.body.payload?.sdp?.type === "answer",
      "设备引导应答无效",
    );
    const answer = reply.body;
    await bootstrap.setRemoteDescription(answer.payload.sdp);
    await dataOpen(data, signal);
    const binding = auth.bootstrap_binding(
      session.session,
      JSON.stringify(offer),
      JSON.stringify(answer),
    );
    const result = await deviceAuth(
      authWire,
      local,
      binding,
      expectedMedia,
      options,
      guestKey,
      answer.payload.pairing_pin_digits === 4 ? 4 : 8,
    );
    rememberPeer?.(cardId(result.peer));
    const ready = await authWire.receive(15000, signal);
    assert(ready.stage === "media-ready", "主机尚未批准本次桌面会话");
    authWire.limit = MAX_SIGNAL;
    status(options, "connecting", "设备已授权，正在协商媒体");
    ({ pc: media, control, textInput } = await negotiateMedia(config, direct, authWire, options));
    if (authWire.closed) throw authWire.error;
    status(options, "connected", "媒体连接已建立");
    return new Session(
      wire,
      bootstrap,
      authWire,
      media,
      control,
      textInput,
      session.session,
      result,
      options,
      config,
      direct,
    );
  } catch (error) {
    try {
      wire.send({ type: "leave", session: session.session });
    } catch (_) {}
    control?.close();
    authWire?.close();
    media?.close();
    bootstrap?.close();
    wire.close();
    throw error;
  }
}
export async function connectIP(address, options = {}) {
  await initialized;
  const origin = ipEndpoint(address),
    signal = options.signal;
  const local = await identity("ip", options.name);
  const plain = origin.startsWith("ws:");
  const key = "eclipse.web.lan.v1:" + origin + ":" + local.id;
  const pin = plain ? readPeerPin(key) : null;
  const forcePairing = plain && (!pin || options.replaceLanPeer === true);
  if (forcePairing)
    assert(options.pairingPassword, "首次使用局域网 WS，请输入被控端的主机配对密码");
  status(options, "connecting", "正在获取被控端身份");
  const infoSocket = await openSocket(origin + "/v1/signal", signal);
  let info;
  try {
    infoSocket.send({ type: "info", version: 1 });
    info = await expect(infoSocket, "info", signal);
  } finally {
    infoSocket.close();
  }
  assert(info.version === 1, "被控端不支持此 IP 连接入口");
  const target = cardId(info.device);
  assert(!pin || forcePairing || target === pin,
    "这个地址上的主机身份已变更。核对设备后，可选择重新配对并输入主机密码。");
  const wire = await openSocket(origin + "/v1/signal", signal);
  const sessionOptions = plain ? { ...options, pairingMethod: "password", forcePairing } : options;
  try {
    wire.send({ type: "join", version: 2, device: target });
    const session = await expect(wire, "session", signal);
    assert(Array.isArray(session.stun) && session.stun.length === 0 &&
      Array.isArray(session.turn) && session.turn.length === 0, "IP 直连不接受中继配置");
    return await establish(wire, session, local, target, true, sessionOptions,
      undefined, forcePairing ? (peer) => {
        const currentPin = readPeerPin(key);
        assert(!currentPin || currentPin === pin || currentPin === peer,
          "其他页面已更改此地址的主机配对，请重试");
        writePeerPin(key, peer);
      } : undefined);
  } catch (error) {
    wire.close();
    throw error;
  } finally {
    if (plain) sessionOptions.pairingPassword = undefined;
  }
}
function peerPinKey(origin, viewer, accountDevice) {
  return "eclipse.web.peer.v1:" + origin + ":" + viewer + ":" + accountDevice;
}
function readPeerPin(key) {
  try {
    const value = localStorage.getItem(key);
    if (value) unhex(value, 32);
    return value;
  } catch (_) {
    return null;
  }
}
function writePeerPin(key, value) {
  try {
    localStorage.setItem(key, value);
  } catch (_) {}
}
async function accountSocket(origin, local, bearer, signal) {
  const wire = await openSocket(origin + "/v1/signal", signal);
  try {
    const challenge = await expect(wire, "browser_challenge", signal);
    assert(
      challenge.service === origin && typeof challenge.nonce === "string",
      "账号服务器身份不匹配",
    );
    unhex(challenge.nonce, 32);
    const proof = await sign(
      local,
      auth.signal_proof(challenge.nonce, origin, local.id, bearer),
    );
    wire.send({
      type: "authenticate",
      version: 1,
      card: local.card,
      bearer,
      proof,
    });
    const reply = await expect(wire, "authenticated", signal);
    assert(reply.device === local.id, "账号设备身份不匹配");
    return wire;
  } catch (error) {
    wire.close();
    throw error;
  }
}
export async function loginTurn(server, email, password, options = {}) {
  await initialized;
  const origin = normalizeAddress(server),
    signal = options.signal;
  assert(
    typeof email === "string" &&
      email.includes("@") &&
      typeof password === "string" &&
      password.length > 0,
    "请填写账号邮箱和密码",
  );
  status(options, "connecting", "正在登录账号服务器");
  const local = await identity(
    "turn:" + origin + ":" + email.trim().toLowerCase(),
    options.name,
  );
  const root = secretBytes(32);
  let bearer = auth.account_bearer(root);
  root.fill(0);
  const wire = await openSocket(origin + "/v1/account", signal);
  try {
    const challenge = await expect(wire, "challenge", signal);
    const proof = await sign(
      local,
      auth.enrollment_proof(challenge.nonce, email, local.id, bearer),
    );
    wire.send({
      type: "enroll",
      email: email.trim(),
      password,
      card: local.card,
      proof,
      bearer,
    });
    password = "";
    const enrolled = await expect(wire, "enrolled", signal, 30000);
    assert(enrolled.token === bearer, "服务器未确认本设备登记");
  } finally {
    password = "";
    wire.close();
  }
  const active = new Set();
  let closed = false;
  const refresh = async () => {
    assert(!closed, "账号已退出");
    const directory = await accountSocket(origin, local, bearer, signal);
    try {
      directory.send({ type: "directory", version: 1 });
      const result = await expect(directory, "directory", signal);
      assert(
        Array.isArray(result.devices) && result.devices.length <= 256,
        "设备目录无效",
      );
      for (const device of result.devices) {
        unhex(device.device, 32);
        assert(typeof device.name === "string", "设备名称无效");
      }
      return result.devices;
    } finally {
      directory.close();
    }
  };
  return {
    devices: await refresh(),
    refresh,
    async connect(device, opts = {}) {
      assert(!closed, "账号已退出");
      unhex(device, 32);
      const connection = await accountSocket(
        origin,
        local,
        bearer,
        opts.signal,
      );
      try {
        connection.send({ type: "join", version: 2, device });
        const info = await expect(connection, "session", opts.signal);
        const key = peerPinKey(origin, local.id, device);
        const session = await establish(
          connection,
          info,
          local,
          readPeerPin(key),
          false,
          opts,
          undefined,
          (media) => writePeerPin(key, media),
        );
        for (const previous of active)
          if (previous.closed) active.delete(previous);
        active.add(session);
        return session;
      } catch (error) {
        connection.close();
        throw error;
      }
    },
    close() {
      closed = true;
      bearer = "";
      for (const session of active) session.close();
      active.clear();
    },
  };
}
export async function connectLink(fragment, options = {}) {
  await initialized;
  const signal = options.signal;
  const params = new URLSearchParams(String(fragment).replace(/^#/, ""));
  const fields = ["server", "target", "host", "id", "secret", "key"];
  const version = params.get("v") === "2" ? 2 : 1;
  if (version === 2) fields.push("v", "expires");
  assert(
    fields.every((k) => params.getAll(k).length === 1) &&
      Array.from(params.keys()).length === fields.length &&
      (version === 1 || /^[1-9]\d{0,11}$/.test(params.get("expires"))),
    "临时分享链接格式无效",
  );
  const origin = normalizeAddress(params.get("server"));
  const target = params.get("target"),
    mediaHost = params.get("host"),
    id = params.get("id"),
    secret = params.get("secret");
  unhex(target, 32);
  unhex(mediaHost, 32);
  unhex(secret, 32);
  assert(
    /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i.test(id),
    "临时分享身份无效",
  );
  const key = base64url(params.get("key"), 16);
  // Never preserve a capability in the address bar after accepting it.
  if (location.hash)
    history.replaceState(null, "", location.pathname + location.search);
  let local, wire;
  try {
    local = await newShareIdentity(options.name);
    wire = await openSocket(origin + "/v1/signal", signal);
    const challenge = await expect(wire, "browser_challenge", signal);
    assert(challenge.service === origin, "分享服务器身份不匹配");
    wire.send({
      type: "redeem_link",
      version,
      target,
      id,
      secret,
      card: local.card,
    });
    const proof = await expect(wire, "browser_proof", signal);
    const bytes = base64url(proof.message);
    assert(bytes.length <= 8192, "分享证明过大");
    const transcript = JSON.parse(decoder.decode(bytes));
    assert(
      Array.isArray(transcript) &&
        transcript.length === 8 &&
        transcript[0] === `eclipse-browser-redeem-v${version}` &&
        transcript[1] === origin &&
        typeof transcript[2] === "string" &&
        /^[0-9a-f-]{36}$/i.test(transcript[2]) &&
        transcript[3] === id &&
        transcript[4] === target &&
        transcript[5] === local.id &&
        transcript[6] === (version === 2 ? "screen" : "view"),
      "分享授权证明不匹配",
    );
    unhex(transcript[7], 32);
    wire.send({ type: "proof", signature: await sign(local, bytes) });
    const session = await expect(wire, "session", signal);
    return await establish(
      wire,
      session,
      local,
      mediaHost,
      false,
      { ...options, sharedLink: true, shareProtocol: version },
      key,
    );
  } catch (error) {
    wire?.close();
    throw error;
  } finally {
    local?.wasmKey?.free();
    key.fill(0);
  }
}

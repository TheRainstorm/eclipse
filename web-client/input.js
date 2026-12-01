// USB HID keyboard page 7 is the native protocol's physical key namespace.
const usage = new Map(
  Object.entries({
    Enter: 40,
    Escape: 41,
    Backspace: 42,
    Tab: 43,
    Space: 44,
    Minus: 45,
    Equal: 46,
    BracketLeft: 47,
    BracketRight: 48,
    Backslash: 49,
    Semicolon: 51,
    Quote: 52,
    Backquote: 53,
    Comma: 54,
    Period: 55,
    Slash: 56,
    CapsLock: 57,
    PrintScreen: 70,
    ScrollLock: 71,
    Pause: 72,
    Insert: 73,
    Home: 74,
    PageUp: 75,
    Delete: 76,
    End: 77,
    PageDown: 78,
    ArrowRight: 79,
    ArrowLeft: 80,
    ArrowDown: 81,
    ArrowUp: 82,
    NumLock: 83,
    NumpadDivide: 84,
    NumpadMultiply: 85,
    NumpadSubtract: 86,
    NumpadAdd: 87,
    NumpadEnter: 88,
    Numpad0: 98,
    NumpadDecimal: 99,
    IntlBackslash: 100,
    ContextMenu: 101,
    ControlLeft: 224,
    ShiftLeft: 225,
    AltLeft: 226,
    MetaLeft: 227,
    ControlRight: 228,
    ShiftRight: 229,
    AltRight: 230,
    MetaRight: 231,
  }),
);
for (let i = 0; i < 26; i++)
  usage.set("Key" + String.fromCharCode(65 + i), 4 + i);
for (let i = 0; i < 10; i++) usage.set("Digit" + ((i + 1) % 10), 30 + i);
for (let i = 1; i <= 12; i++) usage.set("F" + i, 57 + i);
for (let i = 1; i <= 9; i++) usage.set("Numpad" + i, 88 + i);

const characters = new Map();
function character(normal, shifted, hid) {
  characters.set(normal, [hid, false]);
  characters.set(shifted, [hid, true]);
}
for (let i = 0; i < 26; i++)
  character(String.fromCharCode(97 + i), String.fromCharCode(65 + i), 4 + i);
Array.from("1234567890").forEach((k, i) =>
  character(k, "!@#$%^&*()"[i], 30 + i),
);
const punctuation = [
  ["-", "_", 45],
  ["=", "+", 46],
  ["[", "{", 47],
  ["]", "}", 48],
  ["\\", "|", 49],
  [";", ":", 51],
  ["'", '"', 52],
  [String.fromCharCode(96), "~", 53],
  [",", "<", 54],
  [".", ">", 55],
  ["/", "?", 56],
];
for (const [key, shifted, hid] of punctuation) character(key, shifted, hid);
characters.set(" ", [44, false]);

const buttons = [
  [1, "left"],
  [2, "right"],
  [4, "middle"],
  [8, "back"],
  [16, "forward"],
];
const i16 = (n) => Math.min(32767, Math.max(-32768, Math.round(n)));

// Coordinates refer to the visible video, even when fullscreen adds black bars.
export function videoPoint(rect, width, height, x, y, clamp = false) {
  if (!rect.width || !rect.height || !width || !height) return null;
  const scale = Math.min(rect.width / width, rect.height / height);
  const w = width * scale,
    h = height * scale;
  const nx = (x - rect.left - (rect.width - w) / 2) / w;
  const ny = (y - rect.top - (rect.height - h) / 2) / h;
  if (!clamp && (nx < 0 || nx > 1 || ny < 0 || ny > 1)) return null;
  const unit = (n) => Math.round(Math.max(0, Math.min(n, 1)) * 65535);
  return { type: "absolute", x: unit(nx), y: unit(ny) };
}

export function createInput({ surface, video, typing, keyPanel, send, note }) {
  const keys = new Set(),
    touches = new Map(),
    modifiers = new Map();
  let enabled = false,
    keyboardAllowed = false,
    mouseAllowed = false,
    mode = "direct",
    mouseMask = 0,
    mouseOwner = null;
  function emit(event) {
    if (enabled) send({ type: "input", event });
  }
  const key = (id, pressed) => emit({ type: "key", usage: id, pressed });
  const button = (name, pressed) =>
    emit({ type: "button", button: name, pressed });
  const click = (name) => {
    button(name, true);
    button(name, false);
  };
  function clearModifiers() {
    for (const element of modifiers.values())
      element.setAttribute("aria-pressed", "false");
    modifiers.clear();
  }
  function release() {
    emit({ type: "release_all" });
    keys.clear();
    mouseMask = 0;
    const previous = mouseOwner;
    mouseOwner = null;
    if (previous !== null && surface.hasPointerCapture(previous))
      surface.releasePointerCapture(previous);
    for (const id of touches.keys())
      if (surface.hasPointerCapture(id)) surface.releasePointerCapture(id);
    touches.clear();
    clearModifiers();
    typing.value = "";
  }
  function chord(id, shift = false) {
    const stack = new Set(modifiers.keys());
    if (shift) stack.add(225);
    const temporary = Array.from(stack).filter((k) => !keys.has(k));
    for (const held of temporary) key(held, true);
    key(id, true);
    key(id, false);
    for (const held of temporary.reverse()) key(held, false);
    clearModifiers();
  }
  for (const [label, hid, modifier] of [
    ["Ctrl", 224, true],
    ["Alt", 226, true],
    ["Shift", 225, true],
    ["Esc", 41],
    ["Tab", 43],
    ["退格", 42],
    ["回车", 40],
    ["←", 80],
    ["↑", 82],
    ["↓", 81],
    ["→", 79],
  ]) {
    const el = document.createElement("button");
    el.type = "button";
    el.className = "tool";
    el.textContent = label;
    if (modifier) el.setAttribute("aria-pressed", "false");
    el.addEventListener("click", () => {
      if (!enabled) return;
      if (modifier) {
        if (modifiers.has(hid)) modifiers.delete(hid);
        else modifiers.set(hid, el);
        el.setAttribute("aria-pressed", String(modifiers.has(hid)));
      } else chord(hid);
      typing.focus({ preventScroll: true });
    });
    keyPanel.append(el);
  }

  function consumeText() {
    const value = typing.value;
    typing.value = "";
    if (!enabled || !value) return;
    const chars = Array.from(value);
    if (chars.length > 64 || chars.some((ch) => !characters.has(ch))) {
      note("软键盘支持美式键位的英文字母、数字和标点，每次最多 64 个字符。");
      return;
    }
    for (const ch of chars) chord(...characters.get(ch));
    note("");
  }
  typing.addEventListener("input", (e) => {
    if (!e.isComposing) consumeText();
  });
  typing.addEventListener("compositionend", () => queueMicrotask(consumeText));
  typing.addEventListener("beforeinput", (e) => {
    if (enabled && !e.isComposing && e.inputType === "deleteContentBackward") {
      e.preventDefault();
      chord(42);
    }
  });
  typing.addEventListener("keydown", (e) => {
    if (enabled && !e.isComposing && e.code === "Enter") {
      e.preventDefault();
      chord(40);
    }
  });
  surface.addEventListener("keydown", (e) => {
    if (
      !enabled ||
      !keyboardAllowed ||
      e.target !== surface ||
      e.isComposing ||
      e.code === "Tab"
    )
      return;
    const id = usage.get(e.code);
    if (!id) return;
    e.preventDefault();
    // A repeat after focus returns still belongs to the old physical press.
    if (!e.repeat && !keys.has(id)) {
      keys.add(id);
      key(id, true);
    }
  });
  surface.addEventListener("keyup", (e) => {
    const id = usage.get(e.code);
    if (keys.delete(id)) {
      e.preventDefault();
      key(id, false);
    }
  });
  surface.addEventListener("blur", release);
  window.addEventListener("blur", release);
  document.addEventListener("visibilitychange", () => {
    if (document.hidden) release();
  });

  const point = (e, clamp) =>
    videoPoint(
      surface.getBoundingClientRect(),
      video.videoWidth,
      video.videoHeight,
      e.clientX,
      e.clientY,
      clamp,
    );
  const wheel = (dx, dy) => {
    if (i16(dx) || i16(dy)) emit({ type: "wheel", dx: i16(dx), dy: i16(dy) });
  };
  function mouseButtons(mask) {
    for (const [bit, name] of buttons)
      if ((mask ^ mouseMask) & bit) button(name, Boolean(mask & bit));
    mouseMask = mask;
  }
  function mouse(e) {
    if (
      !enabled ||
      !mouseAllowed ||
      e.target !== surface ||
      document.activeElement !== surface
    )
      return;
    const pos = point(e, Boolean(mouseMask));
    if (!pos) return;
    emit(pos);
    if (mouseOwner === e.pointerId) mouseButtons(e.buttons);
    e.preventDefault();
  }
  surface.addEventListener("contextmenu", (e) => {
    if (enabled) e.preventDefault();
  });
  surface.addEventListener(
    "wheel",
    (e) => {
      if (
        !enabled ||
        !mouseAllowed ||
        document.activeElement !== surface ||
        !point(e, false)
      )
        return;
      e.preventDefault();
      const unit = [2.4, 120, 360][e.deltaMode] || 2.4;
      wheel(e.deltaX * unit, -e.deltaY * unit);
    },
    { passive: false },
  );
  surface.addEventListener("pointerdown", (e) => {
    if (!enabled || !mouseAllowed || e.target !== surface || !point(e, false))
      return;
    e.preventDefault();
    surface.focus({ preventScroll: true });
    surface.setPointerCapture(e.pointerId);
    if (e.pointerType === "mouse") {
      mouseOwner = e.pointerId;
      mouse(e);
      return;
    }
    const touch = {
      x: e.clientX,
      y: e.clientY,
      startX: e.clientX,
      startY: e.clientY,
      started: performance.now(),
      moved: false,
      group: touches.size > 0,
      drag: false,
    };
    touches.set(e.pointerId, touch);
    if (touch.group) {
      for (const item of touches.values()) {
        item.group = true;
        if (item.drag) {
          button("left", false);
          item.drag = false;
        }
      }
    } else if (mode === "direct") emit(point(e, true));
  });
  surface.addEventListener("pointermove", (e) => {
    if (e.pointerType === "mouse") {
      mouse(e);
      return;
    }
    const t = touches.get(e.pointerId);
    if (!enabled || !t) return;
    e.preventDefault();
    const dx = e.clientX - t.x,
      dy = e.clientY - t.y;
    t.x = e.clientX;
    t.y = e.clientY;
    if (t.group) {
      if (touches.size === 2) wheel(dx * 1.2, -dy * 1.2);
      return;
    }
    const alreadyMoved = t.moved;
    t.moved ||= Math.hypot(t.x - t.startX, t.y - t.startY) > 5;
    if (!alreadyMoved && t.moved && performance.now() - t.started >= 350) {
      t.drag = true;
      button("left", true);
    }
    if (t.moved && mode === "direct") emit(point(e, true));
    else if (t.moved && (i16(dx) || i16(dy)))
      emit({ type: "relative", dx: i16(dx), dy: i16(dy) });
  });
  surface.addEventListener("pointerup", (e) => {
    if (!enabled) return;
    if (e.pointerType === "mouse") {
      mouse(e);
      if (mouseOwner === e.pointerId && !e.buttons) mouseOwner = null;
      return;
    }
    const t = touches.get(e.pointerId);
    if (!t) return;
    touches.delete(e.pointerId);
    e.preventDefault();
    if (t.drag) button("left", false);
    else if (!t.group && !t.moved)
      click(performance.now() - t.started >= 550 ? "right" : "left");
  });
  surface.addEventListener("pointercancel", release);
  surface.addEventListener("lostpointercapture", (e) => {
    if (touches.has(e.pointerId) || e.pointerId === mouseOwner) release();
  });
  return {
    setEnabled(value, keyboard = false, mouse = false) {
      if (
        enabled !== value ||
        keyboardAllowed !== keyboard ||
        mouseAllowed !== mouse
      )
        release();
      enabled = value;
      keyboardAllowed = keyboard;
      mouseAllowed = mouse;
      surface.dataset.input = enabled && mouseAllowed ? "on" : "off";
    },
    setMode(value) {
      if (value !== mode) {
        release();
        mode = value;
      }
    },
    release,
  };
}

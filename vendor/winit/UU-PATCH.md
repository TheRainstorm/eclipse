# Local winit patches

This vendored winit retains its upstream license. Local platform changes:

- X11: tolerate a window being destroyed before its geometry is queried.
- Wayland: retain the intended size when moving between displays with different scales.
- Windows: window activation calls `SetForegroundWindow` without synthesizing
  an Alt press/release. The upstream activation helper also runs on explicit
  focus requests; injecting Alt changes held modifiers and reaches streaming
  keyboard hooks. The GUI launcher delegates foreground permission to newly
  launched stream processes with `AllowSetForegroundWindow` and records native
  activation results. Windows can still refuse activation; no input is injected
  to bypass that decision.
- Windows: `WindowExtWindows::set_visible_no_activate` updates the toolkit's
  visibility flag and uses `SetWindowPos` with `SWP_NOACTIVATE`, preserving
  placement and Z order. Boss-key restoration uses this to show every saved
  window while only its explicitly selected window requests foreground. The
  normal `set_visible` API keeps its upstream behavior.
- Windows: coalesce application redraw requests into one posted notification per
  window, including hidden coordinators. Drawing runs through `RedrawRequested`
  instead of a repaint producer or low-priority `WM_PAINT`; OS exposure and
  resize paints still use their native path. Reentrant redraws are buffered and
  deduplicated, buffered work wakes the loop without changing its idle policy,
  and each buffer drain yields after a redraw. Hardware input is dispatched
  before posted frame messages so animation cannot indefinitely precede it.

- Windows: mouse button messages carry the signed client position of the
  transition. Publish it before the button event when it changed or a leave
  cleared the position. During a drag the originating window keeps capture
  until its last button is released. If Windows takes capture first, retire
  only that window's outstanding buttons at its last observed position.
  See [WM_LBUTTONUP](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-lbuttonup)
  and [WM_CAPTURECHANGED](https://learn.microsoft.com/en-us/windows/win32/inputdev/wm-capturechanged).

- Windows: capture the original window placement before the first fullscreen
  transition. Initialize the size required by
  [GetWindowPlacement](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getwindowplacement)
  and keep the snapshot across monitor switches until fullscreen exits.

Windows API contracts:
[SetForegroundWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setforegroundwindow),
[AllowSetForegroundWindow](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-allowsetforegroundwindow).
[SetWindowPos](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setwindowpos).
[PostMessage](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-postmessagew),
[PeekMessage](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-peekmessagew).

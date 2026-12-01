# 浏览器控制端的实现与验证

控制端由 `web-client/` 中的静态网页和一个 Rust/WASM 模块组成。浏览器连接原生主机的普通 IP 共享入口，或通过账号服务器选择设备、领取限时授权。三个入口复用原生引导、媒体和权限协议。构建、部署及用户操作见[浏览器控制端指南](../guides/browser-controller.md)。

## 实现职责

| 组件 | 负责的事情 |
|---|---|
| `web-client/app.js` | 连接表单、配对码、方向目录、分享自动领取、视频首帧、显示器切换、连接路径和由主机确认的输入状态。 |
| `web-client/input.js` | 把可见视频区域映射到远端坐标，处理鼠标、触屏、触摸板和 USB HID 键盘输入。失焦、取消和断开时释放本次持有的输入。 |
| `web-client/protocol.js` | 打开 WSS 或局域网 WS、驱动设备认证、建立引导及媒体 RTCPeerConnection、换屏时更新媒体并处理 DataChannel。 |
| `crates/uu-proto` 与 `crates/uu-web-protocol` | 共用设备证明、挑战及会合的规范字节、SPAKE2 和确认标签。浏览器通过 WebCrypto 使用设备密钥签名，WebRTC 实现负责解码。 |

界面沿用一套状态与色彩规则。蓝灰提供上下层区分，浅薄荷色用于主操作及已确认的连接，琥珀色用于等待或到期，结束会话使用低饱和红色。连接时画面占据主视区，手机竖屏将触控工具放在画面下方，较宽的横屏将同一组工具移到侧边，让视频用到更多高度。控件保留文字、焦点和状态，让操作含义不取决于配色。样式整理参考 Stitch 以视觉层级、语义色彩和组件角色描述界面的方法。[Stitch Skills](https://github.com/google-labs-code/stitch-skills)

普通浏览器设备密钥按站点与连接范围保存。支持时，IndexedDB 可保存不可导出的私钥；不可用时，新浏览器会话需再次建立设备身份。TURN 账号密码只用于本次登记。受邀浏览器使用临时身份，分享片段从地址栏移除后只保存在内存。网页不会向账号服务发送端到端分享密钥。传输和授权的完整顺序见[统一 WSS 架构](../architecture/unified-signaling.md)。

内置浏览器可能支持 WebRTC 而缺少 WebCrypto 的 Ed25519。单次链接在此情况下用 WASM 创建临时 Ed25519 身份，种子来自浏览器的安全随机源，握手结束后释放临时密钥。会合与媒体主机仍验证同一协议里的设备签名。[Chrome Ed25519 支持说明](https://developer.chrome.com/release-notes/137#ed25519_in_web_cryptography)

部分 WebKit 构建会拒绝带显式 `?transport=udp` 的 TURN 地址。网页将 Eclipse 的 UDP TURN 地址以不带可选查询串的形式交给浏览器，保留地址、端口和临时凭据。Chromium 与 Linux WebKit 均已验证可通过仅监听 UDP 的测试中继出画面。[TURN URI 语法](https://www.rfc-editor.org/rfc/rfc7065.html#section-3.1)

## 可重复的检查

先构建与前端同一修订的原生 CLI 和 Web 静态目录，准备 Chromium。普通 IP 回归使用独立配置、独立网页 origin、测试证书和真实主机配对批准。两条命令分别检查生成画面与私有 Xvfb 桌面，后者需要 X11 测试工具。输出路径用本次测试的新目录。

~~~sh
cargo build --release --locked -p uu-cli --bin eclipse-cli
python3 web-client/build.py
python3 tools/browser/unified_smoke.py --exe target/release/eclipse-cli --output artifacts/web-ip
python3 tools/browser/unified_smoke.py --exe target/release/eclipse-cli --desktop --output artifacts/web-desktop
python3 tools/browser/unified_smoke.py --exe target/release/eclipse-cli --lan-ws --switch-display --autoplay-first-frame-timeout --output artifacts/web-lan-switch
~~~

第三条命令使用私有 Sway 合成器生成两个实际输出，验证密码初配、重连、切屏和手动播放后仍无首帧的退出。账号回归可使用同修订的生成画面测试主机。附加 `--force-relay` 会检查实际选中的 ICE 候选，输出浏览器解码帧、像素变化和音调测量。需要测试真实触屏和软键盘事件时，使用私有 Xvfb 的 `--controlled-link`，也可以用 `--hold-seconds 60` 检查在持续观看期间是否一直解码。

~~~sh
cargo build --release --locked -p uu-core --example browser_account_fixture
python3 tools/browser/turn_smoke.py --fixture-exe target/release/examples/browser_account_fixture --force-relay --output artifacts/web-turn-relay
python3 tools/browser/turn_smoke.py --fixture-exe target/release/examples/browser_account_fixture --force-relay --controlled-link --without-webcrypto-ed25519 --strict-udp-urls --hold-seconds 60 --output artifacts/web-turn-touch
~~~

## 已验证的边界

| 隔离环境中的实际路径 | 观测 |
|---|---|
| Chromium → 普通 IP 主机 | 在 390 像素宽视口由主机批准临时 PIN，H.264 解码为 640×360。两次采样从 7 帧增至 58 帧，取样像素改变。未获允许的网页 origin 被拒绝。 |
| Chromium → 受控 Xvfb 桌面 | 实际解码 1280×720。远端 X 事件确认画面中心点击位于 (640, 360)，并收到键盘、触屏、拖动、触摸板、双指滚动及软键盘组合键。浏览器标签页失焦、手势取消和断开均释放已按下的键鼠，回焦后仍物理按住的旧键不会被重新取得。 |
| Chromium → 本地账号 TURN 服务 → 原生主机 | 账号登录、目录选择和设备配对后，320×180 视频从 7 帧增至 49 帧，解码的测试音调 RMS 约 0.0353。 |
| Chromium → 同一账号服务的临时只读链接 | 领取后视频从 8 帧增至 50 帧，解码的测试音调 RMS 约 0.0353。来宾固定只读，显式撤销结束活动连接，再次领取同一链接被拒。 |

另一次强制 TURN/UDP 中继的实流回归核对了引导和媒体连接选中的候选对，两个连接的本端、对端候选类型均为 `relay`。普通账号会话从 7 帧增至 49 帧，临时来宾从 6 帧增至 48 帧，两路实际解码的测试音调 RMS 均约 0.0353，撤销和重放拒绝也通过。测试使用隔离的本地账号服务器，公网 NAT 与到实际 VPS 的路径仍待现场验证。桌面 Chromium 的触屏事件和移动视口已验证，Android 与 iOS 实体浏览器的系统软键盘、后台挂起、网络切换和手势保留区仍待实机验收。

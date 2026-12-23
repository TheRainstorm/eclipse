<div align="center">
  <img src="assets/branding/eclipse-256.png" width="92" height="92" alt="Eclipse 日蚀">
  <h1>Eclipse · 日蚀</h1>
  <p><strong>远端，如在眼前。</strong><br>用 Rust 构建的开源、低延迟、零账号绑定 Windows / Linux 远程桌面与串流工作台</p>
  <p>
    <a href="https://therainstorm.github.io/eclipse/"><img src="https://img.shields.io/badge/产品主页-GitHub%20Pages-16746d?style=flat-square" alt="产品主页"></a>
    <a href="https://github.com/TheRainstorm/eclipse/releases"><img src="https://img.shields.io/github/v/release/TheRainstorm/eclipse?style=flat-square&color=d9822b&label=最新版本" alt="最新版本"></a>
    <img src="https://img.shields.io/badge/平台-Windows%20%7C%20Linux-2c4a52?style=flat-square" alt="Windows | Linux">
    <img src="https://img.shields.io/badge/核心-Rust%20%2B%20WebRTC-4f6367?style=flat-square" alt="Rust + WebRTC">
    <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/许可-MIT%20%2F%20Apache--2.0-3b7a57?style=flat-square" alt="MIT / Apache-2.0"></a>
  </p>
  <p>
    <a href="https://therainstorm.github.io/eclipse/">🌐 产品展示页</a> ·
    <a href="https://github.com/TheRainstorm/eclipse/releases">⬇️ 下载完整包</a> ·
    <a href="docs/guides/getting-started.md">🚀 30 秒上手</a> ·
    <a href="docs/README.md">📚 精简文档</a> ·
    <a href="docs/releases/v0.25.12.md">✨ v0.25.12 更新日志</a>
  </p>
</div>

---

**Eclipse** 把**多屏远程办公**、**低延迟游戏串流**、**安全自托管组网**与**后台加密端口转发**整合进同一个轻量级开源桌面应用。Windows 与 Linux 均可同时作为控制端和被控端（Linux 原生运行，无需 Wine），端到端 Ed25519 设备鉴权，不依赖任何商业账号体系。

## ✨ 核心亮点

| 维度 | Eclipse 的独特优势 |
|---|---|
| 🖥️ **多屏工作区 & 按需虚拟屏** | 同窗多设备/多屏幕标签管理，支持拆分独立窗口到副屏、连续跨屏拖动与逐屏画质配置；Windows 原生驱动与 Linux 无头 Sway 按需创建临时/持久虚拟显示器。 |
| 🤝 **双指针同屏协作 & 会话中心** | 独创按屏开启**同屏双指针协作**（主控与被控各持独立鼠标、共享键盘焦点）；悬浮会话中心实时按客户端管理键鼠/手柄权限，支持「共享游戏厅」房主优先模式。 |
| ⚡ **超低延迟 & RS 0-RTT 抗丢包** | H.264 / HEVC / AV1 硬编解码 + Windows HDR10 + Late-Latch 迟锁呈现；内置 **Reed-Solomon 多包前向纠错 (FEC 0%–50%)**，Wi-Fi 或跨网连续丢包无需等待重传直接还原画面。 |
| 🌐 **全场景自由组网** | 支持 **局域网 / IP 直连**、**内置 Tailscale 节点**（免装官方客户端，节点自动命名为 `eclipse-<设备名>`）、**免账号社区 DHT 打洞**、**自建单文件 VPS（WSS 账号 + TURN 中继 + 跨账号远程协助）** 以及 **Web 浏览器控制端**。 |
| 🚇 **独立后台端口转发** | 配置「自动开启」规则后，打开软件即在后台通过 Ed25519 加密通道自动映射远端端口到 `127.0.0.1`，**无需打开串流画面**，断线自动退避重连。 |
| 🔒 **隐私托管 & 国内无忧更新** | Windows 后台服务支持锁屏/登录前被控；隐私模式可同步**禁用远端实体键鼠**；内置锁屏/关机/截屏快捷操作；软件内支持**国内加速镜像源切换**与**离线压缩包一键覆盖更新**。 |

## 🖼️ 界面预览

<p align="center">
  <img src="docs/images/eclipse-devices.webp" alt="Eclipse 设备列表与壁纸工作台" width="100%">
</p>
<p align="center"><sub>多设备管理、壁纸工作台与一键连接（完整界面互动预览见 <a href="https://therainstorm.github.io/eclipse/#showcase">产品展示页</a>）</sub></p>

<details>
<summary>展开查看更多实机截图（串流诊断 HUD 与悬浮菜单 / 插件与设置）</summary>
<br>
<p align="center">
  <img src="docs/images/eclipse-streaming.webp" alt="Eclipse 串流 HUD 与展开的悬浮菜单" width="100%">
</p>
<p align="center">
  <img src="docs/images/eclipse-settings.webp" alt="Eclipse 应用设置与独立插件模块" width="100%">
</p>
</details>

## 🚀 30 秒开始使用

前往 [GitHub Releases](https://github.com/TheRainstorm/eclipse/releases) 下载对应平台完整包：

- **Windows**：解压 `eclipse-windows-x64-*.zip` 到任意可写目录，双击 `eclipse.exe` 即可运行（默认便携模式，数据存在程序旁 `eclipse-data/`）。需要作为常驻被控端时，在「服务管理」一键部署后台服务。
- **Linux**：解压 `eclipse-linux-x86_64-*.tar.gz` 后执行：
  ```sh
  python3 install.py && ~/.local/bin/eclipse
  ```
- **升级体验**：在「应用设置 → 关于 → 软件更新」中默认自动回退国内加速镜像，也支持直接选择本地压缩包**一键离线更新**（保留全部配置与配对，无需手动解压覆盖）。

> 完整包随附可选的 **壁纸合集** 与 **UU 兼容** 插件（默认全部关闭，在「应用设置 → 插件」按需启用）；原生串流无需启用任何插件。

## ⚖️ 定位对比

| 特性 | **Eclipse** | Sunshine + Moonlight | 商业远控（UU / ToDesk 等） |
|---|---|---|---|
| **架构与开源** | Rust 单应用兼任主被控 · MIT / Apache-2.0 | 主机与客户端分离 · 开源 | 闭源商业服务 |
| **账号与隐私** | 原生零账号，支持 IP / Tailscale / DHT / 自建 VPS | 局域网配对，外网需自配 VPN/转发 | 依赖官方账号与中继服务器 |
| **多屏 & 虚拟屏** | 多屏标签、拆窗合并、Win/Linux 按需虚拟屏 | 依赖第三方插件或独立客户端分支 | 支持多屏与虚拟屏（部分付费） |
| **协作与后台工具** | 双指针同屏协作、会话中心、**独立后台端口转发** | 侧重单人游戏串流 | 侧重常规远控与协助 |
| **弱网抗丢包** | Reed-Solomon 0%–50% 可调 FEC | 固定 20% RS FEC | 商业自研私有协议 |

## 🏗️ 架构与源码构建

主程序采用 Rust Workspace 组织，Tailscale 内置节点组件使用 Go (`tools/tailnet`)：

```text
crates/uu-gui         图形界面、多屏标签工作区、GPU 呈现与本地设置
crates/uu-cli         CLI 工具、eclipse-signal 信令/TURN/DHT 服务端与 Windows 服务监督
crates/uu-core        Ed25519 设备信任、多路由传输、RS FEC、后台端口转发与会话编排
crates/uu-media       软硬件编解码、HDR10、Opus 音频与呈现支持
crates/uu-capture     Windows DXGI/GDI 与 Linux X11/Wayland/Sway 采集
crates/uu-input       统一 HID 输入注入、双指针同屏协作与隐私键鼠屏蔽
crates/uu-plugin-sdk  动态插件契约与共享界面控件
```

```sh
# 运行测试
cargo test --workspace --lib --bins --locked -- --test-threads=1

# 打包完整发行包（需对应平台工具链与 Go）
python3 tools/windows/package.py
python3 tools/linux/package.py
```

更多细节请查阅精简后的核心文档：[快速上手](docs/guides/getting-started.md) · [自建 VPS 指南](docs/guides/turn-accounts.md) · [核心架构](docs/architecture/README.md) · [Windows / Linux 构建](docs/development/README.md) · [路线图](docs/roadmap.md)。

---

<p align="center">
  致谢 <a href="https://github.com/moonlight-stream/moonlight-qt">Moonlight</a>、<a href="https://github.com/LizardByte/Sunshine">Sunshine</a>、<a href="https://github.com/AlkaidLab/foundation-sunshine">Foundation Sunshine</a>、<a href="https://github.com/VallierDev/uu-remote-linux">uu-remote-linux</a> 及 Rust / WebRTC / egui 开源社区。<br>
  原创代码采用 <a href="LICENSE-MIT">MIT</a> OR <a href="LICENSE-APACHE">Apache-2.0</a> 双许可 · <a href="docs/legal/licensing-and-compatibility.md">许可与兼容声明</a>
</p>

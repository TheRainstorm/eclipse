# 总体架构与资源所有权

Eclipse 使用同一个 Rust 核心引擎同时驱动桌面 GUI、CLI、Windows 后台服务、自建信令服务以及独立的运行时插件。代码边界围绕**资源所有权与生命周期**划分，而非简单按线程拆分。

## 工作区分层

| Crate | 职责 |
|---|---|
| `uu-gui` | 桌面主窗口、多屏串流标签工作区、GPU 渲染呈现、输入捕获与本地设置 |
| `uu-cli` | CLI 命令入口、`eclipse-signal` 信令/TURN/DHT 服务端、Windows 服务托管与监督 |
| `uu-core` | 设备密钥与授权、连接准入、多路由传输、RS FEC、后台端口转发、媒体与虚拟屏编排 |
| `uu-capture` | 跨平台画面采集（DXGI / GDI 回退 / X11 / Wayland Portal / PipeWire）与光标捕获 |
| `uu-input` | 统一 HID 输入建模、平台注入、按键抬起跟踪、Windows/X11 同屏双指针与隐私输入屏蔽 |
| `uu-media` | 软硬件编解码（NVENC / AMF / Intel VPL / Media Foundation / VA-API / OpenH264 / PyroWave）、Opus 音频与 D3D 呈现 |
| `uu-clipboard` | 跨平台剪贴板文本与图片（RGBA/PNG）读写适配 |
| `uu-proto` | 协议无关的媒体、音频与控制数据结构 |
| `uu-plugin-sdk` | 通用插件契约、动态库加载器、共享引擎类型与主题控件 |
| `animal-island-ui` | 纯 egui 可复用基础控件，不持有业务状态 |

外置协议或扩展能力通过 `uu-plugin-sdk` 动态库接入，主仓库不静态绑定任何第三方协议提供方。SDK 要求主程序、标准库与插件按同一源码提交和工具链精确匹配构建，完整安装包随包附带已校验的默认关闭插件。

## 主机服务与会话所有权

`host_runtime` 统一 GUI 前台共享与 Windows 后台服务的启动路径，`shared_host` 持有全局配置所有权、授权状态与活动会话表。

一个已认证连接可跨越多次媒体阶段（如切换显示器或单路控制恢复）：替换采集、编码与 WebRTC 媒体轨道时，连接身份和虚拟屏租约保持连续。

| 所有者 | 生命周期边界 |
|---|---|
| `HostOwner` | 同一配置仅允许一个活动主机实例；所有监听入口与挂起设备操作收尾后才释放 |
| `SessionGate` / `SessionLease` | 撤权或断开先发取消信号，等待实际会话清理完成后再从活动表注销 |
| `shared_capture::Owner` | Windows 同一物理显示器仅维护一份 DXGI duplication，多客户端共享只读帧租约，最后一个订阅退出后释放 |
| `NativePeer` | 封闭子任务注册表，关闭传输并等待所有辅助任务和 socket 退役 |
| `connection::Controller` | 控制端状态机：`Idle → Live → Closing → Idle`；`Closing` 阶段丢弃晚到帧，确认 `stopped` 后才执行重连或清理 |

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Live: 安装控制器
    Live --> Closing: 释放输入并请求断开
    Live --> Idle: 核心异常结束并完成退役
    Closing --> Idle: 核心确认 stopped
    Idle --> Live: 执行挂起的重连动作
```

## Windows 服务与数据隔离

- **便携默认**：Windows 默认在程序旁创建 `eclipse-data/` 保存 `data/`（配置、设备、密钥、主机副本）与 `state/`（日志、缓存）。
- **受保护运行态**：Windows 后台服务在 `%ProgramData%\EclipseRemoteHost\profiles\<id>\` 中以受限 ACL 独立运行，GUI 通过受保护命名管道 IPC 管理服务、读写状态与下发设置。
- **独立后台版本**：`tools/windows/service-version.txt` 记录随包后台版本，客户端更新后可在空闲时安全部署或按需手动更新后台，不中断正在进行的串流。

## 验证原则

修改公共路径后，应在本机运行对应模块单元测试并检查跨平台编译；原生网络测试共享固定本地端口池，须串行执行：

```sh
cargo test --workspace --lib --bins --locked -- --test-threads=1
cargo check --workspace --all-targets --target x86_64-pc-windows-gnu --locked
```

更多构建与发布细节见 [Windows 构建](../development/windows-build.md)、[Linux 构建](../development/linux-client.md) 与 [CI 与发布](../development/ci.md)。

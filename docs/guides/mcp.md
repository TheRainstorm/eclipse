# 本地 MCP 控制

`eclipse-cli mcp` 提供一个仅通过标准输入输出通信的 MCP 服务，让 AI agent 查询和操作当前用户正在运行的串流窗口。它不开放任意 shell 命令，也不监听公网端口。

## 启动

先保持 Eclipse 串流窗口运行，再让 MCP 客户端启动：

```json
{
  "mcpServers": {
    "eclipse": {
      "command": "eclipse-cli",
      "args": ["mcp"]
    }
  }
}
```

Windows 完整包内通常是 `eclipse-cli.exe`；请把 MCP 客户端配置中的命令改成实际完整路径。服务从当前用户配置目录发现 `stream-workspace-v3-*` 端点，并使用该端点原有的同用户私有文件、随机令牌和 HMAC 认证。

## 工具

| 工具 | 用途 |
|---|---|
| `eclipse_list_sessions` | 列出活动串流会话、文件传输是否可用及是否已建立直连 |
| `eclipse_get_stream_ui` | 查看选中屏幕、视频尺寸、活动页、全屏、仅观看、统计 HUD 和菜单状态 |
| `eclipse_set_stats_hud` | 用布尔值 `visible` 显示或隐藏指定串流的本地统计 HUD，并返回更新后的界面状态 |
| `eclipse_list_transfers` | 查看指定会话的文件传输列表、进度、速度、方向和终态 |
| `eclipse_get_transfer` | 按 `transfer_id` 立即读取一条传输记录 |
| `eclipse_send_file` | 从控制端发送一个绝对路径的本地普通文件 |
| `eclipse_dismiss_finished` | 一次性清除所有完成、失败或取消的 HUD 记录，活动任务不受影响 |
| `eclipse_wait_transfer` | 等待指定传输到达终态并返回最终快照 |

只有一个活动会话且所有工作区都能响应时，可以省略目标。存在多个会话时，从 `eclipse_list_sessions` 的同一行复制 `workspace` 和 `session`。升级前后的工作区可以同时运行，编号可能重复。若 `unavailable_workspaces` 非零，必须显式指定可用的 `workspace`。工作区进程重启后需重新列出会话。

例如，单路串流时调用 `eclipse_set_stats_hud` 并传入 `{"visible":true}`，重复调用会保持开启。该选项只作用于本次串流。返回的 `active_view` 表示当前页是否活动，`stats_hud` 表示该页的显示偏好。尚未取得视频尺寸时 `video_size` 为 `null`。界面状态查询只返回元数据。

示例工具调用参数：

```json
{
  "name": "eclipse_send_file",
  "arguments": {
    "workspace": "a976bd64-46c2-424a-91e0-d3d2d30de3d2",
    "session": 2,
    "path": "C:\\Users\\example\\Desktop\\report.pdf"
  }
}
```

发送回执会返回实际 `workspace`、`session` 和 `transfer_id`，可用这些值等待同一条记录：

```json
{
  "name": "eclipse_wait_transfer",
  "arguments": {
    "workspace": "a976bd64-46c2-424a-91e0-d3d2d30de3d2",
    "session": 2,
    "transfer_id": 3,
    "timeout_ms": 60000
  }
}
```

返回值包含实际传输模式和速度。`mode` 为 `DirectP2p` 时使用加密直连 TCP；`DataChannel` 是受控回退，通常明显较慢。

`eclipse_wait_transfer` 查询单条记录。记录被清除或会话已结束时会返回错误。若发送请求未收到确认，先查看传输列表再决定是否重试，避免重复发送。

## 开发时预览界面

在 Linux 上安装 Python 3.9 或更高版本、Xvfb、软件 OpenGL 和中文字体。先在可信的 Eclipse 源码目录准备好 Rust 工具链、系统依赖和测试构建，再从目录根启动。

```sh
cargo test --locked -p uu-gui --bin eclipse --no-run
eclipse-cli mcp --ui-preview .
```

此选项允许服务执行该源码目录的 Python 脚本与离线 Cargo 测试。只在信任源码及其构建脚本时启用。默认启动不会公布或接受 `eclipse_preview_ui`。每次预览都用临时配置、独立的虚拟显示器和生成的示例设备绘制原生控件，无需运行中的串流。工具调用无法指定命令、源码目录、显示器或输出路径。

```json
{
  "name": "eclipse_preview_ui",
  "arguments": {
    "surface": "device-details",
    "width": 560,
    "language": "en",
    "long_names": true,
    "include_image": true
  }
}
```

| 页面 `surface` | 宽度范围 | 默认宽度 |
|---|---|---|
| `devices`、`wallpaper`、`empty`、`device-menu`、`device-details`、`device-config` | 560–1240 | 1100 |
| `service-management`、`service-degraded`、`assistance-menu`、`assistance-request`、`assistance-notice` | 560–1240 | 1100 |
| `connections`、`add-server`、`edit-server`、`add-device`、`settings`、`appearance`、`shortcuts`、`virtual-displays`、`transfers` | 560–1240 | 1100 |
| `host-sessions`、`host-send` | 360–600 | 480 |
| `menus` | 1100–1240 | 1100 |

`theme` 支持 `sky_blue`（默认）、`light_blue`、`light_blue_dark`、`animal` 和 `animal_dark`。`language` 支持 `zh`（默认）和 `en`。`long_names` 可为设备、会话和传输文件生成长名称。返回的第一项是布局 JSON，包含文字、矩形边界 `[左, 上, 右, 下]`、排版省略标志 `elided` 和绘制裁切标志 `clipped`。滚动区边缘和弹层下方也可能有文字，判断是否遮挡时应结合截图。第二项为 PNG，可用 `include_image: false` 省略。

## 边界

- MCP 服务只控制同一用户的本地 Eclipse 会话，不替代设备配对、主机授权或屏幕选择。
- `eclipse_send_file` 只接受绝对路径的普通文件；目录和任意命令不在当前工具范围内。
- MCP 的 stdout 只输出协议消息，诊断信息写入 stderr。
- 服务退出不会关闭已有的 Eclipse 串流窗口。

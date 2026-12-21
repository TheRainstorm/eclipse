# 文档索引

Eclipse 的使用指南、实现说明与性能研究按主题分组。开始使用先看[项目 README](../README.md)；正式包行为以[对应版本说明](releases/README.md)为准。

## 按目标阅读

| 你要做的事 | 从这里开始 |
|---|---|
| 安装或从源码构建 | [Windows](development/windows-build.md) · [Linux](development/linux-client.md) |
| 连接电脑、配对和授权 | [设备连接与共享](guides/device-connection-and-trust.md) · [Tailscale](guides/tailscale.md) · [DHT 与 TURN 使用指南](guides/dht-turn-network.md) · [社区节点部署](guides/community-direct.md) · [TURN服务器](guides/connection-service.md) |
| 从浏览器连接桌面或部署 Web 控制端 | [浏览器连接与静态部署](guides/browser-controller.md) · [实现与验证](development/browser-client.md) |
| 找回配置、备份或使用便携目录 | [配置存储与迁移](guides/configuration-storage.md) |
| 管理显示器和共享权限 | [多屏与窗口](guides/multiple-displays.md) · [虚拟显示器](guides/virtual-displays.md) · [会话中心](guides/host-session-control.md) |
| 调整画质或理解延迟 | [客户端与服务端设置](guides/client-and-server-settings.md) · [HUD](guides/hud.md) · [延迟统计口径](performance/native-latency.md) |
| 启用随包插件 | [插件指南](guides/plugins.md) |
| 让 AI agent 操作串流 | [本地 MCP 控制](guides/mcp.md) |
| 参与开发或研究实现 | [架构与所有权](architecture/architecture.md) · [构建与验证](development/README.md) · [性能与测量](performance/README.md) |

## 分类导航

- [使用指南](guides/README.md)：连接、配置、会话、多屏与常用设置。
- [架构与实现](architecture/README.md)：模块边界、协议、采编呈现、输入及界面设计。
- [UU 兼容与协议研究](compatibility/README.md)：独立兼容能力、接入与身份、调查记录。
- [性能、延迟与测量](performance/README.md)：指标定义、测量方法、实验与研究综述。
- [构建、验证与开发](development/README.md)：Windows/Linux 构建、CI、探针及源码参考。
- [许可与依赖](legal/README.md)：项目许可、第三方通知及分发边界。
- [版本与发布记录](releases/README.md)：已发布版本、历史说明及发布流程。

[产品方向](vision.md)和[路线图](roadmap.md)分别说明长期目标、当前缺口与完成判据。图片位于 `images/` 和 `assets/`，由对应文章引用。

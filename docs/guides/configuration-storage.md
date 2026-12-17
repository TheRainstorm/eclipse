# 数据目录、便携模式与迁移

Windows 默认在程序旁的 `eclipse-data` 保存数据和状态。Linux 会保留已有的 XDG 数据和托管安装目录，在用户主目录内首次启动独立开发程序时也可使用便携布局。

## 默认位置

| 内容 | Windows | Linux |
|---|---|---|
| 设置、设备、配对身份、插件数据 | `程序目录/eclipse-data/data` | `~/.local/share/eclipse` |
| 日志与运行状态 | `程序目录/eclipse-data/state` | `~/.local/state/eclipse` |
| Windows 服务运行资料 | `%ProgramData%/EclipseRemoteHost/profiles/<服务存储标识>/` | 不适用 |

Windows 无需手工创建便携标记或执行安装脚本。程序目录需要可写；无法创建数据时显示错误，不悄悄改用另一份配置。Linux 尊重 `XDG_DATA_HOME`、`XDG_STATE_HOME` 设置。

```text
Eclipse/
├── eclipse.exe             # Linux 为 eclipse
├── eclipse-cli.exe
├── plugins/
│   ├── uu/                 # 完整包自带，默认关闭
│   └── wallpaper-collects/  # 完整包自带，默认关闭
└── eclipse-data/            # Windows 首次运行自动创建
    ├── data/
    │   ├── gui-settings.yaml
    │   ├── community.yaml        # 社区引导节点列表
    │   ├── device-trust/
    │   │   ├── connections.yaml     # 共享选项、设备和设备专用串流配置
    │   │   └── client-presets.yaml  # 控制端全局预设及设备对它们的选择
    │   ├── plugins/
    │   └── server/          # 此配置的主机资料副本
    └── state/
```

应用偏好、设备和共享选项、连接服务别名及插件启用设置使用 YAML。升级后，程序在首次读取这些设置时校验同名旧 JSON，生成对应的 YAML 并保留旧文件。已有 YAML 优先；如果文件损坏，修复后再启动或重新打开配置页面。关闭正在编辑该设置的窗口或服务后再手工修改，可以避免并发保存。

每份配置的 `community.yaml` 包含初始引导节点。首次使用时取安装包模板，随后可直接编辑；保留 `bootstrap: []` 可清除默认引导节点。Windows 共享使用本配置的受保护主机副本，保存并应用主机的社区设置后生效。志愿节点默认读取其状态目录的同名文件，也可在启动时指定 `--config`。

## 在设置中更换目录

1. 打开「应用设置 → 常规 → 配置存储」。`data` 用于设置、设备、配对与插件，`state` 用于日志、缓存和运行记录。
2. 直接选择需要迁移的一个或两个目录。每一行都填写最终路径。要迁回便携目录，请分别选择程序旁的 `eclipse-data/data` 与 `eclipse-data/state`。
3. 选择「迁移并重启」。只复制改动的目录。新位置必须为空，两个目标不能相同或互相嵌套，也不能与原目录交叠。原文件保留。
4. 修改数据目录时，当前配置的 Windows 后台服务会等到串流和显示器操作结束再切换，可在准备期间取消。切换可能需要管理员确认。仅移动状态目录不会切换后台服务。请先退出使用同一份配置的其它客户端窗口。

迁移不复制锁、临时启动票据和运行端点。旧用户配置已经选中时，直接在这两行修改目标即可。升级请保留 Windows 程序旁的 `eclipse-profile.yaml`，Linux 自选位置保存在 `$XDG_CONFIG_HOME/eclipse/profile.yaml`，未设置时为 `~/.config/eclipse/profile.yaml`。

## 复制程序与独立试用

采用默认 Windows 目录时，退出此配置的所有窗口和托盘，并停止所属主机服务，再复制整个程序目录，即可携带客户端及服务端配置。Linux 也可显式使用程序旁的 eclipse-data 创建独立便携配置。

使用自选目录时，复制程序目录不会自动带走外部数据：同时备份所选的数据根目录，或先在设置中迁回默认便携目录。连接服务在配置内保存的凭据使用相对位置；自己选择的外部证书、令牌文件还需单独保留。

要体验首次使用，Windows 将完整包解压到新的可写目录即可；不要复制已有的 eclipse-data 或 eclipse-profile.yaml。Linux 可在新解压目录创建空的 eclipse-data，再运行该目录的程序。只想重看教程，在“应用设置 → 常规”点击“打开新手教程”，无需移动数据。

复制出的身份仍代表原设备。迁到另一台电脑并希望成为新的独立设备时，应使用空白配置重新配对。

## 可编辑的 YAML

在当前数据目录中，`community.yaml` 保存 DHT 引导节点，`gui-settings.yaml` 保存界面与串流默认偏好，`device-trust/connections.yaml` 保存设备、路线和共享设置。`plugins/settings.yaml` 保存插件选项，`connection-service-aliases.yaml` 保存本机别名。首次读取旧配置时会验证 JSON 后写入对应的 YAML，并保留旧文件。若 YAML 已存在，它就是生效的配置；解析失败会报告错误。配对密钥、数据库、缓存、日志和单次启动快照沿用各自的格式。

## Windows 主机服务

每份客户端配置的 data/server 保存独立的主机身份、配对密码、授权、连接服务与虚拟显示器设置。客户端和主机使用各自的身份。

Windows 同时运行一个 Eclipse 主机服务。启用某份配置时，服务使用 ProgramData 内的受保护运行资料，并将变更同步回所属的 data/server。设置内迁移会保留服务存储身份，调整回存位置；用户配置移动不改变已有持久虚拟屏的归属。Windows 服务注册、驱动安装与受保护运行日志属于当前电脑，不能只靠复制目录迁到其它电脑。

另一份程序配置不会自动接管当前服务；需要在“服务管理”中切换，有串流时先断开。在另一台电脑上使用被控功能时，仍需启用当地服务、检查防火墙和安装所需驱动。[后台服务说明](windows-background-service.md)

## Linux 主窗口与共享

Linux 的共享主机运行在登录桌面会话中。“关闭主窗口时最小化到系统托盘”开启且桌面托盘可用时，关闭主页只隐藏窗口，共享继续。明确选择“退出 Eclipse 并停止共享”或退出桌面会话才会停止，它不等同于 Windows 系统服务。

Wayland 的采集和输入遵循门户或合成器授权。更换数据目录不会绕过授权，重启后按桌面要求重新选择共享屏幕。[Linux 说明](../development/linux-client.md)

## 高级启动方式

ECLIPSE_PROFILE_DIR 可显式指定绝对数据根目录，内部仍为 data 与 state。它的优先级高于设置保存的位置，其次采用平台默认位置；显式启动覆盖不修改其它配置。在有该变量的启动环境里修改目录后，后续启动也需要更新或移除此覆盖。

程序旁的 `eclipse-data` 可用作便携目录。已有自选位置优先于默认路径。

收藏目录可以手工加入 PNG、JPEG、WebP、BMP 或 ICO；首次扫描时间视为收藏时间。壁纸缓存按最近使用最多保留 100 张，收藏不参与淘汰；启动先显示上一张缓存，再按刷新策略更新。

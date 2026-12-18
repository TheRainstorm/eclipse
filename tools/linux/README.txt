Eclipse — Linux

安装：python3 install.py
启动：~/.local/bin/eclipse，或应用菜单 Eclipse；旧 uu-client 启动别名保留。
CLI：~/.local/bin/eclipse-cli（保留 uu-rust 别名）
卸载：~/.local/bin/eclipse-uninstall，或在解压目录执行 python3 uninstall.py。
自定义安装前缀时，解压目录的卸载命令也需传相同 --prefix；已安装入口会识别本次安装。
默认保留用户配置；--purge 明确删除配置与缓存，--dry-run 只列出操作。
--purge 同时清除保存的目录选择；外部自选数据目录不会自动删除，请自行备份或删除。
卸载前退出所有 Eclipse 窗口和托盘；安装目录含便携数据时先备份，或明确使用 --purge。
完整包自带匹配的 UU 兼容插件与 wallpaper-collects 壁纸插件，默认关闭，可在插件管理中启用。

配对密码脚本（源码仓库 tools/linux/set_pairing_password.py，仅需 Python 3）：
python3 tools/linux/set_pairing_password.py
可加 --ssh <SSH目标> 操作远端。密码隐藏输入，不放入命令参数；默认检测当前用户正在
运行的 Eclipse 配置，多份配置或程序未运行时用 --data-dir <数据目录> 明确指定。
新密码用于后续配对，无需重启；保留原密码权限，无原密码时允许观看及控制，不授予
服务管理权限。已有配对设备不受影响。自动化可用 --password-stdin 从标准输入读取。

首次使用：默认 Eclipse 局域网，无需第三方账号。目标电脑启动服务后默认接收配对申请，将控制端八位码输入主机确认，不自动批准。
使用官方被控端时，在插件管理启用随包提供的 UU 插件，再从“UU 兼容客户端”登录；升级保留已有启用偏好、账号与设置。
原生连接提供 IP 直连、UU 寻址与TURN服务器，统一使用设备授权和共享设置。

共享支持 X11 与 Wayland。Wayland 通过系统门户选择画面及许可键鼠，需要 PipeWire、xdg-desktop-portal 和对应桌面后端；Sway等wlroots桌面在屏幕授权后可使用同合成器提供的虚拟键鼠，按所选输出与缩放定位；明确拒绝输入授权时保持只观看。不支持绕过系统授权的无人值守采集。
视频支持 H.264 / HEVC / AV1，按实际驱动和控制端能力协商。H.264 CBR 优先 VA-API，不可用时自动模式可回退 OpenH264；HEVC / AV1 / VBR 需要 Intel VPL dispatcher（libvpl.so.2）及 GPU runtime，不会静默换成 H.264。客户端可请求5–240帧并动态调整帧率和码率，4K60等组合的实际吞吐受格式预算、GPU和驱动限制。
兼容 UU 被控端可在应用设置选择优先 HEVC，实际硬解探针成功后才声明支持。
串流菜单提供画面、编码、声音和输入设置；新连接默认加入已有工作区，可移到独立窗口。
原生会话没有固定四条上限；并发受固定端口池、编码器和系统资源限制。多端可同时观看，键鼠按实际活动交接，空闲约0.5秒且无长按时允许另一端接手；手柄独立。Windows 同一物理屏共用采集，Linux 按各自后端和授权生命周期处理。切屏、失焦、断线会释放本会话输入。

Linux 虚拟显示器：在 Sway 会话中直接创建 HEADLESS 输出；没有物理显示器的 X11 主机会由 Eclipse
按需启动并管理一个无头 Sway 桌面。需安装 sway（建议同时安装 foot）；当前仅支持 SDR，最多 16 条配置。
“服务管理 → 虚拟显示器”和托盘均可管理；持久屏下次启动恢复，临时屏随所属串流断开自动禁用。
X11 桌面已有物理显示器时不会向 Xorg 添加虚拟输出；非 Sway Wayland 桌面请改用 Sway 或无头主机。

开启“关闭主窗口时最小化到系统托盘”后，关闭主页保留共享；点击托盘或再次启动同一
配置可恢复主页。“退出 Eclipse 并停止共享”会停止Linux共享。桌面需提供托盘支持，
如Waybar托盘模块或GNOME对应扩展。托盘不可用时保留窗口，避免隐藏后没有恢复入口。
原生图文剪贴板默认关闭，需双方许可及前台焦点，图片PNG压缩后上限8MiB；旧端沿用文本协议。
新版原生两端可协商有预算上限的XOR视频FEC，每组最多恢复一个丢失包；不兼容UU官方FEC。
原生手柄和陀螺仪使用 SDL 读取，主机通过虚拟 DS4 注入；Linux 主机需可访问 /dev/uhid，应用不会自动改设备权限或安装驱动。

运行需要 libva、libgbm、libepoxy、libwayland-client、libpulse、libpipewire-0.3、libxkbcommon、libxkbcommon-x11、ALSA（桌面推荐 PipeWire ALSA 插件）、OpenGL/EGL；虚拟显示器另需 sway，建议同时安装 foot。
登录/设置：$XDG_DATA_HOME/eclipse 或 ~/.local/share/eclipse。
首次使用新目录时复制旧 uu-remote 配置并保留原目录，已有 Eclipse 配置不会被覆盖。
便携模式：将完整包解压到可写的独立目录，在实际 eclipse 程序旁创建空的 eclipse-data
文件夹后直接运行。设置与插件数据在 eclipse-data/data，日志在 eclipse-data/state。
空目录可体验首次使用，原用户配置保留；不同版本各用一份目录。退出全部窗口和托盘
后复制整个程序目录即可携带配置，更新时保留 eclipse-data。应用设置 → 常规可查看路径。
说明：https://github.com/TheRainstorm/eclipse/blob/master/docs/guides/configuration-storage.md
支持 Wayland/X11；Wayland 系统快捷键捕获取决于合成器支持 shortcuts-inhibit 协议。
默认保留被控端原有显示布局，独占虚拟屏仅在显式选择时启用。

快捷键：Ctrl+Alt+S 信息；F/X 全屏；Q 退出串流；M 静音；H 悬浮入口；Z 捕获。
升级使用版本目录和原子链接切换，保留用户配置与现有进程；重开程序后使用新版。

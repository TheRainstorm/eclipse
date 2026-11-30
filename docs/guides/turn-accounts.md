# 部署和使用 TURN 账号网络

每个邮箱账号有一个私人设备网络。网络所有者决定哪些设备可以发起连接、使用中继和接收连接。服务器把设备目录按访问者的身份过滤，随后在实际加入房间时再次检查权限。常规串流沿用被控端的设备配对和输入权限。

## 在 VPS 上创建服务

1. 从 Linux 自建服务包解压 `eclipse-signal` 和同包的 Rust 动态库到 `/opt/eclipse-signal/current/`。创建运行用户 `eclipse-signal` 和由它拥有的 `/var/lib/eclipse-signal/`。将与服务域名或 IP 匹配的 TLS 证书链和私钥放在 `/etc/eclipse-signal/server.pem` 和 `server.key`，让服务用户可以读取。
2. 在终端中创建第一个管理员。下面的 Bash 命令从终端隐藏读取密码，程序从标准输入接收密码。密码至少 12 字节。

   ```bash
   sudo -v
   read -rsp '管理员密码: ' admin_password
   echo
   printf '%s\n' "$admin_password" | sudo -n -u eclipse-signal /opt/eclipse-signal/current/eclipse-signal \
     bootstrap-admin --accounts-file /var/lib/eclipse-signal/accounts.json --email owner@example.org
   unset admin_password
   ```

3. 将包内的 `eclipse-accounts.service` 安装到 systemd 单元目录。在 `/etc/eclipse-signal/accounts.env` 填写监听地址、公网 IPv4 和 UDP 中继范围。以下 `203.0.113.10` 是文档示例，部署时换成 VPS 实际的公网地址。

   ```ini
   SIGNAL_BIND=0.0.0.0:9443
   RELAY_PUBLIC_IP=203.0.113.10
   RELAY_BIND=0.0.0.0:3478
   RELAY_MIN_PORT=49152
   RELAY_MAX_PORT=49251
   ```

4. 在云安全组、主机防火墙和上游端口转发中放行示例中的 TCP 9443、UDP 3478 和 UDP 49152–49251。如果这台 VPS 同时运行设备组或社区节点，给每个实例分配独立的监听端口和中继端口范围。若使用反向代理，将 `/v1/account` 与 `/v1/signal` 的 WebSocket 升级请求都转给该实例。
5. 执行 `sudo systemctl daemon-reload` 和 `sudo systemctl enable --now eclipse-accounts.service`。备份账号数据库时一并保护其访问权限，它包含密码校验信息、设备凭据摘要和访问策略。

## 自己的设备与来宾

在桌面客户端的「连接服务」添加 TURN 服务器，选择「账号网络」，填写服务器地址、邮箱和密码。使用自签证书时，导入自己核对过的 CA 证书。入网设备有独立的凭据，默认进入该账号的 `lan` 分区。

服务器管理员可以给朋友新建普通账号，让对方管理自己的网络。也可以只接纳对方的一台设备，让对方从账号入网页面复制本机设备 ID。网络所有者在「管理账号网络」预批准这个 ID 并指定分区，朋友再用所有者邮箱和「已获设备授权」入口完成登记。这种方式允许只撤销一台设备，同时保留自己的账号密码。

## 设置分区和设备访问方向

每条允许规则都有发起端和目标端。分区内互访由该分区自己的开关决定。要得到“自己的电脑可以连接客机，客机不能互连或访问自己的电脑”的配置，可执行以下操作。

1. 在「管理账号网络」创建 `guest`，关闭区内互访。
2. 将客机移入 `guest`，或者预先批准该设备加入 `guest`。
3. 添加从 `lan` 到 `guest` 的允许规则，保留相反方向的默认拒绝。
4. 如只有一台来宾需要访问指定设备，在目标设备所属网络内添加从该来宾设备 ID 到目标 ID 的单向允许规则。

普通账号管理自己的设备、分区和入站授权。管理员可以创建和删除账号、启停账号，并分别设置是否允许登记设备、发起连接和发布被控端。撤销设备后，服务拒绝旧凭据并结束该入口上的现有会话。账号模式的内置 TURN 也随会话撤销中继凭据。再次允许同一个设备加入时，显式预批准其 ID。

## 跨账号远程协助

目标设备启用该 TURN 入口并上线后，在服务器行打开「本机远程协助」，将本机协助 ID 和本次密码给帮助者。帮助者在同一服务器上使用自己的设备凭据，打开「添加设备 → TURN 服务器 → 远程协助」，输入 ID 和完整密码。

临时密码只允许一次并发协助，结束或断开后轮换。本次协助可以观看并在主机允许时使用键盘和鼠标，不创建永久配对，也不授予服务管理和剪贴板权限。目录里的长期可见性仍由分区和设备授权决定。串流窗口的「连接详情」显示本次实际使用的是直连还是中继。

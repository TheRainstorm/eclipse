# 部署和使用 TURN 账号网络

每个邮箱账号有一个私人设备网络。网络所有者决定哪些设备可以发起连接、使用中继和接收连接。服务器把设备目录按访问者的身份过滤，随后在实际加入房间时再次检查权限。常规串流沿用被控端的设备配对和输入权限。

## 在 VPS 上创建一套服务

下载 Linux 自建服务端完整包（`eclipse-signal-linux-x86_64-…tar.gz`）。同一个 `eclipse-signal` 进程可以同时运行账号 TURN 与社区 DHT；它们使用各自的协议、端口和身份，DHT 不需要账号，也不转发媒体。只需要 TURN 时，将配置中的 `community.enabled` 改成 `false`。

1. 解压完整包到 `/opt/eclipse-signal/current/`，保留随包 Rust 动态库。创建专用运行用户及目录（如果已存在则沿用）：

   ```bash
   sudo useradd --system --home-dir /var/lib/eclipse-signal --shell /usr/sbin/nologin eclipse-signal
   sudo install -d -m 0700 -o eclipse-signal -g eclipse-signal /var/lib/eclipse-signal
   sudo install -d -m 0750 -o root -g eclipse-signal /etc/eclipse-signal
   sudo install -m 0640 -o root -g eclipse-signal \
     /opt/eclipse-signal/current/server.example.yaml /etc/eclipse-signal/server.yaml
   ```

   将与 WSS 域名或 IP 匹配的 TLS 证书链和私钥放到配置指定的位置，限制私钥权限并让服务用户可以读取。

2. 编辑 `/etc/eclipse-signal/server.yaml`。通常只需要替换中继公网 IPv4，以及决定是否开启 DHT。下面地址为文档示例，必须换成 VPS 实际公网地址。

   ```yaml
   version: 1
   turn:
     bind: "0.0.0.0:9443"
     certificate: /etc/eclipse-signal/server.pem
     private_key: /etc/eclipse-signal/server.key
     accounts_file: /var/lib/eclipse-signal/accounts.json
     trusted_web_origins: []
     relay:
       public_ip: 203.0.113.10
       bind: "0.0.0.0:3478"
       min_port: 49152
       max_port: 49251
   community:
     enabled: true
   ```

   开启社区时默认使用中继的公网 IPv4 和 UDP 3481，持久身份在账号数据库旁的 `community-node/` 中。可以显式设置 `community.advertise`（外部 IP:端口）、`community.bind`（本机 UDP 地址）、`community.state_dir`（身份目录）和 `community.bootstrap`（可编辑的引导 YAML 文件）。未指定引导文件时，在节点状态目录首次创建 `community.yaml`。相对路径以部署 YAML 所在目录为基准。

3. 创建第一个管理员。程序从标准输入接收密码，不在启动参数或 YAML 中保存管理员密码。以下 Bash 命令隐藏输入；密码至少 12 字节。

   ```bash
   sudo -v
   read -rsp '管理员密码: ' admin_password
   echo
   printf '%s\n' "$admin_password" | sudo -n -u eclipse-signal /opt/eclipse-signal/current/eclipse-signal \
     bootstrap-admin --config /etc/eclipse-signal/server.yaml --email owner@example.org
   unset admin_password
   ```

4. 在云安全组、主机防火墙和上游转发开放实际配置的端口。

   | 用途 | 示例端口 |
   |---|---|
   | WSS 账号、设备目录及会合 | TCP 9443 |
   | STUN / TURN 监听 | UDP 3478 |
   | TURN 媒体分配范围 | UDP 49152–49251 |
   | 社区 DHT（仅启用时） | UDP 3481 |

   DHT UDP 端口不能与 TURN 监听或分配范围重叠。若使用反向代理，将 `/v1/account` 与 `/v1/signal` 的 WebSocket 升级请求都转给该实例。

   桌面端可在「服务管理 → 连接服务 → IP 直连 → 串流 UDP 端口」为账号连接单独设置本地 UDP 范围，默认试用范围为 `49010–49109`，开关默认关闭。它用于桌面 ICE 网卡和 STUN 映射候选，和服务器 TURN 分配范围属于不同的配置。TURN 客户端的本地临时端口仍由操作系统分配。依赖既有 UDP 静态映射的设备应在改动后复测直连路径。

5. 安装并启动包内的 systemd 单元：

   ```bash
   sudo install -m 0644 /opt/eclipse-signal/current/eclipse-accounts.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now eclipse-accounts.service
   sudo journalctl -u eclipse-accounts.service -n 50 --no-pager
   ```

   若不使用 systemd，也可由对应低权限用户运行 `eclipse-signal --config /etc/eclipse-signal/server.yaml`。服务的两个入口独立：DHT 节点遇到临时绑定或连接错误会单独重试，账号服务不因此下线。修改 YAML 后重启单元应用新配置。若此前使用独立 DHT 单元，合并时不要让两单元竞争同一个 UDP 端口；停用旧节点并保留其身份目录，可在新配置指定该目录。备份账号数据库和节点身份时保护其权限。

### 导出自己的社区引导节点

开启 DHT 后，以同一服务用户和配置导出节点码：

```bash
sudo -u eclipse-signal /opt/eclipse-signal/current/eclipse-signal \
  community-code --config /etc/eclipse-signal/server.yaml > node.txt
```

将公开节点码加到用户的 `community.yaml` 引导列表，或在另一台机器用 `eclipse-signal community mesh-probe --node node.txt` 检查 STUN、固定身份 QUIC 和签名 DHT 查询。已有节点码只有在保留相同身份目录和公告地址时继续有效。只想提供志愿节点、不搭建账号 TURN 时，仍可使用[独立社区节点部署](community-direct.md)。

## 自己的设备与来宾

在桌面客户端的「连接服务」添加 TURN 服务器，直接填写服务器地址、邮箱和密码。客户端默认验证系统信任的证书。使用私有 CA 时，可在 Windows 的“本地计算机 → 受信任的根证书颁发机构”安装核对过的根证书，桌面与后台均可使用。若临时关闭校验，传输仍加密，但无法验证接收账号密码的一方确实是该服务器。账号窗口和已加入服务器的实际连接均可临时切换 TLS 校验，不会持久保存免校验选择。入网设备有独立的凭据，默认进入该账号的 `lan` 分区。

「记住登录凭据」默认不勾选。适合自己管理的电脑可以显式使用系统凭据库记住密码；对于他人可使用的电脑，请勿存储管理员账号密码。自己完成入网和分区设置后退出账号管理，仍能使用该设备已获得的独立设备凭据。[连接服务操作说明](connection-service.md)介绍记住、忘记密码以及临时 TLS 开关的具体行为。

服务器管理员可以给朋友新建普通账号，让对方管理自己的网络。也可以只接纳对方的一台设备，让对方从账号入网页面复制本机设备 ID。网络所有者在「管理账号网络」预批准这个 ID 并指定分区，朋友再用所有者邮箱和「已获设备授权」入口完成登记。这种方式允许只撤销一台设备，同时保留自己的账号密码。

## 设置分区和设备访问方向

每条允许规则都有发起端和目标端。分区内互访由该分区自己的开关决定。要得到“自己的电脑可以连接客机，客机不能互连或访问自己的电脑”的配置，可执行以下操作。

1. 在「管理账号网络」创建 `guest`，关闭区内互访。
2. 将客机移入 `guest`，或者预先批准该设备加入 `guest`。
3. 添加从 `lan` 到 `guest` 的允许规则，保留相反方向的默认拒绝。
4. 如只有一台来宾需要访问指定设备，在目标设备所属网络内添加从该来宾设备 ID 到目标 ID 的单向允许规则。

普通账号管理自己的设备、分区和入站授权。管理员可以创建和删除账号、启停账号，并分别设置是否允许登记设备、发起连接和发布被控端。

## 撤销、解除归属与转移设备

撤销设备会使旧凭据失效，结束该入口的现有会话并撤销对应的 TURN 中继凭据。设备 ID 仍归原账号，防止正常登录自动恢复入网。若继续使用原账号，可以显式预先批准该设备 ID，再由设备领取授权。

更新账号服务和管理员桌面客户端后，服务器管理员可以在「连接服务 → 管理账号网络」选中原账号，展开「已撤销设备」，核对设备 ID。若原账号已删除，其已撤销设备可在管理员自己的网络下找到。

- **解除归属**删除服务器上的设备归属记录，不指定新账号。原设备可在同一台服务器选择「账号登录」，使用任意允许入网的账号重新登记，默认进入该账号的 `lan` 分区。
- **转移到指定账号**为选定账号和分区保留原设备 ID。目标账号必须启用且允许设备入网。管理员确认后，原设备在相同配置下选择「已获设备授权」，填目标账号邮箱并点「领取设备授权并加入网络」，无需目标账号密码。领取前以「等待设备领取」显示，其它账号不能抢先登记。目标分区选错时，可以先撤销待领取授权，再处理已撤销的设备。

两种操作都不修改本机设备密钥或已有的桌面配对，也不会恢复旧账号凭据或该设备原有的服务器放行规则。设备入网后，能否通过 TURN 找到或连接其它设备仍由新账号的网络策略决定。请保留并使用原来的本机配置，不要删除或重新生成设备密钥。

## 跨账号远程协助

目标设备启用该 TURN 入口并上线后，在服务器行打开「本机远程协助」，将本机协助 ID 和本次密码给帮助者。帮助者在同一服务器上使用自己的设备凭据，打开「添加设备 → 远程协助」，选择服务器并输入 ID 和临时密码。

勾选「保存到设备列表」后，可在发起协助时记住这台设备，也可以不输入密码，选择「仅保存」。已有设备可在「设备详情 → 连接方式 → 添加地址」添加协助路线。星标表示当前连接方式为远程协助，详情可复制该路线的协助 ID。协助只记录服务器和 ID，不保存密码，也不建立永久授权。取消勾选可只连接本次。

协助 ID 是 9 位数字，按三位一组显示，例如 `123 456 789`。临时密码为 8 位大写字母和数字，输入时不区分大小写。ID 只在同一服务器上定位设备，无法代替授权。被控端在本地生成密码，双方通过加密连接验证密码和设备签名。控制端、被控端和信令服务需要一起更新，旧格式密码不能用于新协议。

临时密码默认有效 15 分钟。被控端仍可选择 1 小时、30 分钟、5 分钟、1 分钟或「一次性」，再点「更换临时密码」，旧密码即失效。定时密码在固定期限内可重新连接，例如更改分辨率触发重连时无需再次输入。期限只限制新连接，不会强制踢掉已经建立的会话。一次性密码只准入一路，退出或断开后轮换。两种模式始终只允许一路并发协助，主机离线也会使旧密码失效。

本次协助可以观看并在主机允许时使用键盘和鼠标，不创建永久配对，也不授予服务管理和剪贴板权限。若被控端曾撤销该控制设备的授权，核对设备名称和身份指纹后，还须在被控端明确选择「仅允许本次协助」。拒绝、关闭或超时都会取消本次请求。会话结束后仍保持原撤销状态。目录里的长期可见性仍由分区和设备授权决定。串流窗口的「连接详情」显示本次实际使用的是直连还是中继。

## 本机 Web 管理页

`eclipse-signal` 可直接提供管理页，不需要单独部署网页。该入口默认关闭，可在账号服务配置的 `turn` 下增加 `admin_web_bind: "127.0.0.1:9460"`。手工启动也可加 `--admin-web-bind 127.0.0.1:9460`。启动时只接受回环地址，TCP 端口必须与公共 WSS 不同。

重启后在服务器本机访问 `http://127.0.0.1:9460`，或从管理电脑建立 SSH 隧道：

```sh
ssh -N -L 127.0.0.1:9460:127.0.0.1:9460 user@server.example.test
```

打开相同的本机地址，用该账号服务器的管理员账号登录。页面显示版本、账号分区和设备状态，可创建、停用账号，以及撤销、解除归属和转移设备。登录信息只留在当前页面内存。该入口不使用串流网页的来源列表，也不需要开启新的防火墙端口。

## 浏览器访问

由 0.25.1 升级时，请一起更新控制端、被控端和账号服务。旧账号设备要重新登录、登记以取得可用于签名挑战的公钥身份。

浏览器会先验证 WSS 证书。部署公开的网页登录或分享链接时，应使用浏览器默认信任的证书链，证书的主体备用名称应包含实际连接的域名或公网 IP。浏览器不会继承桌面端配置的私有 CA。更换证书时可以保留原 WSS 地址，使用显式 CA 文件的桌面端也要信任新证书的签发链。

证书续期后，将验证过的完整证书链和匹配私钥一起发布到服务配置的路径。建议将两者放在同一个版本目录，通过原子切换目录符号链接发布。信令服务会检查证书变更，更新只影响新的 TLS 握手。文件缺失、超限或证书与密钥不匹配时会保留原有运行配置。使用短期 IP 证书时应配好自动续期。见 [Let's Encrypt 的 IP 证书说明](https://letsencrypt.org/2026/01/15/6day-and-ip-general-availability/)。

需要网页访问时，在部署配置的 `turn.trusted_web_origins` 中列出允许的精确 HTTPS 网页来源（含非默认端口），重启服务。浏览器账号设备在 WSS 上回答设备签名挑战后，才能在 `/v1/signal` 查询方向目录和连接目标。账号与媒体主机公钥可能不同，主机端到端配对和权限仍独立验证。在线主机还可在「连接服务」签发单次、限时的屏幕分享。见[网页连接、签发与撤销](browser-controller.md)。

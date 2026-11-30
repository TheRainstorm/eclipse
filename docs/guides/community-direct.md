# 社区网络

社区节点负责帮两台设备建立直连。成功后画面、声音和输入直接在两台设备间传输。社区节点没有公共设备目录、用户账号和 TURN 中转。已有私人 TURN 服务器可以独立使用。

## 添加设备

1. 在被控端打开「服务管理 → 连接服务 → 社区网络」，启用 DHT 共享，保存并重启服务。新安装可用随包的两个引导节点首次入网，也可以在自己的 YAML 中指定节点。
2. 被控端显示「可连接」后，点击「复制设备码并允许配对」。把该码交给要连接这台电脑的人。首次配对窗口开放五分钟。
3. 控制端打开「添加设备 → 社区网络」，粘贴对方的设备码并连接。在被控端核对并批准控制端显示的 8 位配对码。以后可以从设备列表直接连接。

设备码提供私有联络地址并固定被控端公钥。授权和撤销由被控端的「配对设置 → 已授权设备」管理。节点的地址仅用于初次发现。Eclipse 会记住通过实际握手验证的其他节点，双方可以通过共同认识且可达的节点重新会合，不需要重发设备码或重新配对。

- 所有已知节点都离线时，从仍在线的志愿者取得一个新节点码，在连接服务中添加。被控端保存并重启共享，控制端保留原来的设备码。没有一个可达的地址线索时，无法凭空发现陌生节点。
- 节点登记成功表示可以通知被控端，不表示媒体一定能打洞。遇到阻拦 UDP 或双方网络不允许直连时，可试用可达的 IPv6、已配置的直接路由，或自己管理的 TURN 服务器。社区网络不会降级为中转。
- 旧版 WSS 节点码放在「旧版社区直连」。旧设备码仍可使用。启用新版节点后可导入同一被控端重新签发的设备码，保留设备记录和配对。之后正常的节点接替不需要重复此操作。

## 修改引导节点

在社区网络设置中打开配置目录，编辑当前配置的 `community.yaml`。首次使用时，Eclipse 从安装包的同名模板创建这份文件。程序更新会保留用户已有的配置，Windows 后台在保存并应用时接收由用户配置解析出的引导列表。控制端在新连接时读取配置。[数据目录的位置](configuration-storage.md)

`bootstrap` 最多接受三个不同节点。可以直接粘贴志愿者导出的完整 v2 节点码，也可以沿用随包文件的可读格式，其中 `address` 是 UDP 端点，`key` 是节点签名公钥，`certificate` 是 QUIC 证书指纹。更换入口时一起更换这三项。例如，已有可达的缓存节点，或者准备只用手工入口时，可写：

```yaml
bootstrap: []
```

DHT 以设备码中的私有联络信息派生查找目标，按 XOR 距离寻找接近目标的已验证节点。被控端在最多三个节点续租，控制端用相同目标查询。节点只回答邻居线索，各端独立验证节点后才使用。新版节点对每次查找的随机挑战、目标、节点时间和返回的公告集合签名。控制端按该次响应验证有效期，因此本地时钟偏差不会把正常的新版节点全部判为离线。上次会合的节点可直接重拨。只要双方仍能找到同一台可达的志愿节点，引导服务器离线后仍能建立**新连接**；没有任何可达线索的全新设备需要取得一个在线节点码。设备名、配对授权和公共设备目录不参与 DHT 路由。

普通桌面设备可查询 DHT、登记和接收来电。愿意为他人保存路由、提供会合的用户，可以按下一节运行志愿节点。Kademlia 的节点路由和客户端角色可参考 [libp2p 协议说明](https://github.com/libp2p/specs/blob/master/kad-dht/README.md)。

## 提供一个志愿节点

使用独立服务端包里的 `eclipse-signal`，或 Windows 完整包中的 `eclipse-cli.exe community-node`。只需开放一个 UDP 端口，同时承载 QUIC、登记和 STUN。无需域名、证书申请、账号或公网 TCP 端口。

1. 选一个公网可达的 IPv4 或 IPv6 和 UDP 端口。如果节点在家里，确保该端口从外网能到达节点，必要时对这一个 UDP 端口配置路由器转发。仅凭 Full Cone 标签不能确认入站可达。
2. 启动节点并生成节点码。把示例地址换成自己的。两条命令使用同一个状态目录并保留它，重新安装程序也不要删除。把包内 `community.yaml` 复制到自己的配置位置并按需编辑，使用 `--config` 指定文件。省略时从节点状态目录的 `community.yaml` 读取或初始化。旧的 `--seed` 节点码文件也可用于手工引导。

```sh
./eclipse-signal community mesh-serve \
  --advertise 203.0.113.10:3480 --state-dir ./community-node \
  --config ./community.yaml

# 另开一个终端
./eclipse-signal community mesh-code \
  --advertise 203.0.113.10:3480 --state-dir ./community-node > node.txt
```

3. 从另一条网络验证 `node.txt`，成功后即可分发。IPv6 写作 `[2001:db8::10]:3480`，接入者也需要对应地址族。若 `--advertise` 的 IP 在本机，节点默认绑定该 IP；经路由器转发时默认监听该端口的所有接口。内外端口不同或本机有多个出网接口时，用 `--bind` 指定接收转发的本机 IP 和端口。一个实例使用一个地址族。

```sh
./eclipse-signal community mesh-probe --node node.txt
```

Windows 上同样依次用 `eclipse-cli.exe community-node serve`、`code` 和 `probe`，参数相同。在 PowerShell 用 `| Set-Content -Encoding ascii node.txt` 保存节点码。`serve` 前台运行，关闭该进程会停止节点服务，不会影响已建立的直连。这个命令不读取桌面设置，也不启动共享。

Linux 服务端包还提供 `eclipse-community-mesh.service`。沿用 `eclipse-signal` 系统用户和 `/opt/eclipse-signal/current` 安装位置。在 `/etc/eclipse-community-mesh/service.env` 设置 `ADVERTISE=公网IP:端口`，再安装并启动服务。状态目录由 systemd 保留在 `/var/lib/eclipse-community-mesh`，导出节点码时使用同一目录和服务用户。引导列表保存在节点状态目录的 `community.yaml`。如需使用其它位置，在 systemd drop-in 的启动参数中指定 `--config`。

### 旧版 WSS 节点

旧版需要一个 TCP 信令端口、一个 UDP 端口及可验证的 TLS 证书，不参加新版节点交换。两种端口必须指向同一实例。

```sh
./eclipse-signal community serve \
  --signal-bind 0.0.0.0:9443 \
  --udp-bind 0.0.0.0:3478 \
  --certificate server.pem \
  --private-key server.key
```

生成可粘贴的节点码。`--url` 和 `--udp-port` 使用用户实际可达的地址及端口。WSS 路径默认为 `/v1/community`。如果证书使用私有 CA，可在生成节点码时加 `--ca ca.pem`，节点码会携带该信任根。

```sh
./eclipse-signal community code \
  --url wss://community.example:9443 \
  --udp-port 3478
```

如果同机运行私人连接服务或 coturn，社区进程需使用自己的 TCP 和 UDP 监听端口。使用 systemd 时，服务端包提供 `eclipse-community.service`，沿用 `eclipse-signal` 系统用户和程序安装位置。将证书与私钥放入 `/etc/eclipse-community/`，用 `/etc/eclipse-community/service.env` 配置 `SIGNAL_BIND` 和 `UDP_BIND`，再安装并启动该服务。

## 带宽和故障边界

- 被控端每约 25 秒续约一次。租约过期后从内存删除。每个节点接受多个独立设备，每台设备可同时在几个节点保持可达性。重启丢弃内存租约，设备重新登记。
- 一轮正常续约是 53 字节的请求和 21 字节的回执。以 1 万台设备在一个节点登记估算，IPv4 加 UDP 头约 0.42 Mbps 双向合计，其中出站约 0.16 Mbps。不计链路层、重新登记、节点发现、握手和建连开销。
- 节点验证地址回包和收件公钥的持有证明。建连时只转发有上限且端到端加密的一份引导 offer 和一份 answer。会合随即结束，已建立的直连不依赖节点。
- 节点之间只交换签名、短期有效的节点线索，从实际 QUIC 连接确认线索。普通设备按需查询，不维持长连接，也不交换或复制设备在线表。新版按私有目标执行有界 FIND_NODE 查找。节点维护按 XOR 距离划分的路由桶，来源校验和并发预算同样适用于多跳查询。
- `--max-online` 控制在线表上限，默认 12000。节点同时限制每个来源的租约、UDP 包速、待建立会话与 TLS 连接。`--signal-kib-per-sec` 控制加密协商载荷出站额度，默认 128 KiB/s。TLS 握手和 UDP 另有开销。需要硬性公网预算的部署还应在主机或上游服务限制总出网。
- 节点自然能看到来访 IP、何时登记和建连的流量元数据。设备名、桌面授权和协商内容由设备持有。节点不转发任意公网地址上的媒体或其他数据。

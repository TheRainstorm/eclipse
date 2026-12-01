# 独立 Eclipse Web 控制端（开发版）

此目录仅是浏览器控制端。正常 Eclipse 被控端共享服务提供统一 WSS 入口；网页服务器不采集桌面、声音或输入设备，也不转发媒体。账号服务端须支持同版 WSS 认证协议。

从仓库根目录构建：

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked --version 0.2.129 wasm-bindgen-cli
python3 web-client/build.py
# 可选：从干净提交生成独立部署包
python3 web-client/build.py --package artifacts/packages/eclipse-web-client.tar.gz
```

生成的 dist/web-client 是独立静态资源目录。可以由 nginx 或其它可信 HTTPS 站点提供；nginx.conf 为容器内的静态站点配置。外部 HTTPS 入口要配置域名匹配的证书，并在被控端 WSS 与 TURN 的可信网页来源配置中加入这一完整 HTTPS origin。

WebAssembly 模块仅共用认证 transcript 和 SPAKE2 等纯协议逻辑。连接和媒体使用浏览器原生 WebSocket、WebRTC、WebCrypto。浏览器不能忽略 WSS 的证书；输入裸 IP 时需证书 SAN 匹配该地址。此版不提供额外中央信令转接；应使用可达的受信任 WSS 设备入口或账号 TURN。网页授权、实际设备和 TURN 服务器仍须按方向权限和端到端配对校验。不要将此静态站点作为任意 TCP 代理。
